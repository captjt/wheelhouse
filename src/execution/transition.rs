//! The attempt and run state machines, as data.
//!
//! An edge's key is `(phase, event, actor, guard)`. The guard is a named
//! predicate over the attempt and the event. Each edge has its own [`Edge`]
//! id, and its target is a phase, the same phase, or `Prior` (the phase the
//! attempt held before Unknown, kept as `prior_phase`). [`step`] evaluates
//! every edge whose phase, event and actor match, in table order: exactly one
//! guard must pass, or the event is refused with `no_edge` or
//! `ambiguous_edge`. A refused event changes nothing; the caller stores it
//! with disposition `refused` and logs it.
//!
//! The guards here are the parts of an edge's condition that choose between
//! edges or that depend only on the attempt's kind, its prior phase and the
//! event's own facts. The rest is the caller's, checked before `step()`:
//! identities (offer, binding, activation, generation), receipts'
//! signatures, TTLs, the docket's writability, `desired`.

use serde::{Deserialize, Serialize};
use std::fmt;

use super::codes::{Outcome, ReasonCode};
use super::state::{ActivationMode, AttemptPhase, Desired, RunStatus};
use super::wire::EventBody;

use AttemptPhase::{Ended, Finishing, Offered, Preparing, Quarantined, Reserved, Running, Starting, Stopping, Suspended, Unknown, Waiting, Waking};

/// How many spawns a launch gets: spawn 1, then one more after a definite
/// `NotCreated` (A8a). A `NotCreated` for the last one ends the attempt (A8).
pub const MAX_SPAWN: u32 = 2;

/// R4: automatic requeues of a run before it ends instead.
pub const MAX_REQUEUES: u32 = 3;

/// How long a wrapper has, from `Bound`, to register: the default of the
/// worker's `execution.register_deadline`.
pub const REGISTER_DEADLINE_MS: u64 = 60_000;

/// No admitted progress in Starting for this long runs a reconciliation;
/// one that can't settle the attempt quarantines it (A33, `stalled`). The
/// default of `execution.starting_stall`.
pub const STARTING_STALL_MS: u64 = 10 * 60_000;

/// The same for an attempt in Unknown: the default of `execution.unknown_stall`.
pub const UNKNOWN_STALL_MS: u64 = 30 * 60_000;

// ---- Actors and attempts ------------------------------------------------------

/// Who advances a transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Actor {
    /// The control plane's accept and admit code, under the hub lock.
    Control,
    /// M0's agent tracker, for embedded, basic and attached attempts only.
    Tracker,
    /// `src/scheduler/` choosing, `control::dispatch` committing.
    Scheduler,
    /// The attempt's worker: current enrollment, connection and boot.
    Worker,
    /// The provider that owns the sandbox the attempt is bound to.
    Provider,
    /// An authenticated owner client.
    Owner,
    /// Review or Build, for runs it submitted.
    Controller,
    /// Control's reconciliation, on inventory and Inspect replies.
    Observer,
}

impl Actor {
    pub const ALL: [Actor; 8] = [Actor::Control, Actor::Tracker, Actor::Scheduler, Actor::Worker, Actor::Provider, Actor::Owner, Actor::Controller, Actor::Observer];
}

/// How an attempt is driven: stored in `exec_attempts.kind`, set by `begin()`,
/// never changed. It decides which edges exist for it, and who
/// reports its end. Basic and attached can't be told apart by `activation`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptKind {
    /// Dispatched to an enrolled host or a sandbox: its worker's events drive it to the end.
    Remote,
    /// Dispatched to the control plane's own worker: the tracker owns its end.
    Embedded,
    /// A legacy basic Rex host (A30): the hub drives it; no offer, wrapper or activation.
    Basic,
    /// A pane that's already there (`wh join`, Review, Build: A32).
    Attached,
}

impl AttemptKind {
    pub const ALL: [AttemptKind; 4] = [AttemptKind::Remote, AttemptKind::Embedded, AttemptKind::Basic, AttemptKind::Attached];

    /// An offer, a workspace, a wrapper and an activation.
    pub fn dispatched(self) -> bool {
        matches!(self, AttemptKind::Remote | AttemptKind::Embedded)
    }

    /// M0's tracker ends it.
    pub fn tracker_owned(self) -> bool {
        !matches!(self, AttemptKind::Remote)
    }

    pub fn activation(self) -> ActivationMode {
        if self.dispatched() { ActivationMode::Required } else { ActivationMode::NotRequired }
    }
}

/// What `step()` knows about an attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attempt {
    pub phase: AttemptPhase,
    /// `exec_attempts.prior_phase`: the phase it left for Unknown.
    pub prior: Option<AttemptPhase>,
    pub kind: AttemptKind,
}

/// A pen move on the attempt's docket must wait: [`AttemptPhase::blocks_pen`],
/// except that a basic attempt in Unknown never blocks it, as M0's
/// ticket ends at `settle`.
pub fn blocks_pen(phase: AttemptPhase, kind: AttemptKind) -> bool {
    phase.blocks_pen() && !(kind == AttemptKind::Basic && phase == Unknown)
}

// ---- Events -------------------------------------------------------------------

/// What a reconciliation found, for the Observer's edges.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Evidence {
    /// Positive grounds for doubt (A22's list): the worker reports
    /// uncertainty; a new boot's inventory can't confirm the binding; a stream
    /// gap that can't be filled; a revoked worker with live work; a sandbox
    /// gone without its volume; a crash with a journaled launch intent, no
    /// receipt and partial coverage (A9's Observer half).
    Doubt,
    /// Complete coverage shows the binding live with its correlation and
    /// generation; from a prior Starting, a pending binding whose registered
    /// wrapper is alive by its process, with no activation issued (A23).
    Live,
    /// The journal proves the activation unconsumed or never issued, and the
    /// pane is absent under complete coverage or closed by the worker (A24).
    Unstarted,
    /// The activation was consumed, complete coverage shows no pane and no
    /// process, and there's no receipt (A25).
    Gone,
}

impl Evidence {
    pub const ALL: [Evidence; 4] = [Evidence::Doubt, Evidence::Live, Evidence::Unstarted, Evidence::Gone];
}

