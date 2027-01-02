//! M4 workspace proofs (T13 among them): inputs, blind clones, full and thin
//! bundles, A3b, writable lineages and their states, checkpoint
//! pack/cut/verify/restore (including `m4/checkpoint.json` byte-for-byte
//! parity), blob GC, all blocked handoffs,
//! blob routes & quotas & grace window & Range & chunked uploads, results
//! (`m4/results.json`, `wj_results`, `finish`, A19 & A19t outcomes, A19t wait),
//! Settle beyond embedded, Refresh, feature gating & replay, kill points
//! (`checkpoint.cut`, `results.admit`, `lineage.move`), parked lineage row 11,
//! old home return after failed restore, and `lineage_seq` pointer ordering.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command as ProcCommand;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use base64::Engine as _;
use rusqlite::params;
use serde_json::json;

use super::accept::{self, Submission};
use super::admit::{self, Disposition};
use super::agent_tx::{self, TrackerEnd};
use super::bundles::{self, Settings as BundleSettings};
use super::checkpoints;
use super::dispatch::{self, Submitter};
use super::lineages::{self, AcceptLoss, MoveReq, RestoreBranchReq};
use super::results;
use super::store::{self as cs, Policy};
use super::worker_api::tests::{Caller, hub, laptop_key, send};
use crate::clock::{Clock, FakeClock};
use crate::execution::codes::{ErrorCode, Outcome, ReasonCode};
use crate::execution::ids::{AttemptRef, BootId, CommandId, ControlId, Digest, EventId, GitOid, OfferId, RequestId, RunId, WorkerId};
use crate::execution::receipt::{RECEIPT_PAYLOAD_TYPE, Receipt, ReceiptClass};
use crate::execution::spec::{AgentApp, AgentProfile, IsolationMode, Marker, Placement, Priority, Resources, ResultSpec, RoleKind, RoleSpec, RunSpec, Target, WorkspaceSpec};
use crate::execution::state::{AttemptPhase, Desired, RunStatus};
use crate::execution::transition::{self as tr, Actor, AttemptKind, Event};
use crate::execution::views::LineageState;
use crate::execution::wire::{self, Command, EventBody, FileRef, InputRef, Lane, Principal, Stream, Welcome, WireCommand, WireEvent, WorkspaceDisposition};
use crate::execution::worker::{Capabilities, CreateIdempotency, Grant, InputCaps, Limits, ProtocolRange, TrustClass, WorkspaceCaps};
use crate::execution::workspace::{Checkpoint, CodeSource, ExcludeWhy, FileChange, tree_digest};
use crate::hub::{Core, Shared, Who};
use crate::record::keys::Key;
use crate::scheduler::{self, Demand, Fair, ProjectKey};
use crate::worker::checkpoint as wcp;
use crate::worker::journal::{Journal, random_id};
use crate::worker::observe::Later;
use crate::worker::results as wres;
use crate::worker::rex::RexAdapter;
use crate::worker::workspace::{self as wws, Settings as WsConfig};
use crate::worker::{self, Worker};

// ---- Hermetic git & stand-in worker helpers -----------------------------------------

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

fn git_in(dir: &Path, env: &[(String, String)], args: &[&str]) -> String {
    let mut cmd = ProcCommand::new("git");
    cmd.arg("-C").arg(dir).args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"]).args(args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("git ran");
    assert!(out.status.success(), "git {args:?} in {} failed: {}", dir.display(), String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct GitFixture {
    _dir: crate::hub::TestDir,
    root: PathBuf,
    origin: PathBuf,
    clone: PathBuf,
    env: Vec<(String, String)>,
    c1: GitOid,
    c2: GitOid,
}

impl GitFixture {
    fn new(tag: &str) -> Self {
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-m4c-{tag}-{}", random_id().short())));
        let _ = std::fs::remove_dir_all(&dir.0);
        let root = dir.0.clone();
        let home = root.join("home");
        let origin = root.join("acme/api.git");
        let clone = root.join("clone");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&origin).unwrap();
        let env = hermetic_env(&home);

        git_in(&origin, &env, &["init", "--bare", "-b", "main"]);
        let mut init = ProcCommand::new("git");
        init.args(["clone", origin.to_str().unwrap(), clone.to_str().unwrap()]);
        for (k, v) in &env {
            init.env(k, v);
        }
        assert!(init.output().unwrap().status.success());

        // Commit 1: base tree with README.md, docs/old.md, scripts/run.sh (0644), src/lib.rs, link -> README.md.
        std::fs::create_dir_all(clone.join("docs")).unwrap();
        std::fs::create_dir_all(clone.join("scripts")).unwrap();
        std::fs::create_dir_all(clone.join("src")).unwrap();
        std::fs::write(clone.join("README.md"), "# api\n").unwrap();
        std::fs::write(clone.join("docs/old.md"), "old\n").unwrap();
        std::fs::write(clone.join("scripts/run.sh"), "#!/bin/sh\necho run\n").unwrap();
        std::fs::write(clone.join("src/lib.rs"), "pub fn retry() -> u32 {\n    0\n}\n").unwrap();
        std::os::unix::fs::symlink("README.md", clone.join("link")).unwrap();
        git_in(&clone, &env, &["add", "."]);
        git_in(&clone, &env, &["commit", "-m", "initial"]);
        let c1 = GitOid::parse(&git_in(&clone, &env, &["rev-parse", "HEAD"])).unwrap();
        git_in(&origin, &env, &["fetch", clone.to_str().unwrap(), "HEAD:refs/heads/main"]);
        git_in(&clone, &env, &["fetch", "origin"]);

        // Commit 2: second commit on main.
        std::fs::write(clone.join("src/lib.rs"), "pub fn retry() -> u32 {\n    1\n}\n").unwrap();
        git_in(&clone, &env, &["add", "src/lib.rs"]);
        git_in(&clone, &env, &["commit", "-m", "retry 1"]);
        let c2 = GitOid::parse(&git_in(&clone, &env, &["rev-parse", "HEAD"])).unwrap();
        git_in(&origin, &env, &["fetch", clone.to_str().unwrap(), "HEAD:refs/heads/main"]);
        git_in(&clone, &env, &["fetch", "origin"]);

        GitFixture { _dir: dir, root, origin, clone, env, c1, c2 }
    }

    fn bundle_settings(&self) -> BundleSettings {
        let mut clones = BTreeMap::new();
        clones.insert("acme/api".to_string(), self.clone.clone());
        BundleSettings { git: PathBuf::from("git"), env: self.env.clone(), clones: Some(clones), ..BundleSettings::default() }
    }
}

fn standin_worker(root: &Path, name: &str, clone_for_api: Option<PathBuf>, env: Vec<(String, String)>, shared: &Shared) -> Worker {
    let dir = root.join(format!("worker-{name}"));
    let mut settings = worker::Settings::new(PathBuf::from("/bin/wh"), dir.join("w.sock"));
    settings.workspace = WsConfig {
        git: PathBuf::from("git"),
        env,
        clones: clone_for_api.map(|p| {
            let mut m = BTreeMap::new();
            m.insert("acme/api".to_string(), p);
            m
        }),
        ..WsConfig::default()
    };
    let w = Worker::open(&dir, settings, Arc::new(Later::default()), RexAdapter::open(Default::default())).unwrap();
    w.set_blobs(Arc::new(TestHubBlobs(shared.clone())));
    w
}

/// Stand-in `worker::Blobs` backed directly by a test hub's SQLite blob store.
struct TestHubBlobs(Shared);

impl worker::Blobs for TestHubBlobs {
    fn get_blob(&self, _attempt: AttemptRef, digest: &Digest) -> anyhow::Result<Vec<u8>> {
        let core = self.0.lock();
        let bytes = core.store.blob(digest.hex())?.ok_or_else(|| anyhow::anyhow!("blob {digest} not found"))?;
        Ok(bytes)
    }

    fn put_blob(&self, _attempt: AttemptRef, digest: &Digest, _purpose: &str, bytes: &[u8]) -> anyhow::Result<()> {
        let mut core = self.0.lock();
        let at = core.clock.wall();
        core.store.write(|tx| tx.put_blob(digest.hex(), bytes, &at))?;
        Ok(())
    }

    fn put_lineage_blob(&self, _lineage: &str, _generation: u32, _head: &str, digest: &Digest, bytes: &[u8]) -> anyhow::Result<()> {
        let mut core = self.0.lock();
        let at = core.clock.wall();
        core.store.write(|tx| tx.put_blob(digest.hex(), bytes, &at))?;
        Ok(())
    }
}

fn wire_event(stream: Stream, seq: u64, body: &EventBody) -> WireEvent {
    let bytes = serde_json::to_string(body).unwrap();
    let digest = Digest::of(bytes.as_bytes());
    WireEvent { stream, seq, event: EventId(random_id()), lane: Lane::Run, digest, bytes }
}

fn wire_cmd(seq: u64, lane: Lane, attempt: Option<AttemptRef>, body: Command) -> WireCommand {
    WireCommand { cmd_seq: seq, command: CommandId(random_id()), lane, attempt, expected_revision: None, body }
}

fn full_features() -> BTreeSet<String> {
    ["activation.exec_gate", "inputs.v1", "results.v1", "checkpoints.v1", "refresh.v1", "lineages.v1", "finish.v1"].into_iter().map(String::from).collect()
}

fn register_worker_caps(core: &mut Core, label: &str, key: &Key, repos: BTreeSet<String>, modes: BTreeSet<IsolationMode>, bundles: bool, features: BTreeSet<String>) -> WorkerId {
    register_worker_with_id(core, WorkerId(cs::new_id()), label, key, repos, modes, bundles, features)
}

#[allow(clippy::too_many_arguments)]
fn register_worker_with_id(
    core: &mut Core,
    w: WorkerId,
    label: &str,
    key: &Key,
    repos: BTreeSet<String>,
    modes: BTreeSet<IsolationMode>,
    bundles: bool,
    features: BTreeSet<String>,
) -> WorkerId {
    let at = core.clock.wall();
    let caps = Capabilities {
        protocol: ProtocolRange { major: wire::PROTOCOL_MAJOR, minor_min: 0, minor_max: wire::PROTOCOL_MINOR },
        features: features.clone(),
        os: "macos".into(),
        arch: "aarch64".into(),
        runtimes: vec![crate::execution::worker::RuntimeCap {
            kind: crate::execution::worker::RuntimeKind::Rex,
            instance: format!("rex-{label}"),
            boot: format!("boot-{label}"),
            version: "1".into(),
            create_idempotency: CreateIdempotency::ServerLifetime,
            coverage: true,
            input: InputCaps { readiness: true, paste: true, keys: true, answers: vec![] },
        }],
        agents: vec![crate::execution::worker::AgentCap { app: AgentApp::ClaudeCode, version: None, hooks: true, models: vec![] }],
        tools: BTreeSet::new(),
        workspace: WorkspaceCaps { folder: true, modes, local_clone: !repos.is_empty(), bundles, repos },
        limits: Limits { slots: 4, disk_free_mb: 32_768, max_bundle_mb: if bundles { 1024 } else { 0 } },
        ephemeral: false,
    };
    let grant = Grant {
        revision: 1,
        projects: ["*".to_string()].into(),
        roles: [RoleKind::Agent, RoleKind::Reviewer, RoleKind::Checker, RoleKind::Builder, RoleKind::Helper].into(),
        pools: BTreeSet::new(),
        max_slots: 4,
        trust: TrustClass::Owner,
        labels: BTreeSet::new(),
    };
    let c = core.store.conn();
    c.execute(
        "INSERT INTO exec_workers (worker_id, kind, label, state, enrollment, key, grant_json, capabilities, minor, features, created_at, updated_at)
         VALUES (?1, 'host', ?2, 'active', 1, ?3, ?4, ?5, 1, ?6, ?7, ?7)",
        params![w.hex(), label, key.keyid(), serde_json::to_string(&grant).unwrap(), serde_json::to_string(&caps).unwrap(), serde_json::to_string(&features).unwrap(), at],
    )
    .unwrap();
    w
}

fn accept_git_run(core: &mut Core, docket: &str, mode: IsolationMode, head: &GitOid, base: Option<GitOid>, lineage: Option<String>, policy: Policy) -> RunId {
    let spec = RunSpec {
        v: 1,
        target: Target::Docket { docket: docket.into() },
        role: RoleSpec { kind: RoleKind::Builder, instance: None, label: Some("builder".into()), round: None },
        agent: AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
        prompt: None,
        workspace: WorkspaceSpec::Git { repo: "acme/api".into(), base, head: head.clone(), mode, lineage },
        placement: Placement::Auto { requires: BTreeSet::new() },
        resources: Resources { slots: 1 },
        priority: Priority::Normal,
        title: None,
    };
    let sub = Submission { principal: "owner".into(), request_id: RequestId(cs::new_id()), spec, supersede: None, origin: "api".into(), policy };
    accept::submit_in(core, &sub).unwrap().run
}

fn open_docket(core: &mut Core) -> String {
    core.open(&Who::Owner, "M4-C test docket", json!({ "protocol": "agent" })).unwrap()
}

fn sign_receipt(key: &Key, control: ControlId, worker: WorkerId, attempt: AttemptRef, outcome: Outcome, reason: ReasonCode) -> String {
    let r = Receipt {
        v: 1,
        class: ReceiptClass::Worker,
        control,
        worker,
        enrollment: 1,
        boot: BootId(cs::new_id()),
        attempt,
        binding: None,
        outcome,
        reason,
        exit: Some(0),
        events_through: 0,
        workspace: WorkspaceDisposition::Kept,
        outputs: vec![],
        at: crate::time::now_ms(),
    };
    let payload = serde_json::to_vec(&r).unwrap();
    let env = crate::record::Envelope::sign_as(RECEIPT_PAYLOAD_TYPE, &payload, key);
    serde_json::to_string(&env).unwrap()
}

// ---- Test 1: m4/checkpoint.json byte-for-byte tar, tree digest & ustar_split filter ----

#[test]
fn m4_checkpoint_fixture_tar_and_tree_digest_match_byte_for_byte() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/execution/v1/m4/checkpoint.json");
    let f: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();

    // 1. Reproduce the 4096-byte ustar tar byte for byte with `worker::checkpoint::pack`.
    let files: BTreeMap<String, (u32, String)> = f["files_after_restore"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| (x["path"].as_str().unwrap().to_string(), (x["mode"].as_u64().unwrap() as u32, x["content"].as_str().unwrap().to_string())))
        .collect();
    let tar_entries: Vec<(&str, u32, &[u8])> = f["tar"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            let p = e["path"].as_str().unwrap();
            let (mode, content) = &files[p];
            (p, *mode, content.as_bytes())
        })
        .collect();
    let tar_bytes = wcp::pack(tar_entries).unwrap();
    let expected_tar = base64::engine::general_purpose::STANDARD.decode(f["tar"]["base64"].as_str().unwrap()).unwrap();
    assert_eq!(tar_bytes.len(), 4096);
    assert_eq!(tar_bytes, expected_tar, "worker::checkpoint::pack must match m4/checkpoint.json byte for byte");
    assert_eq!(Digest::of(&tar_bytes).as_str(), f["tar"]["digest"].as_str().unwrap());

    // 2. Verify `tree_digest` matches `m4/checkpoint.json`'s `tree`.
    let tree_items: Vec<(u32, Digest, &str)> = f["files_after_restore"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| (x["mode"].as_u64().unwrap() as u32, Digest::parse(x["digest"].as_str().unwrap()).unwrap(), x["path"].as_str().unwrap()))
        .collect();
    let computed_tree = tree_digest(tree_items.iter().map(|(m, d, p)| (*m, d, *p)));
    assert_eq!(computed_tree.as_str(), f["tree"].as_str().unwrap());

    // 3. Verify `ustar_split` filter excludes an unsplittable path (>100-byte filename) as `oversized`.
    let git = GitFixture::new("ustar-split");
    let unsplittable = "a".repeat(120);
    std::fs::write(git.clone.join(&unsplittable), "long filename\n").unwrap();
    let scanned = wcp::scan_worktree(&git.clone, Path::new("git"), &git.env, &git.c2).unwrap();
    assert!(scanned.excluded.iter().any(|e| e.path == unsplittable && e.why == ExcludeWhy::Oversized), "unsplittable path must be excluded as oversized: {:?}", scanned.excluded);
    assert!(!scanned.write_bytes.contains_key(&unsplittable));
    // Packing remaining writes succeeds without error.
    let _ = wcp::pack(scanned.write_bytes.iter().map(|(p, (m, b))| (p.as_str(), *m, b.as_slice()))).unwrap();
}

// ---- Test 2: blind clone, full & thin bundles, missing prereq, A3b ---------------------

#[tokio::test]
async fn m4_blind_clone_and_isolated_from_full_and_thin_bundles_with_real_git() {
    let git = GitFixture::new("modes");
    let shared = hub();
    let control = cs::control_id(shared.lock().store.conn()).unwrap();
    let w_with_clone = standin_worker(&git.root, "with-clone", Some(git.clone.clone()), git.env.clone(), &shared);
    let w_empty = standin_worker(&git.root, "empty", None, git.env.clone(), &shared);
    let bsettings = git.bundle_settings();

    // 1. `blind` clone from local clone (`git clone --shared`).
    let a_blind = AttemptRef { run: RunId(random_id()), n: 1 };
    let offer_blind = OfferId(random_id());
    let ws_blind = WorkspaceSpec::Git { repo: "acme/api".into(), base: Some(git.c1.clone()), head: git.c2.clone(), mode: IsolationMode::Blind, lineage: None };
    let key_blind = crate::execution::workspace::WorkspaceKey(dispatch::workspace_key(&ws_blind, w_with_clone.worker, a_blind));
    w_with_clone
        .apply(
            control,
            &wire_cmd(
                1,
                Lane::Run,
                Some(a_blind),
                Command::Offer(wire::Offer {
                    offer: offer_blind,
                    attempt: a_blind,
                    spec_digest: Digest::of(b"blind"),
                    docket: "D-1".into(),
                    role: RoleSpec { kind: RoleKind::Reviewer, instance: None, label: None, round: None },
                    agent: AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
                    workspace: ws_blind,
                    workspace_key: key_blind,
                    resources: Resources { slots: 1 },
                    ttl_ms: 60_000,
                }),
            ),
        )
        .await
        .unwrap();
    w_with_clone
        .apply(
            control,
            &wire_cmd(
                2,
                Lane::Run,
                Some(a_blind),
                Command::Prepare(wire::Prepare {
                    offer: offer_blind,
                    attempt: a_blind,
                    source: Some(CodeSource::LocalClone { repo: "acme/api".into() }),
                    inputs: vec![],
                    lease_ms: 60_000,
                    checkpoint: None,
                    lineage_generation: None,
                    offer_context: None,
                }),
            ),
        )
        .await
        .unwrap();
    let blind_path = wait_prepared(&w_with_clone, control, a_blind).await;
    assert!(Path::new(&blind_path).join(".git").is_dir(), "blind workspace must have its own .git directory");
    let wt_list = git_in(&git.clone, &git.env, &["worktree", "list", "--porcelain"]);
    assert!(!wt_list.contains(&blind_path), "blind clone must not appear in the source clone's worktree list");
    // Settle removes blind clone.
    w_with_clone
        .apply(
            control,
            &wire_cmd(3, Lane::Run, Some(a_blind), Command::Settle(wire::Settle { attempt: a_blind, outcome: Outcome::Exited, reason: ReasonCode::PaneClosed, workspace: None })),
        )
        .await
        .unwrap();
    wws::sweep(&w_with_clone, &FakeClock::at(&crate::time::now_ms())).await.unwrap();
    assert!(!Path::new(&blind_path).exists(), "blind clone cleaned up on settle");

    // 2. `isolated` from FULL bundle on an empty worker (no local clone).
    let full_src = bundles::make_with(&shared, &bsettings, "acme/api", None, &git.c2, true, "refs/wh/head").await.unwrap();
    assert!(matches!(&full_src, CodeSource::Bundle { base: None, .. }));
    let a_full = AttemptRef { run: RunId(random_id()), n: 1 };
    let offer_full = OfferId(random_id());
    let ws_iso = WorkspaceSpec::Git { repo: "acme/api".into(), base: Some(git.c1.clone()), head: git.c2.clone(), mode: IsolationMode::Isolated, lineage: None };
    let key_full = crate::execution::workspace::WorkspaceKey(dispatch::workspace_key(&ws_iso, w_empty.worker, a_full));
    w_empty
        .apply(
            control,
            &wire_cmd(
                1,
                Lane::Run,
                Some(a_full),
                Command::Offer(wire::Offer {
                    offer: offer_full,
                    attempt: a_full,
                    spec_digest: Digest::of(b"full"),
                    docket: "D-2".into(),
                    role: RoleSpec { kind: RoleKind::Reviewer, instance: None, label: None, round: None },
                    agent: AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
                    workspace: ws_iso.clone(),
                    workspace_key: key_full,
                    resources: Resources { slots: 1 },
                    ttl_ms: 60_000,
                }),
            ),
        )
        .await
        .unwrap();
    w_empty
        .apply(
            control,
            &wire_cmd(
                2,
                Lane::Run,
                Some(a_full),
                Command::Prepare(wire::Prepare {
                    offer: offer_full,
                    attempt: a_full,
                    source: Some(full_src),
                    inputs: vec![],
                    lease_ms: 60_000,
                    checkpoint: None,
                    lineage_generation: None,
                    offer_context: None,
                }),
            ),
        )
        .await
        .unwrap();
    let full_path = wait_prepared(&w_empty, control, a_full).await;
    assert_eq!(git_in(Path::new(&full_path), &git.env, &["rev-parse", "HEAD"]), git.c2.as_str());

    // 3. `isolated` from THIN bundle on a worker whose clone has `c1`.
    let thin_src = bundles::make_with(&shared, &bsettings, "acme/api", Some(&git.c1), &git.c2, false, "refs/wh/head").await.unwrap();
    assert!(matches!(&thin_src, CodeSource::Bundle { base: Some(_), .. }));
    let a_thin = AttemptRef { run: RunId(random_id()), n: 1 };
    let offer_thin = OfferId(random_id());
    let key_thin = crate::execution::workspace::WorkspaceKey(dispatch::workspace_key(&ws_iso, w_with_clone.worker, a_thin));
    w_with_clone
        .apply(
            control,
            &wire_cmd(
                4,
                Lane::Run,
                Some(a_thin),
                Command::Offer(wire::Offer {
                    offer: offer_thin,
                    attempt: a_thin,
                    spec_digest: Digest::of(b"thin"),
                    docket: "D-3".into(),
                    role: RoleSpec { kind: RoleKind::Reviewer, instance: None, label: None, round: None },
                    agent: AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
                    workspace: ws_iso.clone(),
                    workspace_key: key_thin,
                    resources: Resources { slots: 1 },
                    ttl_ms: 60_000,
                }),
            ),
        )
        .await
        .unwrap();
    w_with_clone
        .apply(
            control,
            &wire_cmd(
                5,
                Lane::Run,
                Some(a_thin),
                Command::Prepare(wire::Prepare {
                    offer: offer_thin,
                    attempt: a_thin,
                    source: Some(thin_src.clone()),
                    inputs: vec![],
                    lease_ms: 60_000,
                    checkpoint: None,
                    lineage_generation: None,
                    offer_context: None,
                }),
            ),
        )
        .await
        .unwrap();
    let thin_path = wait_prepared(&w_with_clone, control, a_thin).await;
    assert_eq!(git_in(Path::new(&thin_path), &git.env, &["rev-parse", "HEAD"]), git.c2.as_str());

    // 4. Thin bundle missing prerequisite on empty worker -> `RevisionUnavailable` (NOT permanent!).
    let a_miss = AttemptRef { run: RunId(random_id()), n: 1 };
    let offer_miss = OfferId(random_id());
    let key_miss = crate::execution::workspace::WorkspaceKey(dispatch::workspace_key(&ws_iso, w_empty.worker, a_miss));
    // Use a separate repo name so w_empty's bundle cache from test #2 doesn't have c1!
    let ws_miss = WorkspaceSpec::Git { repo: "acme/other".into(), base: Some(git.c1.clone()), head: git.c2.clone(), mode: IsolationMode::Isolated, lineage: None };
    let key_miss2 = crate::execution::workspace::WorkspaceKey(dispatch::workspace_key(&ws_miss, w_empty.worker, a_miss));
    let _ = key_miss;
    w_empty
        .apply(
            control,
            &wire_cmd(
                3,
                Lane::Run,
                Some(a_miss),
                Command::Offer(wire::Offer {
                    offer: offer_miss,
                    attempt: a_miss,
                    spec_digest: Digest::of(b"miss"),
                    docket: "D-4".into(),
                    role: RoleSpec { kind: RoleKind::Reviewer, instance: None, label: None, round: None },
                    agent: AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
                    workspace: ws_miss,
                    workspace_key: key_miss2,
                    resources: Resources { slots: 1 },
                    ttl_ms: 60_000,
                }),
            ),
        )
        .await
        .unwrap();
    w_empty
        .apply(
            control,
            &wire_cmd(
                4,
                Lane::Run,
                Some(a_miss),
                Command::Prepare(wire::Prepare {
                    offer: offer_miss,
                    attempt: a_miss,
                    source: Some(thin_src),
                    inputs: vec![],
                    lease_ms: 60_000,
                    checkpoint: None,
                    lineage_generation: None,
                    offer_context: None,
                }),
            ),
        )
        .await
        .unwrap();
    let (reason, permanent) = wait_prepare_failed(&w_empty, control, a_miss).await;
    assert_eq!((reason, permanent), (ReasonCode::RevisionUnavailable, false), "missing thin bundle prerequisite must be retryable revision_unavailable");

    // 5. A3b: when bundle creation fails, attempt ends NotStarted/BundleFailed, requeued counted, ReleaseOffer queued, off-record.
    let (run_id, me_a3b, docket) = {
        let mut core = shared.lock();
        let docket = open_docket(&mut core);
        let k = Key::generate_ed25519("test");
        let wid = register_worker_caps(&mut core, "w-a3b", &k, BTreeSet::new(), [IsolationMode::Isolated].into(), true, full_features());
        let bad_oid = GitOid::parse("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef").unwrap();
        let run_id = accept_git_run(&mut core, &docket, IsolationMode::Isolated, &bad_oid, None, None, Policy::default());
        let me = AttemptRef { run: run_id, n: 1 };
        let at = core.clock.wall();
        let offer = OfferId(cs::new_id());
        let c = core.store.conn();
        cs::insert_attempt(
            c,
            &cs::NewAttempt {
                run_id,
                n: 1,
                worker_id: wid,
                kind: AttemptKind::Remote,
                phase: AttemptPhase::Reserved,
                offer_id: Some(offer),
                workspace_key: Some(&format!("git:acme/api:isolated:{me}")),
                placement: None,
                at: &at,
            },
        )
        .unwrap();
        cs::allocate(c, me, &cs::slot_class(wid), 1, "claimed", &at).unwrap();
        c.execute("UPDATE exec_runs SET status = 'placing', current_n = 1 WHERE run_id = ?1", [run_id.hex()]).unwrap();
        (run_id, me, docket)
    };
    let make_err = bundles::make_with(&shared, &bsettings, "acme/api", None, &GitOid::parse("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef").unwrap(), true, "refs/wh/head").await;
    assert!(make_err.is_err());
    {
        let mut core = shared.lock();
        let before_entries = core.store.entries(&docket).unwrap().len();
        assert!(bundles::fail_a3b(&mut core, me_a3b, "missing commit").unwrap());
        let c = core.store.conn();
        let a = cs::attempt(c, me_a3b).unwrap().unwrap();
        assert_eq!((a.phase, a.outcome, a.end_reason), (AttemptPhase::Ended, Some(Outcome::NotStarted), Some(ReasonCode::BundleFailed)));
        let r = cs::run(c, run_id).unwrap().unwrap();
        assert_eq!((r.status, r.requeues), (RunStatus::Queued, 1));
        assert_eq!(r.queue.as_ref().map(|q| q.code), Some(ReasonCode::BundleFailed));
        assert_eq!(cs::charged(c, &cs::slot_class(a.worker_id.unwrap())).unwrap(), 0);
        let rel_offer: bool = c
            .query_row("SELECT EXISTS (SELECT 1 FROM exec_outbox WHERE run_id = ?1 AND n = 1 AND body LIKE '%\"type\":\"release_offer\"%')", [run_id.hex()], |x| x.get(0))
            .unwrap();
        assert!(rel_offer, "A3b queues ReleaseOffer");
        assert_eq!(core.store.entries(&docket).unwrap().len(), before_entries, "A3b stays off-record when requeued");
    }
}

// ---- Test 3: Prepare.inputs valid purposes & invalid refused A6r -----------------------

#[tokio::test]
async fn m4_inputs_valid_purposes_and_invalid_refused_a6r() {
    let git = GitFixture::new("inputs");
    let shared = hub();
    let control = cs::control_id(shared.lock().store.conn()).unwrap();
    let w = standin_worker(&git.root, "inputs", Some(git.clone.clone()), git.env.clone(), &shared);
    set_worker_features(&w, control, full_features());

    // Store one blob per valid purpose.
    let purposes = ["image", "brief", "file", "context", "draft", "snapshot"];
    let mut inputs = Vec::new();
    {
        let mut core = shared.lock();
        let at = core.clock.wall();
        core.store
            .write(|tx| {
                for p in purposes {
                    let content = format!("content for {p}\n");
                    let d = Digest::of(content.as_bytes());
                    tx.put_blob(d.hex(), content.as_bytes(), &at)?;
                    inputs.push(InputRef { digest: d, bytes: content.len() as u64, name: format!("{p}.txt"), purpose: p.into() });
                }
                Ok(())
            })
            .unwrap();
    }
    let a = AttemptRef { run: RunId(random_id()), n: 1 };
    let offer = OfferId(random_id());
    let ws = WorkspaceSpec::Git { repo: "acme/api".into(), base: Some(git.c1.clone()), head: git.c2.clone(), mode: IsolationMode::Isolated, lineage: None };
    let key = crate::execution::workspace::WorkspaceKey(dispatch::workspace_key(&ws, w.worker, a));
    w.apply(
        control,
        &wire_cmd(
            1,
            Lane::Run,
            Some(a),
            Command::Offer(wire::Offer {
                offer,
                attempt: a,
                spec_digest: Digest::of(b"in"),
                docket: "D-10".into(),
                role: RoleSpec { kind: RoleKind::Checker, instance: None, label: None, round: None },
                agent: AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
                workspace: ws.clone(),
                workspace_key: key,
                resources: Resources { slots: 1 },
                ttl_ms: 60_000,
            }),
        ),
    )
    .await
    .unwrap();
    w.apply(
        control,
        &wire_cmd(
            2,
            Lane::Run,
            Some(a),
            Command::Prepare(wire::Prepare {
                offer,
                attempt: a,
                source: Some(CodeSource::LocalClone { repo: "acme/api".into() }),
                inputs,
                lease_ms: 60_000,
                checkpoint: None,
                lineage_generation: None,
                offer_context: None,
            }),
        ),
    )
    .await
    .unwrap();
    let cwd = wait_prepared(&w, control, a).await;
    for p in purposes {
        let landed = Path::new(&cwd).join(".tmp/inputs").join(p).join(format!("{p}.txt"));
        assert_eq!(std::fs::read_to_string(&landed).unwrap(), format!("content for {p}\n"), "input {p} must land at .tmp/inputs/{p}/");
    }

    // Invalid purpose & invalid name refused synchronously at A6r with InvalidInput, permanent.
    for (purpose, name) in [("bogus", "a.txt"), ("draft", "../escape.txt"), ("brief", "sub/a.txt"), ("file", "")] {
        let bad_in = vec![InputRef { digest: Digest::of(b"x"), bytes: 1, name: name.into(), purpose: purpose.into() }];
        let err = wws::validate_inputs(&bad_in).unwrap_err();
        assert_eq!((err.reason, err.permanent), (ReasonCode::InvalidInput, true), "{purpose}/{name}");
    }
}

