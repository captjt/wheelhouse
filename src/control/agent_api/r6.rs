//! Review round 6 (spec/review-m2-c-r6.md) regression tests: r6-1 (Q3, Q4,
//! real wrapper exec failure), r6-2 (Q5), and N4 interpreter normalization.

use super::tests::{Pane, driver};
use super::*;
use crate::worker::remote::tests::{entries, pair, until_phase};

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

/// r6-1 (probe Q3): after admission and exec, a tool/descendant inside the
/// agent's pane posting `/worker/local/v1/exec { ok: false }` (once or twice)
/// must be refused with 403. The run must stay `Running`, `ran()` must stay
/// true, the pane must stay open, and the agent's own `wh brief` and hooks
/// must keep working.
#[tokio::test]
async fn r6_1_q3_descendant_exec_fail_while_running_is_refused() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r6q3").await;
    driver(&b);
    let run = a.submit(pin.worker, &b.work, "Q3 running run");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    let l = b.w.read(crate::worker::open_launches).unwrap().into_iter().find(|l| l.attempt.run == run).unwrap();
    let mut p = Pane::of(&b, run);

    // Post ok:false twice from a shell tool under the agent.
    for n in [1, 2] {
        let cmd = format!(
            "curl -s -w '\\n%{{http_code}}' --unix-socket \"$WH_SOCKET\" -H 'Content-Type: application/json' -d '{}' http://localhost/worker/local/v1/exec",
            json!({ "correlation": l.correlation, "ok": false, "why": format!("Q3 spoof #{n}") })
        );
        let (_, out, err) = p.sh(&cmd).await;
        let code = out.lines().last().unwrap_or_default().trim();
        assert_eq!(code, "403", "Q3 post #{n} from descendant must be refused: {out} {err}");
    }

    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(a.attempt(run, 1).phase, AttemptPhase::Running, "Q3 must stay Running on control plane");
    let l_after = b.w.read(|t| t.launch(l.binding, l.spawn)).unwrap().unwrap();
    assert!(l_after.ran(), "Q3 must keep exec=Started");
    let (rc, out, err) = p.wh("brief").await;
    assert_eq!(rc, 0, "wh brief still works after refused Q3 posts: {out} {err}");
    assert!(out.contains("Q3 running run"), "brief matches run: {out}");

    // Hooks from the agent still reach Studio and never leak locally.
    let docket = a.run(run).docket;
    let hook = format!(
        "printf '%s' '{}' | '{}' hook --agent claude-code UserPromptSubmit",
        json!({ "session_id": "s-q3", "prompt": "Q3 still alive" }),
        crate::control::dispatch::tests::wh_bin().display()
    );
    let (rc, out, err) = p.sh(&hook).await;
    assert_eq!(rc, 0, "hook after Q3: {out} {err}");
    super::tests::until("Studio gets Q3 prompt", || entries(&a, &docket).iter().any(|x| x.body.as_deref() == Some("Q3 still alive"))).await;
    assert!(b.hub.lock().store.docket_ids().unwrap().is_empty(), "mbp must have no stray dockets");

    // Even a call directly from the registered pid (`p == r.pid`) is refused
    // once the wrapper has exec'd into the agent (`comm != wrapper_name`).
    {
        use axum::body::Body;
        use axum::extract::ConnectInfo;
        use axum::http::Request;
        use tower::ServiceExt;

        let rpid = l.registered.as_ref().unwrap().pid as i32;
        let app = crate::worker::local::router(b.w.clone()).layer(axum::Extension(crate::peer::OnSocket));
        let mut req = Request::builder()
            .method("POST")
            .uri(crate::worker::local::EXEC)
            .header("content-type", "application/json")
            .body(Body::from(json!({ "correlation": l.correlation, "ok": false, "why": "same pid post-exec" }).to_string()))
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(crate::worker::local::Peer { pid: Some(rpid), uid: None }));
        let st = app.oneshot(req).await.unwrap().status().as_u16();
        assert_eq!(st, 403, "same pid after exec (comm != wrapper) must be refused");
    }

    // Calling Worker::exec(ok:false) after exec is already Failed or Refused is a no-op.
    b.w.tx(|t| t.set_exec(l.binding, &crate::execution::journal::ExecReport::Failed { why: "first".into() })).unwrap();
    let res = b.w.exec(&crate::worker::local::ExecBody { correlation: l.correlation, ok: false, why: Some("second".into()) }).await.unwrap();
    assert_eq!(res.status().as_u16(), 200);
    let after_failed = b.w.read(|t| t.launch(l.binding, l.spawn)).unwrap().unwrap();
    assert!(
        matches!(after_failed.activation.as_ref().and_then(|a| a.exec.as_ref()), Some(crate::execution::journal::ExecReport::Failed { why }) if why == "first"),
        "second ok:false after Failed must be a no-op, not overwrite with Refused"
    );
    b.w.tx(|t| t.set_exec(l.binding, &crate::execution::journal::ExecReport::Refused { why: "already refused".into() })).unwrap();
    let res = b.w.exec(&crate::worker::local::ExecBody { correlation: l.correlation, ok: false, why: Some("third".into()) }).await.unwrap();
    assert_eq!(res.status().as_u16(), 200);
    let after_refused = b.w.read(|t| t.launch(l.binding, l.spawn)).unwrap().unwrap();
    assert!(
        matches!(after_refused.activation.as_ref().and_then(|a| a.exec.as_ref()), Some(crate::execution::journal::ExecReport::Refused { why }) if why == "already refused"),
        "ok:false after Refused must be a no-op"
    );
}

