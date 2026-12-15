//! The scheduler's types with serde, field for field, for `m3/placement.json`
//! and `m3/fairness.json` (docs/fleet-v2.md §18.2's "Fixtures for the
//! serde-free types", r2 notes): `src/scheduler/` stays serde-free, so the
//! fixtures decode here and convert into the real types. Test only.

use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

use super::*;
use crate::execution::worker::Capabilities;

#[derive(Deserialize)]
pub struct SnapshotJ {
    pub embedded: Option<WorkerId>,
    pub workers: Vec<CandidateJ>,
    #[serde(default)]
    pub pools: Vec<serde_json::Value>,
    #[serde(default)]
    pub host_pools: BTreeMap<String, HostPoolJ>,
    #[serde(default)]
    pub accounts: Vec<AccountJ>,
    #[serde(default)]
    pub runtimes: BTreeMap<String, WorkerId>,
    #[serde(default)]
    pub hosts: BTreeMap<String, String>,
    #[serde(default)]
    pub active: BTreeMap<String, u32>,
    #[serde(default)]
    pub locked: BTreeSet<String>,
    pub tuning: TuningJ,
}

#[derive(Deserialize)]
pub struct CandidateJ {
    pub worker: WorkerId,
    pub label: String,
    pub kind: WorkerKind,
    pub state: WorkerState,
    pub enrollment: EnrollmentGen,
    pub revision: u64,
    pub reachable: bool,
    pub grant: Grant,
    pub caps: Option<Capabilities>,
    pub minor: u16,
    #[serde(default)]
    pub features: BTreeSet<String>,
    pub slots: u32,
    pub charged: u32,
    pub unmanaged: u32,
    pub preparing: u32,
    pub disk_free_mb: Option<u64>,
    #[serde(default)]
    pub repos: BTreeSet<String>,
}

#[derive(Deserialize)]
pub struct HostPoolJ {
    pub name: String,
    pub generation: u64,
    pub revision: u64,
    #[serde(default)]
    pub projects: BTreeSet<String>,
    #[serde(default)]
    pub roles: BTreeSet<RoleKind>,
}

#[derive(Deserialize)]
pub struct AccountJ {
    pub name: String,
    pub apps: BTreeSet<AgentApp>,
    pub workers: BTreeSet<String>,
    pub max: u32,
    pub charged: u32,
}

#[derive(Deserialize)]
pub struct TuningJ {
    pub interactive_reserve: u32,
    pub max_offers_per_pass: u32,
    pub max_preparing: u32,
    pub normal_ages_ms: u64,
    pub background_ages_ms: u64,
    pub project_max_active: Option<u32>,
    pub min_disk_mb: u64,
    pub declined_for_ms: u64,
}

#[derive(Clone, Deserialize)]
pub struct DemandJ {
    pub run: RunId,
    pub revision: Revision,
    pub docket: String,
    pub spec: RunSpec,
    pub project: String,
    pub queue_seq: u64,
    pub waited_ms: u64,
    pub origin: Option<WorkerId>,
    pub lineage_home: Option<WorkerId>,
    #[serde(default)]
    pub lineage_exclude: Option<WorkerId>,
    #[serde(default)]
    pub lineage_parked: Option<ReasonCode>,
    #[serde(default)]
    pub lineage_moving: bool,
    #[serde(default)]
    pub needs: BTreeSet<String>,
    #[serde(default)]
    pub declined: Vec<DeclinedJ>,
    pub writer_key: Option<String>,
}

#[derive(Clone, Deserialize)]
pub struct DeclinedJ {
    pub worker: WorkerId,
    pub reason: ReasonCode,
    pub permanent: bool,
    pub ago_ms: u64,
}

#[derive(Deserialize)]
pub struct FairJ {
    pub clock: u64,
    pub served: Vec<ServedJ>,
}

#[derive(Deserialize)]
pub struct ServedJ {
    pub project: String,
    pub role: RoleKind,
    pub at: u64,
}

