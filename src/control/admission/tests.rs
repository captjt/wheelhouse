//! Run admission (§20, T08's admission part): `m3/admission.json`'s cases,
//! the 429 on both creation routes with `retry-after`, a burst under load,
//! and a replay that's never limited.

use std::sync::Arc;

use axum::body::Body;
use axum::http::Request;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::*;
use crate::clock::FakeClock;
use crate::control::accept;
use crate::control::admit::tests::{core, spec_a, submission};

fn fixture() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/execution/v1/m3/admission.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn case(name: &str) -> Value {
    fixture()["cases"].as_array().unwrap().iter().find(|c| c["name"] == name).unwrap().clone()
}

const OFF: AdmissionSetting = AdmissionSetting { submit_per_s: 0, submit_burst: 0, queued_max: 0, queued_per_project: 0 };

/// An `ApiError` as JSON, its correlation (random per error) as the fixture's.
fn as_fixture(e: &ApiError, correlation: &Value) -> Value {
    let mut v = serde_json::to_value(e).unwrap();
    v["correlation"] = correlation.clone();
    v
}

/// §20.1: a bucket starts full, gives one token per `1000 / per_s` ms up to
/// its burst, and says how long until the next one.
#[test]
fn a_bucket_refills_at_its_rate_up_to_its_burst() {
    let clock = Arc::new(FakeClock::at("2026-12-13T10:00:00.000Z"));
    let a = Admission::new(clock.clone());
    for _ in 0..3 {
        assert_eq!(a.take("owner", 20, 3), Ok(()));
    }
    assert_eq!(a.take("owner", 20, 3), Err(50), "20 a second: the next in 50 ms");
    clock.advance(30);
    assert_eq!(a.take("owner", 20, 3), Err(20));
    clock.advance(20);
    assert_eq!(a.take("owner", 20, 3), Ok(()));
    // Each principal its own; a long quiet spell refills only to the burst.
    assert_eq!(a.take("controller:review", 20, 3), Ok(()));
    clock.advance(3_600_000);
    for _ in 0..3 {
        assert_eq!(a.take("owner", 20, 3), Ok(()));
    }
    assert!(a.take("owner", 20, 3).is_err());
    // 0 turns it off.
    assert_eq!(a.take("owner", 0, 3), Ok(()));
    assert_eq!(a.take("owner", 20, 0), Ok(()));
}

/// `m3/admission.json`'s bucket, queue and project cases, each body
/// byte for byte but its correlation, and each `retry-after`.
#[test]
fn the_fixtures_429s_are_these() {
    let clock = Arc::new(FakeClock::at("2026-12-13T10:00:00.000Z"));
    let a = Admission::new(clock);
    let none = Counts { replay: false, queued: 0, in_project: 0 };

    // bucket: controller:review, no token, the next in 50 ms, 112 of jitter.
    let c = case("bucket");
    let l = AdmissionSetting { submit_per_s: 20, submit_burst: 1, ..OFF };
    assert_eq!(a.take("controller:review", 20, 1), Ok(()));
    let e = decide(&a, "controller:review", "repo:acme/api", &none, &l, |most| {
        assert_eq!(most, BUCKET_JITTER_MS);
        c["given"]["jitter_ms"].as_u64().unwrap()
    })
    .unwrap_err();
    let want = &c["response"]["body"]["error"];
    assert_eq!(as_fixture(&e, &want["correlation"]), *want);
    assert_eq!(e.code.status(), 429);
    assert_eq!(retry_after_secs(e.retry_after_ms.unwrap()).to_string(), c["response"]["headers"]["retry-after"].as_str().unwrap());

    // queue: 1000 waiting of 1000, 412 of jitter.
    let c = case("queue");
    let l = AdmissionSetting { queued_max: 1000, ..OFF };
    let n = Counts { replay: false, queued: 1000, in_project: 3 };
    let e = decide(&a, "owner", "repo:acme/api", &n, &l, |most| {
        assert_eq!(most, QUEUE_JITTER_MS);
        412
    })
    .unwrap_err();
    let want = &c["response"]["body"]["error"];
    assert_eq!(as_fixture(&e, &want["correlation"]), *want);
    assert_eq!(retry_after_secs(e.retry_after_ms.unwrap()).to_string(), c["response"]["headers"]["retry-after"].as_str().unwrap());

    // project: repo:acme/api at 200 of 200, in the legacy route's own shape.
    let c = case("project");
    let l = AdmissionSetting { queued_per_project: 200, ..OFF };
    let n = Counts { replay: false, queued: 250, in_project: 200 };
    let e = decide(&a, "owner", c["given"]["project"].as_str().unwrap(), &n, &l, |_| 88).unwrap_err();
    let ans = crate::start::Answer::pressure(e.clone());
    assert_eq!((ans.status, &ans.body), (429, &c["response"]["body"]));
    assert_eq!(retry_after_secs(e.retry_after_ms.unwrap()).to_string(), c["response"]["headers"]["retry-after"].as_str().unwrap());

    // A count refusal spends no token.
    let a = Admission::new(Arc::new(FakeClock::at("2026-12-13T10:00:00.000Z")));
    let l = AdmissionSetting { submit_per_s: 1, submit_burst: 1, queued_max: 1, ..OFF };
    assert!(decide(&a, "owner", "folder:/x", &Counts { replay: false, queued: 1, in_project: 1 }, &l, |_| 0).is_err());
    assert!(decide(&a, "owner", "folder:/x", &none, &l, |_| 0).is_ok(), "the token was still there");
}

