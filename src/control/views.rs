//! The builders of what the owner API and the change feed serve: a run
//! with what's permitted, a worker in full, a pool, a docket's hint. The
//! types are `crate::execution::views`' (and `RunState`); the builders read
//! the store, on a reader or under the lock, so the feed and the owner
//! routes serve the very same objects.
//!
//! A link's facts aren't in the store: `LinkSource` gives them, and
//! `worker_api::Links` implements it.

use anyhow::{Context, Result, anyhow};
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;

use crate::control::store as cs;
use crate::control::store::{AttemptRow, RunRow};
use crate::execution::codes::{Outcome, ReasonCode};
use crate::execution::effect::{Basis, EffectKind, EffectState, EffectView, MAX_SENDS, ProviderReceipt};
use crate::execution::ids::{AttemptRef, Digest, EffectId, GitOid, ProviderId, RunId, WorkerId};
use crate::execution::state::{AttemptPhase, Desired, Observation, RunState, RunStatus};
use crate::execution::views::{AttemptBrief, LineageCheckpoint, LineageState, LineageView, LinkView, PoolKind, PoolMember, PoolView, ProviderView, RuntimeView, WorkerView};
use crate::execution::wire::{CapacityNow, Coverage, PoolOffer};
use crate::execution::worker::{Capabilities, CreateIdempotency, Grant, ProviderKind, WorkerConfig, WorkerConfigReport, WorkerKind, WorkerState};
use crate::execution::workspace::Checkpoint;

/// A worker's link facts, which the store doesn't hold. `worker_api::Links`
/// implements it.
pub trait LinkSource {
    fn capacity(&self, w: WorkerId) -> Option<CapacityNow>; // none before its first report since boot
    fn link(&self, w: WorkerId) -> Option<LinkView>; // none for the embedded worker, or with no session
    fn runtimes(&self, w: WorkerId) -> Option<Vec<RuntimeSeen>>; // its last inventory's; none before its first since boot
    /// Link facts for a provider (`ProviderView.link`).
    fn provider_link(&self, _p: ProviderId) -> Option<LinkView> {
        None
    }
    /// Live remote bindings state (`Core::live`) so change-feed run views include `live`.
    fn live_bindings(&self) -> Option<crate::control::live::Bindings> {
        None
    }
}

/// One runtime as a worker's link last saw it: its `RuntimeCap`
/// and the coverage its last inventory reported for that instance.
#[derive(Clone, Debug)]
pub struct RuntimeSeen {
    pub cap: crate::execution::worker::RuntimeCap,
    pub coverage: Coverage,
}

/// No link facts at all: what a view shows of a worker before the hub's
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

/// The `run:<id>` subject's object: `RunState` with its attempts
/// and what a command may do now (`permitted`), as
/// `GET /api/v1/runs/{run}` answers it.
#[derive(Clone, Debug, Serialize)]
pub struct RunObject {
    #[serde(flatten)]
    pub run: RunState,
    pub permitted: Vec<&'static str>,
}

/// A run with its attempts, admitted results and what's permitted; none for a run there isn't.
pub fn run_object(c: &Connection, id: RunId) -> Result<Option<RunObject>> {
    let Some(r) = cs::run(c, id)? else { return Ok(None) };
    let attempts = cs::attempts(c, id)?;
    let permitted = permitted(&r, attempts.iter().find(|a| Some(a.n) == r.current_n));
    let states = attempts.iter().map(|a| cs::attempt_state(c, &r, a)).collect::<Result<Vec<_>>>()?;
    let results = cs::admitted_results(c, id)?;
    Ok(Some(RunObject { run: r.state_with(states, results), permitted }))
}

