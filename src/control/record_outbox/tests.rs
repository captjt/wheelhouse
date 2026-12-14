use super::*;
use crate::control::admit::tests::{core as test_hub, enroll, entries, running, worker_key};
use crate::control::agent_tx::tests::KeySigner;
use crate::control::agent_tx::{TrackerEnd, release_as};
use crate::control::store as cs;
use crate::execution::codes::ReasonCode;
use crate::execution::state::AttemptPhase;
use crate::hub::fleet_tests::{mbp_with_studio, pen_to_studio};
use serde_json::json;

fn scratch(name: &str) -> crate::hub::TestDir {
    let d = std::env::temp_dir().join(format!("wh-test-outbox-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    crate::hub::TestDir(d)
}

/// The studio passes `docket`'s pen back to mbp, as its next entry on the
/// chain, signed by its hub key: what mbp takes from it.
fn pen_back(core: &Core, docket: &str, studio: &crate::record::Key) -> crate::fleet::store::Wire {
    let head = core.store.state(docket).unwrap().unwrap();
    let mut e = crate::record::Entry::new(docket, "pen", "2026-12-12T21:50:00.000Z", crate::record::entry::Actor::new("hub", "hub@studio"));
    e.data = json!({ "to": "mbp", "request": { "by": "you", "on": "studio", "how": "give" } });
    let env = crate::record::Envelope::sign(&e.to_bytes(), studio).to_string_compact();
    let chain = crate::record::hex::encode(&crate::record::chain::next(&crate::record::chain::parse_chain(&head.head).unwrap(), &crate::record::chain::entry_id(env.as_bytes())));
    crate::fleet::store::Wire { journal: 1, docket: docket.into(), node: "studio".into(), seq: head.entries + 1, chain, envelope: env }
}

/// V2 (pen-away.json): a run's pane closes while its docket's pen is at
/// the studio. The tracker's release (A19t) commits its control rows; the
/// two entries it can't sign now wait in `exec_record_outbox`, in order,
/// and no status is queued. When the pen comes back, they go on the
/// record in that order, each with `queued_at`, before `agents::settle`
/// runs, which then finds the release and writes no second one.
#[tokio::test]
async fn a_run_that_ends_while_its_pen_is_away_goes_on_the_record_when_it_comes_back() {
    let dir = scratch("v2");
    let (mut core, studio) = mbp_with_studio(&dir);
    enroll(&mut core);
    let (acc, me, _) = running(&mut core, "8a0c2e4a6c8e0a2c4e6a8c0e2a4c6e8b", "block:140");
    let d = acc.docket.clone();
    pen_to_studio(&mut core, &d);
    let held = core.store.entries(&d).unwrap().len();
    let signer = KeySigner(worker_key());
    // The tracker let the pane go: its memory first (agents.rs), then the record's core.
    core.agents.by_block.remove("block:140");
    let (out, _) = core
        .commit(&[Who::Hub], |tx, s| {
            release_as(tx, s, &d, "block:140", "pane closed", "done", TrackerEnd { why: ReasonCode::PaneClosed, receipts: Some(&signer), no_receipt: false })
        })
        .unwrap();
    assert_eq!(out.ended, Some(me));
    assert!(out.written.iter().all(|w| matches!(w, Written::Queued(_))), "{:?}", out.written);
    let c = core.store.conn();
    let a = cs::attempt(c, me).unwrap().unwrap();
    assert_eq!((a.phase, a.end_reason), (AttemptPhase::Ended, Some(ReasonCode::PaneClosed)), "the control rows committed");
    let receipt = a.receipt.clone().unwrap();
    assert_eq!(core.store.entries(&d).unwrap().len(), held, "nothing on a record this Mac doesn't write");
    let q = queued(c, &d).unwrap();
    assert_eq!(q.iter().map(|x| (x.seq, x.kind.as_str())).collect::<Vec<_>>(), [(1, "release"), (2, "observed")]);
    assert_eq!(q[0].data, json!({ "reason": "pane closed", "block": "block:140", "run": acc.run.hex(), "attempt": 1 }));
    assert_eq!(q[1].data["event"], "ended");
    assert_eq!(q[1].blobs, [receipt.as_str().to_string()]);
    assert_eq!(waiting(c).unwrap(), [(d.clone(), 2, q[0].queued_at.clone())], "what wh doctor lists");
    // Drained by hand while it's still away: nothing moves.
    assert_eq!(drain(&mut core, &d).unwrap(), 0);
    assert_eq!(queued(core.store.conn(), &d).unwrap().len(), 2);

    // The pen comes back.
    let back = pen_back(&core, &d, &studio);
    let shared = crate::hub::Shared::new(core);
    crate::fleet::follow::take(&shared, "studio", vec![back]).await.unwrap();
    let mut core = shared.lock();
    assert!(core.writable(&d));
    assert!(queued(core.store.conn(), &d).unwrap().is_empty());
    let e = entries(&core, &d);
    let tail: Vec<(&str, &str)> = e[held..].iter().map(|x| (x.kind.as_str(), x.actor.id.as_str())).collect();
    assert_eq!(tail, [("pen", "hub@studio"), ("release", "hub@mbp"), ("observed", "hub@mbp")]);
    assert_eq!(e[held + 1].data["queued_at"].as_str(), Some(q[0].queued_at.as_str()));
    assert_eq!(e[held + 2].data["queued_at"].as_str(), Some(q[1].queued_at.as_str()));
    assert_eq!(e[held + 2].blobs, [receipt.as_str().to_string()]);
    assert_eq!(e.iter().filter(|x| x.kind == "release" && x.data["block"] == "block:140").count(), 1, "one release: settle found it");
    assert!(core.store.state(&d).unwrap().unwrap().agents_on().next().is_none());
    assert!(core.verify(&d).unwrap().ok);
}

/// Review m1-f r2, item 6: a quarantined attempt's pane, while its
/// docket's pen is at the studio, is marked lost (A28, its `release` and
/// `run ended` queued) and closes (the tracker's plain release, as A19t
/// has no row from Quarantined, refused while the pen is away), in either
/// order. When the pen comes back, the queue drains before
/// `agents::settle` runs, so settle finds the queued release on the record
/// and says no second one: one `release` per pane.
#[tokio::test]
async fn a_mark_lost_while_the_pen_is_away_and_its_return_release_the_pane_once() {
    use crate::control::admit::{End, apply};
    use crate::execution::codes::Outcome;
    use crate::execution::transition::{self as tr, Actor, Event};
    let dir = scratch("v2ml");
    let (mut core, studio) = mbp_with_studio(&dir);
    enroll(&mut core);
    let signer = KeySigner(worker_key());
    let mut cases = Vec::new();
    for (request, block, lost_first) in [("8a0c2e4a6c8e0a2c4e6a8c0e2a4c6e81", "block:151", true), ("8a0c2e4a6c8e0a2c4e6a8c0e2a4c6e82", "block:152", false)] {
        let (acc, me) = crate::control::api::tests::quarantined(&mut core, request, block);
        let d = acc.docket.clone();
        assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Quarantined);
        pen_to_studio(&mut core, &d);
        let mark_lost = |core: &mut Core| {
            core.commit(&[Who::Hub, Who::Owner], |tx, s| {
                let (r, a) = (cs::run(tx.conn(), acc.run)?.unwrap(), cs::attempt(tx.conn(), me)?.unwrap());
                let step = tr::step(&a.attempt(), &Event::MarkLost, Actor::Owner).unwrap();
                let fx = crate::control::admit::Effects {
                    end: Some(End::new(Outcome::Lost, ReasonCode::Lost)),
                    by: Some(s.owner().to_string()),
                    hold: true,
                    release: Some(json!({ "reason": "marked lost", "block": block })),
                    ..Default::default()
                };
                apply(tx, s, &r, &a, step, fx)
            })
            .unwrap();
        };
        // The tracker lets the pane go: its memory first, then a commit the
        // pen refuses (a plain release can't be queued; settle says it).
        let closes = |core: &mut Core| {
            core.agents.by_block.remove(block);
            let r = core.commit(&[Who::Hub], |tx, s| {
                release_as(tx, s, &d, block, "pane closed", "done", TrackerEnd { why: ReasonCode::PaneClosed, receipts: Some(&signer), no_receipt: false })
            });
            assert!(r.is_err(), "refused while the pen is away");
        };
        if lost_first {
            mark_lost(&mut core);
            closes(&mut core);
        } else {
            closes(&mut core);
            mark_lost(&mut core);
        }
        let q = queued(core.store.conn(), &d).unwrap();
        assert_eq!(q.iter().map(|x| x.kind.as_str()).collect::<Vec<_>>(), ["release", "observed"], "A28's, queued");
        assert!(core.store.state(&d).unwrap().unwrap().agents_on().any(|a| a.agent.block == block), "still on the record while the pen is away");
        cases.push((d, block));
    }
    // The pens come back.
    let backs: Vec<_> = cases.iter().map(|(d, _)| pen_back(&core, d, &studio)).collect();
    let shared = crate::hub::Shared::new(core);
    for back in backs {
        crate::fleet::follow::take(&shared, "studio", vec![back]).await.unwrap();
    }
    let mut core = shared.lock();
    for (d, block) in &cases {
        assert!(core.writable(d) && queued(core.store.conn(), d).unwrap().is_empty());
        let e = entries(&core, d);
        let releases: Vec<&Value> = e.iter().filter(|x| x.kind == "release" && x.data["block"] == *block).map(|x| &x.data).collect();
        assert_eq!(releases.len(), 1, "{d}: one release: {releases:?}");
        assert_eq!(releases[0]["reason"], "marked lost", "{d}: A28's, drained");
        assert_eq!(e.iter().filter(|x| x.kind == "observed" && x.data["event"] == "ended").count(), 1, "{d}");
        assert!(core.store.state(d).unwrap().unwrap().agents_on().next().is_none(), "{d}: off the docket");
        assert!(core.verify(d).unwrap().ok);
    }
}

/// §5.4 #6: at boot, what waits for a docket written here goes on the
/// record; a docket still away keeps its rows.
#[test]
fn at_boot_what_waits_for_a_writable_docket_goes_on_the_record() {
    let dir = scratch("boot");
    let (mut core, _) = mbp_with_studio(&dir);
    let here = core.open(&Who::Owner, "Here", json!({})).unwrap();
    let away = core.open(&Who::Owner, "Away", json!({})).unwrap();
    pen_to_studio(&mut core, &away);
    let run = crate::execution::ids::RunId(cs::new_id());
    for (d, event) in [(&here, "uncertain"), (&away, "uncertain"), (&here, "reconciled")] {
        queue(
            core.store.conn(),
            &RunEntry { docket: d, kind: "observed", body: None, data: json!({ "what": "run", "v": 1, "event": event, "run": run.hex() }), blobs: Vec::new(), run, n: Some(1) },
            "2026-12-12T21:40:05.010Z",
        )
        .unwrap();
    }
    assert_eq!(drain_at_boot(&mut core), 2);
    let ev: Vec<String> = entries(&core, &here).iter().filter(|e| e.kind == "observed").map(|e| e.data["event"].as_str().unwrap().to_string()).collect();
    assert_eq!(ev, ["uncertain", "reconciled"]);
    assert_eq!(waiting(core.store.conn()).unwrap().iter().map(|w| (w.0.clone(), w.1)).collect::<Vec<_>>(), [(away.clone(), 1)]);
}

fn ended(run: crate::execution::ids::RunId) -> RunEntry<'static> {
    RunEntry {
        docket: "",
        kind: "observed",
        body: None,
        data: json!({ "what": "run", "v": 1, "event": "ended", "run": run.hex(), "attempt": 1, "outcome": "exited", "reason": "pane_closed" }),
        blobs: Vec::new(),
        run,
        n: Some(1),
    }
}

