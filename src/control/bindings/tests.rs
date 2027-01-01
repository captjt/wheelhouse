//! Live input by binding on the control plane (T11's control-plane half), with stand-in workers that
//! speak `/worker/v1` over the hub's own router: two workers with the same
//! pane label and block each get only their own input; a stale generation
//! and a stale push are refused with nothing queued; a replay is the first
//! answer; a worker that's away keeps nothing; a command not taken in time
//! can only come back stale; unclear input blocks more typing until it's
//! resolved; an agent whose prompts aren't answered is `unavailable`.

use super::*;
use crate::control::accept;
use crate::control::admit::tests::{spec_a, submission};
use crate::control::worker_api::tests::{Caller, exchange_body, hub, register_http, send as call};
use crate::execution::ids::{AttemptRef, BootId, CorrelationId, EventId, OfferId, RunId};
use crate::execution::spec::{AgentApp, Placement, RoleKind, RoleSpec, Target};
use crate::execution::state::{ActivationMode, RunStatus};
use crate::execution::wire::{EventBody, ExchangeResponse, Stream, Welcome, WireCommand, WireEvent};
use crate::record::keys::Key;
use axum::body::Body;
use axum::http::Request;

fn key(n: u8) -> Key {
    Key::from_seed("worker", &[n; 32]).unwrap()
}

/// A stand-in worker: enrolled and registered over the router.
pub(crate) struct Stand {
    pub c: Caller,
    w: Welcome,
    acked: u64,
    seq: HashMap<AttemptRef, u64>,
}

impl Stand {
    pub(crate) async fn new(shared: &Shared, label: &str, n: u8, instance: &str) -> Stand {
        let c = Caller::new(shared, label, key(n));
        let w = register_http(shared, &c, BootId(cs::new_id()), instance).await;
        Stand { c, w, acked: 0, seq: HashMap::new() }
    }

    /// One exchange: `events` sent, the commands it hands back (acknowledged next time).
    pub(crate) async fn exchange(&mut self, shared: &Shared, events: Vec<WireEvent>) -> Vec<WireCommand> {
        let body = exchange_body(&self.w.header, self.acked, events, 0);
        let (status, _, bytes) = call(shared, self.c.request("POST", "/worker/v1/exchange", &body)).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
        let r: ExchangeResponse = serde_json::from_slice(&bytes).unwrap();
        if let Some(m) = r.commands.iter().map(|c| c.cmd_seq).max() {
            self.acked = self.acked.max(m);
        }
        r.commands
    }

    /// Its `Delivered` for `id`, next on `a`'s stream.
    pub(crate) fn delivered(&mut self, a: AttemptRef, id: DeliveryId, d: DeliveryDisposition) -> WireEvent {
        let seq = self.seq.entry(a).or_insert(0);
        *seq += 1;
        let bytes = serde_json::to_string(&EventBody::Delivered { delivery: id, disposition: d }).unwrap();
        WireEvent { stream: Stream::Attempt { attempt: a }, seq: *seq, event: EventId(cs::new_id()), lane: Lane::Input, digest: Digest::of(bytes.as_bytes()), bytes }
    }
}

/// A run on worker `w`, Running remotely, its binding live in pane `block`
/// named `label` on Rex `instance`: (run, binding, docket). `on`: an open
/// docket to add it to, as a reviewer.
pub(crate) fn running(shared: &Shared, w: WorkerId, app: AgentApp, label: &str, block: &str, instance: &str, on: Option<&str>) -> (RunId, BindingId, String) {
    let mut core = shared.lock();
    let mut spec = spec_a();
    spec.agent.app = app;
    spec.placement = Placement::Pin { worker: w, requires: Default::default() };
    if let Some(d) = on {
        spec.target = Target::Docket { docket: d.into() };
        spec.role = RoleSpec { kind: RoleKind::Reviewer, instance: Some(format!("r-{label}")), label: None, round: None };
    }
    let acc = accept::submit_in(&mut core, &submission(spec, &cs::new_id().hex())).unwrap();
    let at = crate::time::now_ms();
    let c = core.store.conn();
    let me = AttemptRef { run: acc.run, n: 1 };
    cs::insert_attempt(
        c,
        &cs::NewAttempt {
            run_id: acc.run,
            n: 1,
            worker_id: w,
            kind: AttemptKind::Remote,
            phase: AttemptPhase::Running,
            offer_id: Some(OfferId(cs::new_id())),
            workspace_key: Some(&format!("folder:{w}:/w/{}", acc.run)),
            placement: None,
            at: &at,
        },
    )
    .unwrap();
    let r = cs::run(c, acc.run).unwrap().unwrap();
    let mut now = r.clone();
    now.status = RunStatus::Running;
    now.current_n = Some(1);
    cs::put_run(c, &r, &now, &at).unwrap();
    let b = BindingId(cs::new_id());
    cs::insert_binding(
        c,
        &cs::NewBinding {
            binding_id: b,
            attempt: me,
            generation: 1,
            worker_id: w,
            instance,
            session: Some("session:1"),
            window: None,
            block: Some(block),
            label,
            agent_session: None,
            activation: ActivationMode::Required,
            correlation: Some(CorrelationId(cs::new_id())),
            state: BindingState::Live,
            at: &at,
        },
    )
    .unwrap();
    (acc.run, b, acc.docket)
}