/// Add a live remote binding's `live: {state, state_since, prompt, seen}` and
/// any T11 `blocked_by: {delivery, state}` on the current attempt's binding.
/// Shared between `GET /api/v1/runs*` and the `/api/v1/snapshot` + `/api/v1/changes` feed.
pub fn enrich_run(c: &Connection, live: &super::live::Bindings, v: &mut serde_json::Value) -> Result<()> {
    use serde_json::{Value, json};
    let current = v["current"].as_u64();
    let Some(attempts) = v["attempts"].as_array_mut() else { return Ok(()) };
    let Some(cur) = attempts.iter_mut().find(|a| a["attempt"]["n"].as_u64() == current) else { return Ok(()) };
    let mut seen = cur.get("observation").cloned().unwrap_or(Value::Null);
    let Some(binding) = cur.get_mut("binding").and_then(Value::as_object_mut) else { return Ok(()) };
    if binding.get("state").and_then(Value::as_str) == Some("released") {
        return Ok(());
    }
    let Some(bid) = binding.get("binding").and_then(Value::as_str).and_then(|s| crate::execution::ids::BindingId::parse(s).ok()) else {
        return Ok(());
    };
    let generation = binding.get("generation").and_then(Value::as_u64).unwrap_or(1) as u32;
    if let Some((delivery, state)) = super::bindings::blocking(c, bid, generation)? {
        binding.insert("blocked_by".into(), json!({ "delivery": delivery, "state": state }));
    }
    if v["status"].as_str() != Some("ended")
        && let Some(agent) = super::live::agent(c, bid)?
        && agent.live()
    {
        if seen.get("quality").and_then(Value::as_str) != Some("unreachable")
            && let Some((w_obs, last_seen)) = c
                .query_row("SELECT obs_quality, last_seen_at FROM exec_workers WHERE worker_id = ?1", [agent.worker.hex()], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                })
                .optional()?
            && w_obs == "unreachable"
        {
            seen = json!({ "quality": "unreachable", "since": last_seen.unwrap_or_default() });
        }
        v["live"] = match live.get(bid) {
            Some(view) => view.live_json(seen),
            None => json!({ "state": null, "state_since": null, "prompt": null, "seen": seen }),
        };
    }
    Ok(())
}

/// What a command may do to a run now (`permitted`), in its order.
pub fn permitted(r: &RunRow, current: Option<&AttemptRow>) -> Vec<&'static str> {
    let phase = current.map(|a| a.phase).filter(|p| *p != AttemptPhase::Ended);
    let uncertain = matches!(phase, Some(AttemptPhase::Unknown | AttemptPhase::Quarantined));
    let mut out = Vec::new();
    if r.status != RunStatus::Ended && r.desired == Desired::Run && phase != Some(AttemptPhase::Quarantined) {
        out.push("cancel");
    }
    if phase == Some(AttemptPhase::Suspended) && current.is_some_and(|a| a.provider_id.is_some()) {
        out.push("wake");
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

/// A worker's effective slots: `min(grant.max_slots,
/// caps.limits.slots)`, where 0 and `u32::MAX` are unlimited in either;
/// none for unlimited.
pub fn effective_slots(grant: &Grant, caps: Option<&Capabilities>) -> Option<u32> {
    let limit = |n: u32| (n != 0 && n != u32::MAX).then_some(n);
    match (limit(grant.max_slots), caps.and_then(|c| limit(c.limits.slots))) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// The `worker:<id>` subject's object, complete: every field
/// present, `null` when unknown. `now` is the control plane's wall clock
/// (`Clock::wall`), which an observation's age counts to. None for a
/// worker there isn't.
pub fn worker_view(c: &Connection, w: WorkerId, links: &dyn LinkSource, now: &str) -> Result<Option<WorkerView>> {
    type Row = (String, String, String, Option<String>, i64, i64, String, Option<String>, Option<String>, String, Option<String>, Option<String>);
    let row: Option<Row> = c
        .query_row(
            "SELECT label, kind, state, key, enrollment, revision, grant_json, capabilities, last_seen_at, obs_quality, config_json, config_report_json FROM exec_workers WHERE worker_id = ?1",
            [w.hex()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?)),
        )
        .optional()?;
    let Some((label, kind, state, key_id, enrollment, revision, grant, caps, last_seen_at, quality, config_raw, config_report_raw)) = row else { return Ok(None) };
    let key_algorithm = key_id.as_deref().and_then(crate::crypto::Algorithm::from_keyid).map(|a| a.as_str().to_string());
    let kind: WorkerKind = cs::parse(&kind)?;
    let state: WorkerState = cs::parse(&state)?;
    let grant: Grant = serde_json::from_str(&grant).with_context(|| format!("worker {w}'s grant"))?;
    // What a worker sent that this build can't read is shown as unknown.
    let capabilities: Option<Capabilities> = caps.and_then(|x| serde_json::from_str(&x).ok());
    let config: Option<WorkerConfig> = config_raw.and_then(|x| serde_json::from_str::<WorkerConfig>(&x).ok()).filter(|cfg| cfg.revision > 0 || !cfg.is_empty());
    let config_report: Option<WorkerConfigReport> = config_report_raw.and_then(|x| serde_json::from_str(&x).ok());
    let slots = effective_slots(&grant, capabilities.as_ref());
    let charged = cs::charged(c, &cs::slot_class(w))?.min(u64::from(u32::MAX)) as u32;
    // Its last report, with the control plane's own numbers for its slots:
    // the worker's never frees what the control plane charges.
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
    // Its last inventory's runtimes, from the link; until it says,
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
            // Only the Api backend creates with Rex's key.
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
        config,
        config_report,
        key_algorithm,
    }))
}

