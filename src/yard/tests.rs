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
    ttl: Option<String>,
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
            .route("/healthz", get(|| async { (StatusCode::OK, "ok") }))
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

    fn sandbox_of(&self, name: &str) -> Option<Sandbox> {
        self.state.lock().unwrap().sandboxes.get(name).map(|r| r.sandbox.clone())
    }

    fn ttl_of(&self, name: &str) -> Option<String> {
        self.state.lock().unwrap().sandboxes.get(name).and_then(|r| r.ttl.clone())
    }
}

/// Serializes Yard tests that override the process-global `bundles::set_test_settings`.
static YARD_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
    let ttl = spec["ttl"].as_str().map(str::to_string);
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
    s.sandboxes.insert(name, FakeSandboxRec { sandbox: sb.clone(), files, ttl, rev_num: 1 });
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
    let _yard_lock = YARD_TEST_LOCK.lock().await;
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
            egress_profile: None,
            sandbox_ttl: None,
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
        "workspace": { "kind": "git", "repo": "acme/api", "head": head_sha, "base": head_sha, "mode": "isolated" },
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
    let _yard_lock = YARD_TEST_LOCK.lock().await;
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
            egress_profile: None,
            sandbox_ttl: None,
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
        "workspace": { "kind": "git", "repo": "acme/api", "head": head_sha, "base": head_sha, "mode": "isolated" },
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

