//! Placement's routes: `m3/targets.json`, and the explanation at each stage.

use super::*;
use crate::scheduler::Fair;

/// `m3/targets.json`: where a new run on D-62 can go, read with
/// placement.json's snapshot after its pass. D-62's last run asked for
/// `auto`, so the picker starts there.
#[test]
fn targets_json_is_the_snapshot_after_the_pass() {
    let p = crate::scheduler::fixtures::load("placement.json");
    let snap = crate::scheduler::fixtures::snapshot(&p["given"]["snapshot"]);
    let demand = crate::scheduler::fixtures::demand(&p["given"]["demand"]);
    let plan = scheduler::plan(&snap, &demand, &Fair::default());
    let after = scheduler::after(&snap, &plan);
    let want = crate::scheduler::fixtures::load("targets.json");
    let d62 = demand.iter().find(|d| d.docket == "D-62").unwrap();
    let got = targets(&after, Some(&d62.spec.placement), false);
    let mut got_json = serde_json::to_value(&got).unwrap();
    // S-180 PR 4a adds `pool_kind: "host"` to host pools while preserving every M3 field.
    let mac = got_json["targets"].as_array().unwrap().iter().find(|t| t["pool"] == "mac").expect("mac host pool");
    assert_eq!(mac["pool_kind"], "host");
    for t in got_json["targets"].as_array_mut().unwrap() {
        if t["pool_kind"] == "host" {
            t.as_object_mut().unwrap().remove("pool_kind");
        }
    }
    assert_eq!(got_json, want["response"]["body"]);
    // No run on the docket yet: a folder's is this device, anything else auto.
    assert!(matches!(targets(&after, None, true).default, PlacementDefault::Worker { worker } if Some(worker) == after.embedded));
    assert!(matches!(targets(&after, None, false).default, PlacementDefault::Auto));
}

