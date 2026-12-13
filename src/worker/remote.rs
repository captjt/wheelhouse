//! A worker's link to a remote control plane (docs/fleet-v2.md §10, M2):
//! `ControlLink::Remote`, over HTTPS (or loopback HTTP for a stand-in).
//!
//! - **Enrollment (§10.3).** `wh worker enroll` asks this hub's worker to
//!   enroll: it sends `Enroll` with the worker's key, checks `Enrolled`'s
//!   signature against the fingerprint in the code, and pins the control
//!   ID, its key, the worker ID it was given, its enrollment and the
//!   endpoint in `wj_meta` (`control.<id>.*`).
//! - **The link.** [`RemoteLink`] signs every request with the worker's
//!   key (`wh-worker-req/v1`), and checks every reply's signature against
//!   the pinned key before anything in it is acted on: `Welcome.signature`,
//!   and each exchange's `x-wh-control-sig`. [`run`] keeps one link per
//!   pin, with backoff; a Register refused 401 (revoked, or enrolled again
//!   elsewhere) stops that link.
//! - **Its attempts.** Admission is the worker's own for a remote control
//!   plane (§5.4 #3b): `/exec` journals `exec: started` with `Started` in
//!   one transaction. A remote attempt's end is its worker's events (B1):
//!   its agent's process gone, under complete coverage, is `Ended` with a
//!   receipt, or `Stopped {process_gone}` once it was canceled.
//! - **Backpressure (§10.8).** A full outbox declines new offers
//!   (`disk_low`); control and terminal events keep flowing.

use anyhow::{Context, Result, anyhow, bail};
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::Worker;
use super::journal::Launch;
use super::link::{BoxFut, ControlLink};
use crate::control::enroll::{self, Enroll, EnrollKind, Enrolled};
use crate::control::worker_api::sign_request;
use crate::execution::codes::{ApiError, Outcome, ReasonCode};
use crate::execution::ids::{AttemptRef, AuthorityGen, ControlId, EnrollmentGen, SessionId, WorkerId};
use crate::execution::journal::{ExecReport, ReservationState};
use crate::execution::receipt::{Receipt, ReceiptClass};
use crate::execution::wire::{self, EventBody, ExchangeRequest, ExchangeResponse, Lane, Register, Stream, Welcome, WorkspaceDisposition};
use crate::record::keys::Key;

/// The `wj_meta` prefix a control plane's pins are under (§5.3).
const META: &str = "control.";
/// Events the outbox holds for one control plane before new offers are
/// declined `disk_low` (§10.8): what an hour offline at a busy pace writes.
pub const OUTBOX_LIMIT: u64 = 20_000;

// ---- pins (§10.3 step 4) ---------------------------------------------------------------

/// What the worker pinned for a control plane at enrollment.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Pin {
    pub control: ControlId,
    /// The worker ID that control plane gave it.
    pub worker: WorkerId,
    pub enrollment: EnrollmentGen,
    /// The control plane's key, `ed25519:<hex>`: every reply is checked by it.
    pub key: String,
    pub endpoint: String,
    pub label: String,
    pub authority: AuthorityGen,
    /// Why it stopped: revoked, or enrolled again elsewhere (a 401 to its Register).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped: Option<String>,
}

impl Pin {
    fn put(&self, j: &mut super::journal::Journal) -> Result<()> {
        let p = format!("{META}{}.", self.control);
        j.forget_meta(&p)?;
        j.set_meta(&format!("{p}key"), &self.key)?;
        j.set_meta(&format!("{p}worker_id"), &self.worker.hex())?;
        j.set_meta(&format!("{p}enrollment"), &self.enrollment.to_string())?;
        j.set_meta(&format!("{p}endpoint"), &self.endpoint)?;
        j.set_meta(&format!("{p}label"), &self.label)?;
        j.set_meta(&format!("{p}authority"), &self.authority.to_string())?;
        if let Some(s) = &self.stopped {
            j.set_meta(&format!("{p}stopped"), s)?;
        }
        Ok(())
    }

