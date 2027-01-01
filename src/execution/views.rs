//! What the owner API and the change feed serve for a worker, a provider and
//! a pool. The types live here and their builders in `control::views`, so
//! the feed and the owner routes serve the same objects.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

use super::codes::ReasonCode;
use super::ids::{AttemptRef, ConnectionGen, Digest, EnrollmentGen, GitOid, ProviderId, WorkerId};
use super::spec::RoleKind;
use super::state::{AttemptPhase, Observation};
use super::wire::{CapacityNow, Coverage, PoolOffer, ProviderHealth};
use super::worker::{Capabilities, Grant, ProviderKind, WorkerConfig, WorkerConfigReport, WorkerKind, WorkerState};
use super::workspace::Excluded;

/// A worker, complete: every field present, `null` when unknown.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkerView {
    pub worker: WorkerId,
    pub label: String,
    pub kind: WorkerKind,
    pub state: WorkerState,
    pub enrollment: EnrollmentGen,
    pub revision: u64,
    pub observation: Observation,
    pub capacity: Option<CapacityNow>, // its last report; none before its first since this control plane booted; slots_free is the control plane's
    pub charged: u32,                  // allocations on slot:<worker>
    pub slots: Option<u32>,            // effective; none: unlimited
    pub capabilities: Option<Capabilities>, // in full (M2 sent a summary)
    pub grant: Grant,
    pub pools: Vec<String>,                // grant.pools, for display
    pub runtimes: Vec<RuntimeView>,        // per RuntimeCap: instance, boot, backend, coverage, quarantined
    pub link: Option<LinkView>,            // none for the embedded worker
    pub attempts: Vec<AttemptBrief>,       // live and held: {attempt, alias, phase, observation, held}
    pub quarantine_reason: Option<String>, // why, when state is quarantined: "duplicate Rex mini (host_id …)", "cloned key"
    pub last_seen_at: Option<String>,
    /// Control-plane managed worker configuration overrides (`config.v1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<WorkerConfig>,
    /// Last config/telemetry report sent by the worker (`config.v1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_report: Option<WorkerConfigReport>,
    /// Signing key algorithm (`"mldsa65"` or `"ed25519"`), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_algorithm: Option<String>,
}

/// One of a worker's runtimes (`RuntimeCap`), as a client shows it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RuntimeView {
    pub instance: String,
    pub boot: String,
    pub backend: String,
    pub coverage: Coverage,
    pub quarantined: bool,
}

/// A remote worker's link: `worker_api::Links`, through `LinkSource`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LinkView {
    pub connection: ConnectionGen,
    pub session_age_ms: u64,
    pub minor: u16,
    pub features: BTreeSet<String>,
    pub commands_pending: u32, // exec_outbox rows not acked
    pub events_held: u32,      // held past a hole
    pub streams_stopped: u32,  // streams stopped by a conflict
    pub inventory_rev: u64,
    pub last_register_at: Option<String>,
}

/// One of a worker's live or held attempts.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AttemptBrief {
    pub attempt: AttemptRef,
    pub alias: String,
    pub phase: AttemptPhase,
    pub observation: Observation,
    pub held: bool,
}

/// A provider: `WorkerView`'s shape, with its pools in full and no
/// runtimes.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProviderView {
    pub provider: ProviderId,
    pub label: String,
    pub kind: ProviderKind,
    pub state: WorkerState,
    pub enrollment: EnrollmentGen,
    pub revision: u64, // exec_providers.revision
    pub observation: Observation,
    pub grant: Grant,
    pub pools: Vec<PoolView>,
    pub link: Option<LinkView>,
    pub attempts: Vec<AttemptBrief>,
    pub quarantine_reason: Option<String>,
    pub last_seen_at: Option<String>,
    /// Signing key algorithm (`"mldsa65"` or `"ed25519"`), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_algorithm: Option<String>,
    /// Last self-reported connector health diagnostics, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<ProviderHealth>,
}

/// A pool: a host pool an owner defined, or a provider's.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PoolView {
    pub name: String,
    pub kind: PoolKind,
    pub generation: u64, // a pool made again under its name is a new one
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub projects: BTreeSet<String>, // repo patterns; empty: any
    pub roles: BTreeSet<RoleKind>,  // empty: any
    pub members: Vec<PoolMember>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offer: Option<PoolOffer>, // a provider pool's
    pub revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PoolKind {
    Host,
    Provider,
}

/// A worker whose grant names the pool.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PoolMember {
    pub worker: WorkerId,
    pub label: String,
    pub state: WorkerState,
}

// ---- Lineages (M4) --------------------------------------------------------------

/// A writable workspace lineage's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineageState {
    Live,
    Moving,
    Parked,
    Ended,
}

/// The verified checkpoint summary carried inside `LineageView`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LineageCheckpoint {
    pub digest: Digest,
    pub tip: GitOid,
    pub tree: Digest,
    #[serde(default)]
    pub excluded: Vec<Excluded>,
    pub creator: AttemptRef,
    pub at: String,
}

/// The `lineage:<name>` subject's object, and `GET /api/v1/lineages/{lineage}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LineageView {
    pub lineage: String,
    pub repo: String,
    pub docket: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<WorkerId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub generation: u32,
    pub state: LineageState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ReasonCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_writer: Option<AttemptRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<LineageCheckpoint>,
    pub revision: u64,
}
