//! Review's v2 unit and integration tests: T14 end-to-end on stand-ins (dispatcher +
//! publisher + `scripts/fake-gh`), engine selection & legacy PR path, placement
//! and fixture parity (`m4/review-runs.json`), checker-only refresh, partial
//! drafts, `auto`/`rule` policies, fault recovery + `ReviewRetryHandler`, and
//! linked-hub intake refusal.

use super::*;
use crate::control::admit::Disposition;
use crate::control::effects::{self, EffectCommand};
use crate::control::publisher::{GhCredential, Publisher};
use crate::control::results;
use crate::control::store as cs;
use crate::execution::binding::BindingState;
use crate::execution::codes::{Outcome, ReasonCode};
use crate::execution::digest::{canonical, spec_digest};
use crate::execution::effect::{BasisKind, EffectState, Payload};
use crate::execution::ids::{AttemptRef, BindingId, CommandId, Digest, EffectId, GitOid, OfferId, RunId, WorkerId};
use crate::execution::input::DeliveryKind;
use crate::execution::spec::{AgentApp, IsolationMode, Placement, RoleKind, RunSpec, WorkspaceSpec};
use crate::execution::state::AttemptPhase;
use crate::execution::wire::{EventBody, FileRef};
use crate::execution::worker::{AgentCap, Capabilities, Grant, Limits, ProtocolRange, TrustClass, WorkerKind, WorkspaceCaps};
use crate::hub::{Shared, TestDir, test_core};
use crate::review::config;
use crate::review::pr::Pr;
use crate::review::rounds::{self, Asker, Decided};
use crate::review::watch;
use rusqlite::params;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

/// RAII env guard restored on drop (used under `crate::settings::ENV_LOCK`).
struct EnvGuard(Vec<(String, Option<String>)>);

impl EnvGuard {
    fn set(pairs: &[(String, String)]) -> Self {
        let mut prev = Vec::with_capacity(pairs.len());
        for (k, v) in pairs {
            prev.push((k.clone(), std::env::var(k).ok()));
            // SAFETY: caller holds `crate::settings::ENV_LOCK`.
            unsafe { std::env::set_var(k, v) };
        }
        EnvGuard(prev)
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, v) in self.0.drain(..) {
            // SAFETY: caller holds `crate::settings::ENV_LOCK`.
            unsafe {
                match v {
                    Some(val) => std::env::set_var(&k, val),
                    None => std::env::remove_var(&k),
                }
            }
        }
    }
}

fn git_sync(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git").args(args).current_dir(dir).output().expect("run git");
    assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Stand-in harness: local bare git origin, author clone, hub checkout,
/// `scripts/fake-gh` wrapper (all REST writes/reads go to `scripts/fake-gh`),
/// and an in-memory hub with embedded + remote workers enrolled.
struct ReviewHarness {
    _dir: TestDir,
    _env: EnvGuard,
    root: PathBuf,
    author: PathBuf,
    fake_gh_dir: PathBuf,
    fake_gh_script: PathBuf,
    shared: Shared,
    clock: Arc<crate::clock::FakeClock>,
    w_hub: WorkerId,
    w_remote: WorkerId,
    head1: String,
    base_sha: String,
}

impl Drop for ReviewHarness {
    fn drop(&mut self) {
        crate::control::bundles::set_test_settings(None);
    }
}

impl ReviewHarness {
    fn new(tag: &str, cfg_extra: Value) -> Self {
        let root = std::env::temp_dir().join(format!("wh-m4d-{tag}-{}", cs::new_id().short()));
        let _ = std::fs::remove_dir_all(&root);
        let origin = root.join("origin/acme/api.git");
        let author = root.join("author");
        let checkout = root.join("checkout");
        let fake_gh_dir = root.join("fake-gh");
        let wh_cfg_dir = root.join("wh-config");
        let home_dir = root.join("home");
        std::fs::create_dir_all(&origin).unwrap();
        std::fs::create_dir_all(&fake_gh_dir).unwrap();
        std::fs::create_dir_all(&wh_cfg_dir).unwrap();
        std::fs::create_dir_all(&home_dir).unwrap();
        std::fs::write(wh_cfg_dir.join("settings.json"), "{}").unwrap();

        git_sync(&origin, &["init", "--bare", "--quiet", "-b", "main", "."]);
        git_sync(&root, &["clone", "--quiet", origin.to_str().unwrap(), author.to_str().unwrap()]);
        git_sync(&author, &["config", "user.email", "dana@example.com"]);
        git_sync(&author, &["config", "user.name", "Dana"]);
        std::fs::create_dir_all(author.join("src")).unwrap();
        std::fs::create_dir_all(author.join("auth")).unwrap();
        std::fs::write(author.join("src/app.rs"), "pub fn retry() {}\n").unwrap();
        std::fs::write(author.join("auth/login.rs"), "pub fn login() {}\n").unwrap();
        git_sync(&author, &["add", "."]);
        git_sync(&author, &["commit", "--quiet", "-m", "chore: init"]);
        git_sync(&origin, &["fetch", "--quiet", author.to_str().unwrap(), "+HEAD:refs/heads/main"]);
        let base_sha = git_sync(&author, &["rev-parse", "HEAD"]);

        git_sync(&author, &["checkout", "--quiet", "-b", "retries"]);
        let mut body = String::from("pub fn retry() {}\n");
        for i in 1..=25 {
            body.push_str(&format!("pub fn backoff_{i}() {{}}\n"));
        }
        std::fs::write(author.join("src/app.rs"), body).unwrap();
        git_sync(&author, &["commit", "--quiet", "-am", "feat: backoff"]);
        git_sync(&origin, &["fetch", "--quiet", author.to_str().unwrap(), "+HEAD:refs/pull/61/head"]);
        let head1 = git_sync(&author, &["rev-parse", "HEAD"]);

        git_sync(&root, &["clone", "--quiet", origin.to_str().unwrap(), checkout.to_str().unwrap()]);

        // Populate fake-gh state.
        std::fs::write(fake_gh_dir.join("login"), "you\n").unwrap();
        std::fs::write(fake_gh_dir.join("reviews.json"), "[]").unwrap();
        std::fs::write(
            fake_gh_dir.join("comments.json"),
            serde_json::to_string(&json!([{
                "id": 9001,
                "repo": "acme/api",
                "pr": 61,
                "number": 61,
                "user": { "login": "dana" },
                "body": "Does backoff cap at 30s?"
            }]))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(fake_gh_dir.join("issue_comments.json"), "[]").unwrap();
        let prs = json!([{
            "number": 61,
            "repo": "acme/api",
            "url": "https://github.com/acme/api/pull/61",
            "html_url": "https://github.com/acme/api/pull/61",
            "state": "open",
            "title": "Retry with backoff",
            "body": "Adds exponential backoff.",
            "draft": false,
            "head": { "ref": "retries", "sha": head1 },
            "head_sha": head1,
            "base": { "ref": "main" },
            "user": { "login": "dana" }
        }]);
        std::fs::write(fake_gh_dir.join("prs.json"), serde_json::to_string(&prs).unwrap()).unwrap();

        // Build wrapper shim around real `scripts/fake-gh`: handles read-only
        // `pr diff`, `pr view --jq`, `pr checks`, and `api graphql` reads, and
        // execs real `scripts/fake-gh` for every REST call.
        let fake_gh_env = ["WH", "FAKE", "GH"].join("_");
        let fake_gh_script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/fake-gh");
        let shim = root.join("gh-shim");
        let shim_body = format!(
            r#"#!/bin/bash
set -euo pipefail
FAKE_GH="{fake_gh}"
ORIGIN="{origin}"
case "$*" in
  'pr diff'*)
    h=$(python3 -c 'import json,os; prs=json.load(open(os.path.join(os.environ["{fake_gh_env}"],"prs.json"))); print(prs[0]["head_sha"])')
    git --git-dir="$ORIGIN" diff "main...$h"
    exit 0
    ;;
  'pr checks'*)
    echo '[]'
    exit 0
    ;;
  'pr view'*'--jq .headRefOid'*)
    python3 -c 'import json,os; prs=json.load(open(os.path.join(os.environ["{fake_gh_env}"],"prs.json"))); print(prs[0]["head_sha"])'
    exit 0
    ;;
  'pr view'*)
    python3 -c '
import json, os
prs = json.load(open(os.path.join(os.environ["{fake_gh_env}"], "prs.json")))
p = prs[0]
out = {{
    "number": p["number"], "title": p["title"], "url": p["url"], "state": p["state"].upper(),
    "body": p.get("body", ""), "author": p["user"], "baseRefName": p["base"]["ref"],
    "headRefName": p["head"]["ref"], "headRefOid": p["head_sha"], "isDraft": p["draft"],
    "labels": p.get("labels", []), "files": [{{"path": "src/app.rs"}}], "commits": [],
    "additions": 25, "deletions": 0, "changedFiles": 1,
}}
print(json.dumps(out))
'
    exit 0
    ;;
  'api graphql'*reviewThreads*)
    echo '{{"data":{{"repository":{{"pullRequest":{{"reviewThreads":{{"nodes":[]}}}}}}}}}}'
    exit 0
    ;;
  *)
    exec "$FAKE_GH" "$@"
    ;;
esac
"#,
            fake_gh = fake_gh_script.display(),
            origin = origin.display(),
            fake_gh_env = fake_gh_env,
        );
        std::fs::write(&shim, shim_body).unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();

        let env = EnvGuard::set(&[
            ("HOME".into(), home_dir.display().to_string()),
            ("WH_GH".into(), shim.display().to_string()),
            (fake_gh_env, fake_gh_dir.display().to_string()),
            ("WH_GIT_BASE".into(), root.join("origin").display().to_string()),
            ("WH_CONFIG".into(), wh_cfg_dir.display().to_string()),
        ]);

        let mut core = test_core();
        let clock = Arc::new(crate::clock::FakeClock::at("2026-12-15T12:00:00.000Z"));
        core.clock = clock.clone();
        let at = core.clock.wall();
        let w_hub = WorkerId(cs::new_id());
        let w_remote = WorkerId(cs::new_id());
        cs::enroll_embedded(core.store.conn(), w_hub, "studio", "pk-studio", &at).unwrap();
        let caps = Capabilities {
            protocol: ProtocolRange { major: 1, minor_min: 0, minor_max: 1 },
            features: ["inputs.v1", "results.v1", "finish.v1", "refresh.v1"].into_iter().map(String::from).collect(),
            os: "macos".into(),
            arch: "aarch64".into(),
            runtimes: Vec::new(),
            agents: [AgentApp::ClaudeCode, AgentApp::Codex, AgentApp::Agy, AgentApp::Pi]
                .into_iter()
                .map(|app| AgentCap { app, version: None, hooks: true, models: Vec::new() })
                .collect(),
            tools: ["rust".into()].into_iter().collect(),
            workspace: WorkspaceCaps {
                folder: true,
                modes: [IsolationMode::Blind, IsolationMode::Isolated, IsolationMode::Writable].into_iter().collect(),
                local_clone: true,
                bundles: true,
                repos: BTreeSet::new(),
            },
            limits: Limits { slots: 8, disk_free_mb: 10_000, max_bundle_mb: 256 },
            ephemeral: false,
        };
        let caps_json = serde_json::to_string(&caps).unwrap();
        core.store.conn().execute("UPDATE exec_workers SET capabilities = ?2, minor = 1 WHERE worker_id = ?1", params![w_hub.hex(), caps_json]).unwrap();
        let remote_grant = Grant {
            revision: 1,
            projects: BTreeSet::new(),
            roles: [RoleKind::Reviewer, RoleKind::Checker].into_iter().collect(),
            pools: ["reviewers".into()].into_iter().collect(),
            max_slots: 4,
            trust: TrustClass::Owner,
            labels: BTreeSet::new(),
        };
        core.store
            .conn()
            .execute(
                "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, capabilities, minor, created_at, updated_at)
                 VALUES (?1, ?2, 'mini', 'pk-mini', 1, 'active', ?3, ?4, 1, ?5, ?5)",
                params![w_remote.hex(), cs::word(&WorkerKind::Host), serde_json::to_string(&remote_grant).unwrap(), caps_json, at],
            )
            .unwrap();

        let mut raw_cfg = json!({
            "repos": {
                "acme/api": {
                    "checkout": checkout.display().to_string(),
                }
            },
            "reviewers": [
                { "name": "claude", "agent": "claude" },
                { "name": "codex", "agent": "codex" }
            ],
            "checker": "claude",
            "post": "ask",
            "guides": { "review": "Review carefully.", "merge_risk": "Assess merge risk." }
        });
        if let (Some(dst), Some(src)) = (raw_cfg.as_object_mut(), cfg_extra.as_object()) {
            for (k, v) in src {
                if k == "repo_extra"
                    && let Some(re) = v.as_object()
                    && let Some(r) = dst["repos"]["acme/api"].as_object_mut()
                {
                    for (rk, rv) in re {
                        r.insert(rk.clone(), rv.clone());
                    }
                } else {
                    dst.insert(k.clone(), v.clone());
                }
            }
        }
        let cfg = config::from_value(config::path(), raw_cfg).unwrap();
        let rm = std::fs::metadata(config::path()).and_then(|m| m.modified()).ok();
        let sm = crate::settings::mtime();
        core.review.config = Some((Arc::new(cfg), rm, sm));
        core.runs.set_linked();

        let shared = Shared::new(core);
        crate::control::hooks::register("review", Arc::new(ReviewEffectHook));
        let mut clones = std::collections::BTreeMap::new();
        clones.insert("acme/api".to_string(), checkout.clone());
        crate::control::bundles::set_test_settings(Some(crate::control::bundles::Settings { clones: Some(clones), ..Default::default() }));

        Self { _dir: TestDir(root.clone()), _env: env, root, author, fake_gh_dir, fake_gh_script, shared, clock, w_hub, w_remote, head1, base_sha }
    }

    async fn publisher(&self) -> Publisher {
        let fake_gh_env = ["WH", "FAKE", "GH"].join("_");
        let cred = Arc::new(GhCredential {
            gh_override: Some(self.fake_gh_script.clone()),
            gh_config_dir: None,
            owner_gh_dir: None,
            extra_env: vec![(fake_gh_env, self.fake_gh_dir.display().to_string())],
        });
        Publisher::boot(self.shared.clone(), cred).await.unwrap()
    }

    fn set_fake_head(&self, sha: &str) {
        let p = self.fake_gh_dir.join("prs.json");
        let mut prs: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        prs[0]["head"]["sha"] = json!(sha);
        prs[0]["head_sha"] = json!(sha);
        std::fs::write(&p, serde_json::to_string(&prs).unwrap()).unwrap();
    }

    fn push_pr_commit(&self, file: &str, content: &str, msg: &str) -> String {
        let origin = self.root.join("origin/acme/api.git");
        std::fs::write(self.author.join(file), content).unwrap();
        git_sync(&self.author, &["add", file]);
        git_sync(&self.author, &["commit", "--quiet", "-m", msg]);
        git_sync(&origin, &["fetch", "--quiet", self.author.to_str().unwrap(), "+HEAD:refs/pull/61/head"]);
        let sha = git_sync(&self.author, &["rev-parse", "HEAD"]);
        self.set_fake_head(&sha);
        sha
    }

    fn push_base_merge(&self) -> String {
        let origin = self.root.join("origin/acme/api.git");
        git_sync(&self.author, &["checkout", "--quiet", "main"]);
        std::fs::write(self.author.join("README.md"), "# Updated main\n").unwrap();
        git_sync(&self.author, &["add", "README.md"]);
        git_sync(&self.author, &["commit", "--quiet", "-m", "docs: readme"]);
        git_sync(&origin, &["fetch", "--quiet", self.author.to_str().unwrap(), "+HEAD:refs/heads/main"]);
        git_sync(&self.author, &["checkout", "--quiet", "retries"]);
        git_sync(&self.author, &["merge", "--quiet", "--no-edit", "main"]);
        git_sync(&origin, &["fetch", "--quiet", self.author.to_str().unwrap(), "+HEAD:refs/pull/61/head"]);
        let sha = git_sync(&self.author, &["rev-parse", "HEAD"]);
        self.set_fake_head(&sha);
        sha
    }

    fn seed_pr(&self, engine: Option<&str>) -> String {
        let mut e = Pr::new("acme/api", 61);
        e.state = "queued".into();
        e.title = Some("Retry with backoff".into());
        e.url = Some("https://github.com/acme/api/pull/61".into());
        e.author = Some("dana".into());
        e.head = Some(self.head1.clone());
        e.engine = engine.map(str::to_string);
        crate::review::save(&mut self.shared.lock(), &mut e).unwrap()
    }

    /// Simulate the worker starting an attempt for `run_id` on `worker` so it is
    /// `Running` with an active binding.
    fn bind_run(&self, run_id: RunId, worker: WorkerId) -> (AttemptRef, BindingId) {
        let binding = BindingId(cs::new_id());
        let offer = OfferId(cs::new_id());
        let kind = if worker == self.w_hub { "embedded" } else { "remote" };
        let ws_key = format!("git:acme/api:blind:{}.1", run_id.hex());
        let core = self.shared.lock();
        let c = core.store.conn();
        let at = core.clock.wall();
        c.execute(
            "INSERT INTO exec_attempts (run_id, n, worker_id, phase, revision, activation, kind, offer_id, workspace_key, created_at, updated_at)
             VALUES (?1, 1, ?2, ?3, 1, 'required', ?4, ?5, ?6, ?7, ?7)",
            params![run_id.hex(), worker.hex(), cs::word(&AttemptPhase::Running), kind, offer.hex(), ws_key, at],
        )
        .unwrap();
        c.execute("UPDATE exec_runs SET status = 'running', current_n = 1, revision = revision + 1, updated_at = ?2 WHERE run_id = ?1", params![run_id.hex(), at]).unwrap();
        c.execute(
            "INSERT INTO exec_bindings (binding_id, run_id, n, generation, worker_id, runtime, instance, block, label, activation, correlation, state, created_at, updated_at)
             VALUES (?1, ?2, 1, 1, ?3, 'rex', ?4, ?5, ?6, 'required', ?7, ?8, ?9, ?9)",
            params![
                binding.hex(),
                run_id.hex(),
                worker.hex(),
                format!("rex-{}", worker.short()),
                format!("blk-{}", run_id.short()),
                format!("pane-{}", run_id.short()),
                cs::new_id().hex(),
                cs::word(&BindingState::Live),
                at
            ],
        )
        .unwrap();
        (AttemptRef { run: run_id, n: 1 }, binding)
    }

    fn end_run(&self, run_id: RunId, outcome: Outcome, reason: Option<ReasonCode>) {
        let core = self.shared.lock();
        let c = core.store.conn();
        let at = core.clock.wall();
        c.execute(
            "UPDATE exec_attempts SET phase = 'ended', outcome = ?2, end_reason = ?3, ended_at = ?4, updated_at = ?4 WHERE run_id = ?1",
            params![run_id.hex(), cs::word(&outcome), reason.map(|r| cs::word(&r)), at],
        )
        .unwrap();
        c.execute("UPDATE exec_runs SET status = 'ended', outcome = ?2, holds_role = 0, updated_at = ?3 WHERE run_id = ?1", params![run_id.hex(), cs::word(&outcome), at]).unwrap();
    }

    #[allow(clippy::too_many_arguments)]
    fn admit_draft(&self, run_id: RunId, worker: WorkerId, round: i64, version: u32, review_json: &str, report_md: &str, marker: &str) {
        let mut core = self.shared.lock();
        let at = core.clock.wall();
        let rev_d = Digest::of(review_json.as_bytes());
        let rep_d = Digest::of(report_md.as_bytes());
        core.store.put_blob(rev_d.hex(), review_json.as_bytes(), &at).unwrap();
        core.store.put_blob(rep_d.hex(), report_md.as_bytes(), &at).unwrap();
        let files = vec![
            FileRef { path: format!(".tmp/rounds/{round}/review.json"), digest: rev_d, bytes: review_json.len() as u64 },
            FileRef { path: format!(".tmp/rounds/{round}/report.md"), digest: rep_d, bytes: report_md.len() as u64 },
        ];
        let (disp, _) = core.store.write(|tx| results::admit(tx, worker, AttemptRef { run: run_id, n: 1 }, "draft", version, marker, &files, None, &at)).unwrap();
        assert_eq!(disp, Disposition::Admitted);
    }

    fn admit_verified(&self, run_id: RunId, worker: WorkerId, round: i64, version: u32, verified_json: &str) {
        let mut core = self.shared.lock();
        let at = core.clock.wall();
        let dig = Digest::of(verified_json.as_bytes());
        core.store.put_blob(dig.hex(), verified_json.as_bytes(), &at).unwrap();
        let files = vec![FileRef { path: format!(".tmp/rounds/{round}/review.verified.json"), digest: dig, bytes: verified_json.len() as u64 }];
        let (disp, _) = core.store.write(|tx| results::admit(tx, worker, AttemptRef { run: run_id, n: 1 }, "verified", version, "AWAITING_APPROVAL", &files, None, &at)).unwrap();
        assert_eq!(disp, Disposition::Admitted);
    }

    fn writes(&self) -> Vec<Value> {
        let p = self.fake_gh_dir.join("writes.jsonl");
        let Ok(raw) = std::fs::read_to_string(p) else { return Vec::new() };
        raw.lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).unwrap()).collect()
    }
}

