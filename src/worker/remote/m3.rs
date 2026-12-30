//! M3 on the worker's side of a remote link: the grant it keeps, and
//! rotation by invite.

use super::tests::pair;
use super::*;
use crate::control::store as cs;
use crate::execution::ids::{Digest, OfferId, RunId};
use crate::execution::spec::{AgentApp, AgentProfile, Resources, RoleKind, RoleSpec, WorkspaceSpec};
use crate::execution::workspace::WorkspaceKey;

fn offer(role: RoleKind, workspace: WorkspaceSpec) -> wire::Offer {
    wire::Offer {
        offer: OfferId(cs::new_id()),
        attempt: AttemptRef { run: RunId(cs::new_id()), n: 1 },
        spec_digest: Digest::of(b"spec"),
        docket: "S-1".into(),
        role: RoleSpec { kind: role, instance: None, label: None, round: None },
        agent: AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
        workspace,
        workspace_key: WorkspaceKey("k".into()),
        resources: Resources { slots: 1 },
        ttl_ms: 30_000,
    }
}

/// On the worker, the Welcome's grant is kept for its control plane;
/// a grant the owner changes reaches it on the next reply, kept before the
/// pump applies that reply's commands (the link returns it only then);
/// and an Offer is judged by it: a role it doesn't allow is `grant_role`,
/// a repo outside its patterns or a folder without the owner's trust is
/// `grant_project`. An older revision never replaces a newer one.
#[tokio::test]
async fn the_worker_keeps_its_grant_and_judges_offers_by_it() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("grant").await;
    b.until("the Welcome's grant is kept", || b.w.grant(pin.control).is_some()).await;
    let g = b.w.grant(pin.control).unwrap();
    assert_eq!((g.revision, g.roles.clone()), (1, [RoleKind::Agent].into()));
    let folder = || WorkspaceSpec::Folder { path: "/Users/you/git/api".into() };
    let git = |repo: &str| WorkspaceSpec::Git {
        repo: repo.into(),
        base: None,
        head: serde_json::from_value(json!("0123456789abcdef0123456789abcdef01234567")).unwrap(),
        mode: crate::execution::spec::IsolationMode::Isolated,
        lineage: None,
    };
    assert_eq!(b.w.grant_refuses(pin.control, &offer(RoleKind::Agent, folder())), None);
    assert_eq!(b.w.grant_refuses(pin.control, &offer(RoleKind::Reviewer, folder())), Some(ReasonCode::GrantRole));
    assert_eq!(b.w.grant_refuses(pin.control, &offer(RoleKind::Agent, git("acme/api"))), Some(ReasonCode::GrantProject), "no pattern: folders only");
    // The owner widens it: the worker has it on its next reply.
    let enrollment = a.worker_row(pin.worker).1;
    let cmd = crate::control::enroll::m3::grant_cmd(enrollment as u32, json!({ "roles": ["agent", "reviewer"], "projects": ["acme/*"], "trust": "sandbox" }));
    crate::control::enroll::command(&a.shared, &pin.worker.hex(), &cmd).unwrap();
    b.until("the new grant reaches the worker", || b.w.grant(pin.control).is_some_and(|g| g.revision == 2)).await;
    assert_eq!(b.w.grant_refuses(pin.control, &offer(RoleKind::Reviewer, git("acme/api"))), None);
    assert_eq!(b.w.grant_refuses(pin.control, &offer(RoleKind::Reviewer, git("other/api"))), Some(ReasonCode::GrantProject));
    assert_eq!(b.w.grant_refuses(pin.control, &offer(RoleKind::Agent, folder())), Some(ReasonCode::GrantProject), "a folder needs the owner's trust");
    // An older revision, late: never taken back.
    b.w.set_grant(pin.control, pin.enrollment, g);
    assert_eq!(b.w.grant(pin.control).unwrap().revision, 2);
    // Another control plane's grant is its own; none known refuses nothing.
    assert_eq!(b.w.grant_refuses(ControlId(cs::new_id()), &offer(RoleKind::Builder, git("x/y"))), None);
}

// ---- rotation ---------------------------------------------------------------------------

use super::super::rotate::Sent;
use super::tests::{Plane, until_phase};
use crate::execution::state::AttemptPhase;

fn rotate_code(a: &Plane, label: &str) -> String {
    let req: crate::control::enroll::InviteRequest = serde_json::from_value(json!({ "label": label, "rotate": true })).unwrap();
    crate::control::enroll::invite(&a.shared, req).unwrap().code
}

fn key_there(a: &Plane, w: crate::execution::ids::WorkerId) -> String {
    a.shared.lock().store.conn().query_row("SELECT key FROM exec_workers WHERE worker_id = ?1", [w.hex()], |r| r.get(0)).unwrap()
}

