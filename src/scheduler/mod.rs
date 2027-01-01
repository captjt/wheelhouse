//! The scheduler: four stages over every queued run at once. **Eligibility**
//! (rows 0 to 16), then **rank**, with fairness deciding whose turn it is and
//! account permits; `control::dispatch` **reserves** what the plan
//! proposes, rechecking each offer as it commits, and **explain** answers
//! "why isn't my run placed?" as data.
//!
//! Everything here is pure: no I/O, no clock, no lock. The same snapshot,
//! demand and `Fair` give the same plan. It imports `crate::execution` and
//! `sha2` only; a test holds it to that.

use std::collections::{BTreeMap, BTreeSet};

use sha2::{Digest as _, Sha256};

use crate::execution::codes::ReasonCode;
use crate::execution::ids::{EnrollmentGen, Id128, ProviderId, Revision, RunId, WorkerId};
use crate::execution::placement::{CandidateView, Explanation, PermitView, QueueView, Stage};
use crate::execution::spec::{AgentApp, IsolationMode, Placement, Priority, RoleKind, RunSpec, WorkspaceSpec};
use crate::execution::state::{PlacementNote, RunStatus};
use crate::execution::transition::AttemptKind;
use crate::execution::wire::PoolOffer;
use crate::execution::worker::{Capabilities, Grant, RuntimeKind, TrustClass, WorkerKind, WorkerState};

#[cfg(test)]
pub(crate) mod fixtures;
#[cfg(test)]
mod tests;

/// A candidate's place in the order: defined in `src/execution/placement.rs`,
/// since the explanation carries it, and re-exported here.
pub use crate::execution::placement::Rank;

// ---- types -------------------------------------------------------------------

/// Who a queued run competes with for its turn. Stored as `exec_runs.project`.
/// `repo:<owner>/<name>` for a Git workspace, or for a folder inside a repo
/// Build or Review has configured (`checks::target`'s rule, src/checks.rs:45);
/// `folder:<canonical path>` for any other folder. Decided at accept.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProjectKey(pub String);

impl ProjectKey {
    /// For people: the repo or the folder, without its kind.
    pub fn shown(&self) -> &str {
        self.0.strip_prefix("repo:").or_else(|| self.0.strip_prefix("folder:")).unwrap_or(&self.0)
    }
}

/// A fairness flow: one project's runs of one role kind.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FlowKey {
    pub project: ProjectKey,
    pub role: RoleKind,
}

/// One queued run, as the scheduler sees it.
#[derive(Clone, Debug)]
pub struct Demand {
    pub run: RunId,
    pub revision: Revision,
    #[allow(dead_code)] // a snapshot field: the explanation's, and M4's
    pub docket: String,
    pub spec: RunSpec,       // `exec_runs.spec`, normalized
    pub project: ProjectKey, // `exec_runs.project`
    pub queue_seq: u64,      // `exec_runs.queue_seq`: the order it entered Queued
    pub waited_ms: u64,      // now − `exec_runs.queued_at`, the control plane's own clock (never `queue_since`, which moves when the reason does)
    #[doc = "the submitting endpoint's worker, for `auto`"]
    pub origin: Option<WorkerId>, // `exec_runs.origin_worker`
    /// M4: the worker that holds its writable lineage's workspace.
    pub lineage_home: Option<WorkerId>,
    /// M4: the old home to exclude while a writable lineage is `moving`.
    pub lineage_exclude: Option<WorkerId>,
    /// M4: when a writable lineage is `parked`, row 11 fails for every
    /// candidate with its park reason.
    pub lineage_parked: Option<ReasonCode>,
    /// M4: true while a writable lineage is `moving` and must land on a
    /// worker that supports both `writable` and `bundles`.
    pub lineage_moving: bool,
    /// M4: the protocol features its role needs (`exec_runs.policy.features`); empty for M3's runs.
    pub needs: BTreeSet<String>,
    /// Workers that declined, or failed to prepare, this run's attempts, from
    /// `exec_attempts` (`worker_id`, `end_reason`, `ended_at`): row 0.
    pub declined: Vec<Declined>,
    /// The workspace key it needs while it waits, for `Snapshot::locked` (M4's writable lineages).
    pub writer_key: Option<String>,
    /// Per-run override of provider pools opted into `Placement::Auto` (when `Some`, overrides `Snapshot::auto_pools`).
    pub auto_pools: Option<BTreeSet<String>>,
}

/// One earlier attempt of the run that a worker declined or couldn't prepare.
#[derive(Clone, Debug)]
pub struct Declined {
    pub worker: WorkerId,
    #[allow(dead_code)] // a snapshot field: what a person reads in the explanation
    pub reason: ReasonCode,
    pub permanent: bool, // the Declined or PrepareFailed said so
    pub ago_ms: u64,     // since its `ended_at`, on Facts' clock
}

/// A fixed-capacity worker (an enrolled host, the embedded worker, a
/// sandbox once its provider reserved it).
#[derive(Clone, Debug)]
pub struct Candidate {
    pub worker: WorkerId,
    pub label: String,
    pub kind: WorkerKind,
    pub state: WorkerState,
    #[allow(dead_code)] // a snapshot field: M4's commands name it
    pub enrollment: EnrollmentGen,
    pub revision: u64, // `exec_workers.revision`, for the recheck
    /// `LinkFacts.since_last_exchange_ms < stale_after_ms`; the embedded worker:
    /// `Facts.embedded_linked`.
    pub reachable: bool,
    pub grant: Grant,
    pub caps: Option<Capabilities>, // its last Register's; none: never registered
    pub minor: u16,                 // the protocol minor its session negotiated
    pub features: BTreeSet<String>, // its session's negotiated features (`Welcome.features`)
    /// min(grant.max_slots, caps.limits.slots), each 0 or `u32::MAX` read as
    /// unlimited; `u32::MAX` is unlimited.
    pub slots: u32,
    pub charged: u32,
    pub unmanaged: u32,            // `LinkFacts.capacity`'s `unmanaged_agents`; 0 before its first report
    pub preparing: u32,            // its attempts in Offered, Reserved or Preparing
    pub disk_free_mb: Option<u64>, // its last report; none (or a reported 0) is unknown, which passes row 12
    /// Repos it can prepare from a local clone: `WorkspaceCaps.repos`.
    pub repos: BTreeSet<String>,
}

/// A provider's pool: elastic capacity (`Capacity::Elastic`).
/// M3 has its type and `eligible_pool`'s unit tests; M5 places on it.
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct PoolCandidate {
    pub provider: ProviderId,
    pub label: String,      // the provider's: `yard`
    pub pool: String,       // `yard:rex-claude`
    pub state: WorkerState, // the provider's
    pub reachable: bool,
    pub grant: Grant,     // the provider's: its `pools` say which of its pools may be used
    pub offer: PoolOffer, // Capabilities, affinity, max
    pub charged: u32,     // allocations on `pool:<provider>:<pool>`
    pub preparing: u32,
}

/// A host pool an owner defined.
#[derive(Clone, Debug)]
pub struct HostPool {
    #[allow(dead_code)] // a snapshot field: the map's key too
    pub name: String,
    pub generation: u64, // `exec_pools.generation`: a re-created pool is a new one
    pub revision: u64,   // `exec_pools.revision`, for the recheck
    pub projects: BTreeSet<String>,
    pub roles: BTreeSet<RoleKind>,
}

/// An account whose concurrent agents are limited: a provider permit.
#[derive(Clone, Debug)]
pub struct Account {
    pub name: String, // `claude`, `codex-team`
    pub apps: BTreeSet<AgentApp>,
    pub workers: BTreeSet<String>, // worker labels, or `*`
    pub max: u32,
    pub charged: u32, // allocations on `permit:<name>`
}

impl Account {
    /// It applies to a run of `app` on the worker labeled `label`.
    pub fn applies(&self, app: AgentApp, label: &str) -> bool {
        self.apps.contains(&app) && (self.workers.contains("*") || self.workers.contains(label))
    }
}

/// The scheduler's settings, read once per pass. Not the wire's
/// `Tuning`, which the Welcome carries: this one stays in `src/scheduler/`.
#[derive(Clone, Debug)]
pub struct Tuning {
    pub interactive_reserve: u32,        // 1
    pub max_offers_per_pass: u32,        // 64
    pub max_preparing: u32,              // 4 per worker with finite slots, or pool; none for unlimited
    pub normal_ages_ms: u64,             // 600_000: normal waits like interactive after 10 min
    pub background_ages_ms: u64,         // 1_800_000: background like normal after 30 min, interactive after 40
    pub project_max_active: Option<u32>, // none: no cap
    pub min_disk_mb: u64,                // 2_048
    pub declined_for_ms: u64,            // 600_000: row 0
}

impl Default for Tuning {
    /// The scheduler's defaults.
    fn default() -> Self {
        Tuning {
            interactive_reserve: 1,
            max_offers_per_pass: 64,
            max_preparing: 4,
            normal_ages_ms: 600_000,
            background_ages_ms: 1_800_000,
            project_max_active: None,
            min_disk_mb: 2_048,
            declined_for_ms: 600_000,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub embedded: Option<WorkerId>, // as in M1
    pub workers: Vec<Candidate>,
    pub pools: Vec<PoolCandidate>,
    pub host_pools: BTreeMap<String, HostPool>,
    pub accounts: Vec<Account>,
    pub runtimes: BTreeMap<String, WorkerId>, // as in M1
    pub hosts: BTreeMap<String, String>,      // as in M1
    /// Live attempts per project (not Ended, or held), for `project_max_active`.
    pub active: BTreeMap<ProjectKey, u32>,
    /// Non-folder workspace keys an attempt not Ended, or `held`, holds.
    pub locked: BTreeSet<String>,
    /// Global provider pools (`<provider>:<pool>`) explicitly opted into `Placement::Auto`.
    /// Empty by default so `--auto` never routes to provider sandboxes unless opted in.
    pub auto_pools: BTreeSet<String>,
    pub tuning: Tuning,
}

/// What fairness remembers between passes: memory only (`Runs::fair`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Fair {
    pub clock: u64,                     // +1 per placement
    pub served: BTreeMap<FlowKey, u64>, // the clock when the flow last placed a run
}

#[derive(Clone, Debug)]
pub struct Plan {
    pub offers: Vec<Planned>, // commit order
    pub waits: Vec<Wait>,     // every other run in the demand
    pub fair: Fair,           // kept only for what commits
}

#[derive(Clone, Debug)]
pub struct Planned {
    pub run: RunId,
    pub revision: Revision,
    pub to: Destination,
    pub slots: u32,
    #[allow(dead_code)] // commit charges the accounts as they're set then
    pub permits: Vec<String>, // accounts charged, one permit each
    pub flow: FlowKey,
    pub effective: Priority, // after aging: the recheck applies row 14 with it
    #[allow(dead_code)] // a snapshot field: the explanation shows it
    pub rank: Rank, // of the chosen candidate
    pub note: PlacementNote, // as `exec_attempts.placement`
}

/// Named so it isn't `spec::Target` or the placement picker's `PlacementTarget`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Destination {
    Worker {
        worker: WorkerId,
        kind: AttemptKind,
    }, // A1 to a fixed worker
    #[allow(dead_code)] // M5
    Pool {
        provider: ProviderId,
        pool: String,
    }, // A1 with ReserveCapacity
    Basic {
        worker: WorkerId,
    }, // A30, as in M1
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wait {
    pub run: RunId,
    pub revision: Revision,
    pub code: ReasonCode, // `exec_runs.queue_code`
    pub text: String,     // `exec_runs.queue_text`
}

/// Why a run is refused before it's accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// 422 `invalid_spec`.
    Invalid(String),
    /// 409 `runtime_enrolled`.
    RuntimeEnrolled(String),
}

