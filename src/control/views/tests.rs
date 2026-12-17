use super::*;
use crate::execution::ids::{AttemptRef, Id128, OfferId};
use crate::execution::transition::AttemptKind;
use rusqlite::params;

const AT: &str = "2026-12-13T10:00:00.000Z";
const NOW: &str = "2026-12-13T10:00:01.200Z";

fn wid(n: u8) -> WorkerId {
    WorkerId(Id128::from_bytes([n; 16]))
}

fn rid(n: u8) -> RunId {
    RunId(Id128::from_bytes([n; 16]))
}

/// The feed fixture's capabilities for mbp: a full `Capabilities` (r2-N7).
fn caps() -> serde_json::Value {
    let f: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/execution/v1/m3/feed.json")).unwrap()).unwrap();
    let items = f["snapshot"][0]["response"]["body"]["items"].as_array().unwrap();
    let mbp = items.iter().find(|i| i["subject"]["worker"] == "a3c5e7f9b1d3f5a7c9e1b3d5f7a9c1e3").expect("mbp's view");
    mbp["object"]["capabilities"].clone()
}

fn host(c: &Connection, w: WorkerId, label: &str, grant: &str, caps: Option<&str>) {
    c.execute(
        "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, capabilities, last_seen_at, created_at, updated_at)
         VALUES (?1, 'host', ?2, ?3, 1, 'active', ?4, ?5, ?6, ?6, ?6)",
        params![w.hex(), label, format!("ed25519:{}", w.hex().repeat(2)), grant, caps, AT],
    )
    .unwrap();
}

fn run_on(c: &Connection, run: RunId, docket: &str) {
    let spec = crate::execution::spec::RunSpec {
        v: 1,
        target: crate::execution::spec::Target::NewDocket,
        role: crate::execution::spec::RoleSpec { kind: crate::execution::spec::RoleKind::Agent, instance: None, label: None, round: None },
        agent: crate::execution::spec::AgentProfile { app: crate::execution::spec::AgentApp::ClaudeCode, model: None, effort: None },
        prompt: None,
        workspace: crate::execution::spec::WorkspaceSpec::Folder { path: "/Users/you/git/api".into() },
        placement: crate::execution::spec::Placement::Auto { requires: Default::default() },
        resources: crate::execution::spec::Resources { slots: 1 },
        priority: crate::execution::spec::Priority::Interactive,
        title: None,
    };
    let d = crate::execution::ids::Digest::of(b"x");
    cs::insert_run(
        c,
        &cs::NewRun {
            run_id: run,
            docket,
            spec: &spec,
            spec_bytes: "{}",
            spec_digest: &d,
            policy: "{}",
            principal: "owner",
            origin: "api",
            made_docket: false,
            parent_run: None,
            at: AT,
            project: None,
            origin_worker: None,
        },
    )
    .unwrap();
}

fn attempt_on(c: &Connection, run: RunId, w: WorkerId) {
    cs::insert_attempt(
        c,
        &cs::NewAttempt {
            run_id: run,
            n: 1,
            worker_id: w,
            kind: AttemptKind::Remote,
            phase: AttemptPhase::Running,
            offer_id: Some(OfferId(cs::new_id())),
            workspace_key: Some("folder:/Users/you/git/api"),
            placement: None,
            at: AT,
        },
    )
    .unwrap();
}

/// A link that answers for one worker.
struct OneLink(WorkerId, CapacityNow, LinkView);

impl LinkSource for OneLink {
    fn capacity(&self, w: WorkerId) -> Option<CapacityNow> {
        (w == self.0).then(|| self.1.clone())
    }

    fn link(&self, w: WorkerId) -> Option<LinkView> {
        (w == self.0).then(|| self.2.clone())
    }

    fn runtimes(&self, w: WorkerId) -> Option<Vec<RuntimeSeen>> {
        let caps: Capabilities = serde_json::from_value(caps()).unwrap();
        let mut cap = caps.runtimes[0].clone();
        cap.instance = "rex-seen".into();
        cap.create_idempotency = CreateIdempotency::ServerLifetime;
        (w == self.0).then(|| vec![RuntimeSeen { cap, coverage: Coverage::Partial { missing: vec!["s1".into()] } }])
    }
}

