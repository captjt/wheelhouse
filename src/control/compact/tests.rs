//! Compaction's tests (docs/fleet-v2.md §29.2's M3-D row): `m3/compaction.json`
//! replayed through the store and admission; the feed's prefix, its
//! newest 100,000 (here, a few) and its floor; a held attempt kept whole;
//! a stopped stream's marker kept; an archived enrollment dropped whole;
//! batches; and T08's property: shuffled, duplicated and omitted events,
//! with compaction between them, never acknowledged across a hole.

use rusqlite::Connection;
use serde_json::{Value, json};

use super::*;
use crate::clock::FakeClock;
use crate::control::admit::tests as at;
use crate::control::admit::{self, Batch, Disposition, stream_key};
use crate::control::store as cs;
use crate::execution::codes::ReasonCode;
use crate::execution::ids::{AttemptRef, CommandId, Digest, EventId, Id128, OfferId, RunId, WorkerId};
use crate::execution::state::AttemptPhase;
use crate::execution::transition::AttemptKind;
use crate::execution::wire::{EventBody, Lane, Principal, Stream, StreamCursor, WireEvent};

const DAY: u64 = 24 * 3600 * 1000;

fn keep() -> Keep {
    Keep { changes_ms: 7 * DAY, events_keep_ms: 7 * DAY, events_drop_ms: 30 * DAY }
}

