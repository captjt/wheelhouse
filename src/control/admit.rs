//! Admission: an attempt edge committed in the control store with
//! everything it names, in one transaction. `apply` is that one place: the
//! attempt's row, its run's, its binding and allocations, a receipt, and
//! the record entries the edge writes, in order. `batch` admits a worker's
//! events, in stream order, and `started_embedded` is the embedded worker's
//! `/exec` admission.

use anyhow::{Result, anyhow};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

use super::record_outbox::{self, RunEntry, Written};
use super::store::{self as cs, AttemptRow, Queue, RunRow};
use crate::execution::binding::BindingState;
use crate::execution::codes::{Outcome, ReasonCode};
use crate::execution::ids::{ActivationId, AttemptRef, BindingGen, BindingId, CorrelationId, Digest, ProviderId, WorkerId};
use crate::execution::receipt::{RECEIPT_PAYLOAD_TYPE, Receipt};
use crate::execution::state::{AttemptPhase, Desired, RunStatus};
use crate::execution::transition::{self as tr, Actor, AttemptKind, Edge, Event, Step};
use crate::execution::wire::{self, Command, EventBody, Lane, Principal, Stream, StreamCursor, WireEvent};
use crate::hub::{Core, Signer, Who};
use crate::record::Envelope;
use crate::store::Tx;

/// How an edge to Ended ends its attempt.
#[derive(Clone, Debug)]
pub struct End {
    pub outcome: Outcome,
    pub reason: ReasonCode,
    pub exit: Option<i32>,
    /// The receipt's DSSE envelope, exact bytes, and whose it is: kept as a
    /// blob, named by `run ended`.
    pub receipt: Option<(String, WorkerId)>,
    /// R4 may queue the run again: it ended `not_started` for a reason a
    /// new attempt may not meet (a decline, an expired offer, a new boot,
    /// `activation_expired`).
    pub retryable: bool,
    /// R4 counts the requeue against `MAX_REQUEUES`. Uncounted:
    /// `contended`, `withdrawn` (A3w), a grant decline, a decline from a
    /// worker now draining, and a per-worker permanent failure while
    /// another candidate exists.
    pub counted: bool,
}

impl End {
    pub fn new(outcome: Outcome, reason: ReasonCode) -> Self {
        End { outcome, reason, exit: None, receipt: None, retryable: false, counted: true }
    }
}

/// What an edge writes beyond its phase. Each field is used only by the
/// edges that name it.
#[derive(Clone, Debug, Default)]
pub struct Effects {
    /// Why it's Waiting, Unknown or Quarantined.
    pub reason: Option<ReasonCode>,
    /// How it ends, for an edge to Ended.
    pub end: Option<End>,
    /// The claim an edge that puts an agent on the docket writes (A11,
    /// A23a, A31, A31a; A20a's `Started`): `source`, `agent`, `role`. The
    /// run's fields are added.
    pub claim: Option<Value>,
    /// The release an edge that ends a claimed attempt writes first
    /// (`reason` in words, `block`). The run's fields are added.
    pub release: Option<Value>,
    /// Who asked: A20, A27 and A28 (`you`).
    pub by: Option<String>,
    /// A28 on `mark_lost`: the attempt keeps its slot and lock.
    pub hold: bool,
    /// What ended it, said on its `run ended`: `share`.
    pub via: Option<&'static str>,
    /// The queue reason R4 writes when it requeues the run (A3w's
    /// `withdrawn`, M3r1 notes: the edge that requeues writes the reason).
    pub queue: Option<(ReasonCode, String)>,
    /// The edge's time, the hub's clock's: its `ended_at`, which
    /// row 0 reads, and its rows' `updated_at`. None: the system clock.
    pub at: Option<String>,
}

/// What `apply` committed.
#[derive(Clone, Debug)]
pub struct Applied {
    pub run: RunRow,
    pub attempt: AttemptRow,
    /// The record entries it wrote or queued, in order.
    pub written: Vec<Written>,
}

/// An edge from `step()` (or `begin`'s first phase written by the caller),
/// committed with everything the edge persists and the record entries it writes.
/// The caller has checked what the guards don't (identities, generations,
/// a receipt's signature, `desired`, the docket); a refusal of the record
/// for an edge that starts an agent (A11, A23a, A31, A31a) is an error
/// here, so the caller's transaction refuses (`/exec`'s 409). Any other
/// edge's entries wait in `exec_record_outbox` while the pen is away.
pub fn apply(tx: &mut Tx<'_>, s: &mut Signer<'_>, run: &RunRow, a: &AttemptRow, step: Step, fx: Effects) -> Result<Applied> {
    let at = fx.at.clone().unwrap_or_else(crate::time::now_ms);
    let c = tx.conn();
    let me = a.attempt_ref();
    let binding = cs::binding_of(c, me)?;
    // The attempt's claim is on the record: its binding went live (A11,
    // A31, A32, A20a's Started), or it's attached, born with its claim.
    let claimed = a.kind == AttemptKind::Attached || binding.as_ref().is_some_and(|b| matches!(b.state, BindingState::Live | BindingState::Stale));
    let ended = step.to == AttemptPhase::Ended;

    // The attempt.
    let mut next = a.clone();
    next.phase = step.to;
    next.prior_phase = match step.to {
        AttemptPhase::Unknown if a.phase == AttemptPhase::Unknown => a.prior_phase,
        AttemptPhase::Unknown => Some(a.phase),
        _ => None,
    };
    next.reason = match (fx.reason, step.to == a.phase) {
        (Some(r), _) => Some(r),
        (None, true) => a.reason,
        (None, false) => None,
    };
    let mut receipt_digest = None;
    if ended {
        let end = fx.end.as_ref().ok_or_else(|| anyhow!("{:?} ends the attempt and says nothing of how", step.edge))?;
        anyhow::ensure!(step.edge.outcomes().is_empty() || step.edge.outcomes().contains(&end.outcome), "{:?} doesn't end an attempt {:?}", step.edge, end.outcome);
        next.reason = None;
        next.outcome = Some(end.outcome);
        next.end_reason = Some(end.reason);
        next.exit = end.exit;
        next.ended_at = Some(at.clone());
        next.held = fx.hold;
        if let Some((envelope, worker)) = &end.receipt {
            let d = Digest::of(envelope.as_bytes());
            tx.put_blob(d.hex(), envelope.as_bytes(), &at)?;
            tx.conn().execute(
                "INSERT OR IGNORE INTO exec_receipts (run_id, n, digest, worker_id, outcome, disposition, at) VALUES (?1, ?2, ?3, ?4, ?5, 'admitted', ?6)",
                params![me.run.hex(), me.n, d.as_str(), worker.hex(), cs::word(&end.outcome), at],
            )?;
            next.receipt = Some(d.clone());
            receipt_digest = Some(d);
        }
    }
    let c = tx.conn();
    // Every edge taken is a committed change: its revision goes up.
    let next = cs::put_attempt_moved(c, a, &next, &at, true)?;
    // R5-1: marked lost while its run was canceled. The cancel stands for
    // this attempt's pane, whatever the run does next (a retry).
    if step.edge == Edge::A28 && run.desired == crate::execution::state::Desired::Cancel {
        c.execute("INSERT OR IGNORE INTO exec_canceled_lost (run_id, n, at) VALUES (?1, ?2, ?3)", params![me.run.hex(), me.n, at])?;
    }

    // Its binding and what it holds.
    if let Some(b) = &binding {
        if ended {
            cs::set_binding_state(c, b.binding_id, BindingState::Released, &at)?;
        } else if matches!(step.edge, Edge::A11 | Edge::A23a | Edge::A31 | Edge::A31a | Edge::A31s) || (step.edge == Edge::A20a && fx.claim.is_some()) {
            cs::set_binding_state(c, b.binding_id, BindingState::Live, &at)?;
        }
    }
    if ended && !fx.hold {
        cs::release_allocations(c, me, &at)?;
    }
    if step.edge == Edge::A2 {
        c.execute("UPDATE exec_allocations SET state = 'claimed', updated_at = ?3 WHERE run_id = ?1 AND n = ?2 AND state = 'provisional'", params![me.run.hex(), me.n, at])?;
    }
    // A16 releases only `slot:<worker>` and keeps `pool:` (a paused sandbox
    // still counts against the pool's `max`), permits, and workspace. A16w
    // transitions Suspended -> Waking without charging `slot:<worker>` yet.
    // Any edge out of Suspended or Waking to a phase that charges a slot
    // (woken: A17, A17w; Unknown: A22; Quarantined: A26; Stopping: A20)
    // charges `slot:<worker>` again.
    if step.edge == Edge::A16 {
        c.execute("UPDATE exec_attempts SET obs_quality = 'suspended', obs_reason = 'paused', obs_at = ?3 WHERE run_id = ?1 AND n = ?2", params![me.run.hex(), me.n, at])?;
        if let Some(w) = a.worker_id {
            cs::release_class(c, me, &cs::slot_class(w), &at)?;
        }
    } else if step.edge == Edge::A16w {
        c.execute("UPDATE exec_attempts SET obs_quality = 'waking', obs_reason = 'waking', obs_at = ?3 WHERE run_id = ?1 AND n = ?2", params![me.run.hex(), me.n, at])?;
    } else if matches!(a.phase, AttemptPhase::Suspended | AttemptPhase::Waking) && !matches!(step.to, AttemptPhase::Suspended | AttemptPhase::Waking) {
        if matches!(step.edge, Edge::A17 | Edge::A17w) {
            c.execute("UPDATE exec_attempts SET obs_quality = 'current', obs_reason = NULL, obs_at = ?3 WHERE run_id = ?1 AND n = ?2", params![me.run.hex(), me.n, at])?;
        }
        if step.to.charges_slot() {
            let slots = run.spec().map(|s| s.resources.slots).unwrap_or(1);
            if let Some(w) = a.worker_id {
                cs::allocate(c, me, &cs::slot_class(w), slots, "claimed", &at)?;
            }
        }
    }

    // Its run, while it's the run's current attempt (a late one never moves it).
    let mut r = run.clone();
    if run.current_n == Some(a.n) {
        if ended {
            let end = fx.end.as_ref().expect("checked above");
            // An uncounted requeue passes whatever the count, and keeps
            // `requeues`; every R4 keeps `queue_seq` and `queued_at`: the
            // row's are carried as they are.
            let ev = tr::RunEvent::AttemptEnded { outcome: end.outcome, retryable: end.retryable, requeues: run.requeues, counted: end.counted };
            let rs = tr::run_step(&tr::Run { status: run.status, desired: run.desired, outcome: run.outcome }, &ev, Actor::Control).map_err(|e| anyhow!("{}: {e}", run.alias()))?;
            if rs.edge == tr::RunEdge::R4 {
                r.status = RunStatus::Queued;
                if end.counted {
                    r.requeues += 1;
                }
                let (code, text) = fx
                    .queue
                    .clone()
                    .unwrap_or_else(|| (end.reason, format!("Waiting · attempt {} ended before it started ({}): queued again", a.n, cs::word(&end.reason).replace('_', " "))));
                r.queue = Some(Queue { code, text, since: at.clone(), stage: Some(crate::scheduler::stage_of(code)) });
                r.outcome = None;
            } else {
                r.status = RunStatus::Ended;
                r.outcome = rs.outcome;
                r.holds_role = false;
                r.queue = None;
            }
        } else if let Some(st) = tr::status_of(step.to) {
            r.status = st;
            if step.edge == Edge::A2 {
                r.queue = None;
            }
        }
    }
    let r = cs::put_run_moved(c, run, &r, &at, a.phase != step.to && run.current_n == Some(a.n))?;

    // The record, in its order.
    let mut written = Vec::new();
    let worker_label = match a.worker_id {
        Some(w) => cs::worker(c, w)?.map(|x| x.label).unwrap_or_default(),
        None => String::new(),
    };
    let observed = |event: &str| json!({ "what": "run", "v": 1, "event": event, "run": run.run_id.hex(), "attempt": a.n });
    let entry = |kind: &'static str, data: Value, blobs: Vec<String>| RunEntry { docket: &run.docket, kind, body: None, data, blobs, run: run.run_id, n: Some(a.n) };
    let mut put = |tx: &mut Tx<'_>, s: &mut Signer<'_>, e: RunEntry<'_>, queue: bool| -> Result<()> {
        if queue {
            written.push(record_outbox::write(tx, s, e)?);
        } else {
            // What waits for the docket goes first.
            record_outbox::drain_in(tx, s, e.docket)?;
            let st = s.sign(tx, e.docket, e.kind, &Who::Hub, e.body, e.data, e.blobs)?;
            written.push(Written::Stored(tx.append_staged(&st)?));
        }
        Ok(())
    };
    let reason = |x: Option<ReasonCode>| x.map(|r| Value::String(cs::word(&r))).unwrap_or(Value::Null);
    match step.edge {
        Edge::A23a => {
            put(tx, s, entry("observed", observed("reconciled"), Vec::new()), true)?;
        }
        Edge::A9 | Edge::A31u | Edge::A31us | Edge::A22 => {
            let mut d = observed("uncertain");
            d["reason"] = reason(next.reason);
            put(tx, s, entry("observed", d, Vec::new()), true)?;
        }
        Edge::A23 => put(tx, s, entry("observed", observed("reconciled"), Vec::new()), true)?,
        Edge::A26 | Edge::A33 => {
            let mut d = observed("quarantined");
            d["reason"] = reason(next.reason);
            // Stalled while stopping, for the attention item to say.
            if a.phase == AttemptPhase::Stopping {
                d["was"] = Value::String("stopping".into());
            }
            put(tx, s, entry("observed", d, Vec::new()), true)?;
        }
        Edge::A16 | Edge::A17 | Edge::A17w => {
            let mut d = observed(if step.edge == Edge::A16 { "suspended" } else { "resumed" });
            d["worker"] = Value::String(worker_label.clone());
            put(tx, s, entry("observed", d, Vec::new()), true)?;
        }
        Edge::A20 | Edge::A20u => {
            let d = json!({ "what": "run", "v": 1, "event": "cancel-requested", "run": run.run_id.hex(), "by": fx.by, "reason": reason(fx.reason.or(Some(ReasonCode::CanceledByOwner))) });
            put(tx, s, RunEntry { n: None, ..entry("observed", d, Vec::new()) }, true)?;
        }
        _ => {}
    }
    if let Some(claim) = &fx.claim
        && matches!(step.edge, Edge::A11 | Edge::A23a | Edge::A31 | Edge::A31a | Edge::A20a | Edge::A31s)
    {
        let mut d = claim.clone();
        d["run"] = Value::String(run.run_id.hex());
        d["attempt"] = json!(a.n);
        if let Some(b) = &binding {
            d["binding"] = Value::String(b.binding_id.hex());
            d["generation"] = json!(b.generation);
        }
        d["worker"] = Value::String(worker_label.clone());
        // An agent starting refuses on a pen that's away: never queued.
        // A start under way when the cancel committed (A20a, A31s) queues
        // instead, as does a canceled run's pane adopted to close it.
        let canceled = step.edge == Edge::A31a && run.desired == crate::execution::state::Desired::Cancel;
        put(tx, s, entry("claim", d, Vec::new()), matches!(step.edge, Edge::A20a | Edge::A31s) || canceled)?;
    }
    if ended {
        let end = fx.end.as_ref().expect("checked above");
        // Once per pane on the record: not when the tracker wrote a plain
        // release for it since (A19t refused from Quarantined, then the
        // owner's resolve or mark-lost).
        let on_docket = |tx: &Tx<'_>, rel: &Value| -> Result<bool> {
            let Some(block) = rel["block"].as_str() else { return Ok(true) };
            Ok(tx.state(&run.docket)?.is_none_or(|st| st.agents_on().any(|x| x.agent.block == block)))
        };
        if claimed
            && let Some(rel) = &fx.release
            && on_docket(tx, rel)?
        {
            let mut d = rel.clone();
            d["run"] = Value::String(run.run_id.hex());
            d["attempt"] = json!(a.n);
            put(tx, s, entry("release", d, Vec::new()), true)?;
        }
        // A3w's withdrawal of an offer that never started puts nothing on
        // the record (`m3/withdraw.json`): the run goes on, queued again.
        let quiet = step.edge == Edge::A3w && end.outcome == Outcome::NotStarted;
        let mut d = observed("ended");
        d["outcome"] = Value::String(cs::word(&end.outcome));
        d["reason"] = Value::String(cs::word(&end.reason));
        if let Some(x) = end.exit {
            d["exit"] = json!(x);
        }
        if let Some(by) = &fx.by
            && matches!(step.edge, Edge::A27 | Edge::A28)
        {
            d["by"] = Value::String(by.clone());
        }
        if let Some(via) = fx.via {
            d["via"] = Value::String(via.into());
        }
        // An offer or a reservation voided (A3), a failed bundle cut (A3b), or
        // an unconsumed activation voided at boot (A12, `activation_expired`)
        // stays off the record unless the run ends with it (R6): placed
        // again (R4), nothing is written. A3w's
        // withdrawal (`quiet`) also stays off.
        let off_record = quiet || (matches!(step.edge, Edge::A3 | Edge::A3b | Edge::A12) && !(run.current_n == Some(a.n) && r.status == RunStatus::Ended));
        if !off_record {
            put(tx, s, entry("observed", d, receipt_digest.iter().map(|d| d.as_str().to_string()).collect()), true)?;
        }
        // A docket made for a run that never started goes, the reason
        // first (as start.rs does). Only when the run actually ended (never
        // when A12 requeues via R4), and only while its pen is here: a status
        // isn't queued. Not while another run on it hasn't ended.
        if matches!(step.edge, Edge::A8 | Edge::A12 | Edge::A31n | Edge::A31ns)
            && r.status == RunStatus::Ended
            && run.made_docket
            && s.writable(tx, &run.docket).is_ok()
            && !cs::live_runs_on(tx.conn(), &run.docket, Some(run.run_id))?
        {
            let note = s.sign(
                tx,
                &run.docket,
                "note",
                &Who::Hub,
                Some(format!("Its agent didn't start: {}.", cs::word(&end.reason).replace('_', " "))),
                json!({ "run": run.run_id.hex() }),
                Vec::new(),
            )?;
            written.push(Written::Stored(tx.append_staged(&note)?));
            if tx.state(&run.docket)?.is_some_and(|st| st.is_open()) {
                let set = s.sign(tx, &run.docket, "set", &Who::Hub, None, json!({ "status": "dropped" }), Vec::new())?;
                written.push(Written::Stored(tx.append_staged(&set)?));
            }
        }
        // The control plane or tracker ended a dispatched attempt (A19t, A27, A28
        // when not held): the worker frees what it holds.
        // When `fx.hold` is true (A28 `mark_lost` with no absence proof yet),
        // the worker keeps watching the pane so its `Ended` receipt releases the hold.
        if matches!(step.edge, Edge::A19t | Edge::A27 | Edge::A28)
            && !fx.hold
            && a.kind.dispatched()
            && let Some(w) = a.worker_id
        {
            // A pane that outlives its attempt (a new session in it, `wh leave`,
            // `wh join` elsewhere, a cancel that keeps it) still has the person's
            // terminal in the workspace: the worker keeps it `retained`, then
            // sweeps it after 7 days. A writable lineage's
            // workspace stays `kept` on its home until ReleaseLineage.
            let writable = a.workspace_key.as_deref().is_some_and(|k| k.contains(":writable:"));
            let keeps_pane = matches!(end.reason, ReasonCode::NewSession | ReasonCode::Left | ReasonCode::JoinedElsewhere)
                || (matches!(end.reason, ReasonCode::CanceledByOwner | ReasonCode::CanceledByController) && a.phase != AttemptPhase::Stopping);
            let workspace = if writable { Some(wire::WorkspaceDisposition::Kept) } else { keeps_pane.then_some(wire::WorkspaceDisposition::Retained) };
            let body = Command::Settle(wire::Settle { attempt: me, outcome: end.outcome, reason: end.reason, workspace });
            cs::outbox_push(tx.conn(), &cs::worker_principal(w), Lane::Run, Some(me), Some(next.revision), body, &at)?;
        }
    }
    Ok(Applied { run: r, attempt: next, written })
}

