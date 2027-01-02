//! The liveness safety net: it bounds every
//! stuck state the transition table leaves. An attempt that stays in Starting with no
//! committed change for `starting_stall`, or in Unknown for
//! `unknown_stall`, gets the reconciliation pass for that one attempt; whatever the
//! pass proves moves it by its own row. If a later sweep finds it still in
//! the same phase at the same revision, the pass couldn't settle it, and
//! A33 moves it to Quarantined (actor Control, reason `stalled`), where a
//! person sees it. Elapsed time alone never ends an attempt: it only moves
//! it where a person sees it.
//!
//! The sweep runs every 60 s beside the dispatcher (`run`, supervised in
//! `serve`). Its clock is this control plane's monotonic one, `Core.clock`'s
//! `mono_ms`, from the later of the attempt's last
//! committed change, as the sweep saw it, and this boot.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::admit::{self, Effects, End};
use super::store::{self as cs, AttemptRow, RunRow};
use crate::execution::codes::{Outcome, ReasonCode};
use crate::execution::ids::{AttemptRef, ControlId};
use crate::execution::state::AttemptPhase;
use crate::execution::transition::{self as tr, Actor, AttemptKind, Edge, Event, Evidence};
use crate::hub::{Core, Shared, Who};

/// A moment on the sweep's clock: `Clock::mono_ms`. An
/// `Instant` reads as one too, for a caller that still keeps time with it.
pub trait At: Copy {
    fn ms(self) -> u64;
}

impl At for u64 {
    fn ms(self) -> u64 {
        self
    }
}

impl At for Instant {
    fn ms(self) -> u64 {
        static ORIGIN: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        u64::try_from(self.saturating_duration_since(*ORIGIN.get_or_init(Instant::now)).as_millis()).unwrap_or(u64::MAX)
    }
}

/// The sweep's settings (`execution.starting_stall`, `execution.unknown_stall`, `execution.sandbox_start_after`).
#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub starting_stall: Duration,
    pub unknown_stall: Duration,
    /// How long a `Waking` sandbox attempt may stay in `Waking` before moving to `Unknown` (A22).
    pub wake_stall: Duration,
    /// How often it sweeps.
    pub every: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            starting_stall: Duration::from_millis(tr::STARTING_STALL_MS),
            unknown_stall: Duration::from_millis(tr::UNKNOWN_STALL_MS),
            wake_stall: Duration::from_secs(600),
            every: Duration::from_secs(60),
        }
    }
}

/// The reconciliation pass for one embedded attempt, in process on the
/// embedded worker: `worker::reconcile_one`. Called with no lock held.
pub type Pass = Arc<dyn Fn(ControlId, AttemptRef) -> Pin<Box<dyn Future<Output = Ran> + Send>> + Send + Sync>;

/// What a pass came to: it ran, finding what it found (or nothing it can
/// prove), or it didn't run at all (no worker to ask, M2's remote worker
/// unreached). Only a pass that ran lets the next sweep quarantine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ran {
    Found(Option<Evidence>),
    No,
}

/// The embedded worker's own pass, once `worker::boot` installed it. With
/// no worker installed, no pass runs.
pub fn embedded_pass() -> Pass {
    Arc::new(|control, attempt| {
        Box::pin(async move {
            match crate::worker::installed() {
                Some(w) => Ran::Found(w.reconcile_one(control, attempt).await),
                None => Ran::No,
            }
        })
    })
}

/// What the sweep keeps between its runs, in memory: a restart starts its
/// clocks again (from this boot).
pub struct Sweep {
    pub settings: Settings,
    /// This boot, on the clock's `mono_ms`.
    boot: u64,
    pass: Pass,
    seen: HashMap<AttemptRef, Seen>,
    /// The Inspect each remote attempt's pass sent, at the phase and
    /// revision it was sent for.
    inspects: HashMap<AttemptRef, Inspected>,
}

/// A remote attempt's pass, sent: its `Inspect`, by its place in its
/// worker's outbox.
#[derive(Clone, Debug)]
struct Inspected {
    phase: AttemptPhase,
    revision: u64,
    principal: String,
    cmd_seq: u64,
}

/// An attempt in Starting or Unknown as the sweep last saw it.
#[derive(Clone, Copy, Debug)]
struct Seen {
    phase: AttemptPhase,
    revision: u64,
    /// Since when it's been in this phase at this revision, on the clock's `mono_ms`.
    since: u64,
    /// The pass ran for it at this phase and revision.
    passed: bool,
}

