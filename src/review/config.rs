//! The Review protocol's config: `~/.config/wheelhouse/review.lua`, a Lua
//! file that returns a table (docs/review.md has the keys). LuaJIT reads
//! it: settings come out as JSON, and functions (the effort policy, guides)
//! are called per PR. `wh import rex-reviewer` writes it from rex-reviewer's.

use anyhow::{Result, anyhow, bail};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;

use super::lua;
use super::posting::{self, Post};

pub const LEVELS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
/// The agents Review and Build run: Codex, Claude Code, Antigravity, Pi.
pub const AGENTS: [&str; 4] = ["codex", "claude", "agy", "pi"];
pub const MAX_REVIEWERS: usize = 4;
/// A push mid-round waits this long for another before the round follows.
pub const DEFAULT_SETTLE: u64 = 120;
/// Without an `on_push` in review.lua, a push that changes fewer lines of
/// the PR's own diff than this goes to the checker alone.
pub const CHECKER_PUSH_LINES: i64 = 40;

/// A guide resolved either to a local file on the control plane or to inline instructions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GuideSource {
    File(PathBuf),
    Inline(String),
}

/// Who follows a push mid-round.
#[derive(Clone, Debug, PartialEq)]
pub enum OnPush {
    /// The checker reviews the new commits itself, and checks the drafts
    /// at the new head; the reviewers aren't asked again.
    Checker,
    /// The reviewers review the new commits (told at their next step if
    /// they're still at work), then the checker checks.
    Reviewers,
}

#[derive(Clone, Debug)]
pub struct Repo {
    pub checkout: PathBuf,
    pub notes: String,
    /// This repo's own `post`, over the config's.
    pub post: Option<Post>,
    /// Placement mode for v2 roles (`auto`, `pool:<name>`, or `pin:<label>`).
    pub placement: String,
    /// Per-repo override of provider pools opted into `auto` placement.
    pub auto_pools: Option<Vec<String>>,
    /// Per-repo placement override for blind reviewers (defaults to `placement`).
    pub reviewer_placement: Option<String>,
    /// Per-repo placement override for checkers (defaults to `placement`).
    pub checker_placement: Option<String>,
    /// Required worker tools/labels/tags for v2 roles.
    pub requires: Vec<String>,
    /// Per-repo blind reviewers overriding global `review.reviewers`, if set.
    pub reviewers: Option<Vec<ReviewerCfg>>,
    /// Per-repo checker overriding global `review.checker`, if set (`(agent, extra_args)`).
    pub checker: Option<(String, Vec<String>)>,
}

impl Repo {
    /// Effective placement string for blind reviewers in this repo.
    pub fn effective_reviewer_placement(&self) -> &str {
        self.reviewer_placement.as_deref().unwrap_or(&self.placement)
    }

    /// Effective placement string for checkers in this repo.
    pub fn effective_checker_placement(&self) -> &str {
        self.checker_placement.as_deref().unwrap_or(&self.placement)
    }
}

#[derive(Clone, Debug)]
pub struct ReviewerCfg {
    pub name: String,
    pub agent: String,
    pub extra_args: Vec<String>,
    /// 1-based, in the config's order; the first is the primary.
    pub index: usize,
}

#[derive(Clone, Debug, Default)]
pub struct AgentCfg {
    pub program: Option<String>,
    pub args: Option<Vec<String>>,
    pub extra_args: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub path: PathBuf,
    pub raw: Value,
    pub repos: BTreeMap<String, Repo>,
    pub reviewers: Vec<ReviewerCfg>,
    pub checker: String,
    pub checker_extra_args: Vec<String>,
    /// Who posts a checked review, unless a repo says otherwise.
    pub post: Post,
    pub max_rounds: usize,
    pub poll_seconds: u64,
    /// How long a push mid-round waits for the head to hold still before
    /// the round follows it, so pushes minutes apart are followed once.
    pub settle_seconds: u64,
    pub caches: Vec<PathBuf>,
    pub agents: BTreeMap<String, AgentCfg>,
    /// Folders put first on the agents' PATH (node for a hook, say).
    pub path_dirs: Vec<String>,
}

/// Wheelhouse's config folder: `~/.config/wheelhouse`.
/// Wheelhouse's config (settings, review.lua, build.lua, briefs): `$WH_CONFIG`
/// for a second hub beside the daily one, or `~/.config/wheelhouse`.
pub fn dir() -> PathBuf {
    std::env::var_os("WH_CONFIG").map(PathBuf::from).unwrap_or_else(|| crate::paths::wh_home().join(".config/wheelhouse"))
}

