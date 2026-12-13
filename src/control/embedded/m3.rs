//! M3-E on the embedded link (docs/fleet-v2.md §19.2, §19.4): its grant,
//! and the embedded worker's rekey raising its enrollment.

use super::tests::{link, register};
use super::*;
use crate::control::admit::tests::{core, worker};
use crate::execution::wire::ExchangeRequest;
use serde_json::json;

fn exchange(w: &Welcome, wait_ms: u32) -> ExchangeRequest {
    ExchangeRequest { header: w.header.clone(), ack_commands: 0, events: Vec::new(), inventory: None, wait_ms }
}

/// §19.2 on the embedded link: its Welcome carries the grant; a change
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
