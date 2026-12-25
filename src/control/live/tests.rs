use super::*;

#[test]
fn a_remote_agents_message_key_names_its_binding_never_a_block() {
    let b = BindingId(cs::new_id());
    let key = message_key(b);
    assert!(key.starts_with("binding:"));
    assert_eq!(binding_of_key(&key), Some(b));
    assert_eq!(binding_of_key("block:91"), None, "a pane's block is no binding");
}

/// Set up a hub with a distinct remote host worker (`laptop`), a live remote
/// attempt (`running`), and a live binding (`block:77`).
pub(crate) fn remote_binding_fixture(req_id: &str) -> (crate::hub::Core, String, AttemptRef, WorkerId, BindingId) {
    let mut c = crate::control::admit::tests::core();
    let (acc, me, bind, _act) = crate::control::admit::tests::registered(&mut c, req_id, "block:77");
    let binding = bind.binding;
    let worker = WorkerId(cs::new_id());
    let now = crate::time::now_ms();
    c.store
        .conn()
        .execute(
            "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, created_at, updated_at)
             VALUES (?1, 'host', 'laptop', 'ed25519:remote-live-test', 1, 'active', '{}', ?2, ?2)",
            params![worker.hex(), now],
        )
        .unwrap();
    c.store
        .conn()
        .execute("UPDATE exec_attempts SET phase = 'running', kind = 'remote', worker_id = ?3 WHERE run_id = ?1 AND n = ?2", params![me.run.hex(), me.n, worker.hex()])
        .unwrap();
    c.store.conn().execute("UPDATE exec_bindings SET worker_id = ?2, state = 'live' WHERE binding_id = ?1", params![binding.hex(), worker.hex()]).unwrap();
    (c, acc.docket, me, worker, binding)
}

fn inv_with(rev: u64, binding: BindingId, state: Option<&str>, prompt: Option<PromptSeen>) -> Inventory {
    use crate::execution::wire::{CapacityNow, PaneSeen, RuntimeInventory};
    Inventory {
        revision: rev,
        base: None,
        runtimes: vec![RuntimeInventory {
            instance: "rex".into(),
            boot: "b1".into(),
            coverage: Coverage::Complete,
            panes: vec![PaneSeen {
                block: "block:77".into(),
                session: "wheelhouse".into(),
                label: "D-1".into(),
                binding: Some((binding, 1)),
                correlation: None,
                state: state.map(str::to_string),
                input: None,
                prompt,
            }],
            unmanaged: 0,
            unmanaged_panes: Vec::new(),
        }],
        reservations: Vec::new(),
        launches: Vec::new(),
        subagents: Vec::new(),
        capacity: CapacityNow { slots_free: 1, slots_total: 2, unmanaged_agents: 0, disk_free_mb: 1000, draining: false },
    }
}

pub(crate) fn valid_test_prompt(record: &str, updated_at: &str, words: &str) -> PromptSeen {
    let words_hash = crate::approve::prompt_sha256(words);
    PromptSeen {
        record: record.into(),
        updated_at: updated_at.into(),
        kind: "permission".into(),
        words: Some(words.into()),
        digest: crate::approve::prompt_digest(record, updated_at, Some(&words_hash)),
    }
}

