//! The worker transport on the control plane: `/worker/v1/register`, `exchange` and `blobs`,
//! with `enroll` from [`super::enroll`].
//!
//! - **Authentication.** A host worker signs each request with its
//!   enrolled key over `wh-worker-req/v1` and the request's lines. The
//!   signature is checked off the hub lock and the worker's row again
//!   under it; the time is within `control::wire::WINDOW_MS` (replay only);
//!   a request is taken once (`Seen`, and `fleet_seen` for POST and PUT
//!   across a restart).
//! - **Register.** At most 8 at once, then 429 with
//!   `retry_after_ms` and jitter. Negotiation, a new session and
//!   connection, the Rex installations it drives (a duplicate quarantines
//!   both workers), a verdict per attempt in its inventory, and the
//!   acks. `Welcome` is signed with the `exec-control` key.
//! - **Exchange.** One session's newest exchange answers the
//!   one waiting. Events are admitted per stream (`admit::batch`), with at
//!   most 64 held per stream past a hole; a cursor never moves across one.
//!   Commands go in lane order, control first, never left out for room.
//!   Every reply carries `x-wh-control-sig`. A waiting exchange is the
//!   heartbeat; `stale_after` without one makes its attempts `unreachable`.
//!
//! [`Links`] is what this keeps in memory per hub, beside `Core` (its own
//! locks are leaves: none is held while the hub's is taken).

// The API's own error body is answered as it is: it isn't boxed.
#![allow(clippy::result_large_err)]

use anyhow::{Result, anyhow};
use axum::Router;
use axum::body::Body;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Extension, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use serde_json::json;
use sha2::Digest as _;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::accept::api_error;
use super::admit::{self, Effects, End};
use super::enroll::{self, Enroll, NotEnrolled, error};
use super::store as cs;
use super::views::{LinkSource, RuntimeSeen};
use crate::clock::Clock;
use crate::control::wire::{Refusal, Seen, WINDOW_MS, seen_put, skew_words};
use crate::execution::codes::{ApiError, ErrorCode, Outcome, ReasonCode};
use crate::execution::ids::{AttemptRef, BindingId, BootId, ControlId, Digest, EnrollmentGen, ProviderId, SessionId, WorkerId};
use crate::execution::state::AttemptPhase;
use crate::execution::transition::{self as tr, Actor, Event, Evidence};
use crate::execution::views::LinkView;
use crate::execution::wire::{
    self, CapacityNow, Command, Coverage, ExchangeRequest, ExchangeResponse, Header, Inventory, Lane, Principal, Register, ResumeVerdict, Stream, StreamCursor, Tuning, Verdict,
    Welcome, WireCommand, WireEvent,
};
use crate::hub::{Shared, Who};
use crate::record::keys::Key;

/// The domain line a worker's request signature starts with.
pub const REQ_DOMAIN: &str = "wh-worker-req/v1";
/// Registers processed at once (cold handshakes).
pub const MAX_REGISTERS: usize = 8;
/// Events held past a hole, per stream.
pub const HOLD_MAX: usize = 64;
/// What this control plane says it can do, for the Register's negotiation.
pub const FEATURES: [&str; 16] = [
    "activation.exec_gate",
    "activation.delivery_gate",
    "inputs.v1",
    "results.v1",
    "checkpoints.v1",
    "refresh.v1",
    "checks.v1",
    "lineages.v1",
    "finish.v1",
    "subagents.v1",
    wire::TELEMETRY_FEATURE,
    wire::INTERACTIVE_FEATURE,
    wire::CONFIG_FEATURE,
    wire::UNMANAGED_FEATURE,
    wire::PQ_CRYPTO_FEATURE,
    wire::TERMINAL_FEATURE,
];

// ---- signed requests -------------------------------------------------------------------

/// The bytes a worker's request signature covers: the domain, the control
/// ID, the worker, its enrollment, the method, the path and query, the
/// time (Unix ms) and the hex SHA-256 of the body, one a line.
pub fn request_lines(control: ControlId, worker: WorkerId, enrollment: EnrollmentGen, method: &str, path: &str, time_ms: i64, body: &[u8]) -> Vec<u8> {
    request_lines_for(control, worker, enrollment, method, path, time_ms, &body_hash(body))
}

/// `request_lines` with the body named by its hex SHA-256, as the request's
/// `x-wh-content-sha256` says.
#[allow(clippy::too_many_arguments)]
pub fn request_lines_for(control: ControlId, worker: WorkerId, enrollment: EnrollmentGen, method: &str, path: &str, time_ms: i64, body_sha256: &str) -> Vec<u8> {
    format!("{REQ_DOMAIN}\n{control}\n{worker}\n{enrollment}\n{}\n{path}\n{time_ms}\n{body_sha256}", method.to_ascii_uppercase()).into_bytes()
}

/// A body's lowercase hex SHA-256.
pub fn body_hash(body: &[u8]) -> String {
    crate::record::hex::encode(&sha2::Sha256::digest(body))
}

/// The headers that sign a worker's request: the worker, the time, the
/// body's hash, and the signature.
#[allow(clippy::too_many_arguments)]
pub fn sign_request(key: &Key, control: ControlId, worker: WorkerId, enrollment: EnrollmentGen, method: &str, path: &str, body: &[u8], now_ms: i64) -> [(&'static str, String); 4] {
    use base64::Engine;
    let sig = key.sign(&request_lines(control, worker, enrollment, method, path, now_ms, body));
    [("x-wh-worker", worker.hex()), ("x-wh-time", now_ms.to_string()), (wire::CONTENT_SHA256, body_hash(body)), ("x-wh-sig", base64::engine::general_purpose::STANDARD.encode(sig))]
}

/// The bytes a provider's request signature covers: a host worker's scheme,
/// with `x-wh-provider`.
#[allow(clippy::too_many_arguments)]
pub fn provider_request_lines_for(control: ControlId, provider: ProviderId, enrollment: EnrollmentGen, method: &str, path: &str, time_ms: i64, body_sha256: &str) -> Vec<u8> {
    format!("{REQ_DOMAIN}\n{control}\n{provider}\n{enrollment}\n{}\n{path}\n{time_ms}\n{body_sha256}", method.to_ascii_uppercase()).into_bytes()
}

/// The headers that sign a provider's request (`x-wh-provider`).
#[allow(clippy::too_many_arguments)]
pub fn sign_provider_request(
    key: &Key,
    control: ControlId,
    provider: ProviderId,
    enrollment: EnrollmentGen,
    method: &str,
    path: &str,
    body: &[u8],
    now_ms: i64,
) -> [(&'static str, String); 4] {
    use base64::Engine;
    let hash = body_hash(body);
    let sig = key.sign(&provider_request_lines_for(control, provider, enrollment, method, path, now_ms, &hash));
    [("x-wh-provider", provider.hex()), ("x-wh-time", now_ms.to_string()), (wire::CONTENT_SHA256, hash), ("x-wh-sig", base64::engine::general_purpose::STANDARD.encode(sig))]
}

/// Which kind of principal authenticated a `/worker/v1/*` request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthedKind {
    Host,
    Provider(ProviderId),
    Sandbox { provider: ProviderId, sandbox: String, boot: BootId, rk: String, row_exists: bool },
}

/// A request that checked: whose, at which enrollment, with which key.
#[derive(Clone, Debug)]
pub struct Authed {
    pub worker: WorkerId,
    pub enrollment: EnrollmentGen,
    pub key: String,
    pub control: ControlId,
    pub authority: u64,
    pub label: String,
    pub kind: AuthedKind,
}

impl Authed {
    pub fn principal(&self) -> Principal {
        match &self.kind {
            AuthedKind::Provider(provider) => Principal::Provider { provider: *provider, enrollment: self.enrollment },
            AuthedKind::Host | AuthedKind::Sandbox { .. } => Principal::Worker { worker: self.worker, enrollment: self.enrollment },
        }
    }

    pub fn principal_tag(&self) -> String {
        self.principal().tag()
    }

    pub fn is_provider(&self) -> bool {
        matches!(self.kind, AuthedKind::Provider(_))
    }

    pub fn is_sandbox(&self) -> bool {
        matches!(self.kind, AuthedKind::Sandbox { .. })
    }

    fn peer_key(&self) -> PeerKey {
        match self.kind {
            AuthedKind::Provider(p) => PeerKey::Provider(p),
            AuthedKind::Host | AuthedKind::Sandbox { .. } => PeerKey::Worker(self.worker),
        }
    }
}

/// Internal key separating workers and providers in `Links`' maps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum PeerKey {
    Worker(WorkerId),
    Provider(ProviderId),
}

/// A worker's or provider's row as authentication reads it.
#[derive(Clone, Debug, PartialEq)]
struct Row {
    key: String,
    pubkey: Option<String>,
    enrollment: EnrollmentGen,
    state: String,
    kind: String,
    label: String,
    provider_id: Option<String>,
}

fn row(c: &rusqlite::Connection, w: WorkerId) -> Result<Option<Row>> {
    Ok(c.query_row("SELECT key, pubkey, enrollment, state, kind, label, provider_id FROM exec_workers WHERE worker_id = ?1", [w.hex()], |r| {
        Ok(Row {
            key: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
            pubkey: r.get(1)?,
            enrollment: r.get::<_, i64>(2)? as EnrollmentGen,
            state: r.get(3)?,
            kind: r.get(4)?,
            label: r.get(5)?,
            provider_id: r.get(6)?,
        })
    })
    .optional()?)
}

fn provider_row(c: &rusqlite::Connection, p: ProviderId) -> Result<Option<Row>> {
    Ok(c.query_row("SELECT key, pubkey, enrollment, state, kind, label FROM exec_providers WHERE provider_id = ?1", [p.hex()], |r| {
        Ok(Row { key: r.get(0)?, pubkey: r.get(1)?, enrollment: r.get::<_, i64>(2)? as EnrollmentGen, state: r.get(3)?, kind: r.get(4)?, label: r.get(5)?, provider_id: None })
    })
    .optional()?)
}

fn unauthenticated(msg: impl Into<String>) -> ApiError {
    api_error(ErrorCode::Unauthenticated, msg)
}

/// The boots one worker and enrollment registered with, and when.
type Boots = Vec<(BootId, u64)>;

/// What an exchange's admission gives back: the acks, the holes to fill,
/// whether a snapshot is wanted. `None` when its session is over.
type Taken = Option<(Vec<StreamCursor>, Vec<wire::Need>, bool)>;

/// Why a worker's request was refused: the API's error, and for a refusal
/// that's final, why: `revoked`, or `not_enrolled`. Only
/// those stop a worker's link for good; any other 401 re-registers.
#[derive(Debug)]
pub struct Deny {
    pub api: ApiError,
    pub refusal: Option<&'static str>,
}

impl From<ApiError> for Deny {
    fn from(api: ApiError) -> Self {
        Deny { api, refusal: None }
    }
}

/// A final refusal: the worker stops asking.
pub const REVOKED: &str = "revoked";
pub const NOT_ENROLLED: &str = "not_enrolled";

fn final_401(msg: &str, why: &'static str) -> Deny {
    Deny { api: unauthenticated(msg), refusal: Some(why) }
}

/// A refusal that passes: 503 with `retry_after_ms` (never a retry-less 401).
fn transient(msg: &str) -> Deny {
    let mut api = api_error(ErrorCode::Unavailable, msg);
    api.retry_after_ms = Some(500 + jitter(1000));
    Deny { api, refusal: None }
}

/// `{"error": ApiError}` with its status, and `refusal` when it's final.
pub fn deny(d: Deny) -> Response {
    let status = StatusCode::from_u16(d.api.code.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut v = json!({ "error": d.api });
    if let Some(r) = d.refusal {
        v["refusal"] = json!(r);
    }
    (status, axum::Json(v)).into_response()
}

/// The signing headers, read and checked before anything else is: the
/// principal (host worker or provider), its time within the window.
/// (No body is read before these and the row check out.)
struct Headers<'a> {
    peer: PeerKey,
    time: i64,
    sig: &'a str,
    /// The body's hex SHA-256, as `x-wh-content-sha256` names it.
    body: &'a str,
}

fn signed_headers<'a>(h: &'a HeaderMap, now: i64, is_provider: bool) -> std::result::Result<Headers<'a>, Deny> {
    let header = |k: &str| h.get(k).and_then(|v| v.to_str().ok());
    let id_header = if is_provider { "x-wh-provider" } else { "x-wh-worker" };
    let (Some(raw_id), Some(time), Some(sig), Some(body)) = (header(id_header), header("x-wh-time"), header("x-wh-sig"), header(wire::CONTENT_SHA256)) else {
        return Err(unauthenticated(format!("A signed request carries ({id_header}, x-wh-time, x-wh-content-sha256, x-wh-sig).")).into());
    };
    if raw_id.len() > 64 || time.len() > 20 || sig.len() > crate::crypto::MAX_SIG_B64_LEN {
        return Err(unauthenticated("Its signing headers are too long.").into());
    }
    if body.len() != 64 || !body.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err(unauthenticated("x-wh-content-sha256 isn't a lowercase hex SHA-256.").into());
    }
    let peer = if is_provider {
        PeerKey::Provider(ProviderId::parse(raw_id).map_err(|_| Deny::from(unauthenticated("x-wh-provider isn't a provider ID.")))?)
    } else {
        PeerKey::Worker(WorkerId::parse(raw_id).map_err(|_| Deny::from(unauthenticated("x-wh-worker isn't a worker ID.")))?)
    };
    let t: i64 = time.parse().map_err(|_| Deny::from(unauthenticated("x-wh-time isn't a number.")))?;
    let off = t.checked_sub(now).ok_or_else(|| Deny::from(unauthenticated("x-wh-time isn't a time.")))?;
    if off.unsigned_abs() > WINDOW_MS as u64 {
        if let PeerKey::Worker(w) = peer {
            // For `wh doctor`'s clock check.
            crate::control::health::skew_refused(w, off);
        }
        let mut e = unauthenticated(Refusal::Skew(off).to_string());
        e.message = format!("This peer's clock is {} the control plane's: more than 5 minutes. Set its clock, then it connects again.", skew_words(off));
        // Not a revocation: the peer waits, then tries again.
        e.retry_after_ms = Some(60_000);
        return Err(e.into());
    }
    Ok(Headers { peer, time: t, sig, body })
}

/// The worker a request names, as it is now: known, a host, and taking
/// requests (`active`, `draining`, or `quarantined`, which still reports).
fn known(c: &rusqlite::Connection, worker: WorkerId) -> std::result::Result<Row, Deny> {
    let r = row(c, worker).map_err(|e| Deny::from(unavailable("reading a worker", &e)))?;
    match r {
        Some(r) if r.kind == "host" && matches!(r.state.as_str(), "active" | "draining" | "quarantined") => Ok(r),
        Some(r) if r.state == "revoked" => Err(final_401("This worker was revoked here.", REVOKED)),
        _ => Err(final_401("This worker isn't enrolled here.", NOT_ENROLLED)),
    }
}

/// Whether a revoked provider still has pending `ReleaseSandbox` or `Revoke`
/// commands waiting to be delivered once on its next exchange.
fn provider_has_pending_revoke(c: &rusqlite::Connection, provider: ProviderId) -> Result<bool> {
    let principal = cs::provider_principal(provider);
    let pending = cs::outbox_pending(c, &principal)?;
    Ok(pending.iter().any(|cmd| matches!(cmd.body, Command::Revoke(_) | Command::ReleaseSandbox(_))))
}

/// The provider a request names, as it is now: known and taking requests
/// (`active`, `draining`, or `quarantined`, which still reports), plus one
/// post-revoke exchange while `ReleaseSandbox`/`Revoke` are still pending.
fn known_provider_for(c: &rusqlite::Connection, provider: ProviderId, allow_revoke_drain: bool) -> std::result::Result<Row, Deny> {
    let r = provider_row(c, provider).map_err(|e| Deny::from(unavailable("reading a provider", &e)))?;
    match r {
        Some(r) if matches!(r.state.as_str(), "active" | "draining" | "quarantined") => Ok(r),
        Some(r) if r.state == "revoked" => {
            if allow_revoke_drain && provider_has_pending_revoke(c, provider).map_err(|e| Deny::from(unavailable("reading provider outbox", &e)))? {
                Ok(r)
            } else {
                Err(final_401("This provider was revoked here.", REVOKED))
            }
        }
        _ => Err(final_401("This provider isn't enrolled here.", NOT_ENROLLED)),
    }
}

/// Unverified peek of a `whsbx1.` bearer payload to locate its provider row
/// before checking the signature off-lock. Nothing here is trusted until
/// `enroll::verify_sandbox` succeeds.
fn peek_sandbox(bearer: &str) -> std::result::Result<enroll::SandboxClaim, Deny> {
    use base64::Engine;
    let rest = bearer.trim().strip_prefix(enroll::SANDBOX_PREFIX).ok_or_else(|| Deny::from(unauthenticated("Not a sandbox credential.")))?;
    let (payload, sig) = rest.split_once('.').ok_or_else(|| Deny::from(unauthenticated("A sandbox credential is a payload and a signature.")))?;
    if payload.len() > 2048 || sig.len() > crate::crypto::MAX_SIG_B64_LEN {
        return Err(unauthenticated("The sandbox credential is too long.").into());
    }
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload).map_err(|_| Deny::from(unauthenticated("The sandbox credential payload isn't base64url.")))?;
    serde_json::from_slice(&raw).map_err(|_| Deny::from(unauthenticated("The sandbox credential payload isn't a valid claim.")))
}

fn clock_unix_ms(clock: &dyn Clock) -> i64 {
    crate::time::parse(&clock.wall()).map(|t| (t.unix_timestamp_nanos() / 1_000_000) as i64).unwrap_or_else(crate::time::unix_ms)
}

/// A sandbox worker's request: `Authorization: Bearer whsbx1.…`.
fn authenticate_sandbox(shared: &Shared, bearer: &str) -> std::result::Result<Authed, Deny> {
    let peek = peek_sandbox(bearer)?;
    let (prov, control, authority, now_ms, gone, enrollment, label, links) = {
        let core = shared.lock();
        let c = core.store.conn();
        let prov = provider_row(c, peek.provider).map_err(|e| Deny::from(unavailable("reading a provider", &e)))?;
        let prov = match prov {
            Some(r) if matches!(r.state.as_str(), "active" | "draining") => r,
            Some(r) if r.state == "revoked" => return Err(final_401("This sandbox's provider was revoked here.", REVOKED)),
            Some(_) => return Err(unauthenticated("This sandbox's provider isn't active or draining.").into()),
            None => return Err(final_401("This sandbox's provider isn't enrolled here.", NOT_ENROLLED)),
        };
        let derived = enroll::sandbox_worker(peek.provider, &peek.sandbox);
        let wrow = row(c, derived).map_err(|e| Deny::from(unavailable("reading a sandbox worker", &e)))?;
        if let Some(ref wr) = wrow
            && (wr.kind != "sandbox" || wr.provider_id.as_deref() != Some(peek.provider.hex().as_str()))
        {
            return Err(unauthenticated("This sandbox credential doesn't match a sandbox worker of this provider.").into());
        }
        let gone = wrow.as_ref().is_some_and(|r| r.state == "revoked");
        let enrollment = wrow.as_ref().map_or(1, |r| r.enrollment);
        let label = wrow.as_ref().map_or_else(|| format!("{}:{}", prov.label, peek.sandbox), |r| r.label.clone());
        let control: Option<String> = c
            .query_row("SELECT v FROM meta WHERE k = ?1", [cs::META_CONTROL], |x| x.get(0))
            .optional()
            .map_err(|e| Deny::from(unavailable("reading the control ID", &e.into())))?;
        let authority = cs::authority(c).map_err(|e| Deny::from(unavailable("reading the authority", &e)))?;
        let now_ms = clock_unix_ms(core.clock.as_ref());
        (prov, control, authority, now_ms, gone, enrollment, label, core.workers.clone())
    };
    let control = control.and_then(|c| ControlId::parse(&c).ok()).ok_or_else(|| final_401("This control plane enrolls no providers yet.", NOT_ENROLLED))?;
    let check = enroll::SandboxCheck { control, provider: peek.provider, provider_key: &prov.key, provider_pubkey: prov.pubkey.as_deref(), gone, now_ms };
    // Signature verified off the hub lock.
    let claim = enroll::verify_sandbox(bearer, &check).map_err(|e| Deny::from(unauthenticated(format!("Sandbox credential refused: {e}."))))?;
    // Recheck under the hub lock and enforce both provider and sandbox rate limits.
    let wrow_exists = {
        let core = shared.lock();
        let c = core.store.conn();
        match provider_row(c, claim.provider).map_err(|e| Deny::from(unavailable("reading a provider", &e)))? {
            Some(now_p) if matches!(now_p.state.as_str(), "active" | "draining") && now_p.key == prov.key && now_p.pubkey == prov.pubkey => {}
            Some(now_p) if now_p.state == "revoked" => return Err(final_401("This sandbox's provider was revoked here.", REVOKED)),
            Some(_) => return Err(unauthenticated("This sandbox's provider isn't active or draining.").into()),
            None => return Err(final_401("This sandbox's provider isn't enrolled here.", NOT_ENROLLED)),
        }
        let wrow_exists = match row(c, claim.worker).map_err(|e| Deny::from(unavailable("reading a sandbox worker", &e)))? {
            Some(wr) => {
                if wr.kind != "sandbox" || wr.provider_id.as_deref() != Some(claim.provider.hex().as_str()) {
                    return Err(unauthenticated("This sandbox credential doesn't match a sandbox worker of this provider.").into());
                }
                if wr.state == "revoked" {
                    return Err(unauthenticated("The sandbox is gone.").into());
                }
                // Bind `whsbx1` to the sandbox row's current receipt key.
                // A retired key in `exec_worker_keys` gets a final `401 not_enrolled`; an unseen
                // key (e.g. a new incarnation racing ahead of `CapacityReserved`) gets a transient
                // 401 so the pod backs off and retries.
                if !wr.key.is_empty() && !enroll::rk_matches_wire(&wr.key, wr.pubkey.as_deref(), &claim.rk) {
                    let retired = rk_matches_retired_key(c, claim.worker, &claim.rk).map_err(|e| Deny::from(unavailable("reading retired sandbox keys", &e)))?;
                    if retired {
                        return Err(final_401("This sandbox credential's receipt key belongs to a retired enrollment.", NOT_ENROLLED));
                    }
                    return Err(unauthenticated("This sandbox credential's receipt key is not current yet; try again after CapacityReserved.").into());
                }
                true
            }
            None => false,
        };
        links.rate_limit_peer(PeerKey::Provider(claim.provider))?;
        // Until the derived worker row exists, charge only the provider's
        // rate bucket and keep no per-name entry in `Links.seen`.
        if wrow_exists {
            links.rate_limit_peer(PeerKey::Worker(claim.worker))?;
        }
        wrow_exists
    };
    Ok(Authed {
        worker: claim.worker,
        enrollment,
        key: prov.key,
        control,
        authority,
        label,
        kind: AuthedKind::Sandbox { provider: claim.provider, sandbox: claim.sandbox, boot: claim.boot, rk: claim.rk, row_exists: wrow_exists },
    })
}

