//! An agent never answers a permission prompt or changes Settings (S-30's
//! security follow-up): on both the Unix socket and loopback HTTP, a caller
//! descended from an agent pane's process is refused, while the owner's call
//! from a plain terminal or app goes through. On the socket, a dead or
//! missing peer fails closed; on loopback, a mapping failure is allowed and
//! logged once.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

#[test]
fn only_a_prompts_answer_or_settings_write_is_checked() {
    for (m, p, want) in [
        (Method::POST, "/api/dockets/D-12/approve", Some(Guarded::Prompt)),
        (Method::POST, "/api/dockets/D-12/deny", Some(Guarded::Prompt)),
        (Method::POST, "/api/dockets/D-12/pick", Some(Guarded::Prompt)),
        (Method::POST, "/api/v1/bindings/8a0c2e4a6c8e0a2c4e6a8c0e2a4c6e8b/answer", Some(Guarded::Prompt)),
        (Method::POST, "/api/settings", Some(Guarded::Settings)),
        (Method::POST, "/api/settings/doc", Some(Guarded::Settings)),
        (Method::POST, "/api/settings/doc/reset", Some(Guarded::Settings)),
        (Method::POST, "/api/settings/migrate", Some(Guarded::Settings)),
        (Method::POST, "/api/settings/history/restore", Some(Guarded::Settings)),
        (Method::POST, "/api/settings/repos/test-checks", Some(Guarded::Settings)),
        (Method::POST, "/api/build/settings", Some(Guarded::Settings)),
        (Method::POST, "/api/review/settings", Some(Guarded::Settings)),
        (Method::POST, "/api/v1/effects/5ff69b3ad5bb7e468bc7b922752f60d2/commands", Some(Guarded::OwnerGate)),
        (Method::POST, "/api/v1/lineages/build:D-40/commands", Some(Guarded::OwnerGate)),
        (Method::GET, "/api/v1/effects/5ff69b3ad5bb7e468bc7b922752f60d2/commands", None),
        (Method::GET, "/api/v1/lineages/build:D-40/commands", None),
        (Method::GET, "/api/settings", None),
        (Method::GET, "/api/settings/schema", None),
        (Method::POST, "/api/settings/lua", None),
        (Method::GET, "/api/dockets/D-12/picker", None),
        (Method::POST, "/api/dockets/D-12/note", None),
        (Method::POST, "/api/v1/bindings/8a0c2e4a6c8e0a2c4e6a8c0e2a4c6e8b/deliveries", Some(Guarded::OwnerGate)),
        (Method::GET, "/api/v1/bindings/8a0c2e4a6c8e0a2c4e6a8c0e2a4c6e8b/deliveries/5ff69b3ad5bb7e468bc7b922752f60d2", None),
        (Method::GET, "/api/dockets/D-12/approve", None),
        (Method::POST, "/api/hub/stop", Some(Guarded::Admin)),
        (Method::GET, "/api/setup", None),
        (Method::POST, "/api/setup/hooks", Some(Guarded::Admin)),
        (Method::POST, "/api/setup/memory/model", Some(Guarded::Admin)),
        (Method::GET, "/api/team", None),
        (Method::POST, "/api/team/create", Some(Guarded::Admin)),
        (Method::POST, "/api/team/dockets/D-1/trust", Some(Guarded::Admin)),
        (Method::POST, "/api/v1/worker/enroll", Some(Guarded::Admin)),
        (Method::POST, "/api/v1/worker/leave", Some(Guarded::Admin)),
        (Method::POST, "/api/v1/worker/rotate", Some(Guarded::Admin)),
        (Method::GET, "/api/v1/worker", None),
        (Method::POST, "/api/build/start", None),
        (Method::POST, "/api/build/discard", None),
        (Method::POST, "/api/review/pickup", None),
        (Method::POST, "/api/review/check", None),
        (Method::POST, "/api/review/dismiss", None),
        (Method::POST, "/api/dockets/D-12/set", None),
    ] {
        assert_eq!(guarded(&m, p), want, "{m} {p}");
    }
}

#[test]
fn a_process_descends_from_its_parents_up_to_launchd() {
    let t = table(
        "  1     0 /sbin/launchd\n 400     1 /bin/zsh\n 500   400 /usr/local/bin/claude\n 600   500 /usr/bin/curl\n 700     1 /Applications/Safari.app/Contents/MacOS/Safari\nnot a line\n",
    );
    assert_eq!(t.len(), 5);
    let agents: BTreeMap<u32, AgentProc> = [(500, AgentProc { pane: "D-12".to_string(), block: "block:91".to_string(), name: None })].into();
    assert_eq!(descends(600, &t, &agents), PeerCheck::Agent("D-12".into()), "a child of the agent");
    assert_eq!(descends(500, &t, &agents), PeerCheck::Agent("D-12".into()), "the agent itself");
    assert_eq!(descends(400, &t, &agents), PeerCheck::Other, "its parent");
    assert_eq!(descends(700, &t, &agents), PeerCheck::Other, "another tree");
    assert_eq!(descends(9999, &t, &agents), PeerCheck::NotFound, "not in the table: fails closed");
}

/// A status record's reporter carries its process name,
/// so if that pid exits and is reused by another program, the unrelated
/// tree isn't refused.
#[test]
fn a_reused_owner_pid_with_another_name_is_not_refused() {
    let t = table(
        "  1     0 /sbin/launchd\n 500     1 /Applications/Safari.app/Contents/MacOS/Safari\n 600   500 /usr/bin/curl\n 700     1 /usr/local/bin/claude\n 800   700 /usr/bin/curl\n",
    );
    let agents: BTreeMap<u32, AgentProc> = [
        (500, AgentProc { pane: "D-12".into(), block: "block:91".into(), name: Some("claude".into()) }),
        (700, AgentProc { pane: "D-13".into(), block: "block:92".into(), name: Some("claude".into()) }),
    ]
    .into();
    assert_eq!(descends(600, &t, &agents), PeerCheck::Other, "pid 500 is Safari now, not claude");
    assert_eq!(descends(800, &t, &agents), PeerCheck::Agent("D-13".into()), "pid 700 is still claude");
}

#[test]
fn lsof_and_proc_net_tcp_parsers_find_the_client_pid() {
    let peer: SocketAddr = "127.0.0.1:62195".parse().unwrap();
    let local: SocketAddr = "127.0.0.1:62194".parse().unwrap();
    let lsof = "p95891\nf4\nn127.0.0.1:62195->127.0.0.1:62194\nf5\nn127.0.0.1:62194->127.0.0.1:62195\np99000\nf3\nn127.0.0.1:62194->127.0.0.1:62195\n";
    assert_eq!(parse_lsof_pids(lsof, peer, local), vec![95891]);

    let proc_line = format!(
        "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: {} {} 01 00000000:00000000 00:00000000 00000000   501        0 424242 1 0000\n",
        proc_net_addr(peer),
        proc_net_addr(local)
    );
    assert_eq!(parse_proc_net_inode(&proc_line, peer, local), Some(424242));
    assert_eq!(parse_proc_net_inode(&proc_line, local, peer), None);
}

/// A hub with one agent pane on this Mac whose process is `pid`, served on
/// both a Unix socket and a loopback TCP listener.
struct Hub {
    _dir: crate::hub::TestDir,
    sock: PathBuf,
    http_addr: SocketAddr,
    shared: Shared,
    unix_task: tokio::task::JoinHandle<()>,
    http_task: tokio::task::JoinHandle<()>,
}

impl Drop for Hub {
    fn drop(&mut self) {
        self.unix_task.abort();
        self.http_task.abort();
    }
}

impl Hub {
    async fn new(agent_pid: u32) -> Hub {
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-peer-{}", crate::control::store::new_id().short())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let shared = Shared::new(crate::hub::test_core());
        {
            let mut core = shared.lock();
            let mut pane = crate::mirror::Pane::new("session:wh", "block:91");
            pane.label = "D-12".into();
            pane.pid = Some(agent_pid);
            pane.records.insert(String::new(), crate::mirror::Record { state: "blocked".into(), app: Some("claude-code".into()), ..Default::default() });
            core.mirror.panes.insert("block:91".into(), pane);
            // A plain terminal's pane: no agent in it.
            let mut shell = crate::mirror::Pane::new("session:wh", "block:92");
            shell.pid = Some(1);
            shell.process = Some("zsh".into());
            core.mirror.panes.insert("block:92".into(), shell);
        }
        let sock = dir.0.join("h.sock");
        let unix = tokio::net::UnixListener::bind(&sock).unwrap();
        let app = crate::server::router(shared.clone());
        let unix_app = app.clone().layer(axum::Extension(OnSocket));
        let unix_task = tokio::spawn(async move {
            let _ = serve(unix, unix_app).await;
        });
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = tcp.local_addr().unwrap();
        let http_task = tokio::spawn(async move {
            let _ = serve_http(tcp, app).await;
        });
        Hub { _dir: dir, sock, http_addr, shared, unix_task, http_task }
    }
}

fn seen() -> String {
    json!({ "record": "", "msg": "Run tests?" }).to_string()
}

