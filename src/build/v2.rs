//! Fleet v2 Build controller path:
//!
//! - Every role (planner, builder, checker, pre-reviewers, address builder) is
//!   submitted as a dispatched run with `InputRef`s, `ResultSpec`s, and minor-1
//!   feature requirements (`inputs.v1`, `results.v1`, `finish.v1`, plus
//!   `checkpoints.v1`, `lineages.v1`, `checks.v1` on the writable lineage).
//! - The checker and pre-reviewers run from the builder's verified `ReturnBundle`
//!   (`CodeSource::Bundle` in policy) in isolated / blind workspaces, never in
//!   the builder's worktree.
//! - Checks go through `control::checks` (`control::checks::request` -> direct witnessed run
//!   on an embedded lineage, or `RunChecks` on a remote worker followed by
//!   `checks::spawn_repeat` on the control plane; only witnessed repeats open gates).
//! - Completed roles end cleanly via `dispatch::finish`, live base updates use
//!   `dispatch::refresh`, and finished/discarded Builds release their lineage
//!   via `control::lineages::end`.

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Digest as _;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::address::{self, Open};
use super::agents as wall;
use super::config::{Config, Role};
use super::decide::Reply;
use super::effects as befx;
use super::steps::{self, att, short};
use super::{Attention, Task, plan, prereview};
use crate::control::accept::{self, Placing, Submission};
use crate::control::bindings::{self, DeliveryRequest};
use crate::control::checks::{self as cchecks, Requested};
use crate::control::dispatch::{self, Cancel, ControllerKind, Origin, Pane, Submitter};
use crate::control::lineages;
use crate::control::normalize::{self, Ctx};
use crate::control::results::{self, ResultRow};
use crate::control::store as cs;
use crate::execution::binding::BindingState;
use crate::execution::codes::ReasonCode;
use crate::execution::ids::{AttemptRef, DeliveryId, Digest, GitOid, Id128, RequestId, RunId};
use crate::execution::input::DeliveryKind;
use crate::execution::spec::{IsolationMode, Marker, Priority, PromptSpec, RawAgent, RawRunSpec, RawTarget, ResultSpec, RoleKind, RoleSpec, WorkspaceSpec};
use crate::execution::state::{AttemptPhase, RunStatus};
use crate::execution::views::LineageState;
use crate::execution::wire::{InputRef, Place};
use crate::execution::workspace::{CodeSource, ReturnBundle};
use crate::hub::{Core, Shared, Who};
use crate::review::github;
use crate::review::rounds::{fetch, git};
use crate::scheduler;

/// Minor-1 features required by Build's writable-lineage roles.
pub const WRITABLE_FEATURES: &[&str] = &["inputs.v1", "results.v1", "finish.v1", "checkpoints.v1", "lineages.v1", "checks.v1"];

/// Minor-1 features required by Build's isolated checker and blind pre-reviewers.
pub const ISOLATED_FEATURES: &[&str] = &["inputs.v1", "results.v1", "finish.v1"];

/// Pending next builder run waiting for the prior writable-lineage writer to end.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PendingBuilder {
    pub kind: String,
    #[serde(default)]
    pub note: String,
}

/// Verified bundle summary read off the hub lock against the control plane's clone.
#[derive(Clone, Debug)]
pub struct BundleCheck {
    pub head: GitOid,
    pub commit_count: i64,
    pub tmp_files: Vec<String>,
    pub commits_log: String,
    pub missing_sha: Option<String>,
}

fn extra_run_id(t: &Task, key: &str) -> Option<RunId> {
    t.extra.get(key).and_then(Value::as_str).and_then(|s| RunId::parse(s).ok())
}

fn set_extra_run_id(t: &mut Task, key: &str, id: RunId) {
    t.extra.insert(key.into(), json!(id.hex()));
}

fn extra_u32(t: &Task, key: &str) -> u32 {
    t.extra.get(key).and_then(Value::as_u64).unwrap_or(0) as u32
}

fn set_extra_u32(t: &mut Task, key: &str, val: u32) {
    t.extra.insert(key.into(), json!(val));
}

fn pending_builder(t: &Task) -> Option<PendingBuilder> {
    t.extra.get("v2_pending_builder").and_then(|v| serde_json::from_value(v.clone()).ok())
}

fn set_pending_builder(t: &mut Task, pb: Option<PendingBuilder>) {
    match pb {
        Some(v) => {
            t.extra.insert("v2_pending_builder".into(), serde_json::to_value(v).unwrap_or(Value::Null));
        }
        None => {
            t.extra.remove("v2_pending_builder");
        }
    }
}

pub fn built_bundle(t: &Task) -> Option<ReturnBundle> {
    t.extra.get("v2_built_bundle").and_then(|v| serde_json::from_value(v.clone()).ok())
}

fn set_built_bundle(t: &mut Task, rb: &ReturnBundle) {
    t.extra.insert("v2_built_bundle".into(), serde_json::to_value(rb).unwrap_or(Value::Null));
}

/// Read raw bytes of a blob by `Digest` from the hub store.
pub fn read_blob_text(shared: &Shared, d: &Digest) -> Result<String> {
    let bytes = shared.lock().store.blob(d.hex())?.ok_or_else(|| anyhow!("blob {d} is missing"))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Stage input files as blobs in `blobs` and return their `InputRef`s.
fn stage_inputs(core: &mut Core, files: &[(&str, &str, Vec<u8>)]) -> Result<Vec<InputRef>> {
    let at = core.clock.wall();
    let mut out = Vec::with_capacity(files.len());
    core.store.write(|tx| {
        for (purpose, name, bytes) in files {
            let digest = Digest::of(bytes);
            tx.put_blob(digest.hex(), bytes, &at)?;
            out.push(InputRef { purpose: (*purpose).to_string(), name: (*name).to_string(), digest, bytes: bytes.len() as u64 });
        }
        Ok(())
    })?;
    Ok(out)
}

fn deterministic_delivery_id(run: RunId, n: u32, tag: &str) -> DeliveryId {
    let mut h = sha2::Sha256::new();
    h.update(b"wh-build-delivery/v1\n");
    h.update(run.hex().as_bytes());
    h.update(b"\n");
    h.update(n.to_string().as_bytes());
    h.update(b"\n");
    h.update(tag.as_bytes());
    let dig = h.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&dig[..16]);
    DeliveryId(Id128::from_bytes(bytes))
}

/// Submit a dispatched v2 Build role run through the control-plane accept &
/// dispatcher pipeline.
#[allow(clippy::too_many_arguments)]
pub fn submit_role(
    shared: &Shared,
    cfg: &Config,
    t: &mut Task,
    role_name: &str,
    role_spec: RoleSpec,
    workspace: WorkspaceSpec,
    agent_role: &Role,
    effort: Option<String>,
    prompt: &str,
    inputs: &[(&str, &str, Vec<u8>)],
    results: Vec<ResultSpec>,
    features: &[&str],
    source_override: Option<CodeSource>,
    supersede: Option<RunId>,
) -> Result<RunId> {
    let repo_cfg = cfg.repos.get(&t.repo).ok_or_else(|| anyhow!("{} isn't one of Build's repos", t.repo))?;
    let by = Submitter::Controller(ControllerKind::Build);
    let request_id = RequestId(cs::new_id());

    let (spec, input_refs) = {
        let mut core = shared.lock();
        let placement = repo_cfg.raw_placement_for(core.store.conn(), role_spec.kind)?;
        let input_refs = stage_inputs(&mut core, inputs)?;
        let raw = RawRunSpec {
            v: crate::execution::spec::SPEC_VERSION,
            target: RawTarget::Docket { docket: t.docket.clone() },
            role: role_spec,
            agent: RawAgent { app: agent_role.agent.clone(), model: None, effort: effort.clone() },
            prompt: Some(PromptSpec { text: prompt.to_string(), images: Vec::new() }),
            workspace: workspace.into(),
            placement: Some(placement),
            resources: None,
            priority: Some(Priority::Normal),
            title: None,
        };
        let worker = core.runs.embedded();
        let rules = normalize::rules_for(core.store.conn(), &by.principal(), request_id);
        let spec = normalize::spec_under(raw, &Ctx::here(worker), rules).map_err(|e| anyhow!("invalid run spec for {role_name}: {}", e.message))?;
        (spec, input_refs)
    };

    let now_ms = shared.lock().clock.mono_ms();
    normalize::refresh_checkouts(now_ms);
    crate::control::admission::admit(shared, &by.principal(), request_id, &spec).map_err(|e| anyhow!("run admission refused for {role_name}: {}", e.message))?;

    let title = format!("wheelhouse build {} {role_name}", t.docket);
    let launch = wall::dispatched_launch(cfg, &agent_role.agent, &agent_role.extra_args, effort.as_deref(), &title);

    let mut rest = serde_json::Map::new();
    rest.insert("place".into(), serde_json::to_value(Place::Tab).unwrap_or(Value::Null));
    rest.insert("deliver_after_ready".into(), Value::Bool(true));
    rest.insert("inputs".into(), serde_json::to_value(&input_refs)?);
    rest.insert("results".into(), serde_json::to_value(&results)?);
    let feat_set: BTreeSet<String> = features.iter().map(|s| (*s).to_string()).collect();
    rest.insert("features".into(), serde_json::to_value(&feat_set)?);
    if let Some(src) = source_override {
        rest.insert("source".into(), serde_json::to_value(&src)?);
    }

    let policy = cs::Policy { session_label: super::session_name(), label: Some(t.label(role_name)), shown: Some(t.repo.clone()), launch: Some(launch), rest };

    let acc = {
        let mut core = shared.lock();
        let snap = dispatch::snapshot(core.store.conn())?;
        if let Err(r) = scheduler::check(&snap, &spec) {
            bail!("scheduler check refused {role_name}: {r:?}");
        }
        let here = core.runs.embedded().or_else(|| cs::embedded_worker(core.store.conn()).ok().flatten());
        let placing = Placing { project: Some(normalize::project(&spec, &normalize::checkouts())), origin_worker: here };
        let sub = Submission { principal: by.principal(), request_id, spec, supersede, origin: Origin::Build.word().into(), policy };
        let acc = accept::submit_with(&mut core, &sub, &placing).map_err(|e| anyhow!("accepting {role_name} run: {}", e.message))?;
        dispatch::requeued(&mut core, acc.run);
        acc
    };

    // Remember the prompt so `deliver_if_running` delivers it once the binding is live.
    let prompts = t.extra.entry("v2_prompts").or_insert_with(|| json!({}));
    if let Some(obj) = prompts.as_object_mut() {
        obj.insert(acc.run.hex(), json!(prompt));
    }
    Ok(acc.run)
}

/// Deliver a run's initial prompt once its current attempt has a live binding,
/// at most once per `(run_id, attempt_n)`.
fn deliver_if_running(shared: &Shared, t: &mut Task, run_id: RunId) {
    let Some(prompt) = t.extra.get("v2_prompts").and_then(|m| m.get(run_id.hex())).and_then(Value::as_str).map(str::to_string) else {
        return;
    };
    let live = {
        let core = shared.lock();
        let c = core.store.conn();
        let Ok(Some(r)) = cs::run(c, run_id) else { return };
        let Some(n) = r.current_n else { return };
        let me = AttemptRef { run: run_id, n };
        let Ok(Some(a)) = cs::attempt(c, me) else { return };
        if !matches!(a.phase, AttemptPhase::Running | AttemptPhase::Waiting | AttemptPhase::Suspended | AttemptPhase::Waking) {
            return;
        }
        let Ok(Some(b)) = cs::binding_of(c, me) else { return };
        if b.state != BindingState::Live {
            return;
        }
        (n, b.binding_id, b.generation)
    };
    let (n, binding_id, generation) = live;
    let key = format!("{}.{n}", run_id.hex());
    let already = t.extra.get("v2_delivered").and_then(Value::as_array).is_some_and(|arr| arr.iter().any(|x| x.as_str() == Some(key.as_str())));
    if already {
        return;
    }
    let delivery_id = deterministic_delivery_id(run_id, n, "initial");
    let req = DeliveryRequest { delivery_id, generation, kind: DeliveryKind::InitialPrompt, text: prompt, wait_ms: 90_000, steer: false };
    match bindings::deliver(shared, binding_id, &req) {
        Ok(_) => {
            let arr = t.extra.entry("v2_delivered").or_insert_with(|| json!([]));
            if let Some(a) = arr.as_array_mut() {
                a.push(json!(key));
            }
        }
        Err(e) => {
            say!("build: {}: delivering initial prompt to {}: {}", t.docket, run_id.short(), e.message);
        }
    }
}

