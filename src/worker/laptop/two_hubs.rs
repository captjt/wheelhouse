//! Two hubs on stand-ins, in process (M2): A
//! is the "Studio", a control plane serving `/worker/v1` and the owner API
//! on loopback HTTP behind a proxy (`Plane`). B is the "laptop": a
//! hub with its own control plane, its own `D-` dockets and runs, and its
//! embedded worker, which also enrolls with A. One `wh serve`'s worth of
//! B: one Rex follower, one worker, two links.
//!
//! - J1 steps 1–4 both ways: B's own docket's run stays B's; a new docket
//!   started on B becomes A's `S-` docket and runs on B's worker; a run A
//!   pins to B runs there; B's `wh run show` and `wh run cancel` reach A
//!   for A's runs; B never makes a docket for A's panes, and their hooks
//!   reach A as `Hook` events.
//! - The lid closes: B unreachable mid-run, A's attempt goes `unreachable`
//!   and never ends; its end, spooled on B, reaches A once B is back, and
//!   nothing starts twice.
//! - T21: unmanaged panes, a basic host, a managed worker, hooks, a fork,
//!   aliases: one driver per Rex, no duplicate docket.

use super::*;
use crate::control::dispatch::tests::Scratch;
use crate::control::store as cs;
use crate::execution::ids::RunId;
use crate::execution::state::AttemptPhase;
use crate::worker::remote::tests::Plane;
use serde_json::json;
use std::time::Duration;

/// The laptop: B's hub (its own control plane, embedded worker and
/// dispatcher, as `Scratch` runs them) with its worker's remote links
/// running, and `execution.control` in its own settings file.
pub(crate) struct Laptop {
    pub s: Scratch,
    links: tokio::task::JoinHandle<()>,
    // Dropped after `s`, whose guard it was set before.
    _settings: crate::settings::EnvGuard,
}

impl Drop for Laptop {
    fn drop(&mut self) {
        self.links.abort();
    }
}

pub(crate) struct TwoHubs {
    pub a: Plane,
    pub b: Laptop,
    pub pin: crate::worker::remote::Pin,
    _dir: crate::hub::TestDir,
}

impl TwoHubs {
    /// A and B, B's worker enrolled with A through B's own route (which
    /// sets `execution.control`), linked to both.
    pub(crate) async fn new(tag: &str, world: Value) -> TwoHubs {
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-m2b-{tag}-{}", cs::new_id().short())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let settings = dir.0.join("settings.json");
        std::fs::write(&settings, "{}\n").unwrap();
        let guard = crate::settings::EnvGuard::set(&[("WH_SETTINGS", Some(&settings))]);
        let a = Plane::start(&dir.0.join("studio")).await;
        let s = Scratch::new(tag, world).await;
        let links = tokio::spawn(crate::worker::remote::run(s.w.clone()));
        let b = Laptop { s, links, _settings: guard };
        let code = a.invite("mbp");
        let (status, v) = b.call("POST", "/api/v1/worker/enroll", Some(json!({ "server": a.url(), "code": code, "name": "mbp" }))).await;
        assert_eq!(status, 200, "enroll: {v}");
        assert_eq!(v["control_set"], true, "{v}");
        let pin: crate::worker::remote::Pin = b.s.w.pins().unwrap().into_iter().next().unwrap();
        b.s.until("mbp registers with the Studio", || a.worker_row(pin.worker).2.is_some()).await;
        TwoHubs { a, b, pin, _dir: dir }
    }

    /// The Studio's run, as A has it.
    pub(crate) fn a_run(&self, run: RunId) -> cs::RunRow {
        self.a.run(run)
    }

    pub(crate) async fn until_a_phase(&self, run: RunId, phase: AttemptPhase) {
        let a = &self.a;
        self.b
            .s
            .until(&format!("{run} is {phase:?} on A"), || {
                let n = cs::run(a.shared.lock().store.conn(), run).unwrap().and_then(|r| r.current_n);
                n.is_some_and(|n| a.attempt(run, n).phase == phase)
            })
            .await;
    }

