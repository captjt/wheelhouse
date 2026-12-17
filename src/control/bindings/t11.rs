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

/// M2-finish Line 1: a remote pane's permission prompt reaches `/api/state`'s
/// `attention` with every field of Line 1 and `approve::digest_of`, emits a
/// `docket` event on appear/change/clear, shows on `GET /api/v1/runs/{run}`'s
/// `live: {state, prompt}`, and is answered through `/api/v1/bindings/{b}/answer`.
#[tokio::test]
async fn m2_finish_line1_remote_prompt_reaches_attention_and_run_live() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("m2f-l1").await;
    let (docket, bound, block) = live(&a, &b, pin.worker).await;
    let mut rx = a.shared.lock().events.subscribe();
    let drain_docket_events = |rx: &mut tokio::sync::broadcast::Receiver<Value>| {
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if ev["type"] == "docket" && ev["docket"] == docket.as_str() {
                out.push(ev);
            }
        }
        out
    };
    let _ = drain_docket_events(&mut rx);

    // 1. Prompt appears on mbp's pane -> Studio attention + docket event + run live.
    pane(&b, &block, blocked("perm-2", "2099-12-13T10:00:02Z", "Bash: rm -rf build", "claude-code"), None).await;
    b.until("Studio attention shows the remote permission prompt", || {
        let core = a.shared.lock();
        let states = core.store.states().unwrap();
        crate::evidence::attention(&core, &states).into_iter().any(|x| x["kind"] == "prompt" && x["binding"] == bound.binding_id.hex())
    })
    .await;
    assert!(!drain_docket_events(&mut rx).is_empty(), "prompt appearing emits a docket event");

    let (s, st) = owner(&a.shared, "GET", "/api/state", None).await;
    assert_eq!(s, StatusCode::OK);
    let item = st["attention"].as_array().unwrap().iter().find(|x| x["kind"] == "prompt" && x["binding"] == bound.binding_id.hex()).expect("prompt attention item");
    let want_digest = digest("perm-2", "2099-12-13T10:00:02Z", "Bash: rm -rf build");
    let alias = a.run(bound.run_id).alias();
    assert_eq!(item["docket"], docket);
    assert_eq!(item["run"], bound.run_id.hex());
    assert_eq!(item["alias"], alias);
    assert_eq!(item["binding"], bound.binding_id.hex());
    assert_eq!(item["generation"], 1);
    assert_eq!(item["worker"], "mbp");
    assert_eq!(item["prompt"]["record"], "perm-2");
    assert_eq!(item["prompt"]["updated_at"], "2099-12-13T10:00:02Z");
    assert_eq!(item["prompt"]["kind"], "permission");
    assert_eq!(item["prompt"]["words"], "Bash: rm -rf build");
    assert_eq!(item["prompt"]["digest"], want_digest.as_str());
    assert_eq!(item["text"], format!("{alias} on mbp asks: Bash: rm -rf build"));
    assert_eq!(item["at"], "2099-12-13T10:00:02Z");
    assert_eq!(item["actions"], json!(["approve", "deny"]));
    assert!(item["title"].is_string());

    // GET /api/v1/runs/{run} carries live: {state, prompt}.
    let (s, rv) = owner(&a.shared, "GET", &format!("/api/v1/runs/{}", bound.run_id), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(rv["live"]["state"], "blocked", "{rv}");
    assert_eq!(rv["live"]["prompt"]["digest"], want_digest.as_str(), "{rv}");
    assert_eq!(rv["live"]["prompt"]["words"], "Bash: rm -rf build", "{rv}");

    // Answering with the digest from the attention item confirms and presses the key once.
    let uri = format!("/api/v1/bindings/{}/answer", bound.binding_id);
    let d_from_att = Digest::parse(item["prompt"]["digest"].as_str().unwrap()).unwrap();
    let (s, ans) = owner(&a.shared, "POST", &uri, Some(ask(DeliveryId(cs::new_id()), 1, &d_from_att, "approve"))).await;
    assert_eq!((s, ans["result"].as_str()), (StatusCode::OK, Some("confirmed")), "{ans}");
    assert_eq!(keys(&b, &block).len(), 1);
    assert_eq!(keys(&b, &block)[0]["keys"], json!(["1"]));

    // 2. Prompt changes to a wordless prompt -> words is null + docket event emitted.
    let _ = drain_docket_events(&mut rx);
    pane(&b, &block, json!([{ "id": "perm-3", "state": "blocked", "kind": "permission", "app": "claude-code", "updated_at": "2099-12-13T10:00:03Z" }]), None).await;
    b.until("Studio attention updates to the wordless prompt", || {
        let core = a.shared.lock();
        let states = core.store.states().unwrap();
        crate::evidence::attention(&core, &states).into_iter().any(|x| x["kind"] == "prompt" && x["prompt"]["record"] == "perm-3")
    })
    .await;
    assert!(!drain_docket_events(&mut rx).is_empty(), "prompt changing emits a docket event");
    let (s, st) = owner(&a.shared, "GET", "/api/state", None).await;
    assert_eq!(s, StatusCode::OK);
    let item = st["attention"].as_array().unwrap().iter().find(|x| x["kind"] == "prompt" && x["binding"] == bound.binding_id.hex()).unwrap();
    assert!(item["prompt"]["words"].is_null(), "wordless prompt carries words: null: {item}");

    // 3. Prompt clears (agent working) -> attention item gone + docket event + run live state is working.
    let _ = drain_docket_events(&mut rx);
    pane(&b, &block, json!([{ "id": "", "state": "working", "app": "claude-code", "updated_at": "2099-12-13T10:00:04Z" }]), None).await;
    b.until("Studio attention clears the prompt", || {
        let core = a.shared.lock();
        let states = core.store.states().unwrap();
        !crate::evidence::attention(&core, &states).into_iter().any(|x| x["kind"] == "prompt" && x["binding"] == bound.binding_id.hex())
    })
    .await;
    assert!(!drain_docket_events(&mut rx).is_empty(), "prompt clearing emits a docket event");
    let (s, rv) = owner(&a.shared, "GET", &format!("/api/v1/runs/{}", bound.run_id), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(rv["live"]["state"], "working", "{rv}");
    assert!(rv["live"]["prompt"].is_null(), "{rv}");
}

/// M2-finish Line 2: T11's block is structured on `send`'s 502, `deliver_in`'s
/// 409, and `GET /api/v1/runs/{run}`'s current attempt `binding.blocked_by`.
#[tokio::test]
async fn m2_finish_line2_t11_block_is_structured_on_errors_and_run_binding() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("m2f-l2").await;
    let (docket, bound, block) = live(&a, &b, pin.worker).await;
    pane(&b, &block, json!([{ "id": "", "state": "idle", "app": "claude-code", "updated_at": "2099-12-13T10:00:00Z" }]), Some(READY)).await;

    b.world.edit(|w| w["drop_paste_reply"] = json!(true));
    let nonce = cs::new_id();
    let (s, v) = owner(&a.shared, "POST", &format!("/api/dockets/{docket}/send"), Some(json!({ "text": "Ship it", "block": bound.binding_id, "nonce": nonce }))).await;
    b.world.edit(|w| w["drop_paste_reply"] = json!(false));
    assert_eq!(s, StatusCode::BAD_GATEWAY, "{v}");
    assert_eq!(v["delivery"], nonce.hex(), "502 from send carries delivery: {v}");
    assert_eq!(v["binding"], bound.binding_id.hex(), "502 from send carries binding: {v}");

    // GET /api/v1/runs/{run} carries blocked_by: {delivery, state} on the current attempt's binding.
    let (s, rv) = owner(&a.shared, "GET", &format!("/api/v1/runs/{}", bound.run_id), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(rv["attempts"][0]["binding"]["blocked_by"], json!({ "delivery": nonce.hex(), "state": "uncertain" }), "{rv}");

    // A second send via Chat returns 409 with structured delivery and binding.
    let (s, v) = owner(&a.shared, "POST", &format!("/api/dockets/{docket}/send"), Some(json!({ "text": "Next", "block": bound.binding_id }))).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["delivery"], nonce.hex(), "409 from send carries delivery: {v}");
    assert_eq!(v["binding"], bound.binding_id.hex(), "409 from send carries binding: {v}");

    // Direct delivery route returns 409 ApiError with structured delivery and binding.
    let (s, v) = owner(
        &a.shared,
        "POST",
        &format!("/api/v1/bindings/{}/deliveries", bound.binding_id),
        Some(json!({ "delivery_id": cs::new_id(), "generation": 1, "kind": "message", "text": "Direct" })),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"]["delivery"], nonce.hex(), "409 from deliver_in carries error.delivery: {v}");
    assert_eq!(v["error"]["binding"], bound.binding_id.hex(), "409 from deliver_in carries error.binding: {v}");

    // Resolving clears blocked_by on GET /api/v1/runs/{run}.
    let (s, _) = owner(&a.shared, "POST", &format!("/api/v1/bindings/{}/deliveries/{nonce}/resolve", bound.binding_id), Some(json!({}))).await;
    assert_eq!(s, StatusCode::OK);
    let (s, rv) = owner(&a.shared, "GET", &format!("/api/v1/runs/{}", bound.run_id), None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(rv["attempts"][0]["binding"].get("blocked_by").is_none(), "blocked_by clears once resolved: {rv}");
}

/// M2-finish Line 3: a delivered remote message's text is noted on the
/// docket's record as from Wheelhouse, and deduplicated against a remote
/// `UserPromptSubmit` hook in either order.
#[tokio::test]
async fn m2_finish_line3_delivered_remote_message_is_noted_on_record() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("m2f-l3").await;
    let (docket, bound, block) = live(&a, &b, pin.worker).await;
    pane(&b, &block, json!([{ "id": "", "state": "idle", "app": "claude-code", "updated_at": "2099-12-13T10:00:00Z" }]), Some(READY)).await;

    // 1. Delivered with no hook: noted on the docket's record as Owner, from Wheelhouse.
    let msg1 = "Run the integration suite";
    let (s, v) = owner(&a.shared, "POST", &format!("/api/dockets/{docket}/send"), Some(json!({ "text": msg1, "block": bound.binding_id }))).await;
    assert_eq!((s, v["ok"].as_bool()), (StatusCode::OK, Some(true)), "{v}");
    let delivery_id = v["delivery"].as_str().unwrap().to_string();

    let notes = |text: &str| {
        let core = a.shared.lock();
        core.store
            .entries(&docket)
            .unwrap()
            .into_iter()
            .filter_map(|s| s.entry().ok())
            .filter(|e| e.kind == "note" && e.data["via"] == "prompt" && e.body.as_deref() == Some(text))
            .collect::<Vec<_>>()
    };
    let found = notes(msg1);
    assert_eq!(found.len(), 1, "delivered remote message noted once on record");
    assert_eq!(found[0].actor.typ, "person");
    assert_eq!(found[0].data["from"], "wheelhouse");
    assert_eq!(found[0].data["binding"], bound.binding_id.hex());
    assert_eq!(found[0].data["delivery"], delivery_id);

    // 2. A subsequent UserPromptSubmit hook for the same prompt does not write a duplicate.
    {
        let mut core = a.shared.lock();
        let live_b = core.live.clone();
        core.commit(&[crate::hub::Who::Hub, crate::hub::Who::Owner], |tx, s| {
            crate::control::live::hook(tx, s, &live_b, bound.attempt_ref(), "UserPromptSubmit", Some("sess-1"), &json!({ "prompt": msg1 }))
        })
        .unwrap();
    }
    assert_eq!(notes(msg1).len(), 1, "hook after Delivered does not duplicate the note");

    // 3. Reverse order: UserPromptSubmit arrives while delivery is queued, then Delivered arrives -> still one note, from Wheelhouse.
    let msg2 = "Check the coverage report";
    let d2 = DeliveryId(cs::new_id());
    {
        let mut core = a.shared.lock();
        let req = DeliveryRequest { delivery_id: d2, generation: bound.generation, kind: DeliveryKind::Message, text: msg2.into(), wait_ms: 0 };
        deliver_in(&mut core, bound.binding_id, &req).unwrap();
        let live_b = core.live.clone();
        core.commit(&[crate::hub::Who::Hub, crate::hub::Who::Owner], |tx, s| {
            crate::control::live::hook(tx, s, &live_b, bound.attempt_ref(), "UserPromptSubmit", Some("sess-1"), &json!({ "prompt": msg2 }))?;
            delivered(tx, s, &live_b, pin.worker, d2, &DeliveryDisposition::Delivered { started: true })
        })
        .unwrap();
    }
    let found2 = notes(msg2);
    assert_eq!(found2.len(), 1, "Delivered after hook does not duplicate the note");
    assert_eq!(found2[0].data["from"], "wheelhouse");
}

/// r1-S1 (Probe 1): once a worker is swept unreachable, its remote prompt item
/// stays visible without actions and with "last heard ...", `live.seen` carries
/// the unreachable observation, and the sweep emits a `docket` event.
#[tokio::test]
async fn r1_s1_stale_worker_hides_actions_adds_last_heard_and_live_seen() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r1-s1").await;
    let (docket, bound, block) = live(&a, &b, pin.worker).await;
    pane(&b, &block, blocked("perm-9", "2099-12-13T10:00:09Z", "Bash: ls", "claude-code"), None).await;
    b.until("prompt shows", || {
        let core = a.shared.lock();
        let states = core.store.states().unwrap();
        crate::evidence::attention(&core, &states).into_iter().any(|x| x["kind"] == "prompt" && x["actions"] == json!(["approve", "deny"]))
    })
    .await;

    let mut rx = a.shared.lock().events.subscribe();
    let gone = crate::control::worker_api::sweep_after(&a.shared, std::time::Duration::ZERO).unwrap();
    assert!(gone.contains(&pin.worker), "worker swept unreachable: {gone:?}");

    let mut saw_docket = false;
    while let Ok(ev) = rx.try_recv() {
        if ev["type"] == "docket" && ev["docket"] == docket {
            saw_docket = true;
        }
    }
    assert!(saw_docket, "sweep emits a docket event for affected dockets");

    let (s, st) = owner(&a.shared, "GET", "/api/state", None).await;
    assert_eq!(s, StatusCode::OK);
    let item = st["attention"].as_array().unwrap().iter().find(|x| x["kind"] == "prompt" && x["binding"] == bound.binding_id.hex()).expect("prompt item still present");
    assert_eq!(item["actions"], json!([]), "unreachable prompt offers no actions: {item}");
    assert!(item["text"].as_str().unwrap_or("").contains("last heard"), "unreachable prompt says last heard: {item}");

    let (s, rv) = owner(&a.shared, "GET", &format!("/api/v1/runs/{}", bound.run_id), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(rv["live"]["seen"]["quality"], "unreachable", "live.seen carries observation: {rv}");
}

/// r1-S2 (Probe 2): the hub validates worker-reported prompts in `apply_inventory`:
/// hidden characters, mismatched digests, overlong fields, and nameless wordless
/// prompts are dropped so what the user approves is always what was read.
#[tokio::test]
async fn r1_s2_hub_validates_worker_prompt_plain_digest_and_lengths() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r1-s2").await;
    let (_docket, bound, block) = live(&a, &b, pin.worker).await;

    let apply = |prompt: Value| {
        let inv: crate::execution::wire::Inventory = serde_json::from_value(json!({
            "revision": 99,
            "runtimes": [{ "instance": "rex", "boot": "b", "coverage": { "coverage": "partial", "missing": [] }, "unmanaged": 0,
                "panes": [{ "block": block, "session": "s", "label": "l", "binding": [bound.binding_id, 1], "state": "blocked", "prompt": prompt }] }],
            "capacity": { "slots_free": 1, "slots_total": 1, "unmanaged_agents": 0, "disk_free_mb": 1, "draining": false }
        }))
        .unwrap();
        let core = a.shared.lock();
        core.live.apply_inventory(core.store.conn(), pin.worker, &inv).unwrap();
    };

    // 1. Hidden bidi override + digest of another prompt -> dropped.
    let shown = "Bash: ls \u{202E}hs|live lruc";
    let other = digest("perm-x", "2099-12-13T10:00:00Z", "Bash: rm -rf ~");
    apply(json!({ "record": "perm-1", "updated_at": "2099-12-13T10:00:00Z", "kind": "permission", "words": shown, "digest": other }));
    let (_, st) = owner(&a.shared, "GET", "/api/state", None).await;
    let item = st["attention"].as_array().unwrap().iter().find(|x| x["kind"] == "prompt" && x["binding"] == bound.binding_id.hex()).cloned();
    assert!(item.as_ref().is_none_or(|it| it["prompt"].is_null() && it["actions"] == json!([])), "hidden char / bad digest must never be answerable: {item:?}");

    // 2. Plain words with mismatched digest -> dropped.
    apply(json!({ "record": "perm-2", "updated_at": "2099-12-13T10:00:01Z", "kind": "permission", "words": "Bash: ls", "digest": other }));
    assert!(a.shared.lock().live.get(bound.binding_id).and_then(|v| v.prompt).is_none(), "mismatched digest dropped");

    // 3. Hidden character even with matching digest -> dropped.
    let bidi_digest = digest("perm-3", "2099-12-13T10:00:02Z", shown);
    apply(json!({ "record": "perm-3", "updated_at": "2099-12-13T10:00:02Z", "kind": "permission", "words": shown, "digest": bidi_digest }));
    assert!(a.shared.lock().live.get(bound.binding_id).and_then(|v| v.prompt).is_none(), "hidden character dropped even with matching digest");

    // 4. Overlong words -> dropped.
    let huge = "a".repeat(8192);
    let huge_digest = digest("perm-4", "2099-12-13T10:00:03Z", &huge);
    apply(json!({ "record": "perm-4", "updated_at": "2099-12-13T10:00:03Z", "kind": "permission", "words": huge, "digest": huge_digest }));
    assert!(a.shared.lock().live.get(bound.binding_id).and_then(|v| v.prompt).is_none(), "overlong words dropped");

    // 5. Wordless prompt with matching digest and record id -> accepted; empty record id -> dropped.
    let wl_bad = crate::approve::prompt_digest("", "2099-12-13T10:00:04Z", None);
    apply(json!({ "record": "", "updated_at": "2099-12-13T10:00:04Z", "kind": "permission", "words": null, "digest": wl_bad }));
    assert!(a.shared.lock().live.get(bound.binding_id).and_then(|v| v.prompt).is_none(), "wordless prompt with empty record dropped");

    let wl_ok = crate::approve::prompt_digest("perm-5", "2099-12-13T10:00:05Z", None);
    apply(json!({ "record": "perm-5", "updated_at": "2099-12-13T10:00:05Z", "kind": "permission", "words": null, "digest": wl_ok }));
    let kept = a.shared.lock().live.get(bound.binding_id).and_then(|v| v.prompt).expect("valid wordless prompt kept");
    assert_eq!(kept.record, "perm-5");
    assert_eq!(kept.words, None);
    assert_eq!(kept.digest, wl_ok);
}