fn sample_merge_risk() -> Value {
    json!({
        "alignment": { "verdict": "good", "gaps": [] },
        "impact": { "verdict": "small", "gaps": [] },
        "verification": { "verdict": "good", "gaps": [] },
        "rollback_cost": { "verdict": "low", "gaps": [] },
        "error_detection": { "verdict": "good", "gaps": [] }
    })
}

fn sample_verified_json(verdict: &str, with_reply: bool) -> String {
    let mut v = json!({
        "event": "APPROVE",
        "verdict": verdict,
        "implementation": "Adds exponential backoff helpers in src/app.rs.",
        "findings": [{
            "severity": "non_blocking",
            "file": "src/app.rs",
            "line": 2,
            "bullet": "backoff_1 has an empty body.",
            "body": "Consider implementing or removing the stub.",
            "found_by": ["claude", "codex"]
        }],
        "merge_risk": sample_merge_risk()
    });
    if with_reply {
        v["replies"] = json!([{ "comment_id": 9001, "body": "Good catch, tracked in follow-up." }]);
    }
    serde_json::to_string(&v).unwrap()
}

/// `effective_engine` resolves explicit legacy/v2 and defaults missing to
/// v2; a legacy PR finishes on M1's worktree + `legacy_run` path while new
/// PRs default to v2.
#[tokio::test]
async fn engine_selection_and_legacy_pr_finishes_on_m1_path() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let mut p = Pr::new("acme/api", 1);
    assert_eq!(cs::effective_engine(p.engine.as_deref()), "v2");
    p.engine = Some("legacy".into());
    assert!(!p.is_v2());
    p.engine = Some("v2".into());
    assert!(p.is_v2());

    // Legacy PR finishes on M1's worktree + `post::legacy_run` path against fake-gh,
    // creating zero `exec_effects` rows.
    let h = ReviewHarness::new("legacy", json!({}));
    let wt = h.root.join("legacy-wt");
    std::fs::create_dir_all(wt.join(".tmp/rounds/1")).unwrap();
    std::fs::write(wt.join(".tmp/rounds/1/review.verified.json"), sample_verified_json("Legacy review OK.", false)).unwrap();

    let mut legacy = Pr::new("acme/api", 61);
    legacy.state = "reviewing".into();
    legacy.phase = Some("awaiting".into());
    legacy.round = 1;
    legacy.round_head = Some(h.head1.clone());
    legacy.head = Some(h.head1.clone());
    legacy.worktree = Some(wt.display().to_string());
    legacy.engine = Some("legacy".into());
    crate::review::save(&mut h.shared.lock(), &mut legacy).unwrap();

    let prev = rounds::post(&h.shared, "acme/api#61", true, Asker::Owner, None).await.unwrap();
    assert_eq!(prev["dry_run"], true);
    let posted = rounds::post(&h.shared, "acme/api#61", false, Asker::Owner, prev["digest"].as_str()).await.unwrap();
    assert_eq!(posted["state"], "APPROVED");

    let effects_count: i64 = h.shared.lock().store.conn().query_row("SELECT COUNT(*) FROM exec_effects", [], |r| r.get(0)).unwrap();
    assert_eq!(effects_count, 0, "legacy PR must stay on M1's path with zero exec_effects");
    let writes = h.writes();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0]["kind"], "review");
}

/// `m4/review-runs.json`: per-repo `placement` (`auto`, `pool:`, `pin:`)
/// and `requires` are validated and wired into dispatched runs; fixture specs
/// match canonical digests and v2 Review's `RoleSpec`, `WorkspaceSpec`, `InputRef`,
/// `ResultSpec`, features, and `Launch.unset`.
#[tokio::test]
async fn config_placement_and_requires_and_fixture_parity() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;

    // 1. Validate `tests/fixtures/execution/v1/m4/review-runs.json`.
    let fx_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/execution/v1/m4/review-runs.json");
    let fx: Value = serde_json::from_str(&std::fs::read_to_string(&fx_path).unwrap()).unwrap();
    for entry in fx["runs"].as_array().unwrap() {
        let spec: RunSpec = serde_json::from_value(entry["request"]["spec"].clone()).unwrap();
        let canon = canonical(&spec);
        let digest = spec_digest(&spec);
        assert_eq!(canon, entry["canonical"].as_str().unwrap(), "canonical mismatch for {}", entry["name"]);
        assert_eq!(digest.as_str(), entry["digest"].as_str().unwrap(), "digest mismatch for {}", entry["name"]);
        for (inp, land) in entry["policy"]["inputs"].as_array().unwrap().iter().zip(entry["lands_at"].as_array().unwrap()) {
            let expected = format!(".tmp/inputs/{}/{}", inp["purpose"].as_str().unwrap(), inp["name"].as_str().unwrap());
            assert_eq!(expected, land.as_str().unwrap());
        }
    }

    // 2. Validate config parsing of `placement` and `requires`, plus rejection of invalid placement.
    let bad = config::from_value(config::path(), json!({ "repos": { "acme/api": { "checkout": "/tmp", "placement": "bogus:1" } } }));
    assert!(bad.is_err(), "invalid placement must be refused");

    let h = ReviewHarness::new(
        "place",
        json!({
            "repo_extra": {
                "placement": "pin:mini",
                "requires": ["rust"]
            }
        }),
    );
    h.seed_pr(Some("v2"));
    prep(&h.shared, "acme/api#61").await.unwrap();
    start(&h.shared, "acme/api#61").await.unwrap();

    let pr = crate::review::get(&h.shared.lock(), "acme/api#61").unwrap().unwrap();
    assert_eq!(pr.state, "reviewing");
    assert_eq!(pr.worktree, None, "v2 creates no hub-local worktree");
    assert_eq!(pr.round_reviewers, vec!["claude", "codex"]);

    let core = h.shared.lock();
    let c = core.store.conn();
    for name in ["claude", "codex"] {
        let r = pr.reviewers.get(name).unwrap();
        let run_id = RunId::parse(r.run.as_deref().unwrap()).unwrap();
        let row = cs::run(c, run_id).unwrap().unwrap();
        let spec = row.spec().unwrap();
        assert_eq!(spec.role.kind, RoleKind::Reviewer);
        assert_eq!(spec.role.instance.as_deref(), Some(format!("review:acme/api#61/r1/{name}").as_str()));
        assert_eq!(spec.role.round, Some(1));
        assert_eq!(
            spec.workspace,
            WorkspaceSpec::Git {
                repo: "acme/api".into(),
                base: Some(GitOid::parse(&h.base_sha).unwrap()),
                head: GitOid::parse(&h.head1).unwrap(),
                mode: IsolationMode::Blind,
                lineage: None,
            }
        );
        assert_eq!(spec.placement, Placement::Pin { worker: h.w_remote, requires: ["rust".into()].into_iter().collect() });

        let pol = row.policy();
        let inputs = results::policy_inputs(&pol);
        assert!(inputs.iter().any(|i| i.purpose == "brief" && i.name == "ground-rules.md"));
        assert!(inputs.iter().any(|i| i.purpose == "brief" && i.name == format!("{name}.md")));
        assert!(inputs.iter().any(|i| i.purpose == "context" && i.name == "pr.json"));
        let rspecs = results::policy_results(&pol);
        assert_eq!(rspecs.len(), 1);
        assert_eq!(rspecs[0].name, "draft");
        assert!(rspecs[0].required);
        assert_eq!(rspecs[0].marker.prefix, "READY_TO_POST");
        let feats: Vec<String> = serde_json::from_value(pol.rest["features"].clone()).unwrap();
        for f in REVIEW_FEATURES {
            assert!(feats.iter().any(|x| x == f), "missing feature {f} in {feats:?}");
        }
        let launch = pol.launch.as_ref().expect("launch policy");
        for var in LAUNCH_UNSET {
            assert!(launch.unset.iter().any(|u| u == var), "missing Launch.unset {var}");
        }
    }
}

/// Per-repo `reviewers` and `checker` override the global config during v2
/// reviewer and checker dispatch (agent app, argv, effort, and Codex MCP wall).
#[tokio::test]
async fn per_repo_reviewers_and_checker_override_global_in_v2_dispatch() {
    let _g = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new(
        "repo-agents",
        json!({
            "reviewers": ["codex"],
            "checker": "claude",
            "repo_extra": {
                "reviewers": [
                    { "agent": "claude", "extra_args": ["--model", "opus"], "effort": "high" },
                    { "agent": "agy", "effort": "medium" }
                ],
                "checker": { "agent": "codex", "extra_args": ["--model", "gpt-5.6"], "effort": "xhigh" }
            }
        }),
    );
    h.seed_pr(Some("v2"));
    prep(&h.shared, "acme/api#61").await.unwrap();
    start(&h.shared, "acme/api#61").await.unwrap();

    let pr = crate::review::get(&h.shared.lock(), "acme/api#61").unwrap().unwrap();
    assert_eq!(pr.round_reviewers, vec!["claude", "agy"], "repo reviewers override global codex");
    assert!(!pr.reviewers.contains_key("codex"));

    // Verify both dispatched reviewer runs match per-repo agents, effort, and extra_args.
    let claude_run = RunId::parse(pr.reviewers["claude"].run.as_deref().unwrap()).unwrap();
    let agy_run = RunId::parse(pr.reviewers["agy"].run.as_deref().unwrap()).unwrap();
    {
        let core = h.shared.lock();
        let c = core.store.conn();
        let claude_row = cs::run(c, claude_run).unwrap().unwrap();
        assert_eq!(claude_row.spec().unwrap().agent.app, AgentApp::ClaudeCode);
        assert_eq!(claude_row.spec().unwrap().agent.effort.as_deref(), Some("high"));
        let claude_argv = claude_row.policy().launch.as_ref().unwrap().argv.clone();
        assert!(claude_argv.windows(2).any(|w| w == ["--model", "opus"]), "claude argv: {claude_argv:?}");

        let agy_row = cs::run(c, agy_run).unwrap().unwrap();
        assert_eq!(agy_row.spec().unwrap().agent.app, AgentApp::Agy);
        assert_eq!(agy_row.spec().unwrap().agent.effort.as_deref(), Some("medium"));
    }

    // Admit one draft and start checker; verify per-repo Codex checker overrides global Claude checker.
    h.bind_run(claude_run, h.w_hub);
    let draft = json!({
        "verdict": "APPROVE",
        "summary": "Looks clean",
        "findings": []
    })
    .to_string();
    h.admit_draft(claude_run, h.w_hub, 1, 1, &draft, "# Report\nClean.", "READY_TO_POST");
    let cfg = crate::review::config(&h.shared).unwrap();
    let pr_now = crate::review::get(&h.shared.lock(), "acme/api#61").unwrap().unwrap();
    let _ = step_reviewing(&h.shared, &cfg, pr_now).await.unwrap();
    check_now(&h.shared, "acme/api#61").await.unwrap();

    let pr_chk = crate::review::get(&h.shared.lock(), "acme/api#61").unwrap().unwrap();
    assert_eq!(pr_chk.checker_agent.as_deref(), Some("codex"));
    assert_eq!(pr_chk.checker_effort.as_deref(), Some("xhigh"));
    let chk_run = RunId::parse(pr_chk.checker_run.as_deref().unwrap()).unwrap();
    let core = h.shared.lock();
    let chk_row = cs::run(core.store.conn(), chk_run).unwrap().unwrap();
    assert_eq!(chk_row.spec().unwrap().agent.app, AgentApp::Codex);
    assert_eq!(chk_row.spec().unwrap().agent.effort.as_deref(), Some("xhigh"));
    let chk_launch = chk_row.policy().launch.as_ref().unwrap().clone();
    assert!(chk_launch.disable_codex_mcp, "codex checker must disable MCP");
    assert!(chk_launch.argv.windows(2).any(|w| w == ["--model", "gpt-5.6"]), "checker argv: {:?}", chk_launch.argv);
}

