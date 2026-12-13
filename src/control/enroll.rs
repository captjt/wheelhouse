//! Enrollment (docs/fleet-v2.md §10.2, §10.3) and the owner's actions on
//! workers (§9.2's M2 rows): invites, `POST /worker/v1/enroll`, and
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
//! - The sandbox credential (`whsbx1.`, S5) is contract only: its check is
//!   here, with nothing that issues or takes one.
//!
//! The messages and their signed lines are here too, so the worker's side
//! (`worker::remote`) speaks them from one definition.

// The API's own error body (§3.5) is answered as it is: it isn't boxed.
#![allow(clippy::result_large_err)]

use anyhow::{Context, Result, anyhow, bail};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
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
use crate::execution::worker::{Capabilities, Grant, TrustClass};
use crate::hub::{Core, Shared, Who};
use crate::record::keys::{self, Key};

/// An invite code's prefix: secret scanning and `redact_secrets` know it.
pub const INVITE_PREFIX: &str = "whinv1_";
/// How long an invite lasts unless the owner says (§10.8).
pub const INVITE_TTL_S: u64 = 15 * 60;
/// The longest an invite may last.
pub const INVITE_TTL_MAX_S: u64 = 24 * 60 * 60;
/// The slots a host's grant allows unless the owner says.
pub const DEFAULT_SLOTS: u32 = 4;

// ---- the messages (§10.3) -------------------------------------------------------------

/// Who enrolls.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnrollKind {
    Host,
    Provider,
}

/// `POST /worker/v1/enroll`: a new worker, with its invite code and the key
/// it made (§10.3 step 2).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Enroll {
    pub v: u16,
    pub code: String,
    pub kind: EnrollKind,
    /// `ed25519:<hex>`: the key it signs its requests and receipts with.
    pub key: String,
    /// What it calls itself; the invite's label is the one kept.
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Capabilities>,
}

/// The reply (§10.3 step 3), signed with the control key over
/// [`Enrolled::signed_lines`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Enrolled {
    pub control: ControlId,
    pub authority: AuthorityGen,
    pub worker: WorkerId,
    pub enrollment: EnrollmentGen,
    pub grant: Grant,
    /// `ed25519:<hex>`: what the worker pins once its fingerprint checks.
    pub control_key: String,
    /// Base64 of the control key's Ed25519 signature.
    pub signature: String,
}

impl Enrolled {
    /// `wh-enrolled/v1`, the control ID, authority, worker, enrollment, the
    /// worker's key, and the hex SHA-256 of the invite code exactly as the
    /// `Enroll` carried it, one a line (§10.2). The code's hash binds the
    /// reply to its request: an `Enrolled` from another enrollment, replayed,
    /// never checks (V14h).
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

/// Whether `sig` (base64) is `keyid`'s signature over `lines`.
pub fn verify_lines(keyid: &str, lines: &str, sig: &str) -> bool {
    let Ok(raw) = B64.decode(sig) else { return false };
    keys::verify_by(keyid, lines.as_bytes(), &raw)
}

/// A key's fingerprint as an invite code carries it: the first 16 bytes
/// (128 bits) of the SHA-256 of its 32 public bytes, as 32 hex digits (V14b).
pub fn fingerprint(keyid: &str) -> Option<String> {
    let pk = keys::public_from_keyid(keyid)?;
    Some(crate::record::hex::encode(&sha2::Sha256::digest(pk.as_ref())[..16]))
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

// ---- the sandbox credential (S5, §10.2: contract only) ---------------------------------

/// A sandbox credential's prefix.
pub const SANDBOX_PREFIX: &str = "whsbx1.";
/// The longest a sandbox credential may last from its issue.
pub const SANDBOX_MAX_S: i64 = 15 * 60;

/// What a `whsbx1` credential says (§10.2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxClaim {
    pub v: u32,
    pub control: ControlId,
    pub provider: ProviderId,
    pub sandbox: String,
    pub worker: WorkerId,
    pub boot: crate::execution::ids::BootId,
    /// Unix seconds.
    pub exp: i64,
}

/// The worker ID a sandbox has (§10.3): the first 16 bytes of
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

/// Make a credential (for tests and the contract's examples: nothing here
/// issues one).
#[cfg(test)]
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
    /// The sandbox is gone (the provider said `SandboxGone`).
    pub gone: bool,
    /// The control plane's clock, Unix ms.
    pub now_ms: i64,
}

