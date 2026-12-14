//! The dispatcher (docs/fleet-v2.md §7.1, §5.4 #2): every creation surface
//! ends in `submit`, which accepts a run (§5.4 #1) and places it. Placing
//! is A1 (an offer to a worker) or A30 (a basic host the hub drives). The
//! loop (`run`) places what waits and drives what's placed: Prepare once an
//! offer is reserved; M1-B's admission issues Bind, Activate and Settle as
//! their edges commit. A run whose docket's pen left waits, held `pen_away`,
//! and is placed again when its pen comes back (S8). Callers that need a
//! pane back wait with `until_bound` on the run's watch channel, which every
//! commit here notifies (S6); nobody polls under the hub lock.
//!
//! `cancel` (N3, §7.3) and `cancel_blocking` (a forced pen move, A20) end
//! what an owner, a controller or a pen move asks to.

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
use crate::execution::binding::Binding;
use crate::execution::codes::{ApiError, ErrorCode, Outcome, ReasonCode};
use crate::execution::ids::{AttemptRef, OfferId, RequestId, Revision, RunId, WorkerId};
use crate::execution::spec::{Placement, RunRequest, RunSpec, Target, WorkspaceSpec};
use crate::execution::state::{AttemptEnd, AttemptPhase, Desired, QueueReason, RunState, RunStatus};
use crate::execution::transition::{self as tr, Actor, AttemptKind, Edge, Event};
use crate::execution::wire::{self, Command, Lane, Place};
use crate::execution::worker::{Capacity, WorkerState};
use crate::hub::{Core, Shared, Unwritable, Who};
use crate::scheduler::{self, Candidate, Choice, Snapshot};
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

/// From in-process callers only: the owner API can't set these (§7.1).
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
}

impl PolicyInput {
    /// `wh start`'s, and the owner API's: the profile's argv, in a tab of
    /// the `wheelhouse` session, named after the docket.
    pub fn start() -> Self {
        PolicyInput { launch: LaunchInput::Profile, deliver_after_ready: false, session_label: crate::start::SESSION.into(), place: Place::Tab, label: None }
    }
}