/// What a sweep does for one stalled attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    /// Run the reconciliation pass for it.
    Pass,
    /// The pass ran, and it's still where it was: A33.
    Quarantine,
}

/// A stalled attempt and what's done for it, at the phase and revision the
/// sweep found it in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Due {
    pub attempt: AttemptRef,
    pub kind: AttemptKind,
    pub phase: AttemptPhase,
    pub revision: u64,
    pub act: Act,
}

/// What one sweep did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Swept {
    /// Passes run, with what each found.
    pub passed: Vec<(AttemptRef, Option<Evidence>)>,
    /// Edges the passes' findings took (A22, A23, A24).
    pub moved: Vec<(AttemptRef, Edge)>,
    /// Attempts A33 quarantined.
    pub quarantined: Vec<AttemptRef>,
    /// Basic or attached attempts in Stopping whose close went again.
    pub closed: Vec<AttemptRef>,
}

impl Sweep {
    pub fn new(settings: Settings, pass: Pass, boot: impl At) -> Self {
        Sweep { settings, boot: boot.ms(), pass, seen: HashMap::new(), inspects: HashMap::new() }
    }

    /// Note each attempt in Starting or Unknown, and say which are stalled
    /// at `now`: one whose pass hasn't run at this revision gets it; one
    /// whose pass ran, still where it was, is quarantined.
    pub fn due(&mut self, core: &Core, now: impl At) -> Result<Vec<Due>> {
        let now = now.ms();
        let found = waiting(core)?;
        self.seen.retain(|a, _| found.iter().any(|(_, x)| x.attempt_ref() == *a));
        self.inspects.retain(|a, _| found.iter().any(|(_, x)| x.attempt_ref() == *a));
        let mut out = Vec::new();
        for (_, a) in found {
            let me = a.attempt_ref();
            // From this boot at the earliest: what moved before it, the
            // sweep only knows as of now.
            let since = now.max(self.boot);
            let s = self.seen.entry(me).or_insert(Seen { phase: a.phase, revision: a.revision, since, passed: false });
            if s.phase != a.phase || s.revision != a.revision {
                *s = Seen { phase: a.phase, revision: a.revision, since, passed: false };
            }
            // Stopping is bounded as Starting is; Waking is bounded by `sandbox_start_after`.
            let stall = match a.phase {
                AttemptPhase::Starting | AttemptPhase::Stopping => self.settings.starting_stall,
                AttemptPhase::Waking => self.settings.wake_stall,
                _ => self.settings.unknown_stall,
            };
            if now.saturating_sub(s.since) < u64::try_from(stall.as_millis()).unwrap_or(u64::MAX) {
                continue;
            }
            let act = if s.passed { Act::Quarantine } else { Act::Pass };
            out.push(Due { attempt: me, kind: a.kind, phase: a.phase, revision: a.revision, act });
        }
        Ok(out)
    }

    /// The pass ran for `d`.
    fn passed(&mut self, d: &Due) {
        if let Some(s) = self.seen.get_mut(&d.attempt)
            && s.phase == d.phase
            && s.revision == d.revision
        {
            s.passed = true;
        }
    }
}

