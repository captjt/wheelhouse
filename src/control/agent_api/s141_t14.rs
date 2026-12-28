//! Task 1.4 tests: synchronous centralized memory hand-outs on remote workers
//! and direct sandboxes, `/agent/v1/*` CLI parity (`intent`, `show`, `set`,
//! `whoami`, `messages`, `memory/forget`), cross-docket isolation, and
//! `reported_by` attribution on remote notes/memories/artifacts.

use super::*;
use axum::body::Body;
use axum::http::{Method, Request, header};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::execution::ids::{ActivationId, AttemptRef, BindingId, ControlId, Digest, OfferId, ProviderId, RequestId, RunId, WorkerId};
use crate::execution::spec::{AgentApp, AgentProfile, IsolationMode, Placement, Priority, Resources, RoleKind, RoleSpec, RunSpec, SPEC_VERSION, Target, WorkspaceSpec};
use crate::hub::{Core, Shared, Who};
use crate::record::Key;
use std::collections::BTreeSet;

struct Fixture {
    shared: Shared,
    control: ControlId,
    docket: String,
    other_docket: String,
    worker: WorkerId,
    worker_key: Key,
    binding: BindingId,
    secret: String,
    sandbox_worker: WorkerId,
    sandbox_binding: BindingId,
    sandbox_secret: String,
    sandbox_docket: String,
}