/// True when `rk` matches any retired receipt key previously held
/// by `worker` in `exec_worker_keys`.
fn rk_matches_retired_key(c: &rusqlite::Connection, worker: WorkerId, rk: &str) -> Result<bool> {
    let mut st = c.prepare("SELECT key, pubkey FROM exec_worker_keys WHERE worker_id = ?1 AND retired_at IS NOT NULL")?;
    let mut rows = st.query([worker.hex()])?;
    while let Some(r) = rows.next()? {
        let k: String = r.get(0)?;
        let p: Option<String> = r.get(1)?;
        if enroll::rk_matches_wire(&k, p.as_deref(), rk) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Host, provider and sandbox authentication, from headers alone:
/// - Host worker: `x-wh-worker` signed against `exec_workers.key` (`kind = 'host'`).
/// - Provider: `x-wh-provider` signed against `exec_providers.key`.
/// - Sandbox worker: `Authorization: Bearer whsbx1.…` verified against its active
///   provider's key, derived worker ID, clock/15-minute window, and liveness.
pub fn authenticate(shared: &Shared, method: &Method, uri: &Uri, h: &HeaderMap) -> std::result::Result<Authed, Deny> {
    let has_worker = h.contains_key("x-wh-worker");
    let has_provider = h.contains_key("x-wh-provider");
    let bearer =
        h.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")).map(str::trim).filter(|v| v.starts_with(enroll::SANDBOX_PREFIX));
    let modes = usize::from(has_worker) + usize::from(has_provider) + usize::from(bearer.is_some());
    if modes > 1 {
        return Err(unauthenticated("Send one credential: x-wh-worker, x-wh-provider, or Authorization: Bearer whsbx1.…").into());
    }
    if let Some(tok) = bearer {
        return authenticate_sandbox(shared, tok);
    }
    let now = crate::time::unix_ms();
    let Headers { peer, time: t, sig, body } = signed_headers(h, now, has_provider)?;
    let path = uri.path_and_query().map(|p| p.as_str()).unwrap_or(uri.path()).to_string();
    let allow_revoke_drain = *method == Method::POST && uri.path() == "/worker/v1/exchange";
    let (r, control, authority, links) = {
        let core = shared.lock();
        let c = core.store.conn();
        let r = match peer {
            PeerKey::Worker(w) => known(c, w)?,
            PeerKey::Provider(p) => known_provider_for(c, p, allow_revoke_drain)?,
        };
        let control: Option<String> = c
            .query_row("SELECT v FROM meta WHERE k = ?1", [cs::META_CONTROL], |x| x.get(0))
            .optional()
            .map_err(|e| Deny::from(unavailable("reading the control ID", &e.into())))?;
        let authority = cs::authority(c).map_err(|e| Deny::from(unavailable("reading the authority", &e)))?;
        (r, control, authority, core.workers.clone())
    };
    let control = control.and_then(|c| ControlId::parse(&c).ok()).ok_or_else(|| final_401("This control plane enrolls no workers yet.", NOT_ENROLLED))?;
    let msg = match peer {
        PeerKey::Worker(w) => request_lines_for(control, w, r.enrollment, method.as_str(), &path, t, body),
        PeerKey::Provider(p) => provider_request_lines_for(control, p, r.enrollment, method.as_str(), &path, t, body),
    };
    let raw = {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.decode(sig).map_err(|_| Deny::from(unauthenticated("x-wh-sig isn't base64.")))?
    };
    // Off the hub lock.
    let pk = crate::crypto::PublicKey::from_wire(&r.key, r.pubkey.as_deref()).map_err(|_| Deny::from(unauthenticated("This peer's stored signing key isn't valid.")))?;
    if !pk.verify(&msg, &raw) {
        return Err(unauthenticated("The request's signature isn't this peer's, at its enrollment.").into());
    }
    #[cfg(test)]
    if let Some(f) = CHECKED.with(|c| c.borrow_mut().take()) {
        f();
    }
    let what = format!("{}\n{}", r.key, crate::record::hex::encode(&sha2::Sha256::digest(&msg)));
    {
        let core = shared.lock();
        // Revoked or enrolled again while it was checked: a final refusal
        // when it's so now, else one that passes.
        let recheck = match peer {
            PeerKey::Worker(w) => known(core.store.conn(), w),
            PeerKey::Provider(p) => known_provider_for(core.store.conn(), p, allow_revoke_drain),
        };
        match recheck {
            Ok(now_r) if now_r == r => {}
            Ok(_) => return Err(transient("This peer changed as its request was checked: try again.")),
            Err(d) => return Err(d),
        }
        // Its rate and its own memory first: a request over its rate costs
        // no database write.
        links.remember_peer(peer, &what, now)?;
        if method != Method::GET && method != Method::HEAD {
            let fresh = seen_put(core.store.conn(), &what, now, 2 * WINDOW_MS).map_err(|e| Deny::from(unavailable("remembering a request", &e)))?;
            if !fresh {
                return Err(unauthenticated("This request was sent before: a request is taken once.").into());
            }
        }
    }
    let (worker, kind) = match peer {
        PeerKey::Worker(w) => (w, AuthedKind::Host),
        PeerKey::Provider(p) => (WorkerId(p.0), AuthedKind::Provider(p)),
    };
    Ok(Authed { worker, enrollment: r.enrollment, key: r.key, control, authority, label: r.label, kind })
}

/// The body hash a signed request named (`x-wh-content-sha256`), for its
/// handler to check the body against once it's read. None for
/// bearer-authenticated sandbox workers.
#[derive(Clone, Debug)]
pub struct BodyHash(pub Option<String>);

/// Whether `body` is the one its request's signature named: if not, 400.
/// The request was already remembered as seen, so it isn't taken again.
pub(crate) fn body_ok(named: &BodyHash, body: &[u8]) -> std::result::Result<(), Response> {
    match &named.0 {
        None => Ok(()),
        Some(expected) if body_hash(body) == *expected => Ok(()),
        Some(_) => Err(error(api_error(ErrorCode::Malformed, "The body isn't the one its x-wh-content-sha256 names."))),
    }
}

/// A signed (or sandbox bearer) request, checked from its headers before its
/// body is read: its signature/credential, its row, its window,
/// its rate and its replay. Only then does a blob upload take one of its
/// worker's two upload slots, and one of the control plane's eight, until it's
/// answered. An unsigned request takes none.
async fn pre_check(State(shared): State<Shared>, mut req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let who = match authenticate(&shared, req.method(), req.uri(), req.headers()) {
        Ok(w) => w,
        Err(d) => return deny(d),
    };
    let named = BodyHash(if who.is_sandbox() { None } else { Some(req.headers().get(wire::CONTENT_SHA256).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string()) });
    let links = shared.lock().workers.clone();
    let _slots = if req.method() == Method::PUT {
        if who.is_provider() {
            return deny(api_error(ErrorCode::Forbidden, "Providers don't upload attempt blobs.").into());
        }
        match links.upload_slot(who.worker) {
            Some(s) => Some(s),
            None => {
                let mut e = api_error(ErrorCode::AdmissionPressure, "Too many uploads at once: try again shortly.");
                e.retry_after_ms = Some(500 + jitter(1500));
                return deny(e.into());
            }
        }
    } else {
        None
    };
    req.extensions_mut().insert(who);
    req.extensions_mut().insert(named);
    next.run(req).await
}

/// A refusal from `register`, `exchange` or `blobs` is signed by the
/// control key, bound to the request it answers (`wire::refusal_lines`), so
/// the worker or provider acts on its final codes, `retry_after_ms` or a 413
/// only when it checks against its pin. One whose request named no peer, or
/// carried no signature, is left unsigned.
async fn sign_refusals(State(shared): State<Shared>, req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let peer = req
        .headers()
        .get("x-wh-worker")
        .and_then(|v| v.to_str().ok())
        .and_then(|w| WorkerId::parse(w).ok())
        .map(PeerKey::Worker)
        .or_else(|| req.headers().get("x-wh-provider").and_then(|v| v.to_str().ok()).and_then(|p| ProviderId::parse(p).ok()).map(PeerKey::Provider));
    let request_sig = req.headers().get("x-wh-sig").map(|v| v.as_bytes().to_vec());
    let res = next.run(req).await;
    let (Some(peer), Some(request_sig)) = (peer, request_sig) else { return res };
    if res.status().is_success() || res.status() == StatusCode::SWITCHING_PROTOCOLS {
        return res;
    }
    let (mut parts, body) = res.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 1 << 20).await else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "a refusal too large to sign").into_response();
    };
    let sig = {
        let mut core = shared.lock();
        let c = core.store.conn();
        let control: Option<ControlId> = c.query_row("SELECT v FROM meta WHERE k = ?1", [cs::META_CONTROL], |x| x.get::<_, String>(0)).ok().and_then(|v| ControlId::parse(&v).ok());
        let (id_hex, enrollment) = match peer {
            PeerKey::Worker(w) => (w.hex(), row(c, w).ok().flatten().map_or(0, |r| r.enrollment)),
            PeerKey::Provider(p) => (p.hex(), provider_row(c, p).ok().flatten().map_or(0, |r| r.enrollment)),
        };
        control.and_then(|control| {
            let key = enroll::control_key(&mut core).ok()?;
            Some(enroll::sign_lines(&key, &wire::refusal_lines(control, &id_hex, enrollment, parts.status.as_u16(), &bytes, &request_sig)))
        })
    };
    if let Some(v) = sig.and_then(|s| HeaderValue::from_str(&s).ok()) {
        parts.headers.insert("x-wh-control-sig", v);
    }
    Response::from_parts(parts, Body::from(bytes))
}

fn unavailable(what: &str, e: &anyhow::Error) -> ApiError {
    let mut api = api_error(ErrorCode::Unavailable, "The control plane couldn't take this just now. Try again.");
    say!("workers: {what} failed ({}): {e:#}", api.correlation);
    api.retry_after_ms = Some(1000);
    api
}

// ---- what's kept in memory (per hub) ---------------------------------------------------

/// The worker transport's memory: requests seen, registers under way,
/// each principal's waiting exchange, events held past a hole, and when
/// each worker last exchanged, on the hub's clock.
#[derive(Clone)]
pub struct Links(Arc<Inner>);

/// Key for `check_output` per-lineage quota tracking: `(lineage, generation, head)`.
type LineagePutKey = (String, u32, String);

pub struct Inner {
    /// What every time here is read from: `Core.clock`.
    clock: Arc<dyn Clock>,
    /// Each peer's own memory of its requests, and its rate: one
    /// peer's flood fills only its own.
    seen: Mutex<HashMap<PeerKey, Remembered>>,
    registers: Arc<tokio::sync::Semaphore>,
    /// The registers refused lately, by when (`mono_ms`): what a refusal's
    /// wait grows with.
    refused: Mutex<VecDeque<u64>>,
    /// Blob uploads under way: 8 in all, 2 per worker.
    uploads: Arc<tokio::sync::Semaphore>,
    worker_uploads: Mutex<HashMap<WorkerId, Arc<tokio::sync::Semaphore>>>,
    /// What each attempt has put: blobs and bytes by class, this boot.
    put: Mutex<HashMap<AttemptRef, AttemptPut>>,
    /// What each `(lineage, generation, head)` has put for `check_output`.
    lineage_put: Mutex<HashMap<LineagePutKey, (usize, u64)>>,
    /// In-flight chunked blob uploads per `(worker, digest_hex)`.
    chunks: Mutex<HashMap<(WorkerId, String), ChunkUpload>>,
    /// The boots each peer and enrollment registered with lately.
    boots: Mutex<HashMap<(PeerKey, EnrollmentGen), Boots>>,
    /// Peers found cloned: refused until an owner revokes them.
    cloned: Mutex<BTreeSet<PeerKey>>,
    waiters: Mutex<HashMap<String, Waiter>>,
    /// The session each peer registered with this boot: one from before
    /// a restart is over.
    sessions: Mutex<HashMap<PeerKey, SessionId>>,
    held: Mutex<HashMap<(String, String), BTreeMap<u64, WireEvent>>>,
    /// When each peer last exchanged (`mono_ms`).
    last: Mutex<HashMap<PeerKey, u64>>,
    /// Monotonic count of exchanges (and registers) per peer this boot.
    exchange_seq: Mutex<HashMap<PeerKey, u64>>,
    /// Peers whose attempts/status are marked unreachable now.
    unreachable: Mutex<BTreeSet<PeerKey>>,
    /// When each worker's last complete inventory came (P03), `mono_ms`.
    healthy: Mutex<HashMap<WorkerId, u64>>,
    /// Each worker's latest inventory, and when it came: what A27's stop
    /// proof reads for a remote pane.
    inventories: Mutex<HashMap<WorkerId, (u64, Inventory)>>,
    /// What the views show of each peer's link (`LinkSource`).
    facts: Mutex<HashMap<PeerKey, Facts>>,
    /// Hub mono_ms when a sandbox attempt reached Reserved via A2.
    sandbox_reserved_at: Mutex<HashMap<AttemptRef, u64>>,
    /// Per-offer deadline (`mono_ms`) for provider-held `ReserveCapacity` offers,
    /// renewed on every `CapacityQueued`.
    offer_deadlines: Mutex<HashMap<AttemptRef, u64>>,
    /// This control plane's boot, `mono_ms`.
    boot: u64,
    ticket: AtomicU64,
    /// Test seam: what an exchange's reply does before it goes (T08).
    #[cfg(test)]
    pub faults: Mutex<Faults>,
}

/// One worker as its link last showed it: what `LinkSource` answers.
#[derive(Clone, Default)]
struct Facts {
    /// Its session this boot; none for the embedded worker, after a
    /// rotation or a revoke, or before its first Register.
    link: Option<LinkFacts>,
    /// Its last report of capacity: the Register's inventory, then each
    /// exchange's.
    capacity: Option<CapacityNow>,
    /// Its runtimes as its last Register's capabilities named them.
    runtimes: Option<Vec<crate::execution::worker::RuntimeCap>>,
    /// The coverage each runtime instance last reported.
    coverage: BTreeMap<String, Coverage>,
    /// The grant revision its last Register's Welcome carried, and the
    /// newest any reply since did.
    grant_welcomed: Option<u64>,
    grant_sent: Option<u64>,
    /// Whether the last Register negotiated `config.v1`.
    config_supported: bool,
    /// The config revision last confirmed by Register or `config_report.applied_revision`,
    /// and the newest revision any reply since carried.
    config_welcomed: Option<u64>,
    config_sent: Option<u64>,
}

#[derive(Clone)]
struct LinkFacts {
    connection: u64,
    session_at: u64,
    minor: u16,
    features: BTreeSet<String>,
    commands_pending: u32,
    streams_stopped: u32,
    /// When `streams_stopped` was read (`mono_ms`).
    stopped_at: u64,
    inventory_rev: u64,
    registered_at: String,
}

/// One worker's requests remembered, and its rate: a bucket of `RATE_BURST`
/// requests refilled at `RATE_PER_S`.
struct Remembered {
    seen: Seen,
    tokens: f64,
    /// When the bucket was last filled, `mono_ms`.
    at: u64,
}

/// A worker's requests at most this fast, beyond a burst.
pub const RATE_PER_S: f64 = 100.0;
pub const RATE_BURST: f64 = 400.0;
/// Events held past holes per worker, and their bytes.
pub const HOLD_WORKER_MAX: usize = 512;
pub const HOLD_WORKER_BYTES: usize = 8 << 20;
/// Per-attempt blob upload quota counters: 16 blobs total,
/// 2 GiB for `return_bundle` and `checkpoint_files`, 200 MiB for the rest.
#[derive(Clone, Copy, Default)]
struct AttemptPut {
    count: usize,
    normal_bytes: u64,
    large_bytes: u64,
}

/// In-flight chunked upload state for blobs over 25 MiB.
/// Parts are staged on disk under `dir` so partial uploads hold zero heap
/// buffers and assembly hashes by streaming before allocating once.
struct ChunkUpload {
    total: u32,
    dir: std::path::PathBuf,
    /// Completed part sizes on disk by chunk index.
    parts: BTreeMap<u32, u64>,
    /// In-flight part writes not yet finished on disk.
    inflight: BTreeMap<u32, u64>,
    total_bytes: u64,
    updated_mono: u64,
}

impl Drop for ChunkUpload {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Blobs one attempt may put, and their bytes.
pub const PUT_MAX: usize = 16;
pub const PUT_BYTES: u64 = 200 << 20;
/// Large-purpose (`return_bundle`, `checkpoint_files`) per-attempt byte quota.
pub const PUT_LARGE_BYTES: u64 = 2 << 30;
/// `check_output` per-`(lineage, generation, head)` quota.
pub const CHECK_OUTPUT_MAX: usize = 16;
pub const CHECK_OUTPUT_BYTES: u64 = 200 << 20;
/// Maximum assembled chunked blob size: 1 GiB.
pub const MAX_BLOB_BYTES: u64 = 1 << 30;
/// Chunk size for large uploads: 16 MiB.
pub const CHUNK_SIZE: usize = 16 << 20;
/// Maximum chunks per upload (1 GiB / 16 MiB = 64; allow up to 128 for smaller chunks).
pub const MAX_CHUNKS: u32 = 128;
/// Maximum concurrent in-flight chunked upload sessions per worker.
pub const MAX_CHUNK_SESSIONS_PER_WORKER: usize = 4;
/// Maximum total staged bytes across all in-flight chunk sessions per worker.
pub const MAX_CHUNK_BYTES_PER_WORKER: u64 = 256 << 20;
/// How long an unfinished chunked upload is held in memory before pruning.
const CHUNK_STALE_MS: u64 = 10 * 60 * 1000;
/// Every allowed blob upload purpose.
pub const BLOB_PURPOSES: [&str; 7] = ["receipt", "artifact", "result", "return_bundle", "checkpoint", "checkpoint_files", "check_output"];
/// Two boots taking turns registering one worker within this long are a clone.
pub const CLONE_WINDOW: Duration = Duration::from_secs(120);

#[derive(Clone)]
struct Waiter {
    ticket: u64,
    session: SessionId,
    notify: Arc<tokio::sync::Notify>,
}

/// T08's fault injection on the control plane's side of an exchange,
/// plus P03's slow-inventory delay inside `register_route` while the register
/// permit is held.
#[cfg(test)]
#[derive(Default)]
pub struct Faults {
    /// Drop this many replies after their commit (the worker never hears).
    pub drop_replies: usize,
    /// Hold each reply this long before it's sent (a slow client's read).
    pub delay: Option<Duration>,
    /// Per-worker slow inventory delay held while a register permit is acquired (P03).
    pub register_delays: HashMap<WorkerId, Duration>,
}

impl Default for Links {
    fn default() -> Self {
        Links::with_clock(Arc::new(crate::clock::SystemClock))
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Links {
    /// Links on `clock`, `Core.clock`: every last exchange,
    /// inventory, boot and rate here is read from it.
    pub fn with_clock(clock: Arc<dyn Clock>) -> Links {
        let boot = clock.mono_ms();
        Links(Arc::new(Inner {
            clock,
            seen: Mutex::new(HashMap::new()),
            registers: Arc::new(tokio::sync::Semaphore::new(MAX_REGISTERS)),
            refused: Mutex::new(VecDeque::new()),
            uploads: Arc::new(tokio::sync::Semaphore::new(8)),
            worker_uploads: Mutex::new(HashMap::new()),
            put: Mutex::new(HashMap::new()),
            lineage_put: Mutex::new(HashMap::new()),
            chunks: Mutex::new(HashMap::new()),
            boots: Mutex::new(HashMap::new()),
            cloned: Mutex::new(BTreeSet::new()),
            waiters: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            held: Mutex::new(HashMap::new()),
            last: Mutex::new(HashMap::new()),
            exchange_seq: Mutex::new(HashMap::new()),
            unreachable: Mutex::new(BTreeSet::new()),
            healthy: Mutex::new(HashMap::new()),
            inventories: Mutex::new(HashMap::new()),
            facts: Mutex::new(HashMap::new()),
            sandbox_reserved_at: Mutex::new(HashMap::new()),
            offer_deadlines: Mutex::new(HashMap::new()),
            boot,
            ticket: AtomicU64::new(0),
            #[cfg(test)]
            faults: Mutex::new(Faults::default()),
        }))
    }

    fn now(&self) -> u64 {
        self.0.clock.mono_ms()
    }

    /// Remember a signed request of `peer`'s that checked: a second time, it's
    /// refused (401). Past its rate, or with its memory full, it waits
    /// (429 with `retry_after_ms`): its own requests only, never another
    /// peer's.
    fn remember_peer(&self, peer: PeerKey, what: &str, now: i64) -> std::result::Result<(), Deny> {
        let mono = self.now();
        let mut all = lock(&self.0.seen);
        let r = all.entry(peer).or_insert_with(|| Remembered { seen: Seen::default(), tokens: RATE_BURST, at: mono });
        r.tokens = (r.tokens + mono.saturating_sub(r.at) as f64 / 1000.0 * RATE_PER_S).min(RATE_BURST);
        r.at = mono;
        let slow = |msg: &str| {
            let mut e = api_error(ErrorCode::AdmissionPressure, msg);
            e.retry_after_ms = Some(1000 + jitter(1000));
            Deny::from(e)
        };
        if r.tokens < 1.0 {
            return Err(slow("This peer sends too many requests: it waits a moment."));
        }
        r.tokens -= 1.0;
        match r.seen.remember(what, now) {
            Ok(()) => Ok(()),
            Err(e) if e.to_string().contains("too many") => Err(slow("This peer's recent requests fill its memory: it waits a moment.")),
            Err(_) => Err(unauthenticated("This request was sent before: a request is taken once.").into()),
        }
    }

    /// Rate limit a bearer-authenticated sandbox worker (no `Seen` replay
    /// check: a `whsbx1` bearer is reused across requests within its 15m TTL).
    fn rate_limit_peer(&self, peer: PeerKey) -> std::result::Result<(), Deny> {
        let mono = self.now();
        let mut all = lock(&self.0.seen);
        let r = all.entry(peer).or_insert_with(|| Remembered { seen: Seen::default(), tokens: RATE_BURST, at: mono });
        r.tokens = (r.tokens + mono.saturating_sub(r.at) as f64 / 1000.0 * RATE_PER_S).min(RATE_BURST);
        r.at = mono;
        if r.tokens < 1.0 {
            let mut e = api_error(ErrorCode::AdmissionPressure, "This worker sends too many requests: it waits a moment.");
            e.retry_after_ms = Some(1000 + jitter(1000));
            return Err(Deny::from(e));
        }
        r.tokens -= 1.0;
        Ok(())
    }

    /// A register refused for the limit: how many were refused in
    /// the second before this one, which is then counted too.
    fn refuse_register(&self) -> u64 {
        let now = self.now();
        let mut r = lock(&self.0.refused);
        while r.front().is_some_and(|t| now.saturating_sub(*t) >= 1000) {
            r.pop_front();
        }
        let before = r.len() as u64;
        r.push_back(now);
        before
    }

    /// One of the control plane's upload slots and one of `worker`'s, if
    /// both are free.
    fn upload_slot(&self, worker: WorkerId) -> Option<(tokio::sync::OwnedSemaphorePermit, tokio::sync::OwnedSemaphorePermit)> {
        let mine = lock(&self.0.worker_uploads).entry(worker).or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(2))).clone();
        let a = mine.try_acquire_owned().ok()?;
        let b = self.0.uploads.clone().try_acquire_owned().ok()?;
        Some((a, b))
    }

    /// Count a blob `attempt` puts for `purpose`, if its quota has room.
    fn put(&self, attempt: AttemptRef, purpose: &str, bytes: u64) -> bool {
        self.put_delta(attempt, purpose, true, bytes)
    }

    fn put_delta(&self, attempt: AttemptRef, purpose: &str, new_blob: bool, bytes: u64) -> bool {
        let mut put = lock(&self.0.put);
        let q = put.entry(attempt).or_default();
        let large = matches!(purpose, "return_bundle" | "checkpoint_files");
        if new_blob && q.count >= PUT_MAX {
            return false;
        }
        if large {
            if q.large_bytes.saturating_add(bytes) > PUT_LARGE_BYTES {
                return false;
            }
            q.large_bytes += bytes;
        } else {
            if q.normal_bytes.saturating_add(bytes) > PUT_BYTES {
                return false;
            }
            q.normal_bytes += bytes;
        }
        if new_blob {
            q.count += 1;
        }
        true
    }

    /// Count a `check_output` blob for `(lineage, generation, head)`.
    fn put_check_output(&self, lineage: &str, generation: u32, head: &str, bytes: u64) -> bool {
        self.put_check_output_delta(lineage, generation, head, true, bytes)
    }

    fn put_check_output_delta(&self, lineage: &str, generation: u32, head: &str, new_blob: bool, bytes: u64) -> bool {
        let mut put = lock(&self.0.lineage_put);
        let (n, b) = put.entry((lineage.to_string(), generation, head.to_string())).or_insert((0, 0));
        if (new_blob && *n >= CHECK_OUTPUT_MAX) || b.saturating_add(bytes) > CHECK_OUTPUT_BYTES {
            return false;
        }
        if new_blob {
            *n += 1;
        }
        *b += bytes;
        true
    }

    /// Note a register's boot; whether `peer` now looks cloned: two boots
    /// taking turns within `CLONE_WINDOW` (A, then B, then A again). A
    /// single restart (A, then B) never is.
    fn note_boot_peer(&self, peer: PeerKey, enrollment: EnrollmentGen, boot: BootId) -> bool {
        let now = self.now();
        let window = CLONE_WINDOW.as_millis() as u64;
        let mut boots = lock(&self.0.boots);
        let seen = boots.entry((peer, enrollment)).or_default();
        seen.retain(|(_, t)| now.saturating_sub(*t) < window);
        let cloned = seen.iter().any(|(b, _)| *b == boot) && seen.last().is_some_and(|(b, _)| *b != boot);
        seen.push((boot, now));
        if cloned {
            lock(&self.0.cloned).insert(peer);
        }
        cloned || lock(&self.0.cloned).contains(&peer)
    }

    /// Whether `peer` was found cloned (and not revoked since).
    fn is_cloned_peer(&self, peer: PeerKey) -> bool {
        lock(&self.0.cloned).contains(&peer)
    }

    /// Whether `session` is the one `peer` registered with on this boot of
    /// the control plane. A restart ends every session: what this control
    /// plane keeps in memory for one (held events, the last inventory, its
    /// health) went with the boot, so the peer registers again, its
    /// inventory in full.
    fn knows_peer(&self, peer: PeerKey, session: SessionId) -> bool {
        lock(&self.0.sessions).get(&peer) == Some(&session)
    }

    /// The session `worker` registered with on this boot, if it did.
    pub fn session_of(&self, worker: WorkerId) -> Option<SessionId> {
        lock(&self.0.sessions).get(&PeerKey::Worker(worker)).copied()
    }

    /// Whether `worker` registered with this control plane this boot (live
    /// input goes only to a worker that's linked now).
    pub fn registered(&self, worker: WorkerId) -> bool {
        lock(&self.0.sessions).contains_key(&PeerKey::Worker(worker))
    }

    /// Whether `provider` registered with this control plane this boot.
    pub fn provider_registered(&self, provider: ProviderId) -> bool {
        lock(&self.0.sessions).contains_key(&PeerKey::Provider(provider))
    }

