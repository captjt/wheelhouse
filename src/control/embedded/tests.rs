//! The embedded link: admission's answers as the worker reads them, an
//! exec failure ended by the tracker, Register's Welcome, and an exchange
//! that admits a worker's events and waits for its commands.

use super::*;
use crate::control::admit::tests::{commands, entries, registered, running, send, submission, worker};
use crate::control::dispatch::tests::Scratch;
use crate::execution::codes::Outcome;
use crate::execution::ids::{ActivationId, AttemptRef, BootId, RunId};
use crate::execution::state::AttemptPhase;
use crate::execution::wire::{Command, Cursors, EventBody, Inventory};
use crate::hub::Who;
use serde_json::json;

const REQ: &str = "d799ea38df6c4621924c0e6580551bf0";

fn exec_start(core: &crate::hub::Core, a: AttemptRef) -> ExecStart {
    let c = core.store.conn();
    let b = cs::binding_of(c, a).unwrap().unwrap();
    let (activation, _) = cs::activation_of(c, b.binding_id).unwrap().unwrap_or((ActivationId(cs::new_id()), String::new()));
    ExecStart {
        control: cs::control_id(c).unwrap(),
        attempt: a,
        binding: b.binding_id,
        generation: b.generation,
        activation,
        session: b.session.clone().unwrap_or_default(),
        block: b.block.clone().unwrap_or_default(),
    }
}

/// `started` is the control plane's admission, as the `/exec` handler reads it:
/// admitted (A11, with the claim, and again idempotently); admitted on a
/// docket put on hold meanwhile, with a note (as M0's `settle`); refused for a
/// run canceled meanwhile (the worker then stops it, A21); refused for a
/// docket whose pen left (the worker closes the pane, `NotAdmitted`).
#[tokio::test]
async fn admission_answers_as_the_exec_handler_reads_it() {
    let mut core = crate::control::admit::tests::core();
    let (acc, me, _, _) = registered(&mut core, REQ, "block:91");
    let x = exec_start(&core, me);
    let shared = Shared::new(core);
    let admit = HubAdmit(shared.clone());
    assert_eq!(admit.started(&x), Admission::Admitted);
    assert_eq!(admit.started(&x), Admission::Admitted, "a retried /exec answers at once");
    {
        let core = shared.lock();
        assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Running);
        assert_eq!(entries(&core, &acc.docket).iter().filter(|e| e.kind == "claim").count(), 1);
        assert!(core.agents.by_block.contains_key("block:91"), "adopted after the commit");
    }
    // Put on hold meanwhile: it starts anyway, and the record says so.
    let mut core = crate::control::admit::tests::core();
    let (acc, me, _, _) = registered(&mut core, "1f2e3d4c5b6a79880a9b8c7d6e5f4a3b", "block:94");
    core.append(&acc.docket, "set", &Who::Owner, None, json!({ "hold": "waiting on review" })).unwrap();
    let x = exec_start(&core, me);
    let shared = Shared::new(core);
    assert_eq!(HubAdmit(shared.clone()).started(&x), Admission::Admitted);
    let core = shared.lock();
    assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Running);
    let note = entries(&core, &acc.docket).into_iter().rev().find(|e| e.kind == "note" && e.data.get("via").is_none()).unwrap();
    assert!(note.body.unwrap().contains("was put on hold (waiting on review) as it started"));
    drop(core);
    // Canceled meanwhile.
    let mut core = crate::control::admit::tests::core();
    let (acc, me, _, _) = registered(&mut core, "2c3d4e5f60718293a4b5c6d7e8f90a1b", "block:92");
    let x = exec_start(&core, me);
    let shared = Shared::new(core);
    crate::control::dispatch::cancel(
        &shared,
        &crate::control::dispatch::Submitter::Owner,
        acc.run,
        crate::control::dispatch::Cancel { expected_revision: None, expected_attempt: None, pane: crate::control::dispatch::Pane::Close, reason: None, command: None },
    )
    .unwrap();
    assert_eq!(HubAdmit(shared.clone()).started(&x), Admission::Refused { reason: ReasonCode::CanceledByOwner, canceled: true });
    // The docket's pen left.
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-d1-admit-{}", cs::new_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let (mut core, _) = crate::hub::fleet_tests::mbp_with_studio(&dir);
    crate::control::admit::tests::enroll(&mut core);
    let (acc, me, _, _) = registered(&mut core, "6b1f0e2d3c4a59687a6b5c4d3e2f1a0b", "block:93");
    crate::hub::fleet_tests::pen_to_studio(&mut core, &acc.docket);
    let x = exec_start(&core, me);
    let shared = Shared::new(core);
    assert_eq!(HubAdmit(shared.clone()).started(&x), Admission::Refused { reason: ReasonCode::DocketNotWritable, canceled: false });
    assert_eq!(cs::attempt(shared.lock().store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Starting, "nothing admitted");
}

