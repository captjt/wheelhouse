//! Worker-side local configuration (`~/.config/wheelhouse/worker.json` +
//! `settings.json` fallback), remote control-plane config merging, hot reload,
//! and folder allowlist enforcement.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use crate::execution::ids::ControlId;
use crate::execution::worker::{WorkerConfig, WorkerConfigReport};

/// `wj_meta` key prefix for persisted per-control-plane managed configs.
pub const META_CONFIG_PREFIX: &str = "config.";

/// Worker-local configuration file (`~/.config/wheelhouse/worker.json`).
/// Allows each Mac to keep its own local defaults, repo checkouts, hard slot
/// ceiling, and locally locked keys that remote control planes cannot override.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalWorkerFile {
    #[serde(flatten)]
    pub config: WorkerConfig,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub locked_keys: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slots_ceiling: Option<u32>,
}

/// Path to this worker's local config file (`~/.config/wheelhouse/worker.json`,
/// or `WH_WORKER_CONFIG` when set).
pub fn worker_config_path() -> PathBuf {
    if let Some(p) = std::env::var_os("WH_WORKER_CONFIG").filter(|v| !v.is_empty()) {
        return PathBuf::from(p);
    }
    crate::review::config::dir().join("worker.json")
}

/// Expand leading `~` or `~/` using `crate::paths::home()`.
pub fn expand_tilde(raw: &str) -> PathBuf {
    let t = raw.trim();
    if t == "~" {
        return crate::paths::home();
    }
    if let Some(rest) = t.strip_prefix("~/") {
        return crate::paths::home().join(rest);
    }
    PathBuf::from(t)
}

/// Validate a local `worker.json` file, returning `Ok(None)` when absent,
/// `Ok(Some(parsed))` when present and valid, or `Err(reason)` when unreadable,
/// malformed JSON, containing unknown keys, or violating field bounds.
pub fn validate_local_file(path: &Path) -> Result<Option<LocalWorkerFile>, String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("couldn't read {}: {e}", crate::paths::tilde(&path.display().to_string()))),
    };
    if raw.trim().is_empty() {
        return Ok(Some(LocalWorkerFile::default()));
    }
    let val: Value = serde_json::from_str(&raw).map_err(|e| format!("invalid JSON: {e}"))?;
    let Some(obj) = val.as_object() else {
        return Err("expected a JSON object".into());
    };
    for key in obj.keys() {
        if !crate::execution::worker::WORKER_CONFIG_KEYS.contains(&key.as_str()) && !matches!(key.as_str(), "locked_keys" | "slots_ceiling" | "revision" | "$schema") {
            return Err(format!("unknown key {key:?}"));
        }
    }
    let parsed: LocalWorkerFile = serde_json::from_value(val).map_err(|e| format!("invalid field value: {e}"))?;
    parsed.config.validate()?;
    if let Some(cap) = parsed.slots_ceiling
        && cap > 10_000
    {
        return Err(format!("slots_ceiling must be 0 to 10000, not {cap}"));
    }
    for k in &parsed.locked_keys {
        if !crate::execution::worker::WORKER_CONFIG_KEYS.contains(&k.as_str()) {
            return Err(format!("unknown locked_keys entry {k:?}"));
        }
    }
    Ok(Some(parsed))
}

