#![cfg(test)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command as ProcCommand;
use std::time::Duration;

use rusqlite::params;
use serde_json::{Value, json};

use super::agents as wall;
use super::config::Config;
use super::effects as befx;
use super::v2;
use super::{Task, get, save};
use crate::control::checks as cchecks;
use crate::control::dispatch;
use crate::control::effects as cefx;
use crate::control::lineages::{self, MoveReq};
use crate::control::store as cs;
use crate::control::views as cviews;
use crate::execution::effect::{EffectKind, EffectState, ParentField, ParentRef, Payload, PrRef, ProviderReceipt, effect_marker};
use crate::execution::ids::{AttemptRef, Digest, EffectId, GitOid, RunId, WorkerId};
use crate::execution::spec::{AgentApp, IsolationMode, Marker, RawPlacement, ResultSpec, RoleKind, RoleSpec, WorkspaceSpec};
use crate::execution::views::LineageState;
use crate::execution::worker::{AgentCap, Capabilities, CreateIdempotency, Grant, InputCaps, Limits, ProtocolRange, RuntimeCap, RuntimeKind, TrustClass, WorkspaceCaps};
use crate::execution::workspace::{Checkpoint, CodeSource, ReturnBundle};
use crate::fleet::controllers::Ctl;
use crate::hub::{Core, Shared, TestDir, Who};
use crate::record::keys::Keyring;
use crate::store::Store;
use crate::worker::journal::random_id;

fn hermetic_env(home: &Path) -> Vec<(String, String)> {
    vec![
        ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
        ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
        ("HOME".into(), home.display().to_string()),
        ("GIT_AUTHOR_NAME".into(), "Wheelhouse Test".into()),
        ("GIT_AUTHOR_EMAIL".into(), "test@acme.test".into()),
        ("GIT_COMMITTER_NAME".into(), "Wheelhouse Test".into()),
        ("GIT_COMMITTER_EMAIL".into(), "test@acme.test".into()),
        ("GIT_AUTHOR_DATE".into(), "1700000000 +0000".into()),
        ("GIT_COMMITTER_DATE".into(), "1700000000 +0000".into()),
    ]
}

fn git_cmd(dir: &Path, env: &[(String, String)], args: &[&str]) -> String {
    let mut cmd = ProcCommand::new("git");
    cmd.arg("-C").arg(dir).args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"]).args(args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("git ran");
    assert!(out.status.success(), "git {args:?} in {} failed: {}", dir.display(), String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct TestRepo {
    _dir: TestDir,
    clone: PathBuf,
    env: Vec<(String, String)>,
    base: GitOid,
}

impl TestRepo {
    fn new(tag: &str) -> Self {
        let dir = TestDir(std::env::temp_dir().join(format!("wh-build-v2-{tag}-{}", random_id().short())));
        let _ = std::fs::remove_dir_all(&dir.0);
        let root = dir.0.clone();
        let home = root.join("home");
        let origin = root.join("git/acme/api.git");
        let clone = root.join("clone");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&origin).unwrap();
        let env = hermetic_env(&home);

        git_cmd(&origin, &env, &["init", "--bare", "-b", "main"]);
        let mut init = ProcCommand::new("git");
        init.args(["clone", origin.to_str().unwrap(), clone.to_str().unwrap()]);
        for (k, v) in &env {
            init.env(k, v);
        }
        assert!(init.output().unwrap().status.success());

        std::fs::write(clone.join("README.md"), "# api\n").unwrap();
        std::fs::write(clone.join("pass.sh"), "#!/bin/sh\necho ok\n").unwrap();
        git_cmd(&clone, &env, &["add", "."]);
        git_cmd(&clone, &env, &["commit", "-m", "chore: init"]);
        let base = GitOid::parse(&git_cmd(&clone, &env, &["rev-parse", "HEAD"])).unwrap();
        git_cmd(&origin, &env, &["fetch", clone.to_str().unwrap(), "refs/heads/main:refs/heads/main"]);
        git_cmd(&clone, &env, &["fetch", "origin"]);
        TestRepo { _dir: dir, clone, env, base }
    }

    fn make_bundle(&self, branch: &str, file: &str, contents: &str, msg: &str) -> (GitOid, ReturnBundle, Vec<u8>) {
        let wt = self._dir.0.join(format!("wt-{}", random_id().short()));
        git_cmd(&self.clone, &self.env, &["worktree", "add", "-b", branch, wt.to_str().unwrap(), self.base.as_str()]);
        let p = wt.join(file);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&p, contents).unwrap();
        git_cmd(&wt, &self.env, &["add", file]);
        git_cmd(&wt, &self.env, &["commit", "-m", msg]);
        let tip = GitOid::parse(&git_cmd(&wt, &self.env, &["rev-parse", "HEAD"])).unwrap();
        let ref_name = format!("refs/heads/{branch}");
        let settings = crate::control::bundles::current_settings();
        let (bytes, refs, _) = crate::control::bundles::cut_bundle(&wt, &settings.git, &settings.env, Some(&self.base), &tip, false, &ref_name).unwrap();
        let digest = Digest::of(&bytes);
        let rb = ReturnBundle { digest, bytes: bytes.len() as u64, base: self.base.clone(), refs };
        let _ = git_cmd(&self.clone, &self.env, &["worktree", "remove", "--force", wt.to_str().unwrap()]);
        (tip, rb, bytes)
    }
}

fn put_blob(core: &mut Core, bytes: &[u8]) {
    let at = core.clock.wall();
    core.store.put_blob(Digest::of(bytes).hex(), bytes, &at).unwrap();
}

fn test_hub(tag: &str) -> (Shared, TestDir) {
    let dir = TestDir(std::env::temp_dir().join(format!("wh-build-hub-{tag}-{}", random_id().short())));
    let _ = std::fs::remove_dir_all(&dir.0);
    std::fs::create_dir_all(&dir.0).unwrap();
    let store = Store::open(&dir.0.join("wh.db")).expect("open store");
    let keys = Keyring::open(&dir.0.join("keys")).expect("open keys");
    let mut core = Core::new(store, keys, "alice").expect("new core");
    core.build.test_login = Some("alice".into());
    (Shared::new(core), dir)
}

fn test_cfg(clone: &Path) -> Config {
    super::config::from_value(
        None,
        json!({
            "repos": {
                "acme/api": {
                    "checkout": clone.display().to_string(),
                    "base": "main",
                    "plan": "full"
                }
            },
            "pr": { "reviewers": ["dana"] },
            "builder": { "agent": "claude" },
            "checker": { "agent": "codex" },
            "fix_loops": 2,
            "update": "merge"
        }),
        None,
    )
    .unwrap()
}

fn enroll_worker(shared: &Shared, label: &str, kind: &str, trust: TrustClass, features: &[&str], repos: &[&str]) -> WorkerId {
    let wid = WorkerId(cs::new_id());
    let grant = Grant {
        revision: 1,
        projects: ["acme/*".to_string()].into_iter().collect(),
        roles: [RoleKind::Agent, RoleKind::Builder, RoleKind::Checker, RoleKind::Reviewer].into_iter().collect(),
        pools: BTreeSet::new(),
        max_slots: 4,
        trust,
        labels: BTreeSet::new(),
    };
    let caps = Capabilities {
        protocol: ProtocolRange { major: 1, minor_min: 0, minor_max: 1 },
        features: features.iter().map(|s| s.to_string()).collect(),
        os: "macos".into(),
        arch: "aarch64".into(),
        runtimes: vec![RuntimeCap {
            kind: RuntimeKind::Rex,
            version: "0.9".into(),
            instance: format!("rex-{label}"),
            boot: format!("boot-{label}"),
            create_idempotency: CreateIdempotency::ServerLifetime,
            coverage: true,
            input: InputCaps { readiness: true, paste: true, keys: true, answers: Vec::new() },
        }],
        agents: [AgentApp::ClaudeCode, AgentApp::Codex, AgentApp::Pi, AgentApp::Agy]
            .into_iter()
            .map(|app| AgentCap { app, version: Some("1.0".into()), hooks: true, models: Vec::new() })
            .collect(),
        tools: ["git", "rust", "node"].into_iter().map(String::from).collect(),
        workspace: WorkspaceCaps {
            folder: true,
            modes: [IsolationMode::Isolated, IsolationMode::Blind, IsolationMode::Writable].into_iter().collect(),
            local_clone: true,
            bundles: true,
            repos: repos.iter().map(|s| s.to_string()).collect(),
        },
        limits: Limits { slots: 4, disk_free_mb: 10000, max_bundle_mb: 100 },
        ephemeral: false,
    };
    let core = shared.lock();
    let at = core.clock.wall();
    core.store
        .conn()
        .execute(
            "INSERT INTO exec_workers (worker_id, kind, label, enrollment, state, grant_json, capabilities, minor, last_seen_at, created_at, updated_at) \
             VALUES (?1, ?2, ?3, 1, 'active', ?4, ?5, 1, ?6, ?6, ?6)",
            params![wid.hex(), if kind == "embedded" { "embedded" } else { "host" }, label, serde_json::to_string(&grant).unwrap(), serde_json::to_string(&caps).unwrap(), at,],
        )
        .unwrap();
    wid
}

fn open_build_docket(shared: &Shared, title: &str) -> String {
    let mut core = shared.lock();
    let d = core.open(&Who::Owner, title, json!({ "protocol": "build" })).unwrap();
    core.append(&d, "intent", &Who::Owner, Some("Add retry backoff.".into()), json!({})).unwrap();
    d
}

fn make_task(docket: &str, base: &GitOid) -> Task {
    Task {
        docket: docket.into(),
        key: docket.into(),
        title: "Add retry backoff".into(),
        source: "docket".into(),
        trigger: "manual".into(),
        repo: "acme/api".into(),
        state: "active".into(),
        phase: Some("building".into()),
        branch: Some(format!("wh/{docket}-retry")),
        base: Some("main".into()),
        base_head: Some(base.as_str().to_string()),
        engine: Some("v2".into()),
        ..Default::default()
    }
}

/// Register Build's effect hook, retry handler, and owner-command hook for the
/// duration of a test, serialized under `control::effects::scoped_retry_handler`
/// so no test leaks hooks into another test.
async fn scoped_build_hooks() -> cefx::RetryHandlerGuard {
    let guard = cefx::scoped_retry_handler("build", std::sync::Arc::new(befx::BuildRetryHandler)).await.with_owner_command(std::sync::Arc::new(befx::BuildOwnerCommandHook));
    crate::control::hooks::register("build", std::sync::Arc::new(befx::BuildEffectHook));
    guard
}

fn run_build_retry_opt(shared: &Shared, old_id: EffectId) -> Option<EffectId> {
    let h = cefx::retry_handler("build").expect("build retry handler registered");
    let mut core = shared.lock();
    let at = core.clock.wall();
    let (nid, _) = core.commit(&[Who::Hub, Who::Owner], |tx, s| cefx::retry_in_opt(tx, s, old_id, &at, |tx, s, old, next_key| h.retry(tx, s, old, next_key, &at))).unwrap();
    nid
}

fn run_build_retry(shared: &Shared, old_id: EffectId) -> cefx::EffectRow {
    let new_id = run_build_retry_opt(shared, old_id).expect("synchronous retry must return new effect id");
    cefx::get(shared.lock().store.conn(), new_id).unwrap().unwrap()
}

async fn run_build_retry_with_repo(shared: &Shared, repo: &TestRepo, old_id: EffectId) -> cefx::EffectRow {
    let git_env = crate::control::publisher::push::GitEnv {
        gh_bin: Some(PathBuf::from("/usr/bin/true")),
        gh_config_dir: None,
        extra_env: vec![("WH_GIT_BASE".into(), repo._dir.0.join("git").display().to_string())],
    };
    if let Some(new_id) = run_build_retry_opt(shared, old_id) {
        cefx::get(shared.lock().store.conn(), new_id).unwrap().unwrap()
    } else {
        let docket = cefx::get(shared.lock().store.conn(), old_id).unwrap().unwrap().docket;
        let mut t = get(&shared.lock(), &docket).unwrap().unwrap();
        let new_id = befx::process_pending_push_retry_with_env(shared, &mut t, &git_env).await.unwrap().expect("pending push retry must propose v<n+1>");
        cefx::get(shared.lock().store.conn(), new_id).unwrap().unwrap()
    }
}

#[test]
fn engine_defaults_to_v2_for_rex_legacy_for_herdr_and_keeps_existing_legacy() {
    assert_eq!(cs::effective_engine(None, false), "v2");
    assert_eq!(cs::effective_engine(None, true), "legacy");
    assert_eq!(cs::effective_engine(Some("legacy"), false), "legacy");
    assert_eq!(cs::effective_engine(Some("v2"), true), "v2");

    let mut t = Task { docket: "D-1".into(), engine: Some("legacy".into()), ..Default::default() };
    assert!(!t.is_v2());
    assert_eq!(t.effective_engine(), "legacy");
    assert_eq!(t.lineage(), "build:D-1");
    assert_eq!(super::summary(&t)["engine"], "legacy");

    t.engine = Some("v2".into());
    assert!(t.is_v2());
    assert_eq!(t.effective_engine(), "v2");
    assert_eq!(super::summary(&t)["engine"], "v2");
}

#[test]
fn per_repo_placement_and_requires_parse_and_normalize() {
    let (shared, _dir) = test_hub("placement");
    let mbp = enroll_worker(&shared, "mbp", "remote", TrustClass::Owner, v2::WRITABLE_FEATURES, &["acme/api"]);
    let cfg = super::config::from_value(
        None,
        json!({
            "repos": {
                "acme/api": {
                    "checkout": "/tmp/api",
                    "placement": "pin:mbp",
                    "requires": ["rust", "node"]
                },
                "acme/web": {
                    "checkout": "/tmp/web",
                    "placement": "pool:ci",
                    "requires": ["node"]
                }
            }
        }),
        None,
    )
    .unwrap();

    let api = &cfg.repos["acme/api"];
    assert_eq!(api.placement.as_deref(), Some("pin:mbp"));
    assert_eq!(api.requires, vec!["rust", "node"]);
    let p_api = api.raw_placement(shared.lock().store.conn()).unwrap();
    assert_eq!(serde_json::to_value(&p_api).unwrap(), serde_json::to_value(RawPlacement::Pin { worker: mbp, requires: vec!["rust".into(), "node".into()] }).unwrap());

    let web = &cfg.repos["acme/web"];
    let p_web = web.raw_placement(shared.lock().store.conn()).unwrap();
    assert_eq!(serde_json::to_value(&p_web).unwrap(), serde_json::to_value(RawPlacement::Pool { pool: "ci".into(), requires: vec!["node".into()] }).unwrap());

    let bad = super::config::from_value(
        None,
        json!({
            "repos": {
                "acme/api": { "checkout": "/tmp/api", "placement": "bogus:thing" }
            }
        }),
        None,
    );
    assert!(bad.is_err());
}

#[tokio::test]
async fn intake_gate_blocks_when_execution_control_is_set() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (shared, dir) = test_hub("intake-gate");
    let settings_path = dir.0.join("settings.json");
    let _env = crate::settings::EnvGuard::set(&[("WH_CONFIG", Some(&dir.0)), ("WH_SETTINGS", Some(&settings_path))]);

    std::fs::write(
        &settings_path,
        serde_json::to_string_pretty(&json!({
            "build": { "repos": { "acme/api": { "checkout": "/tmp/api" } }, "sources": { "github": { "label": "build" } } }
        }))
        .unwrap(),
    )
    .unwrap();
    let _ = super::config(&shared).unwrap();
    assert!(crate::control::role::may_intake(&shared, Ctl::Build).await);

    std::fs::write(
        &settings_path,
        serde_json::to_string_pretty(&json!({
            "execution": { "control": "https://hub.example.test" },
            "build": { "repos": { "acme/api": { "checkout": "/tmp/api" } }, "sources": { "github": { "label": "build" } } }
        }))
        .unwrap(),
    )
    .unwrap();
    let _ = super::config(&shared).unwrap();
    assert!(!crate::control::role::may_intake(&shared, Ctl::Build).await);
}

#[test]
fn dispatched_launch_strips_credentials_and_blocks_git_push() {
    let cfg = test_cfg(Path::new("/tmp/api"));
    let l = wall::dispatched_launch(&cfg, "claude", &[], Some("high"), "D-1 builder");
    assert_eq!(l.argv[0], "claude", "argv[0] must be the agent binary, never env");
    assert_eq!(l.env.get("GH_TOKEN").map(String::as_str), Some(crate::review::agentcli::NO_TOKEN));
    assert_eq!(l.env.get("GIT_SSH_COMMAND").map(String::as_str), Some("false"));
    assert_eq!(l.env.get("GIT_CONFIG_KEY_0").map(String::as_str), Some("remote.origin.pushurl"));
    for var in ["GITHUB_TOKEN", "GH_TOKEN", "GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN", "SSH_AUTH_SOCK", "GIT_ASKPASS", "LINEAR_API_KEY"] {
        assert!(l.unset.iter().any(|u| u == var), "dispatched launch must unset {var}");
    }
}

#[test]
fn v2_build_briefs_upload_local_guides_as_blobs_and_avoid_studio_paths() {
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-build-guides-{}", crate::control::store::new_id().hex())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let plan_guide = dir.0.join("plan-guide.md");
    let pr_style = dir.0.join("pr-style.md");
    std::fs::write(&plan_guide, "# Custom Plan Guide\nAlways state rollback steps.\n").unwrap();
    std::fs::write(&pr_style, "# Custom PR Style\nUse bullet points.\n").unwrap();

    let rc = crate::review::config::from_value(
        dir.0.join("review.lua"),
        json!({
            "repos": { "acme/api": { "checkout": dir.0.display().to_string() } },
            "guides": { "review": plan_guide.display().to_string() }
        }),
    )
    .unwrap();
    let cfg = super::config::from_value(
        None,
        json!({
            "guides": {
                "plan": plan_guide.display().to_string(),
                "pr_style": pr_style.display().to_string(),
                "build": "Keep commits atomic."
            }
        }),
        Some(&rc),
    )
    .unwrap();
    let t = make_task("S-42", &GitOid::parse(&"a".repeat(40)).unwrap());
    let mut extra = Vec::new();
    let vars = super::steps::vars_v2(&cfg, &t, "you", &mut extra);

    assert!(extra.iter().any(|(n, b)| n == "guide-plan.md" && std::str::from_utf8(b).unwrap().contains("Always state rollback steps")));
    assert!(extra.iter().any(|(n, b)| n == "guide-pr_style.md" && std::str::from_utf8(b).unwrap().contains("Use bullet points")));
    let plan_val = vars.get("PLAN_GUIDE").unwrap();
    assert!(plan_val.contains(".tmp/inputs/brief/guide-plan.md"), "{plan_val}");
    assert!(!plan_val.contains(&plan_guide.display().to_string()), "must not leak Studio path: {plan_val}");
    let pr_val = vars.get("PR_STYLE").unwrap();
    assert!(pr_val.contains(".tmp/inputs/brief/guide-pr_style.md"), "{pr_val}");
    assert!(!pr_val.contains(&pr_style.display().to_string()), "must not leak Studio path: {pr_val}");
    assert!(vars.get("BUILD_GUIDE").unwrap().contains("Keep commits atomic."));

    // Review config guide_source resolves both local files and bundled guides directly.
    assert_eq!(rc.guide_source("acme/api", "review", None, &json!({})).unwrap(), Some(crate::review::config::GuideSource::File(plan_guide)));
    assert!(matches!(rc.guide_source("acme/api", "style", None, &json!({})).unwrap(), Some(crate::review::config::GuideSource::File(_))));
}

#[tokio::test]
async fn v2_role_submission_sets_minor1_features_result_specs_and_bundle_source() {
    let (shared, _dir) = test_hub("submit-roles");
    let repo = TestRepo::new("submit-roles");
    let cfg = test_cfg(&repo.clone);
    let worker = enroll_worker(&shared, "local", "host", TrustClass::Owner, v2::WRITABLE_FEATURES, &["acme/api"]);
    let d = open_build_docket(&shared, "Build D-1");
    let mut t = make_task(&d, &repo.base);

    // 1. Submit writable builder role with bundle=true and WRITABLE_FEATURES.
    let builder_ws =
        WorkspaceSpec::Git { repo: "acme/api".into(), base: Some(repo.base.clone()), head: repo.base.clone(), mode: IsolationMode::Writable, lineage: Some(t.lineage()) };
    let builder_role = RoleSpec { kind: RoleKind::Builder, instance: Some(format!("build:{d}/builder")), label: Some("Build builder".into()), round: None };
    let builder_results = vec![ResultSpec {
        name: "built".into(),
        files: vec![".tmp/pr.json".into()],
        marker: Marker { file: ".tmp/status.txt".into(), prefix: "BUILT".into() },
        required: true,
        bundle: true,
    }];
    let builder_run = v2::submit_role(
        &shared,
        &cfg,
        &mut t,
        "builder",
        builder_role,
        builder_ws,
        &cfg.builder,
        None,
        "Build it.",
        &[("brief", "build.md", b"build brief".to_vec())],
        builder_results,
        v2::WRITABLE_FEATURES,
        None,
        None,
    )
    .unwrap();

    {
        let core = shared.lock();
        let row = cs::run(core.store.conn(), builder_run).unwrap().unwrap();
        let policy = row.policy();
        let results: Vec<ResultSpec> = serde_json::from_value(policy.rest.get("results").cloned().unwrap()).unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].bundle, "builder built ResultSpec must request a ReturnBundle");
        let feats: BTreeSet<String> = serde_json::from_value(policy.rest.get("features").cloned().unwrap()).unwrap();
        for f in v2::WRITABLE_FEATURES {
            assert!(feats.contains(*f), "builder must require {f}");
        }
        let inputs: Vec<crate::execution::wire::InputRef> = serde_json::from_value(policy.rest.get("inputs").cloned().unwrap()).unwrap();
        assert!(inputs.iter().any(|i| i.purpose == "brief" && i.name == "build.md"));
    }

    // Transition attempt 1 to running with an admitted required result and live binding,
    // then call Build's production caller `v2::finish_run` -> queues `Command::Finish`!
    dispatch::pass(&shared);
    {
        let core = shared.lock();
        let at = core.clock.wall();
        core.store.conn().execute("UPDATE exec_attempts SET phase = 'running', updated_at = ?2 WHERE run_id = ?1 AND n = 1", params![builder_run.hex(), at]).unwrap();
        core.store.conn().execute("UPDATE exec_runs SET status = 'running', updated_at = ?2 WHERE run_id = ?1", params![builder_run.hex(), at]).unwrap();
        core.store
            .conn()
            .execute(
                "INSERT INTO exec_results (run_id, n, name, version, marker, files, bundle, disposition, at) \
                 VALUES (?1, 1, 'built', 1, 'BUILT', '[]', NULL, 'admitted', ?2)",
                params![builder_run.hex(), at],
            )
            .unwrap();
        core.store
            .conn()
            .execute(
                "INSERT INTO exec_bindings (binding_id, run_id, n, generation, worker_id, runtime, instance, label, activation, state, created_at, updated_at) \
                 VALUES (?1, ?2, 1, 1, ?3, 'rex', 'rex-local', 'D-1 builder', 'not_required', 'live', ?4, ?4)",
                params![cs::new_id().hex(), builder_run.hex(), worker.hex(), at],
            )
            .unwrap();
    }
    v2::finish_run(&shared, builder_run);
    {
        let core = shared.lock();
        let finish_req: Option<String> = core.store.conn().query_row("SELECT finish_requested_at FROM exec_runs WHERE run_id = ?1", [builder_run.hex()], |r| r.get(0)).unwrap();
        assert!(finish_req.is_some(), "v2::finish_run must set finish_requested_at via dispatch::finish");
        let queued: i64 =
            core.store.conn().query_row("SELECT COUNT(*) FROM exec_outbox WHERE run_id = ?1 AND body LIKE '%\"type\":\"finish\"%'", [builder_run.hex()], |r| r.get(0)).unwrap();
        assert_eq!(queued, 1, "dispatch::finish must enqueue Command::Finish");
    }

    // 2. Submit isolated checker role backed by the verified ReturnBundle (never builder worktree).
    let (tip, rb, rb_bytes) = repo.make_bundle("wh/D-1-retry", "src.txt", "ok\n", "feat: add retry");
    put_blob(&mut shared.lock(), &rb_bytes);
    let checker_ws = WorkspaceSpec::Git { repo: "acme/api".into(), base: Some(repo.base.clone()), head: tip.clone(), mode: IsolationMode::Isolated, lineage: None };
    let checker_role = RoleSpec { kind: RoleKind::Checker, instance: Some(format!("build:{d}/checker")), label: Some("Build checker".into()), round: None };
    let source = CodeSource::Bundle { digest: rb.digest.clone(), bytes: rb.bytes, refs: rb.refs.clone(), base: Some(rb.base.clone()) };
    let checker_run = v2::submit_role(
        &shared,
        &cfg,
        &mut t,
        "checker",
        checker_role,
        checker_ws,
        &cfg.checker,
        None,
        "Check it.",
        &[("brief", "check.md", b"check brief".to_vec())],
        vec![ResultSpec {
            name: "verdict".into(),
            files: vec![".tmp/check/check-1.json".into()],
            marker: Marker { file: ".tmp/checker-status.txt".into(), prefix: "CHECKED".into() },
            required: true,
            bundle: false,
        }],
        v2::ISOLATED_FEATURES,
        Some(source.clone()),
        None,
    )
    .unwrap();

    {
        let core = shared.lock();
        let row = cs::run(core.store.conn(), checker_run).unwrap().unwrap();
        let policy = row.policy();
        let stored_src: CodeSource = serde_json::from_value(policy.rest.get("source").cloned().unwrap()).unwrap();
        assert_eq!(serde_json::to_value(&stored_src).unwrap(), serde_json::to_value(&source).unwrap(), "checker policy must pin ReturnBundle as CodeSource::Bundle");
        let feats: BTreeSet<String> = serde_json::from_value(policy.rest.get("features").cloned().unwrap()).unwrap();
        for f in v2::ISOLATED_FEATURES {
            assert!(feats.contains(*f));
        }
    }

    // Verify verify_and_inspect_bundle validates SHA-256, fetches refs/wh/build/<d>, and counts commits.
    let inspected = v2::verify_and_inspect_bundle(&shared, &cfg, &t, &rb, repo.base.as_str(), &[]).await.unwrap();
    assert_eq!(inspected.head, tip);
    assert_eq!(inspected.commit_count, 1);
    assert!(inspected.tmp_files.is_empty());

    // Tampered bundle digest is refused before git touches it.
    let mut bad_rb = rb.clone();
    bad_rb.digest = Digest::of(b"not the bundle");
    assert!(v2::verify_and_inspect_bundle(&shared, &cfg, &t, &bad_rb, repo.base.as_str(), &[]).await.is_err());

    // Production caller: lineages::end marks the dispatch-created lineage ended on discard.
    let lin_before = lineages::get(shared.lock().store.conn(), &t.lineage()).unwrap().expect("dispatch::pass created the writable lineage");
    assert_eq!(lin_before.state, LineageState::Live);
    v2::discard(&shared, &mut t, "test done").await.unwrap();
    let lin = lineages::get(shared.lock().store.conn(), &t.lineage()).unwrap().unwrap();
    assert_eq!(lin.state, LineageState::Ended);
}

