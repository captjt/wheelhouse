//! Accept (docs/fleet-v2.md §5.4 #1): a submission becomes a durable run,
//! in one transaction under the hub lock, or nothing changes. The same
//! request ID with the same intent gets the first answer back, byte for
//! byte; with another intent, a conflict (T04, I05). No runtime is touched
//! here: the dispatcher places the run after the commit.

use anyhow::{Result, anyhow};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

use super::admit::{self, Effects};
use super::record_outbox::{self, RunEntry};
use super::store::{self as cs, Policy, RunRow};
use crate::execution::codes::{ApiError, ErrorCode, ReasonCode};
use crate::execution::digest;
use crate::execution::ids::{RequestId, RunId};
use crate::execution::spec::{Placement, RunSpec, Target};
use crate::execution::state::{AttemptPhase, Desired, RunStatus};
use crate::execution::transition::{self as tr, Actor, Event};
use crate::hub::{Core, Shared, Signer, Unwritable, Who};
use crate::store::Tx;

/// One submission, normalized (`control::normalize`), from any surface.
#[derive(Clone, Debug)]
pub struct Submission {
    /// Who submits: `owner`, `controller:review`, `controller:build`.
    pub principal: String,
    pub request_id: RequestId,
    pub spec: RunSpec,
    /// A live run of the same role instance to end first.
    pub supersede: Option<RunId>,
    /// `api`, `start`, `join`, `review`, `build`.
    pub origin: String,
    /// The effective policy the dispatcher derived.
    pub policy: Policy,
}

/// What a run's place in the queue starts from (R1's M3 columns, §18.12):
/// its project, as normalization decided it, and the submitting endpoint's
/// worker. None: the project by its workspace alone, and no worker.
#[derive(Clone, Debug, Default)]
pub struct Placing {
    pub project: Option<String>,
    pub origin_worker: Option<crate::execution::ids::WorkerId>,
}

/// The run a submission made, or made before (a replay).
#[derive(Clone, Debug, PartialEq)]
pub struct Accepted {
    pub run: RunId,
    pub docket: String,
    pub alias: String,
    /// The 202's body, exact bytes: the same on every replay.
    pub body: String,
    /// The same request ID and intent as before: `x-wh-replayed`.
    pub replayed: bool,
    /// The accept opened the docket.
    pub made_docket: bool,
}

/// An `ApiError` as an error, so a refusal rolls the transaction back.
#[derive(Debug)]
struct Refused(ApiError);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.message)
    }
}

impl std::error::Error for Refused {}

/// An API error with its status's retry, and a correlation to grep the
/// log for.
pub fn api_error(code: ErrorCode, message: impl Into<String>) -> ApiError {
    ApiError {
        code,
        message: message.into(),
        retry: code.retry(),
        correlation: cs::new_id().hex()[..8].to_string(),
        revision: None,
        run: None,
        docket: None,
        retry_after_ms: None,
        delivery: None,
        binding: None,
    }
}

/// `submit_in`, taking the hub's lock.
#[allow(clippy::result_large_err)] // The API's own error body (§3.5), answered as it is.
pub fn submit(shared: &Shared, sub: &Submission) -> std::result::Result<Accepted, ApiError> {
    submit_in(&mut shared.lock(), sub)
}

/// §5.4 #1, under the hub lock the caller holds: replay or conflict by
/// request ID; then, read inside the transaction, the docket's checks (it
/// exists, it's open, not held, writable here, not shared) and the role
/// instance's; a new docket opened for it; the run (queued, revision 1, the
/// docket's next ordinal) and its request with the answer's bytes; and
/// `run requested` on the record. A refusal leaves no row and no entry. A
/// store error is `unavailable`, and nothing is kept.
#[allow(clippy::result_large_err)] // The API's own error body (§3.5), answered as it is.
pub fn submit_in(core: &mut Core, sub: &Submission) -> std::result::Result<Accepted, ApiError> {
    submit_with(core, sub, &Placing::default())
}

