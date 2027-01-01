//! Round 2's regression test on the fixtures' control plane: fails at
//! `4aa3b86`.

use super::*;
use crate::execution::ids::EventId;
use crate::execution::wire::EventBody;

/// A remote `Started` naming an activation
/// the control plane never issued is a contradiction (A26), never a start:
/// the attempt is quarantined, with no claim.
#[tokio::test]
async fn r2_proto_s3_a_started_never_issued_is_a_conflict_not_a_start() {
    let shared = studio();
    let x = fixture("wire/exchange.json");
    s61(&shared, &x);
    for (i, ex) in x["exchanges"].as_array().unwrap().iter().enumerate().take(3) {
        replay(&shared, ex, MADE[i], true).await;
    }
    let ex3: ExchangeRequest = serde_json::from_value(x["exchanges"][3]["request"].clone()).unwrap();
    let bound = ex3.events[0].clone();
    let EventBody::Bound { binding } = serde_json::from_str(&bound.bytes).unwrap() else { panic!("Bound") };
    let body = EventBody::Started { activation: crate::execution::ids::ActivationId(cs::new_id()), binding: binding.binding, generation: binding.generation };
    let bytes = serde_json::to_string(&body).unwrap();
    let started = WireEvent { stream: bound.stream.clone(), seq: 4, event: EventId(cs::new_id()), lane: Lane::Control, digest: Digest::of(bytes.as_bytes()), bytes };
    let req = ExchangeRequest {
        header: ex3.header.clone(),
        ack_commands: ex3.ack_commands,
        events: vec![bound, started],
        inventory: None,
        wait_ms: 0,
        rpc_replies: vec![],
        config_report: None,
        capabilities: None,
        provider_health: None,
    };
    exchange(&shared, &who(), req).await.unwrap();
    let a = attempt(&shared);
    assert_eq!((a.phase, a.reason), (AttemptPhase::Quarantined, Some(ReasonCode::StreamConflict)));
    let claims = crate::control::admit::tests::entries(&shared.lock(), "S-61").iter().filter(|e| e.kind == "claim").count();
    assert_eq!(claims, 0, "never a start");
}