/// Settle's wake: a tracker release of an embedded
/// attempt (its pane gone) queues a Settle, and the embedded link hands it
/// to the worker at once, not after its idle exchange's 10 s.
#[tokio::test]
async fn a_tracker_release_hands_its_settle_on_at_once() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Scratch::new("settle", json!({})).await;
    let (status, v) = h.post_start(json!({ "app": "claude", "cwd": h.work, "prompt": "Fix it" }), None).await;
    assert_eq!(status, 200, "{v}");
    let run = RunId::parse(v["run"].as_str().unwrap()).unwrap();
    let block = v["block"].as_str().unwrap().to_string();
    let me = AttemptRef { run, n: 1 };
    let principal = cs::worker_principal(h.w.worker);
    // The link goes idle: its exchange waits on the outbox.
    tokio::time::sleep(Duration::from_millis(500)).await;
    crate::agents::TEST_RECEIPTS.with(|r| *r.borrow_mut() = Some(h.w.signer.clone()));
    crate::agents::gone_for_good(&mut h.shared.lock(), &block);
    crate::agents::TEST_RECEIPTS.with(|r| *r.borrow_mut() = None);
    let t = std::time::Instant::now();
    assert_eq!(cs::attempt(h.shared.lock().store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Ended);
    let settled = |core: &crate::hub::Core| {
        let c = core.store.conn();
        let queued: i64 = c.query_row("SELECT count(*) FROM exec_outbox WHERE body LIKE '%\"type\":\"settle\"%'", [], |r| r.get(0)).unwrap();
        queued == 1 && !cs::outbox_pending(c, &principal).unwrap().iter().any(|c| matches!(&c.body, Command::Settle(s) if s.attempt == me))
    };
    h.until("the worker took the Settle", || settled(&h.shared.lock())).await;
    assert!(t.elapsed() < Duration::from_secs(3), "the Settle waited {:?}: the link wasn't woken", t.elapsed());
}

/// An exec that fails after its admission ends the attempt through
/// the tracker (A19t, `failed`, `exec_failed`), in one commit with its
/// pane's release, with the worker's `observed_exit` receipt; `Settle`
/// follows to the worker, and the tracker forgets the pane.
#[tokio::test]
async fn an_exec_failure_after_admission_ends_through_the_tracker() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let h = Scratch::new("n10", json!({})).await;
    let (status, v) = h.post_start(json!({ "app": "claude", "cwd": h.work, "prompt": "Fix it" }), None).await;
    assert_eq!(status, 200, "{v}");
    let run = RunId::parse(v["run"].as_str().unwrap()).unwrap();
    let (d, block) = (v["docket"].as_str().unwrap().to_string(), v["block"].as_str().unwrap().to_string());
    let me = AttemptRef { run, n: 1 };
    let x = exec_start(&h.shared.lock(), me);
    // The tracker signs with the installed worker's key; this test's worker isn't installed.
    crate::agents::TEST_RECEIPTS.with(|r| *r.borrow_mut() = Some(h.w.signer.clone()));
    HubAdmit(h.shared.clone()).exec_failed(&x, "no such file: claude");
    crate::agents::TEST_RECEIPTS.with(|r| *r.borrow_mut() = None);
    let core = h.shared.lock();
    let c = core.store.conn();
    let a = cs::attempt(c, me).unwrap().unwrap();
    assert_eq!((a.phase, a.outcome, a.end_reason), (AttemptPhase::Ended, Some(Outcome::Failed), Some(ReasonCode::ExecFailed)));
    let receipt = a.receipt.expect("an observed_exit receipt");
    let blob = core.store.blob(receipt.hex()).unwrap().expect("its blob");
    let env: crate::record::Envelope = serde_json::from_slice(&blob).unwrap();
    env.verify_as(crate::execution::receipt::RECEIPT_PAYLOAD_TYPE, |k| k == h.w.signer.keyid()).expect("signed by the worker's key");
    let e = entries(&core, &d);
    assert_eq!(e.iter().filter(|x| x.kind == "release" && x.data["block"] == block.as_str()).count(), 1);
    let ended = e.iter().find(|x| x.kind == "observed" && x.data["event"] == "ended").unwrap();
    assert_eq!((ended.data["outcome"].as_str(), ended.data["reason"].as_str()), (Some("failed"), Some("exec_failed")));
    assert!(
        cs::outbox_pending(c, &cs::worker_principal(h.w.worker)).unwrap().iter().any(|c| matches!(&c.body, Command::Settle(s) if s.attempt == me)) || {
            // The link may have handed it on already: then it's acked.
            c.query_row("SELECT count(*) FROM exec_outbox WHERE body LIKE '%\"type\":\"settle\"%'", [], |r| r.get::<_, i64>(0)).unwrap() == 1
        }
    );
    assert!(!core.agents.by_block.contains_key(&block));
}