    /// An owner revoked `worker`: whatever was found of it is forgotten.
    pub fn forget(&self, worker: WorkerId) {
        self.forget_peer(PeerKey::Worker(worker));
    }

    /// An owner revoked `provider`: whatever was found of it is forgotten.
    pub fn forget_provider(&self, provider: ProviderId) {
        self.forget_peer(PeerKey::Provider(provider));
    }

    fn forget_peer(&self, peer: PeerKey) {
        lock(&self.0.sessions).remove(&peer);
        lock(&self.0.cloned).remove(&peer);
        lock(&self.0.boots).retain(|(p, _), _| *p != peer);
        lock(&self.0.seen).remove(&peer);
        lock(&self.0.facts).remove(&peer);
        lock(&self.0.unreachable).remove(&peer);
    }

    /// `worker` rotated its key: its session is over, and so is
    /// what the views showed of its link, until its new enrollment
    /// registers. A clone found stays found: rotation isn't its remedy.
    pub fn rotated(&self, worker: WorkerId) {
        let peer = PeerKey::Worker(worker);
        lock(&self.0.sessions).remove(&peer);
        if let Some(f) = lock(&self.0.facts).get_mut(&peer) {
            f.link = None;
        }
        let principal = cs::worker_principal(worker);
        let gone = lock(&self.0.waiters).remove(principal.as_str());
        if let Some(w) = gone {
            w.notify.notify_waiters();
        }
    }

    /// Wake `principal`'s waiting exchange, if one waits: it looks again
    /// at its commands and its worker's state.
    pub fn poke(&self, principal: &str) {
        if let Some(w) = lock(&self.0.waiters).get(principal) {
            w.notify.notify_waiters();
        }
    }

    /// A new exchange of `principal` in `session`: the one waiting is
    /// answered at once. Returns this one's generation and its waker.
    fn begin(&self, principal: &str, session: SessionId) -> (u64, Arc<tokio::sync::Notify>) {
        let ticket = self.0.ticket.fetch_add(1, Ordering::Relaxed) + 1;
        let notify = Arc::new(tokio::sync::Notify::new());
        let old = lock(&self.0.waiters).insert(principal.to_string(), Waiter { ticket, session, notify: notify.clone() });
        if let Some(o) = old {
            o.notify.notify_waiters();
        }
        (ticket, notify)
    }

    /// Whether `ticket` is still `principal`'s newest exchange.
    fn current(&self, principal: &str, ticket: u64) -> bool {
        lock(&self.0.waiters).get(principal).is_some_and(|w| w.ticket == ticket)
    }

    /// A new session: whatever waits for the old one is answered.
    fn new_session_peer(&self, peer: PeerKey, principal: &str, session: SessionId) {
        lock(&self.0.sessions).insert(peer, session);
        let gone = lock(&self.0.waiters).remove(principal);
        if let Some(w) = gone {
            w.notify.notify_waiters();
        }
        lock(&self.0.held).retain(|(p, _), _| p != principal);
    }

    /// Record a request arrival (Register or Exchange) from `w`: updates
    /// the staleness clock and bumps `exchange_seq`, which the check for an
    /// Offer left unacked by a dark worker reads.
    pub(crate) fn seen_now(&self, w: WorkerId) {
        self.seen_now_peer(PeerKey::Worker(w));
    }

    pub(crate) fn seen_now_provider(&self, p: ProviderId) {
        self.seen_now_peer(PeerKey::Provider(p));
    }

    fn seen_now_peer(&self, peer: PeerKey) {
        let now = self.now();
        lock(&self.0.last).insert(peer, now);
        *lock(&self.0.exchange_seq).entry(peer).or_insert(0) += 1;
    }

    /// Record an exchange reply leaving the hub for `peer`: refreshes the
    /// staleness clock without bumping the request-arrival `exchange_seq`,
    /// so waking a held poll on a dark connection never hides an unacked Offer.
    fn reply_sent_peer(&self, peer: PeerKey) {
        let now = self.now();
        lock(&self.0.last).insert(peer, now);
    }

    /// This control plane's boot timestamp (`mono_ms` on the hub's clock).
    pub fn boot_ms(&self) -> u64 {
        self.0.boot
    }

    /// Record when a sandbox attempt reached Reserved (A2) so A3w judges it by
    /// its provider's link until the sandbox registers after A2.
    pub fn record_sandbox_reserved(&self, me: AttemptRef) {
        let now = self.now();
        lock(&self.0.sandbox_reserved_at).insert(me, now);
        lock(&self.0.offer_deadlines).remove(&me);
    }

    /// Hub `mono_ms` when `me` reached Reserved via A2.
    pub fn sandbox_reserved_at(&self, me: AttemptRef) -> Option<u64> {
        lock(&self.0.sandbox_reserved_at).get(&me).copied()
    }

    /// Whether sandbox worker `w` has completed an authenticated `Register` or
    /// `Exchange` at or after `since_mono`.
    pub fn sandbox_registered_since(&self, w: WorkerId, since_mono: u64) -> bool {
        let peer = PeerKey::Worker(w);
        let reg_at = lock(&self.0.facts).get(&peer).and_then(|f| f.link.as_ref()).map(|l| l.session_at);
        let last_at = lock(&self.0.last).get(&peer).copied();
        reg_at.is_some_and(|t| t >= since_mono) || last_at.is_some_and(|t| t >= since_mono)
    }

    /// Quiet time for a sandbox that registered after A2: measured from the later of
    /// its last exchange and `reserved_at`.
    pub fn sandbox_quiet_ms(&self, w: WorkerId, reserved_at: u64) -> u64 {
        let last = lock(&self.0.last).get(&PeerKey::Worker(w)).copied().unwrap_or(0);
        self.now().saturating_sub(last.max(reserved_at))
    }

    /// Set or renew a provider offer's TTL deadline on the hub clock.
    pub fn set_offer_deadline(&self, me: AttemptRef, ttl_ms: u32) {
        let deadline = self.now().saturating_add(u64::from(ttl_ms));
        lock(&self.0.offer_deadlines).insert(me, deadline);
    }

    /// Current per-offer TTL deadline (`mono_ms`) for provider offer `me`.
    pub fn offer_deadline(&self, me: AttemptRef) -> Option<u64> {
        lock(&self.0.offer_deadlines).get(&me).copied()
    }

    /// Drop in-memory reservation and offer-deadline tracking for an attempt that ended or moved on.
    pub fn clear_offer_tracking(&self, me: AttemptRef) {
        lock(&self.0.sandbox_reserved_at).remove(&me);
        lock(&self.0.offer_deadlines).remove(&me);
    }

    /// Test helper: whether `Links.seen` holds a bucket for `w`.
    #[cfg(test)]
    pub fn has_seen_worker(&self, w: WorkerId) -> bool {
        lock(&self.0.seen).contains_key(&PeerKey::Worker(w))
    }

    /// Test helpers: whether per-worker maps hold an entry for `w`.
    #[cfg(test)]
    pub fn has_last_worker(&self, w: WorkerId) -> bool {
        lock(&self.0.last).contains_key(&PeerKey::Worker(w))
    }

    #[cfg(test)]
    pub fn has_boot_worker(&self, w: WorkerId) -> bool {
        lock(&self.0.boots).keys().any(|(p, _)| *p == PeerKey::Worker(w))
    }

    #[cfg(test)]
    pub fn has_waiter_worker(&self, w: WorkerId) -> bool {
        lock(&self.0.waiters).contains_key(&cs::worker_principal(w))
    }

    /// Monotonic count of exchange and register request arrivals from `w` this boot.
    pub fn exchange_seq(&self, w: WorkerId) -> u64 {
        lock(&self.0.exchange_seq).get(&PeerKey::Worker(w)).copied().unwrap_or(0)
    }

    /// Monotonic count of exchange and register request arrivals from `p` this boot.
    pub fn provider_exchange_seq(&self, p: ProviderId) -> u64 {
        lock(&self.0.exchange_seq).get(&PeerKey::Provider(p)).copied().unwrap_or(0)
    }

    /// How long since `w` last exchanged, on this control plane's clock
    /// (since this boot, for one not heard from since).
    pub fn since(&self, w: WorkerId) -> Duration {
        let at = lock(&self.0.last).get(&PeerKey::Worker(w)).copied().unwrap_or(self.0.boot);
        Duration::from_millis(self.now().saturating_sub(at))
    }

    /// How long since `p` last exchanged, on this control plane's clock
    /// (since this boot, for one not heard from since).
    pub fn provider_since(&self, p: ProviderId) -> Duration {
        let at = lock(&self.0.last).get(&PeerKey::Provider(p)).copied().unwrap_or(self.0.boot);
        Duration::from_millis(self.now().saturating_sub(at))
    }

    /// When `w`'s last complete inventory came (`mono_ms` on the hub's
    /// clock), if one has this boot.
    pub fn healthy_at(&self, w: WorkerId) -> Option<u64> {
        lock(&self.0.healthy).get(&w).copied()
    }

    /// Keep `w`'s inventory as its latest: its capacity, and each
    /// runtime's coverage, for the views too.
    fn took_inventory(&self, w: WorkerId, inv: &Inventory) {
        let now = self.now();
        if complete(inv) {
            lock(&self.0.healthy).insert(w, now);
        }
        lock(&self.0.inventories).insert(w, (now, inv.clone()));
        let mut facts = lock(&self.0.facts);
        let f = facts.entry(PeerKey::Worker(w)).or_default();
        f.capacity = Some(inv.capacity.clone());
        for rt in &inv.runtimes {
            f.coverage.insert(rt.instance.clone(), rt.coverage.clone());
        }
        if let Some(l) = f.link.as_mut() {
            l.inventory_rev = inv.revision;
        }
    }

    /// `w` exchanged with no inventory: nothing changed since its last one
    /// (the worker sends one only on a change). If that one
    /// was complete, it still holds as of now.
    fn unchanged(&self, w: WorkerId) {
        let now = self.now();
        if lock(&self.0.inventories).get(&w).is_some_and(|(_, inv)| complete(inv)) {
            lock(&self.0.healthy).insert(w, now);
        }
    }

    /// The embedded worker registered: its capacity is its inventory's.
    /// Its link isn't one (`link` stays none).
    pub fn embedded_registered(&self, w: WorkerId, r: &Register) {
        let mut facts = lock(&self.0.facts);
        let f = facts.entry(PeerKey::Worker(w)).or_default();
        f.capacity = Some(r.inventory.capacity.clone());
        f.runtimes = r.capabilities.as_ref().map(|c| c.runtimes.clone());
        for rt in &r.inventory.runtimes {
            f.coverage.insert(rt.instance.clone(), rt.coverage.clone());
        }
    }

    /// `w`'s latest inventory, however old.
    fn latest_inventory(&self, w: WorkerId) -> Option<Inventory> {
        lock(&self.0.inventories).get(&w).map(|(_, i)| i.clone())
    }

    /// `w`'s latest inventory, if it's fresh (within `stale_after`).
    pub fn fresh_inventory(&self, w: WorkerId) -> Option<Inventory> {
        let stale = u64::from(Tuning::default().stale_after_ms);
        let now = self.now();
        lock(&self.0.inventories).get(&w).filter(|(t, _)| now.saturating_sub(*t) < stale).map(|(_, i)| i.clone())
    }

    /// The grant revision to send `w` now: its grant changed since
    /// the Welcome said `grant_welcomed`. None when it hasn't, or before
    /// its first Register this boot.
    pub(crate) fn grant_due(&self, w: WorkerId, revision: u64) -> bool {
        self.grant_due_peer(PeerKey::Worker(w), revision)
    }

    fn grant_due_peer(&self, peer: PeerKey, revision: u64) -> bool {
        lock(&self.0.facts).get(&peer).and_then(|f| f.grant_welcomed).is_some_and(|r| r != revision)
    }

    /// Whether a waiting exchange of `w`'s should answer now for a grant:
    /// one no reply carried yet.
    pub(crate) fn grant_unsent(&self, w: WorkerId, revision: u64) -> bool {
        self.grant_unsent_peer(PeerKey::Worker(w), revision)
    }

    fn grant_unsent_peer(&self, peer: PeerKey, revision: u64) -> bool {
        lock(&self.0.facts).get(&peer).is_some_and(|f| f.grant_welcomed.is_some_and(|r| r != revision) && f.grant_sent != Some(revision))
    }

    pub(crate) fn grant_went(&self, w: WorkerId, revision: u64, welcome: bool) {
        self.grant_went_peer(PeerKey::Worker(w), revision, welcome);
    }

    fn grant_went_peer(&self, peer: PeerKey, revision: u64, welcome: bool) {
        let mut facts = lock(&self.0.facts);
        let f = facts.entry(peer).or_default();
        if welcome {
            f.grant_welcomed = Some(revision);
        }
        f.grant_sent = Some(revision);
    }

    /// Whether `w`'s managed config revision needs to be included on replies
    /// (different from the revision confirmed at Register or by `config_report`).
    pub(crate) fn config_due(&self, w: WorkerId, revision: u64) -> bool {
        self.config_due_peer(PeerKey::Worker(w), revision)
    }

    fn config_due_peer(&self, peer: PeerKey, revision: u64) -> bool {
        lock(&self.0.facts).get(&peer).is_some_and(|f| f.config_supported && f.config_welcomed.is_some_and(|r| r != revision))
    }

    /// Whether a waiting exchange of `w` should wake now to push a new managed config.
    pub(crate) fn config_unsent(&self, w: WorkerId, revision: u64) -> bool {
        self.config_unsent_peer(PeerKey::Worker(w), revision)
    }

    fn config_unsent_peer(&self, peer: PeerKey, revision: u64) -> bool {
        lock(&self.0.facts).get(&peer).is_some_and(|f| f.config_supported && f.config_welcomed.is_some_and(|r| r != revision) && f.config_sent != Some(revision))
    }

    pub(crate) fn config_went(&self, w: WorkerId, revision: u64, welcome: bool, supported: bool) {
        self.config_went_peer(PeerKey::Worker(w), revision, welcome, supported);
    }

    fn config_went_peer(&self, peer: PeerKey, revision: u64, welcome: bool, supported: bool) {
        let mut facts = lock(&self.0.facts);
        let f = facts.entry(peer).or_default();
        if welcome {
            f.config_supported = supported;
            f.config_welcomed = Some(revision);
        }
        f.config_sent = Some(revision);
    }

    pub(crate) fn config_acked(&self, w: WorkerId, applied_revision: u64) {
        self.config_acked_peer(PeerKey::Worker(w), applied_revision);
    }

    fn config_acked_peer(&self, peer: PeerKey, applied_revision: u64) {
        let mut facts = lock(&self.0.facts);
        if let Some(f) = facts.get_mut(&peer)
            && f.config_welcomed.is_some()
        {
            f.config_welcomed = Some(applied_revision);
        }
    }

    pub(crate) fn set_runtimes(&self, w: WorkerId, runtimes: Vec<crate::execution::worker::RuntimeCap>) {
        let mut facts = lock(&self.0.facts);
        facts.entry(PeerKey::Worker(w)).or_default().runtimes = Some(runtimes);
    }

    /// The counts a link's view shows: its pending commands as of its last
    /// exchange, and its stopped streams when they were read again.
    fn counted_peer(&self, peer: PeerKey, pending: u32, stopped: Option<u32>) {
        let now = self.now();
        if let Some(l) = lock(&self.0.facts).get_mut(&peer).and_then(|f| f.link.as_mut()) {
            l.commands_pending = pending;
            if let Some(n) = stopped {
                l.streams_stopped = n;
                l.stopped_at = now;
            }
        }
    }

    /// Whether `peer`'s stopped streams are due a read: at most every
    /// `STOPPED_EVERY` on an exchange, not on every one.
    fn stopped_due_peer(&self, peer: PeerKey) -> bool {
        let now = self.now();
        lock(&self.0.facts).get(&peer).and_then(|f| f.link.as_ref()).is_some_and(|l| now.saturating_sub(l.stopped_at) >= STOPPED_EVERY.as_millis() as u64)
    }

    #[cfg(test)]
    pub fn faults(&self) -> std::sync::MutexGuard<'_, Faults> {
        lock(&self.0.faults)
    }

    /// The events `principal` has held past a hole, taken out.
    fn take_held(&self, principal: &str) -> Vec<WireEvent> {
        let mut held = lock(&self.0.held);
        let keys: Vec<_> = held.keys().filter(|(p, _)| p == principal).cloned().collect();
        keys.into_iter().flat_map(|k| held.remove(&k).unwrap_or_default().into_values()).collect()
    }

    /// Hold what came past a hole, at most `HOLD_MAX` per stream, and
    /// `HOLD_WORKER_MAX` events and `HOLD_WORKER_BYTES` per worker,
    /// the lowest sequences first.
    fn hold(&self, principal: &str, stream: &str, events: Vec<WireEvent>) {
        if events.is_empty() {
            return;
        }
        let mut held = lock(&self.0.held);
        let (mut n, mut bytes) =
            held.iter().filter(|((p, s), _)| p == principal && s != stream).flat_map(|(_, h)| h.values()).fold((0usize, 0usize), |(n, b), e| (n + 1, b + e.bytes.len()));
        let h = held.entry((principal.to_string(), stream.to_string())).or_default();
        for e in events {
            h.insert(e.seq, e);
        }
        while h.len() > HOLD_MAX {
            h.pop_last();
        }
        let mut keep = BTreeMap::new();
        for (seq, e) in std::mem::take(h) {
            if n + 1 > HOLD_WORKER_MAX || bytes + e.bytes.len() > HOLD_WORKER_BYTES {
                break;
            }
            n += 1;
            bytes += e.bytes.len();
            keep.insert(seq, e);
        }
        *h = keep;
    }

    /// How many events `principal` holds now (T08's bound).
    pub fn held_count(&self, principal: &str) -> usize {
        lock(&self.0.held).iter().filter(|((p, _), _)| p == principal).map(|(_, h)| h.len()).sum()
    }
}

/// The link's facts the views show: from this control
/// plane's memory of each worker's Register and exchanges, this boot.
impl LinkSource for Links {
    fn capacity(&self, w: WorkerId) -> Option<CapacityNow> {
        lock(&self.0.facts).get(&PeerKey::Worker(w)).and_then(|f| f.capacity.clone())
    }

    fn link(&self, w: WorkerId) -> Option<LinkView> {
        let l = lock(&self.0.facts).get(&PeerKey::Worker(w)).and_then(|f| f.link.clone())?;
        let held = self.held_count(&cs::worker_principal(w));
        Some(LinkView {
            connection: l.connection,
            session_age_ms: self.now().saturating_sub(l.session_at),
            minor: l.minor,
            features: l.features,
            commands_pending: l.commands_pending,
            events_held: held.min(u32::MAX as usize) as u32,
            streams_stopped: l.streams_stopped,
            inventory_rev: l.inventory_rev,
            last_register_at: Some(l.registered_at),
        })
    }

    fn provider_link(&self, p: ProviderId) -> Option<LinkView> {
        let l = lock(&self.0.facts).get(&PeerKey::Provider(p)).and_then(|f| f.link.clone())?;
        let held = self.held_count(&cs::provider_principal(p));
        Some(LinkView {
            connection: l.connection,
            session_age_ms: self.now().saturating_sub(l.session_at),
            minor: l.minor,
            features: l.features,
            commands_pending: l.commands_pending,
            events_held: held.min(u32::MAX as usize) as u32,
            streams_stopped: l.streams_stopped,
            inventory_rev: l.inventory_rev,
            last_register_at: Some(l.registered_at),
        })
    }

    /// Each runtime its last Register named, with the coverage its newest
    /// inventory reported for that instance (one it hasn't reported on:
    /// failed, saying so).
    fn runtimes(&self, w: WorkerId) -> Option<Vec<RuntimeSeen>> {
        let facts = lock(&self.0.facts);
        let f = facts.get(&PeerKey::Worker(w))?;
        let caps = f.runtimes.as_ref()?;
        Some(
            caps.iter()
                .map(|cap| RuntimeSeen {
                    cap: cap.clone(),
                    coverage: f.coverage.get(&cap.instance).cloned().unwrap_or_else(|| Coverage::Failed { why: "its inventory didn't report this runtime".into() }),
                })
                .collect(),
        )
    }
}

/// How often an exchange reads a worker's stopped streams again.
pub const STOPPED_EVERY: Duration = Duration::from_secs(10);

/// What a principal's link view counts, read under the lock at its Register:
/// its commands not acknowledged (only those the principal's negotiated
/// features cover), and its streams a conflict stopped.
fn link_counts_principal(c: &rusqlite::Connection, principal: &str) -> Result<(u32, u32)> {
    let features = cs::principal_features(c, principal)?;
    let pending = cs::outbox_pending(c, principal)?.into_iter().filter(|cmd| cmd.body.feature().is_none_or(|f| features.contains(f))).count();
    Ok((pending.min(u32::MAX as usize) as u32, stopped_streams_principal(c, principal)?))
}

/// The streams a conflict stopped on `principal`: their markers in `exec_events`.
fn stopped_streams_principal(c: &rusqlite::Connection, principal: &str) -> Result<u32> {
    let n: i64 = c.query_row("SELECT COUNT(*) FROM exec_events WHERE principal = ?1 AND stream LIKE '%!conflict'", [principal], |r| r.get(0))?;
    Ok(n.clamp(0, u32::MAX as i64) as u32)
}

/// A refused register waits `500 + 250 × min(6, refused)` ms, where
/// `refused` is how many were refused in the second before it, plus
/// `jitter` (0 to 500 ms).
pub fn register_wait(refused: u64, jitter: u64) -> u64 {
    500 + 250 * refused.min(6) + jitter
}

// ---- routes -----------------------------------------------------------------------------

pub fn routes(shared: Shared) -> Router<Shared> {
    let tuning = Tuning::default();
    // The signed routes: their headers checked before any body is read.
    let signed = Router::new()
        .route("/worker/v1/register", post(register_route).layer(DefaultBodyLimit::max(tuning.max_body_bytes as usize)))
        .route("/worker/v1/exchange", post(exchange_route).layer(DefaultBodyLimit::max(tuning.max_body_bytes as usize)))
        .route("/worker/v1/blobs/{digest}", get(blob_get).put(blob_put).layer(DefaultBodyLimit::max(crate::artifacts::MAX)))
        .route("/worker/v1/blobs/{digest}/chunks/{index}", axum::routing::put(blob_put_chunk).layer(DefaultBodyLimit::max(crate::artifacts::MAX)))
        .route("/worker/v1/tokens/claim", post(tokens_claim_route).layer(DefaultBodyLimit::max(4096)))
        .route("/worker/v1/memory/context", post(memory_context_route).layer(DefaultBodyLimit::max(64 * 1024)))
        .route_layer(axum::middleware::from_fn_with_state(shared.clone(), pre_check))
        // Outside the check: its refusals are signed too.
        .route_layer(axum::middleware::from_fn_with_state(shared.clone(), sign_refusals));
    // A rotation's Enroll carries its old key's signing headers, so its
    // refusal is signed and bound to it: what tells the worker it never
    // committed. A first enrollment's carries none, and
    // nothing changes for it.
    let enroll = post(enroll_route).route_layer(axum::middleware::from_fn_with_state(shared.clone(), sign_refusals));
    // Long-lived worker-initiated live terminal WebSockets (`terminal.v1`):
    // authenticated by the exact same `pre_check` + `sign_refusals` layers,
    // but exempt from the 40 s `slow_client` request deadline (enforcing its
    // own keepalive pings, idle timeout, and per-worker stream caps).
    let terminal_ws = Router::new()
        .route("/worker/v1/terminal/{stream_id}", get(super::terminal::ws_route))
        .route_layer(axum::middleware::from_fn_with_state(shared.clone(), pre_check))
        .route_layer(axum::middleware::from_fn_with_state(shared, sign_refusals));
    Router::new().route("/worker/v1/enroll", enroll).merge(signed).route_layer(axum::middleware::from_fn(slow_client)).merge(terminal_ws)
}

/// Whether `path` is one of the worker transport's routes, exactly
/// (`/worker/v1/blobs/{digest}` with one segment, or
/// `/worker/v1/terminal/{stream_id}` with one CommandId segment): what the
/// tailnet listener and the site check let through unchecked.
pub fn is_route(path: &str) -> bool {
    match path {
        "/worker/v1/enroll" | "/worker/v1/register" | "/worker/v1/exchange" | "/worker/v1/tokens/claim" | "/worker/v1/memory/context" => true,
        p => {
            if let Some(rest) = p.strip_prefix("/worker/v1/terminal/") {
                return crate::execution::ids::CommandId::parse(rest).is_ok();
            }
            let Some(rest) = p.strip_prefix("/worker/v1/blobs/") else { return false };
            if Digest::parse(rest).is_ok() {
                return true;
            }
            // `/worker/v1/blobs/{digest}/chunks/{i}`
            let parts: Vec<&str> = rest.split('/').collect();
            matches!(parts.as_slice(), [d, "chunks", idx] if Digest::parse(d).is_ok() && idx.parse::<u32>().is_ok())
        }
    }
}

/// How long a worker's request may take, its body's upload and a long
/// poll's wait included (`max_wait_ms` and room to spare): past it, the
/// slow client is disconnected (T08), and what it held is let go.
pub const REQUEST_DEADLINE: Duration = Duration::from_secs(40);

