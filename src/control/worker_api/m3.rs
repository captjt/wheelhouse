//! M3 on the control plane's side of the link: `Links` on the hub's clock,
//! `LinkSource`, the worker's observation written on its transitions, and
//! the register limit's wait.

use super::tests::{Caller, exchange_body, fixture, hub, laptop_key, register_http, send};
use super::*;
use crate::clock::FakeClock;
use crate::control::views::{self, LinkSource};

/// A hub whose links read `clock` (as `Core.clock` would be).
fn hub_on(clock: Arc<FakeClock>) -> Shared {
    let shared = hub();
    {
        let mut core = shared.lock();
        core.workers = Links::with_clock(clock.clone());
        core.clock = clock;
    }
    shared
}

fn worker_obs(shared: &Shared, w: WorkerId) -> (String, i64) {
    shared.lock().store.conn().query_row("SELECT obs_quality, revision FROM exec_workers WHERE worker_id = ?1", [w.hex()], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
}

fn changes(shared: &Shared, subject: &str) -> i64 {
    shared.lock().store.conn().query_row("SELECT COUNT(*) FROM exec_changes WHERE subject = ?1", [subject], |r| r.get(0)).unwrap()
}

/// A link's last exchange is on the hub's clock, so a fake one
/// moved 31 s makes the worker unreachable with no wait; the sweep writes
/// the worker's `obs_quality` on that transition only (one change row),
/// and its next exchange makes it current again.
#[tokio::test]
async fn links_read_the_hubs_clock_and_write_the_workers_observation_on_its_transitions() {
    let clock = Arc::new(FakeClock::at("2026-12-13T10:00:00.000Z"));
    let shared = hub_on(clock.clone());
    let c = Caller::new(&shared, "mbp", laptop_key());
    let subject = cs::worker_principal(c.worker);
    assert_eq!(worker_obs(&shared, c.worker).0, "unknown", "nothing heard yet");
    let w = register_http(&shared, &c, BootId(cs::new_id()), "host-mbp").await;
    let (q, rev) = worker_obs(&shared, c.worker);
    assert_eq!(q, "current", "current from its Register");
    let links = shared.lock().workers.clone();
    assert_eq!(links.since(c.worker), Duration::ZERO, "the fake clock hasn't moved");
    clock.advance(29_000);
    assert!(sweep(&shared).unwrap().is_empty(), "29 s: still reachable");
    clock.advance(2_000);
    assert_eq!(links.since(c.worker), Duration::from_secs(31));
    let before = changes(&shared, &subject);
    assert_eq!(sweep(&shared).unwrap(), [c.worker], "31 s on the hub's clock, no real wait");
    let (q, rev2) = worker_obs(&shared, c.worker);
    assert_eq!((q.as_str(), rev2), ("unreachable", rev + 1));
    assert_eq!(changes(&shared, &subject), before + 1, "one change row for the transition");
    sweep(&shared).unwrap();
    assert_eq!(worker_obs(&shared, c.worker).1, rev2, "a second sweep writes nothing");
    let view = views::worker_view(shared.lock().store.conn(), c.worker, &links, &clock.wall()).unwrap().unwrap();
    assert!(matches!(view.observation, crate::execution::state::Observation::Unreachable { .. }), "{:?}", view.observation);
    let (status, _, _) = send(&shared, c.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, vec![], 0))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(worker_obs(&shared, c.worker), ("current".into(), rev2 + 1), "current again on its next exchange");
    assert_eq!(links.since(c.worker), Duration::ZERO);
}

