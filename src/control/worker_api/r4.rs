//! Round 4's regression tests on the control plane (step 2 of
//! spec/review-m2-a-r1.md, after M1-D1's merge): each fails at `8a56c94`,
//! the merge.

use super::tests::*;
use super::*;

/// The Cancels pending for `me` in `w`'s outbox: (close_pane, cmd_seq).
fn cancels(shared: &Shared, w: WorkerId, me: AttemptRef) -> Vec<(bool, u64)> {
    cs::outbox_pending(shared.lock().store.conn(), &cs::worker_principal(w))
        .unwrap()
        .into_iter()
        .filter_map(|x| match &x.body {
            Command::Cancel(c) if c.attempt == me => Some((c.close_pane, x.cmd_seq)),
            _ => None,
        })
        .collect()
}

/// V13a for a remote attempt: a canceled run's live attempt, in a
/// worker's inventory at its Register, gets `stop` and its Cancel (closing
/// its pane) queued again, once however often it registers: the one the
/// run sent may have died with a revoke or an old enrollment (V14c).
#[tokio::test]
async fn r4_v13_a_canceled_runs_attempt_gets_stop_and_its_cancel_again() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let me = pinned(&shared, c.worker);
    {
        let core = shared.lock();
        core.store.conn().execute("UPDATE exec_attempts SET phase = 'unknown', prior_phase = 'stopping' WHERE run_id = ?1 AND n = ?2", params![me.run.hex(), me.n]).unwrap();
        core.store.conn().execute("UPDATE exec_runs SET desired = 'cancel' WHERE run_id = ?1", [me.run.hex()]).unwrap();
    }
    for _ in 0..2 {
        let mut r = c.register_body(BootId(cs::new_id()), "host-mbp");
        r.inventory.reservations =
            vec![serde_json::from_value(json!({ "offer": cs::new_id(), "attempt": me, "slots": 1, "boot": r.boot, "lease_until_mono_ms": 0, "state": "launched" })).unwrap()];
        let (status, _, bytes) = send(&shared, c.request("POST", "/worker/v1/register", &serde_json::to_vec(&r).unwrap())).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
        let w: Welcome = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(w.resume.iter().find(|v| v.attempt == me).unwrap().verdict, Verdict::Stop);
    }
    let got = cancels(&shared, c.worker, me);
    assert_eq!(got.len(), 1, "one Cancel, however often it registers: {got:?}");
    assert!(got[0].0, "closing its pane");
}

/// After M1-D1 an attempt is `current` only within `stale_after` of its
/// `obs_at`. A remote worker's quiet exchange, its last complete inventory
/// fresh, keeps its live attempts current: they never age to unknown while
/// it reports.
#[tokio::test]
async fn r4_a_quiet_exchange_keeps_a_remote_attempt_current() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let me = pinned(&shared, c.worker);
    let w = register_http(&shared, &c, BootId(cs::new_id()), "host-mbp").await;
    shared
        .lock()
        .store
        .conn()
        .execute(
            "UPDATE exec_attempts SET phase = 'running', obs_quality = 'current', obs_at = '2026-01-01T00:00:00.000Z' WHERE run_id = ?1 AND n = ?2",
            params![me.run.hex(), me.n],
        )
        .unwrap();
    let observation = || {
        let core = shared.lock();
        let c = core.store.conn();
        let (run, a) = (cs::run(c, me.run).unwrap().unwrap(), cs::attempt(c, me).unwrap().unwrap());
        cs::attempt_state(c, &run, &a).unwrap().observation
    };
    assert!(matches!(observation(), crate::execution::state::Observation::Unknown { .. }), "aged: {:?}", observation());
    let (status, _, _) = send(&shared, c.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, vec![], 0))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(matches!(observation(), crate::execution::state::Observation::Current { .. }), "{:?}", observation());
}

/// A control plane's restart ends every session (M2-A r4): what it kept in
/// memory for one (held events, the last inventory, its health) went with
/// its boot. The old session's next exchange is a 401 that isn't final,
/// signed; the worker registers again and goes on. This is what made
/// `restarts_on_either_side_make_no_second_create` flaky: a cut that only
/// closed an idle connection was retried by the client, and the worker
/// went on in its old session, never registering again.
#[tokio::test]
async fn r4_a_restart_ends_every_session() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let w = register_http(&shared, &c, BootId(cs::new_id()), "host-mbp").await;
    let (status, _, _) = send(&shared, c.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, vec![], 0))).await;
    assert_eq!(status, StatusCode::OK);
    // The restart: the store stays, the memory goes.
    shared.lock().workers = Links::default();
    let (status, h, bytes) = send(&shared, c.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, vec![], 0))).await;
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{v}");
    assert!(v.get("refusal").is_none(), "not final: it registers again");
    assert!(h.get("x-wh-control-sig").is_some(), "signed (V14e)");
    let w2 = register_http(&shared, &c, BootId(cs::new_id()), "host-mbp").await;
    assert_eq!(w2.header.connection, w.header.connection + 1);
    let (status, _, _) = send(&shared, c.request("POST", "/worker/v1/exchange", &exchange_body(&w2.header, 0, vec![], 0))).await;
    assert_eq!(status, StatusCode::OK);
}

/// A worker sends its inventory only when it changes (§10.4 step 4), so a
/// healthy worker whose panes sit quiet sends none for minutes. Its live
/// attempts stay current through quiet exchanges well past `stale_after`
/// from its last inventory: they aged to "unknown (unreconciled)" 30 s
/// after the last change, while the worker itself showed current (the
/// lead's preview, 2026-12-16).
#[tokio::test]
async fn a_quiet_worker_keeps_its_attempts_current_past_stale_after() {
    let shared = hub();
    let clock = Arc::new(crate::clock::FakeClock::at(&crate::time::now_ms()));
    shared.lock().workers = Links::with_clock(clock.clone());
    let c = Caller::new(&shared, "mbp", laptop_key());
    let me = pinned(&shared, c.worker);
    let w = register_http(&shared, &c, BootId(cs::new_id()), "host-mbp").await;
    let age = |obs_at: &str| {
        shared
            .lock()
            .store
            .conn()
            .execute("UPDATE exec_attempts SET phase = 'running', obs_quality = 'current', obs_at = ?3 WHERE run_id = ?1 AND n = ?2", params![me.run.hex(), me.n, obs_at])
            .unwrap();
    };
    let observation = || {
        let core = shared.lock();
        let c = core.store.conn();
        let (run, a) = (cs::run(c, me.run).unwrap().unwrap(), cs::attempt(c, me).unwrap().unwrap());
        cs::attempt_state(c, &run, &a).unwrap().observation
    };
    let stale = u64::from(Tuning::default().stale_after_ms);
    for _ in 0..4 {
        clock.advance(stale / 3);
        age("2026-01-01T00:00:00.000Z");
        let (status, _, _) = send(&shared, c.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, vec![], 0))).await;
        assert_eq!(status, StatusCode::OK);
    }
    assert!(clock.mono_ms() > stale, "past stale_after since its last inventory");
    assert!(matches!(observation(), crate::execution::state::Observation::Current { .. }), "{:?}", observation());
}
