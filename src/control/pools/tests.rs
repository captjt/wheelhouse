//! Host pools (docs/fleet-v2.md §19.1, §19.6): made, changed and removed by
//! revision, replayed by command ID, at a new generation when made again;
//! never removed while a worker or a live run holds them.

use super::*;
use crate::control::worker_api::tests::hub;
use crate::execution::ids::{Digest, RunId};
use axum::body::Body;
use tower::ServiceExt;

async fn call(shared: &Shared, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let req = axum::http::Request::builder().method(method).uri(path).header("content-type", "application/json").body(Body::from(body.to_string())).unwrap();
    let res = routes().with_state(shared.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn changes(shared: &Shared, subject: &str) -> Vec<(String, i64)> {
    let core = shared.lock();
    let mut st = core.store.conn().prepare("SELECT op, revision FROM exec_changes WHERE subject = ?1 ORDER BY seq").unwrap();
    st.query_map([subject], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(|x| x.unwrap()).collect()
}

/// A worker row whose grant names `pools`.
fn member(shared: &Shared, label: &str, pools: &[&str]) -> crate::execution::ids::WorkerId {
    let w = crate::execution::ids::WorkerId(cs::new_id());
    let grant = json!({ "revision": 1, "roles": ["agent"], "pools": pools, "max_slots": 4, "trust": "owner" });
    shared
        .lock()
        .store
        .write(|tx| {
            tx.conn().execute(
                "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, created_at, updated_at) VALUES (?1, 'host', ?2, ?3, 1, 'active', ?4, ?5, ?5)",
                params![w.hex(), label, format!("ed25519:{}", w.hex().repeat(2)), grant.to_string(), "2026-12-13T10:00:00.000Z"],
            )?;
            Ok(())
        })
        .unwrap();
    w
}

/// A queued run placed by `pool`.
fn placed_by(shared: &Shared, pool: &str) -> RunId {
    let run = RunId(cs::new_id());
    let spec = crate::execution::spec::RunSpec {
        v: 1,
        target: crate::execution::spec::Target::NewDocket,
        role: crate::execution::spec::RoleSpec { kind: RoleKind::Agent, instance: None, label: None, round: None },
        agent: crate::execution::spec::AgentProfile { app: crate::execution::spec::AgentApp::ClaudeCode, model: None, effort: None },
        prompt: None,
        workspace: crate::execution::spec::WorkspaceSpec::Folder { path: "/Users/you/git/api".into() },
        placement: crate::execution::spec::Placement::Pool { pool: pool.into(), requires: Default::default() },
        resources: crate::execution::spec::Resources { slots: 1 },
        priority: crate::execution::spec::Priority::Normal,
        title: None,
    };
    let bytes = serde_json::to_string(&spec).unwrap();
    let d = Digest::of(bytes.as_bytes());
    shared
        .lock()
        .store
        .write(|tx| {
            cs::insert_run(
                tx.conn(),
                &cs::NewRun {
                    run_id: run,
                    docket: "D-12",
                    spec: &spec,
                    spec_bytes: &bytes,
                    spec_digest: &d,
                    policy: "{}",
                    principal: "owner",
                    origin: "api",
                    made_docket: false,
                    parent_run: None,
                    at: "2026-12-13T10:00:00.000Z",
                    project: None,
                    origin_worker: None,
                },
            )?;
            Ok(())
        })
        .unwrap();
    run
}

/// §19.6's PUT: made at revision 1 and the next generation, never
/// overwritten blindly (409 `stale_revision`), changed only at the revision
/// named (the trigger raises it), a bad name or pattern 422, an unknown
/// pool 404 to a change. A command ID replays its answer, and is refused
/// for another command. Each write is a change row and an audit line.
#[tokio::test]
async fn a_pool_is_made_and_changed_only_at_its_revision() {
    let shared = hub();
    let (s, v) =
        call(&shared, "PUT", "/api/v1/pools/mac", json!({ "command_id": cs::new_id(), "description": "The Macs", "projects": ["captjt/*"], "roles": ["agent", "reviewer"] })).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!((v["name"].as_str(), v["kind"].as_str(), v["generation"].as_u64(), v["revision"].as_u64()), (Some("mac"), Some("host"), Some(1), Some(1)));
    assert_eq!(v["projects"], json!(["captjt/*"]));
    assert_eq!(v["roles"], json!(["agent", "reviewer"]));
    assert_eq!(v["members"], json!([]));
    // No blind overwrite.
    let (s, v) = call(&shared, "PUT", "/api/v1/pools/mac", json!({ "command_id": cs::new_id(), "description": "other" })).await;
    assert_eq!((s, v["error"]["code"].as_str(), v["error"]["revision"].as_u64()), (StatusCode::CONFLICT, Some("stale_revision"), Some(1)));
    // A change at the wrong revision, then the right one.
    let (s, v) = call(&shared, "PUT", "/api/v1/pools/mac", json!({ "command_id": cs::new_id(), "roles": [], "expected_revision": 7 })).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("stale_revision")));
    let id = cs::new_id();
    let body = json!({ "command_id": id, "roles": [], "expected_revision": 1 });
    let (s, v) = call(&shared, "PUT", "/api/v1/pools/mac", body.clone()).await;
    assert_eq!((s, v["revision"].as_u64(), v["roles"].clone()), (StatusCode::OK, Some(2), json!([])));
    assert_eq!(v["description"], "The Macs", "what isn't named is kept");
    // The same command again: the same answer, nothing written.
    let (s, again) = call(&shared, "PUT", "/api/v1/pools/mac", body).await;
    assert_eq!((s, again), (StatusCode::OK, v));
    let (s, v) = call(&shared, "PUT", "/api/v1/pools/mac", json!({ "command_id": id, "roles": ["helper"], "expected_revision": 2 })).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("request_conflict")));
    assert_eq!(changes(&shared, "pool:mac"), [("upsert".into(), 1), ("upsert".into(), 2)]);
    // Refused before anything's read.
    for (name, body) in [("Mac", json!({})), ("-mac", json!({})), ("gpu", json!({ "projects": ["captjt/api/x"] })), ("gpu", json!({ "projects": ["captjt"] }))] {
        let mut body = body;
        body["command_id"] = json!(cs::new_id());
        let (s, v) = call(&shared, "PUT", &format!("/api/v1/pools/{name}"), body).await;
        assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_spec")), "{name}: {v}");
    }
    let (s, v) = call(&shared, "PUT", "/api/v1/pools/gpu", json!({ "command_id": cs::new_id(), "expected_revision": 1 })).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::NOT_FOUND, Some("not_found")));
    let (s, v) = call(&shared, "PUT", "/api/v1/pools/gpu", json!({ "command_id": cs::new_id(), "colour": "red" })).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::BAD_REQUEST, Some("malformed")));
    let audit: i64 = shared.lock().store.conn().query_row("SELECT COUNT(*) FROM exec_audit WHERE action = 'pool' AND subject = 'pool:mac'", [], |r| r.get(0)).unwrap();
    assert_eq!(audit, 2);
    // GET lists it.
    let (s, v) = call(&shared, "GET", "/api/v1/pools", Value::Null).await;
    assert_eq!((s, v["pools"].as_array().map(Vec::len)), (StatusCode::OK, Some(1)));
}