// ---- the embedded worker's /exec ------------------------------------------------------

/// What the `/exec` handler admits: its wrapper's registered binding and
/// the activation it consumed.
#[derive(Clone, Copy, Debug)]
pub struct Exec {
    pub binding: BindingId,
    pub activation: ActivationId,
    pub generation: BindingGen,
}

/// A binding's pane when no `Bound` gave its session: the
/// session, window and label the mirror shows it with, written only in the
/// commit of an `/exec` whose checks passed.
#[derive(Clone, Debug, PartialEq)]
pub struct Fill {
    pub session: String,
    pub window: Option<String>,
    pub label: String,
}

/// A11 (or A23a) committed, or already: the wrapper may exec.
#[derive(Clone, Debug, PartialEq)]
pub struct Started {
    pub docket: String,
    pub alias: String,
    pub block: String,
    /// The edge this call took; none when the attempt was already Running
    /// for this binding (a retried `/exec`).
    pub edge: Option<Edge>,
}

/// Why `/exec` refuses. The wrapper exits without exec.
#[derive(Clone, Debug, PartialEq)]
pub enum NotStarted {
    /// The run was canceled meanwhile: 409, and the worker reports
    /// `Stopped {never_started: true}` (A21).
    Canceled,
    /// Not this activation's, or no edge takes it: 409.
    Refused(ReasonCode, String),
}

/// The embedded worker's `/exec {ok: true}`: under the hub
/// lock, in one commit, A11 from Starting or A23a from Unknown with prior
/// Starting, with the claim, `set in_progress` (from `todo`) and the
/// prompt's `note`. Idempotent: a retried `/exec` for a binding already
/// Running answers at once, with nothing written. A docket closed or held
/// meanwhile starts anyway, with a note, as M0's `settle` does. The pane's
/// old stray docket (the mirror's, if it got one) is dropped in the same
/// commit. Then, after the commit, `agents::adopt` tracks the pane on the
/// run's docket (memory only), so the agent's first hook finds it there.
/// A database error is `Err`: the wrapper polls again (5xx).
pub fn started_embedded(core: &mut Core, x: Exec) -> Result<std::result::Result<Started, NotStarted>> {
    started_embedded_with(core, x, None)
}

/// `started_embedded`, filling in the binding's pane (`Fill`) in its commit
/// once its checks pass: a refused `/exec` fills in nothing.
pub fn started_embedded_with(core: &mut Core, x: Exec, fill: Option<Fill>) -> Result<std::result::Result<Started, NotStarted>> {
    let c = core.store.conn();
    let Some(mut b) = cs::binding(c, x.binding)? else { return Ok(Err(NotStarted::Refused(ReasonCode::Other, format!("no binding {}", x.binding)))) };
    // Only a binding with no session yet takes it.
    let fill = fill.filter(|_| b.session.is_none());
    if let Some(f) = &fill {
        b.label = f.label.clone();
    }
    let (run, a) = run_and_attempt(c, b.attempt_ref())?;
    let block = b.block.clone().unwrap_or_default();
    let done = || Started { docket: run.docket.clone(), alias: run.alias(), block: block.clone(), edge: None };
    if a.phase == AttemptPhase::Running && b.state == BindingState::Live {
        return Ok(Ok(done()));
    }
    match cs::activation(c, x.activation)? {
        Some((bid, state)) if bid == x.binding && state != "fenced" && state != "refused" => {}
        _ => return Ok(Err(NotStarted::Refused(ReasonCode::ActivationRefused, format!("activation {} wasn't issued for binding {}", x.activation, x.binding)))),
    }
    if b.generation != x.generation {
        return Ok(Err(NotStarted::Refused(ReasonCode::Other, format!("binding {} is at generation {}, not {}", x.binding, b.generation, x.generation))));
    }
    if run.desired == Desired::Cancel {
        return Ok(Err(NotStarted::Canceled));
    }
    let step = match tr::step(&a.attempt(), &Event::Started, Actor::Worker) {
        Ok(s) => s,
        Err(e) => return Ok(Err(NotStarted::Refused(e.reason.into(), e.to_string()))),
    };
    let spec = run.spec()?;
    let policy = run.policy();
    let app = cs::word(&spec.agent.app);
    let shown = policy.shown.clone().unwrap_or_else(|| match &spec.workspace {
        crate::execution::spec::WorkspaceSpec::Folder { path } => crate::paths::tilde(path),
        crate::execution::spec::WorkspaceSpec::Git { repo, .. } => repo.clone(),
    });
    let session = if policy.session_label.is_empty() { crate::start::SESSION.to_string() } else { policy.session_label.clone() };
    let agent =
        crate::record::fold::AgentRef { app: app.clone(), host: "local".into(), block: block.clone(), rex_session: session.clone(), pane: b.label.clone(), cwd: Some(shown) };
    let mut claim = json!({ "source": "wheelhouse", "agent": agent });
    if let Some(role) = &spec.role.label {
        claim["role"] = Value::String(role.clone());
    }
    let prompt = spec.prompt.as_ref().map(|p| p.text.clone()).filter(|p| !p.is_empty());
    // The pane may have got a docket of its own before its run took it (M0).
    let stray = core.agents.by_block.get(&block).map(|t| t.docket.clone()).filter(|d| d != &run.docket);
    let place = format!("{session}/{}", b.label);
    let res = core.commit(&[Who::Hub, Who::Owner], |tx, s| {
        // Read again inside the transaction: nothing moved since.
        let (run, a) = run_and_attempt(tx.conn(), b.attempt_ref())?;
        if let Some(f) = &fill {
            tx.conn().execute(
                "UPDATE exec_bindings SET session = ?2, window = COALESCE(window, ?3), label = ?4, updated_at = ?5 WHERE binding_id = ?1 AND session IS NULL",
                params![x.binding.hex(), f.session, f.window, f.label, crate::time::now_ms()],
            )?;
        }
        let changed = tx.state(&run.docket)?.and_then(|st| match &st.hold {
            _ if !st.is_open() => Some(format!("was {} as it started", st.status.replace('_', " "))),
            Some(h) => Some(format!("was put on hold ({h}) as it started")),
            None => None,
        });
        if let Some(other) = &stray
            && s.writable(tx, other).is_ok()
            && !cs::live_runs_on(tx.conn(), other, None)?
        {
            let set = s.sign(tx, other, "set", &Who::Hub, None, json!({ "status": "dropped" }), Vec::new())?;
            tx.append_staged(&set)?;
            let rel = s.sign(tx, other, "release", &Who::Hub, None, json!({ "reason": format!("it's {}, started from Wheelhouse", run.docket), "block": block }), Vec::new())?;
            tx.append_staged(&rel)?;
        }
        let applied = apply(tx, s, &run, &a, step, Effects { claim: Some(claim.clone()), ..Default::default() })?;
        if let Some(lineage) = a.workspace_key.as_deref().and_then(super::lineages::lineage_from_key) {
            super::lineages::on_a11(tx.conn(), lineage, a.attempt_ref(), &crate::time::now_ms())?;
        }
        if let Some(cs) = &changed {
            let n = s.sign(
                tx,
                &run.docket,
                "note",
                &Who::Hub,
                Some(format!("{} {cs}: its agent is in {place}. Stop it if it shouldn't go on.", run.docket)),
                json!({ "block": block }),
                Vec::new(),
            )?;
            tx.append_staged(&n)?;
        } else if tx.state(&run.docket)?.is_some_and(|st| st.status == "todo") {
            let set = s.sign(tx, &run.docket, "set", &Who::Hub, None, json!({ "status": "in_progress" }), Vec::new())?;
            tx.append_staged(&set)?;
        }
        if let Some(p) = &prompt {
            let n = s.sign(tx, &run.docket, "note", &Who::Owner, Some(p.clone()), json!({ "via": "prompt", "from": "wheelhouse", "block": block }), Vec::new())?;
            tx.append_staged(&n)?;
        }
        tx.conn().execute(
            "UPDATE exec_activations SET state = 'consumed', settled_at = ?2 WHERE activation_id = ?1 AND state = 'issued'",
            params![x.activation.hex(), crate::time::now_ms()],
        )?;
        Ok((run, applied))
    });
    let (run, applied) = match res {
        Ok((v, _)) => v,
        Err(e) => return Err(e),
    };
    crate::agents::adopt(core, &run.docket, &agent, prompt.as_deref());
    core.live_changed_for(std::slice::from_ref(&run.docket));
    Ok(Ok(Started { docket: run.docket.clone(), alias: run.alias(), block, edge: (applied.attempt.phase == AttemptPhase::Running).then_some(step.edge) }))
}

