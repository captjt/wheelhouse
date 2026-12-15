//! Fault points (docs/fleet-v2.md §14.2, T05): the named places where a
//! test build of the hub dies, as a crash or a `kill -9` would, so what a
//! restart recovers can be checked against what each one leaves behind.
//!
//! Only a build with the `faults` feature (and `cargo test`'s) has them. In
//! any other build `point` is an empty inline function: the release binary
//! carries no fault point and none of their names (`scripts/t05-e2e.sh`
//! checks it).
//!
//! `WH_FAULT=<name>` arms one point: the process aborts the first time it
//! gets there. `WH_FAULT=<name>@<n>` aborts the n-th time instead.

/// Every point, in the order of §14.2's table, and where its one-line call is.
#[cfg(any(test, feature = "faults"))]
#[rustfmt::skip]
pub const POINTS: &[&str] = &[
    // control/accept.rs `submit_in`: the run's accept committed, its reply not sent.
    "accept.commit",
    // control/dispatch.rs `commit_plan_with`: the scheduler planned offers, nothing committed yet (M3, T06).
    "dispatch.planned",
    // control/dispatch.rs `commit_plan_with`: A1 committed, the Offer in the outbox (M1 T05).
    "dispatch.commit",
    // control/dispatch.rs `after_commit`: offers committed and booked, before waking links (M3, T06).
    "dispatch.committed",
    // worker/commands.rs `offer`: the reservation journaled, `Reserved` not sent.
    "reserve.journal",
    // worker/commands.rs `bind`: the launch intent journaled, create not called.
    "launch.intent",
    // worker/commands.rs `bind`'s create: Rex made the pane, its receipt not journaled.
    "launch.created",
    // worker/local.rs `register`: the registration journaled, the wrapper not answered.
    "wrapper.registered",
    // control/embedded.rs `exchange`: A10's Activate committed, the worker not told.
    "activate.issued",
    // worker/local.rs `try_activate`: the activation consumed, the wrapper not answered.
    "activate.consumed",
    // worker/local.rs `exec`: the journal says `admitting`, A11 not committed.
    "exec.admitting",
    // worker/local.rs `exec`: A11 committed, `exec: started` and the 200 not yet.
    "exec.admitted",
    // agents.rs `let_go`: a pane's release, before its commit.
    "tracker.release",
    // agents.rs `let_go`: the release committed, its Settle not handed on (the table's "after the commit").
    "tracker.released",
    // control/embedded.rs `exchange`: a worker's events admitted, the ack not sent.
    "admit.commit",
    // worker/checkpoint.rs `cut`: checkpoint blobs uploaded, CheckpointReady not journaled (M4).
    "checkpoint.cut",
    // control/results.rs `admit`: result blobs verified, exec_results row not committed (M4).
    "results.admit",
    // control/lineages.rs `move_lineage`: lineage moved in control store, callers not notified (M4).
    "lineage.move",
    // control/publisher/mod.rs `process_authorized`: E5 committed, request not sent (M4, T15).
    "publisher.sending",
    // control/publisher/mod.rs `process_authorized`: provider answered, E6 not committed (M4, T15).
    "publisher.sent",
    // control/publisher/mod.rs `process_authorized`: E6 committed, durable hook not run (M4, T15).
    "publisher.confirmed",
];

#[cfg(test)]
thread_local! {
    /// A test's in-process kill arm: the named point panics instead of calling
    /// `std::process::abort()`, so a test can catch the unwind and reopen the
    /// scratch store as a restarted control plane.
    static TEST_KILL: std::cell::RefCell<Option<&'static str>> = const { std::cell::RefCell::new(None) };
}

/// Arm a fault point for the current thread in unit tests: hitting it panics
/// once with `"fault: <name> (test kill)"` and clears the arm on drop.
#[cfg(test)]
pub struct TestKillGuard;

