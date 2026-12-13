//! M3-E on enrollment and the owner's worker commands (docs/fleet-v2.md
//! §19.2–§19.4): grants changed by a command and carried to the worker,
//! invites naming pools and labels.

use super::*;
use crate::control::worker_api::tests::{Caller, exchange_body, hub, laptop_key, register_http, send};
use crate::execution::ids::BootId;
use crate::execution::wire::ExchangeResponse;
use axum::http::StatusCode;
use std::time::Duration;

pub(crate) fn make_pool(shared: &Shared, name: &str) {
    let req: crate::control::pools::PutPool = serde_json::from_value(json!({ "command_id": cs::new_id() })).unwrap();
    crate::control::pools::put(shared, name, &req).unwrap();
}

pub(crate) fn grant_cmd(enrollment: EnrollmentGen, grant: Value) -> WorkerCommand {
    serde_json::from_value(json!({ "command_id": cs::new_id(), "action": "grant", "expected_enrollment": enrollment, "grant": grant, "reason": "more work" })).unwrap()
}

fn grant_of(shared: &Shared, w: WorkerId) -> Grant {
    let g: String = shared.lock().store.conn().query_row("SELECT grant_json FROM exec_workers WHERE worker_id = ?1", [w.hex()], |r| r.get(0)).unwrap();
    serde_json::from_str(&g).unwrap()
}

fn rows(shared: &Shared, subject: &str) -> i64 {
    shared.lock().store.conn().query_row("SELECT COUNT(*) FROM exec_changes WHERE subject = ?1", [subject], |r| r.get(0)).unwrap()
}

/// §19.2's command: each field given replaces the worker's, the rest is
/// kept, at the stored revision + 1; the pools named must exist (422);
/// labels follow the pool rule; it's audited `grant`, raises the worker's
/// revision (§21.7) and writes its pools' rows; a replay answers the same.
/// The hub's own worker takes one (its pools); a revoked worker doesn't.
#[tokio::test]
async fn a_grant_changes_by_command_at_the_next_revision() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let was = grant_of(&shared, c.worker);
    assert_eq!((was.revision, was.max_slots), (1, 4));
    let e = command(&shared, "mbp", &grant_cmd(1, json!({ "pools": ["mac"] }))).unwrap_err();
    assert_eq!((e.code, e.message.contains("mac")), (ErrorCode::InvalidSpec, true), "{}", e.message);
    make_pool(&shared, "mac");
    let e = command(&shared, "mbp", &grant_cmd(1, json!({ "labels": ["GPU"] }))).unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidSpec);
    let e = command(&shared, "mbp", &grant_cmd(1, json!({ "projects": ["captjt"] }))).unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidSpec);
    let e = command(&shared, "mbp", &grant_cmd(1, json!({ "roles": [] }))).unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidSpec);
    let rev: i64 = shared.lock().store.conn().query_row("SELECT revision FROM exec_workers WHERE worker_id = ?1", [c.worker.hex()], |r| r.get(0)).unwrap();
    let pool_rows = rows(&shared, "pool:mac");
    let cmd = grant_cmd(1, json!({ "pools": ["mac"], "labels": ["gpu"], "projects": ["captjt/*"], "roles": ["agent", "reviewer"] }));
    let v: Value = serde_json::from_str(&command(&shared, "mbp", &cmd).unwrap()).unwrap();
    assert_eq!(v["grant"]["revision"], 2);
    let now = grant_of(&shared, c.worker);
    assert_eq!(now.revision, 2);
    assert_eq!(now.pools, ["mac".to_string()].into());
    assert_eq!(now.labels, ["gpu".to_string()].into());
    assert_eq!(now.roles, [RoleKind::Agent, RoleKind::Reviewer].into());
    assert_eq!((now.max_slots, now.trust), (4, TrustClass::Owner), "what isn't named is kept");
    let rev2: i64 = shared.lock().store.conn().query_row("SELECT revision FROM exec_workers WHERE worker_id = ?1", [c.worker.hex()], |r| r.get(0)).unwrap();
    assert_eq!(rev2, rev + 1, "§21.7's trigger raised it");
    assert_eq!(rows(&shared, "pool:mac"), pool_rows + 1, "its new pool's members changed");
    let pool = crate::control::views::pool_view(shared.lock().store.conn(), "mac").unwrap().unwrap();
    assert_eq!(pool.members.iter().map(|m| m.label.as_str()).collect::<Vec<_>>(), ["mbp"]);
    // The same command again: the same answer, nothing changes.
    let again: Value = serde_json::from_str(&command(&shared, "mbp", &cmd).unwrap()).unwrap();
    assert_eq!(again["grant"]["revision"], 2);
    assert_eq!(grant_of(&shared, c.worker).revision, 2);
    let audit: i64 = shared.lock().store.conn().query_row("SELECT COUNT(*) FROM exec_audit WHERE action = 'grant'", [], |r| r.get(0)).unwrap();
    assert_eq!(audit, 1);
    // The hub's own worker: a grant, never a drain.
    let w = crate::execution::ids::WorkerId(cs::new_id());
    shared.lock().store.write(|tx| cs::enroll_embedded(tx.conn(), w, "studio", &laptop_key().keyid().replace("ed25519:", "ed25519:0"), "2026-12-13T10:00:00.000Z")).ok();
    let emb = shared.lock().store.write(|tx| cs::embedded_worker(tx.conn())).unwrap().unwrap();
    command(&shared, &emb.hex(), &grant_cmd(1, json!({ "pools": ["mac"] }))).unwrap();
    assert_eq!(grant_of(&shared, emb).pools, ["mac".to_string()].into());
    let e = command(&shared, &emb.hex(), &serde_json::from_value(json!({ "command_id": cs::new_id(), "action": "drain", "expected_enrollment": 1 })).unwrap()).unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidState);
    // Revoked: no grant.
    command(&shared, "mbp", &serde_json::from_value(json!({ "command_id": cs::new_id(), "action": "revoke", "expected_enrollment": 1, "reason": "lost" })).unwrap()).unwrap();
    let e = command(&shared, &c.worker.hex(), &grant_cmd(1, json!({ "pools": [] }))).unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidState);
}