async fn slow_client(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let deadline = deadline();
    match tokio::time::timeout(deadline, next.run(req)).await {
        Ok(res) => res,
        Err(_) => {
            say!("workers: a request took longer than {} s: its client is disconnected", deadline.as_secs());
            (StatusCode::REQUEST_TIMEOUT, [(header::CONNECTION, "close")], "too slow: disconnected").into_response()
        }
    }
}

fn deadline() -> Duration {
    #[cfg(test)]
    if let Some(d) = DEADLINE.with(|d| *d.borrow()) {
        return d;
    }
    REQUEST_DEADLINE
}

#[cfg(test)]
thread_local! {
    /// What a test does while a request's signature is checked, off the
    /// hub's lock (a drain or a revoke landing then).
    pub static CHECKED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = std::cell::RefCell::new(None);
}

#[cfg(test)]
thread_local! {
    /// A test's request deadline (T08's slow client).
    pub static DEADLINE: std::cell::RefCell<Option<Duration>> = const { std::cell::RefCell::new(None) };
}

/// A JSON body, signed for `session` with the control key: `x-wh-control-sig`.
fn signed(status: StatusCode, key: &Key, control: ControlId, session: SessionId, body: Vec<u8>) -> Response {
    let sig = enroll::sign_lines(key, &wire::exchange_reply_lines(control, session, &body));
    let mut res = (status, [(header::CONTENT_TYPE, "application/json")], body).into_response();
    if let Ok(v) = HeaderValue::from_str(&sig) {
        res.headers_mut().insert("x-wh-control-sig", v);
    }
    res
}

/// `POST /worker/v1/tokens/claim {activation, generation, hash}`: the hash of the secret the worker minted, kept for
/// that binding and generation (`control::agent_api::claim`); the same
/// hash again is the same token, renewed, and another is 410 `gone`. Its
/// reply is signed as an exchange's is, for the session the worker
/// registered with on this boot.
async fn tokens_claim_route(State(shared): State<Shared>, Extension(who): Extension<Authed>, Extension(named): Extension<BodyHash>, body: Bytes) -> Response {
    if who.is_provider() {
        return error(api_error(ErrorCode::Forbidden, "Providers do not claim run tokens."));
    }
    if let Err(r) = body_ok(&named, &body) {
        return r;
    }
    let req: super::agent_api::ClaimReq = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return error(api_error(ErrorCode::Malformed, format!("That isn't a token claim: {e}."))),
    };
    let links = shared.lock().workers.clone();
    let Some(session) = links.session_of(who.worker) else {
        return deny(unauthenticated("Register first: a token is claimed in a session.").into());
    };
    let mut core = shared.lock();
    let claimed = super::agent_api::claim(core.store.conn(), who.worker, &req);
    let key = match enroll::control_key(&mut core) {
        Ok(k) => k,
        Err(e) => return deny(unavailable("the control key", &e).into()),
    };
    match claimed {
        Ok(Ok(c)) => match serde_json::to_vec(&c) {
            Ok(bytes) => signed(StatusCode::OK, &key, who.control, session, bytes),
            Err(e) => deny(unavailable("a token's reply", &e.into()).into()),
        },
        Ok(Err(e)) => error(e),
        Err(e) => deny(unavailable("claiming a token", &e).into()),
    }
}

#[derive(Deserialize)]
struct WorkerMemoryContextReq {
    event: String,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    payload: serde_json::Value,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    binding: Option<BindingId>,
    #[serde(default)]
    block: Option<String>,
    #[serde(default)]
    memory: Option<String>,
    #[serde(default)]
    memory_auto: Option<bool>,
}

/// `POST /worker/v1/memory/context`: synchronous centralized memory hand-out for
/// hand-opened (adopted or newly started unmanaged) Rex panes on a host worker.
async fn memory_context_route(State(shared): State<Shared>, Extension(who): Extension<Authed>, Extension(named): Extension<BodyHash>, body: Bytes) -> Response {
    if !matches!(who.kind, AuthedKind::Host) {
        return error(api_error(ErrorCode::Forbidden, "Only host workers request pane memory context."));
    }
    if let Err(r) = body_ok(&named, &body) {
        return r;
    }
    let req: WorkerMemoryContextReq = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return error(api_error(ErrorCode::Malformed, format!("That isn't a memory context request: {e}."))),
    };
    let links = shared.lock().workers.clone();
    let Some(session) = links.session_of(who.worker) else {
        return deny(unauthenticated("Register first: memory context is requested in a session.").into());
    };
    let (docket, block_key, key) = {
        let mut core = shared.lock();
        let resolved = if let Some(bid) = req.binding {
            match core
                .store
                .conn()
                .query_row("SELECT docket FROM exec_adopted_panes WHERE binding_id = ?1 AND worker_id = ?2 AND ended_at IS NULL", params![bid.hex(), who.worker.hex()], |r| {
                    r.get::<_, String>(0)
                })
                .optional()
            {
                Ok(Some(d)) => (Some(d), super::live::message_key(bid)),
                Ok(None) => return error(api_error(ErrorCode::Forbidden, "That binding isn't an active adopted pane on this worker.")),
                Err(e) => return deny(unavailable("reading adopted pane", &e.into()).into()),
            }
        } else if let Some(blk) = req.block.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            match core
                .store
                .conn()
                .query_row("SELECT binding_id, docket FROM exec_adopted_panes WHERE worker_id = ?1 AND block = ?2 AND ended_at IS NULL", params![who.worker.hex(), blk], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .optional()
            {
                Ok(Some((bid_s, d))) => {
                    let bk = BindingId::parse(&bid_s).map(super::live::message_key).unwrap_or_else(|_| format!("worker:{}:{blk}", who.worker.short()));
                    (Some(d), bk)
                }
                Ok(None) => (None, format!("worker:{}:{blk}", who.worker.short())),
                Err(e) => return deny(unavailable("reading adopted pane", &e.into()).into()),
            }
        } else {
            (None, format!("worker:{}", who.worker.short()))
        };
        let key = match enroll::control_key(&mut core) {
            Ok(k) => k,
            Err(e) => return deny(unavailable("the control key", &e).into()),
        };
        (resolved.0, resolved.1, key)
    };
    let repo = req.repo.as_deref().map(str::trim).filter(|r| crate::memory::valid_repo(r));
    let context = match repo {
        Some(repo) => {
            let agent = req.agent.as_deref().filter(|s| !s.is_empty()).unwrap_or("agent");
            super::agent_api::memory_context_lookup(&shared, &req.event, agent, &req.payload, repo, docket.as_deref(), &block_key, None, req.memory.as_deref(), req.memory_auto)
                .await
        }
        None => None,
    };
    let reply = match context {
        Some(text) => json!({ "context": text }),
        None => json!({}),
    };
    match serde_json::to_vec(&reply) {
        Ok(bytes) => signed(StatusCode::OK, &key, who.control, session, bytes),
        Err(e) => deny(unavailable("a memory context reply", &e.into()).into()),
    }
}

async fn enroll_route(State(shared): State<Shared>, body: Bytes) -> Response {
    let req: Enroll = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(_) => return forbidden(),
    };
    let sh = shared.clone();
    match tokio::task::spawn_blocking(move || enroll::enroll(&sh, &req)).await {
        Ok(Ok(e)) => (StatusCode::OK, axum::Json(e)).into_response(),
        Ok(Err(NotEnrolled::Code)) => forbidden(),
        Ok(Err(NotEnrolled::Bad(e))) => error(e),
        Err(e) => error(unavailable("enrolling", &anyhow!("{e}"))),
    }
}

/// A used, expired or unknown code: 403, with nothing more said.
fn forbidden() -> Response {
    error(api_error(ErrorCode::Forbidden, "This code can't enroll a worker."))
}

// ---- register ---------------------------------------------------------------------------

async fn register_route(State(shared): State<Shared>, Extension(who): Extension<Authed>, Extension(named): Extension<BodyHash>, body: Bytes) -> Response {
    if let Err(r) = body_ok(&named, &body) {
        return r;
    }
    let links = shared.lock().workers.clone();
    // At most 8 at once, once authenticated; the ninth waits, with jitter.
    let Ok(_permit) = links.0.registers.clone().try_acquire_owned() else {
        // The wait grows with the refusals in the last second, since
        // a `try_acquire` has no queue to measure.
        let mut e = api_error(ErrorCode::AdmissionPressure, "Eight workers are registering: try again shortly.");
        let wait = register_wait(links.refuse_register(), jitter(501));
        e.retry_after_ms = Some(wait);
        let mut res = error(e);
        if let Ok(v) = HeaderValue::from_str(&wait.div_ceil(1000).to_string()) {
            res.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return res;
    };
    #[cfg(test)]
    if !who.is_provider() {
        let delay = links.faults().register_delays.get(&who.worker).copied();
        if let Some(d) = delay {
            tokio::time::sleep(d).await;
        }
    }
    let r: Register = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return error(api_error(ErrorCode::Malformed, format!("That isn't a Register: {e}."))),
    };
    let sh = shared.clone();
    let res = tokio::task::spawn_blocking(move || register(&sh, &who, r).map(|w| (w, who.control))).await;
    match res {
        Ok(Ok((w, control))) => {
            // The reply is signed over its exact bytes, as an exchange's is.
            let body = serde_json::to_vec(&w).unwrap_or_default();
            let key = enroll::control_key(&mut shared.lock());
            let key = match key {
                Ok(k) => k,
                Err(e) => return error(unavailable("the control key", &e)),
            };
            let sig = enroll::sign_lines(&key, &wire::register_reply_lines(control, w.header.session, &body));
            let mut res = (StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], body).into_response();
            if let Ok(v) = HeaderValue::from_str(&sig) {
                res.headers_mut().insert("x-wh-control-sig", v);
            }
            res
        }
        Ok(Err(e)) => deny(e),
        Err(e) => error(unavailable("a register", &anyhow!("{e}"))),
    }
}

/// Up to `max` ms, from the system's randomness.
fn jitter(max: u64) -> u64 {
    let b = crate::record::keys::random32();
    u64::from_le_bytes(b[..8].try_into().unwrap_or_default()) % max.max(1)
}

/// Negotiate the minor version: `min(theirs.max, ours.max)` if it's
/// at least `max(theirs.min, ours.min)`.
pub fn negotiate(v: u16, theirs: (u16, u16)) -> Option<u16> {
    if v != wire::PROTOCOL_MAJOR {
        return None;
    }
    let ours = (0, wire::PROTOCOL_MINOR);
    let minor = theirs.1.min(ours.1);
    (minor >= theirs.0.max(ours.0)).then_some(minor)
}

/// Negotiate features for `principal` at protocol `minor`:
/// when `caps` is present, intersect its features with `FEATURES` at `minor`;
/// when `caps` is `None`, preserve the stored features (filtered by `FEATURES`
/// and `minor`) just as `exec_workers.capabilities` is preserved.
pub(crate) fn negotiated_features(c: &rusqlite::Connection, principal: &str, caps: Option<&crate::execution::worker::Capabilities>, minor: u16) -> Result<BTreeSet<String>> {
    let offered: BTreeSet<String> = match caps {
        Some(c) => c.features.clone(),
        None => cs::principal_features(c, principal)?,
    };
    Ok(offered.into_iter().filter(|f| FEATURES.contains(&f.as_str()) && wire::feature_minor(f) <= minor).collect())
}

/// A Register under the hub lock, in one transaction: negotiation, the new
/// session, the Rex installations, the verdicts, the acks; then the
/// signed Welcome.
pub fn register(shared: &Shared, who: &Authed, r: Register) -> std::result::Result<Welcome, Deny> {
    let principal = r.principal;
    let principal_ok = match who.kind {
        // A sandbox worker's Register matches on its derived
        // worker ID and whsbx1 credential, not on the enrollment it names; the
        // signed Welcome returns the row's current enrollment.
        AuthedKind::Sandbox { .. } => matches!(principal, Principal::Worker { worker, .. } if worker == who.worker),
        _ => principal == who.principal(),
    };
    if !principal_ok {
        return Err(unauthenticated("The Register names another worker, or another enrollment, than its signature.").into());
    }
    if r.control != who.control {
        return Err(unauthenticated(format!("This control plane is {}, not {}.", who.control, r.control)).into());
    }
    let Some(minor) = negotiate(r.v, (r.minor_min, r.minor_max)) else {
        return Err(api_error(
            ErrorCode::UnsupportedVersion,
            format!(
                "This control plane speaks protocol {}.0 to {}.{}; the worker speaks {}.{} to {}.{}. Update the older one.",
                wire::PROTOCOL_MAJOR,
                wire::PROTOCOL_MAJOR,
                wire::PROTOCOL_MINOR,
                r.v,
                r.minor_min,
                r.v,
                r.minor_max
            ),
        )
        .into());
    };
    let tag = principal.tag();
    let session = SessionId(new_session_id());
    let at = crate::time::now_ms();
    if let AuthedKind::Provider(p) = who.kind {
        return register_provider(shared, who, p, r, minor, session, at);
    }
    if let AuthedKind::Sandbox { boot: cred_boot, row_exists, .. } = who.kind {
        if r.boot != cred_boot {
            return Err(unauthenticated("The Register names another boot than its sandbox credential.").into());
        }
        // A sandbox Register accepts only the row's current enrollment
        // or 0 ("a fresh pod, tell me"); any other non-zero enrollment (such as a
        // stale incarnation naming an older enrollment) is refused before clone
        // detection so it can never supersede the new session or poison boots.
        let claimed = principal.enrollment();
        if row_exists && claimed != 0 && claimed != who.enrollment {
            return Err(final_401("This sandbox enrolled again elsewhere: this enrollment is over.", NOT_ENROLLED));
        }
    }
    let claimed_enrollment = principal.enrollment();
    let caps = r.capabilities.as_ref().map(serde_json::to_string).transpose().map_err(|e| Deny::from(unavailable("a register", &e.into())))?;
    let report_json = r.config_report.as_ref().map(serde_json::to_string).transpose().map_err(|e| Deny::from(unavailable("a register", &e.into())))?;
    let mut core = shared.lock();
    let key = enroll::control_key(&mut core).map_err(|e| Deny::from(unavailable("the control key", &e)))?;
    let links = core.workers.clone();
    let check_boot_before_commit = !matches!(who.kind, AuthedKind::Sandbox { row_exists: false, .. });
    // Two boots taking turns as this worker are a clone: it's
    // quarantined, its attempts inspected, and both are refused.
    if check_boot_before_commit && links.note_boot_peer(PeerKey::Worker(who.worker), who.enrollment, r.boot) {
        let w = who.worker;
        let res = core.store.write(|tx| {
            let c = tx.conn();
            let n =
                c.execute("UPDATE exec_workers SET state = 'quarantined', updated_at = ?2 WHERE worker_id = ?1 AND state NOT IN ('revoked', 'quarantined')", params![w.hex(), at])?;
            if n > 0 {
                enroll::audit(c, "control", "quarantine", &cs::worker_principal(w), Some("two machines register as this worker"), &at)?;
                inspect_all(c, w, &at)?;
                say!("workers: {} ({}) registers from two machines: it's quarantined until an owner revokes it", who.label, w.short());
            }
            Ok(())
        });
        if let Err(e) = res {
            return Err(unavailable("a register", &e).into());
        }
        drop(core);
        links.poke(&cs::worker_principal(w));
        return Err(api_error(
            ErrorCode::DuplicateWorker,
            format!(
                "Two machines register as {}: it's quarantined. Revoke it (wh workers revoke {}), then on each machine run wh worker leave --new-key and enroll it on its own.",
                who.label, who.label
            ),
        )
        .into());
    }
    let is_sandbox = matches!(who.kind, AuthedKind::Sandbox { .. });
    let res = core.commit(&[Who::Hub, Who::Owner], |tx, s| {
        let c = tx.conn();
        let w = who.worker;
        if let AuthedKind::Sandbox { provider, ref sandbox, .. } = who.kind {
            // Re-read exec_providers.state (and key) inside the commit so a register
            // racing a revoke never leaves an active sandbox row behind.
            match provider_row(c, provider)? {
                Some(now_p) if now_p.state == "revoked" => {
                    return Ok(Err(final_401("This sandbox's provider was revoked here.", REVOKED)));
                }
                Some(now_p) if matches!(now_p.state.as_str(), "active" | "draining") && now_p.key == who.key => {}
                Some(_) => {
                    return Ok(Err(unauthenticated("This sandbox's provider isn't active or draining.").into()));
                }
                None => {
                    return Ok(Err(final_401("This sandbox's provider isn't enrolled here.", NOT_ENROLLED)));
                }
            }
            // A sandbox worker may register before its provider's
            // CapacityReserved lands ONLY while this provider's unassigned sandbox
            // rows (ones with no attempt yet) number fewer than its unbound offers.
            let exists: bool = c.query_row("SELECT EXISTS (SELECT 1 FROM exec_workers WHERE worker_id = ?1)", [w.hex()], |x| x.get(0))?;
            if !exists {
                let unassigned_rows: i64 = c.query_row(
                    "SELECT COUNT(*) FROM exec_workers w WHERE w.provider_id = ?1 AND w.kind = 'sandbox'
                       AND NOT EXISTS (SELECT 1 FROM exec_attempts a WHERE a.worker_id = w.worker_id)",
                    [provider.hex()],
                    |x| x.get(0),
                )?;
                let unbound_offers: i64 =
                    c.query_row("SELECT COUNT(*) FROM exec_attempts WHERE provider_id = ?1 AND worker_id IS NULL AND phase = 'offered'", [provider.hex()], |x| x.get(0))?;
                if unassigned_rows >= unbound_offers {
                    return Ok(Err(unauthenticated("No pending offer waits for this sandbox yet: register again after CapacityReserved.").into()));
                }
                super::providers::upsert_sandbox_worker(c, provider, sandbox, w, None, None, None, &at)?;
            }
        }
        type WorkerRegRow = (String, i64, Option<String>, String, Option<String>, Option<String>);
        let (state, enrollment, old_boot, grant, row_key, row_pubkey): WorkerRegRow =
            c.query_row("SELECT state, enrollment, boot_id, grant_json, key, pubkey FROM exec_workers WHERE worker_id = ?1", [w.hex()], |x| {
                Ok((x.get(0)?, x.get(1)?, x.get(2)?, x.get(3)?, x.get(4)?, x.get(5)?))
            })?;
        if state == "revoked" {
            return Ok(Err(final_401("This worker was revoked here.", REVOKED)));
        }
        if let AuthedKind::Sandbox { ref rk, .. } = who.kind {
            if let Some(k) = row_key.as_deref().filter(|k| !k.is_empty())
                && !enroll::rk_matches_wire(k, row_pubkey.as_deref(), rk)
            {
                if rk_matches_retired_key(c, w, rk)? {
                    return Ok(Err(final_401("This sandbox credential's receipt key belongs to a retired enrollment.", NOT_ENROLLED)));
                }
                return Ok(Err(unauthenticated("This sandbox credential's receipt key is not current yet; try again after CapacityReserved.").into()));
            }
            if claimed_enrollment != 0 && i64::from(claimed_enrollment) != enrollment {
                return Ok(Err(final_401("This sandbox enrolled again elsewhere: this enrollment is over.", NOT_ENROLLED)));
            }
        } else if enrollment != i64::from(who.enrollment) {
            return Ok(Err(final_401("This worker enrolled again elsewhere: this enrollment is over.", NOT_ENROLLED)));
        }
        // Its observation is current from its Register on, and its minor and
        // negotiated features are written on each Register
        // (keeping the prior features when `capabilities` is None).
        let worker_principal = cs::worker_principal(w);
        let prev_features = cs::principal_features(c, &worker_principal)?;
        let features = negotiated_features(c, &worker_principal, r.capabilities.as_ref(), minor)?;
        let features_json = serde_json::to_string(&features)?;
        c.execute(
            "UPDATE exec_workers SET connection = connection + 1, session_id = ?2, boot_id = ?3, capabilities = COALESCE(?4, capabilities), inventory_rev = ?5,
               commands_acked = ?6, last_seen_at = ?7, updated_at = ?7, obs_quality = 'current', minor = ?8, features = ?9,
               config_report_json = COALESCE(?10, config_report_json) WHERE worker_id = ?1",
            params![w.hex(), session.hex(), r.boot.hex(), caps, r.inventory.revision as i64, r.cursors.commands_acked as i64, at, i64::from(minor), features_json, report_json],
        )?;
        let connection: i64 = c.query_row("SELECT connection FROM exec_workers WHERE worker_id = ?1", [w.hex()], |x| x.get(0))?;
        // One driver per Rex: a Rex another live worker drives is a
        // duplicate, and both are quarantined until an owner revokes one;
        // each is audited once, and the other's attempts are inspected too.
        let mut instances: BTreeSet<String> = r.inventory.runtimes.iter().map(|rt| rt.instance.clone()).collect();
        if let Some(caps) = &r.capabilities {
            instances.extend(caps.runtimes.iter().map(|rt| rt.instance.clone()));
        }
        instances.remove("");
        let mut duplicate = false;
        for i in &instances {
            let holder: Option<(String, String)> = c
                .query_row(
                    "SELECT r.worker_id, w.state FROM exec_runtimes r JOIN exec_workers w ON w.worker_id = r.worker_id WHERE r.runtime = 'rex' AND r.instance = ?1",
                    [i],
                    |x| Ok((x.get(0)?, x.get(1)?)),
                )
                .optional()?;
            match holder {
                Some((other, st)) if other != w.hex() && st != "revoked" => {
                    duplicate = true;
                    for q in [other.as_str(), w.hex().as_str()] {
                        let n = c.execute(
                            "UPDATE exec_workers SET state = 'quarantined', updated_at = ?2 WHERE worker_id = ?1 AND state NOT IN ('revoked', 'quarantined')",
                            params![q, at],
                        )?;
                        if n > 0 {
                            enroll::audit(c, "control", "quarantine", &format!("worker:{q}"), Some(&format!("Rex {i} is driven by two workers")), &at)?;
                            say!("workers: Rex {i} is driven by two workers ({} and {}): both are quarantined until one is revoked", &other[..8], w.short());
                        }
                    }
                    if let Ok(o) = WorkerId::parse(&other) {
                        inspect_all(c, o, &at)?;
                    }
                }
                Some((other, _)) if other == w.hex() => {
                    c.execute("UPDATE exec_runtimes SET seen_at = ?2 WHERE runtime = 'rex' AND instance = ?1", params![i, at])?;
                }
                _ => {
                    c.execute(
                        "INSERT INTO exec_runtimes (runtime, instance, worker_id, seen_at) VALUES ('rex', ?1, ?2, ?3)
                         ON CONFLICT (runtime, instance) DO UPDATE SET worker_id = ?2, seen_at = ?3",
                        params![i, w.hex(), at],
                    )?;
                }
            }
        }
        let quarantined = duplicate || state == "quarantined";
        cs::ack_commands(c, &cs::worker_principal(w), r.cursors.commands_acked)?;
        // Rewrite any pending command whose feature is no longer
        // negotiated in place as a minor-0 no-op ReleaseOffer so cmd_seq never
        // leaves an unackable hole; replay previously superseded commands whose
        // feature is negotiated again; revive step-2 parked lineages on this home.
        cs::supersede_unsupported_outbox(c, &cs::worker_principal(w), &features)?;
        super::lineages::on_worker_registered(c, w, &at)?;
        if !features.is_subset(&prev_features) {
            let _ = crate::control::outbox::requeue_superseded(c, &worker_principal, &at)?;
        }
        let mut acks = Vec::new();
        for sc in &r.cursors.written {
            let committed: Option<i64> =
                c.query_row("SELECT committed FROM exec_cursors WHERE principal = ?1 AND stream = ?2", params![tag, admit::stream_key(&sc.stream)], |x| x.get(0)).optional()?;
            if let Some(seq) = committed {
                acks.push(StreamCursor { stream: sc.stream.clone(), seq: seq as u64 });
            }
        }
        let new_boot = old_boot.is_some_and(|b| b != r.boot.hex());
        let resume = verdicts(tx, s, w, &r, quarantined, is_sandbox, new_boot, &at)?;
        let voided = if new_boot { void_unused(tx, s, w, is_sandbox, &r)? } else { Vec::new() };
        let grant: Option<crate::execution::worker::Grant> = serde_json::from_str(&grant).ok();
        let config = cs::worker_config(tx.conn(), w)?;
        let counts = link_counts_principal(tx.conn(), &worker_principal)?;
        let rollover = if features.contains(wire::PQ_CRYPTO_FEATURE) { enroll::current_control_key_rollover(tx.conn())? } else { None };
        Ok(Ok((connection as u64, enrollment as u32, acks, resume, grant, config, counts, features, voided, rollover)))
    });
    let (connection, row_enrollment, acks, resume, grant, config, (pending, stopped), features, voided, rollover) = match res {
        Ok((Ok(x), _)) => x,
        Ok((Err(e), _)) => return Err(e),
        Err(e) => return Err(unavailable("a register", &e).into()),
    };
    for me in &voided {
        core.runs.clear_offer_queued(*me);
        links.clear_offer_tracking(*me);
        core.runs.changed(me.run);
    }
    core.runs.outbox.notify_waiters();
    core.runs.wake();
    apply_inventory_live(&mut core, who.worker, &r.inventory);
    core.live_changed();
    // The host follower looks again: the Rex this worker drives is its
    // worker's, never followed here as a basic host.
    core.rex_hosts_changed.notify_one();
    drop(core);
    let peer = PeerKey::Worker(who.worker);
    if !check_boot_before_commit {
        let _ = links.note_boot_peer(peer, row_enrollment, r.boot);
    }
    links.new_session_peer(peer, &cs::worker_principal(who.worker), session);
    links.seen_now(who.worker);
    lock(&links.0.unreachable).remove(&peer);
    {
        let link = LinkFacts {
            connection,
            session_at: links.now(),
            minor,
            features: features.clone(),
            commands_pending: pending,
            streams_stopped: stopped,
            stopped_at: links.now(),
            inventory_rev: r.inventory.revision,
            registered_at: at.clone(),
        };
        let mut facts = lock(&links.0.facts);
        let f = facts.entry(peer).or_default();
        f.link = Some(link);
        f.runtimes = r.capabilities.as_ref().map(|c| c.runtimes.clone());
        // The Welcome carries the grant: replies carry it again only once it changes.
        f.grant_welcomed = grant.as_ref().map(|g| g.revision);
        f.grant_sent = f.grant_welcomed;
        f.config_supported = features.contains(wire::CONFIG_FEATURE);
        f.config_welcomed = Some(config.revision);
        f.config_sent = Some(config.revision);
    }
    links.took_inventory(who.worker, &r.inventory);
    let welcome_principal = if is_sandbox { Principal::Worker { worker: who.worker, enrollment: row_enrollment } } else { principal };
    let welcome_config = (features.contains(wire::CONFIG_FEATURE) && config.revision > 0).then_some(config);
    let mut w = Welcome {
        header: Header { v: wire::PROTOCOL_MAJOR, minor, control: who.control, authority: who.authority, principal: welcome_principal, session, connection, boot: r.boot },
        features,
        grant,
        config: welcome_config,
        tuning: Tuning::default(),
        acks,
        resume,
        signature: None,
        control_key_rollover: rollover,
    };
    w.signature = Some(enroll::sign_lines(&key, &w.signed_lines()));
    say!("workers: {} ({}) registered: connection {connection}, boot {}", who.label, who.worker.short(), r.boot.short());
    Ok(w)
}