/// An owner's call on the router: its status and JSON body.
pub(crate) async fn owner(shared: &Shared, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "127.0.0.1:7500")
        .header("x-wheelhouse", "1")
        .header("content-type", "application/json")
        .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
        .unwrap();
    let (s, _, bytes) = call(shared, req).await;
    (s, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn message(id: DeliveryId, generation: u32, text: &str) -> Value {
    json!({ "delivery_id": id, "generation": generation, "kind": "message", "text": text })
}

/// The prompt "Bash: ls" in record `perm-1`, reported at `at`.
pub(crate) fn prompt(at: &str) -> Digest {
    crate::approve::prompt_digest("perm-1", at, Some(crate::approve::prompt_sha256("Bash: ls").as_str()))
}

fn input_commands(shared: &Shared, w: WorkerId) -> Vec<WireCommand> {
    cs::outbox_pending(shared.lock().store.conn(), &cs::worker_principal(w)).unwrap().into_iter().filter(|c| c.lane == Lane::Input).collect()
}

fn state(shared: &Shared, id: DeliveryId) -> String {
    read_one(shared.lock().store.conn(), id).unwrap().unwrap()["state"].as_str().unwrap().to_string()
}

/// A short answer wait for the tests that let one run out.
pub(crate) struct Wait;

impl Wait {
    pub(crate) fn set(ms: u64) -> Wait {
        TEST_ANSWER_WAIT_MS.with(|t| t.set(ms));
        Wait
    }
}

impl Drop for Wait {
    fn drop(&mut self) {
        TEST_ANSWER_WAIT_MS.with(|t| t.set(0));
    }
}

/// T11, "two workers share pane labels": mbp's and mini's agents are both
/// `D-7`, both in a pane numbered `block:1`. A message to mini's binding
/// reaches mini's exchange alone; an answer to mbp's reaches mbp's alone;
/// mini can't settle mbp's answer, only mbp can; the approval is on mbp's
/// run's docket. A docket's pane-keyed routes name a remote agent by its
/// binding, never by `block:1`, which both Macs have.
#[tokio::test]
async fn two_workers_with_one_pane_label_each_get_only_their_own_input() {
    let shared = hub();
    let mut b = Stand::new(&shared, "mbp", 1, "host-mbp").await;
    let mut c = Stand::new(&shared, "mini", 2, "host-mini").await;
    let (rb, bb, db) = running(&shared, b.c.worker, AgentApp::ClaudeCode, "D-7", "block:1", "host-mbp", None);
    let (rc, bc, dc) = running(&shared, c.c.worker, AgentApp::ClaudeCode, "D-7", "block:1", "host-mini", None);
    // A message to mini's agent: mini's alone.
    let m = DeliveryId(cs::new_id());
    let (s, v) = owner(&shared, "POST", &format!("/api/v1/bindings/{bc}/deliveries"), Some(message(m, 1, "Run the tests again"))).await;
    assert_eq!((s, v["state"].as_str()), (StatusCode::ACCEPTED, Some("queued")), "{v}");
    assert!(b.exchange(&shared, vec![]).await.is_empty(), "mbp gets nothing of mini's");
    let got = c.exchange(&shared, vec![]).await;
    assert!(matches!(&got[..], [WireCommand { body: Command::Deliver(d), .. }] if d.binding == bc && d.delivery == m && d.text == "Run the tests again"), "{got:?}");
    // An answer to mbp's: mbp's alone, and only mbp settles it.
    let nonce = DeliveryId(cs::new_id());
    let sh = shared.clone();
    let tap = tokio::spawn(async move {
        owner(&sh, "POST", &format!("/api/v1/bindings/{bb}/answer"), Some(json!({ "nonce": nonce, "generation": 1, "prompt": prompt("t1"), "choice": "approve" }))).await
    });
    let mut asked = Vec::new();
    for _ in 0..100 {
        asked = b.exchange(&shared, vec![]).await;
        if !asked.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(matches!(&asked[..], [WireCommand { body: Command::Answer(a), .. }] if a.binding == bb && a.nonce == nonce && a.prompt == prompt("t1")), "{asked:?}");
    assert!(c.exchange(&shared, vec![]).await.is_empty(), "mini gets nothing of mbp's");
    // mini claims mbp's answer on its own attempt: nothing changes.
    let wrong = c.delivered(AttemptRef { run: rc, n: 1 }, nonce, DeliveryDisposition::Delivered { started: true });
    c.exchange(&shared, vec![wrong]).await;
    assert_eq!(state(&shared, nonce), "queued", "only the binding's own worker settles it");
    let right = b.delivered(AttemptRef { run: rb, n: 1 }, nonce, DeliveryDisposition::Delivered { started: true });
    b.exchange(&shared, vec![right]).await;
    let (s, v) = tap.await.unwrap();
    assert_eq!((s, v["result"].as_str(), v["cleared"].as_bool()), (StatusCode::OK, Some("confirmed"), Some(true)), "{v}");
    let approvals = |d: &str| crate::control::admit::tests::entries(&shared.lock(), d).into_iter().filter(|e| e.kind == "approval").collect::<Vec<_>>();
    let on_b = approvals(&db);
    assert_eq!(on_b.len(), 1, "one approval, on mbp's run's docket");
    assert_eq!((on_b[0].data["decision"].as_str(), on_b[0].data["worker"].as_str()), (Some("approve"), Some("mbp")));
    assert_eq!(on_b[0].data["binding"], json!(bb));
    assert!(approvals(&dc).is_empty());
    // A docket's own routes name a remote agent by its binding, and only its own.
    let core = shared.lock();
    assert_eq!(remote_on(&core, &db, Some(&bb.hex())).unwrap().map(|x| x.binding_id), Some(bb));
    assert_eq!(remote_on(&core, &db, Some(&bc.hex())).unwrap(), None, "mini's binding isn't on mbp's docket");
    assert_eq!(remote_on(&core, &dc, Some(&bc.hex())).unwrap().map(|x| x.binding_id), Some(bc));
    assert_eq!(remote_on(&core, &db, Some("block:1")).unwrap(), None, "a block is this hub's own pane, never a guess at another Mac's");
    assert_eq!(remote_on(&core, &db, None).unwrap().map(|x| x.binding_id), Some(bb), "its one remote agent");
}

/// Two of one docket's agents with one pane number (two Macs number their
/// panes alike): the pane-keyed routes never guess. A block is this hub's
/// own pane; named by its binding, each is its own; with none named, the
/// docket has two, and that's refused.
#[tokio::test]
async fn one_dockets_two_agents_with_one_pane_number_are_never_guessed() {
    let shared = hub();
    let b = Stand::new(&shared, "mbp", 1, "host-mbp").await;
    let c = Stand::new(&shared, "mini", 2, "host-mini").await;
    let (_, bb, d) = running(&shared, b.c.worker, AgentApp::ClaudeCode, "D-7", "block:1", "host-mbp", None);
    let (_, bc, _) = running(&shared, c.c.worker, AgentApp::ClaudeCode, "D-7-2", "block:1", "host-mini", Some(&d));
    let core = shared.lock();
    assert_eq!(remote_on(&core, &d, Some("block:1")).unwrap(), None);
    assert!(remote_on(&core, &d, None).unwrap_err().contains("more than one Mac"));
    assert_eq!(remote_on(&core, &d, Some(&bb.hex())).unwrap().map(|x| x.binding_id), Some(bb));
    assert_eq!(remote_on(&core, &d, Some(&bc.hex())).unwrap().map(|x| x.binding_id), Some(bc));
    assert_eq!(remote_on(&core, &d, Some("block:9")).unwrap(), None, "no remote agent there: the docket's own path");
}

/// T11, "a generation is reused, and a push is stale": a delivery or an
/// answer naming another generation is 409 with nothing queued; once the
/// binding moves on (a new agent session, A29), a push for the old one is
/// refused the same way; a replay of an answer made at the old generation
/// is its first result, and nothing is sent again.
#[tokio::test]
async fn a_stale_generation_or_push_is_refused_and_a_replay_sends_nothing() {
    let shared = hub();
    let mut b = Stand::new(&shared, "mbp", 1, "host-mbp").await;
    let (run, bb, _) = running(&shared, b.c.worker, AgentApp::ClaudeCode, "D-7", "block:1", "host-mbp", None);
    let (s, v) = owner(&shared, "POST", &format!("/api/v1/bindings/{bb}/deliveries"), Some(message(DeliveryId(cs::new_id()), 2, "hi"))).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("stale_revision")), "{v}");
    let ask = |nonce: DeliveryId, generation: u32| json!({ "nonce": nonce, "generation": generation, "prompt": prompt("t1"), "choice": "approve" });
    let (s, v) = owner(&shared, "POST", &format!("/api/v1/bindings/{bb}/answer"), Some(ask(DeliveryId(cs::new_id()), 2))).await;
    assert_eq!((s, v["result"].as_str(), v["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("stale"), Some("stale_revision")), "{v}");
    assert!(input_commands(&shared, b.c.worker).is_empty(), "nothing queued");
    // An answer at generation 1, confirmed.
    let first = DeliveryId(cs::new_id());
    let sh = shared.clone();
    let body = ask(first, 1);
    let tap = tokio::spawn(async move { owner(&sh, "POST", &format!("/api/v1/bindings/{bb}/answer"), Some(body)).await });
    while b.exchange(&shared, vec![]).await.is_empty() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let ok = b.delivered(AttemptRef { run, n: 1 }, first, DeliveryDisposition::Delivered { started: true });
    b.exchange(&shared, vec![ok]).await;
    assert_eq!(tap.await.unwrap().1["result"], "confirmed");
    // A new agent session: generation 2.
    shared.lock().store.conn().execute("UPDATE exec_bindings SET generation = 2 WHERE binding_id = ?1", [bb.hex()]).unwrap();
    let (s, v) = owner(&shared, "POST", &format!("/api/v1/bindings/{bb}/answer"), Some(ask(DeliveryId(cs::new_id()), 1))).await;
    assert_eq!((s, v["result"].as_str()), (StatusCode::CONFLICT, Some("stale")), "a push for generation 1: {v}");
    let (s, v) = owner(&shared, "POST", &format!("/api/v1/bindings/{bb}/deliveries"), Some(message(DeliveryId(cs::new_id()), 1, "hi"))).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    // The generation-1 tap again: its first result, nothing sent.
    let (s, v) = owner(&shared, "POST", &format!("/api/v1/bindings/{bb}/answer"), Some(ask(first, 1))).await;
    assert_eq!((s, v["result"].as_str()), (StatusCode::OK, Some("confirmed")), "{v}");
    assert!(b.exchange(&shared, vec![]).await.is_empty(), "nothing sent again");
    // The same nonce for another choice: a conflict.
    let (s, v) = owner(&shared, "POST", &format!("/api/v1/bindings/{bb}/answer"), Some(json!({ "nonce": first, "generation": 1, "prompt": prompt("t1"), "choice": "deny" }))).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("request_conflict")), "{v}");
}

/// Deliveries are idempotent by their ID: the same one again is its first
/// answer (`x-wh-replayed`), with one command; the ID for another text is a
/// conflict. `GET` reads its state, and the worker's disposition settles it.
#[tokio::test]
async fn a_delivery_replays_by_its_id_and_its_disposition_comes_back() {
    let shared = hub();
    let mut b = Stand::new(&shared, "mbp", 1, "host-mbp").await;
    let (run, bb, _) = running(&shared, b.c.worker, AgentApp::ClaudeCode, "D-7", "block:1", "host-mbp", None);
    let id = DeliveryId(cs::new_id());
    let uri = format!("/api/v1/bindings/{bb}/deliveries");
    let (s, v) = owner(&shared, "POST", &uri, Some(message(id, 1, "Run the tests again"))).await;
    assert_eq!((s, v.clone()), (StatusCode::ACCEPTED, json!({ "delivery": id, "state": "queued" })));
    let req = Request::builder()
        .method("POST")
        .uri(&uri)
        .header("host", "127.0.0.1:7500")
        .header("x-wheelhouse", "1")
        .header("content-type", "application/json")
        .body(Body::from(message(id, 1, "Run the tests again").to_string()))
        .unwrap();
    let (s, h, _) = call(&shared, req).await;
    assert_eq!((s, h.get("x-wh-replayed").map(|v| v.to_str().unwrap())), (StatusCode::ACCEPTED, Some("true")));
    let (s, v) = owner(&shared, "POST", &uri, Some(message(id, 1, "Something else"))).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("request_conflict")));
    assert_eq!(input_commands(&shared, b.c.worker).len(), 1, "one Deliver");
    // While its word hasn't come, more typing waits (T11).
    let (s, v) = owner(&shared, "POST", &uri, Some(message(DeliveryId(cs::new_id()), 1, "And this"))).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("invalid_state")), "{v}");
    let got = b.exchange(&shared, vec![]).await;
    assert_eq!(got.len(), 1);
    let ev = b.delivered(AttemptRef { run, n: 1 }, id, DeliveryDisposition::Delivered { started: true });
    b.exchange(&shared, vec![ev]).await;
    let (s, v) = owner(&shared, "GET", &format!("{uri}/{id}"), None).await;
    assert_eq!((s, v["state"].as_str(), v["disposition"]["disposition"].as_str()), (StatusCode::OK, Some("delivered"), Some("delivered")), "{v}");
    let (s, _) = owner(&shared, "POST", &uri, Some(message(DeliveryId(cs::new_id()), 1, "And this"))).await;
    assert_eq!(s, StatusCode::ACCEPTED, "settled: typing goes on");
}