/// Load local worker configuration from `worker.json` layered over legacy
/// fallbacks in `settings.json` (`execution.*`, `power.*`, `build/review.repos.*.checkout`).
pub fn load_local(worker_file: &Path, settings_val: &Value) -> LocalWorkerFile {
    let mut local = LocalWorkerFile::default();

    // 1. Legacy fallback from settings.json (only keys explicitly present in settings.json).
    if let Some(exec) = settings_val.get("execution").and_then(Value::as_object) {
        if let Some(s) = exec.get("slots").and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok())
            && s <= 10_000
        {
            local.config.slots = Some(s);
        }
        if let Some(m) = exec.get("min_disk").and_then(Value::as_u64)
            && m <= 1_048_576
        {
            local.config.min_disk_mb = Some(m);
        }
        if let Some(d) = exec.get("register_deadline").and_then(Value::as_u64)
            && (10..=600).contains(&d)
        {
            local.config.register_deadline_s = Some(d);
        }
        if let Some(r) = exec.get("rex").and_then(Value::as_str)
            && matches!(r, "auto" | "api" | "cli")
        {
            local.config.rex = Some(r.to_string());
        }
    }
    if let Some(power) = settings_val.get("power").and_then(Value::as_object) {
        if let Some(k) = power.get("keep_awake").and_then(Value::as_bool) {
            local.config.power_keep_awake = Some(k);
        }
        if let Some(b) = power.get("on_battery").and_then(Value::as_bool) {
            local.config.power_on_battery = Some(b);
        }
    }
    // Checkouts explicitly configured in settings.json under build.repos or review.repos.
    let mut checkouts = BTreeMap::new();
    for section in ["review", "build"] {
        if let Some(repos) = settings_val.get(section).and_then(|v| v.get("repos")).and_then(Value::as_object) {
            for (slug, cfg) in repos {
                if WorkerConfig::valid_repo_slug(slug)
                    && let Some(p) = cfg.get("checkout").and_then(Value::as_str)
                    && WorkerConfig::valid_path(p)
                {
                    checkouts.insert(slug.clone(), p.trim().to_string());
                }
            }
        }
    }

    // 2. Overlay worker.json if present and valid.
    if let Ok(raw) = std::fs::read_to_string(worker_file)
        && !raw.trim().is_empty()
        && let Ok(parsed) = serde_json::from_str::<LocalWorkerFile>(&raw)
    {
        let c = parsed.config;
        if c.slots.is_some() {
            local.config.slots = c.slots;
        }
        if c.min_disk_mb.is_some() {
            local.config.min_disk_mb = c.min_disk_mb;
        }
        if c.register_deadline_s.is_some() {
            local.config.register_deadline_s = c.register_deadline_s;
        }
        if c.rex.is_some() {
            local.config.rex = c.rex;
        }
        if c.power_keep_awake.is_some() {
            local.config.power_keep_awake = c.power_keep_awake;
        }
        if c.power_on_battery.is_some() {
            local.config.power_on_battery = c.power_on_battery;
        }
        if let Some(wc) = c.checkouts {
            for (slug, p) in wc {
                if WorkerConfig::valid_repo_slug(&slug) && WorkerConfig::valid_path(&p) {
                    checkouts.insert(slug, p.trim().to_string());
                }
            }
        }
        if c.allowed_folders.is_some() {
            local.config.allowed_folders = c.allowed_folders;
        }
        if c.path_dirs.is_some() {
            local.config.path_dirs = c.path_dirs;
        }
        if c.report_unmanaged.is_some() {
            local.config.report_unmanaged = c.report_unmanaged;
        }
        local.locked_keys.extend(parsed.locked_keys);
        if parsed.slots_ceiling.is_some() {
            local.slots_ceiling = parsed.slots_ceiling;
        }
    }

    if !checkouts.is_empty() {
        local.config.checkouts = Some(checkouts);
    }

    // Environment variable lock for WH_KEEP_AWAKE surfaces accurately in locked_keys.
    if let Ok(v) = std::env::var(crate::power::ENV) {
        local.config.power_keep_awake = Some(crate::power::parse_switch(&v));
        local.locked_keys.insert("power_keep_awake".into());
    }

    local
}

/// Live in-memory worker configuration state protected by a leaf `RwLock`
/// (never held across I/O, awaits, or the hub lock).
#[derive(Clone, Debug)]
pub struct LiveConfig {
    /// Local overrides (`worker.json` + `settings.json` fallback, or boot defaults in tests).
    pub local: WorkerConfig,
    pub locked_keys: BTreeSet<String>,
    pub slots_ceiling: Option<u32>,
    /// Managed configs pushed by each control plane, persisted in `wj_meta`.
    pub remote_by_control: HashMap<ControlId, WorkerConfig>,
    /// Last applied revision per control plane.
    pub applied_revision: HashMap<ControlId, u64>,
    /// Current resolved effective config.
    pub effective: WorkerConfig,
    /// Whether this worker loads local files from disk on reload (true for real `worker::boot`, false for isolated unit tests unless configured).
    pub use_local_files: bool,
    /// Optional custom `worker.json` path for tests.
    pub worker_file_override: Option<PathBuf>,
    /// Default `RexSetting` derived from `settings.json` on the last `reload_local_config`
    /// (`None` until reloaded, preserving boot `initial_rex` in unit tests).
    pub default_rex: Option<super::rex::RexSetting>,
}

