//! Review round 2 (spec/review-m2-c-r2.md): the wrapper's pid checks are
//! strict. `/register` takes the caller's own pid or an ancestor's, live
//! or not nothing else; `/activate` only from the live registered wrapper
//! or below it.

use super::tests::raw;
use super::*;
use crate::worker::local::{Ancestry, may_activate, may_register};
use crate::worker::remote::tests::{pair, until_phase};

/// A process tree: 1 ← 10 (a shell) ← 20 (curl); 1 ← 30 (unrelated).
fn tree() -> Ancestry {
    [(1, (0, "launchd")), (10, (1, "bash")), (20, (10, "curl")), (30, (1, "zsh"))].into_iter().map(|(p, (pp, n))| (p, (pp, n.to_string()))).collect()
}

#[test]
fn r3_register_takes_the_callers_own_pid_or_an_ancestors() {
    let t = tree();
    assert!(may_register(&t, 20, 20), "its own");
    assert!(may_register(&t, 20, 10), "its parent: fake-rex's played wrapper, whose curl calls");
    assert!(!may_register(&t, 20, 30), "an unrelated live pid");
    assert!(!may_register(&t, 20, 99_999), "a dead pid, or one no process has");
    assert!(!may_register(&t, 10, 20), "a child's");
}

#[test]
fn r3_activate_only_from_the_live_wrapper_or_below_it() {
    let t = tree();
    assert!(may_activate(&t, 10, 10), "the wrapper itself");
    assert!(may_activate(&t, 20, 10), "a process under it");
    assert!(!may_activate(&t, 30, 10), "outside its tree");
    let mut dead = t.clone();
    dead.remove(&10);
    assert!(!may_activate(&dead, 10, 10) && !may_activate(&dead, 20, 10), "a dead wrapper's activate is refused");
}

/// Over the worker's socket, from this test's own process: a dead pid and
/// an unrelated live one are refused at `/register`; this process's parent
/// passes the check (and finds no launch); `/activate` for a live run's
/// launch, from outside its wrapper's tree, is refused.
#[tokio::test]
async fn r3_the_worker_socket_holds_the_strict_rule() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r3pid").await;
    let sock = b.dir.0.join("w.sock");
    let register = |pid: u32| json!({ "correlation": cs::new_id(), "block": "block:x", "pid": pid }).to_string();
    let dead = {
        let mut c = std::process::Command::new("true").spawn().unwrap();
        let pid = c.id();
        c.wait().unwrap();
        pid
    };
    let (status, resp) = raw(&sock, "POST", "/worker/local/v1/register", "", &register(dead)).await;
    assert_eq!(status, 403, "a dead pid: {resp}");
    let (status, resp) = raw(&sock, "POST", "/worker/local/v1/register", "", &register(1)).await;
    assert_eq!(status, 403, "an unrelated live pid: {resp}");
    let (status, resp) = raw(&sock, "POST", "/worker/local/v1/register", "", &register(std::os::unix::process::parent_id())).await;
    assert_eq!(status, 404, "its parent passes the check: {resp}");
    // A live run: its real wrapper registered and activated itself.
    let run = a.submit(pin.worker, &b.work, "First");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    let l = b.w.read(crate::worker::open_launches).unwrap().into_iter().find(|l| l.attempt.run == run).unwrap();
    let (status, resp) = raw(&sock, "POST", "/worker/local/v1/activate", "", &json!({ "correlation": l.correlation }).to_string()).await;
    assert_eq!(status, 403, "outside the wrapper's tree: {resp}");
}
