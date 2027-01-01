//! Review through the Fleet v2 dispatcher and single publisher (T14).
//!
//! Each `engine = "v2"` PR runs reviewers as blind dispatched runs
//! (`IsolationMode::Blind`), the checker as a fresh isolated run
//! (`IsolationMode::Isolated`), hands files over via `.tmp/inputs/<purpose>/`,
//! collects results through `exec_results`, refreshes live reviewers with
//! `Command::Refresh` + `Deliver`, finishes completed runs with
//! `dispatch::finish`, and writes to GitHub only through `control::effects`
//! and `control::publisher`.

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::Arc;

use super::agentcli;
use super::briefs::{Vars, brief, render};
use super::config::{self, Config, OnPush};
use super::post::{self, Byline};
use super::pr::{Pr, Reviewer};
use super::rounds::{self, Asker, Decided, Head};
use super::{Attention, github, rules};
use crate::control::bindings::{self, DeliveryRequest};
use crate::control::dispatch::{self, Cancel, ControllerKind, LaunchInput, Origin, Pane as CancelPane, PolicyInput, Submitter};
use crate::control::effects::{self, Proposal, RetryHandler};
use crate::control::hooks::{BoxFuture, EffectHook};
use crate::control::results;
use crate::control::store as cs;
use crate::execution::codes::{ErrorCode, ReasonCode};
use crate::execution::effect::{Basis, BasisKind, EffectKind, EffectState, EffectView, Payload, ProviderReceipt, effect_marker};
use crate::execution::ids::{AttemptRef, DeliveryId, Digest, EffectId, GitOid, RequestId, RunId, WorkerId};
use crate::execution::input::DeliveryKind;
use crate::execution::spec::{
    IsolationMode, Marker, Priority, PromptSpec, RawAgent, RawPlacement, RawRunSpec, RawTarget, Resources, ResultSpec, RoleKind, RoleSpec, RunRequest, SPEC_VERSION, WorkspaceSpec,
};
use crate::execution::state::{AttemptPhase, RunStatus};
use crate::execution::wire::{InputRef, Place};
use crate::hub::{Core, Shared, Signer, Who};
use crate::store::Tx;

/// Environment variables stripped from every v2 Review `Launch`.
pub const LAUNCH_UNSET: [&str; 8] = ["GH_TOKEN", "GITHUB_TOKEN", "GH_ENTERPRISE_TOKEN", "GH_HOST", "GIT_ASKPASS", "SSH_AUTH_SOCK", "LINEAR_API_KEY", "WH_LINEAR_KEY"];

/// Protocol minor-1 features required for Review roles.
pub const REVIEW_FEATURES: [&str; 4] = ["inputs.v1", "results.v1", "finish.v1", "refresh.v1"];

const REVIEWER_PROMPT_V2: &str = "Read .tmp/inputs/brief/ground-rules.md, then .tmp/inputs/brief/{name}.md, and do the task.";
const CHECKER_PROMPT_V2: &str = "Read .tmp/inputs/brief/check.md and do it.";

/// Register Review's durable `EffectHook` and `RetryHandler`.
/// Safe to call more than once (overwrites with the same stateless handlers).
pub fn register_hooks() {
    crate::control::hooks::register("review", Arc::new(ReviewEffectHook));
    effects::register_retry("review", Arc::new(ReviewRetryHandler));
}

fn agent_app_name(agent: &str) -> String {
    match agent {
        "claude" | "claude-code" => "claude".into(),
        "agy" | "antigravity" => "agy".into(),
        "pi" => "pi".into(),
        _ => "codex".into(),
    }
}

fn short(s: &str) -> String {
    s.chars().take(7).collect()
}

fn now() -> String {
    crate::time::now()
}

fn review_features() -> BTreeSet<String> {
    REVIEW_FEATURES.iter().map(|s| s.to_string()).collect()
}

fn launch_unset() -> Vec<String> {
    LAUNCH_UNSET.iter().map(|s| s.to_string()).collect()
}

fn put_input_blob(core: &mut Core, name: &str, purpose: &str, bytes: &[u8]) -> Result<InputRef> {
    let digest = Digest::of(bytes);
    let at = core.clock.wall();
    core.store.put_blob(digest.hex(), bytes, &at)?;
    Ok(InputRef { digest, bytes: bytes.len() as u64, name: name.to_string(), purpose: purpose.to_string() })
}

fn read_blob_bytes_conn(c: &rusqlite::Connection, digest: &str) -> Option<Vec<u8>> {
    let hex = digest.strip_prefix("sha256:").unwrap_or(digest);
    c.query_row("SELECT bytes FROM blobs WHERE digest = ?1", [hex], |r| r.get::<_, Vec<u8>>(0)).optional().ok().flatten()
}

fn read_blob_text_conn(c: &rusqlite::Connection, digest: &str) -> Option<String> {
    read_blob_bytes_conn(c, digest).and_then(|b| String::from_utf8(b).ok())
}

fn read_blob_bytes(core: &Core, digest: &str) -> Option<Vec<u8>> {
    let hex = digest.strip_prefix("sha256:").unwrap_or(digest);
    core.store.blob(hex).ok().flatten()
}

fn read_blob_text(core: &Core, digest: &str) -> Option<String> {
    read_blob_bytes(core, digest).and_then(|b| String::from_utf8(b).ok())
}

fn context_inputs(e: &Pr) -> Vec<InputRef> {
    e.context_blobs.iter().filter_map(|v| serde_json::from_value::<InputRef>(v.clone()).ok()).collect()
}

fn set_context_inputs(e: &mut Pr, inputs: &[InputRef]) {
    e.context_blobs = inputs.iter().filter_map(|i| serde_json::to_value(i).ok()).collect();
}

fn upsert_context_input(e: &mut Pr, inp: InputRef) {
    let mut all = context_inputs(e);
    if let Some(slot) = all.iter_mut().find(|x| x.name == inp.name && x.purpose == inp.purpose) {
        *slot = inp;
    } else {
        all.push(inp);
    }
    set_context_inputs(e, &all);
}

fn context_blob_text(core: &Core, e: &Pr, name: &str) -> Option<String> {
    let inp = context_inputs(e).into_iter().find(|i| i.name == name)?;
    read_blob_text(core, inp.digest.as_str())
}

/// Resolve a repo's configured `placement` and `requires` into `RawPlacement`.
#[allow(dead_code)]
pub(crate) fn resolve_placement(core: &Core, repo: &config::Repo) -> Result<RawPlacement> {
    resolve_placement_str(core, &repo.placement, &repo.requires)
}

/// Resolve an explicit placement string (`auto`, `pool:<name>`, `pin:<label>`)
/// and worker `requires` into `RawPlacement`.
pub(crate) fn resolve_placement_str(core: &Core, placement: &str, requires: &[String]) -> Result<RawPlacement> {
    let requires = requires.to_vec();
    if placement == "auto" || placement.is_empty() {
        return Ok(RawPlacement::Auto { requires });
    }
    if let Some(pool) = placement.strip_prefix("pool:") {
        return Ok(RawPlacement::Pool { pool: pool.to_string(), requires });
    }
    if let Some(label) = placement.strip_prefix("pin:") {
        let worker = match WorkerId::parse(label) {
            Ok(id) => id,
            Err(_) => {
                let id_hex: Option<String> = core
                    .store
                    .conn()
                    .query_row("SELECT worker_id FROM exec_workers WHERE label = ?1 AND state <> 'revoked' ORDER BY worker_id LIMIT 1", [label], |r| r.get(0))
                    .optional()?;
                let Some(hex) = id_hex else {
                    bail!("no active worker named {label:?} for placement pin:{label}");
                };
                WorkerId::parse(&hex).map_err(|e| anyhow!("{hex:?}: {e}"))?
            }
        };
        return Ok(RawPlacement::Pin { worker, requires });
    }
    bail!("unsupported review placement {placement:?}")
}

/// Effort policy view for v2 PRs: reads `pr.json`, `delta.diff`, and admitted
/// drafts from `blobs` instead of a hub-local worktree.
pub fn effort_view_v2(core: &Core, e: &Pr, round: i64, drafts: Option<&[Reviewer]>) -> Value {
    let prj: Value = context_blob_text(core, e, "pr.json").and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    let files: Vec<Value> = prj["files"].as_array().into_iter().flatten().filter_map(|f| f["path"].as_str()).map(|p| json!(p)).collect();
    let labels: Vec<Value> = prj["labels"].as_array().into_iter().flatten().filter_map(|l| l["name"].as_str()).map(|p| json!(p)).collect();
    let (a, d) = (e.additions.unwrap_or(0), e.deletions.unwrap_or(0));
    let mut v = json!({
        "repo": e.repo, "pr": e.pr, "title": e.title, "author": e.author, "round": round,
        "additions": a, "deletions": d, "lines": a + d,
        "changed_files": e.changed_files.unwrap_or(files.len() as i64), "files": files, "labels": labels,
    });
    if round > 1
        && let Some(diff) = context_blob_text(core, e, "delta.diff")
    {
        v["delta_lines"] = json!(rounds::delta_lines(&diff));
    }
    if let Some(h) = e.history.iter().rev().find(|h| h["by"] != "you") {
        v["last_verdict"] = h["verdict"].clone();
        v["last_blocking"] = h["blocking"].clone();
        v["last_merge_risk"] = h["merge_risk"].clone();
    }
    if let Some(rs) = drafts {
        let (mut n, mut b) = (0, 0);
        for r in rs {
            if let Some(d) = r.draft_review.as_deref().and_then(|dig| read_blob_text(core, dig)).and_then(|s| serde_json::from_str::<Value>(&s).ok()) {
                n += d["findings"].as_array().map_or(0, Vec::len);
                b += post::blocking_count(&d);
            }
        }
        v["drafted"] = json!(n);
        v["drafted_blocking"] = json!(b);
    }
    if let Some(o) = v.as_object_mut() {
        o.retain(|_, x| !x.is_null());
    }
    v
}

pub fn posting_facts_v2(core: &Core, e: &Pr, draft: &Value) -> Value {
    let mut v = effort_view_v2(core, e, e.round, None);
    let blocking = post::blocking_count(draft);
    let total = draft["findings"].as_array().map_or(0, Vec::len);
    v["verdict"] = json!(match draft["event"].as_str() {
        Some("APPROVE") => "approve",
        Some("REQUEST_CHANGES") => "request_changes",
        _ => "none",
    });
    v["blocking"] = json!(blocking);
    v["non_blocking"] = json!(total - blocking);
    v["findings"] = json!(total);
    if draft["merge_risk"].is_object()
        && let Ok(r) = post::risk_level(&draft["merge_risk"])
    {
        v["merge_risk"] = json!(r);
    }
    v
}

/// Convert any file-path guide (`Read `/path` and follow it.`) into a blob input
/// so remote workers read it from `.tmp/inputs/brief/guide-<slot>.md`.
fn resolve_guide_v2(cfg: &Config, repo: &str, slot: &str, reviewer: Option<&str>, entry: &Value, extra_briefs: &mut Vec<(String, Vec<u8>)>) -> Result<Option<String>> {
    use crate::review::config::GuideSource;
    match cfg.guide_source(repo, slot, reviewer, entry)? {
        None => Ok(None),
        Some(GuideSource::File(path)) => {
            let bytes = std::fs::read(&path).with_context(|| format!("reading guides.{slot} ({})", path.display()))?;
            let file = format!("guide-{slot}.md");
            if !extra_briefs.iter().any(|(n, _)| n == &file) {
                extra_briefs.push((file.clone(), bytes));
            }
            Ok(Some(format!("Read `.tmp/inputs/brief/{file}` and follow it.")))
        }
        Some(GuideSource::Inline(s)) => Ok(Some(s)),
    }
}

fn vars_v2(cfg: &Config, e: &Pr, round: i64, r: Option<&Reviewer>, rs: &[Reviewer], login: &str, extra_briefs: &mut Vec<(String, Vec<u8>)>) -> Result<Vars> {
    let entry = serde_json::to_value(e)?;
    let mut v = Vars::new();
    v.insert("REPO", e.repo.clone());
    v.insert("PR", e.pr.to_string());
    if let Some(t) = &e.title {
        v.insert("TITLE", t.clone());
    }
    if let Some(a) = &e.author {
        v.insert("AUTHOR", a.clone());
    }
    v.insert("LOGIN", login.to_string());
    v.insert("BASE", e.base.clone().unwrap_or_else(|| "main".into()));
    v.insert("ROUND", round.to_string());
    let head = e.round_head.clone().unwrap_or_default();
    v.insert("HEAD_SHORT", short(&head));
    v.insert("HEAD", head);
    v.insert("PREV_ROUND", (round - 1).to_string());
    v.insert("PREV_HEAD", e.reviewed_head.clone().unwrap_or_else(|| "?".into()));
    v.insert("PREV_HEAD_SHORT", e.reviewed_head.as_deref().map(short).unwrap_or_else(|| "?".into()));
    v.insert("CONTEXT", ".tmp/inputs/context".into());
    v.insert("OUT", format!(".tmp/rounds/{round}"));
    v.insert("PORT", rounds::port(r.map_or(1, |r| r.index), e.pr).to_string());
    v.insert("DRAFT_SCHEMA", ".tmp/inputs/brief/review-draft.md".into());
    let notes = cfg.repos.get(&e.repo).map(|r| r.notes.trim().to_string()).unwrap_or_default();
    v.insert(
        "REPO_NOTES",
        if notes.is_empty() { String::new() } else { format!("## Notes for this repo\n\n{}\n", notes.replace("## Standing decisions", "### Standing decisions")) },
    );
    v.insert("N", rs.len().to_string());
    v.insert("PRIMARY", rs.first().map(|r| r.name.clone()).unwrap_or_default());
    let review = match resolve_guide_v2(cfg, &e.repo, "review", r.map(|r| r.name.as_str()), &entry, extra_briefs)? {
        Some(g) => g,
        None => rounds::one_line(&render(&brief("parts/review-default.md"), &v)),
    };
    v.insert("REVIEW_GUIDE", review);
    v.insert("STYLE_GUIDE", resolve_guide_v2(cfg, &e.repo, "style", None, &entry, extra_briefs)?.unwrap_or_else(|| "Write for the PR author, plainly and briefly.".into()));
    let risk = resolve_guide_v2(cfg, &e.repo, "merge_risk", None, &entry, extra_briefs)?;
    v.insert("MERGE_RISK_GUIDE", risk.clone().unwrap_or_default());
    v.insert("CHECK_GUIDE", resolve_guide_v2(cfg, &e.repo, "check", None, &entry, extra_briefs)?.map(|g| format!("## More instructions\n\n{g}\n")).unwrap_or_default());
    v.insert("PREVIEW_CMD", format!("wh review preview {} {}", e.repo, e.pr));
    v.insert("POST_CMD", format!("wh review post {} {}", e.repo, e.pr));
    let names: Vec<String> = rs.iter().map(|r| format!("\"{}\"", r.name)).collect();
    v.insert("FOUND_BY_EXAMPLE", format!("`[{}]`", if names.is_empty() { "\"claude\"".to_string() } else { names.join(", ") }));
    v.insert("THE_REVIEWERS", if rs.len() > 1 { "the reviewers" } else { "the reviewer" }.into());
    let start = if risk.is_some() { render(&brief("parts/merge-risk-start.md"), &v) } else { String::new() };
    let add = if risk.is_some() { render(&brief("parts/merge-risk-add.md"), &v) } else { String::new() };
    // In v2 the publisher posts through effects; the checker never runs `wh review post`.
    let post_step = format!(
        "5. Check that `.tmp/rounds/{round}/review.verified.json` follows the schema and has no first-person text.\n\
         \x20  Write `.tmp/rounds/{round}/checker.md` with the verdict and what you changed from the drafts.\n\
         \x20  Then write `AWAITING_APPROVAL` to `.tmp/status.txt` and stop. Wheelhouse handles preview and posting."
    );
    let parallel = if rs.len() > 1 { render(&brief("parts/parallel.md"), &v).trim().to_string() } else { String::new() };
    v.insert("MERGE_RISK_START", start);
    v.insert("MERGE_RISK_ADD", add);
    v.insert("POST_STEP", post_step);
    v.insert("PARALLEL", parallel);
    Ok(v)
}

fn round_reviewers_v2(e: &Pr, cfg: &Config) -> Vec<Reviewer> {
    if e.state == "reviewing" && !e.round_reviewers.is_empty() {
        let rs = e.round_reviewer_list();
        if !rs.is_empty() {
            return rs;
        }
    }
    cfg.reviewers_for(&e.repo)
        .iter()
        .map(|cr| Reviewer {
            name: cr.name.clone(),
            agent: cr.agent.clone(),
            index: cr.index as i64,
            primary: cr.index == 1,
            pane: Some(rounds::label(e, cfg, if cr.index == 1 { None } else { Some(&cr.name) })),
            ..Default::default()
        })
        .collect()
}

