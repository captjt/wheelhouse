//! Worker identity, capabilities and capacity.

use serde::{Deserialize, Serialize};
use sha2::Digest as _;
use std::collections::{BTreeMap, BTreeSet};

use super::ids::{EnrollmentGen, Id128, ProviderId, WorkerId};
use super::spec::{AgentApp, IsolationMode, RoleKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerKind {
    Embedded, // inside the control plane's `wh serve`: direct typed calls, same contracts
    Host,     // an enrolled machine running `wh` in worker mode, driving its local Rex
    Sandbox,  // a provider's sandbox; its supervisor (deckhand) speaks this protocol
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

/// The scheduler's two kinds of capacity.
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
    /// across restarts. Unique among live workers: a duplicate is
    /// quarantined (one driver per Rex). A Rex with no `host_id` (no state
    /// directory) isn't offered as a worker runtime.
    pub instance: String,
    /// The runtime's boot: Rex's `server.status.instance_id`. A change means a
    /// Rex restart or restore, and re-runs the worker's reconciliation.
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

/// Rex's `session.create`, `new_window`, `new_split`, `new_block` and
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
    pub readiness: bool, // can classify InputReadiness
    pub paste: bool,
    pub keys: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answers: Vec<AgentApp>, // whose permission prompts it can answer (approve.rs)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
    /// (M3) Each `owner/name` whose clone is configured on this Mac.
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
    pub max_slots: u32, // 0 or u32::MAX: unlimited
    pub trust: TrustClass,
    /// (M3) Owner-set labels a run's `requires: ["label:<x>"]` matches.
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

/// All recognized `WorkerConfig` field keys (for validation, locking, and `--clear`).
pub const WORKER_CONFIG_KEYS: [&str; 10] =
    ["slots", "min_disk_mb", "register_deadline_s", "rex", "power_keep_awake", "power_on_battery", "checkouts", "allowed_folders", "path_dirs", "report_unmanaged"];

/// Versioned per-worker managed configuration stored on the control plane,
/// pushed over `/worker/v1/exchange`, and resolved against the worker's own
/// local config (`~/.config/wheelhouse/worker.json` + `settings.json`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerConfig {
    #[serde(default)]
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slots: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_disk_mb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub register_deadline_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power_keep_awake: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power_on_battery: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkouts: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_folders: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_dirs: Option<Vec<String>>,
    /// Report hand-opened local Rex agent panes to the control plane (`unmanaged.v1`).
    /// Defaults to `true` for owner-class host workers (`false` for sandboxes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_unmanaged: Option<bool>,
}

/// Provenance and runtime health report sent by a worker in `Register` and
/// `ExchangeRequest` whenever its local or effective configuration changes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerConfigReport {
    #[serde(default)]
    pub applied_revision: u64,
    #[serde(default)]
    pub local: WorkerConfig,
    #[serde(default)]
    pub effective: WorkerConfig,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub locked_keys: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slots_ceiling: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rex_backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rex_reason: Option<String>,
}

impl WorkerConfig {
    /// System default values used as the base layer beneath worker local and
    /// control-plane overrides.
    pub fn system_defaults() -> Self {
        WorkerConfig {
            revision: 0,
            slots: Some(0),
            min_disk_mb: Some(2048),
            register_deadline_s: Some(60),
            rex: Some("auto".into()),
            power_keep_awake: Some(false),
            power_on_battery: Some(false),
            checkouts: None,
            allowed_folders: None,
            path_dirs: None,
            report_unmanaged: Some(true),
        }
    }

    /// True when no configurable field is set (ignoring `revision`).
    pub fn is_empty(&self) -> bool {
        self.slots.is_none()
            && self.min_disk_mb.is_none()
            && self.register_deadline_s.is_none()
            && self.rex.is_none()
            && self.power_keep_awake.is_none()
            && self.power_on_battery.is_none()
            && self.checkouts.as_ref().is_none_or(BTreeMap::is_empty)
            && self.allowed_folders.is_none()
            && self.path_dirs.is_none()
            && self.report_unmanaged.is_none()
    }