fn fixture() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/execution/v1/m3/compaction.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// A stream's rows as the fixture shows them.
fn events_of(c: &Connection, principal: &str, stream: &str) -> Vec<Value> {
    let mut st =
        c.prepare("SELECT principal, stream, seq, event_id, digest, bytes, disposition, reason FROM exec_events WHERE principal = ?1 AND stream = ?2 ORDER BY seq").unwrap();
    st.query_map(params![principal, stream], |r| {
        Ok(json!({
            "principal": r.get::<_, String>(0)?, "stream": r.get::<_, String>(1)?, "seq": r.get::<_, i64>(2)?, "event_id": r.get::<_, String>(3)?,
            "digest": r.get::<_, String>(4)?, "bytes": r.get::<_, String>(5)?, "disposition": r.get::<_, String>(6)?, "reason": r.get::<_, Option<String>>(7)?,
        }))
    })
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

fn cursors_of(c: &Connection, principal: &str, stream: &str) -> Value {
    let (committed, floor): (i64, i64) =
        c.query_row("SELECT committed, floor FROM exec_cursors WHERE principal = ?1 AND stream = ?2", params![principal, stream], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    json!([{ "principal": principal, "stream": stream, "committed": committed, "floor": floor }])
}

fn host(c: &Connection, w: WorkerId, label: &str) {
    c.execute(
        "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, created_at, updated_at)
         VALUES (?1, 'host', ?2, ?3, 1, 'active', '{\"revision\":1,\"roles\":[\"agent\"],\"max_slots\":2,\"trust\":\"owner\"}', ?4, ?4)",
        params![w.hex(), label, format!("ed25519:{}", w.hex().repeat(2)), "2026-11-01T00:00:00.000Z"],
    )
    .unwrap();
}

/// A run with one attempt on `w`, Ended at `ended_at`.
fn ended(c: &Connection, run: RunId, w: WorkerId, ended_at: &str) -> AttemptRef {
    let spec = at::spec_a();
    let bytes = crate::execution::digest::canonical(&spec);
    let digest = crate::execution::digest::spec_digest(&spec);
    cs::insert_run(
        c,
        &cs::NewRun {
            run_id: run,
            docket: "D-7",
            spec: &spec,
            spec_bytes: &bytes,
            spec_digest: &digest,
            policy: "{}",
            principal: "owner",
            origin: "api",
            made_docket: false,
            parent_run: None,
            at: "2026-11-01T00:00:00.000Z",
            project: None,
            origin_worker: None,
        },
    )
    .unwrap();
    cs::insert_attempt(
        c,
        &cs::NewAttempt {
            run_id: run,
            n: 1,
            worker_id: w,
            kind: AttemptKind::Remote,
            phase: AttemptPhase::Running,
            offer_id: Some(OfferId(cs::new_id())),
            workspace_key: Some(&format!("folder:{w}:/Users/you/git/api")),
            placement: None,
            at: "2026-11-01T00:00:00.000Z",
        },
    )
    .unwrap();
    c.execute("UPDATE exec_attempts SET phase = 'ended', outcome = 'completed', ended_at = ?2 WHERE run_id = ?1", params![run.hex(), ended_at]).unwrap();
    c.execute("UPDATE exec_runs SET status = 'ended', outcome = 'completed' WHERE run_id = ?1", [run.hex()]).unwrap();
    AttemptRef { run, n: 1 }
}

/// A row in `exec_events`, its cursor moved to it.
fn stored(c: &Connection, principal: &str, stream: &str, seq: i64, bytes: &str, received_at: &str) {
    c.execute(
        "INSERT INTO exec_events (principal, stream, seq, event_id, digest, bytes, disposition, received_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'admitted', ?7)",
        params![principal, stream, seq, cs::new_id().hex(), Digest::of(bytes.as_bytes()).as_str(), bytes, received_at],
    )
    .unwrap();
    if !stream.ends_with("!conflict") {
        c.execute(
            "INSERT INTO exec_cursors (principal, stream, committed) VALUES (?1, ?2, ?3) ON CONFLICT (principal, stream) DO UPDATE SET committed = MAX(committed, ?3)",
            params![principal, stream, seq],
        )
        .unwrap();
    }
}

/// What a worker's transport answers for a stream (`worker_api`): the
/// batch's ack, or, past a hole, the cursor before what it needs.
fn acked(b: &Batch, stream: &Stream) -> Option<u64> {
    let ack = b.acks.iter().filter(|a| &a.stream == stream).map(|a| a.seq).max();
    ack.or_else(|| b.need.iter().find(|n| &n.stream == stream && n.from_seq > 1).map(|n| n.from_seq - 1))
}

// ---- m3/compaction.json -------------------------------------------------------------------

/// `m3/compaction.json`, replayed (§21.6): at 7 days the attempt's events
/// lose their bytes and keep the rest; a resend with the same digest is a
/// duplicate, answered with the same cursor; at 30 days the rows go and
/// the stream's floor is its committed cursor; a resend at or below it is
/// acknowledged, and nothing is stored or admitted.
#[test]
fn m3_compaction_json_replays_through_the_store_and_admission() {
    let f = fixture();
    let g = &f["given"];
    let mut core = crate::hub::test_core();
    let w = WorkerId::parse(f["before"]["exec_events"][0]["principal"].as_str().unwrap().trim_start_matches("worker:")).unwrap();
    let run = RunId::parse(g["attempt"]["run"].as_str().unwrap()).unwrap();
    let principal = cs::worker_principal(w);
    let (me, stream) = {
        let c = core.store.conn();
        host(c, w, "mbp");
        let me = ended(c, run, w, g["attempt"]["ended_at"].as_str().unwrap());
        let stream = stream_key(&Stream::Attempt { attempt: me });
        for e in f["before"]["exec_events"].as_array().unwrap() {
            c.execute(
                "INSERT INTO exec_events (principal, stream, seq, event_id, digest, bytes, disposition, reason, received_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    e["principal"].as_str(),
                    e["stream"].as_str(),
                    e["seq"].as_i64(),
                    e["event_id"].as_str(),
                    e["digest"].as_str(),
                    e["bytes"].as_str(),
                    e["disposition"].as_str(),
                    e["reason"].as_str(),
                    "2026-12-05T08:59:00.000Z"
                ],
            )
            .unwrap();
        }
        c.execute("INSERT INTO exec_cursors (principal, stream, committed) VALUES (?1, ?2, 3)", params![principal, stream]).unwrap();
        assert_eq!(events_of(c, &principal, &stream), *f["before"]["exec_events"].as_array().unwrap());
        assert_eq!(cursors_of(c, &principal, &stream), f["before"]["exec_cursors"]);
        (me, stream)
    };

    // events_keep: tombstones.
    let now = g["now"].as_str().unwrap();
    let e = core.store.write(|tx| events_batch(tx.conn(), now, &keep(), BATCH)).unwrap();
    assert_eq!(e, Events { tombstoned: 3, dropped: 0 });
    assert_eq!(events_of(core.store.conn(), &principal, &stream), *f["after_keep"]["exec_events"].as_array().unwrap());
    assert_eq!(cursors_of(core.store.conn(), &principal, &stream), f["after_keep"]["exec_cursors"]);
    assert_eq!(core.store.write(|tx| events_batch(tx.conn(), now, &keep(), BATCH)).unwrap(), Events::default(), "done once");

    // A resend of a tombstone with its digest: a duplicate, the same cursor.
    let p = Principal::Worker { worker: w, enrollment: 1 };
    let resend = |v: &Value| -> WireEvent {
        let seq = v["event"]["seq"].as_u64().unwrap();
        let had = &f["before"]["exec_events"][seq as usize - 1];
        WireEvent {
            stream: serde_json::from_value(v["event"]["stream"].clone()).unwrap(),
            seq,
            event: EventId::parse(had["event_id"].as_str().unwrap()).unwrap(),
            lane: Lane::Run,
            digest: serde_json::from_value(v["event"]["digest"].clone()).unwrap(),
            bytes: v["event"]["bytes"].as_str().unwrap().to_string(),
        }
    };
    let same = &f["resend_same_digest"];
    let b = admit::batch(&mut core, &p, &[resend(same)]).unwrap();
    assert_eq!(b.taken.iter().map(|t| t.disposition).collect::<Vec<_>>(), [Disposition::Duplicate]);
    assert_eq!(b.acks, [serde_json::from_value::<StreamCursor>(same["ack"].clone()).unwrap()]);
    assert_eq!(events_of(core.store.conn(), &principal, &stream), *f["after_keep"]["exec_events"].as_array().unwrap(), "nothing new stored: its stored disposition stands");

    // events_drop: the rows go, the floor is the committed cursor.
    let later = f["after_drop"]["at"].as_str().unwrap();
    let e = core.store.write(|tx| events_batch(tx.conn(), later, &keep(), BATCH)).unwrap();
    assert_eq!(e, Events { tombstoned: 0, dropped: 3 });
    assert_eq!(events_of(core.store.conn(), &principal, &stream), *f["after_drop"]["exec_events"].as_array().unwrap());
    assert_eq!(cursors_of(core.store.conn(), &principal, &stream), f["after_drop"]["exec_cursors"]);
    assert!((1..=3).all(|s| below_floor(core.store.conn(), &principal, &stream, s).unwrap()));
    assert!(!below_floor(core.store.conn(), &principal, &stream, 4).unwrap());
    assert!(!below_floor(core.store.conn(), &principal, "attempt:nope.1", 1).unwrap());

    // A resend below the floor: acknowledged, admitted nowhere, nothing stored.
    let below = &f["resend_below_floor"];
    let ev = resend(below);
    let b = admit::batch(&mut core, &p, std::slice::from_ref(&ev)).unwrap();
    let want: StreamCursor = serde_json::from_value(below["ack"].clone()).unwrap();
    assert_eq!(acked(&b, &ev.stream), Some(want.seq));
    assert!(b.taken.iter().all(|t| t.disposition != Disposition::Admitted), "{:?}", b.taken);
    assert!(events_of(core.store.conn(), &principal, &stream).is_empty(), "nothing stored");
    assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Ended);
    assert_eq!(below["reason"], "below_floor");
    assert_eq!(serde_json::to_value(ReasonCode::BelowFloor).unwrap(), below["reason"]);
}

