//! Round 2's regression tests on the control plane (spec/review-m2-a-r1.md):
//! each fails at `4aa3b86`. Most are the reviewers' probes, asserting the
//! fixed behavior.

use super::tests::*;
use super::*;
use crate::execution::ids::{EventId, RunId};
use crate::execution::wire::EventBody;
use crate::record::keys::Key;
use axum::body::Body;
use tower::ServiceExt;

fn evil_key() -> Key {
    Key::from_seed("worker", &[0xEEu8; 32]).unwrap()
}

fn attempt_event(attempt: AttemptRef, seq: u64, id: EventId, pad: &str) -> WireEvent {
    let bytes = serde_json::to_string(&json!({ "type": "preparing", "pad": pad })).unwrap();
    WireEvent { stream: Stream::Attempt { attempt }, seq, event: id, lane: Lane::Run, digest: Digest::of(bytes.as_bytes()), bytes }
}

fn events_of(shared: &Shared, attempt: AttemptRef) -> i64 {
    shared.lock().store.conn().query_row("SELECT count(*) FROM exec_events WHERE stream LIKE ?1", [format!("attempt:{attempt}%")], |r| r.get(0)).unwrap()
}

/// Sec-1 (security probes 1 and 1b): a worker's events on another worker's
/// attempt are dropped before anything is kept: no quarantine, no row, no
/// cursor, whether by a reused event ID or another digest at one place.
#[tokio::test]
async fn r2_sec1_a_worker_never_touches_another_workers_attempt() {
    let shared = hub();
    let victim = Caller::new(&shared, "mbp", laptop_key());
    let evil = Caller::new(&shared, "evil", evil_key());
    let theirs = pinned(&shared, victim.worker);
    let w = register_http(&shared, &evil, BootId(cs::new_id()), "host-evil").await;
    let id = EventId(cs::new_id());
    let ex = |events: Vec<WireEvent>| {
        let (shared, req) = (shared.clone(), evil.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, events, 0)));
        async move { send(&shared, req).await.0 }
    };
    assert_eq!(ex(vec![attempt_event(theirs, 1, id, "a"), attempt_event(theirs, 2, id, "b")]).await, StatusCode::OK);
    assert_eq!(ex(vec![attempt_event(theirs, 1, EventId(cs::new_id()), "c")]).await, StatusCode::OK);
    assert_eq!(cs::attempt(shared.lock().store.conn(), theirs).unwrap().unwrap().phase, AttemptPhase::Offered, "untouched");
    assert_eq!(events_of(&shared, theirs), 0, "nothing of it kept");
}

/// Sec-1 (security probe 10): events on made-up attempts keep no bytes and
/// make no cursor.
#[tokio::test]
async fn r2_sec1_events_on_made_up_attempts_keep_nothing() {
    let shared = hub();
    let evil = Caller::new(&shared, "evil", evil_key());
    let w = register_http(&shared, &evil, BootId(cs::new_id()), "host-evil").await;
    let pad = "x".repeat(60_000);
    for _ in 0..4 {
        let events: Vec<WireEvent> = (0..16).map(|_| attempt_event(AttemptRef { run: RunId(cs::new_id()), n: 1 }, 1, EventId(cs::new_id()), &pad)).collect();
        assert_eq!(send(&shared, evil.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, events, 0))).await.0, StatusCode::OK);
    }
    let (n, cursors): (i64, i64) =
        shared.lock().store.conn().query_row("SELECT (SELECT count(*) FROM exec_events), (SELECT count(*) FROM exec_cursors)", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!((n, cursors), (0, 0));
}

/// Sec-2: a worker that floods is slowed (429 with `retry_after_ms`), and
/// only it: another worker's Register goes through meanwhile.
#[tokio::test]
async fn r2_sec2_a_flood_slows_its_worker_only() {
    let shared = hub();
    let victim = Caller::new(&shared, "mbp", laptop_key());
    let evil = Caller::new(&shared, "evil", evil_key());
    let mine = pinned(&shared, evil.worker);
    let q = format!("/worker/v1/blobs/sha256:{}?attempt={}.{}", "0".repeat(64), mine.run, mine.n);
    // Faster than its refill (RATE_PER_S) it's slowed once its burst is
    // spent, however long that takes under load: bounded by requests sent,
    // not by time.
    let mut slowed = None;
    for i in 0..5000 {
        let (status, _, bytes) = send(&shared, evil.request("GET", &q, b"")).await;
        if status == StatusCode::TOO_MANY_REQUESTS {
            let e: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert!(e["error"]["retry_after_ms"].is_u64(), "{e}");
            slowed = Some(i);
            break;
        }
    }
    assert!(slowed.is_some(), "5000 requests as fast as they go are never slowed");
    let w = register_http(&shared, &victim, BootId(cs::new_id()), "host-mbp").await;
    assert_eq!(w.header.connection, 1, "another worker's register goes through");
}

