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
    b.w.set_grant(pin.control, g);
    assert_eq!(b.w.grant(pin.control).unwrap().revision, 2);
    // Another control plane's grant is its own; none known refuses nothing.
    assert_eq!(b.w.grant_refuses(ControlId(cs::new_id()), &offer(RoleKind::Builder, git("x/y"))), None);
}
