//! Recovery and the sweep that bounds every state
//! a launch can wait in: at boot, whenever Rex's `instance_id` changes (a
//! restart or a restore), once a second for deadlines and the
//! wrappers' liveness, and for one attempt in the stall pass.
//!
//! [`judge`] is the recovery table as a pure function, row by row. The worker
//! then acts: it fences a launch before it looks, closes a pane only
//! with proof, and never closes one whose activation was consumed by
//! `WrapperGone`.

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

/// How often the loop looks at the follower's link.
const SAMPLE: std::time::Duration = std::time::Duration::from_millis(250);

/// How long the boot's reconciliation waits for complete coverage.
pub const BOOT_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Why a pass runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pass {
    /// The worker booted: the whole table.
    Boot,
    /// Rex's `instance_id` changed: the whole table.
    RexRestart,
    /// The once-a-second sweep: deadlines, and liveness with a grace.
    Tick,
    /// `reconcile_one` or an Inspect: the table for what's asked, at once.
    One,
}

impl Pass {
    /// The full table: every row judged at once, with no grace.
    fn full(self) -> bool {
        !matches!(self, Pass::Tick)
    }
}

/// What the worker knows of one launch's Rex when it judges it.
#[derive(Clone, Debug)]
pub struct Facts {
    /// The launch's own pane, by its block; `Unknown` when it has none yet.
    pub pane: Seen,
    /// A pane anywhere carrying this launch's wrapper record.
    pub record: Option<PaneView>,
    /// The local Rex read in full (M0's coverage).
    pub complete: bool,
    /// The wrapper's process name.
    pub wrapper: String,
    pub boot: BootId,
    pub now_mono: u64,
    /// Created, and past `register_deadline` without registering.
    pub register_late: bool,
    /// The wrapper has looked gone or foreign for the grace (a tick's
    /// judgment); a full pass judges at once.
    pub settled: bool,
    /// Its create call is in flight on this boot.
    pub in_flight: bool,
    /// With no block of its own, a pane by its name (`session_label/label`)
    /// that no other launch made: Rex made it, and its wrapper says nothing
    /// (R2-4).
    pub labelled: Option<PaneView>,
    /// Its name isn't its own to go by: two panes carry it, or
    /// another create in flight is using it. Doubt: acted on neither way.
    pub ambiguous: bool,
}

/// What a launch comes to.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum Step {
    /// Nothing to do now.
    Keep(Option<Evidence>),
    /// Intent and no create reply, and a pane carries its wrapper record:
    /// created; wait for its wrapper.
    Created(PaneView),
    /// Intent and no create reply, and no record under complete coverage.
    NotCreated,
    /// Intent and no create reply, under partial coverage: unknown.
    Uncertain,
    /// Fence the launch, close its pane with proof when it's there,
    /// then `WrapperGone` (A12).
    WrapperGone { reason: ReasonCode, close: bool },
    /// The activation was consumed and the wrapper is gone before its
    /// admission: close with proof, `NotAdmitted` (A12).
    NotAdmitted { close: bool },
    /// Consumed and `admitting`, the wrapper alive: run the idempotent
    /// admission again.
    Readmit,
    /// Its exec won't happen (refused, or failed before its admission):
    /// close the pane with proof, then end it as its journal says.
    CloseRefused,
    /// A fenced launch that never ran: close with proof, then `Stopped
    /// {never_started}` (A21).
    StopFenced { close: bool },
    /// A fenced launch that ran, its cancel asking to close its pane,
    /// and its pane still there: close it again. The tracker ends its
    /// attempt (A19t) once it's gone.
    CloseRan,
}

/// The recovery table, row by row, for one launch that isn't void. A launch
/// its wrapper registered before the create's reply was journaled knows
/// its block and no session, and no `Bound` was said (the hub died in
/// between): where its row finds it live, the pane the mirror
/// shows identifies it, as the create's reply would have (`Created`,
/// which says `Bound` with the session).
pub fn judge(l: &Launch, f: &Facts, pass: Pass) -> Step {
    let step = row(l, f, pass);
    match (&step, &f.pane) {
        (Step::Keep(Some(Evidence::Live)), Seen::Here(p)) if !l.fenced && l.session().is_none() && l.registered.as_ref().is_some_and(|r| r.block == p.block) => {
            Step::Created(p.clone())
        }
        _ => step,
    }
}

