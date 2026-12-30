//! `wh worker status`: this Mac's worker as its own
//! journal and memory have it, never a control plane's view. Built from
//! read-only accessors each owner keeps: the Rex adapter's backend
//! and why, each pin's link and the rotation (`Worker::status`),
//! the isolated worktrees (`workspace::list`), and the journal's
//! reservations, launches and partition.
//!
//! `GET /api/v1/worker/status` serves it on the hub's own listeners. M2's
//! `controls` (each pin with its link and outbox, as `Worker::status`
//! gives them) stay beside `links`, for older readers.

use anyhow::Result;
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Worker;
use super::workspace::WorkspaceStatus;
use crate::execution::ids::{BootId, ControlId, WorkerId};
use crate::execution::journal::{JournalLaunch, JournalReservation, ReservationState};
use crate::execution::wire::Coverage;
use crate::execution::worker::WorkerConfigReport;

/// Live keep-awake (`caffeinate`) telemetry tracked by the thin worker daemon.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerPowerStatus {
    pub enabled: bool,
    pub on_battery: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ac_power: Option<bool>,
    pub holding_caffeinate: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// The worker's status, with M2's per-pin view kept beside it.
#[derive(Clone, Debug, Serialize)]
pub struct WorkerStatus {
    /// Build version (`CARGO_PKG_VERSION`), commit (`WH_COMMIT`), and branch (`WH_BRANCH`).
    pub version: String,
    pub commit: String,
    pub branch: String,
    pub pid: u32,
    pub uptime_secs: u64,
    pub worker: WorkerId,
    /// Its key's ID, as its control planes pinned it.
    pub key: String,
    /// Its signing key algorithm (`"mldsa65"` or `"ed25519"`).
    pub key_algorithm: String,
    pub boot: BootId,
    /// `api` or `cli`, and why: `cli: execution.rex is cli`.
    pub backend: String,
    pub rex: RexStatus,
    pub coverage: Coverage,
    pub journal: JournalStatus,
    pub power: WorkerPowerStatus,
    pub config_report: WorkerConfigReport,
    /// One per control plane it's pinned to.
    pub links: Vec<LinkStatus>,
    /// Held, preparing or launched: what it has taken and not ended.
    pub reservations: Vec<JournalReservation>,
    /// Launched and not ended.
    pub launches: Vec<JournalLaunch>,
    /// Panes held for remote control planes.
    pub partition: u32,
    /// Isolated worktrees under its `ws/`: in use, kept, foreign.
    pub workspaces: Vec<WorkspaceStatus>,
    /// Its attempts not ended, every control plane's.
    pub live: u64,
    /// A rotation under way (`pending`: whose), and why its finisher stopped.
    pub rotation: Value,
    /// M2's view of each pin, its link and its outbox (`Worker::status`).
    pub controls: Vec<Value>,
}

/// The local Rex: its server's ids (`RuntimeCap`'s instance and boot), the
/// backend in use and why, and `execution.rex` as set.
#[derive(Clone, Debug, Serialize)]
pub struct RexStatus {
    pub instance: String,
    pub boot: String,
    pub backend: String,
    pub why: String,
    pub setting: String,
}

/// The worker's journal: where it is, how big, and whether it reads.
#[derive(Clone, Debug, Serialize)]
pub struct JournalStatus {
    pub path: String,
    /// The database and its write-ahead log.
    pub bytes: u64,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fault: Option<String>,
}

/// One link to a control plane.
#[derive(Clone, Debug, Serialize)]
pub struct LinkStatus {
    pub control: ControlId,
    pub endpoint: String,
    pub label: String,
    pub worker: WorkerId,
    pub enrollment: u32,
    /// Pinned control plane's signing key algorithm (`"mldsa65"` or `"ed25519"`), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_algorithm: Option<String>,
    /// `registering`, `linked`, `backing_off` or `stopped`.
    pub state: String,
    /// Why it's backing off or stopped: revoked, not enrolled, a clone, an error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    pub connection: u64,
    pub last_exchange_at: Option<String>,
    /// The link's backoff isn't kept where this reads: 0.
    pub backoff_ms: u64,
    pub unacked_events: u32,
    pub outbox_full: bool,
    pub draining: bool,
}