/// T07, on two hubs: a run goes Running on mbp, which is
/// then drained; mbp rotates its key by invite while it runs (and stays
/// drained, there and here); the control plane holds the new key at
/// enrollment 2 and the attempt keeps its phase, moved to enrollment 2;
/// mbp's link registers again on its new pin; the agent then quits, and the
/// attempt ends through the receipt the new key signed (A19), its stream
/// going on from where it was.
#[tokio::test]
async fn t07_a_rotation_during_live_work_keeps_the_attempt_and_its_receipt_verifies() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("rotate").await;
    let run = a.submit(pin.worker, &b.work, "Keep going through a rotation");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    // Drained during the work: it stays drained through the rotation.
    a.command(pin.worker, "drain", "rotating").unwrap();
    b.until("mbp is drained", || b.w.draining_for(pin.control)).await;
    let old = b.w.signer.keyid();
    let code = rotate_code(&a, "mbp");
    let sent = b.w.rotate(None, &code).await.unwrap();
    let Sent::Rotated(p2) = sent else { panic!("{sent:?}") };
    assert_eq!((p2.enrollment, p2.control), (2, pin.control));
    let new = b.w.signer.keyid();
    assert_ne!(new, old);
    assert_eq!(key_there(&a, pin.worker), new, "the control plane holds the new key");
    assert!(b.w.rotation_pending().is_none(), "worker.seed.next and worker.enroll.next are gone");
    assert!(!b.dir.0.join("worker/worker.seed.next").exists());
    let at = a.attempt(run, 1);
    assert_eq!((at.phase, at.enrollment, at.first_enrollment), (AttemptPhase::Running, Some(2), Some(1)));
    b.until("mbp registers its new enrollment", || {
        let (_, n, session, _) = a.worker_row(pin.worker);
        n == 2 && session.is_some()
    })
    .await;
    assert_eq!(a.attempt(run, 1).phase, AttemptPhase::Running, "still running after the new Register");
    assert_eq!(a.worker_row(pin.worker).0, "draining", "still draining there");
    assert!(b.w.draining_for(pin.control), "and here: the pin's rewrite kept its drain");
    // Its agent quits: the new key's receipt ends it.
    let block = cs::binding_of(a.shared.lock().store.conn(), AttemptRef { run, n: 1 }).unwrap().unwrap().block.unwrap();
    b.quit(&block);
    until_phase(&b, &a, run, 1, AttemptPhase::Ended).await;
    let at = a.attempt(run, 1);
    assert_eq!(at.outcome, Some(crate::execution::codes::Outcome::Exited));
    let blob = a.shared.lock().store.blob(at.receipt.unwrap().hex()).unwrap().unwrap();
    let env: crate::record::Envelope = serde_json::from_slice(&blob).unwrap();
    let new_pk = b.w.signer.public_key().clone();
    env.verify_with(crate::execution::receipt::RECEIPT_PAYLOAD_TYPE, |k| (k == new).then(|| new_pk.clone())).expect("signed by the new key");
    let r: crate::execution::receipt::Receipt = serde_json::from_slice(&env.payload_bytes().unwrap()).unwrap();
    assert_eq!(r.enrollment, 2, "naming the enrollment it was signed at");
}

/// A rotation kept in `worker.seed.next` and `worker.enroll.next`
/// is finished by sending the same `Enroll` again, never by registering
/// with the next key first. Its four answers: (1) committed and its reply
/// lost: the same `Enrolled`, applied at boot; (2) a signed 403 for a code
/// that expired unused, and (3) a signed 403 once the worker was revoked:
/// both files go and the old key stays; (4) no answer at all (the control
/// plane unreachable): both stay, and the same `Enroll` goes again.
#[tokio::test]
async fn a_pending_rotation_is_finished_by_sending_it_again() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, mut b, pin) = pair("resend").await;
    // (4) Unreachable: kept, sent again later.
    let code = rotate_code(&a, "mbp");
    let p = b.w.prepare_rotation(None, &code).unwrap();
    assert!(b.dir.0.join("worker/worker.seed.next").exists() && b.dir.0.join("worker/worker.enroll.next").exists(), "both kept before anything is sent");
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(b.dir.0.join("worker/worker.seed.next")).unwrap().permissions().mode() & 0o777, 0o600);
    a.proxy.point(1);
    a.proxy.cut();
    let sent = b.w.finish_rotation().await.unwrap();
    assert!(matches!(sent, Sent::Later(_)), "{sent:?}");
    assert!(b.w.rotation_pending().is_some());
    assert_eq!(key_there(&a, pin.worker), b.w.signer.keyid(), "nothing committed");
    a.proxy.point(a.port);
    // (1) Committed there, its answer lost (sent by hand, as the lost one
    // was), then the worker restarts: its boot sends the same Enroll and
    // applies the same Enrolled.
    crate::control::enroll::enroll(&a.shared, &p.enroll).unwrap();
    assert_eq!(key_there(&a, pin.worker), p.enroll.key);
    b.restart_worker().await;
    b.until("the boot's resend applies the rotation", || b.w.rotation_pending().is_none() && b.w.signer.keyid() == p.enroll.key).await;
    assert_eq!(b.w.pins().unwrap()[0].enrollment, 2);
    b.until("mbp registers its new enrollment", || a.worker_row(pin.worker).2.is_some()).await;
    // (2) A code that expired unused: a signed 403, the old key stays.
    let key = b.w.signer.keyid();
    let code = rotate_code(&a, "mbp");
    b.w.prepare_rotation(None, &code).unwrap();
    a.shared.lock().store.write(|tx| Ok(tx.conn().execute("UPDATE exec_invites SET expires_at = '2026-01-01T00:00:00.000Z' WHERE used_at IS NULL", [])?)).unwrap();
    let sent = b.w.finish_rotation().await.unwrap();
    assert!(matches!(sent, Sent::Refused(_)), "{sent:?}");
    assert!(b.w.rotation_pending().is_none() && !b.dir.0.join("worker/worker.seed.next").exists(), "both files gone");
    assert_eq!((b.w.signer.keyid(), key_there(&a, pin.worker)), (key.clone(), key.clone()), "the old key stays");
    // (3) Revoked meanwhile: a signed 403 too.
    let code = rotate_code(&a, "mbp");
    b.w.prepare_rotation(None, &code).unwrap();
    a.command(pin.worker, "revoke", "lost").unwrap();
    let sent = b.w.finish_rotation().await.unwrap();
    assert!(matches!(sent, Sent::Refused(_)), "{sent:?}");
    assert!(b.w.rotation_pending().is_none());
    assert_eq!(b.w.signer.keyid(), key);
}