/// Sec-3 (security probe 2): what's held past holes is bounded per worker,
/// across its streams: 512 events and 8 MiB.
#[tokio::test]
async fn r2_sec3_held_events_are_bounded_per_worker() {
    let shared = hub();
    let evil = Caller::new(&shared, "evil", evil_key());
    let streams: Vec<AttemptRef> = (0..16).map(|_| pinned(&shared, evil.worker)).collect();
    let w = register_http(&shared, &evil, BootId(cs::new_id()), "host-evil").await;
    let principal = cs::worker_principal(evil.worker);
    let links = shared.lock().workers.clone();
    let pad = "x".repeat(60_000);
    for round in 0..12u64 {
        // One 60 KiB event on each of 16 of its own attempts, past a hole (seq 1 never comes).
        let events: Vec<WireEvent> = streams.iter().map(|a| attempt_event(*a, 2 + round, EventId(cs::new_id()), &pad)).collect();
        let (status, _, _) = send(&shared, evil.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, events, 0))).await;
        assert_eq!(status, StatusCode::OK);
    }
    let held: Vec<usize> = lock(&links.0.held).iter().filter(|((p, _), _)| *p == principal).flat_map(|(_, h)| h.values()).map(|e| e.bytes.len()).collect();
    assert!(held.len() <= 512 && held.iter().sum::<usize>() <= 8 << 20, "{} events, {} bytes held", held.len(), held.iter().sum::<usize>());
}

/// Sec-4 (security probe 4): a blob goes only to a live attempt the worker
/// holds, at most 16 of them.
#[tokio::test]
async fn r2_sec4_a_blob_goes_only_to_a_live_attempt_within_its_quota() {
    let shared = hub();
    let evil = Caller::new(&shared, "evil", evil_key());
    let put = |a: AttemptRef, i: u32| {
        let bytes = i.to_le_bytes().repeat(256);
        let q = format!("/worker/v1/blobs/{}?attempt={}.{}&purpose=artifact", Digest::of(&bytes).as_str(), a.run, a.n);
        let (shared, req) = (shared.clone(), evil.request("PUT", &q, &bytes));
        async move { send(&shared, req).await.0 }
    };
    let ended = pinned(&shared, evil.worker);
    shared.lock().store.conn().execute("UPDATE exec_attempts SET phase = 'ended' WHERE run_id = ?1 AND n = ?2", params![ended.run.hex(), ended.n]).unwrap();
    assert_eq!(put(ended, 0).await, StatusCode::NOT_FOUND, "an ended attempt takes none");
    let live = pinned(&shared, evil.worker);
    for i in 1..=16 {
        assert_eq!(put(live, i).await, StatusCode::CREATED, "blob {i}");
    }
    assert_eq!(put(live, 17).await, StatusCode::FORBIDDEN, "the seventeenth is over its quota");
}

/// Sec-7 (security probe 8): an unsigned upload's body isn't read: refused
/// on its headers.
#[tokio::test]
async fn r2_sec7_an_unsigned_upload_is_refused_before_its_body() {
    let shared = hub();
    shared.lock().tailnet_owner = Some("you@example.com".into());
    let read = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let r2 = read.clone();
    let chunks = tokio_stream::iter((0..24).map(move |_| {
        r2.fetch_add(1 << 20, Ordering::SeqCst);
        Ok::<_, std::io::Error>(axum::body::Bytes::from(vec![0u8; 1 << 20]))
    }));
    let req = axum::http::Request::builder()
        .method("PUT")
        .uri(format!("/worker/v1/blobs/sha256:{}?attempt=x.1&purpose=artifact", "0".repeat(64)))
        .header("host", "studio.tail1.ts.net:7500")
        .body(Body::from_stream(chunks))
        .unwrap();
    let tailnet = crate::server::router(shared.clone()).layer(axum::middleware::from_fn_with_state(shared.clone(), crate::server::owner_only));
    let res = tailnet.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    assert!(read.load(Ordering::SeqCst) <= 1 << 20, "{} bytes of its body read", read.load(Ordering::SeqCst));
}

