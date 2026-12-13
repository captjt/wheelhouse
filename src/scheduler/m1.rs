//! M1's placement, kept for one commit while the dispatcher moves to M3's
//! plan (docs/fleet-v2.md §7.5, §7.6): where a run's next attempt
//! goes, as a pure function of what the control plane knows (WH-FLEET §7:
//! no I/O in scoring). `control::dispatch` reads the snapshot under the
//! hub lock and commits the choice (A1, A30).
//!
//! M1 and M2 place by pin or by the one eligible worker:
//!
//! - `pin`: that worker, if it's active and can take the run; else the run
//!   waits, saying why (`pinned_worker_offline`, `pinned_worker_draining`).
//! - `auto`: the embedded worker, the only one in M1.
//! - `pool`: refused (`invalid_spec`, "no pools yet"); pools are M3.
//! - `basic`: the legacy Rex host, unless its Rex is an enrolled worker's
//!   (S10: one driver per Rex, `runtime_enrolled`).
//!
//! Fixed and elastic capacity (§7.6) are the candidates' types already; only
//! a fixed worker's slots are counted in M1.

use std::collections::{BTreeMap, BTreeSet};

use crate::execution::codes::ReasonCode;
use crate::execution::ids::WorkerId;
use crate::execution::spec::{Placement, RoleKind, RunSpec, WorkspaceSpec};
use crate::execution::state::PlacementNote;
use crate::execution::transition::AttemptKind;
use crate::execution::worker::{Capacity, WorkerKind, WorkerState};

/// A worker as the scheduler sees it.
#[derive(Clone, Debug)]
pub struct Candidate {
    pub worker: WorkerId,
    pub label: String,
    pub kind: WorkerKind,
    pub state: WorkerState,
    /// [Yard 1] Fixed slots, or a provider's pool.
    pub capacity: Capacity,
    /// Slots its live attempts charge now.
    pub charged: u32,
    /// The roles its grant allows.
    pub roles: BTreeSet<RoleKind>,
    /// Whether it prepares registered folders (owner trust, `WorkspaceCaps.folder`).
    pub folders: bool,
}

/// What `choose` reads: the workers, the Rex installations enrolled workers
/// drive, and the basic hosts' Rex ids, as their caller knows them.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    /// This control plane's own worker, once enrolled (§8.2).
    pub embedded: Option<WorkerId>,
    pub workers: Vec<Candidate>,
    /// `exec_runtimes` of live workers: a Rex's `host_id` → its worker.
    pub runtimes: BTreeMap<String, WorkerId>,
    /// A basic host's Rex `host_id`, from `rex hosts list`: `rex:<label>` → id.
    pub hosts: BTreeMap<String, String>,
}

/// Where the next attempt goes.
#[derive(Clone, Debug)]
pub enum Choice {
    /// A worker (A1): the embedded one, or (M2) an enrolled host's.
    Worker { worker: WorkerId, kind: AttemptKind, note: PlacementNote },
    /// A legacy basic Rex host (A30): the hub drives it directly; the
    /// attempt names the embedded worker (N7).
    Basic { worker: WorkerId, note: PlacementNote },
}

/// Why a run is refused before it's accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// 422 `invalid_spec`.
    Invalid(String),
    /// 409 `runtime_enrolled` (S10).
    RuntimeEnrolled(String),
}

/// What's refused outright, before the accept transaction: a pool (M3),
/// and a basic start on a Rex an enrolled worker drives (S10).
pub fn check(snap: &Snapshot, spec: &RunSpec) -> Result<(), Refusal> {
    match &spec.placement {
        Placement::Pool { .. } => Err(Refusal::Invalid("There are no pools yet: pin the run to a worker, or let Wheelhouse place it.".into())),
        Placement::Basic { host } => match enrolled(snap, host) {
            Some(w) => Err(Refusal::RuntimeEnrolled(format!(
                "{host}'s Rex is enrolled as {}'s worker: one driver per Rex. Start the agent on that worker instead (wh run start --on {}).",
                label(snap, w),
                label(snap, w)
            ))),
            None => Ok(()),
        },
        _ => Ok(()),
    }
}