// ---- Prep and start ----

struct TempDir(std::path::PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl std::ops::Deref for TempDir {
    type Target = std::path::Path;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Fetch the PR head and base into the hub's checkout and store the round's
/// context files as blobs (`e.context_blobs`). Creates no worktrees.
pub async fn prep(shared: &Shared, key: &str) -> Result<()> {
    let cfg = super::config(shared)?;
    let mut e = super::get(&shared.lock(), key)?.ok_or_else(|| anyhow!("{key} isn't tracked"))?;
    if e.finished() {
        bail!("{key} is {}", e.state);
    }
    let round = if e.state == "reviewing" { e.round } else { e.round + 1 };
    let configured = cfg.repos.get(&e.repo).ok_or_else(|| anyhow!("{} isn't in the review config", e.repo))?.checkout.clone();
    let checkout = crate::control::bundles::resolve_or_ensure_repo_dir(&e.repo, Some(&configured), &crate::paths::state_dir()).await?;
    let rf = rounds::ref_for(e.pr, round);
    rounds::fetch(&checkout, &e.repo, &[format!("+refs/pull/{}/head:{rf}", e.pr)]).await?;
    let mut base = e.base.clone().unwrap_or_else(|| "main".into());
    if let Err(err) = rounds::fetch(&checkout, &e.repo, &[format!("+refs/heads/{base}:refs/remotes/origin/{base}")]).await {
        say!("review: {key}: fetching {base}: {err:#}");
    }
    let head = rounds::git(&checkout, &["rev-parse", &rf]).await?.trim().to_string();

    let tmp_dir = TempDir(std::env::temp_dir().join(format!("wh-review-ctx-{}", cs::new_id().hex())));
    std::fs::create_dir_all(&*tmp_dir)?;
    github::fetch_context(&e.repo, e.pr, &tmp_dir).await?;
    if let Some(f) = super::links::Facts::from_context(&tmp_dir) {
        match super::links::integrate(shared, key, &f, Some(&tmp_dir)).await {
            Ok(()) => e.integrated_at = Some(now()),
            Err(err) => say!("review: {key}: linking: {err:#}"),
        }
    }
    if let Some(p) = std::fs::read_to_string(tmp_dir.join("pr.json")).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()) {
        if let Some(b) = p["baseRefName"].as_str() {
            if b != base {
                let _ = rounds::fetch(&checkout, &e.repo, &[format!("+refs/heads/{b}:refs/remotes/origin/{b}")]).await;
                base = b.to_string();
            }
            e.base = Some(b.to_string());
        }
        e.additions = p["additions"].as_i64();
        e.deletions = p["deletions"].as_i64();
        e.changed_files = p["changedFiles"].as_i64();
    }
    let base_head = rounds::git(&checkout, &["rev-parse", "--verify", "--quiet", &format!("refs/remotes/origin/{base}")])
        .await
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| GitOid::parse(s).is_ok());

    if round > 1
        && let Some(prev) = rounds::existing_ref(&checkout, e.pr, round - 1).await
    {
        let range = format!("{prev}..{rf}");
        super::write_atomic(&tmp_dir.join("delta.diff"), &rounds::git(&checkout, &["diff", "--no-ext-diff", "--no-textconv", &prev, &rf]).await.unwrap_or_default())?;
        super::write_atomic(&tmp_dir.join("delta-commits.txt"), &rounds::git(&checkout, &["log", "--oneline", &range]).await.unwrap_or_default())?;
    }

    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    for entry in std::fs::read_dir(&*tmp_dir)? {
        let entry = entry?;
        if entry.file_type()?.is_file()
            && let Some(name) = entry.file_name().to_str()
            && let Ok(bytes) = std::fs::read(entry.path())
        {
            entries.push((name.to_string(), bytes));
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let lock = super::lock(shared, key);
    let _g = lock.lock().await;
    let mut core = shared.lock();
    let Some(mut latest) = super::get(&core, key)? else { return Ok(()) };
    if latest.finished() {
        return Ok(());
    }
    let mut ctx_refs = Vec::with_capacity(entries.len());
    for (name, bytes) in entries {
        ctx_refs.push(put_input_blob(&mut core, &name, "context", &bytes)?);
    }
    set_context_inputs(&mut latest, &ctx_refs);
    latest.base = e.base;
    latest.additions = e.additions;
    latest.deletions = e.deletions;
    latest.changed_files = e.changed_files;
    if e.integrated_at.is_some() {
        latest.integrated_at = e.integrated_at;
    }
    latest.worktree = None;
    latest.head = Some(head.clone());
    latest.round_head = Some(head);
    latest.base_head = base_head;
    latest.prepared_round = Some(round);
    super::save(&mut core, &mut latest)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn submit_reviewer_run(
    shared: &Shared,
    cfg: &Config,
    e: &Pr,
    docket: &str,
    r: &Reviewer,
    rs: &[Reviewer],
    round: i64,
    head: &str,
    login: &str,
    supersede: Option<RunId>,
    delta_from: Option<&str>,
) -> Result<RunId> {
    let head_oid = GitOid::parse(head).map_err(|err| anyhow!("invalid round head {head:?}: {err}"))?;
    let base_oid = e.base_head.as_deref().and_then(|b| GitOid::parse(b).ok());
    let mut extra_briefs: Vec<(String, Vec<u8>)> = Vec::new();
    let mut v = vars_v2(cfg, e, round, Some(r), rs, login, &mut extra_briefs)?;
    if let Some(from) = delta_from {
        v.insert("MOVED_FROM", from.to_string());
        v.insert("MOVED_FROM_SHORT", short(from));
    }
    let ground_rules = render(&brief("ground-rules.md"), &v);
    let task_tpl = if delta_from.is_some() {
        "delta.md"
    } else if round == 1 {
        "round-1.md"
    } else {
        "round-n.md"
    };
    let task_md = render(&brief(task_tpl), &v);
    let schema_md = brief("review-draft.md");
    let brief_name = format!("{}.md", r.name);

    let extra_args = cfg.reviewer_for(&e.repo, &r.name).map(|c| c.extra_args.clone()).unwrap_or_default();
    let title = format!("wheelhouse review {}{}", e.key(), if r.primary { String::new() } else { format!(" {}", r.name) });
    let argv = agentcli::dispatched_reviewer(cfg, &r.agent, &extra_args, r.effort.as_deref(), &title);
    let pane_label = r.pane.clone().unwrap_or_else(|| rounds::label(e, cfg, if r.primary { None } else { Some(&r.name) }));

    let (inputs, placement) = {
        let mut core = shared.lock();
        let mut inputs = context_inputs(e);
        inputs.push(put_input_blob(&mut core, "ground-rules.md", "brief", ground_rules.as_bytes())?);
        inputs.push(put_input_blob(&mut core, &brief_name, "brief", task_md.as_bytes())?);
        inputs.push(put_input_blob(&mut core, "review-draft.md", "brief", schema_md.as_bytes())?);
        for (name, bytes) in &extra_briefs {
            inputs.push(put_input_blob(&mut core, name, "brief", bytes)?);
        }
        if r.agent == "pi" {
            inputs.push(put_input_blob(&mut core, "pi-wall.ts", "brief", agentcli::pi_wall_source().as_bytes())?);
        }
        let repo_cfg = cfg.repos.get(&e.repo).ok_or_else(|| anyhow!("{} isn't in the review config", e.repo))?;
        let placement = resolve_placement_str(&core, repo_cfg.effective_reviewer_placement(), &repo_cfg.requires)?;
        (inputs, placement)
    };

    let draft_spec = ResultSpec {
        name: "draft".into(),
        files: vec![format!(".tmp/rounds/{round}/review.json"), format!(".tmp/rounds/{round}/report.md")],
        marker: Marker { file: ".tmp/status.txt".into(), prefix: "READY_TO_POST".into() },
        required: true,
        bundle: false,
    };

    let prompt_text = REVIEWER_PROMPT_V2.replace("{name}", &r.name);
    let req = RunRequest {
        v: SPEC_VERSION,
        request_id: RequestId(cs::new_id()),
        spec: RawRunSpec {
            v: SPEC_VERSION,
            target: RawTarget::Docket { docket: docket.to_string() },
            role: RoleSpec {
                kind: RoleKind::Reviewer,
                instance: Some(format!("review:{}/r{round}/{}", e.key(), r.name)),
                label: Some(format!("{} reviewer", r.name)),
                round: u32::try_from(round).ok(),
            },
            agent: RawAgent { app: agent_app_name(&r.agent), model: None, effort: r.effort.clone() },
            prompt: Some(PromptSpec { text: prompt_text, images: Vec::new() }),
            workspace: WorkspaceSpec::Git { repo: e.repo.clone(), base: base_oid, head: head_oid, mode: IsolationMode::Blind, lineage: None }.into(),
            placement: Some(placement),
            resources: Some(Resources { slots: 1 }),
            priority: Some(Priority::Normal),
            title: None,
        },
        supersede,
        requires: BTreeSet::new(),
    };
    let policy = PolicyInput {
        launch: LaunchInput::Argv(argv),
        deliver_after_ready: true,
        session_label: super::session_name(),
        place: Place::Tab,
        label: Some(pane_label),
        inputs,
        results: vec![draft_spec],
        features: review_features(),
        unset: launch_unset(),
        env: agentcli::dispatched_reviewer_env(&r.agent),
        disable_codex_mcp: !matches!(r.agent.as_str(), "claude" | "agy" | "pi"),
    };
    let accepted = dispatch::submit(shared, &Submitter::Controller(ControllerKind::Review), req, Origin::Review, policy)
        .map_err(|err| anyhow!("submitting {} reviewer run: {} ({:?})", r.name, err.message, err.code))?;
    Ok(accepted.run)
}

#[cfg(test)]
type StartSaveHook = Box<dyn FnOnce() + Send>;

#[cfg(test)]
type StartSaveHookMap = std::collections::HashMap<String, StartSaveHook>;

#[cfg(test)]
fn before_start_save_hooks() -> &'static std::sync::Mutex<StartSaveHookMap> {
    static H: std::sync::OnceLock<std::sync::Mutex<StartSaveHookMap>> = std::sync::OnceLock::new();
    H.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

#[cfg(test)]
struct StartSaveHookGuard {
    key: String,
}

#[cfg(test)]
impl Drop for StartSaveHookGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = before_start_save_hooks().lock() {
            map.remove(&self.key);
        }
    }
}

#[cfg(test)]
#[must_use]
fn set_before_start_save_hook(key: &str, f: impl FnOnce() + Send + 'static) -> StartSaveHookGuard {
    before_start_save_hooks().lock().unwrap().insert(key.to_string(), Box::new(f));
    StartSaveHookGuard { key: key.to_string() }
}

#[cfg(test)]
fn run_before_start_save_hook(key: &str) {
    let hook = before_start_save_hooks().lock().unwrap().remove(key);
    if let Some(f) = hook {
        f();
    }
}

/// Start a v2 round by submitting one blind reviewer run per configured
/// reviewer through the dispatcher.
pub async fn start(shared: &Shared, key: &str) -> Result<()> {
    let cfg = super::config(shared)?;
    let (mut e, docket) = {
        let core = shared.lock();
        // Do not start a new v2 round on a linked hub.
        if !crate::control::role::intake(&core) {
            let msg = crate::control::role::linked_refusal(&core).unwrap_or_else(|| "Review and Build cannot take new work on a linked hub".into());
            bail!("{msg}");
        }
        let e = super::get(&core, key)?.ok_or_else(|| anyhow!("{key} isn't tracked"))?;
        let d = super::docket_of(&core, key).ok_or_else(|| anyhow!("{key} has no docket"))?;
        (e, d)
    };
    if e.state != "queued" {
        bail!("{key} is {}, not queued", e.state);
    }
    let round = e.round + 1;
    let head = e.round_head.clone().ok_or_else(|| anyhow!("{key}: prep round {round} first"))?;
    if e.prepared_round != Some(round) {
        bail!("{key}: prep round {round} first");
    }
    let login = github::login().await?;
    let mut rs = round_reviewers_v2(&e, &cfg);
    let view = effort_view_v2(&shared.lock(), &e, round, None);
    for r in rs.iter_mut() {
        r.effort = cfg.effort(&e.repo, "review", &view, Some(&r.name))?;
    }
    e.checker_effort = None;
    e.checker_agent = None;

    let snapshot = rs.clone();
    let mut submitted: Vec<RunId> = Vec::new();
    let mut failure: Option<anyhow::Error> = None;
    for r in rs.iter_mut() {
        match submit_reviewer_run(shared, &cfg, &e, &docket, r, &snapshot, round, &head, &login, None, None) {
            Ok(run_id) => {
                r.run = Some(run_id.hex());
                r.head = Some(head.clone());
                r.awaits = None;
                r.steered_from = None;
                r.draft_version = None;
                r.draft_review = None;
                r.draft_report = None;
                r.draft_head = None;
                r.refresh_sent_head = None;
                r.refresh_delivered_head = None;
                r.missing_draft = false;
                submitted.push(run_id);
            }
            Err(err) => {
                failure = Some(err);
                break;
            }
        }
    }
    if let Some(err) = failure {
        for run_id in submitted {
            cancel_run(shared, run_id, "round start failed");
        }
        return Err(err);
    }

    for r in &rs {
        e.reviewers.insert(r.name.clone(), r.clone());
    }
    rules::mark_started(&mut e, &head, &now());
    e.round_reviewers = rs.iter().map(|r| r.name.clone()).collect();
    e.reviewers_total = Some(rs.len() as i64);
    e.reviewers_done = Some(0);
    e.reviewer = rs.first().map(|r| r.agent.clone());
    e.pane = rs.first().and_then(|r| r.pane.clone());
    e.phase = Some("reviewer".into());
    e.checker_run = None;
    e.checker_pane = None;
    e.checker_block = None;
    e.review_effect = None;
    e.reply_effects.clear();
    e.prior_check = None;
    e.prior_check_blob = None;
    e.start_error = None;
    e.start_failed_epoch = None;
    let effort: serde_json::Map<String, Value> = rs.iter().map(|r| (r.name.clone(), json!(r.effort))).collect();
    let note = format!(
        "{} reviewer{}: {}",
        rs.len(),
        if rs.len() == 1 { "" } else { "s" },
        rs.iter().map(|r| format!("{}{}", r.name, r.effort.as_deref().map(|x| format!(" ({x})")).unwrap_or_default())).collect::<Vec<_>>().join(", ")
    );
    #[cfg(test)]
    run_before_start_save_hook(key);
    let (cancel_err, event_err): (Option<(&'static str, anyhow::Error)>, Option<anyhow::Error>) = {
        let mut core = shared.lock();
        // Re-check `role::intake` under the hub lock in the same
        // critical section as saving the live v2 round.
        if !crate::control::role::intake(&core) {
            let msg = crate::control::role::linked_refusal(&core).unwrap_or_else(|| "Review and Build cannot take new work on a linked hub".into());
            (Some(("control plane changed", anyhow!("{msg}"))), None)
        } else if let Err(err) = super::save(&mut core, &mut e) {
            (Some(("round start failed", err)), None)
        } else {
            // Once `save` succeeded, the PR is saved as reviewing with these
            // runs, so an `event("started")` failure must not cancel them.
            let ev = super::event(&mut core, &e, "started", json!({ "round": round, "head": head, "note": note, "effort": effort }), &Who::Hub).err();
            (None, ev)
        }
    };
    if let Some((why, err)) = cancel_err {
        for run_id in submitted {
            cancel_run(shared, run_id, why);
        }
        return Err(err);
    }
    if let Some(err) = event_err {
        return Err(err);
    }
    Ok(())
}

// ---- Run lifecycle helpers ----

pub(crate) fn finish_run(shared: &Shared, run_id: RunId) {
    match dispatch::finish(shared, &Submitter::Controller(ControllerKind::Review), run_id) {
        Ok(_) => {}
        Err(e) if matches!(e.code, ErrorCode::AlreadyEnded | ErrorCode::InvalidState | ErrorCode::NotFound) => {}
        Err(e) => say!("review: finish {}: {} ({:?})", run_id.short(), e.message, e.code),
    }
}

pub(crate) fn cancel_run(shared: &Shared, run_id: RunId, reason: &str) {
    let req = Cancel::plain(CancelPane::Close, Some(reason.to_string()));
    match dispatch::cancel(shared, &Submitter::Controller(ControllerKind::Review), run_id, req) {
        Ok(_) => {}
        Err(e) if matches!(e.code, ErrorCode::AlreadyEnded | ErrorCode::NotFound) => {}
        Err(e) => say!("review: cancel {}: {} ({:?})", run_id.short(), e.message, e.code),
    }
}

fn find_file_digest<'a>(files: &'a [crate::execution::wire::FileRef], suffix: &str) -> Option<&'a str> {
    files.iter().find(|f| f.path.ends_with(suffix)).map(|f| f.digest.as_str())
}

