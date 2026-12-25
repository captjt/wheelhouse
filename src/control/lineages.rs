//! Writable workspace lineages and their handoff from one home worker to
//! another.
//!
//! States: `live` -> `moving` -> `live` (A5) or `parked` (failed restore);
//! `live` -> `parked` (step 2 finds no current-generation checkpoint);
//! `parked` -> `live` (old home returns, ONLY when parked by step 2 where
//! `worker_id` stayed set); `parked` -> `moving` (owner `move` with
//! `accept_loss`, or `restore_from_branch`); any active state -> `ended`.

#![allow(clippy::result_large_err)]

use anyhow::{Context, Result, anyhow};
use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get as route_get, post};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::accept::api_error;
use super::bundles::{self, Settings as BundleSettings};
use super::checkpoints;
use super::record_outbox::{self, RunEntry};
use super::store::{self as cs, OutboxError};
use super::views;
use crate::clock::Clock;
use crate::execution::codes::{ApiError, ErrorCode, ReasonCode};
use crate::execution::ids::{AttemptRef, CommandId, Digest, GitOid, Id128, OfferId, RunId, WorkerId};
use crate::execution::spec::{IsolationMode, WorkspaceSpec};
use crate::execution::views::{LineageState, LineageView};
use crate::execution::wire::{self, Command, Lane};
use crate::execution::workspace::{Checkpoint, ExcludeWhy, Excluded};
use crate::hub::{Core, Shared, Who};

/// One row of `exec_lineages`.
#[derive(Clone, Debug)]
pub struct LineageRow {
    pub lineage: String,
    pub repo: String,
    pub docket: String,
    pub worker_id: Option<WorkerId>,
    pub prev_worker: Option<WorkerId>,
    pub generation: u32,
    pub checkpoint: Option<Digest>,
    pub last_writer: Option<AttemptRef>,
    pub writer_seq: u64,
    pub state: LineageState,
    pub reason: Option<ReasonCode>,
    pub revision: u64,
    pub created_at: String,
    pub updated_at: String,
}

/// Read a lineage row by name.
pub fn get(c: &Connection, lineage: &str) -> Result<Option<LineageRow>> {
    type Raw = (String, String, String, Option<String>, Option<String>, u32, Option<String>, Option<String>, Option<u32>, i64, String, Option<String>, i64, String, String);
    let raw: Option<Raw> = c
        .query_row(
            "SELECT lineage, repo, docket, worker_id, prev_worker, generation, checkpoint, last_writer_run, last_writer_n, writer_seq, state, reason, revision, created_at, updated_at
             FROM exec_lineages WHERE lineage = ?1",
            [lineage],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                    r.get(9)?,
                    r.get(10)?,
                    r.get(11)?,
                    r.get(12)?,
                    r.get(13)?,
                    r.get(14)?,
                ))
            },
        )
        .optional()?;
    let Some((lineage, repo, docket, worker_id, prev_worker, generation, checkpoint, lw_run, lw_n, writer_seq, state, reason, revision, created_at, updated_at)) = raw else {
        return Ok(None);
    };
    let last_writer = match (lw_run.as_deref(), lw_n) {
        (Some(r), Some(n)) => Some(AttemptRef { run: RunId::parse(r).map_err(|e| anyhow!("{e}"))?, n }),
        _ => None,
    };
    Ok(Some(LineageRow {
        lineage,
        repo,
        docket,
        worker_id: worker_id.as_deref().map(WorkerId::parse).transpose().map_err(|e| anyhow!("{e}"))?,
        prev_worker: prev_worker.as_deref().map(WorkerId::parse).transpose().map_err(|e| anyhow!("{e}"))?,
        generation,
        checkpoint: checkpoint.as_deref().map(Digest::parse).transpose().map_err(|e| anyhow!("{e}"))?,
        last_writer,
        writer_seq: writer_seq.max(0) as u64,
        state: cs::parse(&state)?,
        reason: reason.as_deref().and_then(|s| cs::parse(s).ok()),
        revision: revision.max(0) as u64,
        created_at,
        updated_at,
    }))
}

/// Extract the lineage name from a writable `WorkspaceSpec`.
pub fn lineage_name(ws: &WorkspaceSpec, run: RunId) -> Option<String> {
    match ws {
        WorkspaceSpec::Git { mode: IsolationMode::Writable, lineage, .. } => Some(lineage.clone().unwrap_or_else(|| run.hex())),
        _ => None,
    }
}

/// Extract the lineage name from a writable `workspace_key` (`git:<repo>:writable:<lineage>`).
pub fn lineage_from_key(key: &str) -> Option<&str> {
    key.split_once(":writable:").map(|(_, l)| l)
}

/// Ensure an `exec_lineages` row exists when a writable run is accepted.
pub fn ensure_in_tx(c: &Connection, ws: &WorkspaceSpec, docket: &str, run: RunId, at: &str) -> Result<()> {
    let WorkspaceSpec::Git { repo, mode: IsolationMode::Writable, .. } = ws else { return Ok(()) };
    let Some(name) = lineage_name(ws, run) else { return Ok(()) };
    c.execute(
        "INSERT OR IGNORE INTO exec_lineages (lineage, repo, docket, worker_id, prev_worker, generation, state, revision, created_at, updated_at)
         VALUES (?1, ?2, ?3, NULL, NULL, 1, 'live', 1, ?4, ?4)",
        params![name, repo, docket, at],
    )?;
    Ok(())
}

/// Whether any attempt on `git:<repo>:writable:<lineage>` is active or held (step 1 of a move).
pub fn is_busy(c: &Connection, repo: &str, lineage: &str) -> Result<bool> {
    let key = format!("git:{repo}:writable:{lineage}");
    Ok(c.query_row("SELECT EXISTS (SELECT 1 FROM exec_attempts WHERE workspace_key = ?1 AND (phase <> 'ended' OR held = 1))", [key], |r| r.get(0))?)
}

