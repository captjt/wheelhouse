//! Normalization: what a caller sent becomes the
//! `RunSpec` that's digested and stored. Two inputs reach it: an owner's
//! `RawRunSpec` (`POST /api/v1/runs`), and the legacy start body
//! (`POST /api/agents/start`, `wh start`, the apps' Add an agent), which
//! becomes a `RawRunSpec` first (vector A). It lives here, not in
//! `src/execution/`, because it reads the filesystem and other modules'
//! rules. `Ctx` is the submitting endpoint's, never the request's.
//!
//! A folder on this endpoint's worker is expanded and canonicalized here,
//! before the accept transaction and outside the hub lock, as
//! `wh start` canonicalizes its `-C`: a path that can't be resolved is kept
//! as it was written (absolute), and the worker's Prepare checks it.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

use super::accept::api_error;
use crate::execution::codes::{ApiError, ErrorCode};
use crate::execution::ids::WorkerId;
use crate::execution::spec::{
    AgentApp, AgentProfile, Placement, Priority, PromptSpec, RawAgent, RawPlacement, RawRunSpec, RawTarget, RawWorkspace, Resources, RoleKind, RunSpec, SPEC_VERSION, Target,
    WorkspaceSpec,
};

/// `owner/name`, as GitHub names a repo.
pub fn repo_ok(r: &str) -> bool {
    let words_ok = |s: &str, max: usize| !s.is_empty() && s.len() <= max;
    r.len() <= 200
        && r.split_once('/').is_some_and(|(o, n)| {
            [o, n].iter().all(|p| words_ok(p, 100) && *p != "." && *p != ".." && p.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')))
        })
}

/// The submitting endpoint: its worker (none for a phone) and its home
/// folder. Never read from the request.
#[derive(Clone, Debug)]
pub struct Ctx {
    pub home: String,
    pub worker: Option<WorkerId>,
}

impl Ctx {
    /// This hub's own endpoint: the user's home, and its embedded worker.
    pub fn here(worker: Option<WorkerId>) -> Self {
        Ctx { home: crate::paths::home().to_string_lossy().into_owned(), worker }
    }
}

/// The legacy start body (`POST /api/agents/start`): what `wh start` and
/// the apps' Add an agent send, unchanged since M0.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Legacy {
    #[serde(default)]
    pub app: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    /// Work on this docket instead of opening a new one.
    #[serde(default)]
    pub docket: Option<String>,
    /// Where: `local` or `rex:<host>` (`crate::hosts`).
    #[serde(default)]
    pub host: Option<String>,
}

/// The legacy body as an owner's `RawRunSpec` (vector A): a new docket
/// unless it names one; the agent role; the folder as written (`~` and an
/// empty one mean the home folder); `local` pinned to this endpoint's
/// worker, `rex:<h>` a basic placement. A title beside a docket is dropped,
/// as M0's start ignored it. A Herdr host never gets here: the legacy
/// path keeps it.
pub fn raw_of_legacy(b: &Legacy) -> RawRunSpec {
    let target = match b.docket.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
        Some(d) => RawTarget::Docket { docket: d.to_string() },
        None => RawTarget::NewDocket,
    };
    let title = match target {
        RawTarget::NewDocket => b.title.clone(),
        RawTarget::Docket { .. } => None,
    };
    let host = b.host.as_deref().map(str::trim).unwrap_or_default();
    let placement = match host {
        "" | "local" => RawPlacement::ThisDevice { requires: Vec::new() },
        h => RawPlacement::Basic { host: h.to_string() },
    };
    let cwd = match b.cwd.trim() {
        "" => "~".to_string(),
        c => c.to_string(),
    };
    RawRunSpec {
        v: SPEC_VERSION,
        target,
        role: crate::execution::spec::RoleSpec { kind: RoleKind::Agent, instance: None, label: None, round: None },
        agent: RawAgent { app: b.app.clone(), model: None, effort: None },
        prompt: b.prompt.as_ref().map(|p| PromptSpec { text: p.clone(), images: Vec::new() }),
        workspace: RawWorkspace::Folder { path: cwd },
        placement: Some(placement),
        resources: None,
        priority: None,
        title,
    }
}

