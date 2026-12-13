//! M3-E on the worker's side of a remote link (docs/fleet-v2.md §19.2,
//! §19.4): the grant it keeps, and rotation by invite.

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

/// §19.2 on the worker: the Welcome's grant is kept for its control plane;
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

// ---- rotation (§19.4) -------------------------------------------------------------------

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

/// T07 (§19.4, r2-N1), on two hubs: a run goes Running on mbp, which is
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
    env.verify_as(crate::execution::receipt::RECEIPT_PAYLOAD_TYPE, |k| k == new).expect("signed by the new key");
    let r: crate::execution::receipt::Receipt = serde_json::from_slice(&env.payload_bytes().unwrap()).unwrap();
    assert_eq!(r.enrollment, 2, "naming the enrollment it was signed at");
}

/// r2-call5: a rotation kept in `worker.seed.next` and `worker.enroll.next`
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

/// §19.4: one key serves every pin, so a worker pinned to two control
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
    // A moved command (§19.4 step 3): journaled under enrollment 1, retired, then met again at cmd_seq 1.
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

// ---- review r1 ----------------------------------------------------------------------------

/// The events journaled for `control` and not acked, as JSON.
fn unacked(b: &super::tests::Mac, control: ControlId) -> Vec<Value> {
    b.w.journal(|j| j.unacked(control)).unwrap().iter().map(|e| serde_json::from_str(&e.bytes).unwrap()).collect()
}

/// Review r1 B1 (the reviewer's probe): an Offer the worker applied under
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

/// Review r1 B1 on two hubs: a run goes Running on mbp; its Offer,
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

/// Review r1 B1 and S4 (§19.2, M3r1-S12): through `apply`, an Offer the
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

/// Review r1 S1: the rotation's journal step (retire, the pin rewritten,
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

/// Review r1 S2 (the reviewer's probes): two finishers at once give one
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

/// Review r1 N1 and N2: the finisher stops (1) when its pin is stopped,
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
    // N2: a next key with no Enroll beside it goes at boot.
    std::fs::write(b.dir.0.join("worker/worker.seed.next"), "00\n").unwrap();
    b.restart_worker().await;
    b.until("the lone next key goes", || next_files(&b) == (false, false)).await;
}

/// Review r1 N3: the hub's own control plane takes the new key before the
/// signer swaps to it, at a rotation and at `leave --new-key`, so no
/// tracker receipt names the old enrollment with the new key.
#[tokio::test]
async fn r1_n3_the_hub_takes_the_new_key_before_the_signer_swaps() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r1-n3").await;
    let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let s = seen.clone();
    *lock(&b.w.remote.rekey_hook) = Some(Arc::new(move |w: &Worker, key: &str| lock(&s).push((w.signer.keyid(), key.to_string()))));
    let old = b.w.signer.keyid();
    let sent = b.w.rotate(None, &rotate_code(&a, "mbp")).await.unwrap();
    assert!(matches!(sent, Sent::Rotated(_)), "{sent:?}");
    let new = b.w.signer.keyid();
    assert_eq!(lock(&seen).clone(), vec![(old, new.clone())], "called with the new key while the old one still signed");
    b.w.leave_with(Some(pin.control), true).unwrap();
    let newer = b.w.signer.keyid();
    assert_eq!(lock(&seen)[1], (new, newer));
}

/// Review r1 S5: `wh worker enroll` is refused while a rotation is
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

/// Review r1 S3 (the reviewer's probe): the worker keeps its grant by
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
