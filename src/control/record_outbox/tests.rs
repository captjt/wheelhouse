use super::*;
use crate::control::admit::tests::{enroll, entries, running, worker_key};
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
    let (out, _) =
        core.commit(&[Who::Hub], |tx, s| release_as(tx, s, &d, "block:140", "pane closed", "done", TrackerEnd { why: ReasonCode::PaneClosed, receipts: Some(&signer) })).unwrap();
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
