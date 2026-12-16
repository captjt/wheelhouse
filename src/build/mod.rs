//! Build: a docket to a pull request (docs/build.md). The docket's intent is
//! the spec. A builder plans and builds in a worktree, a checker checks it
//! against the plan, and every ask (decisions, the plan, the preview, the
//! PR) is a message to you with buttons. Only the hub writes outward, with
//! your sign-ins, and only what you approved. Each docket's working state is
//! in `build_tasks`; what happened is on the docket's record.

pub mod address;
pub mod agents;
pub mod config;
pub mod decide;
pub mod effects;
pub mod intake;
pub mod plan;
pub mod prereview;
pub mod steps;
pub mod v2;
#[cfg(test)]
mod v2_tests;
pub mod watch;

pub use effects::register as register_hooks;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;

use crate::hub::{Core, Shared, Who};

/// The Rex session Build's panes open in, a tab per docket.
pub fn session_name() -> String {
    std::env::var("WH_BUILD_SESSION").unwrap_or_else(|_| "wheelhouse-builds".into())
}

pub fn data_dir() -> PathBuf {
    std::env::var_os("WH_BUILD_DATA").map(PathBuf::from).unwrap_or_else(|| crate::paths::wh_home().join(".local/share/wheelhouse/build"))
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Agent {
    #[serde(default)]
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

/// An ask out to you: its message, and its version (a re-ask is newer).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Ask {
    pub message: i64,
    pub version: i64,
    pub options: Vec<String>,
}

/// A decision the builder raised, and its answer once there is one.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Dec {
    pub question: String,
    pub options: Vec<String>,
    pub recommend: usize,
    #[serde(default)]
    pub blocking: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Task {
    pub docket: String,
    /// What the work is called: the issue's key, or the docket's id.
    pub key: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// `docket`, `github` or `linear`.
    pub source: String,
    pub trigger: String,
    pub repo: String,
    /// `queued`, `active`, `open`, `merged`, `closed`, `discarded`.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<i64>,
    #[serde(default)]
    pub builder: Agent,
    #[serde(default)]
    pub checker: Agent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default)]
    pub plan_version: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    #[serde(default)]
    pub decisions: BTreeMap<String, Dec>,
    #[serde(default)]
    pub asks: BTreeMap<String, Ask>,
    /// Prompts for the builder, sent when it's free.
    #[serde(default)]
    pub outbox: Vec<String>,
    /// Problems already told to the builder, so each is told once.
    #[serde(default)]
    pub told: Vec<String>,
    #[serde(default)]
    pub check_n: i64,
    #[serde(default)]
    pub fix_used: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub built_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_check: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previewed_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pushed_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_failed_epoch: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// Address rounds since the PR opened, and the one in progress:
    /// `{n, items, update, from, summary}`.
    #[serde(default)]
    pub rounds: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round: Option<Value>,
    /// What's been addressed on the PR, or set aside, by id: a thread's
    /// latest comment, a review, a comment, a failing head, a base.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seen: Vec<String>,
    /// Pre-review: `{n, reviewers: {name: Agent}, last: {blocking,
    /// non_blocking, findings}}`, once it's run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prereview: Option<Value>,
    /// Execution engine: `"legacy"` (M1 attached runs and local worktree) or
    /// `"v2"` (dispatched runs, writable lineage and publisher effects, §25.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Task {
    pub fn finished(&self) -> bool {
        matches!(self.state.as_str(), "merged" | "closed" | "discarded")
    }

    pub fn phase(&self) -> &str {
        self.phase.as_deref().unwrap_or("")
    }

    /// The effective execution engine for this Build (`"legacy"` or `"v2"`,
    /// §25.1, M4r1-S11): missing `engine` reads as `v2`, except `legacy` when
    /// the hub's spawn runtime is Herdr (D8).
    pub fn effective_engine(&self) -> &'static str {
        let herdr_spawn = crate::runtime::spawn_kind() == crate::runtime::Kind::Herdr;
        crate::control::store::effective_engine(self.engine.as_deref(), herdr_spawn)
    }

    /// True when this Build runs on the M4 v2 engine (dispatched roles,
    /// writable lineage, M4-F checks, and publisher effects).
    pub fn is_v2(&self) -> bool {
        self.effective_engine() == crate::control::store::ENGINE_V2
    }

    /// This Build's writable workspace lineage name (`build:<docket>`, §26.5).
    pub fn lineage(&self) -> String {
        format!("build:{}", self.docket)
    }

    /// A pane label for a role: `d-41`, `d-41-check`, `d-41-codex` for a
    /// pre-reviewer.
    pub fn label(&self, role: &str) -> String {
        let id = self.docket.to_lowercase();
        match role {
            "builder" => id,
            "checker" => format!("{id}-check"),
            r => format!("{id}-{}", r.rsplit(':').next().unwrap_or("review")),
        }
    }
}

