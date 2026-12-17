//! The `wire/` contract fixtures (docs/fleet-v2.md §14.1), replayed through
//! this control plane byte for byte, signatures included.
//!
//! Each fixture's control plane is rebuilt from what the fixture fixes:
//! the Studio's control key (32 bytes of 7), the laptop's worker key
//! (bytes 32 to 63), the control ID, the worker, its session, connection
//! and boot, the run on S-61 with its policy. The IDs the control plane
//! makes on its way (the run, the offer, each command, the binding, its
//! correlation, the activation, the session) are fed to it in the order it
//! asks for them (`store::NEXT_IDS`, `NEXT_SESSION`). Then the fixture's
//! requests go through the real `register` and `exchange`, and what comes
//! back must be the fixture's exact bytes and signatures.

use super::tests::{fixture, laptop_key};
use super::*;
use crate::control::accept::{self, Submission};
use crate::execution::ids::{Id128, RequestId, RunId};
use crate::record::keys::Key;
use serde_json::Value;

fn id(s: &str) -> Id128 {
    Id128::parse(s).unwrap()
}

pub(super) fn feed(ids: &[&str]) {
    cs::NEXT_IDS.with(|q| {
        let mut q = q.borrow_mut();
        q.clear();
        q.extend(ids.iter().map(|s| id(s)));
    });
}

fn fed_left() -> usize {
    cs::NEXT_IDS.with(|q| q.borrow().len())
}

pub(super) const CONTROL: &str = "c9f0f895fb98ab9159f51fd0297e236d";
pub(super) const WORKER: &str = "a3c5e7f9b1d3f5a7c9e1b3d5f7a9c1e3";
pub(super) const SESSION: &str = "5e55a1b2c3d4e5f6a7b8c9d0e1f2a3b4";
const BOOT: &str = "4a6c8e0b2d4f6a8c0e2b4d6f8a0c2e4b";
const RUN: &str = "3d5f7a9c1e2b4d6f8a0c2e4b6d8f0a1c";

pub(super) fn control_key() -> Key {
    Key::from_seed(crate::hub::CONTROL_KEY, &[7u8; 32]).unwrap()
}

/// The Studio, as the fixtures have it: control ID, its key, S- dockets
/// numbered from 61, and mbp enrolled (enrollment 1) with the fixture's
/// grant, in session 5e55… on connection 3 with boot 4a6c….
pub(super) fn studio() -> Shared {
    let store = crate::store::Store::in_memory().unwrap();
    let s = crate::fleet::Settings { node: Some("studio".into()), prefix: Some("S".into()), serve: Vec::new(), answer: Vec::new(), phone_origin: None };
    let fleet = crate::fleet::resolve(&s, &store.fleet_recorded().unwrap()).unwrap();
    let mut keys = crate::record::Keyring::in_memory();
    keys.insert(control_key());
    let core = crate::hub::Core::new_as(store, keys, "you", fleet).unwrap();
    let shared = Shared::new(core);
    {
        let core = shared.lock();
        let c = core.store.conn();
        c.execute("INSERT OR REPLACE INTO meta (k, v) VALUES (?1, ?2)", params![cs::META_CONTROL, CONTROL]).unwrap();
        c.execute("INSERT OR REPLACE INTO meta (k, v) VALUES ('docket_n', '60')", []).unwrap();
        let grant = fixture("wire/register-welcome.json")["welcome"]["grant"].to_string();
        let at = crate::time::now_ms();
        c.execute(
            "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, boot_id, connection, session_id, created_at, updated_at)
             VALUES (?1, 'host', 'mbp', ?2, 1, 'active', ?3, ?4, 3, ?5, ?6, ?6)",
            params![WORKER, laptop_key().keyid(), grant, BOOT, SESSION, at],
        )
        .unwrap();
        c.execute("INSERT INTO exec_runtimes (runtime, instance, worker_id, seen_at) VALUES ('rex', '3f1c2b7a-5d4e-4c3b-9a8f-7e6d5c4b3a21', ?1, ?2)", params![WORKER, at]).unwrap();
        // The nine commands it acknowledged before (§10.5: cmd_seq is never reused).
        for n in 1..=9u64 {
            let cmd = WireCommand {
                cmd_seq: n,
                command: crate::execution::ids::CommandId(Id128::from_bytes([n as u8; 16])),
                lane: Lane::Control,
                attempt: None,
                expected_revision: None,
                body: Command::Undrain,
            };
            c.execute(
                "INSERT INTO exec_outbox (principal, cmd_seq, command_id, lane, body, state, created_at) VALUES (?1, ?2, ?3, 'control', ?4, 'acked', ?5)",
                params![cs::worker_principal(WorkerId::parse(WORKER).unwrap()), n as i64, cmd.command.hex(), serde_json::to_string(&cmd).unwrap(), at],
            )
            .unwrap();
        }
    }
    // Its session, registered with this boot of the control plane.
    let links = shared.lock().workers.clone();
    let w = WorkerId::parse(WORKER).unwrap();
    links.new_session_peer(PeerKey::Worker(w), &cs::worker_principal(w), SessionId(id(SESSION)));
    shared
}