/// r6-1 (probe Q4): during a `Pane::Keep` cancel (`Stopping`), a descendant
/// posting `/worker/local/v1/exec { ok: false }` must be refused with 403 and
/// must never emit `Stopped { process_gone: true }` while the agent is still
/// running.
#[tokio::test]
async fn r6_1_q4_descendant_exec_fail_while_stopping_never_forges_stop_proof() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r6q4").await;
    driver(&b);
    let run = a.submit(pin.worker, &b.work, "Q4 stopping run");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    let l = b.w.read(crate::worker::open_launches).unwrap().into_iter().find(|l| l.attempt.run == run).unwrap();
    let mut p = Pane::of(&b, run);

    // Cancel with Pane::Keep: attempt enters Stopping while agent stays alive.
    crate::control::dispatch::cancel(
        &a.shared,
        &crate::control::dispatch::Submitter::Owner,
        run,
        crate::control::dispatch::Cancel { expected_revision: None, expected_attempt: None, pane: crate::control::dispatch::Pane::Keep, reason: None, command: None },
    )
    .unwrap();
    until_phase(&b, &a, run, 1, AttemptPhase::Stopping).await;

    let cmd = format!(
        "curl -s -w '\\n%{{http_code}}' --unix-socket \"$WH_SOCKET\" -H 'Content-Type: application/json' -d '{}' http://localhost/worker/local/v1/exec",
        json!({ "correlation": l.correlation, "ok": false, "why": "Q4 forged stop" })
    );
    let (_, out, err) = p.sh(&cmd).await;
    let code = out.lines().last().unwrap_or_default().trim();
    assert_eq!(code, "403", "Q4 post from descendant during Stopping must be refused: {out} {err}");

    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(a.attempt(run, 1).phase, AttemptPhase::Stopping, "Q4 must stay Stopping while agent is alive");
    let stopped_events: i64 = a.shared.lock().store.conn().query_row("SELECT count(*) FROM exec_events WHERE bytes LIKE '%\"type\":\"stopped\"%'", [], |r| r.get(0)).unwrap();
    assert_eq!(stopped_events, 0, "no Stopped event may be emitted while agent runs");
    let (rc, out, err) = p.sh("echo still-here").await;
    assert_eq!(rc, 0, "agent still runs in pane: {out} {err}");
    assert_eq!(out.trim(), "still-here");
}

/// r6-1: a real `wh __activate` whose `execvp` fails posts `ok: false` from
/// its own wrapper pid (`comm == wh`), exits 127, and once the process is
/// seen gone `settle_remote` ends the attempt `Failed/ExecFailed` on the
/// control plane with one `ExecFailed` event.
#[tokio::test]
async fn r6_1_real_wrapper_exec_failure_ends_remote_attempt_once_gone() {
    use std::os::unix::fs::PermissionsExt;

    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r6wrap").await;
    // Make the stand-in `claude` non-executable so real `wh __activate`
    // passes `/exec {ok:true}`, fails `execvp`, posts `/exec {ok:false}`,
    // and exits with EXIT_EXEC (127).
    let claude = b.dir.0.join("bin/claude");
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o644)).unwrap();

    let run = a.submit(pin.worker, &b.work, "Real wrapper exec fail");
    until_phase(&b, &a, run, 1, AttemptPhase::Ended).await;

    let at = a.attempt(run, 1);
    assert_eq!(
        (at.outcome, at.end_reason),
        (Some(crate::execution::codes::Outcome::Failed), Some(crate::execution::codes::ReasonCode::ExecFailed)),
        "real wrapper execvp failure must end Failed/ExecFailed"
    );
    let exec_failed: i64 = a.shared.lock().store.conn().query_row("SELECT count(*) FROM exec_events WHERE bytes LIKE '%\"type\":\"exec_failed\"%'", [], |r| r.get(0)).unwrap();
    assert_eq!(exec_failed, 1, "exactly one ExecFailed event must reach control plane");
}