fn row(l: &Launch, f: &Facts, pass: Pass) -> Step {
    let here = match &f.pane {
        Seen::Here(p) => Some(p),
        _ => None,
    };
    let gone = matches!(f.pane, Seen::Gone);
    let reg = l.registered.as_ref();
    // What the pane's foreground is, when the mirror knows it: never a
    // guess from a status record. Unknown proves nothing.
    let known = |p: &PaneView| p.process.is_some() && p.pid.is_some();
    let alive = |p: &PaneView| reg.is_some_and(|r| p.runs(&f.wrapper, r.pid));
    // A create still in flight on this boot is the Bind's to settle.
    if f.in_flight {
        return Step::Keep(None);
    }
    // A cancel is a standing order. A fenced launch that ran, whose
    // cancel asked to close its pane, has it closed again while it's there.
    if l.fenced && l.ran() && l.close_fenced {
        return match &f.pane {
            Seen::Here(_) => Step::CloseRan,
            _ => Step::Keep(None),
        };
    }
    // A fenced launch that never ran ends one way only: its pane closed
    // with proof, then `Stopped {never_started}` (A21), retried each pass.
    // Never `WrapperGone` or `NotAdmitted`: neither has an edge from Stopping.
    if l.fenced && !l.ran() {
        return match (l.block(), &f.record) {
            (Some(_), _) => Step::StopFenced { close: !gone },
            // Created after all, by its wrapper's record: identify it first.
            (None, Some(p)) => Step::Created(p.clone()),
            // A name that isn't its own to go by moves nothing.
            (None, None) if f.ambiguous => Step::Keep(Some(Evidence::Doubt)),
            // Made by the name it was given, its wrapper saying nothing (a
            // reply lost, an earlier boot's create): identify it, then the
            // next pass closes it with proof (R2-4).
            (None, None) if f.complete && f.labelled.is_some() => Step::Created(f.labelled.clone().expect("checked")),
            // Never made: nothing to close, once Rex is read in full and the
            // absence held (a full pass judges at once). A create no boot is
            // waiting on any more is judged so too.
            (None, None) if f.complete && (pass.full() || f.settled) => Step::StopFenced { close: false },
            (None, None) => Step::Keep(Some(Evidence::Doubt)),
        };
    }
    // "activation received, not consumed, past its deadline | anything".
    if let Some(a) = &l.activation
        && a.consumed_at.is_none()
        && (a.boot != f.boot || f.now_mono > a.deadline_mono_ms)
    {
        return Step::WrapperGone { reason: ReasonCode::ActivationExpired, close: !gone };
    }
    // An exec that won't happen (refused, or failed before its admission):
    // close with proof, then end it as its journal says.
    if matches!(l.activation.as_ref().and_then(|a| a.exec.as_ref()), Some(ExecReport::Refused { .. })) {
        return Step::CloseRefused;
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
            // A missed registration ends it at once only for a foreground known
            // not to be the wrapper (a shell from a restore), and only on a full pass. The
            // wrapper itself, or a foreground not read yet, waits for its
            // deadline: its record may not be mirrored yet.
            Some(p) if known(p) && p.process.as_deref() != Some(f.wrapper.as_str()) && pass.full() => Step::WrapperGone { reason: ReasonCode::WrapperTimeout, close: true },
            Some(p) if p.process.as_deref() == Some(f.wrapper.as_str()) => Step::Keep(Some(Evidence::Live)),
            Some(_) => Step::Keep(Some(Evidence::Doubt)),
            // A tick leaves an unregistered pane to its deadline: the mirror
            // can show a new pane a read late.
            None if gone && pass.full() => Step::WrapperGone { reason: ReasonCode::WrapperGone, close: false },
            None => Step::Keep(Some(Evidence::Doubt)),
        },
        // registered, not activated
        (_, Some(_), false) => match here {
            Some(p) if alive(p) => Step::Keep(Some(Evidence::Live)),
            Some(p) if known(p) && (pass.full() || f.settled) => Step::WrapperGone { reason: ReasonCode::WrapperGone, close: true },
            None if gone && (pass.full() || f.settled) => Step::WrapperGone { reason: ReasonCode::WrapperGone, close: false },
            _ => Step::Keep(Some(Evidence::Doubt)),
        },
        // activation consumed
        (_, _, true) => {
            let pid_is_its = |p: &PaneView| reg.is_some_and(|r| p.pid == Some(r.pid));
            let alive = here.is_some_and(pid_is_its);
            match exec {
                // The agent ran: the tracker owns its end. Its own
                // process there is live; a shell or another process is
                // doubt at most, never Continue.
                Some(ExecReport::Started) => Step::Keep(Some(if alive { Evidence::Live } else { Evidence::Doubt })),
                Some(ExecReport::Admitting) if alive && pass.full() => Step::Readmit,
                _ if alive => Step::Keep(Some(Evidence::Live)),
                // Failed after its admission: the tracker's.
                Some(ExecReport::Failed { .. }) => Step::Keep(None),
                _ if here.is_some_and(known) && (pass.full() || f.settled) => Step::NotAdmitted { close: true },
                _ if gone && (pass.full() || f.settled) => Step::NotAdmitted { close: false },
                _ => Step::Keep(Some(Evidence::Doubt)),
            }
        }
    }
}