pub(super) fn who() -> Authed {
    Authed {
        kind: AuthedKind::Host,
        worker: WorkerId::parse(WORKER).unwrap(),
        enrollment: 1,
        key: laptop_key().keyid(),
        control: ControlId::parse(CONTROL).unwrap(),
        authority: 1,
        label: "mbp".into(),
    }
}

/// S-61/r1, as exchange.json's run: vector A pinned to mbp, its Launch the
/// fixture's (its token, and the run's, binding's and socket's variables).
fn s61(shared: &Shared, x: &Value) {
    let launch: wire::Launch =
        serde_json::from_value(serde_json::from_str::<Value>(x["exchanges"][3]["response_bytes"].as_str().unwrap()).unwrap()["commands"][0]["body"]["body"]["launch"].clone())
            .unwrap();
    let mut spec = crate::control::admit::tests::spec_a();
    spec.placement = crate::execution::spec::Placement::Pin { worker: WorkerId::parse(WORKER).unwrap(), requires: Default::default() };
    let sub = Submission {
        principal: "owner".into(),
        request_id: RequestId::parse("d799ea38df6c4621924c0e6580551bf0").unwrap(),
        spec,
        supersede: None,
        origin: "api".into(),
        policy: cs::Policy { session_label: "wheelhouse".into(), label: None, shown: Some("~/git/api".into()), launch: Some(launch), rest: Default::default() },
    };
    feed(&[RUN]);
    let acc = accept::submit_in(&mut shared.lock(), &sub).unwrap();
    assert_eq!(acc.run.hex(), RUN);
    assert_eq!(acc.docket, "S-61");
    let r = cs::run(shared.lock().store.conn(), acc.run).unwrap().unwrap();
    assert_eq!(r.spec_digest.as_str(), x["given"]["spec_digest"].as_str().unwrap(), "the fixture's spec digest");
    // A1: the offer, then its command.
    feed(&["0ffe12a4c6e8f0a2b4c6d8e0f2a4b6c8", "c0000000000000000000000000000010"]);
    crate::control::dispatch::place(&mut shared.lock(), acc.run).unwrap();
    assert_eq!(fed_left(), 0);
}

/// One exchange of the fixture through `exchange`, with the IDs the control
/// plane makes on its way: its exact reply bytes and signature. With
/// `check`, they must be the fixture's; without, they're returned (the
/// writer's).
async fn replay(shared: &Shared, x: &Value, ids: &[&str], check: bool) -> (String, String) {
    let req: ExchangeRequest = serde_json::from_value(x["request"].clone()).unwrap();
    feed(ids);
    let (key, control, session, bytes) = exchange(shared, &who(), req).await.unwrap();
    assert_eq!(fed_left(), 0, "the control plane asked for fewer IDs than the fixture makes");
    let sig = enroll::sign_lines(&key, &wire::exchange_reply_lines(control, session, &bytes));
    let got = String::from_utf8(bytes).unwrap();
    if check {
        assert_eq!(got, x["response_bytes"].as_str().unwrap(), "the reply's exact bytes");
        assert_eq!(sig, x["headers"]["x-wh-control-sig"].as_str().unwrap(), "its x-wh-control-sig");
    }
    (got, sig)
}

/// The IDs the control plane makes in each of exchange.json's exchanges, in
/// the order it asks for them.
const MADE: [&[&str]; 5] = [
    &[],
    &["c0000000000000000000000000000011"],
    &["4b6d8f0a2c4e6a8b0d2f4a6c8e0b2d4f", "6e8a0c2e4b6d8f0a1c3e5a7b9d1f3a5c", "c0000000000000000000000000000012"],
    &["8a0c2e4b6d8f0a2c4e6b8d0f2a4c6e8b", "c0000000000000000000000000000013"],
    &[],
];

