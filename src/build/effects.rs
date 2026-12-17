//! Build's outward effects, `build::on_effect` hook, and `RetryHandler`
//! (docs/fleet-v2.md §25.3, §25.8, §25.9, §26.9, M4-E):
//!
//! - Opening a PR proposes a chain in one transaction: `push` -> `pr_create` ->
//!   `reviewers_request` (using `ParentRef` for the PR number). Approving the
//!   open gate authorizes the whole chain with one `Basis` after Build's E2 checks.
//! - Pushing an address round proposes a chain: `push` (with `lease` on
//!   `pushed_head` and `rewrite: true` after a rebase) -> each `comment_reply`
//!   -> `issue_comment` -> `reviewers_request`. Approving the push gate
//!   authorizes the whole chain with one `Basis`.
//! - [`on_effect`] / [`BuildEffectHook`] handles every settled effect idempotently
//!   with no hub lock held across awaits, implementing §25.8 and §25.9.
//! - [`BuildRetryHandler`] handles owner `retry` (including E14 from `Unknown`
//!   at `MAX_SENDS`) inside the same transaction.

use anyhow::{Result, anyhow, bail};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::address;
use super::config::Config;
use super::steps::{self, att, short};
use super::{Attention, Task, plan, prereview, v2};
use crate::control::effects::{self, Proposal, RetryHandler};
use crate::control::hooks::{self, BoxFuture, EffectHook};
use crate::control::publisher::{self, Credential as _};
use crate::control::store as cs;
use crate::execution::codes::{ErrorCode, ReasonCode};
use crate::execution::effect::{Basis, BasisKind, EffectKind, EffectState, EffectView, ParentField, ParentRef, Payload, PrRef, ProviderReceipt, effect_marker};
use crate::execution::ids::{Digest, EffectId, GitOid, RunId};
use crate::hub::{Shared, Signer, Who};
use crate::store::Tx;

/// Tracked open-PR effect chain stored in `Task.extra["v2_open_chain"]`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OpenChain {
    pub version: u32,
    pub head: String,
    pub branch: String,
    pub push: EffectId,
    pub push_digest: Digest,
    pub pr_create: EffectId,
    pub pr_body_digest: Digest,
    pub pr_title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewers_request: Option<EffectId>,
}

impl OpenChain {
    fn all_ids(&self) -> Vec<EffectId> {
        let mut out = vec![self.push, self.pr_create];
        if let Some(rr) = self.reviewers_request {
            out.push(rr);
        }
        out
    }

    fn contains(&self, id: EffectId) -> bool {
        self.push == id || self.pr_create == id || self.reviewers_request == Some(id)
    }
}

/// Tracked address-round effect chain stored in `Task.extra["v2_address_chain"]`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AddressChain {
    pub round: i64,
    pub version: u32,
    pub head: String,
    pub branch: String,
    pub root: EffectId,
    pub root_digest: Digest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push: Option<EffectId>,
    #[serde(default)]
    pub replies: Vec<EffectId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_comment: Option<EffectId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewers_request: Option<EffectId>,
    #[serde(default)]
    pub confirmed: BTreeSet<String>,
    #[serde(default)]
    pub failed_replies: BTreeSet<String>,
}

impl AddressChain {
    /// Blocking effects that must settle before the round finishes (everything
    /// except `reviewers_request`, which §25.9 says never blocks).
    fn blocking_ids(&self) -> Vec<EffectId> {
        let mut out = Vec::new();
        if let Some(p) = self.push {
            out.push(p);
        }
        out.extend(self.replies.iter().copied());
        if let Some(ic) = self.issue_comment {
            out.push(ic);
        }
        out
    }

    fn all_ids(&self) -> Vec<EffectId> {
        let mut out = self.blocking_ids();
        if let Some(rr) = self.reviewers_request {
            out.push(rr);
        }
        out
    }

    fn contains(&self, id: EffectId) -> bool {
        self.push == Some(id) || self.replies.contains(&id) || self.issue_comment == Some(id) || self.reviewers_request == Some(id)
    }

    /// True when the push (if any) confirmed and every reply / `issue_comment`
    /// has settled (either Confirmed, or permanently Failed/Denied so a 404 on
    /// a deleted comment does not hold the round open forever).
    fn all_blocking_settled(&self) -> bool {
        if let Some(p) = self.push
            && !self.confirmed.contains(&p.hex())
        {
            return false;
        }
        if self.push.is_none() && self.replies.is_empty() && self.issue_comment.is_none() {
            return self.reviewers_request.is_none_or(|r| self.confirmed.contains(&r.hex()));
        }
        let reply_settled = |id: &EffectId| {
            let h = id.hex();
            self.confirmed.contains(&h) || self.failed_replies.contains(&h)
        };
        self.replies.iter().all(reply_settled) && self.issue_comment.as_ref().is_none_or(reply_settled)
    }
}

fn open_chain(t: &Task) -> Option<OpenChain> {
    t.extra.get("v2_open_chain").and_then(|v| serde_json::from_value(v.clone()).ok())
}

fn set_open_chain(t: &mut Task, c: Option<&OpenChain>) {
    match c {
        Some(v) => {
            t.extra.insert("v2_open_chain".into(), serde_json::to_value(v).unwrap_or(Value::Null));
        }
        None => {
            t.extra.remove("v2_open_chain");
        }
    }
}

fn address_chain(t: &Task) -> Option<AddressChain> {
    t.extra.get("v2_address_chain").and_then(|v| serde_json::from_value(v.clone()).ok())
}

fn set_address_chain(t: &mut Task, c: Option<&AddressChain>) {
    match c {
        Some(v) => {
            t.extra.insert("v2_address_chain".into(), serde_json::to_value(v).unwrap_or(Value::Null));
        }
        None => {
            t.extra.remove("v2_address_chain");
        }
    }
}

fn handled_effect_set(t: &Task) -> BTreeSet<String> {
    t.extra.get("v2_handled_effects").and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

fn mark_effect_recorded(t: &mut Task, key: &str) -> bool {
    let mut set = handled_effect_set(t);
    if !set.insert(key.to_string()) {
        return false;
    }
    t.extra.insert("v2_handled_effects".into(), json!(set.into_iter().collect::<Vec<_>>()));
    true
}

/// Find the next unused version `v<n>` for an `op_key` base in `exec_effects`.
fn next_version(c: &Connection, base: &str) -> Result<u32> {
    let pat = format!("{base}:v%");
    let mut st = c.prepare("SELECT op_key FROM exec_effects WHERE op_key LIKE ?1")?;
    let keys: Vec<String> = st.query_map([pat], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    let mut max_v = 0u32;
    for k in keys {
        if let Some((b, v)) = effects::parse_op_key(&k)
            && b == base
            && v > max_v
        {
            max_v = v;
        }
    }
    Ok(max_v + 1)
}

fn builder_run_id(t: &Task) -> Option<RunId> {
    t.extra.get("v2_builder_run").and_then(Value::as_str).and_then(|s| RunId::parse(s).ok())
}

fn agent_display(agent: &str) -> &'static str {
    match agent {
        "claude" => "Claude Code",
        "codex" => "Codex",
        "agy" => "Antigravity",
        "pi" => "Pi",
        _ => "Agent",
    }
}

/// Render the full PR body (`closes` + draft body + plan block + footer),
/// matching `legacy_open_pr`.
fn render_pr_body(shared: &Shared, cfg: &Config, t: &Task, body: &str, login: &str) -> Result<String> {
    let mode = cfg.repos.get(&t.repo).and_then(|r| r.plan.clone()).unwrap_or_else(|| "full".into());
    let mut full = String::new();
    if let Some(c) = steps::closes(t)
        && !body.contains(&c)
    {
        full.push_str(&format!("{c}\n\n"));
    }
    full.push_str(body);
    if mode != "off" {
        let intent = {
            let core = shared.lock();
            core.store.state(&t.docket)?.and_then(|s| s.intent.map(|i| i.body)).unwrap_or_default()
        };
        let p = plan::parse(t.plan.as_deref().unwrap_or(""));
        let decided: Vec<plan::Decided> = t
            .decisions
            .iter()
            .map(|(id, d)| plan::Decided {
                id: id.clone(),
                question: d.question.clone(),
                answer: d
                    .answer
                    .as_ref()
                    .and_then(|a| a["label"].as_str().map(str::to_string))
                    .map(|l| if l == "Another answer" { d.answer.as_ref().and_then(|a| a["text"].as_str()).unwrap_or("").to_string() } else { l }),
                by: d.answer.as_ref().map(|a| if a["stood"] == true { "stood".into() } else { "you".into() }),
                note: d.answer.as_ref().and_then(|a| a["text"].as_str().map(str::to_string)),
            })
            .collect();
        full.push_str("\n\n");
        full.push_str(&plan::block(&t.key, &crate::images::for_github(&intent), p.get("Notes"), &decided, &format!("@{login}"), &mode));
    }
    let record = shared.lock().store.state(&t.docket)?.map(|s| s.head.chars().take(8).collect::<String>()).unwrap_or_default();
    full.push_str(&format!(
        "\n\n---\n\n<div align=\"right\"><sub><i>{} on behalf of @{login} · checked by {} · Wheelhouse {} @ {record}</i></sub></div>",
        agent_display(&t.builder.agent),
        agent_display(&t.checker.agent),
        t.docket
    ));
    Ok(full)
}

// ---- Open PR effect chain (§25.8, §26.9) ----

/// Propose the open-PR effect chain (`push` -> `pr_create` -> optional
/// `reviewers_request` with `ParentRef`), then either authorize immediately
/// (when `gates.open == "auto"` and witnessed checks pass) or ask the owner.
pub async fn propose_and_ask_open(shared: &Shared, cfg: &Config, t: &mut Task) -> Result<()> {
    let branch = t.branch.clone().unwrap_or_default();
    let base = t.base.clone().unwrap_or_else(|| "main".into());
    if branch.is_empty() || branch == base {
        bail!("the Build's branch is its base; nothing was proposed");
    }
    let head = t.checked_head.clone().ok_or_else(|| anyhow!("no checked head to open"))?;
    let head_oid = GitOid::parse(&head).map_err(|e| anyhow!("invalid head {head:?}: {e}"))?;
    let rb = v2::built_bundle(t).ok_or_else(|| anyhow!("no verified return bundle for {head}"))?;
    let pr_text = t.extra.get("v2_pr_json_text").and_then(Value::as_str).unwrap_or("");
    let prj: Value = serde_json::from_str(pr_text).unwrap_or_default();
    let title = prj["title"].as_str().unwrap_or("").trim().to_string();
    let draft_body = plan::strip(prj["body"].as_str().unwrap_or(""));
    if title.is_empty() || draft_body.is_empty() {
        bail!(".tmp/pr.json has no title and body; nothing was proposed");
    }
    let fp = crate::review::post::first_person(&json!({ "verdict": title, "checked": draft_body }));
    if !fp.is_empty() {
        bail!("the PR draft speaks in the first person ({}); nothing was proposed", fp.join(" · "));
    }

    let login = super::github_login(shared).await;
    let full_body = render_pr_body(shared, cfg, t, &draft_body, &login)?;
    let pr_body_bytes = full_body.as_bytes().to_vec();
    let pr_body_digest = Digest::of(&pr_body_bytes);
    let lease = t.pushed_head.as_deref().and_then(|s| GitOid::parse(s).ok());
    let run_id = builder_run_id(t);
    let reviewers = cfg.pr_reviewers.clone();
    let pr_draft = cfg.pr_draft;

    // Propose push -> pr_create -> reviewers_request in ONE transaction.
    let chain = {
        let mut core = shared.lock();
        let at = core.clock.wall();
        let (chain, _) = core.commit(&[Who::Hub], |tx, s| {
            tx.put_blob(pr_body_digest.hex(), &pr_body_bytes, &at)?;
            let push_base = format!("build:{}:open:push:{branch}:{head}", t.docket);
            let pr_base = format!("build:{}:open:pr:{branch}", t.docket);
            let rr_base = format!("build:{}:open:rerequest", t.docket);
            let v = next_version(tx.conn(), &push_base)?.max(next_version(tx.conn(), &pr_base)?).max(next_version(tx.conn(), &rr_base)?);

            let push_payload =
                Payload::Push { repo: t.repo.clone(), branch: branch.clone(), new: head_oid.clone(), bundle: rb.digest.clone(), lease: lease.clone(), rewrite: false };
            let push_digest = push_payload.digest();
            let push_id = effects::propose_at(
                tx,
                s,
                &Proposal {
                    op_key: format!("{push_base}:v{v}"),
                    controller: "build",
                    docket: t.docket.clone(),
                    run: run_id,
                    repo: t.repo.clone(),
                    target: format!("{} refs/heads/{branch}", t.repo.to_ascii_lowercase()),
                    payload: push_payload,
                    parent: None,
                },
                &at,
            )?;

            let pr_payload = Payload::PrCreate {
                repo: t.repo.clone(),
                base: base.clone(),
                branch: branch.clone(),
                head: head_oid.clone(),
                title: title.clone(),
                body: pr_body_digest.clone(),
                draft: pr_draft,
            };
            let pr_id = effects::propose_at(
                tx,
                s,
                &Proposal {
                    op_key: format!("{pr_base}:v{v}"),
                    controller: "build",
                    docket: t.docket.clone(),
                    run: run_id,
                    repo: t.repo.clone(),
                    target: format!("{} ({branch})", t.repo.to_ascii_lowercase()),
                    payload: pr_payload,
                    parent: Some(push_id),
                },
                &at,
            )?;

            let rr_id = if !reviewers.is_empty() {
                let rr_payload =
                    Payload::ReviewersRequest { repo: t.repo.clone(), pr: PrRef::Parent(ParentRef { from_parent: ParentField::PrNumber }), reviewers: reviewers.clone() };
                Some(effects::propose_at(
                    tx,
                    s,
                    &Proposal {
                        op_key: format!("{rr_base}:v{v}"),
                        controller: "build",
                        docket: t.docket.clone(),
                        run: run_id,
                        repo: t.repo.clone(),
                        target: String::new(),
                        payload: rr_payload,
                        parent: Some(pr_id),
                    },
                    &at,
                )?)
            } else {
                None
            };

            Ok(OpenChain {
                version: v,
                head: head.clone(),
                branch: branch.clone(),
                push: push_id,
                push_digest,
                pr_create: pr_id,
                pr_body_digest: pr_body_digest.clone(),
                pr_title: title.clone(),
                reviewers_request: rr_id,
            })
        })?;
        chain
    };

    set_open_chain(t, Some(&chain));
    t.extra.insert("asked_pr".into(), json!(chain.pr_body_digest.as_str()));

    if cfg.gate("open") == "auto" && steps::checks_ok(shared, cfg, t, &head).is_ok() {
        let mut core = shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let basis = Basis { kind: BasisKind::Policy, entry: None, detail: "gates.open = auto in build.lua".into() };
            effects::authorize_checked(tx, s, chain.push, basis, Some(&chain.push_digest), &at)
        })?;
        drop(core);
        effects::wake_publisher();
        t.approved_head = Some(head);
        t.phase = Some("opening".into());
        return Ok(());
    }

    // Build the open-gate ask message.
    let commits = t.extra.get("v2_commits_log").and_then(Value::as_str).unwrap_or("");
    let n = commits.lines().count();
    let c = t.last_check.clone().unwrap_or_default();
    let left: Vec<String> = c["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|f| format!("- {} ({}): {}", f["id"].as_str().unwrap_or("?"), f["severity"].as_str().unwrap_or("?"), f["what"].as_str().unwrap_or("")))
        .collect();
    let mut subject = format!("{} · ready to open · {n} commit{}, checked", t.key, if n == 1 { "" } else { "s" });
    if !left.is_empty() && c["verdict"] == "fix" {
        subject.push_str(&format!(", {} finding{} left", left.len(), if left.len() == 1 { "" } else { "s" }));
    }
    let mut body = format!("{title}\n\n{draft_body}\n\nCommits:\n");
    for l in commits.lines() {
        body.push_str(&format!("- {l}\n"));
    }
    if let Some(s) = c["summary"].as_str() {
        body.push_str(&format!("\nThe checker: {s}\n"));
    }
    if !left.is_empty() {
        body.push_str(&format!("\nFindings:\n{}\n", left.join("\n")));
    }
    if let Some(p) = prereview::summary(t) {
        body.push_str(&p);
    }
    if !steps::specs(cfg, t).is_empty() {
        match steps::checks_ok(shared, cfg, t, &head) {
            Ok(()) => body.push_str(&format!("\nWitnessed checks: passed at {} (the hub ran them itself).\n", short(&head))),
            Err(why) => body.push_str(&format!("\nWitnessed checks: {why} at {}. Open PR opens it anyway, on your word, and the record says so.\n", short(&head))),
        }
    }
    body.push_str(&format!(
        "\nOpen PR authorizes pushing {branch} at {} and opening it {}on {} with the plan attached. Needs changes sends your words to the builder.",
        short(&head),
        if cfg.pr_draft { "as a draft " } else { "" },
        t.repo
    ));
    t.phase = Some("open_gate".into());
    steps::send_ask(shared, t, "open", &subject, &body, &["Open PR", "Needs changes", "Discard"])
}