/// T14 end-to-end on stand-ins: two blind reviewers across two workers ->
/// mid-round push (`Command::Refresh` + `Refreshed` + `Deliver` delta for live
/// reviewer; superseded fresh run for ended reviewer) -> admitted drafts ->
/// `dispatch::finish` -> fresh isolated checker with `.tmp/inputs/draft/` ->
/// `verified` admitted -> `preview` proposes `review_post` + `comment_reply`
/// -> draft change invalidates v1 and re-preview proposes v2 -> stale `seen`
/// and pane authorization refused -> owner `post` authorizes -> `publisher`
/// posts against `scripts/fake-gh` -> `review::on_effect` marks round posted
/// and attaches artifacts, with zero writes outside publisher.
#[tokio::test]
async fn t14_full_v2_review_round_end_to_end_through_dispatcher_and_publisher() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("t14", json!({}));
    let pub_runner = h.publisher().await;
    let docket = h.seed_pr(Some("v2"));
    let key = "acme/api#61";

    // 1. Prep and start blind reviewers.
    prep(&h.shared, key).await.unwrap();
    start(&h.shared, key).await.unwrap();
    assert!(h.writes().is_empty(), "zero GitHub writes during prep/start");

    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    let claude_r1 = RunId::parse(pr.reviewers["claude"].run.as_deref().unwrap()).unwrap();
    let codex_r1 = RunId::parse(pr.reviewers["codex"].run.as_deref().unwrap()).unwrap();

    // Place claude on embedded hub worker and codex on remote worker.
    let (claude_att, claude_binding) = h.bind_run(claude_r1, h.w_hub);
    let (_codex_att, _codex_binding) = h.bind_run(codex_r1, h.w_remote);

    // Codex finishes early on h1 before the mid-round push (so it must be superseded).
    h.admit_draft(codex_r1, h.w_remote, 1, 1, r#"{"event":"COMMENT","findings":[]}"#, "# Codex v1\n", "READY_TO_POST");
    h.end_run(codex_r1, Outcome::Completed, None);

    // 2. Author pushes a large change (> 10 lines) mid-round -> goes to reviewers.
    let mut big = String::from("pub fn retry() {}\n");
    for i in 1..=40 {
        big.push_str(&format!("pub fn backoff_v2_{i}() {{}}\n"));
    }
    let head2 = h.push_pr_commit("src/app.rs", &big, "feat: bigger backoff");
    let h2_short: String = head2.chars().take(7).collect();

    let action = follow_head(&h.shared, key).await.unwrap();
    assert_eq!(action, "delta", "large push must go to reviewers");

    // Verify Command::Refresh was queued to claude's worker with refs/wh/round-head.
    {
        let core = h.shared.lock();
        let body: String = core
            .store
            .conn()
            .query_row("SELECT body FROM exec_outbox WHERE run_id = ?1 AND body LIKE '%\"type\":\"refresh\"%'", [claude_r1.hex()], |r| r.get(0))
            .expect("Refresh command queued for live reviewer claude");
        let wire_cmd: crate::execution::wire::WireCommand = serde_json::from_str(&body).unwrap();
        let crate::execution::wire::Command::Refresh(ref_cmd) = wire_cmd.body else {
            panic!("expected Command::Refresh, got {:?}", wire_cmd.body);
        };
        assert_eq!(ref_cmd.git_ref, "refs/wh/round-head");
        assert_eq!(ref_cmd.head.as_str(), head2);
    }

    // Verify ended reviewer codex was superseded with a fresh run at head2.
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    let codex_r2 = RunId::parse(pr.reviewers["codex"].run.as_deref().unwrap()).unwrap();
    assert_ne!(codex_r2, codex_r1, "ended reviewer must be replaced by a fresh run at head2");
    {
        let core = h.shared.lock();
        let spec = cs::run(core.store.conn(), codex_r2).unwrap().unwrap().spec().unwrap();
        assert_eq!(
            spec.workspace,
            WorkspaceSpec::Git {
                repo: "acme/api".into(),
                base: Some(GitOid::parse(&h.base_sha).unwrap()),
                head: GitOid::parse(&head2).unwrap(),
                mode: IsolationMode::Blind,
                lineage: None
            }
        );
    }
    h.bind_run(codex_r2, h.w_remote);

    // 3. Worker answers EventBody::Refreshed { head: head2 } for claude -> send_deltas queues Deliver.
    let _ = claude_att;
    {
        let core = h.shared.lock();
        let at = core.clock.wall();
        let ev = EventBody::Refreshed { head: GitOid::parse(&head2).unwrap() };
        let bytes = serde_json::to_string(&ev).unwrap();
        core.store
            .conn()
            .execute(
                "INSERT INTO exec_events (principal, stream, seq, event_id, digest, bytes, disposition, received_at)
                 VALUES (?1, ?2, 1, ?3, ?4, ?5, 'admitted', ?6)",
                params![cs::worker_principal(h.w_hub), format!("attempt:{}.1", claude_r1.hex()), cs::new_id().hex(), Digest::of(bytes.as_bytes()).as_str(), bytes, at],
            )
            .unwrap();
    }
    send_deltas(&h.shared, key).await.unwrap();
    {
        let core = h.shared.lock();
        let (kind, state): (String, String) = core
            .store
            .conn()
            .query_row("SELECT kind, state FROM exec_deliveries WHERE binding_id = ?1", [claude_binding.hex()], |r| Ok((r.get(0)?, r.get(1)?)))
            .expect("delta Deliver queued after Refreshed");
        assert_eq!(kind, cs::word(&DeliveryKind::Message));
        assert_eq!(state, "queued");
    }

    // 4. Stale draft from claude (without head2 marker) is ignored; v2 drafts at head2 advance to checker.
    h.admit_draft(claude_r1, h.w_hub, 1, 1, r#"{"event":"COMMENT","findings":[]}"#, "# Stale\n", "READY_TO_POST");
    {
        let mut pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
        let p = progress(&h.shared, &mut pr).unwrap();
        assert_eq!(p.done, 0, "stale READY_TO_POST without awaited head must not count");
    }
    h.admit_draft(
        claude_r1,
        h.w_hub,
        1,
        2,
        r#"{"event":"COMMENT","findings":[{"severity":"non_blocking","bullet":"stub"}]}"#,
        "# Claude report\n",
        &format!("READY_TO_POST {h2_short}"),
    );
    h.admit_draft(
        codex_r2,
        h.w_remote,
        1,
        1,
        r#"{"event":"COMMENT","findings":[{"severity":"non_blocking","bullet":"stub"}]}"#,
        "# Codex report\n",
        &format!("READY_TO_POST {h2_short}"),
    );

    let cfg = crate::review::config(&h.shared).unwrap();
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    let att = step_reviewing(&h.shared, &cfg, pr).await.unwrap();
    assert!(att.is_none());

    // Reviewers finished via dispatch::finish: both have finish_requested_at set,
    // and remote codex receives Command::Finish in exec_outbox; checker run started.
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    assert_eq!(pr.phase(), "checking");
    let checker_run = RunId::parse(pr.checker_run.as_deref().unwrap()).unwrap();
    {
        let core = h.shared.lock();
        let c = core.store.conn();
        for rid in [claude_r1, codex_r2] {
            let fin_at: Option<String> = c.query_row("SELECT finish_requested_at FROM exec_runs WHERE run_id = ?1", [rid.hex()], |r| r.get(0)).unwrap();
            assert!(fin_at.is_some(), "reviewer {rid} must have finish_requested_at set by dispatch::finish");
        }
        let has_finish: bool =
            c.query_row("SELECT EXISTS (SELECT 1 FROM exec_outbox WHERE run_id = ?1 AND body LIKE '%\"type\":\"finish\"%')", [codex_r2.hex()], |r| r.get(0)).unwrap();
        assert!(has_finish, "remote reviewer {codex_r2} must receive Command::Finish via dispatch::finish");
        let chk = cs::run(c, checker_run).unwrap().unwrap();
        let spec = chk.spec().unwrap();
        assert_eq!(spec.role.kind, RoleKind::Checker);
        assert_eq!(
            spec.workspace,
            WorkspaceSpec::Git {
                repo: "acme/api".into(),
                base: Some(GitOid::parse(&h.base_sha).unwrap()),
                head: GitOid::parse(&head2).unwrap(),
                mode: IsolationMode::Isolated,
                lineage: None
            }
        );
        let inputs = results::policy_inputs(&chk.policy());
        assert!(inputs.iter().any(|i| i.purpose == "draft" && i.name == "claude-review.json"));
        assert!(inputs.iter().any(|i| i.purpose == "draft" && i.name == "claude-report.md"));
        assert!(inputs.iter().any(|i| i.purpose == "draft" && i.name == "codex-review.json"));
        assert!(inputs.iter().any(|i| i.purpose == "draft" && i.name == "codex-report.md"));
    }

    // 5. Checker admits `verified` result -> step_reviewing finishes checker and enters `awaiting`.
    h.bind_run(checker_run, h.w_hub);
    h.admit_verified(checker_run, h.w_hub, 1, 1, &sample_verified_json("Draft v1 verdict.", true));
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    let att = step_reviewing(&h.shared, &cfg, pr).await.unwrap();
    assert_eq!(att.as_ref().map(|a| a.kind.as_str()), Some("ready"));
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    assert_eq!(pr.phase(), "awaiting");
    assert!(h.writes().is_empty(), "still zero GitHub writes before preview/post");

    // 6. Preview proposes review_post (v1) + comment_reply child (parent = review_post).
    let prev1 = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let eff1 = EffectId::parse(prev1["effect"].as_str().unwrap()).unwrap();
    let digest1 = prev1["digest"].as_str().unwrap().to_string();
    assert_eq!(prev1["replies"].as_array().unwrap().len(), 1);
    let reply1 = EffectId::parse(prev1["replies"][0].as_str().unwrap()).unwrap();
    {
        let core = h.shared.lock();
        let rrow = effects::get(core.store.conn(), eff1).unwrap().unwrap();
        assert_eq!(rrow.state, EffectState::Proposed);
        assert!(rrow.op_key.ends_with(":v1"), "op_key={}", rrow.op_key);
        let crow = effects::get(core.store.conn(), reply1).unwrap().unwrap();
        assert_eq!(crow.parent, Some(eff1));
        assert_eq!(crow.state, EffectState::Proposed);
    }

    // 7. Verified draft changes -> posting without re-preview refused & invalidates v1 (`DraftChanged`).
    h.admit_verified(checker_run, h.w_hub, 1, 2, &sample_verified_json("Draft v2 updated verdict.", true));
    let err = format!("{:#}", rounds::post(&h.shared, key, false, Asker::Owner, Some(&digest1)).await.unwrap_err());
    assert!(err.contains("changed since you previewed it"), "{err}");
    {
        let core = h.shared.lock();
        let rrow = effects::get(core.store.conn(), eff1).unwrap().unwrap();
        assert_eq!(rrow.state, EffectState::Invalidated);
        assert_eq!(rrow.reason, Some(ReasonCode::DraftChanged));
    }

    // Re-preview proposes v2.
    let prev2 = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let eff2 = EffectId::parse(prev2["effect"].as_str().unwrap()).unwrap();
    let digest2 = prev2["digest"].as_str().unwrap().to_string();
    assert_ne!(eff2, eff1);
    assert_ne!(digest2, digest1);

    // 8. Refusals: agent/checker pane cannot authorize (E2); stale `seen` refused.
    let err = format!("{:#}", rounds::post(&h.shared, key, false, Asker::Checker, Some(&digest2)).await.unwrap_err());
    assert!(err.contains("only you can authorize"), "{err}");
    let err = format!("{:#}", rounds::post(&h.shared, key, false, Asker::Agent("blk-1".into()), Some(&digest2)).await.unwrap_err());
    assert!(err.contains("only you can authorize"), "{err}");
    let err = format!("{:#}", rounds::post(&h.shared, key, false, Asker::Owner, Some(&digest1)).await.unwrap_err());
    assert!(err.contains("digest") || err.contains("changed"), "{err}");
    assert!(h.writes().is_empty(), "zero writes after refused authorizations");

    // 9. Owner authorizes with matching `seen` -> publisher sends review_post then comment_reply.
    let auth_out = rounds::post(&h.shared, key, false, Asker::Owner, Some(&digest2)).await.unwrap();
    assert_eq!(auth_out["state"], "authorized");
    assert_eq!(auth_out["effect"], eff2.hex());

    // Verify `approval` entry written on the docket.
    {
        let core = h.shared.lock();
        let has_approval = core.store.entries(&docket).unwrap().iter().any(|s| s.entry().unwrap().kind == "approval");
        assert!(has_approval, "owner approval entry must be recorded on the docket");
    }

    // Drive publisher ticks until both parent review_post and child comment_reply settle.
    for _ in 0..4 {
        pub_runner.tick().await.unwrap();
    }

    // Verify exact writes in fake-gh's `writes.jsonl` (1 review + 1 reply, zero duplicates).
    let writes = h.writes();
    assert_eq!(writes.len(), 2, "expected 1 review + 1 reply, got {writes:?}");
    assert_eq!(writes[0]["kind"], "review");
    assert!(writes[0]["body"].as_str().unwrap().contains(&format!("<!-- pr-review round=1 head={head2} v=2 -->")));
    assert_eq!(writes[1]["kind"], "reply");
    assert!(writes[1]["body"].as_str().unwrap().contains("<!-- wh-effect "));

    // Verify review::on_effect marked the PR posted, linked the review, and attached artifacts.
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    assert_eq!(pr.state, "posted");
    assert_eq!(pr.reviewed_head.as_deref(), Some(head2.as_str()));
    assert_eq!(pr.history.len(), 1);
    {
        let mut core = h.shared.lock();
        let entries = core.store.entries(&docket).unwrap();
        assert!(entries.iter().any(|s| s.entry().unwrap().kind == "link" && s.entry().unwrap().data["kind"] == "github-review"));
        let arts = crate::artifacts::list(&core, &docket).unwrap();
        assert!(arts.iter().any(|a| a["name"] == "round-1-posted.md"), "missing posted artifact: {arts:?}");
        assert!(arts.iter().any(|a| a["name"] == "review.verified.json"), "missing verified artifact: {arts:?}");
        assert!(arts.iter().any(|a| a["name"] == "claude-review.json"), "missing claude draft artifact: {arts:?}");
        assert!(core.verify(&docket).unwrap().ok, "docket hash chain must verify");
    }
}

/// Checker-only refresh on base merge (`repointed`) and small push
/// (`to-checker`) cancels the live checker, preserves `prior_check_blob`,
/// invalidates open effects (`HeadMoved`), and starts a fresh checker via
/// `supersede` without re-running reviewers.
#[tokio::test]
async fn checker_only_refresh_repoint_and_small_push() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("chkonly", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    prep(&h.shared, key).await.unwrap();
    start(&h.shared, key).await.unwrap();

    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    let claude_r1 = RunId::parse(pr.reviewers["claude"].run.as_deref().unwrap()).unwrap();
    let codex_r1 = RunId::parse(pr.reviewers["codex"].run.as_deref().unwrap()).unwrap();
    h.bind_run(claude_r1, h.w_hub);
    h.bind_run(codex_r1, h.w_remote);
    h.admit_draft(claude_r1, h.w_hub, 1, 1, r#"{"event":"COMMENT","findings":[]}"#, "# Claude\n", "READY_TO_POST");
    h.admit_draft(codex_r1, h.w_remote, 1, 1, r#"{"event":"COMMENT","findings":[]}"#, "# Codex\n", "READY_TO_POST");

    let cfg = crate::review::config(&h.shared).unwrap();
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    step_reviewing(&h.shared, &cfg, pr).await.unwrap();

    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    let chk1 = RunId::parse(pr.checker_run.as_deref().unwrap()).unwrap();
    h.bind_run(chk1, h.w_hub);
    h.admit_verified(chk1, h.w_hub, 1, 1, &sample_verified_json("Checked at h1.", false));
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    step_reviewing(&h.shared, &cfg, pr).await.unwrap();

    // Preview to create a Proposed effect at h1.
    let prev = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let eff1 = EffectId::parse(prev["effect"].as_str().unwrap()).unwrap();

    // 1. Base merge (`repointed`): same PR diff against new main.
    let head_repoint = h.push_base_merge();
    let res = follow_head(&h.shared, key).await.unwrap();
    assert_eq!(res, "repointed");
    {
        let core = h.shared.lock();
        let eff = effects::get(core.store.conn(), eff1).unwrap().unwrap();
        assert_eq!(eff.state, EffectState::Invalidated);
        assert_eq!(eff.reason, Some(ReasonCode::HeadMoved));
    }

    // Next step starts a fresh checker with `prior_check_blob` without restarting reviewers.
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    assert!(pr.prior_check_blob.is_some());
    step_reviewing(&h.shared, &cfg, pr).await.unwrap();
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    assert_eq!(pr.phase(), "checking");
    let chk2 = RunId::parse(pr.checker_run.as_deref().unwrap()).unwrap();
    assert_ne!(chk2, chk1);
    assert_eq!(pr.reviewers["claude"].run.as_deref(), Some(claude_r1.hex().as_str()), "reviewers must not be restarted");
    assert_eq!(pr.reviewers["codex"].run.as_deref(), Some(codex_r1.hex().as_str()));
    {
        let core = h.shared.lock();
        let row = cs::run(core.store.conn(), chk2).unwrap().unwrap();
        let inputs = results::policy_inputs(&row.policy());
        assert!(inputs.iter().any(|i| i.purpose == "draft" && i.name.starts_with("review.verified-")), "prior check must be passed as draft input");
        assert_eq!(row.spec().unwrap().workspace.head_oid(), Some(GitOid::parse(&head_repoint).unwrap()));
    }

    // 2. Small push (< 10 lines -> `to-checker`): checker supersedes chk2 without restarting reviewers.
    h.bind_run(chk2, h.w_hub);
    let mut small = std::fs::read_to_string(h.author.join("src/app.rs")).unwrap();
    small.push_str("// tiny tweak\n");
    let head_small = h.push_pr_commit("src/app.rs", &small, "chore: tiny comment");
    let res = follow_head(&h.shared, key).await.unwrap();
    assert_eq!(res, "to-checker");

    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    assert!(pr.checker_follows);
    step_reviewing(&h.shared, &cfg, pr).await.unwrap();
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    assert_eq!(pr.phase(), "checking");
    let chk3 = RunId::parse(pr.checker_run.as_deref().unwrap()).unwrap();
    assert_ne!(chk3, chk2);
    assert_eq!(pr.reviewers["claude"].run.as_deref(), Some(claude_r1.hex().as_str()), "reviewers still not restarted");
    {
        let core = h.shared.lock();
        let row = cs::run(core.store.conn(), chk3).unwrap().unwrap();
        let inputs = results::policy_inputs(&row.policy());
        assert!(inputs.iter().any(|i| i.purpose == "context" && i.name.starts_with("push-") && i.name.ends_with(".diff")), "push diff must be handed to checker");
        assert_eq!(row.spec().unwrap().workspace.head_oid(), Some(GitOid::parse(&head_small).unwrap()));
    }
}

/// Partial drafts — one reviewer ends `result_missing`, Review raises
/// attention naming retry / check-now; `retry_reviewer` replaces only that
/// reviewer; `check_now` starts the checker immediately with the admitted draft.
#[tokio::test]
async fn partial_drafts_attention_retry_and_check_now() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("partial", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    prep(&h.shared, key).await.unwrap();
    start(&h.shared, key).await.unwrap();

    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    let claude_r1 = RunId::parse(pr.reviewers["claude"].run.as_deref().unwrap()).unwrap();
    let codex_r1 = RunId::parse(pr.reviewers["codex"].run.as_deref().unwrap()).unwrap();
    h.bind_run(claude_r1, h.w_hub);
    h.bind_run(codex_r1, h.w_remote);

    h.admit_draft(claude_r1, h.w_hub, 1, 1, r#"{"event":"COMMENT","findings":[]}"#, "# Claude only\n", "READY_TO_POST");
    h.end_run(codex_r1, Outcome::Exited, Some(ReasonCode::ResultMissing));

    let cfg = crate::review::config(&h.shared).unwrap();
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    let att = step_reviewing(&h.shared, &cfg, pr).await.unwrap().expect("attention for missing draft");
    assert_eq!(att.kind, "pane-closed");
    assert!(att.text.contains("codex") && att.text.contains("retry"), "{}", att.text);

    // Retry only codex -> claude's run stays untouched.
    let codex_r2 = retry_reviewer(&h.shared, key, "codex").await.unwrap();
    assert_ne!(codex_r2, codex_r1);
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    assert_eq!(pr.reviewers["claude"].run.as_deref(), Some(claude_r1.hex().as_str()));
    assert_eq!(pr.reviewers["codex"].run.as_deref(), Some(codex_r2.hex().as_str()));

    // Suppose codex fails again; owner triggers `check_now` -> checker starts with claude's draft alone.
    h.bind_run(codex_r2, h.w_remote);
    h.end_run(codex_r2, Outcome::Exited, Some(ReasonCode::ResultMissing));
    check_now(&h.shared, key).await.unwrap();

    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    assert_eq!(pr.phase(), "checking");
    let chk = RunId::parse(pr.checker_run.as_deref().unwrap()).unwrap();
    let inputs = results::policy_inputs(&cs::run(h.shared.lock().store.conn(), chk).unwrap().unwrap().policy());
    assert!(inputs.iter().any(|i| i.purpose == "draft" && i.name == "claude-review.json"));
    assert!(!inputs.iter().any(|i| i.purpose == "draft" && i.name == "codex-review.json"));
}

/// `auto` authorizes with `BasisKind::Policy`; `rule` waits when the rule
/// declines and authorizes with `BasisKind::Rule` when the rule matches.
#[tokio::test]
async fn auto_and_rule_policies_authorize_with_policy_and_rule_basis() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;

    // 1. `post = auto` -> BasisKind::Policy.
    let h = ReviewHarness::new("auto", json!({ "post": "auto" }));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    prep(&h.shared, key).await.unwrap();
    start(&h.shared, key).await.unwrap();
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    for name in ["claude", "codex"] {
        let rid = RunId::parse(pr.reviewers[name].run.as_deref().unwrap()).unwrap();
        h.bind_run(rid, h.w_hub);
        h.admit_draft(rid, h.w_hub, 1, 1, r#"{"event":"APPROVE","findings":[]}"#, "# ok\n", "READY_TO_POST");
    }
    let cfg = crate::review::config(&h.shared).unwrap();
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    step_reviewing(&h.shared, &cfg, pr).await.unwrap();
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    let chk = RunId::parse(pr.checker_run.as_deref().unwrap()).unwrap();
    h.bind_run(chk, h.w_hub);
    let approve = serde_json::to_string(&json!({ "event": "APPROVE", "verdict": "Looks good.", "findings": [], "merge_risk": sample_merge_risk() })).unwrap();
    h.admit_verified(chk, h.w_hub, 1, 1, &approve);

    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    let att = step_reviewing(&h.shared, &cfg, pr).await.unwrap();
    assert!(att.is_none(), "auto policy authorizes immediately without waiting attention");
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    let eff_id = EffectId::parse(pr.review_effect.as_deref().unwrap()).unwrap();
    {
        let core = h.shared.lock();
        let row = effects::get(core.store.conn(), eff_id).unwrap().unwrap();
        assert_eq!(row.state, EffectState::Authorized);
        assert_eq!(row.basis.as_ref().map(|b| b.kind), Some(BasisKind::Policy));
    }

    // 2. `post = { auto = { verdict = "approve", max_lines = 100 } }` -> waits on REQUEST_CHANGES, authorizes BasisKind::Rule on APPROVE.
    let h2 = ReviewHarness::new("rule", json!({ "post": { "auto": { "verdict": "approve", "max_lines": 100 } } }));
    h2.seed_pr(Some("v2"));
    prep(&h2.shared, key).await.unwrap();
    start(&h2.shared, key).await.unwrap();
    let pr = crate::review::get(&h2.shared.lock(), key).unwrap().unwrap();
    for name in ["claude", "codex"] {
        let rid = RunId::parse(pr.reviewers[name].run.as_deref().unwrap()).unwrap();
        h2.bind_run(rid, h2.w_hub);
        h2.admit_draft(rid, h2.w_hub, 1, 1, r#"{"event":"REQUEST_CHANGES","findings":[{"severity":"blocking","bullet":"bug"}]}"#, "# bug\n", "READY_TO_POST");
    }
    let cfg2 = crate::review::config(&h2.shared).unwrap();
    let pr = crate::review::get(&h2.shared.lock(), key).unwrap().unwrap();
    step_reviewing(&h2.shared, &cfg2, pr).await.unwrap();
    let pr = crate::review::get(&h2.shared.lock(), key).unwrap().unwrap();
    let chk2 = RunId::parse(pr.checker_run.as_deref().unwrap()).unwrap();
    h2.bind_run(chk2, h2.w_hub);
    let rc = serde_json::to_string(
        &json!({ "event": "REQUEST_CHANGES", "verdict": "Fix bug.", "findings": [{ "severity": "blocking", "bullet": "bug" }], "merge_risk": sample_merge_risk() }),
    )
    .unwrap();
    h2.admit_verified(chk2, h2.w_hub, 1, 1, &rc);

    let pr = crate::review::get(&h2.shared.lock(), key).unwrap().unwrap();
    let att = step_reviewing(&h2.shared, &cfg2, pr).await.unwrap().expect("rule declines REQUEST_CHANGES");
    assert_eq!(att.kind, "ready");
    assert!(att.text.contains("auto needs an approval"), "{}", att.text);

    // Update verified draft to APPROVE -> rule authorizes with BasisKind::Rule.
    h2.admit_verified(chk2, h2.w_hub, 1, 2, &approve);
    let dec = auto_or_rule(&h2.shared, key).await.unwrap();
    assert_eq!(dec, Decided::Posted);
    let pr = crate::review::get(&h2.shared.lock(), key).unwrap().unwrap();
    let eff_rule = EffectId::parse(pr.review_effect.as_deref().unwrap()).unwrap();
    {
        let core = h2.shared.lock();
        let row = effects::get(core.store.conn(), eff_rule).unwrap().unwrap();
        assert_eq!(row.state, EffectState::Authorized);
        assert_eq!(row.basis.as_ref().map(|b| b.kind), Some(BasisKind::Rule));
    }
}

/// E14: `drop-after-write` on `review_post` recovers via marker
/// lookup with zero duplicate post; a failed `comment_reply` child leaves the
/// confirmed review standing and `ReviewRetryHandler` retries ONLY the reply.
#[tokio::test]
async fn publisher_drop_after_write_recovers_without_duplicate_and_reply_retry_handler() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("fault", json!({}));
    let pub_runner = h.publisher().await;
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    prep(&h.shared, key).await.unwrap();
    start(&h.shared, key).await.unwrap();

    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    for name in ["claude", "codex"] {
        let rid = RunId::parse(pr.reviewers[name].run.as_deref().unwrap()).unwrap();
        h.bind_run(rid, h.w_hub);
        h.admit_draft(rid, h.w_hub, 1, 1, r#"{"event":"COMMENT","findings":[]}"#, "# ok\n", "READY_TO_POST");
    }
    let cfg = crate::review::config(&h.shared).unwrap();
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    step_reviewing(&h.shared, &cfg, pr).await.unwrap();
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    let chk = RunId::parse(pr.checker_run.as_deref().unwrap()).unwrap();
    h.bind_run(chk, h.w_hub);
    h.admit_verified(chk, h.w_hub, 1, 1, &sample_verified_json("Fault recovery test.", true));
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    step_reviewing(&h.shared, &cfg, pr).await.unwrap();

    let prev = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let review_eid = EffectId::parse(prev["effect"].as_str().unwrap()).unwrap();
    let reply_eid = EffectId::parse(prev["replies"][0].as_str().unwrap()).unwrap();
    let digest = prev["digest"].as_str().unwrap().to_string();
    rounds::post(&h.shared, key, false, Asker::Owner, Some(&digest)).await.unwrap();

    // 1. Inject `drop-after-write` (once) -> publisher writes review, sees dropped connection -> Unknown.
    std::fs::write(h.fake_gh_dir.join("drop-after-write"), "once").unwrap();
    pub_runner.tick().await.unwrap();
    {
        let core = h.shared.lock();
        let row = effects::get(core.store.conn(), review_eid).unwrap().unwrap();
        assert_eq!(row.state, EffectState::Unknown, "dropped write must enter Unknown");
    }

    // 2. Advance past the 2-minute E9 lookup window and make next write (the reply) fail with HTTP 422.
    h.clock.advance(125_000);
    std::fs::write(h.fake_gh_dir.join("refuse"), "422").unwrap();
    pub_runner.tick().await.unwrap(); // lookup confirms review_post
    pub_runner.tick().await.unwrap(); // attempts comment_reply -> 422 Failed

    {
        let core = h.shared.lock();
        let rrow = effects::get(core.store.conn(), review_eid).unwrap().unwrap();
        let crow = effects::get(core.store.conn(), reply_eid).unwrap().unwrap();
        assert_eq!(rrow.state, EffectState::Confirmed, "marker lookup must confirm review_post");
        assert_eq!(crow.state, EffectState::Failed, "refused comment_reply must be Failed");
    }
    let writes = h.writes();
    assert_eq!(writes.iter().filter(|w| w["kind"] == "review").count(), 1, "marker lookup must prevent duplicate review post");

    // Round is posted and error attention notes the failed reply without unposting.
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    assert_eq!(pr.state, "posted", "confirmed review must stand when a reply fails");
    let att = h.shared.lock().review.attention.get(key).cloned().expect("error attention for failed reply");
    assert_eq!(att.kind, "error");
    assert!(att.text.contains("reply"), "{}", att.text);

    // 3. Owner retries ONLY the failed reply via `effects::apply_owner_command("retry")` -> ReviewRetryHandler.
    let _retry_guard = effects::scoped_retry_handler("review", Arc::new(ReviewRetryHandler)).await;
    let reply_rev = effects::get(h.shared.lock().store.conn(), reply_eid).unwrap().unwrap().revision;
    let cmd = EffectCommand {
        command_id: CommandId(cs::new_id()),
        action: "retry".into(),
        expected_revision: reply_rev,
        reason: Some("retry reply".into()),
        resolve_as: None,
        receipt: None,
        block: None,
    };
    let out = effects::apply_owner_command(&h.shared, reply_eid, &cmd).unwrap();
    let reply_v2 = out.proposed.expect("ReviewRetryHandler must propose v2 reply");
    assert_ne!(reply_v2, reply_eid);
    {
        let core = h.shared.lock();
        let row = effects::get(core.store.conn(), reply_v2).unwrap().unwrap();
        assert_eq!(row.parent, Some(review_eid), "retried reply keeps confirmed review parent");
        assert!(row.op_key.ends_with(":v2"), "op_key={}", row.op_key);
        let Payload::CommentReply { body, .. } = effects::payload_of(core.store.conn(), &row.payload).unwrap() else { panic!("expected CommentReply") };
        assert!(body.ends_with(&effect_marker(&row.op_key)), "v2 reply must carry v2 effect_marker");
    }

    // Authorize v2 reply, remove fault, and publish -> confirmed.
    let v2_rev = effects::get(h.shared.lock().store.conn(), reply_v2).unwrap().unwrap().revision;
    let auth = EffectCommand {
        command_id: CommandId(cs::new_id()),
        action: "authorize".into(),
        expected_revision: v2_rev,
        reason: Some("post retried reply".into()),
        resolve_as: None,
        receipt: None,
        block: None,
    };
    effects::apply_owner_command(&h.shared, reply_v2, &auth).unwrap();
    std::fs::remove_file(h.fake_gh_dir.join("refuse")).unwrap();
    pub_runner.tick().await.unwrap();

    let crow2 = effects::get(h.shared.lock().store.conn(), reply_v2).unwrap().unwrap();
    assert_eq!(crow2.state, EffectState::Confirmed);
    let writes = h.writes();
    assert_eq!(writes.iter().filter(|w| w["kind"] == "review").count(), 1, "still exactly 1 review write");
    assert_eq!(writes.iter().filter(|w| w["kind"] == "reply").count(), 1, "exact 1 reply write succeeded");
}

/// On a linked hub (`execution.control` set), Review refuses `pickup` and
/// does not take new PRs from `watch::apply`, while still advancing in-flight PRs.
#[tokio::test]
async fn linked_hub_refuses_new_pr_intake_but_advances_in_flight() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("linked", json!({}));
    h.seed_pr(Some("v2"));

    // Mark hub as linked (`execution.control` set in settings.json).
    std::fs::write(h.root.join("wh-config/settings.json"), r#"{"execution":{"control":"https://studio.example.ts.net"}}"#).unwrap();

    // 1. `pickup` is refused with `control::role::linked_refusal()`.
    let err = format!("{:#}", rounds::pickup(&h.shared, "acme/api", 99).await.unwrap_err());
    assert!(err.contains("Review and Build take new work on the Studio"), "{err}");

    // 2. `watch::apply` ignores a brand-new PR #99 when `intake = false`, but updates tracked PR #61.
    let new_obs = crate::review::rules::Obs {
        repo: "acme/api".into(),
        pr: 99,
        title: Some("New PR".into()),
        url: Some("https://github.com/acme/api/pull/99".into()),
        author: Some("dana".into()),
        state: "OPEN".into(),
        head: Some(h.head1.clone()),
        requested: true,
        requested_at: Some("2026-12-15T10:00:00Z".into()),
    };
    watch::apply_for_test(&h.shared, &new_obs, false).unwrap();
    assert!(crate::review::get(&h.shared.lock(), "acme/api#99").unwrap().is_none(), "linked hub must not take new PR");

    let tracked_obs = crate::review::rules::Obs {
        repo: "acme/api".into(),
        pr: 61,
        title: Some("Retry with backoff (updated)".into()),
        url: Some("https://github.com/acme/api/pull/61".into()),
        author: Some("dana".into()),
        state: "OPEN".into(),
        head: Some(h.head1.clone()),
        requested: true,
        requested_at: Some("2026-12-15T10:00:00Z".into()),
    };
    watch::apply_for_test(&h.shared, &tracked_obs, false).unwrap();
    let updated = crate::review::get(&h.shared.lock(), "acme/api#61").unwrap().unwrap();
    assert_eq!(updated.title.as_deref(), Some("Retry with backoff (updated)"));
}

/// Helper: drive a v2 round to phase `checking` with both drafts admitted at head1.
async fn drive_to_checking(h: &ReviewHarness, key: &str) -> RunId {
    prep(&h.shared, key).await.unwrap();
    start(&h.shared, key).await.unwrap();
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    for name in ["claude", "codex"] {
        let rid = RunId::parse(pr.reviewers[name].run.as_deref().unwrap()).unwrap();
        h.bind_run(rid, h.w_hub);
        h.admit_draft(rid, h.w_hub, 1, 1, r#"{"event":"COMMENT","findings":[]}"#, "# ok\n", &format!("READY_TO_POST {}", short(&h.head1)));
    }
    let cfg = crate::review::config(&h.shared).unwrap();
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    step_reviewing(&h.shared, &cfg, pr).await.unwrap();
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    assert_eq!(pr.phase(), "checking");
    let chk = RunId::parse(pr.checker_run.as_deref().unwrap()).unwrap();
    h.bind_run(chk, h.w_hub);
    chk
}

/// Post and Dismiss after Confirmed under `review::lock(key)`
/// never deadlock, answer "already posted", and leave hook execution to the publisher.
#[tokio::test]
async fn r1_b1_post_and_dismiss_after_confirm_under_review_lock_complete() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r1-b1-p1", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    let chk = drive_to_checking(&h, key).await;
    h.admit_verified(chk, h.w_hub, 1, 1, &sample_verified_json("v1", false));
    let cfg = crate::review::config(&h.shared).unwrap();
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    step_reviewing(&h.shared, &cfg, pr).await.unwrap();
    let prev = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let eff = EffectId::parse(prev["effect"].as_str().unwrap()).unwrap();
    let digest = prev["digest"].as_str().unwrap().to_string();
    rounds::post(&h.shared, key, false, Asker::Owner, Some(&digest)).await.unwrap();
    // Publisher confirmed it (E6), but its durable hook has not run yet.
    {
        let core = h.shared.lock();
        core.store
            .conn()
            .execute(
                "UPDATE exec_effects SET state = 'confirmed', receipt = ?2, settled_at = updated_at, revision = revision + 1 WHERE effect_id = ?1",
                params![eff.hex(), r#"{"kind":"review","id":77,"url":"https://x/77","state":"APPROVED"}"#],
            )
            .unwrap();
    }
    // Same as server.rs `review_act`: hold the per-PR lock while calling post and dismiss.
    let lock = crate::review::lock(&h.shared, key);
    let _g = lock.lock().await;
    let r_post = tokio::time::timeout(std::time::Duration::from_secs(2), rounds::post(&h.shared, key, false, Asker::Owner, Some(&digest)))
        .await
        .expect("post after Confirmed must not deadlock")
        .expect("post after Confirmed must succeed");
    assert_eq!(r_post["already"], json!(true));
    assert_eq!(r_post["state"], json!("confirmed"));

    let r_dismiss = tokio::time::timeout(std::time::Duration::from_secs(2), rounds::dismiss(&h.shared, key))
        .await
        .expect("dismiss after Confirmed must not deadlock")
        .expect("dismiss after Confirmed must succeed");
    assert_eq!(r_dismiss["already"], json!(true));
    // Neither Post nor Dismiss ran the hook inline; the effect stays unhandled for the publisher.
    assert_eq!(crate::control::hooks::unhandled(h.shared.lock().store.conn()).unwrap(), vec![eff]);
}

/// `on_effect` takes the per-PR lock with `try_lock`, returns busy without
/// marking `handled_at`, and handles the effect on the next publisher pass.
#[tokio::test]
async fn r1_b1_hook_returns_busy_when_lock_held_and_handles_on_next_pass() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r1-b1-busy", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    let chk = drive_to_checking(&h, key).await;
    h.admit_verified(chk, h.w_hub, 1, 1, &sample_verified_json("v1", false));
    let cfg = crate::review::config(&h.shared).unwrap();
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    step_reviewing(&h.shared, &cfg, pr).await.unwrap();
    let prev = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let eff = EffectId::parse(prev["effect"].as_str().unwrap()).unwrap();
    let digest = prev["digest"].as_str().unwrap().to_string();
    rounds::post(&h.shared, key, false, Asker::Owner, Some(&digest)).await.unwrap();
    {
        let core = h.shared.lock();
        core.store
            .conn()
            .execute(
                "UPDATE exec_effects SET state = 'confirmed', receipt = ?2, settled_at = updated_at, revision = revision + 1 WHERE effect_id = ?1",
                params![eff.hex(), r#"{"kind":"review","id":77,"url":"https://x/77","state":"APPROVED"}"#],
            )
            .unwrap();
    }
    let reg = crate::control::hooks::Registry::new();
    reg.register("review", std::sync::Arc::new(ReviewEffectHook));

    let lock = crate::review::lock(&h.shared, key);
    let guard = lock.lock().await;
    let first = tokio::time::timeout(std::time::Duration::from_secs(2), reg.drive_unhandled(&h.shared)).await.expect("hook must not block on held PR lock");
    assert!(first.is_err(), "hook must return busy error when PR lock is held");
    assert_eq!(crate::control::hooks::unhandled(h.shared.lock().store.conn()).unwrap(), vec![eff], "effect must stay unhandled");
    drop(guard);

    let second = reg.drive_unhandled(&h.shared).await.expect("hook must succeed once PR lock is free");
    assert_eq!(second, 1);
    assert!(crate::control::hooks::unhandled(h.shared.lock().store.conn()).unwrap().is_empty());
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    assert_eq!(pr.state, "posted");
}

/// `on_effect` makes no inline network call on `Invalidated(HeadMoved)`.
#[tokio::test]
async fn r1_b1_head_moved_invalidation_hook_makes_no_network_call() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r1-b1-nonet", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    let chk = drive_to_checking(&h, key).await;
    h.admit_verified(chk, h.w_hub, 1, 1, &sample_verified_json("v1", false));
    let cfg = crate::review::config(&h.shared).unwrap();
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    step_reviewing(&h.shared, &cfg, pr).await.unwrap();
    let prev = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let eff = EffectId::parse(prev["effect"].as_str().unwrap()).unwrap();
    {
        let mut core = h.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| effects::invalidate_at(tx, s, eff, ReasonCode::HeadMoved, &at)).unwrap();
    }
    // Replace WH_GH with a trap script that records any invocation.
    let marker = h.root.join("gh-called");
    let trap = h.root.join("trap-gh");
    std::fs::write(&trap, format!("#!/bin/sh\necho called > \"{}\"\nexit 1\n", marker.display())).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&trap, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    unsafe { std::env::set_var("WH_GH", &trap) };

    let view = crate::control::views::effect_view(h.shared.lock().store.conn(), eff).unwrap().unwrap();
    on_effect(&h.shared, &view).await.unwrap();
    assert!(!marker.exists(), "on_effect must never invoke gh / github::live_head inline");
}

/// `watch::advance` / `step` never holds `review::lock(key)` across
/// `prep` or `fetch_context`, so an effect hook taking `try_lock` succeeds
/// immediately while context fetching is in flight.
#[tokio::test]
async fn r1_10_prep_and_fetch_context_never_hold_review_lock() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r1-10-lock", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    // Unpause Review so `watch::advance` steps the queued PR into `prep`.
    h.shared.lock().store.meta_set("review.paused", "0").unwrap();

    // Wrap the harness gh script so `pr view` (called inside `fetch_context`)
    // signals entry and waits until the test releases it.
    let real_gh = h.fake_gh_script.clone();
    let entered = h.root.join("fetch-entered");
    let release = h.root.join("fetch-release");
    let gate_gh = h.root.join("gate-gh");
    std::fs::write(
        &gate_gh,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"pr\" ] && [ \"$2\" = \"view\" ]; then\n  touch \"{}\"\n  i=0\n  while [ ! -f \"{}\" ] && [ $i -lt 100 ]; do sleep 0.05; i=$((i+1)); done\nfi\nexec \"{}\" \"$@\"\n",
            entered.display(),
            release.display(),
            real_gh.display(),
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&gate_gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    unsafe { std::env::set_var("WH_GH", &gate_gh) };

    let cfg = crate::review::config(&h.shared).unwrap();
    let shared_bg = h.shared.clone();
    let cfg_bg = cfg.clone();
    let adv = tokio::spawn(async move {
        watch::advance(&shared_bg, &cfg_bg).await;
    });

    // Wait for `prep` -> `fetch_context` to enter `gh pr view`.
    for _ in 0..100 {
        if entered.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(entered.exists(), "watch::advance did not reach prep/fetch_context");

    // While `prep`/`fetch_context` is running, the per-PR hook lock MUST be free.
    let lock = crate::review::lock(&h.shared, key);
    let free = lock.try_lock().is_ok();
    std::fs::write(&release, "go\n").unwrap();
    adv.await.unwrap();
    assert!(free, "review::lock(key) must not be held during prep / fetch_context");
}

/// A re-preview after the checked draft changes (with the
/// reply text unchanged) bumps both the review and its reply to v2, decides
/// reply reuse only after invalidation, and publishes both the review and reply.
#[tokio::test]
async fn r1_b2_repreview_after_draft_change_posts_both_review_and_reply() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r1-b2-p3", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    let pub_runner = h.publisher().await;
    let chk = drive_to_checking(&h, key).await;
    h.admit_verified(chk, h.w_hub, 1, 1, &sample_verified_json("first verdict", true));
    let cfg = crate::review::config(&h.shared).unwrap();
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    step_reviewing(&h.shared, &cfg, pr).await.unwrap();

    let p1 = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let r1 = EffectId::parse(p1["replies"][0].as_str().unwrap()).unwrap();

    // Checker updates its verdict; the reply text is unchanged.
    h.admit_verified(chk, h.w_hub, 1, 2, &sample_verified_json("second verdict", true));
    let p2 = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let e2 = EffectId::parse(p2["effect"].as_str().unwrap()).unwrap();
    let r2 = EffectId::parse(p2["replies"][0].as_str().unwrap()).unwrap();
    assert_ne!(r1, r2, "reply must be re-proposed under the new review version");
    {
        let core = h.shared.lock();
        let row = effects::get(core.store.conn(), r2).unwrap().unwrap();
        assert_eq!(row.state, EffectState::Proposed, "new reply must be Proposed, not Invalidated");
        assert_eq!(row.parent, Some(e2), "new reply must point to the v2 review");
        assert!(row.op_key.ends_with(":v2"), "reply version must bump with review version: {}", row.op_key);
    }

    let digest = p2["digest"].as_str().unwrap().to_string();
    rounds::post(&h.shared, key, false, Asker::Owner, Some(&digest)).await.unwrap();
    for _ in 0..4 {
        pub_runner.tick().await.unwrap();
    }
    let writes = h.writes();
    assert_eq!(writes.iter().filter(|w| w["kind"] == "review").count(), 1, "expected 1 review write: {writes:?}");
    assert_eq!(writes.iter().filter(|w| w["kind"] == "reply").count(), 1, "expected 1 reply write: {writes:?}");
    assert!(!h.shared.lock().review.attention.contains_key(key), "superseded v1 reply must not leave an error attention after v2 posts");
}

/// A current reply ending `Invalidated` notifies the owner (not only `Failed`).
#[tokio::test]
async fn r1_b2_invalidated_reply_notifies_owner() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r1-b2-inv", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    let chk = drive_to_checking(&h, key).await;
    h.admit_verified(chk, h.w_hub, 1, 1, &sample_verified_json("verdict", true));
    let cfg = crate::review::config(&h.shared).unwrap();
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    step_reviewing(&h.shared, &cfg, pr).await.unwrap();

    let p1 = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let r1 = EffectId::parse(p1["replies"][0].as_str().unwrap()).unwrap();
    {
        let mut core = h.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| effects::invalidate_at(tx, s, r1, ReasonCode::PrClosed, &at)).unwrap();
    }
    let view = crate::control::views::effect_view(h.shared.lock().store.conn(), r1).unwrap().unwrap();
    on_effect(&h.shared, &view).await.unwrap();
    let att = h.shared.lock().review.attention.get(key).cloned();
    assert!(att.is_some(), "owner must be notified when a current reply ends Invalidated");
    assert_eq!(att.unwrap().kind, "error");
}

/// After a head move stands the checker down, `checker_run`
/// is cleared while `prior_check_blob` stays; `verified_draft` refuses any
/// checker run whose workspace head differs from `round_head`; and both
/// preview and owner post (even in `auto` mode) refuse in phase `reviewer`.
#[tokio::test]
async fn r1_3_stale_verified_draft_refused_after_head_move() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r1-3-p2", json!({ "post": "auto" }));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    let chk = drive_to_checking(&h, key).await;
    h.admit_verified(chk, h.w_hub, 1, 1, &sample_verified_json("STALE verdict about head1", false));

    // Large push moves head before step_reviewing sees the verified draft.
    let mut big = String::from("pub fn retry() {}\n");
    for i in 1..=40 {
        big.push_str(&format!("pub fn moved_{i}() {{}}\n"));
    }
    let _head2 = h.push_pr_commit("src/app.rs", &big, "feat: big move");
    let _action = follow_head(&h.shared, key).await.unwrap();

    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    assert_eq!(pr.phase(), "reviewer");
    assert!(pr.checker_run.is_none(), "stand_down must clear checker_run");
    assert!(pr.prior_check_blob.is_some(), "stand_down must keep prior_check_blob");

    // Even if `checker_run` were somehow still pointing at the old head1 checker,
    // `verified_draft` must reject it because its workspace head != round_head.
    {
        let mut stale_pr = pr.clone();
        stale_pr.checker_run = Some(chk.hex());
        let core = h.shared.lock();
        assert!(verified_draft(&core, &stale_pr).unwrap().is_none(), "verified_draft must require checker workspace head == round_head");
    }

    // Both preview and owner post (in `auto` mode) must refuse in phase `reviewer`.
    assert!(rounds::post(&h.shared, key, true, Asker::Owner, None).await.is_err(), "preview must refuse in phase reviewer");
    assert!(rounds::post(&h.shared, key, false, Asker::Owner, None).await.is_err(), "owner post must refuse in phase reviewer even in auto mode");
    assert!(h.writes().is_empty(), "no stale draft may reach GitHub");
}

/// Without `--features faults`, `WH_GH` never moves the publisher
/// off its fixed `gh` paths or its own `GH_CONFIG_DIR`; under `faults`, only
/// an absolute `WH_GH` overrides `gh_override`, still keeping `GH_CONFIG_DIR`.
#[tokio::test]
async fn r1_5_wh_gh_does_not_move_publisher_off_v21() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let prev_gh = std::env::var_os("WH_GH");
    let prev_state = std::env::var_os("WH_STATE");
    let state_dir = std::env::temp_dir().join(format!("wh-r2-s2-{}", cs::new_id().short()));
    unsafe {
        std::env::set_var("WH_STATE", &state_dir);
        std::env::set_var("WH_GH", "/tmp/evil-gh");
    }
    let cred_abs = crate::control::publisher::GhCredential::new();
    let expected_cfg = crate::control::publisher::push::gh_config_dir(&state_dir);

    unsafe {
        std::env::set_var("WH_GH", "relative-gh");
    }
    let cred_rel = crate::control::publisher::GhCredential::new();

    unsafe {
        match prev_gh {
            Some(v) => std::env::set_var("WH_GH", v),
            None => std::env::remove_var("WH_GH"),
        }
        match prev_state {
            Some(v) => std::env::set_var("WH_STATE", v),
            None => std::env::remove_var("WH_STATE"),
        }
    }

    assert_eq!(cred_abs.gh_config_dir.as_deref(), Some(expected_cfg.as_path()), "publisher always keeps its own GH_CONFIG_DIR");
    assert_eq!(cred_rel.gh_config_dir.as_deref(), Some(expected_cfg.as_path()), "publisher always keeps its own GH_CONFIG_DIR");
    assert!(cred_rel.gh_override.is_none(), "relative WH_GH is always ignored");
    #[cfg(not(feature = "faults"))]
    assert!(cred_abs.gh_override.is_none(), "WH_GH must be ignored without the faults feature: {:?}", cred_abs.gh_override);
    #[cfg(feature = "faults")]
    assert_eq!(cred_abs.gh_override.as_deref(), Some(std::path::Path::new("/tmp/evil-gh")), "faults build honors absolute WH_GH");
}