/// The legacy body, normalized: `raw_of_legacy`, then `spec`.
#[allow(clippy::result_large_err)] // The API's own error body.
pub fn legacy(b: &Legacy, ctx: &Ctx) -> Result<RunSpec, ApiError> {
    spec(raw_of_legacy(b), ctx)
}

fn invalid(message: impl Into<String>) -> ApiError {
    api_error(ErrorCode::InvalidSpec, message)
}

/// Which rules a spec is normalized under: M3's, or, for a replay of a
/// request accepted before the upgrade, M1's, which it was accepted under
/// (a replay's folder with `auto` stays `auto`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rules {
    M1,
    M3,
}

/// The rules a request is normalized under: M1's when this principal's
/// request was accepted before meta `exec.m3_at` (set by `migrate_m3`), so
/// its replay digests as it did then; M3's otherwise. Stored digests and
/// bytes are never recomputed.
pub fn rules_for(c: &rusqlite::Connection, principal: &str, request: crate::execution::ids::RequestId) -> Rules {
    use rusqlite::OptionalExtension;
    let then: Option<String> = c
        .query_row("SELECT created_at FROM exec_requests WHERE principal = ?1 AND request_id = ?2", rusqlite::params![principal, request.hex()], |r| r.get(0))
        .optional()
        .ok()
        .flatten();
    let m3: Option<String> = c.query_row("SELECT v FROM meta WHERE k = ?1", [super::store::META_M3_AT], |r| r.get(0)).optional().ok().flatten();
    match (then, m3) {
        (Some(then), Some(m3)) if then < m3 => Rules::M1,
        _ => Rules::M3,
    }
}

/// The normalization rules, in order, as M3 has them. Every refusal is
/// `invalid_spec`, but a version this build doesn't know (`unsupported_version`).
#[allow(clippy::result_large_err)] // The API's own error body.
pub fn spec(raw: RawRunSpec, ctx: &Ctx) -> Result<RunSpec, ApiError> {
    spec_under(raw, ctx, Rules::M3)
}

/// `spec`, under the rules given.
#[allow(clippy::result_large_err)] // The API's own error body.
pub fn spec_under(raw: RawRunSpec, ctx: &Ctx, rules: Rules) -> Result<RunSpec, ApiError> {
    if raw.v != SPEC_VERSION {
        return Err(api_error(ErrorCode::UnsupportedVersion, format!("This hub knows run spec version {SPEC_VERSION}, not {}.", raw.v)));
    }
    let target = match raw.target {
        RawTarget::Docket { docket } => Target::Docket { docket: docket_id(&docket)? },
        RawTarget::NewDocket => Target::NewDocket,
    };
    let agent = AgentProfile { app: app(&raw.agent.app)?, model: trimmed(raw.agent.model), effort: trimmed(raw.agent.effort) };
    let prompt = raw.prompt.and_then(|p| {
        let text = p.text.trim().to_string();
        (!text.is_empty() || !p.images.is_empty()).then_some(PromptSpec { text, images: p.images })
    });
    let title = trimmed(raw.title);
    if title.is_some() && target != Target::NewDocket {
        return Err(invalid("A title is for a new docket only: the docket you named has its own."));
    }
    let placement = placement(raw.placement, ctx)?;
    let placement = match rules {
        Rules::M3 => one_mac(&raw.workspace, placement, ctx)?,
        Rules::M1 => placement,
    };
    let workspace = workspace(raw.workspace, &placement, ctx)?;
    let resources = match raw.resources {
        None => Resources { slots: 1 },
        Some(Resources { slots: 0 }) => return Err(invalid("A run takes at least one slot.")),
        Some(r) => r,
    };
    let role = raw.role;
    match (role.kind, role.instance.as_deref().map(str::trim)) {
        (RoleKind::Agent, Some(_)) => return Err(invalid("An agent's run has no role instance: each one is its own.")),
        (RoleKind::Agent, None) => {}
        (_, None | Some("")) => return Err(invalid("A reviewer's, checker's, builder's or helper's run names its role instance.")),
        _ => {}
    }
    let priority = raw.priority.unwrap_or(if role.kind == RoleKind::Agent { Priority::Interactive } else { Priority::Normal });
    Ok(RunSpec { v: SPEC_VERSION, target, role, agent, prompt, workspace, placement, resources, priority, title })
}

