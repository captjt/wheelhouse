//! Placement's owner routes: why
//! a run waits or where it went, a preview for a run not made, and where a
//! new run on a docket can go. Reads only, computed off the hub lock on a
//! reader with the dispatcher's current `Facts` and `Fair`; the same
//! `scheduler::explain` the pass plans with. The server's router merges
//! `routes()`.

use anyhow::Result;
use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path as FsPath, PathBuf};

use super::accept::api_error;
use super::dispatch::{self, Facts, Settings};
use super::normalize::{self, Ctx};
use super::store as cs;
use crate::execution::codes::{ApiError, ErrorCode, ReasonCode};
use crate::execution::ids::{AttemptRef, GitOid, Id128, RunId};
use crate::execution::placement::{Explanation, PlacementDefault, PlacementTarget, PlacementTargets, Stage, TargetKind};
use crate::execution::spec::{Placement, RawRunSpec, RunSpec, Target};
use crate::execution::state::{AttemptPhase, PlacementNote, RunStatus};
use crate::execution::worker::{WorkerKind, WorkerState};
use crate::hub::Shared;
use crate::scheduler::{self, Demand, Snapshot};

/// `/api/v1/runs/{run}/placement`, `/api/v1/placement/preview`,
/// `/api/v1/placement/targets`, `/api/v1/placement/refs`, and
/// `/api/v1/placement/repos`.
pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/v1/runs/{run}/placement", get(run_placement))
        .route("/api/v1/placement/preview", post(preview_route))
        .route("/api/v1/placement/targets", get(targets_route))
        .route("/api/v1/placement/refs", get(refs_route))
        .route("/api/v1/placement/repos", get(repos_route))
}

fn error(e: ApiError) -> Response {
    let status = StatusCode::from_u16(e.code.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(json!({ "error": e }))).into_response()
}

/// An `ApiError` as an error, through a read.
#[derive(Debug)]
struct Refused(ApiError);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.message)
    }
}

impl std::error::Error for Refused {}

fn as_api(e: anyhow::Error) -> ApiError {
    match e.downcast::<Refused>() {
        Ok(Refused(api)) => api,
        Err(e) => {
            let mut api = api_error(ErrorCode::Unavailable, "Wheelhouse couldn't read where runs go. Try again.");
            say!("placement: a read failed ({}): {e:#}", api.correlation);
            api.retry_after_ms = Some(1000);
            api
        }
    }
}

/// The dispatcher's facts under the lock, then `f` on a reader (or under
/// the lock, for a store in memory).
fn with_facts<R>(shared: &Shared, mut f: impl FnMut(&Connection, &Facts) -> Result<R>) -> Result<R> {
    let (facts, readers) = {
        let core = shared.lock();
        (dispatch::facts(&core), core.store.readers())
    };
    match readers.read(|c| f(c, &facts))? {
        Some(r) => Ok(r),
        None => f(shared.lock().store.conn(), &facts),
    }
}

/// A run by its ID, or its alias (`D-12/r2`).
fn find_run(c: &Connection, s: &str) -> Result<RunId> {
    let s = s.trim();
    if let Ok(id) = RunId::parse(s) {
        return Ok(id);
    }
    let not_found = || anyhow::Error::from(Refused(api_error(ErrorCode::NotFound, format!("There's no run {s}."))));
    let Some((docket, rest)) = s.split_once('/') else { return Err(not_found()) };
    let Some(n) = rest.strip_prefix(['r', 'R']).and_then(|n| n.split('.').next()).and_then(|n| n.parse::<u32>().ok()) else { return Err(not_found()) };
    let id: Option<String> =
        c.query_row("SELECT run_id FROM exec_runs WHERE docket = ?1 AND ordinal = ?2", params![docket.trim().to_ascii_uppercase(), n], |r| r.get(0)).optional()?;
    id.and_then(|i| RunId::parse(&i).ok()).ok_or_else(not_found)
}

// ---- GET /api/v1/runs/{run}/placement --------------------------------------------------

async fn run_placement(State(shared): State<Shared>, Path(run): Path<String>) -> Response {
    match with_facts(&shared, |c, f| explain_on(c, f, &Settings::now(), &run)) {
        Ok(x) => Json(x).into_response(),
        Err(e) => error(as_api(e)),
    }
}