/// The worker whose runtime a basic host's Rex is, if it's enrolled.
fn enrolled(snap: &Snapshot, host: &str) -> Option<WorkerId> {
    let id = snap.hosts.get(host).filter(|id| !id.is_empty())?;
    snap.runtimes.get(id).copied()
}

fn label(snap: &Snapshot, w: WorkerId) -> String {
    snap.workers.iter().find(|c| c.worker == w).map(|c| c.label.clone()).unwrap_or_else(|| w.short())
}

/// §7.5: where the run's next attempt goes, or why it waits (its queue
/// reasons, most telling first). Pure.
pub fn choose(snap: &Snapshot, spec: &RunSpec) -> Result<Choice, Vec<ReasonCode>> {
    match &spec.placement {
        Placement::Pin { worker, .. } => {
            let Some(c) = snap.workers.iter().find(|c| c.worker == *worker) else { return Err(vec![ReasonCode::PinnedWorkerOffline]) };
            match c.state {
                WorkerState::Active => {}
                WorkerState::Draining => return Err(vec![ReasonCode::PinnedWorkerDraining]),
                WorkerState::Revoked | WorkerState::Quarantined => return Err(vec![ReasonCode::PinnedWorkerOffline]),
            }
            eligible(c, spec)?;
            let mut codes = vec![ReasonCode::Pinned];
            if matches!(spec.workspace, WorkspaceSpec::Folder { .. }) {
                codes.push(ReasonCode::FolderHere);
            }
            Ok(Choice::Worker { worker: c.worker, kind: kind_of(c), note: note(c, codes) })
        }
        Placement::Auto { .. } => {
            let Some(c) = snap.embedded.and_then(|w| snap.workers.iter().find(|c| c.worker == w)) else { return Err(vec![ReasonCode::NoEligibleWorker]) };
            if c.state != WorkerState::Active {
                return Err(vec![ReasonCode::NoEligibleWorker]);
            }
            eligible(c, spec)?;
            Ok(Choice::Worker { worker: c.worker, kind: kind_of(c), note: note(c, vec![ReasonCode::OnlyWorker]) })
        }
        Placement::Pool { .. } => Err(vec![ReasonCode::UnsupportedMode]),
        Placement::Basic { host } => {
            let Some(worker) = snap.embedded else { return Err(vec![ReasonCode::NoEligibleWorker]) };
            if enrolled(snap, host).is_some() {
                // One driver per Rex (S10): never a second one here.
                return Err(vec![ReasonCode::IdentityConflict]);
            }
            let name = host.strip_prefix("rex:").unwrap_or(host);
            Ok(Choice::Basic { worker, note: PlacementNote { codes: vec![ReasonCode::Pinned], text: format!("{name} · basic · the hub drives its Rex") } })
        }
    }
}

/// Whether a candidate can take this run at all: its grant's roles, its
/// workspace kinds, and room in its fixed slots.
fn eligible(c: &Candidate, spec: &RunSpec) -> Result<(), Vec<ReasonCode>> {
    if !c.roles.contains(&spec.role.kind) {
        return Err(vec![ReasonCode::NoEligibleWorker]);
    }
    match &spec.workspace {
        WorkspaceSpec::Folder { .. } if !c.folders => return Err(vec![ReasonCode::UnsupportedMode]),
        // A git workspace is prepared from M3 (local clones) and M4 (Build).
        WorkspaceSpec::Git { .. } => return Err(vec![ReasonCode::UnsupportedMode]),
        _ => {}
    }
    match &c.capacity {
        Capacity::Fixed { slots } if slots.saturating_sub(c.charged) < spec.resources.slots => Err(vec![ReasonCode::NoCapacity]),
        Capacity::Fixed { .. } => Ok(()),
        // A provider's pool is placed from M3.
        Capacity::Elastic { .. } => Err(vec![ReasonCode::UnsupportedMode]),
    }
}

fn kind_of(c: &Candidate) -> AttemptKind {
    match c.kind {
        WorkerKind::Embedded => AttemptKind::Embedded,
        WorkerKind::Host | WorkerKind::Sandbox => AttemptKind::Remote,
    }
}

