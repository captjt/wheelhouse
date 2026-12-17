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
use serde_json::json;
use std::collections::BTreeMap;

use super::accept::api_error;
use super::dispatch::{self, Facts, Settings};
use super::normalize::{self, Ctx};
use super::store as cs;
use crate::execution::codes::{ApiError, ErrorCode, ReasonCode};
use crate::execution::ids::{AttemptRef, Id128, RunId};
use crate::execution::placement::{Explanation, PlacementDefault, PlacementTarget, PlacementTargets, Stage, TargetKind};
use crate::execution::spec::{Placement, RawRunSpec, RunSpec, Target};
use crate::execution::state::{AttemptPhase, PlacementNote, RunStatus};
use crate::execution::worker::{WorkerKind, WorkerState};
use crate::hub::Shared;
use crate::scheduler::{self, Demand, Snapshot};

/// `/api/v1/runs/{run}/placement`, `/api/v1/placement/preview` and
/// `/api/v1/placement/targets`.
pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/v1/runs/{run}/placement", get(run_placement))
        .route("/api/v1/placement/preview", post(preview_route))
        .route("/api/v1/placement/targets", get(targets_route))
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
    let spec = match normalize::spec(raw, &Ctx::here(worker)) {
        Ok(s) => s,
        Err(e) => return error(e),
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
    let mut out = vec![PlacementTarget {
        kind: TargetKind::Auto,
        worker: None,
        pool: None,
        label: "Auto".into(),
        // As for a pool: some worker reachable and active.
        reachable: snap.workers.iter().any(|c| c.reachable && c.state == WorkerState::Active),
        slots: None,
        members: Vec::new(),
        note: "the best worker for each run".into(),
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
        out.push(PlacementTarget {
            kind: TargetKind::Pool,
            worker: None,
            pool: Some(p.pool.clone()),
            label: p.pool.clone(),
            reachable: p.reachable && p.state == WorkerState::Active,
            slots: p.offer.max.map(|m| (p.charged, m)),
            members: vec![p.label.clone()],
            note,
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

#[cfg(test)]
mod tests;
