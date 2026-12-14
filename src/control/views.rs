//! The builders of what the owner API and the change feed serve (docs/fleet-v2.md
//! §21.1, §23.2, M3r1-B4): a run with what's permitted, a worker in full, a
//! pool, a docket's hint. The types are `crate::execution::views`' (and
//! §3.3's `RunState`); the builders read the store, on a reader or under
//! the lock, so the feed (M3-D) and the owner routes (M3-F) serve the very
//! same objects.
//!
//! A link's facts aren't in the store: `LinkSource` gives them, and M3-E
//! implements it on `worker_api::Links` (r2-N6).

use anyhow::{Context, Result, anyhow};
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;

use crate::control::store as cs;
use crate::control::store::{AttemptRow, RunRow};
use crate::execution::codes::{Outcome, ReasonCode};
use crate::execution::ids::{ProviderId, RunId, WorkerId};
use crate::execution::state::{AttemptPhase, Desired, Observation, RunState, RunStatus};
use crate::execution::views::{AttemptBrief, LinkView, PoolKind, PoolMember, PoolView, RuntimeView, WorkerView};
use crate::execution::wire::{CapacityNow, Coverage, PoolOffer};
use crate::execution::worker::{Capabilities, CreateIdempotency, Grant, WorkerKind, WorkerState};

/// src/control/views.rs (M3-A): the signature only. `worker_api::Links`
/// implements it (M3-E).
pub trait LinkSource {
    fn capacity(&self, w: WorkerId) -> Option<CapacityNow>; // none before its first report since boot
    fn link(&self, w: WorkerId) -> Option<LinkView>; // none for the embedded worker, or with no session
    fn runtimes(&self, w: WorkerId) -> Option<Vec<RuntimeSeen>>; // M3-A r1: its last inventory's; none before its first since boot
}

/// One runtime as a worker's link last saw it (M3-A r1): its `RuntimeCap`
/// and the coverage its last inventory reported for that instance.
#[derive(Clone, Debug)]
pub struct RuntimeSeen {
    pub cap: crate::execution::worker::RuntimeCap,
    pub coverage: Coverage,
}

/// No link facts at all: what a view shows of a worker before M3-E's
/// `Links` answers, and in tests.
pub struct NoLinks;

impl LinkSource for NoLinks {
    fn capacity(&self, _: WorkerId) -> Option<CapacityNow> {
        None
    }

    fn link(&self, _: WorkerId) -> Option<LinkView> {
        None
    }

    fn runtimes(&self, _: WorkerId) -> Option<Vec<RuntimeSeen>> {
        None
    }
}

// ---- runs ------------------------------------------------------------------------------

/// The `run:<id>` subject's object (§21.1): `RunState` with its attempts
/// and what a command may do now (§9.2's `permitted`), as
/// `GET /api/v1/runs/{run}` answers it.
#[derive(Clone, Debug, Serialize)]
pub struct RunObject {
    #[serde(flatten)]
    pub run: RunState,
    pub permitted: Vec<&'static str>,
}

/// A run with its attempts and what's permitted; none for a run there isn't.
pub fn run_object(c: &Connection, id: RunId) -> Result<Option<RunObject>> {
    let Some(r) = cs::run(c, id)? else { return Ok(None) };
    let attempts = cs::attempts(c, id)?;
    let permitted = permitted(&r, attempts.iter().find(|a| Some(a.n) == r.current_n));
    let states = attempts.iter().map(|a| cs::attempt_state(c, &r, a)).collect::<Result<Vec<_>>>()?;
    Ok(Some(RunObject { run: r.state(states), permitted }))
}

/// What a command may do to a run now (§9.2's `permitted`), in its order.
pub fn permitted(r: &RunRow, current: Option<&AttemptRow>) -> Vec<&'static str> {
    let phase = current.map(|a| a.phase).filter(|p| *p != AttemptPhase::Ended);
    let uncertain = matches!(phase, Some(AttemptPhase::Unknown | AttemptPhase::Quarantined));
    let mut out = Vec::new();
    if r.status != RunStatus::Ended && r.desired == Desired::Run && phase != Some(AttemptPhase::Quarantined) {
        out.push("cancel");
    }
    let retryable = r.status == RunStatus::Ended && matches!(r.outcome, Some(Outcome::Failed | Outcome::Lost | Outcome::NotStarted | Outcome::Superseded));
    if retryable || uncertain {
        out.push("retry");
    }
    if phase == Some(AttemptPhase::Quarantined) {
        out.push("resolve");
    }
    if uncertain {
        out.push("mark_lost");
    }
    out
}

// ---- workers ----------------------------------------------------------------------------

