//! Run admission limits: an overloaded control plane
//! answers 429 `admission_pressure` to a new run, with how long to wait.
//!
//! - A token bucket per submitter principal (`owner`, `controller:review`,
//!   `controller:build`): `execution.admission.submit_per_s` and
//!   `submit_burst`.
//! - The queued runs, fleet-wide (`queued_max`) and per project
//!   (`queued_per_project`), by the project key normalization made.
//!
//! The check runs in `dispatch::submit_spec` and in the legacy start route
//! before it takes the hub lock, off that lock: its counts are a
//! reader's, and the buckets sit behind their own leaf `Mutex`
//! (`Shared.admission`), taken alone. The counts are approximate by design:
//! two submits can both pass a count of 999, and the bucket bounds how far
//! over that goes.
//!
//! Never refused: a replay of a request already accepted (checked
//! first, so it answers its stored body), owner commands on runs and
//! workers, a worker's exchanges, reads. Registers have their own limit in
//! `worker_api::Links`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use rusqlite::{Connection, params};

use crate::clock::Clock;
use crate::execution::codes::{ApiError, ErrorCode};
use crate::execution::ids::RequestId;
use crate::execution::spec::{Placement, RunSpec, Target};
use crate::hub::Shared;
use crate::settings::registry::{AdmissionSetting, ExecutionSettings};

/// The most jitter on a bucket's wait: 0 to 250 ms.
pub const BUCKET_JITTER_MS: u64 = 250;

/// A queue cap's wait: 5 s, plus 0 to 1 s of jitter.
pub const QUEUE_WAIT_MS: u64 = 5_000;
pub const QUEUE_JITTER_MS: u64 = 1_000;

/// The submitters' token buckets, behind their own leaf lock: never taken
/// under the hub lock, and nothing else is taken under it.
pub struct Admission {
    clock: Arc<dyn Clock>,
    buckets: Mutex<HashMap<String, Bucket>>,
    /// Limits a test sets; none: `execution.admission` as Settings has it.
    pinned: Mutex<Option<AdmissionSetting>>,
}

/// One submitter's bucket: its tokens when last read, and when that was
/// (`Clock::mono_ms`).
#[derive(Clone, Copy, Debug)]
struct Bucket {
    tokens: f64,
    at_ms: u64,
}

impl Admission {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Admission { clock, buckets: Mutex::new(HashMap::new()), pinned: Mutex::new(None) }
    }

    /// The limits in force: a test's, else Settings' (read each time, so a
    /// change applies to the next submit).
    pub fn limits(&self) -> AdmissionSetting {
        let pinned = *self.pinned.lock().unwrap_or_else(|e| e.into_inner());
        pinned.unwrap_or_else(|| crate::settings::registry::execution_settings().admission)
    }

    /// Pin the limits, as a test does: Settings are no longer read.
    #[cfg(test)]
    pub fn pin(&self, l: AdmissionSetting) {
        *self.pinned.lock().unwrap_or_else(|e| e.into_inner()) = Some(l);
    }

    /// Take one of `principal`'s tokens: none left, the milliseconds until
    /// the next one. `per_s` or `burst` 0 turns the bucket off. A bucket
    /// starts full.
    pub fn take(&self, principal: &str, per_s: u64, burst: u64) -> std::result::Result<(), u64> {
        if per_s == 0 || burst == 0 {
            return Ok(());
        }
        let now = self.clock.mono_ms();
        let mut buckets = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let b = buckets.entry(principal.to_string()).or_insert(Bucket { tokens: burst as f64, at_ms: now });
        let elapsed = now.saturating_sub(b.at_ms) as f64;
        b.tokens = (b.tokens + elapsed * per_s as f64 / 1000.0).min(burst as f64);
        b.at_ms = now;
        if b.tokens >= 1.0 {
            b.tokens -= 1.0;
            return Ok(());
        }
        Err((((1.0 - b.tokens) * 1000.0) / per_s as f64).ceil().max(1.0) as u64)
    }
}

/// The project key the per-project cap counts by: `repo:<owner/name>`
/// for a Git workspace or a folder inside a configured checkout, and
/// `folder:<path>` for any other folder.
pub fn project_key(spec: &RunSpec) -> String {
    crate::control::normalize::project(spec, &crate::control::normalize::checkouts())
}

/// What a 429 says the project is: `acme/api`, or a folder's path.
fn project_name(project: &str) -> &str {
    project.strip_prefix("repo:").or_else(|| project.strip_prefix("folder:")).unwrap_or(project)
}