// ---- Reviewer progress and partial drafts ----

#[derive(Debug, Default)]
pub struct ProgressV2 {
    pub done: i64,
    pub total: i64,
    pub ready: bool,
    pub missing_draft: Vec<String>,
    pub dirty: bool,
}

/// Inspect admitted `draft` results and `RunState` for every reviewer in the
/// round. Never reads a worktree on disk.
pub fn progress(shared: &Shared, e: &mut Pr) -> Result<ProgressV2> {
    let names = e.round_reviewers.clone();
    let mut p = ProgressV2 { total: names.len() as i64, ..Default::default() };
    let core = shared.lock();
    let c = core.store.conn();
    for name in &names {
        let Some(r) = e.reviewers.get_mut(name) else { continue };
        let Some(run_id) = r.run.as_deref().and_then(|s| RunId::parse(s).ok()) else { continue };
        let res = results::latest_admitted(c, run_id, "draft")?;
        if let Some(res) = res
            && rounds::ready_for(&res.marker, r)
        {
            let rev_dig = find_file_digest(&res.files, "review.json").map(str::to_string);
            let rep_dig = find_file_digest(&res.files, "report.md").map(str::to_string);
            if r.draft_version != Some(res.version) || r.draft_review != rev_dig || r.draft_report != rep_dig || r.missing_draft {
                r.draft_version = Some(res.version);
                r.draft_review = rev_dig;
                r.draft_report = rep_dig;
                r.draft_head = r.head.clone();
                r.missing_draft = false;
                p.dirty = true;
            }
            p.done += 1;
        } else if let Some(run) = cs::run(c, run_id)?
            && run.status == RunStatus::Ended
        {
            if !r.missing_draft {
                r.missing_draft = true;
                p.dirty = true;
            }
            p.missing_draft.push(r.name.clone());
        }
    }
    p.ready = p.total > 0 && p.done == p.total;
    Ok(p)
}

/// Retry one reviewer whose v2 run ended without an admitted draft.
pub async fn retry_reviewer(shared: &Shared, key: &str, reviewer_name: &str) -> Result<RunId> {
    let cfg = super::config(shared)?;
    let (mut e, docket) = {
        let core = shared.lock();
        let e = super::get(&core, key)?.ok_or_else(|| anyhow!("{key} isn't tracked"))?;
        let d = super::docket_of(&core, key).ok_or_else(|| anyhow!("{key} has no docket"))?;
        (e, d)
    };
    if !e.is_v2() || e.state != "reviewing" {
        bail!("{key} has no fleet round in progress");
    }
    let head = e.round_head.clone().ok_or_else(|| anyhow!("{key} has no round head"))?;
    let round = e.round;
    let rs = e.round_reviewer_list();
    let Some(mut r) = e.reviewers.get(reviewer_name).cloned() else {
        bail!("{key} has no reviewer named {reviewer_name}");
    };
    let instance = format!("review:{}/r{round}/{}", e.key(), r.name);
    let old_run = cs::run_holding(shared.lock().store.conn(), &instance)?.map(|row| row.run_id);
    let login = github::login().await?;
    let run_id = submit_reviewer_run(shared, &cfg, &e, &docket, &r, &rs, round, &head, &login, old_run, None)?;
    r.run = Some(run_id.hex());
    r.head = Some(head.clone());
    r.awaits = None;
    r.draft_version = None;
    r.draft_review = None;
    r.draft_report = None;
    r.draft_head = None;
    r.refresh_sent_head = None;
    r.refresh_delivered_head = None;
    r.missing_draft = false;
    e.reviewers.insert(r.name.clone(), r);
    let mut core = shared.lock();
    super::save(&mut core, &mut e)?;
    core.review.check_now.notify_one();
    Ok(run_id)
}

/// Start the checker immediately with whatever drafts have been admitted (the
/// "Check now" action for partial drafts).
pub async fn check_now(shared: &Shared, key: &str) -> Result<()> {
    start_checker_inner(shared, key, true).await
}

/// Route entry point for `POST /api/review/retry`: retries the named
/// reviewer (or the first missing-draft reviewer, or the checker when in phase
/// `checking`).
pub async fn retry_action(shared: &Shared, key: &str, reviewer: Option<&str>) -> Result<Value> {
    let e = super::get(&shared.lock(), key)?.ok_or_else(|| anyhow!("{key} isn't tracked"))?;
    if !e.is_v2() || e.state != "reviewing" {
        bail!("{key} has no fleet round in progress");
    }
    let target = reviewer.map(str::trim).filter(|s| !s.is_empty());
    if target == Some("checker") || (target.is_none() && e.phase() == "checking") {
        start_checker_inner(shared, key, true).await?;
        let run = super::get(&shared.lock(), key)?.and_then(|p| p.checker_run);
        return Ok(json!({ "ok": true, "role": "checker", "run": run }));
    }
    let name = match target {
        Some(n) => n.to_string(),
        None => e.round_reviewer_list().into_iter().find(|r| r.missing_draft).map(|r| r.name).ok_or_else(|| anyhow!("name the reviewer to retry for {key}"))?,
    };
    let run_id = retry_reviewer(shared, key, &name).await?;
    Ok(json!({ "ok": true, "reviewer": name, "run": run_id.hex() }))
}

/// Route entry point for `POST /api/review/check` with a PR key.
pub async fn check_now_action(shared: &Shared, key: &str) -> Result<Value> {
    check_now(shared, key).await?;
    let run = super::get(&shared.lock(), key)?.and_then(|p| p.checker_run);
    Ok(json!({ "ok": true, "phase": "checking", "checker_run": run }))
}

// ---- Checker ----

/// Start the fresh v2 checker run (`IsolationMode::Isolated`) with admitted
/// drafts materialized under `.tmp/inputs/draft/`.
pub async fn start_checker(shared: &Shared, key: &str) -> Result<()> {
    start_checker_inner(shared, key, false).await
}

async fn start_checker_inner(shared: &Shared, key: &str, allow_partial: bool) -> Result<()> {
    let cfg = super::config(shared)?;
    let (mut e, docket, mode) = {
        let core = shared.lock();
        let e = super::get(&core, key)?.ok_or_else(|| anyhow!("{key} isn't tracked"))?;
        let d = super::docket_of(&core, key).ok_or_else(|| anyhow!("{key} has no docket"))?;
        let mode = super::post_mode(&core, &cfg, Some(&e.repo));
        (e, d, mode)
    };
    let round = e.round;
    let head = e.round_head.clone().ok_or_else(|| anyhow!("{key} has no round head"))?;
    let head_oid = GitOid::parse(&head).map_err(|err| anyhow!("invalid round head {head:?}: {err}"))?;
    let base_oid = e.base_head.as_deref().and_then(|b| GitOid::parse(b).ok());
    let rs = e.round_reviewer_list();

    // Finish live reviewer runs whose drafts are admitted.
    for r in &rs {
        if r.draft_review.is_some()
            && let Some(run_id) = r.run.as_deref().and_then(|s| RunId::parse(s).ok())
        {
            finish_run(shared, run_id);
        }
    }

    let admitted: Vec<Reviewer> = rs.iter().filter(|r| r.draft_review.is_some()).cloned().collect();
    if admitted.is_empty() {
        bail!("{key}: no admitted drafts to check");
    }
    if !allow_partial && admitted.len() < rs.len() {
        bail!("{key}: only {} of {} drafts admitted", admitted.len(), rs.len());
    }

    let view = effort_view_v2(&shared.lock(), &e, round, Some(&admitted));
    e.checker_effort = cfg.effort(&e.repo, "check", &view, None)?;
    let login = github::login().await?;
    let mut extra_briefs: Vec<(String, Vec<u8>)> = Vec::new();
    let mut v = vars_v2(&cfg, &e, round, None, &admitted, &login, &mut extra_briefs)?;

    let program = |a: &str| agentcli::dispatched_program(&cfg, a);
    if admitted.len() <= 1 {
        let r = &admitted[0];
        v.insert(
            "DRAFTS",
            format!(
                "Reviewer `{}` ({}) reviewed head {head} and drafted `.tmp/inputs/draft/{}-review.json` and `.tmp/inputs/draft/{}-report.md`.",
                r.name,
                program(&r.agent),
                r.name,
                r.name
            ),
        );
        v.insert("DRAFT_FILES", format!("`.tmp/inputs/draft/{}-review.json`, `.tmp/inputs/draft/{}-report.md`", r.name, r.name));
        v.insert("MERGE_DRAFTS", String::new());
    } else {
        let mut d = format!("{} reviewers reviewed head {head}, each blind in its own clone, and each drafted a review:\n\n", admitted.len());
        for r in &admitted {
            d.push_str(&format!("- `{}` ({}): `.tmp/inputs/draft/{}-review.json` and `.tmp/inputs/draft/{}-report.md`.\n", r.name, program(&r.agent), r.name, r.name));
        }
        v.insert("DRAFTS", d.trim_end().to_string());
        v.insert("DRAFT_FILES", "each draft and report under `.tmp/inputs/draft/` above".into());
        let md = render(&brief("parts/merge-drafts.md"), &v).replace(&format!("`{}/review.json`", v["OUT"]), &format!("`.tmp/inputs/draft/{}-review.json`", admitted[0].name));
        v.insert("MERGE_DRAFTS", md);
    }
    if let Some(note) = push_note_v2(&e, &admitted, &head, &v) {
        let drafts = v.get("DRAFTS").cloned().unwrap_or_default();
        v.insert("DRAFTS", format!("{drafts}\n\n{note}"));
    }

    let check_md = render(&brief("check.md"), &v);
    let ground_rules = render(&brief("ground-rules.md"), &v);
    let schema_md = brief("review-draft.md");
    let merge_risk_md = cfg.merge_risk_enabled(&e.repo, &serde_json::to_value(&e)?).then(|| render(&brief("merge-risk.md"), &v));

    let checker_agent = cfg.checker_for(&e.repo);
    let (inputs, placement, prev_checker) = {
        let mut core = shared.lock();
        let mut inputs = context_inputs(&e);
        inputs.push(put_input_blob(&mut core, "ground-rules.md", "brief", ground_rules.as_bytes())?);
        inputs.push(put_input_blob(&mut core, "check.md", "brief", check_md.as_bytes())?);
        inputs.push(put_input_blob(&mut core, "review-draft.md", "brief", schema_md.as_bytes())?);
        if let Some(mr) = &merge_risk_md {
            inputs.push(put_input_blob(&mut core, "merge-risk.md", "brief", mr.as_bytes())?);
        }
        for (name, bytes) in &extra_briefs {
            inputs.push(put_input_blob(&mut core, name, "brief", bytes)?);
        }
        if checker_agent == "pi" {
            inputs.push(put_input_blob(&mut core, "pi-wall.ts", "brief", agentcli::pi_wall_source().as_bytes())?);
        }
        // Admitted drafts as `purpose = "draft"`.
        for r in &admitted {
            if let Some(rev_str) = &r.draft_review
                && let Ok(dig) = Digest::parse(rev_str)
                && let Some(bytes) = read_blob_bytes(&core, dig.as_str())
            {
                inputs.push(InputRef { digest: dig, bytes: bytes.len() as u64, name: format!("{}-review.json", r.name), purpose: "draft".into() });
            }
            if let Some(rep_str) = &r.draft_report
                && let Ok(dig) = Digest::parse(rep_str)
                && let Some(bytes) = read_blob_bytes(&core, dig.as_str())
            {
                inputs.push(InputRef { digest: dig, bytes: bytes.len() as u64, name: format!("{}-report.md", r.name), purpose: "draft".into() });
            }
        }
        if let Some(prior_str) = &e.prior_check_blob
            && let Ok(dig) = Digest::parse(prior_str)
            && let Some(bytes) = read_blob_bytes(&core, dig.as_str())
        {
            let prior_name = e.prior_check.clone().unwrap_or_else(|| "review.verified-prior.json".into());
            inputs.push(InputRef { digest: dig, bytes: bytes.len() as u64, name: prior_name, purpose: "draft".into() });
        }
        let repo_cfg = cfg.repos.get(&e.repo).ok_or_else(|| anyhow!("{} isn't in the review config", e.repo))?;
        let placement = resolve_placement_str(&core, repo_cfg.effective_checker_placement(), &repo_cfg.requires)?;
        let instance = format!("review:{}/r{round}/check", e.key());
        let prev = cs::run_holding(core.store.conn(), &instance)?.map(|row| row.run_id);
        (inputs, placement, prev)
    };

    let check_label = rounds::label(&e, &cfg, Some("check"));
    let title = format!("wheelhouse review {} round {round} check", e.key());
    let argv = agentcli::dispatched_checker(&cfg, &e.repo, e.checker_effort.as_deref(), &title);
    let verified_spec = ResultSpec {
        name: "verified".into(),
        files: vec![format!(".tmp/rounds/{round}/review.verified.json")],
        marker: Marker { file: ".tmp/status.txt".into(), prefix: "AWAITING_APPROVAL".into() },
        required: true,
        bundle: false,
    };

    let req = RunRequest {
        v: SPEC_VERSION,
        request_id: RequestId(cs::new_id()),
        spec: RawRunSpec {
            v: SPEC_VERSION,
            target: RawTarget::Docket { docket },
            role: RoleSpec {
                kind: RoleKind::Checker,
                instance: Some(format!("review:{}/r{round}/check", e.key())),
                label: Some("checker".into()),
                round: u32::try_from(round).ok(),
            },
            agent: RawAgent { app: agent_app_name(checker_agent), model: None, effort: e.checker_effort.clone() },
            prompt: Some(PromptSpec { text: CHECKER_PROMPT_V2.into(), images: Vec::new() }),
            workspace: WorkspaceSpec::Git { repo: e.repo.clone(), base: base_oid, head: head_oid, mode: IsolationMode::Isolated, lineage: None }.into(),
            placement: Some(placement),
            resources: Some(Resources { slots: 1 }),
            priority: Some(Priority::Normal),
            title: None,
        },
        supersede: prev_checker,
        requires: BTreeSet::new(),
    };
    let policy = PolicyInput {
        launch: LaunchInput::Argv(argv),
        deliver_after_ready: true,
        session_label: super::session_name(),
        place: Place::Tab,
        label: Some(check_label.clone()),
        inputs,
        results: vec![verified_spec],
        features: review_features(),
        unset: launch_unset(),
        env: agentcli::dispatched_checker_env(checker_agent),
        disable_codex_mcp: !matches!(checker_agent, "claude" | "agy" | "pi"),
    };
    let accepted = dispatch::submit(shared, &Submitter::Controller(ControllerKind::Review), req, Origin::Review, policy)
        .map_err(|err| anyhow!("submitting checker run: {} ({:?})", err.message, err.code))?;

    e.checker_run = Some(accepted.run.hex());
    e.checker_agent = Some(checker_agent.to_string());
    e.checker_post = Some(mode.to_string());
    e.checker_pane = Some(check_label);
    e.checker_block = None;
    e.post_decision = None;
    e.phase = Some("checking".into());
    e.reviewers_done = Some(admitted.len() as i64);
    let mut core = shared.lock();
    super::save(&mut core, &mut e)?;
    super::event(&mut core, &e, "checking", json!({ "round": round, "head": head, "effort": e.checker_effort }), &Who::Hub)?;
    Ok(())
}

fn push_note_v2(e: &Pr, rs: &[Reviewer], head: &str, v: &Vars) -> Option<String> {
    let ctx = ".tmp/inputs/context";
    let behind: Vec<&Reviewer> = rs.iter().filter(|r| r.draft_head.as_deref().or(r.head.as_deref()).is_some_and(|h| h != head)).collect();
    let prior = e
        .prior_check
        .as_deref()
        .map(|p| {
            format!("A checker had already checked the drafts before the head moved: `.tmp/inputs/draft/{p}`. Start from it, but check each finding again at {}.", short(head))
        })
        .unwrap_or_default();
    if behind.is_empty() {
        return (!prior.is_empty()).then_some(prior);
    }
    let mut heads = String::new();
    for r in behind {
        let f = short(r.draft_head.as_deref().or(r.head.as_deref()).unwrap_or_default());
        heads.push_str(&format!("- `{}`'s draft is of {f}: what's new since is `{ctx}/push-{f}.diff`, its commits `{ctx}/push-{f}-commits.txt`.\n", r.name));
    }
    let mut v = v.clone();
    v.insert("PUSH_HEADS", heads.trim_end().to_string());
    v.insert("PRIOR_CHECK", prior);
    Some(render(&brief("parts/push-check.md"), &v).trim_end().to_string())
}

