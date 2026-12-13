//! Round 2's regression tests on two hubs (spec/review-m2-a-r1.md): each
//! fails at `4aa3b86`. Most are the reviewers' probes, asserting the fixed
//! behavior.

use super::tests::*;
use super::*;
use crate::control::store as cs;
use crate::execution::state::AttemptPhase;
use crate::execution::transition::{self as tr, Actor, Event};
use crate::hub::TestDir;

fn outbox_rows(a: &Plane, w: WorkerId) -> Vec<(i64, String, String)> {
    let core = a.shared.lock();
    let mut st = core.store.conn().prepare("SELECT cmd_seq, state, json_extract(body, '$.body.type') FROM exec_outbox WHERE principal = ?1 ORDER BY cmd_seq").unwrap();
    st.query_map([cs::worker_principal(w)], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(|x| x.unwrap()).collect()
}

/// How many distinct `last_seen_at` values the control plane writes in
/// `ms` ms: a long-polling worker writes about one, a spinning one many.
async fn exchanges_in(a: &Plane, w: WorkerId, ms: u64) -> usize {
    let mut seen = std::collections::BTreeSet::new();
    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(ms) {
        let s: Option<String> = a.shared.lock().store.conn().query_row("SELECT last_seen_at FROM exec_workers WHERE worker_id = ?1", [w.hex()], |r| r.get(0)).unwrap();
        seen.insert(s);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    seen.len()
}

fn dead_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// Proto-B2 (protocol probe 3): after the Studio restarts, its tracker
/// never takes a remote agent's pane for its own: no release, the docket
/// isn't done, the attempt stays Running.
#[tokio::test]
async fn r2_proto_b2_a_studio_restart_never_releases_a_remote_agent() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r2-b2").await;
    let run = a.submit(pin.worker, &b.work, "remote work");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    let docket = a.run(run).docket;
    let block = cs::binding_of(a.shared.lock().store.conn(), AttemptRef { run, n: 1 }).unwrap().unwrap().block.unwrap();
    {
        let mut core = a.shared.lock();
        crate::agents::load(&mut core).unwrap();
        assert!(!core.agents.by_block.contains_key(&block), "never tracked here");
        core.mirror.set_link(crate::runtime::Kind::Rex, true, None, true);
        crate::agents::reconcile(&mut core, [block.clone()]);
        crate::agents::pass(crate::agents::GRACE);
        crate::agents::tick(&mut core);
    }
    let e = entries(&a, &docket);
    assert_eq!(e.iter().filter(|x| x.kind == "release").count(), 0);
    assert_ne!(a.shared.lock().store.state(&docket).unwrap().unwrap().status, "done");
    assert_eq!(a.attempt(run, 1).phase, AttemptPhase::Running);
}

/// Proto-B2: A27's stop proof for a remote attempt's pane is its worker's,
/// never this Mac's mirror: a quarantined remote attempt isn't resolved
/// while this Mac's Rex, read in full, just doesn't show its pane.
#[tokio::test]
async fn r2_proto_b2_resolve_takes_a_remote_panes_absence_only_from_its_worker() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r2-res").await;
    let run = a.submit(pin.worker, &b.work, "quarantine me");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    {
        let mut core = a.shared.lock();
        core.commit(&[crate::hub::Who::Hub], |tx, s| {
            let r = cs::run(tx.conn(), run)?.unwrap();
            let at = cs::attempt(tx.conn(), AttemptRef { run, n: 1 })?.unwrap();
            let step = tr::step(&at.attempt(), &Event::Conflict, Actor::Observer).map_err(|e| anyhow!("{e:?}"))?;
            crate::control::admit::apply(tx, s, &r, &at, step, crate::control::admit::Effects { reason: Some(ReasonCode::StreamConflict), ..Default::default() })?;
            Ok(())
        })
        .unwrap();
        // This Mac's Rex, read in full: no such pane here.
        core.mirror.set_link(crate::runtime::Kind::Rex, true, None, true);
    }
    assert_eq!(a.attempt(run, 1).phase, AttemptPhase::Quarantined);
    let rev = a.run(run).revision;
    let body = json!({ "command_id": cs::new_id(), "action": "resolve", "as": "lost", "reason": "gone", "expected_revision": rev });
    use tower::ServiceExt;
    let req = axum::http::Request::builder()
        .method("POST")
        .uri(format!("/api/v1/runs/{run}/commands"))
        .header("host", "127.0.0.1:7500")
        .header("x-wheelhouse", "1")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    let res = crate::server::router(a.shared.clone()).oneshot(req).await.unwrap();
    assert_ne!(res.status(), axum::http::StatusCode::OK, "resolved on this Mac's mirror");
    assert_eq!(a.attempt(run, 1).phase, AttemptPhase::Quarantined);
}