/// `LinkSource` on `Links`: nothing before a worker's first
/// Register this boot; then its connection, minor, features, inventory
/// revision and Register time, its capacity, and each runtime of its
/// capabilities with its inventory's coverage. `worker_view` shows them.
/// A revoke forgets its link.
#[tokio::test]
async fn the_link_source_answers_from_the_register_and_its_exchanges() {
    let clock = Arc::new(FakeClock::at("2026-12-13T10:00:00.000Z"));
    let shared = hub_on(clock.clone());
    let c = Caller::new(&shared, "mbp", laptop_key());
    let links = shared.lock().workers.clone();
    assert!(links.link(c.worker).is_none() && links.capacity(c.worker).is_none() && links.runtimes(c.worker).is_none(), "nothing before a Register");
    let w = register_http(&shared, &c, BootId(cs::new_id()), "host-mbp").await;
    clock.advance(4_000);
    let l = links.link(c.worker).expect("a link once registered");
    assert_eq!((l.connection, l.minor, l.session_age_ms, l.inventory_rev, l.commands_pending, l.events_held, l.streams_stopped), (1, w.header.minor, 4_000, 1, 0, 0, 0));
    assert_eq!(l.features, w.features);
    assert!(l.last_register_at.as_deref().and_then(crate::time::parse).is_some());
    let cap = links.capacity(c.worker).expect("its inventory's capacity");
    assert_eq!((cap.slots_total, cap.disk_free_mb), (4, 100_000));
    let rts = links.runtimes(c.worker).expect("its runtimes");
    assert_eq!(rts.len(), 1);
    assert_eq!(rts[0].cap.instance, "host-mbp");
    assert!(matches!(rts[0].coverage, Coverage::Complete));
    // The minor is written on the worker's row too.
    let minor: i64 = shared.lock().store.conn().query_row("SELECT minor FROM exec_workers WHERE worker_id = ?1", [c.worker.hex()], |r| r.get(0)).unwrap();
    assert_eq!(minor, i64::from(w.header.minor));
    // A command queued counts at the next exchange.
    super::tests::pinned(&shared, c.worker);
    let (status, _, bytes) = send(&shared, c.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, vec![], 0))).await;
    assert_eq!(status, StatusCode::OK);
    let reply: ExchangeResponse = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(links.link(c.worker).unwrap().commands_pending as usize, reply.commands.len());
    assert!(!reply.commands.is_empty());
    // A partial inventory's coverage is what the runtime shows next.
    let mut inv = super::tests::inventory(2, Some(1), "host-mbp");
    inv.runtimes[0].coverage = Coverage::Partial { missing: vec!["s1".into()] };
    let body = serde_json::to_vec(&ExchangeRequest {
        header: w.header.clone(),
        ack_commands: 0,
        events: vec![],
        inventory: Some(inv),
        wait_ms: 0,
        rpc_replies: vec![],
        config_report: None,
        capabilities: None,
        provider_health: None,
    })
    .unwrap();
    send(&shared, c.request("POST", "/worker/v1/exchange", &body)).await;
    assert!(matches!(links.runtimes(c.worker).unwrap()[0].coverage, Coverage::Partial { .. }));
    assert_eq!(links.link(c.worker).unwrap().inventory_rev, 2);
    let view = views::worker_view(shared.lock().store.conn(), c.worker, &links, &clock.wall()).unwrap().unwrap();
    assert_eq!(view.link.as_ref().map(|l| l.connection), Some(1));
    assert!(view.capacity.is_some());
    assert!(matches!(view.runtimes[0].coverage, Coverage::Partial { .. }));
    assert!(matches!(view.observation, crate::execution::state::Observation::Current { .. }), "{:?}", view.observation);
    // Revoked: its link is forgotten.
    let cmd: crate::control::enroll::WorkerCommand =
        serde_json::from_value(json!({ "command_id": cs::new_id(), "action": "revoke", "expected_enrollment": 1, "reason": "lost" })).unwrap();
    crate::control::enroll::command(&shared, &c.worker.hex(), &cmd).unwrap();
    assert!(links.link(c.worker).is_none());
}