fn note(c: &Candidate, codes: Vec<ReasonCode>) -> PlacementNote {
    let place = if c.kind == WorkerKind::Embedded { "This Mac".to_string() } else { c.label.clone() };
    let words: Vec<&str> = codes
        .iter()
        .map(|r| match r {
            ReasonCode::Pinned => "pinned",
            ReasonCode::FolderHere => "folder here",
            ReasonCode::OnlyWorker => "the only worker",
            _ => "eligible",
        })
        .collect();
    PlacementNote { codes, text: std::iter::once(place.as_str()).chain(words).collect::<Vec<_>>().join(" · ") }
}

/// The text a queued run shows for its first reason (`QueueReason.text`).
pub fn waiting(reasons: &[ReasonCode], spec: &RunSpec, snap: &Snapshot) -> String {
    let pinned = match &spec.placement {
        Placement::Pin { worker, .. } => label(snap, *worker),
        _ => String::new(),
    };
    match reasons.first() {
        Some(ReasonCode::PinnedWorkerOffline) => format!("Waiting · pinned to {pinned}, which isn't reporting"),
        Some(ReasonCode::PinnedWorkerDraining) => format!("Waiting · pinned to {pinned}, which is draining"),
        Some(ReasonCode::NoCapacity) => "Waiting · no free slot".into(),
        Some(ReasonCode::UnsupportedMode) => "Waiting · no worker prepares this workspace yet".into(),
        Some(ReasonCode::IdentityConflict) => "Waiting · this host's Rex is an enrolled worker's".into(),
        _ => "Waiting · no worker can take it now".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::spec::{AgentApp, AgentProfile, Priority, Resources, RoleSpec, Target};

    fn w(n: u8) -> WorkerId {
        WorkerId::parse(&format!("{:02x}", n).repeat(16)).unwrap()
    }

    fn cand(id: WorkerId, kind: WorkerKind, state: WorkerState) -> Candidate {
        Candidate {
            worker: id,
            label: if kind == WorkerKind::Embedded { "studio".into() } else { "mbp".into() },
            kind,
            state,
            capacity: Capacity::Fixed { slots: u32::MAX },
            charged: 0,
            roles: [RoleKind::Agent, RoleKind::Reviewer, RoleKind::Checker, RoleKind::Builder, RoleKind::Helper].into(),
            folders: true,
        }
    }

    fn spec(placement: Placement) -> RunSpec {
        RunSpec {
            v: 1,
            target: Target::NewDocket,
            role: RoleSpec { kind: RoleKind::Agent, instance: None, label: None, round: None },
            agent: AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
            prompt: None,
            workspace: WorkspaceSpec::Folder { path: "/Users/you/git/api".into() },
            placement,
            resources: Resources { slots: 1 },
            priority: Priority::Interactive,
            title: None,
        }
    }

    fn snap() -> Snapshot {
        Snapshot { embedded: Some(w(1)), workers: vec![cand(w(1), WorkerKind::Embedded, WorkerState::Active)], ..Default::default() }
    }

    /// `pin`: the worker it names, when it's active; else the run waits,
    /// saying why. A pin to the embedded worker is an embedded attempt.
    #[test]
    fn a_pin_takes_its_worker_or_waits_saying_why() {
        let s = snap();
        let c = choose(&s, &spec(Placement::Pin { worker: w(1), requires: Default::default() })).unwrap();
        let Choice::Worker { worker, kind, note } = c else { panic!("{c:?}") };
        assert_eq!((worker, kind), (w(1), AttemptKind::Embedded));
        assert_eq!(note.codes, [ReasonCode::Pinned, ReasonCode::FolderHere]);
        assert_eq!(note.text, "This Mac · pinned · folder here");
        // Unknown, draining, revoked.
        assert_eq!(choose(&s, &spec(Placement::Pin { worker: w(9), requires: Default::default() })).unwrap_err(), [ReasonCode::PinnedWorkerOffline]);
        let mut d = snap();
        d.workers.push(cand(w(2), WorkerKind::Host, WorkerState::Draining));
        assert_eq!(choose(&d, &spec(Placement::Pin { worker: w(2), requires: Default::default() })).unwrap_err(), [ReasonCode::PinnedWorkerDraining]);
        d.workers[1].state = WorkerState::Revoked;
        assert_eq!(choose(&d, &spec(Placement::Pin { worker: w(2), requires: Default::default() })).unwrap_err(), [ReasonCode::PinnedWorkerOffline]);
        // An enrolled host's is a remote attempt (M2).
        d.workers[1].state = WorkerState::Active;
        assert!(matches!(choose(&d, &spec(Placement::Pin { worker: w(2), requires: Default::default() })).unwrap(), Choice::Worker { kind: AttemptKind::Remote, .. }));
    }

    /// `auto` is the embedded worker in M1, the only one; with none, the run waits.
    #[test]
    fn auto_is_the_embedded_worker() {
        let c = choose(&snap(), &spec(Placement::Auto { requires: Default::default() })).unwrap();
        assert!(matches!(c, Choice::Worker { worker, kind: AttemptKind::Embedded, .. } if worker == w(1)));
        // Another worker is never picked by auto in M1.
        let mut s = snap();
        s.workers.insert(0, cand(w(2), WorkerKind::Host, WorkerState::Active));
        assert!(matches!(choose(&s, &spec(Placement::Auto { requires: Default::default() })).unwrap(), Choice::Worker { worker, .. } if worker == w(1)));
        assert_eq!(choose(&Snapshot::default(), &spec(Placement::Auto { requires: Default::default() })).unwrap_err(), [ReasonCode::NoEligibleWorker]);
    }

    /// `pool` is refused (M3) before it's accepted, and never placed.
    #[test]
    fn a_pool_is_refused() {
        let s = spec(Placement::Pool { pool: "yard:rex-claude".into(), requires: Default::default() });
        assert!(matches!(check(&snap(), &s), Err(Refusal::Invalid(m)) if m.contains("no pools yet")));
        assert_eq!(choose(&snap(), &s).unwrap_err(), [ReasonCode::UnsupportedMode]);
    }

    /// `basic` is the hub's, naming the embedded worker (N7), unless the
    /// host's Rex is an enrolled worker's (S10): `runtime_enrolled`.
    #[test]
    fn basic_is_refused_on_an_enrolled_runtime() {
        let mut s = snap();
        s.hosts.insert("rex:mini".into(), "host-mini".into());
        let b = spec(Placement::Basic { host: "rex:mini".into() });
        assert_eq!(check(&s, &b), Ok(()));
        let c = choose(&s, &b).unwrap();
        assert!(matches!(&c, Choice::Basic { worker, note } if *worker == w(1) && note.text == "mini · basic · the hub drives its Rex"), "{c:?}");
        // mini's Rex is the laptop's worker's runtime now: one driver per Rex.
        s.workers.push(cand(w(2), WorkerKind::Host, WorkerState::Active));
        s.runtimes.insert("host-mini".into(), w(2));
        assert!(matches!(check(&s, &b), Err(Refusal::RuntimeEnrolled(m)) if m.contains("mbp")));
        assert_eq!(choose(&s, &b).unwrap_err(), [ReasonCode::IdentityConflict]);
        // A host whose id isn't known isn't taken for an enrolled one.
        s.hosts.clear();
        assert_eq!(check(&s, &b), Ok(()));
    }

    /// Slots, roles and workspaces: what a fixed worker can take.
    #[test]
    fn a_worker_takes_only_what_it_can() {
        let mut s = snap();
        s.workers[0].capacity = Capacity::Fixed { slots: 2 };
        s.workers[0].charged = 2;
        let pin = spec(Placement::Pin { worker: w(1), requires: Default::default() });
        assert_eq!(choose(&s, &pin).unwrap_err(), [ReasonCode::NoCapacity]);
        s.workers[0].charged = 1;
        assert!(choose(&s, &pin).is_ok());
        s.workers[0].roles.remove(&RoleKind::Agent);
        assert_eq!(choose(&s, &pin).unwrap_err(), [ReasonCode::NoEligibleWorker]);
        let mut git = spec(Placement::Auto { requires: Default::default() });
        git.workspace = WorkspaceSpec::Git {
            repo: "acme/api".into(),
            base: None,
            head: crate::execution::ids::GitOid::parse(&"2".repeat(40)).unwrap(),
            mode: crate::execution::spec::IsolationMode::Isolated,
            lineage: None,
        };
        assert_eq!(choose(&snap(), &git).unwrap_err(), [ReasonCode::UnsupportedMode]);
    }
}