/// T11, "no approval in an offline outbox": a worker that isn't linked now
/// gets nothing kept: a delivery is 503 and an answer `unavailable`, with
/// no row and no command. A linked worker that doesn't take an answer in
/// time: `uncertain` (502), and its command is rewritten in place so that,
/// whenever it arrives, it presses nothing. The worker's word for it
/// (stale) still settles the row.
#[tokio::test]
async fn input_for_a_worker_thats_away_is_never_kept_for_later() {
    let shared = hub();
    let away = Caller::new(&shared, "mini", key(2));
    let (_, ba, _) = running(&shared, away.worker, AgentApp::ClaudeCode, "D-8", "block:2", "host-mini", None);
    let (s, v) = owner(&shared, "POST", &format!("/api/v1/bindings/{ba}/deliveries"), Some(message(DeliveryId(cs::new_id()), 1, "hi"))).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::SERVICE_UNAVAILABLE, Some("unavailable")), "{v}");
    assert!(v["error"]["message"].as_str().unwrap().contains("can't be reached"), "{v}");
    let (s, v) =
        owner(&shared, "POST", &format!("/api/v1/bindings/{ba}/answer"), Some(json!({ "nonce": cs::new_id(), "generation": 1, "prompt": prompt("t1"), "choice": "approve" })))
            .await;
    assert_eq!((s, v["result"].as_str()), (StatusCode::OK, Some("unavailable")), "{v}");
    let rows: i64 = shared.lock().store.conn().query_row("SELECT COUNT(*) FROM exec_deliveries", [], |r| r.get(0)).unwrap();
    assert_eq!((rows, input_commands(&shared, away.worker).len()), (0, 0), "nothing kept for it");
    // Linked, but its exchange doesn't come in time.
    let mut b = Stand::new(&shared, "mbp", 1, "host-mbp").await;
    let (run, bb, _) = running(&shared, b.c.worker, AgentApp::ClaudeCode, "D-7", "block:1", "host-mbp", None);
    let _w = Wait::set(300);
    let nonce = DeliveryId(cs::new_id());
    let (s, v) =
        owner(&shared, "POST", &format!("/api/v1/bindings/{bb}/answer"), Some(json!({ "nonce": nonce, "generation": 1, "prompt": prompt("t1"), "choice": "approve" }))).await;
    assert_eq!((s, v["result"].as_str(), v["error"]["code"].as_str()), (StatusCode::BAD_GATEWAY, Some("uncertain"), Some("outcome_unknown")), "{v}");
    assert_eq!(state(&shared, nonce), "expired");
    let late = b.exchange(&shared, vec![]).await;
    assert!(matches!(&late[..], [WireCommand { body: Command::Answer(a), .. }] if a.nonce == nonce && a.generation == 0 && a.ttl_ms == 0), "it can only come back stale: {late:?}");
    let ev = b.delivered(AttemptRef { run, n: 1 }, nonce, DeliveryDisposition::Stale);
    b.exchange(&shared, vec![ev]).await;
    assert_eq!(state(&shared, nonce), "stale", "the worker's word settles it");
}