#[tokio::test]
async fn t15_remote_check_report_never_opens_gate_and_repeat_opens_gate() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (shared, dir) = test_hub("t15");
    let settings_path = dir.0.join("settings.json");
    let _env = crate::settings::EnvGuard::set(&[("WH_CONFIG", Some(&dir.0)), ("WH_SETTINGS", Some(&settings_path))]);
    let repo = TestRepo::new("t15");
    let cfg = super::config::from_value(
        None,
        json!({
            "repos": {
                "acme/api": {
                    "checkout": repo.clone.display().to_string(),
                    "base": "main",
                    "checks": { "unit": { "run": "sh pass.sh", "timeout": 30, "required": true } }
                }
            },
            "builder": { "agent": "claude" },
            "checker": { "agent": "codex" }
        }),
        None,
    )
    .unwrap();
    let remote = enroll_worker(&shared, "mbp", "remote", TrustClass::Owner, v2::WRITABLE_FEATURES, &["acme/api"]);
    let d = open_build_docket(&shared, "Build T15");
    let (tip, rb, rb_bytes) = repo.make_bundle("wh/t15", "change.txt", "v1\n", "feat: t15 change");

    let mut t = make_task(&d, &repo.base);
    t.built_head = Some(tip.as_str().to_string());
    t.checked_head = Some(tip.as_str().to_string());
    t.extra.insert("v2_built_bundle".into(), serde_json::to_value(&rb).unwrap());
    t.extra.insert("v2_pr_json_text".into(), json!(serde_json::to_string(&json!({ "title": "Add retry", "body": "Adds retry backoff." })).unwrap()));

    {
        let mut core = shared.lock();
        put_blob(&mut core, &rb_bytes);
        std::fs::write(
            &settings_path,
            serde_json::to_string_pretty(&json!({
                "review": { "repos": { "acme/api": { "checkout": repo.clone.display().to_string() } } },
                "build": {
                    "repos": {
                        "acme/api": {
                            "checkout": repo.clone.display().to_string(),
                            "checks": { "unit": { "run": "sh pass.sh", "timeout": 30, "required": true } }
                        }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let at = core.clock.wall();
        core.store
            .conn()
            .execute(
                "INSERT INTO exec_lineages (lineage, repo, docket, worker_id, generation, state, created_at, updated_at) \
                 VALUES (?1, 'acme/api', ?2, ?3, 1, 'live', ?4, ?4)",
                params![t.lineage(), d, remote.hex(), at],
            )
            .unwrap();
        drop(core);
        let lin = t.lineage();
        let run_id = v2::submit_role(
            &shared,
            &cfg,
            &mut t,
            "builder",
            RoleSpec { kind: RoleKind::Builder, instance: Some(format!("build:{d}/builder")), label: Some("Build builder".into()), round: None },
            WorkspaceSpec::Git { repo: "acme/api".into(), base: Some(repo.base.clone()), head: tip.clone(), mode: IsolationMode::Writable, lineage: Some(lin) },
            &cfg.builder,
            None,
            "Build it.",
            &[],
            Vec::new(),
            v2::WRITABLE_FEATURES,
            None,
            None,
        )
        .unwrap();
        let mut core = shared.lock();
        let at = core.clock.wall();
        core.store
            .conn()
            .execute(
                "INSERT INTO exec_results (run_id, n, name, version, marker, files, bundle, disposition, at) \
                 VALUES (?1, 1, 'built', 1, 'BUILT', '[]', ?2, 'admitted', ?3)",
                params![run_id.hex(), serde_json::to_string(&rb).unwrap(), at],
            )
            .unwrap();
        save(&mut core, &mut t).unwrap();
    }

    // Step 1: start_checks queues RunChecks on the remote worker.
    v2::start_checks(&shared, &cfg, &mut t).await.unwrap();
    assert_eq!(t.phase(), "verifying");
    assert_eq!(t.extra.get("v2_check_mode").and_then(Value::as_str), Some("remote_report"));
    {
        let core = shared.lock();
        let queued: i64 =
            core.store.conn().query_row("SELECT COUNT(*) FROM exec_outbox WHERE state = 'pending' AND body LIKE '%\"type\":\"run_checks\"%'", [], |r| r.get(0)).unwrap();
        assert_eq!(queued, 1, "start_checks must enqueue Command::RunChecks for remote worker");
    }

    // Step 2: Remote worker reports passing check-report -> gate MUST STILL BE CLOSED (T15)!
    {
        let mut core = shared.lock();
        core.append(
            &d,
            "observed",
            &Who::Hub,
            Some("unit passed on mbp".into()),
            json!({
                "what": "check-report",
                "name": "unit",
                "head": tip.as_str(),
                "ok": true,
                "exit": 0,
                "dirty": false,
                "digest": crate::checks::def_digest("unit", "sh pass.sh", 30),
                "worker_label": "mbp",
            }),
        )
        .unwrap();
        let entries: Vec<_> = core.store.entries(&d).unwrap().iter().filter_map(|s| s.entry().ok()).collect();
        let specs = super::steps::specs(&cfg, &t);
        assert!(crate::checks::passed_at(&specs, &entries, tip.as_str()).is_err(), "T15: remote check-report alone must NOT satisfy checks::passed_at");
        assert!(cchecks::should_repeat(&specs, &entries, tip.as_str()), "T15: passing remote reports trigger control-plane repeat");
    }

    // Step 3: v2::step triggers control-plane spawn_repeat.
    v2::step(&shared, &cfg, &mut t).await.unwrap();
    assert_eq!(t.extra.get("v2_check_mode").and_then(Value::as_str), Some("repeating"));

    for _ in 0..80 {
        if !crate::checks::running(&d) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!crate::checks::running(&d));

    // Control plane's witnessed `check` entry now opens the gate!
    {
        let core = shared.lock();
        let entries: Vec<_> = core.store.entries(&d).unwrap().iter().filter_map(|s| s.entry().ok()).collect();
        let specs = super::steps::specs(&cfg, &t);
        assert!(crate::checks::passed_at(&specs, &entries, tip.as_str()).is_ok(), "T15: control-plane repeat opens the gate");
    }

    v2::step(&shared, &cfg, &mut t).await.unwrap();
    assert_eq!(t.phase(), "open_gate");
}

#[tokio::test]
async fn t13_build_lineage_handoff_between_two_workers() {
    let (shared, _dir) = test_hub("t13");
    let repo = TestRepo::new("t13");
    let cfg = test_cfg(&repo.clone);
    let worker_a = enroll_worker(&shared, "worker-a", "remote", TrustClass::Owner, v2::WRITABLE_FEATURES, &["acme/api"]);
    let worker_b = enroll_worker(&shared, "worker-b", "remote", TrustClass::Owner, v2::WRITABLE_FEATURES, &["acme/api"]);
    let d = open_build_docket(&shared, "Build T13");
    let mut t = make_task(&d, &repo.base);
    let (tip, rb, rb_bytes) = repo.make_bundle("wh/t13", "plan.txt", "plan done\n", "feat: t13 step 1");

    let cp_digest = {
        let mut core = shared.lock();
        put_blob(&mut core, &rb_bytes);
        let creator = AttemptRef { run: RunId(cs::new_id()), n: 1 };
        let cp = Checkpoint {
            v: 1,
            lineage: t.lineage(),
            generation: 1,
            repo: "acme/api".into(),
            base: repo.base.clone(),
            tip: tip.clone(),
            bundle: rb.clone(),
            dirty: Vec::new(),
            files: None,
            excluded: Vec::new(),
            tree: Digest::of(b"tree"),
            creator,
            worker: worker_a,
            at: core.clock.wall(),
        };
        let cp_bytes = serde_json::to_vec(&cp).unwrap();
        let cp_digest = Digest::of(&cp_bytes);
        put_blob(&mut core, &cp_bytes);
        let at = core.clock.wall();
        core.store
            .conn()
            .execute(
                "INSERT INTO exec_lineages (lineage, repo, docket, worker_id, generation, checkpoint, state, created_at, updated_at) \
                 VALUES (?1, 'acme/api', ?2, ?3, 1, ?4, 'live', ?5, ?5)",
                params![t.lineage(), d, worker_a.hex(), cp_digest.as_str(), at],
            )
            .unwrap();
        core.store
            .conn()
            .execute(
                "INSERT INTO exec_checkpoints (digest, lineage, generation, run_id, n, worker_id, tip, tree, files, state, at) \
                 VALUES (?1, ?2, 1, ?3, 1, ?4, ?5, ?6, NULL, 'verified', ?7)",
                params![cp_digest.as_str(), t.lineage(), creator.run.hex(), worker_a.hex(), tip.as_str(), Digest::of(b"tree").as_str(), at,],
            )
            .unwrap();
        cp_digest
    };

    // Move lineage build:<d> away from worker A via move_lineage.
    let moved = lineages::move_lineage(
        &mut shared.lock(),
        &t.lineage(),
        &MoveReq { to: None, expected_checkpoint: Some(cp_digest.clone()), accept_loss: None, expected_revision: None, reason: "handoff test".into() },
    )
    .unwrap();
    assert_eq!(moved.state, LineageState::Moving);
    assert_eq!(moved.generation, 2);
    assert_eq!(moved.checkpoint.as_ref().map(|c| &c.digest), Some(&cp_digest));

    let ws = WorkspaceSpec::Git { repo: "acme/api".into(), base: Some(repo.base.clone()), head: tip.clone(), mode: IsolationMode::Writable, lineage: Some(t.lineage()) };
    let role = RoleSpec { kind: RoleKind::Builder, instance: Some(format!("build:{d}/builder")), label: Some("Build builder".into()), round: None };
    let run_b = v2::submit_role(
        &shared,
        &cfg,
        &mut t,
        "builder",
        role,
        ws,
        &cfg.builder,
        None,
        "Continue on worker B.",
        &[],
        vec![ResultSpec {
            name: "built".into(),
            files: vec![".tmp/pr.json".into()],
            marker: Marker { file: ".tmp/status.txt".into(), prefix: "BUILT".into() },
            required: true,
            bundle: true,
        }],
        v2::WRITABLE_FEATURES,
        None,
        None,
    )
    .unwrap();

    // Scheduler pass must place attempt 1 on worker B (excluding prev_worker A)!
    dispatch::pass(&shared);
    let placed_worker = {
        let core = shared.lock();
        cs::attempt(core.store.conn(), AttemptRef { run: run_b, n: 1 }).unwrap().and_then(|a| a.worker_id)
    };
    assert_eq!(placed_worker, Some(worker_b), "T13: moving Build lineage must place next builder run on worker B");
}

#[tokio::test]
async fn open_effect_chain_e2_checks_whole_chain_approval_and_t12_idempotency() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("open-chain");
    let repo = TestRepo::new("open-chain");
    let cfg = test_cfg(&repo.clone);
    let d = open_build_docket(&shared, "Build Open Chain");
    let (tip, rb, rb_bytes) = repo.make_bundle("wh/D-open", "f.txt", "hello\n", "feat: add f");

    let mut t = make_task(&d, &repo.base);
    t.built_head = Some(tip.as_str().to_string());
    t.checked_head = Some(tip.as_str().to_string());
    t.extra.insert("v2_built_bundle".into(), serde_json::to_value(&rb).unwrap());
    let pr_json = json!({ "title": "Add retry backoff", "body": "Adds retry backoff to webhook delivery.", "reviewers": ["dana"] });
    t.extra.insert("v2_pr_json_text".into(), json!(serde_json::to_string(&pr_json).unwrap()));
    {
        let mut core = shared.lock();
        put_blob(&mut core, &rb_bytes);
        save(&mut core, &mut t).unwrap();
    }

    befx::propose_and_ask_open(&shared, &cfg, &mut t).await.unwrap();
    assert_eq!(t.phase(), "open_gate");
    assert!(t.asks.contains_key("open"));

    let chain_val = t.extra.get("v2_open_chain").unwrap().clone();
    let push_id = EffectId::parse(chain_val["push"].as_str().unwrap()).unwrap();
    let pr_id = EffectId::parse(chain_val["pr_create"].as_str().unwrap()).unwrap();
    let rev_id = EffectId::parse(chain_val["reviewers_request"].as_str().unwrap()).unwrap();

    {
        let core = shared.lock();
        let c = core.store.conn();
        let e_push = cefx::get(c, push_id).unwrap().unwrap();
        let e_pr = cefx::get(c, pr_id).unwrap().unwrap();
        let e_rev = cefx::get(c, rev_id).unwrap().unwrap();
        assert_eq!(e_push.state, EffectState::Proposed);
        assert_eq!(e_pr.state, EffectState::Proposed);
        assert_eq!(e_pr.parent, Some(push_id));
        assert_eq!(e_rev.state, EffectState::Proposed);
        assert_eq!(e_rev.parent, Some(pr_id));
        match cefx::payload_of(c, &e_rev.payload).unwrap() {
            Payload::ReviewersRequest { pr, reviewers, .. } => {
                assert_eq!(pr, PrRef::Parent(ParentRef { from_parent: ParentField::PrNumber }));
                assert_eq!(reviewers, vec!["dana".to_string()]);
            }
            other => panic!("expected ReviewersRequest, got {other:?}"),
        }
    }

    // E2 check: refuse approval if built_head changed after preview!
    let saved_head = t.built_head.clone();
    t.built_head = Some(repo.base.as_str().to_string());
    assert!(befx::authorize_open(&shared, &cfg, &mut t).await.is_err(), "E2 must refuse changed head");
    t.built_head = saved_head;

    // E2 check: refuse approval if PR title is first-person!
    let saved_pr = t.extra.get("v2_pr_json_text").cloned().unwrap();
    t.extra.insert("v2_pr_json_text".into(), json!(serde_json::to_string(&json!({ "title": "I added retry", "body": "desc" })).unwrap()));
    assert!(befx::authorize_open(&shared, &cfg, &mut t).await.is_err(), "E2 must refuse first-person title");
    t.extra.insert("v2_pr_json_text".into(), saved_pr);

    // Whole-chain approval authorizes push, pr_create, and reviewers_request in one transaction.
    befx::authorize_open(&shared, &cfg, &mut t).await.unwrap();
    assert_eq!(t.phase(), "opening");
    {
        let mut core = shared.lock();
        save(&mut core, &mut t).unwrap();
        let c = core.store.conn();
        assert_eq!(cefx::get(c, push_id).unwrap().unwrap().state, EffectState::Authorized);
        assert_eq!(cefx::get(c, pr_id).unwrap().unwrap().state, EffectState::Authorized);
        assert_eq!(cefx::get(c, rev_id).unwrap().unwrap().state, EffectState::Authorized);
    }

    let confirm_effect = |id: EffectId, receipt: ProviderReceipt| {
        let core = shared.lock();
        let at = core.clock.wall();
        core.store
            .conn()
            .execute(
                "UPDATE exec_effects SET state = 'confirmed', receipt = ?2, revision = revision + 1, updated_at = ?3 WHERE effect_id = ?1",
                params![id.hex(), serde_json::to_string(&receipt).unwrap(), at],
            )
            .unwrap();
        cviews::effect_view(core.store.conn(), id).unwrap().unwrap()
    };

    let push_view = confirm_effect(push_id, ProviderReceipt::Pushed { branch: t.branch.clone().unwrap(), sha: tip.clone() });
    befx::on_effect(&shared, &push_view).await.unwrap();
    assert_eq!(get(&shared.lock(), &d).unwrap().unwrap().pushed_head.as_deref(), Some(tip.as_str()));

    let pr_view = confirm_effect(pr_id, ProviderReceipt::Pr { number: 42, url: "https://github.com/acme/api/pull/42".into(), reused: false });
    befx::on_effect(&shared, &pr_view).await.unwrap();
    // Call on_effect a second time for the same pr_create (crash/replay idempotency, T12)!
    befx::on_effect(&shared, &pr_view).await.unwrap();

    let rev_view = confirm_effect(rev_id, ProviderReceipt::Requested { reviewers: vec!["dana".into()] });
    befx::on_effect(&shared, &rev_view).await.unwrap();

    let core = shared.lock();
    let final_t = get(&core, &d).unwrap().unwrap();
    assert_eq!(final_t.pr_number, Some(42));
    assert_eq!(final_t.pr_url.as_deref(), Some("https://github.com/acme/api/pull/42"));
    assert_eq!(final_t.state, "open");
    assert_eq!(final_t.phase, None);
    let entries: Vec<_> = core.store.entries(&d).unwrap().iter().filter_map(|s| s.entry().ok()).collect();
    let pr_links = entries.iter().filter(|e| e.kind == "link" && e.data["kind"] == "github-pr").count();
    let opened_events = entries.iter().filter(|e| e.kind == "observed" && e.data["what"] == "build-event" && e.data["event"] == "opened").count();
    assert_eq!(pr_links, 1, "T12: duplicate on_effect must record PR link once");
    assert_eq!(opened_events, 1, "T12: duplicate on_effect must record opened event once");
}

#[tokio::test]
async fn on_effect_handles_25_9_failures_and_retry_handler_proposes_v2() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("failures-retry");
    let repo = TestRepo::new("failures-retry");
    let cfg = test_cfg(&repo.clone);
    let d = open_build_docket(&shared, "Build Failure & Retry");
    let (tip, rb, rb_bytes) = repo.make_bundle("wh/D-fail", "x.txt", "hi\n", "feat: x");

    let mut t = make_task(&d, &repo.base);
    t.built_head = Some(tip.as_str().to_string());
    t.checked_head = Some(tip.as_str().to_string());
    t.extra.insert("v2_built_bundle".into(), serde_json::to_value(&rb).unwrap());
    t.extra.insert("v2_pr_json_text".into(), json!(serde_json::to_string(&json!({ "title": "Add x", "body": "Adds x." })).unwrap()));
    {
        let mut core = shared.lock();
        put_blob(&mut core, &rb_bytes);
        save(&mut core, &mut t).unwrap();
    }

    befx::propose_and_ask_open(&shared, &cfg, &mut t).await.unwrap();
    let chain = t.extra.get("v2_open_chain").unwrap().clone();
    let push_id = EffectId::parse(chain["push"].as_str().unwrap()).unwrap();
    let pr_id = EffectId::parse(chain["pr_create"].as_str().unwrap()).unwrap();
    befx::authorize_open(&shared, &cfg, &mut t).await.unwrap();
    save(&mut shared.lock(), &mut t).unwrap();

    // 1. Push Failed with branch_moved (and its pr_create child Invalidated by parent_failed)
    // -> stays at open_gate with "moved on GitHub" attention.
    let fail_view = {
        let core = shared.lock();
        let at = core.clock.wall();
        core.store
            .conn()
            .execute(
                "UPDATE exec_effects SET state = 'failed', reason = 'branch_moved', detail = 'remote ref moved', revision = revision + 1, updated_at = ?2 WHERE effect_id = ?1",
                params![push_id.hex(), at],
            )
            .unwrap();
        core.store
            .conn()
            .execute(
                "UPDATE exec_effects SET state = 'invalidated', reason = 'parent_failed', revision = revision + 1, updated_at = ?2 WHERE effect_id = ?1",
                params![pr_id.hex(), at],
            )
            .unwrap();
        cviews::effect_view(core.store.conn(), push_id).unwrap().unwrap()
    };
    befx::on_effect(&shared, &fail_view).await.unwrap();
    let core_after = shared.lock();
    let after_fail = get(&core_after, &d).unwrap().unwrap();
    assert_eq!(after_fail.phase(), "open_gate");
    assert!(after_fail.pushed_head.is_none());
    assert!(core_after.build.attention.get(&d).is_some_and(|a| a.text.contains("moved on GitHub")));
    drop(core_after);

    // 2. BuildRetryHandler proposes v2 for push AND re-proposes its pr_create child in one transaction!
    let v2_push = run_build_retry_with_repo(&shared, &repo, push_id).await;
    assert_ne!(v2_push.effect_id, push_id);
    assert!(v2_push.op_key.ends_with(":v2"), "expected :v2 op_key, got {}", v2_push.op_key);
    assert_eq!(v2_push.state, EffectState::Proposed);
    let v2_pr_id = {
        let core = shared.lock();
        let (all, _) = cefx::list_effects(core.store.conn(), Some(&d), None, 50, None).unwrap();
        let v2_pr = all.iter().find(|e| e.parent == Some(v2_push.effect_id) && e.kind == EffectKind::PrCreate).expect("retry of push must re-propose its pr_create child");
        assert!(v2_pr.op_key.ends_with(":v2"));
        v2_pr.effect
    };

    // 3. E14 retry: Unknown at MAX_SENDS (3) with absence_proved_at set on the current v2_pr -> proposes v3!
    {
        let core = shared.lock();
        let at = core.clock.wall();
        core.store
            .conn()
            .execute("UPDATE exec_effects SET state = 'unknown', sends = 3, absence_proved_at = ?2, updated_at = ?2 WHERE effect_id = ?1", params![v2_pr_id.hex(), at])
            .unwrap();
    }
    let v3_pr_e14 = run_build_retry(&shared, v2_pr_id);
    assert!(v3_pr_e14.op_key.ends_with(":v3"), "expected :v3, got {}", v3_pr_e14.op_key);
    assert_eq!(v3_pr_e14.state, EffectState::Proposed);
    assert_eq!(cefx::get(shared.lock().store.conn(), v2_pr_id).unwrap().unwrap().state, EffectState::Failed);
}

#[tokio::test]
async fn address_chain_rebase_lease_and_comment_effects() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("addr-rebase");
    let repo = TestRepo::new("addr-rebase");
    let cfg = super::config::from_value(
        None,
        json!({
            "repos": {
                "acme/api": { "checkout": repo.clone.display().to_string(), "base": "main" }
            },
            "builder": { "agent": "claude" },
            "checker": { "agent": "codex" },
            "update": "rebase"
        }),
        None,
    )
    .unwrap();
    let d = open_build_docket(&shared, "Build Address Rebase");
    let (tip, rb, rb_bytes) = repo.make_bundle("wh/D-addr", "fix.txt", "fixed\n", "fix: review feedback");

    let mut t = make_task(&d, &repo.base);
    t.pr_number = Some(77);
    t.pr_url = Some("https://github.com/acme/api/pull/77".into());
    t.pushed_head = Some(repo.base.as_str().to_string());
    t.built_head = Some(tip.as_str().to_string());
    t.checked_head = Some(tip.as_str().to_string());
    t.rounds = 1;
    t.round = Some(json!({
        "n": 1,
        "items": ["thread:101", "review:202"],
        "update": "rebase",
        "from": repo.base.as_str(),
        "summary": "1 thread, 1 review",
        "open": {
            "me": "alice",
            "head": repo.base.as_str(),
            "base": "main",
            "base_oid": repo.base.as_str(),
            "threads": [{ "comment_id": 101, "author": "dana", "path": "fix.txt", "line": 1, "body": "Fix typo.", "comments": [{ "id": 101, "author": "dana", "body": "Fix typo." }] }],
            "reviews": [{ "id": 202, "author": "dana", "state": "CHANGES_REQUESTED", "body": "Please fix.", "url": "https://github.com/acme/api/pull/77#pullrequestreview-202" }],
            "comments": [],
            "rerequest": ["dana"],
            "checks": [],
            "base_state": "behind"
        }
    }));
    t.extra.insert("v2_built_bundle".into(), serde_json::to_value(&rb).unwrap());
    t.extra.insert(
        "v2_replies_text".into(),
        json!(
            serde_json::to_string(&json!({
                "replies": [{ "comment_id": 101, "body": "Fixed typo in fix.txt." }],
                "answers": [{ "kind": "review", "id": 202, "author": "dana", "url": "https://github.com/acme/api/pull/77#pullrequestreview-202", "body": "Fixed the typo." }],
                "rerequest": ["dana"],
                "summary": "Fixed typo and rebased onto main."
            }))
            .unwrap()
        ),
    );
    {
        let mut core = shared.lock();
        put_blob(&mut core, &rb_bytes);
        save(&mut core, &mut t).unwrap();
    }

    befx::propose_and_ask_push(&shared, &cfg, &mut t).await.unwrap();
    assert_eq!(t.phase(), "push_gate");
    let chain = t.extra.get("v2_address_chain").unwrap().clone();
    let push_id = EffectId::parse(chain["push"].as_str().unwrap()).unwrap();
    let reply_id = EffectId::parse(chain["replies"][0].as_str().unwrap()).unwrap();
    let issue_id = EffectId::parse(chain["issue_comment"].as_str().unwrap()).unwrap();
    let rev_id = EffectId::parse(chain["reviewers_request"].as_str().unwrap()).unwrap();

    {
        let core = shared.lock();
        let c = core.store.conn();
        match cefx::payload_of(c, &cefx::get(c, push_id).unwrap().unwrap().payload).unwrap() {
            Payload::Push { rewrite, lease, new, .. } => {
                assert!(rewrite, "rebase address round must set rewrite: true");
                assert_eq!(lease.as_ref().map(|o| o.as_str()), Some(repo.base.as_str()));
                assert_eq!(new, tip);
            }
            other => panic!("expected Push, got {other:?}"),
        }
        match cefx::payload_of(c, &cefx::get(c, reply_id).unwrap().unwrap().payload).unwrap() {
            Payload::CommentReply { reply_to, body, .. } => {
                assert_eq!(reply_to, 101);
                assert!(body.contains("<!-- wh-effect "));
            }
            other => panic!("expected CommentReply, got {other:?}"),
        }
        match cefx::payload_of(c, &cefx::get(c, issue_id).unwrap().unwrap().payload).unwrap() {
            Payload::IssueComment { number, body, .. } => {
                assert_eq!(number, 77);
                assert!(body.contains("<!-- wh-effect "));
            }
            other => panic!("expected IssueComment, got {other:?}"),
        }
    }

    befx::authorize_push(&shared, &cfg, &mut t).await.unwrap();
    assert_eq!(t.phase(), "pushing");
    save(&mut shared.lock(), &mut t).unwrap();

    for (id, receipt) in [
        (push_id, ProviderReceipt::Pushed { branch: t.branch.clone().unwrap(), sha: tip.clone() }),
        (reply_id, ProviderReceipt::Comment { id: 501, url: "https://github.com/acme/api/pull/77#discussion_r501".into() }),
        (issue_id, ProviderReceipt::Comment { id: 502, url: "https://github.com/acme/api/pull/77#issuecomment-502".into() }),
        (rev_id, ProviderReceipt::Requested { reviewers: vec!["dana".into()] }),
    ] {
        let view = {
            let core = shared.lock();
            let at = core.clock.wall();
            core.store
                .conn()
                .execute(
                    "UPDATE exec_effects SET state = 'confirmed', receipt = ?2, revision = revision + 1, updated_at = ?3 WHERE effect_id = ?1",
                    params![id.hex(), serde_json::to_string(&receipt).unwrap(), at],
                )
                .unwrap();
            cviews::effect_view(core.store.conn(), id).unwrap().unwrap()
        };
        befx::on_effect(&shared, &view).await.unwrap();
    }

    let final_t = get(&shared.lock(), &d).unwrap().unwrap();
    assert_eq!(final_t.state, "open");
    assert_eq!(final_t.phase, None);
    assert!(final_t.round.is_none());
    assert_eq!(final_t.pushed_head.as_deref(), Some(tip.as_str()));
    assert!(final_t.seen.contains(&"thread:101".to_string()));
    assert!(final_t.seen.contains(&"review:202".to_string()));
}

#[tokio::test]
async fn retry_of_comment_reply_updates_wh_effect_marker() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("reply-marker");
    let d = open_build_docket(&shared, "Build Reply Marker");
    let old_key = format!("build:{d}:comment_reply:1:101:v1");
    let old_body = format!("Fixed it.\n\n{}", effect_marker(&old_key));
    let e1_id = {
        let mut core = shared.lock();
        let at = core.clock.wall();
        let (eid, _) = core
            .commit(&[Who::Hub], |tx, s| {
                cefx::propose_at(
                    tx,
                    s,
                    &cefx::Proposal {
                        op_key: old_key.clone(),
                        controller: "build",
                        docket: d.clone(),
                        run: None,
                        repo: "acme/api".into(),
                        target: "pr#77/comment#101".into(),
                        parent: None,
                        payload: Payload::CommentReply { repo: "acme/api".into(), pr: 77, reply_to: 101, body: old_body },
                    },
                    &at,
                )
            })
            .unwrap();
        core.store.conn().execute("UPDATE exec_effects SET state = 'failed', reason = 'provider_transient' WHERE effect_id = ?1", [eid.hex()]).unwrap();
        let mut t = Task {
            docket: d.clone(),
            key: d.clone(),
            repo: "acme/api".into(),
            state: "active".into(),
            phase: Some("pushing".into()),
            engine: Some("v2".into()),
            ..Default::default()
        };
        t.extra.insert(
            "v2_address_chain".into(),
            json!({
                "round": 1,
                "version": 1,
                "head": "0000000000000000000000000000000000000001",
                "branch": "wh/d-reply",
                "root": eid.hex(),
                "root_digest": Digest::of(b"r").as_str(),
                "replies": [eid.hex()],
                "confirmed": [],
                "failed_replies": []
            }),
        );
        save(&mut core, &mut t).unwrap();
        eid
    };

    let e2 = run_build_retry(&shared, e1_id);
    let new_key = format!("build:{d}:comment_reply:1:101:v2");
    assert_eq!(e2.op_key, new_key);
    let core = shared.lock();
    match cefx::payload_of(core.store.conn(), &e2.payload).unwrap() {
        Payload::CommentReply { body, .. } => {
            assert!(body.contains(&effect_marker(&new_key)), "retry must rewrite wh-effect marker to v2");
            assert!(!body.contains(&effect_marker(&old_key)), "old v1 marker must be replaced");
        }
        other => panic!("expected CommentReply, got {other:?}"),
    }
}

#[tokio::test]
async fn t15_disagreement_keeps_gate_closed_and_triggers_fix_round() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (shared, dir) = test_hub("t15-disagree");
    let settings_path = dir.0.join("settings.json");
    let _env = crate::settings::EnvGuard::set(&[("WH_CONFIG", Some(&dir.0)), ("WH_SETTINGS", Some(&settings_path))]);
    let repo = TestRepo::new("t15-disagree");
    let cfg = super::config::from_value(
        None,
        json!({
            "repos": {
                "acme/api": {
                    "checkout": repo.clone.display().to_string(),
                    "base": "main",
                    "checks": { "unit": { "run": "false", "timeout": 30, "required": true } }
                }
            },
            "builder": { "agent": "claude" },
            "checker": { "agent": "codex" },
            "fix_loops": 2
        }),
        None,
    )
    .unwrap();
    let remote = enroll_worker(&shared, "mbp", "remote", TrustClass::Owner, v2::WRITABLE_FEATURES, &["acme/api"]);
    let d = open_build_docket(&shared, "Build T15 Disagreement");
    let (tip, rb, rb_bytes) = repo.make_bundle("wh/t15-dis", "change.txt", "v1\n", "feat: t15 disagree");

    let mut t = make_task(&d, &repo.base);
    t.built_head = Some(tip.as_str().to_string());
    t.checked_head = Some(tip.as_str().to_string());
    t.extra.insert("v2_built_bundle".into(), serde_json::to_value(&rb).unwrap());
    {
        let mut core = shared.lock();
        put_blob(&mut core, &rb_bytes);
        std::fs::write(
            &settings_path,
            serde_json::to_string_pretty(&json!({
                "review": { "repos": { "acme/api": { "checkout": repo.clone.display().to_string() } } },
                "build": {
                    "repos": {
                        "acme/api": {
                            "checkout": repo.clone.display().to_string(),
                            "checks": { "unit": { "run": "false", "timeout": 30, "required": true } }
                        }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let at = core.clock.wall();
        core.store
            .conn()
            .execute(
                "INSERT INTO exec_lineages (lineage, repo, docket, worker_id, generation, state, created_at, updated_at) \
                 VALUES (?1, 'acme/api', ?2, ?3, 1, 'live', ?4, ?4)",
                params![t.lineage(), d, remote.hex(), at],
            )
            .unwrap();
        drop(core);
        let lin = t.lineage();
        let run_id = v2::submit_role(
            &shared,
            &cfg,
            &mut t,
            "builder",
            RoleSpec { kind: RoleKind::Builder, instance: Some(format!("build:{d}/builder")), label: Some("Build builder".into()), round: None },
            WorkspaceSpec::Git { repo: "acme/api".into(), base: Some(repo.base.clone()), head: tip.clone(), mode: IsolationMode::Writable, lineage: Some(lin) },
            &cfg.builder,
            None,
            "Build it.",
            &[],
            Vec::new(),
            v2::WRITABLE_FEATURES,
            None,
            None,
        )
        .unwrap();
        let mut core = shared.lock();
        let at = core.clock.wall();
        core.store
            .conn()
            .execute(
                "INSERT INTO exec_results (run_id, n, name, version, marker, files, bundle, disposition, at) \
                 VALUES (?1, 1, 'built', 1, 'BUILT', '[]', ?2, 'admitted', ?3)",
                params![run_id.hex(), serde_json::to_string(&rb).unwrap(), at],
            )
            .unwrap();
        // Remote worker reports PASS even though control-plane command (`false`) fails!
        core.append(
            &d,
            "observed",
            &Who::Hub,
            Some("unit passed on mbp".into()),
            json!({
                "what": "check-report",
                "name": "unit",
                "head": tip.as_str(),
                "ok": true,
                "exit": 0,
                "dirty": false,
                "digest": crate::checks::def_digest("unit", "false", 30),
                "worker_label": "mbp",
            }),
        )
        .unwrap();
        save(&mut core, &mut t).unwrap();
    }

    v2::start_checks(&shared, &cfg, &mut t).await.unwrap();
    v2::step(&shared, &cfg, &mut t).await.unwrap();
    assert_eq!(t.extra.get("v2_check_mode").and_then(Value::as_str), Some("repeating"));
    for _ in 0..80 {
        if !crate::checks::running(&d) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!crate::checks::running(&d));

    // Control-plane repeat failed -> gate stays closed and builder gets a fix round!
    v2::step(&shared, &cfg, &mut t).await.unwrap();
    assert_eq!(t.phase(), "building");
    assert_eq!(t.fix_used, 1);
    let entries: Vec<_> = shared.lock().store.entries(&d).unwrap().iter().filter_map(|s| s.entry().ok()).collect();
    let specs = super::steps::specs(&cfg, &t);
    assert!(crate::checks::passed_at(&specs, &entries, tip.as_str()).is_err(), "T15: failed repeat keeps gate closed");
}

#[tokio::test]
async fn pr_reuse_and_unknown_recovery_and_nonblocking_reviewers_failure() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("reuse-and-25-9");
    let repo = TestRepo::new("reuse-and-25-9");
    let cfg = test_cfg(&repo.clone);
    let d = open_build_docket(&shared, "Build Reuse and 25.9");
    let (tip, rb, rb_bytes) = repo.make_bundle("wh/D-reuse", "a.txt", "ok\n", "feat: reuse");

    let mut t = make_task(&d, &repo.base);
    t.built_head = Some(tip.as_str().to_string());
    t.checked_head = Some(tip.as_str().to_string());
    t.extra.insert("v2_built_bundle".into(), serde_json::to_value(&rb).unwrap());
    t.extra.insert("v2_pr_json_text".into(), json!(serde_json::to_string(&json!({ "title": "Reuse PR", "body": "Body." })).unwrap()));
    {
        let mut core = shared.lock();
        put_blob(&mut core, &rb_bytes);
        save(&mut core, &mut t).unwrap();
    }

    befx::propose_and_ask_open(&shared, &cfg, &mut t).await.unwrap();
    let chain = t.extra.get("v2_open_chain").unwrap().clone();
    let push_id = EffectId::parse(chain["push"].as_str().unwrap()).unwrap();
    let pr_id = EffectId::parse(chain["pr_create"].as_str().unwrap()).unwrap();
    let rev_id = EffectId::parse(chain["reviewers_request"].as_str().unwrap()).unwrap();
    befx::authorize_open(&shared, &cfg, &mut t).await.unwrap();
    save(&mut shared.lock(), &mut t).unwrap();

    // 1. push confirms, then pr_create drops reply -> Unknown sets attention while staying `opening`.
    {
        let view = {
            let core = shared.lock();
            let at = core.clock.wall();
            let receipt = ProviderReceipt::Pushed { branch: t.branch.clone().unwrap(), sha: tip.clone() };
            core.store
                .conn()
                .execute(
                    "UPDATE exec_effects SET state = 'confirmed', receipt = ?2, updated_at = ?3 WHERE effect_id = ?1",
                    params![push_id.hex(), serde_json::to_string(&receipt).unwrap(), at],
                )
                .unwrap();
            cviews::effect_view(core.store.conn(), push_id).unwrap().unwrap()
        };
        befx::on_effect(&shared, &view).await.unwrap();

        let unk_view = {
            let core = shared.lock();
            let at = core.clock.wall();
            core.store
                .conn()
                .execute("UPDATE exec_effects SET state = 'unknown', reason = 'lookup_needed', updated_at = ?2 WHERE effect_id = ?1", params![pr_id.hex(), at])
                .unwrap();
            cviews::effect_view(core.store.conn(), pr_id).unwrap().unwrap()
        };
        befx::on_effect(&shared, &unk_view).await.unwrap();
        let mut t_unk = get(&shared.lock(), &d).unwrap().unwrap();
        assert_eq!(t_unk.phase(), "opening");
        let att_unk = befx::step_opening(&shared, &cfg, &mut t_unk).await.unwrap();
        assert_eq!(att_unk.as_ref().map(|a| a.kind.as_str()), Some("effect-unknown"));
    }

    // 2. E9 lookup confirms PR with reused: true -> clears attention and opens Build!
    {
        let reuse_view = {
            let core = shared.lock();
            let at = core.clock.wall();
            let receipt = ProviderReceipt::Pr { number: 88, url: "https://github.com/acme/api/pull/88".into(), reused: true };
            core.store
                .conn()
                .execute(
                    "UPDATE exec_effects SET state = 'confirmed', receipt = ?2, updated_at = ?3 WHERE effect_id = ?1",
                    params![pr_id.hex(), serde_json::to_string(&receipt).unwrap(), at],
                )
                .unwrap();
            cviews::effect_view(core.store.conn(), pr_id).unwrap().unwrap()
        };
        befx::on_effect(&shared, &reuse_view).await.unwrap();
        let core = shared.lock();
        let opened = get(&core, &d).unwrap().unwrap();
        assert_eq!(opened.state, "open");
        assert_eq!(opened.pr_number, Some(88));
        assert!(!core.build.attention.contains_key(&d), "confirming PR clears unknown attention");
    }

    // 3. reviewers_request Failed sets attention, does NOT revert open PR!
    {
        let rev_fail = {
            let core = shared.lock();
            let at = core.clock.wall();
            core.store
                .conn()
                .execute(
                    "UPDATE exec_effects SET state = 'failed', reason = 'provider_refused', detail = 'not a collaborator', updated_at = ?2 WHERE effect_id = ?1",
                    params![rev_id.hex(), at],
                )
                .unwrap();
            cviews::effect_view(core.store.conn(), rev_id).unwrap().unwrap()
        };
        befx::on_effect(&shared, &rev_fail).await.unwrap();
        let core = shared.lock();
        assert_eq!(get(&core, &d).unwrap().unwrap().state, "open");
        assert!(core.build.attention.get(&d).is_some_and(|a| a.text.contains("not a collaborator")));
    }
}

#[test]
fn build_sources_pass_25_2_grep_rule() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/build");
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|s| s.to_str()) != Some("rs") || path.file_name().and_then(|s| s.to_str()) == Some("v2_tests.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let non_test = text.split("#[cfg(test)]").next().unwrap_or(&text);
        let name = path.file_name().unwrap().to_str().unwrap();
        if name != "steps.rs" && name != "address.rs" {
            assert!(!non_test.contains("git(") || !non_test.contains("&[\"push\""), "{name} must not call git push");
            assert!(!non_test.contains("pr\", \"create"), "{name} must not call gh pr create");
            assert!(!non_test.contains("\"-X\", \"POST\""), "{name} must not call gh api -X POST");
        }
    }
}

// ===================== Regression tests =====================================

/// An embedded worker enrolled before projects was added keeps its
/// old grant unless `enroll_embedded` upgrades missing `projects` to `["*"]`,
/// while preserving an explicit custom `projects` list.
#[test]
fn r1_1_existing_embedded_grant_upgraded_with_projects() {
    let (shared, _dir) = test_hub("r1-1");
    let core = shared.lock();
    let c = core.store.conn();
    let wid = WorkerId(cs::new_id());
    let old = json!({ "revision": 1, "roles": ["agent", "reviewer", "checker", "builder", "helper"], "max_slots": u32::MAX, "trust": "owner" });
    c.execute(
        "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, created_at, updated_at) VALUES (?1, 'embedded', 'hub', 'k', 1, 'active', ?2, 'x', 'x')",
        params![wid.hex(), old.to_string()],
    )
    .unwrap();
    c.execute("INSERT OR REPLACE INTO meta (k, v) VALUES ('exec.embedded_worker', ?1)", [wid.hex()]).unwrap();

    cs::enroll_embedded(c, wid, "hub", "k2", "y").unwrap();
    let g_str: String = c.query_row("SELECT grant_json FROM exec_workers WHERE worker_id = ?1", [wid.hex()], |r| r.get(0)).unwrap();
    let grant: Grant = serde_json::from_str(&g_str).unwrap();
    assert!(grant.projects.contains("*"), "upgraded embedded grant must include projects: [\"*\"], got {g_str}");
    assert_eq!(grant.revision, 2, "one-shot embedded grant upgrade must bump revision, got {g_str}");

    // An explicit custom projects grant must not be overwritten on re-enroll.
    let custom = json!({ "revision": 2, "projects": ["acme/*"], "roles": ["builder"], "max_slots": 4, "trust": "owner" });
    c.execute("UPDATE exec_workers SET grant_json = ?2 WHERE worker_id = ?1", params![wid.hex(), custom.to_string()]).unwrap();
    cs::enroll_embedded(c, wid, "hub", "k3", "z").unwrap();
    let g_after: String = c.query_row("SELECT grant_json FROM exec_workers WHERE worker_id = ?1", [wid.hex()], |r| r.get(0)).unwrap();
    let grant_after: Grant = serde_json::from_str(&g_after).unwrap();
    assert_eq!(grant_after.projects, ["acme/*".to_string()].into_iter().collect());
}

fn set_effect_state(shared: &Shared, id: EffectId, state: &str, reason: Option<&str>, receipt: Option<ProviderReceipt>) -> crate::execution::effect::EffectView {
    let core = shared.lock();
    let at = core.clock.wall();
    core.store
        .conn()
        .execute(
            "UPDATE exec_effects SET state = ?2, reason = ?3, receipt = ?4, revision = revision + 1, updated_at = ?5 WHERE effect_id = ?1",
            params![id.hex(), state, reason, receipt.map(|r| serde_json::to_string(&r).unwrap()), at],
        )
        .unwrap();
    cviews::effect_view(core.store.conn(), id).unwrap().unwrap()
}

/// Discard after push confirmed while pr_create and reviewers_request
/// are still Authorized must invalidate every remaining member, and any late
/// confirmation must leave the Build discarded without opening a PR or canceling
/// runs for a finished/non-current chain.
#[tokio::test]
async fn r1_3_discard_mid_chain_invalidates_pr_and_never_resurrects() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("r1-3-p2");
    let repo = TestRepo::new("r1-3-p2");
    let cfg = test_cfg(&repo.clone);
    let d = open_build_docket(&shared, "Build R1-3 P2");
    let (tip, rb, rb_bytes) = repo.make_bundle("wh/D-r13", "f.txt", "hello\n", "feat: add f");
    let mut t = make_task(&d, &repo.base);
    t.built_head = Some(tip.as_str().to_string());
    t.checked_head = Some(tip.as_str().to_string());
    t.extra.insert("v2_built_bundle".into(), serde_json::to_value(&rb).unwrap());
    t.extra.insert("v2_pr_json_text".into(), json!(serde_json::to_string(&json!({ "title": "Add retry backoff", "body": "Adds retry backoff." })).unwrap()));
    {
        let mut core = shared.lock();
        put_blob(&mut core, &rb_bytes);
        save(&mut core, &mut t).unwrap();
    }
    befx::propose_and_ask_open(&shared, &cfg, &mut t).await.unwrap();
    befx::authorize_open(&shared, &cfg, &mut t).await.unwrap();
    save(&mut shared.lock(), &mut t).unwrap();
    let chain = t.extra.get("v2_open_chain").unwrap().clone();
    let push_id = EffectId::parse(chain["push"].as_str().unwrap()).unwrap();
    let pr_id = EffectId::parse(chain["pr_create"].as_str().unwrap()).unwrap();
    let rr_id = EffectId::parse(chain["reviewers_request"].as_str().unwrap()).unwrap();

    // Push confirms; pr_create and reviewers_request are still Authorized.
    let v = set_effect_state(&shared, push_id, "confirmed", None, Some(ProviderReceipt::Pushed { branch: t.branch.clone().unwrap(), sha: tip.clone() }));
    befx::on_effect(&shared, &v).await.unwrap();

    // Owner discards while the PR is pending.
    let mut t = get(&shared.lock(), &d).unwrap().unwrap();
    super::steps::discard(&shared, &mut t, "you discarded it").await.unwrap();
    save(&mut shared.lock(), &mut t).unwrap();
    let pr_state = cefx::get(shared.lock().store.conn(), pr_id).unwrap().unwrap().state;
    let rr_state = cefx::get(shared.lock().store.conn(), rr_id).unwrap().unwrap().state;
    assert_eq!(pr_state, EffectState::Invalidated, "pr_create must be invalidated on discard");
    assert_eq!(rr_state, EffectState::Invalidated, "reviewers_request must be invalidated on discard");

    // Even if a late confirmation arrives for pr_create, on_effect ignores it and never resurrects the Build.
    let late = set_effect_state(&shared, pr_id, "confirmed", None, Some(ProviderReceipt::Pr { number: 9, url: "https://github.com/acme/api/pull/9".into(), reused: false }));
    befx::on_effect(&shared, &late).await.unwrap();
    let after = get(&shared.lock(), &d).unwrap().unwrap();
    assert_eq!(after.state, "discarded", "discarded Build must never be resurrected as open");
    assert_eq!(after.pr_number, None, "late PR confirmation must not populate pr_number on a discarded Build");
}

/// Discard mid-address chain invalidates remaining replies/comment/rerequest,
/// and `on_effect` ignores effects from a chain that is no longer the current one.
#[tokio::test]
async fn r1_3_discard_mid_address_chain_and_stale_chain_ignored() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("r1-3-addr");
    let repo = TestRepo::new("r1-3-addr");
    let cfg = test_cfg(&repo.clone);
    let d = open_build_docket(&shared, "Build R1-3 Addr");
    let (tip, rb, rb_bytes) = repo.make_bundle("wh/D-r13a", "fix.txt", "fixed\n", "fix: feedback");
    let mut t = make_task(&d, &repo.base);
    t.pr_number = Some(77);
    t.pushed_head = Some(repo.base.as_str().to_string());
    t.built_head = Some(tip.as_str().to_string());
    t.checked_head = Some(tip.as_str().to_string());
    t.rounds = 1;
    t.round = Some(json!({
        "n": 1, "items": ["thread:101"], "update": null, "from": repo.base.as_str(), "summary": "1 thread",
        "open": { "me": "alice", "head": repo.base.as_str(), "base": "main", "base_oid": repo.base.as_str(),
            "threads": [{ "comment_id": 101, "author": "dana", "path": "fix.txt", "line": 1, "body": "Fix.", "comments": [{ "id": 101, "author": "dana", "body": "Fix." }] }],
            "reviews": [], "comments": [], "rerequest": ["dana"], "checks": [], "base_state": null }
    }));
    t.extra.insert("v2_built_bundle".into(), serde_json::to_value(&rb).unwrap());
    t.extra.insert(
        "v2_replies_text".into(),
        json!(serde_json::to_string(&json!({ "replies": [{ "comment_id": 101, "body": "Fixed in fix.txt." }], "answers": [], "rerequest": ["dana"], "summary": "x" })).unwrap()),
    );
    {
        let mut core = shared.lock();
        put_blob(&mut core, &rb_bytes);
        save(&mut core, &mut t).unwrap();
    }
    befx::propose_and_ask_push(&shared, &cfg, &mut t).await.unwrap();
    befx::authorize_push(&shared, &cfg, &mut t).await.unwrap();
    save(&mut shared.lock(), &mut t).unwrap();
    let chain = t.extra.get("v2_address_chain").unwrap().clone();
    let push_id = EffectId::parse(chain["push"].as_str().unwrap()).unwrap();
    let reply_id = EffectId::parse(chain["replies"][0].as_str().unwrap()).unwrap();
    let rr_id = EffectId::parse(chain["reviewers_request"].as_str().unwrap()).unwrap();

    // Push confirms; replies and reviewers_request are still Authorized.
    let v = set_effect_state(&shared, push_id, "confirmed", None, Some(ProviderReceipt::Pushed { branch: t.branch.clone().unwrap(), sha: tip.clone() }));
    befx::on_effect(&shared, &v).await.unwrap();

    // Simulate a stale open-chain PrCreate (not in current v2_open_chain) arriving while Build is active:
    // on_effect must ignore it and NOT set state = open or clear phase!
    let stale_pr_id = {
        let mut core = shared.lock();
        let at = core.clock.wall();
        let body_digest = Digest::of(b"stale body");
        core.commit(&[Who::Hub], |tx, s| {
            tx.put_blob(body_digest.hex(), b"stale body", &at)?;
            cefx::propose_at(
                tx,
                s,
                &cefx::Proposal {
                    op_key: format!("build:{d}:open:pr:stale:v1"),
                    controller: "build",
                    docket: d.clone(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api (stale)".into(),
                    payload: Payload::PrCreate {
                        repo: "acme/api".into(),
                        base: "main".into(),
                        branch: "stale".into(),
                        head: tip.clone(),
                        title: "Stale PR".into(),
                        body: body_digest.clone(),
                        draft: true,
                    },
                    parent: None,
                },
                &at,
            )
        })
        .unwrap()
        .0
    };
    let stale_view =
        set_effect_state(&shared, stale_pr_id, "confirmed", None, Some(ProviderReceipt::Pr { number: 999, url: "https://github.com/acme/api/pull/999".into(), reused: false }));
    befx::on_effect(&shared, &stale_view).await.unwrap();
    let mid = get(&shared.lock(), &d).unwrap().unwrap();
    assert_eq!(mid.state, "active", "stale non-current PrCreate must not flip Build to open");
    assert_eq!(mid.pr_number, Some(77), "stale non-current PrCreate must not alter pr_number");

    // Now discard mid-address chain: reply and reviewers_request must both be Invalidated.
    let mut t = get(&shared.lock(), &d).unwrap().unwrap();
    super::steps::discard(&shared, &mut t, "dropped").await.unwrap();
    save(&mut shared.lock(), &mut t).unwrap();
    assert_eq!(cefx::get(shared.lock().store.conn(), reply_id).unwrap().unwrap().state, EffectState::Invalidated);
    assert_eq!(cefx::get(shared.lock().store.conn(), rr_id).unwrap().unwrap().state, EffectState::Invalidated);
}

/// An address round's push fails -> children invalidated (`parent_failed`);
/// owner retries the push -> retry handler re-proposes the invalidated replies,
/// issue_comment, and reviewers_request under the retried push -> confirming
/// the retried chain completes the round cleanly.
#[tokio::test]
async fn r1_4_address_push_retry_reproposes_children_and_completes_round() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("r1-4-p1");
    let repo = TestRepo::new("r1-4-p1");
    let cfg = test_cfg(&repo.clone);
    let d = open_build_docket(&shared, "Build R1-4 P1");
    let (tip, rb, rb_bytes) = repo.make_bundle("wh/D-r14p1", "fix.txt", "fixed\n", "fix: review feedback");
    let mut t = make_task(&d, &repo.base);
    t.pr_number = Some(77);
    t.pushed_head = Some(repo.base.as_str().to_string());
    t.built_head = Some(tip.as_str().to_string());
    t.checked_head = Some(tip.as_str().to_string());
    t.rounds = 1;
    t.round = Some(json!({
        "n": 1, "items": ["thread:101", "review:7"], "update": null, "from": repo.base.as_str(), "summary": "1 thread, 1 review",
        "open": { "me": "alice", "head": repo.base.as_str(), "base": "main", "base_oid": repo.base.as_str(),
            "threads": [{ "comment_id": 101, "author": "dana", "path": "fix.txt", "line": 1, "body": "Fix typo.", "comments": [{ "id": 101, "author": "dana", "body": "Fix typo." }] }],
            "reviews": [{ "id": 7, "url": "https://github.com/acme/api/pull/77#pullrequestreview-7", "author": "dana", "state": "CHANGES_REQUESTED", "body": "Add a test." }],
            "comments": [], "rerequest": ["dana"], "checks": [], "base_state": null }
    }));
    t.extra.insert("v2_built_bundle".into(), serde_json::to_value(&rb).unwrap());
    t.extra.insert(
        "v2_replies_text".into(),
        json!(
            serde_json::to_string(&json!({
                "replies": [{ "comment_id": 101, "body": "Fixed typo in fix.txt." }],
                "answers": [{ "url": "https://github.com/acme/api/pull/77#pullrequestreview-7", "label": "dana's review", "body": "Added a test." }],
                "rerequest": ["dana"],
                "summary": "x"
            }))
            .unwrap()
        ),
    );
    {
        let mut core = shared.lock();
        put_blob(&mut core, &rb_bytes);
        save(&mut core, &mut t).unwrap();
    }
    befx::propose_and_ask_push(&shared, &cfg, &mut t).await.unwrap();
    befx::authorize_push(&shared, &cfg, &mut t).await.unwrap();
    save(&mut shared.lock(), &mut t).unwrap();
    let chain = t.extra.get("v2_address_chain").unwrap().clone();
    let push_id = EffectId::parse(chain["push"].as_str().unwrap()).unwrap();
    let reply_id = EffectId::parse(chain["replies"][0].as_str().unwrap()).unwrap();
    let ic_id = EffectId::parse(chain["issue_comment"].as_str().unwrap()).unwrap();
    let rr_id = EffectId::parse(chain["reviewers_request"].as_str().unwrap()).unwrap();

    // Publisher: push fails; cascade parent_failed to children.
    let fail_view = set_effect_state(&shared, push_id, "failed", Some("provider_refused"), None);
    {
        let mut core = shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| cefx::cascade_parent_failed(tx, s, push_id, &at).map(|_| ())).unwrap();
    }
    befx::on_effect(&shared, &fail_view).await.unwrap();
    assert_eq!(cefx::get(shared.lock().store.conn(), reply_id).unwrap().unwrap().state, EffectState::Invalidated);
    assert_eq!(cefx::get(shared.lock().store.conn(), ic_id).unwrap().unwrap().state, EffectState::Invalidated);
    assert_eq!(cefx::get(shared.lock().store.conn(), rr_id).unwrap().unwrap().state, EffectState::Invalidated);

    // Owner retries the push: must re-propose invalidated reply, issue_comment, and reviewers_request under v2_push.
    let v2_push = run_build_retry_with_repo(&shared, &repo, push_id).await;
    let children: Vec<_> = {
        let core = shared.lock();
        let (all, _) = cefx::list_effects(core.store.conn(), Some(&d), None, 50, None).unwrap();
        all.into_iter().filter(|e| e.parent == Some(v2_push.effect_id)).collect()
    };
    assert_eq!(children.len(), 3, "retried address push must re-propose reply, issue_comment, and reviewers_request as direct children");

    // Owner authorizes the retried push (cascades to all 3 children) and publisher confirms them.
    {
        let mut core = shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let basis = crate::execution::effect::Basis { kind: crate::execution::effect::BasisKind::Approval, entry: None, detail: "retry".into() };
            cefx::authorize_checked(tx, s, v2_push.effect_id, basis, None, &at)
        })
        .unwrap();
    }
    let ok_push = set_effect_state(&shared, v2_push.effect_id, "confirmed", None, Some(ProviderReceipt::Pushed { branch: t.branch.clone().unwrap(), sha: tip.clone() }));
    befx::on_effect(&shared, &ok_push).await.unwrap();
    for ch in &children {
        assert_eq!(cefx::get(shared.lock().store.conn(), ch.effect).unwrap().unwrap().state, EffectState::Authorized);
        let receipt = match ch.kind {
            EffectKind::ReviewersRequest => ProviderReceipt::Requested { reviewers: vec!["dana".into()] },
            _ => ProviderReceipt::Comment { id: 1, url: "https://github.com/acme/api/pull/77#c1".into() },
        };
        let ok_ch = set_effect_state(&shared, ch.effect, "confirmed", None, Some(receipt));
        befx::on_effect(&shared, &ok_ch).await.unwrap();
    }
    let after = get(&shared.lock(), &d).unwrap().unwrap();
    assert_eq!(after.state, "open", "retried address round must finish cleanly");
    assert!(after.round.is_none(), "round must be cleared once retried push and replies confirm");
}

