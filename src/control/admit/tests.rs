//! Admission's tests, and the helpers the control plane's other tests
//! share: an enrolled embedded worker, vector A's spec, and a run driven
//! from accept to Running through the events the worker sends.

use super::*;
use crate::control::accept::{self, Accepted, Submission};
use crate::execution::ids::{EventId, OfferId, RequestId, RunId};
use crate::execution::spec::{AgentApp, AgentProfile, Placement, Priority, PromptSpec, Resources, RoleKind, RoleSpec, RunSpec, Target, WorkspaceSpec};
use crate::hub::Core;
use crate::record::Key;

pub(crate) const WORKER: &str = "5f0c2a9be1d84f7aa0c3e6d1b2f49a77";

/// M1's embedded worker key: the fixtures' seed, bytes 0 to 31.
pub(crate) fn worker_key() -> Key {
    Key::from_seed("worker", &(0u8..32).collect::<Vec<_>>()).unwrap()
}

pub(crate) fn worker() -> WorkerId {
    WorkerId::parse(WORKER).unwrap()
}

/// The control plane enrolls its embedded worker, as M1-C's boot does,
/// and its link registers (M3: the scheduler places only on a worker it
/// can reach, §18.3 row 2).
pub(crate) fn enroll(core: &mut Core) {
    cs::enroll_embedded(core.store.conn(), worker(), "mbp", &worker_key().keyid(), &crate::time::now_ms()).unwrap();
    link(core);
}

/// A test hub with its embedded worker, its link registered.
pub(crate) fn core() -> Core {
    let mut c = crate::hub::test_core();
    enroll(&mut c);
    c
}

/// What the embedded worker's register leaves (M3): its capabilities on its
/// row, as `control::embedded` writes them, and its link registered, so the
/// scheduler finds it reachable and able (§18.3 rows 2 and 7 to 11).
pub(crate) fn link(core: &mut Core) {
    let caps = embedded_caps();
    core.store.conn().execute("UPDATE exec_workers SET capabilities = ?2 WHERE worker_id = ?1", params![worker().hex(), serde_json::to_string(&caps).unwrap()]).unwrap();
    core.runs.set_linked();
}

/// The embedded worker's capabilities as `worker::link` reports them: its
/// Rex, registered folders, every agent, unlimited slots.
pub(crate) fn embedded_caps() -> crate::execution::worker::Capabilities {
    use crate::execution::worker::{AgentCap, Capabilities, CreateIdempotency, InputCaps, Limits, ProtocolRange, RuntimeCap, RuntimeKind, WorkspaceCaps};
    let agent = |app| AgentCap { app, version: None, hooks: true, models: vec![] };
    Capabilities {
        protocol: ProtocolRange { major: 1, minor_min: 0, minor_max: 0 },
        features: ["activation.exec_gate".to_string()].into(),
        os: "macos".into(),
        arch: "aarch64".into(),
        runtimes: vec![RuntimeCap {
            kind: RuntimeKind::Rex,
            version: String::new(),
            instance: "host-studio".into(),
            boot: "boot-studio".into(),
            create_idempotency: CreateIdempotency::None,
            coverage: true,
            input: InputCaps { readiness: true, paste: true, keys: true, answers: vec![AgentApp::ClaudeCode] },
        }],
        agents: vec![agent(AgentApp::ClaudeCode), agent(AgentApp::Codex), agent(AgentApp::Agy), agent(AgentApp::Pi)],
        tools: Default::default(),
        workspace: WorkspaceCaps { folder: true, modes: Default::default(), local_clone: false, bundles: false, repos: Default::default() },
        limits: Limits { slots: u32::MAX, disk_free_mb: 0, max_bundle_mb: 0 },
        ephemeral: false,
    }
}

/// Vector A (§3.2): `wh start "Fix the flaky retry test"` in ~/git/api.
pub(crate) fn spec_a() -> RunSpec {
    RunSpec {
        v: 1,
        target: Target::NewDocket,
        role: RoleSpec { kind: RoleKind::Agent, instance: None, label: None, round: None },
        agent: AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
        prompt: Some(PromptSpec { text: "Fix the flaky retry test".into(), images: Vec::new() }),
        workspace: WorkspaceSpec::Folder { path: "/Users/you/git/api".into() },
        placement: Placement::Pin { worker: worker(), requires: Default::default() },
        resources: Resources { slots: 1 },
        priority: Priority::Interactive,
        title: None,
    }
}

/// A submission from you, as the owner API makes one.
pub(crate) fn submission(spec: RunSpec, request: &str) -> Submission {
    let launch = wire::Launch {
        argv: vec!["claude".into(), "Fix the flaky retry test".into()],
        env: Default::default(),
        unset: Vec::new(),
        cwd: "/Users/you/git/api".into(),
        then_deliver: None,
        token: false,
    };
    Submission {
        principal: "owner".into(),
        request_id: RequestId::parse(request).unwrap(),
        spec,
        supersede: None,
        origin: "api".into(),
        policy: cs::Policy { session_label: "wheelhouse".into(), label: None, shown: Some("~/git/api".into()), launch: Some(launch), rest: Default::default() },
    }
}

/// A1, as the dispatcher commits it (M1-D): an embedded attempt offered on
/// the run's docket's folder, its slot charged provisionally, run placing.
pub(crate) fn offer(core: &mut Core, run: RunId) -> AttemptRow {
    let c = core.store.conn();
    let at = crate::time::now_ms();
    let r = cs::run(c, run).unwrap().unwrap();
    let n = cs::attempts(c, run).unwrap().len() as u32 + 1;
    cs::insert_attempt(
        c,
        &cs::NewAttempt {
            run_id: run,
            n,
            worker_id: worker(),
            kind: AttemptKind::Embedded,
            phase: AttemptPhase::Offered,
            offer_id: Some(OfferId(cs::new_id())),
            workspace_key: Some(&format!("folder:{WORKER}:/Users/you/git/api")),
            placement: None,
            at: &at,
        },
    )
    .unwrap();
    cs::allocate(c, AttemptRef { run, n }, &cs::slot_class(worker()), 1, "provisional", &at).unwrap();
    let mut placing = r.clone();
    placing.status = RunStatus::Placing;
    placing.current_n = Some(n);
    placing.queue = None;
    cs::put_run(c, &r, &placing, &at).unwrap();
    cs::attempt(c, AttemptRef { run, n }).unwrap().unwrap()
}

pub(crate) fn principal() -> Principal {
    Principal::Worker { worker: worker(), enrollment: 1 }
}

/// A worker's event on an attempt's stream at `seq`, its bytes exact.
pub(crate) fn event(a: AttemptRef, seq: u64, body: &EventBody) -> WireEvent {
    let bytes = serde_json::to_string(body).unwrap();
    WireEvent { stream: Stream::Attempt { attempt: a }, seq, event: EventId(cs::new_id()), lane: Lane::Run, digest: Digest::of(bytes.as_bytes()), bytes }
}

/// Send `bodies` as the next events on `a`'s stream.
pub(crate) fn send(core: &mut Core, a: AttemptRef, bodies: &[EventBody]) -> Batch {
    let committed: i64 = core
        .store
        .conn()
        .query_row(
            "SELECT COALESCE(MAX(committed), 0) FROM exec_cursors WHERE principal = ?1 AND stream = ?2",
            params![principal().tag(), stream_key(&Stream::Attempt { attempt: a })],
            |r| r.get(0),
        )
        .unwrap();
    let events: Vec<WireEvent> = bodies.iter().enumerate().map(|(i, b)| event(a, committed as u64 + 1 + i as u64, b)).collect();
    batch(core, &principal(), &events).unwrap()
}

/// The commands waiting for the embedded worker.
pub(crate) fn commands(core: &Core) -> Vec<wire::WireCommand> {
    cs::outbox_pending(core.store.conn(), &cs::worker_principal(worker())).unwrap()
}

/// The last Bind for an attempt.
pub(crate) fn last_bind(core: &Core, a: AttemptRef) -> wire::Bind {
    cs::binds_of(core.store.conn(), a).unwrap().pop().expect("a Bind was issued")
}