/// `POST /api/review/retry` and `POST /api/review/check` (with a
/// PR key) reach `retry_reviewer` and `check_now` through `review_act`, while
/// `POST /api/review/check` with `{}` keeps nudging the scan loop.
#[tokio::test]
async fn r1_8_retry_and_check_routes_are_reachable() {
    use tower::ServiceExt as _;
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r1-8-routes", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    prep(&h.shared, key).await.unwrap();
    start(&h.shared, key).await.unwrap();

    // Admit claude's draft, end codex without a draft (a partial draft).
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    let claude_run = RunId::parse(pr.reviewers["claude"].run.as_deref().unwrap()).unwrap();
    let codex_run = RunId::parse(pr.reviewers["codex"].run.as_deref().unwrap()).unwrap();
    h.bind_run(claude_run, h.w_hub);
    h.admit_draft(claude_run, h.w_hub, 1, 1, r#"{"event":"COMMENT","findings":[]}"#, "# ok\n", &format!("READY_TO_POST {}", short(&h.head1)));
    h.bind_run(codex_run, h.w_hub);
    h.end_run(codex_run, Outcome::Failed, Some(ReasonCode::ResultMissing));
    let cfg = crate::review::config(&h.shared).unwrap();
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    step_reviewing(&h.shared, &cfg, pr).await.unwrap();

    let app = crate::server::router(h.shared.clone());
    let post_json = |uri: &str, body: Value| {
        let app = app.clone();
        let uri = uri.to_string();
        async move {
            let req = axum::http::Request::builder()
                .method("POST")
                .uri(&uri)
                .header("host", "127.0.0.1:7500")
                .header("x-wheelhouse", "1")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.to_string()))
                .unwrap();
            let resp = app.oneshot(req).await.unwrap();
            let st = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
            let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            (st, v)
        }
    };

    // 1. Plain `/api/review/check` with `{}` still nudges the watcher.
    let (st, v) = post_json("/api/review/check", json!({})).await;
    assert_eq!(st, axum::http::StatusCode::OK, "{v}");
    assert_eq!(v["ok"], json!(true));

    // 2. `/api/review/retry` starts a replacement reviewer run for codex.
    let (st, v) = post_json("/api/review/retry", json!({ "key": key, "reviewer": "codex" })).await;
    assert_eq!(st, axum::http::StatusCode::OK, "retry route must succeed: {v}");
    let retried_run = v["run"].as_str().expect("retry route returns replacement run id");
    assert_ne!(retried_run, codex_run.hex());

    // 3. `/api/review/check` with `key` starts the checker immediately with partial drafts.
    let (st, v) = post_json("/api/review/check", json!({ "key": key })).await;
    assert_eq!(st, axum::http::StatusCode::OK, "check-now route must succeed: {v}");
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    assert_eq!(pr.phase(), "checking", "check route must transition PR into checking");
    assert!(pr.checker_run.is_some(), "check route must submit a checker run");
}