    fn all(j: &super::journal::Journal) -> Result<Vec<Pin>> {
        let mut by: BTreeMap<String, HashMap<String, String>> = BTreeMap::new();
        for (k, v) in j.metas(META)? {
            let Some((control, field)) = k[META.len()..].split_once('.') else { continue };
            by.entry(control.to_string()).or_default().insert(field.to_string(), v);
        }
        let mut out = Vec::new();
        for (control, f) in by {
            let (Ok(control), Some(Ok(worker)), Some(key), Some(endpoint)) =
                (ControlId::parse(&control), f.get("worker_id").map(|w| WorkerId::parse(w)), f.get("key"), f.get("endpoint"))
            else {
                continue;
            };
            out.push(Pin {
                control,
                worker,
                enrollment: f.get("enrollment").and_then(|e| e.parse().ok()).unwrap_or(1),
                key: key.clone(),
                endpoint: endpoint.clone(),
                label: f.get("label").cloned().unwrap_or_default(),
                authority: f.get("authority").and_then(|e| e.parse().ok()).unwrap_or(1),
                stopped: f.get("stopped").cloned(),
            });
        }
        Ok(out)
    }
}

/// What the worker keeps in memory of its remote links.
#[derive(Default)]
pub struct Remotes {
    links: Mutex<HashMap<ControlId, LinkState>>,
    /// Whether each control plane is remote, as the journal says.
    known: Mutex<HashMap<ControlId, bool>>,
    /// Pins changed (an enrollment, a leave): `run` looks again.
    pub changed: tokio::sync::Notify,
}

/// One link as `wh worker status` shows it.
#[derive(Clone, Debug, Default, Serialize)]
pub struct LinkState {
    /// `connecting`, `linked`, `waiting` (told to wait), `stopped`, or `failed`.
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionId>,
    pub connection: u64,
    /// Drained by that control plane: its offers are declined.
    pub draining: bool,
    /// Revoked by it: nothing more is taken from it.
    pub revoked: bool,
    /// The last Welcome's verdicts, one per attempt it held then (§10.4).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub resume: Vec<wire::ResumeVerdict>,
    #[serde(skip)]
    last: Option<Instant>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Worker {
    /// Every control plane this worker enrolled with.
    pub fn pins(&self) -> Result<Vec<Pin>> {
        self.journal(|j| Pin::all(j))
    }

    /// Whether `control` is a remote control plane of this worker's (its
    /// pin is in the journal), not the one it's embedded in.
    pub fn is_remote(&self, control: ControlId) -> bool {
        if let Some(r) = lock(&self.remote.known).get(&control) {
            return *r;
        }
        let r = self.journal(|j| j.meta(&format!("{META}{control}.endpoint"))).ok().flatten().is_some();
        lock(&self.remote.known).insert(control, r);
        r
    }

    /// One link's state, as `wh worker status` shows it.
    pub fn link(&self, control: ControlId) -> LinkState {
        lock(&self.remote.links).get(&control).cloned().unwrap_or_default()
    }

    fn link_state(&self, control: ControlId, f: impl FnOnce(&mut LinkState)) {
        f(lock(&self.remote.links).entry(control).or_default());
    }

    /// Whether offers from `control` are declined now: it drained or
    /// revoked this worker.
    pub fn remote_stopped(&self, control: ControlId) -> bool {
        lock(&self.remote.links).get(&control).is_some_and(|l| l.draining || l.revoked)
    }

    /// §10.6 Drain and Undrain from a remote control plane: its offers only.
    pub fn remote_drain(&self, control: ControlId, drain: bool) {
        self.link_state(control, |l| l.draining = drain);
    }

    /// §10.6 Revoke from a remote control plane: nothing more is taken from
    /// it, and its link stops after this exchange (the next one is 401).
    /// The journal is kept for an owner to inspect.
    pub fn remote_revoke(&self, control: ControlId, reason: &str) {
        self.link_state(control, |l| {
            l.revoked = true;
            l.state = "stopped".into();
            l.error = Some(format!("revoked: {reason}"));
        });
        let _ = self.journal(|j| j.set_meta(&format!("{META}{control}.stopped"), &format!("revoked: {reason}")));
    }

    /// §10.8: the outbox for `control` is full, so new reservations are
    /// declined `disk_low`. A journal that can't be read counts as full.
    pub fn outbox_full(&self, control: ControlId) -> bool {
        let limit = self.remote_limit();
        self.read(|t| t.unacked_count(control)).map(|n| n >= limit).unwrap_or(true)
    }

    fn remote_limit(&self) -> u64 {
        #[cfg(test)]
        if let Some(n) = OUTBOX_LIMIT_TEST.with(|l| *l.borrow()) {
            return n;
        }
        OUTBOX_LIMIT
    }
}

#[cfg(test)]
thread_local! {
    /// A test's outbox limit (T08's full outbox).
    pub static OUTBOX_LIMIT_TEST: std::cell::RefCell<Option<u64>> = const { std::cell::RefCell::new(None) };
}

// ---- enrollment (§10.3) -----------------------------------------------------------------

/// Why a request to the control plane was refused: its status and error.
#[derive(Debug)]
pub struct Refused {
    pub status: u16,
    pub error: Option<ApiError>,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.error {
            Some(e) => write!(f, "{} ({})", e.message, self.status),
            None => write!(f, "HTTP {}", self.status),
        }
    }
}