fn run_and_attempt(c: &rusqlite::Connection, a: AttemptRef) -> Result<(RunRow, AttemptRow)> {
    let run = cs::run(c, a.run)?.ok_or_else(|| anyhow!("no run {}", a.run))?;
    let at = cs::attempt(c, a)?.ok_or_else(|| anyhow!("no attempt {a}"))?;
    Ok((run, at))
}

// ---- a worker's events ---------------------------------------------------------------

/// What became of one event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposition {
    Admitted,
    /// For an attempt that isn't its run's current one: kept, never acted on.
    Late,
    /// No edge, or a failed check: kept with its reason, the cursor moves on.
    Refused,
    /// Another digest at a place already taken: the stream stops (A26).
    Conflict,
    /// The same event again (a lost acknowledgment): its first disposition stands.
    Duplicate,
    /// At or below its stream's floor, its row compacted away:
    /// acknowledged, admitted nowhere, nothing stored.
    Stale,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Taken {
    pub stream: Stream,
    pub seq: u64,
    pub disposition: Disposition,
    pub reason: Option<ReasonCode>,
}

/// What a batch did, and what the reply says: each stream's committed cursor
/// after the commit, and the places it needs again (a gap).
#[derive(Clone, Debug, Default)]
pub struct Batch {
    pub taken: Vec<Taken>,
    pub acks: Vec<StreamCursor>,
    pub need: Vec<wire::Need>,
    /// Events on attempts the sender doesn't hold (or that don't exist):
    /// dropped before anything of them is kept. Each one's
    /// place, for its ack.
    pub dropped: Vec<(Stream, u64)>,
}

/// The stream's name in `exec_events` and `exec_cursors`.
pub fn stream_key(s: &Stream) -> String {
    match s {
        Stream::Attempt { attempt } => format!("attempt:{attempt}"),
        Stream::Principal => "principal".into(),
    }
}

/// Where a stream that a conflict stopped keeps its marker: the
/// conflicting event's bytes, beside the stream.
pub fn conflict_key(s: &Stream) -> String {
    format!("{}!conflict", stream_key(s))
}

/// A worker's events, in one commit, each in its stream's
/// order. Each is kept in `exec_events` with its disposition; a refused one
/// with its reason, and the cursor moves past it. A repeat of one
/// already taken (a lost acknowledgment) changes nothing and is answered
/// with the same cursor; another digest at a taken place stops its stream
/// (A26). A gap stops its stream until it's filled (`need`). Only a
/// database error fails the batch, and then nothing of it is kept.
pub fn batch(core: &mut Core, principal: &Principal, events: &[WireEvent]) -> Result<Batch> {
    let tag = principal.tag();
    // A remote binding's hooks keep its view here (`control::live`).
    let live = core.live.clone();
    let at = core.clock.wall();
    let ((out, turns), _) = core.commit(&[Who::Hub, Who::Owner], |tx, s| {
        let mut out = Batch::default();
        let mut turns: Vec<super::live::TurnEvent> = Vec::new();
        let mut stopped: Vec<String> = Vec::new();
        for ev in events {
            let key = stream_key(&ev.stream);
            if stopped.contains(&key) {
                continue;
            }
            // An attempt stream belongs only to its worker (or, for a
            // provider's merged stream, a sandbox owned by that provider).
            // Anything else is dropped without moving cursors.
            let attempt_worker: Option<WorkerId> = match (*principal, &ev.stream) {
                (Principal::Worker { worker, .. }, Stream::Attempt { attempt }) => {
                    if !cs::attempt(tx.conn(), *attempt)?.is_some_and(|a| a.worker_id == Some(worker)) {
                        out.dropped.push((ev.stream.clone(), ev.seq));
                        continue;
                    }
                    Some(worker)
                }
                (Principal::Provider { provider, .. }, Stream::Attempt { attempt }) => {
                    // A provider's merged attempt stream isn't supported yet:
                    // log, refuse, and drop without moving cursors.
                    say!("providers: {} sent an attempt-stream event for {} (a provider's merged stream isn't supported): refused", provider.short(), attempt);
                    out.dropped.push((ev.stream.clone(), ev.seq));
                    out.taken.push(Taken { stream: ev.stream.clone(), seq: ev.seq, disposition: Disposition::Refused, reason: Some(ReasonCode::IdentityConflict) });
                    continue;
                }
                (Principal::Worker { worker, .. }, Stream::Principal) => Some(worker),
                (Principal::Provider { .. }, Stream::Principal) => None,
            };
            let c = tx.conn();
            let committed: u64 = c
                .query_row("SELECT committed FROM exec_cursors WHERE principal = ?1 AND stream = ?2", params![tag, key], |r| r.get::<_, i64>(0))
                .optional()?
                .unwrap_or(0) as u64;
            let had: Option<(String, String, Option<String>)> = c
                .query_row("SELECT digest, disposition, reason FROM exec_events WHERE principal = ?1 AND stream = ?2 AND seq = ?3", params![tag, key, ev.seq as i64], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .optional()?;
            if let Some((digest, _, _)) = had {
                if digest == ev.digest.as_str() {
                    out.taken.push(Taken { stream: ev.stream.clone(), seq: ev.seq, disposition: Disposition::Duplicate, reason: None });
                    continue;
                }
                // Another event at a place already taken: the stream stops,
                // its marker keeps the conflicting bytes, and its attempt is
                // quarantined (A26). The place stays acknowledged, so the
                // sender trims it and waits again.
                stopped.push(key.clone());
                out.taken.push(conflict(tx, s, ev, attempt_worker, &tag)?);
                continue;
            }
            // A resend at or below the stream's floor,
            // its row compacted away, is acknowledged and admits nothing.
            if crate::control::compact::below_floor(tx.conn(), &tag, &key, ev.seq)? {
                say!("runs: {tag} {key} #{}: at or below the stream's floor, acknowledged (below_floor)", ev.seq);
                out.taken.push(Taken { stream: ev.stream.clone(), seq: ev.seq, disposition: Disposition::Stale, reason: Some(ReasonCode::BelowFloor) });
                continue;
            }
            if ev.seq != committed + 1 {
                stopped.push(key.clone());
                out.need.push(wire::Need { stream: ev.stream.clone(), from_seq: committed + 1 });
                continue;
            }
            // An event ID this principal used before, at a new place: the same
            // contradiction.
            let reused: bool = tx.conn().query_row(
                "SELECT EXISTS (SELECT 1 FROM exec_events WHERE principal = ?1 AND event_id = ?2)",
                params![tag, ev.event.hex()],
                |r| r.get(0),
            )?;
            // A stream a conflict stopped refuses what comes after: kept
            // with no bytes, its place acknowledged.
            let was_stopped: bool =
                tx.conn().query_row("SELECT EXISTS (SELECT 1 FROM exec_events WHERE principal = ?1 AND stream = ?2)", params![tag, conflict_key(&ev.stream)], |r| r.get(0))?;
            if reused || was_stopped {
                if reused {
                    conflict(tx, s, ev, attempt_worker, &tag)?;
                }
                tx.conn().execute(
                    "INSERT INTO exec_events (principal, stream, seq, event_id, digest, bytes, disposition, reason, received_at) VALUES (?1, ?2, ?3, ?4, ?5, '', ?6, 'stream_conflict', ?7)",
                    params![tag, key, ev.seq as i64, cs::new_id().hex(), ev.digest.as_str(), if reused { "conflict" } else { "refused" }, crate::time::now_ms()],
                )?;
                tx.conn().execute(
                    "INSERT INTO exec_cursors (principal, stream, committed) VALUES (?1, ?2, ?3) ON CONFLICT (principal, stream) DO UPDATE SET committed = ?3",
                    params![tag, key, ev.seq as i64],
                )?;
                stopped.push(key.clone());
                let disposition = if reused { Disposition::Conflict } else { Disposition::Refused };
                out.taken.push(Taken { stream: ev.stream.clone(), seq: ev.seq, disposition, reason: Some(ReasonCode::StreamConflict) });
                continue;
            }
            // Nothing in a peer's event fails the batch, only the database:
            // what fails on it is refused, and its part of the transaction undone.
            let mut turn = None;
            let (disposition, reason, entry) = match tx.savepoint(|tx| match (*principal, attempt_worker) {
                (Principal::Provider { provider, .. }, None) => admit_provider(tx, s, provider, ev, &at),
                (_, Some(w)) => admit_one(tx, s, &live, w, ev, &at, &mut turn),
                _ => refused(ReasonCode::NoEdge),
            }) {
                Ok(x) => {
                    if x.0 == Disposition::Admitted
                        && let Some(t) = turn
                    {
                        turns.push(t);
                    }
                    x
                }
                Err(e) if from_the_database(&e) => return Err(e),
                Err(e) => {
                    say!("runs: {tag} {key} #{}: refused, it couldn't be taken: {e:#}", ev.seq);
                    (Disposition::Refused, Some(ReasonCode::Other), None)
                }
            };
            tx.conn().execute(
                "INSERT INTO exec_events (principal, stream, seq, event_id, digest, bytes, disposition, reason, entry, received_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    tag,
                    key,
                    ev.seq as i64,
                    ev.event.hex(),
                    ev.digest.as_str(),
                    ev.bytes,
                    match disposition {
                        Disposition::Late => "late",
                        Disposition::Refused => "refused",
                        _ => "admitted",
                    },
                    reason.map(|r| cs::word(&r)),
                    entry,
                    crate::time::now_ms()
                ],
            )?;
            tx.conn().execute(
                "INSERT INTO exec_cursors (principal, stream, committed) VALUES (?1, ?2, ?3) ON CONFLICT (principal, stream) DO UPDATE SET committed = ?3",
                params![tag, key, ev.seq as i64],
            )?;
            if disposition == Disposition::Refused {
                say!("runs: {tag} {key} #{}: refused ({})", ev.seq, reason.map(|r| cs::word(&r)).unwrap_or_default());
            }
            out.taken.push(Taken { stream: ev.stream.clone(), seq: ev.seq, disposition, reason });
        }
        let mut seen = Vec::new();
        for t in &out.taken {
            if !seen.contains(&t.stream) {
                seen.push(t.stream.clone());
            }
        }
        for stream in seen {
            let committed: i64 =
                tx.conn().query_row("SELECT committed FROM exec_cursors WHERE principal = ?1 AND stream = ?2", params![tag, stream_key(&stream)], |r| r.get(0)).optional()?.unwrap_or(0);
            out.acks.push(StreamCursor { stream, seq: committed as u64 });
        }
        Ok((out, turns))
    })?;
    for turn in turns {
        let _ = core.events.send(turn.to_json());
    }
    if !out.taken.is_empty() {
        let mut dockets = Vec::new();
        let mut scoped = true;
        for t in &out.taken {
            if let Stream::Attempt { attempt } = t.stream {
                if let Ok(Some(run)) = cs::run(core.store.conn(), attempt.run) {
                    if !dockets.contains(&run.docket) {
                        dockets.push(run.docket);
                    }
                } else {
                    scoped = false;
                }
            } else {
                scoped = false;
            }
        }
        if scoped && !dockets.is_empty() {
            core.live_changed_for(&dockets);
        } else {
            core.live_changed();
        }
    }
    Ok(out)
}