// ---- small rules -------------------------------------------------------------------

/// A worker's slots are unlimited: 0 or `u32::MAX`.
pub fn unlimited(slots: u32) -> bool {
    slots == 0 || slots == u32::MAX
}

/// A worker's effective slots: the smaller of its grant's and its
/// own, each 0 or `u32::MAX` read as unlimited; `u32::MAX` when both are.
pub fn effective_slots(grant_max: u32, caps_slots: Option<u32>) -> u32 {
    let g = if unlimited(grant_max) { u32::MAX } else { grant_max };
    let c = caps_slots.map_or(u32::MAX, |s| if unlimited(s) { u32::MAX } else { s });
    g.min(c)
}

/// Aging: the class a run waits in after `waited_ms`.
pub fn effective(priority: Priority, waited_ms: u64, t: &Tuning) -> Priority {
    match priority {
        Priority::Interactive => Priority::Interactive,
        Priority::Normal if waited_ms >= t.normal_ages_ms => Priority::Interactive,
        Priority::Normal => Priority::Normal,
        Priority::Background if waited_ms >= t.background_ages_ms.saturating_add(t.normal_ages_ms) => Priority::Interactive,
        Priority::Background if waited_ms >= t.background_ages_ms => Priority::Normal,
        Priority::Background => Priority::Background,
    }
}

/// The rank's tie: the first 8 bytes of `SHA-256("wh-rank/v1\n" || run || "\n" || worker)`,
/// as 16 lowercase hex digits. For a pool, `worker` is the provider's id.
pub fn tie(run: RunId, worker: Id128) -> String {
    let mut h = Sha256::new();
    h.update(b"wh-rank/v1\n");
    h.update(run.hex().as_bytes());
    h.update(b"\n");
    h.update(worker.hex().as_bytes());
    h.finalize()[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// The display score; ordering never reads it.
pub fn score(r: &Rank) -> u32 {
    u32::from(r.affinity) * 100 + u32::from(r.free_permille) / 20 + if r.origin { 10 } else { 0 }
}

/// The stage a wait's code belongs to.
pub fn stage_of(code: ReasonCode) -> Stage {
    match code {
        ReasonCode::NoCapacity | ReasonCode::InteractiveReserve | ReasonCode::PreparingFull | ReasonCode::ProjectCap => Stage::Capacity,
        ReasonCode::PermitExhausted => Stage::Permits,
        ReasonCode::ProviderQueued => Stage::Provider,
        ReasonCode::FairShare => Stage::Queue,
        ReasonCode::PenAway | ReasonCode::DocketNotWritable | ReasonCode::DocketHeld | ReasonCode::DocketClosed => Stage::Held,
        _ => Stage::Eligibility,
    }
}

/// The class a wait's code is stored by: the capacity class
/// (`fair_share`, `no_capacity`, `permit_exhausted`, `interactive_reserve`,
/// `project_cap`) is one, every other code its own. A stored wait is
/// written only when its class changes, so a run that waits on capacity
/// keeps the first such code it was given and its revision doesn't churn
/// pass after pass; the explanation always shows the live code.
pub fn same_wait(stored: ReasonCode, now: ReasonCode) -> bool {
    let capacity = |c| matches!(c, ReasonCode::FairShare | ReasonCode::NoCapacity | ReasonCode::PermitExhausted | ReasonCode::InteractiveReserve | ReasonCode::ProjectCap);
    stored == now || (capacity(stored) && capacity(now))
}

/// The protocol minor that carries a feature: minor 0's is
/// `activation.exec_gate`, minor 1's are M4's seven features.
fn minor_of(feature: &str) -> u16 {
    crate::execution::wire::feature_minor(feature)
}

/// A Git pattern of a grant or a host pool: `*`, `owner/*`, `owner/name`.
fn matches_repo(pattern: &str, repo: &str) -> bool {
    let (p, r) = (pattern.trim().to_ascii_lowercase(), repo.to_ascii_lowercase());
    match p.as_str() {
        "*" => true,
        p if p.ends_with("/*") => r.split_once('/').is_some_and(|(o, _)| o == &p[..p.len() - 2]),
        p => p == r,
    }
}

fn app_words(app: AgentApp) -> &'static str {
    match app {
        AgentApp::ClaudeCode => "Claude Code",
        AgentApp::Codex => "Codex",
        AgentApp::Agy => "Antigravity",
        AgentApp::Pi => "Pi",
    }
}

fn mode_word(m: IsolationMode) -> &'static str {
    match m {
        IsolationMode::Isolated => "isolated",
        IsolationMode::Writable => "writable",
        IsolationMode::Blind => "blind",
    }
}

fn role_word(r: RoleKind) -> &'static str {
    match r {
        RoleKind::Agent => "agent",
        RoleKind::Reviewer => "reviewer",
        RoleKind::Checker => "checker",
        RoleKind::Builder => "builder",
        RoleKind::Helper => "helper",
    }
}

fn requires_of(spec: &RunSpec) -> BTreeSet<String> {
    match &spec.placement {
        Placement::Auto { requires } | Placement::Pin { requires, .. } | Placement::Pool { requires, .. } => requires.clone(),
        Placement::Basic { .. } => BTreeSet::new(),
    }
}

/// The worker whose runtime a basic host's Rex is, if it's enrolled.
fn enrolled(snap: &Snapshot, host: &str) -> Option<WorkerId> {
    let id = snap.hosts.get(host).filter(|id| !id.is_empty())?;
    snap.runtimes.get(id).copied()
}

fn label_of(snap: &Snapshot, w: WorkerId) -> String {
    snap.workers.iter().find(|c| c.worker == w).map(|c| c.label.clone()).unwrap_or_else(|| w.short())
}

/// Where a placement note says the run went: `This Mac` for the embedded worker.
fn place_word(c: &Candidate) -> String {
    if c.kind == WorkerKind::Embedded { "This Mac".into() } else { c.label.clone() }
}

fn kind_of(c: &Candidate) -> AttemptKind {
    match c.kind {
        WorkerKind::Embedded => AttemptKind::Embedded,
        WorkerKind::Host | WorkerKind::Sandbox => AttemptKind::Remote,
    }
}

// ---- check (before accept) ---------------------------------------------------------

/// What's refused outright, before the accept transaction: a pool nobody
/// defined, and a basic start on a Rex an enrolled worker drives.
pub fn check(snap: &Snapshot, spec: &RunSpec) -> Result<(), Refusal> {
    match &spec.placement {
        Placement::Pool { pool, .. } => {
            if snap.host_pools.contains_key(pool) || snap.pools.iter().any(|p| p.pool == *pool) {
                Ok(())
            } else {
                Err(Refusal::Invalid(format!("There's no pool `{pool}`.")))
            }
        }
        Placement::Basic { host } => match enrolled(snap, host) {
            Some(w) => Err(Refusal::RuntimeEnrolled(format!(
                "{host}'s Rex is enrolled as {}'s worker: one driver per Rex. Start the agent on that worker instead (wh run start --on {}).",
                label_of(snap, w),
                label_of(snap, w)
            ))),
            None => Ok(()),
        },
        _ => Ok(()),
    }
}

// ---- eligibility -------------------------------------------------------------

/// A failing row: its number (0 to 16) and its code.
type Fail = (u8, ReasonCode);

