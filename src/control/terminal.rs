//! Phase 2 worker-initiated WebSocket terminal stream broker (`terminal.v1`).
//!
//! The control plane NEVER opens outbound connections to workers. When a browser
//! opens `GET /api/dockets/{id}/terminal/stream` for a remote binding whose
//! worker negotiated `terminal.v1`, the control plane:
//! 1. Reserves a single-use, short-lived `stream_id` in [`TerminalStreams`]
//!    (enforcing `MAX_STREAMS_PER_WORKER`).
//! 2. Dispatches `RpcRequest::OpenTerminalStream { stream_id, binding, expires_ms }`
//!    over `/worker/v1/exchange`.
//! 3. Accepts the worker's authenticated WebSocket upgrade on
//!    `GET /worker/v1/terminal/{stream_id}` (reusing `worker_api::pre_check` so
//!    host Ed25519/PQ signatures and sandbox `whsbx1.` bearer tokens compose
//!    automatically).
//! 4. Bridges incoming Binary VT chunks and Text control frames (`resize`,
//!    `theme`, `exit`, `end`) directly into the browser's SSE stream, while
//!    optionally forwarding `POST /api/dockets/{id}/terminal/input` writes down
//!    the open WebSocket for sub-10ms round trips.
//!
//! Lock discipline: `TerminalStreams`'s internal mutex is a leaf lock — never
//! held across `.await` and never held while acquiring `Shared::lock()`.

// The API's own error body is returned as it is.
#![allow(clippy::result_large_err)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Extension, Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, mpsc, oneshot, watch};

use super::accept::api_error;
use super::store as cs;
use super::worker_api::{Authed, BodyHash, body_ok, deny};
use crate::execution::codes::{ApiError, ErrorCode};
use crate::execution::ids::{BindingId, CommandId, WorkerId};
use crate::execution::wire::{RpcRequest, TERMINAL_FEATURE};
use crate::hub::Shared;

/// Maximum concurrent terminal WebSocket streams (pending + active) per worker.
pub const MAX_STREAMS_PER_WORKER: usize = 8;
/// Maximum WebSocket frame/message size on `/worker/v1/terminal/{stream_id}` (64 KiB).
pub const MAX_WS_FRAME_BYTES: usize = 64 * 1024;
/// Maximum time to wait for a worker to open a terminal stream WebSocket.
pub const OPEN_TIMEOUT: Duration = Duration::from_secs(5);
/// Server-to-worker WebSocket Ping keepalive cadence.
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
/// Disconnect a worker WebSocket after this much silence (3 missed pings).
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(45);
/// Close a stream cleanly if the browser SSE consumer stays full for this long.
pub const BACKPRESSURE_TIMEOUT: Duration = Duration::from_secs(2);
/// Wait for a fast-path WebSocket input acknowledgment before giving up.
pub const FAST_INPUT_TIMEOUT: Duration = Duration::from_secs(5);
/// Bounded channel depth between worker WebSocket reader and browser SSE writer.
pub const EVENT_CHANNEL_CAP: usize = 64;
/// Bounded channel depth for fast-path input writes into one live WebSocket.
pub const INPUT_CHANNEL_CAP: usize = 128;
/// Header sent by workers on `GET /worker/v1/terminal/{stream_id}` announcing
/// optional stream control extensions (e.g. `resize`). Older hubs ignore it.
pub const TERMINAL_CAPS_HEADER: &str = "x-wh-terminal-caps";
/// Optional header carrying initial Rex PTY dimensions (`<cols>x<rows>`) on
/// `GET /worker/v1/terminal/{stream_id}` so browser viewers size WASM before frame 0.
pub const TERMINAL_SIZE_HEADER: &str = "x-wh-terminal-size";

