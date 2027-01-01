//! Worker-side live terminal streaming over worker-initiated authenticated
//! WebSockets (`terminal.v1` Phase 2).
//!
//! When the control plane dispatches `RpcRequest::OpenTerminalStream`, the
//! worker acquires a refcounted `session.attach` + `rex.data.terminal.v1`
//! stream via `RexAdapter::terminal_stream` (API mode), signs a `GET` upgrade
//! request to `/worker/v1/terminal/{stream_id}` using the shared
//! `control::worker_api::sign_request` helper, and pumps VT output chunks and
//! fast-path PTY input frames until either side closes, the binding ends, or
//! Rex's stream exits. On drop/exit, `LiveTerminalStream::close` always
//! releases `session.attach`.
//!
//! In CLI mode (or when `Terminal::stream()` is unavailable), the worker
//! refuses `OpenTerminalStream` immediately with a typed `fallback: "poll"`
//! reply so the control plane switches to Phase 1 `format: "vt"` snapshots
//! with zero hang.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use super::Worker;
use super::rex::{LiveTerminalEvent, LiveTerminalStream};
use crate::control::terminal::{ControlWsMsg, MAX_WS_FRAME_BYTES, TERMINAL_CAPS_HEADER, TERMINAL_SIZE_HEADER, WorkerWsMsg};
use crate::execution::codes::ErrorCode;
use crate::execution::ids::{BindingId, CommandId, ControlId};
use crate::execution::wire::RpcReply;

/// Maximum concurrent outgoing terminal WebSocket streams per control plane.
pub const MAX_WORKER_STREAMS: usize = 8;
/// Maximum raw VT bytes placed in one Binary WebSocket frame (below 64 KiB cap).
pub const OUTPUT_CHUNK_BYTES: usize = 48 * 1024;
/// Maximum time allowed for the outbound WebSocket handshake to complete.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
/// Maximum time without any control-plane frame/ping before closing cleanly.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// How often the worker rechecks that the streamed binding is still live.
const LIVENESS_INTERVAL: Duration = Duration::from_secs(2);
/// Timeout on a single fast-path `write_terminal_input` call inside the WS loop.
const FAST_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Leaf-locked registry of active outgoing terminal WebSocket streams on this worker.
#[derive(Default)]
pub struct WorkerTerminalStreams {
    active: Mutex<HashMap<(ControlId, CommandId), watch::Sender<bool>>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct SlotGuard {
    worker: Worker,
    control: ControlId,
    stream_id: CommandId,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        lock(&self.worker.terminal_streams.active).remove(&(self.control, self.stream_id));
    }
}

impl WorkerTerminalStreams {
    fn try_reserve(&self, worker: &Worker, control: ControlId, stream_id: CommandId) -> Option<(watch::Receiver<bool>, SlotGuard)> {
        let mut map = lock(&self.active);
        let count = map.keys().filter(|(c, _)| *c == control).count();
        if count >= MAX_WORKER_STREAMS {
            return None;
        }
        let (tx, rx) = watch::channel(false);
        map.insert((control, stream_id), tx);
        Some((rx, SlotGuard { worker: worker.clone(), control, stream_id }))
    }

    /// Close all active terminal WebSocket streams for `control` (on leave or revoke).
    pub fn close_for_control(&self, control: ControlId) {
        let mut map = lock(&self.active);
        let victims: Vec<CommandId> = map.keys().filter(|(c, _)| *c == control).map(|(_, id)| *id).collect();
        for id in victims {
            if let Some(tx) = map.remove(&(control, id)) {
                let _ = tx.send(true);
            }
        }
    }

    #[cfg(test)]
    pub fn active_count(&self, control: ControlId) -> usize {
        lock(&self.active).keys().filter(|(c, _)| *c == control).count()
    }
}

/// Shared rustls TLS connector combining OS native roots and Mozilla WebPKI roots,
/// reusing any process-default `CryptoProvider` and otherwise falling back to
/// `aws_lc_rs::default_provider()` (with `prefer-post-quantum` for X25519MLKEM768)
/// so dual-provider builds never panic and remote terminal WebSockets negotiate PQ TLS.
pub(crate) fn ws_tls_connector() -> tokio_tungstenite::Connector {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    let cfg = CONFIG.get_or_init(|| {
        let mut roots = rustls::RootCertStore::empty();
        let native = rustls_native_certs::load_native_certs();
        for cert in native.certs {
            let _ = roots.add(cert);
        }
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let provider = rustls::crypto::CryptoProvider::get_default().cloned().unwrap_or_else(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()));
        let client = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("valid TLS protocol versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Arc::new(client)
    });
    tokio_tungstenite::Connector::Rustls(cfg.clone())
}

