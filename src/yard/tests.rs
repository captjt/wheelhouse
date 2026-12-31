//! End-to-end integration tests for the Yard connector (`wh yard serve`) and
//! sandbox worker (`wh worker serve --sandbox`) against a real Wheelhouse
//! control plane (`Plane`), real ML-DSA-65 keys, real TCP relay, real
//! `POST /v1/credential` server, and an in-process Yard API v0 server.

use super::api::*;
use super::connector::{ANN_OFFERS, ANN_RECEIPT_KEY, ANN_RECEIPT_PUBKEY, ConnectorConfig, LABEL_AFFINITY, LABEL_PROVIDER, PoolMapping};
use crate::control::enroll::{self, InviteRequest};
use crate::control::providers;
use crate::control::store as cs;
use crate::execution::ids::{BootId, OfferId, ProviderId, RunId};
use crate::execution::spec::{AgentApp, RunRequest};
use crate::hub::TestDir;
use crate::worker::journal::random_id;
use crate::worker::remote::tests::Plane;
use crate::worker::rex::{RexAdapter, RexSetting};
use crate::worker::sandbox::{self, CredRequest, IdleProbeBody, SandboxBootstrap, cred_req_lines};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

// ---- In-process Yard API v0 mock server (matches Yard openapi.json v0) -------

struct FakeYardState {
    token: String,
    templates: Vec<YardTemplate>,
    sandboxes: HashMap<String, FakeSandboxRec>,
    events: Vec<SandboxEvent>,
    next_seq: u64,
    start_queued: bool,
    notify: Arc<Notify>,
}

#[derive(Clone)]
struct FakeSandboxRec {
    sandbox: Sandbox,
    files: BTreeMap<String, Vec<u8>>,
    rev_num: u64,
}

#[derive(Clone)]
struct FakeYardServer {
    state: Arc<Mutex<FakeYardState>>,
    addr: SocketAddr,
    task: Arc<tokio::task::JoinHandle<()>>,
}

impl Drop for FakeYardServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl FakeYardServer {
    async fn start(token: &str, start_queued: bool) -> Self {
        let state = Arc::new(Mutex::new(FakeYardState {
            token: token.to_string(),
            templates: vec![YardTemplate {
                name: "rex-claude-wh".into(),
                description: Some("Wheelhouse Rex + Claude Code sandbox".into()),
                capabilities: TemplateCapabilities {
                    os: "linux".into(),
                    arch: "arm64".into(),
                    agents: vec!["claude".into()],
                    tools: vec!["git".into(), "node".into(), "rg".into()],
                },
                isolation: "gvisor".into(),
                max: 2,
                tasks: false,
                files: vec![
                    FileSlot { key: "receipt-seed".into(), required: true, containers: vec!["worker".into()] },
                    FileSlot { key: "bootstrap".into(), required: true, containers: vec!["worker".into()] },
                    FileSlot { key: "token".into(), required: false, containers: vec!["rex".into()] },
                    FileSlot { key: "oauth-token".into(), required: false, containers: vec!["rex".into()] },
                    FileSlot { key: "codex-auth".into(), required: false, containers: vec!["rex".into()] },
                ],
            }],
            sandboxes: HashMap::new(),
            events: Vec::new(),
            next_seq: 0,
            start_queued,
            notify: Arc::new(Notify::new()),
        }));
        let app = Router::new()
            .route("/v1/templates", get(yard_templates))
            .route("/v1/sandboxes", get(yard_list_sandboxes))
            .route("/v1/sandboxes/{name}", get(yard_get_sandbox).put(yard_put_sandbox).patch(yard_patch_sandbox).delete(yard_delete_sandbox))
            .route("/v1/sandboxes/{name}/files/{key}", put(yard_put_sandbox_file))
            .route("/v1/sandboxes/{name}/resume", post(yard_resume_sandbox))
            .route("/v1/events", get(yard_events))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = Arc::new(tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        }));
        Self { state, addr, task }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn transition(&self, name: &str, phase: Phase, kind: SandboxEventType) {
        let mut st = self.state.lock().unwrap();
        let rec = st.sandboxes.get_mut(name).expect("sandbox exists");
        rec.sandbox.phase = phase;
        if phase.has_pod() {
            rec.sandbox.position = None;
            rec.sandbox.volume = VolumeState::Kept;
            if kind == SandboxEventType::Resumed || rec.sandbox.generation == 0 {
                rec.sandbox.generation += 1;
            }
        }
        let sb = rec.sandbox.clone();
        st.next_seq += 1;
        let seq = st.next_seq;
        st.events.push(SandboxEvent {
            seq,
            at: crate::time::now_ms(),
            kind,
            sandbox: sb.name.clone(),
            uid: sb.uid.clone(),
            phase: sb.phase,
            generation: sb.generation,
            volume: sb.volume,
            revision: sb.revision.clone(),
            position: sb.position,
            reason: None,
        });
        st.notify.notify_waiters();
    }

    fn files_of(&self, name: &str) -> Option<BTreeMap<String, Vec<u8>>> {
        self.state.lock().unwrap().sandboxes.get(name).map(|r| r.files.clone())
    }

    fn sandbox_names(&self) -> Vec<String> {
        self.state.lock().unwrap().sandboxes.keys().cloned().collect()
    }

    fn phase_of(&self, name: &str) -> Option<Phase> {
        self.state.lock().unwrap().sandboxes.get(name).map(|r| r.sandbox.phase)
    }
}

fn check_yard_auth(st: &FakeYardState, headers: &HeaderMap) -> Result<(), Box<Response>> {
    let want = format!("Bearer {}", st.token);
    let got = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("");
    if got != want {
        return Err(Box::new((StatusCode::UNAUTHORIZED, Json(json!({ "error": { "code": "unauthorized", "message": "bad token" } }))).into_response()));
    }
    Ok(())
}