/// What the worker says once its create returned the pane (`Bound`).
pub(crate) fn bound(bind: &wire::Bind, block: &str) -> EventBody {
    EventBody::Bound {
        binding: crate::execution::binding::Binding {
            binding: bind.binding,
            attempt: bind.attempt,
            generation: bind.generation,
            worker: worker(),
            runtime: crate::execution::worker::RuntimeKind::Rex,
            instance: "3f1c2b7a-5d4e-4c3b-9a8f-7e6d5c4b3a21".into(),
            session: "session:wh-1".into(),
            window: Some("window:7".into()),
            block: block.into(),
            label: bind.label.clone(),
            agent_session: None,
            correlation: Some(bind.correlation),
            state: BindingState::Pending,
        },
    }
}

/// A run accepted, offered, reserved, prepared, bound and registered: its
/// Activate waits in the outbox. (accepted, attempt, the Bind, the Activate)
pub(crate) fn registered(core: &mut Core, request: &str, block: &str) -> (Accepted, AttemptRef, wire::Bind, wire::Activate) {
    let acc = accept::submit_in(core, &submission(spec_a(), request)).unwrap();
    let a = offer(core, acc.run);
    let me = a.attempt_ref();
    send(core, me, &[EventBody::Reserved { offer: a.offer_id.unwrap(), workspace: None }, EventBody::Prepared { cwd: "/Users/you/git/api".into(), head: None, tree: None }]);
    let bind = last_bind(core, me);
    send(core, me, &[bound(&bind, block), EventBody::Registered { binding: bind.binding, block: block.into() }]);
    let act = commands(core)
        .into_iter()
        .find_map(|c| match c.body {
            Command::Activate(x) if x.attempt == me => Some(x),
            _ => None,
        })
        .expect("an Activate for the registered wrapper");
    (acc, me, bind, act)
}

/// A run all the way to Running on the embedded worker: the /exec admission.
pub(crate) fn running(core: &mut Core, request: &str, block: &str) -> (Accepted, AttemptRef, BindingId) {
    let (acc, me, bind, act) = registered(core, request, block);
    let s = started_embedded(core, Exec { binding: bind.binding, activation: act.activation, generation: 1 }).unwrap().unwrap();
    assert_eq!(s.edge, Some(Edge::A11));
    (acc, me, bind.binding)
}

pub(crate) fn kinds(core: &Core, docket: &str) -> Vec<String> {
    core.store.entries(docket).unwrap().iter().map(|s| s.entry().unwrap().kind).collect()
}

pub(crate) fn entries(core: &Core, docket: &str) -> Vec<crate::record::Entry> {
    core.store.entries(docket).unwrap().iter().map(|s| s.entry().unwrap()).collect()
}

/// success.json's path (T04, T05's happy path): accept, then A1, A2, A5,
/// A7 twice, A10, and the /exec admission's A11. The run is at revision 5
/// and its attempt at 6 (1 at A1, 2 Reserved, 3 Prepared, 4 Bound, 5
/// Registered, 6 Started); the binding is live; the record is the
/// fixture's four entries: the open, `run requested`, the claim with the
/// run's fields, and the prompt's note (an agent docket opens in
/// progress, so there's no `set`); the pane is tracked on the run's docket.
#[test]
fn a_run_goes_from_its_request_to_running() {
    let mut core = core();
    let (acc, me, binding) = running(&mut core, "d799ea38df6c4621924c0e6580551bf0", "block:91");
    let c = core.store.conn();
    let run = cs::run(c, acc.run).unwrap().unwrap();
    let a = cs::attempt(c, me).unwrap().unwrap();
    assert_eq!((run.status, run.revision, run.current_n, run.origin.as_str(), run.made_docket, run.holds_role), (RunStatus::Running, 5, Some(1), "api", true, true));
    assert_eq!((a.phase, a.revision, a.kind), (AttemptPhase::Running, 6, AttemptKind::Embedded));
    let b = cs::binding(c, binding).unwrap().unwrap();
    assert_eq!((b.state, b.block.as_deref(), b.label.as_str(), b.generation), (BindingState::Live, Some("block:91"), acc.docket.as_str(), 1));
    assert!(b.correlation.is_some());
    let claimed: String = c.query_row("SELECT state FROM exec_allocations WHERE run_id = ?1", [acc.run.hex()], |r| r.get(0)).unwrap();
    assert_eq!(claimed, "claimed");
    assert_eq!(kinds(&core, &acc.docket), ["open", "observed", "claim", "note"]);
    let e = entries(&core, &acc.docket);
    let fixture: Value =
        serde_json::from_str(&std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/execution/v1/api/success.json")).unwrap()).unwrap();
    let want = &fixture["then"]["record"];
    // Each entry's actor and data keys are the fixture's; the values the
    // run's own.
    for (got, want) in [(&e[0], &want[0]), (&e[1], &want[1]), (&e[2], &want[2]), (&e[3], &want[3])] {
        assert_eq!(got.kind, want["kind"].as_str().unwrap());
        assert_eq!(got.actor.typ, want["actor"]["type"].as_str().unwrap());
        let keys = |v: &Value| v.as_object().map(|m| m.keys().cloned().collect::<Vec<_>>()).unwrap_or_default();
        assert_eq!(keys(&got.data), keys(&want["data"]), "{}", got.kind);
    }
    let mut pane = want[2]["data"]["agent"].clone();
    pane["pane"] = Value::String(acc.docket.clone());
    assert_eq!(e[2].data["agent"], pane, "the claim's agent is the pane, named for its docket");
    assert_eq!((e[2].data["attempt"].as_u64(), e[2].data["generation"].as_u64(), e[2].data["worker"].as_str()), (Some(1), Some(1), Some("mbp")));
    assert_eq!(e[2].data["binding"].as_str(), Some(binding.hex().as_str()));
    assert_eq!(e[3].body.as_deref(), Some("Fix the flaky retry test"));
    assert_eq!(core.store.state(&acc.docket).unwrap().unwrap().status, "in_progress");
    assert_eq!(core.agents.by_block.get("block:91").map(|t| t.docket.clone()), Some(acc.docket.clone()), "the pane is tracked on its run's docket before the agent runs (B2)");
    let activation: String = c.query_row("SELECT state FROM exec_activations WHERE binding_id = ?1", [binding.hex()], |r| r.get(0)).unwrap();
    assert_eq!(activation, "consumed");
    assert!(core.verify(&acc.docket).unwrap().ok);
}

/// `/exec` is idempotent (N1, T05's `exec.admitted`): a retried call for a
/// binding already Running answers at once and writes nothing more.
#[test]
fn exec_again_for_a_running_binding_writes_nothing() {
    let mut core = core();
    let (acc, _, bind, act) = registered(&mut core, "11111111111111111111111111111111", "block:5");
    let x = Exec { binding: bind.binding, activation: act.activation, generation: 1 };
    assert_eq!(started_embedded(&mut core, x).unwrap().unwrap().edge, Some(Edge::A11));
    let n = core.store.entries(&acc.docket).unwrap().len();
    let again = started_embedded(&mut core, x).unwrap().unwrap();
    assert_eq!((again.edge, again.docket.as_str(), again.block.as_str()), (None, acc.docket.as_str(), "block:5"));
    assert_eq!(core.store.entries(&acc.docket).unwrap().len(), n);
    assert_eq!(kinds(&core, &acc.docket).iter().filter(|k| *k == "claim").count(), 1, "one claim");
}

/// `/exec`'s refusals (N1): a canceled run, an activation that isn't the
/// binding's; and a docket closed meanwhile starts anyway, with a note.
#[test]
fn exec_refuses_what_it_must_and_starts_on_a_closed_docket_with_a_note() {
    let mut core = core();
    let (acc, me, bind, act) = registered(&mut core, "22222222222222222222222222222222", "block:6");
    let other = ActivationId(cs::new_id());
    let r = started_embedded(&mut core, Exec { binding: bind.binding, activation: other, generation: 1 }).unwrap();
    assert!(matches!(r, Err(NotStarted::Refused(ReasonCode::ActivationRefused, _))), "{r:?}");
    // Closed meanwhile: started all the same, and the record says so.
    core.append(&acc.docket, "set", &Who::Owner, None, json!({ "status": "done" })).unwrap();
    let s = started_embedded(&mut core, Exec { binding: bind.binding, activation: act.activation, generation: 1 }).unwrap().unwrap();
    assert_eq!(s.edge, Some(Edge::A11));
    let e = entries(&core, &acc.docket);
    let note = e.iter().find(|x| x.kind == "note" && x.actor.typ == "hub").expect("a note that it started on a closed docket");
    assert!(note.body.as_deref().unwrap().contains("was done as it started"), "{:?}", note.body);
    assert!(!e.iter().any(|x| x.kind == "set" && x.data["status"] == "in_progress"), "no status moved past done");
    assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Running);

    // A run canceled before its wrapper execs: 409, nothing started.
    let mut core = self::core();
    let (acc, me, bind, act) = registered(&mut core, "33333333333333333333333333333333", "block:7");
    let c = core.store.conn();
    let r0 = cs::run(c, acc.run).unwrap().unwrap();
    let mut r1 = r0.clone();
    r1.desired = Desired::Cancel;
    cs::put_run(c, &r0, &r1, "x").unwrap();
    let n = core.store.entries(&acc.docket).unwrap().len();
    assert_eq!(started_embedded(&mut core, Exec { binding: bind.binding, activation: act.activation, generation: 1 }).unwrap(), Err(NotStarted::Canceled));
    assert_eq!(core.store.entries(&acc.docket).unwrap().len(), n);
    assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Starting);
}