/// The `state` shown for the link's own word (`Worker::status`):
/// connecting → registering; waiting, failed → backing off.
fn link_state(pin_stopped: bool, state: &str) -> &'static str {
    match (pin_stopped, state) {
        (true, _) | (_, "stopped") => "stopped",
        (_, "linked") => "linked",
        (_, "waiting" | "failed") => "backing_off",
        _ => "registering",
    }
}

/// The links, from M2's per-pin view: `now_ms` is the wall clock (Unix
/// ms) the last exchange's age counts back from.
pub fn links_of(controls: &[Value], now_ms: i64) -> Vec<LinkStatus> {
    controls
        .iter()
        .filter_map(|c| {
            let l = &c["link"];
            let stopped = c["stopped"].as_str();
            let why = stopped.or_else(|| l["error"].as_str()).map(str::to_string);
            let last = l["last_exchange_ms"].as_u64().and_then(|ms| crate::time::from_unix_ms(now_ms - ms as i64));
            Some(LinkStatus {
                control: serde_json::from_value(c["control"].clone()).ok()?,
                endpoint: c["endpoint"].as_str().unwrap_or_default().to_string(),
                label: c["label"].as_str().unwrap_or_default().to_string(),
                worker: serde_json::from_value(c["worker"].clone()).ok()?,
                enrollment: c["enrollment"].as_u64().unwrap_or(0) as u32,
                key_algorithm: c["key"].as_str().and_then(crate::crypto::Algorithm::from_keyid).map(|a| a.as_str().to_string()),
                state: link_state(stopped.is_some(), l["state"].as_str().unwrap_or_default()).to_string(),
                why,
                connection: l["connection"].as_u64().unwrap_or(0),
                last_exchange_at: last,
                backoff_ms: 0,
                unacked_events: c["outbox"]["unacked"].as_u64().unwrap_or(0).min(u64::from(u32::MAX)) as u32,
                outbox_full: c["outbox"]["full"] == true,
                draining: l["draining"] == true,
            })
        })
        .collect()
}

/// The coverage of the worker's Rex as its inventory reports it.
fn coverage_of(c: crate::mirror::Coverage) -> Coverage {
    match c {
        crate::mirror::Coverage::Complete => Coverage::Complete,
        crate::mirror::Coverage::Partial => Coverage::Partial { missing: vec![] },
        crate::mirror::Coverage::Failed => Coverage::Failed { why: "Rex isn't read now".into() },
    }
}

/// The journal's path and size, and whether a read of it works now.
fn journal_status(w: &Worker) -> JournalStatus {
    let path = w.journal(|j| Ok(j.path().to_path_buf())).unwrap_or_default();
    let size = |p: &std::path::Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    let wal = std::path::PathBuf::from(format!("{}-wal", path.display()));
    let bytes = size(&path) + size(&wal);
    let fault = w.read(|t| t.reservations().map(|_| ())).err().map(|e| format!("{e:#}"));
    JournalStatus { path: path.to_string_lossy().into_owned(), bytes, ok: fault.is_none(), fault }
}

