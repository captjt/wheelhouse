//! Regression tests for a remote agent's exec report: a descendant's forged
//! exec failure (while running and while stopping), a failure journaled
//! with no end, and interpreter names when Rex gives no pid. The Q labels
//! in test names and messages name each case.

use super::tests::{Pane, driver};
use super::*;
use crate::worker::remote::tests::{entries, pair, until_phase};

/// If a worker crashes with `exec: failed` journaled and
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

/// After admission and exec, a tool/descendant inside the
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

/// During a `Pane::Keep` cancel (`Stopping`), a descendant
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

/// A real `wh __activate` whose `execvp` fails posts `ok: false` from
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

/// When Rex omits `pid` (`pid: None`), `launch_of` normalizes
/// process names so `/bin/sh` (`ps comm` = `bash` on macOS) and `pi`
/// (`mirror.rs:655` rewrites `node`/`bun` to `"pi"`) match, while a shell
/// like `zsh` against a non-shell process is still refused.
#[tokio::test]
async fn r6_nits_n4_process_matching_handles_sh_bash_and_pi_interpreters() {
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use tower::ServiceExt;

    use crate::execution::ids::{ActivationId, AttemptRef, BindingId, ControlId, CorrelationId, RunId};
    use crate::execution::journal::{CreateOutcome, ExecReport, WrapperRegistration};
    use crate::execution::wire::{Activate, Launch};
    use crate::mirror::Coverage;
    use crate::worker::journal::random_id;
    use crate::worker::local::{self, Peer};
    use crate::worker::observe::{Observe, PaneView, Seen};
    use crate::worker::{Settings, Worker, rex};

    // Spawn `/bin/bash -c "sleep 30; true"` (avoiding shell exec optimization
    // of a single command) so `ps comm` is `bash`, while the mirror reports
    // `process: "sh"` with `pid: None`.
    let mut child = std::process::Command::new("/bin/bash").args(["-c", "sleep 30; true"]).spawn().unwrap();
    let child_pid = child.id();

    struct NamedNoPidObserve(&'static str);
    impl Observe for NamedNoPidObserve {
        fn coverage(&self) -> Coverage {
            Coverage::Complete
        }
        fn connected(&self) -> bool {
            true
        }
        fn pane(&self, block: &str) -> Seen {
            Seen::Here(PaneView { block: block.into(), session: "session:1".into(), process: Some(self.0.into()), pid: None, current: true, ..Default::default() })
        }
        fn panes(&self) -> Vec<PaneView> {
            vec![]
        }
    }

    let check_case = |tag: &'static str, proc_name: &'static str, pid: u32| async move {
        let dir = crate::worker::journal::temp_dir(tag);
        let mut settings = Settings::new("/bin/wh".into(), dir.0.join("w.sock"));
        settings.path = Some("/usr/bin:/bin".into());
        let w = Worker::open(&dir.0.join("worker"), settings, std::sync::Arc::new(NamedNoPidObserve(proc_name)), rex::RexAdapter::open(Default::default())).unwrap();
        let control = ControlId(random_id());
        w.tx(|t| {
            let p = format!("control.{control}.");
            t.set_meta(&format!("{p}key"), &format!("ed25519:{}", "00".repeat(32)))?;
            t.set_meta(&format!("{p}worker_id"), &w.worker.hex())?;
            t.set_meta(&format!("{p}enrollment"), "1")?;
            t.set_meta(&format!("{p}endpoint"), "http://127.0.0.1:1")?;
            t.set_meta(&format!("{p}label"), "studio")?;
            t.set_meta(&format!("{p}authority"), "1")?;
            Ok(())
        })
        .unwrap();
        let attempt = AttemptRef { run: RunId(random_id()), n: 1 };
        let binding = BindingId(random_id());
        let corr = CorrelationId(random_id());
        let act = Activate {
            attempt,
            activation: ActivationId(random_id()),
            binding,
            generation: 1,
            intent_revision: 1,
            ttl_ms: 60_000,
            launch: Launch { argv: vec!["/bin/sh".into()], env: Default::default(), unset: vec![], cwd: "/tmp".into(), then_deliver: None, token: true, disable_codex_mcp: false },
            results: vec![],
            docket: None,
            lineage_generation: None,
        };
        w.tx(|t| {
            t.put_launch(control, attempt, binding, 1, 1, corr, None)?;
            t.set_create(binding, 1, &CreateOutcome::Created { session: "session:1".into(), window: None, block: "block:r6n4".into() })?;
            t.set_registered(binding, 1, &WrapperRegistration { block: "block:r6n4".into(), pid, at: crate::time::now_ms() })?;
            t.put_activation(control, &act, w.boot, w.mono_ms() + 60_000)?;
            t.consume_at(binding, 1, Some((w.boot, w.mono_ms())))?;
            t.set_exec(binding, &ExecReport::Started)?;
            Ok(())
        })
        .unwrap();
        let l = w.read(|t| t.launch(binding, 1)).unwrap().unwrap();
        let token = w.run_secret(&l);

        let app = local::with_agents(local::router(w.clone()), w.clone(), None);
        let mut req = Request::builder().method("GET").uri("/agent/v1/brief").header("authorization", format!("Bearer {token}")).body(Body::empty()).unwrap();
        req.extensions_mut().insert(ConnectInfo(Peer { pid: Some(pid as i32), uid: None }));
        app.oneshot(req).await.unwrap().status().as_u16()
    };

    // 503 means `launch_of` matched and attempted to forward to 127.0.0.1:1
    // (as opposed to 403 when `launch_of` rejects the process name).
    let st_sh = check_case("r6n4sh", "sh", child_pid).await;
    let _ = child.kill();
    let _ = child.wait();
    assert_ne!(st_sh, 403, "sh/bash normalization with pid: None must not be refused 403 (got {st_sh})");

    // If `node` is installed, also verify `mirror.rs:655`'s `"pi"` rewrite
    // against a live `node` process end-to-end.
    if let Ok(mut node) = std::process::Command::new("node").args(["-e", "setTimeout(() => {}, 30000)"]).spawn() {
        let node_pid = node.id();
        let st_pi = check_case("r6n4pi", "pi", node_pid).await;
        let st_zsh = check_case("r6n4zsh", "zsh", node_pid).await;
        let _ = node.kill();
        let _ = node.wait();
        assert_ne!(st_pi, 403, "pi/node with pid: None must not be refused 403 (got {st_pi})");
        assert_eq!(st_zsh, 403, "zsh/node mismatch with pid: None must still be refused 403");
    }

    // Unit coverage for normalization and interpreter mapping (`mirror.rs:655`).
    assert!(local::pane_process_matches("pi", "node", "wh"));
    assert!(local::pane_process_matches("pi", "bun", "wh"));
    assert!(local::pane_process_matches("/usr/local/bin/pi", "node", "wh"));
    assert!(local::pane_process_matches("sh", "bash", "wh"));
    assert!(local::pane_process_matches("-bash", "/bin/sh", "wh"));
    assert!(local::pane_process_matches("wh", "claude", "wh"));
    assert!(!local::pane_process_matches("zsh", "node", "wh"));
    assert!(!local::pane_process_matches("zsh", "claude", "wh"));
}