/// What `until_bound` saw.
#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)] // Made once per wait, and §7.1 gives its shape.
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
    /// tracker loads (N8): what it holds for another control plane is never
    /// the tracker's, even before `install` sets `worker` (M2-B r1, S1).
    pub partition: Option<crate::worker::Partition>,
    /// Wakes the dispatcher's loop.
    pub wake: Arc<Notify>,
    /// New commands in the outbox: wakes every link's waiting exchange (the
    /// embedded one and the remote workers', `notify_waiters`).
    pub outbox: Arc<Notify>,
    /// A run's watch: its count of changes, for `until_bound` (S6).
    watches: HashMap<RunId, watch::Sender<u64>>,
    /// Basic attempts placed (A30) whose create hasn't run yet.
    basic: Vec<AttemptRef>,
    /// Why a basic create made nothing, for its caller's answer.
    why: HashMap<RunId, String>,
    /// Dockets with a run held for its pen (S8): a change on one wakes the loop.
    held: BTreeSet<String>,
    /// The embedded worker's link registered on this boot: until it has,
    /// starts take the legacy path (D1-3).
    linked: bool,
    /// Basic creates whose outcome was unknown (A31u): their route answers
    /// as M0 did (502), even once the pane turned up and joined (A31a).
    uncertain: std::collections::HashSet<RunId>,
    /// The basic attempts the last boot left were settled (V11c): once per
    /// process, even when the loop is started again.
    recovered: bool,
    /// Dockets a share is under way for (V13d): a second share of one waits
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

    fn watch(&mut self, run: RunId) -> watch::Receiver<u64> {
        self.watches.entry(run).or_insert_with(|| watch::Sender::new(0)).subscribe()
    }

    /// Wake the loop: something may be placed, or driven.
    pub fn wake(&self) {
        self.wake.notify_one();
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

// ---- submit (§7.1) -----------------------------------------------------------------

/// Every creation surface ends here: the request checked and normalized
/// (§3.2, outside the hub lock), accepted (§5.4 #1), then placed (§5.4 #2).
/// Returns once the run is durable; never waits on a runtime.
#[allow(clippy::result_large_err)] // The API's own error body (§3.5).
pub fn submit(shared: &Shared, by: &Submitter, req: RunRequest, origin: Origin, policy: PolicyInput) -> Result<Accepted, ApiError> {
    if req.v != crate::execution::spec::SPEC_VERSION {
        return Err(api_error(ErrorCode::UnsupportedVersion, format!("This hub knows run requests of version 1, not {}.", req.v)));
    }
    if !req.requires.is_empty() {
        let names: Vec<&str> = req.requires.iter().map(String::as_str).collect();
        return Err(api_error(ErrorCode::UnsupportedFeature, format!("This hub doesn't know {}: it has no feature beyond v1.", names.join(", "))));
    }
    let worker = shared.lock().runs.embedded();
    let spec = normalize::spec(req.spec, &Ctx::here(worker))?;
    submit_spec(shared, by, req.request_id, spec, req.supersede, origin, policy, &BTreeMap::new())
}

/// `submit` for a spec already normalized (the legacy start route
/// normalizes its own body). `hosts`: the basic hosts' Rex `host_id`s, as
/// `rex hosts list` gave them (S10).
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
    // conflict) from accept, whatever has changed since (D1-8).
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
    // A shared docket stays outside the run model (§6.4, N9).
    if let Target::Docket { docket } = &spec.target
        && core.team.as_ref().is_some_and(|t| t.shares(docket) || t.aliases.contains_key(docket))
    {
        let mut api = api_error(ErrorCode::InvalidSpec, "Shared dockets aren't in Fleet v2 yet.");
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
    let sub = Submission { principal: by.principal(), request_id: request, spec, supersede, origin: origin.word().into(), policy: effective };
    let acc = accept::submit_in(core, &sub)?;
    core.runs.changed(acc.run);
    if !acc.replayed
        && let Err(e) = place(core, acc.run)
    {
        // The run is durable: the loop places it again.
        say!("runs: placing {} failed, and it's tried again: {e:#}", acc.alias);
    }
    core.runs.wake();
    Ok(acc)
}

/// The effective policy `exec_runs.policy` keeps (§7.1): the caller's
/// input, plus the folder as the record shows it and, for a dispatched
/// run, the Launch its wrapper execs (A10): the argv as `start` derives it,
/// the other runtime's pane variables unset, and no PATH (the worker adds
/// its own, S6).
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
            Some(wire::Launch { argv, env: Default::default(), unset: crate::start::REX_UNSET.iter().map(|s| s.to_string()).collect(), cwd, then_deliver: None, token: false })
        }
    };
    let mut rest = serde_json::Map::new();
    rest.insert("place".into(), serde_json::to_value(&p.place).unwrap_or(Value::Null));
    if p.deliver_after_ready {
        rest.insert("deliver_after_ready".into(), Value::Bool(true));
    }
    if let Placement::Basic { host } = &spec.placement
        && let Some(id) = hosts.get(host)
    {
        rest.insert("instance".into(), Value::String(id.clone()));
    }
    Ok(cs::Policy { session_label: p.session_label.clone(), label: p.label.clone(), shown: Some(shown), launch, rest })
}

