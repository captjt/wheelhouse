//! The worker's local endpoint: the
//! wrapper's routes, `/worker/local/v1/*`, on the hub's unix socket
//! (`paths::socket`, mode 0600) only. A worker-only install serves the
//! same routes on its own socket.
//!
//! - `register {correlation, block, pid}`: the wrapper proves its pane.
//! - `activate {correlation}`: held up to 25 s; the `Launch` once an
//!   Activate for its binding is consumed, or `{"wait": true}`.
//! - `exec {correlation, ok, why?}`: admission before the agent runs.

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

/// `{"error": ApiError}`, with its status.
pub fn error(code: ErrorCode, message: &str) -> Response {
    let correlation = super::journal::random_id().short();
    let e = ApiError {
        code,
        message: message.to_string(),
        retry: code.retry(),
        correlation,
        revision: None,
        run: None,
        docket: None,
        retry_after_ms: None,
        delivery: None,
        binding: None,
    };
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

/// A launch hands its Launch only to the wrapper in its own pane.
/// Registered from another block than the one Rex made: 409.
fn not_its_pane(l: &super::journal::Launch) -> Option<Response> {
    match (&l.create, &l.registered) {
        (CreateOutcome::Created { block, .. }, Some(r)) if &r.block != block => Some(error(ErrorCode::DuplicateWrapper, DUPLICATE)),
        _ => None,
    }
}

/// How a refused exec is journaled: `exec: refused` with its reason's
/// snake-case name first, so a reconciliation after a restart ends the
/// launch the same way. A canceled run is `canceled_by_owner`.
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

/// A wrapper's registration. Void: 410, and the worker closes the pane. Another pane or
/// pid holds it: 409. A registration before the create's reply proves the
/// creation and fills in the identity.
async fn register(State(w): State<Worker>, peer: SocketPeer, Json(b): Json<RegisterBody>) -> Response {
    // On a host worker, the pid a wrapper registers is its own or its direct
    // parent's (`SO_PEERCRED`/`LOCAL_PEEREPID`). Inside a Kubernetes sandbox
    // pod, `worker` and `rex` do not share a PID namespace, so the 0600 socket
    // on `/run/wh`, the 128-bit correlation secret, and Rex's pane block ID
    // govern registration instead of `ps` ancestry.
    if !w.is_sandbox() {
        if peer.on_socket && peer.pid.is_none() {
            return error(ErrorCode::Forbidden, "Wheelhouse can't tell which process is registering on its socket.");
        }
        if let Some(p) = peer.pid
            && p != b.pid as i32
            && !may_register(&ancestry().await, p, b.pid as i32)
        {
            return error(ErrorCode::Forbidden, "The pid a wrapper registers is its own, or its parent's.");
        }
    }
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
        // wrapper racing it gets 409.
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
        // Held for its control plane at once.
        self.hold_block(l.control, l.attempt, &b.block);
        self.made(&b.block);
        self.events.notify_waiters();
        Ok(wait())
    }
}

/// Check that a socket peer calling `/activate` or `/exec` is the launch's
/// live registered wrapper or a process under it. On a
/// Unix socket (`OnSocket`), a missing peer pid fails closed.
async fn check_wrapper_peer(w: &Worker, peer: SocketPeer, correlation: CorrelationId, message: &str) -> Option<Response> {
    if w.is_sandbox() {
        return None;
    }
    if peer.on_socket && peer.pid.is_none() {
        return Some(error(ErrorCode::Forbidden, "Wheelhouse can't tell which process is calling on its socket."));
    }
    if let Some(p) = peer.pid
        && let Ok(Some(l)) = w.read(|t| t.launch_by_correlation(correlation))
        && let Some(r) = &l.registered
        && p != r.pid as i32
        && !may_activate(&ancestry().await, p, r.pid as i32)
    {
        return Some(error(ErrorCode::Forbidden, message));
    }
    None
}

/// The same `Launch` to the same registered wrapper,
/// consumed once (never for a void launch).
async fn activate(State(w): State<Worker>, peer: SocketPeer, Json(b): Json<ActivateBody>) -> Response {
    // Only the live registered wrapper, or a process under it, asks for its
    // Launch. When the kernel's peer pid already equals the
    // registered wrapper's (`p == r.pid`), skip `ps`: a real wrapper connects
    // directly, so spawning `ps` proves nothing more and stalls `/activate`
    // past `launch.created` (leaving the activation unconsumed across a
    // restart, `ActivationExpired`). Any other caller checks `ps` via
    // `may_activate`; a dead wrapper's child is refused and the liveness
    // sweep takes it as gone (`WrapperGone`). On a Unix socket (`OnSocket`),
    // a missing peer pid fails closed.
    if let Some(resp) = check_wrapper_peer(&w, peer, b.correlation, "This launch's Launch goes to its own live wrapper.").await {
        return resp;
    }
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
        // Every refusal is checked in the consume's own transaction: a
        // Cancel's fence can't slip in between a read and the consume.
        let at = Some((self.boot, self.mono_ms()));
        let fresh = match self.tx(|t| t.consume_at(l.binding, l.spawn, at))? {
            Consumed::Now => {
                crate::fault::point("activate.consumed");
                true
            }
            Consumed::Already => false,
            Consumed::Missing => return Ok(None),
            Consumed::Void => return Ok(Some(error(ErrorCode::Gone, GONE))),
            Consumed::Fenced => return Ok(Some(error(ErrorCode::AlreadyEnded, CANCELED))),
            Consumed::OtherBoot | Consumed::Expired => return Ok(Some(error(ErrorCode::Gone, "This agent's activation expired."))),
        };
        let Some(act) = &a.activate else {
            return Ok(Some(error(ErrorCode::Gone, "This agent's activation is gone.")));
        };
        // The Launch for the wrapper, with this worker's PATH; a
        // delivery after it is the worker's, not the wrapper's.
        let mut launch = act.launch.clone();
        launch.then_deliver = None;
        if launch.disable_codex_mcp
            && let Some(program) = launch.argv.first().cloned()
        {
            let extra = tokio::task::spawn_blocking(move || crate::review::agentcli::codex_mcp_off(&program)).await.unwrap_or_default();
            apply_codex_mcp_off(&mut launch, extra);
        }
        if let Some(sb) = self.sandbox() {
            apply_sandbox_codex_flags(&mut launch);
            // In a Kubernetes sandbox, preserve the `rex` container's PATH unless
            // bootstrap explicitly overrides it, omit WH_SOCKET (the wrapper socket
            // does not proxy `/agent/v1/*`), and point the agent's `wh` and hooks
            // directly at the control plane through the in-cluster TCP relay.
            if let Some(path) = &self.settings.path {
                launch.env.insert("PATH".into(), path.clone());
            }
            launch.env.remove("WH_SOCKET");
            if !launch.unset.iter().any(|k| k == "WH_SOCKET") {
                launch.unset.push("WH_SOCKET".into());
            }
            launch.env.insert("WH_CONTROL".into(), sb.bootstrap.control_url.clone());
            if let Some(relay) = &sb.bootstrap.relay {
                launch.env.insert("WH_CONTROL_RELAY".into(), relay.clone());
            } else {
                launch.env.remove("WH_CONTROL_RELAY");
            }
            launch.env.insert("WH_RUN".into(), l.attempt.run.hex());
            launch.env.insert("WH_BINDING".into(), l.binding.hex());
            launch.env.remove(TOKEN_FILE);
            if launch.token {
                match self.run_token(&l, fresh).await {
                    Ok(Some(file)) => {
                        launch.env.insert(TOKEN_FILE.into(), file.to_string_lossy().into_owned());
                    }
                    Ok(None) => {}
                    Err(e) => {
                        say!("worker: {}'s run token: {e:#}; the wrapper asks again", l.attempt);
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                        return Ok(Some(wait()));
                    }
                }
            }
        } else {
            launch.env.insert("PATH".into(), self.path_env().await);
            // A remote run's agent reaches `wh` through this worker: its
            // socket, its run and binding, and its token's file. These are the
            // worker's to say, and win over the Activate's.
            if self.is_remote(l.control) {
                launch.env.insert("WH_SOCKET".into(), self.settings.socket.to_string_lossy().into_owned());
                launch.env.insert("WH_RUN".into(), l.attempt.run.hex());
                launch.env.insert("WH_BINDING".into(), l.binding.hex());
                launch.env.remove(TOKEN_FILE);
                if launch.token {
                    match self.run_token(&l, fresh).await {
                        Ok(Some(file)) => {
                            launch.env.insert(TOKEN_FILE.into(), file.to_string_lossy().into_owned());
                        }
                        Ok(None) => {}
                        // The control plane can't be reached: the wrapper asks
                        // again, within its own budget.
                        Err(e) => {
                            say!("worker: {}'s run token: {e:#}; the wrapper asks again", l.attempt);
                            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                            return Ok(Some(wait()));
                        }
                    }
                }
            }
        }
        Ok(Some((StatusCode::OK, Json(serde_json::to_value(&launch)?)).into_response()))
    }
}