/// Text JSON frame sent from worker -> control plane over `/worker/v1/terminal/{stream_id}`.
/// Raw VT output bytes travel in Binary WebSocket frames (chunked <= 48 KiB).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerWsMsg {
    Resize {
        cols: u32,
        rows: u32,
    },
    Theme {
        #[serde(default)]
        fg: Option<String>,
        #[serde(default)]
        bg: Option<String>,
        #[serde(default)]
        cursor: Option<String>,
        #[serde(default)]
        palette: Vec<String>,
        #[serde(default)]
        scheme: Option<String>,
    },
    Exit {
        #[serde(default)]
        code: i64,
    },
    End {
        #[serde(default)]
        reason: Option<String>,
    },
    InputAck {
        seq: u64,
        ok: bool,
        #[serde(default)]
        error: Option<String>,
    },
}

/// Text JSON frame sent from control plane -> worker over `/worker/v1/terminal/{stream_id}`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlWsMsg {
    Input { seq: u64, data: String },
    Resize { cols: u32, rows: u32 },
    Disown,
    Close,
}

/// Decoded terminal event delivered to the browser SSE loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalEvent {
    Output(Vec<u8>),
    Resize { cols: u32, rows: u32 },
    Theme { fg: Option<String>, bg: Option<String>, cursor: Option<String>, palette: Vec<String>, scheme: Option<String> },
    Exit { code: i64 },
    End,
}

/// Outcome of attempting fast-path input forwarding over an open terminal WebSocket.
#[derive(Debug, PartialEq, Eq)]
pub enum FastInputOutcome {
    /// Delivered and acknowledged by the worker over the open WebSocket.
    Sent,
    /// Worker received the write on WS and reported a Rex/terminal error.
    WorkerError(String),
    /// No active live WS stream for this binding, or WS closed before taking/acking it.
    NoStream,
}

enum StreamCmd {
    Input { data: String, ack_tx: Option<oneshot::Sender<std::result::Result<(), String>>> },
    Resize { cols: u32, rows: u32 },
    Disown,
}

struct PendingStream {
    worker: WorkerId,
    binding: BindingId,
    expires_ms: i64,
    attach_tx: oneshot::Sender<AttachedStream>,
}

struct ActiveStream {
    worker: WorkerId,
    binding: BindingId,
    cmd_tx: mpsc::Sender<StreamCmd>,
    close_tx: watch::Sender<bool>,
}

#[derive(Clone, Copy, Debug)]
struct Config {
    max_per_worker: usize,
    keepalive_interval: Duration,
    idle_timeout: Duration,
    backpressure_timeout: Duration,
    event_channel_cap: usize,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            max_per_worker: MAX_STREAMS_PER_WORKER,
            keepalive_interval: KEEPALIVE_INTERVAL,
            idle_timeout: IDLE_TIMEOUT,
            backpressure_timeout: BACKPRESSURE_TIMEOUT,
            event_channel_cap: EVENT_CHANNEL_CAP,
        }
    }
}

#[derive(Default)]
struct BrokerState {
    pending: HashMap<CommandId, PendingStream>,
    active: HashMap<CommandId, ActiveStream>,
    poll_wakes: HashMap<BindingId, Arc<Notify>>,
    cfg: Config,
}

/// Shared, cheaply cloneable broker for worker-initiated live terminal WebSockets.
#[derive(Clone, Default)]
pub struct TerminalStreams(Arc<Mutex<BrokerState>>);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Live terminal stream handle delivered to the browser's SSE task once the
/// worker completes the authenticated WebSocket upgrade. Dropping this handle
/// signals the WebSocket task to close cleanly.
pub struct AttachedStream {
    pub stream_id: CommandId,
    pub event_rx: mpsc::Receiver<TerminalEvent>,
    pub initial_size: Option<(u32, u32)>,
    cmd_tx: mpsc::Sender<StreamCmd>,
    supports_resize: bool,
    streams: TerminalStreams,
    close_tx: watch::Sender<bool>,
}

impl AttachedStream {
    /// Whether the remote worker supports Fit `Resize` / `Disown` frames over
    /// this live WebSocket (`x-wh-terminal-caps: resize`).
    pub fn supports_resize(&self) -> bool {
        self.supports_resize
    }

