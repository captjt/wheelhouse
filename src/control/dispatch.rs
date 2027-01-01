//! The dispatcher: every creation surface ends in `submit`, which
//! accepts a run and places it. Placing
//! is A1 (an offer to a worker) or A30 (a basic host the hub drives). The
//! loop (`run`) places what waits and drives what's placed: Prepare once an
//! offer is reserved; admission issues Bind, Activate and Settle as
//! their edges commit. Callers that need a
//! pane back wait with `until_bound` on the run's watch channel, which every
//! commit here notifies; nobody polls under the hub lock.
//!
//! `cancel` ends what an owner or controller asks to.

use anyhow::{Result, anyhow};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Notify, watch};

use super::accept::{self, Accepted, Submission, api_error};
use super::admit::{self, Effects};
use super::agent_tx::{self, SignReceipt, TrackerEnd};
use super::api::{self, OwnerCommand};
use super::normalize::{self, Ctx};
use super::record_outbox::{self, RunEntry};
use super::store::{self as cs, Queue, RunRow};
use crate::clock::Clock;
use crate::execution::binding::Binding;
use crate::execution::codes::{ApiError, ErrorCode, Outcome, ReasonCode};
use crate::execution::ids::{AttemptRef, OfferId, ProviderId, RequestId, Revision, RunId, WorkerId};
use crate::execution::spec::{IsolationMode, Placement, RunRequest, RunSpec, Target, WorkspaceSpec};
use crate::execution::state::{AttemptEnd, AttemptPhase, Desired, QueueReason, RunState, RunStatus};
use crate::execution::transition::{self as tr, Actor, AttemptKind, Edge, Event};
use crate::execution::wire::CapacityNow;
use crate::execution::wire::{self, Command, Lane, Place};
use crate::execution::worker::WorkerState;
use crate::hub::{Core, Shared, Who};
use crate::scheduler::{self, Candidate, Demand, Destination, Plan, Snapshot};
use crate::store::Tx;

/// Who submits a run (not the wire `Principal`, which is a worker or
/// provider). Kept as `exec_runs.principal` and `exec_requests.principal`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Submitter {
    Owner,
    Controller(ControllerKind),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControllerKind {
    Review,
    Build,
}

impl Submitter {
    /// `owner`, `controller:review`, `controller:build`.
    pub fn principal(&self) -> String {
        match self {
            Submitter::Owner => "owner".into(),
            Submitter::Controller(ControllerKind::Review) => "controller:review".into(),
            Submitter::Controller(ControllerKind::Build) => "controller:build".into(),
        }
    }

    fn actor(&self) -> Actor {
        match self {
            Submitter::Owner => Actor::Owner,
            Submitter::Controller(_) => Actor::Controller,
        }
    }
}

/// Where a run came from (`exec_runs.origin`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Api,
    Start,
    Join,
    Review,
    Build,
}

impl Origin {
    pub fn word(self) -> &'static str {
        match self {
            Origin::Api => "api",
            Origin::Start => "start",
            Origin::Join => "join",
            Origin::Review => "review",
            Origin::Build => "build",
        }
    }
}

/// What the agent's pane runs once activated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchInput {
    /// Derived from the spec's agent and prompt, as `wh start` does
    /// (`start::program`, `start::prompt_args`).
    Profile,
    /// A controller's own argv (Review's, Build's: M4).
    Argv(Vec<String>),
}

/// From in-process callers only: the owner API can't set these.
#[derive(Clone, Debug)]
pub struct PolicyInput {
    pub launch: LaunchInput,
    /// The worker pastes the prompt once Ready (`then_deliver`): M2's remote
    /// starts, Review and Build from M4. Nothing sets it in M1.
    pub deliver_after_ready: bool,
    /// `start::SESSION`, `review::session_name()`, Build's.
    pub session_label: String,
    pub place: Place,
    /// A fixed pane label (Build's `t.label(role)`); else the docket's.
    pub label: Option<String>,
    /// Inputs copied into `Prepare.inputs` (M4).
    pub inputs: Vec<wire::InputRef>,
    /// Results watched by the worker and admitted as `ResultReady` (M4).
    pub results: Vec<crate::execution::spec::ResultSpec>,
    /// Protocol minor-1 features required on the worker (M4).
    pub features: BTreeSet<String>,
    /// Extra environment variables unset on `Launch` (M4).
    pub unset: Vec<String>,
    /// Extra environment variables set on `Launch` (M4).
    pub env: BTreeMap<String, String>,
    /// Ask the worker to append its own Codex MCP-disabling flags at activation time.
    pub disable_codex_mcp: bool,
}

impl PolicyInput {
    /// `wh start`'s, and the owner API's: the profile's argv, in a tab of
    /// the `wheelhouse` session, named after the docket.
    pub fn start() -> Self {
        PolicyInput {
            launch: LaunchInput::Profile,
            deliver_after_ready: false,
            session_label: crate::start::SESSION.into(),
            place: Place::Tab,
            label: None,
            inputs: Vec::new(),
            results: Vec::new(),
            features: BTreeSet::new(),
            unset: Vec::new(),
            env: BTreeMap::new(),
            disable_codex_mcp: false,
        }
    }
}

/// What `until_bound` saw.
#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)] // Made once per wait.
pub enum Bound {
    /// The attempt runs, in this pane.
    Running { binding: Binding, created: crate::runtime::Created },
    /// The run ended (no attempt is coming).
    Ended(AttemptEnd),
    /// It may be running: the runtime's answer isn't known, or the attempt
    /// went where a person must decide (Unknown, Quarantined).
    Unknown { reason: ReasonCode },
    /// The timeout passed first.
    Waiting { status: RunStatus, queue: Option<QueueReason> },
}

/// The dispatcher's memory in the hub (`Core::runs`), for this boot.
#[derive(Default)]
pub struct Runs {
    /// The embedded worker, once `control::embedded::install` enrolled it.
    /// Without one, starts take the legacy path (as the hub ran before M1).
    pub worker: Option<crate::worker::Worker>,
    /// The booted worker's partition, from `worker::boot` on, before the
    /// tracker loads: what it holds for another control plane is never
    /// the tracker's, even before `install` sets `worker`.
    pub partition: Option<crate::worker::Partition>,
    /// Wakes the dispatcher's loop.
    pub wake: Arc<Notify>,
    /// New commands in the outbox: wakes every link's waiting exchange (the
    /// embedded one and the remote workers', `notify_waiters`).
    pub outbox: Arc<Notify>,
    /// A run's watch: its count of changes, for `until_bound`.
    watches: HashMap<RunId, watch::Sender<u64>>,
    /// Basic attempts placed (A30) whose create hasn't run yet.
    basic: Vec<AttemptRef>,
    /// Why a basic create made nothing, for its caller's answer.
    why: HashMap<RunId, String>,
    /// Dockets a run is held for (pen away, or otherwise unwritable), with
    /// the hold's code and when it was added (`Clock::mono_ms`): it lasts
    /// across passes until a `docket` event for it or 60 s, and the plan
    /// leaves their runs out. A change on one wakes the loop.
    held: BTreeMap<String, (ReasonCode, u64)>,
    /// What fairness remembers between passes: memory only.
    pub fair: scheduler::Fair,
    /// When each flow in `fair.served` last placed a run (`Clock::mono_ms`):
    /// a flow with nothing queued is forgotten an hour after it.
    fair_at: BTreeMap<scheduler::FlowKey, u64>,
    /// Passes run this boot.
    pub pass: u64,
    /// When each pending Offer was committed this boot: `(mono_ms, worker_exchange_seq)`
    /// on the hub's clock, for early withdrawal of unanswered offers.
    offer_queued: HashMap<AttemptRef, (u64, u64)>,
    /// When each `Waking` sandbox attempt was first observed waking (`Clock::mono_ms`),
    /// so stalled wakes move to `Unknown` past `execution.sandbox_start_after` on a monotonic clock.
    waking_since: HashMap<AttemptRef, u64>,
    /// Workers that lost an unacked Offer to early withdrawal, keyed by their `exchange_seq`
    /// at withdrawal: treated as unreachable by the scheduler until they exchange
    /// again so withdrawn offers never bounce to another silent worker.
    silent_until_exchange: HashMap<WorkerId, u64>,
    /// Providers that lost an unacked ReserveCapacity to `execution.offer_unacked_after`, keyed by their
    /// `provider_exchange_seq` at withdrawal.
    provider_silent_until_exchange: HashMap<ProviderId, u64>,
    /// For a test: how long since each worker's last exchange, in place of
    /// `worker_api::Links`' own clock (until it reads the `Clock`).
    #[cfg(test)]
    pub(crate) since: BTreeMap<WorkerId, u64>,
    /// For a test: runs placed synchronously via `requeued`'s fast path.
    #[cfg(test)]
    pub(crate) fast_path_runs: BTreeSet<RunId>,
    /// The embedded worker's link registered on this boot: until it has,
    /// starts take the legacy path.
    linked: bool,
    /// Basic creates whose outcome was unknown (A31u): their route answers
    /// as M0 did (502), even once the pane turned up and joined (A31a).
    uncertain: std::collections::HashSet<RunId>,
    /// The basic attempts the last boot left were settled: once per
    /// process, even when the loop is started again.
    recovered: bool,
    /// Dockets a share is under way for: a second share of one waits
    /// its turn by refusing.
    pub sharing: BTreeSet<String>,
}

impl Runs {
    /// Whether the embedded worker's link has registered on this boot.
    pub fn linked(&self) -> bool {
        self.linked
    }

    pub(crate) fn set_linked(&mut self) {
        self.linked = true;
    }

    /// For a test: a new boot's window before the link registers.
    #[cfg(test)]
    pub(crate) fn unlink(&mut self) {
        self.linked = false;
    }

    /// For a test: a new boot, whose boot step hasn't run yet.
    #[cfg(test)]
    pub(crate) fn reboot(&mut self) {
        self.recovered = false;
    }

    /// The embedded worker's ID, once there's one.
    pub fn embedded(&self) -> Option<WorkerId> {
        self.worker.as_ref().map(|w| w.worker)
    }

    /// A run changed: whoever waits on it looks again.
    pub fn changed(&mut self, run: RunId) {
        if let Some(tx) = self.watches.get(&run) {
            if tx.receiver_count() == 0 {
                self.watches.remove(&run);
            } else {
                tx.send_modify(|n| *n += 1);
            }
        }
    }

    pub(crate) fn watch(&mut self, run: RunId) -> watch::Receiver<u64> {
        self.watches.entry(run).or_insert_with(|| watch::Sender::new(0)).subscribe()
    }

    pub(crate) fn clear_offer_queued(&mut self, me: AttemptRef) {
        self.offer_queued.remove(&me);
    }

    #[cfg(test)]
    pub(crate) fn has_offer_queued(&self, me: AttemptRef) -> bool {
        self.offer_queued.contains_key(&me)
    }

    /// Wake the loop: something may be placed, or driven.
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// The dockets a run is held for now, with each hold's code.
    pub fn held(&self) -> BTreeMap<String, ReasonCode> {
        self.held.iter().map(|(d, (c, _))| (d.clone(), *c)).collect()
    }

    /// `Fair.served` keeps only flows with queued runs, or that placed a run
    /// in the last hour: it doesn't grow with every project ever seen.
    pub fn prune_fair(&mut self, queued: &BTreeSet<scheduler::FlowKey>, now_ms: u64) {
        let fair_at = &self.fair_at;
        self.fair.served.retain(|flow, _| queued.contains(flow) || fair_at.get(flow).is_some_and(|at| now_ms.saturating_sub(*at) < FAIR_FOR_MS));
        let served = &self.fair.served;
        self.fair_at.retain(|flow, _| served.contains_key(flow));
    }

    /// A `docket` event for a held docket: its runs are planned again.
    pub fn unhold(&mut self, docket: &str) -> bool {
        self.held.remove(docket).is_some()
    }

    /// Why the basic create of `run` made nothing, said once.
    pub fn take_why(&mut self, run: RunId) -> Option<String> {
        self.why.remove(&run)
    }

    pub(crate) fn set_why(&mut self, run: RunId, why: String) {
        self.why.insert(run, why);
    }

    pub(crate) fn set_uncertain(&mut self, run: RunId) {
        self.uncertain.insert(run);
    }

    /// Whether a route waits on `run` now (`until_bound`'s watch).
    pub(crate) fn awaited(&self, run: RunId) -> bool {
        self.watches.get(&run).is_some_and(|tx| tx.receiver_count() > 0)
    }

    /// `set_why`, only while a route waits to say it (R2-8): a run started
    /// through the API, or one whose route already answered, keeps nothing.
    pub(crate) fn why_for_route(&mut self, run: RunId, why: String) {
        if self.awaited(run) {
            self.set_why(run, why);
        }
    }

    /// `set_uncertain`, only while a route waits to answer it (R2-8).
    pub(crate) fn uncertain_for_route(&mut self, run: RunId) {
        if self.awaited(run) {
            self.set_uncertain(run);
        }
    }

    /// What's kept for a route of a run that ended, with no route waiting
    /// on it any more, goes (R2-8).
    fn prune(&mut self, c: &rusqlite::Connection) {
        let mut kept: Vec<RunId> = self.why.keys().chain(self.uncertain.iter()).copied().collect();
        kept.sort();
        kept.dedup();
        for run in kept {
            let ended = cs::run(c, run).ok().flatten().is_none_or(|r| r.status == RunStatus::Ended);
            if ended && !self.awaited(run) {
                self.why.remove(&run);
                self.uncertain.remove(&run);
            }
        }
        self.offer_queued.retain(|me, _| cs::attempt(c, *me).ok().flatten().is_some_and(|a| a.phase == AttemptPhase::Offered));
    }

    /// Whether the basic create of `run` had an unknown outcome, said once.
    pub fn take_uncertain(&mut self, run: RunId) -> bool {
        self.uncertain.remove(&run)
    }