/// §10.2's sandbox row: the provider's signature over the payload, `exp` not
/// passed by this clock (with the 5-minute allowance), at most 15 minutes
/// from issue, the worker its derived ID, this control plane, and a sandbox
/// that isn't gone. `bearer` is the `Authorization` header's value after
/// `Bearer `.
pub fn verify_sandbox(bearer: &str, c: &SandboxCheck<'_>) -> Result<SandboxClaim> {
    let rest = bearer.trim().strip_prefix(SANDBOX_PREFIX).ok_or_else(|| anyhow!("not a sandbox credential"))?;
    let (payload, sig) = rest.split_once('.').ok_or_else(|| anyhow!("a sandbox credential is a payload and a signature"))?;
    anyhow::ensure!(payload.len() <= 2048 && sig.len() <= 128, "the sandbox credential is too long");
    let payload = B64URL.decode(payload).map_err(|_| anyhow!("its payload isn't base64url"))?;
    let sig = B64URL.decode(sig).map_err(|_| anyhow!("its signature isn't base64url"))?;
    anyhow::ensure!(keys::verify_by(c.provider_key, &sandbox_message(&payload), &sig), "the provider didn't sign this credential");
    let claim: SandboxClaim = serde_json::from_slice(&payload).map_err(|e| anyhow!("its payload isn't a sandbox claim: {e}"))?;
    anyhow::ensure!(claim.v == 1, "a sandbox credential of version {}", claim.v);
    anyhow::ensure!(claim.control == c.control, "the credential is for another control plane");
    anyhow::ensure!(claim.provider == c.provider, "the credential is another provider's");
    anyhow::ensure!(claim.worker == sandbox_worker(claim.provider, &claim.sandbox), "the credential's worker isn't its sandbox's");
    anyhow::ensure!(!c.gone, "the sandbox is gone");
    let now_s = c.now_ms.div_euclid(1000);
    let allowance = crate::fleet::wire::WINDOW_MS / 1000;
    anyhow::ensure!(claim.exp.saturating_add(allowance) >= now_s, "the credential expired");
    anyhow::ensure!(claim.exp <= now_s.saturating_add(SANDBOX_MAX_S + allowance), "the credential lasts longer than 15 minutes");
    Ok(claim)
}

// ---- the control key (§5.1) -----------------------------------------------------------

/// The hub's `exec-control` key, made once outside any transaction.
pub fn control_key(core: &mut Core) -> Result<Key> {
    core.ready_control_key()?;
    let (k, _) = core.keys.get_or_create(crate::hub::CONTROL_KEY)?;
    Ok(k.clone())
}

/// Where a worker reaches this control plane: its tailnet name when
/// `wh web` publishes it, else its loopback listener.
pub fn endpoint(core: &Core) -> String {
    if let Some(h) = &core.tailnet_host {
        return format!("https://{h}:{}", crate::tailnet::TAILNET_PORT);
    }
    crate::server::http_addr().map(|a| format!("http://{a}")).unwrap_or_default()
}

// ---- the owner's routes (§9.2) ---------------------------------------------------------

pub fn routes() -> Router<Shared> {
    Router::new().route("/api/v1/workers/invites", post(invite_route)).route("/api/v1/workers/{worker}/commands", post(command_route))
}

/// `{"error": ApiError}` with its status (§9.4).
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
    /// (M3) Owner-set labels (§19.3).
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
}

/// A grant's change (§19.2, `action: "grant"`): each field given replaces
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

