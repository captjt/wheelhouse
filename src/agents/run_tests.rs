//! The tracker and runs (docs/fleet-v2.md §7.2, §7.3; B1, B2, B3, N7, N9,
//! N10, S7, A29, A32): each row of §7.3's table ends the attempt in the
//! release's own commit, with its outcome and reason.

use super::*;
use crate::control::admit::tests as at;
use crate::execution::binding::BindingState;
use crate::execution::codes::Outcome;
use crate::execution::receipt::{RECEIPT_PAYLOAD_TYPE, Receipt, ReceiptClass};
use crate::execution::state::{AttemptPhase, RunStatus};
use crate::execution::wire::Command;
use crate::mirror::Record;
use crate::record::Envelope;

/// The mirror shows an agent in `block`, a pane named `label`, read in full.
pub(super) fn shown(core: &mut Core, block: &str, label: &str) {
    let fg = json!({ "foreground": { "name": "claude", "cwd": "/Users/you/git/api" } });
    let recs = vec![Record { state: "idle".into(), app: Some("claude-code".into()), ..Default::default() }];
    core.mirror.apply_pane_status("session:wh-1", block, recs, Some(&fg), None);
    core.mirror.panes.get_mut(block).unwrap().label = label.into();
}

/// Rex's follower connected, its server read in full.
pub(super) fn followed(core: &mut Core) {
    core.mirror.set_link(crate::runtime::Kind::Rex, true, None, true);
}

/// The embedded worker's key signs receipts on this thread (M1-C's
/// `ReceiptSigner`), as `worker::boot` installs it in `wh serve`.
pub(super) fn signing() {
    TEST_RECEIPTS.with(|s| *s.borrow_mut() = Some(crate::worker::ReceiptSigner::new(at::worker_key())));
}

pub(super) fn attempt(core: &Core, a: crate::execution::ids::AttemptRef) -> cs::AttemptRow {
    cs::attempt(core.store.conn(), a).unwrap().unwrap()
}

fn end_of(core: &Core, a: crate::execution::ids::AttemptRef) -> (AttemptPhase, Option<Outcome>, Option<ReasonCode>) {
    let a = attempt(core, a);
    (a.phase, a.outcome, a.end_reason)
}

fn hook_at(core: &mut Core, event: &str, block: &str, p: Value) -> Value {
    hook(core, event, "claude-code", block, &p).unwrap()
}

fn data_of(core: &Core, docket: &str) -> Vec<(String, Value)> {
    at::entries(core, docket).into_iter().map(|e| (e.kind, e.data)).collect()
}

/// The pane's run, as `wh join` made it: (run, attempt, binding).
fn join_run(core: &Core, block: &str) -> (cs::RunRow, cs::AttemptRow, cs::BindingRow) {
    let (b, run, a) = binding_of(core, block).expect("a binding");
    (run, a, b)
}

/// B1, §7.3 row 1, T05's `tracker.release`: the pane closed, and once its
/// grace is over the tracker's release ends the attempt in the same
/// commit: the `release` with the run's fields, `run ended` naming an
/// `observed_exit` receipt the worker's key signed, the status, and
/// `Settle` for the worker. Once: later ticks write nothing more.
#[test]
fn a_closed_panes_release_ends_its_attempt_once() {
    let mut core = at::core();
    signing();
    let (acc, me, binding) = at::running(&mut core, "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1", "block:91");
    shown(&mut core, "block:91", &acc.docket);
    reconcile(&mut core, ["block:91".to_string()]);
    assert_eq!(docket_of(&core, "block:91").as_deref(), Some(acc.docket.as_str()), "tracked on its run's docket");
    let before = core.store.entries(&acc.docket).unwrap().len();
    followed(&mut core);
    // Not before the grace is over.
    core.mirror.panes.remove("block:91");
    reconcile(&mut core, ["block:91".to_string()]);
    tick(&mut core);
    assert_eq!(attempt(&core, me).phase, AttemptPhase::Running);
    pass(GRACE);
    tick(&mut core);
    assert!(docket_of(&core, "block:91").is_none());
    assert_eq!(end_of(&core, me), (AttemptPhase::Ended, Some(Outcome::Exited), Some(ReasonCode::PaneClosed)));
    let c = core.store.conn();
    assert_eq!(cs::binding(c, binding).unwrap().unwrap().state, BindingState::Released);
    let run = cs::run(c, acc.run).unwrap().unwrap();
    assert_eq!((run.status, run.outcome), (RunStatus::Ended, Some(Outcome::Exited)));
    // The receipt: observed_exit, the worker's key.
    let digest = attempt(&core, me).receipt.expect("an observed_exit receipt");
    let env: Envelope = serde_json::from_slice(&core.store.blob(digest.hex()).unwrap().unwrap()).unwrap();
    assert_eq!(env.verify_as(RECEIPT_PAYLOAD_TYPE, |k| k == at::worker_key().keyid()).unwrap(), at::worker_key().keyid());
    let r: Receipt = serde_json::from_slice(&env.payload_bytes().unwrap()).unwrap();
    assert_eq!((r.class, r.attempt, r.outcome, r.reason), (ReceiptClass::ObservedExit, me, Outcome::Exited, ReasonCode::PaneClosed));
    // The record: one release, run ended, the status.
    let e = data_of(&core, &acc.docket);
    assert_eq!(e[before..].iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["release", "observed", "set"]);
    assert_eq!(e[before].1, json!({ "reason": "pane closed", "block": "block:91", "run": acc.run.hex(), "attempt": 1 }));
    assert_eq!(e[before + 1].1["event"], "ended");
    assert_eq!(core.store.state(&acc.docket).unwrap().unwrap().status, "done");
    // Settle for the worker (B1).
    let settle = at::commands(&core).into_iter().find_map(|c| match c.body {
        Command::Settle(x) => Some(x),
        _ => None,
    });
    assert_eq!(settle.map(|s| (s.attempt, s.reason)), Some((me, ReasonCode::PaneClosed)));
    // Once: the tracker has let it go.
    pass(GRACE);
    tick(&mut core);
    reconcile(&mut core, ["block:91".to_string()]);
    tick(&mut core);
    assert_eq!(core.store.entries(&acc.docket).unwrap().len(), before + 3, "one release, one run ended");
    assert!(core.verify(&acc.docket).unwrap().ok);
}

/// B3, §7.3: `/clear` (a new session on a docket with work on it) ends the
/// attempt with `new_session` in the release's commit, and the pane moves
/// to a docket of its own as today.
#[test]
fn clear_ends_the_attempt_and_the_pane_moves_as_today() {
    let mut core = at::core();
    let (acc, me, _) = at::running(&mut core, "a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2", "block:92");
    shown(&mut core, "block:92", &acc.docket);
    hook_at(&mut core, "SessionStart", "block:92", json!({ "session_id": "s-1", "source": "startup" }));
    assert_eq!(attempt(&core, me).phase, AttemptPhase::Running, "its first session keeps it");
    hook_at(&mut core, "SessionStart", "block:92", json!({ "session_id": "s-2", "source": "clear" }));
    assert_eq!(end_of(&core, me), (AttemptPhase::Ended, Some(Outcome::Exited), Some(ReasonCode::NewSession)));
    let moved = docket_of(&core, "block:92").unwrap();
    assert_ne!(moved, acc.docket, "a docket of its own, as today");
    assert_eq!(core.store.state(&moved).unwrap().unwrap().session.as_deref(), Some("s-2"));
    let e = data_of(&core, &acc.docket);
    let rel = e.iter().rposition(|(k, _)| k == "release").unwrap();
    assert_eq!(e[rel].1["reason"], "new session (clear)");
    assert_eq!(e[rel + 1].1["reason"], "new_session");
    assert!(binding_of(&core, "block:92").is_none(), "the pane is unmanaged now");
}

/// A29, B3: a resume of the binding's own session keeps the attempt and
/// raises its generation; a resume of another session on the same docket
/// ends it (`new_session`), and the pane stays there, unmanaged.
#[test]
fn a_resume_keeps_its_own_session_and_ends_for_another() {
    let mut core = at::core();
    let (acc, me, binding) = at::running(&mut core, "a3a3a3a3a3a3a3a3a3a3a3a3a3a3a3a3", "block:93");
    shown(&mut core, "block:93", &acc.docket);
    hook_at(&mut core, "SessionStart", "block:93", json!({ "session_id": "s-1", "source": "startup" }));
    hook_at(&mut core, "SessionStart", "block:93", json!({ "session_id": "s-1", "source": "resume" }));
    assert_eq!(attempt(&core, me).phase, AttemptPhase::Running);
    let b = cs::binding(core.store.conn(), binding).unwrap().unwrap();
    assert_eq!((b.generation, b.agent_session.as_deref()), (2, Some("s-1")), "A29");
    let claim = data_of(&core, &acc.docket).into_iter().rfind(|(k, _)| k == "claim").unwrap().1;
    assert_eq!((claim["generation"].as_u64(), claim["run"].as_str()), (Some(2), Some(acc.run.hex().as_str())));

    // Another session that was on this docket, resumed in this pane.
    let other = AgentRef { app: "claude-code".into(), host: "local".into(), block: "block:old".into(), ..Default::default() };
    core.append(&acc.docket, "claim", &Who::Hub, None, json!({ "session": "s-0", "source": "startup", "agent": other })).unwrap();
    hook_at(&mut core, "SessionStart", "block:93", json!({ "session_id": "s-0", "source": "resume" }));
    assert_eq!(end_of(&core, me), (AttemptPhase::Ended, Some(Outcome::Exited), Some(ReasonCode::NewSession)));
    assert_eq!(docket_of(&core, "block:93").as_deref(), Some(acc.docket.as_str()), "it stays on the docket");
    let tail: Vec<String> = data_of(&core, &acc.docket).into_iter().rev().take(3).map(|(k, _)| k).collect();
    assert_eq!(tail, ["claim", "observed", "release"], "the release and the run's end, then the claim, in one commit");
    assert_eq!(core.agents.by_block["block:93"].session.as_deref(), Some("s-0"));
}

/// §7.3: a `/clear` on a fresh docket re-claims it without a release
/// today; for a run's pane, the attempt ends there too (`new_session`).
/// A32: `wh join` attaches a run born Running, and the pane's empty
/// docket of its own is dropped, as today.
#[test]
fn a_fresh_clear_ends_a_join_run_and_the_pane_stays() {
    let mut core = at::core();
    let d = core.open(&Who::Owner, "Fix the retry test", json!({ "protocol": "none" })).unwrap();
    shown(&mut core, "block:94", "api");
    reconcile(&mut core, ["block:94".to_string()]);
    let own = docket_of(&core, "block:94").unwrap();
    hook_at(&mut core, "SessionStart", "block:94", json!({ "session_id": "s-1", "source": "startup" }));
    join(&mut core, "block:94", &d, None).unwrap();
    assert_eq!(core.store.state(&own).unwrap().unwrap().status, "dropped");
    let (run, a, b) = join_run(&core, "block:94");
    assert_eq!((run.origin.as_str(), run.docket.as_str(), a.kind, a.phase), ("join", d.as_str(), AttemptKind::Attached, AttemptPhase::Running));
    assert_eq!((b.state, b.agent_session.as_deref(), b.label.as_str()), (BindingState::Live, Some("s-1"), "api"));
    let claim = data_of(&core, &d).into_iter().find(|(k, _)| k == "claim").unwrap().1;
    assert_eq!((claim["source"].as_str(), claim["run"].as_str()), (Some("join"), Some(run.run_id.hex().as_str())), "one claim, with the run's fields");

    hook_at(&mut core, "SessionStart", "block:94", json!({ "session_id": "s-2", "source": "clear" }));
    let me = a.attempt_ref();
    assert_eq!(end_of(&core, me), (AttemptPhase::Ended, Some(Outcome::Exited), Some(ReasonCode::NewSession)));
    assert_eq!(docket_of(&core, "block:94").as_deref(), Some(d.as_str()), "re-claimed, as today");
    assert_eq!(core.store.state(&d).unwrap().unwrap().session.as_deref(), Some("s-2"));
}

/// B3, §7.2: `wh leave` ends a managed attempt (`exited`, `left`) in the
/// release's commit; the pane gets a docket of its own as today. S7: run
/// milestones aren't work, so an empty pane docket is still dropped once
/// its last agent leaves.
#[test]
fn leave_ends_the_attempt_and_an_empty_pane_docket_still_drops() {
    let mut core = at::core();
    shown(&mut core, "block:95", "api");
    shown(&mut core, "block:96", "web");
    reconcile(&mut core, ["block:95".to_string(), "block:96".to_string()]);
    let p = docket_of(&core, "block:95").unwrap();
    // Another pane joins the first's own docket, then leaves it.
    join(&mut core, "block:96", &p, Some("tests")).unwrap();
    let (run, a, _) = join_run(&core, "block:96");
    assert_eq!(run.docket, p);
    let v = leave(&mut core, "block:96", None).unwrap();
    assert_eq!(end_of(&core, a.attempt_ref()), (AttemptPhase::Ended, Some(Outcome::Exited), Some(ReasonCode::Left)));
    assert_eq!(v["left"], p.as_str());
    let own = v["docket"].as_str().unwrap().to_string();
    assert_eq!(docket_of(&core, "block:96").as_deref(), Some(own.as_str()), "a docket of its own");
    assert!(data_of(&core, &p).iter().any(|(k, d)| k == "observed" && d["what"] == "run"), "the run's milestones are on it");
    assert_eq!(core.store.state(&p).unwrap().unwrap().status, "in_progress", "its first pane is still on it");
    // The first pane leaves too: nothing but the hub's own writes, so dropped.
    leave(&mut core, "block:95", None).unwrap();
    assert_eq!(core.store.state(&p).unwrap().unwrap().status, "dropped");
}