/// The wrapper's exec report. Embedded: journal `admitting`, let go of the
/// journal, admit (A11, or A23a), then journal `started` and answer 200.
/// The wrapper execs only after that 200.
async fn exec(State(w): State<Worker>, peer: SocketPeer, Json(b): Json<ExecBody>) -> Response {
    if !w.is_sandbox() {
        if peer.on_socket && peer.pid.is_none() {
            return error(ErrorCode::Forbidden, "Wheelhouse can't tell which process is calling on its socket.");
        }
        if let Some(p) = peer.pid
            && let Ok(Some(l)) = w.read(|t| t.launch_by_correlation(b.correlation))
            && let Some(r) = &l.registered
        {
            let post_admission = matches!(l.activation.as_ref().and_then(|a| a.exec.as_ref()), Some(ExecReport::Started | ExecReport::Failed { .. } | ExecReport::Refused { .. }));
            if !b.ok && post_admission {
                // Once admitted, the wrapper's pid belongs to the agent and
                // its children. Accept a post-admission exec failure only from
                // the registered pid itself while its `ps comm` is still the
                // wrapper (`wh __activate` before `execvp` succeeds).
                let wrapper = w.settings.wrapper_name();
                let ok = p == r.pid as i32 && ancestry().await.get(&p).is_some_and(|(_, comm)| comm == &wrapper);
                if !ok {
                    return error(ErrorCode::Forbidden, "Only a launch's own live wrapper reports a post-admission exec failure.");
                }
            } else if p != r.pid as i32 && !may_activate(&ancestry().await, p, r.pid as i32) {
                return error(ErrorCode::Forbidden, "Only a launch's own live wrapper reports its exec.");
            }
        }
    }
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
            // A repeat `ok: false` after `Failed` or `Refused` is a no-op.
            if matches!(a.exec, Some(ExecReport::Failed { .. } | ExecReport::Refused { .. })) {
                return Ok((StatusCode::OK, Json(json!({}))).into_response());
            }
            let why = b.why.clone().unwrap_or_else(|| "the agent didn't start".into());
            if l.ran() {
                // After its admission, the embedded tracker ends it
                // (A19t, failed). On a remote worker, journal `Failed` and
                // `ExecFailed` in one transaction, and never emit
                // `Ended` or `Stopped` from this POST: `settle_remote` ends
                // it once the wrapper process is actually seen gone.
                if self.is_remote(l.control) {
                    self.tx(|t| {
                        t.set_exec(l.binding, &ExecReport::Failed { why: why.clone() })?;
                        t.event(l.control, &Stream::Attempt { attempt: l.attempt }, Lane::Run, &EventBody::ExecFailed { binding: l.binding, why: why.clone() })
                    })?;
                    self.events.notify_waiters();
                } else {
                    self.tx(|t| t.set_exec(l.binding, &ExecReport::Failed { why: why.clone() }))?;
                    if let Some(admit) = self.admit() {
                        admit.exec_failed(&start, &why);
                    }
                }
            } else {
                // Before its admission, nothing ran: the launch ends now,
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
            Some(ExecReport::Failed { .. } | ExecReport::Refused { .. }) => return Ok(error(ErrorCode::AlreadyEnded, "Wheelhouse didn't start this agent.")),
            _ => {}
        }
        // Canceled before its admission: no admission now, the Cancel
        // stops it.
        if l.fenced {
            return Ok(error(ErrorCode::AlreadyEnded, CANCELED));
        }
        // A remote control plane's attempt: the worker admits it.
        if self.is_remote(l.control) {
            self.exec_remote(&l, &a)?;
            return Ok((StatusCode::OK, Json(json!({}))).into_response());
        }
        let Some(admit) = self.admit().cloned() else {
            return Ok(error(ErrorCode::Unavailable, "Wheelhouse can't start agents here yet: try again."));
        };
        self.tx(|t| t.set_exec(l.binding, &ExecReport::Admitting))?;
        crate::fault::point("exec.admitting");
        // No journal lock from here: admission takes the hub's.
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
    /// Without proof yet, the sweep tries again each pass.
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

// ---- the agent's `wh` through its worker ------------------------------------------------

/// The variable that names a run token's file.
pub const TOKEN_FILE: &str = "WH_RUN_TOKEN_FILE";

/// A connection's peer on the socket: its process and user, from the
/// kernel (`LOCAL_PEEREPID` and `getpeereid` on macOS, `SO_PEERCRED` on
/// Linux), never from anything the caller says. One type with
/// `crate::peer`'s, so the agent's routes and the agent-answer check
/// read the same `ConnectInfo`.
pub use crate::peer::Peer;

/// Serve `app` on the socket, each request knowing its peer ([`Peer`]).
pub async fn serve(listener: tokio::net::UnixListener, app: Router) -> std::io::Result<()> {
    crate::peer::serve(listener, app).await
}

/// What the agent routes need: the worker, and the hub it runs in (for a
/// preview on this Mac, its checks' settings, a hook from a pane that's
/// no run's any more).
#[derive(Clone)]
pub struct Agents {
    w: Worker,
    hub: Option<crate::hub::Shared>,
}

/// `app`, with `/agent/v1/*` answered by the worker for the run whose pane
/// the caller is in: hooks as `Hook` events on its attempt's stream, a
/// share and checks on this Mac, the rest forwarded to the run's control
/// plane with its token, signed as this worker too.
pub fn with_agents(app: Router, w: Worker, hub: Option<crate::hub::Shared>) -> Router {
    app.layer(axum::middleware::from_fn_with_state(Agents { w, hub }, agent_routes))
}

async fn agent_routes(State(a): State<Agents>, req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    if !crate::control::agent_api::is_route(req.uri().path()) {
        return next.run(req).await;
    }
    a.handle(req).await
}

/// A run's own folder on this worker: `<journal>/runs/<run>.<n>` (or
/// `<run_dir_root>/<run>.<n>` in sandbox mode), mode `0700`.
impl Worker {
    pub fn run_dir(&self, a: crate::execution::ids::AttemptRef) -> anyhow::Result<std::path::PathBuf> {
        if let Some(root) = &self.settings.run_dir_root {
            return Ok(root.join(format!("{}.{}", a.run, a.n)));
        }
        let base = self.journal(|j| Ok(j.path().parent().map(|p| p.to_path_buf()).unwrap_or_default()))?;
        Ok(base.join("runs").join(format!("{}.{}", a.run, a.n)))
    }

    /// The secret of a launch's run token, minted by this worker for its
    /// binding and generation via HKDF/HMAC-SHA-256: made again whenever it's
    /// needed, never stored, never read back from the agent's file.
    pub fn run_secret(&self, l: &super::journal::Launch) -> String {
        crate::control::agent_api::mint(&self.signer.key(), l.control, l.binding, l.generation)
    }

    /// Legacy Ed25519 run token secret for active in-flight runs launched before
    /// the HKDF/HMAC-SHA-256 migration.
    pub(crate) fn legacy_run_secret(&self, l: &super::journal::Launch) -> Option<String> {
        crate::control::agent_api::mint_legacy_ed25519(&self.signer.key(), l.control, l.binding, l.generation)
    }

    /// Active token secret for `claim_token`: returns the legacy Ed25519 secret
    /// only when an in-flight pre-upgrade run's on-disk token file already matches it.
    fn claim_secret(&self, l: &super::journal::Launch) -> String {
        if let Some(legacy) = self.legacy_run_secret(l)
            && let Ok(dir) = self.run_dir(l.attempt)
            && std::fs::read_to_string(dir.join("token")).is_ok_and(|s| ct_eq(s.trim().as_bytes(), legacy.as_bytes()))
        {
            return legacy;
        }
        self.run_secret(l)
    }

    /// Claim the launch's token (its hash only) and
    /// write the secret to `<run dir>/token` (0600). A claim is idempotent,
    /// so a reply lost on its way, or a restart, only claims it again; a
    /// repeated `/activate` on an already-consumed activation skips the
    /// claim while it's fresh (`force == false`). `None` when the
    /// control plane refuses it: the agent runs without one. An error when
    /// it can't be reached: ask again.
    pub async fn run_token(&self, l: &super::journal::Launch, force: bool) -> anyhow::Result<Option<std::path::PathBuf>> {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        if !self.claim_token(l, force).await? {
            return Ok(None);
        }
        let secret = self.run_secret(l);
        let dir = self.run_dir(l.attempt)?;
        let file = dir.join("token");
        if std::fs::read_to_string(&file).is_ok_and(|s| s.trim() == secret) {
            return Ok(Some(file));
        }
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
        let tmp = dir.join(format!("token.{}", crate::control::store::new_id().short()));
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
            f.write_all(secret.as_bytes())?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, &file)?;
        Ok(Some(file))
    }

    /// Claim, or renew, the launch's token at its generation: at its
    /// activation (`now`), and before an agent's request once the last
    /// claim is older than `RENEW_AFTER` (a live run's token is renewed
    /// only by its worker). True when the control plane holds it.
    pub async fn claim_token(&self, l: &super::journal::Launch, now: bool) -> anyhow::Result<bool> {
        let key = (self.worker, l.binding, l.generation);
        if !now && claimed(|m| m.get(&key).is_some_and(|t| t.elapsed() < RENEW_AFTER)) {
            return Ok(true);
        }
        let activation = l.activation.as_ref().map(|a| a.activation).ok_or_else(|| anyhow::anyhow!("{} isn't activated", l.attempt))?;
        let pin = self.pins()?.into_iter().find(|p| p.control == l.control).ok_or_else(|| anyhow::anyhow!("{}'s control plane isn't pinned here", l.attempt))?;
        let session = self.link(l.control).session.ok_or_else(|| anyhow::anyhow!("the link to {} isn't registered", pin.endpoint))?;
        let req = crate::control::agent_api::ClaimReq { activation, generation: l.generation, hash: crate::control::agent_api::hash(&self.claim_secret(l)) };
        let (status, headers, bytes) = signed(self, &pin, "POST", "/worker/v1/tokens/claim", serde_json::to_vec(&req)?, None, std::time::Duration::from_secs(30)).await?;
        match status {
            200 => {}
            s if s >= 500 || s == 429 || s == 401 => anyhow::bail!("the control plane answered {s}"),
            s => {
                say!("worker: {}'s run token was refused ({s}): {}", l.attempt, crate::client::agent_error(&bytes));
                return Ok(false);
            }
        }
        // Signed as an exchange's reply is, for this link's session.
        let sig = headers.get("x-wh-control-sig").and_then(|v| v.to_str().ok()).ok_or_else(|| anyhow::anyhow!("a token's reply with no x-wh-control-sig: refused"))?;
        anyhow::ensure!(
            pin.verify_lines(&crate::execution::wire::exchange_reply_lines(pin.control, session, &bytes), sig),
            "a token's reply the pinned control key didn't sign: refused"
        );
        let c: crate::control::agent_api::Claimed = serde_json::from_slice(&bytes)?;
        anyhow::ensure!(c.scope.binding == l.binding && c.scope.generation == l.generation, "a token's reply for another binding: refused");
        claimed(|m| m.insert(key, std::time::Instant::now()));
        Ok(true)
    }

    /// The token file of every run that isn't live here goes: one that
    /// ended or stopped, and, at boot, one from before it. A run's other
    /// files (its fetched images) stay. What this boot kept for such a run
    /// (its claims, its check runs) goes too.
    pub fn prune_run_tokens(&self) {
        let Ok(live) = self.read(super::open_launches) else { return };
        let live: std::collections::HashSet<String> = live.iter().map(|l| format!("{}.{}", l.attempt.run, l.attempt.n)).collect();
        let base = if let Some(root) = &self.settings.run_dir_root {
            root.clone()
        } else {
            let Ok(base) = self.journal(|j| Ok(j.path().parent().map(|p| p.join("runs")))) else { return };
            let Some(base) = base else { return };
            base
        };
        let Ok(dirs) = std::fs::read_dir(&base) else { return };
        for d in dirs.flatten() {
            let name = d.file_name().to_string_lossy().into_owned();
            if !live.contains(&name) {
                let _ = std::fs::remove_file(d.path().join("token"));
            }
        }
        check_runs(|m| m.retain(|k, _| live.iter().any(|a| k.starts_with(&format!("{a}-")))));
        let me = self.worker;
        let open: std::collections::HashSet<crate::execution::ids::BindingId> =
            self.read(super::open_launches).map(|l| l.into_iter().map(|l| l.binding).collect()).unwrap_or_default();
        claimed(|m| m.retain(|(w, b, _), _| *w != me || open.contains(b)));
    }
}