/// Where the config is: `$WH_REVIEW_CONFIG`, or `~/.config/wheelhouse/review.lua`.
pub fn path() -> PathBuf {
    std::env::var_os("WH_REVIEW_CONFIG").map(PathBuf::from).unwrap_or_else(|| dir().join("review.lua"))
}

/// Bring rex-reviewer's config over: its `config.lua` becomes
/// `review.lua`, and its guides move under `~/.config/wheelhouse/guides`,
/// with the config's paths to them rewritten. Its own files stay.
pub fn import_rex_reviewer() -> Result<Vec<PathBuf>> {
    let to = path();
    if to.exists() {
        bail!("{} already exists; Wheelhouse's review config is its own now", crate::paths::tilde(&to.to_string_lossy()));
    }
    let from_dir = std::env::var_os("REX_REVIEWER_CONFIG_DIR").map(PathBuf::from).unwrap_or_else(|| crate::paths::wh_home().join(".config/rex-reviewer"));
    let from = from_dir.join("config.lua");
    let text = std::fs::read_to_string(&from).map_err(|e| anyhow!("reading {}: {e}", from.display()))?;
    let mut written = Vec::new();
    let guides_from = from_dir.join("guides");
    let guides_to = to.parent().unwrap_or(&dir()).join("guides");
    if guides_from.is_dir() {
        std::fs::create_dir_all(&guides_to)?;
        for e in std::fs::read_dir(&guides_from)?.flatten() {
            let dest = guides_to.join(e.file_name());
            if e.path().is_file() && !dest.exists() {
                std::fs::copy(e.path(), &dest)?;
                written.push(dest);
            }
        }
    }
    let home = crate::paths::home().to_string_lossy().into_owned();
    let mut text = text
        .replace("~/.config/rex-reviewer/guides/", "~/.config/wheelhouse/guides/")
        .replace(&format!("{home}/.config/rex-reviewer/guides/"), &format!("{home}/.config/wheelhouse/guides/"));
    text = format!(
        "-- Wheelhouse's review config (docs/review.md), brought over from rex-reviewer's\n-- on {}. Edit it here; rex-reviewer's copy is no longer read.\n{text}",
        crate::time::now()
    );
    if let Some(d) = to.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(&to, text)?;
    written.insert(0, to);
    Ok(written)
}

pub const DEFAULT_CACHES: [&str; 12] = [
    "~/Library/Caches/go-build",
    "~/.cache/go-build",
    "~/go/pkg/mod",
    "~/.npm",
    "~/Library/pnpm/store",
    "~/.local/share/pnpm/store",
    "~/.cache/uv",
    "~/Library/Caches/ms-playwright",
    "~/.cache/ms-playwright",
    "~/.cargo/registry",
    "~/.cargo/git",
    "~/.cargo/advisory-dbs",
];