    /// A's events of one kind on an attempt's stream, as A admitted them.
    pub(crate) fn a_events(&self, run: RunId, n: u32, kind: &str) -> Vec<Value> {
        let core = self.a.shared.lock();
        let c = core.store.conn();
        let mut st = c.prepare("SELECT bytes, disposition FROM exec_events WHERE stream = ?1 ORDER BY seq").unwrap();
        st.query_map([format!("attempt:{run}.{n}")], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .unwrap()
            .map(|x| x.unwrap())
            .filter_map(|(b, d)| {
                serde_json::from_str::<Value>(&b).ok().map(|mut v| {
                    v["disposition"] = json!(d);
                    v
                })
            })
            .filter(|v| v["type"] == kind)
            .collect()
    }
}

impl Laptop {
    /// One call to B's own router, as `wh` and the apps make it.
    pub(crate) async fn call(&self, method: &str, uri: &str, body: Option<Value>) -> (u16, Value) {
        let (status, v, _) = self.call_h(method, uri, body).await;
        (status, v)
    }

    /// One call to B's router with unix-socket peer credentials (`pid`), as
    /// `local::serve` passes them for a local process calling `/api/hook`.
    pub(crate) async fn call_as(&self, pid: i32, method: &str, uri: &str, body: Option<Value>) -> (u16, Value) {
        use tower::ServiceExt;
        let mut req = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "127.0.0.1:7500")
            .header("x-wheelhouse", "1")
            .header("content-type", "application/json")
            .body(body.map_or_else(axum::body::Body::empty, |b| axum::body::Body::from(b.to_string())))
            .unwrap();
        req.extensions_mut().insert(axum::extract::ConnectInfo(crate::worker::local::Peer { pid: Some(pid), uid: None }));
        let res = crate::server::router(self.s.shared.clone()).oneshot(req).await.unwrap();
        let status = res.status().as_u16();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    pub(crate) fn pane_pid(&self, block: &str) -> i32 {
        self.panes().into_iter().find(|p| p["block_id"] == block).and_then(|p| p["pid"].as_i64()).expect("pane pid") as i32
    }

    pub(crate) async fn call_h(&self, method: &str, uri: &str, body: Option<Value>) -> (u16, Value, axum::http::HeaderMap) {
        use tower::ServiceExt;
        let req = axum::http::Request::builder().method(method).uri(uri).header("host", "127.0.0.1:7500").header("x-wheelhouse", "1").header("content-type", "application/json");
        let body = body.map_or_else(axum::body::Body::empty, |b| axum::body::Body::from(b.to_string()));
        let res = crate::server::router(self.s.shared.clone()).oneshot(req.body(body).unwrap()).await.unwrap();
        let status = res.status().as_u16();
        let headers = res.headers().clone();
        let v = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 4 << 20).await.unwrap()).unwrap_or(Value::Null);
        (status, v, headers)
    }

    /// B's dockets, by ID.
    pub(crate) fn dockets(&self) -> Vec<String> {
        self.s.shared.lock().store.states().unwrap().into_iter().map(|s| s.id.clone()).collect()
    }

    /// B's runs.
    pub(crate) fn runs(&self) -> usize {
        self.s.shared.lock().store.conn().query_row("SELECT count(*) FROM exec_runs", [], |r| r.get::<_, i64>(0)).unwrap() as usize
    }

    /// B's Rex's panes.
    pub(crate) fn panes(&self) -> Vec<Value> {
        self.s.world.blocks(None)
    }

    /// The agent in pane `block` quits, as when you exit it.
    pub(crate) fn quit(&self, block: &str) {
        let pid = self.panes().into_iter().find(|b| b["block_id"] == block).and_then(|b| b["pid"].as_u64()).expect("the pane runs a process");
        assert!(pid <= 99_999, "a real process");
        crate::control::dispatch::tests::kill_pane_pid(pid, &self.s.dir.0);
    }
}

fn run_id(v: &Value) -> RunId {
    RunId::parse(v.as_str().unwrap_or_else(|| panic!("a run: {v}"))).unwrap()
}