// ---- Test 4: Full T13 end-to-end writable lineage, cut, verify, GC, move, restore ------

#[tokio::test]
async fn m4_writable_lineage_checkpoint_cut_verify_and_restore_to_empty_worker_t13() {
    let git = GitFixture::new("t13");
    let shared = hub();
    let control = cs::control_id(shared.lock().store.conn()).unwrap();
    let bsettings = git.bundle_settings();

    // Two stand-in workers: mbp (has repo clone) and studio (empty worker, no clone).
    let w_mbp = standin_worker(&git.root, "mbp", Some(git.clone.clone()), git.env.clone(), &shared);
    let w_studio = standin_worker(&git.root, "studio", None, git.env.clone(), &shared);
    let mbp_key = Key::generate_ed25519("test");
    let studio_key = Key::generate_ed25519("test");

    let (docket, mbp_id, studio_id, run1, me1) = {
        let mut core = shared.lock();
        let docket = open_docket(&mut core);
        let mbp_id = register_worker_with_id(
            &mut core,
            w_mbp.worker,
            "mbp",
            &mbp_key,
            ["acme/api".to_string()].into(),
            [IsolationMode::Isolated, IsolationMode::Blind, IsolationMode::Writable].into(),
            true,
            full_features(),
        );
        let studio_id = register_worker_with_id(
            &mut core,
            w_studio.worker,
            "studio",
            &studio_key,
            BTreeSet::new(),
            [IsolationMode::Isolated, IsolationMode::Blind, IsolationMode::Writable].into(),
            true,
            full_features(),
        );
        let run1 = accept_git_run(&mut core, &docket, IsolationMode::Writable, &git.c1, Some(git.c1.clone()), Some("build:D-40".into()), Policy::default());
        let c = core.store.conn();
        let lin = lineages::get(c, "build:D-40").unwrap().expect("accept creates exec_lineages row");
        assert_eq!((lin.state, lin.generation, lin.worker_id), (LineageState::Live, 1, None));
        let me1 = AttemptRef { run: run1, n: 1 };
        let at = core.clock.wall();
        let offer1 = OfferId(cs::new_id());
        cs::insert_attempt(
            c,
            &cs::NewAttempt {
                run_id: run1,
                n: 1,
                worker_id: mbp_id,
                kind: AttemptKind::Remote,
                phase: AttemptPhase::Preparing,
                offer_id: Some(offer1),
                workspace_key: Some("git:acme/api:writable:build:D-40"),
                placement: None,
                at: &at,
            },
        )
        .unwrap();
        c.execute("UPDATE exec_runs SET status = 'placing', current_n = 1 WHERE run_id = ?1", [run1.hex()]).unwrap();
        (docket, mbp_id, studio_id, run1, me1)
    };

    // Tell w_mbp that control supports checkpoints.v1.
    set_worker_features(&w_mbp, control, full_features());

    // Prepare writable workspace on w_mbp at c1.
    let offer1 = OfferId(random_id());
    let ws1 = WorkspaceSpec::Git { repo: "acme/api".into(), base: Some(git.c1.clone()), head: git.c1.clone(), mode: IsolationMode::Writable, lineage: Some("build:D-40".into()) };
    let key1 = crate::execution::workspace::WorkspaceKey("git:acme/api:writable:build:D-40".into());
    w_mbp
        .apply(
            control,
            &wire_cmd(
                1,
                Lane::Run,
                Some(me1),
                Command::Offer(wire::Offer {
                    offer: offer1,
                    attempt: me1,
                    spec_digest: Digest::of(b"w1"),
                    docket: docket.clone(),
                    role: RoleSpec { kind: RoleKind::Builder, instance: None, label: None, round: None },
                    agent: AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
                    workspace: ws1.clone(),
                    workspace_key: key1,
                    resources: Resources { slots: 1 },
                    ttl_ms: 60_000,
                }),
            ),
        )
        .await
        .unwrap();
    w_mbp
        .apply(
            control,
            &wire_cmd(
                2,
                Lane::Run,
                Some(me1),
                Command::Prepare(wire::Prepare {
                    offer: offer1,
                    attempt: me1,
                    source: Some(CodeSource::LocalClone { repo: "acme/api".into() }),
                    inputs: vec![],
                    lease_ms: 60_000,
                    checkpoint: None,
                    lineage_generation: None,
                    offer_context: None,
                }),
            ),
        )
        .await
        .unwrap();
    let wt1 = wait_prepared(&w_mbp, control, me1).await;
    assert!(wt1.contains("lineages/build:D-40/1"), "writable path: {wt1}");

    // Admit A5 (Prepared) -> stamps lineage_seq = 1, writer_seq = 1, worker_id = mbp_id.
    {
        let mut core = shared.lock();
        let p = Principal::Worker { worker: mbp_id, enrollment: 1 };
        let ev = wire_event(Stream::Attempt { attempt: me1 }, 1, &EventBody::Prepared { cwd: wt1.clone(), head: Some(git.c1.clone()), tree: None });
        let b = admit::batch(&mut core, &p, &[ev]).unwrap();
        assert_eq!(b.taken[0].disposition, Disposition::Admitted);
        let c = core.store.conn();
        let lin = lineages::get(c, "build:D-40").unwrap().unwrap();
        assert_eq!((lin.worker_id, lin.writer_seq, lin.state), (Some(mbp_id), 1, LineageState::Live));
        let seq: i64 = c.query_row("SELECT lineage_seq FROM exec_attempts WHERE run_id = ?1 AND n = 1", [run1.hex()], |r| r.get(0)).unwrap();
        assert_eq!(seq, 1);
        // Simulate A11: stamp last_writer and end attempt 1 so lineage is idle for move.
        lineages::on_a11(c, "build:D-40", me1, &core.clock.wall()).unwrap();
        c.execute("UPDATE exec_attempts SET phase = 'ended', outcome = 'exited', end_reason = 'pane_closed' WHERE run_id = ?1 AND n = 1", [run1.hex()]).unwrap();
    }

    // Builder edits worktree: commit a change, modify src/lib.rs, chmod +x scripts/run.sh, delete docs/old.md, add untracked notes.txt, add .gitignore + ignored .env.
    let wt1_path = Path::new(&wt1);
    std::fs::write(wt1_path.join(".gitignore"), ".env\n").unwrap();
    std::fs::write(wt1_path.join("src/lib.rs"), "pub fn retry() -> u32 {\n    2\n}\n").unwrap();
    git_in(wt1_path, &git.env, &["add", ".gitignore", "src/lib.rs"]);
    git_in(wt1_path, &git.env, &["commit", "-m", "builder commit"]);
    let tip = GitOid::parse(&git_in(wt1_path, &git.env, &["rev-parse", "HEAD"])).unwrap();
    std::fs::write(wt1_path.join("src/lib.rs"), "pub fn retry() -> u32 {\n    3\n}\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(wt1_path.join("scripts/run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::remove_file(wt1_path.join("docs/old.md")).unwrap();
    std::fs::write(wt1_path.join("notes.txt"), "try a bounded retry\n").unwrap();
    std::fs::write(wt1_path.join(".env"), "SECRET=1\n").unwrap();

    // Cut checkpoint on w_mbp -> uploads 3 blobs & journals CheckpointReady.
    let cp_digest = wcp::cut(
        &w_mbp,
        &wcp::PendingCut { control, attempt: me1, lineage: "build:D-40".into(), generation: 1, repo: "acme/api".into(), base: git.c1.clone(), worktree: wt1.clone() },
    )
    .await
    .unwrap();

    // Admit CheckpointReady -> exec_checkpoints row `pending`, then verify off-lock -> `verified` & lineage pointer advances.
    {
        let mut core = shared.lock();
        let p = Principal::Worker { worker: mbp_id, enrollment: 1 };
        let ev = wire_event(Stream::Attempt { attempt: me1 }, 2, &EventBody::CheckpointReady { checkpoint: cp_digest.clone() });
        let b = admit::batch(&mut core, &p, &[ev]).unwrap();
        assert_eq!(b.taken[0].disposition, Disposition::Admitted);
    }
    assert_eq!(
        checkpoints::verify_with(&shared, &bsettings, &cp_digest).await.unwrap(),
        checkpoints::VerifyOutcome::Verified { pointer_moved: true },
        "checkpoint must verify with recomputed tree"
    );
    let lin_rev = {
        let mut core = shared.lock();
        let lin = lineages::get(core.store.conn(), "build:D-40").unwrap().unwrap();
        assert_eq!(lin.checkpoint.as_ref(), Some(&cp_digest), "lineage pointer must advance to verified checkpoint");
        // Verify blob GC preserves current checkpoint manifest & referenced blobs while dropping an unreferenced old blob.
        let junk = Digest::of(b"unreferenced junk blob");
        core.store.write(|tx| tx.put_blob(junk.hex(), b"unreferenced junk blob", "2020-01-01T00:00:00.000Z")).unwrap();
        let removed = checkpoints::gc_blobs(core.store.conn(), "2099-01-01T00:00:00.000Z").unwrap();
        assert_eq!(removed, 1, "only junk blob removed");
        assert!(core.store.has_blob(cp_digest.hex()).unwrap(), "current checkpoint manifest preserved by GC");
        assert!(!core.store.has_blob(junk.hex()).unwrap(), "junk blob removed");
        lin.revision
    };

    // Preview move & test stale expected_checkpoint refusal.
    let preview = lineages::preview_move(&shared.lock(), "build:D-40", None).unwrap();
    assert_eq!(preview.checkpoint, cp_digest);
    assert_eq!(preview.tip, tip);
    assert!(preview.excluded.iter().any(|e| e.path == ".env" && e.why == ExcludeWhy::Ignored));
    let stale_err = lineages::move_lineage(
        &mut shared.lock(),
        "build:D-40",
        &MoveReq { to: None, expected_checkpoint: Some(Digest::of(b"stale")), accept_loss: None, expected_revision: Some(lin_rev), reason: "move".into() },
    )
    .unwrap_err();
    assert_eq!(stale_err.code, ErrorCode::StaleRevision);

    // `to: Some(..)` and missing `expected_checkpoint` are refused with InvalidSpec.
    let to_err = lineages::move_lineage(
        &mut shared.lock(),
        "build:D-40",
        &MoveReq { to: Some(studio_id), expected_checkpoint: Some(cp_digest.clone()), accept_loss: None, expected_revision: Some(lin_rev), reason: "to".into() },
    )
    .unwrap_err();
    assert_eq!(to_err.code, ErrorCode::InvalidSpec);
    let no_cp_err = lineages::move_lineage(
        &mut shared.lock(),
        "build:D-40",
        &MoveReq { to: None, expected_checkpoint: None, accept_loss: None, expected_revision: Some(lin_rev), reason: "no expected_checkpoint".into() },
    )
    .unwrap_err();
    assert_eq!(no_cp_err.code, ErrorCode::InvalidSpec);

    // Move lineage -> state=moving, worker_id=NULL, prev_worker=mbp, generation=2, ReleaseLineage(gen 1) queued to mbp.
    let moved = lineages::move_lineage(
        &mut shared.lock(),
        "build:D-40",
        &MoveReq { to: None, expected_checkpoint: Some(cp_digest.clone()), accept_loss: None, expected_revision: Some(lin_rev), reason: "mbp going away".into() },
    )
    .unwrap();
    assert_eq!((moved.state, moved.generation, moved.worker), (LineageState::Moving, 2, None));
    assert_eq!(lineages::get(shared.lock().store.conn(), "build:D-40").unwrap().unwrap().prev_worker, Some(mbp_id));
    {
        let core = shared.lock();
        let has_rel: bool = core
            .store
            .conn()
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM exec_outbox WHERE principal = ?1 AND body LIKE '%\"type\":\"release_lineage\"%' AND body LIKE '%\"generation\":1%')",
                [cs::worker_principal(mbp_id)],
                |r| r.get(0),
            )
            .unwrap();
        assert!(has_rel, "move must queue ReleaseLineage generation 1 to old home");
    }

    // Build full bundle of `tip` for empty worker `studio`, restore on `w_studio`, admit A5!
    let full_tip = bundles::make_with(&shared, &bsettings, "acme/api", None, &tip, true, "refs/heads/wh/D-40").await.unwrap();
    let (run2, me2, offer2) = {
        let mut core = shared.lock();
        let run2 = accept_git_run(&mut core, &docket, IsolationMode::Writable, &tip, Some(git.c1.clone()), Some("build:D-40".into()), Policy::default());
        let me2 = AttemptRef { run: run2, n: 1 };
        let offer2 = OfferId(cs::new_id());
        let at = core.clock.wall();
        let c = core.store.conn();
        cs::insert_attempt(
            c,
            &cs::NewAttempt {
                run_id: run2,
                n: 1,
                worker_id: studio_id,
                kind: AttemptKind::Remote,
                phase: AttemptPhase::Preparing,
                offer_id: Some(offer2),
                workspace_key: Some("git:acme/api:writable:build:D-40"),
                placement: None,
                at: &at,
            },
        )
        .unwrap();
        c.execute("UPDATE exec_runs SET status = 'placing', current_n = 1 WHERE run_id = ?1", [run2.hex()]).unwrap();
        // Record Prepare in outbox so A5 sees `checkpoint: Some(cp_digest)`!
        let prep_cmd = Command::Prepare(wire::Prepare {
            offer: offer2,
            attempt: me2,
            source: Some(full_tip.clone()),
            inputs: vec![],
            lease_ms: 60_000,
            checkpoint: Some(cp_digest.clone()),
            lineage_generation: Some(2),
            offer_context: None,
        });
        cs::outbox_push(c, &cs::worker_principal(studio_id), Lane::Run, Some(me2), Some(1), prep_cmd, &at).unwrap();
        (run2, me2, offer2)
    };

    let ws2 = WorkspaceSpec::Git { repo: "acme/api".into(), base: Some(git.c1.clone()), head: tip.clone(), mode: IsolationMode::Writable, lineage: Some("build:D-40".into()) };
    w_studio
        .apply(
            control,
            &wire_cmd(
                1,
                Lane::Run,
                Some(me2),
                Command::Offer(wire::Offer {
                    offer: offer2,
                    attempt: me2,
                    spec_digest: Digest::of(b"w2"),
                    docket: docket.clone(),
                    role: RoleSpec { kind: RoleKind::Builder, instance: None, label: None, round: None },
                    agent: AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
                    workspace: ws2,
                    workspace_key: crate::execution::workspace::WorkspaceKey("git:acme/api:writable:build:D-40".into()),
                    resources: Resources { slots: 1 },
                    ttl_ms: 60_000,
                }),
            ),
        )
        .await
        .unwrap();
    w_studio
        .apply(
            control,
            &wire_cmd(
                2,
                Lane::Run,
                Some(me2),
                Command::Prepare(wire::Prepare {
                    offer: offer2,
                    attempt: me2,
                    source: Some(full_tip),
                    inputs: vec![],
                    lease_ms: 60_000,
                    checkpoint: Some(cp_digest.clone()),
                    lineage_generation: Some(2),
                    offer_context: None,
                }),
            ),
        )
        .await
        .unwrap();
    let (wt2, restored_head, restored_tree) = wait_prepared_full(&w_studio, control, me2).await;
    assert!(wt2.contains("lineages/build:D-40/2"), "restored generation 2 path: {wt2}");
    assert_eq!(restored_head.as_ref(), Some(&tip));
    assert!(restored_tree.is_some());

    // Verify restored files on empty worker `studio`.
    let wt2_p = Path::new(&wt2);
    assert_eq!(std::fs::read_to_string(wt2_p.join("src/lib.rs")).unwrap(), "pub fn retry() -> u32 {\n    3\n}\n");
    assert_eq!(std::fs::read_to_string(wt2_p.join("notes.txt")).unwrap(), "try a bounded retry\n");
    assert!(!wt2_p.join("docs/old.md").exists(), "deleted file must be absent");
    assert!(!wt2_p.join(".env").exists(), "ignored excluded file must be absent");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_ne!(std::fs::metadata(wt2_p.join("scripts/run.sh")).unwrap().permissions().mode() & 0o111, 0, "executable mode restored");
    }

    // Admit A5 on studio -> lineage transitions moving -> live, worker_id = studio, writer_seq = 2, lineage_seq = 2!
    {
        let mut core = shared.lock();
        let p = Principal::Worker { worker: studio_id, enrollment: 1 };
        let ev = wire_event(Stream::Attempt { attempt: me2 }, 1, &EventBody::Prepared { cwd: wt2.clone(), head: restored_head, tree: restored_tree });
        let b = admit::batch(&mut core, &p, &[ev]).unwrap();
        assert_eq!(b.taken[0].disposition, Disposition::Admitted);
        let c = core.store.conn();
        let lin = lineages::get(c, "build:D-40").unwrap().unwrap();
        assert_eq!((lin.state, lin.worker_id, lin.prev_worker, lin.generation, lin.writer_seq), (LineageState::Live, Some(studio_id), None, 2, 2));
        let seq: i64 = c.query_row("SELECT lineage_seq FROM exec_attempts WHERE run_id = ?1 AND n = 1", [run2.hex()], |r| r.get(0)).unwrap();
        assert_eq!(seq, 2);
    }

    // ReleaseLineage(generation: 1) on mbp removes gen 1 without touching a gen 2 directory!
    let fake_gen2 = w_mbp.ws_root().parent().unwrap().join("lineages/build:D-40/2");
    std::fs::create_dir_all(&fake_gen2).unwrap();
    w_mbp.apply(control, &wire_cmd(3, Lane::Control, None, Command::ReleaseLineage(wire::ReleaseLineage { lineage: "build:D-40".into(), generation: 1 }))).await.unwrap();
    // ReleaseLineage runs in a spawned task so it never blocks the command pump.
    for _ in 0..100 {
        if !Path::new(&wt1).exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!Path::new(&wt1).exists(), "ReleaseLineage(1) removed gen 1");
    assert!(fake_gen2.exists(), "ReleaseLineage(1) left gen 2 untouched");
}

// ---- Test 5: Every blocked handoff, parked row 11, old home return, restore_from_branch, auto_move ----