/// One key serves every pin, so a worker pinned to two control
/// planes is refused locally, naming them; and a code for another control
/// plane is refused before it's sent (still good). A command moved to the
/// new enrollment that the worker journaled under the old one is
/// journaled again under its new `cmd_seq`, never applied twice.
#[tokio::test]
async fn a_rotation_is_refused_with_two_pins_and_a_moved_command_is_applied_once() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("twopins").await;
    let code = rotate_code(&a, "mbp");
    // Another control plane's code.
    let wrong = code.rsplit_once('.').map(|(s, _)| format!("{s}.{}", "0".repeat(32))).unwrap();
    let e = b.w.prepare_rotation(None, &wrong).unwrap_err();
    assert!(format!("{e:#}").contains("another control plane's"), "{e:#}");
    // A second pin.
    let other = Pin { control: ControlId(cs::new_id()), endpoint: "https://other.example:7500".into(), label: "mbp".into(), ..pin.clone() };
    b.w.journal(|j| other.put(j)).unwrap();
    let e = b.w.prepare_rotation(None, &code).unwrap_err();
    let msg = format!("{e:#}");
    assert!(msg.contains(&pin.control.to_string()) && msg.contains(&other.control.to_string()), "names them: {msg}");
    assert!(b.w.rotation_pending().is_none());
    // A moved command: journaled under enrollment 1, retired, then met again at cmd_seq 1.
    let cmd = wire::WireCommand {
        cmd_seq: 41,
        command: crate::execution::ids::CommandId(cs::new_id()),
        lane: Lane::Control,
        attempt: None,
        expected_revision: None,
        body: wire::Command::Undrain,
    };
    b.w.tx(|t| t.put_command(pin.control, &cmd, "accepted")).unwrap();
    b.w.journal(|j| j.retire(pin.control, 1)).unwrap();
    let moved = wire::WireCommand { cmd_seq: 1, ..cmd.clone() };
    assert!(b.w.moved_command(pin.control, &moved).unwrap(), "seen under the old enrollment");
    assert_eq!(b.w.read(|t| t.command(pin.control, &moved)).unwrap().as_deref(), Some("accepted"), "its first disposition stands");
    assert_eq!(b.w.journal(|j| j.commands_acked(pin.control)).unwrap(), 1, "acknowledged at its new place");
    let fresh = wire::WireCommand { cmd_seq: 2, command: crate::execution::ids::CommandId(cs::new_id()), ..cmd };
    assert!(!b.w.moved_command(pin.control, &fresh).unwrap());
}

// ---- regressions (the `r1_` tests) --------------------------------------------------------

/// The events journaled for `control` and not acked, as JSON.
fn unacked(b: &super::tests::Mac, control: ControlId) -> Vec<Value> {
    b.w.journal(|j| j.unacked(control)).unwrap().iter().map(|e| serde_json::from_str(&e.bytes).unwrap()).collect()
}

/// An Offer the worker applied under
/// enrollment 1, moved by a rotation to enrollment 2 (same command ID,
/// cmd_seq 1), goes through `apply` again: it's journaled at its new place
/// and not applied twice (no second reservation, no permanent decline).
#[tokio::test]
async fn r1_b1_a_moved_offer_through_apply_is_applied_once() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, _a, b, _pin) = pair("r1-moved-offer").await;
    // A control plane with no link here: its events stay unacked, to read back.
    let control = ControlId(cs::new_id());
    let o = offer(RoleKind::Agent, WorkspaceSpec::Folder { path: "/Users/you/git/api".into() });
    let cmd = wire::WireCommand {
        cmd_seq: 7,
        command: crate::execution::ids::CommandId(cs::new_id()),
        lane: Lane::Run,
        attempt: Some(o.attempt),
        expected_revision: None,
        body: wire::Command::Offer(o.clone()),
    };
    b.w.apply(control, &cmd).await.unwrap();
    let before = unacked(&b, control);
    assert!(before.iter().any(|e| e["type"] == "reserved"), "{before:?}");
    b.w.journal(|j| j.retire(control, 1)).unwrap();
    let moved = wire::WireCommand { cmd_seq: 1, ..cmd.clone() };
    b.w.apply(control, &moved).await.unwrap();
    assert_eq!(unacked(&b, control), before, "nothing new: not applied twice");
    assert_eq!(b.w.read(|t| t.command(control, &moved)).unwrap().as_deref(), Some("accepted"), "journaled at its new place");
    assert_eq!(b.w.journal(|j| j.commands_acked(control)).unwrap(), 1);
}

/// On two hubs: a run goes Running on mbp; its Offer,
/// Prepare, Bind and Activate, journaled there, never had their acks reach
/// the control plane (pending again), so the rotation moves all four to
/// the new enrollment (cmd_seq 1 to 4). Through `apply`, each is
/// journaled at its new place and applied once: no second pane, no
/// decline, no refused activation; the attempt keeps running and ends.
#[tokio::test]
async fn r1_b1_commands_a_rotation_moved_are_applied_once() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r1-moved").await;
    let run = a.submit(pin.worker, &b.work, "Moved, never twice");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    let panes = b.world.blocks(None).len();
    let code = rotate_code(&a, "mbp");
    let p = b.w.prepare_rotation(None, &code).unwrap();
    let moved = a.shared.lock().store.write(|tx| Ok(tx.conn().execute("UPDATE exec_outbox SET state = 'pending' WHERE run_id = ?1 AND n = 1", [run.hex()])?)).unwrap();
    assert!(moved >= 4, "Offer, Prepare, Bind and Activate: {moved}");
    crate::control::enroll::enroll(&a.shared, &p.enroll).unwrap();
    let sent = b.w.finish_rotation().await.unwrap();
    assert!(matches!(sent, Sent::Rotated(_)), "{sent:?}");
    b.until("the moved commands are acknowledged", || {
        let core = a.shared.lock();
        let pending: i64 = core.store.conn().query_row("SELECT COUNT(*) FROM exec_outbox WHERE run_id = ?1 AND state = 'pending'", [run.hex()], |r| r.get(0)).unwrap();
        pending == 0
    })
    .await;
    // Their bodies say their new places; the worker journaled each there.
    let kinds: Vec<String> = cs::outbox_of(a.shared.lock().store.conn(), AttemptRef { run, n: 1 })
        .unwrap()
        .iter()
        .map(|c| serde_json::to_value(&c.body).unwrap()["type"].as_str().unwrap().to_string())
        .collect();
    assert!(["offer", "prepare", "bind", "activate"].iter().all(|k| kinds.iter().any(|x| x == k)), "{kinds:?}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let events: Vec<String> = {
        let core = a.shared.lock();
        let mut st = core.store.conn().prepare("SELECT bytes FROM exec_events WHERE stream = ?1 ORDER BY seq").unwrap();
        st.query_map([format!("attempt:{run}.1")], |r| r.get::<_, String>(0)).unwrap().map(|x| x.unwrap()).collect()
    };
    let count = |t: &str| events.iter().filter(|e| e.contains(&format!("\"type\":\"{t}\""))).count();
    assert_eq!((count("declined"), count("activation_refused"), count("bound"), count("reserved")), (0, 0, 1, 1), "each applied once: {events:#?}");
    assert_eq!(b.world.blocks(None).len(), panes, "no second pane");
    assert_eq!(a.attempt(run, 1).phase, AttemptPhase::Running);
    let block = cs::binding_of(a.shared.lock().store.conn(), AttemptRef { run, n: 1 }).unwrap().unwrap().block.unwrap();
    b.quit(&block);
    until_phase(&b, &a, run, 1, AttemptPhase::Ended).await;
    assert_eq!(a.attempt(run, 1).outcome, Some(crate::execution::codes::Outcome::Exited));
}