/// J1 steps 1–4 on stand-ins, both directions.
#[tokio::test]
async fn j1_both_ways_each_run_on_its_own_control_plane() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = TwoHubs::new("j1", json!({})).await;
    let (a, b) = (&h.a, &h.b);
    let work = b.s.work.to_string_lossy().into_owned();

    // 1. A run started on B for one of B's own D- dockets runs on B's own
    //    control plane: its run is B's, and A never hears of it.
    let d = b.s.shared.lock().open(&crate::hub::Who::Hub, "Laptop work", json!({ "protocol": "agent" })).unwrap();
    let (status, v) = b.s.post_start(json!({ "app": "claude", "cwd": work, "prompt": "Fix the retry test", "docket": d }), None).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["docket"], d.as_str());
    assert!(v.get("control").is_none(), "B's own: {v}");
    let local = run_id(&v["run"]);
    assert!(cs::run(b.s.shared.lock().store.conn(), local).unwrap().is_some(), "B keeps its own run");
    assert!(cs::run(a.shared.lock().store.conn(), local).unwrap().is_none(), "A never hears of it");
    assert_eq!(cs::attempt(b.s.shared.lock().store.conn(), AttemptRef { run: local, n: 1 }).unwrap().unwrap().kind, crate::execution::transition::AttemptKind::Embedded);

    // 2. A new docket started on B (`wh start`) is A's S- docket, placed by
    //    A on B's worker (a pin), with B's request ID; it runs on B's Rex,
    //    and B's answer is the legacy route's, naming the Studio.
    let request = cs::new_id().hex();
    let (status, v) = b.s.post_start(json!({ "app": "claude", "cwd": work, "prompt": "Ship the release notes" }), Some(&request)).await;
    assert_eq!(status, 200, "{v}");
    let s1 = v["docket"].as_str().unwrap().to_string();
    assert!(s1.starts_with("S-"), "the Studio's docket: {v}");
    assert_eq!((v["request_id"].as_str(), v["control"].as_str()), (Some(request.as_str()), Some(h.pin.name().as_str())));
    assert!(v["pane"].as_str().unwrap().starts_with("wheelhouse/"), "{v}");
    let remote = run_id(&v["run"]);
    let r = h.a_run(remote);
    assert_eq!(r.docket, s1);
    let at = a.attempt(remote, 1);
    assert_eq!((at.kind, at.worker_id), (crate::execution::transition::AttemptKind::Remote, Some(h.pin.worker)), "placed on B's worker by A");
    let req_row: String = a.shared.lock().store.conn().query_row("SELECT request_id FROM exec_requests WHERE run_id = ?1", [remote.hex()], |r| r.get(0)).unwrap();
    assert_eq!(req_row, request, "the same request ID");
    // The same request again is the same run, from A.
    let (status, again) = b.s.post_start(json!({ "app": "claude", "cwd": work, "prompt": "Ship the release notes" }), Some(&request)).await;
    assert_eq!((status, again["run"].as_str()), (200, Some(remote.hex().as_str())), "{again}");
    assert_eq!(b.dockets(), std::slice::from_ref(&d), "B never makes a docket for A's run");
    assert_eq!(b.runs(), 1, "nor a run");
    let block = v["block"].as_str().unwrap().to_string();
    assert!(b.panes().iter().any(|p| p["block_id"] == block.as_str()), "on B's Rex");

    // `wh run start` on B (the owner API): A's too, its 202 relayed.
    let body = json!({ "v": 1, "request_id": cs::new_id().hex(), "spec": {
        "v": 1, "target": { "kind": "new_docket" }, "role": { "kind": "agent" }, "agent": { "app": "claude-code" },
        "prompt": { "text": "Second" }, "workspace": { "kind": "folder", "path": work }, "placement": { "mode": "this_device" } } });
    let (status, v, headers) = b.call_h("POST", "/api/v1/runs", Some(body)).await;
    assert_eq!(status, 202, "{v}");
    assert!(v["run"]["alias"].as_str().unwrap().starts_with("S-"), "{v}");
    assert_eq!(headers.get("x-wh-control").and_then(|h| h.to_str().ok()), Some(h.pin.name().as_str()));
    let second = run_id(&v["run"]["run"]);
    h.until_a_phase(second, AttemptPhase::Running).await;

    // B's clients show A's runs placed on this Mac, from the journal,
    // labeled with A's name.
    let (_, ls) = b.call("GET", "/api/v1/runs", None).await;
    let here: Vec<&Value> = ls["elsewhere"].as_array().map(|a| a.iter().collect()).unwrap_or_default();
    assert!(here.iter().any(|e| e["run"] == remote.hex().as_str() && e["name"] == h.pin.name().as_str() && e["state"] == "running"), "{ls}");
    assert!(ls["runs"].as_array().unwrap().iter().all(|r| r["run"] != remote.hex().as_str()), "never as B's own run");

    // 3. A run started on A, pinned to B, runs on B.
    let third = a.submit(h.pin.worker, &b.s.work, "From the Studio");
    h.until_a_phase(third, AttemptPhase::Running).await;
    let third_block = cs::binding_of(a.shared.lock().store.conn(), AttemptRef { run: third, n: 1 }).unwrap().unwrap().block.unwrap();
    assert!(b.panes().iter().any(|p| p["block_id"] == third_block.as_str()));

    // 4. B's `wh run show` and `wh run cancel` reach A for A's runs: by ID
    //    and by alias.
    let alias = h.a_run(third).alias();
    let (status, shown, headers) = b.call_h("GET", &format!("/api/v1/runs/{}", crate::enc(&alias)), None).await;
    assert_eq!((status, shown["run"].as_str()), (200, Some(third.hex().as_str())), "{shown}");
    assert_eq!(headers.get("x-wh-control").and_then(|h| h.to_str().ok()), Some(h.pin.name().as_str()));
    let (status, v) = b
        .call(
            "POST",
            &format!("/api/v1/runs/{}/commands", third.hex()),
            Some(json!({ "action": "cancel", "command_id": cs::new_id().hex(), "expected_revision": shown["revision"] })),
        )
        .await;
    assert_eq!(status, 200, "{v}");
    h.until_a_phase(third, AttemptPhase::Ended).await;
    assert_eq!(a.attempt(third, 1).outcome, Some(crate::execution::codes::Outcome::Canceled));
    b.s.until("its pane closed on B", || !b.panes().iter().any(|p| p["block_id"] == third_block.as_str())).await;
    // B's own run is still found on B.
    let (status, mine) = b.call("GET", &format!("/api/v1/runs/{}", local.hex()), None).await;
    assert_eq!((status, mine["docket"].as_str()), (200, Some(d.as_str())));

    // B's own hub never makes a docket for A's panes; a hook from
    // one without peer credentials is refused 403, and one from the pane's
    // own process (it lost WH_SOCKET) reaches A as a Hook event on its stream.
    let hook = json!({ "event": "UserPromptSubmit", "agent": "claude-code", "block": block, "payload": { "session_id": "s-r1", "prompt": "And the changelog", "cwd": work } });
    let (status, v) = b.call("POST", "/api/hook", Some(hook.clone())).await;
    assert_eq!(status, 403, "no peer credentials: {v}");
    let (status, v) = b.call_as(b.pane_pid(&block), "POST", "/api/hook", Some(hook)).await;
    assert_eq!((status, v["worker"].as_bool()), (200, Some(true)), "{v}");
    b.s.until("A admits the Hook event", || h.a_events(remote, 1, "hook").iter().any(|e| e["data"]["prompt"] == "And the changelog" && e["disposition"] == "admitted")).await;
    assert_eq!(b.dockets(), std::slice::from_ref(&d), "B made no docket for A's panes");
    assert!(!b.s.shared.lock().agents.by_block.contains_key(&block), "B's tracker doesn't follow A's pane");

    // A's run ends on B (its agent quits): A ends it, and B lets the pane go.
    b.quit(&block);
    h.until_a_phase(remote, AttemptPhase::Ended).await;
    b.s.until("B's partition lets the pane go once A has its end", || b.s.w.partition.remote(&block).is_none()).await;
    assert_eq!(b.dockets(), [d], "still no docket of B's for it");
}