/// §23.2: every field present, `null` when unknown; the control plane's
/// own slot numbers over the worker's; an observation's age to `now`.
#[test]
fn a_worker_view_is_complete_with_the_control_planes_slots() {
    let s = crate::store::Store::in_memory().unwrap();
    let c = s.conn();
    let w = wid(0xa3);
    let grant = r#"{"revision":1,"projects":["acme/*"],"roles":["agent","reviewer"],"pools":["mac"],"max_slots":4,"trust":"owner"}"#;
    host(c, w, "mbp", grant, Some(&caps().to_string()));
    run_on(c, rid(1), "D-12");
    attempt_on(c, rid(1), w);
    cs::allocate(c, AttemptRef { run: rid(1), n: 1 }, &cs::slot_class(w), 1, "claimed", AT).unwrap();
    c.execute("UPDATE exec_workers SET obs_quality = 'current' WHERE worker_id = ?1", [w.hex()]).unwrap();

    // Before its first report since boot: no capacity, no link.
    let v = worker_view(c, w, &NoLinks, NOW).unwrap().unwrap();
    assert_eq!((v.label.as_str(), v.kind, v.state, v.enrollment, v.revision), ("mbp", WorkerKind::Host, WorkerState::Active, 1, 2), "the obs_quality change raised it");
    assert!(v.capacity.is_none() && v.link.is_none());
    assert_eq!((v.charged, v.slots), (1, Some(4)));
    assert_eq!(v.pools, ["mac"]);
    assert!(matches!(v.observation, Observation::Current { age_ms: 1200 }), "{:?}", v.observation);
    assert_eq!(v.capabilities.as_ref().map(|x| x.limits.slots), Some(4));
    assert_eq!(v.runtimes.len(), 1);
    // Its RuntimeCap creates with Rex's key (`server_lifetime`): the Api backend.
    assert_eq!((v.runtimes[0].backend.as_str(), v.runtimes[0].quarantined), ("api", false));
    assert_eq!(v.attempts.len(), 1);
    assert_eq!((v.attempts[0].alias.as_str(), v.attempts[0].phase, v.attempts[0].held), ("D-12/r1.1", AttemptPhase::Running, false));
    let json = serde_json::to_value(&v).unwrap();
    let keys: Vec<&str> = json.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "worker", "label", "kind", "state", "enrollment", "revision", "observation", "capacity", "charged", "slots", "capabilities", "grant", "pools", "runtimes", "link",
            "attempts", "quarantine_reason", "last_seen_at"
        ],
        "every field, in §23.2's order"
    );
    assert!(json["capacity"].is_null() && json["link"].is_null() && json["quarantine_reason"].is_null());
    let back: WorkerView = serde_json::from_value(json).unwrap();
    assert_eq!(back.worker, w);

    // With its link: the worker said 4 free and 1 unmanaged; the control plane charges 1.
    let link = LinkView {
        connection: 3,
        session_age_ms: 120_000,
        minor: 0,
        features: ["activation.exec_gate".to_string()].into(),
        commands_pending: 0,
        events_held: 0,
        streams_stopped: 0,
        inventory_rev: 41,
        last_register_at: Some(AT.into()),
    };
    let said = CapacityNow { slots_free: 4, slots_total: 4, unmanaged_agents: 1, disk_free_mb: 30_000, draining: false };
    let v = worker_view(c, w, &OneLink(w, said, link), NOW).unwrap().unwrap();
    // Its runtimes as the link's last inventory saw them (review r1, item 4).
    assert_eq!(v.runtimes.len(), 1);
    assert_eq!((v.runtimes[0].instance.as_str(), v.runtimes[0].backend.as_str()), ("rex-seen", "api"));
    assert!(matches!(&v.runtimes[0].coverage, Coverage::Partial { missing } if missing == &["s1".to_string()]));
    let cap = v.capacity.unwrap();
    assert_eq!((cap.slots_free, cap.slots_total, cap.unmanaged_agents, cap.disk_free_mb), (2, 4, 1, 30_000), "4 − 1 charged − 1 unmanaged");
    assert_eq!(v.link.map(|l| l.inventory_rev), Some(41));

    // Unreachable, then quarantined with its reason.
    c.execute("UPDATE exec_workers SET obs_quality = 'unreachable' WHERE worker_id = ?1", [w.hex()]).unwrap();
    assert!(matches!(worker_view(c, w, &NoLinks, NOW).unwrap().unwrap().observation, Observation::Unreachable { since } if since == AT));
    c.execute("UPDATE exec_workers SET state = 'quarantined' WHERE worker_id = ?1", [w.hex()]).unwrap();
    crate::control::enroll::audit(c, "control", "quarantine", &cs::worker_principal(w), Some("two machines register as this worker"), AT).unwrap();
    let v = worker_view(c, w, &NoLinks, NOW).unwrap().unwrap();
    assert_eq!(v.quarantine_reason.as_deref(), Some("two machines register as this worker"));
    assert!(v.runtimes.iter().all(|r| r.quarantined));
    assert!(worker_view(c, wid(9), &NoLinks, NOW).unwrap().is_none());
}

