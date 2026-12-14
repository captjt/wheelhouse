//! M3's owner routes (§23.1, §23.2, §28.4): workers in full from
//! `control::views`, the same objects the feed serves; a run's
//! allocations; the list's project, worker and queued filters; a worker
//! command's answer; a mark-lost on a revoked worker letting go at once
//! (M3r1-S7).

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::control::accept;
use crate::control::admit::tests::{core, running, spec_a, submission, worker};
use crate::control::store as cs;
use crate::execution::ids::{AttemptRef, RunId, WorkerId};
use crate::hub::Shared;

async fn call(shared: &Shared, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "127.0.0.1:7500")
        .header("x-wheelhouse", "1")
        .header("content-type", "application/json")
        .body(if body.is_null() { Body::empty() } else { Body::from(body.to_string()) })
        .unwrap();
    let res = crate::server::router(shared.clone()).oneshot(req).await.unwrap();
    let st = res.status();
    let b = axum::body::to_bytes(res.into_body(), 1 << 22).await.unwrap();
    (st, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

async fn get(shared: &Shared, uri: &str) -> (StatusCode, Value) {
    call(shared, "GET", uri, Value::Null).await
}

/// §23.2's `WorkerView`, every field present.
const WORKER_FIELDS: [&str; 18] = [
    "worker", "label", "kind", "state", "enrollment", "revision", "observation", "capacity", "charged", "slots", "capabilities", "grant", "pools", "runtimes", "link", "attempts",
    "quarantine_reason", "last_seen_at",
];

/// §23.2: `GET /api/v1/workers` and `…/{worker}` serve the complete
/// `WorkerView`, every field present (null when unknown), built by
/// `control::views` as the feed's worker object is: the two are the same.
/// One worker adds `live`, its attempts as `wh run show` shows them.
#[tokio::test]
async fn workers_are_served_in_full_as_the_feed_serves_them() {
    let mut c = core();
    let (acc, me, _) = running(&mut c, "d799ea38df6c4621924c0e6580551bf0", "block:91");
    let shared = Shared::new(c);
    let (st, v) = get(&shared, "/api/v1/workers").await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let ws = v["workers"].as_array().unwrap();
    assert_eq!(ws.len(), 1);
    let w = &ws[0];
    let mut keys: Vec<&str> = w.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort();
    let mut want = WORKER_FIELDS.to_vec();
    want.sort();
    assert_eq!(keys, want, "{w}");
    assert_eq!((w["kind"].as_str(), w["label"].as_str(), w["charged"].as_u64()), (Some("embedded"), Some("mbp"), Some(1)));
    assert_eq!((&w["slots"], &w["capacity"], &w["link"]), (&Value::Null, &Value::Null, &Value::Null), "unlimited; no report or link this boot");
    assert_eq!(w["observation"]["quality"], "current", "the hub's own worker");
    assert_eq!(
        w["attempts"],
        json!([{ "attempt": { "run": me.run.hex(), "n": 1 }, "alias": format!("{}.1", acc.alias), "phase": "running",
                 "observation": w["attempts"][0]["observation"], "held": false }])
    );

    // The feed's object for the same worker is the same.
    let (st, snap) = get(&shared, "/api/v1/snapshot").await;
    assert_eq!(st, StatusCode::OK, "{snap}");
    let fed = snap["items"].as_array().unwrap().iter().find(|i| i["object"]["worker"] == worker().hex()).unwrap_or_else(|| panic!("the worker in {snap}"));
    assert_eq!(&fed["object"], w);

    for name in ["mbp", &worker().hex()] {
        let (st, one) = get(&shared, &format!("/api/v1/workers/{name}")).await;
        assert_eq!(st, StatusCode::OK, "{one}");
        assert_eq!(one["live"][0]["alias"], format!("{}.1", acc.alias));
        let mut one = one.clone();
        one.as_object_mut().unwrap().remove("live");
        assert_eq!(&one, w);
    }
    let (st, v) = get(&shared, "/api/v1/workers/studio").await;
    assert_eq!((st.as_u16(), v["error"]["code"].as_str()), (404, Some("not_found")));
}

/// §23.1: `GET /api/v1/runs/{run}` adds the run's `placement` (`Explanation`)
/// and `allocations`, what each attempt holds; a command's 200 carries the
/// run object as before.
#[tokio::test]
async fn a_run_shows_its_allocations() {
    let mut c = core();
    let (acc, me, _) = running(&mut c, "d799ea38df6c4621924c0e6580551bf0", "block:91");
    let shared = Shared::new(c);
    let (st, v) = get(&shared, &format!("/api/v1/runs/{}", crate::enc(&acc.alias))).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["allocations"], json!([{ "attempt": { "run": me.run.hex(), "n": 1 }, "class": cs::slot_class(worker()), "amount": 1, "state": "claimed" }]));
    assert_eq!(v["placement"]["run"].as_str(), Some(me.run.hex().as_str()), "{v}");
    assert_eq!(v["placement"]["stage"].as_str(), Some("placed"), "{v}");
    assert_eq!(v["permitted"], json!(["cancel"]));
    assert_eq!((v["project"].as_str(), v["priority"].as_str()), (Some("folder:/Users/you/git/api"), Some("interactive")), "RunState's M3 fields");
}