/// What the scheduler reads (§7.5): the live workers, with what they're
/// charged now, and the Rex installations enrolled workers drive.
pub fn snapshot(c: &rusqlite::Connection) -> Result<Snapshot> {
    let embedded = cs::embedded_worker(c)?;
    let mut st = c.prepare("SELECT worker_id, kind, label, state, grant_json FROM exec_workers WHERE state <> 'revoked' ORDER BY created_at, worker_id")?;
    let rows = st
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut workers = Vec::new();
    for (id, kind, label, state, grant) in rows {
        let worker = WorkerId::parse(&id).map_err(|e| anyhow!("{id}: {e}"))?;
        let grant: Value = serde_json::from_str(&grant).unwrap_or(Value::Null);
        let roles = grant["roles"].as_array().into_iter().flatten().filter_map(|r| serde_json::from_value(r.clone()).ok()).collect();
        let slots = grant["max_slots"].as_u64().map_or(u32::MAX, |n| u32::try_from(n).unwrap_or(u32::MAX));
        let charged: i64 = c.query_row("SELECT COALESCE(SUM(amount), 0) FROM exec_allocations WHERE class = ?1 AND state <> 'released'", [cs::slot_class(worker)], |r| r.get(0))?;
        workers.push(Candidate {
            worker,
            label,
            kind: cs::parse(&kind)?,
            state: cs::parse(&state).unwrap_or(WorkerState::Quarantined),
            capacity: Capacity::Fixed { slots },
            charged: u32::try_from(charged).unwrap_or(u32::MAX),
            roles,
            folders: grant["trust"] == "owner",
        });
    }
    // A revoked worker's Rex stays its while an attempt it ran hasn't ended (M2-B r1, S2).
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
    Ok(Snapshot { embedded, workers, runtimes, hosts: BTreeMap::new() })
}

// ---- placing (§5.4 #2) ------------------------------------------------------------

/// What `place` did.
#[derive(Debug, PartialEq)]
pub enum Placed {
    /// Not queued (any more), or it has an attempt already.
    Nothing,
    /// A1: an offer to a worker.
    Offered(AttemptRef),
    /// A30: a basic attempt, whose create runs after the commit.
    Basic(AttemptRef),
    /// It waits: its pen is away (S8), or no worker can take it now.
    Held { docket: String, pen: bool },
}

/// §5.4 #2 under the hub lock: the run's next attempt, in one commit. A
/// run whose docket's pen left is held `pen_away` instead (A1's recheck,
/// S8); one no worker can take now waits with its reason (§7.5).
pub fn place(core: &mut Core, run: RunId) -> Result<()> {
    let snap = snapshot(core.store.conn())?;
    let (placed, _) = core.commit(&[Who::Hub], |tx, s| place_in(tx, s, run, &snap))?;
    if matches!(placed, Placed::Offered(_)) {
        crate::fault::point("dispatch.commit");
    }
    after_place(core, run, placed);
    Ok(())
}

/// `place` inside the caller's transaction (a retry's, A28 then A1): call
/// `after_place` once it commits.
pub fn place_tx(tx: &mut Tx<'_>, s: &mut crate::hub::Signer<'_>, run: RunId) -> Result<Placed> {
    let snap = snapshot(tx.conn())?;
    place_in(tx, s, run, &snap)
}

/// After a placement commits: its worker's offer goes out, its basic
/// create runs, or a pen that holds it is watched.
pub fn after_place(core: &mut Core, run: RunId, placed: Placed) {
    match placed {
        Placed::Nothing => {}
        Placed::Offered(_) => core.runs.outbox.notify_waiters(),
        Placed::Basic(a) => core.runs.push_basic(a),
        Placed::Held { docket, pen } => {
            if pen {
                core.runs.held.insert(docket);
            }
        }
    }
    core.runs.changed(run);
}