/// What a grant may name, checked before it's kept (§19.2–§19.4): project
/// patterns `*`, `owner/*` or `owner/name`, label names by the pool rule,
/// at least one role, and pools this control plane defined (422
/// `invalid_spec` for any of them).
pub fn check_grant(c: &Connection, g: &Grant) -> Result<()> {
    if let Some(p) = super::pools::bad_pattern(&g.projects) {
        return Err(refused(ErrorCode::InvalidSpec, format!("{p:?} isn't a project pattern: use *, owner/* or owner/name.")));
    }
    if let Some(l) = g.labels.iter().find(|l| !super::pools::name_ok(l)) {
        return Err(refused(ErrorCode::InvalidSpec, format!("{l:?} isn't a label: 1 to 32 lowercase letters, digits and dashes.")));
    }
    if g.roles.is_empty() {
        return Err(refused(ErrorCode::InvalidSpec, "A grant allows at least one role."));
    }
    let unknown = super::pools::unknown(c, &g.pools)?;
    if !unknown.is_empty() {
        return Err(refused(ErrorCode::InvalidSpec, format!("There's no pool {}: make it first (wh pools set {}).", unknown.join(", "), unknown[0])));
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

/// §10.3 step 1: an invite for `label`, its code shown once and only its
/// secret's hash kept, with the owner's action in `exec_audit`.
pub fn invite(shared: &Shared, req: InviteRequest) -> std::result::Result<Invited, ApiError> {
    let label = req.label.trim().to_string();
    if !label_ok(&label) {
        return Err(api_error(ErrorCode::Malformed, "A worker's name is 1 to 40 letters, digits, dashes, dots or underscores."));
    }
    if req.kind == EnrollKind::Provider {
        return Err(api_error(ErrorCode::UnsupportedFeature, "Providers enroll after M5: invite a host for now."));
    }
    let grant = req.grant.unwrap_or_default().grant();
    let ttl = req.ttl_s.unwrap_or(INVITE_TTL_S);
    if !(60..=INVITE_TTL_MAX_S).contains(&ttl) {
        return Err(api_error(ErrorCode::Malformed, "An invite lasts from 1 minute to 24 hours."));
    }
    let mut core = shared.lock();
    let key = control_key(&mut core).map_err(|e| unavailable("making the control key", &e))?;
    let fp = fingerprint(&key.keyid()).ok_or_else(|| unavailable("reading the control key", &anyhow!("no fingerprint")))?;
    let endpoint = endpoint(&core);
    let (code, hash) = new_code(&fp);
    let invite = InviteId(cs::new_id());
    let now = time::OffsetDateTime::now_utc();
    let expires_at = crate::time::from_unix_ms((now.unix_timestamp_nanos() / 1_000_000) as i64 + ttl as i64 * 1000).unwrap_or_default();
    let at = crate::time::now_ms();
    let control = core
        .store
        .write(|tx| {
            let c = tx.conn();
            let control = cs::control_id(c)?;
            let taken: Option<String> = c.query_row("SELECT label FROM exec_workers WHERE label = ?1 AND state <> 'revoked'", [&label], |r| r.get(0)).optional()?;
            if taken.is_some() {
                return Err(refused(ErrorCode::LabelTaken, format!("A worker is enrolled as {label} already: pick another name, or revoke it first (wh workers revoke {label}).")));
            }
            // §19.4: an invite names pools that exist, and labels and
            // patterns as a grant command does.
            check_grant(c, &grant)?;
            c.execute(
                "INSERT INTO exec_invites (invite_id, code_hash, kind, label, grant_json, expires_at, created_at) VALUES (?1, ?2, 'host', ?3, ?4, ?5, ?6)",
                params![invite.hex(), hash, label, serde_json::to_string(&grant)?, expires_at, at],
            )?;
            audit(c, "owner", "invite", &format!("invite:{}", invite.hex()), Some(&label), &at)?;
            Ok(control)
        })
        .map_err(|e| as_api("making an invite", e))?;
    Ok(Invited { invite, code, expires_at, control: json!({ "id": control, "fingerprint": fp, "endpoint": endpoint }) })
}

/// One row of `exec_audit`.
pub fn audit(c: &Connection, principal: &str, action: &str, subject: &str, reason: Option<&str>, at: &str) -> Result<()> {
    c.execute("INSERT INTO exec_audit (at, principal, action, subject, reason) VALUES (?1, ?2, ?3, ?4, ?5)", params![at, principal, action, subject, reason])?;
    Ok(())
}

// ---- POST /worker/v1/enroll (§10.3 step 3) ---------------------------------------------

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
    if req.kind != EnrollKind::Host {
        return Err(bad(ErrorCode::UnsupportedFeature, "Providers enroll after M5."));
    }
    if keys::public_from_keyid(&req.key).is_none() {
        return Err(bad(ErrorCode::Malformed, "A worker's key is ed25519:<64 hex digits>."));
    }
    let hash = code_hash(secret);
    let mut core = shared.lock();
    let key = control_key(&mut core).map_err(|e| NotEnrolled::Bad(unavailable("making the control key", &e)))?;
    let at = crate::time::now_ms();
    let caps = req.capabilities.as_ref().map(serde_json::to_string).transpose().map_err(|e| NotEnrolled::Bad(unavailable("enrolling", &e.into())))?;
    let res = core.store.write(|tx| {
        let c = tx.conn();
        type Row = (String, String, String, String, Option<String>);
        let inv: Option<Row> = c
            .query_row("SELECT invite_id, label, grant_json, expires_at, used_at FROM exec_invites WHERE code_hash = ?1", [&hash], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .optional()?;
        let Some((invite, label, grant_json, expires_at, used_at)) = inv else { return Ok(Err(NotEnrolled::Code)) };
        if used_at.is_some() || expires_at.as_str() <= at.as_str() {
            return Ok(Err(NotEnrolled::Code));
        }
        let grant: Grant = serde_json::from_str(&grant_json)?;
        // A key that's a live worker's already is never a second worker (T07).
        let holder: Option<String> = c.query_row("SELECT label FROM exec_workers WHERE key = ?1 AND state <> 'revoked'", [&req.key], |r| r.get(0)).optional()?;
        if let Some(h) = holder {
            return Ok(Err(NotEnrolled::Bad(api_error(ErrorCode::LabelTaken, format!("This key is enrolled already, as {h}: revoke {h} first.")))));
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
                    "UPDATE exec_workers SET key = ?2, enrollment = ?3, state = 'active', grant_json = ?4, capabilities = COALESCE(?5, capabilities),
                       session_id = NULL, boot_id = NULL, inventory_rev = 0, updated_at = ?6 WHERE worker_id = ?1",
                    params![worker.hex(), req.key, enrollment as i64, grant_s, caps, at],
                )?;
                // The old enrollment's commands die with it, and its commands
                // and principal stream are kept apart under its own name
                // (`worker:<id>#<n>`): the new one starts at cmd_seq 1 and
                // principal seq 1 (V14c). Attempt streams go on.
                let live = cs::worker_principal(worker);
                let old = format!("{live}#{n}");
                c.execute("UPDATE exec_outbox SET state = 'void' WHERE principal = ?1 AND state = 'pending'", [&live])?;
                c.execute("UPDATE exec_outbox SET principal = ?2 WHERE principal = ?1", params![live, old])?;
                for t in ["exec_events", "exec_cursors"] {
                    c.execute(&format!("UPDATE {t} SET principal = ?2 WHERE principal = ?1 AND stream IN ('principal', 'principal!conflict')"), params![live, old])?;
                }
                (worker, enrollment)
            }
            None => {
                let worker = WorkerId(cs::new_id());
                c.execute(
                    "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, capabilities, created_at, updated_at)
                     VALUES (?1, 'host', ?2, ?3, 1, 'active', ?4, ?5, ?6, ?6)",
                    params![worker.hex(), label, req.key, grant_s, caps, at],
                )?;
                (worker, 1 as EnrollmentGen)
            }
        };
        c.execute("UPDATE exec_invites SET used_at = ?2, used_by = ?3 WHERE invite_id = ?1", params![invite, at, worker.hex()])?;
        // §11, S10: the Rex it drives is recorded now, so this hub's host
        // follower keeps off it and a basic start on it is refused, before
        // its first Register. One another worker holds stays theirs: the
        // Register's duplicate check judges it (I06).
        for r in req.capabilities.iter().flat_map(|c| c.runtimes.iter()).filter(|r| !r.instance.is_empty()) {
            c.execute(
                "INSERT INTO exec_runtimes (runtime, instance, worker_id, seen_at) VALUES ('rex', ?1, ?2, ?3) ON CONFLICT (runtime, instance) DO NOTHING",
                params![r.instance, worker.hex(), at],
            )?;
        }
        audit(c, &format!("invite:{invite}"), "enroll", &cs::worker_principal(worker), Some(&format!("{label}, enrollment {enrollment}")), &at)?;
        let control = cs::control_id(c)?;
        let authority = cs::authority(c)?;
        Ok(Ok((control, authority, worker, enrollment, grant)))
    });
    let (control, authority, worker, enrollment, grant) = match res {
        Ok(Ok(x)) => x,
        Ok(Err(e)) => return Err(e),
        Err(e) => return Err(NotEnrolled::Bad(unavailable("enrolling a worker", &e))),
    };
    // The host follower looks again: an enrolled worker's Rex isn't its (§11).
    core.link.foreign_changed.notify_one();
    drop(core);
    let mut e = Enrolled { control, authority, worker, enrollment, grant, control_key: key.keyid(), signature: String::new() };
    e.signature = sign_lines(&key, &e.signed_lines(&req.key, &req.code));
    say!("workers: {} enrolled (enrollment {enrollment})", worker.short());
    Ok(e)
}