/// Something about a Build that needs you, beyond its asks.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Attention {
    pub kind: String,
    pub text: String,
}

impl Hub {
    /// A repo's witnessed checks, as Build's config (last read) has them.
    pub fn specs(&self, repo: &str) -> Option<Vec<config::CheckSpec>> {
        self.config.as_ref().and_then(|(c, _, _, _)| c.repos.get(repo).map(|r| r.checks.clone()))
    }

    /// A repo's notes for agents (its rules, standing decisions included).
    pub fn notes(&self, repo: &str) -> Option<String> {
        self.config.as_ref().and_then(|(c, _, _, _)| c.repos.get(repo).map(|r| r.notes.trim().to_string())).filter(|n| !n.is_empty())
    }

    /// The repo whose checkout holds `dir`, and its checks.
    pub fn repo_of(&self, dir: &std::path::Path) -> Option<(String, Vec<config::CheckSpec>)> {
        self.config.as_ref().and_then(|(c, _, _, _)| c.repos.iter().find(|(_, r)| dir.starts_with(&r.checkout)).map(|(k, r)| (k.clone(), r.checks.clone())))
    }
}

type CachedConfig = (Arc<config::Config>, Option<std::time::SystemTime>, Option<std::time::SystemTime>, Option<std::time::SystemTime>);

#[derive(Default)]
pub struct Hub {
    pub(crate) config: Option<CachedConfig>,
    pub config_error: Option<String>,
    pub attention: BTreeMap<String, Attention>,
    pub check_now: Arc<tokio::sync::Notify>,
    pub doing: Option<String>,
    locks: HashMap<String, Arc<tokio::sync::Mutex<()>>>,
    /// Build panes by label: their docket and role.
    pub panes: BTreeMap<String, (String, String)>,
    /// Test-only login override so Build unit tests never invoke `gh` or touch
    /// GitHub's login cache.
    #[cfg(test)]
    pub test_login: Option<String>,
}

/// The signed-in GitHub login, using Build's `#[cfg(test)]` override when set.
pub async fn github_login(shared: &Shared) -> String {
    #[cfg(test)]
    {
        let override_login = shared.lock().build.test_login.clone();
        if let Some(login) = override_login {
            return login;
        }
    }
    #[cfg(not(test))]
    let _ = shared;
    crate::review::github::login().await.unwrap_or_else(|_| "you".into())
}

pub fn paused(core: &Core) -> bool {
    core.store.meta_get("build.paused").ok().flatten().as_deref() == Some("1")
}

/// The config, read again when build.lua, review.lua or settings.json changes.
pub fn config(shared: &Shared) -> Result<Arc<config::Config>> {
    let m = |p: PathBuf| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    let (bm, rm, sm) = (m(config::path()), m(crate::review::config::path()), crate::settings::mtime());
    if let Some((c, b, r, s)) = &shared.lock().build.config
        && *b == bm
        && *r == rm
        && *s == sm
    {
        return Ok(c.clone());
    }
    match config::load() {
        Ok(c) => {
            let c = Arc::new(c);
            let mut core = shared.lock();
            core.build.config = Some((c.clone(), bm, rm, sm));
            core.build.config_error = None;
            Ok(c)
        }
        Err(e) => {
            shared.lock().build.config_error = Some(format!("{e:#}"));
            Err(e)
        }
    }
}

pub fn lock(shared: &Shared, docket: &str) -> Arc<tokio::sync::Mutex<()>> {
    shared.lock().build.locks.entry(docket.to_string()).or_default().clone()
}

pub fn get(core: &Core, docket: &str) -> Result<Option<Task>> {
    match core.store.build_task(docket)? {
        Some(b) => Ok(Some(serde_json::from_str(&b).with_context(|| format!("reading {docket}'s build"))?)),
        None => Ok(None),
    }
}

pub fn all(core: &Core) -> Result<Vec<Task>> {
    core.store.build_tasks()?.iter().map(|b| serde_json::from_str(b).context("reading a build")).collect()
}