/// One request over the socket from this process: its status and body.
async fn post(sock: &std::path::Path, path: &str, body: &str) -> (u16, String) {
    let mut s = tokio::net::UnixStream::connect(sock).await.unwrap();
    let req = format!(
        "POST {path} HTTP/1.1\r\nhost: 127.0.0.1:7500\r\nx-wheelhouse: 1\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    let status = out.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    (status, out)
}

/// One request over loopback HTTP from this process: its status and body.
async fn post_http(addr: SocketAddr, path: &str, body: &str) -> (u16, String) {
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "POST {path} HTTP/1.1\r\nhost: 127.0.0.1:{}\r\nx-wheelhouse: 1\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        addr.port(),
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    let status = out.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    (status, out)
}

/// The agent's process calling, or one under it: 403 on approve, deny,
/// pick, an answer by binding, and Settings writes, each in its route's
/// shape, and nothing answered or changed.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_descended_caller_is_refused() {
    let hub = Hub::new(std::process::id()).await;
    for path in ["/api/dockets/D-12/approve", "/api/dockets/D-12/deny"] {
        let (status, body) = post(&hub.sock, path, &seen()).await;
        assert_eq!(status, 403, "{path}: {body}");
        assert!(body.contains(r#""error":"An agent can't answer a permission prompt; you do""#) && body.contains(r#""code":"forbidden""#), "{body}");
    }
    let (status, body) = post(&hub.sock, "/api/dockets/D-12/pick", &json!({ "choice": 1 }).to_string()).await;
    assert_eq!(status, 403, "{body}");
    let (status, body) = post(&hub.sock, "/api/v1/bindings/8a0c2e4a6c8e0a2c4e6a8c0e2a4c6e8b/answer", "{}").await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains(r#""code":"forbidden""#) && body.contains(AGENT_ANSWER), "the owner API's shape: {body}");
    let (status, body) = post(&hub.sock, "/api/settings", &json!({ "review": { "max_rounds": 4 } }).to_string()).await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains(r#""error":"An agent can't change Settings; you do""#), "{body}");

    // A process under it (a tool the agent ran) is refused as well.
    let sock = hub.sock.clone();
    let out = tokio::task::spawn_blocking(move || {
        std::process::Command::new("/usr/bin/curl")
            .args(["-s", "-o", "/dev/null", "-w", "%{http_code}", "--unix-socket"])
            .arg(&sock)
            .args(["-H", "x-wheelhouse: 1", "-H", "content-type: application/json", "-d", &seen(), "http://127.0.0.1:7500/api/dockets/D-12/approve"])
            .output()
    })
    .await
    .unwrap();
    if let Ok(out) = out {
        assert_eq!(String::from_utf8_lossy(&out.stdout), "403", "curl, a child of the agent's process");
    }
    // A route that answers no prompt and writes no Settings isn't checked.
    let (status, _) = post(&hub.sock, "/api/dockets/D-12/note", &json!({ "text": "hi" }).to_string()).await;
    assert_ne!(status, 403);
    drop(hub.shared.lock());
}

/// A process under an agent connects to the Unix socket,
/// forks a child, and exits; the child sends an approve on the inherited
/// socket once the connecting pid is gone from `ps`. The hub fails closed
/// with 403.
#[tokio::test(flavor = "multi_thread")]
async fn a_dead_peer_pid_is_refused() {
    let hub = Hub::new(std::process::id()).await;
    let out = hub._dir.0.join("detach.out");
    let script = hub._dir.0.join("detach.py");
    std::fs::write(
        &script,
        r#"import os, socket, sys, time
sock_path, out_path, body = sys.argv[1], sys.argv[2], sys.argv[3]
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sock_path)
if os.fork() > 0:
    os._exit(0)
time.sleep(0.5)
req = ("POST /api/dockets/D-12/approve HTTP/1.1\r\nhost: 127.0.0.1:7500\r\nx-wheelhouse: 1\r\n"
       "content-type: application/json\r\ncontent-length: %d\r\nconnection: close\r\n\r\n%s") % (len(body), body)
s.sendall(req.encode())
data = b""
while True:
    b = s.recv(65536)
    if not b: break
    data += b
open(out_path, "w").write(data.decode(errors="replace"))
"#,
    )
    .unwrap();
    let (sock, o, sc) = (hub.sock.clone(), out.clone(), script.clone());
    let st = tokio::task::spawn_blocking(move || {
        std::process::Command::new("/usr/bin/python3")
            .args(["-I"])
            .arg(&sc)
            .arg(&sock)
            .arg(&o)
            .arg(seen())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
    })
    .await
    .unwrap()
    .unwrap();
    assert!(st.success());
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !out.exists() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let got = std::fs::read_to_string(&out).unwrap_or_default();
    let status: u16 = got.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    assert_eq!(status, 403, "dead peer pid must fail closed: {got}");
}

/// Loopback HTTP gets the same check for prompt answers and
/// Settings writes: an agent-descended caller gets 403, while a plain
/// caller goes through.
#[tokio::test(flavor = "multi_thread")]
async fn a_loopback_agent_is_refused_and_a_plain_caller_passes() {
    let hub = Hub::new(std::process::id()).await;
    let (status, body) = post_http(hub.http_addr, "/api/dockets/D-12/approve", &seen()).await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains(r#""error":"An agent can't answer a permission prompt; you do""#), "{body}");
    let (status, body) = post_http(hub.http_addr, "/api/settings", &json!({ "review": { "max_rounds": 4 } }).to_string()).await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains(r#""error":"An agent can't change Settings; you do""#), "{body}");

    // A plain process (not descended from the agent pane) passes over loopback.
    let mut other = std::process::Command::new("sleep").arg("30").spawn().unwrap();
    let plain = Hub::new(other.id()).await;
    let (status, body) = post_http(plain.http_addr, "/api/dockets/D-12/approve", &seen()).await;
    assert_ne!(status, 403, "{body}");
    assert!(!body.contains("An agent can't answer"), "{body}");
    let _ = other.kill();
    let _ = other.wait();
}

/// If loopback port-to-pid mapping fails, the request is
/// allowed and the failure is logged (never locking out browsers or the Mac app).
#[tokio::test(flavor = "multi_thread")]
async fn a_loopback_mapping_failure_is_allowed_and_logged() {
    let peer: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let local: SocketAddr = "127.0.0.1:2".parse().unwrap();
    let agents: BTreeMap<u32, AgentProc> = [(std::process::id(), AgentProc { pane: "D-12".into(), block: "block:91".into(), name: None })].into();
    let mut logged = Vec::new();
    let res = check_loopback_with(peer, local, &agents, |_, _| Err(anyhow::anyhow!("lsof unavailable")), || Ok(BTreeMap::new()), |why| logged.push(why.to_string()));
    assert_eq!(res, None, "mapping failure allows the request");
    assert_eq!(logged.len(), 1);
    assert!(logged[0].contains("lsof unavailable"), "{logged:?}");

    // End-to-end through the middleware with a TcpPeer whose socket does not exist.
    use tower::ServiceExt;
    let hub = Hub::new(std::process::id()).await;
    let app = crate::server::router(hub.shared.clone()).layer(axum::Extension(ConnectInfo(TcpPeer { peer, local })));
    let req = axum::http::Request::builder()
        .method("POST")
        .uri("/api/dockets/D-12/approve")
        .header("host", "127.0.0.1:7500")
        .header("x-wheelhouse", "1")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(seen()))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_ne!(res.status().as_u16(), 403, "loopback mapping failure must not lock out the owner");
    assert!(LOOPBACK_LOGGED.load(Ordering::Relaxed), "mapping failure was logged");
}

/// The owner's call from a plain terminal (no agent pane above it) reaches
/// the route, which answers as it always did; and the tailnet listener
/// (no local peer to read) is as it was.
#[tokio::test(flavor = "multi_thread")]
async fn the_owners_call_from_a_terminal_goes_through() {
    let mut other = std::process::Command::new("sleep").arg("30").spawn().unwrap();
    let hub = Hub::new(other.id()).await;
    let (status, body) = post(&hub.sock, "/api/dockets/D-12/approve", &seen()).await;
    assert_ne!(status, 403, "{body}");
    assert!(!body.contains("An agent can't answer"), "{body}");
    let _ = other.kill();
    let _ = other.wait();

    // Tailnet / router without ConnectInfo: passes the local-process check.
    let hub = Hub::new(std::process::id()).await;
    use tower::ServiceExt;
    let req = axum::http::Request::builder()
        .method("POST")
        .uri("/api/dockets/D-12/approve")
        .header("host", "127.0.0.1:7500")
        .header("x-wheelhouse", "1")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(seen()))
        .unwrap();
    let res = crate::server::router(hub.shared.clone()).oneshot(req).await.unwrap();
    assert_ne!(res.status().as_u16(), 403);
}

/// A request marked as the socket's with no peer to read (a socket served
/// some other way) is refused, never let through.
#[tokio::test]
async fn the_socket_without_a_peer_fails_closed() {
    use tower::ServiceExt;
    let shared = Shared::new(crate::hub::test_core());
    let app = crate::server::router(shared).layer(axum::Extension(OnSocket));
    let req = axum::http::Request::builder()
        .method("POST")
        .uri("/api/dockets/D-12/approve")
        .header("host", "127.0.0.1:7500")
        .header("x-wheelhouse", "1")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(seen()))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status().as_u16(), 403);
    let b = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
    assert!(String::from_utf8_lossy(&b).contains("can't tell which process is asking"));
}

/// The agent pids: a tracked or agent pane's foreground process and its
/// records' reporters (with their names), on this Mac only.
#[test]
fn agent_pids_are_this_macs_agent_panes() {
    let mut core = crate::hub::test_core();
    let mut a = crate::mirror::Pane::new("session:wh", "block:91");
    a.pid = Some(4100);
    a.records.insert(String::new(), crate::mirror::Record { app: Some("codex".into()), owner: Some(crate::mirror::Owner { pid: 4101, name: "wh".into() }), ..Default::default() });
    core.mirror.panes.insert("block:91".into(), a);
    let mut shell = crate::mirror::Pane::new("session:wh", "block:92");
    shell.pid = Some(4200);
    shell.process = Some("zsh".into());
    core.mirror.panes.insert("block:92".into(), shell);
    let mut far = crate::mirror::Pane::new("session:wh", "block:93");
    far.host = Some("mini".into());
    far.pid = Some(4300);
    far.process = Some("claude".into());
    core.mirror.panes.insert("block:93".into(), far);
    let pids = agent_pids(&core);
    assert_eq!(pids.keys().copied().collect::<Vec<_>>(), [4100, 4101]);
    assert_eq!(pids[&4100].name, None);
    assert_eq!(pids[&4101].name.as_deref(), Some("wh"));
}

/// An agent-descended caller is refused on both effect and
/// lineage command routes (including `preview_move`), over both the Unix
/// socket and loopback HTTP, while the owner's plain shell passes; the lineage
/// route also refuses block and run-token callers directly.
#[tokio::test(flavor = "multi_thread")]
async fn r1_s1_agent_cannot_act_on_effects_or_lineages_on_socket_or_loopback() {
    use tower::ServiceExt;

    let want_msg = AGENT_OWNER_GATE;
    let eff_path = "/api/v1/effects/5ff69b3ad5bb7e468bc7b922752f60d2/commands";
    let lin_path = "/api/v1/lineages/build:D-40/commands";
    let eff_auth = json!({ "command_id": "a1000000000000000000000000000001", "action": "authorize", "expected_revision": 1 }).to_string();
    let eff_deny = json!({ "command_id": "a1000000000000000000000000000002", "action": "deny", "expected_revision": 1 }).to_string();
    let lin_preview = json!({ "command_id": "a1000000000000000000000000000003", "action": "preview_move" }).to_string();
    let lin_move = json!({ "command_id": "a1000000000000000000000000000004", "action": "move", "expected_revision": 1, "reason": "x" }).to_string();
    let lin_restore = json!({ "command_id": "a1000000000000000000000000000005", "action": "restore_from_branch", "expected_revision": 1, "reason": "x" }).to_string();

    // 1. Agent-descended caller: refused 403 on Unix socket and loopback HTTP.
    let agent_hub = Hub::new(std::process::id()).await;
    for (path, body) in [(eff_path, &eff_auth), (eff_path, &eff_deny), (lin_path, &lin_preview), (lin_path, &lin_move), (lin_path, &lin_restore)] {
        let (st, resp) = post(&agent_hub.sock, path, body).await;
        assert_eq!(st, 403, "socket agent must be refused on {path}: {resp}");
        assert!(resp.contains(want_msg) && resp.contains(r#""code":"forbidden""#), "socket refusal shape on {path}: {resp}");

        let (st, resp) = post_http(agent_hub.http_addr, path, body).await;
        assert_eq!(st, 403, "loopback agent must be refused on {path}: {resp}");
        assert!(resp.contains(want_msg) && resp.contains(r#""code":"forbidden""#), "loopback refusal shape on {path}: {resp}");
    }

    // 2. Owner's plain shell: passes the peer guard on Unix socket and loopback HTTP.
    let mut other = std::process::Command::new("sleep").arg("30").spawn().unwrap();
    let plain_hub = Hub::new(other.id()).await;
    for (path, body) in [(eff_path, &eff_auth), (lin_path, &lin_preview), (lin_path, &lin_move)] {
        let (st, resp) = post(&plain_hub.sock, path, body).await;
        assert_ne!(st, 403, "socket plain shell must pass on {path}: {resp}");
        assert!(!resp.contains(want_msg), "socket plain shell refusal text: {resp}");

        let (st, resp) = post_http(plain_hub.http_addr, path, body).await;
        assert_ne!(st, 403, "loopback plain shell must pass on {path}: {resp}");
        assert!(!resp.contains(want_msg), "loopback plain shell refusal text: {resp}");
    }
    let _ = other.kill();
    let _ = other.wait();

    // 3. Lineage route directly refuses an agent pane block or run token (including preview_move).
    let app = crate::server::router(agent_hub.shared.clone());
    for (label, hdr_name, hdr_val, body) in [
        ("block header on preview_move", "x-wh-block", "block:91", lin_preview.clone()),
        ("bearer token on restore_from_branch", "authorization", "Bearer whrun1_test", lin_restore.clone()),
        ("run-token header on move", "x-wh-run-token", "whrun1_test", lin_move.clone()),
        (
            "body block on move",
            "x-wheelhouse",
            "cli",
            json!({ "command_id": "a1000000000000000000000000000006", "action": "move", "expected_revision": 1, "reason": "x", "block": "block:91" }).to_string(),
        ),
    ] {
        let req = axum::http::Request::builder()
            .method("POST")
            .uri(lin_path)
            .header("host", "localhost")
            .header("x-wheelhouse", "cli")
            .header("content-type", "application/json")
            .header(hdr_name, hdr_val)
            .body(axum::body::Body::from(body))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let st = res.status().as_u16();
        let b = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        assert_eq!(st, 403, "{label}: {}", String::from_utf8_lossy(&b));
    }
}

fn seed_test_effect(shared: &Shared, tag: &str) -> crate::execution::ids::EffectId {
    use crate::control::effects::{Proposal, propose_at};
    use crate::execution::effect::{Payload, effect_marker};
    let mut core = shared.lock();
    let d = core.open(&crate::hub::Who::Owner, "peer test", json!({})).unwrap();
    let op = format!("owner:{d}:{tag}:v1");
    core.commit(&[crate::hub::Who::Hub, crate::hub::Who::Owner], |tx, s| {
        propose_at(
            tx,
            s,
            &Proposal {
                op_key: op.clone(),
                controller: crate::control::hooks::OWNER_CONTROLLER,
                docket: d.clone(),
                run: None,
                repo: "acme/api".into(),
                target: "acme/api#1".into(),
                payload: Payload::IssueComment { repo: "acme/api".into(), number: 1, body: format!("Hi\n\n{}", effect_marker(&op)) },
                parent: None,
            },
            "2026-12-16T00:00:00.000Z",
        )
    })
    .unwrap()
    .0
}

async fn post_http_with(addr: SocketAddr, path: &str, extra_headers: &str, body: &str) -> (u16, String) {
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "POST {path} HTTP/1.1\r\nhost: 127.0.0.1:{}\r\nx-wheelhouse: 1\r\ncontent-type: application/json\r\n{extra_headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
        addr.port(),
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    let status = out.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    (status, out)
}

/// The tailnet listener (`127.0.0.1:7501` behind `tailscale serve`)
/// runs with `peer::serve_http`, so an agent forging `tailscale-user-login` is
/// refused with 403 while a non-agent caller (standing in for `tailscaled`) passes.
#[tokio::test(flavor = "multi_thread")]
async fn r2_p3_tailnet_listener_refuses_forged_login_from_agent_and_allows_non_agent() {
    // 1. Agent-descended caller forging `tailscale-user-login` on the tailnet listener: 403.
    let agent_hub = Hub::new(std::process::id()).await;
    agent_hub.shared.lock().tailnet_owner = Some("you@example.com".into());
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let sh = agent_hub.shared.clone();
    let task = tokio::spawn(async move {
        let _ = crate::server::serve_tailnet(tcp, sh).await;
    });

    let eid = seed_test_effect(&agent_hub.shared, "tailnet-agent");
    let eff_body = json!({ "command_id": "a1000000000000000000000000000201", "action": "authorize", "expected_revision": 1 }).to_string();
    let hdr = "tailscale-user-login: you@example.com\r\n";

    let (st, resp) = post_http_with(addr, &format!("/api/v1/effects/{}/commands", eid.hex()), hdr, &eff_body).await;
    assert_eq!(st, 403, "agent forging tailnet login must be refused on effects: {resp}");
    assert!(resp.contains(AGENT_OWNER_GATE), "{resp}");
    assert_eq!(crate::control::effects::get(agent_hub.shared.lock().store.conn(), eid).unwrap().unwrap().state, crate::execution::effect::EffectState::Proposed);

    let (st, resp) = post_http_with(addr, "/api/dockets/D-12/approve", hdr, &seen()).await;
    assert_eq!(st, 403, "agent forging tailnet login must be refused on approve: {resp}");
    let (st, resp) = post_http_with(addr, "/api/settings", hdr, &json!({ "review": { "max_rounds": 4 } }).to_string()).await;
    assert_eq!(st, 403, "agent forging tailnet login must be refused on settings: {resp}");
    task.abort();

    // 2. Non-agent caller with `tailscale-user-login` (standing in for `tailscaled`): passes and authorizes.
    let mut other = std::process::Command::new("sleep").arg("30").spawn().unwrap();
    let plain_hub = Hub::new(other.id()).await;
    plain_hub.shared.lock().tailnet_owner = Some("you@example.com".into());
    let tcp2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = tcp2.local_addr().unwrap();
    let sh2 = plain_hub.shared.clone();
    let task2 = tokio::spawn(async move {
        let _ = crate::server::serve_tailnet(tcp2, sh2).await;
    });

    let eid2 = seed_test_effect(&plain_hub.shared, "tailnet-plain");
    let eff_body2 = json!({ "command_id": "a1000000000000000000000000000202", "action": "authorize", "expected_revision": 1 }).to_string();
    let (st, resp) = post_http_with(addr2, &format!("/api/v1/effects/{}/commands", eid2.hex()), hdr, &eff_body2).await;
    task2.abort();
    let _ = other.kill();
    let _ = other.wait();
    assert_eq!(st, 200, "non-agent caller (tailscaled) with valid login must pass: {resp}");
    assert_eq!(crate::control::effects::get(plain_hub.shared.lock().store.conn(), eid2).unwrap().unwrap().state, crate::execution::effect::EffectState::Authorized);
}

/// An agent-descended caller cannot reply to a message addressed
/// to `me` (including Build/Review gate asks) over the Unix socket or loopback,
/// while keeping its ability to reply to messages addressed to itself and
/// letting the owner answer `me` messages.
#[tokio::test(flavor = "multi_thread")]
async fn r2_p4_agent_cannot_answer_owner_message_but_can_reply_to_own() {
    let want_msg = "An agent can't answer for you; you do";
    let agent_hub = Hub::new(std::process::id()).await;
    let (ask_id, agent_msg_id) = {
        let mut core = agent_hub.shared.lock();
        let d = core.open(&crate::hub::Who::Owner, "gate", json!({})).unwrap();
        let ask_id = crate::messages::ask(
            &mut core,
            &d,
            "Open PR?",
            "Open PR authorizes pushing...",
            vec!["Open PR".into(), "Needs changes".into(), "Discard".into()],
            json!({ "ask": "open", "protocol": "build" }),
        )
        .unwrap()
        .id;
        let agent_addr = crate::messages::addr_of(&core, &core.mirror.panes["block:91"]);
        let agent_msg_id = core
            .store
            .insert_message(&crate::store::Message {
                from_addr: "me".into(),
                to_addr: agent_addr,
                to_block: Some("block:91".into()),
                docket: Some(d),
                body: "Check the tests".into(),
                status: "delivered".into(),
                created_at: crate::time::now_ms(),
                ..Default::default()
            })
            .unwrap();
        (ask_id, agent_msg_id)
    };

    // 1. Agent trying to answer the owner's gate ask (no block) -> 403 on socket and loopback.
    let ask_reply = json!({ "body": "", "choice": "Open PR" }).to_string();
    for (label, res) in [
        ("socket", post(&agent_hub.sock, &format!("/api/messages/{ask_id}/reply"), &ask_reply).await),
        ("loopback", post_http(agent_hub.http_addr, &format!("/api/messages/{ask_id}/reply"), &ask_reply).await),
    ] {
        let (st, resp) = res;
        assert_eq!(st, 403, "{label}: agent must not answer owner ask: {resp}");
        assert!(resp.contains(want_msg) && resp.contains(r#""code":"forbidden""#), "{label}: {resp}");
    }
    assert!(crate::messages::answer_to(&agent_hub.shared.lock(), ask_id).is_none(), "gate ask must remain unanswered");

    // 2. Agent replying to a message addressed to its own pane -> passes (200).
    let own_reply = json!({ "body": "On it", "block": "block:91" }).to_string();
    let (st, resp) = post(&agent_hub.sock, &format!("/api/messages/{agent_msg_id}/reply"), &own_reply).await;
    assert_eq!(st, 200, "agent must still reply to its own message: {resp}");

    // 4. Owner's plain shell answering the owner's gate ask -> passes (200) and records answer.
    let mut other = std::process::Command::new("sleep").arg("30").spawn().unwrap();
    let plain_hub = Hub::new(other.id()).await;
    let plain_ask = {
        let mut core = plain_hub.shared.lock();
        let d = core.open(&crate::hub::Who::Owner, "gate", json!({})).unwrap();
        crate::messages::ask(&mut core, &d, "Open PR?", "Open PR authorizes pushing...", vec!["Open PR".into(), "Discard".into()], json!({ "ask": "open" })).unwrap().id
    };
    let (st, resp) = post(&plain_hub.sock, &format!("/api/messages/{plain_ask}/reply"), &ask_reply).await;
    let _ = other.kill();
    let _ = other.wait();
    assert_eq!(st, 200, "owner must answer own ask: {resp}");
    let ans = crate::messages::answer_to(&plain_hub.shared.lock(), plain_ask).expect("owner answer recorded");
    assert_eq!(ans.choice.as_deref(), Some("Open PR"));
    assert_eq!(ans.from_addr, "me");
}

/// Review's owner routes: `POST /api/review/retry` is matched
/// by `Guarded::OwnerGate`, while `POST /api/review/post` goes through caller
/// classification and `asker` so a PR's checker can still post under `auto`.
#[test]
fn r2_review_owner_routes_are_guarded_by_owner_gate() {
    for (m, p, want) in [
        (Method::POST, "/api/review/post", None),
        (Method::POST, "/api/review/post/", None),
        (Method::POST, "/api/review/retry", Some(Guarded::OwnerGate)),
        (Method::POST, "/api/review/retry/", Some(Guarded::OwnerGate)),
        (Method::GET, "/api/review/post", None),
        (Method::GET, "/api/review/retry", None),
        (Method::POST, "/api/review/preview", None),
    ] {
        assert_eq!(guarded(&m, p), want, "{m} {p}");
    }
    assert!(needs_caller_classification(&Method::POST, "/api/review/post"));
    assert!(needs_caller_classification(&Method::POST, "/api/review/post/"));
}

/// An agent-descended caller
/// cannot answer an owner ask or Build decision through `POST /api/dockets/{id}/compose`
/// `/decide` or `POST /api/dockets/{id}/proposals/{n}`, on socket or loopback,
/// while the owner can still `/decide` and an agent can still compose a plain note.
#[tokio::test(flavor = "multi_thread")]
async fn r3_1_agent_cannot_decide_through_compose_or_proposals() {
    let want_msg = "An agent can't answer for you; you do";
    let agent_hub = Hub::new(std::process::id()).await;
    let (d, ask_id, build_ask_id) = {
        let mut core = agent_hub.shared.lock();
        let d = core.open(&crate::hub::Who::Owner, "gate", json!({})).unwrap();
        let id1 = crate::messages::ask(&mut core, &d, "Open PR?", "Open PR authorizes pushing...", vec!["Open PR".into(), "Discard".into()], json!({})).unwrap().id;
        let id2 =
            crate::messages::ask(&mut core, &d, "Which store?", "Pick one", vec!["SQLite".into(), "Postgres".into()], json!({ "ask": "D2", "protocol": "build" })).unwrap().id;
        (d, id1, id2)
    };

    // Socket compose `/decide #<n> Open PR` -> 403, ask stays unanswered.
    let (st, resp) = post(&agent_hub.sock, &format!("/api/dockets/{d}/compose"), &json!({ "text": format!("/decide #{ask_id} Open PR") }).to_string()).await;
    assert_eq!(st, 403, "socket compose /decide must be refused: {resp}");
    assert!(resp.contains(want_msg), "{resp}");
    assert!(crate::messages::answer_to(&agent_hub.shared.lock(), ask_id).is_none());

    // Loopback compose `/decide D2 Postgres` -> 403, Build decision stays unanswered.
    let (st, resp) = post_http(agent_hub.http_addr, &format!("/api/dockets/{d}/compose"), &json!({ "text": "/decide D2 Postgres" }).to_string()).await;
    assert_eq!(st, 403, "loopback compose /decide D2 must be refused: {resp}");
    assert!(resp.contains(want_msg), "{resp}");
    assert!(crate::messages::answer_to(&agent_hub.shared.lock(), build_ask_id).is_none());

    // `POST /api/dockets/{id}/proposals/{n}` -> 403 on socket and loopback.
    for (label, res) in [
        ("socket", post(&agent_hub.sock, &format!("/api/dockets/{d}/proposals/1"), &json!({ "action": "apply" }).to_string()).await),
        ("loopback", post_http(agent_hub.http_addr, &format!("/api/dockets/{d}/proposals/1"), &json!({ "action": "apply" }).to_string()).await),
    ] {
        let (st, resp) = res;
        assert_eq!(st, 403, "{label} proposals must be refused for agents: {resp}");
        assert!(resp.contains(want_msg), "{label}: {resp}");
    }

    // Ordinary compose note from an agent is still allowed (not 403).
    let (st, resp) = post(&agent_hub.sock, &format!("/api/dockets/{d}/compose"), &json!({ "text": "finished checking tests" }).to_string()).await;
    assert_eq!(st, 200, "agent ordinary compose note must pass: {resp}");

    // Owner's plain shell can still compose `/decide`.
    let mut other = std::process::Command::new("sleep").arg("30").spawn().unwrap();
    let plain_hub = Hub::new(other.id()).await;
    let (pd, pask) = {
        let mut core = plain_hub.shared.lock();
        let d = core.open(&crate::hub::Who::Owner, "gate", json!({})).unwrap();
        let id = crate::messages::ask(&mut core, &d, "Open PR?", "body", vec!["Open PR".into(), "Discard".into()], json!({})).unwrap().id;
        (d, id)
    };
    let (st, resp) = post(&plain_hub.sock, &format!("/api/dockets/{pd}/compose"), &json!({ "text": format!("/decide #{pask} Open PR") }).to_string()).await;
    let _ = other.kill();
    let _ = other.wait();
    assert_eq!(st, 200, "owner compose /decide must succeed: {resp}");
    assert_eq!(crate::messages::answer_to(&plain_hub.shared.lock(), pask).and_then(|m| m.choice), Some("Open PR".into()));
}

/// Under `post = "auto"`, the PR's checker agent can
/// post via `POST /api/review/post` (200), while a non-checker agent (even if it
/// omits `block`) is refused, and `POST /api/review/retry` stays gated by
/// `OwnerGate`.
#[tokio::test(flavor = "multi_thread")]
async fn r3_2_review_post_allows_checker_under_auto_and_refuses_other_agents() {
    use std::os::unix::fs::PermissionsExt;

    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let hub = Hub::new(std::process::id()).await;
    let wt = hub._dir.0.join("wt");
    let round_dir = wt.join(".tmp/rounds/1");
    std::fs::create_dir_all(&round_dir).unwrap();
    let draft = json!({
        "event": "APPROVE",
        "verdict": "Looks good.",
        "findings": [],
        "merge_risk": {
            "alignment": { "verdict": "good", "gaps": [] },
            "impact": { "verdict": "small", "gaps": [] },
            "verification": { "verdict": "good", "gaps": [] },
            "rollback_cost": { "verdict": "low", "gaps": [] },
            "error_detection": { "verdict": "good", "gaps": [] }
        }
    });
    std::fs::write(round_dir.join("review.verified.json"), serde_json::to_string_pretty(&draft).unwrap()).unwrap();

    let gh = hub._dir.0.join("gh");
    let stub = r#"#!/bin/sh
case "$*" in
  'api user --jq .login') echo "you" ;;
  'api --paginate'*) ;;
  'pr view'*) echo '{"headRefOid":"532aff7","state":"OPEN"}' ;;
  'pr diff'*) ;;
  'api -X POST repos/acme/api/pulls/1/reviews --input -')
    cat >/dev/null
    echo '{"id":42,"state":"APPROVED","html_url":"https://github.com/acme/api/pull/1#pullrequestreview-42"}'
    ;;
  *) exit 1 ;;
esac
"#;
    std::fs::write(&gh, stub).unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let _gh_guard = crate::settings::EnvGuard::set(&[("WH_GH", Some(gh.as_path()))]);

    let key = "acme/api#1";
    {
        let cfg = crate::review::config::from_value(crate::review::config::path(), json!({ "repos": { "acme/api": { "checkout": wt, "post": "auto" } } })).unwrap();
        let rm = std::fs::metadata(crate::review::config::path()).and_then(|m| m.modified()).ok();
        let sm = crate::settings::mtime();
        let mut core = hub.shared.lock();
        core.review.config = Some((std::sync::Arc::new(cfg), rm, sm));
        let mut pr = crate::review::pr::Pr {
            repo: "acme/api".into(),
            pr: 1,
            state: "reviewing".into(),
            phase: Some("checking".into()),
            round: 1,
            round_head: Some("532aff7".into()),
            head: Some("532aff7".into()),
            worktree: Some(wt.display().to_string()),
            checker_block: Some("block:other".into()),
            engine: Some("legacy".into()),
            ..Default::default()
        };
        crate::review::save(&mut core, &mut pr).unwrap();
    }

    // Preview first so a digest is recorded for the post.
    let (st, resp) = post(&hub.sock, "/api/review/preview", &json!({ "key": key, "block": "block:91" }).to_string()).await;
    assert_eq!(st, 200, "preview failed: {resp}");

    // 1. A non-checker agent (with its block or omitting block) is refused.
    for body in [json!({ "key": key, "block": "block:91" }).to_string(), json!({ "key": key }).to_string()] {
        let (st, resp) = post(&hub.sock, "/api/review/post", &body).await;
        assert_ne!(st, 200, "non-checker agent must not post ({body}): {resp}");
        assert!(resp.contains("only api#1's checker, or you, can post its review"), "unexpected refusal for {body} ({st}): {resp}");
    }

    // 2. Make block:91 the PR's checker: posting under `auto` succeeds (200).
    {
        let mut core = hub.shared.lock();
        let mut pr = crate::review::get(&core, key).unwrap().unwrap();
        pr.checker_block = Some("block:91".into());
        crate::review::save(&mut core, &mut pr).unwrap();
    }
    let (st, resp) = post(&hub.sock, "/api/review/post", &json!({ "key": key, "block": "block:91" }).to_string()).await;
    assert_eq!(st, 200, "checker must post under auto: {resp}");
    assert!(resp.contains("\"review_id\":42"), "{resp}");

    // 3. `POST /api/review/retry` stays gated by `OwnerGate`.
    let (st, resp) = post(&hub.sock, "/api/review/retry", &json!({ "key": key, "block": "block:91" }).to_string()).await;
    assert_eq!(st, 403, "retry must stay gated: {resp}");
    assert!(resp.contains(AGENT_OWNER_GATE.trim_end_matches('.')), "{resp}");
}

/// An agent caller without `block` (or with a forged
/// block) is never recorded or obeyed as `me` on `/api/messages`, `/reply`,
/// `/note`, `/send`, or `/compose` (`/task`, `@agent`, notes, `/ask`). Its
/// sender is its verified pane, or 403 if it has no live agent pane. An agent
/// with its block still works as itself, and owner callers are unchanged.
#[tokio::test(flavor = "multi_thread")]
async fn r3_4_agent_cannot_impersonate_owner_on_messages_notes_send_or_compose() {
    let hub = Hub::new(std::process::id()).await;
    let (d, orig_from_owner, agent_addr, target_addr) = {
        let mut core = hub.shared.lock();
        let d = core.open(&crate::hub::Who::Owner, "thread", json!({})).unwrap();
        // Second live agent pane as a recipient for `/api/messages`.
        let mut peer_pane = crate::mirror::Pane::new("session:wh", "block:93");
        peer_pane.label = "D-13".into();
        peer_pane.records.insert(String::new(), crate::mirror::Record { state: "idle".into(), app: Some("claude-code".into()), ..Default::default() });
        core.mirror.panes.insert("block:93".into(), peer_pane);
        let agent_addr = crate::messages::addr_of(&core, &core.mirror.panes["block:91"]);
        let target_addr = crate::messages::addr_of(&core, &core.mirror.panes["block:93"]);
        let n = core
            .store
            .insert_message(&crate::store::Message {
                from_addr: "me".into(),
                to_addr: agent_addr.clone(),
                to_block: Some("block:91".into()),
                docket: Some(d.clone()),
                body: "Which store?".into(),
                options: vec!["SQLite".into(), "Postgres".into()],
                status: "delivered".into(),
                created_at: crate::time::now_ms(),
                ..Default::default()
            })
            .unwrap();
        (d, n, agent_addr, target_addr)
    };

    // 1. An agent replies with NO `block` to a message from `me` -> recorded from agent's pane, never `me`.
    let (st, resp) = post(&hub.sock, &format!("/api/messages/{orig_from_owner}/reply"), &json!({ "body": "go with Postgres", "choice": "Postgres" }).to_string()).await;
    assert_eq!(st, 200, "agent reply with no block must attribute to its pane: {resp}");
    let r = crate::messages::answer_to(&hub.shared.lock(), orig_from_owner).expect("reply recorded");
    assert_eq!(r.from_addr, agent_addr, "reply must come from agent's pane, never me: {resp}");
    assert_eq!(r.to_addr, "me");

    // 2. Agent sends `POST /api/messages` with NO `block` -> recorded from agent's pane, never `me`.
    let (st, resp) = post(&hub.sock, "/api/messages", &json!({ "to": target_addr, "body": "ping from agent" }).to_string()).await;
    assert_eq!(st, 200, "agent message with no block must attribute to its pane: {resp}");
    assert!(resp.contains(&format!("\"from\":\"{agent_addr}\"")), "message must come from agent's pane, not me: {resp}");

    // 3. Agent posts `POST /api/dockets/{id}/note` with NO `block` -> docket entry author is agent, never owner.
    let (st, resp) = post(&hub.sock, &format!("/api/dockets/{d}/note"), &json!({ "body": "agent note no block" }).to_string()).await;
    assert_eq!(st, 200, "agent note with no block must attribute to its pane: {resp}");
    {
        let core = hub.shared.lock();
        let entries = core.store.entries(&d).unwrap();
        let last = entries.last().unwrap().entry().unwrap();
        assert_eq!(last.body.as_deref(), Some("agent note no block"));
        assert_eq!(last.actor.typ, "agent", "note must be by agent, got {:?}", last.actor);
        assert_eq!(last.actor.extra.get("block"), Some(&json!("block:91")), "note must name block:91, got {:?}", last.actor);
    }

    // 4. Agent composes a plain note -> docket entry author is agent, never owner.
    let (st, resp) = post(&hub.sock, &format!("/api/dockets/{d}/compose"), &json!({ "text": "agent compose note" }).to_string()).await;
    assert_eq!(st, 200, "agent compose note must attribute to its pane: {resp}");
    {
        let core = hub.shared.lock();
        let entries = core.store.entries(&d).unwrap();
        let last = entries.last().unwrap().entry().unwrap();
        assert_eq!(last.body.as_deref(), Some("agent compose note"));
        assert_eq!(last.actor.typ, "agent", "compose note must be by agent, got {:?}", last.actor);
        assert_eq!(last.actor.extra.get("block"), Some(&json!("block:91")), "compose note must name block:91, got {:?}", last.actor);
    }

    // 5. Agent calling `/api/dockets/{id}/send`, compose `/task`, or compose `@D-12` -> refused 403.
    let (st, resp) = post(&hub.sock, &format!("/api/dockets/{d}/send"), &json!({ "text": "do this" }).to_string()).await;
    assert_eq!(st, 403, "agent /send must be refused 403: {resp}");
    let (st, resp) = post(&hub.sock, &format!("/api/dockets/{d}/compose"), &json!({ "text": "/task ship it" }).to_string()).await;
    assert_eq!(st, 403, "agent compose /task must be refused 403: {resp}");
    let (st, resp) = post(&hub.sock, &format!("/api/dockets/{d}/compose"), &json!({ "text": "@D-12 ship it" }).to_string()).await;
    assert_eq!(st, 403, "agent compose @agent must be refused 403: {resp}");

    // 6. Agent WITH its own block still sends and notes as itself.
    let (st, resp) = post(&hub.sock, "/api/messages", &json!({ "to": target_addr, "body": "with block", "block": "block:91" }).to_string()).await;
    assert_eq!(st, 200, "agent message with block must pass: {resp}");
    assert!(resp.contains(&format!("\"from\":\"{agent_addr}\"")), "{resp}");
    let (st, resp) = post(&hub.sock, &format!("/api/dockets/{d}/note"), &json!({ "body": "with block", "block": "block:91" }).to_string()).await;
    assert_eq!(st, 200, "agent note with block must pass: {resp}");

    // 7. Agent classified by process ancestry whose pane no longer has a live agent record -> 403 AGENT_NEEDS_PANE.
    {
        let mut core = hub.shared.lock();
        core.mirror.panes.get_mut("block:91").unwrap().records.clear();
        core.agents.by_block.insert("block:91".into(), crate::agents::Tracked::on_for_test(&d, "claude-code"));
    }
    let want_pane = "an agent's message needs its pane (REX_BLOCK)";
    for (label, path, body) in [
        ("messages", "/api/messages".to_string(), json!({ "to": target_addr, "body": "orphan" }).to_string()),
        ("reply", format!("/api/messages/{orig_from_owner}/reply"), json!({ "body": "orphan reply" }).to_string()),
        ("note", format!("/api/dockets/{d}/note"), json!({ "body": "orphan note" }).to_string()),
        ("compose note", format!("/api/dockets/{d}/compose"), json!({ "text": "orphan compose" }).to_string()),
    ] {
        let (st, resp) = post(&hub.sock, &path, &body).await;
        assert_eq!(st, 403, "{label} without live agent pane must 403: {resp}");
        assert!(resp.contains(want_pane), "{label}: {resp}");
    }

    // 8. Owner caller (not under an agent pane) is unchanged: notes and compose /task work as owner.
    let mut other = std::process::Command::new("sleep").arg("30").spawn().unwrap();
    let plain_hub = Hub::new(other.id()).await;
    let pd = plain_hub.shared.lock().open(&crate::hub::Who::Owner, "owner", json!({})).unwrap();
    let (st, resp) = post(&plain_hub.sock, &format!("/api/dockets/{pd}/note"), &json!({ "body": "owner note" }).to_string()).await;
    assert_eq!(st, 200, "owner note must succeed: {resp}");
    let (st, resp) = post(&plain_hub.sock, &format!("/api/dockets/{pd}/compose"), &json!({ "text": "/task build it" }).to_string()).await;
    let _ = other.kill();
    let _ = other.wait();
    assert_eq!(st, 200, "owner compose /task must succeed: {resp}");
    {
        let core = plain_hub.shared.lock();
        let entries = core.store.entries(&pd).unwrap();
        let last = entries.last().unwrap().entry().unwrap();
        assert_eq!(last.actor.typ, "person", "owner note must stay person, got {:?}", last.actor);
    }
}

/// One HTTP request with arbitrary method over the Unix socket.
async fn req_sock(sock: &std::path::Path, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut s = tokio::net::UnixStream::connect(sock).await.unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nhost: 127.0.0.1:7500\r\nx-wheelhouse: 1\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    let status = out.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    (status, out)
}

/// One HTTP request with arbitrary method over loopback TCP.
async fn req_http(addr: SocketAddr, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nhost: 127.0.0.1:{}\r\nx-wheelhouse: 1\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        addr.port(),
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    let status = out.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    (status, out)
}

/// Seed a worker and an uncertain delivery on `shared` for the delivery tests below.
fn seed_worker_and_delivery(shared: &Shared) -> (String, String, String) {
    let worker_id = crate::control::store::new_id();
    let binding_id = crate::control::store::new_id();
    let delivery_id = crate::control::store::new_id();
    let now = crate::time::now_ms();
    let core = shared.lock();
    let c = core.store.conn();
    let grant = json!({ "revision": 1, "roles": [], "max_slots": 0, "trust": "owner" }).to_string();
    c.execute(
        "INSERT INTO exec_workers (worker_id, kind, label, enrollment, state, grant_json, created_at, updated_at) VALUES (?1, 'host', 'studio-b', 1, 'active', ?2, ?3, ?3)",
        rusqlite::params![worker_id.hex(), grant, now],
    )
    .unwrap();
    c.execute(
        "INSERT INTO exec_deliveries (delivery_id, binding_id, generation, kind, text_digest, state, created_at, updated_at) VALUES (?1, ?2, 1, 'send', 'sha256:abc', 'uncertain', ?3, ?3)",
        rusqlite::params![delivery_id.hex(), binding_id.hex(), now],
    )
    .unwrap();
    (worker_id.hex(), binding_id.hex(), delivery_id.hex())
}

/// Fleet v2 owner routes (`PUT`/`DELETE /api/v1/pools/{name}`,
/// `POST /api/v1/workers/invites`, `POST /api/v1/workers/{w}/commands`, and
/// `POST /api/v1/bindings/{b}/deliveries/{d}/resolve`) refuse agents with 403
/// on socket and loopback, allow the owner (200/201), and leave
/// `POST /api/v1/runs/{run}/commands` open.
#[tokio::test(flavor = "multi_thread")]
async fn r3_5_fleet_v2_owner_routes_refuse_agents_and_allow_owner() {
    let agent_hub = Hub::new(std::process::id()).await;
    let (wid, bid, did) = seed_worker_and_delivery(&agent_hub.shared);

    let put_body = json!({ "command_id": crate::control::store::new_id().hex(), "description": "gpu pool" }).to_string();
    let del_body = json!({ "command_id": crate::control::store::new_id().hex(), "expected_revision": 1 }).to_string();
    let inv_body = json!({ "label": "worker-1", "kind": "host" }).to_string();
    let wcmd_body = json!({ "command_id": crate::control::store::new_id().hex(), "action": "drain", "expected_enrollment": 1 }).to_string();
    let res_body = "{}".to_string();
    let dlv_body = json!({ "command_id": crate::control::store::new_id().hex(), "kind": "message", "text": "push it" }).to_string();
    let tok_body = json!({ "label": "agent-attempt" }).to_string();
    let adopt_body = json!({ "block": "block:hand-1", "docket": "D-1" }).to_string();

    let routes = [
        ("PUT", "/api/v1/pools/gpu".to_string(), put_body.clone()),
        ("DELETE", "/api/v1/pools/gpu".to_string(), del_body.clone()),
        ("POST", "/api/v1/workers/invites".to_string(), inv_body.clone()),
        ("POST", format!("/api/v1/workers/{wid}/commands"), wcmd_body.clone()),
        ("POST", format!("/api/v1/workers/{wid}/adopt"), adopt_body.clone()),
        ("POST", "/api/v1/auth/tokens".to_string(), tok_body.clone()),
        ("GET", "/api/v1/auth/tokens".to_string(), String::new()),
        ("POST", format!("/api/v1/bindings/{bid}/deliveries/{did}/resolve"), res_body.clone()),
        // Typing into a remote agent's pane is the fleet's /send.
        ("POST", format!("/api/v1/bindings/{bid}/deliveries"), dlv_body.clone()),
    ];

    // 1. Agent caller is refused 403 on both socket and loopback.
    for (method, path, body) in &routes {
        for (via, (st, resp)) in [("socket", req_sock(&agent_hub.sock, method, path, body).await), ("loopback", req_http(agent_hub.http_addr, method, path, body).await)] {
            assert_eq!(st, 403, "{via} {method} {path} must refuse agent: {resp}");
            assert!(resp.contains(AGENT_OWNER_GATE), "{via} {method} {path}: {resp}");
        }
    }

    // 2. `POST /api/v1/runs/{run}/commands` stays open for agents (not middleware 403).
    let run_id = crate::control::store::new_id().hex();
    let run_cmd = json!({ "command_id": crate::control::store::new_id().hex(), "action": "cancel", "expected_revision": 1 }).to_string();
    let (st, resp) = req_sock(&agent_hub.sock, "POST", &format!("/api/v1/runs/{run_id}/commands"), &run_cmd).await;
    assert_ne!(st, 403, "runs commands must stay open for agents: {resp}");

    // 3. Owner caller (plain shell process) gets 200/201 on every route.
    let mut other = std::process::Command::new("sleep").arg("30").spawn().unwrap();
    let owner_hub = Hub::new(other.id()).await;
    let (owid, obid, odid) = seed_worker_and_delivery(&owner_hub.shared);

    let (st, resp) = req_sock(&owner_hub.sock, "PUT", "/api/v1/pools/gpu", &put_body).await;
    assert_eq!(st, 200, "owner PUT pool must succeed: {resp}");
    let (st, resp) = req_sock(&owner_hub.sock, "DELETE", "/api/v1/pools/gpu", &del_body).await;
    assert_eq!(st, 200, "owner DELETE pool must succeed: {resp}");
    let (st, resp) = req_sock(&owner_hub.sock, "POST", "/api/v1/workers/invites", &inv_body).await;
    assert_eq!(st, 201, "owner POST worker invite must succeed: {resp}");
    let (st, resp) = req_sock(&owner_hub.sock, "POST", &format!("/api/v1/workers/{owid}/commands"), &wcmd_body).await;
    assert_eq!(st, 200, "owner POST worker command must succeed: {resp}");
    let owner_docket = {
        let mut core = owner_hub.shared.lock();
        core.store.conn().execute("UPDATE exec_workers SET features = '[\"unmanaged.v1\"]' WHERE worker_id = ?1", [&owid]).unwrap();
        core.open(&crate::hub::Who::Owner, "adopt target", json!({})).unwrap()
    };
    let owner_adopt = json!({ "block": "block:hand-1", "docket": owner_docket }).to_string();
    let (st, resp) = req_sock(&owner_hub.sock, "POST", &format!("/api/v1/workers/{owid}/adopt"), &owner_adopt).await;
    assert_eq!(st, 200, "owner POST worker adopt must succeed: {resp}");
    let (st, resp) = req_sock(&owner_hub.sock, "POST", &format!("/api/v1/bindings/{obid}/deliveries/{odid}/resolve"), &res_body).await;
    let (dst, dresp) = req_sock(&owner_hub.sock, "POST", &format!("/api/v1/bindings/{obid}/deliveries"), &dlv_body).await;
    let _ = other.kill();
    let _ = other.wait();
    assert_eq!(st, 200, "owner POST delivery resolve must succeed: {resp}");
    assert_ne!(dst, 403, "the owner may type into a remote pane: {dresp}");
}

/// Admin routes refuse classified agent callers with
/// 403 while workflow routes stay open to agents.
#[tokio::test(flavor = "multi_thread")]
async fn m4_q_admin_routes_refuse_agents_and_keep_workflow_routes_open() {
    let hub = Hub::new(std::process::id()).await;
    let d = hub.shared.lock().open(&crate::hub::Who::Owner, "admin test", json!({})).unwrap();

    let admin_routes = [
        "/api/hub/stop",
        "/api/keys/rotate",
        "/api/setup/secret",
        "/api/setup/hooks",
        "/api/setup/skill",
        "/api/setup/memory/model",
        "/api/setup/tailnet",
        "/api/setup/push/unsubscribe",
        "/api/push/subscribe",
        "/api/push/unsubscribe",
        "/api/import/rex-reviewer",
        "/api/team/create",
        "/api/team/invite",
        "/api/team/join",
        "/api/team/share",
        "/api/team/new",
        "/api/team/role",
        "/api/team/remove",
        "/api/team/outbox/1",
        "/api/team/sync",
        "/api/team/dockets/D-1/follow",
        "/api/team/dockets/D-1/people",
        "/api/team/dockets/D-1/trust",
        "/api/v1/worker/enroll",
        "/api/v1/worker/leave",
        "/api/v1/worker/rotate",
    ];

    for path in admin_routes {
        let (st, resp) = post(&hub.sock, path, "{}").await;
        assert_eq!(st, 403, "agent POST {path} must be refused 403: {resp}");
        assert!(resp.contains("An agent can't change the hub's setup; you do"), "unexpected refusal for {path}: {resp}");
    }

    // Workflow routes kept open to agents (not refused with 403 by peer middleware).
    let (st, resp) = post(&hub.sock, &format!("/api/dockets/{d}/set"), &json!({ "status": "in_progress" }).to_string()).await;
    assert_eq!(st, 200, "agent POST /api/dockets/{{id}}/set must stay open: {resp}");
    for (path, body) in [
        ("/api/build/start", json!({})),
        ("/api/build/discard", json!({ "docket": d })),
        ("/api/review/pickup", json!({ "key": "bad" })),
        ("/api/review/check", json!({})),
        ("/api/review/dismiss", json!({ "key": "bad" })),
    ] {
        let (st, resp) = post(&hub.sock, path, &body.to_string()).await;
        assert_ne!(st, 403, "agent POST {path} must stay open: {resp}");
    }

    // Owner caller is not refused 403 on admin routes.
    let mut other = std::process::Command::new("sleep").arg("30").spawn().unwrap();
    let owner_hub = Hub::new(other.id()).await;
    let (st_w, resp_w) = post(&owner_hub.sock, "/api/v1/worker/leave", "{}").await;
    let _ = other.kill();
    let _ = other.wait();
    assert_ne!(st_w, 403, "owner POST /api/v1/worker/leave must not 403: {resp_w}");
}

/// Older routes (`set_intent`, `artifacts_attach`, `share`, `share_stop`) never
/// trust a self-reported `block` from a classified agent, and
/// `POST /api/messages/{n}/done` lets an agent close only its own non-owner
/// messages and never the owner's asks.
#[tokio::test(flavor = "multi_thread")]
async fn m4_q_older_routes_attribute_agents_and_messages_done_protects_owner_asks() {
    use base64::Engine;

    let hub = Hub::new(std::process::id()).await;
    let (d, ask_to_owner, msg_to_peer, msg_to_self, msg_from_self_to_peer) = {
        let mut core = hub.shared.lock();
        let d = core.open(&crate::hub::Who::Owner, "item5", json!({})).unwrap();
        let mut peer_pane = crate::mirror::Pane::new("session:wh", "block:93");
        peer_pane.label = "D-13".into();
        peer_pane.records.insert(String::new(), crate::mirror::Record { state: "idle".into(), app: Some("claude-code".into()), ..Default::default() });
        core.mirror.panes.insert("block:93".into(), peer_pane);
        let self_addr = crate::messages::addr_of(&core, &core.mirror.panes["block:91"]);
        let peer_addr = crate::messages::addr_of(&core, &core.mirror.panes["block:93"]);
        let m_ask = core
            .store
            .insert_message(&crate::store::Message {
                from_addr: self_addr.clone(),
                from_block: Some("block:91".into()),
                to_addr: "me".into(),
                docket: Some(d.clone()),
                body: "Open PR?".into(),
                options: vec!["Open".into(), "Wait".into()],
                status: "open".into(),
                created_at: crate::time::now_ms(),
                ..Default::default()
            })
            .unwrap();
        let m_other = core
            .store
            .insert_message(&crate::store::Message {
                from_addr: "me".into(),
                to_addr: peer_addr.clone(),
                to_block: Some("block:93".into()),
                docket: Some(d.clone()),
                body: "For peer".into(),
                status: "open".into(),
                created_at: crate::time::now_ms(),
                ..Default::default()
            })
            .unwrap();
        let m_to_self = core
            .store
            .insert_message(&crate::store::Message {
                from_addr: "me".into(),
                to_addr: self_addr.clone(),
                to_block: Some("block:91".into()),
                docket: Some(d.clone()),
                body: "For self".into(),
                status: "open".into(),
                created_at: crate::time::now_ms(),
                ..Default::default()
            })
            .unwrap();
        let m_from_self = core
            .store
            .insert_message(&crate::store::Message {
                from_addr: self_addr,
                from_block: Some("block:91".into()),
                to_addr: peer_addr,
                to_block: Some("block:93".into()),
                docket: Some(d.clone()),
                body: "From self to peer".into(),
                status: "open".into(),
                created_at: crate::time::now_ms(),
                ..Default::default()
            })
            .unwrap();
        (d, m_ask, m_other, m_to_self, m_from_self)
    };

    // 1. set_intent without block or with forged block -> agent's verified block:91, source "agent".
    let (st, resp) = post(&hub.sock, &format!("/api/dockets/{d}/intent"), &json!({ "body": "agent intent no block" }).to_string()).await;
    assert_eq!(st, 200, "agent intent must succeed: {resp}");
    {
        let core = hub.shared.lock();
        let last = core.store.entries(&d).unwrap().last().unwrap().entry().unwrap();
        assert_eq!(last.actor.typ, "agent", "intent actor must be agent, got {:?}", last.actor);
        assert_eq!(last.actor.extra.get("block"), Some(&json!("block:91")));
        assert_eq!(last.data["source"], "agent");
    }
    let (st, resp) = post(&hub.sock, &format!("/api/dockets/{d}/intent"), &json!({ "body": "agent intent forged", "block": "block:93" }).to_string()).await;
    assert_eq!(st, 200, "agent intent forged block must still attribute to block:91: {resp}");
    {
        let core = hub.shared.lock();
        let last = core.store.entries(&d).unwrap().last().unwrap().entry().unwrap();
        assert_eq!(last.actor.extra.get("block"), Some(&json!("block:91")));
        assert_eq!(last.data["source"], "agent");
    }

    // 2. artifacts_attach without block or with forged block -> agent's verified block:91, source "agent".
    let b64 = base64::engine::general_purpose::STANDARD.encode(b"hello artifact\n");
    let (st, resp) = post(&hub.sock, &format!("/api/dockets/{d}/artifacts"), &json!({ "name": "notes.txt", "content": b64, "block": "block:93" }).to_string()).await;
    assert_eq!(st, 200, "agent artifacts_attach must succeed: {resp}");
    {
        let core = hub.shared.lock();
        let last = core.store.entries(&d).unwrap().last().unwrap().entry().unwrap();
        assert_eq!(last.actor.typ, "agent", "artifact actor must be agent, got {:?}", last.actor);
        assert_eq!(last.actor.extra.get("block"), Some(&json!("block:91")));
        assert_eq!(last.data["source"], "agent");
    }

    // 4. share without block (or forged block) -> uses verified block:91, never fails "share from an agent's pane".
    let (st, resp) = post(&hub.sock, "/api/share", &json!({ "port": 1, "block": "block:93" }).to_string()).await;
    assert!(!resp.contains("share from an agent's pane"), "verified agent should resolve to block:91 ({st}): {resp}");

    // 5. messages_done: refuses owner's ask (even when sent by this agent) and peer's message;
    //    allows messages addressed to this agent or sent by this agent to another agent.
    let (st, resp) = post(&hub.sock, &format!("/api/messages/{ask_to_owner}/done"), "{}").await;
    assert_eq!(st, 403, "agent must never close owner's ask: {resp}");
    assert_eq!(hub.shared.lock().store.message(ask_to_owner).unwrap().unwrap().status, "open");

    let (st, resp) = post(&hub.sock, &format!("/api/messages/{msg_to_peer}/done"), "{}").await;
    assert_eq!(st, 403, "agent must not close another agent's message: {resp}");
    assert_eq!(hub.shared.lock().store.message(msg_to_peer).unwrap().unwrap().status, "open");

    let (st, resp) = post(&hub.sock, &format!("/api/messages/{msg_to_self}/done"), "{}").await;
    assert_eq!(st, 200, "agent may close a message addressed to it: {resp}");
    assert_eq!(hub.shared.lock().store.message(msg_to_self).unwrap().unwrap().status, "done");

    let (st, resp) = post(&hub.sock, &format!("/api/messages/{msg_from_self_to_peer}/done"), "{}").await;
    assert_eq!(st, 200, "agent may close a message it sent to a peer: {resp}");
    assert_eq!(hub.shared.lock().store.message(msg_from_self_to_peer).unwrap().unwrap().status, "done");

    // 6. Untraceable agent (no live agent record) -> refused 403 on all of them.
    {
        let mut core = hub.shared.lock();
        core.mirror.panes.get_mut("block:91").unwrap().records.clear();
        core.agents.by_block.insert("block:91".into(), crate::agents::Tracked::on_for_test(&d, "claude-code"));
    }
    for (label, path, body) in [
        ("intent", format!("/api/dockets/{d}/intent"), json!({ "body": "orphan intent" }).to_string()),
        ("artifacts", format!("/api/dockets/{d}/artifacts"), json!({ "name": "o.txt", "content": b64 }).to_string()),
        ("share", "/api/share".to_string(), json!({ "port": 1 }).to_string()),
        ("share_stop", "/api/share/stop".to_string(), json!({}).to_string()),
        ("messages_done", format!("/api/messages/{msg_to_self}/done"), "{}".to_string()),
    ] {
        let (st, resp) = post(&hub.sock, &path, &body).await;
        assert_eq!(st, 403, "untraceable agent on {label} must 403: {resp}");
    }

    // 7. Owner caller is unchanged: intent is person, artifact is you, and owner can close asks.
    let mut other = std::process::Command::new("sleep").arg("30").spawn().unwrap();
    let owner_hub = Hub::new(other.id()).await;
    let (od, owner_ask) = {
        let mut core = owner_hub.shared.lock();
        let od = core.open(&crate::hub::Who::Owner, "owner5", json!({})).unwrap();
        let m = core
            .store
            .insert_message(&crate::store::Message {
                from_addr: "wh/D-1".into(),
                to_addr: "me".into(),
                docket: Some(od.clone()),
                body: "Owner ask".into(),
                status: "open".into(),
                created_at: crate::time::now_ms(),
                ..Default::default()
            })
            .unwrap();
        (od, m)
    };
    let (st_i, resp_i) = post(&owner_hub.sock, &format!("/api/dockets/{od}/intent"), &json!({ "body": "owner intent" }).to_string()).await;
    let (st_a, resp_a) = post(&owner_hub.sock, &format!("/api/dockets/{od}/artifacts"), &json!({ "name": "a.txt", "content": b64 }).to_string()).await;
    let (st_d, resp_d) = post(&owner_hub.sock, &format!("/api/messages/{owner_ask}/done"), "{}").await;
    let _ = other.kill();
    let _ = other.wait();
    assert_eq!(st_i, 200, "owner intent: {resp_i}");
    assert_eq!(st_a, 200, "owner artifact: {resp_a}");
    assert_eq!(st_d, 200, "owner messages_done: {resp_d}");
    {
        let core = owner_hub.shared.lock();
        let entries = core.store.entries(&od).unwrap();
        let art = entries.last().unwrap().entry().unwrap();
        assert_eq!(art.actor.typ, "person");
        assert_eq!(art.data["source"], "you");
        let intent = entries[entries.len() - 2].entry().unwrap();
        assert_eq!(intent.actor.typ, "person");
        assert_eq!(intent.data["source"], "person");
        assert_eq!(core.store.message(owner_ask).unwrap().unwrap().status, "done");
    }
}

/// Memory write routes never trust a self-reported `block` from
/// a classified agent. `memory_accept` and `memory_keep` refuse agents with 403,
/// `memory_remember` and `memory_forget` attribute classified agents to their
/// verified pane (refusing untraceable agents with 403), and owner callers are
/// unchanged.
#[tokio::test(flavor = "multi_thread")]
async fn m4_q_r2_memory_routes_attribute_agents_and_refuse_owner_actions() {
    let hub = Hub::new(std::process::id()).await;
    let (owner_mem, agent_mem) = {
        let mut core = hub.shared.lock();
        let om = crate::memory::remember(
            &mut core,
            &crate::hub::Who::Owner,
            crate::memory::Write { repo: "acme/api".into(), body: "Owner accepted rule for memory attribution test.".into(), typ: Some("convention".into()), ..Default::default() },
        )
        .unwrap();
        let am = crate::memory::remember(
            &mut core,
            &crate::hub::Who::Agent { app: "claude-code".into(), block: "block:91".into(), session: None },
            crate::memory::Write { repo: "acme/api".into(), body: "Agent proposed note pending owner acceptance.".into(), typ: Some("gotcha".into()), ..Default::default() },
        )
        .unwrap();
        (om["id"].as_str().unwrap().to_string(), am["id"].as_str().unwrap().to_string())
    };

    // 1. Agent calling /api/memory with no block -> recorded as agent's verified pane (tier "agent"), never accepted/owner.
    let (st, resp) = post(&hub.sock, "/api/memory", &json!({ "repo": "acme/api", "body": "Agent note omitting block." }).to_string()).await;
    assert_eq!(st, 200, "agent memory_remember must succeed: {resp}");
    let body_json: serde_json::Value = serde_json::from_str(resp.split("\r\n\r\n").nth(1).unwrap_or("")).unwrap();
    assert_eq!(body_json["tier"], "agent", "agent remember without block must stay agent tier, never accepted: {body_json}");
    let created_id = body_json["id"].as_str().unwrap().to_string();
    {
        let core = hub.shared.lock();
        let mem = crate::memory::get(core.store.conn(), &created_id).unwrap().unwrap();
        assert_eq!(mem.tier, "agent");
        assert!(mem.actor.contains("claude-code") || mem.actor.contains("block:91"), "unexpected actor: {}", mem.actor);
    }

    // 2. Agent calling /api/memory/accept and /api/memory/keep with NO block -> refused 403.
    let (st, resp) = post(&hub.sock, "/api/memory/accept", &json!({ "id": agent_mem }).to_string()).await;
    assert_eq!(st, 403, "agent memory_accept without block must 403: {resp}");
    let (st, resp) = post(&hub.sock, "/api/memory/keep", &json!({ "id": agent_mem }).to_string()).await;
    assert_eq!(st, 403, "agent memory_keep without block must 403: {resp}");

    // 3. Agent calling /api/memory/forget on owner's accepted memory with NO block -> refused (never acts as owner).
    let (st, resp) = post(&hub.sock, "/api/memory/forget", &json!({ "id": owner_mem, "why": "stale" }).to_string()).await;
    assert_eq!(st, 400, "agent must not forget owner's accepted memory by omitting block: {resp}");
    // Agent forgetting its own memory without passing block still succeeds via its verified pane.
    let (st, resp) = post(&hub.sock, "/api/memory/forget", &json!({ "id": created_id, "why": "superseded" }).to_string()).await;
    assert_eq!(st, 200, "agent should forget its own memory via verified pane: {resp}");

    // 4. Untraceable agent (no live agent record) -> 403 on all 4 memory write routes.
    {
        let mut core = hub.shared.lock();
        let d = core.open(&crate::hub::Who::Owner, "mem-orphan", json!({})).unwrap();
        core.mirror.panes.get_mut("block:91").unwrap().records.clear();
        core.agents.by_block.insert("block:91".into(), crate::agents::Tracked::on_for_test(&d, "claude-code"));
    }
    for (label, path, body, want) in [
        ("remember", "/api/memory", json!({ "repo": "acme/api", "body": "orphan memory" }).to_string(), Some(AGENT_MEMORY_NEEDS_PANE)),
        ("forget", "/api/memory/forget", json!({ "id": agent_mem }).to_string(), Some(AGENT_MEMORY_NEEDS_PANE)),
        ("accept", "/api/memory/accept", json!({ "id": agent_mem }).to_string(), None),
        ("keep", "/api/memory/keep", json!({ "id": agent_mem }).to_string(), None),
    ] {
        let (st, resp) = post(&hub.sock, path, &body).await;
        assert_eq!(st, 403, "untraceable agent on memory {label} must 403: {resp}");
        if let Some(msg) = want {
            assert!(resp.contains(msg), "untraceable agent on memory {label} must use memory wording ({msg}): {resp}");
        }
    }

    // 5. Owner caller (plain shell) is unchanged: remember is accepted, accept & keep succeed.
    let mut other = std::process::Command::new("sleep").arg("30").spawn().unwrap();
    let owner_hub = Hub::new(other.id()).await;
    let (pending_id, pending_keep_id) = {
        let mut core = owner_hub.shared.lock();
        let a = crate::memory::remember(
            &mut core,
            &crate::hub::Who::Agent { app: "claude-code".into(), block: "block:91".into(), session: None },
            crate::memory::Write { repo: "acme/api".into(), body: "Pending for owner accept.".into(), ..Default::default() },
        )
        .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let k = crate::memory::remember(
            &mut core,
            &crate::hub::Who::Agent { app: "claude-code".into(), block: "block:91".into(), session: None },
            crate::memory::Write { repo: "acme/api".into(), body: "Pending for owner keep.".into(), ..Default::default() },
        )
        .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        (a, k)
    };
    let (st_r, resp_r) = post(&owner_hub.sock, "/api/memory", &json!({ "repo": "acme/api", "body": "Owner memory stays accepted." }).to_string()).await;
    let (st_a, resp_a) = post(&owner_hub.sock, "/api/memory/accept", &json!({ "id": pending_id }).to_string()).await;
    let (st_k, resp_k) = post(&owner_hub.sock, "/api/memory/keep", &json!({ "id": pending_keep_id }).to_string()).await;
    let _ = other.kill();
    let _ = other.wait();
    assert_eq!(st_r, 200, "owner remember: {resp_r}");
    assert!(resp_r.contains("\"tier\":\"accepted\""), "owner remember must stay accepted: {resp_r}");
    assert_eq!(st_a, 200, "owner accept: {resp_a}");
    assert_eq!(st_k, 200, "owner keep: {resp_k}");
}

/// Percent-encoded message ids on `POST /api/messages/{n}/reply`
/// cannot bypass the owner-reply guard, and `messages_reply` also enforces the
/// `to_addr == "me"` refusal inside the handler.
#[tokio::test(flavor = "multi_thread")]
async fn m4_q_r2_owner_reply_guard_blocks_percent_encoded_message_id() {
    let hub = Hub::new(std::process::id()).await;
    let n = {
        let mut core = hub.shared.lock();
        let d = core.open(&crate::hub::Who::Owner, "pct-reply", json!({})).unwrap();
        let self_addr = crate::messages::addr_of(&core, &core.mirror.panes["block:91"]);
        core.store
            .insert_message(&crate::store::Message {
                from_addr: self_addr,
                from_block: Some("block:91".into()),
                to_addr: "me".into(),
                docket: Some(d),
                body: "Merge?".into(),
                options: vec!["Yes".into(), "No".into()],
                status: "open".into(),
                created_at: crate::time::now_ms(),
                ..Default::default()
            })
            .unwrap()
    };
    let enc: String = n.to_string().bytes().map(|b| format!("%{b:02X}")).collect();
    let enc_lower: String = n.to_string().bytes().map(|b| format!("%{b:02x}")).collect();
    for path in [
        format!("/api/messages/{n}/reply"),
        format!("/api/messages/{enc}/reply"),
        format!("/api/messages/{enc_lower}/reply"),
        format!("/api/messages/+{n}/reply"),
        format!("/api/messages/0{n}/reply"),
    ] {
        let (st, resp) = post(&hub.sock, &path, &json!({ "choice": "Yes", "body": "Yes" }).to_string()).await;
        assert_eq!(st, 403, "agent POST {path} must be refused 403: {resp}");
        assert!(resp.contains(AGENT_OWNER_REPLY.trim_end_matches('.')), "agent POST {path}: {resp}");
    }
    let core = hub.shared.lock();
    assert_eq!(core.store.message(n).unwrap().unwrap().status, "open", "owner ask must stay open");
    assert!(core.store.messages_where("reply_to = ?1", [n]).unwrap().is_empty(), "no reply may be written to owner ask");
}

async fn get_sock_head(sock: &std::path::Path, path: &str) -> (u16, String) {
    let mut s = tokio::net::UnixStream::connect(sock).await.unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nhost: 127.0.0.1:7500\r\nconnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = vec![0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(3), s.read(&mut buf)).await.expect("socket GET response").unwrap();
    let out = String::from_utf8_lossy(&buf[..n]).into_owned();
    let status = out.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    (status, out)
}

async fn get_http_head(addr: SocketAddr, path: &str) -> (u16, String) {
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nhost: 127.0.0.1:{}\r\nconnection: close\r\n\r\n", addr.port());
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = vec![0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(3), s.read(&mut buf)).await.expect("http GET response").unwrap();
    let out = String::from_utf8_lossy(&buf[..n]).into_owned();
    let status = out.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    (status, out)
}

#[test]
fn s167_terminal_routes_are_guarded_and_classified() {
    let bid = "8a0c2e4a6c8e0a2c4e6a8c0e2a4c6e8b";
    for (m, p, want_guard, want_classify) in [
        (Method::POST, "/api/dockets/D-12/keys", Some(Guarded::Terminal), true),
        (Method::POST, "/api/dockets/D-12/keys/", Some(Guarded::Terminal), true),
        (Method::POST, "/api/dockets/D-12/terminal/input", Some(Guarded::Terminal), true),
        (Method::POST, "/api/dockets/D-12/terminal/input/", Some(Guarded::Terminal), true),
        (Method::GET, "/api/dockets/D-12/terminal/stream", Some(Guarded::Terminal), true),
        (Method::GET, "/api/dockets/D-12/terminal/stream/", Some(Guarded::Terminal), true),
        (Method::GET, "/api/dockets/D-12/terminal/ws", Some(Guarded::Terminal), true),
        (Method::GET, "/api/dockets/D-12/terminal/ws/", Some(Guarded::Terminal), true),
        (Method::POST, &format!("/api/v1/bindings/{bid}/keys"), Some(Guarded::Terminal), true),
        (Method::POST, &format!("/api/v1/bindings/{bid}/terminal/input"), Some(Guarded::Terminal), true),
        (Method::GET, &format!("/api/v1/bindings/{bid}/terminal/stream"), Some(Guarded::Terminal), true),
        (Method::GET, &format!("/api/v1/bindings/{bid}/terminal/ws"), Some(Guarded::Terminal), true),
        (Method::GET, "/api/dockets/D-12/keys", None, false),
        (Method::GET, "/api/dockets/D-12/terminal/input", None, false),
        (Method::POST, "/api/dockets/D-12/terminal/stream", None, false),
        (Method::POST, "/api/dockets/D-12/terminal/ws", None, false),
    ] {
        assert_eq!(guarded(&m, p), want_guard, "guarded({m}, {p})");
        assert_eq!(needs_caller_classification(&m, p), want_classify, "needs_caller_classification({m}, {p})");
    }
}

/// Phase 0 (S-167): an agent pane caller is refused with 403 on live
/// `/keys`, `/terminal/input`, and `GET /terminal/stream` requests on both
/// the Unix socket and loopback HTTP, while a non-agent owner caller passes
/// the middleware and reaches the route handler.
#[tokio::test(flavor = "multi_thread")]
async fn s167_agent_refused_on_terminal_keys_input_and_stream() {
    use axum::body::Body;
    use tower::ServiceExt;

    let agent_hub = Hub::new(std::process::id()).await;
    let d = {
        let mut core = agent_hub.shared.lock();
        core.open(&crate::hub::Who::Owner, "term-guard", json!({ "protocol": "agent" })).unwrap()
    };

    // 1. Agent caller over Unix socket -> 403 on /keys, /terminal/input, /terminal/stream.
    let (st, resp) = post(&agent_hub.sock, &format!("/api/dockets/{d}/keys"), &json!({ "keys": ["escape"] }).to_string()).await;
    assert_eq!(st, 403, "socket agent /keys must 403: {resp}");
    assert!(resp.contains(AGENT_TERMINAL.trim_end_matches('.')), "{resp}");

    let (st, resp) = post(&agent_hub.sock, &format!("/api/dockets/{d}/terminal/input"), &json!({ "data": "ls\r" }).to_string()).await;
    assert_eq!(st, 403, "socket agent /terminal/input must 403: {resp}");
    assert!(resp.contains(AGENT_TERMINAL.trim_end_matches('.')), "{resp}");

    let (st, resp) = get_sock_head(&agent_hub.sock, &format!("/api/dockets/{d}/terminal/stream")).await;
    assert_eq!(st, 403, "socket agent /terminal/stream must 403: {resp}");
    assert!(resp.contains(AGENT_TERMINAL.trim_end_matches('.')), "{resp}");

    let (st, resp) = get_sock_head(&agent_hub.sock, &format!("/api/dockets/{d}/terminal/ws")).await;
    assert_eq!(st, 403, "socket agent /terminal/ws must 403: {resp}");
    assert!(resp.contains(AGENT_TERMINAL.trim_end_matches('.')), "{resp}");

    // 2. Agent caller over loopback HTTP -> 403 on all terminal routes.
    let (st, resp) = post_http(agent_hub.http_addr, &format!("/api/dockets/{d}/keys"), &json!({ "keys": ["escape"] }).to_string()).await;
    assert_eq!(st, 403, "loopback agent /keys must 403: {resp}");
    assert!(resp.contains(AGENT_TERMINAL.trim_end_matches('.')), "{resp}");

    let (st, resp) = post_http(agent_hub.http_addr, &format!("/api/dockets/{d}/terminal/input"), &json!({ "data": "ls\r" }).to_string()).await;
    assert_eq!(st, 403, "loopback agent /terminal/input must 403: {resp}");
    assert!(resp.contains(AGENT_TERMINAL.trim_end_matches('.')), "{resp}");

    let (st, resp) = get_http_head(agent_hub.http_addr, &format!("/api/dockets/{d}/terminal/stream")).await;
    assert_eq!(st, 403, "loopback agent /terminal/stream must 403: {resp}");
    assert!(resp.contains(AGENT_TERMINAL.trim_end_matches('.')), "{resp}");

    let (st, resp) = get_http_head(agent_hub.http_addr, &format!("/api/dockets/{d}/terminal/ws")).await;
    assert_eq!(st, 403, "loopback agent /terminal/ws must 403: {resp}");
    assert!(resp.contains(AGENT_TERMINAL.trim_end_matches('.')), "{resp}");

    // 3. Unix socket with OnSocket and missing Peer fails closed (403) on GET /terminal/stream too.
    let app = crate::server::router(agent_hub.shared.clone()).layer(axum::Extension(OnSocket));
    let req = axum::http::Request::builder().method("GET").uri(format!("/api/dockets/{d}/terminal/stream")).header("host", "127.0.0.1:7500").body(Body::empty()).unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN, "OnSocket without Peer must fail closed on /terminal/stream");

    // 4. Non-agent owner caller passes peer middleware (reaches handler -> 409 because no pane is bound to `d`, never 403).
    let mut other = std::process::Command::new("sleep").arg("30").spawn().unwrap();
    let owner_hub = Hub::new(other.id()).await;
    let pd = {
        let mut core = owner_hub.shared.lock();
        core.open(&crate::hub::Who::Owner, "term-owner", json!({ "protocol": "agent" })).unwrap()
    };
    let (st_k, resp_k) = post(&owner_hub.sock, &format!("/api/dockets/{pd}/keys"), &json!({ "keys": ["escape"] }).to_string()).await;
    let (st_i, resp_i) = post(&owner_hub.sock, &format!("/api/dockets/{pd}/terminal/input"), &json!({ "data": "ls\r" }).to_string()).await;
    let (st_s, resp_s) = get_sock_head(&owner_hub.sock, &format!("/api/dockets/{pd}/terminal/stream")).await;
    let _ = other.kill();
    let _ = other.wait();
    assert_eq!(st_k, 409, "owner /keys passes guard (409 no pane): {resp_k}");
    assert_eq!(st_i, 409, "owner /terminal/input passes guard (409 no pane): {resp_i}");
    assert_eq!(st_s, 409, "owner /terminal/stream passes guard (409 no pane): {resp_s}");
}