/// V14c (protocol probe 1): a worker revoked while away never journals the
/// Revoke; enrolled again, its commands start at 1, so its acks move: the
/// new Offer is acknowledged, and its exchanges long-poll again.
#[tokio::test]
async fn r2_v14c_reenrolled_after_an_undelivered_revoke_its_acks_move() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r2-hole").await;
    b.until("linked", || b.w.link(pin.control).state == "linked").await;
    a.proxy.point(dead_port());
    a.proxy.cut();
    b.until("the link fails", || b.w.link(pin.control).state != "linked").await;
    a.command(pin.worker, "revoke", "lost the laptop").unwrap();
    a.proxy.point(a.port);
    b.until("its Register is refused and the link stops", || b.w.link(pin.control).state == "stopped").await;
    let code = a.invite("mbp");
    let pin2 = b.w.enroll(&a.url(), &code, Some("mbp"), None).await.unwrap();
    assert_eq!((pin2.worker, pin2.enrollment), (pin.worker, 2));
    b.until("registers again", || a.worker_row(pin.worker).2.is_some()).await;
    let run = a.submit(pin.worker, &b.work, "after rotation");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    b.until("its commands are acknowledged", || !outbox_rows(&a, pin.worker).iter().any(|(_, s, _)| s == "pending")).await;
    assert!(outbox_rows(&a, pin.worker).first().is_some_and(|(seq, _, t)| *seq == 1 && t == "offer"), "{:?}", outbox_rows(&a, pin.worker));
    let n = exchanges_in(&a, pin.worker, 1500).await;
    assert!(n <= 4, "{n} exchanges in 1.5 s: it spins");
}

/// V14d (protocol probe 5): a Stopping attempt a revoke moved to Unknown,
/// enrolled again: the Welcome says `stop`, the worker closes its pane, and
/// its `Stopped {process_gone}` ends it canceled (A21u).
#[tokio::test]
async fn r2_v14d_a_canceled_attempt_in_unknown_ends_by_its_stop() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r2-stop").await;
    let run = a.submit(pin.worker, &b.work, "stop me");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    a.proxy.point(dead_port());
    a.proxy.cut();
    b.until("the link fails", || b.w.link(pin.control).state != "linked").await;
    crate::control::dispatch::cancel(
        &a.shared,
        &crate::control::dispatch::Submitter::Owner,
        run,
        crate::control::dispatch::Cancel { expected_revision: None, expected_attempt: None, pane: crate::control::dispatch::Pane::Close, reason: None, command: None },
    )
    .unwrap();
    a.command(pin.worker, "revoke", "lost it").unwrap();
    assert_eq!(a.attempt(run, 1).phase, AttemptPhase::Unknown);
    a.proxy.point(a.port);
    b.until("link stops", || b.w.link(pin.control).state == "stopped").await;
    let code = a.invite("mbp");
    b.w.enroll(&a.url(), &code, Some("mbp"), None).await.unwrap();
    let me = AttemptRef { run, n: 1 };
    b.until("its verdict", || b.w.link(pin.control).resume.iter().any(|v| v.attempt == me)).await;
    assert_eq!(b.w.link(pin.control).resume.iter().find(|v| v.attempt == me).unwrap().verdict, wire::Verdict::Stop);
    until_phase(&b, &a, run, 1, AttemptPhase::Ended).await;
    assert_eq!(a.attempt(run, 1).outcome, Some(crate::execution::codes::Outcome::Canceled));
    assert!(b.world.blocks(None).is_empty(), "its pane closed");
}