/// The register limit's wait against `m3/admission.json`'s register case: 5 refused in the
/// last second and 300 ms of jitter wait 2,050 ms (`retry-after: 3`). The
/// window is a second on the hub's clock: past it, the wait starts again.
#[tokio::test]
async fn a_refused_registers_wait_counts_the_refusals_in_the_last_second() {
    let case = fixture("m3/admission.json")["cases"].as_array().unwrap().iter().find(|c| c["name"] == "register").unwrap().clone();
    let refused = case["given"]["refused_last_second"].as_u64().unwrap();
    let jitter = case["given"]["jitter_ms"].as_u64().unwrap();
    let want = case["response"]["body"]["error"]["retry_after_ms"].as_u64().unwrap();
    assert_eq!(register_wait(refused, jitter), want);
    assert_eq!(want.div_ceil(1000).to_string(), case["response"]["headers"]["retry-after"].as_str().unwrap());
    assert_eq!(register_wait(40, 0), 2_000, "at most 6 count");
    let clock = Arc::new(FakeClock::at("2026-12-13T10:00:00.000Z"));
    let links = Links::with_clock(clock.clone());
    assert_eq!((0..5).map(|_| links.refuse_register()).collect::<Vec<_>>(), [0, 1, 2, 3, 4]);
    assert_eq!(links.refuse_register(), refused, "the sixth sees the five before it");
    clock.advance(999);
    assert_eq!(links.refuse_register(), 6);
    clock.advance(1);
    assert_eq!(links.refuse_register(), 1, "the first six are a second old: only the one at 999 ms counts");
    clock.advance(1_000);
    assert_eq!(links.refuse_register(), 0);
    // The message the fixture shows.
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let links = shared.lock().workers.clone();
    let _held: Vec<_> = (0..MAX_REGISTERS).map(|_| links.0.registers.clone().try_acquire_owned().unwrap()).collect();
    let body = serde_json::to_vec(&c.register_body(BootId(cs::new_id()), "host-mbp")).unwrap();
    let (status, _, bytes) = send(&shared, c.request("POST", "/worker/v1/register", &body)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    let e: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(e["error"]["message"], case["response"]["body"]["error"]["message"]);
}

// ---- rotation ---------------------------------------------------------------------------

use super::fixtures::{CONTROL, WORKER, studio};
use crate::control::enroll::{Enroll, Prior};
use crate::execution::ids::{AttemptRef, CommandId, Id128, RunId};
use crate::record::keys::Key;
use serde_json::Value;

/// The laptop's rotated key in the fixtures: bytes 96 to 127.
fn new_key() -> Key {
    Key::from_seed("worker", &(96u8..128).collect::<Vec<_>>()).unwrap()
}

fn worker_id() -> WorkerId {
    WorkerId::parse(WORKER).unwrap()
}

/// A run with a Running attempt on mbp at its enrollment now.
fn running_on_mbp(shared: &Shared, run: &str) -> AttemptRef {
    let run = RunId::parse(run).unwrap();
    let mut spec = crate::control::admit::tests::spec_a();
    spec.placement = crate::execution::spec::Placement::Pin { worker: worker_id(), requires: Default::default() };
    let bytes = serde_json::to_string(&spec).unwrap();
    let d = Digest::of(bytes.as_bytes());
    let at = "2026-12-13T10:00:00.000Z";
    shared
        .lock()
        .store
        .write(|tx| {
            let c = tx.conn();
            let n = cs::NewRun {
                run_id: run,
                docket: "S-62",
                spec: &spec,
                spec_bytes: &bytes,
                spec_digest: &d,
                policy: "{}",
                principal: "owner",
                origin: "api",
                made_docket: false,
                parent_run: None,
                at,
                project: None,
                origin_worker: None,
            };
            cs::insert_run(c, &n)?;
            cs::insert_attempt(
                c,
                &cs::NewAttempt {
                    run_id: run,
                    n: 1,
                    worker_id: worker_id(),
                    kind: crate::execution::transition::AttemptKind::Remote,
                    phase: AttemptPhase::Running,
                    offer_id: Some(crate::execution::ids::OfferId(cs::new_id())),
                    workspace_key: Some("folder:/Users/you/git/api"),
                    placement: None,
                    at,
                },
            )?;
            c.execute("UPDATE exec_runs SET status = 'running', current_n = 1 WHERE run_id = ?1", [run.hex()])?;
            Ok(())
        })
        .unwrap();
    AttemptRef { run, n: 1 }
}

fn rotation_invite(shared: &Shared, code_hash: &str, expires_at: &str) {
    shared
        .lock()
        .store
        .write(|tx| {
            tx.conn().execute(
                "INSERT INTO exec_invites (invite_id, code_hash, kind, label, grant_json, expires_at, created_at, rotates) VALUES (?1, ?2, 'host', 'mbp', 'null', ?3, ?3, ?4)",
                params![cs::new_id().hex(), code_hash, expires_at, WORKER],
            )?;
            Ok(())
        })
        .unwrap();
}

fn q<T: rusqlite::types::FromSql>(shared: &Shared, sql: &str) -> T {
    shared.lock().store.conn().query_row(sql, [], |r| r.get(0)).unwrap()
}

/// `m3/rotate.json` through `enroll`: the Enroll whose
/// `prior` the old key signed is answered with the fixture's `Enrolled`,
/// byte for byte (enrollment 2, its signature); the worker's key and
/// enrollment move on (connection 0, no session); `exec_worker_keys`
/// holds both, the old one retired; the pending Activate (cmd_seq 41) is
/// moved, not copied, to cmd_seq 1 with its command ID; both live
/// attempts move to enrollment 2, the one with nothing unacked included,
/// keeping their phases, `unknown {unreconciled}`; it's audited `rotate`.
/// The same Enroll again gets the same Enrolled and changes nothing. Each
/// receipt verifies by the key of the enrollment it names.
#[tokio::test]
async fn rotate_json_replays_through_enroll() {
    let f = fixture("m3/rotate.json");
    let shared = studio();
    let worker = worker_id();
    let a = running_on_mbp(&shared, "4807490032634aa8bd19a8b06c2a2c2a");
    let b = running_on_mbp(&shared, "41462886099060618ca8023ffe9e24ee");
    // The fixture's pending Activate, as the wire fixture writes one, for its run.
    let mut activate: WireCommand = serde_json::from_str::<Value>(fixture("wire/exchange.json")["exchanges"][3]["response_bytes"].as_str().unwrap())
        .map(|v| serde_json::from_value(v["commands"][0].clone()).unwrap())
        .unwrap();
    let moved = &f["exec_outbox_moved"]["before"];
    activate.cmd_seq = moved["cmd_seq"].as_u64().unwrap();
    activate.command = CommandId(Id128::parse(moved["command_id"].as_str().unwrap()).unwrap());
    activate.attempt = Some(a);
    if let Command::Activate(x) = &mut activate.body {
        x.attempt = a;
    }
    shared
        .lock()
        .store
        .write(|tx| {
            tx.conn().execute(
                "INSERT INTO exec_outbox (principal, cmd_seq, command_id, lane, run_id, n, body, state, created_at) VALUES (?1, ?2, ?3, 'control', ?4, 1, ?5, 'pending', ?6)",
                params![cs::worker_principal(worker), activate.cmd_seq as i64, activate.command.hex(), a.run.hex(), serde_json::to_string(&activate)?, "2026-12-13T10:00:00.000Z"],
            )?;
            Ok(())
        })
        .unwrap();
    let req: Enroll = serde_json::from_value(f["enroll"]["request"]["body"].clone()).unwrap();
    let prior = req.prior.clone().unwrap();
    assert_eq!(Prior::lines(ControlId::parse(CONTROL).unwrap(), worker, 1, &req.key, &req.code), f["enroll"]["prior_signed_lines"].as_str().unwrap());
    assert_eq!(req.key, new_key().keyid());
    let (secret, _) = enroll::parse_code(&req.code).unwrap();
    let hash = enroll::code_hash(secret);
    assert_eq!(hash, f["invite"]["exec_invites"]["code_hash"].as_str().unwrap());
    rotation_invite(&shared, &hash, "2999-01-01T00:00:00.000Z");
    let grant: crate::execution::worker::Grant = serde_json::from_value(f["enroll"]["response"]["body"]["grant"].clone()).unwrap();
    shared
        .lock()
        .store
        .write(|tx| Ok(tx.conn().execute("UPDATE exec_workers SET grant_json = ?2 WHERE worker_id = ?1", params![WORKER, serde_json::to_string(&grant)?])?))
        .unwrap();
    // The Enrolled, byte for byte.
    let e = enroll::enroll(&shared, &req).unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(serde_json::to_value(&e).unwrap(), f["enroll"]["response"]["body"]);
    assert_eq!(e.signed_lines(&req.key, &req.code), f["enroll"]["enrolled_signed_lines"].as_str().unwrap());
    // The worker's row.
    let (key, enrollment, connection, session, state): (String, i64, i64, Option<String>, String) = shared
        .lock()
        .store
        .conn()
        .query_row("SELECT key, enrollment, connection, session_id, state FROM exec_workers WHERE worker_id = ?1", [WORKER], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .unwrap();
    let after = &f["exec_workers"]["after"];
    assert_eq!((key.as_str(), enrollment, connection, session, state.as_str()), (after["key"].as_str().unwrap(), 2, 0, None, "active"));
    // exec_worker_keys: both, the old one retired.
    let keys: Vec<(i64, String, Option<String>)> = {
        let core = shared.lock();
        let mut st = core.store.conn().prepare("SELECT enrollment, key, retired_at FROM exec_worker_keys WHERE worker_id = ?1 ORDER BY enrollment").unwrap();
        st.query_map([WORKER], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(|x| x.unwrap()).collect()
    };
    let want = f["exec_worker_keys"].as_array().unwrap();
    assert_eq!(keys.len(), 2);
    for (got, want) in keys.iter().zip(want) {
        assert_eq!((got.0, got.1.as_str(), got.2.is_some()), (want["enrollment"].as_i64().unwrap(), want["key"].as_str().unwrap(), !want["retired_at"].is_null()));
    }
    // The Activate moved, not copied.
    let rows: Vec<(String, i64, String, String)> = {
        let core = shared.lock();
        let mut st = core.store.conn().prepare("SELECT principal, cmd_seq, state, body FROM exec_outbox WHERE command_id = ?1").unwrap();
        st.query_map([activate.command.hex()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap().map(|x| x.unwrap()).collect()
    };
    let after = &f["exec_outbox_moved"]["after"];
    assert_eq!(rows.len(), 1, "moved, not copied: {rows:?}");
    assert_eq!((rows[0].0.as_str(), rows[0].1, rows[0].2.as_str()), (after["principal"].as_str().unwrap(), after["cmd_seq"].as_i64().unwrap(), "pending"));
    let body: WireCommand = serde_json::from_str(&rows[0].3).unwrap();
    assert_eq!((body.cmd_seq, body.command), (1, activate.command), "its body says its new place");
    let pending = cs::outbox_pending(shared.lock().store.conn(), &cs::worker_principal(worker)).unwrap();
    assert_eq!(pending.iter().map(|c| c.cmd_seq).collect::<Vec<_>>(), [1], "the old enrollment's acked ones archived");
    // Every live attempt moved, phases kept.
    for (x, want) in [a, b].iter().zip(f["exec_attempts"].as_array().unwrap()) {
        let row = cs::attempt(shared.lock().store.conn(), *x).unwrap().unwrap();
        assert_eq!(x.run.hex(), want["run_id"].as_str().unwrap());
        assert_eq!((row.phase, row.enrollment, row.first_enrollment), (AttemptPhase::Running, Some(2), Some(1)), "{}", want["why"]);
        let r = cs::run(shared.lock().store.conn(), x.run).unwrap().unwrap();
        let shown = cs::attempt_state(shared.lock().store.conn(), &r, &row).unwrap().observation;
        assert_eq!(serde_json::to_value(&shown).unwrap(), want["observation_after"]);
    }
    let audit: (String, String, Option<String>) =
        shared.lock().store.conn().query_row("SELECT principal, subject, reason FROM exec_audit WHERE action = 'rotate'", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
    let want = &f["exec_audit"][1];
    assert_eq!((audit.0.as_str(), audit.1.as_str(), audit.2), (want["principal"].as_str().unwrap(), want["subject"].as_str().unwrap(), None));
    // A replay: the same Enrolled, nothing changes.
    let revision: i64 = q(&shared, "SELECT revision FROM exec_workers");
    let e2 = enroll::enroll(&shared, &req).unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(serde_json::to_value(&e2).unwrap(), f["replay"]["response"]["body"]);
    assert_eq!(q::<i64>(&shared, "SELECT revision FROM exec_workers"), revision, "nothing changed");
    assert_eq!(q::<i64>(&shared, "SELECT COUNT(*) FROM exec_audit WHERE action = 'rotate'"), 1);
    // Receipts by enrollment: each verifies by its own enrollment's key.
    let c = shared.lock();
    let c = c.store.conn();
    for (name, x, n) in [("old_key_receipt", a, 1), ("new_key_receipt", b, 2)] {
        let r = &f[name];
        assert_eq!(r["check"]["key_of_enrollment"], n);
        let key = crate::control::admit::receipt_key(c, worker, x, n).unwrap().expect("a key for that enrollment");
        let env: crate::record::Envelope = serde_json::from_value(r["envelope"].clone()).unwrap();
        env.verify_as(crate::execution::receipt::RECEIPT_PAYLOAD_TYPE, |k| k == key).unwrap_or_else(|e| panic!("{name}: {e:?}"));
    }
    assert_eq!(crate::control::admit::receipt_key(c, worker, a, 3).unwrap(), None, "above the attempt's enrollment");
    assert_eq!(crate::control::admit::receipt_key(c, WorkerId(cs::new_id()), a, 1).unwrap(), None, "another worker's");
    assert_eq!(prior.enrollment, 1);
}

/// A rotation's refusals: a prior signed by another key, naming another
/// enrollment, or missing, is 403 with nothing said (the fixture's body
/// code); a rotation invite's code without a prior, or a first invite's
/// with one, too. A rotation invite expired unused is 403, and is marked
/// dead by the next invite.
#[tokio::test]
async fn a_rotation_with_a_bad_prior_is_refused_as_a_bad_code_is() {
    let shared = studio();
    let worker = worker_id();
    let control = ControlId::parse(CONTROL).unwrap();
    let code = "whinv1_ERERERERERERERERERERERERERERERERERERERERERE.fe812c12f3ab4ce6ac5db69ac352f906";
    let hash = enroll::code_hash(enroll::parse_code(code).unwrap().0);
    rotation_invite(&shared, &hash, "2999-01-01T00:00:00.000Z");
    let lines = |n| Prior::lines(control, worker, n, &new_key().keyid(), code);
    let req = |prior: Option<Prior>| Enroll {
        v: 1,
        code: code.into(),
        kind: enroll::EnrollKind::Host,
        key: new_key().keyid(),
        pubkey: new_key().pubkey_base64(),
        label: "mbp".into(),
        capabilities: None,
        prior,
    };
    let other = Key::from_seed("worker", &[9u8; 32]).unwrap();
    for (why, prior) in [
        ("signed by another key", Some(Prior { worker, enrollment: 1, sig: enroll::sign_lines(&other, &lines(1)) })),
        ("another enrollment", Some(Prior { worker, enrollment: 2, sig: enroll::sign_lines(&laptop_key(), &lines(2)) })),
        ("another worker", Some(Prior { worker: WorkerId(cs::new_id()), enrollment: 1, sig: enroll::sign_lines(&laptop_key(), &lines(1)) })),
        ("none", None),
    ] {
        assert!(matches!(enroll::enroll(&shared, &req(prior)), Err(enroll::NotEnrolled::Code)), "{why}");
    }
    assert_eq!(q::<i64>(&shared, "SELECT enrollment FROM exec_workers"), 1, "nothing changed");
    // Over HTTP, with the old key's signing headers: 403, signed.
    let good = Prior { worker, enrollment: 1, sig: enroll::sign_lines(&other, &lines(1)) };
    let body = serde_json::to_vec(&req(Some(good))).unwrap();
    let c = Caller { key: laptop_key(), worker, enrollment: 1, control, skew_ms: 0 };
    let (status, headers, bytes) = send(&shared, c.request("POST", "/worker/v1/enroll", &body)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(headers.get("x-wh-control-sig").is_some_and(|v| !v.is_empty()), "signed: what tells the worker it never committed");
    let e: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(e["error"]["code"], "forbidden");
    // A first invite's code with a prior: 403 too.
    let first = enroll::invite(&shared, serde_json::from_value(json!({ "label": "mini" })).unwrap()).unwrap();
    let r = Enroll { prior: Some(Prior { worker, enrollment: 1, sig: String::new() }), ..req(None) };
    assert!(matches!(enroll::enroll(&shared, &Enroll { code: first.code, ..r }), Err(enroll::NotEnrolled::Code)));
}

/// A rotation invite names a live worker (404 for a revoked
/// one); its grant is kept unless one is given; it's audited `invite` with
/// `rotate`; an expired unused one is marked dead first; a
/// second live one is 409 `label_taken`, naming the first's expiry.
#[tokio::test]
async fn a_rotation_invite_names_a_live_worker_once() {
    let shared = studio();
    let worker = worker_id();
    // An old one, expired unused (the fixture's "before").
    let f = fixture("m3/rotate.json");
    let old = &f["invite"]["before"]["exec_invites"][0];
    shared
        .lock()
        .store
        .write(|tx| {
            tx.conn().execute(
                "INSERT INTO exec_invites (invite_id, code_hash, kind, label, grant_json, expires_at, created_at, rotates) VALUES (?1, 'h', 'host', 'mbp', 'null', ?2, ?2, ?3)",
                params![old["invite_id"].as_str().unwrap(), old["expires_at"].as_str().unwrap(), WORKER],
            )?;
            Ok(())
        })
        .unwrap();
    let req = |v: Value| -> enroll::InviteRequest { serde_json::from_value(v).unwrap() };
    let i = enroll::invite(&shared, req(json!(f["invite"]["request"]["body"]))).unwrap();
    assert_eq!(i.rotates, Some(worker));
    let v = serde_json::to_value(&i).unwrap();
    assert_eq!(v["rotates"], WORKER);
    let cleared: (String, String) = shared
        .lock()
        .store
        .conn()
        .query_row("SELECT used_at, used_by FROM exec_invites WHERE invite_id = ?1", [old["invite_id"].as_str().unwrap()], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap();
    let want = &f["invite"]["expired_cleared"];
    assert_eq!((cleared.0.as_str(), cleared.1.as_str()), (want["used_at"].as_str().unwrap(), want["used_by"].as_str().unwrap()));
    let kept: String = q(&shared, &format!("SELECT grant_json FROM exec_invites WHERE invite_id = '{}'", i.invite.hex()));
    assert_eq!(kept, "null", "the worker's own grant is kept");
    let audit: (String, String, String) =
        shared.lock().store.conn().query_row("SELECT principal, subject, reason FROM exec_audit WHERE action = 'invite'", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
    let want = &f["exec_audit"][0];
    assert_eq!((audit.0.as_str(), audit.1.as_str(), audit.2.as_str()), (want["principal"].as_str().unwrap(), want["subject"].as_str().unwrap(), "rotate"));
    // A second live one: 409, naming the first's expiry.
    let e = enroll::invite(&shared, req(json!({ "label": "mbp", "rotate": true }))).unwrap_err();
    assert_eq!(e.code, ErrorCode::LabelTaken);
    assert!(e.message.contains(&i.expires_at[11..16]), "{}", e.message);
    // A worker that isn't live: 404.
    let e = enroll::invite(&shared, req(json!({ "label": "nobody", "rotate": true }))).unwrap_err();
    assert_eq!(e.code, ErrorCode::NotFound);
    let cmd: enroll::WorkerCommand = serde_json::from_value(json!({ "command_id": cs::new_id(), "action": "revoke", "expected_enrollment": 1, "reason": "lost" })).unwrap();
    enroll::command(&shared, WORKER, &cmd).unwrap();
    let e = enroll::invite(&shared, req(json!({ "label": "mbp", "rotate": true }))).unwrap_err();
    assert_eq!((e.code, e.message.as_str()), (ErrorCode::NotFound, f["refused"][2]["body"]["error"]["message"].as_str().unwrap()));
}

/// Rotate mbp (the wire fixtures' worker, at enrollment 1) to the new key
/// by invite and `prior`, then register its new enrollment: the Welcome.
fn rotate_and_register(shared: &Shared) -> (Authed, Welcome) {
    let worker = worker_id();
    let control = ControlId::parse(CONTROL).unwrap();
    let i = enroll::invite(shared, serde_json::from_value(json!({ "label": "mbp", "rotate": true })).unwrap()).unwrap();
    let sig = enroll::sign_lines(&laptop_key(), &Prior::lines(control, worker, 1, &new_key().keyid(), &i.code));
    let req = Enroll {
        v: 1,
        code: i.code,
        kind: enroll::EnrollKind::Host,
        key: new_key().keyid(),
        pubkey: new_key().pubkey_base64(),
        label: "mbp".into(),
        capabilities: None,
        prior: Some(Prior { worker, enrollment: 1, sig }),
    };
    let e = enroll::enroll(shared, &req).unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(e.enrollment, 2);
    let who = Authed { kind: AuthedKind::Host, worker, enrollment: 2, key: new_key().keyid(), control, authority: 1, label: "mbp".into() };
    let reg = Register {
        v: 1,
        minor_min: 0,
        minor_max: 0,
        control,
        principal: who.principal(),
        boot: BootId(cs::new_id()),
        capabilities: None,
        pools: vec![],
        inventory: super::tests::inventory(1, None, "3f1c2b7a-5d4e-4c3b-9a8f-7e6d5c4b3a21"),
        cursors: wire::Cursors { commands_acked: 0, written: vec![] },
        config_report: None,
    };
    let w = register(shared, &who, reg).unwrap_or_else(|e| panic!("{:?}", e.api));
    (who, w)
}

async fn send_as(shared: &Shared, who: &Authed, w: &Welcome, events: Vec<WireEvent>) -> ExchangeResponse {
    let req = ExchangeRequest {
        header: w.header.clone(),
        ack_commands: 0,
        events,
        inventory: None,
        wait_ms: 0,
        rpc_replies: vec![],
        config_report: None,
        capabilities: None,
        provider_health: None,
    };
    let (_, _, _, bytes) = exchange(shared, who, req).await.unwrap_or_else(|e| panic!("{:?}", e.api));
    serde_json::from_slice(&bytes).unwrap()
}

/// T07: the wire fixtures' S-61/r1 runs on mbp; mbp rotates
/// its key; its attempt stream goes on under the new enrollment (the same
/// cursor), and the attempt's `Ended`, signed by the new key and naming
/// enrollment 2, is admitted (A19). The old enrollment's session is over.
#[tokio::test]
async fn after_a_rotation_the_attempt_stream_goes_on_and_a_new_key_receipt_is_admitted() {
    let shared = studio();
    super::fixtures::to_running(&shared).await;
    super::fixtures::set_committed(&shared, 12);
    let f = fixture("wire/lost-ack.json");
    let e13 = super::fixtures::event(&f["given"]["event_13"]);
    let (who, w) = rotate_and_register(&shared);
    assert_eq!(super::fixtures::attempt(&shared).phase, AttemptPhase::Running, "its phase kept");
    assert_eq!(super::fixtures::attempt(&shared).enrollment, Some(2));
    // The same Ended, signed by the new key at enrollment 2.
    let body: wire::EventBody = serde_json::from_str(&e13.bytes).unwrap();
    let wire::EventBody::Ended { receipt } = body else { panic!("event 13 is an Ended") };
    let env: crate::record::Envelope = serde_json::from_str(&receipt).unwrap();
    let mut r: crate::execution::receipt::Receipt = serde_json::from_slice(&env.payload_bytes().unwrap()).unwrap();
    assert_eq!(r.enrollment, 1);
    r.enrollment = 2;
    let signed = crate::worker::signer::ReceiptSigner::new(new_key()).sign(&r);
    let bytes = serde_json::to_string(&wire::EventBody::Ended { receipt: signed }).unwrap();
    let ended = WireEvent { digest: Digest::of(bytes.as_bytes()), bytes, ..e13 };
    let reply = send_as(&shared, &who, &w, vec![ended]).await;
    assert!(reply.acks.iter().any(|a| a.seq == 13), "its stream went on: {:?}", reply.acks);
    let a = super::fixtures::attempt(&shared);
    assert_eq!((a.phase, a.outcome), (AttemptPhase::Ended, Some(crate::execution::codes::Outcome::Exited)), "A19 on the new key's receipt");
    // The old enrollment's session: refused.
    let old = super::fixtures::who();
    let req = ExchangeRequest {
        header: serde_json::from_value(fixture("wire/exchange.json")["exchanges"][0]["request"]["header"].clone()).unwrap(),
        ack_commands: 0,
        events: vec![],
        inventory: None,
        wait_ms: 0,
        rpc_replies: vec![],
        config_report: None,
        capabilities: None,
        provider_health: None,
    };
    assert!(exchange(&shared, &old, req).await.is_err(), "an old session's exchange is refused");
    // A request the old key signs at the old enrollment: 401, never taken.
    let c = Caller { key: laptop_key(), worker: worker_id(), enrollment: 1, control: ControlId::parse(CONTROL).unwrap(), skew_ms: 0 };
    let body = exchange_body(&w.header, 0, vec![], 0);
    let (status, _, _) = send(&shared, c.request("POST", "/worker/v1/exchange", &body)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "the old key's input is refused");
}

/// T07 and receipts by enrollment: an `Ended` the old key signed before the
/// rotation (naming enrollment 1), sent after it on the new enrollment's
/// session, is admitted: the receipt verifies by its own enrollment's key.
/// `admit::verified_receipt`'s check by enrollment (`admit::receipt_key`).
#[tokio::test]
async fn after_a_rotation_an_old_key_receipt_is_admitted() {
    let shared = studio();
    super::fixtures::to_running(&shared).await;
    super::fixtures::set_committed(&shared, 12);
    let f = fixture("wire/lost-ack.json");
    let e13 = super::fixtures::event(&f["given"]["event_13"]);
    let (who, w) = rotate_and_register(&shared);
    let reply = send_as(&shared, &who, &w, vec![e13]).await;
    assert!(reply.acks.iter().any(|a| a.seq == 13), "{:?}", reply.acks);
    let a = super::fixtures::attempt(&shared);
    assert_eq!((a.phase, a.outcome), (AttemptPhase::Ended, Some(crate::execution::codes::Outcome::Exited)));
}

/// A quarantined worker (a cloned key) may rotate, and stays
/// quarantined through the rotation and its new enrollment's Register:
/// rotation is never a clone's remedy. Its attempts are inspected.
#[tokio::test]
async fn a_quarantined_worker_stays_quarantined_through_a_rotation() {
    let shared = studio();
    super::fixtures::to_running(&shared).await;
    shared.lock().store.write(|tx| Ok(tx.conn().execute("UPDATE exec_workers SET state = 'quarantined' WHERE worker_id = ?1", [WORKER])?)).unwrap();
    let state = || q::<String>(&shared, "SELECT state FROM exec_workers");
    let _ = rotate_and_register(&shared);
    assert_eq!(state(), "quarantined");
    assert_eq!(q::<i64>(&shared, "SELECT enrollment FROM exec_workers"), 2);
    let inspect: i64 = q(&shared, "SELECT COUNT(*) FROM exec_outbox WHERE state = 'pending' AND json_extract(body, '$.body.type') = 'inspect'");
    assert!(inspect >= 1, "its live attempt is inspected");
}

/// Revoking a worker marks its unused rotation invite dead
/// (`used_by: revoked`), so its code can't rotate anything.
#[tokio::test]
async fn a_revoke_marks_its_rotation_invite_dead() {
    let shared = studio();
    let i = enroll::invite(&shared, serde_json::from_value(json!({ "label": "mbp", "rotate": true })).unwrap()).unwrap();
    let cmd: enroll::WorkerCommand = serde_json::from_value(json!({ "command_id": cs::new_id(), "action": "revoke", "expected_enrollment": 1, "reason": "lost" })).unwrap();
    enroll::command(&shared, WORKER, &cmd).unwrap();
    let (used_at, used_by): (Option<String>, Option<String>) =
        shared.lock().store.conn().query_row("SELECT used_at, used_by FROM exec_invites WHERE invite_id = ?1", [i.invite.hex()], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert!(used_at.is_some());
    assert_eq!(used_by.as_deref(), Some("revoked"));
}

/// An exchange counts its pending commands from the list it
/// read, and reads the stopped streams (a scan of the worker's events) at
/// most every `STOPPED_EVERY` on the hub's clock, not on every reply.
#[tokio::test]
async fn the_stopped_streams_are_read_at_most_every_ten_seconds() {
    let clock = Arc::new(FakeClock::at("2026-12-13T10:00:00.000Z"));
    let shared = hub_on(clock.clone());
    let c = Caller::new(&shared, "mbp", laptop_key());
    let w = register_http(&shared, &c, BootId(cs::new_id()), "host-mbp").await;
    let links = shared.lock().workers.clone();
    shared
        .lock()
        .store
        .write(|tx| {
            tx.conn().execute(
                "INSERT INTO exec_events (principal, stream, seq, event_id, digest, bytes, disposition, reason, received_at)
                 VALUES (?1, 'attempt:x.1!conflict', 3, ?2, 'sha256:00', '{}', 'conflict', 'stream_conflict', '2026-12-13T10:00:00.000Z')",
                params![cs::worker_principal(c.worker), cs::new_id().hex()],
            )?;
            Ok(())
        })
        .unwrap();
    let exchange_now = || send(&shared, c.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, vec![], 0)));
    let (status, _, _) = exchange_now().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(links.link(c.worker).unwrap().streams_stopped, 0, "not read again yet");
    clock.advance(STOPPED_EVERY.as_millis() as u64);
    exchange_now().await;
    assert_eq!(links.link(c.worker).unwrap().streams_stopped, 1, "read again after ten seconds");
}

/// `activation.delivery_gate` is a minor-0 feature advertised by
/// the control plane so minor-0 sandbox workers can negotiate it.
#[test]
fn delivery_gate_is_minor_0_and_advertised() {
    assert!(FEATURES.contains(&"activation.delivery_gate"), "worker_api::FEATURES must include activation.delivery_gate");
    assert_eq!(wire::feature_minor("activation.delivery_gate"), 0, "activation.delivery_gate is minor 0");
}