/// S-180 PR 3 full lifecycle E2E in process:
/// Pause (`Phase::Paused`) -> human approval (`bindings::answer`) ->
/// `"waking"` status + `Command::Answer { ttl_ms: ANSWER_WAKE_TTL_MS }` +
/// Yard `resume_sandbox` -> new sandbox worker boot -> guarded answer
/// `"confirmed"` -> commit + result marker + verified `ReturnBundle` handback.
#[tokio::test]
async fn yard_pause_human_approval_waking_resume_confirmed_and_bundle_handback() {
    use crate::control::bindings::{self, ANSWER_WAKE_TTL_MS, AnswerRequest, Shown};
    use crate::execution::ids::{AttemptRef, DeliveryId};
    use crate::execution::input::AnswerChoice;
    use crate::execution::spec::{Marker, ResultSpec};
    use crate::execution::state::{AttemptPhase, Observation, RunStatus};
    use crate::execution::wire::Command;

    let _yard_lock = YARD_TEST_LOCK.lock().await;
    let tmp = TestDir(std::env::temp_dir().join(format!("wh-yard-s180-wake-{}", random_id().short())));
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
        clones: Some([("acme/api".to_string(), repo_dir.clone())].into_iter().collect()),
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
    std::fs::write(&yard_token_file, "yard-wake-tok\n").unwrap();
    let fake_yard = FakeYardServer::start("yard-wake-tok", false).await;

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
            auth_files: BTreeMap::new(),
            agents: vec![AgentApp::ClaudeCode],
            tools: vec!["cargo".into()],
            max: Some(2),
            affinity: None,
            max_bundle_mb: Some(128),
            idle: IdleOverrides::default(),
            egress_profile: None,
            sandbox_ttl: None,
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

    assert!(
        wait_for(Duration::from_secs(5), || {
            let core = plane.shared.lock();
            crate::control::views::provider_pools(core.store.conn()).unwrap_or_default().iter().any(|p| p.name == "mbp-k8s:rex-claude")
        })
        .await,
        "provider registered"
    );

    // 1. Submit a Git run with a required result + ReturnBundle on mbp-k8s:rex-claude.
    let spec = json!({
        "v": 1,
        "target": { "kind": "new_docket" },
        "role": { "kind": "agent" },
        "agent": { "app": "claude-code" },
        "prompt": { "text": "Build feature and write result." },
        "workspace": { "kind": "git", "repo": "acme/api", "head": head_sha, "base": head_sha, "mode": "isolated" },
        "placement": { "mode": "pool", "pool": "mbp-k8s:rex-claude" }
    });
    let run_req: RunRequest = serde_json::from_value(json!({ "v": 1, "request_id": cs::new_id(), "spec": spec })).unwrap();
    let mut policy = crate::control::dispatch::PolicyInput::start();
    policy.results = vec![ResultSpec {
        name: "built".into(),
        files: vec!["out.txt".into()],
        marker: Marker { file: ".tmp/status.txt".into(), prefix: "DONE".into() },
        required: true,
        bundle: true,
    }];
    let accepted = crate::control::dispatch::submit(&plane.shared, &crate::control::dispatch::Submitter::Owner, run_req, crate::control::dispatch::Origin::Api, policy).unwrap();
    let run_id = accepted.run;

    assert!(wait_for(Duration::from_secs(5), || !fake_yard.sandbox_names().is_empty()).await, "sandbox created");
    let sbx_name = fake_yard.sandbox_names()[0].clone();
    let derived_worker = enroll::sandbox_worker(conn.provider_id, &sbx_name);
    let files = fake_yard.files_of(&sbx_name).unwrap();

    // 2. Boot sandbox worker #1 (gen 1) and activate the attempt to Running.
    let sbx_dir = tmp.0.join("sandbox-pod");
    std::fs::create_dir_all(&sbx_dir).unwrap();
    let seed_file = sbx_dir.join("receipt-seed");
    std::fs::write(&seed_file, &files["receipt-seed"]).unwrap();
    let mut boot_cfg: SandboxBootstrap = serde_json::from_slice(&files["bootstrap"]).unwrap();
    boot_cfg.receipt_seed_file = Some(seed_file);
    boot_cfg.state_dir = Some(sbx_dir.join("private-state"));
    boot_cfg.workspace_root = Some(sbx_dir.join("work"));
    boot_cfg.run_dir = Some(sbx_dir.join("run-tokens"));
    let sbx_sock = sbx_dir.join("activate.sock");
    boot_cfg.socket = Some(sbx_sock.clone());
    boot_cfg.idle_probe_listen = Some("127.0.0.1:0".into());

    let mock_rex1 = crate::worker::rex::mock::MockRex::start(json!({
        "host_id": "sbx-host",
        "instance_id": "sbx-inst-1",
        "sessions": []
    }))
    .await;
    let running_sbx1 = sandbox::start(boot_cfg.clone(), Some(RexAdapter::with_endpoint(RexSetting::Api, mock_rex1.server.endpoint().clone()))).await.unwrap();

    assert!(wait_for(Duration::from_secs(8), || !mock_rex1.blocks().is_empty()).await, "pane created in sandbox Rex");
    let block_id = mock_rex1.blocks()[0].clone();
    let corr_hex = running_sbx1.worker.read(crate::worker::open_launches).unwrap()[0].correlation.hex();
    let (reg_st, _) = post_unix_json(&sbx_sock, "/worker/local/v1/register", &json!({ "correlation": corr_hex, "block": block_id, "pid": 88888u32 })).await;
    assert_eq!(reg_st, 200);
    let mut activated = false;
    for _ in 0..40 {
        let (st, val) = post_unix_json(&sbx_sock, "/worker/local/v1/activate", &json!({ "correlation": corr_hex })).await;
        assert_eq!(st, 200);
        if val.get("argv").is_some() {
            activated = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(activated, "wrapper received Launch");
    let (exec_st, _) = post_unix_json(&sbx_sock, "/worker/local/v1/exec", &json!({ "correlation": corr_hex, "ok": true })).await;
    assert_eq!(exec_st, 200);

    assert!(
        wait_for(Duration::from_secs(5), || {
            let core = plane.shared.lock();
            cs::attempt(core.store.conn(), AttemptRef { run: run_id, n: 1 }).ok().flatten().is_some_and(|a| a.phase == AttemptPhase::Running)
        })
        .await,
        "attempt reached Running"
    );

    // Put a Claude Code permission prompt onto the pane in Rex.
    let prompt_id = "perm-wake-1";
    let prompt_at = "2099-12-13T10:00:01Z";
    let prompt_msg = "Bash: cargo test";
    mock_rex1.edit(|w| {
        for s in w["sessions"].as_array_mut().into_iter().flatten() {
            for win in s["windows"].as_array_mut().into_iter().flatten() {
                for b in win["blocks"].as_array_mut().into_iter().flatten() {
                    if b["block_id"] == block_id {
                        b["records"] = json!([{
                            "id": prompt_id,
                            "state": "blocked",
                            "kind": "permission",
                            "app": "claude-code",
                            "msg": prompt_msg,
                            "updated_at": prompt_at
                        }]);
                        b["screen"] = json!("Do you want to proceed?\n1. Yes\n2. No\n");
                    }
                }
            }
        }
    });
    let world_snapshot = mock_rex1.read();
    let binding_id = {
        let core = plane.shared.lock();
        cs::live_bindings(core.store.conn()).unwrap().into_iter().find(|b| b.run_id == run_id && b.n == 1).expect("live binding").binding_id
    };

    // 3. Pause the pod in Yard (scale-to-0: stop sandbox worker #1 + Yard Phase::Paused).
    running_sbx1.stop();
    fake_yard.transition(&sbx_name, Phase::Paused, SandboxEventType::Paused);
    assert!(
        wait_for(Duration::from_secs(5), || {
            let core = plane.shared.lock();
            let r = cs::run(core.store.conn(), run_id).ok().flatten();
            let a = cs::attempt(core.store.conn(), AttemptRef { run: run_id, n: 1 }).ok().flatten();
            r.is_some_and(|r| r.status == RunStatus::Suspended) && a.is_some_and(|a| a.phase == AttemptPhase::Suspended)
        })
        .await,
        "attempt transitioned to Suspended on Yard pause"
    );

    // 4. Owner taps Approve while the sandbox is suspended -> enters Waking, queues
    //    Command::Answer with ANSWER_WAKE_TTL_MS, and connector calls Yard resume_sandbox!
    let nonce = DeliveryId(cs::new_id());
    let digest = crate::approve::prompt_digest(prompt_id, prompt_at, Some(&crate::approve::prompt_sha256(prompt_msg)));
    let shared_ans = plane.shared.clone();
    let ans_task = tokio::spawn(async move {
        let req = AnswerRequest { nonce, generation: 1, prompt: digest, choice: AnswerChoice::Approve, option: None, option_label: None };
        bindings::answer(&shared_ans, binding_id, &req, Shown { record: Some(prompt_id.into()), words: Some(prompt_msg.into()), by: Some(json!("you")), ..Default::default() })
            .await
    });

    assert!(
        wait_for(Duration::from_secs(5), || {
            let core = plane.shared.lock();
            let r = cs::run(core.store.conn(), run_id).ok().flatten();
            let a = cs::attempt(core.store.conn(), AttemptRef { run: run_id, n: 1 }).ok().flatten();
            let obs_waking = match (&r, &a) {
                (Some(r), Some(a)) => matches!(cs::attempt_state(core.store.conn(), r, a).ok().map(|s| s.observation), Some(Observation::Waking { .. })),
                _ => false,
            };
            r.is_some_and(|r| r.status == RunStatus::Waking) && a.is_some_and(|a| a.phase == AttemptPhase::Waking) && obs_waking
        })
        .await,
        "approval on suspended sandbox immediately moved run & attempt to Waking"
    );

    // Verify outbox carries Command::Answer with ANSWER_WAKE_TTL_MS (120_000 ms).
    {
        let core = plane.shared.lock();
        let pending = cs::outbox_pending(core.store.conn(), &cs::worker_principal(derived_worker)).unwrap();
        assert!(
            pending.iter().any(|c| matches!(&c.body, Command::Answer(a) if a.nonce == nonce && a.ttl_ms == ANSWER_WAKE_TTL_MS)),
            "expected Command::Answer with ANSWER_WAKE_TTL_MS ({ANSWER_WAKE_TTL_MS}), got {pending:?}"
        );
    }

    // Verify connector received Command::Wake and called Yard POST /sandboxes/{name}/resume!
    assert!(
        wait_for(Duration::from_secs(5), || { fake_yard.sandbox_of(&sbx_name).is_some_and(|sb| sb.phase == Phase::Starting && sb.generation >= 2) }).await,
        "connector called Yard resume_sandbox (phase=Starting, generation>=2)"
    );

    // 5. Boot sandbox worker #2 (same persistent state_dir + worktree PVC, restored Rex pane with prompt).
    let mock_rex2 = crate::worker::rex::mock::MockRex::start(world_snapshot).await;
    let rex2_watch = mock_rex2.clone();
    let blk_watch = block_id.clone();
    let clear_prompt = tokio::spawn(async move {
        for _ in 0..400 {
            let pressed = rex2_watch.read().get("keys").and_then(Value::as_array).is_some_and(|ks| ks.iter().any(|k| k["block"] == blk_watch));
            if pressed {
                rex2_watch.edit(|w| {
                    for s in w["sessions"].as_array_mut().into_iter().flatten() {
                        for win in s["windows"].as_array_mut().into_iter().flatten() {
                            for b in win["blocks"].as_array_mut().into_iter().flatten() {
                                if b["block_id"] == blk_watch {
                                    b["records"] = json!([{
                                        "state": "idle",
                                        "app": "claude-code",
                                        "updated_at": "2099-12-13T10:00:05Z"
                                    }]);
                                }
                            }
                        }
                    }
                });
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    });

    let running_sbx2 = sandbox::start(boot_cfg, Some(RexAdapter::with_endpoint(RexSetting::Api, mock_rex2.server.endpoint().clone()))).await.unwrap();

    // New worker re-registers -> Waking -> Waiting/Running -> executes guarded Answer -> confirmed!
    let answered = tokio::time::timeout(Duration::from_secs(12), ans_task).await.expect("answer settled in time").unwrap().expect("answer succeeded");
    assert_eq!(answered.result, "confirmed", "guarded approval after sandbox wake must settle as confirmed: {answered:?}");
    let _ = clear_prompt.await;
    assert!(mock_rex2.read()["keys"].as_array().is_some_and(|ks| !ks.is_empty()), "sandbox worker pressed the approval key in restored Rex pane");

    // 6. Agent commits a change in the sandbox worktree and writes result files + marker ->
    //    sandbox worker cuts & uploads ReturnBundle and Studio admits ResultReady!
    let wt_dir = sbx_dir.join("work").join("ws").join(format!("{}.1", run_id.hex()));
    assert!(wt_dir.is_dir(), "sandbox worktree exists at {}", wt_dir.display());
    std::fs::write(wt_dir.join("out.txt"), "built output from woken sandbox\n").unwrap();
    let git_wt = |args: &[&str]| {
        let out = std::process::Command::new("git").args(args).current_dir(&wt_dir).env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
        assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    git_wt(&["config", "user.name", "Sandbox Agent"]);
    git_wt(&["config", "user.email", "agent@example.com"]);
    git_wt(&["add", "out.txt"]);
    git_wt(&["commit", "-q", "-m", "feat: commit after wake approval"]);
    let new_head = git_wt(&["rev-parse", "HEAD"]);
    std::fs::create_dir_all(wt_dir.join(".tmp")).unwrap();
    std::fs::write(wt_dir.join(".tmp/status.txt"), format!("DONE {new_head}\n")).unwrap();

    assert!(
        wait_for(Duration::from_secs(12), || {
            let core = plane.shared.lock();
            crate::control::results::all_required_admitted(core.store.conn(), &cs::run(core.store.conn(), run_id).unwrap().unwrap(), AttemptRef { run: run_id, n: 1 })
                .unwrap_or(false)
        })
        .await,
        "required result + ReturnBundle admitted in exec_results"
    );

    // Verify the ReturnBundle blob exists on Studio and passes `git bundle verify` against repo_dir!
    let bundle_bytes: Vec<u8> = {
        let core = plane.shared.lock();
        let c = core.store.conn();
        let bundle_json: String =
            c.query_row("SELECT bundle FROM exec_results WHERE run_id = ?1 AND n = 1 AND name = 'built' AND disposition = 'admitted'", [run_id.hex()], |r| r.get(0)).unwrap();
        let rb: crate::execution::workspace::ReturnBundle = serde_json::from_str(&bundle_json).unwrap();
        assert_eq!(rb.base.as_str(), head_sha);
        assert!(rb.refs.iter().any(|(_, oid)| oid.as_str() == new_head), "return bundle carries new commit {new_head}: {:?}", rb.refs);
        core.store.blob(rb.digest.hex()).unwrap().expect("return bundle blob stored on Studio")
    };
    let bundle_path = tmp.0.join("returned.bundle");
    std::fs::write(&bundle_path, &bundle_bytes).unwrap();
    let verify_out =
        std::process::Command::new("git").args(["bundle", "verify", bundle_path.to_str().unwrap()]).current_dir(&repo_dir).env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
    assert!(verify_out.status.success(), "returned git bundle failed verify: {}", String::from_utf8_lossy(&verify_out.stderr));

    running_sbx2.stop();
    conn.stop();
}

/// S-180 PR 3 Slice 1 E2E:
/// Two blind reviewers (`IsolationMode::Blind`) + one non-blind checker (`IsolationMode::Isolated`)
/// running concurrently on the SAME open PR review docket over a Yard pool with
/// `Affinity::Docket`:
/// - All 3 get DISTINCT sandboxes (zero affinity collision / zero ANN_OFFERS double-booking).
/// - Ending each blind reviewer immediately emits `ReleaseSandbox { keep_volume: false, reason: Some("blind_run_ended") }`
///   and deletes its sandbox + PVC even while the PR docket remains open.
/// - Ending the non-blind checker while the PR docket remains open keeps its volume (`keep_volume: true`),
///   clears `ANN_OFFERS`, and allows a subsequent non-blind checker run on the same docket to reuse it.
#[tokio::test]
async fn yard_parallel_blind_review_round_isolates_sandboxes_and_reclaims_pvcs() {
    use crate::execution::codes::{Outcome, ReasonCode};
    use crate::execution::ids::{AttemptRef, Digest, EventId};
    use crate::execution::receipt::{RECEIPT_PAYLOAD_TYPE, Receipt, ReceiptClass};
    use crate::execution::state::AttemptPhase;
    use crate::execution::wire::{EventBody, Lane, Principal, Stream, WireEvent, WorkspaceDisposition};
    use crate::execution::worker::Affinity;
    use crate::record::envelope::Envelope;

    let _yard_lock = YARD_TEST_LOCK.lock().await;
    let tmp = TestDir(std::env::temp_dir().join(format!("wh-yard-s180-blind-{}", random_id().short())));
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
        "grant": { "roles": ["agent", "reviewer", "checker"], "projects": ["acme/*"], "pools": ["mbp-k8s:rex-claude"], "trust": "sandbox" }
    }))
    .unwrap();
    let invite = enroll::invite(&plane.shared, invite_req).unwrap();
    let code_file = tmp.0.join("enroll.code");
    std::fs::write(&code_file, &invite.code).unwrap();

    let yard_token_file = tmp.0.join("yard.token");
    std::fs::write(&yard_token_file, "yard-blind-tok\n").unwrap();
    let fake_yard = FakeYardServer::start("yard-blind-tok", false).await;
    fake_yard.state.lock().unwrap().templates[0].max = 4;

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
            auth_files: BTreeMap::new(),
            agents: vec![AgentApp::ClaudeCode],
            tools: vec![],
            max: Some(4),
            affinity: Some(Affinity::Docket),
            max_bundle_mb: Some(128),
            idle: IdleOverrides::default(),
            egress_profile: None,
            sandbox_ttl: None,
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

    assert!(
        wait_for(Duration::from_secs(5), || {
            let core = plane.shared.lock();
            crate::control::views::provider_pools(core.store.conn()).unwrap_or_default().iter().any(|p| p.name == "mbp-k8s:rex-claude")
        })
        .await
    );

    // Open a `review` protocol docket so ending runs does NOT auto-close the docket.
    let pr_docket = {
        let mut core = plane.shared.lock();
        core.open(&crate::hub::Who::Hub, "PR #180 blind review round", json!({ "protocol": "review" })).unwrap()
    };

    let submit_role = |role_kind: &str, inst: &str, mode: &str| -> RunId {
        let spec = json!({
            "v": 1,
            "target": { "kind": "docket", "docket": pr_docket },
            "role": { "kind": role_kind, "instance": inst, "round": 1 },
            "agent": { "app": "claude-code" },
            "prompt": { "text": format!("Review {inst}") },
            "workspace": { "kind": "git", "repo": "acme/api", "head": head_sha, "mode": mode },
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
        .unwrap()
        .run
    };

    let r_blind1 = submit_role("reviewer", "r1", "blind");
    let r_blind2 = submit_role("reviewer", "r2", "blind");
    let r_checker = submit_role("checker", "c1", "isolated");

    // Wait until all 3 sandboxes are created in Yard AND all 3 attempts reach Reserved on distinct derived workers.
    assert!(
        wait_for(Duration::from_secs(8), || {
            let core = plane.shared.lock();
            [r_blind1, r_blind2, r_checker]
                .iter()
                .all(|&rid| cs::attempt(core.store.conn(), AttemptRef { run: rid, n: 1 }).ok().flatten().is_some_and(|a| a.worker_id.is_some() && a.phase != AttemptPhase::Offered))
        })
        .await,
        "all 3 parallel review runs reserved on sandboxes"
    );

    let sbx_for = |rid: RunId| -> (crate::execution::ids::WorkerId, String) {
        let core = plane.shared.lock();
        let wid = cs::attempt(core.store.conn(), AttemptRef { run: rid, n: 1 }).unwrap().unwrap().worker_id.unwrap();
        let (_, name) = cs::sandbox_worker_info(core.store.conn(), wid).unwrap().unwrap();
        (wid, name)
    };
    let (w_b1, sbx_b1) = sbx_for(r_blind1);
    let (w_b2, sbx_b2) = sbx_for(r_blind2);
    let (w_chk, sbx_chk) = sbx_for(r_checker);

    assert_ne!(sbx_b1, sbx_b2, "parallel blind reviewers must NEVER share a sandbox");
    assert_ne!(sbx_b1, sbx_chk, "blind reviewer must NEVER share sandbox with checker");
    assert_ne!(sbx_b2, sbx_chk, "blind reviewer must NEVER share sandbox with checker");
    assert_eq!(fake_yard.sandbox_names().len(), 3, "expected 3 distinct sandboxes in Yard");

    // Verify distinct LABEL_AFFINITY for blind runs and 1 active offer per sandbox in ANN_OFFERS.
    let docket_aff = super::connector::affinity_hash(&pr_docket);
    let sb1 = fake_yard.sandbox_of(&sbx_b1).unwrap();
    let sb2 = fake_yard.sandbox_of(&sbx_b2).unwrap();
    let sbc = fake_yard.sandbox_of(&sbx_chk).unwrap();
    assert_ne!(sb1.labels.get(LABEL_AFFINITY), sb2.labels.get(LABEL_AFFINITY), "blind runs have distinct affinity labels");
    assert_ne!(sb1.labels.get(LABEL_AFFINITY).map(String::as_str), Some(docket_aff.as_str()));
    assert_ne!(sb2.labels.get(LABEL_AFFINITY).map(String::as_str), Some(docket_aff.as_str()));
    assert_eq!(sbc.labels.get(LABEL_AFFINITY).map(String::as_str), Some(docket_aff.as_str()), "non-blind checker uses docket affinity");
    for sb in [&sb1, &sb2, &sbc] {
        let offers: Vec<Value> = serde_json::from_str(sb.annotations.get(ANN_OFFERS).unwrap()).unwrap();
        assert_eq!(offers.len(), 1, "each slots=1 sandbox holds exactly 1 active offer");
    }

    // Helper: advance a reserved sandbox attempt through Studio's issued Bind + Activate
    // commands and end it with a real ML-DSA-65 signed DSSE receipt.
    let end_with_receipt = |rid: RunId, wid: crate::execution::ids::WorkerId, sbx_name: &str| {
        use crate::execution::wire::Command;
        let files = fake_yard.files_of(sbx_name).unwrap();
        let raw_seed = String::from_utf8(files["receipt-seed"].clone()).unwrap();
        let (alg, seed) = crate::crypto::parse_seed_file(&raw_seed).unwrap();
        let key = crate::record::keys::Key::from_seed_with_alg("sbx-receipt", alg, seed.as_bytes()).unwrap();
        let control = cs::control_id(plane.shared.lock().store.conn()).unwrap();
        let attempt = AttemptRef { run: rid, n: 1 };
        let principal = Principal::Worker { worker: wid, enrollment: 1 };
        let mk_ev = |seq: u64, lane: Lane, body: &EventBody| -> WireEvent {
            let bytes = serde_json::to_string(body).unwrap();
            WireEvent { stream: Stream::Attempt { attempt }, seq, event: EventId(cs::new_id()), lane, digest: Digest::of(bytes.as_bytes()), bytes }
        };
        let block = format!("block:{sbx_name}");
        let b_id = {
            let mut core = plane.shared.lock();
            crate::control::admit::batch(&mut core, &principal, &[mk_ev(1, Lane::Run, &EventBody::Prepared { cwd: "/work".into(), head: None, tree: None })]).unwrap();
            cs::outbox_pending(core.store.conn(), &cs::worker_principal(wid))
                .unwrap()
                .into_iter()
                .find_map(|c| match c.body {
                    Command::Bind(b) if b.attempt == attempt => Some(b.binding),
                    _ => None,
                })
                .expect("Studio issued Command::Bind")
        };
        let binding = crate::execution::binding::Binding {
            binding: b_id,
            attempt,
            generation: 1,
            worker: wid,
            runtime: crate::execution::worker::RuntimeKind::Rex,
            instance: "sbx-inst".into(),
            session: "session:1".into(),
            window: None,
            block: block.clone(),
            label: pr_docket.clone(),
            agent_session: None,
            correlation: None,
            state: crate::execution::binding::BindingState::Live,
        };
        let act_id = {
            let mut core = plane.shared.lock();
            crate::control::admit::batch(
                &mut core,
                &principal,
                &[mk_ev(2, Lane::Run, &EventBody::Bound { binding }), mk_ev(3, Lane::Run, &EventBody::Registered { binding: b_id, block })],
            )
            .unwrap();
            cs::outbox_pending(core.store.conn(), &cs::worker_principal(wid))
                .unwrap()
                .into_iter()
                .find_map(|c| match c.body {
                    Command::Activate(a) if a.attempt == attempt => Some(a.activation),
                    _ => None,
                })
                .expect("Studio issued Command::Activate")
        };
        let receipt = Receipt {
            v: 1,
            class: ReceiptClass::Worker,
            control,
            worker: wid,
            enrollment: 1,
            boot: BootId(cs::new_id()),
            attempt,
            binding: Some((b_id, 1)),
            outcome: Outcome::Exited,
            reason: ReasonCode::PaneClosed,
            exit: Some(0),
            events_through: 4,
            workspace: WorkspaceDisposition::Released,
            outputs: vec![],
            at: crate::time::now_ms(),
        };
        let env = Envelope::sign_as(RECEIPT_PAYLOAD_TYPE, &serde_json::to_vec(&receipt).unwrap(), &key);
        let receipt_json = serde_json::to_string(&env).unwrap();
        let mut core = plane.shared.lock();
        crate::control::admit::batch(
            &mut core,
            &principal,
            &[mk_ev(4, Lane::Run, &EventBody::Started { activation: act_id, binding: b_id, generation: 1 }), mk_ev(5, Lane::Run, &EventBody::Ended { receipt: receipt_json })],
        )
        .unwrap();
        core.workers.poke(&cs::provider_principal(conn.provider_id));
    };

    // End both blind reviewers while the PR docket stays OPEN -> immediate ReleaseSandbox(keep_volume=false, reason="blind_run_ended") -> Yard Phase::Deleted!
    end_with_receipt(r_blind1, w_b1, &sbx_b1);
    end_with_receipt(r_blind2, w_b2, &sbx_b2);

    assert!(
        wait_for(Duration::from_secs(6), || {
            fake_yard.sandbox_of(&sbx_b1).is_some_and(|s| s.phase == Phase::Deleted && s.volume == VolumeState::Deleted)
                && fake_yard.sandbox_of(&sbx_b2).is_some_and(|s| s.phase == Phase::Deleted && s.volume == VolumeState::Deleted)
        })
        .await,
        "blind review sandboxes and PVCs deleted immediately on attempt end while PR docket stays open"
    );

    // End the non-blind checker while the PR docket stays OPEN -> ReleaseSandbox(keep_volume=true) -> Phase::Released + VolumeState::Kept + ANN_OFFERS cleared!
    end_with_receipt(r_checker, w_chk, &sbx_chk);
    assert!(
        wait_for(Duration::from_secs(6), || {
            fake_yard.sandbox_of(&sbx_chk).is_some_and(|s| s.phase == Phase::Released && s.volume == VolumeState::Kept && !s.annotations.contains_key(ANN_OFFERS))
        })
        .await,
        "non-blind checker kept its volume on open PR docket and cleared ANN_OFFERS"
    );

    // Sequential non-blind checker on the SAME open PR docket reuses the idle kept checker sandbox!
    let r_checker2 = submit_role("checker", "c2", "isolated");
    assert!(
        wait_for(Duration::from_secs(8), || {
            let core = plane.shared.lock();
            cs::attempt(core.store.conn(), AttemptRef { run: r_checker2, n: 1 }).ok().flatten().is_some_and(|a| a.worker_id == Some(w_chk) && a.phase != AttemptPhase::Offered)
        })
        .await,
        "sequential non-blind checker reused idle kept checker sandbox"
    );
    assert_eq!(fake_yard.sandbox_names().len(), 3, "no 4th sandbox created when reusing idle kept volume");

    conn.stop();
}

/// S-180 PR 3 Slice 2 E2E:
/// Opt-in `execution.auto_pools` with real `Plane`, `FakeYardServer`, and `yard::connector`:
/// - Empty default NEVER places `--auto` onto a provider pool.
/// - Opting in `mbp-k8s:rex-claude` places `--auto` onto the pool, persists `exec_attempts.pool`,
///   tracks it in `pools_of()`, resolves `CapacityReserved` capabilities from `a.pool`, and still
///   excludes `--auto --requires os:macos` from the Linux pool.
#[tokio::test]
async fn yard_opt_in_auto_pools_end_to_end_tracks_exec_attempts_pool() {
    use crate::execution::ids::AttemptRef;
    use crate::execution::state::{AttemptPhase, RunStatus};

    let _yard_lock = YARD_TEST_LOCK.lock().await;
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let tmp = TestDir(std::env::temp_dir().join(format!("wh-yard-s180-auto-{}", random_id().short())));
    std::fs::create_dir_all(&tmp.0).unwrap();

    let settings_path = tmp.0.join("settings.json");
    std::fs::write(&settings_path, "{}\n").unwrap();
    let _env = crate::settings::EnvGuard::set(&[("WH_SETTINGS", Some(settings_path.as_path()))]);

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
    std::fs::write(&yard_token_file, "yard-auto-tok\n").unwrap();
    let fake_yard = FakeYardServer::start("yard-auto-tok", false).await;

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
            auth_files: BTreeMap::new(),
            agents: vec![AgentApp::ClaudeCode],
            tools: vec![],
            max: Some(2),
            affinity: None,
            max_bundle_mb: Some(128),
            idle: IdleOverrides::default(),
            egress_profile: None,
            sandbox_ttl: None,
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

    assert!(
        wait_for(Duration::from_secs(5), || {
            let core = plane.shared.lock();
            crate::control::views::provider_pools(core.store.conn()).unwrap_or_default().iter().any(|p| p.name == "mbp-k8s:rex-claude")
        })
        .await
    );

    // 1. Default-off: `execution.auto_pools` is empty -> `--auto` run MUST stay Queued.
    let spec_auto = json!({
        "v": 1,
        "target": { "kind": "new_docket" },
        "role": { "kind": "agent" },
        "agent": { "app": "claude-code" },
        "prompt": { "text": "Auto run on opted-in pool" },
        "workspace": { "kind": "git", "repo": "acme/api", "head": head_sha, "base": head_sha, "mode": "isolated" },
        "placement": { "mode": "auto" }
    });
    let r_auto = crate::control::dispatch::submit(
        &plane.shared,
        &crate::control::dispatch::Submitter::Owner,
        serde_json::from_value(json!({ "v": 1, "request_id": cs::new_id(), "spec": spec_auto })).unwrap(),
        crate::control::dispatch::Origin::Api,
        crate::control::dispatch::PolicyInput::start(),
    )
    .unwrap()
    .run;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(cs::run(plane.shared.lock().store.conn(), r_auto).unwrap().unwrap().status, RunStatus::Queued);
    assert!(fake_yard.sandbox_names().is_empty(), "empty auto_pools must never place --auto onto a provider pool");

    // 2. Opt in `mbp-k8s:rex-claude` in `execution.auto_pools`, and also submit a `--requires os:macos` run.
    std::fs::write(&settings_path, "{\"execution\":{\"auto_pools\":[\"mbp-k8s:rex-claude\"]}}\n").unwrap();
    let spec_macos = json!({
        "v": 1,
        "target": { "kind": "new_docket" },
        "role": { "kind": "agent" },
        "agent": { "app": "claude-code" },
        "prompt": { "text": "macOS-only run" },
        "workspace": { "kind": "git", "repo": "acme/api", "head": head_sha, "base": head_sha, "mode": "isolated" },
        "placement": { "mode": "auto", "requires": ["os:macos"] }
    });
    let r_macos = crate::control::dispatch::submit(
        &plane.shared,
        &crate::control::dispatch::Submitter::Owner,
        serde_json::from_value(json!({ "v": 1, "request_id": cs::new_id(), "spec": spec_macos })).unwrap(),
        crate::control::dispatch::Origin::Api,
        crate::control::dispatch::PolicyInput::start(),
    )
    .unwrap()
    .run;
    plane.shared.lock().runs.wake();

    // `r_auto` is placed on `mbp-k8s:rex-claude`, populates `exec_attempts.pool`, and CapacityReserved derives the sandbox worker with pool capabilities.
    assert!(
        wait_for(Duration::from_secs(8), || {
            let core = plane.shared.lock();
            cs::attempt(core.store.conn(), AttemptRef { run: r_auto, n: 1 }).ok().flatten().is_some_and(|a| a.worker_id.is_some() && a.phase != AttemptPhase::Offered)
        })
        .await,
        "opted-in --auto run placed and reserved via provider pool"
    );
    {
        let core = plane.shared.lock();
        let c = core.store.conn();
        let a = cs::attempt(c, AttemptRef { run: r_auto, n: 1 }).unwrap().unwrap();
        assert_eq!(a.pool.as_deref(), Some("mbp-k8s:rex-claude"), "exec_attempts.pool must record chosen --auto pool");
        let caps_json: String = c.query_row("SELECT capabilities FROM exec_workers WHERE worker_id = ?1", [a.worker_id.unwrap().hex()], |r| r.get(0)).unwrap();
        let caps: crate::execution::worker::Capabilities = serde_json::from_str(&caps_json).unwrap();
        assert_eq!(caps.os, "linux");
        assert!(caps.tools.contains("gvisor"), "pool offer capabilities include gvisor isolation tool tag");
        let r_row = cs::run(c, r_auto).unwrap().unwrap();
        let (_, _, pools, auto_pools) = crate::control::dispatch::candidates_with_pools(c, &r_row, &r_row.spec().unwrap()).unwrap();
        assert!(auto_pools.contains("mbp-k8s:rex-claude"), "effective auto_pools contains mbp-k8s:rex-claude");
        let po = pools.iter().find(|p| p.pool == "mbp-k8s:rex-claude").expect("pool candidate present");
        assert_eq!(po.preparing, 1, "pools_of() must count auto-placed attempt via exec_attempts.pool");
        assert_eq!(cs::run(c, r_macos).unwrap().unwrap().status, RunStatus::Queued, "--requires os:macos must exclude Linux provider pool");
    }

    conn.stop();
}

/// PR 4a end-to-end: connector advertises `egress_profile` + `isolation` into
/// enriched `GET /api/v1/placement/targets`, maps `sandbox_ttl` to Yard
/// `SandboxSpec.ttl`, and piggybacks `ProviderHealth` onto `ExchangeRequest`
/// -> `exec_providers.health_json` -> `ProviderView.health`.
#[tokio::test]
async fn s180_pr4_connector_egress_ttl_and_provider_health_e2e() {
    use crate::execution::ids::AttemptRef;
    use crate::execution::state::AttemptPhase;

    let _lock = YARD_TEST_LOCK.lock().await;
    let _env_lock = crate::settings::ENV_LOCK.lock().await;

    let tmp = TestDir(std::env::temp_dir().join(format!("wh-yard-pr4-e2e-{}", random_id().short())));
    std::fs::create_dir_all(&tmp.0).unwrap();
    let settings_path = tmp.0.join("settings.json");
    std::fs::write(&settings_path, "{\"execution\":{\"auto_pools\":[\"mbp-k8s:rex-claude\"]}}\n").unwrap();
    let _env_guard = crate::settings::EnvGuard::set(&[("WH_SETTINGS", Some(settings_path.as_path()))]);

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

    let yard_token = "yard-secret-pr4-e2e-token";
    let fake_yard = FakeYardServer::start(yard_token, false).await;

    let token_file = tmp.0.join("yard.token");
    std::fs::write(&token_file, format!("{yard_token}\n")).unwrap();
    let invite_req: InviteRequest = serde_json::from_value(json!({
        "label": "mbp-k8s",
        "kind": "provider",
        "grant": { "roles": ["agent"], "projects": ["acme/*"], "pools": ["mbp-k8s:rex-claude"], "trust": "sandbox" }
    }))
    .unwrap();
    let invite = enroll::invite(&plane.shared, invite_req).unwrap();
    let code_file = tmp.0.join("enroll.code");
    std::fs::write(&code_file, format!("{}\n", invite.code)).unwrap();

    let cfg = ConnectorConfig {
        control_url: plane.url(),
        control_socks5: None,
        yard_url: fake_yard.url(),
        yard_token_file: token_file,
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
            auth_files: BTreeMap::new(),
            agents: vec![AgentApp::ClaudeCode],
            tools: vec![],
            max: Some(2),
            affinity: None,
            max_bundle_mb: Some(128),
            idle: IdleOverrides::default(),
            egress_profile: Some("review".into()),
            sandbox_ttl: Some("2h".into()),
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

    // Wait for connector registration + first health probe piggybacked on exchange.
    assert!(
        wait_for(Duration::from_secs(8), || { providers::get_one(&plane.shared, "mbp-k8s").ok().is_some_and(|v| !v.pools.is_empty() && v.health.is_some()) }).await,
        "provider registered pools and reported ProviderHealth"
    );

    let view = providers::get_one(&plane.shared, "mbp-k8s").unwrap();
    let health = view.health.expect("ProviderView.health populated");
    assert!(health.yard_ok, "health.yard_ok should be true: {health:?}");
    assert_eq!(health.codex_auth.as_deref(), Some("unconfigured"));
    assert!(health.checked_at.is_some());
    assert_eq!(view.pools[0].offer.as_ref().and_then(|o| o.egress_profile.as_deref()), Some("review"));
    assert_eq!(view.pools[0].offer.as_ref().and_then(|o| o.isolation.as_deref()), Some("gvisor"));

    // Verify enriched PlacementTarget contract via control::placement::targets().
    {
        let core = plane.shared.lock();
        let f = crate::control::dispatch::facts(&core);
        let (snap, _) = crate::control::dispatch::snapshot_on(core.store.conn(), &f, &crate::control::dispatch::Settings::now()).unwrap();
        let t = serde_json::to_value(crate::control::placement::targets(&snap, None, false)).unwrap();
        let targets = t["targets"].as_array().unwrap();
        assert_eq!(targets[0]["kind"], "auto");
        assert_eq!(targets[0]["auto_pools"], json!(["mbp-k8s:rex-claude"]));
        assert_eq!(targets[0]["note"], "the best worker for each run (includes sandbox pools)");
        let pool_t = targets.iter().find(|x| x["pool"] == "mbp-k8s:rex-claude").expect("provider pool target");
        assert_eq!(pool_t["pool_kind"], "provider");
        assert_eq!(pool_t["provider_label"], "mbp-k8s");
        assert_eq!(pool_t["isolation"], "gvisor");
        assert_eq!(pool_t["egress_profile"], "review");
        assert_eq!(pool_t["max_sandboxes"], 2);
        assert_eq!(pool_t["auto_eligible"], true);
    }

    // Submit a run to the pool -> connector creates Yard sandbox with `ttl: "2h"`.
    let spec = json!({
        "v": 1,
        "target": { "kind": "new_docket" },
        "role": { "kind": "agent" },
        "agent": { "app": "claude-code" },
        "prompt": { "text": "Check sandbox_ttl" },
        "workspace": { "kind": "git", "repo": "acme/api", "head": head_sha, "base": head_sha, "mode": "isolated" },
        "placement": { "mode": "pool", "pool": "mbp-k8s:rex-claude" }
    });
    let run_id = crate::control::dispatch::submit(
        &plane.shared,
        &crate::control::dispatch::Submitter::Owner,
        serde_json::from_value(json!({ "v": 1, "request_id": cs::new_id(), "spec": spec })).unwrap(),
        crate::control::dispatch::Origin::Api,
        crate::control::dispatch::PolicyInput::start(),
    )
    .unwrap()
    .run;
    plane.shared.lock().runs.wake();

    assert!(
        wait_for(Duration::from_secs(8), || {
            let core = plane.shared.lock();
            cs::attempt(core.store.conn(), AttemptRef { run: run_id, n: 1 }).ok().flatten().is_some_and(|a| a.worker_id.is_some() && a.phase != AttemptPhase::Offered)
        })
        .await,
        "sandbox reserved on Yard"
    );
    let names = fake_yard.sandbox_names();
    assert_eq!(names.len(), 1);
    assert_eq!(fake_yard.ttl_of(&names[0]).as_deref(), Some("2h"), "PoolMapping.sandbox_ttl must be sent on Yard SandboxSpec.ttl");

    conn.stop();
}

/// PR 4a read-only `wh yard doctor`: verifies healthy config, token permission
/// warnings, missing templates, unreachable SOCKS5, and guarantees secrets never
/// leak into report output.
#[tokio::test]
async fn s180_pr4_yard_doctor_checks_config_secrets_templates_and_socks5() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    let tmp = TestDir(std::env::temp_dir().join(format!("wh-yard-doctor-{}", random_id().short())));
    std::fs::create_dir_all(&tmp.0).unwrap();
    let secret = "SUPER_SECRET_YARD_TOKEN_987654321";
    let fake_yard = FakeYardServer::start(secret, false).await;

    // Live local TCP listener acting as a reachable SOCKS5 endpoint.
    let socks_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let socks_addr = socks_listener.local_addr().unwrap();

    let token_file = tmp.0.join("yard.token");
    std::fs::write(&token_file, format!("{secret}\n")).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o600)).unwrap();

    let state_dir = tmp.0.join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let cfg_path = tmp.0.join("connector.json");

    let write_cfg = |template: &str, socks: Option<String>, tok: &std::path::Path| {
        let cfg = json!({
            "control_url": "https://studio.example.ts.net:7500",
            "control_socks5": socks,
            "yard_url": fake_yard.url(),
            "yard_token_file": tok,
            "provider_label": "gke-us",
            "state_dir": state_dir,
            "pools": [{
                "pool": "gke-us:rex-claude",
                "template": template,
                "agents": ["claude-code"],
                "egress_profile": "review",
                "sandbox_ttl": "4h"
            }]
        });
        std::fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
    };

    // 1. Healthy config + 0600 token + valid template + reachable SOCKS5 -> ok == true, zero secrets in output.
    write_cfg("rex-claude-wh", Some(socks_addr.to_string()), &token_file);
    let rep_ok = super::doctor(&cfg_path).await;
    assert!(rep_ok.ok && rep_ok.bad == 0 && rep_ok.warn == 0, "expected clean doctor report: {rep_ok:?}");
    let json_ok = serde_json::to_string(&rep_ok).unwrap();
    assert!(!json_ok.contains(secret), "yard doctor must never print secrets: {json_ok}");

    // 2. Permissive token mode (0644) -> warn, still no secret leak.
    #[cfg(unix)]
    {
        std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let rep_perm = super::doctor(&cfg_path).await;
        assert!(rep_perm.ok && rep_perm.warn >= 1, "expected 0644 token warning: {rep_perm:?}");
        assert!(rep_perm.checks.iter().any(|c| c.check == "yard_token" && c.level == "warn"));
        assert!(!serde_json::to_string(&rep_perm).unwrap().contains(secret));
        std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    // 3. Missing Yard template -> bad.
    write_cfg("nonexistent-template", Some(socks_addr.to_string()), &token_file);
    let rep_tmpl = super::doctor(&cfg_path).await;
    assert!(!rep_tmpl.ok && rep_tmpl.bad >= 1, "expected missing template failure: {rep_tmpl:?}");
    assert!(rep_tmpl.checks.iter().any(|c| c.check == "yard_templates" && c.level == "bad" && c.text.contains("nonexistent-template")));

    // 4. Unreachable control_socks5 -> bad.
    drop(socks_listener);
    write_cfg("rex-claude-wh", Some(socks_addr.to_string()), &token_file);
    let rep_socks = super::doctor(&cfg_path).await;
    assert!(!rep_socks.ok && rep_socks.bad >= 1, "expected unreachable SOCKS5 failure: {rep_socks:?}");
    assert!(rep_socks.checks.iter().any(|c| c.check == "control_socks5" && c.level == "bad"));

    // 5. Missing token file -> bad (and fails Yard auth too), zero secret leak.
    let missing_tok = tmp.0.join("missing.token");
    write_cfg("rex-claude-wh", None, &missing_tok);
    let rep_tok = super::doctor(&cfg_path).await;
    assert!(!rep_tok.ok && rep_tok.bad >= 1);
    assert!(rep_tok.checks.iter().any(|c| c.check == "yard_token" && c.level == "bad"));
    assert!(!serde_json::to_string(&rep_tok).unwrap().contains(secret));
}