/// What happened to an attempt: a worker's or provider's event, or a control
/// plane's action. Carries only the facts a guard reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Event {
    // worker events
    Reserved,
    Declined,
    Preparing,
    Prepared,
    PrepareFailed,
    Bound,
    Registered,
    /// The spawn of the binding it names.
    NotCreated {
        spawn: u32,
    },
    CreateUncertain,
    Started,
    ActivationRefused,
    /// The wrapper's pane went away, or it never registered in time (`wrapper_timeout`).
    WrapperGone,
    NotAdmitted,
    Waiting,
    Resumed,
    Suspended,
    /// With the inventory showing the binding live, same block and
    /// correlation: whether its agent waits on a person (A17).
    Woken {
        waiting: bool,
    },
    Finishing,
    /// With a receipt.
    Ended,
    Stopped {
        never_started: bool,
        process_gone: bool,
    },
    Rebound,
    // provider events
    CapacityReserved,
    CapacityDeclined,
    SandboxSuspended,
    // the control plane's actions and findings
    /// A10: issue the Activate.
    Activate,
    /// A20: a cancel commits.
    Cancel,
    /// A19t: the tracker's release (its grace, a hook, `wh leave`, `wh
    /// join`, `agents::settle`, a cancel with `keep_pane`, an `{ok: false}`
    /// exec report).
    Release,
    /// A29: `agents::hook`'s `SessionStart` resuming the binding's own session.
    SessionStart,
    /// A3: a `Void` verdict at Register.
    Void,
    /// A3: a new boot voids unused offers.
    NewBoot,
    /// A3: the worker was revoked before anything was bound.
    Revoked,
    Reconcile(Evidence),
    /// A26: contradictory evidence.
    Conflict,
    /// A27: an owner resolves a quarantine with stop or isolation proof.
    Resolve,
    /// A28: an owner retries with `supersede`.
    Supersede,
    /// A28: an owner marks it lost: no new attempt; its slot and lock stay held.
    MarkLost,
    /// A31: M0's `Created` for a basic attempt.
    BasicCreated,
    /// A31n: M0's `NotCreated` for a basic attempt.
    BasicNotCreated,
    /// A31u: M0's `Unknown` for a basic attempt.
    BasicUnknown,
    /// A31a: the tracker adopted a basic attempt's pane by its label, with the agent shown.
    Adopted,
    /// A33: a stall the reconciliation couldn't settle.
    Stalled,
    /// A3w (M3): the scheduler takes back an offer no Bind was issued for,
    /// from a worker that stopped reporting, drains or was revoked.
    Withdraw,
    /// A16w: wake requested for a suspended sandbox attempt (idempotent while waking).
    WakeRequested,
    /// A3b (M4): the control plane couldn't make the attempt's bundle before
    /// any Prepare was sent.
    SourceFailed,
}

/// An event's kind, without its facts: what a table row matches on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum On {
    Reserved,
    Declined,
    Preparing,
    Prepared,
    PrepareFailed,
    Bound,
    Registered,
    NotCreated,
    CreateUncertain,
    Started,
    ActivationRefused,
    WrapperGone,
    NotAdmitted,
    Waiting,
    Resumed,
    Suspended,
    Woken,
    Finishing,
    Ended,
    Stopped,
    Rebound,
    CapacityReserved,
    CapacityDeclined,
    SandboxSuspended,
    Activate,
    Cancel,
    Release,
    SessionStart,
    Void,
    NewBoot,
    Revoked,
    Reconcile,
    Conflict,
    Resolve,
    Supersede,
    MarkLost,
    BasicCreated,
    BasicNotCreated,
    BasicUnknown,
    Adopted,
    Stalled,
    Withdraw,
    WakeRequested,
    SourceFailed,
}

impl Event {
    pub fn on(&self) -> On {
        match self {
            Event::Reserved => On::Reserved,
            Event::Declined => On::Declined,
            Event::Preparing => On::Preparing,
            Event::Prepared => On::Prepared,
            Event::PrepareFailed => On::PrepareFailed,
            Event::Bound => On::Bound,
            Event::Registered => On::Registered,
            Event::NotCreated { .. } => On::NotCreated,
            Event::CreateUncertain => On::CreateUncertain,
            Event::Started => On::Started,
            Event::ActivationRefused => On::ActivationRefused,
            Event::WrapperGone => On::WrapperGone,
            Event::NotAdmitted => On::NotAdmitted,
            Event::Waiting => On::Waiting,
            Event::Resumed => On::Resumed,
            Event::Suspended => On::Suspended,
            Event::Woken { .. } => On::Woken,
            Event::Finishing => On::Finishing,
            Event::Ended => On::Ended,
            Event::Stopped { .. } => On::Stopped,
            Event::Rebound => On::Rebound,
            Event::CapacityReserved => On::CapacityReserved,
            Event::CapacityDeclined => On::CapacityDeclined,
            Event::SandboxSuspended => On::SandboxSuspended,
            Event::Activate => On::Activate,
            Event::Cancel => On::Cancel,
            Event::Release => On::Release,
            Event::SessionStart => On::SessionStart,
            Event::Void => On::Void,
            Event::NewBoot => On::NewBoot,
            Event::Revoked => On::Revoked,
            Event::Reconcile(_) => On::Reconcile,
            Event::Conflict => On::Conflict,
            Event::Resolve => On::Resolve,
            Event::Supersede => On::Supersede,
            Event::MarkLost => On::MarkLost,
            Event::BasicCreated => On::BasicCreated,
            Event::BasicNotCreated => On::BasicNotCreated,
            Event::BasicUnknown => On::BasicUnknown,
            Event::Adopted => On::Adopted,
            Event::Stalled => On::Stalled,
            Event::Withdraw => On::Withdraw,
            Event::WakeRequested => On::WakeRequested,
            Event::SourceFailed => On::SourceFailed,
        }
    }
}

// ---- Guards -------------------------------------------------------------------

/// A named predicate over the attempt and the event.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Guard {
    Always,
    Dispatched,
    Remote,
    TrackerOwned,
    Basic,
    /// A20 from Unknown, beside A20u.
    NotBasic,
    SpawnLtMax,
    SpawnEqMax,
    PriorStarting,
    AgentRunning,
    AgentWaiting,
    StopProven,
    Doubt,
    Restorable,
    ProvedUnstarted,
    ProvedLost,
}