/// How long a claim stands before an agent's request claims it again,
/// renewing the token (half its 12 hours).
const RENEW_AFTER: std::time::Duration = std::time::Duration::from_secs(6 * 3600);

type Claims = std::collections::HashMap<(crate::execution::ids::WorkerId, crate::execution::ids::BindingId, u32), std::time::Instant>;
static CLAIMED: std::sync::Mutex<Option<Claims>> = std::sync::Mutex::new(None);

fn claimed<R>(f: impl FnOnce(&mut Claims) -> R) -> R {
    f(CLAIMED.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default))
}

impl Worker {
    /// A remote run's hook as a `Hook` event on its attempt's stream, after
    /// its `Started`. A `SessionStart` with a session other
    /// than the pane's first ends the attempt, as `/clear` ends a local one:
    /// its `Ended` follows, and the pane is this Mac's own again.
    pub fn hook_event(&self, l: &super::journal::Launch, event: &str, agent: &str, payload: &Value) -> anyhow::Result<()> {
        if crate::memory::is_subagent_hook(payload) {
            return Ok(());
        }
        let data = hook_data(agent, payload);
        if crate::memory::is_subagent_hook(&data) {
            return Ok(());
        }
        let session = data["session_id"]
            .as_str()
            .or_else(|| data["thread_id"].as_str())
            .or_else(|| data["thread-id"].as_str())
            .or_else(|| data["conversationId"].as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if let Some(app) = crate::subagents::normalize_app(agent) {
            let app_key = format!("hook.{}.agent", l.binding);
            let _ = self.journal(|j| if j.meta(&app_key)?.is_none() { j.set_meta(&app_key, app) } else { Ok(()) });
        }
        if event != "SessionStart"
            && let Some(s) = session.as_deref()
        {
            let key = format!("hook.{}.session", l.binding);
            let _ = self.journal(|j| if j.meta(&key)?.is_none() { j.set_meta(&key, s) } else { Ok(()) });
        }
        self.emit(l.control, l.attempt, Lane::Run, EventBody::Hook { event: event.to_string(), session: session.clone(), data })?;
        if event == "Stop"
            && self.is_remote(l.control)
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            let w = self.clone();
            let (control, attempt) = (l.control, l.attempt);
            let subagents = self.control_supports(control, "subagents.v1");
            rt.spawn(async move {
                if subagents {
                    w.emit_finished_subagents(control, attempt, true).await;
                }
                super::telemetry::flush_attempt(&w, control, attempt).await;
            });
        }
        if event == "SessionStart"
            && let Some(s) = session
        {
            let key = format!("hook.{}.session", l.binding);
            match self.journal(|j| j.meta(&key))? {
                None => self.journal(|j| j.set_meta(&key, &s))?,
                Some(cur) if cur == s => {}
                Some(_) => {
                    let is_writable = self.workspace_meta(l.control, l.attempt).is_some_and(|m| m.mode == crate::execution::spec::IsolationMode::Writable);
                    if is_writable {
                        let w = self.clone();
                        let l_owned = l.clone();
                        tokio::spawn(async move {
                            let outputs = w.before_attempt_end(l_owned.control, l_owned.attempt).await;
                            if let Err(e) = w.end_remote_with_outputs(&l_owned, crate::execution::codes::Outcome::Exited, ReasonCode::NewSession, outputs) {
                                say!("worker: ending {} on its new session: {e:#}", l_owned.attempt);
                            }
                        });
                    } else {
                        if let Err(e) = self.end_remote_as(l, ReasonCode::NewSession) {
                            say!("worker: ending {} on its new session: {e:#}", l.attempt);
                        }
                        if self.is_remote(l.control)
                            && let Ok(rt) = tokio::runtime::Handle::try_current()
                        {
                            let w = self.clone();
                            let (control, attempt) = (l.control, l.attempt);
                            rt.spawn(async move {
                                super::telemetry::flush_attempt(&w, control, attempt).await;
                                super::telemetry::forget(&w, control, attempt);
                            });
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// A hook for the pane `block`, if a remote run's agent runs there:
    /// made its `Hook` event, as `/agent/v1/hook` makes one. For a hook that
    /// reached this hub without its run's token (a Rex restore lost the
    /// pane's variables), which `agents::hook` routes here by the partition.
    /// `peer` is the caller's process, from the socket: it must
    /// be in the pane, under its foreground process; a body's
    /// block alone is never enough. False when no remote run holds the pane.
    pub async fn remote_hook(&self, block: &str, peer: i32, event: &str, agent: &str, payload: &Value) -> anyhow::Result<bool> {
        let l = self.read(super::open_launches)?.into_iter().find(|l| l.ran() && l.block() == Some(block) && self.is_remote(l.control));
        let Some(l) = l else { return Ok(false) };
        let fg = match self.observe.pane(block) {
            super::observe::Seen::Here(v) => v.pid,
            _ => None,
        };
        let anc = ancestry().await;
        anyhow::ensure!(fg.is_some_and(|f| descends(&anc, peer, f as i32)), "this process isn't in {block}: a hook for a pane comes from that pane");
        self.hook_event(&l, event, agent, payload)?;
        Ok(true)
    }
}

/// A request to a control plane, signed as this worker over its method,
/// path and query, time and body: its status, headers and body.
pub(crate) async fn signed(
    w: &Worker,
    pin: &super::remote::Pin,
    method: &str,
    path: &str,
    body: Vec<u8>,
    bearer: Option<&str>,
    timeout: std::time::Duration,
) -> anyhow::Result<(u16, axum::http::HeaderMap, axum::body::Bytes)> {
    let client = w.http_client_for(&pin.endpoint, timeout).await?;
    let method_req = reqwest::Method::from_bytes(method.as_bytes())?;
    for attempt in 0..2u8 {
        let heads = w.auth_headers(pin, method, path, &body).await?;
        let mut rb = client.request(method_req.clone(), format!("{}{path}", pin.endpoint)).header("content-type", "application/json").body(body.clone());
        for (k, v) in heads {
            rb = rb.header(k, v);
        }
        if let Some(t) = bearer {
            rb = rb.header("authorization", format!("Bearer {t}"));
        }
        let res = rb.send().await.map_err(|e| anyhow::anyhow!("reaching {}: {}", pin.endpoint, crate::runtime::redact_secrets(&e.to_string())))?;
        let status = res.status().as_u16();
        let headers = res.headers().clone();
        let bytes = res.bytes().await?;
        if status == 401 && w.is_sandbox() && attempt == 0 {
            w.invalidate_sandbox_cred().await;
            continue;
        }
        return Ok((status, headers, bytes));
    }
    unreachable!()
}

/// Every process now: its parent and its name (`ps`, as `hooks` reads it).
pub type Ancestry = std::collections::HashMap<i32, (i32, String)>;

async fn ancestry() -> Ancestry {
    let out = tokio::time::timeout(std::time::Duration::from_secs(2), tokio::process::Command::new("ps").args(["-A", "-o", "pid=,ppid=,comm="]).kill_on_drop(true).output()).await;
    let Ok(Ok(out)) = out else { return Default::default() };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let pid = it.next()?.parse().ok()?;
            let ppid = it.next()?.parse().ok()?;
            let comm = it.collect::<Vec<_>>().join(" ");
            let name = comm.rsplit('/').next().unwrap_or(&comm).trim_start_matches('-').to_string();
            Some((pid, (ppid, name)))
        })
        .collect()
}

/// Normalize a process name the same way `ancestry` normalizes `ps comm`:
/// strip any leading path and login-shell `-` prefix.
fn norm_proc_name(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name).trim_start_matches('-')
}

/// Whether the mirror's foreground process name (`mirror_proc`, when Rex
/// omitted `pid`) matches `ps comm` for a live launch.
/// Handles brief post-exec wrapper lag, `mirror.rs`'s `pi` rewrite for
/// `node`/`bun`, and macOS `/bin/sh` reporting `ucomm=bash`.
pub fn pane_process_matches(mirror_proc: &str, ps_comm: &str, wrapper: &str) -> bool {
    let m = norm_proc_name(mirror_proc);
    let c = norm_proc_name(ps_comm);
    let w = norm_proc_name(wrapper);
    if m == w || m == c {
        return true;
    }
    if m == "pi" && matches!(c, "node" | "bun") {
        return true;
    }
    if matches!(m, "sh" | "bash") && matches!(c, "sh" | "bash") {
        return true;
    }
    false
}

/// `/register`'s rule: the pid a wrapper registers is the
/// caller's own, or its direct parent's (fake-rex's played wrapper is a
/// shell whose direct `curl` child calls). Live or not, nothing else.
pub fn may_register(anc: &Ancestry, caller: i32, pid: i32) -> bool {
    caller == pid || (anc.contains_key(&pid) && anc.get(&caller).is_some_and(|&(pp, _)| pp == pid))
}

/// `/activate`'s rule: the registered wrapper is live, and the
/// caller is it or under it.
pub fn may_activate(anc: &Ancestry, caller: i32, wrapper: i32) -> bool {
    anc.contains_key(&wrapper) && descends(anc, caller, wrapper)
}

/// Whether `pid` is `ancestor`, or descends from it.
fn descends(anc: &Ancestry, pid: i32, ancestor: i32) -> bool {
    let mut p = pid;
    for _ in 0..64 {
        if p == ancestor {
            return true;
        }
        match anc.get(&p) {
            Some(&(pp, _)) if pp > 1 && pp != p => p = pp,
            _ => return false,
        }
    }
    false
}

/// Whether a hook from `peer` is the pane's own agent's: the nearest
/// process above it that isn't a shell is the agent (`agent`, the
/// registered wrapper's pid after its exec). A hook from an agent the
/// pane's agent runs (a `claude -p` from a tool) isn't: it never ends the
/// run, nor speaks for it.
///
/// `program` is the one the run launched (`claude`). On a worker whose PATH
/// finds a wrapper of that name, which stays and runs the real one under it
/// (`proxy claude` over `claude`), the registered process is the wrapper.
/// The agent is then the process named `program` right under it. One that
/// agent runs has it in between, so it still isn't.
pub fn own_agents_hook(anc: &Ancestry, peer: i32, agent: i32, program: &str) -> bool {
    const SHELLS: [&str; 9] = ["sh", "bash", "zsh", "dash", "fish", "ksh", "tcsh", "csh", "env"];
    let program = norm_proc_name(program);
    let wrapped = !program.is_empty() && anc.get(&agent).is_some_and(|(_, name)| name != program);
    let mut under_wrapper = false;
    let mut p = match anc.get(&peer) {
        Some(&(pp, _)) => pp,
        None => return false,
    };
    for _ in 0..64 {
        if p == agent {
            return true;
        }
        match anc.get(&p) {
            Some((pp, name)) if SHELLS.contains(&name.as_str()) && *pp > 1 => p = *pp,
            Some((pp, name)) if wrapped && !under_wrapper && name == program && *pp > 1 => {
                under_wrapper = true;
                p = *pp;
            }
            _ => return false,
        }
    }
    false
}

/// The peer's pid, when the socket was served with it (`serve`).
pub struct PeerPid(pub Option<i32>);

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for PeerPid {
    type Rejection = std::convert::Infallible;
    async fn from_request_parts(parts: &mut axum::http::request::Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(PeerPid(parts.extensions.get::<axum::extract::ConnectInfo<Peer>>().and_then(|c| c.0.pid)))
    }
}

/// The socket peer's pid and whether the request came over a Unix socket
/// marked [`crate::peer::OnSocket`] (which fails closed when `pid` is absent).
struct SocketPeer {
    pid: Option<i32>,
    on_socket: bool,
}

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for SocketPeer {
    type Rejection = std::convert::Infallible;
    async fn from_request_parts(parts: &mut axum::http::request::Parts, _: &S) -> Result<Self, Self::Rejection> {
        let pid = parts.extensions.get::<axum::extract::ConnectInfo<Peer>>().and_then(|c| c.0.pid);
        let on_socket = parts.extensions.get::<crate::peer::OnSocket>().is_some();
        Ok(SocketPeer { pid, on_socket })
    }
}

/// 429 `admission_pressure`, with `retry_after_ms` in its `ApiError`.
fn too_fast(ms: u64) -> Response {
    let e = ApiError {
        code: ErrorCode::AdmissionPressure,
        message: "This run's hooks come too fast: it waits a moment.".into(),
        retry: ErrorCode::AdmissionPressure.retry(),
        correlation: super::journal::random_id().short(),
        revision: None,
        run: None,
        docket: None,
        retry_after_ms: Some(ms.max(100)),
        delivery: None,
        binding: None,
    };
    (StatusCode::TOO_MANY_REQUESTS, Json(json!({ "error": e }))).into_response()
}

#[cfg(test)]
pub fn too_fast_for_tests(ms: u64) -> Response {
    too_fast(ms)
}

/// Hooks from one binding: 20 a second, 200 at once (nits).
static HOOKS: std::sync::LazyLock<crate::control::agent_api::Rates> = std::sync::LazyLock::new(Default::default);

/// What a run's check did, kept for `wh check --wait` (this boot only).
#[derive(Clone, Default)]
struct CheckRun {
    names: Vec<String>,
    done: bool,
    error: Option<String>,
    results: Vec<Value>,
}

static CHECK_RUNS: std::sync::Mutex<std::collections::BTreeMap<String, CheckRun>> = std::sync::Mutex::new(std::collections::BTreeMap::new());

fn check_runs<R>(f: impl FnOnce(&mut std::collections::BTreeMap<String, CheckRun>) -> R) -> R {
    f(&mut CHECK_RUNS.lock().unwrap_or_else(|e| e.into_inner()))
}

fn agent_error(code: ErrorCode, message: &str) -> Response {
    error(code, message)
}

/// The fields of a hook's payload a `Hook` event carries, each text cut to
/// `HOOK_TEXT_MAX`: what `control::live::hook` reads, and an event fits
/// an event's 64 KiB.
pub fn hook_data(agent: &str, p: &Value) -> Value {
    const KEEP: [&str; 22] = [
        "session_id", "thread_id", "thread-id", "conversationId", "source", "prompt", "lastUserInput", "invocationNum", "last_assistant_message", "last-assistant-message",
        "stop_hook_active", "continuationActive", "terminationReason", "cwd", "hook_event_name", "agent_id", "wh_reactive_wakeup", "wh_subagent", "parentConversationId",
        "rootConversationId", "parent_thread_id", "parentThreadId",
    ];
    let max = crate::control::live::HOOK_TEXT_MAX;
    let mut out = serde_json::Map::new();
    for k in KEEP {
        let v = &p[k];
        let v = match v.as_str() {
            Some(s) if s.len() > max => {
                let mut end = max;
                while !s.is_char_boundary(end) {
                    end -= 1;
                }
                Value::String(s[..end].to_string())
            }
            _ if v.is_string() || v.is_number() || v.is_boolean() => v.clone(),
            _ => continue,
        };
        out.insert(k.to_string(), v);
    }
    out.insert("agent".into(), Value::String(agent.chars().take(40).collect()));
    Value::Object(out)
}

/// Parse an `/agent/v1/*` path into clean path segments. Refuses
/// any `.` or `..` segment, any percent-encoded `.`, `/`, or `\`, any
/// literal `\`, or any empty segment, so nothing can escape `/agent/v1/`.
pub(crate) fn parse_agent_segments(path: &str) -> Option<Vec<&str>> {
    let rest = path.strip_prefix("/agent/v1/")?;
    let lower = rest.to_ascii_lowercase();
    if lower.contains("%2e") || lower.contains("%2f") || lower.contains("%5c") || rest.contains('\\') {
        return None;
    }
    let segs: Vec<&str> = rest.split('/').collect();
    if segs.is_empty() || segs.iter().any(|s| s.is_empty() || *s == "." || *s == "..") {
        return None;
    }
    Some(segs)
}

/// Rebuild a known forwardable `/agent/v1/*` path (and query, for `wait` and `show`)
/// from parsed segments. Unknown routes and bad parameters return
/// `None` so the worker answers 404 before any forward.
pub(crate) fn forward_agent_target(method: &str, segs: &[&str], query: Option<&str>) -> Option<String> {
    match (method, segs) {
        ("GET", ["brief"]) => Some("/agent/v1/brief".into()),
        ("GET", ["show"]) => {
            let mut docket = None;
            if let Some(q) = query {
                for kv in q.split('&').filter(|s| !s.is_empty()) {
                    let v = kv.strip_prefix("docket=")?;
                    if v.is_empty() || v.len() > 40 || !v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
                        return None;
                    }
                    docket = Some(v);
                }
            }
            match docket {
                Some(d) => Some(format!("/agent/v1/show?docket={d}")),
                None => Some("/agent/v1/show".into()),
            }
        }
        ("POST", ["intent"]) => Some("/agent/v1/intent".into()),
        ("POST", ["set"]) => Some("/agent/v1/set".into()),
        ("GET", ["whoami"]) => Some("/agent/v1/whoami".into()),
        ("POST", ["recall"]) => Some("/agent/v1/recall".into()),
        ("POST", ["memory"]) => Some("/agent/v1/memory".into()),
        ("POST", ["memory", "forget"]) => Some("/agent/v1/memory/forget".into()),
        ("POST", ["memory", "context"]) => Some("/agent/v1/memory/context".into()),
        ("POST", ["note"]) => Some("/agent/v1/note".into()),
        ("GET", ["messages"]) => Some("/agent/v1/messages".into()),
        ("POST", ["messages"]) => Some("/agent/v1/messages".into()),
        ("GET", ["messages", "wait"]) => {
            let mut params = Vec::new();
            if let Some(q) = query {
                for kv in q.split('&').filter(|s| !s.is_empty()) {
                    if let Some(v) = kv.strip_prefix("thread=") {
                        let t: i64 = v.parse().ok()?;
                        params.push(format!("thread={t}"));
                    } else if let Some(v) = kv.strip_prefix("timeout=") {
                        let t: u64 = v.parse().ok()?;
                        params.push(format!("timeout={t}"));
                    }
                }
            }
            if params.is_empty() { Some("/agent/v1/messages/wait".into()) } else { Some(format!("/agent/v1/messages/wait?{}", params.join("&"))) }
        }
        ("GET", ["messages", n]) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && n.parse::<i64>().is_ok() => Some(format!("/agent/v1/messages/{n}")),
        ("POST", ["messages", n, "reply"]) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && n.parse::<i64>().is_ok() => Some(format!("/agent/v1/messages/{n}/reply")),
        ("GET", ["checks"]) => {
            let mut repo = None;
            if let Some(q) = query {
                for kv in q.split('&').filter(|s| !s.is_empty()) {
                    let v = kv.strip_prefix("repo=")?;
                    if !crate::memory::valid_repo(v) {
                        return None;
                    }
                    repo = Some(v);
                }
            }
            match repo {
                Some(r) => Some(format!("/agent/v1/checks?repo={r}")),
                None => Some("/agent/v1/checks".into()),
            }
        }
        ("POST", ["artifacts"]) => Some("/agent/v1/artifacts".into()),
        ("GET", ["images"]) => Some("/agent/v1/images".into()),
        ("GET", ["images", raw]) => {
            let (prefixed, hex) = if let Some(h) = raw.strip_prefix("sha256:") {
                (true, h)
            } else if let Some(h) = raw.strip_prefix("sha256%3A").or_else(|| raw.strip_prefix("sha256%3a")) {
                (true, h)
            } else {
                (false, *raw)
            };
            if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            Some(if prefixed { format!("/agent/v1/images/sha256%3A{hex}") } else { format!("/agent/v1/images/{hex}") })
        }
        _ => None,
    }
}

/// Constant-time equality over two byte slices, backed by `aws-lc-rs`.
pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    crate::crypto::ct_eq(a, b)
}

impl Agents {
    async fn handle(&self, req: axum::extract::Request) -> Response {
        use axum::extract::ConnectInfo;
        let peer = req.extensions().get::<ConnectInfo<Peer>>().map(|c| c.0).unwrap_or_default();
        let (parts, body) = req.into_parts();
        let path = parts.uri.path().to_string();
        // Who's asking first, from the kernel; only then the body.
        let anc = ancestry().await;
        let launch = peer.pid.and_then(|pid| self.launch_of(pid, &anc));
        let limit = crate::control::agent_api::body_limit(&path);
        let Some(l) = launch else {
            // A hook from a pane that's no run's now (its attempt ended on a
            // new session): this hub's own tracker takes it, as any, but
            // only from a process in that pane.
            if path == "/agent/v1/hook"
                && let (Some(hub), Some(pid)) = (&self.hub, peer.pid)
                && let Ok(bytes) = axum::body::to_bytes(body, limit).await
            {
                return legacy_hook(&self.w, hub, pid, &anc, &bytes);
            }
            return agent_error(ErrorCode::Forbidden, "This process isn't in a Wheelhouse run's pane: a run's token works only from its own pane.");
        };
        // The token the caller read from its run's file must be this pane's
        // run's. Never more than that: what goes on is the launch's own
        // token, which this worker mints, never the caller's.
        let own = self.w.run_secret(&l);
        let bearer = parts
            .headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        let matched = if ct_eq(bearer.as_bytes(), own.as_bytes()) { Some(own) } else { self.w.legacy_run_secret(&l).filter(|leg| ct_eq(bearer.as_bytes(), leg.as_bytes())) };
        let Some(own) = matched else {
            return agent_error(ErrorCode::Unauthenticated, "That run token isn't this pane's run's.");
        };
        // Validate the path and rebuild known routes from parsed segments
        // before reading or forwarding anything.
        let Some(segs) = parse_agent_segments(&path) else {
            return agent_error(
                ErrorCode::NotFound,
                "An agent's token reaches brief, recall, memory, note, messages, artifacts, images, hook, share and checks, and nothing else.",
            );
        };
        let Ok(bytes) = axum::body::to_bytes(body, limit).await else {
            return agent_error(ErrorCode::Malformed, "The request's body is too large for that route.");
        };
        match (parts.method.as_str(), segs.as_slice()) {
            ("POST", ["hook"]) => {
                // Only the pane's own agent's hooks speak for the run: one
                // from an agent it runs (a `claude -p` from a tool) is left.
                let agent = l.registered.as_ref().map_or(0, |r| r.pid as i32);
                let program = l.activation.as_ref().and_then(|a| a.activate.as_ref()).and_then(|a| a.launch.argv.first()).map(String::as_str).unwrap_or_default();
                if !peer.pid.is_some_and(|p| own_agents_hook(&anc, p, agent, program)) {
                    return (StatusCode::OK, Json(json!({ "ignored": "not the pane's own agent" }))).into_response();
                }
                if let Err(ms) = HOOKS.take(l.binding, "hook", 20.0, 200.0) {
                    return too_fast(ms);
                }
                self.hook(&l, &own, &bytes).await
            }
            ("POST", ["share"]) => self.share(&l, &own, &bytes).await,
            ("POST", ["share", "stop"]) => self.share_stop(&l, &own, &bytes).await,
            ("POST", ["checks"]) => self.checks(&l, &own).await,
            ("GET", ["checks", run]) => {
                // Only this run's own check runs.
                if !run.starts_with(&format!("{}-", l.attempt)) {
                    return agent_error(ErrorCode::NotFound, "No check run of that name for this run.");
                }
                check_state(run)
            }
            _ => {
                let Some(target) = forward_agent_target(parts.method.as_str(), &segs, parts.uri.query()) else {
                    return agent_error(
                        ErrorCode::NotFound,
                        "An agent's token reaches brief, recall, memory, note, messages, artifacts, images, hook, share and checks, and nothing else.",
                    );
                };
                // The token is the control plane's while its binding lives:
                // claimed again (renewed) by this worker when it's due.
                if let Err(e) = self.w.claim_token(&l, false).await {
                    say!("worker: renewing {}'s run token: {e:#}", l.attempt);
                }
                // Recall, remember, forget, and memory context are scoped to the
                // run's repo, as this worker reads it from the run's folder.
                let body = if matches!(segs.as_slice(), ["recall"] | ["memory"] | ["memory", "forget"] | ["memory", "context"]) {
                    self.run_repo_body(&l, &bytes).await
                } else {
                    bytes.to_vec()
                };
                // A wait holds as long as it asked, then some.
                let secs = if segs.as_slice() == ["messages", "wait"] {
                    parts.uri.query().and_then(|q| q.split('&').find_map(|kv| kv.strip_prefix("timeout=")).and_then(|t| t.parse::<u64>().ok())).unwrap_or(300).min(900) + 30
                } else {
                    150
                };
                self.forward(&l, &own, parts.method.as_str(), &target, body, std::time::Duration::from_secs(secs)).await
            }
        }
    }

