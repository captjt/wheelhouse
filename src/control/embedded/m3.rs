//! M3 on the embedded link: its grant,
//! and the embedded worker's rekey raising its enrollment.

use super::tests::{link, register};
use super::*;
use crate::control::admit::tests::{core, worker};
use crate::execution::wire::ExchangeRequest;
use serde_json::json;

fn exchange(w: &Welcome, wait_ms: u32) -> ExchangeRequest {
    ExchangeRequest {
        header: w.header.clone(),
        ack_commands: 0,
        events: Vec::new(),
        inventory: None,
        wait_ms,
        rpc_replies: Vec::new(),
        config_report: None,
        capabilities: None,
        provider_health: None,
    }
}

/// Grants on the embedded link: its Welcome carries the grant; a change
/// answers a waiting exchange with the new one, every reply carries it
/// until the next Register, whose Welcome does instead.
#[tokio::test]
async fn the_embedded_link_carries_its_grant_as_a_remote_one_does() {
    let shared = Shared::new(core());
    let l = link(&shared);
    let w = l.register(register(&l, &[], Vec::new())).await.unwrap();
    assert_eq!(w.grant.as_ref().map(|g| g.revision), Some(1));
    let r = l.exchange(exchange(&w, 0)).await.unwrap();
    assert!(r.grant.is_none());
    let waiting = {
        let l = Embedded { shared: l.shared.clone(), control: l.control, worker: l.worker, outbox: l.outbox.clone(), w: None };
        let req = exchange(&w, 5_000);
        tokio::spawn(async move { l.exchange(req).await })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    let cmd: crate::control::enroll::WorkerCommand =
        serde_json::from_value(json!({ "command_id": cs::new_id(), "action": "grant", "expected_enrollment": 1, "grant": { "max_slots": 2 } })).unwrap();
    crate::control::enroll::command(&shared, &worker().hex(), &cmd).unwrap();
    let r = tokio::time::timeout(Duration::from_secs(2), waiting).await.expect("answered for the grant").unwrap().unwrap();
    assert_eq!(r.grant.as_ref().map(|g| (g.revision, g.max_slots)), Some((2, 2)));
    assert_eq!(l.exchange(exchange(&w, 0)).await.unwrap().grant.map(|g| g.revision), Some(2));
    let w2 = l.register(register(&l, &[], Vec::new())).await.unwrap();
    assert_eq!(w2.grant.as_ref().map(|g| g.revision), Some(2));
    assert!(l.exchange(exchange(&w2, 0)).await.unwrap().grant.is_none());
}

/// `m3/rotate.json`'s embedded rekey: `wh worker leave
/// --new-key` on the hub's own Mac raises the embedded worker's
/// enrollment, never changes its key in place: `exec_worker_keys` holds
/// both (the old one retired), every attempt not Ended moves to the new
/// enrollment, it's audited `rotate` (`rekey`), and the same key again
/// changes nothing. A key made while the hub was down is taken the same
/// way at `install`.
#[tokio::test]
async fn the_embedded_rekey_raises_its_enrollment() {
    let f: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/execution/v1/m3/rotate.json")).unwrap()).unwrap();
    let want = &f["embedded_rekey"];
    let old = crate::record::keys::Key::from_seed("worker", &(64u8..96).collect::<Vec<_>>()).unwrap();
    let new = crate::record::keys::Key::from_seed("worker", &(160u8..192).collect::<Vec<_>>()).unwrap();
    assert_eq!(old.keyid(), want["exec_workers"]["before"]["key"].as_str().unwrap());
    assert_eq!(new.keyid(), want["exec_workers"]["after"]["key"].as_str().unwrap());
    let mut core = crate::hub::test_core();
    let w = worker();
    cs::enroll_embedded(core.store.conn(), w, "studio", &old.keyid(), "2026-12-13T10:00:00.000Z").unwrap();
    let (_, live, _) = crate::control::admit::tests::running(&mut core, "0d1e2f3a4b5c6d7e8f9a0b1c2d3e4f5a", "block:71");
    let shared = Shared::new(core);
    let at = "2026-12-13T11:00:00.000Z";
    let moved = shared.lock().store.write(|tx| rekey(tx.conn(), w, &new.keyid(), at)).unwrap();
    assert!(moved);
    let c = shared.lock();
    let c = c.store.conn();
    let row = cs::worker(c, w).unwrap().unwrap();
    assert_eq!((row.key.as_deref(), row.enrollment), (Some(new.keyid().as_str()), 2));
    let mut st = c.prepare("SELECT enrollment, key, retired_at FROM exec_worker_keys WHERE worker_id = ?1 ORDER BY enrollment").unwrap();
    let keys: Vec<(i64, String, Option<String>)> = st.query_map([w.hex()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(|x| x.unwrap()).collect();
    for (got, want) in keys.iter().zip(want["exec_worker_keys"].as_array().unwrap()) {
        assert_eq!((got.0, got.1.as_str(), got.2.as_deref()), (want["enrollment"].as_i64().unwrap(), want["key"].as_str().unwrap(), want["retired_at"].as_str()));
    }
    assert_eq!(keys.len(), 2);
    let a = cs::attempt(c, live).unwrap().unwrap();
    assert_eq!((a.enrollment, a.first_enrollment), (Some(2), Some(1)), "every embedded attempt not Ended: 1 → 2");
    let audit: (String, String, String) =
        c.query_row("SELECT principal, subject, reason FROM exec_audit WHERE action = 'rotate'", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
    let wa = &want["exec_audit"][0];
    assert_eq!((audit.0.as_str(), audit.1.as_str(), audit.2.as_str()), (wa["principal"].as_str().unwrap(), cs::worker_principal(w).as_str(), wa["reason"].as_str().unwrap()));
    // The tracker's receipts name the enrollment it moved to.
    assert_eq!(crate::control::admit::receipt_key(c, w, live, 2).unwrap().as_deref(), Some(new.keyid().as_str()));
    assert_eq!(crate::control::admit::receipt_key(c, w, live, 1).unwrap().as_deref(), Some(old.keyid().as_str()));
    assert!(!rekey(c, w, &new.keyid(), at).unwrap(), "the same key again: nothing");
}