impl std::error::Error for Refused {}

fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder().timeout(Duration::from_secs(30)).connect_timeout(Duration::from_secs(10)).build()?)
}

/// The worker's own name, unless one is given: this Mac's short host name.
pub fn default_label() -> String {
    let h = std::process::Command::new("scutil").args(["--get", "LocalHostName"]).output().ok().filter(|o| o.status.success());
    let name = h.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_lowercase()).filter(|s| enroll::label_ok(s));
    name.unwrap_or_else(|| "worker".into())
}

impl Worker {
    /// `wh worker enroll`: enroll with the control plane at `server`, check
    /// its reply against the code's fingerprint, then pin it (§10.3 steps 2
    /// to 4). A link starts for it at once.
    pub async fn enroll(&self, server: &str, code: &str, name: Option<&str>) -> Result<Pin> {
        let (_, fp) = enroll::check_code(code)?;
        let endpoint = server.trim().trim_end_matches('/').to_string();
        anyhow::ensure!(endpoint.starts_with("https://") || endpoint.starts_with("http://"), "the server is a URL: https://studio.<tailnet>.ts.net:7500");
        let key = self.signer.keyid();
        let label = name.map(str::to_string).unwrap_or_else(default_label);
        let req = Enroll { v: 1, code: code.trim().to_string(), kind: EnrollKind::Host, key: key.clone(), label: label.clone(), capabilities: Some(self.capabilities()) };
        let res = client()?.post(format!("{endpoint}/worker/v1/enroll")).json(&req).send().await.with_context(|| format!("reaching {endpoint}"))?;
        let status = res.status();
        let body = res.bytes().await?;
        if status == reqwest::StatusCode::FORBIDDEN {
            bail!("the control plane refused the code: it was used, it expired, or it isn't one. Ask for a new one there (wh workers invite {label}).");
        }
        if !status.is_success() {
            let e: Option<ApiError> = serde_json::from_slice::<Value>(&body).ok().and_then(|v| serde_json::from_value(v["error"].clone()).ok());
            return Err(Refused { status: status.as_u16(), error: e }.into());
        }
        let e: Enrolled = serde_json::from_slice(&body).context("the control plane's reply isn't Enrolled")?;
        // Pinned only once its key is the one the code names, and it signed.
        anyhow::ensure!(enroll::fingerprint(&e.control_key).as_deref() == Some(fp.as_str()), "the control plane's key isn't the one the code names: nothing was pinned");
        anyhow::ensure!(enroll::verify_lines(&e.control_key, &e.signed_lines(&key), &e.signature), "the control plane's reply isn't signed by its key: nothing was pinned");
        let pin = Pin { control: e.control, worker: e.worker, enrollment: e.enrollment, key: e.control_key, endpoint, label, authority: e.authority, stopped: None };
        self.journal(|j| pin.put(j))?;
        lock(&self.remote.known).insert(pin.control, true);
        lock(&self.remote.links).remove(&pin.control);
        self.remote.changed.notify_waiters();
        say!("worker: enrolled with {} as {} ({})", pin.endpoint, pin.label, pin.worker.short());
        Ok(pin)
    }