/// Convert an HTTP(S) control-plane endpoint into the matching `ws://` / `wss://` URL.
pub(crate) fn ws_url_for(endpoint: &str, path: &str) -> Result<String> {
    let base = endpoint.trim().trim_end_matches('/');
    if let Some(rest) = base.strip_prefix("https://") {
        Ok(format!("wss://{rest}{path}"))
    } else if let Some(rest) = base.strip_prefix("http://") {
        Ok(format!("ws://{rest}{path}"))
    } else {
        bail!("unsupported control-plane endpoint scheme for WebSocket: {endpoint}")
    }
}

fn fallback_reply(rpc_id: CommandId, reason: &'static str, msg: impl Into<String>) -> RpcReply {
    RpcReply { rpc_id, ok: false, payload: json!({ "fallback": "poll", "reason": reason }), error: Some(msg.into()), code: Some(ErrorCode::InvalidState) }
}

/// Handle `RpcRequest::OpenTerminalStream`: open Rex's live stream, connect the
/// signed WebSocket to `/worker/v1/terminal/{stream_id}`, and spawn the pump task.
pub async fn open_stream(w: &Worker, control: ControlId, rpc_id: CommandId, stream_id: CommandId, binding: BindingId, expires_ms: i64) -> RpcReply {
    let now_ms = crate::time::unix_ms();
    if now_ms > expires_ms {
        return RpcReply {
            rpc_id,
            ok: false,
            payload: json!({ "fallback": "poll", "reason": "expired" }),
            error: Some("Terminal stream request expired before the worker could open it.".into()),
            code: Some(ErrorCode::Unavailable),
        };
    }
    let Some((session, block)) = w.live_pane_any(control, binding) else {
        return RpcReply { rpc_id, ok: false, payload: json!({}), error: Some("That pane isn't open on this worker.".into()), code: Some(ErrorCode::NotFound) };
    };
    let pin = match w.pins() {
        Ok(pins) => pins.into_iter().find(|p| p.control == control && p.stopped.is_none()),
        Err(_) => None,
    };
    let Some(pin) = pin else {
        return fallback_reply(rpc_id, "no_remote_pin", "No active remote control-plane pin for live terminal streaming.");
    };
    let Some((close_rx, slot_guard)) = w.terminal_streams.try_reserve(w, control, stream_id) else {
        return RpcReply {
            rpc_id,
            ok: false,
            payload: json!({ "fallback": "poll", "reason": "stream_limit" }),
            error: Some("Too many live terminal streams are open on this worker right now.".into()),
            code: Some(ErrorCode::AdmissionPressure),
        };
    };

    // Acquire refcounted `session.attach` + `rex.data.terminal.v1` stream (API mode only).
    let live_stream = match w.rex.terminal_stream(&session, &block).await {
        Ok(Some(stream)) => stream,
        Ok(None) => {
            return fallback_reply(rpc_id, "cli_mode", "Worker Rex backend is in CLI mode; using VT snapshot polling.");
        }
        Err(e) => {
            say!("worker: live terminal stream for {block} unavailable ({e:#}); falling back to VT snapshots");
            return fallback_reply(rpc_id, "stream_unavailable", format!("Rex live terminal stream unavailable: {e:#}"));
        }
    };

    let path = format!("/worker/v1/terminal/{stream_id}");
    let ws_url = match ws_url_for(&pin.endpoint, &path) {
        Ok(u) => u,
        Err(e) => {
            let _ = live_stream.close().await;
            return fallback_reply(rpc_id, "bad_endpoint", format!("{e:#}"));
        }
    };

    let mut req = match ws_url.into_client_request().context("building WebSocket request") {
        Ok(r) => r,
        Err(e) => {
            let _ = live_stream.close().await;
            return fallback_reply(rpc_id, "bad_request", format!("{e:#}"));
        }
    };

    // Query initial authoritative PTY size before opening WS so the browser sizes
    // its WASM grid before painting frame 0 (ignored by older hubs).
    let initial_size = live_stream.size().await.ok();

    // Authenticate the upgrade request (signed headers for host workers, `Bearer whsbx1.` for sandboxes).
    let auth = match w.auth_headers(&pin, "GET", &path, &[]).await {
        Ok(h) => h,
        Err(e) => {
            let _ = live_stream.close().await;
            return fallback_reply(rpc_id, "auth_failed", format!("Terminal WebSocket auth failed: {e:#}"));
        }
    };
    for (k, v) in auth {
        if let (Ok(name), Ok(val)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(&v)) {
            req.headers_mut().insert(name, val);
        }
    }
    req.headers_mut().insert(HeaderName::from_static(TERMINAL_CAPS_HEADER), HeaderValue::from_static("resize"));
    if let Some((cols, rows)) = initial_size
        && let Ok(val) = HeaderValue::from_str(&format!("{cols}x{rows}"))
    {
        req.headers_mut().insert(HeaderName::from_static(TERMINAL_SIZE_HEADER), val);
    }

    let mut ws_cfg = WebSocketConfig::default();
    ws_cfg.max_frame_size = Some(MAX_WS_FRAME_BYTES);
    ws_cfg.max_message_size = Some(MAX_WS_FRAME_BYTES);

    let remaining_ms = (expires_ms - crate::time::unix_ms()).clamp(250, CONNECT_TIMEOUT.as_millis() as i64) as u64;
    let connect_wait = Duration::from_millis(remaining_ms);
    let env_relay = crate::crypto::control_relay();
    let relay = w.sandbox_relay().or(env_relay.as_deref()).map(str::to_string);
    let connect_fut = async move {
        if let Some(relay_hp) = relay {
            let addr = crate::crypto::resolve_socket_addr(&relay_hp).await.map_err(|e| anyhow::anyhow!("{e:#}"))?;
            let tcp = tokio::net::TcpStream::connect(addr).await.with_context(|| format!("connecting terminal relay {relay_hp}"))?;
            let (ws, _resp) = tokio_tungstenite::client_async_tls_with_config(req, tcp, Some(ws_cfg), Some(ws_tls_connector())).await.map_err(|e| anyhow::anyhow!("{e}"))?;
            Ok::<ClientWs, anyhow::Error>(ws)
        } else {
            let (ws, _resp) = tokio_tungstenite::connect_async_tls_with_config(req, Some(ws_cfg), false, Some(ws_tls_connector())).await.map_err(|e| anyhow::anyhow!("{e}"))?;
            Ok::<ClientWs, anyhow::Error>(ws)
        }
    };
    let ws_stream = match tokio::time::timeout(connect_wait, connect_fut).await {
        Ok(Ok(ws)) => ws,
        Ok(Err(e)) => {
            say!("worker: terminal WebSocket {stream_id} connect failed: {e:#}");
            let _ = live_stream.close().await;
            return fallback_reply(rpc_id, "ws_connect_failed", format!("WebSocket connect failed: {e:#}"));
        }
        Err(_) => {
            say!("worker: terminal WebSocket {stream_id} connect timed out");
            let _ = live_stream.close().await;
            return fallback_reply(rpc_id, "ws_connect_timeout", "WebSocket connect timed out.");
        }
    };

    let worker = w.clone();
    tokio::spawn(async move {
        drive_worker_ws(worker, control, stream_id, binding, session, block, live_stream, ws_stream, close_rx, slot_guard).await;
    });

    RpcReply { rpc_id, ok: true, payload: json!({ "streaming": true, "stream_id": stream_id }), error: None, code: None }
}

