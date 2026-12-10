//! Setup actions and write-only secrets (decisions 3 and 5).
//!
//! Secrets (`linear.api_key`, `memory.anthropic_key`) live in the macOS login
//! Keychain and are never returned by any HTTP endpoint once saved. Writing or
//! clearing a secret is refused over the tailnet (`403 Forbidden`).
//!
//! For isolated tests and e2e runs, `WH_TEST_KEYCHAIN_DIR` redirects secret
//! reads and writes to `0o600` files in that directory, but ONLY when
//! `WH_STATE` is also set to a non-default path (refused otherwise, and logged
//! loudly at hub startup).

use anyhow::{Context, Result, anyhow, bail};
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::hub::Shared;
use crate::server::ViaTailnet;

pub const LINEAR_SERVICE: &str = "wheelhouse-linear";
pub const ANTHROPIC_SERVICE: &str = "wheelhouse-anthropic";

static MODEL_DOWNLOADING: AtomicBool = AtomicBool::new(false);
static MODEL_ERROR: Mutex<Option<String>> = Mutex::new(None);

type ApiResult = Result<Json<Value>, (StatusCode, Json<Value>)>;

fn fail(code: StatusCode, msg: impl Into<String>) -> (StatusCode, Json<Value>) {
    (code, Json(json!({ "error": msg.into() })))
}

/// Default state directory (`~/.local/state/wheelhouse`), used to verify that
/// `WH_TEST_KEYCHAIN_DIR` is never active against a real live hub.
fn default_state_dir() -> PathBuf {
    real_user_home().unwrap_or_else(crate::paths::home).join(".local/state/wheelhouse")
}

/// Real login home directory from the OS account database, ignoring `$HOME`
/// overrides so a test hub with a scratch `HOME` can be distinguished from one
/// running with the user's real `HOME` (like Wheelhouse Dev).
fn real_user_home() -> Option<PathBuf> {
    static REAL: OnceLock<Option<PathBuf>> = OnceLock::new();
    REAL.get_or_init(|| {
        let out = std::process::Command::new("sh").args(["-c", r#"eval echo ~"$(id -un)""#]).output().ok()?;
        if !out.status.success() {
            return None;
        }
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if s.is_empty() || s.starts_with('~') { None } else { Some(PathBuf::from(s)) }
    })
    .clone()
}

fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// Whether this hub is a test hub (`WH_STATE` is set and not the default live
/// state directory). Outward setup writes are refused on a test hub unless
/// explicitly pointed at stand-ins.
pub fn is_test_hub() -> bool {
    let Some(state) = std::env::var_os("WH_STATE").filter(|v| !v.is_empty()) else {
        return false;
    };
    let state_path = PathBuf::from(&state);
    !same_path(&state_path, &default_state_dir()) && !same_path(&state_path, &crate::paths::home().join(".local/state/wheelhouse"))
}

fn home_is_isolated() -> bool {
    match real_user_home() {
        Some(real) => !same_path(&crate::paths::home(), &real),
        None => false,
    }
}

fn effective_claude_dir_is_isolated() -> bool {
    let effective = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| crate::paths::home().join(".claude"));
    match real_user_home() {
        Some(real) => {
            let real_claude = real.join(".claude");
            !same_path(&effective, &real_claude) && !effective.starts_with(&real_claude)
        }
        None => false,
    }
}

pub fn tailnet_disabled_reason() -> Option<&'static str> {
    if is_test_hub() && std::env::var_os("WH_TAILSCALE").filter(|v| !v.is_empty()).is_none() { Some("This is a test hub; it doesn't change the tailnet") } else { None }
}

pub fn hooks_disabled_reason() -> Option<&'static str> {
    if is_test_hub() && !effective_claude_dir_is_isolated() { Some("This is a test hub; it doesn't change your Claude Code hooks") } else { None }
}

pub fn skill_disabled_reason() -> Option<&'static str> {
    if is_test_hub() && !home_is_isolated() { Some("This is a test hub; it doesn't change your agent skill") } else { None }
}

pub fn secrets_disabled_reason() -> Option<&'static str> {
    if is_test_hub() && std::env::var_os("WH_TEST_KEYCHAIN_DIR").filter(|v| !v.is_empty()).is_none() { Some("This is a test hub; it doesn't change the Keychain") } else { None }
}

/// Validate `WH_TEST_KEYCHAIN_DIR` if set. Returns:
/// - `Ok(None)` when unset;
/// - `Ok(Some(dir))` when set AND `WH_STATE` is set to a non-default path;
/// - `Err(...)` when set without an isolated `WH_STATE`.
pub fn test_keychain_dir() -> Result<Option<PathBuf>> {
    let Some(raw) = std::env::var_os("WH_TEST_KEYCHAIN_DIR").filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let Some(state) = std::env::var_os("WH_STATE").filter(|v| !v.is_empty()) else {
        bail!("WH_TEST_KEYCHAIN_DIR is refused unless WH_STATE is also set to a non-default path");
    };
    let state_path = PathBuf::from(&state);
    let default = default_state_dir();
    let same = state_path == default || (state_path.exists() && default.exists() && state_path.canonicalize().ok() == default.canonicalize().ok());
    if same {
        bail!("WH_TEST_KEYCHAIN_DIR is refused when WH_STATE points to the default live state dir");
    }
    Ok(Some(PathBuf::from(raw)))
}

