//! Round 4's regression tests on two hubs (step 2 of
//! spec/review-m2-a-r1.md, after M1-D1's merge): each fails at `8a56c94`,
//! the merge.

use super::tests::*;
use super::*;
use crate::control::store as cs;
use crate::execution::ids::RunId;
use crate::execution::state::AttemptPhase;

/// `Plane::submit`, onto `docket`, which is open already.
fn submit_on(a: &Plane, docket: &str, worker: WorkerId, folder: &std::path::Path, prompt: &str) -> RunId {
    let spec = json!({
        "v": 1, "target": { "kind": "docket", "docket": docket }, "role": { "kind": "agent" }, "agent": { "app": "claude-code" },
        "prompt": { "text": prompt }, "workspace": { "kind": "folder", "path": folder }, "placement": { "mode": "pin", "worker": worker },
    });
    let req: crate::execution::spec::RunRequest = serde_json::from_value(json!({ "v": 1, "request_id": cs::new_id(), "spec": spec })).unwrap();
    crate::control::dispatch::submit(
        &a.shared,
        &crate::control::dispatch::Submitter::Owner,
        req,
        crate::control::dispatch::Origin::Api,
        crate::control::dispatch::PolicyInput::start(),
    )
    .unwrap()
    .run
}

fn status(a: &Plane, docket: &str) -> String {
    a.shared.lock().store.state(docket).unwrap().unwrap().status
}

fn cancel(a: &Plane, run: RunId) {
    crate::control::dispatch::cancel(
        &a.shared,
        &crate::control::dispatch::Submitter::Owner,
        run,
        crate::control::dispatch::Cancel { expected_revision: None, expected_attempt: None, pane: crate::control::dispatch::Pane::Close, reason: None, command: None },
    )
    .unwrap();
}

/// Proto-S4 and V12: a remote run's end takes the embedded path's status
/// rule. Its docket isn't closed while another run on it hasn't ended (one
/// queued here); with none left, it's set done.
#[tokio::test]
async fn r4_proto_s4_a_remote_end_leaves_a_docket_open_while_another_run_is_live() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r4-v12").await;
    let run = a.submit(pin.worker, &b.work, "first");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    b.until("the agent ran", || b.ran().is_some_and(|r| r.len() == 3)).await;
    let docket = a.run(run).docket;
    // A second run on the docket, queued behind its worker's drain.
    a.command(pin.worker, "drain", "a moment").unwrap();
    b.until("drained", || b.w.link(pin.control).draining).await;
    let second = submit_on(&a, &docket, pin.worker, &b.work, "second");
    b.until("the second waits", || a.run(second).status == crate::execution::state::RunStatus::Queued).await;
    let block = cs::binding_of(a.shared.lock().store.conn(), AttemptRef { run, n: 1 }).unwrap().unwrap().block.unwrap();
    b.quit(&block);
    until_phase(&b, &a, run, 1, AttemptPhase::Ended).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_ne!(status(&a, &docket), "done", "a run on it is live (V12)");
    // The second ends too: nothing live, but closing it is the owner's or
    // the next release's, never the queue's (V12).
    cancel(&a, second);
    b.until("the second ended", || a.run(second).status == crate::execution::state::RunStatus::Ended).await;
    assert_ne!(status(&a, &docket), "done");
}

/// Proto-S4: a remote cancel's end (A21, its process gone) sets the docket
/// done when it was the last agent and no run is live, as the embedded
/// path's A19t does for a canceled run.
#[tokio::test]
async fn r4_proto_s4_a_remote_cancel_sets_its_docket_done_as_an_embedded_one_does() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r4-a21").await;
    let run = a.submit(pin.worker, &b.work, "cancel me");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    b.until("the agent ran", || b.ran().is_some_and(|r| r.len() == 3)).await;
    let docket = a.run(run).docket;
    cancel(&a, run);
    until_phase(&b, &a, run, 1, AttemptPhase::Ended).await;
    assert_eq!(a.attempt(run, 1).outcome, Some(crate::execution::codes::Outcome::Canceled));
    b.until("its docket is done", || status(&a, &docket) == "done").await;
}

/// V13a for a remote attempt: a cancel is a standing order on its worker
/// too. Its closes fail; then the worker forgets what a restart forgets
/// (its memory of closes to try again): its journal's fence, which keeps
/// `close_pane`, still has the pane closed again once closes work, and the
/// attempt ends canceled. (A full restart here would kill a fake-rex call
/// mid-edit and leave its world locked, a stand-in's artifact.)
#[tokio::test]
async fn r4_v13_a_remote_pane_is_closed_again_from_its_journal() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r4-close").await;
    let run = a.submit(pin.worker, &b.work, "close me");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    b.until("the agent ran", || b.ran().is_some_and(|r| r.len() == 3)).await;
    b.world.edit(|w| w["fail_close"] = json!(1000));
    cancel(&a, run);
    until_phase(&b, &a, run, 1, AttemptPhase::Stopping).await;
    b.until("its close was tried and failed", || b.world.read()["fail_close"].as_i64().is_some_and(|n| n < 1000)).await;
    // What a restart forgets, forgotten; then closes work again.
    b.w.mem(|m| m.remote_close.clear());
    b.world.edit(|w| w["fail_close"] = json!(0));
    until_phase(&b, &a, run, 1, AttemptPhase::Ended).await;
    assert_eq!(a.attempt(run, 1).outcome, Some(crate::execution::codes::Outcome::Canceled));
    assert!(b.world.blocks(None).is_empty(), "its pane closed");
}
