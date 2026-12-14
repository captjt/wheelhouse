//! Round 3's regression tests on two hubs (spec/review-m2-a-r2.md): each
//! fails at `57e0240`. Several are the verifier's probes
//! (spec/m2a-r2-verify-probes.patch), asserting the fixed behavior.

use super::tests::*;
use super::*;
use crate::control::store as cs;
use crate::execution::state::AttemptPhase;
use crate::hub::TestDir;

/// A server answering every request with `status` and `body`, unsigned:
/// anything on the path could say it.
async fn stub(body: Value, status: u16) -> (u16, tokio::task::JoinHandle<()>) {
    let app = axum::Router::new().fallback(move || {
        let body = body.clone();
        async move { (axum::http::StatusCode::from_u16(status).unwrap(), axum::Json(body)) }
    });
    serve(app).await
}

async fn serve(app: axum::Router) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (port, task)
}

/// How many different `last_seen_at` the control plane writes for `w` in
/// `ms`: a long-polling worker writes one or two, a spinning one many.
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

/// V14e (the verifier's probe `r2v_forged_final_401_stops_for_good`): an
/// unsigned 401 that says `revoked`, from anything on the path, never
/// stops a link: it registers again, and its pin is never marked stopped.
#[tokio::test]
async fn r3_v14e_an_unsigned_final_401_never_stops_a_link() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r3-forge").await;
    let forged = json!({ "error": { "code": "unauthenticated", "message": "forged", "retry": "never", "correlation": "00000000" }, "refusal": "revoked" });
    let (port, task) = stub(forged, 401).await;
    a.proxy.point(port);
    a.proxy.cut();
    b.until("the forged refusal comes", || matches!(b.w.link(pin.control).state.as_str(), "failed" | "stopped")).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_ne!(b.w.link(pin.control).state, "stopped");
    assert!(b.w.pins().unwrap()[0].stopped.is_none(), "{:?}", b.w.pins().unwrap()[0].stopped);
    a.proxy.point(a.port);
    a.proxy.cut();
    b.until("it links again", || b.w.link(pin.control).state == "linked").await;
    task.abort();
}

/// V14e: an unsigned refusal's `retry_after_ms` is never taken: asked to
/// wait an hour by anything on the path, the worker tries again with its
/// own backoff.
#[tokio::test]
async fn r3_v14e_an_unsigned_wait_is_never_taken() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r3-wait").await;
    let slow = json!({ "error": { "code": "admission_pressure", "message": "wait an hour", "retry": "later", "retry_after_ms": 3_600_000u64, "correlation": "00000000" } });
    let (port, task) = stub(slow, 429).await;
    a.proxy.point(port);
    a.proxy.cut();
    b.until("the refusal comes", || b.w.link(pin.control).error.as_deref().is_some_and(|e| e.contains("wait an hour"))).await;
    a.proxy.point(a.port);
    a.proxy.cut();
    b.until("it links again within its own backoff", || b.w.link(pin.control).state == "linked").await;
    task.abort();
}

/// V14e: a signed refusal's wait is taken, at most a minute; an unsigned
/// one's never.
#[test]
fn r3_v14e_a_signed_wait_is_at_most_a_minute() {
    let e: ApiError =
        serde_json::from_value(json!({ "code": "admission_pressure", "message": "wait", "retry": "later", "retry_after_ms": 3_600_000u64, "correlation": "00000000" })).unwrap();
    let signed = Refused { status: 429, error: Some(e.clone()), refusal: None, verified: true, signed: true };
    assert_eq!(signed.retry_after(), Some(RETRY_AFTER_MAX));
    assert_eq!(RETRY_AFTER_MAX, Duration::from_secs(60));
    let unsigned = Refused { status: 429, error: Some(e), refusal: None, verified: false, signed: false };
    assert_eq!(unsigned.retry_after(), None);
    let final_unsigned = Refused { status: 401, error: None, refusal: Some("revoked".into()), verified: false, signed: false };
    assert!(!final_unsigned.is_final());
}