/// Replies, issue_comment, and reviewers_request hang directly off the push
/// (not off each other), so a failed comment_reply leaves sibling replies,
/// issue_comment, and reviewers_request standing.
#[tokio::test]
async fn r1_4_failed_comment_reply_leaves_sibling_replies_standing() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("r1-4-sib");
    let repo = TestRepo::new("r1-4-sib");
    let cfg = test_cfg(&repo.clone);
    let d = open_build_docket(&shared, "Build R1-4 Sib");
    let (tip, rb, rb_bytes) = repo.make_bundle("wh/D-r14s", "fix.txt", "fixed\n", "fix: two threads");
    let mut t = make_task(&d, &repo.base);
    t.pr_number = Some(78);
    t.pushed_head = Some(repo.base.as_str().to_string());
    t.built_head = Some(tip.as_str().to_string());
    t.checked_head = Some(tip.as_str().to_string());
    t.rounds = 1;
    t.round = Some(json!({
        "n": 1, "items": ["thread:101", "thread:102", "review:7"], "update": null, "from": repo.base.as_str(), "summary": "2 threads",
        "open": { "me": "alice", "head": repo.base.as_str(), "base": "main", "base_oid": repo.base.as_str(),
            "threads": [
                { "comment_id": 101, "author": "dana", "path": "fix.txt", "line": 1, "body": "First.", "comments": [{ "id": 101, "author": "dana", "body": "First." }] },
                { "comment_id": 102, "author": "dana", "path": "fix.txt", "line": 2, "body": "Second.", "comments": [{ "id": 102, "author": "dana", "body": "Second." }] }
            ],
            "reviews": [{ "id": 7, "url": "https://github.com/acme/api/pull/78#pullrequestreview-7", "author": "dana", "state": "CHANGES_REQUESTED", "body": "Fix." }],
            "comments": [], "rerequest": ["dana"], "checks": [], "base_state": null }
    }));
    t.extra.insert("v2_built_bundle".into(), serde_json::to_value(&rb).unwrap());
    t.extra.insert(
        "v2_replies_text".into(),
        json!(
            serde_json::to_string(&json!({
                "replies": [
                    { "comment_id": 101, "body": "Fixed first." },
                    { "comment_id": 102, "body": "Fixed second." }
                ],
                "answers": [{ "url": "https://github.com/acme/api/pull/78#pullrequestreview-7", "label": "dana's review", "body": "Done." }],
                "rerequest": ["dana"],
                "summary": "x"
            }))
            .unwrap()
        ),
    );
    {
        let mut core = shared.lock();
        put_blob(&mut core, &rb_bytes);
        save(&mut core, &mut t).unwrap();
    }
    befx::propose_and_ask_push(&shared, &cfg, &mut t).await.unwrap();
    befx::authorize_push(&shared, &cfg, &mut t).await.unwrap();
    save(&mut shared.lock(), &mut t).unwrap();
    let chain = t.extra.get("v2_address_chain").unwrap().clone();
    let push_id = EffectId::parse(chain["push"].as_str().unwrap()).unwrap();
    let r1 = EffectId::parse(chain["replies"][0].as_str().unwrap()).unwrap();
    let r2 = EffectId::parse(chain["replies"][1].as_str().unwrap()).unwrap();
    let ic = EffectId::parse(chain["issue_comment"].as_str().unwrap()).unwrap();
    let rr = EffectId::parse(chain["reviewers_request"].as_str().unwrap()).unwrap();

    // Every reply, issue_comment, and reviewers_request must hang directly off push_id.
    {
        let core = shared.lock();
        let c = core.store.conn();
        assert_eq!(cefx::get(c, r1).unwrap().unwrap().parent, Some(push_id));
        assert_eq!(cefx::get(c, r2).unwrap().unwrap().parent, Some(push_id));
        assert_eq!(cefx::get(c, ic).unwrap().unwrap().parent, Some(push_id));
        assert_eq!(cefx::get(c, rr).unwrap().unwrap().parent, Some(push_id));
    }

    // Push confirms; reply 1 fails and cascades parent_failed. Siblings must stay Authorized!
    let ok_push = set_effect_state(&shared, push_id, "confirmed", None, Some(ProviderReceipt::Pushed { branch: t.branch.clone().unwrap(), sha: tip.clone() }));
    befx::on_effect(&shared, &ok_push).await.unwrap();
    let fail_r1 = set_effect_state(&shared, r1, "failed", Some("provider_refused"), None);
    {
        let mut core = shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| cefx::cascade_parent_failed(tx, s, r1, &at).map(|_| ())).unwrap();
    }
    befx::on_effect(&shared, &fail_r1).await.unwrap();
    let core = shared.lock();
    let c = core.store.conn();
    assert_eq!(cefx::get(c, r2).unwrap().unwrap().state, EffectState::Authorized, "sibling reply must stay Authorized");
    assert_eq!(cefx::get(c, ic).unwrap().unwrap().state, EffectState::Authorized, "issue_comment must stay Authorized");
    assert_eq!(cefx::get(c, rr).unwrap().unwrap().state, EffectState::Authorized, "reviewers_request must stay Authorized");
}