/// Trimmed, upper-cased (as `wh`'s docket names are), and a docket ID: a
/// fleet's (`D-12`) or a workspace's (`ACME-4`).
#[allow(clippy::result_large_err)]
fn docket_id(d: &str) -> Result<String, ApiError> {
    let id = d.trim().to_ascii_uppercase();
    if crate::identity::DocketId::parse(&id).is_some_and(|x| x.n >= 1) { Ok(id) } else { Err(invalid(format!("{:?} isn't a docket.", d.trim()))) }
}

/// The app names `start::program` takes, as `AgentApp`.
#[allow(clippy::result_large_err)]
fn app(a: &str) -> Result<AgentApp, ApiError> {
    match a.trim() {
        "" | "claude" | "claude-code" => Ok(AgentApp::ClaudeCode),
        "codex" => Ok(AgentApp::Codex),
        "agy" | "antigravity" => Ok(AgentApp::Agy),
        "pi" => Ok(AgentApp::Pi),
        other => Err(invalid(format!("Wheelhouse starts Claude Code, Codex, Antigravity or Pi, not {other}."))),
    }
}

fn trimmed(s: Option<String>) -> Option<String> {
    s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Trimmed, lower-cased, deduplicated, empty strings dropped.
fn requires(r: Vec<String>) -> BTreeSet<String> {
    r.into_iter().map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()).collect()
}

#[allow(clippy::result_large_err)]
fn placement(p: Option<RawPlacement>, ctx: &Ctx) -> Result<Placement, ApiError> {
    Ok(match p {
        None => Placement::Auto { requires: BTreeSet::new() },
        Some(RawPlacement::Auto { requires: r }) => Placement::Auto { requires: requires(r) },
        Some(RawPlacement::Pin { worker, requires: r }) => Placement::Pin { worker, requires: requires(r) },
        Some(RawPlacement::Pool { pool, requires: r }) => Placement::Pool { pool: pool.trim().to_string(), requires: requires(r) },
        Some(RawPlacement::ThisDevice { requires: r }) => match ctx.worker {
            Some(worker) => Placement::Pin { worker, requires: requires(r) },
            None => return Err(invalid("This device has no worker to run an agent on: pick a worker, or let Wheelhouse place it.")),
        },
        Some(RawPlacement::Basic { host }) => match crate::hosts::Host::parse(&host) {
            Ok(h @ crate::hosts::Host::Rex(_)) => Placement::Basic { host: h.id() },
            Ok(crate::hosts::Host::Local) => match ctx.worker {
                Some(worker) => Placement::Pin { worker, requires: BTreeSet::new() },
                None => return Err(invalid("This device has no worker to run an agent on.")),
            },
            Err(e) => return Err(invalid(format!("{e:#}."))),
        },
    })
}

/// A folder is on one Mac (M3): with `auto` it's pinned to the
/// submitting endpoint's worker (a phone's or the web's submit reaches the
/// hub with `Ctx::here`, so its folder runs pin to the hub's Mac); with a
/// pool it's refused.
#[allow(clippy::result_large_err)]
fn one_mac(w: &RawWorkspace, p: Placement, ctx: &Ctx) -> Result<Placement, ApiError> {
    match (w, p) {
        (RawWorkspace::Folder { .. }, Placement::Auto { requires }) => match ctx.worker {
            Some(worker) => Ok(Placement::Pin { worker, requires }),
            None => Err(invalid("A folder is on one Mac: start it from the Mac that has the folder, or pin the run to it.")),
        },
        (RawWorkspace::Folder { .. }, Placement::Pool { .. }) => Err(invalid("A folder is on one Mac: pin the run to it.")),
        (_, p) => Ok(p),
    }
}

/// The run's project key, decided at accept: `repo:<owner/name>` for a Git
/// workspace, or for a folder inside a checkout Build or Review configures
/// (`checks::target`'s rule); `folder:<path>` for any other folder.
pub fn project(spec: &RunSpec, checkouts: &[(String, std::path::PathBuf)]) -> String {
    match &spec.workspace {
        WorkspaceSpec::Git { repo, .. } => format!("repo:{repo}"),
        WorkspaceSpec::Folder { path } => {
            let p = std::path::Path::new(path);
            match checkouts.iter().filter(|(_, c)| p.starts_with(c)).max_by_key(|(_, c)| c.as_os_str().len()) {
                Some((repo, _)) => format!("repo:{repo}"),
                None => format!("folder:{path}"),
            }
        }
    }
}

