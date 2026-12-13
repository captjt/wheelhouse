//! Worker identity, capabilities and capacity (docs/fleet-v2.md §3.6).

use serde::{Deserialize, Serialize};
use sha2::Digest as _;
use std::collections::BTreeSet;

use super::ids::{EnrollmentGen, Id128, ProviderId, WorkerId};
use super::spec::{AgentApp, IsolationMode, RoleKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerKind {
    Embedded, // inside the control plane's `wh serve`: direct typed calls, same contracts
    Host,     // an enrolled machine running `wh` in worker mode, driving its local Rex
    Sandbox,  // [Yard 1] a provider's sandbox; its supervisor (deckhand) speaks this protocol
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkerIdentity {
    pub worker: WorkerId,
    pub kind: WorkerKind,
    pub label: String, // `mbp`, `yard/sb-d12`
    pub enrollment: EnrollmentGen,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>, // `ed25519:<hex>`: Host, Embedded
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderId>, // Sandbox
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>, // Sandbox: the provider's stable sandbox id
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProviderIdentity {
    pub provider: ProviderId,
    pub kind: ProviderKind,
    pub label: String, // `yard`
    pub enrollment: EnrollmentGen,
    pub key: String, // `ed25519:<hex>`: signs sandbox credentials
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Yard,
}

/// [Yard 1] The scheduler's two kinds of capacity.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Capacity {
    /// An enrolled host: fixed slots, decided atomically by the worker.
    Fixed { slots: u32 },
    /// A provider pool: made or claimed on demand from a template; the provider may queue.
    Elastic {
        provider: ProviderId,
        pool: String, // `yard:rex-claude`
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max: Option<u32>,
        affinity: Affinity,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Affinity {
    Docket,
    Lineage,
    None,
}

/// What a worker says it can do, at Register and when it changes.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Capabilities {
    pub protocol: ProtocolRange,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub features: BTreeSet<String>,
    pub os: String,   // `macos`, `linux`
    pub arch: String, // `aarch64`, `x86_64`
    pub runtimes: Vec<RuntimeCap>,
    pub agents: Vec<AgentCap>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub tools: BTreeSet<String>, // `git`, `rust`, `node`, `xcode`
    pub workspace: WorkspaceCaps,
    pub limits: Limits,
    pub ephemeral: bool, // a pod: its disk may vanish with it
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolRange {
    pub major: u16,
    pub minor_min: u16,
    pub minor_max: u16,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RuntimeCap {
    pub kind: RuntimeKind,
    pub version: String,
    /// The runtime installation's own id: Rex's `server.status.host_id`, stable
    /// across restarts (B5). Unique among live workers: a duplicate is
    /// quarantined (one driver per Rex). A Rex with no `host_id` (no state
    /// directory) isn't offered as a worker runtime.
    pub instance: String,
    /// The runtime's boot: Rex's `server.status.instance_id`. A change means a
    /// Rex restart or restore, and re-runs §8.6's reconciliation (B4, B5).
    pub boot: String,
    pub create_idempotency: CreateIdempotency,
    pub coverage: bool, // can report a complete inventory
    pub input: InputCaps,
}

/// Rex only in Fleet v2. The enum keeps the boundary; a new value needs a
/// protocol minor and a revision of the contracts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeKind {
    Rex,
}

/// [Yard 9] Rex's `session.create`, `new_window`, `new_split`, `new_block` and
/// `new_layer` take an `idempotency_key` through its API (rex-rs), not the CLI. The key
/// holds for the same method and principal, a short time, and dies with the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreateIdempotency {
    None,
    ServerLifetime,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InputCaps {
    pub readiness: bool, // can classify InputReadiness (§3.9)
    pub paste: bool,
    pub keys: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answers: Vec<AgentApp>, // whose permission prompts it can answer (approve.rs)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentCap {
    pub app: AgentApp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub hooks: bool, // `wh hooks` installed for it
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkspaceCaps {
    pub folder: bool, // registered folders (owner trust only)
    pub modes: BTreeSet<IsolationMode>,
    pub local_clone: bool, // has configured roots with clones of its own
    pub bundles: bool,     // takes code in, and returns it, as git bundles
    /// (M3) Each `owner/name` whose clone is configured on this Mac (§18.11).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub repos: BTreeSet<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Limits {
    pub slots: u32,
    pub disk_free_mb: u64,
    pub max_bundle_mb: u32,
}

/// What an owner allowed, at enrollment or later. Capabilities are what the
/// worker can do; the scheduler uses the intersection.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Grant {
    pub revision: u64,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub projects: BTreeSet<String>, // repo patterns (`captjt/*`); empty: none but folders
    pub roles: BTreeSet<RoleKind>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub pools: BTreeSet<String>,
    pub max_slots: u32, // 0 or u32::MAX: unlimited (M3r1-S6)
    pub trust: TrustClass,
    /// (M3) Owner-set labels a run's `requires: ["label:<x>"]` matches (§19.3).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub labels: BTreeSet<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustClass {
    Owner,   // the owner's own machine: registered folders, local clones
    Sandbox, // no credentials, no registered folders, code only as bundles
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerState {
    Active,
    Draining,
    Revoked,
    Quarantined,
}

/// The domain line of a sandbox worker's derived ID (§10.3).
pub const SANDBOX_WORKER_DOMAIN: &str = "wh-sandbox-worker/v1\n";

impl WorkerId {
    /// A sandbox worker's ID, derived so a replaced pod is the same worker
    /// and never counts as new capacity (§10.3): the first 16 bytes of
    /// SHA-256 of the domain line, the provider's ID, a newline and the
    /// provider's own sandbox ID. Never a name.
    pub fn for_sandbox(provider: ProviderId, sandbox: &str) -> WorkerId {
        let mut h = sha2::Sha256::new();
        h.update(SANDBOX_WORKER_DOMAIN.as_bytes());
        h.update(provider.hex().as_bytes());
        h.update(b"\n");
        h.update(sandbox.as_bytes());
        let sum = h.finalize();
        let mut b = [0u8; 16];
        b.copy_from_slice(&sum[..16]);
        WorkerId(Id128::from_bytes(b))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sandbox_worker_id_is_stable_and_never_from_a_name() {
        let yard = ProviderId::parse("0123456789abcdef0123456789abcdef").unwrap();
        let a = WorkerId::for_sandbox(yard, "sb-d12");
        assert_eq!(a, WorkerId::for_sandbox(yard, "sb-d12"), "a replaced pod is the same worker");
        assert_ne!(a, WorkerId::for_sandbox(yard, "sb-d13"));
        let other = ProviderId::parse("fedcba9876543210fedcba9876543210").unwrap();
        assert_ne!(a, WorkerId::for_sandbox(other, "sb-d12"));
        // The bytes are SHA-256 of exactly the domain, the provider's hex, "\n" and the sandbox.
        let whole = super::super::ids::Digest::of(format!("{SANDBOX_WORKER_DOMAIN}{}\nsb-d12", yard.hex()).as_bytes());
        assert_eq!(a.hex(), whole.hex()[..32]);
    }

    #[test]
    fn rex_is_the_only_runtime() {
        assert_eq!(serde_json::to_string(&RuntimeKind::Rex).unwrap(), "\"rex\"");
        assert!(serde_json::from_str::<RuntimeKind>("\"herdr\"").is_err());
    }
}