    /// `wh worker leave`: forget a control plane. Refused while it has
    /// attempts here that haven't ended: finish or cancel them first.
    pub fn leave(&self, control: Option<ControlId>) -> Result<Pin> {
        let pins = self.pins()?;
        let pin = match control {
            Some(c) => pins.into_iter().find(|p| p.control == c).ok_or_else(|| anyhow!("this worker isn't enrolled with {c}"))?,
            None => match pins.len() {
                0 => bail!("this worker isn't enrolled with any control plane"),
                1 => pins.into_iter().next().expect("one"),
                _ => bail!("this worker is enrolled with {} control planes: name one (--control)", pins.len()),
            },
        };
        let live: Vec<AttemptRef> = self.read(|t| Ok(super::open_launches(t)?.into_iter().filter(|l| l.control == pin.control).map(|l| l.attempt).collect()))?;
        if !live.is_empty() {
            bail!(
                "{} attempt(s) from {} haven't ended here ({}): finish or cancel them first",
                live.len(),
                pin.endpoint,
                live.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", ")
            );
        }
        self.journal(|j| j.forget_meta(&format!("{META}{}.", pin.control)))?;
        lock(&self.remote.known).insert(pin.control, false);
        lock(&self.remote.links).remove(&pin.control);
        self.remote.changed.notify_waiters();
        say!("worker: left {}", pin.endpoint);
        Ok(pin)
    }

    /// `wh worker status`: each pin and its link, with the outbox's fill.
    pub fn status(&self) -> Result<Value> {
        let pins = self.pins()?;
        let links = lock(&self.remote.links).clone();
        let mut out = Vec::new();
        for p in pins {
            let l = links.get(&p.control).cloned().unwrap_or_default();
            let (unacked, acked) = self.journal(|j| Ok((j.read(|t| t.unacked_count(p.control))?, j.commands_acked(p.control)?)))?;
            let mut v = serde_json::to_value(&p)?;
            v["link"] = serde_json::to_value(&l)?;
            v["link"]["last_exchange_ms"] = l.last.map(|t| json!(t.elapsed().as_millis() as u64)).unwrap_or(Value::Null);
            v["outbox"] = json!({ "unacked": unacked, "limit": self.remote_limit(), "full": unacked >= self.remote_limit() });
            v["commands_acked"] = json!(acked);
            out.push(v);
        }
        let live = self.read(|t| Ok(super::open_launches(t)?.len()))?;
        Ok(json!({ "worker": self.worker, "key": self.signer.keyid(), "boot": self.boot, "live": live, "controls": out }))
    }
}

// ---- the link ---------------------------------------------------------------------------

/// `ControlLink::Remote` (§10.1): HTTPS request and response, a bounded
/// long poll, every request signed and every reply checked.
pub struct RemoteLink {
    w: Worker,
    pin: Pin,
    key: Key,
    client: reqwest::Client,
    session: Mutex<Option<SessionId>>,
}

impl RemoteLink {
    pub fn new(w: &Worker, pin: Pin) -> Result<RemoteLink> {
        Ok(RemoteLink { w: w.clone(), key: w.signer.key(), pin, client: client()?, session: Mutex::new(None) })
    }

    /// POST a signed body; the status, headers and body of a 2xx, or `Refused`.
    async fn post(&self, path: &str, body: Vec<u8>) -> Result<(reqwest::header::HeaderMap, axum::body::Bytes)> {
        let now = crate::fleet::link::now_ms();
        let signed = sign_request(&self.key, self.pin.control, self.pin.worker, self.pin.enrollment, "POST", path, &body, now);
        let mut rb = self.client.post(format!("{}{path}", self.pin.endpoint)).header("content-type", "application/json").body(body);
        for (k, v) in signed {
            rb = rb.header(k, v);
        }
        let res = rb.send().await.with_context(|| format!("reaching {}", self.pin.endpoint))?;
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = res.bytes().await?;
        if !status.is_success() {
            let e: Option<ApiError> = serde_json::from_slice::<Value>(&bytes).ok().and_then(|v| serde_json::from_value(v["error"].clone()).ok());
            return Err(Refused { status: status.as_u16(), error: e }.into());
        }
        Ok((headers, bytes))
    }
}

impl ControlLink for RemoteLink {
    fn control(&self) -> ControlId {
        self.pin.control
    }

    fn enrollment(&self) -> EnrollmentGen {
        self.pin.enrollment
    }

    fn worker(&self) -> Option<WorkerId> {
        Some(self.pin.worker)
    }

    fn remote(&self) -> bool {
        true
    }