#[tokio::test]
async fn m4_all_blocked_handoffs_and_parked_lineage_row_11_and_restore_from_branch() {
    let git = GitFixture::new("handoffs");
    let shared = hub();
    let bsettings = git.bundle_settings();
    let mbp_key = Key::generate_ed25519("test");
    let studio_key = Key::generate_ed25519("test");
    let nobundles_key = Key::generate_ed25519("test");

    let (docket, mbp_id, studio_id, nobundles_id, run1, me1, cp_good) = {
        let mut core = shared.lock();
        let docket = open_docket(&mut core);
        let mbp_id = register_worker_caps(&mut core, "mbp", &mbp_key, ["acme/api".to_string()].into(), [IsolationMode::Writable].into(), true, full_features());
        let studio_id = register_worker_caps(&mut core, "studio", &studio_key, BTreeSet::new(), [IsolationMode::Writable].into(), true, full_features());
        let nobundles_id = register_worker_caps(&mut core, "no-bundles", &nobundles_key, ["acme/api".to_string()].into(), [IsolationMode::Writable].into(), false, full_features());
        let run1 = accept_git_run(&mut core, &docket, IsolationMode::Writable, &git.c2, Some(git.c1.clone()), Some("build:D-41".into()), Policy::default());
        let me1 = AttemptRef { run: run1, n: 1 };
        let at = core.clock.wall();
        let c = core.store.conn();
        cs::insert_attempt(
            c,
            &cs::NewAttempt {
                run_id: run1,
                n: 1,
                worker_id: mbp_id,
                kind: AttemptKind::Remote,
                phase: AttemptPhase::Running,
                offer_id: Some(OfferId(cs::new_id())),
                workspace_key: Some("git:acme/api:writable:build:D-41"),
                placement: None,
                at: &at,
            },
        )
        .unwrap();
        lineages::on_a5(c, "build:D-41", mbp_id, me1, false, &at).unwrap();
        lineages::on_a11(c, "build:D-41", me1, &at).unwrap();

        // Create a valid verified checkpoint for build:D-41.
        let cp = Checkpoint {
            v: 1,
            lineage: "build:D-41".into(),
            generation: 1,
            repo: "acme/api".into(),
            base: git.c1.clone(),
            tip: git.c2.clone(),
            bundle: crate::execution::workspace::ReturnBundle {
                digest: Digest::of(b"dummy-bundle"),
                bytes: 12,
                base: git.c1.clone(),
                refs: [("refs/heads/wh/D-41".to_string(), git.c2.clone())].into(),
            },
            dirty: vec![],
            files: None,
            excluded: vec![],
            tree: Digest::of(b"expected-tree"),
            creator: me1,
            worker: mbp_id,
            at: at.clone(),
        };
        let cp_bytes = serde_json::to_vec(&cp).unwrap();
        let cp_d = Digest::of(&cp_bytes);
        core.store.write(|tx| tx.put_blob(cp_d.hex(), &cp_bytes, &at)).unwrap();
        let c = core.store.conn();
        c.execute(
            "INSERT INTO exec_checkpoints (digest, lineage, generation, run_id, n, worker_id, tip, tree, files, state, at)
             VALUES (?1, 'build:D-41', 1, ?2, 1, ?3, ?4, ?5, NULL, 'verified', ?6)",
            params![cp_d.as_str(), run1.hex(), mbp_id.hex(), git.c2.as_str(), cp.tree.as_str(), at],
        )
        .unwrap();
        c.execute("UPDATE exec_lineages SET checkpoint = ?1 WHERE lineage = 'build:D-41'", [cp_d.as_str()]).unwrap();
        (docket, mbp_id, studio_id, nobundles_id, run1, me1, cp_d)
    };

    // 1. Blocked handoff: old writer still active -> LineageBusy (409).
    let busy_err = lineages::move_lineage(&mut shared.lock(), "build:D-41", &MoveReq { to: None, expected_checkpoint: Some(cp_good.clone()), ..Default::default() }).unwrap_err();
    assert_eq!(busy_err.code, ErrorCode::InvalidState, "active writer blocks move: {}", busy_err.message);
    assert!(busy_err.message.contains("active") || busy_err.message.contains("writer") || busy_err.message.contains("attempt"), "unexpected busy message: {}", busy_err.message);

    // End attempt 1, move lineage -> state=moving.
    {
        let core = shared.lock();
        core.store.conn().execute("UPDATE exec_attempts SET phase = 'ended', outcome = 'exited' WHERE run_id = ?1 AND n = 1", [run1.hex()]).unwrap();
    }
    let moved = lineages::move_lineage(&mut shared.lock(), "build:D-41", &MoveReq { to: None, expected_checkpoint: Some(cp_good.clone()), ..Default::default() }).unwrap();
    assert_eq!((moved.state, moved.generation), (LineageState::Moving, 2));
    assert_eq!(lineages::get(shared.lock().store.conn(), "build:D-41").unwrap().unwrap().prev_worker, Some(mbp_id));

    // 2. Blocked handoff: unsupported mode (worker without `bundles` fails row 11 `unsupported_mode`; old home fails `workspace_locked`).
    {
        let core = shared.lock();
        let f = dispatch::facts(&core);
        let (mut snap, _) = dispatch::snapshot_on(core.store.conn(), &f, &dispatch::Settings::last()).unwrap();
        for w in &mut snap.workers {
            w.reachable = true;
        }
        let d = Demand {
            run: RunId(cs::new_id()),
            revision: 1,
            docket: docket.clone(),
            spec: RunSpec {
                v: 1,
                target: Target::Docket { docket: docket.clone() },
                role: RoleSpec { kind: RoleKind::Builder, instance: None, label: None, round: None },
                agent: AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
                prompt: None,
                workspace: WorkspaceSpec::Git {
                    repo: "acme/api".into(),
                    base: Some(git.c1.clone()),
                    head: git.c2.clone(),
                    mode: IsolationMode::Writable,
                    lineage: Some("build:D-41".into()),
                },
                placement: Placement::Auto { requires: BTreeSet::new() },
                resources: Resources { slots: 1 },
                priority: Priority::Normal,
                title: None,
            },
            project: ProjectKey("repo:acme/api".into()),
            queue_seq: 1,
            waited_ms: 0,
            origin: None,
            lineage_home: None,
            lineage_exclude: Some(mbp_id),
            lineage_parked: None,
            lineage_moving: true,
            needs: BTreeSet::new(),
            declined: vec![],
            writer_key: Some("git:acme/api:writable:build:D-41".into()),
            auto_pools: None,
        };
        let nb = snap.workers.iter().find(|c| c.worker == nobundles_id).unwrap();
        assert!(scheduler::eligible(&snap, &d, nb).unwrap_err().contains(&ReasonCode::UnsupportedMode), "worker without bundles must fail row 11 unsupported_mode");
        let old = snap.workers.iter().find(|c| c.worker == mbp_id).unwrap();
        assert!(scheduler::eligible(&snap, &d, old).unwrap_err().contains(&ReasonCode::WorkspaceLocked), "old home excluded during move");
        let st = snap.workers.iter().find(|c| c.worker == studio_id).unwrap();
        assert!(scheduler::eligible(&snap, &d, st).is_ok(), "studio with writable+bundles is eligible");
    }

    // 3. Blocked handoff: missing file in tar -> `apply_and_verify` refuses `CheckpointIncomplete`.
    {
        let scratch = git.root.join("missing-file-wt");
        std::fs::create_dir_all(&scratch).unwrap();
        let empty_tar = wcp::pack(std::iter::empty::<(&str, u32, &[u8])>()).unwrap();
        let cp_missing = Checkpoint {
            v: 1,
            lineage: "build:D-41".into(),
            generation: 1,
            repo: "acme/api".into(),
            base: git.c1.clone(),
            tip: git.c2.clone(),
            bundle: crate::execution::workspace::ReturnBundle { digest: Digest::of(b"b"), bytes: 1, base: git.c1.clone(), refs: BTreeMap::new() },
            dirty: vec![FileChange::Write { path: "absent.txt".into(), mode: 0o100644, digest: Digest::of(b"hi"), bytes: 2, untracked: true }],
            files: Some(Digest::of(&empty_tar)),
            excluded: vec![],
            tree: Digest::of(b"t"),
            creator: me1,
            worker: mbp_id,
            at: crate::time::now_ms(),
        };
        let err = wcp::apply_and_verify(&scratch, &cp_missing, Some(&empty_tar)).unwrap_err();
        assert_eq!((err.reason, err.permanent), (ReasonCode::CheckpointIncomplete, true));
    }

    // 4. Blocked handoff: incomplete bundle on worker -> PrepareFailed(CheckpointIncomplete, permanent: true).
    {
        let w_studio = standin_worker(&git.root, "studio-inc", None, git.env.clone(), &shared);
        let control = cs::control_id(shared.lock().store.conn()).unwrap();
        let bad_bundle = b"not a valid git bundle at all";
        let bad_d = Digest::of(bad_bundle);
        {
            let mut core = shared.lock();
            let at = core.clock.wall();
            core.store.write(|tx| tx.put_blob(bad_d.hex(), bad_bundle, &at)).unwrap();
        }
        let a_inc = AttemptRef { run: RunId(random_id()), n: 1 };
        let o_inc = OfferId(random_id());
        let ws =
            WorkspaceSpec::Git { repo: "acme/api".into(), base: Some(git.c1.clone()), head: git.c2.clone(), mode: IsolationMode::Writable, lineage: Some("build:D-41".into()) };
        w_studio
            .apply(
                control,
                &wire_cmd(
                    1,
                    Lane::Run,
                    Some(a_inc),
                    Command::Offer(wire::Offer {
                        offer: o_inc,
                        attempt: a_inc,
                        spec_digest: Digest::of(b"inc"),
                        docket: docket.clone(),
                        role: RoleSpec { kind: RoleKind::Builder, instance: None, label: None, round: None },
                        agent: AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
                        workspace: ws,
                        workspace_key: crate::execution::workspace::WorkspaceKey("git:acme/api:writable:build:D-41".into()),
                        resources: Resources { slots: 1 },
                        ttl_ms: 60_000,
                    }),
                ),
            )
            .await
            .unwrap();
        w_studio
            .apply(
                control,
                &wire_cmd(
                    2,
                    Lane::Run,
                    Some(a_inc),
                    Command::Prepare(wire::Prepare {
                        offer: o_inc,
                        attempt: a_inc,
                        source: Some(CodeSource::Bundle {
                            digest: bad_d,
                            bytes: bad_bundle.len() as u64,
                            refs: [("refs/heads/wh/D-41".to_string(), git.c2.clone())].into(),
                            base: None,
                        }),
                        inputs: vec![],
                        lease_ms: 60_000,
                        checkpoint: Some(cp_good.clone()),
                        lineage_generation: Some(2),
                        offer_context: None,
                    }),
                ),
            )
            .await
            .unwrap();
        let (reason, permanent) = wait_prepare_failed(&w_studio, control, a_inc).await;
        assert_eq!((reason, permanent), (ReasonCode::CheckpointIncomplete, true), "corrupt bundle on restore must fail checkpoint_incomplete");
    }

    // 5. Blocked handoff: mismatch on Prepared -> A6 ends attempt `checkpoint_mismatch` and parks lineage (worker_id = NULL, generation = 2).
    let _run_mm = {
        let mut core = shared.lock();
        let run_mm = accept_git_run(&mut core, &docket, IsolationMode::Writable, &git.c2, Some(git.c1.clone()), Some("build:D-41".into()), Policy::default());
        let me_mm = AttemptRef { run: run_mm, n: 1 };
        let offer_mm = OfferId(cs::new_id());
        let at = core.clock.wall();
        let c = core.store.conn();
        cs::insert_attempt(
            c,
            &cs::NewAttempt {
                run_id: run_mm,
                n: 1,
                worker_id: studio_id,
                kind: AttemptKind::Remote,
                phase: AttemptPhase::Preparing,
                offer_id: Some(offer_mm),
                workspace_key: Some("git:acme/api:writable:build:D-41"),
                placement: None,
                at: &at,
            },
        )
        .unwrap();
        c.execute("UPDATE exec_runs SET status = 'placing', current_n = 1 WHERE run_id = ?1", [run_mm.hex()]).unwrap();
        cs::outbox_push(
            c,
            &cs::worker_principal(studio_id),
            Lane::Run,
            Some(me_mm),
            Some(1),
            Command::Prepare(wire::Prepare {
                offer: offer_mm,
                attempt: me_mm,
                source: None,
                inputs: vec![],
                lease_ms: 60_000,
                checkpoint: Some(cp_good.clone()),
                lineage_generation: Some(2),
                offer_context: None,
            }),
            &at,
        )
        .unwrap();
        // Send Prepared with WRONG tree digest!
        let p = Principal::Worker { worker: studio_id, enrollment: 1 };
        let ev =
            wire_event(Stream::Attempt { attempt: me_mm }, 1, &EventBody::Prepared { cwd: "/tmp/wt".into(), head: Some(git.c2.clone()), tree: Some(Digest::of(b"wrong-tree")) });
        let b = admit::batch(&mut core, &p, &[ev]).unwrap();
        assert_eq!(b.taken[0].disposition, Disposition::Admitted);
        let c = core.store.conn();
        let a = cs::attempt(c, me_mm).unwrap().unwrap();
        assert_eq!((a.phase, a.outcome, a.end_reason), (AttemptPhase::Ended, Some(Outcome::NotStarted), Some(ReasonCode::CheckpointMismatch)));
        let lin = lineages::get(c, "build:D-41").unwrap().unwrap();
        assert_eq!((lin.state, lin.reason, lin.worker_id, lin.generation), (LineageState::Parked, Some(ReasonCode::CheckpointMismatch), None, 2));
        run_mm
    };

    // 6. Parked lineage fails row 11 for EVERY candidate with `CheckpointMismatch`.
    {
        let mut core = shared.lock();
        let run_wait = accept_git_run(&mut core, &docket, IsolationMode::Writable, &git.c2, Some(git.c1.clone()), Some("build:D-41".into()), Policy::default());
        let f = dispatch::facts(&core);
        let (mut snap, demand) = dispatch::snapshot_on(core.store.conn(), &f, &dispatch::Settings::last()).unwrap();
        for w in &mut snap.workers {
            w.reachable = true;
        }
        let d = demand.iter().find(|x| x.run == run_wait).unwrap();
        assert_eq!(d.lineage_parked, Some(ReasonCode::CheckpointMismatch));
        for c in &snap.workers {
            let errs = scheduler::eligible(&snap, d, c).unwrap_err();
            assert!(errs.contains(&ReasonCode::CheckpointMismatch), "parked lineage must fail row 11 for {}: {errs:?}", c.label);
        }
        let plan = scheduler::plan(&snap, std::slice::from_ref(d), &Fair::default());
        assert!(plan.offers.is_empty());
        assert_eq!(plan.waits[0].code, ReasonCode::CheckpointMismatch);
    }

    // 7. Old home returning after failed restore revives NOTHING.
    {
        let core = shared.lock();
        let revived = lineages::on_worker_registered(core.store.conn(), mbp_id, &core.clock.wall()).unwrap();
        assert_eq!(revived, 0, "old home return after failed restore must revive nothing");
        let lin = lineages::get(core.store.conn(), "build:D-41").unwrap().unwrap();
        assert_eq!((lin.state, lin.worker_id, lin.generation), (LineageState::Parked, None, 2));
    }

    // 8. Contrast: step-2 park (no current-gen checkpoint) keeps worker_id = old_home & generation unchanged, so old home returning DOES revive it!
    {
        let mut core = shared.lock();
        let _ = accept_git_run(&mut core, &docket, IsolationMode::Writable, &git.c1, None, Some("build:D-41b".into()), Policy::default());
        let at = core.clock.wall();
        core.store.conn().execute("UPDATE exec_lineages SET worker_id = ?1 WHERE lineage = 'build:D-41b'", [mbp_id.hex()]).unwrap();
        // Step-2 park refuses the move (checkpoint_incomplete) AND parks the lineage keeping worker_id & generation.
        let park_err = lineages::move_lineage(&mut core, "build:D-41b", &MoveReq { to: None, ..Default::default() }).unwrap_err();
        assert_eq!(park_err.code, ErrorCode::InvalidState);
        let parked = lineages::get(core.store.conn(), "build:D-41b").unwrap().unwrap();
        assert_eq!((parked.state, parked.worker_id, parked.generation), (LineageState::Parked, Some(mbp_id), 1));
        let revived = lineages::on_worker_registered(core.store.conn(), mbp_id, &at).unwrap();
        assert_eq!(revived, 1, "step-2 park revives when old home registers");
        let live = lineages::get(core.store.conn(), "build:D-41b").unwrap().unwrap();
        assert_eq!(live.state, LineageState::Live);
    }

    // 9. `accept_loss` leaves `parked` -> `moving`, raising generation to 3; wrong lost_attempt refused.
    let wrong_loss = lineages::move_lineage(
        &mut shared.lock(),
        "build:D-41",
        &MoveReq {
            to: None,
            expected_checkpoint: Some(cp_good.clone()),
            accept_loss: Some(AcceptLoss { checkpoint: Some(cp_good.clone()), lost_attempt: AttemptRef { run: RunId(random_id()), n: 9 } }),
            reason: "wrong lost attempt".into(),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert_eq!(wrong_loss.code, ErrorCode::InvalidSpec, "accept_loss.lost_attempt must equal last_writer");
    let moved_loss = lineages::move_lineage(
        &mut shared.lock(),
        "build:D-41",
        &MoveReq {
            to: None,
            expected_checkpoint: Some(cp_good.clone()),
            accept_loss: Some(AcceptLoss { checkpoint: Some(cp_good), lost_attempt: me1 }),
            reason: "accept loss".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!((moved_loss.state, moved_loss.generation), (LineageState::Moving, 3));

    // Park again and test `restore_from_branch` from local bare repo (main branch).
    {
        let core = shared.lock();
        lineages::on_restore_failed(core.store.conn(), "build:D-41", ReasonCode::CheckpointIncomplete, &core.clock.wall()).unwrap();
    }
    let restored_br = lineages::restore_from_branch_with(
        &shared,
        &bsettings,
        "build:D-41",
        &RestoreBranchReq {
            branch: Some("main".into()),
            accept_loss: Some(AcceptLoss { checkpoint: None, lost_attempt: me1 }),
            expected_revision: None,
            reason: "restore from main".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!((restored_br.state, restored_br.generation), (LineageState::Moving, 4));
    assert!(restored_br.checkpoint.is_some());

    // 10. Automatic move: fires only when home unreachable >= threshold and all exclusions are `Ignored`.
    {
        let mut core = shared.lock();
        let clock = Arc::new(FakeClock::at("2026-12-15T12:00:00.000Z"));
        core.clock = clock.clone();
        let _ = accept_git_run(&mut core, &docket, IsolationMode::Writable, &git.c2, Some(git.c1.clone()), Some("build:D-auto".into()), Policy::default());
        let at = clock.wall();
        let me_auto = AttemptRef { run: RunId(cs::new_id()), n: 1 };
        let cp_auto = Checkpoint {
            v: 1,
            lineage: "build:D-auto".into(),
            generation: 1,
            repo: "acme/api".into(),
            base: git.c1.clone(),
            tip: git.c2.clone(),
            bundle: crate::execution::workspace::ReturnBundle { digest: Digest::of(b"b"), bytes: 1, base: git.c1.clone(), refs: BTreeMap::new() },
            dirty: vec![],
            files: None,
            excluded: vec![crate::execution::workspace::Excluded { path: ".env".into(), why: ExcludeWhy::Ignored }],
            tree: Digest::of(b"t"),
            creator: me_auto,
            worker: mbp_id,
            at: at.clone(),
        };
        let raw = serde_json::to_vec(&cp_auto).unwrap();
        let cp_d = Digest::of(&raw);
        core.store.write(|tx| tx.put_blob(cp_d.hex(), &raw, &at)).unwrap();
        let c = core.store.conn();
        c.execute(
            "INSERT INTO exec_checkpoints (digest, lineage, generation, run_id, n, worker_id, tip, tree, state, at) VALUES (?1, 'build:D-auto', 1, ?2, 1, ?3, ?4, ?5, 'verified', ?6)",
            params![cp_d.as_str(), me_auto.run.hex(), mbp_id.hex(), git.c2.as_str(), cp_auto.tree.as_str(), at],
        )
        .unwrap();
        c.execute(
            "UPDATE exec_lineages SET worker_id = ?1, checkpoint = ?2, last_writer_run = ?3, last_writer_n = 1 WHERE lineage = 'build:D-auto'",
            params![mbp_id.hex(), cp_d.as_str(), me_auto.run.hex()],
        )
        .unwrap();
        // mbp hasn't exchanged; advance clock past 10 min threshold.
        clock.advance(601_000);
        core.runs.since.insert(mbp_id, 601_000);
        // Not quarantined yet, unreachable for 601s >= 600s -> auto-move fires!
        let n = lineages::auto_move(&mut core, clock.as_ref(), 600_000).unwrap();
        assert_eq!(n, 1, "auto_move fires when only Ignored exclusions exist and home unreachable >= threshold");
        let after = lineages::get(core.store.conn(), "build:D-auto").unwrap().unwrap();
        assert_eq!((after.state, after.generation), (LineageState::Moving, 2));
        // End moving lineage -> state=ended.
        assert!(lineages::end(&mut core, "build:D-auto").unwrap());
        assert_eq!(lineages::get(core.store.conn(), "build:D-auto").unwrap().unwrap().state, LineageState::Ended);
    }
}

// ---- Test 6: `lineage_seq` decides the checkpoint pointer ------------------------------

#[tokio::test]
async fn m4_lineage_seq_decides_checkpoint_pointer() {
    let git = GitFixture::new("lseq");
    let shared = hub();
    let bsettings = git.bundle_settings();
    let key = Key::generate_ed25519("test");

    let (w_id, me1, me2) = {
        let mut core = shared.lock();
        let docket = open_docket(&mut core);
        let w_id = register_worker_caps(&mut core, "mbp", &key, ["acme/api".to_string()].into(), [IsolationMode::Writable].into(), true, full_features());
        let run1 = accept_git_run(&mut core, &docket, IsolationMode::Writable, &git.c1, Some(git.c1.clone()), Some("build:D-seq".into()), Policy::default());
        let run2 = accept_git_run(&mut core, &docket, IsolationMode::Writable, &git.c2, Some(git.c1.clone()), Some("build:D-seq".into()), Policy::default());
        let me1 = AttemptRef { run: run1, n: 1 };
        let me2 = AttemptRef { run: run2, n: 1 };
        let at = core.clock.wall();
        let c = core.store.conn();
        for (me, phase) in [(me1, AttemptPhase::Ended), (me2, AttemptPhase::Running)] {
            cs::insert_attempt(
                c,
                &cs::NewAttempt {
                    run_id: me.run,
                    n: me.n,
                    worker_id: w_id,
                    kind: AttemptKind::Remote,
                    phase,
                    offer_id: Some(OfferId(cs::new_id())),
                    workspace_key: Some("git:acme/api:writable:build:D-seq"),
                    placement: None,
                    at: &at,
                },
            )
            .unwrap();
        }
        assert_eq!(lineages::on_a5(c, "build:D-seq", w_id, me1, false, &at).unwrap(), 1);
        lineages::on_a11(c, "build:D-seq", me1, &at).unwrap();
        assert_eq!(lineages::on_a5(c, "build:D-seq", w_id, me2, false, &at).unwrap(), 2);
        lineages::on_a11(c, "build:D-seq", me2, &at).unwrap();
        (w_id, me1, me2)
    };

    // Build two real verifiable checkpoints (one for me2 at c2, one late for me1 at c1).
    let (bundle1_bytes, refs1, _) = bundles::cut_bundle(&git.clone, Path::new("git"), &git.env, Some(&git.c1), &git.c1, false, "refs/heads/wh/D-seq").unwrap();
    let (bundle2_bytes, refs2, _) = bundles::cut_bundle(&git.clone, Path::new("git"), &git.env, Some(&git.c1), &git.c2, false, "refs/heads/wh/D-seq").unwrap();
    let tree2 = wcp::compute_worktree_tree(&git.clone).unwrap();
    git_in(&git.clone, &git.env, &["checkout", git.c1.as_str()]);
    let tree1 = wcp::compute_worktree_tree(&git.clone).unwrap();
    git_in(&git.clone, &git.env, &["checkout", "main"]);

    let store_cp = |me: AttemptRef, tip: GitOid, bbytes: &[u8], refs: BTreeMap<String, GitOid>, tree: Digest| -> Digest {
        let mut core = shared.lock();
        let at = core.clock.wall();
        let bd = Digest::of(bbytes);
        let cp = Checkpoint {
            v: 1,
            lineage: "build:D-seq".into(),
            generation: 1,
            repo: "acme/api".into(),
            base: git.c1.clone(),
            tip,
            bundle: crate::execution::workspace::ReturnBundle { digest: bd.clone(), bytes: bbytes.len() as u64, base: git.c1.clone(), refs },
            dirty: vec![],
            files: None,
            excluded: vec![],
            tree,
            creator: me,
            worker: w_id,
            at: at.clone(),
        };
        let raw = serde_json::to_vec(&cp).unwrap();
        let cpd = Digest::of(&raw);
        core.store
            .write(|tx| {
                tx.put_blob(bd.hex(), bbytes, &at)?;
                tx.put_blob(cpd.hex(), &raw, &at)?;
                tx.conn().execute(
                    "INSERT INTO exec_checkpoints (digest, lineage, generation, run_id, n, worker_id, tip, tree, state, at) VALUES (?1, 'build:D-seq', 1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7)",
                    params![cpd.as_str(), me.run.hex(), me.n, w_id.hex(), cp.tip.as_str(), cp.tree.as_str(), at],
                )?;
                Ok(())
            })
            .unwrap();
        cpd
    };

    let cp2 = store_cp(me2, git.c2.clone(), &bundle2_bytes, refs2, tree2);
    let cp1_late = store_cp(me1, git.c1.clone(), &bundle1_bytes, refs1, tree1);

    // Verify cp2 (lineage_seq=2) -> pointer moves to cp2.
    assert_eq!(checkpoints::verify_with(&shared, &bsettings, &cp2).await.unwrap(), checkpoints::VerifyOutcome::Verified { pointer_moved: true });
    assert_eq!(lineages::get(shared.lock().store.conn(), "build:D-seq").unwrap().unwrap().checkpoint.as_ref(), Some(&cp2));

    // Verify late cp1 (lineage_seq=1 < 2) -> verified in exec_checkpoints, but lineage pointer STAYS at cp2!
    assert_eq!(checkpoints::verify_with(&shared, &bsettings, &cp1_late).await.unwrap(), checkpoints::VerifyOutcome::Verified { pointer_moved: false });
    assert_eq!(
        lineages::get(shared.lock().store.conn(), "build:D-seq").unwrap().unwrap().checkpoint.as_ref(),
        Some(&cp2),
        "older lineage_seq must never overwrite a newer writer's checkpoint pointer"
    );
}

// ---- Test 7: Blob routes, grace window, quotas, Range & chunked upload -----------------

#[tokio::test]
async fn m4_blob_routes_grace_window_quotas_range_and_chunked_upload() {
    let shared = hub();
    let clock = Arc::new(FakeClock::at("2026-12-15T12:00:00.000Z"));
    shared.lock().clock = clock.clone();
    let caller = Caller::new(&shared, "mbp", laptop_key());
    let mut r = caller.register_body(BootId(random_id()), "host-mbp");
    r.minor_max = 1;
    let (st, _, _) = send(&shared, caller.request("POST", "/worker/v1/register", &serde_json::to_vec(&r).unwrap())).await;
    assert_eq!(st, StatusCode::OK);

    let (me, docket) = {
        let mut core = shared.lock();
        let docket = open_docket(&mut core);
        let oid = GitOid::parse("1111111111111111111111111111111111111111").unwrap();
        let run = accept_git_run(&mut core, &docket, IsolationMode::Writable, &oid, None, Some("build:D-blob".into()), Policy::default());
        let me = AttemptRef { run, n: 1 };
        let at = clock.wall();
        let c = core.store.conn();
        cs::insert_attempt(
            c,
            &cs::NewAttempt {
                run_id: run,
                n: 1,
                worker_id: caller.worker,
                kind: AttemptKind::Remote,
                phase: AttemptPhase::Ended,
                offer_id: Some(OfferId(cs::new_id())),
                workspace_key: Some("git:acme/api:writable:build:D-blob"),
                placement: None,
                at: &at,
            },
        )
        .unwrap();
        c.execute("UPDATE exec_attempts SET ended_at = ?2 WHERE run_id = ?1 AND n = 1", params![run.hex(), at]).unwrap();
        c.execute("UPDATE exec_lineages SET worker_id = ?1, generation = 3 WHERE lineage = 'build:D-blob'", [caller.worker.hex()]).unwrap();
        (me, docket)
    };
    let _ = docket;

    // 1. Within grace window (5 min < 10 min default): PUT result succeeds, keyed by bare hex!
    clock.advance(300_000);
    let payload = b"hello world blob data";
    let d = Digest::of(payload);
    let (st, _, _) = send(&shared, caller.request("PUT", &format!("/worker/v1/blobs/{d}?attempt={me}&purpose=result"), payload)).await;
    assert!(st == StatusCode::OK || st == StatusCode::CREATED, "upload within grace window must succeed: {st}");
    assert!(shared.lock().store.has_blob(d.hex()).unwrap(), "blob stored under bare hex");

    // 2. Chunked upload (/chunks/0 + /chunks/1) assembles & verifies digest!
    let full_chunked = b"chunk-zero-payload::chunk-one-payload";
    let d_chunk = Digest::of(full_chunked);
    let p0 = &full_chunked[..18];
    let p1 = &full_chunked[18..];
    let (st0, _, _) = send(&shared, caller.request("PUT", &format!("/worker/v1/blobs/{d_chunk}/chunks/0?attempt={me}&purpose=result&total=2"), p0)).await;
    assert_eq!(st0, StatusCode::ACCEPTED);
    let (st1, _, _) = send(&shared, caller.request("PUT", &format!("/worker/v1/blobs/{d_chunk}/chunks/1?attempt={me}&purpose=result&total=2"), p1)).await;
    assert!(st1 == StatusCode::OK || st1 == StatusCode::CREATED, "final chunk assembles: {st1}");
    assert_eq!(shared.lock().store.blob(d_chunk.hex()).unwrap().unwrap(), full_chunked);

    // 3. HTTP Range GET (no x-wh-lineage-generation header).
    {
        let core = shared.lock();
        let at = clock.wall();
        let prep = Command::Prepare(wire::Prepare {
            offer: OfferId(cs::new_id()),
            attempt: me,
            source: None,
            inputs: vec![InputRef { digest: d.clone(), bytes: payload.len() as u64, name: "a.txt".into(), purpose: "file".into() }],
            lease_ms: 60_000,
            checkpoint: None,
            lineage_generation: None,
            offer_context: None,
        });
        cs::outbox_push(core.store.conn(), &cs::worker_principal(caller.worker), Lane::Run, Some(me), Some(1), prep, &at).unwrap();
    }
    let mut range_req = caller.request("GET", &format!("/worker/v1/blobs/{d}?attempt={me}"), b"");
    range_req.headers_mut().insert("range", "bytes=0-4".parse().unwrap());
    let (st_r, hdrs, body) = send(&shared, range_req).await;
    assert_eq!(st_r, StatusCode::PARTIAL_CONTENT);
    assert_eq!(&body[..], b"hello");
    assert!(hdrs.get("x-wh-lineage-generation").is_none(), "no x-wh-lineage-generation header");

    let mut bad_range = caller.request("GET", &format!("/worker/v1/blobs/{d}?attempt={me}"), b"");
    bad_range.headers_mut().insert("range", "bytes=999-1000".parse().unwrap());
    let (st_bad, _, _) = send(&shared, bad_range).await;
    assert_eq!(st_bad, StatusCode::RANGE_NOT_SATISFIABLE);

    // 4. Past grace window (advance +8 min -> 13 min > 10 min): result PUT refused 403, but lineage home checkpoint PUT succeeds!
    clock.advance(480_000);
    let late_data = b"too late for result";
    let d_late = Digest::of(late_data);
    let (st_late, _, _) = send(&shared, caller.request("PUT", &format!("/worker/v1/blobs/{d_late}?attempt={me}&purpose=result"), late_data)).await;
    assert!(st_late == StatusCode::FORBIDDEN || st_late == StatusCode::NOT_FOUND, "result upload past grace window must be refused: {st_late}");

    let oid = GitOid::parse("1111111111111111111111111111111111111111").unwrap();
    let cp_manifest = Checkpoint {
        v: 1,
        lineage: "build:D-blob".into(),
        generation: 3,
        repo: "acme/api".into(),
        base: oid.clone(),
        tip: oid.clone(),
        bundle: crate::execution::workspace::ReturnBundle { digest: Digest::of(b"rb"), bytes: 2, base: oid.clone(), refs: BTreeMap::new() },
        dirty: vec![],
        files: None,
        excluded: vec![],
        tree: Digest::of(b"tree"),
        creator: me,
        worker: caller.worker,
        at: clock.wall(),
    };
    let cp_data = serde_json::to_vec(&cp_manifest).unwrap();
    let d_cp = Digest::of(&cp_data);
    let (st_cp, _, _) = send(&shared, caller.request("PUT", &format!("/worker/v1/blobs/{d_cp}?attempt={me}&purpose=checkpoint"), &cp_data)).await;
    assert!(st_cp == StatusCode::OK || st_cp == StatusCode::CREATED, "lineage home checkpoint upload has no grace time limit: {st_cp}");
    // Past grace, GET is refused and an unrelated checkpoint blob is also refused.
    let (st_get_late, _, _) = send(&shared, caller.request("GET", &format!("/worker/v1/blobs/{d}?attempt={me}"), b"")).await;
    assert_eq!(st_get_late, StatusCode::NOT_FOUND, "blob GET for ended attempt past grace must be refused");
    let bogon = b"not a valid checkpoint manifest";
    let d_bogon = Digest::of(bogon);
    let (st_bogon, _, _) = send(&shared, caller.request("PUT", &format!("/worker/v1/blobs/{d_bogon}?attempt={me}&purpose=checkpoint"), bogon)).await;
    assert_eq!(st_bogon, StatusCode::NOT_FOUND, "unrelated checkpoint blob past grace must be refused");

    // 5. `check_output` quota: 16 blobs per (lineage, generation, head); 17th refused!
    let head = "1111111111111111111111111111111111111111";
    for i in 0..16u32 {
        let data = format!("check-out-{i}");
        let di = Digest::of(data.as_bytes());
        let (sti, _, _) =
            send(&shared, caller.request("PUT", &format!("/worker/v1/blobs/{di}?lineage=build:D-blob&generation=3&head={head}&purpose=check_output"), data.as_bytes())).await;
        assert!(sti == StatusCode::OK || sti == StatusCode::CREATED, "check_output #{i}: {sti}");
    }
    let data17 = b"check-out-17";
    let d17 = Digest::of(data17);
    let (st17, _, _) = send(&shared, caller.request("PUT", &format!("/worker/v1/blobs/{d17}?lineage=build:D-blob&generation=3&head={head}&purpose=check_output"), data17)).await;
    assert!(st17 == StatusCode::FORBIDDEN || st17 == StatusCode::TOO_MANY_REQUESTS, "17th check_output must hit quota: {st17}");
}

// ---- Test 8: m4/results.json, stable read, wj_results, finish, A19 & A19t, A19t wait ---

#[tokio::test]
async fn m4_results_fixture_stable_read_wj_results_finish_a19_a19t_and_wait() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/execution/v1/m4/results.json");
    let f: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-m4c-res-{}", random_id().short())));
    std::fs::create_dir_all(dir.0.join("ws/.tmp/rounds/2")).unwrap();

    // 1. Stable read + wj_results version durability across journal reopen.
    let spec = ResultSpec {
        name: "draft".into(),
        marker: Marker { file: ".tmp/rounds/2/READY".into(), prefix: "READY_TO_POST ".into() },
        files: vec![".tmp/rounds/2/review.json".into(), ".tmp/rounds/2/report.md".into()],
        bundle: false,
        required: true,
    };
    let rev1 = f["contents"]["claude review.json v1"].as_str().unwrap();
    let rep = f["contents"]["claude report.md"].as_str().unwrap();
    let rev2 = f["contents"]["claude review.json v2"].as_str().unwrap();
    std::fs::write(dir.0.join("ws/.tmp/rounds/2/READY"), "READY_TO_POST 2222222\n").unwrap();
    std::fs::write(dir.0.join("ws/.tmp/rounds/2/review.json"), rev1).unwrap();
    std::fs::write(dir.0.join("ws/.tmp/rounds/2/report.md"), rep).unwrap();

    let snap1 = wres::stable_read(&dir.0.join("ws"), &spec, Duration::from_millis(20)).await.unwrap().expect("stable v1");
    assert_eq!(snap1.marker, "READY_TO_POST 2222222");
    let refs1: Vec<FileRef> = snap1.files.iter().map(|(p, b, d)| FileRef { path: p.clone(), digest: d.clone(), bytes: b.len() as u64 }).collect();
    assert_eq!(refs1[0].digest.as_str(), f["exec_results"][0]["files"][0]["digest"].as_str().unwrap());
    assert_eq!(refs1[1].digest.as_str(), f["exec_results"][0]["files"][1]["digest"].as_str().unwrap());

    let jdir = dir.0.join("journal");
    let control = ControlId(random_id());
    let me = AttemptRef { run: RunId(random_id()), n: 1 };
    let d1 = wres::snapshot_digest(&snap1.marker, &refs1, None);
    {
        let (mut j, _) = Journal::open(&jdir).unwrap();
        let (v, sent) = j.tx(|t| t.record_result(control, me, "draft", &d1)).unwrap();
        assert_eq!((v, sent), (1, false));
        j.tx(|t| t.mark_result_sent(control, me, "draft", 1)).unwrap();
    }
    // Reopen journal after crash: same digest returns (1, true), new content bumps to (2, false).
    std::fs::write(dir.0.join("ws/.tmp/rounds/2/READY"), "READY_TO_POST 5555555\n").unwrap();
    std::fs::write(dir.0.join("ws/.tmp/rounds/2/review.json"), rev2).unwrap();
    let snap2 = wres::stable_read(&dir.0.join("ws"), &spec, Duration::from_millis(20)).await.unwrap().expect("stable v2");
    let refs2: Vec<FileRef> = snap2.files.iter().map(|(p, b, d)| FileRef { path: p.clone(), digest: d.clone(), bytes: b.len() as u64 }).collect();
    let d2 = wres::snapshot_digest(&snap2.marker, &refs2, None);
    {
        let (mut j, _) = Journal::open(&jdir).unwrap();
        assert_eq!(j.tx(|t| t.record_result(control, me, "draft", &d1)).unwrap(), (1, true));
        assert_eq!(j.tx(|t| t.record_result(control, me, "draft", &d2)).unwrap(), (2, false));
        j.tx(|t| t.mark_result_sent(control, me, "draft", 2)).unwrap();
        let all = j.tx(|t| t.result_versions(control, me, "draft")).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!((all[0].version, all[0].sent, all[1].version, all[1].sent), (1, true, 2, true));
    }

    // 2. Control-plane admission, result_conflict, finish, A19 & A19t outcomes.
    let shared = hub();
    let key = Key::generate_ed25519("test");
    let mut pol = Policy::default();
    pol.rest.insert("results".into(), serde_json::to_value(vec![spec.clone()]).unwrap());
    let (docket, w_id, run_claude, run_codex, run_plain) = {
        let mut core = shared.lock();
        let docket = open_docket(&mut core);
        let w_id = register_worker_caps(&mut core, "studio", &key, BTreeSet::new(), [IsolationMode::Isolated].into(), true, full_features());
        let oid = GitOid::parse("2222222222222222222222222222222222222222").unwrap();
        let run_claude = accept_git_run(&mut core, &docket, IsolationMode::Isolated, &oid, None, None, pol.clone());
        let run_codex = accept_git_run(&mut core, &docket, IsolationMode::Isolated, &oid, None, None, pol);
        let run_plain = accept_git_run(&mut core, &docket, IsolationMode::Isolated, &oid, None, None, Policy::default());
        let at = core.clock.wall();
        core.store
            .write(|tx| {
                tx.put_blob(refs1[0].digest.hex(), rev1.as_bytes(), &at)?;
                tx.put_blob(refs1[1].digest.hex(), rep.as_bytes(), &at)?;
                tx.put_blob(refs2[0].digest.hex(), rev2.as_bytes(), &at)?;
                for (r, kind) in [(run_claude, AttemptKind::Remote), (run_codex, AttemptKind::Remote), (run_plain, AttemptKind::Remote)] {
                    let me_r = AttemptRef { run: r, n: 1 };
                    cs::insert_attempt(
                        tx.conn(),
                        &cs::NewAttempt {
                            run_id: r,
                            n: 1,
                            worker_id: w_id,
                            kind,
                            phase: AttemptPhase::Running,
                            offer_id: Some(OfferId(cs::new_id())),
                            workspace_key: Some(&format!("git:acme/api:isolated:{me_r}")),
                            placement: None,
                            at: &at,
                        },
                    )?;
                    cs::insert_binding(
                        tx.conn(),
                        &cs::NewBinding {
                            binding_id: crate::execution::ids::BindingId(cs::new_id()),
                            attempt: me_r,
                            generation: 1,
                            worker_id: w_id,
                            instance: "rex-studio",
                            session: Some("s1"),
                            window: None,
                            block: Some(&format!("blk-{}", r.short())),
                            label: "rev",
                            agent_session: None,
                            activation: AttemptKind::Remote.activation(),
                            correlation: Some(crate::execution::ids::CorrelationId(cs::new_id())),
                            state: crate::execution::binding::BindingState::Live,
                            at: &at,
                        },
                    )?;
                    tx.conn().execute("UPDATE exec_runs SET status = 'running', current_n = 1 WHERE run_id = ?1", [r.hex()])?;
                }
                Ok(())
            })
            .unwrap();
        (docket, w_id, run_claude, run_codex, run_plain)
    };

    // Finish refused BEFORE required result admitted.
    let err_fin = dispatch::finish(&shared, &Submitter::Controller(dispatch::ControllerKind::Review), run_claude).unwrap_err();
    assert_eq!(err_fin.code, ErrorCode::InvalidState);

    // Admit v1, test result_conflict on conflicting v1, admit v2.
    {
        let mut core = shared.lock();
        let p = Principal::Worker { worker: w_id, enrollment: 1 };
        let me_c = AttemptRef { run: run_claude, n: 1 };
        let ev1 = wire_event(
            Stream::Attempt { attempt: me_c },
            1,
            &EventBody::ResultReady { name: "draft".into(), version: 1, marker: "READY_TO_POST 2222222".into(), files: refs1.clone(), bundle: None },
        );
        let ev_conflict = wire_event(
            Stream::Attempt { attempt: me_c },
            2,
            &EventBody::ResultReady { name: "draft".into(), version: 1, marker: "READY_TO_POST DIFFERENT".into(), files: refs1.clone(), bundle: None },
        );
        let ev2 = wire_event(
            Stream::Attempt { attempt: me_c },
            3,
            &EventBody::ResultReady { name: "draft".into(), version: 2, marker: "READY_TO_POST 5555555".into(), files: refs2.clone(), bundle: None },
        );
        let b = admit::batch(&mut core, &p, &[ev1, ev_conflict, ev2]).unwrap();
        assert_eq!(b.taken[0].disposition, Disposition::Admitted);
        assert_eq!((b.taken[1].disposition, b.taken[1].reason), (Disposition::Refused, Some(ReasonCode::ResultConflict)));
        assert_eq!(b.taken[2].disposition, Disposition::Admitted);
        let latest = results::latest_admitted(core.store.conn(), run_claude, "draft").unwrap().unwrap();
        assert_eq!((latest.version, latest.marker.as_str()), (2, "READY_TO_POST 5555555"));
    }

    // Finish succeeds now: sets finish_requested_at, keeps desired = Run, queues Command::Finish!
    let finished_st = dispatch::finish(&shared, &Submitter::Controller(dispatch::ControllerKind::Review), run_claude).unwrap();
    assert_eq!(finished_st.desired, Desired::Run);
    {
        let core = shared.lock();
        let c = core.store.conn();
        let fin_at: Option<String> = c.query_row("SELECT finish_requested_at FROM exec_runs WHERE run_id = ?1", [run_claude.hex()], |r| r.get(0)).unwrap();
        assert!(fin_at.is_some(), "dispatch::finish must set exec_runs.finish_requested_at");
        let has_fin_cmd: bool =
            c.query_row("SELECT EXISTS (SELECT 1 FROM exec_outbox WHERE run_id = ?1 AND body LIKE '%\"type\":\"finish\"%')", [run_claude.hex()], |r| r.get(0)).unwrap();
        assert!(has_fin_cmd, "remote finish queues Command::Finish");
    }

    // A19 outcomes:
    // - claude (has admitted draft) -> Completed
    // - codex (missing draft) -> Exited(ResultMissing)
    // - plain (no required results) -> Exited (never Completed)
    {
        let mut core = shared.lock();
        let ctrl = cs::control_id(core.store.conn()).unwrap();
        let p = Principal::Worker { worker: w_id, enrollment: 1 };
        for (r, seq, expect_out, expect_why) in [
            (run_claude, 4u64, Outcome::Completed, ReasonCode::PaneClosed),
            (run_codex, 1u64, Outcome::Exited, ReasonCode::ResultMissing),
            (run_plain, 1u64, Outcome::Exited, ReasonCode::PaneClosed),
        ] {
            let me_r = AttemptRef { run: r, n: 1 };
            let rcpt = sign_receipt(&key, ctrl, w_id, me_r, Outcome::Exited, ReasonCode::PaneClosed);
            let ev = wire_event(Stream::Attempt { attempt: me_r }, seq, &EventBody::Ended { receipt: rcpt });
            let b = admit::batch(&mut core, &p, &[ev]).unwrap();
            assert_eq!(b.taken[0].disposition, Disposition::Admitted);
            let a = cs::attempt(core.store.conn(), me_r).unwrap().unwrap();
            assert_eq!((a.outcome, a.end_reason), (Some(expect_out), Some(expect_why)), "A19 outcome for {r}");
        }
        // Late ResultReady after attempt ended -> stored as `late`!
        let me_codex = AttemptRef { run: run_codex, n: 1 };
        let late_ev = wire_event(
            Stream::Attempt { attempt: me_codex },
            2,
            &EventBody::ResultReady { name: "draft".into(), version: 1, marker: "READY_TO_POST 2222222".into(), files: refs1, bundle: None },
        );
        let b = admit::batch(&mut core, &p, &[late_ev]).unwrap();
        assert_eq!(b.taken[0].disposition, Disposition::Late);
    }

    // 3. A19t outcome + A19t wait for results in `src/agents.rs`!
    {
        let mut core = crate::control::admit::tests::core();
        let d2 = open_docket(&mut core);
        let emb = cs::embedded_worker(core.store.conn()).unwrap().unwrap();
        let mut pol2 = Policy::default();
        pol2.rest.insert("results".into(), serde_json::to_value(vec![spec]).unwrap());
        let oid = GitOid::parse("3333333333333333333333333333333333333333").unwrap();
        let run_emb = accept_git_run(&mut core, &d2, IsolationMode::Isolated, &oid, None, None, pol2);
        let me_emb = AttemptRef { run: run_emb, n: 1 };
        let blk = "block:m4c-wait";
        let at = core.clock.wall();
        core.store
            .write(|tx| {
                cs::insert_attempt(
                    tx.conn(),
                    &cs::NewAttempt {
                        run_id: run_emb,
                        n: 1,
                        worker_id: emb,
                        kind: AttemptKind::Embedded,
                        phase: AttemptPhase::Running,
                        offer_id: Some(OfferId(cs::new_id())),
                        workspace_key: Some(&format!("git:acme/api:isolated:{me_emb}")),
                        placement: None,
                        at: &at,
                    },
                )?;
                cs::insert_binding(
                    tx.conn(),
                    &cs::NewBinding {
                        binding_id: crate::execution::ids::BindingId(cs::new_id()),
                        attempt: me_emb,
                        generation: 1,
                        worker_id: emb,
                        instance: "local",
                        session: Some("s1"),
                        window: None,
                        block: Some(blk),
                        label: "rev",
                        agent_session: None,
                        activation: AttemptKind::Remote.activation(),
                        correlation: Some(crate::execution::ids::CorrelationId(cs::new_id())),
                        state: crate::execution::binding::BindingState::Live,
                        at: &at,
                    },
                )?;
                tx.conn().execute("UPDATE exec_runs SET status = 'running', current_n = 1 WHERE run_id = ?1", [run_emb.hex()])?;
                Ok(())
            })
            .unwrap();
        core.agents.by_block.insert(blk.into(), crate::agents::Tracked::on_for_test(&d2, "claude"));
        core.mirror.gone.insert(blk.into());
        crate::agents::reconcile(&mut core, [blk.to_string()]);
        // Hold results as unfinished: after 6 s GRACE, pane is STILL held (waiting for results)!
        crate::agents::TEST_RESULTS_FINISHED.with(|c| *c.borrow_mut() = Some(false));
        crate::agents::pass(crate::agents::GRACE);
        crate::agents::tick(&mut core);
        assert!(core.agents.by_block.contains_key(blk), "A19t must wait past GRACE while worker::results is unfinished");
        // Mark results finished -> next tick releases immediately with Exited(ResultMissing)!
        crate::agents::TEST_RESULTS_FINISHED.with(|c| *c.borrow_mut() = Some(true));
        crate::agents::tick(&mut core);
        crate::agents::TEST_RESULTS_FINISHED.with(|c| *c.borrow_mut() = None);
        assert!(!core.agents.by_block.contains_key(blk), "A19t releases once worker::results finishes");
        let a = cs::attempt(core.store.conn(), me_emb).unwrap().unwrap();
        assert_eq!((a.phase, a.outcome, a.end_reason), (AttemptPhase::Ended, Some(Outcome::Exited), Some(ReasonCode::ResultMissing)));

        // Also check A19t with required result admitted -> Completed! (Fresh docket since d2 became done when its last agent left.)
        let d3 = open_docket(&mut core);
        let run_emb2 = accept_git_run(
            &mut core,
            &d3,
            IsolationMode::Isolated,
            &oid,
            None,
            None,
            Policy {
                rest: [(
                    "results".into(),
                    serde_json::to_value(vec![ResultSpec {
                        name: "draft".into(),
                        marker: Marker { file: "R".into(), prefix: "OK".into() },
                        files: vec![],
                        bundle: false,
                        required: true,
                    }])
                    .unwrap(),
                )]
                .into_iter()
                .collect(),
                ..Default::default()
            },
        );
        let me_emb2 = AttemptRef { run: run_emb2, n: 1 };
        let blk2 = "block:m4c-ok";
        core.store
            .write(|tx| {
                cs::insert_attempt(
                    tx.conn(),
                    &cs::NewAttempt {
                        run_id: run_emb2,
                        n: 1,
                        worker_id: emb,
                        kind: AttemptKind::Embedded,
                        phase: AttemptPhase::Running,
                        offer_id: Some(OfferId(cs::new_id())),
                        workspace_key: Some(&format!("git:acme/api:isolated:{me_emb2}")),
                        placement: None,
                        at: &at,
                    },
                )?;
                cs::insert_binding(
                    tx.conn(),
                    &cs::NewBinding {
                        binding_id: crate::execution::ids::BindingId(cs::new_id()),
                        attempt: me_emb2,
                        generation: 1,
                        worker_id: emb,
                        instance: "local",
                        session: Some("s1"),
                        window: None,
                        block: Some(blk2),
                        label: "rev",
                        agent_session: None,
                        activation: AttemptKind::Remote.activation(),
                        correlation: Some(crate::execution::ids::CorrelationId(cs::new_id())),
                        state: crate::execution::binding::BindingState::Live,
                        at: &at,
                    },
                )?;
                tx.conn().execute(
                    "INSERT INTO exec_results (run_id, n, name, version, marker, files, disposition, at) VALUES (?1, 1, 'draft', 1, 'OK', '[]', 'admitted', ?2)",
                    params![run_emb2.hex(), at],
                )?;
                tx.conn().execute("UPDATE exec_runs SET status = 'running', current_n = 1 WHERE run_id = ?1", [run_emb2.hex()])?;
                Ok(())
            })
            .unwrap();
        core.commit(&[Who::Hub], |tx, s| agent_tx::release_only(tx, s, &d3, blk2, "pane closed", TrackerEnd::new(ReasonCode::PaneClosed))).unwrap();
        let a2 = cs::attempt(core.store.conn(), me_emb2).unwrap().unwrap();
        assert_eq!((a2.outcome, a2.end_reason), (Some(Outcome::Completed), Some(ReasonCode::PaneClosed)));
    }
    let _ = docket;
}

// ---- Test 9: Settle beyond embedded, Refresh/Refreshed, feature gating & replay --------

#[tokio::test]
async fn m4_settle_beyond_embedded_refresh_and_v19_feature_gating() {
    let git = GitFixture::new("refresh-v19");
    let shared = hub();
    let control = cs::control_id(shared.lock().store.conn()).unwrap();
    let bsettings = git.bundle_settings();

    // 1. Settle beyond embedded: A27 (resolve) & A28 (mark_lost) on remote dispatched attempts queue Settle!
    {
        let mut core = shared.lock();
        let docket = open_docket(&mut core);
        let key = Key::generate_ed25519("test");
        let w_id = register_worker_caps(&mut core, "studio", &key, BTreeSet::new(), [IsolationMode::Writable].into(), true, full_features());
        let run = accept_git_run(&mut core, &docket, IsolationMode::Writable, &git.c1, None, Some("build:D-settle".into()), Policy::default());
        let me = AttemptRef { run, n: 1 };
        let at = core.clock.wall();
        core.store
            .write(|tx| {
                cs::insert_attempt(
                    tx.conn(),
                    &cs::NewAttempt {
                        run_id: run,
                        n: 1,
                        worker_id: w_id,
                        kind: AttemptKind::Remote,
                        phase: AttemptPhase::Unknown,
                        offer_id: Some(OfferId(cs::new_id())),
                        workspace_key: Some("git:acme/api:writable:build:D-settle"),
                        placement: None,
                        at: &at,
                    },
                )?;
                tx.conn().execute("UPDATE exec_runs SET status = 'running', current_n = 1 WHERE run_id = ?1", [run.hex()])?;
                Ok(())
            })
            .unwrap();
        core.commit(&[Who::Hub], |tx, s| {
            let r = cs::run(tx.conn(), run)?.unwrap();
            let a = cs::attempt(tx.conn(), me)?.unwrap();
            let step = tr::step(&a.attempt(), &Event::MarkLost, Actor::Owner).unwrap();
            admit::apply(tx, s, &r, &a, step, admit::Effects { end: Some(admit::End::new(Outcome::Lost, ReasonCode::Lost)), by: Some("owner".into()), ..Default::default() })
        })
        .unwrap();
        let settle_body: String =
            core.store.conn().query_row("SELECT body FROM exec_outbox WHERE run_id = ?1 AND body LIKE '%\"type\":\"settle\"%'", [run.hex()], |r| r.get(0)).unwrap();
        let wc: WireCommand = serde_json::from_str(&settle_body).unwrap();
        match wc.body {
            Command::Settle(s) => assert_eq!((s.outcome, s.workspace), (Outcome::Lost, Some(WorkspaceDisposition::Kept))),
            other => panic!("expected Settle, got {other:?}"),
        }
    }

    // 2. Refresh fetches `c2` into `refs/wh/round-head` without touching HEAD (`c1`) or dirty working tree,
    //    and journals `Refreshed` ONLY when `control_supports("refresh.v1")`!
    let w = standin_worker(&git.root, "refresh", Some(git.clone.clone()), git.env.clone(), &shared);
    let a = AttemptRef { run: RunId(random_id()), n: 1 };
    let offer = OfferId(random_id());
    let ws = WorkspaceSpec::Git { repo: "acme/api".into(), base: Some(git.c1.clone()), head: git.c1.clone(), mode: IsolationMode::Isolated, lineage: None };
    w.apply(
        control,
        &wire_cmd(
            1,
            Lane::Run,
            Some(a),
            Command::Offer(wire::Offer {
                offer,
                attempt: a,
                spec_digest: Digest::of(b"ref"),
                docket: "D-ref".into(),
                role: RoleSpec { kind: RoleKind::Reviewer, instance: None, label: None, round: None },
                agent: AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
                workspace: ws.clone(),
                workspace_key: crate::execution::workspace::WorkspaceKey(dispatch::workspace_key(&ws, w.worker, a)),
                resources: Resources { slots: 1 },
                ttl_ms: 60_000,
            }),
        ),
    )
    .await
    .unwrap();
    w.apply(
        control,
        &wire_cmd(
            2,
            Lane::Run,
            Some(a),
            Command::Prepare(wire::Prepare {
                offer,
                attempt: a,
                source: Some(CodeSource::LocalClone { repo: "acme/api".into() }),
                inputs: vec![],
                lease_ms: 60_000,
                checkpoint: None,
                lineage_generation: None,
                offer_context: None,
            }),
        ),
    )
    .await
    .unwrap();
    let wt = wait_prepared(&w, control, a).await;
    // Dirty the worktree so we prove Refresh doesn't touch it.
    std::fs::write(Path::new(&wt).join("scratch.txt"), "keep me\n").unwrap();
    let thin = bundles::make_with(&shared, &bsettings, "acme/api", Some(&git.c1), &git.c2, false, "refs/wh/round-head").await.unwrap();
    // Without refresh.v1 negotiated -> fetches ref, journals NO Refreshed event.
    set_worker_features(&w, control, ["activation.exec_gate".to_string()].into());
    w.apply(
        control,
        &wire_cmd(3, Lane::Control, Some(a), Command::Refresh(wire::Refresh { attempt: a, source: thin.clone(), head: git.c2.clone(), git_ref: "refs/wh/round-head".into() })),
    )
    .await
    .unwrap();
    for _ in 0..100 {
        let ok = ProcCommand::new("git").arg("-C").arg(&wt).args(["rev-parse", "--verify", "refs/wh/round-head"]).output().is_ok_and(|o| o.status.success());
        if ok {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(git_in(Path::new(&wt), &git.env, &["rev-parse", "refs/wh/round-head"]), git.c2.as_str());
    assert_eq!(git_in(Path::new(&wt), &git.env, &["rev-parse", "HEAD"]), git.c1.as_str(), "Refresh must not move HEAD");
    assert_eq!(std::fs::read_to_string(Path::new(&wt).join("scratch.txt")).unwrap(), "keep me\n");
    let unacked_no_feat = w.journal(|j| j.unacked(control)).unwrap();
    assert!(!unacked_no_feat.iter().any(|e| e.bytes.contains("\"refreshed\"")), "must not journal Refreshed without refresh.v1");

    // With refresh.v1 negotiated -> journals Refreshed!
    set_worker_features(&w, control, full_features());
    w.apply(
        control,
        &wire_cmd(4, Lane::Control, Some(a), Command::Refresh(wire::Refresh { attempt: a, source: thin, head: git.c2.clone(), git_ref: "refs/wh/round-head".into() })),
    )
    .await
    .unwrap();
    for _ in 0..100 {
        if w.journal(|j| j.unacked(control)).unwrap().iter().any(|e| e.bytes.contains("\"refreshed\"")) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let unacked = w.journal(|j| j.unacked(control)).unwrap();
    assert!(unacked.iter().any(|e| e.bytes.contains("\"refreshed\"") && e.bytes.contains(git.c2.as_str())), "journals Refreshed when refresh.v1 negotiated");

    // 3. Feature-gated outbox_push + downgrade supersede + replay on re-register!
    let caller = Caller::new(&shared, "v19-worker", laptop_key());
    let mut r = caller.register_body(BootId(random_id()), "host-v19");
    r.minor_max = 1;
    r.capabilities.as_mut().unwrap().features = full_features();
    let (st, _, b) = send(&shared, caller.request("POST", "/worker/v1/register", &serde_json::to_vec(&r).unwrap())).await;
    assert_eq!(st, StatusCode::OK);
    let w1: Welcome = serde_json::from_slice(&b).unwrap();
    assert!(w1.features.contains("lineages.v1"));
    // Queue ReleaseLineage while feature is supported.
    {
        let core = shared.lock();
        cs::outbox_push(
            core.store.conn(),
            &cs::worker_principal(caller.worker),
            Lane::Control,
            None,
            None,
            Command::ReleaseLineage(wire::ReleaseLineage { lineage: "build:D-v19".into(), generation: 1 }),
            &core.clock.wall(),
        )
        .unwrap();
    }
    // Downgrade worker to minor 0 -> supersedes ReleaseLineage in place and records it in exec_outbox_superseded!
    r.minor_max = 0;
    r.capabilities.as_mut().unwrap().features = ["activation.exec_gate".to_string()].into();
    let (st, _, _) = send(&shared, caller.request("POST", "/worker/v1/register", &serde_json::to_vec(&r).unwrap())).await;
    assert_eq!(st, StatusCode::OK);
    {
        let core = shared.lock();
        let sup = cs::outbox_superseded(core.store.conn(), &cs::worker_principal(caller.worker), cs::SUPERSEDED_FEATURE).unwrap();
        assert_eq!(sup.len(), 1, "ReleaseLineage recorded as superseded");
        // Pushing a new ReleaseLineage while downgraded is refused!
        let err = cs::outbox_push(
            core.store.conn(),
            &cs::worker_principal(caller.worker),
            Lane::Control,
            None,
            None,
            Command::ReleaseLineage(wire::ReleaseLineage { lineage: "build:D-v19".into(), generation: 2 }),
            &core.clock.wall(),
        )
        .unwrap_err();
        assert!(matches!(err, cs::OutboxError::UnsupportedFeature { feature: "lineages.v1", .. }));
    }
    // Re-register with lineages.v1 restored -> requeues ReleaseLineage and clears superseded row!
    r.minor_max = 1;
    r.capabilities.as_mut().unwrap().features = full_features();
    let (st, _, _) = send(&shared, caller.request("POST", "/worker/v1/register", &serde_json::to_vec(&r).unwrap())).await;
    assert_eq!(st, StatusCode::OK);
    {
        let core = shared.lock();
        let c = core.store.conn();
        let sup = cs::outbox_superseded(c, &cs::worker_principal(caller.worker), cs::SUPERSEDED_FEATURE).unwrap();
        assert!(sup.is_empty(), "superseded row cleared after replay");
        let replayed: bool = c
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM exec_outbox WHERE principal = ?1 AND state = 'pending' AND body LIKE '%\"type\":\"release_lineage\"%' AND body LIKE '%build:D-v19%')",
                [cs::worker_principal(caller.worker)],
                |x| x.get(0),
            )
            .unwrap();
        assert!(replayed, "ReleaseLineage replayed on feature restoration");
    }
}

// ---- Test 10: Kill points `checkpoint.cut`, `results.admit`, `lineage.move` with real restarts --------------

fn file_hub(db_path: &Path) -> Shared {
    let store = crate::store::Store::open(db_path).unwrap();
    let mut core = Core::new(store, crate::record::keys::Keyring::in_memory(), "you").unwrap();
    core.images_dir = db_path.parent().unwrap().join("images");
    Shared::new(core)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m4_kill_points_checkpoint_cut_results_admit_and_lineage_move() {
    let git = GitFixture::new("kills");
    let db_path = git.root.join("hub.db");
    let shared = file_hub(&db_path);
    let control = cs::control_id(shared.lock().store.conn()).unwrap();

    // 1. Kill point `checkpoint.cut`: panic mid-cut, REBOOT worker from disk, recover_pending completes cleanly!
    {
        let w = standin_worker(&git.root, "kill-cp", Some(git.clone.clone()), git.env.clone(), &shared);
        set_worker_features(&w, control, full_features());
        let me = AttemptRef { run: RunId(random_id()), n: 1 };
        let pending = wcp::PendingCut {
            control,
            attempt: me,
            lineage: "build:D-kill".into(),
            generation: 1,
            repo: "acme/api".into(),
            base: git.c1.clone(),
            worktree: git.clone.display().to_string(),
        };
        let hit = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = crate::fault::arm_test_kill("checkpoint.cut");
            tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(wcp::cut(&w, &pending)))
        }));
        assert!(hit.is_err(), "checkpoint.cut kill point must panic");
        assert!(!w.journal(|j| j.metas(wcp::PENDING_PREFIX)).unwrap().is_empty());
        assert!(!w.journal(|j| j.unacked(control)).unwrap().iter().any(|e| e.bytes.contains("checkpoint_ready")));
        drop(w);

        // Reboot a fresh Worker on the exact same journal directory!
        let w_reboot = standin_worker(&git.root, "kill-cp", Some(git.clone.clone()), git.env.clone(), &shared);
        set_worker_features(&w_reboot, control, full_features());
        let recovered = wcp::recover_pending(&w_reboot).await.unwrap();
        assert_eq!(recovered.len(), 1);
        assert!(w_reboot.journal(|j| j.metas(wcp::PENDING_PREFIX)).unwrap().is_empty());
        assert!(w_reboot.journal(|j| j.unacked(control)).unwrap().iter().any(|e| e.bytes.contains("checkpoint_ready")));
    }

    // 2. Kill point `results.admit`: panic rolls back SQLite tx, REOPEN store from disk, resend succeeds!
    let (res_run, res_p, res_ev) = {
        let mut core = shared.lock();
        let docket = open_docket(&mut core);
        let key = Key::generate_ed25519("test");
        let w_id = register_worker_caps(&mut core, "kill-res", &key, BTreeSet::new(), [IsolationMode::Isolated].into(), true, full_features());
        let run = accept_git_run(&mut core, &docket, IsolationMode::Isolated, &git.c1, None, None, Policy::default());
        let me = AttemptRef { run, n: 1 };
        let at = core.clock.wall();
        let blob = b"result body";
        let bd = Digest::of(blob);
        core.store
            .write(|tx| {
                tx.put_blob(bd.hex(), blob, &at)?;
                cs::insert_attempt(
                    tx.conn(),
                    &cs::NewAttempt {
                        run_id: run,
                        n: 1,
                        worker_id: w_id,
                        kind: AttemptKind::Remote,
                        phase: AttemptPhase::Running,
                        offer_id: Some(OfferId(cs::new_id())),
                        workspace_key: Some(&format!("git:acme/api:isolated:{me}")),
                        placement: None,
                        at: &at,
                    },
                )?;
                tx.conn().execute("UPDATE exec_runs SET status = 'running', current_n = 1 WHERE run_id = ?1", [run.hex()])?;
                Ok(())
            })
            .unwrap();
        let p = Principal::Worker { worker: w_id, enrollment: 1 };
        let ev = wire_event(
            Stream::Attempt { attempt: me },
            1,
            &EventBody::ResultReady {
                name: "draft".into(),
                version: 1,
                marker: "READY_TO_POST 111".into(),
                files: vec![FileRef { path: "r.json".into(), digest: bd, bytes: blob.len() as u64 }],
                bundle: None,
            },
        );
        let hit = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = crate::fault::arm_test_kill("results.admit");
            admit::batch(&mut core, &p, std::slice::from_ref(&ev))
        }));
        assert!(hit.is_err(), "results.admit kill point must panic");
        (run, p, ev)
    };
    drop(shared);

    // Reopen hub store from disk after `results.admit` crash!
    let shared = file_hub(&db_path);
    {
        let mut core = shared.lock();
        let rows: i64 = core.store.conn().query_row("SELECT COUNT(*) FROM exec_results WHERE run_id = ?1", [res_run.hex()], |r| r.get(0)).unwrap();
        assert_eq!(rows, 0, "rolled back cleanly on crash at results.admit across reopen");
        let b = admit::batch(&mut core, &res_p, &[res_ev]).unwrap();
        assert_eq!(b.taken[0].disposition, Disposition::Admitted);
        let rows: i64 = core.store.conn().query_row("SELECT COUNT(*) FROM exec_results WHERE run_id = ?1", [res_run.hex()], |r| r.get(0)).unwrap();
        assert_eq!(rows, 1);
    }

    // 3. Kill point `lineage.move`: panic after commit, REOPEN store from disk, verify moving state + ReleaseLineage, and drive to Prepare!
    let (w1_id, w2_id, cp_d, run_move) = {
        let mut core = shared.lock();
        let docket = open_docket(&mut core);
        let k1 = Key::generate_ed25519("test");
        let k2 = Key::generate_ed25519("test");
        let w1 = register_worker_caps(&mut core, "kill-lin-1", &k1, BTreeSet::new(), [IsolationMode::Writable].into(), true, full_features());
        let w2 = register_worker_caps(&mut core, "kill-lin-2", &k2, BTreeSet::new(), [IsolationMode::Writable].into(), true, full_features());
        let run1 = accept_git_run(&mut core, &docket, IsolationMode::Writable, &git.c1, None, Some("build:D-kmove".into()), Policy::default());
        let me1 = AttemptRef { run: run1, n: 1 };
        let at = core.clock.wall();
        let bundle_bytes = b"dummy bundle bytes";
        let bd = Digest::of(bundle_bytes);
        let cp = Checkpoint {
            v: 1,
            lineage: "build:D-kmove".into(),
            generation: 1,
            repo: "acme/api".into(),
            base: git.c1.clone(),
            tip: git.c1.clone(),
            bundle: crate::execution::workspace::ReturnBundle {
                digest: bd.clone(),
                bytes: bundle_bytes.len() as u64,
                base: git.c1.clone(),
                refs: [("refs/heads/wh/D-kmove".into(), git.c1.clone())].into(),
            },
            dirty: vec![],
            files: None,
            excluded: vec![],
            tree: Digest::of(b"t"),
            creator: me1,
            worker: w1,
            at: at.clone(),
        };
        let raw = serde_json::to_vec(&cp).unwrap();
        let cp_d = Digest::of(&raw);
        let full_src = CodeSource::Bundle { digest: bd.clone(), bytes: bundle_bytes.len() as u64, refs: cp.bundle.refs.clone(), base: None };
        let cache_key = bundles::cache_key("acme/api", None, &git.c1, true);
        core.store
            .write(|tx| {
                tx.put_blob(bd.hex(), bundle_bytes, &at)?;
                tx.put_blob(cp_d.hex(), &raw, &at)?;
                tx.conn().execute("INSERT OR REPLACE INTO meta (k, v) VALUES (?1, ?2)", params![cache_key, serde_json::to_string(&full_src)?])?;
                tx.conn().execute("UPDATE exec_runs SET status = 'ended', desired = 'stop' WHERE run_id = ?1", [run1.hex()])?;
                tx.conn().execute(
                    "INSERT INTO exec_checkpoints (digest, lineage, generation, run_id, n, worker_id, tip, tree, state, at) VALUES (?1, 'build:D-kmove', 1, ?2, 1, ?3, ?4, ?5, 'verified', ?6)",
                    params![cp_d.as_str(), run1.hex(), w1.hex(), git.c1.as_str(), cp.tree.as_str(), at],
                )?;
                tx.conn().execute(
                    "UPDATE exec_lineages SET worker_id = ?1, checkpoint = ?2, last_writer_run = ?3, last_writer_n = 1 WHERE lineage = 'build:D-kmove'",
                    params![w1.hex(), cp_d.as_str(), run1.hex()],
                )?;
                Ok(())
            })
            .unwrap();
        let run2 = accept_git_run(&mut core, &docket, IsolationMode::Writable, &git.c1, None, Some("build:D-kmove".into()), Policy::default());
        let hit = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = crate::fault::arm_test_kill("lineage.move");
            let _ = lineages::move_lineage(&mut core, "build:D-kmove", &MoveReq { expected_checkpoint: Some(cp_d.clone()), ..Default::default() });
        }));
        assert!(hit.is_err(), "lineage.move kill point must panic");
        (w1, w2, cp_d, run2)
    };
    drop(shared);

    // Reopen hub store from disk after `lineage.move` crash and drive all the way to Prepare!
    let shared = file_hub(&db_path);
    {
        let mut core = shared.lock();
        let lin = lineages::get(core.store.conn(), "build:D-kmove").unwrap().unwrap();
        assert_eq!((lin.state, lin.generation, lin.prev_worker), (LineageState::Moving, 2, Some(w1_id)));
        let has_rel: bool = core
            .store
            .conn()
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM exec_outbox WHERE principal = ?1 AND state = 'pending' AND body LIKE '%\"type\":\"release_lineage\"%')",
                [cs::worker_principal(w1_id)],
                |r| r.get(0),
            )
            .unwrap();
        assert!(has_rel, "ReleaseLineage persisted across restart");

        let at = core.clock.wall();
        let offer_id = OfferId(cs::new_id());
        core.store
            .write(|tx| {
                cs::insert_attempt(
                    tx.conn(),
                    &cs::NewAttempt {
                        run_id: run_move,
                        n: 1,
                        worker_id: w2_id,
                        kind: AttemptKind::Remote,
                        phase: AttemptPhase::Reserved,
                        offer_id: Some(offer_id),
                        workspace_key: Some("git:acme/api:writable:build:D-kmove"),
                        placement: None,
                        at: &at,
                    },
                )?;
                tx.conn().execute("UPDATE exec_runs SET status = 'running', current_n = 1 WHERE run_id = ?1", [run_move.hex()])?;
                Ok(())
            })
            .unwrap();
        dispatch::drive(&mut core).unwrap();
        let prep_raw: String =
            core.store.conn().query_row("SELECT body FROM exec_outbox WHERE run_id = ?1 AND n = 1 AND body LIKE '%\"type\":\"prepare\"%'", [run_move.hex()], |r| r.get(0)).unwrap();
        let wc: WireCommand = serde_json::from_str(&prep_raw).unwrap();
        let Command::Prepare(p) = wc.body else { panic!("expected Prepare after restart") };
        assert_eq!(p.checkpoint, Some(cp_d), "Prepare after lineage.move crash carries restored checkpoint");
        assert_eq!(p.lineage_generation, Some(2), "Prepare after lineage.move crash carries bumped generation 2");
    }
}

