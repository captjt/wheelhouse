//! Regression tests for the agent routes and the worker's local socket:
//! path segments, who may post an exec report or a hook, an activation
//! left unconsumed across a restart, a socket with no peer pid, and the
//! bearer, activation and process checks beside them.

use super::tests::{Pane, driver, raw};
use super::*;
use crate::worker::local::{forward_agent_target, parse_agent_segments};
use crate::worker::remote::tests::{entries, pair, until_phase};

/// A unit check of segment parsing and route rebuilding.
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
    for (method, path, q, want) in [
        ("GET", "/agent/v1/show", Some("docket=S-141"), Some("/agent/v1/show?docket=S-141")),
        ("GET", "/agent/v1/show", Some("docket=../S-2"), None),
        ("POST", "/agent/v1/intent", None, Some("/agent/v1/intent")),
        ("POST", "/agent/v1/set", None, Some("/agent/v1/set")),
        ("GET", "/agent/v1/whoami", None, Some("/agent/v1/whoami")),
        ("GET", "/agent/v1/messages", None, Some("/agent/v1/messages")),
        ("GET", "/agent/v1/messages/42", None, Some("/agent/v1/messages/42")),
        ("POST", "/agent/v1/memory/forget", None, Some("/agent/v1/memory/forget")),
        ("POST", "/agent/v1/memory/context", None, Some("/agent/v1/memory/context")),
        ("GET", "/agent/v1/checks", None, Some("/agent/v1/checks")),
        ("GET", "/agent/v1/checks", Some("repo=acme/api"), Some("/agent/v1/checks?repo=acme/api")),
        ("GET", "/agent/v1/checks", Some("repo=../bad"), None),
    ] {
        let segs = parse_agent_segments(path).unwrap();
        assert_eq!(forward_agent_target(method, &segs, q).as_deref(), want, "{method} {path} ?{q:?}");
    }
}

/// Dot segments (raw `..` and percent-encoded `%2e%2e`),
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
        "/agent/v1/./brief".to_string(),
        "/agent/v1//brief".to_string(),
        "/agent/v1/images/sha256:aa%2f..%2fbrief".to_string(),
        "/agent/v1/approve".to_string(),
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

/// `/worker/local/v1/exec` requires the live registered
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

/// While a remote launch holds a block in the partition (even after
/// `exec: Failed`), `/agent/v1/hook` refuses (403) instead of falling through
/// to the local tracker; and a descendant in the pane cannot forge
/// `/worker/local/v1/exec { ok: false }` after admission (403). Real wrapper
/// exec failure is covered in `r6::r6_1_real_wrapper_exec_failure_ends_remote_attempt_once_gone`.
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
    // Mark exec as Failed while partition still holds the block, then post
    // /agent/v1/hook from the pane: must refuse (403) and never leak locally.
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

    // Restore Started and confirm a descendant in the pane cannot spoof
    // post-admission /exec { ok: false } (see `r6`).
    b.w.tx(|t| t.set_exec(l.binding, &crate::execution::journal::ExecReport::Started)).unwrap();
    let exec_fail = format!(
        "curl -s -w '\\n%{{http_code}}' --unix-socket \"$WH_SOCKET\" -H 'Content-Type: application/json' -d '{}' http://localhost/worker/local/v1/exec",
        json!({ "correlation": l.correlation, "ok": false, "why": "descendant spoof" })
    );
    let (_, out, err) = p.sh(&exec_fail).await;
    let code = out.lines().last().unwrap_or_default().trim();
    assert_eq!(code, "403", "post-admission descendant /exec failure must be refused: {out} {err}");
    assert_eq!(a.attempt(run, 1).phase, AttemptPhase::Running);
}

