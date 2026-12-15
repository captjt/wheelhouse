//! The tracker's record-writing cores (docs/fleet-v2.md §5.5, §7.3, S1,
//! B1): what `agents::release_only`, `release_as`, `claim_in` and `join`
//! write, as functions over one transaction, so a pane's release and its
//! attempt's end (A19t), or a join and its attached run (A32), commit
//! together. The tracker's memory (`core.agents`) stays `agents.rs`'s:
//! these write only the store.

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use super::admit::{self, Effects, End};
use super::record_outbox::Written;
use super::store::{self as cs, AttemptRow, BindingRow, RunRow};
use crate::execution::binding::BindingState;
use crate::execution::codes::{Outcome, ReasonCode};
use crate::execution::ids::{AttemptRef, BindingId, BootId, RunId, WorkerId};
use crate::execution::receipt::{RECEIPT_PAYLOAD_TYPE, Receipt, ReceiptClass};
use crate::execution::spec::{AgentApp, AgentProfile, Placement, Priority, Resources, RoleSpec, RunSpec, Target, WorkspaceSpec};
use crate::execution::state::{AttemptPhase, Desired};
use crate::execution::transition::{self as tr, Actor, AttemptKind, Event};
use crate::execution::wire::WorkspaceDisposition;
use crate::hub::{Signer, Who};
use crate::record::fold::AgentRef;
use crate::store::Tx;

/// Signs an embedded attempt's `observed_exit` receipt with the worker's
/// key, on request (B1, V9): `worker::ReceiptSigner` (M1-C), a lock-free
/// handle with no journal read. It fills in its own boot.
pub trait SignReceipt {
    /// The receipt's DSSE envelope, exact bytes.
    fn observed_exit(&self, r: Receipt) -> Result<String>;
}

/// Why the tracker let a pane go (§7.3's table), for the attempt it ends.
#[derive(Clone, Copy)]
pub struct TrackerEnd<'a> {
    /// `pane_closed`, `agent_exited`, `new_session`, `left`,
    /// `joined_elsewhere`, `canceled_by_owner`, `exec_failed`.
    pub why: ReasonCode,
    /// The embedded worker's receipt signer, when there is one.
    pub receipts: Option<&'a dyn SignReceipt>,
    /// True for a deliberate let-go (e.g. dropping a Rex host) that must not
    /// sign an `observed_exit` or `control_observed` receipt (N1).
    pub no_receipt: bool,
}

impl<'a> TrackerEnd<'a> {
    pub fn new(why: ReasonCode) -> Self {
        TrackerEnd { why, receipts: None, no_receipt: false }
    }

    /// The `ReasonCode` a release's words stand for (`agents.rs`'s reasons).
    pub fn of_words(reason: &str) -> ReasonCode {
        match reason {
            "pane closed" => ReasonCode::PaneClosed,
            "agent exited" => ReasonCode::AgentExited,
            "left" => ReasonCode::Left,
            r if r.starts_with("joined ") => ReasonCode::JoinedElsewhere,
            r if r.starts_with("new session") || r == "clear" => ReasonCode::NewSession,
            _ => ReasonCode::Left,
        }
    }
}

/// What a release wrote.
#[derive(Clone, Debug, Default)]
pub struct Released {
    /// The attempt the release ended (A19t), if the pane had one.
    pub ended: Option<AttemptRef>,
    /// Attempts `mark_lost` kept that this showing the pane gone let go (V8).
    pub let_go: Vec<AttemptRef>,
    /// The entries, in order, stored or queued for the pen.
    pub written: Vec<Written>,
}

/// A process's own boot, for the receipts the control plane signs itself.
fn control_boot() -> BootId {
    static BOOT: std::sync::OnceLock<BootId> = std::sync::OnceLock::new();
    *BOOT.get_or_init(|| BootId(cs::new_id()))
}

/// The pane leaves its docket: `agents::release_only`'s `release`. When
/// the pane's binding is a tracker-owned attempt's (embedded, basic,
/// attached), the release is that attempt's end (A19t) in the same commit:
/// the `release` with the run's fields, then `run ended`, with an
/// `observed_exit` receipt (embedded, signed by `end.receipts`) or a
/// `control_observed` one (basic, the hub's `exec-control` key); an attached
/// attempt has none. `exited`, or `canceled` when the run's cancel came
/// first, or `failed` on an exec failure. A Quarantined attempt has no row:
/// refused, said in the log, and the release stays plain. While the pen is
/// away, the entries wait in `exec_record_outbox` (V2). And an attempt
/// `mark_lost` kept on this pane lets go of its slot and lock (V8).
pub fn release_only(tx: &mut Tx<'_>, s: &mut Signer<'_>, docket: &str, block: &str, reason: &str, end: TrackerEnd<'_>) -> Result<Released> {
    release_with(tx, s, docket, block, json!({ "reason": reason, "block": block }), end)
}