/// B-4a (review round 1): while entries wait for a docket, a new run entry
/// for it waits behind them, whether or not its pen is here now: it never
/// overtakes them on the record.
#[test]
fn a_run_entry_never_overtakes_what_waits_for_its_docket() {
    let mut core = test_hub();
    let d = core.open(&Who::Owner, "Here", json!({})).unwrap();
    let run = crate::execution::ids::RunId(cs::new_id());
    queue(
        core.store.conn(),
        &RunEntry {
            docket: &d,
            kind: "release",
            body: None,
            data: json!({ "reason": "pane closed", "block": "block:1", "run": run.hex(), "attempt": 1 }),
            blobs: Vec::new(),
            run,
            n: Some(1),
        },
        "2026-12-12T21:40:05.010Z",
    )
    .unwrap();
    let n = core.store.entries(&d).unwrap().len();
    let (w, _) = core.commit(&[Who::Hub], |tx, s| write(tx, s, RunEntry { docket: &d, ..ended(run) })).unwrap();
    assert!(matches!(w, Written::Queued(2)), "{w:?}");
    assert_eq!(core.store.entries(&d).unwrap().len(), n);
    assert_eq!(drain(&mut core, &d).unwrap(), 2);
    let kinds: Vec<String> = entries(&core, &d)[n..].iter().map(|e| e.kind.clone()).collect();
    assert_eq!(kinds, ["release", "observed"]);
}