    /// A recall's or memory's body, its `repo` the run's folder's (what
    /// `git` says its origin is, here) and `all` dropped.
    async fn run_repo_body(&self, l: &super::journal::Launch, bytes: &[u8]) -> Vec<u8> {
        let mut v: Value = serde_json::from_slice(bytes).unwrap_or_else(|_| json!({}));
        let cwd = l.activation.as_ref().and_then(|a| a.activate.as_ref()).map(|a| std::path::PathBuf::from(&a.launch.cwd));
        let repo = match cwd {
            Some(c) => tokio::task::spawn_blocking(move || crate::memory::repo_of_dir(&c)).await.ok().flatten(),
            None => None,
        };
        if let Some(o) = v.as_object_mut() {
            o.insert("repo".into(), repo.map_or(Value::Null, Value::String));
            o.remove("all");
        }
        serde_json::to_vec(&v).unwrap_or_default()
    }

    /// The live remote launch whose agent `pid` is, or descends from (the
    /// peer-pid check): the registered wrapper's pid is the agent's after
    /// its exec, and its pane still shows it in the foreground.
    fn launch_of(&self, pid: i32, anc: &Ancestry) -> Option<super::journal::Launch> {
        let launches: Vec<super::journal::Launch> =
            self.w.read(super::open_launches).ok()?.into_iter().filter(|l| l.ran() && self.w.is_remote(l.control) && l.registered.is_some()).collect();
        if launches.is_empty() {
            return None;
        }
        let by_pid: std::collections::HashMap<i32, &super::journal::Launch> = launches.iter().filter_map(|l| l.registered.as_ref().map(|r| (r.pid as i32, l))).collect();
        let wrapper = self.w.settings.wrapper_name();
        let mut p = pid;
        for _ in 0..64 {
            if let Some(l) = by_pid.get(&p) {
                // The registered pid must be live in `ps`. When the mirror
                // reports the pane's foreground pid, it must match `p`. When
                // the mirror omits the pid (`pid: None`) but reports a
                // foreground process name, normalize both sides and allow
                // brief wrapper lag, `mirror.rs`'s `pi` rewrite for
                // `node`/`bun`, and macOS `/bin/sh` reporting `ucomm=bash`.
                // Under `Seen::Unknown` (transient Rex
                // disconnect or partial coverage), the live pid check plus
                // the 256-bit bearer token still hold.
                let (_, comm) = anc.get(&p)?;
                let block = l.block()?;
                return match self.w.observe.pane(block) {
                    super::observe::Seen::Here(v) if v.pid.is_some() => (v.pid == Some(p as u32)).then(|| (*l).clone()),
                    super::observe::Seen::Here(v) => v.process.as_deref().is_none_or(|n| pane_process_matches(n, comm, &wrapper)).then(|| (*l).clone()),
                    super::observe::Seen::Gone if !self.w.fresh(block) => None,
                    _ => Some((*l).clone()),
                };
            }
            match anc.get(&p) {
                Some(&(pp, _)) if pp > 1 && pp != p => p = pp,
                _ => return None,
            }
        }
        None
    }

