//! The run spec and request, and run tokens.
//! Normalization from a `RawRunSpec` to a `RunSpec` lives in
//! `src/control/normalize.rs`: it reads the filesystem and other modules' rules.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

use super::ids::{BindingGen, BindingId, Digest, GitOid, RequestId, RunId, WorkerId};

pub const SPEC_VERSION: u32 = 1;

/// POST /api/v1/runs, and the dispatcher's input from every surface.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunRequest {
    pub v: u32,                // required: 1
    pub request_id: RequestId, // required: the caller's, once per deliberate action
    pub spec: RawRunSpec,      // required: normalized into a RunSpec before digesting
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub requires: BTreeSet<String>, // optional: mandatory features beyond v1
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersede: Option<RunId>, // optional: end this live run of the same role instance first
}

/// What a caller sends: loose, so normalization (not decoding) decides what
/// it means. Strings where RunSpec has enums; optional where RunSpec has defaults.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RawRunSpec {
    pub v: u32,
    pub target: RawTarget,
    pub role: RoleSpec,
    pub agent: RawAgent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<PromptSpec>,
    pub workspace: RawWorkspace,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<RawPlacement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<Resources>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RawTarget {
    Docket { docket: String },
    NewDocket,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RawAgent {
    #[serde(default)]
    pub app: String, // `""`, `claude`, `antigravity`, … mapped by normalization
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum RawPlacement {
    Auto {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        requires: Vec<String>,
    },
    Pin {
        worker: WorkerId,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        requires: Vec<String>,
    },
    Pool {
        pool: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        requires: Vec<String>,
    },
    Basic {
        host: String,
    },
    /// Resolved to Pin with Ctx.worker.
    ThisDevice {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        requires: Vec<String>,
    },
}

/// The normalized spec: what's digested and stored.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunSpec {
    pub v: u32,              // required: SPEC_VERSION
    pub target: Target,      // required
    pub role: RoleSpec,      // required
    pub agent: AgentProfile, // required
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<PromptSpec>, // optional: none starts the agent with no task
    pub workspace: WorkspaceSpec, // required
    pub placement: Placement, // required ("auto" when the caller says nothing)
    pub resources: Resources, // required after normalization
    pub priority: Priority,  // required after normalization
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>, // optional: a new docket's title, as you gave it
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Target {
    Docket { docket: String }, // an open docket this control plane writes
    NewDocket,                 // opened in the accept transaction
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RoleSpec {
    pub kind: RoleKind,
    /// The exclusion key. None for `agent`: each run is its own instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    /// What the record's `claim.role` says: `Build builder`, `claude reviewer`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleKind {
    Agent,
    Reviewer,
    Checker,
    Builder,
    Helper,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentProfile {
    pub app: AgentApp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

/// The app names `start::program` returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentApp {
    ClaudeCode,
    Codex,
    Agy,
    Pi,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PromptSpec {
    pub text: String,
    /// Staged images by digest, in the order the prompt names them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Digest>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RawWorkspace {
    /// A registered folder on one worker (today's `wh start -C`).
    Folder { path: String },
    /// A repo at an explicit commit `head` OR a branch/ref resolved server-side
    /// (`"ref"`, or the repo's default branch when both `head` and `"ref"` are omitted).
    Git {
        repo: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<GitOid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head: Option<String>,
        #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
        git_ref: Option<String>,
        mode: IsolationMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lineage: Option<String>,
    },
}

impl From<WorkspaceSpec> for RawWorkspace {
    fn from(w: WorkspaceSpec) -> Self {
        match w {
            WorkspaceSpec::Folder { path } => RawWorkspace::Folder { path },
            WorkspaceSpec::Git { repo, base, head, mode, lineage } => RawWorkspace::Git { repo, base, head: Some(head.as_str().to_string()), git_ref: None, mode, lineage },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkspaceSpec {
    /// A registered folder on one worker (today's `wh start -C`). Pinned to
    /// that worker, shared, never exclusive. Absolute path, as that worker sees it.
    Folder { path: String },
    /// A repo at an exact revision.
    Git {
        repo: String, // `owner/name`
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<GitOid>,
        head: GitOid,
        mode: IsolationMode,
        /// Writable only: the lineage a Build keeps across attempts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lineage: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IsolationMode {
    Isolated,
    Writable,
    Blind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum Placement {
    Auto {
        #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
        requires: BTreeSet<String>,
    },
    /// A hard pin. "This Mac" is resolved to this before digesting.
    Pin {
        worker: WorkerId,
        #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
        requires: BTreeSet<String>,
    },
    /// A named pool: an enrolled host pool, or a provider's (`yard:rex-claude`).
    Pool {
        pool: String,
        #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
        requires: BTreeSet<String>,
    },
    /// A legacy basic Rex host (`rex:<label>`): no worker, no activation,
    /// the brief goes in the prompt (`start::prompt_elsewhere`). Herdr hosts
    /// aren't a placement: they stay on the legacy path.
    Basic { host: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Resources {
    pub slots: u32, // default 1
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    Interactive,
    Normal,
    Background,
}

// ---- Run tokens ---------------------------------------------------------------

/// What a run token lets a managed agent's `wh` do. Never: approve or deny a
/// prompt, change Settings, pass a pen, start, cancel or publish.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunScope {
    pub run: RunId,
    pub attempt: u32,
    pub docket: String,
    pub role: RoleKind,
    pub binding: BindingId,
    pub generation: BindingGen, // a newer generation revokes it
    pub grants: BTreeSet<AgentGrant>,
    pub expires_at: String, // display; the control plane checks its own record
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentGrant {
    Brief,
    Recall,
    Remember,
    Note,
    Send,
    Reply,
    Wait,
    Attach,
    Images,
    Hook,
    Share,
    Checks,
}

/// A run token's secret starts with this, then 43 characters of unpadded
/// base64url (32 random bytes). Only its SHA-256 is kept (`exec_tokens.hash`).
pub const RUN_TOKEN_PREFIX: &str = "whrun1_";

// ---- Results (M4) -------------------------------------------------------------

/// What files and marker a role hands back (`exec_runs.policy.results`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResultSpec {
    pub name: String,       // `draft`, `verified`, `plan`, `built`, `verdict`, `replies`
    pub files: Vec<String>, // workspace-relative, checked locally as InputRef names are
    pub marker: Marker,
    pub required: bool, // the role is `completed` only with it
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bundle: bool, // also cut a ReturnBundle of base..HEAD (Build)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Marker {
    pub file: String,
    pub prefix: String, // ready when the file's first line starts with `prefix`
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_raw_spec_takes_loose_fields_and_a_run_spec_needs_its_defaults() {
        let raw = json!({"v": 1, "target": {"kind": "new_docket"}, "role": {"kind": "agent"}, "agent": {}, "workspace": {"kind": "folder", "path": "/x"}});
        let r: RawRunSpec = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(r.agent.app, "");
        assert!(r.placement.is_none() && r.resources.is_none() && r.priority.is_none());
        assert!(serde_json::from_value::<RunSpec>(raw).is_err(), "a RunSpec needs placement, resources and priority");
    }

    #[test]
    fn this_device_is_a_raw_placement_only() {
        let p: RawPlacement = serde_json::from_value(json!({"mode": "this_device", "requires": ["git"]})).unwrap();
        assert!(matches!(p, RawPlacement::ThisDevice { ref requires } if requires == &["git"]));
        assert!(serde_json::from_value::<Placement>(json!({"mode": "this_device"})).is_err());
    }

    #[test]
    fn empty_sets_and_nones_are_left_out() {
        let p = Placement::Auto { requires: BTreeSet::new() };
        assert_eq!(serde_json::to_string(&p).unwrap(), r#"{"mode":"auto"}"#);
        let w = WorkspaceSpec::Folder { path: "/x".into() };
        assert_eq!(serde_json::to_string(&w).unwrap(), r#"{"kind":"folder","path":"/x"}"#);
        let a = AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None };
        assert_eq!(serde_json::to_string(&a).unwrap(), r#"{"app":"claude-code"}"#);
    }

    #[test]
    fn agent_apps_are_kebab_case() {
        let apps: Vec<AgentApp> = serde_json::from_value(json!(["claude-code", "codex", "agy", "pi"])).unwrap();
        assert_eq!(apps, [AgentApp::ClaudeCode, AgentApp::Codex, AgentApp::Agy, AgentApp::Pi]);
        assert!(serde_json::from_value::<AgentApp>(json!("claude")).is_err(), "normalization maps aliases, decoding doesn't");
    }
}