/// Milliseconds from `at` to `now`, both RFC 3339; none if either doesn't parse.
fn age_ms(at: &str, now: &str) -> Option<u64> {
    let (at, now) = (crate::time::parse(at)?, crate::time::parse(now)?);
    Some((now - at).whole_milliseconds().max(0) as u64)
}

// ---- pools --------------------------------------------------------------------------------

/// The `pool:<name>` subject's object: a host pool from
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
/// each provider's.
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
/// by worker ID, which a rename never moves.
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
pub(crate) fn provider_pools(c: &Connection) -> Result<Vec<PoolView>> {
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

// ---- providers -----------------------------------------------------------------------------

/// The `provider:<id>` subject's object, and `GET /api/v1/providers/{p}`.
/// None for a provider there isn't.
pub fn provider_view(c: &Connection, p: ProviderId, links: &dyn LinkSource, now: &str) -> Result<Option<ProviderView>> {
    let Some(row) = cs::provider(c, p)? else { return Ok(None) };
    let kind: ProviderKind = cs::parse(&row.kind).unwrap_or(ProviderKind::Yard);
    let state: WorkerState = cs::parse(&row.state)?;
    let grant: Grant = serde_json::from_str(&row.grant_json).with_context(|| format!("provider {p}'s grant"))?;
    let age = row.last_seen_at.as_deref().and_then(|at| age_ms(at, now));
    let observation = match (row.obs_quality.as_str(), age) {
        ("current", Some(age_ms)) => Observation::Current { age_ms },
        ("stale", Some(age_ms)) => Observation::Stale { age_ms, reason: ReasonCode::WorkerUnreachable },
        ("unreachable", _) => Observation::Unreachable { since: row.last_seen_at.clone().unwrap_or_default() },
        _ => Observation::Unknown { reason: ReasonCode::Unreconciled },
    };
    let offers: Vec<PoolOffer> = row.pools.as_deref().and_then(|o| serde_json::from_str(o).ok()).unwrap_or_default();
    let pools = offers
        .into_iter()
        .map(|offer| PoolView {
            name: offer.pool.clone(),
            kind: PoolKind::Provider,
            generation: u64::from(row.enrollment),
            provider: Some(p),
            description: None,
            projects: grant.projects.clone(),
            roles: grant.roles.clone(),
            members: Vec::new(),
            offer: Some(offer),
            revision: row.revision,
        })
        .collect();
    let mut st = c.prepare("SELECT run_id, n FROM exec_attempts WHERE provider_id = ?1 AND (phase <> 'ended' OR held = 1) ORDER BY created_at, run_id, n")?;
    let refs = st.query_map([p.hex()], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let mut attempts = Vec::new();
    for (run, n) in refs {
        let run = RunId::parse(&run).map_err(|e| anyhow!("{run:?}: {e}"))?;
        let (Some(r), Some(a)) = (cs::run(c, run)?, cs::attempt(c, AttemptRef { run, n })?) else { continue };
        let shown = cs::attempt_state(c, &r, &a)?;
        attempts.push(AttemptBrief { attempt: shown.attempt, alias: shown.alias, phase: a.phase, observation: shown.observation, held: a.held });
    }
    let quarantine_reason = if state == WorkerState::Quarantined {
        c.query_row("SELECT reason FROM exec_audit WHERE action = 'quarantine' AND subject = ?1 ORDER BY rowid DESC LIMIT 1", [cs::provider_principal(p)], |r| {
            r.get::<_, Option<String>>(0)
        })
        .optional()?
        .flatten()
    } else {
        None
    };
    let key_algorithm = crate::crypto::Algorithm::from_keyid(&row.key).map(|a| a.as_str().to_string());
    let health = row.health_json.as_deref().and_then(|s| serde_json::from_str::<crate::execution::wire::ProviderHealth>(s).ok());
    Ok(Some(ProviderView {
        provider: p,
        label: row.label,
        kind,
        state,
        enrollment: row.enrollment,
        revision: row.revision,
        observation,
        grant,
        pools,
        link: links.provider_link(p),
        attempts,
        quarantine_reason,
        last_seen_at: row.last_seen_at,
        key_algorithm,
        health,
    }))
}

// ---- dockets ------------------------------------------------------------------------------

/// The `docket:<D-n>` subject's object: a hint, `{docket, head,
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

// ---- effects (M4) -------------------------------------------------------------------------

/// What owner actions an effect takes in its current state.
pub fn effect_permitted(state: EffectState, sends: u32, absence_proved_at: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    match state {
        EffectState::Proposed => {
            out.push("authorize".into());
            out.push("deny".into());
        }
        EffectState::Authorized => {
            // E3: an Authorized effect may be denied only before it has been sent.
            if sends == 0 {
                out.push("deny".into());
            }
        }
        EffectState::Unknown => {
            out.push("resolve".into());
            out.push("lookup".into());
            // E14: retry from Unknown at MAX_SENDS only once absence proof completed.
            if sends >= MAX_SENDS && absence_proved_at.is_some() {
                out.push("retry".into());
            }
        }
        EffectState::Failed | EffectState::Invalidated => {
            out.push("retry".into());
        }
        EffectState::Sending | EffectState::Confirmed | EffectState::Denied => {}
    }
    out
}

/// The `effect:<id>` subject's object, and `GET /api/v1/effects/{effect}`.
/// None for an effect there isn't.
pub fn effect_view(c: &Connection, id: EffectId) -> Result<Option<EffectView>> {
    type Row = (
        String,
        String,
        String,
        String,
        Option<String>,
        String,
        String,
        String,
        Option<String>,
        String,
        u32,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
        String,
        String,
    );
    let row: Option<Row> = c
        .query_row(
            "SELECT op_key, kind, controller, docket, run_id, repo, target, payload, basis, state, sends, receipt, reason, detail, resolved_by, parent, handled_at, absence_proved_at, revision, created_at, updated_at
             FROM exec_effects WHERE effect_id = ?1",
            [id.hex()],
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
                    r.get(15)?,
                    r.get(16)?,
                    r.get(17)?,
                    r.get(18)?,
                    r.get(19)?,
                    r.get(20)?,
                ))
            },
        )
        .optional()?;
    let Some((
        op_key,
        kind,
        controller,
        docket,
        run_id,
        repo,
        target,
        payload,
        basis,
        state,
        sends,
        receipt,
        reason,
        detail,
        resolved_by,
        parent,
        handled_at,
        absence_proved_at,
        revision,
        created_at,
        updated_at,
    )) = row
    else {
        return Ok(None);
    };
    let kind: EffectKind = cs::parse(&kind)?;
    let state: EffectState = cs::parse(&state)?;
    let run = run_id.map(|s| RunId::parse(&s).map_err(|e| anyhow!("{s:?}: {e}"))).transpose()?;
    let payload = Digest::parse(&payload).map_err(|e| anyhow!("{payload:?}: {e}"))?;
    let basis: Option<Basis> = basis.map(|b| serde_json::from_str(&b).with_context(|| format!("effect {id}'s basis"))).transpose()?;
    let receipt: Option<ProviderReceipt> = receipt.map(|r| serde_json::from_str(&r).with_context(|| format!("effect {id}'s receipt"))).transpose()?;
    let reason: Option<ReasonCode> = reason.map(|r| cs::parse(&r)).transpose()?;
    let parent = parent.map(|p| EffectId::parse(&p).map_err(|e| anyhow!("{p:?}: {e}"))).transpose()?;
    // The target is resolved and stored when the parent confirms (`control::store::resolve_children`);
    // the view reads only the stored target.
    let permitted = effect_permitted(state, sends, absence_proved_at.as_deref());
    Ok(Some(EffectView {
        effect: id,
        op_key,
        kind,
        controller,
        docket,
        run,
        repo,
        target,
        payload,
        state,
        basis,
        sends,
        receipt,
        reason,
        detail,
        resolved_by,
        parent,
        handled_at,
        revision: revision as u64,
        permitted,
        created_at,
        updated_at,
    }))
}