/// `release_only`, with the release's own `data` (its `reason` and
/// `block`, and what more the caller says, such as `via: "share"`, M1-D2
/// round 2's T4).
pub fn release_with(tx: &mut Tx<'_>, s: &mut Signer<'_>, docket: &str, block: &str, release: Value, end: TrackerEnd<'_>) -> Result<Released> {
    let mut out = Released::default();
    let c = tx.conn();
    let at = crate::time::now_ms();
    // The pane shown gone, or its agent's process gone, is the absence
    // proof an attempt `mark_lost` kept charged waits for (V8); a pane that
    // only left its docket isn't.
    if matches!(end.why, ReasonCode::PaneClosed | ReasonCode::AgentExited) {
        out.let_go = cs::held_on_block(c, block)?;
        for a in &out.let_go {
            cs::release_held(c, *a, &at)?;
        }
    }
    let bound = match cs::binding_by_block(c, block)? {
        Some(b) => Some((
            b.clone(),
            cs::run(c, b.run_id)?.ok_or_else(|| anyhow!("no run {}", b.run_id))?,
            cs::attempt(c, b.attempt_ref())?.ok_or_else(|| anyhow!("no attempt {}", b.attempt_ref()))?,
        )),
        None => None,
    };
    if let Some((b, run, a)) = bound
        && a.kind.tracker_owned()
        && run.docket == docket
    {
        match tr::step(&a.attempt(), &Event::Release, Actor::Tracker) {
            Ok(step) => {
                let (outcome, why) = match (end.why, run.desired) {
                    (ReasonCode::ExecFailed, _) => (Outcome::Failed, ReasonCode::ExecFailed),
                    (_, Desired::Cancel) => (Outcome::Canceled, ReasonCode::CanceledByOwner),
                    (why, Desired::Run) => super::results::resolve_outcome(tx.conn(), &run, a.attempt_ref(), Outcome::Exited, why)?,
                };
                let receipt = if end.no_receipt { None } else { receipt(tx, s, &run, &a, &b, outcome, why, end.receipts)? };
                let fx = Effects { end: Some(End { receipt, ..End::new(outcome, why) }), release: Some(release), ..Default::default() };
                let applied = admit::apply(tx, s, &run, &a, step, fx)?;
                out.ended = Some(a.attempt_ref());
                out.written = applied.written;
                return Ok(out);
            }
            Err(e) => say!("runs: {}.{} ({block}) left, and its attempt stays as it is: {e}", run.alias(), a.n),
        }
    }
    // A pane that isn't a run's: as today, refused while the pen is away
    // (`agents::settle` says it once the pen is back).
    let st = s.sign(tx, docket, "release", &Who::Hub, None, release, Vec::new())?;
    out.written.push(Written::Stored(tx.append_staged(&st)?));
    Ok(out)
}

/// `agents::release_as`'s record: `release_only`, then, when that was the
/// last agent on a docket whose status is its own to set (not a Review's
/// or a Build's), the status. A status is never queued for a pen that's
/// away (§6.2): the drain writes the release and the run's entries only.
pub fn release_as(tx: &mut Tx<'_>, s: &mut Signer<'_>, docket: &str, block: &str, reason: &str, status: &str, end: TrackerEnd<'_>) -> Result<Released> {
    let out = release_only(tx, s, docket, block, reason, end)?;
    status_on_release(tx, s, docket, status)?;
    Ok(out)
}

/// The status a release sets on `docket` when it was the last agent there:
/// only on a docket whose status is its own to set (not a Review's or a
/// Build's), only while its pen is here (a status is never queued, §6.2),
/// and not while a run on it hasn't ended (V12: this release's own run, if
/// it ended, doesn't count; one requeued does). One rule for the tracker's
/// release of an embedded, basic or attached run (A19t) and a remote
/// worker's end of one that ran (A19, A21, A21u; M2-A r1, Proto-S4).
/// Whether it set it.
pub fn status_on_release(tx: &mut Tx<'_>, s: &mut Signer<'_>, docket: &str, status: &str) -> Result<bool> {
    if s.writable(tx, docket).is_err() {
        return Ok(false);
    }
    let st = tx.state(docket)?;
    let build: bool = tx.conn().query_row("SELECT EXISTS (SELECT 1 FROM build_tasks WHERE docket = ?1)", [docket], |r| r.get(0))?;
    let ours = st.as_ref().is_none_or(|s| s.protocol != "review") && !build;
    let last = st.as_ref().is_none_or(|s| s.agents_on().next().is_none());
    if ours && last && !cs::live_runs_on(tx.conn(), docket, None)? {
        let set = s.sign(tx, docket, "set", &Who::Hub, None, json!({ "status": status }), Vec::new())?;
        tx.append_staged(&set)?;
        return Ok(true);
    }
    Ok(false)
}

