//! Review round 1 (spec/review-m2-b-r1.md), finding by finding. The
//! reviewer's probes (spec/m2b-review-probes.patch) are kept here as
//! tests; each failed at 03335ce. B1's own test is in `messages`.

use super::two_hubs::TwoHubs;
use super::*;
use crate::control::store as cs;
use crate::execution::state::AttemptPhase;
use crate::execution::wire::Drain;
use serde_json::json;

fn hold_remote(w: &Worker, block: &str) -> (ControlId, AttemptRef) {
    let studio = ControlId(random_id());
    let a = attempt();
    w.partition.hold(block, partition::Held { control: studio, attempt: a, remote: true });
    (studio, a)
}

/// Pin `control` in `w`'s journal as a Studio at `endpoint`, as enrollment
/// does, stopped when `stopped` says why.
fn pin(w: &Worker, control: ControlId, endpoint: &str, stopped: Option<&str>) -> crate::execution::ids::WorkerId {
    let id = crate::execution::ids::WorkerId(random_id());
    w.journal(|j| {
        j.set_meta(&format!("control.{control}.endpoint"), endpoint)?;
        j.set_meta(&format!("control.{control}.worker_id"), &id.hex())?;
        j.set_meta(&format!("control.{control}.key"), "ed25519:00")?;
        if let Some(s) = stopped {
            j.set_meta(&format!("control.{control}.stopped"), s)?;
        }
        Ok(())
    })
    .unwrap();
    id
}

fn entries(core: &crate::hub::Core, docket: &str) -> Vec<crate::record::Entry> {
    crate::control::admit::tests::entries(core, docket)
}

/// S1: in `serve`'s order (`worker::boot_into`, then `agents::load`, then
/// the control plane's install), the tracker sees the partition: a laptop
/// docket's stale claim on the Studio's pane isn't tracked. Open 3: that
/// claim is let go once, with a note naming the Studio's run.
#[test]
fn r2_s1_load_sees_the_partition_in_serves_order_and_lets_a_stale_claim_go_once() {
    let (_d, w) = worker("r2-load", u32::MAX);
    let block = "block:studio-load";
    let (_, a) = hold_remote(&w, block);
    let mut core = crate::hub::test_core();
    // A claim an M2-A hub left on one of this hub's dockets.
    let d = core.open(&crate::hub::Who::Hub, "Old", json!({ "protocol": "agent", "agent": { "app": "claude-code", "block": block, "host": "local" } })).unwrap();
    // What `boot_into` does after `boot`, before the tracker loads.
    crate::worker::expose(&mut core, &w);
    assert!(core.runs.worker.is_none(), "as in serve at load time: not installed yet");
    crate::agents::load(&mut core).unwrap();
    assert!(!core.agents.by_block.contains_key(block), "load tracked a pane the partition holds for another control plane");
    let st = core.store.state(&d).unwrap().unwrap();
    assert!(st.agents_on().all(|x| x.agent.block != block), "the stale claim is let go");
    let notes: Vec<_> = entries(&core, &d).into_iter().filter(|e| e.kind == "note" && e.data["run"] == a.run.hex().as_str()).collect();
    assert_eq!(notes.len(), 1, "one note naming the run");
    assert_eq!(entries(&core, &d).iter().filter(|e| e.kind == "release").count(), 1);
    // A second boot finds nothing to let go.
    crate::agents::load(&mut core).unwrap();
    assert_eq!(entries(&core, &d).iter().filter(|e| e.kind == "release" || e.kind == "note").count(), 2, "once");
    // And `serve` makes the partition visible before the tracker loads.
    let main = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/main.rs")).unwrap();
    let (boot, load) = (main.find("worker::boot_into(&mut core").expect("serve boots into the hub"), main.find("agents::load(&mut core)").unwrap());
    assert!(boot < load, "the partition is the hub's before agents::load");
}