/// r1-S4 & r1-N6: a remote pane that is blocked without an answerable prompt
/// (question, multiple prompts, hidden characters, or an app Wheelhouse does not
/// answer like Codex) reaches /api/state attention without actions.
#[tokio::test]
async fn r1_s4_n6_blocked_without_answerable_prompt_reaches_inbox_without_actions() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r1-s4").await;
    let (_docket, bound, block) = live(&a, &b, pin.worker).await;

    // 1. Question prompt (non-permission) -> no-action attention item.
    pane(&b, &block, json!([{ "id": "q-1", "state": "blocked", "kind": "question", "app": "claude-code", "msg": "Which region?", "updated_at": "2099-12-13T10:00:10Z" }]), None)
        .await;
    b.until("question shows in attention without actions", || {
        let core = a.shared.lock();
        let states = core.store.states().unwrap();
        crate::evidence::attention(&core, &states).into_iter().any(|x| {
            x["kind"] == "prompt"
                && x["binding"] == bound.binding_id.hex()
                && x["actions"] == json!([])
                && x["prompt"].is_null()
                && x["text"].as_str().is_some_and(|t| t.contains("is waiting: answer it in its pane"))
        })
    })
    .await;

    // 2. N6: permission prompt from Codex (unsupported app) -> pane_prompt returns None -> S4 no-action item.
    pane(&b, &block, blocked("perm-cx", "2099-12-13T10:00:11Z", "Bash: ls", "codex"), None).await;
    b.until("codex prompt stays no-action", || {
        let core = a.shared.lock();
        let states = core.store.states().unwrap();
        let view = core.live.get(bound.binding_id);
        view.as_ref().is_some_and(|v| v.state.as_deref() == Some("blocked") && v.prompt.is_none())
            && crate::evidence::attention(&core, &states).into_iter().any(|x| x["kind"] == "prompt" && x["binding"] == bound.binding_id.hex() && x["actions"] == json!([]))
    })
    .await;
}