/// Why a run waits or where it went, live: a queued run's candidates through the same
/// plan a pass makes; a held one's stored reason; a placed one's attempt.
pub fn explain_on(c: &Connection, f: &Facts, s: &Settings, run: &str) -> Result<Explanation> {
    let id = find_run(c, run)?;
    let Some(r) = cs::run(c, id)? else { return Err(Refused(api_error(ErrorCode::NotFound, format!("There's no run {run}."))).into()) };
    let current = match r.current_n {
        Some(n) => cs::attempt(c, AttemptRef { run: id, n })?,
        None => None,
    };
    let mut x = match (r.status, current.filter(|a| a.phase != AttemptPhase::Ended)) {
        (RunStatus::Ended, _) => {
            let words = r.outcome.map(|o| cs::word(&o).replace('_', " ")).unwrap_or_else(|| "ended".into());
            Explanation {
                run: Some(id),
                revision: Some(r.revision),
                status: Some(r.status),
                stage: Stage::Ended,
                code: None,
                text: format!("Ended: {words}"),
                queue: None,
                candidates: Vec::new(),
                permits: Vec::new(),
                at: String::new(),
            }
        }
        (RunStatus::Queued, None) => {
            let (snap, demand) = dispatch::snapshot_on(c, f, s)?;
            match (f.held.get(&r.docket), &r.queue) {
                (Some(code), q) => {
                    let text = q.as_ref().map(|q| q.text.clone()).unwrap_or_else(|| format!("Waiting · {} can't be written here now", r.docket));
                    scheduler::held(id, r.revision, q.as_ref().map_or(*code, |q| q.code), &text)
                }
                (None, _) if demand.iter().any(|d| d.run == id) => scheduler::explain(&snap, &demand, &f.fair, id),
                (None, q) => scheduler::held(id, r.revision, q.as_ref().map_or(ReasonCode::Other, |q| q.code), &q.as_ref().map(|q| q.text.clone()).unwrap_or_default()),
            }
        }
        (_, Some(a)) => {
            let label = match (a.worker_id, a.provider_id) {
                (Some(w), _) => cs::worker(c, w)?.map(|x| x.label).unwrap_or_else(|| w.short()),
                (None, Some(p)) => cs::provider(c, p)?.map(|x| x.label).unwrap_or_else(|| p.short()),
                (None, None) => String::new(),
            };
            let (stage, code, text) = match a.phase {
                AttemptPhase::Offered | AttemptPhase::Reserved | AttemptPhase::Preparing => {
                    let state = match (a.worker_id, a.provider_id) {
                        (Some(w), _) => cs::worker(c, w)?.map(|x| x.state).unwrap_or_default(),
                        (None, Some(p)) => cs::provider(c, p)?.map(|x| x.state).unwrap_or_default(),
                        (None, None) => String::new(),
                    };
                    let since = match (a.worker_id, a.provider_id) {
                        (Some(w), _) => f.links.get(&w).map(|l| l.since_last_exchange_ms),
                        (None, Some(p)) => f.provider_links.get(&p).map(|l| l.since_last_exchange_ms),
                        (None, None) => None,
                    };
                    let pinned = matches!(r.spec()?.placement, Placement::Pin { worker, .. } if Some(worker) == a.worker_id);
                    // A worker that's draining, quarantined or revoked
                    // loses its unbound offers at the next pass; a quiet one at
                    // stale_after + withdraw_after after its last exchange. A
                    // pin waits for its worker.
                    let (why, left) = match (state.as_str(), since) {
                        ("draining" | "quarantined" | "revoked", _) => (Some(format!("which is {state}")), 0),
                        (_, Some(ms)) if ms >= s.stale_after_ms => {
                            (Some("which isn't reporting".to_string()), s.stale_after_ms.saturating_add(s.exec.withdraw_after_ms).saturating_sub(ms))
                        }
                        _ => (None, 0),
                    };
                    let obs_reason: Option<String> =
                        c.query_row("SELECT obs_reason FROM exec_attempts WHERE run_id = ?1 AND n = ?2", params![id.hex(), a.n], |x| x.get(0)).optional()?.flatten();
                    if a.phase == AttemptPhase::Offered
                        && a.worker_id.is_none()
                        && (obs_reason.as_deref() == Some("provider_queued") || r.queue.as_ref().is_some_and(|q| q.stage == Some(Stage::Provider)))
                    {
                        let text = r.queue.as_ref().map(|q| q.text.clone()).unwrap_or_else(|| format!("Waiting · provider {label} queued capacity"));
                        (Stage::Provider, Some(ReasonCode::ProviderQueued), text)
                    } else {
                        let text = match why {
                            Some(why) if pinned => format!("Offered to {label}, {why}: it starts when {label} is back"),
                            Some(why) => {
                                let when = crate::time::parse(&f.now)
                                    .and_then(|t| crate::time::from_unix_ms((t.unix_timestamp_nanos() / 1_000_000) as i64 + left as i64))
                                    .unwrap_or_default();
                                format!("Offered to {label}, {why}: A3w takes it back at {when}")
                            }
                            None => format!("Offered to {label}"),
                        };
                        (Stage::Preparation, None, text)
                    }
                }
                AttemptPhase::Starting => (Stage::Startup, None, format!("Starting on {label}")),
                _ => {
                    let note: Option<String> =
                        c.query_row("SELECT placement FROM exec_attempts WHERE run_id = ?1 AND n = ?2", params![id.hex(), a.n], |x| x.get(0)).optional()?.flatten();
                    let text = note.and_then(|n| serde_json::from_str::<PlacementNote>(&n).ok()).map(|n| n.text).unwrap_or(label);
                    (Stage::Placed, None, text)
                }
            };
            Explanation {
                run: Some(id),
                revision: Some(r.revision),
                status: Some(r.status),
                stage,
                code,
                text,
                queue: None,
                candidates: Vec::new(),
                permits: Vec::new(),
                at: String::new(),
            }
        }
        (_, None) => Explanation {
            run: Some(id),
            revision: Some(r.revision),
            status: Some(r.status),
            stage: Stage::Queue,
            code: r.queue.as_ref().map(|q| q.code),
            text: r.queue.as_ref().map(|q| q.text.clone()).unwrap_or_default(),
            queue: None,
            candidates: Vec::new(),
            permits: Vec::new(),
            at: String::new(),
        },
    };
    x.at = f.now.clone();
    Ok(x)
}

