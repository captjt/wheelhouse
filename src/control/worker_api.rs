//! The worker transport on the control plane (docs/fleet-v2.md §10.1,
//! §10.2, §10.4–§10.8): `/worker/v1/register`, `exchange` and `blobs`,
//! with `enroll` from [`super::enroll`].
//!
//! - **Authentication (§10.2).** A host worker signs each request with its
//!   enrolled key over `wh-worker-req/v1` and the request's lines. The
//!   signature is checked off the hub lock and the worker's row again
//!   under it; the time is within `fleet::wire::WINDOW_MS` (replay only);
//!   a request is taken once (`Seen`, and `fleet_seen` for POST and PUT
//!   across a restart).
//! - **Register (§10.4).** At most 8 at once, then 429 with
//!   `retry_after_ms` and jitter. Negotiation, a new session and
//!   connection, the Rex installations it drives (a duplicate quarantines
//!   both workers, I06), a verdict per attempt in its inventory, and the
//!   acks. `Welcome` is signed with the `exec-control` key.
//! - **Exchange (§10.5, §10.8).** One session's newest exchange answers the
//!   one waiting. Events are admitted per stream (`admit::batch`), with at
//!   most 64 held per stream past a hole; a cursor never moves across one.
//!   Commands go in lane order, control first, never left out for room.
//!   Every reply carries `x-wh-control-sig`. A waiting exchange is the
//!   heartbeat; `stale_after` without one makes its attempts `unreachable`.
//!
//! [`Links`] is what this keeps in memory per hub, beside `Core` (its own
//! locks are leaves: none is held while the hub's is taken).

// The API's own error body (§3.5) is answered as it is: it isn't boxed.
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
use crate::execution::codes::{ApiError, ErrorCode, Outcome, ReasonCode};
use crate::execution::ids::{AttemptRef, BootId, ControlId, Digest, EnrollmentGen, SessionId, WorkerId};
use crate::execution::state::AttemptPhase;
use crate::execution::transition::{self as tr, Actor, Event, Evidence};
use crate::execution::views::LinkView;
use crate::execution::wire::{
    self, CapacityNow, Command, Coverage, ExchangeRequest, ExchangeResponse, Header, Inventory, Lane, Principal, Register, ResumeVerdict, Stream, StreamCursor, Tuning, Verdict,
    Welcome, WireCommand, WireEvent,
};
use crate::fleet::wire::{Refusal, Seen, WINDOW_MS, skew_words};
use crate::hub::{Shared, Who};
use crate::record::keys::Key;

/// The domain line a worker's request signature starts with (§10.2).
pub const REQ_DOMAIN: &str = "wh-worker-req/v1";
/// Registers processed at once (§10.4, WH-FLEET §5's cold handshakes).
pub const MAX_REGISTERS: usize = 8;
/// Events held past a hole, per stream (§10.5).
pub const HOLD_MAX: usize = 64;
/// What this control plane says it can do (§10.4's negotiation, §28.1).
pub const FEATURES: [&str; 8] = ["activation.exec_gate", "inputs.v1", "results.v1", "checkpoints.v1", "refresh.v1", "checks.v1", "lineages.v1", "finish.v1"];

// ---- signed requests (§10.2) -----------------------------------------------------------

/// The bytes a worker's request signature covers: the domain, the control
/// ID, the worker, its enrollment, the method, the path and query, the
/// time (Unix ms) and the hex SHA-256 of the body, one a line.
pub fn request_lines(control: ControlId, worker: WorkerId, enrollment: EnrollmentGen, method: &str, path: &str, time_ms: i64, body: &[u8]) -> Vec<u8> {
    request_lines_for(control, worker, enrollment, method, path, time_ms, &body_hash(body))
}

/// `request_lines` with the body named by its hex SHA-256, as the request's
/// `x-wh-content-sha256` says (V14g).
#[allow(clippy::too_many_arguments)]
pub fn request_lines_for(control: ControlId, worker: WorkerId, enrollment: EnrollmentGen, method: &str, path: &str, time_ms: i64, body_sha256: &str) -> Vec<u8> {
    format!("{REQ_DOMAIN}\n{control}\n{worker}\n{enrollment}\n{}\n{path}\n{time_ms}\n{body_sha256}", method.to_ascii_uppercase()).into_bytes()
}

/// A body's lowercase hex SHA-256.
pub fn body_hash(body: &[u8]) -> String {
    crate::record::hex::encode(&sha2::Sha256::digest(body))
}