/// Through `apply`, an Offer the
/// grant doesn't allow is declined for the grant's reason, never
/// permanently; one it allows is reserved.
#[tokio::test]
async fn r1_an_offer_outside_the_grant_is_declined_through_apply_never_permanently() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, _a, b, _pin) = pair("r1-grant").await;
    let control = ControlId(cs::new_id());
    let grant: crate::execution::worker::Grant = serde_json::from_value(json!({ "revision": 1, "roles": ["agent"], "max_slots": 4, "trust": "owner" })).unwrap();
    b.w.set_grant(control, 1, grant);
    let mut seq = 0;
    let mut send = |o: &wire::Offer| {
        seq += 1;
        wire::WireCommand {
            cmd_seq: seq,
            command: crate::execution::ids::CommandId(cs::new_id()),
            lane: Lane::Run,
            attempt: Some(o.attempt),
            expected_revision: None,
            body: wire::Command::Offer(o.clone()),
        }
    };
    let reviewer = offer(RoleKind::Reviewer, WorkspaceSpec::Folder { path: "/Users/you/git/api".into() });
    b.w.apply(control, &send(&reviewer)).await.unwrap();
    let mut agent = offer(RoleKind::Agent, WorkspaceSpec::Folder { path: "/Users/you/git/web".into() });
    agent.workspace_key = WorkspaceKey("folder:web".into());
    b.w.apply(control, &send(&agent)).await.unwrap();
    let ev = unacked(&b, control);
    let declined = ev.iter().find(|e| e["type"] == "declined").expect("declined");
    assert_eq!((declined["reason"].as_str(), declined["permanent"].as_bool()), (Some("grant_role"), Some(false)), "{declined}");
    assert_eq!(ev.iter().filter(|e| e["type"] == "reserved").count(), 1, "the agent's is reserved: {ev:?}");
}

fn crash_at(point: Option<&'static str>) {
    super::super::rotate::CRASH_AT.with(|c| *c.borrow_mut() = point);
}

fn next_files(b: &super::tests::Mac) -> (bool, bool) {
    (b.dir.0.join("worker/worker.seed.next").exists(), b.dir.0.join("worker/worker.enroll.next").exists())
}

/// The rotation's journal step (retire, the pin rewritten,
/// its drain kept) is one transaction. A crash between the pin's delete
/// and its rewrite leaves the old pin whole and both files, and the next
/// boot finishes the rotation by sending it again. A crash after that
/// transaction and before the key's rename leaves the pin raised and the
/// next key in `worker.seed.next`: the next boot finishes it with nothing
/// sent.
#[tokio::test]
async fn r1_s1_a_crash_in_the_rotations_journal_step_leaves_the_old_pin_whole() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, mut b, pin) = pair("r1-s1").await;
    let old = b.w.signer.keyid();
    let p = b.w.prepare_rotation(None, &rotate_code(&a, "mbp")).unwrap();
    crash_at(Some("pin.forgotten"));
    let r = b.w.finish_rotation().await;
    crash_at(None);
    assert!(r.is_err(), "the crash: {r:?}");
    let now = b.w.pins().unwrap();
    assert_eq!(now, vec![pin.clone()], "the old pin, whole");
    assert_eq!((b.w.signer.keyid(), next_files(&b)), (old.clone(), (true, true)), "the old key, and both files");
    assert_eq!(key_there(&a, pin.worker), p.enroll.key, "committed there");
    b.restart_worker().await;
    b.until("the boot finishes the rotation", || b.w.rotation_pending().is_none() && b.w.signer.keyid() == p.enroll.key).await;
    assert_eq!(b.w.pins().unwrap()[0].enrollment, 2);
    b.until("mbp registers its new enrollment", || a.worker_row(pin.worker).2.is_some()).await;
    // A crash after the journal's commit, before the key's rename.
    let p2 = b.w.prepare_rotation(None, &rotate_code(&a, "mbp")).unwrap();
    crash_at(Some("pin.raised"));
    let r = b.w.finish_rotation().await;
    crash_at(None);
    assert!(r.is_err(), "{r:?}");
    assert_eq!(b.w.pins().unwrap()[0].enrollment, 3, "raised in the journal");
    assert_eq!((b.w.signer.keyid(), next_files(&b)), (p.enroll.key.clone(), (true, true)), "the key not swapped yet");
    b.restart_worker().await;
    b.until("the boot finishes it", || b.w.rotation_pending().is_none() && b.w.signer.keyid() == p2.enroll.key).await;
    assert_eq!(next_files(&b), (false, false));
    let seed = std::fs::read_to_string(b.dir.0.join("worker/worker.seed")).unwrap();
    assert_eq!(super::super::rotate::tests::key_of_seed(&seed), p2.enroll.key, "worker.seed holds the new key");
    b.until("mbp registers enrollment 3", || a.worker_row(pin.worker).1 == 3 && a.worker_row(pin.worker).2.is_some()).await;
}