    /// A hook becomes a durable `Hook` event on the attempt's stream, after its
    /// `Started` (`Worker::hook_event`). On `SessionStart` / `UserPromptSubmit`
    /// (unless memory is explicitly off), also synchronously asks the control
    /// plane for centralized memory context (`POST /agent/v1/memory/context`)
    /// with a tight timeout, degrading gracefully to `{}` if unreachable or slow.
    async fn hook(&self, l: &super::journal::Launch, token: &str, body: &[u8]) -> Response {
        let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let Some(event) = v["event"].as_str().filter(|e| !e.is_empty() && e.len() <= 64) else {
            return agent_error(ErrorCode::Malformed, "A hook names its event.");
        };
        let agent = v["agent"].as_str().unwrap_or("agent");
        if crate::memory::is_subagent_hook(&v["payload"]) {
            return (StatusCode::OK, Json(json!({}))).into_response();
        }
        if let Err(e) = self.w.hook_event(l, event, agent, &v["payload"]) {
            return failed(e);
        }
        let explicit_mode = v["memory"].as_str().map_or(crate::memory::Mode::Recall, |s| crate::memory::Mode::parse(s).unwrap_or(crate::memory::Mode::Off));
        let explicit_auto = v["memory_auto"].as_bool().unwrap_or(true);
        if crate::memory::skip_hook(event, &v["payload"]) || !crate::memory::wanted(agent, event, explicit_mode, explicit_auto) {
            return (StatusCode::OK, Json(json!({}))).into_response();
        }
        let pin = match self.w.pins() {
            Ok(p) => p.into_iter().find(|p| p.control == l.control && p.stopped.is_none()),
            Err(_) => None,
        };
        let Some(pin) = pin else {
            return (StatusCode::OK, Json(json!({}))).into_response();
        };
        let cwd = l
            .activation
            .as_ref()
            .and_then(|a| a.activate.as_ref())
            .map(|a| std::path::PathBuf::from(&a.launch.cwd))
            .or_else(|| crate::memory::hook_cwd(&v["payload"]).map(std::path::PathBuf::from));
        let repo = match cwd {
            Some(c) => tokio::time::timeout(std::time::Duration::from_millis(500), tokio::task::spawn_blocking(move || crate::memory::repo_of_dir(&c)))
                .await
                .ok()
                .and_then(Result::ok)
                .flatten(),
            None => None,
        };
        let req = json!({
            "event": event,
            "agent": agent,
            "payload": v["payload"],
            "repo": repo,
            "memory": v["memory"],
            "memory_auto": v["memory_auto"],
        });
        let session = self.w.link(pin.control).session;
        let timeout = std::time::Duration::from_millis(if crate::memory::is_prompt_event(event) { 3_500 } else { 1_500 });
        match signed(&self.w, &pin, "POST", "/agent/v1/memory/context", serde_json::to_vec(&req).unwrap_or_default(), Some(token), timeout).await {
            Ok((200, headers, bytes)) => {
                let Some(session) = session else {
                    say!("worker: memory context for {} refused: link to {} has no registered session", l.attempt, pin.endpoint);
                    return (StatusCode::OK, Json(json!({}))).into_response();
                };
                let sig_ok = headers
                    .get("x-wh-control-sig")
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|sig| pin.verify_lines(&crate::execution::wire::exchange_reply_lines(pin.control, session, &bytes), sig));
                if !sig_ok {
                    say!("worker: memory context for {} had missing or invalid x-wh-control-sig; refusing untrusted context", l.attempt);
                    return (StatusCode::OK, Json(json!({}))).into_response();
                }
                let val: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
                (StatusCode::OK, Json(val)).into_response()
            }
            Ok((status, _, _)) => {
                say!("worker: memory context for {} answered HTTP {status}; continuing without context", l.attempt);
                (StatusCode::OK, Json(json!({}))).into_response()
            }
            Err(e) => {
                say!("worker: memory context for {} failed: {e:#}; continuing without context", l.attempt);
                (StatusCode::OK, Json(json!({}))).into_response()
            }
        }
    }