// ---- Mid-round head moves, Refresh, and checker-only refresh ----

/// Invalidate every still-open (`Proposed` or `Authorized`) `review_post`
/// for `e`'s current round. Child replies of those invalidated posts
/// cascade via `effects::invalidate_at`, while pending
/// replies of a `Confirmed` review are left alone so the posted review keeps
/// its replies. Propagates commit errors and bails before invalidating
/// anything if any `review_post` of the round is `Sending` or `Unknown`.
fn invalidate_open_effects(core: &mut Core, e: &mut Pr, why: ReasonCode) -> Result<()> {
    if e.round <= 0 {
        return Ok(());
    }
    let posts = round_post_effects(core.store.conn(), &e.repo, e.pr, e.round)?;
    for row in &posts {
        if matches!(row.state, EffectState::Sending | EffectState::Unknown) {
            bail!("round {}'s review post ({}) is {:?}; wait for it to settle or resolve it", e.round, row.effect_id.short(), row.state);
        }
    }
    let open_posts: Vec<EffectId> = posts.iter().filter(|r| matches!(r.state, EffectState::Proposed | EffectState::Authorized)).map(|r| r.effect_id).collect();
    if open_posts.is_empty() {
        return Ok(());
    }
    let at = core.clock.wall();
    core.commit(&[Who::Hub, Who::Owner], |tx, s| {
        for eid in &open_posts {
            effects::invalidate_at(tx, s, *eid, why, &at)?;
        }
        Ok(())
    })?;
    Ok(())
}

/// Stand down the v2 checker when the head moves: check and invalidate any
/// un-sent review effect first (bailing before touching the checker if an
/// effect is `Sending` or `Unknown`), then cancel the live checker run and keep
/// any admitted verified draft blob for the next checker to start from.
fn stand_down(shared: &Shared, e: &mut Pr, old: &str) -> Result<()> {
    {
        let mut core = shared.lock();
        invalidate_open_effects(&mut core, e, ReasonCode::HeadMoved)?;
    }
    if let Some(run_id) = e.checker_run.as_deref().and_then(|s| RunId::parse(s).ok()) {
        // Save any admitted verified result blob before standing down.
        let verified_dig = {
            let core = shared.lock();
            results::latest_admitted(core.store.conn(), run_id, "verified")?.and_then(|res| find_file_digest(&res.files, "review.verified.json").map(str::to_string))
        };
        if let Some(dig) = verified_dig {
            e.prior_check = Some(format!("review.verified-{}.json", short(old)));
            e.prior_check_blob = Some(dig);
        }
        cancel_run(shared, run_id, "head moved");
    }
    e.checker_run = None;
    e.checker_pane = None;
    e.checker_block = None;
    e.review_effect = None;
    e.reply_effects.clear();
    e.phase = Some("reviewer".into());
    Ok(())
}

/// Follow a head move mid-round on a v2 PR: stands down the checker,
/// refreshes context blobs, handles base-merge repoint, checker-only refresh,
/// or reviewer deltas via `Command::Refresh` + `Deliver`.
pub async fn follow_head(shared: &Shared, key: &str) -> Result<&'static str> {
    let cfg = super::config(shared)?;
    let (old, phase, configured_checkout, repo) = {
        let lock = super::lock(shared, key);
        let _g = lock.lock().await;
        let mut e = super::get(&shared.lock(), key)?.ok_or_else(|| anyhow!("{key} isn't tracked"))?;
        let old = e.round_head.clone().unwrap_or_default();
        let phase = e.phase().to_string();
        let checkout = cfg.repos.get(&e.repo).map(|r| r.checkout.clone()).ok_or_else(|| anyhow!("{} isn't in the review config", e.repo))?;
        let repo = e.repo.clone();
        if phase != "reviewer" {
            stand_down(shared, &mut e, &old)?;
        }
        for n in e.round_reviewers.clone() {
            if let Some(r) = e.reviewers.get_mut(&n)
                && r.head.is_none()
            {
                r.head = Some(old.clone());
            }
        }
        super::save(&mut shared.lock(), &mut e)?;
        (old, phase, checkout, repo)
    };

    // `prep`, `pr_diff`, and `write_push_blobs` run outside `review::lock`.
    prep(shared, key).await?;
    let checkout = crate::control::bundles::resolve_or_ensure_repo_dir(&repo, Some(&configured_checkout), &crate::paths::state_dir()).await?;
    let mut e = super::get(&shared.lock(), key)?.ok_or_else(|| anyhow!("{key} isn't tracked"))?;
    let head = e.round_head.clone().unwrap_or_default();
    let base = e.base.clone().unwrap_or_else(|| "main".into());
    let same = match (rounds::pr_diff(&checkout, &base, &old).await, rounds::pr_diff(&checkout, &base, &head).await) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    let rs = e.round_reviewer_list();
    let mut froms: Vec<String> = rs.iter().filter_map(|r| r.head.clone()).filter(|h| *h != head).collect();
    froms.sort();
    froms.dedup();
    let mut push = json!({});
    for f in &froms {
        match write_push_blobs(shared, &mut e, &checkout, &base, f, &head).await {
            Ok(p) if push["push_lines"].as_i64().is_none_or(|n| p["push_lines"].as_i64().unwrap_or(0) > n) => push = p,
            Ok(_) => {}
            Err(err) => say!("review: {key}: what's new since {}: {err:#}", short(f)),
        }
    }
    let extra_ctx = e.context_blobs.clone();
    let lock = super::lock(shared, key);
    let _g = lock.lock().await;
    let Some(mut e) = super::get(&shared.lock(), key)? else { return Ok("delta") };
    e.context_blobs = extra_ctx;
    let mut data = json!({ "round": e.round, "head": head, "from": old, "phase": phase });
    if same {
        for n in e.round_reviewers.clone() {
            if let Some(r) = e.reviewers.get_mut(&n) {
                if r.head.as_deref() == Some(old.as_str()) {
                    r.head = Some(head.clone());
                }
                if r.draft_head.as_deref() == Some(old.as_str()) {
                    r.draft_head = Some(head.clone());
                }
            }
        }
        let mut core = shared.lock();
        super::save(&mut core, &mut e)?;
        super::event(&mut core, &e, "repointed", data, &Who::Hub)?;
        return Ok("repointed");
    }
    let mut view = effort_view_v2(&shared.lock(), &e, e.round, None);
    if let (Some(v), Some(p)) = (view.as_object_mut(), push.as_object()) {
        v.extend(p.clone());
        v.insert("phase".into(), json!(phase));
    }
    let (who, why) = cfg.on_push(&e.repo, &view);
    data["why"] = json!(why);
    data["push_lines"] = push["push_lines"].clone();
    if who == OnPush::Checker {
        e.checker_follows = true;
        let mut core = shared.lock();
        super::save(&mut core, &mut e)?;
        super::event(&mut core, &e, "to-checker", data, &Who::Hub)?;
        return Ok("to-checker");
    }
    e.checker_follows = false;
    {
        let mut core = shared.lock();
        super::save(&mut core, &mut e)?;
        super::event(&mut core, &e, "delta", data, &Who::Hub)?;
    }
    send_deltas(shared, key).await?;
    Ok("delta")
}

async fn write_push_blobs(shared: &Shared, e: &mut Pr, checkout: &std::path::Path, base: &str, from: &str, to: &str) -> Result<Value> {
    let diff = rounds::git(checkout, &["diff", "--no-ext-diff", "--no-textconv", from, to]).await?;
    let commits = rounds::git(checkout, &["log", "--oneline", &format!("{from}..{to}")]).await.unwrap_or_default();
    let f7 = short(from);
    {
        let mut core = shared.lock();
        let diff_ref = put_input_blob(&mut core, &format!("push-{f7}.diff"), "context", diff.as_bytes())?;
        let com_ref = put_input_blob(&mut core, &format!("push-{f7}-commits.txt"), "context", commits.as_bytes())?;
        upsert_context_input(e, diff_ref);
        upsert_context_input(e, com_ref);
    }
    let mut own = rounds::diff_paths(&rounds::pr_diff(checkout, base, to).await.unwrap_or_default());
    own.extend(rounds::diff_paths(&rounds::pr_diff(checkout, base, from).await.unwrap_or_default()));
    let mine = rounds::diff_within(&diff, &own);
    Ok(json!({
        "push_lines": rounds::delta_lines(&mine),
        "push_files": rounds::diff_paths(&mine).into_iter().collect::<Vec<_>>(),
        "push_commits": commits.lines().filter(|l| !l.trim().is_empty()).count(),
    }))
}

/// Send mid-round deltas to v2 reviewers:
/// - Live bound reviewer: queue `Command::Refresh` to `refs/wh/round-head`;
///   once `EventBody::Refreshed { head }` is admitted, deliver the delta
///   message via `control::bindings::deliver`.
/// - Ended or unbound reviewer: supersede with a fresh reviewer run at the new
///   head (M4r1 notes).
pub async fn send_deltas(shared: &Shared, key: &str) -> Result<()> {
    let cfg = super::config(shared)?;
    let (mut e, docket) = {
        let core = shared.lock();
        let e = super::get(&core, key)?.ok_or_else(|| anyhow!("{key} isn't tracked"))?;
        let d = super::docket_of(&core, key).unwrap_or_default();
        (e, d)
    };
    if e.state != "reviewing" || e.phase() != "reviewer" || e.checker_follows {
        return Ok(());
    }
    let Some(head) = e.round_head.clone() else { return Ok(()) };
    let head_oid = GitOid::parse(&head).map_err(|err| anyhow!("invalid round head {head:?}: {err}"))?;
    let h7 = short(&head);
    let round = e.round;
    let rs = e.round_reviewer_list();
    let mut sent = Vec::new();
    let mut login_cache: Option<String> = None;

    for mut r in rs.clone() {
        let needs_delta =
            r.head.as_deref() != Some(head.as_str()) || (r.refresh_sent_head.as_deref() == Some(head.as_str()) && r.refresh_delivered_head.as_deref() != Some(head.as_str()));
        if !needs_delta {
            continue;
        }
        let from = r.head.clone().unwrap_or_else(|| head.clone());
        let run_id = r.run.as_deref().and_then(|s| RunId::parse(s).ok());
        let live_state = {
            let core = shared.lock();
            let c = core.store.conn();
            run_id.and_then(|rid| {
                let run = cs::run(c, rid).ok().flatten()?;
                if run.status == RunStatus::Ended {
                    return None;
                }
                let n = run.current_n?;
                let me = AttemptRef { run: rid, n };
                let a = cs::attempt(c, me).ok().flatten()?;
                if a.phase == AttemptPhase::Ended {
                    return None;
                }
                let b = cs::binding_of(c, me).ok().flatten()?;
                Some((rid, me, b.binding_id, b.generation, a.phase))
            })
        };

        let Some((_rid, attempt, binding_id, generation, phase)) = live_state else {
            // Reviewer ended (or never bound): supersede with a fresh run at the new head (M4r1 notes).
            let login = match &login_cache {
                Some(l) => l.clone(),
                None => {
                    let l = github::login().await?;
                    login_cache = Some(l.clone());
                    l
                }
            };
            let instance = format!("review:{}/r{round}/{}", e.key(), r.name);
            let supersede_id = cs::run_holding(shared.lock().store.conn(), &instance)?.map(|row| row.run_id);
            let new_run = submit_reviewer_run(shared, &cfg, &e, &docket, &r, &rs, round, &head, &login, supersede_id, Some(&from))?;
            r.run = Some(new_run.hex());
            r.head = Some(head.clone());
            r.awaits = Some(h7.clone());
            r.draft_version = None;
            r.draft_review = None;
            r.draft_report = None;
            r.draft_head = None;
            r.refresh_sent_head = None;
            r.refresh_delivered_head = Some(head.clone());
            r.missing_draft = false;
            sent.push(format!("{} (new run)", r.name));
            e.reviewers.insert(r.name.clone(), r);
            super::save(&mut shared.lock(), &mut e)?;
            continue;
        };

        // Only refresh once the attempt has a prepared workspace and live binding
        // (including suspended/waking sandboxes, which `dispatch::refresh` wakes).
        if !matches!(phase, AttemptPhase::Starting | AttemptPhase::Running | AttemptPhase::Waiting | AttemptPhase::Suspended | AttemptPhase::Waking) {
            continue;
        }

        // Step 1: queue Command::Refresh if not yet sent for this head.
        if r.refresh_sent_head.as_deref() != Some(head.as_str()) {
            dispatch::refresh(shared, attempt, head_oid.clone(), "refs/wh/round-head").await?;
            r.refresh_sent_head = Some(head.clone());
            e.reviewers.insert(r.name.clone(), r.clone());
            super::save(&mut shared.lock(), &mut e)?;
        }

        // Step 2: once worker answers EventBody::Refreshed { head }, deliver the delta prompt.
        let refreshed = {
            let core = shared.lock();
            results::refreshed_head(core.store.conn(), attempt)?.is_some_and(|h| h == head_oid)
        };
        if refreshed && r.refresh_delivered_head.as_deref() != Some(head.as_str()) {
            let f7 = short(&from);
            let text = format!(
                "The PR's head moved from {f7} to {h7}. New commits are fetched at refs/wh/round-head. \
                 Finish the step you're on, run `git checkout --detach refs/wh/round-head`, inspect `git diff {from}..refs/wh/round-head`, \
                 update .tmp/rounds/{round}/review.json and .tmp/rounds/{round}/report.md for {h7}, \
                 and write `READY_TO_POST {h7}` to .tmp/status.txt."
            );
            let req = DeliveryRequest { delivery_id: DeliveryId(cs::new_id()), generation, kind: DeliveryKind::Message, text, wait_ms: 5_000, steer: false };
            match bindings::deliver(shared, binding_id, &req) {
                Ok(_) => {
                    r.head = Some(head.clone());
                    r.awaits = Some(h7.clone());
                    r.refresh_delivered_head = Some(head.clone());
                    sent.push(r.name.clone());
                    e.reviewers.insert(r.name.clone(), r);
                    super::save(&mut shared.lock(), &mut e)?;
                }
                Err(err) => {
                    say!("review: {key}: delivering delta to {}: {} ({:?})", r.name, err.message, err.code);
                }
            }
        }
    }

    if !sent.is_empty() {
        let mut core = shared.lock();
        super::event(&mut core, &e, "sent", json!({ "round": round, "head": head, "to": sent }), &Who::Hub)?;
    }
    Ok(())
}

// ---- Step machine for v2 PRs ----

fn att(kind: &str, text: impl Into<String>, round: i64) -> Option<Attention> {
    Some(Attention { kind: kind.into(), text: text.into(), round })
}

/// One step of a v2 PR in `"reviewing"` state (`watch::step` delegates here).
pub async fn step_reviewing(shared: &Shared, _cfg: &Config, mut e: Pr) -> Result<Option<Attention>> {
    let key = e.key();
    let round = e.round;
    let force_live = shared.lock().review.head_check_needed.remove(&key);
    match e.phase() {
        "reviewer" => {
            let p = progress(shared, &mut e)?;
            if p.dirty {
                super::save(&mut shared.lock(), &mut e)?;
            }
            match rounds::head_now(shared, &e, p.ready || force_live).await? {
                Head::Moved(_) => {
                    follow_head(shared, &key).await?;
                    return Ok(None);
                }
                Head::Settling if p.ready => {
                    let err_att = effect_attention(&shared.lock(), &e)?;
                    return Ok(err_att);
                }
                _ => {}
            }
            send_deltas(shared, &key).await?;
            let Some(mut e) = super::get(&shared.lock(), &key)? else { return Ok(None) };
            let p = progress(shared, &mut e)?;
            if p.dirty || e.reviewers_done != Some(p.done) || e.reviewers_total != Some(p.total) {
                e.reviewers_done = Some(p.done);
                e.reviewers_total = Some(p.total);
                super::save(&mut shared.lock(), &mut e)?;
            }
            if p.ready && rounds::caught_up(&e) {
                start_checker(shared, &key).await?;
                return Ok(None);
            }
            // Partial drafts: a reviewer ended without an admitted draft.
            if let Some(name) = p.missing_draft.first() {
                let text = if p.done > 0 {
                    format!("{name} ended without a draft: retry it, or check with the drafts there are")
                } else {
                    format!("{name} ended without a draft: retry it, or dismiss the round")
                };
                return Ok(att("pane-closed", text, round));
            }
            Ok(None)
        }
        phase => {
            let checker_run = e.checker_run.as_deref().and_then(|s| RunId::parse(s).ok());
            let verified_res = {
                let core = shared.lock();
                match checker_run {
                    Some(rid) => results::latest_admitted(core.store.conn(), rid, "verified")?,
                    None => None,
                }
            };
            if verified_res.is_some() {
                if let Some(rid) = checker_run {
                    finish_run(shared, rid);
                }
                let first = phase != "awaiting";
                match rounds::head_now(shared, &e, first || force_live).await? {
                    Head::Moved(_) => {
                        follow_head(shared, &key).await?;
                        return Ok(None);
                    }
                    Head::Settling => {
                        let err_att = effect_attention(&shared.lock(), &e)?;
                        return Ok(err_att);
                    }
                    Head::Same => {}
                }
                if first {
                    let mut core = shared.lock();
                    let Some(mut e) = super::get(&core, &key)? else { return Ok(None) };
                    e.phase = Some("awaiting".into());
                    super::save(&mut core, &mut e)?;
                    super::event(&mut core, &e, "awaiting", json!({ "round": round, "head": e.round_head }), &Who::Hub)?;
                }
                let err_att = effect_attention(&shared.lock(), &e)?;
                if let Some(err_att) = err_att {
                    return Ok(Some(err_att));
                }
                return match auto_or_rule(shared, &key).await? {
                    Decided::Posted => Ok(None),
                    Decided::Waits(why) => Ok(att("ready", format!("the checked review is ready to post; it waits for you because {why}"), round)),
                    Decided::NotRule => Ok(att("ready", "the checked review is ready to post", round)),
                };
            }
            if phase == "checking" {
                if let Head::Moved(_) = rounds::head_now(shared, &e, force_live).await? {
                    follow_head(shared, &key).await?;
                    return Ok(None);
                }
                if let Some(rid) = checker_run {
                    let ended = {
                        let core = shared.lock();
                        cs::run(core.store.conn(), rid)?.is_some_and(|r| r.status == RunStatus::Ended)
                    };
                    if ended {
                        return Ok(att("pane-closed", "the checker ended without a verified review; retry it, or dismiss the round", round));
                    }
                }
            }
            Ok(None)
        }
    }
}

