//! The owner API's tests: each endpoint and status code
//! against `tests/fixtures/execution/v1/api/`, byte for byte where the
//! fixture gives bytes. A stand-in plays the dispatcher (`Dispatch`): it
//! normalizes as vector A does and accepts through the real
//! transaction, so the refusals and replays are the store's own.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::Body;
use axum::http::Request;
use tower::ServiceExt;

use super::*;
use crate::control::accept::{self, Submission};
use crate::control::admit::tests::{core, entries, kinds, running, worker};
use crate::execution::spec::{AgentApp, AgentProfile, Placement, Priority, RawRunSpec, RawWorkspace, Resources, RunSpec, Target, WorkspaceSpec};
use crate::execution::transition::Evidence;
use crate::hub::Core;

fn fixture(name: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/fixtures/execution/v1/api/{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

// ---- the stand-in dispatcher ----------------------------------------------------------

/// Plays the dispatcher: counts its calls, normalizes a request as
/// vector A does (enough for these fixtures), and accepts it through
/// the real accept. Its cancel commits R2 in the queue, or A20.
#[derive(Default)]
pub(crate) struct StandIn {
    pub submits: AtomicUsize,
    pub cancels: Mutex<Vec<Cancel>>,
    pub wakes: Mutex<Vec<RunId>>,
}

#[allow(clippy::result_large_err)] // The API's own error body, as the dispatcher's.
fn normalize(raw: RawRunSpec) -> std::result::Result<RunSpec, ApiError> {
    let target = match raw.target {
        RawTarget::Docket { docket } => Target::Docket { docket: docket.trim().to_ascii_uppercase() },
        RawTarget::NewDocket => Target::NewDocket,
    };
    let app = match raw.agent.app.as_str() {
        "" | "claude" | "claude-code" => AgentApp::ClaudeCode,
        "codex" => AgentApp::Codex,
        "agy" | "antigravity" => AgentApp::Agy,
        "pi" => AgentApp::Pi,
        other => return Err(api_error(ErrorCode::InvalidSpec, format!("no agent {other}"))),
    };
    let placement = match raw.placement {
        None | Some(RawPlacement::Auto { .. }) | Some(RawPlacement::ThisDevice { .. }) => Placement::Pin { worker: worker(), requires: Default::default() },
        Some(RawPlacement::Pin { worker, .. }) => Placement::Pin { worker, requires: Default::default() },
        Some(RawPlacement::Basic { host }) => Placement::Basic { host },
        Some(RawPlacement::Pool { .. }) => return Err(api_error(ErrorCode::InvalidSpec, "no pools yet")),
    };
    let workspace = match raw.workspace {
        RawWorkspace::Folder { path } => WorkspaceSpec::Folder { path },
        RawWorkspace::Git { repo, base, head, git_ref, mode, lineage } => {
            let head = match head.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(h) => crate::execution::ids::GitOid::parse(h).map_err(|e| api_error(ErrorCode::InvalidSpec, format!("bad head: {e}")))?,
                None => crate::control::placement::resolve_git_ref(&repo, git_ref.as_deref())?,
            };
            WorkspaceSpec::Git { repo, base, head, mode, lineage }
        }
    };
    Ok(RunSpec {
        v: 1,
        target,
        role: raw.role,
        agent: AgentProfile { app, model: raw.agent.model, effort: raw.agent.effort },
        prompt: raw.prompt,
        workspace,
        placement,
        resources: Resources { slots: 1 },
        priority: Priority::Interactive,
        title: raw.title,
    })
}

impl Dispatch for StandIn {
    fn submit(&self, shared: &Shared, req: RunRequest) -> std::result::Result<Accepted, ApiError> {
        self.submits.fetch_add(1, Ordering::SeqCst);
        let spec = normalize(req.spec)?;
        let sub = Submission { principal: OWNER.into(), request_id: req.request_id, spec, supersede: req.supersede, origin: "api".into(), policy: Default::default() };
        accept::submit(shared, &sub)
    }

    fn cancel(&self, shared: &Shared, c: &Cancel, cmd: &OwnerCommand) -> std::result::Result<(String, bool), ApiError> {
        self.cancels.lock().unwrap().push(c.clone());
        let res = shared.lock().commit(&[Who::Hub], |tx, s| {
            match seen(tx.conn(), c.run, cmd)? {
                Seen::New => {}
                Seen::Replay(body) => return Ok((body, true)),
                Seen::Conflict(e) => anyhow::bail!("{}", e.message),
            }
            let r = cs::run(tx.conn(), c.run)?.unwrap();
            anyhow::ensure!(r.revision == c.expected_revision, "stale");
            // A run already canceled: a no-op, its command kept.
            if r.desired == Desired::Cancel {
                return Ok((keep(tx.conn(), c.run, cmd)?, false));
            }
            let by = s.owner().to_string();
            let current = r.current_n.and_then(|n| cs::attempt(tx.conn(), AttemptRef { run: r.run_id, n }).unwrap()).filter(|a| a.phase != AttemptPhase::Ended);
            match current {
                Some(a) => {
                    let step = tr::step(&a.attempt(), &Event::Cancel, Actor::Owner)?;
                    let mut gave = r.clone();
                    gave.desired = Desired::Cancel;
                    let gave = cs::put_run(tx.conn(), &r, &gave, &crate::time::now_ms())?;
                    admit::apply(tx, s, &gave, &a, step, Effects { reason: Some(ReasonCode::CanceledByOwner), by: Some(by), ..Default::default() })?;
                }
                None => {
                    let rs = tr::run_step(&tr::Run { status: r.status, desired: r.desired, outcome: r.outcome }, &tr::RunEvent::Cancel, Actor::Owner)?;
                    let mut next = r.clone();
                    (next.desired, next.status, next.outcome, next.holds_role) = (Desired::Cancel, rs.to, rs.outcome, false);
                    cs::put_run(tx.conn(), &r, &next, &crate::time::now_ms())?;
                    for data in [
                        json!({ "what": "run", "v": 1, "event": "cancel-requested", "run": r.run_id.hex(), "by": by, "reason": "canceled_by_owner" }),
                        json!({ "what": "run", "v": 1, "event": "ended", "run": r.run_id.hex(), "outcome": "canceled", "reason": "canceled_by_owner" }),
                    ] {
                        record_outbox::write(tx, s, RunEntry { docket: &r.docket, kind: "observed", body: None, data, blobs: Vec::new(), run: r.run_id, n: None })?;
                    }
                }
            }
            Ok((keep(tx.conn(), c.run, cmd)?, false))
        });
        res.map(|(v, _)| v).map_err(|e| api_error(ErrorCode::StaleRevision, format!("{e:#}")))
    }

    fn wake(&self, _: &Shared, run: RunId) {
        self.wakes.lock().unwrap().push(run);
    }
}

// ---- calling the routes -------------------------------------------------------------------

struct Hub {
    shared: Shared,
    d: Arc<StandIn>,
}

impl Hub {
    fn new(core: Core) -> Self {
        Hub { shared: Shared::new(core), d: Arc::new(StandIn::default()) }
    }

    fn app(&self) -> Router {
        routes_with(self.d.clone()).with_state(self.shared.clone())
    }

    async fn call(&self, method: &str, uri: &str, body: &str) -> (StatusCode, axum::http::HeaderMap, String) {
        call(self.app(), method, uri, body, &[]).await
    }

    async fn post(&self, uri: &str, body: Value) -> (StatusCode, axum::http::HeaderMap, Value) {
        let (st, h, b) = self.call("POST", uri, &body.to_string()).await;
        (st, h, serde_json::from_str(&b).unwrap_or(Value::String(b)))
    }

    async fn get(&self, uri: &str) -> (StatusCode, Value) {
        let (st, _, b) = self.call("GET", uri, "").await;
        (st, serde_json::from_str(&b).unwrap_or(Value::String(b)))
    }

    fn core(&self) -> crate::hub::CoreGuard<'_> {
        self.shared.lock()
    }
}

async fn call(app: Router, method: &str, uri: &str, body: &str, headers: &[(&str, &str)]) -> (StatusCode, axum::http::HeaderMap, String) {
    let mut req = Request::builder().method(method).uri(uri).header("host", "127.0.0.1:7500").header("x-wheelhouse", "1").header("content-type", "application/json");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let res = app.oneshot(req.body(Body::from(body.to_string())).unwrap()).await.unwrap();
    let (st, h) = (res.status(), res.headers().clone());
    let b = axum::body::to_bytes(res.into_body(), 1 << 22).await.unwrap();
    (st, h, String::from_utf8(b.to_vec()).unwrap())
}

/// An error body's fields, with its correlation checked and set aside.
fn err(v: &Value) -> Value {
    let mut e = v["error"].clone();
    let corr = e["correlation"].as_str().expect("every error has a correlation");
    assert!(corr.len() == 8 && corr.bytes().all(|b| b.is_ascii_hexdigit()), "{corr}");
    e.as_object_mut().unwrap().remove("correlation");
    e
}

