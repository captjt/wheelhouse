use super::*;
use crate::control::admit::tests::{core, entries, kinds, running, worker, worker_key};
use crate::execution::spec::RoleKind;
use crate::hub::Core;
use crate::record::{Envelope, Key};

/// The embedded worker's key, signing on request (`worker::ReceiptSigner`).
pub(crate) struct KeySigner(pub Key);

impl SignReceipt for KeySigner {
    fn observed_exit(&self, r: Receipt) -> Result<String> {
        Ok(Envelope::sign_as(RECEIPT_PAYLOAD_TYPE, &serde_json::to_vec(&r)?, &self.0).to_string_compact())
    }
}

fn agent(block: &str) -> AgentRef {
    AgentRef { app: "claude-code".into(), host: "local".into(), block: block.into(), rex_session: "wheelhouse".into(), pane: "D-1".into(), cwd: Some("~/git/api".into()) }
}

fn attach<'a>(docket: &'a str, block: &'a str) -> Attach<'a> {
    Attach {
        docket,
        origin: "join",
        principal: "owner",
        role: RoleSpec { kind: RoleKind::Agent, instance: None, label: None, round: None },
        app: AgentApp::ClaudeCode,
        cwd: "/Users/you/git/api",
        instance: "3f1c2b7a-5d4e-4c3b-9a8f-7e6d5c4b3a21",
        session: "session:wh-1",
        window: None,
        block,
        label: docket,
        agent_session: Some("s-1"),
    }
}

fn data(core: &Core, docket: &str) -> Vec<Value> {
    entries(core, docket).into_iter().map(|e| e.data).collect()
}