/// V3, not-admitted.json: from Unknown with prior Starting (a create
/// whose reply was lost), the wrapper's retried `/exec` takes A23a; or,
/// its wrapper gone, `NotAdmitted` ends it through A12, not started.
#[test]
fn from_unknown_with_prior_starting_it_starts_or_ends_not_started() {
    let mut core = core();
    let (acc, me, bind, act) = registered(&mut core, "44444444444444444444444444444444", "block:8");
    send(&mut core, me, &[EventBody::CreateUncertain { binding: bind.binding, why: "the reply was lost".into() }]);
    let a = cs::attempt(core.store.conn(), me).unwrap().unwrap();
    assert_eq!((a.phase, a.prior_phase, a.reason), (AttemptPhase::Unknown, Some(AttemptPhase::Starting), Some(ReasonCode::CreateUnknown)));
    assert_eq!(cs::run(core.store.conn(), acc.run).unwrap().unwrap().status, RunStatus::Uncertain);
    let s = started_embedded(&mut core, Exec { binding: bind.binding, activation: act.activation, generation: 1 }).unwrap().unwrap();
    assert_eq!(s.edge, Some(Edge::A23a));
    let a = cs::attempt(core.store.conn(), me).unwrap().unwrap();
    assert_eq!((a.phase, a.prior_phase), (AttemptPhase::Running, None));
    let ev: Vec<String> = entries(&core, &acc.docket).iter().filter(|e| e.kind == "observed").map(|e| e.data["event"].as_str().unwrap_or_default().to_string()).collect();
    assert_eq!(ev, ["requested", "uncertain", "reconciled"]);

    let mut core = self::core();
    let (acc, me, bind, act) = registered(&mut core, "55555555555555555555555555555555", "block:9");
    send(&mut core, me, &[EventBody::CreateUncertain { binding: bind.binding, why: "lost".into() }]);
    let b = send(&mut core, me, &[EventBody::NotAdmitted { activation: act.activation, binding: bind.binding, reason: ReasonCode::WrapperGone }]);
    assert_eq!(b.taken[0].disposition, Disposition::Admitted);
    let a = cs::attempt(core.store.conn(), me).unwrap().unwrap();
    assert_eq!((a.phase, a.outcome, a.end_reason, a.prior_phase), (AttemptPhase::Ended, Some(Outcome::NotStarted), Some(ReasonCode::NotAdmitted), None));
    let run = cs::run(core.store.conn(), acc.run).unwrap().unwrap();
    assert_eq!((run.status, run.outcome, run.holds_role), (RunStatus::Ended, Some(Outcome::NotStarted), false));
    let e = entries(&core, &acc.docket);
    assert!(!e.iter().any(|x| x.kind == "claim" || x.kind == "release"), "no claim, so no release");
    let ended = e.iter().find(|x| x.kind == "observed" && x.data["event"] == "ended").unwrap();
    assert_eq!((ended.data["outcome"].as_str(), ended.data["reason"].as_str()), (Some("not_started"), Some("not_admitted")));
    // A docket made for a run that never started goes, the reason first.
    assert_eq!(kinds(&core, &acc.docket).iter().rev().take(2).cloned().collect::<Vec<_>>(), ["set", "note"]);
    assert_eq!(core.store.state(&acc.docket).unwrap().unwrap().status, "dropped");
    assert_eq!(cs::binding_of(core.store.conn(), me).unwrap(), None, "released");
}

/// V7: an event no row takes is kept `refused` with its reason; the cursor
/// moves past it and nothing else changes.
#[test]
fn a_refused_event_is_kept_with_its_reason() {
    let mut core = core();
    let (acc, me, _, _) = registered(&mut core, "66666666666666666666666666666666", "block:10");
    let before = (cs::attempt(core.store.conn(), me).unwrap().unwrap(), core.store.entries(&acc.docket).unwrap().len());
    // Finishing is a remote attempt's (A18's guard): an embedded one in Starting has no row.
    let b = send(&mut core, me, &[EventBody::Finishing, EventBody::Resumed]);
    assert_eq!(
        b.taken.iter().map(|t| (t.disposition, t.reason)).collect::<Vec<_>>(),
        [(Disposition::Refused, Some(ReasonCode::NoEdge)), (Disposition::Refused, Some(ReasonCode::NoEdge))]
    );
    let rows: Vec<(String, Option<String>)> = {
        let mut st = core.store.conn().prepare("SELECT disposition, reason FROM exec_events WHERE stream = ?1 AND seq > 4 ORDER BY seq").unwrap();
        st.query_map([stream_key(&Stream::Attempt { attempt: me })], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
    };
    assert_eq!(rows, [("refused".to_string(), Some("no_edge".to_string())), ("refused".to_string(), Some("no_edge".to_string()))]);
    assert_eq!(b.acks, [StreamCursor { stream: Stream::Attempt { attempt: me }, seq: 6 }], "the cursor moved past them");
    assert_eq!((cs::attempt(core.store.conn(), me).unwrap().unwrap(), core.store.entries(&acc.docket).unwrap().len()), before);
    // A failed check is refused with its own reason, not no_edge.
    let b = send(&mut core, me, &[EventBody::Registered { binding: BindingId(cs::new_id()), block: "block:10".into() }]);
    assert_eq!((b.taken[0].disposition, b.taken[0].reason), (Disposition::Refused, Some(ReasonCode::IdentityConflict)));
}

/// T05's `admit.commit` and WH-FLEET §6's lost acknowledgment: the same
/// events again are duplicates, answered with the same cursor, and change
/// nothing; another event at a taken place stops its stream and
/// quarantines the attempt (A26); a gap waits for what's missing.
#[test]
fn a_lost_ack_is_a_duplicate_and_a_conflict_stops_the_stream() {
    let mut core = core();
    let acc = accept::submit_in(&mut core, &submission(spec_a(), "77777777777777777777777777777777")).unwrap();
    let a = offer(&mut core, acc.run);
    let me = a.attempt_ref();
    let reserved = event(me, 1, &EventBody::Reserved { offer: a.offer_id.unwrap(), workspace: None });
    let first = batch(&mut core, &principal(), std::slice::from_ref(&reserved)).unwrap();
    let state = (cs::attempt(core.store.conn(), me).unwrap().unwrap(), cs::run(core.store.conn(), acc.run).unwrap().unwrap());
    let again = batch(&mut core, &principal(), std::slice::from_ref(&reserved)).unwrap();
    assert_eq!(again.taken[0].disposition, Disposition::Duplicate);
    assert_eq!(again.acks, first.acks, "the same cursor");
    assert_eq!((cs::attempt(core.store.conn(), me).unwrap().unwrap(), cs::run(core.store.conn(), acc.run).unwrap().unwrap()), state);
    // A gap: 3 before 2.
    let gap = batch(&mut core, &principal(), &[event(me, 3, &EventBody::Preparing { lease_ms: 1 })]).unwrap();
    assert!(gap.taken.is_empty());
    assert_eq!(gap.need.iter().map(|n| n.from_seq).collect::<Vec<_>>(), [2]);
    // Another event at 1: the stream stops and the attempt is quarantined.
    let other = event(me, 1, &EventBody::Preparing { lease_ms: 5 });
    let c = batch(&mut core, &principal(), &[other, event(me, 2, &EventBody::Preparing { lease_ms: 1 })]).unwrap();
    assert_eq!(c.taken.iter().map(|t| t.disposition).collect::<Vec<_>>(), [Disposition::Conflict]);
    let a = cs::attempt(core.store.conn(), me).unwrap().unwrap();
    assert_eq!((a.phase, a.reason), (AttemptPhase::Quarantined, Some(ReasonCode::StreamConflict)));
    let q = entries(&core, &acc.docket).into_iter().filter(|e| e.data["event"] == "quarantined").count();
    assert_eq!(q, 1);
}

/// A8a then A8: a definite NotCreated binds again with a new correlation;
/// a second ends the attempt not started.
#[test]
fn not_created_binds_once_more_then_ends() {
    let mut core = core();
    let acc = accept::submit_in(&mut core, &submission(spec_a(), "88888888888888888888888888888888")).unwrap();
    let a = offer(&mut core, acc.run);
    let me = a.attempt_ref();
    send(&mut core, me, &[EventBody::Reserved { offer: a.offer_id.unwrap(), workspace: None }, EventBody::Prepared { cwd: "/x".into(), head: None, tree: None }]);
    let one = last_bind(&core, me);
    assert_eq!(one.spawn, 1);
    send(&mut core, me, &[EventBody::NotCreated { binding: one.binding, why: "no Rex".into() }]);
    let two = last_bind(&core, me);
    assert_eq!(two.spawn, 2);
    assert!(two.correlation != one.correlation && two.binding != one.binding);
    assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Starting);
    send(&mut core, me, &[EventBody::NotCreated { binding: two.binding, why: "no Rex".into() }]);
    let a = cs::attempt(core.store.conn(), me).unwrap().unwrap();
    assert_eq!((a.phase, a.outcome, a.end_reason), (AttemptPhase::Ended, Some(Outcome::NotStarted), Some(ReasonCode::NotCreated)));
    let released: String = core.store.conn().query_row("SELECT state FROM exec_allocations WHERE run_id = ?1", [acc.run.hex()], |r| r.get(0)).unwrap();
    assert_eq!(released, "released");
}