/// `agents::claim_in`'s record: the pane claims its session on its docket.
/// `rebind`: a resume of the binding's own session (B3), which keeps the
/// attempt and raises its binding's generation (A29); the claim then names
/// the run. Any other new session ends the attempt instead (the caller's
/// `release_as` with `new_session`).
#[allow(clippy::too_many_arguments)]
pub fn claim_in(tx: &mut Tx<'_>, s: &mut Signer<'_>, docket: &str, block: &str, session: &str, source: &str, agent: &AgentRef, rebind: bool) -> Result<()> {
    let mut data = json!({ "session": session, "source": source, "agent": agent });
    let c = tx.conn();
    if rebind
        && let Some(b) = cs::binding_by_block(c, block)?
        && let Some(run) = cs::run(c, b.run_id)?
        && run.docket == docket
        && let Some(a) = cs::attempt(c, b.attempt_ref())?
        && let Ok(step) = tr::step(&a.attempt(), &Event::SessionStart, Actor::Tracker)
    {
        let at = crate::time::now_ms();
        c.execute(
            "UPDATE exec_bindings SET generation = generation + 1, agent_session = ?2, updated_at = ?3 WHERE binding_id = ?1",
            rusqlite::params![b.binding_id.hex(), session, at],
        )?;
        admit::apply(tx, s, &run, &a, step, Effects::default())?;
        add_fields(tx.conn(), &mut data, &run, a.n, b.binding_id, b.generation + 1, a.worker_id)?;
    }
    let claim = s.sign(tx, docket, "claim", &Who::Hub, None, data, Vec::new())?;
    tx.append_staged(&claim)?;
    Ok(())
}

/// A pane that's already there, recorded as a run born Running (A32,
/// S2, S3): `wh join` from a Rex pane, or Review and Build recording the
/// pane they opened. No create, no wrapper, no activation.
#[derive(Clone, Debug)]
pub struct Attach<'a> {
    pub docket: &'a str,
    /// `join`, `review`, `build`.
    pub origin: &'a str,
    /// `owner`, `controller:review`, `controller:build`.
    pub principal: &'a str,
    pub role: RoleSpec,
    pub app: AgentApp,
    /// The pane's folder, absolute.
    pub cwd: &'a str,
    /// The Rex server's `host_id` (`RuntimeCap::instance`).
    pub instance: &'a str,
    pub session: &'a str,
    pub window: Option<&'a str>,
    pub block: &'a str,
    pub label: &'a str,
    pub agent_session: Option<&'a str>,
}

/// What `attach` made: the run, and the fields its claim carries.
#[derive(Clone, Debug)]
pub struct Attached {
    pub run: RunRow,
    pub attempt: AttemptRef,
    pub binding: BindingId,
    /// `run`, `attempt`, `binding`, `generation`, `worker`: what the
    /// pane's one claim adds (§6.2).
    pub fields: Value,
}