/// Retrying a push invalidated by `draft_changed` or `docket_closed`
/// must be refused (those require a new proposal).
#[tokio::test]
async fn r1_5_retry_refuses_draft_changed_and_docket_closed_push() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("r1-5-refuse");
    let repo = TestRepo::new("r1-5-refuse");
    let cfg = test_cfg(&repo.clone);
    for (i, reason) in [(1, "draft_changed"), (2, "docket_closed")] {
        let d = open_build_docket(&shared, &format!("Build R1-5 {i}"));
        let (tip, rb, rb_bytes) = repo.make_bundle(&format!("wh/D-r15-{i}"), "f.txt", "hi\n", "feat: f");
        let mut t = make_task(&d, &repo.base);
        t.built_head = Some(tip.as_str().to_string());
        t.checked_head = Some(tip.as_str().to_string());
        t.extra.insert("v2_built_bundle".into(), serde_json::to_value(&rb).unwrap());
        t.extra.insert("v2_pr_json_text".into(), json!(serde_json::to_string(&json!({ "title": "Add f", "body": "Adds f." })).unwrap()));
        {
            let mut core = shared.lock();
            put_blob(&mut core, &rb_bytes);
            save(&mut core, &mut t).unwrap();
        }
        befx::propose_and_ask_open(&shared, &cfg, &mut t).await.unwrap();
        save(&mut shared.lock(), &mut t).unwrap();
        let push_id = EffectId::parse(t.extra["v2_open_chain"]["push"].as_str().unwrap()).unwrap();
        let _ = set_effect_state(&shared, push_id, "invalidated", Some(reason), None);

        let h = cefx::retry_handler("build").unwrap();
        let res = {
            let mut core = shared.lock();
            let at = core.clock.wall();
            core.commit(&[Who::Hub, Who::Owner], |tx, s| cefx::retry_in_opt(tx, s, push_id, &at, |tx, s, old, next_key| h.retry(tx, s, old, next_key, &at)))
        };
        assert!(res.is_err(), "retry must be refused for push invalidated by {reason}");
    }
}

/// Retrying a failed push renders fresh `new` and `bundle` from `t.checked_head`
/// and `v2_built_bundle`, and reads the live remote lease via `ls-remote` through
/// the publisher's hardened path (no `v2_retry_lease`).
#[tokio::test]
async fn r1_5_retry_renders_fresh_head_bundle_and_live_ls_remote_lease() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("r1-5-fresh");
    let repo = TestRepo::new("r1-5-fresh");
    let cfg = test_cfg(&repo.clone);
    let d = open_build_docket(&shared, "Build R1-5 Fresh");
    let branch = format!("wh/{d}-retry");
    let (tip1, rb1, rb1_bytes) = repo.make_bundle(&branch, "f.txt", "v1\n", "feat: v1");
    let mut t = make_task(&d, &repo.base);
    t.branch = Some(branch.clone());
    t.built_head = Some(tip1.as_str().to_string());
    t.checked_head = Some(tip1.as_str().to_string());
    t.extra.insert("v2_built_bundle".into(), serde_json::to_value(&rb1).unwrap());
    t.extra.insert("v2_pr_json_text".into(), json!(serde_json::to_string(&json!({ "title": "Add f", "body": "Adds f." })).unwrap()));
    {
        let mut core = shared.lock();
        put_blob(&mut core, &rb1_bytes);
        save(&mut core, &mut t).unwrap();
    }
    befx::propose_and_ask_open(&shared, &cfg, &mut t).await.unwrap();
    save(&mut shared.lock(), &mut t).unwrap();
    let push_id = EffectId::parse(t.extra["v2_open_chain"]["push"].as_str().unwrap()).unwrap();
    let pr_id = EffectId::parse(t.extra["v2_open_chain"]["pr_create"].as_str().unwrap()).unwrap();

    // Push fails and cascades parent_failed to pr_create.
    let _ = set_effect_state(&shared, push_id, "failed", Some("branch_moved"), None);
    {
        let mut core = shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| cefx::cascade_parent_failed(tx, s, push_id, &at).map(|_| ())).unwrap();
    }
    assert_eq!(cefx::get(shared.lock().store.conn(), pr_id).unwrap().unwrap().state, EffectState::Invalidated);

    // Meanwhile: remote branch advances to `remote_tip` on origin, AND Build produces a newer checked tip2 + rb2.
    let origin = repo._dir.0.join("git/acme/api.git");
    let wt = repo._dir.0.join("wt-remote-advance");
    git_cmd(&repo.clone, &repo.env, &["worktree", "add", "-b", "remote-adv", wt.to_str().unwrap(), repo.base.as_str()]);
    std::fs::write(wt.join("other.txt"), "remote\n").unwrap();
    git_cmd(&wt, &repo.env, &["add", "other.txt"]);
    git_cmd(&wt, &repo.env, &["commit", "-m", "chore: remote commit"]);
    let remote_tip = GitOid::parse(&git_cmd(&wt, &repo.env, &["rev-parse", "HEAD"])).unwrap();
    git_cmd(&origin, &repo.env, &["fetch", wt.to_str().unwrap(), &format!("HEAD:refs/heads/{branch}")]);
    let _ = git_cmd(&repo.clone, &repo.env, &["worktree", "remove", "--force", wt.to_str().unwrap()]);

    let (tip2, rb2, rb2_bytes) = repo.make_bundle(&format!("{branch}-v2"), "f.txt", "v2\n", "feat: v2");
    {
        let mut core = shared.lock();
        put_blob(&mut core, &rb2_bytes);
        let mut t = get(&core, &d).unwrap().unwrap();
        t.built_head = Some(tip2.as_str().to_string());
        t.checked_head = Some(tip2.as_str().to_string());
        t.extra.insert("v2_built_bundle".into(), serde_json::to_value(&rb2).unwrap());
        save(&mut core, &mut t).unwrap();
    }

    let v2_push = run_build_retry_with_repo(&shared, &repo, push_id).await;
    let p = cefx::payload_of(shared.lock().store.conn(), &v2_push.payload).unwrap();
    match p {
        Payload::Push { new, bundle, lease, .. } => {
            assert_eq!(new, tip2, "retry must use fresh t.checked_head");
            assert_eq!(bundle, rb2.digest, "retry must use fresh built bundle digest");
            assert_eq!(lease, Some(remote_tip), "retry must read live lease from ls-remote");
        }
        other => panic!("expected Push payload, got {other:?}"),
    }
    // Re-proposed pr_create must also carry the fresh checked head tip2.
    let after = get(&shared.lock(), &d).unwrap().unwrap();
    let v2_pr_id = EffectId::parse(after.extra["v2_open_chain"]["pr_create"].as_str().unwrap()).unwrap();
    let v2_pr_row = cefx::get(shared.lock().store.conn(), v2_pr_id).unwrap().unwrap();
    let v2_pr_payload = cefx::payload_of(shared.lock().store.conn(), &v2_pr_row.payload).unwrap();
    match v2_pr_payload {
        Payload::PrCreate { head, .. } => assert_eq!(head, tip2, "re-proposed pr_create must use fresh tip2"),
        other => panic!("expected PrCreate payload, got {other:?}"),
    }
}

/// While the Build loop holds the per-docket lock, `build::on_effect`
/// must not block the publisher's tick; it returns an error immediately so the
/// effect stays unhandled and succeeds on the next pass once the lock is released.
#[tokio::test]
async fn r1_6_hook_returns_busy_without_stalling_publisher_tick() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("r1-6-p3");
    let repo = TestRepo::new("r1-6-p3");
    let cfg = test_cfg(&repo.clone);
    let d = open_build_docket(&shared, "Build R1-6 P3");
    let (tip, rb, rb_bytes) = repo.make_bundle("wh/D-r16", "f.txt", "hello\n", "feat: add f");
    let mut t = make_task(&d, &repo.base);
    t.built_head = Some(tip.as_str().to_string());
    t.checked_head = Some(tip.as_str().to_string());
    t.extra.insert("v2_built_bundle".into(), serde_json::to_value(&rb).unwrap());
    t.extra.insert("v2_pr_json_text".into(), json!(serde_json::to_string(&json!({ "title": "Add retry backoff", "body": "Adds retry backoff." })).unwrap()));
    {
        let mut core = shared.lock();
        put_blob(&mut core, &rb_bytes);
        save(&mut core, &mut t).unwrap();
    }
    befx::propose_and_ask_open(&shared, &cfg, &mut t).await.unwrap();
    befx::authorize_open(&shared, &cfg, &mut t).await.unwrap();
    save(&mut shared.lock(), &mut t).unwrap();
    let chain = t.extra.get("v2_open_chain").unwrap().clone();
    let push_id = EffectId::parse(chain["push"].as_str().unwrap()).unwrap();
    let v = set_effect_state(&shared, push_id, "confirmed", None, Some(ProviderReceipt::Pushed { branch: t.branch.clone().unwrap(), sha: tip.clone() }));

    let lock = super::lock(&shared, &d);
    let held = lock.lock().await;
    let r = tokio::time::timeout(Duration::from_millis(500), crate::control::hooks::drive_one(&shared, &v)).await;
    assert!(r.is_ok(), "hook must return immediately instead of stalling the publisher tick");
    assert!(r.unwrap().is_err(), "hook must return an error when the docket lock is busy");
    assert!(cefx::get(shared.lock().store.conn(), push_id).unwrap().unwrap().handled_at.is_none(), "busy hook must leave effect unhandled for the next pass");
    drop(held);

    // Next pass succeeds and marks handled_at.
    let v2 = cviews::effect_view(shared.lock().store.conn(), push_id).unwrap().unwrap();
    let marked = crate::control::hooks::drive_one(&shared, &v2).await.unwrap();
    assert!(marked, "next pass after lock release must mark effect handled");
    assert_eq!(get(&shared.lock(), &d).unwrap().unwrap().pushed_head.as_deref(), Some(tip.as_str()));
}