/// The embedded worker: current while it serves, unlimited slots, no link.
#[test]
fn the_embedded_worker_is_current_and_unlimited() {
    let s = crate::store::Store::in_memory().unwrap();
    let c = s.conn();
    let w = wid(5);
    cs::enroll_embedded(c, w, "studio", &format!("ed25519:{}", "ab".repeat(32)), AT).unwrap();
    let v = worker_view(c, w, &NoLinks, NOW).unwrap().unwrap();
    assert_eq!((v.kind, v.slots, v.charged), (WorkerKind::Embedded, None, 0));
    assert!(matches!(v.observation, Observation::Current { age_ms: 0 }));
    assert!(v.capabilities.is_none() && v.runtimes.is_empty() && v.link.is_none());
}

/// §18.7: 0 and `u32::MAX` are unlimited in either the grant or the
/// capabilities; otherwise the smaller wins.
#[test]
fn effective_slots_take_the_smaller_finite_limit() {
    let grant = |n: u32| Grant {
        revision: 1,
        projects: Default::default(),
        roles: Default::default(),
        pools: Default::default(),
        max_slots: n,
        trust: crate::execution::worker::TrustClass::Owner,
        labels: Default::default(),
    };
    let mut c: Capabilities = serde_json::from_value(caps()).unwrap();
    let mut with = |g: u32, cap: u32| {
        c.limits.slots = cap;
        effective_slots(&grant(g), Some(&c))
    };
    assert_eq!(with(4, 8), Some(4));
    assert_eq!(with(8, 2), Some(2));
    assert_eq!(with(0, 3), Some(3));
    assert_eq!(with(u32::MAX, 0), None);
    assert_eq!(with(5, u32::MAX), Some(5));
    assert_eq!(effective_slots(&grant(u32::MAX), None), None);
    assert_eq!(effective_slots(&grant(6), None), Some(6));
}