/// Who's starting runs too fast, in the bucket's 429.
fn submitter_words(principal: &str) -> String {
    match principal {
        "owner" => "You're starting runs".to_string(),
        "controller:review" => "Review is starting runs".to_string(),
        "controller:build" => "Build is starting runs".to_string(),
        p => format!("{p} is starting runs"),
    }
}

/// Jitter from 0 to `most` ms.
fn jitter(most: u64) -> u64 {
    let b = crate::record::keys::random32();
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) % (most + 1)
}

/// The 429: `admission_pressure`, `retry: later`, with its wait.
pub fn pressure(message: impl Into<String>, retry_after_ms: u64) -> ApiError {
    let mut e = crate::control::accept::api_error(ErrorCode::AdmissionPressure, message);
    e.retry_after_ms = Some(retry_after_ms);
    e
}

/// `retry-after` for a wait: whole seconds, rounded up.
pub fn retry_after_secs(ms: u64) -> u64 {
    ms.div_ceil(1000)
}

/// What the counts found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Counts {
    /// The request was accepted before: a replay, never limited.
    pub replay: bool,
    pub queued: u64,
    pub in_project: u64,
}

/// The counts the limits compare, in one read: whether `request` is a
/// replay, the runs queued, and those queued in `project`.
pub fn counts(c: &Connection, principal: &str, request: RequestId, project: &str) -> Result<Counts> {
    let replay: bool = c.query_row("SELECT EXISTS (SELECT 1 FROM exec_requests WHERE principal = ?1 AND request_id = ?2)", params![principal, request.hex()], |r| r.get(0))?;
    if replay {
        return Ok(Counts { replay, queued: 0, in_project: 0 });
    }
    let queued: i64 = c.query_row("SELECT COUNT(*) FROM exec_runs WHERE status = 'queued'", [], |r| r.get(0))?;
    let in_project: i64 = c.query_row("SELECT COUNT(*) FROM exec_runs WHERE status = 'queued' AND project = ?1", [project], |r| r.get(0))?;
    Ok(Counts { replay, queued: queued.max(0) as u64, in_project: in_project.max(0) as u64 })
}

/// The admission decision on what was counted, with `jitter(most)` for each
/// wait: none, or the 429. The queue caps come before the bucket, so a
/// refusal by a count spends no token.
#[allow(clippy::result_large_err)] // The API's own error body.
pub fn decide(a: &Admission, principal: &str, project: &str, n: &Counts, l: &AdmissionSetting, jitter: impl Fn(u64) -> u64) -> std::result::Result<(), ApiError> {
    if n.replay {
        return Ok(());
    }
    if l.queued_max > 0 && n.queued >= l.queued_max {
        return Err(pressure(format!("Wheelhouse has {} runs waiting: try again in a few seconds.", n.queued), QUEUE_WAIT_MS + jitter(QUEUE_JITTER_MS)));
    }
    if l.queued_per_project > 0 && n.in_project >= l.queued_per_project {
        return Err(pressure(format!("{} has {} runs waiting: try again in a few seconds.", project_name(project), n.in_project), QUEUE_WAIT_MS + jitter(QUEUE_JITTER_MS)));
    }
    a.take(principal, l.submit_per_s, l.submit_burst)
        .map_err(|wait| pressure(format!("{} faster than Wheelhouse takes them: try again in a moment.", submitter_words(principal)), wait + jitter(BUCKET_JITTER_MS)))
}

/// Check per-docket hard cost cap (`effective_cap_usd`) and sandbox run cap
/// (`docket_max_sandboxes`) before admitting a new run onto an existing docket.
/// Returns `Ok(())` immediately when neither guardrail is enabled.
#[allow(clippy::result_large_err)]
pub fn check_docket_budget(c: &Connection, spec: &RunSpec, settings: &ExecutionSettings, now: &str) -> std::result::Result<(), ApiError> {
    let Target::Docket { docket } = &spec.target else {
        return Ok(());
    };
    let has_override: bool =
        c.query_row("SELECT EXISTS (SELECT 1 FROM docket_budget_overrides WHERE docket = ?1 AND cap_usd IS NOT NULL AND unlimited = 0)", [docket], |r| r.get(0)).unwrap_or(false);
    if settings.docket_cost_cap_usd.is_none() && settings.docket_max_sandboxes.is_none() && !has_override {
        return Ok(());
    }
    let prices = crate::pricing::Prices::load();
    let usage = match crate::store::docket_usage_on(c, docket, &prices, settings, now) {
        Ok(u) => u,
        Err(e) => {
            say!("runs: budget check couldn't read usage for {docket}, letting submit continue: {e:#}");
            return Ok(());
        }
    };
    if usage.budget.cap_exceeded {
        let spent = crate::pricing::money(usage.cost_micros);
        let cap = usage.budget.effective_cap_usd.map(|v| crate::pricing::money((v * 1e6).round() as i64)).unwrap_or_else(|| "cap".into());
        let mut err = crate::control::accept::api_error(
            ErrorCode::BudgetExceeded,
            format!("{docket} spent {spent} (cap {cap}; budget_exceeded). Override via POST /api/v1/dockets/{docket}/budget-override or raise execution.docket_cost_cap_usd."),
        );
        err.docket = Some(docket.clone());
        return Err(err);
    }
    if usage.budget.sandbox_cap_exceeded && targets_provider_pool(c, spec, settings) {
        let max = usage.budget.max_sandboxes.unwrap_or(0);
        let mut err = crate::control::accept::api_error(
            ErrorCode::BudgetExceeded,
            format!(
                "{docket} reached its sandbox limit ({} of {max}; budget_exceeded). Override via POST /api/v1/dockets/{docket}/budget-override or raise execution.docket_max_sandboxes.",
                usage.sandbox_runs
            ),
        );
        err.docket = Some(docket.clone());
        return Err(err);
    }
    Ok(())
}