/// §20.2, the fixture's replay: a request accepted before passes whatever
/// the queue, and before the bucket.
#[test]
fn a_replay_is_never_limited() {
    let c = case("replay");
    let a = Admission::new(Arc::new(FakeClock::at("2026-12-13T10:00:00.000Z")));
    let l = AdmissionSetting { submit_per_s: 1, submit_burst: 1, queued_max: 1000, queued_per_project: 1 };
    let n = Counts { replay: true, queued: c["given"]["queued"].as_u64().unwrap(), in_project: 5000 };
    for _ in 0..5 {
        assert!(decide(&a, "owner", "repo:acme/api", &n, &l, |_| 0).is_ok());
    }
    // And the store says which requests are replays.
    let core = core();
    let rid = c["request"]["body_request_id"].as_str().unwrap();
    let shared = Shared::new(core);
    let acc = accept::submit(&shared, &submission(spec_a(), rid)).unwrap();
    let project = project_key(&spec_a());
    let found = counts(shared.lock().store.conn(), "owner", RequestId::parse(rid).unwrap(), &project).unwrap();
    assert!(found.replay, "{acc:?}");
    let other = counts(shared.lock().store.conn(), "owner", RequestId::parse("6029fe570537de3c5d8c36888c560915").unwrap(), &project).unwrap();
    assert_eq!(other, Counts { replay: false, queued: 1, in_project: 1 });
}

/// A run request's body, a folder run on a docket of its own, pinned to
/// the enrolled worker.
fn request_body(id: &str) -> Value {
    json!({ "v": 1, "request_id": id, "spec": { "v": 1, "target": { "kind": "new_docket" }, "role": { "kind": "agent" }, "agent": { "app": "claude-code" },
        "workspace": { "kind": "folder", "path": "/Users/you/git/api" }, "placement": { "mode": "pin", "worker": crate::control::admit::tests::worker() } } })
}

async fn post_run(shared: &Shared, body: &Value) -> (u16, Option<String>, Value) {
    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/runs")
        .header("host", "127.0.0.1:7500")
        .header("x-wheelhouse", "1")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = crate::server::router(shared.clone()).oneshot(req).await.unwrap();
    let status = res.status().as_u16();
    let after = res.headers().get("retry-after").and_then(|v| v.to_str().ok()).map(str::to_string);
    let v: Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap()).unwrap_or(Value::Null);
    (status, after, v)
}

