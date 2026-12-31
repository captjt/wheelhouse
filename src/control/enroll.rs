//! Enrollment and the owner's actions on
//! workers: invites, `POST /worker/v1/enroll`, and
//! drain, undrain and revoke. Every owner action is appended to
//! `exec_audit`.
//!
//! - An invite's code is shown once: `whinv1_<43 base64url chars>.<32 hex>`,
//!   the secret and the control key's fingerprint. Only the secret's hash
//!   is kept (`exec_invites.code_hash`).
//! - A worker enrolls with the code and a key it made. A used, expired or
//!   unknown code is 403, with nothing more said. The reply, `Enrolled`, is
//!   signed with the `exec-control` key, which the worker checks against
//!   the fingerprint in its code before it pins anything.
//! - Re-enrollment: an invite for the label of a revoked host worker gives
//!   that worker its ID again, with `enrollment + 1` and the new key. Its
//!   old key, sessions and commands die with the old enrollment.
//! - The sandbox credential (`whsbx1.`) is defined but unused: its check is
//!   here, with nothing that issues or takes one.
//!
//! The messages and their signed lines are here too, so the worker's side
//! (`worker::remote`) speaks them from one definition.

// The API's own error body is answered as it is: it isn't boxed.
#![allow(clippy::result_large_err)]

use anyhow::{Context, Result, anyhow, bail};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD as B64URL};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Digest as _;
use std::collections::BTreeSet;

use super::accept::api_error;
use super::admit::{self, Effects, End};
use super::store as cs;
use crate::execution::codes::{ApiError, ErrorCode, Outcome, ReasonCode};
use crate::execution::ids::{AttemptRef, AuthorityGen, ControlId, EnrollmentGen, InviteId, ProviderId, RunId, WorkerId};
use crate::execution::spec::RoleKind;
use crate::execution::state::AttemptPhase;
use crate::execution::transition::{self as tr, Actor, Event, Evidence};
use crate::execution::wire::{self, Command, Lane};
use crate::execution::worker::{Capabilities, Grant, TrustClass, WORKER_CONFIG_KEYS, WorkerConfig, WorkerConfigReport};
use crate::hub::{Core, Shared, Who};
use crate::record::keys::{self, Key};

/// An invite code's prefix: secret scanning and `redact_secrets` know it.
pub const INVITE_PREFIX: &str = "whinv1_";
/// How long an invite lasts unless the owner says.
pub const INVITE_TTL_S: u64 = 15 * 60;
/// The longest an invite may last.
pub const INVITE_TTL_MAX_S: u64 = 24 * 60 * 60;
/// The slots a host's grant allows unless the owner says.
pub const DEFAULT_SLOTS: u32 = 4;

// ---- the messages ---------------------------------------------------------------------

/// Who enrolls.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnrollKind {
    Host,
    Provider,
}

/// `POST /worker/v1/enroll`: a new worker, with its invite code and the key
/// it made.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Enroll {
    pub v: u16,
    pub code: String,
    pub kind: EnrollKind,
    /// `mldsa65:<hex>` (with `pubkey`) or legacy `ed25519:<hex>`: the key it
    /// signs its requests and receipts with.
    pub key: String,
    /// Standard-base64 raw public key for compact ML-DSA-65 keys (`None` for legacy Ed25519).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pubkey: Option<String>,
    /// What it calls itself; the invite's label is the one kept.
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Capabilities>,
    /// (M3) A rotation's proof of continuity: the worker and the
    /// enrollment it replaces, signed by the old key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior: Option<Prior>,
}

/// A rotation's prior: the worker a rotation is for, the enrollment it replaces,
/// and the old key's signature over [`Prior::lines`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Prior {
    pub worker: WorkerId,
    pub enrollment: EnrollmentGen,
    /// Base64 signature by the OLD key (Ed25519 or ML-DSA-65).
    pub sig: String,
}

impl Prior {
    /// `wh-rotate/v1`, the control ID, the worker, the old enrollment, the
    /// new key and the hex SHA-256 of the code exactly as the `Enroll`
    /// carries it, one a line.
    pub fn lines(control: ControlId, worker: WorkerId, enrollment: EnrollmentGen, new_key: &str, code: &str) -> String {
        format!("wh-rotate/v1\n{control}\n{worker}\n{enrollment}\n{new_key}\n{}", crate::record::hex::encode(&sha2::Sha256::digest(code.as_bytes())))
    }
}

/// The reply, signed with the control key over
/// [`Enrolled::signed_lines`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Enrolled {
    pub control: ControlId,
    pub authority: AuthorityGen,
    pub worker: WorkerId,
    pub enrollment: EnrollmentGen,
    pub grant: Grant,
    /// `mldsa65:<hex>` (with `control_pubkey`) or legacy `ed25519:<hex>`: what
    /// the worker pins once its fingerprint checks.
    pub control_key: String,
    /// Standard-base64 raw control public key for ML-DSA-65 (`None` for legacy Ed25519).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_pubkey: Option<String>,
    /// Base64 of the control key's signature (ML-DSA-65 or Ed25519).
    pub signature: String,
}

impl Enrolled {
    /// `wh-enrolled/v1`, the control ID, authority, worker, enrollment, the
    /// worker's key, and the hex SHA-256 of the invite code exactly as the
    /// `Enroll` carried it, one a line. The code's hash binds the
    /// reply to its request: an `Enrolled` from another enrollment, replayed,
    /// never checks.
    pub fn signed_lines(&self, worker_key: &str, code: &str) -> String {
        format!(
            "wh-enrolled/v1\n{}\n{}\n{}\n{}\n{worker_key}\n{}",
            self.control,
            self.authority,
            self.worker,
            self.enrollment,
            crate::record::hex::encode(&sha2::Sha256::digest(code.as_bytes()))
        )
    }
}

/// Base64 of `key`'s signature over `lines`.
pub fn sign_lines(key: &Key, lines: &str) -> String {
    B64.encode(key.sign(lines.as_bytes()))
}

/// Whether `sig` (base64, bounded by [`crate::crypto::MAX_SIG_B64_LEN`]) is
/// `pk`'s signature over `lines` (supports both ML-DSA-65 and legacy Ed25519).
pub fn verify_lines_with(pk: &crate::crypto::PublicKey, lines: &str, sig: &str) -> bool {
    if sig.len() > crate::crypto::MAX_SIG_B64_LEN {
        return false;
    }
    let Ok(raw) = B64.decode(sig) else { return false };
    pk.verify(lines.as_bytes(), &raw)
}

/// Whether `sig` (base64) verifies under a wire `(keyid, pubkey)` pair.
pub fn verify_wire(keyid: &str, pubkey: Option<&str>, lines: &str, sig: &str) -> bool {
    let Ok(pk) = crate::crypto::PublicKey::from_wire(keyid, pubkey) else { return false };
    verify_lines_with(&pk, lines, sig)
}

/// Whether `sig` (base64) is a legacy inline `ed25519:` key id's signature over `lines`.
pub fn verify_lines(keyid: &str, lines: &str, sig: &str) -> bool {
    let Some(pk) = keys::public_from_keyid(keyid) else { return false };
    verify_lines_with(&pk, lines, sig)
}

/// A key's fingerprint as an invite code carries it: the first 16 bytes
/// (128 bits) of the SHA-256 of its raw public key bytes, as 32 hex digits.
pub fn fingerprint(keyid: &str) -> Option<String> {
    let pk = keys::public_from_keyid(keyid)?;
    Some(pk.fingerprint())
}

/// Unified 128-bit fingerprint from a wire `(keyid, pubkey)` pair.
pub fn fingerprint_wire(keyid: &str, pubkey: Option<&str>) -> Option<String> {
    let pk = crate::crypto::PublicKey::from_wire(keyid, pubkey).ok()?;
    Some(pk.fingerprint())
}

/// A new code for a key with `fingerprint`: the code to show once, and the
/// hash to keep.
pub fn new_code(fingerprint: &str) -> (String, String) {
    let secret = format!("{INVITE_PREFIX}{}", B64URL.encode(keys::random32()));
    let hash = code_hash(&secret);
    (format!("{secret}.{fingerprint}"), hash)
}

/// A code's two parts: its secret and the fingerprint of the key that
/// answers it. `None` for anything else.
pub fn parse_code(code: &str) -> Option<(&str, &str)> {
    let (secret, fp) = code.trim().split_once('.')?;
    let body = secret.strip_prefix(INVITE_PREFIX)?;
    let ok = body.len() == 43 && body.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    (ok && fp.len() == 32 && fp.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))).then_some((secret, fp))
}

/// What's kept of a code: the hex SHA-256 of its secret.
pub fn code_hash(secret: &str) -> String {
    crate::record::hex::encode(&sha2::Sha256::digest(secret.as_bytes()))
}

// ---- the sandbox credential -----------------------------------------------------------

/// A sandbox credential's prefix.
pub const SANDBOX_PREFIX: &str = "whsbx1.";
/// The most `exp` may be ahead of the control plane's clock
/// (600 s). Together with the 300 s expiry allowance, no accepted
/// credential can work for more than 15 minutes after the control plane first
/// sees it, whatever the provider's clock.
pub const SANDBOX_MAX_S: i64 = 10 * 60;

/// What a `whsbx1` credential says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxClaim {
    pub v: u32,
    pub control: ControlId,
    pub provider: ProviderId,
    pub sandbox: String,
    pub worker: WorkerId,
    pub boot: crate::execution::ids::BootId,
    /// The lowercase hex SHA-256 fingerprint (first 16 bytes, 32 hex chars) of
    /// the sandbox's `receipt_key` (`CapacityReserved.receipt_key` / `exec_workers.key`).
    pub rk: String,
    /// Unix seconds.
    pub exp: i64,
}

/// Unified 128-bit fingerprint of a sandbox's receipt key (`SHA-256(raw_pk)[..16]`
/// lowercase hex), aligned with [`crate::crypto::PublicKey::fingerprint`] and
/// invite fingerprints across both ML-DSA-65 and legacy Ed25519.
pub fn receipt_key_fingerprint_pk(pk: &crate::crypto::PublicKey) -> String {
    pk.fingerprint()
}

/// Unified receipt key fingerprint from a wire `(receipt_key, receipt_pubkey)` pair.
pub fn receipt_key_fingerprint_wire(receipt_key: &str, receipt_pubkey: Option<&str>) -> Option<String> {
    crate::crypto::PublicKey::from_wire(receipt_key, receipt_pubkey).ok().map(|pk| pk.fingerprint())
}

/// True when `rk` matches `(receipt_key, receipt_pubkey)` under the unified
/// raw-public-key fingerprint (`SHA-256(raw_pk)[..16]` hex), or for legacy
/// Ed25519 providers (e.g., pre-S-173 providers / `fake-yard`) under the legacy
/// `SHA-256("ed25519:<hex>")[..16]` string hash.
pub fn rk_matches_wire(receipt_key: &str, receipt_pubkey: Option<&str>, rk: &str) -> bool {
    if receipt_key_fingerprint_wire(receipt_key, receipt_pubkey).as_deref() == Some(rk) {
        return true;
    }
    if receipt_key.starts_with("ed25519:") && receipt_pubkey.is_none() {
        let d = sha2::Sha256::digest(receipt_key.as_bytes());
        return crate::record::hex::encode(&d[..16]) == rk;
    }
    false
}

/// Legacy convenience fingerprint for an inline `ed25519:<hex>` receipt key id.
/// Uses the unified raw-public-key fingerprint when `receipt_key` is a valid
/// inline Ed25519 key id (falling back to hashing the string only for non-keyid inputs).
pub fn receipt_key_fingerprint(receipt_key: &str) -> String {
    if let Some(pk) = keys::public_from_keyid(receipt_key) {
        return pk.fingerprint();
    }
    let d = sha2::Sha256::digest(receipt_key.as_bytes());
    crate::record::hex::encode(&d[..16])
}