    /// Keys explicitly overridden (non-`None`) in this config.
    pub fn set_keys(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        if self.slots.is_some() {
            out.insert("slots".into());
        }
        if self.min_disk_mb.is_some() {
            out.insert("min_disk_mb".into());
        }
        if self.register_deadline_s.is_some() {
            out.insert("register_deadline_s".into());
        }
        if self.rex.is_some() {
            out.insert("rex".into());
        }
        if self.power_keep_awake.is_some() {
            out.insert("power_keep_awake".into());
        }
        if self.power_on_battery.is_some() {
            out.insert("power_on_battery".into());
        }
        if self.checkouts.as_ref().is_some_and(|m| !m.is_empty()) {
            out.insert("checkouts".into());
        }
        if self.allowed_folders.is_some() {
            out.insert("allowed_folders".into());
        }
        if self.path_dirs.is_some() {
            out.insert("path_dirs".into());
        }
        if self.report_unmanaged.is_some() {
            out.insert("report_unmanaged".into());
        }
        out
    }

    /// Resolve effective configuration with strict precedence:
    /// 1. System defaults
    /// 2. Worker local config (`worker.json` + `settings.json` fallback)
    /// 3. Control-plane managed overrides for keys NOT in `locked_keys`
    ///    (`checkouts` merges local + remote, with remote winning per repo unless locked)
    /// 4. Optional local `slots_ceiling` hard cap (clamps `slots`, including unlimited `0`).
    pub fn resolve(local: &WorkerConfig, remote: Option<&WorkerConfig>, locked_keys: &BTreeSet<String>, slots_ceiling: Option<u32>) -> WorkerConfig {
        let mut eff = Self::system_defaults();
        if let Some(v) = local.slots {
            eff.slots = Some(v);
        }
        if let Some(v) = local.min_disk_mb {
            eff.min_disk_mb = Some(v);
        }
        if let Some(v) = local.register_deadline_s {
            eff.register_deadline_s = Some(v);
        }
        if let Some(v) = &local.rex {
            eff.rex = Some(v.clone());
        }
        if let Some(v) = local.power_keep_awake {
            eff.power_keep_awake = Some(v);
        }
        if let Some(v) = local.power_on_battery {
            eff.power_on_battery = Some(v);
        }
        let mut merged_checkouts = local.checkouts.clone().unwrap_or_default();
        if let Some(v) = &local.allowed_folders {
            eff.allowed_folders = Some(v.clone());
        }
        if let Some(v) = &local.path_dirs {
            eff.path_dirs = Some(v.clone());
        }
        if let Some(v) = local.report_unmanaged {
            eff.report_unmanaged = Some(v);
        }

        if let Some(r) = remote {
            eff.revision = r.revision;
            if !locked_keys.contains("slots")
                && let Some(v) = r.slots
            {
                eff.slots = Some(v);
            }
            if !locked_keys.contains("min_disk_mb")
                && let Some(v) = r.min_disk_mb
            {
                eff.min_disk_mb = Some(v);
            }
            if !locked_keys.contains("register_deadline_s")
                && let Some(v) = r.register_deadline_s
            {
                eff.register_deadline_s = Some(v);
            }
            if !locked_keys.contains("rex")
                && let Some(v) = &r.rex
            {
                eff.rex = Some(v.clone());
            }
            if !locked_keys.contains("power_keep_awake")
                && let Some(v) = r.power_keep_awake
            {
                eff.power_keep_awake = Some(v);
            }
            if !locked_keys.contains("power_on_battery")
                && let Some(v) = r.power_on_battery
            {
                eff.power_on_battery = Some(v);
            }
            if !locked_keys.contains("checkouts")
                && let Some(rc) = &r.checkouts
            {
                for (repo, path) in rc {
                    merged_checkouts.insert(repo.clone(), path.clone());
                }
            }
            if !locked_keys.contains("allowed_folders")
                && let Some(v) = &r.allowed_folders
            {
                eff.allowed_folders = Some(v.clone());
            }
            if !locked_keys.contains("path_dirs")
                && let Some(v) = &r.path_dirs
            {
                eff.path_dirs = Some(v.clone());
            }
            if !locked_keys.contains("report_unmanaged")
                && let Some(v) = r.report_unmanaged
            {
                eff.report_unmanaged = Some(v);
            }
        }

        if !merged_checkouts.is_empty() {
            eff.checkouts = Some(merged_checkouts);
        }
        if let Some(cap) = slots_ceiling.filter(|&c| c > 0) {
            eff.slots = Some(match eff.slots.unwrap_or(0) {
                0 => cap,
                n => n.min(cap),
            });
        }
        eff
    }