fn place_in(tx: &mut Tx<'_>, s: &mut crate::hub::Signer<'_>, run: RunId, snap: &Snapshot) -> Result<Placed> {
    let c = tx.conn();
    let Some(r) = cs::run(c, run)? else { return Ok(Placed::Nothing) };
    if r.status != RunStatus::Queued || r.desired != Desired::Run {
        return Ok(Placed::Nothing);
    }
    if let Some(n) = r.current_n
        && cs::attempt(c, AttemptRef { run, n })?.is_some_and(|a| a.phase != AttemptPhase::Ended)
    {
        return Ok(Placed::Nothing);
    }
    let at = crate::time::now_ms();
    // A1's recheck (S8): a docket whose pen left holds the run.
    match s.writable(tx, &r.docket) {
        Ok(()) => {}
        Err(Unwritable::PenAway { holder, .. }) => {
            hold(c, &r, ReasonCode::PenAway, format!("Waiting · {}'s pen is on {holder}: it starts when the pen comes back", r.docket), &at)?;
            return Ok(Placed::Held { docket: r.docket.clone(), pen: true });
        }
        Err(e) => {
            hold(c, &r, ReasonCode::DocketNotWritable, format!("Waiting · {e}"), &at)?;
            return Ok(Placed::Held { docket: r.docket.clone(), pen: false });
        }
    }
    let spec = r.spec()?;
    let mut snap = snap.clone();
    if let (Placement::Basic { host }, Some(id)) = (&spec.placement, r.policy().rest.get("instance").and_then(Value::as_str)) {
        snap.hosts.insert(host.clone(), id.to_string());
    }
    let choice = match scheduler::choose(&snap, &spec) {
        Ok(c) => c,
        Err(reasons) => {
            let code = reasons.first().copied().unwrap_or(ReasonCode::NoEligibleWorker);
            hold(c, &r, code, scheduler::waiting(&reasons, &spec, &snap), &at)?;
            return Ok(Placed::Held { docket: r.docket.clone(), pen: false });
        }
    };
    // R3 (with A1): the run is still wanted.
    tr::run_step(&tr::Run { status: r.status, desired: r.desired, outcome: r.outcome }, &tr::RunEvent::Dispatch, Actor::Scheduler).map_err(|e| anyhow!("{}: {e:?}", r.alias()))?;
    let n: u32 = c.query_row("SELECT COALESCE(MAX(n), 0) + 1 FROM exec_attempts WHERE run_id = ?1", [run.hex()], |x| x.get(0))?;
    let me = AttemptRef { run, n };
    let (placed, kind) = match choice {
        Choice::Worker { worker, kind, note } => {
            let offer = OfferId(cs::new_id());
            let key = match &spec.workspace {
                WorkspaceSpec::Folder { path } => format!("folder:{worker}:{path}"),
                WorkspaceSpec::Git { repo, lineage, .. } => format!("git:{repo}:{}", lineage.clone().unwrap_or_else(|| run.hex())),
            };
            let begin = tr::begin(kind);
            let placement = serde_json::to_string(&note)?;
            cs::insert_attempt(
                c,
                &cs::NewAttempt {
                    run_id: run,
                    n,
                    worker_id: worker,
                    kind,
                    phase: begin.to,
                    offer_id: Some(offer),
                    workspace_key: Some(&key),
                    placement: Some(&placement),
                    at: &at,
                },
            )?;
            cs::allocate(c, me, &cs::slot_class(worker), spec.resources.slots, "provisional", &at)?;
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
            cs::outbox_push(c, &cs::worker_principal(worker), Lane::Run, Some(me), Some(1), body, &at)?;
            (Placed::Offered(me), begin.to)
        }
        Choice::Basic { worker, note, .. } => {
            let begin = tr::begin(AttemptKind::Basic);
            let placement = serde_json::to_string(&note)?;
            cs::insert_attempt(
                c,
                &cs::NewAttempt {
                    run_id: run,
                    n,
                    worker_id: worker,
                    kind: AttemptKind::Basic,
                    phase: begin.to,
                    offer_id: None,
                    workspace_key: None,
                    placement: Some(&placement),
                    at: &at,
                },
            )?;
            (Placed::Basic(me), begin.to)
        }
    };
    let mut next = r.clone();
    next.status = tr::status_of(kind).unwrap_or(RunStatus::Placing);
    next.current_n = Some(n);
    next.queue = None;
    next.outcome = None;
    cs::put_run_moved(c, &r, &next, &at, true)?;
    Ok(placed)
}