// ---- owner commands: drain, undrain, revoke (§9.2) -------------------------------------

/// `POST /api/v1/workers/{worker}/commands`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerCommand {
    pub command_id: crate::execution::ids::CommandId,
    pub action: WorkerAction,
    pub expected_enrollment: EnrollmentGen,
    #[serde(default)]
    pub reason: Option<String>,
    /// `action: "grant"`'s change (§19.2).
    #[serde(default)]
    pub grant: Option<GrantChange>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerAction {
    Drain,
    Undrain,
    Revoke,
    /// (M3) Change its grant (§19.2).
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

/// §9.2: drain, undrain or revoke, checked against the enrollment the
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
                return Ok((worker, response, false));
            }
            return Err(refused(ErrorCode::RequestConflict, "This command ID was used for another command: make a new one."));
        }
        let Some(row) = cs::worker(c, worker)? else { return Err(refused(ErrorCode::NotFound, format!("There's no worker {}.", name.trim()))) };
        let (kind, enrollment): (String, i64) = c.query_row("SELECT kind, enrollment FROM exec_workers WHERE worker_id = ?1", [worker.hex()], |r| Ok((r.get(0)?, r.get(1)?)))?;
        // The hub's own worker takes a grant (its pools, §19.1), never a drain or revoke here.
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
                // §19.2: under the lock, the pools named exist; the revision
                // is the stored one + 1; §21.7's trigger raises the worker's
                // revision and writes its change rows. Runs already placed
                // keep going: a narrowed grant ends nothing.
                let Some(change) = &cmd.grant else { return Err(refused(ErrorCode::InvalidSpec, "Say what the grant is (grant).")) };
                let was: String = c.query_row("SELECT grant_json FROM exec_workers WHERE worker_id = ?1", [worker.hex()], |r| r.get(0))?;
                let was: Grant = serde_json::from_str(&was).map_err(|e| anyhow!("{}'s grant isn't one: {e}", row.label))?;
                let now = change.apply(&was);
                check_grant(c, &now)?;
                c.execute("UPDATE exec_workers SET grant_json = ?2, updated_at = ?3 WHERE worker_id = ?1", params![worker.hex(), serde_json::to_string(&now)?, at])?;
            }
            (WorkerAction::Revoke, _) => {
                if reason.trim().is_empty() {
                    return Err(refused(ErrorCode::InvalidSpec, "Say why it's revoked (--reason)."));
                }
                // What it had pending dies; Revoke itself goes on the exchange that waits now.
                c.execute("UPDATE exec_outbox SET state = 'void' WHERE principal = ?1 AND state = 'pending'", [&principal])?;
                cs::outbox_push(c, &principal, Lane::Control, None, None, Command::Revoke(wire::Revoke { reason: reason.clone() }), &at)?;
                c.execute("UPDATE exec_workers SET state = 'revoked', session_id = NULL, updated_at = ?2 WHERE worker_id = ?1", params![worker.hex(), at])?;
                revoked(tx, s, worker)?;
                // M3r1-S7: revoking fences its runtime instance, which is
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
        let view = serde_json::to_string(&crate::control::api::worker_view(c, worker, crate::worker::installed().map(|w| w.worker))?)?;
        c.execute(
            "INSERT INTO exec_owner_commands (principal, command_id, subject, digest, response, created_at) VALUES ('owner', ?1, ?2, ?3, ?4, ?5)",
            params![cmd.command_id.hex(), subject, digest, view, at],
        )?;
        Ok((worker, view, true))
    });
    match res {
        Ok(((worker, view, fresh), _)) => {
            if fresh {
                let links = core.workers.clone();
                core.runs.outbox.notify_waiters();
                core.runs.wake();
                // The host follower looks again: a revoked worker's Rex is a
                // basic host once its attempts have ended (M2-B r1, S2).
                if cmd.action == WorkerAction::Revoke {
                    core.link.foreign_changed.notify_one();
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

/// A revoked worker's attempts (§10.6 Revoke): what was offered, reserved
/// or preparing ends `not_started` (A3, `worker_revoked`, queued again);
/// a live one goes Unknown (A22, `worker_revoked`) until stop proof, an
/// owner, or the worker enrolled again and reconciled shows where it is.
fn revoked(tx: &mut crate::store::Tx<'_>, s: &mut crate::hub::Signer<'_>, worker: WorkerId) -> Result<()> {
    let live: Vec<(String, u32)> = {
        let c = tx.conn();
        let mut st = c.prepare("SELECT run_id, n FROM exec_attempts WHERE worker_id = ?1 AND phase NOT IN ('ended', 'unknown', 'quarantined') ORDER BY created_at")?;
        st.query_map([worker.hex()], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?
    };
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
            }
            Err(e) => say!("workers: {me} stays {:?} as its worker is revoked: {:?}", a.phase, e.reason),
        }
    }
    Ok(())
}

/// A worker quarantined because it shared a Rex with `revoked` (I06) is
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

#[cfg(test)]
pub(crate) mod m3;
#[cfg(test)]
mod tests;