/// An activation received in boot 1 and never consumed before a
/// restart is voided `ActivationExpired` on boot 2, at the worker's boot. The
/// control plane must requeue the run (R4) and place attempt 2 without
/// dropping its docket or writing `run ended`.
#[tokio::test]
async fn r5_sc_unconsumed_activation_at_restart_requeues_to_attempt_2() {
    use crate::control::admit;
    use crate::control::dispatch;
    use crate::execution::codes::{Outcome, ReasonCode};
    use crate::execution::ids::AttemptRef;
    use crate::execution::journal::WrapperRegistration;
    use crate::execution::state::RunStatus;
    use crate::execution::wire::{Command, EventBody, Principal};
    use crate::mirror::Coverage;
    use crate::worker::observe::{Observe, PaneView, Seen};
    use crate::worker::recover::Pass;
    use crate::worker::{Settings, Worker, rex};

    struct GoneObserve;
    impl Observe for GoneObserve {
        fn coverage(&self) -> Coverage {
            Coverage::Complete
        }
        fn connected(&self) -> bool {
            true
        }
        fn pane(&self, _: &str) -> Seen {
            Seen::Gone
        }
        fn panes(&self) -> Vec<PaneView> {
            vec![]
        }
    }

    let mut core = crate::control::admit::tests::core();
    let (acc, me, bind, act) = crate::control::admit::tests::registered(&mut core, "c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1", "block:r5sc");
    let control = cs::control_id(core.store.conn()).unwrap();
    let worker_id = cs::attempt(core.store.conn(), me).unwrap().unwrap().worker_id.unwrap();
    let principal = Principal::Worker { worker: worker_id, enrollment: 1 };

    // Boot 1: worker journals the registered launch and the unconsumed Activate.
    let dir = crate::worker::journal::temp_dir("r5sc");
    let make_worker = || {
        let mut settings = Settings::new("/bin/wh".into(), dir.0.join("w.sock"));
        settings.path = Some("/usr/bin:/bin".into());
        Worker::open(&dir.0.join("worker"), settings, std::sync::Arc::new(GoneObserve), rex::RexAdapter::open(Default::default())).unwrap()
    };
    let w1 = make_worker();
    w1.tx(|t| {
        t.put_launch(control, me, bind.binding, bind.generation, bind.spawn, bind.correlation, None)?;
        t.set_registered(bind.binding, bind.spawn, &WrapperRegistration { block: "block:r5sc".into(), pid: 42_000, at: crate::time::now_ms() })?;
        t.put_activation(control, &act, w1.boot, w1.mono_ms() + 60_000)?;
        Ok(())
    })
    .unwrap();
    drop(w1);

    // Boot 2: worker restarts with a new BootId. `Pass::Boot` voids the
    // unconsumed activation (`ActivationExpired`) and emits `WrapperGone`.
    let w2 = make_worker();
    let _ = w2.sweep(Pass::Boot).await;
    let l = w2.read(|t| t.launch(bind.binding, bind.spawn)).unwrap().unwrap();
    assert_eq!(l.void.as_ref().map(|v| v.reason), Some(ReasonCode::ActivationExpired));
    let next_seq: i64 = core.store.conn().query_row("SELECT COALESCE(MAX(seq), 0) + 1 FROM exec_events WHERE stream = ?1", [format!("attempt:{me}")], |r| r.get(0)).unwrap();
    let events: Vec<_> = w2
        .journal(|j| j.unacked(control))
        .unwrap()
        .into_iter()
        .enumerate()
        .map(|(i, e)| crate::execution::wire::WireEvent {
            event: e.event,
            stream: e.stream,
            seq: next_seq as u64 + i as u64,
            lane: e.lane,
            digest: crate::execution::ids::Digest::of(e.bytes.as_bytes()),
            bytes: e.bytes,
        })
        .collect();
    assert!(events.iter().any(|e| matches!(serde_json::from_str::<EventBody>(&e.bytes), Ok(EventBody::WrapperGone { reason: ReasonCode::ActivationExpired, .. }))));

    // Control plane admits `WrapperGone { ActivationExpired }` and drives dispatch.
    let batch = admit::batch(&mut core, &principal, &events).unwrap();
    assert!(batch.taken.iter().all(|t| t.disposition == admit::Disposition::Admitted), "{:?}", batch.taken);
    let run_before_drive = cs::run(core.store.conn(), acc.run).unwrap().unwrap();
    assert_eq!(run_before_drive.status, RunStatus::Queued, "ActivationExpired must requeue the run via R4, not end it");
    assert_eq!(run_before_drive.requeues, 1);
    assert!(core.store.state(&acc.docket).unwrap().unwrap().is_open(), "requeued run must not drop its docket");
    let ended_entries = core.store.entries(&acc.docket).unwrap().into_iter().filter_map(|e| e.entry().ok()).filter(|e| e.kind == "observed" && e.data["event"] == "ended").count();
    assert_eq!(ended_entries, 0, "requeued attempt must not write run ended");

    // Scheduler pass places attempt 2 immediately.
    let shared = Shared::new(core);
    let _ = dispatch::pass(&shared);
    let core = shared.lock();
    let run_after = cs::run(core.store.conn(), acc.run).unwrap().unwrap();
    assert_eq!((run_after.status, run_after.current_n), (RunStatus::Placing, Some(2)), "attempt 2 must be placed");
    let a1 = cs::attempt(core.store.conn(), AttemptRef { run: acc.run, n: 1 }).unwrap().unwrap();
    let a2 = cs::attempt(core.store.conn(), AttemptRef { run: acc.run, n: 2 }).unwrap().unwrap();
    assert_eq!((a1.phase, a1.outcome, a1.end_reason), (AttemptPhase::Ended, Some(Outcome::NotStarted), Some(ReasonCode::ActivationExpired)));
    assert_eq!(a2.phase, AttemptPhase::Offered);
    let has_offer_2 = crate::control::admit::tests::commands(&core).into_iter().any(|c| matches!(c.body, Command::Offer(o) if o.attempt == AttemptRef { run: acc.run, n: 2 }));
    assert!(has_offer_2, "Offer for attempt 2 must be in outbox");
}