/// The fixture's error body, its correlation set aside.
fn fixture_err(v: &Value) -> Value {
    let mut e = v["error"].clone();
    e.as_object_mut().unwrap().remove("correlation");
    e
}

fn rows(core: &Core, table: &str) -> i64 {
    core.store.conn().query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0)).unwrap()
}

/// success.json's request, with a request ID of the caller's.
fn request(id: &str) -> Value {
    let mut r = fixture("success")["request"]["body"].clone();
    r["request_id"] = json!(id);
    r
}

const REQ: &str = "d799ea38df6c4621924c0e6580551bf0";

// ---- POST /api/v1/runs ---------------------------------------------------------------------

/// success.json and replayed.json: 202 with the stored bytes and its
/// `Location`; the same request again is the same bytes, `x-wh-replayed`;
/// another intent under its ID is 409 `request_conflict`, naming the run.
#[tokio::test]
async fn a_submit_is_accepted_replayed_and_refused_under_another_intent() {
    let hub = Hub::new(core());
    let (st, h, b) = hub.call("POST", "/api/v1/runs", &request(REQ).to_string()).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    let v: Value = serde_json::from_str(&b).unwrap();
    let run = v["run"]["run"].as_str().unwrap().to_string();
    assert_eq!(h["location"], format!("/api/v1/runs/{run}"));
    assert!(h.get("x-wh-replayed").is_none());
    let (docket, created) = (v["run"]["docket"].as_str().unwrap().to_string(), v["run"]["created_at"].as_str().unwrap().to_string());
    let f = fixture("success");
    let want =
        f["response"]["body_bytes"].as_str().unwrap().replace("7c1e5a0b9d2f4e6a8b3c1d0e9f8a7b6c", &run).replace("D-57", &docket).replace("2026-12-12T18:04:11.120Z", &created);
    assert_eq!(b, want, "success.json's 202, byte for byte");

    let r = fixture("replayed");
    let (st, h, again) = hub.call("POST", "/api/v1/runs", &r["replay_same"]["request"].to_string()).await;
    assert_eq!((st, h["x-wh-replayed"].to_str().unwrap()), (StatusCode::ACCEPTED, "true"));
    assert_eq!(again, b, "the same bytes");
    assert_eq!(h["location"], format!("/api/v1/runs/{run}"));
    assert_eq!(rows(&hub.core(), "exec_runs"), 1, "no second run");

    let (st, _, v) = hub.post("/api/v1/runs", r["replay_other_intent"]["request"].clone()).await;
    assert_eq!(st.as_u16(), r["replay_other_intent"]["status"]);
    let mut want = fixture_err(&r["replay_other_intent"]["body"]);
    want["run"] = json!(run);
    want["message"] = json!(want["message"].as_str().unwrap().replace("D-57", &docket));
    assert_eq!(err(&v), want);
    assert_eq!(hub.d.submits.load(Ordering::SeqCst), 3);
}

/// replayed.json's `concurrent`: identical submits at once make one
/// run, and every answer names it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn identical_submits_at_once_make_one_run() {
    let hub = Hub::new(core());
    let body = request(REQ).to_string();
    let calls: Vec<_> = (0..8)
        .map(|_| {
            let (app, body) = (hub.app(), body.clone());
            tokio::spawn(async move { call(app, "POST", "/api/v1/runs", &body, &[]).await })
        })
        .collect();
    let mut answers = Vec::new();
    for c in calls {
        answers.push(c.await.unwrap());
    }
    let runs: std::collections::BTreeSet<String> = answers
        .iter()
        .map(|(st, _, b)| {
            assert_eq!(*st, StatusCode::ACCEPTED, "{b}");
            serde_json::from_str::<Value>(b).unwrap()["run"]["run"].as_str().unwrap().to_string()
        })
        .collect();
    assert_eq!(runs.len(), 1);
    assert_eq!(answers.iter().filter(|(_, h, _)| h.get("x-wh-replayed").is_none()).count(), 1, "one first answer, the rest replays");
    assert_eq!(rows(&hub.core(), "exec_runs"), 1);
}

/// denied.json: a held docket's run is refused 409 with the
/// fixture's body; and so are a closed one, a role taken, and a missing
/// docket (404). Nothing is kept.
#[tokio::test]
async fn refusals_have_their_codes_and_keep_nothing() {
    let mut c = core();
    let held = c.open(&Who::Owner, "Retry policy", json!({})).unwrap();
    c.append(&held, "set", &Who::Owner, None, json!({ "hold": "waiting on the design review" })).unwrap();
    let done = c.open(&Who::Owner, "Old", json!({})).unwrap();
    c.append(&done, "set", &Who::Owner, None, json!({ "status": "done" })).unwrap();
    let hub = Hub::new(c);
    let counts = |hub: &Hub| {
        let core = hub.core();
        (rows(&core, "exec_runs"), rows(&core, "entries"))
    };

    let f = fixture("denied");
    let mut body = f["request"]["body"].clone();
    body["spec"]["target"]["docket"] = json!(held);
    let (st, _, v) = hub.post("/api/v1/runs", body.clone()).await;
    assert_eq!(st.as_u16(), f["response"]["status"]);
    let mut want = fixture_err(&f["response"]["body"]);
    want["docket"] = json!(held);
    want["message"] = json!(want["message"].as_str().unwrap().replace("D-42", &held));
    assert_eq!(err(&v), want, "denied.json's body");

    for (docket, code, status) in [(done.as_str(), "docket_closed", 409), ("D-999", "not_found", 404)] {
        body["request_id"] = json!(format!("{:032x}", status as u128 + docket.len() as u128));
        body["spec"]["target"]["docket"] = json!(docket);
        let (st, _, v) = hub.post("/api/v1/runs", body.clone()).await;
        assert_eq!((st.as_u16(), v["error"]["code"].as_str()), (status, Some(code)), "{v}");
    }
    // A role instance a live run holds.
    let mut builder = request("6b1f0e2d3c4a59687a6b5c4d3e2f1a01");
    builder["spec"]["role"] = json!({ "kind": "builder", "instance": "build:D-40/builder" });
    assert_eq!(hub.post("/api/v1/runs", builder.clone()).await.0, StatusCode::ACCEPTED);
    let before = counts(&hub);
    builder["request_id"] = json!("6b1f0e2d3c4a59687a6b5c4d3e2f1a02");
    let (st, _, v) = hub.post("/api/v1/runs", builder).await;
    assert_eq!((st.as_u16(), v["error"]["code"].as_str()), (409, Some("role_busy")), "{v}");
    assert_eq!(counts(&hub), before, "no rows, no entries");
}

/// The submit's 400s and 422s come before the dispatcher, which is never asked:
/// not JSON, a duplicate field, a bad ID, another version, a required
/// feature this build doesn't know, and Herdr (Rex only).
#[tokio::test]
async fn what_isnt_a_request_never_reaches_the_dispatcher() {
    let hub = Hub::new(core());
    let good = request("11111111111111111111111111111111").to_string();
    let dup = good.replacen("{\"v\":1,", "{\"v\":1,\"v\":1,", 1);
    let mut bad_id = request("11111111111111111111111111111111");
    bad_id["request_id"] = json!("not-hex");
    let mut v2 = request("11111111111111111111111111111111");
    v2["v"] = json!(2);
    let mut spec_v2 = request("11111111111111111111111111111111");
    spec_v2["spec"]["v"] = json!(2);
    let mut requires = request("11111111111111111111111111111111");
    requires["requires"] = json!(["gpu"]);
    let mut herdr = request("11111111111111111111111111111111");
    herdr["spec"]["placement"] = json!({ "mode": "basic", "host": "herdr:studio" });
    for (body, status, code) in [
        ("{".to_string(), 400, "malformed"),
        ("[]".to_string(), 400, "malformed"),
        (json!({ "request_id": "11111111111111111111111111111111" }).to_string(), 400, "malformed"),
        (dup, 400, "malformed"),
        (bad_id.to_string(), 400, "malformed"),
        (json!({ "v": 1 }).to_string(), 400, "malformed"),
        (v2.to_string(), 400, "unsupported_version"),
        (spec_v2.to_string(), 400, "unsupported_version"),
        (requires.to_string(), 422, "unsupported_feature"),
        (herdr.to_string(), 422, "invalid_spec"),
    ] {
        let (st, _, b) = hub.call("POST", "/api/v1/runs", &body).await;
        let v: Value = serde_json::from_str(&b).unwrap();
        assert_eq!((st.as_u16(), v["error"]["code"].as_str()), (status, Some(code)), "{body}: {v}");
        err(&v);
    }
    assert_eq!(hub.d.submits.load(Ordering::SeqCst), 0);
    assert_eq!(rows(&hub.core(), "exec_runs"), 0);
}