impl TwoHubs {
    /// A's view of an attempt's observation now.
    pub(crate) fn a_observation(&self, run: RunId, n: u32) -> crate::execution::state::Observation {
        let core = self.a.shared.lock();
        let c = core.store.conn();
        let r = cs::run(c, run).unwrap().unwrap();
        let at = cs::attempt(c, AttemptRef { run, n }).unwrap().unwrap();
        cs::attempt_state(c, &r, &at).unwrap().observation
    }

    /// The lid closes: nothing from B reaches A, and A's answers don't
    /// reach B.
    pub(crate) fn close_lid(&self) {
        self.a.proxy.point(1);
        self.a.proxy.cut();
    }

    pub(crate) fn open_lid(&self) {
        self.a.proxy.point(self.a.port);
    }

    /// The Binds A sent for a run: one per create.
    pub(crate) fn a_binds(&self, run: RunId) -> usize {
        let core = self.a.shared.lock();
        let mut st = core.store.conn().prepare("SELECT body FROM exec_outbox WHERE run_id = ?1").unwrap();
        st.query_map([run.hex()], |r| r.get::<_, String>(0)).unwrap().map(|b| serde_json::from_str::<Value>(&b.unwrap()).unwrap()).filter(|c| c["body"]["type"] == "bind").count()
    }
}