    /// Pipeline raw terminal input directly onto this stream's worker WebSocket
    /// without blocking the browser on per-keystroke HTTP round-trips.
    pub async fn send_input(&self, data: String) -> bool {
        self.cmd_tx.send(StreamCmd::Input { data, ack_tx: None }).await.is_ok()
    }

    /// Request Fit resize on the remote worker's Rex pane (no-op if the worker
    /// doesn't support live resize).
    pub async fn send_resize(&self, cols: u32, rows: u32) -> bool {
        if !self.supports_resize {
            return false;
        }
        self.cmd_tx.send(StreamCmd::Resize { cols, rows }).await.is_ok()
    }

    /// Release Fit ownership on the remote worker's Rex pane so Rex.app takes
    /// back its desktop size.
    pub async fn send_disown(&self) -> bool {
        if !self.supports_resize {
            return false;
        }
        self.cmd_tx.send(StreamCmd::Disown).await.is_ok()
    }
}

impl Drop for AttachedStream {
    fn drop(&mut self) {
        let _ = self.close_tx.send(true);
        self.streams.close_stream(self.stream_id);
    }
}

/// Removes an unattached pending ticket if the caller drops or falls back early.
pub struct PendingGuard {
    streams: TerminalStreams,
    stream_id: CommandId,
    armed: bool,
}

impl PendingGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if self.armed {
            self.streams.cancel_pending(self.stream_id);
        }
    }
}

struct ClaimedStream {
    stream_id: CommandId,
    event_tx: mpsc::Sender<TerminalEvent>,
    cmd_rx: mpsc::Receiver<StreamCmd>,
    close_rx: watch::Receiver<bool>,
    cfg: Config,
}

struct ActiveGuard {
    streams: TerminalStreams,
    stream_id: CommandId,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.streams.remove_active(self.stream_id);
    }
}

impl TerminalStreams {
    fn prune(st: &mut BrokerState, now_ms: i64) {
        st.pending.retain(|_, p| p.expires_ms > now_ms && !p.attach_tx.is_closed());
    }

    fn worker_total(st: &BrokerState, worker: WorkerId) -> usize {
        let p = st.pending.values().filter(|x| x.worker == worker).count();
        let a = st.active.values().filter(|x| x.worker == worker).count();
        p + a
    }

    /// Reserve a single-use `stream_id` for `(worker, binding)` bounded by `max_per_worker`.
    pub fn reserve(&self, worker: WorkerId, binding: BindingId, ttl: Duration) -> std::result::Result<(CommandId, i64, oneshot::Receiver<AttachedStream>, PendingGuard), ApiError> {
        let now_ms = crate::time::unix_ms();
        let ttl_ms = i64::try_from(ttl.as_millis()).unwrap_or(5_000).max(100);
        let expires_ms = now_ms.saturating_add(ttl_ms);
        let mut st = lock(&self.0);
        Self::prune(&mut st, now_ms);
        if Self::worker_total(&st, worker) >= st.cfg.max_per_worker {
            return Err(api_error(ErrorCode::AdmissionPressure, "Too many live terminal streams are open on that worker right now."));
        }
        let stream_id = CommandId(cs::new_id());
        let (attach_tx, attach_rx) = oneshot::channel();
        st.pending.insert(stream_id, PendingStream { worker, binding, expires_ms, attach_tx });
        Ok((stream_id, expires_ms, attach_rx, PendingGuard { streams: self.clone(), stream_id, armed: true }))
    }

    fn cancel_pending(&self, stream_id: CommandId) {
        lock(&self.0).pending.remove(&stream_id);
    }

    fn remove_active(&self, stream_id: CommandId) {
        lock(&self.0).active.remove(&stream_id);
    }