/// §5.4 #5: what the worker journaled is acknowledged and never sent
/// again; a command it refused is void.
#[test]
fn acknowledged_commands_are_sent_once_and_a_refused_one_is_void() {
    let mut core = core();
    let (_, me, _, _) = registered(&mut core, "99999999999999999999999999999999", "block:11");
    let pending = commands(&core);
    assert_eq!(pending.iter().map(|c| c.cmd_seq).collect::<Vec<_>>(), [1, 2], "Bind, then Activate");
    let to = cs::worker_principal(worker());
    assert_eq!(cs::ack_commands(core.store.conn(), &to, 1).unwrap(), 1);
    assert_eq!(commands(&core).iter().map(|c| c.cmd_seq).collect::<Vec<_>>(), [2]);
    let rejected = EventBody::CommandRejected { command: pending[1].command, reason: ReasonCode::Other, detail: "no".into() };
    let bytes = serde_json::to_string(&rejected).unwrap();
    let ev = WireEvent { stream: Stream::Principal, seq: 1, event: EventId(cs::new_id()), lane: Lane::Control, digest: Digest::of(bytes.as_bytes()), bytes };
    let b = batch(&mut core, &principal(), &[ev]).unwrap();
    assert_eq!(b.taken[0].disposition, Disposition::Admitted);
    assert!(commands(&core).is_empty());
    assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Starting);
}

/// A remote attempt, Running, on a worker with `key`: what a remote worker's
/// `Ended` is admitted against (A19's guard).
fn remote_running(core: &mut Core, request: &str, w: WorkerId) -> (Accepted, AttemptRef) {
    let acc = accept::submit_in(core, &submission(spec_a(), request)).unwrap();
    let c = core.store.conn();
    let at = crate::time::now_ms();
    cs::insert_attempt(
        c,
        &cs::NewAttempt {
            run_id: acc.run,
            n: 1,
            worker_id: w,
            kind: AttemptKind::Remote,
            phase: AttemptPhase::Running,
            offer_id: Some(OfferId(cs::new_id())),
            workspace_key: Some(&format!("folder:{w}:/Users/you/git/{request}")),
            placement: None,
            at: &at,
        },
    )
    .unwrap();
    let r = cs::run(c, acc.run).unwrap().unwrap();
    let mut running = r.clone();
    running.status = RunStatus::Running;
    running.current_n = Some(1);
    cs::put_run(c, &r, &running, &at).unwrap();
    let run = acc.run;
    (acc, AttemptRef { run, n: 1 })
}

/// Another worker, enrolled as a host: a second principal.
fn host(core: &mut Core, label: &str) -> WorkerId {
    let w = WorkerId(cs::new_id());
    core.store
        .conn()
        .execute(
            "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, created_at, updated_at) VALUES (?1, 'host', ?2, ?3, 1, 'active', '{}', 'x', 'x')",
            params![w.hex(), label, format!("ed25519:{}", w.hex().repeat(2))],
        )
        .unwrap();
    w
}

/// B-1 (review round 1): an event ID used before by the same worker, at a
/// new place, is a stream conflict: that stream stops and its attempt is
/// quarantined (A26), and nothing is stored for it. The batch commits, and
/// the worker's other streams go on. The same ID from another worker is
/// that worker's own.
#[test]
fn a_reused_event_id_stops_its_stream_not_the_batch() {
    let mut core = core();
    let (acc, me, _, _) = registered(&mut core, "aaaa0000aaaa0000aaaa0000aaaa0000", "block:30");
    let used: String =
        core.store.conn().query_row("SELECT event_id FROM exec_events WHERE stream = ?1 AND seq = 1", [stream_key(&Stream::Attempt { attempt: me })], |r| r.get(0)).unwrap();
    let used = EventId::parse(&used).unwrap();
    // Another run on the same worker, its offer waiting.
    let other = accept::submit_in(&mut core, &submission(spec_a(), "bbbb0000bbbb0000bbbb0000bbbb0000")).unwrap();
    let o = offer(&mut core, other.run);
    let mut again = event(me, 5, &EventBody::Resumed);
    again.event = used;
    let next = event(o.attempt_ref(), 1, &EventBody::Reserved { offer: o.offer_id.unwrap(), workspace: None });
    let b = batch(&mut core, &principal(), &[again, next]).expect("only a database error fails a batch");
    assert_eq!(b.taken.iter().map(|t| t.disposition).collect::<Vec<_>>(), [Disposition::Conflict, Disposition::Admitted]);
    let a = cs::attempt(core.store.conn(), me).unwrap().unwrap();
    assert_eq!((a.phase, a.reason), (AttemptPhase::Quarantined, Some(ReasonCode::StreamConflict)));
    assert_eq!(cs::attempt(core.store.conn(), o.attempt_ref()).unwrap().unwrap().phase, AttemptPhase::Reserved, "the worker's other stream went on");
    assert_eq!(entries(&core, &acc.docket).iter().filter(|e| e.data["event"] == "quarantined").count(), 1);
    let stored: i64 = core.store.conn().query_row("SELECT COUNT(*) FROM exec_events WHERE event_id = ?1", [used.hex()], |r| r.get(0)).unwrap();
    assert_eq!(stored, 1, "nothing stored for the reused one");
    // The same ID from another worker is its own.
    let w2 = host(&mut core, "studio");
    let (_, theirs) = remote_running(&mut core, "cccc0000cccc0000cccc0000cccc0000", w2);
    let mut ev = event(theirs, 1, &EventBody::Waiting { reason: ReasonCode::Question, prompt: None });
    ev.event = used;
    let b = batch(&mut core, &Principal::Worker { worker: w2, enrollment: 1 }, &[ev]).unwrap();
    assert_eq!(b.taken[0].disposition, Disposition::Admitted);
    assert_eq!(cs::attempt(core.store.conn(), theirs).unwrap().unwrap().phase, AttemptPhase::Waiting);
}