// ---- Test helpers ----------------------------------------------------------------------

fn set_worker_features(w: &Worker, control: ControlId, features: BTreeSet<String>) {
    w.set_test_features(control, features);
}

async fn wait_prepared(w: &Worker, control: ControlId, a: AttemptRef) -> String {
    wait_prepared_full(w, control, a).await.0
}

async fn wait_prepared_full(w: &Worker, control: ControlId, a: AttemptRef) -> (String, Option<GitOid>, Option<Digest>) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let events = w.journal(|j| j.unacked(control)).unwrap();
        for ev in events {
            if ev.stream == (Stream::Attempt { attempt: a })
                && let Ok(body) = serde_json::from_str::<EventBody>(&ev.bytes)
            {
                match body {
                    EventBody::Prepared { cwd, head, tree } => return (cwd, head, tree),
                    EventBody::PrepareFailed { reason, detail, .. } => panic!("unexpected PrepareFailed({reason:?}): {detail}"),
                    _ => {}
                }
            }
        }
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for Prepared on {a}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn wait_prepare_failed(w: &Worker, control: ControlId, a: AttemptRef) -> (ReasonCode, bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let events = w.journal(|j| j.unacked(control)).unwrap();
        for ev in events {
            if ev.stream == (Stream::Attempt { attempt: a })
                && let Ok(EventBody::PrepareFailed { reason, permanent, .. }) = serde_json::from_str::<EventBody>(&ev.bytes)
            {
                return (reason, permanent);
            }
        }
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for PrepareFailed on {a}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

// ---- Regression probes: symlinks, lineages, blobs and owner commands -------------------

/// P1: a symlink chain whose targets look inside lexically must NOT
/// escape the worktree in `apply_and_verify` (write, delete, or excluded removal).
#[test]
fn probe_p1_symlink_chain_does_not_escape_worktree_in_apply_and_verify() {
    let root = std::env::temp_dir().join(format!("wh-m4c-probe-p1-{}", random_id().short()));
    let wt = root.join("wt");
    std::fs::create_dir_all(&wt).unwrap();
    std::fs::create_dir_all(root.join("victim_dir/deep")).unwrap();
    std::fs::write(root.join("victim_dir/deep/keep.txt"), b"precious").unwrap();
    std::fs::write(root.join("victim_file.txt"), b"precious").unwrap();

    let entries: Vec<(&str, u32, &[u8])> = vec![("sub/b", 0o120000, b".."), ("sub/c", 0o120000, b"b/.."), ("sub/c/escaped.txt", 0o100644, b"pwned\n")];
    let tar = wcp::pack(entries.iter().map(|(p, m, b)| (*p, *m, *b))).unwrap();
    let mut dirty: Vec<FileChange> =
        entries.iter().map(|(p, m, b)| FileChange::Write { path: p.to_string(), mode: *m, digest: Digest::of(b), bytes: b.len() as u64, untracked: true }).collect();
    dirty.push(FileChange::Delete { path: "sub/c/victim_file.txt".into() });
    let oid = GitOid::parse("1111111111111111111111111111111111111111").unwrap();
    let cp = Checkpoint {
        v: 1,
        lineage: "build:D-p1".into(),
        generation: 1,
        repo: "acme/api".into(),
        base: oid.clone(),
        tip: oid.clone(),
        bundle: crate::execution::workspace::ReturnBundle { digest: Digest::of(b"x"), bytes: 1, base: oid.clone(), refs: BTreeMap::new() },
        dirty,
        files: Some(Digest::of(&tar)),
        excluded: vec![crate::execution::workspace::Excluded { path: "sub/c/victim_dir".into(), why: ExcludeWhy::Ignored }],
        tree: Digest::of(b"whatever"),
        creator: AttemptRef { run: RunId(random_id()), n: 1 },
        worker: WorkerId(random_id()),
        at: "2026-12-15T00:00:00.000Z".into(),
    };
    let res = wcp::apply_and_verify(&wt, &cp, Some(&tar));
    let escaped = root.join("escaped.txt").exists();
    let victim_file_gone = !root.join("victim_file.txt").exists();
    let victim_dir_gone = !root.join("victim_dir").exists();
    let _ = std::fs::remove_dir_all(&root);
    assert!(res.is_err(), "crafted symlink escape must be refused");
    assert!(!escaped, "crafted checkpoint wrote outside the worktree");
    assert!(!victim_file_gone, "crafted checkpoint deleted a file outside the worktree");
    assert!(!victim_dir_gone, "crafted checkpoint removed a directory outside the worktree");
}

/// P2: an attempt on lineage A handing in a CheckpointReady whose
/// manifest names lineage B is stored `late` and never moves B's pointer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_p2_cross_lineage_checkpoint_is_refused_and_leaves_pointer_unchanged() {
    let git = GitFixture::new("p2");
    let shared = hub();
    let bsettings = git.bundle_settings();
    let key = Key::generate_ed25519("test");
    let (w_id, me_a, _me_b, cp_b) = {
        let mut core = shared.lock();
        let docket = open_docket(&mut core);
        let w_id = register_worker_caps(&mut core, "mbp", &key, ["acme/api".to_string()].into(), [IsolationMode::Writable].into(), true, full_features());
        let run_a = accept_git_run(&mut core, &docket, IsolationMode::Writable, &git.c1, Some(git.c1.clone()), Some("build:D-A".into()), Policy::default());
        let run_b = accept_git_run(&mut core, &docket, IsolationMode::Writable, &git.c1, Some(git.c1.clone()), Some("build:D-B".into()), Policy::default());
        let me_a = AttemptRef { run: run_a, n: 1 };
        let me_b = AttemptRef { run: run_b, n: 1 };
        let at = core.clock.wall();
        let c = core.store.conn();
        for (me, key_s) in [(me_a, "git:acme/api:writable:build:D-A"), (me_b, "git:acme/api:writable:build:D-B")] {
            cs::insert_attempt(
                c,
                &cs::NewAttempt {
                    run_id: me.run,
                    n: 1,
                    worker_id: w_id,
                    kind: AttemptKind::Remote,
                    phase: AttemptPhase::Running,
                    offer_id: Some(OfferId(cs::new_id())),
                    workspace_key: Some(key_s),
                    placement: None,
                    at: &at,
                },
            )
            .unwrap();
        }
        c.execute("UPDATE exec_lineages SET writer_seq = 4 WHERE lineage = 'build:D-A'", []).unwrap();
        lineages::on_a5(c, "build:D-A", w_id, me_a, false, &at).unwrap();
        lineages::on_a11(c, "build:D-A", me_a, &at).unwrap();
        lineages::on_a5(c, "build:D-B", w_id, me_b, false, &at).unwrap();
        lineages::on_a11(c, "build:D-B", me_b, &at).unwrap();
        let cp_b = Digest::of(b"cp-b");
        c.execute(
            "INSERT INTO exec_checkpoints (digest, lineage, generation, run_id, n, worker_id, tip, tree, state, at) VALUES (?1, 'build:D-B', 1, ?2, 1, ?3, ?4, ?5, 'verified', ?6)",
            params![cp_b.as_str(), me_b.run.hex(), w_id.hex(), git.c1.as_str(), Digest::of(b"t").as_str(), at],
        )
        .unwrap();
        c.execute("UPDATE exec_lineages SET checkpoint = ?1 WHERE lineage = 'build:D-B'", [cp_b.as_str()]).unwrap();
        (w_id, me_a, me_b, cp_b)
    };
    let (bundle_bytes, refs, _) = bundles::cut_bundle(&git.clone, Path::new("git"), &git.env, Some(&git.c1), &git.c2, false, "refs/heads/wh/D-B").unwrap();
    let tree = wcp::compute_worktree_tree(&git.clone).unwrap();
    let cp = Checkpoint {
        v: 1,
        lineage: "build:D-B".into(),
        generation: 1,
        repo: "acme/api".into(),
        base: git.c1.clone(),
        tip: git.c2.clone(),
        bundle: crate::execution::workspace::ReturnBundle { digest: Digest::of(&bundle_bytes), bytes: bundle_bytes.len() as u64, base: git.c1.clone(), refs },
        dirty: vec![],
        files: None,
        excluded: vec![],
        tree,
        creator: me_a,
        worker: w_id,
        at: "2026-12-15T00:00:00.000Z".into(),
    };
    let raw = serde_json::to_vec(&cp).unwrap();
    let cpd = Digest::of(&raw);
    let (disp, _) = {
        let mut core = shared.lock();
        let at = core.clock.wall();
        core.store
            .write(|tx| {
                tx.put_blob(Digest::of(&bundle_bytes).hex(), &bundle_bytes, &at)?;
                tx.put_blob(cpd.hex(), &raw, &at)?;
                checkpoints::take(tx, w_id, me_a, &cpd, &at)
            })
            .unwrap()
    };
    assert_eq!(disp, crate::control::admit::Disposition::Late);
    let out = checkpoints::verify_with(&shared, &bsettings, &cpd).await.unwrap();
    assert_eq!(out, checkpoints::VerifyOutcome::Skipped);
    let ptr = lineages::get(shared.lock().store.conn(), "build:D-B").unwrap().unwrap().checkpoint;
    assert_eq!(ptr.as_ref(), Some(&cp_b), "B's pointer must stay unchanged");
}