/// `submit_in`, with the run's project and submitting worker (M3).
#[allow(clippy::result_large_err)] // The API's own error body (§3.5), answered as it is.
pub fn submit_with(core: &mut Core, sub: &Submission, placing: &Placing) -> std::result::Result<Accepted, ApiError> {
    let spec_bytes = digest::canonical(&sub.spec);
    let spec_digest = digest::spec_digest(&sub.spec);
    let policy = serde_json::to_string(&sub.policy).map_err(|e| api_error(ErrorCode::InvalidSpec, format!("its policy: {e}")))?;
    // A basic attempt's end is signed with the control key (N7): made
    // ready now, outside the transaction, never under one (B-3).
    if matches!(sub.spec.placement, Placement::Basic { .. })
        && let Err(e) = core.ready_control_key()
    {
        say!("runs: the control key isn't ready: {e:#}");
    }
    // The time a run is accepted and queued (`queued_at`, aging's start) is
    // the hub's clock's (§18.14).
    let at = core.clock.wall();
    let res = core.commit(&[Who::Hub, Who::Owner], |tx, s| accept(tx, s, sub, placing, &spec_bytes, &spec_digest, &policy, &at));
    match res {
        Ok((a, _)) => {
            if !a.replayed {
                crate::fault::point("accept.commit");
            }
            Ok(a)
        }
        Err(e) => match e.downcast::<Refused>() {
            Ok(Refused(api)) => Err(api),
            Err(e) => {
                let mut api = api_error(ErrorCode::Unavailable, "Wheelhouse couldn't keep this run. Try again.");
                say!("runs: accepting request {} failed ({}): {e:#}", sub.request_id.short(), api.correlation);
                api.retry_after_ms = Some(1000);
                Err(api)
            }
        },
    }
}

fn refuse(code: ErrorCode, message: impl Into<String>) -> anyhow::Error {
    Refused(api_error(code, message)).into()
}

fn refuse_on(code: ErrorCode, message: impl Into<String>, docket: &str) -> anyhow::Error {
    let mut api = api_error(code, message);
    api.docket = Some(docket.to_string());
    Refused(api).into()
}