impl Guard {
    pub const ALL: [Guard; 16] = [
        Guard::Always,
        Guard::Dispatched,
        Guard::Remote,
        Guard::TrackerOwned,
        Guard::Basic,
        Guard::NotBasic,
        Guard::SpawnLtMax,
        Guard::SpawnEqMax,
        Guard::PriorStarting,
        Guard::AgentRunning,
        Guard::AgentWaiting,
        Guard::StopProven,
        Guard::Doubt,
        Guard::Restorable,
        Guard::ProvedUnstarted,
        Guard::ProvedLost,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Guard::Always => "always",
            Guard::Dispatched => "dispatched",
            Guard::Remote => "remote",
            Guard::TrackerOwned => "tracker_owned",
            Guard::Basic => "basic",
            Guard::NotBasic => "not_basic",
            Guard::SpawnLtMax => "spawn_lt_max",
            Guard::SpawnEqMax => "spawn_eq_max",
            Guard::PriorStarting => "prior_starting",
            Guard::AgentRunning => "agent_running",
            Guard::AgentWaiting => "agent_waiting",
            Guard::StopProven => "stop_proven",
            Guard::Doubt => "doubt",
            Guard::Restorable => "restorable",
            Guard::ProvedUnstarted => "proved_unstarted",
            Guard::ProvedLost => "proved_lost",
        }
    }

    /// What the guard means, in a sentence.
    pub fn definition(self) -> &'static str {
        match self {
            Guard::Always => "Always: nothing beyond the caller's checks of identity, generation and state.",
            Guard::Dispatched => "The attempt was dispatched (embedded or remote): it has an offer, a workspace, a wrapper and an activation.",
            Guard::Remote => "The attempt is on a remote worker, whose own events end it.",
            Guard::TrackerOwned => "The attempt is embedded, basic or attached: M0's tracker owns its end.",
            Guard::Basic => "The attempt is basic (A30): the hub drives a legacy Rex host itself.",
            Guard::NotBasic => "The attempt isn't basic: it's embedded, remote or attached.",
            Guard::SpawnLtMax => "Dispatched, and the `NotCreated` names a spawn from 1 to `MAX_SPAWN - 1` (2 − 1): another spawn follows.",
            Guard::SpawnEqMax => "Dispatched, and the `NotCreated` names spawn `MAX_SPAWN`: none is left.",
            Guard::PriorStarting => "Dispatched, and the attempt left Starting for Unknown (`prior_phase` is `starting`).",
            Guard::AgentRunning => "The woken binding's agent isn't waiting on a person (`Woken {waiting: false}`, from the inventory's program status).",
            Guard::AgentWaiting => "The woken binding's agent waits on a person (`Woken {waiting: true}`).",
            Guard::StopProven => "The `Stopped` proves the stop: `never_started` for a dispatched attempt, or `process_gone` for a remote one.",
            Guard::Doubt => "The reconciliation found `doubt`.",
            Guard::Restorable => "The reconciliation found `live`, the attempt isn't basic, and its prior phase is one Unknown is entered from (`UNKNOWN_FROM`).",
            Guard::ProvedUnstarted => "The reconciliation found `unstarted`.",
            Guard::ProvedLost => "The reconciliation found `gone`.",
        }
    }

    pub fn passes(self, a: &Attempt, e: &Event) -> bool {
        match self {
            Guard::Always => true,
            Guard::Dispatched => a.kind.dispatched(),
            Guard::Remote => a.kind == AttemptKind::Remote,
            Guard::TrackerOwned => a.kind.tracker_owned(),
            Guard::Basic => a.kind == AttemptKind::Basic,
            Guard::NotBasic => a.kind != AttemptKind::Basic,
            Guard::SpawnLtMax => a.kind.dispatched() && matches!(*e, Event::NotCreated { spawn } if (1..MAX_SPAWN).contains(&spawn)),
            Guard::SpawnEqMax => a.kind.dispatched() && matches!(*e, Event::NotCreated { spawn } if spawn == MAX_SPAWN),
            Guard::PriorStarting => a.kind.dispatched() && a.prior == Some(Starting),
            Guard::AgentRunning => matches!(*e, Event::Woken { waiting: false }),
            Guard::AgentWaiting => matches!(*e, Event::Woken { waiting: true }),
            Guard::StopProven => match *e {
                Event::Stopped { never_started, process_gone } => (never_started && a.kind.dispatched()) || (process_gone && a.kind == AttemptKind::Remote),
                _ => false,
            },
            Guard::Doubt => *e == Event::Reconcile(Evidence::Doubt),
            Guard::Restorable => *e == Event::Reconcile(Evidence::Live) && a.kind != AttemptKind::Basic && a.prior.is_some_and(|p| UNKNOWN_FROM.contains(&p)),
            Guard::ProvedUnstarted => *e == Event::Reconcile(Evidence::Unstarted),
            Guard::ProvedLost => *e == Event::Reconcile(Evidence::Gone),
        }
    }
}

/// The phases an attempt can leave for Unknown (A9, A22, A31u): the only
/// prior phases A23 returns to.
pub const UNKNOWN_FROM: [AttemptPhase; 7] =
    [AttemptPhase::Starting, AttemptPhase::Running, AttemptPhase::Waiting, AttemptPhase::Suspended, AttemptPhase::Waking, AttemptPhase::Finishing, AttemptPhase::Stopping];

// ---- Edges --------------------------------------------------------------------

/// One edge of the attempt state machine, by its number. There is no A13.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Edge {
    A1,
    A2,
    A3,
    A4,
    A5,
    A6,
    A7,
    A8a,
    A8,
    /// A create refused after the cancel committed.
    A8s,
    A9,
    A10,
    A11,
    A12,
    A14,
    A15,
    A16,
    /// Wake requested for a suspended sandbox attempt (Suspended/Waking -> Waking).
    A16w,
    A17,
    A17w,
    A18,
    A19,
    A19t,
    A20,
    /// A basic attempt canceled while its create's outcome is unknown.
    A20u,
    A20a,
    A20b,
    A21,
    /// A canceled attempt in Unknown whose stop is proven.
    A21u,
    A22,
    A23,
    A23a,
    A24,
    A25,
    A26,
    A27,
    A28,
    A29,
    A30,
    A31,
    A31n,
    A31u,
    A31a,
    /// A basic create's outcomes after a cancel.
    A31s,
    A31ns,
    A31us,
    A32,
    A33,
    /// M3: an offer withdrawn from a worker that stopped reporting.
    A3w,
    /// M3: a prepare refused from the Prepare alone, before any Preparing.
    A6r,
    /// M4: the control plane couldn't make the attempt's bundle before Prepare.
    A3b,
}