/// The flow exchange.json pins, through to Running: Offer → Reserved →
/// Prepare → Prepared → Bind → Bound and Registered → Activate → Started.
/// Each reply and signature, as made.
async fn to_running_as(shared: &Shared, check: bool) -> Vec<(String, String)> {
    let x = fixture("wire/exchange.json");
    s61(shared, &x);
    let mut out = Vec::new();
    for (i, ex) in x["exchanges"].as_array().unwrap().iter().enumerate() {
        out.push(replay(shared, ex, MADE[i], check).await);
    }
    out
}

pub(super) async fn to_running(shared: &Shared) {
    to_running_as(shared, true).await;
}

/// The writer (by hand: `cargo test write_the_wire_fixtures -- --ignored`):
/// exchange.json's replies and their signatures as this control plane makes
/// them from the fixture's requests, fixed keys and IDs; everything else in
/// the file is kept. The lead reviews any change as a change to the contract.
#[tokio::test]
#[ignore]
async fn write_the_wire_fixtures() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/execution/v1/wire");
    let write = |name: &str, f: &Value| std::fs::write(dir.join(name), serde_json::to_string_pretty(f).unwrap() + "\n").unwrap();
    // exchange.json: every reply and its signature.
    let shared = studio();
    let made = to_running_as(&shared, false).await;
    let mut f = fixture("wire/exchange.json");
    for (i, (bytes, sig)) in made.into_iter().enumerate() {
        f["exchanges"][i]["response_bytes"] = Value::String(bytes);
        f["exchanges"][i]["headers"]["x-wh-control-sig"] = Value::String(sig);
    }
    write("exchange.json", &f);
    // register-welcome.json: the reply's signature over its bytes (V14a).
    let shared = studio();
    to_running(&shared).await;
    shared.lock().store.conn().execute("UPDATE exec_workers SET connection = 2, boot_id = ?2 WHERE worker_id = ?1", params![WORKER, cs::new_id().hex()]).unwrap();
    let mut f = fixture("wire/register-welcome.json");
    let (_, sig) = reconnect(&shared, &f);
    f["headers"] = json!({ "x-wh-control-sig": sig });
    write("register-welcome.json", &f);
    // lost-ack.json: the conflict's reply acknowledges the place as stored.
    let shared = studio();
    to_running(&shared).await;
    set_committed(&shared, 12);
    let mut f = fixture("wire/lost-ack.json");
    let e13 = event(&f["given"]["event_13"]);
    send(&shared, vec![e13]).await;
    let r = send(&shared, vec![event(&f["branches"][1]["send"][0])]).await;
    f["branches"][1]["reply_acks"] = serde_json::to_value(&r.acks).unwrap();
    write("lost-ack.json", &f);
}

pub(super) fn attempt(shared: &Shared) -> cs::AttemptRow {
    cs::attempt(shared.lock().store.conn(), AttemptRef { run: RunId::parse(RUN).unwrap(), n: 1 }).unwrap().unwrap()
}

/// `wire/exchange.json`: every reply, byte for byte and signed, and the
/// attempt's revisions as the fixture says (1 at A1 … 6 Started), Running.
#[tokio::test]
async fn exchange_json_replays_byte_for_byte() {
    let shared = studio();
    to_running(&shared).await;
    let a = attempt(&shared);
    assert_eq!((a.phase, a.revision), (AttemptPhase::Running, 6));
    let r = cs::run(shared.lock().store.conn(), a.run_id).unwrap().unwrap();
    assert_eq!(r.status, crate::execution::state::RunStatus::Running);
}