// ---- Admitted verified draft lookup ----

fn verified_draft_conn(c: &rusqlite::Connection, e: &Pr) -> Result<Option<(String, Value, Option<RunId>)>> {
    let Some(rid) = e.checker_run.as_deref().and_then(|s| RunId::parse(s).ok()) else {
        return Ok(None);
    };
    let Some(round_head) = e.round_head.as_deref() else {
        return Ok(None);
    };
    let Some(run) = cs::run(c, rid)? else {
        return Ok(None);
    };
    let Ok(spec) = run.spec() else {
        return Ok(None);
    };
    match spec.workspace {
        WorkspaceSpec::Git { ref head, .. } if head.as_str() == round_head => {}
        _ => return Ok(None),
    }
    let Some(res) = results::latest_admitted(c, rid, "verified")? else {
        return Ok(None);
    };
    let Some(dig) = find_file_digest(&res.files, "review.verified.json") else {
        return Ok(None);
    };
    let Some(text) = read_blob_text_conn(c, dig) else {
        return Ok(None);
    };
    let draft: Value = serde_json::from_str(&text).with_context(|| format!("admitted review.verified.json ({dig}) isn't valid JSON"))?;
    Ok(Some((text, draft, Some(rid))))
}

fn verified_draft(core: &Core, e: &Pr) -> Result<Option<(String, Value, Option<RunId>)>> {
    verified_draft_conn(core.store.conn(), e)
}

/// Summary of the checked review for `watch::status` on a v2 PR.
pub fn draft_summary(core: &Core, p: &Pr) -> Value {
    if p.state != "reviewing" || p.phase() == "reviewer" {
        return Value::Null;
    }
    let Ok(Some((text, d, _))) = verified_draft(core, p) else {
        return Value::Null;
    };
    let total = d["findings"].as_array().map_or(0, Vec::len);
    let blocking = post::blocking_count(&d);
    let risk = if d["merge_risk"].is_object() { post::risk_level(&d["merge_risk"]).ok() } else { None };
    // Prefer the current proposed/open review_post payload digest from the ledger.
    let digest = current_review_effect(core.store.conn(), p)
        .ok()
        .flatten()
        .filter(|row| matches!(row.state, EffectState::Proposed | EffectState::Authorized | EffectState::Sending | EffectState::Unknown))
        .map(|row| row.payload.as_str().to_string())
        .unwrap_or_else(|| rounds::draft_digest(&text));
    json!({ "event": d["event"], "verdict": d["verdict"].as_str().or(d["summary"].as_str()), "blocking": blocking, "non_blocking": total - blocking, "merge_risk": risk, "digest": digest })
}

// ---- Effects: preview proposals, posting authorization, auto/rule ----

fn review_post_base(repo: &str, pr: i64, round: i64, head: &str) -> String {
    format!("review:{}#{pr}:r{round}:post:{head}", repo.to_ascii_lowercase())
}

fn reply_base(repo: &str, pr: i64, round: i64, reply_to: u64) -> String {
    format!("review:{}#{pr}:r{round}:reply:{reply_to}", repo.to_ascii_lowercase())
}

fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn latest_version_for_base(c: &rusqlite::Connection, base: &str) -> Result<Option<(u32, effects::EffectRow)>> {
    let pat = format!("{}:v%", escape_like(base));
    let rows = effects::list_where(c, "WHERE op_key LIKE ?1 ESCAPE '\\' ORDER BY created_at, effect_id", &[&pat])?;
    let mut best: Option<(u32, effects::EffectRow)> = None;
    for row in rows {
        if let Some((b, v)) = effects::parse_op_key(&row.op_key)
            && b == base
            && best.as_ref().is_none_or(|(bv, _)| v >= *bv)
        {
            best = Some((v, row));
        }
    }
    Ok(best)
}

fn round_post_effects(c: &rusqlite::Connection, repo: &str, pr: i64, round: i64) -> Result<Vec<effects::EffectRow>> {
    let prefix = format!("review:{}#{pr}:r{round}:post:", repo.to_ascii_lowercase());
    let pat = format!("{}%", escape_like(&prefix));
    let rows = effects::list_where(c, "WHERE kind = 'review_post' AND op_key LIKE ?1 ESCAPE '\\' ORDER BY created_at, effect_id", &[&pat])?;
    Ok(rows.into_iter().filter(|r| effects::parse_op_key(&r.op_key).is_some_and(|(b, _)| b.starts_with(&prefix))).collect())
}

fn round_reply_effects(c: &rusqlite::Connection, repo: &str, pr: i64, round: i64) -> Result<Vec<effects::EffectRow>> {
    let prefix = format!("review:{}#{pr}:r{round}:reply:", repo.to_ascii_lowercase());
    let pat = format!("{}%", escape_like(&prefix));
    let rows = effects::list_where(c, "WHERE kind = 'comment_reply' AND op_key LIKE ?1 ESCAPE '\\' ORDER BY created_at, effect_id", &[&pat])?;
    Ok(rows.into_iter().filter(|r| effects::parse_op_key(&r.op_key).is_some_and(|(b, _)| b.starts_with(&prefix))).collect())
}

/// Return a blocking `review_post` for this PR's round if one is already
/// `Confirmed`, `Sending`, or `Unknown`.
fn blocking_round_review_post(c: &rusqlite::Connection, repo: &str, pr: i64, round: i64) -> Result<Option<effects::EffectRow>> {
    let rows = round_post_effects(c, repo, pr, round)?;
    for wanted in [EffectState::Confirmed, EffectState::Sending, EffectState::Unknown] {
        if let Some(row) = rows.iter().find(|r| r.state == wanted) {
            return Ok(Some(row.clone()));
        }
    }
    Ok(None)
}

/// Resolve the current `review_post` effect for `e`'s current round and head
/// directly from `exec_effects`, preferring any `Confirmed`
/// review for the round over a newer `Proposed` one.
pub(crate) fn current_review_effect(c: &rusqlite::Connection, e: &Pr) -> Result<Option<effects::EffectRow>> {
    if e.round <= 0 {
        return Ok(None);
    }
    let repo_lower = e.repo.to_ascii_lowercase();
    let round_rows = round_post_effects(c, &repo_lower, e.pr, e.round)?;
    if let Some(confirmed) = round_rows.iter().filter(|r| r.state == EffectState::Confirmed).max_by_key(|r| effects::parse_op_key(&r.op_key).map_or(0, |(_, v)| v)) {
        return Ok(Some(confirmed.clone()));
    }
    if let Some(head) = e.round_head.as_deref() {
        let base = review_post_base(&repo_lower, e.pr, e.round, head);
        if let Some((_, row)) = latest_version_for_base(c, &base)? {
            return Ok(Some(row));
        }
    }
    if let Some(id) = e.review_effect.as_deref().and_then(|s| EffectId::parse(s).ok())
        && let Some(row) = effects::get(c, id)?
        && parse_review_op_key(&row.op_key).is_none_or(|(_, r)| r == e.round)
    {
        return Ok(Some(row));
    }
    Ok(None)
}

/// Resolve the newest `comment_reply` effect per comment ID for `e`'s current
/// round from `exec_effects`, scoped to `parent_review` when provided.
pub(crate) fn current_reply_effects(c: &rusqlite::Connection, e: &Pr, parent_review: Option<EffectId>) -> Result<Vec<effects::EffectRow>> {
    if e.round <= 0 {
        return Ok(Vec::new());
    }
    let prefix = format!("review:{}#{}:r{}:reply:", e.repo.to_ascii_lowercase(), e.pr, e.round);
    let pat = format!("{}%", escape_like(&prefix));
    let rows = effects::list_where(c, "WHERE op_key LIKE ?1 ESCAPE '\\' ORDER BY created_at, effect_id", &[&pat])?;
    let mut by_base: std::collections::BTreeMap<String, (u32, effects::EffectRow)> = std::collections::BTreeMap::new();
    for row in rows {
        if let Some(pid) = parent_review
            && row.parent != Some(pid)
        {
            continue;
        }
        if let Some((base, ver)) = effects::parse_op_key(&row.op_key)
            && base.starts_with(&prefix)
            && by_base.get(base).is_none_or(|(bv, _)| ver >= *bv)
        {
            by_base.insert(base.to_string(), (ver, row));
        }
    }
    Ok(by_base.into_values().map(|(_, r)| r).collect())
}

/// Derive owner attention from the current round's review and reply effects in
/// the ledger so hook-raised refusals survive `watch::advance`.
pub(crate) fn effect_attention(core: &Core, e: &Pr) -> Result<Option<Attention>> {
    let c = core.store.conn();
    let Some(rev) = current_review_effect(c, e)? else { return Ok(None) };
    if rev.state == EffectState::Failed {
        let detail = rev.detail.as_deref().unwrap_or("unknown error");
        return Ok(Some(Attention { kind: "error".into(), text: format!("GitHub refused the review: {detail}"), round: e.round }));
    }
    for rep in current_reply_effects(c, e, Some(rev.effect_id))? {
        match rep.state {
            EffectState::Failed => {
                let detail = rep.detail.as_deref().unwrap_or("unknown error");
                return Ok(Some(Attention { kind: "error".into(), text: format!("GitHub refused a review reply: {detail}"), round: e.round }));
            }
            EffectState::Invalidated => {
                let skip = matches!(rep.reason, Some(ReasonCode::DraftChanged | ReasonCode::NewerVersion | ReasonCode::StoodDown | ReasonCode::ParentFailed));
                let parent_stood_down = matches!(rev.reason, Some(ReasonCode::StoodDown | ReasonCode::DraftChanged | ReasonCode::NewerVersion));
                if !skip && !parent_stood_down {
                    let why = rep.detail.clone().or_else(|| rep.reason.as_ref().map(cs::word)).unwrap_or_else(|| "invalidated".into());
                    return Ok(Some(Attention { kind: "error".into(), text: format!("a review reply wasn't sent ({why})"), round: e.round }));
                }
            }
            _ => {}
        }
    }
    Ok(None)
}

fn byline_names_for(e: &Pr, fallback_reviewer: &str) -> (String, Option<String>) {
    let names: Vec<String> = e
        .round_reviewer_list()
        .iter()
        .filter(|r| r.draft_review.is_some())
        .map(|r| match r.agent.as_str() {
            "claude" => "Claude Code".to_string(),
            "codex" => "Codex".to_string(),
            "agy" => "Antigravity".to_string(),
            "pi" => "Pi".to_string(),
            other => other.to_string(),
        })
        .collect();
    let by = if names.is_empty() { fallback_reviewer.to_string() } else { agentcli::byline(&names) };
    let checked_by = e.checker_agent.as_deref().map(|a| match a {
        "claude" => "Claude Code".to_string(),
        "codex" => "Codex".to_string(),
        "agy" => "Antigravity".to_string(),
        "pi" => "Pi".to_string(),
        other => other.to_string(),
    });
    (by, checked_by)
}

fn byline_names(e: &Pr, cfg: &Config) -> (String, Option<String>) {
    byline_names_for(e, &agentcli::dispatched_program(cfg, "claude"))
}

struct RenderedProposal {
    review_ver: u32,
    review_version_changed: bool,
    review_op_key: String,
    review_payload: Payload,
    review_digest: Digest,
    /// `(reply_to_comment_id, body_without_marker)`: versioned inside
    /// `commit_proposals` after any review invalidation completes.
    replies: Vec<(u64, String)>,
    preview: String,
    warning: Option<String>,
    invalidate_old: Option<EffectId>,
    login: String,
}

/// Render the verified draft off the hub lock and build the `review_post` and
/// `comment_reply` effect payloads with versioned markers.
async fn prepare_proposals(shared: &Shared, cfg: &Config, e: &Pr, draft: &Value, dry: bool) -> Result<RenderedProposal> {
    let require_risk = cfg.merge_risk_enabled(&e.repo, &serde_json::to_value(e)?);
    let risk = post::check(draft, require_risk).map_err(|m| anyhow!("{m}"))?;
    let pr_s = e.pr.to_string();
    let live_raw = github::gh(&["pr", "view", &pr_s, "-R", &e.repo, "--json", "headRefOid,state"], None).await.map_err(|err| anyhow!("can't read #{pr_s}: {err:#}"))?;
    let live: Value = serde_json::from_str(&live_raw).map_err(|err| anyhow!("can't read #{pr_s}: {err}"))?;
    let state = live["state"].as_str().unwrap_or("");
    let live_head = live["headRefOid"].as_str().unwrap_or("");
    let mut warning = None;
    if state != "OPEN" {
        if !dry {
            bail!("#{pr_s} is {state}");
        }
        warning = Some(format!("#{pr_s} is {state}; rendering anyway for the preview"));
    }
    let head = e.round_head.as_deref().ok_or_else(|| anyhow!("{} has no round head", e.short()))?;
    if !live_head.is_empty() && head != live_head {
        rounds::saw_head(shared, &e.key(), live_head)?;
        bail!("{} moved to {} after this review was checked at {}, so nothing was posted. Wheelhouse is following it now.", e.short(), short(live_head), short(head));
    }
    let head_oid = GitOid::parse(head).map_err(|err| anyhow!("invalid round head {head:?}: {err}"))?;
    let me = github::login().await.map_err(|err| anyhow!("can't read the signed-in GitHub account: {err:#}"))?;
    let diff = github::pr_diff(&e.repo, e.pr).await.map_err(|err| anyhow!("can't read #{pr_s}'s diff: {err:#}"))?;
    let lines = post::right_lines(&diff);
    let (by, checked_by) = byline_names(e, cfg);
    let repo_lower = e.repo.to_ascii_lowercase();
    let base = review_post_base(&repo_lower, e.pr, e.round, head);

    let existing = {
        let core = shared.lock();
        latest_version_for_base(core.store.conn(), &base)?
    };

    let build_for_ver = |ver: u32| -> (String, Payload, Digest, post::Rendered) {
        let marker = format!("round={} head={} v={ver}", e.round, head);
        let byline = Byline { by: &by, checked_by: checked_by.as_deref(), marker: Some(&marker), me: &me };
        let rendered = post::render(draft, &byline, head, &lines, risk.as_deref());
        let op_key = format!("{base}:v{ver}");
        let payload = Payload::ReviewPost { repo: repo_lower.clone(), pr: e.pr as u64, head: head_oid.clone(), marker, review: rendered.payload.clone() };
        let digest = payload.digest();
        (op_key, payload, digest, rendered)
    };

    let (ver, version_changed, review_op_key, review_payload, review_digest, rendered, invalidate_old) = match existing {
        None => {
            let (k, p, d, r) = build_for_ver(1);
            (1u32, false, k, p, d, r, None)
        }
        Some((prev_v, prev_row)) => {
            let (same_k, same_p, same_d, same_r) = build_for_ver(prev_v);
            if same_d == prev_row.payload && !matches!(prev_row.state, EffectState::Failed | EffectState::Invalidated | EffectState::Denied) {
                (prev_v, false, same_k, same_p, same_d, same_r, None)
            } else {
                let next_v = prev_v + 1;
                let (k, p, d, r) = build_for_ver(next_v);
                let old_to_inv = matches!(prev_row.state, EffectState::Proposed | EffectState::Authorized).then_some(prev_row.effect_id);
                (next_v, true, k, p, d, r, old_to_inv)
            }
        }
    };

    let mut replies = Vec::new();
    for (id_val, body) in &rendered.replies {
        let Some(reply_to) = id_val.as_u64().or_else(|| id_val.as_str().and_then(|s| s.parse().ok())) else {
            continue;
        };
        replies.push((reply_to, body.clone()));
    }

    let preview = post::preview_text(&rendered);
    Ok(RenderedProposal {
        review_ver: ver,
        review_version_changed: version_changed,
        review_op_key,
        review_payload,
        review_digest,
        replies,
        preview,
        warning,
        invalidate_old,
        login: me,
    })
}