    /// Verify `worker` owns pending `stream_id`, promote it to active, and bridge
    /// its event channel to the waiting browser SSE/WS task.
    fn claim(&self, stream_id: CommandId, worker: WorkerId, supports_resize: bool, initial_size: Option<(u32, u32)>) -> std::result::Result<ClaimedStream, ApiError> {
        let now_ms = crate::time::unix_ms();
        let mut st = lock(&self.0);
        let Some(p) = st.pending.get(&stream_id) else {
            return Err(api_error(ErrorCode::NotFound, "Unknown or already claimed terminal stream."));
        };
        if p.worker != worker {
            // Never consume another worker's ticket on a spoofed request.
            return Err(api_error(ErrorCode::Forbidden, "That terminal stream belongs to another worker."));
        }
        let p = st.pending.remove(&stream_id).expect("checked above");
        if now_ms > p.expires_ms || p.attach_tx.is_closed() {
            return Err(api_error(ErrorCode::Gone, "That terminal stream ticket expired or its viewer left."));
        }
        let active_for_worker = st.active.values().filter(|a| a.worker == worker).count();
        if active_for_worker >= st.cfg.max_per_worker {
            return Err(api_error(ErrorCode::AdmissionPressure, "Too many live terminal streams are open on that worker right now."));
        }
        let cfg = st.cfg;
        let (event_tx, event_rx) = mpsc::channel(cfg.event_channel_cap);
        let (cmd_tx, cmd_rx) = mpsc::channel(INPUT_CHANNEL_CAP);
        let (close_tx, close_rx) = watch::channel(false);
        let attached = AttachedStream { stream_id, event_rx, initial_size, cmd_tx: cmd_tx.clone(), supports_resize, streams: self.clone(), close_tx: close_tx.clone() };
        if p.attach_tx.send(attached).is_err() {
            return Err(api_error(ErrorCode::Gone, "The viewer closed before the terminal stream attached."));
        }
        st.active.insert(stream_id, ActiveStream { worker, binding: p.binding, cmd_tx, close_tx });
        Ok(ClaimedStream { stream_id, event_tx, cmd_rx, close_rx, cfg })
    }

    /// Close one stream cleanly (if pending or active).
    pub fn close_stream(&self, stream_id: CommandId) {
        let mut st = lock(&self.0);
        st.pending.remove(&stream_id);
        if let Some(a) = st.active.remove(&stream_id) {
            let _ = a.close_tx.send(true);
        }
    }

    /// Close every pending and active terminal stream for `worker` (e.g. on revoke).
    pub fn close_for_worker(&self, worker: WorkerId) {
        let mut st = lock(&self.0);
        st.pending.retain(|_, p| p.worker != worker);
        let victims: Vec<CommandId> = st.active.iter().filter(|(_, a)| a.worker == worker).map(|(id, _)| *id).collect();
        for id in victims {
            if let Some(a) = st.active.remove(&id) {
                let _ = a.close_tx.send(true);
            }
        }
    }

    /// Close every pending and active terminal stream for `binding`.
    pub fn close_for_binding(&self, binding: BindingId) {
        let mut st = lock(&self.0);
        st.pending.retain(|_, p| p.binding != binding);
        let victims: Vec<CommandId> = st.active.iter().filter(|(_, a)| a.binding == binding).map(|(id, _)| *id).collect();
        for id in victims {
            if let Some(a) = st.active.remove(&id) {
                let _ = a.close_tx.send(true);
            }
        }
    }

    /// Forward raw terminal input down an already-open live WebSocket for `(worker, binding)`
    /// to avoid an `/worker/v1/exchange` round trip.
    pub async fn try_fast_input(&self, worker: WorkerId, binding: BindingId, data: &str) -> FastInputOutcome {
        let cmd_tx = {
            let st = lock(&self.0);
            st.active.values().find(|a| a.worker == worker && a.binding == binding).map(|a| a.cmd_tx.clone())
        };
        let Some(cmd_tx) = cmd_tx else {
            return FastInputOutcome::NoStream;
        };
        let (ack_tx, ack_rx) = oneshot::channel();
        if cmd_tx.try_send(StreamCmd::Input { data: data.to_string(), ack_tx: Some(ack_tx) }).is_err() {
            return FastInputOutcome::NoStream;
        }
        match tokio::time::timeout(FAST_INPUT_TIMEOUT, ack_rx).await {
            Ok(Ok(Ok(()))) => FastInputOutcome::Sent,
            Ok(Ok(Err(msg))) => FastInputOutcome::WorkerError(msg),
            Ok(Err(_)) => FastInputOutcome::NoStream,
            Err(_) => FastInputOutcome::WorkerError("Timed out waiting for terminal input acknowledgment.".into()),
        }
    }

