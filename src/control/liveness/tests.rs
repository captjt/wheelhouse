use super::*;
use crate::control::admit::tests as at;
use crate::execution::state::RunStatus;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};

const MIN: Duration = Duration::from_secs(60);

/// A pass that finds `ev` each time, counting its calls.
fn finds(ev: Option<Evidence>) -> (Pass, Arc<AtomicUsize>) {
    let n = Arc::new(AtomicUsize::new(0));
    let m = n.clone();
    let pass: Pass = Arc::new(move |_, _| {
        m.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { Ran::Found(ev) })
    });
    (pass, n)
}

fn attempt(shared: &Shared, a: AttemptRef) -> AttemptRow {
    cs::attempt(shared.lock().store.conn(), a).unwrap().unwrap()
}

/// A22: the attempt went Unknown from Running (Rex's view kept failing).
fn uncertain(core: &mut Core, me: AttemptRef) {
    core.commit(&[Who::Hub], |tx, s| {
        let (run, a) = (cs::run(tx.conn(), me.run)?.unwrap(), cs::attempt(tx.conn(), me)?.unwrap());
        let step = tr::step(&a.attempt(), &Event::Reconcile(Evidence::Doubt), Actor::Observer).unwrap();
        admit::apply(tx, s, &run, &a, step, Effects { reason: Some(ReasonCode::CoverageFailed), ..Default::default() })
    })
    .unwrap();
}

fn last_entry(shared: &Shared, docket: &str) -> (String, serde_json::Value) {
    let e = at::entries(&shared.lock(), docket).pop().unwrap();
    (e.kind, e.data)
}