/// The lid closes on stand-ins (J1 step 4): B can't be reached
/// mid-run. A's attempt stays Running with an `unreachable` observation,
/// never ended; a new docket started on B meanwhile waits (it's refused,
/// saying so, and nothing is made). B comes back: it registers again, the
/// Welcome says continue, and nothing starts twice. Closed again, the
/// agent quits while B is away: its end is spooled on B and reaches A
/// once B is back, once.
#[tokio::test]
async fn the_lid_closes_mid_run_and_nothing_starts_twice() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = TwoHubs::new("lid", json!({})).await;
    let (a, b) = (&h.a, &h.b);
    let work = b.s.work.to_string_lossy().into_owned();
    let (status, v) = b.s.post_start(json!({ "app": "claude", "cwd": work, "prompt": "A long task" }), None).await;
    assert_eq!(status, 200, "{v}");
    let run = run_id(&v["run"]);
    let block = v["block"].as_str().unwrap().to_string();
    let connection = a.worker_row(h.pin.worker).3;

    h.close_lid();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    // A's freshness sweep, with a short stale window for the test.
    crate::control::worker_api::sweep_after(&a.shared, Duration::from_millis(1000)).unwrap();
    assert!(matches!(h.a_observation(run, 1), crate::execution::state::Observation::Unreachable { .. }), "{:?}", h.a_observation(run, 1));
    assert_eq!(a.attempt(run, 1).phase, AttemptPhase::Running, "never ended for a closed lid");
    // New coordinated work waits: refused here, saying so, and nothing
    // made. Through the test's proxy the request goes out and its answer
    // never comes, so it's `outcome_unknown`; with nothing to connect to,
    // `unavailable`.
    let dockets = b.dockets();
    let waiting = cs::new_id().hex();
    let (status, v) = b.s.post_start(json!({ "app": "claude", "cwd": work, "prompt": "While away" }), Some(&waiting)).await;
    assert!(matches!((status, v["code"].as_str()), (400, Some("unavailable")) | (502, Some("outcome_unknown"))), "{v}");
    assert_eq!(v["request_id"].as_str(), Some(waiting.as_str()), "{v}");
    assert_eq!(b.dockets(), dockets, "no docket made on B for it");
    assert_eq!(b.panes().len(), 1, "no pane made for it");

    h.open_lid();
    b.s.until("B registers again", || a.worker_row(h.pin.worker).3 > connection).await;
    b.s.until("the Welcome said continue", || b.s.w.link(h.pin.control).resume.iter().any(|r| r.attempt.run == run && r.verdict == crate::execution::wire::Verdict::Continue))
        .await;
    b.s.until("A sees it current again", || matches!(h.a_observation(run, 1), crate::execution::state::Observation::Current { .. })).await;
    assert_eq!(a.attempt(run, 1).phase, AttemptPhase::Running);
    assert_eq!((h.a_run(run).current_n, h.a_binds(run), b.panes().len()), (Some(1), 1, 1), "one attempt, one create, one pane");
    // The start that waited, sent again with its request ID: one run, now.
    let (status, v) = b.s.post_start(json!({ "app": "claude", "cwd": work, "prompt": "While away" }), Some(&waiting)).await;
    assert_eq!(status, 200, "{v}");
    let (status, again) = b.s.post_start(json!({ "app": "claude", "cwd": work, "prompt": "While away" }), Some(&waiting)).await;
    assert_eq!((status, again["run"].as_str()), (200, v["run"].as_str()), "the same run: {again}");
    assert_eq!(b.panes().len(), 2, "one pane for it");

    // Closed again; the agent quits while B is away.
    let connection = a.worker_row(h.pin.worker).3;
    h.close_lid();
    b.quit(&block);
    b.s.until("B spools the end", || {
        b.s.w
            .journal(|j| j.unacked(h.pin.control))
            .unwrap()
            .iter()
            .any(|e| e.stream == crate::execution::wire::Stream::Attempt { attempt: AttemptRef { run, n: 1 } } && e.bytes.contains("\"ended\""))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(a.attempt(run, 1).phase, AttemptPhase::Running, "A hasn't heard yet");
    assert!(b.s.w.partition.remote(&block).is_some(), "held until A has its end");
    h.open_lid();
    h.until_a_phase(run, AttemptPhase::Ended).await;
    assert!(a.worker_row(h.pin.worker).3 > connection, "it came back with a register");
    assert_eq!(a.attempt(run, 1).outcome, Some(crate::execution::codes::Outcome::Exited));
    assert_eq!(h.a_events(run, 1, "ended").iter().filter(|e| e["disposition"] == "admitted").count(), 1, "ended once");
    assert_eq!((h.a_run(run).current_n, h.a_binds(run)), (Some(1), 1), "nothing started twice");
    b.s.until("B lets the pane go once A has its end", || b.s.w.partition.remote(&block).is_none()).await;
}

/// T21 on stand-ins: B's Rex mixes an ordinary unmanaged pane, a basic
/// host's, B's own run, and A's runs (a managed worker), with hooks, a
/// session fork and aliases. One driver per Rex: B's follower is the
/// only one on B's Rex, A records B's Rex as its worker's and never
/// follows it, and B follows its basic host as before. No duplicate
/// docket: B's dockets are its own run's and its unmanaged pane's; A's
/// runs have A's dockets only.
#[tokio::test]
async fn t21_mixed_panes_one_driver_no_duplicate_docket() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let world = json!({ "hosts": { "mac": { "this_machine": true, "sessions": [] }, "mini": { "home": "/srv", "sessions": [], "host_id": "host-mini" } } });
    let h = TwoHubs::new("t21", world).await;
    let (a, b) = (&h.a, &h.b);
    let work = b.s.work.to_string_lossy().into_owned();
    // One driver per Rex: A knows B's Rex as its worker's, and keeps off it.
    let enrolled = crate::runtime::rex::enrolled_instances(a.shared.lock().store.conn());
    assert!(enrolled.contains("host-here"), "A records B's Rex: {enrolled:?}");
    b.s.until("B follows its basic host", || b.s.shared.lock().mirror.host_links.get("mini").is_some_and(|l| l.connected)).await;

    // A managed worker: A's run on B, started from B (a new docket) and its alias.
    let (status, v) = b.s.post_start(json!({ "app": "claude", "cwd": work, "prompt": "Managed" }), None).await;
    assert_eq!(status, 200, "{v}");
    let (run, managed) = (run_id(&v["run"]), v["block"].as_str().unwrap().to_string());
    let alias = h.a_run(run).alias();
    let (status, shown) = b.call("GET", &format!("/api/v1/runs/{}", crate::enc(&alias)), None).await;
    assert_eq!((status, shown["run"].as_str()), (200, Some(run.hex().as_str())), "B shows A's run by its alias");
    let (status, shown) = b.call("GET", &format!("/api/v1/runs/{}", crate::enc(&format!("{alias}.1"))), None).await;
    assert_eq!((status, shown["run"].as_str()), (200, Some(run.hex().as_str())), "and by its attempt's alias");

    // B's own run, on its own docket.
    let d = b.s.shared.lock().open(&crate::hub::Who::Hub, "Own", json!({ "protocol": "agent" })).unwrap();
    let (status, v) = b.s.post_start(json!({ "app": "claude", "cwd": work, "prompt": "Own run", "docket": d }), None).await;
    assert_eq!(status, 200, "{v}");
    let own = v["block"].as_str().unwrap().to_string();

    // An ordinary unmanaged pane: an agent started by hand in B's Rex.
    let pid = std::process::Command::new(b.s.dir.0.join("bin/sleep")).arg("600").spawn().unwrap().id();
    b.s.world.edit(|w| {
        let pane = json!({ "block_id": "block:hand", "label": "scratch", "process": "claude", "pid": pid, "cwd": work, "records": [] });
        let s = w["sessions"].as_array_mut().unwrap();
        s.push(json!({ "session_id": "session:hand", "label": "hand", "windows": [{ "window_id": "window:hand", "blocks": [pane] }] }));
    });
    b.s.until("B's mirror shows the unmanaged pane", || b.s.shared.lock().mirror.panes.contains_key("block:hand")).await;
    let hook = |block: &str, event: &str, payload: Value| json!({ "event": event, "agent": "claude-code", "block": block, "payload": payload });
    let (status, v) = b.call("POST", "/api/hook", Some(hook("block:hand", "SessionStart", json!({ "session_id": "s-hand", "source": "startup", "cwd": work })))).await;
    assert_eq!(status, 200, "{v}");
    let hand = v["docket"].as_str().map(str::to_string).or_else(|| crate::agents::docket_of(&b.s.shared.lock(), "block:hand")).expect("the unmanaged pane's docket");
    assert!(hand.starts_with("D-"), "B's, as before: {hand}");

    // Hooks in A's pane: refused without peer credentials; from the
    // pane's own process, each goes to A and never opens a docket on B.
    let (status, v) = b.call("POST", "/api/hook", Some(hook(&managed, "SessionStart", json!({ "session_id": "s-m", "source": "startup", "cwd": work })))).await;
    assert_eq!(status, 403, "no peer credentials: {v}");
    let managed_pid = b.pane_pid(&managed);
    for (event, payload) in [
        ("SessionStart", json!({ "session_id": "s-m", "source": "startup", "cwd": work })),
        ("UserPromptSubmit", json!({ "session_id": "s-m", "prompt": "Go", "cwd": work })),
        ("Stop", json!({ "session_id": "s-m", "cwd": work })),
    ] {
        let (status, v) = b.call_as(managed_pid, "POST", "/api/hook", Some(hook(&managed, event, payload))).await;
        assert_eq!((status, v["worker"].as_bool()), (200, Some(true)), "{event}: {v}");
    }
    b.s.until("A admits the three Hook events", || h.a_events(run, 1, "hook").iter().filter(|e| e["disposition"] == "admitted").count() == 3).await;
    // A session fork in B's own pane is B's tracker's, as before.
    let (status, _) = b.call("POST", "/api/hook", Some(hook(&own, "SessionStart", json!({ "session_id": "s-own", "source": "startup", "cwd": work })))).await;
    assert_eq!(status, 200);

    // The follower's passes, every pane at once.
    let blocks: Vec<String> = b.panes().iter().filter_map(|p| p["block_id"].as_str().map(str::to_string)).collect();
    crate::agents::reconcile(&mut b.s.shared.lock(), blocks);
    let mut dockets = b.dockets();
    dockets.sort();
    let mut want = vec![d.clone(), hand.clone()];
    want.sort();
    assert_eq!(dockets, want, "no duplicate docket on B: its own run's and its unmanaged pane's only");
    assert_eq!(crate::agents::docket_of(&b.s.shared.lock(), &managed), None);
    assert_eq!(crate::agents::docket_of(&b.s.shared.lock(), &own).as_deref(), Some(d.as_str()));
    // A's dockets: the one for its run only.
    let a_dockets: Vec<String> = a.shared.lock().store.states().unwrap().into_iter().map(|s| s.id.clone()).filter(|i| i.starts_with("S-")).collect();
    assert_eq!(a_dockets, [h.a_run(run).docket], "A's run's docket only");
    // B's capacity, as each link sees it, counts the unmanaged agent.
    assert!(b.s.w.inventory(h.pin.control).unwrap().capacity.unmanaged_agents >= 1);
    // A session fork in A's pane reaches A and ends the attempt `new_session`.
    let (status, v) = b.call_as(managed_pid, "POST", "/api/hook", Some(hook(&managed, "SessionStart", json!({ "session_id": "s-fork", "source": "resume", "cwd": work })))).await;
    assert_eq!((status, v["worker"].as_bool()), (200, Some(true)), "session fork: {v}");
    h.until_a_phase(run, AttemptPhase::Ended).await;
    assert_eq!(a.attempt(run, 1).end_reason, Some(crate::execution::codes::ReasonCode::NewSession));
    crate::control::dispatch::tests::kill_pane_pid(u64::from(pid), &b.s.dir.0);
}

