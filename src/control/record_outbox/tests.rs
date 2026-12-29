use super::*;
use crate::control::admit::tests::{core as test_hub, entries};
use crate::control::store as cs;
use serde_json::json;

/// At boot, what waits for a docket written here goes on the record; a
/// docket owned by another prefix keeps its rows.
#[test]
fn at_boot_what_waits_for_a_writable_docket_goes_on_the_record() {
    let mut core = test_hub();
    let here = core.open(&Who::Owner, "Here", json!({})).unwrap();
    let other = "S-99";
    let run = crate::execution::ids::RunId(cs::new_id());
    for (d, event) in [(here.as_str(), "uncertain"), (other, "uncertain"), (here.as_str(), "reconciled")] {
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
    assert_eq!(waiting(core.store.conn()).unwrap().iter().map(|w| (w.0.clone(), w.1)).collect::<Vec<_>>(), [(other.to_string(), 1)]);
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

/// While entries wait for a docket, a new run entry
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