/// `ReviewRetryHandler` renders a fresh `v<n+1>` from the
/// current admitted verified draft and head, never sending a refused payload
/// unchanged.
#[tokio::test]
async fn r1_9_retry_handler_renders_fresh_payload_from_current_draft_and_head() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r1-9-fresh", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    let chk = drive_to_checking(&h, key).await;
    h.admit_verified(chk, h.w_hub, 1, 1, &sample_verified_json("refused first draft", true));
    let cfg = crate::review::config(&h.shared).unwrap();
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    step_reviewing(&h.shared, &cfg, pr).await.unwrap();

    let prev = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let e1 = EffectId::parse(prev["effect"].as_str().unwrap()).unwrap();
    // Simulate GitHub refusing v1.
    {
        let core = h.shared.lock();
        core.store
            .conn()
            .execute(
                "UPDATE exec_effects SET state = 'failed', detail = '422 line not in diff', settled_at = updated_at, revision = revision + 1 WHERE effect_id = ?1",
                params![e1.hex()],
            )
            .unwrap();
    }
    // Checker admits a revised verified draft before retry runs.
    h.admit_verified(chk, h.w_hub, 1, 2, &sample_verified_json("fixed second draft", true));

    let e2 = {
        let mut core = h.shared.lock();
        let at = core.clock.wall();
        let handler = ReviewRetryHandler;
        let (new_id, _) = core.commit(&[Who::Hub, Who::Owner], |tx, s| effects::retry_in_opt(tx, s, e1, &at, |tx, s, old, next| handler.retry(tx, s, old, next, &at))).unwrap();
        new_id.expect("ReviewRetryHandler must propose v2")
    };
    let core = h.shared.lock();
    let row = effects::get(core.store.conn(), e2).unwrap().unwrap();
    let payload = effects::payload_of(core.store.conn(), &row.payload).unwrap();
    match payload {
        Payload::ReviewPost { review, marker, head, .. } => {
            let body = review["body"].as_str().unwrap_or("");
            assert!(body.contains("fixed second draft"), "retry must render current draft, not old refused payload: {body}");
            assert!(!body.contains("refused first draft"), "old refused draft must not be re-sent: {body}");
            assert!(marker.contains("v=2"), "marker must carry v=2: {marker}");
            assert_eq!(head.as_str(), h.head1);
        }
        other => panic!("expected ReviewPost, got {other:?}"),
    }
}

/// `ReviewRetryHandler` looks up `review_prs` case-insensitively
/// so mixed-case repo slugs like `Acme/API#61` have their effect pointers updated.
#[tokio::test]
async fn r1_9_retry_handler_updates_mixed_case_repo_slug() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r1-9-case", json!({}));
    let key = "Acme/API#61";
    let mut pr = Pr::new("Acme/API", 61);
    pr.state = "reviewing".into();
    pr.phase = Some("awaiting".into());
    pr.round = 1;
    pr.engine = Some("v2".into());
    pr.round_head = Some(h.head1.clone());
    pr.head = Some(h.head1.clone());
    let docket = crate::review::save(&mut h.shared.lock(), &mut pr).unwrap();

    // Seed a checker run matching head1 with an admitted verified draft.
    let chk_req = RunRequest {
        v: SPEC_VERSION,
        request_id: RequestId(cs::new_id()),
        spec: RawRunSpec {
            v: SPEC_VERSION,
            target: RawTarget::Docket { docket: docket.clone() },
            role: RoleSpec { kind: RoleKind::Checker, instance: Some("review:Acme/API#61/r1/check".into()), label: Some("checker".into()), round: Some(1) },
            agent: RawAgent { app: "claude".into(), model: None, effort: None },
            prompt: None,
            workspace: WorkspaceSpec::Git { repo: "Acme/API".into(), base: None, head: GitOid::parse(&h.head1).unwrap(), mode: IsolationMode::Isolated, lineage: None }.into(),
            placement: None,
            resources: None,
            priority: None,
            title: None,
        },
        supersede: None,
        requires: BTreeSet::new(),
    };
    let chk = dispatch::submit(&h.shared, &Submitter::Controller(ControllerKind::Review), chk_req, Origin::Review, PolicyInput::start()).unwrap().run;
    h.bind_run(chk, h.w_hub);
    h.admit_verified(chk, h.w_hub, 1, 1, &sample_verified_json("mixed-case draft", false));
    {
        let mut core = h.shared.lock();
        pr.checker_run = Some(chk.hex());
        crate::review::save(&mut core, &mut pr).unwrap();
    }

    // Propose a lowercase-op_key review_post effect and mark it Failed.
    let op_key = format!("review:acme/api#61:r1:post:{}:v1", h.head1);
    let e1 = {
        let mut core = h.shared.lock();
        let at = core.clock.wall();
        let (id, _) = core
            .commit(&[Who::Hub], |tx, s| {
                effects::propose_at(
                    tx,
                    s,
                    &Proposal {
                        op_key: op_key.clone(),
                        controller: "review",
                        docket: docket.clone(),
                        run: Some(chk),
                        repo: "acme/api".into(),
                        target: "acme/api#61".into(),
                        payload: Payload::ReviewPost {
                            repo: "acme/api".into(),
                            pr: 61,
                            head: GitOid::parse(&h.head1).unwrap(),
                            marker: format!("round=1 head={} v=1", h.head1),
                            review: json!({ "event": "COMMENT", "body": format!("old\n<!-- pr-review round=1 head={} v=1 -->", h.head1) }),
                        },
                        parent: None,
                    },
                    &at,
                )
            })
            .unwrap();
        core.store.conn().execute("UPDATE exec_effects SET state = 'failed', settled_at = updated_at, revision = revision + 1 WHERE effect_id = ?1", params![id.hex()]).unwrap();
        pr.review_effect = Some(id.hex());
        crate::review::save(&mut core, &mut pr).unwrap();
        id
    };

    let e2 = {
        let mut core = h.shared.lock();
        let at = core.clock.wall();
        let handler = ReviewRetryHandler;
        let (new_id, _) = core.commit(&[Who::Hub, Who::Owner], |tx, s| effects::retry_in_opt(tx, s, e1, &at, |tx, s, old, next| handler.retry(tx, s, old, next, &at))).unwrap();
        new_id.expect("ReviewRetryHandler must propose v2")
    };
    let updated = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    let current = current_review_effect(h.shared.lock().store.conn(), &updated).unwrap().unwrap();
    assert_eq!(current.effect_id, e2, "mixed-case PR resolves retried review_effect from ledger");
    let status = watch::status(&h.shared);
    let pr_status = status["prs"].as_array().unwrap().iter().find(|p| p["full_key"] == key).unwrap();
    assert_eq!(pr_status["review_effect"].as_str(), Some(e2.hex().as_str()), "watch::status reports retried effect for mixed-case slug");
}

/// `invalidate_open_effects` never discards errors and refuses
/// an effect that moved to `Sending` instead of letting dismissal record DISMISSED.
#[tokio::test]
async fn r1_n1_invalidate_open_effects_refuses_sending_effect() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r1-n1-inv", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    let chk = drive_to_checking(&h, key).await;
    h.admit_verified(chk, h.w_hub, 1, 1, &sample_verified_json("v1", false));
    let cfg = crate::review::config(&h.shared).unwrap();
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    step_reviewing(&h.shared, &cfg, pr).await.unwrap();
    let prev = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let eff = EffectId::parse(prev["effect"].as_str().unwrap()).unwrap();
    {
        let core = h.shared.lock();
        core.store.conn().execute("UPDATE exec_effects SET state = 'sending', revision = revision + 1 WHERE effect_id = ?1", params![eff.hex()]).unwrap();
    }
    let res = {
        let mut core = h.shared.lock();
        let mut pr = crate::review::get(&core, key).unwrap().unwrap();
        invalidate_open_effects(&mut core, &mut pr, ReasonCode::StoodDown)
    };
    assert!(res.is_err(), "invalidate_open_effects must fail when effect is already Sending");
    assert!(rounds::dismiss(&h.shared, key).await.is_err(), "dismiss must fail while effect is Sending");
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    assert_eq!(pr.state, "reviewing", "PR must not be marked DISMISSED while effect is Sending");
}

/// `on_review_post` records the payload's head, not a newer `pr.round_head`.
#[tokio::test]
async fn r1_n2_on_review_post_records_payload_head() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r1-n2-head", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    let chk = drive_to_checking(&h, key).await;
    h.admit_verified(chk, h.w_hub, 1, 1, &sample_verified_json("v1", false));
    let cfg = crate::review::config(&h.shared).unwrap();
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    step_reviewing(&h.shared, &cfg, pr).await.unwrap();
    let prev = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let eff = EffectId::parse(prev["effect"].as_str().unwrap()).unwrap();
    let head2 = "2222222222222222222222222222222222222222";
    {
        let mut core = h.shared.lock();
        let mut pr = crate::review::get(&core, key).unwrap().unwrap();
        pr.round_head = Some(head2.into());
        crate::review::save(&mut core, &mut pr).unwrap();
        core.store
            .conn()
            .execute(
                "UPDATE exec_effects SET state = 'confirmed', receipt = ?2, settled_at = updated_at, revision = revision + 1 WHERE effect_id = ?1",
                params![eff.hex(), r#"{"kind":"review","id":88,"url":"https://x/88","state":"APPROVED"}"#],
            )
            .unwrap();
    }
    let view = crate::control::views::effect_view(h.shared.lock().store.conn(), eff).unwrap().unwrap();
    on_effect(&h.shared, &view).await.unwrap();
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    assert_eq!(pr.reviewed_head.as_deref(), Some(h.head1.as_str()), "must record payload head, not newer round_head");
    assert_eq!(pr.history.last().unwrap()["head"].as_str(), Some(h.head1.as_str()));
}