/// N1, N3 (S9): drain is per link. The Studio's Drain says only its own
/// attempts are active, and refuses only its own offers; this hub's own
/// drain refuses only its own.
#[tokio::test]
async fn r2_n1_n3_a_drain_is_its_own_links() {
    let (_d, w) = worker("r2-drain", u32::MAX);
    let (studio, laptop) = (ControlId(random_id()), ControlId(random_id()));
    w.set_own_control(laptop).unwrap();
    pin(&w, studio, "https://studio.example.ts.net:7500", None);
    let mine = attempt();
    w.tx(|t| t.put_launch(laptop, mine, crate::execution::ids::BindingId(random_id()), 1, 1, crate::execution::ids::CorrelationId(random_id()), None)).unwrap();
    let drain = |seq| WireCommand {
        cmd_seq: seq,
        command: CommandId(random_id()),
        lane: Lane::Control,
        attempt: None,
        expected_revision: None,
        body: Command::Drain(Drain { reason: "r2".into() }),
    };
    w.apply(studio, &drain(1)).await.unwrap();
    let ev: Vec<Value> = w.journal(|j| j.unacked(studio)).unwrap().iter().map(|e| serde_json::from_str(&e.bytes).unwrap()).collect();
    let drained = ev.iter().find(|e| e["type"] == "drained").expect("a Drained event");
    assert!(drained["active"].as_array().is_none_or(|a| a.is_empty()), "the Studio's Drained lists the laptop's own attempt: {drained}");
    // The laptop's own offers still go; the Studio's are declined.
    let (_, o) = offer(1, attempt(), "folder:x:/l");
    w.apply(laptop, &o).await.unwrap();
    let (_, o) = offer(2, attempt(), "folder:x:/s");
    w.apply(studio, &o).await.unwrap();
    assert!(said(&w, laptop).iter().any(|(_, t, _)| t == "reserved"));
    assert!(said(&w, studio).iter().any(|(_, t, r)| t == "declined" && r.as_deref() == Some("declined")));
    // This hub's own drain: its offers declined, the Studio's (undrained) taken.
    w.apply(studio, &WireCommand { cmd_seq: 3, command: CommandId(random_id()), lane: Lane::Control, attempt: None, expected_revision: None, body: Command::Undrain })
        .await
        .unwrap();
    w.apply(laptop, &drain(2)).await.unwrap();
    let (a1, a2) = (attempt(), attempt());
    let (_, o) = offer(3, a1, "folder:x:/l2");
    w.apply(laptop, &o).await.unwrap();
    let (_, o) = offer(4, a2, "folder:x:/s2");
    w.apply(studio, &o).await.unwrap();
    assert!(said(&w, laptop).iter().any(|(st, t, _)| *st == format!("attempt:{a1}") && t == "declined"), "{:?}", said(&w, laptop));
    assert!(said(&w, studio).iter().any(|(st, t, _)| *st == format!("attempt:{a2}") && t == "reserved"), "the laptop's drain refused the Studio's offer: {:?}", said(&w, studio));
}

/// N2: an Inspect of the whole inventory reconciles its own control plane's
/// launches only.
#[tokio::test]
async fn r2_n2_an_inspect_of_everything_is_its_own_control_planes() {
    let (_d, w) = worker("r2-inspect", u32::MAX);
    let (studio, laptop) = (ControlId(random_id()), ControlId(random_id()));
    w.set_own_control(laptop).unwrap();
    for c in [studio, laptop] {
        w.tx(|t| t.put_launch(c, attempt(), crate::execution::ids::BindingId(random_id()), 1, 1, crate::execution::ids::CorrelationId(random_id()), None)).unwrap();
    }
    let swept = w.sweep_for(Some(studio), recover::Pass::One).await;
    assert_eq!(swept.len(), 1);
    assert!(swept.iter().all(|(c, ..)| *c == studio));
    assert_eq!(w.sweep(recover::Pass::One).await.len(), 2, "a sweep of its own covers both");
}

