//! Placement's routes: `m3/targets.json`, and the explanation at each stage.

use super::*;
use crate::scheduler::Fair;

/// `m3/targets.json`: where a new run on D-62 can go, read with
/// placement.json's snapshot after its pass. D-62's last run asked for
/// `auto`, so the picker starts there.
#[test]
fn targets_json_is_the_snapshot_after_the_pass() {
    let p = crate::scheduler::fixtures::load("placement.json");
    let snap = crate::scheduler::fixtures::snapshot(&p["given"]["snapshot"]);
    let demand = crate::scheduler::fixtures::demand(&p["given"]["demand"]);
    let plan = scheduler::plan(&snap, &demand, &Fair::default());
    let after = scheduler::after(&snap, &plan);
    let want = crate::scheduler::fixtures::load("targets.json");
    let d62 = demand.iter().find(|d| d.docket == "D-62").unwrap();
    let got = targets(&after, Some(&d62.spec.placement), false);
    assert_eq!(serde_json::to_value(&got).unwrap(), want["response"]["body"]);
    // No run on the docket yet: a folder's is this device, anything else auto.
    assert!(matches!(targets(&after, None, true).default, PlacementDefault::Worker { worker } if Some(worker) == after.embedded));
    assert!(matches!(targets(&after, None, false).default, PlacementDefault::Auto));
}