// ---- POST /api/v1/placement/preview ------------------------------------------------------

async fn preview_route(State(shared): State<Shared>, body: Bytes) -> Response {
    #[derive(serde::Deserialize)]
    struct Body {
        spec: RawRunSpec,
    }
    let raw = match serde_json::from_slice::<serde_json::Value>(&body) {
        Ok(v) if v.get("spec").is_some() => match serde_json::from_value::<Body>(v) {
            Ok(b) => b.spec,
            Err(e) => return error(api_error(ErrorCode::Malformed, format!("That isn't a run spec: {e}."))),
        },
        Ok(_) => return error(api_error(ErrorCode::Malformed, "A preview is {\"spec\": …}: the run spec you'd submit.")),
        Err(e) => return error(api_error(ErrorCode::Malformed, format!("The body isn't JSON: {e}."))),
    };
    let worker = shared.lock().runs.embedded();
    let spec = match tokio::task::spawn_blocking(move || normalize::spec(raw, &Ctx::here(worker)).map_err(Box::new)).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => return error(*e),
        Err(e) => return error(api_error(ErrorCode::Unavailable, format!("normalizing preview stopped: {e}"))),
    };
    match with_facts(&shared, |c, f| preview_on(c, f, &Settings::now(), &spec)) {
        Ok(x) => Json(x).into_response(),
        Err(e) => error(as_api(e)),
    }
}

