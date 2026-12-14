//! Review round 5 (spec/review-m2-c-r5.md) regression tests: S-A, S-B, S-C,
//! S-D, and N1 through N6.

use super::tests::{Pane, driver, raw};
use super::*;
use crate::worker::local::{forward_agent_target, parse_agent_segments};
use crate::worker::remote::tests::{entries, pair, until_phase};

/// r5-S-A: unit check of segment parsing and route rebuilding.
#[test]
fn r5_sa_agent_route_parser_rejects_traversal_and_rebuilds_known_routes() {
    for bad in [
        "/agent/v1/../../api/dockets/S-2/brief",
        "/agent/v1/%2e%2e/%2e%2e/api/dockets/S-2/brief",
        "/agent/v1/%2E%2E/api/settings",
        "/agent/v1/./brief",
        "/agent/v1//brief",
        "/agent/v1/brief/",
        "/agent/v1/images/sha256:aa%2fbb",
        "/agent/v1/images/sha256:aa%5cbb",
        "/agent/v1/images/sha256:aa\\bb",
        "/agent/v1/",
    ] {
        assert!(parse_agent_segments(bad).is_none(), "must reject {bad}");
    }
    let segs = parse_agent_segments("/agent/v1/messages/42/reply").unwrap();
    assert_eq!(forward_agent_target("POST", &segs, None).as_deref(), Some("/agent/v1/messages/42/reply"));
    assert_eq!(forward_agent_target("GET", &segs, None), None, "wrong method");
    let wait = parse_agent_segments("/agent/v1/messages/wait").unwrap();
    assert_eq!(forward_agent_target("GET", &wait, Some("thread=7&timeout=30")).as_deref(), Some("/agent/v1/messages/wait?thread=7&timeout=30"));
    assert_eq!(forward_agent_target("GET", &wait, Some("thread=bad")), None);
    let img = parse_agent_segments("/agent/v1/images/sha256%3Adeadbeef").unwrap();
    assert_eq!(forward_agent_target("GET", &img, None).as_deref(), Some("/agent/v1/images/sha256%3Adeadbeef"));
    let bad_img = parse_agent_segments("/agent/v1/images/not-hex").unwrap();
    assert_eq!(forward_agent_target("GET", &bad_img, None), None);
    let unknown = parse_agent_segments("/agent/v1/approve").unwrap();
    assert_eq!(forward_agent_target("POST", &unknown, None), None);
}

