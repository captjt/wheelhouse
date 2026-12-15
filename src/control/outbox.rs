//! V19 producer-side outbox handling (docs/fleet-v2.md §28.1, §31 V19, r1-Open1):
//!
//! - When `control::store::outbox_push` refuses with
//!   [`OutboxError::UnsupportedFeature`], callers can defer cleanly instead of
//!   failing the pass.
//! - When a worker rolls back and `Register` supersedes pending minor-1 rows
//!   (`superseded = 'feature'`, keeping the original command in
//!   `superseded_body`), `Register` calls [`requeue_superseded`] whenever a
//!   worker's negotiated features grow, re-queueing each still-live command
//!   once its feature is negotiated again and clearing the superseded marker
//!   via `clear_superseded_outbox`.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};

use crate::control::lineages;
use crate::control::store::{self as cs, OutboxError};
use crate::execution::ids::{AttemptRef, WorkerId};
use crate::execution::state::AttemptPhase;
use crate::execution::views::LineageState;
use crate::execution::wire::{Command, Lane, WireCommand};

/// Outcome of [`try_push`].
#[derive(Clone, Debug)]
pub enum PushOutcome {
    /// Queued in `exec_outbox`.
    Queued(Box<WireCommand>),
    /// Principal's negotiated features omit the required feature (V19).
    Deferred { principal: String, feature: &'static str },
}

/// Queue a command via `control::store::outbox_push`, returning
/// [`PushOutcome::Deferred`] instead of an error when the principal does not
/// currently negotiate the command's required feature (V19).
pub fn try_push(c: &Connection, principal: &str, lane: Lane, attempt: Option<AttemptRef>, expected_revision: Option<u64>, body: Command, at: &str) -> Result<PushOutcome> {
    match cs::outbox_push(c, principal, lane, attempt, expected_revision, body, at) {
        Ok(cmd) => Ok(PushOutcome::Queued(Box::new(cmd))),
        Err(OutboxError::UnsupportedFeature { principal, feature }) => Ok(PushOutcome::Deferred { principal, feature }),
        Err(OutboxError::Db(e)) => Err(e),
    }
}

/// Counts from one V19 re-queue pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RequeueStats {
    pub requeued: usize,
    pub still_waiting: usize,
    pub dropped_ended: usize,
}

/// Inspect every `superseded = 'feature'` outbox row for `principal` via
/// `control::store::outbox_superseded`:
///
/// - Per-command liveness rules:
///   - `Prepare`: live only while its attempt is still `Reserved` on this worker.
///   - `Activate`: live only while its attempt is live on this worker and its
///     activation is still `issued` (or absent).
///   - `Finish` and `Refresh`: live only while their attempt is live on this worker.
///   - `ReleaseLineage`: always live.
///   - `RunChecks`: live only while its lineage is `Live` on this worker at the
///     same generation.
///   - Any other command: live while its attempt (if any) is live on this worker.
/// - Rows that are no longer live have their superseded marker cleared without
///   re-queueing.
/// - Still-live commands are re-queued via `outbox_push` with their original
///   `lane` and `expected_revision` once `principal`'s negotiated features cover
///   them again, and cleared via `clear_superseded_outbox` after a successful
///   push so no row is re-queued twice.
/// - Commands whose feature is still absent are skipped and left marked.
pub fn requeue_superseded(c: &Connection, principal: &str, at: &str) -> Result<RequeueStats> {
    let worker = principal.strip_prefix("worker:").and_then(|h| WorkerId::parse(h).ok());
    let rows = cs::outbox_superseded(c, principal, cs::SUPERSEDED_FEATURE)?;
    let mut stats = RequeueStats::default();
    let still_live = |a: AttemptRef| -> Result<bool> { Ok(worker.is_some() && cs::attempt(c, a)?.is_some_and(|x| x.worker_id == worker && x.phase != AttemptPhase::Ended)) };
    for row in rows {
        let orig = row.original;
        let live = match &orig.body {
            Command::Prepare(p) => worker.is_some() && cs::attempt(c, p.attempt)?.is_some_and(|x| x.worker_id == worker && x.phase == AttemptPhase::Reserved),
            Command::Activate(act) => {
                let not_done = c
                    .query_row("SELECT state FROM exec_activations WHERE activation_id = ?1", [act.activation.hex()], |r| r.get::<_, String>(0))
                    .optional()?
                    .is_none_or(|s| s == "issued");
                still_live(act.attempt)? && not_done
            }
            Command::Finish(f) => still_live(f.attempt)?,
            Command::Refresh(rf) => still_live(rf.attempt)?,
            Command::ReleaseLineage(_) => true,
            Command::RunChecks(rc) => {
                worker.is_some() && lineages::get(c, &rc.lineage)?.is_some_and(|l| l.state == LineageState::Live && l.worker_id == worker && l.generation == rc.generation)
            }
            _ => orig.attempt.map_or(Ok(true), still_live)?,
        };
        if !live {
            cs::clear_superseded_outbox(c, principal, row.cmd_seq)?;
            stats.dropped_ended += 1;
            continue;
        }
        match cs::outbox_push(c, principal, orig.lane, orig.attempt, orig.expected_revision, orig.body, at) {
            Ok(_) => {
                cs::clear_superseded_outbox(c, principal, row.cmd_seq)?;
                stats.requeued += 1;
            }
            Err(OutboxError::UnsupportedFeature { .. }) => {
                stats.still_waiting += 1;
            }
            Err(OutboxError::Db(e)) => return Err(e),
        }
    }
    Ok(stats)
}

/// Run [`requeue_superseded`] across every principal that currently has
/// `superseded = 'feature'` rows in `exec_outbox`.
pub fn requeue_all(c: &Connection, at: &str) -> Result<RequeueStats> {
    let mut st = c.prepare("SELECT DISTINCT principal FROM exec_outbox WHERE superseded = ?1 AND superseded_body IS NOT NULL ORDER BY principal")?;
    let principals: Vec<String> = st.query_map([cs::SUPERSEDED_FEATURE], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    let mut total = RequeueStats::default();
    for p in principals {
        let s = requeue_superseded(c, &p, at)?;
        total.requeued += s.requeued;
        total.still_waiting += s.still_waiting;
        total.dropped_ended += s.dropped_ended;
    }
    Ok(total)
}