/// A test link to a hub whose worker is admission's test worker.
pub(super) fn link(shared: &Shared) -> Embedded {
    let mut core = shared.lock();
    let control = core.store.write(|tx| cs::control_id(tx.conn())).unwrap();
    Embedded { shared: shared.clone(), control, worker: worker(), outbox: core.runs.outbox.clone(), w: None }
}

pub(super) fn register(l: &Embedded, held: &[AttemptRef], written: Vec<StreamCursor>) -> Register {
    let inventory: Inventory = serde_json::from_value(json!({
        "revision": 1,
        "runtimes": [{ "instance": "host-studio", "boot": "rex-boot-2", "coverage": { "coverage": "complete" }, "panes": [], "unmanaged": 0 }],
        "launches": [],
        "reservations": held.iter().map(|a| json!({ "offer": cs::new_id().hex(), "attempt": a, "slots": 1, "boot": cs::new_id().hex(), "lease_until_mono_ms": 0, "state": "held" })).collect::<Vec<_>>(),
        "capacity": { "slots_free": 1, "slots_total": 1, "unmanaged_agents": 0, "disk_free_mb": 0, "draining": false }
    }))
    .unwrap();
    Register {
        v: wire::PROTOCOL_MAJOR,
        minor_min: 0,
        minor_max: 0,
        control: l.control,
        principal: crate::control::admit::tests::principal(),
        boot: BootId(cs::new_id()),
        capabilities: None,
        pools: Vec::new(),
        inventory,
        cursors: Cursors { commands_acked: 0, written },
        config_report: None,
    }
}