/// Whether `rk` is a valid 32-char lowercase hex SHA-256 fingerprint.
pub fn rk_ok(rk: &str) -> bool {
    rk.len() == 32 && rk.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether a sandbox name is valid: 1 to 128 ASCII characters of `[A-Za-z0-9._-]`.
pub fn sandbox_name_ok(name: &str) -> bool {
    !name.is_empty() && name.len() <= 128 && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The worker ID a sandbox has: the first 16 bytes of
/// SHA-256(`wh-sandbox-worker/v1\n` ‖ provider ‖ `\n` ‖ sandbox).
pub fn sandbox_worker(provider: ProviderId, sandbox: &str) -> WorkerId {
    let d = sha2::Sha256::digest(format!("wh-sandbox-worker/v1\n{provider}\n{sandbox}").as_bytes());
    let mut b = [0u8; 16];
    b.copy_from_slice(&d[..16]);
    WorkerId(crate::execution::ids::Id128::from_bytes(b))
}

/// What a provider's key signs for a sandbox credential: `wh-sandbox-cred/v1\n`
/// then the payload's bytes.
fn sandbox_message(payload: &[u8]) -> Vec<u8> {
    let mut m = b"wh-sandbox-cred/v1\n".to_vec();
    m.extend_from_slice(payload);
    m
}

/// Mint a signed `whsbx1.<payload>.<sig>` credential for a sandbox worker
/// (ML-DSA-65 or legacy Ed25519, signed by the provider's key).
pub fn sandbox_credential(provider_key: &Key, claim: &SandboxClaim) -> String {
    let payload = serde_json::to_vec(claim).expect("a claim serializes");
    let sig = provider_key.sign(&sandbox_message(&payload));
    format!("{SANDBOX_PREFIX}{}.{}", B64URL.encode(&payload), B64URL.encode(sig))
}

/// What the control plane knows of a provider when it checks a credential.
pub struct SandboxCheck<'a> {
    pub control: ControlId,
    pub provider: ProviderId,
    /// `exec_providers.key` of an `active` provider.
    pub provider_key: &'a str,
    /// `exec_providers.pubkey` for compact ML-DSA-65 provider keys (`None` for Ed25519).
    pub provider_pubkey: Option<&'a str>,
    /// The sandbox is gone (the provider said `SandboxGone`).
    pub gone: bool,
    /// The control plane's clock, Unix ms.
    pub now_ms: i64,
}

/// A sandbox credential's check: the provider's signature over the payload,
/// `exp` not passed by this clock (with the 5-minute allowance), `exp` at most
/// 600 s past this clock (so total accepted life is at most 15 minutes), the
/// worker its derived ID, this control plane, and a sandbox that isn't gone.
/// `bearer` is the `Authorization` header's value after `Bearer `.
pub fn verify_sandbox(bearer: &str, c: &SandboxCheck<'_>) -> Result<SandboxClaim> {
    let rest = bearer.trim().strip_prefix(SANDBOX_PREFIX).ok_or_else(|| anyhow!("not a sandbox credential"))?;
    let (payload, sig) = rest.split_once('.').ok_or_else(|| anyhow!("a sandbox credential is a payload and a signature"))?;
    anyhow::ensure!(payload.len() <= 2048 && sig.len() <= crate::crypto::MAX_SIG_B64_LEN, "the sandbox credential is too long");
    let payload = B64URL.decode(payload).map_err(|_| anyhow!("its payload isn't base64url"))?;
    let sig = B64URL.decode(sig).map_err(|_| anyhow!("its signature isn't base64url"))?;
    let pk = crate::crypto::PublicKey::from_wire(c.provider_key, c.provider_pubkey).map_err(|_| anyhow!("the provider key isn't valid"))?;
    anyhow::ensure!(pk.verify(&sandbox_message(&payload), &sig), "the provider didn't sign this credential");
    let claim: SandboxClaim = serde_json::from_slice(&payload).map_err(|e| anyhow!("its payload isn't a sandbox claim: {e}"))?;
    anyhow::ensure!(claim.v == 1, "a sandbox credential of version {}", claim.v);
    anyhow::ensure!(sandbox_name_ok(&claim.sandbox), "the sandbox name isn't valid");
    anyhow::ensure!(claim.control == c.control, "the credential is for another control plane");
    anyhow::ensure!(claim.provider == c.provider, "the credential is another provider's");
    anyhow::ensure!(claim.worker == sandbox_worker(claim.provider, &claim.sandbox), "the credential's worker isn't its sandbox's");
    anyhow::ensure!(rk_ok(&claim.rk), "the credential's receipt key fingerprint isn't valid");
    anyhow::ensure!(!c.gone, "the sandbox is gone");
    let now_s = c.now_ms.div_euclid(1000);
    let allowance = crate::control::wire::WINDOW_MS / 1000;
    anyhow::ensure!(claim.exp.saturating_add(allowance) >= now_s, "the credential expired");
    anyhow::ensure!(claim.exp <= now_s.saturating_add(SANDBOX_MAX_S), "the credential lasts longer than 10 minutes");
    Ok(claim)
}

// ---- the control key & rollover --------------------------------------------------------

/// `meta` key holding the latest dual-signed [`wire::ControlKeyRollover`] proof.
pub const META_CONTROL_KEY_ROLLOVER: &str = "exec.control_key_rollover";

/// The hub's `exec-control` key, made once outside any transaction.
pub fn control_key(core: &mut Core) -> Result<Key> {
    core.ready_control_key()?;
    let (k, _) = core.keys.get_or_create(crate::hub::CONTROL_KEY)?;
    Ok(k.clone())
}

/// The most recent dual-signed `exec-control` key rollover proof persisted in
/// `meta`, if one exists.
pub fn current_control_key_rollover(c: &Connection) -> Result<Option<wire::ControlKeyRollover>> {
    let raw: Option<String> = c.query_row("SELECT v FROM meta WHERE k = ?1", [META_CONTROL_KEY_ROLLOVER], |r| r.get(0)).optional()?;
    raw.map(|s| serde_json::from_str(&s).context("parsing exec.control_key_rollover")).transpose()
}

/// Result of `POST /api/v1/control/rotate-key` (`wh control rotate-key`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ControlKeyRotated {
    pub control: ControlId,
    pub old_key: String,
    pub old_algorithm: String,
    pub new_key: String,
    pub new_algorithm: String,
    pub fingerprint: String,
    pub notified_workers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsupported_workers: Vec<String>,
    pub rollover: wire::ControlKeyRollover,
}

/// Rotate the hub's `exec-control` key to a fresh ML-DSA-65 key with a
/// dual-signed continuity proof ([`wire::ControlKeyRollover`]), persisted in
/// `meta` (for `Welcome.control_key_rollover`) and queued as
/// `Command::RotateControlKey` to every live `crypto.pq.v1` host worker and
/// provider so online peers atomically update their pinned control key without
/// dropping in-flight runs.
pub fn rotate_control_key(shared: &Shared) -> std::result::Result<ControlKeyRotated, ApiError> {
    let mut core = shared.lock();
    let old_key = control_key(&mut core).map_err(|e| unavailable("reading the control key", &e))?;
    let control = cs::control_id(core.store.conn()).map_err(|e| unavailable("reading the control ID", &e))?;
    let (_, new_key) = core.keys.rotate(crate::hub::CONTROL_KEY, crate::crypto::Algorithm::MlDsa65).map_err(|e| unavailable("rotating the control key", &e))?;
    let at = crate::time::now_ms();
    core.store
        .put_key_with_pub(&new_key.keyid(), crate::hub::CONTROL_KEY, new_key.pubkey_base64().as_deref(), &at)
        .map_err(|e| unavailable("recording the new control key", &e))?;
    let mut rollover = wire::ControlKeyRollover {
        control,
        old_key: old_key.keyid(),
        old_pubkey: old_key.pubkey_base64(),
        new_key: new_key.keyid(),
        new_pubkey: new_key.pubkey_base64(),
        old_sig: String::new(),
        new_sig: String::new(),
    };
    let lines = rollover.signed_lines();
    rollover.old_sig = sign_lines(&old_key, &lines);
    rollover.new_sig = sign_lines(&new_key, &lines);
    let rollover_json = serde_json::to_string(&rollover).map_err(|e| unavailable("serializing control-key rollover", &e.into()))?;
    let (pokes, notified_workers, unsupported_workers) = core
        .store
        .write(|tx| {
            let c = tx.conn();
            c.execute("INSERT OR REPLACE INTO meta (k, v) VALUES (?1, ?2)", params![META_CONTROL_KEY_ROLLOVER, rollover_json])?;
            let mut pokes: Vec<String> = Vec::new();
            let mut notified = Vec::new();
            let mut unsupported = Vec::new();
            {
                let mut st = c.prepare("SELECT worker_id, label FROM exec_workers WHERE kind = 'host' AND state <> 'revoked' ORDER BY label")?;
                let rows: Vec<(String, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
                for (wid_hex, label) in rows {
                    let w = WorkerId::parse(&wid_hex).map_err(|e| anyhow!("{e}"))?;
                    let principal = cs::worker_principal(w);
                    let feats = cs::principal_features(c, &principal)?;
                    if feats.contains(wire::PQ_CRYPTO_FEATURE) {
                        cs::outbox_push(c, &principal, Lane::Control, None, None, Command::RotateControlKey(rollover.clone()), &at)?;
                        pokes.push(principal);
                        notified.push(label);
                    } else {
                        unsupported.push(label);
                    }
                }
            }
            {
                let mut st = c.prepare("SELECT provider_id, label FROM exec_providers WHERE state <> 'revoked' ORDER BY label")?;
                let rows: Vec<(String, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
                for (pid_hex, label) in rows {
                    let p = ProviderId::parse(&pid_hex).map_err(|e| anyhow!("{e}"))?;
                    let principal = cs::provider_principal(p);
                    let feats = cs::principal_features(c, &principal)?;
                    if feats.contains(wire::PQ_CRYPTO_FEATURE) {
                        cs::outbox_push(c, &principal, Lane::Control, None, None, Command::RotateControlKey(rollover.clone()), &at)?;
                        pokes.push(principal);
                        notified.push(format!("provider:{label}"));
                    } else {
                        unsupported.push(format!("provider:{label}"));
                    }
                }
            }
            audit(c, "owner", "rotate_control_key", &format!("control:{control}"), Some(&format!("{} -> {}", old_key.keyid(), new_key.keyid())), &at)?;
            Ok((pokes, notified, unsupported))
        })
        .map_err(|e| as_api("rotating the control key", e))?;
    let links = core.workers.clone();
    core.runs.outbox.notify_waiters();
    drop(core);
    for p in &pokes {
        links.poke(p);
    }
    let fingerprint = new_key.public_key().fingerprint();
    say!("control: rotated exec-control key {} -> {} (notified {} peer(s))", old_key.algorithm().display_name(), new_key.algorithm().display_name(), notified_workers.len());
    Ok(ControlKeyRotated {
        control,
        old_key: old_key.keyid(),
        old_algorithm: old_key.algorithm().as_str().to_string(),
        new_key: new_key.keyid(),
        new_algorithm: new_key.algorithm().as_str().to_string(),
        fingerprint,
        notified_workers,
        unsupported_workers,
        rollover,
    })
}

async fn rotate_control_key_route(State(shared): State<Shared>) -> Response {
    let sh = shared.clone();
    match tokio::task::spawn_blocking(move || rotate_control_key(&sh)).await {
        Ok(Ok(res)) => axum::Json(res).into_response(),
        Ok(Err(e)) => error(e),
        Err(e) => error(unavailable("rotating the control key", &anyhow!("{e}"))),
    }
}

/// Where a worker reaches this control plane: its tailnet name when
/// `wh web` publishes it, else its loopback listener.
pub fn endpoint(core: &Core) -> String {
    if let Some(h) = &core.tailnet_host {
        return format!("https://{h}:{}", crate::tailnet::TAILNET_PORT);
    }
    crate::server::http_addr().map(|a| format!("http://{a}")).unwrap_or_default()
}

// ---- the owner's routes ----------------------------------------------------------------

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/v1/workers/invites", post(invite_route))
        .route("/api/v1/workers/{worker}/commands", post(command_route))
        .route("/api/v1/workers/{worker}/config", get(config_get_route).patch(config_patch_route))
        .route("/api/v1/workers/{worker}/adopt", post(adopt_pane_route))
        .route("/api/v1/control/rotate-key", post(rotate_control_key_route))
}

/// `{"error": ApiError}` with its status.
pub fn error(e: ApiError) -> Response {
    let status = StatusCode::from_u16(e.code.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, axum::Json(json!({ "error": e }))).into_response()
}

/// A failure that isn't a refusal: logged with its correlation, 503.
fn unavailable(what: &str, e: &anyhow::Error) -> ApiError {
    let mut api = api_error(ErrorCode::Unavailable, "Wheelhouse couldn't do that just now. Try again.");
    say!("workers: {what} failed ({}): {e:#}", api.correlation);
    api.retry_after_ms = Some(1000);
    api
}

/// An `ApiError` carried as an error, so a refusal rolls its transaction back.
#[derive(Debug)]
struct Refused(ApiError);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.message)
    }
}