/// Log a loud warning at hub startup if `WH_TEST_KEYCHAIN_DIR` is active.
pub fn warn_if_test_keychain_dir() {
    if std::env::var_os("WH_TEST_KEYCHAIN_DIR").is_some_and(|v| !v.is_empty()) {
        match test_keychain_dir() {
            Ok(Some(dir)) => {
                say!("WARNING: WH_TEST_KEYCHAIN_DIR is set ({}); storing test secrets on disk instead of macOS Keychain", dir.display());
            }
            Ok(None) => {}
            Err(e) => {
                say!("WARNING: {e:#}");
            }
        }
    }
}

fn secret_file(dir: &std::path::Path, service: &str) -> Result<PathBuf> {
    if service.is_empty() || !service.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) {
        bail!("invalid keychain service name");
    }
    Ok(dir.join(service))
}

/// Read a secret from `WH_TEST_KEYCHAIN_DIR` (when validly configured) or macOS Keychain.
/// Never logs or exposes the value.
pub fn read_secret(service: &str) -> Option<String> {
    if std::env::var_os("WH_TEST_KEYCHAIN_DIR").is_some_and(|v| !v.is_empty()) {
        let dir = test_keychain_dir().ok().flatten()?;
        let path = secret_file(&dir, service).ok()?;
        let s = std::fs::read_to_string(path).ok()?;
        let t = s.trim().to_string();
        return (!t.is_empty()).then_some(t);
    }
    if is_test_hub() {
        return None;
    }
    let out = std::process::Command::new("security").args(["find-generic-password", "-s", service, "-w"]).output().ok()?;
    let k = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !k.is_empty()).then_some(k)
}

/// Write a secret to `WH_TEST_KEYCHAIN_DIR` (`0o600` file) or macOS Keychain.
pub fn write_secret(service: &str, account: &str, value: &str) -> Result<()> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        bail!("secret value can't be empty");
    }
    if trimmed.contains(['\n', '\r', '\0']) {
        bail!("secret value must be a single line");
    }
    if let Some(dir) = test_keychain_dir()? {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let path = secret_file(&dir, service)?;
        let tmp = dir.join(format!(".{service}.tmp.{}", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.write_all(trimmed.as_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, &path)?;
        return Ok(());
    }
    let st = std::process::Command::new("security")
        .args(["add-generic-password", "-U", "-s", service, "-a", account, "-w", trimmed])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()
        .context("running security add-generic-password")?;
    if !st.status.success() {
        let err = String::from_utf8_lossy(&st.stderr).trim().to_string();
        bail!("Keychain refused to store {service}: {err}");
    }
    Ok(())
}

/// Delete a secret from `WH_TEST_KEYCHAIN_DIR` or macOS Keychain.
pub fn delete_secret(service: &str) -> Result<()> {
    if let Some(dir) = test_keychain_dir()? {
        let path = secret_file(&dir, service)?;
        match std::fs::remove_file(&path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        }
    }
    let st = std::process::Command::new("security")
        .args(["delete-generic-password", "-s", service])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()
        .context("running security delete-generic-password")?;
    // Exit 44 = item not found, which is already cleared.
    if !st.status.success() && st.status.code() != Some(44) {
        let err = String::from_utf8_lossy(&st.stderr).trim().to_string();
        bail!("Keychain couldn't remove {service}: {err}");
    }
    Ok(())
}

/// Status of a write-only secret for schema and `/api/setup`:
/// returns `(configured, source, locked_by_env)` without ever returning the secret text.
pub fn secret_status(service: &str) -> (bool, &'static str, Option<&'static str>) {
    let env_vars: &[&'static str] = match service {
        LINEAR_SERVICE => &["WH_LINEAR_KEY", "LINEAR_API_KEY"],
        ANTHROPIC_SERVICE => &["WH_ANTHROPIC_KEY", "ANTHROPIC_API_KEY"],
        _ => &[],
    };
    for &var in env_vars {
        if std::env::var(var).is_ok_and(|v| !v.trim().is_empty()) {
            return (true, "env", Some(var));
        }
    }
    if read_secret(service).is_some() {
        return (true, "keychain", None);
    }
    (false, "none", None)
}

// ---- skill install / remove ----

fn skill_paths() -> (PathBuf, PathBuf, Vec<PathBuf>, PathBuf, PathBuf) {
    let home = crate::paths::home();
    let shared = home.join(".agents/skills");
    let homes: Vec<PathBuf> = [".claude/skills", ".codex/skills", ".gemini/config/skills"].iter().map(|d| home.join(d)).filter(|d| d.is_dir()).collect();
    let source = if shared.is_dir() { shared.join("wheelhouse") } else { home.join(".claude/skills/wheelhouse") };
    let pi = crate::hooks::pi_agent_dir();
    let pi_link = pi.join("skills/wheelhouse");
    (shared, source, homes, pi, pi_link)
}

pub fn skill_status() -> Value {
    let (_shared, source, homes, _pi, pi_link) = skill_paths();
    let file = source.join("SKILL.md");
    let installed = file.is_file();
    let linked: Vec<String> =
        homes.iter().filter(|h| h.join("wheelhouse").symlink_metadata().is_ok()).map(|h| crate::paths::tilde(&h.join("wheelhouse").to_string_lossy())).collect();
    json!({
        "installed": installed,
        "path": crate::paths::tilde(&file.to_string_lossy()),
        "linked": linked,
        "pi_linked": pi_link.symlink_metadata().is_ok(),
    })
}

pub fn skill_install() -> Result<Value> {
    let (shared, source, homes, pi, pi_link) = skill_paths();
    let home = crate::paths::home();
    std::fs::create_dir_all(&source)?;
    std::fs::write(source.join("SKILL.md"), crate::SKILL)?;
    let pi_linked = pi_link.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink())
        && std::fs::read_link(&pi_link).is_ok_and(|t| t == source || t == home.join(".claude/skills/wheelhouse"));
    if shared.is_dir() {
        for h in &homes {
            let link = h.join("wheelhouse");
            if link.symlink_metadata().is_err() {
                std::os::unix::fs::symlink(&source, &link)?;
            }
        }
        if pi_linked {
            let _ = std::fs::remove_file(&pi_link);
        }
    } else if pi.is_dir() && pi_link.symlink_metadata().is_err() {
        std::fs::create_dir_all(pi.join("skills"))?;
        std::os::unix::fs::symlink(&source, &pi_link)?;
    }
    Ok(skill_status())
}