impl Worker {
    /// The loop `run_embedded` runs: recovery at boot, then a sweep each tick,
    /// and recovery again whenever Rex's `instance_id` changes, read each time
    /// the hub's follower reconnects.
    pub async fn run(&self) {
        if self.settings.probe {
            let _ = self.path_env().await;
        }
        let started = Instant::now();
        let mut was_connected = false;
        let mut booted = false;
        let mut last_check: Option<Instant> = None;
        let mut last_tick = Instant::now();
        let mut last_telemetry = Instant::now();
        // The instance_id last read, whatever `connected` showed since.
        let mut seen: Option<String> = None;
        loop {
            // Sampled well inside the follower's shortest reconnect (its 1 s
            // backoff), and read again every `rex_check` while followed, so a
            // quick Rex restart is never missed between ticks.
            let connected = self.observe.connected();
            let due = last_check.is_none_or(|t| t.elapsed() >= self.settings.rex_check);
            if connected && (!was_connected || due) {
                last_check = Some(Instant::now());
                match self.rex.refresh().await {
                    Ok(_) => {
                        let now = self.rex.ids().boot;
                        if booted && seen.as_ref().is_some_and(|before| !before.is_empty() && !now.is_empty() && *before != now) {
                            say!("worker: Rex restarted ({} → {now}): reconciling its launches", seen.as_deref().unwrap_or_default());
                            self.sweep(Pass::RexRestart).await;
                        }
                        if !now.is_empty() {
                            seen = Some(now);
                        }
                    }
                    Err(e) => say!("worker: {e:#}"),
                }
            }
            was_connected = connected;
            // At boot: settled at once under complete coverage; under
            // partial coverage, after `boot_wait` at most, and what it can't
            // show stays Unknown. Offers wait for it.
            if !booted && (self.observe.coverage() == Coverage::Complete || started.elapsed() >= self.settings.boot_wait) {
                self.sweep(Pass::Boot).await;
                self.prune_run_tokens();
                booted = true;
            }
            if booted && last_tick.elapsed() >= self.settings.tick {
                last_tick = Instant::now();
                self.sweep(Pass::Tick).await;
                self.retry_unproven().await;
                // A run that ended or stopped keeps no token file.
                self.prune_run_tokens();
            }
            if booted && last_telemetry.elapsed() >= super::telemetry::SWEEP_EVERY {
                last_telemetry = Instant::now();
                super::telemetry::sweep(self).await;
            }
            tokio::time::sleep(SAMPLE.min(self.settings.tick)).await;
        }
    }