/// The same for a run not made: the spec, normalized, checked as a submit
/// checks it, then explained against the snapshot; nothing written.
pub fn preview_on(c: &Connection, f: &Facts, s: &Settings, spec: &RunSpec) -> Result<Explanation> {
    // A run on a held docket would be held: nothing is tried.
    if let Target::Docket { docket } = &spec.target
        && let Some(code) = f.held.get(docket)
    {
        let stored: Option<String> = c
            .query_row("SELECT queue_text FROM exec_runs WHERE docket = ?1 AND status = 'queued' AND queue_code = ?2 LIMIT 1", params![docket, cs::word(code)], |r| r.get(0))
            .optional()?
            .flatten();
        let text = stored.unwrap_or_else(|| format!("Waiting · {docket} can't be written here now: it starts when it can"));
        let mut x = Explanation { run: None, revision: None, status: None, ..scheduler::held(RunId(Id128::from_bytes([0; 16])), 0, *code, &text) };
        x.at = f.now.clone();
        return Ok(x);
    }
    let (snap, _) = dispatch::snapshot_on(c, f, s)?;
    match scheduler::check(&snap, spec) {
        Ok(()) => {}
        Err(scheduler::Refusal::Invalid(m)) => return Err(Refused(api_error(ErrorCode::InvalidSpec, m)).into()),
        Err(scheduler::Refusal::RuntimeEnrolled(m)) => return Err(Refused(api_error(ErrorCode::RuntimeEnrolled, m)).into()),
    }
    let run = RunId(Id128::from_bytes([0; 16]));
    let writer = dispatch::writer_key(&spec.workspace, run);
    let (lineage_home, lineage_exclude, lineage_parked, lineage_moving) = dispatch::lineage_demand_fields(c, writer.as_deref())?;
    let auto_pools = match &spec.workspace {
        crate::execution::spec::WorkspaceSpec::Git { repo, .. } => s.exec.repo_auto_pools_for(repo, "", spec.role.kind).cloned(),
        _ => None,
    };
    let d = Demand {
        run,
        revision: 0,
        docket: match &spec.target {
            Target::Docket { docket } => docket.clone(),
            Target::NewDocket => String::new(),
        },
        spec: spec.clone(),
        project: scheduler::ProjectKey(normalize::project(spec, &normalize::checkouts())),
        queue_seq: u64::MAX,
        waited_ms: 0,
        origin: snap.embedded,
        lineage_home,
        lineage_exclude,
        lineage_parked,
        lineage_moving,
        needs: Default::default(),
        declined: Vec::new(),
        writer_key: writer,
        auto_pools,
    };
    let mut x = scheduler::preview(&snap, &d, &f.fair);
    x.at = f.now.clone();
    Ok(x)
}

// ---- GET /api/v1/placement/targets?docket= -----------------------------------------------

async fn targets_route(State(shared): State<Shared>, Query(q): Query<BTreeMap<String, String>>) -> Response {
    let docket = q.get("docket").map(|d| d.trim().to_ascii_uppercase()).filter(|d| !d.is_empty());
    let folder = docket.as_deref().is_some_and(|d| shared.lock().store.state(d).ok().flatten().is_some_and(|st| st.home_cwd().is_some()));
    match with_facts(&shared, |c, f| {
        let (snap, _) = dispatch::snapshot_on(c, f, &Settings::now())?;
        let last = match &docket {
            Some(d) => last_placement(c, d)?,
            None => None,
        };
        Ok(targets(&snap, last.as_ref(), folder))
    }) {
        Ok(t) => Json(t).into_response(),
        Err(e) => error(as_api(e)),
    }
}

/// The placement a docket's last run asked for (its spec's), if it has one.
fn last_placement(c: &Connection, docket: &str) -> Result<Option<Placement>> {
    let spec: Option<String> = c.query_row("SELECT spec FROM exec_runs WHERE docket = ?1 ORDER BY ordinal DESC LIMIT 1", [docket], |r| r.get(0)).optional()?;
    Ok(spec.and_then(|s| serde_json::from_str::<RunSpec>(&s).ok()).map(|s| s.placement))
}