fn strings(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

fn is_fn(v: &Value) -> Option<&str> {
    v["$fn"].as_str()
}

pub fn load() -> Result<Config> {
    let path = path();
    let base = if path.exists() { lua::dump(&path)? } else { Value::Object(Default::default()) };
    let raw = crate::settings::overlaid(base, "review");
    let has_repos = raw["repos"].as_object().is_some_and(|o| o.values().any(|v| !v.is_null() && v != &Value::Bool(false)));
    if !path.exists() && !has_repos {
        bail!("no review config at {} (docs/review.md; wh import rex-reviewer brings rex-reviewer's over)", crate::paths::tilde(&path.to_string_lossy()));
    }
    from_value(path, raw)
}

fn parse_reviewers_list(list: &[Value], at: &str) -> Result<Vec<ReviewerCfg>> {
    if list.is_empty() || list.len() > MAX_REVIEWERS {
        bail!("{at}: one to {MAX_REVIEWERS}");
    }
    let mut reviewers: Vec<ReviewerCfg> = Vec::new();
    for (i, r) in list.iter().enumerate() {
        let (name, agent, extra) = match r {
            Value::String(s) => (s.clone(), s.clone(), Vec::new()),
            Value::Object(_) => {
                let agent = r["agent"].as_str().or(r["name"].as_str()).unwrap_or("codex").to_string();
                let name = r["name"].as_str().map(str::to_string).unwrap_or_else(|| agent.clone());
                (name, agent, strings(&r["extra_args"]))
            }
            _ => bail!("{at}[{}] must be an agent name or a table", i + 1),
        };
        if !AGENTS.contains(&agent.as_str()) {
            bail!("{at}[{}]: agent must be codex, claude, agy or pi, not {agent}", i + 1);
        }
        let ok_name = name.len() <= 12 && name.starts_with(|c: char| c.is_ascii_lowercase()) && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if !ok_name || name == "check" {
            bail!("{at}[{}]: name {name:?} must be a-z, 0-9 and -, start with a letter, be at most 12 long, and not be \"check\"", i + 1);
        }
        if reviewers.iter().any(|x| x.name == name) {
            bail!("{at}: {name} is listed twice");
        }
        reviewers.push(ReviewerCfg { name, agent, extra_args: extra, index: i + 1 });
    }
    Ok(reviewers)
}

fn parse_checker_value(v: &Value, default_agent: &str, at: &str) -> Result<(String, Vec<String>)> {
    let (checker, extra) = match v {
        Value::Null => (default_agent.to_string(), Vec::new()),
        Value::String(s) => (s.clone(), Vec::new()),
        Value::Object(_) => (v["agent"].as_str().unwrap_or(default_agent).to_string(), strings(&v["extra_args"])),
        _ => bail!("{at} must be an agent name or a table"),
    };
    if !AGENTS.contains(&checker.as_str()) {
        bail!("{at} must be codex, claude, agy or pi, not {checker}");
    }
    Ok((checker, extra))
}

pub fn from_value(path: PathBuf, raw: Value) -> Result<Config> {
    let list: Vec<Value> = match (&raw["reviewers"], &raw["reviewer"]) {
        (Value::Array(a), _) => a.clone(),
        (other, _) if !other.is_null() => bail!("reviewers must be a list"),
        (_, Value::String(s)) => vec![Value::String(s.clone())],
        (_, other) if !other.is_null() => bail!("reviewer must be an agent name"),
        // Claude Code by default; Codex is one line away in review.lua.
        _ => vec![Value::String("claude".into())],
    };
    let reviewers = parse_reviewers_list(&list, "reviewers")?;
    let (checker, checker_extra_args) = parse_checker_value(&raw["checker"], "claude", "checker")?;

    let mut repos = BTreeMap::new();
    for (slug, r) in raw["repos"].as_object().into_iter().flatten() {
        if r.is_null() || r == &Value::Bool(false) {
            continue;
        }
        if slug.split('/').count() != 2 {
            bail!("repos: {slug} isn't owner/name");
        }
        let checkout = match r["checkout"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            Some(p) => crate::paths::expand(p),
            None => crate::control::bundles::mirror_path(&crate::paths::state_dir(), slug).unwrap_or_default(),
        };
        let post = posting::parse(&r["post"], &format!("repos[\"{slug}\"].post"))?;
        let placement = match r["placement"].as_str() {
            Some(p) if !p.trim().is_empty() => {
                let p = p.trim();
                if !crate::settings::registry::placement_setting_ok(p) {
                    bail!("repos[\"{slug}\"].placement: {p:?} isn't a placement: use auto, pool:<name>, or pin:<label>");
                }
                p.to_string()
            }
            None | Some(_) if r["placement"].is_null() => "auto".to_string(),
            _ => bail!("repos[\"{slug}\"].placement must be a string (auto, pool:<name>, or pin:<label>)"),
        };
        let parse_opt_placement = |field: &str| -> Result<Option<String>> {
            match &r[field] {
                Value::Null => Ok(None),
                Value::String(p) => {
                    let p = p.trim();
                    if p.is_empty() {
                        return Ok(None);
                    }
                    if !crate::settings::registry::placement_setting_ok(p) {
                        bail!("repos[\"{slug}\"].{field}: {p:?} isn't a placement: use auto, pool:<name>, or pin:<label>");
                    }
                    Ok(Some(p.to_string()))
                }
                other => bail!("repos[\"{slug}\"].{field} must be a string (auto, pool:<name>, or pin:<label>), not {other}"),
            }
        };
        let reviewer_placement = parse_opt_placement("reviewer_placement")?;
        let checker_placement = parse_opt_placement("checker_placement")?;
        let auto_pools = match &r["auto_pools"] {
            Value::Null => None,
            Value::Array(arr) => {
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    let Some(s) = item.as_str().map(str::trim) else {
                        bail!("repos[\"{slug}\"].auto_pools entries must be strings (<provider>:<pool>), not {item}");
                    };
                    if !crate::settings::registry::auto_pool_ok(s) {
                        bail!("repos[\"{slug}\"].auto_pools: {s:?} isn't a provider pool name (<provider>:<pool>)");
                    }
                    out.push(s.to_string());
                }
                Some(out)
            }
            other => bail!("repos[\"{slug}\"].auto_pools must be a list of <provider>:<pool> strings, not {other}"),
        };
        let requires = strings(&r["requires"]);
        let repo_reviewers = match (&r["reviewers"], &r["reviewer"]) {
            (Value::Array(a), _) => Some(parse_reviewers_list(a, &format!("repos[\"{slug}\"].reviewers"))?),
            (other, _) if !other.is_null() => bail!("repos[\"{slug}\"].reviewers must be a list"),
            (_, Value::String(s)) => Some(parse_reviewers_list(&[Value::String(s.clone())], &format!("repos[\"{slug}\"].reviewer"))?),
            (_, other) if !other.is_null() => bail!("repos[\"{slug}\"].reviewer must be an agent name"),
            _ => None,
        };
        let repo_checker = if r["checker"].is_null() { None } else { Some(parse_checker_value(&r["checker"], &checker, &format!("repos[\"{slug}\"].checker"))?) };
        repos.insert(
            slug.clone(),
            Repo {
                checkout,
                notes: r["notes"].as_str().unwrap_or("").to_string(),
                post,
                placement,
                auto_pools,
                reviewer_placement,
                checker_placement,
                requires,
                reviewers: repo_reviewers,
                checker: repo_checker,
            },
        );
    }
    if repos.is_empty() {
        bail!("the config lists no repos");
    }

    let post = posting::parse(&raw["post"], "post")?.unwrap_or(Post::Ask);
    let mut caches: Vec<String> = if raw["caches"].is_array() { strings(&raw["caches"]) } else { DEFAULT_CACHES.iter().map(|s| s.to_string()).collect() };
    caches.extend(strings(&raw["extra_caches"]));
    let mut agents = BTreeMap::new();
    for name in AGENTS {
        let a = &raw["agents"][name];
        agents.insert(
            name.to_string(),
            AgentCfg { program: a["program"].as_str().map(str::to_string), args: a["args"].is_array().then(|| strings(&a["args"])), extra_args: strings(&a["extra_args"]) },
        );
    }
    let pushes = std::iter::once(("on_push".to_string(), &raw["on_push"])).chain(
        raw["repos"].as_object().into_iter().flatten().filter(|(_, r)| !r.is_null() && *r != &Value::Bool(false)).map(|(k, r)| (format!("repos[\"{k}\"].on_push"), &r["on_push"])),
    );
    for (at, v) in pushes {
        let ok = v.is_null() || is_fn(v).is_some() || matches!(v.as_str(), Some("by_size" | "checker" | "reviewers"));
        if !ok {
            bail!("{at} must be \"checker\", \"reviewers\", or a function that returns one, not {v}");
        }
    }
    for slot in raw["guides"].as_object().into_iter().flatten().map(|(k, _)| k) {
        if !matches!(slot.as_str(), "review" | "style" | "merge_risk" | "check") {
            bail!("guides.{slot}: the slots are review, style, merge_risk and check");
        }
    }
    Ok(Config {
        path,
        repos,
        reviewers,
        checker,
        checker_extra_args,
        post,
        max_rounds: raw["max_rounds"].as_u64().filter(|n| *n >= 1).unwrap_or(3) as usize,
        poll_seconds: raw["poll_seconds"].as_u64().unwrap_or(180).max(30),
        settle_seconds: std::env::var("WH_REVIEW_SETTLE").ok().and_then(|v| v.parse().ok()).or(raw["settle_seconds"].as_u64()).unwrap_or(DEFAULT_SETTLE).min(3600),
        caches: caches.iter().map(|c| crate::paths::expand(c)).collect(),
        agents,
        path_dirs: strings(&raw["path"]).iter().map(|d| crate::paths::expand(d).display().to_string()).collect(),
        raw,
    })
}

