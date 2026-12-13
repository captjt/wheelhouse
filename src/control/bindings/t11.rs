//! T11 on stand-ins, through a real worker (docs/fleet-v2.md §9.2, §10.6,
//! §8.5; WH-FLEET T11): M2-A's two-hub harness, a control plane ("the
//! Studio") and an enrolled worker ("mbp") on its own fake-rex world,
//! whose pane runs a stand-in agent. The test plays the agent's prompts by
//! changing the world. Only the prompt the person saw is answered, once;
//! a replaced prompt, a second tap, an agent whose keys Wheelhouse doesn't
//! know, a lost reply and a worker that's away press nothing more; text is
//! typed once, only at Ready, and unclear text blocks more typing.
//! The two-workers-one-label case is `tests.rs`'s, with stand-in workers
//! (fake-rex's world is one per process).

use super::tests::{Wait, owner};
use super::*;
use crate::execution::ids::AttemptRef;
use crate::worker::observe::Seen as Observed;
use crate::worker::remote::tests::{Mac, Plane, pair, until_phase};

/// A prompt record: blocked on a permission, from Claude Code.
pub(super) fn blocked(id: &str, at: &str, msg: &str, app: &str) -> Value {
    json!([{ "id": id, "state": "blocked", "kind": "permission", "app": app, "msg": msg, "updated_at": at }])
}

/// Claude Code idle at its empty prompt.
const READY: &str = "● ready\n────────────────\n❯\n────────────────\n  ⏵⏵ auto mode on";

/// Set the pane's records (and screen), and wait until mbp's mirror shows them.
pub(super) async fn pane(b: &Mac, block: &str, records: Value, screen: Option<&str>) {
    let want = records.clone();
    b.world.edit(|w| {
        for s in w["sessions"].as_array_mut().unwrap() {
            for win in s["windows"].as_array_mut().unwrap() {
                for blk in win["blocks"].as_array_mut().unwrap() {
                    if blk["block_id"] == block {
                        blk["records"] = records.clone();
                        if let Some(sc) = screen {
                            blk["screen"] = json!(sc);
                        }
                    }
                }
            }
        }
    });
    let at: Vec<Option<String>> = want.as_array().unwrap().iter().map(|r| r["updated_at"].as_str().map(str::to_string)).collect();
    b.until("mbp's mirror shows the pane's records", || match b.w.observe.pane(block) {
        Observed::Here(p) => at.iter().all(|a| p.records.iter().any(|r| r.updated_at == *a && r.state == want[0]["state"].as_str().unwrap())),
        _ => false,
    })
    .await;
}

/// The keys pressed in `block` so far.
pub(super) fn keys(b: &Mac, block: &str) -> Vec<Value> {
    b.world.read()["keys"].as_array().cloned().unwrap_or_default().into_iter().filter(|k| k["block"] == block).collect()
}

pub(super) fn pasted(b: &Mac, block: &str) -> Vec<String> {
    b.world.read()["pasted"].as_array().cloned().unwrap_or_default().into_iter().filter(|k| k["block"] == block).filter_map(|k| k["text"].as_str().map(str::to_string)).collect()
}

/// A run pinned to mbp, Running: its docket, binding and pane.
pub(super) async fn live(a: &Plane, b: &Mac, worker: WorkerId) -> (String, BindingRow, String) {
    let run = a.submit(worker, &b.work, "Fix the flaky retry test");
    until_phase(b, a, run, 1, AttemptPhase::Running).await;
    let bound = cs::binding_of(a.shared.lock().store.conn(), AttemptRef { run, n: 1 }).unwrap().unwrap();
    let block = bound.block.clone().unwrap();
    (a.run(run).docket, bound, block)
}

pub(super) fn ask(nonce: DeliveryId, generation: u32, prompt: &Digest, choice: &str) -> Value {
    json!({ "nonce": nonce, "generation": generation, "prompt": prompt, "choice": choice })
}

pub(super) fn digest(id: &str, at: &str, msg: &str) -> Digest {
    crate::approve::prompt_digest(id, at, Some(crate::approve::prompt_sha256(msg).as_str()))
}