/// A contradiction on a stream (A26): the place already taken by another
/// event, or an event ID used before. The stream's marker keeps the
/// conflicting bytes (`conflict_key`), so the stream refuses what comes
/// after; its attempt is quarantined, unless it's Ended or Quarantined
/// already, and only when the sender holds it.
fn conflict(tx: &mut Tx<'_>, s: &mut Signer<'_>, ev: &WireEvent, worker: Option<WorkerId>, tag: &str) -> Result<Taken> {
    tx.conn().execute(
        "INSERT OR IGNORE INTO exec_events (principal, stream, seq, event_id, digest, bytes, disposition, reason, received_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'conflict', 'stream_conflict', ?7)",
        params![tag, conflict_key(&ev.stream), ev.seq as i64, cs::new_id().hex(), ev.digest.as_str(), ev.bytes, crate::time::now_ms()],
    )?;
    if let (Stream::Attempt { attempt }, Some(worker)) = (&ev.stream, worker)
        && let Some(a) = cs::attempt(tx.conn(), *attempt)?
        && a.worker_id == Some(worker)
        && let Some(run) = cs::run(tx.conn(), attempt.run)?
        && let Ok(step) = tr::step(&a.attempt(), &Event::Conflict, Actor::Observer)
    {
        apply(tx, s, &run, &a, step, Effects { reason: Some(ReasonCode::StreamConflict), ..Default::default() })?;
    }
    Ok(Taken { stream: ev.stream.clone(), seq: ev.seq, disposition: Disposition::Conflict, reason: Some(ReasonCode::StreamConflict) })
}