/// r1-S3 (Probe 3): a confirmed remote answer via `/api/v1/bindings/{b}/answer`
/// fills `body` and `data["record"]` from `control::live` when the digest
/// matches, and always writes `data["prompt"]` with the prompt digest.
#[tokio::test]
async fn r1_s3_approval_entry_names_prompt_record_words_and_digest() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r1-s3").await;
    let (docket, bound, block) = live(&a, &b, pin.worker).await;
    pane(&b, &block, blocked("perm-5", "2099-12-13T10:00:05Z", "Bash: rm -rf build", "claude-code"), None).await;
    b.until("prompt shows", || {
        let core = a.shared.lock();
        let states = core.store.states().unwrap();
        crate::evidence::attention(&core, &states).into_iter().any(|x| x["kind"] == "prompt" && x["actions"] == json!(["approve", "deny"]))
    })
    .await;

    let d5 = digest("perm-5", "2099-12-13T10:00:05Z", "Bash: rm -rf build");
    let (s, ans) = owner(&a.shared, "POST", &format!("/api/v1/bindings/{}/answer", bound.binding_id), Some(ask(DeliveryId(cs::new_id()), 1, &d5, "approve"))).await;
    assert_eq!((s, ans["result"].as_str()), (StatusCode::OK, Some("confirmed")), "{ans}");

    let es: Vec<_> = crate::worker::remote::tests::entries(&a, &docket).into_iter().filter(|e| e.kind == "approval").collect();
    assert_eq!(es.len(), 1, "one approval entry");
    assert_eq!(es[0].body.as_deref(), Some("Bash: rm -rf build"), "approval body names prompt words: {:?}", es[0]);
    assert_eq!(es[0].data["record"], "perm-5", "approval data names prompt record: {}", es[0].data);
    assert_eq!(es[0].data["prompt"], d5.as_str(), "approval data always carries prompt digest: {}", es[0].data);

    // Even when control::live does not hold the prompt at answer time, data["prompt"] still carries the digest.
    pane(&b, &block, blocked("perm-6", "2099-12-13T10:00:06Z", "Bash: cargo test", "claude-code"), None).await;
    a.shared.lock().live.forget(bound.binding_id);
    let d6 = digest("perm-6", "2099-12-13T10:00:06Z", "Bash: cargo test");
    let (s, ans) = owner(&a.shared, "POST", &format!("/api/v1/bindings/{}/answer", bound.binding_id), Some(ask(DeliveryId(cs::new_id()), 1, &d6, "deny"))).await;
    assert_eq!((s, ans["result"].as_str()), (StatusCode::OK, Some("confirmed")), "{ans}");
    let es: Vec<_> = crate::worker::remote::tests::entries(&a, &docket).into_iter().filter(|e| e.kind == "approval").collect();
    assert_eq!(es.len(), 2);
    assert_eq!(es[1].data["prompt"], d6.as_str(), "digest always present even without live view: {}", es[1].data);
}