/// Proto-S5 (protocol probe 8): `pack` measures each event as it's sent,
/// escapes and all: what it packs fits the control plane's 1 MiB.
#[test]
fn r2_proto_s5_what_pack_packs_fits_the_body_limit() {
    let t = Tuning::default();
    let stream = Stream::Attempt { attempt: AttemptRef { run: RunId(cs::new_id()), n: 1 } };
    let detail = "say \"x\" ".repeat(370);
    let events: Vec<WireEvent> = (1..=256)
        .map(|seq| {
            let bytes =
                serde_json::to_string(&EventBody::CommandRejected { command: crate::execution::ids::CommandId(cs::new_id()), reason: ReasonCode::Other, detail: detail.clone() })
                    .unwrap();
            WireEvent { stream: stream.clone(), seq, event: EventId(cs::new_id()), lane: Lane::Control, digest: Digest::of(bytes.as_bytes()), bytes }
        })
        .collect();
    let packed = crate::worker::link::pack(events, &t);
    let header: Header = serde_json::from_value(fixture("wire/exchange.json")["exchanges"][0]["request"]["header"].clone()).unwrap();
    let body = serde_json::to_vec(&ExchangeRequest { header, ack_commands: 0, events: packed, inventory: None, wait_ms: 0 }).unwrap();
    assert!(body.len() <= t.max_body_bytes as usize, "{} bytes", body.len());
}

/// Proto-S7: a waiting exchange woken for a session that's over answers
/// 401, with no command.
#[tokio::test]
async fn r2_proto_s7_a_waiting_exchange_of_a_session_that_ended_is_401() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let w1 = register_http(&shared, &c, BootId(cs::new_id()), "host-mbp").await;
    let waiting = tokio::spawn({
        let (shared, req) = (shared.clone(), c.request("POST", "/worker/v1/exchange", &exchange_body(&w1.header, 0, vec![], 10_000)));
        async move { send(&shared, req).await.0 }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    register_http(&shared, &c, BootId(cs::new_id()), "host-mbp").await;
    assert_eq!(waiting.await.unwrap(), StatusCode::UNAUTHORIZED);
}

/// Proto-S8: two boots taking turns as one worker (A, B, A) are a clone:
/// 409 `duplicate_worker`, the worker quarantined, its attempts
/// inspected. A single restart (A, then B) is never one.
#[tokio::test]
async fn r2_proto_s8_two_boots_taking_turns_are_a_clone() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let me = pinned(&shared, c.worker);
    let (a, b) = (BootId(cs::new_id()), BootId(cs::new_id()));
    register_http(&shared, &c, a, "host-mbp").await;
    register_http(&shared, &c, b, "host-mbp").await;
    let state = || -> String { shared.lock().store.conn().query_row("SELECT state FROM exec_workers WHERE worker_id = ?1", [c.worker.hex()], |r| r.get(0)).unwrap() };
    assert_eq!(state(), "active", "a restart isn't a clone");
    let body = serde_json::to_vec(&c.register_body(a, "host-mbp")).unwrap();
    let (status, _, bytes) = send(&shared, c.request("POST", "/worker/v1/register", &body)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{}", String::from_utf8_lossy(&bytes));
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["error"]["code"], "duplicate_worker");
    assert_eq!(state(), "quarantined");
    let pending = cs::outbox_pending(shared.lock().store.conn(), &cs::worker_principal(c.worker)).unwrap();
    assert!(pending.iter().any(|x| matches!(&x.body, Command::Inspect(i) if i.attempt == Some(me))), "its attempts inspected");
    let body = serde_json::to_vec(&c.register_body(b, "host-mbp")).unwrap();
    assert_eq!(send(&shared, c.request("POST", "/worker/v1/register", &body)).await.0, StatusCode::CONFLICT, "both refused");
    // An attention item says to revoke it.
    let core = shared.lock();
    let states = core.store.states().unwrap();
    let items: Vec<serde_json::Value> = crate::evidence::attention(&core, &states).into_iter().filter(|a| a["kind"] == "worker").collect();
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(
        items[0]["text"],
        "Worker mbp is quarantined (two machines register as this worker): revoke it, then on each machine run wh worker leave --new-key and enroll it on its own"
    );
    assert_eq!(items[0]["actions"], json!(["wh workers revoke mbp --reason TEXT", "wh worker leave --new-key"]));
}