impl Config {
    pub fn repo_list(&self) -> Vec<String> {
        self.repos.keys().cloned().collect()
    }

    /// Blind reviewers configured for `repo`: its own `reviewers`, or the global list.
    pub fn reviewers_for(&self, repo: &str) -> &[ReviewerCfg] {
        self.repos.get(repo).and_then(|r| r.reviewers.as_deref()).unwrap_or(&self.reviewers)
    }

    /// One configured reviewer for `repo` by name, respecting per-repo overrides.
    pub fn reviewer_for(&self, repo: &str, name: &str) -> Option<&ReviewerCfg> {
        self.reviewers_for(repo).iter().find(|r| r.name == name)
    }

    /// Checker agent for `repo`: its own `checker`, or the global one.
    pub fn checker_for(&self, repo: &str) -> &str {
        self.repos.get(repo).and_then(|r| r.checker.as_ref().map(|(a, _)| a.as_str())).unwrap_or(&self.checker)
    }

    /// Extra args for `repo`'s checker: its own `checker.extra_args`, or the global ones.
    pub fn checker_extra_args_for(&self, repo: &str) -> &[String] {
        self.repos.get(repo).and_then(|r| r.checker.as_ref().map(|(_, args)| args.as_slice())).unwrap_or(&self.checker_extra_args)
    }