/// T02 (remote): a failed read on the laptop never
/// completes the Studio's live work. With A's run going on B, B's Rex
/// restarts and its pane's session view fails, then its program status:
/// held past every grace, A's attempt stays Running, no end reaches A, and
/// B makes no docket. Complete evidence restores it with no second start;
/// the true exit is then handled once.
#[tokio::test]
async fn t02_a_failed_read_on_the_laptop_never_ends_the_studios_run() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = TwoHubs::new("t02", json!({})).await;
    let (a, b) = (&h.a, &h.b);
    let work = b.s.work.to_string_lossy().into_owned();
    let (status, v) = b.s.post_start(json!({ "app": "claude", "cwd": work, "prompt": "Keep at it" }), None).await;
    assert_eq!(status, 200, "{v}");
    let run = run_id(&v["run"]);
    let block = v["block"].as_str().unwrap().to_string();
    let session = b.s.world.read()["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["windows"].as_array().unwrap().iter().any(|w| w["blocks"].as_array().unwrap().iter().any(|x| x["block_id"] == block.as_str())))
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let dockets = b.dockets();
    let restart = |b: &Laptop| b.s.world.edit(|w| w["restarts"] = json!(w["restarts"].as_u64().unwrap_or(0) + 1));
    for (key, id) in [("fail_view", session.as_str()), ("fail_status", block.as_str())] {
        b.s.world.edit(|w| w[key] = json!([id]));
        restart(b);
        b.s.until(&format!("B's read with {key} is partial"), || b.s.w.observe.coverage() == crate::mirror::Coverage::Partial).await;
        // Past the worker's grace (600 ms here) and several sweeps.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert_eq!(a.attempt(run, 1).phase, AttemptPhase::Running, "{key}: a failed read ended A's run");
        assert!(h.a_events(run, 1, "ended").is_empty() && h.a_events(run, 1, "stopped").is_empty(), "{key}: no end reached A");
        assert!(b.s.w.partition.remote(&block).is_some(), "{key}: still held for A");
        assert_eq!(b.dockets(), dockets, "{key}: no docket on B");
        b.s.world.edit(|w| w[key] = json!(false));
        restart(b);
        b.s.until("B's read is complete again", || b.s.w.observe.coverage() == crate::mirror::Coverage::Complete).await;
    }
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert_eq!(a.attempt(run, 1).phase, AttemptPhase::Running);
    assert_eq!((h.a_run(run).current_n, h.a_binds(run), b.panes().len()), (Some(1), 1, 1), "no second start");
    // The true exit, once.
    b.quit(&block);
    h.until_a_phase(run, AttemptPhase::Ended).await;
    assert_eq!(h.a_events(run, 1, "ended").iter().filter(|e| e["disposition"] == "admitted").count(), 1);
    assert_eq!(b.dockets(), dockets);
}