impl Edge {
    pub const ALL: [Edge; 51] = [
        Edge::A1,
        Edge::A2,
        Edge::A3,
        Edge::A4,
        Edge::A5,
        Edge::A6,
        Edge::A7,
        Edge::A8a,
        Edge::A8,
        Edge::A8s,
        Edge::A9,
        Edge::A10,
        Edge::A11,
        Edge::A12,
        Edge::A14,
        Edge::A15,
        Edge::A16,
        Edge::A16w,
        Edge::A17,
        Edge::A17w,
        Edge::A18,
        Edge::A19,
        Edge::A19t,
        Edge::A20,
        Edge::A20u,
        Edge::A20a,
        Edge::A20b,
        Edge::A21,
        Edge::A21u,
        Edge::A22,
        Edge::A23,
        Edge::A23a,
        Edge::A24,
        Edge::A25,
        Edge::A26,
        Edge::A27,
        Edge::A28,
        Edge::A29,
        Edge::A30,
        Edge::A31,
        Edge::A31n,
        Edge::A31u,
        Edge::A31a,
        Edge::A31s,
        Edge::A31ns,
        Edge::A31us,
        Edge::A32,
        Edge::A33,
        Edge::A3w,
        Edge::A6r,
        Edge::A3b,
    ];

    /// The outcomes an edge that ends the attempt may record; empty for the rest.
    pub fn outcomes(self) -> &'static [Outcome] {
        match self {
            Edge::A3 | Edge::A3b | Edge::A6 | Edge::A6r | Edge::A8 | Edge::A12 | Edge::A24 | Edge::A31n => &[Outcome::NotStarted],
            // Not started from Offered, Reserved or Preparing; canceled from Stopping.
            Edge::A3w => &[Outcome::NotStarted, Outcome::Canceled],
            Edge::A19 => &[Outcome::Exited, Outcome::Completed, Outcome::Failed],
            Edge::A19t => &[Outcome::Exited, Outcome::Canceled, Outcome::Failed, Outcome::Completed],
            Edge::A8s | Edge::A21 | Edge::A21u | Edge::A31ns => &[Outcome::Canceled],
            Edge::A25 => &[Outcome::Lost],
            Edge::A27 => &[Outcome::Lost, Outcome::Canceled],
            Edge::A28 => &[Outcome::Superseded, Outcome::Lost],
            _ => &[],
        }
    }
}

impl fmt::Display for Edge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

/// Where an edge goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Phase(AttemptPhase),
    /// The phase it's in.
    Same,
    /// The phase it held before Unknown (`prior_phase`).
    Prior,
}

/// One row of the table: the keys `(phase, event, actor)` it matches, its
/// guard and its target. Some edges take two rows, one per guard (A12, A29).
#[derive(Clone, Copy, Debug)]
pub struct Row {
    pub edge: Edge,
    pub from: &'static [AttemptPhase],
    pub on: &'static [(On, Actor)],
    pub guard: Guard,
    pub to: Target,
}

const fn row(edge: Edge, from: &'static [AttemptPhase], on: &'static [(On, Actor)], guard: Guard, to: Target) -> Row {
    Row { edge, from, on, guard, to }
}

use Actor::{Control, Controller, Observer, Owner, Provider, Scheduler, Tracker, Worker};
use Guard as G;
use Target::{Phase, Prior, Same};

/// Any phase but Ended and Quarantined: A26's From.
const CONFLICTABLE: &[AttemptPhase] = &[Offered, Reserved, Preparing, Starting, Running, Waiting, Suspended, Waking, Finishing, Stopping, Unknown];