#[tokio::test]
async fn s141_t23_refs_repos_and_git_ref_resolution() {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let tmp = std::env::temp_dir().join(format!("wh-t23-refs-{}", crate::control::store::new_id().hex()));
    let state_dir = tmp.join("state");
    let cfg_dir = tmp.join("config");
    let settings_path = tmp.join("settings.json");
    let build_lua = cfg_dir.join("build.lua");
    let repo_dir = tmp.join("repos/api");
    let mirror_dir = state_dir.join("mirrors/acme/mirror-only.git");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::create_dir_all(mirror_dir.parent().unwrap()).unwrap();
    std::fs::write(&settings_path, "{}").unwrap();

    let git = |dir: &FsPath, args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .envs(crate::paths::test_git_env())
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    git(&repo_dir, &["init", "-b", "main"]);
    git(&repo_dir, &["config", "user.name", "Test"]);
    git(&repo_dir, &["config", "user.email", "test@example.com"]);
    std::fs::write(repo_dir.join("README.md"), "hello\n").unwrap();
    git(&repo_dir, &["add", "README.md"]);
    git(&repo_dir, &["commit", "-m", "initial"]);
    let sha_main = git(&repo_dir, &["rev-parse", "HEAD"]);

    git(&repo_dir, &["checkout", "-b", "feat/x"]);
    std::fs::write(repo_dir.join("feature.txt"), "feature\n").unwrap();
    git(&repo_dir, &["add", "feature.txt"]);
    git(&repo_dir, &["commit", "-m", "feat"]);
    let sha_feat = git(&repo_dir, &["rev-parse", "HEAD"]);
    git(&repo_dir, &["checkout", "main"]);

    // Clone a bare publisher mirror for `acme/mirror-only`.
    let out = std::process::Command::new("git")
        .args(["clone", "--bare", repo_dir.to_str().unwrap(), mirror_dir.to_str().unwrap()])
        .envs(crate::paths::test_git_env())
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .expect("git clone --bare");
    assert!(out.status.success(), "clone --bare: {}", String::from_utf8_lossy(&out.stderr));

    std::fs::write(&build_lua, format!("return {{\n  repos = {{\n    [\"acme/api\"] = {{ checkout = {:?}, base = \"main\" }},\n  }},\n}}\n", repo_dir.to_str().unwrap())).unwrap();

    let _env = crate::settings::EnvGuard::set(&[
        ("WH_STATE", Some(state_dir.as_path())),
        ("WH_CONFIG", Some(cfg_dir.as_path())),
        ("WH_SETTINGS", Some(settings_path.as_path())),
        ("WH_BUILD_CONFIG", Some(build_lua.as_path())),
    ]);

    let core = crate::hub::test_core();
    let remote_w = crate::execution::ids::WorkerId(cs::new_id());
    let caps = crate::execution::worker::Capabilities {
        protocol: crate::execution::worker::ProtocolRange { major: 1, minor_min: 1, minor_max: 1 },
        features: BTreeSet::new(),
        os: "macos".into(),
        arch: "aarch64".into(),
        runtimes: vec![crate::execution::worker::RuntimeCap {
            kind: crate::execution::worker::RuntimeKind::Rex,
            version: "1.0.0".into(),
            instance: "rex-remote-1".into(),
            boot: "boot-1".into(),
            create_idempotency: crate::execution::worker::CreateIdempotency::ServerLifetime,
            coverage: true,
            input: crate::execution::worker::InputCaps { readiness: true, paste: true, keys: true, answers: vec![crate::execution::spec::AgentApp::ClaudeCode] },
        }],
        agents: vec![crate::execution::worker::AgentCap { app: crate::execution::spec::AgentApp::ClaudeCode, version: None, hooks: true, models: Vec::new() }],
        tools: BTreeSet::new(),
        workspace: crate::execution::worker::WorkspaceCaps {
            folder: true,
            modes: BTreeSet::from([crate::execution::spec::IsolationMode::Isolated]),
            local_clone: true,
            bundles: true,
            repos: BTreeSet::from(["acme/api".into(), "acme/worker-only".into()]),
        },
        limits: crate::execution::worker::Limits { slots: 4, disk_free_mb: 10_000, max_bundle_mb: 50 },
        ephemeral: false,
    };
    let grant = crate::execution::worker::Grant {
        revision: 1,
        projects: BTreeSet::from(["*/*".into()]),
        roles: BTreeSet::from([crate::execution::spec::RoleKind::Agent]),
        pools: BTreeSet::new(),
        max_slots: 4,
        trust: crate::execution::worker::TrustClass::Owner,
        labels: BTreeSet::new(),
    };
    core.store
        .conn()
        .execute(
            "INSERT INTO exec_workers (worker_id, kind, label, enrollment, state, grant_json, capabilities, created_at, updated_at) VALUES (?1, 'host', 'remote-mac', 1, 'active', ?2, ?3, '2026-12-20T00:00:00.000Z', '2026-12-20T00:00:00.000Z')",
            params![remote_w.hex(), serde_json::to_string(&grant).unwrap(), serde_json::to_string(&caps).unwrap()],
        )
        .unwrap();

    let shared = Shared::new(core);
    let app = routes().merge(crate::control::api::routes()).with_state(shared.clone());

    let get = |app: &Router, uri: &str| {
        let app = app.clone();
        let uri = uri.to_string();
        async move {
            let res = app.oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap()).await.unwrap();
            let st = res.status();
            let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
            (st, serde_json::from_slice::<serde_json::Value>(&bytes).unwrap())
        }
    };
    let post = |app: &Router, uri: &str, body: serde_json::Value| {
        let app = app.clone();
        let uri = uri.to_string();
        async move {
            let res = app.oneshot(Request::builder().method("POST").uri(uri).header("content-type", "application/json").body(Body::from(body.to_string())).unwrap()).await.unwrap();
            let st = res.status();
            let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
            (st, serde_json::from_slice::<serde_json::Value>(&bytes).unwrap())
        }
    };

    // 1. GET /api/v1/placement/repos lists configured, mirror, and worker repos.
    let (st, repos_v) = get(&app, "/api/v1/placement/repos").await;
    assert_eq!(st, StatusCode::OK, "{repos_v}");
    let repos = repos_v["repos"].as_array().unwrap();
    let find_repo = |name: &str| repos.iter().find(|r| r["repo"] == name).unwrap_or_else(|| panic!("missing {name} in {repos_v}"));
    let api_r = find_repo("acme/api");
    assert_eq!(api_r["configured"], true);
    assert_eq!(api_r["mirror"], false);
    assert_eq!(api_r["workers"], json!(["remote-mac"]));
    assert_eq!(api_r["default_branch"], "main");
    let mir_r = find_repo("acme/mirror-only");
    assert_eq!(mir_r["configured"], false);
    assert_eq!(mir_r["mirror"], true);
    assert_eq!(mir_r["workers"], json!([]));
    assert_eq!(mir_r["default_branch"], "main");
    let wrk_r = find_repo("acme/worker-only");
    assert_eq!(wrk_r["configured"], false);
    assert_eq!(wrk_r["mirror"], false);
    assert_eq!(wrk_r["workers"], json!(["remote-mac"]));

    // 2. GET /api/v1/placement/refs resolves configured checkout (default branch first) & publisher mirror.
    let (st, refs_v) = get(&app, "/api/v1/placement/refs?repo=acme/api").await;
    assert_eq!(st, StatusCode::OK, "{refs_v}");
    assert_eq!(refs_v["repo"], "acme/api");
    assert_eq!(refs_v["default_branch"], "main");
    assert_eq!(refs_v["head"], sha_main);
    let branches = refs_v["branches"].as_array().unwrap();
    assert_eq!(branches.len(), 2, "{refs_v}");
    assert_eq!(branches[0]["name"], "main");
    assert_eq!(branches[0]["head"], sha_main);
    assert_eq!(branches[1]["name"], "feat/x");
    assert_eq!(branches[1]["head"], sha_feat);

    let (st, mir_refs) = get(&app, "/api/v1/placement/refs?repo=acme/mirror-only").await;
    assert_eq!(st, StatusCode::OK, "{mir_refs}");
    assert_eq!(mir_refs["default_branch"], "main");
    assert_eq!(mir_refs["head"], sha_main);
    assert_eq!(mir_refs["branches"].as_array().unwrap().len(), 2);

    // Missing repo -> 404, invalid slug -> 400.
    let (st, _) = get(&app, "/api/v1/placement/refs?repo=acme/missing").await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _) = get(&app, "/api/v1/placement/refs?repo=not-a-slug").await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // 3. POST /api/v1/placement/preview with `ref` (no `head`) succeeds!
    let preview_body = json!({
        "spec": {
            "v": 1,
            "target": { "kind": "new_docket" },
            "role": { "kind": "agent" },
            "agent": { "app": "claude" },
            "workspace": { "kind": "git", "repo": "acme/api", "ref": "feat/x", "mode": "isolated" },
            "placement": { "mode": "auto" }
        }
    });
    let (st, pv) = post(&app, "/api/v1/placement/preview", preview_body).await;
    assert_eq!(st, StatusCode::OK, "{pv}");

    // 4. POST /api/v1/runs with `"ref": "feat/x"` (no `head`) resolves to `sha_feat`.
    let run_req = |req_id: &str, ws: serde_json::Value| {
        json!({
            "v": 1,
            "request_id": req_id,
            "spec": {
                "v": 1,
                "target": { "kind": "new_docket" },
                "role": { "kind": "agent" },
                "agent": { "app": "claude" },
                "workspace": ws,
                "placement": { "mode": "pin", "worker": remote_w.hex() }
            }
        })
    };
    let (st, r1) = post(&app, "/api/v1/runs", run_req("a1000000000000000000000000000001", json!({ "kind": "git", "repo": "acme/api", "ref": "feat/x", "mode": "isolated" }))).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{r1}");
    let r1_id = RunId::parse(r1["run"]["run"].as_str().unwrap()).unwrap();
    let r1_row = cs::run(shared.lock().store.conn(), r1_id).unwrap().unwrap();
    let r1_spec: RunSpec = serde_json::from_str(&r1_row.spec).unwrap();
    assert!(
        matches!(&r1_spec.workspace, crate::execution::spec::WorkspaceSpec::Git { head, .. } if head.as_str() == sha_feat),
        "expected resolved sha_feat {sha_feat}, got {:?}",
        r1_spec.workspace
    );

    // 5. POST /api/v1/runs with empty `head: ""` and no `ref` resolves to default branch `main`.
    let (st, r2) = post(&app, "/api/v1/runs", run_req("a1000000000000000000000000000002", json!({ "kind": "git", "repo": "acme/api", "head": "", "mode": "isolated" }))).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{r2}");
    let r2_id = RunId::parse(r2["run"]["run"].as_str().unwrap()).unwrap();
    let r2_row = cs::run(shared.lock().store.conn(), r2_id).unwrap().unwrap();
    let r2_spec: RunSpec = serde_json::from_str(&r2_row.spec).unwrap();
    assert!(
        matches!(&r2_spec.workspace, crate::execution::spec::WorkspaceSpec::Git { head, .. } if head.as_str() == sha_main),
        "expected default main {sha_main}, got {:?}",
        r2_spec.workspace
    );

    // 6. Unknown `ref` returns 422 `invalid_spec`.
    let (st, err_v) =
        post(&app, "/api/v1/runs", run_req("a1000000000000000000000000000003", json!({ "kind": "git", "repo": "acme/api", "ref": "does-not-exist", "mode": "isolated" }))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{err_v}");
    assert_eq!(err_v["error"]["code"], "invalid_spec");

    // 7. Backwards compatibility: explicit `head` on a repo with no local clone/mirror still succeeds without touching git.
    let (st, r3) =
        post(&app, "/api/v1/runs", run_req("a1000000000000000000000000000004", json!({ "kind": "git", "repo": "acme/worker-only", "head": sha_main, "mode": "isolated" }))).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{r3}");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn s180_pr4_enriched_placement_targets_contract() {
    use crate::execution::ids::ProviderId;
    use crate::execution::wire::PoolOffer;
    use crate::execution::worker::{Affinity, Capabilities, Grant, Limits, ProtocolRange, TrustClass, WorkspaceCaps};
    use crate::scheduler::{HostPool, PoolCandidate, Snapshot, Tuning};

    let prov = ProviderId(cs::new_id());
    let base_caps = Capabilities {
        protocol: ProtocolRange { major: 1, minor_min: 0, minor_max: 1 },
        features: BTreeSet::new(),
        os: "linux".into(),
        arch: "aarch64".into(),
        agents: vec![],
        tools: ["git".into(), "gvisor".into()].into(),
        workspace: WorkspaceCaps { folder: false, modes: BTreeSet::new(), local_clone: false, bundles: true, repos: BTreeSet::new() },
        ephemeral: true,
        runtimes: vec![],
        limits: Limits { slots: 1, disk_free_mb: 32_768, max_bundle_mb: 128 },
    };
    let grant = Grant {
        revision: 1,
        projects: BTreeSet::new(),
        roles: BTreeSet::new(),
        pools: ["gke-us:review-claude".into(), "gke-us:build-claude".into()].into(),
        max_slots: 0,
        trust: TrustClass::Sandbox,
        labels: BTreeSet::new(),
    };
    let mut host_pools = BTreeMap::new();
    host_pools.insert("mac".into(), HostPool { name: "mac".into(), generation: 1, revision: 1, projects: BTreeSet::new(), roles: BTreeSet::new() });
    let mut snap = Snapshot {
        embedded: None,
        workers: vec![],
        pools: vec![
            PoolCandidate {
                provider: prov,
                label: "gke-us".into(),
                pool: "gke-us:review-claude".into(),
                state: WorkerState::Active,
                reachable: true,
                grant: grant.clone(),
                offer: PoolOffer {
                    pool: "gke-us:review-claude".into(),
                    template: "review-claude".into(),
                    capabilities: base_caps.clone(),
                    affinity: Affinity::Docket,
                    max: Some(6),
                    egress_profile: Some("review".into()),
                    isolation: Some("gvisor".into()),
                },
                charged: 2,
                preparing: 0,
            },
            PoolCandidate {
                provider: prov,
                label: "gke-us".into(),
                pool: "gke-us:build-claude".into(),
                state: WorkerState::Active,
                reachable: true,
                grant,
                offer: PoolOffer {
                    pool: "gke-us:build-claude".into(),
                    template: "build-claude".into(),
                    capabilities: base_caps,
                    affinity: Affinity::Docket,
                    max: None,
                    egress_profile: Some("build".into()),
                    isolation: None, // falls back to "gvisor" in capabilities.tools
                },
                charged: 1,
                preparing: 0,
            },
        ],
        host_pools,
        accounts: vec![],
        runtimes: BTreeMap::new(),
        hosts: BTreeMap::new(),
        active: BTreeMap::new(),
        locked: BTreeSet::new(),
        auto_pools: BTreeSet::new(),
        tuning: Tuning {
            interactive_reserve: 1,
            max_offers_per_pass: 16,
            max_preparing: 8,
            normal_ages_ms: 60_000,
            background_ages_ms: 300_000,
            project_max_active: None,
            min_disk_mb: 1024,
            declined_for_ms: 60_000,
        },
    };

    // 1. No auto_pools, no host workers -> Auto unreachable, standard note, auto_pools omitted.
    let v_no_auto = serde_json::to_value(targets(&snap, None, false)).unwrap();
    let auto0 = &v_no_auto["targets"][0];
    assert_eq!(auto0["kind"], "auto");
    assert_eq!(auto0["reachable"], false);
    assert_eq!(auto0["note"], "the best worker for each run");
    assert!(auto0.get("auto_pools").is_none());

    // 2. Opt in `gke-us:review-claude` -> Auto reachable via sandbox pool, updated note, auto_pools present!
    snap.auto_pools.insert("gke-us:review-claude".into());
    let v = serde_json::to_value(targets(&snap, None, false)).unwrap();
    let list = v["targets"].as_array().unwrap();
    assert_eq!(list[0]["kind"], "auto");
    assert_eq!(list[0]["reachable"], true);
    assert_eq!(list[0]["note"], "the best worker for each run (includes sandbox pools)");
    assert_eq!(list[0]["auto_pools"], json!(["gke-us:review-claude"]));

    let host_pool = list.iter().find(|t| t["pool"] == "mac").unwrap();
    assert_eq!(host_pool["pool_kind"], "host");
    assert!(host_pool.get("provider_label").is_none());
    assert!(host_pool.get("active_sandboxes").is_none());

    let review_pool = list.iter().find(|t| t["pool"] == "gke-us:review-claude").unwrap();
    assert_eq!(review_pool["pool_kind"], "provider");
    assert_eq!(review_pool["provider_label"], "gke-us");
    assert_eq!(review_pool["isolation"], "gvisor");
    assert_eq!(review_pool["egress_profile"], "review");
    assert_eq!(review_pool["active_sandboxes"], 2);
    assert_eq!(review_pool["max_sandboxes"], 6);
    assert_eq!(review_pool["auto_eligible"], true);
    assert_eq!(review_pool["slots"], json!([2, 6]));
    assert_eq!(review_pool["note"], "4 of 6 free");

    let build_pool = list.iter().find(|t| t["pool"] == "gke-us:build-claude").unwrap();
    assert_eq!(build_pool["pool_kind"], "provider");
    assert_eq!(build_pool["provider_label"], "gke-us");
    assert_eq!(build_pool["isolation"], "gvisor");
    assert_eq!(build_pool["egress_profile"], "build");
    assert_eq!(build_pool["active_sandboxes"], 1);
    assert!(build_pool.get("max_sandboxes").is_none());
    assert_eq!(build_pool["auto_eligible"], false);
    assert_eq!(build_pool["note"], "elastic");
}