/// `wire/register-welcome.json`: the laptop reconnects with a new boot and
/// its live attempt; the Welcome is the fixture's, signature included:
/// the new session and connection 3, `continue`, the acks through 5.
#[tokio::test]
async fn register_welcome_json_replays_byte_for_byte() {
    let shared = studio();
    to_running(&shared).await;
    let f = fixture("wire/register-welcome.json");
    {
        let core = shared.lock();
        // Before the lid closed: connection 2, its old boot, commands through 13 acked.
        core.store
            .conn()
            .execute("UPDATE exec_workers SET connection = 2, boot_id = ?2, session_id = ?3 WHERE worker_id = ?1", params![WORKER, cs::new_id().hex(), cs::new_id().hex()])
            .unwrap();
    }
    let (w, sig) = reconnect(&shared, &f);
    assert_eq!(serde_json::to_value(&w).unwrap(), f["welcome"], "the Welcome, field for field");
    assert_eq!(w.signed_lines(), f["welcome_signed_lines"].as_str().unwrap());
    assert_eq!(sig, f["headers"]["x-wh-control-sig"].as_str().unwrap(), "the reply's x-wh-control-sig over its exact bytes (V14a)");
    let then = &f["then"];
    let (boot, connection, session): (String, i64, String) = shared
        .lock()
        .store
        .conn()
        .query_row("SELECT boot_id, connection, session_id FROM exec_workers WHERE worker_id = ?1", [WORKER], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap();
    assert_eq!((boot.as_str(), connection, session.as_str()), (then["exec_workers"]["boot_id"].as_str().unwrap(), 3, then["exec_workers"]["session_id"].as_str().unwrap()));
    let a = attempt(&shared);
    assert_eq!(a.phase, AttemptPhase::Running);
    let obs: String = shared.lock().store.conn().query_row("SELECT obs_quality FROM exec_attempts WHERE run_id = ?1", [RUN], |r| r.get(0)).unwrap();
    assert_eq!(obs, then["attempt"]["obs_quality"].as_str().unwrap());
}

/// register-welcome.json's Register through `register`: the Welcome, and
/// the signature its reply carries over its exact bytes (V14a).
fn reconnect(shared: &Shared, f: &Value) -> (Welcome, String) {
    let reg: Register = serde_json::from_value(f["register"].clone()).unwrap();
    NEXT_SESSION.with(|n| *n.borrow_mut() = Some(id(SESSION)));
    let w = register(shared, &who(), reg).unwrap();
    let bytes = serde_json::to_vec(&w).unwrap();
    let sig = enroll::sign_lines(&control_key(), &wire::register_reply_lines(w.header.control, w.header.session, &bytes));
    (w, sig)
}

/// A worker event as `lost-ack.json` writes it.
pub(super) fn event(v: &Value) -> WireEvent {
    serde_json::from_value(v.clone()).unwrap()
}

async fn send(shared: &Shared, events: Vec<WireEvent>) -> ExchangeResponse {
    let header: Header = serde_json::from_value(fixture("wire/exchange.json")["exchanges"][0]["request"]["header"].clone()).unwrap();
    let req = ExchangeRequest { header, ack_commands: 13, events, inventory: None, wait_ms: 0 };
    let (_, _, _, bytes) = exchange(shared, &who(), req).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn cursors(v: &Value) -> Vec<StreamCursor> {
    serde_json::from_value(v.clone()).unwrap()
}

pub(super) fn set_committed(shared: &Shared, seq: u64) {
    shared
        .lock()
        .store
        .conn()
        .execute("UPDATE exec_cursors SET committed = ?2 WHERE principal = ?1", params![cs::worker_principal(WorkerId::parse(WORKER).unwrap()), seq as i64])
        .unwrap();
}

pub(super) fn count(shared: &Shared, sql: &str) -> i64 {
    shared.lock().store.conn().query_row(sql, [], |r| r.get(0)).unwrap()
}

/// `wire/lost-ack.json`, its four branches through `exchange`, each from its
/// own control plane: 13 replayed after its reply was lost is a duplicate
/// (the same cursor, no second result); 13 with other bytes is a conflict
/// (not acknowledged, the attempt stays Ended); 13 before 12 is held, with
/// `need` from 12, never acknowledged past 11; 13 for an attempt a newer
/// one has replaced is `late`, and the newer one is unchanged.
#[tokio::test]
async fn lost_ack_json_replays_its_four_branches() {
    let f = fixture("wire/lost-ack.json");
    let e13 = event(&f["given"]["event_13"]);
    let branches = f["branches"].as_array().unwrap();
    let ended = |shared: &Shared| count(shared, "SELECT count(*) FROM exec_receipts WHERE disposition = 'admitted'");
    let entries = |shared: &Shared| crate::control::admit::tests::entries(&shared.lock(), "S-61").iter().filter(|e| e.kind == "observed" && e.data["event"] == "ended").count();

    // 1. Committed 13, the reply lost: the worker replays 13.
    let shared = studio();
    to_running(&shared).await;
    set_committed(&shared, 12);
    let first = send(&shared, vec![e13.clone()]).await;
    assert_eq!(first.acks, cursors(&branches[0]["reply_acks"]), "13 committed (this reply is the lost one)");
    assert_eq!(attempt(&shared).phase, AttemptPhase::Ended);
    let (results, notes) = (ended(&shared), entries(&shared));
    let r = send(&shared, vec![event(&branches[0]["send"][0])]).await;
    assert_eq!(r.acks, cursors(&branches[0]["reply_acks"]));
    assert_eq!((ended(&shared), entries(&shared)), (results, notes), "no second result or notification");
    assert_eq!(count(&shared, "SELECT count(*) FROM exec_events WHERE seq = 13"), 1, "stored once");

    // 2. 13 again with other bytes: a conflict; not acknowledged; Ended stays.
    let other = event(&branches[1]["send"][0]);
    assert_ne!(other.digest, e13.digest);
    let r = send(&shared, vec![other]).await;
    assert_eq!(r.acks, cursors(&branches[1]["reply_acks"]), "the place is acknowledged as stored: the worker trims it (M2-A r1)");
    let marker: (String, String) = shared
        .lock()
        .store
        .conn()
        .query_row("SELECT disposition, reason FROM exec_events WHERE stream LIKE '%!conflict' AND seq = 13", [], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap();
    assert_eq!(marker, ("conflict".to_string(), "stream_conflict".to_string()), "stored conflict (§10.5)");
    assert_eq!(attempt(&shared).phase, AttemptPhase::Ended);
    assert_eq!(ended(&shared), results);

    // 3. 12 never arrived: 13 is held, `need` from 12, the cursor stays 11.
    let shared = studio();
    to_running(&shared).await;
    set_committed(&shared, 11);
    let r = send(&shared, vec![event(&branches[2]["send"][0])]).await;
    assert_eq!(r.acks, cursors(&branches[2]["reply_acks"]));
    let need: Vec<wire::Need> = serde_json::from_value(branches[2]["need"].clone()).unwrap();
    assert_eq!(r.need.iter().map(|n| (n.stream.clone(), n.from_seq)).collect::<Vec<_>>(), need.iter().map(|n| (n.stream.clone(), n.from_seq)).collect::<Vec<_>>());
    assert_eq!(shared.lock().workers.held_count(&cs::worker_principal(WorkerId::parse(WORKER).unwrap())), 1, "13 held");
    assert_eq!(attempt(&shared).phase, AttemptPhase::Running);

    // 4. Attempt 2 has won: 13 for attempt 1 is `late`; attempt 2 is unchanged.
    let shared = studio();
    to_running(&shared).await;
    set_committed(&shared, 12);
    {
        let core = shared.lock();
        let c = core.store.conn();
        let at = crate::time::now_ms();
        // Attempt 1 ended (superseded, A28); attempt 2 runs now.
        c.execute("UPDATE exec_attempts SET phase = 'ended', outcome = 'superseded', ended_at = ?2 WHERE run_id = ?1 AND n = 1", params![RUN, at]).unwrap();
        c.execute("UPDATE exec_bindings SET state = 'released' WHERE run_id = ?1", [RUN]).unwrap();
        c.execute(
            "INSERT INTO exec_attempts (run_id, n, worker_id, enrollment, phase, revision, activation, kind, offer_id, workspace_key, created_at, updated_at)
             VALUES (?1, 2, ?2, 1, 'running', 4, 'required', 'remote', ?3, 'folder:x:/elsewhere', ?4, ?4)",
            params![RUN, WORKER, cs::new_id().hex(), at],
        )
        .unwrap();
        c.execute("UPDATE exec_runs SET current_n = 2 WHERE run_id = ?1", [RUN]).unwrap();
    }
    let before = cs::attempt(shared.lock().store.conn(), AttemptRef { run: RunId::parse(RUN).unwrap(), n: 2 }).unwrap().unwrap();
    send(&shared, vec![event(&branches[3]["send"][0])]).await;
    let disp: String = shared.lock().store.conn().query_row("SELECT disposition FROM exec_events WHERE seq = 13", [], |r| r.get(0)).unwrap();
    assert_eq!(disp, branches[3]["disposition"].as_str().unwrap());
    let after = cs::attempt(shared.lock().store.conn(), AttemptRef { run: RunId::parse(RUN).unwrap(), n: 2 }).unwrap().unwrap();
    assert_eq!((after.phase, after.revision), (before.phase, before.revision), "attempt 2 unchanged");
}

#[cfg(test)]
mod r2;