/// The attempt's edges, in order. A1, A30 and A32 create an attempt:
/// they're [`BEGINS`], not rows.
pub const EDGES: &[Row] = &[
    row(Edge::A2, &[Offered], &[(On::Reserved, Worker), (On::CapacityReserved, Provider)], G::Dispatched, Phase(Reserved)),
    // `ReleaseOffer` is confirmed by a `Declined {reason: offer_expired}`.
    row(
        Edge::A3,
        &[Offered, Reserved, Preparing],
        &[(On::Declined, Worker), (On::CapacityDeclined, Provider), (On::Void, Observer), (On::NewBoot, Observer), (On::Revoked, Observer)],
        G::Dispatched,
        Phase(Ended),
    ),
    row(Edge::A4, &[Reserved], &[(On::Preparing, Worker)], G::Dispatched, Phase(Preparing)),
    row(Edge::A5, &[Reserved, Preparing], &[(On::Prepared, Worker)], G::Dispatched, Phase(Starting)),
    row(Edge::A6, &[Preparing], &[(On::PrepareFailed, Worker)], G::Dispatched, Phase(Ended)),
    row(Edge::A7, &[Starting, Unknown], &[(On::Bound, Worker), (On::Registered, Worker)], G::Dispatched, Same),
    row(Edge::A8a, &[Starting], &[(On::NotCreated, Worker)], G::SpawnLtMax, Same),
    row(Edge::A8, &[Starting], &[(On::NotCreated, Worker)], G::SpawnEqMax, Phase(Ended)),
    // After the cancel, whatever spawn it names.
    row(Edge::A8s, &[Stopping], &[(On::NotCreated, Worker)], G::Dispatched, Phase(Ended)),
    // A9's Observer half (a crash with a journaled intent and partial
    // coverage) is A22 from Starting: one key, one edge.
    row(Edge::A9, &[Starting], &[(On::CreateUncertain, Worker)], G::Dispatched, Phase(Unknown)),
    row(Edge::A10, &[Starting], &[(On::Activate, Control)], G::Dispatched, Same),
    row(Edge::A11, &[Starting], &[(On::Started, Worker)], G::Dispatched, Phase(Running)),
    // A wrapper that never registered by its deadline is `WrapperGone`
    // (`wrapper_timeout`).
    row(Edge::A12, &[Starting], &[(On::ActivationRefused, Worker), (On::WrapperGone, Worker), (On::NotAdmitted, Worker)], G::Dispatched, Phase(Ended)),
    row(Edge::A12, &[Unknown], &[(On::WrapperGone, Worker), (On::NotAdmitted, Worker)], G::PriorStarting, Phase(Ended)),
    row(Edge::A14, &[Running], &[(On::Waiting, Worker)], G::Always, Phase(Waiting)),
    row(Edge::A15, &[Waiting], &[(On::Resumed, Worker)], G::Always, Phase(Running)),
    row(Edge::A16, &[Running, Waiting, Waking], &[(On::Suspended, Worker), (On::SandboxSuspended, Provider)], G::Always, Phase(Suspended)),
    row(Edge::A16w, &[Suspended, Waking], &[(On::WakeRequested, Control), (On::WakeRequested, Observer)], G::Always, Phase(Waking)),
    row(Edge::A17, &[Suspended, Waking], &[(On::Woken, Worker)], G::AgentRunning, Phase(Running)),
    row(Edge::A17w, &[Suspended, Waking], &[(On::Woken, Worker)], G::AgentWaiting, Phase(Waiting)),
    row(Edge::A18, &[Running, Waiting, Suspended, Waking], &[(On::Finishing, Worker)], G::Remote, Phase(Finishing)),
    row(Edge::A19, &[Running, Waiting, Finishing, Unknown], &[(On::Ended, Worker)], G::Remote, Phase(Ended)),
    row(Edge::A19t, &[Running, Waiting, Suspended, Waking, Stopping, Unknown], &[(On::Release, Tracker)], G::TrackerOwned, Phase(Ended)),
    row(
        Edge::A20,
        &[Offered, Reserved, Preparing, Starting, Running, Waiting, Suspended, Waking, Finishing],
        &[(On::Cancel, Owner), (On::Cancel, Controller)],
        G::Always,
        Phase(Stopping),
    ),
    // From Unknown, a basic attempt keeps its phase (A20u); any other stops.
    row(Edge::A20, &[Unknown], &[(On::Cancel, Owner), (On::Cancel, Controller)], G::NotBasic, Phase(Stopping)),
    row(Edge::A20u, &[Unknown], &[(On::Cancel, Owner), (On::Cancel, Controller)], G::Basic, Same),
    row(
        Edge::A20a,
        &[Stopping],
        &[
            (On::Bound, Worker),
            (On::Registered, Worker),
            (On::Started, Worker),
            (On::Waiting, Worker),
            (On::Resumed, Worker),
            (On::Suspended, Worker),
            (On::Woken, Worker),
            (On::Finishing, Worker),
        ],
        G::Always,
        Same,
    ),
    row(Edge::A20b, &[Stopping], &[(On::Ended, Worker)], G::Remote, Same),
    row(Edge::A21, &[Stopping], &[(On::Stopped, Worker)], G::StopProven, Phase(Ended)),
    row(Edge::A21u, &[Unknown], &[(On::Stopped, Worker)], G::StopProven, Phase(Ended)),
    row(Edge::A22, &[Starting, Running, Waiting, Suspended, Waking, Finishing, Stopping], &[(On::Reconcile, Observer)], G::Doubt, Phase(Unknown)),
    row(Edge::A23, &[Unknown], &[(On::Reconcile, Observer), (On::Reconcile, Tracker)], G::Restorable, Prior),
    row(Edge::A23a, &[Unknown], &[(On::Started, Worker)], G::PriorStarting, Phase(Running)),
    row(Edge::A24, &[Unknown], &[(On::Reconcile, Observer)], G::ProvedUnstarted, Phase(Ended)),
    row(Edge::A25, &[Unknown], &[(On::Reconcile, Observer)], G::ProvedLost, Phase(Ended)),
    // A second conflict on a Quarantined attempt has no row: stored `refused`.
    row(Edge::A26, CONFLICTABLE, &[(On::Conflict, Observer)], G::Always, Phase(Quarantined)),
    row(Edge::A27, &[Quarantined], &[(On::Resolve, Owner)], G::Always, Phase(Ended)),
    // `supersede` ends it `superseded`; `mark_lost` ends it `lost`.
    row(Edge::A28, &[Unknown, Quarantined], &[(On::Supersede, Owner), (On::MarkLost, Owner)], G::Always, Phase(Ended)),
    row(Edge::A29, &[Running, Waiting], &[(On::Rebound, Worker)], G::Remote, Same),
    row(Edge::A29, &[Running, Waiting], &[(On::SessionStart, Tracker)], G::TrackerOwned, Same),
    row(Edge::A31, &[Starting], &[(On::BasicCreated, Control)], G::Basic, Phase(Running)),
    row(Edge::A31n, &[Starting], &[(On::BasicNotCreated, Control)], G::Basic, Phase(Ended)),
    row(Edge::A31u, &[Starting], &[(On::BasicUnknown, Control)], G::Basic, Phase(Unknown)),
    row(Edge::A31a, &[Unknown], &[(On::Adopted, Tracker)], G::Basic, Phase(Running)),
    // A basic create's outcome after the cancel committed.
    row(Edge::A31s, &[Stopping], &[(On::BasicCreated, Control)], G::Basic, Same),
    row(Edge::A31ns, &[Stopping], &[(On::BasicNotCreated, Control)], G::Basic, Phase(Ended)),
    row(Edge::A31us, &[Stopping], &[(On::BasicUnknown, Control)], G::Basic, Phase(Unknown)),
    row(Edge::A33, &[Starting, Unknown, Stopping], &[(On::Stalled, Control)], G::Always, Phase(Quarantined)),
    // M3: a withdrawn offer, nothing bound; a prepare refused before Preparing.
    row(Edge::A3w, &[Offered, Reserved, Preparing, Stopping], &[(On::Withdraw, Scheduler)], G::Dispatched, Phase(Ended)),
    row(Edge::A6r, &[Reserved], &[(On::PrepareFailed, Worker)], G::Dispatched, Phase(Ended)),
    // M4: the control plane couldn't make the attempt's bundle before Prepare.
    row(Edge::A3b, &[Offered, Reserved], &[(On::SourceFailed, Control)], G::Dispatched, Phase(Ended)),
];

/// The edges that create an attempt (from no phase). "None" is never an
/// [`AttemptPhase`].
#[derive(Clone, Copy, Debug)]
pub struct Begin {
    pub edge: Edge,
    pub actor: Actor,
    pub kinds: &'static [AttemptKind],
    pub to: AttemptPhase,
}

pub const BEGINS: &[Begin] = &[
    // A1: an offer to a host or a pool, embedded included.
    Begin { edge: Edge::A1, actor: Actor::Scheduler, kinds: &[AttemptKind::Remote, AttemptKind::Embedded], to: AttemptPhase::Offered },
    // A30: a basic placement: no offer, no worker to reserve.
    Begin { edge: Edge::A30, actor: Actor::Control, kinds: &[AttemptKind::Basic], to: AttemptPhase::Starting },
    // A32: an attached pane, born live.
    Begin { edge: Edge::A32, actor: Actor::Control, kinds: &[AttemptKind::Attached], to: AttemptPhase::Running },
];

// ---- step ---------------------------------------------------------------------

/// An accepted transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    pub edge: Edge,
    pub to: AttemptPhase,
}

impl Step {
    /// The outcomes this step may record; empty unless it ends the attempt.
    pub fn outcomes(&self) -> &'static [Outcome] {
        self.edge.outcomes()
    }
}

/// Why `step()` refused. Its `ReasonCode` is what `exec_events.reason`
/// stores, one reason type for every refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    /// No edge's key matches, or none of the matching edges' guards passed.
    NoEdge,
    /// More than one guard passed: a table bug, never guessed at.
    AmbiguousEdge,
}