/// B3, §7.2: a second `wh join` ends the old join run (`exited`,
/// `joined_elsewhere`) in the join's own commit, and the new docket gets
/// its own join run.
#[test]
fn a_second_join_ends_the_old_join_run() {
    let mut core = at::core();
    let d1 = core.open(&Who::Owner, "First", json!({ "protocol": "none" })).unwrap();
    let d2 = core.open(&Who::Owner, "Second", json!({ "protocol": "none" })).unwrap();
    shown(&mut core, "block:97", "api");
    reconcile(&mut core, ["block:97".to_string()]);
    join(&mut core, "block:97", &d1, None).unwrap();
    let (r1, a1, _) = join_run(&core, "block:97");
    let n1 = core.store.entries(&d1).unwrap().len();
    join(&mut core, "block:97", &d2, Some("reviewer")).unwrap();
    assert_eq!(end_of(&core, a1.attempt_ref()), (AttemptPhase::Ended, Some(Outcome::Exited), Some(ReasonCode::JoinedElsewhere)));
    let e = data_of(&core, &d1);
    assert_eq!(e[n1..].iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["release", "observed", "set"]);
    assert_eq!((e[n1].1["reason"].as_str(), e[n1].1["run"].as_str()), (Some(format!("joined {d2}").as_str()), Some(r1.run_id.hex().as_str())));
    let (r2, a2, _) = join_run(&core, "block:97");
    assert_eq!((r2.docket.as_str(), r2.origin.as_str(), a2.phase), (d2.as_str(), "join", AttemptPhase::Running));
    assert_eq!(docket_of(&core, "block:97").as_deref(), Some(d2.as_str()));
    // Joining where it is already: nothing new.
    let v = join(&mut core, "block:97", &d2, None).unwrap();
    assert_eq!(v["already"], true);
    assert_eq!(cs::runs_on(core.store.conn(), &d2).unwrap().len(), 1);
}

/// §7.2: a pane a dispatched run holds is refused (`binding_managed`):
/// nothing is written, and the pane stays on its run's docket.
#[test]
fn a_dispatched_runs_pane_isnt_joined_elsewhere() {
    let mut core = at::core();
    let (acc, me, _) = at::running(&mut core, "a4a4a4a4a4a4a4a4a4a4a4a4a4a4a4a4", "block:98");
    shown(&mut core, "block:98", &acc.docket);
    let other = core.open(&Who::Owner, "Elsewhere", json!({ "protocol": "none" })).unwrap();
    let (n, m) = (core.store.entries(&other).unwrap().len(), core.store.entries(&acc.docket).unwrap().len());
    let err = join(&mut core, "block:98", &other, None).unwrap_err();
    assert_eq!(err.downcast_ref::<agent_tx::Managed>().map(|m| m.0.clone()), Some(format!("this pane is {}'s", acc.alias)));
    assert_eq!((core.store.entries(&other).unwrap().len(), core.store.entries(&acc.docket).unwrap().len()), (n, m));
    assert_eq!(attempt(&core, me).phase, AttemptPhase::Running);
    assert_eq!(docket_of(&core, "block:98").as_deref(), Some(acc.docket.as_str()));
}

/// N7: a Herdr terminal's join stays on the legacy path, with no run;
/// §7.2: `wh join` never creates a pane.
#[test]
fn a_herdr_join_makes_no_run() {
    let mut core = at::core();
    let d = core.open(&Who::Owner, "Herdr", json!({ "protocol": "none" })).unwrap();
    let fg = json!({ "foreground": { "name": "claude", "cwd": "/Users/you/git/api" } });
    let rec = vec![Record { state: "idle".into(), app: Some("claude-code".into()), ..Default::default() }];
    core.mirror.apply_pane_status("herdr:s1", "herdr:t7", rec, Some(&fg), None);
    reconcile(&mut core, ["herdr:t7".to_string()]);
    join(&mut core, "herdr:t7", &d, None).unwrap();
    assert_eq!(docket_of(&core, "herdr:t7").as_deref(), Some(d.as_str()));
    assert!(cs::runs_on(core.store.conn(), &d).unwrap().is_empty(), "no run");
    let claim = data_of(&core, &d).into_iter().find(|(k, _)| k == "claim").unwrap().1;
    assert!(claim.get("run").is_none());
    leave(&mut core, "herdr:t7", None).unwrap();
    assert!(cs::runs_on(core.store.conn(), &d).unwrap().is_empty());
}

/// B2, §7.3's last bullet: a `SessionStart` and a `UserPromptSubmit` sent
/// before `Started` is admitted leave one docket: a pane with a pending
/// binding never gets one of its own, nor does the follower adopt it; the
/// admission tracks it on its run's docket.
#[test]
fn hooks_before_the_admission_leave_one_docket() {
    let mut core = at::core();
    let (acc, me, bind, act) = at::registered(&mut core, "a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5", "block:99");
    let before = dockets(&core);
    shown(&mut core, "block:99", &bind.label);
    reconcile(&mut core, ["block:99".to_string()]);
    assert!(docket_of(&core, "block:99").is_none(), "a pending binding isn't adopted");
    let v = hook_at(&mut core, "SessionStart", "block:99", json!({ "session_id": "s-1", "source": "startup" }));
    assert_eq!(v["docket"], acc.docket.as_str());
    hook_at(&mut core, "UserPromptSubmit", "block:99", json!({ "session_id": "s-1", "prompt": "Fix the flaky retry test" }));
    assert_eq!(dockets(&core), before, "no docket of its own");
    // Started is admitted: the pane is on its run's docket, and only there.
    crate::control::admit::started_embedded(&mut core, crate::control::admit::Exec { binding: bind.binding, activation: act.activation, generation: 1 }).unwrap().unwrap();
    assert_eq!(attempt(&core, me).phase, AttemptPhase::Running);
    hook_at(&mut core, "SessionStart", "block:99", json!({ "session_id": "s-1", "source": "startup" }));
    hook_at(&mut core, "UserPromptSubmit", "block:99", json!({ "session_id": "s-1", "prompt": "Fix the flaky retry test" }));
    assert_eq!(docket_of(&core, "block:99").as_deref(), Some(acc.docket.as_str()));
    assert_eq!(dockets(&core), before, "one docket");
    let claims = data_of(&core, &acc.docket).into_iter().filter(|(k, _)| k == "claim").count();
    assert_eq!(claims, 2, "the admission's, then its session's");
    let notes = data_of(&core, &acc.docket).into_iter().filter(|(k, d)| k == "note" && d["via"] == "prompt").count();
    assert_eq!(notes, 1, "the prompt once: the admission's, which the hook's report matches");
}

fn dockets(core: &Core) -> usize {
    core.store.states().unwrap().len()
}

/// N10: the agent's exec failed after its admission: the tracker lets the
/// pane go and ends the attempt (`failed`, `exec_failed`) in one commit.
#[test]
fn an_exec_failure_ends_the_attempt_failed() {
    let mut core = at::core();
    let (acc, me, _) = at::running(&mut core, "a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6", "block:100");
    exec_failed(&mut core, "block:100").unwrap();
    assert_eq!(end_of(&core, me), (AttemptPhase::Ended, Some(Outcome::Failed), Some(ReasonCode::ExecFailed)));
    assert!(docket_of(&core, "block:100").is_none());
    assert_eq!(cs::run(core.store.conn(), acc.run).unwrap().unwrap().outcome, Some(Outcome::Failed));
}

/// B1, §7.3's `agents::settle` row: the pen came back and the pane's agent
/// left meanwhile, untracked here: its release ends the attempt.
#[test]
fn settle_ends_the_attempt_of_a_pane_that_left_meanwhile() {
    let mut core = at::core();
    let (acc, me, _) = at::running(&mut core, "a7a7a7a7a7a7a7a7a7a7a7a7a7a7a7a7", "block:101");
    // Its leaving wasn't kept: untracked, and the pane isn't there.
    core.agents.by_block.remove("block:101");
    settle(&mut core, &acc.docket);
    assert_eq!(end_of(&core, me), (AttemptPhase::Ended, Some(Outcome::Exited), Some(ReasonCode::PaneClosed)));
    let rel = data_of(&core, &acc.docket).into_iter().rfind(|(k, _)| k == "release").unwrap().1;
    assert_eq!(rel["run"], acc.run.hex().as_str());
}

/// A pane Review or Build opened, as `review::rounds::adopt` and
/// `build::steps::open_role` record it: tracked, then its one claim with
/// its attached run.
fn opened(core: &mut Core, docket: &str, block: &str, label: &str, origin: &str, role: crate::execution::spec::RoleSpec, claim_role: &str) -> Option<agent_tx::Attached> {
    opened_resuming(core, docket, block, label, origin, role, claim_role, None)
}

/// `opened`, for a pane opened to resume `agent_session` (Review's next
/// round, Build's address round), as their launches say it.
#[allow(clippy::too_many_arguments)]
fn opened_resuming(
    core: &mut Core,
    docket: &str,
    block: &str,
    label: &str,
    origin: &str,
    role: crate::execution::spec::RoleSpec,
    claim_role: &str,
    agent_session: Option<&str>,
) -> Option<agent_tx::Attached> {
    let a = AgentRef {
        app: "claude-code".into(),
        host: "local".into(),
        block: block.into(),
        rex_session: "wheelhouse-review".into(),
        pane: label.into(),
        cwd: Some("~/git/api".into()),
    };
    let created = crate::runtime::Created { session_id: "session:wh-r".into(), window_id: Some("window:3".into()), block_id: block.into() };
    adopt(core, docket, &a, Some("Read .tmp/ground-rules.md"));
    let o = Opened {
        docket,
        agent: &a,
        created: &created,
        cwd: "/Users/you/git/api",
        claim: json!({ "source": "wheelhouse", "role": claim_role, "agent": a }),
        origin,
        role,
        agent_session,
    };
    claim_opened(core, o).unwrap()
}

fn role(kind: crate::execution::spec::RoleKind, instance: &str, label: &str) -> crate::execution::spec::RoleSpec {
    crate::execution::spec::RoleSpec { kind, instance: Some(instance.into()), label: Some(label.into()), round: None }
}

/// S2, §7.2: Review's reviewer and checker panes are claimed once each,
/// and each claim's commit records an attached run (`origin: review`, the
/// round's role instance, born Running, `activation: not_required`). A
/// close of its pane ends the run through the tracker (B1), and the
/// Review docket's status stays its protocol's.
#[test]
fn reviews_panes_record_one_claim_and_an_attached_run() {
    use crate::execution::spec::RoleKind;
    let mut core = at::core();
    let d = core.open(&Who::Hub, "Review acme/api#3", json!({ "protocol": "review" })).unwrap();
    let before = core.store.entries(&d).unwrap().len();
    let r = opened(&mut core, &d, "block:r1", "api-3", "review", role(RoleKind::Reviewer, "review:acme/api#3/r1/claude", "claude reviewer"), "claude reviewer").expect("a run");
    let c = opened(&mut core, &d, "block:r2", "api-3-check", "review", role(RoleKind::Checker, "review:acme/api#3/r1/check", "checker"), "checker").expect("a run");
    let e = data_of(&core, &d);
    assert_eq!(e[before..].iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["claim", "claim"], "one claim each, and nothing else");
    assert_eq!((e[before].1["role"].as_str(), e[before].1["run"].as_str()), (Some("claude reviewer"), Some(r.run.run_id.hex().as_str())));
    let conn = core.store.conn();
    for (x, inst) in [(&r, "review:acme/api#3/r1/claude"), (&c, "review:acme/api#3/r1/check")] {
        let run = cs::run(conn, x.run.run_id).unwrap().unwrap();
        assert_eq!((run.origin.as_str(), run.principal.as_str(), run.role_instance.as_deref(), run.status), ("review", "controller:review", Some(inst), RunStatus::Running));
        let a = cs::attempt(conn, x.attempt).unwrap().unwrap();
        assert_eq!((a.kind, a.activation), (AttemptKind::Attached, crate::execution::state::ActivationMode::NotRequired));
    }
    // Review closes its checker's pane: the tracker ends the run.
    followed(&mut core);
    core.mirror.gone.insert("block:r2".into());
    reconcile(&mut core, ["block:r2".to_string()]);
    pass(GRACE);
    tick(&mut core);
    assert_eq!(end_of(&core, c.attempt), (AttemptPhase::Ended, Some(Outcome::Exited), Some(ReasonCode::PaneClosed)));
    assert_eq!(attempt(&core, r.attempt).phase, AttemptPhase::Running);
    assert_eq!(core.store.state(&d).unwrap().unwrap().status, "in_progress", "a Review docket's status is its protocol's");
}