/// S1, B1: the tracker's release and its attempt's end (A19t) commit
/// together: the release with the run's fields, `run ended` naming an
/// `observed_exit` receipt the worker's key signed, then the status rule;
/// the attempt, binding, allocation, receipt and run rows; and `Settle` for
/// the worker. One that fails keeps none of it.
#[test]
fn a_release_and_its_attempts_end_commit_together() {
    let mut core = core();
    let signer = KeySigner(worker_key());
    let (acc, me, binding) = running(&mut core, "d799ea38df6c4621924c0e6580551bf0", "block:91");
    let before = core.store.entries(&acc.docket).unwrap().len();
    let (out, _) = core
        .commit(&[Who::Hub], |tx, s| {
            release_as(tx, s, &acc.docket, "block:91", "pane closed", "done", TrackerEnd { why: ReasonCode::PaneClosed, receipts: Some(&signer), no_receipt: false })
        })
        .unwrap();
    assert_eq!(out.ended, Some(me));
    let c = core.store.conn();
    let a = cs::attempt(c, me).unwrap().unwrap();
    assert_eq!((a.phase, a.outcome, a.end_reason, a.revision), (AttemptPhase::Ended, Some(Outcome::Exited), Some(ReasonCode::PaneClosed), 7));
    let digest = a.receipt.clone().expect("a receipt");
    let run = cs::run(c, acc.run).unwrap().unwrap();
    assert_eq!((run.status, run.outcome, run.holds_role, run.revision), (crate::execution::state::RunStatus::Ended, Some(Outcome::Exited), false, 6));
    assert_eq!(cs::binding(c, binding).unwrap().unwrap().state, BindingState::Released);
    let alloc: String = c.query_row("SELECT state FROM exec_allocations WHERE run_id = ?1", [acc.run.hex()], |r| r.get(0)).unwrap();
    assert_eq!(alloc, "released");
    let receipt: (String, String) = c.query_row("SELECT digest, disposition FROM exec_receipts WHERE run_id = ?1", [acc.run.hex()], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(receipt, (digest.as_str().to_string(), "admitted".to_string()));
    let env: Envelope = serde_json::from_slice(&core.store.blob(digest.hex()).unwrap().unwrap()).unwrap();
    assert_eq!(env.verify_as(RECEIPT_PAYLOAD_TYPE, |k| k == worker_key().keyid()).unwrap(), worker_key().keyid());
    let r: Receipt = serde_json::from_slice(&env.payload_bytes().unwrap()).unwrap();
    assert_eq!((r.class, r.attempt, r.outcome, r.reason, r.binding), (ReceiptClass::ObservedExit, me, Outcome::Exited, ReasonCode::PaneClosed, Some((binding, 1))));
    let settle = crate::control::admit::tests::commands(&core)
        .into_iter()
        .find_map(|c| match c.body {
            crate::execution::wire::Command::Settle(x) => Some(x),
            _ => None,
        })
        .expect("Settle for the worker");
    assert_eq!((settle.attempt, settle.outcome, settle.reason), (me, Outcome::Exited, ReasonCode::PaneClosed));
    // The record: release, run ended, then the status.
    let e = entries(&core, &acc.docket);
    assert_eq!(e.len(), before + 3);
    assert_eq!(e[before..].iter().map(|x| x.kind.as_str()).collect::<Vec<_>>(), ["release", "observed", "set"]);
    assert_eq!(e[before].data, json!({ "reason": "pane closed", "block": "block:91", "run": acc.run.hex(), "attempt": 1 }));
    assert_eq!(e[before + 1].data, json!({ "what": "run", "v": 1, "event": "ended", "run": acc.run.hex(), "attempt": 1, "outcome": "exited", "reason": "pane_closed" }));
    assert_eq!(e[before + 1].blobs, [digest.as_str().to_string()]);
    assert_eq!(e[before + 2].data, json!({ "status": "done" }));
    assert!(core.verify(&acc.docket).unwrap().ok);

    // The same release on another run, refused partway: nothing of it.
    let (acc, me, binding) = running(&mut core, "11111111111111111111111111111111", "block:92");
    let n = core.store.entries(&acc.docket).unwrap().len();
    core.store.conn().execute_batch("CREATE TRIGGER refuse BEFORE INSERT ON exec_receipts BEGIN SELECT RAISE(ABORT, 'disk full'); END").unwrap();
    let err = core
        .commit(&[Who::Hub], |tx, s| {
            release_as(tx, s, &acc.docket, "block:92", "pane closed", "done", TrackerEnd { why: ReasonCode::PaneClosed, receipts: Some(&signer), no_receipt: false })
        })
        .unwrap_err();
    assert!(format!("{err:#}").contains("disk full"));
    core.store.conn().execute_batch("DROP TRIGGER refuse").unwrap();
    let c = core.store.conn();
    assert_eq!(core.store.entries(&acc.docket).unwrap().len(), n, "no release on the record");
    assert_eq!(cs::attempt(c, me).unwrap().unwrap().phase, AttemptPhase::Running);
    assert_eq!(cs::binding(c, binding).unwrap().unwrap().state, BindingState::Live);
    assert_eq!(cs::run(c, acc.run).unwrap().unwrap().status, crate::execution::state::RunStatus::Running);
}

/// A19t's outcome: `canceled` when the run's cancel came first, `failed`
/// on an exec failure (N10, N3).
#[test]
fn a_tracker_end_is_canceled_after_a_cancel_and_failed_on_an_exec_failure() {
    let mut core = core();
    let (acc, me, _) = running(&mut core, "22222222222222222222222222222222", "block:93");
    let c = core.store.conn();
    let r0 = cs::run(c, acc.run).unwrap().unwrap();
    let mut r1 = r0.clone();
    r1.desired = Desired::Cancel;
    cs::put_run(c, &r0, &r1, "x").unwrap();
    core.commit(&[Who::Hub], |tx, s| release_only(tx, s, &acc.docket, "block:93", "pane closed", TrackerEnd::new(ReasonCode::PaneClosed))).unwrap();
    let a = cs::attempt(core.store.conn(), me).unwrap().unwrap();
    assert_eq!((a.outcome, a.end_reason, a.receipt), (Some(Outcome::Canceled), Some(ReasonCode::CanceledByOwner), None), "no signer: no receipt");
    let (acc, me, _) = running(&mut core, "33333333333333333333333333333333", "block:94");
    core.commit(&[Who::Hub], |tx, s| release_only(tx, s, &acc.docket, "block:94", "agent exited", TrackerEnd::new(ReasonCode::ExecFailed))).unwrap();
    let a = cs::attempt(core.store.conn(), me).unwrap().unwrap();
    assert_eq!((a.outcome, a.end_reason), (Some(Outcome::Failed), Some(ReasonCode::ExecFailed)));
    assert_eq!(cs::run(core.store.conn(), acc.run).unwrap().unwrap().outcome, Some(Outcome::Failed));
}

/// S1, A32: `wh join` and its attached run commit together: the run born
/// Running (`origin: join`), its attempt attached with no activation, its
/// live binding with no correlation, and the one claim with the run's
/// fields. Moving the pane to another docket ends the old join run
/// (`joined_elsewhere`) and makes the new one in one commit (B3); a move
/// that fails keeps the old one as it was.
#[test]
fn a_join_and_its_attached_run_commit_together() {
    let mut core = core();
    let d1 = core.open(&Who::Owner, "First", json!({ "protocol": "none" })).unwrap();
    let d2 = core.open(&Who::Owner, "Second", json!({ "protocol": "none" })).unwrap();
    let (got, _) = core.commit(&[Who::Hub], |tx, s| join(tx, s, &d1, "block:44", Some("reviewer"), &agent("block:44"), Some("s-1"), Some(&attach(&d1, "block:44")))).unwrap();
    let got = got.expect("an attached run");
    let c = core.store.conn();
    let run = cs::run(c, got.run.run_id).unwrap().unwrap();
    assert_eq!((run.origin.as_str(), run.status, run.revision, run.current_n, run.alias()), ("join", crate::execution::state::RunStatus::Running, 2, Some(1), format!("{d1}/r1")));
    let a = cs::attempt(c, got.attempt).unwrap().unwrap();
    assert_eq!(
        (a.kind, a.phase, a.activation, a.offer_id, a.workspace_key),
        (AttemptKind::Attached, AttemptPhase::Running, crate::execution::state::ActivationMode::NotRequired, None, None)
    );
    assert_eq!(a.worker_id, Some(worker()), "naming the embedded worker (N7)");
    let b = cs::binding(c, got.binding).unwrap().unwrap();
    assert_eq!((b.state, b.correlation, b.block.as_deref(), b.agent_session.as_deref()), (BindingState::Live, None, Some("block:44"), Some("s-1")));
    assert_eq!(kinds(&core, &d1), ["open", "claim", "set"]);
    let claim = &data(&core, &d1)[1];
    assert_eq!((claim["source"].as_str(), claim["role"].as_str(), claim["session"].as_str()), (Some("join"), Some("reviewer"), Some("s-1")));
    assert_eq!(claim["run"].as_str(), Some(run.run_id.hex().as_str()));
    assert_eq!((claim["attempt"].as_u64(), claim["generation"].as_u64(), claim["worker"].as_str()), (Some(1), Some(1), Some("mbp")));
    assert_eq!(core.store.state(&d1).unwrap().unwrap().status, "in_progress");

    // Moved to D-2 in one commit: the old join run ends, the new one begins.
    core.commit(&[Who::Hub], |tx, s| {
        release_as(tx, s, &d1, "block:44", &format!("joined {d2}"), "done", TrackerEnd::new(ReasonCode::JoinedElsewhere))?;
        join(tx, s, &d2, "block:44", None, &agent("block:44"), Some("s-1"), Some(&attach(&d2, "block:44")))
    })
    .unwrap();
    let c = core.store.conn();
    let old = cs::attempt(c, got.attempt).unwrap().unwrap();
    assert_eq!((old.phase, old.outcome, old.end_reason), (AttemptPhase::Ended, Some(Outcome::Exited), Some(ReasonCode::JoinedElsewhere)));
    assert_eq!(cs::runs_on(c, &d2).unwrap().iter().map(|r| r.status).collect::<Vec<_>>(), [crate::execution::state::RunStatus::Running]);
    assert_eq!(kinds(&core, &d1), ["open", "claim", "set", "release", "observed", "set"]);
    assert_eq!(cs::binding_by_block(c, "block:44").unwrap().unwrap().run_id, cs::runs_on(c, &d2).unwrap()[0].run_id);

    // A move that fails partway keeps the old run as it was.
    let d2_run = cs::runs_on(core.store.conn(), &d2).unwrap()[0].clone();
    let n = core.store.entries(&d2).unwrap().len();
    assert!(
        core.commit(&[Who::Hub], |tx, s| {
            release_as(tx, s, &d2, "block:44", "joined D-999", "done", TrackerEnd::new(ReasonCode::JoinedElsewhere))?;
            join(tx, s, "D-999", "block:44", None, &agent("block:44"), None, Some(&attach("D-999", "block:44")))
        })
        .is_err()
    );
    assert_eq!(core.store.entries(&d2).unwrap().len(), n);
    assert_eq!(cs::run(core.store.conn(), d2_run.run_id).unwrap().unwrap(), d2_run);
}

/// §7.2: a pane a dispatched run is bound to isn't joined elsewhere:
/// `binding_managed` ("this pane is D-1/r1's").
#[test]
fn a_pane_a_dispatched_run_holds_isnt_joined() {
    let mut core = core();
    let (acc, _, _) = running(&mut core, "44444444444444444444444444444444", "block:95");
    let other = core.open(&Who::Owner, "Elsewhere", json!({})).unwrap();
    let n = core.store.entries(&other).unwrap().len();
    let err = core.commit(&[Who::Hub], |tx, s| join(tx, s, &other, "block:95", None, &agent("block:95"), None, Some(&attach(&other, "block:95")))).unwrap_err();
    assert_eq!(err.downcast_ref::<Managed>().map(|m| m.0.clone()), Some(format!("this pane is {}'s", acc.alias)));
    assert_eq!(core.store.entries(&other).unwrap().len(), n);
}

/// A quarantined attempt has no A19t row: it stays as it is, and the
/// tracker's release is the plain one.
#[test]
fn a_quarantined_attempts_release_is_plain() {
    let mut core = core();
    let (acc, me, _) = running(&mut core, "55555555555555555555555555555555", "block:96");
    core.store.conn().execute("UPDATE exec_attempts SET phase = 'quarantined' WHERE run_id = ?1", [acc.run.hex()]).unwrap();
    let (out, _) = core.commit(&[Who::Hub], |tx, s| release_only(tx, s, &acc.docket, "block:96", "pane closed", TrackerEnd::new(ReasonCode::PaneClosed))).unwrap();
    assert_eq!(out.ended, None);
    assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Quarantined);
    assert_eq!(data(&core, &acc.docket).last().unwrap(), &json!({ "reason": "pane closed", "block": "block:96" }));
}

