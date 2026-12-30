//! Unit and end-to-end integration tests for S-167 interactive remote Ghostty
//! terminals (Phase 1 RPCs + ANSI VT snapshots, Phase 2 worker-initiated
//! WebSockets + fast-path input, CLI fallback, older-worker degradation,
//! slow-consumer backpressure, auth/ownership security, and cleanup).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use base64::Engine as _;
use rusqlite::params;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};

use super::*;
use crate::control::enroll;
use crate::control::store as cs;
use crate::control::worker_api::{self, sign_request};
use crate::execution::ids::{BindingId, CommandId, ControlId};
use crate::execution::wire::{AdoptPane, INTERACTIVE_FEATURE, RpcRequest, TERMINAL_FEATURE};
use crate::execution::worker::{Grant, TrustClass};
use crate::hub::{Shared, TestDir, Who};
use crate::worker::observe::{Observe, PaneView, Seen};
use crate::worker::rex::mock::MockRex;
use crate::worker::rex::{RexAdapter, RexSetting};
use crate::worker::{Settings, Worker};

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

fn make_pane(session: &str, block: &str) -> PaneView {
    PaneView {
        block: block.into(),
        session: session.into(),
        session_label: "work".into(),
        window: Some("window:1".into()),
        label: "pane".into(),
        process: Some("claude".into()),
        pid: Some(4242),
        cwd: Some("/tmp".into()),
        current: true,
        records: vec![crate::mirror::Record {
            id: "r1".into(),
            state: "idle".into(),
            kind: None,
            app: Some("claude-code".into()),
            effective_app: Some("claude-code".into()),
            title: None,
            msg: None,
            updated_at: Some("2026-12-29T12:00:00.000Z".into()),
            owner: None,
        }],
    }
}

struct LiveEnv {
    _dir: TestDir,
    shared: Shared,
    addr: std::net::SocketAddr,
    worker: Worker,
    pin: crate::worker::remote::Pin,
    docket: String,
    binding: BindingId,
    server_task: tokio::task::JoinHandle<()>,
    link_task: tokio::task::JoinHandle<()>,
}

impl Drop for LiveEnv {
    fn drop(&mut self) {
        self.link_task.abort();
        self.server_task.abort();
    }
}

async fn setup_live_env(tag: &str, rex: RexAdapter) -> LiveEnv {
    let dir = TestDir(std::env::temp_dir().join(format!("wh-s167-{tag}-{}", cs::new_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();

    let mut core = crate::hub::test_core();
    let docket = core.open(&Who::Owner, "Remote Ghostty", json!({ "protocol": "agent" })).unwrap();
    let shared = Shared::new(core);
    let invite = enroll::invite(&shared, enroll::InviteRequest { label: "mbp".into(), kind: enroll::EnrollKind::Host, grant: None, ttl_s: None, rotate: false }).unwrap();

    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let app = crate::server::router(shared.clone());
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(tcp, app).await;
    });

    let obs = Arc::new(StaticObserve(Mutex::new(vec![make_pane("session:remote-1", "block:remote-1")])));
    let settings = Settings::new(PathBuf::from("/usr/bin/true"), dir.0.join("w.sock"));
    let worker = Worker::open(&dir.0.join("worker"), settings, obs, rex).unwrap();
    let endpoint = format!("http://{addr}");
    let pin = worker.enroll(&endpoint, &invite.code, Some("mbp"), None).await.expect("worker enroll");
    worker.set_grant(
        pin.control,
        pin.enrollment,
        Grant {
            revision: 1,
            projects: Default::default(),
            roles: Default::default(),
            pools: Default::default(),
            max_slots: 0,
            trust: TrustClass::Owner,
            labels: Default::default(),
        },
    );
    worker.set_booted();
    let link_task = tokio::spawn(crate::worker::remote::link_loop(worker.clone(), pin.clone()));

    // Wait until the worker completes Register and negotiates `terminal.v1`.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if shared.lock().workers.registered(pin.worker) {
            break;
        }
        assert!(Instant::now() < deadline, "worker did not register in time");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Bind `block:remote-1` onto `docket` as an active adopted remote pane on `pin.worker`.
    let binding = BindingId(cs::new_id());
    worker.adopt_pane(pin.control, &AdoptPane { block: "block:remote-1".into(), docket: docket.clone(), binding, generation: 1 }).unwrap();
    {
        let core = shared.lock();
        let at = crate::time::now_ms();
        core.store
            .conn()
            .execute(
                "INSERT INTO exec_adopted_panes (binding_id, worker_id, block, generation, docket, app, label, created_at)
                 VALUES (?1, ?2, 'block:remote-1', 1, ?3, 'claude-code', 'remote-pane', ?4)",
                params![binding.hex(), pin.worker.hex(), docket, at],
            )
            .unwrap();
    }

    LiveEnv { _dir: dir, shared, addr, worker, pin, docket, binding, server_task, link_task }
}

async fn http_json(addr: std::net::SocketAddr, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let client = reqwest::Client::new();
    let mut rb = client.request(method.parse().unwrap(), format!("http://{addr}{path}")).header("x-wheelhouse", "1");
    if let Some(b) = body {
        rb = rb.json(&b);
    }
    let res = rb.send().await.expect("http request");
    let status = StatusCode::from_u16(res.status().as_u16()).unwrap();
    let bytes = res.bytes().await.unwrap();
    let v = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&bytes).into_owned() }));
    (status, v)
}

/// Read SSE `event:` / `data:` pairs from a reqwest streaming response.
struct SseReader {
    res: reqwest::Response,
    buf: String,
}

impl SseReader {
    async fn connect(addr: std::net::SocketAddr, path: &str) -> (StatusCode, Self) {
        let client = reqwest::Client::new();
        let res = client.get(format!("http://{addr}{path}")).send().await.expect("sse connect");
        let status = StatusCode::from_u16(res.status().as_u16()).unwrap();
        (status, SseReader { res, buf: String::new() })
    }