/// A queued run waits, saying why: its queue reason, a revision on only
/// when the reason changed.
fn hold(c: &rusqlite::Connection, r: &RunRow, code: ReasonCode, text: String, at: &str) -> Result<()> {
    if r.queue.as_ref().is_some_and(|q| q.code == code) {
        return Ok(());
    }
    let mut next = r.clone();
    next.queue = Some(Queue { code, text, since: at.to_string(), stage: None });
    cs::put_run(c, r, &next, at)?;
    Ok(())
}

/// Drive what's placed: a reserved offer is prepared (A2, then Prepare).
/// M1-B's admission issues the rest as their edges commit: Bind after
/// Prepared (A5), a second Bind after a definite NotCreated (A8a), the
/// Activate once the wrapper registered (A10, from A7's `registered` or the
/// `Bound` after it), Settle after the tracker's end (A19t). True when a
/// command went into the outbox.
pub fn drive(core: &mut Core) -> Result<bool> {
    let prepared = prepare(core)?;
    let activated = activate_withheld(core)?;
    if prepared || activated {
        // Every waiting exchange looks again, each worker's (M2-A).
        core.runs.outbox.notify_waiters();
    }
    Ok(prepared || activated)
}

/// R2-7: a registered wrapper whose Activate A10 withheld, its docket held
/// or closed then, gets it once that lifts: on the next pass after it.
fn activate_withheld(core: &mut Core) -> Result<bool> {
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
        let at = crate::time::now_ms();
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

/// A reserved offer is prepared: Prepare, once.
fn prepare(core: &mut Core) -> Result<bool> {
    core.store.write(|tx| {
        let c = tx.conn();
        let mut st = c.prepare(
            "SELECT a.run_id, a.n, a.offer_id, a.worker_id, a.revision FROM exec_attempts a
             WHERE a.phase = 'reserved' AND a.offer_id IS NOT NULL AND a.worker_id IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM exec_outbox o WHERE o.run_id = a.run_id AND o.n = a.n AND o.body LIKE '%\"type\":\"prepare\"%')",
        )?;
        let rows = st
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, i64>(4)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(st);
        let at = crate::time::now_ms();
        for (run, n, offer, worker, rev) in &rows {
            let me = AttemptRef { run: RunId::parse(run).map_err(|e| anyhow!("{e}"))?, n: *n };
            let body = Command::Prepare(wire::Prepare {
                offer: OfferId::parse(offer).map_err(|e| anyhow!("{e}"))?,
                attempt: me,
                source: None,
                inputs: Vec::new(),
                lease_ms: wire::Tuning::default().prepare_lease_ms,
            });
            let w = WorkerId::parse(worker).map_err(|e| anyhow!("{e}"))?;
            cs::outbox_push(c, &cs::worker_principal(w), Lane::Run, Some(me), Some(*rev as u64), body, &at)?;
        }
        Ok(!rows.is_empty())
    })
}

/// One pass of the loop: place every run that waits, drive what's placed.
/// Returns the basic creates to run, and the dockets whose pen holds a run.
fn pass(core: &mut Core) -> (Vec<AttemptRef>, BTreeSet<String>) {
    let queued: Vec<RunId> = (|| -> Result<Vec<RunId>> {
        let c = core.store.conn();
        let mut st = c.prepare("SELECT run_id FROM exec_runs WHERE status = 'queued' AND desired = 'run' ORDER BY created_at, run_id")?;
        let ids = st.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(ids.iter().filter_map(|i| RunId::parse(i).ok()).collect())
    })()
    .unwrap_or_else(|e| {
        say!("runs: reading the queued runs: {e:#}");
        Vec::new()
    });
    core.runs.held.clear();
    for run in queued {
        if let Err(e) = place(core, run) {
            say!("runs: placing {run}: {e:#}");
        }
    }
    if let Err(e) = drive(core) {
        say!("runs: driving placed runs: {e:#}");
    }
    let Core { runs, store, .. } = core;
    runs.prune(store.conn());
    (std::mem::take(&mut core.runs.basic), core.runs.held.clone())
}