impl From<Refusal> for ReasonCode {
    fn from(r: Refusal) -> ReasonCode {
        match r {
            Refusal::NoEdge => ReasonCode::NoEdge,
            Refusal::AmbiguousEdge => ReasonCode::AmbiguousEdge,
        }
    }
}

/// A refused event. Nothing changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refused {
    pub reason: Refusal,
    pub phase: AttemptPhase,
    pub on: On,
    pub actor: Actor,
    /// `no_edge`: the edges whose key matched but whose guard failed.
    /// `ambiguous_edge`: the edges whose guards all passed.
    pub edges: Vec<Edge>,
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (phase, on, actor) = (snake(&self.phase), snake(&self.on), snake(&self.actor));
        match self.reason {
            Refusal::NoEdge if self.edges.is_empty() => write!(f, "no_edge: nothing leaves {phase} on {on} from the {actor}"),
            Refusal::NoEdge => write!(f, "no_edge: {on} from the {actor} in {phase} fails the guards of {}", names(&self.edges)),
            Refusal::AmbiguousEdge => write!(f, "ambiguous_edge: {on} from the {actor} in {phase} passes {}", names(&self.edges)),
        }
    }
}

impl std::error::Error for Refused {}

fn snake<T: Serialize>(v: &T) -> String {
    serde_json::to_value(v).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}

fn names(edges: &[Edge]) -> String {
    edges.iter().map(Edge::to_string).collect::<Vec<_>>().join(", ")
}

/// The rows whose key `(phase, event kind, actor)` matches.
pub fn candidates(phase: AttemptPhase, on: On, actor: Actor) -> impl Iterator<Item = &'static Row> {
    EDGES.iter().filter(move |r| r.from.contains(&phase) && r.on.contains(&(on, actor)))
}

/// The one edge `event` from `actor` takes from `a`, or why there's none.
pub fn step(a: &Attempt, event: &Event, actor: Actor) -> Result<Step, Refused> {
    let on = event.on();
    let mut failed = Vec::new();
    let mut passed: Vec<&Row> = Vec::new();
    for r in candidates(a.phase, on, actor) {
        if r.guard.passes(a, event) {
            passed.push(r);
        } else {
            failed.push(r.edge);
        }
    }
    let refuse = |reason, edges| Refused { reason, phase: a.phase, on, actor, edges };
    match passed.as_slice() {
        [] => Err(refuse(Refusal::NoEdge, failed)),
        [r] => {
            let to = match r.to {
                Phase(p) => p,
                Same => a.phase,
                // Restorable and PriorStarting both need a prior phase.
                Prior => a.prior.ok_or_else(|| refuse(Refusal::NoEdge, vec![r.edge]))?,
            };
            Ok(Step { edge: r.edge, to })
        }
        many => Err(refuse(Refusal::AmbiguousEdge, many.iter().map(|r| r.edge).collect())),
    }
}

/// How a new attempt of this kind begins (A1, A30, A32): its edge, the one
/// actor that may make it, and its first phase.
pub fn begin(kind: AttemptKind) -> &'static Begin {
    BEGINS.iter().find(|b| b.kinds.contains(&kind)).expect("every kind has a begin edge")
}

// ---- The cancel and result race -----------------------------------------------

/// What a cancel does to an attempt in `phase` (A20).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelAnswer {
    /// A20: the cancel commits and the attempt goes to Stopping. (A
    /// tracker-owned attempt cancelled with `keep_pane` ends at once
    /// through A19t instead.)
    Stops,
    /// A second cancel: a no-op, answered 200.
    AlreadyStopping,
    /// The result committed first: 409 `already_ended`. A completed
    /// attempt is never relabeled canceled.
    AlreadyEnded,
    /// Quarantined: an owner resolves it (A27) or supersedes it (A28).
    Quarantined,
}

pub fn cancel_answer(phase: AttemptPhase) -> CancelAnswer {
    match phase {
        Stopping => CancelAnswer::AlreadyStopping,
        Ended => CancelAnswer::AlreadyEnded,
        Quarantined => CancelAnswer::Quarantined,
        _ => CancelAnswer::Stops,
    }
}

/// What becomes of a worker's `Ended` with a receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReceiptFate {
    /// A19: it ends the attempt (`exec_receipts` `admitted`).
    Admitted,
    /// A20b: the cancel committed first. Kept as `late`, listed in
    /// `AttemptEnd.late`; it never advances the attempt, notifies, or unblocks a checker.
    Late,
    /// No edge takes it: stored `refused`.
    Refused,
}

pub fn receipt_fate(a: &Attempt) -> ReceiptFate {
    match step(a, &Event::Ended, Actor::Worker) {
        Ok(s) if s.to == Ended => ReceiptFate::Admitted,
        Ok(_) => ReceiptFate::Late,
        Err(_) => ReceiptFate::Refused,
    }
}

/// An event for an attempt that isn't its run's current one is `late`: it's
/// stored and never advances anything.
pub fn is_late(n: u32, current: Option<u32>) -> bool {
    current != Some(n)
}

// ---- Events that aren't transitions ---------------------------------------------

/// A wire event `step()` never runs on: it's handled beside the state
/// machine, never refused for being edgeless.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Beside {
    Hook,
    Delivered,
    Drained,
    CommandRejected,
    CapacityQueued,
    SandboxResumed,
    SandboxGone,
    ExecFailed,
    // M4, protocol minor 1
    ResultReady,
    CheckpointReady,
    Refreshed,
    Subagents,
    ChecksReported,
    UsageReported,
}

/// Each such event: the event, its stream, and what handles it.
pub const NOT_TRANSITIONS: &[(Beside, &str, &str)] = &[
    (
        Beside::Hook,
        "attempt",
        "Remote attempts only: control::live::hook, keyed by binding, writing the claim, turn and prompt note agents::hook would. An embedded pane's hooks reach agents::hook directly and never travel as events. A hook from a pane that isn't the binding's is refused.",
    ),
    (Beside::Delivered, "attempt", "exec_deliveries state; the composer and Inbox see the disposition."),
    (Beside::Drained, "principal", "exec_workers.state, exec_audit."),
    (Beside::CommandRejected, "principal", "The command's exec_outbox row becomes void; an attempt it named goes to Inspect."),
    (Beside::CapacityQueued, "provider", "The offer's TTL renews; the run's queue says provider_queued."),
    (Beside::SandboxResumed, "provider", "The observation (A17 waits for the sandbox worker's own Woken)."),
    (Beside::SandboxGone, "provider", "A22 (Reconcile with doubt) for the attempts bound to it when the volume is gone; with volume_kept, the observation only."),
    (Beside::ExecFailed, "attempt", "Remote only: informational; the worker's Ended with a failed receipt ends the attempt (A19)."),
    (Beside::ResultReady, "attempt", "control::results::admit: checks blobs and admits the result version into exec_results."),
    (Beside::CheckpointReady, "attempt", "control::checkpoints::take: records exec_checkpoints pending and schedules verification."),
    (Beside::Refreshed, "attempt", "Review's refresh handler: delivers the delta to the reviewer's binding."),
    (Beside::Subagents, "attempt", "control::admit: persists deduplicated finished subagent summaries on the docket record with reported_by and refreshes live views."),
    (Beside::ChecksReported, "principal", "control::checks::take: writes observed check-report entries and triggers the repeat."),
];

