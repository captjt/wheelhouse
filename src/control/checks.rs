//! Control-plane checks: queuing `RunChecks`, admitting `ChecksReported`, and
//! coordinating repeats (docs/fleet-v2.md §26.7, §28.1, V19, M4-F).
//!
//! - [`request`] queues `Command::RunChecks` on a remote lineage's home worker
//!   (respecting V19 feature negotiation for `checks.v1`), or reports
//!   [`Requested::Embedded`] when the lineage lives on the hub's own embedded
//!   worker so Build runs `checks::run_witnessed` directly with no repeat.
//! - [`take`] admits `EventBody::ChecksReported` on `Stream::Principal`: checks
//!   that the sender is the lineage's current home worker at its current
//!   generation (otherwise stored `late`, M4r1-S4) and writes one `observed`
//!   `check-report` entry per report, marked `said` via `reported_by` (§6.2).
//! - [`should_repeat`] and [`repeat_if_ready`] determine when all required
//!   reports passed at `head` and invoke [`crate::checks::repeat`].
//! - [`evidence_reports`] formats reported checks for `evidence::of` (M4-G).

use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::BTreeSet;

use super::admit::Disposition;
use super::record_outbox::{self, RunEntry, Written};
use super::store as cs;
use crate::build::config::CheckSpec;
use crate::execution::codes::ReasonCode;
use crate::execution::ids::{AttemptRef, CommandId, Digest, GitOid, Id128, OfferId, RunId, WorkerId};
use crate::execution::wire::{CheckReport, Command, Lane, ReleaseOffer, RunChecks, Stream, WireCommand};
use crate::hub::{Shared, Signer};
use crate::record::{DocketState, Entry};
use crate::store::Tx;

/// The `exec_lineages` fields needed to dispatch and admit checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineageInfo {
    pub lineage: String,
    pub repo: String,
    pub docket: String,
    pub worker_id: Option<WorkerId>,
    pub generation: u32,
    pub state: String,
    pub last_writer_run: Option<RunId>,
    pub last_writer_n: Option<u32>,
}

/// Look up a lineage row in `exec_lineages`.
pub fn lineage(c: &Connection, name: &str) -> Result<Option<LineageInfo>> {
    #[allow(clippy::type_complexity)]
    let row: Option<(String, String, String, Option<String>, i64, String, Option<String>, Option<u32>)> = c
        .query_row(
            "SELECT lineage, repo, docket, worker_id, generation, state, last_writer_run, last_writer_n
             FROM exec_lineages WHERE lineage = ?1",
            [name],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)),
        )
        .optional()?;
    let Some((lineage, repo, docket, worker_id, generation, state, last_writer_run, last_writer_n)) = row else {
        return Ok(None);
    };
    let worker_id = worker_id.as_deref().map(WorkerId::parse).transpose()?;
    let last_writer_run = last_writer_run.as_deref().map(RunId::parse).transpose()?;
    Ok(Some(LineageInfo { lineage, repo, docket, worker_id, generation: u32::try_from(generation.max(0)).unwrap_or(0), state, last_writer_run, last_writer_n }))
}

/// Whether `name` is currently homed on this hub's embedded worker (§26.7 item 4).
#[allow(dead_code)] // M4-E calls it to choose embedded direct checks vs RunChecks.
pub fn is_embedded_lineage(c: &Connection, name: &str) -> Result<bool> {
    let Some(info) = lineage(c, name)? else { return Ok(false) };
    let Some(w) = info.worker_id else { return Ok(false) };
    Ok(cs::embedded_worker(c)? == Some(w))
}

/// Outcome of requesting checks for a lineage at `head`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Requested {
    /// The lineage is on the embedded worker (the hub's own disk): Build runs
    /// `checks::run_witnessed` / `checks::spawn` directly with no repeat (§26.7 item 4).
    Embedded { docket: String, repo: String, generation: u32 },
    /// `Command::RunChecks` was queued on the remote home worker's `Lane::Run` outbox.
    Queued { worker: WorkerId, generation: u32, cmd_seq: u64, command: CommandId },
    /// V19: the home worker did not negotiate `checks.v1`; nothing was queued.
    UnsupportedFeature { worker: WorkerId, feature: &'static str },
}

/// Queue `RunChecks` on the lineage's home worker, or indicate that the lineage
/// is on the embedded worker (§26.7, §28.1, V19).
///
/// Pins every `CheckDef.digest` with `Digest::of(format!("{name}\n{run}\n{timeout_s}"))`.
/// Handles `OutboxError::UnsupportedFeature` explicitly under V19.
#[allow(dead_code)] // M4-E calls it to schedule checks for Build lineages.
pub fn request(c: &Connection, lineage_name: &str, head: &GitOid, specs: &[CheckSpec], at: &str) -> Result<Requested> {
    if specs.is_empty() {
        bail!("no checks configured for {lineage_name}");
    }
    let Some(info) = lineage(c, lineage_name)? else {
        bail!("no lineage {lineage_name}");
    };
    if info.state != "live" {
        bail!("lineage {lineage_name} is {}, not live", info.state);
    }
    let Some(worker) = info.worker_id else {
        bail!("lineage {lineage_name} has no home worker");
    };
    if cs::embedded_worker(c)? == Some(worker) {
        return Ok(Requested::Embedded { docket: info.docket, repo: info.repo, generation: info.generation });
    }
    let checks = specs.iter().map(crate::checks::check_def).collect();
    let cmd = Command::RunChecks(RunChecks { lineage: info.lineage, generation: info.generation, head: head.clone(), checks });
    match cs::outbox_push(c, &cs::worker_principal(worker), Lane::Run, None, None, cmd, at) {
        Ok(queued) => Ok(Requested::Queued { worker, generation: info.generation, cmd_seq: queued.cmd_seq, command: queued.command }),
        Err(cs::OutboxError::UnsupportedFeature { feature, .. }) => Ok(Requested::UnsupportedFeature { worker, feature }),
        Err(cs::OutboxError::Db(e)) => Err(e),
    }
}

/// Reason written into `exec_outbox.superseded` when a pending `RunChecks` for
/// an old lineage generation is rewritten in place as a no-op `ReleaseOffer` (V16, r1-B1).
pub const SUPERSEDED_GENERATION: &str = "generation";