/// V14f (the verifier's probe `r2v_revoke_reaches_a_live_link_how`): a
/// revoke reaches a linked worker as the signed `Revoke` on its waiting
/// exchange, and its handler marks the pin stopped with the owner's
/// reason (through `stop_pin`).
#[tokio::test]
async fn r3_v14f_a_revoke_reaches_a_live_link_as_its_command() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r3-revoke").await;
    b.until("linked", || b.w.link(pin.control).state == "linked").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    a.command(pin.worker, "revoke", "the reason given").unwrap();
    b.until("its link stops", || b.w.link(pin.control).state == "stopped").await;
    let l = b.w.link(pin.control);
    assert!(l.revoked, "by its command: {:?}", l.error);
    b.until("its pin stops", || b.w.pins().unwrap()[0].stopped.is_some()).await;
    assert_eq!(b.w.pins().unwrap()[0].stopped.as_deref(), Some("revoked: the reason given"));
}

/// An `Enrolled` as the control plane would sign it for `code`, at
/// `enrollment`, for `pin`'s worker.
fn enrolled_for(shared: &crate::hub::Shared, pin: &Pin, worker_key: &str, code: &str, enrollment: u32) -> crate::control::enroll::Enrolled {
    let key = crate::control::enroll::control_key(&mut shared.lock()).unwrap();
    let g: String = shared.lock().store.conn().query_row("SELECT grant_json FROM exec_workers WHERE worker_id = ?1", [pin.worker.hex()], |r| r.get(0)).unwrap();
    let mut e = crate::control::enroll::Enrolled {
        control: pin.control,
        authority: pin.authority,
        worker: pin.worker,
        enrollment,
        grant: serde_json::from_str(&g).unwrap(),
        control_key: key.keyid(),
        signature: String::new(),
    };
    e.signature = crate::control::enroll::sign_lines(&key, &e.signed_lines(worker_key, code));
    e
}

/// V14h (the verifier's probe `r2v_old_enrolled_replayed_downgrades_pin`):
/// an `Enrolled` the control plane signed for another code, replayed to
/// this worker's enroll, is refused: the pin stays as it was.
#[tokio::test]
async fn r3_v14h_a_replayed_enrolled_never_takes_a_pin() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r3-replay").await;
    // A reply the control plane really signed, for a code of its own.
    a.command(pin.worker, "revoke", "rotate").unwrap();
    let theirs = crate::control::enroll::enroll(
        &a.shared,
        &crate::control::enroll::Enroll {
            v: 1,
            code: a.invite("mbp"),
            kind: crate::control::enroll::EnrollKind::Host,
            key: b.w.signer.keyid(),
            label: "mbp".into(),
            capabilities: None,
            prior: None,
        },
    )
    .unwrap();
    assert_eq!(theirs.enrollment, 2);
    let (port, task) = stub(serde_json::to_value(&theirs).unwrap(), 200).await;
    let e = b.w.enroll(&format!("http://127.0.0.1:{port}"), &a.invite("other"), Some("mbp"), None).await.unwrap_err();
    assert!(e.to_string().contains("for this code"), "{e:#}");
    let pins = b.w.pins().unwrap();
    assert_eq!((pins.len(), pins[0].enrollment), (1, 1), "the pin stays");
    task.abort();
}