async fn yard_templates(State(st): State<Arc<Mutex<FakeYardState>>>, headers: HeaderMap) -> Response {
    let s = st.lock().unwrap();
    if let Err(r) = check_yard_auth(&s, &headers) {
        return *r;
    }
    Json(json!({ "templates": s.templates })).into_response()
}

fn parse_label_query(raw: Option<&str>) -> Vec<(String, String)> {
    let Some(q) = raw else { return vec![] };
    q.split('&')
        .filter_map(|p| p.strip_prefix("label="))
        .filter_map(|kv| {
            let decoded = kv.replace("%3D", "=").replace("%3d", "=");
            let (k, v) = decoded.split_once('=')?;
            Some((k.to_string(), v.to_string()))
        })
        .collect()
}

async fn yard_list_sandboxes(State(st): State<Arc<Mutex<FakeYardState>>>, headers: HeaderMap, req_uri: axum::http::Uri) -> Response {
    let s = st.lock().unwrap();
    if let Err(r) = check_yard_auth(&s, &headers) {
        return *r;
    }
    let filters = parse_label_query(req_uri.query());
    let sandboxes: Vec<Sandbox> = s
        .sandboxes
        .values()
        .filter(|r| r.sandbox.phase != Phase::Deleted)
        .filter(|r| filters.iter().all(|(k, v)| r.sandbox.labels.get(k) == Some(v)))
        .map(|r| r.sandbox.clone())
        .collect();
    Json(json!({ "sandboxes": sandboxes, "cursor": s.next_seq.to_string() })).into_response()
}

async fn yard_get_sandbox(State(st): State<Arc<Mutex<FakeYardState>>>, headers: HeaderMap, Path(name): Path<String>) -> Response {
    let s = st.lock().unwrap();
    if let Err(r) = check_yard_auth(&s, &headers) {
        return *r;
    }
    match s.sandboxes.get(&name) {
        Some(r) => Json(&r.sandbox).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({ "error": { "code": "not_found", "message": "missing" } }))).into_response(),
    }
}

async fn yard_put_sandbox(State(st): State<Arc<Mutex<FakeYardState>>>, headers: HeaderMap, Path(name): Path<String>, Json(spec): Json<Value>) -> Response {
    let mut s = st.lock().unwrap();
    if let Err(r) = check_yard_auth(&s, &headers) {
        return *r;
    }
    let template = spec["template"].as_str().unwrap_or("").to_string();
    let labels: BTreeMap<String, String> = serde_json::from_value(spec["labels"].clone()).unwrap_or_default();
    let annotations: BTreeMap<String, String> = serde_json::from_value(spec["annotations"].clone()).unwrap_or_default();
    let raw_files: BTreeMap<String, String> = serde_json::from_value(spec["files"].clone()).unwrap_or_default();
    let mut files = BTreeMap::new();
    for (k, v) in raw_files {
        files.insert(k, B64.decode(v).unwrap_or_default());
    }
    if let Some(existing) = s.sandboxes.get(&name)
        && existing.sandbox.phase != Phase::Deleted
    {
        if existing.sandbox.template == template && existing.sandbox.labels == labels && existing.files == files {
            return (StatusCode::OK, Json(&existing.sandbox)).into_response();
        }
        return (StatusCode::CONFLICT, Json(json!({ "error": { "code": "conflict", "message": "different spec" }, "sandbox": existing.sandbox }))).into_response();
    }
    let (phase, position, volume, generation) = if s.start_queued { (Phase::Queued, Some(1), VolumeState::None, 0) } else { (Phase::Starting, None, VolumeState::Kept, 1) };
    let sb = Sandbox {
        name: name.clone(),
        uid: random_id().hex(),
        template,
        revision: "1".into(),
        phase,
        position,
        reason: Some("created".into()),
        message: None,
        generation,
        volume,
        labels,
        annotations,
    };
    s.next_seq += 1;
    let seq = s.next_seq;
    s.events.push(SandboxEvent {
        seq,
        at: crate::time::now_ms(),
        kind: if phase == Phase::Queued { SandboxEventType::Queued } else { SandboxEventType::Starting },
        sandbox: sb.name.clone(),
        uid: sb.uid.clone(),
        phase: sb.phase,
        generation: sb.generation,
        volume: sb.volume,
        revision: sb.revision.clone(),
        position: sb.position,
        reason: sb.reason.clone(),
    });
    s.sandboxes.insert(name, FakeSandboxRec { sandbox: sb.clone(), files, rev_num: 1 });
    s.notify.notify_waiters();
    (StatusCode::CREATED, Json(sb)).into_response()
}

async fn yard_patch_sandbox(State(st): State<Arc<Mutex<FakeYardState>>>, headers: HeaderMap, Path(name): Path<String>, Json(body): Json<Value>) -> Response {
    let mut s = st.lock().unwrap();
    if let Err(r) = check_yard_auth(&s, &headers) {
        return *r;
    }
    let want_rev = headers.get("if-match").and_then(|v| v.to_str().ok()).unwrap_or("");
    let Some(rec) = s.sandboxes.get_mut(&name) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": { "code": "not_found", "message": "missing" } }))).into_response();
    };
    if rec.sandbox.revision != want_rev {
        return (StatusCode::PRECONDITION_FAILED, Json(json!({ "error": { "code": "precondition_failed", "message": "rev mismatch" }, "sandbox": rec.sandbox }))).into_response();
    }
    if let Some(anns) = body["annotations"].as_object() {
        for (k, v) in anns {
            match v.as_str() {
                Some(val) => {
                    rec.sandbox.annotations.insert(k.clone(), val.to_string());
                }
                None => {
                    rec.sandbox.annotations.remove(k);
                }
            }
        }
    }
    rec.rev_num += 1;
    rec.sandbox.revision = rec.rev_num.to_string();
    Json(&rec.sandbox).into_response()
}

