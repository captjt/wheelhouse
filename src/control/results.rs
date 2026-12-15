//! Control-plane result admission and §27.3 outcome rules
//! (docs/fleet-v2.md §26.6, §27.3, §29.4, M4r1-S16).
//!
//! - [`admit`] handles `EventBody::ResultReady` inside `admit::batch`'s
//!   transaction, checking every blob's presence, digest and byte count,
//!   refusing a conflicting resend of the same version (`result_conflict`),
//!   and storing `admitted` only while the attempt is its run's current one
//!   and not `Ended` (`late` otherwise).
//! - [`resolve_outcome`] implements §27.3 for both A19 (remote) and A19t
//!   (embedded): a role with required results ends `completed` iff every
//!   required result has an admitted version for the attempt, and `exited`
//!   with `result_missing` otherwise.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::BTreeSet;

use super::admit::Disposition;
use super::store::{self as cs, Policy, RunRow};
use crate::execution::codes::{Outcome, ReasonCode};
use crate::execution::ids::{AttemptRef, GitOid, RunId, WorkerId};
use crate::execution::spec::ResultSpec;
use crate::execution::state::AttemptPhase;
use crate::execution::wire::{FileRef, InputRef};
use crate::execution::workspace::ReturnBundle;
use crate::store::Tx;

/// One row read from `exec_results`.
#[derive(Clone, Debug, PartialEq)]
pub struct ResultRow {
    pub attempt: AttemptRef,
    pub name: String,
    pub version: u32,
    pub marker: String,
    pub files: Vec<FileRef>,
    pub bundle: Option<ReturnBundle>,
    pub disposition: String,
    pub at: String,
}

/// Extract `policy.inputs` (`Vec<InputRef>`) from `exec_runs.policy` (§26.3).
pub fn policy_inputs(policy: &Policy) -> Vec<InputRef> {
    policy.rest.get("inputs").and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default()
}

/// Extract `policy.results` (`Vec<ResultSpec>`) from `exec_runs.policy` (§26.6).
pub fn policy_results(policy: &Policy) -> Vec<ResultSpec> {
    policy.rest.get("results").and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default()
}

/// Extract `policy.features` (`BTreeSet<String>`) from `exec_runs.policy` (§26.2).
pub fn policy_features(policy: &Policy) -> BTreeSet<String> {
    policy.rest.get("features").and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default()
}

/// Required `ResultSpec`s named in `run`'s policy.
pub fn required_results(run: &RunRow) -> Vec<ResultSpec> {
    policy_results(&run.policy()).into_iter().filter(|r| r.required).collect()
}

/// Whether `run`'s policy names at least one required result (§27.3).
pub fn has_required_results(run: &RunRow) -> bool {
    policy_results(&run.policy()).iter().any(|r| r.required)
}

/// Whether every required result of `run` has an admitted version for `attempt`
/// (vacuously true when `run` has no required results).
pub fn all_required_admitted(c: &Connection, run: &RunRow, attempt: AttemptRef) -> Result<bool> {
    let req = required_results(run);
    if req.is_empty() {
        return Ok(true);
    }
    for spec in &req {
        let ok: bool = c.query_row(
            "SELECT EXISTS (SELECT 1 FROM exec_results WHERE run_id = ?1 AND n = ?2 AND name = ?3 AND disposition = 'admitted')",
            params![attempt.run.hex(), attempt.n, spec.name],
            |r| r.get(0),
        )?;
        if !ok {
            return Ok(false);
        }
    }
    Ok(true)
}

/// §27.3 outcome rule for A19 (remote) and A19t (embedded):
/// - `Canceled`, `Failed`, and `NotStarted` are untouched.
/// - A role with no required result is never `Completed` (stays `Exited`).
/// - A role with required results ends `Completed` when every required result
///   has an admitted version for `attempt`, and `Exited` with `ResultMissing`
///   otherwise.
pub fn resolve_outcome(c: &Connection, run: &RunRow, attempt: AttemptRef, raw_outcome: Outcome, raw_reason: ReasonCode) -> Result<(Outcome, ReasonCode)> {
    if matches!(raw_outcome, Outcome::Canceled | Outcome::Failed | Outcome::NotStarted) {
        return Ok((raw_outcome, raw_reason));
    }
    if !has_required_results(run) {
        return Ok((Outcome::Exited, raw_reason));
    }
    if all_required_admitted(c, run, attempt)? { Ok((Outcome::Completed, raw_reason)) } else { Ok((Outcome::Exited, ReasonCode::ResultMissing)) }
}

