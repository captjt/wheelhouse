//! Round 3's regression tests on the control plane
//! (spec/review-m2-a-r2.md): each fails at `57e0240`. Several are the
//! verifier's probes (spec/m2a-r2-verify-probes.patch), asserting the
//! fixed behavior.

use super::tests::*;
use super::*;
use crate::execution::ids::{EventId, RunId};
use axum::body::Body;
use tower::ServiceExt;

fn evil_key() -> Key {
    Key::from_seed("worker", &[0xEEu8; 32]).unwrap()
}

fn control_key_id(shared: &Shared) -> String {
    enroll::control_key(&mut shared.lock()).unwrap().keyid()
}

/// Whether `h`'s `x-wh-control-sig` is the control key's over this
/// refusal of the request signed `request_sig` (V14e).
fn refusal_signed(shared: &Shared, c: &Caller, h: &HeaderMap, status: StatusCode, body: &[u8], request_sig: &str, enrollment: u32) -> bool {
    let Some(sig) = h.get("x-wh-control-sig").and_then(|v| v.to_str().ok()) else { return false };
    let lines = wire::refusal_lines(c.control, &c.worker.hex(), enrollment, status.as_u16(), body, request_sig.as_bytes());
    enroll::verify_lines(&control_key_id(shared), &lines, sig)
}

fn sig_of(req: &axum::http::Request<Body>) -> String {
    req.headers().get("x-wh-sig").unwrap().to_str().unwrap().to_string()
}

/// V14e: a refusal is signed by the control key, bound to the request it
/// answers: it checks for that request's signature, and for no other.
#[tokio::test]
async fn r3_v14e_a_refusal_is_signed_and_bound_to_its_request() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let cmd: enroll::WorkerCommand = serde_json::from_value(json!({ "command_id": cs::new_id(), "action": "revoke", "expected_enrollment": 1, "reason": "stolen" })).unwrap();
    enroll::command(&shared, &c.worker.hex(), &cmd).unwrap();
    let body = serde_json::to_vec(&c.register_body(BootId(cs::new_id()), "host-mbp")).unwrap();
    let req = c.request("POST", "/worker/v1/register", &body);
    let mine = sig_of(&req);
    let (status, h, bytes) = send(&shared, req).await;
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!((status, v["refusal"].as_str()), (StatusCode::UNAUTHORIZED, Some("revoked")));
    assert!(refusal_signed(&shared, &c, &h, status, &bytes, &mine, 1), "signed, for this request");
    let other = sig_of(&c.request("POST", "/worker/v1/register", &body));
    assert!(!refusal_signed(&shared, &c, &h, status, &bytes, &other, 1), "for no other request");
    // A blob's 404, too.
    let q = format!("/worker/v1/blobs/sha256:{}?attempt=x.1", "0".repeat(64));
    let c2 = Caller::new(&shared, "mini", evil_key());
    let req = c2.request("GET", &q, b"");
    let mine = sig_of(&req);
    let (status, h, bytes) = send(&shared, req).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(refusal_signed(&shared, &c2, &h, status, &bytes, &mine, 1));
}

/// V14f (the verifier's probe `r2v_revoke_on_a_waiting_exchange`): the
/// waiting exchange of a revoked session answers 200, signed, with the
/// Revoke; the next request gets the signed final 401.
#[tokio::test]
async fn r3_v14f_a_revoke_answers_the_waiting_exchange_with_its_command() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let w = register_http(&shared, &c, BootId(cs::new_id()), "host-mbp").await;
    let waiting = tokio::spawn({
        let (shared, req) = (shared.clone(), c.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, vec![], 10_000)));
        async move { send(&shared, req).await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let cmd: enroll::WorkerCommand = serde_json::from_value(json!({ "command_id": cs::new_id(), "action": "revoke", "expected_enrollment": 1, "reason": "stolen" })).unwrap();
    enroll::command(&shared, &c.worker.hex(), &cmd).unwrap();
    let (status, h, bytes) = waiting.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
    let sig = h.get("x-wh-control-sig").expect("signed").to_str().unwrap();
    assert!(enroll::verify_lines(&control_key_id(&shared), &wire::exchange_reply_lines(c.control, w.header.session, &bytes), sig));
    let r: ExchangeResponse = serde_json::from_slice(&bytes).unwrap();
    assert!(matches!(r.commands.as_slice(), [x] if matches!(&x.body, Command::Revoke(v) if v.reason == "stolen")), "{:?}", r.commands);
    let req = c.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, vec![], 0));
    let mine = sig_of(&req);
    let (status, h, bytes) = send(&shared, req).await;
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!((status, v["refusal"].as_str()), (StatusCode::UNAUTHORIZED, Some("revoked")));
    assert!(refusal_signed(&shared, &c, &h, status, &bytes, &mine, 1));
}

