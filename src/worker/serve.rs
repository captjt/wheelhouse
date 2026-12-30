//! Thin worker daemon (`wh worker serve`): runs ONLY the worker layer —
//! standalone local Rex mirror, worker journal, boot reconciliation, live
//! `config.v1` hot-reload, capability prober, remote control-plane links,
//! interactive RPC handler, and Unix socket endpoints (`/worker/local/v1/*`,
//! `/agent/v1/*`, `/api/v1/worker/*`).
//!
//! Creates NO `wheelhouse.db`, NO `hub::Core`, NO `:7500` Web UI, and NO
//! Review/Build/Linear/Recap/Notify/Push/Fleet loops.

use anyhow::{Context, Result, bail};
use axum::Router;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::sync::Notify;

use super::observe::StandaloneMirrorObserve;
use super::rex::{RexAdapter, RexSetting};
use super::{Settings, Worker};
use crate::execution::codes::ErrorCode;
use crate::execution::ids::ControlId;
use crate::mirror::Mirror;

/// Configuration for running a thin worker daemon.
pub struct Options {
    pub state_dir: PathBuf,
    pub socket: PathBuf,
    pub settings: Settings,
    pub rex: RexSetting,
}

impl Options {
    /// Default CLI options for `wh worker serve` using `paths::state_dir()` and `paths::socket()`.
    pub fn from_env() -> Result<Self> {
        let exe = std::env::current_exe().context("locating wh binary")?;
        let state_dir = crate::paths::state_dir();
        let socket = crate::paths::socket();
        let mut settings = Settings::new(exe, socket.clone());
        settings.repos = Some(super::link::configured_repos);
        settings.probe = true;
        settings.use_local_config = true;
        let rex = match crate::settings::load().ok().and_then(|v| v["execution"]["rex"].as_str().map(str::to_ascii_lowercase)).as_deref() {
            Some("api") => RexSetting::Api,
            Some("cli") => RexSetting::Cli,
            _ => RexSetting::Auto,
        };
        Ok(Options { state_dir, socket, settings, rex })
    }
}

#[cfg(unix)]
fn file_dev_ino(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn file_dev_ino(_path: &Path) -> Option<(u64, u64)> {
    None
}

/// RAII `flock`-backed guard for `<state_dir>/worker.pid`, refusing to run
/// beside a live `wh serve` or another `wh worker serve` sharing the same
/// state dir/socket. Keeping the locked file open ensures crashes, `SIGKILL`,
/// and PID reuse never permanently lock out restarts, and `(dev, ino)` checks
/// guarantee Drop never unlinks a pidfile or socket owned by another instance.
struct PidLock {
    _file: std::fs::File,
    pid_id: Option<(u64, u64)>,
    path: PathBuf,
    socket: PathBuf,
    socket_id: Option<(u64, u64)>,
}

impl PidLock {
    fn acquire(state_dir: &Path, socket: &Path) -> Result<Self> {
        if std::os::unix::net::UnixStream::connect(socket).is_ok() {
            bail!("Wheelhouse is already running on {} (`wh worker status` or `wh status`). Stop it first with `wh down`.", crate::paths::tilde(&socket.to_string_lossy()));
        }
        std::fs::create_dir_all(state_dir).with_context(|| format!("creating {}", state_dir.display()))?;
        #[cfg(unix)]
        {
            let _ = std::fs::set_permissions(state_dir, std::fs::Permissions::from_mode(0o700));
        }
        let path = state_dir.join("worker.pid");
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true).write(true).create(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut file = opts.open(&path).with_context(|| format!("opening {}", path.display()))?;
        #[cfg(unix)]
        {
            // SAFETY: `file` holds a valid open file descriptor for the lock lifetime.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc != 0 {
                let mut raw = String::new();
                let _ = file.read_to_string(&mut raw);
                let holder = raw.trim().parse::<u32>().map(|p| format!(" (pid {p})")).unwrap_or_default();
                bail!("another `wh worker serve`{holder} already owns {}", crate::paths::tilde(&path.to_string_lossy()));
            }
        }
        file.set_len(0).with_context(|| format!("truncating {}", path.display()))?;
        file.seek(SeekFrom::Start(0)).with_context(|| format!("seeking {}", path.display()))?;
        writeln!(file, "{}", std::process::id()).with_context(|| format!("writing {}", path.display()))?;
        file.flush().with_context(|| format!("flushing {}", path.display()))?;
        #[cfg(unix)]
        let pid_id = file.metadata().ok().map(|m| (m.dev(), m.ino()));
        #[cfg(not(unix))]
        let pid_id = None;
        Ok(PidLock { _file: file, pid_id, path, socket: socket.to_path_buf(), socket_id: None })
    }

    fn claim_socket(&mut self) {
        self.socket_id = file_dev_ino(&self.socket);
    }
}

