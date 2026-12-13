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
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use serde_json::json;
use sha2::Digest as _;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::accept::api_error;
use super::admit::{self, Effects, End};
use super::enroll::{self, Enroll, NotEnrolled, error};
use super::store as cs;
use crate::execution::codes::{ApiError, ErrorCode, Outcome, ReasonCode};
use crate::execution::ids::{AttemptRef, BootId, ControlId, Digest, EnrollmentGen, SessionId, WorkerId};
use crate::execution::state::AttemptPhase;
use crate::execution::transition::{self as tr, Actor, Event, Evidence};
use crate::execution::wire::{
    self, Command, Coverage, ExchangeRequest, ExchangeResponse, Header, Inventory, Lane, Principal, Register, ResumeVerdict, Stream, StreamCursor, Tuning, Verdict, Welcome,
    WireCommand, WireEvent,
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
/// What this control plane says it can do (§10.4's negotiation).
pub const FEATURES: [&str; 1] = ["activation.exec_gate"];

// ---- signed requests (§10.2) -----------------------------------------------------------

/// The bytes a worker's request signature covers: the domain, the control
/// ID, the worker, its enrollment, the method, the path and query, the
/// time (Unix ms) and the hex SHA-256 of the body, one a line.
pub fn request_lines(control: ControlId, worker: WorkerId, enrollment: EnrollmentGen, method: &str, path: &str, time_ms: i64, body: &[u8]) -> Vec<u8> {
    format!("{REQ_DOMAIN}\n{control}\n{worker}\n{enrollment}\n{}\n{path}\n{time_ms}\n{}", method.to_ascii_uppercase(), crate::record::hex::encode(&sha2::Sha256::digest(body)))
        .into_bytes()
}

/// The headers that sign a worker's request.
#[allow(clippy::too_many_arguments)]
pub fn sign_request(key: &Key, control: ControlId, worker: WorkerId, enrollment: EnrollmentGen, method: &str, path: &str, body: &[u8], now_ms: i64) -> [(&'static str, String); 3] {
    use base64::Engine;
    let sig = key.sign(&request_lines(control, worker, enrollment, method, path, now_ms, body));
    [("x-wh-worker", worker.hex()), ("x-wh-time", now_ms.to_string()), ("x-wh-sig", base64::engine::general_purpose::STANDARD.encode(sig))]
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

/// §10.2's host row: the key is the worker's enrolled one, at its current
/// enrollment, its state `active` or `draining` (or `quarantined`, which
/// still reports); the time within the window; never seen before. The
/// signature is checked off the hub lock, the row again under it.
pub fn authenticate(shared: &Shared, method: &Method, uri: &Uri, h: &HeaderMap, body: &[u8]) -> std::result::Result<Authed, ApiError> {
    let header = |k: &str| h.get(k).and_then(|v| v.to_str().ok());
    let (Some(worker), Some(time), Some(sig)) = (header("x-wh-worker"), header("x-wh-time"), header("x-wh-sig")) else {
        return Err(unauthenticated("A worker's request is signed (x-wh-worker, x-wh-time, x-wh-sig)."));
    };
    if worker.len() > 64 || time.len() > 20 || sig.len() > 128 {
        return Err(unauthenticated("Its signing headers are too long."));
    }
    let worker = WorkerId::parse(worker).map_err(|_| unauthenticated("x-wh-worker isn't a worker ID."))?;
    let t: i64 = time.parse().map_err(|_| unauthenticated("x-wh-time isn't a number."))?;
    let now = crate::fleet::link::now_ms();
    let off = t.checked_sub(now).ok_or_else(|| unauthenticated("x-wh-time isn't a time."))?;
    if off.unsigned_abs() > WINDOW_MS as u64 {
        let mut e = unauthenticated(Refusal::Skew(off).to_string());
        e.message = format!("This worker's clock is {} the control plane's: more than 5 minutes. Set its clock, then it connects again.", skew_words(off));
        // Not a revocation: the worker waits, then tries again.
        e.retry_after_ms = Some(60_000);
        return Err(e);
    }
    let path = uri.path_and_query().map(|p| p.as_str()).unwrap_or(uri.path()).to_string();
    let (r, control, authority, links) = {
        let core = shared.lock();
        let c = core.store.conn();
        let r = row(c, worker).map_err(|e| unavailable("reading a worker", &e))?;
        let control: Option<String> =
            c.query_row("SELECT v FROM meta WHERE k = ?1", [cs::META_CONTROL], |x| x.get(0)).optional().map_err(|e| unavailable("reading the control ID", &e.into()))?;
        let authority = cs::authority(c).map_err(|e| unavailable("reading the authority", &e))?;
        (r, control, authority, core.workers.clone())
    };
    let Some(r) = r.filter(|r| r.kind == "host" && matches!(r.state.as_str(), "active" | "draining" | "quarantined")) else {
        return Err(unauthenticated("This worker isn't enrolled here, or it was revoked."));
    };
    let control = control.and_then(|c| ControlId::parse(&c).ok()).ok_or_else(|| unauthenticated("This control plane enrolls no workers yet."))?;
    let msg = request_lines(control, worker, r.enrollment, method.as_str(), &path, t, body);
    let raw = {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.decode(sig).map_err(|_| unauthenticated("x-wh-sig isn't base64."))?
    };
    // Off the hub lock.
    if !crate::record::keys::verify_by(&r.key, &msg, &raw) {
        return Err(unauthenticated("The request's signature isn't this worker's, at its enrollment."));
    }
    let what = format!("{}\n{}", r.key, crate::record::hex::encode(&sha2::Sha256::digest(&msg)));
    {
        let core = shared.lock();
        // Revoked or enrolled again while it was checked: refused.
        match row(core.store.conn(), worker) {
            Ok(Some(now_r)) if now_r == r => {}
            Ok(_) => return Err(unauthenticated("This worker changed as its request was checked: connect again.")),
            Err(e) => return Err(unavailable("reading a worker", &e)),
        }
        if method != Method::GET && method != Method::HEAD {
            let fresh = crate::fleet::store::seen_put(core.store.conn(), &what, now, 2 * WINDOW_MS).map_err(|e| unavailable("remembering a request", &e))?;
            if !fresh {
                return Err(unauthenticated("This request was sent before: a request is taken once."));
            }
        }
    }
    links.0.seen.lock().unwrap_or_else(|e| e.into_inner()).remember(&what, now).map_err(|e| unauthenticated(format!("{e:#}")))?;
    Ok(Authed { worker, enrollment: r.enrollment, key: r.key, control, authority, label: r.label })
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
/// each worker last exchanged (this control plane's monotonic clock).
#[derive(Clone)]
pub struct Links(Arc<Inner>);

pub struct Inner {
    seen: Mutex<Seen>,
    registers: Arc<tokio::sync::Semaphore>,
    waiters: Mutex<HashMap<String, Waiter>>,
    held: Mutex<HashMap<(String, String), BTreeMap<u64, WireEvent>>>,
    last: Mutex<HashMap<WorkerId, Instant>>,
    /// Workers whose attempts are marked unreachable now.
    unreachable: Mutex<BTreeSet<WorkerId>>,
    /// When each worker's last complete inventory came (P03).
    healthy: Mutex<HashMap<WorkerId, Instant>>,
    boot: Instant,
    ticket: AtomicU64,
    /// Test seam: what an exchange's reply does before it goes (T08).
    #[cfg(test)]
    pub faults: Mutex<Faults>,
}

#[derive(Clone)]
struct Waiter {
    ticket: u64,
    session: SessionId,
    notify: Arc<tokio::sync::Notify>,
}

/// T08's fault injection on the control plane's side of an exchange.
#[cfg(test)]
#[derive(Default)]
pub struct Faults {
    /// Drop this many replies after their commit (the worker never hears).
    pub drop_replies: usize,
    /// Hold each reply this long before it's sent (a slow client's read).
    pub delay: Option<Duration>,
}

impl Default for Links {
    fn default() -> Self {
        Links(Arc::new(Inner {
            seen: Mutex::new(Seen::default()),
            registers: Arc::new(tokio::sync::Semaphore::new(MAX_REGISTERS)),
            waiters: Mutex::new(HashMap::new()),
            held: Mutex::new(HashMap::new()),
            last: Mutex::new(HashMap::new()),
            unreachable: Mutex::new(BTreeSet::new()),
            healthy: Mutex::new(HashMap::new()),
            boot: Instant::now(),
            ticket: AtomicU64::new(0),
            #[cfg(test)]
            faults: Mutex::new(Faults::default()),
        }))
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Links {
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
    fn new_session(&self, principal: &str) {
        let gone = lock(&self.0.waiters).remove(principal);
        if let Some(w) = gone {
            w.notify.notify_waiters();
        }
        lock(&self.0.held).retain(|(p, _), _| p != principal);
    }

    fn seen_now(&self, w: WorkerId) {
        lock(&self.0.last).insert(w, Instant::now());
    }

    /// How long since `w` last exchanged, on this control plane's clock
    /// (since this boot, for one not heard from since).
    pub fn since(&self, w: WorkerId) -> Duration {
        lock(&self.0.last).get(&w).copied().unwrap_or(self.0.boot).elapsed()
    }

    /// When `w`'s last complete inventory came, if one has this boot.
    pub fn healthy_at(&self, w: WorkerId) -> Option<Instant> {
        lock(&self.0.healthy).get(&w).copied()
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

    /// Hold what came past a hole, at most `HOLD_MAX` per stream, the
    /// lowest sequences first.
    fn hold(&self, principal: &str, stream: &str, events: Vec<WireEvent>) {
        if events.is_empty() {
            return;
        }
        let mut held = lock(&self.0.held);
        let h = held.entry((principal.to_string(), stream.to_string())).or_default();
        for e in events {
            h.insert(e.seq, e);
        }
        while h.len() > HOLD_MAX {
            h.pop_last();
        }
    }

    /// How many events `principal` holds now (T08's bound).
    pub fn held_count(&self, principal: &str) -> usize {
        lock(&self.0.held).iter().filter(|((p, _), _)| p == principal).map(|(_, h)| h.len()).sum()
    }
}

// ---- routes -----------------------------------------------------------------------------

pub fn routes() -> Router<Shared> {
    let tuning = Tuning::default();
    Router::new()
        .route("/worker/v1/enroll", post(enroll_route))
        .route("/worker/v1/register", post(register_route).layer(DefaultBodyLimit::max(tuning.max_body_bytes as usize)))
        .route("/worker/v1/exchange", post(exchange_route).layer(DefaultBodyLimit::max(tuning.max_body_bytes as usize)))
        .route("/worker/v1/blobs/{digest}", get(blob_get).put(blob_put).layer(DefaultBodyLimit::max(crate::artifacts::MAX)))
        .route_layer(axum::middleware::from_fn(slow_client))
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

async fn register_route(State(shared): State<Shared>, method: Method, uri: Uri, h: HeaderMap, body: Bytes) -> Response {
    let links = shared.lock().workers.clone();
    // At most 8 at once; the ninth waits, with jitter (§10.4).
    let Ok(_permit) = links.0.registers.clone().try_acquire_owned() else {
        let mut e = api_error(ErrorCode::AdmissionPressure, "The control plane is taking other workers' registers: try again shortly.");
        e.retry_after_ms = Some(500 + jitter(1500));
        return error(e);
    };
    let who = match authenticate(&shared, &method, &uri, &h, &body) {
        Ok(w) => w,
        Err(e) => return error(e),
    };
    let r: Register = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return error(api_error(ErrorCode::Malformed, format!("That isn't a Register: {e}."))),
    };
    let sh = shared.clone();
    let res = tokio::task::spawn_blocking(move || register(&sh, &who, r)).await;
    match res {
        Ok(Ok(w)) => {
            let body = serde_json::to_vec(&w).unwrap_or_default();
            (StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], body).into_response()
        }
        Ok(Err(e)) => error(e),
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

/// §10.4 under the hub lock, in one transaction: negotiation, the new
/// session, the Rex installations, the verdicts, the acks; then the
/// signed Welcome.
pub fn register(shared: &Shared, who: &Authed, r: Register) -> std::result::Result<Welcome, ApiError> {
    let principal = r.principal;
    if principal != who.principal() {
        return Err(unauthenticated("The Register names another worker, or another enrollment, than its signature."));
    }
    if r.control != who.control {
        return Err(unauthenticated(format!("This control plane is {}, not {}.", who.control, r.control)));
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
        ));
    };
    let features: BTreeSet<String> = r.capabilities.as_ref().map(|c| c.features.iter().filter(|f| FEATURES.contains(&f.as_str())).cloned().collect()).unwrap_or_default();
    let tag = principal.tag();
    let session = SessionId(new_session_id());
    let at = crate::time::now_ms();
    let caps = r.capabilities.as_ref().map(serde_json::to_string).transpose().map_err(|e| unavailable("a register", &e.into()))?;
    let mut core = shared.lock();
    let key = enroll::control_key(&mut core).map_err(|e| unavailable("the control key", &e))?;
    let links = core.workers.clone();
    let res = core.commit(&[Who::Hub, Who::Owner], |tx, s| {
        let c = tx.conn();
        let w = who.worker;
        let (state, enrollment, old_boot, grant): (String, i64, Option<String>, String) =
            c.query_row("SELECT state, enrollment, boot_id, grant_json FROM exec_workers WHERE worker_id = ?1", [w.hex()], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?, x.get(3)?)))?;
        if state == "revoked" || enrollment != i64::from(who.enrollment) {
            return Ok(Err(unauthenticated("This worker was revoked, or enrolled again, as it registered.")));
        }
        c.execute(
            "UPDATE exec_workers SET connection = connection + 1, session_id = ?2, boot_id = ?3, capabilities = COALESCE(?4, capabilities), inventory_rev = ?5,
               commands_acked = ?6, last_seen_at = ?7, updated_at = ?7 WHERE worker_id = ?1",
            params![w.hex(), session.hex(), r.boot.hex(), caps, r.inventory.revision as i64, r.cursors.commands_acked as i64, at],
        )?;
        let connection: i64 = c.query_row("SELECT connection FROM exec_workers WHERE worker_id = ?1", [w.hex()], |x| x.get(0))?;
        // One driver per Rex (I06): a Rex another live worker drives is a
        // duplicate, and both are quarantined until an owner revokes one.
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
                        c.execute("UPDATE exec_workers SET state = 'quarantined', updated_at = ?2 WHERE worker_id = ?1 AND state <> 'revoked'", params![q, at])?;
                        enroll::audit(c, "control", "quarantine", &format!("worker:{q}"), Some(&format!("Rex {i} is driven by two workers")), &at)?;
                    }
                    say!("workers: Rex {i} is driven by two workers ({} and {}): both are quarantined until one is revoked", &other[..8], w.short());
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
        Ok(Ok((connection as u64, acks, resume, grant)))
    });
    let (connection, acks, resume, grant) = match res {
        Ok((Ok(x), _)) => x,
        Ok((Err(e), _)) => return Err(e),
        Err(e) => return Err(unavailable("a register", &e)),
    };
    core.runs.wake();
    core.live_changed();
    drop(core);
    links.new_session(&cs::worker_principal(who.worker));
    links.seen_now(who.worker);
    lock(&links.0.unreachable).remove(&who.worker);
    if complete(&r.inventory) {
        lock(&links.0.healthy).insert(who.worker, Instant::now());
    }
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
/// `void` for one this control plane doesn't hold for it; `stop` for one
/// canceled or superseded meanwhile; `inspect` under partial coverage, or
/// on a quarantined Rex (an Inspect command follows); else `continue`. An
/// Unknown attempt the inventory shows live, with its correlation and
/// generation under complete coverage, is restored (A23). Each one seen is
/// current.
fn verdicts(tx: &mut crate::store::Tx<'_>, s: &mut crate::hub::Signer<'_>, w: WorkerId, r: &Register, quarantined: bool, at: &str) -> Result<Vec<ResumeVerdict>> {
    let mut held: BTreeSet<AttemptRef> = r.inventory.reservations.iter().map(|x| x.attempt).collect();
    held.extend(r.inventory.launches.iter().map(|x| x.attempt));
    let principal = cs::worker_principal(w);
    let mut out = Vec::new();
    for attempt in held {
        let c = tx.conn();
        let verdict = match (cs::run(c, attempt.run)?, cs::attempt(c, attempt)?) {
            (Some(run), Some(a)) if a.worker_id == Some(w) && a.phase != AttemptPhase::Ended => {
                let launch = r.inventory.launches.iter().filter(|l| l.attempt == attempt).max_by_key(|l| l.spawn);
                let rt = r.inventory.runtimes.first();
                let full = rt.is_some_and(|rt| matches!(rt.coverage, Coverage::Complete));
                let live = launch.is_some_and(|l| {
                    r.inventory.runtimes.iter().flat_map(|rt| rt.panes.iter()).any(|p| p.binding == Some((l.binding, l.generation)) && p.correlation == Some(l.correlation))
                });
                c.execute(
                    "UPDATE exec_attempts SET obs_quality = 'current', obs_reason = NULL, obs_at = ?3 WHERE run_id = ?1 AND n = ?2",
                    params![attempt.run.hex(), attempt.n, at],
                )?;
                if run.desired == crate::execution::state::Desired::Cancel || run.current_n != Some(attempt.n) {
                    Verdict::Stop
                } else if quarantined || !full {
                    cs::outbox_push(c, &principal, Lane::Control, Some(attempt), Some(a.revision), Command::Inspect(wire::Inspect { attempt: Some(attempt) }), at)?;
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
            _ => Verdict::Void,
        };
        out.push(ResumeVerdict { attempt, verdict });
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

async fn exchange_route(State(shared): State<Shared>, method: Method, uri: Uri, h: HeaderMap, body: Bytes) -> Response {
    let who = match authenticate(&shared, &method, &uri, &h, &body) {
        Ok(w) => w,
        Err(e) => return error(e),
    };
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
        Err(e) => error(e),
    }
}

/// One exchange: checked against the session, its commands acknowledged,
/// its events admitted (with what's held past a hole), its inventory taken
/// or a snapshot asked for; then, if it brought nothing and nothing waits
/// for it, it waits up to `wait_ms` for a command, or until a newer
/// exchange of its session comes. The reply's bytes, for signing.
pub async fn exchange(shared: &Shared, who: &Authed, req: ExchangeRequest) -> std::result::Result<(Key, ControlId, SessionId, Vec<u8>), ApiError> {
    let tuning = Tuning::default();
    let h = &req.header;
    if h.v != wire::PROTOCOL_MAJOR || h.control != who.control || h.authority != who.authority || h.principal != who.principal() {
        return Err(unauthenticated("The exchange's header isn't this worker's, at this control plane and enrollment."));
    }
    if req.events.len() > tuning.max_events as usize {
        return Err(api_error(ErrorCode::Malformed, format!("An exchange carries at most {} events.", tuning.max_events)));
    }
    if req.events.iter().any(|e| e.bytes.len() > tuning.max_event_bytes as usize) {
        return Err(api_error(ErrorCode::Malformed, format!("An event is at most {} bytes.", tuning.max_event_bytes)));
    }
    let principal = cs::worker_principal(who.worker);
    let (key, links, session_ok) = {
        let mut core = shared.lock();
        let key = enroll::control_key(&mut core).map_err(|e| unavailable("the control key", &e))?;
        let c = core.store.conn();
        let now: Option<(Option<String>, i64)> = c
            .query_row("SELECT session_id, connection FROM exec_workers WHERE worker_id = ?1", [who.worker.hex()], |x| Ok((x.get(0)?, x.get(1)?)))
            .optional()
            .map_err(|e| unavailable("reading a worker", &e.into()))?;
        let ok = now.is_some_and(|(s, conn)| s.as_deref() == Some(h.session.hex().as_str()) && conn as u64 == h.connection);
        (key, core.workers.clone(), ok)
    };
    // An older session's exchanges are refused from its successor's Register on (§10.4).
    if !session_ok {
        return Err(unauthenticated("This session is over: the worker registers again."));
    }
    let (ticket, notify) = links.begin(&principal, h.session);
    links.seen_now(who.worker);
    let had_events = !req.events.is_empty();
    let (acks, need, snapshot_wanted) = take(shared, &links, who, &principal, &req).map_err(|e| unavailable("an exchange", &e))?;
    let wait = Duration::from_millis(u64::from(req.wait_ms.min(tuning.max_wait_ms)));
    let deadline = tokio::time::Instant::now() + wait;
    let outbox = shared.lock().runs.outbox.clone();
    let commands = loop {
        let woken = outbox.notified();
        let poked = notify.notified();
        let (commands, gone) = {
            let core = shared.lock();
            let c = core.store.conn();
            let pending = cs::outbox_pending(c, &principal).map_err(|e| unavailable("reading commands", &e))?;
            let st: Option<(Option<String>, String)> = c
                .query_row("SELECT session_id, state FROM exec_workers WHERE worker_id = ?1", [who.worker.hex()], |x| Ok((x.get(0)?, x.get(1)?)))
                .optional()
                .map_err(|e| unavailable("reading a worker", &e.into()))?;
            let gone = st.is_none_or(|(s, state)| state == "revoked" || s.as_deref() != Some(h.session.hex().as_str()));
            (pending, gone)
        };
        let superseded = !links.current(&principal, ticket);
        if !commands.is_empty() || had_events || superseded || gone || tokio::time::Instant::now() >= deadline {
            // A superseded exchange is answered empty but for acks (S4).
            break if superseded { Vec::new() } else { commands };
        }
        tokio::select! {
            _ = woken => {}
            _ = poked => {}
            _ = tokio::time::sleep_until(deadline) => {}
        }
    };
    links.seen_now(who.worker);
    let reply = ExchangeResponse { header: req.header.clone(), acks, commands: fill(commands, &tuning), need, snapshot_wanted };
    let bytes = serde_json::to_vec(&reply).map_err(|e| unavailable("an exchange's reply", &e.into()))?;
    Ok((key, who.control, h.session, bytes))
}

/// What an exchange brings, under the hub lock in one commit: commands
/// acknowledged, events admitted with what's held, the inventory. Returns
/// the acks, the holes to fill, and whether a snapshot is wanted.
fn take(shared: &Shared, links: &Links, who: &Authed, principal: &str, req: &ExchangeRequest) -> Result<(Vec<StreamCursor>, Vec<wire::Need>, bool)> {
    let mut core = shared.lock();
    let at = crate::time::now_ms();
    let w = who.worker;
    let inv_rev: i64 = core.store.write(|tx| {
        let c = tx.conn();
        cs::ack_commands(c, principal, req.ack_commands)?;
        c.execute("UPDATE exec_workers SET last_seen_at = ?2, commands_acked = MAX(commands_acked, ?3) WHERE worker_id = ?1", params![w.hex(), at, req.ack_commands as i64])?;
        // Seen again: its attempts are current (§10.8's freshness).
        c.execute(
            "UPDATE exec_attempts SET obs_quality = 'current', obs_reason = NULL, obs_at = ?2 WHERE worker_id = ?1 AND phase <> 'ended' AND obs_quality = 'unreachable'",
            params![w.hex(), at],
        )?;
        Ok(c.query_row("SELECT inventory_rev FROM exec_workers WHERE worker_id = ?1", [w.hex()], |x| x.get(0))?)
    })?;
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
                if complete(inv) {
                    lock(&links.0.healthy).insert(w, Instant::now());
                }
            }
        }
    }
    // Events, with what was held past a hole: per stream in order.
    let mut events: Vec<WireEvent> = req.events.clone();
    for e in links.take_held(principal) {
        if !events.iter().any(|x| x.stream == e.stream && x.seq == e.seq) {
            events.push(e);
        }
    }
    if events.is_empty() {
        return Ok((Vec::new(), Vec::new(), snapshot_wanted));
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
    // A stream stopped by a conflict is acknowledged no further (A26, the
    // lost-ack example's second branch): the worker keeps its own bytes.
    let conflicted: Vec<Stream> = b.taken.iter().filter(|t| t.disposition == admit::Disposition::Conflict).map(|t| t.stream.clone()).collect();
    b.acks.retain(|a| !conflicted.contains(&a.stream));
    // What came past a hole waits for it, at most 64 per stream; the
    // stream's cursor is answered as it is, never past the hole.
    for n in &b.need {
        let past: Vec<WireEvent> = sorted.iter().filter(|e| e.stream == n.stream && e.seq > n.from_seq).cloned().collect();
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
    Ok((b.acks, b.need, snapshot_wanted))
}

/// The commands a reply carries (§10.8): lane order, control first, each
/// lane in `cmd_seq` order; every control command, then the rest while
/// they fit the body's bound and the count.
pub fn fill(mut commands: Vec<WireCommand>, t: &Tuning) -> Vec<WireCommand> {
    commands.sort_by_key(|c| (c.lane, c.cmd_seq));
    let budget = (t.max_body_bytes as usize).saturating_sub(t.max_event_bytes as usize);
    let mut used = 0usize;
    let mut out = Vec::new();
    for c in commands {
        let size = serde_json::to_vec(&c).map(|v| v.len()).unwrap_or(0);
        let control = c.lane == Lane::Control;
        if !control && (used + size > budget || out.len() >= t.max_events as usize) {
            continue;
        }
        used += size;
        out.push(c);
    }
    out
}

// ---- blobs (§10.1) ----------------------------------------------------------------------

#[derive(Deserialize)]
struct BlobQuery {
    attempt: String,
    #[serde(default)]
    purpose: Option<String>,
}

fn attempt_of(s: &str) -> Option<AttemptRef> {
    let (run, n) = s.rsplit_once('.')?;
    Some(AttemptRef { run: crate::execution::ids::RunId::parse(run).ok()?, n: n.parse().ok()? })
}

/// `GET /worker/v1/blobs/{digest}?attempt=<run>.<n>`: the bytes, only for an
/// input or bundle that attempt's Prepare named, to its own worker.
async fn blob_get(State(shared): State<Shared>, method: Method, uri: Uri, h: HeaderMap, Path(digest): Path<String>, Query(q): Query<BlobQuery>) -> Response {
    let who = match authenticate(&shared, &method, &uri, &h, b"") {
        Ok(w) => w,
        Err(e) => return error(e),
    };
    let not_found = || error(api_error(ErrorCode::NotFound, "There's no such input for this attempt."));
    let (Ok(d), Some(a)) = (Digest::parse(&digest), attempt_of(&q.attempt)) else { return not_found() };
    let core = shared.lock();
    let c = core.store.conn();
    let Ok(Some(row)) = cs::attempt(c, a) else { return not_found() };
    if row.worker_id != Some(who.worker) {
        return not_found();
    }
    let named = cs::outbox_of(c, a).unwrap_or_default().into_iter().any(|cmd| match &cmd.body {
        Command::Prepare(p) => p.inputs.iter().any(|i| i.digest == d) || matches!(&p.source, Some(crate::execution::workspace::CodeSource::Bundle { digest, .. }) if *digest == d),
        _ => false,
    });
    if !named {
        return not_found();
    }
    match core.store.blob(d.hex()) {
        Ok(Some(bytes)) => (StatusCode::OK, [(header::CONTENT_TYPE, "application/octet-stream")], bytes).into_response(),
        _ => not_found(),
    }
}

/// `PUT /worker/v1/blobs/{digest}?attempt=<run>.<n>&purpose=<p>`: 201 once
/// the bytes hash to the digest, for its own attempt; at most 25 MiB.
async fn blob_put(State(shared): State<Shared>, method: Method, uri: Uri, h: HeaderMap, Path(digest): Path<String>, Query(q): Query<BlobQuery>, body: Bytes) -> Response {
    let who = match authenticate(&shared, &method, &uri, &h, &body) {
        Ok(w) => w,
        Err(e) => return error(e),
    };
    let Ok(d) = Digest::parse(&digest) else { return error(api_error(ErrorCode::Malformed, "That isn't a digest.")) };
    if Digest::of(&body) != d {
        return error(api_error(ErrorCode::Malformed, "The bytes don't hash to that digest."));
    }
    if !q.purpose.as_deref().is_some_and(|p| matches!(p, "receipt" | "artifact" | "return_bundle")) {
        return error(api_error(ErrorCode::Malformed, "A blob's purpose is receipt, artifact or return_bundle."));
    }
    let Some(a) = attempt_of(&q.attempt) else { return error(api_error(ErrorCode::Malformed, "attempt is <run>.<n>.")) };
    let mut core = shared.lock();
    let ok = cs::attempt(core.store.conn(), a).ok().flatten().is_some_and(|row| row.worker_id == Some(who.worker));
    if !ok {
        return error(api_error(ErrorCode::NotFound, "There's no such attempt on this worker."));
    }
    let at = crate::time::now_ms();
    match core.store.put_blob(d.hex(), &body, &at) {
        Ok(()) => (StatusCode::CREATED, axum::Json(json!({ "digest": d }))).into_response(),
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
        let n = core.store.write(|tx| {
            Ok(tx.conn().execute(
                "UPDATE exec_attempts SET obs_quality = 'unreachable', obs_reason = 'unreachable', obs_at = ?2 WHERE worker_id = ?1 AND phase <> 'ended' AND obs_quality <> 'unreachable'",
                params![w.hex(), at],
            )?)
        })?;
        say!("workers: {} hasn't exchanged for {} s: its {n} live attempt(s) are unreachable", w.short(), stale.as_secs());
        if n > 0 {
            core.live_changed();
        }
    }
    Ok(out)
}

/// A worker's boot, as its Register said it (for tests and status).
pub fn boot_of(c: &rusqlite::Connection, w: WorkerId) -> Result<Option<BootId>> {
    let b: Option<String> = c.query_row("SELECT boot_id FROM exec_workers WHERE worker_id = ?1", [w.hex()], |r| r.get(0)).optional()?.flatten();
    Ok(b.and_then(|b| BootId::parse(&b).ok()))
}

#[cfg(test)]
mod fixtures;
#[cfg(test)]
mod p03;
#[cfg(test)]
pub(crate) mod tests;