/// A worker's effective slots (§18.7): `min(grant.max_slots,
/// caps.limits.slots)`, where 0 and `u32::MAX` are unlimited in either;
/// none for unlimited.
pub fn effective_slots(grant: &Grant, caps: Option<&Capabilities>) -> Option<u32> {
    let limit = |n: u32| (n != 0 && n != u32::MAX).then_some(n);
    match (limit(grant.max_slots), caps.and_then(|c| limit(c.limits.slots))) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// The `worker:<id>` subject's object, complete (§23.2): every field
/// present, `null` when unknown. `now` is the control plane's wall clock
/// (`Clock::wall`), which an observation's age counts to. None for a
/// worker there isn't.
pub fn worker_view(c: &Connection, w: WorkerId, links: &dyn LinkSource, now: &str) -> Result<Option<WorkerView>> {
    type Row = (String, String, String, i64, i64, String, Option<String>, Option<String>, String);
    let row: Option<Row> = c
        .query_row("SELECT label, kind, state, enrollment, revision, grant_json, capabilities, last_seen_at, obs_quality FROM exec_workers WHERE worker_id = ?1", [w.hex()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?))
        })
        .optional()?;
    let Some((label, kind, state, enrollment, revision, grant, caps, last_seen_at, quality)) = row else { return Ok(None) };
    let kind: WorkerKind = cs::parse(&kind)?;
    let state: WorkerState = cs::parse(&state)?;
    let grant: Grant = serde_json::from_str(&grant).with_context(|| format!("worker {w}'s grant"))?;
    // What a worker sent that this build can't read is shown as unknown.
    let capabilities: Option<Capabilities> = caps.and_then(|x| serde_json::from_str(&x).ok());
    let slots = effective_slots(&grant, capabilities.as_ref());
    let charged = cs::charged(c, &cs::slot_class(w))?.min(u64::from(u32::MAX)) as u32;
    // Its last report, with the control plane's own numbers for its slots:
    // the worker's never frees what the control plane charges (§18.7).
    let capacity = links.capacity(w).map(|mut cap| {
        cap.slots_total = slots.unwrap_or(u32::MAX);
        cap.slots_free = match slots {
            Some(n) => n.saturating_sub(charged.saturating_add(cap.unmanaged_agents)),
            None => u32::MAX,
        };
        cap
    });
    let observation = if kind == WorkerKind::Embedded {
        // The embedded worker is this process: current while it serves.
        Observation::Current { age_ms: 0 }
    } else {
        let age = last_seen_at.as_deref().and_then(|at| age_ms(at, now));
        match (quality.as_str(), age) {
            ("current", Some(age_ms)) => Observation::Current { age_ms },
            ("stale", Some(age_ms)) => Observation::Stale { age_ms, reason: ReasonCode::WorkerUnreachable },
            ("unreachable", _) => Observation::Unreachable { since: last_seen_at.clone().unwrap_or_default() },
            _ => Observation::Unknown { reason: ReasonCode::Unreconciled },
        }
    };
    let quarantined = state == WorkerState::Quarantined;
    // Its last inventory's runtimes, from the link (M3-E); until it says,
    // each RuntimeCap of its capabilities, its coverage what it can report.
    let seen = links.runtimes(w).unwrap_or_else(|| {
        capabilities
            .iter()
            .flat_map(|x| &x.runtimes)
            .map(|cap| RuntimeSeen {
                cap: cap.clone(),
                coverage: if cap.coverage { Coverage::Complete } else { Coverage::Failed { why: "this runtime can't list every pane".into() } },
            })
            .collect()
    });
    let runtimes = seen
        .into_iter()
        .map(|rt| RuntimeView {
            instance: rt.cap.instance,
            boot: rt.cap.boot,
            // Only the Api backend creates with Rex's key (§8.4, §22.2).
            backend: match rt.cap.create_idempotency {
                CreateIdempotency::ServerLifetime => "api".into(),
                CreateIdempotency::None => "cli".into(),
            },
            coverage: rt.coverage,
            quarantined,
        })
        .collect();
    let mut st = c.prepare("SELECT run_id, n FROM exec_attempts WHERE worker_id = ?1 AND (phase <> 'ended' OR held = 1) ORDER BY created_at, run_id, n")?;
    let refs = st.query_map([w.hex()], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let mut attempts = Vec::new();
    for (run, n) in refs {
        let run = RunId::parse(&run).map_err(|e| anyhow!("{run:?}: {e}"))?;
        let (Some(r), Some(a)) = (cs::run(c, run)?, cs::attempt(c, crate::execution::ids::AttemptRef { run, n })?) else { continue };
        let shown = cs::attempt_state(c, &r, &a)?;
        attempts.push(AttemptBrief { attempt: shown.attempt, alias: shown.alias, phase: a.phase, observation: shown.observation, held: a.held });
    }
    let quarantine_reason = if quarantined {
        c.query_row("SELECT reason FROM exec_audit WHERE action = 'quarantine' AND subject = ?1 ORDER BY rowid DESC LIMIT 1", [cs::worker_principal(w)], |r| {
            r.get::<_, Option<String>>(0)
        })
        .optional()?
        .flatten()
    } else {
        None
    };
    Ok(Some(WorkerView {
        worker: w,
        label,
        kind,
        state,
        enrollment: enrollment as u32,
        revision: revision as u64,
        observation,
        capacity,
        charged,
        slots,
        pools: grant.pools.iter().cloned().collect(),
        capabilities,
        grant,
        runtimes,
        link: links.link(w),
        attempts,
        quarantine_reason,
        last_seen_at,
    }))
}

