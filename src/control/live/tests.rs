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
        options: Vec::new(),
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

#[tokio::test]
async fn agy_reactive_wakeup_subagents_and_remote_steer_dedup_on_adopted_and_managed_bindings() {
    use crate::control::bindings::tests::{Stand, running};
    use crate::control::bindings::{DeliveryRequest, deliver_in, delivered};
    use crate::execution::ids::{AttemptRef, BindingId, DeliveryId};
    use crate::execution::input::{DeliveryDisposition, DeliveryKind};
    use crate::execution::spec::AgentApp;
    use rusqlite::params;

    let shared = crate::hub::Shared::new(crate::hub::test_core());
    let stand = Stand::new(&shared, "mbp", 9, "rex-agy").await;
    let worker = stand.c.worker;
    shared
        .lock()
        .store
        .conn_for_tests()
        .execute("UPDATE exec_workers SET features = ?2 WHERE worker_id = ?1", params![worker.hex(), json!([crate::execution::wire::INTERACTIVE_FEATURE]).to_string()])
        .unwrap();

    // 1. hook_data preserves wh_reactive_wakeup, wh_subagent, parentConversationId, rootConversationId.
    let forwarded = crate::worker::local::hook_data(
        "agy",
        &json!({
            "conversationId": "conv-1",
            "invocationNum": 0,
            "lastUserInput": "Old prompt",
            "wh_reactive_wakeup": true,
            "wh_subagent": true,
            "parentConversationId": "conv-parent",
            "rootConversationId": "conv-root",
        }),
    );
    assert_eq!(forwarded["wh_reactive_wakeup"], json!(true));
    assert_eq!(forwarded["wh_subagent"], json!(true));
    assert_eq!(forwarded["parentConversationId"], json!("conv-parent"));
    assert_eq!(forwarded["rootConversationId"], json!("conv-root"));

    // --- Part A: Adopted remote Antigravity pane ---
    let (docket, binding) = {
        let mut c = shared.lock();
        let docket = c.open(&crate::hub::Who::Owner, "Remote Agy Adopted", json!({})).unwrap();
        let binding = BindingId(cs::new_id());
        let now = crate::time::now_ms();
        c.store
            .conn_for_tests()
            .execute(
                "INSERT INTO exec_adopted_panes (worker_id, block, binding_id, generation, docket, app, cwd, label, created_at, ended_at)
                 VALUES (?1, 'block:agy-1', ?2, 1, ?3, 'agy', '/Users/you/git/api', 'agy-pane', ?4, NULL)",
                params![worker.hex(), binding.hex(), docket, now],
            )
            .unwrap();
        (docket, binding)
    };

    {
        let mut c = shared.lock();
        let live = c.live.clone();
        // Genuine PreInvocation records prompt note and sets working.
        let (res, _) = c
            .commit(&[crate::hub::Who::Hub, crate::hub::Who::Owner], |tx, s| {
                super::hook_adopted(
                    tx,
                    s,
                    &live,
                    worker,
                    binding,
                    "PreInvocation",
                    None,
                    &json!({ "conversationId": "conv-1", "invocationNum": 0, "lastUserInput": "Check remote hooks" }),
                )
            })
            .unwrap();
        assert!(res.entry.is_some());

        // Stop marks idle; canceled Stop is ignored.
        let _ = c
            .commit(&[crate::hub::Who::Hub], |tx, s| {
                super::hook_adopted(tx, s, &live, worker, binding, "Stop", None, &json!({ "conversationId": "conv-1", "last_assistant_message": "Waiting." }))
            })
            .unwrap();
        assert_eq!(c.live.get(binding).and_then(|v| v.state), Some("idle".into()));

        // Reactive wakeup updates state back to working & refreshes hook_at WITHOUT writing a duplicate prompt note.
        let (wake, _) = c
            .commit(&[crate::hub::Who::Hub, crate::hub::Who::Owner], |tx, s| {
                super::hook_adopted(
                    tx,
                    s,
                    &live,
                    worker,
                    binding,
                    "PreInvocation",
                    None,
                    &json!({ "conversationId": "conv-1", "invocationNum": 0, "lastUserInput": "Check remote hooks", "wh_reactive_wakeup": true }),
                )
            })
            .unwrap();
        assert!(wake.entry.is_none(), "reactive wakeup must not write a prompt note");
        assert_eq!(c.live.get(binding).and_then(|v| v.state), Some("working".into()), "reactive wakeup refreshes working state");

        // Antigravity subagent hooks are ignored on adopted panes.
        for sub in [
            json!({ "conversationId": "conv-sub", "wh_subagent": true, "lastUserInput": "Subagent prompt" }),
            json!({ "conversationId": "conv-sub", "parentConversationId": "conv-1", "lastUserInput": "Subagent prompt" }),
            json!({ "conversationId": "conv-sub", "rootConversationId": "conv-1", "lastUserInput": "Subagent prompt" }),
        ] {
            let (ign, _) =
                c.commit(&[crate::hub::Who::Hub, crate::hub::Who::Owner], |tx, s| super::hook_adopted(tx, s, &live, worker, binding, "PreInvocation", None, &sub)).unwrap();
            assert!(ign.entry.is_none(), "subagent PreInvocation must not write to record");
        }

        // Remote steer dedup in BOTH orders (Hook before Delivered, and Delivered before Hook), including CRLF/whitespace.
        let d1 = DeliveryId(cs::new_id());
        deliver_in(
            &mut c,
            binding,
            &DeliveryRequest { delivery_id: d1, generation: 1, kind: DeliveryKind::Message, text: "  Steer before delivered\r\n".into(), wait_ms: 0, steer: true },
        )
        .unwrap();
        c.commit(&[crate::hub::Who::Hub, crate::hub::Who::Owner], |tx, s| {
            super::hook_adopted(
                tx,
                s,
                &live,
                worker,
                binding,
                "PreInvocation",
                None,
                &json!({ "conversationId": "conv-1", "invocationNum": 0, "lastUserInput": "Steer before delivered" }),
            )?;
            delivered(tx, s, &live, worker, d1, &DeliveryDisposition::Delivered { started: true })
        })
        .unwrap();

        let d2 = DeliveryId(cs::new_id());
        deliver_in(
            &mut c,
            binding,
            &DeliveryRequest { delivery_id: d2, generation: 1, kind: DeliveryKind::Message, text: "  Steer after delivered  ".into(), wait_ms: 0, steer: true },
        )
        .unwrap();
        c.commit(&[crate::hub::Who::Hub, crate::hub::Who::Owner], |tx, s| {
            delivered(tx, s, &live, worker, d2, &DeliveryDisposition::Delivered { started: true })?;
            super::hook_adopted(
                tx,
                s,
                &live,
                worker,
                binding,
                "PreInvocation",
                None,
                &json!({ "conversationId": "conv-1", "invocationNum": 0, "lastUserInput": "Steer after delivered" }),
            )
        })
        .unwrap();

        let prompt_notes: Vec<(String, Value)> = c
            .store
            .entries(&docket)
            .unwrap()
            .into_iter()
            .filter_map(|s| s.entry().ok())
            .filter(|e| e.kind == "note" && e.data["via"] == "prompt")
            .map(|e| (e.body.unwrap_or_default(), e.data))
            .collect();
        let count_of = |body: &str| prompt_notes.iter().filter(|(b, _)| b == body).count();
        assert_eq!(count_of("Check remote hooks"), 1, "reactive wakeup did not duplicate: {prompt_notes:?}");
        assert_eq!(count_of("Steer before delivered"), 1, "remote steer (hook first) recorded once: {prompt_notes:?}");
        assert_eq!(count_of("Steer after delivered"), 1, "remote steer (delivered first) recorded once: {prompt_notes:?}");
        assert!(prompt_notes.iter().filter(|(b, _)| b.starts_with("Steer ")).all(|(_, d)| d["from"] == "wheelhouse"));
    }

    // --- Part B: Managed remote Antigravity run ---
    let (run_id, m_binding, m_docket) = running(&shared, worker, AgentApp::Agy, "agy-run", "block:agy-m", "rex-agy", None);
    let att = AttemptRef { run: run_id, n: 1 };
    {
        let mut c = shared.lock();
        let live = c.live.clone();
        c.commit(&[crate::hub::Who::Hub, crate::hub::Who::Owner], |tx, s| {
            super::hook(tx, s, &live, att, "SessionStart", Some("conv-m1"), &json!({ "conversationId": "conv-m1" }))?;
            super::hook(tx, s, &live, att, "PreInvocation", Some("conv-m1"), &json!({ "conversationId": "conv-m1", "invocationNum": 0, "lastUserInput": "Managed prompt" }))?;
            super::hook(tx, s, &live, att, "Stop", Some("conv-m1"), &json!({ "conversationId": "conv-m1", "last_assistant_message": "Turn done." }))
        })
        .unwrap();
        assert_eq!(c.live.get(m_binding).and_then(|v| v.state), Some("idle".into()));

        // Reactive wakeup on managed run marks working without duplicating prompt note.
        let (wake, _) = c
            .commit(&[crate::hub::Who::Hub, crate::hub::Who::Owner], |tx, s| {
                super::hook(
                    tx,
                    s,
                    &live,
                    att,
                    "PreInvocation",
                    Some("conv-m1"),
                    &json!({ "conversationId": "conv-m1", "invocationNum": 0, "lastUserInput": "Managed prompt", "wh_reactive_wakeup": true }),
                )
            })
            .unwrap();
        assert!(wake.entry.is_none());
        assert_eq!(c.live.get(m_binding).and_then(|v| v.state), Some("working".into()));

        // Subagent hook on managed run is ignored.
        let (sub, _) = c
            .commit(&[crate::hub::Who::Hub, crate::hub::Who::Owner], |tx, s| {
                super::hook(
                    tx,
                    s,
                    &live,
                    att,
                    "PreInvocation",
                    Some("conv-m-sub"),
                    &json!({ "conversationId": "conv-m-sub", "wh_subagent": true, "lastUserInput": "Subagent task" }),
                )
            })
            .unwrap();
        assert!(sub.entry.is_none());

        // Managed remote steer dedup (hook before Delivered, and Delivered before hook).
        let md1 = DeliveryId(cs::new_id());
        deliver_in(&mut c, m_binding, &DeliveryRequest { delivery_id: md1, generation: 1, kind: DeliveryKind::Message, text: "Managed steer 1".into(), wait_ms: 0, steer: true })
            .unwrap();
        c.commit(&[crate::hub::Who::Hub, crate::hub::Who::Owner], |tx, s| {
            super::hook(tx, s, &live, att, "PreInvocation", Some("conv-m1"), &json!({ "conversationId": "conv-m1", "invocationNum": 0, "lastUserInput": "Managed steer 1" }))?;
            delivered(tx, s, &live, worker, md1, &DeliveryDisposition::Delivered { started: true })
        })
        .unwrap();

        let md2 = DeliveryId(cs::new_id());
        deliver_in(&mut c, m_binding, &DeliveryRequest { delivery_id: md2, generation: 1, kind: DeliveryKind::Message, text: "Managed steer 2".into(), wait_ms: 0, steer: true })
            .unwrap();
        c.commit(&[crate::hub::Who::Hub, crate::hub::Who::Owner], |tx, s| {
            delivered(tx, s, &live, worker, md2, &DeliveryDisposition::Delivered { started: true })?;
            super::hook(tx, s, &live, att, "PreInvocation", Some("conv-m1"), &json!({ "conversationId": "conv-m1", "invocationNum": 0, "lastUserInput": "Managed steer 2" }))
        })
        .unwrap();

        let m_notes: Vec<String> = c
            .store
            .entries(&m_docket)
            .unwrap()
            .into_iter()
            .filter_map(|s| s.entry().ok())
            .filter(|e| e.kind == "note" && e.data["via"] == "prompt")
            .filter_map(|e| e.body)
            .collect();
        assert_eq!(m_notes.iter().filter(|b| b.as_str() == "Managed prompt").count(), 1, "{m_notes:?}");
        assert_eq!(m_notes.iter().filter(|b| b.as_str() == "Managed steer 1").count(), 1, "{m_notes:?}");
        assert_eq!(m_notes.iter().filter(|b| b.as_str() == "Managed steer 2").count(), 1, "{m_notes:?}");
        assert_eq!(m_notes.iter().filter(|b| b.as_str() == "Subagent task").count(), 0, "{m_notes:?}");
    }
}