/// T08 (§20.1, §20.3) on `POST /api/v1/runs`: over the fleet's queue cap,
/// and over a project's, a 429 with `retry-after` and nothing accepted; a
/// replay of a request accepted before still answers 202.
#[tokio::test]
async fn the_owner_route_answers_429_over_a_queue_cap() {
    let shared = Shared::new(core());
    let first = "d799ea38df6c4621924c0e6580551bf0";
    accept::submit(&shared, &submission(spec_a(), first)).unwrap();
    accept::submit(&shared, &submission(spec_a(), "e4000000000000000000000000000002")).unwrap();
    let runs = || shared.lock().store.conn().query_row("SELECT COUNT(*) FROM exec_runs", [], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!(runs(), 2);

    shared.admission().pin(AdmissionSetting { queued_max: 2, ..OFF });
    let (status, after, v) = post_run(&shared, &request_body("6029fe570537de3c5d8c36888c560915")).await;
    assert_eq!(status, 429, "{v}");
    assert_eq!(v["error"]["code"], "admission_pressure");
    assert_eq!(v["error"]["retry"], "later");
    assert_eq!(v["error"]["message"], "Wheelhouse has 2 runs waiting: try again in a few seconds.");
    let ms = v["error"]["retry_after_ms"].as_u64().unwrap();
    assert!((QUEUE_WAIT_MS..=QUEUE_WAIT_MS + QUEUE_JITTER_MS).contains(&ms), "{ms}");
    assert_eq!(after.as_deref(), Some(retry_after_secs(ms).to_string().as_str()));

    shared.admission().pin(AdmissionSetting { queued_per_project: 2, ..OFF });
    let (status, _, v) = post_run(&shared, &request_body("6029fe570537de3c5d8c36888c560916")).await;
    assert_eq!(status, 429, "{v}");
    assert_eq!(v["error"]["message"], "/Users/you/git/api has 2 runs waiting: try again in a few seconds.");
    assert_eq!(runs(), 2, "nothing accepted");

    // The first request again: answered as it was, never limited.
    shared.admission().pin(AdmissionSetting { submit_per_s: 1, submit_burst: 1, queued_max: 1, queued_per_project: 1 });
    let (status, _, v) = post_run(&shared, &request_body(first)).await;
    assert_ne!(status, 429, "{v}");
    assert_eq!(runs(), 2);
}

/// T08 under load, on `POST /api/v1/runs`: 40 submits at once against a
/// burst of 5 at 1 a second. About 5 get past admission (6 if a token came
/// back meanwhile); every other is a 429 whose wait is under a second and
/// its jitter, with `retry-after` its whole seconds.
#[tokio::test]
async fn a_burst_over_the_bucket_gets_429s_with_their_waits() {
    let shared = Shared::new(core());
    shared.admission().pin(AdmissionSetting { submit_per_s: 1, submit_burst: 5, ..OFF });
    let mut tasks = Vec::new();
    for i in 0..40 {
        let shared = shared.clone();
        tasks.push(tokio::spawn(async move { post_run(&shared, &request_body(&format!("{:032x}", 0x7000 + i))).await }));
    }
    let mut passed = 0;
    let mut limited = 0;
    for t in tasks {
        let (status, after, v) = t.await.unwrap();
        if status == 429 {
            limited += 1;
            assert_eq!(v["error"]["message"], "You're starting runs faster than Wheelhouse takes them: try again in a moment.");
            let ms = v["error"]["retry_after_ms"].as_u64().unwrap();
            assert!((1..=1000 + BUCKET_JITTER_MS).contains(&ms), "{ms}");
            assert_eq!(after, Some(retry_after_secs(ms).to_string()));
        } else {
            passed += 1;
        }
    }
    assert!((5..=6).contains(&passed), "{passed} got past admission");
    assert_eq!(passed + limited, 40);
}

/// T08 on the legacy route (§20.3, r2-N7): `POST /api/agents/start` reaches
/// the same check and answers 429 in its own shape, `error` the message,
/// with `retry-after`; nothing opens. A replay of a start it took before
/// answers as it did, even while the bucket is empty.
#[tokio::test(flavor = "multi_thread")]
async fn the_legacy_route_answers_429_in_its_own_shape() {
    // Scratch sets WH_REX, WH_WORLD and WH_RUNTIME: hold the lock every
    // test that sets them holds, or a two-hub test running alongside reads
    // this test's world (r2_b1's flake).
    let _env = crate::settings::ENV_LOCK.lock().await;
    let h = crate::control::dispatch::tests::Scratch::new("adm", json!({})).await;
    h.shared.admission().pin(AdmissionSetting { submit_per_s: 1, submit_burst: 1, ..OFF });
    let body = json!({ "app": "claude-code", "cwd": h.work.to_string_lossy(), "prompt": "Fix the flaky retry test" });
    let first = "a1000000000000000000000000000001";
    let (status, v) = h.post_start(body.clone(), Some(first)).await;
    assert_eq!(status, 200, "{v}");
    let panes = h.world.blocks(None).len();

    // The bucket emptied by hand: the next start is over it.
    let _ = h.shared.admission().take("owner", 1, 1);
    use tower::ServiceExt;
    let req = Request::builder()
        .method("POST")
        .uri("/api/agents/start")
        .header("host", "127.0.0.1:7500")
        .header("x-wheelhouse", "1")
        .header("content-type", "application/json")
        .header("x-wh-request-id", "a1000000000000000000000000000002")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = crate::server::router(h.shared.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status().as_u16(), 429);
    let after = res.headers().get("retry-after").and_then(|v| v.to_str().ok()).map(str::to_string);
    let v: Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap()).unwrap();
    assert_eq!(v["error"], "You're starting runs faster than Wheelhouse takes them: try again in a moment");
    assert_eq!(v["code"], "admission_pressure");
    let ms = v["retry_after_ms"].as_u64().unwrap();
    assert_eq!(v.as_object().unwrap().len(), 3, "{v}");
    assert_eq!(after, Some(retry_after_secs(ms).to_string()));
    assert_eq!(h.world.blocks(None).len(), panes, "nothing opened");

    // The first start again: its answer, not a 429.
    let _ = h.shared.admission().take("owner", 1, 1);
    let (status, again) = h.post_start(body, Some(first)).await;
    assert_eq!(status, 200, "{again}");
    assert_eq!(again["run"], v_run(&h, first));
}