/// Stamp `exec_lineages.writer_seq` and `exec_attempts.lineage_seq` at A5.
/// Also finishes a restore (`moving -> live`, setting `worker_id`, clearing `prev_worker` and `reason`),
/// or sets the initial home `worker_id` on the first A5.
pub fn on_a5(c: &Connection, lineage: &str, worker: WorkerId, attempt: AttemptRef, restoring: bool, at: &str) -> Result<u64> {
    let Some(row) = get(c, lineage)? else { return Ok(0) };
    // Never revive or stamp an ended lineage.
    if row.state == LineageState::Ended {
        return Ok(0);
    }
    let seq = row.writer_seq + 1;
    c.execute("UPDATE exec_attempts SET lineage_seq = ?3 WHERE run_id = ?1 AND n = ?2", params![attempt.run.hex(), attempt.n, seq as i64])?;
    if restoring && row.state == LineageState::Moving {
        c.execute(
            "UPDATE exec_lineages SET writer_seq = ?2, worker_id = ?3, prev_worker = NULL, state = 'live', reason = NULL, revision = revision + 1, updated_at = ?4 WHERE lineage = ?1 AND state = 'moving'",
            params![lineage, seq as i64, worker.hex(), at],
        )?;
    } else if row.state == LineageState::Live && row.worker_id.is_none() {
        c.execute(
            "UPDATE exec_lineages SET writer_seq = ?2, worker_id = ?3, revision = revision + 1, updated_at = ?4 WHERE lineage = ?1 AND state = 'live'",
            params![lineage, seq as i64, worker.hex(), at],
        )?;
    } else {
        c.execute("UPDATE exec_lineages SET writer_seq = ?2, updated_at = ?3 WHERE lineage = ?1 AND state <> 'ended'", params![lineage, seq as i64, at])?;
    }
    Ok(seq)
}

/// Update `exec_lineages.last_writer` at A11 or A23a.
pub fn on_a11(c: &Connection, lineage: &str, attempt: AttemptRef, at: &str) -> Result<()> {
    let Some(row) = get(c, lineage)? else { return Ok(()) };
    if row.state == LineageState::Ended {
        return Ok(());
    }
    let my_seq: Option<i64> =
        c.query_row("SELECT lineage_seq FROM exec_attempts WHERE run_id = ?1 AND n = ?2", params![attempt.run.hex(), attempt.n], |r| r.get(0)).optional()?.flatten();
    let lw_seq: Option<i64> = match row.last_writer {
        Some(lw) => c.query_row("SELECT lineage_seq FROM exec_attempts WHERE run_id = ?1 AND n = ?2", params![lw.run.hex(), lw.n], |r| r.get(0)).optional()?.flatten(),
        None => None,
    };
    if row.last_writer.is_none() || my_seq >= lw_seq {
        c.execute(
            "UPDATE exec_lineages SET last_writer_run = ?2, last_writer_n = ?3, revision = revision + 1, updated_at = ?4 WHERE lineage = ?1",
            params![lineage, attempt.run.hex(), attempt.n, at],
        )?;
    }
    Ok(())
}

/// Park a `moving` lineage when its restore fails (`checkpoint_mismatch` or `checkpoint_incomplete`).
/// Leaves `worker_id = NULL` and keeps the bumped `generation` so the old home's return revives nothing.
pub fn on_restore_failed(c: &Connection, lineage: &str, reason: ReasonCode, at: &str) -> Result<bool> {
    let n = c.execute(
        "UPDATE exec_lineages SET state = 'parked', reason = ?2, worker_id = NULL, revision = revision + 1, updated_at = ?3 WHERE lineage = ?1 AND state = 'moving'",
        params![lineage, cs::word(&reason), at],
    )?;
    Ok(n > 0)
}

/// When `worker` registers again, revive any lineage parked by step 2 whose home
/// is still `worker` (`worker_id = worker`, generation never moved). A lineage
/// parked after a failed restore has `worker_id IS NULL` and is NEVER revived.
pub fn on_worker_registered(c: &Connection, worker: WorkerId, at: &str) -> Result<usize> {
    Ok(c.execute(
        "UPDATE exec_lineages SET state = 'live', reason = NULL, revision = revision + 1, updated_at = ?2 WHERE state = 'parked' AND worker_id = ?1",
        params![worker.hex(), at],
    )?)
}

/// End a lineage when its Build finishes or is discarded (`live`, `moving`, or `parked` -> `ended`).
/// Queues `ReleaseLineage { lineage, generation }` to its home worker if any.
pub fn end(core: &mut Core, lineage: &str) -> Result<bool> {
    let at = core.clock.wall();
    let (ended, outbox) = core.store.write(|tx| {
        let c = tx.conn();
        let Some(row) = get(c, lineage)? else { return Ok((false, false)) };
        if row.state == LineageState::Ended {
            return Ok((false, false));
        }
        c.execute("UPDATE exec_lineages SET state = 'ended', reason = NULL, revision = revision + 1, updated_at = ?2 WHERE lineage = ?1", params![lineage, at])?;
        let mut pushed = false;
        if let Some(w) = row.worker_id {
            pushed = queue_release_lineage(c, w, lineage, row.generation, &at)?;
        }
        Ok((true, pushed))
    })?;
    if outbox {
        core.runs.outbox.notify_waiters();
    }
    Ok(ended)
}

/// Queue `ReleaseLineage { lineage, generation }` on the control lane, handling
/// `OutboxError::UnsupportedFeature` without failing the transaction.
pub(crate) fn queue_release_lineage(c: &Connection, worker: WorkerId, lineage: &str, generation: u32, at: &str) -> Result<bool> {
    let principal = cs::worker_principal(worker);
    let body = Command::ReleaseLineage(wire::ReleaseLineage { lineage: lineage.to_string(), generation });
    match cs::outbox_push(c, &principal, Lane::Control, None, None, body, at) {
        Ok(_) => Ok(true),
        Err(OutboxError::UnsupportedFeature { feature, .. }) => {
            say!("lineages: {} lacks {feature}; ReleaseLineage({lineage} g{generation}) deferred", worker.short());
            Ok(false)
        }
        Err(OutboxError::Db(e)) => Err(e),
    }
}

/// Rewrite any pending `RunChecks` for `(lineage, old_gen)` on `worker` in place
/// as a minor-0 no-op `ReleaseOffer` so `cmd_seq` stays contiguous (step 4 of a move).
fn void_pending_checks(c: &Connection, worker: WorkerId, lineage: &str, generation: u32) -> Result<usize> {
    let principal = cs::worker_principal(worker);
    let mut st = c.prepare("SELECT cmd_seq, body FROM exec_outbox WHERE principal = ?1 AND state = 'pending' AND body LIKE '%\"type\":\"run_checks\"%' ORDER BY cmd_seq")?;
    let rows: Vec<(i64, String)> = st.query_map([&principal], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut count = 0usize;
    for (seq, body) in rows {
        let Ok(mut wc) = serde_json::from_str::<wire::WireCommand>(&body) else { continue };
        let matches = matches!(&wc.body, Command::RunChecks(rc) if rc.lineage == lineage && rc.generation == generation);
        if !matches {
            continue;
        }
        wc.body = Command::ReleaseOffer(wire::ReleaseOffer { offer: OfferId(Id128::from_bytes([0; 16])), attempt: AttemptRef { run: RunId(Id128::from_bytes([0; 16])), n: 0 } });
        c.execute("UPDATE exec_outbox SET body = ?3 WHERE principal = ?1 AND cmd_seq = ?2 AND state = 'pending'", params![principal, seq, serde_json::to_string(&wc)?])?;
        count += 1;
    }
    Ok(count)
}

// ---- Move preview, move, restore_from_branch, auto_move ---------------------------------

/// Reply body of `preview_move`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PreviewMove {
    pub checkpoint: Digest,
    pub tip: GitOid,
    pub excluded: Vec<Excluded>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lost_attempt: Option<AttemptRef>,
    pub expected_checkpoint: Digest,
}