/// B-4a: a pen this hub takes back from a node the fleet log revoked (a
/// reclaim) drains what waited for it, as a peer's pen entry does.
#[test]
fn a_reclaimed_pen_drains_what_waits() {
    let dir = scratch("reclaim");
    let (mut core, _) = mbp_with_studio(&dir);
    let d = core.open(&Who::Owner, "Lent", json!({})).unwrap();
    pen_to_studio(&mut core, &d);
    let run = crate::execution::ids::RunId(cs::new_id());
    queue(core.store.conn(), &RunEntry { docket: &d, ..ended(run) }, "2026-12-12T21:40:05.010Z").unwrap();
    {
        let r = core.link.roster.as_mut().unwrap();
        let n = r.nodes.get_mut("studio").unwrap();
        n.revoked_at = Some("2026-12-12T22:00:00.000Z".into());
        n.revoked_seq = Some(9);
    }
    crate::fleet::pen::roster_moved(&mut core);
    assert!(core.writable(&d), "the pen came home");
    assert!(queued(core.store.conn(), &d).unwrap().is_empty(), "what waited is drained");
    let e = entries(&core, &d);
    let tail: Vec<(&str, &str)> = e[e.len() - 2..].iter().map(|x| (x.kind.as_str(), x.data["how"].as_str().or(x.data["event"].as_str()).unwrap_or_default())).collect();
    assert_eq!(tail[1], ("observed", "ended"));
    assert_eq!(e[e.len() - 2].kind, "pen");
}