/// The placement picker: `Auto`, each worker, each host pool, and the default:
/// the docket's last run's placement, else this device for a folder, else
/// `auto`.
pub fn targets(snap: &Snapshot, last: Option<&Placement>, folder: bool) -> PlacementTargets {
    let auto_pools_vec: Vec<String> = snap.auto_pools.iter().cloned().collect();
    let has_auto_pools = !auto_pools_vec.is_empty();
    let mut out = vec![PlacementTarget {
        kind: TargetKind::Auto,
        worker: None,
        pool: None,
        label: "Auto".into(),
        // As for a pool: some worker reachable and active, or an opted-in auto provider pool reachable and active.
        reachable: snap.workers.iter().any(|c| c.reachable && c.state == WorkerState::Active)
            || snap.pools.iter().any(|p| snap.auto_pools.contains(&p.pool) && p.reachable && p.state == WorkerState::Active),
        slots: None,
        members: Vec::new(),
        note: if has_auto_pools { "the best worker for each run (includes sandbox pools)".into() } else { "the best worker for each run".into() },
        pool_kind: None,
        provider_label: None,
        isolation: None,
        egress_profile: None,
        active_sandboxes: None,
        max_sandboxes: None,
        auto_eligible: None,
        auto_pools: has_auto_pools.then_some(auto_pools_vec),
    }];
    for c in snap.workers.iter().filter(|c| c.kind != WorkerKind::Sandbox) {
        let open = scheduler::unlimited(c.slots);
        let used = c.charged.saturating_add(c.unmanaged);
        let note = match c.state {
            _ if !c.reachable => "isn't reporting".to_string(),
            WorkerState::Draining => "draining".into(),
            WorkerState::Quarantined | WorkerState::Revoked => "quarantined".into(),
            WorkerState::Active if open => "no slot limit".into(),
            WorkerState::Active if used >= c.slots => "full".into(),
            WorkerState::Active => format!("{} of {} free", c.slots - used, c.slots),
        };
        out.push(PlacementTarget {
            kind: TargetKind::Worker,
            worker: Some(c.worker),
            pool: None,
            label: if c.kind == WorkerKind::Embedded { "This Mac".into() } else { c.label.clone() },
            reachable: c.reachable,
            slots: (!open).then_some((used, c.slots)),
            members: Vec::new(),
            note,
            pool_kind: None,
            provider_label: None,
            isolation: None,
            egress_profile: None,
            active_sandboxes: None,
            max_sandboxes: None,
            auto_eligible: None,
            auto_pools: None,
        });
    }
    for name in snap.host_pools.keys() {
        let members: Vec<&scheduler::Candidate> = snap.workers.iter().filter(|c| c.kind != WorkerKind::Sandbox && c.grant.pools.contains(name)).collect();
        out.push(PlacementTarget {
            kind: TargetKind::Pool,
            worker: None,
            pool: Some(name.clone()),
            label: name.clone(),
            reachable: members.iter().any(|c| c.reachable && c.state == WorkerState::Active),
            slots: None,
            note: if members.len() == 1 { "1 worker".into() } else { format!("{} workers", members.len()) },
            members: members.iter().map(|c| c.label.clone()).collect(),
            pool_kind: Some("host".into()),
            provider_label: None,
            isolation: None,
            egress_profile: None,
            active_sandboxes: None,
            max_sandboxes: None,
            auto_eligible: None,
            auto_pools: None,
        });
    }
    for p in &snap.pools {
        let note = match p.state {
            _ if !p.reachable => "isn't reporting".to_string(),
            WorkerState::Draining => "draining".into(),
            WorkerState::Quarantined | WorkerState::Revoked => "quarantined".into(),
            WorkerState::Active => match p.offer.max {
                Some(m) if p.charged >= m => "full".into(),
                Some(m) => format!("{} of {m} free", m - p.charged),
                None => "elastic".into(),
            },
        };
        let isolation = p
            .offer
            .isolation
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| ["gvisor", "kata", "firecracker", "runc"].into_iter().find(|t| p.offer.capabilities.tools.contains(*t)).map(str::to_string));
        out.push(PlacementTarget {
            kind: TargetKind::Pool,
            worker: None,
            pool: Some(p.pool.clone()),
            label: p.pool.clone(),
            reachable: p.reachable && p.state == WorkerState::Active,
            slots: p.offer.max.map(|m| (p.charged, m)),
            members: vec![p.label.clone()],
            note,
            pool_kind: Some("provider".into()),
            provider_label: Some(p.label.clone()),
            isolation,
            egress_profile: p.offer.egress_profile.clone(),
            active_sandboxes: Some(p.charged),
            max_sandboxes: p.offer.max,
            auto_eligible: Some(snap.auto_pools.contains(&p.pool)),
            auto_pools: None,
        });
    }
    let default = match last {
        Some(Placement::Pin { worker, .. }) => PlacementDefault::Worker { worker: *worker },
        Some(Placement::Pool { pool, .. }) => PlacementDefault::Pool { pool: pool.clone() },
        Some(Placement::Auto { .. } | Placement::Basic { .. }) => PlacementDefault::Auto,
        None => match snap.embedded.filter(|_| folder) {
            Some(worker) => PlacementDefault::Worker { worker },
            None => PlacementDefault::Auto,
        },
    };
    PlacementTargets { targets: out, default }
}