/// A provider's Register: stores its `PoolOffer`s, tracks its session,
/// negotiates features, and returns a signed `Welcome`.
fn register_provider(shared: &Shared, who: &Authed, p: ProviderId, r: Register, minor: u16, session: SessionId, at: String) -> std::result::Result<Welcome, Deny> {
    let principal = r.principal;
    let tag = principal.tag();
    let provider_principal = cs::provider_principal(p);
    // A provider's pool must be named `<own label>:<template>` with a valid template name.
    let mut valid_pools = Vec::with_capacity(r.pools.len());
    for offer in &r.pools {
        let expected = format!("{}:{}", who.label, offer.template);
        if offer.pool == expected && crate::control::pools::name_ok(&offer.template) {
            valid_pools.push(offer.clone());
        } else {
            say!("providers: {} ({}) offered invalid pool {:?} (template {:?}): dropped", who.label, p.short(), offer.pool, offer.template);
        }
    }
    let pools_json = serde_json::to_string(&valid_pools).map_err(|e| Deny::from(unavailable("encoding provider pools", &e.into())))?;
    let mut core = shared.lock();
    let key = enroll::control_key(&mut core).map_err(|e| Deny::from(unavailable("the control key", &e)))?;
    let links = core.workers.clone();
    let peer = PeerKey::Provider(p);
    if links.note_boot_peer(peer, who.enrollment, r.boot) {
        let res = core.store.write(|tx| {
            let c = tx.conn();
            let n = c.execute(
                "UPDATE exec_providers SET state = 'quarantined', updated_at = ?2 WHERE provider_id = ?1 AND state NOT IN ('revoked', 'quarantined')",
                params![p.hex(), at],
            )?;
            if n > 0 {
                enroll::audit(c, "control", "quarantine", &provider_principal, Some("two processes register as this provider"), &at)?;
                say!("providers: {} ({}) registers from two processes: it's quarantined until an owner revokes it", who.label, p.short());
            }
            Ok(())
        });
        if let Err(e) = res {
            return Err(unavailable("a provider register", &e).into());
        }
        drop(core);
        links.poke(&provider_principal);
        return Err(api_error(ErrorCode::DuplicateWorker, format!("Two processes register as provider {}: it's quarantined until revoked.", who.label)).into());
    }
    let res = core.commit(&[Who::Hub, Who::Owner], |tx, s| {
        let c = tx.conn();
        let (state, enrollment, old_boot, grant): (String, i64, Option<String>, String) =
            c.query_row("SELECT state, enrollment, boot_id, grant_json FROM exec_providers WHERE provider_id = ?1", [p.hex()], |x| {
                Ok((x.get(0)?, x.get(1)?, x.get(2)?, x.get(3)?))
            })?;
        if state == "revoked" {
            return Ok(Err(final_401("This provider was revoked here.", REVOKED)));
        }
        if enrollment != i64::from(who.enrollment) {
            return Ok(Err(final_401("This provider enrolled again elsewhere: this enrollment is over.", NOT_ENROLLED)));
        }
        let features = negotiated_features(c, &provider_principal, r.capabilities.as_ref(), minor)?;
        let features_json = serde_json::to_string(&features)?;
        c.execute(
            "UPDATE exec_providers SET connection = connection + 1, session_id = ?2, boot_id = ?3, pools = ?4,
               commands_acked = ?5, last_seen_at = ?6, updated_at = ?6, obs_quality = 'current', minor = ?7, features = ?8
             WHERE provider_id = ?1",
            params![p.hex(), session.hex(), r.boot.hex(), pools_json, r.cursors.commands_acked as i64, at, i64::from(minor), features_json],
        )?;
        let connection: i64 = c.query_row("SELECT connection FROM exec_providers WHERE provider_id = ?1", [p.hex()], |x| x.get(0))?;
        cs::ack_commands(c, &provider_principal, r.cursors.commands_acked)?;
        // A provider's new-boot Register reconciles its inventory;
        // acknowledged Offered attempts it no longer holds take A3 (`new_boot`).
        let new_boot = old_boot.as_deref().is_some_and(|b| b != r.boot.hex());
        let voided = if new_boot { void_unused_provider(tx, s, p, &r)? } else { Vec::new() };
        let c = tx.conn();
        let mut resume = Vec::new();
        for resv in &r.inventory.reservations {
            let live = cs::attempt(c, resv.attempt)?.is_some_and(|a| a.provider_id == Some(p) && a.worker_id.is_none() && a.phase == AttemptPhase::Offered);
            resume.push(ResumeVerdict { attempt: resv.attempt, verdict: if live { Verdict::Continue } else { Verdict::Void } });
        }
        let mut acks = Vec::new();
        for sc in &r.cursors.written {
            let committed: Option<i64> =
                c.query_row("SELECT committed FROM exec_cursors WHERE principal = ?1 AND stream = ?2", params![tag, admit::stream_key(&sc.stream)], |x| x.get(0)).optional()?;
            if let Some(seq) = committed {
                acks.push(StreamCursor { stream: sc.stream.clone(), seq: seq as u64 });
            }
        }
        let grant: Option<crate::execution::worker::Grant> = serde_json::from_str(&grant).ok();
        let counts = link_counts_principal(c, &provider_principal)?;
        let rollover = if features.contains(wire::PQ_CRYPTO_FEATURE) { enroll::current_control_key_rollover(c)? } else { None };
        Ok(Ok((connection as u64, acks, resume, grant, counts, features, voided, rollover)))
    });
    let (connection, acks, resume, grant, (pending, stopped), features, voided, rollover) = match res {
        Ok((Ok(x), _)) => x,
        Ok((Err(e), _)) => return Err(e),
        Err(e) => return Err(unavailable("a provider register", &e).into()),
    };
    for me in &voided {
        core.runs.clear_offer_queued(*me);
        links.clear_offer_tracking(*me);
        core.runs.changed(me.run);
    }
    core.runs.outbox.notify_waiters();
    core.runs.wake();
    core.live_changed();
    drop(core);
    links.new_session_peer(peer, &provider_principal, session);
    links.seen_now_provider(p);
    lock(&links.0.unreachable).remove(&peer);
    {
        let link = LinkFacts {
            connection,
            session_at: links.now(),
            minor,
            features: features.clone(),
            commands_pending: pending,
            streams_stopped: stopped,
            stopped_at: links.now(),
            inventory_rev: 0,
            registered_at: at.clone(),
        };
        let mut facts = lock(&links.0.facts);
        let f = facts.entry(peer).or_default();
        f.link = Some(link);
        f.grant_welcomed = grant.as_ref().map(|g| g.revision);
        f.grant_sent = f.grant_welcomed;
    }
    let mut w = Welcome {
        header: Header { v: wire::PROTOCOL_MAJOR, minor, control: who.control, authority: who.authority, principal, session, connection, boot: r.boot },
        features,
        grant,
        config: None,
        tuning: Tuning::default(),
        acks,
        resume,
        signature: None,
        control_key_rollover: rollover,
    };
    w.signature = Some(enroll::sign_lines(&key, &w.signed_lines()));
    say!("providers: {} ({}) registered: connection {connection}, {} pool(s), boot {}", who.label, p.short(), valid_pools.len(), r.boot.short());
    Ok(w)
}

/// A provider's new boot voids acknowledged Offered attempts it no
/// longer holds in its Register inventory (A3, `new_boot`, retryable). Returns
/// the ended attempts so the caller clears in-memory tracking and notifies watchers.
fn void_unused_provider(tx: &mut crate::store::Tx<'_>, s: &mut crate::hub::Signer<'_>, p: ProviderId, r: &Register) -> Result<Vec<AttemptRef>> {
    let held: BTreeSet<AttemptRef> = r.inventory.reservations.iter().map(|x| x.attempt).collect();
    let rows: Vec<(String, u32)> = {
        let c = tx.conn();
        let mut st = c.prepare(
            "SELECT a.run_id, a.n FROM exec_attempts a
             WHERE a.provider_id = ?1 AND a.worker_id IS NULL AND a.phase = 'offered'
               AND EXISTS (SELECT 1 FROM exec_outbox o WHERE o.run_id = a.run_id AND o.n = a.n AND o.principal = ?2 AND o.state = 'acked' AND o.body LIKE '%\"type\":\"reserve_capacity\"%')",
        )?;
        st.query_map(params![p.hex(), cs::provider_principal(p)], |x| Ok((x.get(0)?, x.get(1)?)))?.collect::<rusqlite::Result<_>>()?
    };
    let mut ended = Vec::new();
    for (run, n) in rows {
        let me = AttemptRef { run: crate::execution::ids::RunId::parse(&run).map_err(|e| anyhow!("{e}"))?, n };
        if held.contains(&me) {
            continue;
        }
        let (Some(run), Some(a)) = (cs::run(tx.conn(), me.run)?, cs::attempt(tx.conn(), me)?) else { continue };
        if let Ok(step) = tr::step(&a.attempt(), &Event::NewBoot, Actor::Observer) {
            admit::apply(tx, s, &run, &a, step, Effects { end: Some(End { retryable: true, ..End::new(Outcome::NotStarted, ReasonCode::NewBoot) }), ..Default::default() })?;
            ended.push(me);
        }
    }
    Ok(ended)
}

/// Queue `Inspect {attempt}` for `worker` unless one is pending for it
/// already: one at a time per attempt.
pub fn inspect(c: &rusqlite::Connection, worker: WorkerId, attempt: AttemptRef, revision: u64, at: &str) -> Result<bool> {
    inspect_seq(c, worker, attempt, revision, at).map(|(_, new)| new)
}

/// `inspect`, with the `cmd_seq` of the Inspect pending for `attempt` (the
/// one already there, or the one queued now), and whether it's new: the liveness
/// sweep counts a remote pass once the worker acknowledges it.
pub fn inspect_seq(c: &rusqlite::Connection, worker: WorkerId, attempt: AttemptRef, revision: u64, at: &str) -> Result<(u64, bool)> {
    let principal = cs::worker_principal(worker);
    let pending: Option<i64> = c
        .query_row(
            "SELECT cmd_seq FROM exec_outbox WHERE principal = ?1 AND state = 'pending' AND run_id = ?2 AND n = ?3 AND json_extract(body, '$.body.type') = 'inspect'
             ORDER BY cmd_seq LIMIT 1",
            params![principal, attempt.run.hex(), attempt.n],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(seq) = pending {
        return Ok((seq as u64, false));
    }
    let cmd = cs::outbox_push(c, &principal, Lane::Control, Some(attempt), Some(revision), Command::Inspect(wire::Inspect { attempt: Some(attempt) }), at)?;
    Ok((cmd.cmd_seq, true))
}

/// A canceled run's live attempt on `worker`: its `Cancel` (closing its
/// pane) queued again, unless one is pending for it already.
fn cancel_again(c: &rusqlite::Connection, worker: WorkerId, a: &cs::AttemptRow, at: &str) -> Result<bool> {
    let principal = cs::worker_principal(worker);
    let me = a.attempt_ref();
    let pending: bool = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM exec_outbox WHERE principal = ?1 AND state = 'pending' AND run_id = ?2 AND n = ?3 AND json_extract(body, '$.body.type') = 'cancel')",
        params![principal, me.run.hex(), me.n],
        |r| r.get(0),
    )?;
    if pending {
        return Ok(false);
    }
    let generation = cs::binding_of(c, me)?.map(|b| b.generation);
    let body = Command::Cancel(wire::Cancel { attempt: me, generation, reason: ReasonCode::CanceledByOwner, close_pane: true });
    cs::outbox_push(c, &principal, Lane::Control, Some(me), Some(a.revision), body, at)?;
    Ok(true)
}

/// An Inspect for each of `worker`'s live attempts.
fn inspect_all(c: &rusqlite::Connection, worker: WorkerId, at: &str) -> Result<()> {
    let mut st = c.prepare("SELECT run_id, n, revision FROM exec_attempts WHERE worker_id = ?1 AND phase <> 'ended'")?;
    let rows: Vec<(String, u32, i64)> = st.query_map([worker.hex()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
    for (run, n, rev) in rows {
        let a = AttemptRef { run: crate::execution::ids::RunId::parse(&run).map_err(|e| anyhow!("{e}"))?, n };
        inspect(c, worker, a, rev as u64, at)?;
    }
    Ok(())
}

/// A new session's ID; a test may fix the next one (the wire fixtures).
fn new_session_id() -> crate::execution::ids::Id128 {
    #[cfg(test)]
    if let Some(id) = NEXT_SESSION.with(|n| n.borrow_mut().take()) {
        return id;
    }
    cs::new_id()
}

#[cfg(test)]
thread_local! {
    pub static NEXT_SESSION: std::cell::RefCell<Option<crate::execution::ids::Id128>> = const { std::cell::RefCell::new(None) };
}

/// Whether an inventory reads every runtime in full.
fn complete(inv: &Inventory) -> bool {
    !inv.runtimes.is_empty() && inv.runtimes.iter().all(|rt| matches!(rt.coverage, Coverage::Complete))
}

/// The attempts an inventory shows live: a launch whose pane is there,
/// with its binding, generation and correlation (as a Register's verdict
/// reads it).
fn live_in(inv: &Inventory) -> Vec<AttemptRef> {
    inv.launches
        .iter()
        .filter(|l| inv.runtimes.iter().flat_map(|rt| rt.panes.iter()).any(|p| p.binding == Some((l.binding, l.generation)) && p.correlation == Some(l.correlation)))
        .map(|l| l.attempt)
        .collect()
}

/// One verdict per attempt in the worker's inventory:
/// - `stop` for one this control plane ended, canceled or superseded while
///   the worker had launched it (a launch, or its reservation Launched), or
///   doesn't know but the worker launched;
/// - `void` only for an offer or reservation never launched that this
///   control plane doesn't hold;
/// - `inspect` under partial coverage of any runtime, on a quarantined Rex,
///   or for an attempt a stream conflict quarantined (an Inspect follows);
/// - else `continue`, and an Unknown attempt the inventory shows live,
///   with its correlation and generation under complete coverage, is
///   restored (A23).
///
/// Each one seen is current. A live attempt of this worker's that a
/// complete inventory doesn't hold gets an Inspect too.
#[allow(clippy::too_many_arguments)]
fn verdicts(
    tx: &mut crate::store::Tx<'_>,
    s: &mut crate::hub::Signer<'_>,
    w: WorkerId,
    r: &Register,
    quarantined: bool,
    is_sandbox: bool,
    new_boot: bool,
    at: &str,
) -> Result<Vec<ResumeVerdict>> {
    let mut held: BTreeSet<AttemptRef> = r.inventory.reservations.iter().map(|x| x.attempt).collect();
    held.extend(r.inventory.launches.iter().map(|x| x.attempt));
    let full = complete(&r.inventory);
    let mut out = Vec::new();
    for attempt in held.iter().copied() {
        let c = tx.conn();
        let launched = r.inventory.launches.iter().any(|l| l.attempt == attempt)
            || r.inventory.reservations.iter().any(|x| x.attempt == attempt && x.state == crate::execution::journal::ReservationState::Launched);
        let verdict = match (cs::run(c, attempt.run)?, cs::attempt(c, attempt)?) {
            (Some(run), Some(a)) if a.worker_id == Some(w) && a.phase != AttemptPhase::Ended => {
                let launch = r.inventory.launches.iter().filter(|l| l.attempt == attempt).max_by_key(|l| l.spawn);
                let live_pane = launch.and_then(|l| {
                    r.inventory.runtimes.iter().flat_map(|rt| rt.panes.iter()).find(|p| p.binding == Some((l.binding, l.generation)) && p.correlation == Some(l.correlation))
                });
                let live = live_pane.is_some();
                c.execute(
                    "UPDATE exec_attempts SET obs_quality = 'current', obs_reason = NULL, obs_at = ?3 WHERE run_id = ?1 AND n = ?2",
                    params![attempt.run.hex(), attempt.n, at],
                )?;
                if run.desired == crate::execution::state::Desired::Cancel {
                    // A cancel is a standing order. The Cancel the run
                    // sent may have died with a revoke or an old enrollment:
                    // it's issued again, beside the Stop.
                    cancel_again(c, w, &a, at)?;
                    Verdict::Stop
                } else if run.current_n != Some(attempt.n) {
                    Verdict::Stop
                } else if quarantined || !full || a.reason == Some(ReasonCode::StreamConflict) {
                    inspect(c, w, attempt, a.revision, at)?;
                    Verdict::Inspect
                } else {
                    if a.phase == AttemptPhase::Unknown
                        && live
                        && let Ok(step) = tr::step(&a.attempt(), &Event::Reconcile(Evidence::Live), Actor::Observer)
                    {
                        admit::apply(tx, s, &run, &a, step, Effects::default())?;
                    } else if matches!(a.phase, AttemptPhase::Suspended | AttemptPhase::Waking)
                        && let Some(pane) = live_pane
                    {
                        // A woken sandbox registers with the
                        // binding live; take A17 (Running) or A17w (Waiting).
                        let waiting = pane.state.as_deref() == Some("blocked") || pane.prompt.is_some();
                        if let Ok(step) = tr::step(&a.attempt(), &Event::Woken { waiting }, Actor::Worker) {
                            admit::apply(tx, s, &run, &a, step, Effects::default())?;
                        }
                    }
                    Verdict::Continue
                }
            }
            // Ended here, another worker's, or unknown: a launched one is
            // stopped; one never launched is let go.
            _ if launched => Verdict::Stop,
            _ => Verdict::Void,
        };
        out.push(ResumeVerdict { attempt, verdict });
    }
    // What a complete inventory leaves out of this worker's live attempts
    // (past Reserved: it had them) is inspected. For a sandbox worker whose
    // new boot reports a complete empty/clean inventory (deleted volume),
    // reconcile directly to Lost or NotStarted by positive proof.
    if full {
        let rows: Vec<(String, u32, i64)> = {
            let c = tx.conn();
            let mut st = c.prepare("SELECT run_id, n, revision FROM exec_attempts WHERE worker_id = ?1 AND phase NOT IN ('ended', 'offered')")?;
            st.query_map([w.hex()], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)))?.collect::<rusqlite::Result<_>>()?
        };
        for (run_hex, n, rev) in rows {
            let me = AttemptRef { run: crate::execution::ids::RunId::parse(&run_hex).map_err(|e| anyhow!("{e}"))?, n };
            if held.contains(&me) {
                continue;
            }
            if is_sandbox
                && new_boot
                && let (Some(run), Some(a)) = (cs::run(tx.conn(), me.run)?, cs::attempt(tx.conn(), me)?)
                && matches!(
                    a.phase,
                    AttemptPhase::Starting
                        | AttemptPhase::Running
                        | AttemptPhase::Waiting
                        | AttemptPhase::Suspended
                        | AttemptPhase::Waking
                        | AttemptPhase::Finishing
                        | AttemptPhase::Unknown
                )
            {
                reconcile_sandbox_missing(tx, s, &run, &a, at)?;
            } else {
                inspect(tx.conn(), w, me, rev as u64, at)?;
            }
        }
    }
    Ok(out)
}

/// Positive-proof reconciliation when a sandbox's volume was deleted or lost
/// (either a new boot with complete inventory omitting the attempt, or
/// `SandboxGone { volume_kept: false }`): moves to `Unknown` (A22) if needed,
/// then ends `NotStarted` (A24) if provably never activated or `Lost` (A25)
/// otherwise. Never guesses from time.
pub(crate) fn reconcile_sandbox_missing(tx: &mut crate::store::Tx<'_>, s: &mut crate::hub::Signer<'_>, run: &cs::RunRow, a: &cs::AttemptRow, at: &str) -> Result<()> {
    let me = a.attempt_ref();
    let (cur_run, cur) = if a.phase != AttemptPhase::Unknown {
        if let Ok(step) = tr::step(&a.attempt(), &Event::Reconcile(Evidence::Doubt), Actor::Observer) {
            let applied = admit::apply(tx, s, run, a, step, Effects { reason: Some(ReasonCode::Lost), ..Default::default() })?;
            (applied.run, applied.attempt)
        } else {
            (run.clone(), a.clone())
        }
    } else {
        (run.clone(), a.clone())
    };
    if cur.phase != AttemptPhase::Unknown {
        return Ok(());
    }
    let never_started = cur.prior_phase == Some(AttemptPhase::Starting) && !attempt_was_activated(tx.conn(), me)?;
    let (ev, outcome) = if never_started { (Event::Reconcile(Evidence::Unstarted), Outcome::NotStarted) } else { (Event::Reconcile(Evidence::Gone), Outcome::Lost) };
    if let Ok(step) = tr::step(&cur.attempt(), &ev, Actor::Observer) {
        let end = End { retryable: never_started, ..End::new(outcome, ReasonCode::Lost) };
        admit::apply(tx, s, &cur_run, &cur, step, Effects { end: Some(end), ..Default::default() })?;
        let _ = at;
    }
    Ok(())
}

/// Whether `attempt` ever reached a consumed activation or live binding.
fn attempt_was_activated(c: &rusqlite::Connection, attempt: AttemptRef) -> Result<bool> {
    let activated: bool = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM exec_bindings WHERE run_id = ?1 AND n = ?2 AND state IN ('live', 'stale', 'released'))
         OR EXISTS (SELECT 1 FROM exec_activations WHERE run_id = ?1 AND n = ?2 AND state = 'consumed')",
        params![attempt.run.hex(), attempt.n],
        |r| r.get(0),
    )?;
    Ok(activated)
}

/// A new boot voids the offers its old boot took and lost (A3): an
/// attempt Offered, Reserved or Preparing on this worker whose Offer it
/// acknowledged (or any Reserved/Preparing attempt on a sandbox worker),
/// that its inventory doesn't hold now. One whose Offer hasn't reached it
/// yet goes on to this boot.
fn void_unused(tx: &mut crate::store::Tx<'_>, s: &mut crate::hub::Signer<'_>, w: WorkerId, is_sandbox: bool, r: &Register) -> Result<Vec<AttemptRef>> {
    let held: BTreeSet<AttemptRef> = r.inventory.reservations.iter().map(|x| x.attempt).chain(r.inventory.launches.iter().map(|x| x.attempt)).collect();
    let rows: Vec<(String, u32)> = {
        let c = tx.conn();
        if is_sandbox {
            let mut st = c.prepare("SELECT a.run_id, a.n FROM exec_attempts a WHERE a.worker_id = ?1 AND a.phase IN ('reserved', 'preparing')")?;
            st.query_map([w.hex()], |x| Ok((x.get(0)?, x.get(1)?)))?.collect::<rusqlite::Result<_>>()?
        } else {
            let mut st = c.prepare(
                "SELECT a.run_id, a.n FROM exec_attempts a WHERE a.worker_id = ?1 AND a.phase IN ('offered', 'reserved', 'preparing')
                   AND EXISTS (SELECT 1 FROM exec_outbox o WHERE o.run_id = a.run_id AND o.n = a.n AND o.principal = ?2 AND o.state = 'acked' AND o.body LIKE '%\"type\":\"offer\"%')",
            )?;
            st.query_map(params![w.hex(), cs::worker_principal(w)], |x| Ok((x.get(0)?, x.get(1)?)))?.collect::<rusqlite::Result<_>>()?
        }
    };
    let mut ended = Vec::new();
    for (run, n) in rows {
        let me = AttemptRef { run: crate::execution::ids::RunId::parse(&run).map_err(|e| anyhow!("{e}"))?, n };
        if held.contains(&me) {
            continue;
        }
        let (Some(run), Some(a)) = (cs::run(tx.conn(), me.run)?, cs::attempt(tx.conn(), me)?) else { continue };
        if let Ok(step) = tr::step(&a.attempt(), &Event::NewBoot, Actor::Observer) {
            admit::apply(tx, s, &run, &a, step, Effects { end: Some(End { retryable: true, ..End::new(Outcome::NotStarted, ReasonCode::NewBoot) }), ..Default::default() })?;
            ended.push(me);
        }
    }
    Ok(ended)
}