type ClientWs = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

#[allow(clippy::too_many_arguments)]
async fn drive_worker_ws(
    w: Worker,
    control: ControlId,
    stream_id: CommandId,
    binding: BindingId,
    _session: String,
    block: String,
    mut live_stream: LiveTerminalStream,
    ws_stream: ClientWs,
    mut close_rx: watch::Receiver<bool>,
    _slot_guard: SlotGuard,
) {
    let (mut ws_tx, mut ws_rx) = ws_stream.split();
    let mut liveness = tokio::time::interval(LIVENESS_INTERVAL);
    liveness.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    liveness.tick().await;
    let mut last_activity = Instant::now();

    loop {
        tokio::select! {
            changed = close_rx.changed() => {
                if changed.is_err() || *close_rx.borrow() {
                    let _ = ws_tx.send(Message::Close(None)).await;
                    break;
                }
            }
            _ = liveness.tick() => {
                if w.live_pane_any(control, binding).is_none() {
                    if let Ok(txt) = serde_json::to_string(&WorkerWsMsg::End { reason: Some("binding_ended".into()) }) {
                        let _ = ws_tx.send(Message::Text(txt.into())).await;
                    }
                    let _ = ws_tx.send(Message::Close(None)).await;
                    break;
                }
                if last_activity.elapsed() >= IDLE_TIMEOUT {
                    say!("worker: terminal WebSocket {stream_id} idle timeout; closing");
                    let _ = ws_tx.send(Message::Close(None)).await;
                    break;
                }
            }
            chunk = live_stream.next_vt_chunk() => {
                match chunk {
                    Ok(Some(LiveTerminalEvent::Output(bytes) | LiveTerminalEvent::Replace(bytes))) => {
                        let mut failed = false;
                        for slice in bytes.chunks(OUTPUT_CHUNK_BYTES) {
                            if ws_tx.send(Message::Binary(slice.to_vec().into())).await.is_err() {
                                failed = true;
                                break;
                            }
                        }
                        if failed {
                            break;
                        }
                    }
                    Ok(Some(LiveTerminalEvent::Resize(r))) => {
                        let msg = WorkerWsMsg::Resize { cols: r.cols, rows: r.rows };
                        if let Ok(txt) = serde_json::to_string(&msg)
                            && ws_tx.send(Message::Text(txt.into())).await.is_err()
                        {
                            break;
                        }
                    }
                    Ok(Some(LiveTerminalEvent::Theme(t))) => {
                        let msg = WorkerWsMsg::Theme { fg: t.foreground, bg: t.background, cursor: t.cursor, palette: t.palette, scheme: t.scheme };
                        if let Ok(txt) = serde_json::to_string(&msg)
                            && ws_tx.send(Message::Text(txt.into())).await.is_err()
                        {
                            break;
                        }
                    }
                    Ok(Some(LiveTerminalEvent::ChildExited { exit_code })) => {
                        let msg = WorkerWsMsg::Exit { code: exit_code };
                        if let Ok(txt) = serde_json::to_string(&msg)
                            && ws_tx.send(Message::Text(txt.into())).await.is_err()
                        {
                            break;
                        }
                    }
                    Ok(None) => {
                        if let Ok(txt) = serde_json::to_string(&WorkerWsMsg::End { reason: None }) {
                            let _ = ws_tx.send(Message::Text(txt.into())).await;
                        }
                        let _ = ws_tx.send(Message::Close(None)).await;
                        break;
                    }
                    Err(e) => {
                        say!("worker: Rex terminal stream for {block} ended with error: {e}");
                        if let Ok(txt) = serde_json::to_string(&WorkerWsMsg::End { reason: Some(e.to_string()) }) {
                            let _ = ws_tx.send(Message::Text(txt.into())).await;
                        }
                        let _ = ws_tx.send(Message::Close(None)).await;
                        break;
                    }
                }
            }
            incoming = ws_rx.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        last_activity = Instant::now();
                        let Ok(cmd) = serde_json::from_str::<ControlWsMsg>(&text) else {
                            let _ = ws_tx.send(Message::Close(None)).await;
                            break;
                        };
                        match cmd {
                            ControlWsMsg::Input { seq, data } => {
                                let res = if data.is_empty() {
                                    Err(anyhow::anyhow!("empty terminal input"))
                                } else if data.len() > crate::server::MAX_TERMINAL_INPUT {
                                    Err(anyhow::anyhow!("terminal input chunk is too large"))
                                } else {
                                    match tokio::time::timeout(FAST_WRITE_TIMEOUT, live_stream.write(&data)).await {
                                        Ok(Ok(_)) => Ok(()),
                                        Ok(Err(e)) => Err(e),
                                        Err(_) => Err(anyhow::anyhow!("writing to Rex pane timed out")),
                                    }
                                };
                                let ack = match res {
                                    Ok(()) => WorkerWsMsg::InputAck { seq, ok: true, error: None },
                                    Err(e) => WorkerWsMsg::InputAck { seq, ok: false, error: Some(format!("{e:#}")) },
                                };
                                if let Ok(txt) = serde_json::to_string(&ack)
                                    && ws_tx.send(Message::Text(txt.into())).await.is_err()
                                {
                                    break;
                                }
                            }
                            ControlWsMsg::Resize { cols, rows } => {
                                if let Err(e) = tokio::time::timeout(FAST_WRITE_TIMEOUT, live_stream.fit_resize(cols, rows)).await {
                                    say!("worker: live terminal fit_resize timed out for {block}: {e}");
                                } else {
                                    // Best-effort: Rex pushes a Resize chunk back on the stream when applied.
                                }
                            }
                            ControlWsMsg::Disown => {
                                let _ = tokio::time::timeout(FAST_WRITE_TIMEOUT, live_stream.disown()).await;
                            }
                            ControlWsMsg::Close => {
                                let _ = ws_tx.send(Message::Close(None)).await;
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Ping(p))) => {
                        last_activity = Instant::now();
                        if ws_tx.send(Message::Pong(p)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {
                        last_activity = Instant::now();
                    }
                    Some(Ok(Message::Binary(_))) => {
                        last_activity = Instant::now();
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                        break;
                    }
                    Some(Ok(Message::Frame(_))) => {}
                }
            }
        }
    }

    let _ = ws_tx.close().await;
    // Always release refcounted `session.attach` before finishing.
    let _ = live_stream.close().await;
}