/// Proto-S1 (protocol probe 2): an attempt the control plane ended
/// (superseded) while its worker was away and had launched it gets `stop`,
/// not `void`: the agent there is stopped.
#[tokio::test]
async fn r2_proto_s1_an_attempt_ended_while_away_is_stopped() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r2-void").await;
    let run = a.submit(pin.worker, &b.work, "zombie");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    a.command(pin.worker, "revoke", "lost the laptop").unwrap();
    b.until("link stops", || b.w.link(pin.control).state == "stopped").await;
    {
        let mut core = a.shared.lock();
        core.commit(&[crate::hub::Who::Hub], |tx, s| {
            let r = cs::run(tx.conn(), run)?.unwrap();
            let at = cs::attempt(tx.conn(), AttemptRef { run, n: 1 })?.unwrap();
            let step = tr::step(&at.attempt(), &Event::Supersede, Actor::Owner).map_err(|e| anyhow!("{e:?}"))?;
            let fx = crate::control::admit::Effects {
                end: Some(crate::control::admit::End::new(crate::execution::codes::Outcome::Superseded, ReasonCode::SupersededByRun)),
                ..Default::default()
            };
            crate::control::admit::apply(tx, s, &r, &at, step, fx)?;
            Ok(())
        })
        .unwrap();
    }
    let code = a.invite("mbp");
    b.w.enroll(&a.url(), &code, Some("mbp"), None).await.unwrap();
    let me = AttemptRef { run, n: 1 };
    b.until("its verdict", || b.w.link(pin.control).resume.iter().any(|v| v.attempt == me)).await;
    assert_eq!(b.w.link(pin.control).resume.iter().find(|v| v.attempt == me).unwrap().verdict, wire::Verdict::Stop);
    b.until("the superseded agent is stopped", || b.world.blocks(None).is_empty()).await;
}

/// Sec-2 and Proto-S6 (security probe W2): a 401 that isn't final (no
/// `revoked` or `not_enrolled`) never stops a link for good: it registers
/// again once the control plane takes it.
#[tokio::test]
async fn r2_sec2_a_401_that_isnt_final_never_stops_a_link() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r2-401").await;
    let stub = axum::Router::new().fallback(|| async {
        (
            axum::http::StatusCode::UNAUTHORIZED,
            axum::Json(json!({ "error": { "code": "unauthenticated", "message": "too many requests remembered", "retry": "never", "correlation": "00000000" } })),
        )
    });
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, stub).await;
    });
    a.proxy.point(port);
    a.proxy.cut();
    b.until("the link is refused", || b.w.link(pin.control).state == "failed").await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(b.w.pins().unwrap()[0].stopped.is_none(), "not stopped for good: {:?}", b.w.pins().unwrap()[0].stopped);
    a.proxy.point(a.port);
    a.proxy.cut();
    b.until("it registers again", || b.w.link(pin.control).state == "linked").await;
    server.abort();
}