/// §23.1, §24.1, §28.4: `control::placement::routes()` is mounted in
/// `server::router`, and `GET /api/v1/runs/{run}` carries the same live
/// `Explanation` as `GET /api/v1/runs/{run}/placement`.
#[tokio::test]
async fn placement_routes_are_mounted_and_match_the_runs_placement_field() {
    let mut c = core();
    c.clock = std::sync::Arc::new(crate::clock::FakeClock::at("2026-12-13T10:00:00.000Z"));
    let queued = accept::submit_in(&mut c, &submission(spec_a(), "d799ea38df6c4621924c0e6580551bf0")).unwrap();
    let shared = Shared::new(c);

    // GET /api/v1/runs/{run} carries the live placement explanation.
    let (st, shown) = get(&shared, &format!("/api/v1/runs/{}", queued.run.short())).await;
    assert_eq!(st, StatusCode::OK, "{shown}");
    let (st, why) = get(&shared, &format!("/api/v1/runs/{}/placement", crate::enc(&queued.alias))).await;
    assert_eq!(st, StatusCode::OK, "{why}");
    assert_eq!(shown["placement"], why);
    assert_eq!(why["run"].as_str(), Some(queued.run.hex().as_str()));
    assert_eq!(why["candidates"][0]["label"].as_str(), Some("mbp"));
    assert_eq!(why["candidates"][0]["eligible"], json!(true));

    // POST /api/v1/placement/preview answers an Explanation and accepts nothing.
    let before: i64 = shared.lock().store.conn().query_row("SELECT COUNT(*) FROM exec_runs", [], |r| r.get(0)).unwrap();
    let preview_body = json!({
        "spec": {
            "v": 1,
            "target": { "kind": "new_docket" },
            "role": { "kind": "agent" },
            "agent": { "app": "claude-code" },
            "workspace": { "kind": "folder", "path": "/Users/you/git/api" },
            "placement": { "mode": "pin", "worker": worker() }
        }
    });
    let (st, prev) = call(&shared, "POST", "/api/v1/placement/preview", preview_body).await;
    assert_eq!(st, StatusCode::OK, "{prev}");
    assert!(prev.get("run").is_none(), "a preview names no run: {prev}");
    assert!(prev["text"].as_str().unwrap_or("").starts_with("Would start on mbp"), "{prev}");
    let after: i64 = shared.lock().store.conn().query_row("SELECT COUNT(*) FROM exec_runs", [], |r| r.get(0)).unwrap();
    assert_eq!(after, before, "preview accepts nothing");

    // GET /api/v1/placement/targets?docket=... answers PlacementTargets.
    let (st, t) = get(&shared, &format!("/api/v1/placement/targets?docket={}", queued.docket)).await;
    assert_eq!(st, StatusCode::OK, "{t}");
    assert_eq!(t["targets"][0]["kind"].as_str(), Some("auto"), "{t}");
    assert_eq!(t["targets"][1]["kind"].as_str(), Some("worker"), "{t}");
    assert_eq!(t["targets"][1]["label"].as_str(), Some("This Mac"), "{t}");
    assert_eq!(t["default"], json!({ "kind": "worker", "worker": worker().hex() }), "{t}");
}