    /// Forward to the run's control plane, with its token, signed as this
    /// worker; its answer as it came.
    async fn forward(&self, l: &super::journal::Launch, token: &str, method: &str, path: &str, body: Vec<u8>, timeout: std::time::Duration) -> Response {
        let pin = match self.w.pins() {
            Ok(p) => p.into_iter().find(|p| p.control == l.control && p.stopped.is_none()),
            Err(e) => return failed(e),
        };
        let Some(pin) = pin else { return agent_error(ErrorCode::Unavailable, "This run's control plane isn't linked here now.") };
        match signed(&self.w, &pin, method, path, body, Some(token), timeout).await {
            Ok((status, headers, bytes)) => {
                let mut res = (StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY), bytes).into_response();
                if let Some(ct) = headers.get(axum::http::header::CONTENT_TYPE) {
                    res.headers_mut().insert(axum::http::header::CONTENT_TYPE, ct.clone());
                }
                res
            }
            Err(e) => {
                say!("worker: an agent's request to {}: {e:#}", pin.endpoint);
                agent_error(ErrorCode::Unavailable, "This run's control plane can't be reached now: try again.")
            }
        }
    }

    /// `wh share PORT` from a remote run's pane: the
    /// preview opens here, on this Mac's loopback service, and its message
    /// goes to you from the run's control plane. It comes down when you
    /// answer, the pane closes, the app goes quiet, or the agent stops it.
    async fn share(&self, l: &super::journal::Launch, token: &str, body: &[u8]) -> Response {
        let Some(hub) = self.hub.clone() else { return agent_error(ErrorCode::Unavailable, "This worker has no hub to open a preview in.") };
        let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let Some(port) = v["port"].as_u64().and_then(|p| u16::try_from(p).ok()) else { return agent_error(ErrorCode::Malformed, "Which port? wh share 5173") };
        let opened = match crate::preview::open(&hub, port).await {
            Ok(o) => o,
            Err(e) => return agent_error(ErrorCode::Malformed, &format!("{e:#}")),
        };
        let ask = json!({ "port": port, "url": opened.url, "local": opened.local, "https_port": opened.https_port, "title": v["title"], "ask": v["ask"], "options": v["options"].as_array().cloned().unwrap_or_default() });
        let pin = self.w.pins().ok().and_then(|p| p.into_iter().find(|p| p.control == l.control));
        let answer = match &pin {
            Some(pin) => signed(&self.w, pin, "POST", "/agent/v1/share", serde_json::to_vec(&ask).unwrap_or_default(), Some(token), std::time::Duration::from_secs(30)).await.ok(),
            None => None,
        };
        let Some((200, _, bytes)) = answer.as_ref().map(|(s, h, b)| (*s, h, b.clone())) else {
            crate::preview::abandon(opened).await;
            return match answer {
                Some((s, h, b)) => {
                    let mut r = (StatusCode::from_u16(s).unwrap_or(StatusCode::BAD_GATEWAY), b).into_response();
                    if let Some(ct) = h.get(axum::http::header::CONTENT_TYPE) {
                        r.headers_mut().insert(axum::http::header::CONTENT_TYPE, ct.clone());
                    }
                    r
                }
                None => agent_error(ErrorCode::Unavailable, "This run's control plane can't be reached now: try again."),
            };
        };
        let reply: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        let Some(message) = reply["message"].as_i64() else {
            crate::preview::abandon(opened).await;
            return agent_error(ErrorCode::Unavailable, "The control plane's answer named no message.");
        };
        let https = opened.https_port;
        crate::preview::keep_remote(&hub, opened, port, l.block().map(str::to_string), message);
        if let Some(pin) = pin {
            tokio::spawn(watch_share(self.w.clone(), hub, pin, token.to_string(), https, message));
        }
        (StatusCode::OK, Json(reply)).into_response()
    }

    /// `wh share --stop [PORT]` from a remote run's pane: its previews here.
    async fn share_stop(&self, l: &super::journal::Launch, token: &str, body: &[u8]) -> Response {
        let Some(hub) = self.hub.clone() else { return (StatusCode::OK, Json(json!({ "stopped": 0 }))).into_response() };
        let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let port = v["port"].as_u64();
        let block = l.block().map(str::to_string);
        let mine: Vec<(u16, i64)> =
            hub.lock().previews.iter().filter(|(_, p)| p.remote && p.block == block && port.is_none_or(|x| u64::from(p.app_port) == x)).map(|(k, p)| (*k, p.message)).collect();
        let pin = self.w.pins().ok().and_then(|p| p.into_iter().find(|p| p.control == l.control));
        for (https, message) in &mine {
            crate::preview::take_down(&hub, *https, "the agent stopped it").await;
            if let Some(pin) = &pin {
                let body = serde_json::to_vec(&json!({ "why": "the agent stopped it" })).unwrap_or_default();
                let _ = signed(&self.w, pin, "POST", &format!("/agent/v1/share/{message}/down"), body, Some(token), std::time::Duration::from_secs(15)).await;
            }
        }
        (StatusCode::OK, Json(json!({ "stopped": mine.len() }))).into_response()
    }

    /// `wh check` from a remote run's pane: fetches the repo's check specs from
    /// Studio (`GET /agent/v1/checks`), runs them here in the run's folder (the
    /// worker that holds the checkout), and reports each result back to Studio.
    /// They're **reported**, never witnessed (M4 repeats them).
    async fn checks(&self, l: &super::journal::Launch, token: &str) -> Response {
        let Some(cwd) = l.activation.as_ref().and_then(|a| a.activate.as_ref()).map(|a| a.launch.cwd.clone()) else {
            return agent_error(ErrorCode::NotFound, "This run has no folder here.");
        };
        let local_path = crate::build::config::load().ok().map(|c| c.path_dirs).unwrap_or_default();
        let cwd_path = std::path::PathBuf::from(&cwd);
        let repo_hint = tokio::time::timeout(std::time::Duration::from_millis(500), tokio::task::spawn_blocking(move || crate::memory::repo_of_dir(&cwd_path)))
            .await
            .ok()
            .and_then(Result::ok)
            .flatten()
            .filter(|r| crate::memory::valid_repo(r));
        let pin = self.w.pins().ok().and_then(|p| p.into_iter().find(|p| p.control == l.control && p.stopped.is_none()));
        let t = match &pin {
            Some(pin) => {
                let path = match &repo_hint {
                    Some(r) => format!("/agent/v1/checks?repo={r}"),
                    None => "/agent/v1/checks".into(),
                };
                match signed(&self.w, pin, "GET", &path, Vec::new(), Some(token), std::time::Duration::from_secs(15)).await {
                    Ok((200, _, bytes)) => {
                        #[derive(Deserialize)]
                        struct SpecResp {
                            repo: String,
                            checks: Vec<crate::build::config::CheckSpec>,
                        }
                        match serde_json::from_slice::<SpecResp>(&bytes) {
                            Ok(resp) => crate::checks::Target { repo: resp.repo, dir: std::path::PathBuf::from(&cwd), base: None, specs: resp.checks, path: local_path },
                            Err(e) => return agent_error(ErrorCode::Unavailable, &format!("Studio's check specs didn't parse: {e}")),
                        }
                    }
                    // Older control plane without `GET /agent/v1/checks`: fall back to local build.lua.
                    Ok((404, _, _)) => match crate::build::config::load().and_then(|cfg| crate::checks::target_for_dir(&cfg, std::path::Path::new(&cwd))) {
                        Ok(t) => t,
                        Err(e) => return agent_error(ErrorCode::InvalidState, &format!("{e:#}")),
                    },
                    Ok((status, headers, bytes)) => {
                        let mut res = (StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY), bytes).into_response();
                        if let Some(ct) = headers.get(axum::http::header::CONTENT_TYPE) {
                            res.headers_mut().insert(axum::http::header::CONTENT_TYPE, ct.clone());
                        }
                        return res;
                    }
                    Err(e) => return agent_error(ErrorCode::Unavailable, &format!("Couldn't fetch check specs from Studio: {e:#}")),
                }
            }
            None => return agent_error(ErrorCode::Unavailable, "This run's control plane isn't linked here now."),
        };
        if t.specs.is_empty() {
            return agent_error(ErrorCode::InvalidState, &format!("{} has no checks yet: add them in Settings, under Repos, or in build.lua", t.repo));
        }
        let names: Vec<String> = t.specs.iter().map(|s| s.name.clone()).collect();
        let run = format!("{}-{}", l.attempt, crate::time::now_ms().replace([':', '.', '-'], ""));
        let going = check_runs(|m| m.iter().find(|(k, r)| k.starts_with(&format!("{}-", l.attempt)) && !r.done).map(|(k, _)| k.clone()));
        if let Some(r) = going {
            return agent_error(ErrorCode::InvalidState, &format!("This run's checks are already running ({r})."));
        }
        check_runs(|m| m.insert(run.clone(), CheckRun { names: names.clone(), ..CheckRun::default() }));
        let (w, token, id) = (self.w.clone(), token.to_string(), run.clone());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<crate::checks::Ran>();
        let ran_id = run.clone();
        tokio::spawn(async move {
            let out = crate::checks::run_here(&t, tx.clone()).await;
            check_runs(|m| {
                if let Some(r) = m.get_mut(&ran_id) {
                    r.error = out.err().map(|e| format!("{e:#}"));
                }
            });
            // Only now is the run's end seen: after its error, if any.
            drop(tx);
        });
        tokio::spawn(async move {
            while let Some(ran) = rx.recv().await {
                let report = check_report_payload(&ran);
                let sent = match &pin {
                    Some(pin) => signed(&w, pin, "POST", "/agent/v1/checks", serde_json::to_vec(&report).unwrap_or_default(), Some(&token), std::time::Duration::from_secs(60))
                        .await
                        .ok()
                        .map(|(s, _, _)| s),
                    None => None,
                };
                let result = json!({ "name": ran.name, "command": ran.command, "required": ran.required, "ok": ran.exit == Some(0), "exit": ran.exit, "ms": ran.ms, "reported": sent == Some(200) });
                check_runs(|m| {
                    if let Some(r) = m.get_mut(&id) {
                        r.results.push(result);
                    }
                });
            }
            // The runner is done (its sender dropped), and each result reported.
            check_runs(|m| {
                if let Some(r) = m.get_mut(&id) {
                    r.done = true;
                }
            });
        });
        (StatusCode::OK, Json(json!({ "run": run, "checks": names }))).into_response()
    }
}