/// Build's E2 checks and whole-chain authorization when the owner clicks "Open PR" (§25.8).
pub async fn authorize_open(shared: &Shared, cfg: &Config, t: &mut Task) -> Result<()> {
    let chain = open_chain(t).ok_or_else(|| anyhow!("no proposed open-PR effect chain for {}", t.docket))?;
    let head = t.checked_head.clone().ok_or_else(|| anyhow!("no checked head"))?;
    if head != chain.head || t.built_head.as_deref() != Some(head.as_str()) {
        bail!("approved head {} does not match proposed push tip {}", short(&head), short(&chain.head));
    }
    if let Some(pr_text) = t.extra.get("v2_pr_json_text").and_then(Value::as_str)
        && let Ok(pr_val) = serde_json::from_str::<Value>(pr_text)
        && let Some(cur_title) = pr_val["title"].as_str()
    {
        if !crate::review::post::first_person(&json!({ "verdict": cur_title })).is_empty() {
            bail!("PR title speaks in the first person");
        }
        if cur_title.trim() != chain.pr_title {
            bail!("PR title changed since the open ask");
        }
    }
    let over = steps::checks_ok(shared, cfg, t, &head).err();
    if over.is_some() {
        t.extra.insert("checks_override".into(), json!(head));
    }

    // Verify stored push and pr_create payloads inside the authorizing transaction (§25.8 E2 checks).
    {
        let mut core = shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Owner, Who::Hub], |tx, s| {
            let push_row = effects::get(tx.conn(), chain.push)?.ok_or_else(|| anyhow!("push effect missing"))?;
            let pr_row = effects::get(tx.conn(), chain.pr_create)?.ok_or_else(|| anyhow!("pr_create effect missing"))?;
            let push_p = effects::payload_of(tx.conn(), &push_row.payload)?;
            let pr_p = effects::payload_of(tx.conn(), &pr_row.payload)?;
            match &push_p {
                Payload::Push { new, .. } if new.as_str() == head => {}
                _ => bail!("push payload tip does not match approved head {}", short(&head)),
            }
            match &pr_p {
                Payload::PrCreate { title, body, .. } if title == &chain.pr_title && body == &chain.pr_body_digest => {
                    let fp = crate::review::post::first_person(&json!({ "verdict": title }));
                    if !fp.is_empty() {
                        bail!("PR title speaks in the first person");
                    }
                }
                _ => bail!("PR payload title or body digest changed since the open ask"),
            }

            let approval = s.sign(
                tx,
                &t.docket,
                "approval",
                &Who::Owner,
                None,
                json!({
                    "what": "open-pr",
                    "gate": "open",
                    "head": head,
                    "branch": chain.branch,
                    "over_checks": over,
                    "effect": chain.push.hex(),
                    "seen": chain.push_digest.as_str(),
                }),
                Vec::new(),
            )?;
            let stored = tx.append_staged(&approval)?;
            let approval_id = stored.id;

            let basis = Basis { kind: BasisKind::Approval, entry: Some(approval_id), detail: "you approved opening the PR".into() };
            effects::authorize_checked(tx, s, chain.push, basis, Some(&chain.push_digest), &at)?;
            Ok(())
        })?;
    }
    effects::wake_publisher();
    t.approved_head = Some(head);
    t.phase = Some("opening".into());
    Ok(())
}

/// Invalidate every non-terminal member of the open-PR effect chain.
pub fn invalidate_open(shared: &Shared, t: &mut Task, why: ReasonCode) -> Result<()> {
    let Some(chain) = open_chain(t) else { return Ok(()) };
    let mut core = shared.lock();
    let at = core.clock.wall();
    core.commit(&[Who::Hub], |tx, s| {
        for id in chain.all_ids() {
            if let Some(row) = effects::get(tx.conn(), id)?
                && matches!(row.state, EffectState::Proposed | EffectState::Authorized)
            {
                effects::invalidate_at(tx, s, id, why, &at)?;
            }
        }
        Ok(())
    })?;
    Ok(())
}

/// Step while `phase == "opening"`: wait for the publisher to confirm the chain
/// and drive `on_effect`. Surface attention if an effect is Unknown past 10 min.
pub async fn step_opening(shared: &Shared, _cfg: &Config, t: &mut Task) -> Result<Option<Attention>> {
    let Some(chain) = open_chain(t) else {
        return Ok(None);
    };
    let core = shared.lock();
    let c = core.store.conn();
    if let Ok(Some(pr_row)) = effects::get(c, chain.pr_create)
        && pr_row.state == EffectState::Unknown
    {
        return Ok(att("effect-unknown", format!("{}'s PR may have opened: GitHub didn't answer. Look, then resolve it.", t.docket)));
    }
    if let Ok(Some(push_row)) = effects::get(c, chain.push)
        && push_row.state == EffectState::Unknown
    {
        return Ok(att("effect-unknown", format!("{}'s push to {} is unknown: GitHub didn't answer.", t.docket, chain.branch)));
    }
    Ok(None)
}

// ---- Address round effect chain (§25.8, §26.9) ----