impl From<SnapshotJ> for Snapshot {
    fn from(s: SnapshotJ) -> Self {
        assert!(s.pools.is_empty(), "no provider pools in M3's fixtures");
        Snapshot {
            embedded: s.embedded,
            workers: s.workers.into_iter().map(Into::into).collect(),
            pools: Vec::new(),
            host_pools: s
                .host_pools
                .into_iter()
                .map(|(k, p)| (k, HostPool { name: p.name, generation: p.generation, revision: p.revision, projects: p.projects, roles: p.roles }))
                .collect(),
            accounts: s.accounts.into_iter().map(|a| Account { name: a.name, apps: a.apps, workers: a.workers, max: a.max, charged: a.charged }).collect(),
            runtimes: s.runtimes,
            hosts: s.hosts,
            active: s.active.into_iter().map(|(k, n)| (ProjectKey(k), n)).collect(),
            locked: s.locked,
            tuning: Tuning {
                interactive_reserve: s.tuning.interactive_reserve,
                max_offers_per_pass: s.tuning.max_offers_per_pass,
                max_preparing: s.tuning.max_preparing,
                normal_ages_ms: s.tuning.normal_ages_ms,
                background_ages_ms: s.tuning.background_ages_ms,
                project_max_active: s.tuning.project_max_active,
                min_disk_mb: s.tuning.min_disk_mb,
                declined_for_ms: s.tuning.declined_for_ms,
            },
        }
    }
}

impl From<CandidateJ> for Candidate {
    fn from(c: CandidateJ) -> Self {
        Candidate {
            worker: c.worker,
            label: c.label,
            kind: c.kind,
            state: c.state,
            enrollment: c.enrollment,
            revision: c.revision,
            reachable: c.reachable,
            grant: c.grant,
            caps: c.caps,
            minor: c.minor,
            features: c.features,
            slots: c.slots,
            charged: c.charged,
            unmanaged: c.unmanaged,
            preparing: c.preparing,
            disk_free_mb: c.disk_free_mb,
            repos: c.repos,
        }
    }
}

impl From<DemandJ> for Demand {
    fn from(d: DemandJ) -> Self {
        Demand {
            run: d.run,
            revision: d.revision,
            docket: d.docket,
            spec: d.spec,
            project: ProjectKey(d.project),
            queue_seq: d.queue_seq,
            waited_ms: d.waited_ms,
            origin: d.origin,
            lineage_home: d.lineage_home,
            lineage_exclude: d.lineage_exclude,
            lineage_parked: d.lineage_parked,
            lineage_moving: d.lineage_moving,
            needs: d.needs,
            declined: d.declined.into_iter().map(|x| Declined { worker: x.worker, reason: x.reason, permanent: x.permanent, ago_ms: x.ago_ms }).collect(),
            writer_key: d.writer_key,
        }
    }
}

impl From<FairJ> for Fair {
    fn from(f: FairJ) -> Self {
        Fair { clock: f.clock, served: f.served.into_iter().map(|s| (FlowKey { project: ProjectKey(s.project), role: s.role }, s.at)).collect() }
    }
}

/// `Fair` as the fixtures write it: `{clock, served: [{project, role, at}]}`.
pub fn fair_json(f: &Fair) -> serde_json::Value {
    serde_json::json!({
        "clock": f.clock,
        "served": f.served.iter().map(|(k, at)| serde_json::json!({ "project": k.project.0, "role": k.role, "at": at })).collect::<Vec<_>>(),
    })
}

/// A file under `tests/fixtures/execution/v1/m3/`.
pub fn load(name: &str) -> serde_json::Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/execution/v1/m3").join(name);
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))).unwrap()
}

pub fn snapshot(v: &serde_json::Value) -> Snapshot {
    serde_json::from_value::<SnapshotJ>(v.clone()).unwrap().into()
}

pub fn demand(v: &serde_json::Value) -> Vec<Demand> {
    serde_json::from_value::<Vec<DemandJ>>(v.clone()).unwrap().into_iter().map(Into::into).collect()
}

pub fn fair(v: &serde_json::Value) -> Fair {
    serde_json::from_value::<FairJ>(v.clone()).unwrap().into()
}