async fn yard_put_sandbox_file(State(st): State<Arc<Mutex<FakeYardState>>>, headers: HeaderMap, Path((name, key)): Path<(String, String)>, body: axum::body::Bytes) -> Response {
    let mut s = st.lock().unwrap();
    if let Err(r) = check_yard_auth(&s, &headers) {
        return *r;
    }
    let Some(rec) = s.sandboxes.get_mut(&name) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": { "code": "not_found", "message": "missing" } }))).into_response();
    };
    if rec.sandbox.phase == Phase::Deleted {
        return (StatusCode::CONFLICT, Json(json!({ "error": { "code": "wrong_phase", "message": "deleted" }, "sandbox": rec.sandbox }))).into_response();
    }
    if rec.files.get(&key).map(Vec::as_slice) != Some(body.as_ref()) {
        rec.files.insert(key, body.to_vec());
        rec.rev_num += 1;
        rec.sandbox.revision = rec.rev_num.to_string();
    }
    Json(&rec.sandbox).into_response()
}

async fn yard_resume_sandbox(State(st): State<Arc<Mutex<FakeYardState>>>, headers: HeaderMap, Path(name): Path<String>) -> Response {
    let mut s = st.lock().unwrap();
    if let Err(r) = check_yard_auth(&s, &headers) {
        return *r;
    }
    let Some(rec) = s.sandboxes.get_mut(&name) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": { "code": "not_found", "message": "missing" } }))).into_response();
    };
    rec.sandbox.phase = Phase::Starting;
    rec.sandbox.generation += 1;
    let sb = rec.sandbox.clone();
    s.next_seq += 1;
    let seq = s.next_seq;
    s.events.push(SandboxEvent {
        seq,
        at: crate::time::now_ms(),
        kind: SandboxEventType::Resumed,
        sandbox: sb.name.clone(),
        uid: sb.uid.clone(),
        phase: sb.phase,
        generation: sb.generation,
        volume: sb.volume,
        revision: sb.revision.clone(),
        position: None,
        reason: Some("resumed".into()),
    });
    s.notify.notify_waiters();
    Json(sb).into_response()
}

#[derive(serde::Deserialize)]
struct DeleteQuery {
    volume: String,
}

async fn yard_delete_sandbox(State(st): State<Arc<Mutex<FakeYardState>>>, headers: HeaderMap, Path(name): Path<String>, Query(q): Query<DeleteQuery>) -> Response {
    let mut s = st.lock().unwrap();
    if let Err(r) = check_yard_auth(&s, &headers) {
        return *r;
    }
    let Some(rec) = s.sandboxes.get_mut(&name) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": { "code": "not_found", "message": "missing" } }))).into_response();
    };
    let (phase, vol, kind) =
        if q.volume == "keep" { (Phase::Released, VolumeState::Kept, SandboxEventType::Released) } else { (Phase::Deleted, VolumeState::Deleted, SandboxEventType::Deleted) };
    rec.sandbox.phase = phase;
    rec.sandbox.volume = vol;
    let sb = rec.sandbox.clone();
    s.next_seq += 1;
    let seq = s.next_seq;
    s.events.push(SandboxEvent {
        seq,
        at: crate::time::now_ms(),
        kind,
        sandbox: sb.name.clone(),
        uid: sb.uid.clone(),
        phase: sb.phase,
        generation: sb.generation,
        volume: sb.volume,
        revision: sb.revision.clone(),
        position: None,
        reason: Some("requested".into()),
    });
    s.notify.notify_waiters();
    Json(sb).into_response()
}

async fn yard_events(State(st): State<Arc<Mutex<FakeYardState>>>, headers: HeaderMap, req_uri: axum::http::Uri) -> Response {
    let (cursor, wait_s, notify) = {
        let s = st.lock().unwrap();
        if let Err(r) = check_yard_auth(&s, &headers) {
            return *r;
        }
        let mut cursor = s.next_seq;
        let mut wait_s = 1u64;
        if let Some(q) = req_uri.query() {
            for part in q.split('&') {
                if let Some(v) = part.strip_prefix("cursor=") {
                    cursor = v.parse().unwrap_or(0);
                } else if let Some(v) = part.strip_prefix("wait=") {
                    wait_s = v.parse().unwrap_or(1).min(2);
                }
            }
        }
        (cursor, wait_s, s.notify.clone())
    };
    let deadline = Instant::now() + Duration::from_secs(wait_s);
    loop {
        {
            let s = st.lock().unwrap();
            let evs: Vec<Value> = s
                .events
                .iter()
                .filter(|e| e.seq > cursor)
                .map(|e| {
                    let mut v = serde_json::to_value(e).unwrap();
                    v["object"] = json!("sandbox");
                    v
                })
                .collect();
            if !evs.is_empty() || Instant::now() >= deadline {
                return Json(json!({ "events": evs, "cursor": s.next_seq.to_string() })).into_response();
            }
        }
        let _ = tokio::time::timeout(Duration::from_millis(200), notify.notified()).await;
    }
}

async fn post_unix_json(socket: &std::path::Path, path: &str, body: &Value) -> (u16, Value) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let payload = serde_json::to_vec(body).unwrap();
    let mut s = tokio::net::UnixStream::connect(socket).await.expect("connect activate.sock");
    let req = format!("POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", payload.len());
    s.write_all(req.as_bytes()).await.unwrap();
    s.write_all(&payload).await.unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw);
    let (head, rest) = text.split_once("\r\n\r\n").expect("http response framing");
    let status: u16 = head.lines().next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
    let val: Value = serde_json::from_str(rest.trim()).unwrap_or(Value::Null);
    (status, val)
}

