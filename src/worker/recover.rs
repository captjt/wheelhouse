//! Recovery (docs/fleet-v2.md §8.6) and the sweep that bounds every state
//! a launch can wait in: at boot, whenever Rex's `instance_id` changes (a
//! restart or a restore, B4, B5), once a second for deadlines and the
//! wrappers' liveness, and for one attempt in the stall pass (V8).
//!
//! [`judge`] is §8.6's table as a pure function, row by row. The worker
//! then acts: it fences a launch before it looks (V6), closes a pane only
//! with proof, and never closes one whose activation was consumed by
//! `WrapperGone` (N5).

use std::time::Instant;

use super::Worker;
use super::journal::Launch;
use super::observe::{PaneView, Seen};
use crate::execution::codes::ReasonCode;
use crate::execution::ids::{AttemptRef, BootId, ControlId};
use crate::execution::journal::{CreateOutcome, ExecReport};
use crate::execution::transition::{Evidence, MAX_SPAWN};
use crate::execution::wire::{EventBody, Lane, Stream};
use crate::mirror::Coverage;

/// How long the boot's reconciliation waits for complete coverage (§8.6 step 2).
pub const BOOT_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Why a pass runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pass {
    /// The worker booted: §8.6 in full.
    Boot,
    /// Rex's `instance_id` changed: §8.6 in full.
    RexRestart,
    /// The once-a-second sweep: deadlines, and liveness with a grace.
    Tick,
    /// `reconcile_one` or an Inspect: §8.6 for what's asked, at once.
    One,
}

impl Pass {
    /// §8.6's full table: every row judged at once, with no grace.
    fn full(self) -> bool {
        !matches!(self, Pass::Tick)
    }
}

/// What the worker knows of one launch's Rex when it judges it.
#[derive(Clone, Debug)]
pub struct Facts {
    /// The launch's own pane, by its block; `Unknown` when it has none yet.
    pub pane: Seen,
    /// A pane anywhere carrying this launch's wrapper record (B5).
    pub record: Option<PaneView>,
    /// The local Rex read in full (M0's coverage).
    pub complete: bool,
    /// The wrapper's process name (N5).
    pub wrapper: String,
    pub boot: BootId,
    pub now_mono: u64,
    /// V4: created, and past `register_deadline` without registering.
    pub register_late: bool,
    /// The wrapper has looked gone or foreign for the grace (a tick's
    /// judgment); a full pass judges at once.
    pub settled: bool,
}

/// What a launch comes to.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    /// Nothing to do now.
    Keep(Option<Evidence>),
    /// Intent and no create reply, and a pane carries its wrapper record:
    /// created; wait for its wrapper.
    Created(PaneView),
    /// Intent and no create reply, and no record under complete coverage.
    NotCreated,
    /// Intent and no create reply, under partial coverage: unknown (B5).
    Uncertain,
    /// Fence the launch (V6), close its pane with proof when it's there,
    /// then `WrapperGone` (A12).
    WrapperGone { reason: ReasonCode, close: bool },
    /// The activation was consumed and the wrapper is gone before its
    /// admission: close with proof, `NotAdmitted` (A12, N1).
    NotAdmitted { close: bool },
    /// Consumed and `admitting`, the wrapper alive: run the idempotent
    /// admission again (N1, V3).
    Readmit,
    /// Its exec was refused: close the pane with proof, then end it.
    CloseRefused,
}

