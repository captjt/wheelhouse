//! The worker's local endpoint (docs/fleet-v2.md §8.1, §8.3): the
//! wrapper's routes, `/worker/local/v1/*`, on the hub's unix socket
//! (`paths::socket`, mode 0600) only. A worker-only install serves the
//! same routes on its own socket.
//!
//! - `register {correlation, block, pid}`: the wrapper proves its pane.
//! - `activate {correlation}`: held up to 25 s; the `Launch` once an
//!   Activate for its binding is consumed, or `{"wait": true}`.
//! - `exec {correlation, ok, why?}`: admission before the agent runs (B2, N1).

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde::Deserialize;
use serde_json::{Value, json};

use super::journal::Consumed;
use super::{Admission, ExecStart, Worker};
use crate::execution::codes::{ApiError, ErrorCode, ReasonCode};
use crate::execution::ids::CorrelationId;
use crate::execution::journal::{CreateOutcome, ExecReport, WrapperRegistration};
use crate::execution::wire::{EventBody, Lane, Stream};

pub const REGISTER: &str = "/worker/local/v1/register";
pub const ACTIVATE: &str = "/worker/local/v1/activate";
pub const EXEC: &str = "/worker/local/v1/exec";

/// The routes, for the hub's socket alone (never its HTTP or tailnet listeners).
pub fn router(w: Worker) -> Router {
    Router::new().route(REGISTER, post(register)).route(ACTIVATE, post(activate)).route(EXEC, post(exec)).with_state(w)
}

#[derive(Deserialize)]
pub struct RegisterBody {
    pub correlation: CorrelationId,
    pub block: String,
    pub pid: u32,
}

#[derive(Deserialize)]
pub struct ActivateBody {
    pub correlation: CorrelationId,
}

#[derive(Deserialize)]
pub struct ExecBody {
    pub correlation: CorrelationId,
    pub ok: bool,
    #[serde(default)]
    pub why: Option<String>,
}

/// `{"error": ApiError}`, with its status (§3.5).
pub fn error(code: ErrorCode, message: &str) -> Response {
    let correlation = super::journal::random_id().short();
    let e = ApiError { code, message: message.to_string(), retry: code.retry(), correlation, revision: None, run: None, docket: None, retry_after_ms: None };
    let status = StatusCode::from_u16(code.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(json!({ "error": e }))).into_response()
}

fn failed(e: anyhow::Error) -> Response {
    say!("worker: the local endpoint: {e:#}");
    error(ErrorCode::Unavailable, "The worker couldn't use its journal: try again.")
}

fn wait() -> Response {
    (StatusCode::OK, Json(json!({ "wait": true }))).into_response()
}

const GONE: &str = "This launch was replaced: this pane gets nothing.";
const CANCELED: &str = "This run was canceled: Wheelhouse didn't start this agent.";

/// C6: a launch hands its Launch only to the wrapper in its own pane.
/// Registered from another block than the one Rex made: 409.
fn not_its_pane(l: &super::journal::Launch) -> Option<Response> {
    match (&l.create, &l.registered) {
        (CreateOutcome::Created { block, .. }, Some(r)) if &r.block != block => Some(error(ErrorCode::DuplicateWrapper, DUPLICATE)),
        _ => None,
    }
}

/// How a refused exec is journaled: `exec: refused` with its reason's
/// snake-case name first, so a reconciliation after a restart ends the
/// launch the same way (C3). A canceled run is `canceled_by_owner`.
pub fn refusal_why(reason: ReasonCode, detail: &str) -> String {
    let code = serde_json::to_value(reason).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_else(|| "other".into());
    if detail.is_empty() { code } else { format!("{code}: {detail}") }
}

/// The reason a refused exec was journaled with (`refusal_why`).
pub fn refusal_of(why: &str) -> ReasonCode {
    let code = why.split(':').next().unwrap_or_default().trim();
    serde_json::from_value(serde_json::Value::String(code.to_string())).unwrap_or(ReasonCode::NotAdmitted)
}
const DUPLICATE: &str = "Another pane already holds this launch: this one gets nothing.";

/// §8.3 step 2. Void: 410, and the worker closes the pane. Another pane or
/// pid holds it: 409. A registration before the create's reply proves the
/// creation and fills in the identity.
async fn register(State(w): State<Worker>, Json(b): Json<RegisterBody>) -> Response {
    match w.register(&b) {
        Ok(r) => r,
        Err(e) => failed(e),
    }
}