/// Two finishers at once give one
/// `Rotated` and one `Idle`; a late apply that read the pin before the
/// first applied retires nothing of the new enrollment's.
#[tokio::test]
async fn r1_s2_one_finisher_at_a_time_and_a_stale_apply_retires_nothing() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r1-s2").await;
    let p = b.w.prepare_rotation(None, &rotate_code(&a, "mbp")).unwrap();
    let (x, y) = tokio::join!(b.w.finish_rotation(), b.w.finish_rotation());
    let (x, y) = (x.unwrap(), y.unwrap());
    let rotated = [&x, &y].iter().filter(|s| matches!(s, Sent::Rotated(_))).count();
    let idle = [&x, &y].iter().filter(|s| matches!(s, Sent::Idle)).count();
    assert_eq!((rotated, idle), (1, 1), "{x:?} / {y:?}");
    // The new enrollment journals a command.
    let cmd = wire::WireCommand {
        cmd_seq: 999,
        command: crate::execution::ids::CommandId(cs::new_id()),
        lane: Lane::Control,
        attempt: None,
        expected_revision: None,
        body: wire::Command::Undrain,
    };
    b.w.tx(|t| t.put_command(pin.control, &cmd, "accepted")).unwrap();
    // A late finisher that read the pin at enrollment 1 applies the same Enrolled.
    let e = crate::control::enroll::enroll(&a.shared, &p.enroll).unwrap();
    let raised = b.w.apply_rotation(&pin, &e, None, &b.dir.0.join("worker/worker.seed.next")).unwrap();
    assert_eq!(raised.enrollment, 2);
    assert!(b.w.read(|t| t.command(pin.control, &cmd)).unwrap().is_some(), "the new enrollment's command stays");
}

/// The finisher stops (1) when its pin is stopped,
/// dropping the rotation; (2) on a 403 signed for an enrollment it can't
/// check (its control plane moved on), keeping the files and saying so in
/// `wh worker status`; (3) after `MAX_REJECTED` signed refusals in a row
/// that aren't 403 or 429. A next key with no Enroll beside it goes at
/// boot.
#[tokio::test]
async fn r1_n1_the_finisher_stops_and_n2_a_lone_next_key_goes_at_boot() {
    use super::super::rotate::MAX_REJECTED;
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, mut b, pin) = pair("r1-n1").await;
    // (3) A signed 400, again and again.
    let p = b.w.prepare_rotation(None, &rotate_code(&a, "mbp")).unwrap();
    let path = b.dir.0.join("worker/worker.enroll.next");
    let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    v["enroll"]["v"] = json!(2);
    std::fs::write(&path, v.to_string()).unwrap();
    for i in 1..MAX_REJECTED {
        let s = b.w.finish_rotation().await.unwrap();
        assert!(matches!(s, Sent::Rejected(400, _)), "{i}: {s:?}");
    }
    let s = b.w.finish_rotation().await.unwrap();
    assert!(matches!(s, Sent::Stopped(_)), "{s:?}");
    assert_eq!(next_files(&b), (true, true), "kept for the owner");
    assert!(b.w.status().unwrap()["rotation"]["stopped"].is_string());
    std::fs::remove_file(&path).unwrap();
    std::fs::remove_file(b.dir.0.join("worker/worker.seed.next")).unwrap();
    a.shared.lock().store.write(|tx| Ok(tx.conn().execute("UPDATE exec_invites SET expires_at = '2026-01-01T00:00:00.000Z' WHERE used_at IS NULL", [])?)).unwrap();
    // (2) A 403 signed for an enrollment it doesn't hold.
    let _p = b.w.prepare_rotation(None, &rotate_code(&a, "mbp")).unwrap();
    assert!(b.w.status().unwrap()["rotation"]["stopped"].is_null(), "a new rotation clears the note");
    a.shared.lock().store.write(|tx| Ok(tx.conn().execute("UPDATE exec_workers SET enrollment = enrollment + 5 WHERE worker_id = ?1", [pin.worker.hex()])?)).unwrap();
    let s = b.w.finish_rotation().await.unwrap();
    assert!(matches!(s, Sent::Stopped(_)), "{s:?}");
    assert_eq!(next_files(&b), (true, true));
    a.shared.lock().store.write(|tx| Ok(tx.conn().execute("UPDATE exec_workers SET enrollment = enrollment - 5 WHERE worker_id = ?1", [pin.worker.hex()])?)).unwrap();
    // (1) Its pin stopped: dropped.
    assert!(b.w.stop_pin(&pin, "revoked: lost"));
    let s = b.w.finish_rotation().await.unwrap();
    assert!(matches!(s, Sent::Refused(_)), "{s:?}");
    assert_eq!(next_files(&b), (false, false));
    let _ = p;
    // A next key with no Enroll beside it goes at boot.
    std::fs::write(b.dir.0.join("worker/worker.seed.next"), "00\n").unwrap();
    b.restart_worker().await;
    b.until("the lone next key goes", || next_files(&b) == (false, false)).await;
}

/// The hub's own control plane takes the new key before the
/// signer swaps to it, at a rotation and at `leave --new-key`, so no
/// tracker receipt names the old enrollment with the new key.
#[tokio::test]
async fn r1_n3_the_hub_takes_the_new_key_before_the_signer_swaps() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r1-n3").await;
    let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let s = seen.clone();
    *lock(&b.w.remote.rekey_hook) = Some(Arc::new(move |w: &Worker, key: &crate::record::keys::Key| lock(&s).push((w.signer.keyid(), key.keyid()))));
    let old = b.w.signer.keyid();
    let sent = b.w.rotate(None, &rotate_code(&a, "mbp")).await.unwrap();
    assert!(matches!(sent, Sent::Rotated(_)), "{sent:?}");
    let new = b.w.signer.keyid();
    assert_eq!(lock(&seen).clone(), vec![(old, new.clone())], "called with the new key while the old one still signed");
    b.w.leave_with(Some(pin.control), true).unwrap();
    let newer = b.w.signer.keyid();
    assert_eq!(lock(&seen)[1], (new, newer));
}