/// V8: `mark_lost` ends the attempt lost and keeps its slot charged
/// (`held`); the tracker showing its pane gone lets the slot go, with
/// nothing more on the record.
#[test]
fn a_marked_lost_attempt_lets_go_once_its_pane_is_shown_gone() {
    let mut core = core();
    let (acc, me, _) = running(&mut core, "66666666666666666666666666666666", "block:97");
    core.commit(&[Who::Hub], |tx, s| {
        let (run, a) = (cs::run(tx.conn(), acc.run)?.unwrap(), cs::attempt(tx.conn(), me)?.unwrap());
        let step = tr::step(&a.attempt(), &Event::Reconcile(tr::Evidence::Doubt), Actor::Observer).unwrap();
        admit::apply(tx, s, &run, &a, step, Effects { reason: Some(ReasonCode::CoverageFailed), ..Default::default() })?;
        let (run, a) = (cs::run(tx.conn(), acc.run)?.unwrap(), cs::attempt(tx.conn(), me)?.unwrap());
        let step = tr::step(&a.attempt(), &Event::MarkLost, Actor::Owner).unwrap();
        let fx = Effects {
            end: Some(End::new(Outcome::Lost, ReasonCode::Lost)),
            release: Some(json!({ "reason": "marked lost", "block": "block:97" })),
            by: Some("you".into()),
            hold: true,
            ..Default::default()
        };
        admit::apply(tx, s, &run, &a, step, fx)
    })
    .unwrap();
    let c = core.store.conn();
    let a = cs::attempt(c, me).unwrap().unwrap();
    assert_eq!((a.phase, a.outcome, a.held), (AttemptPhase::Ended, Some(Outcome::Lost), true));
    let alloc = |core: &Core| core.store.conn().query_row("SELECT state FROM exec_allocations WHERE run_id = ?1", [acc.run.hex()], |r| r.get::<_, String>(0)).unwrap();
    assert_eq!(alloc(&core), "claimed", "its slot stays charged");
    let ended = entries(&core, &acc.docket).into_iter().rfind(|e| e.data["event"] == "ended").unwrap();
    assert_eq!((ended.data["outcome"].as_str(), ended.data["by"].as_str()), (Some("lost"), Some("you")));
    // Leaving isn't proof the pane is gone: still charged.
    let (out, _) = core.commit(&[Who::Hub], |tx, s| release_only(tx, s, &acc.docket, "block:97", "left", TrackerEnd::new(ReasonCode::Left))).unwrap();
    assert!(out.let_go.is_empty());
    assert_eq!(alloc(&core), "claimed");
    let n = core.store.entries(&acc.docket).unwrap().len();
    let (out, _) = core.commit(&[Who::Hub], |tx, s| release_only(tx, s, &acc.docket, "block:97", "pane closed", TrackerEnd::new(ReasonCode::PaneClosed))).unwrap();
    assert_eq!(out.let_go, [me]);
    assert!(!cs::attempt(core.store.conn(), me).unwrap().unwrap().held);
    assert_eq!(alloc(&core), "released");
    assert_eq!(core.store.entries(&acc.docket).unwrap().len(), n + 1, "the pane's own release, nothing for the attempt");
}