/// Rows 3 to 11 for a run's spec on a candidate: what its grant, its pool
/// and its capabilities allow. Shared by `eligible` and `any_other`.
#[allow(clippy::too_many_arguments)]
fn grant_and_caps(
    spec: &RunSpec,
    c: &Candidate,
    pool: Option<&HostPool>,
    embedded: Option<WorkerId>,
    needs: &BTreeSet<String>,
    locked: bool,
    lineage_home: Option<WorkerId>,
    lineage_exclude: Option<WorkerId>,
    lineage_parked: Option<ReasonCode>,
    lineage_moving: bool,
) -> Vec<Fail> {
    let mut out = Vec::new();
    // 3: pin, pool. X6: sandbox workers never match Auto or host pools.
    let in_place = match &spec.placement {
        Placement::Pin { worker, .. } => *worker == c.worker,
        Placement::Pool { pool: name, .. } => c.kind != WorkerKind::Sandbox && pool.is_some() && c.grant.pools.contains(name),
        Placement::Auto { .. } => c.kind != WorkerKind::Sandbox,
        Placement::Basic { .. } => false,
    };
    if !in_place {
        out.push((3, ReasonCode::NotInPool));
    }
    // 4: role.
    let role = spec.role.kind;
    if !c.grant.roles.contains(&role) || pool.is_some_and(|p| !p.roles.is_empty() && !p.roles.contains(&role)) {
        out.push((4, ReasonCode::GrantRole));
    }
    // 5: project.
    let project_ok = match &spec.workspace {
        WorkspaceSpec::Git { repo, .. } => {
            c.grant.projects.iter().any(|p| matches_repo(p, repo)) && pool.is_none_or(|p| p.projects.is_empty() || p.projects.iter().any(|x| matches_repo(x, repo)))
        }
        WorkspaceSpec::Folder { .. } => c.grant.trust == TrustClass::Owner,
    };
    if !project_ok {
        out.push((5, ReasonCode::GrantProject));
    }
    // 6: protocol.
    if needs.iter().any(|f| !c.features.contains(f) || c.minor < minor_of(f)) {
        out.push((6, ReasonCode::MissingFeature));
    }
    let requires = requires_of(spec);
    // A worker whose capabilities aren't known (it never registered with
    // them) is judged as M1 and M2 judged it: rows 7 to 10 pass, and a
    // folder needs only its grant's owner trust (row 5). A Git workspace
    // needs its modes and clones known.
    let caps = c.caps.as_ref();
    // 7: platform.
    let platform_ok = requires.iter().all(|r| match (r.strip_prefix("os:"), r.strip_prefix("arch:")) {
        (Some(os), _) => caps.is_none_or(|k| k.os.eq_ignore_ascii_case(os)),
        (_, Some(arch)) => caps.is_none_or(|k| k.arch.eq_ignore_ascii_case(arch)),
        _ => true,
    });
    if !platform_ok {
        out.push((7, ReasonCode::OsMismatch));
    }
    // 8: tools and labels.
    let tools_ok = requires.iter().filter(|r| !r.starts_with("os:") && !r.starts_with("arch:")).all(|r| match r.strip_prefix("label:") {
        Some(l) => c.grant.labels.contains(l),
        None => caps.is_none_or(|k| k.tools.contains(r)),
    });
    if !tools_ok {
        out.push((8, ReasonCode::MissingTool));
    }
    // 9: agent.
    let agent_ok = caps.is_none_or(|k| k.agents.iter().any(|a| a.app == spec.agent.app && spec.agent.model.as_ref().is_none_or(|m| a.models.is_empty() || a.models.contains(m))));
    if !agent_ok {
        out.push((9, ReasonCode::MissingAgent));
    }
    // 10: runtime.
    if !caps.is_none_or(|k| k.runtimes.iter().any(|r| r.kind == RuntimeKind::Rex && r.coverage)) {
        out.push((10, ReasonCode::RuntimeUnavailable));
    }
    // 11: workspace. A locked writer key or parked lineage fails it for every candidate.
    if locked {
        out.push((11, ReasonCode::WorkspaceLocked));
    }
    if let Some(park) = lineage_parked {
        out.push((11, park));
    }
    match &spec.workspace {
        WorkspaceSpec::Folder { .. } => {
            // A folder is on one Mac: pinned to it. A run queued before
            // M3 with `auto` keeps M1's meaning: the embedded worker.
            let here = match &spec.placement {
                Placement::Pin { worker, .. } => *worker == c.worker,
                Placement::Auto { .. } => embedded == Some(c.worker),
                _ => false,
            };
            if !(caps.is_none_or(|k| k.workspace.folder) && here) {
                out.push((11, ReasonCode::UnsupportedMode));
            }
        }
        WorkspaceSpec::Git { repo, mode, .. } => {
            if !caps.is_some_and(|k| k.workspace.modes.contains(mode)) || (lineage_moving && !caps.is_some_and(|k| k.workspace.bundles)) {
                out.push((11, ReasonCode::UnsupportedMode));
            } else if !c.repos.contains(repo) && !caps.is_some_and(|k| k.workspace.bundles) {
                out.push((11, ReasonCode::NoSource));
            }
            if lineage_moving && !c.features.contains("checkpoints.v1") {
                out.push((11, ReasonCode::MissingFeature));
            }
            if lineage_home.is_some_and(|h| h != c.worker) || lineage_exclude.is_some_and(|ex| ex == c.worker) {
                out.push((11, ReasonCode::WorkspaceLocked));
            }
        }
    }
    out
}

/// Row 1: the worker's state.
fn state_row(c: &Candidate) -> Option<Fail> {
    match c.state {
        WorkerState::Active => None,
        WorkerState::Draining => Some((1, ReasonCode::WorkerDraining)),
        WorkerState::Quarantined | WorkerState::Revoked => Some((1, ReasonCode::WorkerQuarantined)),
    }
}

/// The host pool a run's placement names, if it names one.
fn host_pool<'a>(snap: &'a Snapshot, spec: &RunSpec) -> Option<&'a HostPool> {
    match &spec.placement {
        Placement::Pool { pool, .. } => snap.host_pools.get(pool),
        _ => None,
    }
}

/// Rows 1 to 11 for a run on a candidate.
fn rows_1_to_11(snap: &Snapshot, d: &Demand, c: &Candidate) -> Vec<Fail> {
    let mut out: Vec<Fail> = state_row(c).into_iter().collect();
    if !c.reachable {
        out.push((2, ReasonCode::WorkerUnreachable));
    }
    let locked = d.writer_key.as_ref().is_some_and(|k| snap.locked.contains(k));
    out.extend(grant_and_caps(&d.spec, c, host_pool(snap, &d.spec), snap.embedded, &d.needs, locked, d.lineage_home, d.lineage_exclude, d.lineage_parked, d.lineage_moving));
    out
}

/// Row 0: an earlier attempt of this run that this worker declined or
/// couldn't prepare, permanently or under `declined_for_ms` ago.
fn declined_here(d: &Demand, c: &Candidate, t: &Tuning) -> bool {
    d.declined.iter().any(|x| x.worker == c.worker && (x.permanent || x.ago_ms < t.declined_for_ms))
}

/// Rows 0 to 12, the static ones, for every candidate the placement allows:
/// (candidate index, its failing rows). Row 0 isn't applied to a pin, nor
/// to the run's only candidate passing rows 1 to 11.
fn static_rows(snap: &Snapshot, d: &Demand) -> Vec<(usize, Vec<Fail>)> {
    let allowed: Vec<usize> = match &d.spec.placement {
        Placement::Pin { worker, .. } => snap.workers.iter().position(|c| c.worker == *worker).into_iter().collect(),
        Placement::Auto { .. } => (0..snap.workers.len()).filter(|&i| snap.workers[i].kind != WorkerKind::Sandbox).collect(),
        Placement::Pool { pool, .. } if pool.contains(':') => Vec::new(),
        Placement::Pool { .. } => (0..snap.workers.len()).filter(|&i| snap.workers[i].kind != WorkerKind::Sandbox).collect(),
        Placement::Basic { .. } => Vec::new(),
    };
    let base: Vec<(usize, Vec<Fail>)> = allowed.into_iter().map(|i| (i, rows_1_to_11(snap, d, &snap.workers[i]))).collect();
    let passing: Vec<usize> = base.iter().filter(|(_, f)| f.is_empty()).map(|(i, _)| *i).collect();
    let pinned = matches!(d.spec.placement, Placement::Pin { .. });
    base.into_iter()
        .map(|(i, mut f)| {
            let c = &snap.workers[i];
            let sole = passing.len() == 1 && passing[0] == i;
            if !pinned && !sole && declined_here(d, c, &snap.tuning) {
                f.insert(0, (0, ReasonCode::DeclinedHere));
            }
            if c.disk_free_mb.is_some_and(|n| n > 0 && n < snap.tuning.min_disk_mb) {
                f.push((12, ReasonCode::DiskLow));
            }
            (i, f)
        })
        .collect()
}

/// What a pass has charged beyond its snapshot.
#[derive(Clone, Debug)]
struct Load {
    /// Per worker: charged, and preparing, with this pass's placements.
    charged: Vec<u32>,
    preparing: Vec<u32>,
    /// Per provider pool: charged, and preparing, with this pass's placements.
    pool_charged: Vec<u32>,
    pool_preparing: Vec<u32>,
    /// Per account: charged with this pass's.
    permits: Vec<u32>,
    active: BTreeMap<ProjectKey, u32>,
    /// Writer keys this pass placed a run on: a second writer of one
    /// lineage waits `workspace_locked`.
    locked: BTreeSet<String>,
}

impl Load {
    fn of(snap: &Snapshot) -> Self {
        Load {
            charged: snap.workers.iter().map(|c| c.charged).collect(),
            preparing: snap.workers.iter().map(|c| c.preparing).collect(),
            pool_charged: snap.pools.iter().map(|p| p.charged).collect(),
            pool_preparing: snap.pools.iter().map(|p| p.preparing).collect(),
            permits: snap.accounts.iter().map(|a| a.charged).collect(),
            active: snap.active.clone(),
            locked: BTreeSet::new(),
        }
    }

    fn used(&self, snap: &Snapshot, i: usize) -> u32 {
        self.charged[i].saturating_add(snap.workers[i].unmanaged)
    }

    /// Room on worker `i` after a run of `slots`, saturating at 0.
    fn free_after(&self, snap: &Snapshot, i: usize, slots: u32) -> u32 {
        snap.workers[i].slots.saturating_sub(self.used(snap, i)).saturating_sub(slots)
    }
}

/// Rows 13 to 16, given what this pass placed before.
fn dynamic_rows(snap: &Snapshot, d: &Demand, i: usize, eff: Priority, load: &Load) -> Vec<Fail> {
    let c = &snap.workers[i];
    let t = &snap.tuning;
    let want = d.spec.resources.slots;
    let mut out = Vec::new();
    let open = unlimited(c.slots);
    // 13: slots.
    if !open && c.slots.saturating_sub(load.used(snap, i)) < want {
        out.push((13, ReasonCode::NoCapacity));
    }
    // 14: the interactive reserve.
    if eff != Priority::Interactive && !open && c.slots > t.interactive_reserve && load.free_after(snap, i, want) < t.interactive_reserve {
        out.push((14, ReasonCode::InteractiveReserve));
    }
    // 15: preparing.
    if !open && load.preparing[i] >= t.max_preparing {
        out.push((15, ReasonCode::PreparingFull));
    }
    // 16: permits.
    if snap.accounts.iter().enumerate().any(|(k, a)| a.applies(d.spec.agent.app, &c.label) && load.permits[k] >= a.max) {
        out.push((16, ReasonCode::PermitExhausted));
    }
    out
}