/// `WH_GH` and `WH_GIT_BASE` must never be honored based on `is_test_hub()`;
/// `GhCredential::new()` reads `WH_GH` only when compiled with `--features faults`.
#[tokio::test]
async fn r1_7_publisher_env_overrides_require_faults_feature() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let _env = crate::settings::EnvGuard::set(&[("WH_GH", Some(Path::new("/usr/bin/true")))]);
    let cred = crate::control::publisher::GhCredential::new();

    if cfg!(feature = "faults") {
        assert_eq!(cred.gh_override, Some(PathBuf::from("/usr/bin/true")));
    } else {
        assert_eq!(cred.gh_override, None, "non-faults build must ignore WH_GH even on a test hub");
    }

    // Verify neither publisher/mod.rs nor publisher/push.rs gates overrides on is_test_hub().
    let pub_mod = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/control/publisher/mod.rs")).unwrap();
    let pub_push = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/control/publisher/push.rs")).unwrap();
    assert!(!pub_mod.contains("is_test_hub"), "publisher/mod.rs must gate WH_GH on cfg!(feature = \"faults\"), not is_test_hub()");
    assert!(!pub_push.contains("is_test_hub"), "publisher/push.rs must gate WH_GIT_BASE on faults/test, not is_test_hub()");
}

/// `wh build start` (both `POST /api/build/start` and `steps::start_from`)
/// is refused on a linked hub (`execution.control` set) with
/// "Build takes new work on the Studio".
#[tokio::test]
async fn r1_8_build_start_refused_on_linked_hub() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (shared, dir) = test_hub("r1-8");
    let repo = TestRepo::new("r1-8");
    let cfg_path = dir.0.join("build.lua");
    std::fs::write(&cfg_path, format!("return {{ repos = {{ ['acme/api'] = {{ checkout = {:?} }} }} }}\n", repo.clone.display().to_string())).unwrap();
    let settings_path = dir.0.join("settings.json");
    std::fs::write(&settings_path, r#"{"execution":{"control":"https://studio.ts.net"}}"#).unwrap();

    let prev_settings = std::env::var_os("WH_SETTINGS");
    let prev_build_cfg = std::env::var_os("WH_BUILD_CONFIG");
    unsafe {
        std::env::set_var("WH_SETTINGS", &settings_path);
        std::env::set_var("WH_BUILD_CONFIG", &cfg_path);
    }

    let d = open_build_docket(&shared, "Build R1-8");
    let err = super::steps::start_from(&shared, &d, Some("acme/api")).await.err();

    let app = crate::server::router(shared.clone());
    let req = axum::http::Request::builder()
        .method("POST")
        .uri("/api/build/start")
        .header("host", "127.0.0.1")
        .header("x-wheelhouse", "1")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(json!({ "from": d, "repo": "acme/api" }).to_string()))
        .unwrap();
    let resp = tower::ServiceExt::oneshot(app, req).await.unwrap();
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), 65536).await.unwrap();
    let body_str = String::from_utf8_lossy(&body).to_string();

    match prev_settings {
        Some(v) => unsafe { std::env::set_var("WH_SETTINGS", v) },
        None => unsafe { std::env::remove_var("WH_SETTINGS") },
    }
    match prev_build_cfg {
        Some(v) => unsafe { std::env::set_var("WH_BUILD_CONFIG", v) },
        None => unsafe { std::env::remove_var("WH_BUILD_CONFIG") },
    }

    let err = err.expect("start_from on a linked hub must be refused");
    assert!(format!("{err:#}").contains("Build takes new work on the Studio"), "unexpected start_from error: {err:#}");
    assert_eq!(status, axum::http::StatusCode::CONFLICT, "POST /api/build/start must return 409 on a linked hub, got {status}: {body_str}");
    assert!(body_str.contains("Build takes new work on the Studio"), "unexpected route body: {body_str}");
}

/// `BuildRetryHandler` bumps the task revision so a concurrent Build
/// loop step saving a stale Task snapshot cannot overwrite the retried chain pointers.
#[tokio::test]
async fn r1_nit1_stale_loop_save_does_not_overwrite_retried_chain() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("r1-nit1");
    let repo = TestRepo::new("r1-nit1");
    let cfg = test_cfg(&repo.clone);
    let d = open_build_docket(&shared, "Build R1-Nit1");
    let (tip, rb, rb_bytes) = repo.make_bundle("wh/D-nit1", "f.txt", "hello\n", "feat: add f");
    let mut t = make_task(&d, &repo.base);
    t.built_head = Some(tip.as_str().to_string());
    t.checked_head = Some(tip.as_str().to_string());
    t.extra.insert("v2_built_bundle".into(), serde_json::to_value(&rb).unwrap());
    t.extra.insert("v2_pr_json_text".into(), json!(serde_json::to_string(&json!({ "title": "Add f", "body": "Adds f." })).unwrap()));
    {
        let mut core = shared.lock();
        put_blob(&mut core, &rb_bytes);
        save(&mut core, &mut t).unwrap();
    }
    befx::propose_and_ask_open(&shared, &cfg, &mut t).await.unwrap();
    save(&mut shared.lock(), &mut t).unwrap();
    let push_id = EffectId::parse(t.extra["v2_open_chain"]["push"].as_str().unwrap()).unwrap();
    let _ = set_effect_state(&shared, push_id, "failed", Some("provider_refused"), None);

    // Loop step loads a snapshot BEFORE the owner clicks Retry.
    let mut stale_snapshot = get(&shared.lock(), &d).unwrap().unwrap();

    // Owner retries the push -> BuildRetryHandler updates v2_open_chain to v2_push.
    let v2_push = run_build_retry_with_repo(&shared, &repo, push_id).await;

    // Loop step finishes and saves its stale snapshot.
    stale_snapshot.extra.insert("step_note".into(), json!("touched"));
    save(&mut shared.lock(), &mut stale_snapshot).unwrap();

    // The stored task must still point at v2_push (not reverted to v1 push_id).
    let after = get(&shared.lock(), &d).unwrap().unwrap();
    assert_eq!(after.extra["v2_open_chain"]["push"].as_str(), Some(v2_push.effect_id.hex().as_str()), "stale loop save must not overwrite retried chain pointers");
}

/// Waiting for a remote worker's check report times out and raises an
/// attention item without opening the gate.
#[tokio::test]
async fn r1_nit2_remote_check_report_timeout_raises_attention() {
    let (shared, _dir) = test_hub("r1-nit2");
    let repo = TestRepo::new("r1-nit2");
    let cfg = super::config::from_value(
        None,
        json!({
            "repos": {
                "acme/api": {
                    "checkout": repo.clone.display().to_string(),
                    "base": "main",
                    "checks": { "unit": { "run": "sh pass.sh", "timeout": 30, "required": true } }
                }
            },
            "builder": { "agent": "claude" },
            "checker": { "agent": "codex" }
        }),
        None,
    )
    .unwrap();
    let d = open_build_docket(&shared, "Build R1-Nit2");
    let mut t = make_task(&d, &repo.base);
    t.phase = Some("verifying".into());
    t.checked_head = Some(repo.base.as_str().to_string());
    t.extra.insert("v2_check_mode".into(), json!("remote_report"));
    // Simulate a check request that started 15 minutes ago with no report arriving.
    let started = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64 - 900;
    t.extra.insert("v2_check_started_epoch".into(), json!(started));
    save(&mut shared.lock(), &mut t).unwrap();

    let att = v2::step(&shared, &cfg, &mut t).await.unwrap();
    let a = att.expect("timed-out remote check report must raise an attention item");
    assert_eq!(a.kind, "check-timeout", "unexpected attention kind: {a:?}");
    assert_eq!(t.phase(), "verifying", "timed-out remote check must keep gate closed");
}

/// Embedded witnessed checks verify `HEAD == checked_head` before
/// running, and refuse clearly if the workspace is on a different commit.
#[tokio::test]
async fn r1_nit3_embedded_checks_refuse_when_head_mismatches_checked_head() {
    struct NoopObserve;
    impl crate::worker::observe::Observe for NoopObserve {
        fn coverage(&self) -> crate::mirror::Coverage {
            crate::mirror::Coverage::Complete
        }
        fn connected(&self) -> bool {
            true
        }
        fn pane(&self, _: &str) -> crate::worker::observe::Seen {
            crate::worker::observe::Seen::Gone
        }
        fn panes(&self) -> Vec<crate::worker::observe::PaneView> {
            Vec::new()
        }
    }

    let (shared, dir) = test_hub("r1-nit3");
    let repo = TestRepo::new("r1-nit3");
    let cfg = super::config::from_value(
        None,
        json!({
            "repos": {
                "acme/api": {
                    "checkout": repo.clone.display().to_string(),
                    "base": "main",
                    "checks": { "unit": { "run": "sh pass.sh", "timeout": 30, "required": true } }
                }
            },
            "builder": { "agent": "claude" },
            "checker": { "agent": "codex" }
        }),
        None,
    )
    .unwrap();

    let w_settings = crate::worker::Settings::new("/bin/wh".into(), dir.0.join("w.sock"));
    let worker =
        crate::worker::Worker::open(&dir.0.join("worker"), w_settings, std::sync::Arc::new(NoopObserve), crate::worker::rex::RexAdapter::open(crate::worker::rex::RexSetting::Cli))
            .unwrap();
    let wid = worker.worker;

    let d = open_build_docket(&shared, "Build R1-Nit3");
    let (tip, rb, rb_bytes) = repo.make_bundle("wh/D-nit3", "f.txt", "changed\n", "feat: new tip");
    let mut t = make_task(&d, &repo.base);
    t.phase = Some("checking".into());
    t.built_head = Some(tip.as_str().to_string());
    t.checked_head = Some(tip.as_str().to_string());
    t.extra.insert("v2_built_bundle".into(), serde_json::to_value(&rb).unwrap());

    // Prepare the embedded lineage dir at repo.base (NOT tip) so HEAD != checked_head.
    let lin_dir = worker.lineage_dir(&t.lineage(), 1);
    std::fs::create_dir_all(lin_dir.parent().unwrap()).unwrap();
    let mut clone_cmd = ProcCommand::new("git");
    clone_cmd.args(["clone", repo.clone.to_str().unwrap(), lin_dir.to_str().unwrap()]);
    for (k, v) in &repo.env {
        clone_cmd.env(k, v);
    }
    assert!(clone_cmd.output().unwrap().status.success());

    {
        let mut core = shared.lock();
        put_blob(&mut core, &rb_bytes);
        let at = core.clock.wall();
        cs::enroll_embedded(core.store.conn(), wid, "hub", "k", &at).unwrap();
        core.runs.worker = Some(worker);
        core.store
            .conn()
            .execute(
                "INSERT INTO exec_lineages (lineage, repo, docket, worker_id, generation, state, created_at, updated_at) \
                 VALUES (?1, 'acme/api', ?2, ?3, 1, 'live', ?4, ?4)",
                params![t.lineage(), d, wid.hex(), at],
            )
            .unwrap();
        save(&mut core, &mut t).unwrap();
    }

    let err = v2::start_checks(&shared, &cfg, &mut t).await.expect_err("embedded checks must refuse when workspace HEAD != checked_head");
    let msg = format!("{err:#}");
    assert!(msg.contains("HEAD") && msg.contains("checked_head"), "error must clearly report HEAD != checked_head, got: {msg}");
    assert_ne!(t.phase(), "verifying", "refused embedded check must not enter verifying");
    assert!(t.extra.get("verified_head").is_none(), "refused embedded check must not stamp verified_head");
}

/// `on_effect` commits `v2_handled_effects` atomically with its docket
/// entries so a failure/crash before task persistence cannot leave duplicate entries on replay.
#[tokio::test]
async fn r1_nit4_on_effect_commits_entries_atomically_with_handled_set() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("r1-nit4");
    let repo = TestRepo::new("r1-nit4");
    let cfg = test_cfg(&repo.clone);
    let d = open_build_docket(&shared, "Build R1-Nit4");
    let (tip, rb, rb_bytes) = repo.make_bundle("wh/D-nit4", "f.txt", "hello\n", "feat: add f");
    let mut t = make_task(&d, &repo.base);
    t.built_head = Some(tip.as_str().to_string());
    t.checked_head = Some(tip.as_str().to_string());
    t.extra.insert("v2_built_bundle".into(), serde_json::to_value(&rb).unwrap());
    t.extra.insert("v2_pr_json_text".into(), json!(serde_json::to_string(&json!({ "title": "Add f", "body": "Adds f." })).unwrap()));
    {
        let mut core = shared.lock();
        put_blob(&mut core, &rb_bytes);
        save(&mut core, &mut t).unwrap();
    }
    befx::propose_and_ask_open(&shared, &cfg, &mut t).await.unwrap();
    befx::authorize_open(&shared, &cfg, &mut t).await.unwrap();
    save(&mut shared.lock(), &mut t).unwrap();
    let pr_id = EffectId::parse(t.extra["v2_open_chain"]["pr_create"].as_str().unwrap()).unwrap();
    let pr_view = set_effect_state(&shared, pr_id, "confirmed", None, Some(ProviderReceipt::Pr { number: 42, url: "https://github.com/acme/api/pull/42".into(), reused: false }));

    // Simulate a crash when persisting build_tasks during on_effect.
    shared.lock().store.conn().execute_batch("CREATE TRIGGER fail_build_tasks_update BEFORE UPDATE ON build_tasks BEGIN SELECT RAISE(ABORT, 'simulated crash'); END;").unwrap();
    let first = befx::on_effect(&shared, &pr_view).await;
    assert!(first.is_err(), "simulated build_tasks save failure must fail on_effect");

    // No orphan link or opened entries may have committed before build_tasks saved!
    {
        let core = shared.lock();
        let entries: Vec<_> = core.store.entries(&d).unwrap().iter().filter_map(|s| s.entry().ok()).collect();
        let opened_n = entries.iter().filter(|e| e.kind == "observed" && e.data["event"] == "opened").count();
        let link_n = entries.iter().filter(|e| e.kind == "link" && e.data["kind"] == "github-pr").count();
        assert_eq!(opened_n, 0, "failed save must roll back opened event");
        assert_eq!(link_n, 0, "failed save must roll back PR link entry");
    }

    // Remove the trigger and replay on_effect: exactly one link and one opened entry commit.
    shared.lock().store.conn().execute_batch("DROP TRIGGER fail_build_tasks_update;").unwrap();
    befx::on_effect(&shared, &pr_view).await.unwrap();
    befx::on_effect(&shared, &pr_view).await.unwrap();
    let core = shared.lock();
    let entries: Vec<_> = core.store.entries(&d).unwrap().iter().filter_map(|s| s.entry().ok()).collect();
    assert_eq!(entries.iter().filter(|e| e.kind == "observed" && e.data["event"] == "opened").count(), 1);
    assert_eq!(entries.iter().filter(|e| e.kind == "link" && e.data["kind"] == "github-pr").count(), 1);
}

/// The `plan` result marker matches `PLAN_READY` exactly (not a broad `PLAN` prefix).
#[tokio::test]
async fn r1_nit6_plan_marker_requires_exact_plan_ready() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (shared, dir) = test_hub("r1-nit6");
    let repo = TestRepo::new("r1-nit6");
    let git_base = repo._dir.0.join("git");
    let settings_path = dir.0.join("settings.json");
    std::fs::write(&settings_path, "{}\n").unwrap();
    let _env = crate::settings::EnvGuard::set(&[("WH_SETTINGS", Some(&settings_path)), ("WH_GIT_BASE", Some(&git_base))]);
    let cfg = test_cfg(&repo.clone);
    let _wid = enroll_worker(&shared, "hub", "embedded", TrustClass::Owner, v2::WRITABLE_FEATURES, &["acme/api"]);
    let d = open_build_docket(&shared, "Build R1-Nit6");
    let mut t = make_task(&d, &repo.base);
    save(&mut shared.lock(), &mut t).unwrap();

    v2::start(&shared, &cfg, &mut t).await.unwrap();
    let run_id = RunId::parse(t.extra["v2_builder_run"].as_str().unwrap()).unwrap();
    let run = cs::run(shared.lock().store.conn(), run_id).unwrap().unwrap();
    let policy = run.policy();
    let results: Vec<ResultSpec> = serde_json::from_value(policy.rest.get("results").cloned().unwrap()).unwrap();
    let plan_spec = results.iter().find(|r| r.name == "plan").expect("plan ResultSpec present");
    assert_eq!(plan_spec.marker.prefix, "PLAN_READY", "plan ResultSpec marker must be PLAN_READY, not a short PLAN prefix");

    // A result whose marker has extra trailing text (e.g. "PLAN_READY_DRAFT") must NOT advance planning.
    let plan_md = "## Intent\nRetry.\n\n## Acceptance\n- [ ] Works\n\n## Approach\nLoop.\n\n## Out of scope\n- None\n";
    let digest = Digest::of(plan_md.as_bytes());
    let files_json = serde_json::to_string(&vec![json!({ "path": ".tmp/plan.md", "digest": digest.as_str(), "bytes": plan_md.len() })]).unwrap();
    {
        let mut core = shared.lock();
        let at = core.clock.wall();
        put_blob(&mut core, plan_md.as_bytes());
        core.store
            .conn()
            .execute(
                "INSERT INTO exec_results (run_id, n, name, version, marker, files, bundle, disposition, at) \
                 VALUES (?1, 1, 'plan', 1, 'PLAN_READY_DRAFT', ?2, NULL, 'admitted', ?3)",
                params![run_id.hex(), files_json, at],
            )
            .unwrap();
    }
    v2::step(&shared, &cfg, &mut t).await.unwrap();
    assert_eq!(t.phase(), "planning", "non-exact PLAN_READY_DRAFT marker must not advance past planning");
    assert_eq!(t.plan_version, 0);

    // Exact "PLAN_READY" marker advances planning to plan_gate.
    {
        let core = shared.lock();
        let at = core.clock.wall();
        core.store
            .conn()
            .execute(
                "INSERT INTO exec_results (run_id, n, name, version, marker, files, bundle, disposition, at) \
                 VALUES (?1, 1, 'plan', 2, 'PLAN_READY', ?2, NULL, 'admitted', ?3)",
                params![run_id.hex(), files_json, at],
            )
            .unwrap();
    }
    v2::step(&shared, &cfg, &mut t).await.unwrap();
    assert_eq!(t.phase(), "plan_gate", "exact PLAN_READY marker must advance to plan_gate");
    assert_eq!(t.plan_version, 1);
}

/// `server::router` builds cleanly with the effect and lineage routes, and
/// `build::register_hooks()` is idempotent (guarded under
/// `scoped_retry_handler` so the global registry is restored on drop).
#[tokio::test]
async fn r2_3_router_builds_and_register_hooks_is_idempotent() {
    let (shared, _dir) = test_hub("r2-3");
    let _app = crate::server::router(shared);

    // build::register_hooks() is public and idempotent for register_effect_hooks.
    let _g = cefx::guard_retry_registry().await;
    crate::build::register_hooks();
    crate::build::register_hooks();
    assert!(crate::control::hooks::get("build").is_some());
    assert!(cefx::retry_handler("build").is_some());
}

/// Retrying a failed push returns immediately without running git
/// under the hub lock (even when git/gh is trapped), recording a pending push retry
/// that Build's async step processes outside any lock using stateless `ls-remote`
/// without touching the publisher's bare clone.
#[tokio::test]
async fn r2_1_push_retry_never_runs_git_under_hub_lock() {
    let _hooks = scoped_build_hooks().await;
    let (shared, dir) = test_hub("r2-1");
    let repo = TestRepo::new("r2-1");
    let cfg = test_cfg(&repo.clone);
    let d = open_build_docket(&shared, "Build R2-1");
    let branch = format!("wh/{d}-r21");
    let (tip, rb, rb_bytes) = repo.make_bundle(&branch, "f.txt", "hello\n", "feat: f");
    let mut t = make_task(&d, &repo.base);
    t.branch = Some(branch.clone());
    t.built_head = Some(tip.as_str().to_string());
    t.checked_head = Some(tip.as_str().to_string());
    t.extra.insert("v2_built_bundle".into(), serde_json::to_value(&rb).unwrap());
    t.extra.insert("v2_pr_json_text".into(), json!(serde_json::to_string(&json!({ "title": "Add f", "body": "Adds f." })).unwrap()));
    {
        let mut core = shared.lock();
        put_blob(&mut core, &rb_bytes);
        save(&mut core, &mut t).unwrap();
    }
    befx::propose_and_ask_open(&shared, &cfg, &mut t).await.unwrap();
    save(&mut shared.lock(), &mut t).unwrap();
    let push_id = EffectId::parse(t.extra["v2_open_chain"]["push"].as_str().unwrap()).unwrap();
    let _ = set_effect_state(&shared, push_id, "failed", Some("provider_refused"), None);

    // Trap GitEnv: if retry tries to run git/ls-remote under the hub lock, it fails immediately.
    let trap_env = crate::control::publisher::push::GitEnv {
        gh_bin: Some(PathBuf::from("trap-relative-gh-must-not-run")),
        gh_config_dir: None,
        extra_env: vec![("WH_GIT_BASE".into(), "/nonexistent/trap-must-not-run".into())],
    };
    let started = std::time::Instant::now();
    let retry_res = befx::with_retry_git_env(trap_env, || {
        let h = cefx::retry_handler("build").unwrap();
        let mut core = shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub, Who::Owner], |tx, s| cefx::retry_in_opt(tx, s, push_id, &at, |tx, s, old, next_key| h.retry(tx, s, old, next_key, &at)))
    });
    assert!(retry_res.is_ok(), "push retry must return without running git under the hub lock: {:?}", retry_res.err());
    assert!(started.elapsed() < Duration::from_millis(500), "push retry must not block under the hub lock");

    let mut t_after = get(&shared.lock(), &d).unwrap().unwrap();
    assert!(t_after.extra.get("v2_pending_push_retry").is_some(), "push retry must mark v2_pending_push_retry for Build's async step");
    assert!(!dir.0.join("publisher/acme/api.git").exists(), "push retry must not touch publisher bare clone");

    // Now Build's async step runs stateless ls-remote OUTSIDE any hub lock and proposes v2!
    let real_env = crate::control::publisher::push::GitEnv {
        gh_bin: Some(PathBuf::from("/usr/bin/true")),
        gh_config_dir: None,
        extra_env: vec![("WH_GIT_BASE".into(), repo._dir.0.join("git").display().to_string())],
    };
    let v2_id = befx::process_pending_push_retry_with_env(&shared, &mut t_after, &real_env).await.unwrap().expect("async step must propose v2 push");
    assert_ne!(v2_id, push_id);
    assert!(t_after.extra.get("v2_pending_push_retry").is_none(), "pending push retry must clear after proposal");
    assert!(!dir.0.join("publisher/acme/api.git").exists(), "stateless ls-remote must not touch publisher bare clone");
    let v2_row = cefx::get(shared.lock().store.conn(), v2_id).unwrap().unwrap();
    assert_eq!(v2_row.state, EffectState::Proposed);
}

// ===================== More regression tests ========================================

fn probe2_retry(shared: &Shared, old_id: EffectId) -> anyhow::Result<Option<EffectId>> {
    let h = cefx::retry_handler("build").expect("build retry handler registered");
    let mut core = shared.lock();
    let at = core.clock.wall();
    core.commit(&[Who::Hub, Who::Owner], |tx, s| cefx::retry_in_opt(tx, s, old_id, &at, |tx, s, old, next_key| h.retry(tx, s, old, next_key, &at))).map(|(id, _)| id)
}

fn probe2_git_env(repo: &TestRepo) -> crate::control::publisher::push::GitEnv {
    crate::control::publisher::push::GitEnv {
        gh_bin: Some(PathBuf::from("/usr/bin/true")),
        gh_config_dir: None,
        extra_env: vec![("WH_GIT_BASE".into(), repo._dir.0.join("git").display().to_string())],
    }
}