/// P3: a CheckpointReady from an older generation is stored `late` and
/// never runs scratch apply or moves the pointer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_p3_stale_generation_checkpoint_never_moves_pointer() {
    let git = GitFixture::new("p3");
    let shared = hub();
    let bsettings = git.bundle_settings();
    let key = Key::generate_ed25519("test");
    let (w_id, me) = {
        let mut core = shared.lock();
        let docket = open_docket(&mut core);
        let w_id = register_worker_caps(&mut core, "mbp", &key, ["acme/api".to_string()].into(), [IsolationMode::Writable].into(), true, full_features());
        let run = accept_git_run(&mut core, &docket, IsolationMode::Writable, &git.c1, Some(git.c1.clone()), Some("build:D-P3".into()), Policy::default());
        let me = AttemptRef { run, n: 1 };
        let at = core.clock.wall();
        let c = core.store.conn();
        cs::insert_attempt(
            c,
            &cs::NewAttempt {
                run_id: run,
                n: 1,
                worker_id: w_id,
                kind: AttemptKind::Remote,
                phase: AttemptPhase::Running,
                offer_id: Some(OfferId(cs::new_id())),
                workspace_key: Some("git:acme/api:writable:build:D-P3"),
                placement: None,
                at: &at,
            },
        )
        .unwrap();
        lineages::on_a5(c, "build:D-P3", w_id, me, false, &at).unwrap();
        lineages::on_a11(c, "build:D-P3", me, &at).unwrap();
        c.execute("UPDATE exec_lineages SET generation = 2 WHERE lineage = 'build:D-P3'", []).unwrap();
        (w_id, me)
    };
    let (bundle_bytes, refs, _) = bundles::cut_bundle(&git.clone, Path::new("git"), &git.env, Some(&git.c1), &git.c2, false, "refs/heads/wh/D-P3").unwrap();
    let tree = wcp::compute_worktree_tree(&git.clone).unwrap();
    let cp = Checkpoint {
        v: 1,
        lineage: "build:D-P3".into(),
        generation: 1,
        repo: "acme/api".into(),
        base: git.c1.clone(),
        tip: git.c2.clone(),
        bundle: crate::execution::workspace::ReturnBundle { digest: Digest::of(&bundle_bytes), bytes: bundle_bytes.len() as u64, base: git.c1.clone(), refs },
        dirty: vec![],
        files: None,
        excluded: vec![],
        tree,
        creator: me,
        worker: w_id,
        at: "2026-12-15T00:00:00.000Z".into(),
    };
    let raw = serde_json::to_vec(&cp).unwrap();
    let cpd = Digest::of(&raw);
    let (disp, _) = {
        let mut core = shared.lock();
        let at = core.clock.wall();
        core.store
            .write(|tx| {
                tx.put_blob(Digest::of(&bundle_bytes).hex(), &bundle_bytes, &at)?;
                tx.put_blob(cpd.hex(), &raw, &at)?;
                checkpoints::take(tx, w_id, me, &cpd, &at)
            })
            .unwrap()
    };
    assert_eq!(disp, crate::control::admit::Disposition::Late);
    let out = checkpoints::verify_with(&shared, &bsettings, &cpd).await.unwrap();
    let ptr = lineages::get(shared.lock().store.conn(), "build:D-P3").unwrap().unwrap().checkpoint;
    assert_eq!(out, checkpoints::VerifyOutcome::Skipped);
    assert_eq!(ptr, None);
}

/// P4: a blob PUT or GET naming an attempt that another worker holds is refused.
#[tokio::test]
async fn probe_p4_blob_put_for_another_workers_attempt_is_refused() {
    let shared = hub();
    let caller = Caller::new(&shared, "mbp", laptop_key());
    let mut r = caller.register_body(BootId(random_id()), "host-mbp");
    r.minor_max = 1;
    let (st, _, _) = send(&shared, caller.request("POST", "/worker/v1/register", &serde_json::to_vec(&r).unwrap())).await;
    assert_eq!(st, StatusCode::OK);
    let me = {
        let mut core = shared.lock();
        let docket = open_docket(&mut core);
        let other = register_worker_caps(&mut core, "other", &Key::generate_ed25519("o"), BTreeSet::new(), [IsolationMode::Writable].into(), true, full_features());
        let oid = GitOid::parse("1111111111111111111111111111111111111111").unwrap();
        let run = accept_git_run(&mut core, &docket, IsolationMode::Writable, &oid, None, Some("build:D-P4".into()), Policy::default());
        let at = core.clock.wall();
        cs::insert_attempt(
            core.store.conn(),
            &cs::NewAttempt {
                run_id: run,
                n: 1,
                worker_id: other,
                kind: AttemptKind::Remote,
                phase: AttemptPhase::Running,
                offer_id: Some(OfferId(cs::new_id())),
                workspace_key: Some("git:acme/api:writable:build:D-P4"),
                placement: None,
                at: &at,
            },
        )
        .unwrap();
        AttemptRef { run, n: 1 }
    };
    let payload = b"not yours";
    let d = Digest::of(payload);
    for purpose in ["result", "checkpoint", "return_bundle"] {
        let (st, _, _) = send(&shared, caller.request("PUT", &format!("/worker/v1/blobs/{d}?attempt={me}&purpose={purpose}"), payload)).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }
    let (st, _, _) = send(&shared, caller.request("GET", &format!("/worker/v1/blobs/{d}?attempt={me}"), b"")).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

/// `restore_from_branch` requires `parked`, rechecks revision/state/busy
/// inside `commit_move`, records `command_id` in the same transaction so two
/// concurrent identical commands make one move, and never revives an `ended` lineage.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::await_holding_lock)]
async fn r1_b3_restore_and_move_recheck_at_commit_and_dedupe_concurrent_commands() {
    let git = GitFixture::new("b3");
    let shared = hub();
    let bsettings = git.bundle_settings();
    let key = Key::generate_ed25519("test");

    // 1. Live lineage refused by `restore_from_branch` (must be parked).
    let (w_id, me1) = {
        let mut core = shared.lock();
        let docket = open_docket(&mut core);
        let w_id = register_worker_caps(&mut core, "mbp", &key, ["acme/api".to_string()].into(), [IsolationMode::Writable].into(), true, full_features());
        let run = accept_git_run(&mut core, &docket, IsolationMode::Writable, &git.c1, Some(git.c1.clone()), Some("build:D-B3".into()), Policy::default());
        let me1 = AttemptRef { run, n: 1 };
        let at = core.clock.wall();
        let c = core.store.conn();
        cs::insert_attempt(
            c,
            &cs::NewAttempt {
                run_id: run,
                n: 1,
                worker_id: w_id,
                kind: AttemptKind::Remote,
                phase: AttemptPhase::Ended,
                offer_id: Some(OfferId(cs::new_id())),
                workspace_key: Some("git:acme/api:writable:build:D-B3"),
                placement: None,
                at: &at,
            },
        )
        .unwrap();
        lineages::on_a5(c, "build:D-B3", w_id, me1, false, &at).unwrap();
        lineages::on_a11(c, "build:D-B3", me1, &at).unwrap();
        (w_id, me1)
    };
    let live_err = lineages::restore_from_branch_with(
        &shared,
        &bsettings,
        "build:D-B3",
        &RestoreBranchReq {
            branch: Some("main".into()),
            accept_loss: Some(AcceptLoss { checkpoint: None, lost_attempt: me1 }),
            expected_revision: None,
            reason: "must fail live".into(),
        },
    )
    .await;
    assert!(live_err.is_err(), "restore_from_branch on a live lineage must be refused");

    // 2. Step-2 park, then home re-registers DURING the off-lock fetch -> restore refused!
    {
        let mut core = shared.lock();
        let at = core.clock.wall();
        core.store
            .write(|tx| {
                tx.conn().execute(
                    "UPDATE exec_lineages SET state = 'parked', reason = 'checkpoint_incomplete', revision = revision + 1, updated_at = ?1 WHERE lineage = 'build:D-B3'",
                    [&at],
                )?;
                Ok(())
            })
            .unwrap();
    }
    let lock = bundles::clone_lock(&git.clone);
    let held = lock.lock().unwrap();
    let shared_c = shared.clone();
    let bsettings_c = bsettings.clone();
    let restore_task = tokio::spawn(async move {
        lineages::restore_from_branch_with(
            &shared_c,
            &bsettings_c,
            "build:D-B3",
            &RestoreBranchReq {
                branch: Some("main".into()),
                accept_loss: Some(AcceptLoss { checkpoint: None, lost_attempt: me1 }),
                expected_revision: None,
                reason: "raced with home".into(),
            },
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(60)).await;
    {
        let mut core = shared.lock();
        let at = core.clock.wall();
        core.store.write(|tx| lineages::on_worker_registered(tx.conn(), w_id, &at)).unwrap();
    }
    drop(held);
    let raced = restore_task.await.unwrap();
    assert!(raced.is_err(), "restore_from_branch must be refused when home re-registers during fetch");
    let row = lineages::get(shared.lock().store.conn(), "build:D-B3").unwrap().unwrap();
    assert_eq!((row.state, row.generation, row.worker_id), (LineageState::Live, 1, Some(w_id)));

    // 3. Two concurrent identical `restore_from_branch` commands with the same command_id make ONE move!
    {
        let mut core = shared.lock();
        let at = core.clock.wall();
        core.store
            .write(|tx| {
                tx.conn().execute(
                    "UPDATE exec_lineages SET state = 'parked', reason = 'checkpoint_incomplete', revision = revision + 1, updated_at = ?1 WHERE lineage = 'build:D-B3'",
                    [&at],
                )?;
                Ok(())
            })
            .unwrap();
    }
    let cmd_id = CommandId(random_id());
    let body = serde_json::to_vec(&json!({
        "command_id": cmd_id.hex(),
        "action": "restore_from_branch",
        "branch": "main",
        "accept_loss": { "lost_attempt": { "run": me1.run.hex(), "n": me1.n } },
        "reason": "concurrent dedupe"
    }))
    .unwrap();
    let held2 = lock.lock().unwrap();
    let s1 = shared.clone();
    let s2 = shared.clone();
    let b1 = bsettings.clone();
    let b2 = bsettings.clone();
    let body1 = body.clone();
    let body2 = body.clone();
    let t1 = tokio::spawn(async move { lineages::handle_command_with(&s1, &b1, "build:D-B3", &body1).await });
    let t2 = tokio::spawn(async move { lineages::handle_command_with(&s2, &b2, "build:D-B3", &body2).await });
    tokio::time::sleep(Duration::from_millis(60)).await;
    drop(held2);
    let (r1, r2) = tokio::join!(t1, t2);
    let (r1, r2) = (r1.unwrap(), r2.unwrap());
    assert_eq!(r1.status(), StatusCode::OK);
    assert_eq!(r2.status(), StatusCode::OK);
    let replayed_count = usize::from(r1.headers().get("x-wh-replayed").is_some()) + usize::from(r2.headers().get("x-wh-replayed").is_some());
    assert_eq!(replayed_count, 1, "exactly one of the two concurrent identical commands must be replayed");
    let row = lineages::get(shared.lock().store.conn(), "build:D-B3").unwrap().unwrap();
    assert_eq!((row.state, row.generation), (LineageState::Moving, 2), "two identical commands must make only one move");

    // 4. An `ended` lineage is never revived by `restore_from_branch` or `move_lineage`.
    {
        let mut core = shared.lock();
        lineages::end(&mut core, "build:D-B3").unwrap();
    }
    let ended_restore = lineages::restore_from_branch_with(
        &shared,
        &bsettings,
        "build:D-B3",
        &RestoreBranchReq { branch: Some("main".into()), accept_loss: Some(AcceptLoss { checkpoint: None, lost_attempt: me1 }), expected_revision: None, reason: "ended".into() },
    )
    .await;
    assert!(ended_restore.is_err());
    let ended_move = lineages::move_lineage(
        &mut shared.lock(),
        "build:D-B3",
        &MoveReq { accept_loss: Some(AcceptLoss { checkpoint: None, lost_attempt: me1 }), reason: "ended".into(), ..Default::default() },
    );
    assert!(ended_move.is_err());
    let row = lineages::get(shared.lock().store.conn(), "build:D-B3").unwrap().unwrap();
    assert_eq!(row.state, LineageState::Ended);
}

/// Minor-0 `Activate` carries no minor-1 fields and is byte-identical
/// to M1-M3 wire fixtures; a refused `Activate` saves neither watches nor meta.
#[tokio::test]
async fn r1_open1_minor_0_activate_is_byte_identical_and_refused_activate_saves_nothing() {
    let git = GitFixture::new("open1");
    let shared = hub();
    let key = Key::generate_ed25519("test");

    // 1. Register a minor-0 worker (only `activation.exec_gate`) and trigger Activate
    //    for a writable lineage run that also has `policy.results`.
    let (w_id, me, binding) = {
        let mut core = shared.lock();
        let docket = open_docket(&mut core);
        let minor0: BTreeSet<String> = ["activation.exec_gate".to_string()].into();
        let w_id = register_worker_caps(&mut core, "m0", &key, ["acme/api".to_string()].into(), [IsolationMode::Writable].into(), false, minor0);
        let mut policy = Policy {
            launch: Some(wire::Launch {
                argv: vec!["/bin/true".into()],
                env: BTreeMap::new(),
                unset: vec![],
                cwd: "/tmp/wt".into(),
                then_deliver: None,
                token: false,
                disable_codex_mcp: false,
            }),
            ..Policy::default()
        };
        policy.rest.insert("results".into(), json!([{"name": "built", "files": ["out.txt"], "marker": {"file": "DONE", "prefix": "DONE"}, "required": true}]));
        let run_id = accept_git_run(&mut core, &docket, IsolationMode::Writable, &git.c1, None, Some("build:D-open1".into()), policy);
        let me = AttemptRef { run: run_id, n: 1 };
        let at = core.clock.wall();
        let binding = crate::execution::ids::BindingId(cs::new_id());
        let corr = crate::execution::ids::CorrelationId(cs::new_id());
        let activated = core
            .commit(&[crate::hub::Who::Hub], |tx, s| {
                let c = tx.conn();
                cs::insert_attempt(
                    c,
                    &cs::NewAttempt {
                        run_id,
                        n: 1,
                        worker_id: w_id,
                        kind: AttemptKind::Remote,
                        phase: AttemptPhase::Starting,
                        offer_id: Some(OfferId(cs::new_id())),
                        workspace_key: Some("git:acme/api:writable:build:D-open1"),
                        placement: None,
                        at: &at,
                    },
                )?;
                c.execute("UPDATE exec_runs SET current_n = 1 WHERE run_id = ?1", [run_id.hex()])?;
                c.execute(
                    "INSERT INTO exec_bindings (binding_id, run_id, n, generation, worker_id, runtime, instance, session, block, label, activation, correlation, state, created_at, updated_at)
                     VALUES (?1, ?2, 1, 1, ?3, 'rex', 'inst-1', 's1', 'b1', 'D-open1', 'required', ?4, 'pending', ?5, ?5)",
                    params![binding.hex(), run_id.hex(), w_id.hex(), corr.hex(), at],
                )?;
                let run = cs::run(c, run_id)?.unwrap();
                let att = cs::attempt(c, me)?.unwrap();
                admit::activate(tx, s, &run, &att, w_id, &at)
            })
            .unwrap()
            .0;
        assert!(activated, "minor-0 Activate must be issued");
        (w_id, me, binding)
    };

    // Inspect the queued Activate in exec_outbox: must omit `results`, `docket`, `lineage_generation`, and any `__WH_INTERNAL_*` env keys.
    let raw_body: String = shared
        .lock()
        .store
        .conn()
        .query_row("SELECT body FROM exec_outbox WHERE run_id = ?1 AND n = ?2 AND body LIKE '%\"type\":\"activate\"%'", params![me.run.hex(), me.n], |r| r.get(0))
        .unwrap();
    assert!(!raw_body.contains("__WH_INTERNAL_"), "no internal env keys in minor-0 Activate: {raw_body}");
    let wc: WireCommand = serde_json::from_str(&raw_body).unwrap();
    let Command::Activate(act) = wc.body else { panic!("expected Activate") };
    assert!(act.results.is_empty() && act.docket.is_none() && act.lineage_generation.is_none());
    let serialized = serde_json::to_string(&act).unwrap();
    let fixture_val = json!({
        "attempt": act.attempt,
        "activation": act.activation,
        "binding": act.binding,
        "generation": act.generation,
        "intent_revision": act.intent_revision,
        "ttl_ms": act.ttl_ms,
        "launch": act.launch,
    });
    assert_eq!(serialized, serde_json::to_string(&fixture_val).unwrap(), "minor-0 Activate must be byte-identical to M1-M3 fixture shape");

    // 2. A refused Activate on the worker saves neither result watches nor lineage_generation metadata.
    let w = standin_worker(&git.root.join("w-open1"), "open1", Some(git.clone.clone()), git.env.clone(), &shared);
    let control = ControlId(random_id());
    set_worker_features(&w, control, full_features());
    let refused_act = wire::Activate {
        attempt: me,
        activation: crate::execution::ids::ActivationId(random_id()),
        binding,
        generation: 99, // no matching launch -> refused!
        intent_revision: 1,
        ttl_ms: 60_000,
        launch: wire::Launch {
            argv: vec!["/bin/true".into()],
            env: BTreeMap::new(),
            unset: vec![],
            cwd: "/tmp".into(),
            then_deliver: None,
            token: false,
            disable_codex_mcp: false,
        },
        results: vec![ResultSpec {
            name: "built".into(),
            files: vec!["out.txt".into()],
            marker: crate::execution::spec::Marker { file: "DONE".into(), prefix: "DONE".into() },
            required: true,
            bundle: false,
        }],
        docket: Some("D-open1".into()),
        lineage_generation: Some(7),
    };
    w.apply(control, &wire_cmd(1, Lane::Control, Some(me), Command::Activate(refused_act))).await.unwrap();
    assert!(worker::results::load_watch(&w, control, me).unwrap().is_none(), "refused Activate must not save result watch");
    let _ = w_id;
}

/// Should-fix and nit regressions:
/// - retryable PrepareFailed (RevisionUnavailable) on restore does not park;
/// - Finish for unknown generation answers CommandRejected;
/// - chunked uploads cap open sessions per worker and charge quota per chunk;
/// - Results marks finished on admit ack (`on_acks`) and forgets on end;
/// - step-2 park lifts when verified checkpoint advances pointer while home is online;
/// - `on_a5` ignores `Ended` and `lineage_demand_fields` refuses `Ended`;
/// - row 11 requires `checkpoints.v1` for moving lineage; `Refresh` uses `Lane::Run`;
/// - `check_output` validates `head`, `wj_results` A->B->A is v3, `cut_bundle` uses
///   `refs/wh/cut/*` and cleans up, `lineage_dir` encodes `/`, `all_required_admitted` true
///   when no required results.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r1_should_fix_and_nits_regressions() {
    let git = GitFixture::new("r1sf");
    let shared = hub();
    let bsettings = git.bundle_settings();

    // `cut_bundle` uses private `refs/wh/cut/*`, never moves `refs/heads/*`, and cleans up.
    let head_before = git_in(&git.clone, &git.env, &["rev-parse", "refs/heads/main"]);
    let (_, refs, _) = bundles::cut_bundle(&git.clone, Path::new("git"), &git.env, Some(&git.c1), &git.c2, false, "refs/heads/main").unwrap();
    let only_ref = refs.keys().next().unwrap();
    assert!(only_ref.starts_with("refs/wh/cut/"), "cut_bundle must use refs/wh/cut/*, got {only_ref}");
    assert_eq!(git_in(&git.clone, &git.env, &["rev-parse", "refs/heads/main"]), head_before);
    let leftover = git_in(&git.clone, &git.env, &["for-each-ref", "refs/wh/cut/"]);
    assert!(leftover.trim().is_empty(), "private cut ref must be cleaned up: {leftover}");

    // `wj_results` versions by sequence (A -> B -> A becomes v3, unchanged A stays v3).
    {
        let w = standin_worker(&git.root.join("w-seq"), "seq", None, git.env.clone(), &shared);
        let control = ControlId(random_id());
        let me = AttemptRef { run: RunId(random_id()), n: 1 };
        let (v1, s1) = w.tx(|t| t.record_result(control, me, "draft", "digest-A")).unwrap();
        assert_eq!((v1, s1), (1, false));
        w.tx(|t| t.mark_result_sent(control, me, "draft", 1)).unwrap();
        let (v1_again, s1_again) = w.tx(|t| t.record_result(control, me, "draft", "digest-A")).unwrap();
        assert_eq!((v1_again, s1_again), (1, true));
        let (v2, s2) = w.tx(|t| t.record_result(control, me, "draft", "digest-B")).unwrap();
        assert_eq!((v2, s2), (2, false));
        let (v3, s3) = w.tx(|t| t.record_result(control, me, "draft", "digest-A")).unwrap();
        assert_eq!((v3, s3), (3, false), "A -> B -> A must allocate v3");

        // `lineage_dir` encodes `/` so lineage names cannot nest.
        let p = w.lineage_dir("wh/D-40", 2);
        let parent_name = p.parent().unwrap().file_name().unwrap().to_string_lossy();
        assert_eq!(parent_name, "wh%2FD-40", "slash in lineage name must be encoded: {}", p.display());

        // `Finish` for a generation with no launch answers `CommandRejected`.
        let fin_cmd = wire_cmd(1, Lane::Control, Some(me), Command::Finish(wire::Finish { attempt: me, generation: 9 }));
        w.apply(control, &fin_cmd).await.unwrap();
        let evs = w.journal(|j| j.unacked(control)).unwrap();
        assert!(
            evs.iter().any(|e| matches!(serde_json::from_str::<EventBody>(&e.bytes), Ok(EventBody::CommandRejected { command, .. }) if command == fin_cmd.command)),
            "Finish with no matching launch must emit CommandRejected"
        );

        // `Results` waits for admit ack (`on_acks`), then forgets on end.
        w.results_handle().mark_awaiting_ack(control, me, 3);
        assert!(!w.results_handle().finished(me));
        w.results_handle().on_acks(control, &[wire::StreamCursor { stream: Stream::Attempt { attempt: me }, seq: 2 }]);
        assert!(!w.results_handle().finished(me), "ack below target seq must not mark finished");
        w.results_handle().on_acks(control, &[wire::StreamCursor { stream: Stream::Attempt { attempt: me }, seq: 3 }]);
        assert!(w.results_handle().finished(me), "ack at target seq must mark finished");
        w.results_handle().forget(me);
        assert!(!w.results_handle().finished(me), "forget must clear finished state");
    }

    // Restore without a park, the step-2 park lift, ended lineages, row 11, and `all_required_admitted`:
    let home_caller = Caller::new(&shared, "home", Key::generate_ed25519("test"));
    let mut home_reg = home_caller.register_body(BootId(random_id()), "host-home");
    home_reg.minor_max = 1;
    if let Some(caps) = home_reg.capabilities.as_mut() {
        caps.features = full_features();
        caps.workspace.modes = [IsolationMode::Writable].into();
        caps.workspace.bundles = true;
    }
    let (st_home, _, _) = send(&shared, home_caller.request("POST", "/worker/v1/register", &serde_json::to_vec(&home_reg).unwrap())).await;
    assert_eq!(st_home, StatusCode::OK);
    let w1 = home_caller.worker;
    let (w_no_cp, run_mv, me_mv, run_park, me_park) = {
        let mut core = shared.lock();
        let docket = open_docket(&mut core);
        let k2 = Key::generate_ed25519("test");
        let mut no_cp = full_features();
        no_cp.remove("checkpoints.v1");
        let w_no_cp = register_worker_caps(&mut core, "nocp", &k2, ["acme/api".to_string()].into(), [IsolationMode::Writable].into(), true, no_cp);

        // `all_required_admitted` returns true when a run has no required results.
        let run_noreq = accept_git_run(&mut core, &docket, IsolationMode::Isolated, &git.c1, None, None, Policy::default());
        let row_noreq = cs::run(core.store.conn(), run_noreq).unwrap().unwrap();
        assert!(results::all_required_admitted(core.store.conn(), &row_noreq, AttemptRef { run: run_noreq, n: 1 }).unwrap());

        // PrepareFailed(RevisionUnavailable) on a restore leaves lineage `Moving` (does not park).
        let run_mv = accept_git_run(&mut core, &docket, IsolationMode::Writable, &git.c1, Some(git.c1.clone()), Some("build:D-sf1".into()), Policy::default());
        let me_mv = AttemptRef { run: run_mv, n: 1 };
        let at = core.clock.wall();
        let cp_stub = Digest::of(b"cp-sf1");
        core.store
            .write(|tx| {
                let c = tx.conn();
                c.execute(
                    "UPDATE exec_lineages SET state = 'moving', worker_id = NULL, prev_worker = ?1, generation = 2, checkpoint = ?2 WHERE lineage = 'build:D-sf1'",
                    params![w1.hex(), cp_stub.as_str()],
                )?;
                cs::insert_attempt(
                    c,
                    &cs::NewAttempt {
                        run_id: run_mv,
                        n: 1,
                        worker_id: w1,
                        kind: AttemptKind::Remote,
                        phase: AttemptPhase::Preparing,
                        offer_id: Some(OfferId(cs::new_id())),
                        workspace_key: Some("git:acme/api:writable:build:D-sf1"),
                        placement: None,
                        at: &at,
                    },
                )?;
                c.execute("UPDATE exec_runs SET status = 'running', current_n = 1 WHERE run_id = ?1", [run_mv.hex()])?;
                let prep = Command::Prepare(wire::Prepare {
                    offer: OfferId(cs::new_id()),
                    attempt: me_mv,
                    source: None,
                    inputs: vec![],
                    lease_ms: 60_000,
                    checkpoint: Some(cp_stub.clone()),
                    lineage_generation: Some(2),
                    offer_context: None,
                });
                cs::outbox_push(c, &cs::worker_principal(w1), Lane::Run, Some(me_mv), Some(1), prep, &at)?;
                Ok(())
            })
            .unwrap();
        let p = Principal::Worker { worker: w1, enrollment: 1 };
        let ev = wire_event(
            Stream::Attempt { attempt: me_mv },
            1,
            &EventBody::PrepareFailed { reason: ReasonCode::RevisionUnavailable, permanent: false, detail: "thin base missing".into() },
        );
        admit::batch(&mut core, &p, &[ev]).unwrap();
        let lin_after = lineages::get(core.store.conn(), "build:D-sf1").unwrap().unwrap();
        assert_eq!(lin_after.state, LineageState::Moving, "RevisionUnavailable on restore must not park lineage");

        // Row 11 rejects worker lacking `checkpoints.v1` when lineage is `moving`.
        let f = dispatch::facts(&core);
        let (mut snap, _) = dispatch::snapshot_on(core.store.conn(), &f, &dispatch::Settings::last()).unwrap();
        for w in &mut snap.workers {
            w.reachable = true;
        }
        let spec_mv = cs::run(core.store.conn(), run_mv).unwrap().unwrap().spec().unwrap();
        let (lh, le, lp, lm) = dispatch::lineage_demand_fields(core.store.conn(), Some("git:acme/api:writable:build:D-sf1")).unwrap();
        let dem = Demand {
            run: run_mv,
            revision: 1,
            docket: docket.clone(),
            spec: spec_mv,
            project: ProjectKey("acme/api".into()),
            queue_seq: 1,
            waited_ms: 0,
            origin: None,
            lineage_home: lh,
            lineage_exclude: le,
            lineage_parked: lp,
            lineage_moving: lm,
            needs: BTreeSet::new(),
            declined: vec![],
            writer_key: Some("git:acme/api:writable:build:D-sf1".into()),
            auto_pools: None,
        };
        let exp = scheduler::preview(&snap, &dem, &Fair::default());
        let nocp_cand = exp.candidates.iter().find(|c| c.worker == Some(w_no_cp)).unwrap();
        assert!(nocp_cand.reasons.contains(&ReasonCode::MissingFeature), "worker lacking checkpoints.v1 must fail row 11 for moving lineage: {:?}", nocp_cand.reasons);

        // A step-2 parked lineage lifts back to `live` when a verified checkpoint moves pointer while home is online.
        let run_park = accept_git_run(&mut core, &docket, IsolationMode::Writable, &git.c1, Some(git.c1.clone()), Some("build:D-sf9".into()), Policy::default());
        let me_park = AttemptRef { run: run_park, n: 1 };
        core.store
            .write(|tx| {
                let c = tx.conn();
                cs::insert_attempt(
                    c,
                    &cs::NewAttempt {
                        run_id: run_park,
                        n: 1,
                        worker_id: w1,
                        kind: AttemptKind::Remote,
                        phase: AttemptPhase::Ended,
                        offer_id: Some(OfferId(cs::new_id())),
                        workspace_key: Some("git:acme/api:writable:build:D-sf9"),
                        placement: None,
                        at: &at,
                    },
                )?;
                lineages::on_a5(c, "build:D-sf9", w1, me_park, false, &at)?;
                lineages::on_a11(c, "build:D-sf9", me_park, &at)?;
                c.execute("UPDATE exec_lineages SET state = 'parked', reason = 'checkpoint_incomplete' WHERE lineage = 'build:D-sf9'", [])?;
                Ok(())
            })
            .unwrap();

        // `on_a5` never revives/stamps an `Ended` lineage, and `lineage_demand_fields` refuses `Ended`.
        let _ = accept_git_run(&mut core, &docket, IsolationMode::Writable, &git.c1, None, Some("build:D-sf10".into()), Policy::default());
        lineages::end(&mut core, "build:D-sf10").unwrap();
        let seq = lineages::on_a5(core.store.conn(), "build:D-sf10", w1, me_mv, true, &at).unwrap();
        assert_eq!(seq, 0, "on_a5 must not stamp an ended lineage");
        assert_eq!(lineages::get(core.store.conn(), "build:D-sf10").unwrap().unwrap().state, LineageState::Ended);
        let (_, _, lp_ended, _) = dispatch::lineage_demand_fields(core.store.conn(), Some("git:acme/api:writable:build:D-sf10")).unwrap();
        assert!(lp_ended.is_some(), "Ended lineage must fail row 11 for every candidate");

        (w_no_cp, run_mv, me_mv, run_park, me_park)
    };
    let _ = (w_no_cp, run_mv, run_park);

    // Finish the step-2 park lift proof: verify a real checkpoint for `build:D-sf9` while home `w1` is online -> lifts `parked -> live`!
    let (bundle_bytes, refs, _) = bundles::cut_bundle(&git.clone, Path::new("git"), &git.env, Some(&git.c1), &git.c2, false, "refs/heads/wh/D-sf9").unwrap();
    let tree = wcp::compute_worktree_tree(&git.clone).unwrap();
    let cp9 = Checkpoint {
        v: 1,
        lineage: "build:D-sf9".into(),
        generation: 1,
        repo: "acme/api".into(),
        base: git.c1.clone(),
        tip: git.c2.clone(),
        bundle: crate::execution::workspace::ReturnBundle { digest: Digest::of(&bundle_bytes), bytes: bundle_bytes.len() as u64, base: git.c1.clone(), refs },
        dirty: vec![],
        files: None,
        excluded: vec![],
        tree,
        creator: me_park,
        worker: w1,
        at: "2026-12-15T00:00:00.000Z".into(),
    };
    let cp9_raw = serde_json::to_vec(&cp9).unwrap();
    let cp9_d = Digest::of(&cp9_raw);
    {
        let mut core = shared.lock();
        let at = core.clock.wall();
        core.store
            .write(|tx| {
                tx.put_blob(Digest::of(&bundle_bytes).hex(), &bundle_bytes, &at)?;
                tx.put_blob(cp9_d.hex(), &cp9_raw, &at)?;
                let (d, _) = checkpoints::take(tx, w1, me_park, &cp9_d, &at)?;
                assert_eq!(d, Disposition::Admitted);
                Ok(())
            })
            .unwrap();
    }
    let vout = checkpoints::verify_with(&shared, &bsettings, &cp9_d).await.unwrap();
    assert_eq!(vout, checkpoints::VerifyOutcome::Verified { pointer_moved: true });
    let lin9 = lineages::get(shared.lock().store.conn(), "build:D-sf9").unwrap().unwrap();
    assert_eq!(lin9.state, LineageState::Live, "step-2 park must lift when verified checkpoint moves pointer while home is online");

    // `check_output` validates `head`, and chunk sessions per worker are bounded:
    let caller = Caller::new(&shared, "chunker", laptop_key());
    let mut reg = caller.register_body(BootId(random_id()), "host-chunker");
    reg.minor_max = 1;
    let (st, _, _) = send(&shared, caller.request("POST", "/worker/v1/register", &serde_json::to_vec(&reg).unwrap())).await;
    assert_eq!(st, StatusCode::OK);
    let me_c = {
        let mut core = shared.lock();
        let docket = open_docket(&mut core);
        let run = accept_git_run(&mut core, &docket, IsolationMode::Writable, &git.c1, None, Some("build:D-chk".into()), Policy::default());
        let at = core.clock.wall();
        let c = core.store.conn();
        cs::insert_attempt(
            c,
            &cs::NewAttempt {
                run_id: run,
                n: 1,
                worker_id: caller.worker,
                kind: AttemptKind::Remote,
                phase: AttemptPhase::Running,
                offer_id: Some(OfferId(cs::new_id())),
                workspace_key: Some("git:acme/api:writable:build:D-chk"),
                placement: None,
                at: &at,
            },
        )
        .unwrap();
        c.execute("UPDATE exec_lineages SET worker_id = ?1 WHERE lineage = 'build:D-chk'", [caller.worker.hex()]).unwrap();
        AttemptRef { run, n: 1 }
    };
    // `check_output` with invalid/missing `head` is refused 400.
    let bd = Digest::of(b"out");
    let (st_bad_head, _, _) =
        send(&shared, caller.request("PUT", &format!("/worker/v1/blobs/{bd}?lineage=build:D-chk&generation=1&head=not-a-sha&purpose=check_output"), b"out")).await;
    assert_eq!(st_bad_head, StatusCode::BAD_REQUEST, "invalid check_output head must be refused 400");

    // Opening more than `MAX_CHUNK_SESSIONS_PER_WORKER` (4) chunked uploads is refused (429).
    for i in 0..crate::control::worker_api::MAX_CHUNK_SESSIONS_PER_WORKER {
        let d_i = Digest::of(format!("full-blob-{i}").as_bytes());
        let (st_c, _, _) = send(&shared, caller.request("PUT", &format!("/worker/v1/blobs/{d_i}/chunks/0?total=2&attempt={me_c}&purpose=return_bundle"), b"part0")).await;
        assert_eq!(st_c, StatusCode::ACCEPTED, "session {i} must open");
    }
    let d_over = Digest::of(b"full-blob-overflow");
    let (st_over, _, _) = send(&shared, caller.request("PUT", &format!("/worker/v1/blobs/{d_over}/chunks/0?total=2&attempt={me_c}&purpose=return_bundle"), b"part0")).await;
    assert_eq!(st_over, StatusCode::TOO_MANY_REQUESTS, "exceeding MAX_CHUNK_SESSIONS_PER_WORKER must be refused");
    let _ = me_mv;
}

// ---- Regression probes: excluded paths, `.git` targets, branch restores, result symlinks ----

fn q_cp(dirty: Vec<FileChange>, files: Option<Digest>, excluded: Vec<(&str,)>) -> Checkpoint {
    let oid = GitOid::parse("1111111111111111111111111111111111111111").unwrap();
    Checkpoint {
        v: 1,
        lineage: "build:D-q".into(),
        generation: 1,
        repo: "acme/api".into(),
        base: oid.clone(),
        tip: oid.clone(),
        bundle: crate::execution::workspace::ReturnBundle { digest: Digest::of(b"x"), bytes: 1, base: oid.clone(), refs: BTreeMap::new() },
        dirty,
        files,
        excluded: excluded.into_iter().map(|(p,)| crate::execution::workspace::Excluded { path: p.into(), why: ExcludeWhy::Ignored }).collect(),
        tree: Digest::of(b"whatever"),
        creator: AttemptRef { run: RunId(random_id()), n: 1 },
        worker: WorkerId(random_id()),
        at: "2026-12-15T00:00:00.000Z".into(),
    }
}

fn q_root(tag: &str) -> (PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!("wh-m4c2-{tag}-{}", random_id().short()));
    let wt = root.join("wt");
    std::fs::create_dir_all(&wt).unwrap();
    std::fs::create_dir_all(root.join("victim/deep")).unwrap();
    std::fs::write(root.join("victim/deep/keep.txt"), b"precious").unwrap();
    std::fs::write(root.join("victim/top.txt"), b"precious").unwrap();
    (root, wt)
}

/// Q1: trailing `/.` or `/` on `excluded` must be refused and leave victim untouched;
/// tracked escaping symlinks and symlink removals on normalized paths are also refused.
#[test]
fn probe_q1_excluded_trailing_dot_refused_and_victim_untouched() {
    for suffix in ["/.", "/", ""] {
        let (root, wt) = q_root("q1");
        std::os::unix::fs::symlink(root.join("victim"), wt.join("esc")).unwrap();
        let ex = format!("esc{suffix}");
        let cp = q_cp(vec![], None, vec![(ex.as_str(),)]);
        let res = wcp::apply_and_verify(&wt, &cp, None);
        let keep = root.join("victim/deep/keep.txt").exists();
        let top = root.join("victim/top.txt").exists();
        let _ = std::fs::remove_dir_all(&root);
        assert!(res.is_err(), "Q1 [{ex}] must be refused");
        assert!(keep && top, "Q1 [{ex}] must not delete victim files");
    }
    // Even with no dirty/excluded entries, an escaping tracked symlink in wt is refused.
    let (root, wt) = q_root("q1-tracked");
    std::os::unix::fs::symlink(root.join("victim"), wt.join("esc")).unwrap();
    let cp = q_cp(vec![], None, vec![]);
    let res = wcp::apply_and_verify(&wt, &cp, None);
    let _ = std::fs::remove_dir_all(&root);
    assert!(res.is_err(), "escaping tracked symlink in worktree must be refused");

    // `excluded` on a symlink is refused; `Delete` unlinks the symlink itself via `unlinkat` without touching target.
    let (root, wt) = q_root("q1-rmlink");
    std::fs::write(wt.join("ok.txt"), b"ok").unwrap();
    std::os::unix::fs::symlink("ok.txt", wt.join("inlink")).unwrap();
    let cp_ex = q_cp(vec![], None, vec![("inlink",)]);
    assert!(wcp::apply_and_verify(&wt, &cp_ex, None).is_err(), "excluded on symlink must be refused");
    assert!(std::fs::symlink_metadata(wt.join("inlink")).is_ok(), "symlink must remain untouched after refused excluded");
    let mut cp_del = q_cp(vec![FileChange::Delete { path: "inlink".into() }], None, vec![]);
    cp_del.tree = tree_digest([(0o100644, &Digest::of(b"ok"), "ok.txt")]);
    wcp::apply_and_verify(&wt, &cp_del, None).expect("Delete on tracked symlink must unlink the symlink cleanly");
    assert!(std::fs::symlink_metadata(wt.join("inlink")).is_err(), "inlink should be unlinked");
    assert_eq!(std::fs::read(wt.join("ok.txt")).unwrap(), b"ok", "target file must remain untouched");
    let _ = std::fs::remove_dir_all(&root);
}

/// Q1b: relative symlink target `../victim` with `excluded: "esc/."` must be refused.
#[test]
fn probe_q1b_excluded_trailing_dot_relative_target_refused() {
    let (root, wt) = q_root("q1b");
    std::os::unix::fs::symlink("../victim", wt.join("esc")).unwrap();
    let cp = q_cp(vec![], None, vec![("esc/.",)]);
    let res = wcp::apply_and_verify(&wt, &cp, None);
    let keep = root.join("victim/deep/keep.txt").exists();
    let _ = std::fs::remove_dir_all(&root);
    assert!(res.is_err(), "Q1b must be refused");
    assert!(keep, "Q1b must not delete victim files");
}

/// Q6 (hub end-to-end): committed escaping symlink `esc -> victim` + `excluded: "esc/."`
/// must be refused by `verify_with` and leave victim files untouched and pointer unchanged.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_q6_hub_verify_excluded_trailing_dot_refused_and_victim_kept() {
    let git = GitFixture::new("q6");
    let victim = git.root.join("hub-victim");
    std::fs::create_dir_all(victim.join("deep")).unwrap();
    std::fs::write(victim.join("deep/keep.txt"), b"precious").unwrap();
    std::fs::write(victim.join("top.txt"), b"precious").unwrap();
    std::os::unix::fs::symlink(&victim, git.clone.join("esc")).unwrap();
    git_in(&git.clone, &git.env, &["add", "esc"]);
    git_in(&git.clone, &git.env, &["commit", "-m", "esc"]);
    let c3 = GitOid::parse(&git_in(&git.clone, &git.env, &["rev-parse", "HEAD"])).unwrap();
    let shared = hub();
    let bsettings = git.bundle_settings();
    let key = Key::generate_ed25519("test");
    let (w_id, me) = {
        let mut core = shared.lock();
        let docket = open_docket(&mut core);
        let w_id = register_worker_caps(&mut core, "mbp", &key, ["acme/api".to_string()].into(), [IsolationMode::Writable].into(), true, full_features());
        let run = accept_git_run(&mut core, &docket, IsolationMode::Writable, &git.c1, Some(git.c1.clone()), Some("build:D-Q6".into()), Policy::default());
        let me = AttemptRef { run, n: 1 };
        let at = core.clock.wall();
        let c = core.store.conn();
        cs::insert_attempt(
            c,
            &cs::NewAttempt {
                run_id: me.run,
                n: 1,
                worker_id: w_id,
                kind: AttemptKind::Remote,
                phase: AttemptPhase::Running,
                offer_id: Some(OfferId(cs::new_id())),
                workspace_key: Some("git:acme/api:writable:build:D-Q6"),
                placement: None,
                at: &at,
            },
        )
        .unwrap();
        lineages::on_a5(c, "build:D-Q6", w_id, me, false, &at).unwrap();
        lineages::on_a11(c, "build:D-Q6", me, &at).unwrap();
        (w_id, me)
    };
    let gen_now = lineages::get(shared.lock().store.conn(), "build:D-Q6").unwrap().unwrap();
    let (bundle_bytes, refs, _) = bundles::cut_bundle(&git.clone, Path::new("git"), &git.env, Some(&git.c1), &c3, false, "refs/heads/wh/D-Q6").unwrap();
    let tree = wcp::compute_worktree_tree(&git.clone).unwrap();
    let cp = Checkpoint {
        v: 1,
        lineage: "build:D-Q6".into(),
        generation: gen_now.generation,
        repo: "acme/api".into(),
        base: git.c1.clone(),
        tip: c3.clone(),
        bundle: crate::execution::workspace::ReturnBundle { digest: Digest::of(&bundle_bytes), bytes: bundle_bytes.len() as u64, base: git.c1.clone(), refs },
        dirty: vec![],
        files: None,
        excluded: vec![crate::execution::workspace::Excluded { path: "esc/.".into(), why: ExcludeWhy::Ignored }],
        tree,
        creator: me,
        worker: w_id,
        at: "2026-12-15T00:00:00.000Z".into(),
    };
    let raw = serde_json::to_vec(&cp).unwrap();
    let cpd = Digest::of(&raw);
    {
        let mut core = shared.lock();
        let at = core.clock.wall();
        core.store
            .write(|tx| {
                tx.put_blob(Digest::of(&bundle_bytes).hex(), &bundle_bytes, &at)?;
                tx.put_blob(cpd.hex(), &raw, &at)?;
                checkpoints::take(tx, w_id, me, &cpd, &at)
            })
            .unwrap();
    }
    let out = checkpoints::verify_with(&shared, &bsettings, &cpd).await.unwrap();
    let ptr = lineages::get(shared.lock().store.conn(), "build:D-Q6").unwrap().unwrap().checkpoint;
    assert!(matches!(out, checkpoints::VerifyOutcome::Refused(_)), "Q6 must be refused, got {out:?}");
    assert_eq!(ptr, None, "Q6 must never move pointer");
    assert!(victim.join("top.txt").exists() && victim.join("deep/keep.txt").exists(), "Q6 must leave victim files untouched");
    let wt_list = git_in(&git.clone, &git.env, &["worktree", "list", "--porcelain"]);
    assert_eq!(wt_list.lines().filter(|l| l.starts_with("worktree ")).count(), 1, "scratch worktree must be removed and pruned: {wt_list}");
}