    fn facts(&self, l: &Launch, panes: &[PaneView], complete: bool) -> Facts {
        // A pane this boot made a moment ago that the mirror doesn't show
        // yet isn't gone: it's not read yet.
        let pane = match l.block() {
            Some(b) => match self.observe.pane(b) {
                Seen::Gone if self.fresh(b) => Seen::Unknown,
                seen => seen,
            },
            None => Seen::Unknown,
        };
        let record = panes.iter().find(|p| p.wrapper_record(&l.correlation.hex()).is_some()).cloned();
        let key = (l.binding, l.spawn);
        let now = Instant::now();
        let register_late = l.registered.is_none()
            && matches!(l.create, CreateOutcome::Created { .. })
            && self.mem(|m| *m.created_at.entry(key).or_insert(now)).elapsed() > self.effective_register_deadline();
        let (labelled, ambiguous) = match (l.block(), l.label.as_deref()) {
            (None, Some(name)) => {
                let named: Vec<&PaneView> = panes.iter().filter(|p| format!("{}/{}", p.session_label, p.label) == name).collect();
                let bare = name.split_once('/').map_or(name, |(_, l)| l);
                let in_flight = self.mem(|m| m.names.iter().any(|(k, n)| *k != key && n == bare));
                let ours: Vec<&PaneView> = named.iter().copied().filter(|p| !self.partition.contains(&p.block) && !p.records.iter().any(|r| r.is_wrapper())).collect();
                match ours.as_slice() {
                    _ if named.len() > 1 || in_flight => (None, true),
                    [one] => (Some((*one).clone()), false),
                    _ => (None, false),
                }
            }
            _ => (None, false),
        };
        let bad = match &pane {
            Seen::Here(p) => l.registered.as_ref().is_some_and(|r| !p.runs(&self.settings.wrapper_name(), r.pid)) && !l.consumed(),
            Seen::Gone => true,
            // A fenced launch with no pane known, none by its record or its
            // name: absent only once that holds for the grace, as the
            // mirror can show a new pane a read late (R2-4).
            Seen::Unknown => l.fenced && l.block().is_none() && record.is_none() && labelled.is_none() && !ambiguous,
        };
        let settled = self.mem(|m| {
            if bad {
                m.absent_since.entry(key).or_insert(now).elapsed() >= self.settings.gone_grace
            } else {
                m.absent_since.remove(&key);
                false
            }
        });
        let in_flight = self.mem(|m| m.names.contains_key(&key));
        Facts { ambiguous, pane, record, complete, wrapper: self.settings.wrapper_name(), boot: self.boot, now_mono: self.mono_ms(), register_late, settled, in_flight, labelled }
    }

    /// One pass over the launches that haven't ended. Returns what it found
    /// for each attempt it judged.
    pub async fn sweep(&self, pass: Pass) -> Vec<(ControlId, AttemptRef, Option<Evidence>)> {
        self.sweep_for(None, pass).await
    }

    /// `sweep`, of one control plane's launches only (an Inspect of the
    /// whole inventory), or of every one.
    pub async fn sweep_for(&self, only: Option<ControlId>, pass: Pass) -> Vec<(ControlId, AttemptRef, Option<Evidence>)> {
        let out = self.sweep_inner(only, pass).await;
        if pass == Pass::Boot {
            self.set_booted();
        }
        out
    }

    async fn sweep_inner(&self, only: Option<ControlId>, pass: Pass) -> Vec<(ControlId, AttemptRef, Option<Evidence>)> {
        let launches = match self.read(super::open_launches) {
            Ok(l) => l,
            Err(e) => {
                say!("worker: reading the journal: {e:#}");
                return vec![];
            }
        };
        // Each open launch's block held for its control plane, and a
        // remote one let go once its end is acknowledged.
        self.refresh_partition(&launches);
        let launches: Vec<Launch> = launches.into_iter().filter(|l| only.is_none_or(|c| l.control == c)).collect();
        let (panes, complete) = (self.observe.panes(), self.observe.coverage() == Coverage::Complete);
        self.prune_gone_adopted(&panes, complete);
        self.refresh_prompt_screens_for(&panes).await;
        self.notify_remote_panes(&launches, &panes, only);
        if launches.is_empty() {
            if only.is_none() {
                let had = self.mem(|m| {
                    let had = !m.subagents.is_empty();
                    m.subagents.clear();
                    m.subagents_at.clear();
                    had
                });
                if had {
                    self.events.notify_waiters();
                }
            }
            return vec![];
        }
        self.refresh_remote_subagents(&launches, &panes, only).await;
        let mut out = Vec::new();
        for l in launches {
            let ev = self.settle_launch(&l, &panes, complete, pass).await;
            out.push((l.control, l.attempt, ev));
        }
        out
    }