// ---- GET /api/v1/placement/refs & /api/v1/placement/repos ------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchRef {
    pub name: String,
    pub head: GitOid,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoRefs {
    pub repo: String,
    #[serde(default)]
    pub default_branch: Option<String>,
    #[serde(default)]
    pub head: Option<GitOid>,
    pub branches: Vec<BranchRef>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoInfo {
    pub repo: String,
    pub configured: bool,
    pub mirror: bool,
    pub workers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
}

/// Safe read-only git flags matching `crate::diffs`: never fetches or runs hooks.
const SAFE_REF_CONFIG: [&str; 10] = ["-c", "protocol.allow=never", "-c", "credential.helper=", "-c", "core.sshCommand=false", "-c", "gc.auto=0", "-c", "maintenance.auto=false"];

fn valid_repo_slug(repo: &str) -> bool {
    repo.contains('/') && crate::memory::valid_repo(repo)
}

fn git_read_stdout(dir: &FsPath, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .arg("--no-lazy-fetch")
        .args(crate::review::rounds::SAFE_GIT)
        .args(SAFE_REF_CONFIG)
        .args(args)
        .env("PATH", crate::review::github::command_path())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .envs(crate::paths::test_git_env())
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Configured `(repo -> (checkout_path, configured_base))` from Build + Review configs.
fn configured_repo_entries() -> BTreeMap<String, (PathBuf, Option<String>)> {
    let mut out = BTreeMap::new();
    if let Ok(c) = crate::build::config::load() {
        for (slug, r) in c.repos {
            if valid_repo_slug(&slug) {
                out.insert(slug, (r.checkout, r.base));
            }
        }
    }
    if let Ok(c) = crate::review::config::load() {
        for (slug, r) in c.repos {
            if valid_repo_slug(&slug) {
                out.entry(slug).or_insert((r.checkout, None));
            }
        }
    }
    out
}

/// Find Studio's local git directory for `repo`: configured checkout first,
/// else the headless bare mirror `<WH_STATE>/mirrors/<owner>/<name>.git`.
/// Also returns any configured default base branch name.
pub fn repo_git_dir(repo: &str) -> Option<(PathBuf, Option<String>)> {
    if !valid_repo_slug(repo) {
        return None;
    }
    let configured = configured_repo_entries();
    let cfg_base = configured.get(repo).and_then(|(_, b)| b.clone());
    if let Some((checkout, base)) = configured.get(repo)
        && checkout.is_dir()
    {
        return Some((checkout.clone(), base.clone()));
    }
    if let Ok(mirror) = crate::control::bundles::mirror_path(&crate::paths::state_dir(), repo)
        && mirror.is_dir()
    {
        return Some((mirror, cfg_base));
    }
    None
}

/// Read branches, default branch, and default HEAD commit from a local checkout
/// or bare mirror at `dir` (blocking; call off async threads).
pub fn git_refs_in(dir: &FsPath, repo: &str, configured_base: Option<&str>) -> Result<RepoRefs> {
    let raw = git_read_stdout(dir, &["for-each-ref", "--format=%(refname)\t%(objectname)", "refs/heads", "refs/remotes/origin"]).unwrap_or_default();
    let mut map: BTreeMap<String, GitOid> = BTreeMap::new();
    // Insert origin/* first, then local refs/heads/* so local/bare branches take precedence.
    let mut locals: Vec<(String, GitOid)> = Vec::new();
    for line in raw.lines() {
        let Some((refname, oid_s)) = line.split_once('\t') else { continue };
        let Ok(oid) = GitOid::parse(oid_s.trim()) else { continue };
        if let Some(name) = refname.strip_prefix("refs/remotes/origin/") {
            if name != "HEAD" && !name.is_empty() {
                map.insert(name.to_string(), oid);
            }
        } else if let Some(name) = refname.strip_prefix("refs/heads/")
            && !name.is_empty()
        {
            locals.push((name.to_string(), oid));
        }
    }
    for (name, oid) in locals {
        map.insert(name, oid);
    }

    let origin_head = git_read_stdout(dir, &["symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD"])
        .map(|s| s.trim().to_string())
        .and_then(|s| s.strip_prefix("origin/").map(str::to_string))
        .filter(|s| !s.is_empty());
    let local_head = git_read_stdout(dir, &["symbolic-ref", "--quiet", "--short", "HEAD"]).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());

    let default_branch = origin_head
        .or(local_head)
        .or_else(|| configured_base.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
        .or_else(|| ["main", "master"].into_iter().find(|b| map.contains_key(*b)).map(str::to_string))
        .or_else(|| map.keys().next().cloned());

    let head = default_branch
        .as_deref()
        .and_then(|b| map.get(b).cloned())
        .or_else(|| git_read_stdout(dir, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]).and_then(|s| GitOid::parse(s.trim()).ok()));

    let mut branches: Vec<BranchRef> = map.into_iter().map(|(name, head)| BranchRef { name, head }).collect();
    if let Some(def) = &default_branch {
        branches.sort_by(|a, b| (a.name != *def, &a.name).cmp(&(b.name != *def, &b.name)));
    }
    Ok(RepoRefs { repo: repo.to_string(), default_branch, head, branches })
}

fn valid_git_ref_name(r: &str) -> bool {
    !r.is_empty() && r.len() <= 256 && !r.starts_with('-') && !r.contains("..") && !r.contains('\0') && !r.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Resolve a branch/ref name (or the repo's default branch when `git_ref` is
/// omitted/empty) to a verified 40-char `GitOid` against Studio's local clone
/// or publisher bare mirror.
#[allow(clippy::result_large_err)]
pub fn resolve_git_ref(repo: &str, git_ref: Option<&str>) -> std::result::Result<GitOid, ApiError> {
    if !valid_repo_slug(repo) {
        return Err(api_error(ErrorCode::InvalidSpec, format!("{repo:?} isn't a repo's owner/name.")));
    }
    let trimmed = git_ref.map(str::trim).filter(|s| !s.is_empty());
    if let Some(r) = trimmed
        && !valid_git_ref_name(r)
    {
        return Err(api_error(ErrorCode::InvalidSpec, format!("Git ref {r:?} isn't a valid branch or ref name.")));
    }
    let Some((dir, cfg_base)) = repo_git_dir(repo) else {
        return Err(api_error(ErrorCode::InvalidSpec, format!("Repo {repo} has no configured clone or bare mirror on this hub: pass an explicit 40-char commit head.")));
    };
    if let Some(r) = trimmed {
        let mut candidates = Vec::new();
        if r.starts_with("refs/") || r == "HEAD" {
            candidates.push(r.to_string());
        } else {
            candidates.push(format!("refs/heads/{r}"));
            candidates.push(format!("refs/remotes/origin/{r}"));
            candidates.push(format!("refs/tags/{r}"));
            candidates.push(r.to_string());
        }
        for cand in candidates {
            let arg = format!("{cand}^{{commit}}");
            if let Some(out) = git_read_stdout(&dir, &["rev-parse", "--verify", "--quiet", "--end-of-options", &arg])
                && let Ok(oid) = GitOid::parse(out.trim())
            {
                return Ok(oid);
            }
        }
        return Err(api_error(ErrorCode::InvalidSpec, format!("Ref {r:?} wasn't found in {repo}.")));
    }
    let refs = git_refs_in(&dir, repo, cfg_base.as_deref()).map_err(|e| api_error(ErrorCode::Unavailable, format!("Couldn't read refs for {repo}: {e:#}")))?;
    refs.head.ok_or_else(|| api_error(ErrorCode::InvalidSpec, format!("Couldn't determine a default branch commit for {repo}: pass ref or head.")))
}

#[derive(Deserialize)]
struct RefsQuery {
    #[serde(default)]
    repo: Option<String>,
}

async fn refs_route(Query(q): Query<RefsQuery>) -> Response {
    let repo = q.repo.as_deref().map(str::trim).unwrap_or_default().to_string();
    if !valid_repo_slug(&repo) {
        return error(api_error(ErrorCode::Malformed, "Pass ?repo=owner/name to list branches and refs."));
    }
    let res = tokio::task::spawn_blocking(move || -> std::result::Result<RepoRefs, Box<ApiError>> {
        let Some((dir, cfg_base)) = repo_git_dir(&repo) else {
            return Err(Box::new(api_error(ErrorCode::NotFound, format!("Repo {repo} has no configured clone or bare mirror on this hub."))));
        };
        git_refs_in(&dir, &repo, cfg_base.as_deref()).map_err(|e| Box::new(api_error(ErrorCode::Unavailable, format!("Couldn't read refs for {repo}: {e:#}"))))
    })
    .await;
    match res {
        Ok(Ok(refs)) => Json(refs).into_response(),
        Ok(Err(e)) => error(*e),
        Err(e) => error(api_error(ErrorCode::Unavailable, format!("reading refs stopped: {e}"))),
    }
}

/// Scan `<WH_STATE>/mirrors/<owner>/<name>.git` bare mirrors (non-symlink directories only).
fn publisher_mirror_repos() -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let root = crate::paths::state_dir().join("mirrors");
    let Ok(owners) = std::fs::read_dir(&root) else { return out };
    for owner_entry in owners.flatten() {
        let Ok(ft) = owner_entry.file_type() else { continue };
        if ft.is_symlink() || !ft.is_dir() {
            continue;
        }
        let owner = owner_entry.file_name().to_string_lossy().into_owned();
        if owner.starts_with('.') {
            continue;
        }
        let Ok(repos) = std::fs::read_dir(owner_entry.path()) else { continue };
        for repo_entry in repos.flatten() {
            let Ok(rft) = repo_entry.file_type() else { continue };
            if rft.is_symlink() || !rft.is_dir() {
                continue;
            }
            let file = repo_entry.file_name().to_string_lossy().into_owned();
            let Some(name) = file.strip_suffix(".git") else { continue };
            let slug = format!("{owner}/{name}");
            if valid_repo_slug(&slug) {
                out.insert(slug);
            }
        }
    }
    out
}

/// Read the default branch name from `.git/refs/remotes/origin/HEAD` or
/// `HEAD` without spawning a git subprocess (works for checkouts, worktrees,
/// and bare mirrors).
fn head_branch_fast(dir: &FsPath) -> Option<String> {
    let dot_git = dir.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else if dot_git.is_file() {
        let s = std::fs::read_to_string(&dot_git).ok()?;
        let rel = s.trim().strip_prefix("gitdir:")?.trim();
        let p = FsPath::new(rel);
        if p.is_absolute() { p.to_path_buf() } else { dir.join(p) }
    } else {
        dir.to_path_buf()
    };
    if let Ok(s) = std::fs::read_to_string(git_dir.join("refs/remotes/origin/HEAD"))
        && let Some(b) = s.trim().strip_prefix("ref: refs/remotes/origin/")
        && !b.is_empty()
    {
        return Some(b.to_string());
    }
    let s = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    s.trim().strip_prefix("ref: refs/heads/").filter(|b| !b.is_empty()).map(str::to_string)
}

async fn repos_route(State(shared): State<Shared>) -> Response {
    let worker_repos: Vec<(String, Vec<String>)> = {
        let res = with_facts(&shared, |c, _| {
            let mut st = c.prepare("SELECT label, capabilities FROM exec_workers WHERE state <> 'revoked' AND capabilities IS NOT NULL ORDER BY label")?;
            let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
            let mut out = Vec::new();
            for (label, raw) in rows {
                if let Ok(caps) = serde_json::from_str::<crate::execution::worker::Capabilities>(&raw) {
                    let repos: Vec<String> = caps.workspace.repos.into_iter().filter(|r| valid_repo_slug(r)).collect();
                    if !repos.is_empty() {
                        out.push((label, repos));
                    }
                }
            }
            Ok(out)
        });
        match res {
            Ok(w) => w,
            Err(e) => return error(as_api(e)),
        }
    };

    let res = tokio::task::spawn_blocking(move || {
        let mut by_repo: BTreeMap<String, RepoInfo> = BTreeMap::new();
        for (slug, (checkout, base)) in configured_repo_entries() {
            let exists = checkout.is_dir();
            let entry = by_repo.entry(slug.clone()).or_insert_with(|| RepoInfo { repo: slug, configured: false, mirror: false, workers: Vec::new(), default_branch: None });
            entry.configured = exists;
            if entry.default_branch.is_none() {
                entry.default_branch = base.or_else(|| exists.then(|| head_branch_fast(&checkout)).flatten());
            }
        }
        let mirrors_root = crate::paths::state_dir().join("mirrors");
        for slug in publisher_mirror_repos() {
            let entry = by_repo.entry(slug.clone()).or_insert_with(|| RepoInfo { repo: slug.clone(), configured: false, mirror: false, workers: Vec::new(), default_branch: None });
            entry.mirror = true;
            if entry.default_branch.is_none() {
                entry.default_branch = head_branch_fast(&mirrors_root.join(format!("{slug}.git")));
            }
        }
        for (label, repos) in worker_repos {
            for slug in repos {
                let entry = by_repo.entry(slug.clone()).or_insert_with(|| RepoInfo { repo: slug, configured: false, mirror: false, workers: Vec::new(), default_branch: None });
                if !entry.workers.contains(&label) {
                    entry.workers.push(label.clone());
                }
            }
        }
        let repos: Vec<RepoInfo> = by_repo.into_values().collect();
        json!({ "repos": repos })
    })
    .await;
    match res {
        Ok(v) => Json(v).into_response(),
        Err(e) => error(api_error(ErrorCode::Unavailable, format!("listing repos stopped: {e}"))),
    }
}

#[cfg(test)]
mod tests;