async fn probe2_open_chain(shared: &Shared, repo: &TestRepo, tag: &str) -> (String, Task, EffectId, EffectId, EffectId, GitOid) {
    let cfg = test_cfg(&repo.clone);
    let d = open_build_docket(shared, &format!("Probe {tag}"));
    let (tip, rb, rb_bytes) = repo.make_bundle(&format!("wh/{d}-{tag}"), "f.txt", "hello\n", "feat: add f");
    let mut t = make_task(&d, &repo.base);
    t.branch = Some(format!("wh/{d}-{tag}"));
    t.built_head = Some(tip.as_str().to_string());
    t.checked_head = Some(tip.as_str().to_string());
    t.extra.insert("v2_built_bundle".into(), serde_json::to_value(&rb).unwrap());
    t.extra.insert("v2_pr_json_text".into(), json!(serde_json::to_string(&json!({ "title": "Add retry backoff", "body": "Adds retry backoff." })).unwrap()));
    {
        let mut core = shared.lock();
        put_blob(&mut core, &rb_bytes);
        save(&mut core, &mut t).unwrap();
    }
    befx::propose_and_ask_open(shared, &cfg, &mut t).await.unwrap();
    befx::authorize_open(shared, &cfg, &mut t).await.unwrap();
    save(&mut shared.lock(), &mut t).unwrap();
    let c = t.extra.get("v2_open_chain").unwrap().clone();
    let push = EffectId::parse(c["push"].as_str().unwrap()).unwrap();
    let pr = EffectId::parse(c["pr_create"].as_str().unwrap()).unwrap();
    let rr = EffectId::parse(c["reviewers_request"].as_str().unwrap()).unwrap();
    (d, t, push, pr, rr, tip)
}

/// After discard, retrying the pr_create invalidated by
/// `docket_closed` must be refused.
#[tokio::test]
async fn probe2_b3_retry_of_docket_closed_pr_create_after_discard_is_refused() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("p2-b3a");
    let repo = TestRepo::new("p2-b3a");
    let (d, t, push, pr, _rr, tip) = probe2_open_chain(&shared, &repo, "b3a").await;
    let v = set_effect_state(&shared, push, "confirmed", None, Some(ProviderReceipt::Pushed { branch: t.branch.clone().unwrap(), sha: tip.clone() }));
    befx::on_effect(&shared, &v).await.unwrap();
    let mut t = get(&shared.lock(), &d).unwrap().unwrap();
    super::steps::discard(&shared, &mut t, "you discarded it").await.unwrap();
    save(&mut shared.lock(), &mut t).unwrap();
    let pr_row = cefx::get(shared.lock().store.conn(), pr).unwrap().unwrap();
    assert_eq!(pr_row.state, EffectState::Invalidated);
    let res = probe2_retry(&shared, pr);
    assert!(res.is_err(), "retrying a pr_create of a discarded Build (docket_closed) must be refused");
}

/// A push that Failed before discard must still be refused on
/// retry after discard.
#[tokio::test]
async fn probe2_b3_retry_of_failed_push_after_discard_is_refused() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("p2-b3b");
    let repo = TestRepo::new("p2-b3b");
    let (d, _t, push, _pr, _rr, _tip) = probe2_open_chain(&shared, &repo, "b3b").await;
    let fv = set_effect_state(&shared, push, "failed", Some("provider_refused"), None);
    {
        let mut core = shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| cefx::cascade_parent_failed(tx, s, push, &at).map(|_| ())).unwrap();
    }
    befx::on_effect(&shared, &fv).await.unwrap();
    let mut t = get(&shared.lock(), &d).unwrap().unwrap();
    super::steps::discard(&shared, &mut t, "you discarded it").await.unwrap();
    save(&mut shared.lock(), &mut t).unwrap();
    let res = befx::with_retry_git_env(probe2_git_env(&repo), || probe2_retry(&shared, push));
    let err = res.expect_err("retrying a push of a discarded Build must be refused");
    assert!(format!("{err:#}").contains("was discarded; start it again"), "unexpected refusal message: {err:#}");
}

/// Pr_create already Sending when the owner discards; when it
/// confirms, the owner gets an attention item and a `link` entry while the Build stays discarded.
#[tokio::test]
async fn probe2_b3_pr_confirmed_after_discard_mid_send_tells_owner() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("p2-b3c");
    let repo = TestRepo::new("p2-b3c");
    let (d, t, push, pr, _rr, tip) = probe2_open_chain(&shared, &repo, "b3c").await;
    let v = set_effect_state(&shared, push, "confirmed", None, Some(ProviderReceipt::Pushed { branch: t.branch.clone().unwrap(), sha: tip.clone() }));
    befx::on_effect(&shared, &v).await.unwrap();
    let _ = set_effect_state(&shared, pr, "sending", None, None);
    let mut t = get(&shared.lock(), &d).unwrap().unwrap();
    super::steps::discard(&shared, &mut t, "you discarded it").await.unwrap();
    save(&mut shared.lock(), &mut t).unwrap();
    assert_eq!(cefx::get(shared.lock().store.conn(), pr).unwrap().unwrap().state, EffectState::Sending, "discard can't stop a Sending effect");
    let late = set_effect_state(&shared, pr, "confirmed", None, Some(ProviderReceipt::Pr { number: 41, url: "https://github.com/acme/api/pull/41".into(), reused: false }));
    befx::on_effect(&shared, &late).await.unwrap();
    let core = shared.lock();
    let att = core.build.attention.get(&d).cloned();
    let mentions = core.store.entries(&d).unwrap().iter().filter_map(|s| s.entry().ok()).any(|e| e.kind == "link" && format!("{e:?}").contains("pull/41"));
    let after = get(&core, &d).unwrap().unwrap();
    assert_eq!(after.state, "discarded", "Build must stay discarded");
    assert!(att.as_ref().is_some_and(|a| a.text.contains("PR #41") && a.text.contains("discarded")), "missing attention for post-discard PR: {att:?}");
    assert!(mentions, "post-discard PR must write a link entry");
}

/// Retrying a reply invalidated by `parent_failed` (its push
/// failed) must be refused or stay under a push, never post free-standing.
#[tokio::test]
async fn probe2_b4_retry_of_parent_failed_reply_keeps_it_under_a_push() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("p2-b4a");
    let repo = TestRepo::new("p2-b4a");
    let cfg = test_cfg(&repo.clone);
    let d = open_build_docket(&shared, "Probe B4a");
    let (tip, rb, rb_bytes) = repo.make_bundle("wh/D-p2b4a", "fix.txt", "fixed\n", "fix: feedback");
    let mut t = make_task(&d, &repo.base);
    t.pr_number = Some(77);
    t.pushed_head = Some(repo.base.as_str().to_string());
    t.built_head = Some(tip.as_str().to_string());
    t.checked_head = Some(tip.as_str().to_string());
    t.rounds = 1;
    t.round = Some(json!({
        "n": 1, "items": ["thread:101"], "update": null, "from": repo.base.as_str(), "summary": "1 thread",
        "open": { "me": "alice", "head": repo.base.as_str(), "base": "main", "base_oid": repo.base.as_str(),
            "threads": [{ "comment_id": 101, "author": "dana", "path": "fix.txt", "line": 1, "body": "Fix.", "comments": [{ "id": 101, "author": "dana", "body": "Fix." }] }],
            "reviews": [], "comments": [], "rerequest": [], "checks": [], "base_state": null }
    }));
    t.extra.insert("v2_built_bundle".into(), serde_json::to_value(&rb).unwrap());
    t.extra.insert(
        "v2_replies_text".into(),
        json!(serde_json::to_string(&json!({ "replies": [{ "comment_id": 101, "body": "Fixed in fix.txt." }], "answers": [], "rerequest": [], "summary": "x" })).unwrap()),
    );
    {
        let mut core = shared.lock();
        put_blob(&mut core, &rb_bytes);
        save(&mut core, &mut t).unwrap();
    }
    befx::propose_and_ask_push(&shared, &cfg, &mut t).await.unwrap();
    befx::authorize_push(&shared, &cfg, &mut t).await.unwrap();
    save(&mut shared.lock(), &mut t).unwrap();
    let chain = t.extra.get("v2_address_chain").unwrap().clone();
    let push = EffectId::parse(chain["push"].as_str().unwrap()).unwrap();
    let reply = EffectId::parse(chain["replies"][0].as_str().unwrap()).unwrap();
    let fv = set_effect_state(&shared, push, "failed", Some("provider_refused"), None);
    {
        let mut core = shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| cefx::cascade_parent_failed(tx, s, push, &at).map(|_| ())).unwrap();
    }
    befx::on_effect(&shared, &fv).await.unwrap();
    assert_eq!(cefx::get(shared.lock().store.conn(), reply).unwrap().unwrap().state, EffectState::Invalidated);
    let res = probe2_retry(&shared, reply);
    match res {
        Err(_) => {}
        Ok(Some(id)) => {
            let row = cefx::get(shared.lock().store.conn(), id).unwrap().unwrap();
            assert!(row.parent.is_some(), "a retried reply whose push never landed must stay under a push (or be refused), not post free-standing");
        }
        Ok(None) => panic!("reply retry must not defer asynchronously"),
    }
}

/// An owner-narrowed embedded grant (`projects: []`) survives
/// reboot without being re-widened to `["*"]`.
#[test]
fn probe2_b1_owner_narrowed_embedded_grant_is_not_rewidened_on_boot() {
    let (shared, _dir) = test_hub("p2-b1");
    let core = shared.lock();
    let c = core.store.conn();
    let wid = WorkerId(cs::new_id());
    cs::enroll_embedded(c, wid, "hub", "k1", "x").unwrap();
    let narrowed = Grant {
        revision: 2,
        projects: BTreeSet::new(),
        roles: [RoleKind::Agent].into_iter().collect(),
        pools: BTreeSet::new(),
        max_slots: 1,
        trust: TrustClass::Owner,
        labels: BTreeSet::new(),
    };
    c.execute("UPDATE exec_workers SET grant_json = ?2 WHERE worker_id = ?1", params![wid.hex(), serde_json::to_string(&narrowed).unwrap()]).unwrap();
    cs::enroll_embedded(c, wid, "hub", "k1", "y").unwrap();
    let g: String = c.query_row("SELECT grant_json FROM exec_workers WHERE worker_id = ?1", [wid.hex()], |r| r.get(0)).unwrap();
    let grant: Grant = serde_json::from_str(&g).unwrap();
    assert!(grant.projects.is_empty(), "an owner-narrowed embedded grant must survive a reboot");
}

/// A remote worker's grant is never touched by the embedded upgrade.
#[test]
fn probe2_b1_remote_worker_grant_untouched() {
    let (shared, _dir) = test_hub("p2-b1r");
    let core = shared.lock();
    let c = core.store.conn();
    let host = WorkerId(cs::new_id());
    let old = json!({ "revision": 1, "roles": ["builder"], "max_slots": 2, "trust": "sandbox" }).to_string();
    c.execute(
        "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, created_at, updated_at) VALUES (?1, 'host', 'mbp', 'k', 1, 'active', ?2, 'x', 'x')",
        params![host.hex(), old],
    )
    .unwrap();
    cs::enroll_embedded(c, WorkerId(cs::new_id()), "hub", "k1", "x").unwrap();
    let g: String = c.query_row("SELECT grant_json FROM exec_workers WHERE worker_id = ?1", [host.hex()], |r| r.get(0)).unwrap();
    assert_eq!(g, old);
}

/// A permanently Failed reply or issue_comment settles the round once push
/// and remaining siblings settle, while preserving its `effect-failed` attention.
#[tokio::test]
async fn r2_7_failed_reply_or_issue_comment_still_finishes_round_and_keeps_attention() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("r2-7");
    let repo = TestRepo::new("r2-7");
    let cfg = test_cfg(&repo.clone);
    let d = open_build_docket(&shared, "Build R2-7");
    let (tip, rb, rb_bytes) = repo.make_bundle("wh/D-r27", "fix.txt", "fixed\n", "fix: feedback");
    let mut t = make_task(&d, &repo.base);
    t.pr_number = Some(79);
    t.pushed_head = Some(repo.base.as_str().to_string());
    t.built_head = Some(tip.as_str().to_string());
    t.checked_head = Some(tip.as_str().to_string());
    t.rounds = 1;
    t.round = Some(json!({
        "n": 1, "items": ["thread:101", "thread:102"], "update": null, "from": repo.base.as_str(), "summary": "2 threads",
        "open": { "me": "alice", "head": repo.base.as_str(), "base": "main", "base_oid": repo.base.as_str(),
            "threads": [
                { "comment_id": 101, "author": "dana", "path": "fix.txt", "line": 1, "body": "First.", "comments": [{ "id": 101, "author": "dana", "body": "First." }] },
                { "comment_id": 102, "author": "dana", "path": "fix.txt", "line": 2, "body": "Second.", "comments": [{ "id": 102, "author": "dana", "body": "Second." }] }
            ],
            "reviews": [], "comments": [], "rerequest": [], "checks": [], "base_state": null }
    }));
    t.extra.insert("v2_built_bundle".into(), serde_json::to_value(&rb).unwrap());
    t.extra.insert(
        "v2_replies_text".into(),
        json!(
            serde_json::to_string(&json!({
                "replies": [
                    { "comment_id": 101, "body": "Fixed first." },
                    { "comment_id": 102, "body": "Fixed second." }
                ],
                "answers": [],
                "rerequest": [],
                "summary": "x"
            }))
            .unwrap()
        ),
    );
    {
        let mut core = shared.lock();
        put_blob(&mut core, &rb_bytes);
        save(&mut core, &mut t).unwrap();
    }
    befx::propose_and_ask_push(&shared, &cfg, &mut t).await.unwrap();
    befx::authorize_push(&shared, &cfg, &mut t).await.unwrap();
    save(&mut shared.lock(), &mut t).unwrap();
    let chain = t.extra.get("v2_address_chain").unwrap().clone();
    let push_id = EffectId::parse(chain["push"].as_str().unwrap()).unwrap();
    let r1 = EffectId::parse(chain["replies"][0].as_str().unwrap()).unwrap();
    let r2 = EffectId::parse(chain["replies"][1].as_str().unwrap()).unwrap();

    // Push confirms; r1 fails permanently (404 deleted comment); r2 confirms.
    let v_push = set_effect_state(&shared, push_id, "confirmed", None, Some(ProviderReceipt::Pushed { branch: t.branch.clone().unwrap(), sha: tip.clone() }));
    befx::on_effect(&shared, &v_push).await.unwrap();
    let v_r1 = set_effect_state(&shared, r1, "failed", Some("provider_refused"), None);
    befx::on_effect(&shared, &v_r1).await.unwrap();
    let v_r2 = set_effect_state(&shared, r2, "confirmed", None, Some(ProviderReceipt::Comment { id: 2, url: "https://github.com/acme/api/pull/79#c2".into() }));
    befx::on_effect(&shared, &v_r2).await.unwrap();

    let core = shared.lock();
    let after = get(&core, &d).unwrap().unwrap();
    assert_eq!(after.state, "open", "round must finish even when one reply permanently failed");
    assert!(after.round.is_none(), "round must clear once push confirmed and every reply settled");
    assert!(core.build.attention.get(&d).is_some_and(|a| a.kind == "effect-failed"), "failed reply attention must stay visible after round finishes");
}

/// `discard` stops and reports an error if effect invalidation fails
/// (leaving Build non-discarded), and invalidates all pending Build effects across
/// pagination past 200 rows.
#[tokio::test]
async fn r2_8_discard_stops_on_invalidation_error_and_pages_all_effects() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("r2-8");
    let repo = TestRepo::new("r2-8");
    let (d, _t, _push, _pr, _rr, _tip) = probe2_open_chain(&shared, &repo, "r28").await;

    // 1. Trigger a failure on exec_effects UPDATE: discard must stop with Err and NOT mark discarded.
    shared
        .lock()
        .store
        .conn()
        .execute_batch("CREATE TRIGGER fail_effects_update BEFORE UPDATE ON exec_effects BEGIN SELECT RAISE(ABORT, 'simulated invalidation failure'); END;")
        .unwrap();
    let mut t = get(&shared.lock(), &d).unwrap().unwrap();
    let err = super::steps::discard(&shared, &mut t, "you discarded it").await;
    shared.lock().store.conn().execute_batch("DROP TRIGGER fail_effects_update;").unwrap();
    assert!(err.is_err(), "discard must propagate invalidation errors");
    assert_ne!(t.state, "discarded", "failed invalidation must not mark Build discarded");

    // 2. Add 205 extra Proposed build effects (> 200 page size) and verify discard invalidates every one.
    let mut extra_ids = Vec::new();
    {
        let mut core = shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            for i in 0..205 {
                let op_key = format!("build:{d}:extra:{i}:v1");
                let id = cefx::propose_at(
                    tx,
                    s,
                    &cefx::Proposal {
                        op_key: op_key.clone(),
                        controller: "build",
                        docket: d.clone(),
                        run: None,
                        repo: "acme/api".into(),
                        target: "acme/api#1".into(),
                        payload: Payload::IssueComment { repo: "acme/api".into(), number: 1, body: format!("Extra {i}\n\n{}", effect_marker(&op_key)) },
                        parent: None,
                    },
                    &at,
                )?;
                extra_ids.push(id);
            }
            Ok(())
        })
        .unwrap();
    }
    super::steps::discard(&shared, &mut t, "you discarded it").await.unwrap();
    save(&mut shared.lock(), &mut t).unwrap();
    assert_eq!(t.state, "discarded");
    let core = shared.lock();
    let still_open = extra_ids.iter().filter(|id| matches!(cefx::get(core.store.conn(), **id).unwrap().unwrap().state, EffectState::Proposed | EffectState::Authorized)).count();
    assert_eq!(still_open, 0, "discard must page through all effects and invalidate every one past 200");
}

/// `build::save` compares chain versions so a newer chain proposed by
/// a Build step (v3) is never overwritten by an older retry's chain (v2) when
/// `db_rev > my_rev`.
#[test]
fn r2_nit2_save_keeps_newer_step_chain_over_older_retry() {
    let (shared, _dir) = test_hub("r2-nit2");
    let d = open_build_docket(&shared, "Build R2-Nit2");
    let mut t = Task {
        docket: d.clone(),
        key: d.clone(),
        repo: "acme/api".into(),
        state: "active".into(),
        phase: Some("open_gate".into()),
        engine: Some("v2".into()),
        ..Default::default()
    };
    t.extra.insert("v2_open_chain".into(), json!({ "version": 1, "head": "a", "branch": "b", "push": EffectId(cs::new_id()).hex() }));
    save(&mut shared.lock(), &mut t).unwrap();

    // Step takes a snapshot at rev 1, then proposes a brand-new v3 open chain.
    let mut step_snap = get(&shared.lock(), &d).unwrap().unwrap();
    let v3_push = EffectId(cs::new_id());
    step_snap.extra.insert("v2_open_chain".into(), json!({ "version": 3, "head": "c", "branch": "b", "push": v3_push.hex() }));

    // Meanwhile, an older retry wrote v2 to the DB (bumping db_rev to 2 > step_snap's my_rev 1).
    let mut db_retry = get(&shared.lock(), &d).unwrap().unwrap();
    let v2_push = EffectId(cs::new_id());
    db_retry.extra.insert("v2_open_chain".into(), json!({ "version": 2, "head": "b", "branch": "b", "push": v2_push.hex() }));
    save(&mut shared.lock(), &mut db_retry).unwrap();

    // Step saves its newer v3 chain: save must keep v3, NOT overwrite it with DB's older v2!
    save(&mut shared.lock(), &mut step_snap).unwrap();
    let after = get(&shared.lock(), &d).unwrap().unwrap();
    assert_eq!(after.extra["v2_open_chain"]["version"], 3, "newer v3 chain must not be overwritten by older v2 retry");
    assert_eq!(after.extra["v2_open_chain"]["push"].as_str(), Some(v3_push.hex().as_str()));
}

/// `step_planning` checks exact `PLAN_READY` BEFORE recording `v2_plan_ver`,
/// and raises an attention item on a near-miss marker like `PLAN_READY: done` so it
/// does not stall silently.
#[tokio::test]
async fn r2_nit3_plan_near_miss_marker_raises_attention_without_advancing_plan_ver() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (shared, dir) = test_hub("r2-nit3");
    let repo = TestRepo::new("r2-nit3");
    let git_base = repo._dir.0.join("git");
    let settings_path = dir.0.join("settings.json");
    std::fs::write(&settings_path, "{}\n").unwrap();
    let _env = crate::settings::EnvGuard::set(&[("WH_SETTINGS", Some(&settings_path)), ("WH_GIT_BASE", Some(&git_base))]);
    let cfg = test_cfg(&repo.clone);
    let _wid = enroll_worker(&shared, "hub", "embedded", TrustClass::Owner, v2::WRITABLE_FEATURES, &["acme/api"]);
    let d = open_build_docket(&shared, "Build R2-Nit3");
    let mut t = make_task(&d, &repo.base);
    save(&mut shared.lock(), &mut t).unwrap();

    v2::start(&shared, &cfg, &mut t).await.unwrap();
    let run_id = RunId::parse(t.extra["v2_builder_run"].as_str().unwrap()).unwrap();
    let plan_md = "## Intent\nRetry.\n\n## Acceptance\n- [ ] Works\n\n## Approach\nLoop.\n\n## Out of scope\n- None\n";
    let digest = Digest::of(plan_md.as_bytes());
    let files_json = serde_json::to_string(&vec![json!({ "path": ".tmp/plan.md", "digest": digest.as_str(), "bytes": plan_md.len() })]).unwrap();
    {
        let mut core = shared.lock();
        let at = core.clock.wall();
        put_blob(&mut core, plan_md.as_bytes());
        core.store
            .conn()
            .execute(
                "INSERT INTO exec_results (run_id, n, name, version, marker, files, bundle, disposition, at) \
                 VALUES (?1, 1, 'plan', 1, 'PLAN_READY: done', ?2, NULL, 'admitted', ?3)",
                params![run_id.hex(), files_json, at],
            )
            .unwrap();
    }
    let att = v2::step(&shared, &cfg, &mut t).await.unwrap();
    assert!(att.as_ref().is_some_and(|a| a.kind == "plan-marker"), "near-miss marker must raise plan-marker attention, got {att:?}");
    assert_eq!(t.extra.get("v2_plan_ver").and_then(Value::as_u64).unwrap_or(0), 0, "near-miss marker must not advance v2_plan_ver");
    assert_eq!(t.phase(), "planning");
}

/// A Build unit test with no test login seam and no `WH_GH` stand-in must
/// panic loudly instead of invoking the real `gh` binary or calling GitHub.
#[tokio::test]
#[should_panic(expected = "WH_GH")]
async fn r3_1_no_login_seam_panics_instead_of_calling_gh() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let _env = crate::settings::EnvGuard::set(&[("WH_GH", None::<&Path>)]);
    let (shared, _dir) = test_hub("r3-1-panic");
    shared.lock().build.test_login = None;
    let _ = super::github_login(&shared).await;
}

/// A `pr_create` or `push` resolved as confirmed without a receipt after
/// discard must still fall back to payload fields, raise attention, and write a
/// `link` entry (once even if the hook is re-driven), without resurrecting Build.
#[tokio::test]
async fn r3_2_receiptless_confirmed_after_discard_raises_attention_and_link() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("r3-2");
    let repo = TestRepo::new("r3-2");
    let (d, t, push, pr, _rr, tip) = probe2_open_chain(&shared, &repo, "r32").await;
    let v = set_effect_state(&shared, push, "confirmed", None, Some(ProviderReceipt::Pushed { branch: t.branch.clone().unwrap(), sha: tip.clone() }));
    befx::on_effect(&shared, &v).await.unwrap();
    let _ = set_effect_state(&shared, pr, "unknown", None, None);

    let mut t = get(&shared.lock(), &d).unwrap().unwrap();
    super::steps::discard(&shared, &mut t, "you discarded it").await.unwrap();
    save(&mut shared.lock(), &mut t).unwrap();

    // Owner resolves Unknown pr_create as confirmed WITHOUT a receipt.
    let late = set_effect_state(&shared, pr, "confirmed", Some("resolved"), None);
    befx::on_effect(&shared, &late).await.unwrap();
    befx::on_effect(&shared, &late).await.unwrap();

    let att = shared.lock().build.attention.get(&d).cloned();
    assert!(att.is_some(), "receipt-less confirmed pr_create after discard must raise attention");
    let att = att.unwrap();
    assert_eq!(att.kind, "effect-after-discard");
    assert!(att.text.contains("acme/api"), "attention should name repo: {}", att.text);
    assert!(att.text.contains(t.branch.as_deref().unwrap()), "attention should name branch: {}", att.text);
    assert!(att.text.contains("PR number unknown"), "attention should note PR number unknown: {}", att.text);

    let core = shared.lock();
    let entries: Vec<_> = core.store.entries(&d).unwrap().iter().filter_map(|s| s.entry().ok()).collect();
    let links: Vec<_> = entries.iter().filter(|e| e.kind == "link").collect();
    let atts = entries.iter().filter(|e| e.data.get("kind").and_then(Value::as_str) == Some("effect-after-discard")).count();
    assert_eq!(links.len(), 1, "link entry must be written once: {links:?}");
    assert_eq!(atts, 1, "attention entry must be written once");
    assert_eq!(get(&core, &d).unwrap().unwrap().state, "discarded");
    drop(core);

    // Also verify receipt-less confirmed push after discard.
    let (d2, _t2, push2, _pr2, _rr2, _tip2) = probe2_open_chain(&shared, &repo, "r32b").await;
    let _ = set_effect_state(&shared, push2, "unknown", None, None);
    let mut t2 = get(&shared.lock(), &d2).unwrap().unwrap();
    super::steps::discard(&shared, &mut t2, "you discarded it").await.unwrap();
    save(&mut shared.lock(), &mut t2).unwrap();
    let late_push = set_effect_state(&shared, push2, "confirmed", Some("resolved"), None);
    befx::on_effect(&shared, &late_push).await.unwrap();
    let att2 = shared.lock().build.attention.get(&d2).cloned();
    assert!(att2.as_ref().is_some_and(|a| a.kind == "effect-after-discard" && a.text.contains(t2.branch.as_deref().unwrap())), "receipt-less push attention: {att2:?}");
}