    /// Valid `owner/name` repository slug (no traversal or whitespace).
    pub fn valid_repo_slug(repo: &str) -> bool {
        let part = |s: &str| !s.is_empty() && s.len() <= 100 && s != "." && s != ".." && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
        repo.split_once('/').is_some_and(|(o, n)| part(o) && part(n))
    }

    /// Valid single-line absolute or home-relative (`~` / `~/...`) path with no NULs.
    pub fn valid_path(p: &str) -> bool {
        let t = p.trim();
        !t.is_empty() && t.len() <= 4096 && !t.contains(['\0', '\n', '\r']) && (t == "~" || t.starts_with("~/") || t.starts_with('/'))
    }

    /// Validate every populated field against control-plane bounds.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(slots) = self.slots
            && slots > 10_000
        {
            return Err(format!("slots must be 0 to 10000, not {slots}"));
        }
        if let Some(min_disk) = self.min_disk_mb
            && min_disk > 1_048_576
        {
            return Err(format!("min_disk_mb must be 0 to 1048576, not {min_disk}"));
        }
        if let Some(deadline) = self.register_deadline_s
            && !(10..=600).contains(&deadline)
        {
            return Err(format!("register_deadline_s must be 10 to 600, not {deadline}"));
        }
        if let Some(rex) = &self.rex
            && !matches!(rex.as_str(), "auto" | "api" | "cli")
        {
            return Err(format!("rex must be auto, api, or cli, not {rex:?}"));
        }
        if let Some(checkouts) = &self.checkouts {
            if checkouts.len() > 256 {
                return Err("checkouts can list at most 256 repositories".into());
            }
            for (repo, path) in checkouts {
                if !Self::valid_repo_slug(repo) {
                    return Err(format!("checkouts key {repo:?} must be owner/name"));
                }
                if !Self::valid_path(path) {
                    return Err(format!("checkout path for {repo} must be an absolute or ~/ path"));
                }
            }
        }
        if let Some(folders) = &self.allowed_folders {
            if folders.len() > 128 {
                return Err("allowed_folders can list at most 128 folders".into());
            }
            for f in folders {
                if !Self::valid_path(f) {
                    return Err(format!("allowed_folders entry {f:?} must be an absolute or ~/ path"));
                }
            }
        }
        if let Some(dirs) = &self.path_dirs {
            if dirs.len() > 64 {
                return Err("path_dirs can list at most 64 directories".into());
            }
            for d in dirs {
                if !Self::valid_path(d) {
                    return Err(format!("path_dirs entry {d:?} must be an absolute or ~/ path"));
                }
            }
        }
        Ok(())
    }
}

/// The domain line of a sandbox worker's derived ID.
pub const SANDBOX_WORKER_DOMAIN: &str = "wh-sandbox-worker/v1\n";

impl WorkerId {
    /// A sandbox worker's ID, derived so a replaced pod is the same worker
    /// and never counts as new capacity: the first 16 bytes of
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