/// The dispatcher's loop, supervised in `serve`: a pass, then wait for a
/// wake (a submit, an admitted edge, a requeue), a change on a docket whose
/// pen holds a run (its return, S8 note), or five seconds.
pub async fn run(shared: Shared) {
    settle_left(&shared);
    let (wake, mut events) = {
        let core = shared.lock();
        (core.runs.wake.clone(), core.events.subscribe())
    };
    loop {
        let (basic, held) = pass(&mut shared.lock());
        for a in basic {
            tokio::spawn(crate::start::basic(shared.clone(), a));
        }
        let tick = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(tick);
        loop {
            tokio::select! {
                _ = wake.notified() => break,
                _ = &mut tick => break,
                ev = events.recv() => match ev {
                    Ok(v) if v["type"] == "docket" && v["docket"].as_str().is_some_and(|d| held.contains(d)) => break,
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => break,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                },
            }
        }
    }
}

// ---- until_bound (§7.1, S6) --------------------------------------------------------

/// V11c: before the loop's first pass, the basic attempts the last boot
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

/// V11c: the current basic attempts in Starting, or in Stopping with no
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

/// M1-F's F4: an embedded attempt that runs, whose live binding has its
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
    let runs = matches!(a.phase, AttemptPhase::Running | AttemptPhase::Waiting | AttemptPhase::Suspended | AttemptPhase::Finishing);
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
        AttemptPhase::Running | AttemptPhase::Waiting | AttemptPhase::Suspended | AttemptPhase::Finishing => {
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

// ---- cancel (N3, §7.3) -------------------------------------------------------------

/// What a cancel does with the agent's pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pane {
    /// Interrupt the agent and keep its terminal: a tracker-owned attempt
    /// that runs ends in the cancel's own commit (A19t), the interrupt after.
    Keep,
    /// Stop it and close its pane (A20); the attempt ends with the proof.
    Close,
}

/// A cancel, as the owner API's `cancel` command carries it (§9.2).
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
    outbox: bool,
}

/// The owner API's (and a controller's) cancel of a run (§7.3's two rows,
/// N3, §4.4): refused when the revision moved (`stale_revision`) or the
/// run ended (`already_ended`); a run still queued ends at once (R2); a
/// tracker-owned attempt that runs, with `Pane::Keep`, ends in this commit
/// (A19t, `canceled`), with its interrupt after; anything else goes to
/// Stopping (A20), and its worker is told (a Cancel on the control lane),
/// or for a basic or attached one the control plane closes its pane after
/// the commit, and the tracker ends it. A second cancel of a stopping run
/// is a no-op.
#[allow(clippy::result_large_err)] // The API's own error body (§3.5).
pub fn cancel(shared: &Shared, by: &Submitter, run: RunId, req: Cancel) -> Result<RunState, ApiError> {
    cancel_locked(&mut shared.lock(), by, run, req)
}

/// The owner API's cancel command: (its 200's bytes, kept by its ID in the
/// cancel's commit, and whether they're a replay).
#[allow(clippy::result_large_err)] // The API's own error body (§3.5).
pub fn cancel_command(shared: &Shared, by: &Submitter, run: RunId, req: Cancel) -> Result<(String, bool), ApiError> {
    let mut core = shared.lock();
    let (_, kept, after) = cancel_in(&mut core, by, run, &req)?;
    finish(&mut core, run, after);
    kept.ok_or_else(|| api_error(ErrorCode::Malformed, "A cancel command needs its command ID."))
}