    /// Notification handle woken whenever input or keys are written to `binding`,
    /// letting Phase 1 poll streams refresh promptly after keystrokes.
    pub fn poll_notify(&self, binding: BindingId) -> Arc<Notify> {
        let mut st = lock(&self.0);
        if st.poll_wakes.len() > 512 {
            st.poll_wakes.retain(|_, n| Arc::strong_count(n) > 1);
        }
        st.poll_wakes.entry(binding).or_insert_with(|| Arc::new(Notify::new())).clone()
    }

    /// Wake any active poll stream watching `binding`.
    pub fn poke_poll(&self, binding: BindingId) {
        let n = lock(&self.0).poll_wakes.get(&binding).cloned();
        if let Some(n) = n {
            n.notify_waiters();
        }
    }

    #[cfg(test)]
    pub fn active_count(&self, worker: WorkerId) -> usize {
        lock(&self.0).active.values().filter(|a| a.worker == worker).count()
    }

    #[cfg(test)]
    pub fn pending_count(&self, worker: WorkerId) -> usize {
        let now_ms = crate::time::unix_ms();
        let mut st = lock(&self.0);
        Self::prune(&mut st, now_ms);
        st.pending.values().filter(|p| p.worker == worker).count()
    }

    #[cfg(test)]
    pub fn set_test_config(&self, max_per_worker: usize, keepalive: Duration, idle: Duration, backpressure: Duration, event_cap: usize) {
        let mut st = lock(&self.0);
        st.cfg = Config { max_per_worker, keepalive_interval: keepalive, idle_timeout: idle, backpressure_timeout: backpressure, event_channel_cap: event_cap.max(1) };
    }
}

/// Request a live worker-initiated WebSocket stream for `(worker, binding)`.
/// Returns `Some(AttachedStream)` on live upgrade, or `None` immediately when the
/// worker lacks `terminal.v1`, is in CLI mode, or cannot open a live stream.
pub async fn open_remote_stream(shared: &Shared, worker: WorkerId, binding: BindingId) -> Option<AttachedStream> {
    let (streams, supported) = {
        let core = shared.lock();
        (core.terminal_streams.clone(), super::bindings::worker_supports_feature(&core, worker, TERMINAL_FEATURE))
    };
    if !supported {
        return None;
    }
    let (stream_id, expires_ms, mut attach_rx, mut guard) = match streams.reserve(worker, binding, OPEN_TIMEOUT) {
        Ok(r) => r,
        Err(e) => {
            say!("terminal: couldn't reserve live stream for {binding}: {}", e.message);
            return None;
        }
    };

    let rpc_fut = super::rpc::call(shared, worker, RpcRequest::OpenTerminalStream { stream_id, binding, expires_ms }, OPEN_TIMEOUT);
    tokio::pin!(rpc_fut);

    tokio::select! {
        attached = &mut attach_rx => {
            match attached {
                Ok(stream) => {
                    guard.disarm();
                    Some(stream)
                }
                Err(_) => None,
            }
        }
        rpc_res = &mut rpc_fut => {
            match rpc_res {
                Ok(_) => {
                    // Worker accepted and is completing WS upgrade; allow brief grace for attach_rx.
                    match tokio::time::timeout(Duration::from_secs(2), attach_rx).await {
                        Ok(Ok(stream)) => {
                            guard.disarm();
                            Some(stream)
                        }
                        _ => None,
                    }
                }
                Err(e) => {
                    if e.code != ErrorCode::InvalidState {
                        say!("terminal: live stream open for {binding} fell back to polling: {}", e.message);
                    }
                    None
                }
            }
        }
    }
}