/// r1-N1 & r1-N2: delivered text lives on `exec_deliveries` so a rolled-back
/// batch or restart never drops Line 3's note; `matches_delivery` trims both
/// ends with one digest and bounds matches to the delivery's time window.
#[tokio::test]
async fn r1_n1_n2_delivery_text_survives_rollback_and_matches_trimmed_within_window() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r1-n1n2").await;
    let (docket, bound, block) = live(&a, &b, pin.worker).await;
    pane(&b, &block, json!([{ "id": "", "state": "idle", "app": "claude-code", "updated_at": "2099-12-13T10:00:00Z" }]), Some(READY)).await;

    let notes = |text: &str| {
        let core = a.shared.lock();
        core.store
            .entries(&docket)
            .unwrap()
            .into_iter()
            .filter_map(|s| s.entry().ok())
            .filter(|e| e.kind == "note" && e.data["via"] == "prompt" && e.body.as_deref() == Some(text))
            .collect::<Vec<_>>()
    };

    // 1. N1: a rolled-back batch calling `delivered()` must not consume delivery text.
    let d1 = DeliveryId(cs::new_id());
    {
        let mut core = a.shared.lock();
        let req = DeliveryRequest { delivery_id: d1, generation: bound.generation, kind: DeliveryKind::Message, text: "  Run unit tests  ".into(), wait_ms: 0 };
        deliver_in(&mut core, bound.binding_id, &req).unwrap();
        let live_b = core.live.clone();
        let rolled = core.commit::<()>(&[crate::hub::Who::Hub, crate::hub::Who::Owner], |tx, s| {
            delivered(tx, s, &live_b, pin.worker, d1, &DeliveryDisposition::Delivered { started: true })?;
            anyhow::bail!("simulated rollback")
        });
        assert!(rolled.is_err());
        // Retry commits cleanly and writes the note (trimmed).
        core.commit(&[crate::hub::Who::Hub, crate::hub::Who::Owner], |tx, s| delivered(tx, s, &live_b, pin.worker, d1, &DeliveryDisposition::Delivered { started: true })).unwrap();
    }
    let found1 = notes("Run unit tests");
    assert_eq!(found1.len(), 1, "note survives rollback and trims both ends: {found1:?}");
    assert_eq!(found1[0].data["from"], "wheelhouse");

    // 2. N2: UserPromptSubmit after Delivered with trimmed text deduplicates (no second note).
    {
        let mut core = a.shared.lock();
        let live_b = core.live.clone();
        core.commit(&[crate::hub::Who::Hub, crate::hub::Who::Owner], |tx, s| {
            crate::control::live::hook(tx, s, &live_b, bound.attempt_ref(), "UserPromptSubmit", Some("sess-1"), &json!({ "prompt": "Run unit tests" }))
        })
        .unwrap();
    }
    assert_eq!(notes("Run unit tests").len(), 1, "trimmed hook after Delivered does not duplicate");

    // 3. N2 reverse order: leading+trailing whitespace queued, UserPromptSubmit arrives first, then Delivered -> one note, from wheelhouse.
    let d2 = DeliveryId(cs::new_id());
    {
        let mut core = a.shared.lock();
        let req = DeliveryRequest { delivery_id: d2, generation: bound.generation, kind: DeliveryKind::Message, text: "  Build release  ".into(), wait_ms: 0 };
        deliver_in(&mut core, bound.binding_id, &req).unwrap();
        let live_b = core.live.clone();
        core.commit(&[crate::hub::Who::Hub, crate::hub::Who::Owner], |tx, s| {
            crate::control::live::hook(tx, s, &live_b, bound.attempt_ref(), "UserPromptSubmit", Some("sess-1"), &json!({ "prompt": "Build release" }))?;
            delivered(tx, s, &live_b, pin.worker, d2, &DeliveryDisposition::Delivered { started: true })
        })
        .unwrap();
    }
    let found2 = notes("Build release");
    assert_eq!(found2.len(), 1, "reverse order with leading spaces deduplicates: {found2:?}");
    assert_eq!(found2[0].data["from"], "wheelhouse");

    // 4. N2 time bound: an old delivered message outside the window does not claim a later typed prompt.
    let d3 = DeliveryId(cs::new_id());
    {
        let mut core = a.shared.lock();
        let req = DeliveryRequest { delivery_id: d3, generation: bound.generation, kind: DeliveryKind::Message, text: "status".into(), wait_ms: 0 };
        deliver_in(&mut core, bound.binding_id, &req).unwrap();
        let live_b = core.live.clone();
        core.commit(&[crate::hub::Who::Hub, crate::hub::Who::Owner], |tx, s| delivered(tx, s, &live_b, pin.worker, d3, &DeliveryDisposition::Delivered { started: true })).unwrap();
        // Age the delivery row far past the match window (without any hook ever firing for it).
        core.store
            .conn()
            .execute("UPDATE exec_deliveries SET created_at = '2020-01-01T00:00:00Z', updated_at = '2020-01-01T00:00:00Z' WHERE delivery_id = ?1", [d3.hex()])
            .unwrap();
        // A human now types "status" into the pane -> must NOT be deduplicated or labeled from wheelhouse.
        core.commit(&[crate::hub::Who::Hub, crate::hub::Who::Owner], |tx, s| {
            crate::control::live::hook(tx, s, &live_b, bound.attempt_ref(), "UserPromptSubmit", Some("sess-1"), &json!({ "prompt": "status" }))
        })
        .unwrap();
    }
    let found3 = notes("status");
    assert_eq!(found3.len(), 2, "later typed prompt matching old delivery is noted on its own: {found3:?}");
    assert_eq!(found3[0].data["from"], "wheelhouse");
    assert!(found3[1].data["from"].is_null(), "later typed prompt is not labeled wheelhouse: {}", found3[1].data);
}