pub fn skill_remove() -> Result<Value> {
    let (_shared, source, homes, _pi, pi_link) = skill_paths();
    let home = crate::paths::home();
    let pi_linked = pi_link.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink())
        && std::fs::read_link(&pi_link).is_ok_and(|t| t == source || t == home.join(".claude/skills/wheelhouse"));
    if pi_linked {
        let _ = std::fs::remove_file(&pi_link);
    }
    for h in &homes {
        let link = h.join("wheelhouse");
        if link.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
            let _ = std::fs::remove_file(&link);
        }
    }
    let _ = std::fs::remove_file(source.join("SKILL.md"));
    let _ = std::fs::remove_dir(&source);
    Ok(skill_status())
}

// ---- HTTP routes ----

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/setup", get(setup_get))
        .route("/api/setup/secret", post(setup_secret))
        .route("/api/setup/hooks", post(setup_hooks))
        .route("/api/setup/skill", post(setup_skill))
        .route("/api/setup/memory/model", post(setup_memory_model))
        .route("/api/setup/tailnet", post(setup_tailnet))
        .route("/api/setup/push/unsubscribe", post(setup_push_unsubscribe))
}

async fn setup_get(State(shared): State<Shared>, tailnet: Option<Extension<ViaTailnet>>) -> ApiResult {
    let via_tailnet = tailnet.is_some();
    let (push_subs, team_info, panes, push_route) = {
        let core = shared.lock();
        let subs = core.store.push_subs_info().unwrap_or_default();
        let push_route = crate::push::route_words(&core, subs.len());
        let team = core
            .team
            .as_ref()
            .map(|t| {
                json!({
                    "joined": true,
                    "name": t.config.name,
                    "me": t.config.handle,
                    "url": t.config.url,
                })
            })
            .unwrap_or_else(|| json!({ "joined": false }));
        let panes: Vec<Value> = core
            .mirror
            .panes
            .values()
            .filter(|p| p.is_agent())
            .map(|p| {
                let session = core.mirror.sessions.get(&p.session_id).map(|s| s.label.as_str()).unwrap_or(&p.session_id);
                json!({
                    "block": p.block_id,
                    "runtime": p.runtime.name(),
                    "session": session,
                    "name": p.label,
                    "app": p.app(),
                })
            })
            .collect();
        (subs, team, panes, push_route)
    };

    let io = tokio::task::spawn_blocking(move || {
        let (lin_cfg, lin_src, lin_lock) = secret_status(LINEAR_SERVICE);
        let (ant_cfg, ant_src, ant_lock) = secret_status(ANTHROPIC_SERVICE);
        let sec_dis = secrets_disabled_reason();
        let mut hooks = crate::hooks::status();
        hooks["disabled_reason"] = json!(hooks_disabled_reason());
        let mut skill = skill_status();
        skill["disabled_reason"] = json!(skill_disabled_reason());
        let tailnet_dis = tailnet_disabled_reason();
        // On a test hub without a WH_TAILSCALE stand-in, never invoke the real
        // tailscale binary (which would leak the host's tailnet name and login).
        let mut tailnet_st =
            if tailnet_dis.is_some() { json!({ "installed": false, "running": false, "published": false, "url": null, "owner": null }) } else { crate::tailnet::status_info() };
        tailnet_st["disabled_reason"] = json!(tailnet_dis);
        let model_installed = crate::memory_find::model_installed();
        let model_downloading = MODEL_DOWNLOADING.load(Ordering::SeqCst);
        let model_error = MODEL_ERROR.lock().ok().and_then(|g| g.clone());
        json!({
            "test_hub": is_test_hub(),
            "secrets": {
                "linear": { "configured": lin_cfg, "source": lin_src, "locked_by": lin_lock, "disabled_reason": sec_dis },
                "anthropic": { "configured": ant_cfg, "source": ant_src, "locked_by": ant_lock, "disabled_reason": sec_dis },
            },
            "linear": {
                "enabled": crate::linear::enabled(),
                "configured": lin_cfg,
                "source": lin_src,
                "locked_by": lin_lock,
                "disabled_reason": sec_dis,
            },
            "memory": {
                "model": crate::memory_find::MODEL,
                "model_installed": model_installed,
                "model_downloading": model_downloading,
                "model_error": model_error,
                "model_dir": crate::paths::tilde(&crate::memory_find::model_dir().to_string_lossy()),
                "anthropic_configured": ant_cfg,
                "anthropic_source": ant_src,
                "anthropic_disabled_reason": sec_dis,
            },
            "hooks": hooks,
            "skill": skill,
            "tailnet": tailnet_st,
            "power": crate::power::status(),
        })
    })
    .await
    .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?;

    let mut out = io;
    out["via_tailnet"] = json!(via_tailnet);
    out["push"] = json!({
        "enabled": crate::notify::enabled(),
        "count": push_subs.len(),
        "subscriptions": push_subs,
        // Where this Mac's pushes go (`fleet.phone_origin`): none when it pushes its own.
        "route": push_route,
    });
    out["team"] = team_info;
    out["panes"] = Value::Array(panes);
    Ok(Json(out))
}