/// The current attempts in Starting, Unknown, Stopping or Waking, with
/// their runs.
fn waiting(core: &Core) -> Result<Vec<(RunRow, AttemptRow)>> {
    let c = core.store.conn();
    let mut st = c.prepare(
        "SELECT a.run_id, a.n FROM exec_attempts a JOIN exec_runs r ON r.run_id = a.run_id AND r.current_n = a.n
         WHERE a.phase IN ('starting', 'unknown', 'stopping', 'waking') ORDER BY a.run_id, a.n",
    )?;
    let keys = st.query_map(params![], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::new();
    for (run, n) in keys {
        let run = crate::execution::ids::RunId(crate::execution::ids::Id128::parse(&run).map_err(|e| anyhow::anyhow!("{run:?}: {e}"))?);
        let (Some(r), Some(a)) = (cs::run(c, run)?, cs::attempt(c, AttemptRef { run, n })?) else { continue };
        out.push((r, a));
    }
    Ok(out)
}

/// One sweep: the stalled attempts' passes, off the hub's lock, then
/// what they proved, then A33 for those a pass already ran for that are
/// still where they were.
pub async fn sweep(shared: &Shared, st: &mut Sweep, now: impl At) -> Swept {
    let now = now.ms();
    let mut out = Swept::default();
    // A cancel is a standing order. A basic or attached attempt of a
    // canceled run, in any live phase, whose binding has a block gets its
    // close again, on every sweep (the first at boot), until the tracker
    // ends it: a close that failed, or a restart between the cancel's (or
    // A31s's, A31a's) commit and its close, never leaves its agent running.
    // An embedded one is the worker's to close again (its recovery).
    let closes = stuck_closes(&shared.lock()).unwrap_or_else(|e| {
        say!("runs: the stopping attempts couldn't be read: {e:#}");
        Vec::new()
    });
    for (a, session, block) in closes {
        // Each close is made off the lock, one after another: what was read
        // is checked again under it, just before (R5-3). A pane whose
        // binding moved since (it joined elsewhere, its attempt ended) is
        // no longer this attempt's to close.
        if !still_stuck(&shared.lock(), a, &block) {
            continue;
        }
        if let Err(e) = crate::runtime::for_id(&block).close(&session, &block).await {
            say!("runs: {a}'s pane {block} didn't close again: {e:#}");
        }
        out.closed.push(a);
    }
    // And the pane of a canceled run marked lost (A28) before it was seen,
    // turning up by its own name: closed again each pass until it's gone.
    let lost = crate::agents::lost_canceled_panes(&shared.lock());
    for (session, block) in lost {
        if !crate::agents::lost_canceled_panes(&shared.lock()).iter().any(|(_, b)| *b == block) {
            continue;
        }
        if let Err(e) = crate::runtime::for_id(&block).close(&session, &block).await {
            say!("runs: {block}, the pane of a run canceled and then marked lost, didn't close again: {e:#}");
        }
    }
    let (due, control) = {
        let core = shared.lock();
        let due = st.due(&core, now).unwrap_or_else(|e| {
            say!("runs: the liveness sweep couldn't read the attempts: {e:#}");
            Vec::new()
        });
        (due, cs::control_id(core.store.conn()).ok())
    };
    for d in due.iter().filter(|d| d.act == Act::Quarantine) {
        // A remote attempt whose worker is unreachable now isn't quarantined:
        // its phase waits for its worker.
        if d.kind == AttemptKind::Remote && unreachable(&shared.lock(), d.attempt) {
            continue;
        }
        let done = quarantine(&mut shared.lock(), d);
        match done {
            Ok(true) => out.quarantined.push(d.attempt),
            Ok(false) => {}
            Err(e) => say!("runs: {} stalled, and couldn't be quarantined: {e:#}", d.attempt),
        }
    }
    for d in due.iter().filter(|d| d.act == Act::Pass) {
        if d.phase == AttemptPhase::Waking {
            // A sandbox wake that stalls past `execution.sandbox_start_after`
            // transitions to `Unknown` via A22 (`Reconcile(Doubt)`).
            st.passed(d);
            out.passed.push((d.attempt, Some(Evidence::Doubt)));
            let res = prove(&mut shared.lock(), d, Evidence::Doubt);
            match res {
                Ok(Some(edge)) => out.moved.push((d.attempt, edge)),
                Ok(None) => {}
                Err(e) => say!("runs: {}: stalled wake didn't commit to Unknown: {e:#}", d.attempt),
            }
            continue;
        }
        let ran = match d.kind {
            AttemptKind::Embedded => match control {
                Some(c) => (st.pass)(c, d.attempt).await,
                None => Ran::No,
            },
            // A basic or attached attempt in Stopping: its pass is the close
            // this sweep issued again.
            AttemptKind::Basic | AttemptKind::Attached if d.phase == AttemptPhase::Stopping => Ran::Found(None),
            // A basic attempt has no journal: its way back is its pane found
            // by its label (A31a), which the pass looks for once more.
            AttemptKind::Basic => {
                basic_pass(&mut shared.lock(), d);
                Ran::Found(None)
            }
            // A remote attempt's pass is an `Inspect` to its worker:
            // it has run once the worker acknowledged it, never before, and
            // none is sent while the worker is unreachable (one unreached
            // keeps its phase).
            AttemptKind::Remote => remote_pass(&mut shared.lock(), st, d),
            // An attached one is born Running and has no pass.
            AttemptKind::Attached => Ran::No,
        };
        // No pass ran: nothing settles or quarantines it. The next sweep
        // tries again.
        let Ran::Found(found) = ran else { continue };
        st.passed(d);
        out.passed.push((d.attempt, found));
        if let Some(ev) = found {
            let moved = prove(&mut shared.lock(), d, ev);
            match moved {
                Ok(Some(edge)) => out.moved.push((d.attempt, edge)),
                Ok(None) => {}
                Err(e) => say!("runs: {}: what its reconciliation found didn't commit: {e:#}", d.attempt),
            }
        }
    }
    out
}

/// A remote attempt's pass is `Inspect {attempt}`
/// to its worker, one pending at a time per attempt. It counts as run once
/// the worker's `ack_commands` passes that command: what the worker finds
/// comes back as its own events, which move the attempt by their rows,
/// so the pass itself proves nothing here. While the worker is
/// unreachable nothing is sent, and nothing counts. A sent Inspect that was
/// voided, or left with an old enrollment, is sent again.
fn remote_pass(core: &mut Core, st: &mut Sweep, d: &Due) -> Ran {
    match remote_pass_in(core, st, d) {
        Ok(r) => r,
        Err(e) => {
            say!("runs: {}'s Inspect couldn't be sent: {e:#}", d.attempt);
            Ran::No
        }
    }
}

fn remote_pass_in(core: &mut Core, st: &mut Sweep, d: &Due) -> Result<Ran> {
    if unreachable(core, d.attempt) {
        return Ok(Ran::No);
    }
    let Some(w) = cs::attempt(core.store.conn(), d.attempt)?.and_then(|a| a.worker_id) else { return Ok(Ran::No) };
    if let Some(i) = st.inspects.get(&d.attempt)
        && i.phase == d.phase
        && i.revision == d.revision
    {
        let state: Option<String> =
            core.store.conn().query_row("SELECT state FROM exec_outbox WHERE principal = ?1 AND cmd_seq = ?2", params![i.principal, i.cmd_seq as i64], |r| r.get(0)).optional()?;
        match state.as_deref() {
            Some("acked") => return Ok(Ran::Found(None)),
            Some("pending") => return Ok(Ran::No),
            _ => {}
        }
    }
    let at = core.clock.wall();
    let (cmd_seq, _) = core.store.write(|tx| super::worker_api::inspect_seq(tx.conn(), w, d.attempt, d.revision, &at))?;
    st.inspects.insert(d.attempt, Inspected { phase: d.phase, revision: d.revision, principal: cs::worker_principal(w), cmd_seq });
    core.runs.outbox.notify_waiters();
    Ok(Ran::No)
}

/// Whether a remote attempt's worker is unreachable now (by
/// `stale_after`, `obs_quality`).
fn unreachable(core: &Core, a: AttemptRef) -> bool {
    core.store
        .conn()
        .query_row("SELECT obs_quality FROM exec_attempts WHERE run_id = ?1 AND n = ?2", params![a.run.hex(), a.n], |r| r.get::<_, String>(0))
        .is_ok_and(|q| q == "unreachable")
}

/// The basic and attached attempts, in any live phase, of a run whose
/// `desired` is `cancel`, whose binding has a block: (attempt, session, block), to close again. Running included
/// (A31a after the cancel). An Ended one isn't: the tracker ended it.
fn stuck_closes(core: &Core) -> Result<Vec<(AttemptRef, String, String)>> {
    let c = core.store.conn();
    let mut st = c.prepare(
        "SELECT a.run_id, a.n FROM exec_attempts a JOIN exec_runs r ON r.run_id = a.run_id AND r.current_n = a.n
         WHERE r.desired = 'cancel' AND a.phase <> 'ended' AND a.kind IN ('basic', 'attached') ORDER BY a.run_id, a.n",
    )?;
    let keys = st.query_map(params![], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::new();
    for (run, n) in keys {
        let a = AttemptRef { run: crate::execution::ids::RunId(crate::execution::ids::Id128::parse(&run).map_err(|e| anyhow::anyhow!("{run:?}: {e}"))?), n };
        if let Some((session, block)) = super::dispatch::pane_of(c, a)? {
            out.push((a, session, block));
        }
    }
    Ok(out)
}

/// R5-3: whether `a` is still one [`stuck_closes`] gives, with its pane
/// still `block`: its run at `desired = cancel`, it the run's current
/// attempt, live, and the block's binding its own.
fn still_stuck(core: &Core, a: AttemptRef, block: &str) -> bool {
    let c = core.store.conn();
    let check = || -> Result<bool> {
        let (Some(r), Some(at)) = (cs::run(c, a.run)?, cs::attempt(c, a)?) else { return Ok(false) };
        let live = r.desired == crate::execution::state::Desired::Cancel && r.current_n == Some(a.n) && at.phase != AttemptPhase::Ended;
        let its = cs::binding_by_block(c, block)?.is_some_and(|b| b.attempt_ref() == a);
        Ok(live && matches!(at.kind, AttemptKind::Basic | AttemptKind::Attached) && its)
    };
    check().unwrap_or_else(|e| {
        say!("runs: {a}'s pane {block} couldn't be checked again before its close: {e:#}");
        false
    })
}

/// A basic attempt's pass: its pane looked for by its label once more, as
/// the follower does when the pane changes (A31a).
fn basic_pass(core: &mut Core, d: &Due) {
    let docket = cs::run(core.store.conn(), d.attempt.run).ok().flatten().map(|r| r.docket);
    if let Some(docket) = docket {
        crate::agents::take_unknown_on(core, &docket);
    }
}

/// What a pass proved, by the Observer's row for it: A22 for doubt
/// from Starting, A23 for a live binding from Unknown, A24 for one proved
/// unstarted from Unknown. Any other is no row: it changes nothing (an
/// Unknown attempt found in doubt again stays as it is), and the worker's
/// own events move it by theirs. Only while it's where the sweep found it.
fn prove(core: &mut Core, d: &Due, ev: Evidence) -> Result<Option<Edge>> {
    let (moved, _) = core.commit(&[Who::Hub], |tx, s| {
        let c = tx.conn();
        let (Some(run), Some(a)) = (cs::run(c, d.attempt.run)?, cs::attempt(c, d.attempt)?) else { return Ok(None) };
        if a.phase != d.phase || a.revision != d.revision {
            return Ok(None);
        }
        let step = match tr::step(&a.attempt(), &Event::Reconcile(ev), Actor::Observer) {
            Ok(step) => step,
            Err(e) => {
                say!("runs: {}.{}: its reconciliation found {ev:?}, which moves nothing: {e}", run.alias(), a.n);
                return Ok(None);
            }
        };
        let fx = match step.edge {
            Edge::A22 => {
                let reason = if d.phase == AttemptPhase::Waking { ReasonCode::SandboxStartTimeout } else { ReasonCode::Unreconciled };
                Effects { reason: Some(reason), ..Default::default() }
            }
            Edge::A24 => Effects { end: Some(End::new(Outcome::NotStarted, ReasonCode::Stalled)), ..Default::default() },
            Edge::A23 => Effects::default(),
            // A25 is a remote attempt's alone: an embedded one's end
            // is the tracker's.
            _ => return Ok(None),
        };
        admit::apply(tx, s, &run, &a, step, fx)?;
        Ok(Some(step.edge))
    })?;
    Ok(moved)
}

/// A33: the pass ran, and the attempt is still in the same phase at
/// the same revision: Quarantined, reason `stalled`. It keeps its slot and
/// workspace, doesn't block the pen, and the owner sees it
/// (`evidence::attention`). False when it moved meanwhile.
pub fn quarantine(core: &mut Core, d: &Due) -> Result<bool> {
    let (done, _) = core.commit(&[Who::Hub], |tx, s| {
        let c = tx.conn();
        let (Some(run), Some(a)) = (cs::run(c, d.attempt.run)?, cs::attempt(c, d.attempt)?) else { return Ok(false) };
        if a.phase != d.phase || a.revision != d.revision {
            return Ok(false);
        }
        let step = tr::step(&a.attempt(), &Event::Stalled, Actor::Control).map_err(|e| anyhow::anyhow!("{e}"))?;
        admit::apply(tx, s, &run, &a, step, Effects { reason: Some(ReasonCode::Stalled), ..Default::default() })?;
        say!("runs: {}.{} stalled {} and its reconciliation couldn't settle it: quarantined", run.alias(), a.n, cs::word(&d.phase));
        Ok(true)
    })?;
    if done {
        core.live_changed();
    }
    Ok(done)
}

/// The sweep, every `every`, for as long as the hub runs: supervised in
/// `serve` beside the dispatcher.
pub async fn run(shared: Shared) {
    // `execution.starting_stall` and `execution.unknown_stall`.
    let clock = shared.lock().clock.clone();
    let mut st = Sweep::new(crate::settings::registry::liveness_settings(), embedded_pass(), clock.mono_ms());
    let mut t = tokio::time::interval(st.settings.every);
    loop {
        t.tick().await;
        let swept = sweep(&shared, &mut st, clock.mono_ms()).await;
        if !swept.quarantined.is_empty() {
            say!("runs: {} stalled attempt(s) quarantined", swept.quarantined.len());
        }
    }
}

#[cfg(test)]
mod tests;