impl std::error::Error for Refused {}

fn refused(code: ErrorCode, message: impl Into<String>) -> anyhow::Error {
    Refused(api_error(code, message)).into()
}

fn as_api(what: &str, e: anyhow::Error) -> ApiError {
    match e.downcast::<Refused>() {
        Ok(Refused(api)) => api,
        Err(e) => unavailable(what, &e),
    }
}

/// `POST /api/v1/workers/invites`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InviteRequest {
    pub label: String,
    #[serde(default = "host")]
    pub kind: EnrollKind,
    #[serde(default)]
    pub grant: Option<GrantInput>,
    #[serde(default)]
    pub ttl_s: Option<u64>,
    /// (M3) A rotation for the live worker `label` names: its grant
    /// is kept unless one is given.
    #[serde(default)]
    pub rotate: bool,
}

fn host() -> EnrollKind {
    EnrollKind::Host
}

/// The grant an owner gives in an invite: anything left out takes its
/// default (folders only, the agent role, 4 slots, the owner's trust).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantInput {
    #[serde(default)]
    pub projects: BTreeSet<String>,
    #[serde(default)]
    pub roles: BTreeSet<RoleKind>,
    #[serde(default)]
    pub pools: BTreeSet<String>,
    #[serde(default)]
    pub max_slots: Option<u32>,
    #[serde(default)]
    pub trust: Option<TrustClass>,
    #[serde(default)]
    pub revision: Option<u64>,
    /// (M3) Owner-set labels.
    #[serde(default)]
    pub labels: BTreeSet<String>,
}

impl GrantInput {
    fn grant(self) -> Grant {
        Grant {
            revision: self.revision.unwrap_or(1),
            projects: self.projects,
            roles: if self.roles.is_empty() { [RoleKind::Agent].into() } else { self.roles },
            pools: self.pools,
            max_slots: self.max_slots.unwrap_or(DEFAULT_SLOTS),
            trust: self.trust.unwrap_or(TrustClass::Owner),
            labels: self.labels,
        }
    }

    fn provider_grant(self) -> Grant {
        Grant {
            revision: self.revision.unwrap_or(1),
            projects: self.projects,
            roles: if self.roles.is_empty() { [RoleKind::Agent].into() } else { self.roles },
            pools: self.pools,
            max_slots: self.max_slots.unwrap_or(0),
            trust: self.trust.unwrap_or(TrustClass::Sandbox),
            labels: self.labels,
        }
    }
}

/// A grant's change (`action: "grant"`): each field given replaces
/// the worker's, each left out is kept. `revision` is the control plane's:
/// the stored one + 1.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GrantChange {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projects: Option<BTreeSet<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roles: Option<BTreeSet<RoleKind>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pools: Option<BTreeSet<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_slots: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust: Option<TrustClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<BTreeSet<String>>,
}

impl GrantChange {
    /// `was` with this change, at the next revision.
    pub fn apply(&self, was: &Grant) -> Grant {
        Grant {
            revision: was.revision + 1,
            projects: self.projects.clone().unwrap_or_else(|| was.projects.clone()),
            roles: self.roles.clone().unwrap_or_else(|| was.roles.clone()),
            pools: self.pools.clone().unwrap_or_else(|| was.pools.clone()),
            max_slots: self.max_slots.unwrap_or(was.max_slots),
            trust: self.trust.unwrap_or(was.trust),
            labels: self.labels.clone().unwrap_or_else(|| was.labels.clone()),
        }
    }
}

/// What a grant may name, checked before it's kept: project
/// patterns `*`, `owner/*` or `owner/name`, label names by the pool rule,
/// at least one role, and pools this control plane defined (422
/// `invalid_spec` for any of them). Only the pools it adds to `had` are
/// looked up: one it keeps can't have been removed while
/// it was named.
pub fn check_grant(c: &Connection, g: &Grant, had: &BTreeSet<String>) -> Result<()> {
    if let Some(p) = super::pools::bad_pattern(&g.projects) {
        return Err(refused(ErrorCode::InvalidSpec, format!("{p:?} isn't a project pattern: use *, owner/* or owner/name.")));
    }
    if let Some(l) = g.labels.iter().find(|l| !super::pools::name_ok(l)) {
        return Err(refused(ErrorCode::InvalidSpec, format!("{l:?} isn't a label: 1 to 32 lowercase letters, digits and dashes.")));
    }
    if g.roles.is_empty() {
        return Err(refused(ErrorCode::InvalidSpec, "A grant allows at least one role."));
    }
    let added: BTreeSet<String> = g.pools.difference(had).cloned().collect();
    let unknown = super::pools::unknown(c, &added)?;
    if !unknown.is_empty() {
        return Err(refused(ErrorCode::InvalidSpec, format!("There's no pool {}: make it first (wh pools set {}).", unknown.join(", "), unknown[0])));
    }
    Ok(())
}

/// What a provider's grant may name: project patterns, labels,
/// at least one role, and provider pools formatted `<label>:<template>` where
/// `<template>` follows the pool name rule.
pub(crate) fn check_provider_grant(label: &str, g: &Grant) -> Result<()> {
    if let Some(p) = super::pools::bad_pattern(&g.projects) {
        return Err(refused(ErrorCode::InvalidSpec, format!("{p:?} isn't a project pattern: use *, owner/* or owner/name.")));
    }
    if let Some(l) = g.labels.iter().find(|l| !super::pools::name_ok(l)) {
        return Err(refused(ErrorCode::InvalidSpec, format!("{l:?} isn't a label: 1 to 32 lowercase letters, digits and dashes.")));
    }
    if g.roles.is_empty() {
        return Err(refused(ErrorCode::InvalidSpec, "A grant allows at least one role."));
    }
    for pool in &g.pools {
        let Some((prov, tpl)) = pool.split_once(':') else {
            return Err(refused(ErrorCode::InvalidSpec, format!("A provider pool is {label}:<template>, not {pool:?}.")));
        };
        if prov != label || !super::pools::name_ok(tpl) {
            return Err(refused(ErrorCode::InvalidSpec, format!("{pool:?} isn't a pool of provider {label}: use {label}:<template>.")));
        }
    }
    Ok(())
}

/// A label a person reads: 1 to 40 of letters, digits, `-`, `_` and `.`.
pub fn label_ok(l: &str) -> bool {
    (1..=40).contains(&l.len()) && l.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// The invite, made: `code` is shown this once.
#[derive(Clone, Debug, Serialize)]
pub struct Invited {
    pub invite: InviteId,
    pub code: String,
    pub expires_at: String,
    pub control: Value,
    /// (M3) The worker a rotation invite is for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rotates: Option<WorkerId>,
}

async fn invite_route(State(shared): State<Shared>, body: Bytes) -> Response {
    let req: InviteRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return error(api_error(ErrorCode::Malformed, format!("That isn't an invite request: {e}."))),
    };
    match invite(&shared, req) {
        Ok(i) => (StatusCode::CREATED, axum::Json(i)).into_response(),
        Err(e) => error(e),
    }
}

/// An invite for `label`, its code shown once and only its
/// secret's hash kept, with the owner's action in `exec_audit`.
pub fn invite(shared: &Shared, req: InviteRequest) -> std::result::Result<Invited, ApiError> {
    let label = req.label.trim().to_string();
    if !label_ok(&label) {
        return Err(api_error(ErrorCode::Malformed, "A worker's name is 1 to 40 letters, digits, dashes, dots or underscores."));
    }
    if req.kind == EnrollKind::Provider && req.rotate {
        return Err(api_error(ErrorCode::InvalidSpec, "Providers don't use rotation invites: invite a provider again after revoking it."));
    }
    // A rotation keeps the worker's grant unless one is given.
    let given = req.grant.is_some();
    let grant = match req.kind {
        EnrollKind::Host => req.grant.unwrap_or_default().grant(),
        EnrollKind::Provider => req.grant.unwrap_or_default().provider_grant(),
    };
    let ttl = req.ttl_s.unwrap_or(INVITE_TTL_S);
    if !(60..=INVITE_TTL_MAX_S).contains(&ttl) {
        return Err(api_error(ErrorCode::Malformed, "An invite lasts from 1 minute to 24 hours."));
    }
    let mut core = shared.lock();
    let key = control_key(&mut core).map_err(|e| unavailable("making the control key", &e))?;
    let fp = key.public_key().fingerprint();
    let endpoint = endpoint(&core);
    let (code, hash) = new_code(&fp);
    let invite = InviteId(cs::new_id());
    let now = time::OffsetDateTime::now_utc();
    let expires_at = crate::time::from_unix_ms((now.unix_timestamp_nanos() / 1_000_000) as i64 + ttl as i64 * 1000).unwrap_or_default();
    let at = crate::time::now_ms();
    let (control, rotates) = core
        .store
        .write(|tx| {
            let c = tx.conn();
            let control = cs::control_id(c)?;
            if given {
                // An invite names pools that exist, and labels and
                // patterns as a grant command does.
                match req.kind {
                    EnrollKind::Host => check_grant(c, &grant, &BTreeSet::new())?,
                    EnrollKind::Provider => check_provider_grant(&label, &grant)?,
                }
            }
            if req.rotate {
                let w = rotation_invite(c, &label, &at)?;
                // A rotation keeps the worker's grant unless one is given: `null` here.
                let kept = if given { serde_json::to_string(&grant)? } else { "null".into() };
                c.execute(
                    "INSERT INTO exec_invites (invite_id, code_hash, kind, label, grant_json, expires_at, created_at, rotates) VALUES (?1, ?2, 'host', ?3, ?4, ?5, ?6, ?7)",
                    params![invite.hex(), hash, label, kept, expires_at, at, w.hex()],
                )?;
                audit(c, "owner", "invite", &cs::worker_principal(w), Some("rotate"), &at)?;
                return Ok((control, Some(w)));
            }
            if req.kind == EnrollKind::Provider {
                let taken: Option<String> = c.query_row("SELECT label FROM exec_providers WHERE label = ?1 AND state <> 'revoked'", [&label], |r| r.get(0)).optional()?;
                if taken.is_some() {
                    return Err(refused(
                        ErrorCode::LabelTaken,
                        format!("A provider is enrolled as {label} already: pick another name, or revoke it first (wh providers revoke {label})."),
                    ));
                }
                c.execute(
                    "INSERT INTO exec_invites (invite_id, code_hash, kind, label, grant_json, expires_at, created_at) VALUES (?1, ?2, 'provider', ?3, ?4, ?5, ?6)",
                    params![invite.hex(), hash, label, serde_json::to_string(&grant)?, expires_at, at],
                )?;
                audit(c, "owner", "invite", &format!("invite:{}", invite.hex()), Some(&format!("provider:{label}")), &at)?;
                return Ok((control, None));
            }
            let taken: Option<String> = c.query_row("SELECT label FROM exec_workers WHERE label = ?1 AND state <> 'revoked'", [&label], |r| r.get(0)).optional()?;
            if taken.is_some() {
                return Err(refused(ErrorCode::LabelTaken, format!("A worker is enrolled as {label} already: pick another name, or revoke it first (wh workers revoke {label}).")));
            }
            c.execute(
                "INSERT INTO exec_invites (invite_id, code_hash, kind, label, grant_json, expires_at, created_at) VALUES (?1, ?2, 'host', ?3, ?4, ?5, ?6)",
                params![invite.hex(), hash, label, serde_json::to_string(&grant)?, expires_at, at],
            )?;
            audit(c, "owner", "invite", &format!("invite:{}", invite.hex()), Some(&label), &at)?;
            Ok((control, None))
        })
        .map_err(|e| as_api("making an invite", e))?;
    Ok(Invited { invite, code, expires_at, control: json!({ "id": control, "fingerprint": fp, "endpoint": endpoint }), rotates })
}