/// V14h: an `Enrolled` at or below the enrollment pinned for the same
/// control plane and key is refused, even signed for the code sent.
#[tokio::test]
async fn r3_v14h_an_older_enrollment_is_refused() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r3-older").await;
    a.command(pin.worker, "revoke", "rotate").unwrap();
    b.until("its link stops", || b.w.link(pin.control).state == "stopped").await;
    let pin2 = b.w.enroll(&a.url(), &a.invite("mbp"), Some("mbp"), None).await.unwrap();
    assert_eq!(pin2.enrollment, 2);
    // A stub that signs enrollment 1 for whatever code it's sent.
    let (sh, p, wkey) = (a.shared.clone(), pin.clone(), b.w.signer.keyid());
    let made = Arc::new(Mutex::new(Vec::<Value>::new()));
    let m2 = made.clone();
    let app = axum::Router::new().fallback(move |body: axum::body::Bytes| {
        let v: Value = serde_json::from_slice(&body).unwrap();
        let e = enrolled_for(&sh, &p, &wkey, v["code"].as_str().unwrap(), 1);
        lock(&m2).push(serde_json::to_value(&e).unwrap());
        async move { axum::Json(e) }
    });
    let (port, task) = serve(app).await;
    let e = b.w.enroll(&format!("http://127.0.0.1:{port}"), &a.invite("other"), Some("mbp"), None).await.unwrap_err();
    assert_eq!(lock(&made).len(), 1, "it was asked");
    assert!(e.to_string().contains("older enrollment"), "{e:#}");
    assert_eq!(b.w.pins().unwrap()[0].enrollment, 2, "the pin stays at 2");
    task.abort();
}