/// T11's answers, through mbp's real worker: a duplicate tap presses once;
/// a second nonce on a prompt already answered presses nothing; a prompt
/// replaced before the answer reaches the worker is stale; an agent whose
/// keys Wheelhouse doesn't know is unavailable; a lost key reply is
/// uncertain and never pressed again; a push for another generation is
/// stale, at the control plane or at the worker; the docket's own Approve
/// goes through the worker and writes its approval with the prompt's words.
#[tokio::test]
async fn t11_answers_by_binding_through_the_worker() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("t11a").await;
    let (docket, bound, block) = live(&a, &b, pin.worker).await;
    let uri = format!("/api/v1/bindings/{}/answer", bound.binding_id);
    // A duplicate tap: two at once with one nonce, one key.
    pane(&b, &block, blocked("perm-1", "2099-12-13T10:00:01Z", "Bash: ls", "claude-code"), None).await;
    let d1 = digest("perm-1", "2099-12-13T10:00:01Z", "Bash: ls");
    let n1 = DeliveryId(cs::new_id());
    let (x, y) = tokio::join!(owner(&a.shared, "POST", &uri, Some(ask(n1, 1, &d1, "approve"))), owner(&a.shared, "POST", &uri, Some(ask(n1, 1, &d1, "approve"))));
    assert_eq!((x.0, x.1["result"].as_str()), (StatusCode::OK, Some("confirmed")), "{}", x.1);
    assert_eq!((y.0, y.1["result"].as_str()), (StatusCode::OK, Some("confirmed")), "{}", y.1);
    assert_eq!(keys(&b, &block).len(), 1, "one key for one tap");
    assert_eq!(keys(&b, &block)[0]["keys"], json!(["1"]));
    // The same prompt still showing, a second tap with another nonce: answered already.
    pane(&b, &block, blocked("perm-1", "2099-12-13T10:00:01Z", "Bash: ls", "claude-code"), None).await;
    let (s, v) = owner(&a.shared, "POST", &uri, Some(ask(DeliveryId(cs::new_id()), 1, &d1, "deny"))).await;
    assert_eq!((s, v["result"].as_str()), (StatusCode::CONFLICT, Some("stale")), "{v}");
    assert_eq!(keys(&b, &block).len(), 1, "never a second key for one prompt");
    // Replaced after the person saw it: stale, nothing pressed.
    let d2 = digest("perm-2", "2099-12-13T10:00:02Z", "Bash: ls");
    pane(&b, &block, blocked("perm-3", "2099-12-13T10:00:03Z", "Bash: rm -rf ~", "claude-code"), None).await;
    let (s, v) = owner(&a.shared, "POST", &uri, Some(ask(DeliveryId(cs::new_id()), 1, &d2, "approve"))).await;
    assert_eq!((s, v["result"].as_str()), (StatusCode::CONFLICT, Some("stale")), "{v}");
    // The same words asked again, at another time, aren't the prompt seen either.
    pane(&b, &block, blocked("perm-1", "2099-12-13T10:00:04Z", "Bash: ls", "claude-code"), None).await;
    let (s, _) = owner(&a.shared, "POST", &uri, Some(ask(DeliveryId(cs::new_id()), 1, &d1, "approve"))).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(keys(&b, &block).len(), 1);
    // The pane's agent is one whose keys Wheelhouse doesn't know: unavailable.
    pane(&b, &block, blocked("perm-5", "2099-12-13T10:00:05Z", "Bash: ls", "codex"), None).await;
    let (s, v) = owner(&a.shared, "POST", &uri, Some(ask(DeliveryId(cs::new_id()), 1, &digest("perm-5", "2099-12-13T10:00:05Z", "Bash: ls"), "approve"))).await;
    assert_eq!((s, v["result"].as_str()), (StatusCode::OK, Some("unavailable")), "{v}");
    assert!(v["why"].as_str().unwrap().contains("Codex"), "{v}");
    assert_eq!(keys(&b, &block).len(), 1);
    // A lost reply to the key: uncertain; the same tap again and another
    // tap on the same prompt press nothing more.
    let d6 = digest("perm-6", "2099-12-13T10:00:06Z", "Bash: ls");
    pane(&b, &block, blocked("perm-6", "2099-12-13T10:00:06Z", "Bash: ls", "claude-code"), None).await;
    b.world.edit(|w| w["drop_keys_reply"] = json!(true));
    let n6 = DeliveryId(cs::new_id());
    let (s, v) = owner(&a.shared, "POST", &uri, Some(ask(n6, 1, &d6, "approve"))).await;
    assert_eq!((s, v["result"].as_str(), v["error"]["code"].as_str()), (StatusCode::BAD_GATEWAY, Some("uncertain"), Some("outcome_unknown")), "{v}");
    b.world.edit(|w| w["drop_keys_reply"] = json!(false));
    assert_eq!(keys(&b, &block).len(), 2, "pressed once");
    let (s, _) = owner(&a.shared, "POST", &uri, Some(ask(n6, 1, &d6, "approve"))).await;
    assert_eq!(s, StatusCode::BAD_GATEWAY, "the same tap: its first word");
    pane(&b, &block, blocked("perm-6", "2099-12-13T10:00:06Z", "Bash: ls", "claude-code"), None).await;
    let (s, v) = owner(&a.shared, "POST", &uri, Some(ask(DeliveryId(cs::new_id()), 1, &d6, "approve"))).await;
    assert_eq!((s, v["result"].as_str()), (StatusCode::OK, Some("unavailable")), "another tap on that prompt: {v}");
    assert!(v["why"].as_str().unwrap().contains("may not have gone in"), "{v}");
    assert_eq!(keys(&b, &block).len(), 2, "never pressed again");
    // A push for generation 2: refused at the control plane. With the
    // control plane moved on alone, the worker refuses it: its launch is at 1.
    let d7 = digest("perm-7", "2099-12-13T10:00:07Z", "Bash: ls");
    pane(&b, &block, blocked("perm-7", "2099-12-13T10:00:07Z", "Bash: ls", "claude-code"), None).await;
    let (s, _) = owner(&a.shared, "POST", &uri, Some(ask(DeliveryId(cs::new_id()), 2, &d7, "approve"))).await;
    assert_eq!(s, StatusCode::CONFLICT);
    a.shared.lock().store.conn().execute("UPDATE exec_bindings SET generation = 2 WHERE binding_id = ?1", [bound.binding_id.hex()]).unwrap();
    let (s, v) = owner(&a.shared, "POST", &uri, Some(ask(DeliveryId(cs::new_id()), 2, &d7, "approve"))).await;
    assert_eq!((s, v["result"].as_str()), (StatusCode::CONFLICT, Some("stale")), "the worker's own check: {v}");
    a.shared.lock().store.conn().execute("UPDATE exec_bindings SET generation = 1 WHERE binding_id = ?1", [bound.binding_id.hex()]).unwrap();
    assert_eq!(keys(&b, &block).len(), 2);
    // The docket's own Approve, from what the app showed: through the worker.
    let seen = json!({ "record": "perm-7", "updated_at": "2099-12-13T10:00:07Z", "msg": "Bash: ls", "nonce": cs::new_id() });
    let (s, v) = owner(&a.shared, "POST", &format!("/api/dockets/{docket}/approve"), Some(seen)).await;
    assert_eq!((s, v["answer"].as_str(), v["cleared"].as_bool()), (StatusCode::OK, Some("approve"), Some(true)), "{v}");
    assert_eq!(keys(&b, &block).len(), 3);
    let approvals: Vec<_> = crate::control::admit::tests::entries(&a.shared.lock(), &docket).into_iter().filter(|e| e.kind == "approval").collect();
    assert_eq!(approvals.len(), 2, "the two confirmed answers, each once");
    let last = approvals.last().unwrap();
    assert_eq!((last.body.as_deref(), last.data["record"].as_str(), last.data["worker"].as_str()), (Some("Bash: ls"), Some("perm-7"), Some("mbp")));
}