/// Propose the address-round effect chain (`push` -> `comment_reply`... ->
/// `issue_comment` -> `reviewers_request`), then either auto-authorize or ask
/// the owner at the push gate.
pub async fn propose_and_ask_push(shared: &Shared, cfg: &Config, t: &mut Task) -> Result<()> {
    let branch = t.branch.clone().unwrap_or_default();
    let head = t.checked_head.clone().ok_or_else(|| anyhow!("no checked head for address round"))?;
    let head_oid = GitOid::parse(&head).map_err(|e| anyhow!("invalid head {head:?}: {e}"))?;
    let rb = v2::built_bundle(t).ok_or_else(|| anyhow!("no verified return bundle for address round"))?;
    let open = t.round.as_ref().and_then(|r| r.get("open")).cloned().unwrap_or_default();
    let replies_text = t.extra.get("v2_replies_text").and_then(Value::as_str).unwrap_or("{}");
    let d: Value = serde_json::from_str(replies_text).unwrap_or_default();
    if let Some(p) = address::check_replies(&open, &d) {
        bail!("the replies don't hold up ({p}); nothing was proposed");
    }
    let pr_num = t.pr_number.ok_or_else(|| anyhow!("{} has no PR number", t.docket))? as u64;
    let round_n = t.rounds;
    let rebased = t.round.as_ref().and_then(|r| r["update"].as_str()) == Some("rebase");
    let needs_push = t.pushed_head.as_deref() != Some(head.as_str()) || rebased;
    let lease = t.pushed_head.as_deref().and_then(|s| GitOid::parse(s).ok());
    let run_id = builder_run_id(t);
    let by_label = agent_display(&t.builder.agent);
    let (replies, comment, rerequest) = address::render(&open, &d, by_label);

    if !needs_push && replies.is_empty() && comment.is_none() && rerequest.is_empty() {
        // Nothing outward to do: finish the round.
        let mut pending = PendingRecordWrites::default();
        finish_address_round_in_task(t, "no-effects", &mut pending);
        let mut core = shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            for (hex, bytes) in &pending.blobs {
                tx.put_blob(hex, bytes, &at)?;
            }
            for (kind, body, data) in &pending.entries {
                let staged = s.sign(tx, &t.docket, kind, &Who::Hub, body.clone(), data.clone(), Vec::new())?;
                tx.append_staged(&staged)?;
            }
            Ok(())
        })?;
        return Ok(());
    }

    let chain = {
        let mut core = shared.lock();
        let at = core.clock.wall();
        let (chain, _) = core.commit(&[Who::Hub], |tx, s| {
            let push_base = format!("build:{}:a{round_n}:push:{branch}:{head}", t.docket);
            let ans_base = format!("build:{}:a{round_n}:answers", t.docket);
            let rr_base = format!("build:{}:a{round_n}:rerequest", t.docket);
            let mut v = next_version(tx.conn(), &push_base)?.max(next_version(tx.conn(), &ans_base)?).max(next_version(tx.conn(), &rr_base)?);
            for (cid, _) in &replies {
                let rb_key = format!("build:{}:a{round_n}:reply:{cid}", t.docket);
                v = v.max(next_version(tx.conn(), &rb_key)?);
            }

            let mut root: Option<(EffectId, Digest)> = None;

            let push_id = if needs_push {
                let payload =
                    Payload::Push { repo: t.repo.clone(), branch: branch.clone(), new: head_oid.clone(), bundle: rb.digest.clone(), lease: lease.clone(), rewrite: rebased };
                let pd = payload.digest();
                let id = effects::propose_at(
                    tx,
                    s,
                    &Proposal {
                        op_key: format!("{push_base}:v{v}"),
                        controller: "build",
                        docket: t.docket.clone(),
                        run: run_id,
                        repo: t.repo.clone(),
                        target: format!("{} refs/heads/{branch}", t.repo.to_ascii_lowercase()),
                        payload,
                        parent: None,
                    },
                    &at,
                )?;
                root = Some((id, pd));
                Some(id)
            } else {
                None
            };

            // Hang every reply, issue_comment, and reviewers_request directly off
            // the push (never off each other), so one failed reply leaves its
            // siblings standing (§25.9).
            let mut reply_ids = Vec::new();
            for (cid_str, body) in &replies {
                let cid: u64 = cid_str.parse().map_err(|_| anyhow!("invalid comment_id {cid_str:?}"))?;
                let op_key = format!("build:{}:a{round_n}:reply:{cid}:v{v}", t.docket);
                let marked = format!("{body}\n\n{}", effect_marker(&op_key));
                let payload = Payload::CommentReply { repo: t.repo.clone(), pr: pr_num, reply_to: cid, body: marked };
                let pd = payload.digest();
                let id = effects::propose_at(
                    tx,
                    s,
                    &Proposal {
                        op_key,
                        controller: "build",
                        docket: t.docket.clone(),
                        run: run_id,
                        repo: t.repo.clone(),
                        target: format!("{}#{pr_num}", t.repo.to_ascii_lowercase()),
                        payload,
                        parent: push_id,
                    },
                    &at,
                )?;
                if root.is_none() {
                    root = Some((id, pd));
                }
                reply_ids.push(id);
            }

            let ic_id = if let Some(ref cbody) = comment {
                let op_key = format!("{ans_base}:v{v}");
                let marked = format!("{cbody}\n\n{}", effect_marker(&op_key));
                let payload = Payload::IssueComment { repo: t.repo.clone(), number: pr_num, body: marked };
                let pd = payload.digest();
                let id = effects::propose_at(
                    tx,
                    s,
                    &Proposal {
                        op_key,
                        controller: "build",
                        docket: t.docket.clone(),
                        run: run_id,
                        repo: t.repo.clone(),
                        target: format!("{}#{pr_num}", t.repo.to_ascii_lowercase()),
                        payload,
                        parent: push_id,
                    },
                    &at,
                )?;
                if root.is_none() {
                    root = Some((id, pd));
                }
                Some(id)
            } else {
                None
            };

            let rr_id = if !rerequest.is_empty() {
                let op_key = format!("{rr_base}:v{v}");
                let payload = Payload::ReviewersRequest { repo: t.repo.clone(), pr: PrRef::Number(pr_num), reviewers: rerequest.clone() };
                let pd = payload.digest();
                let id = effects::propose_at(
                    tx,
                    s,
                    &Proposal {
                        op_key,
                        controller: "build",
                        docket: t.docket.clone(),
                        run: run_id,
                        repo: t.repo.clone(),
                        target: format!("{}#{pr_num}", t.repo.to_ascii_lowercase()),
                        payload,
                        parent: push_id,
                    },
                    &at,
                )?;
                if root.is_none() {
                    root = Some((id, pd));
                }
                Some(id)
            } else {
                None
            };

            let (root_id, root_digest) = root.ok_or_else(|| anyhow!("empty address effect chain"))?;
            Ok(AddressChain {
                round: round_n,
                version: v,
                head: head.clone(),
                branch: branch.clone(),
                root: root_id,
                root_digest,
                push: push_id,
                replies: reply_ids,
                issue_comment: ic_id,
                reviewers_request: rr_id,
                confirmed: BTreeSet::new(),
                failed_replies: BTreeSet::new(),
            })
        })?;
        chain
    };

    set_address_chain(t, Some(&chain));
    t.extra.insert("asked_replies".into(), json!(chain.root_digest.as_str()));

    if cfg.gate("push") == "auto" && steps::checks_ok(shared, cfg, t, &head).is_ok() {
        let mut core = shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Hub], |tx, s| {
            let basis = Basis { kind: BasisKind::Policy, entry: None, detail: "gates.push = auto in build.lua".into() };
            authorize_address_chain(tx, s, &chain, basis, &at)
        })?;
        drop(core);
        effects::wake_publisher();
        t.approved_head = Some(head);
        t.phase = Some("pushing".into());
        return Ok(());
    }

    // Build the push-gate ask showing every reply with its footer.
    let commits = t.extra.get("v2_commits_log").and_then(Value::as_str).unwrap_or("");
    let k = commits.lines().count();
    let update = t.round.as_ref().and_then(|r| r["update"].as_str()).map(str::to_string);
    let mut subject =
        format!("{} · round {round_n} ready · {k} commit{}, {} repl{}", t.key, if k == 1 { "" } else { "s" }, replies.len(), if replies.len() == 1 { "y" } else { "ies" });
    if let Some(u) = &update {
        subject.push_str(if u == "rebase" { ", rebased" } else { ", base merged" });
    }
    let mut body = String::new();
    if k > 0 {
        body.push_str("Commits:\n");
        for l in commits.lines() {
            body.push_str(&format!("- {l}\n"));
        }
        body.push('\n');
    }
    if let Some(c) = t.last_check.as_ref().filter(|_| k > 0)
        && let Some(s) = c["summary"].as_str()
    {
        body.push_str(&format!("The checker: {s}\n\n"));
    }
    for (i, (id, text)) in replies.iter().enumerate() {
        let th = open["threads"].as_array().into_iter().flatten().find(|x| x["comment_id"].to_string().as_str() == id.as_str()).cloned().unwrap_or_default();
        body.push_str(&format!("**Reply {} of {}**, on {}:{}:\n\n{}\n\n", i + 1, replies.len(), th["path"].as_str().unwrap_or("?"), th["line"], text));
    }
    if let Some(c) = &comment {
        body.push_str(&format!("**A comment on the PR**, answering its reviews and comments:\n\n{c}\n\n"));
    }
    if !rerequest.is_empty() {
        body.push_str(&format!("Then a review is requested again from {}.\n\n", rerequest.join(", ")));
    }
    body.push_str(&format!(
        "Push and reply {} {branch}, then posts these from your account. Needs changes sends your words to the builder. Drop the round throws its commits away.",
        if update.as_deref() == Some("rebase") { "pushes the rebased" } else { "pushes" },
    ));
    t.phase = Some("push_gate".into());
    steps::send_ask(shared, t, "push", &subject, &body, &["Push and reply", "Needs changes", "Drop the round"])
}

/// Authorize the proposed address-round effect chain when the owner clicks "Push and reply".
pub async fn authorize_push(shared: &Shared, cfg: &Config, t: &mut Task) -> Result<()> {
    let chain = address_chain(t).ok_or_else(|| anyhow!("no proposed address effect chain for {}", t.docket))?;
    let head = t.checked_head.clone().ok_or_else(|| anyhow!("no checked head for address round"))?;
    if head != chain.head {
        bail!("approved head {} does not match proposed round tip {}", short(&head), short(&chain.head));
    }
    let over = steps::checks_ok(shared, cfg, t, &head).err();
    if over.is_some() {
        t.extra.insert("checks_override".into(), json!(head));
    }
    {
        let mut core = shared.lock();
        let at = core.clock.wall();
        core.commit(&[Who::Owner, Who::Hub], |tx, s| {
            let approval = s.sign(
                tx,
                &t.docket,
                "approval",
                &Who::Owner,
                None,
                json!({
                    "what": "push-round",
                    "gate": "push",
                    "round": chain.round,
                    "head": head,
                    "effect": chain.root.hex(),
                    "seen": chain.root_digest.as_str(),
                    "over_checks": over,
                }),
                Vec::new(),
            )?;
            let stored = tx.append_staged(&approval)?;
            let approval_id = stored.id;
            let basis = Basis { kind: BasisKind::Approval, entry: Some(approval_id), detail: format!("you approved pushing round {}", chain.round) };
            authorize_address_chain(tx, s, &chain, basis, &at)?;
            Ok(())
        })?;
    }
    effects::wake_publisher();
    t.approved_head = Some(head);
    t.phase = Some("pushing".into());
    Ok(())
}

/// Authorize every root in an address chain in one transaction with the same `Basis`.
/// When `push` is present, authorizing `push` cascades to all replies, `issue_comment`,
/// and `reviewers_request`. When `push` is absent, each independent sibling is
/// authorized directly in the same transaction.
fn authorize_address_chain(tx: &mut Tx<'_>, s: &mut Signer<'_>, chain: &AddressChain, basis: Basis, at: &str) -> Result<()> {
    effects::authorize_checked(tx, s, chain.root, basis.clone(), Some(&chain.root_digest), at)?;
    if chain.push.is_none() {
        for id in chain.all_ids() {
            if id == chain.root {
                continue;
            }
            if let Ok(Some(row)) = effects::get(tx.conn(), id)
                && row.state == EffectState::Proposed
            {
                effects::authorize_checked(tx, s, id, basis.clone(), None, at)?;
            }
        }
    }
    Ok(())
}

/// Invalidate every non-terminal member of the address-round effect chain.
pub fn invalidate_push(shared: &Shared, t: &mut Task, why: ReasonCode) -> Result<()> {
    let Some(chain) = address_chain(t) else { return Ok(()) };
    let mut core = shared.lock();
    let at = core.clock.wall();
    core.commit(&[Who::Hub], |tx, s| {
        for id in chain.all_ids() {
            if let Some(row) = effects::get(tx.conn(), id)?
                && matches!(row.state, EffectState::Proposed | EffectState::Authorized)
            {
                effects::invalidate_at(tx, s, id, why, &at)?;
            }
        }
        Ok(())
    })?;
    Ok(())
}

/// Invalidate all pending Build effects for `t` AND write `t.state = "discarded"`
/// (clearing any pending push retry) in the same SQLite transaction, eliminating
/// any window where a concurrent retry could propose an untracked `v2` (r3-nit4).
pub fn invalidate_all_and_discard(shared: &Shared, t: &mut Task, why: &str) -> Result<()> {
    let mut core = shared.lock();
    let at = core.clock.wall();
    let ended_at = steps::now();
    let docket = t.docket.clone();
    let why_s = why.to_string();
    core.commit(&[Who::Hub], |tx, s| {
        let mut ids: Vec<EffectId> = Vec::new();
        let mut seen: BTreeSet<EffectId> = BTreeSet::new();
        let cur: Option<Task> =
            tx.conn().query_row("SELECT body FROM build_tasks WHERE docket = ?1", [&docket], |r| r.get::<_, String>(0)).optional()?.and_then(|raw| serde_json::from_str(&raw).ok());
        for src in [Some(&*t), cur.as_ref()].into_iter().flatten() {
            if let Some(c) = open_chain(src) {
                for id in c.all_ids() {
                    if seen.insert(id) {
                        ids.push(id);
                    }
                }
            }
            if let Some(c) = address_chain(src) {
                for id in c.all_ids() {
                    if seen.insert(id) {
                        ids.push(id);
                    }
                }
            }
        }
        let mut cursor: Option<EffectId> = None;
        loop {
            let (rows, next) = effects::list_effects(tx.conn(), Some(&docket), None, 200, cursor)?;
            for r in rows {
                if r.controller == "build" && matches!(r.state, EffectState::Proposed | EffectState::Authorized) && seen.insert(r.effect) {
                    ids.push(r.effect);
                }
            }
            match next {
                Some(c) if cursor != Some(c) => cursor = Some(c),
                _ => break,
            }
        }
        for id in &ids {
            if let Some(row) = effects::get(tx.conn(), *id)?
                && matches!(row.state, EffectState::Proposed | EffectState::Authorized)
            {
                effects::invalidate_at(tx, s, *id, ReasonCode::DocketClosed, &at)?;
            }
        }

        let mut target = cur.unwrap_or_else(|| t.clone());
        let db_rev = target.extra.get("v2_task_rev").and_then(Value::as_u64).unwrap_or(0);
        target.state = "discarded".into();
        target.phase = None;
        target.why = Some(why_s.clone());
        target.ended_at = Some(ended_at.clone());
        target.extra.remove("v2_pending_push_retry");
        target.extra.remove("v2_push_retry_stopped");
        target.extra.insert("v2_task_rev".into(), json!(db_rev + 1));
        target.updated_at = Some(at.clone());
        tx.conn().execute(
            "INSERT INTO build_tasks (docket, body, updated_at) VALUES (?1, ?2, ?3) \
             ON CONFLICT (docket) DO UPDATE SET body = ?2, updated_at = ?3",
            rusqlite::params![docket, serde_json::to_string(&target)?, at],
        )?;
        let discarded_staged =
            s.sign(tx, &docket, "observed", &Who::Hub, Some(format!("Discarded: {why_s}. Its branch stays.")), json!({ "what": "build-event", "event": "discarded" }), Vec::new())?;
        tx.append_staged(&discarded_staged)?;
        let obs_staged = s.sign(tx, &docket, "observed", &Who::Hub, None, json!({ "what": "build", "build": super::summary(&target) }), Vec::new())?;
        tx.append_staged(&obs_staged)?;
        if let Some(st) = tx.state(&docket)?
            && st.status != "dropped"
        {
            let set_staged = s.sign(tx, &docket, "set", &Who::Hub, None, json!({ "status": "dropped" }), Vec::new())?;
            tx.append_staged(&set_staged)?;
        }
        *t = target;
        Ok(())
    })?;
    super::refresh_panes(&mut core, t);
    core.live_changed();
    Ok(())
}