/// `cancel`, under the hub lock the caller holds (the owner API's checks
/// and the cancel in one hold). Its runtime calls still run off the lock.
#[allow(clippy::result_large_err)] // The API's own error body (§3.5).
pub fn cancel_locked(core: &mut Core, by: &Submitter, run: RunId, req: Cancel) -> Result<RunState, ApiError> {
    let (state, _, after) = cancel_in(core, by, run, &req)?;
    finish(core, run, after);
    Ok(state)
}

#[allow(clippy::result_large_err)]
type Kept = Option<(String, bool)>;

#[allow(clippy::result_large_err)]
fn cancel_in(core: &mut Core, by: &Submitter, run: RunId, req: &Cancel) -> Result<(RunState, Kept, After), ApiError> {
    let signer = core.runs.worker.as_ref().map(|w| w.signer.clone());
    // A pane its cancel keeps: its pending turn goes on the record first, as
    // before any release (M1-D2's `before_release`).
    if req.pane == Pane::Keep
        && let Some(block) = keeps(core.store.conn(), run)
        && let Err(e) = crate::agents::before_release(core, &block)
    {
        say!("runs: {block}'s turn before its cancel: {e:#}");
    }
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
        cancel_tx(tx, s, &r, by, req, signer.as_ref().map(|x| x as &dyn SignReceipt), &mut after)?;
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
fn cancel_tx(tx: &mut Tx<'_>, s: &mut crate::hub::Signer<'_>, r: &RunRow, by: &Submitter, req: &Cancel, receipts: Option<&dyn SignReceipt>, after: &mut After) -> Result<()> {
    let c = tx.conn();
    let at = crate::time::now_ms();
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
    // V11: a run already canceled is a no-op, in every phase. V13a: it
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
    // N3: a tracker-owned attempt that runs, its pane kept: it ends in this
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
    // A20: Stopping. The cancel commits first (§4.4).
    let step = tr::step(&a.attempt(), &Event::Cancel, by.actor()).map_err(|e| {
        let mut api = api_error(ErrorCode::InvalidState, format!("{}.{} can't be canceled while it's {} ({:?}).", r.alias(), a.n, cs::word(&a.phase), e.reason));
        api.revision = Some(r.revision);
        Refused(api)
    })?;
    let mut want = r.clone();
    want.desired = Desired::Cancel;
    // A20u keeps the attempt's phase (V11a): the run's `desired` is its
    // change, written here (rev +1).
    if step.edge == Edge::A20u {
        want = cs::put_run(c, r, &want, &at)?;
    }
    let reason_code = if matches!(by, Submitter::Controller(_)) { ReasonCode::CanceledByController } else { ReasonCode::CanceledByOwner };
    let applied = admit::apply(tx, s, &want, &a, step, Effects { reason: Some(reason_code), by: Some(who), ..Default::default() })?;
    if a.kind.dispatched()
        && let Some(w) = a.worker_id
    {
        // An agent that never ran has no pane to keep.
        let close = req.pane == Pane::Close || !matches!(a.phase, AttemptPhase::Running | AttemptPhase::Waiting | AttemptPhase::Suspended | AttemptPhase::Unknown);
        let body = Command::Cancel(wire::Cancel { attempt: a.attempt_ref(), generation: binding.as_ref().map(|b| b.generation), reason: reason_code, close_pane: close });
        cs::outbox_push(tx.conn(), &cs::worker_principal(w), Lane::Control, Some(a.attempt_ref()), Some(applied.attempt.revision), body, &at)?;
        after.outbox = true;
    } else if let Some((session, block)) = pane {
        // A basic or attached run: the control plane closes the pane after
        // the commit, and the tracker ends the attempt (N3).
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
fn finish(core: &mut Core, run: RunId, after: After) {
    for b in &after.forget {
        core.agents.by_block.remove(b);
    }
    if !after.forget.is_empty() {
        core.live_changed();
    }
    if after.outbox {
        core.runs.outbox.notify_waiters();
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

/// A forced pen move (§7.4's last sentence): every attempt on `docket`
/// that blocks it is canceled (A20), its pane closed, under the hub lock
/// the move holds. The aliases canceled (`D-12/r2.1`), for its reply.
/// `fleet::pen` calls it.
pub fn cancel_blocking(core: &mut Core, docket: &str) -> Result<Vec<String>> {
    let blocking: Vec<(RunId, String)> = {
        let c = core.store.conn();
        let mut out = Vec::new();
        for r in cs::runs_on(c, docket)? {
            for a in cs::attempts(c, r.run_id)? {
                if tr::blocks_pen(a.phase, a.kind) && r.current_n == Some(a.n) {
                    out.push((r.run_id, format!("{}.{}", r.alias(), a.n)));
                }
            }
        }
        out
    };
    let mut done = Vec::new();
    for (run, alias) in blocking {
        let req = Cancel::plain(Pane::Close, Some(format!("{docket}'s pen was given with force")));
        match cancel_in(core, &Submitter::Owner, run, &req) {
            Ok((_, _, after)) => {
                finish(core, run, after);
                done.push(alias);
            }
            Err(e) => say!("runs: {alias} wasn't canceled for {docket}'s pen move: {}", e.message),
        }
    }
    Ok(done)
}

/// Before `docket` is shared (§6.4, N9; V11d): each live run on it whose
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
                finish(core, run, after);
                done.push(alias);
            }
            Err(e) => say!("runs: {alias} wasn't canceled as {docket} was shared: {}", e.message),
        }
    }
    Ok(done)
}

/// An attempt's pane whatever its binding's state, once it has a block:
/// (session, block).
pub fn pane_of(c: &rusqlite::Connection, a: AttemptRef) -> Result<Option<(String, String)>> {
    Ok(cs::binding_of(c, a)?.and_then(|b| Some((b.session.unwrap_or_default(), b.block?))))
}

/// Whether the cancel a canceled attempt already had asked to close its
/// pane: an embedded one's Cancel says so; a basic or attached attempt
/// still live after a cancel had one that closed (a `keep_pane` one of a
/// followed pane ends it in its own commit, N3).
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

/// How long a share waits for the runs it canceled to end (V11d): a basic
/// create's wait, and a margin.
pub const SHARE_WAIT: Duration = Duration::from_secs(45);

/// V13d, before `docket` becomes a shared docket's alias (N9: a shared
/// docket has no runs). It judges what's live, not what it canceled, under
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

/// V13d step 4, in the same lock hold that makes the alias: everything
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

/// Whether `docket` can still be shared from here: its pen here, and not
/// shared meanwhile.
fn share_ready(core: &Core, docket: &str) -> std::result::Result<(), String> {
    if let Some(h) = core.pen_away(docket) {
        return Err(format!("{docket} wasn't shared: its pen went to {h} meanwhile. Its runs' cancels stand"));
    }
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

/// V11d: a basic run left Unknown by a share's wait ends `lost` (A28, as the
/// owner's `mark_lost`), held until absence proof, `via: share`. Only a
/// run at `desired = cancel` (V13d).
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

// ---- the owner API's dispatcher (§9, M1-E's seam) ---------------------------------------

/// `control::api::Dispatch` on this dispatcher: the owner API's submit,
/// cancel and retry go through the same entry points as every other
/// surface (§7.1).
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

    fn place(&self, tx: &mut Tx<'_>, s: &mut crate::hub::Signer<'_>, run: RunId) -> Result<Placed> {
        place_tx(tx, s, run)
    }

    fn wake(&self, shared: &Shared, run: RunId, placed: Placed) {
        let mut core = shared.lock();
        after_place(&mut core, run, placed);
        core.runs.wake();
    }
}
