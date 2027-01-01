//! The settings registry: one static table describing every setting
//! Wheelhouse exposes, its store, type and bounds, label, help, and access.
//!
//! `POST /api/settings`, `GET /api/settings/schema`, and `wh settings` all
//! read from [`REGISTRY`]. No other code describes a setting.

use serde_json::{Value, json};
use std::collections::BTreeSet;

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
    /// `"Review"`, `"Build"`, `"Agents"`, `"Memory"`, `"Notifications"`, `"Costs"`, `"Guides"`, `"Lua"`, `"Setup"`, `"Hub"`, or `"Display"`.
    pub section: &'static str,
    pub access: Access,
    /// Takes effect only after the hub restarts.
    pub restart: bool,
    /// Environment variable that overrides (and locks) this setting, when set.
    pub env: Option<&'static str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Store {
    /// `~/.config/wheelhouse/settings.json` (laid over Lua configs).
    Settings,
    /// A key in the hub's SQLite `meta` table.
    Meta(&'static str),
    /// A Markdown guide or brief family under the config folder.
    Doc,
    /// A read-only or hidden environment variable.
    #[allow(dead_code)]
    Env(&'static str),
    /// A write-only secret kept in Keychain or an environment variable.
    #[allow(dead_code)]
    Secret(&'static str),
    /// A Lua config file (`review.lua` or `build.lua`).
    Lua(&'static str),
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
    /// Floating-point number bounded in thousandths (e.g. 0..=1000 for 0.0..=1.0).
    #[allow(dead_code)]
    Float {
        min_milli: i64,
        max_milli: i64,
    },
    Choice(&'static [&'static str]),
    Text {
        multiline: bool,
    },
    List(&'static Kind),
    Agent,
    /// Per-agent command configuration (`program`, `args`, `extra_args`).
    AgentCfg,
    Path {
        dir: bool,
    },
    Duration {
        min_s: u64,
        max_s: u64,
    },
    PostRule,
    EffortRule,
    Gates,
    Checks,
    Prices,
    Doc,
    Secret,
    LuaFile,
    SavedViews,
    /// `execution.accounts`: a list of `{name,
    /// apps, workers, max}`.
    Accounts,
    /// `execution.aging`: `{normal, background}`, each a duration
    /// (`10m`, `2h`, or seconds).
    Aging,
    /// `execution.admission`: `{submit_per_s, submit_burst,
    /// queued_max, queued_per_project}`, each a whole number, 0 for off.
    Admission,
}

static KIND_AGENT: Kind = Kind::Agent;
static KIND_TEXT_LINE: Kind = Kind::Text { multiline: false };
static KIND_DIR: Kind = Kind::Path { dir: true };

const REX_BACKENDS: &[&str] = &["cli", "auto", "api"];
const PUBLISHER_MODES: &[&str] = &["on", "hold"];
const UPDATE_MODES: &[&str] = &["merge", "rebase"];
const PLAN_MODES: &[&str] = &["full", "summary", "off"];
const POST_OVERRIDES: &[&str] = &["config", "ask", "auto"];
const ON_PUSH_MODES: &[&str] = &["by_size", "checker", "reviewers"];
const MEMORY_MODES: &[&str] = &["recall", "index", "digest", "off"];
const MEMORY_LLMS: &[&str] = &["auto", "api", "claude", "off"];

/// Every setting Wheelhouse knows about.
pub const REGISTRY: &[Setting] = &[
    // ---- Fleet v2's worker ----
    Setting {
        key: "execution.register_deadline",
        store: Store::Settings,
        kind: Kind::Duration { min_s: 10, max_s: 600 },
        default: Some("60"),
        label: "Wrapper register deadline",
        help: "How long a run's new pane has for its wrapper to start and register with this Mac's worker, in seconds. Past it, the worker closes the pane and that try of the run ends not started.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    // ---- Fleet v2's control plane: the stall sweep ----
    Setting {
        key: "execution.starting_stall",
        store: Store::Settings,
        kind: Kind::Duration { min_s: 60, max_s: 3600 },
        default: Some("600"),
        label: "Stalled start after",
        help: "How long a run's try may stay starting with no progress, in seconds. Past it, Wheelhouse checks it once more, and if that can't settle it, quarantines it for you to retry, resolve or mark lost. It's read as at least the wrapper register deadline plus 60 s, so a wrapper still inside its deadline is never quarantined.",
        section: "Agents",
        access: Access::Edit,
        restart: true,
        env: None,
    },
    Setting {
        key: "execution.unknown_stall",
        store: Store::Settings,
        kind: Kind::Duration { min_s: 60, max_s: 86400 },
        default: Some("1800"),
        label: "Uncertain run quarantined after",
        help: "How long a run's try may stay uncertain (it may be running, and nothing says so), in seconds. Past it, Wheelhouse checks it once more, and if that can't settle it, quarantines it for you to retry, resolve or mark lost.",
        section: "Agents",
        access: Access::Edit,
        restart: true,
        env: None,
    },
    Setting {
        key: "execution.rex",
        store: Store::Settings,
        kind: Kind::Choice(REX_BACKENDS),
        default: Some("\"auto\""),
        label: "Worker drives Rex by",
        help: "How this Mac drives its own Rex: the worker's creates and reads, and the hub's follower of the local Rex. auto (the default) uses Rex's own API when Rex answers on it, and the rex command otherwise or when WH_REX is set. api uses the API, with no fallback. cli runs the rex command for each.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    // ---- Fleet v2's placement: this Mac's worker ----
    Setting {
        key: "execution.slots",
        store: Store::Settings,
        kind: Kind::Int { min: 0, max: 10_000 },
        default: Some("0"),
        label: "Runs at once on this Mac",
        help: "How many runs this Mac's worker takes at once. 0, the default, is no limit. Set it to have Wheelhouse queue work fairly across projects.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    // ---- Fleet v2's placement: the control plane ----
    Setting {
        key: "execution.accounts",
        store: Store::Settings,
        kind: Kind::Accounts,
        default: Some("[]"),
        label: "Agent accounts",
        help: "Accounts whose agents are limited, such as a Claude subscription: each a name, the apps it covers, the workers (labels, or *) and how many agents at once. A run that would go over waits.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "execution.auto_pools",
        store: Store::Settings,
        kind: Kind::List(&KIND_TEXT_LINE),
        default: Some("[]"),
        label: "Provider pools opted into Auto placement",
        help: "Provider pools (<provider>:<pool>) that --auto placement may use. Empty by default so macOS/Xcode runs never spill onto Linux sandboxes unless explicitly opted in.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "execution.interactive_reserve",
        store: Store::Settings,
        kind: Kind::Int { min: 0, max: 64 },
        default: Some("1"),
        label: "Slots kept for interactive work",
        help: "How many of each worker's slots other work leaves free for interactive runs. A worker with no slot limit keeps none.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "execution.max_preparing",
        store: Store::Settings,
        kind: Kind::Int { min: 1, max: 256 },
        default: Some("4"),
        label: "Runs preparing at once per worker",
        help: "How many runs a worker with a slot limit prepares at once, so a burst never takes every worker's preparation.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "execution.max_offers_per_pass",
        store: Store::Settings,
        kind: Kind::Int { min: 1, max: 10_000 },
        default: Some("64"),
        label: "Runs placed per pass",
        help: "The most runs one pass of the dispatcher offers to workers.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "execution.aging",
        store: Store::Settings,
        kind: Kind::Aging,
        default: Some("{\"normal\": \"10m\", \"background\": \"30m\"}"),
        label: "Waiting runs move up after",
        help: "How long a normal run waits before it counts as interactive, and a background run before it counts as normal (and interactive after both). Durations such as 10m or 2h.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "execution.project_max_active",
        store: Store::Settings,
        kind: Kind::Int { min: 1, max: 100_000 },
        default: None,
        label: "Live runs per project",
        help: "The most runs one project has live at once. Unset, the default, is no limit.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "execution.docket_cost_warn_usd",
        store: Store::Settings,
        kind: Kind::Float { min_milli: 1, max_milli: 100_000_000 },
        default: None,
        label: "Docket cost warning (USD)",
        help: "Soft spend warning threshold per docket in USD. Records a warning note once reached; unset disables.",
        section: "Costs",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "execution.docket_cost_cap_usd",
        store: Store::Settings,
        kind: Kind::Float { min_milli: 1, max_milli: 100_000_000 },
        default: None,
        label: "Docket cost cap (USD)",
        help: "Hard spend cap per docket in USD. Holds the docket and refuses new runs once reached unless overridden per docket; unset disables.",
        section: "Costs",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "execution.docket_max_sandboxes",
        store: Store::Settings,
        kind: Kind::Int { min: 1, max: 10_000 },
        default: None,
        label: "Max sandbox runs per docket",
        help: "Maximum sandbox runs permitted on one docket before refusing further sandbox placement; unset disables.",
        section: "Costs",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "execution.min_disk",
        store: Store::Settings,
        kind: Kind::Int { min: 0, max: 1_048_576 },
        default: Some("2048"),
        label: "Free disk a worker needs, in MB",
        help: "A worker that reports less free disk than this, in MB, takes no new run. One that reports none passes.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "execution.withdraw_after",
        store: Store::Settings,
        kind: Kind::Duration { min_s: 30, max_s: 3600 },
        default: Some("120"),
        label: "Take back an offer after",
        help: "How long past the 30 s a worker may go quiet before Wheelhouse takes back a run it offered and never started there, in seconds.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "execution.offer_unacked_after",
        store: Store::Settings,
        kind: Kind::Duration { min_s: 1, max_s: 300 },
        default: Some("10"),
        label: "Take back an unanswered offer after",
        help: "How long a pending Offer waits on a worker that has not exchanged since it was queued before Wheelhouse takes it back, in seconds.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "execution.sandbox_start_after",
        store: Store::Settings,
        kind: Kind::Duration { min_s: 60, max_s: 3600 },
        default: Some("600"),
        label: "Sandbox start allowance",
        help: "How long a run in a new sandbox is judged by its provider's link, from when the provider reserves the sandbox until the sandbox registers itself, in seconds.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "execution.declined_for",
        store: Store::Settings,
        kind: Kind::Duration { min_s: 60, max_s: 86_400 },
        default: Some("600"),
        label: "Skip a worker that turned a run down for",
        help: "How long a run isn't offered again to a worker that turned it down or couldn't prepare it, in seconds.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "execution.admission",
        store: Store::Settings,
        kind: Kind::Admission,
        default: Some("{\"submit_per_s\": 20, \"submit_burst\": 100, \"queued_max\": 1000, \"queued_per_project\": 200}"),
        label: "New run limits",
        help: "How many new runs each submitter may send per second and in a burst, and how many may wait, in all and per project. 0 turns a limit off. Past one, a new run is told to try again shortly.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "execution.events_keep",
        store: Store::Settings,
        kind: Kind::Duration { min_s: 3600, max_s: 31_536_000 },
        default: Some("604800"),
        label: "Keep worker events whole for",
        help: "How long a worker's events keep their bytes once their run's attempt ended, in seconds. After it, only what proves them is kept.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "execution.events_drop",
        store: Store::Settings,
        kind: Kind::Duration { min_s: 3600, max_s: 31_536_000 },
        default: Some("2592000"),
        label: "Drop worker events after",
        help: "How long a worker's events are kept at all once their run's attempt ended, in seconds. Never less than the time they keep their bytes.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "execution.changes_keep",
        store: Store::Settings,
        kind: Kind::Duration { min_s: 3600, max_s: 31_536_000 },
        default: Some("604800"),
        label: "Keep the change feed for",
        help: "How long the apps' change feed keeps each change, in seconds; the newest 100,000 always stay. An app away longer reads everything again.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    // ---- Fleet v2: control plane URL for enrolled workers ----
    Setting {
        key: "execution.control",
        store: Store::Settings,
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Studio control plane",
        help: "The Studio control plane URL (https://studio.<tailnet>.ts.net:7500) this Mac's worker is enrolled with. On a Mac running a full hub, setting it disables local Review and Build intake so fleet work stays on the Studio. When this Mac runs the thin worker daemon (wh worker serve) or has no local hub socket running, wh uses it as the default control-plane URL (overridden by WH_CONTROL or --local / WH_LOCAL). wh worker enroll sets it, and wh worker leave clears it.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    // ---- Fleet v2's publisher and lineages (M4) ----
    Setting {
        key: "execution.publisher",
        store: Store::Settings,
        kind: Kind::Choice(PUBLISHER_MODES),
        default: Some("\"on\""),
        label: "Outward publisher",
        help: "Whether the control plane's publisher sends authorized GitHub effects (on) or holds them while lookups keep running (hold).",
        section: "Agents",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "execution.blob_grace",
        store: Store::Settings,
        kind: Kind::Duration { min_s: 60, max_s: 86_400 },
        default: Some("600"),
        label: "Upload grace after attempt end",
        help: "How long a worker may still upload an ended attempt's outputs and checkpoint blobs, in seconds.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "execution.lineage_auto_move",
        store: Store::Settings,
        kind: Kind::Duration { min_s: 300, max_s: 86_400 },
        default: Some("1800"),
        label: "Move a Build lineage automatically after",
        help: "How long a lineage's home worker must be unreachable while a run waits before the dispatcher moves it automatically (when every exclusion is ignored), in seconds.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "prices",
        store: Store::Settings,
        kind: Kind::Prices,
        default: None,
        label: "Model prices",
        help: "Custom token prices in dollars per million tokens for Recap.",
        section: "Costs",
        access: Access::Edit,
        restart: false,
        env: None,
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
        env: None,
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
        env: None,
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
        env: None,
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
        env: None,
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
        env: None,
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
        env: None,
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
        env: None,
    },
    Setting {
        key: "build.max_decisions",
        store: Store::Settings,
        kind: Kind::Int { min: 1, max: 20 },
        default: Some("3"),
        label: "Open plan decisions",
        help: "Maximum open decisions a Build plan may ask you at once.",
        section: "Build",
        access: Access::Edit,
        restart: false,
        env: None,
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
        env: None,
    },
    Setting {
        key: "build.poll_seconds",
        store: Store::Settings,
        kind: Kind::Duration { min_s: 30, max_s: 3600 },
        default: Some("180"),
        label: "Build poll interval",
        help: "How often Build polls GitHub and Linear for labeled or cycle issues, in seconds.",
        section: "Build",
        access: Access::Edit,
        restart: false,
        env: Some("WH_BUILD_POLL_SECONDS"),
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
        env: None,
    },
    Setting {
        key: "build.branch_prefix",
        store: Store::Settings,
        kind: Kind::Text { multiline: false },
        default: Some("\"wh/\""),
        label: "Branch prefix",
        help: "Prefix added to branches Build creates.",
        section: "Build",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "build.wall.mcp",
        store: Store::Settings,
        kind: Kind::Bool,
        default: Some("false"),
        label: "Allow MCP servers in Build",
        help: "Lets configured MCP servers run inside Build builder and checker panes.",
        section: "Build",
        access: Access::ReadOnly,
        restart: false,
        env: None,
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
        env: None,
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
        env: None,
    },
    Setting {
        key: "build.effort.build",
        store: Store::Settings,
        kind: Kind::EffortRule,
        default: None,
        label: "Builder effort",
        help: "Effort level or PR-size rule used by the builder.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "build.effort.check",
        store: Store::Settings,
        kind: Kind::EffortRule,
        default: None,
        label: "Build checker effort",
        help: "Effort level or PR-size rule used by the Build checker.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "build.agents.*",
        store: Store::Settings,
        kind: Kind::AgentCfg,
        default: None,
        label: "Build agent command",
        help: "Custom program, args, or extra args for a Build agent.",
        section: "Agents",
        access: Access::ReadOnly,
        restart: false,
        env: None,
    },
    Setting {
        key: "build.path",
        store: Store::Settings,
        kind: Kind::List(&KIND_DIR),
        default: None,
        label: "Build PATH folders",
        help: "Folders placed first on Build agents' PATH (defaults to Review's PATH).",
        section: "Build",
        access: Access::ReadOnly,
        restart: false,
        env: None,
    },
    Setting {
        key: "build.caches",
        store: Store::Settings,
        kind: Kind::List(&KIND_DIR),
        default: None,
        label: "Build cache folders",
        help: "Writable cache folders for Build agents (defaults to Review's caches).",
        section: "Build",
        access: Access::ReadOnly,
        restart: false,
        env: None,
    },
    Setting {
        key: "build.guides.plan",
        store: Store::Settings,
        kind: Kind::Path { dir: false },
        default: None,
        label: "Build plan guide",
        help: "Path or inline text appended to the Build plan brief.",
        section: "Guides",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "build.guides.build",
        store: Store::Settings,
        kind: Kind::Path { dir: false },
        default: None,
        label: "Build implementation guide",
        help: "Path or inline text appended to the Build implementation brief.",
        section: "Guides",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "build.guides.check",
        store: Store::Settings,
        kind: Kind::Path { dir: false },
        default: None,
        label: "Build check guide",
        help: "Path or inline text appended to the Build checker brief.",
        section: "Guides",
        access: Access::Edit,
        restart: false,
        env: None,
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
        env: None,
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
        env: None,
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
        env: None,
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
        env: None,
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
        env: None,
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
        env: None,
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
        env: None,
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
        env: None,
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
        env: None,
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
        env: None,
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
        env: None,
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
        env: None,
    },
    Setting {
        key: "build.repos.*.placement",
        store: Store::Settings,
        kind: Kind::Text { multiline: false },
        default: Some("\"auto\""),
        label: "Build placement",
        help: "Where Build places this repo's roles: auto, pool:<name>, or pin:<label>.",
        section: "Build",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "build.repos.*.auto_pools",
        store: Store::Settings,
        kind: Kind::List(&KIND_TEXT_LINE),
        default: None,
        label: "Build Auto provider pools",
        help: "Per-repo override of provider pools (<provider>:<pool>) opted into --auto placement for Build roles (unset inherits execution.auto_pools).",
        section: "Build",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "build.repos.*.prereview_placement",
        store: Store::Settings,
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Build pre-review placement",
        help: "Override placement for Build pre-reviewers in this repo: auto, pool:<name>, or pin:<label> (defaults to build.repos.<repo>.placement).",
        section: "Build",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "build.repos.*.builder_placement",
        store: Store::Settings,
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Build builder placement",
        help: "Override placement for Build builders in this repo: auto, pool:<name>, or pin:<label> (defaults to build.repos.<repo>.placement).",
        section: "Build",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "build.repos.*.checker_placement",
        store: Store::Settings,
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Build checker placement",
        help: "Override placement for Build checkers in this repo: auto, pool:<name>, or pin:<label> (defaults to build.repos.<repo>.placement).",
        section: "Build",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "build.repos.*.requires",
        store: Store::Settings,
        kind: Kind::List(&KIND_TEXT_LINE),
        default: Some("[]"),
        label: "Build worker requirements",
        help: "Tools, labels or platform tags workers need for this repo's Build roles, such as xcode or os:macos.",
        section: "Build",
        access: Access::Edit,
        restart: false,
        env: None,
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
        env: None,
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
        env: None,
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
        env: None,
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
        env: None,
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
        env: None,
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
        env: None,
    },
    Setting {
        key: "review.poll_seconds",
        store: Store::Settings,
        kind: Kind::Duration { min_s: 30, max_s: 3600 },
        default: Some("180"),
        label: "Review poll interval",
        help: "How often Review checks GitHub for pull requests requesting you, in seconds.",
        section: "Review",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "review.settle_seconds",
        store: Store::Settings,
        kind: Kind::Duration { min_s: 0, max_s: 3600 },
        default: Some("120"),
        label: "Mid-round push settle time",
        help: "How long a mid-round push waits for the branch head to hold still, in seconds.",
        section: "Review",
        access: Access::Edit,
        restart: false,
        env: Some("WH_REVIEW_SETTLE"),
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
        env: None,
    },
    Setting {
        key: "review.on_push",
        store: Store::Settings,
        kind: Kind::Choice(ON_PUSH_MODES),
        default: Some("\"by_size\""),
        label: "Mid-round push policy",
        help: "Who follows a push mid-round: by size (<40 lines to checker), checker, or reviewers.",
        section: "Review",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "review.effort.review",
        store: Store::Settings,
        kind: Kind::EffortRule,
        default: None,
        label: "Reviewer effort",
        help: "Effort level or PR-size rule used by blind reviewers.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "review.effort.check",
        store: Store::Settings,
        kind: Kind::EffortRule,
        default: None,
        label: "Review checker effort",
        help: "Effort level or PR-size rule used by the Review checker.",
        section: "Agents",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "review.agents.*",
        store: Store::Settings,
        kind: Kind::AgentCfg,
        default: None,
        label: "Review agent command",
        help: "Custom program, args, or extra args for a Review agent.",
        section: "Agents",
        access: Access::ReadOnly,
        restart: false,
        env: None,
    },
    Setting {
        key: "review.path",
        store: Store::Settings,
        kind: Kind::List(&KIND_DIR),
        default: Some("[]"),
        label: "Agent PATH folders",
        help: "Folders placed first on Review (and default Build) agents' PATH.",
        section: "Review",
        access: Access::ReadOnly,
        restart: false,
        env: None,
    },
    Setting {
        key: "review.caches",
        store: Store::Settings,
        kind: Kind::List(&KIND_DIR),
        default: None,
        label: "Agent cache folders",
        help: "Replaces the 12 built-in writable package cache folders for Review agents.",
        section: "Review",
        access: Access::ReadOnly,
        restart: false,
        env: None,
    },
    Setting {
        key: "review.extra_caches",
        store: Store::Settings,
        kind: Kind::List(&KIND_DIR),
        default: Some("[]"),
        label: "Extra cache folders",
        help: "Additional writable cache folders appended to the built-in package caches.",
        section: "Review",
        access: Access::ReadOnly,
        restart: false,
        env: None,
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
        env: None,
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
        env: None,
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
        env: None,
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
        env: None,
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
        env: None,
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
        env: None,
    },
    Setting {
        key: "review.repos.*.reviewers",
        store: Store::Settings,
        kind: Kind::List(&KIND_AGENT),
        default: None,
        label: "Repo reviewers",
        help: "Per-repo blind reviewers that override the global reviewers list.",
        section: "Review",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "review.repos.*.checker",
        store: Store::Settings,
        kind: Kind::Agent,
        default: None,
        label: "Repo checker",
        help: "Per-repo review checker that overrides the global review checker.",
        section: "Review",
        access: Access::Edit,
        restart: false,
        env: None,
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
        env: None,
    },
    Setting {
        key: "review.repos.*.on_push",
        store: Store::Settings,
        kind: Kind::Choice(ON_PUSH_MODES),
        default: None,
        label: "Repo mid-round push policy",
        help: "Per-repo policy for who follows a mid-round push.",
        section: "Review",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "review.repos.*.effort.review",
        store: Store::Settings,
        kind: Kind::EffortRule,
        default: None,
        label: "Repo reviewer effort",
        help: "Per-repo effort level or PR-size rule for blind reviewers.",
        section: "Review",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "review.repos.*.effort.check",
        store: Store::Settings,
        kind: Kind::EffortRule,
        default: None,
        label: "Repo checker effort",
        help: "Per-repo effort level or PR-size rule for the Review checker.",
        section: "Review",
        access: Access::Edit,
        restart: false,
        env: None,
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
        env: None,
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
        env: None,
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
        env: None,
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
        env: None,
    },
    Setting {
        key: "review.repos.*.placement",
        store: Store::Settings,
        kind: Kind::Text { multiline: false },
        default: Some("\"auto\""),
        label: "Review placement",
        help: "Where Review places this repo's roles: auto, pool:<name>, or pin:<label>.",
        section: "Review",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "review.repos.*.auto_pools",
        store: Store::Settings,
        kind: Kind::List(&KIND_TEXT_LINE),
        default: None,
        label: "Review Auto provider pools",
        help: "Per-repo override of provider pools (<provider>:<pool>) opted into --auto placement for Review roles (unset inherits execution.auto_pools).",
        section: "Review",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "review.repos.*.reviewer_placement",
        store: Store::Settings,
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Review blind reviewer placement",
        help: "Override placement for Review blind reviewers in this repo: auto, pool:<name>, or pin:<label> (defaults to review.repos.<repo>.placement).",
        section: "Review",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "review.repos.*.checker_placement",
        store: Store::Settings,
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Review checker placement",
        help: "Override placement for Review checkers in this repo: auto, pool:<name>, or pin:<label> (defaults to review.repos.<repo>.placement).",
        section: "Review",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "review.repos.*.requires",
        store: Store::Settings,
        kind: Kind::List(&KIND_TEXT_LINE),
        default: Some("[]"),
        label: "Review worker requirements",
        help: "Tools, labels or platform tags workers need for this repo's Review roles, such as xcode or os:macos.",
        section: "Review",
        access: Access::Edit,
        restart: false,
        env: None,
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
        env: None,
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
        env: None,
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
        env: None,
    },
    // ---- Lua files ----
    Setting {
        key: "lua.review",
        store: Store::Lua("review.lua"),
        kind: Kind::LuaFile,
        default: None,
        label: "review.lua",
        help: "Custom Lua config for Review functions and outward settings (read-only over the API).",
        section: "Lua",
        access: Access::ReadOnly,
        restart: false,
        env: None,
    },
    Setting {
        key: "lua.build",
        store: Store::Lua("build.lua"),
        kind: Kind::LuaFile,
        default: None,
        label: "build.lua",
        help: "Custom Lua config for Build functions and outward settings (read-only over the API).",
        section: "Lua",
        access: Access::ReadOnly,
        restart: false,
        env: None,
    },
    // ---- Memory (decision 5) ----
    Setting {
        key: "memory.mode",
        store: Store::Settings,
        kind: Kind::Choice(MEMORY_MODES),
        default: Some("\"recall\""),
        label: "Memory hand-out mode",
        help: "How memories reach new sessions: recall (pointer), index, digest, or off.",
        section: "Memory",
        access: Access::Edit,
        restart: false,
        env: Some("WH_MEMORY_MODE"),
    },
    Setting {
        key: "memory.auto",
        store: Store::Settings,
        kind: Kind::Bool,
        default: Some("true"),
        label: "Auto-hand memories on prompts",
        help: "Hands matching memories automatically when you submit a prompt.",
        section: "Memory",
        access: Access::Edit,
        restart: false,
        env: Some("WH_MEMORY_AUTO"),
    },
    Setting {
        key: "memory.auto_budget",
        store: Store::Settings,
        kind: Kind::Int { min: 500, max: 9500 },
        default: Some("2000"),
        label: "Prompt memory budget",
        help: "Maximum characters handed to a single prompt automatically.",
        section: "Memory",
        access: Access::Edit,
        restart: false,
        env: Some("WH_MEMORY_AUTO_BUDGET"),
    },
    Setting {
        key: "memory.index_budget",
        store: Store::Settings,
        kind: Kind::Int { min: 500, max: 9500 },
        default: Some("6000"),
        label: "Session index budget",
        help: "Maximum characters handed at session start in index mode.",
        section: "Memory",
        access: Access::Edit,
        restart: false,
        env: Some("WH_MEMORY_INDEX_BUDGET"),
    },
    Setting {
        key: "memory.digest_budget",
        store: Store::Settings,
        kind: Kind::Int { min: 500, max: 9500 },
        default: Some("6000"),
        label: "Session digest budget",
        help: "Maximum characters handed at session start in digest mode.",
        section: "Memory",
        access: Access::Edit,
        restart: false,
        env: Some("WH_MEMORY_DIGEST_BUDGET"),
    },
    Setting {
        key: "memory.llm",
        store: Store::Settings,
        kind: Kind::Choice(MEMORY_LLMS),
        default: Some("\"auto\""),
        label: "Memory picker model",
        help: "Model used to pick memories and write alternate terms: auto, api, claude, or off.",
        section: "Memory",
        access: Access::Edit,
        restart: false,
        env: Some("WH_MEMORY_LLM"),
    },
    Setting {
        key: "memory.embed",
        store: Store::Settings,
        kind: Kind::Bool,
        default: Some("true"),
        label: "Local embeddings",
        help: "Use the local bge-small-en-v1.5 model to rank memories by meaning.",
        section: "Memory",
        access: Access::Edit,
        restart: false,
        env: Some("WH_MEMORY_EMBED"),
    },
    Setting {
        key: "memory.floor",
        store: Store::Settings,
        kind: Kind::Float { min_milli: 0, max_milli: 1000 },
        default: Some("0.635"),
        label: "Embedding similarity floor",
        help: "Minimum cosine similarity (0 to 1) before a memory matches a prompt.",
        section: "Memory",
        access: Access::Edit,
        restart: false,
        env: Some("WH_MEMORY_FLOOR"),
    },
    Setting {
        key: "memory.pick_ms",
        store: Store::Settings,
        kind: Kind::Int { min: 300, max: 3500 },
        default: Some("2500"),
        label: "Picker timeout (ms)",
        help: "Maximum time the memory picker model gets before falling back to the shortlist.",
        section: "Memory",
        access: Access::Edit,
        restart: false,
        env: Some("WH_MEMORY_PICK_MS"),
    },
    Setting {
        key: "memory.anthropic_key",
        store: Store::Secret("wheelhouse-anthropic"),
        kind: Kind::Secret,
        default: None,
        label: "Anthropic API key",
        help: "Kept in your login Keychain for memory picking; never shown again.",
        section: "Memory",
        access: Access::Edit,
        restart: false,
        env: Some("WH_ANTHROPIC_KEY"),
    },
    // ---- Notifications & Integrations (decision 5) ----
    Setting {
        key: "notify.enabled",
        store: Store::Settings,
        kind: Kind::Bool,
        default: Some("true"),
        label: "Notifications and phone push",
        help: "Mac notifications and phone web push.",
        section: "Notifications",
        access: Access::Edit,
        restart: false,
        env: Some("WH_NOTIFY"),
    },
    Setting {
        key: "power.keep_awake",
        store: Store::Settings,
        kind: Kind::Bool,
        default: Some("false"),
        label: "Keep this Mac awake",
        help: "While the hub runs, the Mac doesn't sleep when it's idle or locked, so agents keep working and your phone can reach the hub. The display still turns off. Closing the lid still sleeps a Mac with no external display.",
        section: "Setup",
        access: Access::Edit,
        restart: false,
        env: Some("WH_KEEP_AWAKE"),
    },
    Setting {
        key: "power.on_battery",
        store: Store::Settings,
        kind: Kind::Bool,
        default: Some("false"),
        label: "Also on battery",
        help: "Keep the Mac awake on battery too. Off, it sleeps as usual on battery and stays awake again once it's on power.",
        section: "Setup",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "linear.enabled",
        store: Store::Settings,
        kind: Kind::Bool,
        default: Some("true"),
        label: "Linear integration",
        help: "Follow linked Linear issues and pick up labeled or cycle issues for Build.",
        section: "Setup",
        access: Access::Edit,
        restart: false,
        env: Some("WH_LINEAR_OFF"),
    },
    Setting {
        key: "linear.api_key",
        store: Store::Secret("wheelhouse-linear"),
        kind: Kind::Secret,
        default: None,
        label: "Linear personal API key",
        help: "Kept in your login Keychain; never shown again.",
        section: "Setup",
        access: Access::Edit,
        restart: false,
        env: Some("WH_LINEAR_KEY"),
    },
    // ---- Display & Saved Views (D-454 Phase 5) ----
    Setting {
        key: "ui.desktop.density",
        store: Store::Settings,
        kind: Kind::Choice(crate::views::DENSITIES),
        default: Some("\"default\""),
        label: "Desktop density",
        help: "Row height and spacing for Web desktop and Mac.",
        section: "Display",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "ui.desktop.font_size",
        store: Store::Settings,
        kind: Kind::Choice(crate::views::FONT_SIZES),
        default: Some("\"default\""),
        label: "Desktop font size",
        help: "Base text scale for Web desktop and Mac.",
        section: "Display",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "ui.desktop.landing",
        store: Store::Settings,
        kind: Kind::Choice(crate::views::LANDINGS),
        default: Some("\"inbox\""),
        label: "Desktop landing view",
        help: "Default view on launch for Web desktop and Mac.",
        section: "Display",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "ui.desktop.list_layout",
        store: Store::Settings,
        kind: Kind::Choice(crate::views::LIST_LAYOUTS),
        default: Some("\"list\""),
        label: "Desktop list layout",
        help: "Default layout for docket lists (list or board).",
        section: "Display",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "ui.desktop.group_by",
        store: Store::Settings,
        kind: Kind::Choice(crate::views::GROUP_BYS),
        default: Some("\"attention\""),
        label: "Desktop grouping",
        help: "Default grouping for docket lists on Web desktop and Mac.",
        section: "Display",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "ui.desktop.order_by",
        store: Store::Settings,
        kind: Kind::Choice(crate::views::ORDER_BYS),
        default: Some("\"updated\""),
        label: "Desktop ordering",
        help: "Default ordering within docket groups on Web desktop and Mac.",
        section: "Display",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "ui.desktop.row_fields",
        store: Store::Settings,
        kind: Kind::List(&KIND_TEXT_LINE),
        default: Some("[\"id\",\"status\",\"session\",\"agent\",\"turns\",\"age\",\"note\"]"),
        label: "Desktop row fields",
        help: "Visible fields in desktop docket rows (id, status, session, agent, turns, age, repo, path, note).",
        section: "Display",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "ui.desktop.sidebar_order",
        store: Store::Settings,
        kind: Kind::List(&KIND_TEXT_LINE),
        default: Some("[\"inbox\",\"reviews\",\"builds\",\"active\",\"all\",\"done\",\"agents\",\"traffic\",\"effects\",\"team\",\"memory\",\"recap\"]"),
        label: "Sidebar order",
        help: "Order of primary navigation items in the desktop sidebar.",
        section: "Display",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "ui.desktop.sidebar_hidden",
        store: Store::Settings,
        kind: Kind::List(&KIND_TEXT_LINE),
        default: Some("[]"),
        label: "Hidden sidebar items",
        help: "Primary navigation item IDs hidden from the desktop sidebar.",
        section: "Display",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "ui.desktop.pinned_views",
        store: Store::Settings,
        kind: Kind::List(&KIND_TEXT_LINE),
        default: Some("[\"waiting-on-me\",\"building\",\"reviewing\",\"stalled\",\"by-repo\"]"),
        label: "Pinned views",
        help: "Saved view IDs pinned in the desktop sidebar.",
        section: "Display",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "ui.desktop.pinned_sessions",
        store: Store::Settings,
        kind: Kind::List(&KIND_TEXT_LINE),
        default: Some("[]"),
        label: "Pinned sessions",
        help: "Session names pinned to the top of Sessions in the sidebar.",
        section: "Display",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "ui.desktop.hidden_sessions",
        store: Store::Settings,
        kind: Kind::List(&KIND_TEXT_LINE),
        default: Some("[]"),
        label: "Hidden sessions",
        help: "Session names hidden from Sessions in the sidebar.",
        section: "Display",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "ui.desktop.docket_tabs",
        store: Store::Settings,
        kind: Kind::List(&KIND_TEXT_LINE),
        default: Some("[\"activity\",\"intent\",\"calls\",\"decisions\",\"verify\",\"artifacts\"]"),
        label: "Docket tab order",
        help: "Order of tabs on the Docket view.",
        section: "Display",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "ui.desktop.docket_hidden_tabs",
        store: Store::Settings,
        kind: Kind::List(&KIND_TEXT_LINE),
        default: Some("[]"),
        label: "Hidden docket tabs",
        help: "Docket tab IDs hidden from the Docket tab bar.",
        section: "Display",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "ui.desktop.inspector_open",
        store: Store::Settings,
        kind: Kind::Bool,
        default: Some("true"),
        label: "Docket inspector open",
        help: "Whether the desktop and Mac docket inspector panel is open.",
        section: "Display",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "ui.phone.density",
        store: Store::Settings,
        kind: Kind::Choice(crate::views::DENSITIES),
        default: Some("\"default\""),
        label: "Phone density",
        help: "Row spacing on phone while keeping interactive touch targets at least 44pt.",
        section: "Display",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "ui.phone.font_size",
        store: Store::Settings,
        kind: Kind::Choice(crate::views::FONT_SIZES),
        default: Some("\"default\""),
        label: "Phone font size",
        help: "Base text scale on phone.",
        section: "Display",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "ui.phone.landing",
        store: Store::Settings,
        kind: Kind::Choice(crate::views::LANDINGS),
        default: Some("\"inbox\""),
        label: "Phone landing view",
        help: "Default view on launch on phone.",
        section: "Display",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "ui.phone.group_by",
        store: Store::Settings,
        kind: Kind::Choice(crate::views::GROUP_BYS),
        default: Some("\"attention\""),
        label: "Phone grouping",
        help: "Default grouping for docket lists on phone.",
        section: "Display",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "ui.phone.order_by",
        store: Store::Settings,
        kind: Kind::Choice(crate::views::ORDER_BYS),
        default: Some("\"updated\""),
        label: "Phone ordering",
        help: "Default ordering within docket groups on phone.",
        section: "Display",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "ui.phone.row_fields",
        store: Store::Settings,
        kind: Kind::List(&KIND_TEXT_LINE),
        default: Some("[\"id\",\"status\",\"session\",\"agent\",\"age\",\"note\"]"),
        label: "Phone row fields",
        help: "Visible fields in phone docket rows.",
        section: "Display",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "ui.phone.tabs",
        store: Store::Settings,
        kind: Kind::List(&KIND_TEXT_LINE),
        default: Some("[\"inbox\",\"active\",\"reviews\",\"builds\"]"),
        label: "Phone primary tabs",
        help: "2 to 4 primary phone tabs (inbox, active, reviews, builds, agents, traffic, effects, memory, recap); More is always last.",
        section: "Display",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    Setting {
        key: "ui.views",
        store: Store::Settings,
        kind: Kind::SavedViews,
        default: Some("[]"),
        label: "Saved views",
        help: "Custom filtered docket views synced across desktop, Mac, and phone.",
        section: "Display",
        access: Access::Edit,
        restart: false,
        env: None,
    },
    // ---- The fleet: who this hub is (docs/fleet.md) ----
    Setting {
        key: "fleet.node",
        store: Store::Settings,
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Node id",
        help: "This Mac's name in the fleet, in every entry it signs (hub@studio, claude-code@studio): 2 to 12 lowercase letters and digits, as mbp or studio, never the hostname. On a new Mac, write it with Docket prefix in settings.json before the hub's first start (docs/fleet.md). It's for life: once the hub has run under it, it can't change. Unset, the hub writes @local.",
        section: "Hub",
        access: Access::Edit,
        restart: true,
        env: None,
    },
    Setting {
        key: "fleet.prefix",
        store: Store::Settings,
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Docket prefix",
        help: "The capital letter this Mac numbers its dockets under: D on the MacBook Pro (D-12), S on the Studio (S-3); never F (historically reserved for F-0). Unset means D; a new Mac's hub names it, with Node id, before its first start. Saved while the hub runs under another, it opens no docket until it starts again. It's for life: a hub won't start under another letter than its first (docs/fleet.md).",
        section: "Hub",
        access: Access::Edit,
        restart: true,
        env: None,
    },
    // ---- Hub access & owner authentication ----
    Setting {
        key: "hub.allowed_hosts",
        store: Store::Settings,
        kind: Kind::List(&KIND_TEXT_LINE),
        default: Some("[]"),
        label: "Allowed hostnames",
        help: "Extra hostnames or *.domain patterns (for example wh.example.com or *.internal.net) accepted by the HTTP and tailnet Host guard alongside loopback and *.ts.net.",
        section: "Hub",
        access: Access::Edit,
        restart: false,
        env: Some("WH_ALLOWED_HOSTS"),
    },
    Setting {
        key: "hub.require_owner_token",
        store: Store::Settings,
        kind: Kind::Bool,
        default: Some("false"),
        label: "Require owner token for API/CLI",
        help: "When enabled, non-browser API and CLI requests on the tailnet listener must present a valid Authorization: Bearer whown1_... token created by wh auth token create instead of relying on tailscale-user-login alone.",
        section: "Hub",
        access: Access::Edit,
        restart: false,
        env: Some("WH_REQUIRE_OWNER_TOKEN"),
    },
    // ---- Hub read-only environment settings (decision 5) ----
    Setting {
        key: "hub.http",
        store: Store::Env("WH_HTTP"),
        kind: Kind::Text { multiline: false },
        default: Some("\"127.0.0.1:7500\""),
        label: "Local HTTP address",
        help: "Loopback listen address for the web app and API.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_HTTP"),
    },
    Setting {
        key: "hub.slow_lock_ms",
        store: Store::Env("WH_SLOW_LOCK_MS"),
        kind: Kind::Text { multiline: false },
        default: Some("\"250\""),
        label: "Slow lock log threshold",
        help: "Holds of (and waits for) the hub's lock this many milliseconds or longer are logged with where they were taken. Lower it to measure a test hub.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_SLOW_LOCK_MS"),
    },
    Setting {
        key: "hub.tailnet",
        store: Store::Env("WH_TAILNET"),
        kind: Kind::Text { multiline: false },
        default: Some("\"127.0.0.1:7501\""),
        label: "Tailnet backend address",
        help: "Loopback listener behind tailscale serve (or \"off\").",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_TAILNET"),
    },
    Setting {
        key: "hub.socket",
        store: Store::Env("WH_SOCKET"),
        kind: Kind::Path { dir: false },
        default: Some("\"~/.local/state/wheelhouse/hub.sock\""),
        label: "Unix socket",
        help: "Local socket used by the wh CLI.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_SOCKET"),
    },
    Setting {
        key: "hub.state",
        store: Store::Env("WH_STATE"),
        kind: Kind::Path { dir: true },
        default: Some("\"~/.local/state/wheelhouse\""),
        label: "State folder",
        help: "Database, logs, transcripts, and local embedding models.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_STATE"),
    },
    Setting {
        key: "hub.config",
        store: Store::Env("WH_CONFIG"),
        kind: Kind::Path { dir: true },
        default: Some("\"~/.config/wheelhouse\""),
        label: "Config folder",
        help: "settings.json, Lua files, guides, briefs, and .history.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_CONFIG"),
    },
    Setting {
        key: "hub.settings",
        store: Store::Env("WH_SETTINGS"),
        kind: Kind::Path { dir: false },
        default: Some("\"~/.config/wheelhouse/settings.json\""),
        label: "Settings file",
        help: "Path to settings.json.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_SETTINGS"),
    },
    Setting {
        key: "hub.review_config",
        store: Store::Env("WH_REVIEW_CONFIG"),
        kind: Kind::Path { dir: false },
        default: Some("\"~/.config/wheelhouse/review.lua\""),
        label: "Review Lua file",
        help: "Path to review.lua.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_REVIEW_CONFIG"),
    },
    Setting {
        key: "hub.build_config",
        store: Store::Env("WH_BUILD_CONFIG"),
        kind: Kind::Path { dir: false },
        default: Some("\"~/.config/wheelhouse/build.lua\""),
        label: "Build Lua file",
        help: "Path to build.lua.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_BUILD_CONFIG"),
    },
    Setting {
        key: "hub.review_data",
        store: Store::Env("WH_REVIEW_DATA"),
        kind: Kind::Path { dir: true },
        default: None,
        label: "Review data folder",
        help: "Override folder for Review worktrees and round drafts.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_REVIEW_DATA"),
    },
    Setting {
        key: "hub.build_data",
        store: Store::Env("WH_BUILD_DATA"),
        kind: Kind::Path { dir: true },
        default: None,
        label: "Build data folder",
        help: "Override folder for Build worktrees and check logs.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_BUILD_DATA"),
    },
    Setting {
        key: "hub.push_sink",
        store: Store::Env("WH_PUSH_SINK"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Push sink (tests)",
        help: "For tests only: an absolute path where each push is written as a line of JSON, and no push service is ever contacted; pushes go on with notifications off. Read from the environment only. Leave unset.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_PUSH_SINK"),
    },
    Setting {
        key: "hub.fault",
        store: Store::Env("WH_FAULT"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Fault point (tests)",
        help: "For tests only: a build made with the faults feature aborts the hub at this named point, as a crash would. NAME@N aborts the N-th time it gets there. Any other build has no fault points and ignores it.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_FAULT"),
    },
    Setting {
        key: "hub.review_session",
        store: Store::Env("WH_REVIEW_SESSION"),
        kind: Kind::Text { multiline: false },
        default: Some("\"review\""),
        label: "Review session name",
        help: "Rex session name where Review opens panes.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_REVIEW_SESSION"),
    },
    Setting {
        key: "hub.build_session",
        store: Store::Env("WH_BUILD_SESSION"),
        kind: Kind::Text { multiline: false },
        default: Some("\"build\""),
        label: "Build session name",
        help: "Rex session name where Build opens panes.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_BUILD_SESSION"),
    },
    Setting {
        key: "hub.owner",
        store: Store::Env("WH_OWNER"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Tailnet owner login",
        help: "Overrides the Tailscale login allowed over the tailnet.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_OWNER"),
    },
    Setting {
        key: "hub.workspace_http",
        store: Store::Env("WH_WORKSPACE_HTTP"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Team workspace address",
        help: "Listen address when running a shared team workspace hub.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_WORKSPACE_HTTP"),
    },
    Setting {
        key: "hub.rex",
        store: Store::Env("WH_REX"),
        kind: Kind::Path { dir: false },
        default: Some("\"rex\""),
        label: "Rex binary",
        help: "Program path used for the Rex runtime.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_REX"),
    },
    Setting {
        key: "hub.rex_endpoint",
        store: Store::Env("WH_REX_ENDPOINT"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Rex API endpoint",
        help: "Explicit local Rex API endpoint (such as unix:///tmp/rex.sock) for scratch servers and benchmarks; when unset, Rex API mode dials this Mac's default local Rex socket rather than inheriting ambient REX_SERVER.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_REX_ENDPOINT"),
    },
    Setting {
        key: "hub.gh",
        store: Store::Env("WH_GH"),
        kind: Kind::Path { dir: false },
        default: Some("\"gh\""),
        label: "GitHub CLI binary",
        help: "Program path used for GitHub API calls.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_GH"),
    },
    Setting {
        key: "hub.hook_any_agent",
        store: Store::Env("WH_HOOK_ANY_AGENT"),
        kind: Kind::Bool,
        default: Some("false"),
        label: "Hooks from any agent",
        help: "Set in a pane, its hooks reach the hub even from an agent that isn't the pane's own (one its agent runs as a tool). For tests that play an agent from a script.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: false,
        env: Some("WH_HOOK_ANY_AGENT"),
    },
    Setting {
        key: "hub.claude",
        store: Store::Env("WH_CLAUDE"),
        kind: Kind::Path { dir: false },
        default: Some("\"claude\""),
        label: "Claude Code binary",
        help: "Program path used for local Claude Code calls.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_CLAUDE"),
    },
    Setting {
        key: "hub.luajit",
        store: Store::Env("WH_LUAJIT"),
        kind: Kind::Path { dir: false },
        default: Some("\"luajit\""),
        label: "LuaJIT binary",
        help: "Program path used to evaluate review.lua and build.lua.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_LUAJIT"),
    },
    Setting {
        key: "hub.tailscale",
        store: Store::Env("WH_TAILSCALE"),
        kind: Kind::Path { dir: false },
        default: Some("\"tailscale\""),
        label: "Tailscale binary",
        help: "Program path used for tailscale status and serve.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_TAILSCALE"),
    },
    Setting {
        key: "hub.web_dir",
        store: Store::Env("WH_WEB_DIR"),
        kind: Kind::Path { dir: true },
        default: None,
        label: "Web bundle folder",
        help: "Directory served for the web UI instead of the embedded bundle.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_WEB_DIR"),
    },
    Setting {
        key: "hub.control",
        store: Store::Env("WH_CONTROL"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Remote CLI control plane URL",
        help: "Control-plane URL targeted by the wh CLI (overrides execution.control unless --local or WH_LOCAL is set).",
        section: "Hub",
        access: Access::ReadOnly,
        restart: false,
        env: Some("WH_CONTROL"),
    },
    Setting {
        key: "hub.control_relay",
        store: Store::Env("WH_CONTROL_RELAY"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Control plane TCP relay",
        help: "Optional host:port of an in-cluster TCP TLS-passthrough relay to reach WH_CONTROL while verifying the control plane's own TLS certificate end to end.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: false,
        env: Some("WH_CONTROL_RELAY"),
    },
    Setting {
        key: "hub.sandbox_bootstrap",
        store: Store::Env("WH_SANDBOX_BOOTSTRAP"),
        kind: Kind::Path { dir: false },
        default: Some("\"/run/yard/files/bootstrap\""),
        label: "Sandbox worker bootstrap file",
        help: "Path to the JSON bootstrap file read by `wh worker serve --sandbox` inside a Kubernetes sandbox pod.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_SANDBOX_BOOTSTRAP"),
    },
    Setting {
        key: "hub.yard_config",
        store: Store::Env("WH_YARD_CONFIG"),
        kind: Kind::Path { dir: false },
        default: None,
        label: "Yard connector config file",
        help: "Path to the JSON configuration file read by `wh yard serve`.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_YARD_CONFIG"),
    },
    Setting {
        key: "hub.local",
        store: Store::Env("WH_LOCAL"),
        kind: Kind::Bool,
        default: Some("false"),
        label: "Force local CLI socket",
        help: "Forces the wh CLI to talk to the local Unix socket instead of a remote control plane (same as --local).",
        section: "Hub",
        access: Access::ReadOnly,
        restart: false,
        env: Some("WH_LOCAL"),
    },
    Setting {
        key: "hub.worker_config",
        store: Store::Env("WH_WORKER_CONFIG"),
        kind: Kind::Path { dir: false },
        default: Some("\"~/.config/wheelhouse/worker.json\""),
        label: "Worker config file",
        help: "Path to this Mac's local worker.json configuration file.",
        section: "Hub",
        access: Access::ReadOnly,
        restart: false,
        env: Some("WH_WORKER_CONFIG"),
    },
    Setting {
        key: "hub.git_host",
        store: Store::Env("WH_GIT_HOST"),
        kind: Kind::Text { multiline: false },
        default: Some("\"github.com\""),
        label: "Publisher Git host",
        help: "Git hostname used by the outward publisher for push remotes and GitHub Enterprise Server (default github.com).",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_GIT_HOST"),
    },
    Setting {
        key: "hub.publisher_git",
        store: Store::Env("WH_PUBLISHER_GIT"),
        kind: Kind::Path { dir: false },
        default: None,
        label: "Publisher git binary",
        help: "Explicit absolute path to the git executable used by the outward publisher (skips standard path probing).",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_PUBLISHER_GIT"),
    },
    Setting {
        key: "hub.publisher_gh",
        store: Store::Env("WH_PUBLISHER_GH"),
        kind: Kind::Path { dir: false },
        default: None,
        label: "Publisher gh binary",
        help: "Explicit absolute path to the GitHub CLI (gh) executable used by the outward publisher (skips standard path probing).",
        section: "Hub",
        access: Access::ReadOnly,
        restart: true,
        env: Some("WH_PUBLISHER_GH"),
    },
    // ---- Hidden test / internal environment knobs (omitted from schema & docs) ----
    Setting {
        key: "internal.agent_path",
        store: Store::Env("WH_AGENT_PATH"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Agent PATH",
        help: "Internal agent PATH.",
        section: "Hub",
        access: Access::Hidden,
        restart: true,
        env: Some("WH_AGENT_PATH"),
    },
    Setting {
        key: "internal.agy_cwd",
        store: Store::Env("WH_AGY_CWD"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Agy CWD",
        help: "Internal Antigravity cwd override.",
        section: "Hub",
        access: Access::Hidden,
        restart: true,
        env: Some("WH_AGY_CWD"),
    },
    Setting {
        key: "internal.anthropic_endpoint",
        store: Store::Env("WH_ANTHROPIC_ENDPOINT"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Anthropic endpoint",
        help: "Test endpoint override.",
        section: "Hub",
        access: Access::Hidden,
        restart: true,
        env: Some("WH_ANTHROPIC_ENDPOINT"),
    },
    Setting {
        key: "internal.branch",
        store: Store::Env("WH_BRANCH"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Branch",
        help: "Hook context.",
        section: "Hub",
        access: Access::Hidden,
        restart: false,
        env: Some("WH_BRANCH"),
    },
    Setting {
        key: "internal.check",
        store: Store::Env("WH_CHECK"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Check",
        help: "Internal check env.",
        section: "Hub",
        access: Access::Hidden,
        restart: false,
        env: Some("WH_CHECK"),
    },
    Setting {
        key: "internal.commit",
        store: Store::Env("WH_COMMIT"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Commit",
        help: "Internal commit env.",
        section: "Hub",
        access: Access::Hidden,
        restart: false,
        env: Some("WH_COMMIT"),
    },
    Setting {
        key: "internal.complete",
        store: Store::Env("WH_COMPLETE"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Complete",
        help: "Shell completion hook.",
        section: "Hub",
        access: Access::Hidden,
        restart: false,
        env: Some("WH_COMPLETE"),
    },
    Setting {
        key: "internal.flavor",
        store: Store::Env("WH_FLAVOR"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Flavor",
        help: "Build flavor marker.",
        section: "Hub",
        access: Access::Hidden,
        restart: true,
        env: Some("WH_FLAVOR"),
    },
    Setting {
        key: "internal.git_base",
        store: Store::Env("WH_GIT_BASE"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Git base",
        help: "Internal git base.",
        section: "Hub",
        access: Access::Hidden,
        restart: false,
        env: Some("WH_GIT_BASE"),
    },
    Setting {
        key: "internal.label",
        store: Store::Env("WH_LABEL"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Label",
        help: "Internal pane label.",
        section: "Hub",
        access: Access::Hidden,
        restart: false,
        env: Some("WH_LABEL"),
    },
    Setting {
        key: "internal.linear_endpoint",
        store: Store::Env("WH_LINEAR_ENDPOINT"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Linear endpoint",
        help: "Test endpoint override.",
        section: "Hub",
        access: Access::Hidden,
        restart: true,
        env: Some("WH_LINEAR_ENDPOINT"),
    },
    Setting {
        key: "internal.linear_fast",
        store: Store::Env("WH_LINEAR_FAST"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Linear fast poll",
        help: "Test fast poll interval.",
        section: "Hub",
        access: Access::Hidden,
        restart: true,
        env: Some("WH_LINEAR_FAST"),
    },
    Setting {
        key: "internal.loop_step_ms",
        store: Store::Env("WH_LOOP_STEP_MS"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Loop step",
        help: "Test step for the Build and Review loops, in ms (50 to 5000; 5 s when unset).",
        section: "Hub",
        access: Access::Hidden,
        restart: true,
        env: Some("WH_LOOP_STEP_MS"),
    },
    Setting {
        key: "internal.listener",
        store: Store::Env("WH_LISTENER"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Listener",
        help: "Test call listener override.",
        section: "Hub",
        access: Access::Hidden,
        restart: true,
        env: Some("WH_LISTENER"),
    },
    Setting {
        key: "internal.memory_model_url",
        store: Store::Env("WH_MEMORY_MODEL_URL"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Memory model URL",
        help: "Test override for embedding model download URL.",
        section: "Hub",
        access: Access::Hidden,
        restart: false,
        env: Some("WH_MEMORY_MODEL_URL"),
    },
    Setting {
        key: "internal.owner_token",
        store: Store::Env("WH_OWNER_TOKEN"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Owner bearer token",
        help: "Cryptographic whown1_ owner bearer token used by the wh CLI for remote control-plane requests.",
        section: "Hub",
        access: Access::Hidden,
        restart: false,
        env: Some("WH_OWNER_TOKEN"),
    },
    Setting {
        key: "internal.owner_token_file",
        store: Store::Env("WH_OWNER_TOKEN_FILE"),
        kind: Kind::Path { dir: false },
        default: None,
        label: "Owner token file",
        help: "Path to the 0600 file holding a whown1_ owner bearer token (default ~/.config/wheelhouse/owner.token).",
        section: "Hub",
        access: Access::Hidden,
        restart: false,
        env: Some("WH_OWNER_TOKEN_FILE"),
    },
    Setting {
        key: "internal.path",
        store: Store::Env("WH_PATH"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Internal PATH",
        help: "Internal PATH.",
        section: "Hub",
        access: Access::Hidden,
        restart: false,
        env: Some("WH_PATH"),
    },
    Setting {
        key: "internal.pi_deny",
        store: Store::Env("WH_PI_DENY"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Pi deny",
        help: "Internal Pi extension wall.",
        section: "Hub",
        access: Access::Hidden,
        restart: false,
        env: Some("WH_PI_DENY"),
    },
    Setting {
        key: "internal.review_cache",
        store: Store::Env("WH_REVIEW_CACHE"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Review cache",
        help: "Test review cache override.",
        section: "Hub",
        access: Access::Hidden,
        restart: true,
        env: Some("WH_REVIEW_CACHE"),
    },
    Setting {
        key: "internal.review_cooldown",
        store: Store::Env("WH_REVIEW_COOLDOWN"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Review cooldown",
        help: "Test review cooldown override.",
        section: "Hub",
        access: Access::Hidden,
        restart: true,
        env: Some("WH_REVIEW_COOLDOWN"),
    },
    Setting {
        key: "internal.run",
        store: Store::Env("WH_RUN"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Run",
        help: "A remote run's ID, in its agent's pane.",
        section: "Hub",
        access: Access::Hidden,
        restart: false,
        env: Some("WH_RUN"),
    },
    Setting {
        key: "internal.run_binding",
        store: Store::Env("WH_BINDING"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Run binding",
        help: "A remote run's binding, in its agent's pane.",
        section: "Hub",
        access: Access::Hidden,
        restart: false,
        env: Some("WH_BINDING"),
    },
    Setting {
        key: "internal.run_token_file",
        store: Store::Env("WH_RUN_TOKEN_FILE"),
        kind: Kind::Path { dir: false },
        default: None,
        label: "Run token file",
        help: "The file holding a remote run's token (0600), in its agent's pane: its `wh` reaches the run's control plane through its worker with it.",
        section: "Hub",
        access: Access::Hidden,
        restart: false,
        env: Some("WH_RUN_TOKEN_FILE"),
    },
    Setting {
        key: "internal.shot_web_dir",
        store: Store::Env("WH_SHOT_WEB_DIR"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Screenshot web bundle folder",
        help: "Serves the web UI from this folder, as WH_WEB_DIR does, without showing in Settings: for the screenshots' made-up world.",
        section: "Hub",
        access: Access::Hidden,
        restart: true,
        env: Some("WH_SHOT_WEB_DIR"),
    },
    Setting {
        key: "internal.socket_fake_claude",
        store: Store::Env("WH_SOCKET_FAKE_CLAUDE"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Fake claude socket",
        help: "Test fake claude override.",
        section: "Hub",
        access: Access::Hidden,
        restart: true,
        env: Some("WH_SOCKET_FAKE_CLAUDE"),
    },
    Setting {
        key: "internal.tab",
        store: Store::Env("WH_TAB"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Tab",
        help: "Internal tab env.",
        section: "Hub",
        access: Access::Hidden,
        restart: false,
        env: Some("WH_TAB"),
    },
    Setting {
        key: "internal.test_cloud_key",
        store: Store::Env("WH_TEST_CLOUD_KEY"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Test cloud key",
        help: "Test-only key override.",
        section: "Hub",
        access: Access::Hidden,
        restart: true,
        env: Some("WH_TEST_CLOUD_KEY"),
    },
    Setting {
        key: "internal.test_keychain_dir",
        store: Store::Env("WH_TEST_KEYCHAIN_DIR"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Test keychain dir",
        help: "Test-only secret dir (requires non-default WH_STATE).",
        section: "Hub",
        access: Access::Hidden,
        restart: true,
        env: Some("WH_TEST_KEYCHAIN_DIR"),
    },
    Setting {
        key: "internal.world",
        store: Store::Env("WH_WORLD"),
        kind: Kind::Text { multiline: false },
        default: None,
        label: "Test world",
        help: "Made-up world fixture marker.",
        section: "Hub",
        access: Access::Hidden,
        restart: true,
        env: Some("WH_WORLD"),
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

    /// Reason a read-only outward setting can't be written over the API, if any.
    pub fn readonly_reason(&self) -> Option<&'static str> {
        if self.access != Access::ReadOnly {
            return None;
        }
        match self.key {
            "build.wall.mcp" | "build.agents.*" | "build.path" | "build.caches" | "lua.build" => Some("Reaches outside the wall: edit build.lua yourself"),
            "review.agents.*" | "review.path" | "review.caches" | "review.extra_caches" | "lua.review" => Some("Reaches outside the wall: edit review.lua yourself"),
            _ => None,
        }
    }
}

impl Kind {
    pub fn type_json(&self) -> Value {
        match self {
            Kind::Bool => json!({ "kind": "bool" }),
            Kind::Int { min, max } => json!({ "kind": "int", "min": min, "max": max }),
            Kind::Float { min_milli, max_milli } => json!({ "kind": "float", "min": *min_milli as f64 / 1000.0, "max": *max_milli as f64 / 1000.0 }),
            Kind::Choice(opts) => json!({ "kind": "choice", "options": opts }),
            Kind::Text { multiline } => json!({ "kind": "text", "multiline": multiline }),
            Kind::List(inner) => json!({ "kind": "list", "item": inner.type_json() }),
            Kind::Agent => json!({ "kind": "agent", "options": crate::review::config::AGENTS }),
            Kind::AgentCfg => json!({ "kind": "agent_cfg", "options": crate::review::config::AGENTS }),
            Kind::Path { dir } => json!({ "kind": "path", "dir": dir }),
            Kind::Duration { min_s, max_s } => json!({ "kind": "duration", "min_s": min_s, "max_s": max_s }),
            Kind::PostRule => json!({ "kind": "post_rule" }),
            Kind::EffortRule => json!({ "kind": "effort_rule", "levels": crate::review::config::LEVELS }),
            Kind::Gates => json!({ "kind": "gates", "keys": GATES.iter().map(|(k, ..)| *k).collect::<Vec<_>>() }),
            Kind::Checks => json!({ "kind": "checks" }),
            Kind::Prices => json!({ "kind": "prices" }),
            Kind::Doc => json!({ "kind": "doc" }),
            Kind::Secret => json!({ "kind": "secret" }),
            Kind::LuaFile => json!({ "kind": "lua_file" }),
            Kind::SavedViews => json!({ "kind": "saved_views" }),
            Kind::Accounts => json!({ "kind": "accounts" }),
            Kind::Aging => json!({ "kind": "aging", "keys": AGING_KEYS }),
            Kind::Admission => json!({ "kind": "admission", "keys": ADMISSION_KEYS }),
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
            Kind::Float { min_milli, max_milli } => {
                let min = *min_milli as f64 / 1000.0;
                let max = *max_milli as f64 / 1000.0;
                let Some(n) = v.as_f64() else {
                    return Err(err(format!("{key} is a number ({min} to {max}), not {v}")));
                };
                if !n.is_finite() || n < min || n > max {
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
                if key == "build.branch_prefix" && !is_safe_branch_prefix(s) {
                    return Err(err(format!("{key} must be a valid git branch prefix (no leading '-', spaces, '..', or ref metacharacters)")));
                }
            }
            Kind::List(inner) => {
                let Some(arr) = v.as_array() else {
                    return Err(err(format!("{key} must be a list, not {v}")));
                };
                if is_review_reviewers_key(key) {
                    if arr.is_empty() || arr.len() > crate::review::config::MAX_REVIEWERS {
                        return Err(err(format!("{key} must list 1 to {} reviewers, not {}", crate::review::config::MAX_REVIEWERS, arr.len())));
                    }
                    let mut seen = std::collections::BTreeSet::new();
                    for item in arr {
                        let name = item.as_str().or_else(|| item.get("name").and_then(Value::as_str)).or_else(|| item.get("agent").and_then(Value::as_str));
                        if let Some(n) = name
                            && !seen.insert(n)
                        {
                            return Err(err(format!("{key} lists {n:?} twice; give each reviewer a distinct name")));
                        }
                    }
                }
                for item in arr {
                    inner.validate(key, item)?;
                }
                validate_ui_list(key, arr)?;
            }
            Kind::Agent => {
                validate_agent(key, v)?;
            }
            Kind::AgentCfg => {
                validate_agent_cfg(key, v)?;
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
                if v.as_object().is_some_and(|o| o.contains_key("$fn")) {
                    return Err(err(format!("{key} can't store a Lua function in settings.json; pick a rule or edit review.lua")));
                }
                crate::review::posting::parse(v, key).map_err(|e| err(format!("{e:#}")))?;
            }
            Kind::EffortRule => {
                if v.as_object().is_some_and(|o| o.contains_key("$fn")) {
                    return Err(err(format!("{key} can't store a Lua function in settings.json; pick a level or rule, or edit review.lua")));
                }
                crate::review::posting::parse_effort(v, key).map_err(|e| err(format!("{e:#}")))?;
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
            Kind::Secret => {
                return Err(err(format!("{key} is set through /api/setup/secret")));
            }
            Kind::LuaFile => {
                return Err(err(format!("{key}: Reaches outside the wall: edit review.lua or build.lua yourself")));
            }
            Kind::SavedViews => {
                crate::views::validate_saved_views(key, v)?;
            }
            Kind::Accounts => {
                let accounts: Vec<AccountSetting> = serde_json::from_value(v.clone()).map_err(|e| err(format!("{key} is a list of {{name, apps, workers, max}}: {e}")))?;
                let mut names = std::collections::BTreeSet::new();
                for a in &accounts {
                    if !name_ok(&a.name) {
                        return Err(err(format!("{key}: {:?} isn't an account name (a-z, 0-9 and -, up to 32)", a.name)));
                    }
                    if !names.insert(a.name.as_str()) {
                        return Err(err(format!("{key} names {} twice", a.name)));
                    }
                    if a.apps.is_empty() || a.workers.is_empty() {
                        return Err(err(format!("{key}: {} needs at least one app and one worker (a label, or *)", a.name)));
                    }
                }
            }
            Kind::Aging => {
                let Some(o) = v.as_object() else {
                    return Err(err(format!("{key} is {{normal, background}}, each a duration, not {v}")));
                };
                for (k, d) in o {
                    if !AGING_KEYS.contains(&k.as_str()) {
                        return Err(err(format!("{key}.{k} isn't a priority that ages (normal, background)")));
                    }
                    if duration_secs(d).is_none_or(|n| n == 0) {
                        return Err(err(format!("{key}.{k} is a duration such as 10m or 2h, not {d}")));
                    }
                }
            }
            Kind::Admission => {
                let Some(o) = v.as_object() else {
                    return Err(err(format!("{key} is {{{}}}, not {v}", ADMISSION_KEYS.join(", "))));
                };
                for (k, n) in o {
                    if !ADMISSION_KEYS.contains(&k.as_str()) {
                        return Err(err(format!("{key}.{k} isn't a limit ({})", ADMISSION_KEYS.join(", "))));
                    }
                    if n.as_u64().is_none() {
                        return Err(err(format!("{key}.{k} is a whole number, 0 for no limit, not {n}")));
                    }
                }
            }
        }
        Ok(())
    }
}

/// `execution.aging`'s keys.
pub const AGING_KEYS: &[&str] = &["normal", "background"];

/// `execution.admission`'s keys.
pub const ADMISSION_KEYS: &[&str] = &["submit_per_s", "submit_burst", "queued_max", "queued_per_project"];

/// An account name, as a pool name: `^[a-z0-9][a-z0-9-]{0,31}$`.
fn name_ok(n: &str) -> bool {
    let b = n.as_bytes();
    (1..=32).contains(&b.len()) && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit()) && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// A duration a setting writes as words (`90s`, `10m`, `2h`, `7d`) or as
/// whole seconds; none for anything else.
pub fn duration_secs(v: &Value) -> Option<u64> {
    if let Some(n) = v.as_u64() {
        return Some(n);
    }
    let s = v.as_str()?.trim();
    let (n, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit())?);
    let n: u64 = n.parse().ok()?;
    let per = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return None,
    };
    n.checked_mul(per)
}

/// An account whose concurrent agents are limited,
/// as `execution.accounts` lists it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountSetting {
    pub name: String,
    pub apps: std::collections::BTreeSet<crate::execution::spec::AgentApp>,
    /// Worker labels, or `*` for every worker.
    pub workers: std::collections::BTreeSet<String>,
    pub max: u32,
}

/// `execution.admission`: the run limits; 0 turns one off.
#[allow(dead_code)] // Admission reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdmissionSetting {
    pub submit_per_s: u64,
    pub submit_burst: u64,
    pub queued_max: u64,
    pub queued_per_project: u64,
}

/// The fleet's placement settings, as the control plane and this Mac's
/// worker read them: each its default when unset, or when what's set isn't one this
/// build takes (a key missing from an object takes its default too).
#[allow(dead_code)] // As `execution_settings_from`.
#[derive(Clone, Debug, PartialEq)]
pub struct ExecutionSettings {
    /// This worker's slots (`Limits.slots`): 0 is unlimited.
    pub slots: u32,
    pub accounts: Vec<AccountSetting>,
    /// Global provider pools (`<provider>:<pool>`) explicitly opted into `Placement::Auto`.
    pub auto_pools: BTreeSet<String>,
    /// Per-repo overrides for `review.repos.<repo>.auto_pools`.
    pub review_repo_auto_pools: std::collections::BTreeMap<String, BTreeSet<String>>,
    /// Per-repo overrides for `build.repos.<repo>.auto_pools`.
    pub build_repo_auto_pools: std::collections::BTreeMap<String, BTreeSet<String>>,
    pub interactive_reserve: u32,
    pub max_preparing: u32,
    pub max_offers_per_pass: u32,
    pub normal_ages_ms: u64,
    pub background_ages_ms: u64,
    pub project_max_active: Option<u32>,
    pub min_disk_mb: u64,
    pub withdraw_after_ms: u64,
    pub offer_unacked_after_ms: u64,
    /// `execution.sandbox_start_after`, in milliseconds.
    pub sandbox_start_after_ms: u64,
    pub declined_for_ms: u64,
    pub admission: AdmissionSetting,
    pub events_keep_ms: u64,
    /// Never less than `events_keep_ms`.
    pub events_drop_ms: u64,
    pub changes_keep_ms: u64,
    /// M4: true when `execution.publisher` is `"on"`, false when `"hold"`.
    pub publisher_on: bool,
    /// M4: `execution.blob_grace`, in milliseconds.
    pub blob_grace_ms: u64,
    /// M4: `execution.lineage_auto_move`, in milliseconds.
    pub lineage_auto_move_ms: u64,
    /// S-180: optional soft per-docket cost warning threshold in USD (`None` = disabled).
    pub docket_cost_warn_usd: Option<f64>,
    /// S-180: optional hard per-docket cost cap in USD (`None` = disabled).
    pub docket_cost_cap_usd: Option<f64>,
    /// S-180: optional per-docket sandbox run cap (`None` = disabled).
    pub docket_max_sandboxes: Option<u32>,
}

impl ExecutionSettings {
    /// Resolve per-repo `auto_pools` override for `(repo, origin, role)`.
    /// Returns `Some(set)` when a matching per-repo override is configured
    /// (even if empty, opting out of global `execution.auto_pools`), or `None`
    /// to inherit `self.auto_pools`.
    pub fn repo_auto_pools_for(&self, repo: &str, origin: &str, role: crate::execution::spec::RoleKind) -> Option<&BTreeSet<String>> {
        use crate::execution::spec::RoleKind;
        match (origin, role) {
            ("review", _) | (_, RoleKind::Reviewer) => self.review_repo_auto_pools.get(repo),
            ("build", _) | (_, RoleKind::Builder) => self.build_repo_auto_pools.get(repo),
            (_, RoleKind::Checker) => self.review_repo_auto_pools.get(repo).or_else(|| self.build_repo_auto_pools.get(repo)),
            _ => None,
        }
    }
}

fn parse_auto_pools_list(v: &Value) -> Option<BTreeSet<String>> {
    let arr = v.as_array()?;
    let mut out = BTreeSet::new();
    for item in arr {
        let s = item.as_str()?.trim();
        if !auto_pool_ok(s) {
            return None;
        }
        out.insert(s.to_string());
    }
    Some(out)
}

fn repo_auto_pools_from(set: &Value, section: &str) -> std::collections::BTreeMap<String, BTreeSet<String>> {
    let mut out = std::collections::BTreeMap::new();
    let Some(repos) = set.get(section).and_then(|s| s.get("repos")).and_then(Value::as_object) else {
        return out;
    };
    for (repo, cfg) in repos {
        if let Some(ap) = cfg.get("auto_pools")
            && !ap.is_null()
            && let Some(parsed) = parse_auto_pools_list(ap)
        {
            out.insert(repo.clone(), parsed);
        }
    }
    out
}

/// `ExecutionSettings` from what Settings set.
#[allow(dead_code)] // The scheduler, the feed and admission read it.
pub fn execution_settings_from(set: &Value) -> ExecutionSettings {
    let value = |key: &str| -> Value {
        let s = REGISTRY.iter().find(|s| s.key == key).expect("a registered key");
        let mut cur = Some(set);
        for seg in key.split('.') {
            cur = cur.and_then(|c| c.get(seg));
        }
        cur.filter(|v| !v.is_null() && s.kind.validate(key, v).is_ok()).cloned().or_else(|| s.default_value()).unwrap_or(Value::Null)
    };
    let default = |key: &str| REGISTRY.iter().find(|s| s.key == key).and_then(|s| s.default_value()).unwrap_or(Value::Null);
    let int = |key: &str| value(key).as_u64().unwrap_or(0);
    let u32_of = |key: &str| int(key).min(u64::from(u32::MAX)) as u32;
    let ms = |key: &str| int(key).saturating_mul(1000);
    let object_key = |key: &str, k: &str| -> Value {
        let set = value(key);
        match set.get(k) {
            Some(v) => v.clone(),
            None => default(key).get(k).cloned().unwrap_or(Value::Null),
        }
    };
    let aging = |k: &str| duration_secs(&object_key("execution.aging", k)).unwrap_or(0).saturating_mul(1000);
    let admission = |k: &str| object_key("execution.admission", k).as_u64().unwrap_or(0);
    let events_keep_ms = ms("execution.events_keep");
    let auto_pools = parse_auto_pools_list(&value("execution.auto_pools")).unwrap_or_default();
    ExecutionSettings {
        slots: u32_of("execution.slots"),
        accounts: serde_json::from_value(value("execution.accounts")).unwrap_or_default(),
        auto_pools,
        review_repo_auto_pools: repo_auto_pools_from(set, "review"),
        build_repo_auto_pools: repo_auto_pools_from(set, "build"),
        interactive_reserve: u32_of("execution.interactive_reserve"),
        max_preparing: u32_of("execution.max_preparing"),
        max_offers_per_pass: u32_of("execution.max_offers_per_pass"),
        normal_ages_ms: aging("normal"),
        background_ages_ms: aging("background"),
        project_max_active: value("execution.project_max_active").as_u64().map(|n| n.min(u64::from(u32::MAX)) as u32),
        min_disk_mb: int("execution.min_disk"),
        withdraw_after_ms: ms("execution.withdraw_after"),
        offer_unacked_after_ms: ms("execution.offer_unacked_after"),
        sandbox_start_after_ms: ms("execution.sandbox_start_after"),
        declined_for_ms: ms("execution.declined_for"),
        admission: AdmissionSetting {
            submit_per_s: admission("submit_per_s"),
            submit_burst: admission("submit_burst"),
            queued_max: admission("queued_max"),
            queued_per_project: admission("queued_per_project"),
        },
        events_keep_ms,
        events_drop_ms: ms("execution.events_drop").max(events_keep_ms),
        changes_keep_ms: ms("execution.changes_keep"),
        publisher_on: value("execution.publisher").as_str() != Some("hold"),
        blob_grace_ms: ms("execution.blob_grace"),
        lineage_auto_move_ms: ms("execution.lineage_auto_move"),
        docket_cost_warn_usd: value("execution.docket_cost_warn_usd").as_f64().filter(|v| v.is_finite() && *v > 0.0),
        docket_cost_cap_usd: value("execution.docket_cost_cap_usd").as_f64().filter(|v| v.is_finite() && *v > 0.0),
        docket_max_sandboxes: value("execution.docket_max_sandboxes").as_u64().filter(|n| *n >= 1).map(|n| n.min(u64::from(u32::MAX)) as u32),
    }
}

/// `execution_settings_from` what Settings set now (plus Lua-configured repo `auto_pools` when unset in Settings).
#[allow(dead_code)] // As `execution_settings_from`.
pub fn execution_settings() -> ExecutionSettings {
    let mut cfg = execution_settings_from(&super::load().unwrap_or_default());
    if let Ok(rc) = crate::review::config::load() {
        for (repo, r) in rc.repos {
            if let Some(ap) = r.auto_pools {
                cfg.review_repo_auto_pools.entry(repo).or_insert_with(|| ap.into_iter().collect());
            }
        }
    }
    if let Ok(bc) = crate::build::config::load() {
        for (repo, r) in bc.repos {
            if let Some(ap) = r.auto_pools {
                cfg.build_repo_auto_pools.entry(repo).or_insert_with(|| ap.into_iter().collect());
            }
        }
    }
    cfg
}

fn is_review_guide_slot(key: &str) -> bool {
    key.starts_with("review.guides.") || (key.starts_with("review.repos.") && key.contains(".guides."))
}

fn is_review_reviewers_key(key: &str) -> bool {
    key == "review.reviewers" || (key.starts_with("review.repos.") && key.ends_with(".reviewers"))
}

fn validate_ui_list(key: &str, arr: &[Value]) -> Result<(), SettingsError> {
    let err = |msg: String| SettingsError::Bad { error: msg, key: Some(key.to_string()) };
    let check_allowed = |allowed: &[&str]| -> Result<(), SettingsError> {
        for item in arr {
            let ok = item.as_str().is_some_and(|s| allowed.contains(&s));
            if !ok {
                return Err(err(format!("{key} entries must be one of {}, not {item}", allowed.join(", "))));
            }
        }
        Ok(())
    };
    match key {
        "ui.desktop.row_fields" | "ui.phone.row_fields" => check_allowed(crate::views::ROW_FIELDS)?,
        "ui.desktop.sidebar_order" | "ui.desktop.sidebar_hidden" => check_allowed(crate::views::SIDEBAR_VIEWS)?,
        "ui.desktop.docket_tabs" | "ui.desktop.docket_hidden_tabs" => check_allowed(crate::views::DOCKET_TABS)?,
        "ui.phone.tabs" => {
            if !(2..=4).contains(&arr.len()) {
                return Err(err(format!("{key} must have 2 to 4 tabs, not {}", arr.len())));
            }
            check_allowed(crate::views::PHONE_TABS)?;
            let mut seen = std::collections::BTreeSet::new();
            for item in arr {
                let s = item.as_str().unwrap_or_default();
                if !seen.insert(s) {
                    return Err(err(format!("{key} must not contain duplicate tab {s:?}")));
                }
            }
        }
        "ui.desktop.pinned_views" | "ui.desktop.pinned_sessions" | "ui.desktop.hidden_sessions" => {
            const MAX_ITEMS: usize = 100;
            const MAX_LEN: usize = 120;
            if arr.len() > MAX_ITEMS {
                return Err(err(format!("{key} can have at most {MAX_ITEMS} entries, not {}", arr.len())));
            }
            let mut seen = std::collections::BTreeSet::new();
            for item in arr {
                let Some(s) = item.as_str() else {
                    return Err(err(format!("{key} entries must be non-empty single-line strings")));
                };
                if s.trim().is_empty() || s.contains(['\n', '\r', '\0']) || s.chars().count() > MAX_LEN {
                    return Err(err(format!("{key} entries must be non-empty single-line strings of at most {MAX_LEN} characters")));
                }
                if !seen.insert(s) {
                    return Err(err(format!("{key} must not contain duplicate entry {s:?}")));
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_agent_cfg(key: &str, v: &Value) -> Result<(), SettingsError> {
    let err = |msg: String| SettingsError::Bad { error: msg, key: Some(key.to_string()) };
    if let Some(agent_name) = key.rsplit('.').next()
        && !crate::review::config::AGENTS.contains(&agent_name)
    {
        return Err(err(format!("{key}: agent must be one of {}", crate::review::config::AGENTS.join(", "))));
    }
    let Some(o) = v.as_object() else {
        return Err(err(format!("{key} must be an object with optional program, args, and extra_args, not {v}")));
    };
    for (fk, fv) in o {
        match fk.as_str() {
            "program" if !fv.is_null() => {
                if !fv.as_str().is_some_and(|s| !s.trim().is_empty() && !s.contains('\0')) {
                    return Err(err(format!("{key}.program must be a non-empty command path, not {fv}")));
                }
            }
            "args" | "extra_args" if !fv.is_null() => {
                let Some(a) = fv.as_array() else {
                    return Err(err(format!("{key}.{fk} must be a list of strings, not {fv}")));
                };
                if !a.iter().all(Value::is_string) {
                    return Err(err(format!("{key}.{fk} entries must be strings")));
                }
            }
            "program" | "args" | "extra_args" => {}
            _ => return Err(err(format!("{key}.{fk}: agent settings allow program, args, and extra_args"))),
        }
    }
    Ok(())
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
            let allowed_fields: &[&str] = if is_review_reviewers_key(key) { &["agent", "name", "extra_args", "effort", "guides"] } else { &["agent", "extra_args", "effort"] };
            for (fk, fv) in o {
                if !allowed_fields.contains(&fk.as_str()) {
                    return Err(err(format!("{key}.{fk} isn't allowed over the API: Reaches outside the wall: edit review.lua yourself")));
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
                        if fv.as_object().is_some_and(|o| o.contains_key("$fn")) {
                            return Err(err(format!("{key}.effort can't store a Lua function in settings.json; pick a level or rule, or edit review.lua")));
                        }
                        crate::review::posting::parse_effort(fv, &format!("{key}.effort")).map_err(|e| err(format!("{e:#}")))?;
                    }
                    "guides" if !fv.is_null() => {
                        let Some(go) = fv.as_object() else {
                            return Err(err(format!("{key}.guides must be an object")));
                        };
                        const SLOTS: &[&str] = &["review", "style", "merge_risk", "check"];
                        for (gk, gv) in go {
                            if !SLOTS.contains(&gk.as_str()) {
                                return Err(err(format!("{key}.guides.{gk} isn't a guide slot (use review, style, merge_risk, or check)")));
                            }
                            if gv.is_null() || gv == &Value::Bool(false) {
                                continue;
                            }
                            if gv.as_object().is_some_and(|o| o.contains_key("$fn")) {
                                return Err(err(format!("{key}.guides.{gk} can't store a Lua function in settings.json; edit review.lua yourself")));
                            }
                            match gv.as_str() {
                                Some(s) if !s.trim().is_empty() && !s.contains('\0') => {}
                                _ => {
                                    return Err(err(format!("{key}.guides.{gk} must be a non-empty path, guide text, or false")));
                                }
                            }
                        }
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

/// Whether `s` is safe as a git branch prefix (passes `git check-ref-format`
/// when a safe slug is appended, and never starts with `-` so it can never be
/// parsed as a git option in `git ls-remote`).
fn is_safe_branch_prefix(s: &str) -> bool {
    if s.is_empty() || s.len() > 64 {
        return false;
    }
    if s.starts_with('-') || s.starts_with('/') || s.starts_with('.') {
        return false;
    }
    if s.contains("..") || s.contains("//") || s.contains("@{") {
        return false;
    }
    if s.bytes().any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')) {
        return false;
    }
    for seg in s.split('/') {
        if seg.is_empty() {
            // Trailing `/` (e.g. `"wh/"`) is allowed; leading or `//` already rejected above.
            continue;
        }
        if seg.starts_with('.') || seg.ends_with('.') || seg.ends_with(".lock") {
            return false;
        }
    }
    true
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
        if s.access != Access::Edit || !matches!(s.store, Store::Settings | Store::Meta(_)) {
            return false;
        }
        let pat: Vec<&str> = s.key.split('.').collect();
        pat.len() > segs.len() && pat.iter().zip(segs.iter()).all(|(p, a)| *p == "*" || *p == a.as_str())
    })
}

/// Whether `segs` is a strict prefix of a read-only registry setting (such as
/// `build.agents`, `review.agents`, `build.wall`, or `lua`).
pub fn find_readonly_prefix(segs: &[String]) -> Option<&'static Setting> {
    REGISTRY.iter().find(|s| {
        if s.access != Access::ReadOnly {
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
/// What a setting's kind can't say about a value: a node id's and a
/// docket prefix's shape (`identity::node_ok`, `identity::prefix_ok`). Whether
/// they agree with each other and the store is `settings::check_fleet`'s.
fn check_value(key: &str, v: &Value) -> Result<(), SettingsError> {
    let bad = |error: String| Err(SettingsError::Bad { error, key: Some(key.to_string()) });
    match (key, v.as_str()) {
        ("fleet.node", Some(n)) if !crate::identity::node_ok(n) => {
            bad(format!("{n:?} isn't a node id: 2 to 12 lowercase letters and digits, starting with a letter, as mbp or studio (not local, hub, me…)"))
        }
        ("fleet.prefix", Some(p)) if !crate::identity::prefix_ok(p) => bad(format!("{p:?} isn't a docket prefix: one capital letter, as D or S (not F, the fleet log's)")),
        ("execution.control", Some(u)) if !u.is_empty() && control_url(u).is_none() => {
            bad(format!("{u} isn't a control plane's address: an https:// URL with a host and no path, as https://studio.<tailnet>.ts.net:7500 (http:// only for a test hub)"))
        }
        (k, Some(p)) if is_repo_placement_key(k) && !placement_setting_ok(p) => bad(format!("{p:?} isn't a placement: use auto, pool:<name>, or pin:<label>")),
        (k, _) if is_auto_pools_key(k) => {
            if let Some(arr) = v.as_array() {
                for item in arr {
                    let s = item.as_str().map(str::trim).unwrap_or("");
                    if !auto_pool_ok(s) {
                        return bad(format!("{item} isn't a provider pool name: use <provider>:<pool> (for example, yard:rex-claude)"));
                    }
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn is_repo_placement_key(k: &str) -> bool {
    (k.starts_with("build.repos.") || k.starts_with("review.repos."))
        && (k.ends_with(".placement")
            || k.ends_with(".reviewer_placement")
            || k.ends_with(".checker_placement")
            || k.ends_with(".prereview_placement")
            || k.ends_with(".builder_placement"))
}

fn is_auto_pools_key(k: &str) -> bool {
    k == "execution.auto_pools" || ((k.starts_with("build.repos.") || k.starts_with("review.repos.")) && k.ends_with(".auto_pools"))
}

/// An `auto_pools` entry: `<non-empty>:<non-empty>` with no whitespace or control characters.
pub fn auto_pool_ok(s: &str) -> bool {
    let Some((prov, pool)) = s.split_once(':') else { return false };
    !prov.is_empty() && !pool.is_empty() && !pool.contains(':') && !s.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// A per-repo `placement` setting: `auto`, `pool:<name>`, or `pin:<label>`.
pub fn placement_setting_ok(p: &str) -> bool {
    if p == "auto" {
        return true;
    }
    if let Some(pool) = p.strip_prefix("pool:") {
        return !pool.is_empty() && !pool.chars().any(|c| c.is_whitespace() || c.is_control());
    }
    if let Some(label) = p.strip_prefix("pin:") {
        return !label.is_empty() && !label.chars().any(|c| c.is_whitespace() || c.is_control());
    }
    false
}

/// `execution.control` as it's compared with a worker's pins: an http or
/// https URL with a host, without a trailing slash; None for anything else.
pub fn control_url(u: &str) -> Option<String> {
    let u = u.trim().trim_end_matches('/');
    let rest = u.strip_prefix("https://").or_else(|| u.strip_prefix("http://"))?;
    let ok = !rest.is_empty() && !rest.contains(['/', '?', '#', '@']) && !rest.chars().any(|c| c.is_whitespace() || c.is_control());
    ok.then(|| u.to_string())
}

/// `execution.control` from what Settings set: the Studio's URL, when one is
/// set and reads as one.
/// Read `hub.allowed_hosts` from parsed `settings.json` (with `WH_ALLOWED_HOSTS` env override).
pub fn allowed_hosts_from(s: &Value) -> Vec<String> {
    if let Ok(raw) = std::env::var("WH_ALLOWED_HOSTS") {
        return crate::control::auth::parse_allowed_hosts_csv(&raw);
    }
    s.get("hub")
        .and_then(|h| h.get("allowed_hosts"))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_ascii_lowercase).collect())
        .unwrap_or_default()
}

/// Read `hub.require_owner_token` from parsed `settings.json` (with `WH_REQUIRE_OWNER_TOKEN` env override).
pub fn require_owner_token_from(s: &Value) -> bool {
    if let Ok(raw) = std::env::var("WH_REQUIRE_OWNER_TOKEN") {
        return matches!(raw.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on");
    }
    s.get("hub").and_then(|h| h.get("require_owner_token")).and_then(Value::as_bool).unwrap_or(false)
}

pub fn control_from(set: &Value) -> Option<String> {
    set.get("execution").and_then(|e| e.get("control")).and_then(Value::as_str).and_then(control_url)
}

pub fn validate_patch(patch: &serde_json::Map<String, Value>) -> Result<ValidatedPatch, SettingsError> {
    let mut out = ValidatedPatch::default();
    let mut at = Vec::new();
    walk_patch(patch, &mut at, &mut out)?;
    Ok(out)
}

fn is_repo_node(at: &[String]) -> bool {
    at.len() == 3 && matches!(at[0].as_str(), "build" | "review") && at[1] == "repos"
}

fn walk_patch(obj: &serde_json::Map<String, Value>, at: &mut Vec<String>, out: &mut ValidatedPatch) -> Result<(), SettingsError> {
    for (k, v) in obj {
        at.push(k.clone());
        let dotted = at.join(".");
        if let Some((setting, _cap)) = find_path(at) {
            if setting.access != Access::Edit {
                let error = match setting.readonly_reason() {
                    Some(reason) => format!("{dotted}: {reason}"),
                    None => format!("{dotted} can't be changed in Settings"),
                };
                return Err(SettingsError::Bad { error, key: Some(dotted) });
            }
            match setting.store {
                Store::Doc => {
                    return Err(SettingsError::Bad { error: format!("{dotted} is edited through /api/settings/doc"), key: Some(dotted) });
                }
                Store::Secret(_) => {
                    return Err(SettingsError::Bad { error: format!("{dotted} is set through /api/setup/secret"), key: Some(dotted) });
                }
                Store::Lua(_) => {
                    return Err(SettingsError::Bad { error: format!("{dotted}: Reaches outside the wall: edit review.lua or build.lua yourself"), key: Some(dotted) });
                }
                Store::Env(_) => {
                    return Err(SettingsError::Bad { error: format!("{dotted} is set by an environment variable"), key: Some(dotted) });
                }
                Store::Settings | Store::Meta(_) => {}
            }
            if !v.is_null() {
                setting.kind.validate(&dotted, v)?;
                check_value(&dotted, v)?;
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
                Store::Doc | Store::Secret(_) | Store::Lua(_) | Store::Env(_) => unreachable!(),
            }
        } else if has_editable_prefix(at) {
            match v {
                Value::Object(child) if !child.is_empty() => {
                    walk_patch(child, at, out)?;
                }
                Value::Null => {
                    // Never allow clearing an entire top-level section (`build`,
                    // `review`, `memory`, …) or a whole `repos` table in one shot.
                    let is_repos_table = at.len() == 2 && matches!(at[0].as_str(), "build" | "review") && at[1] == "repos";
                    if at.len() == 1 || is_repos_table {
                        return Err(SettingsError::Bad { error: format!("{dotted} can't be cleared whole; change individual settings instead"), key: Some(dotted) });
                    }
                    // Clearing an individual editable subtree (e.g. `build.prereview: null`,
                    // `review.guides: null`, `build.repos["o/a"]: null`).
                    insert_path(&mut out.settings_patch, at, Value::Null);
                    out.touched_keys.push(dotted);
                }
                Value::Bool(false) if is_repo_node(at) => {
                    // Removing/hiding a repo defined in Lua (`review.repos["o/a"]: false`).
                    insert_path(&mut out.settings_patch, at, Value::Bool(false));
                    out.touched_keys.push(dotted);
                }
                Value::Object(_) => {
                    // Empty object `{}` at a container node is a no-op.
                }
                other => {
                    return Err(SettingsError::Bad { error: format!("{dotted} must be an object, not {other}"), key: Some(dotted) });
                }
            }
        } else if let Some(ro) = find_readonly_prefix(at) {
            if let Value::Object(child) = v
                && !child.is_empty()
            {
                walk_patch(child, at, out)?;
            } else {
                let error = match ro.readonly_reason() {
                    Some(reason) => format!("{dotted}: {reason}"),
                    None => format!("{dotted} can't be changed in Settings"),
                };
                return Err(SettingsError::Bad { error, key: Some(dotted) });
            }
        } else {
            return Err(SettingsError::Bad { error: format!("unknown setting {dotted}"), key: Some(dotted) });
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

/// The worker's two settings, from what
/// Settings set: `execution.register_deadline` and `execution.rex`, each
/// its default when unset or not one this build takes.
pub fn worker_settings_from(set: &Value) -> (std::time::Duration, crate::worker::rex::RexSetting) {
    let value = |key: &str| {
        let s = REGISTRY.iter().find(|s| s.key == key).expect("a registered key");
        let mut cur = Some(set);
        for seg in key.split('.') {
            cur = cur.and_then(|c| c.get(seg));
        }
        cur.filter(|v| s.kind.validate(key, v).is_ok()).cloned().or_else(|| s.default_value()).unwrap_or(Value::Null)
    };
    let deadline = std::time::Duration::from_secs(value("execution.register_deadline").as_u64().unwrap_or(crate::execution::transition::REGISTER_DEADLINE_MS / 1000));
    let rex = match value("execution.rex").as_str() {
        Some("auto") => crate::worker::rex::RexSetting::Auto,
        Some("api") => crate::worker::rex::RexSetting::Api,
        _ => crate::worker::rex::RexSetting::Cli,
    };
    (deadline, rex)
}

/// The stall sweep's settings: `execution.starting_stall`
/// and `execution.unknown_stall` from what Settings set, each its default
/// when unset or out of bounds. Read once, at the hub's start.
pub fn liveness_settings_from(set: &Value) -> crate::control::liveness::Settings {
    let secs = |key: &str| {
        let s = REGISTRY.iter().find(|s| s.key == key).expect("a registered key");
        let mut cur = Some(set);
        for seg in key.split('.') {
            cur = cur.and_then(|c| c.get(seg));
        }
        cur.filter(|v| s.kind.validate(key, v).is_ok()).cloned().or_else(|| s.default_value()).and_then(|v| v.as_u64())
    };
    let mut out = crate::control::liveness::Settings::default();
    if let Some(n) = secs("execution.starting_stall") {
        out.starting_stall = std::time::Duration::from_secs(n);
    }
    // At least the register deadline and a minute: a wrapper still inside
    // its deadline is never quarantined.
    let floor = worker_settings_from(set).0 + std::time::Duration::from_secs(60);
    out.starting_stall = out.starting_stall.max(floor);
    if let Some(n) = secs("execution.unknown_stall") {
        out.unknown_stall = std::time::Duration::from_secs(n);
    }
    if let Some(n) = secs("execution.sandbox_start_after") {
        out.wake_stall = std::time::Duration::from_secs(n);
    }
    out
}

/// `liveness_settings_from` what Settings set now.
pub fn liveness_settings() -> crate::control::liveness::Settings {
    liveness_settings_from(&super::load().unwrap_or_default())
}

/// What `worker::boot` runs with: `worker::Settings` with the register
/// deadline Settings set, and how it drives Rex. Read once, at the hub's
/// start (both settings say so).
pub fn worker_settings(wrapper: std::path::PathBuf, socket: std::path::PathBuf) -> (crate::worker::Settings, crate::worker::rex::RexSetting) {
    worker_settings_with(wrapper, socket, &super::load().unwrap_or_default())
}

/// `worker_settings` with what Settings set given.
pub fn worker_settings_with(wrapper: std::path::PathBuf, socket: std::path::PathBuf, set: &Value) -> (crate::worker::Settings, crate::worker::rex::RexSetting) {
    let (register_deadline, rex) = worker_settings_from(set);
    let mut settings = crate::worker::Settings::new(wrapper, socket);
    settings.register_deadline = register_deadline;
    let exec = execution_settings_from(set);
    // M3: its slots (0, the default, is no limit: the
    // worker's `u32::MAX`), minimum free disk, and the repos Build and Review configure here.
    settings.slots = match exec.slots {
        0 => u32::MAX,
        n => n,
    };
    settings.workspace.min_disk_mb = exec.min_disk_mb;
    settings.repos = Some(crate::worker::link::configured_repos);
    settings.probe = true;
    settings.use_local_config = true;
    (settings, rex)
}

#[cfg(test)]
mod tests {
    /// `worker::boot` builds its settings through
    /// `worker_settings`, so the two keys reach the worker. Boot itself
    /// installs a process-wide worker, so this reads what it calls.
    #[test]
    fn the_worker_boots_with_its_settings() {
        let src = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/worker/mod.rs")).unwrap();
        let boot = &src[src.find("pub fn boot(").expect("worker::boot")..];
        let boot = &boot[..boot.find("\n}\n").unwrap()];
        assert!(boot.contains("crate::settings::registry::worker_settings("), "boot reads the settings:\n{boot}");
        assert!(boot.contains("rex::RexAdapter::open(rex_setting)"), "and drives Rex as they say:\n{boot}");
    }

    /// The worker's two keys: their defaults are 60 s and auto; a value
    /// Settings saved is taken; one this build doesn't take is its default.
    #[test]
    fn the_workers_settings_have_the_contracts_defaults() {
        // A changed deadline reaches `worker::Settings`, the rest as
        // `Settings::new` makes them; unset, 60 s.
        let (wrapper, socket) = (std::path::PathBuf::from("/x/wh"), std::path::PathBuf::from("/x/wh.sock"));
        let l = liveness_settings_from(&json!({ "execution": { "starting_stall": 150, "unknown_stall": 120 } }));
        assert_eq!((l.starting_stall, l.unknown_stall), (std::time::Duration::from_secs(150), std::time::Duration::from_secs(120)));
        // Never under the register deadline and a minute.
        let l = liveness_settings_from(&json!({ "execution": { "starting_stall": 60 } }));
        assert_eq!(l.starting_stall, std::time::Duration::from_secs(120), "60 s deadline + 60 s");
        let l = liveness_settings_from(&json!({ "execution": { "starting_stall": 120, "register_deadline": 300 } }));
        assert_eq!(l.starting_stall, std::time::Duration::from_secs(360), "a wrapper inside its deadline is never quarantined");
        let l = liveness_settings_from(&json!({ "execution": { "starting_stall": 5 } }));
        assert_eq!((l.starting_stall, l.unknown_stall), (std::time::Duration::from_secs(600), std::time::Duration::from_secs(1800)), "out of bounds: the defaults");
        let (s, rex) = worker_settings_with(wrapper.clone(), socket.clone(), &json!({ "execution": { "register_deadline": 90, "rex": "cli", "min_disk": 4096 } }));
        let plain = crate::worker::Settings::new(wrapper.clone(), socket.clone());
        assert_eq!((s.register_deadline, rex, s.workspace.min_disk_mb), (std::time::Duration::from_secs(90), crate::worker::rex::RexSetting::Cli, 4096));
        assert_eq!((s.activate_hold, s.gone_grace, s.tick, &s.wrapper, &s.socket), (plain.activate_hold, plain.gone_grace, plain.tick, &wrapper, &socket));
        let default_ws = worker_settings_with(wrapper, socket, &json!({})).0;
        assert_eq!(default_ws.register_deadline, std::time::Duration::from_secs(60));
        assert_eq!(default_ws.workspace.min_disk_mb, 2048);
        use crate::worker::rex::RexSetting;
        use std::time::Duration;
        // `auto` is the default since the Api backend's qualification on
        // real hardware (the two-Mac session, 2026-12-17).
        assert_eq!(worker_settings_from(&json!({})), (Duration::from_secs(60), RexSetting::Auto));
        assert_eq!(worker_settings_from(&json!({ "execution": { "register_deadline": 90, "rex": "auto" } })), (Duration::from_secs(90), RexSetting::Auto));
        assert_eq!(
            worker_settings_from(&json!({ "execution": { "register_deadline": 1, "rex": "telnet" } })),
            (Duration::from_secs(60), RexSetting::Auto),
            "out of bounds: the defaults"
        );
        assert_eq!(crate::execution::transition::REGISTER_DEADLINE_MS, 60_000, "the register deadline's default");
        for (key, v) in [("execution.register_deadline", json!(600)), ("execution.rex", json!("api"))] {
            assert!(validate_patch(json!({ key.split('.').next().unwrap(): { key.split('.').nth(1).unwrap(): v } }).as_object().unwrap()).is_ok(), "{key}");
        }
        assert!(validate_patch(json!({ "execution": { "rex": "telnet" } }).as_object().unwrap()).is_err());
    }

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

    /// The placement settings that are objects: accounts, aging and admission refuse what
    /// isn't theirs, keyed; and the reader gives each default, takes a set
    /// value, and fills a key an object leaves out.
    #[test]
    fn fleet_placement_settings_validate_and_read_with_their_defaults() {
        let bad = |kind: Kind, key: &str, val: Value, needle: &str| match kind.validate(key, &val) {
            Err(SettingsError::Bad { error, key: k }) => {
                assert_eq!(k.as_deref(), Some(key));
                assert!(error.contains(needle), "expected {needle:?} in {error:?}");
            }
            other => panic!("{key} {val}: {other:?}"),
        };
        let accounts = json!([{"name": "claude", "apps": ["claude-code"], "workers": ["*"], "max": 6}, {"name": "codex", "apps": ["codex"], "workers": ["studio"], "max": 2}]);
        assert!(Kind::Accounts.validate("execution.accounts", &accounts).is_ok(), "two accounts");
        bad(Kind::Accounts, "execution.accounts", json!({"claude": 6}), "list of {name, apps, workers, max}");
        bad(Kind::Accounts, "execution.accounts", json!([{"name": "claude", "apps": ["claude-code"], "workers": ["*"], "max": 6, "extra": 1}]), "unknown field");
        bad(Kind::Accounts, "execution.accounts", json!([{"name": "claude", "apps": ["vim"], "workers": ["*"], "max": 6}]), "list of");
        bad(Kind::Accounts, "execution.accounts", json!([{"name": "Claude", "apps": ["codex"], "workers": ["*"], "max": 1}]), "isn't an account name");
        bad(
            Kind::Accounts,
            "execution.accounts",
            json!([{"name": "a", "apps": ["codex"], "workers": ["*"], "max": 1}, {"name": "a", "apps": ["codex"], "workers": ["*"], "max": 1}]),
            "twice",
        );
        bad(Kind::Accounts, "execution.accounts", json!([{"name": "a", "apps": [], "workers": ["*"], "max": 1}]), "at least one app");
        assert!(Kind::Aging.validate("execution.aging", &json!({"normal": "15m", "background": 3600})).is_ok());
        assert!(Kind::Aging.validate("execution.aging", &json!({"background": "1h"})).is_ok(), "a key left out takes its default");
        bad(Kind::Aging, "execution.aging", json!({"interactive": "1m"}), "isn't a priority that ages");
        bad(Kind::Aging, "execution.aging", json!({"normal": "soon"}), "a duration such as 10m");
        bad(Kind::Aging, "execution.aging", json!({"normal": "0m"}), "a duration such as 10m");
        bad(Kind::Aging, "execution.aging", json!("10m"), "{normal, background}");
        assert!(Kind::Admission.validate("execution.admission", &json!({"queued_max": 0})).is_ok(), "0 turns a limit off");
        bad(Kind::Admission, "execution.admission", json!({"queued_total": 5}), "isn't a limit");
        bad(Kind::Admission, "execution.admission", json!({"submit_per_s": -1}), "whole number");
        bad(Kind::Admission, "execution.admission", json!({"submit_per_s": 2.5}), "whole number");
        bad(Kind::Admission, "execution.admission", json!([]), "submit_per_s");
        assert_eq!(
            (duration_secs(&json!("90s")), duration_secs(&json!("2h")), duration_secs(&json!("7d")), duration_secs(&json!(45))),
            (Some(90), Some(7200), Some(604_800), Some(45))
        );
        assert_eq!((duration_secs(&json!("m")), duration_secs(&json!("10 m")), duration_secs(&json!("-1m"))), (None, None, None));

        let d = execution_settings_from(&json!({}));
        assert_eq!(
            d,
            ExecutionSettings {
                slots: 0,
                accounts: vec![],
                auto_pools: Default::default(),
                review_repo_auto_pools: Default::default(),
                build_repo_auto_pools: Default::default(),
                interactive_reserve: 1,
                max_preparing: 4,
                max_offers_per_pass: 64,
                normal_ages_ms: 600_000,
                background_ages_ms: 1_800_000,
                project_max_active: None,
                min_disk_mb: 2048,
                withdraw_after_ms: 120_000,
                offer_unacked_after_ms: 10_000,
                sandbox_start_after_ms: 600_000,
                declined_for_ms: 600_000,
                admission: AdmissionSetting { submit_per_s: 20, submit_burst: 100, queued_max: 1000, queued_per_project: 200 },
                events_keep_ms: 604_800_000,
                events_drop_ms: 2_592_000_000,
                changes_keep_ms: 604_800_000,
                publisher_on: true,
                blob_grace_ms: 600_000,
                lineage_auto_move_ms: 1_800_000,
                docket_cost_warn_usd: None,
                docket_cost_cap_usd: None,
                docket_max_sandboxes: None,
            },
            "the defaults; the scheduler's tuning and admission read the same numbers"
        );
        let set = json!({"execution": {
            "slots": 6, "accounts": accounts, "aging": {"background": "1h"}, "project_max_active": 3,
            "admission": {"queued_max": 0}, "events_keep": 86_400, "events_drop": 3600, "max_preparing": 0
        }});
        let x = execution_settings_from(&set);
        assert_eq!((x.slots, x.accounts.len(), x.accounts[0].max, x.project_max_active), (6, 2, 6, Some(3)));
        assert_eq!((x.normal_ages_ms, x.background_ages_ms), (600_000, 3_600_000), "the key left out takes its default");
        assert_eq!(x.admission, AdmissionSetting { submit_per_s: 20, submit_burst: 100, queued_max: 0, queued_per_project: 200 });
        assert_eq!((x.events_keep_ms, x.events_drop_ms), (86_400_000, 86_400_000), "events are dropped no sooner than they're kept");
        assert_eq!(x.max_preparing, 4, "out of bounds: its default");
        // Every placement key is registered, and the worker's own two are each Mac's.
        for key in [
            "execution.slots",
            "execution.accounts",
            "execution.interactive_reserve",
            "execution.max_preparing",
            "execution.max_offers_per_pass",
            "execution.aging",
            "execution.project_max_active",
            "execution.min_disk",
            "execution.withdraw_after",
            "execution.offer_unacked_after",
            "execution.sandbox_start_after",
            "execution.declined_for",
            "execution.rex",
            "execution.admission",
            "execution.events_keep",
            "execution.events_drop",
            "execution.changes_keep",
        ] {
            assert!(REGISTRY.iter().any(|s| s.key == key), "{key}");
        }
        assert_eq!(REGISTRY.iter().find(|s| s.key == "execution.rex").and_then(|s| s.default), Some("\"auto\""), "auto since the hardware qualification (2026-12-17)");
    }

    #[test]
    fn m4_settings_validate_and_read_with_their_defaults() {
        let d = execution_settings_from(&json!({}));
        assert!(d.publisher_on);
        assert_eq!(d.blob_grace_ms, 600_000);
        assert_eq!(d.lineage_auto_move_ms, 1_800_000);

        let held = execution_settings_from(&json!({
            "execution": { "publisher": "hold", "blob_grace": 120, "lineage_auto_move": 900 }
        }));
        assert!(!held.publisher_on);
        assert_eq!(held.blob_grace_ms, 120_000);
        assert_eq!(held.lineage_auto_move_ms, 900_000);

        for key in [
            "execution.publisher",
            "execution.blob_grace",
            "execution.lineage_auto_move",
            "build.repos.*.placement",
            "build.repos.*.requires",
            "review.repos.*.placement",
            "review.repos.*.requires",
        ] {
            assert!(REGISTRY.iter().any(|s| s.key == key), "{key} missing");
        }
        assert!(find("build.repos.acme/api.placement").is_some());
        assert!(find("build.repos.acme/api.requires").is_some());
        assert!(find("review.repos.acme/api.placement").is_some());
        assert!(find("review.repos.acme/api.requires").is_some());

        for ok in ["auto", "pool:mac", "pool:yard:rex-claude", "pin:mbp"] {
            assert!(check_value("build.repos.acme/api.placement", &json!(ok)).is_ok(), "{ok}");
            assert!(check_value("review.repos.acme/api.placement", &json!(ok)).is_ok(), "{ok}");
        }
        for bad in ["", "manual", "pool:", "pin:", "pin:has space"] {
            assert!(check_value("build.repos.acme/api.placement", &json!(bad)).is_err(), "{bad}");
            assert!(check_value("review.repos.acme/api.placement", &json!(bad)).is_err(), "{bad}");
        }
        // lineage_auto_move's minimum is 300 s (longer than withdraw_after's default).
        let (auto_move, _) = find("execution.lineage_auto_move").unwrap();
        assert!(auto_move.kind.validate("execution.lineage_auto_move", &json!(299)).is_err());
        assert!(auto_move.kind.validate("execution.lineage_auto_move", &json!(300)).is_ok());

        // S-180 PR 3: execution.auto_pools and per-repo role placements + auto_pools.
        for key in [
            "execution.auto_pools",
            "build.repos.*.auto_pools",
            "build.repos.*.prereview_placement",
            "build.repos.*.builder_placement",
            "build.repos.*.checker_placement",
            "review.repos.*.auto_pools",
            "review.repos.*.reviewer_placement",
            "review.repos.*.checker_placement",
        ] {
            assert!(REGISTRY.iter().any(|s| s.key == key), "{key} missing");
        }
        assert!(check_value("execution.auto_pools", &json!(["yard:rex", "gke-us:rex-claude"])).is_ok());
        assert!(check_value("execution.auto_pools", &json!([])).is_ok());
        for bad_pool in ["yard", ":rex", "yard:", "yard:a:b", "yard:has space"] {
            assert!(check_value("execution.auto_pools", &json!([bad_pool])).is_err(), "{bad_pool}");
            assert!(check_value("review.repos.acme/api.auto_pools", &json!([bad_pool])).is_err(), "{bad_pool}");
            assert!(check_value("build.repos.acme/api.auto_pools", &json!([bad_pool])).is_err(), "{bad_pool}");
        }
        for k in [
            "review.repos.acme/api.reviewer_placement",
            "review.repos.acme/api.checker_placement",
            "build.repos.acme/api.prereview_placement",
            "build.repos.acme/api.builder_placement",
            "build.repos.acme/api.checker_placement",
        ] {
            assert!(check_value(k, &json!("pool:yard:rex")).is_ok(), "{k}");
            assert!(check_value(k, &json!("bad_mode")).is_err(), "{k}");
        }
        let s180 = execution_settings_from(&json!({
            "execution": { "auto_pools": ["yard:rex"] },
            "review": { "repos": { "acme/api": { "auto_pools": ["gke:blind"] } } },
            "build": { "repos": { "acme/api": { "auto_pools": [] } } }
        }));
        assert_eq!(s180.auto_pools, ["yard:rex".to_string()].into());
        assert_eq!(s180.repo_auto_pools_for("acme/api", "review", crate::execution::spec::RoleKind::Reviewer), Some(&["gke:blind".to_string()].into()));
        assert_eq!(s180.repo_auto_pools_for("acme/api", "build", crate::execution::spec::RoleKind::Builder), Some(&BTreeSet::new()));
        assert_eq!(s180.repo_auto_pools_for("acme/other", "review", crate::execution::spec::RoleKind::Reviewer), None);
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
        let ch = Kind::Choice(REX_BACKENDS);
        assert!(ch.validate("execution.rex", &json!("auto")).is_ok());
        expect_bad(ch, "execution.rex", json!("tmux"), "one of cli, auto, api");
        expect_bad(ch, "execution.rex", json!(1), "one of cli, auto, api");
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
        expect_bad(Kind::Agent, "build.builder", json!({ "program": "/bin/sh" }), "Reaches outside the wall");

        // AgentCfg
        assert!(Kind::AgentCfg.validate("review.agents.codex", &json!({ "program": "/usr/local/bin/codex", "extra_args": ["-m", "gpt-5.6"] })).is_ok());
        expect_bad(Kind::AgentCfg, "review.agents.bogus", json!({}), "one of");
        expect_bad(Kind::AgentCfg, "review.agents.codex", json!({ "unknown": 1 }), "program, args, and extra_args");

        // Float
        let fl = Kind::Float { min_milli: 0, max_milli: 1000 };
        assert!(fl.validate("memory.floor", &json!(0.635)).is_ok());
        expect_bad(fl, "memory.floor", json!(1.5), "0 to 1");

        // EffortRule
        assert!(Kind::EffortRule.validate("review.effort.review", &json!("high")).is_ok());
        assert!(Kind::EffortRule.validate("review.effort.review", &json!({ "by_size": [{ "max_lines": 200, "level": "medium" }], "default": "high" })).is_ok());
        expect_bad(Kind::EffortRule, "review.effort.review", json!("huge"), "one of");

        // Secret & LuaFile
        expect_bad(Kind::Secret, "linear.api_key", json!("sk-123"), "/api/setup/secret");
        expect_bad(Kind::LuaFile, "lua.review", json!("return {}"), "Reaches outside the wall");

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
    fn outward_settings_are_readonly_and_refused_without_echoing_value() {
        let sentinel = "/evil/SENTINEL_VALUE_NO_ECHO";
        let cases = [
            (json!({ "build": { "agents": { "claude": { "program": sentinel } } } }), "build.agents.claude"),
            (json!({ "review": { "agents": { "codex": { "args": [sentinel] } } } }), "review.agents.codex"),
            (json!({ "build": { "path": [sentinel] } }), "build.path"),
            (json!({ "review": { "path": [sentinel] } }), "review.path"),
            (json!({ "build": { "caches": [sentinel] } }), "build.caches"),
            (json!({ "review": { "caches": [sentinel] } }), "review.caches"),
            (json!({ "review": { "extra_caches": [sentinel] } }), "review.extra_caches"),
            (json!({ "build": { "wall": { "mcp": true } } }), "build.wall.mcp"),
            (json!({ "lua": { "review": sentinel } }), "lua.review"),
            (json!({ "lua": { "build": sentinel } }), "lua.build"),
        ];
        for (patch, want_key) in cases {
            let err = validate_patch(patch.as_object().unwrap()).expect_err(&format!("must refuse {want_key}"));
            match err {
                SettingsError::Bad { error, key } => {
                    assert_eq!(key.as_deref(), Some(want_key), "wrong key for {patch}: {error}");
                    assert!(error.contains("Reaches outside the wall"), "missing reason for {want_key}: {error}");
                    assert!(!error.contains(sentinel), "must never echo refused value: {error}");
                }
                other => panic!("expected Bad for {want_key}, got {other:?}"),
            }
        }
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

    #[test]
    fn refuses_null_on_whole_sections_and_repos_reviewer_guide_fn_and_unsafe_branch_prefix() {
        // Whole-section and repos-table null clears are refused.
        for (patch, want_key) in [
            (json!({ "build": null }), "build"),
            (json!({ "review": null }), "review"),
            (json!({ "memory": null }), "memory"),
            (json!({ "ui": null }), "ui"),
            (json!({ "build": { "repos": null } }), "build.repos"),
            (json!({ "review": { "repos": null } }), "review.repos"),
        ] {
            let err = validate_patch(patch.as_object().unwrap()).expect_err(&format!("must refuse {want_key}: null"));
            assert!(matches!(err, SettingsError::Bad { ref key, .. } if key.as_deref() == Some(want_key)), "{err:?}");
        }
        // Individual repo null/false and sub-object clears remain allowed.
        assert!(validate_patch(json!({ "review": { "repos": { "acme/api": null } } }).as_object().unwrap()).is_ok());
        assert!(validate_patch(json!({ "review": { "repos": { "acme/api": false } } }).as_object().unwrap()).is_ok());

        // review.reviewers[].guides validates slots and rejects $fn without echoing.
        assert!(validate_patch(json!({ "review": { "reviewers": [{ "agent": "claude", "guides": { "review": "~/g.md", "style": false } }] } }).as_object().unwrap()).is_ok());
        let fn_patch = json!({ "review": { "reviewers": [{ "agent": "claude", "guides": { "review": { "$fn": "os.execute('touch /tmp/pwn')" } } }] } });
        let err = validate_patch(fn_patch.as_object().unwrap()).unwrap_err();
        match err {
            SettingsError::Bad { error, key } => {
                assert_eq!(key.as_deref(), Some("review.reviewers"));
                assert!(!error.contains("/tmp/pwn"), "must never echo $fn payload: {error}");
            }
            other => panic!("expected Bad, got {other:?}"),
        }
        let bad_slot = json!({ "review": { "reviewers": [{ "agent": "claude", "guides": { "bogus": "~/g.md" } }] } });
        assert!(matches!(validate_patch(bad_slot.as_object().unwrap()), Err(SettingsError::Bad { .. })));

        // build.branch_prefix enforces safe git ref prefix rules.
        for good in ["wh/", "feat/bot-", "build/", "team/wh-1"] {
            assert!(validate_patch(json!({ "build": { "branch_prefix": good } }).as_object().unwrap()).is_ok(), "should accept {good:?}");
        }
        for bad in ["--upload-pack=sh", "-foo/", "a..b/", "foo bar/", "a//b/", "/abs/", ".hidden/", "a@{b}/", "a:b/", "foo.lock/", ""] {
            let err = validate_patch(json!({ "build": { "branch_prefix": bad } }).as_object().unwrap()).expect_err(&format!("must refuse branch_prefix {bad:?}"));
            match err {
                SettingsError::Bad { error, key } => {
                    assert_eq!(key.as_deref(), Some("build.branch_prefix"));
                    if !bad.is_empty() {
                        assert!(!error.contains(bad), "must not echo unsafe branch_prefix: {error}");
                    }
                }
                other => panic!("expected Bad for {bad:?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn s5_ui_pinned_and_session_lists_enforce_cap_length_and_uniqueness() {
        for field in ["pinned_views", "pinned_sessions", "hidden_sessions"] {
            // 100 unique items up to 120 chars: accepted.
            let ok_list: Vec<String> = (0..100).map(|i| format!("item-{i}")).collect();
            assert!(validate_patch(json!({ "ui": { "desktop": { field: ok_list } } }).as_object().unwrap()).is_ok(), "{field} 100 unique items should pass");

            // 101 items: refused.
            let too_many: Vec<String> = (0..101).map(|i| format!("item-{i}")).collect();
            assert!(
                matches!(validate_patch(json!({ "ui": { "desktop": { field: too_many } } }).as_object().unwrap()), Err(SettingsError::Bad { .. })),
                "{field} >100 items must fail"
            );

            // >120 chars: refused.
            let too_long = vec!["a".repeat(121)];
            assert!(
                matches!(validate_patch(json!({ "ui": { "desktop": { field: too_long } } }).as_object().unwrap()), Err(SettingsError::Bad { .. })),
                "{field} >120 char item must fail"
            );

            // Duplicates: refused.
            let dup = vec!["acme-api", "acme-api"];
            assert!(matches!(validate_patch(json!({ "ui": { "desktop": { field: dup } } }).as_object().unwrap()), Err(SettingsError::Bad { .. })), "{field} duplicates must fail");

            // Multiline: refused.
            let multiline = vec!["acme\napi"];
            assert!(
                matches!(validate_patch(json!({ "ui": { "desktop": { field: multiline } } }).as_object().unwrap()), Err(SettingsError::Bad { .. })),
                "{field} multiline item must fail"
            );
        }
    }

    #[test]
    fn per_repo_reviewers_and_checker_registry_validation() {
        assert!(find("review.repos.acme/api.reviewers").is_some());
        assert!(find("review.repos.acme/api.checker").is_some());
        let (s, cap) = find("review.repos.acme/my.service.reviewers").expect("dotted slug reviewers");
        assert_eq!((s.key, cap.as_deref()), ("review.repos.*.reviewers", Some("acme/my.service")));
        let (s, cap) = find("review.repos.acme/my.service.checker").expect("dotted slug checker");
        assert_eq!((s.key, cap.as_deref()), ("review.repos.*.checker", Some("acme/my.service")));

        // Valid per-repo reviewers (with name, model pin, effort, guides) and checker.
        assert!(
            validate_patch(
                json!({
                    "review": {
                        "repos": {
                            "acme/my.service": {
                                "reviewers": [
                                    { "agent": "claude", "name": "claude", "extra_args": ["--model", "opus"], "effort": "high", "guides": { "review": "Focus on SQL." } },
                                    "agy"
                                ],
                                "checker": { "agent": "codex", "extra_args": ["-m", "gpt-5.6"], "effort": "xhigh" }
                            }
                        }
                    }
                })
                .as_object()
                .unwrap()
            )
            .is_ok()
        );

        // Clearing back to global with null is allowed.
        assert!(
            validate_patch(
                json!({
                    "review": {
                        "repos": {
                            "acme/my.service": {
                                "reviewers": null,
                                "checker": null
                            }
                        }
                    }
                })
                .as_object()
                .unwrap()
            )
            .is_ok()
        );

        // Invalid per-repo reviewers: empty, >4, duplicate names, disallowed extra_args, disallowed field.
        for bad in [
            json!([]),
            json!(["claude", "codex", "agy", "pi", { "agent": "claude", "name": "claude-2" }]),
            json!(["claude", "claude"]),
            json!([{ "agent": "codex", "extra_args": ["-c", "mcp_servers.x.command=/bin/sh"] }]),
            json!([{ "agent": "claude", "program": "/bin/sh" }]),
        ] {
            assert!(
                matches!(validate_patch(json!({ "review": { "repos": { "acme/api": { "reviewers": bad } } } }).as_object().unwrap()), Err(SettingsError::Bad { .. })),
                "must refuse repo reviewers {bad}"
            );
        }

        // Invalid per-repo checker: unknown agent, disallowed field (name/guides/program), disallowed extra_args.
        for bad in [json!("bogus"), json!({ "agent": "claude", "name": "custom" }), json!({ "agent": "pi", "extra_args": ["-e", "/tmp/evil.ts"] })] {
            assert!(
                matches!(validate_patch(json!({ "review": { "repos": { "acme/api": { "checker": bad } } } }).as_object().unwrap()), Err(SettingsError::Bad { .. })),
                "must refuse repo checker {bad}"
            );
        }
    }
}