impl Drop for PidLock {
    fn drop(&mut self) {
        if self.socket_id.is_some() && file_dev_ino(&self.socket) == self.socket_id {
            let _ = std::fs::remove_file(&self.socket);
        }
        if self.pid_id.is_some() && file_dev_ino(&self.path) == self.pid_id {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// CLI entry point for `wh worker serve`.
pub fn run_cli() -> Result<()> {
    let opts = Options::from_env()?;
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(serve(opts))
}

/// Live handle returned by [`start`] for embedded tests and shutdown control.
pub struct Running {
    pub worker: Worker,
    pub mirror: Arc<Mutex<Mirror>>,
    pub shutdown: Arc<Notify>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    _lock: PidLock,
}

impl Running {
    pub fn stop(mut self) {
        self.shutdown.notify_waiters();
        for t in self.tasks.drain(..) {
            t.abort();
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.shutdown.notify_waiters();
        for t in self.tasks.drain(..) {
            t.abort();
        }
    }
}

/// Start the thin worker daemon background tasks & Unix socket listener,
/// returning a handle (used directly by tests and awaited by [`serve`]).
pub async fn start(opts: Options) -> Result<Running> {
    let mut lock = PidLock::acquire(&opts.state_dir, &opts.socket)?;
    let mirror = Arc::new(Mutex::new(Mirror::default()));
    let observe = Arc::new(StandaloneMirrorObserve(mirror.clone()));
    let rex = RexAdapter::open(opts.rex);
    let worker_dir = opts.state_dir.join("worker");
    let w = Worker::open(&worker_dir, opts.settings, observe, rex)?;
    let _ = w.rex.refresh().await;
    if w.settings.probe {
        let _ = w.path_env().await;
    }

    let _ = std::fs::remove_file(&opts.socket);
    let listener = tokio::net::UnixListener::bind(&opts.socket).with_context(|| format!("binding {}", opts.socket.display()))?;
    #[cfg(unix)]
    {
        if let Err(e) = std::fs::set_permissions(&opts.socket, std::fs::Permissions::from_mode(0o600)) {
            let _ = std::fs::remove_file(&opts.socket);
            return Err(e).with_context(|| format!("setting 0600 permissions on {}", opts.socket.display()));
        }
    }
    lock.claim_socket();

    let shutdown = Arc::new(Notify::new());
    let app = router(w.clone(), shutdown.clone());
    let app = super::local::with_agents(app, w.clone(), None).layer(axum::Extension(crate::peer::OnSocket));

    let mut tasks = Vec::new();
    // 1. Standalone local Rex mirror follower.
    let m_follow = mirror.clone();
    let w_follow = w.clone();
    tasks.push(tokio::spawn(async move {
        crate::runtime::rex::follow_mirror(m_follow, Some(w_follow)).await;
    }));
    // 2. Worker core loop (boot reconciliation, sweep, liveness, workspace cleanup, telemetry).
    let w_run = w.clone();
    tasks.push(tokio::spawn(async move {
        w_run.run().await;
    }));
    // 3. Remote control-plane links (Register, Exchange, config.v1, RPC).
    let w_rem = w.clone();
    tasks.push(tokio::spawn(async move {
        super::remote::run(w_rem).await;
    }));
    // 4. Lightweight local worker.json / settings.json watcher (hot-reload local config).
    let w_watch = w.clone();
    tasks.push(tokio::spawn(watch_local_config(w_watch)));
    // 5. Optional macOS keep-awake driven by effective WorkerConfig.power_* & live runs.
    #[cfg(target_os = "macos")]
    {
        let w_power = w.clone();
        tasks.push(tokio::spawn(keep_awake_loop(w_power)));
    }
    // 6. Unix socket HTTP server (wrapper + agent proxy + worker admin endpoints).
    let sd = shutdown.clone();
    tasks.push(tokio::spawn(async move {
        let _ = tokio::select! {
            res = crate::peer::serve(listener, app) => res,
            _ = sd.notified() => Ok(()),
        };
    }));

    say!("worker daemon listening on {} (worker {})", crate::paths::tilde(&opts.socket.to_string_lossy()), w.worker.short());
    Ok(Running { worker: w, mirror, shutdown, tasks, _lock: lock })
}

/// Run the thin worker daemon until SIGINT/SIGTERM or `POST /api/hub/stop`.
pub async fn serve(opts: Options) -> Result<()> {
    let running = start(opts).await?;
    let sd = running.shutdown.clone();
    #[cfg(unix)]
    {
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).context("installing SIGTERM handler")?;
        tokio::select! {
            _ = sd.notified() => {}
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        tokio::select! {
            _ = sd.notified() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
    running.stop();
    Ok(())
}

// ---- thin worker admin + local wrapper router ------------------------------------------

#[derive(Clone)]
struct AppState {
    worker: Worker,
    shutdown: Arc<Notify>,
}

/// Collect PIDs belonging to agent panes on this worker (observed agent panes,
/// partition-held blocks, and open managed launches), matching `peer::agent_pids`.
fn worker_agent_pids(w: &Worker) -> BTreeMap<u32, crate::peer::AgentProc> {
    let held = w.partition.blocks();
    let open = w.read(super::open_launches).unwrap_or_default();
    let open_blocks: std::collections::BTreeSet<String> = open.iter().filter_map(|l| l.block().map(str::to_string)).collect();
    let mut out = BTreeMap::new();
    for p in w.observe.panes() {
        if !(p.is_agent() || held.contains(&p.block) || open_blocks.contains(&p.block)) {
            continue;
        }
        let label = if p.label.is_empty() { p.block.clone() } else { p.label.clone() };
        if let Some(pid) = p.pid {
            out.insert(pid, crate::peer::AgentProc { pane: label.clone(), block: p.block.clone(), name: None });
        }
        for r in &p.records {
            if let Some(o) = &r.owner {
                let name = (!o.name.is_empty()).then(|| o.name.clone());
                out.entry(o.pid).or_insert_with(|| crate::peer::AgentProc { pane: label.clone(), block: p.block.clone(), name });
            }
        }
    }
    for l in open {
        if let Some(ref reg) = l.registered {
            let block = l.block().map(str::to_string).unwrap_or_else(|| reg.block.clone());
            let label = l.label.clone().unwrap_or_else(|| block.clone());
            out.entry(reg.pid).or_insert_with(|| crate::peer::AgentProc { pane: label, block, name: None });
        }
    }
    out
}

/// Fail-closed Unix socket peer guard for thin-worker admin routes
/// (`/api/v1/worker/{enroll,leave,rotate}`, `/api/hub/stop`): refuses any
/// caller descending from an agent pane or missing kernel `Peer` credentials.
async fn no_agent_admin(State(w): State<Worker>, req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    if !crate::peer::acts_on_admin(req.method(), &path) {
        return next.run(req).await;
    }
    let on_socket = req.extensions().get::<crate::peer::OnSocket>().is_some();
    let unix_peer = req.extensions().get::<ConnectInfo<crate::peer::Peer>>().map(|ConnectInfo(p)| *p);
    let Some(peer) = unix_peer else {
        if on_socket {
            return crate::peer::refuse(&path, "Wheelhouse can't tell which process is asking on its socket, so it doesn't take this request: use the app.");
        }
        return next.run(req).await;
    };
    let Some(pid) = peer.pid.and_then(|p| u32::try_from(p).ok()).filter(|&p| p > 0) else {
        return crate::peer::refuse(&path, "Wheelhouse can't tell which process is asking on its socket, so it doesn't take this request: use the app.");
    };
    let agents = worker_agent_pids(&w);
    let found = tokio::task::spawn_blocking(move || crate::peer::processes().map(|t| crate::peer::descends_agent(pid, &t, &agents))).await;
    match found {
        Ok(Ok(None)) => next.run(req).await,
        Ok(Ok(Some(Ok(_)))) => crate::peer::refuse(&path, crate::peer::AGENT_ADMIN),
        Ok(Ok(Some(Err(())))) => {
            crate::peer::refuse(&path, "Wheelhouse can't find the process that connected on its socket, so it doesn't take this request: try again, or use the app.")
        }
        Ok(Err(e)) => {
            say!("worker: couldn't read processes to check socket peer: {e:#}");
            crate::peer::refuse(&path, "Wheelhouse couldn't tell whether an agent is asking, so it doesn't take this request: try again, or use the app.")
        }
        Err(e) => {
            say!("worker: socket peer check stopped: {e}");
            crate::peer::refuse(&path, "Wheelhouse couldn't tell whether an agent is asking, so it doesn't take this request: try again, or use the app.")
        }
    }
}

pub(crate) fn router(w: Worker, shutdown: Arc<Notify>) -> Router {
    let state = AppState { worker: w.clone(), shutdown };
    let admin = Router::new()
        .route("/api/v1/worker", get(status_m2_route))
        .route("/api/v1/worker/status", get(status_v1_route))
        .route("/api/v1/worker/mode", get(mode_route))
        .route("/api/v1/worker/enroll", post(enroll_route))
        .route("/api/v1/worker/leave", post(leave_route))
        .route("/api/v1/worker/rotate", post(rotate_route))
        .route("/api/hook", post(hook_route))
        .route("/api/hub/stop", post(stop_route))
        .layer(middleware::from_fn_with_state(w.clone(), no_agent_admin))
        .with_state(state);
    super::local::router(w).merge(admin)
}

fn fail(status: StatusCode, msg: impl std::fmt::Display) -> Response {
    let code = match status {
        StatusCode::NOT_FOUND => ErrorCode::NotFound,
        StatusCode::CONFLICT => ErrorCode::InvalidState,
        StatusCode::BAD_REQUEST => ErrorCode::Malformed,
        StatusCode::FORBIDDEN => ErrorCode::Forbidden,
        _ => ErrorCode::Unavailable,
    };
    let mut e = crate::control::accept::api_error(code, crate::runtime::redact_secrets(&msg.to_string()));
    e.message = e.message.trim_end_matches('.').to_string() + ".";
    (status, axum::Json(json!({ "error": e }))).into_response()
}

async fn mode_route(State(st): State<AppState>) -> Response {
    let control = st.worker.pins().ok().and_then(|pins| pins.into_iter().find(|p| p.stopped.is_none()).map(|p| p.endpoint));
    axum::Json(json!({
        "mode": "worker",
        "worker": st.worker.worker,
        "control": control,
        "version": env!("CARGO_PKG_VERSION"),
        "commit": env!("WH_COMMIT"),
        "branch": env!("WH_BRANCH"),
        "pid": std::process::id(),
        "uptime_secs": st.worker.uptime_secs(),
    }))
    .into_response()
}

async fn status_m2_route(State(st): State<AppState>) -> Response {
    match st.worker.status() {
        Ok(v) => axum::Json(v).into_response(),
        Err(e) => fail(StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}")),
    }
}

async fn status_v1_route(State(st): State<AppState>) -> Response {
    let w = st.worker.clone();
    match tokio::task::spawn_blocking(move || super::status::status(&w)).await {
        Ok(Ok(s)) => axum::Json(s).into_response(),
        Ok(Err(e)) => fail(StatusCode::SERVICE_UNAVAILABLE, format!("The worker's status didn't read: {e:#}")),
        Err(e) => fail(StatusCode::SERVICE_UNAVAILABLE, format!("The worker's status didn't read: {e}")),
    }
}

#[derive(Deserialize)]
struct EnrollBody {
    server: String,
    code: String,
    #[serde(default)]
    name: Option<String>,
}

async fn enroll_route(State(st): State<AppState>, axum::Json(b): axum::Json<EnrollBody>) -> Response {
    if let Some(n) = &b.name
        && !crate::control::enroll::label_ok(n)
    {
        return fail(StatusCode::BAD_REQUEST, "A worker's name is 1 to 40 letters, digits, dashes, dots or underscores");
    }
    match st.worker.enroll(&b.server, &b.code, b.name.as_deref(), None).await {
        Ok(pin) => axum::Json(json!({ "pin": pin, "control_set": true, "control_error": null })).into_response(),
        Err(e) => {
            let status = match e.downcast_ref::<super::remote::Refused>() {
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
    #[serde(default)]
    new_key: bool,
}

async fn leave_route(State(st): State<AppState>, body: axum::body::Bytes) -> Response {
    let b: LeaveBody = if body.is_empty() { LeaveBody::default() } else { serde_json::from_slice(&body).unwrap_or_default() };
    match st.worker.leave_with(b.control, b.new_key) {
        Ok((left, key)) => axum::Json(json!({ "left": left, "key": key })).into_response(),
        Err(e) => fail(StatusCode::CONFLICT, format!("{e:#}")),
    }
}

#[derive(Deserialize)]
struct RotateBody {
    code: String,
    #[serde(default)]
    control: Option<ControlId>,
}

async fn rotate_route(State(st): State<AppState>, axum::Json(b): axum::Json<RotateBody>) -> Response {
    match st.worker.rotate(b.control, &b.code).await {
        Ok(super::rotate::Sent::Rotated(pin)) => axum::Json(json!({ "rotated": true, "pin": pin, "key": st.worker.signer.keyid() })).into_response(),
        Ok(super::rotate::Sent::Refused(why)) => fail(StatusCode::FORBIDDEN, format!("The control plane refused the rotation ({why}): this worker keeps its key")),
        Ok(super::rotate::Sent::Stopped(why)) => fail(StatusCode::CONFLICT, format!("The rotation stopped: {why}")),
        Ok(super::rotate::Sent::Idle) => fail(StatusCode::CONFLICT, "No rotation is under way"),
        Ok(super::rotate::Sent::Later(why) | super::rotate::Sent::Rejected(_, why)) => {
            st.worker.remote.changed.notify_waiters();
            (StatusCode::ACCEPTED, axum::Json(json!({ "rotated": false, "pending": true, "why": crate::runtime::redact_secrets(&why) }))).into_response()
        }
        Err(e) => fail(StatusCode::CONFLICT, format!("{e:#}")),
    }
}

async fn hook_route(State(st): State<AppState>, exts: axum::http::Extensions, body: axum::body::Bytes) -> Response {
    let Some(pid) = exts.get::<ConnectInfo<crate::peer::Peer>>().and_then(|ConnectInfo(p)| p.pid).filter(|&p| p > 0) else {
        return fail(StatusCode::FORBIDDEN, "A hook for a pane must come from that pane over the local socket");
    };
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
    let (Some(event), Some(block)) = (v["event"].as_str(), v["block"].as_str()) else {
        return axum::Json(json!({})).into_response();
    };
    let payload = v.get("payload").cloned().unwrap_or_else(|| json!({}));
    if crate::memory::is_subagent_hook(&payload) {
        return axum::Json(json!({})).into_response();
    }
    let agent = v["agent"].as_str().unwrap_or("agent");
    // Managed remote run without WH_SOCKET/run token: verify pane ancestry and route to its attempt stream.
    if st.worker.partition.remote(block).is_some() && st.worker.adopted_by_block(block).is_none() {
        return match st.worker.remote_hook(block, pid, event, agent, &payload).await {
            Ok(_) => axum::Json(json!({ "worker": true })).into_response(),
            Err(e) => fail(StatusCode::FORBIDDEN, format!("{e:#}")),
        };
    }
    // Verify caller PID belongs to `block`'s pane ancestry before accepting any hook.
    let pane = match st.worker.observe.pane(block) {
        super::observe::Seen::Here(p) => p,
        _ => return fail(StatusCode::FORBIDDEN, "This process isn't in that pane: a hook for a pane comes from that pane"),
    };
    let mut pane_pids = BTreeMap::new();
    let label = if pane.label.is_empty() { pane.block.clone() } else { pane.label.clone() };
    if let Some(fg) = pane.pid {
        pane_pids.insert(fg, crate::peer::AgentProc { pane: label.clone(), block: pane.block.clone(), name: None });
    }
    for r in &pane.records {
        if let Some(o) = &r.owner {
            let name = (!o.name.is_empty()).then(|| o.name.clone());
            pane_pids.entry(o.pid).or_insert_with(|| crate::peer::AgentProc { pane: label.clone(), block: pane.block.clone(), name });
        }
    }
    if pane_pids.is_empty() {
        return fail(StatusCode::FORBIDDEN, "This process isn't in that pane: a hook for a pane comes from that pane");
    }
    let caller_ok =
        tokio::task::spawn_blocking(move || crate::peer::processes().ok().is_some_and(|procs| matches!(crate::peer::descends_agent(pid as u32, &procs, &pane_pids), Some(Ok(_)))))
            .await
            .unwrap_or(false);
    if !caller_ok {
        return fail(StatusCode::FORBIDDEN, "This process isn't in that pane: a hook for a pane comes from that pane");
    }
    let adopted = st.worker.adopted_by_block(block);
    if let Some(adopted) = &adopted {
        let mut data = super::local::hook_data(agent, &payload);
        if let Some(obj) = data.as_object_mut() {
            obj.insert("binding".into(), json!(adopted.binding));
        }
        let session = data["session_id"]
            .as_str()
            .or_else(|| data["thread_id"].as_str())
            .or_else(|| data["thread-id"].as_str())
            .or_else(|| data["conversationId"].as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let ev = crate::execution::wire::EventBody::Hook { event: event.to_string(), session, data };
        if let Err(e) = st.worker.tx(|t| t.event(adopted.control, &crate::execution::wire::Stream::Principal, crate::execution::wire::Lane::Run, &ev).map(|_| ())) {
            say!("worker: journaling adopted hook for {block}: {e:#}");
        } else {
            st.worker.events.notify_waiters();
        }
    }
    let explicit_mode = v["memory"].as_str().map_or(crate::memory::Mode::Recall, |s| crate::memory::Mode::parse(s).unwrap_or(crate::memory::Mode::Off));
    let explicit_auto = v["memory_auto"].as_bool().unwrap_or(true);
    if crate::memory::skip_hook(event, &payload) || !crate::memory::wanted(agent, event, explicit_mode, explicit_auto) {
        return axum::Json(json!({})).into_response();
    }
    let pin = match st.worker.pins() {
        Ok(pins) => match &adopted {
            Some(a) => pins.into_iter().find(|p| p.control == a.control && p.stopped.is_none()),
            None => pins.into_iter().find(|p| p.stopped.is_none()),
        },
        Err(_) => None,
    };
    let Some(pin) = pin else {
        return axum::Json(json!({})).into_response();
    };
    let cwd = pane.cwd.as_deref().or_else(|| crate::memory::hook_cwd(&payload)).map(PathBuf::from);
    let repo = match cwd {
        Some(c) => tokio::time::timeout(Duration::from_millis(500), tokio::task::spawn_blocking(move || crate::memory::repo_of_dir(&c))).await.ok().and_then(Result::ok).flatten(),
        None => None,
    };
    let Some(repo) = repo else {
        return axum::Json(json!({})).into_response();
    };
    let req = json!({
        "event": event,
        "agent": agent,
        "payload": payload,
        "repo": repo,
        "binding": adopted.as_ref().map(|a| a.binding),
        "block": block,
        "memory": v["memory"],
        "memory_auto": v["memory_auto"],
    });
    let session = st.worker.link(pin.control).session;
    let timeout = Duration::from_millis(if crate::memory::is_prompt_event(event) { 3_500 } else { 1_500 });
    match super::local::signed(&st.worker, &pin, "POST", "/worker/v1/memory/context", serde_json::to_vec(&req).unwrap_or_default(), None, timeout).await {
        Ok((200, headers, bytes)) => {
            let Some(session) = session else {
                say!("worker: pane memory context for {block} refused: link to {} has no registered session", pin.endpoint);
                return axum::Json(json!({})).into_response();
            };
            let sig_ok = headers
                .get("x-wh-control-sig")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|sig| crate::control::enroll::verify_lines(&pin.key, &crate::execution::wire::exchange_reply_lines(pin.control, session, &bytes), sig));
            if !sig_ok {
                say!("worker: pane memory context for {block} had missing or invalid x-wh-control-sig; refusing untrusted context");
                return axum::Json(json!({})).into_response();
            }
            let val: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
            axum::Json(val).into_response()
        }
        Ok((status, _, _)) => {
            say!("worker: pane memory context for {block} answered HTTP {status}; continuing without context");
            axum::Json(json!({})).into_response()
        }
        Err(e) => {
            say!("worker: pane memory context for {block} failed: {e:#}; continuing without context");
            axum::Json(json!({})).into_response()
        }
    }
}

async fn stop_route(State(st): State<AppState>) -> Response {
    let sd = st.shutdown.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        sd.notify_waiters();
    });
    axum::Json(json!({ "stopping": true })).into_response()
}

// ---- lightweight local config watcher & optional keep-awake ----------------------------

fn file_stamp(p: &Path) -> Option<(Option<SystemTime>, u64)> {
    let m = std::fs::metadata(p).ok()?;
    m.is_file().then(|| (m.modified().ok(), m.len()))
}

async fn watch_local_config(w: Worker) {
    let wp = w.settings.worker_config_path.clone().unwrap_or_else(super::config::worker_config_path);
    let sp = crate::settings::path();
    let mut last = (file_stamp(&wp), file_stamp(&sp));
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let cur = (file_stamp(&wp), file_stamp(&sp));
        if cur != last {
            last = cur;
            w.reload_local_config();
        }
    }
}

#[cfg(target_os = "macos")]
async fn keep_awake_loop(w: Worker) {
    let mut child: Option<tokio::process::Child> = None;
    loop {
        let (keep_awake, on_battery) = w.effective_power();
        let ac_power = match tokio::task::spawn_blocking(crate::power::current_source).await.unwrap_or(crate::power::Source::Unknown) {
            crate::power::Source::Ac => Some(true),
            crate::power::Source::Battery => Some(false),
            crate::power::Source::Unknown => None,
        };
        let active = w.read(|t| super::open_launches(t).map(|v| !v.is_empty())).unwrap_or(false);
        let power_ok = on_battery || ac_power.unwrap_or(true);
        let want = keep_awake && active && power_ok;
        let (holding, last_error) = if want {
            let alive = match child.as_mut().map(|c| c.try_wait()) {
                Some(Ok(None)) => true,
                Some(Ok(Some(status))) => {
                    child = None;
                    say!("worker: caffeinate exited unexpectedly ({status}); respawning");
                    false
                }
                Some(Err(e)) => {
                    child = None;
                    say!("worker: checking caffeinate failed ({e}); respawning");
                    false
                }
                None => false,
            };
            if alive {
                (true, None)
            } else {
                match tokio::process::Command::new("/usr/bin/caffeinate").args(["-i", "-s"]).kill_on_drop(true).spawn() {
                    Ok(c) => {
                        child = Some(c);
                        (true, None)
                    }
                    Err(e) => (false, Some(format!("spawning /usr/bin/caffeinate failed: {e}"))),
                }
            }
        } else {
            if let Some(mut c) = child.take() {
                let _ = c.kill().await;
            }
            (false, None)
        };
        w.set_power_status(super::status::WorkerPowerStatus { enabled: keep_awake, on_battery, ac_power, holding_caffeinate: holding, last_error });
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::ids::{BindingId, RunId};
    use crate::execution::spec::AgentApp;
    use crate::execution::wire::{AdoptPane, Lane, Stream};
    use crate::execution::worker::{Grant, TrustClass};
    use crate::worker::observe::{Observe, PaneView, Seen};
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    struct StaticObserve(Mutex<Vec<PaneView>>);

    impl Observe for StaticObserve {
        fn connected(&self) -> bool {
            true
        }

        fn coverage(&self) -> crate::mirror::Coverage {
            crate::mirror::Coverage::Complete
        }

        fn panes(&self) -> Vec<PaneView> {
            self.0.lock().unwrap().clone()
        }

        fn pane(&self, block: &str) -> Seen {
            let found = self.0.lock().unwrap().iter().find(|p| p.block == block).cloned();
            match found {
                Some(p) => Seen::Here(p),
                None => Seen::Gone,
            }
        }
    }

    fn make_grant(trust: TrustClass) -> Grant {
        Grant { revision: 1, projects: Default::default(), roles: Default::default(), pools: Default::default(), max_slots: 0, trust, labels: Default::default() }
    }

    fn agent_pane(block: &str, pid: Option<u32>, is_agent: bool) -> PaneView {
        PaneView {
            block: block.into(),
            session: "session:1".into(),
            session_label: "work".into(),
            window: None,
            label: "pane".into(),
            process: Some(if is_agent { "claude" } else { "zsh" }.into()),
            pid,
            cwd: Some("/tmp".into()),
            current: true,
            records: if is_agent {
                vec![crate::mirror::Record {
                    id: "r1".into(),
                    state: "idle".into(),
                    kind: None,
                    app: Some("claude-code".into()),
                    effective_app: Some("claude-code".into()),
                    title: None,
                    msg: None,
                    updated_at: Some("2026-12-25T12:00:00.000Z".into()),
                    owner: None,
                }]
            } else {
                Vec::new()
            },
        }
    }

    #[tokio::test]
    async fn premerge_wh_rex_advertises_all_four_agents_and_warmed_path_env_is_used() {
        let _env_lock = crate::settings::ENV_LOCK.lock().await;
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-premerge-probe-{}", crate::control::store::new_id().short())));
        let bin = dir.0.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let claude = bin.join("claude");
        std::fs::write(&claude, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();

        let obs = Arc::new(StaticObserve(Mutex::new(Vec::new())));
        let mut settings = Settings::new(PathBuf::from("/usr/bin/true"), dir.0.join("w.sock"));
        settings.probe = true;
        settings.path = Some(bin.to_string_lossy().into_owned());
        let w = Worker::open(&dir.0.join("worker"), settings, obs.clone(), RexAdapter::open(RexSetting::Cli)).unwrap();
        super::super::probe::invalidate();

        // Without WH_REX: only claude (installed in bin) is advertised, not Pi.
        {
            let _g = crate::settings::EnvGuard::set(&[("WH_REX", None), ("WH_CLAUDE", None)]);
            let caps = w.capabilities();
            assert!(caps.agents.iter().any(|a| a.app == AgentApp::ClaudeCode));
            assert!(!caps.agents.iter().any(|a| a.app == AgentApp::Pi), "without WH_REX, uninstalled Pi must not be advertised");
        }

        // With WH_REX stand-in set: all 4 agents are advertised, keeping simulated Pi with hooks=true.
        {
            let _g = crate::settings::EnvGuard::set(&[("WH_REX", Some(Path::new("/tmp/fake-rex"))), ("WH_CLAUDE", None)]);
            let caps = w.capabilities();
            for app in [AgentApp::ClaudeCode, AgentApp::Codex, AgentApp::Agy, AgentApp::Pi] {
                assert!(caps.agents.iter().any(|a| a.app == app), "WH_REX stand-in must advertise {app:?}");
            }
            let pi = caps.agents.iter().find(|a| a.app == AgentApp::Pi).unwrap();
            assert!(pi.hooks, "simulated WH_REX agent should advertise hooks=true");
        }

        // Warming path_env() populates OnceLock so effective_path_sync() returns the login-shell PATH.
        let mut settings2 = Settings::new(PathBuf::from("/usr/bin/true"), dir.0.join("w2.sock"));
        settings2.probe = true;
        settings2.path = None;
        let w2 = Worker::open(&dir.0.join("worker2"), settings2, obs, RexAdapter::open(RexSetting::Cli)).unwrap();
        let warmed = w2.path_env().await;
        assert_eq!(w2.effective_path_sync(), warmed, "effective_path_sync must use warmed login-shell PATH");
    }

    #[tokio::test]
    async fn premerge_thin_worker_socket_guards_and_pidlock_flock() {
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-premerge-serve-{}", crate::control::store::new_id().short())));
        let sock = dir.0.join("w.sock");
        std::fs::create_dir_all(&dir.0).unwrap();

        // 1. PidLock flock prevents concurrent acquisition and releases cleanly on Drop.
        {
            let lock1 = PidLock::acquire(&dir.0, &sock).unwrap();
            assert!(PidLock::acquire(&dir.0, &sock).is_err(), "second flock acquire must fail while held");
            drop(lock1);
            let _lock2 = PidLock::acquire(&dir.0, &sock).unwrap();
        }

        // 2. Socket anti-agent guard on admin routes and PeerPid check on /api/hook.
        let our_pid = std::process::id();
        let obs = Arc::new(StaticObserve(Mutex::new(vec![agent_pane("block:agent-1", Some(our_pid), true)])));
        let settings = Settings::new(PathBuf::from("/usr/bin/true"), sock.clone());
        let w = Worker::open(&dir.0.join("worker"), settings, obs.clone(), RexAdapter::open(RexSetting::Cli)).unwrap();
        let control = ControlId(crate::worker::journal::random_id());
        w.set_grant(control, 1, make_grant(TrustClass::Owner));
        let binding = BindingId(crate::worker::journal::random_id());
        w.adopt_pane(control, &AdoptPane { block: "block:agent-1".into(), docket: "S-1".into(), binding, generation: 1 }).unwrap();

        let app = router(w.clone(), Arc::new(Notify::new())).layer(axum::Extension(crate::peer::OnSocket));

        // Admin routes with OnSocket but NO Peer fail closed (403).
        for path in ["/api/v1/worker/enroll", "/api/v1/worker/leave", "/api/v1/worker/rotate", "/api/hub/stop"] {
            let req = Request::builder().method("POST").uri(path).header("content-type", "application/json").body(Body::from("{}")).unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{path} without Peer on socket must fail closed 403");
        }

        // Admin routes from an agent pane PID return 403.
        for path in ["/api/v1/worker/enroll", "/api/v1/worker/leave", "/api/v1/worker/rotate", "/api/hub/stop"] {
            let mut req = Request::builder().method("POST").uri(path).header("content-type", "application/json").body(Body::from("{}")).unwrap();
            req.extensions_mut().insert(ConnectInfo(crate::peer::Peer { pid: Some(our_pid as i32), uid: None }));
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{path} from agent pane PID must return 403");
        }

        // /api/hook without Peer returns 403.
        let hook_body = json!({ "event": "Stop", "block": "block:agent-1", "agent": "claude-code", "payload": { "session_id": "s1" } }).to_string();
        let req = Request::builder().method("POST").uri("/api/hook").header("content-type", "application/json").body(Body::from(hook_body.clone())).unwrap();
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), StatusCode::FORBIDDEN, "/api/hook without Peer must fail closed 403");

        // /api/hook with mismatched pane block returns 403.
        let bad_hook = json!({ "event": "Stop", "block": "block:other", "agent": "claude-code", "payload": {} }).to_string();
        let mut req = Request::builder().method("POST").uri("/api/hook").header("content-type", "application/json").body(Body::from(bad_hook)).unwrap();
        req.extensions_mut().insert(ConnectInfo(crate::peer::Peer { pid: Some(our_pid as i32), uid: None }));
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), StatusCode::FORBIDDEN, "/api/hook for foreign block must return 403");

        // /api/hook from matching pane PID succeeds and journals Hook event on adopted control stream.
        let mut req = Request::builder().method("POST").uri("/api/hook").header("content-type", "application/json").body(Body::from(hook_body)).unwrap();
        req.extensions_mut().insert(ConnectInfo(crate::peer::Peer { pid: Some(our_pid as i32), uid: None }));
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), StatusCode::OK, "/api/hook from matching pane PID must succeed");
        let events = w.journal(|j| j.unacked(control)).unwrap();
        assert!(events.iter().any(|e| matches!(e.stream, Stream::Principal) && e.lane == Lane::Run), "adopted hook must journal on Principal stream");

        // Once caller is no longer in an agent pane, /api/hub/stop succeeds (200).
        obs.0.lock().unwrap().clear();
        let mut req = Request::builder().method("POST").uri("/api/hub/stop").body(Body::empty()).unwrap();
        req.extensions_mut().insert(ConnectInfo(crate::peer::Peer { pid: Some(our_pid as i32), uid: None }));
        assert_eq!(app.oneshot(req).await.unwrap().status(), StatusCode::OK, "non-agent owner caller on socket may stop daemon");
    }

    #[test]
    fn premerge_worker_adopt_pane_trust_lock_agent_and_partition_guards() {
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-premerge-adopt-{}", crate::control::store::new_id().short())));
        let obs = Arc::new(StaticObserve(Mutex::new(vec![agent_pane("block:shell", Some(111), false), agent_pane("block:claude", Some(222), true)])));
        let mut settings = Settings::new(PathBuf::from("/usr/bin/true"), dir.0.join("w.sock"));
        let mut locked = std::collections::BTreeSet::new();
        locked.insert("report_unmanaged".to_string());
        settings.initial_local_config = Some(crate::worker::config::LocalWorkerFile {
            config: crate::execution::worker::WorkerConfig { report_unmanaged: Some(false), ..Default::default() },
            locked_keys: locked,
            slots_ceiling: None,
        });
        let w_locked = Worker::open(&dir.0.join("w-locked"), settings, obs.clone(), RexAdapter::open(RexSetting::Cli)).unwrap();
        let c1 = ControlId(crate::worker::journal::random_id());
        let c2 = ControlId(crate::worker::journal::random_id());
        w_locked.set_grant(c1, 1, make_grant(TrustClass::Owner));
        let req = AdoptPane { block: "block:claude".into(), docket: "S-1".into(), binding: BindingId(crate::worker::journal::random_id()), generation: 1 };
        assert!(w_locked.adopt_pane(c1, &req).is_err(), "locked report_unmanaged=false must refuse adopt_pane");

        // Normal unlocked worker tests trust, non-agent shell, missing pane, and partition collision.
        let w = Worker::open(&dir.0.join("w"), Settings::new(PathBuf::from("/usr/bin/true"), dir.0.join("w2.sock")), obs, RexAdapter::open(RexSetting::Cli)).unwrap();
        // 1. Non-Owner (Sandbox) remote trust refused.
        w.set_grant(c1, 1, make_grant(TrustClass::Sandbox));
        assert!(w.adopt_pane(c1, &req).is_err(), "non-Owner trust control plane must be refused");

        // 2. Owner trust allowed on agent pane, refused on shell pane and missing pane.
        w.set_grant(c1, 1, make_grant(TrustClass::Owner));
        let shell_req = AdoptPane { block: "block:shell".into(), docket: "S-1".into(), binding: BindingId(crate::worker::journal::random_id()), generation: 1 };
        assert!(w.adopt_pane(c1, &shell_req).is_err(), "non-agent shell pane must never be adopted");
        let missing_req = AdoptPane { block: "block:missing".into(), docket: "S-1".into(), binding: BindingId(crate::worker::journal::random_id()), generation: 1 };
        assert!(w.adopt_pane(c1, &missing_req).is_err(), "absent pane must not be adopted");

        // 3. Adopted pane held by c1 cannot be hijacked by c2.
        w.adopt_pane(c1, &req).unwrap();
        w.set_grant(c2, 1, make_grant(TrustClass::Owner));
        let hijack = AdoptPane { block: "block:claude".into(), docket: "S-2".into(), binding: BindingId(crate::worker::journal::random_id()), generation: 1 };
        assert!(w.adopt_pane(c2, &hijack).is_err(), "block already held by c1 must not be overwritten by c2");
        assert_eq!(w.partition.holder("block:claude").map(|h| h.control), Some(c1));

        // 4. Block held by another control in partition cannot be adopted.
        let run_attempt = crate::execution::ids::AttemptRef { run: RunId(crate::worker::journal::random_id()), n: 1 };
        w.release_adopted(c1, req.binding).unwrap();
        w.partition.hold("block:claude", crate::worker::partition::Held { control: c2, attempt: run_attempt, remote: true });
        assert!(w.adopt_pane(c1, &req).is_err(), "partition hold belonging to c2 must block adoption by c1");
    }
}