/// T11, "unclear delivery blocks more typing": a delivery its worker didn't
/// take in time is expired (its command rewritten to type nothing), and
/// typing into that binding waits until its owner resolves it. An
/// uncertain one from the worker does the same.
#[tokio::test]
async fn unclear_input_blocks_more_typing_until_its_resolved() {
    let shared = hub();
    let mut b = Stand::new(&shared, "mbp", 1, "host-mbp").await;
    let (run, bb, _) = running(&shared, b.c.worker, AgentApp::ClaudeCode, "D-7", "block:1", "host-mbp", None);
    let uri = format!("/api/v1/bindings/{bb}/deliveries");
    let first = DeliveryId(cs::new_id());
    owner(&shared, "POST", &uri, Some(message(first, 1, "one"))).await;
    assert!(expire(&shared, first).unwrap());
    assert!(matches!(&input_commands(&shared, b.c.worker)[..], [WireCommand { body: Command::Deliver(d), .. }] if d.generation == 0), "rewritten to type nothing");
    let (s, v) = owner(&shared, "POST", &uri, Some(message(DeliveryId(cs::new_id()), 1, "two"))).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(v["error"]["message"].as_str().unwrap().contains("may have gone in"), "{v}");
    let (s, v) = owner(&shared, "POST", &format!("{uri}/{first}/resolve"), Some(json!({}))).await;
    assert_eq!((s, v["state"].as_str()), (StatusCode::OK, Some("resolved")), "{v}");
    // The worker's late word for it changes nothing now.
    b.exchange(&shared, vec![]).await;
    let ev = b.delivered(AttemptRef { run, n: 1 }, first, DeliveryDisposition::Stale);
    b.exchange(&shared, vec![ev]).await;
    assert_eq!(state(&shared, first), "resolved");
    // An uncertain paste blocks the same way.
    let second = DeliveryId(cs::new_id());
    let (s, _) = owner(&shared, "POST", &uri, Some(message(second, 1, "two"))).await;
    assert_eq!(s, StatusCode::ACCEPTED);
    b.exchange(&shared, vec![]).await;
    let ev = b.delivered(AttemptRef { run, n: 1 }, second, DeliveryDisposition::Uncertain { why: "the paste's reply was lost".into() });
    b.exchange(&shared, vec![ev]).await;
    let (s, _) = owner(&shared, "POST", &uri, Some(message(DeliveryId(cs::new_id()), 1, "three"))).await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (s, _) = owner(&shared, "POST", &format!("{uri}/{second}/resolve"), Some(json!({}))).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = owner(&shared, "POST", &uri, Some(message(DeliveryId(cs::new_id()), 1, "three"))).await;
    assert_eq!(s, StatusCode::ACCEPTED);
}

/// A binding whose agent is gone (its attempt ended, its pane released) is
/// stale at once: the delivery is kept as stale (a replay says the same)
/// and the answer is 409; no command goes out.
#[tokio::test]
async fn a_binding_thats_gone_is_stale_at_once() {
    let shared = hub();
    let b = Stand::new(&shared, "mbp", 1, "host-mbp").await;
    let (_, bb, _) = running(&shared, b.c.worker, AgentApp::ClaudeCode, "D-7", "block:1", "host-mbp", None);
    cs::set_binding_state(shared.lock().store.conn(), bb, BindingState::Released, &crate::time::now_ms()).unwrap();
    let id = DeliveryId(cs::new_id());
    let (s, v) = owner(&shared, "POST", &format!("/api/v1/bindings/{bb}/deliveries"), Some(message(id, 1, "hi"))).await;
    assert_eq!((s, v["state"].as_str(), v["disposition"]["disposition"].as_str()), (StatusCode::ACCEPTED, Some("stale"), Some("stale")), "{v}");
    let (s, v) =
        owner(&shared, "POST", &format!("/api/v1/bindings/{bb}/answer"), Some(json!({ "nonce": cs::new_id(), "generation": 1, "prompt": prompt("t1"), "choice": "deny" }))).await;
    assert_eq!((s, v["result"].as_str()), (StatusCode::CONFLICT, Some("stale")), "{v}");
    assert!(input_commands(&shared, b.c.worker).is_empty());
    let (s, _) = owner(&shared, "POST", &format!("/api/v1/bindings/{}/deliveries", BindingId(cs::new_id())), Some(message(DeliveryId(cs::new_id()), 1, "hi"))).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    // Its ID, for another binding: a conflict, never a second message.
    let (s, _) = owner(&shared, "POST", &format!("/api/v1/bindings/{}/deliveries", BindingId(cs::new_id())), Some(message(id, 1, "hi"))).await;
    assert_eq!(s, StatusCode::CONFLICT);
}

/// T11, "a provider is unsupported": an agent whose prompts Wheelhouse
/// doesn't answer (Pi) gets `unavailable`, naming it, and nothing is
/// sent: answer it in Rex.
#[tokio::test]
async fn an_agent_whose_prompts_arent_answered_is_unavailable() {
    let shared = hub();
    let b = Stand::new(&shared, "mbp", 1, "host-mbp").await;
    let (_, bb, _) = running(&shared, b.c.worker, AgentApp::Pi, "D-7", "block:1", "host-mbp", None);
    let (s, v) =
        owner(&shared, "POST", &format!("/api/v1/bindings/{bb}/answer"), Some(json!({ "nonce": cs::new_id(), "generation": 1, "prompt": prompt("t1"), "choice": "approve" })))
            .await;
    assert_eq!((s, v["result"].as_str()), (StatusCode::OK, Some("unavailable")), "{v}");
    assert!(v["why"].as_str().unwrap().contains("Pi"), "{v}");
    assert!(input_commands(&shared, b.c.worker).is_empty());
}