impl LiveConfig {
    pub fn from_settings(settings: &super::Settings, local_file: Option<LocalWorkerFile>) -> Self {
        let mut local = local_file.unwrap_or_default();
        // Keep test/boot Settings values reflected in local config when not already specified.
        if local.config.slots.is_none() && settings.slots != u32::MAX {
            local.config.slots = Some(settings.slots);
        }
        let default_deadline_s = crate::execution::transition::REGISTER_DEADLINE_MS / 1000;
        if local.config.register_deadline_s.is_none() && settings.register_deadline.as_secs() != default_deadline_s {
            local.config.register_deadline_s = Some(settings.register_deadline.as_secs());
        }
        if local.config.min_disk_mb.is_none() && settings.workspace.min_disk_mb != 2048 {
            local.config.min_disk_mb = Some(settings.workspace.min_disk_mb);
        }
        let effective = WorkerConfig::resolve(&local.config, None, &local.locked_keys, local.slots_ceiling);
        LiveConfig {
            local: local.config,
            locked_keys: local.locked_keys,
            slots_ceiling: local.slots_ceiling,
            remote_by_control: HashMap::new(),
            applied_revision: HashMap::new(),
            effective,
            use_local_files: settings.use_local_config,
            worker_file_override: settings.worker_config_path.clone(),
            default_rex: None,
        }
    }

    /// Active control-plane managed config (highest non-zero revision across enrolled control planes).
    pub fn active_remote(&self) -> Option<&WorkerConfig> {
        self.remote_by_control.values().filter(|c| c.revision > 0).max_by_key(|c| c.revision)
    }

    /// Recompute `effective` from `local` + the active remote config(s).
    /// When a remote control plane pushed a config, its overrides apply (preferring
    /// the highest non-zero revision across enrolled control planes if multiple exist).
    pub fn recompute(&mut self) {
        let active_remote = self.active_remote();
        self.effective = WorkerConfig::resolve(&self.local, active_remote, &self.locked_keys, self.slots_ceiling);
    }

    pub fn report(&self, control: ControlId, rex_backend: String, rex_reason: String) -> WorkerConfigReport {
        WorkerConfigReport {
            applied_revision: self.applied_revision.get(&control).copied().unwrap_or(0),
            local: self.local.clone(),
            effective: self.effective.clone(),
            locked_keys: self.locked_keys.clone(),
            slots_ceiling: self.slots_ceiling,
            version: Some(env!("CARGO_PKG_VERSION").to_string()),
            commit: Some(env!("WH_COMMIT").to_string()),
            branch: Some(env!("WH_BRANCH").to_string()),
            rex_backend: Some(rex_backend),
            rex_reason: Some(rex_reason),
        }
    }
}