#[test]
fn remote_inventory_emits_deduplicated_needs_events() {
    let (mut c, docket, _me, worker, binding) = remote_binding_fixture("b1000000000000000000000000000001");
    let mut rx = c.events.subscribe();
    let drain_needs = |rx: &mut tokio::sync::broadcast::Receiver<Value>| -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if ev["type"] == "needs" {
                out.push(ev);
            }
        }
        out
    };

    // 1. Prompt arrives -> emits one `needs` event with docket, binding, worker, what, updated_at.
    let p1 = valid_test_prompt("perm-1", "2026-12-24T12:00:00.000Z", "Bash: cargo test");
    crate::control::worker_api::apply_inventory_live(&mut c, worker, &inv_with(1, binding, Some("blocked"), Some(p1.clone())));
    let got = drain_needs(&mut rx);
    assert_eq!(got.len(), 1, "first prompt emits one needs event: {got:?}");
    assert_eq!(got[0]["docket"], docket);
    assert_eq!(got[0]["binding"], binding.hex());
    assert_eq!(got[0]["worker"], "laptop");
    assert_eq!(got[0]["what"], "blocked");
    assert_eq!(got[0]["updated_at"], "2026-12-24T12:00:00.000Z");

    // 2. Steady-state poll with identical prompt -> deduplicated (zero events).
    crate::control::worker_api::apply_inventory_live(&mut c, worker, &inv_with(2, binding, Some("blocked"), Some(p1)));
    assert!(drain_needs(&mut rx).is_empty(), "steady-state poll must not re-emit needs");

    // 3. New prompt arrives -> emits one new `needs` event.
    let p2 = valid_test_prompt("perm-2", "2026-12-24T12:00:05.000Z", "Bash: git status");
    crate::control::worker_api::apply_inventory_live(&mut c, worker, &inv_with(3, binding, Some("blocked"), Some(p2)));
    let got2 = drain_needs(&mut rx);
    assert_eq!(got2.len(), 1);
    assert_eq!(got2[0]["updated_at"], "2026-12-24T12:00:05.000Z");

    // 4. Clears to working, then enters error -> emits one `needs` with what="error", deduplicated on repeat.
    crate::control::worker_api::apply_inventory_live(&mut c, worker, &inv_with(4, binding, Some("working"), None));
    assert!(drain_needs(&mut rx).is_empty());
    crate::control::worker_api::apply_inventory_live(&mut c, worker, &inv_with(5, binding, Some("error"), None));
    let err_evs = drain_needs(&mut rx);
    assert_eq!(err_evs.len(), 1);
    assert_eq!(err_evs[0]["what"], "error");
    assert!(err_evs[0]["updated_at"].is_string());
    crate::control::worker_api::apply_inventory_live(&mut c, worker, &inv_with(6, binding, Some("error"), None));
    assert!(drain_needs(&mut rx).is_empty(), "repeated error poll must not spam needs");

    // 5. Binding disappears in a complete inventory -> clears prompt/state & last_needs, emits docket event,
    //    and re-appearing with a prompt re-notifies cleanly.
    let mut empty_inv = inv_with(7, binding, None, None);
    empty_inv.runtimes[0].panes.clear();
    crate::control::worker_api::apply_inventory_live(&mut c, worker, &empty_inv);
    let mut saw_docket_clear = false;
    while let Ok(ev) = rx.try_recv() {
        if ev["type"] == "docket" && ev["docket"] == docket {
            saw_docket_clear = true;
        }
    }
    assert!(saw_docket_clear, "complete inventory dropping a needing pane emits docket event");
    let p3 = valid_test_prompt("perm-3", "2026-12-24T12:00:10.000Z", "Bash: ls");
    crate::control::worker_api::apply_inventory_live(&mut c, worker, &inv_with(8, binding, Some("blocked"), Some(p3)));
    assert_eq!(drain_needs(&mut rx).len(), 1, "returning pane re-notifies cleanly after complete-inventory clear");
}

#[test]
fn remote_stop_hook_broadcasts_turn_and_preserves_artifact_links() {
    use crate::execution::ids::{Digest, EventId};
    use crate::execution::wire::{EventBody, Principal, Stream, WireEvent};

    let (mut c, docket, me, worker, binding) = remote_binding_fixture("b1000000000000000000000000000002");
    let mut rx = c.events.subscribe();
    let principal = Principal::Worker { worker, enrollment: 1 };
    let make_ev = |seq: u64, body: &EventBody| -> WireEvent {
        let bytes = serde_json::to_string(body).unwrap();
        WireEvent {
            event: EventId(cs::new_id()),
            stream: Stream::Attempt { attempt: me },
            seq,
            lane: crate::execution::wire::Lane::Run,
            digest: Digest::of(bytes.as_bytes()),
            bytes,
        }
    };

    // SessionStart binds `sess-remote` to the remote binding.
    let e1 = make_ev(1, &EventBody::Hook { event: "SessionStart".into(), session: Some("sess-remote".into()), data: json!({ "source": "startup" }) });
    // Stop with assistant message linking a Claude artifact.
    let msg = "Implemented the fix.\n\nSee https://claude.ai/artifact/demo-artifact-42 for the diagram.";
    let e2 = make_ev(2, &EventBody::Hook { event: "Stop".into(), session: Some("sess-remote".into()), data: json!({ "last_assistant_message": msg }) });
    let batch = crate::control::admit::batch(&mut c, &principal, &[e1, e2]).unwrap();
    assert_eq!(batch.taken.len(), 2);

    // 1. Verify `{"type": "turn", ...}` was broadcast.
    let mut turn_evs = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if ev["type"] == "turn" {
            turn_evs.push(ev);
        }
    }
    assert_eq!(turn_evs.len(), 1, "Stop hook must broadcast a turn event");
    assert_eq!(turn_evs[0]["docket"], docket);
    assert_eq!(turn_evs[0]["binding"], binding.hex());
    assert_eq!(turn_evs[0]["worker"], "laptop");
    assert_eq!(turn_evs[0]["app"], "claude-code");
    assert!(turn_evs[0]["text"].as_str().unwrap_or("").contains("Implemented the fix"));

    // 2. Verify Claude artifact link was preserved on the docket record.
    let arts = crate::artifacts::list(&c, &docket).unwrap();
    assert_eq!(arts.len(), 1, "Claude artifact link from remote turn should be preserved: {arts:?}");
    assert_eq!(arts[0]["url"], "https://claude.ai/artifact/demo-artifact-42");
    assert_eq!(arts[0]["source"], "turn");
    assert_eq!(arts[0]["group"], "Linked");

    // 3. A second turn mentioning the same URL does not duplicate the artifact entry.
    let e3 = make_ev(
        3,
        &EventBody::Hook {
            event: "Stop".into(),
            session: Some("sess-remote".into()),
            data: json!({ "last_assistant_message": "Still linking https://claude.ai/artifact/demo-artifact-42." }),
        },
    );
    crate::control::admit::batch(&mut c, &principal, &[e3]).unwrap();
    assert_eq!(crate::artifacts::list(&c, &docket).unwrap().len(), 1, "duplicate artifact URL is not re-attached");
}