/// S2, §7.2: Build's label-based close stays; recording the new run gives
/// up the old run's role (`holds_role = 0`) in the claim's commit, and
/// the old run ends when the tracker lets its pane go (B1).
#[test]
fn builds_new_role_pane_takes_the_role_from_the_old_run() {
    use crate::execution::spec::RoleKind;
    let mut core = at::core();
    let d = core.open(&Who::Hub, "Build ENG-12", json!({ "protocol": "none" })).unwrap();
    let old = opened(&mut core, &d, "block:b1", "D-1-builder", "build", role(RoleKind::Builder, &format!("build:{d}/builder"), "Build builder"), "Build builder").unwrap();
    let new = opened(&mut core, &d, "block:b2", "D-1-builder", "build", role(RoleKind::Builder, &format!("build:{d}/builder"), "Build builder"), "Build builder").unwrap();
    let conn = core.store.conn();
    let (o, n) = (cs::run(conn, old.run.run_id).unwrap().unwrap(), cs::run(conn, new.run.run_id).unwrap().unwrap());
    assert_eq!((o.holds_role, o.status), (false, RunStatus::Running), "given up, still running until its pane goes");
    assert_eq!((n.holds_role, n.principal.as_str()), (true, "controller:build"));
    assert_eq!(cs::run_holding(conn, &format!("build:{d}/builder")).unwrap().map(|r| r.run_id), Some(new.run.run_id));
    followed(&mut core);
    core.mirror.gone.insert("block:b1".into());
    reconcile(&mut core, ["block:b1".to_string()]);
    pass(GRACE);
    tick(&mut core);
    assert_eq!(end_of(&core, old.attempt), (AttemptPhase::Ended, Some(Outcome::Exited), Some(ReasonCode::PaneClosed)));
    assert_eq!(attempt(&core, new.attempt).phase, AttemptPhase::Running);
}

/// V5, §7.3: at boot, `load` tracks the panes of live attached bindings,
/// Review's included, on their run's docket, without judging them: the
/// mirror is empty then. Nothing is judged before the follower's first
/// complete read; after it, a gone pane's grace runs and its release ends
/// the attempt (A19t).
#[test]
fn at_boot_attached_panes_are_tracked_and_judged_only_after_a_full_read() {
    use crate::execution::spec::RoleKind;
    let mut core = at::core();
    let d = core.open(&Who::Hub, "Review acme/api#4", json!({ "protocol": "review" })).unwrap();
    let r = opened(&mut core, &d, "block:r9", "api-4", "review", role(RoleKind::Reviewer, "review:acme/api#4/r1/claude", "claude reviewer"), "claude reviewer").unwrap();
    // A restart: the tracker's memory and the mirror are gone.
    core.agents.by_block.clear();
    core.mirror = crate::mirror::Mirror::default();
    load(&mut core).unwrap();
    assert_eq!(docket_of(&core, "block:r9").as_deref(), Some(d.as_str()), "tracked at boot");
    for _ in 0..3 {
        reconcile(&mut core, ["block:r9".to_string()]);
        pass(GRACE);
        tick(&mut core);
    }
    assert_eq!(attempt(&core, r.attempt).phase, AttemptPhase::Running, "nothing judged before a full read");
    assert_eq!(docket_of(&core, "block:r9").as_deref(), Some(d.as_str()));
    // The follower reads Rex in full, and the pane isn't there.
    followed(&mut core);
    reconcile(&mut core, ["block:r9".to_string()]);
    tick(&mut core);
    assert_eq!(attempt(&core, r.attempt).phase, AttemptPhase::Running, "its grace runs first");
    pass(GRACE);
    tick(&mut core);
    assert_eq!(end_of(&core, r.attempt), (AttemptPhase::Ended, Some(Outcome::Exited), Some(ReasonCode::PaneClosed)));
}

/// B2, §7.3: after a restart, `load` takes a live binding's docket over a
/// claim with a session elsewhere (a stray docket a hook opened for it).
#[test]
fn at_boot_a_live_binding_wins_over_a_claim_with_a_session() {
    let mut core = at::core();
    let (acc, _, _) = at::running(&mut core, "a8a8a8a8a8a8a8a8a8a8a8a8a8a8a8a8", "block:102");
    shown(&mut core, "block:102", &acc.docket);
    hook_at(&mut core, "SessionStart", "block:102", json!({ "session_id": "s-1", "source": "startup" }));
    // A stray docket claims the same pane with a session, newer.
    let a = AgentRef { app: "claude-code".into(), host: "local".into(), block: "block:102".into(), ..Default::default() };
    let stray = core.open(&Who::Hub, "Claude Code in git/api", json!({ "protocol": "agent", "title_source": "pane", "agent": a })).unwrap();
    core.append(&stray, "claim", &Who::Hub, None, json!({ "session": "s-9", "source": "startup", "agent": a })).unwrap();
    core.agents.by_block.clear();
    load(&mut core).unwrap();
    assert_eq!(docket_of(&core, "block:102").as_deref(), Some(acc.docket.as_str()), "the run's, over {stray}");
    assert_eq!(core.agents.by_block["block:102"].session.as_deref(), Some("s-1"), "its session, as its docket claims it");
}

/// A basic run (A30, `--host rex:<h>`) whose create's outcome is unknown
/// (A31u), as M1-D1's basic placement leaves it.
pub(crate) fn basic_unknown_run(core: &mut Core, request: &str, host: &str) -> (crate::control::accept::Accepted, crate::execution::ids::AttemptRef) {
    use crate::control::admit::{Effects, apply};
    use crate::execution::transition::{self as tr, Actor, Event};
    let mut spec = at::spec_a();
    spec.placement = crate::execution::spec::Placement::Basic { host: host.into() };
    let acc = crate::control::accept::submit_in(core, &at::submission(spec, request)).unwrap();
    let me = crate::execution::ids::AttemptRef { run: acc.run, n: 1 };
    let c = core.store.conn();
    let now = crate::time::now_ms();
    let new = cs::NewAttempt {
        run_id: acc.run,
        n: 1,
        worker_id: at::worker(),
        kind: AttemptKind::Basic,
        phase: AttemptPhase::Starting,
        offer_id: None,
        workspace_key: None,
        placement: None,
        at: &now,
    };
    cs::insert_attempt(c, &new).unwrap();
    let r = cs::run(c, acc.run).unwrap().unwrap();
    let mut starting = r.clone();
    starting.status = RunStatus::Starting;
    starting.current_n = Some(1);
    cs::put_run(c, &r, &starting, &now).unwrap();
    core.commit(&[Who::Hub], |tx, s| {
        let (run, a) = (cs::run(tx.conn(), acc.run)?.unwrap(), cs::attempt(tx.conn(), me)?.unwrap());
        let step = tr::step(&a.attempt(), &Event::BasicUnknown, Actor::Control).unwrap();
        apply(tx, s, &run, &a, step, Effects { reason: Some(ReasonCode::CreateUnknown), ..Default::default() })
    })
    .unwrap();
    (acc, me)
}

/// The follower shows an agent's pane named `label` in the `wheelhouse`
/// session on Rex host `host`.
pub(crate) fn on_host(core: &mut Core, host: &str, block: &str, label: &str) {
    use crate::mirror::{Coverage, Session};
    let sid = format!("session:{host}-wh");
    crate::runtime::rex::remember(&sid, Some(host));
    crate::runtime::rex::remember(block, Some(host));
    let session = Session {
        runtime: crate::runtime::Kind::Rex,
        session_id: sid.clone(),
        label: crate::start::SESSION.into(),
        windows: vec![],
        host: Some(host.into()),
        coverage: Coverage::Complete,
    };
    core.mirror.sessions.insert(sid.clone(), session);
    let mut p = crate::mirror::Pane::new(&sid, block);
    p.label = label.into();
    p.host = Some(host.into());
    p.process = Some("claude".into());
    core.mirror.panes.insert(block.into(), p);
    reconcile(core, [block.to_string()]);
}

/// V1, api/basic.json: a basic attempt whose create's outcome was unknown
/// (A31u, which doesn't block the pen) goes Running when the tracker
/// adopts its pane by its label (A31a): its binding live with the pane,
/// and the one claim with the run's fields. Its close then ends it through
/// the tracker (A19t) with a `control_observed` receipt the hub's
/// `exec-control` key signs (N7, V9).
#[test]
fn a_basic_unknown_attempts_pane_is_adopted_by_its_label() {
    let mut core = at::core();
    let (acc, me) = basic_unknown_run(&mut core, "c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1", "rex:mini");
    assert_eq!(attempt(&core, me).phase, AttemptPhase::Unknown);
    assert!(cs::blocking_pen(core.store.conn(), &acc.docket).unwrap().is_empty(), "A31u doesn't block the pen");
    let rev = attempt(&core, me).revision;
    let n = core.store.states().unwrap().len();
    on_host(&mut core, "mini", "block:b7", &acc.docket);
    assert_eq!(core.store.states().unwrap().len(), n, "no docket of its own");
    let a = attempt(&core, me);
    assert_eq!((a.phase, a.prior_phase, a.revision), (AttemptPhase::Running, None, rev + 1));
    assert_eq!(cs::run(core.store.conn(), acc.run).unwrap().unwrap().status, RunStatus::Running);
    let b = cs::binding_of(core.store.conn(), me).unwrap().expect("its binding");
    assert_eq!((b.state, b.block.as_deref(), b.label.as_str(), b.instance.as_str(), b.correlation), (BindingState::Live, Some("block:b7"), acc.docket.as_str(), "rex:mini", None));
    let claims: Vec<Value> = data_of(&core, &acc.docket).into_iter().filter(|(k, _)| k == "claim").map(|(_, d)| d).collect();
    assert_eq!(claims.len(), 1, "one claim");
    let c = &claims[0];
    assert_eq!((c["source"].as_str(), c["agent"]["host"].as_str(), c["agent"]["pane"].as_str()), (Some("wheelhouse"), Some("rex:mini"), Some(acc.docket.as_str())));
    assert_eq!((c["run"].as_str(), c["attempt"].as_u64(), c["generation"].as_u64(), c["worker"].as_str()), (Some(acc.run.hex().as_str()), Some(1), Some(1), Some("mbp")));
    assert_eq!(c["binding"].as_str(), Some(b.binding_id.hex().as_str()));
    assert_eq!(docket_of(&core, "block:b7").as_deref(), Some(acc.docket.as_str()));
    assert!(data_of(&core, &acc.docket).iter().any(|(k, d)| k == "note" && d["start"] == "found"), "said, as M0 says it");

    // Its pane closes: the tracker ends it, with a control_observed receipt.
    core.mirror.set_host_link("mini", true, None);
    core.mirror.panes.remove("block:b7");
    core.mirror.gone.insert("block:b7".into());
    reconcile(&mut core, ["block:b7".to_string()]);
    pass(GRACE);
    tick(&mut core);
    assert_eq!(end_of(&core, me), (AttemptPhase::Ended, Some(Outcome::Exited), Some(ReasonCode::PaneClosed)));
    let digest = attempt(&core, me).receipt.expect("a control_observed receipt");
    let control = core.keys.iter().find(|k| k.name == crate::hub::CONTROL_KEY).map(|k| k.keyid()).unwrap();
    let env: Envelope = serde_json::from_slice(&core.store.blob(digest.hex()).unwrap().unwrap()).unwrap();
    assert_eq!(env.verify_as(RECEIPT_PAYLOAD_TYPE, |k| k == control).unwrap(), control);
    let r: Receipt = serde_json::from_slice(&env.payload_bytes().unwrap()).unwrap();
    assert_eq!(r.class, ReceiptClass::ControlObserved);
    assert!(!at::commands(&core).iter().any(|c| matches!(c.body, Command::Settle(_))), "no worker holds a basic attempt");
}