/// S3: a control plane is remote by not being this hub's own, pinned or
/// not. Leaving a revoked Studio while its runs are live here is refused,
/// saying how to end them (the safer choice: nothing ends by assumption,
/// and no running agent changes hands); its panes stay out of the legacy
/// hub meanwhile. Once they've ended, it's left, and anything still held
/// for it is still its, never the tracker's.
#[test]
fn r2_s3_a_revoked_studio_is_left_only_once_its_runs_end() {
    let (_d, w) = worker("r2-leave", u32::MAX);
    let (studio, laptop) = (ControlId(random_id()), ControlId(random_id()));
    w.set_own_control(laptop).unwrap();
    pin(&w, studio, "https://studio.example.ts.net:7500", Some("revoked: e2e"));
    let block = "block:studio-left";
    let a = attempt();
    let binding = crate::execution::ids::BindingId(random_id());
    w.tx(|t| {
        t.put_launch(studio, a, binding, 1, 1, crate::execution::ids::CorrelationId(random_id()), None)?;
        t.set_create(binding, 1, &crate::execution::journal::CreateOutcome::Created { session: "s1".into(), window: None, block: block.into() })
    })
    .unwrap();
    w.refresh_partition(&w.read(open_launches).unwrap());
    assert!(w.partition.remote(block).is_some(), "held for the Studio");
    let e = w.leave_with(Some(studio), false).unwrap_err().to_string();
    assert!(e.contains("still running here") && e.contains("quit their agents or close their panes"), "{e}");
    let mut core = crate::hub::test_core();
    core.runs.worker = Some(w.clone());
    let fg = json!({ "foreground": { "name": "claude", "cwd": "/w" } });
    core.mirror.apply_pane_status("s1", block, vec![crate::mirror::Record { state: "working".into(), app: Some("claude-code".into()), ..Default::default() }], Some(&fg), None);
    crate::agents::reconcile(&mut core, [block.to_string()]);
    assert!(!core.agents.by_block.contains_key(block), "the Studio's running agent became the tracker's");
    // Its run ends (the agent quit): then it's left.
    w.tx(|t| t.void_launch(binding, 1, crate::execution::codes::ReasonCode::WrapperGone).map(|_| ())).unwrap();
    w.leave_with(Some(studio), false).expect("left once nothing of it runs here");
    assert!(w.pins().unwrap().is_empty());
    assert!(w.is_remote(studio), "still another control plane's, pinned or not");
    // A launch of it still open with no pin (as a leave before this round
    // left one): its pane is still its, never the tracker's.
    let (b2, block2) = (crate::execution::ids::BindingId(random_id()), "block:studio-left-2");
    w.tx(|t| {
        t.put_launch(studio, attempt(), b2, 1, 1, crate::execution::ids::CorrelationId(random_id()), None)?;
        t.set_create(b2, 1, &crate::execution::journal::CreateOutcome::Created { session: "s1".into(), window: None, block: block2.into() })
    })
    .unwrap();
    w.refresh_partition(&w.read(open_launches).unwrap());
    core.mirror.apply_pane_status("s1", block2, vec![crate::mirror::Record { state: "working".into(), app: Some("claude-code".into()), ..Default::default() }], Some(&fg), None);
    crate::agents::reconcile(&mut core, [block2.to_string()]);
    assert!(w.partition.remote(block2).is_some(), "held as the Studio's with no pin");
    assert!(!core.agents.by_block.contains_key(block2), "after the leave, a pane held for it became the tracker's");
}

/// N4: a sweep's snapshot of the open launches never holds a block again
/// that an end let go of after the snapshot was read.
#[tokio::test]
async fn r2_n4_a_stale_snapshot_never_holds_a_block_again() {
    let (_d, w) = worker("r2-stale", u32::MAX);
    let laptop = ControlId(random_id());
    w.set_own_control(laptop).unwrap();
    let a = attempt();
    let (_, o) = offer(1, a, "folder:x:/n4");
    w.apply(laptop, &o).await.unwrap();
    let binding = crate::execution::ids::BindingId(random_id());
    let block = "block:n4";
    w.tx(|t| {
        t.put_launch(laptop, a, binding, 1, 1, crate::execution::ids::CorrelationId(random_id()), None)?;
        t.set_create(binding, 1, &crate::execution::journal::CreateOutcome::Created { session: "s1".into(), window: None, block: block.into() })
    })
    .unwrap();
    let snapshot = w.read(open_launches).unwrap();
    w.refresh_partition(&snapshot);
    assert!(w.partition.contains(block));
    // Its end, as `end_launch` or `Settle` makes it.
    w.tx(|t| {
        let r = t.reservation_of(laptop, a)?.unwrap();
        t.set_reservation(r.offer, ReservationState::Released)
    })
    .unwrap();
    w.release_block(laptop, block);
    w.refresh_partition(&snapshot);
    assert!(!w.partition.contains(block), "the stale snapshot held it again");
}