#[allow(clippy::too_many_arguments)]
fn accept(
    tx: &mut Tx<'_>,
    s: &mut Signer<'_>,
    sub: &Submission,
    placing: &Placing,
    spec_bytes: &str,
    spec_digest: &crate::execution::ids::Digest,
    policy: &str,
    at: &str,
) -> Result<Accepted> {
    let c = tx.conn();
    // 1. The request ID: a replay, or a conflict.
    let had: Option<(String, String, String)> = c
        .query_row("SELECT spec_digest, run_id, response FROM exec_requests WHERE principal = ?1 AND request_id = ?2", params![sub.principal, sub.request_id.hex()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()?;
    if let Some((digest, run, body)) = had {
        let run = RunId::parse(&run).map_err(|e| anyhow!("{e}"))?;
        let row = cs::run(c, run)?.ok_or_else(|| anyhow!("request {} names run {run}, which isn't here", sub.request_id))?;
        if digest != spec_digest.as_str() {
            let mut api = api_error(
                ErrorCode::RequestConflict,
                format!("Request {} was already used for another run ({}). Use a new request ID for a new run.", sub.request_id.short(), row.alias()),
            );
            api.run = Some(run);
            return Err(Refused(api).into());
        }
        return Ok(Accepted { run, docket: row.docket.clone(), alias: row.alias(), body, replayed: true, made_docket: row.made_docket });
    }

    // 2. The role instance: free, or the run it names to end first.
    let holding = match &sub.spec.role.instance {
        Some(inst) => cs::run_holding(c, inst)?,
        None => None,
    };
    if let Some(live) = &holding
        && sub.supersede != Some(live.run_id)
    {
        let mut api =
            api_error(ErrorCode::RoleBusy, format!("{} is {}'s while it runs: cancel it, or supersede it.", sub.spec.role.instance.as_deref().unwrap_or_default(), live.alias()));
        api.run = Some(live.run_id);
        return Err(Refused(api).into());
    }

    // 3. The docket: checked inside the transaction, or opened for the run.
    let run_id = RunId(cs::new_id());
    let at = at.to_string();
    let (docket, made) = match &sub.spec.target {
        Target::Docket { docket } => {
            check_docket(tx, s, docket)?;
            (docket.clone(), false)
        }
        Target::NewDocket => {
            let (id, _) = s.next_docket(tx)?;
            let (title, source) = title_of(sub);
            let open =
                s.sign(tx, &id, "open", &Who::Owner, Some(title), json!({ "protocol": "agent", "title_source": source, "started": true, "run": run_id.hex() }), Vec::new())?;
            tx.append_staged(&open)?;
            (id, true)
        }
    };
    if let Some(live) = holding {
        supersede(tx, s, &live, sub)?;
    }

    // 4. The run, and its request with the answer's bytes.
    let c = tx.conn();
    let ordinal = cs::insert_run(
        c,
        &cs::NewRun {
            run_id,
            docket: &docket,
            spec: &sub.spec,
            spec_bytes,
            spec_digest,
            policy,
            principal: &sub.principal,
            origin: &sub.origin,
            made_docket: made,
            parent_run: sub.supersede,
            at: &at,
            // Normalization's project key and the submitting worker (§18.2, §18.4).
            project: placing.project.as_deref(),
            origin_worker: placing.origin_worker,
        },
    )?;
    super::lineages::ensure_in_tx(c, &sub.spec.workspace, &docket, run_id, &at)?;
    let row = cs::run(c, run_id)?.ok_or_else(|| anyhow!("run {run_id} wasn't kept"))?;
    let body = answer(&row, sub.request_id)?;
    c.execute(
        "INSERT INTO exec_requests (principal, request_id, spec_digest, run_id, response, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![sub.principal, sub.request_id.hex(), spec_digest.as_str(), run_id.hex(), body, at],
    )?;

    // 5. On the record.
    let alias = format!("{docket}/r{ordinal}");
    let data = json!({
        "what": "run", "v": 1, "event": "requested", "run": run_id.hex(), "alias": alias, "role": sub.spec.role,
        "origin": sub.origin, "spec": spec_digest.as_str(), "placement": placement_mode(&sub.spec.placement),
    });
    let st = s.sign(tx, &docket, "observed", &Who::Hub, None, data, Vec::new())?;
    tx.append_staged(&st)?;
    Ok(Accepted { run: run_id, docket, alias, body, replayed: false, made_docket: made })
}

/// The 202's body: the run as it is now, and the request.
fn answer(row: &RunRow, request: RequestId) -> Result<String> {
    #[derive(serde::Serialize)]
    struct Req {
        id: RequestId,
        replayed: bool,
    }
    #[derive(serde::Serialize)]
    struct Body {
        run: crate::execution::state::RunState,
        request: Req,
    }
    Ok(serde_json::to_string(&Body { run: row.state(Vec::new()), request: Req { id: request, replayed: false } })?)
}

/// A start's docket, checked as `start::admits` does, inside the transaction.
fn check_docket(tx: &Tx<'_>, s: &Signer<'_>, docket: &str) -> Result<()> {
    let Some(st) = tx.state(docket)? else { return Err(refuse_on(ErrorCode::NotFound, format!("There's no docket {docket}."), docket)) };
    match s.writable(tx, docket) {
        Ok(()) => {}
        Err(Unwritable::PenAway { holder, .. }) => {
            return Err(refuse_on(
                ErrorCode::DocketNotWritable,
                format!("{docket} is written on {holder} now, and this Mac holds a copy: start its agent on {holder}, or ask {holder} for the pen first (wh pen ask {docket})."),
                docket,
            ));
        }
        Err(Unwritable::Shared { .. }) => return Err(refuse_on(ErrorCode::InvalidSpec, "Shared dockets aren't in Fleet v2 yet.", docket)),
        Err(Unwritable::FleetLog) => return Err(refuse_on(ErrorCode::InvalidSpec, format!("{docket} is the fleet's log, not a docket to work on."), docket)),
        Err(Unwritable::NotOurs { .. }) => return Err(refuse_on(ErrorCode::DocketNotWritable, format!("{docket} isn't one of this hub's dockets."), docket)),
    }
    if !st.is_open() {
        return Err(refuse_on(ErrorCode::DocketClosed, format!("{docket} is {}: reopen it first.", st.status.replace('_', " ")), docket));
    }
    if let Some(h) = &st.hold {
        return Err(refuse_on(ErrorCode::DocketHeld, format!("{docket} is on hold ({h}): resume it first."), docket));
    }
    Ok(())
}

/// A new docket's title, and where it came from, as `wh start` names one:
/// yours, else the prompt's, else the agent and its folder.
fn title_of(sub: &Submission) -> (String, &'static str) {
    if let Some(t) = sub.spec.title.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        return (t.to_string(), "person");
    }
    if let Some(t) = sub.spec.prompt.as_ref().and_then(|p| crate::agents::title_from(&p.text)) {
        return (t, "prompt");
    }
    let shown = sub.policy.shown.clone().unwrap_or_else(|| match &sub.spec.workspace {
        crate::execution::spec::WorkspaceSpec::Folder { path } => crate::paths::tilde(path),
        crate::execution::spec::WorkspaceSpec::Git { repo, .. } => repo.clone(),
    });
    (format!("{} in {shown}", crate::mirror::app_name(&cs::word(&sub.spec.agent.app))), "pane")
}

fn placement_mode(p: &Placement) -> &'static str {
    match p {
        Placement::Auto { .. } => "auto",
        Placement::Pin { .. } => "pin",
        Placement::Pool { .. } => "pool",
        Placement::Basic { .. } => "basic",
    }
}

