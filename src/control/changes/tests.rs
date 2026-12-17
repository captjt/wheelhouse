//! The change feed's tests (docs/fleet-v2.md §29.2's M3-D row): `m3/feed.json`
//! replayed through the routes; no hole between a snapshot and its first
//! changes; an observation flip reaching a client with no run revision;
//! the long poll arming before it reads; 410 on the floor, past the newest
//! change and by epoch; a filtered poll's `next`; and T16's feed part, a
//! client that follows every change and recovers from a gap.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::body::Body;
use axum::http::Request;
use tower::ServiceExt;

use super::*;
use crate::clock::FakeClock;
use crate::control::admit::tests as at;
use crate::control::views::NoLinks;
use crate::execution::ids::{AttemptRef, Id128, OfferId, RunId, WorkerId};
use crate::execution::spec::RunSpec;
use crate::execution::transition::AttemptKind;
use crate::execution::views::LinkView;
use crate::execution::wire::CapacityNow;

const EPOCH: &str = "3f9a2c4e5b6d7081";

fn fixture() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/execution/v1/m3/feed.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn app(shared: &Shared, links: Links) -> Router {
    routes_with(links).with_state(shared.clone())
}

async fn call(app: &Router, path: &str, auth: Option<&str>) -> (StatusCode, Value) {
    let mut req = Request::builder().uri(path);
    if let Some(a) = auth {
        req = req.header(header::AUTHORIZATION, a);
    }
    let res = app.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn get(app: &Router, path: &str) -> (StatusCode, Value) {
    call(app, path, None).await
}

/// A page with every observation's age left out: ages count to the
/// moment of the read (§21.1 leaves them untracked on purpose). Nothing
/// else is left out (review r1).
fn ageless(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(m.iter().filter(|(k, _)| k.as_str() != "age_ms").map(|(k, x)| (k.clone(), ageless(x))).collect()),
        Value::Array(a) => Value::Array(a.iter().map(ageless).collect()),
        x => x.clone(),
    }
}

/// An error body less its correlation, which is each answer's own.
fn uncorrelated(v: &Value) -> Value {
    let mut v = v.clone();
    v["error"].as_object_mut().unwrap().remove("correlation");
    v
}

fn wid(hex: &str) -> WorkerId {
    WorkerId::parse(hex).unwrap()
}

fn rid(hex: &str) -> RunId {
    RunId::parse(hex).unwrap()
}

/// A change through the store's own commit path, so `Store::changed` hears it.
fn commit(shared: &Shared, sql: &str, p: impl rusqlite::Params) {
    shared.lock().store.write(|tx| Ok(tx.conn().execute(sql, p)?)).unwrap();
}

fn newest(shared: &Shared) -> u64 {
    bounds(shared.lock().store.conn()).unwrap().newest
}

// ---- m3/feed.json -------------------------------------------------------------------------

/// mbp's link as the fixture shows it: its last report and its session.
struct FixtureLinks {
    mbp: WorkerId,
    capacity: CapacityNow,
    link: LinkView,
    draining: AtomicBool,
}

impl LinkSource for FixtureLinks {
    fn capacity(&self, w: WorkerId) -> Option<CapacityNow> {
        (w == self.mbp).then(|| CapacityNow { draining: self.draining.load(Ordering::SeqCst), ..self.capacity.clone() })
    }

    fn link(&self, w: WorkerId) -> Option<LinkView> {
        (w == self.mbp).then(|| self.link.clone())
    }

    fn runtimes(&self, _: WorkerId) -> Option<Vec<views::RuntimeSeen>> {
        None
    }
}

/// A worker's row as its view in the fixture shows it.
fn worker_row(c: &Connection, v: &Value, quality: &str) {
    c.execute(
        "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, capabilities, last_seen_at, obs_quality, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, '2026-12-01T00:00:00.000Z', '2026-12-13T10:00:00.000Z')",
        params![
            v["worker"].as_str().unwrap(),
            v["kind"].as_str().unwrap(),
            v["label"].as_str().unwrap(),
            format!("ed25519:{}", v["worker"].as_str().unwrap().repeat(2)),
            v["enrollment"].as_i64().unwrap(),
            v["state"].as_str().unwrap(),
            v["grant"].to_string(),
            v["capabilities"].to_string(),
            v["last_seen_at"].as_str(),
            quality,
        ],
    )
    .unwrap();
    c.execute("UPDATE exec_workers SET revision = ?2 WHERE worker_id = ?1", params![v["worker"].as_str().unwrap(), v["revision"].as_i64().unwrap()]).unwrap();
}

