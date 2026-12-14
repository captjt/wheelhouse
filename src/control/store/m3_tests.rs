//! M3's storage (docs/fleet-v2.md §18.12, §19.5, §21.5–§21.7, §29.2's
//! M3-A row): the change feed's triggers, V8's widened CHECK, the columns
//! and their plumbing, and the store-instance check.

use super::tests::{AT, attempt_on, fixtures, rid, run_on, scratch, store, wid, worker_row};
use super::*;
use crate::execution::binding::BindingState;
use crate::execution::placement::Stage;
use crate::execution::state::{AttemptPhase, RunStatus};
use crate::execution::transition::AttemptKind;

/// One change row: its subject, revision, op and docket.
type Change = (String, i64, String, Option<String>);

fn max_seq(c: &Connection) -> i64 {
    c.query_row("SELECT COALESCE(MAX(seq), 0) FROM exec_changes", [], |r| r.get(0)).unwrap()
}

/// The change rows written after `seq`, in order.
fn after(c: &Connection, seq: i64) -> Vec<Change> {
    let mut st = c.prepare("SELECT subject, revision, op, docket FROM exec_changes WHERE seq > ?1 ORDER BY seq").unwrap();
    st.query_map([seq], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap().map(Result::unwrap).collect()
}

/// What `f` writes to the feed.
fn writes(c: &Connection, f: impl FnOnce(&Connection)) -> Vec<Change> {
    let seq = max_seq(c);
    f(c);
    after(c, seq)
}

fn up(subject: &str, revision: i64, docket: Option<&str>) -> Change {
    (subject.to_string(), revision, "upsert".to_string(), docket.map(str::to_string))
}

fn exec(c: &Connection, sql: &str) {
    c.execute_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn worker_revision(c: &Connection, w: WorkerId) -> i64 {
    c.query_row("SELECT revision FROM exec_workers WHERE worker_id = ?1", [w.hex()], |r| r.get(0)).unwrap()
}

/// A host worker, with its grant, as an enrollment writes one.
fn host(c: &Connection, w: WorkerId, label: &str, grant: &str) {
    c.execute(
        "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, created_at, updated_at) VALUES (?1, 'host', ?2, ?3, 1, 'active', ?4, ?5, ?5)",
        params![w.hex(), label, format!("ed25519:{}", w.hex().repeat(2)), grant, AT],
    )
    .unwrap();
}

/// §21.7, M3r1-B1: the run row and every row below it that its object
/// shows (attempts, bindings, allocations) write the run's change row, and
/// the worker's they charge (r2-N3), at their own revisions. None of them
/// touches `exec_runs.revision`, so `put_run_moved`'s compare still holds.
/// A write of the same value writes nothing.
#[test]
fn a_run_and_every_row_below_it_write_change_rows_and_never_touch_its_revision() {
    let s = store();
    let c = s.conn();
    let w = wid(5);
    worker_row(c, w);
    let (r, a) = (rid(1), AttemptRef { run: rid(1), n: 1 });
    let (run_key, worker_key) = (format!("run:{r}"), format!("worker:{w}"));
    let run1 = up(&run_key, 1, Some("D-1"));
    let wk = |c: &Connection| up(&worker_key, worker_revision(c, w), None);

    assert_eq!(
        writes(c, |c| {
            run_on(c, r, "D-1", None).unwrap();
        }),
        std::slice::from_ref(&run1),
        "a new run"
    );
    assert_eq!(writes(c, |c| attempt_on(c, r, 1, w, AttemptKind::Embedded, AttemptPhase::Offered, Some("folder:/x")).unwrap()), [run1.clone(), wk(c)], "a new attempt");

    // An observation flips: the run's object changes, its revision doesn't.
    let flip = |c: &Connection, at: &str| {
        c.execute("UPDATE exec_attempts SET obs_quality = 'unreachable', obs_reason = 'unreachable', obs_at = ?3 WHERE run_id = ?1 AND n = ?2", params![r.hex(), 1, at]).unwrap();
    };
    assert_eq!(writes(c, |c| flip(c, AT)), [run1.clone(), wk(c)], "an observation");
    assert_eq!(writes(c, |c| flip(c, "2026-12-12T18:05:00.000Z")), [], "the same observation, later: no row (§21.1)");

    // A binding: made, then live, then live again.
    let b = BindingId(new_id());
    let nb = NewBinding {
        binding_id: b,
        attempt: a,
        generation: 1,
        worker_id: w,
        instance: "rex-1",
        session: None,
        window: None,
        block: None,
        label: "D-1",
        agent_session: None,
        activation: ActivationMode::Required,
        correlation: Some(CorrelationId(new_id())),
        state: BindingState::Pending,
        at: AT,
    };
    assert_eq!(writes(c, |c| insert_binding(c, &nb).unwrap()), std::slice::from_ref(&run1), "a new binding");
    assert_eq!(writes(c, |c| set_binding_state(c, b, BindingState::Live, AT).unwrap()), std::slice::from_ref(&run1), "a binding's state");
    assert_eq!(writes(c, |c| set_binding_state(c, b, BindingState::Live, AT).unwrap()), [], "the same state");

    // Allocations: offered, the same again, claimed, released.
    let slot = slot_class(w);
    assert_eq!(writes(c, |c| allocate(c, a, &slot, 1, "provisional", AT).unwrap()), [run1.clone(), wk(c)], "an allocation");
    assert_eq!(writes(c, |c| allocate(c, a, &slot, 1, "provisional", AT).unwrap()), [], "the same allocation");
    assert_eq!(writes(c, |c| allocate(c, a, &slot, 1, "claimed", AT).unwrap()), [run1.clone(), wk(c)], "claimed");
    assert_eq!(
        writes(c, |c| {
            release_allocations(c, a, AT).unwrap();
        }),
        [run1.clone(), wk(c)],
        "released"
    );

    // The attempt's own edge: its revision moves, the run's doesn't.
    let was = attempt(c, a).unwrap().unwrap();
    let now = AttemptRow { phase: AttemptPhase::Reserved, ..was.clone() };
    assert_eq!(writes(c, |c| drop(put_attempt(c, &was, &now, AT).unwrap())), [run1.clone(), wk(c)], "an attempt's edge");

    // Through all of that, the run stayed at revision 1: put_run's compare holds.
    let was = run(c, r).unwrap().unwrap();
    assert_eq!(was.revision, 1);
    let now = RunRow { status: RunStatus::Placing, ..was.clone() };
    let mut next = None;
    assert_eq!(writes(c, |c| next = Some(put_run(c, &was, &now, AT).unwrap())), [up(&run_key, 2, Some("D-1"))], "the run's own change");
    assert_eq!(next.unwrap().revision, 2);
    let again = RunRow { status: RunStatus::Starting, ..was.clone() };
    assert!(put_run(c, &was, &again, AT).is_err(), "a stale write is still refused");
    assert_eq!(writes(c, |c| drop(put_run(c, &run(c, r).unwrap().unwrap(), &run(c, r).unwrap().unwrap(), AT).unwrap())), [], "no change, no revision, no row");
}

/// §21.7: a worker's column trigger raises its revision and writes its row
/// on a change to a column a client shows, once per change; its heartbeat
/// and the rest of a register write nothing. A revoke is a removal, and so
/// is the worker's row its attempt writes afterwards.
#[test]
fn a_worker_row_per_watched_column_and_none_for_its_heartbeat() {
    let s = store();
    let c = s.conn();
    let w = wid(5);
    host(c, w, "mbp", r#"{"revision":1,"roles":["agent"],"max_slots":4,"trust":"owner"}"#);
    let key = format!("worker:{w}");
    assert_eq!(worker_revision(c, w), 1);
    let cases = [
        ("state", "'draining'"),
        ("grant_json", r#"'{"revision":2,"roles":["agent"],"max_slots":4,"trust":"owner"}'"#),
        ("label", "'mini'"),
        ("enrollment", "2"),
        ("key", &format!("'ed25519:{}'", "cd".repeat(32))),
        ("capabilities", "'{}'"),
        ("obs_quality", "'stale'"),
        ("minor", "1"),
    ];
    for (i, (col, v)) in cases.iter().enumerate() {
        let set = format!("UPDATE exec_workers SET {col} = {v}, updated_at = '2026-12-12T18:05:00.000Z' WHERE worker_id = '{}'", w.hex());
        let want = 2 + i as i64;
        assert_eq!(writes(c, |c| exec(c, &set)), [up(&key, want, None)], "{col}");
        assert_eq!(worker_revision(c, w), want, "{col} raised the revision");
        assert_eq!(writes(c, |c| exec(c, &set)), [], "{col} again: the same value");
        assert_eq!(worker_revision(c, w), want);
    }
    for (col, v) in [
        ("last_seen_at", "'2026-12-12T18:06:00.000Z'"),
        ("connection", "7"),
        ("session_id", "'s1'"),
        ("inventory_rev", "9"),
        ("commands_acked", "3"),
        ("boot_id", "'b1'"),
        ("updated_at", "'2026-12-12T18:07:00.000Z'"),
    ] {
        assert_eq!(writes(c, |c| exec(c, &format!("UPDATE exec_workers SET {col} = {v} WHERE worker_id = '{}'", w.hex()))), [], "{col}: untracked (§21.1)");
    }
    let revoked = writes(c, |c| exec(c, &format!("UPDATE exec_workers SET state = 'revoked' WHERE worker_id = '{}'", w.hex())));
    assert_eq!(revoked, [(key.clone(), 10, "remove".to_string(), None)], "a revoke removes it");
    // An attempt on it afterwards (A3 or A22 at the revoke) keeps it removed.
    run_on(c, rid(1), "D-1", None).unwrap();
    let rows = writes(c, |c| attempt_on(c, rid(1), 1, w, AttemptKind::Remote, AttemptPhase::Offered, Some("git:acme/api:isolated:x")).unwrap());
    assert_eq!(rows[1], (key, 10, "remove".to_string(), None));
}

/// §19.5, §21.7, r2-N3: a pool writes its row when made, changed and
/// removed; a member's state or grant writes a row for each pool in its
/// grant before or after; nothing else of a member's does.
#[test]
fn a_pool_row_per_change_and_per_members_state_or_grant() {
    let s = store();
    let c = s.conn();
    let pool = |name: &str| format!("INSERT INTO exec_pools (name, generation, created_at, updated_at) VALUES ('{name}', 1, '{AT}', '{AT}')");
    assert_eq!(writes(c, |c| exec(c, &pool("mac"))), [up("pool:mac", 1, None)]);
    exec(c, &pool("gpu"));
    let describe = "UPDATE exec_pools SET description = 'Macs', updated_at = '2026-12-12T18:05:00.000Z' WHERE name = 'mac'";
    assert_eq!(writes(c, |c| exec(c, describe)), [up("pool:mac", 2, None)]);
    assert_eq!(writes(c, |c| exec(c, describe)), [], "the same description");
    assert_eq!(writes(c, |c| exec(c, "UPDATE exec_pools SET updated_at = 'x' WHERE name = 'mac'")), []);

    // A member joins by its grant, at enrollment.
    let w = wid(5);
    let joined = writes(c, |c| host(c, w, "mbp", r#"{"revision":1,"roles":["agent"],"pools":["mac"],"max_slots":4,"trust":"owner"}"#));
    assert_eq!(joined, [up(&format!("worker:{w}"), 1, None), up("pool:mac", 2, None)]);
    // Its state: the worker's row and its pool's.
    let set = |col: &str, v: &str| format!("UPDATE exec_workers SET {col} = {v} WHERE worker_id = '{}'", w.hex());
    assert_eq!(writes(c, |c| exec(c, &set("state", "'draining'"))), [up(&format!("worker:{w}"), 2, None), up("pool:mac", 2, None)]);
    // Its observation: the worker's row only.
    assert_eq!(writes(c, |c| exec(c, &set("obs_quality", "'stale'"))), [up(&format!("worker:{w}"), 3, None)]);
    // A grant moving it from mac to gpu: both pools.
    let mut moved = writes(c, |c| exec(c, &set("grant_json", r#"'{"revision":2,"roles":["agent"],"pools":["gpu"],"max_slots":4,"trust":"owner"}'"#)));
    assert_eq!(moved.remove(0), up(&format!("worker:{w}"), 4, None));
    moved.sort();
    assert_eq!(moved, [up("pool:gpu", 1, None), up("pool:mac", 2, None)]);
    // A grant that isn't JSON names no pool, and never stops a write to its worker.
    let other = wid(6);
    host(c, other, "odd", "not json");
    assert_eq!(writes(c, |c| exec(c, &format!("UPDATE exec_workers SET state = 'revoked' WHERE worker_id = '{}'", other.hex()))).len(), 1);
    // A pool removed, at the clock's time (review r1's nit).
    let gone = writes(c, |c| assert!(delete_pool(c, "mac", "2026-12-13T11:00:00.000Z").unwrap()));
    assert_eq!(gone, [("pool:mac".to_string(), 2, "remove".to_string(), None)]);
    let at: String = c.query_row("SELECT at FROM exec_changes ORDER BY seq DESC LIMIT 1", [], |r| r.get(0)).unwrap();
    assert_eq!(at, "2026-12-13T11:00:00.000Z");
    assert!(!delete_pool(c, "mac", AT).unwrap(), "no such pool");
}

/// A provider's column trigger, as a worker's (§21.7; its routes are M5's).
#[test]
fn a_provider_row_per_watched_column() {
    let s = store();
    let c = s.conn();
    let p = "9a".repeat(16);
    let made = writes(c, |c| {
        exec(
            c,
            &format!(
                "INSERT INTO exec_providers (provider_id, kind, label, key, enrollment, state, grant_json, created_at, updated_at) VALUES ('{p}', 'yard', 'yard', 'ed25519:00', 1, 'active', '{{}}', '{AT}', '{AT}')"
            ),
        )
    });
    assert_eq!(made, [up(&format!("provider:{p}"), 1, None)]);
    assert_eq!(writes(c, |c| exec(c, &format!("UPDATE exec_providers SET pools = '[]' WHERE provider_id = '{p}'"))), [up(&format!("provider:{p}"), 2, None)]);
    assert_eq!(writes(c, |c| exec(c, &format!("UPDATE exec_providers SET session_id = 's', connection = 2 WHERE provider_id = '{p}'"))), []);
    let gone = writes(c, |c| exec(c, &format!("UPDATE exec_providers SET state = 'revoked' WHERE provider_id = '{p}'")));
    assert_eq!(gone, [(format!("provider:{p}"), 3, "remove".to_string(), None)]);
}

/// r2-call1: V8's CHECK holds a superseded attempt as it holds a lost one,
/// and refuses any other held end (a NULL outcome included, as M1's `IS`
/// did), on a new store and on one whose `exec_attempts` was rebuilt.
#[test]
fn v8s_widened_check_holds_a_superseded_attempt_on_a_new_store_and_a_rebuilt_one() {
    fn check(c: &Connection, what: &str) {
        let w = wid(77);
        host(c, w, "check", r#"{"revision":1,"roles":["agent"],"max_slots":4,"trust":"owner"}"#);
        run_on(c, rid(90), "D-90", None).unwrap();
        attempt_on(c, rid(90), 1, w, AttemptKind::Remote, AttemptPhase::Unknown, Some("git:acme/api:isolated:x")).unwrap();
        let hold = |phase: &str, outcome: Option<&str>| {
            let r = c.execute("UPDATE exec_attempts SET phase = ?2, outcome = ?3, held = 1 WHERE run_id = ?1 AND n = 1", params![rid(90).hex(), phase, outcome]);
            c.execute("UPDATE exec_attempts SET held = 0 WHERE run_id = ?1 AND n = 1", [rid(90).hex()]).unwrap();
            r.is_ok()
        };
        for ok in ["superseded", "lost"] {
            assert!(hold("ended", Some(ok)), "{what}: an attempt ended {ok} is held");
        }
        for no in ["exited", "completed", "failed", "canceled", "not_started"] {
            assert!(!hold("ended", Some(no)), "{what}: an attempt ended {no} isn't held");
        }
        assert!(!hold("ended", None), "{what}: no outcome, no hold");
        assert!(!hold("unknown", Some("superseded")), "{what}: only an ended attempt is held");
        let sql: String = c.query_row("SELECT sql FROM sqlite_master WHERE name = 'exec_attempts'", [], |r| r.get(0)).unwrap();
        assert!(sql.contains("outcome IS 'superseded'") && sql.contains("first_enrollment INTEGER"), "{what}: {sql}");
    }
    check(store().conn(), "a new store");

    // An M1 store: its old CHECK, rebuilt at open.
    let d = scratch("v8");
    let path = d.join("wheelhouse.db");
    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(&std::fs::read_to_string(fixtures().join("m1.sql")).unwrap()).unwrap();
        let sql: String = c.query_row("SELECT sql FROM sqlite_master WHERE name = 'exec_attempts'", [], |r| r.get(0)).unwrap();
        assert!(sql.contains("outcome IS 'lost'))") && !sql.contains("superseded"), "the fixture has M1's CHECK");
        // M1's CHECK refuses a held supersede.
        let refused = c.execute("UPDATE exec_attempts SET outcome = 'superseded' WHERE held = 1", []);
        assert!(refused.is_err(), "M1 refused it");
    }
    let s = crate::store::Store::open(&path).unwrap();
    // The held attempt the fixture has (marked lost, V8) is still held.
    let lost = attempt(s.conn(), AttemptRef { run: rid(20), n: 1 }).unwrap().unwrap();
    assert!(lost.held && lost.outcome == Some(Outcome::Lost));
    s.conn().execute("UPDATE exec_attempts SET outcome = 'superseded' WHERE run_id = ?1 AND n = 1", [rid(20).hex()]).unwrap();
    check(s.conn(), "a rebuilt store");
    let fks: i64 = s.conn().query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| r.get(0)).unwrap();
    assert_eq!(fks, 0, "every binding still has its attempt");
}

/// §18.12's backfills and meta keys, on M1's store with runs in every
/// phase: a key row per keyed worker, `first_enrollment`, a place in the
/// queue for each queued run, and meta that a second open keeps.
#[test]
fn migrate_m3_backfills_an_older_store_and_a_second_open_keeps_it() {
    let d = scratch("backfill");
    let path = d.join("wheelhouse.db");
    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(&std::fs::read_to_string(fixtures().join("m1.sql")).unwrap()).unwrap();
        // A queued run, and a run with a Git spec, as an older store may have.
        c.execute("UPDATE exec_runs SET status = 'queued', current_n = NULL, queue_since = ?2 WHERE run_id = ?1", params![rid(1).hex(), "2026-12-12T18:00:00.000Z"]).unwrap();
        c.execute(
            "UPDATE exec_runs SET spec = ?2 WHERE run_id = ?1",
            params![rid(2).hex(), r#"{"workspace":{"kind":"git","repo":"acme/api","head":"0000000000000000000000000000000000000000","mode":"isolated"},"priority":"background"}"#],
        )
        .unwrap(); // A spec that isn't JSON never stops the migration: it's left without a project.
        c.execute("UPDATE exec_runs SET spec = 'not json' WHERE run_id = ?1", [rid(4).hex()]).unwrap();
    }
    let meta = |c: &Connection, k: &str| -> Option<String> { c.query_row("SELECT v FROM meta WHERE k = ?1", [k], |r| r.get(0)).optional().unwrap() };
    let (m3_at, epoch) = {
        let s = crate::store::Store::open(&path).unwrap();
        let c = s.conn();
        let keys: Vec<(String, i64, String, Option<String>)> = c
            .prepare("SELECT worker_id, enrollment, key, retired_at FROM exec_worker_keys")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let w = worker(c, WorkerId::parse("5f0c2a9be1d84f7aa0c3e6d1b2f49a77").unwrap()).unwrap().unwrap();
        assert_eq!(keys, [(w.worker_id.hex(), 1, w.key.clone().unwrap(), None)], "the key it holds, by enrollment");
        let unset: i64 = c.query_row("SELECT COUNT(*) FROM exec_attempts WHERE first_enrollment IS NOT enrollment", [], |r| r.get(0)).unwrap();
        assert_eq!(unset, 0, "first_enrollment is the enrollment that reserved it");
        let queued = run(c, rid(1)).unwrap().unwrap();
        let rowid: i64 = c.query_row("SELECT rowid FROM exec_runs WHERE run_id = ?1", [rid(1).hex()], |r| r.get(0)).unwrap();
        assert_eq!((queued.queue_seq, queued.queued_at.as_deref()), (Some(rowid as u64), Some("2026-12-12T18:00:00.000Z")));
        let placing = run(c, rid(3)).unwrap().unwrap();
        let placing_rowid: i64 = c.query_row("SELECT rowid FROM exec_runs WHERE run_id = ?1", [rid(3).hex()], |r| r.get(0)).unwrap();
        assert_eq!(placing.queue_seq, Some(placing_rowid as u64), "every run that hasn't ended takes a place (review r1, item 3)");
        let ended: i64 = c.query_row("SELECT COUNT(*) FROM exec_runs WHERE status = 'ended' AND queue_seq IS NOT NULL", [], |r| r.get(0)).unwrap();
        assert_eq!(ended, 0, "an ended run takes none");
        let git = run(c, rid(2)).unwrap().unwrap();
        assert_eq!((git.project.as_deref(), git.priority), (Some("repo:acme/api"), Some(crate::execution::spec::Priority::Background)));
        let odd: (Option<String>, Option<String>) =
            c.query_row("SELECT project, priority FROM exec_runs WHERE run_id = ?1", [rid(4).hex()], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(odd, (None, None));
        let max: i64 = c.query_row("SELECT MAX(queue_seq) FROM exec_runs", [], |r| r.get(0)).unwrap();
        assert_eq!(meta(c, META_QUEUE_SEQ), Some(max.to_string()), "the next run enters after every old one");
        let epoch = meta(c, META_CHANGES_EPOCH).unwrap();
        assert!(epoch.len() == 16 && epoch.bytes().all(|b| b.is_ascii_hexdigit()), "{epoch}");
        (meta(c, META_M3_AT).unwrap(), epoch)
    };
    let s = crate::store::Store::open(&path).unwrap();
    assert_eq!((meta(s.conn(), META_M3_AT).unwrap(), meta(s.conn(), META_CHANGES_EPOCH).unwrap()), (m3_at, epoch), "kept at the second open");
}

/// R1 gives a run its project, priority, origin and place in the queue;
/// `put_run_moved` writes the queue's stage and place (R5 sets a new one,
/// R4 keeps it, §27.2).
#[test]
fn a_run_keeps_its_project_priority_origin_and_place_in_the_queue() {
    let s = store();
    let c = s.conn();
    run_on(c, rid(1), "D-1", None).unwrap();
    let a = run(c, rid(1)).unwrap().unwrap();
    assert_eq!(
        (a.project.as_deref(), a.priority, a.queue_seq, a.queued_at.as_deref()),
        (Some("folder:/Users/you/git/api"), Some(crate::execution::spec::Priority::Interactive), Some(1), Some(AT))
    );
    let st = a.state(vec![]);
    assert_eq!((st.project.as_deref(), st.priority), (Some("folder:/Users/you/git/api"), Some(crate::execution::spec::Priority::Interactive)), "RunState shows them (§28.2)");
    let sp = super::tests::spec(None);
    let d = Digest::of(b"x");
    let w = wid(9);
    insert_run(
        c,
        &NewRun {
            run_id: rid(2),
            docket: "D-1",
            spec: &sp,
            spec_bytes: "{}",
            spec_digest: &d,
            policy: "{}",
            principal: "owner",
            origin: "api",
            made_docket: false,
            parent_run: None,
            at: AT,
            project: Some("repo:acme/api"),
            origin_worker: Some(w),
        },
    )
    .unwrap();
    let b = run(c, rid(2)).unwrap().unwrap();
    assert_eq!((b.project.as_deref(), b.origin_worker, b.queue_seq), (Some("repo:acme/api"), Some(w), Some(2)));

    // A wait with its stage, then a new place (R5).
    let now = RunRow {
        queue: Some(Queue { code: ReasonCode::NoCapacity, text: "Waiting · no free slot".into(), since: AT.into(), stage: Some(Stage::Capacity) }),
        queue_seq: Some(next_queue_seq(c).unwrap()),
        queued_at: Some("2026-12-12T18:09:00.000Z".into()),
        ..b.clone()
    };
    put_run(c, &b, &now, AT).unwrap();
    let back = run(c, rid(2)).unwrap().unwrap();
    assert_eq!(back.queue.as_ref().and_then(|q| q.stage), Some(Stage::Capacity));
    assert_eq!((back.queue_seq, back.queued_at.as_deref()), (Some(3), Some("2026-12-12T18:09:00.000Z")));
    assert_eq!(back.state(vec![]).queue.and_then(|q| q.stage), Some(Stage::Capacity), "QueueReason.stage reads it");
}

/// The allocation helpers (§18.7, §18.9): a class's charge counts what
/// isn't released; A16 releases one class; a revoke finds the held.
#[test]
fn charges_count_every_allocation_not_released() {
    let s = store();
    let c = s.conn();
    let w = wid(5);
    worker_row(c, w);
    for i in 1..=3u8 {
        run_on(c, rid(i), &format!("D-{i}"), None).unwrap();
        attempt_on(c, rid(i), 1, w, AttemptKind::Embedded, AttemptPhase::Offered, Some(&format!("folder:/{i}"))).unwrap();
    }
    let a = |i: u8| AttemptRef { run: rid(i), n: 1 };
    let (slot, claude) = (slot_class(w), permit_class("claude"));
    assert_eq!(claude, "permit:claude");
    assert_eq!(pool_class(crate::execution::ids::ProviderId(Id128::from_bytes([1; 16])), "yard:rex"), format!("pool:{}:yard:rex", "01".repeat(16)));
    allocate(c, a(1), &slot, 1, "provisional", AT).unwrap();
    allocate(c, a(2), &slot, 2, "claimed", AT).unwrap();
    allocate(c, a(2), &claude, 1, "claimed", AT).unwrap();
    allocate(c, a(3), &slot, 4, "released", AT).unwrap();
    assert_eq!(charged(c, &slot).unwrap(), 3, "provisional and claimed charge; released doesn't");
    assert_eq!(charges(c).unwrap(), [(slot.clone(), 3), (claude.clone(), 1)].into());
    // A16: the slot goes, the permit stays.
    assert_eq!(release_class(c, a(2), &slot, AT).unwrap(), 1);
    assert_eq!((charged(c, &slot).unwrap(), charged(c, &claude).unwrap()), (1, 1));
    let listed = allocations_of(c, rid(2)).unwrap();
    assert_eq!(listed.iter().map(|x| (x.class.as_str(), x.state.as_str())).collect::<Vec<_>>(), [(claude.as_str(), "claimed"), (slot.as_str(), "released")]);
    // Held attempts on a worker: what a revoke releases.
    c.execute("UPDATE exec_attempts SET phase = 'ended', outcome = 'superseded', held = 1 WHERE run_id = ?1", [rid(1).hex()]).unwrap();
    assert_eq!(held_on_worker(c, w).unwrap(), [a(1)]);
    assert!(release_held(c, a(1), AT).unwrap());
    assert_eq!(charged(c, &slot).unwrap(), 0);
    assert_eq!(held_on_worker(c, w).unwrap(), []);
}

/// §21.5, M3r1-S14: a store copied from elsewhere isn't the one the file
/// beside it names, so its feed starts a new epoch and its authority rises
/// before anything is served; `Store::restore_from` does the same, said.
#[test]
fn a_copied_store_rotates_its_epoch_and_raises_its_authority() {
    let meta = |s: &crate::store::Store, k: &str| s.meta_get(k).unwrap();
    let d = scratch("instance");
    let path = d.join("wheelhouse.db");
    let beside = d.join(STORE_INSTANCE_FILE);
    let (epoch, instance) = {
        let s = crate::store::Store::open(&path).unwrap();
        let instance = meta(&s, META_STORE_INSTANCE).unwrap();
        assert_eq!(instance.len(), 32);
        assert_eq!(std::fs::read_to_string(&beside).unwrap().trim(), instance, "a copy beside it");
        assert_eq!(authority(s.conn()).unwrap(), 1);
        (meta(&s, META_CHANGES_EPOCH).unwrap(), instance)
    };
    {
        let s = crate::store::Store::open(&path).unwrap();
        assert_eq!((meta(&s, META_CHANGES_EPOCH).unwrap(), meta(&s, META_STORE_INSTANCE).unwrap()), (epoch.clone(), instance.clone()), "the same store: kept");
        assert_eq!(authority(s.conn()).unwrap(), 1);
    }
    // The same database, copied into another folder: no file there names it.
    let other = scratch("instance-copy");
    std::fs::copy(&path, other.join("wheelhouse.db")).unwrap();
    let (copied_epoch, copied) = {
        let s = crate::store::Store::open(&other.join("wheelhouse.db")).unwrap();
        let e = meta(&s, META_CHANGES_EPOCH).unwrap();
        assert_ne!(e, epoch, "a new epoch: every client's cursor is stale");
        assert_eq!(authority(s.conn()).unwrap(), 2, "the authority rises");
        let i = meta(&s, META_STORE_INSTANCE).unwrap();
        assert_ne!(i, instance);
        assert_eq!(std::fs::read_to_string(other.join(STORE_INSTANCE_FILE)).unwrap().trim(), i);
        (e, i)
    };
    {
        let s = crate::store::Store::open(&other.join("wheelhouse.db")).unwrap();
        assert_eq!((meta(&s, META_CHANGES_EPOCH).unwrap(), meta(&s, META_STORE_INSTANCE).unwrap(), authority(s.conn()).unwrap()), (copied_epoch, copied, 2), "and then it's kept");
    }
    // `wh store restore`: the backup put in place, rotated, said.
    let keep = scratch("instance-backup");
    let backup = keep.join("backup.db");
    std::fs::copy(&path, &backup).unwrap();
    let restored = crate::store::Store::restore_from(&backup, &path).unwrap();
    let s = crate::store::Store::open(&path).unwrap();
    assert_ne!(restored.epoch, epoch);
    assert_eq!(
        (meta(&s, META_CHANGES_EPOCH).unwrap(), meta(&s, META_STORE_INSTANCE).unwrap(), authority(s.conn()).unwrap()),
        (restored.epoch.clone(), restored.instance.clone(), restored.authority)
    );
    assert_eq!(restored.authority, 2);
    assert_eq!(std::fs::read_to_string(&beside).unwrap().trim(), restored.instance);
    assert!(crate::store::Store::restore_from(&path, &path).is_err(), "never onto itself");
}

/// The live store's every table, as a list, and a meta value.
fn tables_and(path: &std::path::Path, k: &str) -> (Vec<String>, Option<String>) {
    let c = Connection::open(path).unwrap();
    let mut st = c.prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name").unwrap();
    let tables = st.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
    let v = c.query_row("SELECT v FROM meta WHERE k = ?1", [k], |r| r.get(0)).optional().unwrap();
    (tables, v)
}

/// Review r1 item 1: `restore_from` checks the copy before anything is
/// replaced. A SQLite file that isn't a Wheelhouse store, or a file that
/// isn't SQLite, is refused, and the live store and its folder are as they
/// were: no copy left, nothing moved aside.
#[test]
fn restore_from_refuses_what_isnt_a_store_and_leaves_the_live_one() {
    let d = scratch("restore-wrong");
    let path = d.join("wheelhouse.db");
    {
        let s = crate::store::Store::open(&path).unwrap();
        s.conn().execute("INSERT OR REPLACE INTO meta (k, v) VALUES ('probe', 'live')", []).unwrap();
    }
    let before = tables_and(&path, "probe");
    let files = |d: &crate::hub::TestDir| {
        let mut v: Vec<String> = std::fs::read_dir(&d.0).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        v.sort();
        v
    };
    let listed = files(&d);
    let other = scratch("restore-wrong-src");
    let notes = other.join("notes.db");
    Connection::open(&notes).unwrap().execute_batch("CREATE TABLE notes (x TEXT); INSERT INTO notes VALUES ('hello');").unwrap();
    let text = other.join("text.db");
    std::fs::write(&text, "not a database at all").unwrap();
    for wrong in [&notes, &text] {
        let err = crate::store::Store::restore_from(wrong, &path).expect_err("refused");
        assert!(format!("{err:#}").contains("isn't a Wheelhouse store"), "{err:#}");
        assert_eq!(tables_and(&path, "probe"), before, "the live store is untouched");
        assert_eq!(files(&d), listed, "nothing left beside it, nothing moved aside");
    }
}

/// Review r1 item 1: a restore moves the live store aside (with its
/// write-ahead files) before the checked copy takes its place, rotates the
/// copy, and says when the copy is another control plane's.
#[test]
fn restore_from_moves_the_live_store_aside_and_says_whose_the_copy_is() {
    let d = scratch("restore-aside");
    let path = d.join("wheelhouse.db");
    let live_control = {
        let s = crate::store::Store::open(&path).unwrap();
        s.conn().execute("INSERT OR REPLACE INTO meta (k, v) VALUES ('probe', 'live')", []).unwrap();
        control_id(s.conn()).unwrap()
    };
    // A backup of another control plane's store.
    let other = scratch("restore-aside-src");
    let backup = other.join("backup.db");
    let theirs = {
        let s = crate::store::Store::open(&backup).unwrap();
        s.conn().execute("INSERT OR REPLACE INTO meta (k, v) VALUES ('probe', 'backup')", []).unwrap();
        control_id(s.conn()).unwrap()
    };
    assert_ne!(live_control, theirs);
    let r = crate::store::Store::restore_from(&backup, &path).unwrap();
    assert_eq!(tables_and(&path, "probe").1.as_deref(), Some("backup"), "the copy is in place");
    let aside = d.join("wheelhouse.db.before-restore");
    assert_eq!(r.before, aside);
    assert_eq!(tables_and(&aside, "probe").1.as_deref(), Some("live"), "the live store, moved aside whole");
    assert_eq!(r.control, Some((live_control.hex(), theirs.hex())), "another control plane's copy is said");
    assert!(!d.join("wheelhouse.restoring").exists());
    let s = crate::store::Store::open(&path).unwrap();
    assert_eq!(s.meta_get(META_STORE_INSTANCE).unwrap(), Some(r.instance.clone()));
    assert_eq!(std::fs::read_to_string(d.join(STORE_INSTANCE_FILE)).unwrap().trim(), r.instance);
    drop(s);
    // A second restore keeps the first one's aside, under a name of its own.
    let r2 = crate::store::Store::restore_from(&backup, &path).unwrap();
    assert_eq!(r2.before, d.join("wheelhouse.db.before-restore.2"));
    assert!(aside.exists());
}

/// Review r1 item 6: a store older than M3 copied over an M3 one (a hand
/// restore of an older backup) has no instance, while the file beside it
/// names the store it replaced. That's a restore: rotated, with the copy's
/// authority raised by one.
#[test]
fn a_store_older_than_m3_copied_over_an_m3_one_is_rotated() {
    let d = scratch("pre-m3-copy");
    let path = d.join("wheelhouse.db");
    drop(crate::store::Store::open(&path).unwrap());
    assert!(d.join(STORE_INSTANCE_FILE).exists());
    let other = scratch("pre-m3-copy-src");
    let src = other.join("wheelhouse.db");
    Connection::open(&src).unwrap().execute_batch(&std::fs::read_to_string(fixtures().join("m1.sql")).unwrap()).unwrap();
    std::fs::copy(&src, &path).unwrap();
    let c = Connection::open(&path).unwrap();
    super::migrate_m3(&c, AT).unwrap();
    let got = check_instance(&c, &d.join(STORE_INSTANCE_FILE)).unwrap();
    assert!(matches!(got, Instance::Rotated { authority: 2, .. }), "{got:?}");
    let made: String = c.query_row("SELECT v FROM meta WHERE k = ?1", [META_STORE_INSTANCE], |r| r.get(0)).unwrap();
    assert_eq!(std::fs::read_to_string(d.join(STORE_INSTANCE_FILE)).unwrap().trim(), made);
    // A new store in a folder with no file is only made.
    let fresh = scratch("pre-m3-fresh");
    let c = Connection::open(fresh.join("wheelhouse.db")).unwrap();
    c.execute_batch("CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT NOT NULL)").unwrap();
    assert_eq!(check_instance(&c, &fresh.join(STORE_INSTANCE_FILE)).unwrap(), Instance::Made);
}

/// Review r1 item 3: every run that hasn't ended takes its place in the
/// queue at the upgrade, by rowid, once; runs made later come after it; a
/// second open changes no place; and R4 gives a place to a run that has
/// none (one an older build made after the upgrade), never a rowid.
#[test]
fn every_live_run_keeps_its_queue_order_across_the_upgrade() {
    let d = scratch("queue-order");
    let path = d.join("wheelhouse.db");
    Connection::open(&path)
        .unwrap()
        .execute_batch(&std::fs::read_to_string(fixtures().join("m1.sql")).unwrap().replace("COMMIT;\n", &format!("{}COMMIT;\n", super::tests::M2_ROWS)))
        .unwrap();
    let live_seqs = |c: &Connection| -> Vec<(String, Option<i64>)> {
        let mut st = c.prepare("SELECT run_id, queue_seq FROM exec_runs WHERE status <> 'ended' ORDER BY rowid").unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
    };
    let (placing, first, last) = {
        let s = crate::store::Store::open(&path).unwrap();
        let c = s.conn();
        let seqs = live_seqs(c);
        assert!(seqs.iter().all(|(_, q)| q.is_some()), "every run that hasn't ended has a place: {seqs:?}");
        let rowid: i64 = c.query_row("SELECT rowid FROM exec_runs WHERE run_id = ?1", [rid(3).hex()], |r| r.get(0)).unwrap();
        let p = run(c, rid(3)).unwrap().unwrap();
        assert_eq!((p.status, p.queue_seq), (RunStatus::Placing, Some(rowid as u64)), "a run placing at the upgrade");
        assert!(p.queued_at.is_some());
        // 12 runs made since come after every old one.
        let new: Vec<u64> = (0..12).map(|_| next_queue_seq(c).unwrap()).collect();
        assert!(new.iter().all(|n| *n > seqs.iter().filter_map(|x| x.1).max().unwrap() as u64), "{new:?}");
        // R4 keeps its place.
        let now = RunRow { status: RunStatus::Queued, ..p.clone() };
        assert_eq!(put_run(c, &p, &now, AT).unwrap().queue_seq, p.queue_seq);
        // A run an older build makes after the upgrade has none.
        c.execute("UPDATE exec_runs SET queue_seq = NULL, queued_at = NULL WHERE run_id = ?1", [rid(4).hex()]).unwrap();
        (p.run_id, seqs, *new.last().unwrap())
    };
    let s = crate::store::Store::open(&path).unwrap();
    let c = s.conn();
    let again = live_seqs(c);
    let without = |v: &[(String, Option<i64>)]| v.iter().filter(|(r, _)| *r != rid(4).hex()).cloned().collect::<Vec<_>>();
    assert_eq!(without(&again), without(&first), "a second open moves no place");
    assert_eq!(run(c, rid(4)).unwrap().unwrap().queue_seq, None, "the rowid backfill ran once, at the upgrade");
    let distinct: std::collections::BTreeSet<i64> = again.iter().filter_map(|x| x.1).collect();
    assert_eq!(distinct.len(), again.iter().filter(|x| x.1.is_some()).count(), "no two runs share a place");
    assert!(run(c, placing).unwrap().unwrap().queue_seq.is_some());
    // R4 on the run with none: the next place, now.
    let r = run(c, rid(4)).unwrap().unwrap();
    let now = RunRow { status: RunStatus::Queued, ..r.clone() };
    let next = put_run(c, &r, &now, "2026-12-13T09:00:00.000Z").unwrap();
    assert_eq!((next.queue_seq, next.queued_at.as_deref()), (Some(last + 1), Some("2026-12-13T09:00:00.000Z")), "after every place issued");
}

/// Review r1 item 5: a worker's label shows in its pools' `members` and in
/// the runs whose live (or held) attempts it holds (`worker_label`), so a
/// rename writes their rows too; a run whose attempt there ended doesn't
/// get one. A binding's `instance` shows in its run, so it's watched.
#[test]
fn a_workers_rename_reaches_its_pools_and_its_runs() {
    let s = store();
    let c = s.conn();
    exec(c, &format!("INSERT INTO exec_pools (name, generation, created_at, updated_at) VALUES ('mac', 1, '{AT}', '{AT}')"));
    let w = wid(5);
    host(c, w, "mbp", r#"{"revision":1,"roles":["agent"],"pools":["mac"],"max_slots":4,"trust":"owner"}"#);
    for i in 1..=3u8 {
        run_on(c, rid(i), &format!("D-{i}"), None).unwrap();
        attempt_on(c, rid(i), 1, w, AttemptKind::Remote, AttemptPhase::Running, Some(&format!("folder:/{i}"))).unwrap();
    }
    exec(c, &format!("UPDATE exec_attempts SET phase = 'ended', outcome = 'exited' WHERE run_id = '{}'", rid(3).hex()));
    exec(c, &format!("UPDATE exec_attempts SET phase = 'ended', outcome = 'superseded', held = 1 WHERE run_id = '{}'", rid(2).hex()));
    let mut rows = writes(c, |c| exec(c, &format!("UPDATE exec_workers SET label = 'laptop' WHERE worker_id = '{}'", w.hex())));
    assert_eq!(rows.remove(0).0, format!("worker:{w}"));
    let mut subjects: Vec<String> = rows.into_iter().map(|r| r.0).collect();
    subjects.sort();
    let mut want = vec!["pool:mac".to_string(), format!("run:{}", rid(1)), format!("run:{}", rid(2))];
    want.sort();
    assert_eq!(subjects, want, "its pool, its live run and its held run; not the run that ended there");
    assert_eq!(writes(c, |c| exec(c, &format!("UPDATE exec_workers SET label = 'laptop' WHERE worker_id = '{}'", w.hex()))), [], "the same label");

    // A binding's instance.
    let nb = NewBinding {
        binding_id: BindingId(new_id()),
        attempt: AttemptRef { run: rid(1), n: 1 },
        generation: 1,
        worker_id: w,
        instance: "rex-1",
        session: None,
        window: None,
        block: None,
        label: "D-1",
        agent_session: None,
        activation: ActivationMode::Required,
        correlation: Some(CorrelationId(new_id())),
        state: BindingState::Pending,
        at: AT,
    };
    insert_binding(c, &nb).unwrap();
    let moved = writes(c, |c| exec(c, &format!("UPDATE exec_bindings SET instance = 'rex-2' WHERE binding_id = '{}'", nb.binding_id.hex())));
    assert_eq!(moved, [up(&format!("run:{}", rid(1)), 1, Some("D-1"))]);
}

/// A store an earlier build migrated keeps no older text of a trigger: each
/// is made again at every open (review r1, item 5's triggers).
#[test]
fn every_open_makes_the_triggers_as_this_build_has_them() {
    let names: Vec<&str> = m3_triggers().iter().map(|(n, _)| *n).collect();
    assert_eq!(names.len(), 16, "{names:?}");
    assert!(m3_triggers().iter().all(|(_, st)| st.starts_with("CREATE TRIGGER IF NOT EXISTS ") && st.ends_with("END")));
    let d = scratch("triggers-again");
    let path = d.join("wheelhouse.db");
    drop(crate::store::Store::open(&path).unwrap());
    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch("DROP TRIGGER exec_changes_binding; CREATE TRIGGER exec_changes_binding AFTER UPDATE OF state ON exec_bindings BEGIN SELECT 1; END;").unwrap();
    }
    let s = crate::store::Store::open(&path).unwrap();
    let sql: String = s.conn().query_row("SELECT sql FROM sqlite_master WHERE name = 'exec_changes_binding'", [], |r| r.get(0)).unwrap();
    assert!(sql.contains("OLD.instance IS NOT NEW.instance"), "{sql}");
}

fn m2_store(name: &str) -> (crate::hub::TestDir, std::path::PathBuf) {
    let d = scratch(name);
    let path = d.join("wheelhouse.db");
    Connection::open(&path)
        .unwrap()
        .execute_batch(&std::fs::read_to_string(fixtures().join("m1.sql")).unwrap().replace("COMMIT;\n", &format!("{}COMMIT;\n", super::tests::M2_ROWS)))
        .unwrap();
    (d, path)
}

/// Review r1's nits on the rebuild: a row whose parent was gone before the
/// upgrade (the reviewer's orphan probe) doesn't stop the store opening,
/// and stays as it was; only what the copy itself would break fails it.
#[test]
fn an_orphan_from_before_the_upgrade_never_stops_the_store_opening() {
    let (_d, path) = m2_store("orphan");
    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        c.execute(
            "INSERT INTO exec_attempts (run_id, n, worker_id, phase, revision, activation, kind, obs_quality, created_at, updated_at)
             VALUES ('30303030303030303030303030303030', 2, 'dededededededededededededededede', 'ended', 1, 'not_required', 'attached', 'unknown', 'x', 'x')",
            [],
        )
        .unwrap();
    }
    let s = crate::store::Store::open(&path).unwrap_or_else(|e| panic!("{e:#}"));
    let orphan = attempt(s.conn(), AttemptRef { run: RunId::parse("30303030303030303030303030303030").unwrap(), n: 2 }).unwrap();
    assert!(orphan.is_some(), "kept as it was");
    let sql: String = s.conn().query_row("SELECT sql FROM sqlite_master WHERE name = 'exec_attempts'", [], |r| r.get(0)).unwrap();
    assert!(sql.contains("outcome IS 'superseded'"), "rebuilt");
}

/// A column the rebuild doesn't know (a development build's) is never
/// dropped quietly: the upgrade fails, says which, and changes nothing.
#[test]
fn a_column_the_rebuild_doesnt_know_fails_it_whole() {
    let (_d, path) = m2_store("unknown-column");
    let rows = |c: &Connection| -> i64 { c.query_row("SELECT COUNT(*) FROM exec_attempts WHERE extra IS NULL", [], |r| r.get(0)).unwrap() };
    let before = {
        let c = Connection::open(&path).unwrap();
        c.execute_batch("ALTER TABLE exec_attempts ADD COLUMN extra TEXT").unwrap();
        rows(&c)
    };
    let err = format!("{:#}", crate::store::Store::open(&path).err().expect("refused"));
    assert!(err.contains("extra"), "{err}");
    let c = Connection::open(&path).unwrap();
    assert_eq!(rows(&c), before);
    let sql: String = c.query_row("SELECT sql FROM sqlite_master WHERE name = 'exec_attempts'", [], |r| r.get(0)).unwrap();
    assert!(sql.contains("outcome IS 'lost')"), "the old table, as it was");
    let made: i64 = c.query_row("SELECT COUNT(*) FROM sqlite_master WHERE name IN ('exec_changes', 'exec_attempts_m3')", [], |r| r.get(0)).unwrap();
    assert_eq!(made, 0, "nothing of M3's left");
}

/// Review r1's nit: a priority or queue stage this build doesn't know (a
/// newer build's, read after a rollback) reads as none, never an error.
#[test]
fn an_unknown_priority_or_stage_reads_as_none() {
    let s = store();
    let c = s.conn();
    run_on(c, rid(1), "D-1", None).unwrap();
    c.execute(
        "UPDATE exec_runs SET priority = 'urgent', queue_code = 'no_capacity', queue_text = 't', queue_since = ?2, queue_stage = 'warp' WHERE run_id = ?1",
        params![rid(1).hex(), AT],
    )
    .unwrap();
    let r = run(c, rid(1)).unwrap().unwrap();
    assert_eq!((r.priority, r.queue.as_ref().map(|q| (q.code, q.stage))), (None, Some((ReasonCode::NoCapacity, None))));
}