    /// The Welcome, once its signature checks against the pinned key, for
    /// this control plane, at its authority or a newer one (§10.2).
    fn register(&self, r: Register) -> BoxFut<'_, Result<Welcome>> {
        Box::pin(async move {
            self.w.link_state(self.pin.control, |l| l.state = "connecting".into());
            let (_, body) = self.post("/worker/v1/register", serde_json::to_vec(&r)?).await?;
            let w: Welcome = serde_json::from_slice(&body).context("the control plane's reply isn't a Welcome")?;
            let sig = w.signature.as_deref().ok_or_else(|| anyhow!("the Welcome isn't signed: refused"))?;
            anyhow::ensure!(enroll::verify_lines(&self.pin.key, &w.signed_lines(), sig), "the Welcome isn't signed by the pinned control key: refused");
            anyhow::ensure!(w.header.control == self.pin.control, "a Welcome from another control plane ({}): refused", w.header.control);
            anyhow::ensure!(w.header.authority >= self.pin.authority, "a Welcome from an older authority ({} < {}): refused", w.header.authority, self.pin.authority);
            anyhow::ensure!(w.header.principal == r.principal && w.header.boot == r.boot, "a Welcome for another worker or boot: refused");
            *lock(&self.session) = Some(w.header.session);
            self.w.link_state(self.pin.control, |l| {
                l.state = "linked".into();
                l.error = None;
                l.session = Some(w.header.session);
                l.connection = w.header.connection;
                l.last = Some(Instant::now());
                l.resume = w.resume.clone();
            });
            Ok(w)
        })
    }

    /// The reply, once its `x-wh-control-sig` checks against the pinned key
    /// over this session and its exact bytes (S4).
    fn exchange(&self, r: ExchangeRequest) -> BoxFut<'_, Result<ExchangeResponse>> {
        Box::pin(async move {
            let session = r.header.session;
            let (headers, body) = self.post("/worker/v1/exchange", serde_json::to_vec(&r)?).await?;
            let sig = headers.get("x-wh-control-sig").and_then(|v| v.to_str().ok()).ok_or_else(|| anyhow!("an exchange reply with no x-wh-control-sig: refused"))?;
            anyhow::ensure!(
                enroll::verify_lines(&self.pin.key, &wire::exchange_reply_lines(self.pin.control, session, &body), sig),
                "an exchange reply the pinned control key didn't sign: refused"
            );
            let reply: ExchangeResponse = serde_json::from_slice(&body).context("the control plane's reply isn't an exchange")?;
            anyhow::ensure!(reply.header.session == session && reply.header.control == self.pin.control, "an exchange reply for another session: refused");
            self.w.link_state(self.pin.control, |l| l.last = Some(Instant::now()));
            Ok(reply)
        })
    }
}

/// `run` for the worker `wh serve` booted, if it booted one.
pub async fn run_installed(_shared: crate::hub::Shared) {
    if let Some(w) = super::installed() {
        run(w).await
    }
}

/// The worker's remote links, supervised in `serve`: one per pin, started
/// when it's pinned and stopped when it's left. A link whose Register is
/// refused 401 (revoked, or the worker enrolled again elsewhere) stops.
pub async fn run(w: Worker) {
    let mut running = Running::default();
    let running = &mut running.0;
    loop {
        let changed = w.remote.changed.notified();
        let pins = match w.pins() {
            Ok(p) => p,
            Err(e) => {
                say!("worker: reading its pins: {e:#}");
                Vec::new()
            }
        };
        let live: BTreeSet<ControlId> = pins.iter().filter(|p| p.stopped.is_none()).map(|p| p.control).collect();
        running.retain(|c, h| {
            let keep = live.contains(c) && !h.is_finished();
            if !keep {
                h.abort();
            }
            keep
        });
        for p in pins.into_iter().filter(|p| p.stopped.is_none()) {
            if !running.contains_key(&p.control) {
                let control = p.control;
                running.insert(control, tokio::spawn(link_loop(w.clone(), p)));
            }
        }
        tokio::select! {
            _ = changed => {}
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
        }
    }
}

/// The links `run` keeps: stopped with it (a task aborted drops this).
#[derive(Default)]
struct Running(HashMap<ControlId, tokio::task::JoinHandle<()>>);

impl Drop for Running {
    fn drop(&mut self) {
        for h in self.0.values() {
            h.abort();
        }
    }
}