/// Nit (protocol probe 7): a lane stops at the first command that doesn't
/// fit, so one attempt's commands never go out of order.
#[test]
fn r2_nit_fill_never_reorders_a_lane() {
    let t = Tuning { max_body_bytes: 200_000, max_event_bytes: 65_536, ..Tuning::default() };
    let attempt = AttemptRef { run: RunId(cs::new_id()), n: 1 };
    let drain = |seq: u64, len: usize| WireCommand {
        cmd_seq: seq,
        command: crate::execution::ids::CommandId(cs::new_id()),
        lane: Lane::Input,
        attempt: Some(attempt),
        expected_revision: None,
        body: Command::Drain(wire::Drain { reason: "x".repeat(len) }),
    };
    let out = fill(vec![drain(1, 150_000), drain(2, 10)], &t);
    assert!(out.is_empty(), "sent {:?}", out.iter().map(|c| c.cmd_seq).collect::<Vec<_>>());
}

/// Nit (security probe 6): only the worker transport's own routes skip the
/// tailnet's owner check: any other path under `/worker/v1/` needs it.
#[tokio::test]
async fn r2_nit_only_the_worker_routes_skip_the_owner_check() {
    let shared = hub();
    shared.lock().tailnet_owner = Some("you@example.com".into());
    let tailnet = crate::server::router(shared.clone()).layer(axum::middleware::from_fn_with_state(shared.clone(), crate::server::owner_only));
    for path in ["/worker/v1/nope", "/worker/v1/../index.html", "/worker/v1/blobs/x/y"] {
        let req = axum::http::Request::builder().uri(path).header("host", "studio.tail1.ts.net:7500").body(Body::empty()).unwrap();
        assert_eq!(tailnet.clone().oneshot(req).await.unwrap().status(), StatusCode::FORBIDDEN, "{path}");
    }
}

/// Nit: a register's headers are checked before it takes a register slot:
/// unsigned, it's 401 even with every slot taken.
#[tokio::test]
async fn r2_nit_an_unsigned_register_is_401_before_any_slot() {
    let shared = hub();
    let links = shared.lock().workers.clone();
    let _held: Vec<_> = (0..MAX_REGISTERS).map(|_| links.0.registers.clone().try_acquire_owned().unwrap()).collect();
    let req = axum::http::Request::builder().method("POST").uri("/worker/v1/register").header("host", "127.0.0.1:7500").body(Body::from("{}")).unwrap();
    assert_eq!(send(&shared, req).await.0, StatusCode::UNAUTHORIZED);
}

/// Nits on verdicts: a live attempt a complete inventory leaves out gets
/// one Inspect (not two, however many registers); an attempt a stream
/// conflict quarantined gets `inspect`, not `continue`.
#[tokio::test]
async fn r2_nit_verdicts_inspect_what_they_cant_continue() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let left_out = pinned(&shared, c.worker);
    shared.lock().store.conn().execute("UPDATE exec_attempts SET phase = 'running' WHERE run_id = ?1 AND n = ?2", params![left_out.run.hex(), left_out.n]).unwrap();
    register_http(&shared, &c, BootId(cs::new_id()), "host-mbp").await;
    register_http(&shared, &c, BootId(cs::new_id()), "host-mbp").await;
    let inspects = |a: AttemptRef| {
        cs::outbox_pending(shared.lock().store.conn(), &cs::worker_principal(c.worker))
            .unwrap()
            .iter()
            .filter(|x| matches!(&x.body, Command::Inspect(i) if i.attempt == Some(a)))
            .count()
    };
    assert_eq!(inspects(left_out), 1, "one Inspect, pending once");
    // Quarantined by a stream conflict, and in the inventory: inspect.
    let q = pinned(&shared, c.worker);
    shared
        .lock()
        .store
        .conn()
        .execute("UPDATE exec_attempts SET phase = 'quarantined', reason = 'stream_conflict' WHERE run_id = ?1 AND n = ?2", params![q.run.hex(), q.n])
        .unwrap();
    let mut r = c.register_body(BootId(cs::new_id()), "host-mbp");
    r.inventory.reservations =
        vec![serde_json::from_value(json!({ "offer": cs::new_id(), "attempt": q, "slots": 1, "boot": r.boot, "lease_until_mono_ms": 0, "state": "launched" })).unwrap()];
    let (status, _, bytes) = send(&shared, c.request("POST", "/worker/v1/register", &serde_json::to_vec(&r).unwrap())).await;
    assert_eq!(status, StatusCode::OK);
    let w: Welcome = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(w.resume.iter().find(|v| v.attempt == q).unwrap().verdict, Verdict::Inspect);
    // `full` reads every runtime: one read in part makes the inventory
    // partial, though the first is complete.
    let p = pinned(&shared, c.worker);
    shared.lock().store.conn().execute("UPDATE exec_attempts SET phase = 'running' WHERE run_id = ?1 AND n = ?2", params![p.run.hex(), p.n]).unwrap();
    let mut r = c.register_body(BootId(cs::new_id()), "host-mbp");
    let mut second = r.inventory.runtimes[0].clone();
    second.instance = "host-mbp-2".into();
    second.coverage = Coverage::Partial { missing: vec!["pane:9".into()] };
    r.inventory.runtimes.push(second);
    r.inventory.reservations =
        vec![serde_json::from_value(json!({ "offer": cs::new_id(), "attempt": p, "slots": 1, "boot": r.boot, "lease_until_mono_ms": 0, "state": "launched" })).unwrap()];
    let (status, _, bytes) = send(&shared, c.request("POST", "/worker/v1/register", &serde_json::to_vec(&r).unwrap())).await;
    assert_eq!(status, StatusCode::OK);
    let w: Welcome = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(w.resume.iter().find(|v| v.attempt == p).unwrap().verdict, Verdict::Inspect, "never continue on a partial read");
}