/// The live worker a rotation invite for `label` is for
/// (`active`, `draining` or `quarantined`; 404 otherwise). Its rotation
/// invites that expired unused are marked dead first; a second
/// live one is 409 `label_taken`, naming the first's expiry.
fn rotation_invite(c: &Connection, label: &str, at: &str) -> Result<WorkerId> {
    let live: Option<String> = c
        .query_row("SELECT worker_id FROM exec_workers WHERE label = ?1 AND kind = 'host' AND state IN ('active', 'draining', 'quarantined')", [label], |r| r.get(0))
        .optional()?;
    let Some(w) = live else {
        return Err(refused(ErrorCode::NotFound, format!("There's no live worker {label} to rotate: invite it again instead.")));
    };
    c.execute("UPDATE exec_invites SET used_at = expires_at, used_by = 'expired' WHERE rotates = ?1 AND used_at IS NULL AND expires_at <= ?2", params![w, at])?;
    let open: Option<String> = c.query_row("SELECT expires_at FROM exec_invites WHERE rotates = ?1 AND used_at IS NULL", [&w], |r| r.get(0)).optional()?;
    if let Some(until) = open {
        let hhmm = until.get(11..16).unwrap_or(&until);
        return Err(refused(ErrorCode::LabelTaken, format!("{label} already has a rotation invite, until {hhmm}.")));
    }
    WorkerId::parse(&w).map_err(|e| anyhow!("{e}"))
}

/// One row of `exec_audit`.
pub fn audit(c: &Connection, principal: &str, action: &str, subject: &str, reason: Option<&str>, at: &str) -> Result<()> {
    c.execute("INSERT INTO exec_audit (at, principal, action, subject, reason) VALUES (?1, ?2, ?3, ?4, ?5)", params![at, principal, action, subject, reason])?;
    Ok(())
}

// ---- POST /worker/v1/enroll ------------------------------------------------------------

/// Why an enrollment was refused: 403 with nothing more for the code;
/// 400 or 409 for the rest.
#[derive(Debug)]
pub enum NotEnrolled {
    /// A used, expired or unknown code (or none): nothing more is said.
    Code,
    /// The request itself.
    Bad(ApiError),
}