/// V1 with M0's own note of the unknown start beside the run (m0-integrate's
/// path): the same one claim, now the run's, and the note is settled by it.
/// A pane on another host, or by another name, isn't the run's.
#[test]
fn a_basic_unknown_start_with_m0s_note_is_adopted_once() {
    let mut core = at::core();
    let (acc, me) = basic_unknown_run(&mut core, "c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2", "rex:mini");
    let note = json!({ "start": "unknown", "pane": format!("wheelhouse/{}", acc.docket), "name": acc.docket, "host": "rex:mini", "runtime": "rex", "app": "claude-code", "cwd": "~/git/api", "prompt": "Fix the flaky retry test" });
    core.append(&acc.docket, "note", &Who::Hub, Some("Its outcome is unknown.".into()), note).unwrap();
    // Not its host, then not its name: not its pane.
    on_host(&mut core, "studio", "block:s1", &acc.docket);
    on_host(&mut core, "mini", "block:m1", "D-999");
    assert_eq!(attempt(&core, me).phase, AttemptPhase::Unknown);
    on_host(&mut core, "mini", "block:m2", &acc.docket);
    assert_eq!(attempt(&core, me).phase, AttemptPhase::Running);
    let claims: Vec<Value> = data_of(&core, &acc.docket).into_iter().filter(|(k, _)| k == "claim").map(|(_, d)| d).collect();
    assert_eq!(claims.len(), 1);
    assert_eq!((claims[0]["agent"]["block"].as_str(), claims[0]["run"].as_str()), (Some("block:m2"), Some(acc.run.hex().as_str())));
    assert!(unsettled(&core, &acc.docket).is_empty(), "its note is settled by the claim");
    let prompts = data_of(&core, &acc.docket).into_iter().filter(|(k, d)| k == "note" && d["via"] == "prompt").count();
    assert_eq!(prompts, 1, "its first prompt, once");
}

/// §7.2, B3: only a join run's binding is exempt from `binding_managed`.
/// A Review pane's attached run is Review's, tracked or not; a join run
/// the tracker lost track of still ends (`joined_elsewhere`) as its pane
/// joins elsewhere, so a pane never has two live bindings.
#[test]
fn only_a_join_runs_pane_moves_by_join() {
    use crate::execution::spec::RoleKind;
    let mut core = at::core();
    let review = core.open(&Who::Hub, "Review acme/api#5", json!({ "protocol": "review" })).unwrap();
    let d = core.open(&Who::Owner, "Elsewhere", json!({ "protocol": "none" })).unwrap();
    opened(&mut core, &review, "block:r5", "api-5", "review", role(RoleKind::Reviewer, "review:acme/api#5/r1/claude", "claude reviewer"), "claude reviewer").unwrap();
    shown(&mut core, "block:r5", "api-5");
    core.agents.by_block.remove("block:r5");
    let err = join(&mut core, "block:r5", &d, None).unwrap_err();
    assert!(err.downcast_ref::<agent_tx::Managed>().is_some(), "{err:#}");

    let d1 = core.open(&Who::Owner, "First", json!({ "protocol": "none" })).unwrap();
    shown(&mut core, "block:j5", "api");
    reconcile(&mut core, ["block:j5".to_string()]);
    join(&mut core, "block:j5", &d1, None).unwrap();
    let (_, old, _) = join_run(&core, "block:j5");
    core.agents.by_block.remove("block:j5");
    join(&mut core, "block:j5", &d, None).unwrap();
    assert_eq!(end_of(&core, old.attempt_ref()), (AttemptPhase::Ended, Some(Outcome::Exited), Some(ReasonCode::JoinedElsewhere)));
    let (run, a, _) = join_run(&core, "block:j5");
    assert_eq!((run.docket.as_str(), a.phase), (d.as_str(), AttemptPhase::Running));
}

/// N9, §6.4: a workspace's docket, and a local docket shared to one (its
/// alias), take M0's path: their entries go through the workspace, never
/// one `Core::commit`, and their panes get no run. The team e2e suite
/// joins a shared docket from a Rex pane through it (T17).
#[test]
fn a_shared_docket_and_its_alias_stay_on_the_legacy_path() {
    let mut core = at::core();
    let mut aliases = std::collections::BTreeMap::new();
    aliases.insert("D-1".to_string(), "ACME-1".to_string());
    core.team = Some(crate::team::member::Team {
        config: crate::team::member::Config { url: "http://127.0.0.1:9".into(), id: "ws".into(), name: "Acme".into(), prefix: "ACME".into(), handle: "you".into() },
        roster: Default::default(),
        people: Default::default(),
        aliases,
        halted: Default::default(),
        online: false,
        last_error: None,
        cursor: 0,
        wake: Default::default(),
        busy: Default::default(),
    });
    assert!(shared(&core, "ACME-1") && shared(&core, "D-1"));
    assert!(!shared(&core, "D-2"));
}

// ==== Round 2 regressions (spec/review-m1-d2-r1.md) ====

/// A run on `docket` all the way to Running on the embedded worker, its
/// pane `block`: as `at::running`, on a docket that's there already.
fn running_on(core: &mut Core, docket: &str, request: &str, block: &str) -> crate::execution::ids::AttemptRef {
    use crate::execution::wire::{Command, EventBody};
    let mut spec = at::spec_a();
    spec.target = crate::execution::spec::Target::Docket { docket: docket.into() };
    let acc = crate::control::accept::submit_in(core, &at::submission(spec, request)).unwrap();
    let a = at::offer(core, acc.run);
    let me = a.attempt_ref();
    at::send(core, me, &[EventBody::Reserved { offer: a.offer_id.unwrap(), workspace: None }, EventBody::Prepared { cwd: "/Users/you/git/api".into(), head: None, tree: None }]);
    let bind = at::last_bind(core, me);
    at::send(core, me, &[at::bound(&bind, block), EventBody::Registered { binding: bind.binding, block: block.into() }]);
    let act = at::commands(core)
        .into_iter()
        .find_map(|c| match c.body {
            Command::Activate(x) if x.attempt == me => Some(x),
            _ => None,
        })
        .unwrap();
    crate::control::admit::started_embedded(core, crate::control::admit::Exec { binding: bind.binding, activation: act.activation, generation: 1 }).unwrap().unwrap();
    me
}

/// This hub in the workspace ACME as `jordan`, its owner key the
/// workspace's creator's, with ACME-1 shared there (its `share` ordered).
fn in_workspace(core: &mut Core) {
    use crate::record::{Envelope, chain, hex};
    let owner = core.keys.get_or_create("owner").unwrap().0.clone();
    let log = crate::team::roster::tests::create(&owner);
    core.team = Some(crate::team::member::Team {
        config: crate::team::member::Config { url: "http://127.0.0.1:9".into(), id: log.roster.id.clone(), name: "Acme".into(), prefix: "ACME".into(), handle: "jordan".into() },
        roster: log.roster.clone(),
        people: Default::default(),
        aliases: Default::default(),
        halted: Default::default(),
        online: false,
        last_error: None,
        cursor: 0,
        wake: Default::default(),
        busy: Default::default(),
    });
    let e = crate::team::roster::tests::entry("ACME-1", "share", "jordan", json!({ "title": "Retry webhooks", "owners": ["jordan"], "protocol": "none", "status": "in_progress" }));
    let env = Envelope::sign(&e.to_bytes(), &owner).to_string_compact();
    let id = chain::entry_id(env.as_bytes());
    let s = crate::record::Stored {
        docket: "ACME-1".into(),
        node: String::new(),
        seq: 1,
        id: chain::id_string(&id),
        chain: hex::encode(&chain::next(&chain::GENESIS, &id)),
        envelope: env,
    };
    crate::team::member::admit(core, &s).unwrap();
}

/// What `team::member::share` does under the lock once the workspace gave
/// the shared docket `to`: each run on a pane here ends first, then the
/// `shared_as`, the alias, and each pane's move, as today.
fn as_share_does(core: &mut Core, local: &str, to: &str) {
    crate::control::dispatch::settle_for_share(core, local).unwrap();
    alias_now(core, local, to);
}

/// The alias itself, as the share makes it after its checks: each run on a
/// pane here ended, then the `shared_as`, the alias, and each pane's move.
fn alias_now(core: &mut Core, local: &str, to: &str) {
    end_runs_for_share(core, local, to);
    core.append(local, "set", &Who::Owner, None, json!({ "shared_as": to })).unwrap();
    core.team.as_mut().unwrap().aliases.insert(local.into(), to.into());
    let moving: Vec<String> = core.agents.by_block.iter().filter(|(_, t)| t.docket == local).map(|(b, _)| b.clone()).collect();
    for b in moving {
        join(core, &b, to, None).unwrap();
    }
}

/// T4 (the lead's option b): sharing a docket with a join run and a
/// dispatched run on it ends both first (`exited`, `left`), each `release`
/// saying `via: share`, on the local docket's own record. Its panes then
/// move to the shared docket as today, with no run, and a restart writes
/// nothing more.
#[test]
fn r2_t4_a_share_ends_each_run_on_its_panes_first() {
    let mut core = at::core();
    in_workspace(&mut core);
    let d = core.open(&Who::Owner, "Retry webhooks", json!({ "protocol": "none" })).unwrap();
    shown(&mut core, "block:t4a", "api");
    reconcile(&mut core, ["block:t4a".to_string()]);
    join(&mut core, "block:t4a", &d, None).unwrap();
    let (_, joined, _) = join_run(&core, "block:t4a");
    let dispatched = running_on(&mut core, &d, "f4f4f4f4f4f4f4f4f4f4f4f4f4f4f4f4", "block:t4b");
    shown(&mut core, "block:t4b", &d);
    as_share_does(&mut core, &d, "ACME-1");
    for a in [joined.attempt_ref(), dispatched] {
        assert_eq!(end_of(&core, a), (AttemptPhase::Ended, Some(Outcome::Exited), Some(ReasonCode::Left)), "{a}");
    }
    let rels: Vec<Value> = data_of(&core, &d).into_iter().filter(|(k, d)| k == "release" && d["via"] == "share").map(|(_, d)| d).collect();
    assert_eq!(rels.len(), 2, "{rels:?}");
    assert_eq!(rels[0]["reason"], "shared as ACME-1");
    for b in ["block:t4a", "block:t4b"] {
        assert_eq!(docket_of(&core, b).as_deref(), Some("ACME-1"), "{b} moved as today");
        assert!(binding_of(&core, b).is_none(), "{b}: no run");
    }
    assert!(cs::runs_on(core.store.conn(), "ACME-1").unwrap().is_empty());
    // A restart writes nothing more.
    let (n, states) = (core.store.entries(&d).unwrap().len(), core.store.states().unwrap().len());
    core.agents.by_block.clear();
    load(&mut core).unwrap();
    followed(&mut core);
    pass(GRACE);
    tick(&mut core);
    assert_eq!((core.store.entries(&d).unwrap().len(), core.store.states().unwrap().len()), (n, states));
}

fn kinds_after(core: &Core, docket: &str, n: usize) -> Vec<String> {
    data_of(core, docket)[n..].iter().map(|(k, _)| k.clone()).collect()
}

/// A pane shown gone, its grace over, and the tick: as Review's or Build's
/// close of it ends up.
fn let_go_of(core: &mut Core, block: &str) {
    followed(core);
    core.mirror.panes.remove(block);
    core.mirror.gone.insert(block.into());
    reconcile(core, [block.to_string()]);
    pass(GRACE);
    tick(core);
}

/// T1: Review's next round opens a reviewer's pane resuming the session
/// its round-1 pane had. That pane's run has no session of its own yet, so
/// the resume is its own (A29), never another's: one `claim`, as M0 wrote,
/// and the new run stays Running. Before, it ended at once: `release`,
/// `run ended (new_session)`, then the claim.
#[test]
fn r2_t1_a_reviewer_resuming_its_session_keeps_its_new_run() {
    use crate::execution::spec::RoleKind;
    let mut core = at::core();
    let d = core.open(&Who::Hub, "Review acme/api#7", json!({ "protocol": "review" })).unwrap();
    opened(&mut core, &d, "block:t1a", "api-7", "review", role(RoleKind::Reviewer, "review:acme/api#7/r1/claude", "claude reviewer"), "claude reviewer").unwrap();
    hook_at(&mut core, "SessionStart", "block:t1a", json!({ "session_id": "s-rev", "source": "startup" }));
    let_go_of(&mut core, "block:t1a");
    let r2 = opened(&mut core, &d, "block:t1b", "api-7", "review", role(RoleKind::Reviewer, "review:acme/api#7/r2/claude", "claude reviewer"), "claude reviewer").unwrap();
    let n = core.store.entries(&d).unwrap().len();
    hook_at(&mut core, "SessionStart", "block:t1b", json!({ "session_id": "s-rev", "source": "resume" }));
    assert_eq!(kinds_after(&core, &d, n), ["claim"], "one claim, as M0");
    assert_eq!(attempt(&core, r2.attempt).phase, AttemptPhase::Running);
    assert_eq!(docket_of(&core, "block:t1b").as_deref(), Some(d.as_str()));
}