/// S2 (B6 on the Studio): a remote binding's pane is never the Studio's
/// tracker's, even when the Studio sees it (it follows that Rex as a basic
/// host before the skip, or after a revoke). The reviewer's probe.
#[tokio::test]
async fn r2_s2_the_studio_never_tracks_a_remote_bindings_pane() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = TwoHubs::new("r2-adopt", json!({})).await;
    let (a, b) = (&h.a, &h.b);
    let work = b.s.work.to_string_lossy().into_owned();
    let (status, v) = b.s.post_start(json!({ "app": "claude", "cwd": work, "prompt": "Probe" }), None).await;
    assert_eq!(status, 200, "{v}");
    let block = v["block"].as_str().unwrap().to_string();
    {
        let mut core = a.shared.lock();
        let fg = json!({ "foreground": { "name": "claude", "cwd": work } });
        let recs = vec![crate::mirror::Record { state: "working".into(), app: Some("claude-code".into()), ..Default::default() }];
        core.mirror.apply_pane_status("session:b", &block, recs, Some(&fg), None);
        crate::agents::reconcile(&mut core, [block.clone()]);
        assert!(!core.agents.by_block.contains_key(&block), "A's tracker adopted its own remote binding's pane on B's Rex (B6)");
        let v = crate::agents::hook(&mut core, "SessionStart", "claude-code", &block, &json!({ "session_id": "s-x" })).unwrap();
        assert!(v["docket"].is_string() && !core.agents.by_block.contains_key(&block), "nor through a hook: {v}");
    }
    // S2's revoke window: a revoked worker's Rex stays its while an attempt
    // it ran hasn't ended, then it's a basic host again.
    let run = run_id_of(&v);
    let instances = || crate::runtime::rex::enrolled_instances(a.shared.lock().store.conn());
    assert!(instances().contains("host-here"));
    a.command(h.pin.worker, "revoke", "r2").unwrap();
    h.until_a_phase(run, AttemptPhase::Unknown).await;
    assert!(instances().contains("host-here"), "revoked with its attempt live: still its");
    assert!(crate::runtime::rex::enrolled_worker(a.shared.lock().store.conn(), "host-here").is_some());
    let shown: Value = a_call(&h, "GET", &format!("/api/v1/runs/{}", run.hex()), None).await.1;
    let (status, v) = a_call(
        &h,
        "POST",
        &format!("/api/v1/runs/{}/commands", run.hex()),
        Some(json!({ "action": "mark_lost", "reason": "r2", "command_id": cs::new_id().hex(), "expected_revision": shown["revision"] })),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    assert!(!instances().contains("host-here"), "its attempts ended: a basic host again");
}

fn run_id_of(v: &Value) -> crate::execution::ids::RunId {
    crate::execution::ids::RunId::parse(v["run"].as_str().unwrap()).unwrap()
}

/// One call to A's own router, as the owner.
async fn a_call(h: &TwoHubs, method: &str, uri: &str, body: Option<Value>) -> (u16, Value) {
    use tower::ServiceExt;
    let req = axum::http::Request::builder().method(method).uri(uri).header("host", "127.0.0.1:7500").header("x-wheelhouse", "1").header("content-type", "application/json");
    let body = body.map_or_else(axum::body::Body::empty, |b| axum::body::Body::from(b.to_string()));
    let res = crate::server::router(h.a.shared.clone()).oneshot(req.body(body).unwrap()).await.unwrap();
    let status = res.status().as_u16();
    (status, serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 4 << 20).await.unwrap()).unwrap_or(Value::Null))
}