/// A start on the laptop for a docket that's the Studio's
/// goes there with its request ID; the Studio's admission answers 429, and
/// the laptop's legacy route passes on that 429 and its wait, so `wh start`
/// sends the same request again. Nothing starts on either Mac.
#[tokio::test(flavor = "multi_thread")]
async fn m3f_the_studios_429_reaches_the_laptops_start() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = TwoHubs::new("adm", json!({})).await;
    let (a, b) = (&h.a, &h.b);
    let off = crate::settings::registry::AdmissionSetting { submit_per_s: 1, submit_burst: 1, queued_max: 0, queued_per_project: 0 };
    a.shared.admission().pin(off);
    let _ = a.shared.admission().take("owner", 1, 1);
    let panes = b.panes().len();
    let work = b.s.work.to_string_lossy().into_owned();
    let (status, v) = b.s.post_start(json!({ "app": "claude", "cwd": work, "prompt": "Ship the release notes" }), Some(&cs::new_id().hex())).await;
    assert_eq!(status, 429, "{v}");
    assert_eq!(v["code"], "admission_pressure");
    assert!(v["error"].as_str().unwrap().contains("faster than Wheelhouse takes them"), "{v}");
    let ms = v["retry_after_ms"].as_u64().unwrap();
    assert!((1..=1250).contains(&ms), "{ms}");
    assert_eq!((b.panes().len(), b.runs()), (panes, 0), "nothing started");
}