/// Admit `EventBody::ResultReady` inside `admit::batch`'s transaction (§26.6, M4r1-S16).
#[allow(clippy::too_many_arguments)]
pub fn admit(
    tx: &mut Tx<'_>,
    worker: WorkerId,
    attempt: AttemptRef,
    name: &str,
    version: u32,
    marker: &str,
    files: &[FileRef],
    bundle: Option<&ReturnBundle>,
    at: &str,
) -> Result<(Disposition, Option<ReasonCode>)> {
    let c = tx.conn();
    let (Some(run), Some(a)) = (cs::run(c, attempt.run)?, cs::attempt(c, attempt)?) else {
        return Ok((Disposition::Refused, Some(ReasonCode::Other)));
    };
    if a.worker_id != Some(worker) {
        return Ok((Disposition::Refused, Some(ReasonCode::IdentityConflict)));
    }
    if version == 0 || name.is_empty() {
        return Ok((Disposition::Refused, Some(ReasonCode::InvalidInput)));
    }
    // Every blob named by `files` (and `bundle`) must be present with matching byte length.
    // Digests are already the verified keys of `blobs`, so never hash again inside the tx (r1-SF4).
    for f in files {
        let Some(size) = c.query_row("SELECT size FROM blobs WHERE digest = ?1", [f.digest.hex()], |r| r.get::<_, i64>(0)).optional()? else {
            return Ok((Disposition::Refused, Some(ReasonCode::Other)));
        };
        if size < 0 || size as u64 != f.bytes {
            return Ok((Disposition::Refused, Some(ReasonCode::Other)));
        }
    }
    if let Some(b) = bundle {
        let Some(size) = c.query_row("SELECT size FROM blobs WHERE digest = ?1", [b.digest.hex()], |r| r.get::<_, i64>(0)).optional()? else {
            return Ok((Disposition::Refused, Some(ReasonCode::Other)));
        };
        if size < 0 || size as u64 != b.bytes {
            return Ok((Disposition::Refused, Some(ReasonCode::Other)));
        }
    }

    let files_json = serde_json::to_string(files)?;
    let bundle_json = bundle.map(serde_json::to_string).transpose()?;

    // Check for an existing row at `(run_id, n, name, version)`.
    type Existing = (String, String, Option<String>, String);
    let existing: Option<Existing> = c
        .query_row(
            "SELECT marker, files, bundle, disposition FROM exec_results WHERE run_id = ?1 AND n = ?2 AND name = ?3 AND version = ?4",
            params![attempt.run.hex(), attempt.n, name, version],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    if let Some((old_marker, old_files, old_bundle, old_disp)) = existing {
        if old_marker == marker && old_files == files_json && old_bundle == bundle_json {
            let d = if old_disp == "late" { Disposition::Late } else { Disposition::Admitted };
            return Ok((d, None));
        }
        say!("runs: {}.{} result {name} v{version} conflicts with earlier content (result_conflict)", run.alias(), attempt.n);
        return Ok((Disposition::Refused, Some(ReasonCode::ResultConflict)));
    }

    // §29.4 kill point: before committing the result row.
    crate::fault::point("results.admit");

    // Current attempt and not Ended -> admitted; otherwise late (M4r1-S16, §4.4).
    let is_admitted = run.current_n == Some(attempt.n) && a.phase != AttemptPhase::Ended;
    let disp_str = if is_admitted { "admitted" } else { "late" };
    c.execute(
        "INSERT INTO exec_results (run_id, n, name, version, marker, files, bundle, disposition, at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![attempt.run.hex(), attempt.n, name, version, marker, files_json, bundle_json, disp_str, at],
    )?;

    Ok((if is_admitted { Disposition::Admitted } else { Disposition::Late }, None))
}

/// Latest admitted result of `name` for `run_id`, ordered by version descending.
pub fn latest_admitted(c: &Connection, run_id: RunId, name: &str) -> Result<Option<ResultRow>> {
    type Raw = (u32, u32, String, String, Option<String>, String, String);
    let row: Option<Raw> = c
        .query_row(
            "SELECT n, version, marker, files, bundle, disposition, at FROM exec_results
             WHERE run_id = ?1 AND name = ?2 AND disposition = 'admitted'
             ORDER BY n DESC, version DESC LIMIT 1",
            params![run_id.hex(), name],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
        )
        .optional()?;
    let Some((n, version, marker, files_json, bundle_json, disposition, at)) = row else {
        return Ok(None);
    };
    Ok(Some(ResultRow {
        attempt: AttemptRef { run: run_id, n },
        name: name.to_string(),
        version,
        marker,
        files: serde_json::from_str(&files_json)?,
        bundle: bundle_json.as_deref().map(serde_json::from_str).transpose()?,
        disposition,
        at,
    }))
}

/// The latest admitted `Refreshed` head for `attempt` from `exec_events`, if any.
pub fn refreshed_head(c: &Connection, attempt: AttemptRef) -> Result<Option<GitOid>> {
    let stream = super::admit::stream_key(&crate::execution::wire::Stream::Attempt { attempt });
    let bytes: Option<String> = c
        .query_row(
            "SELECT bytes FROM exec_events WHERE stream = ?1 AND disposition = 'admitted' AND bytes LIKE '%\"type\":\"refreshed\"%' ORDER BY seq DESC LIMIT 1",
            [stream],
            |r| r.get(0),
        )
        .optional()?;
    Ok(bytes.and_then(|b| match serde_json::from_str::<crate::execution::wire::EventBody>(&b) {
        Ok(crate::execution::wire::EventBody::Refreshed { head }) => Some(head),
        _ => None,
    }))
}