/// The rank of worker `i` for a run, given this pass's placements;
/// `tie` is its hash (computed once per run and worker).
fn rank_at(snap: &Snapshot, d: &Demand, i: usize, load: &Load, tie: &str) -> Rank {
    let c = &snap.workers[i];
    let affinity = if d.lineage_home == Some(c.worker) {
        2
    } else if matches!(&d.spec.workspace, WorkspaceSpec::Git { repo, .. } if c.repos.contains(repo)) {
        1
    } else {
        0
    };
    let origin = matches!(d.spec.placement, Placement::Auto { .. }) && d.origin == Some(c.worker);
    let free_permille = if unlimited(c.slots) { 1000 } else { (u64::from(load.free_after(snap, i, d.spec.resources.slots)) * 1000 / u64::from(c.slots)).min(1000) as u16 };
    Rank { affinity, origin, free_permille, tie: tie.to_string() }
}

/// A candidate's rank, against the snapshot as it is.
#[cfg_attr(not(test), allow(dead_code))] // the scheduler's API: the tests and M5 call it
pub fn rank(d: &Demand, c: &Candidate) -> Rank {
    let snap = Snapshot { workers: vec![c.clone()], ..Default::default() };
    rank_at(&snap, d, 0, &Load::of(&snap), &tie(d.run, c.worker.0))
}

/// Whether a candidate can take the run now, against the snapshot
/// as it is; every failing row's code, in order, when it can't.
#[cfg_attr(not(test), allow(dead_code))] // the scheduler's API: the tests and M5 call it
pub fn eligible(snap: &Snapshot, d: &Demand, c: &Candidate) -> Result<(), Vec<ReasonCode>> {
    let mut s = snap.clone();
    let i = match s.workers.iter().position(|x| x.worker == c.worker) {
        Some(i) => {
            s.workers[i] = c.clone();
            i
        }
        None => {
            s.workers.push(c.clone());
            s.workers.len() - 1
        }
    };
    let eff = effective(d.spec.priority, d.waited_ms, &s.tuning);
    let mut fails = static_rows(&s, d).into_iter().find(|(x, _)| *x == i).map(|(_, f)| f).unwrap_or_else(|| vec![(3, ReasonCode::NotInPool)]);
    fails.extend(dynamic_rows(&s, d, i, eff, &Load::of(&s)));
    if fails.is_empty() { Ok(()) } else { Err(fails.into_iter().map(|(_, r)| r).collect()) }
}

/// Eligibility for a provider's pool: rows 1 to 5 against the provider and its
/// grant, 6 to 11 against the offer's capabilities (bundles only), 13
/// against `max`, and 15 and 16 as for a worker.
#[cfg_attr(not(test), allow(dead_code))]
pub fn eligible_pool(snap: &Snapshot, d: &Demand, p: &PoolCandidate) -> Result<(), Vec<ReasonCode>> {
    let permits: Vec<u32> = snap.accounts.iter().map(|a| a.charged).collect();
    let fails = pool_fails(snap, d, p, p.charged, p.preparing, &permits, false);
    if fails.is_empty() { Ok(()) } else { Err(fails.into_iter().map(|(_, r)| r).collect()) }
}

/// Effective provider pools opted into `Placement::Auto` for run `d`.
fn effective_auto_pools<'a>(snap: &'a Snapshot, d: &'a Demand) -> &'a BTreeSet<String> {
    d.auto_pools.as_ref().unwrap_or(&snap.auto_pools)
}

/// Numbered failing rows for a provider pool candidate at the given load.
fn pool_fails(snap: &Snapshot, d: &Demand, p: &PoolCandidate, charged: u32, preparing: u32, permits: &[u32], pass_locked: bool) -> Vec<Fail> {
    let mut out = Vec::new();
    match p.state {
        WorkerState::Active => {}
        WorkerState::Draining => out.push((1, ReasonCode::WorkerDraining)),
        WorkerState::Quarantined | WorkerState::Revoked => out.push((1, ReasonCode::WorkerQuarantined)),
    }
    if !p.reachable {
        out.push((2, ReasonCode::WorkerUnreachable));
    }
    let placement_allows = match &d.spec.placement {
        Placement::Pool { pool, .. } => *pool == p.pool,
        Placement::Auto { .. } => effective_auto_pools(snap, d).contains(&p.pool),
        _ => false,
    };
    if !placement_allows || !p.grant.pools.contains(&p.pool) {
        out.push((3, ReasonCode::NotInPool));
    }
    // 4 to 11 as a sandbox worker with the offer's capabilities: no local
    // clone and no folder.
    let mut caps = p.offer.capabilities.clone();
    caps.workspace.folder = false;
    caps.workspace.local_clone = false;
    caps.workspace.repos.clear();
    let as_worker = Candidate {
        worker: WorkerId(p.provider.0),
        label: p.label.clone(),
        kind: WorkerKind::Sandbox,
        state: WorkerState::Active,
        enrollment: 1,
        revision: 0,
        reachable: true,
        grant: Grant { pools: [d_pool(d)].into_iter().flatten().collect(), ..p.grant.clone() },
        minor: caps.protocol.minor_max,
        features: caps.features.clone(),
        slots: u32::MAX,
        charged: 0,
        unmanaged: 0,
        preparing: 0,
        disk_free_mb: None,
        repos: BTreeSet::new(),
        caps: Some(caps),
    };
    let locked = pass_locked || d.writer_key.as_ref().is_some_and(|k| snap.locked.contains(k));
    out.extend(
        grant_and_caps(&d.spec, &as_worker, None, None, &d.needs, locked, d.lineage_home, d.lineage_exclude, d.lineage_parked, d.lineage_moving)
            .into_iter()
            .filter(|(n, _)| *n != 3),
    );
    // 13: the offer's max; 15: preparing; 16: permits by the provider's label.
    if p.offer.max.is_some_and(|m| charged.saturating_add(d.spec.resources.slots) > m) {
        out.push((13, ReasonCode::NoCapacity));
    }
    if preparing >= snap.tuning.max_preparing {
        out.push((15, ReasonCode::PreparingFull));
    }
    if snap.accounts.iter().enumerate().any(|(k, a)| a.applies(d.spec.agent.app, &p.label) && permits.get(k).copied().unwrap_or(a.charged) >= a.max) {
        out.push((16, ReasonCode::PermitExhausted));
    }
    out
}

/// Whether a run's workspace requests Blind isolation (security-first pool preference).
fn is_blind_workspace(spec: &RunSpec) -> bool {
    matches!(spec.workspace, WorkspaceSpec::Git { mode: IsolationMode::Blind, .. })
}

/// Isolation tier for a provider pool when ranking `Blind` runs:
/// 2 = explicitly advertised `gvisor` sandbox pool, 1 = other isolated sandbox pool.
fn pool_isolation_tier(p: &PoolCandidate) -> u8 {
    if p.offer.capabilities.tools.contains("gvisor") { 2 } else { 1 }
}

/// Pick the best eligible provider pool from `seen_pools` for run `d`.
fn best_eligible_pool<'a>(snap: &Snapshot, d: &Demand, seen_pools: &'a [Seen]) -> Option<&'a Seen> {
    let blind = is_blind_workspace(&d.spec);
    seen_pools.iter().filter(|s| s.eligible()).max_by(|a, b| {
        if blind { (pool_isolation_tier(&snap.pools[a.i]), a.rank.key()).cmp(&(pool_isolation_tier(&snap.pools[b.i]), b.rank.key())) } else { a.rank.key().cmp(&b.rank.key()) }
    })
}

/// Whether a run's placement names a provider pool (`<provider>:<template>`).
fn provider_pool_name(spec: &RunSpec) -> Option<&str> {
    match &spec.placement {
        Placement::Pool { pool, .. } if pool.contains(':') => Some(pool.as_str()),
        _ => None,
    }
}

fn pool_rank(d: &Demand, p: &PoolCandidate, charged: u32) -> Rank {
    let free_permille = match p.offer.max {
        Some(0) => 0,
        Some(m) => (u64::from(m.saturating_sub(charged).saturating_sub(d.spec.resources.slots)) * 1000 / u64::from(m)).min(1000) as u16,
        None => 1000,
    };
    Rank { affinity: 0, origin: false, free_permille, tie: tie(d.run, p.provider.0) }
}

fn d_pool(d: &Demand) -> Option<String> {
    match &d.spec.placement {
        Placement::Pool { pool, .. } => Some(pool.clone()),
        _ => None,
    }
}

/// Rows 1 and 3 to 11 pass for a worker not in `excluded`, a named host pool's roles and projects included: whether a
/// per-worker permanent failure leaves the run another candidate, so its
/// requeue is uncounted. A pin has none.
#[cfg_attr(not(test), allow(dead_code))]
pub fn any_other(workers: &[Candidate], pools: &BTreeMap<String, HostPool>, spec: &RunSpec, excluded: &BTreeSet<WorkerId>) -> bool {
    any_other_with_pools(workers, pools, &[], &BTreeSet::new(), spec, excluded)
}

/// Like [`any_other`], also considering opted-in provider pools for `Placement::Auto`
/// (and matching provider pools for `Placement::Pool`).
pub fn any_other_with_pools(
    workers: &[Candidate],
    pools: &BTreeMap<String, HostPool>,
    provider_pools: &[PoolCandidate],
    auto_pools: &BTreeSet<String>,
    spec: &RunSpec,
    excluded: &BTreeSet<WorkerId>,
) -> bool {
    if matches!(spec.placement, Placement::Pin { .. } | Placement::Basic { .. }) {
        return false;
    }
    let embedded = workers.iter().find(|c| c.kind == WorkerKind::Embedded).map(|c| c.worker);
    let pool = match &spec.placement {
        Placement::Pool { pool, .. } => pools.get(pool),
        _ => None,
    };
    let has_worker = workers
        .iter()
        .filter(|c| c.kind != WorkerKind::Sandbox && !excluded.contains(&c.worker))
        .any(|c| state_row(c).is_none() && grant_and_caps(spec, c, pool, embedded, &BTreeSet::new(), false, None, None, None, false).is_empty());
    if has_worker {
        return true;
    }
    // Check opted-in provider pools for Placement::Auto (or matching provider pool for Placement::Pool).
    provider_pools.iter().any(|p| {
        if p.state != WorkerState::Active || !p.grant.pools.contains(&p.pool) {
            return false;
        }
        let allowed = match &spec.placement {
            Placement::Auto { .. } => auto_pools.contains(&p.pool),
            Placement::Pool { pool, .. } => *pool == p.pool,
            _ => false,
        };
        if !allowed {
            return false;
        }
        let mut caps = p.offer.capabilities.clone();
        caps.workspace.folder = false;
        caps.workspace.local_clone = false;
        caps.workspace.repos.clear();
        let as_worker = Candidate {
            worker: WorkerId(p.provider.0),
            label: p.label.clone(),
            kind: WorkerKind::Sandbox,
            state: WorkerState::Active,
            enrollment: 1,
            revision: 0,
            reachable: true,
            grant: p.grant.clone(),
            minor: caps.protocol.minor_max,
            features: caps.features.clone(),
            slots: u32::MAX,
            charged: 0,
            unmanaged: 0,
            preparing: 0,
            disk_free_mb: None,
            repos: BTreeSet::new(),
            caps: Some(caps),
        };
        grant_and_caps(spec, &as_worker, None, None, &BTreeSet::new(), false, None, None, None, false).into_iter().all(|(n, _)| n == 3)
    })
}