fn commit_proposals(
    core: &mut Core,
    e: &mut Pr,
    docket: &str,
    checker_run: Option<RunId>,
    prep: &RenderedProposal,
    authorize_basis: Option<Basis>,
) -> Result<(EffectId, Vec<EffectId>)> {
    let at = core.clock.wall();
    let repo_lower = e.repo.to_ascii_lowercase();
    let target = format!("{repo_lower}#{}", e.pr);
    let ((review_id, reply_ids), _) = core.commit(&[Who::Hub, Who::Owner], |tx, s| {
        // Refuse proposing another review_post when this round already has
        // a Confirmed, Sending, or Unknown review_post.
        if let Some(blocker) = blocking_round_review_post(tx.conn(), &e.repo, e.pr, e.round)? {
            bail!("round {} already has a {:?} review post ({}); cannot propose another", e.round, blocker.state, blocker.effect_id.short());
        }
        if let Some(old_id) = prep.invalidate_old {
            effects::invalidate_at(tx, s, old_id, ReasonCode::DraftChanged, &at)?;
        }
        let review_id = effects::propose_at(
            tx,
            s,
            &Proposal {
                op_key: prep.review_op_key.clone(),
                controller: "review",
                docket: docket.to_string(),
                run: checker_run,
                repo: repo_lower.clone(),
                target: target.clone(),
                payload: prep.review_payload.clone(),
                parent: None,
            },
            &at,
        )?;
        // Decide reply version and reuse only AFTER any review invalidation has
        // run; when the review's version changed, replies advance with it.
        let mut reply_ids = Vec::with_capacity(prep.replies.len());
        for (reply_to, body) in &prep.replies {
            let rbase = reply_base(&repo_lower, e.pr, e.round, *reply_to);
            let existing = latest_version_for_base(tx.conn(), &rbase)?;
            let rver = match existing {
                None => prep.review_ver,
                Some((pv, prow)) => {
                    let candidate_key = format!("{rbase}:v{pv}");
                    let candidate_body = format!("{body}\n\n{}", effect_marker(&candidate_key));
                    let candidate = Payload::CommentReply { repo: repo_lower.clone(), pr: e.pr as u64, reply_to: *reply_to, body: candidate_body };
                    let reusable = !prep.review_version_changed
                        && prow.parent == Some(review_id)
                        && candidate.digest() == prow.payload
                        && !matches!(prow.state, EffectState::Failed | EffectState::Invalidated | EffectState::Denied);
                    if reusable {
                        pv
                    } else {
                        if matches!(prow.state, EffectState::Proposed | EffectState::Authorized) {
                            effects::invalidate_at(tx, s, prow.effect_id, ReasonCode::DraftChanged, &at)?;
                        }
                        (pv + 1).max(prep.review_ver)
                    }
                }
            };
            let rop_key = format!("{rbase}:v{rver}");
            let rbody = format!("{body}\n\n{}", effect_marker(&rop_key));
            let rpayload = Payload::CommentReply { repo: repo_lower.clone(), pr: e.pr as u64, reply_to: *reply_to, body: rbody };
            let rid = effects::propose_at(
                tx,
                s,
                &Proposal {
                    op_key: rop_key,
                    controller: "review",
                    docket: docket.to_string(),
                    run: checker_run,
                    repo: repo_lower.clone(),
                    target: target.clone(),
                    payload: rpayload,
                    parent: Some(review_id),
                },
                &at,
            )?;
            reply_ids.push(rid);
        }
        if let Some(basis) = authorize_basis {
            effects::authorize_checked(tx, s, review_id, basis, Some(&prep.review_digest), &at)?;
        }
        Ok((review_id, reply_ids))
    })?;
    e.review_effect = Some(review_id.hex());
    e.reply_effects = reply_ids.iter().map(EffectId::hex).collect();
    if !prep.login.is_empty() {
        let _ = core.store.meta_set("review.gh_login", &prep.login);
    }
    super::save(core, e)?;
    Ok((review_id, reply_ids))
}

/// Preview (`dry: true`) or post (`dry: false`) a v2 PR's checked review.
pub async fn post(shared: &Shared, key: &str, dry: bool, asker: Asker, seen: Option<&str>) -> Result<Value> {
    let cfg = super::config(shared)?;
    let (mut e, docket, mode) = {
        let core = shared.lock();
        let e = super::get(&core, key)?.ok_or_else(|| anyhow!("{key} isn't tracked"))?;
        let d = super::docket_of(&core, key).ok_or_else(|| anyhow!("{key} has no docket"))?;
        let mode = super::post_mode(&core, &cfg, Some(&e.repo));
        (e, d, mode)
    };
    if e.state != "reviewing" {
        bail!("{} has no round in progress", e.short());
    }
    if dry {
        if !matches!(e.phase(), "checking" | "awaiting") {
            bail!("{} round {} is in phase {}; wait for the checker before previewing", e.short(), e.round, e.phase());
        }
        if let (Some(seen_head), Some(round_head)) = (e.head.as_deref(), e.round_head.as_deref())
            && !seen_head.is_empty()
            && seen_head != round_head
        {
            bail!("{} moved to {} after this review was checked at {}; wait for Wheelhouse to follow it before previewing", e.short(), short(seen_head), short(round_head));
        }
        // Refuse preview when this round already has a Confirmed, Sending, or Unknown review_post.
        let blocker = blocking_round_review_post(shared.lock().store.conn(), &e.repo, e.pr, e.round)?;
        if let Some(blocker) = blocker {
            bail!("round {} already has a {:?} review post ({}); cannot preview another", e.round, blocker.state, blocker.effect_id.short());
        }
        let (raw_text, draft, checker_run) = {
            let core = shared.lock();
            verified_draft(&core, &e)?.ok_or_else(|| anyhow!("no admitted checked review for {} round {}", e.short(), e.round))?
        };
        let verified_digest = Digest::of(raw_text.as_bytes());
        let prep = prepare_proposals(shared, &cfg, &e, &draft, true).await?;
        let (review_id, reply_ids) = {
            let mut core = shared.lock();
            let ids = commit_proposals(&mut core, &mut e, &docket, checker_run, &prep, None)?;
            core.store.meta_set(&format!("review.previewed.{key}"), prep.review_digest.as_str())?;
            core.store.meta_set(&format!("review.previewed_verified.{key}"), verified_digest.as_str())?;
            ids
        };
        return Ok(json!({
            "dry_run": true,
            "preview": prep.preview,
            "digest": prep.review_digest.as_str(),
            "effect": review_id.hex(),
            "replies": reply_ids.iter().map(EffectId::hex).collect::<Vec<_>>(),
            "warning": prep.warning,
        }));
    }

    // E2: authorizing from an agent pane is always refused.
    match &asker {
        Asker::Agent(_) | Asker::Checker => bail!("only you can authorize posting {}'s review; managed panes cannot authorize effects", e.short()),
        Asker::Owner | Asker::Hub => {}
    }
    if e.phase() != "awaiting" {
        bail!("{} round {} isn't waiting for you (posting is {mode} and its phase is {}); nothing was posted", e.short(), e.round, e.phase());
    }

    // Resolve the current review and reply effects from the ledger.
    let (row, reply_hexes) = {
        let core = shared.lock();
        let row = current_review_effect(core.store.conn(), &e)?.ok_or_else(|| anyhow!("preview the checked review first (wh review preview), then post it; nothing was posted"))?;
        let replies: Vec<String> = current_reply_effects(core.store.conn(), &e, Some(row.effect_id))?.into_iter().map(|r| r.effect_id.hex()).collect();
        (row, replies)
    };
    let review_id = row.effect_id;

    // Check current effect state before asking GitHub or re-authorizing.
    match row.state {
        EffectState::Confirmed => {
            let url = row.receipt.as_ref().and_then(|r| match r {
                ProviderReceipt::Review { url, .. } => Some(url.clone()),
                _ => None,
            });
            effects::wake_publisher();
            return Ok(json!({ "already": true, "message": "already posted", "effect": review_id.hex(), "state": "confirmed", "url": url, "replies": reply_hexes }));
        }
        EffectState::Authorized | EffectState::Sending => {
            return Ok(json!({
                "already": true,
                "effect": review_id.hex(),
                "state": cs::word(&row.state),
                "digest": row.payload.as_str(),
                "replies": reply_hexes,
            }));
        }
        EffectState::Invalidated | EffectState::Denied | EffectState::Failed => {
            bail!("the previewed review ({}) is {:?}; run `wh review preview` again before posting", review_id.short(), row.state);
        }
        EffectState::Unknown => {
            bail!("the review post ({}) is unknown; inspect or resolve it before posting again", review_id.short());
        }
        EffectState::Proposed => {}
    }

    // Check whether the PR head moved since this round was checked (either
    // already observed during the settle window or live on GitHub).
    if let (Some(seen_head), Some(round_head)) = (e.head.as_deref(), e.round_head.as_deref())
        && !seen_head.is_empty()
        && seen_head != round_head
    {
        bail!("{} moved to {} after this review was checked at {}, so nothing was posted. Wheelhouse is following it now.", e.short(), short(seen_head), short(round_head));
    }
    if let Some(head) = e.round_head.as_deref()
        && let Ok(live_head) = github::live_head(&e.repo, e.pr).await
        && !live_head.is_empty()
        && live_head != head
    {
        rounds::saw_head(shared, key, &live_head)?;
        bail!("{} moved to {} after this review was checked at {}, so nothing was posted. Wheelhouse is following it now.", e.short(), short(&live_head), short(head));
    }

    // Refuse if the admitted verified draft changed after preview.
    let (previewed, previewed_verified, current_verified) = {
        let core = shared.lock();
        let p = core.store.meta_get(&format!("review.previewed.{key}"))?;
        let pv = core.store.meta_get(&format!("review.previewed_verified.{key}"))?;
        let cv = verified_draft(&core, &e)?.map(|(raw, _, _)| Digest::of(raw.as_bytes()).as_str().to_string());
        (p, pv, cv)
    };
    let Some(cv) = current_verified else {
        bail!("no admitted checked review for {} round {} at the current head; nothing was posted", e.short(), e.round);
    };
    if let Some(pv) = &previewed_verified
        && *pv != cv
    {
        let mut core = shared.lock();
        invalidate_open_effects(&mut core, &mut e, ReasonCode::DraftChanged)?;
        bail!("the checked review changed since you previewed it; preview it again before posting");
    }

    let seen_str = seen
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(previewed)
        .ok_or_else(|| anyhow!("preview the checked review first (wh review preview), then post it; nothing was posted"))?;
    let expected_digest = Digest::parse(&seen_str).map_err(|_| anyhow!("the checked review digest {seen_str:?} isn't a valid sha256 digest; preview again first"))?;

    let head = e.round_head.clone();
    let round = e.round;
    {
        let mut core = shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub, Who::Owner], |tx, s| {
            let basis = match asker {
                Asker::Owner => {
                    let staged = s.sign(
                        tx,
                        &docket,
                        "approval",
                        &Who::Owner,
                        None,
                        json!({ "what": "post-review", "round": round, "head": head, "draft": expected_digest.as_str(), "effect": review_id.hex() }),
                        Vec::new(),
                    )?;
                    let stored = tx.append_staged(&staged)?;
                    Basis { kind: BasisKind::Approval, entry: Some(stored.id), detail: "you approved the review".into() }
                }
                _ => Basis { kind: BasisKind::Policy, entry: None, detail: "post = auto in review.lua".into() },
            };
            effects::authorize_checked(tx, s, review_id, basis, Some(&expected_digest), &at)
        })?;
        core.live_changed();
    }
    effects::wake_publisher();
    Ok(json!({
        "effect": review_id.hex(),
        "state": "authorized",
        "digest": expected_digest.as_str(),
        "replies": reply_hexes,
    }))
}

/// Evaluate `auto` or `rule` standing orders once a v2 round enters `awaiting`.
/// Returns `Decided::Posted` once an effect is authorized/live.
pub async fn auto_or_rule(shared: &Shared, key: &str) -> Result<Decided> {
    let cfg = super::config(shared)?;
    let (mut e, docket, rule) = {
        let core = shared.lock();
        let e = super::get(&core, key)?.ok_or_else(|| anyhow!("{key} isn't tracked"))?;
        let d = super::docket_of(&core, key).ok_or_else(|| anyhow!("{key} has no docket"))?;
        let rule = super::post_for(&core, &cfg, Some(&e.repo));
        (e, d, rule)
    };
    if e.state != "reviewing" || e.phase() != "awaiting" {
        return Ok(Decided::NotRule);
    }
    // If an effect is already authorized/sending/unknown/confirmed for this round, wait for it.
    if let Some(row) = current_review_effect(shared.lock().store.conn(), &e)?
        && matches!(row.state, EffectState::Authorized | EffectState::Sending | EffectState::Unknown | EffectState::Confirmed)
    {
        return Ok(Decided::Posted);
    }
    let post_kind = e.checker_post.as_deref().unwrap_or_else(|| rule.kind());
    if post_kind == "ask" {
        return Ok(Decided::NotRule);
    }
    let (text, draft, checker_run) = {
        let core = shared.lock();
        match verified_draft(&core, &e)? {
            Some(v) => v,
            None => return Ok(Decided::Waits("there's no checked review for your rule to look at".into())),
        }
    };
    let digest = rounds::draft_digest(&text);
    let (round, head) = (e.round, e.round_head.clone());

    let basis = if post_kind == "auto" {
        if let Some(refused) =
            e.post_decision.as_ref().filter(|d| d["round"] == json!(round) && d["head"] == json!(head) && d["digest"] == json!(digest)).and_then(|d| d["refused"].as_str())
        {
            return Ok(Decided::Waits(format!("your rule would post it, but the post was refused: {refused}")));
        }
        Basis { kind: BasisKind::Policy, entry: None, detail: "post = auto in review.lua".into() }
    } else {
        // `rule` mode: evaluate once per (round, head, digest).
        let decided = e.post_decision.clone().filter(|d| d["round"] == json!(round) && d["head"] == json!(head) && d["digest"] == json!(digest));
        let decision = match decided {
            Some(d) => d,
            None => {
                let facts = posting_facts_v2(&shared.lock(), &e, &draft);
                let d = rule.decide(&facts, &cfg.path);
                let v = json!({ "round": round, "head": head, "digest": digest, "auto": d.auto, "why": d.why });
                e.post_decision = Some(v.clone());
                let mut core = shared.lock();
                super::save(&mut core, &mut e)?;
                super::event(&mut core, &e, "decided", json!({ "round": round, "head": head, "auto": d.auto, "why": d.why, "rule": rule.json() }), &Who::Hub)?;
                v
            }
        };
        if decision["auto"] != json!(true) {
            return Ok(Decided::Waits(decision["why"].as_str().unwrap_or_default().to_string()));
        }
        if let Some(r) = decision["refused"].as_str() {
            return Ok(Decided::Waits(format!("your rule would post it, but the post was refused: {r}")));
        }
        Basis { kind: BasisKind::Rule, entry: None, detail: format!("rule allowed it: {}", decision["why"].as_str().unwrap_or_default()) }
    };

    match prepare_proposals(shared, &cfg, &e, &draft, false).await {
        Ok(prep) => {
            {
                let mut core = shared.lock();
                commit_proposals(&mut core, &mut e, &docket, checker_run, &prep, Some(basis))?;
                core.store.meta_set(&format!("review.previewed.{key}"), prep.review_digest.as_str())?;
            }
            effects::wake_publisher();
            Ok(Decided::Posted)
        }
        Err(err) => {
            let err_s = format!("{err:#}");
            let mut core = shared.lock();
            if let Some(mut e) = super::get(&core, key)? {
                let mut d = e.post_decision.clone().unwrap_or_else(|| json!({ "round": round, "head": head, "digest": digest, "auto": true }));
                d["refused"] = json!(err_s);
                e.post_decision = Some(d);
                super::save(&mut core, &mut e)?;
                super::event(&mut core, &e, "post-refused", json!({ "round": round, "head": head, "error": err_s }), &Who::Hub)?;
            }
            Ok(Decided::Waits(format!("your rule would post it, but the post was refused: {err_s}")))
        }
    }
}