/// Nit: a duplicate Rex's quarantine is audited once per worker, however
/// often it registers, and the other worker's attempts are inspected too.
#[tokio::test]
async fn r2_nit_a_duplicate_rex_is_audited_once_and_inspects_both() {
    let shared = hub();
    let a = Caller::new(&shared, "mbp", laptop_key());
    let b = Caller::new(&shared, "clone", Key::from_seed("worker", &[5u8; 32]).unwrap());
    let theirs = pinned(&shared, a.worker);
    shared.lock().store.conn().execute("UPDATE exec_attempts SET phase = 'running' WHERE run_id = ?1 AND n = ?2", params![theirs.run.hex(), theirs.n]).unwrap();
    register_http(&shared, &a, BootId(cs::new_id()), "host-mbp").await;
    for _ in 0..2 {
        register_http(&shared, &b, BootId(cs::new_id()), "host-mbp").await;
    }
    let audits: i64 = shared.lock().store.conn().query_row("SELECT count(*) FROM exec_audit WHERE action = 'quarantine'", [], |r| r.get(0)).unwrap();
    assert_eq!(audits, 2, "once each");
    let pending = cs::outbox_pending(shared.lock().store.conn(), &cs::worker_principal(a.worker)).unwrap();
    assert!(pending.iter().any(|x| matches!(&x.body, Command::Inspect(i) if i.attempt == Some(theirs))), "the other worker's attempt is inspected");
}

/// V14a: a register's reply carries `x-wh-control-sig` over its exact
/// bytes; a changed verdict under a valid `Welcome.signature` fails it.
#[tokio::test]
async fn r2_v14a_the_register_reply_is_signed_over_its_bytes() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let key = enroll::control_key(&mut shared.lock()).unwrap().keyid();
    let body = serde_json::to_vec(&c.register_body(BootId(cs::new_id()), "host-mbp")).unwrap();
    let (status, h, bytes) = send(&shared, c.request("POST", "/worker/v1/register", &body)).await;
    assert_eq!(status, StatusCode::OK);
    let w: Welcome = serde_json::from_slice(&bytes).unwrap();
    let sig = h.get("x-wh-control-sig").expect("the reply is signed").to_str().unwrap().to_string();
    let lines = format!("wh-register-resp/v1\n{}\n{}\n{}", w.header.control, w.header.session, crate::record::hex::encode(&sha2::Sha256::digest(&bytes)));
    assert!(enroll::verify_lines(&key, &lines, &sig));
    let mut forged = w.clone();
    forged.resume = vec![wire::ResumeVerdict { attempt: AttemptRef { run: RunId(cs::new_id()), n: 1 }, verdict: Verdict::Stop }];
    let fb = serde_json::to_vec(&forged).unwrap();
    let lines = format!("wh-register-resp/v1\n{}\n{}\n{}", w.header.control, w.header.session, crate::record::hex::encode(&sha2::Sha256::digest(&fb)));
    assert!(!enroll::verify_lines(&key, &lines, &sig), "the body's change fails it");
}