/// A32: the run, its attempt (attached, Running, `activation:
/// not_required`, naming the embedded worker, N7) and its live binding (no
/// correlation), in the caller's commit; the caller's own claim carries the
/// returned fields. A role instance a live run holds is given up by that
/// run here (`holds_role = 0`): its pane closes, and the tracker ends it
/// (S2). None while there's no embedded worker yet: the pane is tracked as
/// today, with no run.
pub fn attach(tx: &mut Tx<'_>, s: &mut Signer<'_>, x: &Attach<'_>) -> Result<Option<Attached>> {
    let _ = s;
    let c = tx.conn();
    let Some(worker) = cs::embedded_worker(c)? else {
        say!("runs: no embedded worker yet: {} on {} is tracked with no run", x.block, x.docket);
        return Ok(None);
    };
    let at = crate::time::now_ms();
    let spec = RunSpec {
        v: crate::execution::spec::SPEC_VERSION,
        target: Target::Docket { docket: x.docket.to_string() },
        role: x.role.clone(),
        agent: AgentProfile { app: x.app, model: None, effort: None },
        prompt: None,
        workspace: WorkspaceSpec::Folder { path: x.cwd.to_string() },
        placement: Placement::Pin { worker, requires: Default::default() },
        resources: Resources { slots: 1 },
        priority: if x.role.kind == crate::execution::spec::RoleKind::Agent { Priority::Interactive } else { Priority::Normal },
        title: None,
    };
    if let Some(inst) = &spec.role.instance
        && let Some(old) = cs::run_holding(c, inst)?
    {
        let mut gave = old.clone();
        gave.holds_role = false;
        cs::put_run(c, &old, &gave, &at)?;
    }
    let run_id = RunId(cs::new_id());
    let spec_bytes = crate::execution::digest::canonical(&spec);
    let digest = crate::execution::digest::spec_digest(&spec);
    let policy = serde_json::to_string(&cs::Policy { session_label: x.session.to_string(), label: Some(x.label.to_string()), ..Default::default() })?;
    cs::insert_run(
        c,
        &cs::NewRun {
            run_id,
            docket: x.docket,
            spec: &spec,
            spec_bytes: &spec_bytes,
            spec_digest: &digest,
            policy: &policy,
            principal: x.principal,
            origin: x.origin,
            made_docket: false,
            parent_run: None,
            at: &at,
            project: None,
            origin_worker: None,
        },
    )?;
    let begin = tr::begin(AttemptKind::Attached);
    cs::insert_attempt(
        c,
        &cs::NewAttempt { run_id, n: 1, worker_id: worker, kind: AttemptKind::Attached, phase: begin.to, offer_id: None, workspace_key: None, placement: None, at: &at },
    )?;
    let me = AttemptRef { run: run_id, n: 1 };
    let binding = BindingId(cs::new_id());
    cs::insert_binding(
        c,
        &cs::NewBinding {
            binding_id: binding,
            attempt: me,
            generation: 1,
            worker_id: worker,
            instance: x.instance,
            session: Some(x.session),
            window: x.window,
            block: Some(x.block),
            label: x.label,
            agent_session: x.agent_session,
            activation: AttemptKind::Attached.activation(),
            correlation: None,
            state: BindingState::Live,
            at: &at,
        },
    )?;
    let queued = cs::run(c, run_id)?.ok_or_else(|| anyhow!("run {run_id} wasn't kept"))?;
    let mut running = queued.clone();
    running.status = tr::status_of(begin.to).unwrap_or(crate::execution::state::RunStatus::Running);
    running.current_n = Some(1);
    let run = cs::put_run(c, &queued, &running, &at)?;
    let mut fields = json!({});
    add_fields(c, &mut fields, &run, 1, binding, 1, Some(worker))?;
    Ok(Some(Attached { run, attempt: me, binding, fields }))
}

/// `agents::join`'s record on the docket it joins: the claim (`source:
/// join`), with the run fields of `attach` when it made one, then `set
/// in_progress` from `todo`. A pane a dispatched run is bound to is
/// refused (`binding_managed`); a join run's isn't: the caller ends it
/// first with `release_as` (`joined_elsewhere`), in the same commit (B3).
#[allow(clippy::too_many_arguments)]
pub fn join(
    tx: &mut Tx<'_>,
    s: &mut Signer<'_>,
    docket: &str,
    block: &str,
    role: Option<&str>,
    agent: &AgentRef,
    session: Option<&str>,
    attach: Option<&Attach<'_>>,
) -> Result<Option<Attached>> {
    tx.state(docket)?.ok_or_else(|| anyhow!("no docket {docket}"))?;
    if let Some(b) = cs::binding_by_block(tx.conn(), block)?
        && let Some(a) = cs::attempt(tx.conn(), b.attempt_ref())?
        && ((a.kind != AttemptKind::Attached && a.phase != AttemptPhase::Ended) || a.phase == AttemptPhase::Quarantined)
        && let Some(run) = cs::run(tx.conn(), b.run_id)?
    {
        return Err(Managed(managed_words(&run, &a)).into());
    }
    let attached = match attach {
        Some(x) => self::attach(tx, s, x)?,
        None => None,
    };
    let mut data = json!({ "session": session, "source": "join", "role": role, "agent": agent });
    if let Some(a) = &attached
        && let (Some(d), Some(f)) = (data.as_object_mut(), a.fields.as_object())
    {
        d.extend(f.clone());
    }
    let claim = s.sign(tx, docket, "claim", &Who::Hub, None, data, Vec::new())?;
    tx.append_staged(&claim)?;
    if tx.state(docket)?.is_some_and(|st| st.status == "todo") {
        let set = s.sign(tx, docket, "set", &Who::Hub, None, json!({ "status": "in_progress" }), Vec::new())?;
        tx.append_staged(&set)?;
    }
    Ok(attached)
}