#[derive(Deserialize)]
struct SecretReq {
    name: String,
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    clear: bool,
}

async fn setup_secret(State(shared): State<Shared>, tailnet: Option<Extension<ViaTailnet>>, Json(req): Json<SecretReq>) -> ApiResult {
    // Decision 3: secrets are NEVER set or cleared over the tailnet.
    if tailnet.is_some() {
        return Err(fail(StatusCode::FORBIDDEN, "Secrets can only be changed on this Mac, never over the tailnet."));
    }
    if let Some(reason) = secrets_disabled_reason() {
        return Err(fail(StatusCode::CONFLICT, reason));
    }
    let (service, account, setting_key) = match req.name.as_str() {
        "linear" => (LINEAR_SERVICE, "linear", "linear.api_key"),
        "anthropic" => (ANTHROPIC_SERVICE, "anthropic", "memory.anthropic_key"),
        other => return Err(fail(StatusCode::BAD_REQUEST, format!("unknown secret {other:?}; use linear or anthropic"))),
    };
    let clear = req.clear;
    let value = req.value;
    if !clear && value.as_deref().map(str::trim).unwrap_or("").is_empty() {
        return Err(fail(StatusCode::BAD_REQUEST, "provide a non-empty value, or set clear: true"));
    }

    let (configured, source, locked_by) = tokio::task::spawn_blocking(move || -> Result<(bool, &'static str, Option<&'static str>)> {
        if clear {
            delete_secret(service)?;
        } else {
            write_secret(service, account, value.as_deref().unwrap_or(""))?;
        }
        if service == ANTHROPIC_SERVICE {
            crate::memory_find::reset_llm_cache();
        }
        Ok(secret_status(service))
    })
    .await
    .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?
    .map_err(|e| fail(StatusCode::BAD_REQUEST, format!("{e:#}")))?;

    let linear_ready = if service == LINEAR_SERVICE { Some(tokio::task::spawn_blocking(|| crate::linear::key().is_some()).await.unwrap_or(false)) } else { None };

    let version = {
        let mut core = shared.lock();
        if let Some(ready) = linear_ready {
            core.linear_ready = ready;
        }
        let v = core.settings_changed(&[setting_key.to_string()]);
        core.live_changed();
        v
    };

    Ok(Json(json!({
        "ok": true,
        "name": req.name,
        "configured": configured,
        "source": source,
        "locked_by": locked_by,
        "version": version,
    })))
}

#[derive(Deserialize)]
struct ActionReq {
    action: String,
}