/// Register on the embedded link: a new session and connection; the worker's
/// Rex kept as its runtime (one driver per Rex); its streams' committed
/// cursors; and a verdict per attempt it holds: `stop` for a run canceled
/// meanwhile, `void` for one this control plane doesn't know, else
/// `continue`. Another worker's Register is refused.
#[tokio::test]
async fn register_answers_welcome_with_a_verdict_for_each_attempt() {
    let mut core = crate::control::admit::tests::core();
    let (going, me, _) = running(&mut core, REQ, "block:91");
    let (canceled, other, _) = running(&mut core, "2c3d4e5f60718293a4b5c6d7e8f90a1b", "block:92");
    let shared = Shared::new(core);
    crate::control::dispatch::cancel(
        &shared,
        &crate::control::dispatch::Submitter::Owner,
        canceled.run,
        crate::control::dispatch::Cancel { expected_revision: None, expected_attempt: None, pane: crate::control::dispatch::Pane::Close, reason: None, command: None },
    )
    .unwrap();
    // An attempt the control plane ended (a keep-pane cancel): it holds nothing now.
    let (gone, done, _) = {
        let mut core = shared.lock();
        running(&mut core, "6b1f0e2d3c4a59687a6b5c4d3e2f1a0b", "block:93")
    };
    crate::control::dispatch::cancel(
        &shared,
        &crate::control::dispatch::Submitter::Owner,
        gone.run,
        crate::control::dispatch::Cancel { expected_revision: None, expected_attempt: None, pane: crate::control::dispatch::Pane::Keep, reason: None, command: None },
    )
    .unwrap();
    let l = link(&shared);
    let stranger = AttemptRef { run: RunId(cs::new_id()), n: 1 };
    let written = vec![StreamCursor { stream: Stream::Attempt { attempt: me }, seq: 99 }];
    let w = l.register(register(&l, &[me, other, stranger, done], written)).await.unwrap();
    assert_eq!((w.header.connection, w.header.control, w.header.principal), (1, l.control, crate::control::admit::tests::principal()));
    let verdict = |a: AttemptRef| w.resume.iter().find(|v| v.attempt == a).map(|v| v.verdict);
    assert_eq!((verdict(me), verdict(other), verdict(stranger)), (Some(Verdict::Continue), Some(Verdict::Stop), Some(Verdict::Void)));
    assert_eq!(verdict(done), Some(Verdict::Void), "an attempt that ended is no longer held: void");
    assert_eq!(w.acks, [StreamCursor { stream: Stream::Attempt { attempt: me }, seq: 4 }], "what's committed, not what it wrote");
    let core = shared.lock();
    let rt: String = core.store.conn().query_row("SELECT worker_id FROM exec_runtimes WHERE instance = 'host-studio'", [], |r| r.get(0)).unwrap();
    assert_eq!(rt, worker().hex());
    drop(core);
    let w2 = l.register(register(&l, &[], Vec::new())).await.unwrap();
    assert_eq!(w2.header.connection, 2, "a new connection each Register");
    let _ = going;
    let mut wrong = register(&l, &[], Vec::new());
    wrong.principal = Principal::Worker { worker: WorkerId(cs::new_id()), enrollment: 1 };
    assert!(l.register(wrong).await.is_err());
}

