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
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::json;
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

/// RAII guard for `<state_dir>/worker.pid`, refusing to run beside a live
/// `wh serve` or another `wh worker serve` sharing the same state dir/socket.
struct PidLock {
    path: PathBuf,
    socket: PathBuf,
}

impl PidLock {
    fn acquire(state_dir: &Path, socket: &Path) -> Result<Self> {
        if std::os::unix::net::UnixStream::connect(socket).is_ok() {
            bail!("Wheelhouse is already running on {} (`wh worker status` or `wh status`). Stop it first with `wh down`.", crate::paths::tilde(&socket.to_string_lossy()));
        }
        std::fs::create_dir_all(state_dir).with_context(|| format!("creating {}", state_dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(state_dir, std::fs::Permissions::from_mode(0o700));
        }
        let path = state_dir.join("worker.pid");
        if let Ok(raw) = std::fs::read_to_string(&path)
            && let Ok(pid) = raw.trim().parse::<i32>()
            && pid > 0
            && pid != std::process::id() as i32
            && pid_alive(pid)
        {
            bail!("another `wh worker serve` (pid {pid}) already owns {}", crate::paths::tilde(&path.to_string_lossy()));
        }
        std::fs::write(&path, format!("{}\n", std::process::id())).with_context(|| format!("writing {}", path.display()))?;
        Ok(PidLock { path, socket: socket.to_path_buf() })
    }
}

impl Drop for PidLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(&self.socket);
    }
}

fn pid_alive(pid: i32) -> bool {
    // kill(pid, 0) checks process existence without sending a signal.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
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
    let lock = PidLock::acquire(&opts.state_dir, &opts.socket)?;
    let mirror = Arc::new(Mutex::new(Mirror::default()));
    let observe = Arc::new(StandaloneMirrorObserve(mirror.clone()));
    let rex = RexAdapter::open(opts.rex);
    let worker_dir = opts.state_dir.join("worker");
    let w = Worker::open(&worker_dir, opts.settings, observe, rex)?;
    let _ = w.rex.refresh().await;

    let _ = std::fs::remove_file(&opts.socket);
    let listener = tokio::net::UnixListener::bind(&opts.socket).with_context(|| format!("binding {}", opts.socket.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&opts.socket, std::fs::Permissions::from_mode(0o600));
    }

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
    tokio::select! {
        _ = sd.notified() => {}
        _ = tokio::signal::ctrl_c() => {}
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

fn router(w: Worker, shutdown: Arc<Notify>) -> Router {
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

async fn hook_route(State(st): State<AppState>, body: axum::body::Bytes) -> Response {
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
    let (Some(event), Some(block)) = (v["event"].as_str(), v["block"].as_str()) else {
        return axum::Json(json!({})).into_response();
    };
    let payload = v.get("payload").cloned().unwrap_or_else(|| json!({}));
    if payload["agent_id"].as_str().is_some_and(|s| !s.is_empty()) {
        return axum::Json(json!({})).into_response();
    }
    if let Some(adopted) = st.worker.adopted_by_block(block) {
        let agent = v["agent"].as_str().unwrap_or("agent");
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
    axum::Json(json!({})).into_response()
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
        let active = w.read(|t| super::open_launches(t).map(|v| !v.is_empty())).unwrap_or(false);
        let want = keep_awake && active && (on_battery || on_ac_power());
        if want {
            let alive = child.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None)));
            if !alive {
                child = tokio::process::Command::new("/usr/bin/caffeinate").args(["-i", "-s"]).kill_on_drop(true).spawn().ok();
            }
        } else if let Some(mut c) = child.take() {
            let _ = c.kill().await;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

#[cfg(target_os = "macos")]
fn on_ac_power() -> bool {
    std::process::Command::new("/usr/bin/pmset").args(["-g", "batt"]).output().ok().is_some_and(|o| String::from_utf8_lossy(&o.stdout).contains("AC Power"))
}