/// What a docket shows of its Build.
pub fn summary(t: &Task) -> Value {
    json!({
        "docket": t.docket, "key": t.key, "title": t.title, "url": t.url, "source": t.source, "repo": t.repo,
        "engine": t.effective_engine(),
        "state": t.state, "phase": t.phase, "branch": t.branch, "base": t.base,
        "plan_version": t.plan_version, "check_n": t.check_n, "fix_used": t.fix_used,
        "last_check": t.last_check, "checked_head": t.checked_head, "pushed_head": t.pushed_head,
        "pr_number": t.pr_number, "pr_url": t.pr_url, "builder": t.builder, "checker": t.checker,
        "decisions": t.decisions.iter().map(|(id, d)| json!({ "id": id, "question": d.question, "answered": d.answer.is_some(), "label": d.answer.as_ref().and_then(|a| a["label"].as_str()) })).collect::<Vec<_>>(),
        "asks": t.asks.keys().collect::<Vec<_>>(),
        "why": t.why, "start_error": t.start_error, "updated_at": t.updated_at,
        "rounds": t.rounds, "round": t.round.as_ref().map(|r| json!({ "n": r["n"], "summary": r["summary"], "update": r["update"] })),
        "prereview": t.prereview.as_ref().map(|p| json!({ "n": p["n"], "reviewers": p["reviewers"].as_object().map(|o| o.keys().cloned().collect::<Vec<_>>()), "blocking": p["last"]["blocking"], "non_blocking": p["last"]["non_blocking"] })),
        "pending": t.extra.get("pending").map(|p| p["ids"].as_array().map_or(0, Vec::len)),
        "tokens": t.tokens.as_ref().and_then(|x| x["total"].as_i64()),
    })
}

/// Say what started a Build (`label`, `linear-cycle`…). One lock, held once:
/// never inside an `if let` that locks again, which would hang the hub.
pub fn set_trigger(shared: &crate::hub::Shared, docket: &str, trigger: &str) {
    let mut core = shared.lock();
    if let Ok(Some(mut t)) = get(&core, docket) {
        t.trigger = trigger.to_string();
        let _ = save(&mut core, &mut t);
    }
}

/// Save a Build's state; note its phase on the docket when it changes.
/// Preserves newer chain pointers if a concurrent `BuildRetryHandler` bumped `v2_task_rev`.
pub fn save(core: &mut Core, t: &mut Task) -> Result<()> {
    t.updated_at = Some(crate::time::now());
    let was: Option<Task> = get(core, &t.docket)?;
    let db_rev = was.as_ref().and_then(|w| w.extra.get("v2_task_rev").and_then(Value::as_u64)).unwrap_or(0);
    let my_rev = t.extra.get("v2_task_rev").and_then(Value::as_u64).unwrap_or(0);
    if let Some(ref w) = was
        && db_rev > my_rev
    {
        if let Some(oc) = w.extra.get("v2_open_chain") {
            let w_ver = oc.get("version").and_then(Value::as_u64).unwrap_or(0);
            let my_ver = t.extra.get("v2_open_chain").and_then(|v| v.get("version")).and_then(Value::as_u64).unwrap_or(0);
            if w_ver > my_ver {
                t.extra.insert("v2_open_chain".into(), oc.clone());
            }
        }
        if let Some(ac) = w.extra.get("v2_address_chain") {
            let w_key = (ac.get("round").and_then(Value::as_i64).unwrap_or(0), ac.get("version").and_then(Value::as_u64).unwrap_or(0));
            let my_key = t
                .extra
                .get("v2_address_chain")
                .map(|v| (v.get("round").and_then(Value::as_i64).unwrap_or(0), v.get("version").and_then(Value::as_u64).unwrap_or(0)))
                .unwrap_or((0, 0));
            if w_key > my_key {
                t.extra.insert("v2_address_chain".into(), ac.clone());
            }
        }
        if let Some(ppr) = w.extra.get("v2_pending_push_retry")
            && !t.extra.contains_key("v2_pending_push_retry")
            && !t.finished()
        {
            // Preserve a concurrently queued push retry unless this step replaced that chain with a newer version.
            let old_eff = ppr.get("old_effect").and_then(Value::as_str);
            let still_matches = old_eff.is_some_and(|oe| {
                t.extra.get("v2_open_chain").and_then(|c| c.get("push")).and_then(Value::as_str) == Some(oe)
                    || t.extra.get("v2_address_chain").and_then(|c| c.get("push")).and_then(Value::as_str) == Some(oe)
            });
            if still_matches {
                t.extra.insert("v2_pending_push_retry".into(), ppr.clone());
            }
        }
        if !w.extra.contains_key("v2_push_retry_stopped") {
            t.extra.remove("v2_push_retry_stopped");
        }
        // Never resurrect gate asks already settled via the Effects API.
        if let Some(settled) = w.extra.get("v2_settled_gate_asks").and_then(Value::as_array) {
            let mut merged: Vec<Value> = t.extra.get("v2_settled_gate_asks").and_then(Value::as_array).cloned().unwrap_or_default();
            for entry in settled {
                let msg_id = entry.get("message").and_then(Value::as_i64);
                if let Some(id) = msg_id {
                    t.asks.retain(|_, a| a.message != id);
                    if !merged.iter().any(|e| e.get("message").and_then(Value::as_i64) == Some(id)) {
                        merged.push(entry.clone());
                    }
                }
            }
            t.extra.insert("v2_settled_gate_asks".into(), Value::Array(merged));
            if t.phase() == "open_gate" && !t.asks.contains_key("open") && w.phase() == "opening" {
                t.phase = w.phase.clone();
            }
            if t.phase() == "push_gate" && !t.asks.contains_key("push") && w.phase() == "pushing" {
                t.phase = w.phase.clone();
            }
        }
    }
    t.extra.insert("v2_task_rev".into(), json!(db_rev + 1));
    core.store.put_build_task(&t.docket, &serde_json::to_string(t)?)?;
    let moved = was.as_ref().is_none_or(|w| w.state != t.state || w.phase != t.phase);
    if moved {
        core.append(&t.docket, "observed", &Who::Hub, None, json!({ "what": "build", "build": summary(t) }))?;
        let status = match t.state.as_str() {
            "queued" => Some("todo"),
            "active" | "open" => Some("in_progress"),
            "merged" => Some("done"),
            "closed" | "discarded" => Some("dropped"),
            _ => None,
        };
        if let (Some(s), Some(st)) = (status, core.store.state(&t.docket)?)
            && st.status != s
        {
            core.append(&t.docket, "set", &Who::Hub, None, json!({ "status": s }))?;
        }
    }
    index_panes(core, t);
    core.live_changed();
    Ok(())
}