#[test]
fn adopted_pane_codex_hooks_filter_subagents_and_preserve_view_subagents() {
    use crate::execution::ids::{BindingId, RunId, WorkerId};
    use crate::execution::wire::AttemptSubagents;
    use rusqlite::params;

    let mut c = crate::hub::test_core();
    let docket = c.open(&crate::hub::Who::Owner, "Adopted Codex", json!({})).unwrap();
    let worker = WorkerId(cs::new_id());
    let binding = BindingId(cs::new_id());
    let now = crate::time::now_ms();
    c.store
        .conn_for_tests()
        .execute(
            "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, obs_quality, created_at, updated_at)
             VALUES (?1, 'host', 'mbp', 'k1', 1, 'active', '{}', 'current', ?2, ?2)",
            params![worker.hex(), now],
        )
        .unwrap();
    c.store
        .conn_for_tests()
        .execute(
            "INSERT INTO exec_adopted_panes (worker_id, block, binding_id, generation, docket, app, cwd, label, created_at, ended_at)
             VALUES (?1, 'block:codex-1', ?2, 1, ?3, 'codex', '/Users/you/git/api', 'codex-pane', ?4, NULL)",
            params![worker.hex(), binding.hex(), docket, now],
        )
        .unwrap();

    // 1. adopted_agent populates label & began_at; project_pane preserves existing View.subagents.
    let a = super::adopted_agent(c.store.conn(), binding).unwrap().expect("adopted_agent");
    assert_eq!(a.label, "codex-pane");
    assert_eq!(a.began_at, now);
    c.live.note_admitted_subagents(&a, "codex", "th-1", Some("/Users/you/git/api"), &[json!({ "id": "sub-1", "state": "done" })]);
    let _ = c.live.project_pane(&a, Some("working".into()), None);
    let view = c.live.get(binding).unwrap();
    assert_eq!(view.app.as_deref(), Some("codex"));
    assert_eq!(view.label.as_deref(), Some("codex-pane"));
    assert_eq!(view.subagents.as_ref().map(|s: &AttemptSubagents| s.subagents.len()), Some(1), "project_pane must not clobber View.subagents");
    let _ = RunId(binding.0);

    // 2. Subagent hook (`agent_id` set) on adopted pane is ignored.
    let live = c.live.clone();
    let (ignored, _) = c
        .commit(&[crate::hub::Who::Hub], |tx, s| {
            super::hook_adopted(tx, s, &live, worker, binding, "UserPromptSubmit", None, &json!({ "thread_id": "th-1", "agent_id": "sub-1", "prompt": "Internal subagent prompt" }))
        })
        .unwrap();
    assert!(ignored.entry.is_none(), "subagent hook must not write to record");

    // 3. Codex parent Stop hook using `thread_id` and `last-assistant-message` records turn & session.
    let (res, _) = c
        .commit(&[crate::hub::Who::Hub], |tx, s| {
            super::hook_adopted(tx, s, &live, worker, binding, "Stop", None, &json!({ "thread_id": "th-1", "last-assistant-message": "Codex finished cleanly." }))
        })
        .unwrap();
    assert!(res.entry.is_some());
    assert_eq!(res.turn.as_ref().map(|t| t.text.as_str()), Some("Codex finished cleanly."));
    assert_eq!(c.live.get(binding).and_then(|v| v.session), Some("th-1".into()));
}