/// r5-S-A (probe P1): dot segments (raw `..` and percent-encoded `%2e%2e`),
/// percent-encoded slashes, empty segments, and unknown `/agent/v1/*` paths
/// are refused with 404 by the worker's proxy before any forward.
#[tokio::test]
async fn r5_sa_proxy_refuses_path_traversal_and_unknown_routes() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r5sa").await;
    driver(&b);
    let run = a.submit(pin.worker, &b.work, "First");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    let run2 = a.submit(pin.worker, &b.work, "Second secret plan");
    until_phase(&b, &a, run2, 1, AttemptPhase::Running).await;
    let docket2 = a.run(run2).docket;
    let mut p = Pane::of(&b, run);

    // P1 spelling 1: raw dot segments attempting to read another docket's brief.
    let read_raw = format!(
        "curl -s --path-as-is -w '\\n%{{http_code}}' --unix-socket \"$WH_SOCKET\" -H \"Authorization: Bearer $(cat \"$WH_RUN_TOKEN_FILE\")\" http://localhost/agent/v1/../../api/dockets/{docket2}/brief"
    );
    let (_, out, err) = p.sh(&read_raw).await;
    let code = out.lines().last().unwrap_or_default().trim();
    assert_eq!(code, "404", "raw .. read must be 404: {out} {err}");
    assert!(!out.contains("Second secret plan"), "must not leak docket2 brief: {out}");

    // P1 spelling 2: percent-encoded dot segments (`%2e%2e`, uppercase `%2E%2E`).
    for path in [
        format!("/agent/v1/%2e%2e/%2e%2e/api/dockets/{docket2}/brief"),
        format!("/agent/v1/%2E%2E/%2E%2E/api/dockets/{docket2}/brief"),
        format!("/agent/v1/./brief"),
        format!("/agent/v1//brief"),
        format!("/agent/v1/images/sha256:aa%2f..%2fbrief"),
        format!("/agent/v1/approve"),
    ] {
        let cmd =
            format!("curl -s --path-as-is -w '\\n%{{http_code}}' --unix-socket \"$WH_SOCKET\" -H \"Authorization: Bearer $(cat \"$WH_RUN_TOKEN_FILE\")\" http://localhost{path}");
        let (_, out, err) = p.sh(&cmd).await;
        let code = out.lines().last().unwrap_or_default().trim();
        assert_eq!(code, "404", "path {path} must be 404: {out} {err}");
    }

    // P1 write attempt: must not write another docket's intent.
    let write_raw = format!(
        "curl -s --path-as-is -w '\\n%{{http_code}}' --unix-socket \"$WH_SOCKET\" -H \"Authorization: Bearer $(cat \"$WH_RUN_TOKEN_FILE\")\" -H 'Content-Type: application/json' -H 'X-Wheelhouse: cli' -d '{{\"body\":\"PWNED by run 1\"}}' http://localhost/agent/v1/../../api/dockets/{docket2}/intent"
    );
    let (_, out, err) = p.sh(&write_raw).await;
    let code = out.lines().last().unwrap_or_default().trim();
    assert_eq!(code, "404", "raw .. write must be 404: {out} {err}");
    assert!(!entries(&a, &docket2).iter().any(|x| x.body.as_deref() == Some("PWNED by run 1")), "docket2 must be untouched");

    // Legitimate `/agent/v1/brief` still works.
    let (_, out, err) = p.wh("brief").await;
    assert!(out.contains("First"), "own brief still works: {out} {err}");
}

/// r5-S-B (probe P2): `/worker/local/v1/exec` requires the live registered
/// wrapper or a process under it. An outside caller posting `{ok:false}` is
/// refused (403), the run stays Running, its own `wh` and hooks keep
/// reaching the Studio, and the worker's local hub creates no stray docket.
#[tokio::test]
async fn r5_sb_exec_refuses_outsider_and_never_falls_through_to_local_tracker() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r5sb1").await;
    driver(&b);
    let run = a.submit(pin.worker, &b.work, "Second");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    let l = b.w.read(crate::worker::open_launches).unwrap().into_iter().find(|l| l.attempt.run == run).unwrap();
    let sock = b.dir.0.join("w.sock");

    // Outsider (this test process, outside the pane's wrapper tree) posts exec {ok:false}.
    let (status, resp) = raw(&sock, "POST", "/worker/local/v1/exec", "", &json!({ "correlation": l.correlation, "ok": false, "why": "outsider" }).to_string()).await;
    assert_eq!(status, 403, "outsider /exec must be refused: {resp}");

    // The launch is untouched, the run still runs, and its own `wh` works.
    let l_after = b.w.read(|t| t.launch(l.binding, l.spawn)).unwrap().unwrap();
    assert!(l_after.ran(), "outsider must not clear ran()");
    let mut p = Pane::of(&b, run);
    let (rc, out, err) = p.wh("brief").await;
    assert_eq!(rc, 0, "wh brief still works: {out} {err}");
    assert!(out.contains("Second"), "brief is run's own: {out}");

    // A hook from the pane reaches the Studio and never creates a docket on mbp's hub.
    let docket = a.run(run).docket;
    let hook = format!(
        "printf '%s' '{}' | '{}' hook --agent claude-code UserPromptSubmit",
        json!({ "session_id": "s-9", "prompt": "Prompt after outsider" }),
        crate::control::dispatch::tests::wh_bin().display()
    );
    let (rc, out, err) = p.sh(&hook).await;
    assert_eq!(rc, 0, "hook: {out} {err}");
    super::tests::until("Studio gets the prompt", || entries(&a, &docket).iter().any(|x| x.body.as_deref() == Some("Prompt after outsider"))).await;
    assert!(b.hub.lock().store.docket_ids().unwrap().is_empty(), "mbp's own hub must have no stray dockets");
}