    /// Raw JSON entry for `reviewer` on `repo`, checking `repos[repo].reviewers` when the repo overrides reviewers.
    fn raw_reviewer(&self, repo: &str, reviewer: &str) -> Option<&Value> {
        let arr = if self.repos.get(repo).is_some_and(|r| r.reviewers.is_some()) { self.raw["repos"][repo]["reviewers"].as_array() } else { self.raw["reviewers"].as_array() };
        arr.and_then(|a| a.iter().find(|r| r["name"].as_str().or(r["agent"].as_str()) == Some(reviewer)))
    }

    /// Who posts a checked review in `repo`: its own `post`, or the config's.
    pub fn post_for(&self, repo: &str) -> &Post {
        self.repos.get(repo).and_then(|r| r.post.as_ref()).unwrap_or(&self.post)
    }

    pub fn agent(&self, name: &str) -> AgentCfg {
        self.agents.get(name).cloned().unwrap_or_default()
    }

    /// A value from the config, calling it with `arg` if it's a function.
    fn value(&self, v: &Value, arg: &Value) -> Result<Value> {
        match is_fn(v) {
            Some(p) => lua::call(&self.path, p, arg),
            None => Ok(v.clone()),
        }
    }

    /// The effort for `slot` (`review` or `check`) on this PR: the reviewer's
    /// (or repo checker's) own, the repo's, then the global one. `None`: the agent's own setting.
    pub fn effort(&self, repo: &str, slot: &str, view: &Value, reviewer: Option<&str>) -> Result<Option<String>> {
        let rv = reviewer.and_then(|n| self.raw_reviewer(repo, n));
        let checker_effort =
            if !self.raw["repos"][repo]["checker"].is_null() { self.raw["repos"][repo]["checker"]["effort"].clone() } else { self.raw["checker"]["effort"].clone() };
        let candidates = [
            if slot == "review" { rv.map(|r| r["effort"].clone()) } else { Some(checker_effort) },
            Some(self.raw["repos"][repo]["effort"][slot].clone()),
            Some(self.raw["effort"][slot].clone()),
        ];
        let Some(v) = candidates.into_iter().flatten().find(|v| !v.is_null()) else { return Ok(None) };
        if v.is_object() && v.get("by_size").is_some() {
            let rule = posting::parse_effort(&v, &format!("effort.{slot}"))?;
            return match rule {
                Some(r) => r.resolve(view, self.path.exists().then_some(self.path.as_path()), &format!("effort.{slot}")),
                None => Ok(None),
            };
        }
        let out = self.value(&v, view)?;
        match out {
            Value::Null | Value::Bool(false) => Ok(None),
            Value::String(s) if LEVELS.contains(&s.as_str()) => Ok(Some(s)),
            other => bail!("effort.{slot} returned {other} for {repo}#{}; return low, medium, high, xhigh, or max, or nil for the agent's own setting", view["pr"]),
        }
    }