/// The code checked, and the worker made (or enrolled again), under the
/// hub lock in one transaction: the invite used, the `exec_workers` row,
/// its audit. The reply is signed with the control key.
pub fn enroll(shared: &Shared, req: &Enroll) -> std::result::Result<Enrolled, NotEnrolled> {
    let bad = |code, m: &str| NotEnrolled::Bad(api_error(code, m));
    if req.v != 1 {
        return Err(bad(ErrorCode::UnsupportedVersion, "This control plane enrolls version 1 only."));
    }
    let Some((secret, _)) = parse_code(&req.code) else { return Err(NotEnrolled::Code) };
    let worker_pk = crate::crypto::PublicKey::from_wire(&req.key, req.pubkey.as_deref())
        .map_err(|e| bad(ErrorCode::Malformed, &format!("A worker's key is mldsa65:<64 hex> (with pubkey) or ed25519:<64 hex>: {e}.")))?;
    let pubkey_col = (worker_pk.alg == crate::crypto::Algorithm::MlDsa65).then(|| worker_pk.encode_base64());
    let hash = code_hash(secret);
    let mut core = shared.lock();
    let key = control_key(&mut core).map_err(|e| NotEnrolled::Bad(unavailable("making the control key", &e)))?;
    let at = crate::time::now_ms();
    let caps = req.capabilities.as_ref().map(serde_json::to_string).transpose().map_err(|e| NotEnrolled::Bad(unavailable("enrolling", &e.into())))?;
    let want_kind = match req.kind {
        EnrollKind::Host => "host",
        EnrollKind::Provider => "provider",
    };
    let res = core.store.write(|tx| {
        let c = tx.conn();
        let inv: Option<Invite> = c
            .query_row("SELECT invite_id, kind, label, grant_json, expires_at, used_at, used_by, rotates FROM exec_invites WHERE code_hash = ?1", [&hash], |r| {
                Ok(Invite { id: r.get(0)?, kind: r.get(1)?, label: r.get(2)?, grant: r.get(3)?, expires_at: r.get(4)?, used_at: r.get(5)?, used_by: r.get(6)?, rotates: r.get(7)? })
            })
            .optional()?;
        let Some(inv) = inv else { return Ok(Err(NotEnrolled::Code)) };
        if inv.kind != want_kind {
            return Ok(Err(NotEnrolled::Code));
        }
        // A rotation invite takes only a rotation, and a rotation only one.
        if inv.rotates.is_some() {
            return rotation(c, req, pubkey_col.as_deref(), &inv, &at);
        }
        if req.prior.is_some() {
            return Ok(Err(NotEnrolled::Code));
        }
        let Invite { id: invite, label, grant: grant_json, expires_at, used_at, .. } = inv;
        if used_at.is_some() || expires_at.as_str() <= at.as_str() {
            return Ok(Err(NotEnrolled::Code));
        }
        let grant: Grant = serde_json::from_str(&grant_json)?;
        // A key that's a live worker's or provider's already is never a second principal (T07).
        let holder: Option<String> = c
            .query_row("SELECT label FROM exec_workers WHERE key = ?1 AND state <> 'revoked'", [&req.key], |r| r.get(0))
            .optional()?
            .or(c.query_row("SELECT label FROM exec_providers WHERE key = ?1 AND state <> 'revoked'", [&req.key], |r| r.get(0)).optional()?);
        if let Some(h) = holder {
            return Ok(Err(NotEnrolled::Bad(api_error(ErrorCode::LabelTaken, format!("This key is enrolled already, as {h}: revoke {h} first.")))));
        }
        if req.kind == EnrollKind::Provider {
            let live: Option<String> = c.query_row("SELECT provider_id FROM exec_providers WHERE label = ?1 AND state <> 'revoked'", [&label], |r| r.get(0)).optional()?;
            if live.is_some() {
                return Ok(Err(NotEnrolled::Bad(api_error(ErrorCode::LabelTaken, format!("A provider is enrolled as {label} already.")))));
            }
            // Re-enroll a revoked provider under its existing ID, raising enrollment.
            // A revoked provider must bring a new key so credentials minted before the revoke stay dead.
            let again: Option<(String, i64, String)> = c
                .query_row("SELECT provider_id, enrollment, key FROM exec_providers WHERE label = ?1 AND state = 'revoked' ORDER BY updated_at DESC LIMIT 1", [&label], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .optional()?;
            let grant_s = serde_json::to_string(&grant)?;
            let (provider, enrollment) = match again {
                Some((id, n, old_key)) => {
                    if req.key == old_key {
                        return Ok(Err(NotEnrolled::Bad(api_error(ErrorCode::Malformed, "Re-enrolling a revoked provider requires a new key."))));
                    }
                    let provider = ProviderId::parse(&id).map_err(|e| anyhow!("{e}"))?;
                    let enrollment = n as EnrollmentGen + 1;
                    c.execute(
                        "UPDATE exec_providers SET key = ?2, pubkey = ?3, enrollment = ?4, state = 'active', grant_json = ?5, pools = NULL,
                           session_id = NULL, boot_id = NULL, connection = 0, commands_acked = 0, obs_quality = 'unknown', updated_at = ?6 WHERE provider_id = ?1",
                        params![provider.hex(), req.key, pubkey_col, enrollment as i64, grant_s, at],
                    )?;
                    let live = cs::provider_principal(provider);
                    c.execute("UPDATE exec_outbox SET state = 'void' WHERE principal = ?1 AND state = 'pending'", [&live])?;
                    archive_principal(c, &live, n as EnrollmentGen)?;
                    (provider, enrollment)
                }
                None => {
                    let provider = ProviderId(cs::new_id());
                    c.execute(
                        "INSERT INTO exec_providers (provider_id, kind, label, key, pubkey, enrollment, state, grant_json, created_at, updated_at)
                         VALUES (?1, 'yard', ?2, ?3, ?4, 1, 'active', ?5, ?6, ?6)",
                        params![provider.hex(), label, req.key, pubkey_col, grant_s, at],
                    )?;
                    (provider, 1 as EnrollmentGen)
                }
            };
            c.execute("UPDATE exec_invites SET used_at = ?2, used_by = ?3 WHERE invite_id = ?1", params![invite, at, provider.hex()])?;
            audit(c, &format!("invite:{invite}"), "enroll", &cs::provider_principal(provider), Some(&format!("{label}, enrollment {enrollment}")), &at)?;
            let control = cs::control_id(c)?;
            let authority = cs::authority(c)?;
            return Ok(Ok(Done { control, authority, worker: WorkerId(provider.0), enrollment, grant, rotated: false }));
        }
        let live: Option<String> = c.query_row("SELECT worker_id FROM exec_workers WHERE label = ?1 AND state <> 'revoked'", [&label], |r| r.get(0)).optional()?;
        if live.is_some() {
            return Ok(Err(NotEnrolled::Bad(api_error(ErrorCode::LabelTaken, format!("A worker is enrolled as {label} already.")))));
        }
        // Enrolled again: a revoked host of this label keeps its ID.
        let again: Option<(String, i64)> = c
            .query_row("SELECT worker_id, enrollment FROM exec_workers WHERE label = ?1 AND kind = 'host' AND state = 'revoked' ORDER BY updated_at DESC LIMIT 1", [&label], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        let grant_s = serde_json::to_string(&grant)?;
        let (worker, enrollment) = match again {
            Some((id, n)) => {
                let worker = WorkerId::parse(&id).map_err(|e| anyhow!("{e}"))?;
                let enrollment = n as EnrollmentGen + 1;
                c.execute(
                    "UPDATE exec_workers SET key = ?2, pubkey = ?3, enrollment = ?4, state = 'active', grant_json = ?5, capabilities = COALESCE(?6, capabilities),
                       session_id = NULL, boot_id = NULL, inventory_rev = 0, updated_at = ?7 WHERE worker_id = ?1",
                    params![worker.hex(), req.key, pubkey_col, enrollment as i64, grant_s, caps, at],
                )?;
                // The old enrollment's commands die with it, and its commands
                // and principal stream are kept apart under its own name
                // (`worker:<id>#<n>`): the new one starts at cmd_seq 1 and
                // principal seq 1. Attempt streams go on.
                let live = cs::worker_principal(worker);
                c.execute("UPDATE exec_outbox SET state = 'void' WHERE principal = ?1 AND state = 'pending'", [&live])?;
                archive(c, worker, n as EnrollmentGen)?;
                // Its keys by enrollment, the old one retired.
                worker_keys(c, worker, Some((n as EnrollmentGen, None, None)), enrollment, &req.key, pubkey_col.as_deref(), &at)?;
                // The earlier enrollment's run tokens die with it.
                crate::control::agent_api::revoke_worker(c, worker, &at)?;
                (worker, enrollment)
            }
            None => {
                let worker = WorkerId(cs::new_id());
                c.execute(
                    "INSERT INTO exec_workers (worker_id, kind, label, key, pubkey, enrollment, state, grant_json, capabilities, created_at, updated_at)
                     VALUES (?1, 'host', ?2, ?3, ?4, 1, 'active', ?5, ?6, ?7, ?7)",
                    params![worker.hex(), label, req.key, pubkey_col, grant_s, caps, at],
                )?;
                worker_keys(c, worker, None, 1, &req.key, pubkey_col.as_deref(), &at)?;
                (worker, 1 as EnrollmentGen)
            }
        };
        c.execute("UPDATE exec_invites SET used_at = ?2, used_by = ?3 WHERE invite_id = ?1", params![invite, at, worker.hex()])?;
        // The Rex it drives is recorded now, so this hub's host
        // follower keeps off it and a basic start on it is refused, before
        // its first Register. One another worker holds stays theirs: the
        // Register's duplicate check judges it.
        for r in req.capabilities.iter().flat_map(|c| c.runtimes.iter()).filter(|r| !r.instance.is_empty()) {
            c.execute(
                "INSERT INTO exec_runtimes (runtime, instance, worker_id, seen_at) VALUES ('rex', ?1, ?2, ?3) ON CONFLICT (runtime, instance) DO NOTHING",
                params![r.instance, worker.hex(), at],
            )?;
        }
        audit(c, &format!("invite:{invite}"), "enroll", &cs::worker_principal(worker), Some(&format!("{label}, enrollment {enrollment}")), &at)?;
        let control = cs::control_id(c)?;
        let authority = cs::authority(c)?;
        Ok(Ok(Done { control, authority, worker, enrollment, grant, rotated: false }))
    });
    let done = match res {
        Ok(Ok(x)) => x,
        Ok(Err(e)) => return Err(e),
        Err(e) => return Err(NotEnrolled::Bad(unavailable("enrolling a worker", &e))),
    };
    // The host follower looks again: an enrolled worker's Rex isn't its.
    core.rex_hosts_changed.notify_one();
    let links = core.workers.clone();
    if done.rotated {
        core.runs.outbox.notify_waiters();
        core.runs.wake();
    }
    drop(core);
    if done.rotated {
        // Its session ended with its old key: the new enrollment registers.
        links.rotated(done.worker);
        links.poke(&cs::worker_principal(done.worker));
    }
    let Done { control, authority, worker, enrollment, grant, rotated } = done;
    let mut e = Enrolled { control, authority, worker, enrollment, grant, control_key: key.keyid(), control_pubkey: key.pubkey_base64(), signature: String::new() };
    e.signature = sign_lines(&key, &e.signed_lines(&req.key, &req.code));
    say!("workers: {} {} (enrollment {enrollment})", worker.short(), if rotated { "rotated its key" } else { "enrolled" });
    Ok(e)
}

/// An invite as `enroll` reads it.
struct Invite {
    id: String,
    kind: String,
    label: String,
    grant: String,
    expires_at: String,
    used_at: Option<String>,
    used_by: Option<String>,
    rotates: Option<String>,
}

/// What an enrollment made, for its signed reply.
struct Done {
    control: ControlId,
    authority: AuthorityGen,
    worker: WorkerId,
    enrollment: EnrollmentGen,
    grant: Grant,
    /// A rotation committed now (not a replay of one).
    rotated: bool,
}

/// In the enrollment's transaction: a rotation invite's
/// `Enroll`. Its `prior` names the invite's worker at its current
/// enrollment and verifies under its key; then the invite is used, the key
/// and enrollment move on (connection 0, no session), the keys are kept
/// by enrollment, the old enrollment's stream is archived with its live
/// commands moved (never copied), every attempt not Ended moves with them,
/// and it's audited `rotate`. A quarantined worker stays
/// quarantined. The same `Enroll` again, once it committed, is
/// answered the same and changes nothing. Anything else is
/// 403, with nothing more said.
fn rotation(c: &Connection, req: &Enroll, pubkey: Option<&str>, inv: &Invite, at: &str) -> Result<std::result::Result<Done, NotEnrolled>> {
    let code = || Ok(Err(NotEnrolled::Code));
    let (Some(prior), Some(rotates)) = (&req.prior, &inv.rotates) else { return code() };
    if prior.worker.hex() != *rotates {
        return code();
    }
    let worker = prior.worker;
    let Some(row) = cs::worker(c, worker)? else { return code() };
    let control = cs::control_id(c)?;
    let authority = cs::authority(c)?;
    let lines = Prior::lines(control, worker, prior.enrollment, &req.key, &req.code);
    let grant_now = |c: &Connection| -> Result<Grant> {
        let g: String = c.query_row("SELECT grant_json FROM exec_workers WHERE worker_id = ?1", [worker.hex()], |r| r.get(0))?;
        Ok(serde_json::from_str(&g)?)
    };
    if inv.used_at.is_some() {
        // A replay: used by this worker, with this key, which replaced the
        // one that signed its prior.
        let replay = inv.used_by.as_deref() == Some(rotates.as_str())
            && row.key.as_deref() == Some(req.key.as_str())
            && row.state != "revoked"
            && row.enrollment == prior.enrollment + 1
            && crate::control::admit::key_pk_of(c, worker, prior.enrollment)?.is_some_and(|(_, pk)| verify_lines_with(&pk, &lines, &prior.sig));
        if !replay {
            return code();
        }
        return Ok(Ok(Done { control, authority, worker, enrollment: row.enrollment, grant: grant_now(c)?, rotated: false }));
    }
    if inv.expires_at.as_str() <= at || row.kind != "host" || !matches!(row.state.as_str(), "active" | "draining" | "quarantined") || row.enrollment != prior.enrollment {
        return code();
    }
    let Some(old) = row.key.clone() else { return code() };
    let Ok(old_pk) = crate::crypto::PublicKey::from_wire(&old, row.pubkey.as_deref()) else { return code() };
    if !verify_lines_with(&old_pk, &lines, &prior.sig) {
        return code();
    }
    if req.key == old {
        return Ok(Err(NotEnrolled::Bad(api_error(ErrorCode::Malformed, "A rotation's key is a new one: this is the key it has."))));
    }
    let holder: Option<String> = c.query_row("SELECT label FROM exec_workers WHERE key = ?1 AND state <> 'revoked'", [&req.key], |r| r.get(0)).optional()?;
    if let Some(h) = holder {
        return Ok(Err(NotEnrolled::Bad(api_error(ErrorCode::LabelTaken, format!("This key is enrolled already, as {h}.")))));
    }
    // The grant: kept, or the invite's in its place at the next revision.
    let was = grant_now(c)?;
    let grant = match serde_json::from_str::<Option<Grant>>(&inv.grant)? {
        Some(g) => Grant { revision: was.revision + 1, ..g },
        None => was,
    };
    let n = row.enrollment;
    c.execute("UPDATE exec_invites SET used_at = ?2, used_by = ?3 WHERE invite_id = ?1", params![inv.id, at, worker.hex()])?;
    c.execute(
        "UPDATE exec_workers SET key = ?2, pubkey = ?3, enrollment = ?4, connection = 0, session_id = NULL, grant_json = ?5, obs_quality = 'unknown', updated_at = ?6 WHERE worker_id = ?1",
        params![worker.hex(), req.key, pubkey, i64::from(n + 1), serde_json::to_string(&grant)?, at],
    )?;
    worker_keys(c, worker, Some((n, Some(&old), row.pubkey.as_deref())), n + 1, &req.key, pubkey, at)?;
    move_enrollment(c, worker, n, n + 1, true, at)?;
    // The earlier enrollment's run tokens die with the rotation.
    crate::control::agent_api::revoke_worker(c, worker, at)?;
    audit(c, &cs::worker_principal(worker), "rotate", &cs::worker_principal(worker), None, at)?;
    Ok(Ok(Done { control, authority, worker, enrollment: n + 1, grant, rotated: true }))
}

/// `exec_worker_keys`: `key` (and optional `pubkey`) at `enrollment`, and the
/// one before it (`retired`: its enrollment, key, and pubkey as the worker row
/// had them) marked retired now.
pub(crate) fn worker_keys(
    c: &Connection,
    worker: WorkerId,
    retired: Option<(EnrollmentGen, Option<&str>, Option<&str>)>,
    enrollment: EnrollmentGen,
    key: &str,
    pubkey: Option<&str>,
    at: &str,
) -> Result<()> {
    if let Some((n, old, old_pub)) = retired {
        // A row the table missed (made before it): kept now, to be retired.
        if let Some(old) = old {
            c.execute("INSERT OR IGNORE INTO exec_worker_keys (worker_id, enrollment, key, pubkey) VALUES (?1, ?2, ?3, ?4)", params![worker.hex(), i64::from(n), old, old_pub])?;
        }
        c.execute("UPDATE exec_worker_keys SET retired_at = ?3 WHERE worker_id = ?1 AND enrollment = ?2 AND retired_at IS NULL", params![worker.hex(), i64::from(n), at])?;
    }
    c.execute(
        "INSERT INTO exec_worker_keys (worker_id, enrollment, key, pubkey) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (worker_id, enrollment) DO UPDATE SET key = excluded.key, pubkey = excluded.pubkey, retired_at = NULL",
        params![worker.hex(), i64::from(enrollment), key, pubkey],
    )?;
    Ok(())
}

/// An enrollment's commands and principal stream kept apart under
/// its own name (`worker:<id>#<n>` or `provider:<id>#<n>`), so the next starts
/// at `cmd_seq` 1 and principal `seq` 1. Attempt streams go on.
pub(crate) fn archive_principal(c: &Connection, live: &str, n: EnrollmentGen) -> Result<()> {
    let old = format!("{live}#{n}");
    c.execute("UPDATE exec_outbox SET principal = ?2 WHERE principal = ?1", params![live, old])?;
    for t in ["exec_events", "exec_cursors"] {
        c.execute(&format!("UPDATE {t} SET principal = ?2 WHERE principal = ?1 AND stream IN ('principal', 'principal!conflict')"), params![live, old])?;
    }
    Ok(())
}

fn archive(c: &Connection, worker: WorkerId, n: EnrollmentGen) -> Result<()> {
    archive_principal(c, &cs::worker_principal(worker), n)
}

/// A worker's live work moves from enrollment `from` to `to`: with
/// `archive`, the old enrollment's stream is kept apart and every unacked
/// command whose attempt isn't Ended (or that has
/// none) is moved back, not copied, in its old order from `cmd_seq` 1, its
/// `command_id` kept; one for an Ended attempt is void.
/// Every attempt on the worker that isn't Ended moves to `to`, whether or
/// not a command moved with it; with `archive` its observation is
/// `unknown {unreconciled}` until the new enrollment's Register.
pub fn move_enrollment(c: &Connection, worker: WorkerId, from: EnrollmentGen, to: EnrollmentGen, archive_old: bool, at: &str) -> Result<usize> {
    let live = cs::worker_principal(worker);
    let mut moved = 0;
    if archive_old {
        let pending: Vec<(String, Option<String>, Option<u32>)> = {
            let mut st = c.prepare("SELECT command_id, run_id, n FROM exec_outbox WHERE principal = ?1 AND state = 'pending' ORDER BY cmd_seq")?;
            st.query_map([&live], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?
        };
        let mut moving = Vec::new();
        for (id, run, n) in pending {
            let ended = match (run, n) {
                (Some(run), Some(n)) => {
                    c.query_row("SELECT phase FROM exec_attempts WHERE run_id = ?1 AND n = ?2", params![run, n], |r| r.get::<_, String>(0)).optional()?.is_none_or(|p| p == "ended")
                }
                _ => false,
            };
            if ended {
                c.execute("UPDATE exec_outbox SET state = 'void' WHERE command_id = ?1", [&id])?;
            } else {
                moving.push(id);
            }
        }
        archive(c, worker, from)?;
        for (i, id) in moving.iter().enumerate() {
            let seq = i as i64 + 1;
            c.execute(
                "UPDATE exec_outbox
                 SET principal = ?2,
                     cmd_seq = ?3,
                     state = 'pending',
                     body = json_set(body, '$.cmd_seq', ?3),
                     superseded_body = CASE WHEN superseded_body IS NOT NULL THEN json_set(superseded_body, '$.cmd_seq', ?3) ELSE NULL END
                 WHERE command_id = ?1",
                params![id, live, seq],
            )?;
        }
        moved = moving.len();
        c.execute(
            "UPDATE exec_attempts SET enrollment = ?2, obs_quality = 'unknown', obs_reason = 'unreconciled', obs_at = ?3, updated_at = ?3 WHERE worker_id = ?1 AND phase <> 'ended'",
            params![worker.hex(), i64::from(to), at],
        )?;
    } else {
        c.execute("UPDATE exec_attempts SET enrollment = ?2, updated_at = ?3 WHERE worker_id = ?1 AND phase <> 'ended'", params![worker.hex(), i64::from(to), at])?;
    }
    Ok(moved)
}

// ---- owner commands: drain, undrain, revoke --------------------------------------------

/// `POST /api/v1/workers/{worker}/commands`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerCommand {
    pub command_id: crate::execution::ids::CommandId,
    pub action: WorkerAction,
    pub expected_enrollment: EnrollmentGen,
    #[serde(default)]
    pub reason: Option<String>,
    /// `action: "grant"`'s change.
    #[serde(default)]
    pub grant: Option<GrantChange>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerAction {
    Drain,
    Undrain,
    Revoke,
    /// (M3) Change its grant.
    Grant,
}

async fn command_route(State(shared): State<Shared>, Path(worker): Path<String>, body: Bytes) -> Response {
    let cmd: WorkerCommand = match serde_json::from_slice(&body) {
        Ok(c) => c,
        Err(e) => return error(api_error(ErrorCode::Malformed, format!("That isn't a worker command: {e}."))),
    };
    let sh = shared.clone();
    let res = tokio::task::spawn_blocking(move || command(&sh, &worker, &cmd)).await;
    match res {
        Ok(Ok(v)) => (StatusCode::OK, [(axum::http::header::CONTENT_TYPE, "application/json")], v).into_response(),
        Ok(Err(e)) => error(e),
        Err(e) => error(unavailable("a worker command", &anyhow!("{e}"))),
    }
}

/// A worker by its ID or label, the live one first.
pub fn worker_named(c: &Connection, name: &str) -> Result<Option<WorkerId>> {
    let id: Option<String> = match WorkerId::parse(name.trim()) {
        Ok(w) => Some(w.hex()),
        Err(_) => c.query_row("SELECT worker_id FROM exec_workers WHERE label = ?1 ORDER BY state = 'revoked', updated_at DESC LIMIT 1", [name.trim()], |r| r.get(0)).optional()?,
    };
    id.map(|i| WorkerId::parse(&i).map_err(|e| anyhow!("{e}"))).transpose()
}

/// Drain, undrain or revoke, checked against the enrollment the
/// owner saw, once per command ID (`exec_owner_commands`), in one
/// transaction with its audit and the command to the worker. Revoke also
/// moves the worker's attempts (A22, A3) in that transaction. The answer is
/// the worker's view, as JSON.
pub fn command(shared: &Shared, name: &str, cmd: &WorkerCommand) -> std::result::Result<String, ApiError> {
    let mut body = json!({ "action": cmd.action, "expected_enrollment": cmd.expected_enrollment, "reason": cmd.reason });
    if let Some(g) = &cmd.grant {
        body["grant"] = json!(g);
    }
    let digest = crate::record::hex::encode(&sha2::Sha256::digest(serde_json::to_vec(&body).unwrap_or_default()));
    let mut core = shared.lock();
    // The answer is the worker's full view, as the owner routes give it.
    let (links, now) = (core.workers.clone(), core.clock.wall());
    let res = core.commit(&[Who::Hub, Who::Owner], |tx, s| {
        let c = tx.conn();
        let Some(worker) = worker_named(c, name)? else { return Err(refused(ErrorCode::NotFound, format!("There's no worker {}.", name.trim()))) };
        let subject = cs::worker_principal(worker);
        let had: Option<(String, String, String)> = c
            .query_row("SELECT subject, digest, response FROM exec_owner_commands WHERE principal = 'owner' AND command_id = ?1", [cmd.command_id.hex()], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?;
        if let Some((sub, d, response)) = had {
            if sub == subject && d == digest {
                return Ok((worker, Vec::new(), response, false));
            }
            return Err(refused(ErrorCode::RequestConflict, "This command ID was used for another command: make a new one."));
        }
        let Some(row) = cs::worker(c, worker)? else { return Err(refused(ErrorCode::NotFound, format!("There's no worker {}.", name.trim()))) };
        let (kind, enrollment): (String, i64) = c.query_row("SELECT kind, enrollment FROM exec_workers WHERE worker_id = ?1", [worker.hex()], |r| Ok((r.get(0)?, r.get(1)?)))?;
        // The hub's own worker takes a grant (its pools), never a drain or revoke here.
        if kind == "embedded" && cmd.action != WorkerAction::Grant {
            return Err(refused(ErrorCode::InvalidState, format!("{} is this hub's own worker: it can't be drained or revoked here.", row.label)));
        }
        if enrollment != i64::from(cmd.expected_enrollment) {
            let mut e = api_error(
                ErrorCode::StaleRevision,
                format!("{} enrolled again since enrollment {}: it's at {enrollment} now. Look again first.", row.label, cmd.expected_enrollment),
            );
            e.revision = Some(enrollment as u64);
            return Err(Refused(e).into());
        }
        let state: String = c.query_row("SELECT state FROM exec_workers WHERE worker_id = ?1", [worker.hex()], |r| r.get(0))?;
        let at = crate::time::now_ms();
        let reason = cmd.reason.clone().unwrap_or_default();
        let principal = cs::worker_principal(worker);
        let mut ended_attempts = Vec::new();
        match (cmd.action, state.as_str()) {
            (_, "revoked") => return Err(refused(ErrorCode::InvalidState, format!("{} is revoked.", row.label))),
            (WorkerAction::Drain, "draining") | (WorkerAction::Undrain, "active") => {}
            (WorkerAction::Drain, _) => {
                c.execute("UPDATE exec_workers SET state = 'draining', updated_at = ?2 WHERE worker_id = ?1", params![worker.hex(), at])?;
                cs::outbox_push(c, &principal, Lane::Control, None, None, Command::Drain(wire::Drain { reason: reason.clone() }), &at)?;
            }
            (WorkerAction::Undrain, "draining") => {
                c.execute("UPDATE exec_workers SET state = 'active', updated_at = ?2 WHERE worker_id = ?1", params![worker.hex(), at])?;
                cs::outbox_push(c, &principal, Lane::Control, None, None, Command::Undrain, &at)?;
            }
            (WorkerAction::Undrain, _) => return Err(refused(ErrorCode::InvalidState, format!("{} isn't draining.", row.label))),
            (WorkerAction::Grant, _) => {
                // Under the lock, the pools named exist; the revision
                // is the stored one + 1; the change-feed trigger raises the worker's
                // revision and writes its change rows. Runs already placed
                // keep going: a narrowed grant ends nothing.
                let Some(change) = &cmd.grant else { return Err(refused(ErrorCode::InvalidSpec, "Say what the grant is (grant).")) };
                let was: String = c.query_row("SELECT grant_json FROM exec_workers WHERE worker_id = ?1", [worker.hex()], |r| r.get(0))?;
                let was: Grant = serde_json::from_str(&was).map_err(|e| anyhow!("{}'s grant isn't one: {e}", row.label))?;
                let now = change.apply(&was);
                check_grant(c, &now, &was.pools)?;
                c.execute("UPDATE exec_workers SET grant_json = ?2, updated_at = ?3 WHERE worker_id = ?1", params![worker.hex(), serde_json::to_string(&now)?, at])?;
            }
            (WorkerAction::Revoke, _) => {
                if reason.trim().is_empty() {
                    return Err(refused(ErrorCode::InvalidSpec, "Say why it's revoked (--reason)."));
                }
                // What it had pending dies; Revoke itself goes on the exchange that waits now.
                c.execute("UPDATE exec_outbox SET state = 'void' WHERE principal = ?1 AND state = 'pending'", [&principal])?;
                cs::outbox_push(c, &principal, Lane::Control, None, None, Command::Revoke(wire::Revoke { reason: reason.clone() }), &at)?;
                c.execute(
                    "UPDATE exec_workers SET state = 'revoked', session_id = NULL,
                       owner_revoked = CASE WHEN kind = 'sandbox' THEN 1 ELSE owner_revoked END,
                       updated_at = ?2 WHERE worker_id = ?1",
                    params![worker.hex(), at],
                )?;
                // Its runs' tokens die with it .
                crate::control::agent_api::revoke_worker(c, worker, &at)?;
                // Its rotation invite dies with it.
                c.execute("UPDATE exec_invites SET used_at = ?2, used_by = 'revoked' WHERE rotates = ?1 AND used_at IS NULL", params![worker.hex(), at])?;
                ended_attempts.extend(revoked(tx, s, worker)?);
                // Revoking fences its runtime instance, which is
                // isolation proof: every held attempt on it lets go of its
                // allocations and its workspace lock, in this transaction.
                for a in cs::held_on_worker(tx.conn(), worker)? {
                    cs::release_held(tx.conn(), a, &at)?;
                }
                release_duplicates(tx.conn(), worker, &at)?;
            }
        }
        let c = tx.conn();
        let action = match cmd.action {
            WorkerAction::Drain => "drain",
            WorkerAction::Undrain => "undrain",
            WorkerAction::Revoke => "revoke",
            WorkerAction::Grant => "grant",
        };
        audit(c, "owner", action, &subject, cmd.reason.as_deref(), &at)?;
        let view = serde_json::to_string(&crate::control::views::worker_view(c, worker, &links, &now)?.ok_or_else(|| anyhow!("worker {worker} wasn't kept"))?)?;
        c.execute(
            "INSERT INTO exec_owner_commands (principal, command_id, subject, digest, response, created_at) VALUES ('owner', ?1, ?2, ?3, ?4, ?5)",
            params![cmd.command_id.hex(), subject, digest, view, at],
        )?;
        Ok((worker, ended_attempts, view, true))
    });
    match res {
        Ok(((worker, ended_attempts, view, fresh), _)) => {
            if fresh {
                let links = core.workers.clone();
                for me in &ended_attempts {
                    core.runs.clear_offer_queued(*me);
                    links.clear_offer_tracking(*me);
                    core.runs.changed(me.run);
                }
                core.runs.outbox.notify_waiters();
                core.runs.wake();
                // The host follower looks again: a revoked worker's Rex is a
                // basic host once its attempts have ended.
                if cmd.action == WorkerAction::Revoke {
                    core.terminal_streams.close_for_worker(worker);
                    core.rex_hosts_changed.notify_one();
                    let cleared = core.live.clear_worker(worker);
                    if !cleared.is_empty() {
                        core.live_changed_for(&cleared);
                        for d in cleared {
                            let _ = core.events.send(json!({ "type": "docket", "docket": d }));
                        }
                    }
                }
                drop(core);
                if cmd.action == WorkerAction::Revoke {
                    links.forget(worker);
                }
                links.poke(&cs::worker_principal(worker));
                say!("workers: {} {:?}", worker.short(), cmd.action);
            }
            Ok(view)
        }
        Err(e) => Err(as_api("a worker command", e)),
    }
}

/// A revoked worker's attempts: what was offered, reserved
/// or preparing ends `not_started` (A3, `worker_revoked`, queued again);
/// a live one goes Unknown (A22, `worker_revoked`) until stop proof, an
/// owner, or the worker enrolled again and reconciled shows where it is.
pub(crate) fn revoked(tx: &mut crate::store::Tx<'_>, s: &mut crate::hub::Signer<'_>, worker: WorkerId) -> Result<Vec<AttemptRef>> {
    let live: Vec<(String, u32)> = {
        let c = tx.conn();
        let mut st = c.prepare("SELECT run_id, n FROM exec_attempts WHERE worker_id = ?1 AND phase NOT IN ('ended', 'unknown', 'quarantined') ORDER BY created_at")?;
        st.query_map([worker.hex()], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut moved = Vec::new();
    for (run, n) in live {
        let me = AttemptRef { run: RunId::parse(&run).map_err(|e| anyhow!("{e}"))?, n };
        let (Some(r), Some(a)) = (cs::run(tx.conn(), me.run)?, cs::attempt(tx.conn(), me)?) else { continue };
        let (event, fx) = match a.phase {
            AttemptPhase::Offered | AttemptPhase::Reserved | AttemptPhase::Preparing => {
                (Event::Revoked, Effects { end: Some(End { retryable: true, ..End::new(Outcome::NotStarted, ReasonCode::WorkerRevoked) }), ..Default::default() })
            }
            _ => (Event::Reconcile(Evidence::Doubt), Effects { reason: Some(ReasonCode::WorkerRevoked), ..Default::default() }),
        };
        match tr::step(&a.attempt(), &event, Actor::Observer) {
            Ok(step) => {
                admit::apply(tx, s, &r, &a, step, fx)?;
                moved.push(me);
            }
            Err(e) => say!("workers: {me} stays {:?} as its worker is revoked: {:?}", a.phase, e.reason),
        }
    }
    Ok(moved)
}

/// A worker quarantined because it shared a Rex with `revoked` is
/// active again once no other live worker drives one of its runtimes.
fn release_duplicates(c: &Connection, revoked: WorkerId, at: &str) -> Result<()> {
    let mine = runtimes_of(c, revoked)?;
    if mine.is_empty() {
        return Ok(());
    }
    let mut st = c.prepare("SELECT worker_id FROM exec_workers WHERE state = 'quarantined' AND worker_id <> ?1")?;
    let others: Vec<String> = st.query_map([revoked.hex()], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    for o in others {
        let w = WorkerId::parse(&o).map_err(|e| anyhow!("{e}"))?;
        let theirs = runtimes_of(c, w)?;
        if theirs.is_disjoint(&mine) {
            continue;
        }
        // Still a duplicate of another live worker: it stays.
        let mut still = false;
        let mut st = c.prepare("SELECT worker_id FROM exec_workers WHERE state <> 'revoked' AND worker_id NOT IN (?1, ?2)")?;
        let live: Vec<String> = st.query_map(params![w.hex(), revoked.hex()], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        for l in live {
            if !runtimes_of(c, WorkerId::parse(&l).map_err(|e| anyhow!("{e}"))?)?.is_disjoint(&theirs) {
                still = true;
            }
        }
        if !still {
            c.execute("UPDATE exec_workers SET state = 'active', updated_at = ?2 WHERE worker_id = ?1", params![o, at])?;
            for i in &theirs {
                c.execute(
                    "INSERT INTO exec_runtimes (runtime, instance, worker_id, seen_at) VALUES ('rex', ?1, ?2, ?3) ON CONFLICT (runtime, instance) DO UPDATE SET worker_id = ?2, seen_at = ?3",
                    params![i, o, at],
                )?;
            }
            audit(c, "control", "resolve", &cs::worker_principal(w), Some("the worker it shared a Rex with was revoked"), at)?;
        }
    }
    Ok(())
}

/// The Rex installations a worker last said it drives (its capabilities),
/// and those `exec_runtimes` names it for.
pub fn runtimes_of(c: &Connection, w: WorkerId) -> Result<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    let caps: Option<String> = c.query_row("SELECT capabilities FROM exec_workers WHERE worker_id = ?1", [w.hex()], |r| r.get(0)).optional()?.flatten();
    if let Some(caps) = caps {
        let v: Value = serde_json::from_str(&caps).context("a worker's capabilities")?;
        out.extend(v["runtimes"].as_array().into_iter().flatten().filter_map(|r| r["instance"].as_str()).filter(|i| !i.is_empty()).map(str::to_string));
    }
    let mut st = c.prepare("SELECT instance FROM exec_runtimes WHERE worker_id = ?1")?;
    out.extend(st.query_map([w.hex()], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?);
    Ok(out)
}

/// Read a code the owner pasted: a code, or nothing.
pub fn check_code(code: &str) -> Result<(String, String)> {
    match parse_code(code) {
        Some((s, f)) => Ok((s.to_string(), f.to_string())),
        None => bail!("that isn't an invite code: it looks like {INVITE_PREFIX}<43 characters>.<32 hex digits>"),
    }
}

// ---- centralized per-worker config (`GET`/`PATCH /api/v1/workers/{worker}/config`) -----

/// Response payload for `GET` and `PATCH /api/v1/workers/{worker}/config`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkerConfigView {
    pub worker: WorkerId,
    pub label: String,
    pub revision: u64,
    pub desired: WorkerConfig,
    pub report: Option<WorkerConfigReport>,
    pub effective: WorkerConfig,
    pub locked_keys: BTreeSet<String>,
    pub capabilities: Option<Capabilities>,
}

/// Request body for `PATCH /api/v1/workers/{worker}/config`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchWorkerConfig {
    pub expected_revision: u64,
    #[serde(default)]
    pub command_id: Option<crate::execution::ids::CommandId>,
    pub patch: serde_json::Map<String, Value>,
}

fn build_config_view(c: &Connection, worker: WorkerId) -> Result<Option<WorkerConfigView>> {
    type Row = (String, Option<String>, Option<String>, Option<String>);
    let row: Option<Row> = c
        .query_row("SELECT label, capabilities, config_json, config_report_json FROM exec_workers WHERE worker_id = ?1", [worker.hex()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .optional()?;
    let Some((label, caps_raw, cfg_raw, rep_raw)) = row else { return Ok(None) };
    let desired: WorkerConfig = cfg_raw.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    let report: Option<WorkerConfigReport> = rep_raw.and_then(|s| serde_json::from_str(&s).ok());
    let capabilities: Option<Capabilities> = caps_raw.and_then(|s| serde_json::from_str(&s).ok());
    let local = report.as_ref().map(|r| r.local.clone()).unwrap_or_default();
    let locked_keys = report.as_ref().map(|r| r.locked_keys.clone()).unwrap_or_default();
    let slots_ceiling = report.as_ref().and_then(|r| r.slots_ceiling);
    let effective = WorkerConfig::resolve(&local, Some(&desired), &locked_keys, slots_ceiling);
    Ok(Some(WorkerConfigView { worker, label, revision: desired.revision, desired, report, effective, locked_keys, capabilities }))
}

fn apply_config_patch(base: &WorkerConfig, patch: &serde_json::Map<String, Value>) -> Result<WorkerConfig> {
    let mut next = base.clone();
    for (k, v) in patch {
        if !WORKER_CONFIG_KEYS.contains(&k.as_str()) {
            return Err(refused(ErrorCode::InvalidSpec, format!("Unknown worker config key {k:?}. Allowed keys: {}.", WORKER_CONFIG_KEYS.join(", "))));
        }
        match k.as_str() {
            "slots" => {
                next.slots = if v.is_null() {
                    None
                } else {
                    let n = v.as_u64().ok_or_else(|| refused(ErrorCode::InvalidSpec, "slots must be an integer or null."))?;
                    Some(u32::try_from(n).map_err(|_| refused(ErrorCode::InvalidSpec, "slots is out of range."))?)
                };
            }
            "min_disk_mb" => {
                next.min_disk_mb = if v.is_null() { None } else { Some(v.as_u64().ok_or_else(|| refused(ErrorCode::InvalidSpec, "min_disk_mb must be an integer or null."))?) };
            }
            "register_deadline_s" => {
                next.register_deadline_s =
                    if v.is_null() { None } else { Some(v.as_u64().ok_or_else(|| refused(ErrorCode::InvalidSpec, "register_deadline_s must be an integer or null."))?) };
            }
            "rex" => {
                next.rex = if v.is_null() {
                    None
                } else {
                    Some(v.as_str().ok_or_else(|| refused(ErrorCode::InvalidSpec, "rex must be a string (auto, api, or cli) or null."))?.trim().to_ascii_lowercase())
                };
            }
            "power_keep_awake" => {
                next.power_keep_awake =
                    if v.is_null() { None } else { Some(v.as_bool().ok_or_else(|| refused(ErrorCode::InvalidSpec, "power_keep_awake must be a boolean or null."))?) };
            }
            "power_on_battery" => {
                next.power_on_battery =
                    if v.is_null() { None } else { Some(v.as_bool().ok_or_else(|| refused(ErrorCode::InvalidSpec, "power_on_battery must be a boolean or null."))?) };
            }
            "checkouts" => {
                if v.is_null() {
                    next.checkouts = None;
                } else {
                    let obj = v.as_object().ok_or_else(|| refused(ErrorCode::InvalidSpec, "checkouts must be an object mapping owner/name to path (or null)."))?;
                    let mut map = std::collections::BTreeMap::new();
                    for (repo, path_val) in obj {
                        if path_val.is_null() {
                            continue;
                        }
                        let path =
                            path_val.as_str().ok_or_else(|| refused(ErrorCode::InvalidSpec, format!("checkout path for {repo:?} must be a string or null.")))?.trim().to_string();
                        map.insert(repo.trim().to_ascii_lowercase(), path);
                    }
                    next.checkouts = (!map.is_empty()).then_some(map);
                }
            }
            "allowed_folders" => {
                next.allowed_folders = if v.is_null() {
                    None
                } else {
                    let arr = v.as_array().ok_or_else(|| refused(ErrorCode::InvalidSpec, "allowed_folders must be an array of paths or null."))?;
                    let mut list = Vec::with_capacity(arr.len());
                    for item in arr {
                        let s = item.as_str().ok_or_else(|| refused(ErrorCode::InvalidSpec, "allowed_folders entries must be strings."))?.trim().to_string();
                        list.push(s);
                    }
                    Some(list)
                };
            }
            "path_dirs" => {
                next.path_dirs = if v.is_null() {
                    None
                } else {
                    let arr = v.as_array().ok_or_else(|| refused(ErrorCode::InvalidSpec, "path_dirs must be an array of paths or null."))?;
                    let mut list = Vec::with_capacity(arr.len());
                    for item in arr {
                        let s = item.as_str().ok_or_else(|| refused(ErrorCode::InvalidSpec, "path_dirs entries must be strings."))?.trim().to_string();
                        list.push(s);
                    }
                    Some(list)
                };
            }
            "report_unmanaged" => {
                next.report_unmanaged =
                    if v.is_null() { None } else { Some(v.as_bool().ok_or_else(|| refused(ErrorCode::InvalidSpec, "report_unmanaged must be a boolean or null."))?) };
            }
            _ => unreachable!("checked against WORKER_CONFIG_KEYS"),
        }
    }
    if let Err(msg) = next.validate() {
        return Err(refused(ErrorCode::InvalidSpec, msg));
    }
    Ok(next)
}

async fn config_get_route(State(shared): State<Shared>, Path(worker): Path<String>) -> Response {
    let sh = shared.clone();
    match tokio::task::spawn_blocking(move || get_config(&sh, &worker)).await {
        Ok(Ok(view)) => axum::Json(view).into_response(),
        Ok(Err(e)) => error(e),
        Err(e) => error(unavailable("reading worker config", &anyhow!("{e}"))),
    }
}

async fn config_patch_route(State(shared): State<Shared>, Path(worker): Path<String>, body: Bytes) -> Response {
    let req: PatchWorkerConfig = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return error(api_error(ErrorCode::Malformed, format!("That isn't a worker config patch: {e}."))),
    };
    let sh = shared.clone();
    match tokio::task::spawn_blocking(move || patch_config(&sh, &worker, &req)).await {
        Ok(Ok(json_body)) => (StatusCode::OK, [(axum::http::header::CONTENT_TYPE, "application/json")], json_body).into_response(),
        Ok(Err(e)) => error(e),
        Err(e) => error(unavailable("updating worker config", &anyhow!("{e}"))),
    }
}

/// `GET /api/v1/workers/{worker}/config`.
pub fn get_config(shared: &Shared, name: &str) -> std::result::Result<WorkerConfigView, ApiError> {
    let core = shared.lock();
    let c = core.store.conn();
    let Some(worker) = worker_named(c, name).map_err(|e| unavailable("reading worker", &e))? else {
        return Err(api_error(ErrorCode::NotFound, format!("There's no worker {}.", name.trim())));
    };
    build_config_view(c, worker).map_err(|e| unavailable("reading worker config", &e))?.ok_or_else(|| api_error(ErrorCode::NotFound, format!("There's no worker {}.", name.trim())))
}

/// `PATCH /api/v1/workers/{worker}/config`: CAS on `expected_revision`, optional
/// `command_id` idempotency, validates keys/bounds, persists `config_json`,
/// audits `config`, and wakes the worker link immediately.
pub fn patch_config(shared: &Shared, name: &str, req: &PatchWorkerConfig) -> std::result::Result<String, ApiError> {
    let digest =
        crate::record::hex::encode(&sha2::Sha256::digest(serde_json::to_vec(&json!({ "expected_revision": req.expected_revision, "patch": req.patch })).unwrap_or_default()));
    let mut core = shared.lock();
    let at = crate::time::now_ms();
    let res = core.store.write(|tx| {
        let c = tx.conn();
        let Some(worker) = worker_named(c, name)? else {
            return Err(refused(ErrorCode::NotFound, format!("There's no worker {}.", name.trim())));
        };
        let subject = cs::worker_principal(worker);
        if let Some(cmd_id) = req.command_id {
            let had: Option<(String, String, String)> = c
                .query_row("SELECT subject, digest, response FROM exec_owner_commands WHERE principal = 'owner' AND command_id = ?1", [cmd_id.hex()], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .optional()?;
            if let Some((sub, d, response)) = had {
                if sub == subject && d == digest {
                    return Ok((worker, response, false));
                }
                return Err(refused(ErrorCode::RequestConflict, "This command ID was used for another command: make a new one."));
            }
        }
        let Some(row) = cs::worker(c, worker)? else {
            return Err(refused(ErrorCode::NotFound, format!("There's no worker {}.", name.trim())));
        };
        if row.state == "revoked" {
            return Err(refused(ErrorCode::InvalidState, format!("{} is revoked.", row.label)));
        }
        let cur = cs::worker_config(c, worker)?;
        if cur.revision != req.expected_revision {
            let mut e = api_error(
                ErrorCode::StaleRevision,
                format!("{}'s configuration changed since revision {}: it's at {} now. Reload and try again.", row.label, req.expected_revision, cur.revision),
            );
            e.revision = Some(cur.revision);
            return Err(Refused(e).into());
        }
        let mut next = apply_config_patch(&cur, &req.patch)?;
        next.revision = cur.revision + 1;
        let next_json = serde_json::to_string(&next)?;
        c.execute("UPDATE exec_workers SET config_json = ?2, updated_at = ?3 WHERE worker_id = ?1", params![worker.hex(), next_json, at])?;
        let keys: Vec<&str> = req.patch.keys().map(String::as_str).collect();
        let summary = if keys.is_empty() { format!("rev {}", next.revision) } else { format!("rev {}: {}", next.revision, keys.join(", ")) };
        audit(c, "owner", "config", &subject, Some(&summary), &at)?;
        let view = build_config_view(c, worker)?.ok_or_else(|| anyhow!("worker {worker} missing after config update"))?;
        let response = serde_json::to_string(&view)?;
        if let Some(cmd_id) = req.command_id {
            c.execute(
                "INSERT INTO exec_owner_commands (principal, command_id, subject, digest, response, created_at) VALUES ('owner', ?1, ?2, ?3, ?4, ?5)",
                params![cmd_id.hex(), subject, digest, response, at],
            )?;
        }
        Ok((worker, response, true))
    });
    match res {
        Ok((worker, response, fresh)) => {
            if fresh {
                let links = core.workers.clone();
                core.runs.outbox.notify_waiters();
                core.runs.wake();
                drop(core);
                links.poke(&cs::worker_principal(worker));
                say!("workers: {} config updated", worker.short());
            }
            Ok(response)
        }
        Err(e) => Err(as_api("updating worker config", e)),
    }
}

/// Request body for `POST /api/v1/workers/{worker}/adopt`.
#[derive(Clone, Debug, Deserialize)]
pub struct AdoptPaneRequest {
    pub block: String,
    pub docket: String,
    #[serde(default)]
    pub app: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
}

async fn adopt_pane_route(State(shared): State<Shared>, Path(worker): Path<String>, body: Bytes) -> Response {
    let req: AdoptPaneRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return error(api_error(ErrorCode::Malformed, format!("That isn't an adopt request: {e}."))),
    };
    let sh = shared.clone();
    match tokio::task::spawn_blocking(move || adopt_pane(&sh, &worker, &req)).await {
        Ok(Ok(v)) => axum::Json(v).into_response(),
        Ok(Err(e)) => error(e),
        Err(e) => error(unavailable("adopting pane", &anyhow!("{e}"))),
    }
}

/// `POST /api/v1/workers/{worker}/adopt`: explicitly join a hand-opened (or
/// already auto-adopted) remote pane on `worker` onto a target Studio docket.
pub fn adopt_pane(shared: &Shared, name: &str, req: &AdoptPaneRequest) -> std::result::Result<Value, ApiError> {
    let block = req.block.trim();
    let docket = crate::normalize(&req.docket);
    if block.is_empty() {
        return Err(api_error(ErrorCode::InvalidSpec, "block is required."));
    }
    if docket.is_empty() {
        return Err(api_error(ErrorCode::InvalidSpec, "docket is required."));
    }
    let mut core = shared.lock();
    let at = crate::time::now_ms();
    let Some(st) = core.store.state(&docket).map_err(|e| unavailable("reading docket", &e))? else {
        return Err(api_error(ErrorCode::NotFound, format!("There's no docket {docket}.")));
    };
    if !st.is_open() {
        return Err(api_error(ErrorCode::InvalidState, format!("{docket} is {}: reopen it first.", st.status.replace('_', " "))));
    }
    if let Some(h) = &st.hold {
        return Err(api_error(ErrorCode::InvalidState, format!("{docket} is on hold ({h}): resume it first.")));
    }
    let is_build_task = core.store.build_task(&docket).map_err(|e| unavailable("reading build task", &e))?.is_some();
    if is_build_task || matches!(st.protocol.as_str(), "build" | "review") {
        let proto = if is_build_task || st.protocol == "build" { "Build" } else { "Review" };
        return Err(api_error(ErrorCode::InvalidState, format!("{docket} is {proto}'s: {proto} puts its own agents on it.")));
    }
    let res = core.store.write(|tx| {
        let c = tx.conn();
        let Some(worker) = worker_named(c, name)? else {
            return Err(refused(ErrorCode::NotFound, format!("There's no worker {}.", name.trim())));
        };
        let Some(row) = cs::worker(c, worker)? else {
            return Err(refused(ErrorCode::NotFound, format!("There's no worker {}.", name.trim())));
        };
        let trust_owner = cs::worker_grant(c, worker)?.is_some_and(|g| g.trust == crate::execution::worker::TrustClass::Owner);
        if row.state == "revoked" || row.kind != "host" || !trust_owner {
            return Err(refused(ErrorCode::InvalidState, format!("{} cannot adopt local panes.", row.label)));
        }
        let existing: Option<(String, u32, String, String, String)> = c
            .query_row("SELECT binding_id, generation, app, label, docket FROM exec_adopted_panes WHERE worker_id = ?1 AND block = ?2", params![worker.hex(), block], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .optional()?;
        let (binding, generation, app, label, old_docket) = match existing {
            Some((bid_s, cur_gen, cur_app, cur_label, cur_docket)) => {
                let bid = crate::execution::ids::BindingId::parse(&bid_s).unwrap_or_else(|_| crate::execution::ids::BindingId(cs::new_id()));
                (bid, cur_gen + 1, req.app.clone().unwrap_or(cur_app), req.label.clone().unwrap_or(cur_label), Some(cur_docket))
            }
            None => (crate::execution::ids::BindingId(cs::new_id()), 1u32, req.app.clone().unwrap_or_else(|| "claude-code".into()), req.label.clone().unwrap_or_default(), None),
        };
        c.execute(
            "INSERT INTO exec_adopted_panes (worker_id, block, binding_id, generation, docket, app, cwd, label, created_at, ended_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, ?8, NULL)
             ON CONFLICT (worker_id, block) DO UPDATE SET
               binding_id = excluded.binding_id,
               generation = excluded.generation,
               docket = excluded.docket,
               app = excluded.app,
               label = excluded.label,
               created_at = excluded.created_at,
               ended_at = NULL",
            params![worker.hex(), block, binding.hex(), generation, docket, app, label, at],
        )?;
        let principal = cs::worker_principal(worker);
        let cmd = wire::Command::AdoptPane(wire::AdoptPane { block: block.to_string(), docket: docket.clone(), binding, generation });
        cs::outbox_push(c, &principal, Lane::Control, None, None, cmd, &at)?;
        audit(c, "owner", "adopt_pane", &principal, Some(&format!("{block} -> {docket}")), &at)?;
        Ok((worker, row.label, binding, generation, app, label, old_docket))
    });
    match res {
        Ok((worker, worker_label, binding, generation, app, label, old_docket)) => {
            let _ = core.append(
                &docket,
                "observed",
                &crate::hub::Who::Hub,
                None,
                json!({ "what": "adopted_pane", "worker": worker_label, "block": block, "app": app, "via": "adopt" }),
            );
            let existing_view = core.live.get(binding);
            let pane = if label.is_empty() { block.to_string() } else { label };
            let agent = super::live::Agent {
                binding,
                generation,
                attempt: AttemptRef { run: crate::execution::ids::RunId(binding.0), n: 0 },
                run: crate::execution::ids::RunId(binding.0),
                docket: docket.clone(),
                app,
                worker,
                worker_label: worker_label.clone(),
                block: block.to_string(),
                label: pane.clone(),
                pane,
                began_at: existing_view.as_ref().and_then(|v| v.began_at.clone()).unwrap_or_else(|| at.clone()),
                session: existing_view.as_ref().and_then(|v| v.session.clone()),
                phase: AttemptPhase::Running,
                prompt: None,
            };
            let _ = core.live.project_pane(&agent, existing_view.as_ref().and_then(|v| v.state.clone()), existing_view.and_then(|v| v.prompt));
            let mut touched = vec![docket.clone()];
            if let Some(old) = old_docket
                && old != docket
            {
                touched.push(old);
            }
            core.live_changed_for(&touched);
            for d in &touched {
                let _ = core.events.send(json!({ "type": "docket", "docket": d }));
            }
            let links = core.workers.clone();
            core.runs.outbox.notify_waiters();
            drop(core);
            links.poke(&cs::worker_principal(worker));
            Ok(json!({
                "worker": worker,
                "worker_label": worker_label,
                "block": block,
                "docket": docket,
                "binding": binding,
                "generation": generation,
            }))
        }
        Err(e) => Err(as_api("adopting pane", e)),
    }
}

#[cfg(test)]
pub(crate) mod m3;
#[cfg(test)]
mod tests;