    async fn next_event(&mut self, wait: Duration) -> Option<(String, Value)> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            if let Some(idx) = self.buf.find("\n\n") {
                let block = self.buf[..idx].to_string();
                self.buf.drain(..idx + 2);
                let mut ev_name = String::new();
                let mut data_lines = Vec::new();
                for line in block.lines() {
                    if let Some(v) = line.strip_prefix("event:") {
                        ev_name = v.trim().to_string();
                    } else if let Some(v) = line.strip_prefix("data:") {
                        data_lines.push(v.trim_start());
                    }
                }
                if !ev_name.is_empty() {
                    let raw = data_lines.join("\n");
                    let val: Value = serde_json::from_str(&raw).unwrap_or_else(|_| Value::String(raw));
                    return Some((ev_name, val));
                }
                continue;
            }
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                return None;
            }
            match tokio::time::timeout(rem, self.res.chunk()).await {
                Ok(Ok(Some(chunk))) => {
                    self.buf.push_str(&String::from_utf8_lossy(&chunk).replace("\r\n", "\n"));
                }
                _ => return None,
            }
        }
    }
}

#[test]
fn wire_rpc_request_serialization_and_feature_requirements() {
    let bid = BindingId(cs::new_id());
    let sid = CommandId(cs::new_id());

    // CaptureScreen with format: None omits "format" so older workers see identical JSON.
    let plain = RpcRequest::CaptureScreen { binding: bid, lines: 100, format: None };
    let v = serde_json::to_value(&plain).unwrap();
    assert_eq!(v["op"], "capture_screen");
    assert!(v.get("format").is_none(), "format: None must be omitted on wire: {v}");
    assert_eq!(plain.required_feature(), INTERACTIVE_FEATURE);

    // CaptureScreen with format: Some("vt") serializes format and requires terminal.v1.
    let vt = RpcRequest::CaptureScreen { binding: bid, lines: 100, format: Some("vt".into()) };
    let v_vt = serde_json::to_value(&vt).unwrap();
    assert_eq!(v_vt["format"], "vt");
    assert_eq!(vt.required_feature(), TERMINAL_FEATURE);
    let round: RpcRequest = serde_json::from_value(v_vt).unwrap();
    assert!(matches!(round, RpcRequest::CaptureScreen { format: Some(ref f), .. } if f == "vt"));

    // TerminalWrite, SendKeys, OpenTerminalStream all require terminal.v1.
    let tw = RpcRequest::TerminalWrite { binding: bid, data: "ls\r".into() };
    assert_eq!(tw.required_feature(), TERMINAL_FEATURE);
    let sk = RpcRequest::SendKeys { binding: bid, keys: vec!["escape".into()] };
    assert_eq!(sk.required_feature(), TERMINAL_FEATURE);
    let open = RpcRequest::OpenTerminalStream { stream_id: sid, binding: bid, expires_ms: 123456 };
    assert_eq!(open.required_feature(), TERMINAL_FEATURE);
    let round_open: RpcRequest = serde_json::from_str(&serde_json::to_string(&open).unwrap()).unwrap();
    assert!(matches!(round_open, RpcRequest::OpenTerminalStream { stream_id, binding, expires_ms } if stream_id == sid && binding == bid && expires_ms == 123456));

    // worker_api::is_route accepts valid CommandId stream IDs and rejects invalid ones.
    assert!(worker_api::is_route(&format!("/worker/v1/terminal/{sid}")));
    assert!(!worker_api::is_route("/worker/v1/terminal/not-a-valid-id"));
    assert!(!worker_api::is_route(&format!("/worker/v1/terminal/{sid}/extra")));
    assert!(!worker_api::is_route("/worker/v1/terminal/"));

    // ws_url_for converts http(s) endpoints accurately.
    assert_eq!(crate::worker::terminal::ws_url_for("https://studio.ts.net:7500/", "/worker/v1/terminal/abc").unwrap(), "wss://studio.ts.net:7500/worker/v1/terminal/abc");
    assert_eq!(crate::worker::terminal::ws_url_for("http://127.0.0.1:7500", "/worker/v1/terminal/abc").unwrap(), "ws://127.0.0.1:7500/worker/v1/terminal/abc");
    assert!(crate::worker::terminal::ws_url_for("ftp://example.com", "/x").is_err());

    // screen_vt preserves ANSI escapes and truncates cleanly at newline boundary.
    let colored = "\x1b[32mhello\x1b[0m\n\x1b[1;34mworld\x1b[0m";
    assert_eq!(crate::runtime::screen_vt(colored), colored);
    let big = format!("{}\n\x1b[32mkeep me\x1b[0m", "x".repeat(crate::runtime::MAX_SCREEN + 128));
    let trimmed = crate::runtime::screen_vt(&big);
    assert!(trimmed.len() <= crate::runtime::MAX_SCREEN);
    assert_eq!(trimmed, "\x1b[32mkeep me\x1b[0m");

    // ws_tls_connector builds with aws_lc_rs + prefer-post-quantum (X25519MLKEM768) without panicking.
    let tokio_tungstenite::Connector::Rustls(tls_cfg) = crate::worker::terminal::ws_tls_connector() else {
        panic!("expected rustls connector");
    };
    assert!(
        tls_cfg.crypto_provider().kx_groups.iter().any(|g| format!("{:?}", g.name()).contains("X25519MLKEM768")),
        "remote terminal WebSocket TLS connector must prefer X25519MLKEM768 PQ key exchange: {:?}",
        tls_cfg.crypto_provider().kx_groups.iter().map(|g| g.name()).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn s167_phase1_and_phase2_api_mode_live_stream_fast_input_concurrent_viewers_and_cleanup() {
    let mock = MockRex::start(json!({
        "host_id": "mbp-host",
        "instance_id": "mbp-boot-1",
        "sessions": [{
            "session_id": "session:remote-1",
            "label": "work",
            "windows": [{
                "window_id": "window:1",
                "label": "pane",
                "blocks": [{
                    "block_id": "block:remote-1",
                    "label": "pane",
                    "cwd": "/tmp",
                    "process": "claude",
                    "pid": 4242,
                    "screen": "\x1b[32mPLAIN_COLOR\x1b[0m ok",
                    "screen_vt": "\x1b[1;32mANSI_OK\x1b[0m\nline2",
                    "stream_init": "\x1b[36mHELLO_LIVE\x1b[0m\r\n",
                    "records": [{ "id": "r1", "state": "idle", "app": "claude-code", "updated_at": "2026-12-29T12:00:00.000Z" }]
                }]
            }]
        }]
    }))
    .await;

    let rex = RexAdapter::with_endpoint(RexSetting::Api, mock.server.endpoint());
    let env = setup_live_env("api-live", rex).await;

    // 1. Control plane & worker negotiated terminal.v1, and active_remotes reports terminal_interactive=true.
    let (st, state_json) = http_json(env.addr, "GET", "/api/state", None).await;
    assert_eq!(st, StatusCode::OK);
    let d_row = state_json["dockets"].as_array().unwrap().iter().find(|d| d["id"] == env.docket).expect("docket in /api/state");
    assert_eq!(d_row["remote_live"]["binding"], env.binding.hex());
    assert_eq!(d_row["remote_live"]["terminal_interactive"], true, "terminal.v1 worker must expose terminal_interactive=true");

    // 2. Phase 1: CaptureScreen format="vt" preserves ANSI; default format="text" strips ANSI.
    let (st, vt_resp) = http_json(env.addr, "GET", &format!("/api/v1/bindings/{}/screen?lines=100&format=vt", env.binding), None).await;
    assert_eq!(st, StatusCode::OK, "{vt_resp}");
    assert_eq!(vt_resp["format"], "vt");
    assert!(vt_resp["text"].as_str().unwrap().contains("\x1b[1;32mANSI_OK\x1b[0m"), "VT capture must keep ANSI escapes: {vt_resp}");

    let (st, txt_resp) = http_json(env.addr, "GET", &format!("/api/dockets/{}/screen?lines=100", env.docket), None).await;
    assert_eq!(st, StatusCode::OK, "{txt_resp}");
    assert!(!txt_resp["text"].as_str().unwrap().contains('\x1b'), "plain capture must strip ANSI escapes: {txt_resp}");
    assert!(txt_resp["text"].as_str().unwrap().contains("PLAIN_COLOR ok"));

    // 3. Phase 1: POST /terminal/input (RPC fallback when no WS open) + POST /keys.
    let (st, r) = http_json(env.addr, "POST", &format!("/api/dockets/{}/terminal/input", env.docket), Some(json!({ "data": "echo phase1\r" }))).await;
    assert_eq!(st, StatusCode::OK, "{r}");
    assert!(r.get("via").is_none(), "no WS open yet -> Phase 1 RPC path: {r}");
    let written = mock.read()["written"].as_array().cloned().unwrap_or_default();
    assert_eq!(written.len(), 1);
    assert_eq!(written[0]["data"], "echo phase1\r");

    let (st, r) = http_json(env.addr, "POST", &format!("/api/dockets/{}/keys", env.docket), Some(json!({ "keys": ["escape", "shift+tab", "ctrl+c", "y"] }))).await;
    assert_eq!(st, StatusCode::OK, "{r}");
    let keys = mock.read()["keys"].as_array().cloned().unwrap_or_default();
    // Each key emits press + release = 8 key events.
    assert_eq!(keys.len(), 8, "4 keys -> 8 press+release events: {keys:?}");

    // Bad key still refused 400.
    let (st, _) = http_json(env.addr, "POST", &format!("/api/dockets/{}/keys", env.docket), Some(json!({ "keys": ["rm -rf /"] }))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // 4. Phase 2: Open live SSE stream -> worker opens signed WS + session.attach -> mode: "live"!
    let (st, mut sse1) = SseReader::connect(env.addr, &format!("/api/dockets/{}/terminal/stream", env.docket)).await;
    assert_eq!(st, StatusCode::OK);
    let (ev, data) = sse1.next_event(Duration::from_secs(5)).await.expect("hello event");
    assert_eq!(ev, "hello");
    assert_eq!(data["mode"], "live", "API-mode remote worker must negotiate live WS stream: {data}");

    let mock_stream1 = mock.next_terminal_stream().await;
    assert!(mock.attached_sessions().contains("session:remote-1"), "session.attach must be active on remote worker");
    assert_eq!(env.shared.lock().terminal_streams.active_count(env.pin.worker), 1);
    assert_eq!(env.worker.terminal_streams.active_count(env.pin.control), 1);

    // Initial output chunk arrives over WS -> SSE `data`.
    let (ev, data) = sse1.next_event(Duration::from_secs(3)).await.expect("init output event");
    assert_eq!(ev, "data");
    let decoded = base64::engine::general_purpose::STANDARD.decode(data["b64"].as_str().unwrap()).unwrap();
    assert_eq!(String::from_utf8_lossy(&decoded), "\x1b[36mHELLO_LIVE\x1b[0m\r\n");

    // Push an oversized >64 KiB output burst (72 KiB) -> worker chunks <= 48 KiB on WS -> SSE delivers every byte!
    let big_payload: Vec<u8> = (0..72 * 1024).map(|i| b'A' + (i % 26) as u8).collect();
    mock_stream1.push(&big_payload);
    let mut got_big = Vec::new();
    while got_big.len() < big_payload.len() {
        let (ev, data) = sse1.next_event(Duration::from_secs(3)).await.expect("chunked output event");
        assert_eq!(ev, "data");
        got_big.extend(base64::engine::general_purpose::STANDARD.decode(data["b64"].as_str().unwrap()).unwrap());
    }
    assert_eq!(got_big, big_payload, "oversized >64 KiB output chunk must survive WS chunking losslessly");

    // Push Resize, Theme, and ChildExited frames -> SSE receives exact events.
    mock_stream1.push_rex_message(json!({ "type": "resize", "cols": 132, "rows": 44 }));
    let (ev, data) = sse1.next_event(Duration::from_secs(3)).await.expect("resize event");
    assert_eq!(ev, "resize");
    assert_eq!((data["cols"].as_u64(), data["rows"].as_u64()), (Some(132), Some(44)));

    mock_stream1.push_rex_message(json!({ "type": "theme", "foreground": "#eeeeee", "background": "#111111", "cursor": "#ff8800", "palette": ["0=000000"], "scheme": "dark" }));
    let (ev, data) = sse1.next_event(Duration::from_secs(3)).await.expect("theme event");
    assert_eq!(ev, "theme");
    assert_eq!(data["fg"], "#eeeeee");
    assert_eq!(data["bg"], "#111111");

    // 5. Phase 2 Fast-Path Input Forwarding: POST /terminal/input travels directly down the open WS!
    let (st, fast_resp) = http_json(env.addr, "POST", &format!("/api/dockets/{}/terminal/input", env.docket), Some(json!({ "data": "\x1b[Zfast-ws\r" }))).await;
    assert_eq!(st, StatusCode::OK, "{fast_resp}");
    assert_eq!(fast_resp["via"], "ws", "open live stream must take fast-path WS input: {fast_resp}");
    let written = mock.read()["written"].as_array().cloned().unwrap_or_default();
    assert_eq!(written.last().unwrap()["data"], "\x1b[Zfast-ws\r");

    // 6. Second concurrent browser viewer on the same remote block ALSO negotiates mode: "live"!
    let (st, mut sse2) = SseReader::connect(env.addr, &format!("/api/dockets/{}/terminal/stream", env.docket)).await;
    assert_eq!(st, StatusCode::OK);
    let (ev2, data2) = sse2.next_event(Duration::from_secs(5)).await.expect("viewer 2 hello");
    assert_eq!((ev2.as_str(), data2["mode"].as_str()), ("hello", Some("live")));
    let mock_stream2 = mock.next_terminal_stream().await;
    assert_eq!(env.shared.lock().terminal_streams.active_count(env.pin.worker), 2);
    assert_eq!(env.worker.terminal_streams.active_count(env.pin.control), 2);

    // Push ChildExited on stream1 and close stream1; stream2 stays alive.
    mock_stream1.push_rex_message(json!({ "type": "child_exited", "exit_code": 0 }));
    let (ev, data) = sse1.next_event(Duration::from_secs(3)).await.expect("exit event");
    assert_eq!(ev, "exit");
    assert_eq!(data["code"], 0);
    drop(sse1);
    drop(mock_stream1);

    // Wait briefly for stream1 teardown; stream2 remains active and session stays attached.
    let wait_until = Instant::now() + Duration::from_secs(3);
    while env.shared.lock().terminal_streams.active_count(env.pin.worker) > 1 && Instant::now() < wait_until {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(env.shared.lock().terminal_streams.active_count(env.pin.worker), 1);
    assert!(mock.attached_sessions().contains("session:remote-1"));

    // Close viewer 2 -> BOTH sides clean up and session.detach fires!
    drop(sse2);
    drop(mock_stream2);
    let wait_until = Instant::now() + Duration::from_secs(3);
    while (env.shared.lock().terminal_streams.active_count(env.pin.worker) > 0
        || env.worker.terminal_streams.active_count(env.pin.control) > 0
        || !mock.attached_sessions().is_empty())
        && Instant::now() < wait_until
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(env.shared.lock().terminal_streams.active_count(env.pin.worker), 0, "control-plane active WS count must return to 0");
    assert_eq!(env.worker.terminal_streams.active_count(env.pin.control), 0, "worker active WS count must return to 0");
    assert!(mock.attached_sessions().is_empty(), "session.detach must fire after last viewer closes");

    // 7. Resize invariant: remote PTY was NEVER resized by the control plane or browser.
    assert!(mock.calls("com.superlogical.terminal.resize").is_empty(), "remote PTY must never be resized");
    assert!(mock.calls("block.resize").is_empty(), "remote PTY must never be resized");

    // 8. After stream closes, POST /terminal/input transparently falls back to Phase 1 RPC!
    let (st, r) = http_json(env.addr, "POST", &format!("/api/dockets/{}/terminal/input", env.docket), Some(json!({ "data": "after-close\r" }))).await;
    assert_eq!(st, StatusCode::OK, "{r}");
    assert!(r.get("via").is_none(), "after WS close, input must fall back cleanly to Phase 1 RPC: {r}");
    assert_eq!(mock.read()["written"].as_array().unwrap().last().unwrap()["data"], "after-close\r");
}

#[tokio::test]
async fn s167_cli_mode_fallback_and_older_worker_degradation() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let dir = TestDir(std::env::temp_dir().join(format!("wh-s167-cli-{}", cs::new_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let world_path = dir.0.join("world.json");
    std::fs::write(
        &world_path,
        json!({
            "host_id": "cli-host",
            "instance_id": "cli-boot-1",
            "sessions": [{
                "session_id": "session:remote-1",
                "label": "work",
                "windows": [{
                    "window_id": "window:1",
                    "label": "pane",
                    "blocks": [{
                        "block_id": "block:remote-1",
                        "label": "pane",
                        "cwd": "/tmp",
                        "process": "claude",
                        "pid": 4242,
                        "screen": "plain text screen",
                        "screen_vt": "\x1b[35mCLI_COLOR_VT\x1b[0m\nready",
                        "records": [{ "id": "r1", "state": "idle", "app": "claude-code", "updated_at": "2026-12-29T12:00:00.000Z" }]
                    }]
                }]
            }],
            "keys": [],
            "pasted": []
        })
        .to_string(),
    )
    .unwrap();
    let fake_rex = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/fake-rex");
    let _g = crate::settings::EnvGuard::set(&[("WH_REX", Some(fake_rex.as_path())), ("WH_WORLD", Some(world_path.as_path()))]);

    let rex = RexAdapter::open(RexSetting::Cli);
    let env = setup_live_env("cli-fallback", rex).await;

    // 1. CLI-mode worker refuses OpenTerminalStream immediately -> SSE switches to mode: "poll" with ANSI VT colors!
    let t0 = Instant::now();
    let (st, mut sse) = SseReader::connect(env.addr, &format!("/api/dockets/{}/terminal/stream", env.docket)).await;
    assert_eq!(st, StatusCode::OK);
    let (ev, data) = sse.next_event(Duration::from_secs(3)).await.expect("hello event");
    assert_eq!(ev, "hello");
    assert_eq!(data["mode"], "poll", "CLI-mode worker must fall back immediately to mode: poll: {data}");
    assert!(t0.elapsed() < Duration::from_secs(2), "CLI fallback must not hang on OPEN_TIMEOUT ({:?})", t0.elapsed());

    let (ev, data) = sse.next_event(Duration::from_secs(3)).await.expect("poll VT snapshot");
    assert_eq!(ev, "data");
    assert_eq!(data["replace"], true);
    let decoded = base64::engine::general_purpose::STANDARD.decode(data["b64"].as_str().unwrap()).unwrap();
    let frame = String::from_utf8_lossy(&decoded);
    assert!(frame.contains("\x1b[35mCLI_COLOR_VT\x1b[0m"), "CLI poll stream must preserve ANSI VT colors: {frame:?}");
    drop(sse);

    // 2. CLI-mode input translates control keys -> rex send-key and bracketed paste/text -> rex paste.
    let (st, r) = http_json(env.addr, "POST", &format!("/api/dockets/{}/terminal/input", env.docket), Some(json!({ "data": "\x1b[Z" }))).await;
    assert_eq!(st, StatusCode::OK, "{r}");
    let (st, r) = http_json(env.addr, "POST", &format!("/api/dockets/{}/terminal/input", env.docket), Some(json!({ "data": "\x1b[200~hello cli\x1b[201~" }))).await;
    assert_eq!(st, StatusCode::OK, "{r}");
    let (st, r) = http_json(env.addr, "POST", &format!("/api/dockets/{}/keys", env.docket), Some(json!({ "keys": ["ctrl+c", "escape"] }))).await;
    assert_eq!(st, StatusCode::OK, "{r}");

    let world: Value = serde_json::from_str(&std::fs::read_to_string(&world_path).unwrap()).unwrap();
    let keys = world["keys"].as_array().unwrap();
    assert!(keys.iter().any(|k| k["keys"] == json!(["shift+tab"])), "Shift+Tab translated to send-key: {keys:?}");
    assert!(keys.iter().any(|k| k["keys"] == json!(["ctrl+c", "escape"])), "SendKeys sent ctrl+c + escape: {keys:?}");
    let pasted = world["pasted"].as_array().unwrap();
    assert!(pasted.iter().any(|p| p["text"] == "hello cli"), "Bracketed paste unwrapped cleanly: {pasted:?}");

    // 3. Older worker without `terminal.v1` (only `interactive.v1`):
    //    - terminal_interactive is false in /api/state
    //    - /terminal/input and /keys return 422 with clear upgrade message
    //    - /terminal/stream degrades cleanly to plain text poll without sending format="vt"
    {
        let core = env.shared.lock();
        core.store.conn().execute("UPDATE exec_workers SET features = ?2 WHERE worker_id = ?1", params![env.pin.worker.hex(), json!([INTERACTIVE_FEATURE]).to_string()]).unwrap();
    }
    let (st, state_json) = http_json(env.addr, "GET", "/api/state", None).await;
    assert_eq!(st, StatusCode::OK);
    let d_row = state_json["dockets"].as_array().unwrap().iter().find(|d| d["id"] == env.docket).unwrap();
    assert_eq!(d_row["remote_live"]["terminal_interactive"], false, "older worker without terminal.v1 must expose terminal_interactive=false");

    let (st, err_in) = http_json(env.addr, "POST", &format!("/api/dockets/{}/terminal/input", env.docket), Some(json!({ "data": "hi" }))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "older worker /terminal/input must return 422: {err_in}");
    assert!(err_in["error"].as_str().unwrap().contains(TERMINAL_FEATURE), "upgrade error must name terminal.v1: {err_in}");

    let (st, err_keys) = http_json(env.addr, "POST", &format!("/api/dockets/{}/keys", env.docket), Some(json!({ "keys": ["escape"] }))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "older worker /keys must return 422: {err_keys}");
    assert!(err_keys["error"].as_str().unwrap().contains(TERMINAL_FEATURE), "upgrade error must name terminal.v1: {err_keys}");

    let (st, mut sse_old) = SseReader::connect(env.addr, &format!("/api/dockets/{}/terminal/stream", env.docket)).await;
    assert_eq!(st, StatusCode::OK);
    let (ev, data) = sse_old.next_event(Duration::from_secs(3)).await.expect("older worker hello");
    assert_eq!((ev.as_str(), data["mode"].as_str()), ("hello", Some("poll")));
    let (ev, data) = sse_old.next_event(Duration::from_secs(3)).await.expect("older worker plain poll");
    assert_eq!(ev, "data");
    let decoded = base64::engine::general_purpose::STANDARD.decode(data["b64"].as_str().unwrap()).unwrap();
    assert!(String::from_utf8_lossy(&decoded).contains("plain text screen"), "older worker poll uses plain text capture");
}

#[tokio::test]
async fn s167_ws_auth_ownership_caps_backpressure_and_revoke_cleanup() {
    let mock = MockRex::start(json!({
        "host_id": "mbp-host",
        "instance_id": "mbp-boot-2",
        "sessions": [{
            "session_id": "session:remote-1",
            "label": "work",
            "windows": [{
                "window_id": "window:1",
                "label": "pane",
                "blocks": [{
                    "block_id": "block:remote-1",
                    "label": "pane",
                    "cwd": "/tmp",
                    "process": "claude",
                    "pid": 4242,
                    "screen": "ok",
                    "records": [{ "id": "r1", "state": "idle", "app": "claude-code", "updated_at": "2026-12-29T12:00:00.000Z" }]
                }]
            }]
        }]
    }))
    .await;

    let rex = RexAdapter::with_endpoint(RexSetting::Api, mock.server.endpoint());
    let env = setup_live_env("ws-sec", rex).await;

    // 1. Reserve a pending ticket for `env.pin.worker` and test auth/ownership failures.
    let (stream_id, _exp, _attach_rx, _guard) = env.shared.lock().terminal_streams.reserve(env.pin.worker, env.binding, Duration::from_secs(30)).unwrap();
    let path = format!("/worker/v1/terminal/{stream_id}");
    let ws_url = format!("ws://{}{path}", env.addr);

    // 1a. Unsigned WS request -> 401 Unauthorized.
    let err = tokio_tungstenite::connect_async(&ws_url).await.expect_err("unsigned WS must fail");
    let tokio_tungstenite::tungstenite::Error::Http(resp) = err else { panic!("expected HTTP error, got {err:?}") };
    assert_eq!(resp.status(), 401, "unsigned WS upgrade must return 401");

    // 1b. Another enrolled worker trying to claim `env.pin.worker`'s stream_id -> 403 Forbidden (ticket NOT consumed!).
    let other_invite =
        enroll::invite(&env.shared, enroll::InviteRequest { label: "other-mac".into(), kind: enroll::EnrollKind::Host, grant: None, ttl_s: None, rotate: false }).unwrap();
    let other_dir = TestDir(std::env::temp_dir().join(format!("wh-s167-other-{}", cs::new_id().short())));
    std::fs::create_dir_all(&other_dir.0).unwrap();
    let other_w = Worker::open(
        &other_dir.0.join("w"),
        Settings::new(PathBuf::from("/usr/bin/true"), other_dir.0.join("o.sock")),
        Arc::new(StaticObserve(Mutex::new(Vec::new()))),
        RexAdapter::open(RexSetting::Cli),
    )
    .unwrap();
    let other_pin = other_w.enroll(&format!("http://{}", env.addr), &other_invite.code, Some("other-mac"), None).await.unwrap();

    let mut req = ws_url.clone().into_client_request().unwrap();
    let signed = sign_request(&other_w.signer.key(), other_pin.control, other_pin.worker, other_pin.enrollment, "GET", &path, &[], crate::time::unix_ms());
    for (k, v) in signed {
        req.headers_mut().insert(HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(&v).unwrap());
    }
    let err = tokio_tungstenite::connect_async(req).await.expect_err("cross-worker stream claim must fail");
    let tokio_tungstenite::tungstenite::Error::Http(resp) = err else { panic!("expected HTTP error, got {err:?}") };
    assert_eq!(resp.status(), 403, "cross-worker WS upgrade must return 403");
    assert!(resp.headers().contains_key("x-wh-control-sig"), "403 refusal must be signed by control key");
    assert_eq!(env.shared.lock().terminal_streams.pending_count(env.pin.worker), 1, "cross-worker refusal must not consume owner's ticket");

    // 1c. Unknown stream_id from rightful worker -> 404 Not Found.
    let fake_id = CommandId(cs::new_id());
    let fake_path = format!("/worker/v1/terminal/{fake_id}");
    let mut req = format!("ws://{}{fake_path}", env.addr).into_client_request().unwrap();
    let signed = sign_request(&env.worker.signer.key(), env.pin.control, env.pin.worker, env.pin.enrollment, "GET", &fake_path, &[], crate::time::unix_ms());
    for (k, v) in signed {
        req.headers_mut().insert(HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(&v).unwrap());
    }
    let err = tokio_tungstenite::connect_async(req).await.expect_err("unknown stream_id must fail");
    let tokio_tungstenite::tungstenite::Error::Http(resp) = err else { panic!("expected HTTP error, got {err:?}") };
    assert_eq!(resp.status(), 404, "unknown stream_id must return 404");

    // 1d. Tailnet listener (`tailnet_router`) admits signed `/worker/v1/terminal/{stream_id}` without `tailscale-user-login`.
    {
        let tn_tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tn_addr = tn_tcp.local_addr().unwrap();
        let tn_app = crate::server::tailnet_router(env.shared.clone());
        let tn_task = tokio::spawn(async move {
            let _ = axum::serve(tn_tcp, tn_app).await;
        });
        let (tn_sid, _exp, tn_attach_rx, _tn_guard) = env.shared.lock().terminal_streams.reserve(env.pin.worker, env.binding, Duration::from_secs(30)).unwrap();
        let tn_path = format!("/worker/v1/terminal/{tn_sid}");
        let mut req = format!("ws://{tn_addr}{tn_path}").into_client_request().unwrap();
        let signed = sign_request(&env.worker.signer.key(), env.pin.control, env.pin.worker, env.pin.enrollment, "GET", &tn_path, &[], crate::time::unix_ms());
        for (k, v) in signed {
            req.headers_mut().insert(HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(&v).unwrap());
        }
        let (mut ws, resp) = tokio_tungstenite::connect_async(req).await.expect("tailnet signed WS upgrade must succeed without tailscale-user-login");
        assert_eq!(resp.status(), 101);
        let attached = tn_attach_rx.await.expect("tailnet stream attached");
        drop(attached);
        let _ = ws.close(None).await;
        tn_task.abort();
    }

    drop(_guard);

    // 2. Sandbox `Authorization: Bearer whsbx1.…` credential passes the exact same `worker_api::pre_check` middleware!
    {
        let prov_key = crate::record::keys::Key::generate("prov");
        let prov_id = crate::execution::ids::ProviderId(cs::new_id());
        let sandbox_name = "sbx-term-1";
        let sbx_worker = enroll::sandbox_worker(prov_id, sandbox_name);
        let sbx_rk_key = crate::record::keys::Key::generate("sbx-rk");
        let sbx_boot = crate::execution::ids::BootId(cs::new_id());
        let control_id = {
            let core = env.shared.lock();
            let c = core.store.conn();
            let at = crate::time::now_ms();
            let grant_s = serde_json::to_string(&Grant {
                revision: 1,
                projects: Default::default(),
                roles: Default::default(),
                pools: Default::default(),
                max_slots: 0,
                trust: TrustClass::Owner,
                labels: Default::default(),
            })
            .unwrap();
            c.execute(
                "INSERT INTO exec_providers (provider_id, label, kind, key, pubkey, enrollment, state, grant_json, created_at, updated_at)
                 VALUES (?1, 'yard', 'sandbox', ?2, ?3, 1, 'active', ?4, ?5, ?5)",
                params![prov_id.hex(), prov_key.keyid(), prov_key.pubkey_base64(), grant_s, at],
            )
            .unwrap();
            c.execute(
                "INSERT INTO exec_workers (worker_id, label, kind, key, pubkey, enrollment, state, grant_json, provider_id, sandbox, created_at, updated_at)
                 VALUES (?1, 'yard:sbx-term-1', 'sandbox', ?2, ?3, 1, 'active', ?4, ?5, ?6, ?7, ?7)",
                params![sbx_worker.hex(), sbx_rk_key.keyid(), sbx_rk_key.pubkey_base64(), grant_s, prov_id.hex(), sandbox_name, at],
            )
            .unwrap();
            let cid: String = c.query_row("SELECT v FROM meta WHERE k = ?1", [cs::META_CONTROL], |r| r.get(0)).unwrap();
            ControlId::parse(&cid).unwrap()
        };
        let now_s = crate::time::unix_ms() / 1000;
        let cred = enroll::sandbox_credential(
            &prov_key,
            &enroll::SandboxClaim {
                v: 1,
                control: control_id,
                provider: prov_id,
                sandbox: sandbox_name.into(),
                worker: sbx_worker,
                boot: sbx_boot,
                rk: enroll::receipt_key_fingerprint_pk(sbx_rk_key.public_key()),
                exp: now_s + 300,
            },
        );
        let (sbx_sid, _exp, sbx_attach_rx, _sbx_guard) = env.shared.lock().terminal_streams.reserve(sbx_worker, env.binding, Duration::from_secs(30)).unwrap();
        let mut req = format!("ws://{}/worker/v1/terminal/{sbx_sid}", env.addr).into_client_request().unwrap();
        req.headers_mut().insert(HeaderName::from_static("authorization"), HeaderValue::from_str(&format!("Bearer {cred}")).unwrap());
        let (mut ws, resp) = tokio_tungstenite::connect_async(req).await.expect("sandbox bearer WS upgrade must succeed");
        assert_eq!(resp.status(), 101);
        let mut attached = sbx_attach_rx.await.expect("sandbox stream attached");
        use futures_util::SinkExt;
        ws.send(tokio_tungstenite::tungstenite::Message::Binary(b"sbx-bytes".to_vec().into())).await.unwrap();
        let ev = tokio::time::timeout(Duration::from_secs(2), attached.event_rx.recv()).await.unwrap().unwrap();
        assert_eq!(ev, TerminalEvent::Output(b"sbx-bytes".to_vec()));
        drop(attached);
        let _ = ws.close(None).await;
    }

    // 3. Per-worker cap enforcement (`max_per_worker = 2`).
    env.shared.lock().terminal_streams.set_test_config(2, Duration::from_millis(80), Duration::from_secs(5), Duration::from_millis(120), 2);
    let (_s1, _, _rx1, _g1) = env.shared.lock().terminal_streams.reserve(env.pin.worker, env.binding, Duration::from_secs(10)).unwrap();
    let (_s2, _, _rx2, _g2) = env.shared.lock().terminal_streams.reserve(env.pin.worker, env.binding, Duration::from_secs(10)).unwrap();
    let err3 = env.shared.lock().terminal_streams.reserve(env.pin.worker, env.binding, Duration::from_secs(10)).err().expect("3rd stream must hit per-worker cap");
    assert_eq!(err3.code, ErrorCode::AdmissionPressure);
    drop(_g1);
    drop(_g2);

    // 4. Slow-consumer backpressure: stop reading `event_rx` while flooding chunks -> WS closes cleanly & worker releases session.attach!
    {
        let attached = open_remote_stream(&env.shared, env.pin.worker, env.binding).await.expect("live remote stream");
        let mock_stream = mock.next_terminal_stream().await;
        assert!(mock.attached_sessions().contains("session:remote-1"));
        assert_eq!(env.shared.lock().terminal_streams.active_count(env.pin.worker), 1);

        // Flood more frames than `event_cap = 2` without reading `attached.event_rx`.
        for i in 0..8 {
            mock_stream.push(format!("burst-{i}").as_bytes());
        }

        // Past `backpressure = 120ms`, the control plane closes the WS and the worker drops session.attach.
        let wait_until = Instant::now() + Duration::from_secs(3);
        while (env.shared.lock().terminal_streams.active_count(env.pin.worker) > 0
            || env.worker.terminal_streams.active_count(env.pin.control) > 0
            || !mock.attached_sessions().is_empty())
            && Instant::now() < wait_until
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(env.shared.lock().terminal_streams.active_count(env.pin.worker), 0, "slow consumer must close server WS");
        assert_eq!(env.worker.terminal_streams.active_count(env.pin.control), 0, "worker must exit WS task on server close");
        assert!(mock.attached_sessions().is_empty(), "worker must release session.attach on backpressure close");
        drop(attached);
    }

    // 5. Worker revoke / disconnect (`close_for_worker`) closes active WS immediately and detaches session.attach!
    {
        let mut attached = open_remote_stream(&env.shared, env.pin.worker, env.binding).await.expect("live remote stream 2");
        let _mock_stream = mock.next_terminal_stream().await;
        assert!(mock.attached_sessions().contains("session:remote-1"));
        assert_eq!(env.shared.lock().terminal_streams.active_count(env.pin.worker), 1);

        env.shared.lock().terminal_streams.close_for_worker(env.pin.worker);
        // Viewer's event_rx closes promptly.
        let closed = tokio::time::timeout(Duration::from_secs(2), async { while attached.event_rx.recv().await.is_some() {} }).await;
        assert!(closed.is_ok(), "closing worker streams must terminate viewer event_rx");

        let wait_until = Instant::now() + Duration::from_secs(3);
        while (env.worker.terminal_streams.active_count(env.pin.control) > 0 || !mock.attached_sessions().is_empty()) && Instant::now() < wait_until {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(env.shared.lock().terminal_streams.active_count(env.pin.worker), 0);
        assert_eq!(env.worker.terminal_streams.active_count(env.pin.control), 0);
        assert!(mock.attached_sessions().is_empty(), "revoke close must release session.attach");
    }
}

/// Remote `terminal.v1` browser WebSocket (`/api/dockets/{id}/terminal/ws`):
/// - Worker advertises `x-wh-terminal-caps: resize` + `x-wh-terminal-size`.
/// - Browser receives `hello` with `mode: "live"`, `can_resize: true`, initial `cols`/`rows`.
/// - Pipelined browser WS input reaches remote worker Rex directly.
/// - Browser Fit `resize` + `disown` travel over worker WS and claim/resize/disown remote Rex.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_browser_terminal_ws_streams_binary_input_and_fit_resize() {
    use tokio_tungstenite::tungstenite::Message as ClientMsg;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
    use tokio_tungstenite::tungstenite::http::HeaderValue;

    let mock = MockRex::start(json!({
        "host_id": "mock-remote",
        "instance_id": "boot-remote-ws",
        "sessions": [{
            "session_id": "session:remote-1",
            "label": "work",
            "windows": [{
                "window_id": "window:1",
                "label": "pane",
                "blocks": [{
                    "block_id": "block:remote-1",
                    "label": "pane",
                    "cwd": "/tmp",
                    "process": "claude",
                    "pid": 4242,
                    "cols": 120,
                    "rows": 40,
                    "stream_init": "\x1b[36mHELLO_LIVE\x1b[0m\r\n",
                    "records": [{ "id": "r1", "state": "idle", "app": "claude-code", "updated_at": "2026-12-29T12:00:00.000Z" }]
                }]
            }]
        }]
    }))
    .await;
    let rex = RexAdapter::with_endpoint(RexSetting::Api, mock.server.endpoint());
    rex.choose().await;
    let env = setup_live_env("browser-ws", rex).await;

    let ws_url = format!("ws://{}/api/dockets/{}/terminal/ws", env.addr, env.docket);
    let mut req = ws_url.as_str().into_client_request().unwrap();
    req.headers_mut().insert("origin", HeaderValue::from_str(&format!("http://{}", env.addr)).unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.expect("remote browser WS connects");

    // 1. Hello carries mode: live, can_resize: true, and initial authoritative size (120x40).
    let hello_msg = tokio::time::timeout(Duration::from_secs(5), ws.next()).await.unwrap().unwrap().unwrap();
    let hello: Value = serde_json::from_str(hello_msg.to_text().unwrap()).unwrap();
    assert_eq!(hello["type"], "hello");
    assert_eq!(hello["mode"], "live");
    assert_eq!(hello["can_resize"], true);
    assert_eq!((hello["cols"].as_u64(), hello["rows"].as_u64()), (Some(120), Some(40)));

    let _mock_stream = mock.next_terminal_stream().await;

    // 2. Initial snapshot arrives as raw binary frame (0x00 tag).
    let bin_msg = tokio::time::timeout(Duration::from_secs(3), ws.next()).await.unwrap().unwrap().unwrap();
    let ClientMsg::Binary(bytes) = bin_msg else { panic!("expected binary VT frame, got {bin_msg:?}") };
    assert_eq!(bytes[0], 0x00);
    assert_eq!(String::from_utf8_lossy(&bytes[1..]), "\x1b[36mHELLO_LIVE\x1b[0m\r\n");

    // 3. Pipelined input over browser WS -> worker WS -> remote Rex!
    ws.send(ClientMsg::Text(json!({ "type": "input", "data": "remote-fast\r" }).to_string().into())).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let written = mock.read()["written"].as_array().cloned().unwrap_or_default();
        if written.iter().any(|w| w["data"] == "remote-fast\r") {
            break;
        }
        assert!(Instant::now() < deadline, "remote pipelined input missing: {written:?}");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // 4. Remote Fit resize -> worker claims block + resizes remote Rex -> browser receives resize!
    ws.send(ClientMsg::Text(json!({ "type": "resize", "cols": 58, "rows": 25 }).to_string().into())).await.unwrap();
    let resize_msg = tokio::time::timeout(Duration::from_secs(3), ws.next()).await.unwrap().unwrap().unwrap();
    let resize: Value = serde_json::from_str(resize_msg.to_text().unwrap()).unwrap();
    assert_eq!(resize, json!({ "type": "resize", "cols": 58, "rows": 25 }));
    assert_eq!(mock.calls("session.own_block").len(), 1);

    // 5. Explicit disown + close -> worker disowns and releases session.attach!
    ws.send(ClientMsg::Text(json!({ "type": "disown" }).to_string().into())).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while mock.calls("session.disown_block").is_empty() {
        assert!(Instant::now() < deadline, "remote disown_block did not run");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let _ = ws.close(None).await;
    let deadline = Instant::now() + Duration::from_secs(3);
    while (env.shared.lock().terminal_streams.active_count(env.pin.worker) > 0
        || env.worker.terminal_streams.active_count(env.pin.control) > 0
        || !mock.attached_sessions().is_empty())
        && Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(env.shared.lock().terminal_streams.active_count(env.pin.worker), 0);
    assert_eq!(env.worker.terminal_streams.active_count(env.pin.control), 0);
    assert!(mock.attached_sessions().is_empty());
}