/// Rewrite pending `RunChecks` commands queued for an old lineage generation in
/// place as the minor-0 no-op `ReleaseOffer` with nil offer/attempt (V16, §26.5
/// step 4, r1-B1), preserving `cmd_seq`, `command_id` and `state = 'pending'` so
/// `commands_acked` never stalls on a hole. Returns how many rows were rewritten.
#[allow(dead_code)] // M4-C calls it during lineage moves (§26.5 step 4).
pub fn void_pending_for_generation(c: &Connection, worker: WorkerId, lineage_name: &str, generation: u32) -> Result<usize> {
    let principal = cs::worker_principal(worker);
    let mut st = c.prepare(
        "SELECT cmd_seq, body FROM exec_outbox
         WHERE principal = ?1 AND state = 'pending'
           AND json_extract(body, '$.body.type') = 'run_checks'
           AND json_extract(body, '$.body.body.lineage') = ?2
           AND json_extract(body, '$.body.body.generation') = ?3
         ORDER BY cmd_seq",
    )?;
    let rows: Vec<(i64, String)> = st.query_map(params![principal, lineage_name, i64::from(generation)], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    let nil_offer = OfferId(Id128::from_bytes([0; 16]));
    let nil_attempt = AttemptRef { run: RunId(Id128::from_bytes([0; 16])), n: 0 };
    for (seq, body_json) in &rows {
        let orig: WireCommand = serde_json::from_str(body_json)?;
        let noop = WireCommand {
            cmd_seq: orig.cmd_seq,
            command: orig.command,
            lane: orig.lane,
            attempt: orig.attempt,
            expected_revision: orig.expected_revision,
            body: Command::ReleaseOffer(ReleaseOffer { offer: nil_offer, attempt: nil_attempt }),
        };
        c.execute(
            "UPDATE exec_outbox SET body = ?3, superseded = ?4, superseded_body = ?5 WHERE principal = ?1 AND cmd_seq = ?2",
            params![principal, seq, serde_json::to_string(&noop)?, SUPERSEDED_GENERATION, body_json],
        )?;
    }
    Ok(rows.len())
}

/// Cap for check names written into record entries (r1-N1).
const CHECK_NAME_MAX: usize = 80;

/// Single-line sanitized check name: strips control characters, collapses
/// whitespace onto one line, and caps length at `max` characters (r1-N1).
fn one_line(s: &str, max: usize) -> String {
    let cleaned: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let single = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    single.chars().take(max).collect()
}

fn check_output_meta_key(lineage: &str, generation: u32, head: &GitOid, digest: &Digest) -> String {
    format!("exec.check_output.{lineage}.{generation}.{}.{}", head.as_str(), digest.hex())
}

/// Record that `digest` was uploaded as a `check_output` blob for
/// `(lineage, generation, head)` so [`take`] may link it into a
/// `check-report` entry's `blobs` list (r1-S6).
#[allow(dead_code)] // M4-C's worker_api::blob_put calls it for purpose=check_output.
pub fn record_check_output(c: &Connection, lineage: &str, generation: u32, head: &GitOid, digest: &Digest, at: &str) -> Result<()> {
    c.execute("INSERT INTO meta (k, v) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v", params![check_output_meta_key(lineage, generation, head, digest), at])?;
    Ok(())
}

/// True only when `digest` exists in `blobs` AND was recorded as `check_output`
/// for `(lineage, generation, head)` (r1-S6).
fn has_check_output_blob(c: &Connection, lineage: &str, generation: u32, head: &GitOid, digest: &Digest) -> Result<bool> {
    let key = check_output_meta_key(lineage, generation, head, digest);
    let proven = c.query_row("SELECT 1 FROM meta WHERE k = ?1", [key], |_| Ok(())).optional()?.is_some();
    if !proven {
        return Ok(false);
    }
    let stored = c.query_row("SELECT 1 FROM blobs WHERE digest = ?1", [digest.hex()], |_| Ok(())).optional()?.is_some();
    Ok(stored)
}

/// Latest non-void, non-superseded `RunChecks` queued for `(worker, lineage, generation, head)` (r1-N1).
fn outstanding_run_checks(c: &Connection, worker: WorkerId, lineage_name: &str, generation: u32, head: &GitOid) -> Result<Option<RunChecks>> {
    let principal = cs::worker_principal(worker);
    let body: Option<String> = c
        .query_row(
            "SELECT body FROM exec_outbox
             WHERE principal = ?1
               AND state IN ('pending', 'acked')
               AND superseded IS NULL
               AND json_extract(body, '$.body.type') = 'run_checks'
               AND json_extract(body, '$.body.body.lineage') = ?2
               AND json_extract(body, '$.body.body.generation') = ?3
               AND json_extract(body, '$.body.body.head') = ?4
             ORDER BY cmd_seq DESC
             LIMIT 1",
            params![principal, lineage_name, i64::from(generation), head.as_str()],
            |r| r.get(0),
        )
        .optional()?;
    let Some(body) = body else { return Ok(None) };
    let cmd: WireCommand = serde_json::from_str(&body)?;
    match cmd.body {
        Command::RunChecks(rc) => Ok(Some(rc)),
        _ => Ok(None),
    }
}

/// Build the `data` payload of an `observed` `check-report` entry (§26.7 item 2, `m4/checks.json`).
#[allow(clippy::too_many_arguments)]
pub fn report_entry_data(
    name: &str,
    digest: &Digest,
    head: &str,
    dirty: bool,
    ok: bool,
    exit: Option<i32>,
    ms: u64,
    output: &Digest,
    patch: Option<&Digest>,
    worker: WorkerId,
    worker_label: &str,
) -> Value {
    json!({
        "what": "check-report",
        "v": 1,
        "name": name,
        "digest": digest,
        "head": head,
        "dirty": dirty,
        "ok": ok,
        "exit": exit,
        "ms": ms,
        "output": output,
        "patch": patch,
        "reported_by": {
            "worker": worker.hex(),
            "label": worker_label,
        },
    })
}

/// Admit `EventBody::ChecksReported` inside `admit::batch`'s transaction (§26.7, §28.1).
///
/// - Must arrive on `Stream::Principal`; any other stream is `Refused` (`NoEdge`).
/// - If the lineage doesn't exist, isn't `live`, has moved to another generation,
///   has another home worker, or has no `last_writer_run` (r1-N5), returns
///   `Disposition::Late` and writes no record entries (M4r1-S4).
/// - Compares non-refused reports against the outstanding `RunChecks` for
///   `(worker, lineage, generation, head)` (count, sanitized names, digests; r1-N1).
/// - Links `rep.output` in `blobs` only when the store holds it with `check_output`
///   provenance for `(lineage, generation, head)`; otherwise omits it from `blobs`
///   and sets `output_missing: true` (r1-S6).
/// - Writes one `observed` `check-report` entry per report (marked `said`
///   via `reported_by`), queued through `record_outbox` if the docket's pen is away.
#[allow(clippy::too_many_arguments)]
pub fn take(
    tx: &mut Tx<'_>,
    s: &mut Signer<'_>,
    worker: WorkerId,
    stream: &Stream,
    lineage_name: &str,
    generation: u32,
    head: &GitOid,
    dirty: bool,
    reports: &[CheckReport],
    refused: Option<ReasonCode>,
) -> Result<(Disposition, Option<ReasonCode>, Option<String>)> {
    if *stream != Stream::Principal {
        return Ok((Disposition::Refused, Some(ReasonCode::NoEdge), None));
    }
    let Some(info) = lineage(tx.conn(), lineage_name)? else {
        return Ok((Disposition::Late, None, None));
    };
    if info.state != "live" || info.worker_id != Some(worker) || info.generation != generation {
        return Ok((Disposition::Late, None, None));
    }
    let Some(run_id) = info.last_writer_run else {
        return Ok((Disposition::Late, None, None));
    };
    let Some(expected) = outstanding_run_checks(tx.conn(), worker, lineage_name, generation, head)? else {
        return Ok((Disposition::Refused, Some(ReasonCode::InvalidInput), None));
    };
    let worker_label = cs::worker(tx.conn(), worker)?.map(|w| w.label).unwrap_or_else(|| worker.short());
    let short: String = head.as_str().chars().take(7).collect();

    if let Some(reason) = refused {
        let reason_word = cs::word(&reason);
        let body = format!("Checks refused on {worker_label} at {short} ({})", reason_word.replace('_', " "));
        let data = json!({
            "what": "check-report-refused",
            "v": 1,
            "lineage": info.lineage,
            "generation": generation,
            "head": head,
            "dirty": dirty,
            "reason": reason_word,
            "reported_by": {
                "worker": worker.hex(),
                "label": worker_label,
            },
        });
        let entry = match record_outbox::write(
            tx,
            s,
            RunEntry { docket: &info.docket, kind: "observed", body: Some(body), data, blobs: Vec::new(), run: run_id, n: info.last_writer_n },
        )? {
            Written::Stored(st) => Some(st.id),
            Written::Queued(_) | Written::Dropped(_) => None,
        };
        return Ok((Disposition::Admitted, None, entry));
    }

    if reports.len() != expected.checks.len() {
        return Ok((Disposition::Refused, Some(ReasonCode::InvalidInput), None));
    }
    let mut sanitized_names = Vec::with_capacity(reports.len());
    for (rep, def) in reports.iter().zip(&expected.checks) {
        let got_name = one_line(&rep.name, CHECK_NAME_MAX);
        let want_name = one_line(&def.name, CHECK_NAME_MAX);
        if got_name.is_empty() || got_name != want_name || rep.digest != def.digest {
            return Ok((Disposition::Refused, Some(ReasonCode::InvalidInput), None));
        }
        sanitized_names.push(got_name);
    }

    let mut last_entry = None;
    for (rep, clean_name) in reports.iter().zip(sanitized_names) {
        let status = if rep.ok { "passed".to_string() } else { rep.exit.map(|c| format!("failed, exit {c}")).unwrap_or_else(|| "timed out".into()) };
        let body = format!("{clean_name}: {status} on {worker_label} at {short}{} (reported)", if dirty { " (with uncommitted changes)" } else { "" });
        let mut data = report_entry_data(&clean_name, &rep.digest, head.as_str(), dirty, rep.ok, rep.exit, rep.ms, &rep.output, rep.patch.as_ref(), worker, &worker_label);
        let blobs = if has_check_output_blob(tx.conn(), lineage_name, generation, head, &rep.output)? {
            vec![rep.output.as_str().to_string()]
        } else {
            data["output_missing"] = json!(true);
            Vec::new()
        };
        if let Written::Stored(st) =
            record_outbox::write(tx, s, RunEntry { docket: &info.docket, kind: "observed", body: Some(body), data, blobs, run: run_id, n: info.last_writer_n })?
        {
            last_entry = Some(st.id);
        }
    }
    Ok((Disposition::Admitted, None, last_entry))
}

/// Whether every required check in `specs` has a passing, clean `check-report`
/// at `head` whose pinned digest matches the current `CheckSpec`.
pub fn required_reports_passed(specs: &[CheckSpec], entries: &[Entry], head: &str) -> bool {
    let required: Vec<&CheckSpec> = specs.iter().filter(|s| s.required).collect();
    if required.is_empty() {
        return false;
    }
    let reports = crate::checks::latest_reports(entries, head);
    for s in required {
        let want_digest = crate::checks::def_digest(&s.name, &s.run, u32::try_from(s.timeout).unwrap_or(u32::MAX));
        let Some(r) = reports.get(&s.name) else { return false };
        if r["ok"] != true || r["dirty"] == true || r["digest"].as_str() != Some(want_digest.as_str()) {
            return false;
        }
    }
    true
}

/// Whether the control plane should repeat the checks at `head`: every required
/// check passed in worker reports at `head` with matching definition digests,
/// and the control plane does not already have passing witnessed checks there.
#[allow(dead_code)] // M4-E calls it to decide whether to repeat reported checks.
pub fn should_repeat(specs: &[CheckSpec], entries: &[Entry], head: &str) -> bool {
    required_reports_passed(specs, entries, head) && crate::checks::passed_at(specs, entries, head).is_err()
}

/// Repeat a lineage's checks at `head` if [`should_repeat`] holds.
#[allow(dead_code)] // M4-E calls it to repeat when all required reports pass.
pub async fn repeat_if_ready(shared: &Shared, docket: &str, lineage_name: &str, head: &str, specs: &[CheckSpec]) -> Result<Option<Vec<Value>>> {
    let due = {
        let core = shared.lock();
        let entries: Vec<Entry> = core.store.entries(docket)?.iter().filter_map(|s| s.entry().ok()).collect();
        should_repeat(specs, &entries, head)
    };
    if !due {
        return Ok(None);
    }
    Ok(Some(crate::checks::repeat(shared, docket, lineage_name, head).await?))
}

/// Format reported checks (`observed` `check-report`) as `said` items for
/// `evidence::of` (§26.7, `m4/checks.json`). Never emits `witnessed` or
/// `checkable`: a docket's done still needs witnessed or checkable evidence.
#[allow(dead_code)] // M4-G calls it from `src/evidence.rs` (`evidence::of`).
pub fn evidence_reports(st: &DocketState, entries: &[(i64, Entry)]) -> Vec<Value> {
    let mut out = Vec::new();
    let mut seen: BTreeSet<(String, String, String)> = BTreeSet::new();
    for (seq, e) in entries.iter().rev() {
        if e.kind != "observed" || e.data["what"] != "check-report" {
            continue;
        }
        if e.data["ok"] != true || e.data["dirty"] == true {
            continue;
        }
        let Some(name) = e.data["name"].as_str() else { continue };
        let Some(head) = e.data["head"].as_str() else { continue };
        let label = e.data["reported_by"]["label"].as_str().unwrap_or("worker");
        if !seen.insert((name.to_string(), head.to_string(), label.to_string())) {
            continue;
        }
        let short: String = head.chars().take(7).collect();
        let what = match st.checks.get(name) {
            Some(c) if c.head == head && c.ok => format!("`{name}` passed on {label} at {short}"),
            Some(c) if c.head == head => format!("`{name}` passed on {label} at {short}, failed here"),
            _ => format!("`{name}` passed on {label} at {short}, not repeated here yet"),
        };
        out.push(json!({ "how": "said", "what": what, "seq": seq, "at": e.at }));
    }
    out
}

/// Helper for `POST /agent/v1/checks` (M4-D) so `wh check` from a managed pane
/// writes the same `observed` `check-report` entry (§26.7 item 5).
#[allow(dead_code, clippy::too_many_arguments)] // M4-D calls it from `src/control/agent_api.rs`.
pub fn agent_check_report(
    name: &str,
    command: &str,
    timeout_s: u32,
    head: &str,
    dirty: bool,
    ok: bool,
    exit: Option<i32>,
    ms: u64,
    output: &Digest,
    worker: WorkerId,
    worker_label: &str,
) -> (String, Value) {
    let clean = one_line(name, CHECK_NAME_MAX);
    let digest = crate::checks::def_digest(name, command, timeout_s);
    let short: String = head.chars().take(7).collect();
    let status = if ok { "passed".to_string() } else { exit.map(|c| format!("failed, exit {c}")).unwrap_or_else(|| "timed out".into()) };
    let body = format!("{clean}: `{command}` · {status} at {short}{} · reported by {worker_label}", if dirty { " (with uncommitted changes)" } else { "" });
    let data = report_entry_data(&clean, &digest, head, dirty, ok, exit, ms, output, None, worker, worker_label);
    (body, data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::admit;
    use crate::execution::ids::EventId;
    use crate::execution::wire::{EventBody, Principal, WireEvent};
    use crate::execution::workspace::{CHECKPOINT_VERSION, Checkpoint, ReturnBundle};
    use crate::hub::{Core, Shared, Who};
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::process::Command as StdCmd;
    use std::sync::Arc;

    const AT: &str = "2026-12-13T11:30:00.000Z";

    fn git_cmd(dir: &Path, args: &[&str]) -> String {
        let out = StdCmd::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@acme.test")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@acme.test")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn test_hub() -> Shared {
        Shared::new(crate::hub::test_core())
    }

    fn open_docket(core: &mut Core, docket: &str) {
        core.append(docket, "open", &Who::Owner, Some("Test build".into()), json!({ "protocol": "build" })).unwrap();
    }

    fn register_remote_worker(core: &mut Core, worker: WorkerId, label: &str, features: &[&str]) {
        let key = crate::record::keys::Key::generate("mbp").keyid();
        let feats = serde_json::to_string(&features).unwrap();
        let grant = serde_json::to_string(&crate::execution::worker::Grant {
            revision: 1,
            projects: ["*".to_string()].into(),
            roles: [crate::execution::spec::RoleKind::Builder].into(),
            pools: Default::default(),
            max_slots: 4,
            trust: crate::execution::worker::TrustClass::Owner,
            labels: Default::default(),
        })
        .unwrap();
        let minor = if features.iter().any(|f| *f != "activation.exec_gate") { 1 } else { 0 };
        core.store
            .conn()
            .execute(
                "INSERT INTO exec_workers (worker_id, kind, label, state, enrollment, key, grant_json, minor, features, created_at, updated_at)
                 VALUES (?1, 'host', ?2, 'active', 1, ?3, ?4, ?5, ?6, ?7, ?7)",
                params![worker.hex(), label, key, grant, minor, feats, AT],
            )
            .unwrap();
    }

    fn insert_lineage(core: &mut Core, lineage_name: &str, repo: &str, docket: &str, worker: Option<WorkerId>, generation: u32, state: &str) {
        let last_writer = cs::new_id().hex();
        core.store
            .conn()
            .execute(
                "INSERT INTO exec_lineages (lineage, repo, docket, worker_id, generation, state, revision, last_writer_run, last_writer_n, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, 1, ?8, ?8)",
                params![lineage_name, repo, docket, worker.map(|w| w.hex()), i64::from(generation), state, last_writer, AT],
            )
            .unwrap();
    }

    fn wire_event(seq: u64, body: &EventBody) -> WireEvent {
        let bytes = serde_json::to_string(body).unwrap();
        let digest = Digest::of(bytes.as_bytes());
        WireEvent { stream: Stream::Principal, seq, event: EventId(cs::new_id()), lane: Lane::Run, digest, bytes }
    }

    fn docket_entries(core: &Core, docket: &str) -> Vec<Entry> {
        core.store.entries(docket).unwrap().iter().filter_map(|s| s.entry().ok()).collect()
    }

    /// Create a control-plane clone at `base` and a remote worker repo with a
    /// new commit `head`, cut a thin bundle `base..head`, and store a verified
    /// checkpoint in `exec_checkpoints` + `blobs` (just as M4-C does).
    fn setup_verified_bundle(base_dir: &Path, core: &mut Core, docket: &str, lineage_name: &str, worker: WorkerId, file_body: &str) -> (PathBuf, PathBuf, GitOid, GitOid) {
        let ctrl_clone = base_dir.join("control-clone");
        std::fs::create_dir_all(&ctrl_clone).unwrap();
        git_cmd(&ctrl_clone, &["init", "-q", "-b", "main"]);
        std::fs::write(ctrl_clone.join("app.txt"), "base\n").unwrap();
        git_cmd(&ctrl_clone, &["add", "app.txt"]);
        git_cmd(&ctrl_clone, &["commit", "-q", "-m", "base"]);
        let base_oid = GitOid::parse(&git_cmd(&ctrl_clone, &["rev-parse", "HEAD"])).unwrap();

        let worker_clone = base_dir.join("worker-clone");
        git_cmd(base_dir, &["clone", "-q", &ctrl_clone.to_string_lossy(), &worker_clone.to_string_lossy()]);
        let branch = format!("wh/{docket}");
        git_cmd(&worker_clone, &["checkout", "-q", "-b", &branch]);
        std::fs::write(worker_clone.join("app.txt"), file_body).unwrap();
        git_cmd(&worker_clone, &["add", "app.txt"]);
        git_cmd(&worker_clone, &["commit", "-q", "-m", "build change"]);
        let head_oid = GitOid::parse(&git_cmd(&worker_clone, &["rev-parse", "HEAD"])).unwrap();

        let bundle_path = base_dir.join("out.bundle");
        git_cmd(&worker_clone, &["bundle", "create", "-q", &bundle_path.to_string_lossy(), &format!("{}..refs/heads/{branch}", base_oid.as_str())]);
        let bundle_bytes = std::fs::read(&bundle_path).unwrap();
        let bundle_digest = Digest::of(&bundle_bytes);
        core.store.put_blob(bundle_digest.hex(), &bundle_bytes, AT).unwrap();

        let mut refs = BTreeMap::new();
        refs.insert(format!("refs/heads/{branch}"), head_oid.clone());
        let cp = Checkpoint {
            v: CHECKPOINT_VERSION,
            lineage: lineage_name.into(),
            generation: 1,
            repo: "acme/api".into(),
            base: base_oid.clone(),
            tip: head_oid.clone(),
            bundle: ReturnBundle { digest: bundle_digest, bytes: bundle_bytes.len() as u64, refs, base: base_oid.clone() },
            dirty: vec![],
            files: None,
            excluded: vec![],
            tree: Digest::of(b"tree"),
            creator: AttemptRef { run: RunId(cs::new_id()), n: 1 },
            worker,
            at: AT.into(),
        };
        let cp_bytes = serde_json::to_vec(&cp).unwrap();
        let cp_digest = Digest::of(&cp_bytes);
        core.store.put_blob(cp_digest.hex(), &cp_bytes, AT).unwrap();
        core.store
            .conn()
            .execute(
                "INSERT INTO exec_checkpoints (digest, lineage, generation, run_id, n, worker_id, tip, tree, state, at)
                 VALUES (?1, ?2, 1, ?3, 1, ?4, ?5, ?6, 'verified', ?7)",
                params![cp_digest.as_str(), lineage_name, cp.creator.run.hex(), worker.hex(), head_oid.as_str(), cp.tree.as_str(), AT],
            )
            .unwrap();
        core.store.conn().execute("UPDATE exec_lineages SET checkpoint = ?2 WHERE lineage = ?1", params![lineage_name, cp_digest.as_str()]).unwrap();
        (ctrl_clone, worker_clone, base_oid, head_oid)
    }

    /// §29.4 M4-F row + `m4/checks.json`: exact command/event/report replay,
    /// `passed_at_before` refuses, `evidence_reports` words reports as `said`.
    #[test]
    fn m4_checks_fixture_replays_report_admission_and_gate_refusal() {
        let raw = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/execution/v1/m4/checks.json")).unwrap();
        let f: Value = serde_json::from_str(&raw).unwrap();

        let shared = test_hub();
        let worker = WorkerId::parse("a3c5e7f9b1d3f5a7c9e1b3d5f7a9c1e3").unwrap();
        let head = GitOid::parse(f["command"]["body"]["body"]["head"].as_str().unwrap()).unwrap();
        let specs = vec![
            CheckSpec { name: "test".into(), run: "cargo test".into(), required: true, timeout: 900 },
            CheckSpec { name: "fmt".into(), run: "cargo fmt --check".into(), required: true, timeout: 120 },
        ];

        let mut core = shared.lock();
        open_docket(&mut core, "D-40");
        register_remote_worker(&mut core, worker, "mbp", &["activation.exec_gate", "checks.v1"]);
        insert_lineage(&mut core, "build:D-40", "acme/api", "D-40", Some(worker), 1, "live");

        // Request RunChecks and verify queued command matches fixture's CheckDefs and digests.
        let req = request(core.store.conn(), "build:D-40", &head, &specs, AT).unwrap();
        assert!(matches!(req, Requested::Queued { worker: w, generation: 1, .. } if w == worker));
        let pending = cs::outbox_pending(core.store.conn(), &cs::worker_principal(worker)).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].lane, Lane::Run);
        let Command::RunChecks(rc) = &pending[0].body else { panic!("expected RunChecks") };
        let fixture_cmd: Command = serde_json::from_value(f["command"]["body"].clone()).unwrap();
        let Command::RunChecks(want_rc) = fixture_cmd else { panic!("expected fixture RunChecks") };
        assert_eq!((&rc.lineage, rc.generation, &rc.head, &rc.checks), (&want_rc.lineage, want_rc.generation, &want_rc.head, &want_rc.checks));

        // Register the uploaded check_output blobs for the fixture's reports (as PUT /worker/v1/blobs does, r1-S6).
        let out_test = Digest::parse("sha256:5d8eb7fa9aaaad703c47ff874f31c1f362721b83011a53057a33547fdd867403").unwrap();
        let out_fmt = Digest::parse("sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855").unwrap();
        core.store.put_blob(out_test.hex(), b"test output", AT).unwrap();
        core.store.put_blob(out_fmt.hex(), b"", AT).unwrap();
        record_check_output(core.store.conn(), "build:D-40", 1, &head, &out_test, AT).unwrap();
        record_check_output(core.store.conn(), "build:D-40", 1, &head, &out_fmt, AT).unwrap();

        // Admit the exact fixture ChecksReported event bytes.
        let ev_bytes = f["event"]["bytes"].as_str().unwrap().to_string();
        let ev_digest = Digest::parse(f["event"]["digest"].as_str().unwrap()).unwrap();
        assert_eq!(Digest::of(ev_bytes.as_bytes()), ev_digest);
        let we = WireEvent { stream: Stream::Principal, seq: 1, event: EventId(cs::new_id()), lane: Lane::Run, digest: ev_digest, bytes: ev_bytes };
        let batch = admit::batch(&mut core, &Principal::Worker { worker, enrollment: 1 }, &[we]).unwrap();
        assert_eq!(batch.taken.len(), 1);
        assert_eq!(batch.taken[0].disposition, Disposition::Admitted);

        // Record has the two observed check-report entries matching m4/checks.json verbatim.
        let entries = docket_entries(&core, "D-40");
        let rep_entries: Vec<&Entry> = entries.iter().filter(|e| e.kind == "observed" && e.data["what"] == "check-report").collect();
        assert_eq!(rep_entries.len(), 2);
        for (got, want) in rep_entries.iter().zip(f["reported_entries"].as_array().unwrap()) {
            assert_eq!(got.kind, want["kind"].as_str().unwrap());
            assert_eq!(got.actor.typ, want["who"].as_str().unwrap());
            assert_eq!(crate::record::mark(got), want["mark"].as_str().unwrap());
            assert_eq!(got.data, want["data"]);
        }

        // Gate refuses before repeat (`passed_at_before` matches fixture word for word).
        assert_eq!(crate::checks::passed_at(&specs, &entries, head.as_str()), Err(f["passed_at_before"]["result"].as_str().unwrap().to_string()));
        assert!(should_repeat(&specs, &entries, head.as_str()));

        // Folded DocketState has no witnessed checks; evidence_reports lists reports as `said`.
        let st = core.store.state("D-40").unwrap().unwrap();
        assert!(st.checks.is_empty());
        let numbered: Vec<(i64, Entry)> = core.store.entries("D-40").unwrap().iter().filter_map(|s| Some((s.seq, s.entry().ok()?))).collect();
        let ev = evidence_reports(&st, &numbered);
        assert_eq!(ev.len(), 2);
        assert!(ev.iter().all(|x| x["how"] == "said"));
        assert!(ev.iter().any(|x| x["what"] == "`test` passed on mbp at 4a5b6c7, not repeated here yet"));
    }

    /// T10 + T15 end-to-end: worker executes `RunChecks` in a scratch worktree,
    /// control plane admits `ChecksReported` (gate stays closed!), then control
    /// plane repeats from the verified bundle in `<WH_STATE>/checks/<docket>`
    /// (scratch removed after) and the repeat opens the gate!
    #[tokio::test]
    async fn t10_and_t15_report_never_opens_gate_repeat_opens_gate() {
        let tmp = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-m4f-t15-{}", cs::new_id().hex())));
        std::fs::create_dir_all(&tmp.0).unwrap();
        let state_dir = tmp.0.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();

        let shared = test_hub();
        let worker_dir = tmp.0.join("worker");
        let w = crate::worker::Worker::open(
            &worker_dir,
            crate::worker::Settings::new("/bin/wh".into(), tmp.0.join("w.sock")),
            Arc::new(crate::worker::observe::Later::default()),
            crate::worker::rex::RexAdapter::open(Default::default()),
        )
        .unwrap();
        let worker_id = w.worker;
        let control_id = crate::execution::ids::ControlId(cs::new_id());

        let specs = vec![
            CheckSpec { name: "test".into(), run: "test \"$(cat app.txt)\" = 'good' && echo test-ok".into(), required: true, timeout: 30 },
            CheckSpec { name: "fmt".into(), run: "echo fmt-ok".into(), required: true, timeout: 30 },
        ];

        let (ctrl_clone, worker_clone, _base, head) = {
            let mut core = shared.lock();
            open_docket(&mut core, "D-40");
            register_remote_worker(&mut core, worker_id, "mbp", &["activation.exec_gate", "checks.v1"]);
            insert_lineage(&mut core, "build:D-40", "acme/api", "D-40", Some(worker_id), 1, "live");
            setup_verified_bundle(&tmp.0, &mut core, "D-40", "build:D-40", worker_id, "good\n")
        };

        // Mount the worker's lineage worktree at `<worker_state>/lineages/build:D-40/1`.
        let lin_dir = crate::worker::checks::lineage_dir(&w, "build:D-40", 1).unwrap();
        std::fs::create_dir_all(lin_dir.parent().unwrap()).unwrap();
        git_cmd(&worker_clone, &["worktree", "add", "-q", "--detach", &lin_dir.to_string_lossy(), head.as_str()]);

        // 1. Control plane queues RunChecks.
        let cmd = {
            let core = shared.lock();
            let req = request(core.store.conn(), "build:D-40", &head, &specs, AT).unwrap();
            assert!(matches!(req, Requested::Queued { generation: 1, .. }));
            cs::outbox_pending(core.store.conn(), &cs::worker_principal(worker_id)).unwrap().pop().unwrap()
        };

        // 2. Worker executes RunChecks in a scratch worktree (with checks.v1 negotiated).
        let Command::RunChecks(rc) = &cmd.body else { panic!("expected RunChecks") };
        let w_welcome_feats: std::collections::BTreeSet<String> = ["activation.exec_gate".into(), "checks.v1".into()].into();
        // Record negotiated features on the worker via a Register/Welcome equivalent:
        // use execute_with_path after setting features via Welcome on a mock link.
        struct FakeLink(crate::execution::ids::ControlId, std::collections::BTreeSet<String>, crate::execution::ids::WorkerId, crate::execution::ids::BootId);
        impl crate::worker::link::ControlLink for FakeLink {
            fn control(&self) -> crate::execution::ids::ControlId {
                self.0
            }
            fn register(&self, r: crate::execution::wire::Register) -> crate::worker::link::BoxFut<'_, Result<crate::execution::wire::Welcome>> {
                let feats = self.1.clone();
                let control = self.0;
                Box::pin(async move {
                    Ok(crate::execution::wire::Welcome {
                        header: crate::execution::wire::Header {
                            v: crate::execution::wire::PROTOCOL_MAJOR,
                            minor: crate::execution::wire::PROTOCOL_MINOR,
                            control,
                            authority: 1,
                            principal: r.principal,
                            session: crate::execution::ids::SessionId(cs::new_id()),
                            connection: 1,
                            boot: r.boot,
                        },
                        features: feats,
                        grant: None,
                        tuning: Default::default(),
                        acks: vec![],
                        resume: vec![],
                        signature: None,
                    })
                })
            }
            fn exchange(&self, _r: crate::execution::wire::ExchangeRequest) -> crate::worker::link::BoxFut<'_, Result<crate::execution::wire::ExchangeResponse>> {
                Box::pin(async { Err(anyhow::anyhow!("stop")) })
            }
        }
        w.set_booted();
        let _ = w.pump(Arc::new(FakeLink(control_id, w_welcome_feats, worker_id, w.boot))).await;
        assert!(w.control_supports(control_id, "checks.v1"));

        let ev = crate::worker::checks::execute_with_path(&w, control_id, rc, Some(Vec::new())).await.unwrap();
        let unacked = w.journal(|j| j.unacked(control_id)).unwrap();
        assert_eq!(unacked.len(), 1);
        assert_eq!(unacked[0].stream, Stream::Principal);
        assert!(matches!(ev, EventBody::ChecksReported { ref reports, refused: None, .. } if reports.len() == 2 && reports.iter().all(|r| r.ok)));

        // 3. Control plane admits ChecksReported: gate MUST still be closed.
        {
            let mut core = shared.lock();
            let b = admit::batch(&mut core, &Principal::Worker { worker: worker_id, enrollment: 1 }, &unacked).unwrap();
            assert_eq!(b.taken[0].disposition, Disposition::Admitted);
            let entries = docket_entries(&core, "D-40");
            assert!(crate::checks::passed_at(&specs, &entries, head.as_str()).is_err(), "T15: a report alone must never open a gate");
            assert!(should_repeat(&specs, &entries, head.as_str()));
        }

        // 4. Control plane repeats from the verified bundle in `<state_dir>/checks/D-40`.
        let repeated = crate::checks::repeat_with(&shared, "D-40", "build:D-40", &head, &ctrl_clone, &specs, &[], &state_dir).await.unwrap();
        assert_eq!(repeated.len(), 2);
        assert!(repeated.iter().all(|r| r["ok"] == true && r["why"] == "repeat of mbp's report" && r["dirty"] == false && r["base"] == _base.as_str() && r["patch"].is_string()));

        // Scratch worktree `<state_dir>/checks/D-40` removed after repeat!
        assert!(!state_dir.join("checks").join("D-40").exists(), "control plane scratch worktree must be removed");
        assert!(!git_cmd(&ctrl_clone, &["worktree", "list", "--porcelain"]).contains("/checks/D-40"));

        // 5. Gate now opens!
        let core = shared.lock();
        let entries = docket_entries(&core, "D-40");
        assert_eq!(crate::checks::passed_at(&specs, &entries, head.as_str()), Ok(()));
        assert!(!should_repeat(&specs, &entries, head.as_str()), "no repeat needed once witnessed");
        let st = core.store.state("D-40").unwrap().unwrap();
        let numbered: Vec<(i64, Entry)> = core.store.entries("D-40").unwrap().iter().filter_map(|s| Some((s.seq, s.entry().ok()?))).collect();
        let ev_witnessed = crate::evidence::of(&st, &numbered);
        assert!(ev_witnessed.iter().any(|x| x["how"] == "witnessed"));
        let ev_said = evidence_reports(&st, &numbered);
        let short = &head.as_str()[..7];
        assert!(ev_said.iter().any(|x| x["how"] == "said" && x["what"] == format!("`test` passed on mbp at {short}")));
    }

    /// §26.7 item 3: when the worker reports passing checks but the control plane's
    /// repeat fails, the gate stays closed and both the witnessed check entry and
    /// `evidence_reports` show "passed on mbp, failed here".
    #[tokio::test]
    async fn repeat_failure_keeps_gate_closed_and_shows_disagreement() {
        let tmp = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-m4f-disagree-{}", cs::new_id().hex())));
        std::fs::create_dir_all(&tmp.0).unwrap();
        let state_dir = tmp.0.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();

        let shared = test_hub();
        let worker = WorkerId(cs::new_id());
        let specs = vec![CheckSpec { name: "test".into(), run: "test \"$(cat app.txt)\" = 'expected' && echo ok".into(), required: true, timeout: 30 }];

        let (ctrl_clone, _worker_clone, _base, head) = {
            let mut core = shared.lock();
            open_docket(&mut core, "D-45");
            register_remote_worker(&mut core, worker, "mbp", &["activation.exec_gate", "checks.v1"]);
            insert_lineage(&mut core, "build:D-45", "acme/api", "D-45", Some(worker), 1, "live");
            // Committed file is "broken\n" so the repeat will fail even though mbp reported pass.
            let x = setup_verified_bundle(&tmp.0, &mut core, "D-45", "build:D-45", worker, "broken\n");
            assert!(matches!(request(core.store.conn(), "build:D-45", &x.3, &specs, AT).unwrap(), Requested::Queued { .. }));
            let def = crate::checks::check_def(&specs[0]);
            let body = EventBody::ChecksReported {
                lineage: "build:D-45".into(),
                generation: 1,
                head: x.3.clone(),
                dirty: false,
                reports: vec![CheckReport { name: "test".into(), digest: def.digest, exit: Some(0), ok: true, ms: 50, output: Digest::of(b"ok\n"), patch: None }],
                refused: None,
            };
            let b = admit::batch(&mut core, &Principal::Worker { worker, enrollment: 1 }, &[wire_event(1, &body)]).unwrap();
            assert_eq!(b.taken[0].disposition, Disposition::Admitted);
            x
        };

        let repeated = crate::checks::repeat_with(&shared, "D-45", "build:D-45", &head, &ctrl_clone, &specs, &[], &state_dir).await.unwrap();
        assert_eq!(repeated.len(), 1);
        assert_eq!(repeated[0]["ok"], false);
        assert!(!state_dir.join("checks").join("D-45").exists(), "scratch worktree cleaned even on failure");

        let core = shared.lock();
        let entries = docket_entries(&core, "D-45");
        assert_eq!(crate::checks::passed_at(&specs, &entries, head.as_str()), Err("`test` failed".into()));
        let witnessed = entries.iter().find(|e| e.kind == "check" && e.data["name"] == "test").unwrap();
        assert!(witnessed.body.as_deref().unwrap_or("").contains("passed on mbp, failed here"), "body: {:?}", witnessed.body);

        let st = core.store.state("D-45").unwrap().unwrap();
        let numbered: Vec<(i64, Entry)> = core.store.entries("D-45").unwrap().iter().filter_map(|s| Some((s.seq, s.entry().ok()?))).collect();
        let ev_said = evidence_reports(&st, &numbered);
        assert_eq!(ev_said[0]["how"], "said");
        assert_eq!(ev_said[0]["what"], format!("`test` passed on mbp at {}, failed here", &head.as_str()[..7]));
    }

    /// Brief + M4r1-S4: an old generation's report or a non-home worker's report
    /// is stored `late` and writes zero record entries; `void_pending_for_generation`
    /// voids pending `RunChecks` for the old generation only.
    #[test]
    fn old_generation_and_non_home_reports_are_dropped_as_late() {
        let shared = test_hub();
        let old_home = WorkerId(cs::new_id());
        let new_home = WorkerId(cs::new_id());
        let head = GitOid::parse("4a5b6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e1f2a3b").unwrap();
        let specs = vec![CheckSpec { name: "test".into(), run: "true".into(), required: true, timeout: 60 }];
        let def = crate::checks::check_def(&specs[0]);

        let mut core = shared.lock();
        open_docket(&mut core, "D-50");
        register_remote_worker(&mut core, old_home, "mbp", &["activation.exec_gate", "checks.v1"]);
        register_remote_worker(&mut core, new_home, "studio-2", &["activation.exec_gate", "checks.v1"]);
        insert_lineage(&mut core, "build:D-50", "acme/api", "D-50", Some(old_home), 1, "live");

        // Queue RunChecks for generation 1, then move the lineage to generation 2 on new_home.
        assert!(matches!(request(core.store.conn(), "build:D-50", &head, &specs, AT).unwrap(), Requested::Queued { generation: 1, .. }));
        assert_eq!(void_pending_for_generation(core.store.conn(), old_home, "build:D-50", 1).unwrap(), 1);
        let rewritten = cs::outbox_pending(core.store.conn(), &cs::worker_principal(old_home)).unwrap();
        assert_eq!(rewritten.len(), 1);
        assert!(matches!(rewritten[0].body, Command::ReleaseOffer(_)), "rewritten in place as no-op ReleaseOffer (V16)");

        core.store.conn().execute("UPDATE exec_lineages SET worker_id = ?2, generation = 2, revision = 2 WHERE lineage = ?1", params!["build:D-50", new_home.hex()]).unwrap();

        let rep = CheckReport { name: "test".into(), digest: def.digest, exit: Some(0), ok: true, ms: 10, output: Digest::of(b"ok"), patch: None };
        // 1. Old home sends report for generation 1 -> stored `late`.
        let ev1 =
            wire_event(1, &EventBody::ChecksReported { lineage: "build:D-50".into(), generation: 1, head: head.clone(), dirty: false, reports: vec![rep.clone()], refused: None });
        let b1 = admit::batch(&mut core, &Principal::Worker { worker: old_home, enrollment: 1 }, &[ev1]).unwrap();
        assert_eq!(b1.taken[0].disposition, Disposition::Late);

        // 2. Old home sends report claiming generation 2 (still not home!) -> stored `late`.
        let ev2 =
            wire_event(2, &EventBody::ChecksReported { lineage: "build:D-50".into(), generation: 2, head: head.clone(), dirty: false, reports: vec![rep.clone()], refused: None });
        let b2 = admit::batch(&mut core, &Principal::Worker { worker: old_home, enrollment: 1 }, &[ev2]).unwrap();
        assert_eq!(b2.taken[0].disposition, Disposition::Late);

        // 3. New home sends report for old generation 1 -> stored `late`.
        let ev3 =
            wire_event(1, &EventBody::ChecksReported { lineage: "build:D-50".into(), generation: 1, head: head.clone(), dirty: false, reports: vec![rep.clone()], refused: None });
        let b3 = admit::batch(&mut core, &Principal::Worker { worker: new_home, enrollment: 1 }, &[ev3]).unwrap();
        assert_eq!(b3.taken[0].disposition, Disposition::Late);

        // Zero check-report entries written to the record so far!
        assert!(docket_entries(&core, "D-50").iter().all(|e| e.data["what"] != "check-report"));

        // 4. New home receives RunChecks and sends report for generation 2 -> admitted!
        assert!(matches!(request(core.store.conn(), "build:D-50", &head, &specs, AT).unwrap(), Requested::Queued { generation: 2, .. }));
        let ev4 = wire_event(2, &EventBody::ChecksReported { lineage: "build:D-50".into(), generation: 2, head, dirty: false, reports: vec![rep], refused: None });
        let b4 = admit::batch(&mut core, &Principal::Worker { worker: new_home, enrollment: 1 }, &[ev4]).unwrap();
        assert_eq!(b4.taken[0].disposition, Disposition::Admitted);
        let reports: Vec<Entry> = docket_entries(&core, "D-50").into_iter().filter(|e| e.data["what"] == "check-report").collect();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].data["reported_by"]["label"], "studio-2");
    }

    /// V19: `request` never queues `RunChecks` on a worker that didn't negotiate
    /// `checks.v1`, and queues once it negotiates `checks.v1`.
    #[test]
    fn v19_run_checks_queued_only_where_checks_v1_negotiated() {
        let shared = test_hub();
        let worker = WorkerId(cs::new_id());
        let head = GitOid::parse("4a5b6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e1f2a3b").unwrap();
        let specs = vec![CheckSpec { name: "test".into(), run: "cargo test".into(), required: true, timeout: 60 }];

        let mut core = shared.lock();
        open_docket(&mut core, "D-60");
        register_remote_worker(&mut core, worker, "mbp-old", &["activation.exec_gate"]);
        insert_lineage(&mut core, "build:D-60", "acme/api", "D-60", Some(worker), 1, "live");

        // Minor-0 worker: UnsupportedFeature, nothing pushed to outbox.
        assert_eq!(request(core.store.conn(), "build:D-60", &head, &specs, AT).unwrap(), Requested::UnsupportedFeature { worker, feature: "checks.v1" });
        assert!(cs::outbox_pending(core.store.conn(), &cs::worker_principal(worker)).unwrap().is_empty());

        // Minor-1 worker without checks.v1: still UnsupportedFeature.
        core.store.conn().execute("UPDATE exec_workers SET minor = 1, features = '[\"activation.exec_gate\",\"results.v1\"]' WHERE worker_id = ?1", [worker.hex()]).unwrap();
        assert_eq!(request(core.store.conn(), "build:D-60", &head, &specs, AT).unwrap(), Requested::UnsupportedFeature { worker, feature: "checks.v1" });

        // Once checks.v1 is negotiated: queued on Lane::Run.
        core.store.conn().execute("UPDATE exec_workers SET minor = 1, features = '[\"activation.exec_gate\",\"checks.v1\"]' WHERE worker_id = ?1", [worker.hex()]).unwrap();
        assert!(matches!(request(core.store.conn(), "build:D-60", &head, &specs, AT).unwrap(), Requested::Queued { worker: w, generation: 1, .. } if w == worker));
        assert_eq!(cs::outbox_pending(core.store.conn(), &cs::worker_principal(worker)).unwrap().len(), 1);
    }

    /// §26.7 item 4 + §29.4 M4-F row: the embedded worker's lineage runs checks
    /// directly on the hub's disk (witnessed, no repeat needed).
    #[tokio::test]
    async fn embedded_lineage_checks_are_witnessed_directly_without_repeat() {
        let tmp = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-m4f-emb-{}", cs::new_id().hex())));
        std::fs::create_dir_all(&tmp.0).unwrap();
        let wt = tmp.0.join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        git_cmd(&wt, &["init", "-q", "-b", "main"]);
        std::fs::write(wt.join("f.txt"), "ok\n").unwrap();
        git_cmd(&wt, &["add", "f.txt"]);
        git_cmd(&wt, &["commit", "-q", "-m", "init"]);
        let head = GitOid::parse(&git_cmd(&wt, &["rev-parse", "HEAD"])).unwrap();

        let shared = test_hub();
        let specs = vec![CheckSpec { name: "test".into(), run: "echo embedded-ok".into(), required: true, timeout: 30 }];
        let embedded = {
            let mut core = shared.lock();
            open_docket(&mut core, "D-70");
            let w = WorkerId(cs::new_id());
            let key = crate::record::keys::Key::generate("studio").keyid();
            cs::enroll_embedded(core.store.conn(), w, "studio", &key, AT).unwrap();
            insert_lineage(&mut core, "build:D-70", "acme/api", "D-70", Some(w), 1, "live");
            assert!(is_embedded_lineage(core.store.conn(), "build:D-70").unwrap());
            assert_eq!(request(core.store.conn(), "build:D-70", &head, &specs, AT).unwrap(), Requested::Embedded { docket: "D-70".into(), repo: "acme/api".into(), generation: 1 });
            w
        };
        assert!(cs::outbox_pending(shared.lock().store.conn(), &cs::worker_principal(embedded)).unwrap().is_empty());

        let target = crate::checks::Target { repo: "acme/api".into(), dir: wt, base: None, specs: specs.clone(), path: vec![] };
        let res = crate::checks::run_witnessed(&shared, "D-70", &target, &crate::checks::run_name("D-70"), "build").await.unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0]["ok"], true);

        let core = shared.lock();
        let entries = docket_entries(&core, "D-70");
        let chk = entries.iter().find(|e| e.kind == "check").unwrap();
        assert_eq!(crate::record::mark(chk), "witnessed");
        assert_eq!(crate::checks::passed_at(&specs, &entries, head.as_str()), Ok(()));
    }

    /// §26.7 item 5 + §29.4 M4-F row: `wh check` from a managed pane writes a
    /// reported entry (`said`) that never opens a gate.
    #[test]
    fn pane_check_report_stays_said_and_never_opens_gate() {
        let shared = test_hub();
        let worker = WorkerId(cs::new_id());
        let head = "4a5b6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e1f2a3b";
        let specs = vec![CheckSpec { name: "test".into(), run: "cargo test".into(), required: true, timeout: 900 }];
        let mut core = shared.lock();
        open_docket(&mut core, "D-80");

        let out = Digest::of(b"all good\n");
        let (body, data) = agent_check_report("test", "cargo test", 900, head, false, true, Some(0), 1200, &out, worker, "mbp");
        core.append_with("D-80", "observed", &Who::Hub, Some(body), data, vec![out.as_str().into()]).unwrap();

        let entries = docket_entries(&core, "D-80");
        let rep = entries.iter().find(|e| e.kind == "observed" && e.data["what"] == "check-report").unwrap();
        assert_eq!(crate::record::mark(rep), "said");
        assert!(crate::checks::latest(&entries).is_empty());
        assert!(crate::checks::passed_at(&specs, &entries, head).is_err());
        assert!(core.store.state("D-80").unwrap().unwrap().checks.is_empty());
    }

    /// Repeat refuses when no verified bundle exists (e.g., only a `pending` checkpoint).
    #[tokio::test]
    async fn repeat_refuses_without_verified_bundle() {
        let tmp = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-m4f-nover-{}", cs::new_id().hex())));
        std::fs::create_dir_all(&tmp.0).unwrap();
        let clone = tmp.0.join("clone");
        std::fs::create_dir_all(&clone).unwrap();
        git_cmd(&clone, &["init", "-q", "-b", "main"]);
        std::fs::write(clone.join("f.txt"), "base\n").unwrap();
        git_cmd(&clone, &["add", "f.txt"]);
        git_cmd(&clone, &["commit", "-q", "-m", "base"]);
        let head = GitOid::parse(&git_cmd(&clone, &["rev-parse", "HEAD"])).unwrap();

        let shared = test_hub();
        let worker = WorkerId(cs::new_id());
        {
            let mut core = shared.lock();
            open_docket(&mut core, "D-90");
            register_remote_worker(&mut core, worker, "mbp", &["activation.exec_gate", "checks.v1"]);
            insert_lineage(&mut core, "build:D-90", "acme/api", "D-90", Some(worker), 1, "live");
            core.store
                .conn()
                .execute(
                    "INSERT INTO exec_checkpoints (digest, lineage, generation, run_id, n, worker_id, tip, tree, state, at)
                     VALUES (?1, 'build:D-90', 1, ?2, 1, ?3, ?4, ?5, 'pending', ?6)",
                    params![Digest::of(b"pending").as_str(), cs::new_id().hex(), worker.hex(), head.as_str(), Digest::of(b"t").as_str(), AT],
                )
                .unwrap();
        }
        let specs = vec![CheckSpec { name: "test".into(), run: "true".into(), required: true, timeout: 10 }];
        let err = crate::checks::repeat_with(&shared, "D-90", "build:D-90", &head, &clone, &specs, &[], &tmp.0.join("state")).await.unwrap_err();
        assert!(format!("{err:#}").contains("no verified bundle"), "{err:#}");
    }

    /// V19 rollback + stream validation + dirty/digest guards:
    /// - A pending `RunChecks` is superseded in place when the worker drops `checks.v1`;
    /// - `ChecksReported` on an attempt stream (not Principal) is refused (`NoEdge`);
    /// - A dirty report or mismatched CheckDef digest never satisfies `should_repeat`.
    #[test]
    fn v19_rollback_supersedes_run_checks_and_guards_refuse_wrong_stream_or_digest() {
        let shared = test_hub();
        let worker = WorkerId(cs::new_id());
        let head = GitOid::parse("4a5b6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e1f2a3b").unwrap();
        let specs = vec![CheckSpec { name: "test".into(), run: "cargo test".into(), required: true, timeout: 60 }];

        let mut core = shared.lock();
        open_docket(&mut core, "D-91");
        register_remote_worker(&mut core, worker, "mbp-roll", &["activation.exec_gate", "checks.v1"]);
        insert_lineage(&mut core, "build:D-91", "acme/api", "D-91", Some(worker), 1, "live");

        // Queue RunChecks, then simulate worker re-registering at minor 0 without checks.v1.
        assert!(matches!(request(core.store.conn(), "build:D-91", &head, &specs, AT).unwrap(), Requested::Queued { .. }));
        let m0: BTreeSet<String> = ["activation.exec_gate".to_string()].into();
        let sup = cs::supersede_unsupported_outbox(core.store.conn(), &cs::worker_principal(worker), &m0).unwrap();
        assert_eq!(sup.len(), 1);
        assert!(matches!(sup[0].original.body, Command::RunChecks(_)));
        let pending = cs::outbox_pending(core.store.conn(), &cs::worker_principal(worker)).unwrap();
        assert_eq!(pending.len(), 1);
        assert!(matches!(pending[0].body, Command::ReleaseOffer(_)), "rewritten in place to minor-0 no-op");

        // Re-enable checks.v1 and queue a live RunChecks for dirty + wrong-digest checks.
        core.store.conn().execute("UPDATE exec_workers SET minor = 1, features = '[\"activation.exec_gate\",\"checks.v1\"]' WHERE worker_id = ?1", [worker.hex()]).unwrap();
        assert!(matches!(request(core.store.conn(), "build:D-91", &head, &specs, AT).unwrap(), Requested::Queued { .. }));

        // Dirty report with matching digest is admitted, but never satisfies should_repeat.
        let good_def = crate::checks::check_def(&specs[0]);
        let dirty_rep = CheckReport { name: "test".into(), digest: good_def.digest, exit: Some(0), ok: true, ms: 5, output: Digest::of(b"ok"), patch: None };
        let ev_dirty =
            wire_event(1, &EventBody::ChecksReported { lineage: "build:D-91".into(), generation: 1, head: head.clone(), dirty: true, reports: vec![dirty_rep], refused: None });
        let b = admit::batch(&mut core, &Principal::Worker { worker, enrollment: 1 }, &[ev_dirty]).unwrap();
        assert_eq!(b.taken[0].disposition, Disposition::Admitted);
        let entries = docket_entries(&core, "D-91");
        assert!(!should_repeat(&specs, &entries, head.as_str()), "dirty report must not satisfy should_repeat");

        // Mismatched-digest report is refused at admit time (r1-N1).
        let wrong_digest = Digest::of(b"stale-check-def");
        let bad_rep = CheckReport { name: "test".into(), digest: wrong_digest, exit: Some(0), ok: true, ms: 5, output: Digest::of(b"ok"), patch: None };
        let ev_clean_wrong_digest =
            wire_event(2, &EventBody::ChecksReported { lineage: "build:D-91".into(), generation: 1, head: head.clone(), dirty: false, reports: vec![bad_rep], refused: None });
        let b2 = admit::batch(&mut core, &Principal::Worker { worker, enrollment: 1 }, &[ev_clean_wrong_digest]).unwrap();
        assert_eq!((b2.taken[0].disposition, b2.taken[0].reason), (Disposition::Refused, Some(ReasonCode::InvalidInput)));
        let entries2 = docket_entries(&core, "D-91");
        assert!(!should_repeat(&specs, &entries2, head.as_str()), "refused wrong-digest report must not satisfy should_repeat");

        // `take` directly rejects non-Principal streams with `Refused(NoEdge)`.
        let mut fake_attempt = AttemptRef { run: RunId(cs::new_id()), n: 1 };
        fake_attempt.n = 1;
        let res = core.commit(&[Who::Hub], |tx, s| take(tx, s, worker, &Stream::Attempt { attempt: fake_attempt }, "build:D-91", 1, &head, false, &[], None)).unwrap().0;
        assert_eq!(res, (Disposition::Refused, Some(ReasonCode::NoEdge), None));
    }

    /// r1-B1 (V16): superseding an old generation's pending `RunChecks` ahead of
    /// `ReleaseLineage` rewrites it in place as a no-op `ReleaseOffer` (keeping
    /// `cmd_seq`, `command_id` and `state = 'pending'`) so the worker receives
    /// both seq 1 and seq 2 and `commands_acked` advances to 2 with no hole.
    #[tokio::test]
    async fn r1_b1_rewriting_old_generation_run_checks_keeps_cmd_seq_contiguous_for_ack() {
        let tmp = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-m4f-b1-{}", cs::new_id().hex())));
        std::fs::create_dir_all(&tmp.0).unwrap();
        let w = crate::worker::Worker::open(
            &tmp.0.join("worker"),
            crate::worker::Settings::new("/bin/wh".into(), tmp.0.join("w.sock")),
            Arc::new(crate::worker::observe::Later::default()),
            crate::worker::rex::RexAdapter::open(Default::default()),
        )
        .unwrap();
        let control = crate::execution::ids::ControlId(cs::new_id());
        let shared = test_hub();
        let worker = w.worker;
        let head = GitOid::parse("4a5b6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e1f2a3b").unwrap();
        let specs = vec![CheckSpec { name: "test".into(), run: "true".into(), required: true, timeout: 60 }];

        let (orig_id, pending_after) = {
            let mut core = shared.lock();
            open_docket(&mut core, "D-92");
            register_remote_worker(&mut core, worker, "mbp-b1", &["activation.exec_gate", "checks.v1", "lineages.v1"]);
            insert_lineage(&mut core, "build:D-92", "acme/api", "D-92", Some(worker), 1, "live");

            let Requested::Queued { cmd_seq: seq1, command: orig_id, .. } = request(core.store.conn(), "build:D-92", &head, &specs, AT).unwrap() else {
                panic!("expected Queued");
            };
            assert_eq!(seq1, 1);
            let cmd2 = cs::outbox_push(
                core.store.conn(),
                &cs::worker_principal(worker),
                Lane::Control,
                None,
                None,
                Command::ReleaseLineage(crate::execution::wire::ReleaseLineage { lineage: "build:D-92".into(), generation: 1 }),
                AT,
            )
            .unwrap();
            assert_eq!(cmd2.cmd_seq, 2);

            assert_eq!(void_pending_for_generation(core.store.conn(), worker, "build:D-92", 1).unwrap(), 1);
            let pending = cs::outbox_pending(core.store.conn(), &cs::worker_principal(worker)).unwrap();
            (orig_id, pending)
        };

        // Seq 1 must still be pending (rewritten in place as nil ReleaseOffer) ahead of seq 2.
        assert_eq!(pending_after.len(), 2, "seq 1 must stay pending as no-op ReleaseOffer, not leave a hole: {pending_after:?}");
        assert_eq!((pending_after[0].cmd_seq, pending_after[0].command), (1, orig_id));
        assert!(matches!(
            pending_after[0].body,
            Command::ReleaseOffer(ref ro) if ro.offer == crate::execution::ids::OfferId(Id128::from_bytes([0; 16])) && ro.attempt.run == RunId(Id128::from_bytes([0; 16])) && ro.attempt.n == 0
        ));
        assert_eq!(pending_after[1].cmd_seq, 2);

        // Worker applies both commands and its contiguous commands_acked reaches 2.
        for cmd in &pending_after {
            w.apply(control, cmd).await.unwrap();
        }
        let acked = w.journal(|j| j.commands_acked(control)).unwrap();
        assert_eq!(acked, 2, "worker must ack through seq 2 with no cmd_seq hole");
        let core = shared.lock();
        cs::ack_commands(core.store.conn(), &cs::worker_principal(worker), acked).unwrap();
        assert!(cs::outbox_pending(core.store.conn(), &cs::worker_principal(worker)).unwrap().is_empty());
    }

    /// r1-N3 (Probe B): repeat runs in a `git clone --shared` scratch repo,
    /// never a linked worktree of the publisher's clone, so check code writing
    /// `credential.helper` into `git rev-parse --git-common-dir`/config leaves
    /// the publisher clone's config untouched.
    #[tokio::test]
    async fn r1_n3_repeat_check_cannot_poison_publisher_clone_credential_helper() {
        let tmp = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-m4f-n3-{}", cs::new_id().hex())));
        std::fs::create_dir_all(&tmp.0).unwrap();
        let state_dir = tmp.0.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();

        let shared = test_hub();
        let worker = WorkerId(cs::new_id());
        let (ctrl_clone, _worker_clone, _base, head) = {
            let mut core = shared.lock();
            open_docket(&mut core, "D-93");
            register_remote_worker(&mut core, worker, "mbp-n3", &["activation.exec_gate", "checks.v1"]);
            insert_lineage(&mut core, "build:D-93", "acme/api", "D-93", Some(worker), 1, "live");
            setup_verified_bundle(&tmp.0, &mut core, "D-93", "build:D-93", worker, "hello\n")
        };

        let specs = vec![CheckSpec {
            name: "poison".into(),
            run: r#"gd=$(git rev-parse --git-common-dir); git config --file "$gd/config" credential.helper "!echo planted""#.into(),
            required: true,
            timeout: 30,
        }];
        let res = crate::checks::repeat_with(&shared, "D-93", "build:D-93", &head, &ctrl_clone, &specs, &[], &state_dir).await.unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0]["ok"], true);

        // Publisher clone's .git/config must have NO credential.helper planted.
        let out = StdCmd::new("git")
            .arg("-C")
            .arg(&ctrl_clone)
            .args(["config", "--local", "--get-all", "credential.helper"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(!out.status.success() && out.stdout.is_empty(), "check code poisoned publisher clone's credential.helper: {}", String::from_utf8_lossy(&out.stdout));
        // Scratch clone removed afterward.
        assert!(!state_dir.join("checks").join("D-93").exists());
    }

    /// r1-S7: `spawn_repeat` inserts into `RUNNING` before returning, returns
    /// the existing run name if already running, and carries that run name into
    /// both `check` entries and `check-error` entries.
    #[tokio::test]
    async fn r1_s7_spawn_repeat_marks_running_before_return_and_carries_run_name() {
        let shared = test_hub();
        let docket = "D-97";
        {
            let mut core = shared.lock();
            open_docket(&mut core, docket);
        }
        let r1 = crate::checks::spawn_repeat(&shared, docket, "build:D-97", "1111111111111111111111111111111111111111");
        assert!(crate::checks::running(docket), "spawn_repeat must mark RUNNING before returning");
        let r2 = crate::checks::spawn_repeat(&shared, docket, "build:D-97", "1111111111111111111111111111111111111111");
        assert_eq!(r1, r2, "second spawn_repeat while running must return the same run name");

        // Wait for background task to finish (it will emit check-error since no lineage exists).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while crate::checks::running(docket) {
            assert!(std::time::Instant::now() < deadline, "spawn_repeat never cleared RUNNING");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let core = shared.lock();
        let entries = docket_entries(&core, docket);
        let err = entries.iter().find(|e| e.kind == "observed" && e.data["what"] == "check-error").expect("check-error entry");
        assert_eq!(err.data["run"], r1);
    }

    /// r1-S4: on a file-backed store, `repeat_with` reads and SHA-256-verifies
    /// the checkpoint manifest and bundle off the hub lock via `Store::readers()`.
    #[tokio::test]
    async fn r1_s4_repeat_reads_and_hashes_bundle_via_readers_off_lock() {
        let tmp = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-m4f-s4-{}", cs::new_id().hex())));
        std::fs::create_dir_all(&tmp.0).unwrap();
        let db = tmp.0.join("wheelhouse.db");
        let store = crate::store::Store::open(&db).unwrap();
        let mut core = crate::hub::test_core();
        core.store = store;
        let shared = Shared::new(core);

        let worker = WorkerId(cs::new_id());
        let (ctrl_clone, _worker_clone, _base, head) = {
            let mut core = shared.lock();
            assert!(core.store.readers().read(|_| Ok(())).unwrap().is_some(), "file-backed store must use Store::readers()");
            open_docket(&mut core, "D-94");
            register_remote_worker(&mut core, worker, "mbp-s4", &["activation.exec_gate", "checks.v1"]);
            insert_lineage(&mut core, "build:D-94", "acme/api", "D-94", Some(worker), 1, "live");
            setup_verified_bundle(&tmp.0, &mut core, "D-94", "build:D-94", worker, "s4-ok\n")
        };

        let specs = vec![CheckSpec { name: "test".into(), run: "test \"$(cat app.txt)\" = 's4-ok'".into(), required: true, timeout: 30 }];
        let res = crate::checks::repeat_with(&shared, "D-94", "build:D-94", &head, &ctrl_clone, &specs, &[], &tmp.0.join("state")).await.unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0]["ok"], true);
    }

    /// r1-S6: an output blob that is missing from the store, or exists in the
    /// store without `check_output` provenance for `(lineage, generation, head)`,
    /// must NOT be named in `entry.blobs` and must set `output_missing: true`.
    #[test]
    fn r1_s6_missing_or_unrelated_output_blob_marked_output_missing_and_omitted_from_blobs() {
        let shared = test_hub();
        let worker = WorkerId(cs::new_id());
        let head = GitOid::parse("4a5b6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e1f2a3b").unwrap();
        let specs = vec![CheckSpec { name: "test".into(), run: "cargo test".into(), required: true, timeout: 60 }];
        let def = crate::checks::check_def(&specs[0]);

        let mut core = shared.lock();
        open_docket(&mut core, "D-98");
        register_remote_worker(&mut core, worker, "mbp-s6", &["activation.exec_gate", "checks.v1"]);
        insert_lineage(&mut core, "build:D-98", "acme/api", "D-98", Some(worker), 1, "live");
        core.store.conn().execute("UPDATE exec_lineages SET last_writer_run = ?2, last_writer_n = 1 WHERE lineage = ?1", params!["build:D-98", cs::new_id().hex()]).unwrap();
        assert!(matches!(request(core.store.conn(), "build:D-98", &head, &specs, AT).unwrap(), Requested::Queued { .. }));

        // Store an unrelated secret blob in the hub's blob store (NOT uploaded as check_output for this lineage/gen/head).
        let secret_blob = Digest::of(b"unrelated-private-blob");
        core.store.put_blob(secret_blob.hex(), b"unrelated-private-blob", AT).unwrap();
        let bogus_patch = Digest::of(b"unrelated-patch-blob");
        core.store.put_blob(bogus_patch.hex(), b"unrelated-patch-blob", AT).unwrap();

        let rep = CheckReport { name: "test".into(), digest: def.digest.clone(), exit: Some(0), ok: true, ms: 10, output: secret_blob, patch: Some(bogus_patch.clone()) };
        let ev = wire_event(1, &EventBody::ChecksReported { lineage: "build:D-98".into(), generation: 1, head: head.clone(), dirty: false, reports: vec![rep], refused: None });
        let batch = admit::batch(&mut core, &Principal::Worker { worker, enrollment: 1 }, &[ev]).unwrap();
        assert_eq!(batch.taken[0].disposition, Disposition::Admitted);

        let entries = docket_entries(&core, "D-98");
        let got = entries.iter().find(|e| e.kind == "observed" && e.data["what"] == "check-report").unwrap();
        assert!(got.blobs.is_empty(), "worker must never pull unrelated blobs into entry.blobs: {:?}", got.blobs);
        assert_eq!(got.data["output_missing"], true, "missing/unproven output blob must set output_missing: true: {}", got.data);

        // Once the output blob is properly recorded for (lineage, generation, head), ONLY output (never patch) is linked and output_missing is absent.
        let legit_blob = Digest::of(b"real-check-output");
        core.store.put_blob(legit_blob.hex(), b"real-check-output", AT).unwrap();
        record_check_output(core.store.conn(), "build:D-98", 1, &head, &legit_blob, AT).unwrap();
        let rep2 = CheckReport { name: "test".into(), digest: def.digest, exit: Some(0), ok: true, ms: 10, output: legit_blob.clone(), patch: Some(bogus_patch) };
        let ev2 = wire_event(2, &EventBody::ChecksReported { lineage: "build:D-98".into(), generation: 1, head, dirty: false, reports: vec![rep2], refused: None });
        let batch2 = admit::batch(&mut core, &Principal::Worker { worker, enrollment: 1 }, &[ev2]).unwrap();
        assert_eq!(batch2.taken[0].disposition, Disposition::Admitted);
        let entries2 = docket_entries(&core, "D-98");
        let got2 = entries2.iter().rev().find(|e| e.kind == "observed" && e.data["what"] == "check-report").unwrap();
        assert_eq!(got2.blobs, vec![legit_blob.as_str().to_string()]);
        assert!(got2.data.get("output_missing").is_none(), "proven output must not set output_missing: {}", got2.data);
    }

    /// r1-N1: `take` compares reports against the outstanding `RunChecks`
    /// (count, names, digests) and sanitizes names with `one_line` and a cap.
    #[test]
    fn r1_n1_take_validates_reports_against_outstanding_run_checks_and_sanitizes_names() {
        let shared = test_hub();
        let worker = WorkerId(cs::new_id());
        let head = GitOid::parse("4a5b6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e1f2a3b").unwrap();
        let other_head = GitOid::parse("1111111111111111111111111111111111111111").unwrap();
        let specs = vec![
            CheckSpec { name: "test".into(), run: "cargo test".into(), required: true, timeout: 60 },
            CheckSpec { name: "fmt".into(), run: "cargo fmt --check".into(), required: true, timeout: 60 },
        ];
        let d_test = crate::checks::check_def(&specs[0]);
        let d_fmt = crate::checks::check_def(&specs[1]);

        let mut core = shared.lock();
        open_docket(&mut core, "D-99");
        register_remote_worker(&mut core, worker, "mbp-n1", &["activation.exec_gate", "checks.v1"]);
        insert_lineage(&mut core, "build:D-99", "acme/api", "D-99", Some(worker), 1, "live");
        core.store.conn().execute("UPDATE exec_lineages SET last_writer_run = ?2, last_writer_n = 1 WHERE lineage = ?1", params!["build:D-99", cs::new_id().hex()]).unwrap();
        assert!(matches!(request(core.store.conn(), "build:D-99", &head, &specs, AT).unwrap(), Requested::Queued { .. }));

        let rep_test = CheckReport { name: "test".into(), digest: d_test.digest.clone(), exit: Some(0), ok: true, ms: 5, output: Digest::of(b"a"), patch: None };
        let rep_fmt = CheckReport { name: "fmt".into(), digest: d_fmt.digest.clone(), exit: Some(0), ok: true, ms: 5, output: Digest::of(b"b"), patch: None };

        // 1. Unrequested head -> Refused(InvalidInput).
        let ev1 = wire_event(
            1,
            &EventBody::ChecksReported {
                lineage: "build:D-99".into(),
                generation: 1,
                head: other_head,
                dirty: false,
                reports: vec![rep_test.clone(), rep_fmt.clone()],
                refused: None,
            },
        );
        let b1 = admit::batch(&mut core, &Principal::Worker { worker, enrollment: 1 }, &[ev1]).unwrap();
        assert_eq!((b1.taken[0].disposition, b1.taken[0].reason), (Disposition::Refused, Some(ReasonCode::InvalidInput)));

        // 2. Wrong count (1 instead of 2) -> Refused(InvalidInput).
        let ev2 = wire_event(
            2,
            &EventBody::ChecksReported { lineage: "build:D-99".into(), generation: 1, head: head.clone(), dirty: false, reports: vec![rep_test.clone()], refused: None },
        );
        let b2 = admit::batch(&mut core, &Principal::Worker { worker, enrollment: 1 }, &[ev2]).unwrap();
        assert_eq!((b2.taken[0].disposition, b2.taken[0].reason), (Disposition::Refused, Some(ReasonCode::InvalidInput)));

        // 3. Wrong/injected name -> Refused(InvalidInput).
        let mut bad_name = rep_test.clone();
        bad_name.name = "test\ninjected".into();
        let ev3 = wire_event(
            3,
            &EventBody::ChecksReported { lineage: "build:D-99".into(), generation: 1, head: head.clone(), dirty: false, reports: vec![bad_name, rep_fmt.clone()], refused: None },
        );
        let b3 = admit::batch(&mut core, &Principal::Worker { worker, enrollment: 1 }, &[ev3]).unwrap();
        assert_eq!((b3.taken[0].disposition, b3.taken[0].reason), (Disposition::Refused, Some(ReasonCode::InvalidInput)));

        // 4. Wrong digest -> Refused(InvalidInput).
        let mut bad_digest = rep_test.clone();
        bad_digest.digest = Digest::of(b"tampered");
        let ev4 = wire_event(
            4,
            &EventBody::ChecksReported { lineage: "build:D-99".into(), generation: 1, head: head.clone(), dirty: false, reports: vec![bad_digest, rep_fmt], refused: None },
        );
        let b4 = admit::batch(&mut core, &Principal::Worker { worker, enrollment: 1 }, &[ev4]).unwrap();
        assert_eq!((b4.taken[0].disposition, b4.taken[0].reason), (Disposition::Refused, Some(ReasonCode::InvalidInput)));
        assert!(docket_entries(&core, "D-99").iter().all(|e| e.data["what"] != "check-report"));

        // 5. Long / multi-line name in spec + matching report is collapsed to one line and capped at CHECK_NAME_MAX.
        let long_name = format!("line1\nline2\t{}", "x".repeat(120));
        let long_specs = vec![CheckSpec { name: long_name.clone(), run: "true".into(), required: true, timeout: 60 }];
        let long_def = crate::checks::check_def(&long_specs[0]);
        assert!(matches!(request(core.store.conn(), "build:D-99", &head, &long_specs, AT).unwrap(), Requested::Queued { .. }));
        let long_rep = CheckReport { name: long_name, digest: long_def.digest, exit: Some(0), ok: true, ms: 5, output: Digest::of(b"c"), patch: None };
        let ev5 = wire_event(5, &EventBody::ChecksReported { lineage: "build:D-99".into(), generation: 1, head, dirty: false, reports: vec![long_rep], refused: None });
        let b5 = admit::batch(&mut core, &Principal::Worker { worker, enrollment: 1 }, &[ev5]).unwrap();
        assert_eq!(b5.taken[0].disposition, Disposition::Admitted);
        let entries = docket_entries(&core, "D-99");
        let got = entries.iter().find(|e| e.kind == "observed" && e.data["what"] == "check-report").unwrap();
        let stored_name = got.data["name"].as_str().unwrap();
        assert!(!stored_name.contains('\n') && !stored_name.contains('\t'));
        assert_eq!(stored_name.chars().count(), CHECK_NAME_MAX);
        assert!(stored_name.starts_with("line1 line2 "));
    }

    /// r1-N5: when a lineage has no `last_writer_run`, `take` refuses the
    /// report as `Disposition::Late` instead of attributing it to a zero `RunId`.
    #[test]
    fn r1_n5_take_refuses_report_as_late_when_lineage_has_no_last_writer() {
        let shared = test_hub();
        let worker = WorkerId(cs::new_id());
        let head = GitOid::parse("4a5b6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e1f2a3b").unwrap();
        let specs = vec![CheckSpec { name: "test".into(), run: "cargo test".into(), required: true, timeout: 60 }];
        let def = crate::checks::check_def(&specs[0]);

        let mut core = shared.lock();
        open_docket(&mut core, "D-100");
        register_remote_worker(&mut core, worker, "mbp-n5", &["activation.exec_gate", "checks.v1"]);
        insert_lineage(&mut core, "build:D-100", "acme/api", "D-100", Some(worker), 1, "live");
        core.store.conn().execute("UPDATE exec_lineages SET last_writer_run = NULL, last_writer_n = NULL WHERE lineage = 'build:D-100'", []).unwrap();
        assert!(matches!(request(core.store.conn(), "build:D-100", &head, &specs, AT).unwrap(), Requested::Queued { .. }));

        let rep = CheckReport { name: "test".into(), digest: def.digest, exit: Some(0), ok: true, ms: 5, output: Digest::of(b"ok"), patch: None };
        let ev = wire_event(1, &EventBody::ChecksReported { lineage: "build:D-100".into(), generation: 1, head, dirty: false, reports: vec![rep], refused: None });
        let batch = admit::batch(&mut core, &Principal::Worker { worker, enrollment: 1 }, &[ev]).unwrap();
        assert_eq!(batch.taken[0].disposition, Disposition::Late);
        assert!(docket_entries(&core, "D-100").iter().all(|e| e.data["what"] != "check-report"));
    }
}