/// The fixture's world at cursor 1342: the studio (embedded), mbp and
/// mini, pool mac, D-12 with its head at 907 and D-12/r2 running on mbp
/// (an isolated Git run placed auto), its slot claimed.
fn feed_world(f: &Value) -> Core {
    let mut core = crate::hub::test_core();
    core.clock = Arc::new(FakeClock::at("2026-12-13T10:00:02.200Z"));
    let item = |page: usize, i: usize| f["snapshot"][page]["response"]["body"]["items"][i]["object"].clone();
    let (run, studio, mbp, mini) = (item(0, 0), item(0, 1), item(0, 2), item(1, 0));
    let c = core.store.conn();
    worker_row(c, &studio, "current");
    worker_row(c, &mbp, "current");
    worker_row(c, &mini, "unreachable");
    c.execute("INSERT INTO exec_pools (name, projects, roles, generation, created_at, updated_at) VALUES ('mac', '[]', '[]', 2, ?1, ?1)", ["2026-12-01T00:00:00.000Z"]).unwrap();

    // D-12/r1 ended weeks ago: no snapshot shows it, and r2 is its second run.
    let spec: RunSpec = serde_json::from_value(f["given"]["run_spec"].clone()).unwrap();
    let bytes = crate::execution::digest::canonical(&spec);
    let digest = crate::execution::digest::spec_digest(&spec);
    let new_run = |id: RunId, at: &'static str| cs::NewRun {
        run_id: id,
        docket: "D-12",
        spec: &spec,
        spec_bytes: &bytes,
        spec_digest: &digest,
        policy: "{}",
        principal: "owner",
        origin: "api",
        made_docket: false,
        parent_run: None,
        at,
        project: None,
        origin_worker: None,
    };
    let old = RunId(Id128::from_bytes([1; 16]));
    cs::insert_run(c, &new_run(old, "2026-11-01T00:00:00.000Z")).unwrap();
    c.execute("UPDATE exec_runs SET status = 'ended', outcome = 'completed', updated_at = '2026-11-01T01:00:00.000Z' WHERE run_id = ?1", [old.hex()]).unwrap();
    let r2 = rid(run["run"].as_str().unwrap());
    assert_eq!(cs::insert_run(c, &new_run(r2, "2026-12-13T09:58:00.000Z")).unwrap(), 2);
    c.execute(
        "UPDATE exec_runs SET status = 'running', revision = 3, current_n = 1, created_at = '2026-12-13T09:58:00.000Z', updated_at = '2026-12-13T09:59:30.000Z' WHERE run_id = ?1",
        [r2.hex()],
    )
    .unwrap();
    let m = wid(mbp["worker"].as_str().unwrap());
    cs::insert_attempt(
        c,
        &cs::NewAttempt {
            run_id: r2,
            n: 1,
            worker_id: m,
            kind: AttemptKind::Remote,
            phase: crate::execution::state::AttemptPhase::Running,
            offer_id: Some(OfferId(cs::new_id())),
            workspace_key: Some("git:acme/api:isolated:d3a8b6676c7f581c469403bd19b45747.1"),
            placement: None,
            at: "2026-12-13T09:58:01.000Z",
        },
    )
    .unwrap();
    // `current` as of a moment ago: the attempt's age counts on the real clock.
    c.execute("UPDATE exec_attempts SET revision = 6, obs_quality = 'current', obs_at = ?2 WHERE run_id = ?1", params![r2.hex(), crate::time::now_ms()]).unwrap();
    cs::allocate(c, AttemptRef { run: r2, n: 1 }, &cs::slot_class(m), 1, "claimed", "2026-12-13T09:58:01.000Z").unwrap();

    // D-12's head is journal entry 907.
    c.execute(
        "INSERT INTO entries (docket, node, seq, journal, id, chain, kind, at, keyid, envelope) VALUES ('D-12', '', 1, 907, 'sha256:aa', '', 'note', ?1, 'k', '{}')",
        ["2026-12-13T09:59:30.000Z"],
    )
    .unwrap();
    c.execute("INSERT INTO dockets (id, n, state) VALUES ('D-12', 12, '{\"status\":\"in_progress\"}')", []).unwrap();

    // The feed as the fixture has it: its epoch, its floor, and the newest change at 1342.
    c.execute_batch(
        "DELETE FROM exec_changes;
         INSERT INTO exec_changes (seq, subject, revision, op, docket, at) VALUES (1342, 'docket:D-12', 907, 'upsert', 'D-12', '2026-12-13T09:59:30.000Z');",
    )
    .unwrap();
    c.execute("INSERT OR REPLACE INTO meta (k, v) VALUES (?1, ?2), (?3, '1200')", params![cs::META_CHANGES_EPOCH, EPOCH, META_CHANGES_FLOOR]).unwrap();
    core
}