// ---- exchange ---------------------------------------------------------------------------

async fn exchange_route(State(shared): State<Shared>, Extension(who): Extension<Authed>, Extension(named): Extension<BodyHash>, body: Bytes) -> Response {
    if let Err(r) = body_ok(&named, &body) {
        return r;
    }
    let req: ExchangeRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return error(api_error(ErrorCode::Malformed, format!("That isn't an exchange: {e}."))),
    };
    match exchange(&shared, &who, req).await {
        Ok((key, control, session, bytes)) => {
            #[cfg(test)]
            {
                let links = shared.lock().workers.clone();
                let (drop, delay) = {
                    let mut f = links.faults();
                    let d = f.drop_replies > 0;
                    if d {
                        f.drop_replies -= 1;
                    }
                    (d, f.delay)
                };
                if let Some(d) = delay {
                    tokio::time::sleep(d).await;
                }
                if drop {
                    return error(api_error(ErrorCode::Unavailable, "a reply lost on its way (a test's fault)"));
                }
            }
            signed(StatusCode::OK, &key, control, session, bytes)
        }
        Err(e) => deny(e),
    }
}

/// One exchange: checked against the session, its commands acknowledged,
/// its events admitted (with what's held past a hole), its inventory taken
/// or a snapshot asked for; then, if it brought nothing and nothing waits
/// for it, it waits up to `wait_ms` for a command, or until a newer
/// exchange of its session comes. The reply's bytes, for signing.
pub async fn exchange(shared: &Shared, who: &Authed, req: ExchangeRequest) -> std::result::Result<(Key, ControlId, SessionId, Vec<u8>), Deny> {
    let tuning = Tuning::default();
    let h = &req.header;
    if h.v != wire::PROTOCOL_MAJOR || h.control != who.control || h.authority != who.authority || h.principal != who.principal() {
        return Err(unauthenticated("The exchange's header isn't this peer's, at this control plane and enrollment.").into());
    }
    if let AuthedKind::Sandbox { boot: cred_boot, row_exists, .. } = who.kind {
        // Refuse an exchange from a row-less sandbox name before
        // `links.begin` / `seen_now_peer` so ghost names leave no per-name memory.
        if !row_exists {
            return Err(unauthenticated("Register first: this sandbox has no session yet.").into());
        }
        if h.boot != cred_boot {
            return Err(unauthenticated("The exchange names another boot than its sandbox credential.").into());
        }
    }
    if req.events.len() > tuning.max_events as usize {
        return Err(api_error(ErrorCode::Malformed, format!("An exchange carries at most {} events.", tuning.max_events)).into());
    }
    if req.events.iter().any(|e| e.bytes.len() > tuning.max_event_bytes as usize) {
        return Err(api_error(ErrorCode::Malformed, format!("An event is at most {} bytes.", tuning.max_event_bytes)).into());
    }
    let principal = who.principal_tag();
    let peer = who.peer_key();
    let (key, links, rpc) = {
        let mut core = shared.lock();
        (enroll::control_key(&mut core).map_err(|e| Deny::from(unavailable("the control key", &e)))?, core.workers.clone(), core.rpc.clone())
    };
    // If this provider is already revoked and still has
    // pending ReleaseSandbox / Revoke commands (e.g. it was between polls when revoked),
    // deliver them once in a signed 200 reply without admitting events, then final 401 after.
    if let AuthedKind::Provider(p) = who.kind {
        let drain_cmds: Option<Vec<WireCommand>> = {
            let mut core = shared.lock();
            let is_revoked = provider_row(core.store.conn(), p).map_err(|e| Deny::from(unavailable("reading a provider", &e)))?.is_some_and(|r| r.state == "revoked");
            if is_revoked {
                let pending = cs::outbox_pending(core.store.conn(), &principal).map_err(|e| Deny::from(unavailable("reading commands", &e)))?;
                let revoke_cmds: Vec<WireCommand> = pending.into_iter().filter(|c| matches!(c.body, Command::Revoke(_) | Command::ReleaseSandbox(_))).collect();
                if revoke_cmds.is_empty() {
                    return Err(final_401("This provider was revoked here.", REVOKED));
                }
                if let Some(max_seq) = revoke_cmds.iter().map(|c| c.cmd_seq).max() {
                    let _ = core.store.write(|tx| {
                        cs::ack_commands(tx.conn(), &principal, max_seq)?;
                        Ok(())
                    });
                }
                Some(revoke_cmds)
            } else {
                None
            }
        };
        if let Some(revoke_cmds) = drain_cmds {
            let reply = ExchangeResponse {
                header: req.header.clone(),
                acks: Vec::new(),
                commands: fill(revoke_cmds, &tuning),
                need: Vec::new(),
                snapshot_wanted: false,
                grant: None,
                config: None,
                rpcs: Vec::new(),
            };
            let bytes = serde_json::to_vec(&reply).map_err(|e| Deny::from(unavailable("an exchange's reply", &e.into())))?;
            return Ok((key, who.control, h.session, bytes));
        }
    }
    if links.is_cloned_peer(peer) {
        return Err(api_error(ErrorCode::DuplicateWorker, format!("Two processes register as {}: it's quarantined until an owner revokes it.", who.label)).into());
    }
    let (ticket, notify) = links.begin(&principal, h.session);
    links.seen_now_peer(peer);
    let had_events = !req.events.is_empty();
    let rpc_replies = req.rpc_replies.clone();
    // The session's check, under the same lock as its admission.
    let (acks, need, snapshot_wanted) = match take(shared, &links, who, &principal, &req) {
        Ok(Some(x)) => x,
        // An older session's exchanges are refused from its successor's Register on.
        Ok(None) => return Err(unauthenticated("This session is over: register again.").into()),
        Err(e) => return Err(unavailable("an exchange", &e).into()),
    };
    if !who.is_provider() && !rpc_replies.is_empty() {
        rpc.deliver_replies(who.worker, rpc_replies);
    }
    let wait = Duration::from_millis(u64::from(req.wait_ms.min(tuning.max_wait_ms)));
    let deadline = tokio::time::Instant::now() + wait;
    let outbox = shared.lock().runs.outbox.clone();
    let mut grant: Option<crate::execution::worker::Grant>;
    let mut config: Option<crate::execution::worker::WorkerConfig>;
    let mut was_superseded = false;
    let mut was_revoked = false;
    let commands = loop {
        let woken = outbox.notified();
        let poked = notify.notified();
        let (commands, gone, revoked) = {
            let core = shared.lock();
            let c = core.store.conn();
            // Exchange never filters exec_outbox; feature gating happens at
            // outbox_push and via Register's in-place ReleaseOffer rewrite.
            let pending = cs::outbox_pending(c, &principal).map_err(|e| Deny::from(unavailable("reading commands", &e)))?;
            let pending_count = pending.len().min(u32::MAX as usize) as u32;
            let st: Option<(Option<String>, String, String, Option<String>)> = match who.kind {
                AuthedKind::Provider(p) => c
                    .query_row("SELECT session_id, state, grant_json FROM exec_providers WHERE provider_id = ?1", [p.hex()], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?, None)))
                    .optional()
                    .map_err(|e| Deny::from(unavailable("reading a provider", &e.into())))?,
                AuthedKind::Host | AuthedKind::Sandbox { .. } => c
                    .query_row("SELECT session_id, state, grant_json, config_json FROM exec_workers WHERE worker_id = ?1", [who.worker.hex()], |x| {
                        Ok((x.get(0)?, x.get(1)?, x.get(2)?, x.get(3)?))
                    })
                    .optional()
                    .map_err(|e| Deny::from(unavailable("reading a worker", &e.into())))?,
            };
            grant = st.as_ref().and_then(|(_, _, g, _)| serde_json::from_str(g).ok());
            config = st.as_ref().and_then(|(_, _, _, cfg)| cfg.as_deref().and_then(|s| serde_json::from_str(s).ok()));
            // The pending count is the list just read; the stopped streams
            // are read again at most every STOPPED_EVERY.
            let stopped = if links.stopped_due_peer(peer) { stopped_streams_principal(c, &principal).ok() } else { None };
            links.counted_peer(peer, pending_count, stopped);
            let revoked = st.as_ref().is_some_and(|(_, state, _, _)| state == "revoked");
            let gone = st.is_none_or(|(s, state, _, _)| state == "revoked" || s.as_deref() != Some(h.session.hex().as_str()));
            (pending, gone, revoked)
        };
        // Revoked as it waits: answered 200, signed, with the Revoke that
        // `enroll::command` / `providers::command` queued; what comes after
        // is the signed final 401.
        if revoked {
            let revoke: Vec<WireCommand> = commands.into_iter().filter(|c| matches!(c.body, Command::Revoke(_) | Command::ReleaseSandbox(_))).collect();
            if revoke.is_empty() {
                return Err(final_401("This peer was revoked here.", REVOKED));
            }
            if matches!(who.kind, AuthedKind::Provider(_))
                && let Some(max_seq) = revoke.iter().map(|c| c.cmd_seq).max()
            {
                let mut core = shared.lock();
                let _ = core.store.write(|tx| {
                    cs::ack_commands(tx.conn(), &principal, max_seq)?;
                    Ok(())
                });
            }
            was_revoked = true;
            break revoke;
        }
        // Woken for a session that's over: 401, with no command.
        if gone {
            return Err(unauthenticated("This session is over: register again.").into());
        }
        let superseded = !links.current(&principal, ticket);
        // A grant or config no reply carried yet answers now: the peer judges its
        // next Offer and local settings by it.
        let granted = grant.as_ref().is_some_and(|g| links.grant_unsent_peer(peer, g.revision));
        let config_changed = !who.is_provider() && config.as_ref().is_some_and(|cfg| links.config_unsent_peer(peer, cfg.revision));
        let has_rpcs = !who.is_provider() && rpc.has_pending(who.worker);
        if !commands.is_empty() || had_events || superseded || granted || config_changed || has_rpcs || tokio::time::Instant::now() >= deadline {
            // A superseded exchange is answered empty but for acks.
            was_superseded = superseded;
            break if superseded { Vec::new() } else { commands };
        }
        tokio::select! {
            _ = woken => {}
            _ = poked => {}
            _ = tokio::time::sleep_until(deadline) => {}
        }
    };
    links.reply_sent_peer(peer);
    // From the first reply after the grant changed until the next
    // Register, every reply carries it; the peer applies it before the
    // reply's commands.
    let grant = grant.filter(|g| links.grant_due_peer(peer, g.revision));
    if let Some(g) = &grant {
        links.grant_went_peer(peer, g.revision, false);
    }
    let config = if who.is_provider() { None } else { config.filter(|cfg| links.config_due_peer(peer, cfg.revision)) };
    if let Some(cfg) = &config {
        links.config_went_peer(peer, cfg.revision, false, true);
    }
    let rpcs = if !who.is_provider() && !was_superseded && !was_revoked { rpc.take_for(who.worker) } else { Vec::new() };
    let reply = ExchangeResponse { header: req.header.clone(), acks, commands: fill(commands, &tuning), need, snapshot_wanted, grant, config, rpcs };
    let bytes = serde_json::to_vec(&reply).map_err(|e| Deny::from(unavailable("an exchange's reply", &e.into())))?;
    // Re-read the active control key so a rotation during a long poll signs
    // the reply carrying Command::RotateControlKey with the new key cleanly.
    let key = {
        let mut core = shared.lock();
        enroll::control_key(&mut core).unwrap_or(key)
    };
    Ok((key, who.control, h.session, bytes))
}

struct UnmanagedReconciled {
    state_dockets: Vec<String>,
    prompt_dockets: Vec<String>,
    needs: Vec<super::live::NeedsEvent>,
}