/// One link, pumped until it's stopped: a failure is said and tried again
/// with backoff (1 s, doubling to 30 s); a 429 waits what it says; a
/// Register refused 401 stops it.
pub async fn link_loop(w: Worker, pin: Pin) {
    let control = pin.control;
    let link = match RemoteLink::new(&w, pin.clone()) {
        Ok(l) => Arc::new(l),
        Err(e) => {
            say!("worker: the link to {} can't start: {e:#}", pin.endpoint);
            return;
        }
    };
    let mut backoff = Duration::from_secs(1);
    loop {
        let registered = Instant::now();
        let r = w.pump(link.clone()).await;
        let Err(e) = r else { continue };
        if w.remote_stopped(control) && lock(&w.remote.links).get(&control).is_some_and(|l| l.revoked) {
            say!("worker: {} revoked this worker: its link stops", pin.endpoint);
            return;
        }
        let refused = e.downcast_ref::<Refused>();
        let wait = match refused {
            // Its Register refused: revoked here, or enrolled again (§10.3).
            Some(Refused { status: 401, error }) if lock(&link.session).is_none() && error.as_ref().and_then(|e| e.retry_after_ms).is_none() => {
                let why = error.as_ref().map(|e| e.message.clone()).unwrap_or_else(|| "refused".into());
                say!("worker: {} refused this worker's Register ({why}): its link stops", pin.endpoint);
                let stopped = format!("refused: {why}");
                w.link_state(control, |l| {
                    l.state = "stopped".into();
                    l.error = Some(stopped.clone());
                });
                let _ = w.journal(|j| j.set_meta(&format!("{META}{control}.stopped"), &stopped));
                return;
            }
            Some(Refused { error: Some(ApiError { retry_after_ms: Some(ms), .. }), .. }) => Duration::from_millis(*ms),
            _ => {
                if registered.elapsed() > Duration::from_secs(60) {
                    backoff = Duration::from_secs(1);
                }
                let b = backoff;
                backoff = (backoff * 2).min(Duration::from_secs(30));
                b
            }
        };
        // A 401 on an exchange (an older session): register again.
        *lock(&link.session) = None;
        w.link_state(control, |l| {
            l.state = if refused.is_some_and(|r| r.status == 429) { "waiting".into() } else { "failed".into() };
            l.error = Some(crate::runtime::redact_secrets(&format!("{e:#}")));
        });
        say!("worker: the link to {} stopped: {e:#}; again in {} ms", pin.endpoint, wait.as_millis());
        tokio::time::sleep(wait).await;
    }
}

// ---- remote attempts (§5.4 #3b, B1) -----------------------------------------------------

impl Worker {
    /// §5.4 #3b on a remote link: the worker admits its own exec. `exec:
    /// started` and `Started` commit in one journal transaction, and the
    /// wrapper hears only after.
    pub(super) fn exec_remote(&self, l: &Launch, a: &super::journal::Activation) -> Result<()> {
        self.tx(|t| {
            t.set_exec(l.binding, &ExecReport::Started)?;
            t.event(
                l.control,
                &Stream::Attempt { attempt: l.attempt },
                Lane::Control,
                &EventBody::Started { activation: a.activation, binding: l.binding, generation: l.generation },
            )?;
            Ok(())
        })?;
        if let Some(block) = l.block() {
            self.partition.insert(block);
        }
        self.events.notify_waiters();
        if let Some(d) = a.activate.as_ref().and_then(|x| x.launch.then_deliver.clone()) {
            let w = self.clone();
            let control = l.control;
            tokio::spawn(async move { w.deliver(control, &d).await });
        }
        Ok(())
    }