/// Enrolling while a review round is running on the laptop: the pin is
/// kept, but `execution.control` isn't set, and the route says why, so `wh
/// worker enroll` can say it rather than print success. A posted review
/// (waiting on its author) holds nothing: the Mac that found one weeks ago
/// still switches.
#[tokio::test]
async fn enrolling_says_why_the_control_switch_was_refused() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    for (tag, state, set) in [("enr-reviewing", "reviewing", false), ("enr-posted", "posted", true)] {
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-{tag}-{}", cs::new_id().short())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let settings = dir.0.join("settings.json");
        std::fs::write(&settings, "{}\n").unwrap();
        let guard = crate::settings::EnvGuard::set(&[("WH_SETTINGS", Some(&settings))]);
        let a = Plane::start(&dir.0.join("studio")).await;
        let s = Scratch::new(tag, json!({})).await;
        s.shared
            .lock()
            .store
            .conn()
            .execute(
                "INSERT INTO review_prs (key, repo, pr, docket, body, updated_at) VALUES ('acme/api#7', 'acme/api', 7, 'D-7', ?1, '2026-12-17T12:00:00Z')",
                [json!({ "state": state, "phase": "awaiting" }).to_string()],
            )
            .unwrap();
        let links = tokio::spawn(crate::worker::remote::run(s.w.clone()));
        let b = Laptop { s, links, _settings: guard };
        let code = a.invite("mbp");
        let (status, v) = b.call("POST", "/api/v1/worker/enroll", Some(json!({ "server": a.url(), "code": code, "name": "mbp" }))).await;
        assert_eq!(status, 200, "{state}: the pin is kept either way: {v}");
        assert_eq!(v["control_set"], set, "{state}: {v}");
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(saved["execution"]["control"].is_string(), set, "{state}: {saved}");
        if set {
            assert!(v["control_error"].is_null(), "{v}");
        } else {
            let why = v["control_error"].as_str().unwrap_or_default();
            assert!(why.contains("fleet rounds are live") && why.contains("Review acme/api#7"), "{why}");
        }
    }
}