/// V8, §14.2: a Starting attempt with no progress for `starting_stall`
/// gets one reconciliation; the next sweep finds it where it was, and A33
/// quarantines it (`stalled`): its slot stays charged, it doesn't block
/// the pen, and the record says so. Elapsed time alone never ends it.
#[tokio::test]
async fn a_stalled_starting_attempt_gets_one_pass_then_is_quarantined() {
    let mut core = at::core();
    let (acc, me, _, _) = at::registered(&mut core, "d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1", "block:l1");
    let shared = Shared::new(core);
    let (pass, calls) = finds(None);
    let t0 = Instant::now();
    let mut st = Sweep::new(Settings::default(), pass, t0);
    assert_eq!(sweep(&shared, &mut st, t0).await, Swept::default(), "seen, not stalled");
    assert_eq!(sweep(&shared, &mut st, t0 + 9 * MIN).await, Swept::default());
    let rev = attempt(&shared, me).revision;
    let s = sweep(&shared, &mut st, t0 + 10 * MIN).await;
    assert_eq!((s.passed, s.quarantined.len()), (vec![(me, None)], 0), "one pass, at the stall");
    assert_eq!((attempt(&shared, me).phase, attempt(&shared, me).revision), (AttemptPhase::Starting, rev), "nothing proved: unchanged");
    let s = sweep(&shared, &mut st, t0 + 11 * MIN).await;
    assert_eq!(s.quarantined, [me]);
    let a = attempt(&shared, me);
    assert_eq!((a.phase, a.reason, a.prior_phase, a.revision), (AttemptPhase::Quarantined, Some(ReasonCode::Stalled), None, rev + 1));
    let c = shared.lock();
    let run = cs::run(c.store.conn(), acc.run).unwrap().unwrap();
    assert_eq!(run.status, RunStatus::Uncertain);
    let slot: String = c.store.conn().query_row("SELECT state FROM exec_allocations WHERE run_id = ?1", [acc.run.hex()], |r| r.get(0)).unwrap();
    assert_eq!(slot, "claimed", "its slot stays charged (I07)");
    assert!(cs::blocking_pen(c.store.conn(), &acc.docket).unwrap().is_empty(), "it doesn't block the pen");
    assert_eq!(cs::quarantined_on(c.store.conn(), &acc.docket).unwrap(), [format!("{}.1", acc.alias)]);
    drop(c);
    let (kind, data) = last_entry(&shared, &acc.docket);
    assert_eq!((kind.as_str(), data), ("observed", json!({ "what": "run", "v": 1, "event": "quarantined", "run": acc.run.hex(), "attempt": 1, "reason": "stalled" })));
    // Hours later: nothing more. Time alone never ends it.
    for h in [1, 5, 48] {
        assert_eq!(sweep(&shared, &mut st, t0 + h * 60 * MIN).await, Swept::default());
    }
    assert_eq!(attempt(&shared, me).phase, AttemptPhase::Quarantined);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

/// V8, api/stalled.json: an attempt Unknown past `unknown_stall`; the
/// pass finds doubt again, which no row takes (`no_edge`), so nothing
/// changes; the next sweep finds it at the same revision: A33. Then the
/// owner marks it lost (A28): `lost`, its slot kept until its pane is
/// shown gone.
#[tokio::test]
async fn an_unknown_attempt_found_in_doubt_again_is_quarantined_on_the_next_sweep() {
    let mut core = at::core();
    let (acc, me, _) = at::running(&mut core, "d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2", "block:l2");
    uncertain(&mut core, me);
    let shared = Shared::new(core);
    let (pass, calls) = finds(Some(Evidence::Doubt));
    let t0 = Instant::now();
    let mut st = Sweep::new(Settings::default(), pass, t0);
    sweep(&shared, &mut st, t0).await;
    assert_eq!(sweep(&shared, &mut st, t0 + 29 * MIN).await, Swept::default(), "not before unknown_stall");
    let rev = attempt(&shared, me).revision;
    let s = sweep(&shared, &mut st, t0 + 30 * MIN).await;
    assert_eq!((s.passed, s.moved, s.quarantined), (vec![(me, Some(Evidence::Doubt))], vec![], vec![]), "doubt again: no row");
    assert_eq!(attempt(&shared, me).revision, rev);
    let s = sweep(&shared, &mut st, t0 + 31 * MIN).await;
    assert_eq!(s.quarantined, [me]);
    let a = attempt(&shared, me);
    assert_eq!((a.phase, a.reason, a.revision), (AttemptPhase::Quarantined, Some(ReasonCode::Stalled), rev + 1));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    // The owner's Mark lost (A28 on mark_lost): lost, the slot held.
    shared
        .lock()
        .commit(&[Who::Hub], |tx, s| {
            let (run, a) = (cs::run(tx.conn(), me.run)?.unwrap(), cs::attempt(tx.conn(), me)?.unwrap());
            let step = tr::step(&a.attempt(), &Event::MarkLost, Actor::Owner).unwrap();
            let fx = Effects {
                end: Some(End::new(Outcome::Lost, ReasonCode::Lost)),
                release: Some(json!({ "reason": "marked lost", "block": "block:l2" })),
                by: Some("you".into()),
                hold: true,
                ..Default::default()
            };
            admit::apply(tx, s, &run, &a, step, fx)
        })
        .unwrap();
    let a = attempt(&shared, me);
    assert_eq!((a.phase, a.outcome, a.held), (AttemptPhase::Ended, Some(Outcome::Lost), true));
    assert_eq!(cs::run(shared.lock().store.conn(), acc.run).unwrap().unwrap().outcome, Some(Outcome::Lost));
}

/// §4.6 step 2: what the pass proves moves the attempt by its own row: an
/// Unknown attempt whose binding is found live goes back (A23), and isn't
/// quarantined. A Starting one found in doubt goes Unknown (A22), whose
/// own stall then starts.
#[tokio::test]
async fn what_the_pass_proves_moves_the_attempt_by_its_own_row() {
    let mut core = at::core();
    let (_, live, _) = at::running(&mut core, "d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3", "block:l3");
    uncertain(&mut core, live);
    let shared = Shared::new(core);
    let (pass, _) = finds(Some(Evidence::Live));
    let t0 = Instant::now();
    let mut st = Sweep::new(Settings::default(), pass, t0);
    sweep(&shared, &mut st, t0).await;
    let s = sweep(&shared, &mut st, t0 + 30 * MIN).await;
    assert_eq!(s.moved, [(live, Edge::A23)]);
    assert_eq!(attempt(&shared, live).phase, AttemptPhase::Running);
    assert_eq!(sweep(&shared, &mut st, t0 + 31 * MIN).await, Swept::default(), "settled: nothing to quarantine");

    let mut core = at::core();
    let (_, me, _, _) = at::registered(&mut core, "d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4", "block:l4");
    let shared = Shared::new(core);
    let (pass, _) = finds(Some(Evidence::Doubt));
    let mut st = Sweep::new(Settings::default(), pass, t0);
    sweep(&shared, &mut st, t0).await;
    let s = sweep(&shared, &mut st, t0 + 10 * MIN).await;
    assert_eq!(s.moved, [(me, Edge::A22)]);
    let a = attempt(&shared, me);
    assert_eq!((a.phase, a.prior_phase, a.reason), (AttemptPhase::Unknown, Some(AttemptPhase::Starting), Some(ReasonCode::Unreconciled)));
    assert_eq!(sweep(&shared, &mut st, t0 + 11 * MIN).await.quarantined, [], "a new phase: its own stall starts now");
}

/// §4.6 step 1: a stall counts from the attempt's last committed change: any
/// change restarts its clock, so an attempt making progress never stalls.
#[tokio::test]
async fn a_committed_change_restarts_the_stall_clock() {
    let mut core = at::core();
    let (_, me, _, _) = at::registered(&mut core, "d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5", "block:l5");
    let shared = Shared::new(core);
    let (pass, calls) = finds(None);
    let t0 = Instant::now();
    let mut st = Sweep::new(Settings::default(), pass, t0);
    sweep(&shared, &mut st, t0).await;
    // Progress at 9 minutes: a committed change to it.
    {
        let core = shared.lock();
        let a = cs::attempt(core.store.conn(), me).unwrap().unwrap();
        cs::put_attempt_moved(core.store.conn(), &a, &a, &crate::time::now_ms(), true).unwrap();
    }
    assert_eq!(sweep(&shared, &mut st, t0 + 9 * MIN).await, Swept::default());
    assert_eq!(sweep(&shared, &mut st, t0 + 15 * MIN).await, Swept::default(), "6 minutes since its change");
    assert_eq!(sweep(&shared, &mut st, t0 + 19 * MIN).await.passed.len(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

/// §4.6 step 1: the clock starts no earlier than this control plane's
/// boot: an attempt that stalled while the hub was down gets its full
/// stall after the restart, never an instant quarantine.
#[tokio::test]
async fn a_restart_starts_the_clocks_again() {
    let mut core = at::core();
    let (_, me, _, _) = at::registered(&mut core, "d6d6d6d6d6d6d6d6d6d6d6d6d6d6d6d6", "block:l6");
    let shared = Shared::new(core);
    let t0 = Instant::now();
    let (pass, _) = finds(None);
    let mut st = Sweep::new(Settings::default(), pass.clone(), t0);
    sweep(&shared, &mut st, t0).await;
    sweep(&shared, &mut st, t0 + 10 * MIN).await;
    // A restart, just before the quarantine would have come.
    let boot = t0 + 10 * MIN + Duration::from_secs(30);
    let mut st = Sweep::new(Settings::default(), pass, boot);
    assert_eq!(sweep(&shared, &mut st, boot).await, Swept::default());
    assert_eq!(sweep(&shared, &mut st, boot + 9 * MIN).await, Swept::default());
    assert_eq!(sweep(&shared, &mut st, boot + 10 * MIN).await.passed, [(me, None)], "a pass first, again");
    assert_eq!(attempt(&shared, me).phase, AttemptPhase::Starting);
}

/// V1, V8: a basic attempt in Unknown has no journal; its pass looks for
/// its pane by its label once more (A31a). Found, it runs; not found, the
/// next sweep quarantines it, and never ends it.
#[tokio::test]
async fn a_stalled_basic_attempt_is_looked_for_by_its_label() {
    let mut core = at::core();
    let (_, me) = crate::agents::run_tests::basic_unknown_run(&mut core, "d7d7d7d7d7d7d7d7d7d7d7d7d7d7d7d7", "rex:mini");
    let shared = Shared::new(core);
    let (pass, calls) = finds(None);
    let t0 = Instant::now();
    let mut st = Sweep::new(Settings::default(), pass, t0);
    sweep(&shared, &mut st, t0).await;
    assert_eq!(sweep(&shared, &mut st, t0 + 30 * MIN).await.passed, [(me, None)]);
    assert_eq!(sweep(&shared, &mut st, t0 + 31 * MIN).await.quarantined, [me]);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "no worker pass for a basic attempt");
}

// ==== Round 2 regressions (spec/review-m1-d2-r1.md) ====

/// T5, §4.6 step 3: with no worker installed to ask, no pass runs for a
/// stalled embedded attempt, so nothing quarantines it: each sweep asks
/// again, and it keeps its phase.
#[tokio::test]
async fn r2_t5_with_no_worker_no_pass_runs_and_nothing_is_quarantined() {
    let mut core = at::core();
    let (_, me, _, _) = at::registered(&mut core, "f5f5f5f5f5f5f5f5f5f5f5f5f5f5f5f5", "block:t5a");
    let shared = Shared::new(core);
    let t0 = Instant::now();
    let mut st = Sweep::new(Settings::default(), embedded_pass(), t0);
    sweep(&shared, &mut st, t0).await;
    for m in [10, 11, 12, 60] {
        let s = sweep(&shared, &mut st, t0 + m * MIN).await;
        assert!(s.quarantined.is_empty(), "at {m} min: {s:?}");
    }
    assert_eq!(attempt(&shared, me).phase, AttemptPhase::Starting);
}

/// T5: a remote attempt's pass is its worker's answer to Inspect (M2):
/// none has run, so it's never quarantined meanwhile (D2).
#[tokio::test]
async fn r2_t5_a_remote_attempt_isnt_quarantined_without_its_workers_pass() {
    let mut core = at::core();
    let (_, me, _, _) = at::registered(&mut core, "f6f6f6f6f6f6f6f6f6f6f6f6f6f6f6f6", "block:t5b");
    core.store.conn().execute("UPDATE exec_attempts SET kind = 'remote' WHERE run_id = ?1", [me.run.hex()]).unwrap();
    let shared = Shared::new(core);
    let (pass, calls) = finds(None);
    let t0 = Instant::now();
    let mut st = Sweep::new(Settings::default(), pass, t0);
    sweep(&shared, &mut st, t0).await;
    for m in [10, 11, 60] {
        assert!(sweep(&shared, &mut st, t0 + m * MIN).await.quarantined.is_empty(), "at {m} min");
    }
    assert_eq!(attempt(&shared, me).phase, AttemptPhase::Starting);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

/// V11b (review m1-d1 r2): a Stopping attempt with no admitted progress
/// for `starting_stall` gets the pass, then A33 once it didn't settle it.
/// Its record says it was stopping, and its attention item says so, with
/// resolve and mark lost (a retry would start a canceled run again).
#[tokio::test]
async fn r3_v11b_a_stalled_stopping_attempt_is_quarantined_and_says_so() {
    use crate::control::dispatch::{Cancel, Pane, Submitter, cancel_locked};
    let mut core = at::core();
    let (acc, me, _) = at::running(&mut core, "d9d9d9d9d9d9d9d9d9d9d9d9d9d9d9d9", "block:l9");
    cancel_locked(&mut core, &Submitter::Owner, acc.run, Cancel::plain(Pane::Close, None)).unwrap();
    assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Stopping);
    let shared = Shared::new(core);
    let (pass, calls) = finds(None);
    let t0 = Instant::now();
    let mut st = Sweep::new(Settings::default(), pass, t0);
    assert_eq!(sweep(&shared, &mut st, t0).await, Swept::default());
    let s = sweep(&shared, &mut st, t0 + 10 * MIN).await;
    assert_eq!(s.passed, vec![(me, None)], "one pass, at the stall");
    let s = sweep(&shared, &mut st, t0 + 11 * MIN).await;
    assert_eq!(s.quarantined, [me]);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let (kind, data) = last_entry(&shared, &acc.docket);
    assert_eq!(
        (kind.as_str(), data),
        ("observed", json!({ "what": "run", "v": 1, "event": "quarantined", "run": acc.run.hex(), "attempt": 1, "reason": "stalled", "was": "stopping" }))
    );
    let core = shared.lock();
    let states = core.store.states().unwrap();
    let item = crate::evidence::attention(&core, &states).into_iter().find(|a| a["kind"] == "quarantined").unwrap();
    assert_eq!(item["text"], format!("{}.1 stalled while stopping: close its pane and resolve it, or mark it lost", acc.alias));
    assert_eq!(
        item["actions"],
        json!([format!("wh run show {}", acc.alias), format!("wh run resolve {} --as canceled --reason TEXT", acc.alias), format!("wh run mark-lost {} --reason TEXT", acc.alias)])
    );
}

/// A remote attempt registered and stalled in Starting: `at::registered`'s,
/// its kind made remote. Its worker's principal, for its Inspects.
fn remote_starting(core: &mut Core, id: &str, block: &str) -> (AttemptRef, String) {
    let (_, me, _, _) = at::registered(core, id, block);
    core.store.conn().execute("UPDATE exec_attempts SET kind = 'remote' WHERE run_id = ?1", [me.run.hex()]).unwrap();
    let w = cs::attempt(core.store.conn(), me).unwrap().unwrap().worker_id.unwrap();
    (me, cs::worker_principal(w))
}

/// The Inspects pending for `me` in `principal`'s outbox, by `cmd_seq`.
fn inspects(shared: &Shared, principal: &str, me: AttemptRef) -> Vec<i64> {
    let core = shared.lock();
    let mut st = core
        .store
        .conn()
        .prepare("SELECT cmd_seq FROM exec_outbox WHERE principal = ?1 AND state = 'pending' AND run_id = ?2 AND n = ?3 AND json_extract(body, '$.body.type') = 'inspect' ORDER BY cmd_seq")
        .unwrap();
    st.query_map(params![principal, me.run.hex(), me.n], |r| r.get(0)).unwrap().map(|x| x.unwrap()).collect()
}

/// Open 3 (lead, M2-A r1): a stalled remote attempt's pass is one
/// `Inspect` to its worker. It counts as run only once the worker's
/// `ack_commands` passes it; then, still where it was, A33 quarantines it.
#[tokio::test]
async fn r4_open3_a_remote_attempts_pass_is_one_inspect_counted_once_acked() {
    let mut core = at::core();
    let (me, principal) = remote_starting(&mut core, "a4a4a4a4a4a4a4a4a4a4a4a4a4a4a4a4", "block:o3a");
    let shared = Shared::new(core);
    let (pass, calls) = finds(None);
    let t0 = Instant::now();
    let mut st = Sweep::new(Settings::default(), pass, t0);
    sweep(&shared, &mut st, t0).await;
    let s = sweep(&shared, &mut st, t0 + 10 * MIN).await;
    assert!(s.passed.is_empty() && s.quarantined.is_empty(), "sent, not run: {s:?}");
    let sent = inspects(&shared, &principal, me);
    assert_eq!(sent.len(), 1, "one Inspect");
    let s = sweep(&shared, &mut st, t0 + 11 * MIN).await;
    assert!(s.passed.is_empty() && s.quarantined.is_empty(), "not acknowledged yet: {s:?}");
    assert_eq!(inspects(&shared, &principal, me), sent, "still the one, never a second");
    // Its worker acknowledges it.
    cs::ack_commands(shared.lock().store.conn(), &principal, sent[0] as u64).unwrap();
    let s = sweep(&shared, &mut st, t0 + 12 * MIN).await;
    assert_eq!((s.passed, s.quarantined.len()), (vec![(me, None)], 0), "run once acknowledged");
    let s = sweep(&shared, &mut st, t0 + 13 * MIN).await;
    assert_eq!(s.quarantined, [me], "still where it was: A33");
    assert_eq!(attempt(&shared, me).phase, AttemptPhase::Quarantined);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "never the embedded worker's pass");
}

/// Open 3: while a remote attempt's worker is unreachable, its pass sends
/// nothing and counts for nothing, and it's never quarantined, even after
/// an Inspect it acknowledged before it went quiet.
#[tokio::test]
async fn r4_open3_nothing_while_its_worker_is_unreachable() {
    let mut core = at::core();
    let (me, principal) = remote_starting(&mut core, "a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5", "block:o3b");
    let shared = Shared::new(core);
    let quiet = |q: &str| shared.lock().store.conn().execute("UPDATE exec_attempts SET obs_quality = ?2 WHERE run_id = ?1", params![me.run.hex(), q]).unwrap();
    let (pass, _) = finds(None);
    let t0 = Instant::now();
    let mut st = Sweep::new(Settings::default(), pass, t0);
    quiet("unreachable");
    sweep(&shared, &mut st, t0).await;
    for m in [10, 11, 30] {
        let s = sweep(&shared, &mut st, t0 + m * MIN).await;
        assert!(s.passed.is_empty() && s.quarantined.is_empty(), "at {m} min: {s:?}");
    }
    assert!(inspects(&shared, &principal, me).is_empty(), "nothing sent while unreachable");
    // Reachable: one Inspect; acknowledged: run. Then unreachable again: no A33.
    quiet("current");
    sweep(&shared, &mut st, t0 + 31 * MIN).await;
    let sent = inspects(&shared, &principal, me);
    assert_eq!(sent.len(), 1);
    cs::ack_commands(shared.lock().store.conn(), &principal, sent[0] as u64).unwrap();
    assert_eq!(sweep(&shared, &mut st, t0 + 32 * MIN).await.passed, [(me, None)]);
    quiet("unreachable");
    assert!(sweep(&shared, &mut st, t0 + 33 * MIN).await.quarantined.is_empty(), "unreachable: its phase waits");
    assert_eq!(attempt(&shared, me).phase, AttemptPhase::Starting);
}

/// Open 3: an Inspect that left with an old enrollment (V14c's archive)
/// never counts: the next sweep sends another to the new one.
#[tokio::test]
async fn r4_open3_an_inspect_left_with_an_old_enrollment_is_sent_again() {
    let mut core = at::core();
    let (me, principal) = remote_starting(&mut core, "a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6", "block:o3c");
    let shared = Shared::new(core);
    let (pass, _) = finds(None);
    let t0 = Instant::now();
    let mut st = Sweep::new(Settings::default(), pass, t0);
    sweep(&shared, &mut st, t0).await;
    sweep(&shared, &mut st, t0 + 10 * MIN).await;
    let sent = inspects(&shared, &principal, me);
    assert_eq!(sent.len(), 1);
    shared.lock().store.conn().execute("UPDATE exec_outbox SET principal = ?1 || '#1' WHERE principal = ?1", [&principal]).unwrap();
    let s = sweep(&shared, &mut st, t0 + 11 * MIN).await;
    assert!(s.passed.is_empty() && s.quarantined.is_empty(), "{s:?}");
    assert_eq!(inspects(&shared, &principal, me).len(), 1, "sent again, to the enrollment there is now");
}