/// `wh join` from a pane a dispatched run holds: 409 `binding_managed`.
#[derive(Debug)]
pub struct Managed(pub String);

/// What `binding_managed` says of the run holding a pane: whose it is,
/// and for a quarantined attempt, what to do first (R5-2).
pub fn managed_words(run: &RunRow, a: &AttemptRow) -> String {
    if a.phase == AttemptPhase::Quarantined {
        format!("this pane is {}'s, quarantined: resolve it or mark it lost first", run.alias())
    } else {
        format!("this pane is {}'s", run.alias())
    }
}

impl std::fmt::Display for Managed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Managed {}

/// The fields a claim gains for its run (§6.2).
fn add_fields(c: &rusqlite::Connection, d: &mut Value, run: &RunRow, n: u32, binding: BindingId, generation: u32, worker: Option<WorkerId>) -> Result<()> {
    let label = match worker {
        Some(w) => cs::worker(c, w)?.map(|x| x.label).unwrap_or_default(),
        None => String::new(),
    };
    d["run"] = Value::String(run.run_id.hex());
    d["attempt"] = json!(n);
    d["binding"] = Value::String(binding.hex());
    d["generation"] = json!(generation);
    d["worker"] = Value::String(label);
    Ok(())
}

/// The receipt the tracker's end carries (V9): `observed_exit` signed by
/// the worker's key for an embedded attempt, `control_observed` signed by
/// the hub's `exec-control` key for a basic one, none for an attached one.
#[allow(clippy::too_many_arguments)]
fn receipt(
    tx: &Tx<'_>,
    s: &mut Signer<'_>,
    run: &RunRow,
    a: &AttemptRow,
    b: &BindingRow,
    outcome: Outcome,
    reason: ReasonCode,
    receipts: Option<&dyn SignReceipt>,
) -> Result<Option<(String, WorkerId)>> {
    let Some(worker) = a.worker_id else { return Ok(None) };
    let c = tx.conn();
    let stream = format!("attempt:{}", a.attempt_ref());
    let through: i64 =
        c.query_row("SELECT committed FROM exec_cursors WHERE principal = ?1 AND stream = ?2", rusqlite::params![cs::worker_principal(worker), stream], |r| r.get(0)).unwrap_or(0);
    let workspace = match a.workspace_key.as_deref() {
        Some(k) if k.contains(":isolated:") || k.contains(":blind:") => {
            if matches!(reason, ReasonCode::NewSession | ReasonCode::Left | ReasonCode::JoinedElsewhere) {
                WorkspaceDisposition::Retained
            } else {
                WorkspaceDisposition::Released
            }
        }
        _ => WorkspaceDisposition::Kept,
    };
    let outputs: Vec<crate::execution::ids::Digest> = c
        .prepare("SELECT digest FROM exec_checkpoints WHERE run_id = ?1 AND n = ?2 ORDER BY at")?
        .query_map(rusqlite::params![a.run_id.hex(), a.n], |row| row.get::<_, String>(0))?
        .filter_map(|x| x.ok())
        .filter_map(|d| crate::execution::ids::Digest::parse(&d).ok())
        .collect();
    let r = |class| Receipt {
        v: 1,
        class,
        control: cs::control_id(c).expect("the control ID is made on first ask"),
        worker,
        // Its worker's enrollment as it moved (an embedded rekey raises it, §19.4 r2-N1).
        enrollment: a.enrollment.unwrap_or(1),
        boot: control_boot(),
        attempt: a.attempt_ref(),
        binding: Some((b.binding_id, b.generation)),
        outcome,
        reason,
        exit: None,
        events_through: through as u64,
        workspace,
        outputs: outputs.clone(),
        at: crate::time::now_ms(),
    };
    Ok(match a.kind {
        AttemptKind::Embedded => match receipts {
            Some(signer) => Some((signer.observed_exit(r(ReceiptClass::ObservedExit))?, worker)),
            None => None,
        },
        AttemptKind::Basic => {
            let payload = serde_json::to_vec(&r(ReceiptClass::ControlObserved))?;
            match s.sign_control(RECEIPT_PAYLOAD_TYPE, &payload) {
                Ok(env) => Some((env, worker)),
                // The release goes on the record all the same: an end
                // without its receipt beats no end.
                Err(e) => {
                    say!("runs: {}.{} ended with no receipt: {e:#}", run.alias(), a.n);
                    None
                }
            }
        }
        _ => None,
    })
}

#[cfg(test)]
pub(crate) mod tests;