/// B-2 (review round 1): nothing in a worker's event fails its batch; only
/// the database may. A validly signed receipt with an outcome A19 doesn't
/// take, a signed payload that isn't a receipt, and a `Bound` naming a pane
/// another binding holds are each refused with a reason, the cursor moves
/// on, and nothing else changes.
#[test]
fn a_workers_signed_nonsense_is_refused_not_an_error() {
    use crate::execution::receipt::ReceiptClass;
    let mut core = core();
    let (_, me) = remote_running(&mut core, "dddd0000dddd0000dddd0000dddd0000", worker());
    let receipt = |outcome: Outcome| Receipt {
        v: 1,
        class: ReceiptClass::Worker,
        control: cs::control_id(core.store.conn()).unwrap(),
        worker: worker(),
        enrollment: 1,
        boot: crate::execution::ids::BootId(cs::new_id()),
        attempt: me,
        binding: None,
        outcome,
        reason: ReasonCode::CanceledByOwner,
        exit: None,
        events_through: 0,
        workspace: wire::WorkspaceDisposition::Kept,
        outputs: Vec::new(),
        at: crate::time::now_ms(),
    };
    let signed = |payload: &[u8]| Envelope::sign_as(RECEIPT_PAYLOAD_TYPE, payload, &worker_key()).to_string_compact();
    let canceled = signed(&serde_json::to_vec(&receipt(Outcome::Canceled)).unwrap());
    let b = batch(&mut core, &principal(), &[event(me, 1, &EventBody::Ended { receipt: canceled })]).expect("a refused outcome isn't an error");
    assert_eq!(b.taken[0].disposition, Disposition::Refused);
    assert!(b.taken[0].reason.is_some());
    let nonsense = signed(br#"{"v":1}"#);
    let b = batch(&mut core, &principal(), &[event(me, 2, &EventBody::Ended { receipt: nonsense })]).expect("a payload that isn't a receipt isn't an error");
    assert_eq!((b.taken[0].disposition, b.taken[0].reason), (Disposition::Refused, Some(ReasonCode::IdentityConflict)));
    assert_eq!(b.acks, [StreamCursor { stream: Stream::Attempt { attempt: me }, seq: 2 }]);
    let a = cs::attempt(core.store.conn(), me).unwrap().unwrap();
    assert_eq!((a.phase, a.revision), (AttemptPhase::Running, 1), "nothing changed");
    // A Bound naming a pane another binding holds.
    let (_, _, _, _) = registered(&mut core, "eeee0000eeee0000eeee0000eeee0000", "block:31");
    let acc = accept::submit_in(&mut core, &submission(spec_a(), "ffff0000ffff0000ffff0000ffff0000")).unwrap();
    let a = offer(&mut core, acc.run);
    let me = a.attempt_ref();
    send(&mut core, me, &[EventBody::Reserved { offer: a.offer_id.unwrap(), workspace: None }, EventBody::Prepared { cwd: "/x".into(), head: None, tree: None }]);
    let bind = last_bind(&core, me);
    let b = batch(&mut core, &principal(), &[event(me, 3, &bound(&bind, "block:31"))]).expect("a pane another binding holds isn't an error");
    assert_eq!(b.taken[0].disposition, Disposition::Refused);
    assert_eq!(cs::binding_of(core.store.conn(), me).unwrap(), None);
    assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Starting);
}

// ==== Review m1-d1 r1, Findings 1 and 2: A7 on `registered`

pub(crate) fn reserved_and_prepared(core: &mut Core, request: &str) -> (Accepted, AttemptRef, wire::Bind) {
    let acc = accept::submit_in(core, &submission(spec_a(), request)).unwrap();
    let a = offer(core, acc.run);
    let me = a.attempt_ref();
    send(core, me, &[EventBody::Reserved { offer: a.offer_id.unwrap(), workspace: None }, EventBody::Prepared { cwd: "/Users/you/git/api".into(), head: None, tree: None }]);
    let bind = last_bind(core, me);
    (acc, me, bind)
}

fn activates(core: &Core) -> Vec<wire::WireCommand> {
    commands(core).into_iter().filter(|c| matches!(c.body, Command::Activate(_))).collect()
}

/// Finding 1: a wrapper that registers before its create's reply has its
/// `Registered` admitted before `Bound`. It's activated once, on the
/// control lane (§10.6), and the `Bound` fills in its pane.
#[test]
fn registered_before_bound_is_activated_once_on_the_control_lane() {
    let mut core = core();
    let (_, me, bind) = reserved_and_prepared(&mut core, "d799ea38df6c4621924c0e6580551bf0");
    send(&mut core, me, &[EventBody::Registered { binding: bind.binding, block: "block:91".into() }, bound(&bind, "block:91")]);
    let a = activates(&core);
    assert_eq!(a.len(), 1, "{a:?}");
    assert_eq!(a[0].lane, Lane::Control);
    let b = cs::binding_of(core.store.conn(), me).unwrap().unwrap();
    assert_eq!((b.state, b.session.as_deref(), b.block.as_deref()), (BindingState::Pending, Some("session:wh-1"), Some("block:91")));
}

/// Finding 2: §4.2 A7's Persisted column for `registered`: the binding's
/// pending row, written when no `Bound` came (the worker says none when its
/// wrapper registered after the hub saw the pane, M1-C's C7), so the
/// Activate goes out. A `Bound` after it would fill in its pane.
#[test]
fn a_registered_with_no_bound_writes_its_pending_binding() {
    let mut core = core();
    cs::enroll_embedded(core.store.conn(), worker(), "mbp", &worker_key().keyid(), &crate::time::now_ms()).unwrap();
    core.store
        .conn()
        .execute("INSERT INTO exec_runtimes (runtime, instance, worker_id, seen_at) VALUES ('rex', 'host-mbp', ?1, '2026-12-12T00:00:00Z')", [worker().hex()])
        .unwrap();
    let (_, me, bind) = reserved_and_prepared(&mut core, "2c3d4e5f60718293a4b5c6d7e8f90a1b");
    send(&mut core, me, &[EventBody::Registered { binding: bind.binding, block: "block:92".into() }]);
    let b = cs::binding_of(core.store.conn(), me).unwrap().expect("its pending row");
    assert_eq!((b.binding_id, b.state, b.block.as_deref(), b.instance.as_str()), (bind.binding, BindingState::Pending, Some("block:92"), "host-mbp"));
    assert_eq!((b.label.as_str(), b.correlation, b.generation, b.session), (bind.label.as_str(), Some(bind.correlation), 1, None));
    assert_eq!(activates(&core).len(), 1);
}

/// A create's reply after the attempt runs (the create runs beside the
/// worker's other commands, review m1-d1 r1 D1-2): the wrapper registered,
/// was activated and admitted first. The late `Bound` fills in the pane its
/// `Registered` made the binding for, and changes nothing else.
#[test]
fn a_bound_after_the_attempt_runs_fills_in_its_pane() {
    let mut core = core();
    let (_, me, bind) = reserved_and_prepared(&mut core, "6b1f0e2d3c4a59687a6b5c4d3e2f1a0b");
    send(&mut core, me, &[EventBody::Registered { binding: bind.binding, block: "block:93".into() }]);
    let act = activates(&core).into_iter().find_map(|c| if let Command::Activate(a) = c.body { Some(a) } else { None }).unwrap();
    started_embedded(&mut core, Exec { binding: bind.binding, activation: act.activation, generation: 1 }).unwrap().unwrap();
    assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Running);
    let rev = cs::attempt(core.store.conn(), me).unwrap().unwrap().revision;
    let b = send(&mut core, me, &[bound(&bind, "block:93")]);
    assert_eq!(b.taken[0].disposition, Disposition::Admitted, "{:?}", b.taken);
    let row = cs::binding_of(core.store.conn(), me).unwrap().unwrap();
    assert_eq!((row.state, row.session.as_deref(), row.window.as_deref()), (BindingState::Live, Some("session:wh-1"), Some("window:7")));
    assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().revision, rev, "no edge");
}