/// With `OnSocket` set and no peer pid (`Peer { pid: None }`
/// or missing `ConnectInfo`), `/register`, `/activate`, and `/exec` fail
/// closed with 403 instead of skipping the pid check.
#[tokio::test]
async fn r5_sd_wrapper_routes_fail_closed_on_socket_without_peer_pid() {
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use tower::ServiceExt;

    use crate::worker::local::{self, Peer};
    use crate::worker::{Settings, Worker, observe, rex};

    let dir = crate::worker::journal::temp_dir("r5sd");
    let mut settings = Settings::new("/bin/wh".into(), dir.0.join("w.sock"));
    settings.path = Some("/usr/bin:/bin".into());
    let w = Worker::open(&dir.0.join("worker"), settings, std::sync::Arc::new(observe::Later::default()), rex::RexAdapter::open(Default::default())).unwrap();

    let routes = [
        (local::REGISTER, json!({ "correlation": cs::new_id(), "block": "block:x", "pid": 1 }).to_string()),
        (local::ACTIVATE, json!({ "correlation": cs::new_id() }).to_string()),
        (local::EXEC, json!({ "correlation": cs::new_id(), "ok": false, "why": "closed" }).to_string()),
    ];
    for (uri, body) in &routes {
        for with_none_peer in [true, false] {
            let app = local::router(w.clone()).layer(axum::Extension(crate::peer::OnSocket));
            let mut req = Request::builder().method("POST").uri(*uri).header("content-type", "application/json").body(Body::from(body.clone())).unwrap();
            if with_none_peer {
                req.extensions_mut().insert(ConnectInfo(Peer { pid: None, uid: Some(501) }));
            }
            let st = app.oneshot(req).await.unwrap().status().as_u16();
            assert_eq!(st, 403, "{uri} with OnSocket and no peer pid (ConnectInfo={with_none_peer}) must fail closed");
        }
    }
}

/// Constant-time bearer comparison.
#[test]
fn r5_n1_constant_time_bearer_eq() {
    use crate::worker::local::ct_eq;
    assert!(ct_eq(b"whrun1_abcdef", b"whrun1_abcdef"));
    assert!(!ct_eq(b"whrun1_abcdef", b"whrun1_abcdeg"));
    assert!(!ct_eq(b"whrun1_abcdef", b"whrun1_abcde"));
    assert!(ct_eq(b"", b""));
}

