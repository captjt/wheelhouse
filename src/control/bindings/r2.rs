//! Regressions on the approval path, through a real worker
//! on fake-rex (the two-hub harness), one test each: the TTL is checked
//! again right before the key; the keys come from the matched prompt's own
//! agent; a second tap after an uncertain answer is told the key may not
//! have gone in; a nonce is one control plane's, never another's; and
//! deliveries a restart left unsettled are reported, so their rows settle.

use super::t11::{blocked, digest, keys, live, pane};
use super::tests::owner;
use super::*;
use crate::worker::remote::Pin;
use crate::worker::remote::tests::{Mac, Plane, pair};

/// A Studio, mbp, and a run of mbp's at Running: (its docket, binding, pane).
async fn running(tag: &str) -> (crate::hub::TestDir, Plane, Mac, Pin, String, BindingRow, String) {
    let (d, a, b, pin) = pair(tag).await;
    let (docket, bound, block) = live(&a, &b, pin.worker).await;
    (d, a, b, pin, docket, bound, block)
}

fn ask(nonce: DeliveryId, prompt: Digest) -> Value {
    json!({ "nonce": nonce, "generation": 1, "prompt": prompt, "choice": "approve" })
}

/// Should-fix 2: an answer 28.5 s old that waits 3 s for the pane is past
/// its 30 s ttl when its key would go in: nothing is pressed.
#[tokio::test]
async fn r2_the_ttl_is_checked_again_right_before_the_key() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, _a, b, pin, _, bound, block) = running("r2ttl").await;
    let base = keys(&b, &block).len();
    pane(&b, &block, blocked("perm-1", "2099-12-13T10:00:01Z", "Bash: ls", "claude-code"), None).await;
    let held = crate::approve::Answering::take(&block).expect("the pane's answer lock");
    let release = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(3)).await;
        drop(held);
    });
    let old = Answer {
        nonce: DeliveryId(cs::new_id()),
        binding: bound.binding_id,
        generation: bound.generation,
        prompt: digest("perm-1", "2099-12-13T10:00:01Z", "Bash: ls"),
        choice: AnswerChoice::Approve,
        option: None,
        option_label: None,
        issued_at_ms: crate::time::unix_ms() as u64 - 28_500,
        ttl_ms: 30_000,
    };
    let d = b.w.answer(pin.control, &old).await;
    release.await.unwrap();
    assert!(matches!(d, DeliveryDisposition::Stale), "{d:?}");
    assert_eq!(keys(&b, &block).len(), base, "no key past its ttl");
}

/// The keys are the matched prompt's own agent's. The pane's first
/// record says Claude Code; the prompt is Pi's: nothing is pressed.
#[tokio::test]
async fn r2_the_keys_are_the_matched_prompts_own_agents() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, _pin, _, bound, block) = running("r2app").await;
    let base = keys(&b, &block).len();
    pane(
        &b,
        &block,
        json!([
            { "id": "a-root", "state": "idle", "app": "claude-code", "updated_at": "2099-12-13T10:00:02Z" },
            { "id": "perm-2", "state": "blocked", "kind": "permission", "app": "pi", "msg": "Bash: ls", "updated_at": "2099-12-13T10:00:02Z" },
        ]),
        None,
    )
    .await;
    let uri = format!("/api/v1/bindings/{}/answer", bound.binding_id);
    let (s, v) = owner(&a.shared, "POST", &uri, Some(ask(DeliveryId(cs::new_id()), digest("perm-2", "2099-12-13T10:00:02Z", "Bash: ls")))).await;
    assert_eq!((s, v["result"].as_str()), (StatusCode::OK, Some("unavailable")), "{v}");
    assert!(v["why"].as_str().unwrap().contains("Pi"), "{v}");
    assert_eq!(keys(&b, &block).len(), base);
}