// ---- the plan ----------------------------------------------------------------

/// One candidate as a run's evaluation saw it.
#[derive(Clone, Debug)]
struct Seen {
    i: usize,
    fails: Vec<Fail>,
    rank: Rank,
}

impl Seen {
    fn eligible(&self) -> bool {
        self.fails.is_empty()
    }

    /// How far down the eligibility rows it got: the first failing row, 17 when none fails.
    fn reach(&self) -> u8 {
        self.fails.first().map_or(17, |(n, _)| *n)
    }
}

/// One try of a run in a pass, for a fixture's trace.
#[derive(Clone, Debug)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct Try {
    pub class: Priority,
    pub flow: FlowKey,
    pub run: RunId,
    pub rows: Vec<(String, Vec<ReasonCode>)>,
}

#[derive(Clone, Debug)]
enum Fate {
    Placed(usize),
    Capped(u32),
}

/// A pass's working state.
struct Planner<'a> {
    snap: &'a Snapshot,
    demand: &'a [Demand],
    fair: Fair,
    load: Load,
    /// Per run: each candidate the placement allows, its static rows (0 to 12), and its tie.
    statics: Vec<Vec<(usize, Vec<Fail>, String)>>,
    effective: Vec<Priority>,
    at_start: Vec<bool>,
    reached: Vec<bool>,
    fate: Vec<Option<Fate>>,
    /// What a placed run's evaluation saw when it was placed: `(workers, pools)`.
    placed_seen: BTreeMap<usize, (Vec<Seen>, Vec<Seen>)>,
    offers: Vec<Planned>,
    budget: u32,
    trace: Option<Vec<Try>>,
}

impl<'a> Planner<'a> {
    fn new(snap: &'a Snapshot, demand: &'a [Demand], fair: &Fair, trace: bool) -> Self {
        let load = Load::of(snap);
        let statics: Vec<_> = demand.iter().map(|d| static_rows(snap, d).into_iter().map(|(i, f)| (i, f, tie(d.run, snap.workers[i].worker.0))).collect()).collect();
        let effective: Vec<_> = demand.iter().map(|d| effective(d.spec.priority, d.waited_ms, &snap.tuning)).collect();
        let mut p = Planner {
            snap,
            demand,
            fair: fair.clone(),
            load,
            statics,
            effective,
            at_start: vec![false; demand.len()],
            reached: vec![false; demand.len()],
            fate: vec![None; demand.len()],
            placed_seen: BTreeMap::new(),
            offers: Vec::new(),
            budget: snap.tuning.max_offers_per_pass,
            trace: trace.then(Vec::new),
        };
        p.at_start = (0..demand.len()).map(|k| p.placeable(k)).collect();
        p
    }

    /// Whether run `k` could be placed now.
    fn placeable(&self, k: usize) -> bool {
        match &self.demand[k].spec.placement {
            Placement::Basic { host } => self.snap.embedded.is_some() && enrolled(self.snap, host).is_none(),
            Placement::Pool { pool, .. } if pool.contains(':') => self.see_pools(k, pool).iter().any(Seen::eligible),
            Placement::Auto { .. } => self.see(k).iter().any(Seen::eligible) || self.see_auto_pools(k).iter().any(Seen::eligible),
            _ => self.see(k).iter().any(Seen::eligible),
        }
    }

    /// Matching provider pool candidates for run `k`, at the pass's load now.
    fn see_pools(&self, k: usize, pool_name: &str) -> Vec<Seen> {
        let d = &self.demand[k];
        let pass_locked = d.writer_key.as_ref().is_some_and(|w| self.load.locked.contains(w));
        self.snap
            .pools
            .iter()
            .enumerate()
            .filter(|(_, p)| p.pool == pool_name)
            .map(|(i, p)| {
                let fails = pool_fails(self.snap, d, p, self.load.pool_charged[i], self.load.pool_preparing[i], &self.load.permits, pass_locked);
                let rank = pool_rank(d, p, self.load.pool_charged[i]);
                Seen { i, fails, rank }
            })
            .collect()
    }

    /// Opted-in provider pool candidates for an `Auto` run `k`, at the pass's load now.
    /// Returns empty when `effective_auto_pools` is empty (default-off).
    fn see_auto_pools(&self, k: usize) -> Vec<Seen> {
        let d = &self.demand[k];
        if !matches!(d.spec.placement, Placement::Auto { .. }) {
            return Vec::new();
        }
        let opted = effective_auto_pools(self.snap, d);
        if opted.is_empty() {
            return Vec::new();
        }
        let pass_locked = d.writer_key.as_ref().is_some_and(|w| self.load.locked.contains(w));
        self.snap
            .pools
            .iter()
            .enumerate()
            .filter(|(_, p)| opted.contains(&p.pool))
            .map(|(i, p)| {
                let fails = pool_fails(self.snap, d, p, self.load.pool_charged[i], self.load.pool_preparing[i], &self.load.permits, pass_locked);
                let rank = pool_rank(d, p, self.load.pool_charged[i]);
                Seen { i, fails, rank }
            })
            .collect()
    }

    /// Every candidate of run `k`, rows 0 to 16 and rank, at the pass's load now.
    fn see(&self, k: usize) -> Vec<Seen> {
        let d = &self.demand[k];
        self.statics[k]
            .iter()
            .map(|(i, f, t)| {
                let mut fails = f.clone();
                // A writer key this pass already placed fails row 11 for every candidate.
                if d.writer_key.as_ref().is_some_and(|w| self.load.locked.contains(w)) && !fails.contains(&(11, ReasonCode::WorkspaceLocked)) {
                    let at = fails.iter().position(|(n, _)| *n > 11).unwrap_or(fails.len());
                    fails.insert(at, (11, ReasonCode::WorkspaceLocked));
                }
                fails.extend(dynamic_rows(self.snap, d, *i, self.effective[k], &self.load));
                Seen { i: *i, fails, rank: rank_at(self.snap, d, *i, &self.load, t) }
            })
            .collect()
    }

    fn flow(&self, k: usize) -> FlowKey {
        FlowKey { project: self.demand[k].project.clone(), role: self.demand[k].spec.role.kind }
    }

    fn run(mut self) -> Self {
        for class in [Priority::Interactive, Priority::Normal, Priority::Background] {
            let mut flows: BTreeMap<FlowKey, Vec<usize>> = BTreeMap::new();
            for k in (0..self.demand.len()).filter(|k| self.effective[*k] == class) {
                flows.entry(self.flow(k)).or_default().push(k);
            }
            for runs in flows.values_mut() {
                runs.sort_by_key(|k| (self.demand[*k].queue_seq, self.demand[*k].run));
            }
            loop {
                let mut order: Vec<(&FlowKey, &Vec<usize>)> = flows.iter().filter(|(_, rs)| rs.iter().any(|k| self.fate[*k].is_none())).collect();
                order.sort_by_key(|(f, rs)| {
                    let oldest = rs.iter().filter(|k| self.fate[**k].is_none()).map(|k| self.demand[*k].queue_seq).min().unwrap_or(u64::MAX);
                    (self.fair.served.get(*f).copied().unwrap_or(0), oldest, (*f).clone())
                });
                let order: Vec<(FlowKey, Vec<usize>)> = order.into_iter().map(|(f, rs)| (f.clone(), rs.clone())).collect();
                let mut placed_any = false;
                for (flow, runs) in order {
                    if self.budget == 0 {
                        return self;
                    }
                    for k in runs {
                        if self.fate[k].is_some() {
                            continue;
                        }
                        let project = &self.demand[k].project;
                        if let Some(cap) = self.snap.tuning.project_max_active
                            && self.load.active.get(project).copied().unwrap_or(0) >= cap
                        {
                            for j in 0..self.demand.len() {
                                if self.fate[j].is_none() && self.demand[j].project == *project {
                                    self.fate[j] = Some(Fate::Capped(cap));
                                }
                            }
                            break;
                        }
                        self.reached[k] = true;
                        if self.try_place(k, class, &flow) {
                            placed_any = true;
                            break;
                        }
                    }
                }
                if !placed_any || self.budget == 0 {
                    break;
                }
            }
            if self.budget == 0 {
                break;
            }
        }
        self
    }