/// N6: a request sent to the Studio is never a run here, even once the
/// Studio can't be reached through this Mac's pin (revoked): the same
/// request ID again is `outcome_unknown`, by both routes.
#[tokio::test]
async fn r2_n6_a_request_sent_to_the_studio_is_never_a_run_here() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = TwoHubs::new("r2-fwd", json!({})).await;
    let b = &h.b;
    let work = b.s.work.to_string_lossy().into_owned();
    let request = cs::new_id().hex();
    let (status, v) = b.s.post_start(json!({ "app": "claude", "cwd": work, "prompt": "Once" }), Some(&request)).await;
    assert_eq!(status, 200, "{v}");
    h.a.command(h.pin.worker, "revoke", "r2").unwrap();
    b.s.until("B's pin stops", || b.s.w.pins().unwrap().iter().all(|p| p.stopped.is_some())).await;
    let dockets = b.dockets();
    let (status, again) = b.s.post_start(json!({ "app": "claude", "cwd": work, "prompt": "Once" }), Some(&request)).await;
    assert_eq!((status, again["code"].as_str()), (502, Some("outcome_unknown")), "{again}");
    let body = json!({ "v": 1, "request_id": request, "spec": {
        "v": 1, "target": { "kind": "new_docket" }, "role": { "kind": "agent" }, "agent": { "app": "claude-code" },
        "workspace": { "kind": "folder", "path": work }, "placement": { "mode": "this_device" } } });
    let (status, v) = b.call("POST", "/api/v1/runs", Some(body)).await;
    assert_eq!((status, v["error"]["code"].as_str()), (502, Some("outcome_unknown")), "{v}");
    assert_eq!((b.dockets(), b.runs()), (dockets, 0), "never a run here");
    // A new request ID, with the Studio not reached: this hub's own, as before M2-B.
    let (status, v) = b.s.post_start(json!({ "app": "claude", "cwd": work, "prompt": "New" }), None).await;
    assert_eq!(status, 200, "{v}");
    assert!(v["docket"].as_str().unwrap().starts_with("D-"), "{v}");
}

/// The lead's decision on Open 5: a new docket made on the laptop is the
/// Studio's (`S-`), as a start's is, and a note on it goes there too; the
/// Studio not reached, it's refused, saying so, and nothing is made.
#[tokio::test]
async fn r2_open5_a_new_docket_is_the_studios() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = TwoHubs::new("r2-new", json!({})).await;
    let (a, b) = (&h.a, &h.b);
    let before = b.dockets();
    let (status, v) = b.call("POST", "/api/dockets", Some(json!({ "title": "Release notes" }))).await;
    assert_eq!(status, 200, "{v}");
    let d = v["docket"].as_str().unwrap().to_string();
    assert!(d.starts_with("S-"), "{v}");
    assert_eq!(v["control"].as_str(), Some(h.pin.name().as_str()));
    assert_eq!(b.dockets(), before, "nothing made here");
    assert!(a.shared.lock().store.state(&d).unwrap().is_some(), "made on the Studio");
    let (status, v) = b.call("POST", &format!("/api/dockets/{d}/note"), Some(json!({ "body": "Cover the API" }))).await;
    assert_eq!(status, 200, "{v}");
    assert!(entries(&a.shared.lock(), &d).iter().any(|e| e.kind == "note" && e.body.as_deref() == Some("Cover the API")));
    h.close_lid();
    let (status, v) = b.call("POST", "/api/dockets", Some(json!({ "title": "While away" }))).await;
    assert!(matches!((status, v["code"].as_str()), (503, Some("unavailable")) | (502, Some("outcome_unknown"))), "{status} {v}");
    assert_eq!(b.dockets(), before, "nothing made here while the Studio is away");
    h.open_lid();
}

// ---- against a stand-in Studio --------------------------------------------------------------