/// r5-S-B: a remote exec failure after admission (from the wrapper's own
/// process tree) emits `ExecFailed` and `Ended {failed, exec_failed}` to
/// the control plane, ending the attempt there; and while a remote launch
/// still holds a block in the partition, `/agent/v1/hook` refuses (403)
/// instead of falling through to the local tracker.
#[tokio::test]
async fn r5_sb_remote_exec_failure_ends_attempt_on_control_plane_and_held_block_refuses_fallback() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r5sb2").await;
    driver(&b);
    let run = a.submit(pin.worker, &b.work, "Exec fail test");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    let l = b.w.read(crate::worker::open_launches).unwrap().into_iter().find(|l| l.attempt.run == run).unwrap();
    let block = l.block().unwrap().to_string();
    let mut p = Pane::of(&b, run);

    // Wait until the mirror shows the pane with its foreground pid, so
    // `legacy_hook` would otherwise accept a hook from this pane if the
    // remote-partition guard didn't block it.
    b.until("mirror shows pane pid", || b.hub.lock().mirror.panes.get(&block).and_then(|p| p.pid).is_some()).await;
    // First verify the fallback guard directly: mark exec as Failed while
    // partition still holds the block, then post /agent/v1/hook from the pane.
    b.w.tx(|t| t.set_exec(l.binding, &crate::execution::journal::ExecReport::Failed { why: "test".into() })).unwrap();
    assert!(b.w.partition.remote(&block).is_some(), "block still held for remote control plane");
    let hook_cmd = format!(
        "curl -s -w '\\n%{{http_code}}' --unix-socket \"$WH_SOCKET\" -H 'Content-Type: application/json' -d '{}' http://localhost/agent/v1/hook",
        json!({ "event": "UserPromptSubmit", "agent": "claude-code", "block": block, "payload": { "session_id": "s-held", "prompt": "Should not leak" } })
    );
    let (_, out, err) = p.sh(&hook_cmd).await;
    let code = out.lines().last().unwrap_or_default().trim();
    assert_eq!(code, "403", "held remote block must refuse legacy_hook fallback: {out} {err}");
    assert!(b.hub.lock().store.docket_ids().unwrap().is_empty(), "held remote block must never create a local docket");

    // Restore Started and report a real exec failure from the pane's own tree.
    b.w.tx(|t| t.set_exec(l.binding, &crate::execution::journal::ExecReport::Started)).unwrap();
    let exec_fail = format!(
        "curl -s -w '\\n%{{http_code}}' --unix-socket \"$WH_SOCKET\" -H 'Content-Type: application/json' -d '{}' http://localhost/worker/local/v1/exec",
        json!({ "correlation": l.correlation, "ok": false, "why": "could not run claude: No such file" })
    );
    let (_, out, err) = p.sh(&exec_fail).await;
    let code = out.lines().last().unwrap_or_default().trim();
    assert_eq!(code, "200", "wrapper's own /exec failure is accepted: {out} {err}");

    // The control plane must receive ExecFailed + Ended(Failed, ExecFailed).
    until_phase(&b, &a, run, 1, AttemptPhase::Ended).await;
    let at = cs::attempt(a.shared.lock().store.conn(), crate::execution::ids::AttemptRef { run, n: 1 }).unwrap().unwrap();
    assert_eq!(
        (at.outcome, at.end_reason),
        (Some(crate::execution::codes::Outcome::Failed), Some(crate::execution::codes::ReasonCode::ExecFailed)),
        "remote exec failure must end attempt failed/exec_failed on control plane"
    );
    let has_exec_failed: i64 = a.shared.lock().store.conn().query_row("SELECT count(*) FROM exec_events WHERE bytes LIKE '%\"type\":\"exec_failed\"%'", [], |r| r.get(0)).unwrap();
    assert_eq!(has_exec_failed, 1, "ExecFailed event must reach control plane");
}