fn setup_fixture() -> Fixture {
    let mut c = crate::hub::test_core();
    let control = ControlId(cs::new_id());
    c.store.meta_set(cs::META_CONTROL, &control.hex()).unwrap();
    c.store.meta_set(cs::META_AUTHORITY, "1").unwrap();
    let now = crate::time::now_ms();

    let docket = c.open(&Who::Owner, "Remote Mac work", json!({})).unwrap();
    let other_docket = c.open(&Who::Owner, "Other private docket", json!({})).unwrap();
    let sandbox_docket = c.open(&Who::Owner, "Sandbox work", json!({})).unwrap();

    // Seed Studio's centralized memory store for `acme/api` and `acme/other`.
    crate::memory::remember(
        &mut c,
        &Who::Owner,
        crate::memory::Write {
            repo: "acme/api".into(),
            body: "Always release the hub lock before running git subprocesses or HTTP calls.".into(),
            subject: Some("Hub lock discipline".into()),
            summary: Some("Never hold Shared::lock across git or HTTP.".into()),
            typ: Some("gotcha".into()),
            cites: Vec::new(),
            taint: Vec::new(),
            replaces: None,
            aka: Some("lock ordering deadlock".into()),
            source: None,
        },
    )
    .unwrap();
    crate::memory::remember(
        &mut c,
        &Who::Owner,
        crate::memory::Write {
            repo: "acme/other".into(),
            body: "Other repo secret convention.".into(),
            subject: Some("Other repo note".into()),
            summary: None,
            typ: Some("decision".into()),
            cites: Vec::new(),
            taint: Vec::new(),
            replaces: None,
            aka: None,
            source: None,
        },
    )
    .unwrap();

    // 1. Remote Mac host worker (`laptop`) with a folder workspace run.
    let worker = WorkerId(cs::new_id());
    let worker_key = Key::from_seed("laptop", &[7u8; 32]).unwrap();
    let run = RunId(cs::new_id());
    let binding = BindingId(cs::new_id());
    let act = ActivationId(cs::new_id());
    let spec = RunSpec {
        v: SPEC_VERSION,
        target: Target::Docket { docket: docket.clone() },
        role: RoleSpec { kind: RoleKind::Agent, instance: None, label: None, round: None },
        agent: AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
        prompt: None,
        workspace: WorkspaceSpec::Folder { path: "/Users/jordan/git/acme/api".into() },
        placement: Placement::Pin { worker, requires: BTreeSet::new() },
        resources: Resources { slots: 1 },
        priority: Priority::Normal,
        title: None,
    };
    let spec_s = serde_json::to_string(&spec).unwrap();
    let secret = mint(&worker_key, control, binding, 1);

    // 2. Sandbox worker under an active provider with a git workspace run (`acme/api`).
    let provider = ProviderId(cs::new_id());
    let provider_key = Key::from_seed("yard", &[9u8; 32]).unwrap();
    let sandbox_worker = WorkerId(cs::new_id());
    let sandbox_run = RunId(cs::new_id());
    let sandbox_binding = BindingId(cs::new_id());
    let sandbox_act = ActivationId(cs::new_id());
    let sandbox_spec = RunSpec {
        v: SPEC_VERSION,
        target: Target::Docket { docket: sandbox_docket.clone() },
        role: RoleSpec { kind: RoleKind::Agent, instance: None, label: None, round: None },
        agent: AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
        prompt: None,
        workspace: WorkspaceSpec::Git {
            repo: "acme/api".into(),
            base: None,
            head: crate::execution::ids::GitOid::parse(&"a".repeat(40)).unwrap(),
            mode: IsolationMode::Isolated,
            lineage: None,
        },
        placement: Placement::Auto { requires: BTreeSet::new() },
        resources: Resources { slots: 1 },
        priority: Priority::Normal,
        title: None,
    };
    let sandbox_spec_s = serde_json::to_string(&sandbox_spec).unwrap();
    let sandbox_secret = mint(&provider_key, control, sandbox_binding, 1);

    {
        let conn = c.store.conn_for_tests();
        conn.execute(
            "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, created_at, updated_at)
             VALUES (?1, 'host', 'laptop', ?2, 1, 'active', '{}', ?3, ?3)",
            params![worker.hex(), worker_key.keyid(), now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO exec_runs (run_id, docket, ordinal, role_kind, spec, spec_digest, policy, principal, origin, desired, status, revision, current_n, created_at, updated_at)
             VALUES (?1, ?2, 1, 'agent', ?3, ?4, '{}', 'owner', 'api', 'run', 'running', 1, 1, ?5, ?5)",
            params![run.hex(), docket, spec_s, Digest::of(spec_s.as_bytes()).as_str(), now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO exec_attempts (run_id, n, worker_id, enrollment, phase, revision, activation, kind, offer_id, workspace_key, created_at, updated_at)
             VALUES (?1, 1, ?2, 1, 'running', 1, 'required', 'remote', ?3, 'folder:/Users/jordan/git/acme/api', ?4, ?4)",
            params![run.hex(), worker.hex(), OfferId(cs::new_id()).hex(), now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO exec_bindings (binding_id, run_id, n, generation, worker_id, runtime, instance, label, activation, correlation, state, block, created_at, updated_at)
             VALUES (?1, ?2, 1, 1, ?3, 'rex', 'inst-1', ?4, 'required', ?5, 'live', 'block:10', ?6, ?6)",
            params![binding.hex(), run.hex(), worker.hex(), docket, crate::execution::ids::CorrelationId(cs::new_id()).hex(), now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO exec_activations (activation_id, binding_id, run_id, n, intent_revision, state, issued_at)
             VALUES (?1, ?2, ?3, 1, 1, 'consumed', ?4)",
            params![act.hex(), binding.hex(), run.hex(), now],
        )
        .unwrap();
        claim(conn, worker, &ClaimReq { activation: act, generation: 1, hash: hash(&secret) }).unwrap().unwrap();

        conn.execute(
            "INSERT INTO exec_providers (provider_id, kind, label, key, enrollment, state, grant_json, created_at, updated_at)
             VALUES (?1, 'yard', 'yard-1', ?2, 1, 'active', '{}', ?3, ?3)",
            params![provider.hex(), provider_key.keyid(), now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO exec_workers (worker_id, kind, label, provider_id, sandbox, enrollment, state, grant_json, created_at, updated_at)
             VALUES (?1, 'sandbox', 'sb-1', ?2, 'pod-1', 1, 'active', '{}', ?3, ?3)",
            params![sandbox_worker.hex(), provider.hex(), now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO exec_runs (run_id, docket, ordinal, role_kind, spec, spec_digest, policy, principal, origin, desired, status, revision, current_n, created_at, updated_at)
             VALUES (?1, ?2, 1, 'agent', ?3, ?4, '{}', 'owner', 'api', 'run', 'running', 1, 1, ?5, ?5)",
            params![sandbox_run.hex(), sandbox_docket, sandbox_spec_s, Digest::of(sandbox_spec_s.as_bytes()).as_str(), now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO exec_attempts (run_id, n, worker_id, provider_id, enrollment, phase, revision, activation, kind, offer_id, workspace_key, created_at, updated_at)
             VALUES (?1, 1, ?2, ?3, 1, 'running', 1, 'required', 'remote', ?4, 'git:acme/api:isolated:1', ?5, ?5)",
            params![sandbox_run.hex(), sandbox_worker.hex(), provider.hex(), OfferId(cs::new_id()).hex(), now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO exec_bindings (binding_id, run_id, n, generation, worker_id, runtime, instance, label, activation, correlation, state, block, created_at, updated_at)
             VALUES (?1, ?2, 1, 1, ?3, 'rex', 'inst-sb', ?4, 'required', ?5, 'live', 'block:20', ?6, ?6)",
            params![sandbox_binding.hex(), sandbox_run.hex(), sandbox_worker.hex(), sandbox_docket, crate::execution::ids::CorrelationId(cs::new_id()).hex(), now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO exec_activations (activation_id, binding_id, run_id, n, intent_revision, state, issued_at)
             VALUES (?1, ?2, ?3, 1, 1, 'consumed', ?4)",
            params![sandbox_act.hex(), sandbox_binding.hex(), sandbox_run.hex(), now],
        )
        .unwrap();
        claim(conn, sandbox_worker, &ClaimReq { activation: sandbox_act, generation: 1, hash: hash(&sandbox_secret) }).unwrap().unwrap();
    }

    let _ = (RequestId(cs::new_id()), AttemptRef { run, n: 1 });
    Fixture { shared: Shared::new(c), control, docket, other_docket, worker, worker_key, binding, secret, sandbox_worker, sandbox_binding, sandbox_secret, sandbox_docket }
}

async fn call_worker(f: &Fixture, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let bytes = body.map(|v| serde_json::to_vec(&v).unwrap()).unwrap_or_default();
    let now_ms = crate::fleet::link::now_ms();
    let heads = crate::control::worker_api::sign_request(&f.worker_key, f.control, f.worker, 1, method.as_str(), path, &bytes, now_ms);
    let app = routes(f.shared.clone()).with_state(f.shared.clone());
    let mut rb = Request::builder().method(method).uri(path).header(header::AUTHORIZATION, format!("Bearer {}", f.secret)).header(header::CONTENT_TYPE, "application/json");
    for (k, v) in heads {
        rb = rb.header(k, v);
    }
    let req = rb.body(Body::from(bytes)).unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let out = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    let val = serde_json::from_slice(&out).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&out).into_owned()));
    (status, val)
}

async fn call_sandbox(f: &Fixture, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let bytes = body.map(|v| serde_json::to_vec(&v).unwrap()).unwrap_or_default();
    let app = routes(f.shared.clone()).with_state(f.shared.clone());
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {}", f.sandbox_secret))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(bytes))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let out = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    let val = serde_json::from_slice(&out).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&out).into_owned()));
    (status, val)
}

fn latest_entry(core: &Core, docket: &str, kind: &str) -> crate::record::Entry {
    core.store.entries(docket).unwrap().into_iter().filter_map(|s| s.entry().ok()).rfind(|e| e.kind == kind).unwrap()
}

#[tokio::test]
async fn centralized_memory_handouts_work_for_both_mac_worker_and_sandbox() {
    let _env_guard = crate::settings::ENV_LOCK.lock().await;
    let f = setup_fixture();

    // 1. Mac worker: POST /agent/v1/memory/context on SessionStart (digest mode) -> returns Studio's memory.
    let (s, v) = call_worker(
        &f,
        Method::POST,
        "/agent/v1/memory/context",
        Some(json!({
            "event": "SessionStart",
            "agent": "claude-code",
            "repo": "acme/api",
            "memory": "digest",
            "payload": { "session_id": "sess-mac-1" }
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let ctx_text = v["context"].as_str().expect("SessionStart digest must return context");
    assert!(ctx_text.contains("Hub lock discipline"), "context should include Studio memory: {ctx_text}");

    // Verify memory_log recorded the hand-out against the remote docket!
    let logged_docket: Option<String> = f
        .shared
        .lock()
        .store
        .conn()
        .query_row("SELECT docket FROM memory_log WHERE event = 'SessionStart' AND repo = 'acme/api' ORDER BY rowid DESC LIMIT 1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(logged_docket.as_deref(), Some(f.docket.as_str()));

    // 2. Mac worker: UserPromptSubmit with auto=true matches centralized memory via keywords/find.
    let (s, v) = call_worker(
        &f,
        Method::POST,
        "/agent/v1/memory/context",
        Some(json!({
            "event": "UserPromptSubmit",
            "agent": "claude-code",
            "repo": "acme/api",
            "memory": "recall",
            "memory_auto": true,
            "payload": { "session_id": "sess-mac-1", "prompt": "Should we hold Shared::lock while running git subprocesses?" }
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let prompt_ctx = v["context"].as_str().expect("UserPromptSubmit auto must return matching Studio memory");
    assert!(prompt_ctx.contains("Hub lock discipline"), "prompt context: {prompt_ctx}");

    // 3. Memory explicitly off returns no context.
    let (s, v) = call_worker(
        &f,
        Method::POST,
        "/agent/v1/memory/context",
        Some(json!({
            "event": "SessionStart",
            "agent": "claude-code",
            "repo": "acme/api",
            "memory": "off",
            "payload": {}
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(v.get("context").is_none() || v["context"].is_null());

    // 4. Direct sandbox: POST /agent/v1/hook returns memory context in ONE round trip using spec's git repo.
    let (s, v) = call_sandbox(
        &f,
        Method::POST,
        "/agent/v1/hook",
        Some(json!({
            "event": "SessionStart",
            "agent": "claude-code",
            "memory": "index",
            "payload": { "session_id": "sess-sb-1", "source": "startup" }
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["docket"], f.sandbox_docket);
    let sb_ctx = v["context"].as_str().expect("sandbox SessionStart hook must return memory context");
    assert!(sb_ctx.contains("Hub lock discipline"), "sandbox context: {sb_ctx}");

    let (s, v) = call_sandbox(
        &f,
        Method::POST,
        "/agent/v1/hook",
        Some(json!({
            "event": "UserPromptSubmit",
            "agent": "claude-code",
            "memory": "recall",
            "memory_auto": true,
            "payload": { "session_id": "sess-sb-1", "prompt": "Check lock ordering deadlock around git subprocesses" }
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let sb_prompt_ctx = v["context"].as_str().expect("sandbox UserPromptSubmit hook must return memory context");
    assert!(sb_prompt_ctx.contains("Hub lock discipline"), "sandbox prompt context: {sb_prompt_ctx}");

    // 5. Antigravity and Pi both get centralized memory on Mac worker and sandbox;
    // Antigravity skips follow-up model calls (`invocationNum > 0`).
    let (s, v) = call_worker(
        &f,
        Method::POST,
        "/agent/v1/memory/context",
        Some(json!({
            "event": "PreInvocation",
            "agent": "agy",
            "repo": "acme/api",
            "memory": "recall",
            "memory_auto": true,
            "payload": { "conversationId": "conv-mac-1", "lastUserInput": "Can we hold Shared::lock around git subprocesses?" }
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v["context"].as_str().is_some_and(|c| c.contains("Hub lock discipline")), "agy PreInvocation(0) context: {v}");

    let (s, v) = call_worker(
        &f,
        Method::POST,
        "/agent/v1/memory/context",
        Some(json!({
            "event": "PreInvocation",
            "agent": "agy",
            "repo": "acme/api",
            "memory": "recall",
            "memory_auto": true,
            "payload": { "conversationId": "conv-mac-1", "invocationNum": 1, "lastUserInput": "Can we hold Shared::lock around git subprocesses?" }
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v.get("context").is_none() || v["context"].is_null(), "agy PreInvocation(>0) must skip: {v}");

    let (s, v) = call_worker(
        &f,
        Method::POST,
        "/agent/v1/memory/context",
        Some(json!({
            "event": "SessionStart",
            "agent": "pi",
            "repo": "acme/api",
            "memory": "digest",
            "payload": { "session_id": "pi-sess-1" }
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v["context"].as_str().is_some_and(|c| c.contains("Hub lock discipline")), "pi SessionStart context: {v}");
    let _ = (f.sandbox_worker, f.sandbox_binding);
}

#[tokio::test]
async fn agent_v1_cli_parity_scoping_and_reported_by_attribution() {
    use base64::Engine;
    let f = setup_fixture();

    // 1. GET /agent/v1/whoami
    let (s, v) = call_worker(&f, Method::GET, "/agent/v1/whoami", None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["docket"], f.docket);
    assert_eq!(v["worker"], "laptop");
    assert_eq!(v["binding"], f.binding.hex());
    assert_eq!(v["agent"], true);

    // 2. POST /agent/v1/intent (own docket works + reported_by; cross-docket -> 403).
    let (s, v) =
        call_worker(&f, Method::POST, "/agent/v1/intent", Some(json!({ "docket": f.docket, "body": "## Goal\nShip centralized memory.\n\n## Acceptance\n- [ ] Tests pass" })))
            .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let intent_e = latest_entry(&f.shared.lock(), &f.docket, "intent");
    assert_eq!(intent_e.data["reported_by"]["worker"], f.worker.hex());
    assert_eq!(intent_e.data["reported_by"]["label"], "laptop");

    let (s, _) = call_worker(&f, Method::POST, "/agent/v1/intent", Some(json!({ "docket": f.other_docket, "body": "Hijack" }))).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "cross-docket intent must be 403");

    // 3. GET /agent/v1/show (own docket returns state+entries; cross-docket -> 403).
    let (s, v) = call_worker(&f, Method::GET, &format!("/agent/v1/show?docket={}", f.docket), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["docket"]["id"], f.docket);
    assert!(v["docket"]["intent"]["body"].as_str().unwrap().contains("Ship centralized memory"));
    let (s, _) = call_worker(&f, Method::GET, &format!("/agent/v1/show?docket={}", f.other_docket), None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "cross-docket show must be 403");

    // 4. POST /agent/v1/set (safe title update works with agent attribution; anyway=true -> 403;
    //    closing without witnessed evidence -> 409; cross-docket -> 403).
    let (s, v) = call_worker(&f, Method::POST, "/agent/v1/set", Some(json!({ "docket": f.docket, "title": "Updated remote title" }))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let set_e = latest_entry(&f.shared.lock(), &f.docket, "set");
    assert_eq!(set_e.data["title_source"], "agent");
    assert_eq!(set_e.data["reported_by"]["label"], "laptop");

    let (s, _) = call_worker(&f, Method::POST, "/agent/v1/set", Some(json!({ "docket": f.docket, "status": "done", "anyway": true, "reason": "trust me" }))).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "agent cannot close on owner's word");

    let (s, _) = call_worker(&f, Method::POST, "/agent/v1/set", Some(json!({ "docket": f.docket, "status": "done" }))).await;
    assert_eq!(s, StatusCode::CONFLICT, "agent cannot close docket with unmet acceptance items");

    let (s, _) = call_worker(&f, Method::POST, "/agent/v1/set", Some(json!({ "docket": f.other_docket, "title": "Nope" }))).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "cross-docket set must be 403");

    // 5. GET /agent/v1/messages & GET /agent/v1/messages/{n} (scoped strictly to own agent).
    let (own_msg_id, other_msg_id) = {
        let mut core = f.shared.lock();
        let now = crate::time::now_ms();
        let own_m_id = core
            .store
            .insert_message(&crate::store::Message {
                docket: Some(f.docket.clone()),
                from_addr: crate::messages::ME.into(),
                to_addr: format!("laptop/{}", f.docket),
                to_block: Some(live::message_key(f.binding)),
                subject: Some("Ping".into()),
                body: "Check logs".into(),
                status: "queued".into(),
                created_at: now.clone(),
                updated_at: now.clone(),
                ..Default::default()
            })
            .unwrap();
        let other_m_id = core
            .store
            .insert_message(&crate::store::Message {
                docket: Some(f.other_docket.clone()),
                from_addr: crate::messages::ME.into(),
                to_addr: "other/pane".into(),
                to_block: Some("block:999".into()),
                subject: Some("Private".into()),
                body: "Other pane only".into(),
                status: "queued".into(),
                created_at: now.clone(),
                updated_at: now,
                ..Default::default()
            })
            .unwrap();
        (own_m_id, other_m_id)
    };
    let (s, list) = call_worker(&f, Method::GET, "/agent/v1/messages", None).await;
    assert_eq!(s, StatusCode::OK, "{list}");
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["id"], own_msg_id);

    let (s, msg) = call_worker(&f, Method::GET, &format!("/agent/v1/messages/{own_msg_id}"), None).await;
    assert_eq!(s, StatusCode::OK, "{msg}");
    assert_eq!(msg["body"], "Check logs");

    let (s, _) = call_worker(&f, Method::GET, &format!("/agent/v1/messages/{other_msg_id}"), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "agent must not read another message");

    // 6. POST /agent/v1/note, /agent/v1/artifacts, /agent/v1/memory, /agent/v1/memory/forget -> reported_by + trust checks.
    let (s, v) = call_worker(&f, Method::POST, "/agent/v1/note", Some(json!({ "body": "Progress update" }))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let note_e = latest_entry(&f.shared.lock(), &f.docket, "note");
    assert_eq!(note_e.data["reported_by"]["worker"], f.worker.hex());
    assert_eq!(note_e.data["reported_by"]["label"], "laptop");

    let (s, v) = call_worker(
        &f,
        Method::POST,
        "/agent/v1/artifacts",
        Some(json!({
            "name": "report.md",
            "title": "Benchmark",
            "content": base64::engine::general_purpose::STANDARD.encode(b"# Bench\nfast\n"),
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let art_e = latest_entry(&f.shared.lock(), &f.docket, "artifact");
    assert_eq!(art_e.data["reported_by"]["worker"], f.worker.hex());
    assert_eq!(art_e.data["reported_by"]["label"], "laptop");

    // Create an agent-tier memory -> reported_by recorded.
    let (s, mem_v) = call_worker(
        &f,
        Method::POST,
        "/agent/v1/memory",
        Some(json!({ "repo": "acme/api", "body": "Run cargo test --bin wh for fast local unit tests.", "subject": "Fast unit tests" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{mem_v}");
    let agent_mem_id = mem_v["id"].as_str().unwrap().to_string();
    let mem_docket = mem_v["docket"].as_str().unwrap().to_string();
    let mem_e = latest_entry(&f.shared.lock(), &mem_docket, "memory");
    assert_eq!(mem_e.data["reported_by"]["worker"], f.worker.hex());
    assert_eq!(mem_e.data["reported_by"]["label"], "laptop");

    // Forgetting own agent-tier memory succeeds with reported_by.
    let (s, fv) = call_worker(&f, Method::POST, "/agent/v1/memory/forget", Some(json!({ "id": agent_mem_id, "why": "superseded by cargo nextest", "repo": "acme/api" }))).await;
    assert_eq!(s, StatusCode::OK, "{fv}");
    let forget_e = latest_entry(&f.shared.lock(), &mem_docket, "memory");
    assert_eq!(forget_e.data["forget"], true);
    assert_eq!(forget_e.data["reported_by"]["label"], "laptop");

    // Attempting to forget a person's accepted memory is refused (400).
    let accepted_id: String = f.shared.lock().store.conn().query_row("SELECT id FROM memory WHERE repo = 'acme/api' AND tier = 'accepted' LIMIT 1", [], |r| r.get(0)).unwrap();
    let (s, _) = call_worker(&f, Method::POST, "/agent/v1/memory/forget", Some(json!({ "id": accepted_id, "repo": "acme/api" }))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "agent cannot retire a person's accepted memory");

    // Attempting to forget another repo's memory is 404.
    let other_mem_id: String = f.shared.lock().store.conn().query_row("SELECT id FROM memory WHERE repo = 'acme/other' LIMIT 1", [], |r| r.get(0)).unwrap();
    let (s, _) = call_worker(&f, Method::POST, "/agent/v1/memory/forget", Some(json!({ "id": other_mem_id, "repo": "acme/api" }))).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "cross-repo forget must be 404");
}

#[tokio::test]
async fn agent_v1_checks_returns_studios_configured_check_specs() {
    let _env_guard = crate::settings::ENV_LOCK.lock().await;
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-t15-checks-{}", cs::new_id().hex())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let build_lua = dir.0.join("build.lua");
    std::fs::write(
        &build_lua,
        format!(
            r#"return {{ repos = {{ ["acme/api"] = {{ checkout = "{}", checks = {{ unit = {{ run = "cargo test", required = true, timeout = 300 }}, lint = {{ run = "cargo clippy", required = false }} }} }} }} }}"#,
            dir.0.display()
        ),
    )
    .unwrap();
    let _env = crate::settings::EnvGuard::set(&[("WH_BUILD_CONFIG", Some(&build_lua))]);
    let f = setup_fixture();

    // Mac worker (folder workspace) passes ?repo=acme/api -> Studio returns configured CheckSpecs.
    let (s, v) = call_worker(&f, Method::GET, "/agent/v1/checks?repo=acme/api", None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["repo"], "acme/api");
    let specs = v["checks"].as_array().unwrap();
    assert!(specs.iter().any(|c| c["name"] == "unit" && c["run"] == "cargo test" && c["required"] == true && c["timeout"] == 300), "{v}");
    assert!(specs.iter().any(|c| c["name"] == "lint" && c["run"] == "cargo clippy" && c["required"] == false), "{v}");

    // Sandbox (git workspace for acme/api) gets Studio's checks without needing ?repo=.
    let (s, v) = call_sandbox(&f, Method::GET, "/agent/v1/checks", None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["repo"], "acme/api");
    assert_eq!(v["checks"].as_array().unwrap().len(), 2);

    // Unconfigured repo is refused cleanly.
    let (s, _) = call_worker(&f, Method::GET, "/agent/v1/checks?repo=acme/unknown", None).await;
    assert_eq!(s, StatusCode::CONFLICT, "unconfigured repo must return InvalidState (409)");
}

#[tokio::test]
async fn remote_pane_hook_memory_handouts_cli_parity_and_offline_degradation() {
    use super::tests::{Pane, bound, driver, git_repo, until};
    use crate::control::dispatch::tests::wh_bin;
    use crate::execution::state::AttemptPhase;
    use crate::worker::remote::tests::{entries, pair, until_phase};

    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("t14e2e").await;
    driver(&b);
    git_repo(&b.work);

    // Seed Studio's centralized memory store for acme/api.
    {
        let mut core = a.shared.lock();
        crate::memory::remember(
            &mut core,
            &Who::Owner,
            crate::memory::Write {
                repo: "acme/api".into(),
                body: "Always release Shared::lock before running git subprocesses.".into(),
                subject: Some("Hub lock rule".into()),
                summary: Some("Release Shared::lock before git.".into()),
                typ: Some("gotcha".into()),
                cites: Vec::new(),
                taint: Vec::new(),
                replaces: None,
                aka: Some("deadlock subprocess".into()),
                source: None,
            },
        )
        .unwrap();
    }

    let run = a.submit(pin.worker, &b.work, "Ship centralized memory");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    let docket = a.run(run).docket;
    let bind = bound(&a, run);
    let mut p = Pane::of(&b, run);

    // 1. Real `wh hook` on SessionStart gets Studio's centralized memory hand-out AND journals Hook.
    let hook_cmd = format!(
        "printf '%s' '{{\"session_id\":\"sess-e2e-1\",\"cwd\":\"{}\"}}' | WH_MEMORY_MODE=digest '{}' hook --agent claude-code SessionStart",
        b.work.display(),
        wh_bin().display()
    );
    let (rc, out, err) = p.sh(&hook_cmd).await;
    assert_eq!(rc, 0, "SessionStart hook failed: {err}{out}");
    let hook_json: Value = serde_json::from_str(out.trim()).expect("hook stdout should be JSON with additionalContext");
    let ctx = hook_json["hookSpecificOutput"]["additionalContext"].as_str().expect("additionalContext missing");
    assert!(ctx.contains("Hub lock rule"), "expected Studio memory in SessionStart context: {ctx}");
    until("SessionStart hook event reaches Studio", || entries(&a, &docket).iter().any(|e| e.kind == "claim")).await;

    // 2. Real `wh hook` on UserPromptSubmit gets matching Studio memory hand-out.
    let prompt_cmd = format!(
        "printf '%s' '{{\"session_id\":\"sess-e2e-1\",\"cwd\":\"{}\",\"prompt\":\"Can we hold Shared::lock around git subprocesses?\"}}' | WH_MEMORY_MODE=recall WH_MEMORY_AUTO=1 '{}' hook --agent claude-code UserPromptSubmit",
        b.work.display(),
        wh_bin().display()
    );
    let (rc, out, err) = p.sh(&prompt_cmd).await;
    assert_eq!(rc, 0, "UserPromptSubmit hook failed: {err}{out}");
    let prompt_json: Value = serde_json::from_str(out.trim()).expect("prompt hook stdout should be JSON");
    let prompt_ctx = prompt_json["hookSpecificOutput"]["additionalContext"].as_str().expect("prompt additionalContext missing");
    assert!(prompt_ctx.contains("Hub lock rule"), "expected Studio memory in UserPromptSubmit context: {prompt_ctx}");

    // 3. Real CLI parity commands from remote pane: whoami, intent, show, set, inbox, read, remember, forget.
    let whoami = p.ok("whoami").await;
    assert!(whoami.contains(&docket) && whoami.contains("mbp"), "whoami: {whoami}");

    let intent_out = p.sh(&format!("printf '%s' '## Goal\nShip remote CLI parity.\n' | '{}' intent {docket} -", wh_bin().display())).await;
    assert_eq!(intent_out.0, 0, "wh intent failed: {}{}", intent_out.2, intent_out.1);

    let show_out = p.ok(&format!("show {docket}")).await;
    assert!(show_out.contains("chain intact") && show_out.contains("## Goal"), "wh show: {show_out}");
    let intent_read = p.ok(&format!("intent {docket}")).await;
    assert!(intent_read.contains("Ship remote CLI parity"), "wh intent read: {intent_read}");
    let (bad_rc, _, _) = p.wh("show S-999").await;
    assert_ne!(bad_rc, 0, "cross-docket wh show must be refused");

    let set_out = p.ok(&format!("set {docket} --title 'Renamed from remote pane'")).await;
    assert!(set_out.contains(&docket), "wh set: {set_out}");
    assert_eq!(a.shared.lock().store.state(&docket).unwrap().unwrap().title, "Renamed from remote pane");

    // Send a message from Studio owner to this remote binding, then verify `wh inbox` + `wh read`.
    let msg_id = {
        let mut core = a.shared.lock();
        let now = crate::time::now_ms();
        core.store
            .insert_message(&crate::store::Message {
                docket: Some(docket.clone()),
                from_addr: crate::messages::ME.into(),
                to_addr: format!("mbp/{}", bind.label),
                to_block: Some(live::message_key(bind.binding_id)),
                subject: Some("Status check".into()),
                body: "Please run clippy.".into(),
                status: "queued".into(),
                created_at: now.clone(),
                updated_at: now,
                ..Default::default()
            })
            .unwrap()
    };
    let inbox = p.ok("inbox").await;
    assert!(inbox.contains(&format!("#{msg_id}")) && inbox.contains("Status check"), "wh inbox: {inbox}");
    let read_msg = p.ok(&format!("read {msg_id}")).await;
    assert!(read_msg.contains("Please run clippy."), "wh read: {read_msg}");

    // Remember + forget via remote pane CLI.
    let rem = p.ok("remember --repo acme/api --subject 'Temp note' 'Temporary note for forget test.'").await;
    let rem_id = rem.split_whitespace().nth(1).unwrap().to_string();
    assert!(rem.starts_with("Remembered ") && rem_id.len() == 12, "wh remember id: {rem}");
    let forg = p.ok(&format!("forget {rem_id} --why 'no longer needed'")).await;
    assert!(forg.contains(&rem_id), "wh forget: {forg}");

    // 4. Graceful degradation when Studio is unreachable: hook exits 0 with empty stdout
    //    AND still journals EventBody::Hook locally in the worker's journal.
    let stream = crate::execution::wire::Stream::Attempt { attempt: AttemptRef { run, n: 1 } };
    let before_events = b.w.read(|t| t.next_seq(pin.control, &stream)).unwrap();
    drop(a);
    let offline_cmd = format!(
        "printf '%s' '{{\"session_id\":\"sess-e2e-1\",\"cwd\":\"{}\",\"prompt\":\"Offline test\"}}' | WH_MEMORY_MODE=recall WH_MEMORY_AUTO=1 '{}' hook --agent claude-code UserPromptSubmit",
        b.work.display(),
        wh_bin().display()
    );
    let (rc, out, err) = p.sh(&offline_cmd).await;
    assert_eq!(rc, 0, "offline hook must exit 0 gracefully: {err}{out}");
    assert!(out.trim().is_empty(), "offline hook must produce empty stdout, got: {out}");
    let after_events = b.w.read(|t| t.next_seq(pin.control, &stream)).unwrap();
    assert!(after_events > before_events, "worker must still journal Hook event while Studio is offline ({before_events} -> {after_events})");
}