/// T1: Build's address round reopens its builder with `--resume`: the
/// label's close lets the old pane go, and the new run keeps its role and
/// stays Running through its first `SessionStart`.
#[test]
fn r2_t1_a_builder_reopened_to_resume_keeps_its_run() {
    use crate::execution::spec::RoleKind;
    let mut core = at::core();
    let d = core.open(&Who::Hub, "Build ENG-21", json!({ "protocol": "none" })).unwrap();
    let inst = format!("build:{d}/builder");
    opened(&mut core, &d, "block:t1c", "D-1-builder", "build", role(RoleKind::Builder, &inst, "Build builder"), "Build builder").unwrap();
    hook_at(&mut core, "SessionStart", "block:t1c", json!({ "session_id": "s-build", "source": "startup" }));
    let_go_of(&mut core, "block:t1c");
    let new = opened(&mut core, &d, "block:t1d", "D-1-builder", "build", role(RoleKind::Builder, &inst, "Build builder"), "Build builder").unwrap();
    let n = core.store.entries(&d).unwrap().len();
    hook_at(&mut core, "SessionStart", "block:t1d", json!({ "session_id": "s-build", "source": "resume" }));
    // (This docket has no Build task, so the old pane's release closed it,
    // and M0's resume opens it again with a `set`.)
    let after = kinds_after(&core, &d, n);
    assert_eq!(after.iter().filter(|k| *k == "claim").count(), 1, "{after:?}");
    assert!(!after.iter().any(|k| k == "release" || k == "observed"), "no end: {after:?}");
    assert_eq!(attempt(&core, new.attempt).phase, AttemptPhase::Running);
    assert_eq!(cs::run_holding(core.store.conn(), &inst).unwrap().map(|r| r.run_id), Some(new.run.run_id), "its role kept");
}

/// T1: a launch that knows the session it resumes records it as the
/// binding's own (`Opened.agent_session`), and the agent's `SessionStart`
/// for it keeps the run (A29); another session then ends it.
#[test]
fn r2_t1_a_resumed_launch_records_its_session_on_the_binding() {
    use crate::execution::spec::RoleKind;
    let mut core = at::core();
    let d = core.open(&Who::Hub, "Build ENG-22", json!({ "protocol": "none" })).unwrap();
    let inst = format!("build:{d}/builder");
    let x = opened_resuming(&mut core, &d, "block:t1e", "D-1-builder", "build", role(RoleKind::Builder, &inst, "Build builder"), "Build builder", Some("s-9")).unwrap();
    let b = cs::binding(core.store.conn(), x.binding).unwrap().unwrap();
    assert_eq!(b.agent_session.as_deref(), Some("s-9"));
    hook_at(&mut core, "SessionStart", "block:t1e", json!({ "session_id": "s-9", "source": "resume" }));
    assert_eq!(attempt(&core, x.attempt).phase, AttemptPhase::Running);
}

/// T2: a quarantined attempt's pane that closed is released once (plainly:
/// no row ends it). After that, a restart doesn't track it again: no second
/// `release`, and no `set done` over the owner's later status.
#[test]
fn r2_t2_a_quarantined_runs_gone_pane_isnt_released_at_each_start() {
    let mut core = at::core();
    let (acc, me, _) = at::running(&mut core, "f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2", "block:t2");
    shown(&mut core, "block:t2", &acc.docket);
    reconcile(&mut core, ["block:t2".to_string()]);
    core.commit(&[Who::Hub], |tx, s| {
        use crate::execution::transition::{self as tr, Actor, Event, Evidence};
        let (run, a) = (cs::run(tx.conn(), me.run)?.unwrap(), cs::attempt(tx.conn(), me)?.unwrap());
        let step = tr::step(&a.attempt(), &Event::Reconcile(Evidence::Doubt), Actor::Observer).unwrap();
        crate::control::admit::apply(tx, s, &run, &a, step, crate::control::admit::Effects { reason: Some(ReasonCode::CoverageFailed), ..Default::default() })
    })
    .unwrap();
    let a = attempt(&core, me);
    let due = crate::control::liveness::Due { attempt: me, kind: a.kind, phase: a.phase, revision: a.revision, act: crate::control::liveness::Act::Quarantine };
    assert!(crate::control::liveness::quarantine(&mut core, &due).unwrap());
    let_go_of(&mut core, "block:t2");
    assert_eq!(attempt(&core, me).phase, AttemptPhase::Quarantined);
    core.append(&acc.docket, "set", &Who::Owner, None, json!({ "status": "in_progress" })).unwrap();
    let n = core.store.entries(&acc.docket).unwrap().len();
    // A restart.
    core.agents.by_block.clear();
    core.mirror = crate::mirror::Mirror::default();
    load(&mut core).unwrap();
    assert!(docket_of(&core, "block:t2").is_none(), "not tracked again");
    let_go_of(&mut core, "block:t2");
    assert_eq!(core.store.entries(&acc.docket).unwrap().len(), n, "nothing written");
    assert_eq!(core.store.state(&acc.docket).unwrap().unwrap().status, "in_progress");
}

/// T3: a join run's pane on a Rex host, after a restart, waits for that
/// host's own read: this Mac's Rex read in full never shows it gone. Its
/// host's read then does, and its release ends the run.
#[test]
fn r2_t3_a_join_runs_pane_on_a_rex_host_waits_for_its_hosts_read() {
    let mut core = at::core();
    let d = core.open(&Who::Owner, "On the mini", json!({ "protocol": "none" })).unwrap();
    on_host(&mut core, "t3mini", "block:t3", "api");
    join(&mut core, "block:t3", &d, None).unwrap();
    let (_, a, b) = join_run(&core, "block:t3");
    assert_eq!(b.instance, "rex:t3mini");
    // A restart: memory and the mirror gone, and which host the pane is on.
    core.agents.by_block.clear();
    core.mirror = crate::mirror::Mirror::default();
    crate::runtime::rex::remember("block:t3", None);
    load(&mut core).unwrap();
    assert_eq!(docket_of(&core, "block:t3").as_deref(), Some(d.as_str()));
    followed(&mut core);
    for _ in 0..3 {
        reconcile(&mut core, ["block:t3".to_string()]);
        pass(GRACE);
        tick(&mut core);
    }
    assert_eq!(attempt(&core, a.attempt_ref()).phase, AttemptPhase::Running, "this Mac's Rex isn't its host's");
    assert_eq!(docket_of(&core, "block:t3").as_deref(), Some(d.as_str()));
    // The host's own follower shows it closed.
    core.mirror.set_host_link("t3mini", true, None);
    core.mirror.gone.insert("block:t3".into());
    reconcile(&mut core, ["block:t3".to_string()]);
    pass(GRACE);
    tick(&mut core);
    assert_eq!(end_of(&core, a.attempt_ref()), (AttemptPhase::Ended, Some(Outcome::Exited), Some(ReasonCode::PaneClosed)));
}

/// T6: a new session's claim never overtakes what waits for its docket:
/// the attempt's end, queued behind an entry already waiting, goes on the
/// record with it, in order, and then the claim.
#[test]
fn r2_t6_a_new_sessions_claim_never_overtakes_what_waits() {
    use crate::control::record_outbox::{self as ro, RunEntry};
    let mut core = at::core();
    let d = core.open(&Who::Owner, "Fix the retry test", json!({ "protocol": "none" })).unwrap();
    shown(&mut core, "block:t6a", "api");
    reconcile(&mut core, ["block:t6a".to_string()]);
    hook_at(&mut core, "SessionStart", "block:t6a", json!({ "session_id": "s-1", "source": "startup" }));
    join(&mut core, "block:t6a", &d, None).unwrap();
    let (_, a, _) = join_run(&core, "block:t6a");
    let other = crate::execution::ids::RunId(cs::new_id());
    let waiting = RunEntry {
        docket: &d,
        kind: "release",
        body: None,
        data: json!({ "reason": "pane closed", "block": "block:t6z", "run": other.hex(), "attempt": 1 }),
        blobs: Vec::new(),
        run: other,
        n: Some(1),
    };
    ro::queue(core.store.conn(), &waiting, "2026-12-12T21:40:05.010Z").unwrap();
    let n = core.store.entries(&d).unwrap().len();
    hook_at(&mut core, "SessionStart", "block:t6a", json!({ "session_id": "s-2", "source": "clear" }));
    assert_eq!(end_of(&core, a.attempt_ref()).2, Some(ReasonCode::NewSession));
    let tail: Vec<(String, Value)> = data_of(&core, &d)[n..].to_vec();
    assert_eq!(tail.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["release", "release", "observed", "claim"]);
    assert_eq!(tail[0].1["block"], "block:t6z", "what waited, first");
    assert!(ro::queued(core.store.conn(), &d).unwrap().is_empty());
}