/// §19.1 and §19.6's DELETE: 404 for a pool there isn't; 409 at another
/// revision; 409 `invalid_state` naming its members, then its live runs,
/// while it has any; then removed (a `remove` change row), and made again
/// under its name as a new pool, at the next generation.
#[tokio::test]
async fn a_pool_with_members_or_live_runs_stays_and_one_made_again_is_new() {
    let shared = hub();
    let (s, v) = call(&shared, "DELETE", "/api/v1/pools/mac", json!({ "command_id": cs::new_id(), "expected_revision": 1 })).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::NOT_FOUND, Some("not_found")));
    let (_, v) = call(&shared, "PUT", "/api/v1/pools/mac", json!({ "command_id": cs::new_id() })).await;
    assert_eq!(v["generation"], 1);
    let w = member(&shared, "mbp", &["mac"]);
    let run = placed_by(&shared, "mac");
    let (_, v) = call(&shared, "GET", "/api/v1/pools", Value::Null).await;
    assert_eq!(v["pools"][0]["members"], json!([{ "worker": w, "label": "mbp", "state": "active" }]));
    let (s, v) = call(&shared, "DELETE", "/api/v1/pools/mac", json!({ "command_id": cs::new_id(), "expected_revision": 9 })).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("stale_revision")));
    let (s, v) = call(&shared, "DELETE", "/api/v1/pools/mac", json!({ "command_id": cs::new_id(), "expected_revision": 1 })).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("invalid_state")));
    let msg = v["error"]["message"].as_str().unwrap();
    assert!(msg.contains("mbp") && msg.contains("D-12/r1"), "names its member and its run: {msg}");
    // Its member leaves (revoked); its run is still live.
    shared.lock().store.write(|tx| Ok(tx.conn().execute("UPDATE exec_workers SET state = 'revoked' WHERE worker_id = ?1", [w.hex()])?)).unwrap();
    let (s, v) = call(&shared, "DELETE", "/api/v1/pools/mac", json!({ "command_id": cs::new_id(), "expected_revision": 1 })).await;
    let msg = v["error"]["message"].as_str().unwrap();
    assert_eq!(s, StatusCode::CONFLICT);
    assert!(!msg.contains("mbp") && msg.contains("D-12/r1"), "{msg}");
    shared.lock().store.write(|tx| Ok(tx.conn().execute("UPDATE exec_runs SET status = 'ended' WHERE run_id = ?1", [run.hex()])?)).unwrap();
    let id = cs::new_id();
    let (s, v) = call(&shared, "DELETE", "/api/v1/pools/mac", json!({ "command_id": id, "expected_revision": 1 })).await;
    assert_eq!((s, v), (StatusCode::OK, json!({ "removed": "mac" })));
    let (s, v) = call(&shared, "DELETE", "/api/v1/pools/mac", json!({ "command_id": id, "expected_revision": 1 })).await;
    assert_eq!((s, v), (StatusCode::OK, json!({ "removed": "mac" })), "replayed");
    assert_eq!(changes(&shared, "pool:mac").last().unwrap().0, "remove");
    let (_, v) = call(&shared, "PUT", "/api/v1/pools/mac", json!({ "command_id": cs::new_id() })).await;
    assert_eq!((v["generation"].as_u64(), v["revision"].as_u64()), (Some(2), Some(1)), "a new pool under the old name");
}