/// A stand-in Studio's owner API: fixed answers, and the requests it took.
struct Stub {
    url: String,
    hits: Arc<std::sync::Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Stub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn stub(prefix: &'static str) -> Stub {
    use axum::routing::{get, post};
    let hits: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let (h1, h2, h3, h4) = (hits.clone(), hits.clone(), hits.clone(), hits.clone());
    let app = axum::Router::new()
        .route("/api/fleet", get(move || async move { axum::Json(json!({ "node": "studio", "prefix": prefix })) }))
        .route(
            "/api/v1/runs/{run}",
            get(move |axum::extract::Path(run): axum::extract::Path<String>| async move {
                h1.lock().unwrap().push(format!("GET {run}"));
                axum::Json(json!({ "run": "feedfacefeedfacefeedfacefeedface", "alias": run, "status": "running" }))
            }),
        )
        // What `tailscale serve` answers when the Studio's hub isn't there.
        .route(
            "/api/v1/runs",
            post(move || async move {
                h2.lock().unwrap().push("POST runs".into());
                (axum::http::StatusCode::BAD_GATEWAY, "Bad Gateway")
            }),
        )
        .route(
            "/api/dockets",
            post(move || async move {
                h3.lock().unwrap().push("POST dockets".into());
                (axum::http::StatusCode::BAD_GATEWAY, "Bad Gateway")
            }),
        )
        .route(
            "/worker/v1/enroll",
            post(move || async move {
                h4.lock().unwrap().push("POST enroll".into());
                axum::http::StatusCode::FORBIDDEN
            }),
        );
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Stub { url, hits, task }
}

/// A laptop (B alone) whose worker is pinned to the stand-in Studio, with
/// `execution.control` naming it.
async fn laptop_on(tag: &str, s: &Stub) -> (crate::hub::TestDir, crate::settings::EnvGuard, crate::control::dispatch::tests::Scratch) {
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-m2b-{tag}-{}", cs::new_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let settings = dir.0.join("settings.json");
    std::fs::write(&settings, json!({ "execution": { "control": s.url } }).to_string()).unwrap();
    let guard = crate::settings::EnvGuard::set(&[("WH_SETTINGS", Some(&settings))]);
    let sc = crate::control::dispatch::tests::Scratch::new(tag, json!({})).await;
    pin(&sc.w, ControlId(random_id()), &s.url, None);
    (dir, guard, sc)
}

async fn call(sc: &crate::control::dispatch::tests::Scratch, method: &str, uri: &str, body: Option<Value>) -> (u16, Value) {
    use tower::ServiceExt;
    let req = axum::http::Request::builder().method(method).uri(uri).header("host", "127.0.0.1:7500").header("x-wheelhouse", "1").header("content-type", "application/json");
    let body = body.map_or_else(axum::body::Body::empty, |b| axum::body::Body::from(b.to_string()));
    let res = crate::server::router(sc.shared.clone()).oneshot(req.body(body).unwrap()).await.unwrap();
    let status = res.status().as_u16();
    (status, serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 4 << 20).await.unwrap()).unwrap_or(Value::Null))
}

/// N6: an alias both hubs gave (a docket whose pen moved between them) is
/// asked about, never guessed: `wh run show` and a command by it are
/// refused, naming both runs; by its ID, it's this hub's.
#[tokio::test]
async fn r2_n6_an_alias_both_hubs_gave_is_asked_about() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let s = stub("S").await;
    let (_d, _g, sc) = laptop_on("r2-alias", &s).await;
    let d = sc.shared.lock().open(&crate::hub::Who::Hub, "Shared work", json!({ "protocol": "agent" })).unwrap();
    let work = sc.work.to_string_lossy().into_owned();
    let (status, v) = sc.post_start(json!({ "app": "claude", "cwd": work, "prompt": "Here", "docket": d }), None).await;
    assert_eq!(status, 200, "{v}");
    let alias = format!("{d}/r1");
    let (status, v) = call(&sc, "GET", &format!("/api/v1/runs/{}", crate::enc(&alias)), None).await;
    assert_eq!((status, v["error"]["code"].as_str()), (400, Some("malformed")), "{v}");
    let msg = v["error"]["message"].as_str().unwrap();
    assert!(msg.contains("names two runs") && msg.contains("feedface"), "{msg}");
    let cmd = json!({ "action": "cancel", "command_id": cs::new_id().hex(), "expected_revision": 1 });
    let (status, v) = call(&sc, "POST", &format!("/api/v1/runs/{}/commands", crate::enc(&alias)), Some(cmd)).await;
    assert_eq!((status, v["error"]["code"].as_str()), (400, Some("malformed")), "{v}");
    let (status, v) = call(&sc, "GET", &format!("/api/v1/runs/{}", run_id_of_alias(&sc, &d)), None).await;
    assert_eq!((status, v["docket"].as_str()), (200, Some(d.as_str())), "by its ID it's this hub's");
}