/// Invalidate every non-terminal Build effect for `t.docket` (open chain,
/// address chain, and every paginated Proposed/Authorized row) on discard.
#[allow(dead_code)]
pub fn invalidate_all_for_docket(shared: &Shared, t: &mut Task, why: ReasonCode) -> Result<()> {
    let mut ids: Vec<EffectId> = Vec::new();
    let mut seen: BTreeSet<EffectId> = BTreeSet::new();
    if let Some(c) = open_chain(t) {
        for id in c.all_ids() {
            if seen.insert(id) {
                ids.push(id);
            }
        }
    }
    if let Some(c) = address_chain(t) {
        for id in c.all_ids() {
            if seen.insert(id) {
                ids.push(id);
            }
        }
    }
    let mut core = shared.lock();
    let at = core.clock.wall();
    core.commit(&[Who::Hub], |tx, s| {
        let mut cursor: Option<EffectId> = None;
        loop {
            let (rows, next) = effects::list_effects(tx.conn(), Some(&t.docket), None, 200, cursor)?;
            for r in rows {
                if r.controller == "build" && matches!(r.state, EffectState::Proposed | EffectState::Authorized) && seen.insert(r.effect) {
                    ids.push(r.effect);
                }
            }
            match next {
                Some(c) if cursor != Some(c) => cursor = Some(c),
                _ => break,
            }
        }
        for id in &ids {
            if let Some(row) = effects::get(tx.conn(), *id)?
                && matches!(row.state, EffectState::Proposed | EffectState::Authorized)
            {
                effects::invalidate_at(tx, s, *id, why, &at)?;
            }
        }
        Ok(())
    })?;
    Ok(())
}

pub async fn step_pushing(shared: &Shared, _cfg: &Config, t: &mut Task) -> Result<Option<Attention>> {
    let Some(chain) = address_chain(t) else {
        return Ok(None);
    };
    let core = shared.lock();
    let c = core.store.conn();
    for id in chain.blocking_ids() {
        if let Ok(Some(row)) = effects::get(c, id)
            && row.state == EffectState::Unknown
        {
            return Ok(att("effect-unknown", format!("{}'s round {} effect {} is unknown: GitHub didn't answer.", t.docket, chain.round, id.short())));
        }
    }
    Ok(None)
}

/// Pending docket record entries and blobs to commit atomically alongside
/// `build_tasks` (including `v2_handled_effects`) inside `on_effect`.
#[derive(Default)]
struct PendingRecordWrites {
    blobs: Vec<(String, Vec<u8>)>,
    entries: Vec<(&'static str, Option<String>, Value)>,
}

fn effect_state_verb(st: EffectState) -> &'static str {
    match st {
        EffectState::Confirmed => "confirmed",
        EffectState::Sending => "sending",
        _ => "authorized",
    }
}

fn record_settled_gate_ask(t: &mut Task, gate: &str, message: i64, effect: EffectId, verb: &str) {
    let mut list: Vec<Value> = t.extra.get("v2_settled_gate_asks").and_then(Value::as_array).cloned().unwrap_or_default();
    if list.iter().any(|e| e.get("message").and_then(Value::as_i64) == Some(message)) {
        return;
    }
    list.push(json!({
        "gate": gate,
        "message": message,
        "effect": effect.hex(),
        "verb": verb,
    }));
    if list.len() > 8 {
        let drop_n = list.len() - 8;
        list.drain(0..drop_n);
    }
    t.extra.insert("v2_settled_gate_asks".into(), Value::Array(list));
}

/// Settle Build's open-gate or push-gate ask in the same transaction when the owner
/// authorizes or confirms a Build effect directly via the Effects API (r5-2).
/// Marks the ask `answered` with `why` naming the effect (never inventing a fake
/// reply row) and advances `open_gate -> opening` or `push_gate -> pushing`.
pub fn settle_gate_ask_for_effect(tx: &mut Tx<'_>, docket: &str, effect: EffectId, verb: &str, at: &str) -> Result<()> {
    let Some(mut cur): Option<Task> =
        tx.conn().query_row("SELECT body FROM build_tasks WHERE docket = ?1", [docket], |r| r.get::<_, String>(0)).optional()?.and_then(|raw| serde_json::from_str(&raw).ok())
    else {
        return Ok(());
    };
    let gate = if open_chain(&cur).is_some_and(|c| c.contains(effect)) {
        Some(("open", "open_gate", "opening"))
    } else if address_chain(&cur).is_some_and(|c| c.contains(effect)) {
        Some(("push", "push_gate", "pushing"))
    } else {
        None
    };
    let Some((gate_name, gate_phase, next_phase)) = gate else {
        return Ok(());
    };
    let mut changed = false;
    if let Some(ask) = cur.asks.remove(gate_name) {
        let why = format!("{verb} via effect {}", effect.short());
        tx.conn().execute("UPDATE messages SET status = 'answered', why = ?2, updated_at = ?3 WHERE id = ?1 AND status = 'open'", rusqlite::params![ask.message, why, at])?;
        record_settled_gate_ask(&mut cur, gate_name, ask.message, effect, verb);
        changed = true;
    }
    if cur.state == "active" && cur.phase() == gate_phase {
        cur.phase = Some(next_phase.into());
        if cur.approved_head.is_none() {
            cur.approved_head = cur.checked_head.clone();
        }
        changed = true;
    }
    if changed {
        let old_rev = cur.extra.get("v2_task_rev").and_then(Value::as_u64).unwrap_or(0);
        cur.extra.insert("v2_task_rev".into(), json!(old_rev + 1));
        cur.updated_at = Some(at.to_string());
        tx.conn().execute("UPDATE build_tasks SET body = ?2, updated_at = ?3 WHERE docket = ?1", rusqlite::params![docket, serde_json::to_string(&cur)?, at])?;
    }
    Ok(())
}

/// If the root push/PR effect for `gate` (`"open"` or `"push"`) is already
/// `Authorized`, `Sending`, or `Confirmed` (or a child effect has already been
/// sent/confirmed), return its ID and state. A failed/invalidated parent push
/// does not lock the gate even if a child has not yet cascaded.
pub fn gate_effect_already_acted(shared: &Shared, t: &Task, gate: &str) -> Option<(EffectId, EffectState)> {
    let core = shared.lock();
    let c = core.store.conn();
    match gate {
        "open" => {
            let oc = open_chain(t)?;
            if let Ok(Some(row)) = effects::get(c, oc.push)
                && matches!(row.state, EffectState::Authorized | EffectState::Sending | EffectState::Confirmed)
            {
                return Some((oc.push, row.state));
            }
            if let Ok(Some(row)) = effects::get(c, oc.pr_create)
                && matches!(row.state, EffectState::Sending | EffectState::Confirmed)
            {
                return Some((oc.pr_create, row.state));
            }
            None
        }
        "push" => {
            let ac = address_chain(t)?;
            if let Some(push_id) = ac.push {
                if let Ok(Some(row)) = effects::get(c, push_id)
                    && matches!(row.state, EffectState::Authorized | EffectState::Sending | EffectState::Confirmed)
                {
                    return Some((push_id, row.state));
                }
                for id in ac.all_ids() {
                    if id == push_id {
                        continue;
                    }
                    if let Ok(Some(row)) = effects::get(c, id)
                        && matches!(row.state, EffectState::Sending | EffectState::Confirmed)
                    {
                        return Some((id, row.state));
                    }
                }
                None
            } else {
                for id in ac.all_ids() {
                    if let Ok(Some(row)) = effects::get(c, id)
                        && matches!(row.state, EffectState::Authorized | EffectState::Sending | EffectState::Confirmed)
                    {
                        return Some((id, row.state));
                    }
                }
                None
            }
        }
        _ => None,
    }
}

/// Reconcile any gate ask whose effect was already authorized or confirmed via
/// the Effects API, and record a clear docket note if the owner sends a late
/// reply to an already-settled gate ask (r5-2).
pub fn reconcile_gate_asks_from_effects(shared: &Shared, t: &mut Task) -> Result<()> {
    for (gate, gate_phase, next_phase) in [("open", "open_gate", "opening"), ("push", "push_gate", "pushing")] {
        if t.asks.contains_key(gate)
            && let Some((eff_id, st)) = gate_effect_already_acted(shared, t, gate)
        {
            let verb = effect_state_verb(st);
            if let Some(ask) = t.asks.remove(gate) {
                let core = shared.lock();
                let at = core.clock.wall();
                let why = format!("{verb} via effect {}", eff_id.short());
                let _ = core
                    .store
                    .conn()
                    .execute("UPDATE messages SET status = 'answered', why = ?2, updated_at = ?3 WHERE id = ?1 AND status = 'open'", rusqlite::params![ask.message, why, at]);
                record_settled_gate_ask(t, gate, ask.message, eff_id, verb);
            }
            if t.state == "active" && t.phase() == gate_phase {
                t.phase = Some(next_phase.into());
                if t.approved_head.is_none() {
                    t.approved_head = t.checked_head.clone();
                }
            }
        }
    }

    let mut list: Vec<Value> = t.extra.get("v2_settled_gate_asks").and_then(Value::as_array).cloned().unwrap_or_default();
    if list.is_empty() {
        return Ok(());
    }
    let mut updated = false;
    let mut core = shared.lock();
    for entry in &mut list {
        let Some(msg_id) = entry.get("message").and_then(Value::as_i64) else { continue };
        let Some(reply) = crate::messages::answer_to(&core, msg_id) else { continue };
        if entry.get("noted_reply_id").and_then(Value::as_i64) == Some(reply.id) {
            continue;
        }
        let gate = entry.get("gate").and_then(Value::as_str).unwrap_or("gate").to_string();
        let eff_hex = entry.get("effect").and_then(Value::as_str).unwrap_or("").to_string();
        let eff_short = EffectId::parse(&eff_hex).map(|id| id.short()).unwrap_or_else(|_| eff_hex.chars().take(8).collect());
        let verb = entry.get("verb").and_then(Value::as_str).unwrap_or("authorized").to_string();
        super::event(
            &mut core,
            &t.docket,
            "note",
            format!("Ignored answer to the {gate} ask: effect {eff_short} was already {verb}."),
            json!({ "ask": gate, "effect": eff_hex, "state": verb, "reply": reply.id }),
        )?;
        entry["noted_reply_id"] = json!(reply.id);
        updated = true;
    }
    if updated {
        t.extra.insert("v2_settled_gate_asks".into(), Value::Array(list));
    }
    Ok(())
}

fn finish_address_round_in_task(t: &mut Task, record_key: &str, pending: &mut PendingRecordWrites) {
    let round = t.rounds;
    let head = t.checked_head.clone().or_else(|| t.pushed_head.clone()).unwrap_or_default();
    let branch = t.branch.clone().unwrap_or_default();
    let ids: Vec<String> = t.round.as_ref().and_then(|r| serde_json::from_value(r["items"].clone()).ok()).unwrap_or_default();
    for id in ids {
        if !t.seen.contains(&id) {
            t.seen.push(id);
        }
    }
    let replies_count = address_chain(t).map(|c| c.replies.len()).unwrap_or(0);
    let has_comment = address_chain(t).is_some_and(|c| c.issue_comment.is_some());
    let has_rerequest = address_chain(t).is_some_and(|c| c.reviewers_request.is_some());
    if mark_effect_recorded(t, record_key) {
        if let Some(raw) = t.extra.get("v2_replies_text").and_then(Value::as_str) {
            let bytes = raw.as_bytes().to_vec();
            let digest = Digest::of(&bytes);
            pending.blobs.push((digest.hex().to_string(), bytes.clone()));
            pending.entries.push((
                "artifact",
                Some(format!("Round {round}'s replies")),
                json!({
                    "name": "replies.json",
                    "sha256": digest.hex(),
                    "bytes": bytes.len(),
                    "title": format!("Round {round}"),
                    "role": "replies",
                    "round": round,
                }),
            ));
        }
        pending.entries.push((
            "observed",
            Some(format!(
                "Round {round}: pushed {branch} at {}, {replies_count} repl{} posted{}{}.",
                short(&head),
                if replies_count == 1 { "y" } else { "ies" },
                if has_comment { ", with a comment answering the reviews" } else { "" },
                if has_rerequest { ", and reviewers asked again" } else { "" },
            )),
            json!({ "what": "build-event", "event": "pushed-round", "round": round, "head": head, "replies": replies_count }),
        ));
    }
    t.round = None;
    t.state = "open".into();
    t.phase = None;
    t.extra.remove("asked_replies");
}

// ---- `build::on_effect` (`EffectHook` for `"build"`, §25.8, §25.9) ----