/// `wh worker enroll` is refused while a rotation is
/// finishing, saying so, and its code isn't spent.
#[tokio::test]
async fn r1_s5_no_enrollment_while_a_rotation_is_finishing() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, _pin) = pair("r1-s5").await;
    b.w.prepare_rotation(None, &rotate_code(&a, "mbp")).unwrap();
    let req: crate::control::enroll::InviteRequest = serde_json::from_value(json!({ "label": "mbp2" })).unwrap();
    let code = crate::control::enroll::invite(&a.shared, req).unwrap().code;
    let e = b.w.enroll(&a.url(), &code, Some("mbp2"), None).await.unwrap_err();
    assert!(format!("{e:#}").contains("rotation"), "{e:#}");
    let unused: i64 = a.shared.lock().store.conn().query_row("SELECT COUNT(*) FROM exec_invites WHERE label = 'mbp2' AND used_at IS NULL", [], |r| r.get(0)).unwrap();
    assert_eq!(unused, 1, "the code is still good");
}

/// The worker keeps its grant by
/// enrollment. Raised to revision 3, then revoked and enrolled again with
/// a narrower grant (revision 1 again): the worker holds the new grant,
/// and judges by it.
#[tokio::test]
async fn r1_s3_an_enrollment_again_takes_its_new_grant() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r1-s3").await;
    b.until("the Welcome's grant", || b.w.grant(pin.control).is_some()).await;
    for roles in [json!(["agent", "reviewer"]), json!(["agent", "reviewer", "checker"])] {
        let cmd = crate::control::enroll::m3::grant_cmd(1, json!({ "roles": roles }));
        crate::control::enroll::command(&a.shared, &pin.worker.hex(), &cmd).unwrap();
    }
    b.until("revision 3 here", || b.w.grant(pin.control).is_some_and(|g| g.revision == 3)).await;
    a.command(pin.worker, "revoke", "lost").unwrap();
    b.until("its link stops", || b.w.link(pin.control).state == "stopped").await;
    let req: crate::control::enroll::InviteRequest = serde_json::from_value(json!({ "label": "mbp", "grant": { "roles": ["builder"] } })).unwrap();
    let code = crate::control::enroll::invite(&a.shared, req).unwrap().code;
    let pin2 = b.w.enroll(&a.url(), &code, Some("mbp"), None).await.unwrap();
    b.until("the new enrollment's grant is kept", || b.w.grant(pin2.control).is_some_and(|g| g.roles == [RoleKind::Builder].into())).await;
    assert_eq!(b.w.grant(pin2.control).unwrap().revision, 1);
    assert_eq!(b.w.grant_refuses(pin2.control, &offer(RoleKind::Builder, WorkspaceSpec::Folder { path: "/x".into() })), None);
    assert_eq!(b.w.grant_refuses(pin2.control, &offer(RoleKind::Agent, WorkspaceSpec::Folder { path: "/x".into() })), Some(ReasonCode::GrantRole));
    // A late reply of the old enrollment's is never taken.
    let old: crate::execution::worker::Grant = serde_json::from_value(json!({ "revision": 9, "roles": ["agent"], "max_slots": 4, "trust": "owner" })).unwrap();
    b.w.set_grant(pin2.control, pin.enrollment, old);
    assert_eq!(b.w.grant(pin2.control).unwrap().roles, [RoleKind::Builder].into());
}