fn run_id_of_alias(sc: &crate::control::dispatch::tests::Scratch, docket: &str) -> String {
    sc.shared.lock().store.conn().query_row("SELECT run_id FROM exec_runs WHERE docket = ?1", [docket], |r| r.get::<_, String>(0)).unwrap()
}

/// N7: a bare 502 from the Studio's gateway (its hub isn't there) means
/// nothing reached Wheelhouse: `unavailable`, and nothing made here, for a
/// start, a run request and a new docket.
#[tokio::test]
async fn r2_n7_a_gateways_bare_502_is_the_studio_not_reached() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let s = stub("S").await;
    let (_d, _g, sc) = laptop_on("r2-502", &s).await;
    let work = sc.work.to_string_lossy().into_owned();
    let (status, v) = sc.post_start(json!({ "app": "claude", "cwd": work, "prompt": "Gateway" }), None).await;
    assert_eq!((status, v["code"].as_str()), (400, Some("unavailable")), "{v}");
    let body = json!({ "v": 1, "request_id": cs::new_id().hex(), "spec": {
        "v": 1, "target": { "kind": "new_docket" }, "role": { "kind": "agent" }, "agent": { "app": "claude-code" },
        "workspace": { "kind": "folder", "path": work }, "placement": { "mode": "this_device" } } });
    let (status, v) = call(&sc, "POST", "/api/v1/runs", Some(body)).await;
    assert_eq!((status, v["error"]["code"].as_str()), (503, Some("unavailable")), "{v}");
    let (status, v) = call(&sc, "POST", "/api/dockets", Some(json!({ "title": "x" }))).await;
    assert_eq!((status, v["code"].as_str()), (503, Some("unavailable")), "{v}");
    let made = sc.shared.lock().store.states().unwrap().len();
    assert_eq!(made, 0, "nothing made here");
    assert_eq!(s.hits.lock().unwrap().len(), 3);
}

/// N6: enrolling with a control plane whose dockets have this hub's prefix
/// is refused before the code is sent (so it isn't spent).
#[tokio::test]
async fn r2_n6_the_same_docket_prefix_is_refused_before_the_code_is_sent() {
    let s = stub("D").await;
    let (_d, w) = worker("r2-prefix", u32::MAX);
    let own = crate::worker::remote::Own { control: None, fingerprint: None, prefix: Some("D".into()) };
    let code = format!("whinv1_{}.{}", "A".repeat(43), "0".repeat(32));
    let e = w.enroll(&s.url, &code, Some("mbp"), Some(&own)).await.unwrap_err().to_string();
    assert!(e.contains("names its dockets D-") && e.contains("Nothing was sent"), "{e}");
    assert!(s.hits.lock().unwrap().is_empty(), "the enroll was sent: {:?}", s.hits.lock().unwrap());
    // Another prefix: the enroll goes (and the stand-in refuses the code).
    let own = crate::worker::remote::Own { prefix: Some("M".into()), ..own };
    let e = w.enroll(&s.url, &code, Some("mbp"), Some(&own)).await.unwrap_err().to_string();
    assert!(e.contains("refused the code"), "{e}");
    assert_eq!(*s.hits.lock().unwrap(), ["POST enroll"]);
}

/// N8: a value that isn't a control plane's address is refused in
/// Settings, saying what one looks like.
#[test]
fn r2_n8_execution_control_says_what_it_takes() {
    let e = crate::settings::registry::validate_patch(json!({ "execution": { "control": "studio:7500" } }).as_object().unwrap()).err().unwrap().to_string();
    assert!(e.contains("an https:// URL with a host and no path"), "{e}");
    assert!(crate::settings::registry::validate_patch(json!({ "execution": { "control": "https://studio.example.ts.net:7500/" } }).as_object().unwrap()).is_ok());
}