/// A29: a resume of the binding's own session keeps the attempt and raises
/// its generation; the claim names the run.
#[test]
fn a_resume_of_its_own_session_raises_the_generation() {
    let mut core = core();
    let (acc, me, binding) = running(&mut core, "77777777777777777777777777777777", "block:98");
    core.commit(&[Who::Hub], |tx, s| claim_in(tx, s, &acc.docket, "block:98", "s-2", "resume", &agent("block:98"), true)).unwrap();
    let b = cs::binding(core.store.conn(), binding).unwrap().unwrap();
    assert_eq!((b.generation, b.agent_session.as_deref()), (2, Some("s-2")));
    assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Running);
    let claim = data(&core, &acc.docket).pop().unwrap();
    assert_eq!((claim["session"].as_str(), claim["generation"].as_u64(), claim["run"].as_str()), (Some("s-2"), Some(2), Some(acc.run.hex().as_str())));
}

/// N7, V9, B-3: a basic attempt's end carries a `control_observed`
/// receipt signed by the hub's `exec-control` key, which accepting a basic
/// run made ready outside the transaction.
#[test]
fn a_basic_attempts_end_is_signed_with_the_control_key() {
    use crate::control::admit::tests::{spec_a, submission};
    let mut core = core();
    let mut spec = spec_a();
    spec.placement = crate::execution::spec::Placement::Basic { host: "rex:studio".into() };
    let acc = crate::control::accept::submit_in(&mut core, &submission(spec, "abcdabcdabcdabcdabcdabcdabcdabcd")).unwrap();
    let control = core.keys.iter().find(|k| k.name == crate::hub::CONTROL_KEY).map(|k| k.keyid()).expect("made ready by accept");
    let c = core.store.conn();
    let at = crate::time::now_ms();
    cs::insert_attempt(
        c,
        &cs::NewAttempt {
            run_id: acc.run,
            n: 1,
            worker_id: worker(),
            kind: AttemptKind::Basic,
            phase: AttemptPhase::Running,
            offer_id: None,
            workspace_key: None,
            placement: None,
            at: &at,
        },
    )
    .unwrap();
    let r = cs::run(c, acc.run).unwrap().unwrap();
    let mut running = r.clone();
    running.status = crate::execution::state::RunStatus::Running;
    running.current_n = Some(1);
    cs::put_run(c, &r, &running, &at).unwrap();
    let me = AttemptRef { run: acc.run, n: 1 };
    cs::insert_binding(
        c,
        &cs::NewBinding {
            binding_id: BindingId(cs::new_id()),
            attempt: me,
            generation: 1,
            worker_id: worker(),
            instance: "studio-rex",
            session: Some("session:wh-1"),
            window: None,
            block: Some("block:200"),
            label: &acc.docket,
            agent_session: None,
            activation: AttemptKind::Basic.activation(),
            correlation: None,
            state: BindingState::Live,
            at: &at,
        },
    )
    .unwrap();
    core.commit(&[Who::Hub], |tx, s| release_only(tx, s, &acc.docket, "block:200", "pane closed", TrackerEnd::new(ReasonCode::PaneClosed))).unwrap();
    let a = cs::attempt(core.store.conn(), me).unwrap().unwrap();
    let digest = a.receipt.expect("a control_observed receipt");
    let env: Envelope = serde_json::from_slice(&core.store.blob(digest.hex()).unwrap().unwrap()).unwrap();
    assert_eq!(env.verify_as(RECEIPT_PAYLOAD_TYPE, |k| k == control).unwrap(), control);
    let r: Receipt = serde_json::from_slice(&env.payload_bytes().unwrap()).unwrap();
    assert_eq!((r.class, r.outcome), (ReceiptClass::ControlObserved, Outcome::Exited));
}