/// Sec-6 (security probe W1): another control plane naming a pinned
/// control ID with another key is refused: the pin stays.
#[tokio::test]
async fn r2_sec6_another_key_never_takes_a_pin() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, _a, b, pin_a) = pair("r2-w1").await;
    let dir = TestDir(std::env::temp_dir().join(format!("wh-m2a-r2-c-{}", cs::new_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let c = Plane::start(&dir.0).await;
    {
        let core = c.shared.lock();
        cs::control_id(core.store.conn()).unwrap();
        core.store.conn().execute("UPDATE meta SET v = ?1 WHERE k = ?2", rusqlite::params![pin_a.control.hex(), cs::META_CONTROL]).unwrap();
    }
    let code = c.invite("mbp2");
    let e = b.w.enroll(&c.url(), &code, Some("mbp2"), None).await.unwrap_err();
    assert!(e.to_string().contains("another key"), "{e:#}");
    let pins = b.w.pins().unwrap();
    assert_eq!(pins.len(), 1);
    assert_eq!((pins[0].key.clone(), pins[0].endpoint.clone()), (pin_a.key.clone(), pin_a.endpoint.clone()), "A's pin stays");
}

/// Sec-6: a link of an older pin never marks a newer one stopped.
#[tokio::test]
async fn r2_sec6_a_stale_link_never_stops_a_new_pin() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r2-stale").await;
    a.command(pin.worker, "revoke", "rotate").unwrap();
    b.until("link stops", || b.w.link(pin.control).state == "stopped").await;
    let code = a.invite("mbp");
    let pin2 = b.w.enroll(&a.url(), &code, Some("mbp"), None).await.unwrap();
    b.w.stop_pin(&pin, "a stale link's word");
    assert!(b.w.pins().unwrap().iter().find(|p| p.control == pin2.control).unwrap().stopped.is_none());
}

/// Nit: the worker's draining flag is kept in its journal: after a restart
/// it's still drained, its inventory says so, and its offers are declined.
#[tokio::test]
async fn r2_nit_a_drained_worker_is_still_drained_after_a_restart() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, mut b, pin) = pair("r2-drain").await;
    a.command(pin.worker, "drain", "maintenance").unwrap();
    b.until("drained", || b.w.status().unwrap()["controls"][0]["link"]["draining"] == true).await;
    b.restart_worker().await;
    assert!(b.w.inventory(pin.control).unwrap().capacity.draining, "its inventory says drained");
    assert!(b.w.remote_stopped(pin.control), "offers declined");
}

/// A gate between the worker and the control plane: it passes each request
/// on, but answers 413 to an exchange carrying more than `most` events,
/// signed as the control plane does (or not), and notes how many events
/// each exchange carried.
async fn gate(a: &Plane, pin: &Pin, most: usize, signed: bool) -> (u16, Arc<Mutex<Vec<(usize, u16)>>>, tokio::task::JoinHandle<()>) {
    let upstream = a.port;
    let (sh, pin) = (a.shared.clone(), pin.clone());
    let seen: Arc<Mutex<Vec<(usize, u16)>>> = Arc::default();
    let s = seen.clone();
    let client = reqwest::Client::new();
    let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
        let (s, client, sh, pin) = (s.clone(), client.clone(), sh.clone(), pin.clone());
        async move {
            let (parts, body) = req.into_parts();
            let bytes = axum::body::to_bytes(body, 4 << 20).await.unwrap();
            if parts.uri.path() == "/worker/v1/exchange" {
                let n = serde_json::from_slice::<Value>(&bytes).ok().and_then(|v| v["events"].as_array().map(Vec::len)).unwrap_or(0);
                if n > most {
                    lock(&s).push((n, 413));
                    let body = br#"{"error":{"code":"malformed","message":"too large","retry":"never","correlation":"00000000"}}"#.to_vec();
                    let mut res = axum::response::IntoResponse::into_response((axum::http::StatusCode::PAYLOAD_TOO_LARGE, body.clone()));
                    if signed {
                        let key = crate::control::enroll::control_key(&mut sh.lock()).unwrap();
                        let request_sig = parts.headers.get("x-wh-sig").map(|v| v.as_bytes().to_vec()).unwrap_or_default();
                        let lines = wire::refusal_lines(pin.control, &pin.worker.hex(), pin.enrollment, 413, &body, &request_sig);
                        res.headers_mut().insert("x-wh-control-sig", crate::control::enroll::sign_lines(&key, &lines).parse().unwrap());
                    }
                    return res;
                }
                lock(&s).push((n, 200));
            }
            let mut out = client.request(parts.method.clone(), format!("http://127.0.0.1:{upstream}{}", parts.uri.path_and_query().unwrap()));
            for h in ["content-type", "x-wh-worker", "x-wh-time", "x-wh-content-sha256", "x-wh-sig"] {
                if let Some(v) = parts.headers.get(h) {
                    out = out.header(h, v.as_bytes());
                }
            }
            let r = out.body(bytes).send().await.unwrap();
            let mut res = axum::response::IntoResponse::into_response((axum::http::StatusCode::from_u16(r.status().as_u16()).unwrap(), ""));
            for h in ["content-type", "x-wh-control-sig"] {
                if let Some(v) = r.headers().get(h) {
                    res.headers_mut().insert(h, v.as_bytes().try_into().unwrap());
                }
            }
            *res.body_mut() = axum::body::Body::from(r.bytes().await.unwrap());
            res
        }
    });
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (port, seen, task)
}