/// Deliver a follow-up instruction to a live run's current binding; returns
/// `Ok(true)` if queued, `Ok(false)` if the run has no live binding.
fn deliver_followup(shared: &Shared, run_id: RunId, tag: &str, text: &str) -> Result<bool> {
    let live = {
        let core = shared.lock();
        let c = core.store.conn();
        let Some(r) = cs::run(c, run_id)? else { return Ok(false) };
        let Some(n) = r.current_n else { return Ok(false) };
        let me = AttemptRef { run: run_id, n };
        let Some(a) = cs::attempt(c, me)? else { return Ok(false) };
        if !matches!(a.phase, AttemptPhase::Running | AttemptPhase::Waiting | AttemptPhase::Suspended | AttemptPhase::Waking) {
            return Ok(false);
        }
        let Some(b) = cs::binding_of(c, me)? else { return Ok(false) };
        if b.state != BindingState::Live {
            return Ok(false);
        }
        (n, b.binding_id, b.generation)
    };
    let (n, binding_id, generation) = live;
    let delivery_id = deterministic_delivery_id(run_id, n, tag);
    let req = DeliveryRequest { delivery_id, generation, kind: DeliveryKind::Instruction, text: text.to_string(), wait_ms: 30_000, steer: false };
    match bindings::deliver(shared, binding_id, &req) {
        Ok(_) => Ok(true),
        Err(e) => {
            say!("build: follow-up delivery to {} failed: {}", run_id.short(), e.message);
            Ok(false)
        }
    }
}

/// Sync `t.worktree` to the embedded lineage directory when the lineage lives
/// on the embedded worker (so `wh check` and `diffs` keep working on local
/// embedded Builds), and clear it when homed remotely.
fn sync_embedded_worktree(shared: &Shared, t: &mut Task) {
    let dir: Option<String> = {
        let core = shared.lock();
        let c = core.store.conn();
        let embedded = core.runs.embedded().or_else(|| cs::embedded_worker(c).ok().flatten());
        match (lineages::get(c, &t.lineage()).ok().flatten(), embedded, core.runs.worker.as_ref()) {
            (Some(lin), Some(ew), Some(w)) if lin.worker_id == Some(ew) && lin.state == LineageState::Live => {
                let p = w.lineage_dir(&lin.lineage, lin.generation);
                p.join(".git").exists().then(|| p.display().to_string())
            }
            _ => None,
        }
    };
    if let Some(d) = dir {
        t.worktree = Some(d);
    } else if t.worktree.as_deref().is_some_and(|w| !Path::new(w).join(".git").exists()) {
        t.worktree = None;
    }
}

/// Finish a run whose required results are admitted via `dispatch::finish`.
pub fn finish_run(shared: &Shared, run_id: RunId) {
    if let Err(e) = dispatch::finish(shared, &Submitter::Controller(ControllerKind::Build), run_id)
        && !matches!(e.code, crate::execution::codes::ErrorCode::AlreadyEnded | crate::execution::codes::ErrorCode::InvalidState)
    {
        say!("build: finish {}: {}", run_id.short(), e.message);
    }
}

/// Cancel a run via `dispatch::cancel` (closing its pane).
pub fn cancel_run(shared: &Shared, run_id: RunId, reason: ReasonCode) {
    let why = serde_json::to_value(reason).ok().and_then(|v| v.as_str().map(str::to_string));
    if let Err(e) = dispatch::cancel(shared, &Submitter::Controller(ControllerKind::Build), run_id, Cancel::plain(Pane::Close, why))
        && !matches!(e.code, crate::execution::codes::ErrorCode::AlreadyEnded)
    {
        say!("build: cancel {}: {}", run_id.short(), e.message);
    }
}

/// Refresh a live attempt's workspace ref via `dispatch::refresh`.
pub async fn refresh_live_attempt(shared: &Shared, run_id: RunId, head: GitOid, git_ref: &str) -> Result<bool> {
    let attempt = {
        let core = shared.lock();
        let c = core.store.conn();
        let Some(r) = cs::run(c, run_id)? else { return Ok(false) };
        let Some(n) = r.current_n else { return Ok(false) };
        let me = AttemptRef { run: run_id, n };
        let Some(a) = cs::attempt(c, me)? else { return Ok(false) };
        if a.phase == AttemptPhase::Ended {
            return Ok(false);
        }
        me
    };
    dispatch::refresh(shared, attempt, head, git_ref).await?;
    Ok(true)
}

/// True if `run_id` has reached `RunStatus::Ended` (or no longer exists).
fn run_ended(shared: &Shared, run_id: RunId) -> bool {
    let core = shared.lock();
    cs::run(core.store.conn(), run_id).ok().flatten().is_none_or(|r| r.status == RunStatus::Ended)
}

/// True if `t.lineage()` has no active or held writer attempt.
fn lineage_free(shared: &Shared, t: &Task) -> bool {
    let core = shared.lock();
    !lineages::is_busy(core.store.conn(), &t.repo, &t.lineage()).unwrap_or(false)
}

/// Return an attention item if the Build's writable lineage is currently `parked`.
fn parked_attention(shared: &Shared, t: &Task) -> Option<Attention> {
    let core = shared.lock();
    let row = lineages::get(core.store.conn(), &t.lineage()).ok().flatten()?;
    if row.state == LineageState::Parked {
        let why = row.reason.map(|r| cs::word(&r)).unwrap_or_else(|| "parked".into());
        return att("lineage-parked", format!("{}'s workspace lineage is parked ({why}): move it with accept_loss or restore from branch", t.docket));
    }
    None
}

/// Fetch a verified `ReturnBundle` into the control plane's clone off the hub
/// lock and inspect commit count, `.tmp/` files, commit log, and reply SHAs.
pub async fn verify_and_inspect_bundle(shared: &Shared, cfg: &Config, t: &Task, rb: &ReturnBundle, from_sha: &str, reply_shas: &[String]) -> Result<BundleCheck> {
    let configured = cfg.repos.get(&t.repo).ok_or_else(|| anyhow!("{} isn't one of Build's repos", t.repo))?.checkout.clone();
    let checkout = crate::control::bundles::resolve_or_ensure_repo_dir(&t.repo, Some(&configured), &crate::paths::state_dir()).await?;
    let bytes = shared.lock().store.blob(rb.digest.hex())?.ok_or_else(|| anyhow!("return bundle blob {} is missing", rb.digest))?;
    if Digest::of(&bytes) != rb.digest {
        bail!("return bundle digest mismatch for {}", rb.digest);
    }
    let (src_ref, head) = rb.refs.iter().next().map(|(r, h)| (r.clone(), h.clone())).ok_or_else(|| anyhow!("return bundle has no refs"))?;
    let docket = t.docket.clone();
    let from = from_sha.to_string();
    let check_shas = reply_shas.to_vec();

    tokio::task::spawn_blocking(move || -> Result<BundleCheck> {
        let lock = crate::control::bundles::clone_lock(&checkout);
        let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
        let tmp_dir = std::env::temp_dir().join(format!("wh-build-verify-{}", cs::new_id().hex()));
        std::fs::create_dir_all(&tmp_dir)?;
        let bundle_path = tmp_dir.join("return.bundle");
        std::fs::write(&bundle_path, &bytes)?;

        let settings = crate::control::bundles::current_settings();
        let target_ref = format!("refs/wh/build/{docket}");
        let fetch_res = (|| -> Result<BundleCheck> {
            let bstr = bundle_path.to_string_lossy().into_owned();
            crate::control::bundles::run_git(&settings.git, &settings.env, &checkout, &["bundle", "verify", &bstr]).context("verifying builder return bundle")?;
            let refspec = format!("+{src_ref}:{target_ref}");
            crate::control::bundles::run_git(&settings.git, &settings.env, &checkout, &["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", &bstr, &refspec])
                .context("fetching builder return bundle")?;
            let got = crate::control::bundles::run_git(&settings.git, &settings.env, &checkout, &["rev-parse", "--verify", &target_ref])?;
            if got.trim() != head.as_str() {
                bail!("bundle tip {} does not match declared head {head}", got.trim());
            }
            let range = format!("{from}..{head}");
            let count_s = crate::control::bundles::run_git(&settings.git, &settings.env, &checkout, &["rev-list", "--count", &range]).unwrap_or_default();
            let commit_count = count_s.trim().parse::<i64>().unwrap_or(0);
            let diff_names = crate::control::bundles::run_git(&settings.git, &settings.env, &checkout, &["diff", "--name-only", &range]).unwrap_or_default();
            let tmp_files: Vec<String> = diff_names.lines().filter(|l| l.starts_with(".tmp/")).map(str::to_string).collect();
            let commits_log = crate::control::bundles::run_git(&settings.git, &settings.env, &checkout, &["log", "--oneline", &range]).unwrap_or_default();
            let mut missing_sha = None;
            for s in &check_shas {
                if crate::control::bundles::run_git(&settings.git, &settings.env, &checkout, &["merge-base", "--is-ancestor", s, head.as_str()]).is_err() {
                    missing_sha = Some(s.clone());
                    break;
                }
            }
            Ok(BundleCheck { head, commit_count, tmp_files, commits_log, missing_sha })
        })();
        let _ = std::fs::remove_dir_all(&tmp_dir);
        fetch_res
    })
    .await?
}

/// Remove the temporary control-plane ref `refs/wh/build/<docket>` when a Build ends.
pub async fn cleanup_control_ref(shared: &Shared, t: &Task) {
    let Ok(cfg) = super::config(shared) else { return };
    let Some(checkout) = crate::control::bundles::resolve_repo_dir(&t.repo, cfg.repos.get(&t.repo).map(|r| r.checkout.as_path()), &crate::paths::state_dir()) else { return };
    let docket = t.docket.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let lock = crate::control::bundles::clone_lock(&checkout);
        let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
        let settings = crate::control::bundles::current_settings();
        let _ = crate::control::bundles::run_git(&settings.git, &settings.env, &checkout, &["update-ref", "-d", &format!("refs/wh/build/{docket}")]);
    })
    .await;
}

/// Build the context input files (`intent.md`, `issue.md`, `issue.json`, `repo-notes.md`)
/// off the hub lock for v2 roles.
async fn collect_context_inputs(shared: &Shared, cfg: &Config, t: &Task) -> Result<Vec<(&'static str, &'static str, Vec<u8>)>> {
    let repo = cfg.repos.get(&t.repo).ok_or_else(|| anyhow!("{} isn't one of Build's repos", t.repo))?.clone();
    let (intent, linear_issue) = {
        let core = shared.lock();
        let st = core.store.state(&t.docket)?;
        let intent = st
            .as_ref()
            .and_then(|s| s.intent.as_ref())
            .map(|i| crate::images::intent_for_remote(&core, &t.docket, &i.body, &crate::brief::intent_pins(&core, &t.docket, i.seq)))
            .unwrap_or_default();
        let issue = st
            .as_ref()
            .and_then(|s| s.linear.as_ref())
            .map(|l| format!("# {}: {}\n\n{}\n\n{}", l.key, l.title.clone().unwrap_or_default(), l.url.clone().unwrap_or_default(), l.description.clone().unwrap_or_default()));
        (intent, issue)
    };
    let mut files: Vec<(&'static str, &'static str, Vec<u8>)> = vec![("context", "intent.md", format!("# {}: {}\n\n{intent}\n", t.key, t.title).into_bytes())];
    if let Some(i) = linear_issue {
        files.push(("snapshot", "issue.md", i.into_bytes()));
    } else if t.source == "github" {
        let n = t.key.rsplit('#').next().unwrap_or("");
        let repo_of = t.key.rsplit_once('#').map(|x| x.0).unwrap_or(&t.repo);
        if let Ok(v) = github::gh(&["issue", "view", n, "--repo", repo_of, "--json", "number,title,body,url,labels,comments,author"], None).await
            && let Ok(j) = serde_json::from_str::<Value>(&v)
        {
            let mut md = format!("# {}: {}\n\n{}\n\n{}\n", t.key, j["title"].as_str().unwrap_or(""), j["url"].as_str().unwrap_or(""), j["body"].as_str().unwrap_or(""));
            for c in j["comments"].as_array().into_iter().flatten() {
                md.push_str(&format!(
                    "\n### {}, {}\n\n{}\n",
                    c["author"]["login"].as_str().unwrap_or("?"),
                    c["createdAt"].as_str().unwrap_or(""),
                    c["body"].as_str().unwrap_or("")
                ));
            }
            files.push(("snapshot", "issue.md", md.into_bytes()));
            files.push(("snapshot", "issue.json", v.into_bytes()));
        }
    }
    if !repo.notes.trim().is_empty() {
        files.push(("context", "repo-notes.md", repo.notes.into_bytes()));
    }
    Ok(files)
}

fn role_effort(cfg: &Config, t: &Task, role_kind: &str, reviewer: Option<&Role>) -> Result<Option<String>> {
    let view = json!({ "key": t.key, "title": t.title, "repo": t.repo, "source": t.source });
    if let Some(r) = reviewer
        && let Some(e) = r.effort.as_str()
        && crate::review::config::LEVELS.contains(&e)
    {
        return Ok(Some(e.to_string()));
    }
    cfg.effort(role_kind, &view)
}