/// Re-index panes for `t` after a transactional `build_tasks` update.
pub(crate) fn refresh_panes(core: &mut Core, t: &Task) {
    index_panes(core, t);
}

fn index_panes(core: &mut Core, t: &Task) {
    core.build.panes.retain(|_, (d, _)| *d != t.docket);
    if t.finished() {
        return;
    }
    core.build.panes.insert(t.label("builder"), (t.docket.clone(), "builder".into()));
    core.build.panes.insert(t.label("checker"), (t.docket.clone(), "checker".into()));
    // Pre-reviewers too, so a restarted hub (or a re-index) still knows them.
    for name in t.prereview.as_ref().and_then(|p| p["reviewers"].as_object()).into_iter().flat_map(|r| r.keys()) {
        let role = format!("reviewer:{name}");
        core.build.panes.insert(t.label(&role), (t.docket.clone(), role));
    }
}

/// Rebuild the pane map (and restore persisted push-retry attention) from every Build (at start).
pub fn load(core: &mut Core) -> Result<()> {
    for t in all(core)? {
        index_panes(core, &t);
        if !t.finished()
            && let Some(att) = effects::pending_push_retry_attention(&t)
        {
            core.build.attention.insert(t.docket.clone(), att);
        }
    }
    Ok(())
}

/// The Build docket and role of a pane in the build session, if it's one.
pub fn pane_docket(core: &Core, pane: &crate::mirror::Pane) -> Option<(String, String)> {
    if core.mirror.session_label(&pane.session_id) != session_name() {
        return None;
    }
    core.build.panes.get(&pane.label).cloned()
}

/// A branch name from outside (a Linear issue's) that's safe to hand git as
/// a ref: not an option (`-x`), and nothing `git check-ref-format` refuses.
/// Any other is left out, and the Build names its own branch.
pub fn safe_branch(b: &str) -> bool {
    !b.is_empty()
        && b.len() <= 200
        && !b.starts_with(['-', '/', '.'])
        && !b.ends_with(['/', '.'])
        && !b.ends_with(".lock")
        && !b.contains("..")
        && !b.contains("//")
        && !b.contains("@{")
        && !b.contains("/.")
        && b.chars().all(|c| !c.is_control() && !c.is_whitespace() && !matches!(c, '~' | '^' | ':' | '?' | '*' | '[' | '\\'))
}

/// What happened, in words, on the docket.
pub fn event(core: &mut Core, docket: &str, what: &str, body: String, data: Value) -> Result<()> {
    let mut data = data;
    data["what"] = json!("build-event");
    data["event"] = json!(what);
    core.append(docket, "observed", &Who::Hub, Some(body), data)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_safe_branch_name_from_outside_is_used() {
        for ok in ["jordan/eng-142-retry-webhooks", "feature/a.b_c-1"] {
            assert!(safe_branch(ok), "{ok}");
        }
        for bad in ["", "-x", "--upload-pack=evil", "a..b", "a b", "a:b", "x.lock", "a/", "a//b", "a/.b", "a@{1}", "a\nb", "~x", "a*"] {
            assert!(!safe_branch(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_builds_pre_reviewers_stay_in_its_pane_map() {
        let mut core = crate::hub::test_core();
        let t = Task { docket: "D-41".into(), state: "building".into(), prereview: Some(json!({ "n": 1, "reviewers": { "codex": {}, "claude": {} } })), ..Default::default() };
        index_panes(&mut core, &t);
        assert_eq!(core.build.panes.get("d-41-codex"), Some(&("D-41".to_string(), "reviewer:codex".to_string())));
        assert!(core.build.panes.contains_key("d-41-claude"));
        assert!(core.build.panes.contains_key("d-41-check"));
    }
}