/// A shared docket is refused 422 `invalid_spec` before the
/// dispatcher; its start stays on the legacy path.
#[tokio::test]
async fn a_shared_docket_is_refused_before_the_dispatcher() {
    let mut c = core();
    c.team = Some(crate::team::member::Team {
        config: crate::team::member::Config { url: "https://ws.example.ts.net".into(), id: "w1".into(), name: "Acme".into(), prefix: "ACME".into(), handle: "dana".into() },
        roster: Default::default(),
        people: Default::default(),
        aliases: Default::default(),
        halted: Default::default(),
        online: false,
        last_error: None,
        cursor: 0,
        wake: Default::default(),
        busy: Default::default(),
    });
    let hub = Hub::new(c);
    let mut body = request("22222222222222222222222222222222");
    body["spec"]["target"] = json!({ "kind": "docket", "docket": "acme-3" });
    let (st, _, v) = hub.post("/api/v1/runs", body).await;
    assert_eq!((st.as_u16(), v["error"]["code"].as_str(), v["error"]["docket"].as_str()), (422, Some("invalid_spec"), Some("ACME-3")), "{v}");
    assert_eq!(hub.d.submits.load(Ordering::SeqCst), 0);
}

// ---- this build's dispatcher ---------------------------------------------------------

/// This build's routes reach the real dispatcher: a submit is accepted and
/// placed in its own commit (A1), with no 503 stand-in.
#[tokio::test]
async fn this_builds_dispatcher_accepts_and_places() {
    let shared = Shared::new(core());
    let app = routes().with_state(shared.clone());
    let mut body = request(REQ);
    body["spec"]["workspace"]["path"] = json!(std::env::temp_dir().canonicalize().unwrap());
    let (st, h, b) = call(app, "POST", "/api/v1/runs", &body.to_string(), &[]).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    assert!(h.get("x-wh-replayed").is_none());
    let v: Value = serde_json::from_str(&b).unwrap();
    let run = RunId::parse(v["run"]["run"].as_str().unwrap()).unwrap();
    let core = shared.lock();
    let r = cs::run(core.store.conn(), run).unwrap().unwrap();
    assert_eq!((r.status, r.current_n), (RunStatus::Placing, Some(1)), "placed in the submit's commit");
    assert_eq!(cs::attempt(core.store.conn(), AttemptRef { run, n: 1 }).unwrap().unwrap().phase, AttemptPhase::Offered);
}

/// A duplicate cancel that raced past the owner API's own look (both saw
/// no row) gets the first one's stored bytes, replayed: the command's row
/// is in the dispatcher's cancel commit. Another command under the ID is a
/// conflict there too.
#[test]
fn a_racing_duplicate_cancel_gets_the_stored_bytes() {
    let mut c = core();
    let (acc, _, _) = running(&mut c, REQ, "block:91");
    let shared = Shared::new(c);
    let d = crate::control::dispatch::Dispatcher;
    let cancel = Cancel { run: acc.run, expected_revision: 5, expected_attempt: Some(1), reason: None, keep_pane: false };
    let key = |keep: bool| {
        CommandBody {
            command_id: CommandId::parse("c1000000000000000000000000000009").unwrap(),
            action: Action::Cancel,
            expected_revision: 5,
            expected_attempt: Some(1),
            reason: None,
            as_: None,
            supersede: false,
            keep_pane: keep,
        }
        .key()
    };
    let (first, again) = d.cancel(&shared, &cancel, &key(false)).unwrap();
    assert!(!again);
    let v: Value = serde_json::from_str(&first).unwrap();
    assert_eq!((v["run"]["status"].as_str(), v["run"]["revision"].as_u64()), (Some("stopping"), Some(6)));
    let (second, again) = d.cancel(&shared, &cancel, &key(false)).unwrap();
    assert_eq!((second.as_str(), again), (first.as_str(), true), "the stored bytes, replayed");
    let e = d.cancel(&shared, &cancel, &key(true)).unwrap_err();
    assert_eq!(e.code, ErrorCode::RequestConflict);
    assert_eq!(rows(&shared.lock(), "exec_owner_commands"), 1);
}

/// A retry is never placed inline: A28 and R5 commit with the
/// command, so its 200 shows the run queued again with attempt 1
/// superseded; the dispatcher then places it, here on its fast path, as
/// nothing else waits, so attempt 2 is offered right after.
#[tokio::test]
async fn a_retry_is_queued_in_its_commit_and_placed_after_it() {
    let mut c = core();
    let (acc, _) = quarantined(&mut c, REQ, "block:133");
    let shared = Shared::new(c);
    let before = cs::run(shared.lock().store.conn(), acc.run).unwrap().unwrap();
    let app = routes().with_state(shared.clone());
    let body = json!({ "command_id": "d0000000000000000000000000000002", "action": "retry", "expected_revision": before.revision, "supersede": true });
    let (st, _, b) = call(app, "POST", &format!("/api/v1/runs/{}/commands", acc.run.hex()), &body.to_string(), &[]).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(v["run"]["attempts"][0]["end"]["outcome"], "superseded");
    assert_eq!((v["run"]["status"].as_str(), v["run"]["attempts"].as_array().unwrap().len()), (Some("queued"), 1), "{v}");
    // R5 enters the queue last: a new place, and aging from now.
    let after = cs::run(shared.lock().store.conn(), acc.run).unwrap().unwrap();
    assert!(after.queue_seq > before.queue_seq, "{:?} after {:?}", after.queue_seq, before.queue_seq);
    let a2 = cs::attempt(shared.lock().store.conn(), AttemptRef { run: acc.run, n: 2 }).unwrap().expect("placed after the commit");
    assert_eq!((after.status, a2.phase), (RunStatus::Placing, AttemptPhase::Offered));
}

// ---- GET /api/v1/runs/{run} and the list -------------------------------------------------

/// A run with its attempts and its binding, by its ID, a prefix, its alias
/// or an attempt's; what's permitted now; and 404, 400 for what isn't one.
#[tokio::test]
async fn a_run_reads_with_its_attempts_binding_and_what_it_permits() {
    let mut c = core();
    let (acc, me, binding) = running(&mut c, REQ, "block:91");
    let hub = Hub::new(c);
    let (st, v) = hub.get(&format!("/api/v1/runs/{}", acc.run.hex())).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!((v["alias"].as_str(), v["status"].as_str(), v["revision"].as_u64(), v["current"].as_u64()), (Some(acc.alias.as_str()), Some("running"), Some(5), Some(1)));
    let a = &v["attempts"][0];
    assert_eq!(
        (a["alias"].as_str(), a["phase"].as_str(), a["worker_label"].as_str(), a["activation"].as_str()),
        (Some(format!("{}.1", acc.alias).as_str()), Some("running"), Some("mbp"), Some("required"))
    );
    assert_eq!((a["binding"]["binding"].as_str(), a["binding"]["block"].as_str(), a["binding"]["state"].as_str()), (Some(binding.hex().as_str()), Some("block:91"), Some("live")));
    assert_eq!(a["attempt"], json!({ "run": me.run.hex(), "n": 1 }));
    assert_eq!(v["permitted"], json!(["cancel"]));

    // An alias's slash goes as %2F, as the CLI sends it.
    for name in [acc.run.short(), acc.alias.replace('/', "%2F"), format!("{}.1", acc.alias.to_lowercase()).replace('/', "%2F")] {
        let (st, w) = hub.get(&format!("/api/v1/runs/{name}")).await;
        assert_eq!((st, w["run"].as_str()), (StatusCode::OK, Some(acc.run.hex().as_str())), "{name}");
    }
    for (name, status, code) in
        [("0123456789abcdef0123456789abcdef", 404, "not_found"), ("D-999%2Fr1", 404, "not_found"), ("nonsense", 400, "malformed"), ("D-1%2Fx", 400, "malformed")]
    {
        let (st, w) = hub.get(&format!("/api/v1/runs/{name}")).await;
        assert_eq!((st.as_u16(), w["error"]["code"].as_str()), (status, Some(code)), "{name}: {w}");
    }
}

/// A GET carries an `ETag` and answers 304 to `If-None-Match`, on
/// the hub's own router.
#[tokio::test]
async fn a_get_has_an_etag_and_honors_if_none_match() {
    let mut c = core();
    c.clock = Arc::new(crate::clock::FakeClock::at("2026-12-13T10:00:00.000Z"));
    let acc = accept::submit_in(&mut c, &crate::control::admit::tests::submission(crate::control::admit::tests::spec_a(), REQ)).unwrap();
    let shared = Shared::new(c);
    let app = crate::server::router(shared.clone());
    let uri = format!("/api/v1/runs/{}", acc.run.hex());
    let (st, h, _) = call(app.clone(), "GET", &uri, "", &[]).await;
    assert_eq!(st, StatusCode::OK);
    let tag = h["etag"].to_str().unwrap().to_string();
    let (st, _, b) = call(app.clone(), "GET", &uri, "", &[("if-none-match", &tag)]).await;
    assert_eq!((st, b.as_str()), (StatusCode::NOT_MODIFIED, ""));
    let (st, h, _) = call(app, "GET", "/api/v1/workers", "", &[]).await;
    assert!(st == StatusCode::OK && h.contains_key("etag"));
}