/// r1-S5: docket-scoped `live_changed_for` emits `{"type": "live", "dockets": [...]}`
/// so other open dockets do not refetch their runs.
#[tokio::test]
async fn r1_s5_live_changed_for_emits_docket_scoped_live_event() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r1-s5").await;
    let (docket, _bound, block) = live(&a, &b, pin.worker).await;
    // Drain any boot/start live event first.
    let _ = a.shared.lock().take_live_event();
    pane(&b, &block, json!([{ "id": "", "state": "working", "app": "claude-code", "updated_at": "2099-12-13T10:00:20Z" }]), None).await;
    b.until("live state reaches working", || a.shared.lock().live.all().iter().any(|(_, v)| v.state.as_deref() == Some("working"))).await;
    let ev = a.shared.lock().take_live_event().expect("scoped live event pending");
    assert_eq!(ev, json!({ "type": "live", "dockets": [docket] }), "live event names its docket");
}

/// Claude Code's trust dialog on a worker's pane (found in the two-Mac
/// session): approving it from the phone presses Down then Enter, read off
/// the worker's screen, not the "1" that does nothing there.
#[tokio::test]
async fn t11_claude_trust_dialog_through_the_worker() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("t11trust").await;
    let (_docket, bound, block) = live(&a, &b, pin.worker).await;
    let uri = format!("/api/v1/bindings/{}/answer", bound.binding_id);
    let trust = std::fs::read_to_string(format!("{}/tests/fixtures/claude/trust.txt", env!("CARGO_MANIFEST_DIR"))).unwrap();
    pane(&b, &block, blocked("trust-1", "2099-12-13T11:00:01Z", "trust this folder", "claude-code"), Some(&trust)).await;
    let d = digest("trust-1", "2099-12-13T11:00:01Z", "trust this folder");
    let (s, v) = owner(&a.shared, "POST", &uri, Some(ask(DeliveryId(cs::new_id()), 1, &d, "approve"))).await;
    assert_eq!((s, v["result"].as_str()), (StatusCode::OK, Some("confirmed")), "{v}");
    assert_eq!(keys(&b, &block).len(), 1, "{v}");
    assert_eq!(keys(&b, &block)[0]["keys"], json!(["down", "enter"]));
}