/// T11's typing, through mbp's real worker: the docket's own send and the
/// composer's `@agent` reach the remote agent by its binding, typed once
/// at Ready; a paste whose reply is lost is uncertain, never typed again,
/// and blocks more typing until it's resolved; an answer that can't reach
/// mbp in time is uncertain, and when mbp comes back it presses nothing.
#[tokio::test]
async fn t11_typing_by_binding_through_the_worker() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("t11b").await;
    let (docket, bound, block) = live(&a, &b, pin.worker).await;
    pane(&b, &block, json!([{ "state": "idle", "app": "claude-code", "updated_at": "2026-12-13T10:01:00Z" }]), Some(READY)).await;
    // The docket's Chat: typed once, by mbp.
    let (s, v) = owner(&a.shared, "POST", &format!("/api/dockets/{docket}/send"), Some(json!({ "text": "Run the tests again" }))).await;
    assert_eq!((s, v["ok"].as_bool()), (StatusCode::OK, Some(true)), "{v}");
    assert_eq!(pasted(&b, &block), ["Run the tests again"]);
    // Another control plane naming this binding (mbp serves two links, M2-B)
    // gets nothing typed or pressed: the binding isn't its.
    let other = crate::execution::ids::ControlId(cs::new_id());
    let d = Delivery {
        delivery: DeliveryId(cs::new_id()),
        binding: bound.binding_id,
        generation: 1,
        kind: DeliveryKind::Message,
        text: "Not yours".into(),
        wait_ms: 0,
        dismiss_safe_dialogs: false,
    };
    assert!(matches!(b.w.deliver(other, &d).await, DeliveryDisposition::Stale));
    let a2 = Answer {
        nonce: DeliveryId(cs::new_id()),
        binding: bound.binding_id,
        generation: 1,
        prompt: digest("perm-0", "t0", "Bash: ls"),
        choice: AnswerChoice::Approve,
        issued_at_ms: crate::fleet::link::now_ms() as u64,
        ttl_ms: 30_000,
    };
    assert!(matches!(b.w.answer(other, &a2).await, DeliveryDisposition::Stale));
    assert_eq!(pasted(&b, &block), ["Run the tests again"], "nothing typed for another control plane");
    // The composer's @agent.
    let (s, v) = owner(&a.shared, "POST", &format!("/api/dockets/{docket}/compose"), Some(json!({ "text": "@claude and lint it" }))).await;
    assert_eq!((s, v["did"].as_str(), v["sent"][0]["ok"].as_bool()), (StatusCode::OK, Some("instructed"), Some(true)), "{v}");
    assert_eq!(pasted(&b, &block), ["Run the tests again", "and lint it"]);
    // A paste whose reply is lost: uncertain, never typed again, and more
    // typing waits until it's resolved.
    b.world.edit(|w| w["drop_paste_reply"] = json!(true));
    let nonce = cs::new_id();
    let (s, v) = owner(&a.shared, "POST", &format!("/api/dockets/{docket}/send"), Some(json!({ "text": "Ship it", "nonce": nonce }))).await;
    assert_eq!(s, StatusCode::BAD_GATEWAY, "{v}");
    b.world.edit(|w| w["drop_paste_reply"] = json!(false));
    let (s, _) = owner(&a.shared, "POST", &format!("/api/dockets/{docket}/send"), Some(json!({ "text": "Ship it", "nonce": nonce }))).await;
    assert_eq!(s, StatusCode::BAD_GATEWAY, "the same send again: its first word, not typed again");
    let (s, v) = owner(&a.shared, "POST", &format!("/api/dockets/{docket}/send"), Some(json!({ "text": "Are you there?" }))).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(v["error"].as_str().unwrap().contains("may have gone in"), "{v}");
    assert_eq!(pasted(&b, &block), ["Run the tests again", "and lint it", "Ship it"], "typed once");
    let (s, _) = owner(&a.shared, "POST", &format!("/api/v1/bindings/{}/deliveries/{nonce}/resolve", bound.binding_id), Some(json!({}))).await;
    assert_eq!(s, StatusCode::OK);
    let (s, v) = owner(&a.shared, "POST", &format!("/api/dockets/{docket}/send"), Some(json!({ "text": "Are you there?" }))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    // mbp can't be reached: the answer is uncertain, and when mbp comes
    // back its command presses nothing.
    pane(&b, &block, blocked("perm-1", "2026-12-13T10:01:01Z", "Bash: ls", "claude-code"), None).await;
    let before = keys(&b, &block).len();
    a.proxy.point(1);
    a.proxy.cut();
    let _w = Wait::set(1_500);
    let n = DeliveryId(cs::new_id());
    let (s, v) =
        owner(&a.shared, "POST", &format!("/api/v1/bindings/{}/answer", bound.binding_id), Some(ask(n, 1, &digest("perm-1", "2026-12-13T10:01:01Z", "Bash: ls"), "approve"))).await;
    assert_eq!((s, v["result"].as_str()), (StatusCode::BAD_GATEWAY, Some("uncertain")), "{v}");
    a.proxy.point(a.port);
    b.until("mbp's word on the expired answer comes", || crate::control::bindings::read_one(a.shared.lock().store.conn(), n).unwrap().is_some_and(|v| v["state"] == "stale")).await;
    assert_eq!(keys(&b, &block).len(), before, "nothing pressed late");
    assert!(keys(&b, &block).iter().all(|k| k["keys"] != json!(["1"])), "never an approve's key");
}