/// §8.6's table, row by row, for one launch that isn't void.
pub fn judge(l: &Launch, f: &Facts, pass: Pass) -> Step {
    let here = match &f.pane {
        Seen::Here(p) => Some(p),
        _ => None,
    };
    let gone = matches!(f.pane, Seen::Gone);
    let reg = l.registered.as_ref();
    let alive = |p: &PaneView| reg.is_some_and(|r| p.runs(&f.wrapper, r.pid));
    // "activation received, not consumed, past its deadline | anything".
    if let Some(a) = &l.activation
        && a.consumed_at.is_none()
        && (a.boot != f.boot || f.now_mono > a.deadline_mono_ms)
    {
        return Step::WrapperGone { reason: ReasonCode::ActivationExpired, close: !gone };
    }
    // "anything | partial coverage | Unknown (A22)", but for what the
    // journal alone settles.
    if !f.complete {
        if matches!(l.create, CreateOutcome::Pending) && reg.is_none() && f.record.is_none() && pass.full() {
            return Step::Uncertain;
        }
        return Step::Keep(Some(Evidence::Doubt));
    }
    let consumed = l.consumed();
    let exec = l.activation.as_ref().and_then(|a| a.exec.clone());
    match (&l.create, reg, consumed) {
        // intent, no create reply
        (CreateOutcome::Pending | CreateOutcome::Unknown { .. }, None, false) => match &f.record {
            Some(p) => Step::Created(p.clone()),
            None if pass.full() => Step::NotCreated,
            None => Step::Keep(None),
        },
        (CreateOutcome::NotCreated { .. }, None, false) => Step::Keep(Some(Evidence::Unstarted)),
        // created, not registered
        (_, None, false) => match here {
            _ if f.register_late => Step::WrapperGone { reason: ReasonCode::WrapperTimeout, close: !gone },
            Some(p) if p.process.as_deref() == Some(f.wrapper.as_str()) && p.wrapper_record(&l.correlation.hex()).is_some() => Step::Keep(Some(Evidence::Live)),
            // A shell, or something else: on a full pass, V4 at once; a tick
            // waits for the deadline, as the pane may not be the wrapper's yet.
            Some(_) if pass.full() => Step::WrapperGone { reason: ReasonCode::WrapperTimeout, close: true },
            Some(_) => Step::Keep(None),
            // A tick leaves an unregistered pane to its deadline: the mirror
            // can show a new pane a read late.
            None if gone && pass.full() => Step::WrapperGone { reason: ReasonCode::WrapperGone, close: false },
            None => Step::Keep(Some(Evidence::Doubt)),
        },
        // registered, not activated
        (_, Some(_), false) => match here {
            Some(p) if alive(p) => Step::Keep(Some(Evidence::Live)),
            Some(_) if pass.full() || f.settled => Step::WrapperGone { reason: ReasonCode::WrapperGone, close: true },
            None if gone && (pass.full() || f.settled) => Step::WrapperGone { reason: ReasonCode::WrapperGone, close: false },
            _ => Step::Keep(None),
        },
        // activation consumed
        (_, _, true) => {
            let alive = here.is_some_and(|p| reg.is_some_and(|r| p.pid == Some(r.pid)));
            match exec {
                Some(ExecReport::Started) => Step::Keep(Some(if here.is_some() { Evidence::Live } else { Evidence::Doubt })),
                Some(ExecReport::Refused { .. }) => Step::CloseRefused,
                Some(ExecReport::Admitting) if alive && pass.full() => Step::Readmit,
                _ if alive => Step::Keep(Some(Evidence::Live)),
                // Failed after its admission: the tracker's (N10).
                Some(ExecReport::Failed { .. }) => Step::Keep(None),
                _ if here.is_some() && (pass.full() || f.settled) => Step::NotAdmitted { close: true },
                _ if gone && (pass.full() || f.settled) => Step::NotAdmitted { close: false },
                _ => Step::Keep(None),
            }
        }
    }
}

impl Worker {
    /// The loop `run_embedded` runs: §8.6 at boot, then a sweep each tick,
    /// and §8.6 again whenever Rex's `instance_id` changes, read each time
    /// the hub's follower reconnects (N5).
    pub async fn run(&self) {
        let mut was_connected = false;
        let mut first = true;
        let booted = Instant::now();
        loop {
            let connected = self.observe.connected();
            if connected && !was_connected {
                match self.rex.refresh().await {
                    Ok(Some(before)) if !first && !before.boot.is_empty() => {
                        say!("worker: Rex restarted ({} → {}): reconciling its launches", before.boot, self.rex.ids().boot);
                        self.sweep(Pass::RexRestart).await;
                    }
                    Ok(_) => {}
                    Err(e) => say!("worker: {e:#}"),
                }
            }
            // §8.6 step 2: settled at once under complete coverage; under
            // partial coverage, after 30 s at most, and what it can't show stays Unknown.
            if first && (self.observe.coverage() == Coverage::Complete || booted.elapsed() >= self.settings.boot_wait) {
                self.sweep(Pass::Boot).await;
                first = false;
            }
            was_connected = connected;
            if !first {
                self.sweep(Pass::Tick).await;
                self.retry_unproven().await;
            }
            tokio::time::sleep(self.settings.tick).await;
        }
    }