fn render_briefs(cfg: &Config, t: &Task, login: &str, names: &[&'static str], extra_briefs: &mut Vec<(String, Vec<u8>)>) -> Vec<(&'static str, &'static str, Vec<u8>)> {
    let v = steps::vars_v2(cfg, t, login, extra_briefs);
    names.iter().map(|n| ("brief", *n, crate::review::briefs::render(&steps::brief(n), &v).into_bytes())).collect()
}

// ---- Start (v2) ----

/// Start a queued v2 Build: fetch `origin/<base>`, check the branch isn't
/// already on GitHub, and submit the plan builder run on `build:<docket>`.
pub async fn start(shared: &Shared, cfg: &Config, t: &mut Task) -> Result<()> {
    steps::refuse_if_not_intake(shared)?;
    let repo = cfg.repos.get(&t.repo).ok_or_else(|| anyhow!("{} isn't one of Build's repos", t.repo))?.clone();
    let checkout = crate::control::bundles::resolve_or_ensure_repo_dir(&t.repo, Some(&repo.checkout), &crate::paths::state_dir()).await?;
    let base = t.base.clone().or(repo.base.clone()).unwrap_or_else(|| "main".into());
    fetch(&checkout, &t.repo, &[format!("+refs/heads/{base}:refs/remotes/origin/{base}")]).await?;
    let branch = t.branch.clone().unwrap_or_else(|| {
        let k = if t.source == "github" { t.key.rsplit('#').next().unwrap_or(&t.key).to_string() } else { t.key.to_lowercase() };
        format!("{}{}-{}", cfg.branch_prefix, k, steps::slug(&t.title, 40)).trim_end_matches('-').to_string()
    });
    let base_url = match std::env::var("WH_GIT_BASE") {
        Ok(b) if !b.trim().is_empty() => b,
        _ => format!("https://{}", crate::control::publisher::push::git_host().map_err(anyhow::Error::msg)?),
    };
    let url = format!("{base_url}/{}.git", t.repo);
    let remote = git(
        &checkout,
        &["-c", "credential.helper=", "-c", &format!("credential.helper=!'{}' auth git-credential", github::gh_bin().display()), "ls-remote", "--heads", &url, &branch],
    )
    .await
    .unwrap_or_default();
    if !remote.trim().is_empty() && t.pushed_head.is_none() {
        bail!("the branch {branch} is already on GitHub; Build won't build over someone's branch. Delete it, or pick another branch");
    }
    let base_head = git(&checkout, &["rev-parse", &format!("origin/{base}")]).await?.trim().to_string();
    let base_oid = GitOid::parse(&base_head).map_err(|e| anyhow!("invalid base head {base_head:?}: {e}"))?;

    let taken: Vec<i64> = super::all(&shared.lock())?.iter().filter(|x| !x.finished() && x.docket != t.docket).filter_map(|x| x.port).collect();
    t.port = (4310..4400).find(|p| !taken.contains(p));
    t.base = Some(base);
    t.branch = Some(branch);
    t.base_head = Some(base_head);

    let login = super::github_login(shared).await;
    let run_id = submit_plan_builder(shared, cfg, t, &login, &base_oid, None).await?;
    {
        let mut core = shared.lock();
        // Read role::intake under the hub lock in the same critical section as
        // persisting the active v2 Build round so a control change cannot slip in.
        if let Err(e) = steps::refuse_if_not_intake_locked(&core) {
            drop(core);
            cancel_run(shared, run_id, ReasonCode::CanceledByOwner);
            return Err(e);
        }
        set_extra_run_id(t, "v2_builder_run", run_id);
        t.builder.agent = cfg.builder.agent.clone();
        t.state = "active".into();
        t.phase = Some("planning".into());
        t.start_error = None;
        t.start_failed_epoch = None;
        super::save(&mut core, t)?;
        super::event(
            &mut core,
            &t.docket,
            "started",
            format!("The builder is planning {} on {}, from {}.", t.key, t.branch.clone().unwrap_or_default(), t.base.clone().unwrap_or_default()),
            json!({ "branch": t.branch, "base": t.base, "engine": "v2", "run": run_id.hex() }),
        )?;
    }
    Ok(())
}

async fn submit_plan_builder(shared: &Shared, cfg: &Config, t: &mut Task, login: &str, base_oid: &GitOid, note: Option<&str>) -> Result<RunId> {
    let mut extra_briefs: Vec<(String, Vec<u8>)> = Vec::new();
    let mut inputs: Vec<(&str, &str, Vec<u8>)> = collect_context_inputs(shared, cfg, t).await?;
    inputs.extend(render_briefs(cfg, t, login, &["ground-rules.md", "plan.md", "build.md", "check.md"], &mut extra_briefs));
    for (name, bytes) in &extra_briefs {
        inputs.push(("brief", name.as_str(), bytes.clone()));
    }
    if let Some(n) = note.filter(|s| !s.trim().is_empty()) {
        inputs.push(("context", "feedback.md", n.as_bytes().to_vec()));
    }
    let prompt = match note.filter(|s| !s.trim().is_empty()) {
        Some(n) => format!(
            "Read .tmp/inputs/brief/ground-rules.md, then .tmp/inputs/brief/plan.md, and revise the plan. Feedback: {n}. Write .tmp/plan.md, then write PLAN_READY to .tmp/status.txt."
        ),
        None => "Read .tmp/inputs/brief/ground-rules.md, then .tmp/inputs/brief/plan.md, and do the task. Context is in .tmp/inputs/context/ and .tmp/inputs/snapshot/.".into(),
    };
    let results = vec![
        ResultSpec {
            name: "plan".into(),
            files: vec![".tmp/plan.md".into()],
            marker: Marker { file: ".tmp/status.txt".into(), prefix: "PLAN_READY".into() },
            required: true,
            bundle: false,
        },
        ResultSpec {
            name: "not_ready".into(),
            files: vec![".tmp/not-ready.md".into()],
            marker: Marker { file: ".tmp/status.txt".into(), prefix: "NOT_READY".into() },
            required: false,
            bundle: false,
        },
        ResultSpec { name: "blocked".into(), files: Vec::new(), marker: Marker { file: ".tmp/status.txt".into(), prefix: "BLOCKED".into() }, required: false, bundle: false },
    ];
    let effort = role_effort(cfg, t, "build", None)?;
    let ws = WorkspaceSpec::Git { repo: t.repo.clone(), base: Some(base_oid.clone()), head: base_oid.clone(), mode: IsolationMode::Writable, lineage: Some(t.lineage()) };
    let role = RoleSpec { kind: RoleKind::Builder, instance: Some(format!("build:{}/builder", t.docket)), label: Some("Build builder".into()), round: None };
    submit_role(shared, cfg, t, "builder", role, ws, &cfg.builder, effort, &prompt, &inputs, results, WRITABLE_FEATURES, None, None)
}

async fn submit_build_builder(shared: &Shared, cfg: &Config, t: &mut Task, note: &str) -> Result<RunId> {
    let base_head = t.base_head.clone().unwrap_or_default();
    let base_oid = GitOid::parse(&base_head).map_err(|e| anyhow!("invalid base head {base_head:?}: {e}"))?;
    let head_oid = t.built_head.as_deref().and_then(|s| GitOid::parse(s).ok()).unwrap_or_else(|| base_oid.clone());
    let login = super::github_login(shared).await;
    let mut extra_briefs: Vec<(String, Vec<u8>)> = Vec::new();
    let mut inputs: Vec<(&str, &str, Vec<u8>)> = collect_context_inputs(shared, cfg, t).await?;
    inputs.extend(render_briefs(cfg, t, &login, &["ground-rules.md", "build.md"], &mut extra_briefs));
    for (name, bytes) in &extra_briefs {
        inputs.push(("brief", name.as_str(), bytes.clone()));
    }
    if let Some(p) = &t.plan {
        inputs.push(("context", "plan.md", p.as_bytes().to_vec()));
    }
    if !note.trim().is_empty() {
        inputs.push(("context", "feedback.md", note.as_bytes().to_vec()));
    }
    let prompt = if note.trim().is_empty() {
        "The plan is approved (in .tmp/inputs/context/plan.md). Read .tmp/inputs/brief/ground-rules.md, then .tmp/inputs/brief/build.md, and build it. Write .tmp/pr.json and .tmp/report.md, commit on the branch, then write BUILT to .tmp/status.txt.".into()
    } else {
        format!("{note}\n\nRead .tmp/inputs/brief/build.md if needed. Commit the changes, update .tmp/pr.json if it changes, and write BUILT to .tmp/status.txt.")
    };
    let results = vec![
        ResultSpec {
            name: "built".into(),
            files: vec![".tmp/pr.json".into()],
            marker: Marker { file: ".tmp/status.txt".into(), prefix: "BUILT".into() },
            required: true,
            bundle: true,
        },
        ResultSpec {
            name: "report".into(),
            files: vec![".tmp/report.md".into()],
            marker: Marker { file: ".tmp/status.txt".into(), prefix: "BUILT".into() },
            required: false,
            bundle: false,
        },
        ResultSpec {
            name: "preview".into(),
            files: vec![".tmp/preview.json".into()],
            marker: Marker { file: ".tmp/status.txt".into(), prefix: "BUILT".into() },
            required: false,
            bundle: false,
        },
        ResultSpec { name: "blocked".into(), files: Vec::new(), marker: Marker { file: ".tmp/status.txt".into(), prefix: "BLOCKED".into() }, required: false, bundle: false },
    ];
    let effort = role_effort(cfg, t, "build", None)?;
    let ws = WorkspaceSpec::Git { repo: t.repo.clone(), base: Some(base_oid), head: head_oid, mode: IsolationMode::Writable, lineage: Some(t.lineage()) };
    let role = RoleSpec { kind: RoleKind::Builder, instance: Some(format!("build:{}/builder", t.docket)), label: Some("Build builder".into()), round: None };
    let run_id = submit_role(shared, cfg, t, "builder", role, ws, &cfg.builder, effort, &prompt, &inputs, results, WRITABLE_FEATURES, None, None)?;
    set_extra_run_id(t, "v2_builder_run", run_id);
    set_extra_u32(t, "v2_built_ver", 0);
    set_extra_u32(t, "v2_blocked_ver", 0);
    Ok(run_id)
}

/// Submit an isolated checker run from the builder's verified bundle.
pub async fn start_check(shared: &Shared, cfg: &Config, t: &mut Task, rb: &ReturnBundle, head: &GitOid) -> Result<RunId> {
    let base_head = t.base_head.clone().unwrap_or_default();
    let base_oid = GitOid::parse(&base_head).map_err(|e| anyhow!("invalid base head {base_head:?}: {e}"))?;
    let login = super::github_login(shared).await;
    t.check_n += 1;
    t.built_head = Some(head.as_str().to_string());
    let n = t.check_n;

    let mut extra_briefs: Vec<(String, Vec<u8>)> = Vec::new();
    let mut inputs: Vec<(&str, &str, Vec<u8>)> = collect_context_inputs(shared, cfg, t).await?;
    inputs.extend(render_briefs(cfg, t, &login, &["ground-rules.md", "check.md"], &mut extra_briefs));
    for (name, bytes) in &extra_briefs {
        inputs.push(("brief", name.as_str(), bytes.clone()));
    }
    if let Some(p) = &t.plan {
        inputs.push(("context", "plan.md", p.as_bytes().to_vec()));
    }
    if let Some(pr_text) = t.extra.get("v2_pr_json_text").and_then(Value::as_str) {
        inputs.push(("context", "pr.json", pr_text.as_bytes().to_vec()));
    }
    if let Some(rep_d) = t.extra.get("v2_report_digest").and_then(Value::as_str).and_then(|s| Digest::parse(s).ok())
        && let Ok(text) = read_blob_text(shared, &rep_d)
    {
        inputs.push(("context", "report.md", text.into_bytes()));
    }
    if let Some(round) = &t.round {
        if let Some(open) = round.get("open") {
            inputs.push(("snapshot", "open.json", serde_json::to_vec_pretty(open)?));
        }
        if let Some(rep_text) = t.extra.get("v2_replies_text").and_then(Value::as_str) {
            inputs.push(("draft", "replies.json", rep_text.as_bytes().to_vec()));
        }
    }

    let round_note = if t.round.is_some() { address::check_note(t) } else { String::new() };
    let prompt = format!(
        "Read .tmp/inputs/brief/ground-rules.md, then .tmp/inputs/brief/check.md, and do it. This is check {n}: write .tmp/check/check-{n}.json and .tmp/check/report-{n}.md, then write CHECKED to .tmp/checker-status.txt.{round_note}"
    );
    let results = vec![
        ResultSpec {
            name: "verdict".into(),
            files: vec![format!(".tmp/check/check-{n}.json")],
            marker: Marker { file: ".tmp/checker-status.txt".into(), prefix: "CHECKED".into() },
            required: true,
            bundle: false,
        },
        ResultSpec {
            name: "check_report".into(),
            files: vec![format!(".tmp/check/report-{n}.md")],
            marker: Marker { file: ".tmp/checker-status.txt".into(), prefix: "CHECKED".into() },
            required: false,
            bundle: false,
        },
        ResultSpec {
            name: "blocked".into(),
            files: Vec::new(),
            marker: Marker { file: ".tmp/checker-status.txt".into(), prefix: "BLOCKED".into() },
            required: false,
            bundle: false,
        },
    ];
    let effort = role_effort(cfg, t, "check", None)?;
    let ws = WorkspaceSpec::Git { repo: t.repo.clone(), base: Some(base_oid), head: head.clone(), mode: IsolationMode::Isolated, lineage: None };
    let role = RoleSpec { kind: RoleKind::Checker, instance: Some(format!("build:{}/checker", t.docket)), label: Some("Build checker".into()), round: None };
    let source = CodeSource::Bundle { digest: rb.digest.clone(), bytes: rb.bytes, refs: rb.refs.clone(), base: Some(rb.base.clone()) };
    let prev_checker = extra_run_id(t, "v2_checker_run").filter(|id| !run_ended(shared, *id));
    let run_id = submit_role(shared, cfg, t, "checker", role, ws, &cfg.checker, effort, &prompt, &inputs, results, ISOLATED_FEATURES, Some(source), prev_checker)?;
    set_extra_run_id(t, "v2_checker_run", run_id);
    set_extra_u32(t, "v2_verdict_ver", 0);
    t.checker.agent = cfg.checker.agent.clone();
    t.phase = Some("checking".into());
    let mut core = shared.lock();
    super::event(
        &mut core,
        &t.docket,
        "checking",
        format!("Check {n} of {} at {}.", t.branch.clone().unwrap_or_default(), short(head.as_str())),
        json!({ "n": n, "head": head.as_str(), "run": run_id.hex() }),
    )?;
    Ok(run_id)
}

// ---- Main v2 step ----

/// One step of an active v2 Build.
pub async fn step(shared: &Shared, cfg: &Config, t: &mut Task) -> Result<Option<Attention>> {
    sync_embedded_worktree(shared, t);

    // 0. Process any deferred push retry (reads live lease via stateless ls-remote outside any lock).
    //    Never short-circuit the rest of the step so owner answers and phase steps still run.
    let push_retry_att = match befx::process_pending_push_retry(shared, t).await {
        Ok(_) => befx::pending_push_retry_attention(t),
        Err(e) => att("effect-failed", format!("{e:#}")),
    };

    // 1. Reconcile any gate ask already settled via the Effects API, then handle owner answers.
    befx::reconcile_gate_asks_from_effects(shared, t)?;
    let answers: Vec<(String, Reply)> = {
        let core = shared.lock();
        t.asks
            .iter()
            .filter_map(|(what, a)| crate::messages::answer_to(&core, a.message).map(|m| (what.clone(), super::decide::read(&a.options, m.choice.as_deref(), &m.body))))
            .collect()
    };
    for (what, r) in answers {
        t.asks.remove(&what);
        if what == "push" {
            answer_push(shared, cfg, t, r).await?;
        } else {
            answer(shared, cfg, t, &what, r).await?;
        }
        if t.state != "active" {
            return Ok(None);
        }
    }

    let phase = t.phase().to_string();
    let phase_att = match phase.as_str() {
        "planning" => step_planning(shared, cfg, t).await?,
        "building" => step_building(shared, cfg, t).await?,
        "addressing" => step_addressing(shared, cfg, t).await?,
        "checking" => step_checking(shared, cfg, t).await?,
        "verifying" => step_verifying(shared, cfg, t).await?,
        "prereview" => step_prereview(shared, cfg, t).await?,
        "opening" => befx::step_opening(shared, cfg, t).await?,
        "pushing" => befx::step_pushing(shared, cfg, t).await?,
        _ => None,
    };
    Ok(phase_att.or(push_retry_att))
}

fn result_sig(r: &ResultRow) -> String {
    let mut parts: Vec<String> = r.files.iter().map(|f| format!("{}:{}", f.path, f.digest.as_str())).collect();
    parts.sort();
    let b = r.bundle.as_ref().map(|b| b.digest.as_str()).unwrap_or("");
    format!("{}|{}|{}", r.marker, parts.join(","), b)
}

async fn step_planning(shared: &Shared, cfg: &Config, t: &mut Task) -> Result<Option<Attention>> {
    if let Some(pb) = pending_builder(t) {
        if let Some(a) = parked_attention(shared, t) {
            return Ok(Some(a));
        }
        if !lineage_free(shared, t) {
            if let Some(old) = extra_run_id(t, "v2_builder_run")
                && !run_ended(shared, old)
            {
                finish_run(shared, old);
            }
            return Ok(None);
        }
        let base_oid = GitOid::parse(t.base_head.as_deref().unwrap_or("")).map_err(|e| anyhow!("base head: {e}"))?;
        let login = super::github_login(shared).await;
        let run_id = submit_plan_builder(shared, cfg, t, &login, &base_oid, Some(&pb.note)).await?;
        set_extra_run_id(t, "v2_builder_run", run_id);
        set_extra_u32(t, "v2_plan_ver", 0);
        set_extra_u32(t, "v2_not_ready_ver", 0);
        set_extra_u32(t, "v2_blocked_ver", 0);
        set_pending_builder(t, None);
        return Ok(None);
    }

    let Some(run_id) = extra_run_id(t, "v2_builder_run") else {
        return Ok(None);
    };
    if t.round.as_ref().and_then(|r| r["open"]["base_state"].as_str()).is_some()
        && extra_u32(t, "v2_refreshed_round") < t.rounds as u32
        && let Some(base_oid_s) = t.round.as_ref().and_then(|r| r["base_oid"].as_str())
        && let Ok(base_oid) = GitOid::parse(base_oid_s)
    {
        let base = t.base.clone().unwrap_or_else(|| "main".into());
        if refresh_live_attempt(shared, run_id, base_oid, &format!("refs/wh/base/{base}")).await.unwrap_or(false) {
            set_extra_u32(t, "v2_refreshed_round", t.rounds as u32);
        }
    }
    deliver_if_running(shared, t, run_id);

    let (plan_res, nr_res, blk_res, ended) = {
        let core = shared.lock();
        let c = core.store.conn();
        (
            results::latest_admitted(c, run_id, "plan")?,
            results::latest_admitted(c, run_id, "not_ready")?,
            results::latest_admitted(c, run_id, "blocked")?,
            cs::run(c, run_id)?.is_none_or(|r| r.status == RunStatus::Ended),
        )
    };

    if let Some(blk) = blk_res
        && blk.version > extra_u32(t, "v2_blocked_ver")
    {
        set_extra_u32(t, "v2_blocked_ver", blk.version);
        let why = blk.marker.strip_prefix("BLOCKED").unwrap_or("").trim_start_matches(':').trim().to_string();
        return Ok(att("blocked", format!("the builder stopped: {why}")));
    }

    if let Some(nr) = nr_res
        && nr.version > extra_u32(t, "v2_not_ready_ver")
    {
        set_extra_u32(t, "v2_not_ready_ver", nr.version);
        let why = nr.marker.strip_prefix("NOT_READY").unwrap_or("").trim_start_matches(':').trim().to_string();
        let more = nr.files.first().and_then(|f| read_blob_text(shared, &f.digest).ok()).unwrap_or_else(|| why.clone());
        let body = format!("{more}\n\nProceed has the builder plan on its stated assumptions (add anything it should know). Drop stops the Build.");
        steps::send_ask(shared, t, "not_ready", &format!("{} · not ready: {why}", t.key), &body, &["Proceed", "Drop"])?;
        t.phase = Some("not_ready".into());
        return Ok(None);
    }

    if let Some(pr) = plan_res
        && pr.version > extra_u32(t, "v2_plan_ver")
    {
        if pr.marker.trim() != "PLAN_READY" {
            return Ok(att("plan-marker", format!("Builder wrote {:?} to .tmp/status.txt; expected exact PLAN_READY.", pr.marker.trim())));
        }
        set_extra_u32(t, "v2_plan_ver", pr.version);
        let sig = result_sig(&pr);
        if t.extra.get("v2_stale_plan_sig").and_then(Value::as_str) == Some(sig.as_str()) {
            return Ok(None);
        }
        t.extra.insert("v2_last_plan_sig".into(), json!(sig));
        t.extra.remove("v2_stale_plan_sig");
        let md = pr.files.first().and_then(|f| read_blob_text(shared, &f.digest).ok()).unwrap_or_default();
        let p = plan::parse(&md);
        let problems = plan::problems(&p);
        if !problems.is_empty() {
            let text = format!(".tmp/plan.md isn't ready: {}. Fix it as .tmp/inputs/brief/plan.md says, then write PLAN_READY.", problems.join("; "));
            if !deliver_followup(shared, run_id, &format!("plan-fix-{}", pr.version), &text)? {
                t.extra.insert("v2_stale_plan_sig".into(), json!(sig));
                set_pending_builder(t, Some(PendingBuilder { kind: "plan_revise".into(), note: text }));
            }
            return Ok(None);
        }
        t.plan_version += 1;
        t.plan = Some(md.clone());
        {
            let mut core = shared.lock();
            core.append(&t.docket, "artifact", &Who::Hub, Some(md), json!({ "name": "plan", "version": t.plan_version }))?;
        }
        finish_run(shared, run_id);
        if cfg.gate("plan") == "auto" {
            approve_plan(shared, t, "", true).await?;
            return Ok(None);
        }
        let mut body = String::new();
        for (name, text) in &p.sections {
            if name.eq_ignore_ascii_case("Decisions") {
                continue;
            }
            body.push_str(&format!("{name}:\n{}\n\n", text.trim()));
        }
        body.push_str("Approve, Revise (say what to change), or Discard. Approving makes this the docket's intent.");
        let subject = format!(
            "{} · plan · {} acceptance item{}, 0 decisions open{}",
            t.key,
            p.acceptance().len(),
            if p.acceptance().len() == 1 { "" } else { "s" },
            if t.plan_version > 1 { format!(" · revision {}", t.plan_version) } else { String::new() }
        );
        steps::send_ask(shared, t, "plan", &subject, &body, &["Approve", "Revise", "Discard"])?;
        t.phase = Some("plan_gate".into());
        return Ok(None);
    }

    if ended {
        return Ok(att("pane-closed", "the builder ended without a plan"));
    }
    Ok(None)
}

async fn step_building(shared: &Shared, cfg: &Config, t: &mut Task) -> Result<Option<Attention>> {
    if let Some(pb) = pending_builder(t) {
        if let Some(a) = parked_attention(shared, t) {
            return Ok(Some(a));
        }
        if !lineage_free(shared, t) {
            if let Some(old) = extra_run_id(t, "v2_builder_run")
                && !run_ended(shared, old)
            {
                finish_run(shared, old);
            }
            return Ok(None);
        }
        submit_build_builder(shared, cfg, t, &pb.note).await?;
        set_pending_builder(t, None);
        return Ok(None);
    }

    let Some(run_id) = extra_run_id(t, "v2_builder_run") else {
        return Ok(None);
    };
    if t.round.as_ref().and_then(|r| r["open"]["base_state"].as_str()).is_some()
        && extra_u32(t, "v2_refreshed_round") < t.rounds as u32
        && let Some(base_oid_s) = t.round.as_ref().and_then(|r| r["base_oid"].as_str())
        && let Ok(base_oid) = GitOid::parse(base_oid_s)
    {
        let base = t.base.clone().unwrap_or_else(|| "main".into());
        if refresh_live_attempt(shared, run_id, base_oid, &format!("refs/wh/base/{base}")).await.unwrap_or(false) {
            set_extra_u32(t, "v2_refreshed_round", t.rounds as u32);
        }
    }
    deliver_if_running(shared, t, run_id);

    let (built_res, report_res, preview_res, blk_res, ended) = {
        let core = shared.lock();
        let c = core.store.conn();
        (
            results::latest_admitted(c, run_id, "built")?,
            results::latest_admitted(c, run_id, "report")?,
            results::latest_admitted(c, run_id, "preview")?,
            results::latest_admitted(c, run_id, "blocked")?,
            cs::run(c, run_id)?.is_none_or(|r| r.status == RunStatus::Ended),
        )
    };

    if let Some(blk) = blk_res
        && blk.version > extra_u32(t, "v2_blocked_ver")
    {
        set_extra_u32(t, "v2_blocked_ver", blk.version);
        let why = blk.marker.strip_prefix("BLOCKED").unwrap_or("").trim_start_matches(':').trim().to_string();
        return Ok(att("blocked", format!("the builder stopped: {why}")));
    }

    if let Some(br) = built_res
        && br.version > extra_u32(t, "v2_built_ver")
    {
        set_extra_u32(t, "v2_built_ver", br.version);
        let sig = result_sig(&br);
        if t.extra.get("v2_stale_built_sig").and_then(Value::as_str) == Some(sig.as_str()) {
            return Ok(None);
        }
        t.extra.insert("v2_last_built_sig".into(), json!(sig));
        t.extra.remove("v2_stale_built_sig");
        let Some(rb) = br.bundle.clone() else {
            return Ok(att("error", "the builder's result carried no return bundle"));
        };
        let pr_text = br.files.first().and_then(|f| read_blob_text(shared, &f.digest).ok()).unwrap_or_default();
        let prj: Value = serde_json::from_str(&pr_text).unwrap_or_default();
        let pr_ok = prj["title"].as_str().is_some_and(|x| !x.trim().is_empty()) && prj["body"].as_str().is_some_and(|x| !x.trim().is_empty());
        let base_head = t.base_head.clone().unwrap_or_default();
        let check = verify_and_inspect_bundle(shared, cfg, t, &rb, &base_head, &[]).await?;
        let problem = if check.commit_count == 0 {
            Some(format!(
                "there are no commits on {} past {}. Commit the work (Conventional Commits), then write BUILT.",
                t.branch.clone().unwrap_or_default(),
                t.base.clone().unwrap_or_default()
            ))
        } else if !check.tmp_files.is_empty() {
            Some(format!(
                "the commits include files under .tmp/, which is Wheelhouse's and never ships: {}. Take them out of the commits, then write BUILT.",
                check.tmp_files.join(", ")
            ))
        } else if !pr_ok {
            Some(".tmp/pr.json is missing or has no title and body. Write it as .tmp/inputs/brief/build.md says, then write BUILT.".to_string())
        } else {
            None
        };
        if let Some(p) = problem {
            if !deliver_followup(shared, run_id, &format!("built-fix-{}", br.version), &p)? {
                t.extra.insert("v2_stale_built_sig".into(), json!(sig));
                set_pending_builder(t, Some(PendingBuilder { kind: "build".into(), note: p }));
            }
            return Ok(None);
        }
        set_built_bundle(t, &rb);
        t.extra.insert("v2_pr_json_text".into(), json!(pr_text));
        t.extra.insert("v2_commits_log".into(), json!(check.commits_log));
        if let Some(rep) = report_res.and_then(|r| r.files.into_iter().next()) {
            t.extra.insert("v2_report_digest".into(), json!(rep.digest.as_str()));
        }
        if let Some(prev) = preview_res.and_then(|r| r.files.into_iter().next()) {
            t.extra.insert("v2_preview_digest".into(), json!(prev.digest.as_str()));
        } else {
            t.extra.remove("v2_preview_digest");
        }
        finish_run(shared, run_id);
        start_check(shared, cfg, t, &rb, &check.head).await?;
        return Ok(None);
    }

    if ended {
        return Ok(att("pane-closed", "the builder ended before writing BUILT"));
    }
    Ok(None)
}

async fn step_checking(shared: &Shared, cfg: &Config, t: &mut Task) -> Result<Option<Attention>> {
    let Some(run_id) = extra_run_id(t, "v2_checker_run") else {
        return Ok(None);
    };
    deliver_if_running(shared, t, run_id);

    let (verdict_res, report_res, blk_res, ended) = {
        let core = shared.lock();
        let c = core.store.conn();
        (
            results::latest_admitted(c, run_id, "verdict")?,
            results::latest_admitted(c, run_id, "check_report")?,
            results::latest_admitted(c, run_id, "blocked")?,
            cs::run(c, run_id)?.is_none_or(|r| r.status == RunStatus::Ended),
        )
    };

    if let Some(blk) = blk_res {
        let why = blk.marker.strip_prefix("BLOCKED").unwrap_or("").trim_start_matches(':').trim().to_string();
        return Ok(att("blocked", format!("the checker stopped: {why}")));
    }

    if let Some(vr) = verdict_res
        && vr.version > extra_u32(t, "v2_verdict_ver")
    {
        set_extra_u32(t, "v2_verdict_ver", vr.version);
        let raw_bytes = vr.files.first().and_then(|f| shared.lock().store.blob(f.digest.hex()).ok().flatten()).unwrap_or_default();
        let c: Value = serde_json::from_slice(&raw_bytes).context("reading checker verdict json")?;
        let n = t.check_n;
        let head = t.built_head.clone().unwrap_or_default();
        let verdict = c["verdict"].as_str().unwrap_or("pass").to_string();
        let findings = c["findings"].as_array().cloned().unwrap_or_default();
        t.checked_head = t.built_head.clone();
        t.last_check = Some(json!({ "n": n, "verdict": verdict, "summary": c["summary"], "findings": findings }));
        finish_run(shared, run_id);
        {
            let mut core = shared.lock();
            let who = Who::Agent { app: steps::app_of(&t.checker.agent).into(), block: run_id.hex(), session: Some(run_id.hex()) };
            core.append(
                &t.docket,
                "verdict",
                &who,
                c["summary"].as_str().map(str::to_string),
                json!({
                    "role": "checker", "n": n, "verdict": verdict, "findings": findings.len(), "head": head, "independent": true,
                    "run": run_id.hex(), "round": t.round.as_ref().map(|r| r["n"].clone()),
                }),
            )?;
            steps::keep(&mut core, t, format!("Check {n}"), format!("check-{n}.json"), raw_bytes, "Checks", json!({ "role": "check", "n": n, "head": head }));
            if let Some(rf) = report_res.and_then(|r| r.files.into_iter().next())
                && let Ok(Some(bytes)) = core.store.blob(rf.digest.hex())
            {
                steps::keep(&mut core, t, format!("Check {n}'s report"), format!("report-{n}.md"), bytes, "Checks", json!({ "role": "check-report", "n": n, "head": head }));
            }
        }
        if verdict == "fix" && !findings.is_empty() && t.fix_used < cfg.fix_loops {
            t.fix_used += 1;
            let text = if t.round.is_some() {
                format!(
                    "The checker found problems with round {}: {}. Fix each one and update the replies if they change. Commit, and write BUILT. This is fix round {} of {}.",
                    t.rounds,
                    serde_json::to_string_pretty(&findings).unwrap_or_default(),
                    t.fix_used,
                    cfg.fix_loops
                )
            } else {
                format!(
                    "The checker found problems: {}. Fix each one. Commit, update .tmp/pr.json if it changes, and write BUILT. This is fix round {} of {}.",
                    serde_json::to_string_pretty(&findings).unwrap_or_default(),
                    t.fix_used,
                    cfg.fix_loops
                )
            };
            let phase = if t.round.is_some() { "addressing" } else { "building" };
            if t.round.is_some() {
                if let Some(s) = t.extra.get("v2_last_replies_sig").cloned() {
                    t.extra.insert("v2_stale_replies_sig".into(), s);
                }
            } else if let Some(s) = t.extra.get("v2_last_built_sig").cloned() {
                t.extra.insert("v2_stale_built_sig".into(), s);
            }
            t.phase = Some(phase.into());
            set_pending_builder(t, Some(PendingBuilder { kind: phase.into(), note: text }));
            return Ok(None);
        }
        start_checks(shared, cfg, t).await?;
        return Ok(None);
    }

    if ended {
        return Ok(att("pane-closed", "the checker ended before writing a verdict"));
    }
    Ok(None)
}

// ---- Checks (reported and repeated, T15) ----

/// How long to wait for a remote worker's check report before raising an attention item.
pub(super) const REMOTE_CHECK_TIMEOUT_SECS: i64 = 600;

fn epoch_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Schedule checks through `control::checks::request` after the checker passes.
pub async fn start_checks(shared: &Shared, cfg: &Config, t: &mut Task) -> Result<()> {
    let head = t.checked_head.clone().unwrap_or_default();
    let sp = steps::specs(cfg, t);
    if sp.is_empty() || t.extra.get("verified_head").and_then(Value::as_str) == Some(head.as_str()) {
        return after_verified(shared, cfg, t).await;
    }
    let head_oid = GitOid::parse(&head).map_err(|e| anyhow!("invalid checked head {head:?}: {e}"))?;
    let lin = t.lineage();
    let req_res = {
        let mut core = shared.lock();
        let at = core.clock.wall();
        let res = core.store.write(|tx| cchecks::request(tx.conn(), &lin, &head_oid, &sp, &at));
        if let Ok(Requested::Queued { worker, .. }) = &res {
            core.runs.outbox.notify_waiters();
            core.workers.poke(&cs::worker_principal(*worker));
        }
        res
    };

    match req_res {
        Ok(Requested::Embedded { generation, .. }) => {
            // Embedded lineage is on this hub's own disk: run witnessed directly.
            let dir = {
                let core = shared.lock();
                core.runs.worker.as_ref().map(|w| w.lineage_dir(&lin, generation))
            };
            if let Some(dir) = dir.filter(|d| d.join(".git").exists()) {
                let actual_head = crate::review::rounds::git(&dir, &["rev-parse", "HEAD"]).await?;
                if actual_head.trim() != head {
                    bail!("embedded workspace HEAD ({}) does not match checked_head ({}); refusing to run witnessed checks", short(actual_head.trim()), short(&head));
                }
                let target = crate::checks::Target { repo: t.repo.clone(), dir, base: t.base_head.clone(), specs: sp, path: cfg.path_dirs.clone() };
                let run = crate::checks::spawn(shared, &t.docket, target, "build");
                t.extra.insert("v2_check_mode".into(), json!("embedded"));
                t.extra.insert("check_run".into(), json!(run));
                t.extra.insert("verified_head".into(), json!(head));
                t.phase = Some("verifying".into());
                return Ok(());
            }
            // Fallback to control-plane repeat from the verified bundle.
            let run = crate::checks::spawn_repeat(shared, &t.docket, &lin, &head);
            t.extra.insert("v2_check_mode".into(), json!("repeating"));
            t.extra.insert("check_run".into(), json!(run));
            t.extra.insert("verified_head".into(), json!(head));
            t.phase = Some("verifying".into());
            Ok(())
        }
        Ok(Requested::Queued { generation, .. }) => {
            // Remote worker runs checks in a scratch worktree; only the control plane's
            // repeat opens a gate (T15).
            t.extra.insert("v2_check_mode".into(), json!("remote_report"));
            t.extra.insert("v2_check_generation".into(), json!(generation));
            t.extra.insert("v2_check_started_epoch".into(), json!(epoch_now()));
            t.extra.insert("verified_head".into(), json!(head));
            t.extra.remove("check_run");
            t.phase = Some("verifying".into());
            Ok(())
        }
        Ok(Requested::UnsupportedFeature { .. }) | Err(_) => {
            // Worker lacks checks.v1 or lineage moved/not live: repeat directly on control plane
            // from the verified bundle.
            let run = crate::checks::spawn_repeat(shared, &t.docket, &lin, &head);
            t.extra.insert("v2_check_mode".into(), json!("repeating"));
            t.extra.insert("check_run".into(), json!(run));
            t.extra.insert("verified_head".into(), json!(head));
            t.phase = Some("verifying".into());
            Ok(())
        }
    }
}

async fn step_verifying(shared: &Shared, cfg: &Config, t: &mut Task) -> Result<Option<Attention>> {
    let mode = t.extra.get("v2_check_mode").and_then(Value::as_str).unwrap_or("embedded").to_string();
    let head = t.checked_head.clone().unwrap_or_default();
    let sp = steps::specs(cfg, t);

    if mode == "remote_report" {
        let entries: Vec<crate::record::Entry> = shared.lock().store.entries(&t.docket)?.iter().filter_map(|s| s.entry().ok()).collect();
        // If the remote worker refused checks at this head, repeat directly from the bundle.
        let refused = entries.iter().rev().any(|e| e.kind == "observed" && e.data["what"] == "check-report-refused" && e.data["head"].as_str() == Some(head.as_str()));
        if refused {
            let run = crate::checks::spawn_repeat(shared, &t.docket, &t.lineage(), &head);
            t.extra.insert("v2_check_mode".into(), json!("repeating"));
            t.extra.insert("check_run".into(), json!(run));
            return Ok(None);
        }

        let reports = crate::checks::latest_reports(&entries, &head);
        let all_reported = !sp.is_empty() && sp.iter().all(|s| reports.contains_key(&s.name));
        if !all_reported {
            if let Some(started) = t.extra.get("v2_check_started_epoch").and_then(Value::as_i64)
                && epoch_now() - started >= REMOTE_CHECK_TIMEOUT_SECS
            {
                return Ok(att("check-timeout", format!("Remote checks for {} at {} timed out waiting for the worker's report.", t.docket, short(&head))));
            }
            return Ok(None);
        }

        if cchecks::should_repeat(&sp, &entries, &head) {
            // Every required report passed on the remote worker -> repeat on control plane (T15).
            let run = crate::checks::spawn_repeat(shared, &t.docket, &t.lineage(), &head);
            t.extra.insert("v2_check_mode".into(), json!("repeating"));
            t.extra.insert("check_run".into(), json!(run));
            return Ok(None);
        }

        // Already witnessed-passing at head? Move on.
        if crate::checks::passed_at(&sp, &entries, &head).is_ok() {
            after_verified(shared, cfg, t).await?;
            return Ok(None);
        }

        // A required report failed on the worker: send back to the builder if fix rounds remain.
        let failed: Vec<&super::config::CheckSpec> = sp.iter().filter(|s| s.required && reports.get(&s.name).is_none_or(|r| r["ok"] != true || r["dirty"] == true)).collect();
        if !failed.is_empty() && t.fix_used < cfg.fix_loops {
            t.fix_used += 1;
            let mut text = format!("Reported checks failed at {} on the worker:\n", short(&head));
            for s in &failed {
                let r = reports.get(&s.name);
                let status = r.and_then(|x| x["exit"].as_i64()).map(|c| format!("exited {c}")).unwrap_or_else(|| "failed".into());
                text.push_str(&format!("\n`{}` (`{}`) {status}.\n", s.name, s.run));
            }
            let phase = if t.round.is_some() { "addressing" } else { "building" };
            if t.round.is_some() {
                if let Some(s) = t.extra.get("v2_last_replies_sig").cloned() {
                    t.extra.insert("v2_stale_replies_sig".into(), s);
                }
            } else if let Some(s) = t.extra.get("v2_last_built_sig").cloned() {
                t.extra.insert("v2_stale_built_sig".into(), s);
            }
            text.push_str(&format!("\nFix it, run the same commands, commit, and write BUILT. This is fix round {} of {}.", t.fix_used, cfg.fix_loops));
            t.phase = Some(phase.into());
            set_pending_builder(t, Some(PendingBuilder { kind: phase.into(), note: text }));
            return Ok(None);
        }

        // Fix rounds exhausted or only optional checks: still run repeat (or move to gate, which
        // keeps checks_ok failing until witnessed pass or owner override).
        after_verified(shared, cfg, t).await?;
        return Ok(None);
    }

    // Embedded witnessed run or control-plane repeat: wait until finished.
    if crate::checks::running(&t.docket) {
        return Ok(None);
    }
    let run = t.extra.get("check_run").and_then(Value::as_str).unwrap_or("").to_string();
    let entries: Vec<crate::record::Entry> = shared.lock().store.entries(&t.docket)?.iter().filter_map(|s| s.entry().ok()).collect();
    let got = crate::checks::of_run(&entries, &run);
    if got.is_empty() {
        after_verified(shared, cfg, t).await?;
        return Ok(att("error", "the witnessed checks didn't run; look at the docket"));
    }
    let failed: Vec<&&crate::record::Entry> = got.iter().filter(|e| e.data["required"] != false && e.data["ok"] != true).collect();
    if failed.is_empty() {
        after_verified(shared, cfg, t).await?;
        return Ok(None);
    }
    if t.fix_used < cfg.fix_loops {
        t.fix_used += 1;
        let mut text = format!("The witnessed checks failed at {}: Wheelhouse ran them itself, behind the wall.\n", short(&head));
        for e in &failed {
            text.push_str(&format!(
                "\n`{}` (`{}`) {}. Its output ends:\n```\n{}\n```\n",
                e.data["name"].as_str().unwrap_or("?"),
                e.data["command"].as_str().unwrap_or(""),
                e.data["exit"].as_i64().map(|c| format!("exited {c}")).unwrap_or_else(|| "timed out".into()),
                crate::checks::tail(shared, &e.data["output"], 40)
            ));
        }
        let phase = if t.round.is_some() { "addressing" } else { "building" };
        if t.round.is_some() {
            if let Some(s) = t.extra.get("v2_last_replies_sig").cloned() {
                t.extra.insert("v2_stale_replies_sig".into(), s);
            }
        } else if let Some(s) = t.extra.get("v2_last_built_sig").cloned() {
            t.extra.insert("v2_stale_built_sig".into(), s);
        }
        text.push_str(&format!("\nFix it, run the same commands, commit, and write BUILT. This is fix round {} of {}.", t.fix_used, cfg.fix_loops));
        t.phase = Some(phase.into());
        set_pending_builder(t, Some(PendingBuilder { kind: phase.into(), note: text }));
        return Ok(None);
    }
    after_verified(shared, cfg, t).await?;
    Ok(None)
}

async fn after_verified(shared: &Shared, cfg: &Config, t: &mut Task) -> Result<()> {
    if t.round.is_some() {
        return befx::propose_and_ask_push(shared, cfg, t).await;
    }
    if prereview::due(cfg, t) {
        return start_prereview(shared, cfg, t).await;
    }
    gates(shared, cfg, t).await
}

// ---- Pre-review (blind runs from bundle) ----

async fn start_prereview(shared: &Shared, cfg: &Config, t: &mut Task) -> Result<()> {
    let rb = built_bundle(t).ok_or_else(|| anyhow!("no verified bundle for pre-review"))?;
    let base_oid = GitOid::parse(t.base_head.as_deref().unwrap_or("")).map_err(|e| anyhow!("base head: {e}"))?;
    let head_oid = GitOid::parse(t.checked_head.as_deref().unwrap_or("")).map_err(|e| anyhow!("checked head: {e}"))?;
    let n = t.prereview.as_ref().and_then(|p| p["n"].as_i64()).unwrap_or(0) + 1;
    let login = super::github_login(shared).await;
    let names = prereview::names(cfg);
    {
        let p = t.prereview.get_or_insert_with(|| json!({ "n": 0, "reviewers": {} }));
        p["n"] = json!(n);
        p["head"] = json!(t.checked_head);
    }
    let ctx_inputs = collect_context_inputs(shared, cfg, t).await?;
    let mut run_map = serde_json::Map::new();
    for (i, name) in names.iter().enumerate() {
        let mut extra_briefs: Vec<(String, Vec<u8>)> = Vec::new();
        let mut v = steps::vars_v2(cfg, t, &login, &mut extra_briefs);
        v.insert("PREREVIEW", n.to_string());
        v.insert("REVIEWER", name.clone());
        v.insert("OUT", format!(".tmp/prereview/{n}"));
        let brief_bytes = crate::review::briefs::render(&steps::brief("prereview.md"), &v).into_bytes();
        let gr_bytes = crate::review::briefs::render(&steps::brief("ground-rules.md"), &v).into_bytes();
        let mut inputs: Vec<(&str, &str, Vec<u8>)> = ctx_inputs.clone();
        inputs.push(("brief", "ground-rules.md", gr_bytes));
        inputs.push(("brief", "prereview.md", brief_bytes));
        for (gname, gbytes) in &extra_briefs {
            inputs.push(("brief", gname.as_str(), gbytes.clone()));
        }
        if let Some(p) = &t.plan {
            inputs.push(("context", "plan.md", p.as_bytes().to_vec()));
        }
        if let Some(pr_text) = t.extra.get("v2_pr_json_text").and_then(Value::as_str) {
            inputs.push(("context", "pr.json", pr_text.as_bytes().to_vec()));
        }
        let prompt = format!(
            "Read .tmp/inputs/brief/ground-rules.md, then .tmp/inputs/brief/prereview.md, and do it. This is pre-review {n}: write .tmp/prereview/{n}/{name}.json and write REVIEWED to .tmp/prereview/{n}/{name}.status."
        );
        let results = vec![
            ResultSpec {
                name: "draft".into(),
                files: vec![format!(".tmp/prereview/{n}/{name}.json")],
                marker: Marker { file: format!(".tmp/prereview/{n}/{name}.status"), prefix: "REVIEWED".into() },
                required: true,
                bundle: false,
            },
            ResultSpec {
                name: "blocked".into(),
                files: Vec::new(),
                marker: Marker { file: format!(".tmp/prereview/{n}/{name}.status"), prefix: "BLOCKED".into() },
                required: false,
                bundle: false,
            },
        ];
        let r = &cfg.prereview[i];
        let effort = role_effort(cfg, t, "check", Some(r))?;
        let ws = WorkspaceSpec::Git { repo: t.repo.clone(), base: Some(base_oid.clone()), head: head_oid.clone(), mode: IsolationMode::Blind, lineage: None };
        let role = RoleSpec {
            kind: RoleKind::Reviewer,
            instance: Some(format!("build:{}/prereview/{i}", t.docket)),
            label: Some(format!("Build prereview {name}")),
            round: Some(n as u32),
        };
        let source = CodeSource::Bundle { digest: rb.digest.clone(), bytes: rb.bytes, refs: rb.refs.clone(), base: Some(rb.base.clone()) };
        let prev = t.extra.get("v2_prereview_runs").and_then(|m| m.get(name)).and_then(Value::as_str).and_then(|s| RunId::parse(s).ok()).filter(|id| !run_ended(shared, *id));
        let run_id = submit_role(shared, cfg, t, &format!("reviewer:{i}:{name}"), role, ws, r, effort, &prompt, &inputs, results, ISOLATED_FEATURES, Some(source), prev)?;
        run_map.insert(name.clone(), json!(run_id.hex()));
        if let Some(p) = t.prereview.as_mut() {
            p["reviewers"][name.as_str()] = json!({ "agent": r.agent, "run": run_id.hex() });
        }
    }
    t.extra.insert("v2_prereview_runs".into(), Value::Object(run_map));
    t.phase = Some("prereview".into());
    let mut core = shared.lock();
    super::event(
        &mut core,
        &t.docket,
        "prereviewing",
        format!("Pre-review {n}: {} reviewing {} blind, before the PR opens.", names.join(" and "), t.branch.clone().unwrap_or_default()),
        json!({ "n": n, "reviewers": names }),
    )?;
    Ok(())
}

async fn step_prereview(shared: &Shared, cfg: &Config, t: &mut Task) -> Result<Option<Attention>> {
    let n = t.prereview.as_ref().and_then(|p| p["n"].as_i64()).unwrap_or(0);
    let names = prereview::names(cfg);
    let run_map: BTreeMap<String, RunId> = t
        .extra
        .get("v2_prereview_runs")
        .and_then(Value::as_object)
        .map(|o| o.iter().filter_map(|(k, v)| Some((k.clone(), RunId::parse(v.as_str()?).ok()?))).collect())
        .unwrap_or_default();

    let mut drafts: BTreeMap<String, ResultRow> = BTreeMap::new();
    for name in &names {
        let Some(&run_id) = run_map.get(name) else {
            return Ok(att("error", format!("pre-reviewer {name} has no run")));
        };
        deliver_if_running(shared, t, run_id);
        let (draft, blk, ended) = {
            let core = shared.lock();
            let c = core.store.conn();
            (results::latest_admitted(c, run_id, "draft")?, results::latest_admitted(c, run_id, "blocked")?, cs::run(c, run_id)?.is_none_or(|r| r.status == RunStatus::Ended))
        };
        if let Some(b) = blk {
            let why = b.marker.strip_prefix("BLOCKED").unwrap_or("").trim_start_matches(':').trim().to_string();
            return Ok(att("blocked", format!("pre-reviewer {name} stopped: {why}")));
        }
        if let Some(d) = draft {
            finish_run(shared, run_id);
            drafts.insert(name.clone(), d);
        } else if ended {
            return Ok(att("pane-closed", format!("pre-reviewer {name} ended without a draft")));
        }
    }

    if drafts.len() < names.len() {
        return Ok(None);
    }

    let mut findings: Vec<Value> = Vec::new();
    let mut said: Vec<String> = Vec::new();
    {
        let mut core = shared.lock();
        for name in &names {
            let Some(dr) = drafts.get(name) else { continue };
            let Some(f) = dr.files.first() else { continue };
            let Ok(Some(bytes)) = core.store.blob(f.digest.hex()) else { continue };
            let v: Value = serde_json::from_slice(&bytes).unwrap_or_default();
            for finding in v["findings"].as_array().into_iter().flatten() {
                let mut f = finding.clone();
                f["by"] = json!(name);
                findings.push(f);
            }
            if let Some(s) = v["summary"].as_str() {
                said.push(format!("{name}: {s}"));
            }
            steps::keep(
                &mut core,
                t,
                format!("Pre-review {n}: {name}"),
                format!("{name}.json"),
                bytes,
                &format!("Pre-review {n}"),
                json!({ "role": "prereview", "n": n, "by": name }),
            );
        }
    }
    let blocking = findings.iter().filter(|f| f["severity"] == "blocking").count() as i64;
    let others = findings.len() as i64 - blocking;
    if let Some(p) = t.prereview.as_mut() {
        p["last"] = json!({ "blocking": blocking, "non_blocking": others, "findings": findings, "said": said });
    }
    {
        let mut core = shared.lock();
        super::event(
            &mut core,
            &t.docket,
            "prereviewed",
            format!("Pre-review {n}: {blocking} blocking, {others} non-blocking."),
            json!({ "n": n, "blocking": blocking, "non_blocking": others }),
        )?;
    }
    if blocking > 0 && n <= cfg.prereview_loops {
        if let Some(s) = t.extra.get("v2_last_built_sig").cloned() {
            t.extra.insert("v2_stale_built_sig".into(), s);
        }
        t.phase = Some("building".into());
        let text = format!(
            "Pre-review {n} sent it back with blocking findings: {}. Fix each blocking finding, or say in .tmp/report.md why it stands; weigh the non-blocking ones. Commit, update .tmp/pr.json if the change is different now, and write BUILT.",
            serde_json::to_string_pretty(&findings).unwrap_or_default()
        );
        set_pending_builder(t, Some(PendingBuilder { kind: "building".into(), note: text }));
        return Ok(None);
    }
    gates(shared, cfg, t).await?;
    Ok(None)
}

// ---- Gates & answers ----

async fn gates(shared: &Shared, cfg: &Config, t: &mut Task) -> Result<()> {
    if cfg.gate("preview") == "ask"
        && t.previewed_head != t.checked_head
        && let Some(pd) = t.extra.get("v2_preview_digest").and_then(Value::as_str).and_then(|s| Digest::parse(s).ok())
        && let Ok(text) = read_blob_text(shared, &pd)
        && let Ok(p) = serde_json::from_str::<Value>(&text)
    {
        let title = p["title"].as_str().unwrap_or("the change").to_string();
        let body = format!("{}\n\n{}", p["ask"].as_str().unwrap_or("Does it look right?"), p["what"].as_str().unwrap_or(""));
        steps::send_ask(shared, t, "preview", &format!("{} · preview · {title}", t.key), &body, &["Looks right", "Needs work"])?;
        t.phase = Some("preview_gate".into());
        return Ok(());
    }
    befx::propose_and_ask_open(shared, cfg, t).await
}

async fn approve_plan(shared: &Shared, t: &mut Task, note: &str, auto: bool) -> Result<()> {
    let p = plan::parse(t.plan.as_deref().unwrap_or(""));
    {
        let mut core = shared.lock();
        let who = if auto { Who::Hub } else { Who::Owner };
        let s = core.append(&t.docket, "intent", &who, Some(plan::intent(&p)), json!({ "source": "plan", "version": t.plan_version }))?;
        if let Some(md) = t.plan.clone() {
            steps::keep(
                &mut core,
                t,
                format!("The approved plan (v{})", t.plan_version),
                format!("plan-v{}.md", t.plan_version),
                md.into_bytes(),
                "Plan",
                json!({ "role": "plan", "version": t.plan_version }),
            );
        }
        core.append(
            &t.docket,
            "approval",
            &who,
            if note.trim().is_empty() { None } else { Some(note.trim().to_string()) },
            json!({ "what": "plan", "gate": "plan", "version": t.plan_version, "intent_seq": s.seq, "auto": auto }),
        )?;
    }
    if let Some(old) = extra_run_id(t, "v2_builder_run")
        && !run_ended(shared, old)
    {
        finish_run(shared, old);
    }
    t.phase = Some("building".into());
    set_pending_builder(t, Some(PendingBuilder { kind: "building".into(), note: note.trim().to_string() }));
    Ok(())
}

async fn answer(shared: &Shared, cfg: &Config, t: &mut Task, what: &str, r: Reply) -> Result<()> {
    match (what, r.choice) {
        ("not_ready", Some(1)) => discard(shared, t, "you dropped it: not ready").await?,
        ("not_ready", _) => {
            t.phase = Some("planning".into());
            let note = format!("Proceed on the stated assumptions. {}", r.text.trim());
            set_pending_builder(t, Some(PendingBuilder { kind: "plan_revise".into(), note }));
        }
        ("plan", Some(0)) => approve_plan(shared, t, &r.text, false).await?,
        ("plan", Some(2)) => discard(shared, t, "you discarded the plan").await?,
        ("plan", _) => {
            if let Some(s) = t.extra.get("v2_last_plan_sig").cloned() {
                t.extra.insert("v2_stale_plan_sig".into(), s);
            }
            t.phase = Some("planning".into());
            let said = if r.text.trim().is_empty() { "Look again at what's weakest.".to_string() } else { r.text.trim().to_string() };
            set_pending_builder(t, Some(PendingBuilder { kind: "plan_revise".into(), note: said }));
        }
        ("preview", Some(0)) => {
            t.previewed_head = t.checked_head.clone();
            befx::propose_and_ask_open(shared, cfg, t).await?;
        }
        ("preview", _) => {
            if let Some(s) = t.extra.get("v2_last_built_sig").cloned() {
                t.extra.insert("v2_stale_built_sig".into(), s);
            }
            t.phase = Some("building".into());
            let note = format!("The preview needs work: {}", r.text.trim());
            set_pending_builder(t, Some(PendingBuilder { kind: "building".into(), note }));
        }
        ("open", choice) => {
            if let Some((eff_id, st)) = befx::gate_effect_already_acted(shared, t, "open") {
                let verb = match st {
                    crate::execution::effect::EffectState::Confirmed => "confirmed",
                    crate::execution::effect::EffectState::Sending => "sending",
                    _ => "authorized",
                };
                let mut core = shared.lock();
                super::event(
                    &mut core,
                    &t.docket,
                    "note",
                    format!("Ignored answer to the open ask: effect {} was already {verb}.", eff_id.short()),
                    json!({ "ask": "open", "effect": eff_id.hex(), "state": verb }),
                )?;
                return Ok(());
            }
            if t.pr_number.is_some() {
                let mut core = shared.lock();
                super::event(
                    &mut core,
                    &t.docket,
                    "note",
                    format!("Ignored answer to the open ask: PR #{} is already open.", t.pr_number.unwrap_or(0)),
                    json!({ "ask": "open", "pr": t.pr_number }),
                )?;
                return Ok(());
            }
            match choice {
                Some(0) => {
                    befx::authorize_open(shared, cfg, t).await?;
                }
                Some(2) => {
                    befx::invalidate_open(shared, t, ReasonCode::DocketClosed)?;
                    discard(shared, t, "you discarded it before it opened").await?;
                }
                _ => {
                    befx::invalidate_open(shared, t, ReasonCode::DraftChanged)?;
                    if let Some(s) = t.extra.get("v2_last_built_sig").cloned() {
                        t.extra.insert("v2_stale_built_sig".into(), s);
                    }
                    t.phase = Some("building".into());
                    let note = format!("Before the PR opens, this needs changes: {}", r.text.trim());
                    set_pending_builder(t, Some(PendingBuilder { kind: "building".into(), note }));
                }
            }
        }
        _ => {}
    }
    Ok(())
}

// ---- Address rounds (v2) ----

/// Start a v2 address round on the writable lineage.
pub async fn address_start(shared: &Shared, cfg: &Config, t: &mut Task, o: Open) -> Result<()> {
    steps::refuse_if_not_intake(shared)?;
    let configured = cfg.repos.get(&t.repo).map(|r| r.checkout.clone()).ok_or_else(|| anyhow!("{} isn't one of Build's repos", t.repo))?;
    let checkout = crate::control::bundles::resolve_or_ensure_repo_dir(&t.repo, Some(&configured), &crate::paths::state_dir()).await?;
    let (branch, base) = (t.branch.clone().unwrap_or_default(), t.base.clone().unwrap_or_else(|| o.base.clone()));
    fetch(&checkout, &t.repo, &[format!("+refs/heads/{branch}:refs/remotes/origin/{branch}"), format!("+refs/heads/{base}:refs/remotes/origin/{base}")]).await?;
    let remote = git(&checkout, &["rev-parse", &format!("origin/{branch}")]).await?.trim().to_string();
    let base_oid_s = git(&checkout, &["rev-parse", &format!("origin/{base}")]).await?.trim().to_string();
    let remote_oid = GitOid::parse(&remote).map_err(|e| anyhow!("invalid remote head {remote:?}: {e}"))?;
    let base_oid = GitOid::parse(&base_oid_s).map_err(|e| anyhow!("invalid base head {base_oid_s:?}: {e}"))?;

    // If a live builder attempt exists on this lineage and the base moved, refresh
    // its base ref in place via `dispatch::refresh` under `refs/wh/`.
    if let Some(old) = extra_run_id(t, "v2_builder_run")
        && !run_ended(shared, old)
    {
        let _ = refresh_live_attempt(shared, old, base_oid.clone(), &format!("refs/wh/base/{base}")).await;
    }

    let n = t.rounds + 1;
    let mut ci_logs: Vec<(String, Vec<u8>)> = Vec::new();
    for (i, c) in o.checks.iter().enumerate() {
        let Some(job) = c["url"].as_str().and_then(|u| u.split("/job/").nth(1)).and_then(|j| j.split(['/', '?']).next()) else { continue };
        if let Ok(log) = github::gh(&["run", "view", "--repo", &t.repo, "--job", job, "--log-failed"], None).await {
            let lines: Vec<&str> = log.lines().collect();
            let tail = lines[lines.len().saturating_sub(300)..].join("\n");
            ci_logs.push((format!("ci-{}.log", i + 1), tail.into_bytes()));
        }
    }
    let ids: Vec<String> = o.items().into_iter().map(|(id, _)| id).collect();
    let update = o.base_state.as_ref().map(|_| cfg.update.clone());
    let round_val = json!({
        "n": n,
        "items": ids,
        "update": update,
        "from": remote,
        "base_oid": base_oid_s,
        "summary": address::sum(&o),
        "open": o.json(),
        "ci_logs": ci_logs.iter().map(|(name, bytes)| json!({ "name": name, "text": String::from_utf8_lossy(bytes) })).collect::<Vec<_>>(),
    });

    {
        let mut core = shared.lock();
        // Read role::intake under the hub lock in the same critical section as
        // inserting the new v2 address round so a control change cannot slip in.
        steps::refuse_if_not_intake_locked(&core)?;
        t.pushed_head = Some(remote.clone());
        t.rounds = n;
        t.round = Some(round_val);
        t.fix_used = 0;
        t.built_head = None;
        t.checked_head = None;
        t.approved_head = None;
        t.extra.remove("verified_head");
        t.state = "active".into();
        t.phase = Some("addressing".into());
        super::save(&mut core, t)?;
    }

    // Submit address builder run (or queue it via pending_builder if previous writer still ending).
    if lineage_free(shared, t) {
        submit_address_builder(shared, cfg, t, &remote_oid, &o, "").await?;
    } else {
        set_pending_builder(t, Some(PendingBuilder { kind: "addressing".into(), note: String::new() }));
    }

    let mut core = shared.lock();
    super::event(
        &mut core,
        &t.docket,
        "addressing",
        format!("Round {n}: the builder is addressing {} on #{}.", address::sum(&o), t.pr_number.unwrap_or(0)),
        json!({ "round": n, "items": t.round.as_ref().map(|r| r["items"].clone()) }),
    )?;
    Ok(())
}

async fn submit_address_builder(shared: &Shared, cfg: &Config, t: &mut Task, remote_oid: &GitOid, o: &Open, note: &str) -> Result<RunId> {
    let n = t.rounds;
    let base_head = t.base_head.clone().unwrap_or_else(|| remote_oid.as_str().to_string());
    let base_oid = GitOid::parse(&base_head).unwrap_or_else(|_| remote_oid.clone());
    let login = super::github_login(shared).await;
    let mut extra_briefs: Vec<(String, Vec<u8>)> = Vec::new();
    let mut v = steps::vars_v2(cfg, t, &login, &mut extra_briefs);
    v.insert("ROUND", n.to_string());
    v.insert("PR", t.pr_number.unwrap_or(0).to_string());
    v.insert("PR_URL", t.pr_url.clone().unwrap_or_default());
    v.insert("UPDATE", address::update_words(cfg, o));
    let address_brief = crate::review::briefs::render(&steps::brief("address.md"), &v).into_bytes();
    let gr_brief = crate::review::briefs::render(&steps::brief("ground-rules.md"), &v).into_bytes();
    let open_bytes = serde_json::to_vec_pretty(&o.json())?;

    let mut inputs: Vec<(&str, &str, Vec<u8>)> = vec![("brief", "ground-rules.md", gr_brief), ("brief", "address.md", address_brief), ("snapshot", "open.json", open_bytes)];
    for (gname, gbytes) in &extra_briefs {
        inputs.push(("brief", gname.as_str(), gbytes.clone()));
    }
    let mut owned_logs: Vec<(String, Vec<u8>)> = Vec::new();
    if let Some(arr) = t.round.as_ref().and_then(|r| r["ci_logs"].as_array()) {
        for item in arr {
            if let (Some(name), Some(text)) = (item["name"].as_str(), item["text"].as_str()) {
                owned_logs.push((name.to_string(), text.as_bytes().to_vec()));
            }
        }
    }
    for (name, bytes) in &owned_logs {
        inputs.push(("context", name.as_str(), bytes.clone()));
    }
    if !note.trim().is_empty() {
        inputs.push(("context", "feedback.md", note.as_bytes().to_vec()));
    }

    let prompt = if note.trim().is_empty() {
        format!(
            "Read .tmp/inputs/brief/ground-rules.md, then .tmp/inputs/brief/address.md, and do it. This is address round {n} on PR #{}. What's open is in .tmp/inputs/snapshot/open.json. Write replies to .tmp/address/round-{n}/replies.json and write BUILT to .tmp/status.txt.",
            t.pr_number.unwrap_or(0)
        )
    } else {
        format!("{note}\n\nUpdate .tmp/address/round-{n}/replies.json, commit any fixes, and write BUILT to .tmp/status.txt.")
    };
    let results = vec![
        ResultSpec {
            name: "replies".into(),
            files: vec![format!(".tmp/address/round-{n}/replies.json")],
            marker: Marker { file: ".tmp/status.txt".into(), prefix: "BUILT".into() },
            required: true,
            bundle: true,
        },
        ResultSpec { name: "blocked".into(), files: Vec::new(), marker: Marker { file: ".tmp/status.txt".into(), prefix: "BLOCKED".into() }, required: false, bundle: false },
    ];
    let effort = role_effort(cfg, t, "build", None)?;
    let ws = WorkspaceSpec::Git { repo: t.repo.clone(), base: Some(base_oid), head: remote_oid.clone(), mode: IsolationMode::Writable, lineage: Some(t.lineage()) };
    let role = RoleSpec { kind: RoleKind::Builder, instance: Some(format!("build:{}/builder", t.docket)), label: Some("Build builder".into()), round: Some(n as u32) };
    let prev = extra_run_id(t, "v2_builder_run").filter(|id| !run_ended(shared, *id));
    let run_id = submit_role(shared, cfg, t, "builder", role, ws, &cfg.builder, effort, &prompt, &inputs, results, WRITABLE_FEATURES, None, prev)?;
    set_extra_run_id(t, "v2_builder_run", run_id);
    set_extra_u32(t, "v2_replies_ver", 0);
    set_extra_u32(t, "v2_blocked_ver", 0);
    Ok(run_id)
}

fn open_from_round(t: &Task) -> Open {
    let v = t.round.as_ref().and_then(|r| r.get("open")).cloned().unwrap_or_default();
    Open {
        me: v["me"].as_str().unwrap_or("").to_string(),
        state: "OPEN".into(),
        head: v["head"].as_str().unwrap_or("").to_string(),
        base: v["base"].as_str().unwrap_or("").to_string(),
        base_oid: v["base_oid"].as_str().unwrap_or("").to_string(),
        threads: v["threads"].as_array().cloned().unwrap_or_default(),
        reviews: v["reviews"].as_array().cloned().unwrap_or_default(),
        comments: v["comments"].as_array().cloned().unwrap_or_default(),
        rerequest: v["rerequest"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(str::to_string)).collect(),
        checks: v["checks"].as_array().cloned().unwrap_or_default(),
        base_state: v["base_state"].as_str().map(str::to_string),
    }
}

async fn step_addressing(shared: &Shared, cfg: &Config, t: &mut Task) -> Result<Option<Attention>> {
    if let Some(pb) = pending_builder(t) {
        if let Some(a) = parked_attention(shared, t) {
            return Ok(Some(a));
        }
        if !lineage_free(shared, t) {
            if let Some(old) = extra_run_id(t, "v2_builder_run")
                && !run_ended(shared, old)
            {
                finish_run(shared, old);
            }
            return Ok(None);
        }
        let from = t.round.as_ref().and_then(|r| r["from"].as_str()).or(t.pushed_head.as_deref()).unwrap_or("");
        let remote_oid = GitOid::parse(from).map_err(|e| anyhow!("round from head {from:?}: {e}"))?;
        let o = open_from_round(t);
        submit_address_builder(shared, cfg, t, &remote_oid, &o, &pb.note).await?;
        set_pending_builder(t, None);
        return Ok(None);
    }

    let Some(run_id) = extra_run_id(t, "v2_builder_run") else {
        return Ok(None);
    };
    if t.round.as_ref().and_then(|r| r["open"]["base_state"].as_str()).is_some()
        && extra_u32(t, "v2_refreshed_round") < t.rounds as u32
        && let Some(base_oid_s) = t.round.as_ref().and_then(|r| r["base_oid"].as_str())
        && let Ok(base_oid) = GitOid::parse(base_oid_s)
    {
        let base = t.base.clone().unwrap_or_else(|| "main".into());
        if refresh_live_attempt(shared, run_id, base_oid, &format!("refs/wh/base/{base}")).await.unwrap_or(false) {
            set_extra_u32(t, "v2_refreshed_round", t.rounds as u32);
        }
    }
    deliver_if_running(shared, t, run_id);

    let (rep_res, blk_res, ended) = {
        let core = shared.lock();
        let c = core.store.conn();
        (results::latest_admitted(c, run_id, "replies")?, results::latest_admitted(c, run_id, "blocked")?, cs::run(c, run_id)?.is_none_or(|r| r.status == RunStatus::Ended))
    };

    if let Some(blk) = blk_res
        && blk.version > extra_u32(t, "v2_blocked_ver")
    {
        set_extra_u32(t, "v2_blocked_ver", blk.version);
        let why = blk.marker.strip_prefix("BLOCKED").unwrap_or("").trim_start_matches(':').trim().to_string();
        return Ok(att("blocked", format!("the builder stopped: {why}")));
    }

    if let Some(rr) = rep_res
        && rr.version > extra_u32(t, "v2_replies_ver")
    {
        set_extra_u32(t, "v2_replies_ver", rr.version);
        let sig = result_sig(&rr);
        if t.extra.get("v2_stale_replies_sig").and_then(Value::as_str) == Some(sig.as_str()) {
            return Ok(None);
        }
        t.extra.insert("v2_last_replies_sig".into(), json!(sig));
        t.extra.remove("v2_stale_replies_sig");
        let Some(rb) = rr.bundle.clone() else {
            return Ok(att("error", "the address round's result carried no return bundle"));
        };
        let replies_text = rr.files.first().and_then(|f| read_blob_text(shared, &f.digest).ok()).unwrap_or_default();
        let d: Option<Value> = serde_json::from_str(&replies_text).ok();
        let open = t.round.as_ref().and_then(|r| r.get("open")).cloned().unwrap_or_default();
        let from = t.round.as_ref().and_then(|r| r["from"].as_str()).unwrap_or("").to_string();
        let reply_shas: Vec<String> = d
            .as_ref()
            .map(|d| {
                let text: String = d["replies"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .chain(d["answers"].as_array().into_iter().flatten())
                    .filter_map(|r| r["body"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                address::shas(&text)
            })
            .unwrap_or_default();
        let check = verify_and_inspect_bundle(shared, cfg, t, &rb, &from, &reply_shas).await?;
        let needs_commit = !open["checks"].as_array().is_none_or(Vec::is_empty) || !open["base_state"].is_null();
        let rebased = t.round.as_ref().and_then(|r| r["update"].as_str()) == Some("rebase");
        let moved_branch = check.head.as_str() != from.as_str();
        let problem = if !check.tmp_files.is_empty() {
            Some(format!("the commits include files under .tmp/, which never ship: {}. Take them out of the commits", check.tmp_files.join(", ")))
        } else if needs_commit && check.commit_count == 0 && !(rebased && moved_branch) {
            Some("the round has failing checks or a base to merge, but no new commits".to_string())
        } else if let Some(d) = &d {
            address::check_replies(&open, d)
                .or_else(|| check.missing_sha.as_ref().map(|s| format!("a reply names {s}, which isn't a commit on {}", t.branch.clone().unwrap_or_default())))
        } else {
            Some(format!(".tmp/address/round-{}/replies.json is missing or isn't JSON", t.rounds))
        };
        if let Some(p) = problem {
            let msg = format!("Round {}: {p}. Fix it, then write BUILT again.", t.rounds);
            if !deliver_followup(shared, run_id, &format!("replies-fix-{}", rr.version), &msg)? {
                t.extra.insert("v2_stale_replies_sig".into(), json!(sig));
                set_pending_builder(t, Some(PendingBuilder { kind: "addressing".into(), note: msg }));
            }
            return Ok(None);
        }
        set_built_bundle(t, &rb);
        t.extra.insert("v2_replies_text".into(), json!(replies_text));
        t.extra.insert("v2_commits_log".into(), json!(check.commits_log));
        finish_run(shared, run_id);
        if check.commit_count > 0 || (rebased && moved_branch) {
            start_check(shared, cfg, t, &rb, &check.head).await?;
        } else {
            t.built_head = Some(check.head.as_str().to_string());
            t.checked_head = Some(check.head.as_str().to_string());
            befx::propose_and_ask_push(shared, cfg, t).await?;
        }
        return Ok(None);
    }

    if ended {
        return Ok(att("pane-closed", "the builder ended before finishing the address round"));
    }
    Ok(None)
}

async fn answer_push(shared: &Shared, cfg: &Config, t: &mut Task, r: Reply) -> Result<()> {
    if let Some((eff_id, st)) = befx::gate_effect_already_acted(shared, t, "push") {
        let verb = match st {
            crate::execution::effect::EffectState::Confirmed => "confirmed",
            crate::execution::effect::EffectState::Sending => "sending",
            _ => "authorized",
        };
        let mut core = shared.lock();
        super::event(
            &mut core,
            &t.docket,
            "note",
            format!("Ignored answer to the push ask: effect {} was already {verb}.", eff_id.short()),
            json!({ "ask": "push", "effect": eff_id.hex(), "state": verb }),
        )?;
        return Ok(());
    }
    match r.choice {
        Some(0) => {
            befx::authorize_push(shared, cfg, t).await?;
        }
        Some(2) => {
            befx::invalidate_push(shared, t, ReasonCode::DocketClosed)?;
            let ids: Vec<String> = t.round.as_ref().and_then(|r| serde_json::from_value(r["items"].clone()).ok()).unwrap_or_default();
            t.seen.extend(ids);
            cancel_live_runs(shared, t, ReasonCode::CanceledByOwner);
            t.round = None;
            t.state = "open".into();
            t.phase = None;
            t.extra.remove("asked_replies");
            let mut core = shared.lock();
            super::event(
                &mut core,
                &t.docket,
                "round-dropped",
                format!("Round {} dropped: you dropped it. Nothing was pushed or posted.", t.rounds),
                json!({ "round": t.rounds }),
            )?;
        }
        _ => {
            befx::invalidate_push(shared, t, ReasonCode::DraftChanged)?;
            if let Some(s) = t.extra.get("v2_last_replies_sig").cloned() {
                t.extra.insert("v2_stale_replies_sig".into(), s);
            }
            t.phase = Some("addressing".into());
            let note = format!("Before round {} is pushed, this needs changes: {}", t.rounds, r.text.trim());
            set_pending_builder(t, Some(PendingBuilder { kind: "addressing".into(), note }));
        }
    }
    Ok(())
}

// ---- Cleanup: discard & ended ----

/// Cancel any live dispatched runs for `t`.
pub fn cancel_live_runs(shared: &Shared, t: &Task, reason: ReasonCode) {
    for key in ["v2_builder_run", "v2_checker_run"] {
        if let Some(id) = extra_run_id(t, key)
            && !run_ended(shared, id)
        {
            cancel_run(shared, id, reason);
        }
    }
    if let Some(obj) = t.extra.get("v2_prereview_runs").and_then(Value::as_object) {
        for v in obj.values() {
            if let Some(id) = v.as_str().and_then(|s| RunId::parse(s).ok())
                && !run_ended(shared, id)
            {
                cancel_run(shared, id, reason);
            }
        }
    }
}

/// Discard a v2 Build: atomically invalidate open effects and persist `discarded`
/// in one transaction, then cancel runs, close asks, end the writable lineage, and
/// clean up the control-plane ref.
pub async fn discard(shared: &Shared, t: &mut Task, why: &str) -> Result<()> {
    befx::invalidate_all_and_discard(shared, t, why)?;
    cancel_live_runs(shared, t, ReasonCode::DocketClosed);
    steps::close_asks(shared, t);
    {
        let mut core = shared.lock();
        let _ = lineages::end(&mut core, &t.lineage());
    }
    cleanup_control_ref(shared, t).await;
    Ok(())
}

/// End a v2 Build whose PR merged or closed: cancel any lingering runs, end
/// the writable lineage via `control::lineages::end`, and clean up.
pub async fn ended(shared: &Shared, t: &mut Task, merged: bool) -> Result<()> {
    cancel_live_runs(shared, t, ReasonCode::DocketClosed);
    steps::close_asks(shared, t);
    cleanup_control_ref(shared, t).await;
    t.state = if merged { "merged" } else { "closed" }.into();
    t.phase = None;
    t.ended_at = Some(steps::now());
    let mut core = shared.lock();
    let _ = lineages::end(&mut core, &t.lineage());
    super::event(
        &mut core,
        &t.docket,
        &t.state.clone(),
        if merged { "Merged.".to_string() } else { "Closed without merging; the branch stays.".to_string() },
        json!({ "pr": t.pr_number }),
    )?;
    Ok(())
}