    /// A guide resolved either to a local file on the control plane or to inline text.
    pub fn guide_source(&self, repo: &str, slot: &str, reviewer: Option<&str>, entry: &Value) -> Result<Option<GuideSource>> {
        let rv = reviewer.and_then(|n| self.raw_reviewer(repo, n));
        let default = match slot {
            "style" | "merge_risk" => Value::String("bundled".into()),
            _ => Value::Bool(false),
        };
        let candidates = [
            if slot == "review" { rv.map(|r| r["guides"][slot].clone()) } else { None },
            Some(self.raw["repos"][repo]["guides"][slot].clone()),
            Some(self.raw["guides"][slot].clone()),
        ];
        let v = candidates.into_iter().flatten().find(|v| !v.is_null()).unwrap_or(default);
        let v = self.value(&v, entry)?;
        let s = match v {
            Value::Null | Value::Bool(false) => return Ok(None),
            Value::String(s) if s.is_empty() => return Ok(None),
            Value::String(s) => s,
            _ => bail!("guides.{slot} for {repo} must be a path, instructions, a function, or false"),
        };
        if s == "bundled" {
            let path = super::bundled_guide(slot).ok_or_else(|| anyhow!("guides.{slot}: there's no bundled guide for {slot}"))?;
            return Ok(Some(GuideSource::File(path)));
        }
        let expanded = crate::paths::expand(&s);
        if expanded.is_absolute() && !s.contains('\n') {
            if !expanded.exists() {
                bail!("guides.{slot} for {repo}: {} doesn't exist", expanded.display());
            }
            return Ok(Some(GuideSource::File(expanded)));
        }
        Ok(Some(GuideSource::Inline(s)))
    }

    /// The guide for `slot`, as instructions for the brief, or `None`.
    pub fn guide(&self, repo: &str, slot: &str, reviewer: Option<&str>, entry: &Value) -> Result<Option<String>> {
        Ok(self.guide_source(repo, slot, reviewer, entry)?.map(|g| match g {
            GuideSource::File(path) => format!("Read `{}` and follow it.", path.display()),
            GuideSource::Inline(s) => s,
        }))
    }

    pub fn merge_risk_enabled(&self, repo: &str, entry: &Value) -> bool {
        self.guide(repo, "merge_risk", None, entry).ok().flatten().is_some()
    }