/// V14h: a code for this hub's own control plane is refused before it's
/// sent, so it isn't spent: the same code enrolls afterwards.
#[tokio::test]
async fn r3_v14h_a_code_for_its_own_hub_is_refused_before_it_is_sent() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let dir = TestDir(std::env::temp_dir().join(format!("wh-m2a-r3-own-{}", cs::new_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let a = Plane::start(&dir.0).await;
    let b = Mac::new("r3-own").await;
    let code = a.invite("mbp");
    let key = crate::control::enroll::control_key(&mut a.shared.lock()).unwrap().keyid();
    let own = Own { control: None, fingerprint: crate::control::enroll::fingerprint(&key), prefix: None };
    let e = b.w.enroll(&a.url(), &code, Some("mbp"), Some(&own)).await.unwrap_err();
    assert!(e.to_string().contains("own control plane"), "{e:#}");
    assert!(b.w.pins().unwrap().is_empty());
    b.w.enroll(&a.url(), &code, Some("mbp"), None).await.expect("the code is still good");
}

/// N1 (the verifier's probe `r2v_dropped_events_are_never_acked`): after a
/// revoke, a leave and an enrollment under another name (a new worker
/// ID), the old attempt's events are dropped by the control plane and
/// their places acknowledged: the worker trims them and long-polls again.
#[tokio::test]
async fn r3_n1_dropped_events_are_acked_and_never_sent_again() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r3-drop").await;
    let run = a.submit(pin.worker, &b.work, "old");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    a.command(pin.worker, "revoke", "rename").unwrap();
    b.until("its link stops", || b.w.link(pin.control).state == "stopped").await;
    let me = AttemptRef { run, n: 1 };
    b.w.emit(pin.control, me, Lane::Telemetry, EventBody::Preparing { lease_ms: 1000 }).unwrap();
    // M2-B r1, S3: a revoked control plane is left only once its runs here
    // have ended: its agent quits, and the worker ends it (spooled).
    let block = cs::binding_of(a.shared.lock().store.conn(), me).unwrap().unwrap().block.unwrap();
    assert!(b.w.leave(Some(pin.control)).is_err(), "left with its run live here");
    b.quit(&block);
    b.until("its run ends here", || b.w.read(crate::worker::open_launches).unwrap().is_empty()).await;
    b.w.leave(Some(pin.control)).unwrap();
    let pin2 = b.w.enroll(&a.url(), &a.invite("mbp2"), Some("mbp2"), None).await.unwrap();
    assert_ne!(pin2.worker, pin.worker);
    b.until("it registers", || a.worker_row(pin2.worker).2.is_some()).await;
    b.until("the old attempt's events are acknowledged", || b.w.tx(|t| t.unacked_count(pin2.control)).unwrap() == 0).await;
    let rows: i64 = a.shared.lock().store.conn().query_row("SELECT count(*) FROM exec_events WHERE principal = ?1", [cs::worker_principal(pin2.worker)], |r| r.get(0)).unwrap();
    assert_eq!(rows, 0, "nothing of them kept");
    let n = exchanges_in(&a, pin2.worker, 1500).await;
    assert!(n <= 4, "{n} exchanges in 1.5 s: it spins");
}

/// Proto-S5's edge: a signed 413 to an exchange with no events in it (its
/// inventory too large, say) backs off as any failure does: it's never
/// retried at once.
#[tokio::test]
async fn r3_a_413_with_no_events_backs_off() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r3-413").await;
    b.until("linked", || b.w.link(pin.control).state == "linked").await;
    let (sh, p) = (a.shared.clone(), pin.clone());
    let upstream = a.port;
    let exchanges = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n2 = exchanges.clone();
    let client = reqwest::Client::new();
    let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
        let (sh, p, n2, client) = (sh.clone(), p.clone(), n2.clone(), client.clone());
        async move {
            let (parts, body) = req.into_parts();
            let bytes = axum::body::to_bytes(body, 4 << 20).await.unwrap();
            if parts.uri.path() == "/worker/v1/exchange" {
                n2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let body = br#"{"error":{"code":"malformed","message":"too large","retry":"never","correlation":"00000000"}}"#.to_vec();
                let key = crate::control::enroll::control_key(&mut sh.lock()).unwrap();
                let request_sig = parts.headers.get("x-wh-sig").map(|v| v.as_bytes().to_vec()).unwrap_or_default();
                let lines = wire::refusal_lines(p.control, &p.worker.hex(), p.enrollment, 413, &body, &request_sig);
                let mut res = axum::response::IntoResponse::into_response((axum::http::StatusCode::PAYLOAD_TOO_LARGE, body));
                res.headers_mut().insert("x-wh-control-sig", crate::control::enroll::sign_lines(&key, &lines).parse().unwrap());
                return res;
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
    let (port, task) = serve(app).await;
    a.proxy.point(port);
    a.proxy.cut();
    tokio::time::sleep(Duration::from_secs(3)).await;
    let n = exchanges.load(std::sync::atomic::Ordering::SeqCst);
    assert!((1..=6).contains(&n), "{n} exchanges in 3 s");
    task.abort();
}

/// N8: `wh worker leave --new-key` makes the worker a new key, refused
/// while another control plane is still pinned; once made, it signs with
/// it, `worker.seed` holds it, and it enrolls as a machine of its own.
#[tokio::test]
async fn r3_n8_leave_with_a_new_key() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r3-newkey").await;
    let dir = TestDir(std::env::temp_dir().join(format!("wh-m2a-r3-c-{}", cs::new_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let c = Plane::start(&dir.0).await;
    let pin_c = b.w.enroll(&c.url(), &c.invite("mbp"), Some("mbp"), None).await.unwrap();
    let e = b.w.leave_with(Some(pin.control), true).unwrap_err();
    assert!(e.to_string().contains("still enrolled with"), "{e:#}");
    assert_eq!(b.w.pins().unwrap().len(), 2, "nothing was left");
    b.w.leave(Some(pin_c.control)).unwrap();
    let old = b.w.signer.keyid();
    let (left, key) = b.w.leave_with(Some(pin.control), true).unwrap();
    assert_eq!(left.map(|p| p.control), Some(pin.control));
    let key = key.expect("a new key");
    assert_ne!(key, old);
    assert_eq!(b.w.signer.keyid(), key, "it signs with the new key");
    let seed = std::fs::read_to_string(b.dir.0.join("worker/worker.seed")).unwrap();
    let from_file = crate::record::keys::Key::from_seed("worker", &crate::record::hex::decode(seed.trim()).unwrap()).unwrap();
    assert_eq!(from_file.keyid(), key, "worker.seed holds it");
    a.command(pin.worker, "revoke", "a clone").unwrap();
    let p = b.w.enroll(&a.url(), &a.invite("mbp"), Some("mbp"), None).await.unwrap();
    let row_key: String = a.shared.lock().store.conn().query_row("SELECT key FROM exec_workers WHERE worker_id = ?1", [p.worker.hex()], |r| r.get(0)).unwrap();
    assert_eq!(row_key, key, "enrolled with the new key");
}