/// Build's and Review's configured checkouts, (repo, folder), as
/// `refresh_checkouts` read them last: read under the hub lock, never
/// loading a config there (loading one runs Lua).
pub fn checkouts() -> Vec<(String, std::path::PathBuf)> {
    CHECKOUTS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|(_, c)| c.clone()).unwrap_or_default()
}

/// A config error is said when it first appears or changes, not on every
/// pass that retries it (the pass runs every few seconds).
fn say_once(msg: String) {
    static LAST: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.as_deref() != Some(msg.as_str()) {
        say!("{msg}");
        *last = Some(msg);
    }
}

/// What `refresh_checkouts` read last, and when (`Clock::mono_ms`).
type Checkouts = Vec<(String, std::path::PathBuf)>;
static CHECKOUTS: std::sync::Mutex<Option<(u64, Checkouts)>> = std::sync::Mutex::new(None);

/// Load Build's and Review's checkouts again, unless they were in the last
/// minute (`now_ms`, the hub clock's `mono_ms`): off the hub lock (the
/// dispatcher's pass, a submit, the legacy start route). A config that
/// doesn't load isn't cached: the last list stands, and the next call
/// tries again. A run's project key is fixed at accept, so a change here
/// reaches only runs accepted after it.
pub fn refresh_checkouts(now_ms: u64) {
    let fresh = CHECKOUTS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|(at, _)| now_ms.saturating_sub(*at) < 60_000 && *at <= now_ms);
    if fresh {
        return;
    }
    let mut out: Checkouts = Vec::new();
    match crate::build::config::load() {
        Ok(c) => out.extend(c.repos.into_iter().map(|(slug, r)| (slug, r.checkout))),
        Err(e) => {
            say_once(format!("runs: Build's config doesn't load ({e:#}): project keys use the checkouts read before"));
            return;
        }
    }
    match crate::review::config::load() {
        Ok(c) => {
            for (slug, r) in c.repos {
                if !out.iter().any(|(s, _)| *s == slug) {
                    out.push((slug, r.checkout));
                }
            }
        }
        // Review isn't set up on this hub (no file, no repos in Settings):
        // that's no checkouts, not an error, and it's cached like any list.
        Err(_) if !crate::review::config::path().exists() => {}
        Err(e) => {
            say_once(format!("runs: Review's config doesn't load ({e:#}): project keys use the checkouts read before"));
            return;
        }
    }
    let out = out.into_iter().map(|(slug, c)| (slug, std::fs::canonicalize(&c).unwrap_or(c))).collect();
    *CHECKOUTS.lock().unwrap_or_else(|e| e.into_inner()) = Some((now_ms, out));
}

/// A folder on this endpoint's worker: `~` expanded with `Ctx.home`, then
/// canonicalized there; one that doesn't resolve is kept as written, and
/// the worker's Prepare checks it. On another worker or a basic host it must
/// be absolute already: that machine validates it. A repo is `owner/name`.
#[allow(clippy::result_large_err)]
fn workspace(w: RawWorkspace, placement: &Placement, ctx: &Ctx) -> Result<WorkspaceSpec, ApiError> {
    match w {
        RawWorkspace::Folder { path } => {
            let path = path.trim();
            let here = matches!(placement, Placement::Pin { worker, .. } if Some(*worker) == ctx.worker) || matches!(placement, Placement::Auto { .. } if ctx.worker.is_some());
            let expanded = if here { expand(path, &ctx.home) } else { path.to_string() };
            if !expanded.starts_with('/') {
                return Err(invalid(format!("{path:?} isn't an absolute folder.")));
            }
            let path = if here { std::fs::canonicalize(&expanded).map(|p| p.to_string_lossy().into_owned()).unwrap_or(expanded) } else { expanded };
            Ok(WorkspaceSpec::Folder { path })
        }
        RawWorkspace::Git { repo, base, head, git_ref, mode, lineage } => {
            let repo = repo.trim().to_string();
            if !repo.contains('/') || !crate::memory::valid_repo(&repo) {
                return Err(invalid(format!("{repo:?} isn't a repo's owner/name.")));
            }
            let head = match head.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(h) => crate::execution::ids::GitOid::parse(h).map_err(|e| invalid(format!("Git head {h:?} isn't a 40-char commit SHA: {e}.")))?,
                None => super::placement::resolve_git_ref(&repo, git_ref.as_deref())?,
            };
            Ok(WorkspaceSpec::Git { repo, base, head, mode, lineage: trimmed(lineage) })
        }
    }
}