/// A finished or posted legacy PR that is reopened or
/// re-requested is stamped `v2` on its new round, and a linked hub refuses to
/// start a new round for it.
#[tokio::test]
async fn r1_n4_reopened_and_rerequested_legacy_pr_stamped_v2_and_refused_when_linked() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r1-n4-reopen", json!({}));

    // 1. Finished (`cleaned`) legacy PR reopened and requested again.
    let mut cleaned = Pr::new("acme/api", 71);
    cleaned.state = "cleaned".into();
    cleaned.round = 1;
    cleaned.engine = Some("legacy".into());
    cleaned.cleaned_at = Some("2026-12-10T00:00:00Z".into());
    crate::review::save(&mut h.shared.lock(), &mut cleaned).unwrap();

    let reopen_obs = crate::review::rules::Obs {
        repo: "acme/api".into(),
        pr: 71,
        title: Some("Reopened PR".into()),
        state: "OPEN".into(),
        head: Some(h.head1.clone()),
        requested: true,
        requested_at: Some("2026-12-15T10:00:00Z".into()),
        ..Default::default()
    };
    // Linked hub (`intake = false`) refuses the new round.
    watch::apply_for_test(&h.shared, &reopen_obs, false).unwrap();
    let p71_linked = crate::review::get(&h.shared.lock(), "acme/api#71").unwrap().unwrap();
    assert_eq!(p71_linked.state, "cleaned", "linked hub must refuse new round for reopened PR");

    // Normal hub (`intake = true`) queues the new round stamped `v2`.
    watch::apply_for_test(&h.shared, &reopen_obs, true).unwrap();
    let p71 = crate::review::get(&h.shared.lock(), "acme/api#71").unwrap().unwrap();
    assert_eq!(p71.state, "queued");
    assert_eq!(p71.engine.as_deref(), Some("v2"), "reopened PR must be stamped v2");

    // 2. Posted legacy PR re-requested for round 2.
    let mut posted = Pr::new("acme/api", 72);
    posted.state = "posted".into();
    posted.round = 1;
    posted.engine = Some("legacy".into());
    posted.posted_at = Some("2026-12-10T00:00:00Z".into());
    posted.requested_at = Some("2026-12-09T00:00:00Z".into());
    crate::review::save(&mut h.shared.lock(), &mut posted).unwrap();

    let rereq_obs = crate::review::rules::Obs {
        repo: "acme/api".into(),
        pr: 72,
        title: Some("Re-requested PR".into()),
        state: "OPEN".into(),
        head: Some(h.head1.clone()),
        requested: true,
        requested_at: Some("2026-12-15T10:00:00Z".into()),
        ..Default::default()
    };
    watch::apply_for_test(&h.shared, &rereq_obs, false).unwrap();
    let p72_linked = crate::review::get(&h.shared.lock(), "acme/api#72").unwrap().unwrap();
    assert_eq!(p72_linked.state, "posted", "linked hub must refuse new round for re-requested PR");

    watch::apply_for_test(&h.shared, &rereq_obs, true).unwrap();
    let p72 = crate::review::get(&h.shared.lock(), "acme/api#72").unwrap().unwrap();
    assert_eq!(p72.state, "queued");
    assert_eq!(p72.engine.as_deref(), Some("v2"), "re-requested PR must be stamped v2");
}

async fn drive_to_awaiting_with_reply(h: &ReviewHarness, key: &str, verdict: &str) -> RunId {
    let chk = drive_to_checking(h, key).await;
    h.admit_verified(chk, h.w_hub, 1, 1, &sample_verified_json(verdict, true));
    let cfg = crate::review::config(&h.shared).unwrap();
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    step_reviewing(&h.shared, &cfg, pr).await.unwrap();
    chk
}

/// Retrying a `draft_changed`, `newer_version`, `stood_down`,
/// or stale-round review effect is refused with a plain explanation.
#[tokio::test]
async fn r2_s3_retry_refuses_dead_chains_and_stale_rounds() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r2-s3-q2", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    let chk = drive_to_awaiting_with_reply(&h, key, "v1").await;
    let p1 = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let e1 = EffectId::parse(p1["effect"].as_str().unwrap()).unwrap();
    h.admit_verified(chk, h.w_hub, 1, 2, &sample_verified_json("v2", true));
    let p2 = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let e2 = EffectId::parse(p2["effect"].as_str().unwrap()).unwrap();
    assert_eq!(effects::get(h.shared.lock().store.conn(), e1).unwrap().unwrap().reason, Some(ReasonCode::DraftChanged));

    // 1. Retrying DraftChanged v1 must be refused and leave v2 intact.
    let res = {
        let mut core = h.shared.lock();
        let at = core.clock.wall();
        let handler = ReviewRetryHandler;
        core.commit(&[Who::Hub, Who::Owner], |tx, s| effects::retry_in_opt(tx, s, e1, &at, |tx, s, old, next| handler.retry(tx, s, old, next, &at)))
    };
    assert!(res.is_err(), "retry of a draft_changed chain must be refused");
    assert_eq!(effects::get(h.shared.lock().store.conn(), e2).unwrap().unwrap().state, EffectState::Proposed, "v2 must stay Proposed");

    // 2. StoodDown and NewerVersion are also refused.
    for reason in [ReasonCode::StoodDown, ReasonCode::NewerVersion] {
        {
            let core = h.shared.lock();
            core.store.conn().execute("UPDATE exec_effects SET reason = ?2 WHERE effect_id = ?1", params![e1.hex(), cs::word(&reason)]).unwrap();
        }
        let res = {
            let mut core = h.shared.lock();
            let at = core.clock.wall();
            let handler = ReviewRetryHandler;
            core.commit(&[Who::Hub, Who::Owner], |tx, s| effects::retry_in_opt(tx, s, e1, &at, |tx, s, old, next| handler.retry(tx, s, old, next, &at)))
        };
        assert!(res.is_err(), "retry of {reason:?} chain must be refused");
    }

    // 3. Stale round (effect from round 1 while PR is on round 2) is refused.
    {
        let mut core = h.shared.lock();
        core.store.conn().execute("UPDATE exec_effects SET state = 'failed', reason = 'provider_refused' WHERE effect_id = ?1", params![e1.hex()]).unwrap();
        let mut pr = crate::review::get(&core, key).unwrap().unwrap();
        pr.round = 2;
        crate::review::save(&mut core, &mut pr).unwrap();
    }
    let res = {
        let mut core = h.shared.lock();
        let at = core.clock.wall();
        let handler = ReviewRetryHandler;
        core.commit(&[Who::Hub, Who::Owner], |tx, s| effects::retry_in_opt(tx, s, e1, &at, |tx, s, old, next| handler.retry(tx, s, old, next, &at)))
    };
    assert!(res.is_err(), "retry of an older round's effect must be refused");
}

/// Retrying a `docket_closed` reply chain is refused.
#[tokio::test]
async fn r2_s3_retry_refuses_docket_closed_reply() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r2-s3-q3", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    drive_to_awaiting_with_reply(&h, key, "v1").await;
    let p1 = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let r1 = EffectId::parse(p1["replies"][0].as_str().unwrap()).unwrap();
    {
        let mut core = h.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub, Who::Owner], |tx, s| effects::invalidate_at(tx, s, r1, ReasonCode::DocketClosed, &at)).unwrap();
    }
    let res = {
        let mut core = h.shared.lock();
        let at = core.clock.wall();
        let handler = ReviewRetryHandler;
        core.commit(&[Who::Hub, Who::Owner], |tx, s| effects::retry_in_opt(tx, s, r1, &at, |tx, s, old, next| handler.retry(tx, s, old, next, &at)))
    };
    assert!(res.is_err(), "retry of a docket_closed chain must be refused");
}

/// `effects::apply_owner_command("retry")` returns
/// `409 invalid_state` with the plain-English refusal message (not `503 unavailable`)
/// when `ReviewRetryHandler` refuses a dead chain.
#[tokio::test]
async fn r2_s3_apply_owner_command_retry_returns_invalid_state_with_message() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r2-s3-cmd", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    drive_to_awaiting_with_reply(&h, key, "v1").await;
    let p1 = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let e1 = EffectId::parse(p1["effect"].as_str().unwrap()).unwrap();
    {
        let mut core = h.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub, Who::Owner], |tx, s| effects::invalidate_at(tx, s, e1, ReasonCode::DraftChanged, &at)).unwrap();
    }
    let rev = effects::get(h.shared.lock().store.conn(), e1).unwrap().unwrap().revision;
    let cmd =
        effects::EffectCommand { command_id: CommandId(cs::new_id()), action: "retry".into(), expected_revision: rev, resolve_as: None, receipt: None, reason: None, block: None };
    let _retry_guard = effects::scoped_retry_handler("review", Arc::new(ReviewRetryHandler)).await;
    let err = effects::apply_owner_command(&h.shared, e1, &cmd).err().expect("dead chain retry must fail");
    assert_eq!(err.code, ErrorCode::InvalidState, "expected InvalidState, got {err:?}");
    assert!(err.message.contains("draft_changed"), "expected plain-English refusal, got: {}", err.message);
}

/// A reply retry must render fresh from the current verified
/// draft and refuse when that reply is no longer in the draft or when its
/// parent review is not Confirmed.
#[tokio::test]
async fn r2_s4_reply_retry_renders_fresh_or_refuses() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r2-s4-q4", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    let chk = drive_to_awaiting_with_reply(&h, key, "v1").await;
    let p1 = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let rev = EffectId::parse(p1["effect"].as_str().unwrap()).unwrap();
    let r1 = EffectId::parse(p1["replies"][0].as_str().unwrap()).unwrap();

    // 1. Parent review Failed (not Confirmed): reply retry must be refused.
    {
        let core = h.shared.lock();
        core.store
            .conn()
            .execute("UPDATE exec_effects SET state = 'failed', reason = 'provider_refused', detail = '422', settled_at = updated_at WHERE effect_id = ?1", params![rev.hex()])
            .unwrap();
        core.store
            .conn()
            .execute("UPDATE exec_effects SET state = 'failed', reason = 'provider_refused', detail = 'x', settled_at = updated_at WHERE effect_id = ?1", params![r1.hex()])
            .unwrap();
    }
    let res_unconfirmed = {
        let mut core = h.shared.lock();
        let at = core.clock.wall();
        let handler = ReviewRetryHandler;
        core.commit(&[Who::Hub, Who::Owner], |tx, s| effects::retry_in_opt(tx, s, r1, &at, |tx, s, old, next| handler.retry(tx, s, old, next, &at)))
    };
    assert!(res_unconfirmed.is_err(), "reply retry must be refused when parent review is not Confirmed");

    // 2. Parent review Confirmed, but current verified draft no longer has that reply: refused.
    {
        let core = h.shared.lock();
        core.store
            .conn()
            .execute(
                "UPDATE exec_effects SET state = 'confirmed', receipt = ?2, settled_at = updated_at WHERE effect_id = ?1",
                params![rev.hex(), r#"{"kind":"review","id":77,"url":"https://x/77","state":"APPROVED"}"#],
            )
            .unwrap();
    }
    h.admit_verified(chk, h.w_hub, 1, 2, &sample_verified_json("v2 without reply", false));
    let res_missing = {
        let mut core = h.shared.lock();
        let at = core.clock.wall();
        let handler = ReviewRetryHandler;
        core.commit(&[Who::Hub, Who::Owner], |tx, s| effects::retry_in_opt(tx, s, r1, &at, |tx, s, old, next| handler.retry(tx, s, old, next, &at)))
    };
    assert!(res_missing.is_err(), "reply retry must refuse when current draft no longer has that reply");
}

/// After a retry, `review::get`, `review::all`, and
/// `watch::status` agree on the current effect, and a concurrent `save` of a
/// stale `Pr` does not clobber the retried effect resolved from the ledger.
#[tokio::test]
async fn r2_s5_retry_resolves_current_effect_from_ledger_without_stale_cache() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r2-s5-q5", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    drive_to_awaiting_with_reply(&h, key, "v1").await;
    let p1 = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let e1 = EffectId::parse(p1["effect"].as_str().unwrap()).unwrap();
    let stale_pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    // Warm `Store`'s parsed-PR cache the way `watch::status` does.
    let _ = crate::review::all(&h.shared.lock()).unwrap();
    {
        let mut core = h.shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, _s| {
            tx.conn().execute(
                "UPDATE exec_effects SET state = 'failed', reason = 'provider_refused', detail = '422', settled_at = ?2, revision = revision + 1 WHERE effect_id = ?1",
                params![e1.hex(), at],
            )?;
            Ok(())
        })
        .unwrap();
    }
    let e2 = {
        let mut core = h.shared.lock();
        let at = core.clock.wall();
        let handler = ReviewRetryHandler;
        core.commit(&[Who::Hub, Who::Owner], |tx, s| effects::retry_in_opt(tx, s, e1, &at, |tx, s, old, next| handler.retry(tx, s, old, next, &at)))
            .unwrap()
            .0
            .expect("ReviewRetryHandler must propose v2")
    };

    // 1. `get` and `all` (cached) must never disagree after retry.
    let via_get = crate::review::get(&h.shared.lock(), key).unwrap().unwrap().review_effect;
    let via_all = crate::review::all(&h.shared.lock()).unwrap().into_iter().find(|p| p.key() == key).unwrap().review_effect;
    assert_eq!(via_all, via_get, "cached PR view must not disagree with review_prs after retry");

    // 2. `watch::status` and ledger resolution report the retried effect `e2`.
    let status = watch::status(&h.shared);
    let pr_status = status["prs"].as_array().unwrap().iter().find(|p| p["full_key"] == key).unwrap();
    assert_eq!(pr_status["review_effect"].as_str(), Some(e2.hex().as_str()), "watch::status must report retried effect e2");

    // 3. Even if a concurrent `save` writes a stale `Pr` holding `e1`, `watch::status`
    //    and `post` still resolve `e2` from the ledger.
    {
        let mut core = h.shared.lock();
        let mut stale = stale_pr;
        crate::review::save(&mut core, &mut stale).unwrap();
    }
    let status_after_stale = watch::status(&h.shared);
    let pr_after = status_after_stale["prs"].as_array().unwrap().iter().find(|p| p["full_key"] == key).unwrap();
    assert_eq!(pr_after["review_effect"].as_str(), Some(e2.hex().as_str()), "stale save must not clobber retried effect");
}

/// GitHub refusal attention on a review_post or comment_reply
/// is derived from the ledger and survives `watch::advance`.
#[tokio::test]
async fn r2_s6_effect_failure_attention_survives_watch_advance() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r2-s6-q6", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    drive_to_awaiting_with_reply(&h, key, "v1").await;
    let p = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let rev = EffectId::parse(p["effect"].as_str().unwrap()).unwrap();
    let rep = EffectId::parse(p["replies"][0].as_str().unwrap()).unwrap();
    let digest = p["digest"].as_str().unwrap().to_string();
    rounds::post(&h.shared, key, false, Asker::Owner, Some(&digest)).await.unwrap();
    {
        let core = h.shared.lock();
        core.store
            .conn()
            .execute(
                "UPDATE exec_effects SET state = 'failed', reason = 'provider_refused', detail = '422 line not part of the diff', settled_at = updated_at, revision = revision + 1 WHERE effect_id = ?1",
                params![rev.hex()],
            )
            .unwrap();
    }
    let view = crate::control::views::effect_view(h.shared.lock().store.conn(), rev).unwrap().unwrap();
    on_effect(&h.shared, &view).await.unwrap();

    // One watch::advance pass in `awaiting` must preserve GitHub's refusal.
    h.shared.lock().store.meta_set("review.paused", "0").unwrap();
    let cfg = crate::review::config(&h.shared).unwrap();
    watch::advance(&h.shared, &cfg).await;
    let after_rev = h.shared.lock().review.attention.get(key).cloned();
    assert!(after_rev.as_ref().is_some_and(|a| a.text.contains("GitHub refused the review")), "GitHub refusal vanished after watch::advance: {after_rev:?}");

    // Also when review is Confirmed (`state = "posted"`) and its reply is Failed,
    // `watch::advance` must preserve the reply refusal attention.
    {
        let core = h.shared.lock();
        core.store
            .conn()
            .execute(
                "UPDATE exec_effects SET state = 'confirmed', receipt = ?2, settled_at = updated_at, revision = revision + 1 WHERE effect_id = ?1",
                params![rev.hex(), r#"{"kind":"review","id":77,"url":"https://x/77","state":"APPROVED"}"#],
            )
            .unwrap();
        core.store
            .conn()
            .execute(
                "UPDATE exec_effects SET state = 'failed', reason = 'provider_refused', detail = '404 comment gone', settled_at = updated_at, revision = revision + 1 WHERE effect_id = ?1",
                params![rep.hex()],
            )
            .unwrap();
    }
    let rev_view = crate::control::views::effect_view(h.shared.lock().store.conn(), rev).unwrap().unwrap();
    on_effect(&h.shared, &rev_view).await.unwrap();
    let rep_view = crate::control::views::effect_view(h.shared.lock().store.conn(), rep).unwrap().unwrap();
    on_effect(&h.shared, &rep_view).await.unwrap();
    watch::advance(&h.shared, &cfg).await;
    let after_rep = h.shared.lock().review.attention.get(key).cloned();
    assert!(after_rep.as_ref().is_some_and(|a| a.text.contains("GitHub refused a review reply")), "reply refusal vanished after watch::advance: {after_rep:?}");
}

/// A `parent_failed` reply never overwrites the parent
/// review's refusal attention even when the reply hook runs after the review hook.
#[tokio::test]
async fn r2_s6_parent_failed_reply_never_overwrites_review_refusal() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r2-s6-q1", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    drive_to_awaiting_with_reply(&h, key, "v1").await;
    let p = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let rev = EffectId::parse(p["effect"].as_str().unwrap()).unwrap();
    let rep = EffectId::parse(p["replies"][0].as_str().unwrap()).unwrap();
    let digest = p["digest"].as_str().unwrap().to_string();
    rounds::post(&h.shared, key, false, Asker::Owner, Some(&digest)).await.unwrap();
    {
        let mut core = h.shared.lock();
        let at = core.clock.wall();
        core.store
            .conn()
            .execute(
                "UPDATE exec_effects SET state = 'failed', reason = 'provider_refused', detail = '422 line not part of the diff', settled_at = updated_at, revision = revision + 1 WHERE effect_id = ?1",
                params![rev.hex()],
            )
            .unwrap();
        core.commit(&[Who::Hub], |tx, s| effects::cascade_parent_failed(tx, s, rev, &at)).unwrap();
    }
    // Explicitly drive review hook first, then reply hook second (worst-case order).
    let rev_view = crate::control::views::effect_view(h.shared.lock().store.conn(), rev).unwrap().unwrap();
    let rep_view = crate::control::views::effect_view(h.shared.lock().store.conn(), rep).unwrap().unwrap();
    on_effect(&h.shared, &rev_view).await.unwrap();
    on_effect(&h.shared, &rep_view).await.unwrap();
    let att = h.shared.lock().review.attention.get(key).cloned().unwrap();
    assert!(att.text.contains("GitHub refused the review"), "parent_failed reply overwrote review refusal: {}", att.text);
}

/// `on_review_post` takes blocking and non-blocking finding
/// counts from the `ReviewPost` payload even after `stand_down` cleared `checker_run`.
#[tokio::test]
async fn r2_n3_on_review_post_counts_findings_from_payload_when_checker_run_cleared() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r2-n3-counts", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    let chk = drive_to_checking(&h, key).await;
    let draft = json!({
        "event": "REQUEST_CHANGES",
        "verdict": "One blocking bug and one nit.",
        "implementation": "Adds retry helper.",
        "findings": [
            { "severity": "blocking", "path": "src/app.rs", "line": 2, "bullet": "Retry loop overflows", "body": "Cap retries.", "found_by": ["claude"] },
            { "severity": "non-blocking", "path": "src/app.rs", "line": 3, "bullet": "Rename helper", "body": "Clearer name.", "found_by": ["codex"] }
        ],
        "merge_risk": {
            "alignment": { "verdict": "good" },
            "impact": { "verdict": "small" },
            "verification": { "verdict": "good" },
            "rollback_cost": { "verdict": "low" },
            "error_detection": { "verdict": "good" }
        },
        "replies": []
    });
    h.admit_verified(chk, h.w_hub, 1, 1, &draft.to_string());
    let cfg = crate::review::config(&h.shared).unwrap();
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    step_reviewing(&h.shared, &cfg, pr).await.unwrap();
    let prev = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let eff = EffectId::parse(prev["effect"].as_str().unwrap()).unwrap();
    // Simulate `stand_down` having cleared `checker_run` before Confirmation arrives.
    {
        let mut core = h.shared.lock();
        let mut pr = crate::review::get(&core, key).unwrap().unwrap();
        pr.checker_run = None;
        crate::review::save(&mut core, &mut pr).unwrap();
        core.store
            .conn()
            .execute(
                "UPDATE exec_effects SET state = 'confirmed', receipt = ?2, settled_at = updated_at, revision = revision + 1 WHERE effect_id = ?1",
                params![eff.hex(), r#"{"kind":"review","id":91,"url":"https://x/91","state":"CHANGES_REQUESTED"}"#],
            )
            .unwrap();
    }
    let view = crate::control::views::effect_view(h.shared.lock().store.conn(), eff).unwrap().unwrap();
    on_effect(&h.shared, &view).await.unwrap();
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    let last = pr.history.last().unwrap();
    assert_eq!(last["blocking"], json!(1), "blocking count must come from payload even with checker_run cleared: {last}");
    assert_eq!(last["non_blocking"], json!(1), "non_blocking count must come from payload even with checker_run cleared: {last}");
    assert_eq!(last["merge_risk"], json!("low"), "merge_risk must come from payload: {last}");
}