/// With a populated mirror and partition: production socket
/// composition `with_agents(server::router ⊕ local::router)` + `OnSocket`
/// served by `peer::serve`. From a remote run's pane with its pid in the
/// mirror and its block held in the worker's partition, `/agent/v1/brief`
/// works (200), while prompt answers and Settings writes are refused (403)
/// by the control plane; from outside the pane, `/agent/v1/brief` is refused (403) by
/// the worker.
#[tokio::test]
async fn r5_n2_production_socket_composition_blocks_agent_answers_and_settings() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r5n2").await;
    // Install the worker on mbp's hub as `serve` / `worker::boot_into` does,
    // so `peer::agent_pids` sees the worker's partition.
    {
        let mut core = b.hub.lock();
        core.runs.worker = Some(b.w.clone());
        crate::worker::expose(&mut core, &b.w);
    }
    driver(&b);
    let run = a.submit(pin.worker, &b.work, "First");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    let block = b.w.read(crate::worker::open_launches).unwrap().into_iter().find(|l| l.attempt.run == run).unwrap().block().unwrap().to_string();
    // Wait until mbp's mirror has the pane with its foreground pid and the
    // worker's partition holds it.
    b.until("mirror and partition populated for remote pane", || {
        let core = b.hub.lock();
        core.mirror.panes.get(&block).and_then(|p| p.pid).is_some() && core.runs.worker.as_ref().is_some_and(|w| w.partition.blocks().contains(&block))
    })
    .await;

    let sock = b.dir.0.join("hub.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let app = crate::server::router(b.hub.clone());
    let unix_app =
        crate::worker::local::with_agents(app.merge(crate::worker::local::router(b.w.clone())), b.w.clone(), Some(b.hub.clone())).layer(axum::Extension(crate::peer::OnSocket));
    let t = tokio::spawn(crate::peer::serve(listener, unix_app));

    let mut p = Pane::of(&b, run);
    let s = sock.display();
    let curl = |m: &str, path: &str| {
        format!(
            "curl -s -w '\\n%{{http_code}}' -X {m} --unix-socket '{s}' -H \"Authorization: Bearer $(cat \"$WH_RUN_TOKEN_FILE\")\" -H 'Content-Type: application/json' -H 'X-Wheelhouse: cli' -d '{{}}' http://localhost{path}"
        )
    };

    // Agent's own `/agent/v1/brief` works through the worker proxy.
    let (_, out, err) = p.sh(&curl("GET", "/agent/v1/brief")).await;
    let code = out.lines().last().unwrap_or_default().trim();
    assert_eq!(code, "200", "agent brief works: {out} {err}");
    assert!(out.contains("First"), "brief is the run's: {out}");

    // Prompt answers and Settings writes from the remote pane are refused 403 by the control plane.
    for (path, want_msg) in [
        ("/api/dockets/D-1/approve", crate::peer::AGENT_ANSWER),
        ("/api/settings", crate::peer::AGENT_SETTINGS),
        ("/api/v1/bindings/00000000000000000000000000000000/answer", crate::peer::AGENT_ANSWER),
    ] {
        let (_, out, err) = p.sh(&curl("POST", path)).await;
        let code = out.lines().last().unwrap_or_default().trim();
        assert_eq!(code, "403", "{path} from remote agent pane must be 403: {out} {err}");
        assert!(out.contains(want_msg.trim_end_matches('.')), "{path} must name the control plane's reason: {out}");
    }

    // Outside the pane, `/agent/v1/brief` with the run's token is refused 403 by the worker.
    let token = super::tests::token_of(&b, run);
    let (st, resp) = raw(&sock, "GET", "/agent/v1/brief", token.trim(), "").await;
    assert_eq!(st, 403, "outside caller on /agent/v1/brief must be 403: {resp}");
    t.abort();
}

/// Calling `/activate` again on an already-consumed activation skips
/// re-claiming the token while the worker's claim is still fresh, instead
/// of hitting the control plane on every call.
#[tokio::test]
async fn r5_n3_consumed_activate_skips_reclaim_while_fresh() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r5n3").await;
    driver(&b);
    let run = a.submit(pin.worker, &b.work, "Fresh claim");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    let l = b.w.read(crate::worker::open_launches).unwrap().into_iter().find(|l| l.attempt.run == run).unwrap();

    let expires_of = || -> String { a.shared.lock().store.conn().query_row("SELECT expires_at FROM exec_tokens WHERE binding_id = ?1", [l.binding.hex()], |r| r.get(0)).unwrap() };
    let before = expires_of();
    tokio::time::sleep(Duration::from_millis(25)).await;

    // A second `/activate` from the pane's process tree (e.g., retry or child).
    let mut p = Pane::of(&b, run);
    let act = format!(
        "curl -s -w '\\n%{{http_code}}' --unix-socket \"$WH_SOCKET\" -H 'Content-Type: application/json' -d '{{\"correlation\":\"{}\"}}' http://localhost/worker/local/v1/activate",
        l.correlation
    );
    let (_, out, err) = p.sh(&act).await;
    let code = out.lines().last().unwrap_or_default().trim();
    assert_eq!(code, "200", "repeated activate still returns the Launch: {out} {err}");
    assert!(out.contains("WH_RUN_TOKEN_FILE"), "Launch still names token file: {out}");

    // `expires_at` must not change because no second `tokens/claim` was sent.
    let after = expires_of();
    assert_eq!(after, before, "already-consumed activate must skip re-claiming while fresh");
}