/// Durable idempotent hook called by the publisher whenever a `"build"` effect
/// settles (`Confirmed`, `Failed`, `Invalidated`, `Denied`), with no hub lock held.
pub async fn on_effect(shared: &Shared, e: &EffectView) -> Result<()> {
    let lock = super::lock(shared, &e.docket);
    let Ok(_g) = lock.try_lock() else {
        bail!("build docket {} is busy; will retry effect hook on next pass", e.docket);
    };

    let mut t = {
        let core = shared.lock();
        match super::get(&core, &e.docket)? {
            Some(task) => task,
            None => return Ok(()),
        }
    };

    if t.finished() {
        // Never resurrect a finished Build or alter its state/pr_number, but if an
        // in-flight `pr_create` or `push` confirmed after discard/finish, tell the
        // owner via attention and a `link` entry so it is never silently orphaned.
        if e.state == EffectState::Confirmed && matches!(e.kind, EffectKind::PrCreate | EffectKind::Push) {
            let after_key = format!("after-finish:{}", e.effect.hex());
            if mark_effect_recorded(&mut t, &after_key) {
                let payload = {
                    let core = shared.lock();
                    effects::payload_of(core.store.conn(), &e.payload).ok()
                };
                let (att_item, link_data) = match (&e.kind, &e.receipt) {
                    (EffectKind::PrCreate, Some(ProviderReceipt::Pr { number, url, .. })) => {
                        let msg = if t.state == "discarded" {
                            format!("PR #{number} opened after you discarded {}: close it or start the Build again", t.docket)
                        } else {
                            format!("PR #{number} opened after {} ended ({}): close it or start the Build again", t.docket, t.state)
                        };
                        (Attention { kind: "effect-after-discard".into(), text: msg }, json!({ "kind": "github-pr", "url": url, "key": format!("{}#{number}", t.repo) }))
                    }
                    (EffectKind::PrCreate, _) => {
                        let (repo, branch) = match &payload {
                            Some(Payload::PrCreate { repo, branch, .. }) => (repo.clone(), branch.clone()),
                            _ => (if e.repo.is_empty() { t.repo.clone() } else { e.repo.clone() }, t.branch.clone().unwrap_or_else(|| "unknown".into())),
                        };
                        let msg = if t.state == "discarded" {
                            format!("A PR opened for {repo} ({branch}, PR number unknown) after you discarded {}: close it or start the Build again", t.docket)
                        } else {
                            format!("A PR opened for {repo} ({branch}, PR number unknown) after {} ended ({}): close it or start the Build again", t.docket, t.state)
                        };
                        (
                            Attention { kind: "effect-after-discard".into(), text: msg },
                            json!({ "kind": "github-pr", "url": format!("https://github.com/{repo}/pulls"), "key": format!("{repo}@{branch} (PR number unknown)") }),
                        )
                    }
                    (EffectKind::Push, Some(ProviderReceipt::Pushed { branch, sha })) => {
                        let msg = if t.state == "discarded" {
                            format!("Branch {branch} pushed ({}) after you discarded {}: delete the branch or start the Build again", short(sha.as_str()), t.docket)
                        } else {
                            format!("Branch {branch} pushed ({}) after {} ended ({}): delete the branch or start the Build again", short(sha.as_str()), t.docket, t.state)
                        };
                        (
                            Attention { kind: "effect-after-discard".into(), text: msg },
                            json!({ "kind": "github-branch", "url": format!("https://github.com/{}/tree/{branch}", t.repo), "key": format!("{}@{branch}", t.repo) }),
                        )
                    }
                    (EffectKind::Push, _) => {
                        let (repo, branch, sha_note) = match &payload {
                            Some(Payload::Push { repo, branch, new, .. }) => (repo.clone(), branch.clone(), short(new.as_str()).to_string()),
                            _ => (if e.repo.is_empty() { t.repo.clone() } else { e.repo.clone() }, t.branch.clone().unwrap_or_else(|| "unknown".into()), "commit unknown".into()),
                        };
                        let msg = if t.state == "discarded" {
                            format!("Branch {branch} pushed ({sha_note}) after you discarded {}: delete the branch or start the Build again", t.docket)
                        } else {
                            format!("Branch {branch} pushed ({sha_note}) after {} ended ({}): delete the branch or start the Build again", t.docket, t.state)
                        };
                        (
                            Attention { kind: "effect-after-discard".into(), text: msg },
                            json!({ "kind": "github-branch", "url": format!("https://github.com/{repo}/tree/{branch}"), "key": format!("{repo}@{branch}") }),
                        )
                    }
                    _ => return Ok(()),
                };
                let mut core = shared.lock();
                let at = core.clock.wall();
                let db_rev = super::get(&core, &t.docket)?.and_then(|w| w.extra.get("v2_task_rev").and_then(Value::as_u64)).unwrap_or(0);
                t.updated_at = Some(crate::time::now());
                t.extra.insert("v2_task_rev".into(), json!(db_rev + 1));
                let task_json = serde_json::to_string(&t)?;
                let docket = t.docket.clone();
                let updated_at = t.updated_at.clone().unwrap_or_else(|| at.clone());
                let eff_hex = e.effect.hex().to_string();
                core.commit(&[Who::Hub], |tx, s| {
                    tx.conn().execute(
                        "INSERT INTO build_tasks (docket, body, updated_at) VALUES (?1, ?2, ?3) \
                         ON CONFLICT (docket) DO UPDATE SET body = ?2, updated_at = ?3",
                        rusqlite::params![docket, task_json, updated_at],
                    )?;
                    let link_staged = s.sign(tx, &docket, "link", &Who::Hub, None, link_data.clone(), Vec::new())?;
                    tx.append_staged(&link_staged)?;
                    let att_staged = s.sign(
                        tx,
                        &docket,
                        "observed",
                        &Who::Hub,
                        Some(att_item.text.clone()),
                        json!({ "what": "build-attention", "kind": att_item.kind, "effect": eff_hex }),
                        Vec::new(),
                    )?;
                    tx.append_staged(&att_staged)?;
                    Ok(())
                })?;
                core.build.attention.insert(t.docket.clone(), att_item);
                core.live_changed();
            }
        }
        return Ok(());
    }

    let mut attention: Option<Attention> = None;
    let mut pending = PendingRecordWrites::default();
    let mut settled_asks: Vec<(i64, String)> = Vec::new();
    let mut cancel_runs_after = false;
    let is_open_chain = open_chain(&t).is_some_and(|c| c.contains(e.effect));
    let is_addr_chain = address_chain(&t).is_some_and(|c| c.contains(e.effect));
    if !is_open_chain && !is_addr_chain {
        return Ok(());
    }

    let prev_state = t.state.clone();
    let prev_phase = t.phase.clone();

    match e.state {
        EffectState::Confirmed => match e.kind {
            EffectKind::Push => {
                t.extra.remove("v2_pending_push_retry");
                t.extra.remove("v2_push_retry_stopped");
                if let Some(ProviderReceipt::Pushed { sha, .. }) = &e.receipt {
                    t.pushed_head = Some(sha.as_str().to_string());
                }
                if is_open_chain {
                    if let Some(ask) = t.asks.remove("open") {
                        settled_asks.push((ask.message, format!("confirmed via effect {}", e.effect.short())));
                        record_settled_gate_ask(&mut t, "open", ask.message, e.effect, "confirmed");
                    }
                    if t.state == "active" && t.phase() == "open_gate" {
                        t.phase = Some("opening".into());
                    }
                }
                if is_addr_chain {
                    if let Some(ask) = t.asks.remove("push") {
                        settled_asks.push((ask.message, format!("confirmed via effect {}", e.effect.short())));
                        record_settled_gate_ask(&mut t, "push", ask.message, e.effect, "confirmed");
                    }
                    if t.state == "active" && t.phase() == "push_gate" {
                        t.phase = Some("pushing".into());
                    }
                    if let Some(mut ac) = address_chain(&t) {
                        ac.confirmed.insert(e.effect.hex().to_string());
                        let done = ac.all_blocking_settled();
                        let rk = format!("pushed-round:{}", ac.root.hex());
                        set_address_chain(&mut t, Some(&ac));
                        if done {
                            finish_address_round_in_task(&mut t, &rk, &mut pending);
                        }
                    }
                }
            }
            EffectKind::PrCreate => {
                if is_open_chain && let Some(ask) = t.asks.remove("open") {
                    settled_asks.push((ask.message, format!("confirmed via effect {}", e.effect.short())));
                    record_settled_gate_ask(&mut t, "open", ask.message, e.effect, "confirmed");
                }
                let (number, url) = match &e.receipt {
                    Some(ProviderReceipt::Pr { number, url, .. }) => (Some(*number as i64), Some(url.clone())),
                    _ => (t.pr_number, t.pr_url.clone()),
                };
                if t.pr_number.is_none() {
                    t.pr_number = number;
                }
                if t.pr_url.is_none() {
                    t.pr_url = url.clone();
                }
                t.state = "open".into();
                t.phase = None;
                cancel_runs_after = true;
                let opened_key = format!("opened:{}", e.effect.hex());
                if mark_effect_recorded(&mut t, &opened_key) {
                    let branch = t.branch.clone().unwrap_or_default();
                    let head = t.pushed_head.clone().or_else(|| t.checked_head.clone()).unwrap_or_default();
                    let num = t.pr_number.unwrap_or(0);
                    pending.entries.push(("link", None, json!({ "kind": "github-pr", "url": t.pr_url, "key": format!("{}#{num}", t.repo) })));
                    pending.entries.push((
                        "observed",
                        Some(format!("Opened {}#{num} from {branch} at {}.", t.repo.rsplit('/').next().unwrap_or(&t.repo), short(&head))),
                        json!({ "what": "build-event", "event": "opened", "pr": num, "url": t.pr_url, "head": head, "effect": e.effect.hex() }),
                    ));
                }
            }
            EffectKind::CommentReply | EffectKind::IssueComment => {
                if is_addr_chain && let Some(mut ac) = address_chain(&t) {
                    ac.confirmed.insert(e.effect.hex().to_string());
                    let done = ac.all_blocking_settled();
                    let rk = format!("pushed-round:{}", ac.root.hex());
                    set_address_chain(&mut t, Some(&ac));
                    if done {
                        finish_address_round_in_task(&mut t, &rk, &mut pending);
                    }
                }
            }
            EffectKind::ReviewersRequest => {
                if is_addr_chain && let Some(mut ac) = address_chain(&t) {
                    ac.confirmed.insert(e.effect.hex().to_string());
                    let done = ac.all_blocking_settled();
                    let rk = format!("pushed-round:{}", ac.root.hex());
                    set_address_chain(&mut t, Some(&ac));
                    if done {
                        finish_address_round_in_task(&mut t, &rk, &mut pending);
                    }
                }
            }
            EffectKind::ReviewPost => {}
        },
        EffectState::Failed => {
            let detail = e.detail.as_deref().unwrap_or("GitHub refused the request");
            match e.kind {
                EffectKind::Push => {
                    // §25.9: Build's step stays at its gate; attention with GitHub's words.
                    let branch = t.branch.clone().unwrap_or_default();
                    if is_open_chain && t.phase() == "opening" {
                        t.phase = Some("open_gate".into());
                    } else if is_addr_chain && t.phase() == "pushing" {
                        t.phase = Some("push_gate".into());
                    }
                    let msg = if e.reason == Some(ReasonCode::BranchMoved)
                        || detail.to_ascii_lowercase().contains("stale")
                        || detail.to_ascii_lowercase().contains("non-fast-forward")
                        || detail.to_ascii_lowercase().contains("rejected")
                    {
                        format!("{branch} moved on GitHub: {detail}")
                    } else {
                        format!("Pushing {branch} failed: {detail}")
                    };
                    attention = att("effect-failed", msg);
                }
                EffectKind::PrCreate => {
                    // §25.9: Build stays `opening`; attention.
                    if is_open_chain && !t.finished() && t.state != "open" {
                        t.phase = Some("opening".into());
                    }
                    attention = att("effect-failed", format!("Opening the PR failed: {detail}"));
                }
                EffectKind::CommentReply => {
                    // §25.9: earlier effects stand; attention per reply. Treat permanently
                    // failed reply as settled for finishing the round so a 404 doesn't wedge it.
                    attention = att("effect-failed", format!("GitHub refused the reply on {}: {detail}", e.target));
                    if is_addr_chain && let Some(mut ac) = address_chain(&t) {
                        ac.failed_replies.insert(e.effect.hex().to_string());
                        let done = ac.all_blocking_settled();
                        let rk = format!("pushed-round:{}", ac.root.hex());
                        set_address_chain(&mut t, Some(&ac));
                        if done {
                            finish_address_round_in_task(&mut t, &rk, &mut pending);
                        }
                    }
                }
                EffectKind::IssueComment => {
                    // §25.9: attention; the round's replies stand; treat as settled for finishing.
                    attention = att("effect-failed", format!("GitHub refused the answers comment on {}: {detail}", e.target));
                    if is_addr_chain && let Some(mut ac) = address_chain(&t) {
                        ac.failed_replies.insert(e.effect.hex().to_string());
                        let done = ac.all_blocking_settled();
                        let rk = format!("pushed-round:{}", ac.root.hex());
                        set_address_chain(&mut t, Some(&ac));
                        if done {
                            finish_address_round_in_task(&mut t, &rk, &mut pending);
                        }
                    }
                }
                EffectKind::ReviewersRequest => {
                    // §25.9: attention, nothing blocks.
                    attention = att("effect-failed", format!("GitHub refused requesting reviewers on {}: {detail}", e.target));
                    if is_addr_chain
                        && let Some(ac) = address_chain(&t)
                        && ac.all_blocking_settled()
                    {
                        let rk = format!("pushed-round:{}", ac.root.hex());
                        finish_address_round_in_task(&mut t, &rk, &mut pending);
                    }
                }
                EffectKind::ReviewPost => {}
            }
        }
        EffectState::Invalidated => {
            let reason = e.reason;
            if matches!(reason, Some(ReasonCode::NewerVersion | ReasonCode::ParentFailed | ReasonCode::DraftChanged | ReasonCode::DocketClosed)) {
                // Superseded by newer version, parent already reported, or owner canceled/revised.
            } else {
                match e.kind {
                    EffectKind::Push => {
                        let branch = t.branch.clone().unwrap_or_default();
                        if is_open_chain && t.phase() == "opening" {
                            t.phase = Some("open_gate".into());
                        } else if is_addr_chain && t.phase() == "pushing" {
                            t.phase = Some("push_gate".into());
                        }
                        let msg = if reason == Some(ReasonCode::BranchMoved) {
                            format!("{branch} moved on GitHub: look, then retry on the new tip")
                        } else {
                            format!("Push of {branch} invalidated ({})", reason.map(|r| cs::word(&r)).unwrap_or_else(|| "stale".into()))
                        };
                        attention = att("effect-invalidated", msg);
                    }
                    EffectKind::PrCreate => {
                        if is_open_chain && !t.finished() && t.state != "open" {
                            t.phase = Some("opening".into());
                        }
                        let msg = if reason == Some(ReasonCode::BranchMoved) {
                            format!("{} moved on GitHub after push: re-check and retry opening the PR", t.branch.clone().unwrap_or_default())
                        } else {
                            format!("Opening the PR was invalidated ({})", reason.map(|r| cs::word(&r)).unwrap_or_else(|| "stale".into()))
                        };
                        attention = att("effect-invalidated", msg);
                    }
                    EffectKind::CommentReply | EffectKind::IssueComment => {
                        attention = att("effect-invalidated", format!("Reply effect on {} was invalidated", e.target));
                    }
                    EffectKind::ReviewersRequest => {
                        attention = att("effect-invalidated", format!("Reviewer request on {} was invalidated", e.target));
                    }
                    EffectKind::ReviewPost => {}
                }
            }
        }
        EffectState::Denied => match e.kind {
            EffectKind::Push => {
                // §25.9: Build's step stays at its gate.
                if is_open_chain && t.phase() == "opening" {
                    t.phase = Some("open_gate".into());
                } else if is_addr_chain && t.phase() == "pushing" {
                    t.phase = Some("push_gate".into());
                }
            }
            EffectKind::PrCreate => {
                // §25.9: stays `opening`.
                if is_open_chain && !t.finished() && t.state != "open" {
                    t.phase = Some("opening".into());
                }
            }
            EffectKind::CommentReply | EffectKind::IssueComment => {
                if is_addr_chain && let Some(mut ac) = address_chain(&t) {
                    ac.failed_replies.insert(e.effect.hex().to_string());
                    let done = ac.all_blocking_settled();
                    let rk = format!("pushed-round:{}", ac.root.hex());
                    set_address_chain(&mut t, Some(&ac));
                    if done {
                        finish_address_round_in_task(&mut t, &rk, &mut pending);
                    }
                }
            }
            EffectKind::ReviewersRequest | EffectKind::ReviewPost => {}
        },
        _ => {}
    }

    // Commit `build_tasks` (with `v2_handled_effects` and `v2_task_rev`) and all
    // docket entries in ONE SQLite transaction so a crash cannot leave duplicate entries.
    let addr_has_failed_replies = address_chain(&t).is_some_and(|ac| !ac.failed_replies.is_empty());
    {
        let mut core = shared.lock();
        let at = core.clock.wall();
        let moved = prev_state != t.state || prev_phase != t.phase;
        let next_status = match t.state.as_str() {
            "queued" => Some("todo"),
            "active" | "open" => Some("in_progress"),
            "merged" => Some("done"),
            "closed" | "discarded" => Some("dropped"),
            _ => None,
        };
        let cur_status = core.store.state(&t.docket)?.map(|s| s.status);
        let db_rev = super::get(&core, &t.docket)?.and_then(|w| w.extra.get("v2_task_rev").and_then(Value::as_u64)).unwrap_or(0);
        t.updated_at = Some(crate::time::now());
        t.extra.insert("v2_task_rev".into(), json!(db_rev + 1));
        let task_json = serde_json::to_string(&t)?;
        let summary_val = super::summary(&t);
        let docket = t.docket.clone();
        let updated_at = t.updated_at.clone().unwrap_or_else(|| at.clone());
        let att_clone = attention.clone();
        let eff_hex = e.effect.hex().to_string();

        core.commit(&[Who::Hub], |tx, s| {
            tx.conn().execute(
                "INSERT INTO build_tasks (docket, body, updated_at) VALUES (?1, ?2, ?3) \
                 ON CONFLICT (docket) DO UPDATE SET body = ?2, updated_at = ?3",
                rusqlite::params![docket, task_json, updated_at],
            )?;
            for (msg_id, why) in &settled_asks {
                tx.conn().execute("UPDATE messages SET status = 'answered', why = ?2, updated_at = ?3 WHERE id = ?1 AND status = 'open'", rusqlite::params![msg_id, why, at])?;
            }
            for (hex, bytes) in &pending.blobs {
                tx.put_blob(hex, bytes, &at)?;
            }
            for (kind, body, data) in &pending.entries {
                let staged = s.sign(tx, &docket, kind, &Who::Hub, body.clone(), data.clone(), Vec::new())?;
                tx.append_staged(&staged)?;
            }
            if moved {
                let staged = s.sign(tx, &docket, "observed", &Who::Hub, None, json!({ "what": "build", "build": summary_val }), Vec::new())?;
                tx.append_staged(&staged)?;
                if let Some(st_val) = next_status
                    && cur_status.as_deref() != Some(st_val)
                {
                    let staged = s.sign(tx, &docket, "set", &Who::Hub, None, json!({ "status": st_val }), Vec::new())?;
                    tx.append_staged(&staged)?;
                }
            }
            if let Some(ref a) = att_clone {
                let staged =
                    s.sign(tx, &docket, "observed", &Who::Hub, Some(a.text.clone()), json!({ "what": "build-attention", "kind": a.kind, "effect": eff_hex }), Vec::new())?;
                tx.append_staged(&staged)?;
            }
            Ok(())
        })?;
        super::refresh_panes(&mut core, &t);
        if let Some(a) = attention {
            core.build.attention.insert(t.docket.clone(), a);
        } else if e.state == EffectState::Confirmed && (e.kind == EffectKind::PrCreate || (is_addr_chain && t.state == "open" && !addr_has_failed_replies)) {
            core.build.attention.remove(&t.docket);
        }
        core.build.check_now.notify_one();
        core.live_changed();
    }
    if cancel_runs_after {
        v2::cancel_live_runs(shared, &t, ReasonCode::CanceledByOwner);
    }
    Ok(())
}