/// `stand_down` checks effect state (`Sending`/`Unknown`) and
/// bails before canceling the checker run.
#[tokio::test]
async fn r2_n4_stand_down_checks_sending_effect_before_canceling_checker() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r2-n4-sd", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    let chk = drive_to_awaiting_with_reply(&h, key, "v1").await;
    let prev = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let eff = EffectId::parse(prev["effect"].as_str().unwrap()).unwrap();
    // Keep checker run live (`Running`) and mark the review effect `Sending`.
    {
        let core = h.shared.lock();
        core.store.conn().execute("UPDATE exec_runs SET status = 'running' WHERE run_id = ?1", params![chk.hex()]).unwrap();
        core.store.conn().execute("UPDATE exec_effects SET state = 'sending', revision = revision + 1 WHERE effect_id = ?1", params![eff.hex()]).unwrap();
    }
    let mut pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    let res = stand_down(&h.shared, &mut pr, &h.head1);
    assert!(res.is_err(), "stand_down must fail when effect is Sending");
    let chk_run = cs::run(h.shared.lock().store.conn(), chk).unwrap().unwrap();
    assert_eq!(chk_run.status, RunStatus::Running, "checker run must not be canceled when stand_down bails on Sending effect");
}

/// Preview refuses while the PR is in its settle window
/// (`e.head` moved via `saw_head`, `e.round_head` still holds the old head).
#[tokio::test]
async fn r2_n6_preview_refuses_while_settling() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r2-n6-settle", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    drive_to_awaiting_with_reply(&h, key, "v1").await;
    // Simulate a push seen during the settle window: `e.head` moved while
    // `e.round_head` is still `head1` (and even before live `gh pr view` moves).
    let head2 = "2222222222222222222222222222222222222222";
    rounds::saw_head(&h.shared, key, head2).unwrap();
    let res = rounds::post(&h.shared, key, true, Asker::Owner, None).await;
    assert!(res.is_err(), "preview must refuse during settle window when e.head != e.round_head: {res:?}");
}

/// Retrying a Failed v1 after v2 exists (or when any review_post
/// for the round is Confirmed, Sending, or Unknown) must be refused with 409
/// InvalidState, and `current_review_effect` must prefer Confirmed over a newer
/// Proposed effect.
#[tokio::test]
async fn r3_1_retry_refuses_superseded_and_confirmed_sibling_and_current_prefers_confirmed() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r3-1-p7", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    drive_to_awaiting_with_reply(&h, key, "v1").await;
    let p1 = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let e1 = EffectId::parse(p1["effect"].as_str().unwrap()).unwrap();
    {
        let core = h.shared.lock();
        core.store
            .conn()
            .execute(
                "UPDATE exec_effects SET state = 'failed', reason = 'provider_refused', detail = '422', settled_at = updated_at, revision = revision + 1 WHERE effect_id = ?1",
                params![e1.hex()],
            )
            .unwrap();
    }
    let _retry_guard = effects::scoped_retry_handler("review", Arc::new(ReviewRetryHandler)).await;
    let retry_cmd = |eid: EffectId| {
        let rev = effects::get(h.shared.lock().store.conn(), eid).unwrap().unwrap().revision;
        effects::EffectCommand { command_id: CommandId(cs::new_id()), action: "retry".into(), expected_revision: rev, resolve_as: None, receipt: None, reason: None, block: None }
    };
    let e2 = effects::apply_owner_command(&h.shared, e1, &retry_cmd(e1)).unwrap().proposed.unwrap();

    // (a) Retrying superseded v1 while v2 is Proposed must be refused with InvalidState.
    let err = effects::apply_owner_command(&h.shared, e1, &retry_cmd(e1)).err().expect("superseded v1 retry must fail");
    assert_eq!(err.code, ErrorCode::InvalidState, "{err:?}");

    // (b) Confirm v2 (hook deferred, PR still reviewing); retrying v1 again must be refused.
    {
        let core = h.shared.lock();
        core.store
            .conn()
            .execute(
                "UPDATE exec_effects SET state = 'confirmed', receipt = ?2, settled_at = updated_at, revision = revision + 1 WHERE effect_id = ?1",
                params![e2.hex(), r#"{"kind":"review","id":77,"url":"https://x/77","state":"COMMENTED"}"#],
            )
            .unwrap();
    }
    let err = effects::apply_owner_command(&h.shared, e1, &retry_cmd(e1)).err().expect("retry after confirmed v2 must fail");
    assert_eq!(err.code, ErrorCode::InvalidState, "{err:?}");

    // Also test (b) directly when the newest version at another head in the same round is Confirmed:
    // even if a stray v3 Proposed exists, `current_review_effect` must prefer the Confirmed v2.
    {
        let mut core = h.shared.lock();
        let at = core.clock.wall();
        let v2_row = effects::get(core.store.conn(), e2).unwrap().unwrap();
        let v2_payload = effects::payload_of(core.store.conn(), &v2_row.payload).unwrap();
        let v3_key = v2_row.op_key.replace(":v2", ":v3");
        let v3_payload = effects::bump_payload_version(&v2_row.op_key, &v3_key, &v2_payload).unwrap();
        core.commit(&[Who::Hub], |tx, s| {
            effects::propose_at(
                tx,
                s,
                &Proposal {
                    op_key: v3_key,
                    controller: "review",
                    docket: v2_row.docket.clone(),
                    run: v2_row.run_id,
                    repo: v2_row.repo.clone(),
                    target: v2_row.target.clone(),
                    payload: v3_payload,
                    parent: None,
                },
                &at,
            )
        })
        .unwrap();
    }
    let cur = {
        let core = h.shared.lock();
        let pr = crate::review::get(&core, key).unwrap().unwrap();
        current_review_effect(core.store.conn(), &pr).unwrap().unwrap()
    };
    assert_eq!(cur.effect_id, e2, "current_review_effect must prefer Confirmed v2 over a newer Proposed v3");
    assert_eq!(cur.state, EffectState::Confirmed);
}

/// Retrying a Failed review_post whose payload head differs from the
/// PR's current `round_head` must be refused with 409 InvalidState.
#[tokio::test]
async fn r3_1_retry_refuses_moved_head_payload() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r3-1-head", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    drive_to_awaiting_with_reply(&h, key, "v1").await;
    let p1 = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let e1 = EffectId::parse(p1["effect"].as_str().unwrap()).unwrap();
    {
        let mut core = h.shared.lock();
        core.store
            .conn()
            .execute(
                "UPDATE exec_effects SET state = 'failed', reason = 'provider_refused', detail = '422', settled_at = updated_at, revision = revision + 1 WHERE effect_id = ?1",
                params![e1.hex()],
            )
            .unwrap();
        // Round moved to a new head (e.g., after follow_head).
        let mut pr = crate::review::get(&core, key).unwrap().unwrap();
        let moved = "3333333333333333333333333333333333333333".to_string();
        pr.round_head = Some(moved.clone());
        pr.head = Some(moved.clone());
        // Update checker run's workspace head so verified_draft would otherwise succeed.
        let chk = pr.checker_run.clone().unwrap();
        let spec_json: String = core.store.conn().query_row("SELECT spec FROM exec_runs WHERE run_id = ?1", [&chk], |r| r.get(0)).unwrap();
        let updated_spec = spec_json.replace(&h.head1, &moved);
        core.store.conn().execute("UPDATE exec_runs SET spec = ?2 WHERE run_id = ?1", params![chk, updated_spec]).unwrap();
        crate::review::save(&mut core, &mut pr).unwrap();
    }
    let _retry_guard = effects::scoped_retry_handler("review", Arc::new(ReviewRetryHandler)).await;
    let rev = effects::get(h.shared.lock().store.conn(), e1).unwrap().unwrap().revision;
    let cmd =
        effects::EffectCommand { command_id: CommandId(cs::new_id()), action: "retry".into(), expected_revision: rev, resolve_as: None, receipt: None, reason: None, block: None };
    let err = effects::apply_owner_command(&h.shared, e1, &cmd).err().expect("retry at moved head must be refused");
    assert_eq!(err.code, ErrorCode::InvalidState, "{err:?}");
    assert!(err.message.contains("head"), "refusal should mention moved head: {}", err.message);
}

/// An unguarded `review::register_hooks()` call must not
/// clobber an active `scoped_retry_handler` override in tests.
#[tokio::test]
async fn r3_2_unguarded_registration_does_not_clobber_scoped_handler() {
    let mine: Arc<dyn effects::RetryHandler> = Arc::new(ReviewRetryHandler);
    let _g = effects::scoped_retry_handler("review", mine.clone()).await;
    crate::review::register_hooks();
    let now = effects::retry_handler("review").expect("scoped review handler must stay installed");
    assert!(Arc::ptr_eq(&now, &mine), "an unguarded register_hooks() replaced the scoped handler mid-test");
}