/// A failing deferred `ls-remote` must:
/// 1. back off (recording last_attempt_ms and doubling next_attempt_ms up to a cap)
///    instead of re-running on every step;
/// 2. not short-circuit `v2::step` so owner answers (e.g. Discard) still run;
/// 3. drop the marker and raise attention on an auth or local error.
#[tokio::test]
async fn r3_3_deferred_ls_remote_backoff_nonblocking_and_local_error_clears() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("r3-3");
    let repo = TestRepo::new("r3-3");
    let cfg = test_cfg(&repo.clone);
    let (d, _t, push, _pr, _rr, _tip) = probe2_open_chain(&shared, &repo, "r33a").await;
    let _ = set_effect_state(&shared, push, "failed", Some("provider_refused"), None);
    let _ = probe2_retry(&shared, push).expect("queue push retry");
    let mut t = get(&shared.lock(), &d).unwrap().unwrap();

    // 1. Transient failure backs off and skips immediate re-attempts.
    let transient = crate::control::publisher::push::GitEnv {
        gh_bin: Some(PathBuf::from("/usr/bin/true")),
        gh_config_dir: None,
        extra_env: vec![("WH_GIT_BASE".into(), "http://127.0.0.1:1/acme/api.git".into())],
    };
    let r1 = befx::process_pending_push_retry_with_env(&shared, &mut t, &transient).await;
    assert!(r1.is_err(), "first transient ls-remote failure should return Err");
    let p1 = t.extra.get("v2_pending_push_retry").expect("marker kept on transient failure").clone();
    assert_eq!(p1["attempts"].as_u64(), Some(1), "attempts should be 1: {p1}");
    let last1 = p1["last_attempt_ms"].as_i64().expect("last_attempt_ms recorded");
    let next1 = p1["next_attempt_ms"].as_i64().expect("next_attempt_ms recorded");
    let wait1 = next1 - last1;
    assert!(wait1 >= 10_000, "initial backoff should be >= 10s, got {wait1}ms");

    // Immediate second call must skip ls-remote (Ok(None)) and NOT bump attempts.
    let r2 = befx::process_pending_push_retry_with_env(&shared, &mut t, &transient).await;
    assert_eq!(r2.unwrap(), None, "during backoff, step must skip ls-remote and return Ok(None)");
    let p2 = t.extra.get("v2_pending_push_retry").unwrap().clone();
    assert_eq!(p2["attempts"].as_u64(), Some(1), "attempts must not increment during backoff: {p2}");
    assert_eq!(p2["last_attempt_ms"].as_i64(), Some(last1));

    // Expire backoff window -> next attempt doubles the wait.
    {
        let mut p_mut = p2.clone();
        p_mut["next_attempt_ms"] = json!(last1 - 1);
        t.extra.insert("v2_pending_push_retry".into(), p_mut);
        save(&mut shared.lock(), &mut t).unwrap();
    }
    let r3 = befx::process_pending_push_retry_with_env(&shared, &mut t, &transient).await;
    assert!(r3.is_err(), "attempt 2 should run and fail");
    let p3 = t.extra.get("v2_pending_push_retry").unwrap().clone();
    assert_eq!(p3["attempts"].as_u64(), Some(2));
    let wait2 = p3["next_attempt_ms"].as_i64().unwrap() - p3["last_attempt_ms"].as_i64().unwrap();
    assert_eq!(wait2, wait1 * 2, "backoff must double on second failure");

    // High attempt count caps the wait.
    {
        let mut p_mut = p3.clone();
        p_mut["attempts"] = json!(20);
        p_mut["next_attempt_ms"] = json!(0);
        t.extra.insert("v2_pending_push_retry".into(), p_mut);
        save(&mut shared.lock(), &mut t).unwrap();
    }
    let _ = befx::process_pending_push_retry_with_env(&shared, &mut t, &transient).await;
    let p_cap = t.extra.get("v2_pending_push_retry").unwrap().clone();
    let wait_cap = p_cap["next_attempt_ms"].as_i64().unwrap() - p_cap["last_attempt_ms"].as_i64().unwrap();
    assert!(wait_cap <= 300_000, "backoff must be capped at 300s, got {wait_cap}ms");

    // 2. Failing deferred ls-remote must NOT block owner answers in `v2::step`.
    {
        // Reset next_attempt_ms so `v2::step` actually runs the failing ls-remote on this tick.
        let mut p_mut = t.extra.get("v2_pending_push_retry").unwrap().clone();
        p_mut["next_attempt_ms"] = json!(0);
        t.extra.insert("v2_pending_push_retry".into(), p_mut);
        let ask_id = t.asks.get("open").expect("open ask present").message;
        save(&mut shared.lock(), &mut t).unwrap();
        let mut core = shared.lock();
        let owner = crate::messages::caller(&core, None);
        crate::messages::reply(&mut core, &owner, ask_id, "Discard", Some("Discard")).unwrap();
    }
    befx::with_retry_git_env(transient.clone(), || {});
    // Use `v2::step` with failing ls-remote via test hook: set retry env across the step.
    let step_res = befx::run_with_retry_git_env(transient.clone(), v2::step(&shared, &cfg, &mut t)).await;
    assert!(step_res.is_ok(), "v2::step must succeed while processing owner answer: {step_res:?}");
    assert_eq!(t.state, "discarded", "owner's Discard answer must not be blocked by failing ls-remote");

    // 3. Auth or local error drops the marker and raises attention asking the owner to retry.
    let (d2, _t2, push2, _pr2, _rr2, _tip2) = probe2_open_chain(&shared, &repo, "r33b").await;
    let _ = set_effect_state(&shared, push2, "failed", Some("provider_refused"), None);
    let _ = probe2_retry(&shared, push2).expect("queue push retry 2");
    let mut t2 = get(&shared.lock(), &d2).unwrap().unwrap();
    let local_err = crate::control::publisher::push::GitEnv { gh_bin: Some(PathBuf::from("relative-not-absolute-gh")), gh_config_dir: None, extra_env: vec![] };
    let r_local = befx::process_pending_push_retry_with_env(&shared, &mut t2, &local_err).await;
    assert!(r_local.is_err(), "local/auth error should report Err");
    assert!(!t2.extra.contains_key("v2_pending_push_retry"), "local/auth error must drop v2_pending_push_retry from task");
    let reloaded = get(&shared.lock(), &d2).unwrap().unwrap();
    assert!(!reloaded.extra.contains_key("v2_pending_push_retry"), "local/auth error must persist marker removal");
    let att = shared.lock().build.attention.get(&d2).cloned();
    assert!(att.as_ref().is_some_and(|a| a.kind == "effect-failed" && a.text.to_ascii_lowercase().contains("retry")), "local/auth error must raise retry attention: {att:?}");
}

/// `process_pending_push_retry_with_env` must check that the chain still
/// points at `old` AND that `old` is still Failed/Invalidated BEFORE proposing `v<n+1>`.
#[tokio::test]
async fn r3_nit1_deferred_push_retry_skips_propose_if_chain_or_old_state_moved() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("r3-nit1");
    let repo = TestRepo::new("r3-nit1");
    let env = probe2_git_env(&repo);

    // Case A: chain moved on in DB before deferred step commits.
    let (d1, _t1, push1, _pr1, _rr1, _tip1) = probe2_open_chain(&shared, &repo, "n1a").await;
    let _ = set_effect_state(&shared, push1, "failed", Some("provider_refused"), None);
    let _ = probe2_retry(&shared, push1).expect("queue retry 1");
    let mut stale_t1 = get(&shared.lock(), &d1).unwrap().unwrap();
    {
        let mut fresh = get(&shared.lock(), &d1).unwrap().unwrap();
        let other_push = EffectId(cs::new_id());
        fresh.extra["v2_open_chain"]["push"] = json!(other_push.hex());
        save(&mut shared.lock(), &mut fresh).unwrap();
    }
    let res1 = befx::process_pending_push_retry_with_env(&shared, &mut stale_t1, &env).await.unwrap();
    assert_eq!(res1, None, "must not propose v2 when chain no longer points at old push");
    let v2_count1: i64 = shared.lock().store.conn().query_row("SELECT COUNT(*) FROM exec_effects WHERE docket = ?1 AND op_key LIKE '%:v2'", [&d1], |r| r.get(0)).unwrap();
    assert_eq!(v2_count1, 0, "no orphan v2 effect may be proposed when chain moved");

    // Case B: old push state changed to Confirmed before deferred step commits.
    let (d2, _t2, push2, _pr2, _rr2, tip2) = probe2_open_chain(&shared, &repo, "n1b").await;
    let _ = set_effect_state(&shared, push2, "failed", Some("provider_refused"), None);
    let _ = probe2_retry(&shared, push2).expect("queue retry 2");
    let mut t2 = get(&shared.lock(), &d2).unwrap().unwrap();
    let _ = set_effect_state(&shared, push2, "confirmed", None, Some(ProviderReceipt::Pushed { branch: t2.branch.clone().unwrap(), sha: tip2 }));
    let res2 = befx::process_pending_push_retry_with_env(&shared, &mut t2, &env).await.unwrap();
    assert_eq!(res2, None, "must not propose v2 when old push is no longer Failed/Invalidated");
    let v2_count2: i64 = shared.lock().store.conn().query_row("SELECT COUNT(*) FROM exec_effects WHERE docket = ?1 AND op_key LIKE '%:v2'", [&d2], |r| r.get(0)).unwrap();
    assert_eq!(v2_count2, 0, "no orphan v2 effect may be proposed when old push confirmed");
}

/// `process_pending_push_retry_with_env` must update the live DB task with
/// a `v2_task_rev` CAS check instead of blindly overwriting concurrent task edits.
#[tokio::test]
async fn r3_nit2_deferred_push_retry_merges_latest_task_with_cas() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("r3-nit2");
    let repo = TestRepo::new("r3-nit2");
    let env = probe2_git_env(&repo);
    let (d, _t, push, _pr, _rr, _tip) = probe2_open_chain(&shared, &repo, "n2").await;
    let _ = set_effect_state(&shared, push, "failed", Some("provider_refused"), None);
    let _ = probe2_retry(&shared, push).expect("queue retry");
    let mut stale_t = get(&shared.lock(), &d).unwrap().unwrap();

    // Concurrent edit to task in DB while ls-remote is in flight.
    {
        let mut live = get(&shared.lock(), &d).unwrap().unwrap();
        live.outbox.push("concurrent-note".into());
        save(&mut shared.lock(), &mut live).unwrap();
    }

    let v2_id = befx::process_pending_push_retry_with_env(&shared, &mut stale_t, &env).await.unwrap();
    assert!(v2_id.is_some(), "deferred push retry must still propose v2");
    let after = get(&shared.lock(), &d).unwrap().unwrap();
    assert!(after.outbox.contains(&"concurrent-note".to_string()), "deferred push retry must not clobber concurrent task updates: {:?}", after.outbox);
}

/// Retrying a Build push through `apply_owner_command` returns `proposed: None`
/// (not the old effect ID) and states in the reply that clients should re-read.
#[tokio::test]
async fn r3_nit3_push_retry_returns_none_proposed_and_queued_reply() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("r3-nit3");
    let repo = TestRepo::new("r3-nit3");
    let (_d, _t, push, _pr, _rr, _tip) = probe2_open_chain(&shared, &repo, "n3").await;
    let view = set_effect_state(&shared, push, "failed", Some("provider_refused"), None);
    let cmd = cefx::EffectCommand {
        command_id: crate::execution::ids::CommandId(cs::new_id()),
        action: "retry".into(),
        expected_revision: view.revision,
        resolve_as: None,
        receipt: None,
        reason: None,
        block: None,
    };
    let out = cefx::apply_owner_command(&shared, push, &cmd).expect("push retry queued");
    assert_eq!(out.proposed, None, "deferred push retry must not report old push as proposed");
    let body: Value = serde_json::from_str(&out.body).expect("json body");
    assert_eq!(body["retry_queued"], json!(true), "reply should mark retry_queued: {body}");
    assert!(body["message"].as_str().is_some_and(|m| m.to_ascii_lowercase().contains("re-read")), "reply should tell clients to re-read: {body}");
}

/// `v2::discard` writes `state = "discarded"` in the same transaction as
/// invalidating pending effects, so a retry right after `discard` (before any
/// outer `save`) is immediately refused and cannot propose an untracked v2.
#[tokio::test]
async fn r3_nit4_discard_writes_discarded_in_same_tx_as_invalidation() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("r3-nit4");
    let repo = TestRepo::new("r3-nit4");
    let (d, _t, push, _pr, _rr, _tip) = probe2_open_chain(&shared, &repo, "n4").await;
    let _ = set_effect_state(&shared, push, "failed", Some("provider_refused"), None);

    let mut t = get(&shared.lock(), &d).unwrap().unwrap();
    // Call `v2::discard` directly WITHOUT calling an outer `save()` afterward.
    v2::discard(&shared, &mut t, "you discarded it").await.unwrap();

    let in_db = get(&shared.lock(), &d).unwrap().unwrap();
    assert_eq!(in_db.state, "discarded", "v2::discard must persist discarded atomically with invalidation");
    let err = probe2_retry(&shared, push).expect_err("retry immediately after discard must be refused");
    assert!(format!("{err:#}").contains("was discarded"), "unexpected error: {err:#}");
}

/// Where Build inserts a new v2 Build or starts a new v2 round, `role::intake`
/// (the `execution.control` check) must be read under the hub lock in the same
/// critical section as the insert, so a concurrent control change cannot slip in.
#[tokio::test]
async fn r3_v22_build_round_insert_checks_intake_under_hub_lock() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (shared, dir) = test_hub("r3-v22");
    let repo = TestRepo::new("r3-v22");
    let git_base = repo._dir.0.join("git");
    let settings_path = dir.0.join("settings.json");
    std::fs::write(&settings_path, r#"{ "execution": { "control": "https://studio.ts.net:7500" } }"#).unwrap();
    let _env = crate::settings::EnvGuard::set(&[("WH_SETTINGS", Some(&settings_path)), ("WH_GIT_BASE", Some(&git_base))]);
    let cfg = test_cfg(&repo.clone);
    let _wid = enroll_worker(&shared, "hub", "embedded", TrustClass::Owner, v2::WRITABLE_FEATURES, &["acme/api"]);

    // 0. `steps::insert_queued_build_locked` must check role::intake under the hub lock
    //    in the same critical section as inserting into build_tasks.
    let d0 = open_build_docket(&shared, "Build V22 Queue");
    let mut t0 = make_task(&d0, &repo.base);
    let err0 = super::steps::insert_queued_build_locked(&mut shared.lock(), &mut t0).expect_err("insert_queued_build_locked must refuse when execution.control is set");
    assert!(format!("{err0:#}").contains("Build takes new work on the Studio"), "unexpected insert error: {err0:#}");
    assert!(get(&shared.lock(), &d0).unwrap().is_none(), "refused insert must not write a build_tasks row");

    // 1. `v2::start` on a queued v2 Build must refuse when execution.control is set.
    let d1 = open_build_docket(&shared, "Build V22 Start");
    let mut t1 = make_task(&d1, &repo.base);
    t1.state = "queued".into();
    t1.phase = None;
    save(&mut shared.lock(), &mut t1).unwrap();
    let err1 = v2::start(&shared, &cfg, &mut t1).await.expect_err("v2::start must refuse when execution.control is set");
    assert!(format!("{err1:#}").contains("Build takes new work on the Studio"), "unexpected v2::start error: {err1:#}");
    assert_eq!(get(&shared.lock(), &d1).unwrap().unwrap().state, "queued");
    let run_count1: i64 = shared.lock().store.conn().query_row("SELECT COUNT(*) FROM exec_runs WHERE docket = ?1", [&d1], |r| r.get(0)).unwrap();
    assert_eq!(run_count1, 0, "refused v2::start must leave no active run");

    // 2. `v2::address_start` on an open v2 Build must refuse before inserting a new round.
    let d2 = open_build_docket(&shared, "Build V22 Address");
    let branch = format!("wh/{d2}-v22");
    let origin = repo._dir.0.join("git/acme/api.git");
    git_cmd(&repo.clone, &repo.env, &["checkout", "-b", &branch, repo.base.as_str()]);
    std::fs::write(repo.clone.join("v22.txt"), "hello\n").unwrap();
    git_cmd(&repo.clone, &repo.env, &["add", "v22.txt"]);
    git_cmd(&repo.clone, &repo.env, &["commit", "-m", "feat: v22"]);
    let branch_head = git_cmd(&repo.clone, &repo.env, &["rev-parse", "HEAD"]);
    git_cmd(&origin, &repo.env, &["fetch", repo.clone.to_str().unwrap(), &format!("refs/heads/{branch}:refs/heads/{branch}")]);
    git_cmd(&repo.clone, &repo.env, &["checkout", "main"]);

    let mut t2 = make_task(&d2, &repo.base);
    t2.state = "open".into();
    t2.phase = None;
    t2.branch = Some(branch);
    t2.pr_number = Some(99);
    t2.pushed_head = Some(branch_head.clone());
    save(&mut shared.lock(), &mut t2).unwrap();

    let open = super::address::Open {
        state: "OPEN".into(),
        me: "alice".into(),
        head: branch_head,
        base: "main".into(),
        base_oid: repo.base.as_str().to_string(),
        threads: vec![json!({ "comment_id": 101, "author": "dana", "path": "v22.txt", "line": 1, "body": "Fix." })],
        reviews: vec![],
        comments: vec![],
        rerequest: vec![],
        checks: vec![],
        base_state: None,
    };
    let err2 = v2::address_start(&shared, &cfg, &mut t2, open).await.expect_err("v2::address_start must refuse when execution.control is set");
    assert!(format!("{err2:#}").contains("Build takes new work on the Studio"), "unexpected v2::address_start error: {err2:#}");
    let after2 = get(&shared.lock(), &d2).unwrap().unwrap();
    assert_eq!(after2.state, "open");
    assert_eq!(after2.rounds, 0);
    assert!(after2.round.is_none());
    let run_count2: i64 = shared.lock().store.conn().query_row("SELECT COUNT(*) FROM exec_runs WHERE docket = ?1", [&d2], |r| r.get(0)).unwrap();
    assert_eq!(run_count2, 0, "refused v2::address_start must insert no run");

    // 3. Clearing execution.control restores intake under the hub lock and allows insert.
    std::fs::write(&settings_path, "{}\n").unwrap();
    let ok = super::steps::insert_queued_build_locked(&mut shared.lock(), &mut t0).expect("unset execution.control allows insert");
    assert_eq!(ok["state"], json!("queued"));
    assert_eq!(get(&shared.lock(), &d0).unwrap().unwrap().state, "queued");
}

fn r4_transient_env() -> crate::control::publisher::push::GitEnv {
    crate::control::publisher::push::GitEnv {
        gh_bin: Some(PathBuf::from("/usr/bin/true")),
        gh_config_dir: None,
        extra_env: vec![("WH_GIT_BASE".into(), "http://127.0.0.1:1/acme/api.git".into())],
    }
}

/// Transient deferred `ls-remote` failure must return the same attention text
/// on the failing tick and subsequent waiting ticks so the watch loop does not flip
/// and append duplicate `build-attention` entries every backoff cycle.
#[tokio::test]
async fn r4_3_backoff_attention_text_stable_across_failing_and_waiting_ticks() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("r4-3");
    let repo = TestRepo::new("r4-3");
    let cfg = test_cfg(&repo.clone);
    let (d, _t, push, _pr, _rr, _tip) = probe2_open_chain(&shared, &repo, "r43").await;
    let _ = set_effect_state(&shared, push, "failed", Some("provider_refused"), None);
    probe2_retry(&shared, push).expect("retry");
    let mut t = get(&shared.lock(), &d).unwrap().unwrap();
    t.phase = Some("opening".into());
    save(&mut shared.lock(), &mut t).unwrap();

    let env = r4_transient_env();
    let failing = befx::run_with_retry_git_env(env.clone(), v2::step(&shared, &cfg, &mut t)).await.unwrap();
    let waiting = befx::run_with_retry_git_env(env.clone(), v2::step(&shared, &cfg, &mut t)).await.unwrap();
    assert!(failing.is_some() && waiting.is_some(), "both failing and waiting ticks must surface attention");
    assert_eq!(failing, waiting, "attention must stay identical across failing and waiting ticks");
}

/// After an auth/local error drops `v2_pending_push_retry`, the sticky
/// `v2_push_retry_stopped` attention must survive subsequent ticks (so `watch.rs`
/// does not clear it) until the owner retries or resolves the push.
#[tokio::test]
async fn r4_4_stopped_push_retry_attention_survives_next_tick_and_clears_on_retry_or_confirm() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("r4-4");
    let repo = TestRepo::new("r4-4");
    let cfg = test_cfg(&repo.clone);
    let (d, _t, push, _pr, _rr, tip) = probe2_open_chain(&shared, &repo, "r44").await;
    let _ = set_effect_state(&shared, push, "failed", Some("provider_refused"), None);
    probe2_retry(&shared, push).expect("retry");
    let mut t = get(&shared.lock(), &d).unwrap().unwrap();
    t.phase = Some("opening".into());
    save(&mut shared.lock(), &mut t).unwrap();

    let local = crate::control::publisher::push::GitEnv { gh_bin: Some(PathBuf::from("relative-gh")), gh_config_dir: None, extra_env: vec![] };
    let tick1 = befx::run_with_retry_git_env(local.clone(), v2::step(&shared, &cfg, &mut t)).await.unwrap();
    let tick2 = befx::run_with_retry_git_env(local.clone(), v2::step(&shared, &cfg, &mut t)).await.unwrap();
    assert!(tick1.is_some() && tick2.is_some(), "stopped push retry attention must survive tick 2: tick1={tick1:?}, tick2={tick2:?}");
    assert_eq!(tick1, tick2, "sticky attention text must remain stable across ticks");
    assert!(!get(&shared.lock(), &d).unwrap().unwrap().extra.contains_key("v2_pending_push_retry"));

    // Owner retrying the push clears the sticky stopped marker.
    probe2_retry(&shared, push).expect("owner retries push again");
    let reloaded = get(&shared.lock(), &d).unwrap().unwrap();
    assert!(!reloaded.extra.contains_key("v2_push_retry_stopped"), "retrying push must clear v2_push_retry_stopped");

    // Re-trigger stopped error, then verify resolving/confirming the push via a real legal
    // state transition (Unknown -> resolve as confirmed) clears it too.
    let mut t = reloaded;
    let _ = befx::run_with_retry_git_env(local.clone(), v2::step(&shared, &cfg, &mut t)).await.unwrap();
    assert!(get(&shared.lock(), &d).unwrap().unwrap().extra.contains_key("v2_push_retry_stopped"));
    let _ = set_effect_state(&shared, push, "unknown", None, None);
    let rev = cefx::get(shared.lock().store.conn(), push).unwrap().unwrap().revision;
    let resolve_cmd = cefx::EffectCommand {
        command_id: crate::execution::ids::CommandId(cs::new_id()),
        action: "resolve".into(),
        expected_revision: rev,
        resolve_as: Some(cefx::ResolveAs::Confirmed),
        receipt: Some(ProviderReceipt::Pushed { branch: t.branch.clone().unwrap(), sha: tip }),
        reason: Some("verified on GitHub".into()),
        block: None,
    };
    cefx::apply_owner_command(&shared, push, &resolve_cmd).unwrap();
    let confirmed = cviews::effect_view(shared.lock().store.conn(), push).unwrap().unwrap();
    befx::on_effect(&shared, &confirmed).await.unwrap();
    let mut after = get(&shared.lock(), &d).unwrap().unwrap();
    assert!(!after.extra.contains_key("v2_push_retry_stopped"), "confirming push must clear v2_push_retry_stopped");
    let tick_after = befx::run_with_retry_git_env(local, v2::step(&shared, &cfg, &mut after)).await.unwrap();
    assert_eq!(tick_after, None, "no stale stopped attention after push confirms");
}