/// A PUT naming `w` whose body never comes, with a signature that isn't
/// its worker's.
fn unsigned_slow_put(shared: &Shared, w: WorkerId) -> tokio::task::JoinHandle<StatusCode> {
    let s = shared.clone();
    tokio::spawn(async move {
        let body = Body::from_stream(tokio_stream::pending::<std::result::Result<axum::body::Bytes, std::io::Error>>());
        let req = axum::http::Request::builder()
            .method("PUT")
            .uri(format!("/worker/v1/blobs/sha256:{}?attempt=x.1&purpose=artifact", "0".repeat(64)))
            .header("host", "127.0.0.1:7500")
            .header("x-wh-worker", w.to_string())
            .header("x-wh-time", crate::fleet::link::now_ms().to_string())
            .header("x-wh-content-sha256", "0".repeat(64))
            .header("x-wh-sig", "AAAA")
            .body(body)
            .unwrap();
        crate::server::router(s).oneshot(req).await.unwrap().status()
    })
}

/// V14g (the verifier's probe `r2v_upload_slots_taken_before_auth`): an
/// unsigned upload naming a worker takes none of its slots, nor the
/// control plane's: a signed one goes through while they hang.
#[tokio::test]
async fn r3_v14g_an_unsigned_upload_takes_no_slot() {
    let shared = hub();
    let victim = Caller::new(&shared, "mbp", laptop_key());
    let mine = pinned(&shared, victim.worker);
    let mut tasks: Vec<_> = (0..2).map(|_| unsigned_slow_put(&shared, victim.worker)).collect();
    let others: Vec<Caller> = (0..4).map(|i| Caller::new(&shared, &format!("w{i}"), Key::from_seed("worker", &[40 + i as u8; 32]).unwrap())).collect();
    for o in &others[..3] {
        tasks.push(unsigned_slow_put(&shared, o.worker));
        tasks.push(unsigned_slow_put(&shared, o.worker));
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let bytes = b"hello".to_vec();
    let q = format!("/worker/v1/blobs/{}?attempt={}.{}&purpose=artifact", Digest::of(&bytes).as_str(), mine.run, mine.n);
    let (status, _, body) = send(&shared, victim.request("PUT", &q, &bytes)).await;
    assert_eq!(status, StatusCode::CREATED, "its own slot: {}", String::from_utf8_lossy(&body));
    let theirs = pinned(&shared, others[3].worker);
    let q = format!("/worker/v1/blobs/{}?attempt={}.{}&purpose=artifact", Digest::of(&bytes).as_str(), theirs.run, theirs.n);
    let (status, _, body) = send(&shared, others[3].request("PUT", &q, &bytes)).await;
    assert_eq!(status, StatusCode::CREATED, "a slot of the eight: {}", String::from_utf8_lossy(&body));
    for t in &tasks {
        assert!(t.is_finished(), "an unsigned upload is refused at once, its body never read");
    }
}

/// V14g: the signature is checked from the headers, before the body: a
/// known worker's request with a bad signature is refused with its body
/// unread.
#[tokio::test]
async fn r3_v14g_a_bad_signature_is_refused_before_its_body() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let read = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let r2 = read.clone();
    let chunks = tokio_stream::iter((0..24).map(move |_| {
        r2.fetch_add(1 << 20, Ordering::SeqCst);
        Ok::<_, std::io::Error>(axum::body::Bytes::from(vec![0u8; 1 << 20]))
    }));
    let req = axum::http::Request::builder()
        .method("PUT")
        .uri(format!("/worker/v1/blobs/sha256:{}?attempt=x.1&purpose=artifact", "0".repeat(64)))
        .header("host", "127.0.0.1:7500")
        .header("x-wh-worker", c.worker.hex())
        .header("x-wh-time", crate::fleet::link::now_ms().to_string())
        .header("x-wh-content-sha256", "0".repeat(64))
        .header("x-wh-sig", "AAAA")
        .body(Body::from_stream(chunks))
        .unwrap();
    let res = crate::server::router(shared.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    assert!(read.load(Ordering::SeqCst) <= 1 << 20, "{} bytes of its body read", read.load(Ordering::SeqCst));
}

/// V14g: a body that isn't the one its `x-wh-content-sha256` names is 400,
/// and its request is remembered as seen: sent again, it's refused.
#[tokio::test]
async fn r3_v14g_a_body_that_isnt_its_hash_is_400_and_seen() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let good = serde_json::to_vec(&c.register_body(BootId(cs::new_id()), "host-mbp")).unwrap();
    let req = c.request("POST", "/worker/v1/register", &good);
    let (parts, _) = req.into_parts();
    let mut bad = good.clone();
    bad.push(b' ');
    let (status, _, _) = send(&shared, axum::http::Request::from_parts(parts.clone(), Body::from(bad))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, bytes) = send(&shared, axum::http::Request::from_parts(parts, Body::from(good))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{}", String::from_utf8_lossy(&bytes));
    assert!(String::from_utf8_lossy(&bytes).contains("sent before"));
}

/// N6 (the verifier's probe `r2v_rate_limited_still_writes_fleet_seen`):
/// a request over its worker's rate is refused before `fleet_seen` is
/// written: a 429 costs no database write.
#[tokio::test]
async fn r3_n6_a_429_writes_nothing() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let w = register_http(&shared, &c, BootId(cs::new_id()), "host-mbp").await;
    let count = || -> i64 { shared.lock().store.conn().query_row("SELECT count(*) FROM fleet_seen", [], |r| r.get(0)).unwrap() };
    let before = count();
    let (mut ok, mut slow) = (0i64, 0i64);
    // Until it's been slowed 50 times: bounded by requests sent, not by
    // time, so a loaded machine still gets there.
    for _ in 0..5000 {
        let (s, _, _) = send(&shared, c.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, vec![], 0))).await;
        if s == StatusCode::TOO_MANY_REQUESTS {
            slow += 1
        } else {
            ok += 1
        }
        if slow >= 50 {
            break;
        }
    }
    assert!(slow > 0, "never slowed");
    assert_eq!(count() - before, ok, "{ok} taken, {slow} slowed");
}