/// Apply worker-resolved Codex MCP-disabling flags to an activated `Launch`
/// and clear the flag so it isn't applied twice.
pub(crate) fn apply_codex_mcp_off(launch: &mut crate::execution::wire::Launch, extra: Vec<String>) {
    if launch.disable_codex_mcp {
        launch.argv.extend(extra);
        launch.disable_codex_mcp = false;
    }
}

/// In an externally sandboxed Kubernetes Yard pod, the sandbox image itself
/// installs Wheelhouse's vetted `~/.codex/hooks.json`. Without
/// `--dangerously-bypass-hook-trust`, Codex 0.180+ stalls every fresh sandbox
/// on an interactive "Hooks need review" dialog before running the first turn.
pub(crate) fn apply_sandbox_codex_flags(launch: &mut crate::execution::wire::Launch) {
    let is_codex = launch.argv.first().and_then(|p| std::path::Path::new(p).file_name()).and_then(|n| n.to_str()).is_some_and(|n| n == "codex");
    if is_codex && !launch.argv.iter().any(|a| a == "--dangerously-bypass-hook-trust") {
        launch.argv.insert(1, "--dangerously-bypass-hook-trust".into());
    }
}

/// JSON body sent to `POST /agent/v1/checks`, carrying `timeout_s` so the
/// control plane pins the exact check definition digest.
pub(crate) fn check_report_payload(ran: &crate::checks::Ran) -> Value {
    use base64::Engine;
    json!({
        "name": ran.name,
        "command": ran.command,
        "head": ran.head,
        "dirty": ran.dirty,
        "exit": ran.exit,
        "ms": ran.ms,
        "timeout_s": ran.timeout_s,
        "output": base64::engine::general_purpose::STANDARD.encode(&ran.output),
    })
}