/// `m3/feed.json`, replayed through the routes (§29.2): the snapshot's
/// two pages and their token; the rows §21.7's triggers write after it;
/// the changes page, collapsed and ordered by `seq` (an attempt's change
/// with no run revision, a member's drain reaching its pool, a removal);
/// an empty long poll whose `next` is the highest seq scanned; the three
/// 410s; and the hint on `/api/events`. Objects are compared whole, but
/// for observations' ages (review r1 dropped the other two masks: members
/// are by worker ID and a worker's `since` is its `last_seen_at`). The
/// fixture's 25 s long poll waits 300 ms here.
#[tokio::test]
async fn m3_feed_json_replays_through_the_routes() {
    let f = fixture();
    let shared = Shared::new(feed_world(&f));
    let mbp = f["snapshot"][0]["response"]["body"]["items"][2]["object"].clone();
    let links = Arc::new(FixtureLinks {
        mbp: wid(mbp["worker"].as_str().unwrap()),
        capacity: serde_json::from_value(mbp["capacity"].clone()).unwrap(),
        link: serde_json::from_value(mbp["link"].clone()).unwrap(),
        draining: AtomicBool::new(false),
    });
    let given = links.clone();
    let app = app(&shared, Arc::new(move |_: &Core| given.clone() as Arc<dyn LinkSource + Send + Sync>));

    // The snapshot, page by page.
    for p in f["snapshot"].as_array().unwrap() {
        let (status, body) = get(&app, p["request"]["path"].as_str().unwrap()).await;
        assert_eq!(status.as_u16(), p["response"]["status"].as_u64().unwrap() as u16);
        assert_eq!(ageless(&body), ageless(&p["response"]["body"]), "{}", p["request"]["path"]);
    }

    // The hint follows the commits below.
    let mut events = shared.lock().events.subscribe();
    tokio::spawn(hints_every(shared.clone(), HINT_GAP));
    tokio::time::sleep(Duration::from_millis(50)).await;

    // What the triggers write after it, each row as the fixture has it.
    let r2 = f["snapshot"][0]["response"]["body"]["items"][0]["subject"]["run"].as_str().unwrap().to_string();
    let mini = f["snapshot"][1]["response"]["body"]["items"][0]["subject"]["worker"].as_str().unwrap().to_string();
    let m = mbp["worker"].as_str().unwrap().to_string();
    commit(&shared, "UPDATE exec_attempts SET obs_quality = 'unreachable', obs_at = '2026-12-13T10:00:31.000Z' WHERE run_id = ?1 AND n = 1", [&r2]);
    commit(&shared, "UPDATE exec_workers SET obs_quality = 'unreachable' WHERE worker_id = ?1", [&m]);
    commit(&shared, "UPDATE exec_workers SET state = 'draining' WHERE worker_id = ?1", [&m]);
    links.draining.store(true, Ordering::SeqCst);
    commit(&shared, "UPDATE exec_workers SET state = 'revoked' WHERE worker_id = ?1", [&mini]);
    let rows: Vec<Value> = {
        let core = shared.lock();
        let mut st = core.store.conn().prepare("SELECT seq, subject, revision, op, docket FROM exec_changes WHERE seq > 1342 ORDER BY seq").unwrap();
        st.query_map([], |r| {
            Ok(json!({ "seq": r.get::<_, i64>(0)?, "subject": r.get::<_, String>(1)?, "revision": r.get::<_, i64>(2)?, "op": r.get::<_, String>(3)?, "docket": r.get::<_, Option<String>>(4)? }))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    };
    let want: Vec<Value> = f["writes_after"].as_array().unwrap().iter().map(|w| w["row"].clone()).collect();
    assert_eq!(rows, want, "the triggers write the fixture's rows");
    let (r2, m) = (rid(&r2), wid(&m));
    {
        let core = shared.lock();
        let c = core.store.conn();
        assert_eq!(cs::run(c, r2).unwrap().unwrap().revision, 3, "an observation flip leaves the run's revision alone (M3r1-B1)");
        assert_eq!(views::worker_view(c, m, &NoLinks, "2026-12-13T10:00:40.000Z").unwrap().unwrap().revision, 8);
    }

    // One hint for the four commits, naming the newest change (§21.4).
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut hints = Vec::new();
    while let Ok(v) = events.try_recv() {
        hints.push(v);
    }
    assert_eq!(hints, [f["hint"].clone()]);

    // The changes pages and the 410s.
    for p in f["changes"].as_array().unwrap() {
        let path = &p["request"]["path"].as_str().unwrap().replace("wait_ms=25000", "wait_ms=300");
        let started = Instant::now();
        let (status, body) = get(&app, path).await;
        assert_eq!(status.as_u16(), p["response"]["status"].as_u64().unwrap() as u16, "{path}: {body}");
        if status == StatusCode::OK {
            assert_eq!(ageless(&body), ageless(&p["response"]["body"]), "{path}");
            if body["changes"].as_array().unwrap().is_empty() {
                assert!(started.elapsed() >= Duration::from_millis(300), "{path}: an empty page waits its wait_ms out");
            }
        } else {
            assert_eq!(uncorrelated(&body), uncorrelated(&p["response"]["body"]), "{path}");
        }
    }
}

// ---- no hole, and below the run row ----------------------------------------------------

/// A hub on a database file, so reads take readers of their own and never
/// the hub lock, with its embedded worker.
fn on_disk(name: &str) -> (Core, crate::hub::TestDir) {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("wh-test-changes-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut core = Core::new(crate::store::Store::open(&dir.join("wheelhouse.db")).unwrap(), crate::record::Keyring::in_memory(), "you").unwrap();
    at::enroll(&mut core);
    (core, crate::hub::TestDir(dir))
}

fn host(shared: &Shared, n: u8, label: &str, pools: &[&str]) -> WorkerId {
    let w = WorkerId(Id128::from_bytes([n; 16]));
    let grant = json!({ "revision": 1, "roles": ["agent"], "pools": pools, "max_slots": 2, "trust": "owner" });
    commit(
        shared,
        "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, created_at, updated_at) VALUES (?1, 'host', ?2, ?3, 1, 'active', ?4, ?5, ?5)",
        params![w.hex(), label, format!("ed25519:{}", w.hex().repeat(2)), grant.to_string(), crate::time::now_ms()],
    );
    w
}

/// §21.3 3: whatever changes after a snapshot's cursor, while its pages
/// are read, is in the first `changes` page from that cursor, on a page
/// already read and on one still to come.
#[tokio::test]
async fn no_hole_between_a_snapshot_and_its_first_changes() {
    let (core, _dir) = on_disk("hole");
    let shared = Shared::new(core);
    let (a, b) = (host(&shared, 0x11, "alpha", &[]), host(&shared, 0x22, "beta", &[]));
    let app = app(&shared, hub_links());

    let (_, p1) = get(&app, "/api/v1/snapshot?kinds=worker&limit=1").await;
    let cursor = p1["cursor"].as_str().unwrap().to_string();
    assert_eq!(p1["items"].as_array().unwrap().len(), 1);
    assert_eq!(p1["items"][0]["subject"]["worker"], a.hex(), "workers by id: alpha's first");
    // Both change between the pages: alpha was shown already, beta wasn't.
    commit(&shared, "UPDATE exec_workers SET state = 'draining' WHERE worker_id = ?1", [a.hex()]);
    commit(&shared, "UPDATE exec_workers SET label = 'gamma' WHERE worker_id = ?1", [b.hex()]);
    let token = p1["page"].as_str().unwrap();
    let (_, p2) = get(&app, &format!("/api/v1/snapshot?kinds=worker&limit=1&page={token}")).await;
    assert_eq!(p2["cursor"], cursor.as_str(), "one cursor for every page");
    // Later pages read current state; the embedded worker sorts after both.
    assert_eq!(p2["items"][0]["object"]["label"], "gamma");
    let (_, c) = get(&app, &format!("/api/v1/changes?cursor={cursor}")).await;
    let got: Vec<(&str, &str)> = c["changes"].as_array().unwrap().iter().map(|x| (x["subject"]["worker"].as_str().unwrap(), x["object"]["state"].as_str().unwrap())).collect();
    assert_eq!(got, [(a.hex().as_str(), "draining"), (b.hex().as_str(), "active")]);
    assert!(c["changes"].as_array().unwrap().iter().all(|x| x["seq"].as_u64().unwrap() > Cursor(cursor.clone()).parts().unwrap().1));
}

/// M3r1-B1: an attempt's observation flips with no run revision, and the
/// client still gets the run, at a higher `seq`, with the new observation.
#[tokio::test]
async fn an_observation_flip_reaches_a_client_with_no_run_revision() {
    let (core, _dir) = on_disk("flip");
    let shared = Shared::new(core);
    let (acc, me, _) = at::running(&mut shared.lock(), "11111111111111111111111111111111", "b1");
    let app = app(&shared, hub_links());
    let (_, snap) = get(&app, &format!("/api/v1/snapshot?kinds=run&docket={}", acc.docket)).await;
    let held = snap["items"][0].clone();
    let revision = held["revision"].as_u64().unwrap();
    commit(&shared, "UPDATE exec_attempts SET obs_quality = 'unreachable', obs_at = ?3 WHERE run_id = ?1 AND n = ?2", params![me.run.hex(), me.n, crate::time::now_ms()]);
    let (_, c) = get(&app, &format!("/api/v1/changes?cursor={}&kinds=run", snap["cursor"].as_str().unwrap())).await;
    let ch = &c["changes"][0];
    assert_eq!(ch["subject"]["run"], acc.run.hex());
    assert!(ch["seq"].as_u64() > held["seq"].as_u64(), "ordered by seq: the client keeps this one");
    assert_eq!(ch["revision"].as_u64(), Some(revision), "no run revision");
    assert_eq!(ch["object"]["attempts"][0]["observation"]["quality"], "unreachable");
}

// ---- the long poll --------------------------------------------------------------------------

fn page_at(seq: u64, changes: Vec<Change>) -> ChangesPage {
    ChangesPage { changes, next: Cursor::at(EPOCH, seq), more: false }
}

/// §21.4 4 (M3r1-S14): the wait is armed before the read, so a commit
/// that lands just after a read that found nothing still wakes it. Armed
/// after the read, it would sleep until its deadline.
#[tokio::test]
async fn the_long_poll_arms_before_it_reads() {
    let changed = Notify::new();
    let started = Instant::now();
    let mut reads = Vec::new();
    let page = follow(&changed, started + Duration::from_secs(5), 5, |from| {
        reads.push(from);
        if reads.len() == 1 {
            // The commit lands between this read and the wait.
            changed.notify_waiters();
            return Ok(page_at(from, Vec::new()));
        }
        let ch = Change { seq: 6, subject: Subject::Pool { pool: "mac".into() }, op: ChangeOp::Remove, revision: 1, object: None };
        Ok(page_at(6, vec![ch]))
    })
    .await
    .unwrap();
    assert_eq!(reads, [5, 5]);
    assert_eq!(page.changes.len(), 1);
    assert!(started.elapsed() < Duration::from_secs(2), "woken, not timed out: {:?}", started.elapsed());
}

/// The long poll through the route: it holds no reader while it waits, and
/// a commit during the wait answers it at once.
#[tokio::test]
async fn a_commit_during_the_wait_answers_the_long_poll() {
    let (core, _dir) = on_disk("poll");
    let shared = Shared::new(core);
    let app = app(&shared, hub_links());
    let (_, snap) = get(&app, "/api/v1/snapshot").await;
    let cursor = snap["cursor"].as_str().unwrap().to_string();
    let started = std::time::Instant::now();
    let waiting = tokio::spawn({
        let app = app.clone();
        async move { get(&app, &format!("/api/v1/changes?cursor={cursor}&wait_ms=25000")).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    // The waiter holds no lock and no read transaction: a write goes through.
    let w = host(&shared, 0x33, "late", &[]);
    let (status, body) = waiting.await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["changes"][0]["subject"]["worker"], w.hex());
    assert!(started.elapsed() < Duration::from_secs(20), "answered by the commit, not the deadline");
}

// ---- 410, 400 and 403 ---------------------------------------------------------------------

/// §21.4 1 and §21.3 4: another epoch, below the floor, past the newest
/// change: 410 `cursor_expired`, for a cursor and for a page token; a
/// cursor at the floor is fine; one that isn't a cursor is 400.
#[tokio::test]
async fn expired_cursors_and_page_tokens_are_410() {
    let shared = Shared::new(at::core());
    for (n, label) in [(0x41u8, "a"), (0x42, "b"), (0x43, "c")] {
        host(&shared, n, label, &[]);
    }
    let app = app(&shared, hub_links());
    let b = bounds(shared.lock().store.conn()).unwrap();
    assert!(b.newest >= 3);
    commit(&shared, "INSERT OR REPLACE INTO meta (k, v) VALUES (?1, ?2)", params![META_CHANGES_FLOOR, (b.newest - 1).to_string()]);
    let gone = |v: &Value| v["error"]["code"] == "cursor_expired" && v["error"]["retry"] == "never";
    for seq in [b.newest - 2, b.newest + 1] {
        let (s, v) = get(&app, &format!("/api/v1/changes?cursor=c1.{}.{seq}", b.epoch)).await;
        assert!(s == StatusCode::GONE && gone(&v), "{seq}: {s} {v}");
    }
    let (s, v) = get(&app, &format!("/api/v1/changes?cursor=c1.0000000000000001.{}", b.newest)).await;
    assert!(s == StatusCode::GONE && gone(&v), "another epoch: {v}");
    let (s, v) = get(&app, &format!("/api/v1/changes?cursor=c1.{}.{}", b.epoch, b.newest - 1)).await;
    assert_eq!(s, StatusCode::OK, "at the floor: {v}");

    // A page token: its cursor checked as a cursor is.
    let worker = WorkerId(Id128::from_bytes([0x41; 16])).hex();
    for (epoch, seq) in [(b.epoch.as_str(), b.newest - 2), (b.epoch.as_str(), b.newest + 1), ("0000000000000001", b.newest)] {
        let (s, v) = get(&app, &format!("/api/v1/snapshot?page=p1.{epoch}.{seq}.worker.{worker}")).await;
        assert!(s == StatusCode::GONE && gone(&v), "{epoch}.{seq}: {s} {v}");
    }
    let (s, _) = get(&app, &format!("/api/v1/snapshot?page=p1.{}.{}.worker.{worker}", b.epoch, b.newest)).await;
    assert_eq!(s, StatusCode::OK);

    for bad in [
        "/api/v1/changes",
        "/api/v1/changes?cursor=c1.nope.1",
        "/api/v1/changes?cursor=c1.3f9a2c4e5b6d7081.01",
        "/api/v1/snapshot?page=p1.x",
        "/api/v1/snapshot?page=p1.3f9a2c4e5b6d7081.4.future.x",
    ] {
        let (s, v) = get(&app, bad).await;
        assert!(s == StatusCode::BAD_REQUEST && v["error"]["code"] == "malformed", "{bad}: {s} {v}");
    }
    for bad in ["limit=x", "wait_ms=-1"] {
        let (s, _) = get(&app, &format!("/api/v1/changes?cursor=c1.{}.{}&{bad}", b.epoch, b.newest)).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}");
    }
}

/// §21.4 5: every page rechecks its caller; a run's token (or any bearer)
/// is refused on both routes.
#[tokio::test]
async fn a_token_is_refused_on_every_page() {
    let shared = Shared::new(at::core());
    let app = app(&shared, hub_links());
    let b = bounds(shared.lock().store.conn()).unwrap();
    for path in ["/api/v1/snapshot".to_string(), format!("/api/v1/changes?cursor=c1.{}.{}", b.epoch, b.newest)] {
        for token in ["Bearer whrun1_abcdef", "Bearer whsbx1.eyJ2IjoxfQ.c2ln", "Bearer x"] {
            let (s, v) = call(&app, &path, Some(token)).await;
            assert!(s == StatusCode::FORBIDDEN && v["error"]["code"] == "forbidden", "{path} {token}: {s} {v}");
        }
        let (s, _) = get(&app, &path).await;
        assert_eq!(s, StatusCode::OK, "the owner, with no credential: {path}");
    }
}

// ---- filters ------------------------------------------------------------------------------

/// §21.4 3 (M3r1-S14): a filtered poll's `next` is the highest seq it
/// scanned, matched or not, and `more` says rows lie past it; a page
/// with more answers at once, waiting for nothing.
#[tokio::test]
async fn a_filtered_polls_next_is_the_highest_seq_scanned() {
    let shared = Shared::new(at::core());
    let app = app(&shared, hub_links());
    let from = newest(&shared);
    let e = bounds(shared.lock().store.conn()).unwrap().epoch;
    for (n, label) in [(0x51u8, "a"), (0x52, "b"), (0x53, "c")] {
        host(&shared, n, label, &[]);
    }
    let last = newest(&shared);
    let started = Instant::now();
    let (_, v) = get(&app, &format!("/api/v1/changes?cursor=c1.{e}.{from}&kinds=run&limit=2&wait_ms=25000")).await;
    assert_eq!(v["changes"], json!([]));
    assert_eq!((v["next"].as_str(), v["more"].as_bool()), (Some(format!("c1.{e}.{}", from + 2).as_str()), Some(true)));
    assert!(started.elapsed() < Duration::from_secs(5), "more: asked again at once, not held");
    let started = Instant::now();
    let (_, v) = get(&app, &format!("/api/v1/changes?cursor={}&kinds=run&wait_ms=300", v["next"].as_str().unwrap())).await;
    assert_eq!((v["next"].as_str(), v["more"].as_bool()), (Some(format!("c1.{e}.{last}").as_str()), Some(false)), "the tail isn't scanned again");
    assert!(started.elapsed() >= Duration::from_millis(300), "nothing for it: waited");
    // Unfiltered, the same rows are three workers.
    let (_, v) = get(&app, &format!("/api/v1/changes?cursor=c1.{e}.{from}")).await;
    assert_eq!(v["changes"].as_array().unwrap().len(), 3);
}

/// `kinds=` and `docket=`: a docket's runs and its hint, never a worker or
/// a pool (they have no docket), in the snapshot and the changes alike;
/// an ended run stays in a snapshot 7 days, or always with `docket=`; a
/// revoked worker, a closed docket and a kind this build doesn't serve
/// are left out.
#[tokio::test]
async fn kinds_and_docket_filter_both_routes() {
    let mut core = at::core();
    let (acc, _, _) = at::running(&mut core, "22222222222222222222222222222222", "b2");
    let shared = Shared::new(core);
    let other = host(&shared, 0x61, "other", &["mac"]);
    let gone = host(&shared, 0x62, "gone", &[]);
    commit(&shared, "INSERT INTO exec_pools (name, projects, roles, generation, created_at, updated_at) VALUES ('mac', '[]', '[]', 1, ?1, ?1)", [crate::time::now_ms()]);
    commit(&shared, "UPDATE exec_workers SET state = 'revoked' WHERE worker_id = ?1", [gone.hex()]);
    let app = app(&shared, hub_links());
    let subjects = |v: &Value, key: &str| -> Vec<String> { v[key].as_array().unwrap().iter().map(|c| key_of(&c["subject"])).collect() };

    let (_, all) = get(&app, "/api/v1/snapshot").await;
    let s = subjects(&all, "items");
    let run = format!("run:{}", acc.run.hex());
    assert!(s.contains(&run) && s.contains(&format!("worker:{}", other.hex())) && s.contains(&"pool:mac".to_string()) && s.contains(&format!("docket:{}", acc.docket)), "{s:?}");
    assert!(!s.contains(&format!("worker:{}", gone.hex())), "revoked: removed");
    let (_, d) = get(&app, &format!("/api/v1/snapshot?docket={}", acc.docket.to_lowercase())).await;
    assert_eq!(subjects(&d, "items"), [run.clone(), format!("docket:{}", acc.docket)]);
    let (_, k) = get(&app, "/api/v1/snapshot?kinds=pool,effect").await;
    assert_eq!(subjects(&k, "items"), ["pool:mac"]);

    // The run ended 8 days ago: gone from a plain snapshot, still on its docket's.
    commit(&shared, "UPDATE exec_runs SET status = 'ended', outcome = 'completed', updated_at = '2020-01-01T00:00:00.000Z' WHERE run_id = ?1", [acc.run.hex()]);
    let (_, all) = get(&app, "/api/v1/snapshot?kinds=run").await;
    assert!(subjects(&all, "items").is_empty());
    let (_, d) = get(&app, &format!("/api/v1/snapshot?kinds=run&docket={}", acc.docket)).await;
    assert_eq!(subjects(&d, "items"), std::slice::from_ref(&run));

    // The changes from the start: the docket's own rows only.
    let e = bounds(shared.lock().store.conn()).unwrap().epoch;
    let (_, c) = get(&app, &format!("/api/v1/changes?cursor=c1.{e}.0&docket={}", acc.docket)).await;
    let s = subjects(&c, "changes");
    assert!(s.iter().all(|x| x == &run || x == &format!("docket:{}", acc.docket)), "{s:?}");
    assert!(s.contains(&run));
    let (_, c) = get(&app, &format!("/api/v1/changes?cursor=c1.{e}.0&kinds=worker")).await;
    let s = subjects(&c, "changes");
    assert!(s.contains(&format!("worker:{}", gone.hex())), "a revoked worker's last change is its removal");
    let removal = c["changes"].as_array().unwrap().iter().find(|x| x["subject"]["worker"] == gone.hex()).unwrap();
    assert_eq!((removal["op"].as_str(), removal.get("object")), (Some("remove"), None));
}

/// A subject's key from its JSON.
fn key_of(v: &Value) -> String {
    serde_json::from_value::<Subject>(v.clone()).unwrap().key().unwrap()
}

// ---- T16: a client that follows every change -----------------------------------------------

/// A client as §21.8 says: a snapshot, then changes from its cursor;
/// each subject's object kept only from a higher `seq`; a removal drops
/// it; a 410 drops everything and takes a new snapshot.
#[derive(Default)]
struct Client {
    cursor: String,
    /// subject → (seq, object; none once removed)
    held: BTreeMap<String, (u64, Option<Value>)>,
    snapshots: usize,
}

impl Client {
    async fn snapshot(&mut self, app: &Router) {
        self.held.clear();
        self.snapshots += 1;
        let mut page: Option<String> = None;
        loop {
            let path = match &page {
                Some(p) => format!("/api/v1/snapshot?limit=2&page={p}"),
                None => "/api/v1/snapshot?limit=2".into(),
            };
            let (s, v) = get(app, &path).await;
            assert_eq!(s, StatusCode::OK, "{v}");
            let p: SnapshotPage = serde_json::from_value(v).unwrap();
            self.cursor = p.cursor.0;
            for c in p.items {
                self.take(c);
            }
            match p.page {
                Some(next) => page = Some(next),
                None => return,
            }
        }
    }

    fn take(&mut self, c: Change) {
        let key = c.subject.key().unwrap();
        if self.held.get(&key).is_some_and(|(seq, _)| *seq >= c.seq) {
            return;
        }
        let object = match c.op {
            ChangeOp::Upsert => c.object,
            ChangeOp::Remove => None,
        };
        self.held.insert(key, (c.seq, object));
    }

    /// Changes until there are no more; a 410 starts it again.
    async fn sync(&mut self, app: &Router) {
        loop {
            let (s, v) = get(app, &format!("/api/v1/changes?cursor={}&limit=3", self.cursor)).await;
            if s == StatusCode::GONE {
                self.snapshot(app).await;
                continue;
            }
            assert_eq!(s, StatusCode::OK, "{v}");
            let p: ChangesPage = serde_json::from_value(v).unwrap();
            for c in p.changes {
                self.take(c);
            }
            self.cursor = p.next.0;
            if !p.more {
                return;
            }
        }
    }

    /// What it shows: runs, workers and pools (a closed docket's hint
    /// leaves a snapshot but not a client's cache).
    fn shown(&self) -> BTreeMap<String, Value> {
        self.held.iter().filter(|(k, _)| !k.starts_with("docket:")).filter_map(|(k, (_, o))| o.as_ref().map(|o| (k.clone(), ageless(o)))).collect()
    }
}

/// What a fresh snapshot shows now: the truth a client must match.
async fn truth(app: &Router) -> BTreeMap<String, Value> {
    let mut c = Client::default();
    c.snapshot(app).await;
    c.shown()
}

/// T16's feed part (§29.2): a client follows every change, including
/// those below the run row (an attempt's observation, a binding, an
/// allocation), a worker's drain reaching its pool, a pool's removal and a
/// worker's revoke; then compaction raises the floor past its cursor, and
/// it recovers with a 410 and a snapshot. After each step it shows what a
/// fresh snapshot shows.
#[tokio::test]
async fn t16_a_client_follows_every_change_and_recovers_from_a_gap() {
    let (core, _dir) = on_disk("t16");
    let shared = Shared::new(core);
    let app = app(&shared, hub_links());
    let mut client = Client::default();
    client.snapshot(&app).await;
    let check = |client: &Client, truth: &BTreeMap<String, Value>, step: &str| assert_eq!(&client.shown(), truth, "{step}");

    let (acc, me, binding) = at::running(&mut shared.lock(), "33333333333333333333333333333333", "b3");
    client.sync(&app).await;
    check(&client, &truth(&app).await, "a run driven to Running");
    let run = format!("run:{}", acc.run.hex());
    let rev = |client: &Client| client.held[&run].1.as_ref().unwrap()["revision"].as_u64().unwrap();
    let before = rev(&client);

    commit(&shared, "UPDATE exec_attempts SET obs_quality = 'unreachable', obs_at = ?3 WHERE run_id = ?1 AND n = ?2", params![me.run.hex(), me.n, crate::time::now_ms()]);
    commit(&shared, "UPDATE exec_bindings SET label = 'renamed' WHERE binding_id = ?1", [binding.hex()]);
    commit(&shared, "UPDATE exec_allocations SET amount = 2 WHERE run_id = ?1", [me.run.hex()]);
    client.sync(&app).await;
    check(&client, &truth(&app).await, "below the run row");
    assert_eq!(rev(&client), before, "none of it moved the run's revision");
    assert_eq!(client.held[&run].1.as_ref().unwrap()["attempts"][0]["observation"]["quality"], "unreachable");
    assert_eq!(client.held[&format!("worker:{}", at::WORKER)].1.as_ref().unwrap()["charged"], 2, "the allocation reached the worker");

    commit(&shared, "INSERT INTO exec_pools (name, projects, roles, generation, created_at, updated_at) VALUES ('mac', '[]', '[]', 1, ?1, ?1)", [crate::time::now_ms()]);
    let w = host(&shared, 0x71, "mini", &["mac"]);
    commit(&shared, "UPDATE exec_workers SET state = 'draining' WHERE worker_id = ?1", [w.hex()]);
    client.sync(&app).await;
    check(&client, &truth(&app).await, "a member's drain");
    assert_eq!(client.held["pool:mac"].1.as_ref().unwrap()["members"][0]["state"], "draining");

    commit(&shared, "UPDATE exec_workers SET state = 'revoked' WHERE worker_id = ?1", [w.hex()]);
    commit(&shared, "UPDATE exec_pools SET updated_at = ?1 WHERE name = 'mac'", [crate::time::now_ms()]);
    commit(&shared, "DELETE FROM exec_pools WHERE name = 'mac'", []);
    client.sync(&app).await;
    check(&client, &truth(&app).await, "a revoke and a pool's removal");
    assert!(client.held[&format!("worker:{}", w.hex())].1.is_none() && client.held["pool:mac"].1.is_none());
    assert_eq!(client.snapshots, 1, "no gap yet");

    // A gap: three more changes, then the floor rises past the client's cursor.
    for label in ["one", "two", "three"] {
        commit(&shared, "UPDATE exec_workers SET label = ?2 WHERE worker_id = ?1", params![at::WORKER, label]);
    }
    let now = shared.lock().clock.wall();
    let deleted = shared.lock().store.write(|tx| crate::control::compact::changes_batch(tx.conn(), &now, 0, 1, 10_000)).unwrap();
    assert!(deleted > 0);
    client.sync(&app).await;
    assert_eq!(client.snapshots, 2, "410, then a new snapshot");
    check(&client, &truth(&app).await, "after the gap");
    assert_eq!(client.held[&format!("worker:{}", at::WORKER)].1.as_ref().unwrap()["label"], "three");
}

// ---- review r1 ----------------------------------------------------------------------------

/// S1 (review r1): a subject whose object can't be built (a grant that
/// isn't JSON, which §21.7's triggers allow for) never fails a page. A
/// change sends it as a removal, a snapshot leaves it out, the rest of the
/// page is served, and the log names it with a correlation.
#[tokio::test]
async fn an_unreadable_subject_never_fails_a_page() {
    let (core, _dir) = on_disk("unreadable");
    let shared = Shared::new(core);
    let app = app(&shared, hub_links());
    let (_, snap) = get(&app, "/api/v1/snapshot").await;
    let cursor = snap["cursor"].as_str().unwrap().to_string();
    let good = host(&shared, 0xa1, "good", &[]);
    let bad = WorkerId(Id128::from_bytes([0xa2; 16]));
    commit(
        &shared,
        "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, created_at, updated_at) VALUES (?1, 'host', 'bad', ?2, 1, 'active', 'not json', ?3, ?3)",
        params![bad.hex(), format!("ed25519:{}", bad.hex().repeat(2)), crate::time::now_ms()],
    );
    let later = host(&shared, 0xa3, "later", &[]);
    let workers = |v: &Value, key: &str| -> Vec<(String, String, bool)> {
        v[key]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["subject"]["kind"] == "worker")
            .map(|c| (c["subject"]["worker"].as_str().unwrap().to_string(), c["op"].as_str().unwrap().to_string(), c.get("object").is_some()))
            .collect()
    };
    for path in [format!("/api/v1/changes?cursor={cursor}"), format!("/api/v1/changes?cursor={cursor}&kinds=worker")] {
        let (s, v) = get(&app, &path).await;
        assert_eq!(s, StatusCode::OK, "{path}: {v}");
        let got = workers(&v, "changes");
        assert_eq!(got, [(good.hex(), "upsert".into(), true), (bad.hex(), "remove".into(), false), (later.hex(), "upsert".into(), true)], "{path}");
    }
    let (s, v) = get(&app, "/api/v1/snapshot?kinds=worker").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let got: Vec<String> = workers(&v, "items").into_iter().map(|w| w.0).collect();
    assert!(got.contains(&good.hex()) && got.contains(&later.hex()) && !got.contains(&bad.hex()), "{got:?}");
    let said = unreadable_lately();
    let named = |what: &str| said.iter().any(|l| l.starts_with(&format!("worker:{} can't be read, {what} (", bad.hex())));
    assert!(named("sent as a removal") && named("left out of a snapshot"), "{said:?}");
}

/// S1: only the database's own failure fails a page (to be asked again);
/// a value that doesn't read is its subject's.
#[test]
fn only_the_databases_failure_fails_a_page() {
    let busy = rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(5), None);
    assert!(the_databases(&anyhow::Error::from(busy).context("reading a worker")));
    assert!(!the_databases(&serde_json::from_str::<Value>("not json").map_err(anyhow::Error::from).unwrap_err()));
    let conversion = rusqlite::Error::InvalidColumnType(0, "revision".into(), rusqlite::types::Type::Text);
    assert!(!the_databases(&anyhow::Error::from(conversion)));
}

/// N1 (review r1): a feed whose rows are all gone hands out its floor as
/// a snapshot's cursor, never one below it, and goes on from there.
#[tokio::test]
async fn a_feed_never_hands_out_a_cursor_below_its_floor() {
    let shared = Shared::new(at::core());
    for (n, label) in [(0xb1u8, "a"), (0xb2, "b")] {
        host(&shared, n, label, &[]);
    }
    let app = app(&shared, hub_links());
    let had = newest(&shared);
    commit(&shared, "DELETE FROM exec_changes", []);
    commit(&shared, "INSERT OR REPLACE INTO meta (k, v) VALUES (?1, ?2)", params![META_CHANGES_FLOOR, had.to_string()]);
    let (_, snap) = get(&app, "/api/v1/snapshot").await;
    let cursor = Cursor(snap["cursor"].as_str().unwrap().to_string());
    assert_eq!(cursor.parts().unwrap().1, had, "the floor, not 0");
    let (s, v) = get(&app, &format!("/api/v1/changes?cursor={}", cursor.0)).await;
    assert_eq!((s, &v["changes"]), (StatusCode::OK, &json!([])), "{v}");
    let w = host(&shared, 0xb3, "c", &[]);
    let (_, v) = get(&app, &format!("/api/v1/changes?cursor={}", cursor.0)).await;
    assert_eq!(v["changes"][0]["subject"]["worker"], w.hex());
}

/// §21 (M5): a provider and its pools appear in snapshot and changes, and
/// vanish when the provider is revoked.
#[tokio::test]
async fn a_providers_pool_and_provider_appear_in_snapshot_and_changes() {
    let shared = Shared::new(at::core());
    let caps = fixture()["snapshot"][0]["response"]["body"]["items"][2]["object"]["capabilities"].clone();
    let offer = json!([{ "pool": "yard:rex-claude", "template": "rex-claude", "capabilities": caps, "affinity": "docket", "max": 8 }]);
    let at = crate::time::now_ms();
    let pid = "9a".repeat(16);
    commit(&shared, "INSERT INTO exec_pools (name, projects, roles, generation, created_at, updated_at) VALUES ('mac', '[]', '[]', 1, ?1, ?1)", [&at]);
    commit(
        &shared,
        "INSERT INTO exec_providers (provider_id, kind, label, key, enrollment, state, grant_json, pools, created_at, updated_at)
         VALUES (?1, 'yard', 'yard', 'ed25519:00', 1, 'active', ?2, ?3, ?4, ?4)",
        params![pid, r#"{"revision":1,"roles":["reviewer"],"pools":["yard:rex-claude"],"max_slots":0,"trust":"sandbox"}"#, offer.to_string(), at],
    );
    assert_eq!(views::pools(shared.lock().store.conn()).unwrap().len(), 2);
    let app = app(&shared, hub_links());
    let (_, v) = get(&app, "/api/v1/snapshot?kinds=pool,provider").await;
    let subjects: Vec<String> = v["items"].as_array().unwrap().iter().map(|c| key_of(&c["subject"])).collect();
    assert_eq!(subjects, [format!("provider:{pid}"), "pool:mac".to_string(), "pool:yard:rex-claude".to_string()]);
    let cursor = v["cursor"].as_str().unwrap().to_string();
    commit(&shared, "UPDATE exec_providers SET state = 'revoked', updated_at = ?2 WHERE provider_id = ?1", params![pid, at]);
    let (_, ch) = get(&app, &format!("/api/v1/changes?cursor={cursor}&kinds=provider")).await;
    let ops: Vec<(String, String)> = ch["changes"].as_array().unwrap().iter().map(|c| (key_of(&c["subject"]), c["op"].as_str().unwrap().to_string())).collect();
    assert!(ops.contains(&(format!("provider:{pid}"), "remove".into())), "revoked provider emits remove: {ops:?}");
}

// ---- the hint -------------------------------------------------------------------------------

/// §21.4: a hint after a commit that wrote a change row, naming the
/// newest, at most one per gap (1 s here, for margin; 250 ms in `serve`);
/// a commit that writes none sends none.
#[tokio::test]
async fn the_hint_comes_at_most_once_per_gap() {
    let shared = Shared::new(at::core());
    let mut events = shared.lock().events.subscribe();
    tokio::spawn(hints_every(shared.clone(), Duration::from_secs(1)));
    tokio::time::sleep(Duration::from_millis(50)).await;
    let got = |events: &mut tokio::sync::broadcast::Receiver<Value>| {
        let mut out = Vec::new();
        while let Ok(v) = events.try_recv() {
            out.push(v);
        }
        out
    };
    assert!(got(&mut events).is_empty(), "nothing at start");

    // A burst of five commits: one hint, for the newest.
    for n in 0..5u8 {
        host(&shared, 0x80 + n, &format!("w{n}"), &[]);
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(got(&mut events), [hint(newest(&shared))]);

    // Another within the gap waits for its end, then comes alone.
    host(&shared, 0x90, "late", &[]);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(got(&mut events).is_empty(), "still inside the gap");
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(got(&mut events), [hint(newest(&shared))]);

    // A write with no change row: no hint.
    commit(&shared, "UPDATE exec_workers SET last_seen_at = ?2 WHERE worker_id = ?1", params![at::WORKER, crate::time::now_ms()]);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(got(&mut events).is_empty());
}

/// §21.3, §21.4, §21.7 (M4-G, r2-N3): `effect` and `lineage` subjects are
/// served end-to-end on `/api/v1/snapshot` (in kind order after `docket`, with
/// the 7-day settled rule for effects, non-ended rule for lineages, `docket=`
/// filtering, and pagination tokens) and on `/api/v1/changes` (full
/// `EffectView` and `LineageView`, collapsing repeated updates, worker label
/// renames propagating to lineages, and unreadable checkpoint manifests sent as
/// removals without failing the page).
#[tokio::test]
async fn effect_and_lineage_subjects_flow_through_snapshot_and_changes() {
    let (mut core, _dir) = on_disk("m4-feed");
    let now = "2026-12-13T12:00:00.000Z";
    core.clock = Arc::new(FakeClock::at(now));
    let shared = Shared::new(core);
    let w = host(&shared, 0x44, "mini", &[]);
    let app = app(&shared, hub_links());

    let e_live = "5ff69b3ad5bb7e468bc7b922752f60d2";
    let e_recent = "6ff69b3ad5bb7e468bc7b922752f60d2";
    let e_old = "7ff69b3ad5bb7e468bc7b922752f60d2";
    let payload = "sha256:fec2b2151c6e1d02eb51d310fcd29a0f6ffa209a7bbb1cf0b454c0c9c0099986";
    let receipt = r#"{"kind":"pr","number":88,"url":"https://github.com/acme/api/pull/88","reused":false}"#;

    // Seed three effects: one unsettled (D-40), one settled 2 days ago (D-40), one settled 20 days ago (D-41).
    commit(
        &shared,
        "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, revision, created_at, updated_at)
         VALUES (?1, 'build:D-40:open:pr:wh/D-40:v1', 'build', 'pr_create', 'D-40', 'acme/api', 'acme/api#88', ?2, 'proposed', 1, ?3, ?3)",
        params![e_live, payload, now],
    );
    commit(
        &shared,
        "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, receipt, revision, created_at, updated_at, settled_at)
         VALUES (?1, 'build:D-40:open:push:wh/D-40:v1', 'build', 'push', 'D-40', 'acme/api', 'acme/api refs/heads/wh/D-40', ?2, 'confirmed', ?3, 2, '2026-12-11T10:00:00.000Z', '2026-12-11T10:05:00.000Z', '2026-12-11T10:05:00.000Z')",
        params![e_recent, payload, receipt],
    );
    commit(
        &shared,
        "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, receipt, revision, created_at, updated_at, settled_at)
         VALUES (?1, 'build:D-41:open:pr:wh/D-41:v1', 'build', 'pr_create', 'D-41', 'acme/api', 'acme/api#12', ?2, 'confirmed', ?3, 2, '2026-11-20T10:00:00.000Z', '2026-11-20T10:05:00.000Z', '2026-11-20T10:05:00.000Z')",
        params![e_old, payload, receipt],
    );

    // Seed two lineages: one live on `mbp` (D-40), one ended (D-41).
    commit(
        &shared,
        "INSERT INTO exec_lineages (lineage, repo, docket, worker_id, generation, state, revision, created_at, updated_at)
         VALUES ('build:D-40', 'acme/api', 'D-40', ?1, 1, 'live', 1, ?2, ?2)",
        params![w.hex(), now],
    );
    commit(
        &shared,
        "INSERT INTO exec_lineages (lineage, repo, docket, worker_id, generation, state, revision, created_at, updated_at)
         VALUES ('build:D-41', 'acme/api', 'D-41', ?1, 1, 'ended', 2, ?2, ?2)",
        params![w.hex(), now],
    );

    // Snapshot of effects + lineages across 1-item pages verifies kind order,
    // 7-day settled filter, non-ended lineage filter, and pagination tokens.
    let mut items = Vec::new();
    let mut page_tok: Option<String> = None;
    let mut cursor = String::new();
    loop {
        let uri = match &page_tok {
            None => "/api/v1/snapshot?kinds=effect,lineage&limit=1".to_string(),
            Some(tok) => format!("/api/v1/snapshot?kinds=effect,lineage&limit=1&page={}", crate::enc(tok)),
        };
        let (st, v) = get(&app, &uri).await;
        assert_eq!(st, StatusCode::OK, "{uri}: {v}");
        if cursor.is_empty() {
            cursor = v["cursor"].as_str().unwrap().to_string();
        } else {
            assert_eq!(v["cursor"].as_str(), Some(cursor.as_str()));
        }
        items.extend(v["items"].as_array().cloned().unwrap_or_default());
        page_tok = v["page"].as_str().map(str::to_string);
        if page_tok.is_none() {
            break;
        }
    }
    let keys: Vec<String> = items.iter().map(|i| key_of(&i["subject"])).collect();
    assert_eq!(keys, [format!("effect:{e_live}"), format!("effect:{e_recent}"), "lineage:build:D-40".to_string()]);
    assert_eq!(items[0]["object"]["state"], "proposed");
    assert_eq!(items[0]["object"]["permitted"], json!(["authorize", "deny"]));
    assert_eq!(items[2]["object"]["label"], "mini");
    assert_eq!(items[2]["object"]["state"], "live");

    // `docket=D-41` returns D-41's old settled effect, still excluding its ended lineage.
    let (st, v) = get(&app, "/api/v1/snapshot?kinds=effect,lineage&docket=D-41").await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let d41_keys: Vec<String> = v["items"].as_array().unwrap().iter().map(|i| key_of(&i["subject"])).collect();
    assert_eq!(d41_keys, [format!("effect:{e_old}")]);

    // Mutate the effect twice (collapses to one change) and rename the worker (propagates to lineage).
    commit(&shared, "UPDATE exec_effects SET state = 'authorized', revision = 2, updated_at = ?2 WHERE effect_id = ?1", params![e_live, now]);
    commit(&shared, "UPDATE exec_effects SET state = 'unknown', sends = 1, revision = 3, updated_at = ?2 WHERE effect_id = ?1", params![e_live, now]);
    commit(&shared, "UPDATE exec_workers SET label = 'mini-pro', updated_at = ?2 WHERE worker_id = ?1", params![w.hex(), now]);

    let (st, v) = get(&app, &format!("/api/v1/changes?cursor={cursor}&kinds=effect,lineage&docket=D-40")).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let chs = v["changes"].as_array().unwrap();
    assert_eq!(chs.len(), 2, "collapsed effect + renamed-worker lineage: {v}");
    assert_eq!(key_of(&chs[0]["subject"]), format!("effect:{e_live}"));
    assert_eq!((chs[0]["op"].as_str(), chs[0]["revision"].as_u64(), chs[0]["object"]["state"].as_str()), (Some("upsert"), Some(3), Some("unknown")));
    assert_eq!(key_of(&chs[1]["subject"]), "lineage:build:D-40");
    assert_eq!((chs[1]["op"].as_str(), chs[1]["object"]["label"].as_str()), (Some("upsert"), Some("mini-pro")));

    // Ending the lineage emits an upsert with state `ended` on `/changes`, and omits it from `/snapshot`.
    let next_cursor = v["next"].as_str().unwrap().to_string();
    commit(&shared, "UPDATE exec_lineages SET state = 'ended', revision = 2, updated_at = ?1 WHERE lineage = 'build:D-40'", [now]);
    let (st, v) = get(&app, &format!("/api/v1/changes?cursor={next_cursor}&kinds=lineage")).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["changes"][0]["op"], "upsert");
    assert_eq!(v["changes"][0]["object"]["state"], "ended");
    let (st, snap) = get(&app, "/api/v1/snapshot?kinds=lineage").await;
    assert_eq!(st, StatusCode::OK, "{snap}");
    assert_eq!(snap["items"], json!([]));
}