    /// A remote attempt whose agent ran: its end is the worker's (B1). Its
    /// process gone, under complete coverage (its pane shown gone, or its
    /// pane's foreground no longer the agent's pid), for the grace or on a
    /// full pass: `Ended` with a receipt (A19), or `Stopped {process_gone}`
    /// once it was canceled (A21). True when it handled the launch.
    pub(super) async fn settle_remote(&self, l: &Launch, f: &super::recover::Facts, full: bool) -> Result<Option<Option<crate::execution::transition::Evidence>>> {
        use super::observe::Seen;
        use crate::execution::transition::Evidence;
        if !self.is_remote(l.control) || !l.ran() {
            return Ok(None);
        }
        // A cancel that asked to close its pane, not proven yet: again.
        if l.fenced
            && !matches!(f.pane, Seen::Gone)
            && self.mem(|m| m.remote_close.contains(&(l.binding, l.spawn)))
            && let Some(block) = l.block()
            && self.close_with_proof(l.session(), block).await
        {
            self.end_remote(l, true)?;
            return Ok(Some(Some(Evidence::Gone)));
        }
        let reg = l.registered.as_ref();
        let gone = match &f.pane {
            Seen::Gone => true,
            Seen::Here(p) => p.pid.is_some() && reg.is_some_and(|r| p.pid != Some(r.pid)),
            Seen::Unknown => false,
        };
        if !gone || !f.complete {
            self.mem(|m| m.remote_gone.remove(&(l.binding, l.spawn)));
            return Ok(Some(Some(if f.complete { Evidence::Live } else { Evidence::Doubt })));
        }
        let since = self.mem(|m| *m.remote_gone.entry((l.binding, l.spawn)).or_insert_with(Instant::now));
        if !full && since.elapsed() < self.settings.gone_grace {
            return Ok(Some(Some(Evidence::Doubt)));
        }
        let closed = matches!(f.pane, Seen::Gone);
        self.end_remote(l, closed)?;
        Ok(Some(Some(Evidence::Gone)))
    }

    /// The end of a remote attempt whose process is gone: `Stopped
    /// {process_gone}` if it was canceled, else `Ended` with the worker's
    /// receipt, in one journal transaction with its reservation released.
    /// Said even when its reservation went already (an `Ended` before the
    /// cancel came: the cancel's stop still needs its proof, A21).
    pub(super) fn end_remote(&self, l: &Launch, closed: bool) -> Result<()> {
        let pin = self.pins()?.into_iter().find(|p| p.control == l.control);
        let Some(pin) = pin else { bail!("{}'s control plane isn't pinned here", l.attempt) };
        let stream = Stream::Attempt { attempt: l.attempt };
        let workspace = WorkspaceDisposition::Kept;
        let said = self.tx(|t| {
            let open = match t.reservation_of(l.control, l.attempt)? {
                Some(r) if matches!(r.state, ReservationState::Held | ReservationState::Preparing | ReservationState::Launched) => {
                    t.set_reservation(r.offer, ReservationState::Released)?;
                    true
                }
                _ => false,
            };
            let fenced = t.fenced(l.control, l.attempt)?;
            if fenced {
                t.event(l.control, &stream, Lane::Control, &EventBody::Stopped { never_started: false, process_gone: true, workspace })?;
                return Ok(true);
            }
            if !open {
                return Ok(false);
            }
            let receipt = Receipt {
                v: 1,
                class: ReceiptClass::Worker,
                control: l.control,
                worker: pin.worker,
                enrollment: pin.enrollment,
                boot: self.boot,
                attempt: l.attempt,
                binding: Some((l.binding, l.generation)),
                outcome: Outcome::Exited,
                reason: if closed { ReasonCode::PaneClosed } else { ReasonCode::AgentExited },
                exit: None,
                events_through: t.next_seq(l.control, &stream)?,
                workspace,
                outputs: vec![],
                at: crate::time::now_ms(),
            };
            t.event(l.control, &stream, Lane::Control, &EventBody::Ended { receipt: self.signer.sign(&receipt) })?;
            Ok(true)
        })?;
        if let Some(b) = l.block() {
            self.partition.remove(b);
        }
        self.mem(|m| {
            m.remote_gone.remove(&(l.binding, l.spawn));
            m.remote_close.remove(&(l.binding, l.spawn));
        });
        if said {
            self.events.notify_waiters();
        }
        Ok(())
    }