/// `GET /worker/v1/terminal/{stream_id}`: worker-initiated authenticated WebSocket
/// upgrade (behind `worker_api::pre_check` and `sign_refusals`, exempt from `slow_client`).
pub async fn ws_route(
    State(shared): State<Shared>,
    Extension(who): Extension<Authed>,
    Extension(named): Extension<BodyHash>,
    Path(raw_stream_id): Path<String>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if who.is_provider() {
        return deny(api_error(ErrorCode::Forbidden, "Providers do not open terminal streams.").into());
    }
    if let Err(r) = body_ok(&named, &[]) {
        return r;
    }
    let stream_id = match CommandId::parse(&raw_stream_id) {
        Ok(id) => id,
        Err(_) => return deny(api_error(ErrorCode::Malformed, "Invalid terminal stream ID.").into()),
    };
    let supports_resize = headers.get(TERMINAL_CAPS_HEADER).and_then(|v| v.to_str().ok()).is_some_and(|v| v.split(',').any(|c| c.trim().eq_ignore_ascii_case("resize")));
    let initial_size = headers.get(TERMINAL_SIZE_HEADER).and_then(|v| v.to_str().ok()).and_then(|s| {
        let (c, r) = s.split_once('x')?;
        let cols: u32 = c.trim().parse().ok()?;
        let rows: u32 = r.trim().parse().ok()?;
        if (20..=1000).contains(&cols) && (4..=500).contains(&rows) { Some((cols, rows)) } else { None }
    });
    let streams = shared.lock().terminal_streams.clone();
    let claimed = match streams.claim(stream_id, who.worker, supports_resize, initial_size) {
        Ok(c) => c,
        Err(e) => return deny(e.into()),
    };
    ws.max_frame_size(MAX_WS_FRAME_BYTES).max_message_size(MAX_WS_FRAME_BYTES).on_upgrade(move |socket| drive_server_ws(streams, claimed, socket))
}

async fn send_event_bounded(tx: &mpsc::Sender<TerminalEvent>, ev: TerminalEvent, wait: Duration) -> bool {
    match tx.try_send(ev) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Closed(_)) => false,
        Err(mpsc::error::TrySendError::Full(ev)) => tokio::time::timeout(wait, tx.send(ev)).await.is_ok_and(|r| r.is_ok()),
    }
}