    /// Who follows this push (`view` is the PR's effort view plus the
    /// push's `push_lines`, `push_files`, `push_commits` and `phase`): the
    /// repo's `on_push`, then the config's, else by size. With why, for the
    /// record. A policy that fails or returns something else falls back to
    /// the reviewers, the careful choice, and says so.
    pub fn on_push(&self, repo: &str, view: &Value) -> (OnPush, String) {
        let lines = view["push_lines"].as_i64().unwrap_or(i64::MAX);
        let v = [&self.raw["repos"][repo]["on_push"], &self.raw["on_push"]].into_iter().find(|v| !v.is_null() && v.as_str() != Some("by_size"));
        let Some(v) = v else {
            return if lines < CHECKER_PUSH_LINES {
                (OnPush::Checker, format!("it changes {lines} line{} of the PR's own diff", if lines == 1 { "" } else { "s" }))
            } else {
                (OnPush::Reviewers, format!("it changes {lines} lines of the PR's own diff"))
            };
        };
        match self.value(v, view) {
            Ok(Value::String(s)) if s == "checker" => (OnPush::Checker, "`on_push` in review.lua returned checker".into()),
            Ok(Value::String(s)) if s == "reviewers" => (OnPush::Reviewers, "`on_push` in review.lua returned reviewers".into()),
            Ok(other) => (OnPush::Reviewers, format!("`on_push` in review.lua returned {other}, not checker or reviewers")),
            Err(e) => (OnPush::Reviewers, format!("`on_push` in review.lua failed: {}", format!("{e:#}").lines().next().unwrap_or("?"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    pub fn sample() -> Value {
        json!({
            "repos": { "o/api": { "checkout": "~/git/api", "notes": "Run `just test`." } },
            "reviewers": [{ "name": "claude", "agent": "claude" }, { "name": "claude-2", "agent": "claude" }],
            "checker": "claude", "post": "auto", "max_rounds": 2,
            "guides": { "review": "Look hard at retries.", "check": false },
            "effort": { "review": "high" },
        })
    }

    #[test]
    fn a_config_reads_with_rex_reviewers_defaults() {
        let c = from_value("/x/config.lua".into(), sample()).unwrap();
        assert_eq!(c.repo_list(), ["o/api"]);
        assert!(c.repos["o/api"].checkout.ends_with("git/api"));
        assert_eq!(c.reviewers.iter().map(|r| (r.name.as_str(), r.index)).collect::<Vec<_>>(), [("claude", 1), ("claude-2", 2)]);
        assert_eq!((c.checker.as_str(), c.post.kind(), c.max_rounds, c.poll_seconds), ("claude", "auto", 2, 180));
        assert_eq!(c.caches.len(), 12);
        let view = json!({ "repo": "o/api", "pr": 1 });
        assert_eq!(c.effort("o/api", "review", &view, Some("claude")).unwrap().as_deref(), Some("high"));
        assert_eq!(c.effort("o/api", "check", &view, None).unwrap(), None);
        assert_eq!(c.guide("o/api", "review", Some("claude"), &json!({})).unwrap().as_deref(), Some("Look hard at retries."));
        assert_eq!(c.guide("o/api", "check", None, &json!({})).unwrap(), None);
        assert!(c.guide("o/api", "style", None, &json!({})).unwrap().unwrap().starts_with("Read `"));
        assert!(c.merge_risk_enabled("o/api", &json!({})));
    }

    #[test]
    fn a_repo_can_post_its_own_way() {
        let mut v = sample();
        v["post"] = json!("ask");
        v["repos"]["o/web"] = json!({ "checkout": "~/git/web", "post": { "auto": { "verdict": "approve", "max_lines": 200 } } });
        let c = from_value("/x".into(), v).unwrap();
        assert_eq!(c.post_for("o/api"), &Post::Ask);
        assert_eq!(c.post_for("o/web").kind(), "rule");
        assert_eq!(c.post_for("o/elsewhere"), &Post::Ask);
        let mut v = sample();
        v.as_object_mut().unwrap().remove("post");
        assert_eq!(from_value("/x".into(), v).unwrap().post, Post::Ask, "ask by default");
    }

    #[test]
    fn a_push_goes_to_the_checker_or_the_reviewers() {
        let c = from_value("/x".into(), sample()).unwrap();
        assert_eq!(c.settle_seconds, std::env::var("WH_REVIEW_SETTLE").ok().and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_SETTLE));
        let (who, why) = c.on_push("o/api", &json!({ "push_lines": 1 }));
        assert_eq!((who, why.as_str()), (OnPush::Checker, "it changes 1 line of the PR's own diff"));
        assert_eq!(c.on_push("o/api", &json!({ "push_lines": 40 })).0, OnPush::Reviewers, "by size, without a policy");
        assert_eq!(c.on_push("o/api", &json!({})).0, OnPush::Reviewers, "a push it can't measure goes to the reviewers");
        let mut v = sample();
        v["on_push"] = json!("reviewers");
        v["repos"]["o/web"] = json!({ "checkout": "~/git/web", "on_push": "checker" });
        let c = from_value("/x".into(), v).unwrap();
        assert_eq!(c.on_push("o/api", &json!({ "push_lines": 1 })).0, OnPush::Reviewers);
        let (who, why) = c.on_push("o/web", &json!({ "push_lines": 900 }));
        assert_eq!((who, why.as_str()), (OnPush::Checker, "`on_push` in review.lua returned checker"), "the repo's own first");
        let mut v = sample();
        v["repos"]["o/api"]["on_push"] = json!("sometimes");
        assert_eq!(
            from_value("/x".into(), v).unwrap_err().to_string(),
            "repos[\"o/api\"].on_push must be \"checker\", \"reviewers\", or a function that returns one, not \"sometimes\""
        );
    }

    #[test]
    fn bad_configs_say_whats_wrong() {
        let mut v = sample();
        v["reviewers"] = json!([{ "name": "check", "agent": "claude" }]);
        assert!(from_value("/x".into(), v).unwrap_err().to_string().contains("not be \"check\""));
        let mut v = sample();
        v["reviewers"] = json!(["claude", "claude"]);
        assert!(from_value("/x".into(), v).unwrap_err().to_string().contains("twice"));
        let mut v = sample();
        v["post"] = json!("sometimes");
        assert!(from_value("/x".into(), v).is_err());
        let mut v = sample();
        v["repos"]["o/api"]["post"] = json!({ "auto": { "merge_risk": "huge" } });
        assert_eq!(from_value("/x".into(), v).unwrap_err().to_string(), "repos[\"o/api\"].post.auto.merge_risk must be low or medium, not \"huge\"");
        let mut v = sample();
        v["effort"]["review"] = json!("huge");
        let c = from_value("/x".into(), v).unwrap();
        assert!(c.effort("o/api", "review", &json!({ "pr": 3 }), None).unwrap_err().to_string().contains("returned \"huge\""));
    }

    #[test]
    fn per_repo_reviewers_and_checker_override_global_and_validate() {
        let mut v = sample();
        v["reviewers"] = json!([{ "agent": "codex", "name": "codex", "effort": "medium" }, { "agent": "agy", "name": "agy", "effort": "high" }]);
        v["checker"] = json!({ "agent": "claude", "extra_args": ["--model", "opus"], "effort": "high" });
        v["repos"]["o/studio"] = json!({
            "checkout": "~/git/studio",
            "reviewers": [
                { "agent": "claude", "extra_args": ["--model", "sonnet"], "effort": "xhigh", "guides": { "review": "Check Rust lifetimes." } },
                "agy"
            ],
            "checker": { "agent": "codex", "extra_args": ["--model", "gpt-5.6"], "effort": "max" }
        });
        v["repos"]["o/inherit-agent"] = json!({
            "checkout": "~/git/inherit",
            "checker": { "extra_args": ["--model", "haiku"], "effort": "low" }
        });

        let c = from_value("/x".into(), v).unwrap();
        let view = json!({ "pr": 1, "additions": 20, "deletions": 5 });

        // o/api inherits global reviewers and checker.
        assert_eq!(c.reviewers_for("o/api").iter().map(|r| (r.name.as_str(), r.agent.as_str())).collect::<Vec<_>>(), [("codex", "codex"), ("agy", "agy")]);
        assert_eq!(c.checker_for("o/api"), "claude");
        assert_eq!(c.checker_extra_args_for("o/api"), ["--model", "opus"]);
        assert_eq!(c.effort("o/api", "review", &view, Some("agy")).unwrap().as_deref(), Some("high"));
        assert_eq!(c.effort("o/api", "check", &view, None).unwrap().as_deref(), Some("high"));

        // o/studio uses its own reviewers, extra_args, guides, and checker without leaking global reviewer effort.
        assert_eq!(c.reviewers_for("o/studio").iter().map(|r| (r.name.as_str(), r.agent.as_str())).collect::<Vec<_>>(), [("claude", "claude"), ("agy", "agy")]);
        assert_eq!(c.reviewer_for("o/studio", "claude").unwrap().extra_args, ["--model", "sonnet"]);
        assert!(c.reviewer_for("o/studio", "codex").is_none());
        assert_eq!(c.checker_for("o/studio"), "codex");
        assert_eq!(c.checker_extra_args_for("o/studio"), ["--model", "gpt-5.6"]);
        assert_eq!(c.effort("o/studio", "review", &view, Some("claude")).unwrap().as_deref(), Some("xhigh"));
        // o/studio's plain "agy" falls back to global effort.review ("high" in sample()), not global reviewers' agy effort.
        assert_eq!(c.effort("o/studio", "review", &view, Some("agy")).unwrap().as_deref(), Some("high"));
        assert_eq!(c.effort("o/studio", "check", &view, None).unwrap().as_deref(), Some("max"));
        assert_eq!(c.guide("o/studio", "review", Some("claude"), &view).unwrap().as_deref(), Some("Check Rust lifetimes."));

        // o/inherit-agent overrides checker extra_args/effort while inheriting global checker agent ("claude").
        assert_eq!(c.checker_for("o/inherit-agent"), "claude");
        assert_eq!(c.checker_extra_args_for("o/inherit-agent"), ["--model", "haiku"]);
        assert_eq!(c.effort("o/inherit-agent", "check", &view, None).unwrap().as_deref(), Some("low"));

        // Invalid per-repo overrides are refused cleanly.
        let mut bad = sample();
        bad["repos"]["o/api"]["reviewers"] = json!([]);
        assert!(from_value("/x".into(), bad).unwrap_err().to_string().contains("one to 4"));

        let mut bad = sample();
        bad["repos"]["o/api"]["reviewers"] = json!(["claude", "claude"]);
        assert!(from_value("/x".into(), bad).unwrap_err().to_string().contains("twice"));

        let mut bad = sample();
        bad["repos"]["o/api"]["reviewers"] = json!("claude");
        assert!(from_value("/x".into(), bad).unwrap_err().to_string().contains("must be a list"));

        let mut bad = sample();
        bad["repos"]["o/api"]["checker"] = json!("bogus");
        assert!(from_value("/x".into(), bad).unwrap_err().to_string().contains("codex, claude, agy or pi"));

        let mut bad = sample();
        bad["repos"]["o/api"]["checker"] = json!(123);
        assert!(from_value("/x".into(), bad).unwrap_err().to_string().contains("must be an agent name or a table"));
    }
}