/// The live run a submission supersedes gives up its role instance here,
/// and stops: its current attempt goes to Stopping (A20), or, still queued
/// with none, it ends canceled (R2). The cancel is the submitter's.
fn supersede(tx: &mut Tx<'_>, s: &mut Signer<'_>, live: &RunRow, sub: &Submission) -> Result<()> {
    let at = crate::time::now_ms();
    let actor = if sub.principal.starts_with("controller:") { Actor::Controller } else { Actor::Owner };
    let by = if actor == Actor::Owner { s.owner().to_string() } else { sub.principal.clone() };
    let mut gave = live.clone();
    gave.desired = Desired::Cancel;
    gave.holds_role = false;
    let current = match live.current_n {
        Some(n) => cs::attempt(tx.conn(), crate::execution::ids::AttemptRef { run: live.run_id, n })?.filter(|a| a.phase != AttemptPhase::Ended),
        None => None,
    };
    match current {
        Some(a) => {
            let gave = cs::put_run(tx.conn(), live, &gave, &at)?;
            // Stopping already, or quarantined: it gives up its role, and an owner resolves it.
            if let Ok(step) = tr::step(&a.attempt(), &Event::Cancel, actor) {
                admit::apply(tx, s, &gave, &a, step, Effects { reason: Some(ReasonCode::SupersededByRun), by: Some(by), ..Default::default() })?;
                if let Some(w) = a.worker_id
                    && a.kind.dispatched()
                {
                    let body = crate::execution::wire::Command::Cancel(crate::execution::wire::Cancel {
                        attempt: a.attempt_ref(),
                        generation: None,
                        reason: ReasonCode::SupersededByRun,
                        close_pane: true,
                    });
                    cs::outbox_push(tx.conn(), &cs::worker_principal(w), crate::execution::wire::Lane::Control, Some(a.attempt_ref()), Some(a.revision), body, &at)?;
                }
            }
        }
        None => {
            let rs = tr::run_step(&tr::Run { status: live.status, desired: live.desired, outcome: live.outcome }, &tr::RunEvent::Cancel, actor)
                .map_err(|e| anyhow!("{}: {e}", live.alias()))?;
            gave.status = rs.to;
            gave.outcome = rs.outcome;
            cs::put_run(tx.conn(), live, &gave, &at)?;
            let reason = Value::String(cs::word(&ReasonCode::SupersededByRun));
            for data in [
                json!({ "what": "run", "v": 1, "event": "cancel-requested", "run": live.run_id.hex(), "by": by, "reason": reason }),
                json!({ "what": "run", "v": 1, "event": "ended", "run": live.run_id.hex(), "outcome": "canceled", "reason": reason }),
            ] {
                record_outbox::write(tx, s, RunEntry { docket: &live.docket, kind: "observed", body: None, data, blobs: Vec::new(), run: live.run_id, n: None })?;
            }
            debug_assert_eq!(gave.status, RunStatus::Ended);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