/// At boot, before any worker registers, what the last boot queued is
/// expired: never typed or pressed late.
#[tokio::test]
async fn whats_left_from_the_last_boot_is_expired() {
    let shared = hub();
    let b = Stand::new(&shared, "mbp", 1, "host-mbp").await;
    let (_, bb, _) = running(&shared, b.c.worker, AgentApp::ClaudeCode, "D-7", "block:1", "host-mbp", None);
    let id = DeliveryId(cs::new_id());
    owner(&shared, "POST", &format!("/api/v1/bindings/{bb}/deliveries"), Some(message(id, 1, "hi"))).await;
    expire_left(&shared);
    assert_eq!(state(&shared, id), "expired");
    assert!(matches!(&input_commands(&shared, b.c.worker)[..], [WireCommand { body: Command::Deliver(d), .. }] if d.generation == 0));
}

/// The prompt's digest names one prompt: its record, its time and its
/// words. The same words asked again, another record, other words, or a
/// prompt with no words and no record never match; the app's `Seen` names
/// the same digest the worker reads.
#[test]
fn a_prompt_digest_names_one_prompt() {
    use crate::approve::{Seen, digest_of, digest_seen, prompt_sha256, wordless_sha256};
    use crate::mirror::Record;
    let rec = |id: &str, at: &str, msg: Option<&str>| Record {
        id: id.into(),
        state: "blocked".into(),
        kind: Some("permission".into()),
        msg: msg.map(str::to_string),
        updated_at: Some(at.into()),
        ..Default::default()
    };
    let seen = |record: &str, at: Option<&str>, msg: Option<&str>, hash: Option<String>| Seen {
        record: record.into(),
        updated_at: at.map(str::to_string),
        msg: msg.map(str::to_string),
        prompt_sha256: hash,
        ..Default::default()
    };
    let d = digest_of(&rec("perm-1", "t1", Some("Bash: ls"))).unwrap();
    assert_eq!(d, prompt("t1"));
    assert_eq!(digest_seen(&seen("perm-1", Some("t1"), Some("Bash: ls"), None)), Some(d.clone()));
    assert_eq!(digest_seen(&seen("perm-1", Some("t1"), None, Some(prompt_sha256("Bash: ls")))), Some(d.clone()), "from another Mac, by its hash");
    assert_ne!(digest_of(&rec("perm-1", "t2", Some("Bash: ls"))), Some(d.clone()), "asked again");
    assert_ne!(digest_of(&rec("perm-2", "t1", Some("Bash: ls"))), Some(d.clone()), "another record");
    assert_ne!(digest_of(&rec("perm-1", "t1", Some("Bash: rm -rf /"))), Some(d.clone()), "other words");
    assert_eq!(digest_seen(&seen("perm-1", None, Some("Bash: ls"), None)), None, "no time");
    assert_eq!(digest_seen(&seen("perm-1", Some("t1"), Some("Bash: ls"), Some(prompt_sha256("Bash: rm")))), None, "words and hash disagree");
    assert_eq!(digest_of(&rec("", "t1", None)), None, "no words, no record");
    let quiet = digest_of(&rec("perm-7", "t1", Some("  "))).unwrap();
    assert_eq!(digest_seen(&seen("perm-7", Some("t1"), None, Some(wordless_sha256("perm-7", "t1")))), Some(quiet.clone()));
    assert_eq!(digest_seen(&seen("perm-7", Some("t1"), None, None)), Some(quiet));
}

// ---- edge cases ----------------------------------------------------------------------