/// `GET /agent/v1/checks/{run}`: how a run's checks went, so far.
fn check_state(run: &str) -> Response {
    match check_runs(|m| m.get(run).cloned()) {
        Some(r) => (StatusCode::OK, Json(json!({ "run": run, "running": !r.done, "checks": r.names, "results": r.results, "error": r.error }))).into_response(),
        None => agent_error(ErrorCode::NotFound, "No check run of that name here."),
    }
}

/// A hook from a pane that holds no run now: as `/api/hook` takes one, only
/// from a process in the pane it names, under its foreground process:
/// a body's block alone is never enough. While a remote launch still holds
/// the block in this worker's partition, refuse rather than falling through
/// to the local tracker.
fn legacy_hook(w: &Worker, hub: &crate::hub::Shared, peer: i32, anc: &Ancestry, body: &[u8]) -> Response {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let (Some(event), Some(block)) = (v["event"].as_str(), v["block"].as_str()) else { return (StatusCode::OK, Json(json!({}))).into_response() };
    if w.partition.remote(block).is_some() {
        return agent_error(ErrorCode::Forbidden, "This pane is held by a remote Wheelhouse run.");
    }
    let fg = hub.lock().mirror.panes.get(block).and_then(|p| p.pid);
    if !fg.is_some_and(|f| descends(anc, peer, f as i32)) {
        return agent_error(ErrorCode::Forbidden, "This process isn't in that pane: a hook for a pane comes from that pane.");
    }
    let agent = v["agent"].as_str().unwrap_or("claude-code");
    let done = crate::agents::hook(&mut hub.lock(), event, agent, block, &v["payload"]);
    match done {
        Ok(v) => (StatusCode::OK, Json(v)).into_response(),
        Err(e) => failed(e),
    }
}

/// A remote preview's watch, every five seconds: down when you answered
/// its message (or its run's token stopped working: the run ended), or
/// when this hub took it down (the pane closed, the app went quiet). The
/// control plane hears that it's down.
async fn watch_share(w: Worker, hub: crate::hub::Shared, pin: super::remote::Pin, token: String, https: u16, message: i64) {
    let down = |why: &'static str| {
        let (w, pin, token) = (w.clone(), pin.clone(), token.clone());
        async move {
            let body = serde_json::to_vec(&json!({ "why": why })).unwrap_or_default();
            let _ = signed(&w, &pin, "POST", &format!("/agent/v1/share/{message}/down"), body, Some(&token), std::time::Duration::from_secs(15)).await;
        }
    };
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        if !crate::preview::is_up(&hub, https) {
            down("the preview came down").await;
            return;
        }
        match signed(&w, &pin, "GET", &format!("/agent/v1/share/{message}"), Vec::new(), Some(&token), std::time::Duration::from_secs(15)).await {
            Ok((200, _, b)) => {
                let v: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
                if v["status"].as_str().is_some_and(|s| s != "open") {
                    crate::preview::take_down(&hub, https, "you answered it").await;
                    down("you answered it").await;
                    return;
                }
            }
            Ok((401 | 403 | 404, _, _)) => {
                crate::preview::take_down(&hub, https, "the agent's run ended").await;
                return;
            }
            _ => {}
        }
    }
}