/// Every path that inserts or starts a new v2 round (`watch::scan` ->
/// `apply`, `rounds::pickup`, and `v2::start`) must check `role::intake` under
/// the hub lock in the same critical section as saving the round, so a concurrent
/// `execution.control` change during GitHub I/O cannot sneak a v2 round onto a
/// linked hub.
#[tokio::test]
async fn r3_3_v22_intake_checked_under_hub_lock_when_inserting_new_round() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r3-3-v22", json!({}));
    let key = "acme/api#61";
    let checkout = h.root.join("checkout");
    std::fs::write(
        h.root.join("wh-config/review.lua"),
        format!(
            "return {{ repos = {{ [\"acme/api\"] = {{ checkout = {:?} }} }}, reviewers = {{ {{ name = \"claude\", agent = \"claude\" }}, {{ name = \"codex\", agent = \"codex\" }} }}, checker = \"claude\", post = \"ask\", guides = {{ review = \"Review it.\" }} }}\n",
            checkout.display().to_string()
        ),
    )
    .unwrap();
    h.seed_pr(Some("v2"));
    prep(&h.shared, key).await.unwrap();

    let settings_path = h.root.join("wh-config/settings.json");

    // 1. `v2::start`: if `execution.control` is set after `prep`, `start` must refuse
    // under the hub lock without inserting a live v2 round.
    std::fs::write(&settings_path, r#"{"execution":{"control":"https://studio.example.ts.net"}}"#).unwrap();
    let res = start(&h.shared, key).await;
    assert!(res.is_err(), "v2::start must refuse to start a new v2 round once execution.control is set");
    let pr = crate::review::get(&h.shared.lock(), key).unwrap().unwrap();
    assert_eq!(pr.state, "queued", "pr must stay queued when v2::start refuses on a linked hub");
    assert!(pr.reviewers.is_empty(), "no reviewer runs should be recorded when v2::start refuses");

    // 2. `rounds::pickup` TOCTOU: clear `execution.control` so the pre-check passes,
    // then have `WH_GH` write `execution.control` mid-call during `pr view` before
    // `pickup` takes `shared.lock()` to save the PR.
    std::fs::write(&settings_path, "{}").unwrap();
    let race_gh = h.root.join("race-gh");
    let race_script = format!(
        "#!/bin/bash\nset -euo pipefail\nprintf '{{\"execution\":{{\"control\":\"https://studio.example.ts.net\"}}}}' > \"{}\"\nexec \"{}\" \"$@\"\n",
        settings_path.display(),
        h.fake_gh_script.display()
    );
    std::fs::write(&race_gh, race_script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&race_gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let _gh_env = crate::settings::EnvGuard::set(&[("WH_GH", Some(race_gh.as_path()))]);

    let res = rounds::pickup(&h.shared, "acme/api", 99).await;
    assert!(res.is_err(), "pickup must re-check role::intake under hub lock after pr_view: {res:?}");
    assert!(crate::review::get(&h.shared.lock(), "acme/api#99").unwrap().is_none(), "pickup must not insert PR #99 after execution.control was set during pr_view");

    // 3. `watch::scan` -> `apply` TOCTOU: clear `execution.control` so `scan` starts
    // with intake=true, then `race-gh` writes `execution.control` during `github::scan`
    // before `apply` locks `shared.lock()`.
    std::fs::write(&settings_path, "{}").unwrap();
    let scan_gh = h.root.join("scan-race-gh");
    let scan_script = format!(
        "#!/bin/bash\nset -euo pipefail\nprintf '{{\"execution\":{{\"control\":\"https://studio.example.ts.net\"}}}}' > \"{}\"\nprintf '{{\"data\":{{\"viewer\":{{\"login\":\"you\"}},\"search\":{{\"nodes\":[{{\"number\":88,\"title\":\"Race PR\",\"url\":\"https://github.com/acme/api/pull/88\",\"state\":\"OPEN\",\"isDraft\":false,\"headRefOid\":\"{}\",\"author\":{{\"login\":\"dana\"}},\"repository\":{{\"nameWithOwner\":\"acme/api\"}},\"reviewRequests\":{{\"nodes\":[{{\"requestedReviewer\":{{\"login\":\"you\"}}}}]}}}}]}}}}}}'\n",
        settings_path.display(),
        h.head1
    );
    std::fs::write(&scan_gh, scan_script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&scan_gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let _scan_env = crate::settings::EnvGuard::set(&[("WH_GH", Some(scan_gh.as_path()))]);
    let cfg = crate::review::config(&h.shared).unwrap();
    watch::scan(&h.shared, &cfg).await;
    assert!(crate::review::get(&h.shared.lock(), "acme/api#88").unwrap().is_none(), "watch::apply must check role::intake under hub lock, not reuse pre-scan intake");
}

/// A late `Failed` hook for a stale/superseded reply must not
/// raise owner attention.
#[tokio::test]
async fn r3_n2_stale_failed_reply_hook_does_not_raise_attention() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r3-n2-reply", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    drive_to_awaiting_with_reply(&h, key, "v1").await;
    let p1 = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let rev = EffectId::parse(p1["effect"].as_str().unwrap()).unwrap();
    let r1 = EffectId::parse(p1["replies"][0].as_str().unwrap()).unwrap();
    {
        let core = h.shared.lock();
        core.store
            .conn()
            .execute(
                "UPDATE exec_effects SET state = 'confirmed', receipt = ?2, settled_at = updated_at, revision = revision + 1 WHERE effect_id = ?1",
                params![rev.hex(), r#"{"kind":"review","id":77,"url":"https://x/77","state":"APPROVED"}"#],
            )
            .unwrap();
        core.store
            .conn()
            .execute(
                "UPDATE exec_effects SET state = 'failed', reason = 'provider_refused', detail = '422 stale', settled_at = updated_at, revision = revision + 1 WHERE effect_id = ?1",
                params![r1.hex()],
            )
            .unwrap();
    }
    // Retry r1 -> r2 supersedes r1.
    let _retry_guard = effects::scoped_retry_handler("review", Arc::new(ReviewRetryHandler)).await;
    let r1_rev = effects::get(h.shared.lock().store.conn(), r1).unwrap().unwrap().revision;
    let cmd = effects::EffectCommand {
        command_id: CommandId(cs::new_id()),
        action: "retry".into(),
        expected_revision: r1_rev,
        resolve_as: None,
        receipt: None,
        reason: None,
        block: None,
    };
    let _r2 = effects::apply_owner_command(&h.shared, r1, &cmd).unwrap().proposed.unwrap();
    h.shared.lock().review.attention.remove(key);

    // Now drive `on_effect` for the superseded Failed r1: it must NOT raise attention.
    let stale_view = crate::control::views::effect_view(h.shared.lock().store.conn(), r1).unwrap().unwrap();
    on_effect(&h.shared, &stale_view).await.unwrap();
    assert!(!h.shared.lock().review.attention.contains_key(key), "stale Failed reply hook must not raise attention: {:?}", h.shared.lock().review.attention.get(key));
}

/// While the head is settling (`Head::Settling`), `step_reviewing`
/// must keep any ledger-derived effect-failure attention instead of returning `None`
/// and letting `attend` clear it.
#[tokio::test]
async fn r3_n3_effect_failure_attention_preserved_while_head_settling() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r3-n3-settle-att", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    drive_to_awaiting_with_reply(&h, key, "v1").await;
    let p = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let rev = EffectId::parse(p["effect"].as_str().unwrap()).unwrap();
    {
        let core = h.shared.lock();
        core.store
            .conn()
            .execute(
                "UPDATE exec_effects SET state = 'failed', reason = 'provider_refused', detail = '422 line not in diff', settled_at = updated_at, revision = revision + 1 WHERE effect_id = ?1",
                params![rev.hex()],
            )
            .unwrap();
    }
    let view = crate::control::views::effect_view(h.shared.lock().store.conn(), rev).unwrap().unwrap();
    on_effect(&h.shared, &view).await.unwrap();
    assert!(h.shared.lock().review.attention.get(key).is_some_and(|a| a.text.contains("GitHub refused")));

    // Move e.head via saw_head to enter the settle window (`Head::Settling`).
    let head2 = "4444444444444444444444444444444444444444";
    rounds::saw_head(&h.shared, key, head2).unwrap();
    h.shared.lock().store.meta_set("review.paused", "0").unwrap();
    let cfg = crate::review::config(&h.shared).unwrap();
    watch::advance(&h.shared, &cfg).await;
    let after = h.shared.lock().review.attention.get(key).cloned();
    assert!(after.as_ref().is_some_and(|a| a.text.contains("GitHub refused")), "effect failure attention must stay during settle window: {after:?}");
}

/// Previewing a changed draft while round 1 already has a
/// Confirmed (hook-deferred) or Sending review_post must be refused, and if an
/// orphan Proposed review_post exists when `on_review_post(Confirmed)` runs,
/// the hook invalidates it as `NewerVersion` while preserving the confirmed
/// review's own reply.
#[tokio::test]
async fn r4_1_r2_preview_refused_after_confirmed_and_hook_invalidates_orphans() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r4-1-r2", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    let chk = drive_to_awaiting_with_reply(&h, key, "v1").await;
    let p1 = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let e1 = EffectId::parse(p1["effect"].as_str().unwrap()).unwrap();
    let r1 = EffectId::parse(p1["replies"][0].as_str().unwrap()).unwrap();
    {
        let core = h.shared.lock();
        core.store
            .conn()
            .execute(
                "UPDATE exec_effects SET state = 'confirmed', receipt = ?2, settled_at = updated_at, revision = revision + 1 WHERE effect_id = ?1",
                params![e1.hex(), r#"{"kind":"review","id":77,"url":"https://x/77","state":"COMMENTED"}"#],
            )
            .unwrap();
    }
    h.admit_verified(chk, h.w_hub, 1, 2, &sample_verified_json("v2", true));

    // 1. Preview while v1 is Confirmed (hook deferred) must be refused.
    let p2 = rounds::post(&h.shared, key, true, Asker::Owner, None).await;
    assert!(p2.is_err(), "preview must refuse when round already has a Confirmed review_post: {p2:?}");

    // 2. Even if an orphan Proposed v2 exists in round 1 (e.g. from a race),
    // `on_review_post(Confirmed)` for e1 invalidates it as NewerVersion and keeps r1 intact.
    let orphan_v2 = {
        let mut core = h.shared.lock();
        let at = core.clock.wall();
        let e1_row = effects::get(core.store.conn(), e1).unwrap().unwrap();
        let e1_payload = effects::payload_of(core.store.conn(), &e1_row.payload).unwrap();
        let v2_key = e1_row.op_key.replace(":v1", ":v2");
        let v2_payload = effects::bump_payload_version(&e1_row.op_key, &v2_key, &e1_payload).unwrap();
        core.commit(&[Who::Hub], |tx, s| {
            effects::propose_at(
                tx,
                s,
                &Proposal {
                    op_key: v2_key,
                    controller: "review",
                    docket: e1_row.docket.clone(),
                    run: e1_row.run_id,
                    repo: e1_row.repo.clone(),
                    target: e1_row.target.clone(),
                    payload: v2_payload,
                    parent: None,
                },
                &at,
            )
        })
        .unwrap()
        .0
    };
    let reg = crate::control::hooks::Registry::new();
    reg.register("review", Arc::new(ReviewEffectHook));
    reg.drive_unhandled(&h.shared).await.unwrap();

    let v2_row = effects::get(h.shared.lock().store.conn(), orphan_v2).unwrap().unwrap();
    assert_eq!(v2_row.state, EffectState::Invalidated, "Confirmed hook must invalidate orphan v2");
    assert_eq!(v2_row.reason, Some(ReasonCode::NewerVersion));
    let r1_row = effects::get(h.shared.lock().store.conn(), r1).unwrap().unwrap();
    assert_ne!(r1_row.state, EffectState::Invalidated, "Confirmed review's own reply must remain intact");
}

/// `invalidate_open_effects` walks every open review_post in
/// the round, not only `current_review_effect`, so a Confirmed v1 never hides
/// an open Proposed v2 sibling from `stand_down` / `dismiss`.
#[tokio::test]
async fn r4_1_r5_invalidate_open_effects_clears_open_sibling_alongside_confirmed() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r4-1-r5", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    drive_to_awaiting_with_reply(&h, key, "v1").await;
    let p1 = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let e1 = EffectId::parse(p1["effect"].as_str().unwrap()).unwrap();
    let orphan_v2 = {
        let mut core = h.shared.lock();
        core.store
            .conn()
            .execute(
                "UPDATE exec_effects SET state = 'confirmed', receipt = ?2, settled_at = updated_at, revision = revision + 1 WHERE effect_id = ?1",
                params![e1.hex(), r#"{"kind":"review","id":77,"url":"https://x/77","state":"COMMENTED"}"#],
            )
            .unwrap();
        let at = core.clock.wall();
        let e1_row = effects::get(core.store.conn(), e1).unwrap().unwrap();
        let e1_payload = effects::payload_of(core.store.conn(), &e1_row.payload).unwrap();
        let v2_key = e1_row.op_key.replace(":v1", ":v2");
        let v2_payload = effects::bump_payload_version(&e1_row.op_key, &v2_key, &e1_payload).unwrap();
        core.commit(&[Who::Hub], |tx, s| {
            effects::propose_at(
                tx,
                s,
                &Proposal {
                    op_key: v2_key,
                    controller: "review",
                    docket: e1_row.docket.clone(),
                    run: e1_row.run_id,
                    repo: e1_row.repo.clone(),
                    target: e1_row.target.clone(),
                    payload: v2_payload,
                    parent: None,
                },
                &at,
            )
        })
        .unwrap()
        .0
    };
    {
        let mut core = h.shared.lock();
        let mut pr = crate::review::get(&core, key).unwrap().unwrap();
        invalidate_open_effects(&mut core, &mut pr, ReasonCode::HeadMoved).unwrap();
    }
    let v2_row = effects::get(h.shared.lock().store.conn(), orphan_v2).unwrap().unwrap();
    assert_eq!(v2_row.state, EffectState::Invalidated, "invalidate_open_effects must invalidate open v2 even when v1 is Confirmed");
    assert_eq!(v2_row.reason, Some(ReasonCode::HeadMoved));
}

/// SQL LIKE wildcard `_` in a repo name (`acme/my_api` vs
/// `acme/my-api`) must never cause one repo's round effects to match another's.
#[tokio::test]
async fn r4_n1_like_wildcard_does_not_collide_underscore_and_hyphen_repos() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r4-n1-like", json!({}));
    let docket = {
        let mut core = h.shared.lock();
        let mut pr_hyphen = Pr::new("acme/my-api", 61);
        pr_hyphen.state = "reviewing".into();
        pr_hyphen.phase = Some("awaiting".into());
        pr_hyphen.round = 1;
        pr_hyphen.engine = Some("v2".into());
        pr_hyphen.round_head = Some(h.head1.clone());
        let d = crate::review::save(&mut core, &mut pr_hyphen).unwrap();

        let mut pr_under = Pr::new("acme/my_api", 61);
        pr_under.state = "reviewing".into();
        pr_under.phase = Some("awaiting".into());
        pr_under.round = 1;
        pr_under.engine = Some("v2".into());
        pr_under.round_head = Some(h.head1.clone());
        let _ = crate::review::save(&mut core, &mut pr_under).unwrap();
        d
    };

    // Propose and confirm a review_post and comment_reply for `acme/my-api#61`.
    let hyphen_post_id = {
        let mut core = h.shared.lock();
        let at = core.clock.wall();
        let op_key = format!("review:acme/my-api#61:r1:post:{}:v1", h.head1);
        let marker = format!("round=1 head={} v=1", h.head1);
        let payload = Payload::ReviewPost {
            repo: "acme/my-api".into(),
            pr: 61,
            head: GitOid::parse(&h.head1).unwrap(),
            marker: marker.clone(),
            review: json!({ "commit_id": h.head1, "event": "APPROVE", "body": format!("ok\n<!-- pr-review {marker} -->") }),
        };
        let pid = core
            .commit(&[Who::Hub], |tx, s| {
                effects::propose_at(
                    tx,
                    s,
                    &Proposal {
                        op_key,
                        controller: "review",
                        docket: docket.clone(),
                        run: None,
                        repo: "acme/my-api".into(),
                        target: "acme/my-api#61".into(),
                        payload,
                        parent: None,
                    },
                    &at,
                )
            })
            .unwrap()
            .0;
        let rop_key = "review:acme/my-api#61:r1:reply:9001:v1".to_string();
        let rpayload = Payload::CommentReply { repo: "acme/my-api".into(), pr: 61, reply_to: 9001, body: format!("ack\n\n{}", effect_marker(&rop_key)) };
        core.commit(&[Who::Hub], |tx, s| {
            effects::propose_at(
                tx,
                s,
                &Proposal {
                    op_key: rop_key,
                    controller: "review",
                    docket: docket.clone(),
                    run: None,
                    repo: "acme/my-api".into(),
                    target: "acme/my-api#61".into(),
                    payload: rpayload,
                    parent: Some(pid),
                },
                &at,
            )
        })
        .unwrap();
        core.store
            .conn()
            .execute(
                "UPDATE exec_effects SET state = 'confirmed', receipt = ?2, settled_at = updated_at, revision = revision + 1 WHERE effect_id = ?1",
                params![pid.hex(), r#"{"kind":"review","id":77,"url":"https://x/77","state":"APPROVED"}"#],
            )
            .unwrap();
        pid
    };

    let core = h.shared.lock();
    let pr_hyphen = crate::review::get(&core, "acme/my-api#61").unwrap().unwrap();
    let pr_under = crate::review::get(&core, "acme/my_api#61").unwrap().unwrap();
    assert_eq!(current_review_effect(core.store.conn(), &pr_hyphen).unwrap().map(|r| r.effect_id), Some(hyphen_post_id));
    assert!(current_review_effect(core.store.conn(), &pr_under).unwrap().is_none(), "acme/my_api#61 must not match acme/my-api#61's review_post through LIKE wildcard `_`");
    assert!(blocking_round_review_post(core.store.conn(), "acme/my_api", 61, 1).unwrap().is_none(), "blocking_round_review_post for acme/my_api#61 must not match acme/my-api#61");
    assert!(round_reply_effects(core.store.conn(), "acme/my_api", 61, 1).unwrap().is_empty(), "round_reply_effects for acme/my_api#61 must not match acme/my-api#61");
}

/// The final locked intake re-check in `v2::start` refuses and cancels
/// all submitted reviewer runs when `execution.control` flips between submit and
/// the final locked save block.
#[tokio::test]
async fn r4_n2_v22_start_final_locked_recheck_cancels_submitted_runs() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r4-n2-v22-final", json!({}));
    let key = "acme/api#61";
    let checkout = h.root.join("checkout");
    std::fs::write(
        h.root.join("wh-config/review.lua"),
        format!(
            "return {{ repos = {{ [\"acme/api\"] = {{ checkout = {:?} }} }}, reviewers = {{ {{ name = \"claude\", agent = \"claude\" }}, {{ name = \"codex\", agent = \"codex\" }} }}, checker = \"claude\", post = \"ask\", guides = {{ review = \"Review it.\" }} }}\n",
            checkout.display().to_string()
        ),
    )
    .unwrap();
    h.seed_pr(Some("v2"));
    prep(&h.shared, key).await.unwrap();

    let settings_path = h.root.join("wh-config/settings.json");
    let sp = settings_path.clone();
    let _hook = set_before_start_save_hook(key, move || {
        std::fs::write(&sp, r#"{"execution":{"control":"https://studio.example.ts.net"}}"#).unwrap();
    });

    let res = start(&h.shared, key).await;
    assert!(res.is_err(), "v2::start must refuse in final locked re-check when execution.control flipped mid-start");
    let core = h.shared.lock();
    let pr = crate::review::get(&core, key).unwrap().unwrap();
    assert_eq!(pr.state, "queued", "pr must remain queued when the final locked intake check refuses");
    let docket = crate::review::docket_of(&core, key).unwrap();
    let mut stmt = core.store.conn().prepare("SELECT run_id, status FROM exec_runs WHERE docket = ?1").unwrap();
    let runs: Vec<(String, String)> = stmt.query_map([&docket], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect();
    assert_eq!(runs.len(), 2, "two reviewer runs were submitted before the final locked check");
    for (rid, st) in runs {
        assert!(matches!(st.as_str(), "stopping" | "ended"), "submitted run {rid} must be canceled, got {st}");
    }
}

/// If `super::save` fails inside `v2::start`'s final locked
/// block, all already-submitted reviewer runs must be canceled rather than leaked.
#[tokio::test]
async fn r4_n3_start_save_failure_cancels_submitted_runs() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r4-n3-save-fail", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    prep(&h.shared, key).await.unwrap();

    let sh = h.shared.clone();
    let _hook = set_before_start_save_hook(key, move || {
        let core = sh.lock();
        core.store
            .conn()
            .execute_batch("CREATE TEMP TRIGGER fail_review_prs_update BEFORE UPDATE ON review_prs BEGIN SELECT RAISE(ABORT, 'simulated save failure'); END;")
            .unwrap();
    });

    let res = start(&h.shared, key).await;
    assert!(res.is_err(), "v2::start must return error when super::save fails");
    let core = h.shared.lock();
    let docket = crate::review::docket_of(&core, key).unwrap();
    let mut stmt = core.store.conn().prepare("SELECT run_id, status FROM exec_runs WHERE docket = ?1").unwrap();
    let runs: Vec<(String, String)> = stmt.query_map([&docket], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect();
    assert_eq!(runs.len(), 2, "two reviewer runs were submitted before save failed");
    for (rid, st) in runs {
        assert!(matches!(st.as_str(), "stopping" | "ended"), "submitted run {rid} must be canceled when super::save fails, got {st}");
    }
}

/// Neither `stand_down` (`HeadMoved`) nor `cleanup`
/// (`DocketClosed`) may invalidate the pending `Authorized` replies of a round's
/// `Confirmed` review post.
#[tokio::test]
async fn r5_1_s1_stand_down_and_cleanup_keep_confirmed_reviews_pending_replies() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    for mode in ["stand_down", "cleanup"] {
        let h = ReviewHarness::new(&format!("r5-1-s1-{mode}"), json!({}));
        let key = "acme/api#61";
        h.seed_pr(Some("v2"));
        drive_to_awaiting_with_reply(&h, key, "v1").await;
        let p1 = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
        let e1 = EffectId::parse(p1["effect"].as_str().unwrap()).unwrap();
        let r1 = EffectId::parse(p1["replies"][0].as_str().unwrap()).unwrap();
        let digest = p1["digest"].as_str().unwrap().to_string();
        rounds::post(&h.shared, key, false, Asker::Owner, Some(&digest)).await.unwrap();
        assert_eq!(effects::get(h.shared.lock().store.conn(), r1).unwrap().unwrap().state, EffectState::Authorized);
        {
            let core = h.shared.lock();
            core.store
                .conn()
                .execute(
                    "UPDATE exec_effects SET state = 'confirmed', receipt = ?2, settled_at = updated_at, revision = revision + 1 WHERE effect_id = ?1",
                    params![e1.hex(), r#"{"kind":"review","id":77,"url":"https://x/77","state":"COMMENTED"}"#],
                )
                .unwrap();
        }
        if mode == "stand_down" {
            let mut core = h.shared.lock();
            let mut pr = crate::review::get(&core, key).unwrap().unwrap();
            invalidate_open_effects(&mut core, &mut pr, ReasonCode::HeadMoved).unwrap();
        } else {
            cleanup(&h.shared, key).await.unwrap();
        }
        let r1_row = effects::get(h.shared.lock().store.conn(), r1).unwrap().unwrap();
        assert_eq!(r1_row.state, EffectState::Authorized, "{mode}: confirmed review's pending reply must stay Authorized (got {:?} / {:?})", r1_row.state, r1_row.reason);
    }
}

/// When `super::save` succeeds in `v2::start` and only the
/// subsequent `event("started")` fails, the already-saved runs must NOT be
/// canceled because the PR is now saved as `reviewing` with those runs.
#[tokio::test]
async fn r5_n1_start_event_failure_does_not_cancel_saved_runs() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r5-n1-event-fail", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    prep(&h.shared, key).await.unwrap();

    let sh = h.shared.clone();
    let _hook = set_before_start_save_hook(key, move || {
        let core = sh.lock();
        let obs_before: i64 = core.store.conn().query_row("SELECT count(*) FROM entries WHERE kind = 'observed'", [], |r| r.get(0)).unwrap();
        let sql = format!(
            "CREATE TEMP TRIGGER fail_started_entry BEFORE INSERT ON entries WHEN NEW.kind = 'observed' AND (SELECT count(*) FROM entries WHERE kind = 'observed') > {obs_before} AND NOT EXISTS (SELECT 1 FROM exec_runs WHERE status IN ('stopping', 'ended')) BEGIN SELECT RAISE(ABORT, 'simulated event failure'); END;"
        );
        core.store.conn().execute_batch(&sql).unwrap();
    });

    let res = start(&h.shared, key).await;
    assert!(res.is_err(), "v2::start must report the event error");
    let core = h.shared.lock();
    let pr = crate::review::get(&core, key).unwrap().unwrap();
    assert_eq!(pr.state, "reviewing", "super::save already committed reviewing state");
    let docket = crate::review::docket_of(&core, key).unwrap();
    let mut stmt = core.store.conn().prepare("SELECT run_id, status FROM exec_runs WHERE docket = ?1").unwrap();
    let runs: Vec<(String, String)> = stmt.query_map([&docket], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect();
    assert_eq!(runs.len(), 2);
    for (rid, st) in runs {
        assert!(!matches!(st.as_str(), "stopping" | "ended"), "saved reviewing run {rid} must not be canceled when only event() failed, got {st}");
    }
}

/// `dismiss` calls `invalidate_open_effects` unconditionally
/// (except when confirmed), so an open Proposed sibling at an earlier head is
/// invalidated even when `current_review_effect` at the current head is Failed.
#[tokio::test]
async fn r5_n3_dismiss_invalidates_open_sibling_when_current_effect_failed() {
    let _env_lock = crate::settings::ENV_LOCK.lock().await;
    let h = ReviewHarness::new("r5-n3-dismiss", json!({}));
    let key = "acme/api#61";
    h.seed_pr(Some("v2"));
    drive_to_awaiting_with_reply(&h, key, "v1").await;
    let p1 = rounds::post(&h.shared, key, true, Asker::Owner, None).await.unwrap();
    let e1 = EffectId::parse(p1["effect"].as_str().unwrap()).unwrap();

    // Advance round_head to head2 and create a Failed review_post at head2 so
    // `current_review_effect` resolves to the Failed head2 row while e1 (head1)
    // is still Proposed.
    let head2 = "5555555555555555555555555555555555555555";
    {
        let mut core = h.shared.lock();
        let at = core.clock.wall();
        let docket = crate::review::docket_of(&core, key).unwrap();
        let op2 = format!("review:acme/api#61:r1:post:{head2}:v1");
        let marker2 = format!("round=1 head={head2} v=1");
        let payload2 = Payload::ReviewPost {
            repo: "acme/api".into(),
            pr: 61,
            head: GitOid::parse(head2).unwrap(),
            marker: marker2.clone(),
            review: json!({ "commit_id": head2, "event": "APPROVE", "body": format!("ok\n<!-- pr-review {marker2} -->") }),
        };
        let e2 = core
            .commit(&[Who::Hub], |tx, s| {
                effects::propose_at(
                    tx,
                    s,
                    &Proposal { op_key: op2, controller: "review", docket, run: None, repo: "acme/api".into(), target: "acme/api#61".into(), payload: payload2, parent: None },
                    &at,
                )
            })
            .unwrap()
            .0;
        core.store
            .conn()
            .execute(
                "UPDATE exec_effects SET state = 'failed', reason = 'provider_refused', detail = '422', settled_at = updated_at, revision = revision + 1 WHERE effect_id = ?1",
                params![e2.hex()],
            )
            .unwrap();
        let mut pr = crate::review::get(&core, key).unwrap().unwrap();
        pr.round_head = Some(head2.into());
        pr.head = Some(head2.into());
        crate::review::save(&mut core, &mut pr).unwrap();
    }

    dismiss(&h.shared, key).await.unwrap();
    let e1_row = effects::get(h.shared.lock().store.conn(), e1).unwrap().unwrap();
    assert_eq!(e1_row.state, EffectState::Invalidated, "dismiss must invalidate open e1 even when current head2 effect is Failed");
    assert_eq!(e1_row.reason, Some(ReasonCode::StoodDown));
}

trait WorkspaceOidExt {
    fn head_oid(&self) -> Option<GitOid>;
}

impl WorkspaceOidExt for WorkspaceSpec {
    fn head_oid(&self) -> Option<GitOid> {
        match self {
            WorkspaceSpec::Git { head, .. } => Some(head.clone()),
            _ => None,
        }
    }
}