/// An exchange on the embedded link admits the worker's events in
/// one commit and answers with the cursors and what waits for it (here the
/// Prepare its reservation leads to); an idle one waits until a command is
/// queued, then hands it over; the commands it journaled are acknowledged.
#[tokio::test]
async fn an_exchange_admits_events_and_waits_for_commands() {
    let mut core = crate::control::admit::tests::core();
    let acc = crate::control::accept::submit_in(&mut core, &submission(crate::control::admit::tests::spec_a(), REQ)).unwrap();
    crate::control::dispatch::place(&mut core, acc.run).unwrap();
    let me = AttemptRef { run: acc.run, n: 1 };
    let offer = cs::attempt(core.store.conn(), me).unwrap().unwrap().offer_id.unwrap();
    let shared = Shared::new(core);
    let l = link(&shared);
    let w = l.register(register(&l, &[], Vec::new())).await.unwrap();
    let ev = crate::control::admit::tests::event(me, 1, &EventBody::Reserved { offer, workspace: None });
    let req = ExchangeRequest {
        header: w.header.clone(),
        ack_commands: 0,
        events: vec![ev],
        inventory: None,
        wait_ms: 0,
        rpc_replies: Vec::new(),
        config_report: None,
        capabilities: None,
    };
    let r = l.exchange(req).await.unwrap();
    assert_eq!(r.acks, [StreamCursor { stream: Stream::Attempt { attempt: me }, seq: 1 }]);
    let kinds: Vec<&str> = r
        .commands
        .iter()
        .map(|c| {
            if matches!(c.body, Command::Offer(_)) {
                "offer"
            } else if matches!(c.body, Command::Prepare(_)) {
                "prepare"
            } else {
                "other"
            }
        })
        .collect();
    assert_eq!(kinds, ["offer", "prepare"], "the Prepare follows the reservation");
    assert_eq!(cs::attempt(shared.lock().store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Reserved);
    // Both journaled: acknowledged, and an idle exchange waits.
    let idle = ExchangeRequest {
        header: w.header.clone(),
        ack_commands: 2,
        events: Vec::new(),
        inventory: None,
        wait_ms: 5_000,
        rpc_replies: Vec::new(),
        config_report: None,
        capabilities: None,
    };
    let waiting = tokio::spawn({
        let l = Embedded { shared: l.shared.clone(), control: l.control, worker: l.worker, outbox: l.outbox.clone(), w: None };
        async move { l.exchange(idle).await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!waiting.is_finished(), "nothing to hand over yet");
    send(&mut shared.lock(), me, &[EventBody::Prepared { cwd: "/Users/you/git/api".into(), head: None, tree: None }]);
    shared.lock().runs.outbox.notify_one();
    let r = tokio::time::timeout(Duration::from_secs(2), waiting).await.expect("woken by the outbox").unwrap().unwrap();
    assert!(r.commands.iter().any(|c| matches!(c.body, Command::Bind(_))), "{:?}", r.commands);
    assert!(commands(&shared.lock()).iter().all(|c| !matches!(c.body, Command::Offer(_) | Command::Prepare(_))), "acknowledged");
}

/// A file-backed hub at `dir`, as `wh serve` opens one: mbp's.
fn reopen(dir: &std::path::Path) -> crate::hub::Core {
    let store = crate::store::Store::open(&dir.join("wheelhouse.db")).unwrap();
    let s = crate::identity::Settings { node: Some("mbp".into()), prefix: Some("D".into()), serve: Vec::new(), answer: Vec::new(), phone_origin: None };
    let id = crate::identity::resolve(&s, &store.fleet_recorded().unwrap()).unwrap();
    crate::hub::Core::new_as(store, crate::record::Keyring::open(&dir.join("keys")).unwrap(), "you", id).unwrap()
}

/// T05's control-side kill points in the dispatcher: `dispatch.commit`
/// (the Offer is in the outbox, and the worker gets it once its link
/// registers again) and `activate.issued` (the control plane committed the
/// Activate, the worker wasn't told: it's resent from the outbox), across a
/// real restart of the hub's store, with nothing acknowledged before it.
#[tokio::test]
async fn t05_what_the_dispatcher_committed_reaches_the_worker_after_a_restart() {
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-d1-t05-{}", cs::new_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let (offered, activated) = {
        let (mut core, _) = crate::hub::fleet_tests::mbp_with_studio(&dir);
        crate::control::admit::tests::enroll(&mut core);
        let acc = crate::control::accept::submit_in(&mut core, &submission(crate::control::admit::tests::spec_a(), REQ)).unwrap();
        crate::control::dispatch::place(&mut core, acc.run).unwrap();
        let (_, me, _, act) = registered(&mut core, "2c3d4e5f60718293a4b5c6d7e8f90a1b", "block:91");
        assert_eq!(act.attempt, me);
        (AttemptRef { run: acc.run, n: 1 }, act.activation)
        // The hub stops here: nothing was handed to the worker.
    };
    let shared = Shared::new(reopen(&dir));
    let l = link(&shared);
    let w = l.register(register(&l, &[], Vec::new())).await.unwrap();
    let r = l
        .exchange(ExchangeRequest {
            header: w.header.clone(),
            ack_commands: 0,
            events: Vec::new(),
            inventory: None,
            wait_ms: 0,
            rpc_replies: Vec::new(),
            config_report: None,
            capabilities: None,
        })
        .await
        .unwrap();
    assert!(r.commands.iter().any(|c| matches!(&c.body, Command::Offer(o) if o.attempt == offered)), "dispatch.commit: the Offer, after the restart");
    let activates: Vec<_> = r.commands.iter().filter_map(|c| if let Command::Activate(a) = &c.body { Some(a.activation) } else { None }).collect();
    assert_eq!(activates, [activated], "activate.issued: the same Activate, once");
}

/// When the worker says no `Bound` (its wrapper registered after the hub's
/// mirror showed the pane), admission's A7 on `registered`
/// writes the pending binding and activates it, and the exec fills in its
/// session and window (the launch's, else the mirror's) and the name Rex
/// shows: the run then answers as bound. (Found by the fleet suite's slow
/// start, which stayed Starting.)
#[tokio::test]
async fn with_no_bound_the_exec_fills_in_the_pane_and_the_run_binds() {
    use crate::control::admit::tests::last_bind;
    let mut core = crate::control::admit::tests::core();
    let acc = crate::control::accept::submit_in(&mut core, &submission(crate::control::admit::tests::spec_a(), REQ)).unwrap();
    crate::control::dispatch::place(&mut core, acc.run).unwrap();
    let me = AttemptRef { run: acc.run, n: 1 };
    let offer = cs::attempt(core.store.conn(), me).unwrap().unwrap().offer_id.unwrap();
    send(&mut core, me, &[EventBody::Reserved { offer, workspace: None }]);
    crate::control::dispatch::drive(&mut core).unwrap();
    send(&mut core, me, &[EventBody::Prepared { cwd: "/Users/you/git/api".into(), head: None, tree: None }]);
    let bind = last_bind(&core, me);
    send(&mut core, me, &[EventBody::Registered { binding: bind.binding, block: "block:91".into() }]);
    let act = commands(&core).into_iter().find_map(|c| if let Command::Activate(a) = c.body { Some(a) } else { None }).expect("activated at its registration");
    // Rex named it after its program first: the Bind's name is kept.
    // A session name of its own, pinned to this Mac: tests of remote Rex
    // hosts remember fake-rex's `session:wheelhouse` as theirs in the
    // process-wide host map, and a pane on another host isn't filled in.
    crate::runtime::rex::remember("session:emb-here", None);
    crate::runtime::rex::remember("block:91", None);
    let mut p = crate::mirror::Pane::new("session:emb-here", "block:91");
    p.label = "claude".into();
    p.window_id = Some("window:7".into());
    core.mirror.panes.insert("block:91".into(), p);
    let x = ExecStart {
        control: cs::control_id(core.store.conn()).unwrap(),
        attempt: me,
        binding: bind.binding,
        generation: 1,
        activation: act.activation,
        session: String::new(),
        block: "block:91".into(),
    };
    let shared = Shared::new(core);
    assert_eq!(HubAdmit(shared.clone()).started(&x), Admission::Admitted);
    let core = shared.lock();
    let b = cs::binding_of(core.store.conn(), me).unwrap().unwrap();
    assert_eq!((b.session.as_deref(), b.window.as_deref(), b.label.as_str()), (Some("session:emb-here"), Some("window:7"), acc.docket.as_str()));
    assert!(matches!(crate::control::dispatch::bound_now(core.store.conn(), acc.run).unwrap(), Some(crate::control::dispatch::Bound::Running { .. })));
}

/// T05's `launch.created`, under load: the hub died after
/// Rex made the pane and before the create's reply was journaled, and the
/// wrapper had registered first, so no `Bound` came. After the restart
/// its exec came before the hub's mirror read the pane again: the exec had
/// no session to fill in (R2-8), the attempt ran with a binding that had
/// none, and `bound_now` never answered. The start route (and its replay)
/// waited out its 44 s and said 502 "wasn't running" for an agent that
/// runs. Now `until_bound` fills the session in from the mirror once it
/// shows the pane, and the route answers.
#[tokio::test]
async fn an_exec_before_the_mirror_shows_the_pane_still_binds() {
    use crate::control::admit::tests::last_bind;
    let mut core = crate::control::admit::tests::core();
    let acc = crate::control::accept::submit_in(&mut core, &submission(crate::control::admit::tests::spec_a(), REQ)).unwrap();
    crate::control::dispatch::place(&mut core, acc.run).unwrap();
    let me = AttemptRef { run: acc.run, n: 1 };
    let offer = cs::attempt(core.store.conn(), me).unwrap().unwrap().offer_id.unwrap();
    send(&mut core, me, &[EventBody::Reserved { offer, workspace: None }]);
    crate::control::dispatch::drive(&mut core).unwrap();
    send(&mut core, me, &[EventBody::Prepared { cwd: "/Users/you/git/api".into(), head: None, tree: None }]);
    let bind = last_bind(&core, me);
    send(&mut core, me, &[EventBody::Registered { binding: bind.binding, block: "block:91".into() }]);
    let act = commands(&core).into_iter().find_map(|c| if let Command::Activate(a) = c.body { Some(a) } else { None }).expect("activated at its registration");
    // The mirror hasn't read the pane yet (the hub just started).
    let x = ExecStart {
        control: cs::control_id(core.store.conn()).unwrap(),
        attempt: me,
        binding: bind.binding,
        generation: 1,
        activation: act.activation,
        session: String::new(),
        block: "block:91".into(),
    };
    let shared = Shared::new(core);
    assert_eq!(HubAdmit(shared.clone()).started(&x), Admission::Admitted);
    assert_eq!(cs::attempt(shared.lock().store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Running);
    // The route waits: nothing to answer with yet.
    let waited = crate::control::dispatch::until_bound(&shared, acc.run, std::time::Duration::from_millis(200)).await;
    assert!(matches!(waited, crate::control::dispatch::Bound::Waiting { .. }), "{waited:?}");
    // Then the mirror reads the pane, and the route answers with it.
    // A session name of its own, pinned to this Mac: tests of remote Rex
    // hosts remember fake-rex's `session:wheelhouse` as theirs in the
    // process-wide host map, and a pane on another host isn't filled in.
    crate::runtime::rex::remember("session:emb-here", None);
    crate::runtime::rex::remember("block:91", None);
    let mut p = crate::mirror::Pane::new("session:emb-here", "block:91");
    p.window_id = Some("window:7".into());
    shared.lock().mirror.panes.insert("block:91".into(), p);
    let got = crate::control::dispatch::until_bound(&shared, acc.run, std::time::Duration::from_secs(3)).await;
    let b = cs::binding_of(shared.lock().store.conn(), me).unwrap().unwrap();
    match got {
        crate::control::dispatch::Bound::Running { created, .. } => {
            assert_eq!((created.session_id.as_str(), created.window_id.as_deref(), created.block_id.as_str()), ("session:emb-here", Some("window:7"), "block:91"));
        }
        other => panic!("the attempt runs, but its binding has no session ({:?}), so the start route never answers: {other:?}", b.session),
    }
    assert_eq!(b.session.as_deref(), Some("session:emb-here"), "kept on the binding");
}

/// A wrapper registered with no `Bound` after it: its binding has no
/// session. An `/exec` the control plane
/// refuses (here, its run canceled) fills in nothing; one it admits fills
/// in the pane in its own commit.
#[test]
fn r3_r2_8_a_refused_exec_fills_in_nothing() {
    let mut core = crate::control::admit::tests::core();
    let (acc, me, bind) = crate::control::admit::tests::reserved_and_prepared(&mut core, "8e8e8e8e8e8e8e8e8e8e8e8e8e8e8e8e");
    send(&mut core, me, &[EventBody::Registered { binding: bind.binding, block: "block:98".into() }]);
    assert!(cs::binding_of(core.store.conn(), me).unwrap().unwrap().session.is_none());
    let mut x = exec_start(&core, me);
    x.session = "session:wh-1".into();
    crate::control::dispatch::cancel_locked(
        &mut core,
        &crate::control::dispatch::Submitter::Owner,
        acc.run,
        crate::control::dispatch::Cancel::plain(crate::control::dispatch::Pane::Close, None),
    )
    .unwrap();
    let shared = Shared::new(core);
    assert_eq!(HubAdmit(shared.clone()).started(&x), Admission::Refused { reason: ReasonCode::CanceledByOwner, canceled: true });
    assert!(cs::binding_of(shared.lock().store.conn(), me).unwrap().unwrap().session.is_none(), "refused: nothing filled in");
}

/// The dispatcher's boot step, before anything is accepted, runs in
/// `install_booted`, which `serve` calls before it serves, so a run
/// submitted in the boot window is never taken for one the last boot left.
#[test]
fn r5_the_boot_step_runs_before_anything_is_served() {
    let src = include_str!("../embedded.rs");
    let i = src.find("pub fn install_booted(").unwrap();
    let body = &src[i..src[i..].find("\n}\n").map(|j| i + j).unwrap()];
    assert!(body.contains("crate::control::dispatch::settle_left(shared);"), "{body}");
    let main = include_str!("../../main.rs");
    let booted = main.find("control::embedded::install_booted(&shared);").unwrap();
    let served = main.find("supervise(\"the dispatcher\"").unwrap();
    assert!(booted < served, "install_booted before the dispatcher and the server");
}

/// Embedded Register writes `exec_workers.minor` and `features`,
/// returns the negotiated set in Welcome, preserves `features` when
/// `capabilities` is None, and supersedes unsupported outbox rows on downgrade.
#[tokio::test]
async fn r2_nit1_embedded_register_writes_minor_features_and_supersedes_outbox() {
    let core = crate::control::admit::tests::core();
    let shared = Shared::new(core);
    let l = link(&shared);
    let principal = cs::worker_principal(worker());

    // Register at minor 1 with minor-1 features plus an unknown feature.
    let mut r1 = register(&l, &[], Vec::new());
    r1.minor_min = 0;
    r1.minor_max = wire::PROTOCOL_MINOR;
    let fix: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/execution/v1/wire/register-welcome.json")).unwrap())
            .unwrap();
    let mut caps: crate::execution::worker::Capabilities = serde_json::from_value(fix["register"]["capabilities"].clone()).unwrap();
    caps.features = ["activation.exec_gate", "lineages.v1", "checkpoints.v1", "bogus.v9"].into_iter().map(String::from).collect();
    r1.capabilities = Some(caps);
    let w1 = l.register(r1).await.unwrap();
    assert_eq!(w1.header.minor, wire::PROTOCOL_MINOR);
    assert!(w1.features.contains("activation.exec_gate"));
    assert!(w1.features.contains("lineages.v1"), "Welcome must carry negotiated minor-1 features");
    assert!(w1.features.contains("checkpoints.v1"));
    assert!(!w1.features.contains("bogus.v9"));
    {
        let core = shared.lock();
        let c = core.store.conn();
        let (minor, feat_json): (i64, Option<String>) =
            c.query_row("SELECT minor, features FROM exec_workers WHERE worker_id = ?1", [worker().hex()], |x| Ok((x.get(0)?, x.get(1)?))).unwrap();
        assert_eq!(minor, i64::from(wire::PROTOCOL_MINOR), "exec_workers.minor written on embedded Register");
        let stored: std::collections::BTreeSet<String> = serde_json::from_str(feat_json.as_deref().expect("exec_workers.features written")).unwrap();
        assert_eq!(stored, w1.features);
        // Pushing a minor-1 command succeeds once lineages.v1 is negotiated.
        cs::outbox_push(
            c,
            &principal,
            wire::Lane::Control,
            None,
            None,
            Command::ReleaseLineage(wire::ReleaseLineage { lineage: "build:D-40".into(), generation: 1 }),
            "2026-12-14T00:00:00.000Z",
        )
        .unwrap();
    }

    // Re-register at minor 1 with capabilities: None keeps features and does not supersede.
    let mut r_keep = register(&l, &[], Vec::new());
    r_keep.minor_min = 0;
    r_keep.minor_max = wire::PROTOCOL_MINOR;
    r_keep.capabilities = None;
    let w_keep = l.register(r_keep).await.unwrap();
    assert_eq!(w_keep.features, w1.features, "capabilities: None keeps negotiated features");
    assert!(cs::outbox_superseded(shared.lock().store.conn(), &principal, cs::SUPERSEDED_FEATURE).unwrap().is_empty());

    // Downgrade to minor 0: ReleaseLineage is superseded in place as ReleaseOffer.
    let mut r0 = register(&l, &[], Vec::new());
    r0.minor_min = 0;
    r0.minor_max = 0;
    r0.capabilities = None;
    let w0 = l.register(r0).await.unwrap();
    assert_eq!(w0.header.minor, 0);
    assert!(w0.features.contains("activation.exec_gate"));
    assert!(!w0.features.contains("lineages.v1"));
    let core = shared.lock();
    let c = core.store.conn();
    let sup = cs::outbox_superseded(c, &principal, cs::SUPERSEDED_FEATURE).unwrap();
    assert_eq!(sup.len(), 1, "embedded Register must supersede unsupported pending outbox rows");
    let pending = cs::outbox_pending(c, &principal).unwrap();
    assert!(matches!(pending[0].body, Command::ReleaseOffer(_)));
}