/// S-173: Cross-algorithm worker rotation (`ed25519` -> `mldsa65`) across a live
/// run with crash points (`pin.forgotten`, `pin.raised`), verifying both the
/// atomic tagged `0600` seed, `exec_worker_keys` history (enrollment 1 Ed25519 +
/// enrollment 2 ML-DSA-65), and DSSE receipt verification under the new ML-DSA-65 key.
#[tokio::test]
async fn s173_cross_algorithm_worker_rotation_ed25519_to_mldsa65_with_crash_points() {
    use std::os::unix::fs::PermissionsExt;

    let _lock = crate::settings::ENV_LOCK.lock().await;
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-s173-rot-{}", cs::new_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let a = Plane::start(&dir.0).await;
    let mut b = super::tests::Mac::new("s173-rot").await;

    // Seed worker with a legacy bare-hex 32-byte Ed25519 worker.seed before enrolling.
    let legacy_seed_hex = crate::record::hex::encode(&[0x33u8; 32]);
    std::fs::write(b.dir.0.join("worker/worker.seed"), format!("{legacy_seed_hex}\n")).unwrap();
    b.restart_worker().await;
    let old_kid = b.w.signer.keyid();
    assert!(old_kid.starts_with("ed25519:"), "legacy worker starts on Ed25519: {old_kid}");

    let code = a.invite("mbp");
    let pin = b.w.enroll(&a.url(), &code, Some("mbp"), None).await.unwrap();
    b.until("legacy Ed25519 mbp registers with ML-DSA-65 Studio", || a.worker_row(pin.worker).2.is_some()).await;
    {
        let core = a.shared.lock();
        let view = crate::control::views::worker_view(core.store.conn(), pin.worker, &crate::control::views::NoLinks, &core.clock.wall()).unwrap().unwrap();
        assert_eq!(view.key_algorithm.as_deref(), Some("ed25519"));
    }

    // Start a live run on the legacy Ed25519 worker.
    let run = a.submit(pin.worker, &b.work, "Survive ed25519 -> mldsa65 rotation");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    let live_block = cs::binding_of(a.shared.lock().store.conn(), AttemptRef { run, n: 1 }).unwrap().unwrap().block.unwrap();
    b.until("the agent process started and is observed live", || b.ran().is_some() && matches!(b.w.observe.pane(&live_block), crate::worker::observe::Seen::Here(_))).await;

    // Crash point 1 (`pin.forgotten`): old Ed25519 pin stays intact, recovery upgrades to ML-DSA-65.
    let p = b.w.prepare_rotation(None, &rotate_code(&a, "mbp")).unwrap();
    assert!(p.enroll.key.starts_with("mldsa65:"), "rotation generates ML-DSA-65 key: {}", p.enroll.key);
    assert!(p.enroll.pubkey.is_some(), "rotation Enroll carries ML-DSA-65 pubkey");
    crash_at(Some("pin.forgotten"));
    let r = b.w.finish_rotation().await;
    crash_at(None);
    assert!(r.is_err(), "injected pin.forgotten crash: {r:?}");
    assert_eq!(b.w.pins().unwrap(), vec![pin.clone()], "old Ed25519 pin stays whole on journal crash");
    assert_eq!(b.w.signer.keyid(), old_kid);

    b.restart_worker().await;
    b.until("boot recovers rotation to ML-DSA-65", || b.w.rotation_pending().is_none() && b.w.signer.keyid() == p.enroll.key).await;
    assert_eq!(b.w.pins().unwrap()[0].enrollment, 2);
    assert!(b.w.signer.keyid().starts_with("mldsa65:"));
    let seed_path = b.dir.0.join("worker/worker.seed");
    let seed_text = std::fs::read_to_string(&seed_path).unwrap();
    assert!(seed_text.trim().starts_with("mldsa65:"), "worker.seed must be tagged mldsa65: {seed_text}");
    assert_eq!(std::fs::metadata(&seed_path).unwrap().permissions().mode() & 0o777, 0o600);

    // Control plane holds ML-DSA-65 key + pubkey and keeps enrollment 1 Ed25519 history.
    b.until("mbp registers enrollment 2 with ML-DSA-65 key", || {
        let (_, n, session, _) = a.worker_row(pin.worker);
        n == 2 && session.is_some()
    })
    .await;
    {
        let core = a.shared.lock();
        let c = core.store.conn();
        let view = crate::control::views::worker_view(c, pin.worker, &crate::control::views::NoLinks, &core.clock.wall()).unwrap().unwrap();
        assert_eq!(view.key_algorithm.as_deref(), Some("mldsa65"));
        let hist: Vec<(u32, String, Option<String>)> = {
            let mut st = c.prepare("SELECT enrollment, key, pubkey FROM exec_worker_keys WHERE worker_id = ?1 ORDER BY enrollment").unwrap();
            st.query_map([pin.worker.hex()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(|x| x.unwrap()).collect()
        };
        assert_eq!(hist.len(), 2);
        assert_eq!((hist[0].0, hist[0].1.as_str(), hist[0].2.as_deref()), (1, old_kid.as_str(), None));
        assert_eq!(hist[1].0, 2);
        assert_eq!(hist[1].1, p.enroll.key);
        assert!(hist[1].2.is_some());
    }

    // In-flight run stayed Running and finishes with a verified ML-DSA-65 DSSE receipt.
    assert_eq!(a.attempt(run, 1).phase, AttemptPhase::Running, "attempt state: {:?}", a.attempt(run, 1));
    let block = cs::binding_of(a.shared.lock().store.conn(), AttemptRef { run, n: 1 }).unwrap().unwrap().block.unwrap();
    b.quit(&block);
    until_phase(&b, &a, run, 1, AttemptPhase::Ended).await;
    let at = a.attempt(run, 1);
    assert_eq!(at.outcome, Some(crate::execution::codes::Outcome::Exited));
    let receipt_bytes = a.shared.lock().store.blob(at.receipt.unwrap().hex()).unwrap().unwrap();
    let receipt_str = String::from_utf8(receipt_bytes).unwrap();
    let verified = crate::control::admit::verified_receipt(a.shared.lock().store.conn(), pin.worker, AttemptRef { run, n: 1 }, &receipt_str).unwrap();
    assert!(verified.is_some(), "ML-DSA-65 post-rotation receipt must verify through admit::verified_receipt");

    // Crash point 2 (`pin.raised`) on a subsequent ML-DSA-65 -> ML-DSA-65 rotation.
    let p2 = b.w.prepare_rotation(None, &rotate_code(&a, "mbp")).unwrap();
    crash_at(Some("pin.raised"));
    let r2 = b.w.finish_rotation().await;
    crash_at(None);
    assert!(r2.is_err());
    assert_eq!(b.w.pins().unwrap()[0].enrollment, 3);
    b.restart_worker().await;
    b.until("boot finishes pin.raised swap", || b.w.rotation_pending().is_none() && b.w.signer.keyid() == p2.enroll.key).await;
    b.until("mbp registers enrollment 3", || {
        let (_, n, session, _) = a.worker_row(pin.worker);
        n == 3 && session.is_some()
    })
    .await;
}

/// S-173: Dual-signed `exec-control` key rollover (`ed25519` -> `mldsa65`):
/// (a) live online worker updates `wj_meta` atomically over `/worker/v1/exchange`
///     without dropping an in-flight run (and preserves its draining flag);
/// (b) offline worker reconnecting later rolls over via `Welcome.control_key_rollover`;
/// (c) forged rollovers are rejected fail-closed;
/// (d) an offline worker whose rollover proof is gone fails closed and recovers
///     cleanly via `leave` + re-`invite` + `enroll`.
#[tokio::test]
async fn s173_dual_signed_control_key_rollover_live_and_reconnect_and_offline_reenroll() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-s173-ctrl-{}", cs::new_id().short())));
    std::fs::create_dir_all(dir.0.join("keys")).unwrap();
    // Seed Studio with a legacy bare-hex Ed25519 exec-control.seed.
    let old_ctrl_seed = [0x42u8; 32];
    std::fs::write(dir.0.join("keys/exec-control.seed"), format!("{}\n", crate::record::hex::encode(&old_ctrl_seed))).unwrap();
    let a = Plane::start(&dir.0).await;
    let old_ctrl_key = crate::control::enroll::control_key(&mut a.shared.lock()).unwrap();
    assert!(old_ctrl_key.keyid().starts_with("ed25519:"), "Studio starts with legacy Ed25519 exec-control");

    // Enroll live online worker `mbp-live` (and set draining after starting a run) + offline worker `mbp-offline` + `mbp-missed`.
    let b_live = super::tests::Mac::new("s173-ctrl-live").await;
    let pin_live = b_live.w.enroll(&a.url(), &a.invite("mbp-live"), Some("mbp-live"), None).await.unwrap();
    b_live.until("mbp-live registers", || a.worker_row(pin_live.worker).2.is_some()).await;
    assert_eq!(pin_live.key, old_ctrl_key.keyid());
    assert!(pin_live.pubkey.is_none());

    // Start a live run on mbp-live before rotating exec-control!
    let run = a.submit(pin_live.worker, &b_live.work, "Stay alive across exec-control rollover");
    until_phase(&b_live, &a, run, 1, AttemptPhase::Running).await;
    a.command(pin_live.worker, "drain", "rollover-check").unwrap();
    b_live.until("mbp-live is draining", || b_live.w.draining_for(pin_live.control)).await;

    // Enroll mbp-offline and snapshot its old Ed25519 pin before stopping it (simulated offline worker).
    let mut b_offline = super::tests::Mac::new("s173-ctrl-off").await;
    let pin_off = b_offline.w.enroll(&a.url(), &a.invite("mbp-offline"), Some("mbp-offline"), None).await.unwrap();
    b_offline.until("mbp-offline registers", || a.worker_row(pin_off.worker).2.is_some()).await;
    // Pause mbp-offline by dropping its worker tasks (simulating laptop asleep during rollover) — we keep its journal on disk.
    let saved_off_pin = b_offline.w.pins().unwrap()[0].clone();
    assert_eq!(saved_off_pin.key, old_ctrl_key.keyid());

    // (c) Forged rollover is rejected fail-closed by `Pin::verify_rollover`.
    let fake_new = crate::record::keys::Key::generate("fake-ctrl");
    let mut forged_rot = wire::ControlKeyRollover {
        control: pin_live.control,
        old_key: old_ctrl_key.keyid(),
        old_pubkey: None,
        new_key: fake_new.keyid(),
        new_pubkey: fake_new.pubkey_base64(),
        old_sig: String::new(),
        new_sig: String::new(),
    };
    let fl = forged_rot.signed_lines();
    forged_rot.old_sig = crate::control::enroll::sign_lines(&fake_new, &fl); // wrong old_sig!
    forged_rot.new_sig = crate::control::enroll::sign_lines(&fake_new, &fl);
    assert!(pin_live.verify_rollover(&forged_rot).is_err(), "forged old_sig must be rejected");

    // Rotate Studio's `exec-control` key from Ed25519 -> ML-DSA-65 while mbp-live is running!
    let rotated = crate::control::enroll::rotate_control_key(&a.shared).unwrap();
    assert!(rotated.new_key.starts_with("mldsa65:"));
    assert!(rotated.notified_workers.contains(&"mbp-live".to_string()));

    // (a) mbp-live verifies dual-signed rollover over /worker/v1/exchange, atomically updates wj_meta,
    // preserves draining flag, and completes its in-flight run without dropping it!
    b_live
        .until("mbp-live atomically updates wj_meta to ML-DSA-65 control key", || b_live.w.pins().unwrap().first().is_some_and(|p| p.key == rotated.new_key && p.pubkey.is_some()))
        .await;
    assert!(b_live.w.draining_for(pin_live.control), "atomic rollover must preserve draining flag");
    assert_eq!(a.attempt(run, 1).phase, AttemptPhase::Running, "live run must not drop on control-key rollover");
    let block = cs::binding_of(a.shared.lock().store.conn(), AttemptRef { run, n: 1 }).unwrap().unwrap().block.unwrap();
    b_live.quit(&block);
    until_phase(&b_live, &a, run, 1, AttemptPhase::Ended).await;
    assert_eq!(a.attempt(run, 1).outcome, Some(crate::execution::codes::Outcome::Exited));

    // (b) Rewind mbp-offline's wj_meta back to the old Ed25519 pin and restart it so it MUST
    // roll over via `Welcome.control_key_rollover` on `/worker/v1/register` (no Command::RotateControlKey needed!).
    {
        let core = a.shared.lock();
        core.store.conn_for_tests().execute("DELETE FROM exec_outbox WHERE principal = ?1", [cs::worker_principal(pin_off.worker)]).unwrap();
    }
    b_offline.w.journal(|j| saved_off_pin.put(j)).unwrap();
    b_offline.restart_worker().await;
    b_offline
        .until("mbp-offline rolls over via Welcome.control_key_rollover", || {
            b_offline.w.pins().unwrap().first().is_some_and(|p| p.key == rotated.new_key && p.pubkey.is_some()) && b_offline.w.link(pin_off.control).state == "linked"
        })
        .await;

    // (d) Offline worker missing rollover proof (cleared from meta) fails closed and recovers via clean re-enroll!
    {
        let core = a.shared.lock();
        core.store.conn_for_tests().execute("DELETE FROM meta WHERE k = ?1", [crate::control::enroll::META_CONTROL_KEY_ROLLOVER]).unwrap();
    }
    b_offline.w.journal(|j| saved_off_pin.put(j)).unwrap();
    b_offline.restart_worker().await;
    b_offline.until("offline worker without rollover fails closed on register", || b_offline.w.link(pin_off.control).error.as_deref().is_some_and(|e| e.contains("refused"))).await;
    assert_eq!(b_offline.w.pins().unwrap()[0].key, old_ctrl_key.keyid(), "pin must not be overwritten without verified rollover");

    // Clean re-enroll fallback: revoke on Studio, leave on laptop, re-invite, re-enroll -> pins new ML-DSA-65 control key!
    a.command(pin_off.worker, "revoke", "missed rollover").unwrap();
    b_offline.w.leave(Some(pin_off.control)).unwrap();
    let new_pin = b_offline.w.enroll(&a.url(), &a.invite("mbp-offline"), Some("mbp-offline"), None).await.unwrap();
    assert_eq!(new_pin.key, rotated.new_key);
    assert!(new_pin.pubkey.is_some());
    b_offline
        .until("re-enrolled worker links under new ML-DSA-65 control key", || a.worker_row(new_pin.worker).2.is_some() && b_offline.w.link(new_pin.control).state == "linked")
        .await;
}