/// Explicit loss acknowledgement for `move` or `restore_from_branch`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptLoss {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<Digest>,
    pub lost_attempt: AttemptRef,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MoveReq {
    #[serde(default)]
    pub to: Option<WorkerId>,
    #[serde(default)]
    pub expected_checkpoint: Option<Digest>,
    #[serde(default)]
    pub accept_loss: Option<AcceptLoss>,
    #[serde(default)]
    pub expected_revision: Option<u64>,
    #[serde(default)]
    pub reason: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RestoreBranchReq {
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub accept_loss: Option<AcceptLoss>,
    #[serde(default)]
    pub expected_revision: Option<u64>,
    #[serde(default)]
    pub reason: String,
}

/// Check if `exec_lineages.checkpoint` is a verified checkpoint of `row.generation`
/// created by `row.last_writer` (step 2 of a move).
fn current_checkpoint_ok(c: &Connection, row: &LineageRow) -> Result<Option<Digest>> {
    let Some(cp_d) = &row.checkpoint else { return Ok(None) };
    let found: Option<(u32, String, u32, String)> = c
        .query_row("SELECT generation, run_id, n, state FROM exec_checkpoints WHERE digest = ?1 AND lineage = ?2", params![cp_d.as_str(), row.lineage], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .optional()?;
    let Some((cp_gen, run_s, n, state)) = found else { return Ok(None) };
    if state != "verified" || cp_gen != row.generation {
        return Ok(None);
    }
    let creator = RunId::parse(&run_s).ok().map(|run| AttemptRef { run, n });
    if row.last_writer.is_some() && creator != row.last_writer {
        return Ok(None);
    }
    Ok(Some(cp_d.clone()))
}

/// Newest verified checkpoint for `lineage`, ordered by creator's `lineage_seq` then `at`.
fn newest_verified_checkpoint(c: &Connection, lineage: &str) -> Result<Option<Digest>> {
    let d: Option<String> = c
        .query_row(
            "SELECT c.digest FROM exec_checkpoints c
             LEFT JOIN exec_attempts a ON a.run_id = c.run_id AND a.n = c.n
             WHERE c.lineage = ?1 AND c.state = 'verified'
             ORDER BY COALESCE(a.lineage_seq, 0) DESC, c.at DESC, c.digest DESC LIMIT 1",
            [lineage],
            |r| r.get(0),
        )
        .optional()?;
    Ok(d.and_then(|s| Digest::parse(&s).ok()))
}

fn load_checkpoint_manifest(c: &Connection, d: &Digest) -> Result<Option<Checkpoint>> {
    let raw: Option<Vec<u8>> = c.query_row("SELECT bytes FROM blobs WHERE digest = ?1", [d.hex()], |r| r.get(0)).optional()?;
    Ok(raw.and_then(|b| serde_json::from_slice::<Checkpoint>(&b).ok()))
}

/// Preview moving `lineage`. Writes nothing.
pub fn preview_move(core: &Core, lineage: &str, to: Option<WorkerId>) -> std::result::Result<PreviewMove, ApiError> {
    if to.is_some() {
        return Err(api_error(ErrorCode::InvalidSpec, "Moving a lineage takes no target: Wheelhouse places its next builder run itself. Omit `to`."));
    }
    let c = core.store.conn();
    let row = get(c, lineage)
        .map_err(|e| api_error(ErrorCode::Unavailable, format!("{e:#}")))?
        .ok_or_else(|| api_error(ErrorCode::NotFound, format!("There's no lineage {lineage}.")))?;
    if row.state == LineageState::Ended {
        return Err(api_error(ErrorCode::InvalidState, format!("Lineage {lineage} has already ended.")));
    }
    if is_busy(c, &row.repo, lineage).map_err(|e| api_error(ErrorCode::Unavailable, format!("{e:#}")))? {
        return Err(api_error(ErrorCode::InvalidState, format!("lineage_busy: an attempt still holds {lineage}.")));
    }
    let (cp_d, lost_attempt) = match current_checkpoint_ok(c, &row).map_err(|e| api_error(ErrorCode::Unavailable, format!("{e:#}")))? {
        Some(d) => (d, None),
        None => match newest_verified_checkpoint(c, lineage).map_err(|e| api_error(ErrorCode::Unavailable, format!("{e:#}")))? {
            Some(d) => (d, row.last_writer),
            None => return Err(api_error(ErrorCode::InvalidState, format!("checkpoint_incomplete: {lineage} has no verified checkpoint to move."))),
        },
    };
    let manifest = load_checkpoint_manifest(c, &cp_d)
        .map_err(|e| api_error(ErrorCode::Unavailable, format!("{e:#}")))?
        .ok_or_else(|| api_error(ErrorCode::InvalidState, format!("checkpoint_incomplete: checkpoint manifest {cp_d} is missing.")))?;
    Ok(PreviewMove { checkpoint: cp_d.clone(), tip: manifest.tip, excluded: manifest.excluded, lost_attempt, expected_checkpoint: cp_d })
}

struct OwnerCmd<'a> {
    command_id: CommandId,
    subject: &'a str,
    body_digest: &'a Digest,
}

struct BranchCommit<'a> {
    cp_bytes: &'a [u8],
    bundle_bytes: &'a [u8],
}

enum CommitOutcome {
    Applied(Box<LineageView>),
    Replayed(String),
}

/// Move `lineage` to a new home, in a move's four steps.
pub fn move_lineage(core: &mut Core, lineage: &str, req: &MoveReq) -> std::result::Result<LineageView, ApiError> {
    match move_lineage_inner(core, lineage, req, None)? {
        CommitOutcome::Applied(v) => Ok(*v),
        CommitOutcome::Replayed(s) => serde_json::from_str(&s).map_err(|e| api_error(ErrorCode::Unavailable, format!("replayed lineage view: {e}"))),
    }
}