    fn facts(&self, l: &Launch, panes: &[PaneView], complete: bool) -> Facts {
        let pane = match l.block() {
            Some(b) => self.observe.pane(b),
            None => Seen::Unknown,
        };
        let record = panes.iter().find(|p| p.wrapper_record(&l.correlation.hex()).is_some()).cloned();
        let key = (l.binding, l.spawn);
        let now = Instant::now();
        let register_late = l.registered.is_none()
            && matches!(l.create, CreateOutcome::Created { .. })
            && self.mem(|m| *m.created_at.entry(key).or_insert(now)).elapsed() > self.settings.register_deadline;
        let bad = match &pane {
            Seen::Here(p) => l.registered.as_ref().is_some_and(|r| !p.runs(&self.settings.wrapper_name(), r.pid)) && !l.consumed(),
            Seen::Gone => true,
            Seen::Unknown => false,
        };
        let settled = self.mem(|m| {
            if bad {
                m.absent_since.entry(key).or_insert(now).elapsed() >= self.settings.gone_grace
            } else {
                m.absent_since.remove(&key);
                false
            }
        });
        Facts { pane, record, complete, wrapper: self.settings.wrapper_name(), boot: self.boot, now_mono: self.mono_ms(), register_late, settled }
    }

    /// One pass over the launches that haven't ended. Returns what it found
    /// for each attempt it judged.
    pub async fn sweep(&self, pass: Pass) -> Vec<(ControlId, AttemptRef, Option<Evidence>)> {
        let launches = match self.read(super::open_launches) {
            Ok(l) => l,
            Err(e) => {
                say!("worker: reading the journal: {e:#}");
                return vec![];
            }
        };
        if launches.is_empty() {
            return vec![];
        }
        let (panes, complete) = (self.observe.panes(), self.observe.coverage() == Coverage::Complete);
        let mut out = Vec::new();
        for l in launches {
            let ev = self.settle_launch(&l, &panes, complete, pass).await;
            out.push((l.control, l.attempt, ev));
        }
        out
    }

    /// V8's stall pass for one attempt, on the embedded worker: §8.6 for
    /// it at once. What it proves moves the attempt by its own row (the
    /// events it sends); the evidence is for the caller, which quarantines
    /// the attempt (A33) if it's still where it was.
    pub async fn reconcile_one(&self, control: ControlId, attempt: AttemptRef) -> Option<Evidence> {
        let launches = self.read(|t| t.launches_of(control, attempt)).ok()?;
        let l = launches.into_iter().filter(|l| l.void.is_none()).max_by_key(|l| l.spawn)?;
        let (panes, complete) = (self.observe.panes(), self.observe.coverage() == Coverage::Complete);
        self.settle_launch(&l, &panes, complete, Pass::One).await
    }

    async fn settle_launch(&self, l: &Launch, panes: &[PaneView], complete: bool, pass: Pass) -> Option<Evidence> {
        let f = self.facts(l, panes, complete);
        let step = judge(l, &f, pass);
        let r = self.act(l, &f, step).await;
        match r {
            Ok(ev) => ev,
            Err(e) => {
                say!("worker: settling {}: {e:#}", l.attempt);
                None
            }
        }
    }