    /// Wake the remote link's exchange when any managed remote pane, adopted
    /// pane, or unmanaged agent pane (`unmanaged.v1`) appears or changes state/prompt.
    fn notify_remote_panes(&self, launches: &[Launch], panes: &[PaneView], only: Option<ControlId>) {
        use std::collections::HashMap;
        let mut by_control: HashMap<ControlId, Vec<super::RemotePaneSeen>> = HashMap::new();
        for l in launches {
            if !self.is_remote(l.control) {
                continue;
            }
            let Some(b) = l.block() else { continue };
            if let Some(p) = panes.iter().find(|p| p.block == b) {
                let state = super::link::pane_state(&p.records);
                let prompt = self.pane_prompt_for(p);
                by_control.entry(l.control).or_default().push((l.binding, state, prompt));
            }
        }
        let adopted: Vec<super::AdoptedPane> = self.mem(|m| m.adopted.values().filter(|a| only.is_none_or(|c| a.control == c)).cloned().collect());
        for a in adopted {
            if !self.is_remote(a.control) {
                continue;
            }
            if let Some(p) = panes.iter().find(|p| p.block == a.block) {
                let state = super::link::pane_state(&p.records);
                let prompt = self.pane_prompt_for(p);
                by_control.entry(a.control).or_default().push((a.binding, state, prompt));
            }
        }
        for v in by_control.values_mut() {
            v.sort_by_key(|(b, _, _)| *b);
        }
        let mut unmanaged_by_control: HashMap<ControlId, Vec<crate::execution::wire::UnmanagedPane>> = HashMap::new();
        let remote_controls: Vec<ControlId> = self.mem(|m| m.features.keys().copied().filter(|c| only.is_none_or(|want| *c == want)).collect());
        for c in remote_controls {
            if let Ok(list) = self.unmanaged_panes_for(c, panes)
                && !list.is_empty()
            {
                unmanaged_by_control.insert(c, list);
            }
        }
        let changed = self.mem(|m| {
            let mut moved = false;
            if only.is_none() {
                let before = m.remote_seen.len();
                m.remote_seen.retain(|c, _| by_control.contains_key(c));
                if m.remote_seen.len() != before {
                    moved = true;
                }
                let u_before = m.unmanaged_seen.len();
                m.unmanaged_seen.retain(|c, _| unmanaged_by_control.contains_key(c));
                if m.unmanaged_seen.len() != u_before {
                    moved = true;
                }
            }
            for (c, now) in by_control {
                if m.remote_seen.get(&c) != Some(&now) {
                    m.remote_seen.insert(c, now);
                    moved = true;
                }
            }
            for (c, now) in unmanaged_by_control {
                if m.unmanaged_seen.get(&c) != Some(&now) {
                    m.unmanaged_seen.insert(c, now);
                    moved = true;
                }
            }
            moved
        });
        if changed {
            self.events.notify_waiters();
        }
    }

    /// The stall pass for one attempt, on the embedded worker: recovery for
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
        // A remote attempt whose agent ran ends by its worker's events.
        match self.settle_remote(l, &f, pass.full()).await {
            Ok(Some(ev)) => return ev,
            Ok(None) => {}
            Err(e) => say!("worker: settling {}: {e:#}", l.attempt),
        }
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
                self.hold_block(l.control, l.attempt, &p.block);
                self.made(&p.block);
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
                // The fence first; a consumed activation is never closed here.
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
            Step::CloseRefused | Step::StopFenced { close: true } => {
                self.end_unstarted(l, true).await?;
                Ok(None)
            }
            Step::StopFenced { close: false } => {
                self.end_unstarted(l, false).await?;
                Ok(Some(Evidence::Unstarted))
            }
            Step::CloseRan => {
                if let (Some(block), Some(session)) = (l.block(), l.session())
                    && let Err(e) = self.rex.close(session, block).await
                {
                    say!("worker: {}'s pane {block} didn't close again: {e:#}", l.attempt);
                }
                Ok(None)
            }
        }
    }

    /// End a launch whose agent never ran, once its pane is closed with
    /// proof (or `close` is false: nothing to close): `Stopped
    /// {never_started}` (A21) when it was canceled (its fence, or a refusal
    /// for a canceled run), else `NotAdmitted` with the reason its journal
    /// gives (A12). False when the close isn't proven yet: the next sweep
    /// tries again.
    pub async fn end_unstarted(&self, l: &Launch, close: bool) -> anyhow::Result<bool> {
        if close
            && let Some(block) = l.block()
            && !self.close_with_proof(l.session(), block).await
        {
            return Ok(false);
        }
        let refused = match l.activation.as_ref().and_then(|a| a.exec.as_ref()) {
            Some(ExecReport::Refused { why }) => Some(super::local::refusal_of(why)),
            _ => None,
        };
        let canceled = l.fenced || refused == Some(ReasonCode::CanceledByOwner);
        let event = match (&l.activation, canceled) {
            (Some(a), false) if a.consumed_at.is_some() => {
                EventBody::NotAdmitted { activation: a.activation, binding: l.binding, reason: refused.unwrap_or(ReasonCode::WrapperGone) }
            }
            _ => EventBody::Stopped { never_started: true, process_gone: false, workspace: crate::execution::wire::WorkspaceDisposition::Released },
        };
        self.end_launch(l, event)?;
        Ok(true)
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
            self.release_block(l.control, b);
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