/// B-4c: an entry queued for a pen that's away is kept, so it isn't
/// counted as a write this Mac skipped and didn't keep.
#[test]
fn a_queued_entry_isnt_counted_as_dropped() {
    let dir = scratch("count");
    let (mut core, _) = mbp_with_studio(&dir);
    let d = core.open(&Who::Owner, "Lent", json!({})).unwrap();
    pen_to_studio(&mut core, &d);
    let count = |core: &Core| core.store.conn().query_row("SELECT COUNT(*) FROM fleet_writes WHERE docket = ?1", [&d], |r| r.get::<_, i64>(0)).unwrap();
    let before = count(&core);
    let run = crate::execution::ids::RunId(cs::new_id());
    let (w, _) = core.commit(&[Who::Hub], |tx, s| write(tx, s, RunEntry { docket: &d, ..ended(run) })).unwrap();
    assert!(matches!(w, Written::Queued(_)));
    assert_eq!(count(&core), before, "kept, so not counted as skipped");
}

/// B-4b: when the drain on a pen's return fails, `agents::settle` doesn't
/// run for that docket: it would write a plain release for a pane whose
/// run's release still waits, and the next drain would write a second.
#[tokio::test]
async fn a_failed_drain_doesnt_settle_its_docket() {
    let dir = scratch("failed");
    let (mut core, studio) = mbp_with_studio(&dir);
    enroll(&mut core);
    let (acc, _, _) = running(&mut core, "9a0c2e4a6c8e0a2c4e6a8c0e2a4c6e8b", "block:150");
    let d = acc.docket.clone();
    pen_to_studio(&mut core, &d);
    core.agents.by_block.remove("block:150");
    core.commit(&[Who::Hub], |tx, s| release_as(tx, s, &d, "block:150", "pane closed", "done", TrackerEnd::new(ReasonCode::PaneClosed))).unwrap();
    core.store.conn().execute_batch("CREATE TRIGGER stuck BEFORE DELETE ON exec_record_outbox BEGIN SELECT RAISE(ABORT, 'disk full'); END").unwrap();
    let back = pen_back(&core, &d, &studio);
    let shared = crate::hub::Shared::new(core);
    crate::fleet::follow::take(&shared, "studio", vec![back]).await.unwrap();
    let mut core = shared.lock();
    let releases = |core: &Core| entries(core, &d).iter().filter(|x| x.kind == "release" && x.data["block"] == "block:150").count();
    assert_eq!(releases(&core), 0, "settle didn't write one while the run's release waits");
    assert_eq!(queued(core.store.conn(), &d).unwrap().len(), 2);
    core.store.conn().execute_batch("DROP TRIGGER stuck").unwrap();
    assert_eq!(drain(&mut core, &d).unwrap(), 2);
    assert_eq!(releases(&core), 1, "one release, the run's");
}