/// M1-F's F1 (T05's `reserve.journal` and `admit.commit`): the embedded
/// worker's new boot declines the reservation its last boot made (A3,
/// `new_boot`), and R4 places the run again. A3 writes nothing unless the
/// run ends with it (R6, §6.2): offers and reservations stay off the
/// record (§6.3). It used to write `run ended: not started (new boot)` for
/// a run that goes on.
#[test]
fn a_declined_offer_placed_again_writes_no_run_ended() {
    let mut core = core();
    let acc = accept::submit_in(&mut core, &submission(spec_a(), "f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1")).unwrap();
    let a = offer(&mut core, acc.run);
    let me = a.attempt_ref();
    let offer_id = a.offer_id.unwrap();
    send(&mut core, me, &[EventBody::Reserved { offer: offer_id, workspace: None }]);
    send(&mut core, me, &[EventBody::Declined { offer: offer_id, reason: ReasonCode::NewBoot, permanent: false }]);
    let run = cs::run(core.store.conn(), acc.run).unwrap().unwrap();
    assert_eq!(run.status, RunStatus::Queued, "R4 placed it again");
    let ended: Vec<_> = entries(&core, &acc.docket).into_iter().filter(|e| e.kind == "observed" && e.data["event"] == "ended").map(|e| e.data).collect();
    assert!(ended.is_empty(), "the run goes on, yet the record says it ended: {ended:?}");
    // A decline that ends the run (R6) says so, once.
    let acc = accept::submit_in(&mut core, &submission(spec_a(), "f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f2")).unwrap();
    let a = offer(&mut core, acc.run);
    let offer_id = a.offer_id.unwrap();
    send(&mut core, a.attempt_ref(), &[EventBody::Declined { offer: offer_id, reason: ReasonCode::Declined, permanent: true }]);
    assert_eq!(cs::run(core.store.conn(), acc.run).unwrap().unwrap().status, RunStatus::Ended, "R6");
    let ended: Vec<_> = entries(&core, &acc.docket).into_iter().filter(|e| e.kind == "observed" && e.data["event"] == "ended").map(|e| e.data).collect();
    assert_eq!(ended.len(), 1, "{ended:?}");
    assert_eq!((ended[0]["outcome"].as_str(), ended[0]["attempt"].as_u64()), (Some("not_started"), Some(1)));
}

/// R2-6 (review m1-d1 r2, reviewer A's probe 6): A9 (the create's outcome
/// uncertain, prior Starting), then the wrapper's `Registered`. A7 writes
/// its pending binding, but no Activate is issued: A10 is from Starting
/// only, and A23 is the way back.
#[test]
fn r3_r2_6_a_registered_wrapper_of_an_unknown_attempt_isnt_activated() {
    let mut core = core();
    let (_, me, bind) = reserved_and_prepared(&mut core, "6c6c6c6c6c6c6c6c6c6c6c6c6c6c6c6c");
    send(&mut core, me, &[EventBody::CreateUncertain { binding: bind.binding, why: "the reply was lost".into() }]);
    assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Unknown);
    send(&mut core, me, &[EventBody::Registered { binding: bind.binding, block: "block:96".into() }]);
    assert!(cs::binding_of(core.store.conn(), me).unwrap().is_some(), "A7 writes its row");
    assert!(activates(&core).is_empty(), "no Activate from Unknown");
}

/// R2-7 (review m1-d1 r2): a wrapper that registered while its docket was
/// held gets no Activate then (A10's guard); once the hold lifts, the
/// dispatcher's next pass issues it, on the control lane, once.
#[test]
fn r3_r2_7_a_withheld_activate_is_issued_once_the_hold_lifts() {
    let mut core = core();
    let (acc, me, bind) = reserved_and_prepared(&mut core, "7d7d7d7d7d7d7d7d7d7d7d7d7d7d7d7d");
    core.append(&acc.docket, "set", &Who::Owner, None, json!({ "hold": "waiting on review" })).unwrap();
    send(&mut core, me, &[EventBody::Registered { binding: bind.binding, block: "block:97".into() }]);
    assert!(activates(&core).is_empty(), "withheld while held");
    crate::control::dispatch::drive(&mut core).unwrap();
    assert!(activates(&core).is_empty(), "still held");
    core.append(&acc.docket, "set", &Who::Owner, None, json!({ "hold": null })).unwrap();
    crate::control::dispatch::drive(&mut core).unwrap();
    let a = activates(&core);
    assert_eq!(a.len(), 1, "issued once the hold lifts");
    assert_eq!(a[0].lane, Lane::Control);
    crate::control::dispatch::drive(&mut core).unwrap();
    assert_eq!(activates(&core).len(), 1, "once");
}

/// R2-8 (review m1-d1 r2): the late `Bound` fills in a live attempt's
/// binding only. One that came after the attempt was quarantined (or
/// ended) is refused `no_edge`, as before, and fills in nothing.
#[test]
fn r3_r2_8_a_late_bound_fills_in_only_a_live_attempts_pane() {
    use crate::control::api::tests::to_phase;
    use crate::execution::transition::{Actor, Event, Evidence};
    let mut core = core();
    let (_, me, bind) = reserved_and_prepared(&mut core, "8f8f8f8f8f8f8f8f8f8f8f8f8f8f8f8f");
    send(&mut core, me, &[EventBody::Registered { binding: bind.binding, block: "block:99".into() }]);
    let act = activates(&core).into_iter().find_map(|c| if let Command::Activate(a) = c.body { Some(a) } else { None }).unwrap();
    started_embedded(&mut core, Exec { binding: bind.binding, activation: act.activation, generation: 1 }).unwrap().unwrap();
    to_phase(&mut core, me, Event::Reconcile(Evidence::Doubt), Actor::Observer, ReasonCode::CoverageFailed);
    to_phase(&mut core, me, Event::Stalled, Actor::Control, ReasonCode::Stalled);
    assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Quarantined);
    let b = send(&mut core, me, &[bound(&bind, "block:99")]);
    assert_eq!((b.taken[0].disposition, b.taken[0].reason), (Disposition::Refused, Some(ReasonCode::NoEdge)), "{:?}", b.taken);
    assert!(cs::binding_of(core.store.conn(), me).unwrap().unwrap().session.is_none(), "nothing filled in");
}

/// V13b (review m1-d1 r3, the reviewer's W1 ordering): the cancel commits
/// (Stopping) while the last spawn's create is in flight, and Rex refuses it
/// before the Cancel reaches the worker. Its `NotCreated` ends the attempt
/// `canceled` (A8s), whatever spawn it names, with no new spawn; a `Stopped`
/// after it is a duplicate, and changes nothing.
#[test]
fn r5_v13b_a_create_refused_after_the_cancel_ends_it_canceled() {
    for last in [false, true] {
        let mut core = core();
        let acc = accept::submit_in(&mut core, &submission(spec_a(), if last { "7a7a7a7a7a7a7a7a7a7a7a7a7a7a7a7b" } else { "7a7a7a7a7a7a7a7a7a7a7a7a7a7a7a7c" })).unwrap();
        let a = offer(&mut core, acc.run);
        let me = a.attempt_ref();
        send(&mut core, me, &[EventBody::Reserved { offer: a.offer_id.unwrap(), workspace: None }, EventBody::Prepared { cwd: "/x".into(), head: None, tree: None }]);
        if last {
            let one = last_bind(&core, me);
            send(&mut core, me, &[EventBody::NotCreated { binding: one.binding, why: "no Rex".into() }]);
        }
        let bind = last_bind(&core, me);
        assert_eq!(bind.spawn, if last { 2 } else { 1 });
        crate::control::dispatch::cancel_locked(
            &mut core,
            &crate::control::dispatch::Submitter::Owner,
            acc.run,
            crate::control::dispatch::Cancel::plain(crate::control::dispatch::Pane::Close, None),
        )
        .unwrap();
        assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Stopping);
        let binds = cs::binds_of(core.store.conn(), me).unwrap().len();
        send(&mut core, me, &[EventBody::NotCreated { binding: bind.binding, why: "no Rex".into() }]);
        let a = cs::attempt(core.store.conn(), me).unwrap().unwrap();
        assert_eq!((a.phase, a.outcome, a.end_reason), (AttemptPhase::Ended, Some(Outcome::Canceled), Some(ReasonCode::CanceledByOwner)), "spawn {}", bind.spawn);
        assert_eq!(cs::binds_of(core.store.conn(), me).unwrap().len(), binds, "no new spawn");
        let b = send(&mut core, me, &[EventBody::Stopped { never_started: true, process_gone: false, workspace: wire::WorkspaceDisposition::Released }]);
        assert_ne!(b.taken[0].disposition, Disposition::Admitted, "a duplicate");
        assert_eq!(entries(&core, &acc.docket).iter().filter(|e| e.data["event"] == "ended").count(), 1);
    }
}