impl Worker {
    pub fn register(&self, b: &RegisterBody) -> anyhow::Result<Response> {
        let Some(l) = self.read(|t| t.launch_by_correlation(b.correlation))? else {
            return Ok(error(ErrorCode::NotFound, "No launch has this correlation: this pane gets nothing."));
        };
        // Void, or a create Rex said made nothing: this pane gets nothing,
        // and the worker closes it.
        let not_created = matches!(l.create, CreateOutcome::NotCreated { .. }) && self.tx(|t| t.void_launch(l.binding, l.spawn, ReasonCode::NotCreated))?;
        if l.void.is_some() || not_created {
            let w = self.clone();
            let block = b.block.clone();
            tokio::spawn(async move { w.close_with_proof(None, &block).await });
            return Ok(error(ErrorCode::Gone, GONE));
        }
        if let Some(r) = &l.registered {
            return Ok(if r.block == b.block && r.pid == b.pid { wait() } else { error(ErrorCode::DuplicateWrapper, DUPLICATE) });
        }
        if let CreateOutcome::Created { block, .. } = &l.create
            && block != &b.block
        {
            return Ok(error(ErrorCode::DuplicateWrapper, DUPLICATE));
        }
        let session = match self.observe.pane(&b.block) {
            super::observe::Seen::Here(p) => p.session,
            _ => String::new(),
        };
        let reg = WrapperRegistration { block: b.block.clone(), pid: b.pid, at: crate::time::now_ms() };
        // The first registration wins, in its own transaction: a second
        // wrapper racing it gets 409 (C6).
        let first = self.tx(|t| {
            if !t.set_registered(l.binding, l.spawn, &reg)? {
                return Ok(false);
            }
            if !matches!(l.create, CreateOutcome::Created { .. }) {
                t.set_create(l.binding, l.spawn, &CreateOutcome::Created { session, window: None, block: b.block.clone() })?;
            }
            t.event(l.control, &Stream::Attempt { attempt: l.attempt }, Lane::Run, &EventBody::Registered { binding: l.binding, block: b.block.clone() })?;
            Ok(true)
        })?;
        if !first {
            return Ok(error(ErrorCode::DuplicateWrapper, DUPLICATE));
        }
        crate::fault::point("wrapper.registered");
        // Held for its control plane at once (M2-B r1, N5).
        self.hold_block(l.control, l.attempt, &b.block);
        self.made(&b.block);
        self.events.notify_waiters();
        Ok(wait())
    }
}

/// §8.3 steps 3 and 4: the same `Launch` to the same registered wrapper,
/// consumed once (V6: never for a void launch).
async fn activate(State(w): State<Worker>, Json(b): Json<ActivateBody>) -> Response {
    let until = tokio::time::Instant::now() + w.settings.activate_hold;
    loop {
        let notified = w.activations.notified();
        match w.try_activate(b.correlation).await {
            Ok(Some(r)) => return r,
            Ok(None) => {}
            Err(e) => return failed(e),
        }
        if tokio::time::timeout_at(until, notified).await.is_err() {
            return wait();
        }
    }
}

impl Worker {
    /// The wrapper's poll: `Some` answers it now; `None` waits for an Activate.
    pub async fn try_activate(&self, correlation: CorrelationId) -> anyhow::Result<Option<Response>> {
        let Some(l) = self.read(|t| t.launch_by_correlation(correlation))? else {
            return Ok(Some(error(ErrorCode::NotFound, "No launch has this correlation.")));
        };
        if l.void.is_some() {
            return Ok(Some(error(ErrorCode::Gone, GONE)));
        }
        if l.registered.is_none() {
            return Ok(Some(error(ErrorCode::Malformed, "Register first.")));
        }
        if let Some(r) = not_its_pane(&l) {
            return Ok(Some(r));
        }
        let Some(a) = &l.activation else { return Ok(None) };
        if matches!(a.exec, Some(ExecReport::Refused { .. })) {
            return Ok(Some(error(ErrorCode::AlreadyEnded, "Wheelhouse didn't start this agent.")));
        }
        // Every refusal is checked in the consume's own transaction (C4): a
        // Cancel's fence can't slip in between a read and the consume.
        let at = Some((self.boot, self.mono_ms()));
        match self.tx(|t| t.consume_at(l.binding, l.spawn, at))? {
            Consumed::Now => crate::fault::point("activate.consumed"),
            Consumed::Already => {}
            Consumed::Missing => return Ok(None),
            Consumed::Void => return Ok(Some(error(ErrorCode::Gone, GONE))),
            Consumed::Fenced => return Ok(Some(error(ErrorCode::AlreadyEnded, CANCELED))),
            Consumed::OtherBoot | Consumed::Expired => return Ok(Some(error(ErrorCode::Gone, "This agent's activation expired."))),
        }
        let Some(act) = &a.activate else {
            return Ok(Some(error(ErrorCode::Gone, "This agent's activation is gone.")));
        };
        // The Launch for the wrapper, with this worker's PATH (S6); a
        // delivery after it is the worker's, not the wrapper's.
        let mut launch = act.launch.clone();
        launch.then_deliver = None;
        launch.env.insert("PATH".into(), self.path_env().await);
        Ok(Some((StatusCode::OK, Json(serde_json::to_value(&launch)?)).into_response()))
    }
}

/// §8.3 step 5 (B2, N1, N10). Embedded: journal `admitting`, let go of the
/// journal, admit (A11, or A23a), then journal `started` and answer 200.
/// The wrapper execs only after that 200.
async fn exec(State(w): State<Worker>, Json(b): Json<ExecBody>) -> Response {
    match w.exec(&b).await {
        Ok(r) => r,
        Err(e) => failed(e),
    }
}