// ---- the feed ---------------------------------------------------------------------------------

fn change_rows(c: &Connection, ats: &[&str]) {
    c.execute("DELETE FROM exec_changes", []).unwrap();
    for at in ats {
        c.execute("INSERT INTO exec_changes (subject, revision, op, at) VALUES ('pool:mac', 1, 'upsert', ?1)", [at]).unwrap();
    }
}

fn seqs(c: &Connection) -> Vec<i64> {
    let mut st = c.prepare("SELECT seq FROM exec_changes ORDER BY seq").unwrap();
    st.query_map([], |r| r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
}

/// §21.5: only a prefix by `seq` goes, so the floor says exactly what's
/// gone: an old row after a young one waits for it. The newest
/// `keep_newest` always stay. The floor is the lowest kept seq − 1, and
/// never goes back.
#[test]
fn the_feed_drops_an_old_prefix_and_keeps_its_newest() {
    let s = crate::store::Store::in_memory().unwrap();
    let c = s.conn();
    let (old, young, now) = ("2026-12-01T00:00:00.000Z", "2026-12-13T00:00:00.000Z", "2026-12-13T12:00:00.000Z");
    change_rows(c, &[old, old, old, old, young, old, old, young, young, young]);
    let first = seqs(c)[0];
    assert_eq!(changes_floor(c).unwrap(), 0);
    assert!(changes_batch(c, now, 7 * DAY, 0, BATCH).is_err(), "it never empties the feed (review r1, N1)");
    assert_eq!(seqs(c).len(), 10);
    assert_eq!(changes_batch(c, now, 7 * DAY, 1, BATCH).unwrap(), 4);
    assert_eq!(seqs(c).len(), 6);
    assert_eq!(changes_floor(c).unwrap(), (first + 3) as u64, "the lowest kept − 1");
    assert_eq!(changes_batch(c, now, 7 * DAY, 1, BATCH).unwrap(), 0, "the young row holds the old ones after it");

    // All old: the newest 3 stay, the rest go 2 at a time.
    change_rows(c, &[old; 10]);
    let all = seqs(c);
    let mut floors = Vec::new();
    while changes_batch(c, now, 7 * DAY, 3, 2).unwrap() > 0 {
        floors.push(changes_floor(c).unwrap());
    }
    assert_eq!(seqs(c), all[7..]);
    assert_eq!(floors, [all[1], all[3], all[5], all[6]].map(|s| s as u64));
    // Fewer rows than it keeps: nothing.
    assert_eq!(changes_batch(c, now, 0, 100_000, BATCH).unwrap(), 0);
    // The floor never goes back, even if the meta key was lowered.
    c.execute("INSERT OR REPLACE INTO meta (k, v) VALUES (?1, '1')", [META_CHANGES_FLOOR]).unwrap();
    assert_eq!(changes_batch(c, now, 0, 1, BATCH).unwrap(), 2);
    assert_eq!(changes_floor(c).unwrap(), all[8] as u64);
}

/// A pass through the hub: batch by batch under the lock, on the hub's
/// clock, the feed then the event store.
#[tokio::test]
async fn a_pass_compacts_the_feed_and_the_event_store_on_the_hubs_clock() {
    let mut core = crate::hub::test_core();
    core.clock = std::sync::Arc::new(FakeClock::at("2027-01-05T10:00:00.000Z"));
    let w = WorkerId(Id128::from_bytes([7; 16]));
    {
        let c = core.store.conn();
        host(c, w, "mini");
        change_rows(c, &["2026-12-01T00:00:00.000Z"; 6]);
        for seq in 1..=4 {
            stored(c, &cs::worker_principal(w), "principal", seq, "{\"type\":\"drained\",\"active\":[]}", "2026-12-01T00:00:00.000Z");
        }
    }
    let shared = crate::hub::Shared::new(core);
    // The newest 100,000 stay: six rows, none deleted.
    let p = pass(&shared, &keep()).await.unwrap();
    assert_eq!(p, Pass { changes: 0, tombstoned: 0, dropped: 4 });
    assert_eq!(stream_floor(shared.lock().store.conn(), &cs::worker_principal(w), "principal").unwrap(), 4);
    assert_eq!(pass(&shared, &keep()).await.unwrap(), Pass::default(), "nothing left");
}

// ---- the event store ----------------------------------------------------------------------

/// V8: a held attempt's events stay whole until it's released.
#[test]
fn a_held_attempt_keeps_its_events_until_released() {
    let s = crate::store::Store::in_memory().unwrap();
    let c = s.conn();
    let w = WorkerId(Id128::from_bytes([3; 16]));
    host(c, w, "mbp");
    let me = ended(c, RunId(Id128::from_bytes([4; 16])), w, "2026-11-01T00:00:00.000Z");
    c.execute("UPDATE exec_attempts SET outcome = 'lost', held = 1 WHERE run_id = ?1", [me.run.hex()]).unwrap();
    let (p, st) = (cs::worker_principal(w), stream_key(&Stream::Attempt { attempt: me }));
    stored(c, &p, &st, 1, "{\"type\":\"finishing\"}", "2026-11-01T00:00:00.000Z");
    let now = "2026-12-13T00:00:00.000Z";
    assert_eq!(events_batch(c, now, &keep(), BATCH).unwrap(), Events::default(), "held: kept whole");
    c.execute("UPDATE exec_attempts SET held = 0 WHERE run_id = ?1", [me.run.hex()]).unwrap();
    assert_eq!(events_batch(c, now, &keep(), BATCH).unwrap(), Events { tombstoned: 0, dropped: 1 }, "released: past both cuts");
}

/// A live stream a conflict stopped keeps its marker, as a tombstone; a
/// live principal stream loses only what was acked long enough ago; an
/// archived enrollment's (V14c) goes whole, its marker with it.
#[test]
fn markers_stay_and_an_archived_enrollment_goes_whole() {
    let s = crate::store::Store::in_memory().unwrap();
    let c = s.conn();
    let w = WorkerId(Id128::from_bytes([5; 16]));
    host(c, w, "mbp");
    let me = ended(c, RunId(Id128::from_bytes([6; 16])), w, "2026-11-01T00:00:00.000Z");
    let (live, archived, st) = (cs::worker_principal(w), format!("{}#1", cs::worker_principal(w)), stream_key(&Stream::Attempt { attempt: me }));
    let (old, recent, now) = ("2026-11-01T00:00:00.000Z", "2026-12-12T00:00:00.000Z", "2026-12-13T00:00:00.000Z");
    let body = "{\"type\":\"finishing\"}";
    stored(c, &live, &st, 1, body, old);
    stored(c, &live, &st, 2, body, old);
    stored(c, &live, &format!("{st}!conflict"), 2, body, old);
    for seq in 1..=3 {
        stored(c, &live, "principal", seq, body, old);
    }
    stored(c, &live, "principal", 4, body, recent);
    stored(c, &live, "principal!conflict", 4, body, old);
    stored(c, &archived, "principal", 1, body, old);
    stored(c, &archived, "principal", 2, body, old);
    stored(c, &archived, "principal!conflict", 2, body, old);

    let e = events_batch(c, now, &keep(), BATCH).unwrap();
    assert_eq!(e, Events { tombstoned: 2, dropped: 8 });
    let left: Vec<(String, String, i64, String)> = {
        let mut q = c.prepare("SELECT principal, stream, seq, bytes FROM exec_events ORDER BY principal, stream, seq").unwrap();
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap().collect::<rusqlite::Result<_>>().unwrap()
    };
    assert_eq!(
        left,
        [
            (live.clone(), format!("{st}!conflict"), 2, String::new()),
            (live.clone(), "principal".into(), 4, body.to_string()),
            (live.clone(), "principal!conflict".into(), 4, String::new()),
        ]
    );
    assert_eq!((stream_floor(c, &live, &st).unwrap(), stream_floor(c, &live, "principal").unwrap(), stream_floor(c, &archived, "principal").unwrap()), (2, 3, 2));
}

/// At most `batch` rows each, oldest first, the floor following.
#[test]
fn a_batch_holds_to_its_size() {
    let s = crate::store::Store::in_memory().unwrap();
    let c = s.conn();
    let p = "worker:0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b";
    for seq in 1..=12 {
        stored(c, p, "principal", seq, "{}", "2026-11-01T00:00:00.000Z");
    }
    let mut floors = Vec::new();
    loop {
        let e = events_batch(c, "2026-12-13T00:00:00.000Z", &keep(), 5).unwrap();
        if e == Events::default() {
            break;
        }
        assert!(e.dropped <= 5);
        floors.push(stream_floor(c, p, "principal").unwrap());
    }
    assert_eq!(floors, [5, 10, 12]);
}

// ---- T08 ------------------------------------------------------------------------------------

/// xorshift64: a test's own seeded randomness.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

fn principal_event(seq: u64) -> WireEvent {
    let body = EventBody::CommandRejected { command: CommandId(cs::new_id()), reason: ReasonCode::Other, detail: format!("event {seq}") };
    let bytes = serde_json::to_string(&body).unwrap();
    WireEvent { stream: Stream::Principal, seq, event: EventId(cs::new_id()), lane: Lane::Control, digest: Digest::of(bytes.as_bytes()), bytes }
}

/// T08 (§10.5, §21.6, §29.2's M3-D row): a worker's principal stream sent
/// shuffled, duplicated and with events left out, its acks sometimes
/// lost, an old backup's resends mixed in, and compaction tombstoning and
/// dropping what was acked between rounds: nothing is ever acknowledged
/// across a hole, no event is admitted twice, a resend at or below the
/// floor admits nothing, and every event is admitted in the end.
#[test]
fn t08_shuffled_duplicated_or_omitted_events_never_ack_across_a_hole_or_a_floor() {
    for seed in 1..=6u64 {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ seed.wrapping_mul(0x2545_f491_4f6c_dd1d));
        let mut core = at::core();
        let p = at::principal();
        let tag = p.tag();
        let mut made: Vec<WireEvent> = Vec::new();
        let mut journal: std::collections::BTreeMap<u64, WireEvent> = Default::default();
        let mut admitted: std::collections::BTreeMap<u64, u32> = Default::default();
        let mut acked_to = 0u64;
        let mut drained = 0;
        for round in 0..400 {
            let draining = round >= 300;
            if draining && journal.is_empty() {
                drained += 1;
                break;
            }
            if !draining {
                for _ in 0..rng.below(4) {
                    let e = principal_event(made.len() as u64 + 1);
                    made.push(e.clone());
                    journal.insert(e.seq, e);
                }
            }
            // What it sends: its unacked events, shuffled, some left out
            // and some twice; now and then an old backup's.
            let mut send: Vec<WireEvent> = journal.values().filter(|_| draining || !rng.chance(30)).cloned().collect();
            for i in (1..send.len()).rev() {
                send.swap(i, rng.below(i as u64 + 1) as usize);
            }
            if !draining && !send.is_empty() && rng.chance(20) {
                send.push(send[rng.below(send.len() as u64) as usize].clone());
            }
            if !draining && acked_to > 0 && rng.chance(20) {
                for _ in 0..=rng.below(3) {
                    send.push(made[rng.below(acked_to) as usize].clone());
                }
            }
            if send.is_empty() {
                continue;
            }
            let floor = stream_floor(core.store.conn(), &tag, "principal").unwrap();
            // As the transport does: each stream in order, one per seq.
            send.sort_by_key(|e| e.seq);
            send.dedup_by_key(|e| e.seq);
            let b = admit::batch(&mut core, &p, &send).unwrap();
            for t in &b.taken {
                if t.disposition == Disposition::Admitted {
                    *admitted.entry(t.seq).or_default() += 1;
                    assert!(t.seq > floor, "seed {seed}: #{} at or below the floor {floor} was admitted", t.seq);
                }
            }
            if let Some(ack) = acked(&b, &Stream::Principal) {
                assert!(ack >= acked_to, "seed {seed}: the ack went back");
                assert!((1..=ack).all(|s| admitted.get(&s) == Some(&1)), "seed {seed} round {round}: acked {ack} across a hole: {admitted:?}");
                acked_to = ack;
                // An ack lost now and then: nothing trimmed.
                if draining || !rng.chance(20) {
                    journal.retain(|s, _| *s > ack);
                }
            }
            assert!(admitted.values().all(|n| *n == 1), "seed {seed}: an event admitted twice");
            // Compaction between rounds: a week on (tombstones) or a month (dropped).
            if !draining && rng.chance(25) {
                let days = if rng.chance(50) { 8 } else { 31 };
                let now = crate::time::from_unix_ms((time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64 + (days * DAY) as i64).unwrap();
                core.store.write(|tx| events_batch(tx.conn(), &now, &keep(), BATCH)).unwrap();
            }
        }
        assert_eq!(drained, 1, "seed {seed}: the worker's journal drains");
        assert_eq!(acked_to, made.len() as u64, "seed {seed}");
        assert_eq!(admitted.len(), made.len(), "seed {seed}: every event admitted once");
        assert!(stream_floor(core.store.conn(), &tag, "principal").unwrap() > 0, "seed {seed}: compaction dropped some");
    }
}

// ---- review r1 ----------------------------------------------------------------------------

/// N4 (review r1): `exec_attempts_ended` is made at every open, after
/// `migrate_m3` (which may rebuild `exec_attempts` without it), and
/// finding Ended attempts reads it. It's partial: a query of another phase
/// never reads it (a full one took the attention list's query off
/// `exec_attempts_active`, which `control::api`'s E4 test caught).
#[test]
fn compaction_has_its_index_after_every_open() {
    let s = crate::store::Store::in_memory().unwrap();
    let c = s.conn();
    let has =
        |c: &Connection| -> bool { c.query_row("SELECT EXISTS (SELECT 1 FROM pragma_index_list('exec_attempts') WHERE name = 'exec_attempts_ended')", [], |r| r.get(0)).unwrap() };
    assert!(has(c));
    c.execute_batch("DROP INDEX exec_attempts_ended").unwrap();
    migrate(c).unwrap();
    assert!(has(c), "made again");
    let doc = include_str!("../../../docs/fleet-v2.md");
    assert!(doc.contains("CREATE INDEX IF NOT EXISTS exec_attempts_ended ON exec_attempts(ended_at) WHERE phase = 'ended';"), "§21.6 names it as `migrate` makes it");
    let plan: Vec<String> = {
        let mut st = c.prepare("EXPLAIN QUERY PLAN SELECT run_id FROM exec_attempts a WHERE a.phase = 'ended' AND a.ended_at < '2026-12-01' AND a.held = 0").unwrap();
        st.query_map([], |r| r.get::<_, String>(3)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
    };
    assert!(plan.iter().any(|p| p.contains("exec_attempts_ended")), "{plan:?}");
    let other: Vec<String> = {
        let mut st = c.prepare("EXPLAIN QUERY PLAN SELECT run_id FROM exec_attempts WHERE phase = 'quarantined'").unwrap();
        st.query_map([], |r| r.get::<_, String>(3)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
    };
    assert!(!other.iter().any(|p| p.contains("exec_attempts_ended")), "{other:?}");
}

/// N4 (review r1): a batch holds to 2 MiB of event bytes as well as its
/// rows, whether it tombstones or drops; a batch's first row always goes,
/// however large; a pass goes on until a batch finds nothing.
#[tokio::test]
async fn a_batch_holds_to_its_bytes_too() {
    let mib = "x".repeat(1 << 20);
    let s = crate::store::Store::in_memory().unwrap();
    let c = s.conn();
    let now = "2026-12-13T00:00:00.000Z";
    // Acked 10 days ago: past events_keep, short of events_drop.
    let p = "worker:0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c";
    for seq in 1..=3 {
        stored(c, p, "principal", seq, &mib, "2026-12-03T00:00:00.000Z");
    }
    let mut got = Vec::new();
    loop {
        let e = events_batch(c, now, &keep(), BATCH).unwrap();
        if e == Events::default() {
            break;
        }
        got.push(e.tombstoned);
    }
    assert_eq!(got, [2, 1], "1 MiB + 1 MiB, then the third");
    // Acked 40 days ago: dropped, two then one, the floor following.
    let q = "worker:0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d";
    for seq in 1..=3 {
        stored(c, q, "principal", seq, &mib, "2026-11-01T00:00:00.000Z");
    }
    let mut floors = Vec::new();
    loop {
        let e = events_batch(c, now, &keep(), BATCH).unwrap();
        if e == Events::default() {
            break;
        }
        floors.push((e.dropped, stream_floor(c, q, "principal").unwrap()));
    }
    assert_eq!(floors, [(2, 2), (1, 3)]);
    // One event larger than the whole budget still goes.
    let r = "worker:0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e";
    stored(c, r, "principal", 1, &"y".repeat(3 << 20), "2026-12-03T00:00:00.000Z");
    assert_eq!(events_batch(c, now, &keep(), BATCH).unwrap(), Events { tombstoned: 1, dropped: 0 });

    // Through a pass: every batch, until one finds nothing.
    let mut core = crate::hub::test_core();
    core.clock = std::sync::Arc::new(FakeClock::at(now));
    for seq in 1..=5 {
        stored(core.store.conn(), p, "principal", seq, &mib, "2026-12-03T00:00:00.000Z");
    }
    let shared = crate::hub::Shared::new(core);
    assert_eq!(pass(&shared, &keep()).await.unwrap(), Pass { changes: 0, tombstoned: 5, dropped: 0 });
}

/// N5 (review r1): every resend found at or below a floor is counted, for
/// compaction's hourly line and `wh doctor`; one above it isn't.
#[test]
fn a_resend_below_the_floor_is_counted() {
    let s = crate::store::Store::in_memory().unwrap();
    let c = s.conn();
    let p = "worker:0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f";
    for seq in 1..=3 {
        stored(c, p, "principal", seq, "{}", "2026-11-01T00:00:00.000Z");
    }
    events_batch(c, "2026-12-13T00:00:00.000Z", &keep(), BATCH).unwrap();
    // Other tests may count at the same time: this checks only that its own two were.
    let before = below_floor_seen();
    assert!(below_floor(c, p, "principal", 2).unwrap());
    assert!(below_floor(c, p, "principal", 3).unwrap());
    assert!(below_floor_seen() >= before + 2);
    assert!(!below_floor(c, p, "principal", 4).unwrap());
    assert!(!below_floor(c, "worker:nobody", "principal", 1).unwrap());

    assert_eq!(summary(&Pass::default(), 0), None, "a quiet hour says nothing");
    assert_eq!(
        summary(&Pass::default(), 2).as_deref(),
        Some("compaction: 0 change rows, 0 events kept as their digests, 0 events dropped; 2 resends at or below a floor acknowledged")
    );
    assert!(summary(&Pass { changes: 0, tombstoned: 3, dropped: 0 }, 0).unwrap().contains("3 events kept as their digests"));
}