/// V14c (security probe 7): enrolled again, a worker starts its principal
/// stream at seq 1 and its commands at cmd_seq 1: a fresh machine's first
/// event is admitted, and its first command is 1.
#[tokio::test]
async fn r2_v14c_a_new_enrollment_starts_its_commands_and_principal_stream_again() {
    let shared = hub();
    let old = Caller::new(&shared, "mbp", laptop_key());
    let w = register_http(&shared, &old, BootId(cs::new_id()), "host-mbp").await;
    send(&shared, old.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, (1..=3).map(principal_event).collect(), 0))).await;
    let cmd: crate::control::enroll::WorkerCommand =
        serde_json::from_value(json!({ "command_id": cs::new_id(), "action": "revoke", "expected_enrollment": 1, "reason": "stolen" })).unwrap();
    crate::control::enroll::command(&shared, &old.worker.hex(), &cmd).unwrap();
    let fresh = Caller::new(&shared, "mbp", evil_key());
    assert_eq!((fresh.worker, fresh.enrollment), (old.worker, 2));
    let w = register_http(&shared, &fresh, BootId(cs::new_id()), "host-mbp").await;
    let mut mine = principal_event(1);
    mine.bytes = serde_json::to_string(&EventBody::Drained { active: vec![AttemptRef { run: RunId(cs::new_id()), n: 1 }] }).unwrap();
    mine.digest = Digest::of(mine.bytes.as_bytes());
    let (_, _, bytes) = send(&shared, fresh.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, vec![mine], 0))).await;
    let r: ExchangeResponse = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(r.acks.iter().map(|a| (a.stream.clone(), a.seq)).collect::<Vec<_>>(), [(Stream::Principal, 1)], "its own seq 1, admitted");
    let first = {
        let core = shared.lock();
        let c = core.store.conn();
        cs::outbox_push(c, &cs::worker_principal(old.worker), Lane::Control, None, None, Command::Undrain, &crate::time::now_ms()).unwrap().cmd_seq
    };
    assert_eq!(first, 1, "the new enrollment's first command");
}

/// Sec-2 and Proto-S6: a worker drained while its request was checked is
/// answered 503 with `retry_after_ms`, never a 401 with no retry; revoked
/// then, it's a final 401 that says `revoked`.
#[tokio::test]
async fn r2_sec2_changed_while_checked_is_503_and_revoked_is_final() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let body = serde_json::to_vec(&c.register_body(BootId(cs::new_id()), "host-mbp")).unwrap();
    let (s2, w) = (shared.clone(), c.worker);
    CHECKED.with(|x| {
        *x.borrow_mut() = Some(Box::new(move || {
            s2.lock().store.conn().execute("UPDATE exec_workers SET state = 'draining' WHERE worker_id = ?1", [w.hex()]).unwrap();
        }))
    });
    let (status, _, bytes) = send(&shared, c.request("POST", "/worker/v1/register", &body)).await;
    let e: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{e}");
    assert!(e["error"]["retry_after_ms"].is_u64(), "{e}");
    assert!(e.get("refusal").is_none());
    let (status, _, _) = send(&shared, c.request("POST", "/worker/v1/register", &body)).await;
    assert_eq!(status, StatusCode::OK, "taken once it's asked again");
    let (s2, w) = (shared.clone(), c.worker);
    CHECKED.with(|x| {
        *x.borrow_mut() = Some(Box::new(move || {
            s2.lock().store.conn().execute("UPDATE exec_workers SET state = 'revoked' WHERE worker_id = ?1", [w.hex()]).unwrap();
        }))
    });
    let (status, _, bytes) = send(&shared, c.request("POST", "/worker/v1/register", &body)).await;
    let e: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!((status, e["refusal"].as_str()), (StatusCode::UNAUTHORIZED, Some("revoked")), "{e}");
}

/// Sec-7: blob uploads at once are bounded: two per worker, eight in all.
#[test]
fn r2_sec7_uploads_at_once_are_bounded() {
    let links = Links::default();
    let one = WorkerId(cs::new_id());
    let held: Vec<_> = (0..2).map(|_| links.upload_slot(one).unwrap()).collect();
    assert!(links.upload_slot(one).is_none(), "a third of one worker's");
    let mut others: Vec<_> = (0..3)
        .flat_map(|_| {
            let w = WorkerId(cs::new_id());
            [links.upload_slot(w).unwrap(), links.upload_slot(w).unwrap()]
        })
        .collect();
    assert!(links.upload_slot(WorkerId(cs::new_id())).is_none(), "a ninth in all");
    others.pop();
    assert!(links.upload_slot(WorkerId(cs::new_id())).is_some(), "one freed, one taken");
    drop(held);
}