#[cfg(test)]
impl Drop for TestKillGuard {
    fn drop(&mut self) {
        TEST_KILL.with(|c| *c.borrow_mut() = None);
    }
}

#[cfg(test)]
pub fn arm_test_kill(name: &'static str) -> TestKillGuard {
    assert!(POINTS.contains(&name), "{name} isn't in fault::POINTS");
    TEST_KILL.with(|c| *c.borrow_mut() = Some(name));
    TestKillGuard
}

/// Die here when `WH_FAULT` names this point (and this is its n-th time).
#[cfg(any(test, feature = "faults"))]
pub fn point(name: &'static str) {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[cfg(test)]
    if TEST_KILL.with(|c| {
        if *c.borrow() == Some(name) {
            *c.borrow_mut() = None;
            true
        } else {
            false
        }
    }) {
        panic!("fault: {name} (test kill)");
    }

    struct Armed {
        name: String,
        nth: u64,
        seen: AtomicU64,
    }
    static ARMED: OnceLock<Option<Armed>> = OnceLock::new();
    debug_assert!(POINTS.contains(&name), "{name} isn't in fault::POINTS");
    let armed = ARMED.get_or_init(|| {
        let v = std::env::var("WH_FAULT").ok().filter(|v| !v.is_empty())?;
        let (name, nth) = match v.split_once('@') {
            Some((n, k)) => (n.to_string(), k.parse::<u64>().unwrap_or(1).max(1)),
            None => (v, 1),
        };
        if !POINTS.contains(&name.as_str()) {
            say!("fault: WH_FAULT names {name}, which isn't a fault point: nothing is armed");
            return None;
        }
        say!("fault: armed at {name}, time {nth}");
        Some(Armed { name, nth, seen: AtomicU64::new(0) })
    });
    let Some(a) = armed else { return };
    if a.name != name {
        return;
    }
    if a.seen.fetch_add(1, Ordering::SeqCst) + 1 == a.nth {
        say!("fault: {name} (time {}): a fault point aborts the hub here", a.nth);
        std::process::abort();
    }
}

/// No fault points in this build.
#[cfg(not(any(test, feature = "faults")))]
#[inline(always)]
pub fn point(_name: &'static str) {}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each point is called once, by its name, and every call names a point
    /// in `POINTS`: the list is the whole of them.
    #[test]
    fn every_point_is_called_once_and_listed() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut calls: Vec<String> = Vec::new();
        fn walk(dir: &std::path::Path, calls: &mut Vec<String>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, calls);
                } else if p.extension().is_some_and(|x| x == "rs") && !p.ends_with("fault.rs") {
                    let text = std::fs::read_to_string(&p).unwrap();
                    for (i, _) in text.match_indices("fault::point(\"") {
                        let rest = &text[i + "fault::point(\"".len()..];
                        calls.push(rest[..rest.find('"').unwrap()].to_string());
                    }
                }
            }
        }
        walk(&src, &mut calls);
        calls.sort();
        let mut listed: Vec<String> = POINTS.iter().map(|s| s.to_string()).collect();
        listed.sort();
        assert_eq!(calls, listed, "each point in fault::POINTS has exactly one call");
    }

    /// Unarmed (no `WH_FAULT` in a test run), a point does nothing.
    #[test]
    fn an_unarmed_point_does_nothing() {
        assert!(std::env::var("WH_FAULT").is_err(), "tests run unarmed");
        for p in POINTS {
            point(p);
        }
    }

    /// An in-process test kill arm panics once on its named point and clears itself.
    #[test]
    fn a_test_kill_arm_panics_once_at_its_point() {
        let hit = std::panic::catch_unwind(|| {
            let _guard = arm_test_kill("dispatch.planned");
            point("dispatch.committed");
            point("dispatch.planned");
        });
        assert!(hit.is_err(), "armed point panicked");
        // Cleared after firing: calling it again does nothing.
        point("dispatch.planned");
    }
}