/// Should-fix 1: an answer's expiry is scheduled when it's queued, so it
/// expires even when its caller goes away first (a phone's request timed
/// out): its command is rewritten and its row is `expired`.
#[tokio::test]
async fn r2_an_answer_expires_even_when_its_caller_goes_away() {
    let shared = hub();
    let b = Stand::new(&shared, "mbp", 1, "host-mbp").await;
    let (_, bb, _) = running(&shared, b.c.worker, AgentApp::ClaudeCode, "D-7", "block:1", "host-mbp", None);
    let _w = Wait::set(500);
    let nonce = DeliveryId(cs::new_id());
    let req = AnswerRequest { nonce, generation: 1, prompt: prompt("t1"), choice: AnswerChoice::Approve, option: None, option_label: None };
    let sh = shared.clone();
    let task = tokio::spawn(async move { answer(&sh, bb, &req, Shown::default()).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    task.abort();
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    assert_eq!(state(&shared, nonce), "expired");
    assert!(
        matches!(&input_commands(&shared, b.c.worker)[..], [WireCommand { body: Command::Answer(a), .. }] if a.generation == 0 && a.ttl_ms == 0),
        "{:?}",
        input_commands(&shared, b.c.worker)
    );
}

/// Resolving an expired delivery neutralizes its command if the
/// worker hasn't taken it, and says when the worker has it already: it may
/// still type it.
#[tokio::test]
async fn r2_resolving_an_expired_delivery_says_whether_it_may_still_type() {
    let shared = hub();
    let mut b = Stand::new(&shared, "mbp", 1, "host-mbp").await;
    let (_, bb, _) = running(&shared, b.c.worker, AgentApp::ClaudeCode, "D-7", "block:1", "host-mbp", None);
    let uri = format!("/api/v1/bindings/{bb}/deliveries");
    // Taken and acknowledged by the worker, then expired.
    let taken = DeliveryId(cs::new_id());
    owner(&shared, "POST", &uri, Some(message(taken, 1, "one"))).await;
    assert_eq!(b.exchange(&shared, vec![]).await.len(), 1);
    b.exchange(&shared, vec![]).await;
    assert!(input_commands(&shared, b.c.worker).is_empty(), "acknowledged");
    assert!(expire(&shared, taken).unwrap());
    let (s, v) = owner(&shared, "POST", &format!("{uri}/{taken}/resolve"), Some(json!({}))).await;
    assert_eq!((s, v["state"].as_str()), (StatusCode::OK, Some("resolved")), "{v}");
    assert!(v["note"].as_str().is_some_and(|n| n.contains("may still type")), "{v}");
    // Never taken: resolved, and its command can't type it.
    let never = DeliveryId(cs::new_id());
    owner(&shared, "POST", &uri, Some(message(never, 1, "two"))).await;
    shared.lock().store.conn().execute("UPDATE exec_deliveries SET state = 'expired' WHERE delivery_id = ?1", [never.hex()]).unwrap();
    let (s, v) = owner(&shared, "POST", &format!("{uri}/{never}/resolve"), Some(json!({}))).await;
    assert_eq!((s, v["note"].as_str()), (StatusCode::OK, None), "{v}");
    assert!(matches!(&input_commands(&shared, b.c.worker)[..], [WireCommand { body: Command::Deliver(d), .. }] if d.generation == 0), "neutralized");
}

/// A remote agent is named by its binding; a pane's block always
/// means this hub's own pane, as before, even when a remote agent of the
/// docket has the same block.
#[tokio::test]
async fn r2_remote_agents_are_named_by_binding_and_local_panes_as_before() {
    let shared = hub();
    let b = Stand::new(&shared, "mbp", 1, "host-mbp").await;
    let (_, bb, d) = running(&shared, b.c.worker, AgentApp::ClaudeCode, "D-7", "block:1", "host-mbp", None);
    let mut core = shared.lock();
    core.agents.by_block.insert("block:1".into(), crate::agents::Tracked::on_for_test(&d, "claude-code"));
    assert_eq!(remote_on(&core, &d, Some("block:1")).unwrap(), None, "this hub's own pane, as before");
    assert_eq!(remote_on(&core, &d, Some(&bb.hex())).unwrap().map(|x| x.binding_id), Some(bb));
    assert_eq!(remote_on(&core, &d, None).unwrap(), None, "a docket with a local agent: its own lead, as before");
}

/// An approval whose asker was lost (a restart between the tap and
/// the worker's word) says `unknown`, never "you".
#[tokio::test]
async fn r2_an_approval_whose_asker_was_lost_says_unknown() {
    let shared = hub();
    let mut b = Stand::new(&shared, "mbp", 1, "host-mbp").await;
    let (run, bb, d) = running(&shared, b.c.worker, AgentApp::ClaudeCode, "D-7", "block:1", "host-mbp", None);
    let nonce = DeliveryId(cs::new_id());
    let sh = shared.clone();
    let tap = tokio::spawn(async move {
        let req = AnswerRequest { nonce, generation: 1, prompt: prompt("t1"), choice: AnswerChoice::Approve, option: None, option_label: None };
        answer(&sh, bb, &req, Shown { by: Some(json!("you")), ..Default::default() }).await
    });
    while b.exchange(&shared, vec![]).await.is_empty() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    shown_take(nonce);
    let ev = b.delivered(AttemptRef { run, n: 1 }, nonce, DeliveryDisposition::Delivered { started: true });
    b.exchange(&shared, vec![ev]).await;
    assert_eq!(tap.await.unwrap().unwrap().result, "confirmed");
    let entry = crate::control::admit::tests::entries(&shared.lock(), &d).into_iter().find(|e| e.kind == "approval").unwrap();
    assert_eq!(entry.data["by"], "unknown");
}

/// S-180 PR 3: Waking state, `Action::Wake` idempotency/errors, `active_remotes()`
/// reporting `"suspended"` and `"waking"`, waking approval using `ANSWER_WAKE_TTL_MS`,
/// `rpc::call` waking a suspended sandbox, and wake-stall timeout (`Waking -> Unknown`).
#[tokio::test]
async fn s180_waking_state_action_wake_active_remotes_answer_ttl_and_rpc_wake() {
    use crate::control::{api, enroll, live, liveness, providers, rpc, worker_api};
    use crate::execution::ids::{CommandId, OfferId, ProviderId};
    use crate::execution::state::{Observation, RunStatus};
    use crate::execution::wire::{CapacityNow, Cursors, EventBody, Inventory, Lane, PoolOffer, Principal, RpcRequest, Stream};
    use crate::execution::worker::{Affinity, Capabilities, Limits, ProtocolRange, WorkspaceCaps};
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    let shared = hub();
    // 1. Enroll a provider and register it so `provider_registered` & `provider_since` are fresh.
    let grant =
        enroll::GrantInput { projects: ["acme/*".into()].into(), roles: [crate::execution::spec::RoleKind::Agent].into(), pools: ["yard:rex".into()].into(), ..Default::default() };
    let inv = enroll::invite(&shared, enroll::InviteRequest { label: "yard".into(), kind: enroll::EnrollKind::Provider, rotate: false, grant: Some(grant), ttl_s: None }).unwrap();
    let pkey = crate::record::keys::Key::from_seed("prov-s180", &[41; 32]).unwrap();
    let enrolled = enroll::enroll(
        &shared,
        &enroll::Enroll {
            v: 1,
            code: inv.code,
            kind: enroll::EnrollKind::Provider,
            key: pkey.keyid(),
            pubkey: pkey.pubkey_base64(),
            label: "yard".into(),
            capabilities: None,
            prior: None,
        },
    )
    .unwrap();
    let provider = ProviderId(enrolled.worker.0);
    let control = cs::control_id(shared.lock().store.conn()).unwrap();
    let prov_boot = crate::execution::ids::BootId(cs::new_id());
    let caps = Capabilities {
        protocol: ProtocolRange { major: crate::execution::wire::PROTOCOL_MAJOR, minor_min: 0, minor_max: crate::execution::wire::PROTOCOL_MINOR },
        features: [crate::execution::wire::INTERACTIVE_FEATURE.into(), crate::execution::wire::TERMINAL_FEATURE.into()].into(),
        os: "linux".into(),
        arch: "aarch64".into(),
        runtimes: vec![],
        agents: vec![],
        tools: ["git".into(), "gvisor".into()].into(),
        workspace: WorkspaceCaps { folder: false, modes: [crate::execution::spec::IsolationMode::Isolated].into(), local_clone: false, bundles: true, repos: Default::default() },
        limits: Limits { slots: 1, disk_free_mb: 8192, max_bundle_mb: 128 },
        ephemeral: true,
    };
    let mk_ev = |stream: Stream, seq: u64, lane: Lane, body: &EventBody| -> WireEvent {
        let bytes = serde_json::to_string(body).unwrap();
        WireEvent { stream, seq, event: EventId(cs::new_id()), lane, digest: Digest::of(bytes.as_bytes()), bytes }
    };
    let who_prov = worker_api::Authed {
        worker: enrolled.worker,
        enrollment: 1,
        key: pkey.keyid(),
        control,
        authority: 1,
        label: "yard".into(),
        kind: worker_api::AuthedKind::Provider(provider),
    };
    let reg = crate::execution::wire::Register {
        v: crate::execution::wire::PROTOCOL_MAJOR,
        minor_min: 0,
        minor_max: crate::execution::wire::PROTOCOL_MINOR,
        control,
        principal: Principal::Provider { provider, enrollment: 1 },
        boot: prov_boot,
        capabilities: None,
        pools: vec![PoolOffer {
            pool: "yard:rex".into(),
            template: "rex".into(),
            capabilities: caps.clone(),
            affinity: Affinity::Docket,
            max: Some(4),
            egress_profile: None,
            isolation: None,
        }],
        inventory: Inventory {
            revision: 1,
            base: None,
            runtimes: vec![],
            reservations: vec![],
            launches: vec![],
            capacity: CapacityNow { slots_total: 4, slots_free: 4, unmanaged_agents: 0, draining: false, disk_free_mb: 8192 },
            subagents: vec![],
        },
        cursors: Cursors { commands_acked: 0, written: vec![] },
        config_report: None,
    };
    worker_api::register(&shared, &who_prov, reg).unwrap();

    // 2. Create a sandbox worker + live running attempt + binding, then suspend it via A16.
    let sbx = "sb-w1";
    let sbx_worker = enroll::sandbox_worker(provider, sbx);
    let rkey = crate::record::keys::Key::from_seed("sbx-s180", &[42; 32]).unwrap();
    let at = crate::time::now_ms();
    let (run_id, binding_id) = {
        let core = shared.lock();
        let c = core.store.conn();
        providers::upsert_sandbox_worker(c, provider, sbx, sbx_worker, Some(&rkey.keyid()), rkey.pubkey_base64().as_deref(), Some(&caps), &at).unwrap();
        let (run_id, binding_id, _docket) = {
            drop(core);
            running(&shared, sbx_worker, AgentApp::ClaudeCode, "D-80", "block:80", "sbx-inst", None)
        };
        let mut core = shared.lock();
        core.store
            .conn()
            .execute(
                "UPDATE exec_attempts SET provider_id = ?2, pool = 'yard:rex', offer_id = COALESCE(offer_id, ?3) WHERE run_id = ?1 AND n = 1",
                params![run_id.hex(), provider.hex(), OfferId(cs::new_id()).hex()],
            )
            .unwrap();
        // Transition Running -> Suspended via Provider SandboxSuspended event (A16).
        let ev = mk_ev(Stream::Principal, 1, Lane::Control, &EventBody::SandboxSuspended { sandbox: sbx.into() });
        crate::control::admit::batch(&mut core, &Principal::Provider { provider, enrollment: 1 }, &[ev]).unwrap();
        (run_id, binding_id)
    };

    // Verify Suspended state & active_remotes() reporting "suspended".
    {
        let core = shared.lock();
        let c = core.store.conn();
        let r = cs::run(c, run_id).unwrap().unwrap();
        let a = cs::attempt(c, AttemptRef { run: run_id, n: 1 }).unwrap().unwrap();
        assert_eq!(r.status, RunStatus::Suspended);
        assert_eq!(a.phase, AttemptPhase::Suspended);
        let st = cs::attempt_state(c, &r, &a).unwrap();
        assert!(matches!(st.observation, Observation::Suspended { .. }), "expected Suspended obs: {:?}", st.observation);
        let remotes = live::active_remotes(c, &core.live).unwrap();
        let rem = remotes.iter().find(|x| x.binding == binding_id).expect("active remote present");
        assert_eq!(rem.state, "suspended", "active_remotes must report suspended when attempt is Suspended");
        assert_eq!(rem.attempt_phase.as_deref(), Some("suspended"));
        let obj = crate::control::views::run_object(c, run_id).unwrap().unwrap();
        assert!(obj.permitted.contains(&"wake"), "suspended sandbox run must permit wake: {:?}", obj.permitted);
    }

    // 3. Test Action::Wake via POST /api/v1/runs/{run}/commands.
    let app = api::routes().with_state(shared.clone());
    let post_cmd = |app: axum::Router, run: RunId, body: Value| async move {
        let req = Request::builder()
            .method("POST")
            .uri(format!("/api/v1/runs/{}/commands", run.hex()))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        (status, v)
    };
    let rev1 = cs::run(shared.lock().store.conn(), run_id).unwrap().unwrap().revision;
    let (st, v) = post_cmd(app.clone(), run_id, json!({ "command_id": CommandId(cs::new_id()), "action": "wake", "expected_revision": rev1 })).await;
    assert_eq!(st, StatusCode::OK, "Action::Wake succeeded: {v}");
    assert_eq!(v["run"]["status"], "waking");
    assert_eq!(v["run"]["attempts"][0]["phase"], "waking");
    assert_eq!(v["run"]["attempts"][0]["observation"]["quality"], "waking");

    // Provider outbox must contain exactly 1 Command::Wake.
    let pending_wakes = || -> usize {
        cs::outbox_pending(shared.lock().store.conn(), &cs::provider_principal(provider))
            .unwrap()
            .into_iter()
            .filter(|c| matches!(&c.body, Command::Wake(w) if w.sandbox == sbx))
            .count()
    };
    assert_eq!(pending_wakes(), 1, "one Wake queued on Suspended -> Waking");

    // active_remotes() must now report "waking" (and preserve "blocked" + attempt_phase="waking" when a prompt is attached).
    {
        let core = shared.lock();
        let remotes = live::active_remotes(core.store.conn(), &core.live).unwrap();
        let rem = remotes.iter().find(|x| x.binding == binding_id).expect("active remote present");
        assert_eq!(rem.state, "waking");
        assert_eq!(rem.attempt_phase.as_deref(), Some("waking"));
    }

    // Second Action::Wake while already Waking is an idempotent 200 no-op and does NOT push a duplicate Wake.
    let rev2 = cs::run(shared.lock().store.conn(), run_id).unwrap().unwrap().revision;
    let (st2, v2) = post_cmd(app.clone(), run_id, json!({ "command_id": CommandId(cs::new_id()), "action": "wake", "expected_revision": rev2 })).await;
    assert_eq!(st2, StatusCode::OK, "second wake idempotent: {v2}");
    assert_eq!(v2["run"]["status"], "waking");
    assert_eq!(pending_wakes(), 1, "must not spam duplicate Wake");

    // Non-sandbox run refuses Action::Wake cleanly with 409 invalid_state.
    let host_stand = Stand::new(&shared, "mac-host", 9, "host-mac").await;
    let (host_run, _, _) = running(&shared, host_stand.c.worker, AgentApp::ClaudeCode, "D-81", "block:81", "host-mac", None);
    let hrev = cs::run(shared.lock().store.conn(), host_run).unwrap().unwrap().revision;
    let (sth, vh) = post_cmd(app.clone(), host_run, json!({ "command_id": CommandId(cs::new_id()), "action": "wake", "expected_revision": hrev })).await;
    assert_eq!(sth, StatusCode::CONFLICT, "non-sandbox run refuses wake: {vh}");
    assert_eq!(vh["error"]["code"], "invalid_state");

    // 4. Waking approval uses ANSWER_WAKE_TTL_MS (120_000 ms) while attempt is Waking (or Suspended).
    // First pause again (Waking -> Suspended via A16) so we also test Suspended -> Waking via answer()!
    {
        let mut core = shared.lock();
        let ev = mk_ev(Stream::Principal, 2, Lane::Control, &EventBody::SandboxSuspended { sandbox: sbx.into() });
        crate::control::admit::batch(&mut core, &Principal::Provider { provider, enrollment: 1 }, &[ev]).unwrap();
        assert_eq!(cs::attempt(core.store.conn(), AttemptRef { run: run_id, n: 1 }).unwrap().unwrap().phase, AttemptPhase::Suspended);
        // Clear previous pending wake so we verify answer() enqueues a fresh Wake.
        core.store.conn().execute("UPDATE exec_outbox SET state = 'acked' WHERE principal = ?1", [cs::provider_principal(provider)]).unwrap();
    }
    let nonce = DeliveryId(cs::new_id());
    let sh_ans = shared.clone();
    let ans_task = tokio::spawn(async move {
        let req = AnswerRequest { nonce, generation: 1, prompt: prompt("p-wake"), choice: AnswerChoice::Approve, option: None, option_label: None };
        answer(&sh_ans, binding_id, &req, Shown { by: Some(json!("you")), ..Default::default() }).await
    });
    // Wait briefly until answer() commits Answer + Wake into outbox.
    for _ in 0..50 {
        if !input_commands(&shared, sbx_worker).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let cmds = input_commands(&shared, sbx_worker);
    assert!(
        cmds.iter().any(|c| matches!(&c.body, Command::Answer(a) if a.nonce == nonce && a.ttl_ms == ANSWER_WAKE_TTL_MS)),
        "waking approval must use ANSWER_WAKE_TTL_MS ({ANSWER_WAKE_TTL_MS}), got {cmds:?}"
    );
    assert_eq!(pending_wakes(), 1, "answer() on Suspended sandbox must enqueue Wake");
    assert_eq!(cs::attempt(shared.lock().store.conn(), AttemptRef { run: run_id, n: 1 }).unwrap().unwrap().phase, AttemptPhase::Waking);

    // Worker wakes (Woken -> Running) and settles the answer -> confirmed!
    {
        let mut core = shared.lock();
        let ev_woken = mk_ev(Stream::Attempt { attempt: AttemptRef { run: run_id, n: 1 } }, 1, Lane::Control, &EventBody::Woken);
        let ev_del = mk_ev(
            Stream::Attempt { attempt: AttemptRef { run: run_id, n: 1 } },
            2,
            Lane::Input,
            &EventBody::Delivered { delivery: nonce, disposition: DeliveryDisposition::Delivered { started: true } },
        );
        crate::control::admit::batch(&mut core, &Principal::Worker { worker: sbx_worker, enrollment: 1 }, &[ev_woken, ev_del]).unwrap();
    }
    let ans = ans_task.await.unwrap().unwrap();
    assert_eq!(ans.result, "confirmed");
    assert_eq!(cs::attempt(shared.lock().store.conn(), AttemptRef { run: run_id, n: 1 }).unwrap().unwrap().phase, AttemptPhase::Running);

    // Action::Wake on already Running sandbox run is idempotent 200.
    let rev_run = cs::run(shared.lock().store.conn(), run_id).unwrap().unwrap().revision;
    let (st_run, v_run) = post_cmd(app.clone(), run_id, json!({ "command_id": CommandId(cs::new_id()), "action": "wake", "expected_revision": rev_run })).await;
    assert_eq!(st_run, StatusCode::OK, "wake on running sandbox is idempotent: {v_run}");
    assert_eq!(v_run["run"]["status"], "running");

    // 5. rpc::call on a Suspended sandbox triggers wake_sandbox() and returns structured retryable 503.
    {
        let mut core = shared.lock();
        let ev = mk_ev(Stream::Principal, 3, Lane::Control, &EventBody::SandboxSuspended { sandbox: sbx.into() });
        crate::control::admit::batch(&mut core, &Principal::Provider { provider, enrollment: 1 }, &[ev]).unwrap();
        core.store.conn().execute("UPDATE exec_outbox SET state = 'acked' WHERE principal = ?1", [cs::provider_principal(provider)]).unwrap();
    }
    let rpc_err = rpc::call(&shared, sbx_worker, RpcRequest::CaptureScreen { binding: binding_id, lines: 50, format: None }, Duration::from_secs(2))
        .await
        .expect_err("rpc::call on suspended sandbox must return retryable waking error");
    assert_eq!(rpc_err.code, ErrorCode::Unavailable);
    assert!(rpc_err.retry_after_ms.is_some(), "waking rpc error must set retry_after_ms: {rpc_err:?}");
    assert!(rpc_err.message.contains("waking"), "waking rpc message: {}", rpc_err.message);
    assert_eq!(pending_wakes(), 1, "rpc::call must enqueue Wake");
    assert_eq!(cs::attempt(shared.lock().store.conn(), AttemptRef { run: run_id, n: 1 }).unwrap().unwrap().phase, AttemptPhase::Waking);

    // 6. Wake timeout: staying in Waking past `wake_stall` (`sandbox_start_after`) moves Waking -> Unknown (A22)!
    let mut sweep = liveness::Sweep::new(liveness::Settings { wake_stall: Duration::from_secs(10), ..Default::default() }, liveness::embedded_pass(), 0u64);
    let _ = liveness::sweep(&shared, &mut sweep, 0u64).await;
    assert_eq!(cs::attempt(shared.lock().store.conn(), AttemptRef { run: run_id, n: 1 }).unwrap().unwrap().phase, AttemptPhase::Waking);
    let swept = liveness::sweep(&shared, &mut sweep, 11_000u64).await;
    assert!(swept.moved.iter().any(|(a, e)| *a == AttemptRef { run: run_id, n: 1 } && *e == crate::execution::transition::Edge::A22), "stalled wake moved via A22: {swept:?}");
    let after_stall = cs::attempt(shared.lock().store.conn(), AttemptRef { run: run_id, n: 1 }).unwrap().unwrap();
    assert_eq!(after_stall.phase, AttemptPhase::Unknown);
    assert_eq!(after_stall.prior_phase, Some(AttemptPhase::Waking));
    assert_eq!(after_stall.reason, Some(crate::execution::codes::ReasonCode::SandboxStartTimeout));

    // Action::Wake on Ended run returns 409 already_ended.
    {
        let core = shared.lock();
        core.store.conn().execute("UPDATE exec_runs SET status = 'ended', outcome = 'exited', revision = revision + 1 WHERE run_id = ?1", [run_id.hex()]).unwrap();
    }
    let rev_end = cs::run(shared.lock().store.conn(), run_id).unwrap().unwrap().revision;
    let (st_end, v_end) = post_cmd(app, run_id, json!({ "command_id": CommandId(cs::new_id()), "action": "wake", "expected_revision": rev_end })).await;
    assert_eq!(st_end, StatusCode::CONFLICT, "ended run refuses wake: {v_end}");
    assert_eq!(v_end["error"]["code"], "already_ended");
}