impl Worker {
    pub async fn exec(&self, b: &ExecBody) -> anyhow::Result<Response> {
        let Some(l) = self.read(|t| t.launch_by_correlation(b.correlation))? else {
            return Ok(error(ErrorCode::NotFound, "No launch has this correlation."));
        };
        let Some(a) = l.activation.clone().filter(|a| a.consumed_at.is_some()) else {
            return Ok(error(ErrorCode::StaleRevision, "This agent isn't activated: poll activate first."));
        };
        if let Some(r) = not_its_pane(&l) {
            return Ok(r);
        }
        let start = ExecStart {
            control: l.control,
            attempt: l.attempt,
            binding: l.binding,
            generation: l.generation,
            activation: a.activation,
            session: l.session().unwrap_or_default().to_string(),
            block: l.block().unwrap_or_default().to_string(),
        };
        if !b.ok {
            let why = b.why.clone().unwrap_or_else(|| "the agent didn't start".into());
            if l.ran() {
                // N10: after its admission, the tracker ends it (A19t, failed).
                self.tx(|t| t.set_exec(l.binding, &ExecReport::Failed { why: why.clone() }))?;
                if let Some(admit) = self.admit() {
                    admit.exec_failed(&start, &why);
                }
            } else {
                // C3: before its admission, nothing ran: the launch ends now,
                // its pane closed with proof, then `NotAdmitted {exec_failed}`
                // (A12), or `Stopped {never_started}` if it was canceled.
                let refused = ExecReport::Refused { why: refusal_why(ReasonCode::ExecFailed, &why) };
                self.tx(|t| t.set_exec(l.binding, &refused))?;
                let w = self.clone();
                tokio::spawn(async move { w.end_refused(&l).await });
            }
            return Ok((StatusCode::OK, Json(json!({}))).into_response());
        }
        match &a.exec {
            Some(ExecReport::Started) => return Ok((StatusCode::OK, Json(json!({}))).into_response()),
            Some(ExecReport::Refused { .. }) => return Ok(error(ErrorCode::AlreadyEnded, "Wheelhouse didn't start this agent.")),
            _ => {}
        }
        // C1: canceled before its admission: no admission now, the Cancel
        // stops it.
        if l.fenced {
            return Ok(error(ErrorCode::AlreadyEnded, CANCELED));
        }
        // A remote control plane's attempt: the worker admits it (§5.4 #3b).
        if self.is_remote(l.control) {
            self.exec_remote(&l, &a)?;
            return Ok((StatusCode::OK, Json(json!({}))).into_response());
        }
        let Some(admit) = self.admit().cloned() else {
            return Ok(error(ErrorCode::Unavailable, "Wheelhouse can't start agents here yet: try again."));
        };
        self.tx(|t| t.set_exec(l.binding, &ExecReport::Admitting))?;
        crate::fault::point("exec.admitting");
        // No journal lock from here: admission takes the hub's (§5.4).
        match admit.started(&start) {
            Admission::Admitted => {
                crate::fault::point("exec.admitted");
                self.tx(|t| t.set_exec(l.binding, &ExecReport::Started))?;
                if let Some(block) = l.block() {
                    self.hold_block(l.control, l.attempt, block);
                }
                if let Some(d) = a.activate.as_ref().and_then(|x| x.launch.then_deliver.clone()) {
                    let w = self.clone();
                    let control = l.control;
                    tokio::spawn(async move { w.deliver(control, &d).await });
                }
                Ok((StatusCode::OK, Json(json!({}))).into_response())
            }
            Admission::Refused { reason, canceled } => {
                let why = refusal_why(if canceled { ReasonCode::CanceledByOwner } else { reason }, "");
                self.tx(|t| t.set_exec(l.binding, &ExecReport::Refused { why }))?;
                let w = self.clone();
                tokio::spawn(async move { w.end_refused(&l).await });
                let (code, msg) = if canceled {
                    (ErrorCode::AlreadyEnded, "This run was canceled: Wheelhouse didn't start this agent.")
                } else {
                    (ErrorCode::DocketNotWritable, "This Mac doesn't write the docket now: Wheelhouse didn't start this agent.")
                };
                Ok(error(code, msg))
            }
            Admission::Unavailable(why) => {
                say!("worker: {} wasn't admitted yet: {why}", l.attempt);
                Ok(error(ErrorCode::Unavailable, "Wheelhouse couldn't start this agent yet: try again."))
            }
        }
    }

    /// An exec that won't happen (refused by the control plane, or failed
    /// before its admission): once the wrapper has gone, its pane closed
    /// with proof, then the end its journal says (`recover::end_unstarted`).
    /// Without proof yet, the sweep tries again each pass (C2).
    async fn end_refused(&self, l: &super::journal::Launch) {
        // The wrapper exits on its answer: give it a moment, then close.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let Ok(Some(now)) = self.read(|t| t.launch(l.binding, l.spawn)) else { return };
        if let Err(e) = self.end_unstarted(&now, true).await {
            say!("worker: ending {}: {e:#}", l.attempt);
        }
    }
}

/// What a 2xx body carries for the wrapper: a Launch, or a wait.
pub fn is_wait(v: &Value) -> bool {
    v["wait"] == json!(true)
}