/// Milliseconds from `at` to `now`, both RFC 3339; none if either doesn't parse.
fn age_ms(at: &str, now: &str) -> Option<u64> {
    let (at, now) = (crate::time::parse(at)?, crate::time::parse(now)?);
    Some((now - at).whole_milliseconds().max(0) as u64)
}

// ---- pools --------------------------------------------------------------------------------

/// The `pool:<name>` subject's object (§19.6): a host pool from
/// `exec_pools` with its members (workers not revoked whose grant names
/// it), or a provider's pool (a name with a `:`), from its offer. None for
/// a pool there isn't.
pub fn pool_view(c: &Connection, name: &str) -> Result<Option<PoolView>> {
    if name.contains(':') {
        return Ok(provider_pools(c)?.into_iter().find(|p| p.name == name));
    }
    type Row = (Option<String>, String, String, i64, i64);
    let row: Option<Row> = c
        .query_row("SELECT description, projects, roles, generation, revision FROM exec_pools WHERE name = ?1", [name], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .optional()?;
    let Some((description, projects, roles, generation, revision)) = row else { return Ok(None) };
    Ok(Some(PoolView {
        name: name.to_string(),
        kind: PoolKind::Host,
        generation: generation as u64,
        provider: None,
        description,
        projects: serde_json::from_str(&projects).with_context(|| format!("pool {name}'s projects"))?,
        roles: serde_json::from_str(&roles).with_context(|| format!("pool {name}'s roles"))?,
        members: members(c, name)?,
        offer: None,
        revision: revision as u64,
    }))
}

/// Every pool, as `GET /api/v1/pools` lists them: host pools by name, then
/// each provider's (§19.6).
pub fn pools(c: &Connection) -> Result<Vec<PoolView>> {
    let mut st = c.prepare("SELECT name FROM exec_pools ORDER BY name")?;
    let names = st.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::new();
    for name in names {
        out.extend(pool_view(c, &name)?);
    }
    out.extend(provider_pools(c)?);
    Ok(out)
}

/// A host pool's members: every worker not revoked whose grant names it,
/// by worker ID, which a rename never moves (M3-D r1, the lead's call).
fn members(c: &Connection, pool: &str) -> Result<Vec<PoolMember>> {
    let mut st = c.prepare(
        "SELECT worker_id, label, state FROM exec_workers
         WHERE state <> 'revoked' AND json_valid(grant_json) AND EXISTS (SELECT 1 FROM json_each(grant_json, '$.pools') WHERE value = ?1) ORDER BY worker_id",
    )?;
    let rows = st.query_map([pool], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter().map(|(w, label, state)| Ok(PoolMember { worker: WorkerId::parse(&w).map_err(|e| anyhow!("{w:?}: {e}"))?, label, state: cs::parse(&state)? })).collect()
}

/// Every pool a provider not revoked offered (its last `PoolOffer`s), each
/// with its provider's grant as its allowance. A provider's pool has no
/// generation of its own: its provider's enrollment stands for it.
fn provider_pools(c: &Connection) -> Result<Vec<PoolView>> {
    type Row = (String, i64, String, Option<String>, i64);
    let mut st = c.prepare("SELECT provider_id, enrollment, grant_json, pools, revision FROM exec_providers WHERE state <> 'revoked' ORDER BY label")?;
    let rows: Vec<Row> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for (p, enrollment, grant, offers, revision) in rows {
        let provider = ProviderId::parse(&p).map_err(|e| anyhow!("{p:?}: {e}"))?;
        let grant: Option<Grant> = serde_json::from_str(&grant).ok();
        let offers: Vec<PoolOffer> = offers.and_then(|o| serde_json::from_str(&o).ok()).unwrap_or_default();
        for offer in offers {
            out.push(PoolView {
                name: offer.pool.clone(),
                kind: PoolKind::Provider,
                generation: enrollment as u64,
                provider: Some(provider),
                description: None,
                projects: grant.as_ref().map(|g| g.projects.clone()).unwrap_or_default(),
                roles: grant.as_ref().map(|g| g.roles.clone()).unwrap_or_default(),
                members: Vec::new(),
                offer: Some(offer),
                revision: revision as u64,
            });
        }
    }
    Ok(out)
}

// ---- dockets ------------------------------------------------------------------------------

/// The `docket:<D-n>` subject's object (§21.1): a hint, `{docket, head,
/// status}`, where `head` is the journal number of its last entry, as the
/// store reads it (`store::head_of`), the revision its change row carries;
/// clients read the docket as they do today. None for a docket with no
/// entry here.
pub fn docket_hint(c: &Connection, docket: &str) -> Result<Option<serde_json::Value>> {
    let Some(head) = crate::store::head_of(c, docket)? else { return Ok(None) };
    let state: Option<String> = c.query_row("SELECT state FROM dockets WHERE id = ?1", [docket], |r| r.get(0)).optional()?;
    let status = state.and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok()).map(|v| v["status"].clone()).unwrap_or(serde_json::Value::Null);
    Ok(Some(serde_json::json!({ "docket": docket, "head": head, "status": status })))
}

#[cfg(test)]
mod tests;