/// §19.6: a host pool with its members by grant (none revoked), and a
/// provider's pool from its offer, with the provider's grant.
#[test]
fn pools_list_host_pools_with_members_and_providers_offers() {
    let s = crate::store::Store::in_memory().unwrap();
    let c = s.conn();
    c.execute(
        "INSERT INTO exec_pools (name, description, projects, roles, generation, created_at, updated_at) VALUES ('mac', 'Macs', '[\"acme/*\"]', '[\"agent\"]', 3, ?1, ?1)",
        [AT],
    )
    .unwrap();
    host(c, wid(1), "mbp", r#"{"revision":1,"roles":["agent"],"pools":["mac"],"max_slots":4,"trust":"owner"}"#, None);
    host(c, wid(2), "mini", r#"{"revision":1,"roles":["agent"],"pools":["mac","gpu"],"max_slots":4,"trust":"owner"}"#, None);
    host(c, wid(3), "old", r#"{"revision":1,"roles":["agent"],"pools":["mac"],"max_slots":4,"trust":"owner"}"#, None);
    host(c, wid(4), "other", r#"{"revision":1,"roles":["agent"],"max_slots":4,"trust":"owner"}"#, None);
    c.execute("UPDATE exec_workers SET state = 'revoked' WHERE worker_id = ?1", [wid(3).hex()]).unwrap();
    c.execute("UPDATE exec_workers SET state = 'draining' WHERE worker_id = ?1", [wid(2).hex()]).unwrap();
    let mac = pool_view(c, "mac").unwrap().unwrap();
    assert_eq!((mac.kind, mac.generation, mac.revision, mac.description.as_deref()), (PoolKind::Host, 3, 1, Some("Macs")));
    assert_eq!(mac.projects, ["acme/*".to_string()].into());
    let m: Vec<(&str, WorkerState)> = mac.members.iter().map(|m| (m.label.as_str(), m.state)).collect();
    assert_eq!(m, [("mbp", WorkerState::Active), ("mini", WorkerState::Draining)]);

    let offer = serde_json::json!([{ "pool": "yard:rex-claude", "template": "rex-claude", "capabilities": caps(), "affinity": "docket", "max": 8 }]);
    c.execute(
        "INSERT INTO exec_providers (provider_id, kind, label, key, enrollment, state, grant_json, pools, created_at, updated_at)
         VALUES (?1, 'yard', 'yard', 'ed25519:00', 2, 'active', ?2, ?3, ?4, ?4)",
        params![
            "9a".repeat(16),
            r#"{"revision":1,"projects":["acme/api"],"roles":["reviewer"],"pools":["yard:rex-claude"],"max_slots":0,"trust":"sandbox"}"#,
            offer.to_string(),
            AT
        ],
    )
    .unwrap();
    let all = pools(c).unwrap();
    assert_eq!(all.iter().map(|p| (p.name.as_str(), p.kind)).collect::<Vec<_>>(), [("mac", PoolKind::Host), ("yard:rex-claude", PoolKind::Provider)]);
    let yard = pool_view(c, "yard:rex-claude").unwrap().unwrap();
    assert_eq!((yard.generation, yard.offer.as_ref().and_then(|o| o.max), yard.members.len()), (2, Some(8), 0));
    assert_eq!(yard.roles, [crate::execution::spec::RoleKind::Reviewer].into());
    assert!(pool_view(c, "gpu").unwrap().is_none(), "named by a grant, but nobody made it");
    // A view the feed serves decodes as clients read it.
    let back: PoolView = serde_json::from_value(serde_json::to_value(&yard).unwrap()).unwrap();
    assert_eq!(back.name, "yard:rex-claude");
}

/// The run object: `RunState` with `permitted`, as the owner API answers.
#[test]
fn a_run_object_is_its_state_and_whats_permitted() {
    let s = crate::store::Store::in_memory().unwrap();
    let c = s.conn();
    host(c, wid(1), "mbp", r#"{"revision":1,"roles":["agent"],"max_slots":4,"trust":"owner"}"#, None);
    run_on(c, rid(1), "D-12");
    let o = run_object(c, rid(1)).unwrap().unwrap();
    assert_eq!(o.permitted, ["cancel"]);
    let v = serde_json::to_value(&o).unwrap();
    assert_eq!((v["alias"].as_str(), v["project"].as_str(), v["priority"].as_str()), (Some("D-12/r1"), Some("folder:/Users/you/git/api"), Some("interactive")));
    assert_eq!(v["permitted"], serde_json::json!(["cancel"]));
    assert!(run_object(c, rid(2)).unwrap().is_none());
}

/// The docket hint (§21.1, as `m3/feed.json` gives it): its head is the
/// journal number of the docket's last entry, the number its change row
/// carries as its revision (review r1's nit), and its status.
#[test]
fn a_docket_hint_names_its_head_and_status() {
    let s = crate::store::Store::in_memory().unwrap();
    let c = s.conn();
    assert!(docket_hint(c, "D-1").unwrap().is_none());
    c.execute("INSERT INTO entries (docket, node, seq, id, chain, kind, at, keyid, envelope) VALUES ('D-1', '', 1, 'sha256:aa', '', 'open', ?1, 'k', '{}')", [AT]).unwrap();
    c.execute("INSERT INTO entries (docket, node, seq, id, chain, kind, at, keyid, envelope) VALUES ('D-1', '', 2, 'sha256:bb', '', 'note', ?1, 'k', '{}')", [AT]).unwrap();
    c.execute("INSERT INTO dockets (id, n, state) VALUES ('D-1', 1, '{\"status\":\"in_progress\"}')", []).unwrap();
    let journal: i64 = c.query_row("SELECT COALESCE(journal, seq) FROM entries WHERE docket = 'D-1' AND seq = 2", [], |r| r.get(0)).unwrap();
    let hint = docket_hint(c, "D-1").unwrap().unwrap();
    assert_eq!(hint, serde_json::json!({ "docket": "D-1", "head": journal, "status": "in_progress" }));
    let revision: i64 = c.query_row("SELECT revision FROM exec_changes WHERE subject = 'docket:D-1' ORDER BY seq DESC LIMIT 1", [], |r| r.get(0)).unwrap();
    assert_eq!(hint["head"], revision, "the change row's revision");
}

/// A pool's members are in worker-ID order, which a rename never moves
/// (the lead's call in M3-D's review r1; `m3/feed.json` lists them so).
#[test]
fn a_pools_members_are_in_worker_id_order() {
    let s = crate::store::Store::in_memory().unwrap();
    let c = s.conn();
    c.execute("INSERT INTO exec_pools (name, projects, roles, generation, created_at, updated_at) VALUES ('mac', '[]', '[]', 1, ?1, ?1)", [AT]).unwrap();
    let grant = r#"{"revision":1,"roles":["agent"],"pools":["mac"],"max_slots":4,"trust":"owner"}"#;
    host(c, wid(9), "alpha", grant, None);
    host(c, wid(1), "zulu", grant, None);
    let m: Vec<(WorkerId, String)> = pool_view(c, "mac").unwrap().unwrap().members.into_iter().map(|m| (m.worker, m.label)).collect();
    assert_eq!(m, [(wid(1), "zulu".to_string()), (wid(9), "alpha".to_string())]);
}

/// §26.6, §28.2: `run_object` includes admitted `results` (never late ones)
/// and `finish_requested_at`.
#[test]
fn run_object_includes_admitted_results_and_finish_requested_at() {
    let s = crate::store::Store::in_memory().unwrap();
    let c = s.conn();
    host(c, wid(1), "mbp", r#"{"revision":1,"roles":["reviewer"],"max_slots":4,"trust":"owner"}"#, None);
    let r = rid(5);
    run_on(c, r, "D-42");
    c.execute("UPDATE exec_runs SET finish_requested_at = ?2 WHERE run_id = ?1", params![r.hex(), AT]).unwrap();
    c.execute(
        "INSERT INTO exec_results (run_id, n, name, version, marker, files, disposition, at) VALUES
         (?1, 1, 'draft', 1, 'READY_TO_POST 2222222', '[{\"path\":\".tmp/rounds/2/review.json\",\"digest\":\"sha256:5c2c39fba90ca9abae3be623ec01bc967dc1d078b37be4af06dc788b384f5e30\",\"bytes\":101}]', 'admitted', ?2),
         (?1, 1, 'draft', 2, 'READY_TO_POST 3333333', '[]', 'late', ?2)",
        params![r.hex(), AT],
    )
    .unwrap();
    let o = run_object(c, r).unwrap().unwrap();
    assert_eq!(o.run.finish_requested_at.as_deref(), Some(AT));
    assert_eq!(o.run.results.len(), 1);
    assert_eq!(o.run.results[0].attempt, AttemptRef { run: r, n: 1 });
    assert_eq!(o.run.results[0].name, "draft");
    assert_eq!(o.run.results[0].version, 1);
    assert_eq!(o.run.results[0].files.len(), 1);
}

/// §25.3, §25.4, §25.9, r2-N2b: `effect_view` builds every field, computes
/// `permitted` per state/sends/absence, and resolves `acme/api#N` once a
/// `reviewers_request`'s `pr_create` parent confirms.
#[test]
fn effect_view_builds_fields_permitted_and_parent_target() {
    let s = crate::store::Store::in_memory().unwrap();
    let c = s.conn();
    let pr_id = EffectId(Id128::from_bytes([0x5f; 16]));
    let rev_id = EffectId(Id128::from_bytes([0xeb; 16]));
    let d1 = "sha256:fec2b2151c6e1d02eb51d310fcd29a0f6ffa209a7bbb1cf0b454c0c9c0099986";
    let d2 = "sha256:ba59659a5c3a2cd12623892968dbbaefa96f15c7fb8904fb2fe8dfdf5491ada9";

    c.execute(
        "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, revision, created_at, updated_at)
         VALUES (?1, 'build:D-40:open:pr:wh/D-40:v1', 'build', 'pr_create', 'D-40', 'acme/api', 'acme/api wh/D-40', ?2, 'proposed', 1, ?3, ?3)",
        params![pr_id.hex(), d1, AT],
    )
    .unwrap();
    c.execute(
        "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, parent, revision, created_at, updated_at)
         VALUES (?1, 'build:D-40:open:rerequest:v1', 'build', 'reviewers_request', 'D-40', 'acme/api', 'acme/api (the PR its parent opens)', ?2, 'authorized', ?3, 1, ?4, ?4)",
        params![rev_id.hex(), d2, pr_id.hex(), AT],
    )
    .unwrap();

    // Before parent confirms: reviewers_request keeps placeholder target; proposed permits authorize + deny.
    let v_pr = effect_view(c, pr_id).unwrap().unwrap();
    assert_eq!(v_pr.permitted, ["authorize", "deny"]);
    let v_rev = effect_view(c, rev_id).unwrap().unwrap();
    assert_eq!(v_rev.target, "acme/api (the PR its parent opens)");
    assert_eq!(v_rev.permitted, ["deny"]);

    // Set next_at on the Authorized child (must be kept, e.g. E7d Retry-After)
    // and add an Unknown child with a future next_at (must be cleared on parent confirm).
    let auth_next = "2026-12-13T12:05:00.000Z";
    c.execute("UPDATE exec_effects SET next_at = ?2 WHERE effect_id = ?1", params![rev_id.hex(), auth_next]).unwrap();
    let rev_unk_id = EffectId(Id128::from_bytes([0x84; 16]));
    c.execute(
        "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, parent, next_at, revision, created_at, updated_at)
         VALUES (?1, 'build:D-40:open:rerequest-unk:v1', 'build', 'reviewers_request', 'D-40', 'acme/api', 'acme/api (the PR its parent opens)', ?2, 'unknown', ?3, ?4, 1, ?5, ?5)",
        params![rev_unk_id.hex(), d2, pr_id.hex(), auth_next, AT],
    )
    .unwrap();

    // Parent confirms with PR #88: effect_view reads only the stored target (r1-S5);
    // calling `control::store::resolve_children` in the confirming transaction updates
    // the child's stored target, raises its revision, and writes a change row.
    let receipt = r#"{"kind":"pr","number":88,"url":"https://github.com/acme/api/pull/88","reused":false}"#;
    c.execute("UPDATE exec_effects SET state = 'confirmed', receipt = ?2, revision = 2 WHERE effect_id = ?1", params![pr_id.hex(), receipt]).unwrap();
    let v_pr = effect_view(c, pr_id).unwrap().unwrap();
    assert!(v_pr.permitted.is_empty());
    let v_rev_before = effect_view(c, rev_id).unwrap().unwrap();
    assert_eq!(v_rev_before.target, "acme/api (the PR its parent opens)", "r1-S5: effect_view must not resolve parent target at read time");
    let seq_before: i64 = c.query_row("SELECT COALESCE(MAX(seq), 0) FROM exec_changes", [], |r| r.get(0)).unwrap();
    assert_eq!(cs::resolve_children(c, pr_id, AT).unwrap(), 2);
    let v_rev = effect_view(c, rev_id).unwrap().unwrap();
    assert_eq!(v_rev.target, "acme/api#88");
    assert_eq!(v_rev.revision, 2);
    let auth_next_after: Option<String> = c.query_row("SELECT next_at FROM exec_effects WHERE effect_id = ?1", [rev_id.hex()], |r| r.get(0)).unwrap();
    assert_eq!(auth_next_after.as_deref(), Some(auth_next), "resolve_children must keep Authorized next_at (e.g. Retry-After)");
    let unk_next_after: Option<String> = c.query_row("SELECT next_at FROM exec_effects WHERE effect_id = ?1", [rev_unk_id.hex()], |r| r.get(0)).unwrap();
    assert_eq!(unk_next_after, None, "resolve_children must clear Unknown child next_at on parent confirm");
    let changed: Vec<(String, i64)> = {
        let mut st = c.prepare("SELECT subject, revision FROM exec_changes WHERE seq > ?1 ORDER BY seq ASC").unwrap();
        st.query_map([seq_before], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
    };
    assert_eq!(changed, [(format!("effect:{rev_id}"), 2), (format!("effect:{rev_unk_id}"), 2)]);
    // Idempotent: calling resolve_children again changes nothing.
    assert_eq!(cs::resolve_children(c, pr_id, AT).unwrap(), 0);

    // E3: deny is permitted on Authorized only when sends == 0 ("not yet sent").
    assert_eq!(effect_permitted(EffectState::Authorized, 0, None), ["deny"]);
    assert!(effect_permitted(EffectState::Authorized, 1, None).is_empty(), "Authorized with sends > 0 must not permit deny");
    // E14 (r2-N2, r1-S4): Unknown below MAX_SENDS permits resolve + lookup;
    // at MAX_SENDS it adds retry only when `absence_proved_at` is set (absent_at alone is not enough).
    assert_eq!(effect_permitted(EffectState::Unknown, 1, None), ["resolve", "lookup"]);
    assert_eq!(effect_permitted(EffectState::Unknown, MAX_SENDS, None), ["resolve", "lookup"]);
    assert_eq!(effect_permitted(EffectState::Unknown, MAX_SENDS, Some(AT)), ["resolve", "lookup", "retry"]);
    assert_eq!(effect_permitted(EffectState::Failed, 1, None), ["retry"]);
    assert_eq!(effect_permitted(EffectState::Invalidated, 1, None), ["retry"]);
    // Verify effect_view reads `absence_proved_at` (not `absent_at`) for E14 retry.
    let unk_id = EffectId(Id128::from_bytes([0x83; 16]));
    c.execute(
        "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, sends, absent_at, revision, created_at, updated_at)
         VALUES (?1, 'review:acme/api#61:r2:reply:9001:v1', 'review', 'comment_reply', 'D-42', 'acme/api', 'acme/api#61', ?2, 'unknown', ?3, ?4, 1, ?4, ?4)",
        params![unk_id.hex(), d2, MAX_SENDS, AT],
    )
    .unwrap();
    assert_eq!(effect_view(c, unk_id).unwrap().unwrap().permitted, ["resolve", "lookup"], "absent_at alone does not permit E14 retry");
    c.execute("UPDATE exec_effects SET absence_proved_at = ?2, revision = 2, updated_at = ?2 WHERE effect_id = ?1", params![unk_id.hex(), AT]).unwrap();
    assert_eq!(effect_view(c, unk_id).unwrap().unwrap().permitted, ["resolve", "lookup", "retry"], "absence_proved_at permits E14 retry");
    assert!(effect_view(c, EffectId(Id128::from_bytes([0x99; 16]))).unwrap().is_none());
}

/// §26.5, §28.4: `lineage_view` joins worker label, `last_writer`, and the
/// verified checkpoint summary with `excluded` read from the manifest blob.
#[test]
fn lineage_view_joins_worker_and_checkpoint_exclusions() {
    let s = crate::store::Store::in_memory().unwrap();
    let c = s.conn();
    let w = wid(0xa3);
    host(c, w, "mbp", r#"{"revision":1,"roles":["builder"],"max_slots":4,"trust":"owner"}"#, None);

    let f: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/execution/v1/m4/checkpoint.json")).unwrap()).unwrap();
    let cp_bytes = f["checkpoint_bytes"].as_str().unwrap();
    let cp_digest = f["checkpoint_digest"].as_str().unwrap();
    let cp_hex = crate::execution::ids::Digest::parse(cp_digest).unwrap().hex().to_string();
    let tip = f["checkpoint"]["tip"].as_str().unwrap();
    let tree = f["checkpoint"]["tree"].as_str().unwrap();
    let run_id = f["checkpoint"]["creator"]["run"].as_str().unwrap();

    // r1-S2 (probe P2): real blob store keys blobs by bare hex (`d.hex()`), as `worker_api::blob_put` writes them.
    c.execute("INSERT INTO blobs (digest, size, bytes, added_at) VALUES (?1, ?2, ?3, ?4)", params![cp_hex, cp_bytes.len() as i64, cp_bytes.as_bytes(), AT]).unwrap();
    c.execute(
        "INSERT INTO exec_lineages (lineage, repo, docket, worker_id, generation, checkpoint, last_writer_run, last_writer_n, writer_seq, state, revision, created_at, updated_at)
         VALUES ('build:D-40', 'acme/api', 'D-40', ?1, 1, ?2, ?3, 1, 3, 'live', 4, ?4, ?4)",
        params![w.hex(), cp_digest, run_id, AT],
    )
    .unwrap();
    c.execute(
        "INSERT INTO exec_checkpoints (digest, lineage, generation, run_id, n, worker_id, tip, tree, state, at)
         VALUES (?1, 'build:D-40', 1, ?2, 1, ?3, ?4, ?5, 'verified', ?6)",
        params![cp_digest, run_id, w.hex(), tip, tree, AT],
    )
    .unwrap();

    let lv = lineage_view(c, "build:D-40").unwrap().unwrap();
    assert_eq!(lv.lineage, "build:D-40");
    assert_eq!(lv.worker, Some(w));
    assert_eq!(lv.label.as_deref(), Some("mbp"));
    assert_eq!(lv.generation, 1);
    assert_eq!(lv.state, LineageState::Live);
    assert_eq!(lv.last_writer, Some(AttemptRef { run: RunId::parse(run_id).unwrap(), n: 1 }));
    let cp = lv.checkpoint.expect("checkpoint summary");
    assert_eq!(cp.digest.as_str(), cp_digest);
    assert_eq!(cp.tip.as_str(), tip);
    assert_eq!(cp.tree.as_str(), tree);
    assert_eq!(cp.excluded.len(), 2, "exclusions read from checkpoint blob");
    assert_eq!(cp.excluded[0].path, ".env");
    assert_eq!(cp.excluded[1].path, "vendor/model.bin");
    // r1: `LineageCheckpoint.excluded` is always serialized, even when empty (§28.4).
    let mut empty_cp = cp.clone();
    empty_cp.excluded.clear();
    let serialized = serde_json::to_value(&empty_cp).unwrap();
    assert_eq!(serialized.get("excluded"), Some(&serde_json::json!([])), "excluded must always serialize");
    assert!(lineage_view(c, "build:D-999").unwrap().is_none());

    // r1-S2: corrupt or missing manifest blob surfaces an error instead of hiding exclusions as [].
    c.execute("UPDATE blobs SET bytes = ?2 WHERE digest = ?1", params![cp_hex, b"not json".as_slice()]).unwrap();
    assert!(lineage_view(c, "build:D-40").is_err(), "corrupt manifest blob must surface an error");
    c.execute("DELETE FROM blobs WHERE digest = ?1", [&cp_hex]).unwrap();
    assert!(lineage_view(c, "build:D-40").is_err(), "missing manifest blob must surface an error");
}

/// r2-nits: a malformed child payload in `resolve_children` does not fail the
/// parent's confirm; that child is marked with `reason` + `detail`, and valid
/// sibling children still resolve.
#[test]
fn r2_nit4_resolve_children_marks_malformed_child_and_confirms_siblings() {
    let s = crate::store::Store::in_memory().unwrap();
    let c = s.conn();
    let pr_id = EffectId(Id128::from_bytes([0x61; 16]));
    let bad_id = EffectId(Id128::from_bytes([0x62; 16]));
    let good_id = EffectId(Id128::from_bytes([0x63; 16]));

    let bad_bytes = b"{not valid payload json";
    let bad_digest = crate::execution::ids::Digest::of(bad_bytes);
    let good_payload = crate::execution::effect::Payload::ReviewersRequest {
        repo: "acme/api".into(),
        pr: crate::execution::effect::PrRef::Parent(crate::execution::effect::ParentRef { from_parent: crate::execution::effect::ParentField::PrNumber }),
        reviewers: vec!["alice".into()],
    };
    let good_bytes = serde_json::to_vec(&good_payload).unwrap();
    let good_digest = crate::execution::ids::Digest::of(&good_bytes);
    let pr_digest = crate::execution::ids::Digest::of(b"{}");

    c.execute("INSERT INTO blobs (digest, size, bytes, added_at) VALUES (?1, ?2, ?3, ?4)", params![bad_digest.hex(), bad_bytes.len() as i64, bad_bytes.as_slice(), AT]).unwrap();
    c.execute("INSERT INTO blobs (digest, size, bytes, added_at) VALUES (?1, ?2, ?3, ?4)", params![good_digest.hex(), good_bytes.len() as i64, good_bytes.as_slice(), AT]).unwrap();

    let receipt = r#"{"kind":"pr","number":88,"url":"https://github.com/acme/api/pull/88","reused":false}"#;
    c.execute(
        "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, receipt, revision, created_at, updated_at)
         VALUES (?1, 'build:D-50:open:pr:wh/D-50:v1', 'build', 'pr_create', 'D-50', 'acme/api', 'acme/api wh/D-50', ?2, 'confirmed', ?3, 2, ?4, ?4)",
        params![pr_id.hex(), pr_digest.as_str(), receipt, AT],
    )
    .unwrap();
    c.execute(
        "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, parent, revision, created_at, updated_at)
         VALUES (?1, 'build:D-50:open:rerequest:bad:v1', 'build', 'reviewers_request', 'D-50', 'acme/api', 'acme/api (the PR its parent opens)', ?2, 'authorized', ?3, 1, ?4, ?4)",
        params![bad_id.hex(), bad_digest.as_str(), pr_id.hex(), AT],
    )
    .unwrap();
    c.execute(
        "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, parent, revision, created_at, updated_at)
         VALUES (?1, 'build:D-50:open:rerequest:good:v1', 'build', 'reviewers_request', 'D-50', 'acme/api', 'acme/api (the PR its parent opens)', ?2, 'authorized', ?3, 1, ?4, ?4)",
        params![good_id.hex(), good_digest.as_str(), pr_id.hex(), AT],
    )
    .unwrap();

    // Must not fail the parent's confirm.
    let updated = cs::resolve_children(c, pr_id, AT).expect("malformed child must not error out resolve_children");
    assert_eq!(updated, 1, "valid sibling still resolved");

    let good = effect_view(c, good_id).unwrap().unwrap();
    assert_eq!(good.target, "acme/api#88");
    assert_eq!(good.revision, 2);

    let bad = effect_view(c, bad_id).unwrap().unwrap();
    assert_eq!(bad.target, "acme/api (the PR its parent opens)");
    assert_eq!(bad.reason, Some(crate::execution::codes::ReasonCode::InvalidInput));
    assert!(bad.detail.as_deref().is_some_and(|d| d.contains("malformed payload")), "detail should describe malformed payload: {:?}", bad.detail);
    assert_eq!(bad.revision, 2);
}