// ==== M3-B: receipts by enrollment, counted requeues, suspended slots

/// A host worker at `enrollment`, with `keys` its keys by enrollment
/// (`exec_worker_keys`, retired ones included), and an attempt of a run on
/// it reserved at `first` and moved to `now` by a rotation.
fn rotated(core: &mut Core, keys: &[(u32, &Key)], first: u32, now: u32) -> (WorkerId, AttemptRef) {
    let w = WorkerId::parse("a3c5e7f9b1d3f5a7c9e1b3d5f7a9c1e3").unwrap();
    let at = crate::time::now_ms();
    let c = core.store.conn();
    let current = keys.iter().find(|(e, _)| *e == now).map(|(_, k)| k.keyid()).unwrap();
    c.execute(
        "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, created_at, updated_at) VALUES (?1, 'host', 'laptop', ?2, ?3, 'active', '{\"revision\":1,\"roles\":[\"agent\"],\"max_slots\":4,\"trust\":\"owner\"}', ?4, ?4)",
        params![w.hex(), current, now, at],
    )
    .unwrap();
    for (e, k) in keys {
        c.execute(
            "INSERT OR REPLACE INTO exec_worker_keys (worker_id, enrollment, key, retired_at) VALUES (?1, ?2, ?3, ?4)",
            params![w.hex(), e, k.keyid(), (*e != now).then(|| at.clone())],
        )
        .unwrap();
    }
    let acc = accept::submit_in(core, &submission(spec_a(), "3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b")).unwrap();
    let me = AttemptRef { run: acc.run, n: 1 };
    let c = core.store.conn();
    let key = format!("folder:{w}:/Users/you/git/api");
    cs::insert_attempt(
        c,
        &cs::NewAttempt {
            run_id: acc.run,
            n: 1,
            worker_id: w,
            kind: AttemptKind::Remote,
            phase: AttemptPhase::Running,
            offer_id: Some(OfferId(cs::new_id())),
            workspace_key: Some(&key),
            placement: None,
            at: &at,
        },
    )
    .unwrap();
    c.execute("UPDATE exec_attempts SET first_enrollment = ?2, enrollment = ?3 WHERE run_id = ?1", params![acc.run.hex(), first, now]).unwrap();
    c.execute("UPDATE exec_runs SET current_n = 1, status = 'running' WHERE run_id = ?1", [acc.run.hex()]).unwrap();
    (w, me)
}

fn signed_receipt(core: &Core, w: WorkerId, me: AttemptRef, enrollment: u32, key: &Key) -> String {
    let r = Receipt {
        v: 1,
        class: crate::execution::receipt::ReceiptClass::Worker,
        control: cs::control_id(core.store.conn()).unwrap(),
        worker: w,
        enrollment,
        boot: crate::execution::ids::BootId(cs::new_id()),
        attempt: me,
        binding: None,
        outcome: Outcome::Exited,
        reason: ReasonCode::AgentExited,
        exit: Some(0),
        events_through: 0,
        workspace: wire::WorkspaceDisposition::Released,
        outputs: Vec::new(),
        at: crate::time::now_ms(),
    };
    Envelope::sign_as(RECEIPT_PAYLOAD_TYPE, &serde_json::to_vec(&r).unwrap(), key).to_string_compact()
}

/// M3r1-B2: a receipt verifies against the key of its own enrollment,
/// retired or not, with `first_enrollment ≤ enrollment ≤ the attempt's`:
/// an `Ended` signed by the old key and resent after a rotation is
/// admitted; a retired key can't sign for an attempt reserved after it
/// was retired; and a key can't speak for another enrollment.
#[test]
fn an_old_key_receipt_after_a_rotation_is_admitted() {
    let (old, new) = (Key::from_seed("worker", &(32u8..64).collect::<Vec<_>>()).unwrap(), Key::from_seed("worker", &(96u8..128).collect::<Vec<_>>()).unwrap());
    let mut core = core();
    let (w, me) = rotated(&mut core, &[(1, &old), (2, &new)], 1, 2);
    let c = core.store.conn();
    assert!(verified_receipt(c, w, me, &signed_receipt(&core, w, me, 1, &old)).unwrap().is_some(), "the old key, its own enrollment");
    assert!(verified_receipt(c, w, me, &signed_receipt(&core, w, me, 2, &new)).unwrap().is_some(), "the new key");
    assert!(verified_receipt(c, w, me, &signed_receipt(&core, w, me, 2, &old)).unwrap().is_none(), "the old key for the new enrollment");
    assert!(verified_receipt(c, w, me, &signed_receipt(&core, w, me, 3, &new)).unwrap().is_none(), "an enrollment past the attempt's");
    // Admitted through A19 as the worker sends it.
    let receipt = signed_receipt(&core, w, me, 1, &old);
    let b = batch(&mut core, &Principal::Worker { worker: w, enrollment: 2 }, &[event(me, 1, &EventBody::Ended { receipt })]).unwrap();
    assert_eq!(b.taken[0].disposition, Disposition::Admitted, "{:?}", b.taken[0]);
    assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().outcome, Some(Outcome::Exited));
    // An attempt reserved after the old key was retired: it can't sign for it.
    let mut core = self::core();
    let (w, me) = rotated(&mut core, &[(1, &old), (2, &new)], 2, 2);
    assert!(verified_receipt(core.store.conn(), w, me, &signed_receipt(&core, w, me, 1, &old)).unwrap().is_none());
    // An enrollment with no row: its key now, for its enrollment now only.
    let mut core = self::core();
    let (w, me) = rotated(&mut core, &[(2, &new)], 2, 2);
    core.store.conn().execute("DELETE FROM exec_worker_keys", []).unwrap();
    assert!(verified_receipt(core.store.conn(), w, me, &signed_receipt(&core, w, me, 2, &new)).unwrap().is_some());
}

/// §27.2 (M3r1-S3, S12): a decline's or a failed preparation's requeue. A
/// grant's reason: never permanent, never counted. A decline from a worker
/// that's draining now: uncounted. A temporary one: counted. A per-worker
/// permanent failure: uncounted while another candidate exists; a pinned
/// run, or one with no other, ends (R6).
#[test]
fn declines_requeue_counted_or_not() {
    let mut core = core();
    let laptop = Key::from_seed("worker", &[9u8; 32]).unwrap();
    let (w, me) = rotated(&mut core, &[(1, &laptop)], 1, 1);
    let r = cs::run(core.store.conn(), me.run).unwrap().unwrap();
    let c = core.store.conn();
    assert_eq!(declined_fate(c, &r, w, ReasonCode::GrantProject, true).unwrap(), (true, false));
    assert_eq!(declined_fate(c, &r, w, ReasonCode::Contended, false).unwrap(), (true, false));
    assert_eq!(declined_fate(c, &r, w, ReasonCode::DiskLow, false).unwrap(), (true, true));
    c.execute("UPDATE exec_workers SET state = 'draining' WHERE worker_id = ?1", [w.hex()]).unwrap();
    assert_eq!(declined_fate(c, &r, w, ReasonCode::DiskLow, false).unwrap(), (true, false), "a draining worker's");
    c.execute("UPDATE exec_workers SET state = 'active' WHERE worker_id = ?1", [w.hex()]).unwrap();
    // spec_a is pinned to the embedded worker: a permanent failure there ends it.
    assert_eq!(declined_fate(c, &r, worker(), ReasonCode::NoSource, true).unwrap(), (false, true));
    // A folder run placed `auto` before M3, which the embedded worker can take: requeued, uncounted.
    let mut auto = r.clone();
    let mut spec = spec_a();
    spec.placement = Placement::Auto { requires: Default::default() };
    auto.spec = crate::execution::digest::canonical(&spec);
    assert_eq!(declined_fate(c, &auto, w, ReasonCode::UnsupportedMode, true).unwrap(), (true, false), "the embedded worker could take it");
    assert_eq!(declined_fate(c, &auto, worker(), ReasonCode::UnsupportedMode, true).unwrap(), (false, true), "no other: it ends");
    // Through R4: an uncounted requeue passes at `MAX_REQUEUES` and keeps the count.
    let acc = accept::submit_in(&mut core, &submission(spec_a(), "4c4c4c4c4c4c4c4c4c4c4c4c4c4c4c4c")).unwrap();
    let r0 = cs::run(core.store.conn(), acc.run).unwrap().unwrap();
    let mut full = r0.clone();
    full.requeues = crate::execution::transition::MAX_REQUEUES;
    cs::put_run(core.store.conn(), &r0, &full, "x").unwrap();
    let a = offer(&mut core, acc.run);
    let b = send(&mut core, a.attempt_ref(), &[EventBody::Declined { offer: a.offer_id.unwrap(), reason: ReasonCode::GrantRole, permanent: true }]);
    assert_eq!(b.taken[0].disposition, Disposition::Admitted);
    let r = cs::run(core.store.conn(), acc.run).unwrap().unwrap();
    assert_eq!((r.status, r.requeues, r.queue_seq), (RunStatus::Queued, crate::execution::transition::MAX_REQUEUES, r0.queue_seq), "uncounted, its place kept");
}