#[test]
fn valid_prompt_accepts_verified_options_and_rejects_forged_ones() {
    use crate::approve::{OptionKind, PromptOption};
    let mut ok = valid_test_prompt("p1", "2026-12-30T20:00:00Z", "Approve Bash: echo hi");
    ok.options = vec![
        PromptOption { n: 1, label: "Yes, run command".into(), kind: OptionKind::Approve },
        PromptOption { n: 2, label: "Yes, and always allow in this conversation".into(), kind: OptionKind::AlwaysAllow },
        PromptOption { n: 3, label: "No, cancel".into(), kind: OptionKind::Deny },
    ];
    assert_eq!(super::valid_prompt(ok.clone()).map(|p| p.options.len()), Some(3));

    // Hidden character inside an option fails closed.
    let mut bad_hidden = ok.clone();
    bad_hidden.options[1].label.push('\u{202E}');
    assert!(super::valid_prompt(bad_hidden).is_none());

    // Non-consecutive option numbers fail closed.
    let mut bad_num = ok.clone();
    bad_num.options[1].n = 4;
    assert!(super::valid_prompt(bad_num).is_none());

    // Option 1 must be one-time Approve, never AlwaysAllow.
    let mut bad_first = ok.clone();
    bad_first.options[0].kind = OptionKind::AlwaysAllow;
    assert!(super::valid_prompt(bad_first).is_none());
}