// ---- Durable EffectHook (`review::on_effect`) ----

/// Durable `EffectHook` registered for `"review"`.
pub struct ReviewEffectHook;

impl EffectHook for ReviewEffectHook {
    fn settled<'a>(&'a self, shared: &'a Shared, e: &'a EffectView) -> BoxFuture<'a, Result<()>> {
        Box::pin(on_effect(shared, e))
    }
}

/// Parse `(pr_key, round)` from a Review effect's `op_key`
/// (`review:<repo>#<pr>:r<round>:...`).
fn parse_review_op_key(op_key: &str) -> Option<(String, i64)> {
    let rest = op_key.strip_prefix("review:")?;
    let (pr_key, tail) = rest.split_once(":r")?;
    let round_str = tail.split(':').next()?;
    let round: i64 = round_str.parse().ok()?;
    Some((pr_key.to_string(), round))
}

fn find_pr_key_for_effect(core: &Core, e: &EffectView) -> Option<(String, i64)> {
    if let Some((k, r)) = parse_review_op_key(&e.op_key) {
        if super::get(core, &k).ok().flatten().is_some() {
            return Some((k, r));
        }
        if let Ok(prs) = super::all(core)
            && let Some(p) = prs.into_iter().find(|p| p.key().eq_ignore_ascii_case(&k))
        {
            return Some((p.key(), r));
        }
    }
    let prs = super::all(core).ok()?;
    for p in prs {
        if super::docket_of(core, &p.key()).as_deref() == Some(e.docket.as_str()) {
            return Some((p.key(), p.round));
        }
    }
    None
}

/// Handle a settled Review effect (`Confirmed`, `Failed`, `Invalidated`,
/// `Denied`) with no hub lock held. Idempotent so crashes
/// between E6 and `mark_handled` lose nothing.
pub async fn on_effect(shared: &Shared, eff: &EffectView) -> Result<()> {
    let Some((key, eff_round)) = ({
        let core = shared.lock();
        find_pr_key_for_effect(&core, eff)
    }) else {
        return Ok(());
    };

    let lock = super::lock(shared, &key);
    let Ok(_g) = lock.try_lock() else {
        bail!("review hook deferred for {key}: PR lock is busy");
    };

    match eff.kind {
        EffectKind::ReviewPost => on_review_post(shared, &key, eff_round, eff),
        EffectKind::CommentReply => on_comment_reply(shared, &key, eff_round, eff),
        _ => Ok(()),
    }
}

/// Count `(blocking, non_blocking, merge_risk)` directly from a rendered
/// `Payload::ReviewPost` review object, so `on_review_post` stays accurate
/// even after `stand_down` has cleared `checker_run`.
fn payload_counts(review: &Value) -> Option<(i64, i64, Option<String>)> {
    let body = review["body"].as_str()?;
    let (mut blocking, mut non_blocking) = (0i64, 0i64);
    let mut risk: Option<String> = None;
    let mut section: Option<&str> = None;
    for line in body.lines() {
        if line == "**Blocking**" {
            section = Some("blocking");
        } else if line == "**Non-blocking**" {
            section = Some("non_blocking");
        } else if let Some(rest) = line.strip_prefix("**Merge risk: ") {
            section = None;
            if let Some(lvl) = rest.strip_suffix("**") {
                risk = Some(lvl.trim().to_string());
            }
        } else if line.starts_with("**") || line == "---" {
            section = None;
        } else if line.starts_with("- ") {
            match section {
                Some("blocking") => blocking += 1,
                Some("non_blocking") => non_blocking += 1,
                _ => {}
            }
        }
    }
    Some((blocking, non_blocking, risk))
}

fn on_review_post(shared: &Shared, key: &str, eff_round: i64, eff: &EffectView) -> Result<()> {
    match eff.state {
        EffectState::Confirmed => {
            let mut to_finish: Vec<RunId> = Vec::new();
            {
                let mut core = shared.lock();
                let Some(mut pr) = super::get(&core, key)? else { return Ok(()) };
                // Idempotency: if this round was already recorded as posted, still clean up
                // any stray open sibling effects before returning.
                let at = core.clock.wall();
                let stray_posts: Vec<EffectId> = round_post_effects(core.store.conn(), &pr.repo, pr.pr, eff_round)?
                    .into_iter()
                    .filter(|r| r.effect_id != eff.effect && matches!(r.state, EffectState::Proposed | EffectState::Authorized))
                    .map(|r| r.effect_id)
                    .collect();
                let stray_post_set: BTreeSet<EffectId> = stray_posts.iter().copied().collect();
                let stray_replies: Vec<EffectId> = round_reply_effects(core.store.conn(), &pr.repo, pr.pr, eff_round)?
                    .into_iter()
                    .filter(|r| {
                        r.parent != Some(eff.effect) && matches!(r.state, EffectState::Proposed | EffectState::Authorized) && r.parent.is_none_or(|p| !stray_post_set.contains(&p))
                    })
                    .map(|r| r.effect_id)
                    .collect();
                if !stray_posts.is_empty() || !stray_replies.is_empty() {
                    core.commit(&[Who::Hub, Who::Owner], |tx, s| {
                        for eid in &stray_posts {
                            effects::invalidate_at(tx, s, *eid, ReasonCode::NewerVersion, &at)?;
                        }
                        for rid in &stray_replies {
                            if let Some(cur) = effects::get(tx.conn(), *rid)?
                                && matches!(cur.state, EffectState::Proposed | EffectState::Authorized)
                            {
                                effects::invalidate_at(tx, s, *rid, ReasonCode::NewerVersion, &at)?;
                            }
                        }
                        Ok(())
                    })?;
                }
                if pr.state == "posted" && pr.round == eff_round {
                    return Ok(());
                }
                if pr.history.iter().any(|h| h["round"] == json!(eff_round) && h["verdict"] != json!("DISMISSED")) {
                    return Ok(());
                }
                let (review_id, url, verdict) = match &eff.receipt {
                    Some(ProviderReceipt::Review { id, url, state }) => (Some(json!(id)), Some(url.clone()), state.clone()),
                    _ => (None, None, "COMMENTED".to_string()),
                };
                let draft_info = verified_draft(&core, &pr)?;
                let (draft_blocking, draft_non_blocking, draft_risk, implementation) = match &draft_info {
                    Some((_, d, _)) => {
                        let b = post::blocking_count(d) as i64;
                        let t = d["findings"].as_array().map_or(0, Vec::len) as i64;
                        let r = if d["merge_risk"].is_object() { post::risk_level(&d["merge_risk"]).ok() } else { None };
                        let imp = d["implementation"].as_str().map(rounds::one_line);
                        (b, t - b, r, imp)
                    }
                    None => (0, 0, None, None),
                };
                let (preview_text, payload_head, payload_stats) = match effects::payload_of(core.store.conn(), &eff.payload).ok() {
                    Some(Payload::ReviewPost { head, review, .. }) => {
                        let stats = payload_counts(&review);
                        (Some(post::preview_text(&post::Rendered { payload: review, replies: Vec::new() })), Some(head.as_str().to_string()), stats)
                    }
                    _ => (None, None, None),
                };
                let (blocking, non_blocking, risk) = match payload_stats {
                    Some((b, nb, prisk)) => (b, nb, prisk.or(draft_risk)),
                    None => (draft_blocking, draft_non_blocking, draft_risk),
                };
                let head = payload_head.or_else(|| pr.round_head.clone());
                let by_who = match eff.basis.as_ref().map(|b| b.kind) {
                    Some(BasisKind::Approval) => "you",
                    Some(BasisKind::Rule) => "rule",
                    Some(BasisKind::Policy) => "auto",
                    None => "owner",
                };
                let scoreboard = scoreboard_v2(&core, &pr, draft_info.as_ref().map(|(_, d, _)| d));
                let checker_effort = pr.checker_effort.clone();
                rules::mark_posted(
                    &mut pr,
                    rules::Ended {
                        head: head.clone(),
                        verdict: verdict.clone(),
                        review_id: review_id.clone(),
                        url: url.clone(),
                        by: None,
                        blocking: Some(blocking),
                        non_blocking: Some(non_blocking),
                        merge_risk: risk.clone(),
                        implementation,
                        tokens: None,
                        reviewers: Some(scoreboard),
                        checker_effort,
                    },
                    &now(),
                );
                pr.merge_risk = risk.clone();
                super::save(&mut core, &mut pr)?;
                let note = format!("{blocking} blocking, {non_blocking} non-blocking{}", risk.as_deref().map(|r| format!(", merge risk {r}")).unwrap_or_default());
                super::event(
                    &mut core,
                    &pr,
                    "posted",
                    json!({ "round": pr.round, "head": head, "verdict": verdict, "review_id": review_id, "note": note, "by": by_who, "effect": eff.effect.hex() }),
                    &Who::Hub,
                )?;
                if let (Some(d), Some(u)) = (super::docket_of(&core, key), url.as_deref()) {
                    core.append(&d, "link", &Who::Hub, None, json!({ "kind": "github-review", "url": u, "round": pr.round, "review_id": review_id }))?;
                }
                keep_round_v2(&mut core, &pr, preview_text.as_deref());
                core.review.attention.remove(key);
                core.review.check_now.notify_one();
                for r in pr.reviewers.values() {
                    if let Some(id) = r.run.as_deref().and_then(|s| RunId::parse(s).ok()) {
                        to_finish.push(id);
                    }
                }
                if let Some(id) = pr.checker_run.as_deref().and_then(|s| RunId::parse(s).ok()) {
                    to_finish.push(id);
                }
            }
            for id in to_finish {
                finish_run(shared, id);
            }
            Ok(())
        }
        EffectState::Failed => {
            let detail = eff.detail.as_deref().unwrap_or("unknown error");
            let text = format!("GitHub refused the review: {detail}");
            let mut core = shared.lock();
            set_attention(&mut core, key, Attention { kind: "error".into(), text, round: eff_round });
            Ok(())
        }
        EffectState::Invalidated => {
            match eff.reason {
                Some(ReasonCode::HeadMoved) => {
                    let mut core = shared.lock();
                    core.review.head_check_needed.insert(key.to_string());
                    core.review.check_now.notify_one();
                }
                Some(ReasonCode::PrClosed) => {
                    shared.lock().review.check_now.notify_one();
                }
                Some(ReasonCode::DraftChanged | ReasonCode::NewerVersion) => {}
                _ => {}
            }
            Ok(())
        }
        EffectState::Denied => {
            let mut core = shared.lock();
            if let Some(mut pr) = super::get(&core, key)?
                && pr.review_effect.as_deref() == Some(eff.effect.hex().as_str())
            {
                pr.review_effect = None;
                pr.reply_effects.clear();
                super::save(&mut core, &mut pr)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn is_current_reply(core: &Core, key: &str, eff_round: i64, eff_id: EffectId) -> Result<bool> {
    Ok(super::get(core, key)?.is_some_and(|pr| {
        if pr.round != eff_round {
            return false;
        }
        let parent = current_review_effect(core.store.conn(), &pr).ok().flatten().map(|r| r.effect_id);
        current_reply_effects(core.store.conn(), &pr, parent).ok().is_some_and(|rs| rs.iter().any(|r| r.effect_id == eff_id))
    }))
}

fn on_comment_reply(shared: &Shared, key: &str, eff_round: i64, eff: &EffectView) -> Result<()> {
    match eff.state {
        EffectState::Failed => {
            let mut core = shared.lock();
            if is_current_reply(&core, key, eff_round, eff.effect)? {
                let detail = eff.detail.as_deref().unwrap_or("unknown error");
                let text = format!("GitHub refused a review reply: {detail}");
                set_attention(&mut core, key, Attention { kind: "error".into(), text, round: eff_round });
            }
        }
        EffectState::Invalidated => {
            let mut core = shared.lock();
            let is_current = is_current_reply(&core, key, eff_round, eff.effect)?;
            let skip = matches!(eff.reason, Some(ReasonCode::DraftChanged | ReasonCode::NewerVersion | ReasonCode::StoodDown | ReasonCode::ParentFailed));
            let parent_stood_down = eff
                .parent
                .and_then(|pid| effects::get(core.store.conn(), pid).ok().flatten())
                .is_some_and(|p| matches!(p.reason, Some(ReasonCode::StoodDown | ReasonCode::DraftChanged | ReasonCode::NewerVersion)));
            if is_current && !skip && !parent_stood_down {
                let why = eff.detail.clone().or_else(|| eff.reason.as_ref().map(cs::word)).unwrap_or_else(|| "invalidated".into());
                let text = format!("a review reply wasn't sent ({why})");
                set_attention(&mut core, key, Attention { kind: "error".into(), text, round: eff_round });
            }
        }
        _ => {}
    }
    Ok(())
}

fn set_attention(core: &mut Core, key: &str, a: Attention) {
    let was = core.review.attention.get(key).cloned();
    if was.as_ref() != Some(&a) {
        core.review.attention.insert(key.to_string(), a.clone());
        if let Some(d) = super::docket_of(core, key) {
            let _ = core.append(&d, "observed", &Who::Hub, Some(a.text.clone()), json!({ "what": "review-attention", "kind": a.kind, "round": a.round }));
            let _ = core.events.send(json!({ "type": "review", "key": key, "kind": a.kind, "docket": d }));
        }
        core.live_changed();
    }
}

fn scoreboard_v2(core: &Core, e: &Pr, verified: Option<&Value>) -> Value {
    let mut out = serde_json::Map::new();
    for name in &e.round_reviewers {
        let Some(r) = e.reviewers.get(name) else { continue };
        let mut s = serde_json::Map::new();
        if let Some(d) = r.draft_review.as_deref().and_then(|dig| read_blob_text(core, dig)).and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
            s.insert("drafted".into(), json!(d["findings"].as_array().map_or(0, Vec::len)));
        }
        s.insert("effort".into(), json!(r.effort));
        if let Some(v) = verified {
            let fs = v["findings"].as_array().cloned().unwrap_or_default();
            let has = |f: &Value| f["found_by"].as_array().is_some_and(|a| a.iter().any(|x| x == name.as_str()));
            s.insert("kept".into(), json!(fs.iter().filter(|f| has(f)).count()));
            s.insert("only".into(), json!(fs.iter().filter(|f| f["found_by"].as_array().is_some_and(|a| a.len() == 1 && a[0] == name.as_str())).count()));
        }
        out.insert(name.clone(), Value::Object(s));
    }
    Value::Object(out)
}

fn keep_round_v2(core: &mut Core, e: &Pr, posted: Option<&str>) {
    let Some(docket) = super::docket_of(core, &e.key()) else { return };
    let round = e.round;
    let group = Some(format!("Round {round}"));
    struct KeepItem {
        title: String,
        name: String,
        bytes: Vec<u8>,
        role: &'static str,
        reviewer: Option<String>,
    }
    let mut items: Vec<KeepItem> = Vec::new();
    if let Some(text) = posted.filter(|t| !t.trim().is_empty()) {
        items.push(KeepItem { title: "The review as posted".into(), name: format!("round-{round}-posted.md"), bytes: text.as_bytes().to_vec(), role: "posted", reviewer: None });
    }
    for r in e.round_reviewer_list() {
        if let Some(dig) = &r.draft_report
            && let Some(bytes) = read_blob_bytes(core, dig)
            && !bytes.is_empty()
        {
            items.push(KeepItem { title: format!("{}'s report", r.name), name: format!("{}-report.md", r.name), bytes, role: "report", reviewer: Some(r.name.clone()) });
        }
        if let Some(dig) = &r.draft_review
            && let Some(bytes) = read_blob_bytes(core, dig)
            && !bytes.is_empty()
        {
            items.push(KeepItem { title: format!("{}'s draft review", r.name), name: format!("{}-review.json", r.name), bytes, role: "draft", reviewer: Some(r.name.clone()) });
        }
    }
    if let Ok(Some((text, _, _))) = verified_draft(core, e)
        && !text.is_empty()
    {
        items.push(KeepItem { title: "The checked review".into(), name: "review.verified.json".into(), bytes: text.into_bytes(), role: "checked", reviewer: None });
    }
    for item in items {
        let a = crate::artifacts::New {
            title: item.title,
            name: item.name,
            bytes: Some(item.bytes),
            url: None,
            source: "review".into(),
            group: group.clone(),
            extra: json!({ "round": round, "role": item.role, "reviewer": item.reviewer }),
        };
        if let Err(err) = crate::artifacts::attach(core, &docket, &Who::Hub, a) {
            say!("review: {}: keeping round {round}'s files: {err:#}", e.short());
        }
    }
}

// ---- RetryHandler for `"review"` (E14) ----

/// Look up a `review_prs` row case-insensitively by `op_key`'s PR slug or by
/// docket, returning `(stored_key, docket, Pr)`.
fn lookup_pr_conn(c: &rusqlite::Connection, op_key: &str, docket: &str) -> Result<Option<(String, Option<String>, Pr)>> {
    if let Some((pr_key, _)) = parse_review_op_key(op_key)
        && let Some((actual_key, d, body)) = c
            .query_row("SELECT key, docket, body FROM review_prs WHERE lower(key) = lower(?1)", [&pr_key], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, String>(2)?))
            })
            .optional()?
        && let Ok(pr) = serde_json::from_str::<Pr>(&body)
    {
        return Ok(Some((actual_key, d, pr)));
    }
    if let Some((actual_key, d, body)) = c
        .query_row("SELECT key, docket, body FROM review_prs WHERE docket = ?1", [docket], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, String>(2)?)))
        .optional()?
        && let Ok(pr) = serde_json::from_str::<Pr>(&body)
    {
        return Ok(Some((actual_key, d, pr)));
    }
    Ok(None)
}