async fn setup_hooks(State(shared): State<Shared>, Json(req): Json<ActionReq>) -> ApiResult {
    if let Some(reason) = hooks_disabled_reason() {
        return Err(fail(StatusCode::CONFLICT, reason));
    }
    let claude_only = is_test_hub() && !home_is_isolated() && effective_claude_dir_is_isolated();
    let action = req.action;
    let status = tokio::task::spawn_blocking(move || match action.as_str() {
        "install" => {
            if claude_only {
                crate::hooks::install_claude_only()
            } else {
                crate::hooks::install_all()
            }
        }
        "remove" => {
            if claude_only {
                crate::hooks::remove_claude_only()
            } else {
                crate::hooks::remove_all()
            }
        }
        other => Err(anyhow!("action must be install or remove, not {other:?}")),
    })
    .await
    .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?
    .map_err(|e| fail(StatusCode::BAD_REQUEST, format!("{e:#}")))?;

    shared.lock().live_changed();
    Ok(Json(json!({ "ok": true, "hooks": status })))
}

async fn setup_skill(State(shared): State<Shared>, Json(req): Json<ActionReq>) -> ApiResult {
    if let Some(reason) = skill_disabled_reason() {
        return Err(fail(StatusCode::CONFLICT, reason));
    }
    let action = req.action;
    let status = tokio::task::spawn_blocking(move || match action.as_str() {
        "install" => skill_install(),
        "remove" => skill_remove(),
        other => Err(anyhow!("action must be install or remove, not {other:?}")),
    })
    .await
    .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?
    .map_err(|e| fail(StatusCode::BAD_REQUEST, format!("{e:#}")))?;

    shared.lock().live_changed();
    Ok(Json(json!({ "ok": true, "skill": status })))
}

async fn setup_memory_model(State(shared): State<Shared>, Json(req): Json<ActionReq>) -> ApiResult {
    if req.action != "install" {
        return Err(fail(StatusCode::BAD_REQUEST, "action must be install"));
    }
    if crate::memory_find::model_installed() {
        return Ok(Json(json!({ "ok": true, "installed": true, "downloading": false })));
    }
    if MODEL_DOWNLOADING.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
        if let Ok(mut g) = MODEL_ERROR.lock() {
            *g = None;
        }
        let sh = shared.clone();
        tokio::task::spawn_blocking(move || {
            let res = crate::memory_find::fetch();
            if let Err(e) = res {
                if let Ok(mut g) = MODEL_ERROR.lock() {
                    *g = Some(format!("{e:#}"));
                }
            } else {
                crate::memory_find::reset_llm_cache();
            }
            MODEL_DOWNLOADING.store(false, Ordering::SeqCst);
            let mut core = sh.lock();
            core.settings_changed(&["memory.embed".into()]);
            core.live_changed();
        });
    }
    Ok(Json(json!({ "ok": true, "installed": false, "downloading": true })))
}

async fn setup_tailnet(State(shared): State<Shared>, Json(req): Json<ActionReq>) -> ApiResult {
    if let Some(reason) = tailnet_disabled_reason() {
        return Err(fail(StatusCode::CONFLICT, reason));
    }
    let action = req.action;
    let status = tokio::task::spawn_blocking(move || match action.as_str() {
        "publish" => crate::tailnet::publish(),
        "unpublish" => crate::tailnet::unpublish(),
        other => Err(anyhow!("action must be publish or unpublish, not {other:?}")),
    })
    .await
    .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?
    .map_err(|e| fail(StatusCode::BAD_REQUEST, format!("{e:#}")))?;

    shared.lock().live_changed();
    Ok(Json(json!({ "ok": true, "tailnet": status })))
}

#[derive(Deserialize)]
struct PushUnsubReq {
    #[serde(default)]
    endpoint: Option<String>,
    #[serde(default)]
    all: bool,
}