/// What a wire event is to the state machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Classified {
    /// A transition event of this kind. The caller adds the facts its
    /// guards read (a spawn, whether a woken agent waits) and calls `step()`.
    Transition(On),
    Beside(Beside),
}

pub fn classify(body: &EventBody) -> Classified {
    use Classified::{Beside as B, Transition as T};
    match body {
        EventBody::Reserved { .. } => T(On::Reserved),
        EventBody::Declined { .. } => T(On::Declined),
        EventBody::Preparing { .. } => T(On::Preparing),
        EventBody::Prepared { .. } => T(On::Prepared),
        EventBody::PrepareFailed { .. } => T(On::PrepareFailed),
        EventBody::Bound { .. } => T(On::Bound),
        EventBody::NotCreated { .. } => T(On::NotCreated),
        EventBody::CreateUncertain { .. } => T(On::CreateUncertain),
        EventBody::Registered { .. } => T(On::Registered),
        EventBody::Started { .. } => T(On::Started),
        EventBody::ActivationRefused { .. } => T(On::ActivationRefused),
        EventBody::ExecFailed { .. } => B(Beside::ExecFailed),
        EventBody::WrapperGone { .. } => T(On::WrapperGone),
        EventBody::NotAdmitted { .. } => T(On::NotAdmitted),
        EventBody::Rebound { .. } => T(On::Rebound),
        EventBody::Waiting { .. } => T(On::Waiting),
        EventBody::Resumed => T(On::Resumed),
        EventBody::Suspended { .. } => T(On::Suspended),
        EventBody::Woken => T(On::Woken),
        EventBody::Hook { .. } => B(Beside::Hook),
        EventBody::Delivered { .. } => B(Beside::Delivered),
        EventBody::Finishing => T(On::Finishing),
        EventBody::Ended { .. } => T(On::Ended),
        EventBody::Stopped { .. } => T(On::Stopped),
        EventBody::Drained { .. } => B(Beside::Drained),
        EventBody::CommandRejected { .. } => B(Beside::CommandRejected),
        EventBody::CapacityQueued { .. } => B(Beside::CapacityQueued),
        EventBody::CapacityReserved { .. } => T(On::CapacityReserved),
        EventBody::CapacityDeclined { .. } => T(On::CapacityDeclined),
        EventBody::SandboxSuspended { .. } => T(On::SandboxSuspended),
        EventBody::SandboxResumed { .. } => B(Beside::SandboxResumed),
        EventBody::SandboxGone { .. } => B(Beside::SandboxGone),
        EventBody::ResultReady { .. } => B(Beside::ResultReady),
        EventBody::CheckpointReady { .. } => B(Beside::CheckpointReady),
        EventBody::Refreshed { .. } => B(Beside::Refreshed),
        EventBody::Subagents { .. } => B(Beside::Subagents),
        EventBody::ChecksReported { .. } => B(Beside::ChecksReported),
        EventBody::UsageReported { .. } => B(Beside::UsageReported),
    }
}

// ---- Runs -------------------------------------------------------------------------

/// One run edge, by its number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum RunEdge {
    R1,
    R2,
    R3,
    R4,
    R5,
    R6,
}

impl RunEdge {
    pub const ALL: [RunEdge; 6] = [RunEdge::R1, RunEdge::R2, RunEdge::R3, RunEdge::R4, RunEdge::R5, RunEdge::R6];
}

impl fmt::Display for RunEdge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