/// Proto-S5: a 413 halves the next batch, down to one event: what the
/// control plane takes alone goes through, and every event is
/// acknowledged, never the same batch resent forever.
#[tokio::test]
async fn r2_proto_s5_a_413_halves_the_batch() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r2-413").await;
    let run = a.submit(pin.worker, &b.work, "many events");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    let (port, seen, task) = gate(&a, &pin, 1, true).await;
    a.proxy.point(port);
    a.proxy.cut();
    let me = AttemptRef { run, n: 1 };
    for _ in 0..6 {
        b.w.emit(pin.control, me, crate::execution::wire::Lane::Telemetry, crate::execution::wire::EventBody::Preparing { lease_ms: 1000 }).unwrap();
    }
    b.until("every event is acknowledged", || b.w.tx(|t| t.unacked_count(pin.control)).unwrap() == 0).await;
    let seen = lock(&seen).clone();
    assert!(seen.iter().any(|(n, s)| *n > 1 && *s == 413), "a 413 came: {seen:?}");
    assert!(seen.iter().filter(|(n, s)| *n == 1 && *s == 200).count() >= 6, "then one at a time: {seen:?}");
    task.abort();
}

/// Quarantine a remote attempt at the control plane (A26), as a conflict
/// would, with nothing said to its worker.
fn quarantine(a: &Plane, run: crate::execution::ids::RunId) {
    let mut core = a.shared.lock();
    core.commit(&[crate::hub::Who::Hub], |tx, s| {
        let r = cs::run(tx.conn(), run)?.unwrap();
        let at = cs::attempt(tx.conn(), AttemptRef { run, n: 1 })?.unwrap();
        let step = tr::step(&at.attempt(), &Event::Conflict, Actor::Observer).map_err(|e| anyhow!("{e:?}"))?;
        crate::control::admit::apply(tx, s, &r, &at, step, crate::control::admit::Effects { reason: Some(ReasonCode::StreamConflict), ..Default::default() })?;
        Ok(())
    })
    .unwrap();
}

/// Proto-S1: a remote attempt marked lost stays held (its slot, its
/// workspace) until stop proof; its worker's verified `Ended` receipt is
/// that proof, as `Stopped` is.
#[tokio::test]
async fn r2_proto_s1_an_ended_receipt_releases_a_held_attempt() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r2-held").await;
    let run = a.submit(pin.worker, &b.work, "lose me");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    // Its agent runs (the wrapper exec'd): the quit below ends the agent.
    b.until("the agent ran", || b.ran().is_some_and(|r| r.len() == 3)).await;
    let block = cs::binding_of(a.shared.lock().store.conn(), AttemptRef { run, n: 1 }).unwrap().unwrap().block.unwrap();
    quarantine(&a, run);
    let rev = a.run(run).revision;
    let body = json!({ "command_id": cs::new_id(), "action": "mark_lost", "reason": "gone dark", "expected_revision": rev });
    use tower::ServiceExt;
    let req = axum::http::Request::builder()
        .method("POST")
        .uri(format!("/api/v1/runs/{run}/commands"))
        .header("host", "127.0.0.1:7500")
        .header("x-wheelhouse", "1")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    let res = crate::server::router(a.shared.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), axum::http::StatusCode::OK);
    let held = || a.attempt(run, 1).held;
    assert!(held(), "marked lost, held");
    b.quit(&block);
    b.until("its receipt releases it", || !held()).await;
}