fn move_lineage_inner(core: &mut Core, lineage: &str, req: &MoveReq, owner_cmd: Option<OwnerCmd<'_>>) -> std::result::Result<CommitOutcome, ApiError> {
    if req.to.is_some() {
        return Err(api_error(ErrorCode::InvalidSpec, "Moving a lineage takes no target: Wheelhouse places its next builder run itself. Omit `to`."));
    }
    let at = core.clock.wall();
    let (row, cp_d, manifest, lost_attempt) = {
        let c = core.store.conn();
        let row = get(c, lineage)
            .map_err(|e| api_error(ErrorCode::Unavailable, format!("{e:#}")))?
            .ok_or_else(|| api_error(ErrorCode::NotFound, format!("There's no lineage {lineage}.")))?;
        if let Some(want) = req.expected_revision
            && want != row.revision
        {
            let mut e = api_error(ErrorCode::StaleRevision, format!("Lineage {lineage} changed since revision {want}."));
            e.revision = Some(row.revision);
            return Err(e);
        }
        if !matches!(row.state, LineageState::Live | LineageState::Parked) {
            return Err(api_error(ErrorCode::InvalidState, format!("Lineage {lineage} cannot be moved from state {}.", cs::word(&row.state))));
        }
        // Step 1: old writer has stopped.
        if is_busy(c, &row.repo, lineage).map_err(|e| api_error(ErrorCode::Unavailable, format!("{e:#}")))? {
            return Err(api_error(ErrorCode::InvalidState, format!("lineage_busy: an active or held attempt still owns {lineage}.")));
        }
        // Step 2: last writer's checkpoint is verified, or owner explicitly accepts loss of `last_writer`.
        let ok_cp = current_checkpoint_ok(c, &row).map_err(|e| api_error(ErrorCode::Unavailable, format!("{e:#}")))?;
        let (chosen, lost) = match ok_cp {
            Some(d) => (d, None),
            None => match &req.accept_loss {
                Some(loss) => {
                    if let Some(lw) = row.last_writer
                        && loss.lost_attempt != lw
                    {
                        return Err(api_error(ErrorCode::InvalidSpec, format!("accept_loss.lost_attempt must name the lineage's last writer ({lw}).")));
                    }
                    let chosen = match &loss.checkpoint {
                        Some(d) => {
                            let ok: bool = c
                                .query_row(
                                    "SELECT EXISTS (SELECT 1 FROM exec_checkpoints WHERE digest = ?1 AND lineage = ?2 AND state = 'verified')",
                                    params![d.as_str(), lineage],
                                    |r| r.get(0),
                                )
                                .unwrap_or(false);
                            if !ok {
                                return Err(api_error(ErrorCode::InvalidState, format!("checkpoint_incomplete: {d} isn't a verified checkpoint of {lineage}.")));
                            }
                            d.clone()
                        }
                        None => newest_verified_checkpoint(c, lineage)
                            .map_err(|e| api_error(ErrorCode::Unavailable, format!("{e:#}")))?
                            .ok_or_else(|| api_error(ErrorCode::InvalidState, format!("checkpoint_incomplete: {lineage} has no verified checkpoint.")))?,
                    };
                    (chosen, Some(loss.lost_attempt))
                }
                None => {
                    // Step 2: park the lineage (keeping worker_id and generation) and refuse without accept_loss.
                    let _ = core.store.write(|tx| {
                        tx.conn().execute(
                            "UPDATE exec_lineages SET state = 'parked', reason = 'checkpoint_incomplete', revision = revision + 1, updated_at = ?2
                             WHERE lineage = ?1 AND state = 'live'",
                            params![lineage, at],
                        )?;
                        Ok(())
                    });
                    return Err(api_error(
                        ErrorCode::InvalidState,
                        format!("checkpoint_incomplete: {lineage}'s last writer has no verified checkpoint; move with accept_loss or restore_from_branch."),
                    ));
                }
            },
        };
        // Step 3: `expected_checkpoint` from `preview_move` is required.
        let want_cp =
            req.expected_checkpoint.as_ref().ok_or_else(|| api_error(ErrorCode::InvalidSpec, format!("Moving {lineage} requires expected_checkpoint from preview_move.")))?;
        let latest_known =
            current_checkpoint_ok(c, &row).map_err(|e| api_error(ErrorCode::Unavailable, format!("{e:#}")))?.or_else(|| newest_verified_checkpoint(c, lineage).ok().flatten());
        if latest_known.as_ref() != Some(want_cp) && *want_cp != chosen {
            let mut e = api_error(ErrorCode::StaleRevision, format!("Lineage {lineage}'s checkpoint moved since your preview."));
            e.revision = Some(row.revision);
            return Err(e);
        }
        let manifest = load_checkpoint_manifest(c, &chosen)
            .map_err(|e| api_error(ErrorCode::Unavailable, format!("{e:#}")))?
            .ok_or_else(|| api_error(ErrorCode::InvalidState, format!("checkpoint_incomplete: checkpoint manifest {chosen} is missing.")))?;
        (row, chosen, manifest, lost)
    };

    commit_move(core, &row, &[LineageState::Live, LineageState::Parked], &cp_d, &manifest, lost_attempt, None, None, owner_cmd, &at)
}