/// T6: a new session while the docket's pen is away still ends the
/// attempt (A19t, its entries waiting for the pen, V2); the claim is
/// refused, as M0's is. Before, the refused claim undid the end too.
#[test]
fn r2_t6_a_new_session_while_the_pen_is_away_still_ends_the_attempt() {
    let dir = std::env::temp_dir().join(format!("wh-test-t6-pen-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _keep = crate::hub::TestDir(dir.clone());
    let (mut core, _) = crate::hub::fleet_tests::mbp_with_studio(&dir);
    at::enroll(&mut core);
    let d = core.open(&Who::Owner, "Lent", json!({ "protocol": "none" })).unwrap();
    shown(&mut core, "block:t6b", "api");
    reconcile(&mut core, ["block:t6b".to_string()]);
    hook_at(&mut core, "SessionStart", "block:t6b", json!({ "session_id": "s-1", "source": "startup" }));
    join(&mut core, "block:t6b", &d, None).unwrap();
    let (_, a, _) = join_run(&core, "block:t6b");
    crate::hub::fleet_tests::pen_to_studio(&mut core, &d);
    let n = core.store.entries(&d).unwrap().len();
    assert!(hook(&mut core, "SessionStart", "claude-code", "block:t6b", &json!({ "session_id": "s-2", "source": "clear" })).is_err(), "the claim is refused, as M0's");
    assert_eq!(end_of(&core, a.attempt_ref()), (AttemptPhase::Ended, Some(Outcome::Exited), Some(ReasonCode::NewSession)));
    assert_eq!(core.store.entries(&d).unwrap().len(), n, "nothing on a record this Mac doesn't write");
    let q = crate::control::record_outbox::queued(core.store.conn(), &d).unwrap();
    assert_eq!(q.iter().map(|x| x.kind.as_str()).collect::<Vec<_>>(), ["release", "observed"]);
}

/// T7: a control row that doesn't read never keeps the hub from starting:
/// `load` says it, skips it, and tracks every other run's pane.
#[test]
fn r2_t7_a_bad_binding_row_never_keeps_the_hub_from_starting() {
    let mut core = at::core();
    let d = core.open(&Who::Owner, "Two panes", json!({ "protocol": "none" })).unwrap();
    for b in ["block:t7a", "block:t7b"] {
        shown(&mut core, b, "api");
        reconcile(&mut core, [b.to_string()]);
        join(&mut core, b, &d, None).unwrap();
    }
    core.store.conn().execute("UPDATE exec_bindings SET state = 'bogus' WHERE block = 'block:t7a'", []).unwrap();
    core.agents.by_block.clear();
    load(&mut core).unwrap();
    assert_eq!(docket_of(&core, "block:t7b").as_deref(), Some(d.as_str()), "the other run's pane is tracked");
}

/// M1-D1's seam (message #13): before its own commit ends a pane's attempt
/// (a cancel with `keep_pane`), the pane's pending turn goes on the record
/// first, as before any release here.
#[test]
fn before_release_writes_the_panes_pending_turn_first() {
    let mut core = at::core();
    let (acc, _, _) = at::running(&mut core, "f8f8f8f8f8f8f8f8f8f8f8f8f8f8f8f8", "block:br");
    shown(&mut core, "block:br", &acc.docket);
    hook_at(&mut core, "SessionStart", "block:br", json!({ "session_id": "s-1", "source": "startup" }));
    hook_at(&mut core, "Stop", "block:br", json!({ "session_id": "s-1", "last_assistant_message": "Done: the retry test passes." }));
    let n = core.store.entries(&acc.docket).unwrap().len();
    before_release(&mut core, "block:br").unwrap();
    assert_eq!(kinds_after(&core, &acc.docket, n), ["turn"]);
    before_release(&mut core, "block:br").unwrap();
    assert_eq!(core.store.entries(&acc.docket).unwrap().len(), n + 1, "once");
}

// ==== Review m1-d1 r2: V11 ====

/// R2-1 (V11a, A20u; the reviewer's probe): a basic run whose create's
/// outcome was unknown (A31u) is canceled. It keeps its phase, Unknown with
/// `desired = cancel`, and when its pane turns up, A31a adopts it on its own
/// docket (the control plane then closes it, V10). Before V11 the cancel
/// took it to Stopping, its pane got M0's plain claim, and nothing ended it.
#[test]
fn r3_v11a_a_canceled_basic_unknown_attempts_pane_is_adopted_when_it_turns_up() {
    use crate::control::dispatch::{Cancel, Pane, Submitter, cancel_locked};
    let mut core = at::core();
    let (acc, me) = basic_unknown_run(&mut core, "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd", "rex:mini");
    cancel_locked(&mut core, &Submitter::Owner, acc.run, Cancel::plain(Pane::Close, None)).unwrap();
    assert_eq!(attempt(&core, me).phase, AttemptPhase::Unknown, "A20u keeps it Unknown");
    assert_eq!(cs::run(core.store.conn(), acc.run).unwrap().unwrap().desired, crate::execution::state::Desired::Cancel);
    on_host(&mut core, "mini", "block:bu1", &acc.docket);
    assert_eq!(attempt(&core, me).phase, AttemptPhase::Running, "A31a adopted its pane");
    assert_eq!(core.agents.by_block.get("block:bu1").map(|t| t.docket.as_str()), Some(acc.docket.as_str()), "on its own docket");
}

/// V11e (review m1-d1 r2, reviewer A's probe 3): a canceled basic run
/// whose create's outcome is unknown (here A20u; a forced give's cancel
/// during the create leaves A31us, the same), its docket's pen away. Its
/// pane turns up: adopted (A31a) whatever the pen, so it's closed, its
/// claim queued for the pen (V2). Before, it wasn't adopted, and nothing
/// closed it.
#[test]
fn r3_v11e_a_canceled_runs_pane_is_adopted_to_close_it_with_its_pen_away() {
    use crate::control::dispatch::{Cancel, Pane, Submitter, cancel_locked};
    let dir = std::env::temp_dir().join(format!("wh-test-v11e-pen-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _keep = crate::hub::TestDir(dir.clone());
    let (mut core, _) = crate::hub::fleet_tests::mbp_with_studio(&dir);
    at::enroll(&mut core);
    let (acc, me) = basic_unknown_run(&mut core, "efefefefefefefefefefefefefefefef", "rex:mini");
    cancel_locked(&mut core, &Submitter::Owner, acc.run, Cancel::plain(Pane::Close, None)).unwrap();
    crate::hub::fleet_tests::pen_to_studio(&mut core, &acc.docket);
    on_host(&mut core, "mini", "block:pe1", &acc.docket);
    assert_eq!(attempt(&core, me).phase, AttemptPhase::Running, "A31a, to close it");
    assert_eq!(core.agents.by_block.get("block:pe1").map(|t| t.docket.as_str()), Some(acc.docket.as_str()), "followed, so its close ends it");
    let q = crate::control::record_outbox::queued(core.store.conn(), &acc.docket).unwrap();
    assert!(q.iter().any(|x| x.kind == "claim"), "its claim waits for the pen: {:?}", q.iter().map(|x| &x.kind).collect::<Vec<_>>());
}

/// V11d's backstop (review m1-d1 r2 R2-2, reviewer B's probe): a run on a
/// docket canceled as it's shared, whose worker's `Stopped` comes after the
/// alias. The admitted transition commits all the same (A21: ended), and
/// its entries are dropped, said in its `exec_events` row. Before, the
/// event was refused and the attempt stayed Stopping, holding its slot.
#[test]
fn r3_v11d_a_transition_after_the_alias_commits_and_drops_its_entries() {
    use crate::execution::wire::EventBody;
    let mut core = at::core();
    in_workspace(&mut core);
    let (acc, me, _, _) = at::registered(&mut core, "abababababababababababababababab", "block:sh1");
    let d = acc.docket.clone();
    // Forced: canceled, then made an alias with no wait (V13d's own rule
    // never leaves a live run there; this is its backstop).
    crate::control::dispatch::cancel_locked(
        &mut core,
        &crate::control::dispatch::Submitter::Owner,
        acc.run,
        crate::control::dispatch::Cancel::plain(crate::control::dispatch::Pane::Close, None),
    )
    .unwrap();
    alias_now(&mut core, &d, "ACME-1");
    assert_eq!(attempt(&core, me).phase, AttemptPhase::Stopping, "canceled before the share");
    let stopped = EventBody::Stopped { never_started: true, process_gone: false, workspace: crate::execution::wire::WorkspaceDisposition::Released };
    let stream = format!("attempt:{}.{}", me.run.hex(), me.n);
    let committed: i64 = core.store.conn().query_row("SELECT COALESCE(MAX(committed), 0) FROM exec_cursors WHERE stream = ?1", [&stream], |r| r.get(0)).unwrap_or(0);
    crate::control::admit::batch(&mut core, &at::principal(), &[at::event(me, committed as u64 + 1, &stopped)]).unwrap();
    assert_eq!(attempt(&core, me).phase, AttemptPhase::Ended, "it ends once the alias is made");
    let (disposition, entry): (String, Option<String>) =
        core.store.conn().query_row("SELECT disposition, entry FROM exec_events WHERE stream = ?1 ORDER BY rowid DESC LIMIT 1", [&stream], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(disposition, "admitted");
    assert!(entry.as_deref().is_some_and(|e| e.starts_with("dropped: ") && e.contains("was shared after it")), "{entry:?}");
}

// ==== Review m1-d1 r3a (round 4) ====

/// M2-E's line 2: a running embedded attempt whose pane the tracker follows,
/// shown by a complete read, is seen `current` (§3.4), not `unknown:
/// unreconciled`; once nothing has refreshed that within the stale window,
/// it's unknown again.
#[test]
fn r4_a_followed_running_attempt_is_seen_current() {
    let mut core = at::core();
    let (acc, me, _) = at::running(&mut core, "f4f4f4f4f4f4f4f4f4f4f4f4f4f4f4f5", "block:ob1");
    shown(&mut core, "block:ob1", &acc.docket);
    followed(&mut core);
    tick(&mut core);
    let c = core.store.conn();
    let r = cs::run(c, acc.run).unwrap().unwrap();
    let st = cs::attempt_state(c, &r, &cs::attempt(c, me).unwrap().unwrap()).unwrap();
    assert!(matches!(st.observation, crate::execution::state::Observation::Current { age_ms } if age_ms < 30_000), "{:?}", st.observation);
    // Read past the stale window with nothing since: unknown again.
    c.execute("UPDATE exec_attempts SET obs_at = ?3 WHERE run_id = ?1 AND n = ?2", rusqlite::params![me.run.hex(), me.n, crate::time::ms_ago(31)]).unwrap();
    let st = cs::attempt_state(c, &r, &cs::attempt(c, me).unwrap().unwrap()).unwrap();
    assert!(matches!(st.observation, crate::execution::state::Observation::Unknown { .. }), "{:?}", st.observation);
}

/// V12 (the lead's; M2-E's scratch case): a docket with a running run and
/// a quarantined one. The running one is canceled, and its pane goes: the
/// tracker ends it, but the docket isn't closed (`done`), as the other run
/// on it isn't Ended. The next start on it is accepted.
#[test]
fn r4_v12_a_docket_with_a_live_run_isnt_closed_when_another_ends() {
    use crate::control::dispatch::{Cancel, Origin, Pane, PolicyInput, Submitter, cancel_locked, submit_in};
    use crate::execution::wire::EventBody;
    signing();
    let mut core = at::core();
    let (acc, me, _) = at::running(&mut core, "f5f5f5f5f5f5f5f5f5f5f5f5f5f5f5f5", "block:v12");
    let d = acc.docket.clone();
    // A second run on it, stalled and quarantined.
    let mut spec = at::spec_a();
    spec.target = crate::execution::spec::Target::Docket { docket: d.clone() };
    let two = crate::control::accept::submit_in(&mut core, &at::submission(spec.clone(), "f6f6f6f6f6f6f6f6f6f6f6f6f6f6f6f6")).unwrap();
    let a = at::offer(&mut core, two.run);
    at::send(
        &mut core,
        a.attempt_ref(),
        &[EventBody::Reserved { offer: a.offer_id.unwrap(), workspace: None }, EventBody::Prepared { cwd: "/Users/you/git/api".into(), head: None, tree: None }],
    );
    crate::control::api::tests::to_phase(
        &mut core,
        a.attempt_ref(),
        crate::execution::transition::Event::Stalled,
        crate::execution::transition::Actor::Control,
        ReasonCode::Stalled,
    );
    assert_eq!(attempt(&core, a.attempt_ref()).phase, AttemptPhase::Quarantined);
    // The running one canceled; its pane goes, and the tracker ends it.
    cancel_locked(&mut core, &Submitter::Owner, acc.run, Cancel::plain(Pane::Close, None)).unwrap();
    gone_for_good(&mut core, "block:v12");
    assert_eq!(attempt(&core, me).phase, AttemptPhase::Ended);
    assert_ne!(core.store.state(&d).unwrap().unwrap().status, "done", "not closed while a run on it is live");
    let next = submit_in(&mut core, &Submitter::Owner, crate::execution::ids::RequestId(cs::new_id()), spec, None, Origin::Start, PolicyInput::start(), &Default::default());
    assert!(next.is_ok(), "a start on it is accepted: {:?}", next.err().map(|e| e.message));
}

// ==== PROBES (review m1-d1 r3) ====

/// PROBE r3-S1: the owner cancels a basic run whose create's outcome is
/// unknown (A20u: Unknown, desired = cancel), the natural move after the
/// route's 502, then shares its docket. `clear_for_share` cancels nothing
/// new (`desired` is cancel already), so it returns at once: no wait, no
/// mark-lost. The docket becomes an alias with the run live on it. Its pane
/// then turns up and closes. Does the run end, or can the owner end it?
#[test]
fn probe_r3_a_share_after_the_owners_cancel_skips_v11d_and_the_run_never_ends() {
    use crate::control::dispatch::{Cancel, Pane, Submitter, cancel_locked, clear_for_share};
    use crate::execution::transition::{self as tr, Actor, Event};
    let mut core = at::core();
    in_workspace(&mut core);
    let (acc, me) = basic_unknown_run(&mut core, "f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1", "rex:mini");
    cancel_locked(&mut core, &Submitter::Owner, acc.run, Cancel::plain(Pane::Close, None)).unwrap();
    assert_eq!(attempt(&core, me).phase, AttemptPhase::Unknown, "A20u");
    let d = acc.docket.clone();
    let shared = crate::hub::Shared::new(core);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let t0 = std::time::Instant::now();
    rt.block_on(clear_for_share(&shared, &d, std::time::Duration::from_secs(5))).unwrap();
    drop(rt);
    let mut core = shared.lock();
    let a = attempt(&core, me);
    eprintln!("PROBE r3-S1: clear_for_share returned Ok in {:?}; the attempt is {:?}, held {}", t0.elapsed(), a.phase, a.held);
    as_share_does(&mut core, &d, "ACME-1");
    eprintln!("PROBE r3-S1: shared; the attempt is {:?}", attempt(&core, me).phase);
    // Its pane turns up: adopted to close it (V11e: whatever the pen).
    on_host(&mut core, "mini", "block:s1x", &d);
    eprintln!("PROBE r3-S1: its pane turned up; the attempt is {:?}, tracked on {:?}", attempt(&core, me).phase, core.agents.by_block.get("block:s1x").map(|t| t.docket.clone()));
    // Its close (no runtime here: done by hand), then the tracker's grace.
    gone_for_good(&mut core, "block:s1x");
    let a = attempt(&core, me);
    let r = cs::run(core.store.conn(), acc.run).unwrap().unwrap();
    eprintln!(
        "PROBE r3-S1: its pane closed; the attempt is {:?}, the run {:?} desired {:?}, tracked {}",
        a.phase,
        r.status,
        r.desired,
        core.agents.by_block.contains_key("block:s1x")
    );
    let again = cancel_locked(&mut core, &Submitter::Owner, acc.run, Cancel::plain(Pane::Close, None)).map(|s| s.status);
    eprintln!(
        "PROBE r3-S1: the owner's cancel: {again:?}; mark_lost: {:?}; resolve: {:?}; supersede: {:?}",
        tr::step(&a.attempt(), &Event::MarkLost, Actor::Owner).map(|s| s.edge),
        tr::step(&a.attempt(), &Event::Resolve, Actor::Owner).map(|s| s.edge),
        tr::step(&a.attempt(), &Event::Supersede, Actor::Owner).map(|s| s.edge)
    );
    assert_eq!(attempt(&core, me).phase, AttemptPhase::Ended, "PROBE r3-S1: the run never ends, and no owner command applies");
}

/// PROBE r3-S2: V11b's A33 from Stopping, then what its attention item
/// says to do: close its pane, then resolve it or mark it lost. A basic
/// run Running on its pane, canceled with close_pane (Stopping; its close
/// fails), quarantined by the sweep. The pane then closes: the tracker's
/// release is refused for the attempt (no A19t from Quarantined) and goes
/// on the record plain. Then mark-lost (A28). How many `release` entries
/// for the pane?
#[test]
fn probe_r3_a_stopping_attempt_quarantined_then_resolved_has_one_release() {
    use crate::control::dispatch::{Cancel, Pane, Submitter, cancel_locked};
    use crate::execution::transition::{self as tr, Actor, Event};
    let mut core = at::core();
    let (acc, me) = basic_unknown_run(&mut core, "f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2", "rex:mini");
    on_host(&mut core, "mini", "block:s2x", &acc.docket);
    assert_eq!(attempt(&core, me).phase, AttemptPhase::Running, "A31a");
    cancel_locked(&mut core, &Submitter::Owner, acc.run, Cancel::plain(Pane::Close, None)).unwrap();
    let a = attempt(&core, me);
    assert_eq!(a.phase, AttemptPhase::Stopping);
    let d = crate::control::liveness::Due {
        attempt: me,
        kind: AttemptKind::Basic,
        phase: AttemptPhase::Stopping,
        revision: a.revision,
        act: crate::control::liveness::Act::Quarantine,
    };
    assert!(crate::control::liveness::quarantine(&mut core, &d).unwrap(), "A33 from Stopping");
    // The owner closes the pane, as the attention item says.
    gone_for_good(&mut core, "block:s2x");
    // Then marks it lost, as api::mark_lost does.
    core.commit(&[Who::Hub, Who::Owner], |tx, s| {
        let (r, a) = (cs::run(tx.conn(), acc.run)?.unwrap(), cs::attempt(tx.conn(), me)?.unwrap());
        let step = tr::step(&a.attempt(), &Event::MarkLost, Actor::Owner).unwrap();
        let fx = crate::control::admit::Effects {
            end: Some(crate::control::admit::End::new(Outcome::Lost, ReasonCode::Lost)),
            by: Some(s.owner().to_string()),
            hold: true,
            release: Some(json!({ "reason": "marked lost", "block": "block:s2x" })),
            ..Default::default()
        };
        crate::control::admit::apply(tx, s, &r, &a, step, fx)
    })
    .unwrap();
    let releases: Vec<Value> = data_of(&core, &acc.docket).into_iter().filter(|(k, d)| k == "release" && d["block"] == "block:s2x").map(|(_, d)| d).collect();
    let ends = data_of(&core, &acc.docket).into_iter().filter(|(k, d)| k == "observed" && d["event"] == "ended").count();
    eprintln!("PROBE r3-S2: {} release entries for block:s2x: {releases:?}; {ends} run ended", releases.len());
    assert_eq!(releases.len(), 1, "PROBE r3-S2: the pane's release is on the record twice");
}

/// V13c (review m1-d1 r3): two panes carrying a canceled Unknown basic
/// run's name: the adoption by name finds doubt and takes neither.
#[test]
fn r5_v13c_two_panes_by_one_name_move_nothing() {
    use crate::control::dispatch::{Cancel, Pane, Submitter, cancel_locked};
    use crate::mirror::{Coverage, Session};
    let mut core = at::core();
    let (acc, me) = basic_unknown_run(&mut core, "f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7", "rex:mini");
    cancel_locked(&mut core, &Submitter::Owner, acc.run, Cancel::plain(Pane::Close, None)).unwrap();
    let sid = "session:mini-wh";
    crate::runtime::rex::remember(sid, Some("mini"));
    core.mirror.sessions.insert(
        sid.into(),
        Session {
            runtime: crate::runtime::Kind::Rex,
            session_id: sid.into(),
            label: crate::start::SESSION.into(),
            windows: vec![],
            host: Some("mini".into()),
            coverage: Coverage::Complete,
        },
    );
    for b in ["block:tw1", "block:tw2"] {
        crate::runtime::rex::remember(b, Some("mini"));
        let mut p = crate::mirror::Pane::new(sid, b);
        p.label = acc.docket.clone();
        p.host = Some("mini".into());
        p.process = Some("claude".into());
        core.mirror.panes.insert(b.into(), p);
    }
    reconcile(&mut core, ["block:tw1".to_string(), "block:tw2".to_string()]);
    assert_eq!(attempt(&core, me).phase, AttemptPhase::Unknown, "neither adopted");
    assert!(!core.agents.by_block.get("block:tw1").is_some_and(|t| t.docket == acc.docket) && !core.agents.by_block.get("block:tw2").is_some_and(|t| t.docket == acc.docket));
}

/// A run placed on `docket` (A1: offered) that no worker takes: canceled,
/// it stays Stopping, a run a share's wait can't see end.
fn placed_on(core: &mut Core, docket: &str, request: &str) -> crate::execution::ids::RunId {
    let mut spec = at::spec_a();
    spec.target = crate::execution::spec::Target::Docket { docket: docket.into() };
    let acc = crate::control::accept::submit_in(core, &at::submission(spec, request)).unwrap();
    crate::control::dispatch::place(core, acc.run).unwrap();
    acc.run
}

/// V13d: a share refused because a run won't end within its wait marks
/// nothing lost, though a canceled basic Unknown run is on the docket too;
/// the cancels stand, and the refusal says so. The settle in the alias's
/// hold refuses the same way.
#[tokio::test]
async fn r5_v13d_a_refused_share_marks_nothing_lost() {
    use crate::control::dispatch::{clear_for_share, settle_for_share};
    let mut core = at::core();
    let (acc, me) = basic_unknown_run(&mut core, "f8f8f8f8f8f8f8f8f8f8f8f8f8f8f8f8", "rex:mini");
    let d = acc.docket.clone();
    let other = placed_on(&mut core, &d, "f9f9f9f9f9f9f9f9f9f9f9f9f9f9f9f9");
    let shared = crate::hub::Shared::new(core);
    let e = clear_for_share(&shared, &d, std::time::Duration::from_millis(300)).await.unwrap_err();
    assert!(e.contains("Their cancels stand, and nothing was marked lost"), "{e}");
    let mut core = shared.lock();
    assert_eq!(cs::run(core.store.conn(), other).unwrap().unwrap().desired, crate::execution::state::Desired::Cancel, "its cancel stands");
    assert_eq!(attempt(&core, me).phase, AttemptPhase::Unknown, "not marked lost");
    assert!(settle_for_share(&mut core, &d).is_err());
    assert_eq!(attempt(&core, me).phase, AttemptPhase::Unknown, "not marked lost in the hold either");
}

/// V13d: a second share after a refusal judges what's live: the run the
/// first one canceled ended since, so this one goes, and marks the basic
/// Unknown one lost in the alias's hold.
#[tokio::test]
async fn r5_v13d_a_second_share_after_a_refusal_goes() {
    use crate::control::dispatch::{clear_for_share, settle_for_share};
    let mut core = at::core();
    let (acc, me) = basic_unknown_run(&mut core, "fafafafafafafafafafafafafafafafa", "rex:mini");
    let d = acc.docket.clone();
    let other = placed_on(&mut core, &d, "fbfbfbfbfbfbfbfbfbfbfbfbfbfbfbfb");
    let shared = crate::hub::Shared::new(core);
    assert!(clear_for_share(&shared, &d, std::time::Duration::from_millis(300)).await.is_err());
    // Meanwhile the run the first share canceled ends (its worker's Stopped: here, R2 by hand).
    {
        let mut core = shared.lock();
        let a = cs::attempt(core.store.conn(), crate::execution::ids::AttemptRef { run: other, n: 1 }).unwrap().unwrap();
        core.commit(&[Who::Hub], |tx, s| {
            let r = cs::run(tx.conn(), other)?.unwrap();
            let step = crate::execution::transition::step(
                &a.attempt(),
                &crate::execution::transition::Event::Stopped { never_started: true, process_gone: false },
                crate::execution::transition::Actor::Worker,
            )
            .unwrap();
            crate::control::admit::apply(
                tx,
                s,
                &r,
                &a,
                step,
                crate::control::admit::Effects { end: Some(crate::control::admit::End::new(Outcome::Canceled, ReasonCode::CanceledByOwner)), ..Default::default() },
            )
        })
        .unwrap();
    }
    clear_for_share(&shared, &d, std::time::Duration::from_millis(300)).await.unwrap();
    let mut core = shared.lock();
    settle_for_share(&mut core, &d).unwrap();
    let a = attempt(&core, me);
    assert_eq!((a.phase, a.outcome), (AttemptPhase::Ended, Some(Outcome::Lost)));
}

/// V13d: a pen move during the share's wait refuses it at the next look,
/// before the share would make anything on the workspace.
#[tokio::test]
async fn r5_v13d_a_pen_move_during_the_wait_refuses_the_share() {
    let dir = std::env::temp_dir().join(format!("wh-test-v13d-pen-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _keep = crate::hub::TestDir(dir.clone());
    let (mut core, _) = crate::hub::fleet_tests::mbp_with_studio(&dir);
    at::enroll(&mut core);
    let d = core.open(&Who::Owner, "Shared soon", json!({ "protocol": "none" })).unwrap();
    placed_on(&mut core, &d, "fcfcfcfcfcfcfcfcfcfcfcfcfcfcfcfc");
    let shared = crate::hub::Shared::new(core);
    let mover = {
        let (shared, d) = (shared.clone(), d.clone());
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            crate::hub::fleet_tests::pen_to_studio(&mut shared.lock(), &d);
        })
    };
    let t = std::time::Instant::now();
    let e = crate::control::dispatch::clear_for_share(&shared, &d, std::time::Duration::from_secs(10)).await.unwrap_err();
    mover.await.unwrap();
    assert!(e.contains("its pen went to studio meanwhile"), "{e}");
    assert!(t.elapsed() < std::time::Duration::from_secs(5), "refused at the next look, not after the wait");
}

/// Review m1-d1 r3 (§4.2's A10): a wrapper that registers while its
/// docket's pen is away gets no Activate: admission's A10 checks the
/// docket is writable here, as `Core::writable` says.
#[test]
fn r5_a_wrapper_registered_with_its_pen_away_isnt_activated() {
    use crate::execution::wire::EventBody;
    let dir = std::env::temp_dir().join(format!("wh-test-r5-a10-pen-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _keep = crate::hub::TestDir(dir.clone());
    let (mut core, _) = crate::hub::fleet_tests::mbp_with_studio(&dir);
    at::enroll(&mut core);
    let (acc, me, bind) = at::reserved_and_prepared(&mut core, "fdfdfdfdfdfdfdfdfdfdfdfdfdfdfdfd");
    crate::hub::fleet_tests::pen_to_studio(&mut core, &acc.docket);
    at::send(&mut core, me, &[EventBody::Registered { binding: bind.binding, block: "block:pa1".into() }]);
    let activates = at::commands(&core).into_iter().filter(|c| matches!(c.body, Command::Activate(_))).count();
    assert_eq!(activates, 0, "no Activate while its pen is away");
    crate::control::dispatch::drive(&mut core).unwrap();
    assert_eq!(at::commands(&core).into_iter().filter(|c| matches!(c.body, Command::Activate(_))).count(), 0, "nor on the dispatcher's pass");
}

/// The cancel family's table (review m1-d1 r3): a canceled basic run whose
/// create's outcome is unknown is marked lost (A28, as a share does it,
/// V13d) before the tracker saw its pane. The pane then turns up by the
/// name on its binding: it closes, as the cancel stands (V13a), and isn't
/// followed on any docket. Before, it was opened on a docket of its own,
/// and the canceled agent kept running. (A test with no runtime: the close
/// itself is the table's, against fake-rex.)
#[test]
fn r5_a_canceled_runs_pane_turning_up_after_it_was_marked_lost_closes() {
    use crate::control::admit::{Effects, End, apply};
    use crate::control::dispatch::{Cancel, Pane, Submitter, cancel_locked};
    use crate::execution::codes::Outcome;
    use crate::execution::transition::{self as tr, Actor, Event};
    let mut core = at::core();
    let (acc, me) = basic_unknown_run(&mut core, "c5c5c5c5c5c5c5c5c5c5c5c5c5c5c5c5", "rex:mini");
    // Its name on the record, as `start::basic` writes it before Rex is asked.
    let c = core.store.conn();
    let a = cs::attempt(c, me).unwrap().unwrap();
    cs::insert_binding(
        c,
        &cs::NewBinding {
            binding_id: crate::execution::ids::BindingId(cs::new_id()),
            attempt: me,
            generation: 1,
            worker_id: a.worker_id.unwrap(),
            instance: "rex-boot-1",
            session: None,
            window: None,
            block: None,
            label: &acc.docket,
            agent_session: None,
            activation: a.activation,
            correlation: None,
            state: crate::execution::binding::BindingState::Pending,
            at: &crate::time::now_ms(),
        },
    )
    .unwrap();
    cancel_locked(&mut core, &Submitter::Owner, acc.run, Cancel::plain(Pane::Close, None)).unwrap();
    core.commit(&[Who::Hub, Who::Owner], |tx, s| {
        let (r, a) = (cs::run(tx.conn(), acc.run)?.unwrap(), cs::attempt(tx.conn(), me)?.unwrap());
        let step = tr::step(&a.attempt(), &Event::MarkLost, Actor::Owner).unwrap();
        apply(tx, s, &r, &a, step, Effects { end: Some(End::new(Outcome::Lost, ReasonCode::Lost)), hold: true, ..Default::default() })
    })
    .unwrap();
    assert_eq!(attempt(&core, me).phase, AttemptPhase::Ended, "A28");
    on_host(&mut core, "mini", "block:lc1", &acc.docket);
    assert_eq!(core.agents.by_block.get("block:lc1").map(|t| t.docket.clone()), None, "closed, not followed on a docket of its own");
    let again = crate::agents::lost_canceled_panes(&core);
    assert_eq!(again, vec![("session:mini-wh".to_string(), "block:lc1".to_string())], "while it shows, each sweep closes it again");
    // A pane by that name on another host isn't its.
    on_host(&mut core, "studio", "block:lc2", &acc.docket);
    assert!(core.agents.by_block.contains_key("block:lc2"), "another host's pane is followed as M0 follows it");
}

/// M1-D1's open item (review m1-f r2): A28 keeps a lost attempt charged
/// (`held`) until its pane is shown gone, found by its binding's block. A
/// canceled run's pane found by its name and closed isn't followed, and
/// its binding had no block, so nothing let go of the slot. The binding
/// gains the pane as it closes, and the tracker lets go of the slot once
/// the mirror shows the pane gone for the grace, not while it shows. After
/// a restart (`load`), its absence is waited for again.
#[test]
fn r5_a_lost_runs_unfollowed_pane_lets_go_of_its_slot_once_gone() {
    use crate::control::admit::{Effects, End, apply};
    use crate::control::dispatch::{Cancel, Pane, Submitter, cancel_locked};
    use crate::execution::codes::Outcome;
    use crate::execution::transition::{self as tr, Actor, Event};
    let mut core = at::core();
    let (acc, me) = basic_unknown_run(&mut core, "c6c6c6c6c6c6c6c6c6c6c6c6c6c6c6c6", "rex:mini");
    let c = core.store.conn();
    let a = cs::attempt(c, me).unwrap().unwrap();
    cs::insert_binding(
        c,
        &cs::NewBinding {
            binding_id: crate::execution::ids::BindingId(cs::new_id()),
            attempt: me,
            generation: 1,
            worker_id: a.worker_id.unwrap(),
            instance: "rex-boot-1",
            session: None,
            window: None,
            block: None,
            label: &acc.docket,
            agent_session: None,
            activation: a.activation,
            correlation: None,
            state: crate::execution::binding::BindingState::Pending,
            at: &crate::time::now_ms(),
        },
    )
    .unwrap();
    cancel_locked(&mut core, &Submitter::Owner, acc.run, Cancel::plain(Pane::Close, None)).unwrap();
    core.commit(&[Who::Hub, Who::Owner], |tx, s| {
        let (r, a) = (cs::run(tx.conn(), acc.run)?.unwrap(), cs::attempt(tx.conn(), me)?.unwrap());
        let step = tr::step(&a.attempt(), &Event::MarkLost, Actor::Owner).unwrap();
        apply(tx, s, &r, &a, step, Effects { end: Some(End::new(Outcome::Lost, ReasonCode::Lost)), hold: true, ..Default::default() })
    })
    .unwrap();
    let held = |core: &Core| attempt(core, me).held;
    assert!(held(&core), "A28 kept it charged");
    core.mirror
        .host_links
        .insert("mini".into(), crate::mirror::Link { connected: true, error: None, installed: true, coverage: crate::mirror::Coverage::Complete, events_lost: false });
    on_host(&mut core, "mini", "block:lh1", &acc.docket);
    assert!(!core.agents.by_block.contains_key("block:lh1"), "closed, not followed");
    let block: Option<String> = core.store.conn().query_row("SELECT block FROM exec_bindings WHERE run_id = ?1 AND n = 1", [acc.run.hex()], |r| r.get(0)).unwrap();
    assert_eq!(block.as_deref(), Some("block:lh1"), "its binding has the pane");
    // While it shows, the slot stays.
    tick(&mut core);
    pass(GRACE);
    tick(&mut core);
    assert!(held(&core), "not while the pane shows");
    // Shown gone, for less than the grace: it stays.
    core.mirror.panes.remove("block:lh1");
    assert_eq!(core.mirror.seen("block:lh1"), crate::mirror::Seen::Gone);
    tick(&mut core);
    assert!(held(&core), "not before the grace");
    // A restart: what waited is waited for again.
    core.agents = Default::default();
    load(&mut core).unwrap();
    tick(&mut core);
    pass(GRACE);
    tick(&mut core);
    assert!(!held(&core), "let go of once the grace is over");
    assert!(cs::held_on_block(core.store.conn(), "block:lh1").unwrap().is_empty());
}

/// B1 (review r4, P1/P2/P3/P5): a read taken before a pane was adopted
/// never counts as proof that the pane is gone (I07). A live run adopted at
/// `/exec` (local, on a Rex host, while the mirror still shows the wrapper,
/// or after `EventsLost`) stays Running past `GRACE` without a mirror event.
#[test]
fn r5_b1_old_reads_never_end_a_newly_adopted_live_run() {
    let mut core = at::core();
    signing();
    followed(&mut core);
    shown(&mut core, "block:other", "other");
    core.mirror.sessions.insert(
        "session:wh-1".into(),
        crate::mirror::Session {
            runtime: crate::runtime::Kind::Rex,
            session_id: "session:wh-1".into(),
            label: "wheelhouse".into(),
            windows: vec![],
            host: None,
            coverage: crate::mirror::Coverage::Complete,
        },
    );

    // P1: local run adopted at /exec, pane not in mirror yet.
    let (_a1, m1, _) = at::running(&mut core, "e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1", "block:p1");
    assert!(!core.mirror.panes.contains_key("block:p1"));
    tick(&mut core);
    pass(GRACE);
    tick(&mut core);
    assert_eq!(attempt(&core, m1).phase, AttemptPhase::Running, "P1: local live run stays Running");

    // P2: Rex host follower connected and read in full, pane not yet in host's part.
    crate::runtime::rex::remember("block:p2", Some("probe-host"));
    core.mirror.set_host_link("probe-host", true, None);
    let (_a2, m2, _) = at::running(&mut core, "e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2", "block:p2");
    tick(&mut core);
    pass(GRACE);
    tick(&mut core);
    assert_eq!(attempt(&core, m2).phase, AttemptPhase::Running, "P2: host live run stays Running");
    crate::runtime::rex::remember("block:p2", None);

    // P3: adopted at /exec while the mirror still shows the wrapper `wh`.
    let fg = json!({ "foreground": { "name": "wh", "cwd": "/" } });
    let recs = vec![Record { state: "working".into(), app: Some(crate::mirror::WRAPPER_APP.into()), ..Default::default() }];
    core.mirror.apply_pane_status("session:wh-1", "block:p3", recs, Some(&fg), None);
    let (_a3, m3, _) = at::running(&mut core, "e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3", "block:p3");
    tick(&mut core);
    pass(GRACE);
    tick(&mut core);
    assert_eq!(attempt(&core, m3).phase, AttemptPhase::Running, "P3: wrapper-still-shown run stays Running");

    // P5: EventsLost on a server with no sessions in the mirror yet.
    let mut core5 = at::core();
    signing();
    followed(&mut core5);
    let (_a5, m5, _) = at::running(&mut core5, "e6e6e6e6e6e6e6e6e6e6e6e6e6e6e6e6", "block:p5");
    if let Some(l) = core5.mirror.links.get_mut(&crate::runtime::Kind::Rex) {
        l.coverage = crate::mirror::Coverage::Partial;
    }
    tick(&mut core5);
    pass(GRACE);
    tick(&mut core5);
    assert_eq!(attempt(&core5, m5).phase, AttemptPhase::Running, "P5: EventsLost with no sessions stays Running");
}

/// B1 (review r4): a real `block_closed` that arrives before adoption (even
/// with a tick in between, and even under partial coverage) is kept for one
/// grace and judged at adopt, ending the attempt once its grace passes.
#[test]
fn r5_b1_a_block_closed_before_adopt_still_ends_the_attempt() {
    use crate::control::dispatch::{Cancel, Pane, Submitter, cancel_locked};
    let mut core = at::core();
    signing();
    followed(&mut core);
    // Partial coverage (another session unread): only positive `block_closed`
    // proves the pane is gone, never a missing layout read.
    core.mirror.unread_session(crate::runtime::Kind::Rex, None, "session:other-unread");

    // `block_closed` arrives before adoption, and a tick fires in between.
    let ev = json!({ "type": "session_event", "payload": { "session_id": "session:wh-1", "event": { "type": "block_closed", "payload": { "block_id": "block:r34-early" } } } });
    let changed = crate::runtime::rex::apply_event(&mut core.mirror, &ev).panes;
    reconcile(&mut core, changed);
    tick(&mut core);
    pass(GRACE / 2);
    tick(&mut core);

    // Now `/exec` adopts the pane and a close-cancel moves it to Stopping.
    let (acc, me, _) = at::running(&mut core, "d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4", "block:r34-early");
    cancel_locked(&mut core, &Submitter::Owner, acc.run, Cancel::plain(Pane::Close, None)).unwrap();
    assert_eq!(attempt(&core, me).phase, AttemptPhase::Stopping);

    // Not before the grace; ended canceled once the grace passes.
    tick(&mut core);
    assert_eq!(attempt(&core, me).phase, AttemptPhase::Stopping, "not before the grace");
    pass(GRACE);
    tick(&mut core);
    assert!(docket_of(&core, "block:r34-early").is_none());
    assert_eq!(end_of(&core, me), (AttemptPhase::Ended, Some(Outcome::Canceled), Some(ReasonCode::CanceledByOwner)));
    let run = cs::run(core.store.conn(), acc.run).unwrap().unwrap();
    assert_eq!((run.status, run.outcome), (RunStatus::Ended, Some(Outcome::Canceled)));
}

/// SF1 (review r5, probe Q5): a full read that started before adoption and
/// lands after it must not start a grace for a never-shown pane (I07), while a
/// full read that starts after adoption and still finds it absent does end it.
#[test]
fn r7_sf1_read_started_before_adopt_never_ends_live_run() {
    let mut core = at::core();
    signing();
    followed(&mut core);
    core.mirror.sessions.insert(
        "session:wh-1".into(),
        crate::mirror::Session {
            runtime: crate::runtime::Kind::Rex,
            session_id: "session:wh-1".into(),
            label: "wheelhouse".into(),
            windows: vec![],
            host: None,
            coverage: crate::mirror::Coverage::Complete,
        },
    );
    // Start a full read BEFORE adopt (as resync/install does before awaiting).
    let g_before = core.mirror.begin_full_read(crate::runtime::Kind::Rex, None);
    let (_a, me, _) = at::running(&mut core, "a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5", "block:q5");
    // The pre-adopt read lands and reconciles tracked panes on the server.
    core.mirror.finish_full_read(crate::runtime::Kind::Rex, None, g_before);
    reconcile(&mut core, ["block:q5".to_string()]);
    tick(&mut core);
    pass(GRACE);
    tick(&mut core);
    assert_eq!(attempt(&core, me).phase, AttemptPhase::Running, "Q5: read started before adopt must not end live run");

    // A later full read starts AFTER adopt and still finds the pane absent:
    // its grace starts and the closed pane ends once GRACE passes.
    let g_after = core.mirror.begin_full_read(crate::runtime::Kind::Rex, None);
    core.mirror.finish_full_read(crate::runtime::Kind::Rex, None, g_after);
    reconcile(&mut core, ["block:q5".to_string()]);
    tick(&mut core);
    assert_eq!(attempt(&core, me).phase, AttemptPhase::Running, "grace runs first");
    pass(GRACE);
    tick(&mut core);
    assert_eq!(end_of(&core, me), (AttemptPhase::Ended, Some(Outcome::Exited), Some(ReasonCode::PaneClosed)));
}

/// N-c (review r5): when `flush_turn` fails inside `release_forgotten_host`,
/// the error is logged and the pane is still removed and released with no
/// receipt (never falling back to local judging).
#[test]
fn r7_nc_release_forgotten_host_still_releases_when_flush_turn_fails() {
    let mut core = at::core();
    let (acc, me, _) = at::running(&mut core, "c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1", "block:nc-turn");
    core.store
        .conn()
        .execute("UPDATE exec_attempts SET kind = 'basic', activation = 'not_required', offer_id = NULL, workspace_key = NULL WHERE run_id = ?1", [acc.run.hex()])
        .unwrap();
    core.agents.turns.insert("block:nc-turn".into(), PendingTurn { since: Instant::now(), status: Some("done".into()), message: Some("finished".into()) });
    core.store.conn().execute_batch("CREATE TRIGGER fail_turn BEFORE INSERT ON entries WHEN NEW.kind = 'turn' BEGIN SELECT RAISE(ABORT, 'turn write failed'); END;").unwrap();

    release_forgotten_host(&mut core, "block:nc-turn", "stopped following Rex on mini: gone").unwrap();

    core.store.conn().execute_batch("DROP TRIGGER fail_turn;").unwrap();
    assert_eq!(docket_of(&core, "block:nc-turn"), None, "pane must be removed from tracker even when flush_turn fails");
    let a = attempt(&core, me);
    assert_eq!((a.phase, a.end_reason), (AttemptPhase::Ended, Some(ReasonCode::Left)));
    assert!(a.receipt.is_none(), "deliberate host let-go must not sign a receipt");
}