/// The headers that sign a worker's request: the worker, the time, the
/// body's hash (V14g), and the signature.
#[allow(clippy::too_many_arguments)]
pub fn sign_request(key: &Key, control: ControlId, worker: WorkerId, enrollment: EnrollmentGen, method: &str, path: &str, body: &[u8], now_ms: i64) -> [(&'static str, String); 4] {
    use base64::Engine;
    let sig = key.sign(&request_lines(control, worker, enrollment, method, path, now_ms, body));
    [("x-wh-worker", worker.hex()), ("x-wh-time", now_ms.to_string()), (wire::CONTENT_SHA256, body_hash(body)), ("x-wh-sig", base64::engine::general_purpose::STANDARD.encode(sig))]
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
}

impl Authed {
    pub fn principal(&self) -> Principal {
        Principal::Worker { worker: self.worker, enrollment: self.enrollment }
    }
}

/// A worker's row as authentication reads it.
#[derive(Clone, Debug, PartialEq)]
struct Row {
    key: String,
    enrollment: EnrollmentGen,
    state: String,
    kind: String,
    label: String,
}

fn row(c: &rusqlite::Connection, w: WorkerId) -> Result<Option<Row>> {
    Ok(c.query_row("SELECT key, enrollment, state, kind, label FROM exec_workers WHERE worker_id = ?1", [w.hex()], |r| {
        Ok(Row { key: r.get::<_, Option<String>>(0)?.unwrap_or_default(), enrollment: r.get::<_, i64>(1)? as EnrollmentGen, state: r.get(2)?, kind: r.get(3)?, label: r.get(4)? })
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
/// that's final, why (M2-A r1, Sec-2): `revoked`, or `not_enrolled`. Only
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
/// worker, its time within the window. (M2-A r1, Sec-7: no body is read
/// before these and the worker's row check out.)
struct Headers<'a> {
    worker: WorkerId,
    time: i64,
    sig: &'a str,
    /// The body's hex SHA-256, as `x-wh-content-sha256` names it (V14g).
    body: &'a str,
}

fn headers<'a>(h: &'a HeaderMap, now: i64) -> std::result::Result<Headers<'a>, Deny> {
    let header = |k: &str| h.get(k).and_then(|v| v.to_str().ok());
    let (Some(worker), Some(time), Some(sig), Some(body)) = (header("x-wh-worker"), header("x-wh-time"), header("x-wh-sig"), header(wire::CONTENT_SHA256)) else {
        return Err(unauthenticated("A worker's request is signed (x-wh-worker, x-wh-time, x-wh-content-sha256, x-wh-sig).").into());
    };
    if worker.len() > 64 || time.len() > 20 || sig.len() > 128 {
        return Err(unauthenticated("Its signing headers are too long.").into());
    }
    if body.len() != 64 || !body.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err(unauthenticated("x-wh-content-sha256 isn't a lowercase hex SHA-256.").into());
    }
    let worker = WorkerId::parse(worker).map_err(|_| Deny::from(unauthenticated("x-wh-worker isn't a worker ID.")))?;
    let t: i64 = time.parse().map_err(|_| Deny::from(unauthenticated("x-wh-time isn't a number.")))?;
    let off = t.checked_sub(now).ok_or_else(|| Deny::from(unauthenticated("x-wh-time isn't a time.")))?;
    if off.unsigned_abs() > WINDOW_MS as u64 {
        // For `wh doctor`'s clock check (§23.3, M3-F's line).
        crate::control::health::skew_refused(worker, off);
        let mut e = unauthenticated(Refusal::Skew(off).to_string());
        e.message = format!("This worker's clock is {} the control plane's: more than 5 minutes. Set its clock, then it connects again.", skew_words(off));
        // Not a revocation: the worker waits, then tries again.
        e.retry_after_ms = Some(60_000);
        return Err(e.into());
    }
    Ok(Headers { worker, time: t, sig, body })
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

/// §10.2's host row, from the headers alone (V14g): the key is the
/// worker's enrolled one, at its current enrollment, its state `active` or
/// `draining` (or `quarantined`, which still reports); the time within the
/// window; within its rate, and never seen before, in that worker's own
/// memory and then `fleet_seen` (a 429 writes nothing, N6). The signature
/// covers the body's hash in `x-wh-content-sha256`, so it's checked before
/// the body is read; the body is checked against that hash once it is
/// (`body_ok`). The signature is checked off the hub lock, the row again
/// under it.
pub fn authenticate(shared: &Shared, method: &Method, uri: &Uri, h: &HeaderMap) -> std::result::Result<Authed, Deny> {
    let now = crate::fleet::link::now_ms();
    let Headers { worker, time: t, sig, body } = headers(h, now)?;
    let path = uri.path_and_query().map(|p| p.as_str()).unwrap_or(uri.path()).to_string();
    let (r, control, authority, links) = {
        let core = shared.lock();
        let c = core.store.conn();
        let r = known(c, worker)?;
        let control: Option<String> = c
            .query_row("SELECT v FROM meta WHERE k = ?1", [cs::META_CONTROL], |x| x.get(0))
            .optional()
            .map_err(|e| Deny::from(unavailable("reading the control ID", &e.into())))?;
        let authority = cs::authority(c).map_err(|e| Deny::from(unavailable("reading the authority", &e)))?;
        (r, control, authority, core.workers.clone())
    };
    let control = control.and_then(|c| ControlId::parse(&c).ok()).ok_or_else(|| final_401("This control plane enrolls no workers yet.", NOT_ENROLLED))?;
    let msg = request_lines_for(control, worker, r.enrollment, method.as_str(), &path, t, body);
    let raw = {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.decode(sig).map_err(|_| Deny::from(unauthenticated("x-wh-sig isn't base64.")))?
    };
    // Off the hub lock.
    if !crate::record::keys::verify_by(&r.key, &msg, &raw) {
        return Err(unauthenticated("The request's signature isn't this worker's, at its enrollment.").into());
    }
    #[cfg(test)]
    if let Some(f) = CHECKED.with(|c| c.borrow_mut().take()) {
        f();
    }
    let what = format!("{}\n{}", r.key, crate::record::hex::encode(&sha2::Sha256::digest(&msg)));
    {
        let core = shared.lock();
        // Revoked or enrolled again while it was checked: a final refusal
        // when it's so now, else one that passes (M2-A r1, Proto-S6).
        match known(core.store.conn(), worker) {
            Ok(now_r) if now_r == r => {}
            Ok(_) => return Err(transient("This worker changed as its request was checked: try again.")),
            Err(d) => return Err(d),
        }
        // Its rate and its own memory first: a request over its rate costs
        // no database write (M2-A r2, N6).
        links.remember(worker, &what, now)?;
        if method != Method::GET && method != Method::HEAD {
            let fresh = crate::fleet::store::seen_put(core.store.conn(), &what, now, 2 * WINDOW_MS).map_err(|e| Deny::from(unavailable("remembering a request", &e)))?;
            if !fresh {
                return Err(unauthenticated("This request was sent before: a request is taken once.").into());
            }
        }
    }
    Ok(Authed { worker, enrollment: r.enrollment, key: r.key, control, authority, label: r.label })
}

/// The body hash a signed request named (`x-wh-content-sha256`), for its
/// handler to check the body against once it's read (V14g).
#[derive(Clone, Debug)]
pub struct BodyHash(pub String);

/// Whether `body` is the one its request's signature named: if not, 400.
/// The request was already remembered as seen, so it isn't taken again.
fn body_ok(named: &BodyHash, body: &[u8]) -> std::result::Result<(), Response> {
    if body_hash(body) == named.0 { Ok(()) } else { Err(error(api_error(ErrorCode::Malformed, "The body isn't the one its x-wh-content-sha256 names."))) }
}

/// A signed request, checked from its headers before its body is read
/// (Sec-7, V14g): its signature, its worker's row, its window, its rate
/// and its replay. Only then does a blob upload take one of its worker's
/// two upload slots, and one of the control plane's eight, until it's
/// answered. An unsigned request takes none.
async fn pre_check(State(shared): State<Shared>, mut req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let who = match authenticate(&shared, req.method(), req.uri(), req.headers()) {
        Ok(w) => w,
        Err(d) => return deny(d),
    };
    let named = BodyHash(req.headers().get(wire::CONTENT_SHA256).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string());
    let links = shared.lock().workers.clone();
    let _slots = if req.method() == Method::PUT {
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

/// V14e: a refusal from `register`, `exchange` or `blobs` is signed by the
/// control key, bound to the request it answers (`wire::refusal_lines`), so
/// the worker acts on its final codes, `retry_after_ms` or a 413 only when
/// it checks against its pin. One whose request named no worker, or
/// carried no signature, is left unsigned: no worker acts on it.
async fn sign_refusals(State(shared): State<Shared>, req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let worker = req.headers().get("x-wh-worker").and_then(|v| v.to_str().ok()).and_then(|w| WorkerId::parse(w).ok());
    let request_sig = req.headers().get("x-wh-sig").map(|v| v.as_bytes().to_vec());
    let res = next.run(req).await;
    let (Some(worker), Some(request_sig)) = (worker, request_sig) else { return res };
    if res.status().is_success() {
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
        let enrollment = row(c, worker).ok().flatten().map_or(0, |r| r.enrollment);
        control.and_then(|control| {
            let key = enroll::control_key(&mut core).ok()?;
            Some(enroll::sign_lines(&key, &wire::refusal_lines(control, &worker.hex(), enrollment, parts.status.as_u16(), &bytes, &request_sig)))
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
/// each worker last exchanged, on the hub's clock (§18.14).
#[derive(Clone)]
pub struct Links(Arc<Inner>);

/// Key for `check_output` per-lineage quota tracking: `(lineage, generation, head)`.
type LineagePutKey = (String, u32, String);

pub struct Inner {
    /// What every time here is read from: `Core.clock` (§18.14).
    clock: Arc<dyn Clock>,
    /// Each worker's own memory of its requests, and its rate (Sec-2): one
    /// worker's flood fills only its own.
    seen: Mutex<HashMap<WorkerId, Remembered>>,
    registers: Arc<tokio::sync::Semaphore>,
    /// The registers refused lately, by when (`mono_ms`): what a refusal's
    /// wait grows with (§20.1, M3r1-S18).
    refused: Mutex<VecDeque<u64>>,
    /// Blob uploads under way: 8 in all, 2 per worker (Sec-7).
    uploads: Arc<tokio::sync::Semaphore>,
    worker_uploads: Mutex<HashMap<WorkerId, Arc<tokio::sync::Semaphore>>>,
    /// What each attempt has put: blobs and bytes by class (Sec-4, §26.5), this boot.
    put: Mutex<HashMap<AttemptRef, AttemptPut>>,
    /// What each `(lineage, generation, head)` has put for `check_output` (§26.5).
    lineage_put: Mutex<HashMap<LineagePutKey, (usize, u64)>>,
    /// In-flight chunked blob uploads per `(worker, digest_hex)` (§26.5).
    chunks: Mutex<HashMap<(WorkerId, String), ChunkUpload>>,
    /// The boots each worker and enrollment registered with lately (Proto-S8).
    boots: Mutex<HashMap<(WorkerId, EnrollmentGen), Boots>>,
    /// Workers found cloned: refused until an owner revokes them.
    cloned: Mutex<BTreeSet<WorkerId>>,
    waiters: Mutex<HashMap<String, Waiter>>,
    /// The session each worker registered with this boot: one from before
    /// a restart is over (M2-A r4).
    sessions: Mutex<HashMap<WorkerId, SessionId>>,
    held: Mutex<HashMap<(String, String), BTreeMap<u64, WireEvent>>>,
    /// When each worker last exchanged (`mono_ms`).
    last: Mutex<HashMap<WorkerId, u64>>,
    /// Monotonic count of exchanges (and registers) per worker this boot (V18).
    exchange_seq: Mutex<HashMap<WorkerId, u64>>,
    /// Workers whose attempts are marked unreachable now.
    unreachable: Mutex<BTreeSet<WorkerId>>,
    /// When each worker's last complete inventory came (P03), `mono_ms`.
    healthy: Mutex<HashMap<WorkerId, u64>>,
    /// Each worker's latest inventory, and when it came: what A27's stop
    /// proof reads for a remote pane (M2-A r1, Proto-B2).
    inventories: Mutex<HashMap<WorkerId, (u64, Inventory)>>,
    /// What the views show of each worker's link (§23.2, `LinkSource`).
    facts: Mutex<HashMap<WorkerId, Facts>>,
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
    /// newest any reply since did (§19.2).
    grant_welcomed: Option<u64>,
    grant_sent: Option<u64>,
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
/// Events held past holes per worker, and their bytes (Sec-3).
pub const HOLD_WORKER_MAX: usize = 512;
pub const HOLD_WORKER_BYTES: usize = 8 << 20;
/// Per-attempt blob upload quota counters (§26.5): 16 blobs total,
/// 2 GiB for `return_bundle` and `checkpoint_files`, 200 MiB for the rest.
#[derive(Clone, Copy, Default)]
struct AttemptPut {
    count: usize,
    normal_bytes: u64,
    large_bytes: u64,
}

/// In-flight chunked upload state for blobs over 25 MiB (§26.5, r2-Nit).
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

/// Blobs one attempt may put, and their bytes (Sec-4, §26.5).
pub const PUT_MAX: usize = 16;
pub const PUT_BYTES: u64 = 200 << 20;
/// Large-purpose (`return_bundle`, `checkpoint_files`) per-attempt byte quota (§26.5).
pub const PUT_LARGE_BYTES: u64 = 2 << 30;
/// `check_output` per-`(lineage, generation, head)` quota (§26.5).
pub const CHECK_OUTPUT_MAX: usize = 16;
pub const CHECK_OUTPUT_BYTES: u64 = 200 << 20;
/// Maximum assembled chunked blob size (§26.5): 1 GiB.
pub const MAX_BLOB_BYTES: u64 = 1 << 30;
/// Chunk size for large uploads (§26.5): 16 MiB.
pub const CHUNK_SIZE: usize = 16 << 20;
/// Maximum chunks per upload (1 GiB / 16 MiB = 64; allow up to 128 for smaller chunks).
pub const MAX_CHUNKS: u32 = 128;
/// Maximum concurrent in-flight chunked upload sessions per worker (r1-SF5).
pub const MAX_CHUNK_SESSIONS_PER_WORKER: usize = 4;
/// Maximum total staged bytes across all in-flight chunk sessions per worker (r1-SF5, r2-Nit).
pub const MAX_CHUNK_BYTES_PER_WORKER: u64 = 256 << 20;
/// How long an unfinished chunked upload is held in memory before pruning.
const CHUNK_STALE_MS: u64 = 10 * 60 * 1000;
/// Every allowed blob upload purpose (§26.5).
pub const BLOB_PURPOSES: [&str; 7] = ["receipt", "artifact", "result", "return_bundle", "checkpoint", "checkpoint_files", "check_output"];
/// Two boots taking turns registering one worker within this long are a clone (Proto-S8).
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
    /// Links on `clock`, `Core.clock` (§18.14): every last exchange,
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
            boot,
            ticket: AtomicU64::new(0),
            #[cfg(test)]
            faults: Mutex::new(Faults::default()),
        }))
    }

    fn now(&self) -> u64 {
        self.0.clock.mono_ms()
    }

    /// Remember a request of `worker`'s that checked: a second time, it's
    /// refused (401). Past its rate, or with its memory full, it waits
    /// (429 with `retry_after_ms`): its own requests only, never another
    /// worker's (Sec-2).
    fn remember(&self, worker: WorkerId, what: &str, now: i64) -> std::result::Result<(), Deny> {
        let mono = self.now();
        let mut all = lock(&self.0.seen);
        let r = all.entry(worker).or_insert_with(|| Remembered { seen: Seen::default(), tokens: RATE_BURST, at: mono });
        r.tokens = (r.tokens + mono.saturating_sub(r.at) as f64 / 1000.0 * RATE_PER_S).min(RATE_BURST);
        r.at = mono;
        let slow = |msg: &str| {
            let mut e = api_error(ErrorCode::AdmissionPressure, msg);
            e.retry_after_ms = Some(1000 + jitter(1000));
            Deny::from(e)
        };
        if r.tokens < 1.0 {
            return Err(slow("This worker sends too many requests: it waits a moment."));
        }
        r.tokens -= 1.0;
        match r.seen.remember(what, now) {
            Ok(()) => Ok(()),
            Err(e) if e.to_string().contains("too many") => Err(slow("This worker's recent requests fill its memory: it waits a moment.")),
            Err(_) => Err(unauthenticated("This request was sent before: a request is taken once.").into()),
        }
    }

    /// A register refused for the limit (§20.1): how many were refused in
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
    /// both are free (Sec-7).
    fn upload_slot(&self, worker: WorkerId) -> Option<(tokio::sync::OwnedSemaphorePermit, tokio::sync::OwnedSemaphorePermit)> {
        let mine = lock(&self.0.worker_uploads).entry(worker).or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(2))).clone();
        let a = mine.try_acquire_owned().ok()?;
        let b = self.0.uploads.clone().try_acquire_owned().ok()?;
        Some((a, b))
    }

    /// Count a blob `attempt` puts for `purpose`, if its quota has room (Sec-4, §26.5).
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

    /// Count a `check_output` blob for `(lineage, generation, head)` (§26.5).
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

    /// Note a register's boot; whether `worker` now looks cloned: two boots
    /// taking turns within `CLONE_WINDOW` (A, then B, then A again). A
    /// single restart (A, then B) never is (Proto-S8).
    fn note_boot(&self, worker: WorkerId, enrollment: EnrollmentGen, boot: BootId) -> bool {
        let now = self.now();
        let window = CLONE_WINDOW.as_millis() as u64;
        let mut boots = lock(&self.0.boots);
        let seen = boots.entry((worker, enrollment)).or_default();
        seen.retain(|(_, t)| now.saturating_sub(*t) < window);
        let cloned = seen.iter().any(|(b, _)| *b == boot) && seen.last().is_some_and(|(b, _)| *b != boot);
        seen.push((boot, now));
        if cloned {
            lock(&self.0.cloned).insert(worker);
        }
        cloned || lock(&self.0.cloned).contains(&worker)
    }

    /// Whether `worker` was found cloned (and not revoked since).
    fn is_cloned(&self, worker: WorkerId) -> bool {
        lock(&self.0.cloned).contains(&worker)
    }

    /// Whether `session` is the one `worker` registered with on this boot of
    /// the control plane. A restart ends every session: what this control
    /// plane keeps in memory for one (held events, the last inventory, its
    /// health) went with the boot, so the worker registers again, its
    /// inventory in full (M2-A r4).
    fn knows(&self, worker: WorkerId, session: SessionId) -> bool {
        lock(&self.0.sessions).get(&worker) == Some(&session)
    }

    /// The session `worker` registered with on this boot, if it did.
    pub fn session_of(&self, worker: WorkerId) -> Option<SessionId> {
        lock(&self.0.sessions).get(&worker).copied()
    }

    /// Whether `worker` registered with this control plane this boot (M2-D:
    /// live input goes only to a worker that's linked now).
    pub fn registered(&self, worker: WorkerId) -> bool {
        lock(&self.0.sessions).contains_key(&worker)
    }

    /// An owner revoked `worker`: whatever was found of it is forgotten.
    pub fn forget(&self, worker: WorkerId) {
        lock(&self.0.sessions).remove(&worker);
        lock(&self.0.cloned).remove(&worker);
        lock(&self.0.boots).retain(|(w, _), _| *w != worker);
        lock(&self.0.seen).remove(&worker);
        lock(&self.0.facts).remove(&worker);
    }

    /// `worker` rotated its key (§19.4): its session is over, and so is
    /// what the views showed of its link, until its new enrollment
    /// registers. A clone found stays found: rotation isn't its remedy
    /// (M3r1-S10).
    pub fn rotated(&self, worker: WorkerId) {
        lock(&self.0.sessions).remove(&worker);
        if let Some(f) = lock(&self.0.facts).get_mut(&worker) {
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
    /// answered at once (S4). Returns this one's generation and its waker.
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
    fn new_session(&self, worker: WorkerId, session: SessionId) {
        lock(&self.0.sessions).insert(worker, session);
        let principal = cs::worker_principal(worker);
        let principal = principal.as_str();
        let gone = lock(&self.0.waiters).remove(principal);
        if let Some(w) = gone {
            w.notify.notify_waiters();
        }
        lock(&self.0.held).retain(|(p, _), _| p != principal);
    }

    /// Record a request arrival (Register or Exchange) from `w`: updates
    /// row 2's staleness clock and bumps `exchange_seq` for V18.
    pub(crate) fn seen_now(&self, w: WorkerId) {
        let now = self.now();
        lock(&self.0.last).insert(w, now);
        *lock(&self.0.exchange_seq).entry(w).or_insert(0) += 1;
    }

    /// Record an exchange reply leaving the hub for `w`: refreshes row 2's
    /// staleness clock without bumping V18's request-arrival `exchange_seq`,
    /// so waking a held poll on a dark connection never hides an unacked Offer.
    fn reply_sent(&self, w: WorkerId) {
        let now = self.now();
        lock(&self.0.last).insert(w, now);
    }

    /// This control plane's boot timestamp (`mono_ms` on the hub's clock, M3r1-S9 / V18).
    pub fn boot_ms(&self) -> u64 {
        self.0.boot
    }

    /// Monotonic count of exchange and register request arrivals from `w` this boot (V18).
    pub fn exchange_seq(&self, w: WorkerId) -> u64 {
        lock(&self.0.exchange_seq).get(&w).copied().unwrap_or(0)
    }

    /// How long since `w` last exchanged, on this control plane's clock
    /// (since this boot, for one not heard from since).
    pub fn since(&self, w: WorkerId) -> Duration {
        let at = lock(&self.0.last).get(&w).copied().unwrap_or(self.0.boot);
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
        let f = facts.entry(w).or_default();
        f.capacity = Some(inv.capacity.clone());
        for rt in &inv.runtimes {
            f.coverage.insert(rt.instance.clone(), rt.coverage.clone());
        }
        if let Some(l) = f.link.as_mut() {
            l.inventory_rev = inv.revision;
        }
    }

    /// The embedded worker registered: its capacity is its inventory's
    /// (§23.2). Its link isn't one (`link` stays none).
    pub fn embedded_registered(&self, w: WorkerId, r: &Register) {
        let mut facts = lock(&self.0.facts);
        let f = facts.entry(w).or_default();
        f.capacity = Some(r.inventory.capacity.clone());
        f.runtimes = r.capabilities.as_ref().map(|c| c.runtimes.clone());
        for rt in &r.inventory.runtimes {
            f.coverage.insert(rt.instance.clone(), rt.coverage.clone());
        }
    }

    /// `w`'s latest inventory, if it's fresh (within `stale_after`).
    pub fn fresh_inventory(&self, w: WorkerId) -> Option<Inventory> {
        let stale = u64::from(Tuning::default().stale_after_ms);
        let now = self.now();
        lock(&self.0.inventories).get(&w).filter(|(t, _)| now.saturating_sub(*t) < stale).map(|(_, i)| i.clone())
    }

    /// The grant revision to send `w` now (§19.2): its grant changed since
    /// the Welcome said `grant_welcomed`. None when it hasn't, or before
    /// its first Register this boot.
    pub(crate) fn grant_due(&self, w: WorkerId, revision: u64) -> bool {
        lock(&self.0.facts).get(&w).and_then(|f| f.grant_welcomed).is_some_and(|r| r != revision)
    }

    /// Whether a waiting exchange of `w`'s should answer now for a grant:
    /// one no reply carried yet.
    pub(crate) fn grant_unsent(&self, w: WorkerId, revision: u64) -> bool {
        lock(&self.0.facts).get(&w).is_some_and(|f| f.grant_welcomed.is_some_and(|r| r != revision) && f.grant_sent != Some(revision))
    }

    pub(crate) fn grant_went(&self, w: WorkerId, revision: u64, welcome: bool) {
        let mut facts = lock(&self.0.facts);
        let f = facts.entry(w).or_default();
        if welcome {
            f.grant_welcomed = Some(revision);
        }
        f.grant_sent = Some(revision);
    }

    /// The counts a link's view shows: its pending commands as of its last
    /// exchange, and its stopped streams when they were read again.
    fn counted(&self, w: WorkerId, pending: u32, stopped: Option<u32>) {
        let now = self.now();
        if let Some(l) = lock(&self.0.facts).get_mut(&w).and_then(|f| f.link.as_mut()) {
            l.commands_pending = pending;
            if let Some(n) = stopped {
                l.streams_stopped = n;
                l.stopped_at = now;
            }
        }
    }

    /// Whether `w`'s stopped streams are due a read: at most every
    /// `STOPPED_EVERY` on an exchange, not on every one (review r1 N4).
    fn stopped_due(&self, w: WorkerId) -> bool {
        let now = self.now();
        lock(&self.0.facts).get(&w).and_then(|f| f.link.as_ref()).is_some_and(|l| now.saturating_sub(l.stopped_at) >= STOPPED_EVERY.as_millis() as u64)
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
    /// `HOLD_WORKER_MAX` events and `HOLD_WORKER_BYTES` per worker (Sec-3),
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

/// The link's facts the views show (§23.2, r2-N6): from this control
/// plane's memory of each worker's Register and exchanges, this boot.
impl LinkSource for Links {
    fn capacity(&self, w: WorkerId) -> Option<CapacityNow> {
        lock(&self.0.facts).get(&w).and_then(|f| f.capacity.clone())
    }

    fn link(&self, w: WorkerId) -> Option<LinkView> {
        let l = lock(&self.0.facts).get(&w).and_then(|f| f.link.clone())?;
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

    /// Each runtime its last Register named, with the coverage its newest
    /// inventory reported for that instance (one it hasn't reported on:
    /// failed, saying so).
    fn runtimes(&self, w: WorkerId) -> Option<Vec<RuntimeSeen>> {
        let facts = lock(&self.0.facts);
        let f = facts.get(&w)?;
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

/// How often an exchange reads a worker's stopped streams again (review r1 N4).
pub const STOPPED_EVERY: Duration = Duration::from_secs(10);

/// What a worker's link view counts, read under the lock at its Register:
/// its commands not acknowledged (only those the worker's negotiated features
/// cover, V19), and its streams a conflict stopped.
fn link_counts(c: &rusqlite::Connection, w: WorkerId) -> Result<(u32, u32)> {
    let principal = cs::worker_principal(w);
    let features = cs::principal_features(c, &principal)?;
    let pending = cs::outbox_pending(c, &principal)?.into_iter().filter(|cmd| cmd.body.feature().is_none_or(|f| features.contains(f))).count();
    Ok((pending.min(u32::MAX as usize) as u32, stopped_streams(c, w)?))
}

/// The streams a conflict stopped on `w`: their markers in `exec_events`
/// (a scan of its events, so not on every exchange: `stopped_due`).
fn stopped_streams(c: &rusqlite::Connection, w: WorkerId) -> Result<u32> {
    let n: i64 = c.query_row("SELECT COUNT(*) FROM exec_events WHERE principal = ?1 AND stream LIKE '%!conflict'", [cs::worker_principal(w)], |r| r.get(0))?;
    Ok(n.clamp(0, u32::MAX as i64) as u32)
}

/// §20.1: a refused register waits `500 + 250 × min(6, refused)` ms, where
/// `refused` is how many were refused in the second before it, plus
/// `jitter` (0 to 500 ms).
pub fn register_wait(refused: u64, jitter: u64) -> u64 {
    500 + 250 * refused.min(6) + jitter
}

// ---- routes -----------------------------------------------------------------------------

pub fn routes(shared: Shared) -> Router<Shared> {
    let tuning = Tuning::default();
    // The signed routes: their headers checked before any body is read (Sec-7).
    let signed = Router::new()
        .route("/worker/v1/register", post(register_route).layer(DefaultBodyLimit::max(tuning.max_body_bytes as usize)))
        .route("/worker/v1/exchange", post(exchange_route).layer(DefaultBodyLimit::max(tuning.max_body_bytes as usize)))
        .route("/worker/v1/blobs/{digest}", get(blob_get).put(blob_put).layer(DefaultBodyLimit::max(crate::artifacts::MAX)))
        .route("/worker/v1/blobs/{digest}/chunks/{index}", axum::routing::put(blob_put_chunk).layer(DefaultBodyLimit::max(crate::artifacts::MAX)))
        .route("/worker/v1/tokens/claim", post(tokens_claim_route).layer(DefaultBodyLimit::max(4096)))
        .route_layer(axum::middleware::from_fn_with_state(shared.clone(), pre_check))
        // Outside the check: its refusals are signed too (V14e).
        .route_layer(axum::middleware::from_fn_with_state(shared.clone(), sign_refusals));
    // A rotation's Enroll carries its old key's signing headers, so its
    // refusal is signed and bound to it: what tells the worker it never
    // committed (§19.4, r2-call5). A first enrollment's carries none, and
    // nothing changes for it.
    let enroll = post(enroll_route).route_layer(axum::middleware::from_fn_with_state(shared, sign_refusals));
    Router::new().route("/worker/v1/enroll", enroll).merge(signed).route_layer(axum::middleware::from_fn(slow_client))
}

/// Whether `path` is one of the worker transport's routes, exactly
/// (`/worker/v1/blobs/{digest}` with one segment): what the tailnet
/// listener and the site check let through unchecked (M2-A r1).
pub fn is_route(path: &str) -> bool {
    match path {
        "/worker/v1/enroll" | "/worker/v1/register" | "/worker/v1/exchange" | "/worker/v1/tokens/claim" => true,
        p => {
            let Some(rest) = p.strip_prefix("/worker/v1/blobs/") else { return false };
            if Digest::parse(rest).is_ok() {
                return true;
            }
            // `/worker/v1/blobs/{digest}/chunks/{i}` (§26.5)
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

/// A JSON body, signed for `session` with the control key: `x-wh-control-sig` (S4).
fn signed(status: StatusCode, key: &Key, control: ControlId, session: SessionId, body: Vec<u8>) -> Response {
    let sig = enroll::sign_lines(key, &wire::exchange_reply_lines(control, session, &body));
    let mut res = (status, [(header::CONTENT_TYPE, "application/json")], body).into_response();
    if let Ok(v) = HeaderValue::from_str(&sig) {
        res.headers_mut().insert("x-wh-control-sig", v);
    }
    res
}

/// `POST /worker/v1/tokens/claim {activation, generation, hash}` (§10.1,
/// §10.7 step 1, V15): the hash of the secret the worker minted, kept for
/// that binding and generation (`control::agent_api::claim`); the same
/// hash again is the same token, renewed, and another is 410 `gone`. Its
/// reply is signed as an exchange's is, for the session the worker
/// registered with on this boot.
async fn tokens_claim_route(State(shared): State<Shared>, Extension(who): Extension<Authed>, Extension(named): Extension<BodyHash>, body: Bytes) -> Response {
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

/// A used, expired or unknown code: 403, with nothing more said (§10.3).
fn forbidden() -> Response {
    error(api_error(ErrorCode::Forbidden, "This code can't enroll a worker."))
}

// ---- register (§10.4) -------------------------------------------------------------------

async fn register_route(State(shared): State<Shared>, Extension(who): Extension<Authed>, Extension(named): Extension<BodyHash>, body: Bytes) -> Response {
    if let Err(r) = body_ok(&named, &body) {
        return r;
    }
    let links = shared.lock().workers.clone();
    // At most 8 at once, once authenticated; the ninth waits, with jitter (§10.4).
    let Ok(_permit) = links.0.registers.clone().try_acquire_owned() else {
        // §20.1: the wait grows with the refusals in the last second, since
        // a `try_acquire` has no queue to measure (M3r1-S18).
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
    {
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
            // V14a: the reply is signed over its exact bytes, as an exchange's is.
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

/// Negotiate the minor version (§10.4): `min(theirs.max, ours.max)` if it's
/// at least `max(theirs.min, ours.min)`.
pub fn negotiate(v: u16, theirs: (u16, u16)) -> Option<u16> {
    if v != wire::PROTOCOL_MAJOR {
        return None;
    }
    let ours = (0, wire::PROTOCOL_MINOR);
    let minor = theirs.1.min(ours.1);
    (minor >= theirs.0.max(ours.0)).then_some(minor)
}

/// Negotiate features for `principal` at protocol `minor` (§10.4, V19):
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

/// §10.4 under the hub lock, in one transaction: negotiation, the new
/// session, the Rex installations, the verdicts, the acks; then the
/// signed Welcome.
pub fn register(shared: &Shared, who: &Authed, r: Register) -> std::result::Result<Welcome, Deny> {
    let principal = r.principal;
    if principal != who.principal() {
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
    let caps = r.capabilities.as_ref().map(serde_json::to_string).transpose().map_err(|e| Deny::from(unavailable("a register", &e.into())))?;
    let mut core = shared.lock();
    let key = enroll::control_key(&mut core).map_err(|e| Deny::from(unavailable("the control key", &e)))?;
    let links = core.workers.clone();
    // Proto-S8: two boots taking turns as this worker are a clone: it's
    // quarantined, its attempts inspected, and both are refused.
    if links.note_boot(who.worker, who.enrollment, r.boot) {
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
    let res = core.commit(&[Who::Hub, Who::Owner], |tx, s| {
        let c = tx.conn();
        let w = who.worker;
        let (state, enrollment, old_boot, grant): (String, i64, Option<String>, String) =
            c.query_row("SELECT state, enrollment, boot_id, grant_json FROM exec_workers WHERE worker_id = ?1", [w.hex()], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?, x.get(3)?)))?;
        if state == "revoked" {
            return Ok(Err(final_401("This worker was revoked here.", REVOKED)));
        }
        if enrollment != i64::from(who.enrollment) {
            return Ok(Err(final_401("This worker enrolled again elsewhere: this enrollment is over.", NOT_ENROLLED)));
        }
        // Its observation is current from its Register on, and its minor and
        // negotiated features (§18.12, V19) are written on each Register
        // (keeping the prior features when `capabilities` is None).
        let worker_principal = cs::worker_principal(w);
        let features = negotiated_features(c, &worker_principal, r.capabilities.as_ref(), minor)?;
        let features_json = serde_json::to_string(&features)?;
        c.execute(
            "UPDATE exec_workers SET connection = connection + 1, session_id = ?2, boot_id = ?3, capabilities = COALESCE(?4, capabilities), inventory_rev = ?5,
               commands_acked = ?6, last_seen_at = ?7, updated_at = ?7, obs_quality = 'current', minor = ?8, features = ?9 WHERE worker_id = ?1",
            params![w.hex(), session.hex(), r.boot.hex(), caps, r.inventory.revision as i64, r.cursors.commands_acked as i64, at, i64::from(minor), features_json],
        )?;
        let connection: i64 = c.query_row("SELECT connection FROM exec_workers WHERE worker_id = ?1", [w.hex()], |x| x.get(0))?;
        // One driver per Rex (I06): a Rex another live worker drives is a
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
        // V19: rewrite any pending command whose feature is no longer
        // negotiated in place as a minor-0 no-op ReleaseOffer so cmd_seq never
        // leaves an unackable hole; replay previously superseded commands whose
        // feature is negotiated again; revive step-2 parked lineages on this home.
        cs::supersede_unsupported_outbox(c, &cs::worker_principal(w), &features)?;
        super::lineages::on_worker_registered(c, w, &at)?;
        requeue_superseded(c, &cs::worker_principal(w), w, &features, &at)?;
        let mut acks = Vec::new();
        for sc in &r.cursors.written {
            let committed: Option<i64> =
                c.query_row("SELECT committed FROM exec_cursors WHERE principal = ?1 AND stream = ?2", params![tag, admit::stream_key(&sc.stream)], |x| x.get(0)).optional()?;
            if let Some(seq) = committed {
                acks.push(StreamCursor { stream: sc.stream.clone(), seq: seq as u64 });
            }
        }
        let resume = verdicts(tx, s, w, &r, quarantined, &at)?;
        let new_boot = old_boot.is_some_and(|b| b != r.boot.hex());
        if new_boot {
            void_unused(tx, s, w, &r)?;
        }
        let grant: Option<crate::execution::worker::Grant> = serde_json::from_str(&grant).ok();
        let counts = link_counts(tx.conn(), w)?;
        Ok(Ok((connection as u64, acks, resume, grant, counts, features)))
    });
    let (connection, acks, resume, grant, (pending, stopped), features) = match res {
        Ok((Ok(x), _)) => x,
        Ok((Err(e), _)) => return Err(e),
        Err(e) => return Err(unavailable("a register", &e).into()),
    };
    core.runs.outbox.notify_waiters();
    core.runs.wake();
    apply_inventory_live(&mut core, who.worker, &r.inventory);
    core.live_changed();
    // The host follower looks again: the Rex this worker drives is its
    // worker's, never followed here as a basic host (§11; M2-B r1, S2).
    core.link.foreign_changed.notify_one();
    drop(core);
    links.new_session(who.worker, session);
    links.seen_now(who.worker);
    lock(&links.0.unreachable).remove(&who.worker);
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
        let f = facts.entry(who.worker).or_default();
        f.link = Some(link);
        f.runtimes = r.capabilities.as_ref().map(|c| c.runtimes.clone());
        // The Welcome carries the grant: replies carry it again only once it changes (§19.2).
        f.grant_welcomed = grant.as_ref().map(|g| g.revision);
        f.grant_sent = f.grant_welcomed;
    }
    links.took_inventory(who.worker, &r.inventory);
    let mut w = Welcome {
        header: Header { v: wire::PROTOCOL_MAJOR, minor, control: who.control, authority: who.authority, principal, session, connection, boot: r.boot },
        features,
        grant,
        tuning: Tuning::default(),
        acks,
        resume,
        signature: None,
    };
    w.signature = Some(enroll::sign_lines(&key, &w.signed_lines()));
    say!("workers: {} ({}) registered: connection {connection}, boot {}", who.label, who.worker.short(), r.boot.short());
    Ok(w)
}

/// V19: replay commands superseded during a previous feature downgrade once the
/// worker registers with the required feature again, and clear stale ones.
pub(crate) fn requeue_superseded(c: &rusqlite::Connection, principal: &str, worker: WorkerId, features: &BTreeSet<String>, at: &str) -> Result<usize> {
    let rows = cs::outbox_superseded(c, principal, cs::SUPERSEDED_FEATURE)?;
    let mut replayed = 0usize;
    for row in rows {
        let wc = row.original;
        if let Some(feat) = wc.body.feature()
            && !features.contains(feat)
        {
            continue;
        }
        let still_live = |a: AttemptRef| -> Result<bool> { Ok(cs::attempt(c, a)?.is_some_and(|x| x.worker_id == Some(worker) && x.phase != AttemptPhase::Ended)) };
        let mut push = |lane: crate::execution::wire::Lane, attempt: Option<AttemptRef>, rev: Option<u64>, body: Command| -> Result<()> {
            match cs::outbox_push(c, principal, lane, attempt, rev, body, at) {
                Ok(_) => {
                    replayed += 1;
                    Ok(())
                }
                Err(cs::OutboxError::UnsupportedFeature { .. }) => Ok(()),
                Err(cs::OutboxError::Db(e)) => Err(e),
            }
        };
        match wc.body {
            Command::ReleaseLineage(rl) => {
                push(crate::execution::wire::Lane::Control, None, None, Command::ReleaseLineage(rl))?;
            }
            Command::Finish(f) => {
                if still_live(f.attempt)? {
                    push(crate::execution::wire::Lane::Control, Some(f.attempt), wc.expected_revision, Command::Finish(f))?;
                }
            }
            Command::Refresh(rf) => {
                if still_live(rf.attempt)? {
                    push(crate::execution::wire::Lane::Control, Some(rf.attempt), wc.expected_revision, Command::Refresh(rf))?;
                }
            }
            Command::Prepare(p) => {
                let reserved = cs::attempt(c, p.attempt)?.is_some_and(|x| x.worker_id == Some(worker) && x.phase == AttemptPhase::Reserved);
                if reserved {
                    push(crate::execution::wire::Lane::Run, Some(p.attempt), wc.expected_revision, Command::Prepare(p))?;
                }
            }
            Command::Activate(act) => {
                let not_done = c
                    .query_row("SELECT state FROM exec_activations WHERE activation_id = ?1", [act.activation.hex()], |r| r.get::<_, String>(0))
                    .optional()?
                    .is_none_or(|s| s == "issued");
                if still_live(act.attempt)? && not_done {
                    push(crate::execution::wire::Lane::Control, Some(act.attempt), wc.expected_revision, Command::Activate(act))?;
                }
            }
            Command::RunChecks(rc) => {
                let live_gen = super::lineages::get(c, &rc.lineage)?
                    .is_some_and(|l| l.state == crate::execution::views::LineageState::Live && l.worker_id == Some(worker) && l.generation == rc.generation);
                if live_gen {
                    push(crate::execution::wire::Lane::Control, None, None, Command::RunChecks(rc))?;
                }
            }
            _ => {}
        }
        cs::clear_superseded_outbox(c, principal, row.cmd_seq)?;
    }
    Ok(replayed)
}

/// Queue `Inspect {attempt}` for `worker` unless one is pending for it
/// already: one at a time per attempt (M2-A r1).
pub fn inspect(c: &rusqlite::Connection, worker: WorkerId, attempt: AttemptRef, revision: u64, at: &str) -> Result<bool> {
    inspect_seq(c, worker, attempt, revision, at).map(|(_, new)| new)
}

/// `inspect`, with the `cmd_seq` of the Inspect pending for `attempt` (the
/// one already there, or the one queued now), and whether it's new: V8's
/// sweep counts a remote pass once the worker acknowledges it (Open 3).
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
/// pane) queued again, unless one is pending for it already (V13a).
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

/// One verdict per attempt in the worker's inventory (§10.4 step 2, §8.6):
/// - `stop` for one this control plane ended, canceled or superseded while
///   the worker had launched it (a launch, or its reservation Launched), or
///   doesn't know but the worker launched (M2-A r1, Proto-S1);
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
fn verdicts(tx: &mut crate::store::Tx<'_>, s: &mut crate::hub::Signer<'_>, w: WorkerId, r: &Register, quarantined: bool, at: &str) -> Result<Vec<ResumeVerdict>> {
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
                let live = launch.is_some_and(|l| {
                    r.inventory.runtimes.iter().flat_map(|rt| rt.panes.iter()).any(|p| p.binding == Some((l.binding, l.generation)) && p.correlation == Some(l.correlation))
                });
                c.execute(
                    "UPDATE exec_attempts SET obs_quality = 'current', obs_reason = NULL, obs_at = ?3 WHERE run_id = ?1 AND n = ?2",
                    params![attempt.run.hex(), attempt.n, at],
                )?;
                if run.desired == crate::execution::state::Desired::Cancel {
                    // V13a: a cancel is a standing order. The Cancel the run
                    // sent may have died with a revoke or an old enrollment
                    // (V14c): it's issued again, beside the Stop.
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
    // (past Reserved: it had them) is inspected.
    if full {
        let rows: Vec<(String, u32, i64)> = {
            let c = tx.conn();
            let mut st = c.prepare("SELECT run_id, n, revision FROM exec_attempts WHERE worker_id = ?1 AND phase NOT IN ('ended', 'offered')")?;
            st.query_map([w.hex()], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)))?.collect::<rusqlite::Result<_>>()?
        };
        for (run, n, rev) in rows {
            let a = AttemptRef { run: crate::execution::ids::RunId::parse(&run).map_err(|e| anyhow!("{e}"))?, n };
            if !held.contains(&a) {
                inspect(tx.conn(), w, a, rev as u64, at)?;
            }
        }
    }
    Ok(out)
}

/// A new boot voids the offers its old boot took and lost (A3): an
/// attempt Offered, Reserved or Preparing on this worker whose Offer it
/// acknowledged, that its inventory doesn't hold now. One whose Offer
/// hasn't reached it yet goes on to this boot.
fn void_unused(tx: &mut crate::store::Tx<'_>, s: &mut crate::hub::Signer<'_>, w: WorkerId, r: &Register) -> Result<()> {
    let held: BTreeSet<AttemptRef> = r.inventory.reservations.iter().map(|x| x.attempt).chain(r.inventory.launches.iter().map(|x| x.attempt)).collect();
    let rows: Vec<(String, u32)> = {
        let c = tx.conn();
        let mut st = c.prepare(
            "SELECT a.run_id, a.n FROM exec_attempts a WHERE a.worker_id = ?1 AND a.phase IN ('offered', 'reserved', 'preparing')
               AND EXISTS (SELECT 1 FROM exec_outbox o WHERE o.run_id = a.run_id AND o.n = a.n AND o.principal = ?2 AND o.state = 'acked' AND o.body LIKE '%\"type\":\"offer\"%')",
        )?;
        st.query_map(params![w.hex(), cs::worker_principal(w)], |x| Ok((x.get(0)?, x.get(1)?)))?.collect::<rusqlite::Result<_>>()?
    };
    for (run, n) in rows {
        let me = AttemptRef { run: crate::execution::ids::RunId::parse(&run).map_err(|e| anyhow!("{e}"))?, n };
        if held.contains(&me) {
            continue;
        }
        let (Some(run), Some(a)) = (cs::run(tx.conn(), me.run)?, cs::attempt(tx.conn(), me)?) else { continue };
        if let Ok(step) = tr::step(&a.attempt(), &Event::NewBoot, Actor::Observer) {
            admit::apply(tx, s, &run, &a, step, Effects { end: Some(End { retryable: true, ..End::new(Outcome::NotStarted, ReasonCode::NewBoot) }), ..Default::default() })?;
        }
    }
    Ok(())
}

// ---- exchange (§10.5, §10.8) ------------------------------------------------------------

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
        return Err(unauthenticated("The exchange's header isn't this worker's, at this control plane and enrollment.").into());
    }
    if req.events.len() > tuning.max_events as usize {
        return Err(api_error(ErrorCode::Malformed, format!("An exchange carries at most {} events.", tuning.max_events)).into());
    }
    if req.events.iter().any(|e| e.bytes.len() > tuning.max_event_bytes as usize) {
        return Err(api_error(ErrorCode::Malformed, format!("An event is at most {} bytes.", tuning.max_event_bytes)).into());
    }
    let principal = cs::worker_principal(who.worker);
    let (key, links) = {
        let mut core = shared.lock();
        (enroll::control_key(&mut core).map_err(|e| Deny::from(unavailable("the control key", &e)))?, core.workers.clone())
    };
    if links.is_cloned(who.worker) {
        return Err(api_error(ErrorCode::DuplicateWorker, format!("Two machines register as {}: it's quarantined until an owner revokes it.", who.label)).into());
    }
    let (ticket, notify) = links.begin(&principal, h.session);
    links.seen_now(who.worker);
    let had_events = !req.events.is_empty();
    // Proto-S7: the session's check, under the same lock as its admission.
    let (acks, need, snapshot_wanted) = match take(shared, &links, who, &principal, &req) {
        Ok(Some(x)) => x,
        // An older session's exchanges are refused from its successor's Register on (§10.4).
        Ok(None) => return Err(unauthenticated("This session is over: the worker registers again.").into()),
        Err(e) => return Err(unavailable("an exchange", &e).into()),
    };
    let wait = Duration::from_millis(u64::from(req.wait_ms.min(tuning.max_wait_ms)));
    let deadline = tokio::time::Instant::now() + wait;
    let outbox = shared.lock().runs.outbox.clone();
    let mut grant: Option<crate::execution::worker::Grant>;
    let commands = loop {
        let woken = outbox.notified();
        let poked = notify.notified();
        let (commands, gone, revoked) = {
            let core = shared.lock();
            let c = core.store.conn();
            // V19: exchange never filters exec_outbox; feature gating happens at
            // outbox_push and via Register's in-place ReleaseOffer rewrite.
            let pending = cs::outbox_pending(c, &principal).map_err(|e| Deny::from(unavailable("reading commands", &e)))?;
            let pending_count = pending.len().min(u32::MAX as usize) as u32;
            let st: Option<(Option<String>, String, String)> = c
                .query_row("SELECT session_id, state, grant_json FROM exec_workers WHERE worker_id = ?1", [who.worker.hex()], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)))
                .optional()
                .map_err(|e| Deny::from(unavailable("reading a worker", &e.into())))?;
            grant = st.as_ref().and_then(|(_, _, g)| serde_json::from_str(g).ok());
            // The pending count is the list just read; the stopped streams
            // are read again at most every STOPPED_EVERY (review r1 N4).
            let stopped = if links.stopped_due(who.worker) { stopped_streams(c, who.worker).ok() } else { None };
            links.counted(who.worker, pending_count, stopped);
            let revoked = st.as_ref().is_some_and(|(_, state, _)| state == "revoked");
            let gone = st.is_none_or(|(s, state, _)| state == "revoked" || s.as_deref() != Some(h.session.hex().as_str()));
            (pending, gone, revoked)
        };
        // Revoked as it waits: answered 200, signed, with the Revoke that
        // `enroll::command` queued, as §10.6 says (V14f); what comes after
        // is the signed final 401 (V14e).
        if revoked {
            let revoke: Vec<WireCommand> = commands.into_iter().filter(|c| matches!(c.body, Command::Revoke(_))).collect();
            if revoke.is_empty() {
                return Err(final_401("This worker was revoked here.", REVOKED));
            }
            break revoke;
        }
        // Woken for a session that's over: 401, with no command (Proto-S7).
        if gone {
            return Err(unauthenticated("This session is over: the worker registers again.").into());
        }
        let superseded = !links.current(&principal, ticket);
        // A grant no reply carried yet answers now: the worker judges its
        // next Offer by it (§19.2).
        let granted = grant.as_ref().is_some_and(|g| links.grant_unsent(who.worker, g.revision));
        if !commands.is_empty() || had_events || superseded || granted || tokio::time::Instant::now() >= deadline {
            // A superseded exchange is answered empty but for acks (S4).
            break if superseded { Vec::new() } else { commands };
        }
        tokio::select! {
            _ = woken => {}
            _ = poked => {}
            _ = tokio::time::sleep_until(deadline) => {}
        }
    };
    links.reply_sent(who.worker);
    // §19.2: from the first reply after the grant changed until the next
    // Register, every reply carries it; the worker applies it before the
    // reply's commands.
    let grant = grant.filter(|g| links.grant_due(who.worker, g.revision));
    if let Some(g) = &grant {
        links.grant_went(who.worker, g.revision, false);
    }
    let reply = ExchangeResponse { header: req.header.clone(), acks, commands: fill(commands, &tuning), need, snapshot_wanted, grant };
    let bytes = serde_json::to_vec(&reply).map_err(|e| Deny::from(unavailable("an exchange's reply", &e.into())))?;
    Ok((key, who.control, h.session, bytes))
}

/// Feed `worker`'s inventory (`PaneSeen.state` and `PaneSeen.prompt`) into
/// `control::live`, and notify clients: a `docket` event whenever a prompt
/// appears, changes or clears, and `live_changed` for any state move.
fn apply_inventory_live(core: &mut crate::hub::Core, worker: WorkerId, inv: &Inventory) {
    match core.live.apply_inventory(core.store.conn(), worker, inv) {
        Ok(moved) => {
            let mut live_dockets = moved.state_dockets;
            for d in &moved.prompt_dockets {
                if !live_dockets.contains(d) {
                    live_dockets.push(d.clone());
                }
            }
            if !live_dockets.is_empty() {
                core.live_changed_for(&live_dockets);
            }
            for d in moved.prompt_dockets {
                let _ = core.events.send(json!({ "type": "docket", "docket": d }));
            }
        }
        Err(e) => say!("workers: applying live pane inventory for {}: {e:#}", worker.short()),
    }
}

/// What an exchange brings, under the hub lock in one commit: commands
/// acknowledged, events admitted with what's held, the inventory. Returns
/// the acks, the holes to fill, and whether a snapshot is wanted.
fn take(shared: &Shared, links: &Links, who: &Authed, principal: &str, req: &ExchangeRequest) -> Result<Taken> {
    let mut core = shared.lock();
    let at = crate::time::now_ms();
    let w = who.worker;
    // The session, its connection and the worker's state, read under the
    // lock its admission holds: no Register or revoke lands in between.
    let now: Option<(Option<String>, i64, String)> = core
        .store
        .conn()
        .query_row("SELECT session_id, connection, state FROM exec_workers WHERE worker_id = ?1", [w.hex()], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)))
        .optional()?;
    let h = &req.header;
    if !links.knows(w, h.session) {
        return Ok(None);
    }
    if !now.is_some_and(|(s, conn, state)| s.as_deref() == Some(h.session.hex().as_str()) && conn as u64 == h.connection && state != "revoked") {
        return Ok(None);
    }
    let (inv_rev, reconnected_dockets): (i64, Vec<String>) = core.store.write(|tx| {
        let c = tx.conn();
        cs::ack_commands(c, principal, req.ack_commands)?;
        c.execute("UPDATE exec_workers SET last_seen_at = ?2, commands_acked = MAX(commands_acked, ?3) WHERE worker_id = ?1", params![w.hex(), at, req.ack_commands as i64])?;
        let dockets: Vec<String> = {
            let mut st = c.prepare("SELECT DISTINCT r.docket FROM exec_attempts a JOIN exec_runs r ON r.run_id = a.run_id WHERE a.worker_id = ?1 AND a.phase <> 'ended' AND a.obs_quality = 'unreachable'")?;
            st.query_map([w.hex()], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
        };
        // Seen again: its attempts are current (§10.8's freshness), and so
        // is the worker, written only on the transition (§18.12).
        c.execute(
            "UPDATE exec_attempts SET obs_quality = 'current', obs_reason = NULL, obs_at = ?2 WHERE worker_id = ?1 AND phase <> 'ended' AND obs_quality = 'unreachable'",
            params![w.hex(), at],
        )?;
        c.execute("UPDATE exec_workers SET obs_quality = 'current', updated_at = ?2 WHERE worker_id = ?1 AND obs_quality <> 'current'", params![w.hex(), at])?;
        Ok((c.query_row("SELECT inventory_rev FROM exec_workers WHERE worker_id = ?1", [w.hex()], |x| x.get(0))?, dockets))
    })?;
    if !reconnected_dockets.is_empty() {
        core.live_changed_for(&reconnected_dockets);
        for d in &reconnected_dockets {
            let _ = core.events.send(json!({ "type": "docket", "docket": d }));
        }
    }
    lock(&links.0.unreachable).remove(&w);
    // The inventory: a snapshot, or a delta on the last revision taken (§10.4 step 4).
    let mut snapshot_wanted = false;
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
            }
        }
    }
    // Its live attempts are current as of now while its last complete
    // inventory is fresh: the worker reconciles its own panes each tick and
    // says what changed, so a quiet exchange is "nothing changed". Past
    // `stale_after` with none, they age to unknown in the API's view, as an
    // embedded one does once the tracker's read is old (M1-D1 r3a).
    let stale = u64::from(Tuning::default().stale_after_ms);
    if links.healthy_at(w).is_some_and(|t| links.now().saturating_sub(t) < stale) {
        core.store.write(|tx| {
            tx.conn().execute("UPDATE exec_attempts SET obs_at = ?2 WHERE worker_id = ?1 AND phase <> 'ended' AND obs_quality = 'current'", params![w.hex(), at])?;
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
    // never sending it forever (M2-A r2, N1).
    for (stream, seq) in &b.dropped {
        match b.acks.iter_mut().find(|a| &a.stream == stream) {
            Some(a) => a.seq = a.seq.max(*seq),
            None => b.acks.push(StreamCursor { stream: stream.clone(), seq: *seq }),
        }
    }
    // What came past a hole waits for it, at most 64 per stream (and the
    // worker's bounds); only its own live attempts' events, or its
    // principal stream's, are held (Sec-3). The stream's cursor is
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
            core.runs.changed(attempt.run);
        }
    }
    if let Err(e) = super::dispatch::drive(&mut core) {
        say!("runs: driving after {}'s events: {e:#}", who.label);
    }
    core.runs.wake();
    core.live_changed();
    Ok(Some((b.acks, b.need, snapshot_wanted)))
}

/// The commands a reply carries (§10.8): lane order, control first, each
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
        // attempt's commands never go out of order (M2-A r1).
        if !control && (full.contains(&c.lane) || used + size > budget || out.len() >= t.max_events as usize) {
            full.push(c.lane);
            continue;
        }
        used += size;
        out.push(c);
    }
    out
}

// ---- blobs (§10.1, §26.5) ---------------------------------------------------------------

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

/// Whether `d` is authorized for `worker` to GET for `attempt` (§26.5):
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
/// hub lock (§26.5, r1-SF4).
async fn blob_get(
    State(shared): State<Shared>,
    Extension(who): Extension<Authed>,
    Extension(named): Extension<BodyHash>,
    headers: HeaderMap,
    Path(digest): Path<String>,
    Query(q): Query<BlobGetQuery>,
) -> Response {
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

/// Target authorized for a blob PUT (§26.5).
enum PutTarget {
    Attempt(AttemptRef),
    Lineage { lineage: String, generation: u32, head: String },
}

/// Check PUT authorization (§26.5): live attempt, ended within `blob_grace`,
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
    // Grace window after end (§26.5, `execution.blob_grace`, default 10 min).
    if within_blob_grace(core, &row) {
        return Ok(PutTarget::Attempt(a));
    }
    // Lineage's current home finishing upload of its latest checkpoint: no time limit (§26.5).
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
/// bytes hash to the digest, within quota and grace window (§26.5); at most 25 MiB.
async fn blob_put(
    State(shared): State<Shared>,
    Extension(who): Extension<Authed>,
    Extension(named): Extension<BodyHash>,
    Path(digest): Path<String>,
    Query(q): Query<BlobPutQuery>,
    body: Bytes,
) -> Response {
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
/// stream-hashed + assembled off the hub lock on the last chunk (§26.5, r1-SF4, r1-SF5, r2-Nit).
async fn blob_put_chunk(
    State(shared): State<Shared>,
    Extension(who): Extension<Authed>,
    Extension(named): Extension<BodyHash>,
    Path((digest, index)): Path<(String, u32)>,
    Query(q): Query<BlobPutQuery>,
    body: Bytes,
) -> Response {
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
        // Charge attempt/lineage quota per chunk (r1-SF5).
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

    // Step 2: write this chunk to disk off the hub lock (r2-Nit).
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
    // then read into a single buffer off the hub lock (r1-SF4, r2-Nit).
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

// ---- freshness (§10.8) ------------------------------------------------------------------

/// The sweep, supervised in `serve`: a remote worker not heard from for
/// `stale_after` has its live attempts' observation made `unreachable`
/// (D2: a sleeping laptop stays in phase). Its next exchange makes them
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
    let hosts: Vec<WorkerId> = {
        let c = core.store.conn();
        let mut st = c.prepare("SELECT worker_id FROM exec_workers WHERE kind = 'host' AND state <> 'revoked'")?;
        st.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?.iter().filter_map(|w| WorkerId::parse(w).ok()).collect()
    };
    let mut out = Vec::new();
    for w in hosts {
        if links.since(w) < stale {
            continue;
        }
        out.push(w);
        if !lock(&links.0.unreachable).insert(w) {
            continue;
        }
        let at = crate::time::now_ms();
        let (n, dockets): (usize, Vec<String>) = core.store.write(|tx| {
            let c = tx.conn();
            let dockets: Vec<String> = {
                let mut st = c.prepare("SELECT DISTINCT r.docket FROM exec_attempts a JOIN exec_runs r ON r.run_id = a.run_id WHERE a.worker_id = ?1 AND a.phase <> 'ended'")?;
                st.query_map([w.hex()], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
            };
            c.execute("UPDATE exec_workers SET obs_quality = 'unreachable', updated_at = ?2 WHERE worker_id = ?1 AND obs_quality <> 'unreachable'", params![w.hex(), at])?;
            let n = c.execute(
                "UPDATE exec_attempts SET obs_quality = 'unreachable', obs_reason = 'unreachable', obs_at = ?2 WHERE worker_id = ?1 AND phase <> 'ended' AND obs_quality <> 'unreachable'",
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
    Ok(out)
}

/// A27's stop proof for a remote attempt's pane (M2-A r1, Proto-B2): only
/// its worker shows it gone. Its own `Stopped {process_gone}` or `Ended`
/// for the attempt, kept even when refused; or its fresh, complete
/// inventory with neither the binding's pane nor the attempt's launch.
/// Never this Mac's mirror.
///
/// The inventory's proof lives in this control plane's memory: it doesn't
/// survive a restart, so after one only the worker's events (or its next
/// full inventory) prove it. That's conservative: an absence is never
/// taken for longer than it was seen (M2-A r2, N9).
pub fn shown_gone_by_worker(core: &crate::hub::Core, a: &cs::AttemptRow, b: &cs::BindingRow) -> bool {
    let Some(w) = a.worker_id else { return false };
    let c = core.store.conn();
    let me = a.attempt_ref();
    // Only events it kept, whose bytes are JSON: a conflict's or a
    // refusal's row keeps none (N9).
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