/// When the mirror shows a pane with `pid: None` and a foreground
/// process name (`zsh`) that does not match the registered pid's `ps comm`,
/// `launch_of` must refuse (403) instead of trusting the pid alone.
#[tokio::test]
async fn r5_n4_launch_of_checks_process_name_when_mirror_pid_is_none() {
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

    struct ZshNoPidObserve;
    impl Observe for ZshNoPidObserve {
        fn coverage(&self) -> Coverage {
            Coverage::Complete
        }
        fn connected(&self) -> bool {
            true
        }
        fn pane(&self, block: &str) -> Seen {
            Seen::Here(PaneView { block: block.into(), session: "session:1".into(), process: Some("zsh".into()), pid: None, current: true, ..Default::default() })
        }
        fn panes(&self) -> Vec<PaneView> {
            vec![]
        }
    }

    let dir = crate::worker::journal::temp_dir("r5n4");
    let mut settings = Settings::new("/bin/wh".into(), dir.0.join("w.sock"));
    settings.path = Some("/usr/bin:/bin".into());
    let w = Worker::open(&dir.0.join("worker"), settings, std::sync::Arc::new(ZshNoPidObserve), rex::RexAdapter::open(Default::default())).unwrap();

    // Pin a remote control plane so `w.is_remote(control)` is true.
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
        launch: Launch { argv: vec!["/bin/true".into()], env: Default::default(), unset: vec![], cwd: "/tmp".into(), then_deliver: None, token: true, disable_codex_mcp: false },
        results: vec![],
        docket: None,
        lineage_generation: None,
    };
    let my_pid = std::process::id();
    w.tx(|t| {
        t.put_launch(control, attempt, binding, 1, 1, corr, None)?;
        t.set_create(binding, 1, &CreateOutcome::Created { session: "session:1".into(), window: None, block: "block:n4".into() })?;
        t.set_registered(binding, 1, &WrapperRegistration { block: "block:n4".into(), pid: my_pid, at: crate::time::now_ms() })?;
        t.put_activation(control, &act, w.boot, w.mono_ms() + 60_000)?;
        t.consume_at(binding, 1, Some((w.boot, w.mono_ms())))?;
        t.set_exec(binding, &ExecReport::Started)?;
        Ok(())
    })
    .unwrap();
    let l = w.read(|t| t.launch(binding, 1)).unwrap().unwrap();
    let token = w.run_secret(&l);

    // Call `/agent/v1/brief` from `my_pid` (whose `ps comm` is the test binary,
    // not `zsh`). With mirror pid `None` and process `zsh`, `launch_of` must
    // refuse with 403 rather than accepting and forwarding (which would 503).
    let app = local::with_agents(local::router(w.clone()), w.clone(), None);
    let mut req = Request::builder().method("GET").uri("/agent/v1/brief").header("authorization", format!("Bearer {token}")).body(Body::empty()).unwrap();
    req.extensions_mut().insert(ConnectInfo(Peer { pid: Some(my_pid as i32), uid: None }));
    let st = app.oneshot(req).await.unwrap().status().as_u16();
    assert_eq!(st, 403, "mismatched mirror process name with pid: None must be refused 403");
}

/// `may_register` accepts the caller's own pid or its direct parent,
/// never a grandparent or higher ancestor.
#[test]
fn r5_n5_may_register_allows_direct_parent_only() {
    use crate::worker::local::{Ancestry, may_register};
    // 1 <- 10 (shell) <- 20 (subshell) <- 25 (curl)
    let t: Ancestry = [(1, (0, "launchd")), (10, (1, "bash")), (20, (10, "bash")), (25, (20, "curl"))].into_iter().map(|(p, (pp, n))| (p, (pp, n.to_string()))).collect();
    assert!(may_register(&t, 25, 25), "its own");
    assert!(may_register(&t, 25, 20), "direct parent");
    assert!(!may_register(&t, 25, 10), "grandparent must be refused");
    assert!(!may_register(&t, 25, 1), "init must be refused");
}

/// The stand-in `driver` script must exit promptly once its fake-rex
/// world file is removed, never leaking `sh` loops polling deleted temp dirs.
#[tokio::test]
async fn r5_n6_driver_loop_exits_when_world_is_removed() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, _a, b, _pin) = pair("r5n6").await;
    driver(&b);
    let script = b.dir.0.join("bin").join("claude");
    let world = b.dir.0.join("world.json");
    assert!(world.exists());
    let mut child = std::process::Command::new(&script).env("WH_RUN", "n6test").stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(child.try_wait().unwrap().is_none(), "driver runs while world exists");
    drop(b);
    assert!(!world.exists(), "dropping Mac removes its temp dir and world.json");
    let mut exited = false;
    for _ in 0..40 {
        if child.try_wait().unwrap().is_some() {
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if !exited {
        let _ = child.kill();
        let _ = child.wait();
    }
    assert!(exited, "driver loop must exit once its world file is gone");
}