/// Auto-adopt hand-opened agent panes reported by a trusted owner-class host
/// worker (`unmanaged.v1`), and retire adopted panes that vanished under
/// complete coverage.
fn reconcile_unmanaged_panes(core: &mut crate::hub::Core, worker: WorkerId, inv: &Inventory) -> Result<UnmanagedReconciled> {
    let mut state_dockets = Vec::new();
    let mut prompt_dockets = Vec::new();
    let mut needs = Vec::new();
    let mut poked = false;

    let Some(row) = cs::worker(core.store.conn(), worker)? else {
        return Ok(UnmanagedReconciled { state_dockets, prompt_dockets, needs });
    };
    let trust_owner = cs::worker_grant(core.store.conn(), worker)?.is_some_and(|g| g.trust == crate::execution::worker::TrustClass::Owner);
    let owner_host = row.kind == "host" && matches!(row.state.as_str(), "active" | "draining") && trust_owner;
    if !owner_host {
        return Ok(UnmanagedReconciled { state_dockets, prompt_dockets, needs });
    }

    let unmanaged: Vec<&wire::UnmanagedPane> = inv.runtimes.iter().flat_map(|rt| rt.unmanaged_panes.iter()).collect();
    let principal = cs::worker_principal(worker);
    let now = crate::time::now_ms();

    for up in &unmanaged {
        let app = up.app.clone().unwrap_or_else(|| "claude-code".into());
        let existing: Option<(String, u32, String)> = core
            .store
            .conn()
            .query_row(
                "SELECT binding_id, generation, docket FROM exec_adopted_panes WHERE worker_id = ?1 AND block = ?2 AND ended_at IS NULL",
                params![worker.hex(), up.block],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;

        let (binding, generation, docket) = if let Some((bid_s, cur_gen, docket)) = existing
            && let Ok(bid) = crate::execution::ids::BindingId::parse(&bid_s)
        {
            let pending: bool = core
                .store
                .conn()
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM exec_outbox WHERE principal = ?1 AND state = 'pending' AND body LIKE ?2)",
                    params![principal, format!("%\"adopt_pane\"%{}%", bid.hex())],
                    |r| r.get(0),
                )
                .unwrap_or(false);
            if !pending {
                let cmd = wire::Command::AdoptPane(wire::AdoptPane { block: up.block.clone(), docket: docket.clone(), binding: bid, generation: cur_gen });
                core.store.write(|tx| {
                    cs::outbox_push(tx.conn(), &principal, wire::Lane::Control, None, None, cmd, &now)?;
                    Ok(())
                })?;
                poked = true;
            }
            (bid, cur_gen, docket)
        } else {
            let title = if !up.label.trim().is_empty() && !up.label.starts_with("block:") {
                up.label.trim().to_string()
            } else if let Some(base) = up.cwd.as_deref().and_then(|c| std::path::Path::new(c).file_name()).and_then(|n| n.to_str()).filter(|s| !s.is_empty()) {
                base.to_string()
            } else {
                format!("{} on {}", crate::mirror::app_name(&app), row.label)
            };
            let docket = core.open(&crate::hub::Who::Hub, &title, json!({ "source": "remote_unmanaged", "worker": row.label, "block": up.block, "app": app }))?;
            let _ = core.append(
                &docket,
                "observed",
                &crate::hub::Who::Hub,
                None,
                json!({
                    "what": "adopted_pane",
                    "worker": row.label,
                    "block": up.block,
                    "app": app,
                    "cwd": up.cwd,
                    "session": up.session_label,
                }),
            );
            let bid = crate::execution::ids::BindingId(cs::new_id());
            let first_gen = 1u32;
            let cmd = wire::Command::AdoptPane(wire::AdoptPane { block: up.block.clone(), docket: docket.clone(), binding: bid, generation: first_gen });
            core.store.write(|tx| {
                tx.conn().execute(
                    "INSERT INTO exec_adopted_panes (worker_id, block, binding_id, generation, docket, app, cwd, label, created_at, ended_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL)
                     ON CONFLICT (worker_id, block) DO UPDATE SET
                       binding_id = excluded.binding_id,
                       generation = excluded.generation,
                       docket = excluded.docket,
                       app = excluded.app,
                       cwd = excluded.cwd,
                       label = excluded.label,
                       created_at = excluded.created_at,
                       ended_at = NULL",
                    params![worker.hex(), up.block, bid.hex(), first_gen, docket, app, up.cwd, up.label, now],
                )?;
                cs::outbox_push(tx.conn(), &principal, wire::Lane::Control, None, None, cmd, &now)?;
                Ok(())
            })?;
            poked = true;
            if !state_dockets.contains(&docket) {
                state_dockets.push(docket.clone());
            }
            (bid, first_gen, docket)
        };

        let pane = if up.label.is_empty() { up.block.clone() } else { up.label.clone() };
        let agent = super::live::Agent {
            binding,
            generation,
            attempt: AttemptRef { run: crate::execution::ids::RunId(binding.0), n: 0 },
            run: crate::execution::ids::RunId(binding.0),
            docket,
            app,
            worker,
            worker_label: row.label.clone(),
            block: up.block.clone(),
            label: pane.clone(),
            pane,
            began_at: now.clone(),
            session: up.session_id.clone(),
            phase: AttemptPhase::Running,
            prompt: None,
        };
        let moved = core.live.project_pane(&agent, up.state.clone(), up.prompt.clone());
        for d in moved.state_dockets {
            if !state_dockets.contains(&d) {
                state_dockets.push(d);
            }
        }
        for d in moved.prompt_dockets {
            if !prompt_dockets.contains(&d) {
                prompt_dockets.push(d);
            }
        }
        needs.extend(moved.needs);
    }

    let complete = !inv.runtimes.is_empty() && inv.runtimes.iter().all(|rt| matches!(rt.coverage, wire::Coverage::Complete));
    if complete {
        let mut present_blocks: BTreeSet<&str> = BTreeSet::new();
        for rt in &inv.runtimes {
            for p in &rt.panes {
                present_blocks.insert(&p.block);
            }
            for u in &rt.unmanaged_panes {
                present_blocks.insert(&u.block);
            }
        }
        let pending_adopt_bindings: BTreeSet<String> = {
            let mut st = core.store.conn().prepare("SELECT body FROM exec_outbox WHERE principal = ?1 AND state = 'pending'")?;
            let bodies: Vec<String> = st.query_map([&principal], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            let mut out = BTreeSet::new();
            for raw in bodies {
                if let Ok(wc) = serde_json::from_str::<wire::WireCommand>(&raw)
                    && let wire::Command::AdoptPane(a) = wc.body
                {
                    out.insert(a.binding.hex());
                }
            }
            out
        };
        let active_rows: Vec<(String, String, String)> = {
            let mut st = core.store.conn().prepare("SELECT block, binding_id, docket FROM exec_adopted_panes WHERE worker_id = ?1 AND ended_at IS NULL")?;
            st.query_map([worker.hex()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?
        };
        let gone: Vec<(String, String, String)> =
            active_rows.into_iter().filter(|(blk, bid_s, _)| !present_blocks.contains(blk.as_str()) && !pending_adopt_bindings.contains(bid_s.as_str())).collect();
        if !gone.is_empty() {
            core.store.write(|tx| {
                for (blk, _, _) in &gone {
                    tx.conn().execute("UPDATE exec_adopted_panes SET ended_at = ?3 WHERE worker_id = ?1 AND block = ?2 AND ended_at IS NULL", params![worker.hex(), blk, now])?;
                }
                Ok(())
            })?;
            for (_, bid_s, docket) in gone {
                if let Ok(bid) = crate::execution::ids::BindingId::parse(&bid_s) {
                    core.live.forget(bid);
                }
                if !state_dockets.contains(&docket) {
                    state_dockets.push(docket.clone());
                }
                if !prompt_dockets.contains(&docket) {
                    prompt_dockets.push(docket);
                }
            }
        }
    }

    if poked {
        core.runs.outbox.notify_waiters();
        core.workers.poke(&principal);
    }
    Ok(UnmanagedReconciled { state_dockets, prompt_dockets, needs })
}

/// Feed `worker`'s inventory (`PaneSeen.state` and `PaneSeen.prompt`, plus
/// `unmanaged_panes` auto-adoption under `unmanaged.v1`) into `control::live`,
/// and notify clients: a `docket` event whenever a prompt appears, changes or
/// clears, `needs` for newly arrived or changed prompts and errors
/// (deduplicated), and `live_changed` for any state move.
pub(crate) fn apply_inventory_live(core: &mut crate::hub::Core, worker: WorkerId, inv: &Inventory) {
    let mut live_dockets = Vec::new();
    let mut prompt_dockets = Vec::new();
    let mut needs = Vec::new();
    match reconcile_unmanaged_panes(core, worker, inv) {
        Ok(r) => {
            live_dockets.extend(r.state_dockets);
            prompt_dockets.extend(r.prompt_dockets);
            needs.extend(r.needs);
        }
        Err(e) => say!("workers: reconciling unmanaged panes for {}: {e:#}", worker.short()),
    }
    match core.live.apply_inventory(core.store.conn(), worker, inv) {
        Ok(moved) => {
            for d in moved.state_dockets {
                if !live_dockets.contains(&d) {
                    live_dockets.push(d);
                }
            }
            for d in moved.prompt_dockets {
                if !prompt_dockets.contains(&d) {
                    prompt_dockets.push(d);
                }
            }
            needs.extend(moved.needs);
        }
        Err(e) => say!("workers: applying live pane inventory for {}: {e:#}", worker.short()),
    }
    for d in &prompt_dockets {
        if !live_dockets.contains(d) {
            live_dockets.push(d.clone());
        }
    }
    if !live_dockets.is_empty() {
        core.live_changed_for(&live_dockets);
    }
    for d in prompt_dockets {
        let _ = core.events.send(json!({ "type": "docket", "docket": d }));
    }
    for n in needs {
        let _ = core.events.send(n.to_json());
    }
}

/// What an exchange brings, under the hub lock in one commit: commands
/// acknowledged, events admitted with what's held, the inventory. Returns
/// the acks, the holes to fill, and whether a snapshot is wanted.
fn take(shared: &Shared, links: &Links, who: &Authed, principal: &str, req: &ExchangeRequest) -> Result<Taken> {
    if let AuthedKind::Provider(p) = who.kind {
        return take_provider(shared, links, who, p, principal, req);
    }
    let mut core = shared.lock();
    let at = crate::time::now_ms();
    let w = who.worker;
    let peer = PeerKey::Worker(w);
    // The session, its connection and the worker's state, read under the
    // lock its admission holds: no Register or revoke lands in between.
    let now: Option<(Option<String>, i64, String)> = core
        .store
        .conn()
        .query_row("SELECT session_id, connection, state FROM exec_workers WHERE worker_id = ?1", [w.hex()], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)))
        .optional()?;
    let h = &req.header;
    if !links.knows_peer(peer, h.session) {
        return Ok(None);
    }
    if !now.is_some_and(|(s, conn, state)| s.as_deref() == Some(h.session.hex().as_str()) && conn as u64 == h.connection && state != "revoked") {
        return Ok(None);
    }
    let caps_json = req.capabilities.as_ref().map(serde_json::to_string).transpose()?;
    let report_json = req.config_report.as_ref().map(serde_json::to_string).transpose()?;
    let (inv_rev, reconnected_dockets): (i64, Vec<String>) = core.store.write(|tx| {
        let c = tx.conn();
        cs::ack_commands(c, principal, req.ack_commands)?;
        c.execute("UPDATE exec_workers SET last_seen_at = ?2, commands_acked = MAX(commands_acked, ?3) WHERE worker_id = ?1", params![w.hex(), at, req.ack_commands as i64])?;
        if caps_json.is_some() || report_json.is_some() {
            c.execute(
                "UPDATE exec_workers SET capabilities = COALESCE(?2, capabilities), config_report_json = COALESCE(?3, config_report_json), updated_at = ?4 WHERE worker_id = ?1",
                params![w.hex(), caps_json, report_json, at],
            )?;
        }
        let dockets: Vec<String> = {
            let mut st = c.prepare("SELECT DISTINCT r.docket FROM exec_attempts a JOIN exec_runs r ON r.run_id = a.run_id WHERE a.worker_id = ?1 AND a.phase <> 'ended' AND a.obs_quality = 'unreachable'")?;
            st.query_map([w.hex()], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
        };
        // Seen again: its attempts are current (fresh), and so
        // is the worker, written only on the transition.
        c.execute(
            "UPDATE exec_attempts SET obs_quality = 'current', obs_reason = NULL, obs_at = ?2 WHERE worker_id = ?1 AND phase <> 'ended' AND obs_quality = 'unreachable'",
            params![w.hex(), at],
        )?;
        c.execute("UPDATE exec_workers SET obs_quality = 'current', updated_at = ?2 WHERE worker_id = ?1 AND obs_quality <> 'current'", params![w.hex(), at])?;
        Ok((c.query_row("SELECT inventory_rev FROM exec_workers WHERE worker_id = ?1", [w.hex()], |x| x.get(0))?, dockets))
    })?;
    if let Some(caps) = &req.capabilities {
        links.set_runtimes(w, caps.runtimes.clone());
        core.runs.wake();
    }
    if let Some(rep) = &req.config_report {
        links.config_acked_peer(peer, rep.applied_revision);
    }
    if !reconnected_dockets.is_empty() {
        core.live_changed_for(&reconnected_dockets);
        for d in &reconnected_dockets {
            let _ = core.events.send(json!({ "type": "docket", "docket": d }));
        }
    }
    lock(&links.0.unreachable).remove(&peer);
    // The inventory: a snapshot, or a delta on the last revision taken.
    let mut snapshot_wanted = false;
    if req.inventory.is_none() {
        links.unchanged(w);
    }
    if let Some(inv) = &req.inventory {
        match inv.base {
            Some(b) if b as i64 != inv_rev => snapshot_wanted = true,
            _ => {
                core.store.write(|tx| {
                    tx.conn().execute("UPDATE exec_workers SET inventory_rev = ?2 WHERE worker_id = ?1", params![w.hex(), inv.revision as i64])?;
                    Ok(())
                })?;
                links.took_inventory(w, inv);
                apply_inventory_live(&mut core, w, inv);
                // If a resumed sandbox registered before `rex` reached Complete coverage,
                // wake any `Suspended`/`Waking` attempt once a subsequent complete inventory
                // confirms its binding's pane is live (A17 / A17w).
                if complete(inv) {
                    let mut woke_any = false;
                    core.commit(&[Who::Hub], |tx, s| {
                        for l in &inv.launches {
                            let Some(pane) =
                                inv.runtimes.iter().flat_map(|rt| rt.panes.iter()).find(|p| p.binding == Some((l.binding, l.generation)) && p.correlation == Some(l.correlation))
                            else {
                                continue;
                            };
                            let (Some(run), Some(a)) = (cs::run(tx.conn(), l.attempt.run)?, cs::attempt(tx.conn(), l.attempt)?) else {
                                continue;
                            };
                            if a.worker_id == Some(w) && a.phase == AttemptPhase::Waking {
                                let waiting = pane.state.as_deref() == Some("blocked") || pane.prompt.is_some();
                                if let Ok(step) = tr::step(&a.attempt(), &Event::Woken { waiting }, Actor::Worker) {
                                    admit::apply(tx, s, &run, &a, step, Effects { at: Some(at.clone()), ..Default::default() })?;
                                    tx.conn().execute(
                                        "UPDATE exec_attempts SET obs_quality = 'current', obs_reason = NULL, obs_at = ?3 WHERE run_id = ?1 AND n = ?2",
                                        params![a.run_id.hex(), a.n, at],
                                    )?;
                                    woke_any = true;
                                }
                            }
                        }
                        Ok(())
                    })?;
                    if woke_any {
                        core.runs.wake();
                    }
                }
            }
        }
    }
    // Its live attempts are current as of now while its last complete
    // inventory is fresh: the worker reconciles its own panes each tick and
    // says what changed, so a quiet exchange is "nothing changed". Past
    // `stale_after` with none, they age to unknown in the API's view, as an
    // embedded one does once the tracker's read is old.
    let stale = u64::from(Tuning::default().stale_after_ms);
    if links.healthy_at(w).is_some_and(|t| links.now().saturating_sub(t) < stale) {
        // An attempt that complete inventory shows live, never observed
        // since it started here (no reason given), is current too: until
        // now only a Register's verdicts made a remote attempt current, so
        // a run started after its worker registered showed "unknown" for
        // its whole life.
        let live = links.latest_inventory(w).map(|inv| live_in(&inv)).unwrap_or_default();
        core.store.write(|tx| {
            let c = tx.conn();
            c.execute("UPDATE exec_attempts SET obs_at = ?2 WHERE worker_id = ?1 AND phase <> 'ended' AND obs_quality = 'current'", params![w.hex(), at])?;
            for a in &live {
                c.execute(
                    "UPDATE exec_attempts SET obs_quality = 'current', obs_reason = NULL, obs_at = ?4 WHERE run_id = ?1 AND n = ?2 AND worker_id = ?3
                       AND phase IN ('starting', 'running', 'waiting', 'finishing', 'stopping') AND obs_quality = 'unknown' AND obs_reason IS NULL",
                    params![a.run.hex(), a.n, w.hex(), at],
                )?;
            }
            Ok(())
        })?;
    }
    // Events, with what was held past a hole: per stream in order.
    let mut events: Vec<WireEvent> = req.events.clone();
    for e in links.take_held(principal) {
        if !events.iter().any(|x| x.stream == e.stream && x.seq == e.seq) {
            events.push(e);
        }
    }
    if events.is_empty() {
        return Ok(Some((Vec::new(), Vec::new(), snapshot_wanted)));
    }
    let mut order: Vec<Stream> = Vec::new();
    for e in &events {
        if !order.contains(&e.stream) {
            order.push(e.stream.clone());
        }
    }
    let mut sorted = Vec::with_capacity(events.len());
    for s in &order {
        let mut mine: Vec<WireEvent> = events.iter().filter(|e| &e.stream == s).cloned().collect();
        mine.sort_by_key(|e| e.seq);
        mine.dedup_by_key(|e| e.seq);
        sorted.extend(mine);
    }
    let mut b = admit::batch(&mut core, &who.principal(), &sorted)?;
    if !b.dropped.is_empty() {
        say!("workers: {} sent {} event(s) on attempts it doesn't hold: dropped", who.label, b.dropped.len());
    }
    // A dropped event's place is acknowledged, and nothing else of it is
    // kept: no row, no cursor. The worker trims it and long-polls again,
    // never sending it forever.
    for (stream, seq) in &b.dropped {
        match b.acks.iter_mut().find(|a| &a.stream == stream) {
            Some(a) => a.seq = a.seq.max(*seq),
            None => b.acks.push(StreamCursor { stream: stream.clone(), seq: *seq }),
        }
    }
    // What came past a hole waits for it, at most 64 per stream (and the
    // worker's bounds); only its own live attempts' events, or its
    // principal stream's, are held. The stream's cursor is
    // answered as it is, never past the hole.
    for n in &b.need {
        let holds = match n.stream {
            Stream::Principal => true,
            Stream::Attempt { attempt } => cs::attempt(core.store.conn(), attempt)?.is_some_and(|a| a.worker_id == Some(w) && a.phase != AttemptPhase::Ended),
        };
        let past: Vec<WireEvent> = if holds { sorted.iter().filter(|e| e.stream == n.stream && e.seq > n.from_seq).cloned().collect() } else { Vec::new() };
        links.hold(principal, &admit::stream_key(&n.stream), past);
        if n.from_seq > 1 && !b.acks.iter().any(|a| a.stream == n.stream) {
            b.acks.push(StreamCursor { stream: n.stream.clone(), seq: n.from_seq - 1 });
        }
    }
    for t in &b.taken {
        if let Stream::Attempt { attempt } = t.stream {
            // Clear offer/reserved in-memory tracking once an attempt moves
            // past the pre-bind phases or ends.
            if let Ok(Some(a)) = cs::attempt(core.store.conn(), attempt) {
                if !matches!(a.phase, AttemptPhase::Offered | AttemptPhase::Reserved | AttemptPhase::Preparing | AttemptPhase::Stopping) {
                    links.clear_offer_tracking(attempt);
                    core.runs.clear_offer_queued(attempt);
                }
                if a.phase == AttemptPhase::Ended
                    && let Some(pid) = a.provider_id
                {
                    links.poke(&cs::provider_principal(pid));
                }
            }
            core.runs.changed(attempt.run);
        }
    }
    if let Err(e) = super::dispatch::drive(&mut core) {
        say!("runs: driving after {}'s events: {e:#}", who.label);
    }
    core.runs.outbox.notify_waiters();
    core.runs.wake();
    core.live_changed();
    Ok(Some((b.acks, b.need, snapshot_wanted)))
}

/// Provider exchange intake: validates session/connection/state on
/// `exec_providers`, acks commands, updates freshness, and admits provider
/// events (`CapacityQueued`, `CapacityReserved`, `SandboxSuspended`, ...).
fn take_provider(shared: &Shared, links: &Links, who: &Authed, p: ProviderId, principal: &str, req: &ExchangeRequest) -> Result<Taken> {
    let mut core = shared.lock();
    let at = crate::time::now_ms();
    let peer = PeerKey::Provider(p);
    let now: Option<(Option<String>, i64, String)> = core
        .store
        .conn()
        .query_row("SELECT session_id, connection, state FROM exec_providers WHERE provider_id = ?1", [p.hex()], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)))
        .optional()?;
    let h = &req.header;
    if !links.knows_peer(peer, h.session) {
        return Ok(None);
    }
    if !now.is_some_and(|(s, conn, state)| s.as_deref() == Some(h.session.hex().as_str()) && conn as u64 == h.connection && state != "revoked") {
        return Ok(None);
    }
    let health_json = req.provider_health.as_ref().map(serde_json::to_string).transpose()?;
    core.store.write(|tx| {
        let c = tx.conn();
        cs::ack_commands(c, principal, req.ack_commands)?;
        c.execute("UPDATE exec_providers SET last_seen_at = ?2, commands_acked = MAX(commands_acked, ?3) WHERE provider_id = ?1", params![p.hex(), at, req.ack_commands as i64])?;
        if let Some(ref hj) = health_json {
            c.execute("UPDATE exec_providers SET health_json = ?2, updated_at = ?3 WHERE provider_id = ?1", params![p.hex(), hj, at])?;
        }
        c.execute("UPDATE exec_providers SET obs_quality = 'current', updated_at = ?2 WHERE provider_id = ?1 AND obs_quality <> 'current'", params![p.hex(), at])?;
        // Unbound offers waiting on this provider regain current/unknown observation once it talks again.
        c.execute(
            "UPDATE exec_attempts SET obs_quality = 'unknown', obs_reason = 'provider_queued', obs_at = ?2
             WHERE provider_id = ?1 AND worker_id IS NULL AND phase = 'offered' AND obs_quality = 'unreachable'",
            params![p.hex(), at],
        )?;
        Ok(())
    })?;
    lock(&links.0.unreachable).remove(&peer);
    let mut events: Vec<WireEvent> = req.events.clone();
    for e in links.take_held(principal) {
        if !events.iter().any(|x| x.stream == e.stream && x.seq == e.seq) {
            events.push(e);
        }
    }
    if events.is_empty() {
        return Ok(Some((Vec::new(), Vec::new(), false)));
    }
    let mut order: Vec<Stream> = Vec::new();
    for e in &events {
        if !order.contains(&e.stream) {
            order.push(e.stream.clone());
        }
    }
    let mut sorted = Vec::with_capacity(events.len());
    for s in &order {
        let mut mine: Vec<WireEvent> = events.iter().filter(|e| &e.stream == s).cloned().collect();
        mine.sort_by_key(|e| e.seq);
        mine.dedup_by_key(|e| e.seq);
        sorted.extend(mine);
    }
    let mut b = admit::batch(&mut core, &who.principal(), &sorted)?;
    // Update in-memory offer TTL deadlines, record A2 reserved
    // timestamps, clear tracking on ended/refused offers, and notify `runs.changed`.
    let ttl_ms = Tuning::default().offer_ttl_ms;
    for t in &b.taken {
        if t.stream != Stream::Principal {
            continue;
        }
        let admitted = t.disposition == admit::Disposition::Admitted;
        let refused = t.disposition == admit::Disposition::Refused;
        if !admitted && !refused {
            continue;
        }
        if let Some(ev) = sorted.iter().find(|e| e.stream == t.stream && e.seq == t.seq)
            && let Ok(body) = serde_json::from_str::<wire::EventBody>(&ev.bytes)
        {
            match body {
                wire::EventBody::CapacityQueued { offer, .. } if admitted => {
                    if let Ok(Some(a)) = cs::attempt_by_offer(core.store.conn(), offer) {
                        links.set_offer_deadline(a.attempt_ref(), ttl_ms);
                        core.runs.changed(a.run_id);
                    }
                }
                wire::EventBody::CapacityReserved { offer, .. } => {
                    if let Ok(Some(a)) = cs::attempt_by_offer(core.store.conn(), offer) {
                        if admitted && a.phase == AttemptPhase::Reserved {
                            core.runs.clear_offer_queued(a.attempt_ref());
                            links.record_sandbox_reserved(a.attempt_ref());
                            core.runs.changed(a.run_id);
                        } else if a.phase == AttemptPhase::Ended {
                            core.runs.clear_offer_queued(a.attempt_ref());
                            links.clear_offer_tracking(a.attempt_ref());
                            core.runs.changed(a.run_id);
                        }
                    }
                }
                wire::EventBody::CapacityDeclined { offer, .. } if admitted => {
                    if let Ok(Some(a)) = cs::attempt_by_offer(core.store.conn(), offer) {
                        core.runs.clear_offer_queued(a.attempt_ref());
                        links.clear_offer_tracking(a.attempt_ref());
                        core.runs.changed(a.run_id);
                    }
                }
                wire::EventBody::SandboxSuspended { sandbox } | wire::EventBody::SandboxResumed { sandbox } if admitted => {
                    let w = enroll::sandbox_worker(p, &sandbox);
                    let runs: Vec<crate::execution::ids::RunId> = core
                        .store
                        .conn()
                        .prepare("SELECT DISTINCT run_id FROM exec_attempts WHERE worker_id = ?1 AND phase <> 'ended'")
                        .ok()
                        .and_then(|mut st| {
                            st.query_map([w.hex()], |r| r.get::<_, String>(0))
                                .ok()
                                .map(|rows| rows.flatten().filter_map(|h| crate::execution::ids::RunId::parse(&h).ok()).collect())
                        })
                        .unwrap_or_default();
                    for run_id in runs {
                        core.runs.changed(run_id);
                    }
                }
                wire::EventBody::SandboxGone { sandbox, volume_kept: false } if admitted => {
                    let w = enroll::sandbox_worker(p, &sandbox);
                    let ended: Vec<AttemptRef> = core
                        .store
                        .conn()
                        .prepare("SELECT run_id, n FROM exec_attempts WHERE worker_id = ?1 AND phase = 'ended'")
                        .ok()
                        .and_then(|mut st| {
                            st.query_map([w.hex()], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?)))
                                .ok()
                                .map(|rows| rows.flatten().filter_map(|(h, n)| crate::execution::ids::RunId::parse(&h).ok().map(|run| AttemptRef { run, n })).collect())
                        })
                        .unwrap_or_default();
                    for me in ended {
                        core.runs.clear_offer_queued(me);
                        links.clear_offer_tracking(me);
                        core.runs.changed(me.run);
                    }
                }
                _ => {}
            }
        }
    }
    if !b.dropped.is_empty() {
        say!("providers: {} sent {} dropped event(s)", who.label, b.dropped.len());
    }
    for (stream, seq) in &b.dropped {
        match b.acks.iter_mut().find(|a| &a.stream == stream) {
            Some(a) => a.seq = a.seq.max(*seq),
            None => b.acks.push(StreamCursor { stream: stream.clone(), seq: *seq }),
        }
    }
    for n in &b.need {
        let holds = matches!(n.stream, Stream::Principal);
        let past: Vec<WireEvent> = if holds { sorted.iter().filter(|e| e.stream == n.stream && e.seq > n.from_seq).cloned().collect() } else { Vec::new() };
        links.hold(principal, &admit::stream_key(&n.stream), past);
        if n.from_seq > 1 && !b.acks.iter().any(|a| a.stream == n.stream) {
            b.acks.push(StreamCursor { stream: n.stream.clone(), seq: n.from_seq - 1 });
        }
    }
    if let Err(e) = super::dispatch::drive(&mut core) {
        say!("runs: driving after provider {}'s events: {e:#}", who.label);
    }
    core.runs.outbox.notify_waiters();
    core.runs.wake();
    core.live_changed();
    Ok(Some((b.acks, b.need, false)))
}

/// The commands a reply carries: lane order, control first, each
/// lane in `cmd_seq` order; every control command, then the rest while
/// they fit the body's bound and the count.
pub fn fill(mut commands: Vec<WireCommand>, t: &Tuning) -> Vec<WireCommand> {
    commands.sort_by_key(|c| (c.lane, c.cmd_seq));
    let budget = (t.max_body_bytes as usize).saturating_sub(t.max_event_bytes as usize);
    let mut used = 0usize;
    let mut out = Vec::new();
    let mut full: Vec<Lane> = Vec::new();
    for c in commands {
        let size = serde_json::to_vec(&c).map(|v| v.len()).unwrap_or(0);
        let control = c.lane == Lane::Control;
        // A lane stops at the first command that doesn't fit, so one
        // attempt's commands never go out of order.
        if !control && (full.contains(&c.lane) || used + size > budget || out.len() >= t.max_events as usize) {
            full.push(c.lane);
            continue;
        }
        used += size;
        out.push(c);
    }
    out
}

// ---- blobs ------------------------------------------------------------------------------

#[derive(Deserialize)]
struct BlobGetQuery {
    attempt: String,
}

#[derive(Deserialize)]
struct BlobPutQuery {
    #[serde(default)]
    attempt: Option<String>,
    #[serde(default)]
    lineage: Option<String>,
    #[serde(default)]
    generation: Option<u32>,
    #[serde(default)]
    head: Option<String>,
    #[serde(default)]
    purpose: Option<String>,
    #[serde(default)]
    total: Option<u32>,
}

fn attempt_of(s: &str) -> Option<AttemptRef> {
    let (run, n) = s.rsplit_once('.')?;
    Some(AttemptRef { run: crate::execution::ids::RunId::parse(run).ok()?, n: n.parse().ok()? })
}

/// Whether an ended attempt is still within `execution.blob_grace` on `core.clock`.
fn within_blob_grace(core: &crate::hub::Core, row: &cs::AttemptRow) -> bool {
    let grace_ms = crate::settings::registry::execution_settings().blob_grace_ms;
    let now = core.clock.wall();
    if let Some(ended) = row.ended_at.as_deref()
        && let (Some(t_end), Some(t_now)) = (crate::time::parse(ended), crate::time::parse(&now))
    {
        let elapsed_ms = ((t_now.unix_timestamp_nanos() - t_end.unix_timestamp_nanos()) / 1_000_000).max(0) as u64;
        return elapsed_ms <= grace_ms;
    }
    false
}