    pub(crate) fn push_basic(&mut self, a: AttemptRef) {
        self.basic.push(a);
        self.wake();
    }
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

fn unavailable(what: &str, e: &anyhow::Error) -> ApiError {
    let mut api = api_error(ErrorCode::Unavailable, format!("Wheelhouse couldn't {what}. Try again."));
    say!("runs: couldn't {what} ({}): {e:#}", api.correlation);
    api.retry_after_ms = Some(1000);
    api
}

// ---- submit ------------------------------------------------------------------------

/// Every creation surface ends here: the request checked and normalized
/// (outside the hub lock), accepted, then placed.
/// Returns once the run is durable; never waits on a runtime.
#[allow(clippy::result_large_err)] // The API's own error body.
pub fn submit(shared: &Shared, by: &Submitter, req: RunRequest, origin: Origin, policy: PolicyInput) -> Result<Accepted, ApiError> {
    if req.v != crate::execution::spec::SPEC_VERSION {
        return Err(api_error(ErrorCode::UnsupportedVersion, format!("This hub knows run requests of version 1, not {}.", req.v)));
    }
    if !req.requires.is_empty() {
        let names: Vec<&str> = req.requires.iter().map(String::as_str).collect();
        return Err(api_error(ErrorCode::UnsupportedFeature, format!("This hub doesn't know {}: it has no feature beyond v1.", names.join(", "))));
    }
    // A replay of a request accepted before M3 digests under the rules it
    // was accepted with.
    let (worker, rules) = {
        let core = shared.lock();
        (core.runs.embedded(), normalize::rules_for(core.store.conn(), &by.principal(), req.request_id))
    };
    let spec = normalize::spec_under(req.spec, &Ctx::here(worker), rules)?;
    submit_spec(shared, by, req.request_id, spec, req.supersede, origin, policy, &BTreeMap::new())
}

/// `submit` for a spec already normalized (the legacy start route
/// normalizes its own body). `hosts`: the basic hosts' Rex `host_id`s, as
/// `rex hosts list` gave them.
#[allow(clippy::result_large_err, clippy::too_many_arguments)]
pub fn submit_spec(
    shared: &Shared,
    by: &Submitter,
    request: RequestId,
    spec: RunSpec,
    supersede: Option<RunId>,
    origin: Origin,
    policy: PolicyInput,
    hosts: &BTreeMap<String, String>,
) -> Result<Accepted, ApiError> {
    let now = shared.lock().clock.mono_ms();
    normalize::refresh_checkouts(now);
    // Run admission's limits, after normalization,
    // off the hub lock. A replay passes.
    crate::control::admission::admit(shared, &by.principal(), request, &spec)?;
    submit_in(&mut shared.lock(), by, request, spec, supersede, origin, policy, hosts)
}

/// `submit_spec` under the hub lock the caller holds.
#[allow(clippy::result_large_err, clippy::too_many_arguments)]
pub fn submit_in(
    core: &mut Core,
    by: &Submitter,
    request: RequestId,
    spec: RunSpec,
    supersede: Option<RunId>,
    origin: Origin,
    policy: PolicyInput,
    hosts: &BTreeMap<String, String>,
) -> Result<Accepted, ApiError> {
    #[cfg(test)]
    tests::SUBMITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // A replay of a request already accepted gets its first answer (or its
    // conflict) from accept, whatever has changed since.
    let principal = by.principal();
    let seen: bool = core
        .store
        .conn()
        .query_row("SELECT EXISTS (SELECT 1 FROM exec_requests WHERE principal = ?1 AND request_id = ?2)", params![principal, request.hex()], |r| r.get(0))
        .map_err(|e| unavailable("read its requests", &e.into()))?;
    if seen {
        let sub = Submission { principal, request_id: request, spec, supersede, origin: origin.word().into(), policy: cs::Policy::default() };
        let acc = accept::submit_in(core, &sub)?;
        core.runs.changed(acc.run);
        return Ok(acc);
    }
    // A shared docket stays outside the run model.
    if let Target::Docket { docket } = &spec.target
        && core.team.as_ref().is_some_and(|t| t.shares(docket) || t.aliases.contains_key(docket))
    {
        let mut api = api_error(ErrorCode::InvalidSpec, "Shared dockets can't take runs yet.");
        api.docket = Some(docket.clone());
        return Err(api);
    }
    let mut snap = snapshot(core.store.conn()).map_err(|e| unavailable("read its workers", &e))?;
    snap.hosts = hosts.clone();
    match scheduler::check(&snap, &spec) {
        Ok(()) => {}
        Err(scheduler::Refusal::Invalid(m)) => return Err(api_error(ErrorCode::InvalidSpec, m)),
        Err(scheduler::Refusal::RuntimeEnrolled(m)) => return Err(api_error(ErrorCode::RuntimeEnrolled, m)),
    }
    let effective = effective(&spec, &policy, hosts)?;
    // R1's M3 columns: the project key and the submitting endpoint's
    // worker, `Ctx::here`'s.
    let here = core.runs.embedded().or_else(|| cs::embedded_worker(core.store.conn()).ok().flatten());
    let placing = accept::Placing { project: Some(normalize::project(&spec, &normalize::checkouts())), origin_worker: here };
    let sub = Submission { principal: by.principal(), request_id: request, spec, supersede, origin: origin.word().into(), policy: effective };
    let acc = accept::submit_with(core, &sub, &placing)?;
    if acc.replayed {
        core.runs.changed(acc.run);
        core.runs.wake();
    } else {
        requeued(core, acc.run);
    }
    Ok(acc)
}

/// A run was queued (R1, R5): placed now, in its own commit, when no other
/// run waits (the fast path); otherwise the next pass places it in
/// its turn, and no start skips the queue.
pub fn requeued(core: &mut Core, run: RunId) {
    core.runs.changed(run);
    // Before the embedded link registers, the first pass places it.
    let ready = core.runs.worker.is_none() || core.runs.linked;
    match alone(core, run).map(|a| a && ready) {
        Ok(true) => {
            if let Err(e) = place(core, run) {
                // The run is durable: the loop places it again.
                say!("runs: placing {} failed, and it's tried again: {e:#}", run.short());
            } else {
                #[cfg(test)]
                if cs::run(core.store.conn(), run).ok().flatten().is_some_and(|r| r.status == RunStatus::Placing) {
                    core.runs.fast_path_runs.insert(run);
                }
            }
        }
        Ok(false) => {}
        Err(e) => say!("runs: reading the queue: {e:#}"),
    }
    core.runs.wake();
}

/// Whether `run` is the only queued run with `desired = run`, leaving out
/// the runs on held dockets (they aren't planned).
fn alone(core: &Core, run: RunId) -> Result<bool> {
    let mut st = core.store.conn().prepare("SELECT docket FROM exec_runs WHERE status = 'queued' AND desired = 'run' AND run_id <> ?1")?;
    let others = st.query_map([run.hex()], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(others.iter().all(|d| core.runs.held.contains_key(d)))
}

/// The effective policy `exec_runs.policy` keeps: the caller's
/// input, plus the folder as the record shows it and, for a dispatched
/// run, the Launch its wrapper execs (A10): the argv as `start` derives it,
/// the other runtime's pane variables unset, and no PATH (the worker adds
/// its own).
#[allow(clippy::result_large_err)]
fn effective(spec: &RunSpec, p: &PolicyInput, hosts: &BTreeMap<String, String>) -> Result<cs::Policy, ApiError> {
    let (shown, cwd) = match (&spec.workspace, &spec.placement) {
        (WorkspaceSpec::Folder { path }, Placement::Basic { host }) => (format!("{}:{path}", host.strip_prefix("rex:").unwrap_or(host)), path.clone()),
        (WorkspaceSpec::Folder { path }, _) => (crate::paths::tilde(path), path.clone()),
        (WorkspaceSpec::Git { repo, .. }, _) => (repo.clone(), String::new()),
    };
    let launch = match &spec.placement {
        Placement::Basic { .. } => None,
        _ => {
            let argv = match &p.launch {
                LaunchInput::Argv(v) => v.clone(),
                LaunchInput::Profile => {
                    let (bin, app) = crate::start::program(&cs::word(&spec.agent.app)).map_err(|e| api_error(ErrorCode::InvalidSpec, format!("{e:#}.")))?;
                    let mut v = vec![bin.to_string()];
                    if let Some(pr) = spec.prompt.as_ref().filter(|pr| !pr.text.is_empty()) {
                        v.extend(crate::start::prompt_args(app, &pr.text));
                    }
                    v
                }
            };
            let mut unset: Vec<String> = crate::start::REX_UNSET.iter().map(|s| s.to_string()).collect();
            for u in &p.unset {
                if !unset.contains(u) {
                    unset.push(u.clone());
                }
            }
            Some(wire::Launch { argv, env: p.env.clone(), unset, cwd, then_deliver: None, token: false, disable_codex_mcp: p.disable_codex_mcp })
        }
    };
    let mut rest = serde_json::Map::new();
    rest.insert("place".into(), serde_json::to_value(&p.place).unwrap_or(Value::Null));
    if p.deliver_after_ready {
        rest.insert("deliver_after_ready".into(), Value::Bool(true));
    }
    if !p.inputs.is_empty() {
        rest.insert("inputs".into(), serde_json::to_value(&p.inputs).unwrap_or(Value::Null));
    }
    if !p.results.is_empty() {
        rest.insert("results".into(), serde_json::to_value(&p.results).unwrap_or(Value::Null));
    }
    if !p.features.is_empty() {
        rest.insert("features".into(), serde_json::to_value(&p.features).unwrap_or(Value::Null));
    }
    if let Placement::Basic { host } = &spec.placement
        && let Some(id) = hosts.get(host)
    {
        rest.insert("instance".into(), Value::String(id.clone()));
    }
    Ok(cs::Policy { session_label: p.session_label.clone(), label: p.label.clone(), shown: Some(shown), launch, rest })
}

// ---- the pass's facts -------------------------------------------------------------------

/// What step 1 copies under the hub lock, so nothing in steps 2 to 4 reads
/// memory under it again.
#[derive(Clone)]
pub struct Facts {
    pub clock: Arc<dyn Clock>, // the hub's clock
    pub now_mono_ms: u64,      // clock.mono_ms() at the copy
    pub now: String,           // clock.wall() at the copy, RFC 3339 ms
    pub embedded_linked: bool, // Runs::linked
    /// Per worker, from `worker_api::Links` through `LinkSource` (the
    /// embedded worker's for its report only).
    pub links: BTreeMap<WorkerId, LinkFacts>,
    /// Per provider, from `worker_api::Links` through `LinkSource`.
    pub provider_links: BTreeMap<ProviderId, LinkFacts>,
    /// Dockets a run is held for (pen away, or otherwise unwritable): `Runs::held`.
    pub held: BTreeMap<String, ReasonCode>,
    pub fair: scheduler::Fair, // Runs::fair
    pub pass: u64,
}

#[derive(Clone, Debug, Default)]
pub struct LinkFacts {
    /// From the last exchange, or from this control plane's boot if none since.
    pub since_last_exchange_ms: u64,
    pub minor: u16,
    pub features: BTreeSet<String>,
    /// Its last report; none before its first exchange after a restart.
    pub capacity: Option<CapacityNow>,
    /// An unacked Offer was withdrawn from this worker and it has not exchanged since.
    pub offer_silent: bool,
}

/// How long a hold on a docket lasts with no `docket` event for it.
pub const HELD_FOR_MS: u64 = 60_000;

/// How long `Fair` remembers a flow with nothing queued after it last placed a run.
pub const FAIR_FOR_MS: u64 = 3_600_000;

/// Step 1's copy: the clock, the embedded link, every remote worker's
/// link, the held dockets and `Fair`.
pub fn facts(core: &Core) -> Facts {
    let clock = core.clock.clone();
    let hosts = linked_workers(core.store.conn()).unwrap_or_else(|e| {
        say!("runs: reading the workers: {e:#}");
        Vec::new()
    });
    let links = hosts.into_iter().map(|w| (w, link_facts(core, w))).collect();
    let providers = linked_providers(core.store.conn()).unwrap_or_else(|e| {
        say!("runs: reading the providers: {e:#}");
        Vec::new()
    });
    let provider_links = providers.into_iter().map(|p| (p, provider_link_facts(core, p))).collect();
    Facts {
        now_mono_ms: clock.mono_ms(),
        now: clock.wall(),
        clock,
        embedded_linked: core.runs.linked,
        links,
        provider_links,
        held: core.runs.held(),
        fair: core.runs.fair.clone(),
        pass: core.runs.pass,
    }
}

fn linked_providers(c: &rusqlite::Connection) -> Result<Vec<ProviderId>> {
    let mut st = c.prepare("SELECT provider_id FROM exec_providers WHERE state <> 'revoked'")?;
    let ids = st.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ids.iter().filter_map(|p| ProviderId::parse(p).ok()).collect())
}

fn provider_link_facts(core: &Core, p: ProviderId) -> LinkFacts {
    use crate::control::views::LinkSource;
    let link = LinkSource::provider_link(&core.workers, p);
    let offer_silent = core.runs.provider_silent_until_exchange.get(&p).is_some_and(|&seq| seq == core.workers.provider_exchange_seq(p));
    LinkFacts {
        since_last_exchange_ms: u64::try_from(core.workers.provider_since(p).as_millis()).unwrap_or(u64::MAX),
        minor: link.as_ref().map_or(0, |l| l.minor),
        features: link.map(|l| l.features).unwrap_or_default(),
        capacity: None,
        offer_silent,
    }
}

/// The workers not revoked, this control plane's own included: its
/// register's report (unmanaged agents, disk) comes through `LinkSource`
/// too; its reachability is its link's (`embedded_linked`), not `since`.
fn linked_workers(c: &rusqlite::Connection) -> Result<Vec<WorkerId>> {
    let mut st = c.prepare("SELECT worker_id FROM exec_workers WHERE state <> 'revoked'")?;
    let ids = st.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ids.iter().filter_map(|w| WorkerId::parse(w).ok()).collect())
}

/// One remote worker's link as `Links` knows it now, through
/// `LinkSource`: the time since its last exchange (or this boot) on the
/// hub's clock, its session's minor and features, and its last report.
fn link_facts(core: &Core, w: WorkerId) -> LinkFacts {
    use crate::control::views::LinkSource;
    #[cfg(test)]
    if let Some(ms) = core.runs.since.get(&w) {
        return LinkFacts { since_last_exchange_ms: *ms, ..Default::default() };
    }
    let link = LinkSource::link(&core.workers, w);
    let offer_silent = core.runs.silent_until_exchange.get(&w).is_some_and(|&seq| seq == core.workers.exchange_seq(w));
    LinkFacts {
        since_last_exchange_ms: u64::try_from(core.workers.since(w).as_millis()).unwrap_or(u64::MAX),
        minor: link.as_ref().map_or(0, |l| l.minor),
        features: link.map(|l| l.features).unwrap_or_default(),
        capacity: LinkSource::capacity(&core.workers, w),
        offer_silent,
    }
}

/// What `snapshot_on` reads beside the store: the execution settings, and how
/// long a worker may go without an exchange.
#[derive(Clone, Debug)]
pub struct Settings {
    pub exec: crate::settings::registry::ExecutionSettings,
    pub stale_after_ms: u64,
}

/// The last settings read whole: what a failed read keeps.
static LAST_GOOD: std::sync::Mutex<Option<crate::settings::registry::ExecutionSettings>> = std::sync::Mutex::new(None);

/// The execution settings from a read of the file, kept as the last good
/// ones; or, when the read failed, the last good ones (the defaults when
/// there are none). An `execution.accounts` set but unreadable keeps the
/// last good accounts.
fn settings_or_last(read: Result<Value>, last: &mut Option<crate::settings::registry::ExecutionSettings>) -> crate::settings::registry::ExecutionSettings {
    match read {
        Ok(v) => {
            let mut exec = crate::settings::registry::execution_settings_from(&v);
            let set = v.pointer("/execution/accounts").and_then(Value::as_array).is_some_and(|a| !a.is_empty());
            if set && exec.accounts.is_empty() {
                say!("runs: execution.accounts doesn't read: the last good accounts stand");
                exec.accounts = last.as_ref().map(|l| l.accounts.clone()).unwrap_or_default();
            }
            *last = Some(exec.clone());
            exec
        }
        Err(e) => {
            say!("runs: the settings can't be read ({e:#}): the last good ones stand");
            last.clone().unwrap_or_else(|| crate::settings::registry::execution_settings_from(&serde_json::json!({})))
        }
    }
}

impl Settings {
    /// Settings as they're set now, read from the file: off the hub lock,
    /// once before a pass's step 1 and once before its step 4. A file that
    /// can't be read or parsed keeps the last good settings, and so does an
    /// `execution.accounts` that doesn't read: falling back to the defaults
    /// would place offers with no permits.
    pub fn now() -> Self {
        let stale_after_ms = u64::from(wire::Tuning::default().stale_after_ms);
        #[cfg(test)]
        if let Some(exec) = tests::m3::SETTINGS.with(|s| s.borrow().clone()) {
            return Settings { exec, stale_after_ms };
        }
        let mut last = LAST_GOOD.lock().unwrap_or_else(|e| e.into_inner());
        let exec = settings_or_last(crate::settings::load(), &mut last);
        Settings { exec, stale_after_ms }
    }

    /// The last settings read, with no file read (under the hub lock: the
    /// fast path, the submit's check); the file's when none was read yet.
    pub fn last() -> Self {
        #[cfg(test)]
        if tests::m3::SETTINGS.with(|s| s.borrow().is_some()) {
            return Self::now();
        }
        let had = LAST_GOOD.lock().unwrap_or_else(|e| e.into_inner()).clone();
        match had {
            Some(exec) => Settings { exec, stale_after_ms: u64::from(wire::Tuning::default().stale_after_ms) },
            None => Self::now(),
        }
    }
}

/// Milliseconds from `from` to `to`, both RFC 3339; 0 when either doesn't
/// read, or `to` is earlier.
fn ms_between(from: &str, to: &str) -> u64 {
    match (crate::time::parse(from), crate::time::parse(to)) {
        (Some(a), Some(b)) => u64::try_from((b - a).whole_milliseconds()).unwrap_or(0),
        _ => 0,
    }
}

/// M1's `snapshot`, kept for its callers: the workers and Rex installations
/// as the scheduler sees them, with no link facts (every remote worker
/// unreachable) and the settings as they're set.
pub fn snapshot(c: &rusqlite::Connection) -> Result<Snapshot> {
    let f = Facts {
        clock: Arc::new(crate::clock::SystemClock),
        now_mono_ms: 0,
        now: crate::time::now_ms(),
        embedded_linked: true,
        links: BTreeMap::new(),
        provider_links: BTreeMap::new(),
        held: BTreeMap::new(),
        fair: Default::default(),
        pass: 0,
    };
    snapshot_of(c, &f, &Settings::last())
}

/// A pass's step 2: the snapshot and the demand from one read transaction,
/// on a reader, off the hub lock. A run on a held docket isn't in the
/// demand, nor one whose current attempt hasn't ended.
pub fn snapshot_on(c: &rusqlite::Connection, f: &Facts, s: &Settings) -> Result<(Snapshot, Vec<Demand>)> {
    let mut snap = snapshot_of(c, f, s)?;
    let demand = demand_of(c, f, s, &mut snap)?;
    Ok((snap, demand))
}