/// [`EffectHook`] implementation for `"build"` (§25.8).
pub struct BuildEffectHook;

impl EffectHook for BuildEffectHook {
    fn settled<'a>(&'a self, shared: &'a Shared, e: &'a EffectView) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { on_effect(shared, e).await })
    }
}

// ---- `RetryHandler` for `"build"` (§25.4 E14, §25.9) ----

#[cfg(test)]
tokio::task_local! {
    static TEST_RETRY_GIT_ENV_TASK: publisher::push::GitEnv;
}

#[cfg(test)]
pub(super) async fn run_with_retry_git_env<F: std::future::Future>(env: publisher::push::GitEnv, fut: F) -> F::Output {
    TEST_RETRY_GIT_ENV_TASK.scope(env, fut).await
}

#[cfg(test)]
thread_local! {
    static TEST_RETRY_GIT_ENV: std::cell::RefCell<Option<publisher::push::GitEnv>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
#[allow(dead_code)]
pub(super) fn with_retry_git_env<R>(env: publisher::push::GitEnv, f: impl FnOnce() -> R) -> R {
    let prev = TEST_RETRY_GIT_ENV.with(|c| c.borrow_mut().replace(env));
    let out = f();
    TEST_RETRY_GIT_ENV.with(|c| *c.borrow_mut() = prev);
    out
}

const PUSH_RETRY_INITIAL_BACKOFF_MS: u64 = 15_000;
const PUSH_RETRY_MAX_BACKOFF_MS: u64 = 300_000;

fn now_unix_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as i64
}

fn push_retry_backoff_ms(attempts: u32) -> u64 {
    let shift = attempts.saturating_sub(1).min(10);
    PUSH_RETRY_INITIAL_BACKOFF_MS.saturating_mul(1u64 << shift).min(PUSH_RETRY_MAX_BACKOFF_MS)
}

/// Deferred push retry recorded by [`BuildRetryHandler`] without running git or
/// network calls under the hub lock; [`process_pending_push_retry`] resolves the
/// live remote lease via stateless `ls-remote` outside any lock and proposes `v<n+1>`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PendingPushRetry {
    pub old_effect: EffectId,
    pub next_op_key: String,
    pub chain: String,
    pub repo: String,
    pub branch: String,
    pub rewrite: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunId>,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_attempt_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_attempt_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Attention to keep visible while a deferred push retry is waiting out transient
/// backoff (`v2_pending_push_retry.last_error`) or after an access/local error
/// stopped it (`v2_push_retry_stopped`) until the owner retries or resolves the push.
pub fn pending_push_retry_attention(t: &Task) -> Option<Attention> {
    if let Some(raw) = t.extra.get("v2_pending_push_retry")
        && let Ok(req) = serde_json::from_value::<PendingPushRetry>(raw.clone())
        && let Some(err) = req.last_error
    {
        return Some(Attention { kind: "effect-failed".into(), text: format!("Retrying push for {} (waiting to retry): {err}", t.docket) });
    }
    if let Some(stopped) = t.extra.get("v2_push_retry_stopped") {
        let stopped_eff = stopped.get("effect").and_then(Value::as_str)?;
        let matches_chain = open_chain(t).is_some_and(|c| c.push.hex() == stopped_eff) || address_chain(t).and_then(|c| c.push).is_some_and(|p| p.hex() == stopped_eff);
        if !matches_chain {
            return None;
        }
        let text = stopped.get("text").and_then(Value::as_str)?;
        return Some(Attention { kind: "effect-failed".into(), text: text.to_string() });
    }
    None
}

fn record_pending_push_retry_backoff(shared: &Shared, t: &mut Task, req: &PendingPushRetry) -> Result<()> {
    let mut core = shared.lock();
    let at = core.clock.wall();
    let req_val = serde_json::to_value(req)?;
    core.commit(&[Who::Hub], |tx, _s| {
        let Some(mut cur): Option<Task> =
            tx.conn().query_row("SELECT body FROM build_tasks WHERE docket = ?1", [&t.docket], |r| r.get::<_, String>(0)).optional()?.and_then(|s| serde_json::from_str(&s).ok())
        else {
            return Ok(());
        };
        if cur.finished() {
            t.extra.remove("v2_pending_push_retry");
            return Ok(());
        }
        let still_same =
            cur.extra.get("v2_pending_push_retry").and_then(|v| serde_json::from_value::<PendingPushRetry>(v.clone()).ok()).is_some_and(|p| p.old_effect == req.old_effect);
        if !still_same {
            return Ok(());
        }
        let old_rev = cur.extra.get("v2_task_rev").and_then(Value::as_u64).unwrap_or(0);
        cur.extra.insert("v2_pending_push_retry".into(), req_val.clone());
        cur.extra.insert("v2_task_rev".into(), json!(old_rev + 1));
        cur.updated_at = Some(at.clone());
        let updated = tx.conn().execute(
            "UPDATE build_tasks SET body = ?2, updated_at = ?3 WHERE docket = ?1 AND COALESCE(json_extract(body, '$.v2_task_rev'), 0) = ?4",
            rusqlite::params![t.docket, serde_json::to_string(&cur)?, at, old_rev as i64],
        )?;
        if updated == 1 {
            t.extra.insert("v2_pending_push_retry".into(), req_val.clone());
            t.extra.insert("v2_task_rev".into(), json!(old_rev + 1));
            t.updated_at = Some(at.clone());
        }
        Ok(())
    })?;
    Ok(())
}

fn drop_pending_push_retry_with_attention(shared: &Shared, t: &mut Task, old_effect: EffectId, msg: String) -> Result<()> {
    let att_item = Attention { kind: "effect-failed".into(), text: msg };
    let mut core = shared.lock();
    let at = core.clock.wall();
    let eff_hex = old_effect.hex().to_string();
    let docket = t.docket.clone();
    let att_text = att_item.text.clone();
    let att_kind = att_item.kind.clone();
    let already_same = core.build.attention.get(&docket) == Some(&att_item);
    let stopped_val = json!({ "effect": eff_hex, "text": att_text });
    core.commit(&[Who::Hub], |tx, s| {
        if let Some(mut cur) = tx
            .conn()
            .query_row("SELECT body FROM build_tasks WHERE docket = ?1", [&docket], |r| r.get::<_, String>(0))
            .optional()?
            .and_then(|raw| serde_json::from_str::<Task>(&raw).ok())
            && !cur.finished()
        {
            let old_rev = cur.extra.get("v2_task_rev").and_then(Value::as_u64).unwrap_or(0);
            cur.extra.remove("v2_pending_push_retry");
            cur.extra.insert("v2_push_retry_stopped".into(), stopped_val.clone());
            cur.extra.insert("v2_task_rev".into(), json!(old_rev + 1));
            cur.updated_at = Some(at.clone());
            let updated = tx.conn().execute(
                "UPDATE build_tasks SET body = ?2, updated_at = ?3 WHERE docket = ?1 AND COALESCE(json_extract(body, '$.v2_task_rev'), 0) = ?4",
                rusqlite::params![docket, serde_json::to_string(&cur)?, at, old_rev as i64],
            )?;
            if updated == 1 {
                t.extra.remove("v2_pending_push_retry");
                t.extra.insert("v2_push_retry_stopped".into(), stopped_val.clone());
                t.extra.insert("v2_task_rev".into(), json!(old_rev + 1));
                t.updated_at = Some(at.clone());
            }
        } else {
            t.extra.remove("v2_pending_push_retry");
            t.extra.insert("v2_push_retry_stopped".into(), stopped_val.clone());
        }
        if !already_same {
            let staged =
                s.sign(tx, &docket, "observed", &Who::Hub, Some(att_text.clone()), json!({ "what": "build-attention", "kind": att_kind, "effect": eff_hex }), Vec::new())?;
            tx.append_staged(&staged)?;
        }
        Ok(())
    })?;
    core.build.attention.insert(docket, att_item);
    core.live_changed();
    Ok(())
}