async fn wait_for<F: Fn() -> bool>(timeout: Duration, pred: F) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if pred() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    pred()
}

fn make_git_repo(dir: &std::path::Path) -> String {
    let run = |args: &[&str]| {
        let out = std::process::Command::new("git").args(args).current_dir(dir).env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
        assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    std::fs::create_dir_all(dir).unwrap();
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.name", "Test"]);
    run(&["config", "user.email", "test@example.com"]);
    std::fs::write(dir.join("README.md"), "# acme/api\n").unwrap();
    run(&["add", "README.md"]);
    run(&["commit", "-q", "-m", "init"]);
    run(&["rev-parse", "HEAD"])
}

#[tokio::test]
async fn connector_and_sandbox_worker_end_to_end() {
    let tmp = TestDir(std::env::temp_dir().join(format!("wh-yard-e2e-{}", random_id().short())));
    std::fs::create_dir_all(&tmp.0).unwrap();

    // 1. Real Wheelhouse control plane with ML-DSA-65 exec-control key + git repo checkout.
    let plane_dir = tmp.0.join("studio");
    let plane = Plane::start(&plane_dir).await;
    let repo_dir = tmp.0.join("acme-api");
    let head_sha = make_git_repo(&repo_dir);
    struct BundlesGuard;
    impl Drop for BundlesGuard {
        fn drop(&mut self) {
            crate::control::bundles::set_test_settings(None);
        }
    }
    let bsettings = crate::control::bundles::Settings { clones: Some([("acme/api".to_string(), repo_dir.clone())].into_iter().collect()), ..Default::default() };
    crate::control::bundles::set_test_settings(Some(bsettings));
    let _bundles_guard = BundlesGuard;

    // Issue provider invite on Studio for `mbp-k8s` offering `mbp-k8s:rex-claude`.
    let invite_req: InviteRequest = serde_json::from_value(json!({
        "label": "mbp-k8s",
        "kind": "provider",
        "grant": {
            "roles": ["agent", "reviewer"],
            "projects": ["acme/*"],
            "pools": ["mbp-k8s:rex-claude"],
            "trust": "sandbox"
        }
    }))
    .unwrap();
    let invite = enroll::invite(&plane.shared, invite_req).unwrap();
    let code_file = tmp.0.join("enroll.code");
    std::fs::write(&code_file, &invite.code).unwrap();

    // 2. Start in-process Yard API v0 server (starts sandboxes `queued` first to exercise queueing!).
    let yard_token_file = tmp.0.join("yard.token");
    std::fs::write(&yard_token_file, "yard-test-token\n").unwrap();
    let model_token_file = tmp.0.join("anthropic.key");
    std::fs::write(&model_token_file, "sk-ant-oat01-test-subscription-fixture\n").unwrap();
    let fake_yard = FakeYardServer::start("yard-test-token", true).await;

    // 3. Start real `wh yard serve` connector.
    let conn_dir = tmp.0.join("connector-state");
    let cfg = ConnectorConfig {
        control_url: plane.url(),
        control_socks5: None,
        yard_url: fake_yard.url(),
        yard_token_file: yard_token_file.clone(),
        enroll_code_file: Some(code_file),
        provider_label: "mbp-k8s".into(),
        state_dir: conn_dir,
        relay_listen: "127.0.0.1:0".into(),
        relay_advertise: None,
        cred_listen: "127.0.0.1:0".into(),
        cred_advertise: None,
        pools: vec![PoolMapping {
            pool: "mbp-k8s:rex-claude".into(),
            template: "rex-claude-wh".into(),
            model_token_file: Some(model_token_file),
            model_token_slot: None,
            auth_files: BTreeMap::new(),
            agents: vec![AgentApp::ClaudeCode],
            tools: vec!["cargo".into()],
            max: Some(2),
            affinity: None,
            max_bundle_mb: Some(128),
            idle: IdleOverrides::default(),
        }],
        k8s_lease: None,
        cred_ttl_secs: Some(300),
        codex_auth_seed_file: None,
        codex_refresh_url: None,
        codex_refresh_interval_secs: None,
        codex_expiry_lead_secs: None,
        codex_poll_interval_secs: None,
    };
    let conn = super::connector::start(cfg).await.expect("connector started");

    // Verify provider registered on Studio with ML-DSA-65 key and offers pool `mbp-k8s:rex-claude`.
    assert!(
        wait_for(Duration::from_secs(5), || {
            let core = plane.shared.lock();
            crate::control::views::provider_pools(core.store.conn()).unwrap_or_default().iter().any(|p| p.name == "mbp-k8s:rex-claude")
        })
        .await,
        "provider pool mbp-k8s:rex-claude registered"
    );

    // 4. Submit a Git run placed on `pool: mbp-k8s:rex-claude`.
    let spec = json!({
        "v": 1,
        "target": { "kind": "new_docket" },
        "role": { "kind": "agent" },
        "agent": { "app": "claude-code" },
        "prompt": { "text": "Inspect the repo." },
        "workspace": { "kind": "git", "repo": "acme/api", "head": head_sha, "mode": "isolated" },
        "placement": { "mode": "pool", "pool": "mbp-k8s:rex-claude" }
    });
    let run_req: RunRequest = serde_json::from_value(json!({ "v": 1, "request_id": cs::new_id(), "spec": spec })).unwrap();
    let accepted = crate::control::dispatch::submit(
        &plane.shared,
        &crate::control::dispatch::Submitter::Owner,
        run_req,
        crate::control::dispatch::Origin::Api,
        crate::control::dispatch::PolicyInput::start(),
    )
    .unwrap();
    let run_id: RunId = accepted.run;

    // Connector receives ReserveCapacity and creates a queued Yard sandbox with ML-DSA-65 annotations + files.
    assert!(wait_for(Duration::from_secs(5), || !fake_yard.sandbox_names().is_empty()).await, "connector created sandbox in Yard");
    let sbx_name = fake_yard.sandbox_names()[0].clone();
    assert!(sbx_name.starts_with("wh-"), "sandbox name format: {sbx_name}");
    let files = fake_yard.files_of(&sbx_name).expect("sandbox files");
    assert!(files.contains_key("receipt-seed"), "receipt-seed mounted");
    assert!(files.contains_key("bootstrap"), "bootstrap mounted");
    assert_eq!(files.get("oauth-token").map(|b| String::from_utf8_lossy(b).into_owned()).as_deref(), Some("sk-ant-oat01-test-subscription-fixture\n"));

    // Verify receipt-key annotation is ML-DSA-65 with valid 1,952-byte pubkey.
    {
        let st = fake_yard.state.lock().unwrap();
        let sb = &st.sandboxes[&sbx_name].sandbox;
        assert_eq!(sb.labels.get(LABEL_PROVIDER).map(String::as_str), Some(conn.provider_id.hex().as_str()));
        assert!(sb.labels.contains_key(LABEL_AFFINITY));
        let rk = sb.annotations.get(ANN_RECEIPT_KEY).expect("receipt-key annotation");
        let rpk = sb.annotations.get(ANN_RECEIPT_PUBKEY).expect("receipt-pubkey annotation");
        assert!(rk.starts_with("mldsa65:"));
        let pk = crate::crypto::PublicKey::from_wire(rk, Some(rpk)).expect("valid ML-DSA-65 receipt pubkey");
        assert_eq!(pk.bytes.len(), crate::crypto::MLDSA65_PUBLIC_KEY_LEN);
        assert!(sb.annotations.contains_key(ANN_OFFERS));
    }

    // 5. Admit the queued sandbox in Yard (`queued` -> `starting` -> `ready`).
    fake_yard.transition(&sbx_name, Phase::Starting, SandboxEventType::Starting);
    let derived_worker = enroll::sandbox_worker(conn.provider_id, &sbx_name);
    assert!(
        wait_for(Duration::from_secs(5), || {
            let core = plane.shared.lock();
            cs::worker(core.store.conn(), derived_worker).ok().flatten().is_some()
        })
        .await,
        "CapacityReserved created derived sandbox worker row on Studio"
    );

    // 6. Verify forged credential request is rejected with 401 by connector's cred server.
    {
        let rogue = crate::record::keys::Key::generate("rogue");
        let boot = BootId(random_id());
        let ts = crate::time::unix_ms();
        let sig = B64.encode(rogue.sign(cred_req_lines(conn.provider_id, &sbx_name, boot, ts).as_bytes()));
        let bad = CredRequest { provider: conn.provider_id, sandbox: sbx_name.clone(), boot, ts, sig };
        let resp = crate::crypto::http_client().unwrap().post(format!("http://{}/v1/credential", conn.cred_addr)).json(&bad).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 401, "forged receipt key signature must be rejected");
    }

    // 7. Boot a REAL `worker::sandbox::start` using the connector's `bootstrap` & `receipt-seed`!
    let sbx_dir = tmp.0.join("sandbox-pod");
    std::fs::create_dir_all(&sbx_dir).unwrap();
    let seed_file = sbx_dir.join("receipt-seed");
    std::fs::write(&seed_file, &files["receipt-seed"]).unwrap();
    let mut boot_cfg: SandboxBootstrap = serde_json::from_slice(&files["bootstrap"]).expect("valid SandboxBootstrap JSON");
    boot_cfg.receipt_seed_file = Some(seed_file);
    boot_cfg.state_dir = Some(sbx_dir.join("private-state"));
    boot_cfg.workspace_root = Some(sbx_dir.join("work"));
    boot_cfg.run_dir = Some(sbx_dir.join("run-tokens"));
    let sbx_sock = sbx_dir.join("activate.sock");
    boot_cfg.socket = Some(sbx_sock.clone());
    boot_cfg.idle_probe_listen = Some("127.0.0.1:0".into());

    let mock_rex = crate::worker::rex::mock::MockRex::start(json!({
        "host_id": "sbx-host",
        "instance_id": "sbx-inst-1",
        "sessions": []
    }))
    .await;
    let rex_adapter = RexAdapter::with_endpoint(RexSetting::Api, mock_rex.server.endpoint().clone());
    let running_sbx = sandbox::start(boot_cfg, Some(rex_adapter)).await.expect("sandbox worker started");

    // Verify sandbox worker registered on Studio via `Bearer whsbx1.` through the connector's TCP relay!
    assert!(
        wait_for(Duration::from_secs(6), || {
            let core = plane.shared.lock();
            core.workers.registered(derived_worker)
        })
        .await,
        "sandbox worker linked to Studio over whsbx1. + TCP relay"
    );

    // Verify Studio sent `Prepare` (with sandbox `offer_context`), sandbox worker downloaded &
    // unpacked the git bundle into its workspace root, and `Bind` created a Rex pane!
    assert!(wait_for(Duration::from_secs(8), || !mock_rex.blocks().is_empty()).await, "sandbox worker unpacked workspace bundle and created a Rex pane for the attempt");
    let block_id = mock_rex.blocks()[0].clone();
    let create_calls = mock_rex.calls("session.create");
    assert!(!create_calls.is_empty(), "expected session.create call on sandbox Rex");

    // 7b. Exercise the wrapper activation protocol on `/run/wh/activate.sock` from a
    //     simulated `rex` container (using a foreign PID to prove cross-PID-namespace support).
    let corr_hex = {
        let launches = running_sbx.worker.read(crate::worker::open_launches).unwrap();
        assert_eq!(launches.len(), 1, "one open launch in sandbox journal");
        launches[0].correlation.hex()
    };
    let (reg_status, _) = post_unix_json(&sbx_sock, "/worker/local/v1/register", &json!({ "correlation": corr_hex, "block": block_id, "pid": 999999u32 })).await;
    assert_eq!(reg_status, 200, "wrapper register over activate.sock succeeded");

    let mut launch_json: Option<Value> = None;
    for _ in 0..40 {
        let (st, val) = post_unix_json(&sbx_sock, "/worker/local/v1/activate", &json!({ "correlation": corr_hex })).await;
        assert_eq!(st, 200, "wrapper activate status: {val}");
        if val.get("argv").is_some() {
            launch_json = Some(val);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let launch = launch_json.expect("wrapper received Launch from sandbox worker");
    assert_eq!(launch["env"]["WH_CONTROL"].as_str(), Some(plane.url().as_str()));
    let relay_env = launch["env"]["WH_CONTROL_RELAY"].as_str().expect("WH_CONTROL_RELAY in Launch env");
    assert_eq!(relay_env, format!("127.0.0.1:{}", conn.relay_addr.port()));
    assert!(launch["unset"].as_array().is_some_and(|u| u.iter().any(|v| v.as_str() == Some("WH_SOCKET"))), "WH_SOCKET must be unset inside sandbox rex container");
    let token_path = launch["env"]["WH_RUN_TOKEN_FILE"].as_str().expect("WH_RUN_TOKEN_FILE in Launch env");
    let run_token = std::fs::read_to_string(token_path).expect("run token written to shared run dir").trim().to_string();
    assert!(run_token.starts_with("whrun1_"), "expected whrun1_ token, got {run_token}");

    let (exec_status, _) = post_unix_json(&sbx_sock, "/worker/local/v1/exec", &json!({ "correlation": corr_hex, "ok": true })).await;
    assert_eq!(exec_status, 200, "wrapper exec admission succeeded");

    assert!(
        wait_for(Duration::from_secs(5), || {
            let core = plane.shared.lock();
            cs::attempts(core.store.conn(), run_id).ok().and_then(|v| v.into_iter().last()).is_some_and(|a| a.phase == crate::execution::state::AttemptPhase::Running)
        })
        .await,
        "attempt transitioned to Running after wrapper exec"
    );

    // 7c. Verify the `rex` container's direct-to-Studio `wh` path works over `WH_CONTROL_RELAY`
    //     with `Authorization: Bearer <whrun1_...>`.
    let agent_http = crate::crypto::http_client_builder_for(&plane.url(), Some(relay_env)).await.unwrap().build().unwrap();
    let whoami_resp = agent_http.get(format!("{}/agent/v1/whoami", plane.url())).header("authorization", format!("Bearer {run_token}")).send().await.unwrap();
    assert_eq!(whoami_resp.status().as_u16(), 200, "direct sandbox agent /agent/v1/whoami succeeded");
    let whoami_val: Value = whoami_resp.json().await.unwrap();
    assert_eq!(whoami_val["worker"].as_str(), Some(format!("mbp-k8s:{sbx_name}").as_str()));

    // Verify Yard idle probe `GET /busy` answers valid JSON.
    let probe: IdleProbeBody = crate::crypto::http_client().unwrap().get(format!("http://{}/busy", running_sbx.probe_addr)).send().await.unwrap().json().await.unwrap();
    assert!(!probe.last_activity.is_empty());

    // 8. Pause in Yard -> connector emits SandboxSuspended -> Running attempt transitions to Suspended.
    fake_yard.transition(&sbx_name, Phase::Paused, SandboxEventType::Paused);
    assert!(
        wait_for(Duration::from_secs(5), || {
            let core = plane.shared.lock();
            cs::attempts(core.store.conn(), run_id).ok().and_then(|v| v.into_iter().last()).is_some_and(|a| a.phase == crate::execution::state::AttemptPhase::Suspended)
        })
        .await,
        "attempt transitioned to Suspended on Yard pause"
    );

    // 9. Revoke provider on Studio -> connector deletes sandbox in Yard (volume=delete) and stops.
    let prov_rev = {
        let core = plane.shared.lock();
        cs::provider(core.store.conn(), conn.provider_id).unwrap().unwrap().revision
    };
    let revoke_cmd: providers::ProviderCommand = serde_json::from_value(json!({
        "command_id": cs::new_id(),
        "expected_revision": prov_rev,
        "action": "revoke",
        "reason": "test cleanup"
    }))
    .unwrap();
    providers::command(&plane.shared, "mbp-k8s", &revoke_cmd).unwrap();
    assert!(wait_for(Duration::from_secs(5), || fake_yard.phase_of(&sbx_name) == Some(Phase::Deleted)).await, "revoking provider deleted sandbox and volume in Yard");

    running_sbx.stop();
    conn.stop();
}

#[tokio::test]
async fn yard_client_handles_put_409_conflict_and_patch_412() {
    let tmp = TestDir(std::env::temp_dir().join(format!("wh-yard-conflict-{}", random_id().short())));
    std::fs::create_dir_all(&tmp.0).unwrap();
    let tok = tmp.0.join("yard.token");
    std::fs::write(&tok, "conflict-tok\n").unwrap();
    let fake = FakeYardServer::start("conflict-tok", false).await;
    let client = YardClient::new(&fake.url(), tok).unwrap();

    let mut files1 = BTreeMap::new();
    files1.insert("bootstrap".into(), B64.encode(b"v1"));
    let spec1 = SandboxSpec {
        template: "rex-claude-wh".into(),
        labels: [("wheelhouse.provider".into(), "prov1".into())].into(),
        annotations: [("wheelhouse.receipt-key".into(), "mldsa65:abc".into())].into(),
        env: BTreeMap::new(),
        files: files1,
        ttl: None,
        idle: IdleOverrides::default(),
    };
    let created = match client.put_sandbox("wh-existing", &spec1).await.unwrap() {
        PutOutcome::Created(sb) => sb,
        other => panic!("expected Created, got {other:?}"),
    };
    assert_eq!(created.revision, "1");

    // Identical PUT returns 200 Existing.
    assert!(matches!(client.put_sandbox("wh-existing", &spec1).await.unwrap(), PutOutcome::Existing(_)));

    // Different files (e.g. a second connector retry with a newly generated seed) returns 409 Conflict with existing sandbox.
    let mut spec2 = spec1.clone();
    spec2.files.insert("bootstrap".into(), B64.encode(b"v2-fresh-seed"));
    let conflict = match client.put_sandbox("wh-existing", &spec2).await.unwrap() {
        PutOutcome::Conflict(sb) => sb,
        other => panic!("expected Conflict, got {other:?}"),
    };
    assert_eq!(conflict.name, "wh-existing");
    assert_eq!(conflict.annotations.get("wheelhouse.receipt-key").map(String::as_str), Some("mldsa65:abc"));

    // PATCH with stale revision returns 412 PreconditionFailed; with current revision succeeds.
    assert!(matches!(client.patch_sandbox("wh-existing", "999", [("k".into(), Some("v".into()))].into()).await.unwrap(), PatchOutcome::PreconditionFailed(Some(_))));
    let updated = match client.patch_sandbox("wh-existing", &conflict.revision, [("k".into(), Some("v".into()))].into()).await.unwrap() {
        PatchOutcome::Updated(sb) => sb,
        other => panic!("expected Updated, got {other:?}"),
    };
    assert_eq!(updated.annotations.get("k").map(String::as_str), Some("v"));
}

#[test]
fn deterministic_sandbox_name_and_affinity_labels_fit_kubernetes_limits() {
    let prov = ProviderId(random_id());
    let o1 = OfferId(random_id());
    let o2 = OfferId(random_id());
    let n1 = super::connector::sandbox_name_for(prov, "S-139", o1);
    let n2 = super::connector::sandbox_name_for(prov, "S-139", o2);
    assert_eq!(n1, super::connector::sandbox_name_for(prov, "S-139", o1));
    assert_ne!(n1, n2, "new offer after revoke gets a fresh sandbox name");
    assert!(n1.len() <= 63 && n1.starts_with("wh-"));
    assert!(enroll::sandbox_name_ok(&n1));
    let ah = super::connector::affinity_hash("build:S-139");
    assert_eq!(ah.len(), 32);
}

#[tokio::test]
async fn connector_rotates_codex_oauth_and_pushes_stripped_auth_to_live_sandboxes() {
    use super::codex_auth::{CodexAuthDotJson, CodexTokens};
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    let tmp = TestDir(std::env::temp_dir().join(format!("wh-yard-codex-e2e-{}", random_id().short())));
    std::fs::create_dir_all(&tmp.0).unwrap();

    let plane = Plane::start(&tmp.0.join("studio")).await;
    let repo_dir = tmp.0.join("acme-api");
    let head_sha = make_git_repo(&repo_dir);
    struct BundlesGuard;
    impl Drop for BundlesGuard {
        fn drop(&mut self) {
            crate::control::bundles::set_test_settings(None);
        }
    }
    crate::control::bundles::set_test_settings(Some(crate::control::bundles::Settings {
        clones: Some([("acme/api".to_string(), repo_dir)].into_iter().collect()),
        ..Default::default()
    }));
    let _bundles_guard = BundlesGuard;

    let invite_req: InviteRequest = serde_json::from_value(json!({
        "label": "mbp-k8s",
        "kind": "provider",
        "grant": { "roles": ["agent"], "projects": ["acme/*"], "pools": ["mbp-k8s:rex-claude"], "trust": "sandbox" }
    }))
    .unwrap();
    let invite = enroll::invite(&plane.shared, invite_req).unwrap();
    let code_file = tmp.0.join("enroll.code");
    std::fs::write(&code_file, &invite.code).unwrap();

    let yard_token_file = tmp.0.join("yard.token");
    std::fs::write(&yard_token_file, "yard-codex-tok\n").unwrap();
    let fake_yard = FakeYardServer::start("yard-codex-tok", false).await;

    let make_jwt = |exp_secs: i64, suffix: &str| {
        let hdr = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(json!({ "exp": exp_secs, "https://api.openai.com/auth": { "chatgpt_account_id": "acct-e2e" } }).to_string());
        format!("{hdr}.{payload}.{suffix}")
    };
    let now_s = crate::time::unix_ms() / 1000;
    let rotated_acc = make_jwt(now_s + 10 * 86400, "rotated2");

    // Mock OpenAI /oauth/token endpoint for single-leader rotation.
    let rotated_acc_clone = rotated_acc.clone();
    let oauth_calls = Arc::new(Mutex::new(0usize));
    let oauth_calls_srv = oauth_calls.clone();
    let oauth_app = Router::new().route(
        "/oauth/token",
        post(move |Json(req): Json<Value>| {
            let acc = rotated_acc_clone.clone();
            let calls = oauth_calls_srv.clone();
            async move {
                *calls.lock().unwrap() += 1;
                assert_eq!(req["grant_type"].as_str(), Some("refresh_token"));
                assert_eq!(req["refresh_token"].as_str(), Some("rt_e2e_1"));
                (StatusCode::OK, Json(json!({ "access_token": acc, "id_token": acc, "refresh_token": "rt_e2e_2" })))
            }
        }),
    );
    let oauth_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let oauth_addr = oauth_listener.local_addr().unwrap();
    let oauth_srv = tokio::spawn(async move {
        let _ = axum::serve(oauth_listener, oauth_app).await;
    });

    // Seed with a fresh token first (won't rotate yet, only stripped on sandbox creation).
    let initial_acc = make_jwt(now_s + 10 * 86400, "initial1");
    let codex_seed_file = tmp.0.join("codex-auth.json");
    let seed1 = CodexAuthDotJson {
        auth_mode: Some("chatgpt".into()),
        openai_api_key: None,
        tokens: Some(CodexTokens { id_token: initial_acc.clone(), access_token: initial_acc.clone(), refresh_token: "rt_e2e_1".into(), account_id: Some("acct-e2e".into()) }),
        last_refresh: Some(crate::time::now_ms()),
    };
    std::fs::write(&codex_seed_file, serde_json::to_vec(&seed1).unwrap()).unwrap();

    let cfg = ConnectorConfig {
        control_url: plane.url(),
        control_socks5: None,
        yard_url: fake_yard.url(),
        yard_token_file,
        enroll_code_file: Some(code_file),
        provider_label: "mbp-k8s".into(),
        state_dir: tmp.0.join("connector-state"),
        relay_listen: "127.0.0.1:0".into(),
        relay_advertise: None,
        cred_listen: "127.0.0.1:0".into(),
        cred_advertise: None,
        pools: vec![PoolMapping {
            pool: "mbp-k8s:rex-claude".into(),
            template: "rex-claude-wh".into(),
            model_token_file: None,
            model_token_slot: None,
            auth_files: [("codex-auth".into(), codex_seed_file.clone())].into_iter().collect(),
            agents: vec![AgentApp::Codex],
            tools: vec![],
            max: Some(2),
            affinity: None,
            max_bundle_mb: Some(128),
            idle: IdleOverrides::default(),
        }],
        k8s_lease: None,
        cred_ttl_secs: Some(300),
        codex_auth_seed_file: None,
        codex_refresh_url: Some(format!("http://{oauth_addr}/oauth/token")),
        codex_refresh_interval_secs: Some(5 * 86400),
        codex_expiry_lead_secs: Some(4 * 86400),
        codex_poll_interval_secs: Some(1),
    };
    let conn = super::connector::start(cfg).await.expect("connector started");

    assert!(
        wait_for(Duration::from_secs(5), || {
            let core = plane.shared.lock();
            crate::control::views::provider_pools(core.store.conn()).unwrap_or_default().iter().any(|p| p.name == "mbp-k8s:rex-claude")
        })
        .await
    );

    // Submit a Codex run -> connector creates sandbox with stripped auth.json (no refresh_token!).
    let spec = json!({
        "v": 1,
        "target": { "kind": "new_docket" },
        "role": { "kind": "agent" },
        "agent": { "app": "codex" },
        "prompt": { "text": "Check repo." },
        "workspace": { "kind": "git", "repo": "acme/api", "head": head_sha, "mode": "isolated" },
        "placement": { "mode": "pool", "pool": "mbp-k8s:rex-claude" }
    });
    let run_req: RunRequest = serde_json::from_value(json!({ "v": 1, "request_id": cs::new_id(), "spec": spec })).unwrap();
    crate::control::dispatch::submit(
        &plane.shared,
        &crate::control::dispatch::Submitter::Owner,
        run_req,
        crate::control::dispatch::Origin::Api,
        crate::control::dispatch::PolicyInput::start(),
    )
    .unwrap();

    assert!(wait_for(Duration::from_secs(5), || !fake_yard.sandbox_names().is_empty()).await);
    let sbx_name = fake_yard.sandbox_names()[0].clone();
    let initial_files = fake_yard.files_of(&sbx_name).unwrap();
    let initial_sbx_auth: CodexAuthDotJson = serde_json::from_slice(&initial_files["codex-auth"]).unwrap();
    assert_eq!(initial_sbx_auth.tokens.as_ref().unwrap().access_token, initial_acc);
    assert_eq!(initial_sbx_auth.tokens.as_ref().unwrap().refresh_token, "", "sandbox must receive stripped auth.json");
    assert_eq!(*oauth_calls.lock().unwrap(), 0);

    // Now simulate an operator rotating the seed Secret with a token nearing expiry ->
    // connector's 1s background loop detects new seed_sha256, rotates against /oauth/token,
    // and pushes the freshly rotated stripped auth.json to the live sandbox via PUT /files/codex-auth!
    let near_expiry_seed = CodexAuthDotJson {
        auth_mode: Some("chatgpt".into()),
        openai_api_key: None,
        tokens: Some(CodexTokens {
            id_token: make_jwt(now_s + 3600, "expiring"),
            access_token: make_jwt(now_s + 3600, "expiring"),
            refresh_token: "rt_e2e_1".into(),
            account_id: Some("acct-e2e".into()),
        }),
        last_refresh: Some(crate::time::ms_ago(6 * 86400)),
    };
    std::fs::write(&codex_seed_file, serde_json::to_vec(&near_expiry_seed).unwrap()).unwrap();

    assert!(
        wait_for(Duration::from_secs(5), || {
            fake_yard
                .files_of(&sbx_name)
                .and_then(|f| f.get("codex-auth").cloned())
                .and_then(|b| serde_json::from_slice::<CodexAuthDotJson>(&b).ok())
                .and_then(|a| a.tokens)
                .is_some_and(|t| t.access_token == rotated_acc && t.refresh_token.is_empty())
        })
        .await,
        "connector rotated Codex OAuth token and pushed stripped auth.json to live sandbox"
    );
    assert_eq!(*oauth_calls.lock().unwrap(), 1);

    conn.stop();
    oauth_srv.abort();
}