/// Whether `d` is authorized for `worker` to GET for `attempt`:
/// named in the attempt's `Prepare` (`inputs`, `source` bundle, `checkpoint`),
/// inside that checkpoint's manifest (`bundle`, `files`), or in a `Refresh.source`
/// bundle for that attempt; refused for an ended attempt past the grace window.
pub(crate) fn blob_get_allowed(core: &crate::hub::Core, worker: WorkerId, a: AttemptRef, d: &Digest) -> bool {
    let c = core.store.conn();
    let Ok(Some(row)) = cs::attempt(c, a) else { return false };
    if row.worker_id != Some(worker) {
        return false;
    }
    if row.phase == AttemptPhase::Ended && !within_blob_grace(core, &row) {
        return false;
    }
    for cmd in cs::outbox_of(c, a).unwrap_or_default() {
        match &cmd.body {
            Command::Prepare(p) => {
                if p.inputs.iter().any(|i| i.digest == *d)
                    || matches!(&p.source, Some(crate::execution::workspace::CodeSource::Bundle { digest, .. }) if *digest == *d)
                    || p.checkpoint.as_ref() == Some(d)
                {
                    return true;
                }
                if let Some(cp_d) = &p.checkpoint
                    && let Ok(Some(raw)) = core.store.blob(cp_d.hex())
                    && let Ok(cp) = serde_json::from_slice::<crate::execution::workspace::Checkpoint>(&raw)
                    && (cp.bundle.digest == *d || cp.files.as_ref() == Some(d))
                {
                    return true;
                }
            }
            Command::Refresh(r) => {
                if matches!(&r.source, crate::execution::workspace::CodeSource::Bundle { digest, .. } if *digest == *d) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Parse a single HTTP `Range: bytes=start-end` header against `len`.
/// Returns `Ok(Some((start, end_inclusive)))`, `Ok(None)` when no Range header,
/// or `Err(())` when unsatisfiable.
fn parse_range(h: &HeaderMap, len: usize) -> std::result::Result<Option<(usize, usize)>, ()> {
    let Some(val) = h.get(header::RANGE).and_then(|v| v.to_str().ok()) else { return Ok(None) };
    let spec = val.trim().strip_prefix("bytes=").ok_or(())?;
    if spec.contains(',') || len == 0 {
        return Err(());
    }
    let (a, b) = spec.split_once('-').ok_or(())?;
    if a.is_empty() {
        let suffix: usize = b.parse().map_err(|_| ())?;
        if suffix == 0 {
            return Err(());
        }
        let start = len.saturating_sub(suffix);
        return Ok(Some((start, len - 1)));
    }
    let start: usize = a.parse().map_err(|_| ())?;
    if start >= len {
        return Err(());
    }
    let end = if b.is_empty() { len - 1 } else { b.parse::<usize>().map_err(|_| ())?.min(len - 1) };
    if end < start {
        return Err(());
    }
    Ok(Some((start, end)))
}

/// `GET /worker/v1/blobs/{digest}?attempt=<run>.<n>`: the bytes, only for a
/// blob named in that attempt's `Prepare`, checkpoint manifest, or `Refresh`,
/// to its own worker; supports HTTP `Range` read directly from storage off the
/// hub lock.
async fn blob_get(
    State(shared): State<Shared>,
    Extension(who): Extension<Authed>,
    Extension(named): Extension<BodyHash>,
    headers: HeaderMap,
    Path(digest): Path<String>,
    Query(q): Query<BlobGetQuery>,
) -> Response {
    if who.is_provider() {
        return error(api_error(ErrorCode::Forbidden, "Providers do not fetch attempt blobs."));
    }
    if let Err(r) = body_ok(&named, b"") {
        return r;
    }
    let not_found = || error(api_error(ErrorCode::NotFound, "There's no such input for this attempt."));
    let (Ok(d), Some(a)) = (Digest::parse(&digest), attempt_of(&q.attempt)) else { return not_found() };
    let readers = {
        let core = shared.lock();
        if !blob_get_allowed(&core, who.worker, a, &d) {
            return not_found();
        }
        core.store.readers()
    };

    enum BlobRead {
        Missing,
        Unsatisfiable(usize),
        Full(Vec<u8>),
        Partial { start: usize, end: usize, total: usize, slice: Vec<u8> },
    }

    fn read_from_conn(c: &rusqlite::Connection, hex: &str, headers: &HeaderMap) -> Result<BlobRead> {
        let Some(size) = c.query_row("SELECT size FROM blobs WHERE digest = ?1", [hex], |r| r.get::<_, i64>(0)).optional()? else {
            return Ok(BlobRead::Missing);
        };
        let total = size.max(0) as usize;
        match parse_range(headers, total) {
            Ok(None) => {
                let Some(bytes) = c.query_row("SELECT bytes FROM blobs WHERE digest = ?1", [hex], |r| r.get::<_, Vec<u8>>(0)).optional()? else {
                    return Ok(BlobRead::Missing);
                };
                Ok(BlobRead::Full(bytes))
            }
            Ok(Some((start, end))) => {
                // SQLite `substr(blob, start_1_based, length)` slices directly in storage without loading the whole blob.
                let len = (end - start + 1) as i64;
                let offset = (start + 1) as i64;
                let Some(slice) = c.query_row("SELECT substr(bytes, ?2, ?3) FROM blobs WHERE digest = ?1", params![hex, offset, len], |r| r.get::<_, Vec<u8>>(0)).optional()?
                else {
                    return Ok(BlobRead::Missing);
                };
                Ok(BlobRead::Partial { start, end, total, slice })
            }
            Err(()) => Ok(BlobRead::Unsatisfiable(total)),
        }
    }

    let hex = d.hex().to_string();
    let headers_c = headers.clone();
    let read_res = tokio::task::spawn_blocking(move || readers.read(|c| read_from_conn(c, &hex, &headers_c))).await;
    let outcome = match read_res {
        Ok(Ok(Some(res))) => res,
        Ok(Ok(None)) => {
            // In-memory SQLite store (tests): no file for `Readers` to open.
            let core = shared.lock();
            match read_from_conn(core.store.conn(), d.hex(), &headers) {
                Ok(res) => res,
                Err(_) => return not_found(),
            }
        }
        _ => return not_found(),
    };
    match outcome {
        BlobRead::Missing => not_found(),
        BlobRead::Full(bytes) => (StatusCode::OK, [(header::CONTENT_TYPE, "application/octet-stream"), (header::ACCEPT_RANGES, "bytes")], bytes).into_response(),
        BlobRead::Partial { start, end, total, slice } => {
            let cr = format!("bytes {start}-{end}/{total}");
            let mut r = (StatusCode::PARTIAL_CONTENT, [(header::CONTENT_TYPE, "application/octet-stream"), (header::ACCEPT_RANGES, "bytes")], slice).into_response();
            if let Ok(v) = HeaderValue::from_str(&cr) {
                r.headers_mut().insert(header::CONTENT_RANGE, v);
            }
            r
        }
        BlobRead::Unsatisfiable(total) => {
            let mut r = (StatusCode::RANGE_NOT_SATISFIABLE, Body::empty()).into_response();
            if let Ok(v) = HeaderValue::from_str(&format!("bytes */{total}")) {
                r.headers_mut().insert(header::CONTENT_RANGE, v);
            }
            r
        }
    }
}

/// Look up the latest `RunChecks` head queued for `(worker, lineage, generation)`
/// when a `check_output` PUT uses the `m4/checks.json` URL form without `head`.
fn pending_run_checks_head(c: &rusqlite::Connection, worker: WorkerId, lineage: &str, generation: u32) -> Option<String> {
    let mut st = c.prepare("SELECT body FROM exec_outbox WHERE principal = ?1 AND body LIKE '%\"type\":\"run_checks\"%' ORDER BY cmd_seq DESC LIMIT 16").ok()?;
    let rows: Vec<String> = st.query_map([cs::worker_principal(worker)], |r| r.get(0)).ok()?.flatten().collect();
    for raw in rows {
        if let Ok(wc) = serde_json::from_str::<WireCommand>(&raw)
            && let Command::RunChecks(rc) = wc.body
            && rc.lineage == lineage
            && rc.generation == generation
        {
            return Some(rc.head.as_str().to_string());
        }
    }
    None
}

/// Target authorized for a blob PUT.
enum PutTarget {
    Attempt(AttemptRef),
    Lineage { lineage: String, generation: u32, head: String },
}

/// Check PUT authorization: live attempt, ended within `blob_grace`,
/// lineage's current home uploading its latest checkpoint's blobs with no time
/// limit, or lineage's current home uploading `check_output` with a valid `head`.
fn authorize_blob_put(
    core: &crate::hub::Core,
    worker: WorkerId,
    q: &BlobPutQuery,
    purpose: &str,
    digest: &Digest,
    manifest_body: Option<&[u8]>,
) -> std::result::Result<PutTarget, Response> {
    let c = core.store.conn();
    if purpose == "check_output" && q.lineage.is_some() {
        let lineage = q.lineage.as_deref().unwrap_or_default();
        let Some(generation) = q.generation else {
            return Err(error(api_error(ErrorCode::Malformed, "check_output requires generation.")));
        };
        let head = match q.head.as_deref() {
            Some(head_raw) => match crate::execution::ids::GitOid::parse(head_raw) {
                Ok(oid) => oid.as_str().to_string(),
                Err(_) => return Err(error(api_error(ErrorCode::Malformed, "check_output head must be a git object ID."))),
            },
            None => pending_run_checks_head(c, worker, lineage, generation).unwrap_or_default(),
        };
        let is_home: bool = c
            .query_row("SELECT EXISTS (SELECT 1 FROM exec_lineages WHERE lineage = ?1 AND generation = ?2 AND worker_id = ?3)", params![lineage, generation, worker.hex()], |r| {
                r.get(0)
            })
            .unwrap_or(false);
        if !is_home {
            return Err(error(api_error(ErrorCode::NotFound, "This worker isn't that lineage generation's home.")));
        }
        return Ok(PutTarget::Lineage { lineage: lineage.to_string(), generation, head });
    }
    let Some(attempt_str) = q.attempt.as_deref() else {
        return Err(error(api_error(ErrorCode::Malformed, "attempt is <run>.<n>.")));
    };
    let Some(a) = attempt_of(attempt_str) else {
        return Err(error(api_error(ErrorCode::Malformed, "attempt is <run>.<n>.")));
    };
    let Ok(Some(row)) = cs::attempt(c, a) else {
        return Err(error(api_error(ErrorCode::NotFound, "There's no such attempt on this worker.")));
    };
    if row.worker_id != Some(worker) {
        return Err(error(api_error(ErrorCode::NotFound, "There's no such attempt on this worker.")));
    }
    if row.phase != AttemptPhase::Ended {
        return Ok(PutTarget::Attempt(a));
    }
    // Grace window after end (`execution.blob_grace`, default 10 min).
    if within_blob_grace(core, &row) {
        return Ok(PutTarget::Attempt(a));
    }
    // Lineage's current home finishing upload of its latest checkpoint: no time limit.
    if matches!(purpose, "checkpoint" | "checkpoint_files" | "return_bundle")
        && let Some(key) = row.workspace_key.as_deref()
        && let Some((_, lineage)) = key.split_once(":writable:")
    {
        type LinInfo = (u32, Option<String>);
        let home_row: Option<LinInfo> = c
            .query_row(
                "SELECT generation, checkpoint FROM exec_lineages WHERE lineage = ?1 AND worker_id = ?2 AND state <> 'ended'
                 AND (last_writer_run IS NULL OR (last_writer_run = ?3 AND last_writer_n = ?4))",
                params![lineage, worker.hex(), a.run.hex(), a.n],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .ok()
            .flatten();
        if let Some((lin_gen, cur_cp)) = home_row {
            // Check whether `digest` belongs to the lineage's latest checkpoint for this attempt.
            let latest_cp: Option<(String, String)> = c
                .query_row(
                    "SELECT digest, state FROM exec_checkpoints WHERE lineage = ?1 AND generation = ?2 ORDER BY at DESC, digest DESC LIMIT 1",
                    params![lineage, lin_gen],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .ok()
                .flatten();
            let allowed = if let Some((latest_d, latest_state)) = latest_cp {
                if digest.as_str() == latest_d {
                    true
                } else if let Ok(Some(raw)) = core.store.blob(Digest::parse(&latest_d).map(|x| x.hex().to_string()).unwrap_or_default().as_str())
                    && let Ok(cp) = serde_json::from_slice::<crate::execution::workspace::Checkpoint>(&raw)
                {
                    cp.bundle.digest == *digest || cp.files.as_ref() == Some(digest)
                } else {
                    latest_state != "verified" && purpose != "checkpoint"
                }
            } else if cur_cp.is_some() {
                false
            } else if purpose == "checkpoint" {
                match manifest_body {
                    Some(bytes) => serde_json::from_slice::<crate::execution::workspace::Checkpoint>(bytes)
                        .is_ok_and(|cp| cp.lineage == lineage && cp.generation == lin_gen && cp.creator == a && cp.worker == worker),
                    None => false,
                }
            } else {
                // `return_bundle` / `checkpoint_files` uploaded before the manifest finishes.
                true
            };
            if allowed {
                return Ok(PutTarget::Attempt(a));
            }
        }
    }
    Err(error(api_error(ErrorCode::NotFound, "This attempt ended past the blob upload grace window.")))
}

fn charge_blob_put(core: &crate::hub::Core, target: &PutTarget, purpose: &str, d: &Digest, bytes: u64) -> std::result::Result<(), Response> {
    if core.store.blob(d.hex()).ok().flatten().is_some() {
        return Ok(());
    }
    charge_blob_delta(core, target, purpose, true, bytes)
}

fn charge_blob_delta(core: &crate::hub::Core, target: &PutTarget, purpose: &str, new_blob: bool, bytes: u64) -> std::result::Result<(), Response> {
    match target {
        PutTarget::Attempt(a) => {
            if !core.workers.put_delta(*a, purpose, new_blob, bytes) {
                let limit_mb = if matches!(purpose, "return_bundle" | "checkpoint_files") { PUT_LARGE_BYTES >> 20 } else { PUT_BYTES >> 20 };
                return Err(error(api_error(ErrorCode::Forbidden, format!("This attempt has put its {PUT_MAX} blobs, or {limit_mb} MiB, already."))));
            }
        }
        PutTarget::Lineage { lineage, generation, head } => {
            if !core.workers.put_check_output_delta(lineage, *generation, head, new_blob, bytes) {
                return Err(error(api_error(
                    ErrorCode::Forbidden,
                    format!("This lineage check has put its {CHECK_OUTPUT_MAX} blobs, or {} MiB, already.", CHECK_OUTPUT_BYTES >> 20),
                )));
            }
        }
    }
    Ok(())
}

/// `PUT /worker/v1/blobs/{digest}?attempt=<run>.<n>&purpose=<p>` (or
/// `?lineage=<l>&generation=<g>&head=<oid>&purpose=check_output`): 201 once the
/// bytes hash to the digest, within quota and grace window; at most 25 MiB.
async fn blob_put(
    State(shared): State<Shared>,
    Extension(who): Extension<Authed>,
    Extension(named): Extension<BodyHash>,
    Path(digest): Path<String>,
    Query(q): Query<BlobPutQuery>,
    body: Bytes,
) -> Response {
    if who.is_provider() {
        return error(api_error(ErrorCode::Forbidden, "Providers do not upload attempt blobs."));
    }
    if let Err(r) = body_ok(&named, &body) {
        return r;
    }
    let Ok(d) = Digest::parse(&digest) else { return error(api_error(ErrorCode::Malformed, "That isn't a digest.")) };
    if Digest::of(&body) != d {
        return error(api_error(ErrorCode::Malformed, "The bytes don't hash to that digest."));
    }
    let Some(purpose) = q.purpose.as_deref().filter(|p| BLOB_PURPOSES.contains(p)) else {
        return error(api_error(ErrorCode::Malformed, "A blob's purpose must be receipt, artifact, result, return_bundle, checkpoint, checkpoint_files or check_output."));
    };
    let mut core = shared.lock();
    let target = match authorize_blob_put(&core, who.worker, &q, purpose, &d, Some(&body)) {
        Ok(t) => t,
        Err(r) => return r,
    };
    if let Err(r) = charge_blob_put(&core, &target, purpose, &d, body.len() as u64) {
        return r;
    }
    let at = core.clock.wall();
    match core.store.put_blob(d.hex(), &body, &at) {
        Ok(()) => {
            if let PutTarget::Lineage { lineage, generation, head } = &target
                && let Ok(oid) = crate::execution::ids::GitOid::parse(head)
            {
                let _ = super::checks::record_check_output(core.store.conn(), lineage, *generation, &oid, &d, &at);
            }
            (StatusCode::CREATED, axum::Json(json!({ "digest": d }))).into_response()
        }
        Err(e) => error(unavailable("keeping a blob", &e)),
    }
}

/// `PUT /worker/v1/blobs/{digest}/chunks/{index}?total=<n>&…`: upload blobs
/// larger than 25 MiB in 16 MiB chunks, each verified by `x-wh-content-sha256`,
/// staged on disk per worker under a 256 MiB cap, quota-charged per chunk, and
/// stream-hashed + assembled off the hub lock on the last chunk.
async fn blob_put_chunk(
    State(shared): State<Shared>,
    Extension(who): Extension<Authed>,
    Extension(named): Extension<BodyHash>,
    Path((digest, index)): Path<(String, u32)>,
    Query(q): Query<BlobPutQuery>,
    body: Bytes,
) -> Response {
    if who.is_provider() {
        return error(api_error(ErrorCode::Forbidden, "Providers do not upload attempt blobs."));
    }
    if let Err(r) = body_ok(&named, &body) {
        return r;
    }
    let Ok(d) = Digest::parse(&digest) else { return error(api_error(ErrorCode::Malformed, "That isn't a digest.")) };
    let Some(total) = q.total.filter(|&n| (1..=MAX_CHUNKS).contains(&n)) else {
        return error(api_error(ErrorCode::Malformed, format!("total must be between 1 and {MAX_CHUNKS}.")));
    };
    if index >= total {
        return error(api_error(ErrorCode::Malformed, format!("chunk index {index} is out of range for total {total}.")));
    }
    if body.len() > CHUNK_SIZE {
        return error(api_error(ErrorCode::Malformed, format!("A chunk is at most {} MiB.", CHUNK_SIZE >> 20)));
    }
    let Some(purpose) = q.purpose.as_deref().filter(|p| BLOB_PURPOSES.contains(p)) else {
        return error(api_error(ErrorCode::Malformed, "A blob's purpose must be receipt, artifact, result, return_bundle, checkpoint, checkpoint_files or check_output."));
    };
    let key = (who.worker, d.hex().to_string());
    let new_len = body.len() as u64;

    // Step 1: reserve session & quota under the lock, returning the disk part path.
    let (part_path, target) = {
        let core = shared.lock();
        let target = match authorize_blob_put(&core, who.worker, &q, purpose, &d, None) {
            Ok(t) => t,
            Err(r) => return r,
        };
        let already_stored = core.store.blob_size(d.hex()).ok().flatten().is_some();
        let mono = core.workers.now();
        let mut chunks = lock(&core.workers.0.chunks);
        chunks.retain(|_, u| mono.saturating_sub(u.updated_mono) < CHUNK_STALE_MS);
        let is_new_session = !chunks.contains_key(&key);
        if is_new_session {
            let worker_sessions = chunks.keys().filter(|(w, _)| *w == who.worker).count();
            if worker_sessions >= MAX_CHUNK_SESSIONS_PER_WORKER {
                return error(api_error(ErrorCode::AdmissionPressure, format!("At most {MAX_CHUNK_SESSIONS_PER_WORKER} chunked uploads may be open per worker.")));
            }
        }
        if let Some(existing) = chunks.get(&key)
            && existing.total != total
        {
            return error(api_error(ErrorCode::Malformed, "Chunk total differs from earlier chunks for this digest."));
        }
        let prev_len = chunks.get(&key).and_then(|e| e.parts.get(&index).or_else(|| e.inflight.get(&index))).copied().unwrap_or(0);
        let session_next_bytes = chunks.get(&key).map_or(0, |e| e.total_bytes).saturating_sub(prev_len).saturating_add(new_len);
        if session_next_bytes > MAX_BLOB_BYTES {
            chunks.remove(&key);
            return error(api_error(ErrorCode::Forbidden, "Assembled blob exceeds 1 GiB."));
        }
        let worker_bytes: u64 = chunks.iter().filter(|((w, _), _)| *w == who.worker).map(|(_, u)| u.total_bytes).sum();
        let worker_next_bytes = worker_bytes.saturating_sub(prev_len).saturating_add(new_len);
        if worker_next_bytes > MAX_CHUNK_BYTES_PER_WORKER {
            return error(api_error(ErrorCode::Forbidden, "Buffered chunked uploads for this worker exceed the limit."));
        }
        // Charge attempt/lineage quota per chunk.
        if !already_stored {
            let delta = new_len.saturating_sub(prev_len);
            if (is_new_session || delta > 0)
                && let Err(r) = charge_blob_delta(&core, &target, purpose, is_new_session, delta)
            {
                return r;
            }
        }
        let entry = if let Some(existing) = chunks.get_mut(&key) {
            existing
        } else {
            let dir = std::env::temp_dir().join(format!("wh-chunks-{}-{}", who.worker.short(), cs::new_id().hex()));
            if let Err(e) = std::fs::create_dir_all(&dir) {
                return error(unavailable("staging a blob chunk", &e.into()));
            }
            chunks.entry(key.clone()).or_insert_with(|| ChunkUpload { total, dir, parts: BTreeMap::new(), inflight: BTreeMap::new(), total_bytes: 0, updated_mono: mono })
        };
        entry.total_bytes = session_next_bytes;
        entry.updated_mono = mono;
        entry.inflight.insert(index, new_len);
        (entry.dir.join(format!("{index}.part")), target)
    };

    // Step 2: write this chunk to disk off the hub lock.
    let write_path = part_path.clone();
    let write_res = tokio::task::spawn_blocking(move || std::fs::write(&write_path, &body)).await;
    if !matches!(write_res, Ok(Ok(()))) {
        let core = shared.lock();
        let mut chunks = lock(&core.workers.0.chunks);
        if let Some(entry) = chunks.get_mut(&key)
            && let Some(sz) = entry.inflight.remove(&index)
            && !entry.parts.contains_key(&index)
        {
            entry.total_bytes = entry.total_bytes.saturating_sub(sz);
        }
        return error(unavailable("writing a blob chunk", &anyhow::anyhow!("chunk staging write failed")));
    }

    // Step 3: mark part complete under the lock; assemble only when all `total` parts are on disk.
    let done_upload = {
        let core = shared.lock();
        let mono = core.workers.now();
        let mut chunks = lock(&core.workers.0.chunks);
        let Some(entry) = chunks.get_mut(&key) else {
            return error(api_error(ErrorCode::Malformed, "Chunk upload session expired or was reset."));
        };
        entry.inflight.remove(&index);
        entry.parts.insert(index, new_len);
        entry.updated_mono = mono;
        if entry.parts.len() < total as usize || !entry.inflight.is_empty() {
            let received = entry.parts.len();
            return (StatusCode::ACCEPTED, axum::Json(json!({ "digest": d, "received": received, "total": total }))).into_response();
        }
        chunks.remove(&key).expect("present")
    };

    // Step 4: stream-verify SHA-256 across part files first (zero large allocation on mismatch),
    // then read into a single buffer off the hub lock.
    let d_check = d.clone();
    let assembled = match tokio::task::spawn_blocking(move || -> std::io::Result<Option<Vec<u8>>> {
        use std::io::Read;
        let mut hasher = sha2::Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        for i in 0..total {
            let mut f = std::fs::File::open(done_upload.dir.join(format!("{i}.part")))?;
            loop {
                let n = f.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
        }
        let hex = crate::record::hex::encode(&hasher.finalize());
        if hex != d_check.hex() {
            return Ok(None);
        }
        let mut out = Vec::with_capacity(done_upload.total_bytes as usize);
        for i in 0..total {
            let mut f = std::fs::File::open(done_upload.dir.join(format!("{i}.part")))?;
            f.read_to_end(&mut out)?;
        }
        drop(done_upload);
        Ok(Some(out))
    })
    .await
    {
        Ok(Ok(Some(bytes))) => bytes,
        Ok(Ok(None)) => return error(api_error(ErrorCode::Malformed, "The assembled chunks do not hash to that digest.")),
        Ok(Err(e)) => return error(unavailable("assembling a blob", &e.into())),
        Err(e) => return error(unavailable("assembling a blob", &anyhow::Error::from(e))),
    };
    let mut core = shared.lock();
    let at = core.clock.wall();
    match core.store.put_blob(d.hex(), &assembled, &at) {
        Ok(()) => {
            if let PutTarget::Lineage { lineage, generation, head } = &target
                && let Ok(oid) = crate::execution::ids::GitOid::parse(head)
            {
                let _ = super::checks::record_check_output(core.store.conn(), lineage, *generation, &oid, &d, &at);
            }
            (StatusCode::CREATED, axum::Json(json!({ "digest": d }))).into_response()
        }
        Err(e) => error(unavailable("keeping a blob", &e)),
    }
}

// ---- freshness --------------------------------------------------------------------------

/// The sweep, supervised in `serve`: a remote worker not heard from for
/// `stale_after` has its live attempts' observation made `unreachable`
/// (a sleeping laptop stays in phase). Its next exchange makes them
/// current again.
pub async fn run(shared: Shared) {
    loop {
        if let Err(e) = sweep(&shared) {
            say!("workers: the freshness sweep: {e:#}");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// One freshness pass. Returns the workers it found unreachable now.
pub fn sweep(shared: &Shared) -> Result<Vec<WorkerId>> {
    let stale = Duration::from_millis(u64::from(Tuning::default().stale_after_ms));
    sweep_after(shared, stale)
}

pub fn sweep_after(shared: &Shared, stale: Duration) -> Result<Vec<WorkerId>> {
    let mut core = shared.lock();
    let links = core.workers.clone();
    let workers: Vec<(WorkerId, String)> = {
        let c = core.store.conn();
        let mut st = c.prepare("SELECT worker_id, kind FROM exec_workers WHERE kind IN ('host', 'sandbox') AND state <> 'revoked'")?;
        st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter_map(|(w, k)| WorkerId::parse(&w).ok().map(|id| (id, k)))
            .collect()
    };
    let mut out = Vec::new();
    for (w, kind) in workers {
        if links.since(w) < stale {
            continue;
        }
        // A suspended sandbox stops polling on purpose: do not mark it or its
        // suspended attempts unreachable when no non-suspended attempt runs on it.
        if kind == "sandbox" {
            let active: bool =
                core.store.conn().query_row("SELECT EXISTS (SELECT 1 FROM exec_attempts WHERE worker_id = ?1 AND phase NOT IN ('ended', 'suspended'))", [w.hex()], |r| r.get(0))?;
            if !active {
                continue;
            }
        }
        out.push(w);
        if !lock(&links.0.unreachable).insert(PeerKey::Worker(w)) {
            continue;
        }
        let at = crate::time::now_ms();
        let (n, dockets): (usize, Vec<String>) = core.store.write(|tx| {
            let c = tx.conn();
            let dockets: Vec<String> = {
                let mut st = c.prepare("SELECT DISTINCT r.docket FROM exec_attempts a JOIN exec_runs r ON r.run_id = a.run_id WHERE a.worker_id = ?1 AND a.phase NOT IN ('ended', 'suspended')")?;
                st.query_map([w.hex()], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
            };
            c.execute("UPDATE exec_workers SET obs_quality = 'unreachable', updated_at = ?2 WHERE worker_id = ?1 AND obs_quality <> 'unreachable'", params![w.hex(), at])?;
            let n = c.execute(
                "UPDATE exec_attempts SET obs_quality = 'unreachable', obs_reason = 'unreachable', obs_at = ?2 WHERE worker_id = ?1 AND phase NOT IN ('ended', 'suspended') AND obs_quality <> 'unreachable'",
                params![w.hex(), at],
            )?;
            Ok((n, dockets))
        })?;
        say!("workers: {} hasn't exchanged for {} s: its {n} live attempt(s) are unreachable", w.short(), stale.as_secs());
        if n > 0 || !dockets.is_empty() {
            core.live_changed_for(&dockets);
            for d in dockets {
                let _ = core.events.send(json!({ "type": "docket", "docket": d }));
            }
        }
    }
    let providers: Vec<ProviderId> = {
        let c = core.store.conn();
        let mut st = c.prepare("SELECT provider_id FROM exec_providers WHERE state <> 'revoked'")?;
        st.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?.iter().filter_map(|p| ProviderId::parse(p).ok()).collect()
    };
    for p in providers {
        if links.provider_since(p) < stale {
            continue;
        }
        if !lock(&links.0.unreachable).insert(PeerKey::Provider(p)) {
            continue;
        }
        let at = crate::time::now_ms();
        let n: usize = core.store.write(|tx| {
            let c = tx.conn();
            c.execute("UPDATE exec_providers SET obs_quality = 'unreachable', updated_at = ?2 WHERE provider_id = ?1 AND obs_quality <> 'unreachable'", params![p.hex(), at])?;
            let n = c.execute(
                "UPDATE exec_attempts SET obs_quality = 'unreachable', obs_reason = 'unreachable', obs_at = ?2
                 WHERE provider_id = ?1 AND worker_id IS NULL AND phase = 'offered' AND obs_quality <> 'unreachable'",
                params![p.hex(), at],
            )?;
            Ok(n)
        })?;
        say!("providers: {} hasn't exchanged for {} s: its {n} pending offer(s) are unreachable", p.short(), stale.as_secs());
    }
    Ok(out)
}

/// A27's stop proof for a remote attempt's pane: only
/// its worker shows it gone. Its own `Stopped {process_gone}` or `Ended`
/// for the attempt, kept even when refused; or its fresh, complete
/// inventory with neither the binding's pane nor the attempt's launch.
/// Never this Mac's mirror.
///
/// The inventory's proof lives in this control plane's memory: it doesn't
/// survive a restart, so after one only the worker's events (or its next
/// full inventory) prove it. That's conservative: an absence is never
/// taken for longer than it was seen.
pub fn shown_gone_by_worker(core: &crate::hub::Core, a: &cs::AttemptRow, b: &cs::BindingRow) -> bool {
    let Some(w) = a.worker_id else { return false };
    let c = core.store.conn();
    let me = a.attempt_ref();
    // Only events it kept, whose bytes are JSON: a conflict's or a
    // refusal's row keeps none.
    let said: bool = c
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM exec_events WHERE principal = ?1 AND stream = ?2 AND disposition NOT IN ('conflict', 'refused')
               AND CASE WHEN json_valid(bytes) THEN json_extract(bytes, '$.type') = 'ended'
                          OR (json_extract(bytes, '$.type') = 'stopped' AND json_extract(bytes, '$.process_gone') = 1) ELSE 0 END)",
            params![format!("worker:{w}"), admit::stream_key(&Stream::Attempt { attempt: me })],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if said {
        return true;
    }
    // A full inventory only: a delta says what changed, not what's there.
    let Some(inv) = core.workers.fresh_inventory(w) else { return false };
    inv.base.is_none()
        && complete(&inv)
        && !inv.runtimes.iter().flat_map(|rt| rt.panes.iter()).any(|p| p.binding.is_some_and(|(id, _)| id == b.binding_id) || Some(p.block.as_str()) == b.block.as_deref())
        && !inv.launches.iter().any(|l| l.attempt == me)
}

/// A worker's boot, as its Register said it (for tests and status).
pub fn boot_of(c: &rusqlite::Connection, w: WorkerId) -> Result<Option<BootId>> {
    let b: Option<String> = c.query_row("SELECT boot_id FROM exec_workers WHERE worker_id = ?1", [w.hex()], |r| r.get(0)).optional()?.flatten();
    Ok(b.and_then(|b| BootId::parse(&b).ok()))
}

#[cfg(test)]
mod fixtures;
#[cfg(test)]
mod m3;
#[cfg(test)]
mod p03;
#[cfg(test)]
mod r2;
#[cfg(test)]
mod r3;
#[cfg(test)]
mod r4;
#[cfg(test)]
pub(crate) mod tests;