/// B-4a: why `serve` drains before `agents::load`. A pane whose run's
/// release waited for the pen is still on its docket until the drain: the
/// tracker, loaded first, would follow it again, and release it a second
/// time. Drained first, it isn't followed.
#[test]
fn the_boot_drain_goes_before_the_tracker_loads() {
    let boot = |drain_first: bool| {
        let mut core = test_hub();
        let d = core.open(&Who::Owner, "Agent", json!({ "protocol": "agent" })).unwrap();
        let agent = json!({ "app": "claude-code", "host": "local", "block": "block:7", "rex_session": "wheelhouse", "pane": d });
        core.append(&d, "claim", &Who::Hub, None, json!({ "source": "wheelhouse", "agent": agent })).unwrap();
        let run = crate::execution::ids::RunId(cs::new_id());
        let rel = RunEntry {
            docket: &d,
            kind: "release",
            body: None,
            data: json!({ "reason": "pane closed", "block": "block:7", "run": run.hex(), "attempt": 1 }),
            blobs: Vec::new(),
            run,
            n: Some(1),
        };
        queue(core.store.conn(), &rel, "2026-12-12T21:40:05.010Z").unwrap();
        if drain_first {
            drain_at_boot(&mut core);
            crate::agents::load(&mut core).unwrap();
        } else {
            crate::agents::load(&mut core).unwrap();
            drain_at_boot(&mut core);
        }
        core.agents.by_block.contains_key("block:7")
    };
    assert!(!boot(true), "drained first: the pane isn't followed");
    assert!(boot(false), "loaded first, the tracker follows a pane whose release was waiting");
}