/// §23.1's `wh run ls --project P --worker W --status queued`: the list
/// filters by the project key (`owner/name` for a repo's), by the worker
/// its current attempt is on (ID or label), and to the queued runs.
#[tokio::test]
async fn the_list_filters_by_project_worker_and_queued() {
    let mut c = core();
    let (on, _, _) = running(&mut c, "d799ea38df6c4621924c0e6580551bf0", "block:91");
    let mut web = spec_a();
    web.workspace = crate::execution::spec::WorkspaceSpec::Folder { path: "/Users/you/git/web".into() };
    let queued = accept::submit_in(&mut c, &submission(web, "a2000000000000000000000000000000")).unwrap();
    let shared = Shared::new(c);
    let runs = |v: &Value| v["runs"].as_array().unwrap().iter().map(|r| r["alias"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    let (on, queued) = (on.alias.clone(), queued.alias.clone());
    let (_, all) = get(&shared, "/api/v1/runs").await;
    assert_eq!(runs(&all), [queued.clone(), on.clone()]);
    let (_, v) = get(&shared, "/api/v1/runs?status=queued").await;
    assert_eq!(runs(&v), std::slice::from_ref(&queued));
    let (_, v) = get(&shared, "/api/v1/runs?project=folder:/Users/you/git/api").await;
    assert_eq!(runs(&v), std::slice::from_ref(&on));
    for w in ["mbp", &worker().hex()] {
        let (_, v) = get(&shared, &format!("/api/v1/runs?worker={w}")).await;
        assert_eq!(runs(&v), std::slice::from_ref(&on), "{w}");
    }
    let (st, v) = get(&shared, "/api/v1/runs?worker=studio").await;
    assert_eq!((st.as_u16(), v["error"]["code"].as_str()), (404, Some("not_found")));
    let (st, v) = get(&shared, "/api/v1/runs?project=acme/api").await;
    assert_eq!((st.as_u16(), runs(&v).len()), (200, 0), "repo:acme/api has none");
    let (st, _) = get(&shared, "/api/v1/runs?status=waiting").await;
    assert_eq!(st.as_u16(), 400);
}

/// §28.4: a worker command answers the worker's full view, as the GET does.
#[tokio::test]
async fn a_worker_command_answers_its_full_view() {
    let shared = crate::control::worker_api::tests::hub();
    let mbp = crate::control::worker_api::tests::Caller::new(&shared, "mbp", crate::control::worker_api::tests::laptop_key());
    let body = json!({ "command_id": cs::new_id(), "action": "drain", "expected_enrollment": 1, "reason": "lid closed" });
    let (st, v) = call(&shared, "POST", &format!("/api/v1/workers/{}/commands", mbp.worker.hex()), body).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let (_, now) = get(&shared, "/api/v1/workers/mbp").await;
    assert_eq!(v["state"], "draining");
    for k in WORKER_FIELDS {
        assert!(v.get(k).is_some(), "{k} in {v}");
    }
    assert_eq!((&v["revision"], &v["grant"]), (&now["revision"], &now["grant"]));
}

/// A remote attempt on `w`, running, charged a slot and a permit.
fn remote_running(shared: &Shared, w: WorkerId) -> AttemptRef {
    let run = RunId(cs::new_id());
    let mut spec = spec_a();
    spec.placement = crate::execution::spec::Placement::Pin { worker: w, requires: Default::default() };
    let bytes = serde_json::to_string(&spec).unwrap();
    let d = crate::execution::ids::Digest::of(bytes.as_bytes());
    let at = "2026-12-13T10:00:00.000Z";
    let a = AttemptRef { run, n: 1 };
    shared
        .lock()
        .store
        .write(|tx| {
            let c = tx.conn();
            let n = cs::NewRun {
                run_id: run,
                docket: "D-7",
                spec: &spec,
                spec_bytes: &bytes,
                spec_digest: &d,
                policy: "{}",
                principal: "owner",
                origin: "api",
                made_docket: false,
                parent_run: None,
                at,
                project: None,
                origin_worker: None,
            };
            cs::insert_run(c, &n)?;
            cs::insert_attempt(
                c,
                &cs::NewAttempt {
                    run_id: run,
                    n: 1,
                    worker_id: w,
                    kind: crate::execution::transition::AttemptKind::Remote,
                    phase: crate::execution::state::AttemptPhase::Running,
                    offer_id: Some(crate::execution::ids::OfferId(cs::new_id())),
                    workspace_key: Some("folder:/Users/you/git/api"),
                    placement: None,
                    at,
                },
            )?;
            c.execute("UPDATE exec_runs SET status = 'running', current_n = 1 WHERE run_id = ?1", [run.hex()])?;
            cs::allocate(c, a, &cs::slot_class(w), 1, "claimed", at)?;
            cs::allocate(c, a, &cs::permit_class("claude"), 1, "claimed", at)?;
            Ok(())
        })
        .unwrap();
    a
}

/// M3r1-S7 (§18.7, §23.5): revoking a worker leaves its running attempt
/// Unknown (A22); `wh run mark-lost` then ends it lost and, the revoke
/// being isolation proof, lets go of its slot and permits at once: not
/// held. On a worker that isn't revoked, the same command keeps it held
/// (V8), as before.
#[tokio::test]
async fn a_mark_lost_on_a_revoked_worker_releases_at_once() {
    use crate::control::worker_api::tests::{Caller, hub, laptop_key};
    let shared = hub();
    let mbp = Caller::new(&shared, "mbp", laptop_key());
    let mini = Caller::new(&shared, "mini", crate::record::keys::Key::from_seed("worker", &[5u8; 32]).unwrap());
    let gone = remote_running(&shared, mbp.worker);
    let kept = remote_running(&shared, mini.worker);
    // mini's goes uncertain on its own: its Rex restarted (A23's way in).
    shared.lock().store.write(|tx| Ok(tx.conn().execute("UPDATE exec_attempts SET phase = 'unknown', prior_phase = 'running' WHERE run_id = ?1", [kept.run.hex()])?)).unwrap();
    let revoke = json!({ "command_id": cs::new_id(), "action": "revoke", "expected_enrollment": 1, "reason": "stolen" });
    let (st, v) = call(&shared, "POST", &format!("/api/v1/workers/{}/commands", mbp.worker.hex()), revoke).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let phase = |a: AttemptRef| cs::attempt(shared.lock().store.conn(), a).unwrap().unwrap();
    assert_eq!(phase(gone).phase, crate::execution::state::AttemptPhase::Unknown, "A22");
    let charged = |class: &str| cs::charged(shared.lock().store.conn(), class).unwrap();
    assert_eq!((charged(&cs::slot_class(mbp.worker)), charged(&cs::permit_class("claude"))), (1, 2), "Unknown stays charged (I07)");

    let at = "2026-12-14T08:00:00.000Z";
    shared.lock().clock = std::sync::Arc::new(crate::clock::FakeClock::at(at));
    let wake = shared.lock().runs.wake.clone();
    // Drain any stored permit from the revoke command above so we observe mark_lost's own wake.
    let _ = tokio::time::timeout(std::time::Duration::from_millis(1), wake.notified()).await;
    let notified = wake.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();

    let mark = |a: AttemptRef| {
        let rev = cs::run(shared.lock().store.conn(), a.run).unwrap().unwrap().revision;
        json!({ "command_id": cs::new_id(), "action": "mark_lost", "expected_revision": rev, "reason": "the laptop was stolen" })
    };
    let (st, v) = call(&shared, "POST", &format!("/api/v1/runs/{}/commands", gone.run.hex()), mark(gone)).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!((v["run"]["status"].as_str(), v["run"]["outcome"].as_str()), (Some("ended"), Some("lost")));
    let a = phase(gone);
    assert!(!a.held, "released at once: its worker is revoked");
    assert_eq!(a.updated_at, at, "release stamps Core.clock (review r1 Nit 6)");
    let rel_at: String = shared.lock().store.conn().query_row("SELECT updated_at FROM exec_allocations WHERE run_id = ?1 LIMIT 1", [gone.run.hex()], |r| r.get(0)).unwrap();
    assert_eq!(rel_at, at, "released allocation stamps Core.clock");
    assert!(tokio::time::timeout(std::time::Duration::from_millis(50), notified).await.is_ok(), "dispatcher woken when revoked mark_lost frees allocations");
    assert_eq!((charged(&cs::slot_class(mbp.worker)), charged(&cs::permit_class("claude"))), (0, 1), "its slot and its permit");

    let (st, v) = call(&shared, "POST", &format!("/api/v1/runs/{}/commands", kept.run.hex()), mark(kept)).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(phase(kept).held, "a worker not revoked: held until stop or absence proof");
    assert_eq!((charged(&cs::slot_class(mini.worker)), charged(&cs::permit_class("claude"))), (1, 1));
}