    /// A Cancel (or Welcome's Stop) of a remote attempt whose agent ran:
    /// its pane closed (or, keeping it, the agent interrupted), then its
    /// process gone proves the stop (A21) as the sweep sees it. One whose
    /// end was said already (its process gone) says `Stopped` now. True
    /// when it handled the launch.
    pub(super) async fn stop_remote(&self, l: &Launch, close_pane: bool) -> Result<bool> {
        if !self.is_remote(l.control) || !l.ran() {
            return Ok(false);
        }
        let ended = self.read(|t| {
            Ok(t.reservation_of(l.control, l.attempt)?.is_none_or(|r| !matches!(r.state, ReservationState::Held | ReservationState::Preparing | ReservationState::Launched)))
        })?;
        if ended {
            self.end_remote(l, true)?;
            return Ok(true);
        }
        let Some(block) = l.block() else { return Ok(true) };
        if close_pane {
            // Until its close is proven, each sweep tries again (as C2).
            self.mem(|m| m.remote_close.insert((l.binding, l.spawn)));
            if self.close_with_proof(l.session(), block).await {
                self.end_remote(l, true)?;
            }
        } else {
            let session = l.session().map(str::to_string).or_else(|| match self.observe.pane(block) {
                super::observe::Seen::Here(p) => Some(p.session),
                _ => None,
            });
            if let Some(s) = session {
                let _ = self.rex.keys(&s, block, &["escape"]).await;
            }
        }
        Ok(true)
    }
}

// ---- the owner's routes on this hub (§9.5's `wh worker`) -------------------------------

pub fn routes() -> Router<crate::hub::Shared> {
    Router::new().route("/api/v1/worker", get(status_route)).route("/api/v1/worker/enroll", post(enroll_route)).route("/api/v1/worker/leave", post(leave_route))
}

fn this_worker(shared: &crate::hub::Shared) -> Option<Worker> {
    shared.lock().runs.worker.clone().or_else(super::installed)
}

fn fail(status: StatusCode, msg: impl std::fmt::Display) -> Response {
    let code = match status {
        StatusCode::NOT_FOUND => crate::execution::codes::ErrorCode::NotFound,
        StatusCode::CONFLICT => crate::execution::codes::ErrorCode::InvalidState,
        StatusCode::BAD_REQUEST => crate::execution::codes::ErrorCode::Malformed,
        StatusCode::FORBIDDEN => crate::execution::codes::ErrorCode::Forbidden,
        _ => crate::execution::codes::ErrorCode::Unavailable,
    };
    let mut e = crate::control::accept::api_error(code, crate::runtime::redact_secrets(&msg.to_string()));
    e.message = e.message.trim_end_matches('.').to_string() + ".";
    (status, axum::Json(json!({ "error": e }))).into_response()
}

async fn status_route(State(shared): State<crate::hub::Shared>) -> Response {
    let Some(w) = this_worker(&shared) else { return fail(StatusCode::NOT_FOUND, "This hub runs no worker") };
    match w.status() {
        Ok(v) => axum::Json(v).into_response(),
        Err(e) => fail(StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}")),
    }
}

#[derive(Deserialize)]
struct EnrollBody {
    server: String,
    code: String,
    #[serde(default)]
    name: Option<String>,
}

async fn enroll_route(State(shared): State<crate::hub::Shared>, axum::Json(b): axum::Json<EnrollBody>) -> Response {
    let Some(w) = this_worker(&shared) else { return fail(StatusCode::NOT_FOUND, "This hub runs no worker") };
    if let Some(n) = &b.name
        && !enroll::label_ok(n)
    {
        return fail(StatusCode::BAD_REQUEST, "A worker's name is 1 to 40 letters, digits, dashes, dots or underscores");
    }
    match w.enroll(&b.server, &b.code, b.name.as_deref()).await {
        Ok(p) => axum::Json(json!({ "pin": p })).into_response(),
        Err(e) => {
            let status = match e.downcast_ref::<Refused>() {
                Some(r) => StatusCode::from_u16(r.status).unwrap_or(StatusCode::BAD_GATEWAY),
                None if format!("{e:#}").contains("refused the code") => StatusCode::FORBIDDEN,
                None => StatusCode::BAD_GATEWAY,
            };
            fail(status, format!("{e:#}"))
        }
    }
}

#[derive(Deserialize, Default)]
struct LeaveBody {
    #[serde(default)]
    control: Option<ControlId>,
}

async fn leave_route(State(shared): State<crate::hub::Shared>, body: axum::body::Bytes) -> Response {
    let Some(w) = this_worker(&shared) else { return fail(StatusCode::NOT_FOUND, "This hub runs no worker") };
    let b: LeaveBody = if body.is_empty() { LeaveBody::default() } else { serde_json::from_slice(&body).unwrap_or_default() };
    match w.leave(b.control) {
        Ok(p) => axum::Json(json!({ "left": p })).into_response(),
        Err(e) => fail(StatusCode::CONFLICT, format!("{e:#}")),
    }
}

#[cfg(test)]
mod tests;