/// Admit one event from a provider's principal stream:
/// `CapacityQueued`, `CapacityReserved` (A2 + derived sandbox upsert),
/// `CapacityDeclined` (A3), `SandboxSuspended` (A16), `SandboxResumed`,
/// `SandboxGone` (positive-proof reconciliation), `Drained`, `CommandRejected`.
fn admit_provider(tx: &mut Tx<'_>, s: &mut Signer<'_>, provider: ProviderId, ev: &WireEvent, at: &str) -> Result<One> {
    if !ev.digest_matches() {
        return refused(ReasonCode::Other);
    }
    let Ok(body) = serde_json::from_str::<EventBody>(&ev.bytes) else { return refused(ReasonCode::Other) };
    let c = tx.conn();
    match body {
        EventBody::CommandRejected { command, .. } => {
            c.execute("UPDATE exec_outbox SET state = 'void' WHERE command_id = ?1 AND principal = ?2", params![command.hex(), cs::provider_principal(provider)])?;
            Ok((Disposition::Admitted, None, None))
        }
        EventBody::Drained { .. } => Ok((Disposition::Admitted, None, None)),
        EventBody::CapacityQueued { offer, position } => {
            let Some(a) = cs::attempt_by_offer(c, offer)? else { return refused(ReasonCode::IdentityConflict) };
            if a.provider_id != Some(provider) {
                return refused(ReasonCode::IdentityConflict);
            }
            if a.phase == AttemptPhase::Ended {
                return Ok((Disposition::Late, None, None));
            }
            if a.phase != AttemptPhase::Offered || a.worker_id.is_some() {
                return refused(ReasonCode::NoEdge);
            }
            let text = match position {
                Some(pos) => format!("Waiting · queued at provider (position {pos})"),
                None => "Waiting · queued at provider".into(),
            };
            c.execute(
                "UPDATE exec_attempts SET obs_quality = 'unknown', obs_reason = 'provider_queued', obs_at = ?3 WHERE run_id = ?1 AND n = ?2",
                params![a.run_id.hex(), a.n, at],
            )?;
            c.execute(
                "UPDATE exec_runs SET queue_code = 'provider_queued', queue_stage = 'provider', queue_text = ?2, queue_since = COALESCE(queue_since, ?3), updated_at = ?3
                 WHERE run_id = ?1 AND current_n = ?4",
                params![a.run_id.hex(), text, at, a.n],
            )?;
            Ok((Disposition::Admitted, None, None))
        }
        EventBody::CapacityReserved { offer, sandbox, worker, receipt_key, receipt_pubkey } => {
            if !super::enroll::sandbox_name_ok(&sandbox) {
                return refused(ReasonCode::IdentityConflict);
            }
            if super::enroll::sandbox_worker(provider, &sandbox) != worker {
                return refused(ReasonCode::IdentityConflict);
            }
            let Ok(receipt_pk) = crate::crypto::PublicKey::from_wire(&receipt_key, receipt_pubkey.as_deref()) else {
                return refused(ReasonCode::IdentityConflict);
            };
            let receipt_pubkey_col = (receipt_pk.alg == crate::crypto::Algorithm::MlDsa65).then(|| receipt_pk.encode_base64());
            let Some(a) = cs::attempt_by_offer(c, offer)? else { return refused(ReasonCode::IdentityConflict) };
            if a.provider_id != Some(provider) {
                return refused(ReasonCode::IdentityConflict);
            }
            let Some(run) = cs::run(c, a.run_id)? else { return refused(ReasonCode::Other) };
            if tr::is_late(a.n, run.current_n) || a.phase == AttemptPhase::Ended {
                return Ok((Disposition::Late, None, None));
            }
            let step = match tr::step(&a.attempt(), &Event::CapacityReserved, Actor::Provider) {
                Ok(st) => st,
                Err(e) => return refused(e.reason.into()),
            };
            let pool_caps = cs::provider(c, provider)?.and_then(|p| p.pools).and_then(|s| serde_json::from_str::<Vec<wire::PoolOffer>>(&s).ok()).and_then(|offers| {
                let want = a.pool.clone().or_else(|| match run.spec().ok()?.placement {
                    crate::execution::spec::Placement::Pool { pool, .. } => Some(pool),
                    _ => None,
                })?;
                offers.into_iter().find(|o| o.pool == want).map(|o| o.capabilities)
            });
            let enrollment = super::providers::upsert_sandbox_worker(c, provider, &sandbox, worker, Some(&receipt_key), receipt_pubkey_col.as_deref(), pool_caps.as_ref(), at)?;
            // If the derived sandbox row is revoked or quarantined
            // after the upsert, refuse A2: end the attempt via A3 (counted so a
            // stubborn provider cannot churn forever), queue ReleaseOffer and
            // ReleaseSandbox { keep_volume: false, reason: "sandbox_refused" } so
            // a compliant provider picks a new sandbox name, and requeue the run.
            let wstate = cs::worker(c, worker)?.map(|w| w.state).unwrap_or_else(|| "revoked".into());
            if matches!(wstate.as_str(), "revoked" | "quarantined") {
                let reason = if wstate == "quarantined" { ReasonCode::WorkerQuarantined } else { ReasonCode::WorkerRevoked };
                let a3 = tr::step(&a.attempt(), &Event::Revoked, Actor::Observer).map_err(|e| anyhow!("{e}"))?;
                let prov_principal = cs::provider_principal(provider);
                cs::outbox_push(c, &prov_principal, Lane::Run, Some(a.attempt_ref()), None, Command::ReleaseOffer(wire::ReleaseOffer { offer, attempt: a.attempt_ref() }), at)?;
                // Send `ReleaseSandbox { keep_volume: false, reason: "sandbox_refused" }`
                // only when the sandbox is idle (no live non-ended attempts). A quarantined
                // sandbox with a live attempt stays intact for the owner to inspect.
                let live: i64 = c.query_row("SELECT COUNT(*) FROM exec_attempts WHERE worker_id = ?1 AND phase <> 'ended'", [worker.hex()], |r| r.get(0))?;
                if live == 0 {
                    cs::outbox_push(
                        c,
                        &prov_principal,
                        Lane::Run,
                        None,
                        None,
                        Command::ReleaseSandbox(wire::ReleaseSandbox { sandbox: sandbox.clone(), keep_volume: false, reason: Some("sandbox_refused".into()) }),
                        at,
                    )?;
                    c.execute("UPDATE exec_workers SET volume_released_at = ?2 WHERE worker_id = ?1", params![worker.hex(), at])?;
                }
                let end = End { retryable: true, counted: true, ..End::new(Outcome::NotStarted, reason) };
                apply(tx, s, &run, &a, a3, Effects { end: Some(end), at: Some(at.to_string()), ..Default::default() })?;
                return Ok((Disposition::Refused, Some(reason), None));
            }
            c.execute("UPDATE exec_workers SET volume_released_at = NULL WHERE worker_id = ?1 AND volume_released_at IS NOT NULL", [worker.hex()])?;
            c.execute(
                "UPDATE exec_attempts SET worker_id = ?3, enrollment = ?4, first_enrollment = ?4, obs_quality = 'current', obs_reason = NULL, obs_at = ?5
                 WHERE run_id = ?1 AND n = ?2",
                params![a.run_id.hex(), a.n, worker.hex(), i64::from(enrollment), at],
            )?;
            let slots = run.spec().map(|s| s.resources.slots).unwrap_or(1);
            cs::allocate(c, a.attempt_ref(), &cs::slot_class(worker), slots, "claimed", at)?;
            let a = cs::attempt(c, a.attempt_ref())?.unwrap_or(a);
            apply(tx, s, &run, &a, step, Effects { at: Some(at.to_string()), ..Default::default() })?;
            Ok((Disposition::Admitted, None, None))
        }
        EventBody::CapacityDeclined { offer, reason } => {
            let Some(a) = cs::attempt_by_offer(c, offer)? else { return refused(ReasonCode::IdentityConflict) };
            if a.provider_id != Some(provider) {
                return refused(ReasonCode::IdentityConflict);
            }
            let Some(run) = cs::run(c, a.run_id)? else { return refused(ReasonCode::Other) };
            if tr::is_late(a.n, run.current_n) || a.phase == AttemptPhase::Ended {
                return Ok((Disposition::Late, None, None));
            }
            let step = match tr::step(&a.attempt(), &Event::CapacityDeclined, Actor::Provider) {
                Ok(st) => st,
                Err(e) => return refused(e.reason.into()),
            };
            let counted = !matches!(reason, ReasonCode::GrantProject | ReasonCode::GrantRole | ReasonCode::WorkerDraining | ReasonCode::Contended);
            let end = End { retryable: true, counted, ..End::new(Outcome::NotStarted, reason) };
            apply(tx, s, &run, &a, step, Effects { end: Some(end), at: Some(at.to_string()), ..Default::default() })?;
            Ok((Disposition::Admitted, None, None))
        }
        EventBody::SandboxSuspended { sandbox } => {
            let worker = cs::sandbox_worker_by(c, provider, &sandbox)?.map(|w| w.worker_id).unwrap_or_else(|| super::enroll::sandbox_worker(provider, &sandbox));
            let rows: Vec<(String, u32)> = {
                let mut st = c.prepare("SELECT run_id, n FROM exec_attempts WHERE worker_id = ?1 AND phase IN ('running', 'waiting', 'waking')")?;
                st.query_map([worker.hex()], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?
            };
            for (run_hex, n) in rows {
                let me = AttemptRef { run: crate::execution::ids::RunId::parse(&run_hex).map_err(|e| anyhow!("{e}"))?, n };
                let (Some(run), Some(a)) = (cs::run(tx.conn(), me.run)?, cs::attempt(tx.conn(), me)?) else { continue };
                if let Ok(step) = tr::step(&a.attempt(), &Event::SandboxSuspended, Actor::Provider) {
                    apply(tx, s, &run, &a, step, Effects { at: Some(at.to_string()), ..Default::default() })?;
                }
            }
            Ok((Disposition::Admitted, None, None))
        }
        EventBody::SandboxResumed { sandbox } => {
            let worker = cs::sandbox_worker_by(c, provider, &sandbox)?.map(|w| w.worker_id).unwrap_or_else(|| super::enroll::sandbox_worker(provider, &sandbox));
            let rows: Vec<(String, u32)> = {
                let mut st = c.prepare("SELECT run_id, n FROM exec_attempts WHERE worker_id = ?1 AND phase = 'suspended'")?;
                st.query_map([worker.hex()], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?
            };
            for (run_hex, n) in rows {
                let me = AttemptRef { run: crate::execution::ids::RunId::parse(&run_hex).map_err(|e| anyhow!("{e}"))?, n };
                let (Some(run), Some(a)) = (cs::run(tx.conn(), me.run)?, cs::attempt(tx.conn(), me)?) else { continue };
                if let Ok(step) = tr::step(&a.attempt(), &Event::WakeRequested, Actor::Observer) {
                    apply(tx, s, &run, &a, step, Effects { at: Some(at.to_string()), ..Default::default() })?;
                }
            }
            tx.conn().execute(
                "UPDATE exec_attempts SET obs_quality = 'waking', obs_reason = 'woken', obs_at = ?2 WHERE worker_id = ?1 AND phase = 'waking'",
                params![worker.hex(), at],
            )?;
            Ok((Disposition::Admitted, None, None))
        }
        EventBody::SandboxGone { sandbox, volume_kept } => {
            let worker = cs::sandbox_worker_by(c, provider, &sandbox)?.map(|w| w.worker_id).unwrap_or_else(|| super::enroll::sandbox_worker(provider, &sandbox));
            if volume_kept {
                // `SandboxGone { volume_kept: true }` updates the
                // observation only and never takes A16.
                c.execute(
                    "UPDATE exec_attempts SET obs_quality = 'unknown', obs_reason = 'paused', obs_at = ?2
                     WHERE worker_id = ?1 AND phase NOT IN ('ended', 'suspended')",
                    params![worker.hex(), at],
                )?;
            } else {
                // Volume deleted: unknown sandbox names are a no-op; for a known
                // sandbox row, mark it revoked so verify_sandbox sees gone = true, revoke
                // run tokens, end unbound via A3, and reconcile live attempts by proof.
                let exists: bool = c.query_row(
                    "SELECT EXISTS (SELECT 1 FROM exec_workers WHERE worker_id = ?1 AND kind = 'sandbox' AND provider_id = ?2)",
                    params![worker.hex(), provider.hex()],
                    |r| r.get(0),
                )?;
                if !exists {
                    return Ok((Disposition::Admitted, None, None));
                }
                c.execute("UPDATE exec_workers SET state = 'revoked', session_id = NULL, updated_at = ?2 WHERE worker_id = ?1", params![worker.hex(), at])?;
                super::agent_api::revoke_worker(c, worker, at)?;
                let rows: Vec<(String, u32)> = {
                    let mut st = tx.conn().prepare("SELECT run_id, n FROM exec_attempts WHERE worker_id = ?1 AND phase <> 'ended'")?;
                    st.query_map([worker.hex()], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?
                };
                for (run_hex, n) in rows {
                    let me = AttemptRef { run: crate::execution::ids::RunId::parse(&run_hex).map_err(|e| anyhow!("{e}"))?, n };
                    let (Some(run), Some(a)) = (cs::run(tx.conn(), me.run)?, cs::attempt(tx.conn(), me)?) else { continue };
                    if matches!(a.phase, AttemptPhase::Offered | AttemptPhase::Reserved | AttemptPhase::Preparing) {
                        if let Ok(step) = tr::step(&a.attempt(), &Event::Revoked, Actor::Observer) {
                            let end = End { retryable: true, ..End::new(Outcome::NotStarted, ReasonCode::Lost) };
                            apply(tx, s, &run, &a, step, Effects { end: Some(end), at: Some(at.to_string()), ..Default::default() })?;
                        }
                    } else {
                        super::worker_api::reconcile_sandbox_missing(tx, s, &run, &a, at)?;
                    }
                }
            }
            Ok((Disposition::Admitted, None, None))
        }
        _ => refused(ReasonCode::NoEdge),
    }
}

/// Whether an error is the database's own (a full disk, a broken file),
/// which fails a batch; a constraint a worker's event broke, or a check its
/// facts failed, isn't.
fn from_the_database(e: &anyhow::Error) -> bool {
    match e.chain().find_map(|c| c.downcast_ref::<rusqlite::Error>()) {
        Some(rusqlite::Error::SqliteFailure(f, _)) => f.code != rusqlite::ErrorCode::ConstraintViolation,
        Some(_) => true,
        None => false,
    }
}

type One = (Disposition, Option<ReasonCode>, Option<String>);

fn refused(r: ReasonCode) -> Result<One> {
    Ok((Disposition::Refused, Some(r), None))
}

/// One event in its place: its checks, its edge, and what follows it.
#[cfg(test)]
pub(crate) fn admit_one_for_test(tx: &mut Tx<'_>, s: &mut Signer<'_>, live: &super::live::Bindings, worker: WorkerId, ev: &WireEvent, at: &str) -> Result<One> {
    let mut turn = None;
    admit_one(tx, s, live, worker, ev, at, &mut turn)
}

/// One event in its place: its checks, its edge, and what follows it.
fn admit_one(
    tx: &mut Tx<'_>,
    s: &mut Signer<'_>,
    live: &super::live::Bindings,
    worker: WorkerId,
    ev: &WireEvent,
    at: &str,
    turn: &mut Option<super::live::TurnEvent>,
) -> Result<One> {
    if !ev.digest_matches() {
        return refused(ReasonCode::Other);
    }
    let Ok(body) = serde_json::from_str::<EventBody>(&ev.bytes) else { return refused(ReasonCode::Other) };
    // Provider-only events are never valid from a worker or sandbox principal.
    if matches!(
        body,
        EventBody::CapacityQueued { .. }
            | EventBody::CapacityReserved { .. }
            | EventBody::CapacityDeclined { .. }
            | EventBody::SandboxSuspended { .. }
            | EventBody::SandboxResumed { .. }
            | EventBody::SandboxGone { .. }
    ) {
        return refused(ReasonCode::NoEdge);
    }
    let on = match tr::classify(&body) {
        tr::Classified::Transition(on) => on,
        tr::Classified::Beside(_) => {
            // Events beside the table: a refused command is void;
            // a delivery's or answer's disposition settles its row;
            // a remote agent's hook writes what `agents::hook` would, by
            // its binding. A provider's go through `admit_provider`.
            if let EventBody::CommandRejected { command, .. } = &body {
                tx.conn().execute("UPDATE exec_outbox SET state = 'void' WHERE command_id = ?1 AND principal = ?2", params![command.hex(), cs::worker_principal(worker)])?;
            }
            if let (EventBody::Hook { event, session, data }, Stream::Attempt { attempt }) = (&body, &ev.stream) {
                let outcome = super::live::hook(tx, s, live, *attempt, event, session.as_deref(), data)?;
                *turn = outcome.turn;
                return Ok((Disposition::Admitted, None, outcome.entry));
            }
            if let (EventBody::Hook { event, session, data }, Stream::Principal) = (&body, &ev.stream)
                && let Some(bid) = data["binding"].as_str().and_then(|h| crate::execution::ids::BindingId::parse(h).ok())
            {
                let outcome = super::live::hook_adopted(tx, s, live, worker, bid, event, session.as_deref(), data)?;
                *turn = outcome.turn;
                return Ok((Disposition::Admitted, None, outcome.entry));
            }
            if let EventBody::Delivered { delivery, disposition } = &body {
                crate::control::bindings::delivered(tx, s, live, worker, *delivery, disposition)?;
            }
            if let (EventBody::ResultReady { name, version, marker, files, bundle }, Stream::Attempt { attempt }) = (&body, &ev.stream) {
                let (disp, reason) = super::results::admit(tx, worker, *attempt, name, *version, marker, files, bundle.as_ref(), at)?;
                return Ok((disp, reason, None));
            }
            if let (EventBody::CheckpointReady { checkpoint }, Stream::Attempt { attempt }) = (&body, &ev.stream) {
                let (disp, reason) = super::checkpoints::take(tx, worker, *attempt, checkpoint, at)?;
                return Ok((disp, reason, None));
            }
            if let (EventBody::Refreshed { .. }, Stream::Attempt { attempt }) = (&body, &ev.stream) {
                let c = tx.conn();
                let (Some(run), Some(a)) = (cs::run(c, attempt.run)?, cs::attempt(c, *attempt)?) else { return refused(ReasonCode::Other) };
                if a.worker_id != Some(worker) {
                    return refused(ReasonCode::IdentityConflict);
                }
                if run.current_n != Some(attempt.n) || a.phase == AttemptPhase::Ended {
                    return Ok((Disposition::Late, None, None));
                }
                return Ok((Disposition::Admitted, None, None));
            }
            if let EventBody::Subagents { app, session, cwd, subagents } = &body {
                let Stream::Attempt { attempt } = ev.stream else { return refused(ReasonCode::NoEdge) };
                return admit_subagents(tx, s, live, worker, attempt, app, session, cwd.as_deref(), subagents);
            }
            if let EventBody::ChecksReported { lineage, generation, head, dirty, reports, refused } = &body {
                return super::checks::take(tx, s, worker, &ev.stream, lineage, *generation, head, *dirty, reports, *refused);
            }
            if let (EventBody::UsageReported { rows }, Stream::Attempt { attempt }) = (&body, &ev.stream) {
                let c = tx.conn();
                let (Some(run), Some(a)) = (cs::run(c, attempt.run)?, cs::attempt(c, *attempt)?) else {
                    return refused(ReasonCode::Other);
                };
                if a.worker_id != Some(worker) {
                    return refused(ReasonCode::IdentityConflict);
                }
                if rows.len() > wire::MAX_USAGE_ROWS {
                    return refused(ReasonCode::Other);
                }
                let worker_label = cs::worker(c, worker)?.map(|w| w.label).unwrap_or_default();
                let mut valid = Vec::with_capacity(rows.len());
                for r in rows {
                    if r.file.is_empty()
                        || r.file.len() > 256
                        || r.provider.is_empty()
                        || r.provider.len() > 64
                        || r.model.is_empty()
                        || r.model.len() > 128
                        || r.minute <= 0
                        || r.write_1h < 0
                        || r.tokens.iter().any(|&t| !(0..=crate::usage::MAX_REPORTED_TOKENS).contains(&t))
                        || r.write_1h > r.tokens[2]
                    {
                        return refused(ReasonCode::Other);
                    }
                    valid.push(crate::usage::Row {
                        file: r.file.clone(),
                        minute: r.minute,
                        provider: r.provider.clone(),
                        model: r.model.clone(),
                        docket: run.docket.clone(),
                        tokens: r.tokens,
                        write_1h: r.write_1h,
                    });
                }
                if !valid.is_empty() {
                    crate::store::upsert_usage_rows(c, &valid, &worker_label)?;
                    enforce_docket_budget_in_tx(tx, s, &run.docket, at)?;
                }
                return Ok((Disposition::Admitted, None, None));
            }
            return Ok((Disposition::Admitted, None, None));
        }
    };
    let Stream::Attempt { attempt: me } = ev.stream else { return refused(ReasonCode::NoEdge) };
    let c = tx.conn();
    let (Some(run), Some(a)) = (cs::run(c, me.run)?, cs::attempt(c, me)?) else { return refused(ReasonCode::Other) };
    if a.worker_id != Some(worker) {
        return refused(ReasonCode::IdentityConflict);
    }
    // The worker's stop or absence proof for an attempt
    // `mark_lost` ended and kept charged lets its slot and lock go.
    if a.held && matches!(body, EventBody::Stopped { .. } | EventBody::WrapperGone { .. } | EventBody::NotAdmitted { .. }) {
        cs::release_held(c, me, &crate::time::now_ms())?;
        return Ok((Disposition::Admitted, None, None));
    }
    // A remote worker's verified receipt is stop proof too.
    if a.held
        && let EventBody::Ended { receipt } = &body
    {
        if verified_receipt(c, worker, me, receipt)?.is_none() {
            return refused(ReasonCode::IdentityConflict);
        }
        cs::release_held(c, me, &crate::time::now_ms())?;
        return Ok((Disposition::Admitted, None, None));
    }
    if tr::is_late(a.n, run.current_n) {
        return Ok((Disposition::Late, None, None));
    }
    let binding = cs::binding_of(c, me)?;
    let binds = cs::binds_of(c, me)?;
    // The facts a guard reads, and the checks the guards don't make.
    let mut fx = Effects { at: Some(at.to_string()), ..Default::default() };
    let mut restore_cp: Option<Digest> = None;
    let mut restore_failed: Option<ReasonCode> = None;
    let mut mismatch_converted = false;
    let event = match &body {
        EventBody::Reserved { offer, .. } | EventBody::Declined { offer, .. } if a.offer_id != Some(*offer) => return refused(ReasonCode::IdentityConflict),
        EventBody::Reserved { .. } => Event::Reserved,
        EventBody::Declined { reason, permanent, .. } => {
            let (retryable, counted) = declined_fate(c, &run, worker, *reason, *permanent)?;
            fx.end = Some(End { retryable, counted, ..End::new(Outcome::NotStarted, *reason) });
            Event::Declined
        }
        EventBody::Preparing { .. } => Event::Preparing,
        EventBody::Prepared { head, tree, .. } => {
            restore_cp = prepare_checkpoint(c, me)?;
            if let Some(cp_d) = &restore_cp {
                let expected: Option<(String, String)> =
                    c.query_row("SELECT tip, tree FROM exec_checkpoints WHERE digest = ?1 AND state = 'verified'", [cp_d.as_str()], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
                let matched =
                    expected.as_ref().is_some_and(|(tip, tr)| head.as_ref().map(|h| h.as_str()) == Some(tip.as_str()) && tree.as_ref().map(|t| t.as_str()) == Some(tr.as_str()));
                if !matched {
                    restore_failed = Some(ReasonCode::CheckpointMismatch);
                    mismatch_converted = true;
                    fx.end = Some(End { retryable: false, counted: true, ..End::new(Outcome::NotStarted, ReasonCode::CheckpointMismatch) });
                    Event::PrepareFailed
                } else {
                    Event::Prepared
                }
            } else {
                Event::Prepared
            }
        }
        EventBody::PrepareFailed { reason, permanent, .. } => {
            restore_cp = prepare_checkpoint(c, me)?;
            if restore_cp.is_some() && matches!(reason, ReasonCode::CheckpointMismatch | ReasonCode::CheckpointIncomplete) {
                restore_failed = Some(*reason);
                fx.end = Some(End { retryable: false, counted: true, ..End::new(Outcome::NotStarted, *reason) });
            } else {
                let (retryable, counted) = declined_fate(c, &run, worker, *reason, *permanent)?;
                fx.end = Some(End { retryable, counted, ..End::new(Outcome::NotStarted, *reason) });
            }
            Event::PrepareFailed
        }
        EventBody::Bound { binding: b } => {
            let Some(bind) = binds.iter().find(|x| x.binding == b.binding) else { return refused(ReasonCode::IdentityConflict) };
            if b.correlation != Some(bind.correlation) || b.generation != bind.generation || b.attempt != me {
                return refused(ReasonCode::IdentityConflict);
            }
            // One live binding per pane: a pane another binding holds isn't this one's.
            let held: bool = c.query_row(
                "SELECT EXISTS (SELECT 1 FROM exec_bindings WHERE instance = ?1 AND block = ?2 AND state <> 'released' AND binding_id <> ?3)",
                params![b.instance, b.block, b.binding.hex()],
                |r| r.get(0),
            )?;
            if held {
                return refused(ReasonCode::IdentityConflict);
            }
            Event::Bound
        }
        EventBody::Registered { binding: b, block } => {
            if !binds.iter().any(|x| x.binding == *b) {
                return refused(ReasonCode::IdentityConflict);
            }
            // One live binding per pane: a pane another binding holds isn't this one's.
            let held: bool = c.query_row(
                "SELECT EXISTS (SELECT 1 FROM exec_bindings WHERE instance = ?1 AND block = ?2 AND state <> 'released' AND binding_id <> ?3)",
                params![runtime_of(c, worker)?, block, b.hex()],
                |r| r.get(0),
            )?;
            if held {
                return refused(ReasonCode::IdentityConflict);
            }
            Event::Registered
        }
        EventBody::NotCreated { binding: b, .. } => {
            let Some(i) = binds.iter().position(|x| x.binding == *b) else { return refused(ReasonCode::IdentityConflict) };
            fx.end = Some(End::new(Outcome::NotStarted, ReasonCode::NotCreated));
            Event::NotCreated { spawn: i as u32 + 1 }
        }
        EventBody::CreateUncertain { binding: b, .. } => {
            if !binds.iter().any(|x| x.binding == *b) {
                return refused(ReasonCode::IdentityConflict);
            }
            fx.reason = Some(ReasonCode::CreateUnknown);
            Event::CreateUncertain
        }
        EventBody::Started { binding: b, activation, generation } => {
            if binding.as_ref().map(|x| x.binding_id) != Some(*b) {
                return refused(ReasonCode::IdentityConflict);
            }
            // A remote `Started` needs the activation this control plane
            // issued for its binding and generation, as the embedded path's
            // admission checks for A11. One it never
            // issued is a contradiction (A26), never a start.
            if a.kind == AttemptKind::Remote {
                let issued = cs::activation(c, *activation)?.is_some_and(|(bid, state)| bid == *b && matches!(state.as_str(), "issued" | "consumed"));
                if !issued || binding.as_ref().is_some_and(|x| x.generation != *generation) {
                    if let Ok(step) = tr::step(&a.attempt(), &Event::Conflict, Actor::Observer) {
                        apply(tx, s, &run, &a, step, Effects { reason: Some(ReasonCode::StreamConflict), ..Default::default() })?;
                    }
                    return refused(ReasonCode::StreamConflict);
                }
            }
            Event::Started
        }
        EventBody::ActivationRefused { reason, .. } => {
            fx.end = Some(End::new(Outcome::NotStarted, if *reason == ReasonCode::Other { ReasonCode::ActivationRefused } else { *reason }));
            Event::ActivationRefused
        }
        EventBody::WrapperGone { binding: b, reason } => {
            if !binds.iter().any(|x| x.binding == *b) {
                return refused(ReasonCode::IdentityConflict);
            }
            // An unconsumed activation voided at boot (`activation_expired`)
            // never started an agent: requeue the run (R4) so attempt 2
            // starts it, bounded by MAX_REQUEUES.
            let retryable = *reason == ReasonCode::ActivationExpired;
            fx.end = Some(End { retryable, ..End::new(Outcome::NotStarted, *reason) });
            Event::WrapperGone
        }
        EventBody::NotAdmitted { binding: b, .. } => {
            if !binds.iter().any(|x| x.binding == *b) {
                return refused(ReasonCode::IdentityConflict);
            }
            fx.end = Some(End::new(Outcome::NotStarted, ReasonCode::NotAdmitted));
            Event::NotAdmitted
        }
        EventBody::Rebound { .. } => Event::Rebound,
        EventBody::Waiting { reason, .. } => {
            fx.reason = Some(*reason);
            Event::Waiting
        }
        EventBody::Resumed => Event::Resumed,
        EventBody::Suspended { .. } => Event::Suspended,
        EventBody::Woken => {
            let waiting = binding.as_ref().is_some_and(|b| live.get(b.binding_id).is_some_and(|v| v.prompt.is_some()));
            Event::Woken { waiting }
        }
        EventBody::Finishing => Event::Finishing,
        EventBody::Ended { receipt } => {
            let Some(r) = verified_receipt(c, worker, me, receipt)? else { return refused(ReasonCode::IdentityConflict) };
            if tr::receipt_fate(&a.attempt()) == tr::ReceiptFate::Late {
                // A20b: the cancel committed first. Kept, never acted on.
                let d = Digest::of(receipt.as_bytes());
                tx.put_blob(d.hex(), receipt.as_bytes(), &crate::time::now_ms())?;
                tx.conn().execute(
                    "INSERT OR IGNORE INTO exec_receipts (run_id, n, digest, worker_id, outcome, disposition, at) VALUES (?1, ?2, ?3, ?4, ?5, 'late', ?6)",
                    params![me.run.hex(), me.n, d.as_str(), worker.hex(), cs::word(&r.outcome), crate::time::now_ms()],
                )?;
                fx.end = Some(End { exit: r.exit, receipt: Some((receipt.clone(), worker)), ..End::new(r.outcome, r.reason) });
            } else {
                // Resolve `Exited` against required results (`Completed` or `Exited(ResultMissing)`).
                let (outcome, reason) = super::results::resolve_outcome(tx.conn(), &run, me, r.outcome, r.reason)?;
                fx.end = Some(End { exit: r.exit, receipt: Some((receipt.clone(), worker)), ..End::new(outcome, reason) });
            }
            Event::Ended
        }
        EventBody::Stopped { never_started, process_gone, .. } => {
            // A21u: from Unknown, a stop proves an end only for a run
            // that was canceled.
            if a.phase == AttemptPhase::Unknown && run.desired != Desired::Cancel {
                return refused(ReasonCode::Other);
            }
            fx.end = Some(End::new(Outcome::Canceled, ReasonCode::CanceledByOwner));
            Event::Stopped { never_started: *never_started, process_gone: *process_gone }
        }
        _ => return refused(ReasonCode::NoEdge),
    };
    if !mismatch_converted {
        debug_assert_eq!(event.on(), on);
    }
    // A create's reply that comes after its wrapper registered, was
    // activated and admitted (the create runs beside the worker's other
    // commands): no edge takes `bound` from Running, but it's the pane's
    // identity A7 writes, so it fills in the binding its `Registered` made,
    // for the same pane, and changes nothing else.
    // Only for a live attempt: an Ended or Quarantined one refuses it
    // (`no_edge`), as before (R2-8).
    if let EventBody::Bound { binding: b } = &body
        && matches!(a.phase, AttemptPhase::Running | AttemptPhase::Waiting | AttemptPhase::Suspended | AttemptPhase::Waking | AttemptPhase::Finishing)
        && let Some(row) = cs::binding(tx.conn(), b.binding)?
        && row.session.is_none()
        && row.block.as_deref() == Some(b.block.as_str())
    {
        cs::set_binding_pane(tx.conn(), b, &crate::time::now_ms())?;
        return Ok((Disposition::Admitted, None, None));
    }
    let step = match tr::step(&a.attempt(), &event, Actor::Worker) {
        Ok(st) => st,
        Err(e) => return refused(e.reason.into()),
    };
    // A create refused after the cancel committed ends it canceled.
    if step.edge == Edge::A8s {
        let why = if run.desired == Desired::Cancel { ReasonCode::CanceledByOwner } else { ReasonCode::NotCreated };
        fx.end = Some(End::new(Outcome::Canceled, why));
    }
    // A20b keeps the receipt and changes nothing else.
    if step.edge == Edge::A20b {
        return Ok((Disposition::Admitted, None, None));
    }
    // An end the edge can't record (a receipt saying `canceled` for A19):
    // refused, with nothing changed.
    if step.to == AttemptPhase::Ended
        && let Some(end) = &fx.end
        && !step.edge.outcomes().is_empty()
        && !step.edge.outcomes().contains(&end.outcome)
    {
        return refused(ReasonCode::Other);
    }
    if let Some(b) = &binding
        && matches!(step.to, AttemptPhase::Ended)
    {
        fx.release = Some(json!({ "reason": cs::word(&fx.end.as_ref().map_or(ReasonCode::Other, |e| e.reason)).replace('_', " "), "block": b.block }));
        live.forget(b.binding_id);
    }
    if step.edge == Edge::A20a && matches!(body, EventBody::Started { .. }) {
        fx.claim = binding.as_ref().map(|b| json!({ "source": "wheelhouse", "agent": { "app": "agent", "host": "local", "block": b.block, "rex_session": "", "pane": b.label } }));
    }
    // A remote attempt's start (A11, A23a): the claim the embedded path's
    // `started_embedded` writes, its agent on the worker's Rex.
    let remote_start = matches!(step.edge, Edge::A11 | Edge::A23a) && a.kind == AttemptKind::Remote && matches!(body, EventBody::Started { .. });
    if remote_start && let Some(b) = &binding {
        fx.claim = Some(remote_claim(tx.conn(), &run, b, worker)?);
    }
    // Same-phase edges that only record a binding's facts (A7, A29).
    match (&body, step.edge) {
        (EventBody::Bound { binding: b }, Edge::A7) => {
            if cs::binding(tx.conn(), b.binding)?.is_none() {
                cs::insert_binding(
                    tx.conn(),
                    &cs::NewBinding {
                        binding_id: b.binding,
                        attempt: me,
                        generation: b.generation,
                        worker_id: worker,
                        instance: &b.instance,
                        session: Some(&b.session),
                        window: b.window.as_deref(),
                        block: Some(&b.block),
                        label: &b.label,
                        agent_session: None,
                        activation: a.activation,
                        correlation: b.correlation,
                        state: BindingState::Pending,
                        at: &crate::time::now_ms(),
                    },
                )?;
            } else {
                cs::set_binding_pane(tx.conn(), b, &crate::time::now_ms())?;
            }
        }
        // What A7 persists for `registered`: the binding's row
        // `pending`, when its `Bound` hasn't come (a wrapper that registered
        // before its create's reply, or after the hub already saw its pane:
        // then the worker says no `Bound` at all). Its Bind gives
        // the correlation, generation and name; its session comes with a
        // later `Bound`, or at the exec (`control::embedded`).
        (EventBody::Registered { binding: b, block }, Edge::A7) => {
            if cs::binding(tx.conn(), *b)?.is_none()
                && let Some(bind) = binds.iter().find(|x| x.binding == *b)
            {
                cs::insert_binding(
                    tx.conn(),
                    &cs::NewBinding {
                        binding_id: *b,
                        attempt: me,
                        generation: bind.generation,
                        worker_id: worker,
                        instance: &runtime_of(tx.conn(), worker)?,
                        session: None,
                        window: None,
                        block: Some(block),
                        label: &bind.label,
                        agent_session: None,
                        activation: a.activation,
                        correlation: Some(bind.correlation),
                        state: BindingState::Pending,
                        at: &crate::time::now_ms(),
                    },
                )?;
            }
        }
        (EventBody::Rebound { binding: b }, Edge::A29) => {
            tx.conn().execute(
                "UPDATE exec_bindings SET generation = ?2, agent_session = ?3, updated_at = ?4 WHERE binding_id = ?1",
                params![b.binding.hex(), b.generation, b.agent_session, crate::time::now_ms()],
            )?;
        }
        _ => {}
    }
    let applied = apply(tx, s, &run, &a, step, fx)?;
    if let Some(lineage) = a.workspace_key.as_deref().and_then(super::lineages::lineage_from_key) {
        if step.edge == Edge::A5 {
            super::lineages::on_a5(tx.conn(), lineage, worker, me, restore_cp.is_some(), at)?;
        } else if let Some(why) = restore_failed {
            super::lineages::on_restore_failed(tx.conn(), lineage, why, at)?;
        }
        if remote_start {
            super::lineages::on_a11(tx.conn(), lineage, me, at)?;
        }
    }
    if remote_start {
        remote_started(tx, s, &run, binding.as_ref())?;
    }
    // A remote end of an agent that ran (A19, and A21 or A21u with its
    // process gone): the tracker's status rule for a release, the one the
    // embedded path's A19t takes, the check for another live run on it included.
    let ran = match &body {
        EventBody::Stopped { process_gone, .. } => *process_gone,
        _ => true,
    };
    if a.kind == AttemptKind::Remote && matches!(step.edge, Edge::A19 | Edge::A21 | Edge::A21u) && ran {
        super::agent_tx::status_on_release(tx, s, &run.docket, "done")?;
    }
    // Decide `keep_volume` from the workspace isolation mode and docket state AFTER
    // A19's status rule runs:
    // - Blind-review sandboxes are ephemeral: immediately reclaim their PVCs with
    //   `keep_volume: false, reason: "blind_run_ended"` so they never linger until
    //   the PR docket closes.
    // - Ordinary dockets auto-close `done` -> `keep_volume: false`.
    // - Interactive/writable runs on open dockets keep their volume (`keep_volume: true`)
    //   until closed or dropped later.
    if step.to == AttemptPhase::Ended && a.provider_id.is_some() {
        let is_blind =
            run.spec().ok().is_some_and(|sp| matches!(sp.workspace, crate::execution::spec::WorkspaceSpec::Git { mode: crate::execution::spec::IsolationMode::Blind, .. }));
        let (keep_volume, reason) = if is_blind { (false, Some("blind_run_ended".to_string())) } else { (tx.state(&run.docket)?.is_some_and(|st| st.is_open()), None) };
        let _ = super::providers::release_sandbox_if_idle_with_reason(tx.conn(), worker, keep_volume, reason, at)?;
    }
    follow_up(tx, s, &run, &applied, step, &body)?;
    // The entry it produced; or, when its docket was shared after the fact,
    // that its entries were dropped.
    let stored = applied.written.iter().find_map(|w| match w {
        Written::Stored(st) => Some(st.id.clone()),
        _ => None,
    });
    let entry = stored.or_else(|| {
        applied.written.iter().find_map(|w| match w {
            Written::Dropped(why) => Some(format!("dropped: {why}")),
            _ => None,
        })
    });
    Ok((Disposition::Admitted, None, entry))
}

/// Evaluate per-docket soft warn (`docket_cost_warn_usd`) and hard cap
/// (`effective_cap_usd`) inside an open store transaction after usage rows are
/// recorded. Fast no-op when no budget guardrails are configured.
pub(crate) fn enforce_docket_budget_in_tx(tx: &mut Tx<'_>, s: &mut Signer<'_>, docket: &str, at: &str) -> Result<()> {
    let settings = crate::settings::registry::execution_settings();
    let has_override: bool = tx
        .conn()
        .query_row("SELECT EXISTS (SELECT 1 FROM docket_budget_overrides WHERE docket = ?1 AND cap_usd IS NOT NULL AND unlimited = 0)", [docket], |r| r.get(0))
        .unwrap_or(false);
    if settings.docket_cost_warn_usd.is_none() && settings.docket_cost_cap_usd.is_none() && !has_override {
        return Ok(());
    }
    if s.writable(tx, docket).is_err() {
        return Ok(());
    }
    let Some(st) = tx.state(docket)? else {
        return Ok(());
    };
    if !st.is_open() {
        return Ok(());
    }
    let prices = crate::pricing::Prices::load();
    let usage = crate::store::docket_usage_on(tx.conn(), docket, &prices, &settings, at)?;

    // Soft warning: record a concise docket note + meta marker at most once per docket.
    if usage.budget.warn_exceeded
        && let Some(warn_usd) = usage.budget.warn_usd
    {
        let meta_key = format!("budget.warned.{docket}");
        let already: bool = tx.conn().query_row("SELECT EXISTS (SELECT 1 FROM meta WHERE k = ?1)", [&meta_key], |r| r.get(0))?;
        if !already {
            tx.conn().execute("INSERT OR REPLACE INTO meta (k, v) VALUES (?1, ?2)", params![meta_key, at])?;
            let spent = crate::pricing::money(usage.cost_micros);
            let thresh = crate::pricing::money((warn_usd * 1e6).round() as i64);
            let body = format!("Budget warning: {docket} spend reached {spent} (warning threshold {thresh}).");
            let data = json!({
                "what": "budget",
                "reason": "budget_warn",
                "cost_usd": usage.cost_usd,
                "warn_usd": warn_usd,
            });
            let note = s.sign(tx, docket, "note", &Who::Hub, Some(body), data, Vec::new())?;
            tx.append_staged(&note)?;
        }
    }

    // Hard cap: place a docket hold (if not already held) and note how to override.
    if usage.budget.cap_exceeded
        && st.hold.is_none()
        && let Some(cap_usd) = usage.budget.effective_cap_usd
    {
        let spent = crate::pricing::money(usage.cost_micros);
        let cap_words = crate::pricing::money((cap_usd * 1e6).round() as i64);
        let hold_reason = format!("budget_exceeded: spend {spent} reached cap {cap_words}");
        let set = s.sign(tx, docket, "set", &Who::Hub, None, json!({ "hold": hold_reason }), Vec::new())?;
        tx.append_staged(&set)?;
        let body = format!(
            "Docket held ({}): {docket} spend reached {spent} (cap {cap_words}). Override via POST /api/v1/dockets/{docket}/budget-override or raise execution.docket_cost_cap_usd.",
            cs::word(&ReasonCode::BudgetExceeded)
        );
        let data = json!({
            "what": "budget",
            "reason": ReasonCode::BudgetExceeded,
            "cost_usd": usage.cost_usd,
            "cap_usd": cap_usd,
        });
        let note = s.sign(tx, docket, "note", &Who::Hub, Some(body), data, Vec::new())?;
        tx.append_staged(&note)?;
    }
    Ok(())
}

/// The claim a remote attempt's start writes (A11's Record column): as
/// `started_embedded`'s, its pane on the worker's Rex, named by the worker.
pub(crate) fn remote_claim(c: &rusqlite::Connection, run: &RunRow, b: &cs::BindingRow, worker: WorkerId) -> Result<Value> {
    let spec = run.spec()?;
    let policy = run.policy();
    let shown = policy.shown.clone().unwrap_or_else(|| match &spec.workspace {
        crate::execution::spec::WorkspaceSpec::Folder { path } => crate::paths::tilde(path),
        crate::execution::spec::WorkspaceSpec::Git { repo, .. } => repo.clone(),
    });
    let session = if policy.session_label.is_empty() { crate::start::SESSION.to_string() } else { policy.session_label.clone() };
    // The worker's name, as `worker:<label>`: never a Rex host's (`rex:`)
    // nor this Mac's, so nothing here takes the pane for one of its own.
    let host = format!("worker:{}", cs::worker(c, worker)?.map(|w| w.label).unwrap_or_default());
    let agent = crate::record::fold::AgentRef {
        app: cs::word(&spec.agent.app),
        host,
        block: b.block.clone().unwrap_or_default(),
        rex_session: session,
        pane: b.label.clone(),
        cwd: Some(shown),
    };
    let mut claim = json!({ "source": "wheelhouse", "agent": agent });
    if let Some(role) = &spec.role.label {
        claim["role"] = Value::String(role.clone());
    }
    Ok(claim)
}

/// After a remote attempt's start commits its claim: the docket goes
/// `in_progress` from `todo`, and its prompt is noted, as the embedded
/// path does (A11's Record column).
fn remote_started(tx: &mut Tx<'_>, s: &mut Signer<'_>, run: &RunRow, b: Option<&cs::BindingRow>) -> Result<()> {
    if let Some(b) = b {
        tx.conn().execute(
            "UPDATE exec_activations SET state = 'consumed', settled_at = ?2 WHERE binding_id = ?1 AND state = 'issued'",
            params![b.binding_id.hex(), crate::time::now_ms()],
        )?;
    }
    if s.writable(tx, &run.docket).is_err() {
        return Ok(());
    }
    if tx.state(&run.docket)?.is_some_and(|st| st.status == "todo") {
        let set = s.sign(tx, &run.docket, "set", &Who::Hub, None, json!({ "status": "in_progress" }), Vec::new())?;
        tx.append_staged(&set)?;
    }
    let prompt = run.spec()?.prompt.map(|p| p.text).filter(|p| !p.is_empty());
    if let Some(p) = prompt {
        let block = b.and_then(|b| b.block.clone()).unwrap_or_default();
        let n = s.sign(tx, &run.docket, "note", &Who::Owner, Some(p), json!({ "via": "prompt", "from": "wheelhouse", "block": block }), Vec::new())?;
        tx.append_staged(&n)?;
    }
    Ok(())
}

/// Admit `EventBody::Subagents` (`subagents.v1`): verify worker ownership and
/// current attempt, dedupe terminal subagents against existing and queued
/// docket entries, append compact chunked `kind: "subagents"` entries with
/// `reported_by` via `record_outbox::write`, and refresh `live`.
#[allow(clippy::too_many_arguments)]
fn admit_subagents(
    tx: &mut Tx<'_>,
    s: &mut Signer<'_>,
    live: &super::live::Bindings,
    worker: WorkerId,
    attempt: AttemptRef,
    app: &str,
    session: &str,
    cwd: Option<&str>,
    incoming: &[Value],
) -> Result<One> {
    let c = tx.conn();
    let (Some(run), Some(a)) = (cs::run(c, attempt.run)?, cs::attempt(c, attempt)?) else { return refused(ReasonCode::Other) };
    if a.worker_id != Some(worker) {
        return refused(ReasonCode::IdentityConflict);
    }
    if tr::is_late(a.n, run.current_n) {
        return Ok((Disposition::Late, None, None));
    }
    let Some(app_norm) = crate::subagents::normalize_app(app) else { return refused(ReasonCode::Other) };
    let session = session.trim();
    if session.is_empty() || incoming.is_empty() {
        return Ok((Disposition::Admitted, None, None));
    }

    // Dedupe against both committed docket entries and queued record-outbox entries.
    let mut existing_data: Vec<Value> = {
        let mut st = c.prepare("SELECT envelope FROM entries WHERE docket = ?1 AND kind = 'subagents' ORDER BY seq")?;
        let envs: Vec<String> = st.query_map([&run.docket], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<_>>()?;
        envs.into_iter()
            .filter_map(|env| serde_json::from_str::<Envelope>(&env).ok())
            .filter_map(|env| env.payload_bytes().ok())
            .filter_map(|b| serde_json::from_slice::<crate::record::Entry>(&b).ok())
            .map(|e| e.data)
            .collect()
    };
    for q in record_outbox::queued(c, &run.docket)? {
        if q.kind == "subagents" {
            existing_data.push(q.data);
        }
    }
    let mut recorded = crate::subagents::recorded_fingerprints_from_data(existing_data.iter());
    let mut fresh: Vec<Value> = Vec::new();
    for raw in incoming {
        let sub = crate::subagents::compact_subagent(raw.clone());
        let fp = crate::subagents::fingerprint(&sub);
        let Some(id) = sub["id"].as_str().filter(|x| !x.is_empty()).map(str::to_string) else { continue };
        let key = (app_norm.to_string(), session.to_string(), id);
        if crate::subagents::should_record(recorded.get(&key), &fp) {
            recorded.insert(key, fp);
            fresh.push(sub);
        }
    }
    if fresh.is_empty() {
        return Ok((Disposition::Admitted, None, None));
    }

    let worker_label = cs::worker(c, worker)?.map(|w| w.label).unwrap_or_default();
    let binding = cs::binding_of(c, attempt)?;
    let spec = run.spec()?;
    let policy = run.policy();
    let shown_cwd = cwd.filter(|s| !s.trim().is_empty()).map(str::to_string).or_else(|| policy.shown.clone()).unwrap_or_else(|| match &spec.workspace {
        crate::execution::spec::WorkspaceSpec::Folder { path } => crate::paths::tilde(path),
        crate::execution::spec::WorkspaceSpec::Git { repo, .. } => repo.clone(),
    });
    let pane = binding.as_ref().map(|b| b.label.clone()).filter(|l| !l.is_empty()).unwrap_or_else(|| run.docket.clone());
    let label = spec.role.label.clone().filter(|l| !l.trim().is_empty()).unwrap_or(pane);
    let block = binding.as_ref().and_then(|b| b.block.clone());
    let began_at = a.created_at.clone();

    let mut base = json!({
        "app": app_norm,
        "label": label,
        "round": Value::Null,
        "session": session,
        "cwd": shown_cwd,
        "began_at": began_at,
        "host": format!("worker:{worker_label}"),
        "reported_by": { "worker": worker, "label": worker_label },
    });
    if let Some(blk) = block {
        base["block"] = json!(blk);
    }

    let chunks = crate::subagents::chunk_subagents(&base, fresh.clone(), crate::subagents::RECORD_ENTRY_MAX_BYTES);
    let mut first_id: Option<String> = None;
    for chunk_data in chunks {
        let count = chunk_data["subagents"].as_array().map_or(0, Vec::len);
        if count == 0 {
            continue;
        }
        let body = crate::subagents::finished_body(count);
        let written =
            record_outbox::write(tx, s, RunEntry { docket: &run.docket, kind: "subagents", body: Some(body), data: chunk_data, blobs: Vec::new(), run: run.run_id, n: Some(a.n) })?;
        if first_id.is_none()
            && let Written::Stored(st) = written
        {
            first_id = Some(st.id);
        }
    }

    if let Ok(Some(agent)) = super::live::agent_of(tx.conn(), attempt) {
        live.note_admitted_subagents(&agent, app_norm, session, Some(&shown_cwd), &fresh);
    }
    Ok((Disposition::Admitted, None, first_id))
}

/// A decline or a failed preparation: whether R4 may queue the run again,
/// and whether that requeue counts. A grant's reason,
/// or `contended`, is never permanent and never counted; nor is a decline from a worker
/// that's draining now. A per-worker permanent failure leaves the worker
/// out for the run's life (row 0) and requeues it, uncounted, while another
/// candidate could take it; pinned, or with none, the run ends (R6).
fn declined_fate(c: &rusqlite::Connection, run: &RunRow, worker: WorkerId, reason: ReasonCode, permanent: bool) -> Result<(bool, bool)> {
    // A contention between two control planes for one workspace
    // waits for it, uncounted too.
    if matches!(reason, ReasonCode::GrantProject | ReasonCode::GrantRole | ReasonCode::NotInPool | ReasonCode::Contended) {
        return Ok((true, false));
    }
    let draining = cs::worker(c, worker)?.is_some_and(|w| w.state == "draining");
    if !permanent {
        return Ok((true, !draining));
    }
    let spec = run.spec()?;
    let now = crate::time::now_ms(); // only for `declined`'s ages, which this doesn't read
    let mut excluded: std::collections::BTreeSet<WorkerId> = super::dispatch::declined(c, run, &now)?.into_iter().filter(|d| d.permanent).map(|d| d.worker).collect();
    excluded.insert(worker);
    let (workers, pools, provider_pools, auto_pools) = super::dispatch::candidates_with_pools(c, run, &spec)?;
    Ok(if crate::scheduler::any_other_with_pools(&workers, &pools, &provider_pools, &auto_pools, &spec, &excluded) { (true, false) } else { (false, true) })
}

/// A remote worker's receipt, checked (A19): it names this attempt and
/// this worker, and verifies under the key of its own enrollment, retired
/// or not (`exec_worker_keys`), with `first_enrollment ≤
/// receipt.enrollment ≤ enrollment` for the attempt: an `Ended` signed by
/// the old key and resent after a rotation is admitted, and a retired key
/// can't sign for an attempt reserved after it was retired.
pub(crate) fn verified_receipt(c: &rusqlite::Connection, worker: WorkerId, me: AttemptRef, envelope: &str) -> Result<Option<Receipt>> {
    let Ok(env) = serde_json::from_str::<Envelope>(envelope) else { return Ok(None) };
    // Its enrollment says which key to check it with; nothing is taken from
    // it until it verifies.
    let Ok(bytes) = env.payload_bytes() else { return Ok(None) };
    let Ok(r) = serde_json::from_slice::<Receipt>(&bytes) else { return Ok(None) };
    if r.attempt != me || r.worker != worker {
        return Ok(None);
    }
    let Some((key, pk)) = receipt_key_pk(c, worker, me, r.enrollment)? else { return Ok(None) };
    if env.verify_with(RECEIPT_PAYLOAD_TYPE, |k| (k == key).then(|| pk.clone())).is_err() {
        return Ok(None);
    }
    Ok(Some(r))
}

/// The receipt check: the key a receipt naming `enrollment`
/// verifies by, for `attempt` on `worker`, when `first_enrollment ≤
/// enrollment ≤ enrollment` of that attempt holds; none otherwise. A
/// rotation moves an attempt's enrollment forward, so an `Ended`
/// the old key signed, resent after it, still verifies, and a retired key
/// can't sign for an attempt reserved after it was retired. The one copy
/// of the rule: `control::enroll`'s tests call it too.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn receipt_key(c: &rusqlite::Connection, worker: WorkerId, attempt: AttemptRef, enrollment: crate::execution::ids::EnrollmentGen) -> Result<Option<String>> {
    Ok(receipt_key_pk(c, worker, attempt, enrollment)?.map(|(k, _)| k))
}

/// Like [`receipt_key`], also returning the verified [`crate::crypto::PublicKey`]
/// (binding compact `mldsa65:` key ids to their stored `pubkey`).
pub(crate) fn receipt_key_pk(
    c: &rusqlite::Connection,
    worker: WorkerId,
    attempt: AttemptRef,
    enrollment: crate::execution::ids::EnrollmentGen,
) -> Result<Option<(String, crate::crypto::PublicKey)>> {
    let Some(a) = cs::attempt(c, attempt)? else { return Ok(None) };
    if a.worker_id != Some(worker) {
        return Ok(None);
    }
    let now = match a.enrollment {
        Some(n) => n,
        None => cs::worker(c, worker)?.map_or(1, |w| w.enrollment),
    };
    let first = a.first_enrollment.unwrap_or(now);
    if !(first..=now).contains(&enrollment) {
        return Ok(None);
    }
    key_pk_of(c, worker, enrollment)
}

/// The key a worker held at `enrollment`: its `exec_worker_keys` row, or,
/// for its current enrollment with no row (an enrollment made before its
/// rows were written), its key now.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn key_of(c: &rusqlite::Connection, worker: WorkerId, enrollment: crate::execution::ids::EnrollmentGen) -> Result<Option<String>> {
    Ok(key_pk_of(c, worker, enrollment)?.map(|(k, _)| k))
}

/// Like [`key_of`], returning `(keyid, PublicKey)` bound via `PublicKey::from_wire`.
pub(crate) fn key_pk_of(c: &rusqlite::Connection, worker: WorkerId, enrollment: crate::execution::ids::EnrollmentGen) -> Result<Option<(String, crate::crypto::PublicKey)>> {
    let kept: Option<(String, Option<String>)> = c
        .query_row("SELECT key, pubkey FROM exec_worker_keys WHERE worker_id = ?1 AND enrollment = ?2", params![worker.hex(), enrollment], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let pair = match kept {
        Some(pair) => Some(pair),
        None => cs::worker(c, worker)?.filter(|w| w.enrollment == enrollment).and_then(|w| w.key.map(|k| (k, w.pubkey))),
    };
    let Some((k, p)) = pair else { return Ok(None) };
    Ok(crate::crypto::PublicKey::from_wire(&k, p.as_deref()).ok().map(|pk| (k, pk)))
}

/// The commands an edge leads to: Bind after Prepared (A5), a second
/// Bind after a definite NotCreated (A8a), and the Activate once the
/// wrapper registered (A10).
fn follow_up(tx: &mut Tx<'_>, s: &mut Signer<'_>, run: &RunRow, applied: &Applied, step: Step, body: &EventBody) -> Result<()> {
    let a = &applied.attempt;
    let Some(w) = a.worker_id else { return Ok(()) };
    let at = crate::time::now_ms();
    let policy = run.policy();
    let bind = |spawn: u32| {
        Command::Bind(wire::Bind {
            attempt: a.attempt_ref(),
            binding: BindingId(cs::new_id()),
            generation: 1,
            spawn,
            correlation: CorrelationId(cs::new_id()),
            session_label: if policy.session_label.is_empty() { crate::start::SESSION.to_string() } else { policy.session_label.clone() },
            label: policy.label.clone().unwrap_or_else(|| run.docket.clone()),
            place: wire::Place::Tab,
        })
    };
    match step.edge {
        Edge::A5 => {
            cs::outbox_push(tx.conn(), &cs::worker_principal(w), Lane::Run, Some(a.attempt_ref()), Some(a.revision), bind(1), &at)?;
        }
        Edge::A8a => {
            let n = cs::binds_of(tx.conn(), a.attempt_ref())?.len() as u32;
            cs::outbox_push(tx.conn(), &cs::worker_principal(w), Lane::Run, Some(a.attempt_ref()), Some(a.revision), bind(n + 1), &at)?;
        }
        Edge::A7 if matches!(body, EventBody::Registered { .. }) => {
            activate(tx, s, run, a, w, &at)?;
        }
        // A `Bound` after its wrapper's `Registered`: the Activate, if the
        // registration couldn't issue it.
        Edge::A7 if matches!(body, EventBody::Bound { binding } if registered(tx.conn(), a.attempt_ref(), binding.binding)?) => {
            activate(tx, s, run, a, w, &at)?;
        }
        _ => {}
    }
    Ok(())
}

/// A10: the Activate for a registered wrapper, when nothing stands in its
/// way: the attempt Starting (A10's only phase: from Unknown, A23 is the
/// way back, R2-6), the run still wanted, the docket open, unheld and
/// writable here, no activation issued for the binding before. One
/// activation per binding, ever (`exec_activations.binding_id` is unique).
/// Whether it issued one.
pub(crate) fn activate(tx: &mut Tx<'_>, s: &mut Signer<'_>, run: &RunRow, a: &AttemptRow, w: WorkerId, at: &str) -> Result<bool> {
    if a.phase != AttemptPhase::Starting {
        return Ok(false);
    }
    let c = tx.conn();
    let Some(b) = cs::binding_of(c, a.attempt_ref())? else { return Ok(false) };
    if run.desired != Desired::Run || cs::activation_of(c, b.binding_id)?.is_some() || b.state != BindingState::Pending {
        return Ok(false);
    }
    // Held or closed: withheld (A10), and issued once that lifts
    // (`dispatch::drive`, R2-7).
    let open = tx.state(&run.docket)?.is_some_and(|st| st.is_open() && st.hold.is_none());
    // And writable here (`Core::writable`, A10's pen trigger).
    if !open || s.writable(tx, &run.docket).is_err() {
        return Ok(false);
    }
    let Some(mut launch) = run.policy().launch else {
        // Said once per attempt, not on every pass.
        static SAID: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<AttemptRef>>> = std::sync::OnceLock::new();
        if SAID.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner()).insert(a.attempt_ref()) {
            say!("runs: {} has no launch in its policy: its wrapper isn't activated", run.alias());
        }
        return Ok(false);
    };
    // A remote worker's agent reaches `wh` with a run token,
    // and its run and binding are named in its environment; the worker
    // adds its own socket and the token's file, and its values win. The embedded worker's agent is a
    // local pane's, as M1 has it.
    if cs::embedded_worker(c)? != Some(w) {
        launch.token = true;
        launch.env.insert("WH_RUN".into(), a.run_id.hex());
        launch.env.insert("WH_BINDING".into(), b.binding_id.hex());
    }
    // Minor-1 Activate fields: sent only when the peer negotiated
    // the corresponding feature so minor-0 / M1–M3 Activate payloads stay
    // byte-for-byte identical.
    let is_embedded = cs::embedded_worker(c)? == Some(w);
    let feats = if is_embedded { std::collections::BTreeSet::new() } else { cs::principal_features(c, &cs::worker_principal(w))? };
    let supports = |f: &str| is_embedded || feats.contains(f);

    let results = if supports("results.v1") { super::results::policy_results(&run.policy()) } else { Vec::new() };
    let writable_lineage = a.workspace_key.as_deref().and_then(super::lineages::lineage_from_key);
    let lineage_generation = if supports("lineages.v1")
        && let Some(lineage) = writable_lineage
    {
        super::lineages::get(c, lineage)?.map(|row| row.generation)
    } else {
        None
    };
    let docket = if !results.is_empty() || (writable_lineage.is_some() && supports("checkpoints.v1")) { Some(run.docket.clone()) } else { None };
    if run.policy().rest.get("deliver_after_ready").and_then(serde_json::Value::as_bool) == Some(true)
        && let Ok(spec) = run.spec()
        && let Some(pr) = spec.prompt.filter(|p| !p.text.is_empty())
    {
        launch.then_deliver = Some(crate::execution::input::Delivery {
            delivery: crate::execution::ids::DeliveryId(cs::new_id()),
            binding: b.binding_id,
            generation: b.generation,
            kind: crate::execution::input::DeliveryKind::InitialPrompt,
            text: pr.text,
            wait_ms: 0,
            dismiss_safe_dialogs: false,
            steer: false,
        });
    }
    let id = ActivationId(cs::new_id());
    c.execute(
        "INSERT INTO exec_activations (activation_id, binding_id, run_id, n, intent_revision, state, issued_at) VALUES (?1, ?2, ?3, ?4, ?5, 'issued', ?6)",
        params![id.hex(), b.binding_id.hex(), a.run_id.hex(), a.n, run.revision as i64, at],
    )?;
    let body = Command::Activate(wire::Activate {
        attempt: a.attempt_ref(),
        activation: id,
        binding: b.binding_id,
        generation: b.generation,
        intent_revision: run.revision,
        ttl_ms: wire::Tuning::default().activation_ttl_ms,
        launch,
        results,
        docket,
        lineage_generation,
    });
    // The control lane.
    cs::outbox_push(c, &cs::worker_principal(w), Lane::Control, Some(a.attempt_ref()), Some(a.revision), body, at)?;
    Ok(true)
}

/// Read the checkpoint digest named in the `Prepare` command sent for `me`, if any.
fn prepare_checkpoint(c: &rusqlite::Connection, me: AttemptRef) -> Result<Option<Digest>> {
    let body: Option<String> = c
        .query_row(
            "SELECT body FROM exec_outbox WHERE run_id = ?1 AND n = ?2 AND body LIKE '%\"type\":\"prepare\"%' ORDER BY cmd_seq DESC LIMIT 1",
            params![me.run.hex(), me.n],
            |r| r.get(0),
        )
        .optional()?;
    let Some(body) = body else { return Ok(None) };
    let Ok(wc) = serde_json::from_str::<wire::WireCommand>(&body) else { return Ok(None) };
    match wc.body {
        Command::Prepare(p) => Ok(p.checkpoint),
        _ => Ok(None),
    }
}

/// Whether the wrapper of `binding` registered: its `Registered` admitted.
pub(crate) fn registered(c: &rusqlite::Connection, a: AttemptRef, binding: BindingId) -> Result<bool> {
    let mut st = c.prepare("SELECT bytes FROM exec_events WHERE stream = ?1 AND disposition = 'admitted' AND bytes LIKE '%\"type\":\"registered\"%'")?;
    let rows = st.query_map([format!("attempt:{a}")], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows.iter().any(|b| matches!(serde_json::from_str::<EventBody>(b), Ok(EventBody::Registered { binding: x, .. }) if x == binding)))
}

/// A worker's Rex installation (`RuntimeCap::instance`), as its Register
/// gave it (`exec_runtimes`); empty before it registered.
fn runtime_of(c: &rusqlite::Connection, worker: WorkerId) -> Result<String> {
    Ok(c.query_row("SELECT instance FROM exec_runtimes WHERE worker_id = ?1 ORDER BY seen_at DESC LIMIT 1", [worker.hex()], |r| r.get(0)).optional()?.unwrap_or_default())
}

#[cfg(test)]
pub(crate) mod tests;