// ---- lineages (M4) ------------------------------------------------------------------------

/// The `lineage:<name>` subject's object, and `GET /api/v1/lineages/{lineage}`.
/// None for a lineage there isn't.
pub fn lineage_view(c: &Connection, name: &str) -> Result<Option<LineageView>> {
    type Row = (String, String, Option<String>, Option<String>, u32, Option<String>, Option<String>, Option<u32>, String, Option<String>, i64);
    let row: Option<Row> = c
        .query_row(
            "SELECT l.repo, l.docket, l.worker_id, w.label, l.generation, l.checkpoint, l.last_writer_run, l.last_writer_n, l.state, l.reason, l.revision
             FROM exec_lineages l LEFT JOIN exec_workers w ON w.worker_id = l.worker_id
             WHERE l.lineage = ?1",
            [name],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?)),
        )
        .optional()?;
    let Some((repo, docket, worker_id, label, generation, checkpoint_digest, last_run, last_n, state, reason, revision)) = row else {
        return Ok(None);
    };
    let worker = worker_id.map(|w| WorkerId::parse(&w).map_err(|e| anyhow!("{w:?}: {e}"))).transpose()?;
    let state: LineageState = cs::parse(&state)?;
    let reason: Option<ReasonCode> = reason.map(|r| cs::parse(&r)).transpose()?;
    let last_writer = match (last_run, last_n) {
        (Some(run), Some(n)) => Some(AttemptRef { run: RunId::parse(&run).map_err(|e| anyhow!("{run:?}: {e}"))?, n }),
        _ => None,
    };
    let checkpoint = match checkpoint_digest {
        Some(d) => checkpoint_summary(c, &d)?,
        None => None,
    };
    Ok(Some(LineageView { lineage: name.to_string(), repo, docket, worker, label, generation, state, reason, last_writer, checkpoint, revision: revision as u64 }))
}