/// §19.2 on the wire: the Welcome carries the grant; a change answers the
/// worker's waiting exchange at once with the new grant, and every reply
/// carries it until the next Register, whose Welcome does instead.
#[tokio::test]
async fn a_changed_grant_goes_on_every_reply_until_the_next_register() {
    let shared = hub();
    let c = Caller::new(&shared, "mbp", laptop_key());
    let w = register_http(&shared, &c, BootId(cs::new_id()), "host-mbp").await;
    assert_eq!(w.grant.as_ref().map(|g| g.revision), Some(1), "the Welcome's");
    let reply = |bytes: &[u8]| serde_json::from_slice::<ExchangeResponse>(bytes).unwrap();
    let (_, _, b) = send(&shared, c.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, vec![], 0))).await;
    assert!(reply(&b).grant.is_none(), "unchanged: not carried");
    // A long poll waits; the grant answers it well before its 10 s.
    let sh = shared.clone();
    let req = c.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, vec![], 10_000));
    let waiting = tokio::spawn(async move { send(&sh, req).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let t = std::time::Instant::now();
    command(&shared, "mbp", &grant_cmd(1, json!({ "roles": ["agent", "checker"] }))).unwrap();
    let (status, _, b) = tokio::time::timeout(Duration::from_secs(5), waiting).await.unwrap().unwrap();
    assert_eq!(status, StatusCode::OK);
    assert!(t.elapsed() < Duration::from_secs(3), "answered at once: {:?}", t.elapsed());
    let g = reply(&b).grant.expect("the new grant");
    assert_eq!((g.revision, g.roles.contains(&RoleKind::Checker)), (2, true));
    for _ in 0..2 {
        let (_, _, b) = send(&shared, c.request("POST", "/worker/v1/exchange", &exchange_body(&w.header, 0, vec![], 0))).await;
        assert_eq!(reply(&b).grant.map(|g| g.revision), Some(2), "on every reply until the next Register");
    }
    let w2 = register_http(&shared, &c, BootId(cs::new_id()), "host-mbp").await;
    assert_eq!(w2.grant.map(|g| g.revision), Some(2));
    let (_, _, b) = send(&shared, c.request("POST", "/worker/v1/exchange", &exchange_body(&w2.header, 0, vec![], 0))).await;
    assert!(reply(&b).grant.is_none(), "the Welcome carried it");
}

/// §19.4: an invite's grant names pools that exist (422 otherwise) and
/// labels; the worker it enrolls starts with them, and is its pool's
/// member at once (the new worker's trigger writes the pool's row).
#[tokio::test]
async fn an_invite_names_pools_and_labels() {
    let shared = hub();
    let req = |v: Value| -> InviteRequest { serde_json::from_value(v).unwrap() };
    let e = invite(&shared, req(json!({ "label": "mbp", "grant": { "pools": ["mac"] } }))).unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidSpec);
    let e = invite(&shared, req(json!({ "label": "mbp", "grant": { "labels": ["no way"] } }))).unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidSpec);
    make_pool(&shared, "mac");
    let before = rows(&shared, "pool:mac");
    let code = invite(&shared, req(json!({ "label": "mbp", "grant": { "pools": ["mac"], "labels": ["gpu", "xcode"], "projects": ["captjt/*"] } }))).unwrap().code;
    let e = enroll(&shared, &Enroll { v: 1, code, kind: EnrollKind::Host, key: laptop_key().keyid(), label: "mbp".into(), capabilities: None }).unwrap();
    assert_eq!(e.grant.pools, ["mac".to_string()].into());
    assert_eq!(e.grant.labels, ["gpu".to_string(), "xcode".to_string()].into());
    assert_eq!(rows(&shared, "pool:mac"), before + 1);
    let pool = crate::control::views::pool_view(shared.lock().store.conn(), "mac").unwrap().unwrap();
    assert_eq!(pool.members.len(), 1);
}