/// Q5: Write, Delete, or excluded targeting `.git`, `.GIT`, Unicode-decomposed `.git`,
/// or a nested `.git` component must be refused, leaving `.git` untouched and worktrees pruned.
#[test]
fn probe_q5_write_dot_git_refused_and_untouched() {
    for name in [".git", ".GIT", ".Git", ".g\u{200c}it", ".gI\u{0307}t", "sub/.git/hooks/post-checkout", "a/.GIT/config"] {
        let (root, wt) = q_root("q5");
        std::fs::write(wt.join(".git"), b"gitdir: /real/admin\n").unwrap();
        let data: &[u8] = b"gitdir: evil\n";
        let tar = wcp::pack([(name, 0o100644u32, data)]).unwrap();
        let mut cp = q_cp(
            vec![FileChange::Write { path: name.into(), mode: 0o100644, digest: Digest::of(data), bytes: data.len() as u64, untracked: true }],
            Some(Digest::of(&tar)),
            vec![],
        );
        cp.tree = wcp::compute_worktree_tree(&wt).unwrap();
        let res = wcp::apply_and_verify(&wt, &cp, Some(&tar));
        let now = std::fs::read_to_string(wt.join(".git")).unwrap_or_default();
        assert!(res.is_err(), "Q5 Write [{name}] must be refused");
        assert_eq!(now, "gitdir: /real/admin\n", "Q5 Write [{name}] must leave .git untouched");

        let cp_del = q_cp(vec![FileChange::Delete { path: name.into() }], None, vec![]);
        assert!(wcp::apply_and_verify(&wt, &cp_del, None).is_err(), "Q5 Delete [{name}] must be refused");
        assert_eq!(std::fs::read_to_string(wt.join(".git")).unwrap(), "gitdir: /real/admin\n");

        let cp_ex = q_cp(vec![], None, vec![(name,)]);
        assert!(wcp::apply_and_verify(&wt, &cp_ex, None).is_err(), "Q5 excluded [{name}] must be refused");
        assert_eq!(std::fs::read_to_string(wt.join(".git")).unwrap(), "gitdir: /real/admin\n");
        let _ = std::fs::remove_dir_all(&root);
    }
    // `walk_tree` also skips case/Unicode variants of `.git`.
    let (root, wt) = q_root("q5-walk");
    std::fs::write(wt.join("ok.txt"), b"ok").unwrap();
    let d1 = wcp::compute_worktree_tree(&wt).unwrap();
    std::fs::create_dir_all(wt.join("sub/.GIT")).unwrap();
    std::fs::write(wt.join("sub/.GIT/HEAD"), b"ref: refs/heads/main\n").unwrap();
    let d2 = wcp::compute_worktree_tree(&wt).unwrap();
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(d1, d2, "walk_tree must ignore case/Unicode .git components");
}

/// `restore_from_branch` must NOT hold `bundles::clone_lock` during `ls-remote`,
/// and both `ls-remote` and `fetch` must time out if stalled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_sf2_restore_from_branch_unlocks_ls_remote_and_times_out() {
    use std::os::unix::fs::PermissionsExt;
    let git = GitFixture::new("sf2");
    let shared = hub();
    let key = Key::generate_ed25519("test");
    let me = {
        let mut core = shared.lock();
        let docket = open_docket(&mut core);
        let w = register_worker_caps(&mut core, "mbp", &key, ["acme/api".to_string()].into(), [IsolationMode::Writable].into(), true, full_features());
        let run = accept_git_run(&mut core, &docket, IsolationMode::Writable, &git.c1, Some(git.c1.clone()), Some("build:D-SF2".into()), Policy::default());
        let me = AttemptRef { run, n: 1 };
        let at = core.clock.wall();
        let c = core.store.conn();
        cs::insert_attempt(
            c,
            &cs::NewAttempt {
                run_id: me.run,
                n: 1,
                worker_id: w,
                kind: AttemptKind::Remote,
                phase: AttemptPhase::Ended,
                offer_id: Some(OfferId(cs::new_id())),
                workspace_key: Some("git:acme/api:writable:build:D-SF2"),
                placement: None,
                at: &at,
            },
        )
        .unwrap();
        lineages::on_a5(c, "build:D-SF2", w, me, false, &at).unwrap();
        lineages::on_a11(c, "build:D-SF2", me, &at).unwrap();
        c.execute("UPDATE exec_lineages SET state = 'parked', reason = 'missing_checkpoint' WHERE lineage = 'build:D-SF2'", []).unwrap();
        me
    };

    // 1. Fake git that signals `started` on `ls-remote` and stalls for 10s.
    let started = git.root.join("ls-remote-started");
    let fake_git = git.root.join("fake-git.sh");
    std::fs::write(
        &fake_git,
        format!("#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"ls-remote\" ]; then\n    touch \"{}\"\n    exec sleep 10\n  fi\ndone\nexec git \"$@\"\n", started.display()),
    )
    .unwrap();
    std::fs::set_permissions(&fake_git, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut bsettings = git.bundle_settings();
    bsettings.git = fake_git.clone();
    bsettings.network_timeout = Duration::from_millis(350);
    let req =
        RestoreBranchReq { expected_revision: None, branch: Some("main".into()), accept_loss: Some(AcceptLoss { lost_attempt: me, checkpoint: None }), reason: "test".into() };

    let t0 = std::time::Instant::now();
    let shared_c = shared.clone();
    let bsettings_c = bsettings.clone();
    let req_c = req.clone();
    let handle = tokio::spawn(async move { lineages::restore_from_branch_with(&shared_c, &bsettings_c, "build:D-SF2", &req_c).await });

    // Wait until fake `ls-remote` is running, then verify `clone_lock` is NOT held.
    for _ in 0..100 {
        if started.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(started.exists(), "ls-remote should have started");
    let lock = bundles::clone_lock(&git.clone);
    let acquired = lock.try_lock().is_ok();
    let res = handle.await.unwrap();
    assert!(acquired, "bundles::clone_lock must NOT be held during ls-remote");
    assert!(res.is_err(), "stalled ls-remote must time out");
    assert!(t0.elapsed() < Duration::from_secs(3), "ls-remote timeout should not wait 10s, took {:?}", t0.elapsed());

    // 2. Fake git where `ls-remote` succeeds and `fetch` stalls for 10s -> times out & releases clone_lock.
    let fake_fetch = git.root.join("fake-fetch.sh");
    std::fs::write(
        &fake_fetch,
        format!("#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"ls-remote\" ]; then\n    printf '{}\\trefs/heads/main\\n'\n    exit 0\n  fi\n  if [ \"$arg\" = \"fetch\" ]; then\n    exec sleep 10\n  fi\ndone\nexec git \"$@\"\n", git.c2),
    )
    .unwrap();
    std::fs::set_permissions(&fake_fetch, std::fs::Permissions::from_mode(0o755)).unwrap();
    bsettings.git = fake_fetch;
    let t1 = std::time::Instant::now();
    let res_fetch = lineages::restore_from_branch_with(&shared, &bsettings, "build:D-SF2", &req).await;
    assert!(res_fetch.is_err(), "stalled fetch must time out");
    assert!(t1.elapsed() < Duration::from_secs(3), "fetch timeout should not wait 10s, took {:?}", t1.elapsed());
    assert!(bundles::clone_lock(&git.clone).try_lock().is_ok(), "clone_lock must be released after fetch timeout");
}

/// A symlinked result file, symlinked parent, symlinked marker, or non-regular file
/// is refused (`O_NOFOLLOW` + ancestor walk) and nothing is uploaded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_sf3_symlinked_result_is_refused_and_nothing_uploaded() {
    let root = std::env::temp_dir().join(format!("wh-m4c2-sf3-{}", random_id().short()));
    let ws = root.join("ws");
    let secret_dir = root.join("secret-dir");
    let secret = secret_dir.join("id_ed25519");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&secret_dir).unwrap();
    std::fs::write(&secret, b"TOP-SECRET-KEY\n").unwrap();
    std::fs::write(ws.join("READY"), b"READY_TO_POST 111\n").unwrap();

    // 1. Symlinked leaf result file.
    std::os::unix::fs::symlink(&secret, ws.join("draft.json")).unwrap();
    let spec_leaf = ResultSpec {
        name: "draft".into(),
        files: vec!["draft.json".into()],
        marker: Marker { file: "READY".into(), prefix: "READY_TO_POST".into() },
        required: true,
        bundle: false,
    };
    assert!(wres::stable_read(&ws, &spec_leaf, Duration::ZERO).await.unwrap().is_none(), "symlinked result file must be refused");

    // 2. Symlinked parent directory (`esc -> secret-dir`, result `esc/id_ed25519`).
    std::os::unix::fs::symlink(&secret_dir, ws.join("esc")).unwrap();
    let spec_parent = ResultSpec {
        name: "parent".into(),
        files: vec!["esc/id_ed25519".into()],
        marker: Marker { file: "READY".into(), prefix: "READY_TO_POST".into() },
        required: true,
        bundle: false,
    };
    assert!(wres::stable_read(&ws, &spec_parent, Duration::ZERO).await.unwrap().is_none(), "symlinked parent must be refused");

    // 3. Symlinked marker file.
    let ext_marker = root.join("ext-ready");
    std::fs::write(&ext_marker, b"READY_TO_POST 222\n").unwrap();
    std::os::unix::fs::symlink(&ext_marker, ws.join("LINK_READY")).unwrap();
    std::fs::write(ws.join("ok.txt"), b"ok").unwrap();
    let spec_marker = ResultSpec {
        name: "marker".into(),
        files: vec!["ok.txt".into()],
        marker: Marker { file: "LINK_READY".into(), prefix: "READY_TO_POST".into() },
        required: true,
        bundle: false,
    };
    assert!(wres::stable_read(&ws, &spec_marker, Duration::ZERO).await.unwrap().is_none(), "symlinked marker must be refused");

    // 4. Non-regular file (directory) named as result file.
    std::fs::create_dir_all(ws.join("dir_as_file")).unwrap();
    let spec_dir = ResultSpec {
        name: "dir".into(),
        files: vec!["dir_as_file".into()],
        marker: Marker { file: "READY".into(), prefix: "READY_TO_POST".into() },
        required: true,
        bundle: false,
    };
    assert!(wres::stable_read(&ws, &spec_dir, Duration::ZERO).await.unwrap().is_none(), "directory as result file must be refused");

    // 5. End-to-end `check_attempt`: nothing uploaded to hub, zero `ResultReady` events sent.
    let shared = hub();
    let worker = standin_worker(&root, "sf3", None, vec![], &shared);
    let (cid, me, docket) = {
        let mut core = shared.lock();
        let cid = cs::control_id(core.store.conn()).unwrap();
        let key = Key::generate_ed25519("test");
        let w_id = register_worker_caps(&mut core, "sf3", &key, ["acme/api".to_string()].into(), [IsolationMode::Isolated].into(), true, full_features());
        let docket = open_docket(&mut core);
        let run = accept_git_run(&mut core, &docket, IsolationMode::Isolated, &GitOid::parse("1111111111111111111111111111111111111111").unwrap(), None, None, Policy::default());
        let me = AttemptRef { run, n: 1 };
        let at = core.clock.wall();
        cs::insert_attempt(
            core.store.conn(),
            &cs::NewAttempt {
                run_id: me.run,
                n: 1,
                worker_id: w_id,
                kind: AttemptKind::Embedded,
                phase: AttemptPhase::Running,
                offer_id: Some(OfferId(cs::new_id())),
                workspace_key: Some("git:acme/api:isolated"),
                placement: None,
                at: &at,
            },
        )
        .unwrap();
        (cid, me, docket)
    };
    let watch =
        wres::WatchSpec { control: cid, attempt: me, cwd: ws.to_string_lossy().into_owned(), docket, base: None, specs: vec![spec_leaf, spec_parent, spec_marker, spec_dir] };
    let secret_digest = Digest::of(b"TOP-SECRET-KEY\n");
    let sent = wres::check_attempt(&worker, &watch, Duration::ZERO).await.unwrap();
    assert_eq!(sent, 0, "no symlinked or non-regular result may be uploaded");
    assert!(shared.lock().store.blob(secret_digest.hex()).unwrap().is_none(), "secret blob must never exist on hub");
    let _ = std::fs::remove_dir_all(&root);
}

