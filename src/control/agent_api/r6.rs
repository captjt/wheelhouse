//! Review round 6 (spec/review-m2-c-r6.md) regression tests: r6-1 (Q3, Q4,
//! real wrapper exec failure), r6-2 (Q5), and N4 interpreter normalization.

use super::*;
use crate::worker::remote::tests::{pair, until_phase};

/// r6-2 (probe Q5): if a worker crashes with `exec: failed` journaled and
/// no `Ended` event emitted yet, `settle_remote` (and boot recovery) must
/// still end the remote attempt `Failed/ExecFailed` once its process is gone,
/// never leaving the control plane `Running` forever.
#[tokio::test]
async fn r6_2_q5_exec_failed_journaled_without_end_recovers_once_gone() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r6q5").await;
    let run = a.submit(pin.worker, &b.work, "Q5 run");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    b.until("the agent ran", || b.ran().is_some()).await;
    let l = b.w.read(crate::worker::open_launches).unwrap().into_iter().find(|l| l.attempt.run == run).unwrap();
    let block = l.block().unwrap().to_string();

    // Simulate a crash right after journaling `exec: failed` alone.
    b.w.tx(|t| t.set_exec(l.binding, &crate::execution::journal::ExecReport::Failed { why: "crash after set_exec".into() })).unwrap();
    b.quit(&block);

    // Within a few seconds, `settle_remote` must see the pane gone and end
    // the remote attempt as `Failed / ExecFailed` on the control plane.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        if a.attempt(run, 1).phase == AttemptPhase::Ended {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "Q5: remote attempt stuck at {:?} after exec:failed + quit", a.attempt(run, 1).phase);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let at = a.attempt(run, 1);
    assert_eq!(
        (at.outcome, at.end_reason),
        (Some(crate::execution::codes::Outcome::Failed), Some(crate::execution::codes::ReasonCode::ExecFailed)),
        "Q5 must end Failed/ExecFailed"
    );
}