    /// Try run `k`: place it on its best eligible candidate and charge it.
    fn try_place(&mut self, k: usize, class: Priority, flow: &FlowKey) -> bool {
        let d = &self.demand[k];
        if let Placement::Basic { host } = &d.spec.placement {
            if let Some(trace) = &mut self.trace {
                trace.push(Try { class, flow: flow.clone(), run: d.run, rows: Vec::new() });
            }
            let Some(worker) = self.snap.embedded.filter(|_| enrolled(self.snap, host).is_none()) else { return false };
            let name = host.strip_prefix("rex:").unwrap_or(host);
            let note = PlacementNote { codes: vec![ReasonCode::Pinned], text: format!("{name} · basic · the hub drives its Rex") };
            let rank = Rank { affinity: 0, origin: false, free_permille: 1000, tie: tie(d.run, worker.0) };
            self.commit(k, Destination::Basic { worker }, Vec::new(), rank, note, Vec::new(), Vec::new());
            return true;
        }
        if let Some(pool_name) = provider_pool_name(&d.spec) {
            let seen = self.see_pools(k, pool_name);
            if let Some(trace) = &mut self.trace {
                let rows = seen.iter().map(|s| (self.snap.pools[s.i].pool.clone(), s.fails.iter().map(|(_, r)| *r).collect())).collect();
                trace.push(Try { class, flow: flow.clone(), run: d.run, rows });
            }
            let Some(best) = best_eligible_pool(self.snap, d, &seen) else { return false };
            let (i, rank) = (best.i, best.rank.clone());
            let p = &self.snap.pools[i];
            let note = PlacementNote { codes: Vec::new(), text: format!("{} · pool", p.pool) };
            let permits: Vec<String> = self.snap.accounts.iter().filter(|a| a.applies(d.spec.agent.app, &p.label)).map(|a| a.name.clone()).collect();
            let to = Destination::Pool { provider: p.provider, pool: p.pool.clone() };
            self.commit(k, to, permits, rank, note, Vec::new(), seen);
            return true;
        }
        let seen = self.see(k);
        let seen_pools = self.see_auto_pools(k);
        if let Some(trace) = &mut self.trace {
            let mut rows: Vec<(String, Vec<ReasonCode>)> = seen.iter().map(|s| (self.snap.workers[s.i].label.clone(), s.fails.iter().map(|(_, r)| *r).collect())).collect();
            rows.extend(seen_pools.iter().map(|s| (self.snap.pools[s.i].pool.clone(), s.fails.iter().map(|(_, r)| *r).collect())));
            trace.push(Try { class, flow: flow.clone(), run: d.run, rows });
        }
        let best_worker = seen.iter().filter(|s| s.eligible()).max_by(|a, b| a.rank.key().cmp(&b.rank.key()));
        let best_pool = best_eligible_pool(self.snap, d, &seen_pools);

        // Deterministic ranking between host workers and opted-in provider pools:
        // - Blind workspaces prefer opted-in isolated provider pools first (security-first).
        // - Non-blind workspaces prefer eligible host/Mac workers first, spilling over to
        //   opted-in provider pools when host workers are full/unavailable or don't match.
        let pick_pool = if is_blind_workspace(&d.spec) { best_pool.is_some() } else { best_worker.is_none() && best_pool.is_some() };
        if pick_pool {
            let best = best_pool.expect("checked is_some");
            let (i, rank) = (best.i, best.rank.clone());
            let p = &self.snap.pools[i];
            let kind_note = if is_blind_workspace(&d.spec) { "auto · isolated pool" } else { "auto · pool" };
            let note = PlacementNote { codes: Vec::new(), text: format!("{} · {kind_note}", p.pool) };
            let permits: Vec<String> = self.snap.accounts.iter().filter(|a| a.applies(d.spec.agent.app, &p.label)).map(|a| a.name.clone()).collect();
            let to = Destination::Pool { provider: p.provider, pool: p.pool.clone() };
            self.commit(k, to, permits, rank, note, seen, seen_pools);
            return true;
        }
        let Some(best) = best_worker else { return false };
        let (i, rank) = (best.i, best.rank.clone());
        let c = &self.snap.workers[i];
        let note = note_for(d, c, &seen, best);
        let permits: Vec<String> = self.snap.accounts.iter().filter(|a| a.applies(d.spec.agent.app, &c.label)).map(|a| a.name.clone()).collect();
        let to = Destination::Worker { worker: c.worker, kind: kind_of(c) };
        self.commit(k, to, permits, rank, note, seen, seen_pools);
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn commit(&mut self, k: usize, to: Destination, permits: Vec<String>, rank: Rank, note: PlacementNote, seen_workers: Vec<Seen>, seen_pools: Vec<Seen>) {
        let d = &self.demand[k];
        match &to {
            Destination::Worker { worker, .. } => {
                if let Some(i) = self.snap.workers.iter().position(|c| c.worker == *worker) {
                    self.load.charged[i] = self.load.charged[i].saturating_add(d.spec.resources.slots);
                    self.load.preparing[i] = self.load.preparing[i].saturating_add(1);
                    for (a, acc) in self.snap.accounts.iter().enumerate() {
                        if permits.contains(&acc.name) {
                            self.load.permits[a] = self.load.permits[a].saturating_add(1);
                        }
                    }
                    *self.load.active.entry(d.project.clone()).or_default() += 1;
                }
            }
            Destination::Pool { provider, pool } => {
                if let Some(i) = self.snap.pools.iter().position(|p| p.provider == *provider && p.pool == *pool) {
                    self.load.pool_charged[i] = self.load.pool_charged[i].saturating_add(d.spec.resources.slots);
                    self.load.pool_preparing[i] = self.load.pool_preparing[i].saturating_add(1);
                    for (a, acc) in self.snap.accounts.iter().enumerate() {
                        if permits.contains(&acc.name) {
                            self.load.permits[a] = self.load.permits[a].saturating_add(1);
                        }
                    }
                    *self.load.active.entry(d.project.clone()).or_default() += 1;
                }
            }
            Destination::Basic { .. } => {}
        }
        if let Some(w) = &d.writer_key {
            self.load.locked.insert(w.clone());
        }
        let flow = self.flow(k);
        self.fair.clock += 1;
        self.fair.served.insert(flow.clone(), self.fair.clock);
        self.budget = self.budget.saturating_sub(1);
        self.fate[k] = Some(Fate::Placed(self.offers.len()));
        self.placed_seen.insert(k, (seen_workers, seen_pools));
        self.offers.push(Planned { run: d.run, revision: d.revision, to, slots: d.spec.resources.slots, permits, flow, effective: self.effective[k], rank, note });
    }

    /// Why run `k` waits after the pass: its code and its words.
    fn wait_of(&self, k: usize) -> (ReasonCode, String) {
        let d = &self.demand[k];
        match self.fate[k] {
            Some(Fate::Capped(cap)) => return (ReasonCode::ProjectCap, format!("Waiting · {} has {cap} runs live, its limit", d.project.shown())),
            Some(Fate::Placed(_)) => return (ReasonCode::FairShare, FAIR_SHARE.into()),
            None => {}
        }
        // Its lineage went to another writer this pass: row 11's, not a slot lost.
        if d.writer_key.as_ref().is_some_and(|w| self.load.locked.contains(w)) {
            return (ReasonCode::WorkspaceLocked, "Waiting · its workspace is still held by an earlier attempt".into());
        }
        if self.at_start[k] || !self.reached[k] {
            return (ReasonCode::FairShare, FAIR_SHARE.into());
        }
        if let Placement::Basic { host } = &d.spec.placement {
            return if self.snap.embedded.is_some() && enrolled(self.snap, host).is_some() {
                (ReasonCode::IdentityConflict, "Waiting · this host's Rex is an enrolled worker's".into())
            } else {
                (ReasonCode::NoEligibleWorker, "Waiting · no worker can take it now".into())
            };
        }
        if let Some(pool_name) = provider_pool_name(&d.spec) {
            return why_pool(self.snap, d, &self.see_pools(k, pool_name), &self.load);
        }
        let seen_workers = self.see(k);
        let seen_pools = self.see_auto_pools(k);
        if seen_pools.is_empty() {
            return why(self.snap, d, &seen_workers, &self.load);
        }
        let w_reach = seen_workers.iter().filter(|s| !s.eligible()).map(Seen::reach).max().unwrap_or(0);
        let p_reach = seen_pools.iter().filter(|s| !s.eligible()).map(Seen::reach).max().unwrap_or(0);
        if seen_workers.is_empty() || p_reach > w_reach || (p_reach == w_reach && is_blind_workspace(&d.spec) && p_reach > 0) {
            why_pool(self.snap, d, &seen_pools, &self.load)
        } else {
            why(self.snap, d, &seen_workers, &self.load)
        }
    }

    fn plan(&self) -> Plan {
        let waits = (0..self.demand.len())
            .filter(|k| !matches!(self.fate[*k], Some(Fate::Placed(_))))
            .map(|k| {
                let (code, text) = self.wait_of(k);
                Wait { run: self.demand[k].run, revision: self.demand[k].revision, code, text }
            })
            .collect();
        Plan { offers: self.offers.clone(), waits, fair: self.fair.clone() }
    }
}

const FAIR_SHARE: &str = "Waiting · other runs took the free slots first this pass";

/// The placement note for the chosen candidate.
fn note_for(d: &Demand, c: &Candidate, seen: &[Seen], best: &Seen) -> PlacementNote {
    let mut codes = Vec::new();
    let eligible: Vec<&Seen> = seen.iter().filter(|s| s.eligible()).collect();
    if matches!(d.spec.placement, Placement::Pin { .. }) {
        codes.push(ReasonCode::Pinned);
    } else if eligible.len() == 1 {
        codes.push(ReasonCode::OnlyWorker);
    }
    match best.rank.affinity {
        2 => codes.push(ReasonCode::HoldsLineage),
        1 => codes.push(ReasonCode::RepoCached),
        _ => {}
    }
    if best.rank.origin {
        codes.push(ReasonCode::Origin);
    }
    if eligible.iter().any(|s| s.i != best.i && s.rank.affinity == best.rank.affinity && s.rank.origin == best.rank.origin && s.rank.free_permille < best.rank.free_permille) {
        codes.push(ReasonCode::MostFree);
    }
    let words = codes.iter().map(|r| match r {
        ReasonCode::Pinned => "pinned",
        ReasonCode::OnlyWorker => "the only worker",
        ReasonCode::RepoCached => "checkout here",
        ReasonCode::HoldsLineage => "holds the workspace",
        ReasonCode::Origin => "where you started it",
        ReasonCode::MostFree => "most free",
        _ => "eligible",
    });
    let text = std::iter::once(place_word(c)).chain(words.map(str::to_string)).collect::<Vec<_>>().join(" · ");
    PlacementNote { codes, text }
}

/// A waiting run's code and words, from its candidates as they are now:
/// the candidate that got furthest down the rows, ties by rank,
/// is the label in its text; a pin's is its worker's.
fn why(snap: &Snapshot, d: &Demand, seen: &[Seen], load: &Load) -> (ReasonCode, String) {
    if let Placement::Pin { worker, .. } = &d.spec.placement {
        let label = label_of(snap, *worker);
        let Some(s) = seen.first() else { return (ReasonCode::PinnedWorkerOffline, format!("Waiting · pinned to {label}, which isn't reporting")) };
        match s.fails.first() {
            Some((1, ReasonCode::WorkerDraining)) => return (ReasonCode::PinnedWorkerDraining, format!("Waiting · pinned to {label}, which is draining")),
            Some((1 | 2, _)) => return (ReasonCode::PinnedWorkerOffline, format!("Waiting · pinned to {label}, which isn't reporting")),
            _ => {}
        }
    }
    let Some(best) = seen.iter().filter(|s| !s.eligible()).max_by(|a, b| (a.reach(), a.rank.key()).cmp(&(b.reach(), b.rank.key()))) else {
        return (ReasonCode::NoEligibleWorker, "Waiting · no worker can take it now".into());
    };
    let code = best.fails[0].1;
    let c = &snap.workers[best.i];
    let label = c.label.clone();
    let t = &snap.tuning;
    let requires = requires_of(&d.spec);
    let text = match code {
        ReasonCode::NoCapacity => {
            let mut full: Vec<&Seen> = seen.iter().filter(|s| s.fails.first().is_some_and(|(n, _)| *n == 13)).collect();
            full.sort_by(|a, b| b.rank.key().cmp(&a.rank.key()));
            let list: Vec<String> = full.iter().map(|s| format!("{} {} of {}", snap.workers[s.i].label, load.used(snap, s.i), snap.workers[s.i].slots)).collect();
            format!("Waiting · no free slot: {}", list.join(", "))
        }
        ReasonCode::InteractiveReserve => {
            let bound = match d.spec.priority {
                Priority::Normal => t.normal_ages_ms,
                Priority::Background => t.background_ages_ms.saturating_add(t.normal_ages_ms),
                Priority::Interactive => 0,
            };
            let minutes = bound.saturating_sub(d.waited_ms).div_ceil(60_000);
            format!("Waiting · {label}'s last free slot is kept for interactive work (this run counts as interactive in {minutes} min)")
        }
        ReasonCode::PreparingFull => format!("Waiting · {label} is preparing {} runs already", load.preparing[best.i]),
        ReasonCode::PermitExhausted => {
            let full = snap.accounts.iter().enumerate().find(|(k, a)| a.applies(d.spec.agent.app, &c.label) && load.permits[*k] >= a.max);
            match full {
                Some((k, a)) => format!("Waiting · the {} account is at its limit ({} of {})", a.name, load.permits[k], a.max),
                None => "Waiting · an account is at its limit".into(),
            }
        }
        ReasonCode::NotInPool => format!("Waiting · no worker in pool {} can take it", d_pool(d).unwrap_or_default()),
        ReasonCode::MissingTool => {
            let missing = requires.iter().filter(|r| !r.starts_with("os:") && !r.starts_with("arch:")).find(|r| match r.strip_prefix("label:") {
                Some(l) => !c.grant.labels.contains(l),
                None => !c.caps.as_ref().is_some_and(|k| k.tools.contains(*r)),
            });
            let what = missing.map(|r| r.strip_prefix("label:").map_or(r.clone(), |l| format!("the label {l}"))).unwrap_or_else(|| "what it needs".into());
            format!("Waiting · no worker has {what}")
        }
        ReasonCode::OsMismatch => {
            // The first platform requirement that fails on this candidate.
            let caps = c.caps.as_ref();
            let what = requires
                .iter()
                .find_map(|r| match (r.strip_prefix("os:"), r.strip_prefix("arch:")) {
                    (Some(os), _) if !caps.is_none_or(|k| k.os.eq_ignore_ascii_case(os)) => Some(os.to_string()),
                    (_, Some(arch)) if !caps.is_none_or(|k| k.arch.eq_ignore_ascii_case(arch)) => Some(arch.to_string()),
                    _ => None,
                })
                .unwrap_or_else(|| "its platform".into());
            format!("Waiting · no worker has {what}")
        }
        ReasonCode::MissingAgent => {
            let what = match &d.spec.agent.model {
                Some(m) => format!("{} with {m}", app_words(d.spec.agent.app)),
                None => app_words(d.spec.agent.app).to_string(),
            };
            format!("Waiting · no worker has {what}")
        }
        ReasonCode::MissingFeature => format!("Waiting · no worker has {}", d.needs.iter().find(|f| !c.features.contains(*f)).cloned().unwrap_or_else(|| "its features".into())),
        ReasonCode::NoSource => match &d.spec.workspace {
            WorkspaceSpec::Git { repo, .. } => format!("Waiting · no worker has {repo} checked out"),
            WorkspaceSpec::Folder { .. } => "Waiting · no worker has its folder".into(),
        },
        ReasonCode::UnsupportedMode => match &d.spec.workspace {
            WorkspaceSpec::Git { mode, .. } => format!("Waiting · no worker prepares {} workspaces", mode_word(*mode)),
            WorkspaceSpec::Folder { .. } => "Waiting · no worker prepares folder workspaces".into(),
        },
        ReasonCode::WorkerUnreachable => format!("Waiting · {label} isn't reporting"),
        ReasonCode::WorkerDraining => format!("Waiting · {label} is draining"),
        ReasonCode::WorkerQuarantined => format!("Waiting · {label} is quarantined"),
        ReasonCode::RuntimeUnavailable => format!("Waiting · {label}'s Rex isn't available"),
        ReasonCode::GrantProject => match &d.spec.workspace {
            WorkspaceSpec::Git { repo, .. } => format!("Waiting · no worker is allowed {repo}"),
            WorkspaceSpec::Folder { path } => format!("Waiting · no worker is allowed {path}"),
        },
        ReasonCode::GrantRole => format!("Waiting · no worker is allowed {} runs", role_word(d.spec.role.kind)),
        ReasonCode::DiskLow => format!("Waiting · {label} is low on disk ({} MB free)", c.disk_free_mb.unwrap_or(0)),
        ReasonCode::DeclinedHere => {
            let ago = d.declined.iter().filter(|x| x.worker == c.worker).map(|x| x.ago_ms).min().unwrap_or(0) / 60_000;
            format!("Waiting · {label} turned it down {ago} min ago; no other worker can take it now")
        }
        ReasonCode::WorkspaceLocked => "Waiting · its workspace is still held by an earlier attempt".into(),
        ReasonCode::CheckpointMismatch => "Waiting · its workspace is parked after a checkpoint mismatch".into(),
        ReasonCode::CheckpointIncomplete => "Waiting · its workspace is parked with an incomplete checkpoint".into(),
        _ => "Waiting · no worker can take it now".into(),
    };
    (code, text)
}

/// A waiting run's code and words when placed on a provider pool.
fn why_pool(snap: &Snapshot, d: &Demand, seen: &[Seen], load: &Load) -> (ReasonCode, String) {
    let Some(best) = seen.iter().filter(|s| !s.eligible()).max_by(|a, b| (a.reach(), a.rank.key()).cmp(&(b.reach(), b.rank.key()))) else {
        return (ReasonCode::NotInPool, format!("Waiting · no provider offers pool {}", d_pool(d).unwrap_or_default()));
    };
    let code = best.fails[0].1;
    let p = &snap.pools[best.i];
    let text = match code {
        ReasonCode::NoCapacity => format!("Waiting · pool {} is at its limit ({} of {})", p.pool, load.pool_charged[best.i], p.offer.max.unwrap_or(0)),
        ReasonCode::PreparingFull => format!("Waiting · pool {} is preparing {} runs already", p.pool, load.pool_preparing[best.i]),
        ReasonCode::PermitExhausted => {
            let full = snap.accounts.iter().enumerate().find(|(k, a)| a.applies(d.spec.agent.app, &p.label) && load.permits[*k] >= a.max);
            match full {
                Some((k, a)) => format!("Waiting · the {} account is at its limit ({} of {})", a.name, load.permits[k], a.max),
                None => "Waiting · an account is at its limit".into(),
            }
        }
        ReasonCode::WorkerDraining => format!("Waiting · provider {} is draining", p.label),
        ReasonCode::WorkerUnreachable => format!("Waiting · provider {} isn't reporting", p.label),
        ReasonCode::WorkerQuarantined => format!("Waiting · provider {} is quarantined", p.label),
        ReasonCode::NotInPool => format!("Waiting · provider {} isn't allowed pool {}", p.label, p.pool),
        ReasonCode::GrantRole => format!("Waiting · pool {} isn't allowed {} runs", p.pool, role_word(d.spec.role.kind)),
        ReasonCode::GrantProject => format!("Waiting · pool {} isn't allowed this project", p.pool),
        ReasonCode::MissingAgent => format!("Waiting · pool {} doesn't have {}", p.pool, app_words(d.spec.agent.app)),
        ReasonCode::MissingTool | ReasonCode::OsMismatch => format!("Waiting · pool {} doesn't match what this run requires", p.pool),
        ReasonCode::MissingFeature => format!("Waiting · pool {} lacks a protocol feature this run needs", p.pool),
        ReasonCode::UnsupportedMode | ReasonCode::NoSource => format!("Waiting · pool {} doesn't prepare this workspace", p.pool),
        ReasonCode::WorkspaceLocked => "Waiting · its workspace is still held by an earlier attempt".into(),
        _ => format!("Waiting · pool {} can't take it now", p.pool),
    };
    (code, text)
}

/// Every queued run's turn this pass, and where each placed run goes.
pub fn plan(snap: &Snapshot, demand: &[Demand], fair: &Fair) -> Plan {
    Planner::new(snap, demand, fair, false).run().plan()
}

/// `plan`, with every try's rows: a fixture's trace.
#[cfg(test)]
pub(crate) fn plan_traced(snap: &Snapshot, demand: &[Demand], fair: &Fair) -> (Plan, Vec<Try>) {
    let p = Planner::new(snap, demand, fair, true).run();
    let plan = p.plan();
    (plan, p.trace.unwrap_or_default())
}

/// The snapshot after a plan's offers are charged: what a preview reads
/// once the pass has placed them.
#[cfg_attr(not(test), allow(dead_code))] // the scheduler's API: the tests and M5 call it
pub fn after(snap: &Snapshot, plan: &Plan) -> Snapshot {
    let mut s = snap.clone();
    for o in &plan.offers {
        match &o.to {
            Destination::Worker { worker, .. } => {
                if let Some(c) = s.workers.iter_mut().find(|c| c.worker == *worker) {
                    c.charged = c.charged.saturating_add(o.slots);
                    c.preparing = c.preparing.saturating_add(1);
                    for a in s.accounts.iter_mut().filter(|a| o.permits.contains(&a.name)) {
                        a.charged = a.charged.saturating_add(1);
                    }
                    *s.active.entry(o.flow.project.clone()).or_default() += 1;
                }
            }
            Destination::Pool { provider, pool } => {
                if let Some(p) = s.pools.iter_mut().find(|p| p.provider == *provider && p.pool == *pool) {
                    p.charged = p.charged.saturating_add(o.slots);
                    p.preparing = p.preparing.saturating_add(1);
                    for a in s.accounts.iter_mut().filter(|a| o.permits.contains(&a.name)) {
                        a.charged = a.charged.saturating_add(1);
                    }
                    *s.active.entry(o.flow.project.clone()).or_default() += 1;
                }
            }
            Destination::Basic { .. } => {}
        }
    }
    s
}

// ---- explain ----------------------------------------------------------------

fn pool_views(snap: &Snapshot, seen: &[Seen], chosen: Option<usize>, load: &Load) -> Vec<CandidateView> {
    seen.iter()
        .map(|s| {
            let p = &snap.pools[s.i];
            let eligible = s.eligible();
            CandidateView {
                kind: "pool".into(),
                label: p.pool.clone(),
                worker: None,
                eligible,
                reasons: s.fails.iter().map(|(_, r)| *r).collect(),
                slots: p.offer.max.map(|m| (load.pool_charged[s.i], m)),
                rank: eligible.then(|| s.rank.clone()),
                score: if eligible { score(&s.rank) } else { 0 },
                chosen: chosen == Some(s.i),
            }
        })
        .collect()
}

fn views(snap: &Snapshot, seen: &[Seen], chosen: Option<usize>, load: &Load) -> Vec<CandidateView> {
    seen.iter()
        .map(|s| {
            let c = &snap.workers[s.i];
            let eligible = s.eligible();
            CandidateView {
                kind: "worker".into(),
                label: c.label.clone(),
                worker: Some(c.worker),
                eligible,
                reasons: s.fails.iter().map(|(_, r)| *r).collect(),
                slots: (!unlimited(c.slots)).then(|| (load.used(snap, s.i), c.slots)),
                rank: eligible.then(|| s.rank.clone()),
                score: if eligible { score(&s.rank) } else { 0 },
                chosen: chosen == Some(s.i),
            }
        })
        .collect()
}

fn permits(snap: &Snapshot, load: &Load) -> Vec<PermitView> {
    snap.accounts.iter().enumerate().map(|(k, a)| PermitView { account: a.name.clone(), charged: load.permits[k], max: a.max }).collect()
}

/// Why `run` is or isn't placed, computed live: the pass's plan,
/// then the run's candidates as they are after it. `at` is the caller's.
pub fn explain(snap: &Snapshot, demand: &[Demand], fair: &Fair, run: RunId) -> Explanation {
    let p = Planner::new(snap, demand, fair, false).run();
    let Some(k) = demand.iter().position(|d| d.run == run) else {
        return Explanation {
            run: Some(run),
            revision: None,
            status: None,
            stage: Stage::Queue,
            code: None,
            text: "Not queued".into(),
            queue: None,
            candidates: Vec::new(),
            permits: permits(snap, &p.load),
            at: String::new(),
        };
    };
    let d = &demand[k];
    let class = p.effective[k];
    let queued = |j: usize| !matches!(p.fate[j], Some(Fate::Placed(_)));
    let flow = p.flow(k);
    let ahead = (0..demand.len()).filter(|j| *j != k && queued(*j) && p.flow(*j) == flow && demand[*j].queue_seq < d.queue_seq).count() as u32;
    let flows: BTreeSet<FlowKey> = (0..demand.len()).filter(|j| queued(*j) && p.effective[*j] == class).map(|j| p.flow(j)).collect();
    let queue = QueueView { priority: d.spec.priority, effective: class, waited_ms: d.waited_ms, ahead_in_flow: ahead, flows: flows.len() as u32 };
    let is_prov_pool = provider_pool_name(&d.spec);
    let (stage, code, text, candidates) = match p.fate[k] {
        Some(Fate::Placed(o)) => {
            let offer = &p.offers[o];
            let (seen_w, seen_p) = p.placed_seen.get(&k).cloned().unwrap_or_default();
            let chosen_w = match &offer.to {
                Destination::Worker { worker, .. } => snap.workers.iter().position(|c| c.worker == *worker),
                _ => None,
            };
            let chosen_p = match &offer.to {
                Destination::Pool { provider, pool } => snap.pools.iter().position(|x| x.provider == *provider && x.pool == *pool),
                _ => None,
            };
            let mut cands = views(snap, &seen_w, chosen_w, &p.load);
            cands.extend(pool_views(snap, &seen_p, chosen_p, &p.load));
            (Stage::Queue, None, format!("Placing · {}", offer.note.text), cands)
        }
        _ => {
            let (code, text) = p.wait_of(k);
            let cands = match is_prov_pool {
                Some(pool_name) => pool_views(snap, &p.see_pools(k, pool_name), None, &p.load),
                None => {
                    let mut cands = views(snap, &p.see(k), None, &p.load);
                    cands.extend(pool_views(snap, &p.see_auto_pools(k), None, &p.load));
                    cands
                }
            };
            (stage_of(code), Some(code), text, cands)
        }
    };
    Explanation {
        run: Some(d.run),
        revision: Some(d.revision),
        status: Some(RunStatus::Queued),
        stage,
        code,
        text,
        queue: Some(queue),
        candidates,
        permits: permits(snap, &p.load),
        at: String::new(),
    }
}

/// The explanation for a run not made: where it would go, or why it would wait,
/// against the snapshot as it is (nothing written). No run, revision,
/// status or queue. `at` is the caller's.
pub fn preview(snap: &Snapshot, d: &Demand, fair: &Fair) -> Explanation {
    let demand = std::slice::from_ref(d);
    let mut p = Planner::new(snap, demand, fair, false);
    p.reached[0] = true;
    p.at_start[0] = false;
    if let Some(pool_name) = provider_pool_name(&d.spec) {
        let seen = p.see_pools(0, pool_name);
        let best = best_eligible_pool(snap, d, &seen);
        let (stage, code, text, chosen) = match best {
            Some(b) => {
                let pool = &snap.pools[b.i];
                let room = match pool.offer.max {
                    Some(m) => format!("{} of {m} free", m.saturating_sub(p.load.pool_charged[b.i])),
                    None => "elastic".into(),
                };
                (Stage::Queue, None, format!("Would start on {} · pool · {room}", pool.pool), Some(b.i))
            }
            None => {
                let (code, text) = why_pool(snap, d, &seen, &p.load);
                (stage_of(code), Some(code), text, None)
            }
        };
        return Explanation {
            run: None,
            revision: None,
            status: None,
            stage,
            code,
            text,
            queue: None,
            candidates: pool_views(snap, &seen, chosen, &p.load),
            permits: permits(snap, &p.load),
            at: String::new(),
        };
    }
    let seen = p.see(0);
    let seen_pools = p.see_auto_pools(0);
    let best_worker = seen.iter().filter(|s| s.eligible()).max_by(|a, b| a.rank.key().cmp(&b.rank.key()));
    let best_pool = best_eligible_pool(snap, d, &seen_pools);
    let pick_pool =
        !matches!(d.spec.placement, Placement::Basic { .. }) && if is_blind_workspace(&d.spec) { best_pool.is_some() } else { best_worker.is_none() && best_pool.is_some() };
    let (stage, code, text, chosen_w, chosen_p) = if pick_pool {
        let b = best_pool.expect("checked is_some");
        let pool = &snap.pools[b.i];
        let room = match pool.offer.max {
            Some(m) => format!("{} of {m} free", m.saturating_sub(p.load.pool_charged[b.i])),
            None => "elastic".into(),
        };
        let how = if is_blind_workspace(&d.spec) { "auto · isolated pool" } else { "auto · pool" };
        (Stage::Queue, None, format!("Would start on {} · {how} · {room}", pool.pool), None, Some(b.i))
    } else {
        match (best_worker, &d.spec.placement) {
            (_, Placement::Basic { host }) => match snap.embedded.filter(|_| enrolled(snap, host).is_none()) {
                Some(_) => (Stage::Queue, None, format!("Would start on {} · basic", host.strip_prefix("rex:").unwrap_or(host)), None, None),
                None => {
                    let (code, text) = p.wait_of(0);
                    (stage_of(code), Some(code), text, None, None)
                }
            },
            (Some(b), _) => {
                // "Would start on studio · checkout here · 6 of 8 free".
                let c = &snap.workers[b.i];
                let note = note_for(d, c, &seen, b);
                let how: Vec<&str> = note.text.split(" · ").skip(1).collect();
                let room = if unlimited(c.slots) { "no slot limit".to_string() } else { format!("{} of {} free", c.slots.saturating_sub(p.load.used(snap, b.i)), c.slots) };
                let text =
                    std::iter::once(format!("Would start on {}", c.label)).chain(how.iter().map(|w| w.to_string())).chain(std::iter::once(room)).collect::<Vec<_>>().join(" · ");
                (Stage::Queue, None, text, Some(b.i), None)
            }
            (None, _) => {
                let (code, text) = p.wait_of(0);
                (stage_of(code), Some(code), text, None, None)
            }
        }
    };
    let mut candidates = views(snap, &seen, chosen_w, &p.load);
    candidates.extend(pool_views(snap, &seen_pools, chosen_p, &p.load));
    Explanation { run: None, revision: None, status: None, stage, code, text, queue: None, candidates, permits: permits(snap, &p.load), at: String::new() }
}

/// The explanation for a run on a held docket: nothing is tried; its
/// stored reason stays.
pub fn held(run: RunId, revision: Revision, code: ReasonCode, text: &str) -> Explanation {
    Explanation {
        run: Some(run),
        revision: Some(revision),
        status: Some(RunStatus::Queued),
        stage: Stage::Held,
        code: Some(code),
        text: text.to_string(),
        queue: None,
        candidates: Vec::new(),
        permits: Vec::new(),
        at: String::new(),
    }
}