fn default_retry_git_env(shared: &Shared) -> publisher::push::GitEnv {
    #[cfg(test)]
    if let Ok(env) = TEST_RETRY_GIT_ENV_TASK.try_with(Clone::clone) {
        return env;
    }
    #[cfg(test)]
    if let Some(env) = TEST_RETRY_GIT_ENV.with(|c| c.borrow().clone()) {
        return env;
    }
    let state_dir: PathBuf = {
        let core = shared.lock();
        core.store.conn().path().and_then(|p| Path::new(p).parent().map(Path::to_path_buf)).unwrap_or_else(crate::paths::state_dir)
    };
    let mut e = publisher::GhCredential::new().git_env();
    e.gh_config_dir = Some(publisher::push::gh_config_dir(&state_dir));
    e
}

/// Process a deferred push retry marked by [`BuildRetryHandler`]: reads the live
/// remote lease via stateless `git ls-remote` OUTSIDE any hub lock or SQLite
/// transaction (never touching the publisher's bare clone), then proposes `v<n+1>`
/// and re-proposes any invalidated children in one transaction.
pub async fn process_pending_push_retry(shared: &Shared, t: &mut Task) -> Result<Option<EffectId>> {
    let env = default_retry_git_env(shared);
    process_pending_push_retry_with_env(shared, t, &env).await
}

pub async fn process_pending_push_retry_with_env(shared: &Shared, t: &mut Task, env: &publisher::push::GitEnv) -> Result<Option<EffectId>> {
    let Some(raw) = t.extra.get("v2_pending_push_retry").cloned() else {
        return Ok(None);
    };
    let mut req: PendingPushRetry = serde_json::from_value(raw).map_err(|e| anyhow!("invalid v2_pending_push_retry: {e}"))?;
    if t.finished() {
        t.extra.remove("v2_pending_push_retry");
        return Ok(None);
    }
    let now_ms = now_unix_ms();
    if req.next_attempt_ms.is_some_and(|next| now_ms < next) {
        return Ok(None);
    }
    let Some(head_str) = t.checked_head.clone() else {
        let msg = format!("Retrying push for {} stopped (no checked head). Fix the Build, then retry the push.", t.docket);
        let _ = drop_pending_push_retry_with_attention(shared, t, req.old_effect, msg.clone());
        bail!("{msg}");
    };
    let fresh_new = match GitOid::parse(&head_str) {
        Ok(oid) => oid,
        Err(e) => {
            let msg = format!("Retrying push for {} stopped (invalid checked head {head_str:?}: {e}). Fix the Build, then retry the push.", t.docket);
            let _ = drop_pending_push_retry_with_attention(shared, t, req.old_effect, msg.clone());
            bail!("{msg}");
        }
    };
    let Some(rb) = v2::built_bundle(t) else {
        let msg = format!("Retrying push for {} stopped (no verified return bundle for {}). Fix the Build, then retry the push.", t.docket, short(&head_str));
        let _ = drop_pending_push_retry_with_attention(shared, t, req.old_effect, msg.clone());
        bail!("{msg}");
    };
    if !rb.refs.values().any(|oid| oid == &fresh_new) {
        let msg = format!("Retrying push for {} stopped (verified bundle does not match checked head {}). Fix the Build, then retry the push.", t.docket, short(&head_str));
        let _ = drop_pending_push_retry_with_attention(shared, t, req.old_effect, msg.clone());
        bail!("{msg}");
    }

    // Stateless `git ls-remote` outside any lock and without touching the publisher's bare clone.
    let fresh_lease = match publisher::push::ls_remote_stateless_with(&req.repo, &req.branch, env).await {
        Ok(lease) => lease,
        Err(publisher::ProviderError::Local(msg)) => {
            let text = format!("Retrying push for {} stopped ({msg}). Fix GitHub sign-in or repo access, then retry the push.", t.docket);
            let _ = drop_pending_push_retry_with_attention(shared, t, req.old_effect, text.clone());
            bail!("{text}");
        }
        Err(e) => {
            let attempt_ms = now_unix_ms();
            req.attempts = req.attempts.saturating_add(1);
            let wait_ms = push_retry_backoff_ms(req.attempts);
            req.last_attempt_ms = Some(attempt_ms);
            req.next_attempt_ms = Some(attempt_ms.saturating_add(wait_ms as i64));
            req.last_error = Some(e.to_string());
            let _ = record_pending_push_retry_backoff(shared, t, &req);
            bail!("Retrying push for {} (waiting to retry): {e}", t.docket);
        }
    };

    let push_payload =
        Payload::Push { repo: req.repo.clone(), branch: req.branch.clone(), new: fresh_new.clone(), bundle: rb.digest.clone(), lease: fresh_lease, rewrite: req.rewrite };
    let new_digest = push_payload.digest();
    let target = format!("{} refs/heads/{}", req.repo.to_ascii_lowercase(), req.branch);

    let new_id = {
        let mut core = shared.lock();
        let at = core.clock.wall();
        let (nid, _) = core.commit(&[Who::Hub, Who::Owner], |tx, s| {
            // Re-load current task inside the transaction; verify it is not finished,
            // the current chain STILL points at `req.old_effect`, and `req.old_effect`
            // is STILL in a retryable state BEFORE proposing `v<n+1>` (r3-nit1, r3-nit2).
            let Some(mut cur): Option<Task> = tx
                .conn()
                .query_row("SELECT body FROM build_tasks WHERE docket = ?1", [&t.docket], |r| r.get::<_, String>(0))
                .optional()?
                .and_then(|s| serde_json::from_str(&s).ok())
            else {
                t.extra.remove("v2_pending_push_retry");
                return Ok(None);
            };
            let chain_matches = if req.chain == "open" {
                open_chain(&cur).is_some_and(|oc| oc.push == req.old_effect)
            } else if req.chain == "address" {
                address_chain(&cur).is_some_and(|ac| ac.push == Some(req.old_effect))
            } else {
                false
            };
            let old_retryable = effects::get(tx.conn(), req.old_effect)?.is_some_and(|row| matches!(row.state, EffectState::Failed | EffectState::Invalidated));
            if cur.finished() || !chain_matches || !old_retryable {
                if cur.extra.remove("v2_pending_push_retry").is_some() {
                    let old_rev = cur.extra.get("v2_task_rev").and_then(Value::as_u64).unwrap_or(0);
                    cur.extra.insert("v2_task_rev".into(), json!(old_rev + 1));
                    cur.updated_at = Some(at.clone());
                    let _ = tx.conn().execute(
                        "UPDATE build_tasks SET body = ?2, updated_at = ?3 WHERE docket = ?1 AND COALESCE(json_extract(body, '$.v2_task_rev'), 0) = ?4",
                        rusqlite::params![t.docket, serde_json::to_string(&cur)?, at, old_rev as i64],
                    )?;
                }
                *t = cur;
                return Ok(None);
            }

            let new_id = effects::propose_at(
                tx,
                s,
                &Proposal {
                    op_key: req.next_op_key.clone(),
                    controller: "build",
                    docket: t.docket.clone(),
                    run: req.run,
                    repo: req.repo.clone(),
                    target: target.clone(),
                    payload: push_payload.clone(),
                    parent: None,
                },
                &at,
            )?;

            if req.chain == "open"
                && let Some(mut oc) = open_chain(&cur)
                && oc.push == req.old_effect
            {
                oc.push = new_id;
                oc.push_digest = new_digest.clone();
                oc.head = fresh_new.as_str().to_string();
                oc.version = effects::parse_op_key(&req.next_op_key).map(|(_, v)| v).unwrap_or(oc.version + 1);
                if let Ok(Some(old_pr)) = effects::get(tx.conn(), oc.pr_create)
                    && old_pr.state == EffectState::Invalidated
                    && let Some(next_pr_key) = effects::next_op_key(&old_pr.op_key)
                    && let Ok(mut pr_p) = effects::payload_of(tx.conn(), &old_pr.payload)
                {
                    if let Payload::PrCreate { head, .. } = &mut pr_p {
                        *head = fresh_new.clone();
                    }
                    if let Ok(new_pr) = effects::propose_at(
                        tx,
                        s,
                        &Proposal {
                            op_key: next_pr_key,
                            controller: "build",
                            docket: t.docket.clone(),
                            run: old_pr.run_id,
                            repo: old_pr.repo.clone(),
                            target: old_pr.target.clone(),
                            payload: pr_p,
                            parent: Some(new_id),
                        },
                        &at,
                    ) {
                        oc.pr_create = new_pr;
                        if let Some(old_rr_id) = oc.reviewers_request
                            && let Ok(Some(old_rr)) = effects::get(tx.conn(), old_rr_id)
                            && old_rr.state == EffectState::Invalidated
                            && let Some(next_rr_key) = effects::next_op_key(&old_rr.op_key)
                            && let Ok(rr_p) = effects::payload_of(tx.conn(), &old_rr.payload)
                            && let Ok(new_rr) = effects::propose_at(
                                tx,
                                s,
                                &Proposal {
                                    op_key: next_rr_key,
                                    controller: "build",
                                    docket: t.docket.clone(),
                                    run: old_rr.run_id,
                                    repo: old_rr.repo.clone(),
                                    target: String::new(),
                                    payload: rr_p,
                                    parent: Some(new_pr),
                                },
                                &at,
                            )
                        {
                            oc.reviewers_request = Some(new_rr);
                        }
                    }
                }
                set_open_chain(&mut cur, Some(&oc));
            } else if req.chain == "address"
                && let Some(mut ac) = address_chain(&cur)
                && ac.push == Some(req.old_effect)
            {
                ac.root = new_id;
                ac.root_digest = new_digest.clone();
                ac.push = Some(new_id);
                ac.head = fresh_new.as_str().to_string();
                ac.version = effects::parse_op_key(&req.next_op_key).map(|(_, v)| v).unwrap_or(ac.version + 1);
                ac.confirmed.remove(&req.old_effect.hex());
                for rid in &mut ac.replies {
                    if let Ok(Some(old_r)) = effects::get(tx.conn(), *rid)
                        && old_r.state == EffectState::Invalidated
                        && let Some(next_r_key) = effects::next_op_key(&old_r.op_key)
                        && let Ok(r_p) = effects::payload_of(tx.conn(), &old_r.payload)
                        && let Ok(bumped) = effects::bump_payload_version(&old_r.op_key, &next_r_key, &r_p)
                        && let Ok(new_r) = effects::propose_at(
                            tx,
                            s,
                            &Proposal {
                                op_key: next_r_key,
                                controller: "build",
                                docket: t.docket.clone(),
                                run: old_r.run_id,
                                repo: old_r.repo.clone(),
                                target: old_r.target.clone(),
                                payload: bumped,
                                parent: Some(new_id),
                            },
                            &at,
                        )
                    {
                        ac.confirmed.remove(&rid.hex());
                        *rid = new_r;
                    }
                }
                if let Some(old_ic_id) = ac.issue_comment
                    && let Ok(Some(old_ic)) = effects::get(tx.conn(), old_ic_id)
                    && old_ic.state == EffectState::Invalidated
                    && let Some(next_ic_key) = effects::next_op_key(&old_ic.op_key)
                    && let Ok(ic_p) = effects::payload_of(tx.conn(), &old_ic.payload)
                    && let Ok(bumped) = effects::bump_payload_version(&old_ic.op_key, &next_ic_key, &ic_p)
                    && let Ok(new_ic) = effects::propose_at(
                        tx,
                        s,
                        &Proposal {
                            op_key: next_ic_key,
                            controller: "build",
                            docket: t.docket.clone(),
                            run: old_ic.run_id,
                            repo: old_ic.repo.clone(),
                            target: old_ic.target.clone(),
                            payload: bumped,
                            parent: Some(new_id),
                        },
                        &at,
                    )
                {
                    ac.confirmed.remove(&old_ic_id.hex());
                    ac.issue_comment = Some(new_ic);
                }
                if let Some(old_rr_id) = ac.reviewers_request
                    && let Ok(Some(old_rr)) = effects::get(tx.conn(), old_rr_id)
                    && old_rr.state == EffectState::Invalidated
                    && let Some(next_rr_key) = effects::next_op_key(&old_rr.op_key)
                    && let Ok(rr_p) = effects::payload_of(tx.conn(), &old_rr.payload)
                    && let Ok(new_rr) = effects::propose_at(
                        tx,
                        s,
                        &Proposal {
                            op_key: next_rr_key,
                            controller: "build",
                            docket: t.docket.clone(),
                            run: old_rr.run_id,
                            repo: old_rr.repo.clone(),
                            target: old_rr.target.clone(),
                            payload: rr_p,
                            parent: Some(new_id),
                        },
                        &at,
                    )
                {
                    ac.confirmed.remove(&old_rr_id.hex());
                    ac.reviewers_request = Some(new_rr);
                }
                set_address_chain(&mut cur, Some(&ac));
            }
            cur.extra.remove("v2_pending_push_retry");
            cur.extra.remove("v2_push_retry_stopped");
            let old_rev = cur.extra.get("v2_task_rev").and_then(Value::as_u64).unwrap_or(0);
            cur.extra.insert("v2_task_rev".into(), json!(old_rev + 1));
            cur.updated_at = Some(at.clone());
            let updated = tx.conn().execute(
                "UPDATE build_tasks SET body = ?2, updated_at = ?3 WHERE docket = ?1 AND COALESCE(json_extract(body, '$.v2_task_rev'), 0) = ?4",
                rusqlite::params![t.docket, serde_json::to_string(&cur)?, at, old_rev as i64],
            )?;
            if updated != 1 {
                return Err(effects::refused(ErrorCode::StaleRevision, format!("{} changed while proposing push retry; will retry on next step.", t.docket)));
            }
            *t = cur;
            Ok(Some(new_id))
        })?;
        nid
    };
    if let Some(id) = new_id {
        effects::notify(id);
    }
    Ok(new_id)
}