/// The list: live by default, newest first, by docket, ended and all; a
/// page and the next; 400 for a status, limit or cursor it doesn't take.
#[tokio::test]
async fn the_list_pages_newest_first() {
    let mut c = core();
    let ids = ["a1000000000000000000000000000000", "a2000000000000000000000000000000", "a3000000000000000000000000000000"];
    let made: Vec<Accepted> =
        ids.iter().map(|id| accept::submit_in(&mut c, &crate::control::admit::tests::submission(crate::control::admit::tests::spec_a(), id)).unwrap()).collect();
    // The second ends: canceled in the queue.
    let hub = Hub::new(c);
    let r = made[1].run;
    let (st, _, v) =
        hub.post(&format!("/api/v1/runs/{}/commands", r.hex()), json!({ "command_id": "c0000000000000000000000000000001", "action": "cancel", "expected_revision": 1 })).await;
    assert_eq!(st, StatusCode::OK, "{v}");

    let alias = |v: &Value| v["runs"].as_array().unwrap().iter().map(|r| r["alias"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    let (_, v) = hub.get("/api/v1/runs").await;
    assert_eq!(alias(&v), [made[2].alias.clone(), made[0].alias.clone()], "live, newest first");
    assert_eq!(v["next"], Value::Null);
    let (_, v) = hub.get("/api/v1/runs?status=ended").await;
    assert_eq!(alias(&v), [made[1].alias.clone()]);
    let (_, v) = hub.get(&format!("/api/v1/runs?status=all&docket={}", made[0].docket.to_lowercase())).await;
    assert_eq!(alias(&v), [made[0].alias.clone()], "by docket");
    assert!(v["runs"][0]["attempts"].is_null(), "a queued run has no attempts yet");

    let (_, p1) = hub.get("/api/v1/runs?status=all&limit=2").await;
    assert_eq!(alias(&p1).len(), 2);
    let next = p1["next"].as_str().unwrap().to_string();
    let (_, p2) = hub.get(&format!("/api/v1/runs?status=all&limit=2&after={next}")).await;
    assert_eq!((alias(&p2).len(), p2["next"].clone()), (1, Value::Null));
    let all: std::collections::BTreeSet<String> = alias(&p1).into_iter().chain(alias(&p2)).collect();
    assert_eq!(all.len(), 3, "every run once");

    for q in ["status=some", "limit=0", "limit=1000", "limit=x", "after=nope", "after=0123456789abcdef0123456789abcdef"] {
        let (st, v) = hub.get(&format!("/api/v1/runs?{q}")).await;
        assert_eq!((st.as_u16(), v["error"]["code"].as_str()), (400, Some("malformed")), "{q}: {v}");
    }
}

#[test]
fn what_a_run_permits_follows_its_state() {
    let mut c = core();
    let (acc, me, _) = running(&mut c, REQ, "block:91");
    let get = |c: &Core| {
        let r = cs::run(c.store.conn(), acc.run).unwrap().unwrap();
        let a = cs::attempt(c.store.conn(), me).unwrap();
        crate::control::views::permitted(&r, a.as_ref())
    };
    assert_eq!(get(&c), ["cancel"]);
    to_phase(&mut c, me, Event::Reconcile(Evidence::Doubt), Actor::Observer, ReasonCode::CoverageFailed);
    assert_eq!(get(&c), ["cancel", "retry", "mark_lost"], "uncertain");
    to_phase(&mut c, me, Event::Stalled, Actor::Control, ReasonCode::Stalled);
    assert_eq!(get(&c), ["retry", "resolve", "mark_lost"], "quarantined: no cancel");
}

// ---- commands -------------------------------------------------------------------------

/// Take one edge on an attempt, as the worker, tracker or sweep would.
pub(crate) fn to_phase(core: &mut Core, me: AttemptRef, ev: Event, actor: Actor, reason: ReasonCode) {
    core.commit(&[Who::Hub], |tx, s| {
        let r = cs::run(tx.conn(), me.run)?.unwrap();
        let a = cs::attempt(tx.conn(), me)?.unwrap();
        let step = tr::step(&a.attempt(), &ev, actor).map_err(|e| anyhow!("{e:?}"))?;
        admit::apply(tx, s, &r, &a, step, Effects { reason: Some(reason), ..Default::default() })
    })
    .unwrap();
}

/// stalled.json's attempt: Running, then Unknown (A22), then quarantined
/// as stalled (A33).
pub(crate) fn quarantined(core: &mut Core, request: &str, block: &str) -> (Accepted, AttemptRef) {
    let (acc, me, _) = running(core, request, block);
    to_phase(core, me, Event::Reconcile(Evidence::Doubt), Actor::Observer, ReasonCode::CoverageFailed);
    to_phase(core, me, Event::Stalled, Actor::Control, ReasonCode::Stalled);
    (acc, me)
}

fn revision(hub: &Hub, run: RunId) -> u64 {
    cs::run(hub.core().store.conn(), run).unwrap().unwrap().revision
}

/// T12 (stale.json): a cancel against an old revision is 409 with the
/// current one, the fixture's body, and nothing changes: no command kept,
/// no entry, the dispatcher never asked.
#[tokio::test]
async fn a_stale_cancel_changes_nothing() {
    let mut c = core();
    let (acc, _, _) = running(&mut c, REQ, "block:91");
    let hub = Hub::new(c);
    let n = rows(&hub.core(), "entries");
    let f = fixture("stale");
    let (st, _, v) = hub.post(&format!("/api/v1/runs/{}/commands", acc.run.hex()), f["request"]["body"].clone()).await;
    assert_eq!(st.as_u16(), f["response"]["status"]);
    let mut want = fixture_err(&f["response"]["body"]);
    want["run"] = json!(acc.run.hex());
    want["message"] = json!(want["message"].as_str().unwrap().replace("D-57", &acc.docket));
    assert_eq!(err(&v), want);
    {
        let core = hub.core();
        assert_eq!((rows(&core, "exec_owner_commands"), rows(&core, "entries")), (0, n));
    }
    assert!(hub.d.cancels.lock().unwrap().is_empty());
    let r = cs::run(hub.core().store.conn(), acc.run).unwrap().unwrap();
    assert_eq!((r.desired, r.revision), (Desired::Run, f["given"]["run_revision"].as_u64().unwrap()));
}

/// T12 (canceled.json): a cancel in the queue goes to the dispatcher and
/// answers the run as it is then; again with the same command ID, the same
/// bytes, replayed, and the dispatcher isn't asked twice; the same ID with
/// another body is a conflict; a cancel after the run ended is 409
/// `already_ended`.
#[tokio::test]
async fn a_cancel_goes_to_the_dispatcher_once() {
    let mut c = core();
    let acc = accept::submit_in(&mut c, &crate::control::admit::tests::submission(crate::control::admit::tests::spec_a(), REQ)).unwrap();
    let hub = Hub::new(c);
    let f = fixture("canceled");
    let uri = format!("/api/v1/runs/{}/commands", acc.run.hex());
    let body = f["in_queue"]["request"]["body"].clone();
    let (st, h, b) = hub.call("POST", &uri, &body.to_string()).await;
    assert_eq!(st.as_u16(), f["in_queue"]["response"]["status"], "{b}");
    assert!(h.get("x-wh-replayed").is_none());
    let v: Value = serde_json::from_str(&b).unwrap();
    let mut want = f["in_queue"]["response"]["body"]["run"].clone();
    for k in ["run", "alias", "docket", "created_at", "updated_at", "spec_digest"] {
        want[k] = v["run"][k].clone();
    }
    assert_eq!(v["run"], want, "canceled.json's run: canceled, ended, revision 2, permitting nothing");
    assert_eq!(
        *hub.d.cancels.lock().unwrap(),
        [Cancel { run: acc.run, expected_revision: 1, expected_attempt: None, reason: None, keep_pane: false }],
        "the dispatcher's cancel, as the command said"
    );
    let e = entries(&hub.core(), &acc.docket);
    let tail: Vec<&Value> = e.iter().rev().take(2).rev().map(|e| &e.data).collect();
    let mut rec = f["in_queue"]["then"]["record"].clone();
    for x in rec.as_array_mut().unwrap() {
        x["data"]["run"] = json!(acc.run.hex());
    }
    assert_eq!(tail, rec.as_array().unwrap().iter().map(|x| &x["data"]).collect::<Vec<_>>());

    let (st, h, again) = hub.call("POST", &uri, &body.to_string()).await;
    assert_eq!((st, h["x-wh-replayed"].to_str().unwrap(), again.as_str()), (StatusCode::OK, "true", b.as_str()));
    assert_eq!(hub.d.cancels.lock().unwrap().len(), 1, "asked once");
    let mut other = body.clone();
    other["keep_pane"] = json!(true);
    let (st, _, v) = hub.post(&uri, other).await;
    assert_eq!((st.as_u16(), v["error"]["code"].as_str()), (409, Some("request_conflict")), "{v}");

    let mut later = body.clone();
    later["command_id"] = json!("2f2e3d4c5b6a79880a9b8c7d6e5f4a3b");
    later["expected_revision"] = json!(2);
    let (st, _, v) = hub.post(&uri, later).await;
    assert_eq!((st.as_u16(), err(&v)["code"].as_str()), (f["after_result"]["status"].as_u64().unwrap() as u16, f["after_result"]["code"].as_str()), "{v}");
    assert_eq!(v["error"]["retry"], "never");
}

/// A cancel of a running attempt passes `keep_pane` and the attempt it
/// expects; one that's already stopping is answered at once (A20's note).
#[tokio::test]
async fn a_cancel_passes_what_it_was_asked_and_a_second_is_a_no_op() {
    let mut c = core();
    let (acc, _, _) = running(&mut c, REQ, "block:91");
    let hub = Hub::new(c);
    let uri = format!("/api/v1/runs/{}/commands", acc.run.hex());
    let (st, _, v) = hub
        .post(
            &uri,
            json!({ "command_id": "c1000000000000000000000000000001", "action": "cancel", "expected_revision": 5, "expected_attempt": 1, "keep_pane": true, "reason": " done " }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(*hub.d.cancels.lock().unwrap(), [Cancel { run: acc.run, expected_revision: 5, expected_attempt: Some(1), reason: Some("done".into()), keep_pane: true }]);
    assert_eq!((v["run"]["desired"].as_str(), v["run"]["status"].as_str()), (Some("cancel"), Some("stopping")));
    let rev = v["run"]["revision"].as_u64().unwrap();
    let (st, _, v) = hub.post(&uri, json!({ "command_id": "c1000000000000000000000000000002", "action": "cancel", "expected_revision": rev })).await;
    assert_eq!((st, v["run"]["revision"].as_u64()), (StatusCode::OK, Some(rev)), "{v}");
    assert_eq!(hub.d.cancels.lock().unwrap().len(), 2, "asked again: a no-op there");
    let (st, _, v) = hub.post(&uri, json!({ "command_id": "c1000000000000000000000000000003", "action": "cancel", "expected_revision": rev, "expected_attempt": 2 })).await;
    assert_eq!((st.as_u16(), v["error"]["code"].as_str(), v["error"]["revision"].as_u64()), (409, Some("stale_revision"), Some(rev)), "{v}");
}

/// A28 (stalled.json's `mark_lost`): a quarantined attempt marked lost
/// ends `lost` on your word, with no new attempt; its slot and lock stay
/// held; the record has its release and `run ended` with `by`, as the
/// fixture; your reason is kept in the audit. Without a reason it's 422; a
/// running attempt is 409; an ended run is `already_ended`.
#[tokio::test]
async fn a_quarantined_attempt_is_marked_lost_and_keeps_its_slot() {
    let mut c = core();
    let (acc, me) = quarantined(&mut c, REQ, "block:133");
    let hub = Hub::new(c);
    let f = fixture("stalled");
    let uri = format!("/api/v1/runs/{}/commands", acc.run.hex());
    let rev = revision(&hub, acc.run);
    let mut body = f["mark_lost"]["request"]["body"].clone();
    body["expected_revision"] = json!(rev);

    let mut no_reason = body.clone();
    no_reason["reason"] = json!("  ");
    let (st, _, v) = hub.post(&uri, no_reason).await;
    assert_eq!((st.as_u16(), v["error"]["code"].as_str()), (422, Some("invalid_spec")), "{v}");

    let (st, _, v) = hub.post(&uri, body.clone()).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let after = &f["mark_lost"]["run_after"];
    assert_eq!((v["run"]["status"].clone(), v["run"]["outcome"].clone(), v["run"]["revision"].as_u64()), (after["status"].clone(), after["outcome"].clone(), Some(rev + 1)));
    let end = &v["run"]["attempts"][0]["end"];
    assert_eq!((end["outcome"].clone(), end["reason"].clone()), (f["mark_lost"]["final_attempt_end"]["outcome"].clone(), f["mark_lost"]["final_attempt_end"]["reason"].clone()));
    assert!(v["run"]["attempts"].as_array().unwrap().len() == 1, "no new attempt");
    {
        let core = hub.core();
        let a = cs::attempt(core.store.conn(), me).unwrap().unwrap();
        assert!(a.held, "its slot and lock stay held");
        let claimed: i64 = core.store.conn().query_row("SELECT COUNT(*) FROM exec_allocations WHERE run_id = ?1 AND state = 'claimed'", [acc.run.hex()], |r| r.get(0)).unwrap();
        assert_eq!(claimed, 1, "still charged");
        let why: String = core.store.conn().query_row("SELECT reason FROM exec_audit WHERE action = 'mark_lost'", [], |r| r.get(0)).unwrap();
        assert_eq!(why, "Rex on this Mac was reinstalled; the pane is gone");
        let e = entries(&core, &acc.docket);
        let tail: Vec<(String, Value)> = e.iter().rev().take(2).rev().map(|e| (e.kind.clone(), e.data.clone())).collect();
        let want: Vec<(String, Value)> = f["mark_lost"]["record"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| {
                let mut d = x["data"].clone();
                d["run"] = json!(acc.run.hex());
                (x["kind"].as_str().unwrap().to_string(), d)
            })
            .collect();
        assert_eq!(tail, want, "stalled.json's release and run ended");
        assert_eq!(e.last().unwrap().actor.typ, "hub");
    }
    let mut again = body.clone();
    again["command_id"] = json!("3c5e7a9b1d3f5a7c9e1b3d5f7a9c1e3e");
    again["expected_revision"] = json!(rev + 1);
    let (st, _, v) = hub.post(&uri, again).await;
    assert_eq!((st.as_u16(), v["error"]["code"].as_str()), (409, Some("already_ended")), "{v}");

    // A running attempt isn't marked lost.
    let mut c = core();
    let (acc, _, _) = running(&mut c, REQ, "block:91");
    let hub = Hub::new(c);
    let (st, _, v) = hub
        .post(
            &format!("/api/v1/runs/{}/commands", acc.run.hex()),
            json!({ "command_id": "3c5e7a9b1d3f5a7c9e1b3d5f7a9c1e3f", "action": "mark_lost", "expected_revision": 5, "reason": "gone" }),
        )
        .await;
    assert_eq!((st.as_u16(), v["error"]["code"].as_str(), v["error"]["revision"].as_u64()), (409, Some("invalid_state"), None), "{v}");
    assert_eq!(rows(&hub.core(), "exec_owner_commands"), 0);
}

/// A command the run's state doesn't take is 409
/// `invalid_state`, after a change; `stale_revision` is a revision (or
/// attempt) that doesn't match, and nothing else.
#[tokio::test]
async fn a_command_the_runs_state_doesnt_take_is_invalid_state() {
    let mut c = core();
    let (running_run, _, _) = running(&mut c, REQ, "block:91");
    let (q, _) = quarantined(&mut c, "a7000000000000000000000000000001", "block:92");
    let queued = accept::submit_in(&mut c, &crate::control::admit::tests::submission(crate::control::admit::tests::spec_a(), "a7000000000000000000000000000002")).unwrap();
    let hub = Hub::new(c);
    let qrev = revision(&hub, q.run);
    let mut n = 0;
    let mut ask = |run: RunId, body: Value| {
        n += 1;
        let mut body = body;
        body["command_id"] = json!(format!("{n:032x}"));
        let (hub, uri) = (&hub, format!("/api/v1/runs/{}/commands", run.hex()));
        async move { hub.post(&uri, body).await }
    };
    for (run, body, says) in [
        (running_run.run, json!({ "action": "mark_lost", "expected_revision": 5, "reason": "gone" }), "only an uncertain or quarantined attempt can be marked lost"),
        (running_run.run, json!({ "action": "retry", "expected_revision": 5 }), "cancel it before you retry it"),
        (running_run.run, json!({ "action": "resolve", "expected_revision": 5, "as": "lost", "reason": "closed" }), "only a quarantined attempt is resolved"),
        (q.run, json!({ "action": "retry", "expected_revision": qrev }), "retry it with --supersede"),
        (q.run, json!({ "action": "cancel", "expected_revision": qrev }), "is quarantined: retry it, resolve it, or mark it lost"),
        (q.run, json!({ "action": "resolve", "expected_revision": qrev, "as": "lost", "reason": "closed" }), "isn't shown closed"),
        (queued.run, json!({ "action": "retry", "expected_revision": 1 }), "there's no ended attempt to retry"),
        (queued.run, json!({ "action": "mark_lost", "expected_revision": 1, "reason": "gone" }), "has no attempt under way"),
    ] {
        let (st, _, v) = ask(run, body.clone()).await;
        assert_eq!((st.as_u16(), v["error"]["code"].as_str(), v["error"]["retry"].as_str()), (409, Some("invalid_state"), Some("after_change")), "{body}: {v}");
        assert!(v["error"]["message"].as_str().unwrap().contains(says), "{body}: {v}");
        assert_eq!(v["error"]["run"].as_str(), Some(run.hex().as_str()));
    }
    // A revision that doesn't match is still stale, with the current one.
    let (st, _, v) = ask(running_run.run, json!({ "action": "cancel", "expected_revision": 4 })).await;
    assert_eq!((st.as_u16(), v["error"]["code"].as_str(), v["error"]["revision"].as_u64()), (409, Some("stale_revision"), Some(5)), "{v}");
    assert!(hub.d.cancels.lock().unwrap().is_empty(), "the dispatcher was never asked");
    assert_eq!(rows(&hub.core(), "exec_owner_commands"), 0, "nothing kept");
}

/// R5 after A28 `superseded` (a retry): the quarantined attempt ends
/// superseded, the run is queued again for attempt 2, and the dispatcher
/// is woken once the commit is in. Without `supersede` it's refused; a run
/// marked lost is retried as it is; one that exited isn't.
#[tokio::test]
async fn retry_supersedes_and_queues_the_run_again() {
    let mut c = core();
    let (acc, me) = quarantined(&mut c, REQ, "block:133");
    let hub = Hub::new(c);
    let uri = format!("/api/v1/runs/{}/commands", acc.run.hex());
    let rev = revision(&hub, acc.run);
    let (st, _, v) = hub.post(&uri, json!({ "command_id": "d0000000000000000000000000000001", "action": "retry", "expected_revision": rev })).await;
    assert_eq!((st.as_u16(), v["error"]["code"].as_str()), (409, Some("invalid_state")), "{v}");
    assert!(v["error"]["message"].as_str().unwrap().contains("--supersede"));

    let (st, _, v) = hub.post(&uri, json!({ "command_id": "d0000000000000000000000000000002", "action": "retry", "expected_revision": rev, "supersede": true })).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!((v["run"]["status"].as_str(), v["run"]["desired"].as_str(), v["run"]["outcome"].clone()), (Some("queued"), Some("run"), Value::Null));
    assert_eq!(v["run"]["attempts"][0]["end"]["outcome"], "superseded");
    assert_eq!(*hub.d.wakes.lock().unwrap(), [acc.run]);
    {
        let core = hub.core();
        let r = cs::run(core.store.conn(), acc.run).unwrap().unwrap();
        assert!(r.holds_role && !cs::attempt(core.store.conn(), me).unwrap().unwrap().held);
        let e = entries(&core, &acc.docket);
        let tail: Vec<(String, Value)> = e.iter().rev().take(3).rev().map(|e| (e.kind.clone(), e.data.clone())).collect();
        let run = acc.run.hex();
        assert_eq!(
            tail,
            [
                ("release".to_string(), json!({ "reason": "superseded", "block": "block:133", "run": run, "attempt": 1 })),
                (
                    "observed".to_string(),
                    json!({ "what": "run", "v": 1, "event": "ended", "run": run, "attempt": 1, "outcome": "superseded", "reason": "superseded_by_run", "by": "you" })
                ),
                ("observed".to_string(), json!({ "what": "run", "v": 1, "event": "retried", "run": run, "attempt": 2, "by": "you" })),
            ],
            "the record's order: release, run ended with by, then R5's run retried"
        );
    }

    // Marked lost, then retried: R5 alone.
    let mut c = core();
    let (acc, _) = quarantined(&mut c, REQ, "block:134");
    let hub = Hub::new(c);
    let uri = format!("/api/v1/runs/{}/commands", acc.run.hex());
    let rev = revision(&hub, acc.run);
    assert_eq!(
        hub.post(&uri, json!({ "command_id": "d0000000000000000000000000000003", "action": "mark_lost", "expected_revision": rev, "reason": "gone" })).await.0,
        StatusCode::OK
    );
    let (st, _, v) = hub.post(&uri, json!({ "command_id": "d0000000000000000000000000000004", "action": "retry", "expected_revision": rev + 1 })).await;
    assert_eq!((st, v["run"]["status"].as_str()), (StatusCode::OK, Some("queued")), "{v}");
    assert_eq!(kinds(&hub.core(), &acc.docket).last().unwrap(), "observed");

    // A queued run has nothing to retry.
    let mut c = core();
    let acc = accept::submit_in(&mut c, &crate::control::admit::tests::submission(crate::control::admit::tests::spec_a(), REQ)).unwrap();
    let hub = Hub::new(c);
    let (st, _, v) =
        hub.post(&format!("/api/v1/runs/{}/commands", acc.run.hex()), json!({ "command_id": "d0000000000000000000000000000006", "action": "retry", "expected_revision": 1 })).await;
    assert_eq!((st.as_u16(), v["error"]["code"].as_str()), (409, Some("invalid_state")), "{v}");
    assert!(v["error"]["message"].as_str().unwrap().ends_with("is queued: there's no ended attempt to retry."), "{v}");

    // A run that ended exited isn't retried.
    let mut c = core();
    let (acc, me, _) = running(&mut c, REQ, "block:92");
    c.commit(&[Who::Hub], |tx, s| {
        let r = cs::run(tx.conn(), acc.run)?.unwrap();
        let a = cs::attempt(tx.conn(), me)?.unwrap();
        let step = tr::step(&a.attempt(), &Event::Release, Actor::Tracker).map_err(|e| anyhow!("{e:?}"))?;
        admit::apply(tx, s, &r, &a, step, Effects { end: Some(End::new(Outcome::Exited, ReasonCode::PaneClosed)), ..Default::default() })
    })
    .unwrap();
    let hub = Hub::new(c);
    let rev = revision(&hub, acc.run);
    let (st, _, v) = hub
        .post(&format!("/api/v1/runs/{}/commands", acc.run.hex()), json!({ "command_id": "d0000000000000000000000000000005", "action": "retry", "expected_revision": rev }))
        .await;
    assert_eq!((st.as_u16(), v["error"]["code"].as_str()), (409, Some("already_ended")), "{v}");
}

/// A27: resolve needs `as` and a reason (422), and stop proof: a pane the
/// mirror doesn't show closed is refused; once it's shown closed, the
/// attempt ends as you said.
#[tokio::test]
async fn resolve_needs_its_words_and_stop_proof() {
    let mut c = core();
    let (acc, _) = quarantined(&mut c, REQ, "block:133");
    let hub = Hub::new(c);
    let uri = format!("/api/v1/runs/{}/commands", acc.run.hex());
    let rev = revision(&hub, acc.run);
    for body in [
        json!({ "command_id": "e0000000000000000000000000000001", "action": "resolve", "expected_revision": rev, "reason": "closed it" }),
        json!({ "command_id": "e0000000000000000000000000000002", "action": "resolve", "expected_revision": rev, "as": "lost" }),
    ] {
        let (st, _, v) = hub.post(&uri, body).await;
        assert_eq!((st.as_u16(), v["error"]["code"].as_str()), (422, Some("invalid_spec")), "{v}");
    }
    let resolve = json!({ "command_id": "e0000000000000000000000000000003", "action": "resolve", "expected_revision": rev, "as": "canceled", "reason": "I closed the pane" });
    let (st, _, v) = hub.post(&uri, resolve.clone()).await;
    assert_eq!((st.as_u16(), v["error"]["code"].as_str()), (409, Some("invalid_state")), "{v}");
    assert!(v["error"]["message"].as_str().unwrap().contains("isn't shown closed"));
    hub.core().mirror.gone.insert("block:133".into());
    let (st, _, v) = hub.post(&uri, resolve).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!((v["run"]["outcome"].as_str(), v["run"]["attempts"][0]["end"]["reason"].as_str()), (Some("canceled"), Some("canceled_by_owner")));
    let ended = entries(&hub.core(), &acc.docket).into_iter().rev().find(|e| e.data["event"] == "ended").unwrap();
    assert_eq!(ended.data["by"], "you");
}

/// An attempt with no pane on record (its create's reply
/// lost, A9, then stalled, A33) may still run in Rex, so `resolve` never
/// takes the missing pane as stop proof. It's refused, and nothing changes:
/// the attempt stays quarantined, its slot claimed. Marking it lost works,
/// and keeps the slot held.
#[tokio::test]
async fn resolve_never_takes_a_missing_pane_as_stop_proof() {
    use crate::control::admit::tests::{last_bind, offer, send, spec_a, submission};
    use crate::execution::wire::EventBody;
    let mut c = core();
    let acc = accept::submit_in(&mut c, &submission(spec_a(), REQ)).unwrap();
    let a = offer(&mut c, acc.run);
    let me = a.attempt_ref();
    send(&mut c, me, &[EventBody::Reserved { offer: a.offer_id.unwrap(), workspace: None }, EventBody::Prepared { cwd: "/Users/you/git/api".into(), head: None, tree: None }]);
    let bind = last_bind(&c, me);
    send(&mut c, me, &[EventBody::CreateUncertain { binding: bind.binding, why: "rex new: no reply in 30 s".into() }]);
    to_phase(&mut c, me, Event::Stalled, Actor::Control, ReasonCode::Stalled);
    assert_eq!(cs::attempt(c.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Quarantined);
    assert!(cs::binding_of(c.store.conn(), me).unwrap().is_none(), "no pane on record");
    let hub = Hub::new(c);
    let uri = format!("/api/v1/runs/{}/commands", acc.run.hex());
    let rev = revision(&hub, acc.run);
    let claimed = |hub: &Hub| -> i64 {
        hub.core().store.conn().query_row("SELECT COUNT(*) FROM exec_allocations WHERE run_id = ?1 AND state = 'claimed'", [acc.run.hex()], |r| r.get(0)).unwrap()
    };
    assert_eq!(claimed(&hub), 1);
    let (st, _, v) = hub
        .post(&uri, json!({ "command_id": "e1000000000000000000000000000001", "action": "resolve", "expected_revision": rev, "as": "canceled", "reason": "I think it's gone" }))
        .await;
    assert_eq!((st.as_u16(), v["error"]["code"].as_str()), (409, Some("invalid_state")), "{v}");
    let msg = v["error"]["message"].as_str().unwrap();
    assert!(msg.contains("nothing proves it stopped") && msg.contains("mark it lost"), "{msg}");
    {
        let core = hub.core();
        let a = cs::attempt(core.store.conn(), me).unwrap().unwrap();
        assert_eq!((a.phase, a.outcome), (AttemptPhase::Quarantined, None), "unchanged");
        assert_eq!(rows(&core, "exec_owner_commands"), 0);
    }
    assert_eq!((claimed(&hub), revision(&hub, acc.run)), (1, rev), "its slot still claimed");
    let (st, _, v) =
        hub.post(&uri, json!({ "command_id": "e1000000000000000000000000000002", "action": "mark_lost", "expected_revision": rev, "reason": "Rex was reinstalled" })).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(cs::attempt(hub.core().store.conn(), me).unwrap().unwrap().held, "held until its pane is shown gone");
    assert_eq!(claimed(&hub), 1);
}

/// A command's body is checked: an unknown action or field is 400, and so
/// is a bad command ID; an unknown run is 404.
#[tokio::test]
async fn a_command_that_isnt_one_is_refused() {
    let mut c = core();
    let acc = accept::submit_in(&mut c, &crate::control::admit::tests::submission(crate::control::admit::tests::spec_a(), REQ)).unwrap();
    let hub = Hub::new(c);
    let uri = format!("/api/v1/runs/{}/commands", acc.run.hex());
    for body in [
        json!({ "command_id": "f0000000000000000000000000000001", "action": "explode", "expected_revision": 1 }),
        json!({ "command_id": "f0000000000000000000000000000001", "action": "cancel", "expected_revision": 1, "force": true }),
        json!({ "command_id": "nope", "action": "cancel", "expected_revision": 1 }),
        json!({ "command_id": "f0000000000000000000000000000001", "action": "cancel" }),
    ] {
        let (st, _, v) = hub.post(&uri, body.clone()).await;
        assert_eq!((st.as_u16(), v["error"]["code"].as_str()), (400, Some("malformed")), "{body}: {v}");
    }
    let (st, _, v) = hub
        .post("/api/v1/runs/0123456789abcdef0123456789abcdef/commands", json!({ "command_id": "f0000000000000000000000000000001", "action": "cancel", "expected_revision": 1 }))
        .await;
    assert_eq!((st.as_u16(), v["error"]["code"].as_str()), (404, Some("not_found")), "{v}");
}

// ---- workers ------------------------------------------------------------------------------

/// M1 lists the embedded worker with its live attempts; by ID or label;
/// 404 for one that isn't.
#[tokio::test]
async fn the_embedded_worker_is_listed_with_its_live_attempts() {
    let mut c = core();
    let (acc, me, _) = running(&mut c, REQ, "block:91");
    let hub = Hub::new(c);
    let (st, v) = hub.get("/api/v1/workers").await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let w = &v["workers"][0];
    assert_eq!(v["workers"].as_array().unwrap().len(), 1);
    assert_eq!(
        (w["worker"].as_str(), w["label"].as_str(), w["kind"].as_str(), w["state"].as_str()),
        (Some(worker().hex().as_str()), Some("mbp"), Some("embedded"), Some("active"))
    );
    // M3: the worker's view, in full (control::views).
    assert_eq!(w["attempts"][0]["attempt"], json!({ "run": me.run.hex(), "n": 1 }));
    assert_eq!((w["charged"].as_u64(), &w["slots"]), (Some(1), &Value::Null), "one slot charged, of no limit");
    assert_eq!(w["observation"]["quality"], "current", "the hub's own worker");
    assert_eq!(w["grant"]["trust"], "owner");
    for name in ["mbp", WORKER_HEX] {
        let (st, one) = hub.get(&format!("/api/v1/workers/{name}")).await;
        assert_eq!(st, StatusCode::OK, "{name}: {one}");
        assert_eq!(one["live"][0]["alias"], format!("{}.1", acc.alias));
        assert_eq!(one["live"][0]["phase"], "running");
    }
    let (st, v) = hub.get("/api/v1/workers/studio").await;
    assert_eq!((st.as_u16(), v["error"]["code"].as_str()), (404, Some("not_found")));
}

const WORKER_HEX: &str = crate::control::admit::tests::WORKER;

// ---- the run event --------------------------------------------------------------------

/// The next `run` event, within 5 s.
async fn next_run(rx: &mut tokio::sync::broadcast::Receiver<Value>) -> Value {
    loop {
        let v = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.expect("a run event in time").unwrap();
        if v["type"] == "run" {
            return v;
        }
    }
}

/// Each new revision of a run is a `run` event on `/api/events`,
/// whoever committed it: an accept (which writes entries), and A1, which
/// writes none, within a tick.
#[tokio::test]
async fn each_revision_of_a_run_is_an_event() {
    let shared = Shared::new(core());
    let mut rx = shared.lock().events.subscribe();
    let task = tokio::spawn(announce_paced(shared.clone(), Pace { gap: Duration::from_millis(20), idle: Duration::from_millis(40) }, Arc::default()));
    tokio::time::sleep(Duration::from_millis(60)).await;
    let acc = accept::submit(&shared, &crate::control::admit::tests::submission(crate::control::admit::tests::spec_a(), REQ)).unwrap();
    let v = next_run(&mut rx).await;
    assert_eq!(v, run_event(acc.run, &acc.docket, 1));
    crate::control::admit::tests::offer(&mut shared.lock(), acc.run);
    let v = next_run(&mut rx).await;
    assert_eq!(v, json!({ "type": "run", "run": acc.run.hex(), "docket": acc.docket, "revision": 2 }), "A1 writes no entry, and is sent all the same");
    task.abort();
}

/// However many hub events come, the run event reads at
/// most once per gap (250 ms); and the change made among them still goes
/// out, once.
#[tokio::test]
async fn the_run_event_reads_at_most_once_per_gap() {
    let shared = Shared::new(core());
    let reads = Arc::new(AtomicUsize::new(0));
    let (mut rx, tx) = {
        let core = shared.lock();
        (core.events.subscribe(), core.events.clone())
    };
    let pace = Pace { gap: Duration::from_millis(250), idle: Duration::from_secs(60) };
    let task = tokio::spawn(announce_paced(shared.clone(), pace, reads.clone()));
    tokio::time::sleep(Duration::from_millis(50)).await;
    let t0 = std::time::Instant::now();
    let mut acc = None;
    // A hundred hub events in about half a second, as `live` ones come.
    for i in 0..100 {
        let _ = tx.send(json!({ "type": "live" }));
        if i == 50 {
            acc = Some(accept::submit(&shared, &crate::control::admit::tests::submission(crate::control::admit::tests::spec_a(), REQ)).unwrap());
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(400)).await;
    let (n, took) = (reads.load(Ordering::SeqCst), t0.elapsed());
    task.abort();
    let most = took.as_millis() as usize / 250 + 2;
    assert!((1..=most).contains(&n), "{n} reads in {took:?}: at most {most}");
    let acc = acc.unwrap();
    let mut sent = Vec::new();
    while let Ok(v) = rx.try_recv() {
        if v["type"] == "run" {
            sent.push(v);
        }
    }
    assert_eq!(sent, [run_event(acc.run, &acc.docket, 1)], "the change, once");
}

/// A read takes what changed since its mark through the
/// `exec_runs_updated` index, never a scan of every run.
#[test]
fn the_run_events_read_is_served_by_an_index() {
    let c = core();
    let mut st = c.store.conn().prepare(&format!("EXPLAIN QUERY PLAN {RUNS_SINCE}")).unwrap();
    let plan: Vec<String> = st.query_map(["2026-12-12T00:00:00.000Z"], |r| r.get::<_, String>(3)).unwrap().map(Result::unwrap).collect();
    assert!(plan.iter().any(|p| p.contains("USING INDEX exec_runs_updated")), "{plan:?}");
    assert!(!plan.iter().any(|p| p.starts_with("SCAN exec_runs")), "{plan:?}");
}

/// The high-water mark never misses a revision a read can see, and
/// never sends one twice: two commits in the mark's own millisecond (the
/// same run's next revision, and another run), a read again with nothing
/// new, and a change stamped before the mark by a clock that went back.
#[test]
fn the_mark_never_misses_a_revision_nor_sends_one_twice() {
    use crate::control::admit::tests::{spec_a, submission};
    let mut c = core();
    let a = accept::submit_in(&mut c, &submission(spec_a(), "b1000000000000000000000000000001")).unwrap();
    let conn = c.store.conn();
    let mut m = Mark::start(conn).unwrap();
    let now = crate::time::now_ms();
    assert!(m.since(conn, &now).unwrap().is_empty(), "what's there at the start isn't news");
    let at: String = conn.query_row("SELECT updated_at FROM exec_runs WHERE run_id = ?1", [a.run.hex()], |r| r.get(0)).unwrap();

    // In the mark's own millisecond: a's next revision, and another run.
    conn.execute("UPDATE exec_runs SET revision = 2 WHERE run_id = ?1", [a.run.hex()]).unwrap();
    let b = {
        let mut sub = submission(spec_a(), "b1000000000000000000000000000002");
        sub.spec.prompt.as_mut().unwrap().text = "Another".into();
        accept::submit_in(&mut c, &sub).unwrap()
    };
    let conn = c.store.conn();
    conn.execute("UPDATE exec_runs SET updated_at = ?2 WHERE run_id = ?1", [b.run.hex(), at.clone()]).unwrap();
    let mut got = m.since(conn, &now).unwrap();
    got.sort();
    let mut want = vec![(a.run, a.docket.clone(), 2), (b.run, b.docket.clone(), 1)];
    want.sort();
    assert_eq!(got, want, "both, though neither is past the mark");
    assert!(m.since(conn, &now).unwrap().is_empty(), "never twice");
    conn.execute("UPDATE exec_runs SET revision = 3 WHERE run_id = ?1", [a.run.hex()]).unwrap();
    assert_eq!(m.since(conn, &now).unwrap(), [(a.run, a.docket.clone(), 3)], "again in the same millisecond");

    // A clock an hour back: the change is stamped before the mark.
    let back = super::shift(&at, -3_600_000);
    conn.execute("UPDATE exec_runs SET revision = 4, updated_at = ?2 WHERE run_id = ?1", [a.run.hex(), back.clone()]).unwrap();
    assert_eq!(m.since(conn, &super::shift(&back, 1)).unwrap(), [(a.run, a.docket.clone(), 4)]);
    assert!(m.since(conn, &super::shift(&back, 2)).unwrap().is_empty());
}

/// The attention list's query reads only live attempts,
/// through the partial index `exec_attempts_active`, never every attempt.
#[test]
fn the_quarantined_list_is_served_by_the_partial_index() {
    let c = core();
    let mut st = c.store.conn().prepare(&format!("EXPLAIN QUERY PLAN {QUARANTINED}")).unwrap();
    let plan: Vec<String> = st.query_map([], |r| r.get::<_, String>(3)).unwrap().map(Result::unwrap).collect();
    assert!(plan.iter().any(|p| p.contains("USING INDEX exec_attempts_active")), "{plan:?}");
    assert!(!plan.iter().any(|p| p == "SCAN exec_attempts"), "{plan:?}");
}

/// A command's answer carries the run's
/// `permitted`, as `GET /api/v1/runs/{run}` gives it, so a client needn't
/// read the run again.
#[tokio::test]
async fn r4_a_commands_answer_carries_permitted() {
    let mut c = core();
    let (acc, _) = quarantined(&mut c, REQ, "block:135");
    let hub = Hub::new(c);
    let uri = format!("/api/v1/runs/{}/commands", acc.run.hex());
    let rev = revision(&hub, acc.run);
    let (st, _, v) = hub.post(&uri, json!({ "command_id": "e4000000000000000000000000000001", "action": "mark_lost", "expected_revision": rev, "reason": "gone" })).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let (_, one) = hub.get(&format!("/api/v1/runs/{}", acc.run.hex())).await;
    assert_eq!(v["run"]["permitted"], one["permitted"], "the same as GET's");
    assert_eq!(v["run"]["permitted"], json!(["retry"]), "{v}");
}

#[tokio::test]
async fn s141_t23_run_result_file_downloads_and_isolation() {
    use crate::control::admit::tests::{spec_a, submission};
    use crate::execution::ids::GitOid;
    use crate::execution::wire::FileRef;
    use crate::execution::workspace::ReturnBundle;

    let mut c = core();
    let acc = accept::submit_in(&mut c, &submission(spec_a(), "f2300000000000000000000000000001")).unwrap();
    let at = "2026-12-20T12:00:00.000Z";

    let report_bytes = b"# Review Report\nAll checks passed.\n";
    let report_d = Digest::of(report_bytes);
    let bundle_bytes = b"PACK-RETURN-BUNDLE-BYTES";
    let bundle_d = Digest::of(bundle_bytes);
    let secret_bytes = b"UNRELATED-SECRET-BLOB";
    let secret_d = Digest::of(secret_bytes);

    {
        let conn = c.store.conn();
        for (d, b) in [(&report_d, report_bytes.as_slice()), (&bundle_d, bundle_bytes.as_slice()), (&secret_d, secret_bytes.as_slice())] {
            conn.execute("INSERT INTO blobs (digest, size, bytes, added_at) VALUES (?1, ?2, ?3, ?4)", rusqlite::params![d.hex(), b.len() as i64, b, at]).unwrap();
        }
        let files_json = serde_json::to_string(&vec![FileRef { path: "nested/report.md".into(), digest: report_d.clone(), bytes: report_bytes.len() as u64 }]).unwrap();
        let bundle_json = serde_json::to_string(&ReturnBundle {
            digest: bundle_d.clone(),
            bytes: bundle_bytes.len() as u64,
            base: GitOid::parse(&"1".repeat(40)).unwrap(),
            refs: std::collections::BTreeMap::from([("refs/heads/wh/D-1".into(), GitOid::parse(&"2".repeat(40)).unwrap())]),
        })
        .unwrap();
        conn.execute(
            "INSERT INTO exec_results (run_id, n, name, version, marker, files, bundle, disposition, at) VALUES (?1, 1, 'patch', 1, 'READY', ?2, ?3, 'admitted', ?4)",
            rusqlite::params![acc.run.hex(), files_json, bundle_json, at],
        )
        .unwrap();
    }

    let hub = Hub::new(c);

    // 1. Admitted result file served inline with strict security headers (sha256: prefix).
    let (st, hdrs, body) = hub.call("GET", &format!("/api/v1/runs/{}/results/{}", acc.run.hex(), report_d), "").await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body.as_bytes(), report_bytes);
    assert_eq!(hdrs.get(header::CONTENT_TYPE).unwrap(), "text/markdown; charset=utf-8");
    assert_eq!(hdrs.get(header::CONTENT_DISPOSITION).unwrap(), "inline; filename=\"report.md\"");
    assert_eq!(hdrs.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(), "nosniff");
    assert_eq!(hdrs.get(header::CONTENT_SECURITY_POLICY).unwrap(), "default-src 'none'; sandbox");
    assert_eq!(hdrs.get(header::CACHE_CONTROL).unwrap(), "private, max-age=31536000, immutable");

    // 2. Bare hex digest + run alias + ?download=1 forces Content-Disposition: attachment.
    let alias_enc = crate::enc(&acc.alias);
    let (st, hdrs, body) = hub.call("GET", &format!("/api/v1/runs/{alias_enc}/results/{}?download=1", report_d.hex()), "").await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body.as_bytes(), report_bytes);
    assert_eq!(hdrs.get(header::CONTENT_DISPOSITION).unwrap(), "attachment; filename=\"report.md\"");

    // 3. ReturnBundle digest served as application/octet-stream attachment.
    let (st, hdrs, body) = hub.call("GET", &format!("/api/v1/runs/{}/results/{}", acc.run.hex(), bundle_d.hex()), "").await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body.as_bytes(), bundle_bytes);
    assert_eq!(hdrs.get(header::CONTENT_TYPE).unwrap(), "application/octet-stream");
    assert_eq!(hdrs.get(header::CONTENT_DISPOSITION).unwrap().to_str().unwrap(), format!("attachment; filename=\"{}-patch.bundle\"", acc.alias.replace('/', "-")));

    // 4. Unrelated blob in `blobs` (not referenced by this run's exec_results) MUST be refused with 404.
    let (st, _, body) = hub.call("GET", &format!("/api/v1/runs/{}/results/{}", acc.run.hex(), secret_d), "").await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["error"]["code"], "not_found");

    // 5. Invalid digest -> 400; missing run -> 404.
    let (st, _, _) = hub.call("GET", &format!("/api/v1/runs/{}/results/not-a-digest", acc.run.hex()), "").await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _, _) = hub.call("GET", &format!("/api/v1/runs/D-999%2Fr1/results/{}", report_d.hex()), "").await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}