/// Check whether `folder` is allowed under `allowed_folders`.
/// When `allowed_folders` is `None` or empty, any folder is allowed.
pub fn check_folder_allowed(folder: &Path, allowed_folders: Option<&[String]>) -> Result<(), String> {
    let Some(roots) = allowed_folders.filter(|r| !r.is_empty()) else {
        return Ok(());
    };
    let target = std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
    for raw in roots {
        let expanded = expand_tilde(raw);
        let root = std::fs::canonicalize(&expanded).unwrap_or(expanded);
        if target == root || target.starts_with(&root) {
            return Ok(());
        }
    }
    Err(format!("{} is outside this worker's allowed_folders", folder.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precedence_respects_local_locks_slots_ceiling_and_checkout_merge() {
        let mut local_checkouts = BTreeMap::new();
        local_checkouts.insert("acme/a".into(), "/local/a".into());
        local_checkouts.insert("acme/b".into(), "/local/b".into());
        let local =
            WorkerConfig { slots: Some(8), min_disk_mb: Some(4096), checkouts: Some(local_checkouts), path_dirs: Some(vec!["/opt/local/bin".into()]), ..Default::default() };

        let mut remote_checkouts = BTreeMap::new();
        remote_checkouts.insert("acme/b".into(), "/remote/b".into());
        remote_checkouts.insert("acme/c".into(), "/remote/c".into());
        let remote = WorkerConfig {
            revision: 3,
            slots: Some(12),
            min_disk_mb: Some(1024),
            checkouts: Some(remote_checkouts),
            path_dirs: Some(vec!["/evil/bin".into()]),
            power_keep_awake: Some(true),
            ..Default::default()
        };

        let locked: BTreeSet<String> = ["path_dirs".to_string()].into_iter().collect();
        let eff = WorkerConfig::resolve(&local, Some(&remote), &locked, Some(6));

        assert_eq!(eff.revision, 3);
        assert_eq!(eff.slots, Some(6), "clamped by local slots_ceiling");
        assert_eq!(eff.min_disk_mb, Some(1024), "remote overrides unlocked local");
        assert_eq!(eff.power_keep_awake, Some(true));
        assert_eq!(eff.path_dirs, Some(vec!["/opt/local/bin".into()]), "locked key stays local");
        let co = eff.checkouts.unwrap();
        assert_eq!(co.get("acme/a").map(String::as_str), Some("/local/a"));
        assert_eq!(co.get("acme/b").map(String::as_str), Some("/remote/b"));
        assert_eq!(co.get("acme/c").map(String::as_str), Some("/remote/c"));
    }

    #[test]
    fn allowed_folders_enforces_root_containment() {
        let tmp = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-cfg-allow-{}", crate::control::store::new_id().short())));
        let allowed_root = tmp.join("work");
        let inside = allowed_root.join("app");
        let outside = tmp.join("other");
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let allow = vec![allowed_root.to_string_lossy().into_owned()];
        assert!(check_folder_allowed(&inside, Some(&allow)).is_ok());
        assert!(check_folder_allowed(&allowed_root, Some(&allow)).is_ok());
        assert!(check_folder_allowed(&outside, Some(&allow)).is_err());
        assert!(check_folder_allowed(&outside, None).is_ok());
        assert!(check_folder_allowed(&outside, Some(&[])).is_ok());
    }

    #[test]
    fn validate_local_file_checks_syntax_unknown_keys_and_bounds() {
        let tmp = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-cfg-val-{}", crate::control::store::new_id().short())));
        std::fs::create_dir_all(&tmp.0).unwrap();

        // Missing file -> Ok(None).
        let missing = tmp.join("missing.json");
        assert_eq!(validate_local_file(&missing), Ok(None));

        // Empty file -> Ok(Some(default)).
        let empty = tmp.join("empty.json");
        std::fs::write(&empty, "  \n").unwrap();
        assert_eq!(validate_local_file(&empty), Ok(Some(LocalWorkerFile::default())));

        // Valid worker.json -> Ok(Some(..)).
        let valid = tmp.join("valid.json");
        std::fs::write(&valid, r#"{ "slots": 4, "slots_ceiling": 6, "locked_keys": ["path_dirs"], "checkouts": { "acme/api": "~/git/acme-api" }, "rex": "auto" }"#).unwrap();
        let parsed = validate_local_file(&valid).unwrap().expect("parsed");
        assert_eq!(parsed.config.slots, Some(4));
        assert_eq!(parsed.slots_ceiling, Some(6));
        assert!(parsed.locked_keys.contains("path_dirs"));

        // Malformed JSON -> Err.
        let bad_json = tmp.join("bad.json");
        std::fs::write(&bad_json, r#"{ "slots": 4, "#).unwrap();
        let err = validate_local_file(&bad_json).unwrap_err();
        assert!(err.contains("invalid JSON"), "{err}");

        // Unknown top-level key -> Err.
        let typo = tmp.join("typo.json");
        std::fs::write(&typo, r#"{ "sltos": 4 }"#).unwrap();
        let err = validate_local_file(&typo).unwrap_err();
        assert!(err.contains("unknown key") && err.contains("sltos"), "{err}");

        // Invalid field value / bounds -> Err.
        let bad_rex = tmp.join("bad_rex.json");
        std::fs::write(&bad_rex, r#"{ "rex": "bogus" }"#).unwrap();
        assert!(validate_local_file(&bad_rex).unwrap_err().contains("rex"));

        let bad_lock = tmp.join("bad_lock.json");
        std::fs::write(&bad_lock, r#"{ "locked_keys": ["not_a_key"] }"#).unwrap();
        assert!(validate_local_file(&bad_lock).unwrap_err().contains("unknown locked_keys"));

        let bad_cap = tmp.join("bad_cap.json");
        std::fs::write(&bad_cap, r#"{ "slots_ceiling": 99999 }"#).unwrap();
        assert!(validate_local_file(&bad_cap).unwrap_err().contains("slots_ceiling"));
    }
}