fn snapshot_of(c: &rusqlite::Connection, f: &Facts, s: &Settings) -> Result<Snapshot> {
    let embedded = cs::embedded_worker(c)?;
    let charges = cs::charges(c)?;
    let charge = |class: &str| u32::try_from(charges.get(class).copied().unwrap_or(0)).unwrap_or(u32::MAX);
    let workers = workers_of(c, f, s.stale_after_ms, &charges)?;
    let pools = pools_of(c, f, s.stale_after_ms, &charges)?;
    let host_pools = host_pools_of(c)?;
    let accounts = s
        .exec
        .accounts
        .iter()
        .map(|a| scheduler::Account { name: a.name.clone(), apps: a.apps.clone(), workers: a.workers.clone(), max: a.max, charged: charge(&cs::permit_class(&a.name)) })
        .collect();
    // A revoked worker's Rex stays its while an attempt it ran hasn't ended.
    let mut st = c.prepare(
        "SELECT r.instance, r.worker_id FROM exec_runtimes r JOIN exec_workers w ON w.worker_id = r.worker_id
         WHERE w.state <> 'revoked' OR EXISTS (SELECT 1 FROM exec_attempts a WHERE a.worker_id = w.worker_id AND a.phase <> 'ended')",
    )?;
    let runtimes = st
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .filter_map(|(i, w)| WorkerId::parse(&w).ok().map(|w| (i, w)))
        .collect();
    // Live attempts per project, and the workspace keys they hold (held ones too).
    let active = c
        .prepare(
            "SELECT r.project, COUNT(*) FROM exec_attempts a JOIN exec_runs r ON r.run_id = a.run_id
             WHERE (a.phase <> 'ended' OR a.held = 1) AND r.project IS NOT NULL GROUP BY r.project",
        )?
        .query_map([], |r| Ok((scheduler::ProjectKey(r.get(0)?), r.get::<_, u32>(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let locked = c
        .prepare("SELECT DISTINCT workspace_key FROM exec_attempts WHERE (phase <> 'ended' OR held = 1) AND workspace_key IS NOT NULL AND workspace_key NOT LIKE 'folder:%'")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?;
    let e = &s.exec;
    let tuning = scheduler::Tuning {
        interactive_reserve: e.interactive_reserve,
        max_offers_per_pass: e.max_offers_per_pass,
        max_preparing: e.max_preparing,
        normal_ages_ms: e.normal_ages_ms,
        background_ages_ms: e.background_ages_ms,
        project_max_active: e.project_max_active,
        min_disk_mb: e.min_disk_mb,
        declined_for_ms: e.declined_for_ms,
    };
    Ok(Snapshot { embedded, workers, pools, host_pools, accounts, runtimes, hosts: BTreeMap::new(), active, locked, auto_pools: e.auto_pools.clone(), tuning })
}

/// Every worker not revoked, as a candidate: its grant, capabilities and
/// effective slots from its row, its charges from `charges`, its link from
/// `f` (reachable within `stale_after_ms`; the embedded worker, linked).
fn workers_of(c: &rusqlite::Connection, f: &Facts, stale_after_ms: u64, charges: &BTreeMap<String, u64>) -> Result<Vec<Candidate>> {
    use crate::execution::worker::{Capabilities, Grant, TrustClass};
    let charge = |class: &str| u32::try_from(charges.get(class).copied().unwrap_or(0)).unwrap_or(u32::MAX);
    let preparing: BTreeMap<String, u32> = c
        .prepare("SELECT worker_id, COUNT(*) FROM exec_attempts WHERE phase IN ('offered', 'reserved', 'preparing') AND worker_id IS NOT NULL GROUP BY worker_id")?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut st = c.prepare(
        "SELECT worker_id, kind, label, state, enrollment, revision, grant_json, capabilities, minor FROM exec_workers WHERE state <> 'revoked' AND kind <> 'sandbox' ORDER BY created_at, worker_id",
    )?;
    type Row = (String, String, String, String, u32, i64, String, Option<String>, i64);
    let rows: Vec<Row> =
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut workers = Vec::new();
    for (id, kind, label, state, enrollment, revision, grant, caps, minor) in rows {
        let worker = WorkerId::parse(&id).map_err(|e| anyhow!("{id}: {e}"))?;
        let kind: crate::execution::worker::WorkerKind = cs::parse(&kind)?;
        // A grant that doesn't read allows nothing (it's the owner's to fix).
        let grant: Grant = serde_json::from_str(&grant).unwrap_or(Grant {
            revision: 0,
            projects: Default::default(),
            roles: Default::default(),
            pools: Default::default(),
            max_slots: 1,
            trust: TrustClass::Sandbox,
            labels: Default::default(),
        });
        // Capabilities that don't decode are restrictive (rows 7 to 11 fail),
        // never permissive: said once per worker.
        let caps: Option<Capabilities> = match caps.as_deref().map(serde_json::from_str::<Capabilities>) {
            None => None,
            Some(Ok(k)) => Some(k),
            Some(Err(e)) => {
                if UNREADABLE.lock().unwrap_or_else(|x| x.into_inner()).insert(worker) {
                    say!("runs: {label}'s capabilities don't read ({e}): it takes nothing until it registers again");
                }
                Some(nothing_capable())
            }
        };
        let link = f.links.get(&worker);
        let reachable = match kind {
            crate::execution::worker::WorkerKind::Embedded => f.embedded_linked,
            _ => link.is_some_and(|l| l.since_last_exchange_ms < stale_after_ms && !l.offer_silent),
        };
        let capacity = link.and_then(|l| l.capacity.as_ref());
        let minor = u16::try_from(minor).unwrap_or(0).max(link.map_or(0, |l| l.minor));
        let features = match link.filter(|l| !l.features.is_empty()) {
            Some(l) => l.features.clone(),
            None => caps
                .as_ref()
                .map(|k| k.features.iter().filter(|x| super::worker_api::FEATURES.contains(&x.as_str()) && wire::feature_minor(x) <= minor).cloned().collect())
                .unwrap_or_default(),
        };
        workers.push(Candidate {
            worker,
            label,
            kind,
            state: cs::parse(&state).unwrap_or(WorkerState::Quarantined),
            enrollment,
            revision: u64::try_from(revision).unwrap_or(0),
            reachable,
            slots: scheduler::effective_slots(grant.max_slots, caps.as_ref().map(|k| k.limits.slots)),
            charged: charge(&cs::slot_class(worker)),
            unmanaged: capacity.map_or(0, |c| c.unmanaged_agents),
            preparing: preparing.get(&id).copied().unwrap_or(0),
            disk_free_mb: capacity.map(|c| c.disk_free_mb).filter(|n| *n > 0).or_else(|| caps.as_ref().map(|k| k.limits.disk_free_mb).filter(|n| *n > 0)),
            repos: caps.as_ref().map(|k| k.workspace.repos.clone()).unwrap_or_default(),
            minor,
            features,
            grant,
            caps,
        });
    }
    Ok(workers)
}

/// Workers whose capabilities didn't read, said once.
static UNREADABLE: std::sync::Mutex<BTreeSet<WorkerId>> = std::sync::Mutex::new(BTreeSet::new());

/// Capabilities that allow nothing: what a worker's that don't decode count as.
fn nothing_capable() -> crate::execution::worker::Capabilities {
    use crate::execution::worker::{Capabilities, Limits, ProtocolRange, WorkspaceCaps};
    Capabilities {
        protocol: ProtocolRange { major: wire::PROTOCOL_MAJOR, minor_min: 0, minor_max: 0 },
        features: BTreeSet::new(),
        os: String::new(),
        arch: String::new(),
        runtimes: Vec::new(),
        agents: Vec::new(),
        tools: BTreeSet::new(),
        workspace: WorkspaceCaps { folder: false, modes: BTreeSet::new(), local_clone: false, bundles: false, repos: BTreeSet::new() },
        limits: Limits { slots: u32::MAX, disk_free_mb: 0, max_bundle_mb: 0 },
        ephemeral: false,
    }
}

/// Every provider pool from non-revoked providers, as scheduler `PoolCandidate`s.
fn pools_of(c: &rusqlite::Connection, f: &Facts, stale_after_ms: u64, charges: &BTreeMap<String, u64>) -> Result<Vec<scheduler::PoolCandidate>> {
    use crate::execution::worker::{Grant, TrustClass};
    let charge = |class: &str| u32::try_from(charges.get(class).copied().unwrap_or(0)).unwrap_or(u32::MAX);
    // Count offered/reserved/preparing attempts per provider pool (reading `a.pool`
    // first so `Placement::Auto` offers are tracked, falling back to `Placement::Pool`
    // on `r.spec` for legacy rows written before `exec_attempts.pool`).
    let mut preparing: BTreeMap<(String, String), u32> = BTreeMap::new();
    {
        let mut st = c.prepare(
            "SELECT a.provider_id, a.pool, r.spec FROM exec_attempts a JOIN exec_runs r ON r.run_id = a.run_id
             WHERE a.provider_id IS NOT NULL AND a.phase IN ('offered', 'reserved', 'preparing')",
        )?;
        let rows: Vec<(String, Option<String>, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
        for (pid, pool_col, spec_str) in rows {
            let pool = pool_col.or_else(|| {
                serde_json::from_str::<RunSpec>(&spec_str).ok().and_then(|spec| match spec.placement {
                    Placement::Pool { pool, .. } => Some(pool),
                    _ => None,
                })
            });
            if let Some(pool) = pool {
                *preparing.entry((pid, pool)).or_default() += 1;
            }
        }
    }
    let mut st = c.prepare("SELECT provider_id, label, state, grant_json, pools FROM exec_providers WHERE state <> 'revoked' ORDER BY created_at, provider_id")?;
    let rows: Vec<(String, String, String, String, Option<String>)> =
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for (id, label, state, grant_str, pools_str) in rows {
        let provider = ProviderId::parse(&id).map_err(|e| anyhow!("{id}: {e}"))?;
        let state: WorkerState = cs::parse(&state).unwrap_or(WorkerState::Quarantined);
        let grant: Grant = serde_json::from_str(&grant_str).unwrap_or(Grant {
            revision: 0,
            projects: Default::default(),
            roles: Default::default(),
            pools: Default::default(),
            max_slots: 0,
            trust: TrustClass::Sandbox,
            labels: Default::default(),
        });
        let offers: Vec<wire::PoolOffer> = pools_str.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_default();
        let link = f.provider_links.get(&provider);
        let reachable = link.is_some_and(|l| l.since_last_exchange_ms < stale_after_ms && !l.offer_silent);
        for offer in offers {
            let pool = offer.pool.clone();
            let charged = charge(&cs::pool_class(provider, &pool));
            let prep = preparing.get(&(id.clone(), pool.clone())).copied().unwrap_or(0);
            out.push(scheduler::PoolCandidate { provider, label: label.clone(), pool, state, reachable, grant: grant.clone(), offer, charged, preparing: prep });
        }
    }
    Ok(out)
}

/// The host pools, by name.
fn host_pools_of(c: &rusqlite::Connection) -> Result<BTreeMap<String, scheduler::HostPool>> {
    let mut st = c.prepare("SELECT name, generation, revision, projects, roles FROM exec_pools ORDER BY name")?;
    let host_pools: BTreeMap<String, scheduler::HostPool> = st
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .map(|(name, generation, revision, projects, roles)| {
            let pool = scheduler::HostPool {
                name: name.clone(),
                generation: u64::try_from(generation).unwrap_or(0),
                revision: u64::try_from(revision).unwrap_or(0),
                projects: serde_json::from_str(&projects).unwrap_or_default(),
                roles: serde_json::from_str(&roles).unwrap_or_default(),
            };
            (name, pool)
        })
        .collect();
    Ok(host_pools)
}

/// The workers and host pools as `scheduler::any_other` reads them, with
/// no settings and no link facts (rows 1 and 3 to 11 don't read them): for
/// admission's per-worker permanent failure.
#[allow(dead_code)]
pub fn candidates(c: &rusqlite::Connection) -> Result<(Vec<Candidate>, BTreeMap<String, scheduler::HostPool>)> {
    let f = Facts {
        clock: Arc::new(crate::clock::SystemClock),
        now_mono_ms: 0,
        now: String::new(),
        embedded_linked: true,
        links: BTreeMap::new(),
        provider_links: BTreeMap::new(),
        held: BTreeMap::new(),
        fair: Default::default(),
        pass: 0,
    };
    Ok((workers_of(c, &f, 0, &cs::charges(c)?)?, host_pools_of(c)?))
}

/// Like [`candidates`], also returning provider pools and the effective opted-in
/// `auto_pools` set for `run` so `scheduler::any_other_with_pools` accounts for
/// opted-in provider pools when a host worker permanently declines a run.
#[allow(clippy::type_complexity)]
pub fn candidates_with_pools(
    c: &rusqlite::Connection,
    run: &RunRow,
    spec: &RunSpec,
) -> Result<(Vec<Candidate>, BTreeMap<String, scheduler::HostPool>, Vec<scheduler::PoolCandidate>, BTreeSet<String>)> {
    let f = Facts {
        clock: Arc::new(crate::clock::SystemClock),
        now_mono_ms: 0,
        now: String::new(),
        embedded_linked: true,
        links: BTreeMap::new(),
        provider_links: BTreeMap::new(),
        held: BTreeMap::new(),
        fair: Default::default(),
        pass: 0,
    };
    let charges = cs::charges(c)?;
    let s = Settings::last();
    let auto_pools = match &spec.workspace {
        WorkspaceSpec::Git { repo, .. } => s.exec.repo_auto_pools_for(repo, &run.origin, spec.role.kind).cloned().unwrap_or_else(|| s.exec.auto_pools.clone()),
        _ => s.exec.auto_pools.clone(),
    };
    Ok((workers_of(c, &f, 0, &charges)?, host_pools_of(c)?, pools_of(c, &f, 0, &charges)?, auto_pools))
}

/// Every queued run the plan may take, oldest place first.
/// Each basic run's host's Rex `host_id`, as its accept recorded it
/// (its policy's `instance`), goes into `snap.hosts`, so a Rex enrolled as a
/// worker since then waits `identity_conflict` (one driver per Rex).
fn demand_of(c: &rusqlite::Connection, f: &Facts, s: &Settings, snap: &mut Snapshot) -> Result<Vec<Demand>> {
    let busy: BTreeSet<String> = c
        .prepare(
            "SELECT r.run_id FROM exec_runs r JOIN exec_attempts a ON a.run_id = r.run_id AND a.n = r.current_n
             WHERE r.status = 'queued' AND r.desired = 'run' AND a.phase <> 'ended'",
        )?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?;
    let ids: Vec<String> = c
        .prepare("SELECT run_id FROM exec_runs WHERE status = 'queued' AND desired = 'run' ORDER BY queue_seq, created_at, run_id")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for id in ids.iter().filter(|i| !busy.contains(*i)) {
        let Some(r) = cs::run(c, RunId::parse(id).map_err(|e| anyhow!("{e}"))?)? else { continue };
        if f.held.contains_key(&r.docket) {
            continue;
        }
        let spec = match r.spec() {
            Ok(s) => s,
            Err(e) => {
                say!("runs: {} isn't planned: {e:#}", r.alias());
                continue;
            }
        };
        let project = scheduler::ProjectKey(r.project.clone().unwrap_or_else(|| cs::project_of(&spec)));
        let writer = writer_key(&spec.workspace, r.run_id);
        if let (Placement::Basic { host }, Some(id)) = (&spec.placement, r.policy().rest.get("instance").and_then(Value::as_str)) {
            snap.hosts.insert(host.clone(), id.to_string());
        }
        let since = r.queued_at.clone().unwrap_or_else(|| r.updated_at.clone());
        let (lineage_home, lineage_exclude, lineage_parked, lineage_moving) = lineage_demand_fields(c, writer.as_deref())?;
        let needs = super::results::policy_features(&r.policy());
        let auto_pools = match &spec.workspace {
            WorkspaceSpec::Git { repo, .. } => s.exec.repo_auto_pools_for(repo, &r.origin, spec.role.kind).cloned(),
            _ => None,
        };
        out.push(Demand {
            run: r.run_id,
            revision: r.revision,
            declined: declined(c, &r, &f.now)?,
            project,
            queue_seq: r.queue_seq.unwrap_or(u64::MAX),
            waited_ms: ms_between(&since, &f.now),
            origin: r.origin_worker,
            lineage_home,
            lineage_exclude,
            lineage_parked,
            lineage_moving,
            needs,
            writer_key: writer,
            auto_pools,
            docket: r.docket.clone(),
            spec,
        });
    }
    Ok(out)
}

/// Row 0's facts: the run's attempts a worker declined, or
/// couldn't prepare, with whether it said so for good, from the event it
/// sent (`exec_events`, by its worker and stream).
pub(crate) fn declined(c: &rusqlite::Connection, r: &RunRow, now: &str) -> Result<Vec<scheduler::Declined>> {
    let mut st =
        c.prepare("SELECT n, worker_id, end_reason, ended_at FROM exec_attempts WHERE run_id = ?1 AND phase = 'ended' AND outcome = 'not_started' AND worker_id IS NOT NULL")?;
    let rows = st
        .query_map([r.run_id.hex()], |x| Ok((x.get::<_, u32>(0)?, x.get::<_, String>(1)?, x.get::<_, Option<String>>(2)?, x.get::<_, Option<String>>(3)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::new();
    for (n, worker, reason, ended) in rows {
        let Ok(w) = WorkerId::parse(&worker) else { continue };
        let stream = admit::stream_key(&wire::Stream::Attempt { attempt: AttemptRef { run: r.run_id, n } });
        let bytes: Option<String> = c
            .query_row(
                "SELECT bytes FROM exec_events WHERE principal = ?1 AND stream = ?2 AND disposition = 'admitted'
                   AND (bytes LIKE '%\"type\":\"declined\"%' OR bytes LIKE '%\"type\":\"prepare_failed\"%') ORDER BY seq DESC LIMIT 1",
                params![cs::worker_principal(w), stream],
                |x| x.get(0),
            )
            .optional()?;
        let permanent = match bytes.as_deref().map(serde_json::from_str::<wire::EventBody>) {
            Some(Ok(wire::EventBody::Declined { permanent, .. } | wire::EventBody::PrepareFailed { permanent, .. })) => permanent,
            Some(_) => false,
            None => continue,
        };
        out.push(scheduler::Declined {
            worker: w,
            reason: reason.as_deref().and_then(|x| cs::parse(x).ok()).unwrap_or(ReasonCode::Declined),
            permanent,
            ago_ms: ended.as_deref().map_or(0, |e| ms_between(e, now)),
        });
    }
    Ok(out)
}

// ---- A3w: withdrawing what an unreachable worker holds --------------------------------------

/// A pass's step 1: at the start of each pass, under its lock, an
/// attempt with no Bind ever issued, on a worker that hasn't exchanged for
/// `stale_after + withdraw_after` (or that's draining, quarantined or
/// revoked), is withdrawn (A3w): its allocations released, its pending
/// Offer and Prepare voided, a `ReleaseOffer` queued for when its worker's
/// back, and its run requeued uncounted, keeping its place (or, from
/// Stopping, ended canceled). A pin keeps its offer. The runs it moved.
pub fn withdraw(core: &mut Core, clock: &dyn Clock) -> Result<Vec<RunId>> {
    withdraw_with(core, clock, &Settings::last())
}

/// `withdraw`, with the settings the pass read before its lock.
pub fn withdraw_with(core: &mut Core, clock: &dyn Clock, settings: &Settings) -> Result<Vec<RunId>> {
    let limit = settings.stale_after_ms.saturating_add(settings.exec.withdraw_after_ms);
    let unacked_limit = settings.exec.offer_unacked_after_ms;
    let start_allowance = settings.exec.sandbox_start_after_ms;
    let now_mono = clock.mono_ms();
    let boot_mono = core.workers.boot_ms();
    #[allow(clippy::type_complexity)]
    let rows: Vec<(String, u32, String, String, String, String, String, Option<String>)> = core
        .store
        .conn()
        .prepare(
            "SELECT a.run_id, a.n, a.worker_id, w.kind, w.state, w.label, a.phase, a.provider_id FROM exec_attempts a JOIN exec_workers w ON w.worker_id = a.worker_id
             WHERE a.phase IN ('offered', 'reserved', 'preparing', 'stopping') AND a.kind IN ('remote', 'embedded')
               AND NOT EXISTS (SELECT 1 FROM exec_bindings b WHERE b.run_id = a.run_id AND b.n = a.n)",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut due = Vec::new();
    let mut v18_workers = Vec::new();
    for (run, n, worker, kind, state, label, phase, provider_id) in rows {
        let w = WorkerId::parse(&worker).map_err(|e| anyhow!("{e}"))?;
        let me = AttemptRef { run: RunId::parse(&run).map_err(|e| anyhow!("{e}"))?, n };
        if kind == "sandbox" {
            // A revoked or quarantined sandbox row is gone at once.
            // Otherwise, until the sandbox registers or exchanges after A2 —
            // capped at `execution.sandbox_start_after` (default 600 s) — judge
            // by the provider's link. Once it checks in or the allowance elapses,
            // judge by the sandbox's own link with quiet time counted from the
            // later of its last exchange and the A2 time.
            let sgone = matches!(state.as_str(), "quarantined" | "revoked");
            let reserved_at = core.workers.sandbox_reserved_at(me).unwrap_or(boot_mono);
            let registered = core.workers.sandbox_registered_since(w, reserved_at);
            let in_grace = !registered && now_mono.saturating_sub(reserved_at) < start_allowance;
            let (gone, quiet, gone_state, counted) = if sgone {
                (true, false, state.clone(), false)
            } else if in_grace {
                let p = provider_id.as_deref().and_then(|s| ProviderId::parse(s).ok());
                match p {
                    Some(pid) => {
                        let pstate = cs::provider(core.store.conn(), pid)?.map(|r| r.state).unwrap_or_else(|| "revoked".into());
                        let pgone = matches!(pstate.as_str(), "quarantined" | "revoked");
                        let plf = provider_link_facts(core, pid);
                        (pgone, plf.since_last_exchange_ms >= limit, pstate, false)
                    }
                    None => (false, false, state.clone(), false),
                }
            } else {
                // When the start allowance ran out without the sandbox ever
                // registering/exchanging after A2, count the requeue against
                // `MAX_REQUEUES` so a pool whose pods never start ends the run.
                let squiet = core.workers.sandbox_quiet_ms(w, reserved_at) >= limit;
                let allowance_expired = !registered && squiet;
                (false, squiet, state.clone(), allowance_expired)
            };
            if gone || quiet {
                let (why, reason) = if gone {
                    (format!("which is {gone_state}"), ReasonCode::Withdrawn)
                } else if counted {
                    ("whose sandbox never started".to_string(), ReasonCode::SandboxStartTimeout)
                } else {
                    ("which stopped reporting".to_string(), ReasonCode::Withdrawn)
                };
                due.push((me, w, label, why, counted, reason));
            }
            continue;
        }
        let gone = matches!(state.as_str(), "draining" | "quarantined" | "revoked");
        let lf = link_facts(core, w);
        let quiet = kind != "embedded" && lf.since_last_exchange_ms >= limit;
        if gone || quiet {
            let why = if gone { format!("which is {state}") } else { "which stopped reporting".to_string() };
            due.push((me, w, label, why, false, ReasonCode::Withdrawn));
            continue;
        }
        // Early withdrawal: an attempt still Offered whose Offer row in exec_outbox is still
        // pending, on a remote worker that has not exchanged since it was queued
        // for at least execution.offer_unacked_after (hub monotonic clock).
        if phase == "offered" && kind != "embedded" {
            let pending_offer: bool = core.store.conn().query_row(
                "SELECT EXISTS(SELECT 1 FROM exec_outbox WHERE run_id = ?1 AND n = ?2 AND state = 'pending' AND body LIKE '%\"type\":\"offer\"%')",
                params![run, n],
                |r| r.get(0),
            )?;
            if pending_offer {
                let (queued_mono, queued_seq) = core.runs.offer_queued.get(&me).copied().unwrap_or((boot_mono, 0));
                let age_ms = now_mono.saturating_sub(queued_mono);
                let exchanged_since = core.workers.exchange_seq(w) > queued_seq;
                if !exchanged_since && age_ms >= unacked_limit {
                    due.push((me, w, label, "which didn't answer the offer".to_string(), false, ReasonCode::Withdrawn));
                    v18_workers.push((me, w, queued_seq));
                }
            }
        }
    }
    // Also inspect unbound provider-held offers (`worker_id IS NULL, phase = 'offered'`).
    let prov_rows: Vec<(String, u32, String, String, String)> = core
        .store
        .conn()
        .prepare(
            "SELECT a.run_id, a.n, a.provider_id, p.state, p.label FROM exec_attempts a JOIN exec_providers p ON p.provider_id = a.provider_id
             WHERE a.worker_id IS NULL AND a.phase = 'offered' AND a.provider_id IS NOT NULL",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut prov_due: Vec<(AttemptRef, ProviderId, String, String, ReasonCode)> = Vec::new();
    let mut v18_providers = Vec::new();
    let default_ttl = u64::from(wire::Tuning::default().offer_ttl_ms);
    for (run, n, provider, state, label) in prov_rows {
        let p = ProviderId::parse(&provider).map_err(|e| anyhow!("{e}"))?;
        let me = AttemptRef { run: RunId::parse(&run).map_err(|e| anyhow!("{e}"))?, n };
        let gone = matches!(state.as_str(), "draining" | "quarantined" | "revoked");
        let lf = provider_link_facts(core, p);
        let quiet = lf.since_last_exchange_ms >= limit;
        if gone || quiet {
            let why = if gone { format!("which is {state}") } else { "which stopped reporting".to_string() };
            prov_due.push((me, p, label, why, ReasonCode::Withdrawn));
            continue;
        }
        // `execution.offer_unacked_after` for providers: an unacked ReserveCapacity row on a provider that has not exchanged since.
        let pending_rc: bool = core.store.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM exec_outbox WHERE run_id = ?1 AND n = ?2 AND state = 'pending' AND body LIKE '%\"type\":\"reserve_capacity\"%')",
            params![run, n],
            |r| r.get(0),
        )?;
        if pending_rc {
            let (queued_mono, queued_seq) = core.runs.offer_queued.get(&me).copied().unwrap_or((boot_mono, 0));
            let age_ms = now_mono.saturating_sub(queued_mono);
            let exchanged_since = core.workers.provider_exchange_seq(p) > queued_seq;
            if !exchanged_since && age_ms >= unacked_limit {
                prov_due.push((me, p, label, "which didn't answer the offer".to_string(), ReasonCode::Withdrawn));
                v18_providers.push((me, p, queued_seq));
                continue;
            }
        }
        // The per-offer TTL deadline (A1 time + ttl_ms, renewed on each CapacityQueued; boot as floor).
        let deadline = core.workers.offer_deadline(me).unwrap_or_else(|| boot_mono.saturating_add(default_ttl));
        if now_mono >= deadline {
            prov_due.push((me, p, label, "whose offer expired".to_string(), ReasonCode::OfferExpired));
        }
    }
    let at = clock.wall();
    // Stalled `Waking` sandbox attempts past `execution.sandbox_start_after`:
    // track monotonic wake start on `core.runs.waking_since` so NTP jumps or
    // simulated clocks never spuriously expire wakes; move `Waking -> Unknown`
    // via A22 (`Reconcile(Doubt)`, `SandboxStartTimeout`).
    let waking_due: Vec<AttemptRef> = {
        let mut st = core.store.conn().prepare("SELECT run_id, n FROM exec_attempts WHERE phase = 'waking'")?;
        let active: Vec<AttemptRef> = st
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter_map(|(run, n)| RunId::parse(&run).ok().map(|run| AttemptRef { run, n }))
            .collect();
        let active_set: BTreeSet<AttemptRef> = active.iter().copied().collect();
        core.runs.waking_since.retain(|me, _| active_set.contains(me));
        let mut expired = Vec::new();
        for me in active {
            let since = *core.runs.waking_since.entry(me).or_insert(now_mono);
            if now_mono.saturating_sub(since) >= start_allowance {
                expired.push(me);
            }
        }
        expired
    };
    let sweep_closed = super::providers::has_closed_docket_sandboxes(core.store.conn())?;
    if due.is_empty() && prov_due.is_empty() && waking_due.is_empty() && !sweep_closed {
        return Ok(Vec::new());
    }
    let ((moved, release_providers), _) = core.commit(&[Who::Hub], |tx, s| {
        let mut moved = Vec::new();
        for (me, w, label, why, counted, reason) in &due {
            if withdraw_one(tx, s, *me, *w, label, why, *counted, *reason, &at)? {
                moved.push(*me);
            }
        }
        for (me, p, label, why, reason) in &prov_due {
            if withdraw_provider_one(tx, s, *me, *p, label, why, *reason, &at)? {
                moved.push(*me);
            }
        }
        for &me in &waking_due {
            let (Some(r), Some(a)) = (cs::run(tx.conn(), me.run)?, cs::attempt(tx.conn(), me)?) else { continue };
            if a.phase != AttemptPhase::Waking {
                continue;
            }
            if let Ok(step) = tr::step(&a.attempt(), &Event::Reconcile(tr::Evidence::Doubt), Actor::Observer) {
                admit::apply(tx, s, &r, &a, step, Effects { reason: Some(ReasonCode::SandboxStartTimeout), at: Some(at.clone()), ..Default::default() })?;
                say!("runs: {}.{} stalled waking past sandbox_start_after: moved to unknown", r.alias(), a.n);
                moved.push(me);
            }
        }
        let release_providers = if sweep_closed { super::providers::sweep_closed_docket_sandboxes(tx.conn(), &at)? } else { Vec::new() };
        Ok((moved, release_providers))
    })?;
    for me in &moved {
        core.runs.offer_queued.remove(me);
        core.runs.waking_since.remove(me);
        core.workers.clear_offer_tracking(*me);
        core.runs.changed(me.run);
        for &(vme, w, seq) in &v18_workers {
            if vme == *me {
                core.runs.silent_until_exchange.insert(w, seq);
            }
        }
        for &(vme, p, seq) in &v18_providers {
            if vme == *me {
                core.runs.provider_silent_until_exchange.insert(p, seq);
            }
        }
    }
    if !moved.is_empty() || !release_providers.is_empty() {
        core.runs.outbox.notify_waiters();
        for p in &release_providers {
            core.workers.poke(&cs::provider_principal(*p));
        }
    }
    Ok(moved.into_iter().map(|me| me.run).collect())
}

/// A3w for one provider-held unbound attempt (`worker_id IS NULL, phase = 'offered'`).
#[allow(clippy::too_many_arguments)]
fn withdraw_provider_one(tx: &mut Tx<'_>, s: &mut crate::hub::Signer<'_>, me: AttemptRef, p: ProviderId, label: &str, why: &str, reason: ReasonCode, at: &str) -> Result<bool> {
    let c = tx.conn();
    let (Some(r), Some(a)) = (cs::run(c, me.run)?, cs::attempt(c, me)?) else { return Ok(false) };
    if a.worker_id.is_some() || a.provider_id != Some(p) || a.phase != AttemptPhase::Offered {
        return Ok(false);
    }
    let Ok(step) = tr::step(&a.attempt(), &Event::Withdraw, Actor::Scheduler) else { return Ok(false) };
    if let Some(offer) = a.offer_id {
        let release = Command::ReleaseOffer(wire::ReleaseOffer { offer, attempt: me });
        if rewrite_pending(c, me, &release)? == 0 {
            cs::outbox_push(c, &cs::provider_principal(p), Lane::Run, Some(me), None, release, at)?;
        }
    }
    let end = admit::End { retryable: true, counted: false, ..admit::End::new(Outcome::NotStarted, reason) };
    let fx = Effects { end: Some(end), queue: Some((reason, format!("Waiting · taken back from {label}, {why}"))), at: Some(at.to_string()), ..Default::default() };
    admit::apply(tx, s, &r, &a, step, fx)?;
    say!("runs: {}.{} was taken back from provider {label}, {why}", r.alias(), a.n);
    Ok(true)
}

/// A3w for one attempt, its guards checked again in the transaction.
#[allow(clippy::too_many_arguments)]
fn withdraw_one(tx: &mut Tx<'_>, s: &mut crate::hub::Signer<'_>, me: AttemptRef, w: WorkerId, label: &str, why: &str, counted: bool, reason: ReasonCode, at: &str) -> Result<bool> {
    let c = tx.conn();
    let (Some(r), Some(a)) = (cs::run(c, me.run)?, cs::attempt(c, me)?) else { return Ok(false) };
    if a.worker_id != Some(w) || cs::binding_of(c, me)?.is_some() || !cs::binds_of(c, me)?.is_empty() {
        return Ok(false);
    }
    let stopping = a.phase == AttemptPhase::Stopping;
    // A pin waits for its worker; a canceled run doesn't.
    if !stopping && matches!(r.spec()?.placement, Placement::Pin { worker, .. } if worker == w) {
        return Ok(false);
    }
    let Ok(step) = tr::step(&a.attempt(), &Event::Withdraw, Actor::Scheduler) else { return Ok(false) };
    // A principal's cmd_seq stays contiguous, so a pending Offer or
    // Prepare for it is never voided (the worker's ack, its highest
    // contiguous cmd_seq, would never pass the hole). Each is rewritten in
    // place as its ReleaseOffer, same cmd_seq and command_id, still pending
    // (a reconnecting worker never reserves a dead offer). With
    // none pending (the Offer was acked), one ReleaseOffer is queued.
    if let Some(offer) = a.offer_id {
        let release = Command::ReleaseOffer(wire::ReleaseOffer { offer, attempt: me });
        let rewritten = rewrite_pending(c, me, &release)?;
        if let Some(p) = a.provider_id {
            // A provider-held sandbox attempt sends its ReleaseOffer to `provider:<id>`.
            cs::outbox_push(c, &cs::provider_principal(p), Lane::Run, Some(me), None, release, at)?;
        } else if rewritten == 0 {
            cs::outbox_push(c, &cs::worker_principal(w), Lane::Run, Some(me), None, release, at)?;
        }
    }
    let fx = if stopping {
        let why = a.reason.filter(|r| *r == ReasonCode::CanceledByController).unwrap_or(ReasonCode::CanceledByOwner);
        Effects { end: Some(admit::End::new(Outcome::Canceled, why)), at: Some(at.to_string()), ..Default::default() }
    } else {
        let end = admit::End { retryable: true, counted, ..admit::End::new(Outcome::NotStarted, reason) };
        Effects { end: Some(end), queue: Some((reason, format!("Waiting · taken back from {label}, {why}"))), at: Some(at.to_string()), ..Default::default() }
    };
    admit::apply(tx, s, &r, &a, step, fx)?;
    if a.provider_id.is_some() {
        let keep_volume = tx.state(&r.docket)?.is_some_and(|st| st.is_open());
        let _ = super::providers::release_sandbox_if_idle(tx.conn(), w, keep_volume, at)?;
    }
    say!("runs: {}.{} was taken back from {label}, {why}{}", r.alias(), a.n, if stopping { ", and ended canceled" } else { "" });
    Ok(true)
}

/// An attempt's pending Offer and Prepare rows, rewritten in place as
/// `cmd`, each keeping its principal, `cmd_seq` and `command_id`, still
/// pending, on the run lane. A worker that never got them journals the
/// release and acks past it; one that journaled the Offer already skips the
/// row by its `command_id` (its Register's `Void` verdict lets the offer
/// go). The rows rewritten.
fn rewrite_pending(c: &rusqlite::Connection, me: AttemptRef, cmd: &Command) -> Result<usize> {
    let rows: Vec<(String, i64, String)> = c
        .prepare(
            "SELECT principal, cmd_seq, body FROM exec_outbox WHERE run_id = ?1 AND n = ?2 AND state = 'pending'
               AND (body LIKE '%\"type\":\"offer\"%' OR body LIKE '%\"type\":\"prepare\"%' OR body LIKE '%\"type\":\"reserve_capacity\"%') ORDER BY cmd_seq",
        )?
        .query_map(params![me.run.hex(), me.n], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (principal, seq, body) in &rows {
        let mut wc: wire::WireCommand = serde_json::from_str(body)?;
        wc.body = cmd.clone();
        wc.lane = Lane::Run;
        c.execute(
            "UPDATE exec_outbox SET body = ?3, lane = ?4 WHERE principal = ?1 AND cmd_seq = ?2 AND state = 'pending'",
            params![principal, seq, serde_json::to_string(&wc)?, cs::word(&Lane::Run)],
        )?;
    }
    Ok(rows.len())
}

// ---- reserving: the plan committed (step 4) -------------------------------------------------

/// What `place` and `commit_plan` did for one run.
#[derive(Debug, PartialEq)]
pub enum Placed {
    /// Not queued (any more), or it has an attempt already.
    Nothing,
    /// A1: an offer to a worker.
    Offered(AttemptRef),
    /// A30: a basic attempt, whose create runs after the commit.
    Basic(AttemptRef),
    /// It waits: its pen is away, or its docket otherwise can't be written.
    Held { docket: String, pen: bool },
}

/// What a commit of the plan did.
#[derive(Debug, Default)]
pub struct Committed {
    pub placed: Vec<(RunId, Placed)>,
    /// Waits written (a new code), and the runs held.
    pub waited: Vec<RunId>,
    /// Offers whose recheck failed: nothing written; planned again next pass.
    pub skipped: usize,
    /// Each committed placement's flow and its fairness clock.
    served: Vec<(scheduler::FlowKey, u64)>,
    /// Offered attempts and their target worker, for early-withdrawal tracking on the monotonic clock.
    offered_workers: Vec<(AttemptRef, WorkerId)>,
    /// Offered attempts and their target provider, for the unacknowledged-offer check's exchange count.
    offered_providers: Vec<(AttemptRef, ProviderId)>,
}

/// Why a planned offer isn't committed.
#[derive(Debug)]
enum Recheck {
    /// Its docket can't be written: the pen hold, written as a wait in its own savepoint.
    Hold { docket: String, code: ReasonCode, text: String },
    /// Anything else: nothing is written.
    Skip(&'static str),
}

impl std::fmt::Display for Recheck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Recheck::Hold { text, .. } => f.write_str(text),
            Recheck::Skip(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for Recheck {}

fn skip(why: &'static str) -> anyhow::Error {
    Recheck::Skip(why).into()
}

/// A pass's step 4: every planned offer rechecked and committed (A1, or A30
/// for a basic host), each in its own savepoint, and each wait's reason
/// written when its code changed, in one `Core::commit`. A failed recheck
/// writes nothing (the pen hold excepted, as a wait); a database error
/// stops the commit.
pub fn commit_plan(core: &mut Core, plan: &Plan, snap: &Snapshot, facts: &Facts) -> Result<Committed> {
    let accounts = if plan.offers.is_empty() { Vec::new() } else { Settings::last().exec.accounts };
    commit_plan_with(core, plan, snap, facts, &accounts)
}

/// `commit_plan`, with the accounts as set now (not the plan's),
/// read off the lock before it (and not at all with nothing to offer).
pub fn commit_plan_with(core: &mut Core, plan: &Plan, snap: &Snapshot, facts: &Facts, accounts: &[crate::settings::registry::AccountSetting]) -> Result<Committed> {
    let at = facts.now.clone();
    // Each offer's fairness clock, as the plan counted it from `Fair`'s.
    let base = facts.fair.clock;
    debug_assert_eq!(base + plan.offers.len() as u64, plan.fair.clock, "one tick per offer");
    if !plan.offers.is_empty() {
        crate::fault::point("dispatch.planned");
    }
    let (done, _) = core.commit(&[Who::Hub], |tx, s| {
        let mut out = Committed::default();
        for (j, o) in plan.offers.iter().enumerate() {
            match tx.savepoint(|tx| offer_in(tx, s, o, snap, facts, accounts, &at)) {
                Ok(p) => {
                    if !matches!(p, Placed::Nothing) {
                        out.served.push((o.flow.clone(), base + j as u64 + 1));
                    }
                    match (&p, &o.to) {
                        (Placed::Offered(me), Destination::Worker { worker, .. }) => out.offered_workers.push((*me, *worker)),
                        (Placed::Offered(me), Destination::Pool { provider, .. }) => out.offered_providers.push((*me, *provider)),
                        _ => {}
                    }
                    out.placed.push((o.run, p));
                }
                Err(e) => match e.downcast::<Recheck>() {
                    Ok(Recheck::Hold { docket, code, text }) => {
                        if tx.savepoint(|tx| wait_in(tx, o.run, o.revision, code, &text, &at))? {
                            out.waited.push(o.run);
                        }
                        out.placed.push((o.run, Placed::Held { docket, pen: code == ReasonCode::PenAway }));
                    }
                    Ok(Recheck::Skip(why)) => {
                        say!("runs: {}'s offer wasn't committed ({why}): it's planned again", o.run.short());
                        out.skipped += 1;
                    }
                    // One offer the database refused (a unique index) is skipped:
                    // its savepoint rolled back, and the rest of the pass commits.
                    Err(e) if refused_by_a_constraint(&e) => {
                        say!("runs: {}'s offer wasn't committed (the store refused it: {e:#}): it's planned again", o.run.short());
                        out.skipped += 1;
                    }
                    Err(e) => return Err(e),
                },
            }
        }
        for w in &plan.waits {
            if tx.savepoint(|tx| wait_in(tx, w.run, w.revision, w.code, &w.text, &at))? {
                out.waited.push(w.run);
            }
        }
        Ok(out)
    })?;
    let offer_now = core.clock.mono_ms();
    for &(me, w) in &done.offered_workers {
        let seq = core.workers.exchange_seq(w);
        core.runs.offer_queued.insert(me, (offer_now, seq));
    }
    for &(me, p) in &done.offered_providers {
        let seq = core.workers.provider_exchange_seq(p);
        core.runs.offer_queued.insert(me, (offer_now, seq));
        core.workers.set_offer_deadline(me, wire::Tuning::default().offer_ttl_ms);
    }
    if done.placed.iter().any(|(_, p)| matches!(p, Placed::Offered(_))) {
        crate::fault::point("dispatch.commit");
    }
    Ok(done)
}

/// A wait's reason, written in its own savepoint only when its class
/// changed (the capacity codes are one class) and the run is still at
/// the plan's revision. Whether it was written.
fn wait_in(tx: &mut Tx<'_>, run: RunId, revision: u64, code: ReasonCode, text: &str, at: &str) -> Result<bool> {
    let c = tx.conn();
    let Some(r) = cs::run(c, run)? else { return Ok(false) };
    if r.revision != revision || r.status != RunStatus::Queued || r.desired != Desired::Run || r.queue.as_ref().is_some_and(|q| scheduler::same_wait(q.code, code)) {
        return Ok(false);
    }
    let mut next = r.clone();
    next.queue = Some(Queue { code, text: text.to_string(), since: at.to_string(), stage: Some(scheduler::stage_of(code)) });
    cs::put_run(c, &r, &next, at)?;
    Ok(true)
}

/// A pen hold's words, as the frozen `pen-away.json` fixture checks them.
#[cfg(test)]
pub fn pen_away_text(docket: &str, holder: &str) -> String {
    format!("Waiting · {docket}'s pen is on {holder}: it starts when the pen comes back")
}

/// One planned offer, rechecked (six checks), then committed.
fn offer_in(
    tx: &mut Tx<'_>,
    s: &mut crate::hub::Signer<'_>,
    o: &scheduler::Planned,
    snap: &Snapshot,
    facts: &Facts,
    accounts: &[crate::settings::registry::AccountSetting],
    at: &str,
) -> Result<Placed> {
    let c = tx.conn();
    // 1. The run: queued, wanted, at the plan's revision, with no live attempt.
    let Some(r) = cs::run(c, o.run)? else { return Err(skip("the run is gone")) };
    if r.status != RunStatus::Queued || r.desired != Desired::Run || r.revision != o.revision {
        return Err(skip("the run moved"));
    }
    if let Some(n) = r.current_n
        && cs::attempt(c, AttemptRef { run: o.run, n })?.is_some_and(|a| a.phase != AttemptPhase::Ended)
    {
        return Err(skip("the run has a live attempt"));
    }
    // 2. A1's recheck: a docket this hub can't write holds the run.
    if let Err(e) = s.writable(tx, &r.docket) {
        return Err(Recheck::Hold { docket: r.docket.clone(), code: ReasonCode::DocketNotWritable, text: format!("Waiting · {e}") }.into());
    }
    let c = tx.conn();
    let spec = r.spec()?;
    // R3 (with A1): the run is still wanted.
    tr::run_step(&tr::Run { status: r.status, desired: r.desired, outcome: r.outcome }, &tr::RunEvent::Dispatch, Actor::Scheduler).map_err(|e| anyhow!("{}: {e:?}", r.alias()))?;
    let n: u32 = c.query_row("SELECT COALESCE(MAX(n), 0) + 1 FROM exec_attempts WHERE run_id = ?1", [o.run.hex()], |x| x.get(0))?;
    let me = AttemptRef { run: o.run, n };
    let placement = serde_json::to_string(&o.note)?;
    let (placed, phase) = match &o.to {
        Destination::Worker { worker, kind } => {
            let Some(cand) = snap.workers.iter().find(|x| x.worker == *worker) else { return Err(skip("the worker isn't in the snapshot")) };
            // 3. The worker, and a named host pool, as the snapshot read them.
            let rev: Option<i64> = c.query_row("SELECT revision FROM exec_workers WHERE worker_id = ?1 AND state <> 'revoked'", [worker.hex()], |x| x.get(0)).optional()?;
            if rev != i64::try_from(cand.revision).ok() {
                return Err(skip("the worker changed"));
            }
            if let Placement::Pool { pool, .. } = &spec.placement
                && let Some(hp) = snap.host_pools.get(pool)
            {
                let now: Option<(i64, i64)> = c.query_row("SELECT revision, generation FROM exec_pools WHERE name = ?1", [pool], |x| Ok((x.get(0)?, x.get(1)?))).optional()?;
                if now != Some((hp.revision as i64, hp.generation as i64)) {
                    return Err(skip("the pool changed"));
                }
            }
            // 4. Its slots now, with the same unmanaged agents the plan used.
            if !scheduler::unlimited(cand.slots) {
                let charged = u32::try_from(cs::charged(c, &cs::slot_class(*worker))?).unwrap_or(u32::MAX);
                let unmanaged = facts.links.get(worker).and_then(|l| l.capacity.as_ref()).map_or(0, |x| x.unmanaged_agents);
                let free = cand.slots.saturating_sub(charged.saturating_add(unmanaged));
                if free < o.slots {
                    return Err(skip("its slots filled"));
                }
                let reserve = snap.tuning.interactive_reserve;
                if o.effective != crate::execution::spec::Priority::Interactive && cand.slots > reserve && free - o.slots < reserve {
                    return Err(skip("its last slot is kept for interactive work"));
                }
            }
            // 5. Its permits, from the accounts as they're set now.
            let applying: Vec<&crate::settings::registry::AccountSetting> =
                accounts.iter().filter(|a| a.apps.contains(&spec.agent.app) && (a.workers.contains("*") || a.workers.contains(&cand.label))).collect();
            for a in &applying {
                if cs::charged(c, &cs::permit_class(&a.name))? >= u64::from(a.max) {
                    return Err(skip("an account is at its limit"));
                }
            }
            // 6. A writable lineage's key: free of any attempt not Ended, or held.
            if let Some(k) = writer_key(&spec.workspace, o.run)
                && key_held(c, &k)?
            {
                return Err(skip("its workspace is held by an earlier attempt"));
            }
            // A1: the attempt, its allocations (slot and permits, provisional), its Offer.
            let offer = OfferId(cs::new_id());
            let key = workspace_key(&spec.workspace, *worker, me);
            let begin = tr::begin(*kind);
            cs::insert_attempt(
                c,
                &cs::NewAttempt {
                    run_id: o.run,
                    n,
                    worker_id: *worker,
                    kind: *kind,
                    phase: begin.to,
                    offer_id: Some(offer),
                    workspace_key: Some(&key),
                    placement: Some(&placement),
                    at,
                },
            )?;
            cs::allocate(c, me, &cs::slot_class(*worker), spec.resources.slots, "provisional", at)?;
            for a in &applying {
                cs::allocate(c, me, &cs::permit_class(&a.name), 1, "provisional", at)?;
            }
            let body = Command::Offer(wire::Offer {
                offer,
                attempt: me,
                spec_digest: r.spec_digest.clone(),
                docket: r.docket.clone(),
                role: spec.role.clone(),
                agent: spec.agent.clone(),
                workspace: spec.workspace.clone(),
                workspace_key: crate::execution::workspace::WorkspaceKey(key),
                resources: spec.resources.clone(),
                ttl_ms: wire::Tuning::default().offer_ttl_ms,
            });
            cs::outbox_push(c, &cs::worker_principal(*worker), Lane::Run, Some(me), Some(1), body, at)?;
            (Placed::Offered(me), begin.to)
        }
        Destination::Basic { worker } => {
            // Rechecked: a Rex enrolled as a worker meanwhile has one driver already.
            if let Some(id) = r.policy().rest.get("instance").and_then(Value::as_str)
                && enrolled_runtime(c, id)?
            {
                return Err(skip("its host's Rex is an enrolled worker's"));
            }
            let begin = tr::begin(AttemptKind::Basic);
            cs::insert_attempt(
                c,
                &cs::NewAttempt {
                    run_id: o.run,
                    n,
                    worker_id: *worker,
                    kind: AttemptKind::Basic,
                    phase: begin.to,
                    offer_id: None,
                    workspace_key: None,
                    placement: Some(&placement),
                    at,
                },
            )?;
            (Placed::Basic(me), begin.to)
        }
        Destination::Pool { provider, pool } => {
            let Some(prov) = cs::provider(c, *provider)? else { return Err(skip("the provider is gone")) };
            if prov.state != "active" {
                return Err(skip("the provider is no longer active"));
            }
            let grant: crate::execution::worker::Grant = serde_json::from_str(&prov.grant_json).map_err(|_| skip("the provider's grant doesn't read"))?;
            if !grant.pools.contains(pool) {
                return Err(skip("the provider's grant dropped this pool"));
            }
            let offers: Vec<wire::PoolOffer> = prov.pools.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_default();
            let Some(po) = offers.iter().find(|x| x.pool == *pool) else { return Err(skip("the provider no longer offers this pool")) };
            let pclass = cs::pool_class(*provider, pool);
            if let Some(max) = po.max {
                let charged = u32::try_from(cs::charged(c, &pclass)?).unwrap_or(u32::MAX);
                if charged.saturating_add(o.slots) > max {
                    return Err(skip("the pool reached its limit"));
                }
            }
            let applying: Vec<&crate::settings::registry::AccountSetting> =
                accounts.iter().filter(|a| a.apps.contains(&spec.agent.app) && (a.workers.contains("*") || a.workers.contains(&prov.label))).collect();
            for a in &applying {
                if cs::charged(c, &cs::permit_class(&a.name))? >= u64::from(a.max) {
                    return Err(skip("an account is at its limit"));
                }
            }
            let wkey = writer_key(&spec.workspace, o.run);
            if let Some(k) = &wkey
                && key_held(c, k)?
            {
                return Err(skip("its workspace is held by an earlier attempt"));
            }
            let offer = OfferId(cs::new_id());
            let key = workspace_key(&spec.workspace, WorkerId(provider.0), me);
            let begin = tr::begin(AttemptKind::Remote);
            cs::insert_provider_attempt(
                c,
                &cs::NewProviderAttempt { run_id: o.run, n, provider_id: *provider, pool: Some(pool), offer_id: offer, workspace_key: &key, placement: Some(&placement), at },
            )?;
            cs::allocate(c, me, &pclass, spec.resources.slots, "provisional", at)?;
            for a in &applying {
                cs::allocate(c, me, &cs::permit_class(&a.name), 1, "provisional", at)?;
            }
            let affinity_key = if matches!(spec.workspace, WorkspaceSpec::Git { mode: IsolationMode::Blind, .. }) || po.affinity == crate::execution::worker::Affinity::None {
                format!("run:{}", r.run_id.hex())
            } else if po.affinity == crate::execution::worker::Affinity::Lineage {
                match &spec.workspace {
                    WorkspaceSpec::Git { repo, lineage: Some(lin), .. } if !lin.is_empty() => format!("git:{repo}:writable:{lin}"),
                    _ => r.docket.clone(),
                }
            } else {
                r.docket.clone()
            };
            let body = Command::ReserveCapacity(wire::ReserveCapacity {
                offer,
                attempt: me,
                pool: pool.clone(),
                affinity_key,
                resources: spec.resources.clone(),
                ttl_ms: wire::Tuning::default().offer_ttl_ms,
            });
            cs::outbox_push(c, &cs::provider_principal(*provider), Lane::Run, Some(me), Some(1), body, at)?;
            (Placed::Offered(me), begin.to)
        }
    };
    let mut next = r.clone();
    next.status = tr::status_of(phase).unwrap_or(RunStatus::Placing);
    next.current_n = Some(n);
    next.queue = None;
    next.outcome = None;
    cs::put_run_moved(c, &r, &next, at, true)?;
    Ok(placed)
}

/// The workspace key: `folder:<worker>:<path>`, `git:<repo>:isolated:<run>.<n>`,
/// `git:<repo>:blind:<run>.<n>`, `git:<repo>:writable:<lineage>`.
pub fn workspace_key(w: &WorkspaceSpec, worker: WorkerId, me: AttemptRef) -> String {
    match w {
        WorkspaceSpec::Folder { path } => format!("folder:{worker}:{path}"),
        WorkspaceSpec::Git { repo, mode: IsolationMode::Isolated, .. } => format!("git:{repo}:isolated:{}.{}", me.run.hex(), me.n),
        WorkspaceSpec::Git { repo, mode: IsolationMode::Blind, .. } => format!("git:{repo}:blind:{}.{}", me.run.hex(), me.n),
        WorkspaceSpec::Git { mode: IsolationMode::Writable, .. } => writer_key(w, me.run).unwrap_or_default(),
    }
}

/// A writable workspace's key, `git:<repo>:writable:<lineage>`: one
/// writer at a time holds it, across attempts (`exec_attempts_writer`).
/// None for any other workspace.
pub fn writer_key(w: &WorkspaceSpec, run: RunId) -> Option<String> {
    match w {
        WorkspaceSpec::Git { repo, mode: IsolationMode::Writable, lineage, .. } => Some(format!("git:{repo}:writable:{}", lineage.clone().unwrap_or_else(|| run.hex()))),
        _ => None,
    }
}

/// The worker that holds a writable lineage's workspace: reads
/// `exec_lineages` when a row exists (`state = 'live'`), falling back to the
/// last attempt on its key for rows created before M4.
pub fn lineage_home(c: &rusqlite::Connection, key: &str) -> Result<Option<WorkerId>> {
    if let Some(name) = super::lineages::lineage_from_key(key)
        && let Some(row) = super::lineages::get(c, name)?
    {
        return Ok(if row.state == crate::execution::views::LineageState::Live { row.worker_id } else { None });
    }
    let w: Option<String> = c
        .query_row("SELECT worker_id FROM exec_attempts WHERE workspace_key = ?1 AND worker_id IS NOT NULL ORDER BY created_at DESC, rowid DESC LIMIT 1", [key], |r| r.get(0))
        .optional()?;
    Ok(w.and_then(|w| WorkerId::parse(&w).ok()))
}

/// Scheduler row 11 fields for a writable lineage: `(home, exclude, parked_reason, moving)`.
pub(crate) type LineageDemandFields = (Option<WorkerId>, Option<WorkerId>, Option<ReasonCode>, bool);

pub(crate) fn lineage_demand_fields(c: &rusqlite::Connection, key: Option<&str>) -> Result<LineageDemandFields> {
    let Some(key) = key else { return Ok((None, None, None, false)) };
    if let Some(name) = super::lineages::lineage_from_key(key)
        && let Some(row) = super::lineages::get(c, name)?
    {
        use crate::execution::views::LineageState;
        return Ok(match row.state {
            LineageState::Live => (row.worker_id, None, None, false),
            LineageState::Moving => (None, row.prev_worker, None, true),
            LineageState::Parked => (None, None, Some(row.reason.unwrap_or(ReasonCode::CheckpointIncomplete)), false),
            // An ended lineage is never placed anywhere.
            LineageState::Ended => (None, None, Some(ReasonCode::DocketClosed), false),
        });
    }
    Ok((lineage_home(c, key)?, None, None, false))
}

/// Whether a Rex installation (`host_id`) is an enrolled worker's runtime:
/// a live worker's, or a revoked one's while an attempt it ran hasn't
/// ended, as the snapshot's `runtimes` reads it.
fn enrolled_runtime(c: &rusqlite::Connection, instance: &str) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS (SELECT 1 FROM exec_runtimes r JOIN exec_workers w ON w.worker_id = r.worker_id WHERE r.instance = ?1
           AND (w.state <> 'revoked' OR EXISTS (SELECT 1 FROM exec_attempts a WHERE a.worker_id = w.worker_id AND a.phase <> 'ended')))",
        [instance],
        |r| r.get(0),
    )?)
}

/// Whether an attempt not Ended, or held, holds the key.
fn key_held(c: &rusqlite::Connection, key: &str) -> Result<bool> {
    Ok(c.query_row("SELECT EXISTS (SELECT 1 FROM exec_attempts WHERE workspace_key = ?1 AND (phase <> 'ended' OR held = 1))", [key], |r| r.get(0))?)
}

/// A constraint the database refused (a unique index, a CHECK): one
/// offer's fault, never the pass's.
fn refused_by_a_constraint(e: &anyhow::Error) -> bool {
    e.chain().any(|c| matches!(c.downcast_ref::<rusqlite::Error>(), Some(rusqlite::Error::SqliteFailure(f, _)) if f.code == rusqlite::ErrorCode::ConstraintViolation))
}

/// After a commit of the plan, under the same lock: offers go out, basic
/// creates queue, holds are kept, fairness keeps what committed, and the
/// loop is woken once more if a recheck failed.
fn after_commit(core: &mut Core, done: Committed, facts: &Facts) {
    let now = facts.clock.mono_ms();
    let mut offered = false;
    for (run, placed) in done.placed {
        match placed {
            Placed::Nothing => {}
            Placed::Offered(_) => offered = true,
            Placed::Basic(a) => core.runs.push_basic(a),
            Placed::Held { docket, pen } => {
                let code = if pen { ReasonCode::PenAway } else { ReasonCode::DocketNotWritable };
                core.runs.held.insert(docket, (code, now));
            }
        }
        core.runs.changed(run);
    }
    for run in done.waited {
        core.runs.changed(run);
    }
    // Fairness keeps only what committed: a skipped recheck leaves
    // its flow's previous value, and the clock moves by what was placed.
    for (flow, at) in done.served {
        core.runs.fair.clock = core.runs.fair.clock.max(at);
        core.runs.fair_at.insert(flow.clone(), now);
        core.runs.fair.served.insert(flow, at);
    }
    if offered {
        crate::fault::point("dispatch.committed");
        core.runs.outbox.notify_waiters();
    }
    if done.skipped > 0 {
        core.runs.wake();
    }
}

/// Placing one run, now, under the hub lock: the same snapshot, plan
/// and recheck as a pass, with only this run in the demand (the fast path
/// at submit). A run on a held docket waits for a pass.
pub fn place(core: &mut Core, run: RunId) -> Result<()> {
    let f = facts(core);
    let (snap, demand) = snapshot_on(core.store.conn(), &f, &Settings::last())?;
    let demand: Vec<Demand> = demand.into_iter().filter(|d| d.run == run).collect();
    if demand.is_empty() {
        return Ok(());
    }
    let plan = scheduler::plan(&snap, &demand, &f.fair);
    let done = commit_plan(core, &plan, &snap, &f)?;
    after_commit(core, done, &f);
    Ok(())
}

/// Drive what's placed: a reserved offer is prepared (A2, then Prepare).
/// Admission issues the rest as their edges commit: Bind after
/// Prepared (A5), a second Bind after a definite NotCreated (A8a), the
/// Activate once the wrapper registered (A10, from A7's `registered` or the
/// `Bound` after it), Settle after the tracker's end (A19t). True when a
/// command went into the outbox.
pub fn drive(core: &mut Core) -> Result<bool> {
    let prepared = prepare(core)?;
    let activated = activate_withheld(core)?;
    let auto_move_ms = Settings::last().exec.lineage_auto_move_ms;
    let clock = core.clock.clone();
    let moved = match super::lineages::auto_move(core, clock.as_ref(), auto_move_ms) {
        Ok(n) => n > 0,
        Err(e) => {
            say!("runs: automatic lineage move check failed: {e:#}");
            false
        }
    };
    if prepared || activated || moved {
        // Every waiting exchange looks again, each worker's.
        core.runs.outbox.notify_waiters();
    }
    Ok(prepared || activated || moved)
}

/// R2-7: a registered wrapper whose Activate A10 withheld, its docket held
/// or closed then, gets it once that lifts: on the next pass after it.
fn activate_withheld(core: &mut Core) -> Result<bool> {
    let at = core.clock.wall();
    let (any, _) = core.commit(&[Who::Hub], |tx, s| {
        let c = tx.conn();
        let mut st = c.prepare(
            "SELECT a.run_id, a.n, b.binding_id FROM exec_attempts a
             JOIN exec_runs r ON r.run_id = a.run_id AND r.current_n = a.n
             JOIN exec_bindings b ON b.run_id = a.run_id AND b.n = a.n
             WHERE a.phase = 'starting' AND r.desired = 'run' AND b.state = 'pending'
               AND NOT EXISTS (SELECT 1 FROM exec_activations x WHERE x.binding_id = b.binding_id)",
        )?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?, r.get::<_, String>(2)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
        drop(st);
        let mut any = false;
        for (run, n, binding) in rows {
            let me = AttemptRef { run: RunId::parse(&run).map_err(|e| anyhow!("{e}"))?, n };
            let binding = crate::execution::ids::BindingId::parse(&binding).map_err(|e| anyhow!("{e}"))?;
            if !admit::registered(tx.conn(), me, binding)? {
                continue;
            }
            let (Some(r), Some(a)) = (cs::run(tx.conn(), me.run)?, cs::attempt(tx.conn(), me)?) else { continue };
            let Some(w) = a.worker_id else { continue };
            if admit::activate(tx, s, &r, &a, w, &at)? {
                say!("runs: {}.{}'s wrapper is activated: its docket is open again", r.alias(), a.n);
                any = true;
            }
        }
        Ok(any)
    })?;
    Ok(any)
}

/// What `prepare_choice` decided for one `Reserved` attempt.
enum PrepareChoice {
    /// Ready to queue `Prepare` synchronously inside `prepare()`.
    Ready { source: Option<crate::execution::workspace::CodeSource>, checkpoint: Option<crate::execution::ids::Digest>, lineage_generation: Option<u32> },
    /// Needs an uncached git bundle built off-lock by `prepare_bundles()`.
    NeedBundle {
        repo: String,
        base: Option<crate::execution::ids::GitOid>,
        head: crate::execution::ids::GitOid,
        full: bool,
        checkpoint: Option<crate::execution::ids::Digest>,
        lineage_generation: Option<u32>,
    },
    /// Cannot determine a source commit at all; `prepare_bundles()` ends A3b.
    NoCommit { repo: String },
}

/// Inspect worker capabilities, trust class, previous `RevisionUnavailable`
/// failures, and `exec_lineages` to choose `Prepare.source` and `Prepare.checkpoint`.
fn prepare_choice(c: &rusqlite::Connection, run: &RunRow, me: AttemptRef, worker: WorkerId, spec: &RunSpec) -> Result<PrepareChoice> {
    use crate::execution::views::LineageState;
    use crate::execution::worker::{Capabilities, Grant, TrustClass};
    use crate::execution::workspace::{Checkpoint, CodeSource};

    let WorkspaceSpec::Git { repo, base, head, mode, lineage } = &spec.workspace else {
        return Ok(PrepareChoice::Ready { source: None, checkpoint: None, lineage_generation: None });
    };
    let is_embedded = cs::embedded_worker(c)? == Some(worker);
    let feats = if is_embedded { std::collections::BTreeSet::new() } else { cs::principal_features(c, &cs::worker_principal(worker))? };
    let supports = |f: &str| is_embedded || feats.contains(f);
    let (grant_json, caps_json): (String, Option<String>) = c
        .query_row("SELECT grant_json, capabilities FROM exec_workers WHERE worker_id = ?1", [worker.hex()], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?
        .unwrap_or_else(|| (String::new(), None));
    let trust = serde_json::from_str::<Grant>(&grant_json).map(|g| g.trust).unwrap_or(TrustClass::Sandbox);
    let caps = caps_json.as_deref().and_then(|s| serde_json::from_str::<Capabilities>(s).ok());
    let worker_has_repo = caps.as_ref().is_some_and(|k| k.workspace.repos.contains(repo));
    let prev_rev_unavail: bool = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM exec_attempts WHERE run_id = ?1 AND worker_id = ?2 AND end_reason = 'revision_unavailable')",
        params![run.run_id.hex(), worker.hex()],
        |r| r.get(0),
    )?;

    // Set `Prepare.checkpoint` ONLY while the lineage is `moving`.
    let mut lineage_generation: Option<u32> = None;
    if *mode == IsolationMode::Writable {
        let name = lineage.clone().unwrap_or_else(|| run.run_id.hex());
        if let Some(row) = super::lineages::get(c, &name)? {
            if supports("lineages.v1") {
                lineage_generation = Some(row.generation);
            }
            if row.state == LineageState::Moving
                && let Some(cp_d) = row.checkpoint
            {
                let cp_bytes: Option<Vec<u8>> = c.query_row("SELECT bytes FROM blobs WHERE digest = ?1", [cp_d.hex()], |r| r.get(0)).optional()?;
                let Some(cp_bytes) = cp_bytes else {
                    return Ok(PrepareChoice::NoCommit { repo: repo.clone() });
                };
                let cp: Checkpoint = serde_json::from_slice(&cp_bytes)?;
                let restore_gen = if supports("lineages.v1") || supports("checkpoints.v1") { Some(row.generation) } else { None };
                let want_full = !worker_has_repo || prev_rev_unavail;
                if !want_full {
                    let src = CodeSource::Bundle { digest: cp.bundle.digest.clone(), bytes: cp.bundle.bytes, refs: cp.bundle.refs.clone(), base: Some(cp.bundle.base.clone()) };
                    return Ok(PrepareChoice::Ready { source: Some(src), checkpoint: Some(cp_d), lineage_generation: restore_gen });
                }
                if let Some(src) = super::bundles::cached(c, repo, None, &cp.tip, true)? {
                    return Ok(PrepareChoice::Ready { source: Some(src), checkpoint: Some(cp_d), lineage_generation: restore_gen });
                }
                return Ok(PrepareChoice::NeedBundle { repo: repo.clone(), base: None, head: cp.tip, full: true, checkpoint: Some(cp_d), lineage_generation: restore_gen });
            }
        }
    }

    // Build's checker and pre-reviewers run from the lineage's verified bundle
    // rather than fetching an unpushed head from LocalClone.
    if !prev_rev_unavail
        && let Some(src_val) = run.policy().rest.get("source")
        && let Ok(src) = serde_json::from_value::<CodeSource>(src_val.clone())
    {
        return Ok(PrepareChoice::Ready { source: Some(src), checkpoint: None, lineage_generation });
    }

    // The owner worker with the repo gets LocalClone; otherwise a Bundle.
    // Keep M3 compatibility when a worker has no caps stored yet or has the repo with owner trust.
    if (worker_has_repo || caps.is_none()) && trust == TrustClass::Owner && !prev_rev_unavail {
        return Ok(PrepareChoice::Ready { source: Some(CodeSource::LocalClone { repo: repo.clone() }), checkpoint: None, lineage_generation });
    }
    let _ = me;
    let head_oid = head.clone();
    let full = !worker_has_repo || base.is_none() || prev_rev_unavail;
    let bundle_base = if full { None } else { base.clone() };
    if let Some(src) = super::bundles::cached(c, repo, bundle_base.as_ref(), &head_oid, full)? {
        return Ok(PrepareChoice::Ready { source: Some(src), checkpoint: None, lineage_generation });
    }
    Ok(PrepareChoice::NeedBundle { repo: repo.clone(), base: bundle_base, head: head_oid, full, checkpoint: None, lineage_generation })
}

fn say_prepare_deferred_once(me: AttemptRef, worker: WorkerId, feature: &'static str) {
    type DeferredKey = (AttemptRef, WorkerId, &'static str);
    static SAID: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<DeferredKey>>> = std::sync::OnceLock::new();
    let mut seen = SAID.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if seen.len() > 1024 {
        seen.clear();
    }
    if seen.insert((me, worker, feature)) {
        say!("runs: {me} needs {feature} which {} did not negotiate; Prepare deferred", worker.short());
    }
}

fn prepare_offer_context(has_provider: bool, run: &cs::RunRow, spec: &crate::execution::spec::RunSpec, worker: WorkerId, me: AttemptRef) -> Option<wire::PrepareOffer> {
    if !has_provider {
        return None;
    }
    Some(wire::PrepareOffer {
        docket: run.docket.clone(),
        workspace: spec.workspace.clone(),
        workspace_key: crate::execution::workspace::WorkspaceKey(workspace_key(&spec.workspace, worker, me)),
        agent: spec.agent.app,
        resources: spec.resources.clone(),
    })
}

/// A reserved offer is prepared: Prepare, once. Folder workspaces, `LocalClone`
/// sources, and already-cached bundles are queued here synchronously; uncached
/// bundles are built off the hub lock by [`prepare_bundles`].
fn prepare(core: &mut Core) -> Result<bool> {
    let at = core.clock.wall();
    core.store.write(|tx| {
        let c = tx.conn();
        let mut st = c.prepare(
            "SELECT a.run_id, a.n, a.offer_id, a.worker_id, a.revision, a.provider_id FROM exec_attempts a
             WHERE a.phase = 'reserved' AND a.offer_id IS NOT NULL AND a.worker_id IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM exec_outbox o WHERE o.run_id = a.run_id AND o.n = a.n AND o.body LIKE '%\"type\":\"prepare\"%')",
        )?;
        let rows = st
            .query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, i64>(4)?, r.get::<_, Option<String>>(5)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(st);
        let mut any = false;
        for (run_s, n, offer_s, worker_s, rev, provider_s) in &rows {
            let run_id = RunId::parse(run_s).map_err(|e| anyhow!("{e}"))?;
            let me = AttemptRef { run: run_id, n: *n };
            let w = WorkerId::parse(worker_s).map_err(|e| anyhow!("{e}"))?;
            let Some(run) = cs::run(c, run_id)? else { continue };
            let Ok(spec) = run.spec() else { continue };
            let PrepareChoice::Ready { source, checkpoint, lineage_generation } = prepare_choice(c, &run, me, w, &spec)? else {
                continue;
            };
            let inputs = super::results::policy_inputs(&run.policy());
            let body = Command::Prepare(wire::Prepare {
                offer: OfferId::parse(offer_s).map_err(|e| anyhow!("{e}"))?,
                attempt: me,
                source,
                inputs,
                lease_ms: wire::Tuning::default().prepare_lease_ms,
                checkpoint,
                lineage_generation,
                offer_context: prepare_offer_context(provider_s.is_some(), &run, &spec, w, me),
            });
            match cs::outbox_push(c, &cs::worker_principal(w), Lane::Run, Some(me), Some(*rev as u64), body, &at) {
                Ok(_) => any = true,
                Err(cs::OutboxError::UnsupportedFeature { feature, .. }) => {
                    say_prepare_deferred_once(me, w, feature);
                }
                Err(cs::OutboxError::Db(e)) => return Err(e),
            }
        }
        Ok(any)
    })
}

/// Build uncached git bundles off the hub lock for `Reserved` attempts and queue
/// their `Prepare` commands; when bundle creation fails, end the attempt via
/// A3b (`control::bundles::fail_a3b`).
pub async fn prepare_bundles(shared: &Shared) -> Result<usize> {
    struct Job {
        me: AttemptRef,
        offer: OfferId,
        worker: WorkerId,
        rev: u64,
        inputs: Vec<crate::execution::wire::InputRef>,
        offer_context: Option<wire::PrepareOffer>,
        choice: PrepareChoice,
    }
    let jobs: Vec<Job> = {
        let core = shared.lock();
        let c = core.store.conn();
        let mut st = c.prepare(
            "SELECT a.run_id, a.n, a.offer_id, a.worker_id, a.revision, a.provider_id FROM exec_attempts a
             WHERE a.phase = 'reserved' AND a.offer_id IS NOT NULL AND a.worker_id IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM exec_outbox o WHERE o.run_id = a.run_id AND o.n = a.n AND o.body LIKE '%\"type\":\"prepare\"%')",
        )?;
        let rows = st
            .query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, i64>(4)?, r.get::<_, Option<String>>(5)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut out = Vec::new();
        for (run_s, n, offer_s, worker_s, rev, provider_s) in rows {
            let run_id = RunId::parse(&run_s).map_err(|e| anyhow!("{e}"))?;
            let me = AttemptRef { run: run_id, n };
            let offer = OfferId::parse(&offer_s).map_err(|e| anyhow!("{e}"))?;
            let worker = WorkerId::parse(&worker_s).map_err(|e| anyhow!("{e}"))?;
            let Some(run) = cs::run(c, run_id)? else { continue };
            let Ok(spec) = run.spec() else { continue };
            let choice = prepare_choice(c, &run, me, worker, &spec)?;
            if !matches!(choice, PrepareChoice::Ready { .. }) {
                out.push(Job {
                    me,
                    offer,
                    worker,
                    rev: rev as u64,
                    inputs: super::results::policy_inputs(&run.policy()),
                    offer_context: prepare_offer_context(provider_s.is_some(), &run, &spec, worker, me),
                    choice,
                });
            }
        }
        out
    };
    let mut prepared = 0usize;
    for job in jobs {
        match job.choice {
            PrepareChoice::Ready { .. } => {}
            PrepareChoice::NoCommit { repo } => {
                let _ = super::bundles::fail_a3b(&mut shared.lock(), job.me, &format!("no commit specified to bundle for {repo}"));
            }
            PrepareChoice::NeedBundle { repo, base, head, full, checkpoint, lineage_generation } => match super::bundles::make(shared, &repo, base.as_ref(), &head, full).await {
                Ok(source) => {
                    let pushed = {
                        let mut core = shared.lock();
                        let at = core.clock.wall();
                        let res = core.store.write(|tx| {
                            let c = tx.conn();
                            let Some(a) = cs::attempt(c, job.me)? else { return Ok(false) };
                            if a.phase != AttemptPhase::Reserved || a.worker_id != Some(job.worker) {
                                return Ok(false);
                            }
                            let already: bool = c.query_row(
                                "SELECT EXISTS (SELECT 1 FROM exec_outbox WHERE run_id = ?1 AND n = ?2 AND body LIKE '%\"type\":\"prepare\"%')",
                                params![job.me.run.hex(), job.me.n],
                                |r| r.get(0),
                            )?;
                            if already {
                                return Ok(false);
                            }
                            let body = Command::Prepare(wire::Prepare {
                                offer: job.offer,
                                attempt: job.me,
                                source: Some(source),
                                inputs: job.inputs.clone(),
                                lease_ms: wire::Tuning::default().prepare_lease_ms,
                                checkpoint,
                                lineage_generation,
                                offer_context: job.offer_context.clone(),
                            });
                            match cs::outbox_push(c, &cs::worker_principal(job.worker), Lane::Run, Some(job.me), Some(job.rev), body, &at) {
                                Ok(_) => Ok(true),
                                Err(cs::OutboxError::UnsupportedFeature { feature, .. }) => {
                                    say_prepare_deferred_once(job.me, job.worker, feature);
                                    Ok(false)
                                }
                                Err(cs::OutboxError::Db(e)) => Err(e),
                            }
                        })?;
                        if res {
                            core.runs.outbox.notify_waiters();
                        }
                        res
                    };
                    if pushed {
                        prepared += 1;
                    }
                }
                Err(e) => {
                    let fail_res = super::bundles::fail_a3b(&mut shared.lock(), job.me, &format!("{e:#}"));
                    if let Err(err) = fail_res {
                        say!("runs: A3b for {} failed: {err:#}", job.me);
                    }
                }
            },
        }
    }
    Ok(prepared)
}

/// One pass of the loop: withdraw and copy the facts under the
/// lock; read the snapshot and plan off it; commit the plan and drive what's
/// placed under it again. Returns the basic creates to run, and the dockets
/// a run is held for.
pub(crate) fn pass(shared: &Shared) -> (Vec<AttemptRef>, BTreeSet<String>) {
    // The settings, read before step 1's lock.
    let settings = Settings::now();
    // 1. Withdraw what's stuck, then copy the facts. Nothing is planned
    // until the embedded worker's link has registered on this boot (no
    // queue opens on a half-read budget); what's placed is still driven.
    let (f, readers, ready) = {
        let mut core = shared.lock();
        let ready = core.runs.worker.is_none() || core.runs.linked;
        core.runs.pass += 1;
        let now = core.clock.mono_ms();
        core.runs.held.retain(|_, (_, at)| now.saturating_sub(*at) < HELD_FOR_MS);
        let clock = core.clock.clone();
        if let Err(e) = withdraw_with(&mut core, clock.as_ref(), &settings) {
            say!("runs: withdrawing offers: {e:#}");
        }
        (facts(&core), core.store.readers(), ready)
    };
    // 2. The snapshot and the demand, on a reader (under the lock for a store in memory).
    let planned = ready.then(|| {
        normalize::refresh_checkouts(f.now_mono_ms);
        let read = match readers.read(|c| snapshot_on(c, &f, &settings)) {
            Ok(Some(x)) => Ok(x),
            Ok(None) => snapshot_on(shared.lock().store.conn(), &f, &settings),
            Err(e) => Err(e),
        };
        // 3. The plan, pure.
        read.map(|(snap, demand)| {
            let plan = scheduler::plan(&snap, &demand, &f.fair);
            let flows: BTreeSet<scheduler::FlowKey> = demand.iter().map(|d| scheduler::FlowKey { project: d.project.clone(), role: d.spec.role.kind }).collect();
            (snap, plan, flows)
        })
    });
    // The accounts as set now, read before step 4's lock, and only with something to offer.
    let accounts = match &planned {
        Some(Ok((_, plan, _))) if !plan.offers.is_empty() => Settings::now().exec.accounts,
        _ => Vec::new(),
    };
    // 4 and 5. Commit it; drive what's placed.
    let mut core = shared.lock();
    match planned {
        Some(Ok((snap, plan, flows))) => {
            match commit_plan_with(&mut core, &plan, &snap, &f, &accounts) {
                Ok(done) => after_commit(&mut core, done, &f),
                Err(e) => say!("runs: committing the plan: {e:#}"),
            }
            let now = core.clock.mono_ms();
            core.runs.prune_fair(&flows, now);
        }
        Some(Err(e)) => say!("runs: reading the queue: {e:#}"),
        None => {}
    }
    if let Err(e) = drive(&mut core) {
        say!("runs: driving placed runs: {e:#}");
    }
    let Core { runs, store, .. } = &mut *core;
    runs.prune(store.conn());
    let held = core.runs.held.keys().cloned().collect();
    (std::mem::take(&mut core.runs.basic), held)
}

fn supervise_bg<F, Fut>(name: &'static str, f: F)
where
    F: Fn() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        loop {
            match tokio::spawn(f()).await {
                Err(e) if e.is_panic() => {
                    say!("{name} stopped on a bug (a panic); it starts again in 5s");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
                _ => return,
            }
        }
    });
}

/// The dispatcher's loop, supervised in `serve`: a pass, then wait for a
/// wake (a submit, an admitted edge, a requeue), a change on a docket a
/// run is held for (its pen's return: the hold lifts), or five
/// seconds. `prepare_bundles` and `verify_pending` run in their own supervised
/// background tasks woken by each pass.
pub async fn run(shared: Shared) {
    settle_left(&shared);
    let (wake, mut events) = {
        let core = shared.lock();
        (core.runs.wake.clone(), core.events.subscribe())
    };
    let bundles_wake = std::sync::Arc::new(tokio::sync::Notify::new());
    let verify_wake = std::sync::Arc::new(tokio::sync::Notify::new());
    {
        let s = shared.clone();
        let w = bundles_wake.clone();
        supervise_bg("runs-bundles", move || {
            let s = s.clone();
            let w = w.clone();
            async move {
                loop {
                    if let Err(e) = prepare_bundles(&s).await {
                        say!("runs: preparing bundles: {e:#}");
                    }
                    tokio::select! {
                        _ = w.notified() => {}
                        _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                    }
                }
            }
        });
    }
    {
        let s = shared.clone();
        let w = verify_wake.clone();
        supervise_bg("runs-checkpoints", move || {
            let s = s.clone();
            let w = w.clone();
            async move {
                loop {
                    if let Err(e) = super::checkpoints::verify_pending(&s).await {
                        say!("runs: verifying checkpoints: {e:#}");
                    }
                    tokio::select! {
                        _ = w.notified() => {}
                        _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                    }
                }
            }
        });
    }
    loop {
        let (basic, held) = pass(&shared);
        for a in basic {
            tokio::spawn(crate::start::basic(shared.clone(), a));
        }
        bundles_wake.notify_one();
        verify_wake.notify_one();
        let tick = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(tick);
        loop {
            tokio::select! {
                _ = wake.notified() => break,
                _ = &mut tick => break,
                ev = events.recv() => match ev {
                    Ok(v) if v["type"] == "docket" && v["docket"].as_str().is_some_and(|d| held.contains(d)) => {
                        if let Some(d) = v["docket"].as_str() {
                            shared.lock().runs.unhold(d);
                        }
                        break;
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => break,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                },
            }
        }
    }
}

// ---- until_bound ------------------------------------------------------------------

/// Before the loop's first pass, the basic attempts the last boot
/// left, once per process (the loop may be started again).
pub(crate) fn settle_left(shared: &Shared) {
    let leftover = {
        let mut core = shared.lock();
        if std::mem::replace(&mut core.runs.recovered, true) {
            Vec::new()
        } else {
            left_basic(core.store.conn()).unwrap_or_else(|e| {
                say!("runs: the basic attempts from before the restart can't be read: {e:#}");
                Vec::new()
            })
        }
    };
    for a in leftover {
        crate::start::settle_restarted(shared, a);
    }
}

/// The current basic attempts in Starting, or in Stopping with no
/// live binding: a create the last boot ran, or was about to.
fn left_basic(c: &rusqlite::Connection) -> Result<Vec<AttemptRef>> {
    let mut st = c.prepare(
        "SELECT a.run_id, a.n, a.phase FROM exec_attempts a JOIN exec_runs r ON r.run_id = a.run_id AND r.current_n = a.n
         WHERE a.kind = 'basic' AND a.phase IN ('starting', 'stopping') ORDER BY a.created_at",
    )?;
    let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?, r.get::<_, String>(2)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::new();
    for (run, n, phase) in rows {
        let a = AttemptRef { run: RunId::parse(&run).map_err(|e| anyhow!("{e}"))?, n };
        if phase == "stopping" && live_pane(c, a)?.is_some() {
            continue;
        }
        out.push(a);
    }
    Ok(out)
}

/// A request this principal made before, by its ID: what accept answered
/// it, for a replay to answer again before any check that could refuse it
/// now (R2-8).
pub fn replay_of(core: &Core, by: &Submitter, request: RequestId) -> Result<Option<Accepted>> {
    let c = core.store.conn();
    let had: Option<(String, String)> = c
        .query_row("SELECT run_id, response FROM exec_requests WHERE principal = ?1 AND request_id = ?2", params![by.principal(), request.hex()], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let Some((run, body)) = had else { return Ok(None) };
    let Some(r) = cs::run(c, RunId::parse(&run).map_err(|e| anyhow!("{e}"))?)? else { return Ok(None) };
    Ok(Some(Accepted { run: r.run_id, docket: r.docket.clone(), alias: r.alias(), body, replayed: true, made_docket: r.made_docket }))
}

/// For callers that need a pane back (the legacy start route, Review,
/// Build): wait until the run's attempt is Running, Ended, or Unknown, or
/// `timeout` passes. Waits on the run's watch channel, which each change
/// here notifies, and looks again every two seconds besides, for a change
/// made elsewhere (the tracker's); never holds the hub lock while it waits.
pub async fn until_bound(shared: &Shared, run: RunId, timeout: Duration) -> Bound {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut rx = shared.lock().runs.watch(run);
    loop {
        let now = {
            let mut core = shared.lock();
            if let Err(e) = fill_session(&mut core, run) {
                say!("runs: {run}'s pane couldn't be filled in from the mirror: {e:#}");
            }
            bound_now(core.store.conn(), run)
        };
        match now {
            Ok(Some(b)) => return b,
            Ok(None) => {}
            Err(e) => say!("runs: reading {run}: {e:#}"),
        }
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            let core = shared.lock();
            return match cs::run(core.store.conn(), run) {
                Ok(Some(r)) => Bound::Waiting { status: r.status, queue: r.queue.map(|q| QueueReason { code: q.code, text: q.text, since: q.since, stage: q.stage }) },
                _ => Bound::Waiting { status: RunStatus::Queued, queue: None },
            };
        }
        let _ = tokio::time::timeout(left.min(Duration::from_secs(2)), rx.changed()).await;
    }
}

/// An embedded attempt that runs, whose live binding has its
/// block but no session, takes the session from the mirror once it shows
/// that pane, under the lock `bound_now` reads under. That's a wrapper
/// that registered, and an exec admitted, before the mirror read the pane,
/// with no `Bound` after (the hub died before the create's reply was
/// journaled): R2-8's exec had nothing to fill in. Nothing else changes.
fn fill_session(core: &mut Core, run: RunId) -> Result<()> {
    let c = core.store.conn();
    let Some(n) = cs::run(c, run)?.and_then(|r| r.current_n) else { return Ok(()) };
    let me = AttemptRef { run, n };
    let Some(a) = cs::attempt(c, me)? else { return Ok(()) };
    let runs = matches!(a.phase, AttemptPhase::Running | AttemptPhase::Waiting | AttemptPhase::Suspended | AttemptPhase::Waking | AttemptPhase::Finishing);
    if a.kind != AttemptKind::Embedded || !runs {
        return Ok(());
    }
    let Some(b) = cs::binding_of(c, me)?.filter(|b| b.state == crate::execution::binding::BindingState::Live && b.session.is_none()) else { return Ok(()) };
    let Some(p) = b.block.as_deref().and_then(|block| core.mirror.panes.get(block)).filter(|p| p.runtime == crate::runtime::Kind::Rex && p.host.is_none()) else {
        return Ok(());
    };
    let (session, window) = (p.session_id.clone(), p.window_id.clone());
    core.store.write(|tx| {
        tx.conn().execute(
            "UPDATE exec_bindings SET session = ?2, window = COALESCE(window, ?3), updated_at = ?4 WHERE binding_id = ?1 AND session IS NULL",
            params![b.binding_id.hex(), session, window, crate::time::now_ms()],
        )?;
        Ok(())
    })?;
    say!("runs: {}.{n}'s pane {} is in {session}, as the mirror shows it", cs::run(core.store.conn(), run)?.map(|r| r.alias()).unwrap_or_default(), b.block.unwrap_or_default());
    Ok(())
}

/// The run's state as `until_bound` answers it, or None while it's still
/// on its way.
pub fn bound_now(c: &rusqlite::Connection, run: RunId) -> Result<Option<Bound>> {
    let Some(r) = cs::run(c, run)? else { return Ok(Some(Bound::Unknown { reason: ReasonCode::Other })) };
    let current = match r.current_n {
        Some(n) => cs::attempt(c, AttemptRef { run, n })?,
        None => None,
    };
    let Some(a) = current else {
        return Ok((r.status == RunStatus::Ended).then(|| {
            Bound::Ended(AttemptEnd {
                outcome: r.outcome.unwrap_or(Outcome::Canceled),
                reason: ReasonCode::CanceledByOwner,
                at: r.updated_at.clone(),
                exit: None,
                receipt: None,
                late: Vec::new(),
            })
        }));
    };
    Ok(match a.phase {
        AttemptPhase::Running | AttemptPhase::Waiting | AttemptPhase::Suspended | AttemptPhase::Waking | AttemptPhase::Finishing => {
            let b = cs::binding_of(c, a.attempt_ref())?.and_then(|b| b.binding());
            b.map(|binding| {
                let created = crate::runtime::Created { session_id: binding.session.clone(), window_id: binding.window.clone(), block_id: binding.block.clone() };
                Bound::Running { binding, created }
            })
        }
        AttemptPhase::Unknown | AttemptPhase::Quarantined => Some(Bound::Unknown { reason: a.reason.unwrap_or(ReasonCode::Unreconciled) }),
        // Requeued (R4): another attempt follows.
        AttemptPhase::Ended if r.status != RunStatus::Ended => None,
        AttemptPhase::Ended => a.end().map(Bound::Ended),
        _ => None,
    })
}

// ---- cancel -----------------------------------------------------------------------

/// What a cancel does with the agent's pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pane {
    /// Interrupt the agent and keep its terminal: a tracker-owned attempt
    /// that runs ends in the cancel's own commit (A19t), the interrupt after.
    Keep,
    /// Stop it and close its pane (A20); the attempt ends with the proof.
    Close,
}

/// A cancel, as the owner API's `cancel` command carries it.
#[derive(Clone, Debug)]
pub struct Cancel {
    pub expected_revision: Option<Revision>,
    /// The attempt the caller saw current.
    pub expected_attempt: Option<u32>,
    pub pane: Pane,
    /// The owner's words, for the log.
    pub reason: Option<String>,
    /// The owner API's command, kept by its ID in the cancel's own commit:
    /// the same command again gets the first answer's bytes.
    pub command: Option<OwnerCommand>,
}

impl Cancel {
    /// A cancel with no expectations and no command.
    pub fn plain(pane: Pane, reason: Option<String>) -> Self {
        Cancel { expected_revision: None, expected_attempt: None, pane, reason, command: None }
    }
}

/// What a cancel leaves to do after its commit, off the hub lock.
#[derive(Debug, Default)]
struct After {
    /// Panes to close: (session, block).
    close: Vec<(String, String)>,
    /// Panes to interrupt: (session, block).
    interrupt: Vec<(String, String)>,
    /// Panes the tracker let go of in the commit.
    forget: Vec<String>,
    /// Attempts ended in this commit whose in-memory offer tracking must be cleared.
    ended_attempts: Vec<AttemptRef>,
    /// Providers to poke after queueing `Wake` for a canceled suspended/waking sandbox.
    wake_providers: Vec<ProviderId>,
    outbox: bool,
}

/// The owner API's (and a controller's) cancel of a run: refused when the revision moved (`stale_revision`) or the
/// run ended (`already_ended`); a run still queued ends at once (R2); a
/// tracker-owned attempt that runs, with `Pane::Keep`, ends in this commit
/// (A19t, `canceled`), with its interrupt after; anything else goes to
/// Stopping (A20), and its worker is told (a Cancel on the control lane),
/// or for a basic or attached one the control plane closes its pane after
/// the commit, and the tracker ends it. A second cancel of a stopping run
/// is a no-op.
#[allow(clippy::result_large_err)] // The API's own error body.
pub fn cancel(shared: &Shared, by: &Submitter, run: RunId, req: Cancel) -> Result<RunState, ApiError> {
    cancel_locked(&mut shared.lock(), by, run, req)
}

/// The owner API's cancel command: (its 200's bytes, kept by its ID in the
/// cancel's commit, and whether they're a replay).
#[allow(clippy::result_large_err)] // The API's own error body.
pub fn cancel_command(shared: &Shared, by: &Submitter, run: RunId, req: Cancel) -> Result<(String, bool), ApiError> {
    let mut core = shared.lock();
    let (_, kept, after) = cancel_in(&mut core, by, run, &req)?;
    finish_cancel(&mut core, run, after);
    kept.ok_or_else(|| api_error(ErrorCode::Malformed, "A cancel command needs its command ID."))
}

/// `cancel`, under the hub lock the caller holds (the owner API's checks
/// and the cancel in one hold). Its runtime calls still run off the lock.
#[allow(clippy::result_large_err)] // The API's own error body.
pub fn cancel_locked(core: &mut Core, by: &Submitter, run: RunId, req: Cancel) -> Result<RunState, ApiError> {
    let (state, _, after) = cancel_in(core, by, run, &req)?;
    finish_cancel(core, run, after);
    Ok(state)
}

#[allow(clippy::result_large_err)]
type Kept = Option<(String, bool)>;

#[allow(clippy::result_large_err)]
fn cancel_in(core: &mut Core, by: &Submitter, run: RunId, req: &Cancel) -> Result<(RunState, Kept, After), ApiError> {
    let signer = core.runs.worker.as_ref().map(|w| w.signer.clone());
    // A pane its cancel keeps: its pending turn goes on the record first, as
    // before any release (the `before_release` fault point).
    if req.pane == Pane::Keep
        && let Some(block) = keeps(core.store.conn(), run)
        && let Err(e) = crate::agents::before_release(core, &block)
    {
        say!("runs: {block}'s turn before its cancel: {e:#}");
    }
    let now = core.clock.wall();
    let res = core.commit(&[Who::Hub, Who::Owner], |tx, s| {
        let c = tx.conn();
        // The command's row is in this commit: a duplicate that raced past
        // the owner API's own look gets the first one's bytes here.
        if let Some(cmd) = &req.command {
            match api::seen(c, run, cmd)? {
                api::Seen::New => {}
                api::Seen::Replay(body) => {
                    let v: Value = serde_json::from_str(&body)?;
                    let state: RunState = serde_json::from_value(v["run"].clone())?;
                    return Ok((state, Some((body, true)), After::default()));
                }
                api::Seen::Conflict(e) => return Err(Refused(e).into()),
            }
        }
        let Some(r) = cs::run(c, run)? else { return Err(Refused(api_error(ErrorCode::NotFound, format!("There's no run {run}."))).into()) };
        let mut after = After::default();
        cancel_tx(tx, s, &r, by, req, signer.as_ref().map(|x| x as &dyn SignReceipt), &mut after, &now)?;
        let state = cs::run_state(tx.conn(), run)?.ok_or_else(|| anyhow!("run {run} wasn't kept"))?;
        let kept = match &req.command {
            Some(cmd) => Some((api::keep(tx.conn(), run, cmd)?, false)),
            None => None,
        };
        Ok((state, kept, after))
    });
    match res {
        Ok((v, _)) => Ok(v),
        Err(e) => match e.downcast::<Refused>() {
            Ok(Refused(api)) => Err(api),
            Err(e) => Err(unavailable("cancel the run", &e)),
        },
    }
}

/// The cancel itself, inside the caller's transaction.
#[allow(clippy::too_many_arguments)]
fn cancel_tx(
    tx: &mut Tx<'_>,
    s: &mut crate::hub::Signer<'_>,
    r: &RunRow,
    by: &Submitter,
    req: &Cancel,
    receipts: Option<&dyn SignReceipt>,
    after: &mut After,
    at: &str,
) -> Result<()> {
    let c = tx.conn();
    let at = at.to_string();
    if let Some(want) = req.expected_revision
        && want != r.revision
    {
        let mut api = api_error(
            ErrorCode::StaleRevision,
            format!("{} changed since revision {want}: it's {} now. Look again before canceling.", r.alias(), cs::word(&r.status).replace('_', " ")),
        );
        api.revision = Some(r.revision);
        api.run = Some(r.run_id);
        return Err(Refused(api).into());
    }
    if let Some(n) = req.expected_attempt
        && r.current_n != Some(n)
    {
        let now = r.current_n.map(|c| format!("attempt {c}")).unwrap_or_else(|| "no attempt".into());
        let mut api = api_error(ErrorCode::StaleRevision, format!("{} is on {now} now, not attempt {n}. Look again before canceling.", r.alias()));
        api.revision = Some(r.revision);
        api.run = Some(r.run_id);
        return Err(Refused(api).into());
    }
    if r.status == RunStatus::Ended {
        // A provider-queued offer ended immediately in cancel_tx (collapsed
        // A20 + A3w) answers a repeated cancel with 200 and the run, matching a host
        // run canceled while Offered.
        if r.desired == Desired::Cancel
            && r.outcome == Some(Outcome::Canceled)
            && let Some(n) = r.current_n
            && cs::attempt(c, AttemptRef { run: r.run_id, n })?.is_some_and(|a| a.provider_id.is_some() && a.worker_id.is_none())
        {
            return Ok(());
        }
        let mut api =
            api_error(ErrorCode::AlreadyEnded, format!("{} ended already ({}).", r.alias(), r.outcome.map(|o| cs::word(&o).replace('_', " ")).unwrap_or_else(|| "ended".into())));
        api.run = Some(r.run_id);
        return Err(Refused(api).into());
    }
    let who = match by {
        Submitter::Owner => s.owner().to_string(),
        Submitter::Controller(_) => by.principal(),
    };
    if let Some(why) = &req.reason {
        say!("runs: {} canceled by {who}: {why}", r.alias());
    }
    let current = match r.current_n {
        Some(n) => cs::attempt(c, AttemptRef { run: r.run_id, n })?.filter(|a| a.phase != AttemptPhase::Ended),
        None => None,
    };
    let reason = Value::String(cs::word(&ReasonCode::CanceledByOwner));
    let Some(a) = current else {
        // R2: still queued, with no attempt: it ends now.
        let rs = tr::run_step(&tr::Run { status: r.status, desired: r.desired, outcome: r.outcome }, &tr::RunEvent::Cancel, by.actor()).map_err(|e| {
            let mut api = api_error(ErrorCode::InvalidState, format!("{} can't be canceled now ({:?}): look again.", r.alias(), e.reason));
            api.revision = Some(r.revision);
            Refused(api)
        })?;
        let mut next = r.clone();
        next.desired = Desired::Cancel;
        next.status = rs.to;
        next.outcome = rs.outcome;
        next.holds_role = false;
        next.queue = None;
        cs::put_run(c, r, &next, &at)?;
        for data in [
            json!({ "what": "run", "v": 1, "event": "cancel-requested", "run": r.run_id.hex(), "by": who, "reason": reason }),
            json!({ "what": "run", "v": 1, "event": "ended", "run": r.run_id.hex(), "outcome": "canceled", "reason": reason }),
        ] {
            record_outbox::write(tx, s, RunEntry { docket: &r.docket, kind: "observed", body: None, data, blobs: Vec::new(), run: r.run_id, n: None })?;
        }
        return Ok(());
    };
    // A run already canceled is a no-op, in every phase. It
    // issues the close again, in any live phase, when it says `close_pane`,
    // or `keep_pane` after a first that closed; the state doesn't change.
    if r.desired == Desired::Cancel || a.phase == AttemptPhase::Stopping {
        if req.pane == Pane::Close || closed_first(c, &a)? {
            if a.kind.dispatched() {
                if let Some(w) = a.worker_id {
                    let generation = cs::binding_of(c, a.attempt_ref())?.map(|b| b.generation);
                    let body = Command::Cancel(wire::Cancel { attempt: a.attempt_ref(), generation, reason: ReasonCode::CanceledByOwner, close_pane: true });
                    cs::outbox_push(c, &cs::worker_principal(w), Lane::Control, Some(a.attempt_ref()), Some(a.revision), body, &at)?;
                    after.outbox = true;
                }
            } else if let Some(pane) = pane_of(c, a.attempt_ref())? {
                after.close.push(pane);
            }
        }
        return Ok(());
    }
    if a.phase == AttemptPhase::Quarantined {
        let mut api = api_error(ErrorCode::InvalidState, format!("{}.{} is quarantined: retry it, resolve it, or mark it lost.", r.alias(), a.n));
        api.revision = Some(r.revision);
        api.run = Some(r.run_id);
        return Err(Refused(api).into());
    }
    let binding = cs::binding_of(c, a.attempt_ref())?;
    let pane = binding.as_ref().and_then(|b| Some((b.session.clone().unwrap_or_default(), b.block.clone()?)));
    // A tracker-owned attempt that runs, its pane kept: it ends in this
    // commit (A19t, canceled), and its interrupt runs after.
    if req.pane == Pane::Keep
        && a.kind.tracker_owned()
        && let Some((session, block)) = &pane
        && tr::step(&a.attempt(), &Event::Release, Actor::Tracker).is_ok()
    {
        let mut want = r.clone();
        want.desired = Desired::Cancel;
        cs::put_run(c, r, &want, &at)?;
        record_outbox::write(
            tx,
            s,
            RunEntry {
                docket: &r.docket,
                kind: "observed",
                body: None,
                data: json!({ "what": "run", "v": 1, "event": "cancel-requested", "run": r.run_id.hex(), "by": who, "reason": reason }),
                blobs: Vec::new(),
                run: r.run_id,
                n: None,
            },
        )?;
        let end = TrackerEnd { why: ReasonCode::CanceledByOwner, receipts, no_receipt: false };
        let released = agent_tx::release_only(tx, s, &r.docket, block, "canceled", end)?;
        anyhow::ensure!(released.ended == Some(a.attempt_ref()), "{}.{}'s release didn't end it", r.alias(), a.n);
        after.forget.push(block.clone());
        after.interrupt.push((session.clone(), block.clone()));
        after.outbox = a.kind.dispatched();
        return Ok(());
    }
    // An attempt still Offered at a provider (no worker yet): validate A20
    // (Owner/Controller cancel), release the offer (rewriting a pending command
    // in place, or a fresh ReleaseOffer), and end via A3w (`canceled`), matching a host run canceled
    // while Offered without using `void` or violating exec_attempts' CHECK.
    if a.worker_id.is_none()
        && let Some(p) = a.provider_id
    {
        let a20 = tr::step(&a.attempt(), &Event::Cancel, by.actor()).map_err(|e| {
            let mut api = api_error(ErrorCode::InvalidState, format!("{}.{} can't be canceled while it's {} ({:?}).", r.alias(), a.n, cs::word(&a.phase), e.reason));
            api.revision = Some(r.revision);
            Refused(api)
        })?;
        let mut stopping_att = a.attempt();
        stopping_att.phase = a20.to;
        let a3w = tr::step(&stopping_att, &Event::Withdraw, Actor::Scheduler).map_err(|e| anyhow!("A3w after A20 failed: {:?}", e.reason))?;
        let reason_code = if matches!(by, Submitter::Controller(_)) { ReasonCode::CanceledByController } else { ReasonCode::CanceledByOwner };
        let mut want = r.clone();
        want.desired = Desired::Cancel;
        want = cs::put_run(c, r, &want, &at)?;
        record_outbox::write(
            tx,
            s,
            RunEntry {
                docket: &r.docket,
                kind: "observed",
                body: None,
                data: json!({ "what": "run", "v": 1, "event": "cancel-requested", "run": r.run_id.hex(), "by": who, "reason": cs::word(&reason_code) }),
                blobs: Vec::new(),
                run: r.run_id,
                n: None,
            },
        )?;
        if let Some(offer) = a.offer_id {
            let release = Command::ReleaseOffer(wire::ReleaseOffer { offer, attempt: a.attempt_ref() });
            if rewrite_pending(tx.conn(), a.attempt_ref(), &release)? == 0 {
                cs::outbox_push(tx.conn(), &cs::provider_principal(p), Lane::Run, Some(a.attempt_ref()), None, release, &at)?;
            }
            after.outbox = true;
        }
        let end = admit::End { retryable: false, ..admit::End::new(Outcome::Canceled, reason_code) };
        admit::apply(tx, s, &want, &a, a3w, Effects { end: Some(end), at: Some(at.clone()), ..Default::default() })?;
        after.ended_attempts.push(a.attempt_ref());
        return Ok(());
    }
    // A20: Stopping. The cancel commits first.
    let step = tr::step(&a.attempt(), &Event::Cancel, by.actor()).map_err(|e| {
        let mut api = api_error(ErrorCode::InvalidState, format!("{}.{} can't be canceled while it's {} ({:?}).", r.alias(), a.n, cs::word(&a.phase), e.reason));
        api.revision = Some(r.revision);
        Refused(api)
    })?;
    let mut want = r.clone();
    want.desired = Desired::Cancel;
    // A20u keeps the attempt's phase: the run's `desired` is its
    // change, written here (rev +1).
    if step.edge == Edge::A20u {
        want = cs::put_run(c, r, &want, &at)?;
    }
    let reason_code = if matches!(by, Submitter::Controller(_)) { ReasonCode::CanceledByController } else { ReasonCode::CanceledByOwner };
    let applied = admit::apply(tx, s, &want, &a, step, Effects { reason: Some(reason_code), by: Some(who), at: Some(at.clone()), ..Default::default() })?;
    if a.kind.dispatched()
        && let Some(w) = a.worker_id
    {
        // An agent that never ran has no pane to keep.
        let close =
            req.pane == Pane::Close || !matches!(a.phase, AttemptPhase::Running | AttemptPhase::Waiting | AttemptPhase::Suspended | AttemptPhase::Waking | AttemptPhase::Unknown);
        let body = Command::Cancel(wire::Cancel { attempt: a.attempt_ref(), generation: binding.as_ref().map(|b| b.generation), reason: reason_code, close_pane: close });
        cs::outbox_push(tx.conn(), &cs::worker_principal(w), Lane::Control, Some(a.attempt_ref()), Some(applied.attempt.revision), body, &at)?;
        // If canceling a Suspended or Waking sandbox, wake it so it receives the Cancel.
        if matches!(a.phase, AttemptPhase::Suspended | AttemptPhase::Waking)
            && let Some(p) = super::providers::wake_sandbox(tx.conn(), w, &at)?
        {
            after.wake_providers.push(p);
        }
        after.outbox = true;
    } else if let Some((session, block)) = pane {
        // A basic or attached run: the control plane closes the pane after
        // the commit, and the tracker ends the attempt.
        if req.pane == Pane::Close {
            after.close.push((session, block));
        } else {
            after.interrupt.push((session, block));
        }
    }
    Ok(())
}

/// After a cancel's commit, under the same lock: the tracker forgets the
/// panes it let go of, the link and the loop wake, and the runtime calls
/// (close, interrupt) run off the lock.
fn finish_cancel(core: &mut Core, run: RunId, after: After) {
    for me in &after.ended_attempts {
        core.runs.offer_queued.remove(me);
        core.workers.clear_offer_tracking(*me);
    }
    for b in &after.forget {
        core.agents.by_block.remove(b);
    }
    if !after.forget.is_empty() {
        core.live_changed();
    }
    if after.outbox {
        core.runs.outbox.notify_waiters();
    }
    for p in &after.wake_providers {
        core.workers.poke(&cs::provider_principal(*p));
    }
    core.runs.changed(run);
    core.runs.wake();
    if after.close.is_empty() && after.interrupt.is_empty() {
        return;
    }
    let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
    rt.spawn(async move {
        for (session, block) in after.close {
            if let Err(e) = crate::runtime::for_id(&block).close(&session, &block).await {
                say!("runs: closing {block} after its cancel: {e:#}");
            }
        }
        for (session, block) in after.interrupt {
            if let Err(e) = crate::runtime::for_id(&block).keys(&session, &block, &["escape"]).await {
                say!("runs: interrupting {block} after its cancel: {e:#}");
            }
        }
    });
}

/// Before `docket` is shared: each live run on it whose
/// pane the tracker doesn't hold is canceled (R2 in the queue; A20, or A20u
/// for a basic one in Unknown, its pane closed), on the docket's own record
/// while it's still written here. Runs on tracked panes are the tracker's
/// to end (`left`). Their aliases.
pub fn cancel_for_share(core: &mut Core, docket: &str, to: &str) -> Result<Vec<String>> {
    let runs: Vec<(RunId, String)> = {
        let c = core.store.conn();
        let mut out = Vec::new();
        for r in cs::runs_on(c, docket)? {
            if r.status == RunStatus::Ended || r.desired != Desired::Run {
                continue;
            }
            let current = match r.current_n {
                Some(n) => cs::attempt(c, AttemptRef { run: r.run_id, n })?,
                None => None,
            };
            let tracked = match &current {
                Some(a) => tracked(core, a.attempt_ref())?,
                None => false,
            };
            if !tracked {
                out.push((r.run_id, r.alias()));
            }
        }
        out
    };
    let mut done = Vec::new();
    for (run, alias) in runs {
        let req = Cancel::plain(Pane::Close, Some(format!("{docket} was shared as {to}")));
        match cancel_in(core, &Submitter::Owner, run, &req) {
            Ok((_, _, after)) => {
                finish_cancel(core, run, after);
                done.push(alias);
            }
            Err(e) => say!("runs: {alias} wasn't canceled as {docket} was shared: {}", e.message),
        }
    }
    Ok(done)
}

// ---- finish & refresh ---------------------------------------------------------------

/// Controller finish: close a run's pane after its required
/// results are admitted without setting `desired = cancel`. Records
/// `exec_runs.finish_requested_at` and bumps revision; for a remote worker
/// queues `Command::Finish` on the control lane; for the embedded worker closes
/// its pane after commit so A19t ends the attempt `Completed`.
#[allow(clippy::result_large_err)]
pub fn finish(shared: &Shared, _by: &Submitter, run: RunId) -> Result<RunState, ApiError> {
    let mut close_pane: Option<(String, String)> = None;
    let mut outbox = false;
    let mut wake_worker: Option<WorkerId> = None;
    let mut wake_provider: Option<ProviderId> = None;
    let state = {
        let mut core = shared.lock();
        let at = core.clock.wall();
        let res = core.commit(&[Who::Hub], |tx, _s| {
            let c = tx.conn();
            let Some(r) = cs::run(c, run)? else {
                return Err(Refused(api_error(ErrorCode::NotFound, format!("There's no run {run}."))).into());
            };
            if r.status == RunStatus::Ended {
                let mut api = api_error(ErrorCode::AlreadyEnded, format!("{} ended already.", r.alias()));
                api.run = Some(run);
                return Err(Refused(api).into());
            }
            if r.desired != Desired::Run {
                let mut api = api_error(ErrorCode::InvalidState, format!("{} is already canceling.", r.alias()));
                api.run = Some(run);
                return Err(Refused(api).into());
            }
            let Some(n) = r.current_n else {
                let mut api = api_error(ErrorCode::InvalidState, format!("{} has no active attempt to finish.", r.alias()));
                api.run = Some(run);
                return Err(Refused(api).into());
            };
            let me = AttemptRef { run, n };
            let Some(a) = cs::attempt(c, me)? else {
                return Err(Refused(api_error(ErrorCode::InvalidState, format!("{} has no attempt {n}.", r.alias()))).into());
            };
            if a.phase == AttemptPhase::Ended {
                return Err(Refused(api_error(ErrorCode::AlreadyEnded, format!("{}.{n} ended already.", r.alias()))).into());
            }
            if !super::results::all_required_admitted(c, &r, me)? {
                let mut api = api_error(ErrorCode::InvalidState, format!("{} has required results not yet admitted.", r.alias()));
                api.run = Some(run);
                return Err(Refused(api).into());
            }
            let Some(b) = cs::binding_of(c, me)? else {
                return Err(Refused(api_error(ErrorCode::InvalidState, format!("{}.{n} has no live binding to finish.", r.alias()))).into());
            };
            c.execute(
                "UPDATE exec_runs SET finish_requested_at = COALESCE(finish_requested_at, ?2), revision = revision + 1, updated_at = ?2 WHERE run_id = ?1",
                params![run.hex(), at],
            )?;
            if a.kind == AttemptKind::Remote {
                if let Some(w) = a.worker_id {
                    let body = Command::Finish(wire::Finish { attempt: me, generation: b.generation });
                    match cs::outbox_push(c, &cs::worker_principal(w), Lane::Control, Some(me), Some(a.revision), body, &at) {
                        Ok(_) => {
                            outbox = true;
                            wake_worker = Some(w);
                            if matches!(a.phase, AttemptPhase::Suspended | AttemptPhase::Waking) {
                                wake_provider = super::providers::wake_sandbox(c, w, &at)?;
                            }
                        }
                        Err(cs::OutboxError::UnsupportedFeature { feature, .. }) => {
                            return Err(Refused(api_error(ErrorCode::UnsupportedFeature, format!("Worker {} lacks {feature}.", w.short()))).into());
                        }
                        Err(cs::OutboxError::Db(e)) => return Err(e),
                    }
                }
            } else if let Some(block) = b.block {
                close_pane = Some((b.session.unwrap_or_default(), block));
            }
            let state = cs::run_state(c, run)?.ok_or_else(|| anyhow!("run {run} wasn't kept"))?;
            Ok(state)
        });
        let state = match res {
            Ok((st, _)) => st,
            Err(e) => match e.downcast::<Refused>() {
                Ok(Refused(api)) => return Err(api),
                Err(e) => return Err(unavailable("finish the run", &e)),
            },
        };
        if outbox {
            core.runs.outbox.notify_waiters();
            if let Some(w) = wake_worker {
                core.workers.poke(&cs::worker_principal(w));
            }
            if let Some(p) = wake_provider {
                core.workers.poke(&cs::provider_principal(p));
                core.live_changed();
            }
        }
        core.runs.changed(run);
        core.runs.wake();
        state
    };
    if let Some((session, block)) = close_pane
        && let Ok(rt) = tokio::runtime::Handle::try_current()
    {
        rt.spawn(async move {
            if let Err(e) = crate::runtime::for_id(&block).close(&session, &block).await {
                say!("runs: closing {block} for finish: {e:#}");
            }
        });
    }
    Ok(state)
}

/// Queue `Command::Refresh` for a live Git attempt: fetches `head` into
/// `git_ref` (typically `refs/wh/round-head`) without touching the working tree.
pub async fn refresh(shared: &Shared, attempt: AttemptRef, head: crate::execution::ids::GitOid, git_ref: &str) -> Result<()> {
    use crate::execution::worker::{Capabilities, Grant, TrustClass};
    use crate::execution::workspace::CodeSource;

    let (worker, repo, base, needs_bundle, full) = {
        let core = shared.lock();
        let c = core.store.conn();
        let run = cs::run(c, attempt.run)?.ok_or_else(|| anyhow!("no run {}", attempt.run))?;
        let a = cs::attempt(c, attempt)?.ok_or_else(|| anyhow!("no attempt {attempt}"))?;
        if a.phase == AttemptPhase::Ended {
            anyhow::bail!("attempt {attempt} already ended");
        }
        let worker = a.worker_id.ok_or_else(|| anyhow!("attempt {attempt} has no worker"))?;
        let spec = run.spec()?;
        let WorkspaceSpec::Git { repo, base, .. } = spec.workspace else {
            anyhow::bail!("attempt {attempt} is not a Git workspace");
        };
        let (grant_json, caps_json): (String, Option<String>) = c
            .query_row("SELECT grant_json, capabilities FROM exec_workers WHERE worker_id = ?1", [worker.hex()], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?
            .unwrap_or_else(|| (String::new(), None));
        let trust = serde_json::from_str::<Grant>(&grant_json).map(|g| g.trust).unwrap_or(TrustClass::Sandbox);
        let caps = caps_json.as_deref().and_then(|s| serde_json::from_str::<Capabilities>(s).ok());
        let has_repo = caps.as_ref().is_some_and(|k| k.workspace.repos.contains(&repo));
        let needs_bundle = !(has_repo && trust == TrustClass::Owner);
        let full = !has_repo || base.is_none();
        (worker, repo, base, needs_bundle, full)
    };

    let source = if needs_bundle { super::bundles::make(shared, &repo, if full { None } else { base.as_ref() }, &head, full).await? } else { CodeSource::LocalClone { repo } };

    let mut core = shared.lock();
    let at = core.clock.wall();
    let mut wake_provider = None;
    let pushed = core.store.write(|tx| {
        let c = tx.conn();
        let Some(a) = cs::attempt(c, attempt)? else { return Ok(false) };
        if a.phase == AttemptPhase::Ended || a.worker_id != Some(worker) {
            return Ok(false);
        }
        if matches!(a.phase, AttemptPhase::Suspended | AttemptPhase::Waking) {
            wake_provider = super::providers::wake_sandbox(c, worker, &at)?;
        }
        let body = Command::Refresh(wire::Refresh { attempt, source, head, git_ref: git_ref.to_string() });
        cs::outbox_push(c, &cs::worker_principal(worker), Lane::Run, Some(attempt), Some(a.revision), body, &at).map_err(|e| anyhow!("{e}"))?;
        Ok(true)
    })?;
    if pushed {
        core.runs.outbox.notify_waiters();
        core.workers.poke(&cs::worker_principal(worker));
        if let Some(p) = wake_provider {
            core.workers.poke(&cs::provider_principal(p));
            core.runs.changed(attempt.run);
            core.live_changed();
        }
    }
    Ok(())
}

/// An attempt's pane whatever its binding's state, once it has a block:
/// (session, block).
pub fn pane_of(c: &rusqlite::Connection, a: AttemptRef) -> Result<Option<(String, String)>> {
    Ok(cs::binding_of(c, a)?.and_then(|b| Some((b.session.unwrap_or_default(), b.block?))))
}

/// Whether the cancel a canceled attempt already had asked to close its
/// pane: an embedded one's Cancel says so; a basic or attached attempt
/// still live after a cancel had one that closed (a `keep_pane` one of a
/// followed pane ends it in its own commit).
fn closed_first(c: &rusqlite::Connection, a: &cs::AttemptRow) -> Result<bool> {
    if !a.kind.dispatched() {
        return Ok(true);
    }
    let bodies: Vec<String> = c
        .prepare("SELECT body FROM exec_outbox WHERE run_id = ?1 AND n = ?2 AND body LIKE '%\"type\":\"cancel\"%'")?
        .query_map(params![a.run_id.hex(), a.n], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(bodies.iter().any(|b| matches!(serde_json::from_str::<Command>(b), Ok(Command::Cancel(x)) if x.close_pane)))
}

/// An attempt's pane while its binding is live: (session, block).
pub fn live_pane(c: &rusqlite::Connection, a: AttemptRef) -> Result<Option<(String, String)>> {
    Ok(cs::binding_of(c, a)?.filter(|b| b.state == crate::execution::binding::BindingState::Live).and_then(|b| Some((b.session.unwrap_or_default(), b.block?))))
}

/// Whether the tracker holds the attempt's pane.
fn tracked(core: &Core, a: AttemptRef) -> Result<bool> {
    Ok(cs::binding_of(core.store.conn(), a)?.and_then(|b| b.block).is_some_and(|b| core.agents.by_block.contains_key(&b)))
}

/// How long a share waits for the runs it canceled to end: a basic
/// create's wait, and a margin.
pub const SHARE_WAIT: Duration = Duration::from_secs(45);

/// Before `docket` becomes a shared docket's alias (a shared docket
/// has no runs). It judges what's live, not what it canceled, under
/// the hub lock each time it looks:
/// 1. **Look:** every live run on the docket not on a tracked pane.
/// 2. **Cancel** those not yet at `desired = cancel` (R2; A20, or A20u).
/// 3. **Wait,** without the lock, up to `wait`, until the only ones left are
///    basic Unknown runs at `desired = cancel`.
///
/// Each look also checks the share can still go (`share_ready`: its pen
/// here, not shared meanwhile), so a pen move during the wait refuses it
/// before anything is made on the workspace. A refusal marks nothing lost:
/// the cancels stand, and it says so. Step 4 is `settle_for_share`, in the
/// hold that makes the alias.
pub async fn clear_for_share(shared: &Shared, docket: &str, wait: Duration) -> std::result::Result<(), String> {
    let why = format!("{docket} is being shared");
    {
        let mut core = shared.lock();
        share_ready(&core, docket)?;
        cancel_for_share(&mut core, docket, &why).map_err(|e| format!("{docket}'s runs couldn't be canceled before its share: {e:#}"))?;
    }
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        {
            let core = shared.lock();
            share_ready(&core, docket)?;
            let (others, _) = for_share(&core, docket).map_err(|e| format!("{e:#}"))?;
            if others.is_empty() {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(not_shared(docket, &others));
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// The share's step 4, in the same lock hold that makes the alias: everything
/// rechecked (the pen, `shared_as`, the live runs). Only basic Unknown runs
/// at `desired = cancel` left: they're marked lost (A28, `via: share`), and
/// the alias can be made. Anything else live refuses, and nothing is
/// marked lost. Runs on tracked panes are the tracker's (`left`).
pub fn settle_for_share(core: &mut Core, docket: &str) -> std::result::Result<(), String> {
    share_ready(core, docket)?;
    let (others, lost) = for_share(core, docket).map_err(|e| format!("{e:#}"))?;
    if !others.is_empty() {
        return Err(not_shared(docket, &others));
    }
    for (r, a) in lost {
        lost_for_share(core, &r, &a).map_err(|e| format!("{docket} wasn't shared: {}.{} couldn't be marked lost: {e:#}", r.alias(), a.n))?;
    }
    Ok(())
}

/// Whether `docket` can still be shared from here: not shared meanwhile.
fn share_ready(core: &Core, docket: &str) -> std::result::Result<(), String> {
    match core.store.state(docket) {
        Ok(Some(st)) => match st.shared_as {
            Some(to) => Err(format!("{docket} was shared as {to} meanwhile")),
            None => Ok(()),
        },
        Ok(None) => Err(format!("no docket {docket}")),
        Err(e) => Err(format!("{docket} couldn't be read: {e:#}")),
    }
}

/// The live runs on `docket` not on a tracked pane: (any but a canceled
/// basic Unknown one, the canceled basic Unknown ones).
type Live = (Vec<RunRow>, Vec<(RunRow, cs::AttemptRow)>);

fn for_share(core: &Core, docket: &str) -> Result<Live> {
    let (mut others, mut lost) = (Vec::new(), Vec::new());
    for (r, a, tracked) in live_on(core, docket)? {
        if tracked {
            continue;
        }
        match a {
            Some(a) if r.desired == Desired::Cancel && a.kind == AttemptKind::Basic && a.phase == AttemptPhase::Unknown => lost.push((r, a)),
            _ => others.push(r),
        }
    }
    Ok((others, lost))
}

/// The refusal: nothing moved, nothing marked lost, the cancels stand.
fn not_shared(docket: &str, others: &[RunRow]) -> String {
    let list: Vec<String> = others.iter().map(|r| format!("{} ({})", r.alias(), cs::word(&r.status).replace('_', " "))).collect();
    format!(
        "{docket} wasn't shared: its runs haven't ended: {}. Their cancels stand, and nothing was marked lost. Look with wh run show {}, and share it again once they have",
        list.join(", "),
        others[0].alias()
    )
}

/// The runs on `docket` that haven't ended: each with its current attempt,
/// and whether the tracker holds its pane.
fn live_on(core: &Core, docket: &str) -> Result<Vec<(RunRow, Option<cs::AttemptRow>, bool)>> {
    let c = core.store.conn();
    let mut out = Vec::new();
    for r in cs::runs_on(c, docket)? {
        if r.status == RunStatus::Ended {
            continue;
        }
        let a = match r.current_n {
            Some(n) => cs::attempt(c, AttemptRef { run: r.run_id, n })?,
            None => None,
        };
        let t = match &a {
            Some(a) => tracked(core, a.attempt_ref())?,
            None => false,
        };
        out.push((r, a, t));
    }
    Ok(out)
}

/// A basic run left Unknown by a share's wait ends `lost` (A28, as the
/// owner's `mark_lost`), held until absence proof, `via: share`. Only a
/// run at `desired = cancel`.
fn lost_for_share(core: &mut Core, r: &RunRow, a: &cs::AttemptRow) -> Result<()> {
    let me = a.attempt_ref();
    core.commit(&[Who::Hub, Who::Owner], |tx, s| {
        let (Some(r), Some(a)) = (cs::run(tx.conn(), r.run_id)?, cs::attempt(tx.conn(), me)?) else { return Ok(()) };
        anyhow::ensure!(r.desired == Desired::Cancel, "{} isn't canceled", r.alias());
        let step = tr::step(&a.attempt(), &Event::MarkLost, Actor::Owner).map_err(|e| anyhow!("{e}"))?;
        let by = s.owner().to_string();
        let fx = Effects { end: Some(admit::End::new(Outcome::Lost, ReasonCode::Lost)), by: Some(by), hold: true, via: Some("share"), ..Default::default() };
        admit::apply(tx, s, &r, &a, step, fx)?;
        api::audit(tx.conn(), "mark_lost", &r, Some("shared"))
    })?;
    core.runs.changed(r.run_id);
    say!("runs: {}.{} was marked lost: its create's outcome is unknown, and {} was shared", r.alias(), a.n, r.docket);
    // Its pane, if the mirror shows it already, closes: the cancel stands.
    crate::agents::take_unknown_on(core, &r.docket);
    Ok(())
}

/// The pane a cancel with `keep_pane` would end in its own commit (A19t):
/// the run's live, tracker-owned attempt's, when it has one and A19t
/// takes it.
fn keeps(c: &rusqlite::Connection, run: RunId) -> Option<String> {
    let r = cs::run(c, run).ok()??;
    let a = cs::attempt(c, AttemptRef { run, n: r.current_n? }).ok()??;
    if !a.kind.tracker_owned() || tr::step(&a.attempt(), &Event::Release, Actor::Tracker).is_err() {
        return None;
    }
    cs::binding_of(c, a.attempt_ref()).ok()??.block
}

#[cfg(test)]
pub(crate) mod tests;

// ---- the owner API's dispatcher ------------------------------------------------------

/// `control::api::Dispatch` on this dispatcher: the owner API's submit,
/// cancel and retry go through the same entry points as every other
/// surface.
pub struct Dispatcher;

impl api::Dispatch for Dispatcher {
    fn submit(&self, shared: &Shared, req: RunRequest) -> Result<Accepted, ApiError> {
        submit(shared, &Submitter::Owner, req, Origin::Api, PolicyInput::start())
    }

    fn cancel(&self, shared: &Shared, c: &api::Cancel, cmd: &OwnerCommand) -> Result<(String, bool), ApiError> {
        let pane = if c.keep_pane { Pane::Keep } else { Pane::Close };
        let req = Cancel { expected_revision: Some(c.expected_revision), expected_attempt: c.expected_attempt, pane, reason: c.reason.clone(), command: Some(cmd.clone()) };
        cancel_command(shared, &Submitter::Owner, c.run, req)
    }

    fn wake(&self, shared: &Shared, run: RunId) {
        requeued(&mut shared.lock(), run);
    }
}