/// N1: an event the control plane drops (on an attempt its sender doesn't
/// hold) has its place acknowledged, and nothing else of it is kept.
#[tokio::test]
async fn r3_n1_a_dropped_events_place_is_acknowledged() {
    let shared = hub();
    let victim = Caller::new(&shared, "mbp", laptop_key());
    let evil = Caller::new(&shared, "evil", evil_key());
    let theirs = pinned(&shared, victim.worker);
    let w = register_http(&shared, &evil, BootId(cs::new_id()), "host-evil").await;
    let ev = |seq: u64| {
        let bytes = serde_json::to_string(&json!({ "type": "preparing", "lease_ms": 1000 })).unwrap();
        WireEvent { stream: Stream::Attempt { attempt: theirs }, seq, event: EventId(cs::new_id()), lane: Lane::Run, digest: Digest::of(bytes.as_bytes()), bytes }
    };
    let made_up = AttemptRef { run: RunId(cs::new_id()), n: 1 };
    let mut other = ev(4);
    other.stream = Stream::Attempt { attempt: made_up };
    let (status, _, bytes) = send(&shared, evil.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, vec![ev(1), ev(2), other], 0))).await;
    assert_eq!(status, StatusCode::OK);
    let r: ExchangeResponse = serde_json::from_slice(&bytes).unwrap();
    let mut acks: Vec<(Stream, u64)> = r.acks.iter().map(|a| (a.stream.clone(), a.seq)).collect();
    acks.sort_by_key(|(s, _)| admit::stream_key(s));
    let mut want = vec![(Stream::Attempt { attempt: theirs }, 2), (Stream::Attempt { attempt: made_up }, 4)];
    want.sort_by_key(|(s, _)| admit::stream_key(s));
    assert_eq!(acks, want);
    let (n, cursors): (i64, i64) =
        shared.lock().store.conn().query_row("SELECT (SELECT count(*) FROM exec_events), (SELECT count(*) FROM exec_cursors)", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!((n, cursors), (0, 0), "no row, no cursor");
}