#[allow(clippy::too_many_arguments)]
fn commit_move(
    core: &mut Core,
    row: &LineageRow,
    allowed_states: &[LineageState],
    cp_d: &Digest,
    manifest: &Checkpoint,
    lost_attempt: Option<AttemptRef>,
    from_branch: Option<&str>,
    branch_commit: Option<BranchCommit<'_>>,
    owner_cmd: Option<OwnerCmd<'_>>,
    at: &str,
) -> std::result::Result<CommitOutcome, ApiError> {
    let excluded_paths: Vec<String> = manifest.excluded.iter().map(|e| e.path.clone()).collect();
    let mut api_err: Option<ApiError> = None;
    let res = core.commit(&[Who::Hub], |tx, s| {
        let c = tx.conn();
        // 1. Deduplicate owner commands atomically inside the commit transaction.
        if let Some(oc) = &owner_cmd {
            let existing: Option<(String, String, String)> = c
                .query_row("SELECT subject, digest, response FROM exec_owner_commands WHERE principal = 'owner' AND command_id = ?1", [oc.command_id.hex()], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .optional()?;
            if let Some((old_sub, old_d, resp)) = existing {
                if old_sub == oc.subject && old_d == oc.body_digest.as_str() {
                    return Ok(CommitOutcome::Replayed(resp));
                }
                api_err = Some(api_error(ErrorCode::RequestConflict, "That command_id was already used with a different body."));
                return Err(anyhow!("owner command conflict"));
            }
        }
        // 2. Re-check revision, allowed state, and busy status inside the transaction.
        let Some(current) = get(c, &row.lineage)? else {
            api_err = Some(api_error(ErrorCode::NotFound, format!("There's no lineage {}.", row.lineage)));
            return Err(anyhow!("lineage missing"));
        };
        if current.revision != row.revision {
            let mut e = api_error(ErrorCode::StaleRevision, format!("Lineage {} changed since revision {}.", row.lineage, row.revision));
            e.revision = Some(current.revision);
            api_err = Some(e);
            return Err(anyhow!("lineage stale revision"));
        }
        if !allowed_states.contains(&current.state) {
            api_err = Some(api_error(ErrorCode::InvalidState, format!("Lineage {} is {} and cannot run this command.", row.lineage, cs::word(&current.state))));
            return Err(anyhow!("lineage invalid state"));
        }
        if is_busy(c, &current.repo, &current.lineage)? {
            api_err = Some(api_error(ErrorCode::InvalidState, format!("lineage_busy: an active or held attempt still owns {}.", row.lineage)));
            return Err(anyhow!("lineage busy"));
        }
        // 3. Persist branch checkpoint blobs + row atomically when restoring from a branch.
        if let Some(bc) = &branch_commit {
            tx.put_blob(manifest.bundle.digest.hex(), bc.bundle_bytes, at)?;
            tx.put_blob(cp_d.hex(), bc.cp_bytes, at)?;
            tx.conn().execute(
                "INSERT OR IGNORE INTO exec_checkpoints (digest, lineage, generation, run_id, n, worker_id, tip, tree, files, state, reason, at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, 'verified', NULL, ?9)",
                params![cp_d.as_str(), manifest.lineage, manifest.generation, manifest.creator.run.hex(), manifest.creator.n, manifest.worker.hex(), manifest.tip.as_str(), manifest.tree.as_str(), at],
            )?;
        }
        let c = tx.conn();
        let old_gen = current.generation;
        let new_gen = old_gen + 1;
        let old_home = current.worker_id;
        let prev_worker = old_home.or(current.prev_worker);
        let from_label = match prev_worker {
            Some(w) => cs::worker(c, w)?.map(|r| r.label).unwrap_or_else(|| w.short()),
            None => String::new(),
        };
        c.execute(
            "UPDATE exec_lineages SET worker_id = NULL, prev_worker = ?2, generation = ?3, checkpoint = ?4, state = 'moving', reason = NULL, revision = revision + 1, updated_at = ?5
             WHERE lineage = ?1",
            params![current.lineage, prev_worker.map(|w| w.hex()), new_gen, cp_d.as_str(), at],
        )?;
        let mut data = json!({
            "what": "lineage",
            "v": 1,
            "event": "moved",
            "lineage": current.lineage,
            "from": from_label,
            "generation": new_gen,
            "checkpoint": cp_d.as_str(),
            "excluded": excluded_paths,
        });
        if let Some(b) = from_branch {
            data["from_branch"] = Value::String(b.to_string());
        }
        if let Some(lost) = lost_attempt {
            data["lost_attempt"] = json!({ "run": lost.run.hex(), "n": lost.n });
        }
        if tx.state(&current.docket)?.is_some() {
            let run_id = current.last_writer.map(|a| a.run).unwrap_or(RunId(Id128::from_bytes([0; 16])));
            record_outbox::write(tx, s, RunEntry { docket: &current.docket, kind: "observed", body: None, data, blobs: Vec::new(), run: run_id, n: None })?;
        }
        if let Some(w) = old_home {
            queue_release_lineage(tx.conn(), w, &current.lineage, old_gen, at)?;
            void_pending_checks(tx.conn(), w, &current.lineage, old_gen)?;
        }
        let view = views::lineage_view(tx.conn(), &current.lineage)?.ok_or_else(|| anyhow!("lineage {} disappeared", current.lineage))?;
        if let Some(oc) = &owner_cmd {
            let resp_json = serde_json::to_string(&view)?;
            tx.conn().execute(
                "INSERT INTO exec_owner_commands (principal, command_id, subject, digest, response, created_at) VALUES ('owner', ?1, ?2, ?3, ?4, ?5)",
                params![oc.command_id.hex(), oc.subject, oc.body_digest.as_str(), resp_json, at],
            )?;
        }
        Ok(CommitOutcome::Applied(Box::new(view)))
    });
    let outcome = match res {
        Ok((o, _)) => o,
        Err(e) => {
            if let Some(ae) = api_err {
                return Err(ae);
            }
            return Err(api_error(ErrorCode::Unavailable, format!("moving lineage {}: {e:#}", row.lineage)));
        }
    };
    if matches!(outcome, CommitOutcome::Applied(_)) {
        // Kill point: the move committed, `Prepare` not sent yet.
        crate::fault::point("lineage.move");
        core.runs.outbox.notify_waiters();
        core.runs.wake();
    }
    Ok(outcome)
}

/// Restore a parked lineage from a remote branch tip on GitHub.
/// Fetches `refs/heads/<branch>` off the hub lock, creates a clean verified
/// checkpoint at its tip, and transitions the lineage to `moving` at `generation + 1`.
pub async fn restore_from_branch(shared: &Shared, lineage: &str, req: &RestoreBranchReq) -> std::result::Result<LineageView, ApiError> {
    let settings = bundles::current_settings();
    restore_from_branch_with(shared, &settings, lineage, req).await
}

/// `restore_from_branch` with explicit clone [`BundleSettings`].
pub async fn restore_from_branch_with(shared: &Shared, settings: &BundleSettings, lineage: &str, req: &RestoreBranchReq) -> std::result::Result<LineageView, ApiError> {
    match restore_from_branch_inner(shared, settings, lineage, req, None).await? {
        CommitOutcome::Applied(v) => Ok(*v),
        CommitOutcome::Replayed(s) => serde_json::from_str(&s).map_err(|e| api_error(ErrorCode::Unavailable, format!("replayed lineage view: {e}"))),
    }
}

async fn restore_from_branch_inner(
    shared: &Shared,
    settings: &BundleSettings,
    lineage: &str,
    req: &RestoreBranchReq,
    owner_cmd: Option<OwnerCmd<'_>>,
) -> std::result::Result<CommitOutcome, ApiError> {
    let (row, branch, lost_attempt, control_worker, at) = {
        let core = shared.lock();
        let c = core.store.conn();
        let row = get(c, lineage)
            .map_err(|e| api_error(ErrorCode::Unavailable, format!("{e:#}")))?
            .ok_or_else(|| api_error(ErrorCode::NotFound, format!("There's no lineage {lineage}.")))?;
        if let Some(want) = req.expected_revision
            && want != row.revision
        {
            let mut e = api_error(ErrorCode::StaleRevision, format!("Lineage {lineage} changed since revision {want}."));
            e.revision = Some(row.revision);
            return Err(e);
        }
        // `restore_from_branch` is only for a parked lineage.
        if row.state != LineageState::Parked {
            return Err(api_error(ErrorCode::InvalidState, format!("Lineage {lineage} must be parked to restore from a branch (currently {}).", cs::word(&row.state))));
        }
        if is_busy(c, &row.repo, lineage).map_err(|e| api_error(ErrorCode::Unavailable, format!("{e:#}")))? {
            return Err(api_error(ErrorCode::InvalidState, format!("lineage_busy: an attempt still holds {lineage}.")));
        }
        let loss = req.accept_loss.as_ref().ok_or_else(|| api_error(ErrorCode::InvalidSpec, "restore_from_branch requires accept_loss naming lost_attempt."))?;
        if let Some(lw) = row.last_writer
            && loss.lost_attempt != lw
        {
            return Err(api_error(ErrorCode::InvalidSpec, format!("accept_loss.lost_attempt must name the lineage's last writer ({lw}).")));
        }
        let branch = req.branch.clone().unwrap_or_else(|| format!("wh/{}", row.docket));
        let control_worker = cs::embedded_worker(c).ok().flatten().unwrap_or(WorkerId(Id128::from_bytes([0; 16])));
        (row, branch, loss.lost_attempt, control_worker, core.clock.wall())
    };

    let settings = settings.clone();
    let repo = row.repo.clone();
    let lineage_s = row.lineage.clone();
    let old_gen = row.generation;
    let branch_c = branch.clone();
    let at_c = at.clone();
    let creator = row.last_writer.unwrap_or(lost_attempt);

    // Off the lock: ls-remote without `clone_lock`, then fetch holding `clone_lock`,
    // both with network timeouts, then cut bundle & compute tree digest.
    let (cp, cp_bytes, bundle_bytes) = tokio::task::spawn_blocking(move || -> Result<_> {
        let clone = settings.resolve_clone(&repo).ok_or_else(|| anyhow!("control plane has no clone configured for {repo}"))?;
        let full_ref = if branch_c.starts_with("refs/heads/") { branch_c.clone() } else { format!("refs/heads/{branch_c}") };
        let ls = bundles::run_git_timeout(&settings.git, &settings.env, &clone, &["ls-remote", "origin", &full_ref], settings.network_timeout).context("ls-remote failed")?;
        let tip_hex = ls.lines().next().and_then(|l| l.split_whitespace().next()).ok_or_else(|| anyhow!("remote branch {full_ref} not found on origin"))?;
        let tip = GitOid::parse(tip_hex).map_err(|e| anyhow!("invalid remote tip {tip_hex:?}: {e}"))?;
        {
            let lock = bundles::clone_lock(&clone);
            let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
            bundles::run_git_timeout(
                &settings.git,
                &settings.env,
                &clone,
                &["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", "origin", tip.as_str()],
                settings.network_timeout,
            )
            .context("fetching remote branch tip")?;
        }
        checkpoints::make_branch_checkpoint(&settings, &lineage_s, old_gen, &repo, &tip, &tip, &full_ref, creator, control_worker, &at_c)
    })
    .await
    .map_err(|e| api_error(ErrorCode::Unavailable, format!("restore_from_branch task failed: {e}")))?
    .map_err(|e| api_error(ErrorCode::InvalidState, format!("restore_from_branch failed: {e:#}")))?;

    let cp_digest = Digest::of(&cp_bytes);
    let mut core = shared.lock();
    commit_move(
        &mut core,
        &row,
        &[LineageState::Parked],
        &cp_digest,
        &cp,
        Some(lost_attempt),
        Some(&branch),
        Some(BranchCommit { cp_bytes: &cp_bytes, bundle_bytes: &bundle_bytes }),
        owner_cmd,
        &at,
    )
}

/// Automatic move check run from `dispatch::drive`:
/// moves a `live` lineage automatically ONLY when:
/// 1. Step 1 passes (no active/held attempt on writer key);
/// 2. Step 2 passes (verified checkpoint of current generation matching `last_writer`);
/// 3. Every `excluded` entry in that checkpoint's manifest is `ExcludeWhy::Ignored`;
/// 4. Its home worker is `revoked` or `quarantined`, OR unreachable for at least
///    `execution.lineage_auto_move` (default 30 min) with a queued run waiting for it
///    for at least `execution.lineage_auto_move`.
pub fn auto_move(core: &mut Core, clock: &dyn Clock, auto_move_ms: u64) -> Result<usize> {
    let at = clock.wall();
    let candidates: Vec<(LineageRow, Digest, Checkpoint)> = {
        let c = core.store.conn();
        let mut st = c.prepare("SELECT lineage FROM exec_lineages WHERE state = 'live' AND worker_id IS NOT NULL")?;
        let names: Vec<String> = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        let mut due = Vec::new();
        for name in names {
            let Some(row) = get(c, &name)? else { continue };
            let Some(home) = row.worker_id else { continue };
            if is_busy(c, &row.repo, &row.lineage)? {
                continue;
            }
            let Some(cp_d) = current_checkpoint_ok(c, &row)? else { continue };
            let Some(manifest) = load_checkpoint_manifest(c, &cp_d)? else { continue };
            // Every excluded entry must be `Ignored`; anything else needs owner consent.
            if manifest.excluded.iter().any(|e| e.why != ExcludeWhy::Ignored) {
                continue;
            }
            let w_row = cs::worker(c, home)?;
            let dead = w_row.as_ref().is_some_and(|w| matches!(w.state.as_str(), "revoked" | "quarantined"));
            let unreachable_long_enough = if dead {
                true
            } else {
                let is_embedded = w_row.as_ref().is_some_and(|w| w.kind == "embedded");
                if is_embedded {
                    false
                } else {
                    #[cfg(test)]
                    let quiet_ms = core.runs.since.get(&home).copied().unwrap_or_else(|| core.workers.since(home).as_millis() as u64);
                    #[cfg(not(test))]
                    let quiet_ms = core.workers.since(home).as_millis() as u64;
                    quiet_ms >= auto_move_ms && waiting_run_age_ms(c, &row.lineage, &at)?.is_some_and(|age| age >= auto_move_ms)
                }
            };
            if unreachable_long_enough {
                due.push((row, cp_d, manifest));
            }
        }
        due
    };
    let mut moved = 0usize;
    for (row, cp_d, manifest) in candidates {
        match commit_move(core, &row, &[LineageState::Live], &cp_d, &manifest, None, None, None, None, &at) {
            Ok(_) => {
                say!("lineages: {} automatically moved from {} (generation {})", row.lineage, row.worker_id.map(|w| w.short()).unwrap_or_default(), row.generation + 1);
                moved += 1;
            }
            Err(e) => say!("lineages: auto-move of {} skipped: {}", row.lineage, e.message),
        }
    }
    Ok(moved)
}

fn waiting_run_age_ms(c: &Connection, lineage: &str, now: &str) -> Result<Option<u64>> {
    let mut st = c.prepare("SELECT spec, queued_at, created_at FROM exec_runs WHERE status = 'queued' AND desired = 'run'")?;
    let rows: Vec<(String, Option<String>, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
    let now_t = crate::time::parse(now);
    let mut oldest: Option<u64> = None;
    for (spec_s, queued_at, created_at) in rows {
        let Ok(spec) = serde_json::from_str::<crate::execution::spec::RunSpec>(&spec_s) else { continue };
        let matches = matches!(&spec.workspace, WorkspaceSpec::Git { mode: IsolationMode::Writable, lineage: Some(l), .. } if l == lineage);
        if !matches {
            continue;
        }
        let since = queued_at.as_deref().unwrap_or(&created_at);
        if let (Some(t0), Some(t1)) = (crate::time::parse(since), now_t) {
            let age = ((t1.unix_timestamp_nanos() - t0.unix_timestamp_nanos()) / 1_000_000).max(0) as u64;
            oldest = Some(oldest.map_or(age, |prev| prev.max(age)));
        }
    }
    Ok(oldest)
}

// ---- Owner API routes -------------------------------------------------------------------

/// Owner API routes for lineages, merged in `server.rs`.
pub fn routes() -> Router<Shared> {
    Router::new().route("/api/v1/lineages/{lineage}", route_get(get_route)).route("/api/v1/lineages/{lineage}/commands", post(command_route))
}

#[derive(Deserialize)]
struct LineageCommandBody {
    command_id: CommandId,
    action: String,
    #[serde(default)]
    to: Option<WorkerId>,
    #[serde(default)]
    expected_checkpoint: Option<Digest>,
    #[serde(default)]
    accept_loss: Option<AcceptLoss>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    expected_revision: Option<u64>,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    block: Option<String>,
}

async fn get_route(State(shared): State<Shared>, Path(lineage): Path<String>) -> Response {
    let readers = shared.lock().store.readers();
    let res = match readers.read(|c| views::lineage_view(c, &lineage)) {
        Ok(Some(v)) => Ok(v),
        Ok(None) => views::lineage_view(shared.lock().store.conn(), &lineage),
        Err(e) => Err(e),
    };
    match res {
        Ok(Some(v)) => (StatusCode::OK, axum::Json(v)).into_response(),
        Ok(None) => api_err_resp(api_error(ErrorCode::NotFound, format!("There's no lineage {lineage}."))),
        Err(e) => api_err_resp(api_error(ErrorCode::Unavailable, format!("reading lineage {lineage}: {e:#}"))),
    }
}

async fn command_route(
    State(shared): State<Shared>,
    Path(lineage): Path<String>,
    owner_tok: Option<axum::Extension<crate::control::auth::OwnerToken>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let settings = bundles::current_settings();
    handle_command_with_headers_and_owner(&shared, &settings, &lineage, &headers, owner_tok.as_deref(), &body).await
}

/// Execute `POST /api/v1/lineages/{lineage}/commands` with explicit clone settings.
pub async fn handle_command_with(shared: &Shared, settings: &BundleSettings, lineage: &str, body: &[u8]) -> Response {
    handle_command_with_headers(shared, settings, lineage, &HeaderMap::new(), body).await
}

fn cmd_digest(cmd: &LineageCommandBody) -> Digest {
    let body = json!({
        "action": cmd.action,
        "to": cmd.to,
        "expected_checkpoint": cmd.expected_checkpoint,
        "accept_loss": cmd.accept_loss,
        "branch": cmd.branch,
        "expected_revision": cmd.expected_revision,
        "reason": cmd.reason,
    });
    Digest::of(crate::execution::digest::canonical_value(&body).as_bytes())
}

/// Execute `POST /api/v1/lineages/{lineage}/commands` with explicit clone settings and request headers.
pub async fn handle_command_with_headers(shared: &Shared, settings: &BundleSettings, lineage: &str, headers: &HeaderMap, body: &[u8]) -> Response {
    handle_command_with_headers_and_owner(shared, settings, lineage, headers, None, body).await
}

async fn handle_command_with_headers_and_owner(
    shared: &Shared,
    settings: &BundleSettings,
    lineage: &str,
    headers: &HeaderMap,
    verified_owner: Option<&crate::control::auth::OwnerToken>,
    body: &[u8],
) -> Response {
    if super::effects::caller_is_agent_or_token_with_owner(shared, headers, verified_owner, None) {
        return api_err_resp(api_error(ErrorCode::Forbidden, crate::peer::AGENT_OWNER_GATE));
    }
    let cmd: LineageCommandBody = match serde_json::from_slice(body) {
        Ok(c) => c,
        Err(e) => return api_err_resp(api_error(ErrorCode::Malformed, format!("That isn't a lineage command: {e}."))),
    };
    if super::effects::caller_is_agent_or_token_with_owner(shared, headers, verified_owner, cmd.block.as_deref()) {
        return api_err_resp(api_error(ErrorCode::Forbidden, crate::peer::AGENT_OWNER_GATE));
    }
    let subject = format!("lineage:{lineage}");
    let body_digest = cmd_digest(&cmd);

    // `preview_move` writes nothing and does not record an owner command.
    if cmd.action == "preview_move" {
        let core = shared.lock();
        return match preview_move(&core, lineage, cmd.to) {
            Ok(p) => (StatusCode::OK, axum::Json(p)).into_response(),
            Err(e) => api_err_resp(e),
        };
    }

    // Fast-path `exec_owner_commands` replay check for mutating commands (also checked inside commit tx).
    {
        let core = shared.lock();
        let existing: Option<(String, String, String)> = core
            .store
            .conn()
            .query_row("SELECT subject, digest, response FROM exec_owner_commands WHERE principal = 'owner' AND command_id = ?1", [cmd.command_id.hex()], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()
            .ok()
            .flatten();
        if let Some((old_sub, old_d, resp)) = existing {
            if old_sub == subject && old_d == body_digest.as_str() {
                return (StatusCode::OK, [("content-type", "application/json"), ("x-wh-replayed", "true")], resp).into_response();
            }
            return api_err_resp(api_error(ErrorCode::RequestConflict, "That command_id was already used with a different body."));
        }
    }

    let owner_cmd = OwnerCmd { command_id: cmd.command_id, subject: &subject, body_digest: &body_digest };
    let result = match cmd.action.as_str() {
        "move" => {
            let mut core = shared.lock();
            move_lineage_inner(
                &mut core,
                lineage,
                &MoveReq { to: cmd.to, expected_checkpoint: cmd.expected_checkpoint, accept_loss: cmd.accept_loss, expected_revision: cmd.expected_revision, reason: cmd.reason },
                Some(owner_cmd),
            )
        }
        "restore_from_branch" => {
            restore_from_branch_inner(
                shared,
                settings,
                lineage,
                &RestoreBranchReq { branch: cmd.branch, accept_loss: cmd.accept_loss, expected_revision: cmd.expected_revision, reason: cmd.reason },
                Some(owner_cmd),
            )
            .await
        }
        other => Err(api_error(ErrorCode::InvalidSpec, format!("Unknown lineage action {other:?}."))),
    };

    match result {
        Ok(CommitOutcome::Applied(view)) => {
            let resp_json = serde_json::to_string(&view).unwrap_or_default();
            (StatusCode::OK, [("content-type", "application/json")], resp_json).into_response()
        }
        Ok(CommitOutcome::Replayed(resp)) => (StatusCode::OK, [("content-type", "application/json"), ("x-wh-replayed", "true")], resp).into_response(),
        Err(e) => api_err_resp(e),
    }
}

fn api_err_resp(e: ApiError) -> Response {
    let status = StatusCode::from_u16(e.code.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, axum::Json(json!({ "error": e }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::workspace::{CHECKPOINT_VERSION, Checkpoint, ReturnBundle};
    use std::collections::BTreeMap;

    /// Lineage command replay hashes a canonical body (matching
    /// `effects.rs:1395`) so reordered JSON keys and whitespace replay with
    /// 200 and `x-wh-replayed: true`, while a semantically different body
    /// still returns 409 `request_conflict`.
    #[tokio::test]
    async fn r2_lineage_command_reordered_keys_replays() {
        let mut core = crate::hub::test_core();
        let docket = core.open(&Who::Owner, "Replay test", json!({})).unwrap();
        let wid = WorkerId::parse("11111111111111111111111111111111").unwrap();
        let run1 = RunId::parse("22222222222222222222222222222222").unwrap();
        let tip = GitOid::parse("4a5b6c7890123456789012345678901234567890").unwrap();
        let mut refs = BTreeMap::new();
        refs.insert("refs/heads/wh/D-1".to_string(), tip.clone());
        let cp = Checkpoint {
            v: CHECKPOINT_VERSION,
            lineage: "build:D-1".into(),
            generation: 1,
            repo: "acme/api".into(),
            base: tip.clone(),
            tip: tip.clone(),
            bundle: ReturnBundle { digest: Digest::of(b"bundle"), bytes: 6, base: tip.clone(), refs },
            dirty: Vec::new(),
            files: None,
            excluded: Vec::new(),
            tree: Digest::of(b"tree"),
            creator: AttemptRef { run: run1, n: 1 },
            worker: wid,
            at: "2026-12-16T11:00:00.000Z".into(),
        };
        let cp_bytes = serde_json::to_vec(&cp).unwrap();
        let cp_digest = Digest::of(&cp_bytes);
        {
            let c = core.store.conn();
            c.execute(
                "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, created_at, updated_at)
                 VALUES (?1, 'host', 'mbp', 'ed25519:aa', 1, 'active', '{}', '2026-12-16T11:00:00.000Z', '2026-12-16T11:00:00.000Z')",
                [wid.hex()],
            )
            .unwrap();
            c.execute(
                "INSERT INTO exec_lineages (lineage, repo, docket, worker_id, generation, last_writer_run, last_writer_n, writer_seq, state, revision, created_at, updated_at)
                 VALUES ('build:D-1', 'acme/api', ?1, ?2, 1, ?3, 1, 1, 'live', 1, '2026-12-16T11:00:00.000Z', '2026-12-16T11:00:00.000Z')",
                params![docket, wid.hex(), run1.hex()],
            )
            .unwrap();
            c.execute(
                "INSERT INTO blobs (digest, bytes, size, added_at) VALUES (?1, ?2, ?3, '2026-12-16T11:00:00.000Z')",
                params![cp_digest.hex(), cp_bytes, cp_bytes.len() as i64],
            )
            .unwrap();
            c.execute(
                "INSERT INTO exec_checkpoints (digest, lineage, generation, run_id, n, worker_id, tip, tree, files, state, at)
                 VALUES (?1, 'build:D-1', 1, ?2, 1, ?3, ?4, ?5, NULL, 'verified', '2026-12-16T11:00:00.000Z')",
                params![cp_digest.as_str(), run1.hex(), wid.hex(), tip.as_str(), cp.tree.as_str()],
            )
            .unwrap();
            c.execute("UPDATE exec_lineages SET checkpoint = ?1 WHERE lineage = 'build:D-1'", [cp_digest.as_str()]).unwrap();
        }
        let shared = Shared::new(core);
        let settings = bundles::current_settings();
        let cmd_id = CommandId(cs::new_id()).hex();

        let body_a = format!(r#"{{"command_id":"{cmd_id}","action":"move","expected_checkpoint":"{cp_digest}","expected_revision":1,"reason":"move home"}}"#);
        let body_b = format!(r#"{{ "reason": "move home", "expected_revision": 1, "expected_checkpoint": "{cp_digest}", "action": "move", "command_id": "{cmd_id}" }}"#);
        let body_diff = format!(r#"{{"command_id":"{cmd_id}","action":"move","expected_checkpoint":"{cp_digest}","expected_revision":1,"reason":"different reason"}}"#);

        let r1 = handle_command_with(&shared, &settings, "build:D-1", body_a.as_bytes()).await;
        assert_eq!(r1.status(), StatusCode::OK);
        assert!(r1.headers().get("x-wh-replayed").is_none());
        let b1 = axum::body::to_bytes(r1.into_body(), 1 << 20).await.unwrap();

        let r2 = handle_command_with(&shared, &settings, "build:D-1", body_b.as_bytes()).await;
        assert_eq!(r2.status(), StatusCode::OK, "reordered JSON keys must replay, not conflict");
        assert_eq!(r2.headers().get("x-wh-replayed").and_then(|v| v.to_str().ok()), Some("true"));
        let b2 = axum::body::to_bytes(r2.into_body(), 1 << 20).await.unwrap();
        assert_eq!(b1, b2);

        let r3 = handle_command_with(&shared, &settings, "build:D-1", body_diff.as_bytes()).await;
        assert_eq!(r3.status(), StatusCode::CONFLICT, "different body with same command_id must 409 request_conflict");
    }
}