async fn setup_push_unsubscribe(State(shared): State<Shared>, Json(req): Json<PushUnsubReq>) -> ApiResult {
    let removed = {
        let mut core = shared.lock();
        let n = if req.all {
            core.store.push_unsubscribe_all().map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?
        } else if let Some(ep) = req.endpoint.as_deref().filter(|s| !s.is_empty()) {
            core.store.push_unsubscribe(ep).map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
            1
        } else {
            return Err(fail(StatusCode::BAD_REQUEST, "specify endpoint or all: true"));
        };
        core.live_changed();
        n
    };
    let subs = shared.lock().store.push_subs_info().unwrap_or_default();
    Ok(Json(json!({ "ok": true, "removed": removed, "count": subs.len(), "subscriptions": subs })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::ENV_LOCK;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);
    impl EnvGuard {
        fn set(vars: &[(&'static str, Option<&str>)]) -> Self {
            let mut prev = Vec::new();
            for (k, v) in vars {
                prev.push((*k, std::env::var_os(k)));
                unsafe {
                    match v {
                        Some(val) => std::env::set_var(k, val),
                        None => std::env::remove_var(k),
                    }
                }
            }
            EnvGuard(prev)
        }
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (k, v) in self.0.drain(..).rev() {
                unsafe {
                    match v {
                        Some(val) => std::env::set_var(k, val),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
    }

    #[test]
    fn test_keychain_dir_requires_non_default_wh_state_and_writes_0600() {
        let _lock = ENV_LOCK.blocking_lock();
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-kc-test-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        let kc = dir.0.join("kc");
        let st = dir.0.join("state");
        std::fs::create_dir_all(&st).unwrap();
        let kc_s = kc.display().to_string();
        let st_s = st.display().to_string();
        let def_s = default_state_dir().display().to_string();

        // Refused when WH_STATE is unset.
        {
            let _g = EnvGuard::set(&[("WH_TEST_KEYCHAIN_DIR", Some(&kc_s)), ("WH_STATE", None)]);
            assert!(test_keychain_dir().is_err());
        }
        // Refused when WH_STATE is the default live path.
        {
            let _g = EnvGuard::set(&[("WH_TEST_KEYCHAIN_DIR", Some(&kc_s)), ("WH_STATE", Some(&def_s))]);
            assert!(test_keychain_dir().is_err());
        }
        // Allowed when WH_STATE is isolated; writes 0600 file and deletes cleanly.
        {
            let _g = EnvGuard::set(&[("WH_TEST_KEYCHAIN_DIR", Some(&kc_s)), ("WH_STATE", Some(&st_s))]);
            assert_eq!(test_keychain_dir().unwrap(), Some(kc.clone()));
            write_secret(LINEAR_SERVICE, "linear", "lin_api_secret_test").unwrap();
            assert_eq!(read_secret(LINEAR_SERVICE).as_deref(), Some("lin_api_secret_test"));
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(kc.join(LINEAR_SERVICE)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            delete_secret(LINEAR_SERVICE).unwrap();
            assert_eq!(read_secret(LINEAR_SERVICE), None);
        }
    }

    #[tokio::test]
    async fn secret_endpoint_blocks_tailnet_never_echoes_and_updates_linear_ready() {
        let _lock = ENV_LOCK.lock().await;
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-setup-http-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        let kc = dir.0.join("kc");
        let st = dir.0.join("state");
        std::fs::create_dir_all(&st).unwrap();
        let kc_s = kc.display().to_string();
        let st_s = st.display().to_string();
        let _g = EnvGuard::set(&[
            ("WH_TEST_KEYCHAIN_DIR", Some(&kc_s)),
            ("WH_STATE", Some(&st_s)),
            ("WH_LINEAR_KEY", None),
            ("LINEAR_API_KEY", None),
            ("WH_LINEAR_OFF", None),
            ("WH_SETTINGS", Some(&dir.0.join("settings.json").display().to_string())),
        ]);

        let store = crate::store::Store::open(&st.join("wh.db")).unwrap();
        let keys = crate::record::Keyring::open(&st.join("keys")).unwrap();
        let core = crate::hub::Core::new(store, keys, "you").unwrap();
        let shared = Shared::new(core);
        let app = routes().with_state(shared.clone());

        // Tailnet request -> 403 Forbidden.
        let mut tail_req = Request::builder()
            .method("POST")
            .uri("/api/setup/secret")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"name":"linear","value":"lin_secret_xyz"}"#))
            .unwrap();
        tail_req.extensions_mut().insert(ViaTailnet);
        let resp = app.clone().oneshot(tail_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(read_secret(LINEAR_SERVICE), None);

        // Local request -> 200 OK, secret saved, never echoed, linear_ready updated.
        let local_req = Request::builder()
            .method("POST")
            .uri("/api/setup/secret")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"name":"linear","value":"lin_secret_xyz"}"#))
            .unwrap();
        let resp = app.clone().oneshot(local_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(!text.contains("lin_secret_xyz"), "secret leaked in response: {text}");
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["configured"], json!(true));
        assert_eq!(v["source"], json!("keychain"));
        assert!(shared.lock().linear_ready, "core.linear_ready updated immediately");

        // Clear secret -> linear_ready false.
        let clear_req =
            Request::builder().method("POST").uri("/api/setup/secret").header("content-type", "application/json").body(Body::from(r#"{"name":"linear","clear":true}"#)).unwrap();
        let resp = app.clone().oneshot(clear_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(!shared.lock().linear_ready);
    }

    #[tokio::test]
    async fn hooks_skill_tailnet_and_push_setup_actions_work_against_standins() {
        let _lock = ENV_LOCK.lock().await;
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-setup-acts-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        let home = dir.0.join("home");
        let st = dir.0.join("state");
        std::fs::create_dir_all(home.join(".claude/skills")).unwrap();
        std::fs::create_dir_all(&st).unwrap();
        let ts_log = dir.0.join("tailscale.log");
        let ts_bin = dir.0.join("fake-tailscale");
        std::fs::write(
            &ts_bin,
            format!(
                "#!/bin/sh\necho \"$*\" >> {:?}\nif [ \"$1\" = status ]; then\n  echo '{{\"Self\":{{\"UserID\":1,\"DNSName\":\"mac.tail.ts.net.\"}},\"User\":{{\"1\":{{\"LoginName\":\"j@example.com\"}}}},\"CertDomains\":[\"mac.tail.ts.net\"]}}'\n  exit 0\nfi\nif [ \"$1\" = serve ] && [ \"$2\" = status ]; then\n  echo '{{\"Web\":{{}}}}'\n  exit 0\nfi\nexit 0\n",
                ts_log.display().to_string()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&ts_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _g = EnvGuard::set(&[
            ("HOME", Some(&home.display().to_string())),
            ("CLAUDE_CONFIG_DIR", Some(&home.join(".claude").display().to_string())),
            ("WH_STATE", Some(&st.display().to_string())),
            ("WH_TAILSCALE", Some(&ts_bin.display().to_string())),
        ]);

        let mut store = crate::store::Store::open(&st.join("wh.db")).unwrap();
        store.push_subscribe("https://push.example/sub1", "p", "a", Some("Safari")).unwrap();
        let keys = crate::record::Keyring::open(&st.join("keys")).unwrap();
        let core = crate::hub::Core::new(store, keys, "you").unwrap();
        let shared = Shared::new(core);
        let app = routes().with_state(shared.clone());

        // Hooks install & remove in scratch HOME.
        let r = app
            .clone()
            .oneshot(Request::builder().method("POST").uri("/api/setup/hooks").header("content-type", "application/json").body(Body::from(r#"{"action":"install"}"#)).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(crate::hooks::claude_installed());
        let r = app
            .clone()
            .oneshot(Request::builder().method("POST").uri("/api/setup/hooks").header("content-type", "application/json").body(Body::from(r#"{"action":"remove"}"#)).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(!crate::hooks::claude_installed());

        // Skill install & remove in scratch HOME.
        let r = app
            .clone()
            .oneshot(Request::builder().method("POST").uri("/api/setup/skill").header("content-type", "application/json").body(Body::from(r#"{"action":"install"}"#)).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(home.join(".claude/skills/wheelhouse/SKILL.md").is_file());
        let r = app
            .clone()
            .oneshot(Request::builder().method("POST").uri("/api/setup/skill").header("content-type", "application/json").body(Body::from(r#"{"action":"remove"}"#)).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(!home.join(".claude/skills/wheelhouse/SKILL.md").is_file());

        // Tailnet publish & unpublish via fake WH_TAILSCALE.
        let r = app
            .clone()
            .oneshot(Request::builder().method("POST").uri("/api/setup/tailnet").header("content-type", "application/json").body(Body::from(r#"{"action":"publish"}"#)).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let r = app
            .clone()
            .oneshot(Request::builder().method("POST").uri("/api/setup/tailnet").header("content-type", "application/json").body(Body::from(r#"{"action":"unpublish"}"#)).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let log = std::fs::read_to_string(&ts_log).unwrap();
        assert!(log.contains("serve --bg --https=7500"), "{log}");
        assert!(log.contains("serve --https=7500 off"), "{log}");

        // Push unsubscribe clears test store.
        let r = app
            .clone()
            .oneshot(Request::builder().method("POST").uri("/api/setup/push/unsubscribe").header("content-type", "application/json").body(Body::from(r#"{"all":true}"#)).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(shared.lock().store.push_subs().unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_hub_refuses_outward_setup_writes_without_standins_and_reports_reasons() {
        let _lock = ENV_LOCK.lock().await;
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-setup-guard-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        let st = dir.0.join("state");
        std::fs::create_dir_all(&st).unwrap();
        let real_home = real_user_home().expect("real user home");
        let real_home_s = real_home.display().to_string();
        let st_s = st.display().to_string();
        // Test hub (non-default WH_STATE) with real HOME and NO stand-in env vars.
        let _g = EnvGuard::set(&[("HOME", Some(&real_home_s)), ("CLAUDE_CONFIG_DIR", None), ("WH_STATE", Some(&st_s)), ("WH_TAILSCALE", None), ("WH_TEST_KEYCHAIN_DIR", None)]);
        assert!(is_test_hub());

        let mut store = crate::store::Store::open(&st.join("wh.db")).unwrap();
        store.push_subscribe("https://push.example/sub-test-hub", "p", "a", Some("Safari")).unwrap();
        let keys = crate::record::Keyring::open(&st.join("keys")).unwrap();
        let core = crate::hub::Core::new(store, keys, "you").unwrap();
        let shared = Shared::new(core);
        let app = routes().with_state(shared.clone());

        // GET /api/setup reports disabled_reason for tailnet, hooks, skill, and secrets.
        let resp = app.clone().oneshot(Request::builder().uri("/api/setup").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["test_hub"], json!(true));
        assert_eq!(v["tailnet"]["disabled_reason"], json!("This is a test hub; it doesn't change the tailnet"));
        assert_eq!(v["hooks"]["disabled_reason"], json!("This is a test hub; it doesn't change your Claude Code hooks"));
        assert_eq!(v["skill"]["disabled_reason"], json!("This is a test hub; it doesn't change your agent skill"));
        assert_eq!(v["secrets"]["linear"]["disabled_reason"], json!("This is a test hub; it doesn't change the Keychain"));
        assert_eq!(v["secrets"]["anthropic"]["disabled_reason"], json!("This is a test hub; it doesn't change the Keychain"));

        // Each outward setup POST returns 409 Conflict with the exact reason.
        for (uri, payload, expected) in [
            ("/api/setup/tailnet", r#"{"action":"publish"}"#, "doesn't change the tailnet"),
            ("/api/setup/tailnet", r#"{"action":"unpublish"}"#, "doesn't change the tailnet"),
            ("/api/setup/hooks", r#"{"action":"install"}"#, "doesn't change your Claude Code hooks"),
            ("/api/setup/skill", r#"{"action":"install"}"#, "doesn't change your agent skill"),
            ("/api/setup/secret", r#"{"name":"linear","value":"lin_test"}"#, "doesn't change the Keychain"),
        ] {
            let r = app.clone().oneshot(Request::builder().method("POST").uri(uri).header("content-type", "application/json").body(Body::from(payload)).unwrap()).await.unwrap();
            assert_eq!(r.status(), StatusCode::CONFLICT, "{uri} must return 409 on test hub without stand-in");
            let b = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
            let err: Value = serde_json::from_slice(&b).unwrap();
            assert!(err["error"].as_str().is_some_and(|s| s.contains(expected)), "{uri}: {err}");
        }

        // Push unsubscribe operates only on the test hub's own DB and still succeeds.
        let r = app
            .clone()
            .oneshot(Request::builder().method("POST").uri("/api/setup/push/unsubscribe").header("content-type", "application/json").body(Body::from(r#"{"all":true}"#)).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(shared.lock().store.push_subs().unwrap().is_empty());
    }

    #[test]
    fn test_hub_never_reads_real_keychain_and_checks_effective_claude_config_dir() {
        let _lock = ENV_LOCK.blocking_lock();
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-setup-m3-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        let st = dir.0.join("state");
        let scratch_home = dir.0.join("home");
        let fake_bin = dir.0.join("bin");
        let marker = dir.0.join("security-invoked");
        std::fs::create_dir_all(&st).unwrap();
        std::fs::create_dir_all(&scratch_home).unwrap();
        std::fs::create_dir_all(&fake_bin).unwrap();

        // Put a stub `security` binary first on PATH that records invocation and returns a fake secret.
        let sec = fake_bin.join("security");
        std::fs::write(&sec, format!("#!/bin/sh\necho invoked >> {:?}\necho leaked-keychain-secret\n", marker.display().to_string())).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&sec, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let orig_path = std::env::var("PATH").unwrap_or_default();
        let test_path = format!("{}:{orig_path}", fake_bin.display());

        let real_home = real_user_home().expect("real user home");
        let real_claude = real_home.join(".claude").display().to_string();
        let st_s = st.display().to_string();
        let scratch_home_s = scratch_home.display().to_string();
        let scratch_claude_s = scratch_home.join(".claude-alt").display().to_string();

        // 1. Test hub without WH_TEST_KEYCHAIN_DIR must NEVER invoke `security` to read the real Keychain.
        {
            let _g = EnvGuard::set(&[
                ("PATH", Some(&test_path)),
                ("HOME", Some(&scratch_home_s)),
                ("WH_STATE", Some(&st_s)),
                ("WH_TEST_KEYCHAIN_DIR", None),
                ("WH_LINEAR_KEY", None),
                ("LINEAR_API_KEY", None),
                ("CLAUDE_CONFIG_DIR", Some(&real_claude)),
            ]);
            assert!(is_test_hub());
            assert_eq!(read_secret(LINEAR_SERVICE), None, "test hub must not read real Keychain");
            assert_eq!(secret_status(LINEAR_SERVICE), (false, "none", None));
            assert!(!marker.exists(), "security binary must never be spawned on a test hub without WH_TEST_KEYCHAIN_DIR");

            // 2. Scratch HOME + inherited CLAUDE_CONFIG_DIR pointing at real ~/.claude must still be refused!
            assert_eq!(
                hooks_disabled_reason(),
                Some("This is a test hub; it doesn't change your Claude Code hooks"),
                "inherited CLAUDE_CONFIG_DIR at real ~/.claude must refuse hooks even with scratch HOME"
            );
        }

        // 3. Real HOME + scratch CLAUDE_CONFIG_DIR IS isolated.
        {
            let real_home_s = real_home.display().to_string();
            let _g = EnvGuard::set(&[("HOME", Some(&real_home_s)), ("WH_STATE", Some(&st_s)), ("CLAUDE_CONFIG_DIR", Some(&scratch_claude_s))]);
            assert_eq!(hooks_disabled_reason(), None, "isolated CLAUDE_CONFIG_DIR should allow hooks on test hub");
        }

        // 4. Scratch HOME + unset CLAUDE_CONFIG_DIR IS isolated.
        {
            let _g = EnvGuard::set(&[("HOME", Some(&scratch_home_s)), ("WH_STATE", Some(&st_s)), ("CLAUDE_CONFIG_DIR", None)]);
            assert_eq!(hooks_disabled_reason(), None, "scratch HOME with unset CLAUDE_CONFIG_DIR should allow hooks on test hub");
        }
    }
}