fn expand(path: &str, home: &str) -> String {
    match path {
        "~" => home.to_string(),
        p if p.starts_with("~/") => format!("{}{}", home.trim_end_matches('/'), &p[1..]),
        p => p.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::digest::{canonical, spec_digest};
    use serde_json::Value;

    fn vectors() -> Value {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/execution/v1/digest-vectors.json");
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn ctx(v: &Value) -> Ctx {
        Ctx { home: v["home"].as_str().unwrap().into(), worker: Some(WorkerId::parse(v["worker"].as_str().unwrap()).unwrap()) }
    }

    /// The normalization vectors are the oracle: the legacy body (A) and a loosely
    /// spelled owner spec (B) each normalize to the fixture's spec, its
    /// canonical bytes and its digest.
    #[test]
    fn the_digest_vectors_normalize_to_their_specs() {
        let f = vectors();
        for v in f["vectors"].as_array().unwrap() {
            let name = v["name"].as_str().unwrap();
            let ctx = ctx(&v["raw"]["ctx"]);
            let got = match v["raw"]["kind"].as_str().unwrap() {
                "legacy_start" => legacy(&serde_json::from_value(v["raw"]["body"].clone()).unwrap(), &ctx),
                "raw_run_spec" => spec(serde_json::from_value(v["raw"]["body"].clone()).unwrap(), &ctx),
                k => panic!("{name}: {k}"),
            }
            .unwrap_or_else(|e| panic!("{name}: {e:?}"));
            let want: RunSpec = serde_json::from_value(v["normalized"].clone()).unwrap();
            assert_eq!(got, want, "{name}");
            assert_eq!(canonical(&got), v["canonical"].as_str().unwrap(), "{name}");
            assert_eq!(spec_digest(&got).as_str(), v["digest"].as_str().unwrap(), "{name}");
        }
    }

    /// The fixture's five refusals, each with its code: a decode failure is
    /// `malformed`, every rule `invalid_spec` or `unsupported_version`.
    #[test]
    fn the_refused_vectors_are_refused_with_their_codes() {
        let f = vectors();
        let ctx = ctx(&f["vectors"][0]["raw"]["ctx"]);
        for r in f["refused"].as_array().unwrap() {
            let name = r["name"].as_str().unwrap();
            let want: ErrorCode = serde_json::from_value(r["code"].clone()).unwrap();
            let got = match serde_json::from_value::<RawRunSpec>(r["raw"].clone()) {
                Err(_) => ErrorCode::Malformed,
                Ok(raw) => spec(raw, &ctx).expect_err(name).code,
            };
            assert_eq!(got, want, "{name}");
        }
    }

    /// M3: a folder is on one Mac. With `auto` it's pinned to the
    /// submitting endpoint's worker (a phone's submit reaches the hub with
    /// `Ctx::here`, the hub's own); with a pool it's refused; with no worker
    /// to pin to, refused. A replay of a request accepted before M3 is
    /// normalized as it was then: `auto` stays `auto`, and digests as before.
    #[test]
    fn a_folder_is_on_one_mac() {
        let w = WorkerId::parse("5f0c2a9be1d84f7aa0c3e6d1b2f49a77").unwrap();
        let ctx = Ctx { home: "/Users/you".into(), worker: Some(w) };
        let raw = |placement: serde_json::Value| -> RawRunSpec {
            serde_json::from_value(serde_json::json!({
                "v": 1, "target": {"kind": "new_docket"}, "role": {"kind": "agent"}, "agent": {"app": "claude"},
                "workspace": {"kind": "folder", "path": "/abs/api"}, "placement": placement
            }))
            .unwrap()
        };
        let s = spec(raw(serde_json::json!({"mode": "auto", "requires": ["git"]})), &ctx).unwrap();
        assert_eq!(s.placement, Placement::Pin { worker: w, requires: ["git".to_string()].into() });
        let mut none = raw(serde_json::json!({"mode": "auto"}));
        none.placement = None;
        assert_eq!(spec(none, &ctx).unwrap().placement, Placement::Pin { worker: w, requires: BTreeSet::new() });
        let e = spec(raw(serde_json::json!({"mode": "pool", "pool": "mac"})), &ctx).unwrap_err();
        assert_eq!((e.code, e.message.as_str()), (ErrorCode::InvalidSpec, "A folder is on one Mac: pin the run to it."));
        assert_eq!(spec(raw(serde_json::json!({"mode": "auto"})), &Ctx { home: "/Users/you".into(), worker: None }).unwrap_err().code, ErrorCode::InvalidSpec);
        // Before M3: `auto` stays `auto`, and its digest is the one stored then.
        let old = spec_under(raw(serde_json::json!({"mode": "auto"})), &ctx, Rules::M1).unwrap();
        assert_eq!(old.placement, Placement::Auto { requires: BTreeSet::new() });
        assert_ne!(spec_digest(&old), spec_digest(&spec(raw(serde_json::json!({"mode": "auto"})), &ctx).unwrap()));
        // A Git workspace is unchanged.
        let mut git = raw(serde_json::json!({"mode": "auto"}));
        git.workspace = RawWorkspace::Git {
            repo: "acme/api".into(),
            base: None,
            head: Some("2".repeat(40)),
            git_ref: None,
            mode: crate::execution::spec::IsolationMode::Isolated,
            lineage: None,
        };
        assert_eq!(spec(git, &ctx).unwrap().placement, Placement::Auto { requires: BTreeSet::new() });
    }

    /// The project key: a repo's, a folder inside a configured checkout's
    /// repo (the deepest), or the folder's own.
    #[test]
    fn a_project_is_its_repo_or_its_folder() {
        let mut s =
            legacy(&Legacy { app: "claude".into(), cwd: "/abs/git/api/src".into(), host: Some("rex:mini".into()), ..Default::default() }, &Ctx { home: "/h".into(), worker: None })
                .unwrap();
        let checkouts = vec![("acme/api".to_string(), std::path::PathBuf::from("/abs/git/api")), ("acme/mono".to_string(), std::path::PathBuf::from("/abs/git"))];
        assert_eq!(project(&s, &checkouts), "repo:acme/api");
        assert_eq!(project(&s, &[]), "folder:/abs/git/api/src");
        s.workspace = WorkspaceSpec::Folder { path: "/abs/gitx".into() };
        assert_eq!(project(&s, &checkouts), "folder:/abs/gitx", "a sibling isn't inside");
        s.workspace = WorkspaceSpec::Git {
            repo: "acme/web".into(),
            base: None,
            head: crate::execution::ids::GitOid::parse(&"2".repeat(40)).unwrap(),
            mode: crate::execution::spec::IsolationMode::Isolated,
            lineage: None,
        };
        assert_eq!(project(&s, &checkouts), "repo:acme/web");
    }

    /// The rules beyond the vectors, one by one.
    #[test]
    fn each_rule_of_section_3_2() {
        let w = WorkerId::parse("5f0c2a9be1d84f7aa0c3e6d1b2f49a77").unwrap();
        let tmp = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-normalize-{}", crate::control::store::new_id().short())));
        std::fs::create_dir_all(tmp.join("git/api")).unwrap();
        let home = tmp.to_string_lossy().into_owned();
        let ctx = Ctx { home: home.clone(), worker: Some(w) };
        let body = |f: &dyn Fn(&mut Legacy)| {
            let mut b = Legacy { app: "claude".into(), cwd: "~/git/api".into(), prompt: Some("Fix it".into()), ..Default::default() };
            f(&mut b);
            b
        };
        // A folder here is canonicalized (the temp folder's /private on macOS).
        let real = std::fs::canonicalize(tmp.join("git/api")).unwrap().to_string_lossy().into_owned();
        let s = legacy(&body(&|_| {}), &ctx).unwrap();
        assert_eq!(s.workspace, WorkspaceSpec::Folder { path: real.clone() });
        assert_eq!(s.placement, Placement::Pin { worker: w, requires: BTreeSet::new() });
        // `~` alone and an empty folder are the home folder.
        let home_real = std::fs::canonicalize(&home).unwrap().to_string_lossy().into_owned();
        for cwd in ["", "~"] {
            assert_eq!(legacy(&body(&|b| b.cwd = cwd.into()), &ctx).unwrap().workspace, WorkspaceSpec::Folder { path: home_real.clone() });
        }
        // A relative folder is refused.
        assert_eq!(legacy(&body(&|b| b.cwd = "git/api".into()), &ctx).unwrap_err().code, ErrorCode::InvalidSpec);
        // A docket is trimmed and upper-cased; anything else isn't one.
        let s = legacy(&body(&|b| b.docket = Some(" d-12 ".into())), &ctx).unwrap();
        assert_eq!(s.target, Target::Docket { docket: "D-12".into() });
        assert_eq!(legacy(&body(&|b| b.docket = Some("../etc".into())), &ctx).unwrap_err().code, ErrorCode::InvalidSpec);
        // A title, only for a new docket; an empty one is none.
        assert_eq!(legacy(&body(&|b| b.title = Some("  ".into())), &ctx).unwrap().title, None);
        assert_eq!(legacy(&body(&|b| b.title = Some(" Speed ".into())), &ctx).unwrap().title.as_deref(), Some("Speed"));
        let both = body(&|b| {
            b.docket = Some("D-12".into());
            b.title = Some("x".into());
        });
        assert_eq!(legacy(&both, &ctx).unwrap().title, None, "M0 ignored a title beside a docket");
        assert_eq!(spec(raw_of_legacy(&both), &ctx).unwrap().title, None);
        let mut owner = raw_of_legacy(&both);
        owner.title = Some("x".into());
        assert_eq!(spec(owner, &ctx).unwrap_err().code, ErrorCode::InvalidSpec, "an owner's spec: refused");
        // An empty prompt is none.
        assert_eq!(legacy(&body(&|b| b.prompt = Some(" \n".into())), &ctx).unwrap().prompt, None);
        // Each app by each of its names.
        for (a, want) in [("", AgentApp::ClaudeCode), ("claude-code", AgentApp::ClaudeCode), ("antigravity", AgentApp::Agy), ("codex", AgentApp::Codex), ("pi", AgentApp::Pi)] {
            assert_eq!(legacy(&body(&|b| b.app = a.into()), &ctx).unwrap().agent.app, want, "{a}");
        }
        // `rex:<h>` is a basic placement; its folder must be absolute there.
        let s = legacy(
            &body(&|b| {
                b.host = Some("rex:mini".into());
                b.cwd = "/Users/you/git/api".into();
            }),
            &ctx,
        )
        .unwrap();
        assert_eq!(s.placement, Placement::Basic { host: "rex:mini".into() });
        assert_eq!(s.workspace, WorkspaceSpec::Folder { path: "/Users/you/git/api".into() }, "never resolved here");
        assert_eq!(legacy(&body(&|b| b.host = Some("rex:mini".into())), &ctx).unwrap_err().code, ErrorCode::InvalidSpec, "~ isn't that host's");
        // A phone has no worker: "this device" is refused.
        let phone = Ctx { home: home.clone(), worker: None };
        assert_eq!(legacy(&body(&|_| {}), &phone).unwrap_err().code, ErrorCode::InvalidSpec);
        // An owner's spec: requires sets trimmed and lower-cased, priority by role.
        let raw: RawRunSpec = serde_json::from_value(serde_json::json!({
            "v": 1, "target": {"kind": "new_docket"}, "role": {"kind": "helper", "instance": "x"}, "agent": {"app": "pi"},
            "workspace": {"kind": "git", "repo": "acme/api", "head": "2222222222222222222222222222222222222222", "mode": "isolated"},
            "placement": {"mode": "pool", "pool": " yard ", "requires": ["A", " a", ""]}
        }))
        .unwrap();
        let s = spec(raw, &ctx).unwrap();
        assert_eq!(s.placement, Placement::Pool { pool: "yard".into(), requires: ["a".to_string()].into() });
        assert_eq!(s.priority, Priority::Normal);
        // A Herdr host as a basic placement is refused: only Rex hosts exist.
        let raw: RawRunSpec = serde_json::from_value(serde_json::json!({
            "v": 1, "target": {"kind": "new_docket"}, "role": {"kind": "agent"}, "agent": {"app": ""},
            "workspace": {"kind": "folder", "path": "/abs"}, "placement": {"mode": "basic", "host": "herdr:dgx"}
        }))
        .unwrap();
        assert!(spec(raw, &ctx).unwrap_err().message.contains("isn't a host"));
    }
}