/// The worker's status: read-only, and blocking (it sizes
/// each worktree), so call it off the async threads.
pub fn status(w: &Worker) -> Result<WorkerStatus> {
    let m2 = w.status()?;
    let controls: Vec<Value> = m2["controls"].as_array().cloned().unwrap_or_default();
    let now = time::OffsetDateTime::now_utc();
    let now_ms = (now.unix_timestamp_nanos() / 1_000_000) as i64;
    let in_use = w.rex.in_use();
    let ids = w.rex.ids();
    let setting = match w.rex.setting() {
        super::rex::RexSetting::Auto => "auto",
        super::rex::RexSetting::Api => "api",
        super::rex::RexSetting::Cli => "cli",
    };
    let (reservations, launches) = w.read(|t| {
        let r: Vec<JournalReservation> = t
            .reservations()?
            .into_iter()
            .filter(|r| matches!(r.state, ReservationState::Held | ReservationState::Preparing | ReservationState::Launched))
            .map(|r| r.view())
            .collect();
        let l: Vec<JournalLaunch> = super::open_launches(t)?.iter().map(|l| l.view()).collect();
        Ok((r, l))
    })?;
    let workspaces = super::workspace::list(w)?;
    let signer_key = w.signer.key();
    Ok(WorkerStatus {
        version: env!("CARGO_PKG_VERSION").to_string(),
        commit: env!("WH_COMMIT").to_string(),
        branch: env!("WH_BRANCH").to_string(),
        pid: std::process::id(),
        uptime_secs: w.uptime_secs(),
        worker: w.worker,
        key: signer_key.keyid(),
        key_algorithm: signer_key.algorithm().as_str().to_string(),
        boot: w.boot,
        backend: in_use.why.clone(),
        rex: RexStatus { instance: ids.instance, boot: ids.boot, backend: in_use.backend.to_string(), why: in_use.why, setting: setting.to_string() },
        coverage: coverage_of(w.observe.coverage()),
        journal: journal_status(w),
        power: w.power_status(),
        config_report: w.local_config_report(),
        links: links_of(&controls, now_ms),
        live: launches.len() as u64,
        reservations,
        launches,
        partition: w.partition.remotes().len().min(u32::MAX as usize) as u32,
        workspaces,
        rotation: m2.get("rotation").cloned().unwrap_or(json!({ "pending": null, "stopped": null })),
        controls,
    })
}

/// Why this worker's rotation finisher stopped, if it did:
/// from its memory alone, no journal read, so the attention list can ask
/// under the hub lock.
pub fn rotation_stopped(w: &Worker) -> Option<String> {
    w.remote.rotation_note.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Like [`rotation_stopped`], paired with when this condition was first seen
/// (stable across reads while the note stays the same, cleared when it clears).
pub fn rotation_stopped_since(w: &Worker, now: &str) -> Option<(String, String)> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static SEEN: OnceLock<Mutex<HashMap<WorkerId, (String, String)>>> = OnceLock::new();
    let seen = SEEN.get_or_init(Default::default);
    let mut map = seen.lock().unwrap_or_else(|e| e.into_inner());
    match rotation_stopped(w) {
        Some(why) => {
            let at = match map.get(&w.worker) {
                Some((prev, at)) if *prev == why => at.clone(),
                _ => {
                    map.insert(w.worker, (why.clone(), now.to_string()));
                    now.to_string()
                }
            };
            Some((why, at))
        }
        None => {
            map.remove(&w.worker);
            None
        }
    }
}

/// `GET /api/v1/worker/status` and `GET /api/v1/worker/mode`: this hub's worker status & mode.
pub fn routes() -> Router<crate::hub::Shared> {
    Router::new().route("/api/v1/worker/status", get(status_route)).route("/api/v1/worker/mode", get(mode_route))
}

async fn mode_route(State(shared): State<crate::hub::Shared>) -> Response {
    let uptime_secs = shared.lock().started.elapsed().as_secs();
    axum::Json(json!({
        "mode": "hub",
        "version": env!("CARGO_PKG_VERSION"),
        "commit": env!("WH_COMMIT"),
        "branch": env!("WH_BRANCH"),
        "pid": std::process::id(),
        "uptime_secs": uptime_secs,
    }))
    .into_response()
}

async fn status_route(State(shared): State<crate::hub::Shared>) -> Response {
    use crate::execution::codes::ErrorCode;
    let fail = |code: ErrorCode, msg: String| {
        let e = crate::control::accept::api_error(code, msg);
        (StatusCode::from_u16(code.status()).unwrap_or(StatusCode::SERVICE_UNAVAILABLE), axum::Json(json!({ "error": e }))).into_response()
    };
    let Some(w) = shared.lock().runs.worker.clone().or_else(super::installed) else {
        return fail(ErrorCode::NotFound, "This hub runs no worker.".into());
    };
    match tokio::task::spawn_blocking(move || status(&w)).await {
        Ok(Ok(s)) => axum::Json(s).into_response(),
        Ok(Err(e)) => fail(ErrorCode::Unavailable, format!("The worker's status didn't read: {e:#}.")),
        Err(e) => fail(ErrorCode::Unavailable, format!("The worker's status didn't read: {e}.")),
    }
}

#[cfg(test)]
mod tests;