/// Re-proposes a fresh `v<n+1>` of a `review_post` or `comment_reply` effect
/// inside `retry_in`'s transaction (E14): renders fresh from the
/// current admitted verified draft and head rather than re-sending an unchanged
/// refused payload.
pub struct ReviewRetryHandler;

impl RetryHandler for ReviewRetryHandler {
    fn retry(&self, tx: &mut Tx<'_>, s: &mut Signer<'_>, old: &EffectView, next_op_key: &str, at: &str) -> Result<Option<EffectId>> {
        // Refuse dead chains whose reason says the effect was superseded or
        // abandoned, and refuse effects from older rounds.
        if let Some(reason) = old.reason
            && matches!(reason, ReasonCode::DraftChanged | ReasonCode::DocketClosed | ReasonCode::NewerVersion | ReasonCode::StoodDown)
        {
            return Err(effects::refused(
                ErrorCode::InvalidState,
                format!("cannot retry {}: that effect ended with {} and is no longer current; preview the round again if needed", old.effect.short(), cs::word(&reason)),
            ));
        }
        // Refuse retrying an effect that is not the newest version of its chain.
        if let Some((base, ver)) = effects::parse_op_key(&old.op_key)
            && let Some((latest_v, latest_row)) = latest_version_for_base(tx.conn(), base)?
            && (latest_v > ver || latest_row.effect_id != old.effect)
        {
            return Err(effects::refused(
                ErrorCode::InvalidState,
                format!("cannot retry {}: version {} ({}) is already newer than v{ver}", old.effect.short(), latest_row.op_key, latest_row.effect_id.short()),
            ));
        }
        let old_payload = effects::payload_of(tx.conn(), &old.payload)?;
        let pr_row = lookup_pr_conn(tx.conn(), &old.op_key, &old.docket)?;
        if let Some((_, _, ref pr)) = pr_row
            && let Some((_, eff_round)) = parse_review_op_key(&old.op_key)
            && eff_round != pr.round
        {
            return Err(effects::refused(ErrorCode::InvalidState, format!("cannot retry {}: it belongs to round {eff_round}, not current round {}", old.effect.short(), pr.round)));
        }

        if old.kind == EffectKind::ReviewPost {
            let (_actual_key, _docket, pr) =
                pr_row.ok_or_else(|| effects::refused(ErrorCode::InvalidState, format!("no tracked PR found for review effect {}", old.effect.short())))?;
            if pr.state != "reviewing" {
                return Err(effects::refused(ErrorCode::InvalidState, format!("{} has no round in progress; cannot retry {}", pr.short(), old.effect.short())));
            }
            // Refuse when any review_post for this round is already Confirmed, Sending, or Unknown.
            if let Some(row) = blocking_round_review_post(tx.conn(), &pr.repo, pr.pr, pr.round)? {
                return Err(effects::refused(
                    ErrorCode::InvalidState,
                    format!("cannot retry {}: round {} already has a {:?} review post ({})", old.effect.short(), pr.round, row.state, row.effect_id.short()),
                ));
            }
            let head = pr.round_head.clone().ok_or_else(|| effects::refused(ErrorCode::InvalidState, format!("{} has no round head", pr.short())))?;
            // Refuse when the old payload was rendered for a different head than the round's current head.
            if let Payload::ReviewPost { head: old_head, .. } = &old_payload
                && old_head.as_str() != head
            {
                return Err(effects::refused(
                    ErrorCode::InvalidState,
                    format!(
                        "cannot retry {}: it was rendered for head {}, not current round head {}; preview the round again",
                        old.effect.short(),
                        short(old_head.as_str()),
                        short(&head)
                    ),
                ));
            }
            let head_oid = GitOid::parse(&head).map_err(|err| effects::refused(ErrorCode::InvalidState, format!("invalid round head {head:?}: {err}")))?;
            let (_, draft, checker_run) = verified_draft_conn(tx.conn(), &pr)?.ok_or_else(|| {
                effects::refused(ErrorCode::InvalidState, format!("no current checked review for {} round {} at {}; preview again", pr.short(), pr.round, short(&head)))
            })?;
            let risk = post::check(&draft, false).map_err(|m| effects::refused(ErrorCode::InvalidState, m))?;
            let diff = context_inputs(&pr).into_iter().find(|i| i.name == "pr.diff").and_then(|i| read_blob_text_conn(tx.conn(), i.digest.as_str())).unwrap_or_default();
            let lines = post::right_lines(&diff);
            let me: String = tx.conn().query_row("SELECT v FROM meta WHERE k = 'review.gh_login'", [], |r| r.get(0)).optional()?.unwrap_or_default();
            let (by, checked_by) = byline_names_for(&pr, "Claude Code");

            let repo_lower = pr.repo.to_ascii_lowercase();
            let base = review_post_base(&repo_lower, pr.pr, pr.round, &head);
            let (ver, fresh_op_key) = match effects::parse_op_key(next_op_key) {
                Some((nb, nv)) if nb == base => {
                    let latest = latest_version_for_base(tx.conn(), &base)?.map_or(0, |(v, _)| v);
                    let v = nv.max(latest + 1);
                    (v, format!("{base}:v{v}"))
                }
                _ => {
                    let v = latest_version_for_base(tx.conn(), &base)?.map_or(1, |(v, _)| v + 1);
                    (v, format!("{base}:v{v}"))
                }
            };
            let marker = format!("round={} head={} v={ver}", pr.round, head);
            let byline = Byline { by: &by, checked_by: checked_by.as_deref(), marker: Some(&marker), me: &me };
            let rendered = post::render(&draft, &byline, &head, &lines, risk.as_deref());
            let new_payload = Payload::ReviewPost { repo: repo_lower.clone(), pr: pr.pr as u64, head: head_oid, marker, review: rendered.payload };
            let new_id = effects::propose_at(
                tx,
                s,
                &Proposal {
                    op_key: fresh_op_key,
                    controller: "review",
                    docket: old.docket.clone(),
                    run: checker_run.or(old.run),
                    repo: repo_lower.clone(),
                    target: format!("{repo_lower}#{}", pr.pr),
                    payload: new_payload,
                    parent: None,
                },
                at,
            )?;

            // Propose fresh comment_reply children from the newly rendered draft.
            // Effect pointers are resolved from the ledger, so
            // ReviewRetryHandler never mutates `review_prs` behind `review::lock`
            // or `Store`'s parsed-PR cache.
            for (id_val, body) in &rendered.replies {
                let Some(reply_to) = id_val.as_u64().or_else(|| id_val.as_str().and_then(|x| x.parse().ok())) else {
                    continue;
                };
                let rbase = reply_base(&repo_lower, pr.pr, pr.round, reply_to);
                let latest = latest_version_for_base(tx.conn(), &rbase)?.map_or(0, |(v, _)| v);
                let rver = (latest + 1).max(ver);
                let rop_key = format!("{rbase}:v{rver}");
                let rbody = format!("{body}\n\n{}", effect_marker(&rop_key));
                let rpayload = Payload::CommentReply { repo: repo_lower.clone(), pr: pr.pr as u64, reply_to, body: rbody };
                effects::propose_at(
                    tx,
                    s,
                    &Proposal {
                        op_key: rop_key,
                        controller: "review",
                        docket: old.docket.clone(),
                        run: checker_run.or(old.run),
                        repo: repo_lower.clone(),
                        target: format!("{repo_lower}#{}", pr.pr),
                        payload: rpayload,
                        parent: Some(new_id),
                    },
                    at,
                )?;
            }

            return Ok(Some(new_id));
        }

        if old.kind != EffectKind::CommentReply {
            return Err(effects::refused(ErrorCode::InvalidState, format!("ReviewRetryHandler does not handle {:?} effects", old.kind)));
        }

        // A reply retry renders fresh from the current verified draft or
        // refuses; requires matching round (checked above), a Confirmed parent
        // review, and that comment_id still present in the current draft.
        let (_actual_key, _docket, pr) = pr_row.ok_or_else(|| effects::refused(ErrorCode::InvalidState, format!("no tracked PR found for reply effect {}", old.effect.short())))?;
        let parent_id =
            old.parent.ok_or_else(|| effects::refused(ErrorCode::InvalidState, format!("cannot retry reply {}: it has no parent review effect", old.effect.short())))?;
        let parent_row = effects::get(tx.conn(), parent_id)?
            .ok_or_else(|| effects::refused(ErrorCode::InvalidState, format!("cannot retry reply {}: parent review {} not found", old.effect.short(), parent_id.short())))?;
        if parent_row.state != EffectState::Confirmed {
            return Err(effects::refused(
                ErrorCode::InvalidState,
                format!("cannot retry reply {}: parent review {} is {:?}, not confirmed", old.effect.short(), parent_id.short(), parent_row.state),
            ));
        }
        let Payload::CommentReply { repo, pr: pr_num, reply_to, .. } = &old_payload else {
            return Err(effects::refused(ErrorCode::InvalidState, format!("unexpected payload for comment_reply {}", old.effect.short())));
        };
        let (_, draft, _) = verified_draft_conn(tx.conn(), &pr)?.ok_or_else(|| {
            effects::refused(ErrorCode::InvalidState, format!("cannot retry reply {}: no current checked review for {} round {}", old.effect.short(), pr.short(), pr.round))
        })?;
        let head = pr.round_head.as_deref().unwrap_or("");
        let me: String = tx.conn().query_row("SELECT v FROM meta WHERE k = 'review.gh_login'", [], |r| r.get(0)).optional()?.unwrap_or_default();
        let (by, checked_by) = byline_names_for(&pr, "Claude Code");
        let byline = Byline { by: &by, checked_by: checked_by.as_deref(), marker: None, me: &me };
        let rendered = post::render(&draft, &byline, head, &std::collections::HashSet::new(), None);
        let fresh_body = rendered
            .replies
            .iter()
            .find_map(|(id_val, body)| {
                let n = id_val.as_u64().or_else(|| id_val.as_str().and_then(|x| x.parse().ok()))?;
                (n == *reply_to).then(|| body.clone())
            })
            .ok_or_else(|| {
                effects::refused(
                    ErrorCode::InvalidState,
                    format!("cannot retry reply {}: the current checked review no longer has a reply to comment {reply_to}", old.effect.short()),
                )
            })?;
        let new_payload = Payload::CommentReply { repo: repo.clone(), pr: *pr_num, reply_to: *reply_to, body: format!("{fresh_body}\n\n{}", effect_marker(next_op_key)) };
        let new_id = effects::propose_at(
            tx,
            s,
            &Proposal {
                op_key: next_op_key.to_string(),
                controller: "review",
                docket: old.docket.clone(),
                run: old.run,
                repo: old.repo.clone(),
                target: old.target.clone(),
                payload: new_payload,
                parent: Some(parent_id),
            },
            at,
        )?;
        Ok(Some(new_id))
    }
}

// ---- Dismiss, close, cleanup ----

/// Dismiss a v2 round without posting anything to GitHub.
pub async fn dismiss(shared: &Shared, key: &str) -> Result<Value> {
    let mut e = super::get(&shared.lock(), key)?.ok_or_else(|| anyhow!("{key} isn't tracked"))?;
    if e.state != "reviewing" {
        bail!("{} has no round in progress", e.short());
    }
    // Check and invalidate atomically under one hub lock so a Sending race
    // cannot record DISMISSED while GitHub gets the review.
    let already = {
        let mut core = shared.lock();
        if let Some(row) = current_review_effect(core.store.conn(), &e)?
            && row.state == EffectState::Confirmed
        {
            let url = row.receipt.as_ref().and_then(|r| match r {
                ProviderReceipt::Review { url, .. } => Some(url.clone()),
                _ => None,
            });
            Some(json!({ "already": true, "message": "already posted", "effect": row.effect_id.hex(), "round": e.round, "url": url }))
        } else {
            // Call `invalidate_open_effects` unconditionally when the
            // round is not confirmed (bails on Sending/Unknown and invalidates
            // every open Proposed/Authorized review_post of the round).
            invalidate_open_effects(&mut core, &mut e, ReasonCode::StoodDown)?;
            None
        }
    };
    if let Some(v) = already {
        effects::wake_publisher();
        return Ok(v);
    }
    close_runs(shared, &e, "round dismissed");
    let head = e.round_head.clone();
    let mut core = shared.lock();
    let verified = verified_draft(&core, &e)?.map(|(_, d, _)| d);
    let scoreboard = scoreboard_v2(&core, &e, verified.as_ref());
    let implementation = verified.as_ref().and_then(|d| d["implementation"].as_str()).map(rounds::one_line);
    let checker_effort = e.checker_effort.clone();
    rules::mark_posted(
        &mut e,
        rules::Ended {
            head: head.clone(),
            verdict: "DISMISSED".into(),
            by: Some("you".into()),
            implementation,
            tokens: None,
            reviewers: Some(scoreboard),
            checker_effort,
            ..Default::default()
        },
        &now(),
    );
    super::save(&mut core, &mut e)?;
    super::event(&mut core, &e, "dismissed", json!({ "round": e.round, "head": head }), &Who::Owner)?;
    keep_round_v2(&mut core, &e, None);
    core.review.attention.remove(key);
    core.review.check_now.notify_one();
    Ok(json!({ "dismissed": true, "round": e.round }))
}

/// End any still-live v2 runs for `e` (finish those with admitted required
/// results, cancel the rest).
pub fn close_runs(shared: &Shared, e: &Pr, reason: &str) {
    let mut runs: Vec<(RunId, bool)> = Vec::new();
    for r in e.reviewers.values() {
        if let Some(id) = r.run.as_deref().and_then(|s| RunId::parse(s).ok()) {
            runs.push((id, r.draft_review.is_some()));
        }
    }
    if let Some(id) = e.checker_run.as_deref().and_then(|s| RunId::parse(s).ok()) {
        let has_verified = {
            let core = shared.lock();
            results::latest_admitted(core.store.conn(), id, "verified").ok().flatten().is_some()
        };
        runs.push((id, has_verified));
    }
    for (id, has_res) in runs {
        if has_res {
            finish_run(shared, id);
        } else {
            cancel_run(shared, id, reason);
        }
    }
}

/// Clean up a merged or closed v2 PR: finish/cancel any live runs, invalidate
/// any open effects, delete round refs in the hub's checkout, and mark cleaned.
pub async fn cleanup(shared: &Shared, key: &str) -> Result<()> {
    let cfg = super::config(shared)?;
    let mut e = super::get(&shared.lock(), key)?.ok_or_else(|| anyhow!("{key} isn't tracked"))?;
    close_runs(shared, &e, "PR finished");
    if let Some(checkout) = crate::control::bundles::resolve_repo_dir(&e.repo, cfg.repos.get(&e.repo).map(|r| r.checkout.as_path()), &crate::paths::state_dir()) {
        for ns in ["wheelhouse", "rex-reviewer"] {
            let refs = rounds::git(&checkout, &["for-each-ref", "--format=%(refname)", &format!("refs/{ns}/pr-{}/", e.pr)]).await.unwrap_or_default();
            for r in refs.lines().filter(|l| !l.is_empty()) {
                let _ = rounds::git(&checkout, &["update-ref", "-d", r]).await;
            }
        }
    }
    let mut core = shared.lock();
    invalidate_open_effects(&mut core, &mut e, ReasonCode::DocketClosed)?;
    e.state = "cleaned".into();
    e.pane = None;
    e.checker_pane = None;
    e.phase = None;
    e.cleaned_at = Some(now());
    super::save(&mut core, &mut e)?;
    super::event(&mut core, &e, "cleaned", json!({}), &Who::Hub)?;
    core.review.attention.remove(key);
    Ok(())
}

#[cfg(test)]
#[path = "v2_tests.rs"]
mod tests;