/// §18.7, §18.9: A16 releases a suspended attempt's slot and keeps its
/// permits; waking it (A17) charges the slot again.
#[test]
fn suspended_releases_its_slot_and_keeps_its_permits() {
    let mut core = core();
    let (_, me, _) = running(&mut core, "5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d", "block:s1");
    cs::allocate(core.store.conn(), me, "permit:claude", 1, "claimed", "x").unwrap();
    let state = |core: &Core| -> Vec<(String, String)> { cs::allocations_of(core.store.conn(), me.run).unwrap().into_iter().map(|a| (a.class, a.state)).collect() };
    let slot = cs::slot_class(worker());
    send(&mut core, me, &[EventBody::Suspended { wake: crate::execution::state::WakePolicy::OnDemand }]);
    assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Suspended);
    assert_eq!(state(&core), [("permit:claude".to_string(), "claimed".to_string()), (slot.clone(), "released".into())]);
    send(&mut core, me, &[EventBody::Woken]);
    assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Running);
    assert_eq!(state(&core), [("permit:claude".to_string(), "claimed".to_string()), (slot, "claimed".into())]);
}

/// §21.6 (M3-D's line): a resend at or below a stream's floor, its row
/// compacted away, is acknowledged, admits nothing and stores nothing,
/// counted `stale` with `below_floor`; the stream goes on past it in the
/// same batch.
#[test]
fn a_resend_below_the_floor_is_acked_and_admits_nothing() {
    let mut core = core();
    let p = principal();
    let ev = |seq: u64| {
        let body = EventBody::CommandRejected { command: crate::execution::ids::CommandId(cs::new_id()), reason: ReasonCode::Other, detail: format!("event {seq}") };
        let bytes = serde_json::to_string(&body).unwrap();
        WireEvent { stream: Stream::Principal, seq, event: EventId(cs::new_id()), lane: Lane::Control, digest: Digest::of(bytes.as_bytes()), bytes }
    };
    let first: Vec<WireEvent> = (1..=3).map(ev).collect();
    batch(&mut core, &p, &first).unwrap();
    // A month on, compaction drops them: the stream's floor is 3.
    let day = 24 * 3600 * 1000;
    let now = crate::time::from_unix_ms((time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64 + 31 * day).unwrap();
    let keep = crate::control::compact::Keep { changes_ms: 7 * day as u64, events_keep_ms: 7 * day as u64, events_drop_ms: 30 * day as u64 };
    core.store.write(|tx| crate::control::compact::events_batch(tx.conn(), &now, &keep, 5000)).unwrap();
    assert_eq!(crate::control::compact::stream_floor(core.store.conn(), &p.tag(), "principal").unwrap(), 3);

    let b = batch(&mut core, &p, &[first[1].clone(), ev(4)]).unwrap();
    let taken: Vec<_> = b.taken.iter().map(|t| (t.seq, t.disposition, t.reason)).collect();
    assert_eq!(taken, [(2, Disposition::Stale, Some(ReasonCode::BelowFloor)), (4, Disposition::Admitted, None)]);
    assert_eq!(b.acks, [StreamCursor { stream: Stream::Principal, seq: 4 }]);
    assert!(b.need.is_empty());
    let kept: i64 = core.store.conn().query_row("SELECT COUNT(*) FROM exec_events WHERE principal = ?1 AND stream = 'principal' AND seq <= 3", [p.tag()], |r| r.get(0)).unwrap();
    assert_eq!(kept, 0, "nothing stored for the resend");
}

/// §18.11 (M3-I's line): the tracker's `Settle` says `retained` when the
/// pane outlives its attempt (a new session in it, `wh leave`, `wh join`
/// elsewhere, a cancel that keeps it), and released (none) when the pane
/// went with it.
#[test]
fn a_settle_keeps_the_workspace_while_its_pane_outlives_the_attempt() {
    let settle_of = |core: &Core, me: AttemptRef| -> Option<wire::WorkspaceDisposition> {
        cs::outbox_of(core.store.conn(), me).unwrap().into_iter().find_map(|c| if let Command::Settle(s) = c.body { Some(s.workspace) } else { None }).expect("a Settle")
    };
    for (n, why, want) in [
        (1u8, ReasonCode::NewSession, Some(wire::WorkspaceDisposition::Retained)),
        (2, ReasonCode::Left, Some(wire::WorkspaceDisposition::Retained)),
        (3, ReasonCode::JoinedElsewhere, Some(wire::WorkspaceDisposition::Retained)),
        (4, ReasonCode::PaneClosed, None),
    ] {
        let mut core = core();
        let block = format!("block:k{n}");
        let (acc, me, _) = running(&mut core, &format!("{n:02x}").repeat(16), &block);
        core.commit(&[Who::Hub], |tx, s| crate::control::agent_tx::release_only(tx, s, &acc.docket, &block, "gone", crate::control::agent_tx::TrackerEnd::new(why))).unwrap();
        assert_eq!(settle_of(&core, me), want, "{why:?}");
    }
    // A cancel that keeps the pane: retained.
    let mut core = core();
    let (acc, me, _) = running(&mut core, "5c5c5c5c5c5c5c5c5c5c5c5c5c5c5c5c", "block:k5");
    let shared = crate::hub::Shared::new(core);
    crate::control::dispatch::cancel(
        &shared,
        &crate::control::dispatch::Submitter::Owner,
        acc.run,
        crate::control::dispatch::Cancel::plain(crate::control::dispatch::Pane::Keep, None),
    )
    .unwrap();
    assert_eq!(settle_of(&shared.lock(), me), Some(wire::WorkspaceDisposition::Retained));
}

/// S2 (the reviewer's probe): a suspended attempt that leaves Suspended by
/// an edge other than waking is charged its slot again when its new phase
/// charges one: a conflict takes it to Quarantined (A26), and a
/// Quarantined attempt is never a free slot (§18.7). (At `35b5e4a` only
/// A17 and A17w charged it again: Quarantined held no slot.)
#[test]
fn leaving_suspended_for_any_charging_phase_charges_the_slot_again() {
    let mut core = core();
    let (_, me, _) = running(&mut core, "6e6e6e6e6e6e6e6e6e6e6e6e6e6e6e6e", "block:p1");
    let slot = cs::slot_class(worker());
    let b = send(&mut core, me, &[EventBody::Suspended { wake: crate::execution::state::WakePolicy::OnDemand }]);
    assert_eq!(cs::charged(core.store.conn(), &slot).unwrap(), 0, "A16: slot released");
    // A conflicting event at the same seq: A26, Suspended -> Quarantined.
    batch(&mut core, &principal(), &[event(me, b.taken[0].seq, &EventBody::Woken)]).unwrap();
    assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Quarantined);
    assert_eq!(cs::charged(core.store.conn(), &slot).unwrap(), 1, "Quarantined: charged");
}