/// Whether `spec.placement` targets a provider/sandbox pool (explicitly via
/// `Placement::Pool`, or via `Placement::Auto` when opted-in `auto_pools` is
/// configured and no active host worker can take it).
fn targets_provider_pool(c: &Connection, spec: &RunSpec, settings: &ExecutionSettings) -> bool {
    match &spec.placement {
        Placement::Pool { pool, .. } => {
            let is_host: bool = c.query_row("SELECT EXISTS (SELECT 1 FROM exec_pools WHERE name = ?1)", [pool], |r| r.get(0)).unwrap_or(false);
            !is_host && (pool.contains(':') || c.query_row("SELECT EXISTS (SELECT 1 FROM exec_providers WHERE state <> 'revoked')", [], |r| r.get(0)).unwrap_or(false))
        }
        Placement::Auto { .. } => {
            let has_auto = !settings.auto_pools.is_empty()
                || match &spec.workspace {
                    crate::execution::spec::WorkspaceSpec::Git { repo, .. } => {
                        settings.review_repo_auto_pools.get(repo).is_some_and(|s| !s.is_empty()) || settings.build_repo_auto_pools.get(repo).is_some_and(|s| !s.is_empty())
                    }
                    _ => false,
                };
            if !has_auto {
                return false;
            }
            if matches!(spec.workspace, crate::execution::spec::WorkspaceSpec::Git { mode: crate::execution::spec::IsolationMode::Blind, .. }) {
                return true;
            }
            let active_hosts: i64 = c.query_row("SELECT COUNT(*) FROM exec_workers WHERE kind IN ('embedded', 'host') AND state = 'active'", [], |r| r.get(0)).unwrap_or(0);
            active_hosts == 0
        }
        _ => false,
    }
}

/// The check, off the hub lock: a replay passes; then the queue caps, then
/// the principal's bucket. `spec` is normalized: its project key is
/// the one accept keeps. A failure to read is no refusal: the submit goes
/// on, and accept reads the store again under the lock.
#[allow(clippy::result_large_err)] // The API's own error body.
pub fn admit(shared: &Shared, principal: &str, request: RequestId, spec: &RunSpec) -> std::result::Result<(), ApiError> {
    let project = project_key(spec);
    let n = match read(shared, |c| counts(c, principal, request, &project)) {
        Ok(n) => n,
        Err(e) => {
            say!("runs: admission couldn't count the queue, so it lets this one through: {e:#}");
            return Ok(());
        }
    };
    let a = shared.admission();
    let l = a.limits();
    decide(a, principal, &project, &n, &l, jitter)?;
    if !n.replay && matches!(spec.target, Target::Docket { .. }) {
        let exec_settings = crate::settings::registry::execution_settings();
        let now = shared.lock().clock.wall();
        let budget_res = read(shared, |c| Ok(check_docket_budget(c, spec, &exec_settings, &now)));
        if let Ok(Err(api)) = budget_res {
            return Err(api);
        }
    }
    Ok(())
}

/// Read on a reader of its own, never under the hub lock; a store in
/// memory (tests) has none, so it's read under the lock there.
fn read<R>(shared: &Shared, mut f: impl FnMut(&Connection) -> Result<R>) -> Result<R> {
    let readers = shared.lock().store.readers();
    match readers.read(&mut f)? {
        Some(r) => Ok(r),
        None => f(shared.lock().store.conn()),
    }
}

#[cfg(test)]
mod tests;