/// Should-fix 3: after an uncertain answer, a second tap on that prompt,
/// still waiting, is told it was answered from Wheelhouse already and the
/// key may not have gone in: answer it in Rex. No key, and no approval.
#[tokio::test]
async fn r2_a_second_tap_after_an_uncertain_answer_is_told_so() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, _pin, docket, bound, block) = running("r2unsure").await;
    let uri = format!("/api/v1/bindings/{}/answer", bound.binding_id);
    pane(&b, &block, blocked("perm-6", "2099-12-13T10:00:06Z", "Bash: ls", "claude-code"), None).await;
    b.world.edit(|w| w["drop_keys_reply"] = json!(true));
    let (s, _) = owner(&a.shared, "POST", &uri, Some(ask(DeliveryId(cs::new_id()), digest("perm-6", "2099-12-13T10:00:06Z", "Bash: ls")))).await;
    assert_eq!(s, StatusCode::BAD_GATEWAY);
    b.world.edit(|w| w["drop_keys_reply"] = json!(false));
    let pressed = keys(&b, &block).len();
    pane(&b, &block, blocked("perm-6", "2099-12-13T10:00:06Z", "Bash: ls", "claude-code"), None).await;
    let seen = json!({ "record": "perm-6", "updated_at": "2099-12-13T10:00:06Z", "msg": "Bash: ls", "nonce": cs::new_id() });
    let (s, v) = owner(&a.shared, "POST", &format!("/api/dockets/{docket}/approve"), Some(seen)).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    let said = v["error"].as_str().unwrap_or_default();
    assert!(said.contains("answered from Wheelhouse already") && said.contains("may not have gone in") && said.contains("Answer it in Rex"), "{v}");
    assert_eq!(keys(&b, &block).len(), pressed, "never a second key");
    let approvals = crate::control::admit::tests::entries(&a.shared.lock(), &docket).into_iter().filter(|e| e.kind == "approval").count();
    assert_eq!(approvals, 0, "an uncertain answer, and a refused one, write no approval");
}

/// Another control plane naming this one's nonce or delivery ID gets
/// its own disposition there (stale: the binding isn't its), never this
/// control plane's first one.
#[tokio::test]
async fn r2_a_nonce_is_one_control_planes_never_anothers() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin, _, bound, block) = running("r2nonce").await;
    pane(&b, &block, blocked("perm-6", "2099-12-13T10:00:06Z", "Bash: ls", "claude-code"), None).await;
    b.world.edit(|w| w["drop_keys_reply"] = json!(true));
    let n6 = DeliveryId(cs::new_id());
    let uri = format!("/api/v1/bindings/{}/answer", bound.binding_id);
    let (s, _) = owner(&a.shared, "POST", &uri, Some(ask(n6, digest("perm-6", "2099-12-13T10:00:06Z", "Bash: ls")))).await;
    assert_eq!(s, StatusCode::BAD_GATEWAY, "this control plane's: uncertain");
    b.world.edit(|w| w["drop_keys_reply"] = json!(false));
    let replay = Answer {
        nonce: n6,
        binding: bound.binding_id,
        generation: 1,
        prompt: digest("perm-6", "2099-12-13T10:00:06Z", "Bash: ls"),
        choice: AnswerChoice::Approve,
        option: None,
        option_label: None,
        issued_at_ms: crate::time::unix_ms() as u64,
        ttl_ms: 30_000,
    };
    let other = crate::execution::ids::ControlId(cs::new_id());
    assert!(matches!(b.w.answer(other, &replay).await, DeliveryDisposition::Stale), "not a duplicate of another control plane's");
    let d =
        Delivery { delivery: n6, binding: bound.binding_id, generation: 1, kind: DeliveryKind::Message, text: "x".into(), wait_ms: 0, dismiss_safe_dialogs: false, steer: false };
    let another = crate::execution::ids::ControlId(cs::new_id());
    assert!(matches!(b.w.deliver(another, &d).await, DeliveryDisposition::Stale));
    assert!(matches!(b.w.answer(pin.control, &replay).await, DeliveryDisposition::Duplicate { .. }), "its own control plane's replay: its first word");
}

/// A delivery the worker journaled and never settled (it restarted
/// while typing) is reported uncertain at its next boot, so the control
/// plane's row settles.
#[tokio::test]
async fn r2_a_restart_reports_what_it_left_unsettled() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, mut b, pin, _, bound, _) = running("r2boot").await;
    let id = DeliveryId(cs::new_id());
    a.shared.lock().store.write(|tx| super::insert(tx.conn(), id, bound.binding_id, 1, "message", Digest::of(b"message\nhi").as_str(), "queued", None, Some("hi"))).unwrap();
    b.w.tx(|t| t.put_delivery(pin.control, id, bound.binding_id, 1).map(|_| ())).unwrap();
    b.restart_worker().await;
    b.until("the restarted worker's word settles the row", || read_one(a.shared.lock().store.conn(), id).unwrap().is_some_and(|v| v["state"] == "uncertain")).await;
}