#[test]
fn names_and_project_patterns_follow_the_rules() {
    for ok in ["mac", "gpu-2", "0", "a23456789012345678901234567890bc"] {
        assert!(name_ok(ok), "{ok}");
    }
    for bad in ["", "Mac", "-mac", "mac_pro", "yard:rex", "a234567890123456789012345678901bc"] {
        assert!(!name_ok(bad), "{bad}");
    }
    for ok in ["*", "captjt/*", "acme/api", "acme/my.repo"] {
        assert!(pattern_ok(ok), "{ok}");
    }
    for bad in ["", "captjt", "*/api", "acme/api/x", "acme/", "/api", "acme/a b"] {
        assert!(!pattern_ok(bad), "{bad}");
    }
    let p = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>();
    assert!(repo_allowed(&p(&["*"]), "acme/api"));
    assert!(repo_allowed(&p(&["acme/*"]), "Acme/API"), "without case");
    assert!(repo_allowed(&p(&["other/x", "acme/api"]), "acme/api"));
    assert!(!repo_allowed(&p(&["acme/*"]), "acmeco/api"));
    assert!(!repo_allowed(&p(&["acme/web"]), "acme/api"));
    assert!(!repo_allowed(&p(&[]), "acme/api"), "no pattern allows no repo");
}

/// Review r1 N6: a pool an unused invite names isn't removed (its worker
/// would enroll into nothing), until the invite expires; and a pool made
/// again under a name a live grant still names (left by an older build) is
/// refused, so it never takes that worker in unasked.
#[tokio::test]
async fn a_pool_an_invite_or_a_live_grant_names_is_kept_and_not_made_again() {
    let shared = hub();
    call(&shared, "PUT", "/api/v1/pools/gpu", json!({ "command_id": cs::new_id() })).await;
    let req: crate::control::enroll::InviteRequest = serde_json::from_value(json!({ "label": "mini", "grant": { "pools": ["gpu"] } })).unwrap();
    crate::control::enroll::invite(&shared, req).unwrap();
    let (s, v) = call(&shared, "DELETE", "/api/v1/pools/gpu", json!({ "command_id": cs::new_id(), "expected_revision": 1 })).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("invalid_state")));
    assert!(v["error"]["message"].as_str().unwrap().contains("mini"), "{v}");
    shared.lock().store.write(|tx| Ok(tx.conn().execute("UPDATE exec_invites SET expires_at = '2026-01-01T00:00:00.000Z'", [])?)).unwrap();
    let (s, _) = call(&shared, "DELETE", "/api/v1/pools/gpu", json!({ "command_id": cs::new_id(), "expected_revision": 1 })).await;
    assert_eq!(s, StatusCode::OK, "expired: it goes");
    // A live grant naming a pool there isn't (an older build's): no re-create under it.
    member(&shared, "mbp", &["mac"]);
    let (s, v) = call(&shared, "PUT", "/api/v1/pools/mac", json!({ "command_id": cs::new_id() })).await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("invalid_state")));
    assert!(v["error"]["message"].as_str().unwrap().contains("mbp"), "{v}");
}