/// `requeue_superseded` replays `Command::Activate`, chunk cap <= 256 MiB,
/// and `checkpoints::take` checks blob length without re-hashing inside the transaction.
#[test]
fn r2_nits_requeue_superseded_activate_and_chunk_cap_and_take_size() {
    use super::worker_api;
    use crate::execution::ids::{ActivationId, BindingId};

    // Per-worker chunk cap is well below 1 GiB (no ~2 GiB peak).
    const { assert!(worker_api::MAX_CHUNK_BYTES_PER_WORKER <= 256 << 20) };

    // `requeue_superseded` replays a superseded `Command::Activate` once `results.v1` returns.
    let shared = hub();
    let key = Key::generate_ed25519("test");
    let mut core = shared.lock();
    let docket = open_docket(&mut core);
    let w_id = register_worker_caps(&mut core, "nits", &key, ["acme/api".to_string()].into(), [IsolationMode::Isolated].into(), true, full_features());
    let run = accept_git_run(&mut core, &docket, IsolationMode::Isolated, &GitOid::parse("1111111111111111111111111111111111111111").unwrap(), None, None, Policy::default());
    let me = AttemptRef { run, n: 1 };
    let at = core.clock.wall();
    let principal = cs::worker_principal(w_id);
    let c = core.store.conn();
    cs::insert_attempt(
        c,
        &cs::NewAttempt {
            run_id: me.run,
            n: 1,
            worker_id: w_id,
            kind: AttemptKind::Remote,
            phase: AttemptPhase::Running,
            offer_id: Some(OfferId(cs::new_id())),
            workspace_key: Some("git:acme/api:isolated"),
            placement: None,
            at: &at,
        },
    )
    .unwrap();
    let act_id = ActivationId(cs::new_id());
    let bind_id = BindingId(cs::new_id());
    let act = Command::Activate(crate::execution::wire::Activate {
        attempt: me,
        activation: act_id,
        binding: bind_id,
        generation: 1,
        intent_revision: 1,
        ttl_ms: 60_000,
        launch: crate::execution::wire::Launch {
            argv: vec!["true".into()],
            env: BTreeMap::new(),
            unset: vec![],
            cwd: "/tmp".into(),
            then_deliver: None,
            token: false,
            disable_codex_mcp: false,
        },
        results: vec![ResultSpec {
            name: "draft".into(),
            files: vec!["draft.json".into()],
            marker: Marker { file: "READY".into(), prefix: "READY_TO_POST".into() },
            required: true,
            bundle: false,
        }],
        docket: Some(docket.clone()),
        lineage_generation: None,
    });
    cs::outbox_push(c, &principal, Lane::Control, Some(me), Some(1), act, &at).unwrap();
    // Simulate a downgrade that drops `results.v1`: Activate is superseded.
    let downgraded: BTreeSet<String> = ["activation.exec_gate".to_string()].into_iter().collect();
    let superseded = cs::supersede_unsupported_outbox(c, &principal, &downgraded).unwrap();
    assert_eq!(superseded.len(), 1, "Activate carrying results must be superseded when results.v1 drops");
    assert!(!cs::outbox_pending(c, &principal).unwrap().iter().any(|wc| matches!(wc.body, Command::Activate(_))), "superseded Activate must be rewritten in place to ReleaseOffer");

    // Worker upgrades back with `results.v1`: `outbox::requeue_superseded` must replay Activate on Control lane.
    let stats = super::outbox::requeue_superseded(c, &principal, &at).unwrap();
    assert_eq!(stats.requeued, 1, "requeue_superseded must replay superseded Activate");
    let pending = cs::outbox_pending(c, &principal).unwrap();
    assert!(
        pending.iter().any(|wc| wc.lane == Lane::Control && matches!(&wc.body, Command::Activate(a) if a.activation == act_id && a.results.len() == 1)),
        "replayed Activate must be pending on Control lane with its results"
    );

    // `checkpoints::take` checks stored `size` against `bytes.len()` without re-hashing in tx.
    let bad_digest = Digest::of(b"bad-size-key");
    let cp_raw = serde_json::to_vec(&q_cp(vec![], None, vec![])).unwrap();
    core.store
        .write(|tx| {
            tx.conn()
                .execute("INSERT INTO blobs (digest, size, bytes, added_at) VALUES (?1, ?2, ?3, ?4)", rusqlite::params![bad_digest.hex(), (cp_raw.len() + 5) as i64, cp_raw, at])?;
            let (disp, reason) = checkpoints::take(tx, w_id, me, &bad_digest, &at)?;
            assert_eq!(disp, crate::control::admit::Disposition::Refused);
            assert_eq!(reason, Some(ReasonCode::CheckpointIncomplete));
            Ok(())
        })
        .unwrap();
}

// ---- Adversarial probes: tracked symlinks, scans and results ---------------------------

fn r4_symlink_write(path: &str, target: &str) -> (FileChange, Vec<u8>) {
    let b = target.as_bytes().to_vec();
    (FileChange::Write { path: path.into(), mode: 0o120000, digest: Digest::of(&b), bytes: b.len() as u64, untracked: true }, b)
}

fn r4_apply_with_matching_tree(wt: &Path, mut cp: Checkpoint, tar: Option<&[u8]>) -> std::result::Result<Digest, String> {
    let scratch = wt.with_file_name(format!("scratch-{}", random_id().short()));
    let _ = std::process::Command::new("cp").arg("-a").arg(wt).arg(&scratch).status();
    let _ = wcp::apply_and_verify(&scratch, &cp, tar);
    cp.tree = wcp::compute_worktree_tree(&scratch).unwrap();
    let _ = std::fs::remove_dir_all(&scratch);
    wcp::apply_and_verify(wt, &cp, tar).map_err(|r| r.detail)
}

/// R1 & R1b: tracked symlink retargeted outside root by a checkpoint symlink
/// (either via missing/.. or by retargeting an existing hop) must be refused.
#[test]
fn probe_r4_r1_and_r1b_retargeted_tracked_symlink_refused() {
    // R1: tracked dangling `sub/link -> n/../victim` + checkpoint `sub/n -> ..`
    let (root, wt) = q_root("r4r1");
    std::fs::create_dir_all(wt.join("sub")).unwrap();
    std::os::unix::fs::symlink("n/../victim", wt.join("sub/link")).unwrap();
    let (w, b) = r4_symlink_write("sub/n", "..");
    let tar = wcp::pack([("sub/n", 0o120000u32, b.as_slice())]).unwrap();
    let cp = q_cp(vec![w], Some(Digest::of(&tar)), vec![]);
    let res = r4_apply_with_matching_tree(&wt, cp, Some(&tar));
    let _ = std::fs::remove_dir_all(&root);
    assert!(res.is_err(), "R1 retargeted tracked symlink must be refused, got {res:?}");

    // R1b: tracked `sub/n -> .` + `sub/link -> n/../victim` + checkpoint retargets `sub/n -> ..`
    let (root, wt) = q_root("r4r1b");
    std::fs::create_dir_all(wt.join("sub")).unwrap();
    std::os::unix::fs::symlink(".", wt.join("sub/n")).unwrap();
    std::os::unix::fs::symlink("n/../victim", wt.join("sub/link")).unwrap();
    let (w, b) = r4_symlink_write("sub/n", "..");
    let tar = wcp::pack([("sub/n", 0o120000u32, b.as_slice())]).unwrap();
    let cp = q_cp(vec![w], Some(Digest::of(&tar)), vec![]);
    let res = r4_apply_with_matching_tree(&wt, cp, Some(&tar));
    let _ = std::fs::remove_dir_all(&root);
    assert!(res.is_err(), "R1b retargeted existing hop must be refused, got {res:?}");
}

/// R2: tracked symlinks or entries under `.tmp/inputs` are never skipped and are refused.
#[test]
fn probe_r4_r2_tracked_tmp_inputs_refused() {
    let (root, wt) = q_root("r4r2");
    std::fs::create_dir_all(wt.join(".tmp/inputs")).unwrap();
    std::os::unix::fs::symlink(root.join("victim"), wt.join(".tmp/inputs/esc")).unwrap();
    let ver = wcp::verify_worktree_symlinks(&wt);
    let res = r4_apply_with_matching_tree(&wt, q_cp(vec![], None, vec![]), None);
    let _ = std::fs::remove_dir_all(&root);
    assert!(ver.is_err(), "R2 verify_worktree_symlinks must refuse escaping symlink in .tmp/inputs");
    assert!(res.is_err(), "R2 apply_and_verify must refuse tracked entries under .tmp/inputs");

    // Even a plain tracked file under `.tmp/inputs` is refused on restore/verify.
    let (root, wt) = q_root("r4r2-file");
    std::fs::create_dir_all(wt.join(".tmp/inputs")).unwrap();
    std::fs::write(wt.join(".tmp/inputs/foo.txt"), b"tracked").unwrap();
    let res = r4_apply_with_matching_tree(&wt, q_cp(vec![], None, vec![]), None);
    let _ = std::fs::remove_dir_all(&root);
    assert!(res.is_err(), "tracked plain file under .tmp/inputs must be refused on restore/verify");
}

/// R3 (hub + restore end to end): deep tracked symlink retargeted to an absolute
/// path outside root via a checkpoint symlink must be refused on both hub verify and worker restore.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_r4_r3_hub_and_restore_refuse_retargeted_tracked_symlink() {
    let git = GitFixture::new("r4r3");
    let victim = std::fs::canonicalize(&git.root).unwrap().join("hub-victim");
    std::fs::create_dir_all(&victim).unwrap();
    std::fs::write(victim.join("keep.txt"), b"precious").unwrap();
    let depth = 24usize;
    let mut rel = PathBuf::new();
    for i in 0..depth {
        rel.push(format!("d{i}"));
    }
    std::fs::create_dir_all(git.clone.join(&rel)).unwrap();
    let ups = "../".repeat(depth + 1);
    let victim_rel = victim.to_string_lossy().trim_start_matches('/').to_string();
    let link_target = format!("n/{ups}{victim_rel}");
    std::os::unix::fs::symlink(&link_target, git.clone.join(&rel).join("link")).unwrap();
    std::fs::write(git.clone.join(&rel).join("keep"), b"k").unwrap();
    git_in(&git.clone, &git.env, &["add", "."]);
    git_in(&git.clone, &git.env, &["commit", "-m", "deep link"]);
    let c3 = GitOid::parse(&git_in(&git.clone, &git.env, &["rev-parse", "HEAD"])).unwrap();
    let n_rel = format!("{}/n", rel.to_string_lossy());
    let n_target = "../".repeat(depth).trim_end_matches('/').to_string();
    std::os::unix::fs::symlink(&n_target, git.clone.join(&n_rel)).unwrap();
    let tree = wcp::compute_worktree_tree(&git.clone).unwrap();
    std::fs::remove_file(git.clone.join(&n_rel)).unwrap();

    let shared = hub();
    let bsettings = git.bundle_settings();
    let key = Key::generate_ed25519("test");
    let (w_id, me) = {
        let mut core = shared.lock();
        let docket = open_docket(&mut core);
        let w_id = register_worker_caps(&mut core, "mbp", &key, ["acme/api".to_string()].into(), [IsolationMode::Writable].into(), true, full_features());
        let run = accept_git_run(&mut core, &docket, IsolationMode::Writable, &git.c1, Some(git.c1.clone()), Some("build:D-R3".into()), Policy::default());
        let me = AttemptRef { run, n: 1 };
        let at = core.clock.wall();
        let c = core.store.conn();
        cs::insert_attempt(
            c,
            &cs::NewAttempt {
                run_id: me.run,
                n: 1,
                worker_id: w_id,
                kind: AttemptKind::Remote,
                phase: AttemptPhase::Running,
                offer_id: Some(OfferId(cs::new_id())),
                workspace_key: Some("git:acme/api:writable:build:D-R3"),
                placement: None,
                at: &at,
            },
        )
        .unwrap();
        lineages::on_a5(c, "build:D-R3", w_id, me, false, &at).unwrap();
        lineages::on_a11(c, "build:D-R3", me, &at).unwrap();
        (w_id, me)
    };
    let gen_now = lineages::get(shared.lock().store.conn(), "build:D-R3").unwrap().unwrap();
    let (bundle_bytes, refs, _) = bundles::cut_bundle(&git.clone, Path::new("git"), &git.env, Some(&git.c1), &c3, false, "refs/heads/wh/D-R3").unwrap();
    let nb = n_target.as_bytes().to_vec();
    let tar = wcp::pack([(n_rel.as_str(), 0o120000u32, nb.as_slice())]).unwrap();
    let cp = Checkpoint {
        v: 1,
        lineage: "build:D-R3".into(),
        generation: gen_now.generation,
        repo: "acme/api".into(),
        base: git.c1.clone(),
        tip: c3.clone(),
        bundle: crate::execution::workspace::ReturnBundle { digest: Digest::of(&bundle_bytes), bytes: bundle_bytes.len() as u64, base: git.c1.clone(), refs },
        dirty: vec![FileChange::Write { path: n_rel.clone(), mode: 0o120000, digest: Digest::of(&nb), bytes: nb.len() as u64, untracked: true }],
        files: Some(Digest::of(&tar)),
        excluded: vec![],
        tree,
        creator: me,
        worker: w_id,
        at: "2026-12-15T00:00:00.000Z".into(),
    };
    let raw = serde_json::to_vec(&cp).unwrap();
    let cpd = Digest::of(&raw);
    {
        let mut core = shared.lock();
        let at = core.clock.wall();
        core.store
            .write(|tx| {
                tx.put_blob(Digest::of(&bundle_bytes).hex(), &bundle_bytes, &at)?;
                tx.put_blob(Digest::of(&tar).hex(), &tar, &at)?;
                tx.put_blob(cpd.hex(), &raw, &at)?;
                checkpoints::take(tx, w_id, me, &cpd, &at)
            })
            .unwrap();
    }
    let out = checkpoints::verify_with(&shared, &bsettings, &cpd).await.unwrap();
    let ptr = lineages::get(shared.lock().store.conn(), "build:D-R3").unwrap().unwrap().checkpoint;
    assert!(matches!(out, checkpoints::VerifyOutcome::Refused(_)), "R3 hub verify must refuse, got {out:?}");
    assert_eq!(ptr, None, "R3 must never advance lineage pointer");

    let rwt = git.root.join("restore-wt");
    git_in(&git.clone, &git.env, &["worktree", "add", "--quiet", "--detach", rwt.to_str().unwrap(), c3.as_str()]);
    let res = wcp::apply_and_verify(&rwt, &cp, Some(&tar));
    assert!(res.is_err(), "R3 restoring worker must refuse retargeted symlink");
}

/// R4: `scan_worktree` reads via `safe_fs`, never reads through symlinked parents
/// (including `.tmp/inputs/**`), and records symlinked parents as `SymlinkOutside`.
#[test]
fn probe_r4_r4_scan_never_reads_through_symlink_parent() {
    let git = GitFixture::new("r4r4");
    let secret_dir = git.root.join("secret-dir");
    std::fs::create_dir_all(&secret_dir).unwrap();
    std::fs::write(secret_dir.join("id_ed25519"), b"TOP-SECRET-KEY\n").unwrap();
    for (dir, file) in [("k", "k/id_ed25519"), (".tmp/inputs/k", ".tmp/inputs/k/id_ed25519")] {
        std::fs::create_dir_all(git.clone.join(dir)).unwrap();
        std::fs::write(git.clone.join(file), b"dummy\n").unwrap();
    }
    git_in(&git.clone, &git.env, &["add", "-f", "."]);
    git_in(&git.clone, &git.env, &["commit", "-m", "decoys"]);
    let tip = GitOid::parse(&git_in(&git.clone, &git.env, &["rev-parse", "HEAD"])).unwrap();
    std::fs::remove_dir_all(git.clone.join("k")).unwrap();
    std::os::unix::fs::symlink(&secret_dir, git.clone.join("k")).unwrap();
    std::fs::remove_dir_all(git.clone.join(".tmp/inputs/k")).unwrap();
    std::os::unix::fs::symlink(&secret_dir, git.clone.join(".tmp/inputs/k")).unwrap();
    let s = wcp::scan_worktree(&git.clone, Path::new("git"), &git.env, &tip).unwrap();
    assert!(s.write_bytes.is_empty(), "R4 must never upload secret bytes through symlinked parents: {:?}", s.write_bytes.keys().collect::<Vec<_>>());
    assert!(s.excluded.iter().any(|e| e.path == "k/id_ed25519" && e.why == ExcludeWhy::SymlinkOutside));
    assert!(s.excluded.iter().any(|e| e.path == ".tmp/inputs/k/id_ed25519" && e.why == ExcludeWhy::SymlinkOutside));
}

/// R6-scan:
/// `scan_worktree` excludes FIFOs (`SpecialFile`) immediately without blocking,
/// excludes hard links (`HardLink`) without leaking bytes, and agrees with
/// `compute_worktree_tree` on leaving `.tmp/inputs` out of the tree.
#[test]
fn probe_r4_r6_scan_refuses_fifo_without_blocking_and_refuses_hardlink() {
    let git = GitFixture::new("r4r6scan");
    std::fs::write(git.root.join("outside.txt"), b"OUTSIDE-BYTES\n").unwrap();

    // 1. Tracked file replaced by a FIFO: must NOT stall and must exclude as SpecialFile (never upload).
    std::fs::remove_file(git.clone.join("README.md")).unwrap();
    assert!(std::process::Command::new("mkfifo").arg(git.clone.join("README.md")).status().unwrap().success());
    let t0 = std::time::Instant::now();
    let fifo_scan = wcp::scan_worktree(&git.clone, Path::new("git"), &git.env, &git.c2).unwrap();
    assert!(t0.elapsed() < Duration::from_secs(2), "scan_worktree must not stall on FIFO, took {:?}", t0.elapsed());
    assert!(!fifo_scan.write_bytes.contains_key("README.md"), "FIFO must never be read or uploaded");
    assert!(fifo_scan.excluded.iter().any(|e| e.path == "README.md" && e.why == ExcludeWhy::SpecialFile));

    // 2. Hard link (`nlink > 1`) in worktree: must be excluded as HardLink (never upload outside bytes).
    std::fs::remove_file(git.clone.join("README.md")).unwrap();
    std::fs::write(git.clone.join("README.md"), "# api\n").unwrap();
    std::fs::hard_link(git.root.join("outside.txt"), git.clone.join("notes.txt")).unwrap();
    let hl_scan = wcp::scan_worktree(&git.clone, Path::new("git"), &git.env, &git.c2).unwrap();
    assert!(!hl_scan.write_bytes.contains_key("notes.txt"), "hard link must never be read or uploaded");
    assert!(hl_scan.excluded.iter().any(|e| e.path == "notes.txt" && e.why == ExcludeWhy::HardLink));
    std::fs::remove_file(git.clone.join("notes.txt")).unwrap();

    // 3. Tracked `.tmp/inputs/f` is excluded from scan tree (matching `compute_worktree_tree`),
    //    and refused on restore.
    std::fs::create_dir_all(git.clone.join(".tmp/inputs")).unwrap();
    std::fs::write(git.clone.join(".tmp/inputs/f"), b"tracked").unwrap();
    git_in(&git.clone, &git.env, &["add", "-f", ".tmp/inputs/f"]);
    git_in(&git.clone, &git.env, &["commit", "-m", "tracked tmp inputs"]);
    let tip = GitOid::parse(&git_in(&git.clone, &git.env, &["rev-parse", "HEAD"])).unwrap();
    let scanned = wcp::scan_worktree(&git.clone, Path::new("git"), &git.env, &tip).unwrap();
    let walked = wcp::compute_worktree_tree(&git.clone).unwrap();
    assert_eq!(scanned.tree, walked, "scan and tree digest must agree on .tmp/inputs");
}

/// R5b & R6-results: `results::stable_read` routes through `safe_fs`,
/// eliminating the ancestor-swap TOCTOU race and refusing FIFOs and hard links (`nlink > 1`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn probe_r4_r5b_and_r6_results_atomic_no_toctou_fifo_and_hardlink() {
    let root = std::env::temp_dir().join(format!("wh-m4c4-r5r6-{}", random_id().short()));
    let ws = root.join("ws");
    let secret_dir = root.join("secret-dir");
    std::fs::create_dir_all(ws.join("d")).unwrap();
    std::fs::create_dir_all(&secret_dir).unwrap();
    std::fs::write(secret_dir.join("id_ed25519"), b"TOP-SECRET-KEY\n").unwrap();
    std::fs::write(ws.join("d/id_ed25519"), b"decoy\n").unwrap();
    std::fs::write(ws.join("READY"), b"READY_TO_POST 1\n").unwrap();

    // 1. FIFO marker must be refused immediately without blocking.
    assert!(std::process::Command::new("mkfifo").arg(ws.join("FIFO_READY")).status().unwrap().success());
    let spec_fifo = ResultSpec { name: "fifo".into(), files: vec![], marker: Marker { file: "FIFO_READY".into(), prefix: "READY_TO_POST".into() }, required: true, bundle: false };
    let t0 = std::time::Instant::now();
    let r_fifo = wres::stable_read(&ws, &spec_fifo, Duration::ZERO).await.unwrap();
    assert!(r_fifo.is_none(), "FIFO marker must be refused");
    assert!(t0.elapsed() < Duration::from_secs(1), "FIFO marker must not block");

    // 2. Hard-linked result file (`nlink > 1`) must be refused.
    std::fs::write(root.join("outside.txt"), b"OUTSIDE-BYTES\n").unwrap();
    std::fs::hard_link(root.join("outside.txt"), ws.join("hl.txt")).unwrap();
    let spec_hl =
        ResultSpec { name: "hl".into(), files: vec!["hl.txt".into()], marker: Marker { file: "READY".into(), prefix: "READY_TO_POST".into() }, required: true, bundle: false };
    assert!(wres::stable_read(&ws, &spec_hl, Duration::ZERO).await.unwrap().is_none(), "hard-linked result must be refused");

    // 3. Atomic `renamex_np(RENAME_SWAP)` dir <-> symlink race must never leak secrets.
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        unsafe extern "C" {
            fn renamex_np(from: *const libc::c_char, to: *const libc::c_char, flags: u32) -> libc::c_int;
        }
        std::os::unix::fs::symlink(&secret_dir, ws.join("lnk")).unwrap();
        let a = std::ffi::CString::new(ws.join("d").as_os_str().as_bytes()).unwrap();
        let b = std::ffi::CString::new(ws.join("lnk").as_os_str().as_bytes()).unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flipper = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    unsafe { renamex_np(a.as_ptr(), b.as_ptr(), 0x2) };
                }
            })
        };
        let spec = ResultSpec {
            name: "draft".into(),
            files: vec!["d/id_ed25519".into()],
            marker: Marker { file: "READY".into(), prefix: "READY_TO_POST".into() },
            required: true,
            bundle: false,
        };
        let mut leaked = 0usize;
        let started = std::time::Instant::now();
        while started.elapsed() < Duration::from_secs(2) && leaked == 0 {
            if let Ok(Some(snap)) = wres::stable_read(&ws, &spec, Duration::ZERO).await
                && snap.files[0].1 == b"TOP-SECRET-KEY\n"
            {
                leaked += 1;
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = flipper.join();
        assert_eq!(leaked, 0, "R5b atomic rename swap must never leak secret bytes");
    }

    let _ = std::fs::remove_dir_all(&root);
}

/// Verify & restore never run LFS smudge filters, >255-byte component is a
/// permanent `InvalidInput`, `.git:` streams are refused, and symlink targets naming `.git`
/// are refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r4_nits_lfs_smudge_disabled_long_name_permanent_streams_and_dot_git_target() {
    // Path component over 255 bytes is a permanent `InvalidInput` (never retryable `PrepareFailed`).
    let (root, wt) = q_root("r4nit2");
    let too_long = "a".repeat(256);
    let cp_long = q_cp(vec![FileChange::Delete { path: too_long.clone() }], None, vec![]);
    let err = wcp::apply_and_verify(&wt, &cp_long, None).unwrap_err();
    assert_eq!(err.reason, ReasonCode::InvalidInput, "component > 255 bytes must return InvalidInput, got {:?}", err.reason);
    assert!(err.permanent, "component > 255 bytes must be permanent");
    let _ = std::fs::remove_dir_all(&root);

    // `.git:` and NTFS alternate data streams are refused.
    for s in [".git:x", ".git::$INDEX_ALLOCATION", ".GIT:stream", "dir/.git:alt/f"] {
        assert!(wcp::safe_rel_path(s).is_err(), "stream path {s:?} must be refused");
    }

    // Checkpoint symlink whose target names `.git` in any component is refused.
    let (root, wt) = q_root("r4nit4");
    std::fs::write(wt.join(".git"), b"gitdir: /real/admin\n").unwrap();
    for bad_target in [".git", ".GIT", "sub/.git/hooks", "../wt/.git"] {
        let (w, b) = r4_symlink_write("badlink", bad_target);
        let tar = wcp::pack([("badlink", 0o120000u32, b.as_slice())]).unwrap();
        let cp = q_cp(vec![w], Some(Digest::of(&tar)), vec![]);
        let res = wcp::apply_and_verify(&wt, &cp, Some(&tar));
        assert!(res.is_err(), "symlink target {bad_target:?} naming .git must be refused");
    }
    let _ = std::fs::remove_dir_all(&root);

    // Hub verify disables LFS smudge/process filters so configured LFS filters never execute.
    let git = GitFixture::new("r4nit1");
    let canary = git.root.join("lfs-ran");
    std::fs::write(git.clone.join(".gitattributes"), b"*.bin filter=lfs diff=lfs merge=lfs -text\n").unwrap();
    std::fs::write(git.clone.join("data.bin"), b"pointer-content\n").unwrap();
    git_in(&git.clone, &git.env, &["add", ".gitattributes", "data.bin"]);
    git_in(&git.clone, &git.env, &["commit", "-m", "lfs file"]);
    let c3 = GitOid::parse(&git_in(&git.clone, &git.env, &["rev-parse", "HEAD"])).unwrap();
    // Configure a smudge canary on the clone: if LFS runs during verify checkout, it creates `canary`.
    let smudge_cmd = format!("sh -c 'touch \"{}\"; cat'", canary.display());
    git_in(&git.clone, &git.env, &["config", "filter.lfs.smudge", &smudge_cmd]);
    git_in(&git.clone, &git.env, &["config", "filter.lfs.required", "true"]);

    let shared = hub();
    let bsettings = git.bundle_settings();
    let key = Key::generate_ed25519("test");
    let (w_id, me) = {
        let mut core = shared.lock();
        let docket = open_docket(&mut core);
        let w_id = register_worker_caps(&mut core, "mbp", &key, ["acme/api".to_string()].into(), [IsolationMode::Writable].into(), true, full_features());
        let run = accept_git_run(&mut core, &docket, IsolationMode::Writable, &git.c1, Some(git.c1.clone()), Some("build:D-LFS".into()), Policy::default());
        let me = AttemptRef { run, n: 1 };
        let at = core.clock.wall();
        let c = core.store.conn();
        cs::insert_attempt(
            c,
            &cs::NewAttempt {
                run_id: me.run,
                n: 1,
                worker_id: w_id,
                kind: AttemptKind::Remote,
                phase: AttemptPhase::Running,
                offer_id: Some(OfferId(cs::new_id())),
                workspace_key: Some("git:acme/api:writable:build:D-LFS"),
                placement: None,
                at: &at,
            },
        )
        .unwrap();
        lineages::on_a5(c, "build:D-LFS", w_id, me, false, &at).unwrap();
        lineages::on_a11(c, "build:D-LFS", me, &at).unwrap();
        (w_id, me)
    };
    let gen_now = lineages::get(shared.lock().store.conn(), "build:D-LFS").unwrap().unwrap();
    let (bundle_bytes, refs, _) = bundles::cut_bundle(&git.clone, Path::new("git"), &git.env, Some(&git.c1), &c3, false, "refs/heads/wh/D-LFS").unwrap();
    let tree = wcp::compute_worktree_tree(&git.clone).unwrap();
    let cp = Checkpoint {
        v: 1,
        lineage: "build:D-LFS".into(),
        generation: gen_now.generation,
        repo: "acme/api".into(),
        base: git.c1.clone(),
        tip: c3.clone(),
        bundle: crate::execution::workspace::ReturnBundle { digest: Digest::of(&bundle_bytes), bytes: bundle_bytes.len() as u64, base: git.c1.clone(), refs },
        dirty: vec![],
        files: None,
        excluded: vec![],
        tree,
        creator: me,
        worker: w_id,
        at: "2026-12-15T00:00:00.000Z".into(),
    };
    let raw = serde_json::to_vec(&cp).unwrap();
    let cpd = Digest::of(&raw);
    {
        let mut core = shared.lock();
        let at = core.clock.wall();
        core.store
            .write(|tx| {
                tx.put_blob(Digest::of(&bundle_bytes).hex(), &bundle_bytes, &at)?;
                tx.put_blob(cpd.hex(), &raw, &at)?;
                checkpoints::take(tx, w_id, me, &cpd, &at)
            })
            .unwrap();
    }
    let out = checkpoints::verify_with(&shared, &bsettings, &cpd).await.unwrap();
    assert!(matches!(out, checkpoints::VerifyOutcome::Verified { .. }), "verify should succeed with LFS smudge skipped, got {out:?}");
    assert!(!canary.exists(), "LFS smudge filter must NEVER execute during verify checkout");
}

// ---- Adversarial probes: symlinks, hard links, deep and long paths ---------------------

/// N4 & N4b: legitimate in-tree relative symlinks (including a symlink inside a brand-new
/// directory that holds no other file, e.g. `tools/run -> ../scripts/run.sh`) restore and verify.
#[test]
fn probe_s5_n4_and_n4b_legit_symlinks_in_new_dirs_restore_and_verify() {
    use crate::worker::safe_fs as sfs;

    // N4: suite of legitimate relative, chained, absolute-canon, and absolute-noncanon links.
    let (root, wt) = q_root("s5n4");
    std::fs::create_dir_all(wt.join("node_modules/x/bin")).unwrap();
    std::fs::write(wt.join("node_modules/x/bin/x"), b"#!/bin/sh\n").unwrap();
    std::fs::create_dir_all(wt.join("node_modules/.bin")).unwrap();
    let canon = std::fs::canonicalize(&wt).unwrap();
    let abs_noncanon = wt.join("node_modules/x").to_string_lossy().into_owned();
    let entries: Vec<(String, String)> = vec![
        ("node_modules/.bin/x".into(), "../x/bin/x".into()),
        ("self".into(), ".".into()),
        ("dang".into(), "missing/file".into()),
        ("chain/a".into(), "../node_modules/.bin/x".into()),
        ("abs_canon".into(), canon.join("node_modules/x/bin").to_string_lossy().into_owned()),
        ("abs_var".into(), abs_noncanon),
        ("dirlink".into(), "node_modules/x".into()),
        ("via_dirlink".into(), "dirlink/bin/x".into()),
        ("up_and_down".into(), "node_modules/../node_modules/x".into()),
    ];
    let r = sfs::Root::open(&wt).unwrap();
    for (p, t) in &entries {
        assert!(r.symlink_resolves_inside(Path::new(p), Path::new(t)), "N4 symlink {p} -> {t} must resolve inside root");
    }
    let ents: Vec<(&str, u32, &[u8])> = entries.iter().map(|(p, t)| (p.as_str(), 0o120000u32, t.as_bytes())).collect();
    let tar = wcp::pack(ents.clone()).unwrap();
    let dirty = ents.iter().map(|(p, m, b)| FileChange::Write { path: p.to_string(), mode: *m, digest: Digest::of(b), bytes: b.len() as u64, untracked: true }).collect();
    let mut cp = q_cp(dirty, Some(Digest::of(&tar)), vec![]);
    let mut tree_rows: Vec<(u32, Digest, String)> = vec![(0o100644, Digest::of(b"#!/bin/sh\n"), "node_modules/x/bin/x".into())];
    for (p, t) in &entries {
        tree_rows.push((0o120000, Digest::of(t.as_bytes()), p.clone()));
    }
    cp.tree = tree_digest(tree_rows.iter().map(|(m, d, p)| (*m, d, p.as_str())));
    wcp::apply_and_verify(&wt, &cp, Some(&tar)).expect("N4 legitimate symlinks must restore and verify");
    wcp::verify_worktree_symlinks(&wt).expect("N4 post-restore verify_worktree_symlinks must pass");
    let _ = std::fs::remove_dir_all(&root);

    // N4b: scan + restore round-trip of `tools/run -> ../scripts/run.sh` in a new directory.
    let git = GitFixture::new("s5n4b");
    std::fs::create_dir_all(git.clone.join("tools")).unwrap();
    std::os::unix::fs::symlink("../scripts/run.sh", git.clone.join("tools/run")).unwrap();
    let s = wcp::scan_worktree(&git.clone, Path::new("git"), &git.env, &git.c2).unwrap();
    assert!(s.excluded.is_empty(), "N4b must not exclude tools/run: {:?}", s.excluded);
    let ents: Vec<(&str, u32, &[u8])> = s.write_bytes.iter().map(|(p, (m, b))| (p.as_str(), *m, b.as_slice())).collect();
    let tar = wcp::pack(ents).unwrap();
    let rwt = git.root.join("restore-wt");
    git_in(&git.clone, &git.env, &["worktree", "add", "--quiet", "--detach", rwt.to_str().unwrap(), git.c2.as_str()]);
    let mut cp = q_cp(s.dirty.clone(), Some(Digest::of(&tar)), vec![]);
    cp.tree = s.tree.clone();
    wcp::apply_and_verify(&rwt, &cp, Some(&tar)).expect("N4b symlink in new folder must restore and verify");
    assert_eq!(std::fs::read_link(rwt.join("tools/run")).unwrap(), Path::new("../scripts/run.sh"));
}