fn checkpoint_summary(c: &Connection, digest_str: &str) -> Result<Option<LineageCheckpoint>> {
    type Row = (String, String, String, u32, String);
    let row: Option<Row> = c
        .query_row("SELECT tip, tree, run_id, n, at FROM exec_checkpoints WHERE digest = ?1", [digest_str], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .optional()?;
    let Some((tip, tree, run_id, n, at)) = row else {
        return Ok(None);
    };
    let digest = Digest::parse(digest_str).map_err(|e| anyhow!("{digest_str:?}: {e}"))?;
    let tip = GitOid::parse(&tip).map_err(|e| anyhow!("{tip:?}: {e}"))?;
    let tree = Digest::parse(&tree).map_err(|e| anyhow!("{tree:?}: {e}"))?;
    let creator = AttemptRef { run: RunId::parse(&run_id).map_err(|e| anyhow!("{run_id:?}: {e}"))?, n };
    // Exclusions come from the checkpoint manifest blob (keyed by bare hex as
    // `worker_api::blob_put` stores it); surface a missing or corrupt blob as
    // an error rather than hiding exclusions as an empty list.
    let bytes: Vec<u8> = c
        .query_row("SELECT bytes FROM blobs WHERE digest = ?1", [digest.hex()], |r| r.get(0))
        .optional()?
        .ok_or_else(|| anyhow!("checkpoint {digest}'s manifest blob is missing"))?;
    let cp: Checkpoint = serde_json::from_slice(&bytes).with_context(|| format!("checkpoint {digest}'s manifest blob"))?;
    let excluded = cp.excluded;
    Ok(Some(LineageCheckpoint { digest, tip, tree, excluded, creator, at }))
}

#[cfg(test)]
mod tests;