/// Re-propose `v<n+1>` for a failed, invalidated, or E14-retried Build effect
/// inside `effects::retry_in`'s transaction. Push retries never run git or network
/// calls under the hub lock; they mark `v2_pending_push_retry` for Build's async step.
pub struct BuildRetryHandler;

impl RetryHandler for BuildRetryHandler {
    fn retry(&self, tx: &mut Tx<'_>, s: &mut Signer<'_>, old: &EffectView, next_op_key: &str, at: &str) -> Result<Option<EffectId>> {
        let old_payload = effects::payload_of(tx.conn(), &old.payload)?;
        let mut task: Option<Task> =
            tx.conn().query_row("SELECT body FROM build_tasks WHERE docket = ?1", [&old.docket], |r| r.get::<_, String>(0)).optional()?.and_then(|s| serde_json::from_str(&s).ok());

        // B3 / r2-2: refuse retrying any effect when the Build is missing/finished,
        // when `old` is not in the current open or address chain, or when `old` ended
        // due to draft_changed, docket_closed, newer_version, or stood_down.
        let t = task.as_mut().ok_or_else(|| effects::refused(ErrorCode::InvalidState, format!("{} has no active Build.", old.docket)))?;
        if t.finished() {
            let msg = match t.state.as_str() {
                "discarded" => format!("{}'s Build was discarded; start it again.", t.docket),
                other => format!("{}'s Build is {other}; start a new Build instead.", t.docket),
            };
            return Err(effects::refused(ErrorCode::InvalidState, msg));
        }
        let in_open = open_chain(t).is_some_and(|c| c.contains(old.effect));
        let in_addr = address_chain(t).is_some_and(|c| c.contains(old.effect));
        if !in_open && !in_addr {
            return Err(effects::refused(
                ErrorCode::InvalidState,
                format!("Effect {} is not part of {}'s current chain; propose a new chain instead.", old.effect.short(), t.docket),
            ));
        }
        if matches!(old.reason, Some(ReasonCode::DraftChanged | ReasonCode::DocketClosed | ReasonCode::NewerVersion | ReasonCode::StoodDown)) {
            return Err(effects::refused(
                ErrorCode::InvalidState,
                format!("Effect {} ended because of {}; propose a new chain instead.", old.effect.short(), cs::word(&old.reason.unwrap())),
            ));
        }

        // For Push: never run git/network under the hub lock. Validate synchronously
        // and record a deferred push retry so Build's async step reads the live lease
        // via stateless ls-remote and proposes v<n+1> fresh.
        if let Payload::Push { repo, branch, rewrite, .. } = &old_payload {
            let head_str = t.checked_head.as_deref().ok_or_else(|| effects::refused(ErrorCode::InvalidState, format!("{} has no checked head to push.", t.docket)))?;
            let fresh_new = GitOid::parse(head_str).map_err(|e| effects::refused(ErrorCode::InvalidState, format!("Invalid checked head {head_str:?}: {e}")))?;
            let rb =
                v2::built_bundle(t).ok_or_else(|| effects::refused(ErrorCode::InvalidState, format!("{} has no verified return bundle for {}.", t.docket, short(head_str))))?;
            if !rb.refs.values().any(|oid| oid == &fresh_new) {
                return Err(effects::refused(ErrorCode::InvalidState, format!("{}'s verified bundle does not match checked head {}.", t.docket, short(head_str))));
            }
            let chain_kind = if in_open && open_chain(t).is_some_and(|c| c.push == old.effect) {
                "open"
            } else if in_addr && address_chain(t).is_some_and(|c| c.push == Some(old.effect)) {
                "address"
            } else {
                return Err(effects::refused(
                    ErrorCode::InvalidState,
                    format!("Effect {} is not part of {}'s current chain; propose a new chain instead.", old.effect.short(), t.docket),
                ));
            };
            let pending = PendingPushRetry {
                old_effect: old.effect,
                next_op_key: next_op_key.to_string(),
                chain: chain_kind.into(),
                repo: repo.clone(),
                branch: branch.clone(),
                rewrite: *rewrite,
                run: old.run,
                attempts: 0,
                last_attempt_ms: None,
                next_attempt_ms: None,
                last_error: None,
            };
            let old_rev = t.extra.get("v2_task_rev").and_then(Value::as_u64).unwrap_or(0);
            t.extra.insert("v2_pending_push_retry".into(), serde_json::to_value(&pending)?);
            t.extra.remove("v2_push_retry_stopped");
            t.extra.insert("v2_task_rev".into(), json!(old_rev + 1));
            t.updated_at = Some(at.to_string());
            let updated = tx.conn().execute(
                "UPDATE build_tasks SET body = ?2, updated_at = ?3 WHERE docket = ?1 AND COALESCE(json_extract(body, '$.v2_task_rev'), 0) = ?4",
                rusqlite::params![t.docket, serde_json::to_string(t)?, at, old_rev as i64],
            )?;
            if updated != 1 {
                return Err(effects::refused(ErrorCode::StaleRevision, format!("{} changed while retrying its effect; retry again.", t.docket)));
            }
            return Ok(None);
        }

        // Resolve parent for non-push child effects (r2-5): never drop a failed push
        // or pr_create parent and let a child post free-standing before its parent lands.
        let resolve_parent = |cur_parent: Option<EffectId>, retry_msg: &str| -> Result<Option<EffectId>> {
            let Some(pid) = cur_parent else {
                return Ok(None);
            };
            let Some(p_row) = effects::get(tx.conn(), pid)? else {
                return Err(effects::refused(ErrorCode::InvalidState, retry_msg));
            };
            match p_row.state {
                EffectState::Confirmed | EffectState::Proposed | EffectState::Authorized | EffectState::Sending | EffectState::Unknown => Ok(Some(pid)),
                EffectState::Failed | EffectState::Denied | EffectState::Invalidated => Err(effects::refused(ErrorCode::InvalidState, retry_msg)),
            }
        };

        let (new_payload, new_parent, new_target) = match &old_payload {
            Payload::Push { .. } => unreachable!("handled above"),
            Payload::PrCreate { .. } => {
                let want_parent = if in_open { open_chain(t).map(|c| c.push) } else { old.parent };
                let parent = resolve_parent(want_parent, "Retry the push first; the PR cannot open before the push lands.")?;
                (old_payload.clone(), parent, old.target.clone())
            }
            Payload::CommentReply { .. } | Payload::IssueComment { .. } => {
                let bumped = effects::bump_payload_version(&old.op_key, next_op_key, &old_payload)?;
                let want_parent = if in_addr { address_chain(t).and_then(|c| c.push) } else { old.parent };
                let parent = resolve_parent(want_parent, "Retry the push first; this reply cannot post before the push lands.")?;
                (bumped, parent, old.target.clone())
            }
            Payload::ReviewersRequest { repo, pr, reviewers } => {
                if let Some(num) = t.pr_number {
                    let want_parent = if in_addr { address_chain(t).and_then(|c| c.push) } else { None };
                    let parent = resolve_parent(want_parent, "Retry the push first; reviewers cannot be requested before the push lands.")?;
                    (
                        Payload::ReviewersRequest { repo: repo.clone(), pr: PrRef::Number(num as u64), reviewers: reviewers.clone() },
                        parent,
                        format!("{}#{num}", repo.to_ascii_lowercase()),
                    )
                } else {
                    let want_parent = if in_open { open_chain(t).map(|c| c.pr_create) } else { old.parent };
                    let parent = resolve_parent(want_parent, "Retry opening the PR first; reviewers cannot be requested before the PR exists.")?;
                    (Payload::ReviewersRequest { repo: repo.clone(), pr: *pr, reviewers: reviewers.clone() }, parent, old.target.clone())
                }
            }
            Payload::ReviewPost { .. } => {
                let bumped = effects::bump_payload_version(&old.op_key, next_op_key, &old_payload)?;
                (bumped, old.parent, old.target.clone())
            }
        };

        let new_digest = new_payload.digest();
        let new_id = effects::propose_at(
            tx,
            s,
            &Proposal {
                op_key: next_op_key.to_string(),
                controller: "build",
                docket: old.docket.clone(),
                run: old.run,
                repo: old.repo.clone(),
                target: new_target,
                payload: new_payload,
                parent: new_parent,
            },
            at,
        )?;

        // Update tracked chain pointers on `build_tasks` inside the same transaction.
        let mut changed = false;
        if let Some(mut oc) = open_chain(t) {
            if oc.pr_create == old.effect {
                oc.pr_create = new_id;
                set_open_chain(t, Some(&oc));
                changed = true;
            } else if oc.reviewers_request == Some(old.effect) {
                oc.reviewers_request = Some(new_id);
                set_open_chain(t, Some(&oc));
                changed = true;
            }
        }
        if let Some(mut ac) = address_chain(t) {
            let mut ac_changed = false;
            if ac.root == old.effect {
                ac.root = new_id;
                ac.root_digest = new_digest;
                ac.version = effects::parse_op_key(next_op_key).map(|(_, v)| v).unwrap_or(ac.version + 1);
                ac_changed = true;
            }
            for rid in &mut ac.replies {
                if *rid == old.effect {
                    ac.failed_replies.remove(&rid.hex());
                    *rid = new_id;
                    ac_changed = true;
                }
            }
            if ac.issue_comment == Some(old.effect) {
                ac.failed_replies.remove(&old.effect.hex());
                ac.issue_comment = Some(new_id);
                ac_changed = true;
            }
            if ac.reviewers_request == Some(old.effect) {
                ac.reviewers_request = Some(new_id);
                ac_changed = true;
            }
            if ac_changed {
                set_address_chain(t, Some(&ac));
                changed = true;
            }
        }
        if changed {
            let old_rev = t.extra.get("v2_task_rev").and_then(Value::as_u64).unwrap_or(0);
            t.extra.insert("v2_task_rev".into(), json!(old_rev + 1));
            t.updated_at = Some(at.to_string());
            let updated = tx.conn().execute(
                "UPDATE build_tasks SET body = ?2, updated_at = ?3 WHERE docket = ?1 AND COALESCE(json_extract(body, '$.v2_task_rev'), 0) = ?4",
                rusqlite::params![t.docket, serde_json::to_string(t)?, at, old_rev as i64],
            )?;
            if updated != 1 {
                return Err(effects::refused(ErrorCode::StaleRevision, format!("{} changed while retrying its effect; retry again.", t.docket)));
            }
        }

        Ok(Some(new_id))
    }
}

/// Build's per-controller owner-command hook: settles open/push gate asks in
/// the same transaction when the owner authorizes or confirms a Build effect.
pub struct BuildOwnerCommandHook;

impl effects::OwnerCommandHook for BuildOwnerCommandHook {
    fn on_command(&self, tx: &mut Tx<'_>, row: &effects::EffectRow, action: &str, resolve_as: Option<effects::ResolveAs>, at: &str) -> Result<()> {
        match (action, resolve_as) {
            ("authorize", _) => settle_gate_ask_for_effect(tx, &row.docket, row.effect_id, "authorized", at),
            ("resolve", Some(effects::ResolveAs::Confirmed)) => settle_gate_ask_for_effect(tx, &row.docket, row.effect_id, "confirmed", at),
            _ => Ok(()),
        }
    }
}

/// Register Build's [`EffectHook`], [`RetryHandler`] and [`OwnerCommandHook`]
/// on the process-wide registries (§25.8, §25.9). Safe to call multiple times (idempotent).
pub fn register() {
    hooks::register("build", Arc::new(BuildEffectHook));
    effects::register_retry("build", Arc::new(BuildRetryHandler));
    effects::register_owner_command("build", Arc::new(BuildOwnerCommandHook));
}