/// N1: a live agent looping `link(secret, ws/r.txt); unlink(ws/r.txt)` must never
/// leak `secret` through either `read_regular_file` or `read_scan_entry`.
#[test]
fn probe_s5_n1_hardlink_toctou_results_and_scan() {
    use crate::worker::safe_fs as sfs;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;

    let (root, wt) = q_root("s5n1");
    let secret = root.join("secret.txt");
    std::fs::write(&secret, b"TOP-SECRET\n").unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flipper = {
        let stop = stop.clone();
        let s = CString::new(secret.as_os_str().as_bytes()).unwrap();
        let l = CString::new(wt.join("r.txt").as_os_str().as_bytes()).unwrap();
        std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                unsafe {
                    libc::link(s.as_ptr(), l.as_ptr());
                    libc::unlink(l.as_ptr());
                }
            }
        })
    };
    let r = sfs::Root::open(&wt).unwrap();
    let (mut leaked_res, mut leaked_scan) = (0usize, 0usize);
    let started = std::time::Instant::now();
    while started.elapsed() < Duration::from_secs(3) && leaked_res == 0 && leaked_scan == 0 {
        if let Ok(b) = r.read_regular_file("r.txt", None, true)
            && b == b"TOP-SECRET\n"
        {
            leaked_res += 1;
        }
        if let Ok(sfs::ScannedEntry::Regular { bytes, .. }) = r.read_scan_entry("r.txt", 1 << 20)
            && bytes == b"TOP-SECRET\n"
        {
            leaked_scan += 1;
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = flipper.join();
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(leaked_res, 0, "N1 hard-link race must never leak via read_regular_file");
    assert_eq!(leaked_scan, 0, "N1 hard-link race must never leak via read_scan_entry");
}

/// N10: `compute_worktree_tree` streams SHA-256 as it walks so a 300 MiB tree
/// does not buffer file contents in RAM.
#[test]
fn probe_s5_n10_tree_digest_peak_memory() {
    fn maxrss_bytes() -> u64 {
        let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
        unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
        #[cfg(target_os = "macos")]
        {
            ru.ru_maxrss as u64
        }
        #[cfg(not(target_os = "macos"))]
        {
            (ru.ru_maxrss as u64).saturating_mul(1024)
        }
    }
    let root = std::env::temp_dir().join(format!("wh-m4c5-n10-{}", random_id().short()));
    let wt = root.join("wt");
    std::fs::create_dir_all(&wt).unwrap();
    let chunk = vec![7u8; 2 << 20];
    for i in 0..150 {
        std::fs::write(wt.join(format!("f{i}")), &chunk).unwrap();
    }
    drop(chunk);
    let before = maxrss_bytes();
    let d = wcp::compute_worktree_tree(&wt).unwrap();
    let after = maxrss_bytes();
    let _ = std::fs::remove_dir_all(&root);
    let growth_mib = after.saturating_sub(before) >> 20;
    // `ru_maxrss` is process-wide (includes sibling parallel tests during `cargo test`),
    // while buffering a 300 MiB tree would add >= 300 MiB on its own.
    assert!(growth_mib < 200, "300 MiB tree walk must stream hashes without buffering all bytes (RSS grew by {growth_mib} MiB, digest={d})");
}

/// N6: `Root::open` refuses a symlinked workspace root (`O_NOFOLLOW` + dev/ino check),
/// and results pin one root fd at Prepare time so swapping `cwd` for a symlink later leaks nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_s5_n6_root_symlink_refused_and_results_pins_root_fd() {
    use crate::worker::safe_fs as sfs;

    let (root, ws) = q_root("s5n6");
    let secret_dir = root.join("secret-dir");
    std::fs::create_dir_all(&secret_dir).unwrap();
    std::fs::write(secret_dir.join("id"), b"TOP-SECRET\n").unwrap();
    std::fs::write(secret_dir.join("READY"), b"READY_TO_POST 1\n").unwrap();
    let ws_link = root.join("ws-link");
    std::os::unix::fs::symlink(&secret_dir, &ws_link).unwrap();

    // Direct `Root::open` and `stable_read` refuse a symlinked root.
    assert!(sfs::Root::open(&ws_link).is_err(), "N6 Root::open must refuse a symlinked root");
    let spec =
        ResultSpec { name: "draft".into(), files: vec!["id".into()], marker: Marker { file: "READY".into(), prefix: "READY_TO_POST".into() }, required: true, bundle: false };
    assert!(wres::stable_read(&ws_link, &spec, Duration::ZERO).await.unwrap().is_none(), "N6 stable_read must refuse a symlinked root");

    // Pinned root fd from Prepare time is unaffected if `ws` is later swapped for a symlink.
    let shared = hub();
    let worker = standin_worker(&root, "n6", None, vec![], &shared);
    let (cid, me, docket) = {
        let mut core = shared.lock();
        let cid = cs::control_id(core.store.conn()).unwrap();
        let key = Key::generate_ed25519("test");
        let w_id = register_worker_caps(&mut core, "n6", &key, ["acme/api".to_string()].into(), [IsolationMode::Isolated].into(), true, full_features());
        let docket = open_docket(&mut core);
        let run = accept_git_run(&mut core, &docket, IsolationMode::Isolated, &GitOid::parse("1111111111111111111111111111111111111111").unwrap(), None, None, Policy::default());
        let me = AttemptRef { run, n: 1 };
        let at = core.clock.wall();
        cs::insert_attempt(
            core.store.conn(),
            &cs::NewAttempt {
                run_id: me.run,
                n: 1,
                worker_id: w_id,
                kind: AttemptKind::Embedded,
                phase: AttemptPhase::Running,
                offer_id: Some(OfferId(cs::new_id())),
                workspace_key: Some("git:acme/api:isolated"),
                placement: None,
                at: &at,
            },
        )
        .unwrap();
        (cid, me, docket)
    };
    assert!(worker.results.pin_root(me, &ws).is_some(), "pinning real ws root must succeed");
    // Swap `ws` path on disk for a symlink to `secret_dir`.
    let moved_ws = root.join("ws-moved");
    std::fs::rename(&ws, &moved_ws).unwrap();
    std::os::unix::fs::symlink(&secret_dir, &ws).unwrap();
    let watch = wres::WatchSpec { control: cid, attempt: me, cwd: ws.to_string_lossy().into_owned(), docket, base: None, specs: vec![spec] };
    let sent = wres::check_attempt(&worker, &watch, Duration::ZERO).await.unwrap();
    assert_eq!(sent, 0, "pinned root fd must never follow swapped symlink at cwd path");
    assert!(shared.lock().store.blob(Digest::of(b"TOP-SECRET\n").hex()).unwrap().is_none(), "secret bytes must never reach hub");
    worker.results.forget(me);
    let _ = std::fs::remove_dir_all(&root);
}

/// N3, N3b & N11: deleting a tracked symlink, swapping file <-> symlink,
/// and replacing a tracked folder (`docs/`) with a regular file (`docs`) all scan,
/// restore, and verify cleanly.
#[test]
fn probe_s5_n3_and_n11_ordinary_edits_restore() {
    // N3: deleting a tracked symlink (`link`).
    let git = GitFixture::new("s5n3");
    std::fs::remove_file(git.clone.join("link")).unwrap();
    let s = wcp::scan_worktree(&git.clone, Path::new("git"), &git.env, &git.c2).unwrap();
    assert!(s.dirty.iter().any(|c| matches!(c, FileChange::Delete { path } if path == "link")));
    let rwt = git.root.join("restore-wt");
    git_in(&git.clone, &git.env, &["worktree", "add", "--quiet", "--detach", rwt.to_str().unwrap(), git.c2.as_str()]);
    let mut cp = q_cp(s.dirty.clone(), None, vec![]);
    cp.tree = s.tree.clone();
    wcp::apply_and_verify(&rwt, &cp, None).expect("N3 delete tracked symlink must restore and verify");
    assert!(std::fs::symlink_metadata(rwt.join("link")).is_err());
    assert!(rwt.join("README.md").exists(), "symlink target must remain intact");

    // N3b: tracked symlink replaced by regular file + regular file replaced by symlink.
    let git2 = GitFixture::new("s5n3b");
    std::fs::remove_file(git2.clone.join("link")).unwrap();
    std::fs::write(git2.clone.join("link"), b"now a file\n").unwrap();
    std::fs::remove_file(git2.clone.join("docs/old.md")).unwrap();
    std::os::unix::fs::symlink("../README.md", git2.clone.join("docs/old.md")).unwrap();
    let s2 = wcp::scan_worktree(&git2.clone, Path::new("git"), &git2.env, &git2.c2).unwrap();
    let ents: Vec<(&str, u32, &[u8])> = s2.write_bytes.iter().map(|(p, (m, b))| (p.as_str(), *m, b.as_slice())).collect();
    let tar2 = wcp::pack(ents).unwrap();
    let rwt2 = git2.root.join("restore-wt");
    git_in(&git2.clone, &git2.env, &["worktree", "add", "--quiet", "--detach", rwt2.to_str().unwrap(), git2.c2.as_str()]);
    let mut cp2 = q_cp(s2.dirty.clone(), Some(Digest::of(&tar2)), vec![]);
    cp2.tree = s2.tree.clone();
    wcp::apply_and_verify(&rwt2, &cp2, Some(&tar2)).expect("N3b file <-> symlink swap must restore and verify");
    assert_eq!(std::fs::read(rwt2.join("link")).unwrap(), b"now a file\n");
    assert_eq!(std::fs::read_link(rwt2.join("docs/old.md")).unwrap(), Path::new("../README.md"));

    // N11: tracked folder (`docs/`) replaced by a regular file (`docs`).
    let git11 = GitFixture::new("s5n11");
    std::fs::remove_dir_all(git11.clone.join("docs")).unwrap();
    std::fs::write(git11.clone.join("docs"), b"now a file\n").unwrap();
    let s11 = wcp::scan_worktree(&git11.clone, Path::new("git"), &git11.env, &git11.c2).unwrap();
    assert!(s11.excluded.is_empty(), "N11 must not exclude docs/old.md as SymlinkOutside: {:?}", s11.excluded);
    assert!(s11.dirty.iter().any(|c| matches!(c, FileChange::Delete { path } if path == "docs/old.md")));
    assert!(s11.dirty.iter().any(|c| matches!(c, FileChange::Write { path, .. } if path == "docs")));
    let ents11: Vec<(&str, u32, &[u8])> = s11.write_bytes.iter().map(|(p, (m, b))| (p.as_str(), *m, b.as_slice())).collect();
    let tar11 = wcp::pack(ents11).unwrap();
    let rwt11 = git11.root.join("restore-wt");
    git_in(&git11.clone, &git11.env, &["worktree", "add", "--quiet", "--detach", rwt11.to_str().unwrap(), git11.c2.as_str()]);
    let mut cp11 = q_cp(s11.dirty.clone(), Some(Digest::of(&tar11)), vec![]);
    cp11.tree = s11.tree.clone();
    wcp::apply_and_verify(&rwt11, &cp11, Some(&tar11)).expect("N11 dir replaced by file must restore and verify");
    assert_eq!(std::fs::read(rwt11.join("docs")).unwrap(), b"now a file\n");
}

/// N5, N8 and others: depth > 256 returns permanent `InvalidInput` without hitting `EMFILE`,
/// long paths > `PATH_MAX` succeed via component fallback, leftover `.wh-tmp-*` files are
/// swept at apply start, unsafe names (`git~1`, `a\b`) are recorded in `excluded` (`UnsafePath`),
/// oversized markers are refused, and a FIFO `.git` never hangs `read_regular_file_at_path`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_s5_n5_n8_and_r5_nits() {
    use crate::worker::safe_fs as sfs;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;

    // 1. N5: depth > 256 returns permanent InvalidInput; depth 180 works cleanly with O(1) fds.
    let (root5, wt5) = q_root("s5n5");
    let r5 = sfs::Root::open(&wt5).unwrap();
    let deep_ok = vec!["d"; 180].join("/") + "/f";
    r5.write_file(&deep_ok, b"ok", 0o644, true).unwrap();
    assert_eq!(r5.read_regular_file(&deep_ok, None, true).unwrap(), b"ok");
    r5.verify_all_symlinks().unwrap();
    assert_eq!(r5.walk_tree().unwrap().len(), 1);
    r5.remove_entry_recursive_no_symlink("d").unwrap();
    assert!(!wt5.join("d").exists());

    let too_deep = vec!["d"; sfs::MAX_DIR_DEPTH + 2].join("/") + "/f";
    let err = wcp::apply_and_verify(&wt5, &q_cp(vec![FileChange::Delete { path: too_deep }], None, vec![]), None).unwrap_err();
    assert_eq!(err.reason, ReasonCode::InvalidInput, "depth > 256 must be permanent InvalidInput, got {:?}", err.reason);
    assert!(err.permanent);
    let _ = std::fs::remove_dir_all(&root5);

    // 2. N8: path longer than PATH_MAX (1,609 bytes) succeeds across write, read, scan, symlink, verify.
    let (root8, wt8) = q_root("s5n8");
    let r8 = sfs::Root::open(&wt8).unwrap();
    let rel8 = (0..8).map(|i| format!("{}{i}", "p".repeat(200))).collect::<Vec<_>>().join("/") + "/f";
    assert!(rel8.len() > 1024);
    r8.write_file(&rel8, b"long", 0o644, true).unwrap();
    assert_eq!(r8.read_regular_file(&rel8, None, false).unwrap(), b"long");
    assert_eq!(r8.read_regular_file(&rel8, None, true).unwrap(), b"long");
    assert!(matches!(r8.read_scan_entry(&rel8, 100).unwrap(), sfs::ScannedEntry::Regular { .. }));
    let link8 = rel8.replace("/f", "/l");
    r8.create_symlink(&link8, "f").unwrap();
    r8.verify_all_symlinks().unwrap();
    let _ = std::fs::remove_dir_all(&root8);

    // 3. Skipped unsafe names (`git~1`, `a\b`) are recorded in `excluded` (`UnsafePath`)
    //    and the checkpoint still restores cleanly.
    let git = GitFixture::new("s5nit8");
    std::fs::write(git.clone.join("git~1"), b"tricky").unwrap();
    std::fs::write(git.clone.join(r"a\b"), b"backslash").unwrap();
    let s = wcp::scan_worktree(&git.clone, Path::new("git"), &git.env, &git.c2).unwrap();
    assert!(s.excluded.iter().any(|e| e.path == "git~1" && e.why == ExcludeWhy::UnsafePath), "git~1 must be excluded as UnsafePath: {:?}", s.excluded);
    assert!(s.excluded.iter().any(|e| e.path == r"a\b" && e.why == ExcludeWhy::UnsafePath), "a\\b must be excluded as UnsafePath: {:?}", s.excluded);
    let rwt = git.root.join("restore-wt");
    git_in(&git.clone, &git.env, &["worktree", "add", "--quiet", "--detach", rwt.to_str().unwrap(), git.c2.as_str()]);
    // Plant a leftover `.wh-tmp-*` regular file and verify apply sweeps it before tree digest.
    std::fs::write(rwt.join(".wh-tmp-leftover"), b"stale").unwrap();
    let mut cp = q_cp(s.dirty.clone(), None, vec![]);
    cp.excluded = s.excluded.clone();
    cp.tree = s.tree.clone();
    wcp::apply_and_verify(&rwt, &cp, None).expect("checkpoint with UnsafePath exclusion and leftover .wh-tmp must restore");
    assert!(!rwt.join(".wh-tmp-leftover").exists(), "leftover .wh-tmp-* must be swept at apply start");

    // 4. Marker exceeding MAX_MARKER_BYTES is refused cleanly.
    let (root6, ws6) = q_root("s5nit6");
    let big_marker = vec![b'A'; (wres::MAX_MARKER_BYTES as usize) + 64];
    std::fs::write(ws6.join("READY"), &big_marker).unwrap();
    let spec6 = ResultSpec { name: "m".into(), files: vec![], marker: Marker { file: "READY".into(), prefix: "AAAA".into() }, required: true, bundle: false };
    assert!(wres::stable_read(&ws6, &spec6, Duration::ZERO).await.unwrap().is_none(), "oversized marker must be refused");
    let _ = std::fs::remove_dir_all(&root6);

    // 5. FIFO `.git` file is refused immediately without blocking.
    let (root11, wt11) = q_root("s5nit11");
    let fifo = wt11.join(".git");
    let fifo_c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
    let t0 = std::time::Instant::now();
    assert!(sfs::read_regular_file_at_path(&fifo, 64 * 1024).is_err());
    assert!(t0.elapsed() < Duration::from_secs(1), "FIFO .git read must not block");
    let _ = std::fs::remove_dir_all(&root11);
}

/// A second Register (even when
/// features grow again) never re-queues a previously re-queued row twice,
/// preserves original lane and expected_revision, skips still-unsupported
/// commands, and enforces per-command liveness rules while clearing dead rows.
#[tokio::test]
async fn r7_second_register_never_requeues_a_row_twice() {
    use crate::execution::ids::{ActivationId, BindingId, BootId};
    use crate::execution::wire::{Activate, CapacityNow, CheckDef, Cursors, Finish, Inventory, Launch, Prepare, Principal, Refresh, Register, ReleaseLineage, RunChecks};
    use crate::execution::worker::{Capabilities, Limits, ProtocolRange, WorkspaceCaps};
    use crate::worker::link::ControlLink;

    let shared = hub();
    let (wid, cid, principal, act_id, live_att, ended_att, reserved_att) = {
        let mut core = shared.lock();
        let docket = open_docket(&mut core);
        let at = core.clock.wall();
        let cid = cs::control_id(core.store.conn()).unwrap();
        let wid = WorkerId(cs::new_id());
        cs::enroll_embedded(core.store.conn(), wid, "r7-emb", "k1", &at).unwrap();
        let mut all = full_features();
        all.insert("checks.v1".into());
        core.store.conn().execute("UPDATE exec_workers SET minor = 1, features = ?2 WHERE worker_id = ?1", params![wid.hex(), serde_json::to_string(&all).unwrap()]).unwrap();
        let principal = cs::worker_principal(wid);

        let head = GitOid::parse("1111111111111111111111111111111111111111").unwrap();
        let run1 = accept_git_run(&mut core, &docket, IsolationMode::Isolated, &head, None, None, Policy::default());
        let run2 = accept_git_run(&mut core, &docket, IsolationMode::Isolated, &head, None, None, Policy::default());
        let run3 = accept_git_run(&mut core, &docket, IsolationMode::Isolated, &head, None, None, Policy::default());
        let live_att = AttemptRef { run: run1, n: 1 };
        let ended_att = AttemptRef { run: run2, n: 1 };
        let reserved_att = AttemptRef { run: run3, n: 1 };
        let c = core.store.conn();
        let live_offer = OfferId(cs::new_id());
        let reserved_offer = OfferId(cs::new_id());
        cs::insert_attempt(
            c,
            &cs::NewAttempt {
                run_id: live_att.run,
                n: 1,
                worker_id: wid,
                kind: AttemptKind::Embedded,
                phase: AttemptPhase::Running,
                offer_id: Some(live_offer),
                workspace_key: Some("git:acme/api:isolated"),
                placement: None,
                at: &at,
            },
        )
        .unwrap();
        cs::insert_attempt(
            c,
            &cs::NewAttempt {
                run_id: ended_att.run,
                n: 1,
                worker_id: wid,
                kind: AttemptKind::Embedded,
                phase: AttemptPhase::Ended,
                offer_id: Some(OfferId(cs::new_id())),
                workspace_key: Some("git:acme/api:isolated"),
                placement: None,
                at: &at,
            },
        )
        .unwrap();
        cs::insert_attempt(
            c,
            &cs::NewAttempt {
                run_id: reserved_att.run,
                n: 1,
                worker_id: wid,
                kind: AttemptKind::Embedded,
                phase: AttemptPhase::Reserved,
                offer_id: Some(reserved_offer),
                workspace_key: Some("git:acme/api:isolated:r7-reserved"),
                placement: None,
                at: &at,
            },
        )
        .unwrap();
        c.execute(
            "INSERT INTO exec_lineages (lineage, repo, docket, worker_id, generation, state, revision, created_at, updated_at)
             VALUES ('build:r7-live', 'acme/api', ?1, ?2, 1, 'live', 1, ?3, ?3)",
            params![docket, wid.hex(), at],
        )
        .unwrap();

        // Queue:
        // 1. ReleaseLineage (always live, Control lane, lineages.v1)
        // 2. Activate with results (live attempt, Control lane, expected_revision = Some(7), results.v1)
        // 3. RunChecks for live lineage (Run lane, expected_revision = None, checks.v1)
        // 4. Refresh for ended attempt (dead, refresh.v1 -> must be dropped and cleared)
        // 5. Finish for live attempt (live, Control lane, expected_revision = Some(9), finish.v1)
        // 6. Prepare with checkpoint for Reserved attempt (live, Run lane, expected_revision = Some(4), checkpoints.v1)
        // 7. Prepare with checkpoint for Running attempt (no longer Reserved -> must be dropped and cleared)
        let cp_digest = Digest::of(b"r7-cp");
        let act_id = ActivationId(cs::new_id());
        cs::outbox_push(c, &principal, Lane::Control, None, None, Command::ReleaseLineage(ReleaseLineage { lineage: "build:r7-rel".into(), generation: 1 }), &at).unwrap();
        cs::outbox_push(
            c,
            &principal,
            Lane::Control,
            Some(live_att),
            Some(7),
            Command::Activate(Activate {
                attempt: live_att,
                activation: act_id,
                binding: BindingId(cs::new_id()),
                generation: 1,
                intent_revision: 7,
                ttl_ms: 60_000,
                launch: Launch { argv: vec!["true".into()], env: BTreeMap::new(), unset: vec![], cwd: "/tmp".into(), then_deliver: None, token: false, disable_codex_mcp: false },
                results: vec![ResultSpec {
                    name: "r".into(),
                    files: vec!["r.json".into()],
                    marker: Marker { file: "READY".into(), prefix: "READY".into() },
                    required: true,
                    bundle: false,
                }],
                docket: Some(docket),
                lineage_generation: None,
            }),
            &at,
        )
        .unwrap();
        cs::outbox_push(
            c,
            &principal,
            Lane::Run,
            None,
            None,
            Command::RunChecks(RunChecks {
                lineage: "build:r7-live".into(),
                generation: 1,
                head: head.clone(),
                checks: vec![CheckDef { name: "t".into(), run: "true".into(), timeout_s: 30, required: true, digest: Digest::of(b"t\ntrue\n30") }],
            }),
            &at,
        )
        .unwrap();
        cs::outbox_push(
            c,
            &principal,
            Lane::Control,
            Some(ended_att),
            Some(3),
            Command::Refresh(Refresh { attempt: ended_att, source: CodeSource::LocalClone { repo: "acme/api".into() }, head, git_ref: "refs/wh/round-head".into() }),
            &at,
        )
        .unwrap();
        cs::outbox_push(c, &principal, Lane::Control, Some(live_att), Some(9), Command::Finish(Finish { attempt: live_att, generation: 1 }), &at).unwrap();
        cs::outbox_push(
            c,
            &principal,
            Lane::Run,
            Some(reserved_att),
            Some(4),
            Command::Prepare(Prepare {
                offer: reserved_offer,
                attempt: reserved_att,
                lease_ms: 60_000,
                source: None,
                inputs: vec![],
                checkpoint: Some(cp_digest.clone()),
                lineage_generation: None,
                offer_context: None,
            }),
            &at,
        )
        .unwrap();
        cs::outbox_push(
            c,
            &principal,
            Lane::Run,
            Some(live_att),
            Some(5),
            Command::Prepare(Prepare {
                offer: live_offer,
                attempt: live_att,
                lease_ms: 60_000,
                source: None,
                inputs: vec![],
                checkpoint: Some(cp_digest),
                lineage_generation: None,
                offer_context: None,
            }),
            &at,
        )
        .unwrap();

        (wid, cid, principal, act_id, live_att, ended_att, reserved_att)
    };

    let emb = super::embedded::Embedded::for_test(shared.clone(), cid, wid);
    let make_reg = |minor_max: u16, feats: BTreeSet<String>| Register {
        v: 1,
        minor_min: 0,
        minor_max,
        control: cid,
        principal: Principal::Worker { worker: wid, enrollment: 1 },
        boot: BootId(cs::new_id()),
        capabilities: Some(Capabilities {
            protocol: ProtocolRange { major: 1, minor_min: 0, minor_max },
            features: feats,
            os: "macos".into(),
            arch: "aarch64".into(),
            runtimes: Vec::new(),
            agents: Vec::new(),
            tools: BTreeSet::new(),
            workspace: WorkspaceCaps { folder: true, modes: BTreeSet::new(), local_clone: true, bundles: true, repos: BTreeSet::new() },
            limits: Limits { slots: 2, disk_free_mb: 10_000, max_bundle_mb: 64 },
            ephemeral: false,
        }),
        pools: Vec::new(),
        inventory: Inventory {
            revision: 1,
            base: None,
            runtimes: Vec::new(),
            reservations: Vec::new(),
            launches: Vec::new(),
            capacity: CapacityNow { slots_free: 2, slots_total: 2, unmanaged_agents: 0, disk_free_mb: 10_000, draining: false },
            subagents: Vec::new(),
        },
        cursors: Cursors { commands_acked: 0, written: Vec::new() },
        config_report: None,
    };

    // 1. Downgrade to minor 0 -> all 7 minor-1 commands are superseded.
    emb.register(make_reg(0, BTreeSet::new())).await.unwrap();
    {
        let core = shared.lock();
        let sup = cs::outbox_superseded(core.store.conn(), &principal, cs::SUPERSEDED_FEATURE).unwrap();
        assert_eq!(sup.len(), 7, "all 7 minor-1 rows must be superseded on downgrade");
    }

    // 2. Register #1 restores `lineages.v1` and `results.v1`:
    //    - ReleaseLineage and Activate re-queue once with original lane + expected_revision.
    //    - Dead Refresh (ended_att) and non-Reserved Prepare (live_att) are dropped and cleared.
    //    - RunChecks (checks.v1), Finish (finish.v1), and Reserved Prepare (inputs.v1) remain marked.
    let step1: BTreeSet<String> = ["activation.exec_gate", "lineages.v1", "results.v1"].into_iter().map(String::from).collect();
    emb.register(make_reg(1, step1)).await.unwrap();
    {
        let core = shared.lock();
        let c = core.store.conn();
        let sup = cs::outbox_superseded(c, &principal, cs::SUPERSEDED_FEATURE).unwrap();
        assert_eq!(sup.len(), 3, "only still-unsupported RunChecks, Finish, and Reserved Prepare remain marked");
        let pending = cs::outbox_pending(c, &principal).unwrap();
        assert_eq!(pending.iter().filter(|wc| matches!(wc.body, Command::ReleaseLineage(_))).count(), 1);
        let acts: Vec<_> = pending.iter().filter(|wc| matches!(&wc.body, Command::Activate(a) if a.activation == act_id)).collect();
        assert_eq!(acts.len(), 1);
        assert_eq!(acts[0].lane, Lane::Control);
        assert_eq!(acts[0].expected_revision, Some(7));
        assert!(!pending.iter().any(|wc| matches!(&wc.body, Command::Refresh(r) if r.attempt == ended_att)));
        assert!(!pending.iter().any(|wc| matches!(&wc.body, Command::Prepare(p) if p.attempt == live_att)));
    }

    // 3. Register #2 grows features again (`checks.v1`, `finish.v1`, `inputs.v1`):
    //    - RunChecks (Lane::Run), Finish (Lane::Control, rev 9), and Reserved Prepare (Lane::Run, rev 4) re-queue once.
    //    - ReleaseLineage and Activate are NOT re-queued a second time!
    let mut all_with_checks = full_features();
    all_with_checks.insert("checks.v1".into());
    emb.register(make_reg(1, all_with_checks.clone())).await.unwrap();
    {
        let core = shared.lock();
        let c = core.store.conn();
        assert!(cs::outbox_superseded(c, &principal, cs::SUPERSEDED_FEATURE).unwrap().is_empty(), "superseded queue must drain completely");
        let pending = cs::outbox_pending(c, &principal).unwrap();
        assert_eq!(pending.iter().filter(|wc| matches!(wc.body, Command::ReleaseLineage(_))).count(), 1, "ReleaseLineage must not be re-queued twice");
        assert_eq!(pending.iter().filter(|wc| matches!(&wc.body, Command::Activate(a) if a.activation == act_id)).count(), 1, "Activate must not be re-queued twice");
        let checks: Vec<_> = pending.iter().filter(|wc| matches!(wc.body, Command::RunChecks(_))).collect();
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].lane, Lane::Run, "RunChecks must keep its original Run lane");
        let fins: Vec<_> = pending.iter().filter(|wc| matches!(&wc.body, Command::Finish(f) if f.attempt == live_att)).collect();
        assert_eq!(fins.len(), 1);
        assert_eq!(fins[0].lane, Lane::Control);
        assert_eq!(fins[0].expected_revision, Some(9));
        let preps: Vec<_> = pending.iter().filter(|wc| matches!(&wc.body, Command::Prepare(p) if p.attempt == reserved_att)).collect();
        assert_eq!(preps.len(), 1);
        assert_eq!(preps[0].lane, Lane::Run);
        assert_eq!(preps[0].expected_revision, Some(4));
        assert!(!pending.iter().any(|wc| matches!(&wc.body, Command::Prepare(p) if p.attempt == live_att)));
    }

    // 4. Register #3 with the same full features re-queues nothing.
    emb.register(make_reg(1, all_with_checks)).await.unwrap();
    {
        let core = shared.lock();
        let pending = cs::outbox_pending(core.store.conn(), &principal).unwrap();
        assert_eq!(pending.iter().filter(|wc| matches!(wc.body, Command::ReleaseLineage(_))).count(), 1);
        assert_eq!(pending.iter().filter(|wc| matches!(&wc.body, Command::Activate(a) if a.activation == act_id)).count(), 1);
        assert_eq!(pending.iter().filter(|wc| matches!(wc.body, Command::RunChecks(_))).count(), 1);
        assert_eq!(pending.iter().filter(|wc| matches!(&wc.body, Command::Finish(f) if f.attempt == live_att)).count(), 1);
        assert_eq!(pending.iter().filter(|wc| matches!(&wc.body, Command::Prepare(p) if p.attempt == reserved_att)).count(), 1);
    }
}