/// What `run_step()` knows about a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
    pub status: RunStatus,
    pub desired: Desired,
    /// Once Ended.
    pub outcome: Option<Outcome>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RunEvent {
    /// R2: a cancel with no active attempt.
    Cancel,
    /// R3: the scheduler places it (with A1).
    Dispatch,
    /// R4 or R6: its current attempt ended. `retryable`: the end's reason
    /// allows a requeue; `requeues`: automatic requeues so far (a contended
    /// workspace's hold never counts); `counted`: whether this requeue
    /// counts toward `MAX_REQUEUES` (M3: a withdrawal, a grant
    /// decline or a per-worker failure with another candidate doesn't).
    AttemptEnded { outcome: Outcome, retryable: bool, requeues: u32, counted: bool },
    /// R5: an owner's retry.
    Retry,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunOn {
    Cancel,
    Dispatch,
    AttemptEnded,
    Retry,
}

impl RunEvent {
    pub fn on(&self) -> RunOn {
        match self {
            RunEvent::Cancel => RunOn::Cancel,
            RunEvent::Dispatch => RunOn::Dispatch,
            RunEvent::AttemptEnded { .. } => RunOn::AttemptEnded,
            RunEvent::Retry => RunOn::Retry,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunGuard {
    Always,
    DesiredRun,
    Requeue,
    NoRequeue,
    RetryableOutcome,
}

impl RunGuard {
    pub const ALL: [RunGuard; 5] = [RunGuard::Always, RunGuard::DesiredRun, RunGuard::Requeue, RunGuard::NoRequeue, RunGuard::RetryableOutcome];

    /// What the guard means, in a sentence.
    pub fn definition(self) -> &'static str {
        match self {
            RunGuard::Always => "Always: nothing beyond the caller's checks.",
            RunGuard::DesiredRun => "`desired = run`.",
            RunGuard::Requeue => "The `attempt_ended` says `not_started`, retryable, and uncounted or with fewer than `MAX_REQUEUES` requeues so far, and `desired = run`.",
            RunGuard::NoRequeue => "An `attempt_ended` that `requeue` doesn't take.",
            RunGuard::RetryableOutcome => "The run ended `failed`, `lost`, `not_started` or `superseded`.",
        }
    }

    pub fn passes(self, r: &Run, e: &RunEvent) -> bool {
        // An uncounted requeue passes whatever the count.
        let requeue = matches!(*e, RunEvent::AttemptEnded { outcome: Outcome::NotStarted, retryable: true, requeues, counted } if !counted || requeues < MAX_REQUEUES)
            && r.desired == Desired::Run;
        match self {
            RunGuard::Always => true,
            RunGuard::DesiredRun => r.desired == Desired::Run,
            RunGuard::Requeue => requeue,
            RunGuard::NoRequeue => matches!(e, RunEvent::AttemptEnded { .. }) && !requeue,
            RunGuard::RetryableOutcome => matches!(r.outcome, Some(Outcome::Failed | Outcome::Lost | Outcome::NotStarted | Outcome::Superseded)),
        }
    }
}

/// Where a run edge goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunTarget {
    /// To this status; the outcome is cleared.
    Status(RunStatus),
    /// Ended with this outcome.
    EndedAs(Outcome),
    /// Ended with the attempt's outcome (R6).
    EndedAsAttempt,
}

#[derive(Clone, Copy, Debug)]
pub struct RunRow {
    pub edge: RunEdge,
    pub from: &'static [RunStatus],
    pub on: &'static [(RunOn, Actor)],
    pub guard: RunGuard,
    pub to: RunTarget,
}

/// The statuses of a run with a live attempt.
const LIVE: &[RunStatus] = &[
    RunStatus::Placing,
    RunStatus::Starting,
    RunStatus::Running,
    RunStatus::Waiting,
    RunStatus::Suspended,
    RunStatus::Waking,
    RunStatus::Finishing,
    RunStatus::Uncertain,
    RunStatus::Stopping,
];

/// The run's edges, in order. R1 makes the run: [`run_begin`].
pub const RUN_EDGES: &[RunRow] = &[
    RunRow {
        edge: RunEdge::R2,
        from: &[RunStatus::Queued],
        on: &[(RunOn::Cancel, Owner), (RunOn::Cancel, Controller)],
        guard: RunGuard::Always,
        to: RunTarget::EndedAs(Outcome::Canceled),
    },
    RunRow { edge: RunEdge::R3, from: &[RunStatus::Queued], on: &[(RunOn::Dispatch, Actor::Scheduler)], guard: RunGuard::DesiredRun, to: RunTarget::Status(RunStatus::Placing) },
    RunRow { edge: RunEdge::R4, from: LIVE, on: &[(RunOn::AttemptEnded, Control)], guard: RunGuard::Requeue, to: RunTarget::Status(RunStatus::Queued) },
    RunRow { edge: RunEdge::R5, from: &[RunStatus::Ended], on: &[(RunOn::Retry, Owner)], guard: RunGuard::RetryableOutcome, to: RunTarget::Status(RunStatus::Queued) },
    RunRow { edge: RunEdge::R6, from: LIVE, on: &[(RunOn::AttemptEnded, Control)], guard: RunGuard::NoRequeue, to: RunTarget::EndedAsAttempt },
];

/// An accepted run transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunStep {
    pub edge: RunEdge,
    pub to: RunStatus,
    /// Set when it ends the run; none clears it.
    pub outcome: Option<Outcome>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunRefused {
    pub reason: Refusal,
    pub status: RunStatus,
    pub on: RunOn,
    pub actor: Actor,
    pub edges: Vec<RunEdge>,
}

impl fmt::Display for RunRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let edges = self.edges.iter().map(RunEdge::to_string).collect::<Vec<_>>().join(", ");
        write!(f, "{}: {} from the {} on a {} run (edges: {edges})", snake(&self.reason), snake(&self.on), snake(&self.actor), snake(&self.status))
    }
}

impl std::error::Error for RunRefused {}

/// R1: the accept transaction makes a run, queued.
pub fn run_begin(actor: Actor) -> Result<RunStep, RunRefused> {
    if actor == Control {
        Ok(RunStep { edge: RunEdge::R1, to: RunStatus::Queued, outcome: None })
    } else {
        Err(RunRefused { reason: Refusal::NoEdge, status: RunStatus::Queued, on: RunOn::Dispatch, actor, edges: vec![RunEdge::R1] })
    }
}

/// The one run edge `event` from `actor` takes from `r`, or why there's none.
pub fn run_step(r: &Run, event: &RunEvent, actor: Actor) -> Result<RunStep, RunRefused> {
    let on = event.on();
    let mut failed = Vec::new();
    let mut passed: Vec<&RunRow> = Vec::new();
    for row in RUN_EDGES.iter().filter(|row| row.from.contains(&r.status) && row.on.contains(&(on, actor))) {
        if row.guard.passes(r, event) {
            passed.push(row);
        } else {
            failed.push(row.edge);
        }
    }
    let refuse = |reason, edges| RunRefused { reason, status: r.status, on, actor, edges };
    match passed.as_slice() {
        [] => Err(refuse(Refusal::NoEdge, failed)),
        [row] => {
            let (to, outcome) = match row.to {
                RunTarget::Status(s) => (s, None),
                RunTarget::EndedAs(o) => (RunStatus::Ended, Some(o)),
                RunTarget::EndedAsAttempt => match *event {
                    RunEvent::AttemptEnded { outcome, .. } => (RunStatus::Ended, Some(outcome)),
                    _ => return Err(refuse(Refusal::NoEdge, vec![row.edge])),
                },
            };
            Ok(RunStep { edge: row.edge, to, outcome })
        }
        many => Err(refuse(Refusal::AmbiguousEdge, many.iter().map(|row| row.edge).collect())),
    }
}

/// The run status a live attempt phase shows; none for Ended.
pub fn status_of(phase: AttemptPhase) -> Option<RunStatus> {
    Some(match phase {
        Offered | Reserved | Preparing => RunStatus::Placing,
        Starting => RunStatus::Starting,
        Running => RunStatus::Running,
        Waiting => RunStatus::Waiting,
        Suspended => RunStatus::Suspended,
        Waking => RunStatus::Waking,
        Finishing => RunStatus::Finishing,
        Unknown | Quarantined => RunStatus::Uncertain,
        Stopping => RunStatus::Stopping,
        Ended => return None,
    })
}

/// A run's derived status, from `desired`, its current attempt's
/// phase, and whether R4 requeued it after that attempt ended.
pub fn run_status(desired: Desired, current: Option<AttemptPhase>, requeued: bool) -> RunStatus {
    match current {
        None if desired == Desired::Run => RunStatus::Queued,
        None => RunStatus::Ended,
        Some(Ended) if requeued => RunStatus::Queued,
        Some(p) => status_of(p).unwrap_or(RunStatus::Ended),
    }
}

#[cfg(test)]
mod tests;