    async fn act(&self, l: &Launch, f: &Facts, step: Step) -> anyhow::Result<Option<Evidence>> {
        let stream = Stream::Attempt { attempt: l.attempt };
        match step {
            Step::Keep(ev) => Ok(ev),
            Step::Created(p) => {
                let created = CreateOutcome::Created { session: p.session.clone(), window: p.window.clone(), block: p.block.clone() };
                let binding = crate::execution::binding::Binding {
                    binding: l.binding,
                    attempt: l.attempt,
                    generation: l.generation,
                    worker: self.worker,
                    runtime: crate::execution::worker::RuntimeKind::Rex,
                    instance: self.capability_instance(),
                    session: p.session.clone(),
                    window: p.window.clone(),
                    block: p.block.clone(),
                    label: p.label.clone(),
                    agent_session: None,
                    correlation: Some(l.correlation),
                    state: crate::execution::binding::BindingState::Pending,
                };
                self.tx(|t| {
                    t.set_create(l.binding, l.spawn, &created)?;
                    t.event(l.control, &stream, Lane::Run, &EventBody::Bound { binding })
                })?;
                self.partition.insert(&p.block);
                self.mem(|m| m.created_at.insert((l.binding, l.spawn), Instant::now()));
                self.events.notify_waiters();
                Ok(Some(Evidence::Live))
            }
            Step::NotCreated => {
                let why = "no pane carries its wrapper's record, under complete coverage".to_string();
                self.tx(|t| {
                    t.set_create(l.binding, l.spawn, &CreateOutcome::NotCreated { why: why.clone() })?;
                    if l.spawn >= MAX_SPAWN
                        && let Some(r) = t.reservation_of(l.control, l.attempt)?
                    {
                        t.set_reservation(r.offer, crate::execution::journal::ReservationState::Released)?;
                    }
                    t.event(l.control, &stream, Lane::Run, &EventBody::NotCreated { binding: l.binding, why })
                })?;
                self.events.notify_waiters();
                Ok(Some(Evidence::Unstarted))
            }
            Step::Uncertain => {
                let why = "the worker restarted before Rex answered, and Rex isn't read in full".to_string();
                self.tx(|t| {
                    t.set_create(l.binding, l.spawn, &CreateOutcome::Unknown { why: why.clone() })?;
                    t.event(l.control, &stream, Lane::Run, &EventBody::CreateUncertain { binding: l.binding, why })
                })?;
                self.events.notify_waiters();
                Ok(Some(Evidence::Doubt))
            }
            Step::WrapperGone { reason, close } => {
                // V6: the fence first; a consumed activation is never closed here.
                if !self.tx(|t| t.void_launch(l.binding, l.spawn, reason))? {
                    return Ok(None);
                }
                if close {
                    let block = l.block().unwrap_or_default();
                    match &f.pane {
                        Seen::Here(p) if p.process.as_deref() == Some(f.wrapper.as_str()) => say!("worker: {block} still runs its wrapper as it's fenced ({reason:?})"),
                        _ => {}
                    }
                    if !block.is_empty() && !self.close_with_proof(l.session(), block).await {
                        // Fenced, not proven closed: the next pass sends it.
                        self.mem(|m| m.unproven.insert((l.binding, l.spawn), reason));
                        return Ok(None);
                    }
                }
                self.gone(l, reason)?;
                Ok(Some(Evidence::Unstarted))
            }
            Step::NotAdmitted { close } => {
                if close && !self.close_with_proof(l.session(), l.block().unwrap_or_default()).await {
                    return Ok(None);
                }
                let Some(a) = &l.activation else { return Ok(None) };
                self.end_launch(l, EventBody::NotAdmitted { activation: a.activation, binding: l.binding, reason: ReasonCode::WrapperGone })?;
                Ok(Some(Evidence::Unstarted))
            }
            Step::Readmit => {
                let (Some(admit), Some(a)) = (self.admit().cloned(), &l.activation) else { return Ok(Some(Evidence::Doubt)) };
                let start = super::ExecStart {
                    control: l.control,
                    attempt: l.attempt,
                    binding: l.binding,
                    generation: l.generation,
                    activation: a.activation,
                    session: l.session().unwrap_or_default().to_string(),
                    block: l.block().unwrap_or_default().to_string(),
                };
                if admit.started(&start) == super::Admission::Admitted {
                    self.tx(|t| t.set_exec(l.binding, &ExecReport::Started))?;
                    return Ok(Some(Evidence::Live));
                }
                Ok(Some(Evidence::Doubt))
            }
            Step::CloseRefused => {
                let Some(block) = l.block() else { return Ok(None) };
                if self.close_with_proof(l.session(), block).await
                    && let Some(a) = &l.activation
                {
                    self.end_launch(l, EventBody::NotAdmitted { activation: a.activation, binding: l.binding, reason: ReasonCode::NotAdmitted })?;
                }
                Ok(None)
            }
        }
    }

    /// `WrapperGone` for a launch already fenced: its reservation released,
    /// in one journal transaction.
    fn gone(&self, l: &Launch, reason: ReasonCode) -> anyhow::Result<()> {
        self.tx(|t| {
            if let Some(r) = t.reservation_of(l.control, l.attempt)? {
                t.set_reservation(r.offer, crate::execution::journal::ReservationState::Released)?;
            }
            t.event(l.control, &Stream::Attempt { attempt: l.attempt }, Lane::Control, &EventBody::WrapperGone { binding: l.binding, reason })
        })?;
        if let Some(b) = l.block() {
            self.partition.remove(b);
        }
        self.mem(|m| m.unproven.remove(&(l.binding, l.spawn)));
        self.events.notify_waiters();
        Ok(())
    }

    /// Fenced launches whose pane wasn't proven closed yet: try again, and
    /// send `WrapperGone` once it is.
    pub async fn retry_unproven(&self) {
        let pending: Vec<_> = self.mem(|m| m.unproven.iter().map(|(k, r)| (*k, *r)).collect());
        for ((binding, spawn), reason) in pending {
            let Ok(Some(l)) = self.read(|t| t.launch(binding, spawn)) else { continue };
            if let Some(block) = l.block()
                && self.close_with_proof(l.session(), block).await
                && let Err(e) = self.gone(&l, reason)
            {
                say!("worker: {e:#}");
            }
        }
    }
}