async fn drive_server_ws(streams: TerminalStreams, claimed: ClaimedStream, socket: WebSocket) {
    let ClaimedStream { stream_id, event_tx, mut cmd_rx, mut close_rx, cfg } = claimed;
    let _active = ActiveGuard { streams, stream_id };
    let (mut ws_tx, mut ws_rx) = socket.split();
    let mut keepalive = tokio::time::interval(cfg.keepalive_interval);
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // First tick fires immediately; consume it so the first ping goes out after `keepalive_interval`.
    keepalive.tick().await;

    let mut last_activity = Instant::now();
    let mut next_seq: u64 = 1;
    let mut pending_inputs: HashMap<u64, oneshot::Sender<std::result::Result<(), String>>> = HashMap::new();

    loop {
        tokio::select! {
            changed = close_rx.changed() => {
                if changed.is_err() || *close_rx.borrow() {
                    if let Ok(txt) = serde_json::to_string(&ControlWsMsg::Close) {
                        let _ = ws_tx.send(Message::Text(txt.into())).await;
                    }
                    let _ = ws_tx.send(Message::Close(None)).await;
                    break;
                }
            }
            _ = event_tx.closed() => {
                if let Ok(txt) = serde_json::to_string(&ControlWsMsg::Close) {
                    let _ = ws_tx.send(Message::Text(txt.into())).await;
                }
                let _ = ws_tx.send(Message::Close(None)).await;
                break;
            }
            _ = keepalive.tick() => {
                if last_activity.elapsed() >= cfg.idle_timeout {
                    say!("terminal: worker WebSocket {stream_id} timed out after {}s idle", cfg.idle_timeout.as_secs());
                    let _ = ws_tx.send(Message::Close(None)).await;
                    break;
                }
                if ws_tx.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
            }
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else { continue };
                let msg = match cmd {
                    StreamCmd::Input { data, ack_tx } => {
                        let seq = next_seq;
                        next_seq = next_seq.wrapping_add(1).max(1);
                        if let Some(tx) = ack_tx {
                            pending_inputs.insert(seq, tx);
                        }
                        ControlWsMsg::Input { seq, data }
                    }
                    StreamCmd::Resize { cols, rows } => ControlWsMsg::Resize { cols, rows },
                    StreamCmd::Disown => ControlWsMsg::Disown,
                };
                let Ok(txt) = serde_json::to_string(&msg) else {
                    continue;
                };
                if ws_tx.send(Message::Text(txt.into())).await.is_err() {
                    // Dropping `pending_inputs` signals NoStream fallback.
                    break;
                }
            }
            incoming = ws_rx.next() => {
                match incoming {
                    Some(Ok(Message::Binary(bytes))) => {
                        last_activity = Instant::now();
                        if bytes.len() > MAX_WS_FRAME_BYTES {
                            say!("terminal: worker WebSocket {stream_id} sent oversized frame ({} bytes); closing", bytes.len());
                            let _ = ws_tx.send(Message::Close(None)).await;
                            break;
                        }
                        if !send_event_bounded(&event_tx, TerminalEvent::Output(bytes.to_vec()), cfg.backpressure_timeout).await {
                            say!("terminal: closing worker WebSocket {stream_id} due to slow/closed viewer");
                            if let Ok(txt) = serde_json::to_string(&ControlWsMsg::Close) {
                                let _ = ws_tx.send(Message::Text(txt.into())).await;
                            }
                            let _ = ws_tx.send(Message::Close(None)).await;
                            break;
                        }
                    }
                    Some(Ok(Message::Text(text))) => {
                        last_activity = Instant::now();
                        if text.len() > MAX_WS_FRAME_BYTES {
                            let _ = ws_tx.send(Message::Close(None)).await;
                            break;
                        }
                        let Ok(msg) = serde_json::from_str::<WorkerWsMsg>(&text) else {
                            let _ = ws_tx.send(Message::Close(None)).await;
                            break;
                        };
                        match msg {
                            WorkerWsMsg::Resize { cols, rows } => {
                                if !send_event_bounded(&event_tx, TerminalEvent::Resize { cols, rows }, cfg.backpressure_timeout).await {
                                    let _ = ws_tx.send(Message::Close(None)).await;
                                    break;
                                }
                            }
                            WorkerWsMsg::Theme { fg, bg, cursor, palette, scheme } => {
                                if !send_event_bounded(&event_tx, TerminalEvent::Theme { fg, bg, cursor, palette, scheme }, cfg.backpressure_timeout).await {
                                    let _ = ws_tx.send(Message::Close(None)).await;
                                    break;
                                }
                            }
                            WorkerWsMsg::Exit { code } => {
                                if !send_event_bounded(&event_tx, TerminalEvent::Exit { code }, cfg.backpressure_timeout).await {
                                    let _ = ws_tx.send(Message::Close(None)).await;
                                    break;
                                }
                            }
                            WorkerWsMsg::End { .. } => {
                                let _ = send_event_bounded(&event_tx, TerminalEvent::End, cfg.backpressure_timeout).await;
                                let _ = ws_tx.send(Message::Close(None)).await;
                                break;
                            }
                            WorkerWsMsg::InputAck { seq, ok, error } => {
                                if let Some(ack_tx) = pending_inputs.remove(&seq) {
                                    let res = if ok { Ok(()) } else { Err(error.unwrap_or_else(|| "writing to remote terminal failed".into())) };
                                    let _ = ack_tx.send(res);
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {
                        last_activity = Instant::now();
                    }
                    Some(Ok(Message::Ping(p))) => {
                        last_activity = Instant::now();
                        if ws_tx.send(Message::Pong(p)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                        break;
                    }
                }
            }
        }
    }

    // Drop any unanswered input waiters cleanly so callers can fall back without hanging.
    drop(pending_inputs);
    let _ = ws_tx.close().await;
}

#[cfg(test)]
mod tests;