/// A binding row for `a` on its worker, in `block`.
fn binding(a: &cs::AttemptRow, block: &str) -> cs::BindingRow {
    cs::BindingRow {
        binding_id: crate::execution::ids::BindingId(cs::new_id()),
        run_id: a.run_id,
        n: a.n,
        generation: 1,
        worker_id: a.worker_id.unwrap(),
        instance: "host-mbp".into(),
        session: Some("session:wheelhouse".into()),
        window: None,
        block: Some(block.into()),
        label: "S-1".into(),
        agent_session: None,
        activation: crate::execution::state::ActivationMode::Required,
        correlation: None,
        state: crate::execution::binding::BindingState::Live,
    }
}

/// N9: a remote pane's absence, as its worker shows it. A row its control
/// plane kept with no bytes (a refusal's) never hides the worker's `Ended`
/// before it; a delta inventory is never proof, only a full one.
#[tokio::test]
async fn r3_n9_stop_proof_reads_kept_events_and_full_inventories_only() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let me = pinned(&shared, c.worker);
    let a = cs::attempt(shared.lock().store.conn(), me).unwrap().unwrap();
    let b = binding(&a, "block:9");
    let stream = admit::stream_key(&Stream::Attempt { attempt: me });
    let put = |seq: i64, bytes: &str, disposition: &str| {
        shared
            .lock()
            .store
            .conn()
            .execute(
                "INSERT INTO exec_events (principal, stream, seq, event_id, digest, bytes, disposition, received_at) VALUES (?1, ?2, ?3, ?4, 'sha256:x', ?5, ?6, '2026-12-12T00:00:00Z')",
                params![cs::worker_principal(c.worker), stream, seq, cs::new_id().hex(), bytes, disposition],
            )
            .unwrap()
    };
    put(2, "", "refused");
    assert!(!shown_gone_by_worker(&shared.lock(), &a, &b));
    put(3, r#"{"type":"ended","receipt":"x"}"#, "admitted");
    assert!(shown_gone_by_worker(&shared.lock(), &a, &b), "its Ended, past a refused row with no bytes");
    // Inventories: a delta without the pane proves nothing; a full one does.
    let c2 = Caller::new(&shared, "mini", evil_key());
    let me2 = pinned(&shared, c2.worker);
    let a2 = cs::attempt(shared.lock().store.conn(), me2).unwrap().unwrap();
    let b2 = binding(&a2, "block:10");
    let links = shared.lock().workers.clone();
    links.took_inventory(c2.worker, &inventory(3, Some(2), "host-mini"));
    assert!(!shown_gone_by_worker(&shared.lock(), &a2, &b2), "a delta isn't proof");
    links.took_inventory(c2.worker, &inventory(4, None, "host-mini"));
    assert!(shown_gone_by_worker(&shared.lock(), &a2, &b2), "a full inventory is");
}