/// The run a request ID made.
fn v_run(h: &crate::control::dispatch::tests::Scratch, request: &str) -> Value {
    let run: String = h.shared.lock().store.conn().query_row("SELECT run_id FROM exec_requests WHERE request_id = ?1", [request], |r| r.get(0)).unwrap();
    Value::String(run)
}

/// §20.1 (M3r1-S18): `project_key` runs through `normalize::project`, so a
/// Git run keys as `repo:<owner/name>` and hits that repo's per-project cap.
#[tokio::test]
async fn a_git_run_hits_its_repos_per_project_cap() {
    let shared = Shared::new(core());
    let mut git_spec = spec_a();
    git_spec.workspace = crate::execution::spec::WorkspaceSpec::Git {
        repo: "acme/api".into(),
        base: None,
        head: crate::execution::ids::GitOid::parse(&"2".repeat(40)).unwrap(),
        mode: crate::execution::spec::IsolationMode::Isolated,
        lineage: None,
    };
    git_spec.placement = crate::execution::spec::Placement::Auto { requires: Default::default() };
    assert_eq!(project_key(&git_spec), "repo:acme/api");
    let placing = accept::Placing { project: Some("repo:acme/api".into()), origin_worker: None };
    accept::submit_with(&mut shared.lock(), &submission(git_spec.clone(), "b1000000000000000000000000000001"), &placing).unwrap();
    accept::submit_with(&mut shared.lock(), &submission(git_spec, "b1000000000000000000000000000002"), &placing).unwrap();

    shared.admission().pin(AdmissionSetting { queued_per_project: 2, ..OFF });
    let body = json!({
        "v": 1,
        "request_id": "b1000000000000000000000000000003",
        "spec": {
            "v": 1,
            "target": { "kind": "new_docket" },
            "role": { "kind": "agent" },
            "agent": { "app": "claude-code" },
            "workspace": { "kind": "git", "repo": "acme/api", "head": "2".repeat(40), "mode": "isolated" },
            "placement": { "mode": "auto" }
        }
    });
    let (status, after, v) = post_run(&shared, &body).await;
    assert_eq!(status, 429, "{v}");
    assert_eq!(v["error"]["message"], "acme/api has 2 runs waiting: try again in a few seconds.");
    assert!(after.is_some());
}