/// GitHub "Repository not found" / "does not appear to be a git repository
/// ... correct access rights" is classified as an access/local error and drops the
/// deferred push retry marker instead of backing off forever.
#[tokio::test]
async fn r4_nit1_repo_not_found_is_access_error_and_drops_marker() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("r4-nit1");
    let repo = TestRepo::new("r4-nit1");
    let (d, _t, push, _pr, _rr, _tip) = probe2_open_chain(&shared, &repo, "r4n1").await;
    let _ = set_effect_state(&shared, push, "failed", Some("provider_refused"), None);
    probe2_retry(&shared, push).expect("retry");
    let mut t = get(&shared.lock(), &d).unwrap().unwrap();
    let missing_repo = crate::control::publisher::push::GitEnv {
        gh_bin: Some(PathBuf::from("/usr/bin/true")),
        gh_config_dir: None,
        extra_env: vec![("WH_GIT_BASE".into(), "/nonexistent/r4-nit1-missing.git".into())],
    };
    let r = befx::process_pending_push_retry_with_env(&shared, &mut t, &missing_repo).await;
    assert!(r.is_err());
    assert!(!t.extra.contains_key("v2_pending_push_retry"), "missing/no-access repo must drop v2_pending_push_retry immediately");
    assert!(get(&shared.lock(), &d).unwrap().unwrap().extra.contains_key("v2_push_retry_stopped"));
}

/// `review::github::gh()` (via `gh_run`) must panic in unit tests without
/// a `WH_GH` test stand-in, not just `login()`.
#[tokio::test]
#[should_panic(expected = "WH_GH")]
async fn r4_nit2_gh_run_panics_without_standin() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let _env = crate::settings::EnvGuard::set(&[("WH_GH", None::<&Path>)]);
    let _ = crate::review::github::gh(&["api", "user"], None).await;
}

/// `invalidate_all_and_discard` must persist the reloaded DB task row
/// (preserving concurrent updates such as `outbox` or `v2_handled_effects`), not
/// overwrite it with the caller's stale snapshot.
#[tokio::test]
async fn r4_nit4_invalidate_all_and_discard_preserves_reloaded_db_row() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("r4-nit4");
    let repo = TestRepo::new("r4-nit4");
    let (d, _t, _push, _pr, _rr, _tip) = probe2_open_chain(&shared, &repo, "r4n4").await;
    let mut stale = get(&shared.lock(), &d).unwrap().unwrap();

    // Concurrent DB update lands after `stale` was loaded.
    {
        let mut live = get(&shared.lock(), &d).unwrap().unwrap();
        live.outbox.push("concurrent-before-discard".into());
        live.extra.insert("v2_handled_effects".into(), json!(["eff-already-recorded"]));
        save(&mut shared.lock(), &mut live).unwrap();
    }

    befx::invalidate_all_and_discard(&shared, &mut stale, "you discarded it").unwrap();
    let after = get(&shared.lock(), &d).unwrap().unwrap();
    assert_eq!(after.state, "discarded");
    assert!(after.outbox.contains(&"concurrent-before-discard".to_string()), "reloaded outbox must be preserved: {:?}", after.outbox);
    assert_eq!(after.extra.get("v2_handled_effects"), Some(&json!(["eff-already-recorded"])), "reloaded handled effects must be preserved");
    assert_eq!(stale.state, "discarded");
    assert!(stale.outbox.contains(&"concurrent-before-discard".to_string()), "caller task should sync with reloaded row");
}

/// `steps::start_from` opens a new GitHub-issue docket and queues the
/// Build inside a single `shared.lock()` critical section (checking `role::intake`
/// once under that lock, never dropping the lock between `open` and `save`).
#[tokio::test]
async fn r4_nit3_start_from_github_opens_and_queues_in_one_lock_section() {
    use std::os::unix::fs::PermissionsExt;
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (shared, dir) = test_hub("r4-nit3");
    let repo = TestRepo::new("r4-nit3");
    let cfg_path = dir.0.join("build.lua");
    std::fs::write(&cfg_path, format!("return {{ repos = {{ ['acme/api'] = {{ checkout = {:?} }} }} }}\n", repo.clone.display().to_string())).unwrap();
    let settings_path = dir.0.join("settings.json");
    std::fs::write(&settings_path, "{}\n").unwrap();

    // Stand-in `gh` that flips `execution.control` mid-call (simulating a control
    // change during the async `gh issue view`), then returns a valid open issue.
    let gh_flip = dir.0.join("gh-flip");
    let stub = format!(
        "#!/bin/sh\nprintf '{{\"execution\":{{\"control\":\"https://studio.ts.net:7500\"}}}}\\n' > {:?}\nprintf '{{\"number\":42,\"title\":\"Mid-flight\",\"body\":\"Spec\",\"url\":\"https://github.com/acme/api/issues/42\",\"state\":\"OPEN\"}}'\n",
        settings_path.display().to_string()
    );
    std::fs::write(&gh_flip, stub).unwrap();
    std::fs::set_permissions(&gh_flip, std::fs::Permissions::from_mode(0o755)).unwrap();

    let _env = crate::settings::EnvGuard::set(&[("WH_SETTINGS", Some(&settings_path)), ("WH_BUILD_CONFIG", Some(&cfg_path)), ("WH_GH", Some(&gh_flip))]);

    let err = super::steps::start_from(&shared, "acme/api#42", Some("acme/api")).await.expect_err("control flip during gh issue view must be refused");
    assert!(format!("{err:#}").contains("Build takes new work on the Studio"), "unexpected error: {err:#}");
    let dockets: i64 = shared.lock().store.conn().query_row("SELECT COUNT(*) FROM dockets", [], |r| r.get(0)).unwrap();
    assert_eq!(dockets, 0, "refused start_from must not leave an orphan docket");
    assert!(super::all(&shared.lock()).unwrap().is_empty(), "refused start_from must not insert a build_tasks row");

    // Verify source structure: `start_from` has no second `shared.lock()` after `gh_issue`/`linear` open.
    let steps_src = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/build/steps.rs")).unwrap();
    let start_fn = steps_src.split("pub async fn start_from").nth(1).unwrap().split("// ---- Prep ----").next().unwrap();
    assert!(!start_fn.contains("};\n    let mut core = shared.lock();\n    insert_queued_build_locked"), "start_from must open and queue in one lock section");
}

/// Authorizing a Build's push via the Effects API must close the docket's
/// open-gate ask (marking it `answered`, attributed to the effect command without
/// inventing a reply), transition the Build cleanly to `open` when push/pr confirm,
/// and treat any late answer to the ask as a no-op with a clear note and no second push.
#[tokio::test]
async fn r5_2_authorizing_push_via_effects_api_settles_open_ask_and_ignores_late_reply() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("r5-2");
    let repo = TestRepo::new("r5-2");
    let cfg = test_cfg(&repo.clone);

    let propose_open_only = |shared: &Shared, repo: &TestRepo, cfg: &Config, tag: &str| {
        let shared = shared.clone();
        let cfg = cfg.clone();
        let d = open_build_docket(&shared, &format!("Probe {tag}"));
        let branch = format!("wh/{d}-{tag}");
        let (tip, rb, rb_bytes) = repo.make_bundle(&branch, "f.txt", &format!("{tag}\n"), &format!("feat: {tag}"));
        let mut t = make_task(&d, &repo.base);
        t.branch = Some(branch);
        t.built_head = Some(tip.as_str().to_string());
        t.checked_head = Some(tip.as_str().to_string());
        t.extra.insert("v2_built_bundle".into(), serde_json::to_value(&rb).unwrap());
        t.extra.insert("v2_pr_json_text".into(), json!(r#"{"title":"Add feature","body":"Implements feature."}"#));
        {
            let mut core = shared.lock();
            put_blob(&mut core, &rb_bytes);
            save(&mut core, &mut t).unwrap();
        }
        async move {
            befx::propose_and_ask_open(&shared, &cfg, &mut t).await.unwrap();
            save(&mut shared.lock(), &mut t).unwrap();
            let oc = t.extra.get("v2_open_chain").unwrap().clone();
            let push = EffectId::parse(oc["push"].as_str().unwrap()).unwrap();
            let pr = EffectId::parse(oc["pr_create"].as_str().unwrap()).unwrap();
            (d, t, push, pr, tip)
        }
    };

    let (d, mut t, push, pr, tip) = propose_open_only(&shared, &repo, &cfg, "r52").await;
    let ask_id = t.asks.get("open").expect("open ask present").message;
    assert_eq!(shared.lock().store.message(ask_id).unwrap().unwrap().status, "open");

    // 1. Owner authorizes the push from the Effects screen (POST /api/v1/effects/{push}/commands).
    let push_rev = cefx::get(shared.lock().store.conn(), push).unwrap().unwrap().revision;
    let cmd = cefx::EffectCommand {
        command_id: crate::execution::ids::CommandId(cs::new_id()),
        action: "authorize".into(),
        expected_revision: push_rev,
        resolve_as: None,
        receipt: None,
        reason: Some("approved from Effects".into()),
        block: None,
    };
    cefx::apply_owner_command(&shared, push, &cmd).expect("authorize via effects API");

    // Ask must immediately be marked answered (attributed to the effect, no invented reply).
    let msg = shared.lock().store.message(ask_id).unwrap().unwrap();
    assert_eq!(msg.status, "answered", "open-gate ask must be marked answered after Effects authorize");
    assert!(msg.why.as_deref().is_some_and(|w| w.contains(&push.short())), "ask why should name effect {}: {:?}", push.short(), msg.why);
    assert!(crate::messages::answer_to(&shared.lock(), ask_id).is_none(), "must not invent a fake reply message");
    let mid = get(&shared.lock(), &d).unwrap().unwrap();
    assert!(!mid.asks.contains_key("open"), "t.asks must no longer hold open ask");
    assert_eq!(mid.phase(), "opening");

    // 2. Push and pr_create confirm -> Build goes to `open` with pr_number, no second effect.
    let pv = set_effect_state(&shared, push, "confirmed", None, Some(ProviderReceipt::Pushed { branch: t.branch.clone().unwrap(), sha: tip.clone() }));
    befx::on_effect(&shared, &pv).await.unwrap();
    let prv = set_effect_state(&shared, pr, "confirmed", None, Some(ProviderReceipt::Pr { number: 55, url: "https://github.com/acme/api/pull/55".into(), reused: false }));
    befx::on_effect(&shared, &prv).await.unwrap();
    let after = get(&shared.lock(), &d).unwrap().unwrap();
    assert_eq!(after.state, "open");
    assert_eq!(after.pr_number, Some(55));
    let push_count: i64 = shared.lock().store.conn().query_row("SELECT COUNT(*) FROM exec_effects WHERE docket = ?1 AND kind = 'push'", [&d], |r| r.get(0)).unwrap();
    assert_eq!(push_count, 1, "must not propose a second push");

    // Late "Discard" reply after Build is already open (fresh snapshot) must be a no-op with a note.
    {
        let mut core = shared.lock();
        let owner = crate::messages::caller(&core, None);
        crate::messages::reply(&mut core, &owner, ask_id, "Discard", Some("Discard")).unwrap();
    }
    let mut open_t = get(&shared.lock(), &d).unwrap().unwrap();
    super::steps::step_open(&shared, &cfg, &mut open_t, false).await.unwrap();
    assert_eq!(open_t.state, "open", "late Discard reply after PR opened must not discard Build");
    let has_open_note = shared
        .lock()
        .store
        .entries(&d)
        .unwrap()
        .iter()
        .filter_map(|s| s.entry().ok())
        .any(|e| e.body.as_deref().is_some_and(|b| b.contains("Ignored answer") && b.contains(&push.short())));
    assert!(has_open_note, "late reply after Build opened must record a clear note on the docket");

    // 3. Race: owner answers an open ask after the push was already authorized via Effects API
    //    (e.g. a stale Task snapshot still holds `open` in `t.asks`). Answer is a no-op with
    //    a clear note on the docket, never a second push or discard.
    let (d2, mut t2, push2, _pr2, _tip2) = propose_open_only(&shared, &repo, &cfg, "r52b").await;
    let ask2 = t2.asks.get("open").expect("open ask 2").message;
    let push2_rev = cefx::get(shared.lock().store.conn(), push2).unwrap().unwrap().revision;
    let cmd2 = cefx::EffectCommand {
        command_id: crate::execution::ids::CommandId(cs::new_id()),
        action: "authorize".into(),
        expected_revision: push2_rev,
        resolve_as: None,
        receipt: None,
        reason: Some("approved from Effects".into()),
        block: None,
    };
    cefx::apply_owner_command(&shared, push2, &cmd2).expect("authorize 2");
    // Simulate a late reply arriving on ask2 while caller still holds pre-authorize snapshot `t2`.
    {
        let mut core = shared.lock();
        let owner = crate::messages::caller(&core, None);
        crate::messages::reply(&mut core, &owner, ask2, "Open PR", Some("Open PR")).unwrap();
    }
    v2::step(&shared, &cfg, &mut t2).await.unwrap();
    let push2_count: i64 = shared.lock().store.conn().query_row("SELECT COUNT(*) FROM exec_effects WHERE docket = ?1 AND kind = 'push'", [&d2], |r| r.get(0)).unwrap();
    assert_eq!(push2_count, 1, "late open-ask answer after Effects authorize must not create a second push");
    assert!(!t2.asks.contains_key("open"));
    let has_note = shared
        .lock()
        .store
        .entries(&d2)
        .unwrap()
        .iter()
        .filter_map(|s| s.entry().ok())
        .any(|e| e.body.as_deref().is_some_and(|b| b.contains("already") && b.contains(&push2.short())));
    assert!(has_note, "late answer after Effects authorize must record a clear note on the docket");
    let _ = &mut t;
}

/// `pending_push_retry_attention` only returns `v2_push_retry_stopped` while
/// its `effect` is still the current open or address chain's push.
#[tokio::test]
async fn r5_nit1_stopped_attention_scoped_to_current_chain_push() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("r5-nit1");
    let repo = TestRepo::new("r5-nit1");
    let cfg = test_cfg(&repo.clone);
    let (d, _t, push, _pr, _rr, _tip) = probe2_open_chain(&shared, &repo, "r5n1").await;
    let _ = set_effect_state(&shared, push, "failed", Some("provider_refused"), None);
    probe2_retry(&shared, push).expect("retry");
    let mut t = get(&shared.lock(), &d).unwrap().unwrap();
    t.phase = Some("opening".into());
    save(&mut shared.lock(), &mut t).unwrap();
    let local = crate::control::publisher::push::GitEnv { gh_bin: Some(PathBuf::from("relative-gh")), gh_config_dir: None, extra_env: vec![] };
    let _ = befx::run_with_retry_git_env(local, v2::step(&shared, &cfg, &mut t)).await.unwrap();

    let mut row = get(&shared.lock(), &d).unwrap().unwrap();
    assert!(befx::pending_push_retry_attention(&row).is_some(), "stopped attention active while push matches chain");
    let mut oc = row.extra["v2_open_chain"].clone();
    oc["push"] = json!(random_id().hex());
    row.extra.insert("v2_open_chain".into(), oc);
    assert!(befx::pending_push_retry_attention(&row).is_none(), "stopped attention must not show once chain moved to a new push");
}

/// A stale watch-loop `save()` must not resurrect `v2_push_retry_stopped`
/// after the DB row cleared it (e.g. when the push was resolved/confirmed).
#[tokio::test]
async fn r5_nit2_stale_watch_save_does_not_resurrect_stopped_marker() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("r5-nit2");
    let repo = TestRepo::new("r5-nit2");
    let cfg = test_cfg(&repo.clone);
    let (d, _t, push, _pr, _rr, tip) = probe2_open_chain(&shared, &repo, "r5n2").await;
    let _ = set_effect_state(&shared, push, "failed", Some("provider_refused"), None);
    probe2_retry(&shared, push).expect("retry");
    let mut t = get(&shared.lock(), &d).unwrap().unwrap();
    t.phase = Some("opening".into());
    save(&mut shared.lock(), &mut t).unwrap();
    let local = crate::control::publisher::push::GitEnv { gh_bin: Some(PathBuf::from("relative-gh")), gh_config_dir: None, extra_env: vec![] };
    let _ = befx::run_with_retry_git_env(local, v2::step(&shared, &cfg, &mut t)).await.unwrap();

    let mut stale = get(&shared.lock(), &d).unwrap().unwrap();
    assert!(stale.extra.contains_key("v2_push_retry_stopped"));
    // Real path: owner retries and push v2 confirms (or Unknown -> resolve as confirmed).
    let _ = set_effect_state(&shared, push, "unknown", None, None);
    let rev = cefx::get(shared.lock().store.conn(), push).unwrap().unwrap().revision;
    let resolve_cmd = cefx::EffectCommand {
        command_id: crate::execution::ids::CommandId(cs::new_id()),
        action: "resolve".into(),
        expected_revision: rev,
        resolve_as: Some(cefx::ResolveAs::Confirmed),
        receipt: Some(ProviderReceipt::Pushed { branch: stale.branch.clone().unwrap(), sha: tip }),
        reason: Some("verified on GitHub".into()),
        block: None,
    };
    cefx::apply_owner_command(&shared, push, &resolve_cmd).unwrap();
    let view = cviews::effect_view(shared.lock().store.conn(), push).unwrap().unwrap();
    befx::on_effect(&shared, &view).await.unwrap();
    assert!(!get(&shared.lock(), &d).unwrap().unwrap().extra.contains_key("v2_push_retry_stopped"));

    stale.extra.insert("r5_touched".into(), json!(true));
    save(&mut shared.lock(), &mut stale).unwrap();
    let row = get(&shared.lock(), &d).unwrap().unwrap();
    assert!(!row.extra.contains_key("v2_push_retry_stopped"), "stale watch save must not resurrect v2_push_retry_stopped");
}

/// If `process_pending_push_retry` fails with a new error while a valid
/// `v2_pending_push_retry` still holds an older `last_error`, `v2::step`'s Err arm
/// must show the new error, not the stale `last_error`.
#[tokio::test]
async fn r5_nit3_step_err_shows_new_error_not_stale_last_error() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("r5-nit3");
    let repo = TestRepo::new("r5-nit3");
    let cfg = test_cfg(&repo.clone);
    let (d, _t, push, _pr, _rr, _tip) = probe2_open_chain(&shared, &repo, "r5n3").await;
    let _ = set_effect_state(&shared, push, "failed", Some("provider_refused"), None);
    probe2_retry(&shared, push).expect("retry");
    let mut t = get(&shared.lock(), &d).unwrap().unwrap();
    t.phase = Some("opening".into());
    // Seed an old `last_error` in a valid `v2_pending_push_retry`, expire backoff,
    // and force the commit transaction inside `process_pending_push_retry` to fail
    // with a brand-new error (via a SQLite trigger on exec_effects INSERT).
    let mut p = t.extra["v2_pending_push_retry"].clone();
    p["last_error"] = json!("OLD STALE ERROR");
    p["next_attempt_ms"] = json!(0);
    t.extra.insert("v2_pending_push_retry".into(), p);
    save(&mut shared.lock(), &mut t).unwrap();
    shared.lock().store.conn().execute_batch("CREATE TRIGGER r5n3_fail_propose BEFORE INSERT ON exec_effects BEGIN SELECT RAISE(ABORT, 'NEW COMMIT FAILURE'); END;").unwrap();
    let att = befx::run_with_retry_git_env(probe2_git_env(&repo), v2::step(&shared, &cfg, &mut t)).await.unwrap().expect("error attention");
    shared.lock().store.conn().execute_batch("DROP TRIGGER r5n3_fail_propose;").unwrap();
    assert!(!att.text.contains("OLD STALE ERROR"), "must not show stale last_error: {}", att.text);
    assert!(att.text.contains("NEW COMMIT FAILURE"), "must show the new error: {}", att.text);
}

/// Stopping a deferred push retry on a local/access error must write
/// exactly ONE `build-attention` record entry (not one in `drop_pending_push_retry`
/// plus a second in the watch loop).
#[tokio::test]
async fn r5_nit4_stopped_push_retry_writes_one_attention_entry() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("r5-nit4");
    let repo = TestRepo::new("r5-nit4");
    let cfg = test_cfg(&repo.clone);
    let (d, _t, push, _pr, _rr, _tip) = probe2_open_chain(&shared, &repo, "r5n4").await;
    let _ = set_effect_state(&shared, push, "failed", Some("provider_refused"), None);
    probe2_retry(&shared, push).expect("retry");
    let mut t = get(&shared.lock(), &d).unwrap().unwrap();
    t.phase = Some("opening".into());
    save(&mut shared.lock(), &mut t).unwrap();

    let local = crate::control::publisher::push::GitEnv { gh_bin: Some(PathBuf::from("relative-gh")), gh_config_dir: None, extra_env: vec![] };
    let watch_record = |shared: &Shared, d: &str, att: Option<super::Attention>| {
        let mut core = shared.lock();
        let was = core.build.attention.get(d).cloned();
        if let Some(a) = att
            && Some(&a) != was.as_ref()
        {
            core.build.attention.insert(d.to_string(), a.clone());
            core.append(d, "observed", &Who::Hub, Some(a.text), json!({ "what": "build-attention", "kind": a.kind })).unwrap();
        }
    };
    let att1 = befx::run_with_retry_git_env(local.clone(), v2::step(&shared, &cfg, &mut t)).await.unwrap();
    watch_record(&shared, &d, att1);
    let att2 = befx::run_with_retry_git_env(local.clone(), v2::step(&shared, &cfg, &mut t)).await.unwrap();
    watch_record(&shared, &d, att2);
    // Simulate a hub restart: in-memory attention cleared, `build::load` runs on startup,
    // and the next watch tick runs `v2::step`.
    {
        let mut core = shared.lock();
        core.build.attention.clear();
        super::load(&mut core).unwrap();
    }
    let mut t_restart = get(&shared.lock(), &d).unwrap().unwrap();
    let att3 = befx::run_with_retry_git_env(local, v2::step(&shared, &cfg, &mut t_restart)).await.unwrap();
    watch_record(&shared, &d, att3);
    let core = shared.lock();
    let count = core.store.entries(&d).unwrap().iter().filter_map(|s| s.entry().ok()).filter(|e| e.data.get("what").and_then(Value::as_str) == Some("build-attention")).count();
    assert_eq!(count, 1, "stopping push retry must write exactly one build-attention entry, got {count}");
}

/// Real transient remote (`http://127.0.0.1:1`) keeps backoff attention
/// text identical across failing tick, waiting tick, and restart without another attempt.
#[tokio::test]
async fn r5_nit5_transient_backoff_text_stable_and_survives_restart() {
    let _hooks = scoped_build_hooks().await;
    let (shared, _dir) = test_hub("r5-nit5");
    let repo = TestRepo::new("r5-nit5");
    let cfg = test_cfg(&repo.clone);
    let (d, _t, push, _pr, _rr, _tip) = probe2_open_chain(&shared, &repo, "r5n5").await;
    let _ = set_effect_state(&shared, push, "failed", Some("provider_refused"), None);
    probe2_retry(&shared, push).expect("retry");
    let mut t = get(&shared.lock(), &d).unwrap().unwrap();
    t.phase = Some("opening".into());
    save(&mut shared.lock(), &mut t).unwrap();

    let env = r4_transient_env();
    let failing = befx::run_with_retry_git_env(env.clone(), v2::step(&shared, &cfg, &mut t)).await.unwrap();
    let waiting = befx::run_with_retry_git_env(env.clone(), v2::step(&shared, &cfg, &mut t)).await.unwrap();
    shared.lock().build.attention.clear();
    let mut t2 = get(&shared.lock(), &d).unwrap().unwrap();
    let after_restart = befx::run_with_retry_git_env(env, v2::step(&shared, &cfg, &mut t2)).await.unwrap();
    let p = get(&shared.lock(), &d).unwrap().unwrap().extra["v2_pending_push_retry"].clone();
    assert!(failing.as_ref().is_some_and(|a| a.text.contains("waiting to retry")), "unexpected failing attention: {failing:?}");
    assert_eq!(failing, waiting);
    assert_eq!(failing, after_restart);
    assert_eq!(p["attempts"], json!(1));
}

#[tokio::test]
async fn scoped_build_hooks_restores_owner_command_hook_on_drop() {
    {
        let _guard = scoped_build_hooks().await;
        assert!(cefx::has_scoped_owner_command_override("build"), "scoped_build_hooks must install a scoped owner-command override");
        assert!(cefx::owner_command_hook("build").is_some(), "scoped_build_hooks must expose build owner hook while held");
    }
    // Acquire the registry lock so no concurrent scoped_build_hooks() is active when asserting cleanup.
    let _reg = cefx::guard_retry_registry().await;
    assert!(!cefx::has_scoped_owner_command_override("build"), "dropping scoped_build_hooks must clear its scoped owner-command override");
}
