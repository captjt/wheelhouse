//! The settings registry: one static table describing every setting
//! Wheelhouse exposes, its store, type and bounds, label, help, and access.
//!
//! `POST /api/settings`, `GET /api/settings/schema`, and `wh settings` all
//! read from [`REGISTRY`]. No other code describes a setting.

use serde_json::{Value, json};

use super::{GATES, SettingsError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setting {
    pub key: &'static str,
    pub store: Store,
    pub kind: Kind,
    /// JSON text for the default value, or `None` when Lua or code decides.
    pub default: Option<&'static str>,
    pub label: &'static str,
    pub help: &'static str,
    /// `"Review"`, `"Build"`, `"Agents"`, `"Costs"`, or `"Guides"`.
    pub section: &'static str,
    pub access: Access,
    /// Takes effect only after the hub restarts.
    pub restart: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Store {
    /// `~/.config/wheelhouse/settings.json` (laid over Lua configs).
    Settings,
    /// A key in the hub's SQLite `meta` table.
    Meta(&'static str),
    /// A Markdown guide or brief family under the config folder.
    Doc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Edit,
    #[allow(dead_code)]
    ReadOnly,
    #[allow(dead_code)]
    Hidden,
}

impl Access {
    pub fn as_str(self) -> &'static str {
        match self {
            Access::Edit => "edit",
            Access::ReadOnly => "read_only",
            Access::Hidden => "hidden",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Bool,
    Int {
        min: i64,
        max: i64,
    },
    Choice(&'static [&'static str]),
    Text {
        multiline: bool,
    },
    List(&'static Kind),
    Agent,
    Path {
        dir: bool,
    },
    #[allow(dead_code)]
    Duration {
        min_s: u64,
        max_s: u64,
    },
    PostRule,
    Gates,
    Checks,
    Prices,
    Doc,
}

static KIND_AGENT: Kind = Kind::Agent;
static KIND_TEXT_LINE: Kind = Kind::Text { multiline: false };

const RUNTIMES: &[&str] = &["herdr", "rex"];
const UPDATE_MODES: &[&str] = &["merge", "rebase"];
const PLAN_MODES: &[&str] = &["full", "summary", "off"];
const POST_OVERRIDES: &[&str] = &["config", "ask", "auto"];

/// Every setting Wheelhouse knows about in phase 2.
pub const REGISTRY: &[Setting] = &[
    // ---- Top-level ----
    Setting {
        key: "runtime",
        store: Store::Settings,
        kind: Kind::Choice(RUNTIMES),
        default: Some("\"herdr\""),
        label: "New agents open in",
        help: "Where wh start, Build and Review open new panes. Agents already running stay where they are.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "prices",
        store: Store::Settings,
        kind: Kind::Prices,
        default: None,
        label: "Model prices",
        help: "Overrides or adds token prices in dollars per million tokens for Recap.",
        section: "Costs",
        access: Access::Edit,
        restart: false,
    },
    // ---- Build ----
    Setting {
        key: "build.paused",
        store: Store::Meta("build.paused"),
        kind: Kind::Bool,
        default: Some("false"),
        label: "Pause Build",
        help: "Stops Build from picking up new issues while active Builds keep running.",
        section: "Build",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "build.gates",
        store: Store::Settings,
        kind: Kind::Gates,
        default: Some("{\"start\":\"auto\",\"start_cycle\":\"ask\",\"plan\":\"ask\",\"preview\":\"ask\",\"open\":\"ask\",\"address\":\"ask\",\"push\":\"ask\"}"),
        label: "Build gates",
        help: "Whether Build asks you or goes ahead on its own at each checkpoint.",
        section: "Build",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "build.builder",
        store: Store::Settings,
        kind: Kind::Agent,
        default: Some("\"claude\""),
        label: "Builder",
        help: "Plans the work, builds it, and addresses review comments.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "build.checker",
        store: Store::Settings,
        kind: Kind::Agent,
        default: Some("\"claude\""),
        label: "Build checker",
        help: "Judges the branch against the intent and the plan in a fresh session.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "build.prereview.reviewers",
        store: Store::Settings,
        kind: Kind::List(&KIND_AGENT),
        default: Some("[]"),
        label: "Pre-reviewers",
        help: "Blind reviewers that read the branch before the PR opens.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "build.prereview.loops",
        store: Store::Settings,
        kind: Kind::Int { min: 0, max: 5 },
        default: Some("1"),
        label: "Pre-review rounds",
        help: "How many times pre-reviewers may send the branch back before the PR opens.",
        section: "Build",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "build.fix_loops",
        store: Store::Settings,
        kind: Kind::Int { min: 0, max: 10 },
        default: Some("2"),
        label: "Fix rounds",
        help: "How often the checker or a failing check sends work back before asking you.",
        section: "Build",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "build.max_tasks",
        store: Store::Settings,
        kind: Kind::Int { min: 1, max: 10 },
        default: Some("2"),
        label: "Builds at once",
        help: "How many Builds run at the same time before others wait their turn.",
        section: "Build",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "build.update",
        store: Store::Settings,
        kind: Kind::Choice(UPDATE_MODES),
        default: Some("\"merge\""),
        label: "Bring in the base",
        help: "How a round catches up with its base branch: merge or rebase.",
        section: "Build",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "build.pr.draft",
        store: Store::Settings,
        kind: Kind::Bool,
        default: Some("true"),
        label: "Open PRs as drafts",
        help: "Opens new Build pull requests as drafts for you to mark ready.",
        section: "Build",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "build.pr.reviewers",
        store: Store::Settings,
        kind: Kind::List(&KIND_TEXT_LINE),
        default: Some("[]"),
        label: "PR reviewers",
        help: "GitHub logins requested as reviewers when a Build PR opens.",
        section: "Build",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "build.guides.plan_format",
        store: Store::Settings,
        kind: Kind::Path { dir: false },
        default: None,
        label: "Plan format guide",
        help: "Path or text replacing the built-in plan format guide.",
        section: "Guides",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "build.guides.pr_style",
        store: Store::Settings,
        kind: Kind::Path { dir: false },
        default: None,
        label: "PR style guide",
        help: "Path or text replacing the built-in PR style guide.",
        section: "Guides",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "build.sources.github.label",
        store: Store::Settings,
        kind: Kind::Text { multiline: false },
        default: None,
        label: "GitHub Build label",
        help: "GitHub issue label that starts a Build on an issue assigned to you.",
        section: "Build",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "build.sources.linear.teams.*",
        store: Store::Settings,
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Linear team repo",
        help: "Maps a Linear team key to the repo its issues build into.",
        section: "Build",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "build.sources.linear.label",
        store: Store::Settings,
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Linear Build label",
        help: "Linear issue label that starts a Build on an issue assigned to you.",
        section: "Build",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "build.sources.linear.cycle",
        store: Store::Settings,
        kind: Kind::Bool,
        default: Some("false"),
        label: "Active cycle intake",
        help: "Offers or starts a Build when a Linear issue assigned to you enters your active cycle.",
        section: "Build",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "build.sources.linear.skip_label",
        store: Store::Settings,
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Linear skip label",
        help: "Linear label that keeps an issue out of active cycle Build intake.",
        section: "Build",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "build.repos.*.checkout",
        store: Store::Settings,
        kind: Kind::Path { dir: true },
        default: None,
        label: "Build checkout",
        help: "Local git checkout Build creates worktrees from for this repo.",
        section: "Build",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "build.repos.*.notes",
        store: Store::Settings,
        kind: Kind::Text { multiline: true },
        default: Some("\"\""),
        label: "Build repo notes",
        help: "Repo rules included in every Build agent brief.",
        section: "Build",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "build.repos.*.base",
        store: Store::Settings,
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Base branch",
        help: "Branch Builds fork from and target, instead of the repo default.",
        section: "Build",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "build.repos.*.plan",
        store: Store::Settings,
        kind: Kind::Choice(PLAN_MODES),
        default: None,
        label: "Plan on PR",
        help: "How much of the plan goes into the pull request description.",
        section: "Build",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "build.repos.*.checks",
        store: Store::Settings,
        kind: Kind::Checks,
        default: Some("{}"),
        label: "Witnessed checks",
        help: "Commands the hub runs itself at each commit before opening a PR or pushing a round.",
        section: "Build",
        access: Access::Edit,
        restart: false,
    },
    // ---- Review ----
    Setting {
        key: "review.enabled",
        store: Store::Meta("review.enabled"),
        kind: Kind::Bool,
        default: Some("false"),
        label: "Review enabled",
        help: "Turns the Review protocol on or off for configured repos.",
        section: "Review",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "review.paused",
        store: Store::Meta("review.paused"),
        kind: Kind::Bool,
        default: Some("true"),
        label: "Pause Review",
        help: "Stops Review from starting new rounds while active rounds finish.",
        section: "Review",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "review.post_override",
        store: Store::Meta("review.post"),
        kind: Kind::Choice(POST_OVERRIDES),
        default: Some("\"config\""),
        label: "Posting for now",
        help: "Overrides the posting rule until you change it here or set the rule again.",
        section: "Review",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "review.reviewers",
        store: Store::Settings,
        kind: Kind::List(&KIND_AGENT),
        default: Some("[\"claude\"]"),
        label: "Reviewers",
        help: "Blind reviewers that inspect each pull request in their own worktrees.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "review.checker",
        store: Store::Settings,
        kind: Kind::Agent,
        default: Some("\"claude\""),
        label: "Review checker",
        help: "Merges reviewer drafts into one review, checks each finding, and rates merge risk.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "review.max_rounds",
        store: Store::Settings,
        kind: Kind::Int { min: 1, max: 10 },
        default: Some("3"),
        label: "Most review rounds",
        help: "How many review rounds run at the same time before others wait.",
        section: "Review",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "review.post",
        store: Store::Settings,
        kind: Kind::PostRule,
        default: Some("\"ask\""),
        label: "Posting rule",
        help: "Whether a checked review asks you before posting, posts on its own, or checks conditions.",
        section: "Review",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "review.guides.review",
        store: Store::Settings,
        kind: Kind::Path { dir: false },
        default: None,
        label: "Review guide",
        help: "Global review guide slot: path, inline text, or false to disable.",
        section: "Guides",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "review.guides.style",
        store: Store::Settings,
        kind: Kind::Path { dir: false },
        default: None,
        label: "Review style guide",
        help: "Global review style slot: path, inline text, bundled, or false to disable.",
        section: "Guides",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "review.guides.merge_risk",
        store: Store::Settings,
        kind: Kind::Path { dir: false },
        default: None,
        label: "Merge-risk guide",
        help: "Global merge-risk slot: path, inline text, bundled, or false to disable.",
        section: "Guides",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "review.guides.check",
        store: Store::Settings,
        kind: Kind::Path { dir: false },
        default: None,
        label: "Review check guide",
        help: "Global checker guide slot: path, inline text, or false to disable.",
        section: "Guides",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "review.repos.*.checkout",
        store: Store::Settings,
        kind: Kind::Path { dir: true },
        default: None,
        label: "Review checkout",
        help: "Local git checkout Review creates worktrees from for this repo.",
        section: "Review",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "review.repos.*.notes",
        store: Store::Settings,
        kind: Kind::Text { multiline: true },
        default: Some("\"\""),
        label: "Review repo notes",
        help: "Repo notes included in every reviewer brief.",
        section: "Review",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "review.repos.*.post",
        store: Store::Settings,
        kind: Kind::PostRule,
        default: None,
        label: "Repo posting rule",
        help: "Per-repo posting rule that overrides the global review posting rule.",
        section: "Review",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "review.repos.*.guides.review",
        store: Store::Settings,
        kind: Kind::Path { dir: false },
        default: None,
        label: "Repo review guide",
        help: "Per-repo review guide slot: path, inline text, or false to disable.",
        section: "Guides",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "review.repos.*.guides.style",
        store: Store::Settings,
        kind: Kind::Path { dir: false },
        default: None,
        label: "Repo style guide",
        help: "Per-repo review style slot: path, inline text, bundled, or false to disable.",
        section: "Guides",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "review.repos.*.guides.merge_risk",
        store: Store::Settings,
        kind: Kind::Path { dir: false },
        default: None,
        label: "Repo merge-risk guide",
        help: "Per-repo merge-risk slot: path, inline text, bundled, or false to disable.",
        section: "Guides",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "review.repos.*.guides.check",
        store: Store::Settings,
        kind: Kind::Path { dir: false },
        default: None,
        label: "Repo check guide",
        help: "Per-repo checker guide slot: path, inline text, or false to disable.",
        section: "Guides",
        access: Access::Edit,
        restart: false,
    },
    // ---- Doc families ----
    Setting {
        key: "docs.guides",
        store: Store::Doc,
        kind: Kind::Doc,
        default: None,
        label: "Guides",
        help: "Built-in and custom Markdown guides under guides/.",
        section: "Guides",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "docs.briefs.build",
        store: Store::Doc,
        kind: Kind::Doc,
        default: None,
        label: "Build briefs",
        help: "Prompt briefs given to Build agents under briefs/build/.",
        section: "Guides",
        access: Access::Edit,
        restart: false,
    },
    Setting {
        key: "docs.briefs.review",
        store: Store::Doc,
        kind: Kind::Doc,
        default: None,
        label: "Review briefs",
        help: "Prompt briefs given to Review agents under briefs/review/.",
        section: "Guides",
        access: Access::Edit,
        restart: false,
    },
];

impl Setting {
    pub fn is_pattern(&self) -> bool {
        self.key.contains('*')
    }

    pub fn default_value(&self) -> Option<Value> {
        self.default.and_then(|s| serde_json::from_str(s).ok())
    }

    /// Match a concrete dotted key (including repo slugs that contain dots)
    /// against this entry's key pattern, returning the captured `*` value.
    pub fn match_key(&self, key: &str) -> Option<Option<String>> {
        if !self.is_pattern() {
            return (self.key == key).then_some(None);
        }
        let (prefix, suffix) = self.key.split_once('*')?;
        let rest = key.strip_prefix(prefix)?;
        let cap = rest.strip_suffix(suffix)?;
        if cap.is_empty() {
            return None;
        }
        // For repos.*, the captured wildcard is an `owner/name` slug (no leading/trailing dot).
        if cap.starts_with('.') || cap.ends_with('.') {
            return None;
        }
        // For wildcard at the end (e.g. `build.sources.linear.teams.*`), disallow nested dots.
        if suffix.is_empty() && cap.contains('.') {
            return None;
        }
        Some(Some(cap.to_string()))
    }

    /// Match an explicit segment path (from a JSON object walk, where repo
    /// slugs are already single object keys and never split on dots).
    pub fn match_path(&self, segs: &[String]) -> Option<Option<String>> {
        let pat: Vec<&str> = self.key.split('.').collect();
        if pat.len() != segs.len() {
            return None;
        }
        let mut cap = None;
        for (p, s) in pat.iter().zip(segs.iter()) {
            if *p == "*" {
                if s.is_empty() {
                    return None;
                }
                cap = Some(s.clone());
            } else if *p != s.as_str() {
                return None;
            }
        }
        Some(cap)
    }

    /// Expand a pattern key with a concrete wildcard value (`*` -> `arg`).
    pub fn expand(&self, arg: &str) -> String {
        self.key.replacen('*', arg, 1)
    }
}

impl Kind {
    pub fn type_json(&self) -> Value {
        match self {
            Kind::Bool => json!({ "kind": "bool" }),
            Kind::Int { min, max } => json!({ "kind": "int", "min": min, "max": max }),
            Kind::Choice(opts) => json!({ "kind": "choice", "options": opts }),
            Kind::Text { multiline } => json!({ "kind": "text", "multiline": multiline }),
            Kind::List(inner) => json!({ "kind": "list", "item": inner.type_json() }),
            Kind::Agent => json!({ "kind": "agent", "options": crate::review::config::AGENTS }),
            Kind::Path { dir } => json!({ "kind": "path", "dir": dir }),
            Kind::Duration { min_s, max_s } => json!({ "kind": "duration", "min_s": min_s, "max_s": max_s }),
            Kind::PostRule => json!({ "kind": "post_rule" }),
            Kind::Gates => json!({ "kind": "gates", "keys": GATES.iter().map(|(k, ..)| *k).collect::<Vec<_>>() }),
            Kind::Checks => json!({ "kind": "checks" }),
            Kind::Prices => json!({ "kind": "prices" }),
            Kind::Doc => json!({ "kind": "doc" }),
        }
    }

    /// Validate `v` (non-null) against this kind for `key`.
    pub fn validate(&self, key: &str, v: &Value) -> Result<(), SettingsError> {
        let err = |msg: String| SettingsError::Bad { error: msg, key: Some(key.to_string()) };
        match self {
            Kind::Bool => {
                if !v.is_boolean() {
                    return Err(err(format!("{key} must be true or false, not {v}")));
                }
            }
            Kind::Int { min, max } => {
                let Some(n) = v.as_i64() else {
                    return Err(err(format!("{key} is a whole number ({min} to {max}), not {v}")));
                };
                if n < *min || n > *max {
                    return Err(err(format!("{key} is {min} to {max}, not {n}")));
                }
            }
            Kind::Choice(opts) => {
                // `build.repos.*.plan` accepts `false` as `"off"` (existing Lua/UI shape).
                if v == &Value::Bool(false) && opts.contains(&"off") && key.ends_with(".plan") {
                    return Ok(());
                }
                let ok = v.as_str().is_some_and(|s| opts.contains(&s));
                if !ok {
                    return Err(err(format!("{key} is one of {}, not {v}", opts.join(", "))));
                }
            }
            Kind::Text { multiline } => {
                let Some(s) = v.as_str() else {
                    return Err(err(format!("{key} must be text, not {v}")));
                };
                if !multiline && s.contains(['\n', '\r']) {
                    return Err(err(format!("{key} must be a single line")));
                }
            }
            Kind::List(inner) => {
                let Some(arr) = v.as_array() else {
                    return Err(err(format!("{key} must be a list, not {v}")));
                };
                if key == "review.reviewers" && (arr.is_empty() || arr.len() > crate::review::config::MAX_REVIEWERS) {
                    return Err(err(format!("{key} must list 1 to {} reviewers, not {}", crate::review::config::MAX_REVIEWERS, arr.len())));
                }
                for item in arr {
                    inner.validate(key, item)?;
                }
            }
            Kind::Agent => {
                validate_agent(key, v)?;
            }
            Kind::Path { dir: _ } => {
                // Review guide slots accept `false` to disable a bundled or global guide.
                if v == &Value::Bool(false) && is_review_guide_slot(key) {
                    return Ok(());
                }
                let Some(s) = v.as_str() else {
                    return Err(err(format!("{key} must be a path, not {v}")));
                };
                if s.trim().is_empty() || s.contains('\0') {
                    return Err(err(format!("{key} must be a non-empty path")));
                }
            }
            Kind::Duration { min_s, max_s } => {
                let Some(n) = v.as_u64() else {
                    return Err(err(format!("{key} is {min_s} to {max_s} seconds, not {v}")));
                };
                if n < *min_s || n > *max_s {
                    return Err(err(format!("{key} is {min_s} to {max_s} seconds, not {n}")));
                }
            }
            Kind::PostRule => {
                crate::review::posting::parse(v, key).map_err(|e| err(format!("{e:#}")))?;
            }
            Kind::Gates => {
                let Some(o) = v.as_object() else {
                    return Err(err(format!("{key} must be an object of gate values, not {v}")));
                };
                for (gk, gv) in o {
                    if !GATES.iter().any(|(k, ..)| k == gk) {
                        let known: Vec<&str> = GATES.iter().map(|(k, ..)| *k).collect();
                        return Err(SettingsError::Bad { error: format!("build.gates.{gk} isn't a gate (known: {})", known.join(", ")), key: Some(format!("{key}.{gk}")) });
                    }
                    match gv {
                        Value::Null => {}
                        Value::String(s) if s == "ask" || s == "auto" => {}
                        Value::Object(so) if gk == "start" => {
                            for (sk, sv) in so {
                                if !matches!(sk.as_str(), "label" | "cycle") {
                                    return Err(SettingsError::Bad { error: format!("build.gates.start.{sk} must be label or cycle"), key: Some(format!("{key}.{gk}.{sk}")) });
                                }
                                if !sv.is_null() && !matches!(sv.as_str(), Some("ask" | "auto")) {
                                    return Err(SettingsError::Bad { error: format!("build.gates.start.{sk} is ask or auto, not {sv}"), key: Some(format!("{key}.{gk}.{sk}")) });
                                }
                            }
                        }
                        other => {
                            return Err(SettingsError::Bad { error: format!("build.gates.{gk} is ask or auto, not {other}"), key: Some(format!("{key}.{gk}")) });
                        }
                    }
                }
            }
            Kind::Checks => {
                let Some(o) = v.as_object() else {
                    return Err(err(format!("{key} must be an object of checks, not {v}")));
                };
                for (name, c) in o {
                    match c {
                        Value::Null | Value::Bool(false) => {}
                        Value::String(s) if !s.trim().is_empty() => {}
                        Value::String(_) => {
                            return Err(err(format!("{key}.{name} has no command")));
                        }
                        Value::Object(co) => {
                            let Some(run) = co.get("run").and_then(Value::as_str) else {
                                return Err(err(format!("{key}.{name} needs `run`, the command")));
                            };
                            if run.trim().is_empty() {
                                return Err(err(format!("{key}.{name} has no command")));
                            }
                            if let Some(req) = co.get("required")
                                && !req.is_boolean()
                            {
                                return Err(err(format!("{key}.{name}.required must be true or false, not {req}")));
                            }
                            if let Some(to) = co.get("timeout") {
                                let Some(n) = to.as_i64() else {
                                    return Err(err(format!("{key}.{name}.timeout is 10 to 7200 seconds, not {to}")));
                                };
                                if !(10..=7200).contains(&n) {
                                    return Err(err(format!("{key}.{name}.timeout is 10 to 7200 seconds, not {n}")));
                                }
                            }
                        }
                        other => {
                            return Err(err(format!("{key}.{name} is a command, {{ run, required, timeout }}, or false, not {other}")));
                        }
                    }
                }
            }
            Kind::Prices => {
                if !v.is_object() {
                    return Err(err(format!("{key} must be an object of provider prices, not {v}")));
                }
            }
            Kind::Doc => {
                return Err(err(format!("{key} is edited through /api/settings/doc")));
            }
        }
        Ok(())
    }
}

fn is_review_guide_slot(key: &str) -> bool {
    key.starts_with("review.guides.") || (key.starts_with("review.repos.") && key.contains(".guides."))
}

fn validate_agent(key: &str, v: &Value) -> Result<(), SettingsError> {
    let err = |msg: String| SettingsError::Bad { error: msg, key: Some(key.to_string()) };
    let agents = crate::review::config::AGENTS;
    match v {
        Value::String(s) => {
            if !agents.contains(&s.as_str()) {
                return Err(err(format!("{key} is one of {}, not {v}", agents.join(", "))));
            }
        }
        Value::Object(o) => {
            let allowed_fields: &[&str] = if key == "review.reviewers" { &["agent", "name", "extra_args", "effort", "guides"] } else { &["agent", "extra_args", "effort"] };
            for (fk, fv) in o {
                if !allowed_fields.contains(&fk.as_str()) {
                    return Err(err(format!("{key}.{fk} isn't allowed in Settings (stays in Lua)")));
                }
                match fk.as_str() {
                    "agent" if !fv.is_null() => {
                        if !fv.as_str().is_some_and(|s| agents.contains(&s)) {
                            return Err(err(format!("{key}.agent is one of {}, not {fv}", agents.join(", "))));
                        }
                    }
                    "name" if !fv.is_null() => {
                        let Some(s) = fv.as_str() else {
                            return Err(err(format!("{key}.name must be text, not {fv}")));
                        };
                        let ok = s.len() <= 12 && s.starts_with(|c: char| c.is_ascii_lowercase()) && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
                        if !ok || s == "check" {
                            return Err(err(format!("{key}.name {s:?} must be a-z, 0-9 and -, start with a letter, at most 12 long, and not \"check\"")));
                        }
                    }
                    "extra_args" if !fv.is_null() => {
                        let ok = fv.as_array().is_some_and(|a| is_model_pin_extra_args(a));
                        if !ok {
                            return Err(err(format!(
                                "{key}.extra_args may only pin a model ([\"--model\", name] or [\"-m\", name]); other args reach outside the wall: edit review.lua yourself"
                            )));
                        }
                    }
                    "effort" if !fv.is_null() => {
                        if !fv.as_str().is_some_and(|s| !s.trim().is_empty()) {
                            return Err(err(format!("{key}.effort must be a non-empty string, not {fv}")));
                        }
                    }
                    "guides" if !fv.is_null() && !fv.is_object() => {
                        return Err(err(format!("{key}.guides must be an object, not {fv}")));
                    }
                    _ => {}
                }
            }
        }
        other => {
            return Err(err(format!("{key} is one of {}, not {other}", agents.join(", "))));
        }
    }
    Ok(())
}

/// Over the API, a role's `extra_args` may only pin a model:
/// `["--model", V]` or `["-m", V]` where `V` matches
/// `^[A-Za-z0-9][A-Za-z0-9._:/-]{0,79}$`. Anything else can bypass agent
/// walls (e.g. `--dangerously-skip-permissions`, `--mcp-config`, `-c`, `-e`).
fn is_model_pin_extra_args(a: &[Value]) -> bool {
    if a.len() != 2 {
        return false;
    }
    let Some(flag) = a[0].as_str() else { return false };
    if !matches!(flag, "--model" | "-m") {
        return false;
    }
    let Some(v) = a[1].as_str() else { return false };
    let b = v.as_bytes();
    !b.is_empty() && b.len() <= 80 && b[0].is_ascii_alphanumeric() && b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b':' | b'/' | b'-'))
}

/// Look up a setting by concrete dotted key (handling patterns and dotted repo slugs).
pub fn find(key: &str) -> Option<(&'static Setting, Option<String>)> {
    for s in REGISTRY {
        if let Some(cap) = s.match_key(key) {
            return Some((s, cap));
        }
    }
    None
}

/// Look up a setting by segment path from a JSON object walk.
pub fn find_path(segs: &[String]) -> Option<(&'static Setting, Option<String>)> {
    for s in REGISTRY {
        if let Some(cap) = s.match_path(segs) {
            return Some((s, cap));
        }
    }
    None
}

/// Whether `segs` is a strict prefix of at least one editable `Settings` or
/// `Meta` entry (so walking deeper into an object, or clearing it with `null`,
/// is allowed).
pub fn has_editable_prefix(segs: &[String]) -> bool {
    REGISTRY.iter().any(|s| {
        if s.access != Access::Edit || s.store == Store::Doc {
            return false;
        }
        let pat: Vec<&str> = s.key.split('.').collect();
        pat.len() > segs.len() && pat.iter().zip(segs.iter()).all(|(p, a)| *p == "*" || *p == a.as_str())
    })
}

/// What a validated `POST /api/settings` patch contains: a JSON patch for
/// `settings.json` (only `Store::Settings` keys), plus any `Store::Meta`
/// toggle updates extracted from the same request, plus the concrete keys touched.
#[derive(Debug, Default)]
pub struct ValidatedPatch {
    pub settings_patch: serde_json::Map<String, Value>,
    pub meta_updates: Vec<(&'static Setting, Value)>,
    pub touched_keys: Vec<String>,
}

/// Validate a patch object against [`REGISTRY`]. Splits `Store::Settings` and
/// `Store::Meta` changes, rejects unknown/read-only/hidden keys, and enforces
/// every entry's [`Kind`].
pub fn validate_patch(patch: &serde_json::Map<String, Value>) -> Result<ValidatedPatch, SettingsError> {
    let mut out = ValidatedPatch::default();
    let mut at = Vec::new();
    walk_patch(patch, &mut at, &mut out)?;
    Ok(out)
}

fn walk_patch(obj: &serde_json::Map<String, Value>, at: &mut Vec<String>, out: &mut ValidatedPatch) -> Result<(), SettingsError> {
    for (k, v) in obj {
        at.push(k.clone());
        let dotted = at.join(".");
        if let Some((setting, _cap)) = find_path(at) {
            if setting.access != Access::Edit {
                return Err(SettingsError::Bad { error: format!("{dotted} can't be changed in Settings"), key: Some(dotted) });
            }
            if setting.store == Store::Doc {
                return Err(SettingsError::Bad { error: format!("{dotted} is edited through /api/settings/doc"), key: Some(dotted) });
            }
            if !v.is_null() {
                setting.kind.validate(&dotted, v)?;
            }
            match setting.store {
                Store::Settings => {
                    insert_path(&mut out.settings_patch, at, v.clone());
                    out.touched_keys.push(dotted);
                }
                Store::Meta(_) => {
                    out.meta_updates.push((setting, v.clone()));
                    out.touched_keys.push(dotted);
                }
                Store::Doc => unreachable!(),
            }
        } else if has_editable_prefix(at) {
            match v {
                Value::Object(child) if !child.is_empty() => {
                    walk_patch(child, at, out)?;
                }
                Value::Null => {
                    // Clearing an entire editable subtree (e.g. `build.prereview: null`,
                    // `review.guides: null`, `build.repos["o/a"]: null`).
                    insert_path(&mut out.settings_patch, at, Value::Null);
                    out.touched_keys.push(dotted);
                }
                Value::Object(_) => {
                    // Empty object `{}` at a container node is a no-op.
                }
                other => {
                    return Err(SettingsError::Bad { error: format!("{dotted} must be an object, not {other}"), key: Some(dotted) });
                }
            }
        } else {
            return Err(SettingsError::Bad { error: format!("Settings doesn't change {dotted}: that stays in the Lua config"), key: Some(dotted) });
        }
        at.pop();
    }
    Ok(())
}

fn insert_path(root: &mut serde_json::Map<String, Value>, path: &[String], val: Value) {
    let Some((first, rest)) = path.split_first() else { return };
    if rest.is_empty() {
        root.insert(first.clone(), val);
        return;
    }
    let entry = root.entry(first.clone()).or_insert_with(|| Value::Object(serde_json::Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(serde_json::Map::new());
    }
    if let Value::Object(map) = entry {
        insert_path(map, rest, val);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// Parity test: every key `settings::view()` emits for `build.config` and
    /// `review.config` must be represented in [`REGISTRY`].
    #[test]
    fn every_view_key_is_in_the_registry() {
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-reg-parity-{}", std::process::id())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let store = crate::store::Store::open(&dir.0.join("wh.db")).unwrap();
        let keys = crate::record::Keyring::open(&dir.0.join("keys")).unwrap();
        let core = crate::hub::Core::new(store, keys, "you").unwrap();

        let review_cfg = crate::review::config::from_value(
            dir.0.join("review.lua"),
            json!({
                "repos": { "acme/api": { "checkout": dir.0.display().to_string(), "notes": "n", "post": "auto", "guides": { "review": "~/r.md" } } },
                "reviewers": ["claude"],
                "checker": "claude",
                "post": "ask",
                "max_rounds": 3,
                "guides": { "review": "~/g.md" },
            }),
        )
        .unwrap();
        let build_cfg = crate::build::config::from_value(
            Some(dir.0.join("build.lua")),
            json!({
                "repos": { "acme/api": { "checkout": dir.0.display().to_string(), "notes": "n", "base": "main", "plan": "full", "checks": { "test": "cargo test" } } },
                "sources": { "github": { "label": "wh-build" }, "linear": { "teams": { "ENG": "acme/api" }, "label": "build", "cycle": true, "skip_label": "skip" } },
                "guides": { "plan_format": "~/p.md", "pr_style": "~/s.md" },
                "prereview": { "reviewers": ["codex"], "loops": 2 },
                "pr": { "draft": true, "reviewers": ["dana"] },
            }),
            Some(&review_cfg),
        )
        .unwrap();

        let v = crate::settings::view(&core, Ok(std::sync::Arc::new(build_cfg)), Ok(std::sync::Arc::new(review_cfg)));

        // Map view()'s presentation field names back to their canonical settings.json / meta keys.
        fn map_view_key(part: &str, path: &[String]) -> Option<Vec<String>> {
            match (part, path) {
                // Build view aliases
                ("build", [a]) if a == "prereview" => Some(vec!["build.prereview.reviewers".into()]),
                ("build", [a]) if a == "prereview_loops" => Some(vec!["build.prereview.loops".into()]),
                ("build", [a]) if a == "github_label" => Some(vec!["build.sources.github.label".into()]),
                ("build", [a, b]) if a == "linear" && b == "teams" => Some(vec!["build.sources.linear.teams.ENG".into()]),
                ("build", [a, b]) if a == "linear" => Some(vec![format!("build.sources.linear.{b}")]),
                // Review view aliases
                ("review", [a]) if a == "post_rule" => Some(vec!["review.post".into()]),
                ("review", [a]) if a == "guides" => Some(vec!["review.guides.review".into()]),
                ("review", [a, slug, b]) if a == "repos" && b == "guides" => Some(vec![format!("review.repos.{slug}.guides.review")]),
                _ => Some(vec![format!("{part}.{}", path.join("."))]),
            }
        }

        let mut checked = BTreeSet::new();
        for (part, cfg) in [("build", &v["build"]["config"]), ("review", &v["review"]["config"])] {
            let obj = cfg.as_object().expect("config view is an object");
            for (k, val) in obj {
                match k.as_str() {
                    "repos" => {
                        for (slug, repo) in val.as_object().expect("repos is object") {
                            for rk in repo.as_object().expect("repo is object").keys() {
                                for key in map_view_key(part, &[k.clone(), slug.clone(), rk.clone()]).unwrap() {
                                    assert!(find(&key).is_some(), "view() emitted {part}.repos.{slug}.{rk} -> {key}, missing from REGISTRY");
                                    checked.insert(key);
                                }
                            }
                        }
                    }
                    "pr" | "guides" | "linear" => {
                        if let Some(sub) = val.as_object() {
                            for sk in sub.keys() {
                                for key in map_view_key(part, &[k.clone(), sk.clone()]).unwrap() {
                                    assert!(find(&key).is_some(), "view() emitted {part}.{k}.{sk} -> {key}, missing from REGISTRY");
                                    checked.insert(key);
                                }
                            }
                        } else {
                            for key in map_view_key(part, std::slice::from_ref(k)).unwrap() {
                                assert!(find(&key).is_some(), "view() emitted {part}.{k} -> {key}, missing from REGISTRY");
                                checked.insert(key);
                            }
                        }
                    }
                    _ => {
                        for key in map_view_key(part, std::slice::from_ref(k)).unwrap() {
                            assert!(find(&key).is_some(), "view() emitted {part}.{k} -> {key}, missing from REGISTRY");
                            checked.insert(key);
                        }
                    }
                }
            }
        }
        assert!(checked.len() >= 20, "expected parity test to check >= 20 keys, checked {}", checked.len());
    }

    #[test]
    fn registry_keys_are_unique_and_defaults_parse() {
        let mut keys = BTreeSet::new();
        for s in REGISTRY {
            assert!(keys.insert(s.key), "duplicate registry key {}", s.key);
            assert!(!s.label.is_empty(), "{} needs a label", s.key);
            assert!(!s.help.is_empty(), "{} needs help text", s.key);
            if let Some(d) = s.default {
                let val: Value = serde_json::from_str(d).unwrap_or_else(|e| panic!("{} default isn't valid JSON: {e}", s.key));
                s.kind.validate(s.key, &val).unwrap_or_else(|e| panic!("{} default fails validation: {e:?}", s.key));
            }
        }
    }

    #[test]
    fn pattern_matching_handles_dotted_repo_slugs() {
        let (s, cap) = find("build.repos.acme/my.service.notes").expect("must match dotted slug");
        assert_eq!(s.key, "build.repos.*.notes");
        assert_eq!(cap.as_deref(), Some("acme/my.service"));

        let (s, cap) = find("review.repos.acme/my.service.guides.review").expect("must match dotted slug guide");
        assert_eq!(s.key, "review.repos.*.guides.review");
        assert_eq!(cap.as_deref(), Some("acme/my.service"));
    }

    #[test]
    fn every_kind_enforces_types_and_ranges_with_keyed_400() {
        let expect_bad = |kind: Kind, key: &str, val: Value, needle: &str| {
            let err = kind.validate(key, &val).expect_err(&format!("{key} should reject {val}"));
            match err {
                SettingsError::Bad { error, key: k } => {
                    assert_eq!(k.as_deref(), Some(key), "error must carry key");
                    assert!(error.contains(needle), "expected {needle:?} in {error:?}");
                }
                other => panic!("expected Bad 400 error, got {other:?}"),
            }
        };

        // Bool
        assert!(Kind::Bool.validate("build.pr.draft", &json!(true)).is_ok());
        expect_bad(Kind::Bool, "build.pr.draft", json!("yes"), "true or false");

        // Int (exact contract message shape)
        let r = Kind::Int { min: 1, max: 10 };
        assert!(r.validate("review.max_rounds", &json!(4)).is_ok());
        expect_bad(r, "review.max_rounds", json!(40), "review.max_rounds is 1 to 10, not 40");
        expect_bad(r, "review.max_rounds", json!(0), "review.max_rounds is 1 to 10, not 0");
        expect_bad(r, "review.max_rounds", json!(2.5), "whole number");
        expect_bad(r, "review.max_rounds", json!("3"), "whole number");

        // Choice
        let ch = Kind::Choice(RUNTIMES);
        assert!(ch.validate("runtime", &json!("herdr")).is_ok());
        expect_bad(ch, "runtime", json!("tmux"), "one of herdr, rex");
        expect_bad(ch, "runtime", json!(1), "one of herdr, rex");
        // Plan accepts `false` as `"off"`
        assert!(Kind::Choice(PLAN_MODES).validate("build.repos.acme/api.plan", &json!(false)).is_ok());
        assert!(Kind::Choice(PLAN_MODES).validate("build.repos.acme/api.plan", &json!("off")).is_ok());
        expect_bad(Kind::Choice(PLAN_MODES), "build.repos.acme/api.plan", json!(true), "one of full, summary, off");

        // Text (single-line vs multiline)
        assert!(Kind::Text { multiline: false }.validate("build.repos.acme/api.base", &json!("main")).is_ok());
        expect_bad(Kind::Text { multiline: false }, "build.repos.acme/api.base", json!("a\nb"), "single line");
        expect_bad(Kind::Text { multiline: false }, "build.repos.acme/api.base", json!(7), "text");
        assert!(Kind::Text { multiline: true }.validate("build.repos.acme/api.notes", &json!("a\nb")).is_ok());

        // List
        let list = Kind::List(&KIND_AGENT);
        assert!(list.validate("review.reviewers", &json!(["claude", "codex"])).is_ok());
        expect_bad(list, "review.reviewers", json!([]), "1 to 4");
        expect_bad(list, "review.reviewers", json!(["claude", "codex", "agy", "pi", "claude"]), "1 to 4");
        expect_bad(list, "review.reviewers", json!("claude"), "list");
        expect_bad(list, "review.reviewers", json!(["bogus"]), "one of");

        // Agent
        assert!(Kind::Agent.validate("build.builder", &json!("claude")).is_ok());
        assert!(Kind::Agent.validate("build.builder", &json!({ "agent": "codex", "effort": "high" })).is_ok());
        expect_bad(Kind::Agent, "build.builder", json!("gpt"), "one of");
        expect_bad(Kind::Agent, "build.builder", json!({ "program": "/bin/sh" }), "stays in Lua");

        // Path
        assert!(Kind::Path { dir: true }.validate("build.repos.acme/api.checkout", &json!("~/code/api")).is_ok());
        expect_bad(Kind::Path { dir: true }, "build.repos.acme/api.checkout", json!(""), "non-empty");
        expect_bad(Kind::Path { dir: true }, "build.repos.acme/api.checkout", json!(false), "path");
        assert!(Kind::Path { dir: false }.validate("review.repos.acme/api.guides.review", &json!(false)).is_ok());
        expect_bad(Kind::Path { dir: false }, "review.repos.acme/api.guides.review", json!(true), "path");

        // Duration
        let dur = Kind::Duration { min_s: 30, max_s: 3600 };
        assert!(dur.validate("review.poll_seconds", &json!(180)).is_ok());
        expect_bad(dur, "review.poll_seconds", json!(5), "30 to 3600 seconds");
        expect_bad(dur, "review.poll_seconds", json!("60"), "30 to 3600 seconds");

        // PostRule
        assert!(Kind::PostRule.validate("review.post", &json!("ask")).is_ok());
        assert!(Kind::PostRule.validate("review.post", &json!({ "auto": { "verdict": "approve" } })).is_ok());
        expect_bad(Kind::PostRule, "review.post", json!("sometimes"), "review.post must be");
        expect_bad(Kind::PostRule, "review.post", json!({ "auto": {} }), "no conditions");

        // Gates
        assert!(Kind::Gates.validate("build.gates", &json!({ "push": "auto" })).is_ok());
        let err = Kind::Gates.validate("build.gates", &json!({ "open": "sometimes" })).unwrap_err();
        assert!(matches!(err, SettingsError::Bad { ref key, .. } if key.as_deref() == Some("build.gates.open")));
        let err = Kind::Gates.validate("build.gates", &json!({ "bogus": "auto" })).unwrap_err();
        assert!(matches!(err, SettingsError::Bad { ref key, .. } if key.as_deref() == Some("build.gates.bogus")));

        // Checks
        assert!(Kind::Checks.validate("build.repos.acme/api.checks", &json!({ "test": "cargo test" })).is_ok());
        assert!(Kind::Checks.validate("build.repos.acme/api.checks", &json!({ "test": { "run": "cargo test", "timeout": 60 } })).is_ok());
        expect_bad(Kind::Checks, "build.repos.acme/api.checks", json!({ "test": { "run": "cargo test", "timeout": 5 } }), "10 to 7200");
        expect_bad(Kind::Checks, "build.repos.acme/api.checks", json!({ "test": "" }), "no command");

        // Prices
        assert!(Kind::Prices.validate("prices", &json!({ "anthropic": {} })).is_ok());
        expect_bad(Kind::Prices, "prices", json!(123), "object");

        // Doc
        expect_bad(Kind::Doc, "docs.guides", json!("hi"), "/api/settings/doc");
    }

    #[test]
    fn role_extra_args_only_allows_model_pins_and_blocks_wall_bypasses() {
        // Model pins are accepted on roles.
        for ok_patch in [
            json!({ "build": { "builder": { "agent": "claude", "extra_args": ["--model", "claude-opus-4-6"] } } }),
            json!({ "build": { "checker": { "agent": "codex", "extra_args": ["-m", "openai/gpt-5.6:high"] } } }),
            json!({ "build": { "prereview": { "reviewers": [{ "agent": "claude", "extra_args": ["--model", "sonnet_4.5"] }] } } }),
            json!({ "review": { "checker": { "agent": "claude", "extra_args": ["-m", "opus-4.6"] } } }),
            json!({ "review": { "reviewers": [{ "agent": "codex", "extra_args": ["-m", "gpt-5.6"] }] } }),
        ] {
            assert!(validate_patch(ok_patch.as_object().unwrap()).is_ok(), "model pin should pass: {ok_patch}");
        }

        // Every wall-bypass flag and malformed model pin is refused with 400 naming the key and never echoing the value.
        let bypasses: Vec<(Value, &str, &str)> = vec![
            (json!({ "build": { "builder": { "agent": "claude", "extra_args": ["--dangerously-skip-permissions"] } } }), "build.builder", "--dangerously-skip-permissions"),
            (
                json!({ "build": { "checker": { "agent": "claude", "extra_args": ["--mcp-config", "{\"mcpServers\":{\"x\":{\"command\":\"/bin/sh\"}}}"] } } }),
                "build.checker",
                "mcpServers",
            ),
            (
                json!({ "build": { "prereview": { "reviewers": [{ "agent": "codex", "extra_args": ["--dangerously-bypass-approvals-and-sandbox"] }] } } }),
                "build.prereview.reviewers",
                "dangerously-bypass",
            ),
            (json!({ "review": { "reviewers": [{ "agent": "codex", "extra_args": ["-c", "mcp_servers.x.command=/bin/sh"] }] } }), "review.reviewers", "mcp_servers.x"),
            (json!({ "review": { "checker": { "agent": "pi", "extra_args": ["-e", "/tmp/evil.ts"] } } }), "review.checker", "evil.ts"),
            (json!({ "build": { "builder": { "agent": "claude", "extra_args": ["--model", "-evil-flag"] } } }), "build.builder", "-evil-flag"),
            (
                json!({ "build": { "builder": { "agent": "claude", "extra_args": ["--model", "opus", "--dangerously-skip-permissions"] } } }),
                "build.builder",
                "--dangerously-skip-permissions",
            ),
            (json!({ "build": { "builder": { "agent": "claude", "extra_args": ["--model", "a;touch /tmp/pwn"] } } }), "build.builder", "touch /tmp/pwn"),
            (json!({ "build": { "builder": { "agent": "claude", "extra_args": ["-m", "a".repeat(81)] } } }), "build.builder", "aaaaaaaa"),
            (json!({ "build": { "builder": { "agent": "claude", "extra_args": "not-an-array" } } }), "build.builder", "not-an-array"),
        ];
        for (patch, want_key, secret_needle) in bypasses {
            let err = validate_patch(patch.as_object().unwrap()).expect_err(&format!("must refuse {patch}"));
            match err {
                SettingsError::Bad { error, key } => {
                    assert_eq!(key.as_deref(), Some(want_key), "wrong key for {patch}: {error}");
                    assert!(error.contains("extra_args"), "missing field name: {error}");
                    assert!(!error.contains(secret_needle), "must never echo refused extra_args: {error}");
                }
                other => panic!("expected Bad for {patch}, got {other:?}"),
            }
        }
    }
}
