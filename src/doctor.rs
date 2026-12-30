//! `wh doctor`: what's set up, what isn't, and what to do about each.
//!
//! Strictly read-only: never starts daemons, mutates plists, edits `worker.json`,
//! or writes defaults. Determines this Mac's role locally before touching any
//! remote URL, so thin workers and client-only Macs never get false control-plane
//! warnings or `wh up` suggestions that would clobber `dev.wheelhouse.worker`.

use anyhow::{Result, bail};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::execution::spec::AgentApp;
use crate::execution::worker::WorkerConfigReport;
use crate::worker::probe::ProbeResult;
use crate::worker::status::WorkerPowerStatus;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Level {
    Ok,
    Note,
    Warn,
    Bad,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    level: Level,
    what: String,
    text: String,
    fix: Option<String>,
}

#[derive(Default)]
struct Report {
    bad: usize,
    warn: usize,
    entries: Vec<Entry>,
    quiet: bool,
    started: bool,
}

impl Report {
    #[cfg(test)]
    fn quiet() -> Self {
        Report { quiet: true, ..Default::default() }
    }

    fn section(&mut self, title: &str) {
        if !self.quiet {
            if self.started {
                println!("\n{title}");
            } else {
                println!("{title}");
            }
        }
        self.started = true;
    }

    fn emit(&mut self, level: Level, what: &str, text: &str, fix: Option<&str>) {
        let mark = match level {
            Level::Ok => "✓",
            Level::Note => "·",
            Level::Warn => {
                self.warn += 1;
                "!"
            }
            Level::Bad => {
                self.bad += 1;
                "✗"
            }
        };
        self.entries.push(Entry { level, what: what.to_string(), text: text.to_string(), fix: fix.map(str::to_string) });
        if !self.quiet {
            println!("  {mark} {what:<10} {text}");
            if let Some(f) = fix {
                println!("    {:<10} → {f}", "");
            }
        }
    }

    fn ok(&mut self, what: &str, text: &str) {
        self.emit(Level::Ok, what, text, None);
    }

    fn note(&mut self, what: &str, text: &str, fix: &str) {
        self.emit(Level::Note, what, text, Some(fix));
    }

    fn warn(&mut self, what: &str, text: &str, fix: &str) {
        self.emit(Level::Warn, what, text, Some(fix));
    }

    fn bad(&mut self, what: &str, text: &str, fix: &str) {
        self.emit(Level::Bad, what, text, Some(fix));
    }
}

/// Which role this Mac serves, determined strictly locally before hitting any
/// remote control-plane URL.
#[derive(Clone, Debug, PartialEq, Eq)]
enum HostRole {
    ControlPlane { running: bool, mode: Option<Value> },
    ThinWorker { running: bool, control_url: Option<String>, mode: Option<Value> },
    ClientOnly { control_url: Option<String> },
    Unconfigured,
}

#[derive(Clone, Debug, Default)]
struct HostSignals {
    local_mode: Option<Value>,
    local_hub_status_ok: bool,
    worker_plist: bool,
    hub_plist: bool,
    worker_journal: bool,
    worker_json: bool,
    hub_db: bool,
    configured_control_url: Option<String>,
    has_owner_token: bool,
}

fn normalize_url(raw: &str) -> Option<String> {
    let s = raw.trim().trim_end_matches('/');
    if s.is_empty() {
        return None;
    }
    if s.starts_with("http://") || s.starts_with("https://") { Some(s.to_string()) } else { None }
}

/// Pure local-first role detection from local socket and filesystem signals.
fn detect_role(s: &HostSignals) -> HostRole {
    if let Some(mode) = &s.local_mode {
        match mode["mode"].as_str() {
            Some("worker") => {
                let control_url = mode["control"].as_str().and_then(normalize_url).or_else(|| s.configured_control_url.clone());
                return HostRole::ThinWorker { running: true, control_url, mode: Some(mode.clone()) };
            }
            Some("hub") => return HostRole::ControlPlane { running: true, mode: Some(mode.clone()) },
            _ => {}
        }
    }
    if s.local_hub_status_ok {
        return HostRole::ControlPlane { running: true, mode: None };
    }
    if s.worker_plist || ((s.worker_journal || s.worker_json) && !s.hub_db) {
        return HostRole::ThinWorker { running: false, control_url: s.configured_control_url.clone(), mode: None };
    }
    if s.hub_plist || s.hub_db {
        return HostRole::ControlPlane { running: false, mode: None };
    }
    if s.configured_control_url.is_some() || s.has_owner_token {
        return HostRole::ClientOnly { control_url: s.configured_control_url.clone() };
    }
    HostRole::Unconfigured
}

fn hub_plist_path() -> PathBuf {
    crate::service::hub_plist_path()
}

fn worker_plist_path() -> PathBuf {
    crate::service::worker_plist_path()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InstallKind {
    /// Installed via Homebrew (`opt/wheelhouse` / `Cellar/wheelhouse`).
    Homebrew,
    /// Installed from a release tarball (`scripts/install.sh`) with a bundled `Wheelhouse.app`.
    Bundled,
    /// Built from a local source checkout.
    Source,
}

fn detect_install_kind() -> InstallKind {
    if crate::paths::is_homebrew_install() {
        InstallKind::Homebrew
    } else if crate::app::bundled().is_some() {
        InstallKind::Bundled
    } else {
        InstallKind::Source
    }
}

fn app_fix(install: InstallKind, version_mismatch: bool) -> &'static str {
    match install {
        InstallKind::Homebrew if version_mismatch => "wh setup (or brew upgrade wheelhouse && wh setup)",
        InstallKind::Homebrew | InstallKind::Bundled => "wh setup",
        InstallKind::Source => "just app (needs Xcode 26)",
    }
}

fn hub_restart_fix(install: InstallKind) -> &'static str {
    match install {
        InstallKind::Homebrew | InstallKind::Bundled => "wh setup restarts the hub and updates Wheelhouse.app (or wh up)",
        InstallKind::Source => "wh up restarts it on this one",
    }
}

fn worker_restart_fix(install: InstallKind) -> &'static str {
    match install {
        InstallKind::Homebrew | InstallKind::Bundled => "wh setup restarts the thin worker and updates Wheelhouse.app (or wh up --worker)",
        InstallKind::Source => "wh up --worker restarts it on this build",
    }
}

fn remote_upgrade_fix(install: InstallKind, is_thin_worker: bool) -> &'static str {
    match (install, is_thin_worker) {
        (InstallKind::Homebrew, _) => "brew upgrade wheelhouse && wh setup",
        (InstallKind::Bundled, true) => "re-run install.sh (or wh setup)",
        (InstallKind::Bundled, false) => "re-run install.sh to stay on the same build",
        (InstallKind::Source, true) => "update this Mac's build and restart with `wh up --worker`",
        (InstallKind::Source, false) => "update this Mac's wh binary to stay on the same build",
    }
}

fn worker_journal_path() -> PathBuf {
    crate::paths::state_dir().join("worker/journal.db")
}

fn configured_control_url() -> Option<String> {
    if let Ok(raw) = std::env::var("WH_CONTROL")
        && let Some(u) = normalize_url(&raw)
    {
        return Some(u);
    }
    crate::settings::load().ok().and_then(|s| crate::settings::registry::control_from(&s)).and_then(|u| normalize_url(&u))
}

fn env_owner_token_set() -> bool {
    std::env::var("WH_OWNER_TOKEN").ok().is_some_and(|v| !v.trim().is_empty())
}

fn gather_host_signals() -> HostSignals {
    let mut local_mode = None;
    let mut local_hub_status_ok = false;
    match crate::client::call_local("GET", "/api/v1/worker/mode", &[], None, Duration::from_secs(2)) {
        Ok((200, bytes)) => {
            local_mode = serde_json::from_slice(&bytes).ok();
        }
        Ok(_) => {
            // Older hub binary that predates `/api/v1/worker/mode`: probe `/api/status` locally.
            if let Ok((200, _)) = crate::client::call_local("GET", "/api/status", &[], None, Duration::from_secs(2)) {
                local_hub_status_ok = true;
            }
        }
        Err(_) => {}
    }
    HostSignals {
        local_mode,
        local_hub_status_ok,
        worker_plist: worker_plist_path().exists(),
        hub_plist: hub_plist_path().exists(),
        worker_journal: worker_journal_path().exists(),
        worker_json: crate::worker::config::worker_config_path().exists(),
        hub_db: crate::paths::db().exists(),
        configured_control_url: configured_control_url(),
        has_owner_token: env_owner_token_set() || crate::control::auth::owner_token_path().is_file(),
    }
}

fn git_checkout(p: &str) -> bool {
    crate::paths::expand(p).join(".git").exists()
}

/// Strictly local Unix socket GET (never routed to a remote control plane).
fn get_local(path: &str) -> Option<Value> {
    let (status, bytes) = crate::client::call_local("GET", path, &[], None, Duration::from_secs(5)).ok()?;
    if !(200..300).contains(&status) {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

pub fn run() -> Result<()> {
    let mut r = Report::default();
    println!("Wheelhouse doctor\n");

    let signals = gather_host_signals();
    match detect_role(&signals) {
        HostRole::ControlPlane { running: true, .. } => run_control_plane(&mut r, &signals),
        HostRole::ThinWorker { running: true, control_url, mode } => run_thin_worker(&mut r, &signals, control_url.as_deref(), mode.as_ref()),
        HostRole::ClientOnly { control_url } => run_client_only(&mut r, control_url.as_deref()),
        HostRole::ThinWorker { running: false, control_url, .. } => offline_thin_worker(&mut r, &signals, control_url.as_deref()),
        HostRole::ControlPlane { running: false, .. } => offline_control_plane(&mut r, &signals),
        HostRole::Unconfigured => offline_unconfigured(&mut r),
    }

    finish(r)
}

// ---- Control plane (full hub) -----------------------------------------------------------

fn run_control_plane(r: &mut Report, signals: &HostSignals) {
    r.section("The hub");
    let Some(status) = get_local("/api/status") else {
        r.bad("hub", "not running, or not answering on its socket", "wh up (it starts at login after that), or wh serve in a terminal");
        offline_control_plane_checks(r, signals);
        return;
    };

    // Inspect local worker status to detect dual-brain (full hub also enrolled with another Studio).
    let worker_status = get_local("/api/v1/worker/status");
    let dual_endpoints: Vec<String> = worker_status
        .as_ref()
        .and_then(|ws| ws["links"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|l| l["endpoint"].as_str().filter(|s| !s.is_empty()).map(str::to_string))
        .collect();
    if dual_endpoints.is_empty() {
        r.ok("role", "control plane (full hub)");
    } else {
        r.ok("role", &format!("control plane (dual-brain hub; worker also enrolled with {})", dual_endpoints.join(", ")));
    }

    let install = detect_install_kind();
    let commit = status["commit"].as_str().unwrap_or("unknown");
    let mine = env!("WH_COMMIT");
    r.ok("hub", &format!("running for {}m (pid {}), built from {commit}", status["uptime_secs"].as_u64().unwrap_or(0) / 60, status["pid"]));
    if commit != mine && commit != "unknown" && mine != "unknown" {
        r.warn("version", &format!("the hub runs {commit}, but this wh is {mine}"), hub_restart_fix(install));
    }

    check_hub_plists(r, signals.hub_plist, signals.worker_plist);
    check_state_dir_perms(r, &crate::paths::state_dir());
    store_files(r);
    waiting_entries(r);
    if !dual_endpoints.is_empty()
        && let Some(ws) = &worker_status
    {
        check_worker_links_and_rotation(r, ws);
    }
    if signals.worker_json {
        let _ = check_worker_json_file(r, &crate::worker::config::worker_config_path());
    }

    crypto_status(r, Some(&status));

    fleet(r);

    r.section("Agents");
    // Rex should be installed and followed.
    for rt in status["runtimes"].as_array().into_iter().flatten() {
        let (name, title) = (rt["name"].as_str().unwrap_or("?"), rt["title"].as_str().unwrap_or("?"));
        let hint = "is Rex running? rex whoami says which server it's on";
        if rt["connected"] == true {
            r.ok(name, "following your panes");
        } else if rt["installed"] != true {
            r.bad(name, &format!("{title} isn't installed"), "install Rex");
        } else {
            let msg = format!("not connected: {}", rt["error"].as_str().unwrap_or("connecting"));
            r.bad(name, &msg, hint);
        }
    }
    check_local_harnesses(r, &[]);

    r.section("Tools");
    check_gh(r);
    check_luajit(r);
    match status["tailnet"]["url"].as_str() {
        Some(u) => r.ok("tailnet", &format!("{u} (answers only {})", status["tailnet"]["owner"].as_str().unwrap_or("you"))),
        None => r.note("tailnet", "Tailscale not seen: the app is on this Mac only", "install Tailscale for your phone, then wh web --publish"),
    }
    match status["power"]["state"].as_str() {
        Some("awake") => r.ok("awake", "the hub keeps this Mac awake: agents work while it's locked"),
        Some("battery") => r.note("awake", "on battery, so the Mac sleeps as usual", "wh settings set power.on_battery true, to stay awake on battery too"),
        Some("failed") => {
            r.warn("awake", status["power"]["note"].as_str().unwrap_or("macOS wouldn't keep this Mac awake"), "wh doctor again; pmset -g assertions shows who holds what")
        }
        Some(_) => {
            let fix = match status["power"]["locked_by"].as_str() {
                Some(var) => format!("{var}=on where the hub starts (it overrides the setting), then restart the hub"),
                None => "wh settings set power.keep_awake true".into(),
            };
            r.note("awake", "the Mac sleeps when it's idle or locked, and agents stop until it wakes", &fix);
        }
        None => {}
    }

    r.section("Protocols");
    let state = get_local("/api/state").unwrap_or_default();
    let settings = get_local("/api/settings").unwrap_or_default();
    if let Some(e) = settings["set_error"].as_str() {
        r.bad("settings", &format!("settings.json doesn't load: {e}"), "fix it, or move it aside; Settings rewrites it");
    }
    let review = get_local("/api/review").unwrap_or_default();
    match (review["enabled"].as_bool(), review["config_error"].as_str()) {
        (_, Some(e)) if review["enabled"] == true => r.bad("review", &format!("its config doesn't load: {e}"), "fix review.lua, or the setting named in the error"),
        (Some(true), _) => {
            if review["rex_reviewer_running"] == true {
                r.bad("review", "on, while rex-reviewer's watcher also runs: two tools would review the same PRs", "rex-reviewer down");
            } else if review["paused"] == true {
                r.note("review", "on, paused", "wh review resume");
            } else {
                r.ok("review", &format!("on: a checked review {}", review["post_rule"]["text"].as_str().unwrap_or("waits for you to post it")));
            }
        }
        _ => r.note("review", "off", "set up review.lua (docs/review.md), then wh review on"),
    }
    let build = get_local("/api/build").unwrap_or_default();
    if let Some(e) = build["config_error"].as_str() {
        r.bad("build", &format!("its config doesn't load: {e}"), "fix build.lua, or the setting named in the error");
    } else if build["paused"] == true {
        r.note("build", "paused: nothing starts or moves on its own", "wh build resume");
    } else {
        r.ok("build", "ready");
    }
    let repos = settings["build"]["config"]["repos"].as_object().cloned().unwrap_or_default();
    for (slug, repo) in &repos {
        let checkout = repo["checkout"].as_str().unwrap_or("");
        if !git_checkout(checkout) {
            r.warn(slug, &format!("{checkout} isn't a git checkout"), "clone it there, or change its checkout in build.lua or review.lua");
        } else if repo["checks"].as_array().is_none_or(|c| c.is_empty()) {
            r.note(slug, "no witnessed checks: done rests on what agents say, and merges", "add its checks in Settings → Repos (docs/verify.md)");
        } else {
            let names: Vec<&str> = repo["checks"].as_array().into_iter().flatten().filter_map(|c| c["name"].as_str()).collect();
            r.ok(slug, &format!("checks: {}", names.join(", ")));
        }
    }
    if state["linear"] == true {
        r.ok("linear", "a key is set: issues link and come in");
    } else {
        r.note("linear", "the hub has no key: it links issues a PR names, but can't read them", "wh setup-linear, so issues seed intents, comments come in, and intake works");
    }

    r.section("Memory");
    memory(r);

    r.section("Apps");
    check_mac_app_local(r, crate::app::installed().as_deref(), install);
    completion(r);
    let attention = state["attention"].as_array().map_or(0, Vec::len);
    if attention > 0 {
        r.note("attention", &format!("{attention} docket{} need{} a look", if attention == 1 { "" } else { "s" }, if attention == 1 { "s" } else { "" }), "wh attention");
    }
}

// ---- Thin worker (`dev.wheelhouse.worker`) ----------------------------------------------

struct ThinWorkerInputs<'a> {
    mode: Option<&'a Value>,
    worker_status: Option<&'a Value>,
    control_url: Option<&'a str>,
    cli_commit: &'a str,
    worker_plist: bool,
    hub_plist: bool,
    state_dir: &'a Path,
    journal_path: &'a Path,
    worker_json_path: &'a Path,
    owner_token_env: bool,
    owner_token_path: &'a Path,
    remote_result: RemoteStatusResult,
    probe: &'a ProbeResult,
    codex_config_toml: Option<&'a str>,
    caffeinate_exists: bool,
    keep_awake_env_locked: bool,
    mac_app_path: Option<&'a Path>,
    mac_app_hub_address: Option<&'a str>,
    install: InstallKind,
    check_shell_completion: bool,
}

fn run_thin_worker(r: &mut Report, signals: &HostSignals, control_url: Option<&str>, mode: Option<&Value>) {
    let worker_status = get_local("/api/v1/worker/status");
    let effective_url = control_url
        .map(str::to_string)
        .or_else(|| worker_status.as_ref().and_then(|ws| ws["links"].as_array()).and_then(|ls| ls.iter().find_map(|l| l["endpoint"].as_str().and_then(normalize_url))));
    let extra_path_dirs: Vec<String> = worker_status
        .as_ref()
        .and_then(|ws| ws["config_report"]["effective"]["path_dirs"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    let probe = crate::worker::probe::probe_now(&local_probe_path(&extra_path_dirs));
    let codex_toml = std::fs::read_to_string(codex_config_path()).ok();
    let remote_result = if crate::client::is_forced_local() {
        RemoteStatusResult::SkippedLocal
    } else if let Some(url) = effective_url.as_deref() {
        probe_remote_control(url, true)
    } else {
        RemoteStatusResult::NoUrl
    };
    let app_path = crate::app::installed();
    let hub_addr = app_path.as_ref().and_then(|_| read_mac_app_hub_address());
    let state_dir = crate::paths::state_dir();
    let journal_path = worker_journal_path();
    let worker_json_path = crate::worker::config::worker_config_path();
    let owner_token_path = crate::control::auth::owner_token_path();

    let inputs = ThinWorkerInputs {
        mode,
        worker_status: worker_status.as_ref(),
        control_url: effective_url.as_deref(),
        cli_commit: env!("WH_COMMIT"),
        worker_plist: signals.worker_plist,
        hub_plist: signals.hub_plist,
        state_dir: &state_dir,
        journal_path: &journal_path,
        worker_json_path: &worker_json_path,
        owner_token_env: env_owner_token_set(),
        owner_token_path: &owner_token_path,
        remote_result,
        probe: &probe,
        codex_config_toml: codex_toml.as_deref(),
        caffeinate_exists: Path::new("/usr/bin/caffeinate").exists(),
        keep_awake_env_locked: std::env::var_os(crate::power::ENV).is_some(),
        mac_app_path: app_path.as_deref(),
        mac_app_hub_address: hub_addr.as_deref(),
        install: detect_install_kind(),
        check_shell_completion: true,
    };
    evaluate_thin_worker(r, &inputs);
}

fn evaluate_thin_worker(r: &mut Report, inp: &ThinWorkerInputs<'_>) {
    r.section("Thin worker");
    match inp.control_url {
        Some(url) => r.ok("role", &format!("thin worker ({}) → {url}", crate::service::WORKER_LABEL)),
        None => r.ok("role", &format!("thin worker ({})", crate::service::WORKER_LABEL)),
    }

    let ws = inp.worker_status;
    let commit = ws.and_then(|v| v["commit"].as_str()).or_else(|| inp.mode.and_then(|v| v["commit"].as_str())).unwrap_or("unknown");
    let pid = ws.and_then(|v| v["pid"].as_u64()).or_else(|| inp.mode.and_then(|v| v["pid"].as_u64()));
    let uptime_secs = ws.and_then(|v| v["uptime_secs"].as_u64()).or_else(|| inp.mode.and_then(|v| v["uptime_secs"].as_u64())).unwrap_or(0);
    let short_id = ws.and_then(|v| v["worker"].as_str()).or_else(|| inp.mode.and_then(|v| v["worker"].as_str())).map(|s| &s[..s.len().min(8)]);
    let pid_text = pid.map(|p| format!("pid {p}")).unwrap_or_else(|| "pid ?".into());
    let id_prefix = short_id.map(|id| format!("{id}: ")).unwrap_or_default();
    r.ok("worker", &format!("{id_prefix}running for {}m ({pid_text}), built from {commit}", uptime_secs / 60));

    if commit != inp.cli_commit && commit != "unknown" && inp.cli_commit != "unknown" {
        r.warn("version", &format!("the worker daemon runs {commit}, but this wh is {}", inp.cli_commit), worker_restart_fix(inp.install));
    }

    check_worker_plists(r, inp.worker_plist, inp.hub_plist);
    check_state_dir_perms(r, inp.state_dir);

    if let Some(j) = ws.and_then(|v| v.get("journal")).filter(|j| j.is_object()) {
        let jpath = j["path"].as_str().unwrap_or("");
        let shown = crate::paths::tilde(jpath);
        let bytes = j["bytes"].as_u64().unwrap_or(0);
        if j["ok"] == true {
            r.ok("journal", &format!("{shown} ({})", fmt_bytes(bytes)));
        } else {
            let fault = j["fault"].as_str().unwrap_or("unreadable");
            r.bad("journal", &format!("{shown} error: {fault}"), "wh worker status; wh logs --worker says more");
        }
    } else {
        check_journal_file_readonly(r, inp.journal_path);
    }

    // Check owner.token permissions if present (0600); don't warn on absence unless Studio returns 401/403.
    check_owner_token_at(r, inp.owner_token_env, inp.owner_token_path, false);

    // Control plane links & remote reachability.
    r.section("Control plane");
    if let Some(ws) = ws {
        check_worker_links_and_rotation(r, ws);
    }
    let effective_local_commit = if commit != "unknown" { commit } else { inp.cli_commit };
    apply_remote_control(r, inp.control_url, effective_local_commit, true, inp.install, &inp.remote_result);

    // Local Rex & Agents.
    r.section("Agents");
    if let Some(ws) = ws {
        check_worker_rex(r, ws);
    } else {
        check_rex_installed(r, false);
    }
    check_harnesses_with(r, inp.probe, inp.codex_config_toml);

    // Worker-local config & checkouts.
    r.section("Config & checkouts");
    let local_parsed = check_worker_json_file(r, inp.worker_json_path);
    let report_from_status: Option<WorkerConfigReport> = ws.and_then(|v| v.get("config_report")).and_then(|c| serde_json::from_value(c.clone()).ok());
    let (checkouts, allowed_folders, path_dirs, locked_keys, slots_ceiling) = if let Some(rep) = report_from_status {
        (
            rep.effective.checkouts.unwrap_or_default(),
            rep.effective.allowed_folders.unwrap_or_default(),
            rep.effective.path_dirs.unwrap_or_default(),
            rep.locked_keys,
            rep.slots_ceiling,
        )
    } else if let Some(local) = local_parsed {
        (
            local.config.checkouts.unwrap_or_default(),
            local.config.allowed_folders.unwrap_or_default(),
            local.config.path_dirs.unwrap_or_default(),
            local.locked_keys,
            local.slots_ceiling,
        )
    } else {
        (BTreeMap::new(), Vec::new(), Vec::new(), BTreeSet::new(), None)
    };
    check_worker_config_paths(r, &checkouts, &allowed_folders, &path_dirs, &locked_keys, slots_ceiling);

    // Power (skip gh, luajit, tailnet publish completely!).
    r.section("Power");
    let live_runs = ws.and_then(|v| v["live"].as_u64()).unwrap_or(0);
    let power: WorkerPowerStatus = ws.and_then(|v| v.get("power")).and_then(|p| serde_json::from_value(p.clone()).ok()).unwrap_or_default();
    check_worker_power(r, &power, live_runs, inp.caffeinate_exists, inp.keep_awake_env_locked, &locked_keys);

    // Apps & Shell.
    r.section("Apps");
    check_mac_app_remote(r, inp.mac_app_path, inp.mac_app_hub_address, inp.control_url, inp.install);
    if inp.check_shell_completion {
        completion(r);
    }
}

// ---- Client-only Mac --------------------------------------------------------------------

struct ClientOnlyInputs<'a> {
    control_url: Option<&'a str>,
    cli_commit: &'a str,
    owner_token_env: bool,
    owner_token_path: &'a Path,
    remote_result: RemoteStatusResult,
    rex_installed: bool,
    probe: &'a ProbeResult,
    codex_config_toml: Option<&'a str>,
    mac_app_path: Option<&'a Path>,
    mac_app_hub_address: Option<&'a str>,
    install: InstallKind,
    check_shell_completion: bool,
}

fn run_client_only(r: &mut Report, control_url: Option<&str>) {
    let remote_result = if crate::client::is_forced_local() {
        RemoteStatusResult::SkippedLocal
    } else if let Some(url) = control_url {
        probe_remote_control(url, false)
    } else {
        RemoteStatusResult::NoUrl
    };
    let probe = crate::worker::probe::probe_now(&local_probe_path(&[]));
    let codex_toml = std::fs::read_to_string(codex_config_path()).ok();
    let app_path = crate::app::installed();
    let hub_addr = app_path.as_ref().and_then(|_| read_mac_app_hub_address());
    let owner_token_path = crate::control::auth::owner_token_path();

    let inputs = ClientOnlyInputs {
        control_url,
        cli_commit: env!("WH_COMMIT"),
        owner_token_env: env_owner_token_set(),
        owner_token_path: &owner_token_path,
        remote_result,
        rex_installed: crate::runtime::rex::installed(),
        probe: &probe,
        codex_config_toml: codex_toml.as_deref(),
        mac_app_path: app_path.as_deref(),
        mac_app_hub_address: hub_addr.as_deref(),
        install: detect_install_kind(),
        check_shell_completion: true,
    };
    evaluate_client_only(r, &inputs);
}

fn evaluate_client_only(r: &mut Report, inp: &ClientOnlyInputs<'_>) {
    r.section("Client");
    match inp.control_url {
        Some(url) => r.ok("role", &format!("client-only Mac (no local daemon) → {url}")),
        None => r.ok("role", "client-only Mac (no local daemon)"),
    }
    check_owner_token_at(r, inp.owner_token_env, inp.owner_token_path, true);

    r.section("Control plane");
    apply_remote_control(r, inp.control_url, inp.cli_commit, false, inp.install, &inp.remote_result);

    if inp.rex_installed || !inp.probe.agents.is_empty() {
        r.section("Agents");
        if inp.rex_installed {
            r.ok("rex", "Rex CLI is installed locally");
        }
        if !inp.probe.agents.is_empty() {
            check_harnesses_with(r, inp.probe, inp.codex_config_toml);
        }
    }

    r.section("Apps");
    check_mac_app_remote(r, inp.mac_app_path, inp.mac_app_hub_address, inp.control_url, inp.install);
    if inp.check_shell_completion {
        completion(r);
    }
}

// ---- Role-aware offline flows -----------------------------------------------------------

struct OfflineThinWorkerInputs<'a> {
    control_url: Option<&'a str>,
    cli_commit: &'a str,
    worker_plist: bool,
    hub_plist: bool,
    state_dir: &'a Path,
    journal_path: &'a Path,
    worker_json_path: &'a Path,
    owner_token_env: bool,
    owner_token_path: &'a Path,
    remote_result: RemoteStatusResult,
    rex_installed: bool,
    probe: &'a ProbeResult,
    codex_config_toml: Option<&'a str>,
    caffeinate_exists: bool,
    mac_app_path: Option<&'a Path>,
    mac_app_hub_address: Option<&'a str>,
    install: InstallKind,
    check_shell_completion: bool,
}

fn offline_thin_worker(r: &mut Report, signals: &HostSignals, control_url: Option<&str>) {
    let worker_json_path = crate::worker::config::worker_config_path();
    let local_extra_dirs: Vec<String> = crate::worker::config::validate_local_file(&worker_json_path).ok().flatten().and_then(|f| f.config.path_dirs).unwrap_or_default();
    let probe = crate::worker::probe::probe_now(&local_probe_path(&local_extra_dirs));
    let codex_toml = std::fs::read_to_string(codex_config_path()).ok();
    let remote_result = if crate::client::is_forced_local() {
        RemoteStatusResult::SkippedLocal
    } else if let Some(url) = control_url {
        probe_remote_control(url, false)
    } else {
        RemoteStatusResult::NoUrl
    };
    let app_path = crate::app::installed();
    let hub_addr = app_path.as_ref().and_then(|_| read_mac_app_hub_address());
    let state_dir = crate::paths::state_dir();
    let journal_path = worker_journal_path();
    let owner_token_path = crate::control::auth::owner_token_path();

    let inputs = OfflineThinWorkerInputs {
        control_url,
        cli_commit: env!("WH_COMMIT"),
        worker_plist: signals.worker_plist,
        hub_plist: signals.hub_plist,
        state_dir: &state_dir,
        journal_path: &journal_path,
        worker_json_path: &worker_json_path,
        owner_token_env: env_owner_token_set(),
        owner_token_path: &owner_token_path,
        remote_result,
        rex_installed: crate::runtime::rex::installed(),
        probe: &probe,
        codex_config_toml: codex_toml.as_deref(),
        caffeinate_exists: Path::new("/usr/bin/caffeinate").exists(),
        mac_app_path: app_path.as_deref(),
        mac_app_hub_address: hub_addr.as_deref(),
        install: detect_install_kind(),
        check_shell_completion: true,
    };
    evaluate_offline_thin_worker(r, &inputs);
}

fn evaluate_offline_thin_worker(r: &mut Report, inp: &OfflineThinWorkerInputs<'_>) {
    r.section("Thin worker");
    r.ok("role", &format!("thin worker ({}, stopped)", crate::service::WORKER_LABEL));
    r.bad("worker", "not running, or not answering on its socket", "wh up --worker (starts at login), or wh worker serve in a terminal");
    check_worker_plists(r, inp.worker_plist, inp.hub_plist);
    check_state_dir_perms(r, inp.state_dir);
    check_journal_file_readonly(r, inp.journal_path);
    check_owner_token_at(r, inp.owner_token_env, inp.owner_token_path, false);

    if inp.control_url.is_some() || matches!(inp.remote_result, RemoteStatusResult::SkippedLocal) {
        r.section("Control plane");
        apply_remote_control(r, inp.control_url, inp.cli_commit, false, inp.install, &inp.remote_result);
    }

    r.section("Agents");
    check_rex_installed(r, inp.rex_installed);
    check_harnesses_with(r, inp.probe, inp.codex_config_toml);

    r.section("Config & checkouts");
    if let Some(local) = check_worker_json_file(r, inp.worker_json_path) {
        let checkouts = local.config.checkouts.unwrap_or_default();
        let allowed = local.config.allowed_folders.unwrap_or_default();
        let path_dirs = local.config.path_dirs.unwrap_or_default();
        check_worker_config_paths(r, &checkouts, &allowed, &path_dirs, &local.locked_keys, local.slots_ceiling);
    }

    r.section("Power");
    if cfg!(target_os = "macos") {
        if inp.caffeinate_exists {
            r.ok("caffeinate", "/usr/bin/caffeinate present (start thin worker to inspect live keep-awake)");
        } else {
            r.warn("caffeinate", "/usr/bin/caffeinate not found: thin worker can't prevent idle sleep", "check macOS system binaries");
        }
    }

    r.section("Apps");
    check_mac_app_remote(r, inp.mac_app_path, inp.mac_app_hub_address, inp.control_url, inp.install);
    if inp.check_shell_completion {
        completion(r);
    }
}

fn offline_control_plane(r: &mut Report, signals: &HostSignals) {
    r.section("The hub");
    r.ok("role", "control plane (stopped)");
    r.bad("hub", "not running, or not answering on its socket", "wh up (it starts at login after that), or wh serve in a terminal");
    offline_control_plane_checks(r, signals);
}

fn offline_control_plane_checks(r: &mut Report, signals: &HostSignals) {
    check_hub_plists(r, signals.hub_plist, signals.worker_plist);
    check_state_dir_perms(r, &crate::paths::state_dir());
    store_files(r);
    waiting_entries(r);
    crypto_status(r, None);

    r.section("Agents");
    check_local_harnesses(r, &[]);

    r.section("Tools");
    if tool("luajit").is_none() && std::env::var_os("WH_LUAJIT").is_none() && !Path::new("/opt/homebrew/bin/luajit").exists() {
        r.warn("luajit", "not found, so review.lua and build.lua can't be read", "brew install luajit");
    }
    if tool("gh").is_none() {
        r.warn("gh", "not found", "brew install gh, then gh auth login");
    }

    r.section("Apps");
    check_mac_app_local(r, crate::app::installed().as_deref(), detect_install_kind());
    completion(r);
}

fn offline_unconfigured(r: &mut Report) {
    r.section("Wheelhouse");
    r.note(
        "role",
        "this Mac isn't configured as a control plane, thin worker, or remote client yet",
        "run `wh up` for a local hub, `wh up --worker` then `wh worker enroll` for a thin worker, or set WH_CONTROL for a client-only Mac",
    );
    let rex_ok = crate::runtime::rex::installed();
    let probe = crate::worker::probe::probe_now(&local_probe_path(&[]));
    if rex_ok || !probe.agents.is_empty() {
        r.section("Agents");
        if rex_ok {
            r.ok("rex", "Rex CLI is installed locally");
        }
        if !probe.agents.is_empty() {
            let codex_toml = std::fs::read_to_string(codex_config_path()).ok();
            check_harnesses_with(r, &probe, codex_toml.as_deref());
        }
    }
    r.section("Apps");
    check_mac_app_local(r, crate::app::installed().as_deref(), detect_install_kind());
    completion(r);
}

// ---- Shared check helpers ---------------------------------------------------------------

fn check_hub_plists(r: &mut Report, hub_plist: bool, worker_plist: bool) {
    match (hub_plist, worker_plist) {
        (true, false) => r.ok("login", "starts at login (a LaunchAgent)"),
        (true, true) => {
            r.warn(
                "login",
                "competing thin worker LaunchAgent (dev.wheelhouse.worker.plist) also exists",
                "run `wh up` to retire the worker plist, or `wh up --worker` if this Mac should be a thin worker",
            );
        }
        (false, true) => {
            r.warn("login", "only dev.wheelhouse.worker.plist is installed (not the hub LaunchAgent)", "run `wh up` to install the hub LaunchAgent and retire the worker plist");
        }
        (false, false) => r.note("login", "runs only while its terminal does", "wh up keeps it running at login"),
    }
}

fn check_worker_plists(r: &mut Report, worker_plist: bool, hub_plist: bool) {
    match (worker_plist, hub_plist) {
        (true, false) => r.ok("login", "thin worker starts at login (dev.wheelhouse.worker)"),
        (true, true) => {
            r.warn("login", "competing hub LaunchAgent exists beside dev.wheelhouse.worker.plist", "run `wh up --worker` to remove the competing hub plist");
        }
        (false, true) => {
            r.warn("login", "hub LaunchAgent is installed instead of dev.wheelhouse.worker.plist", "run `wh up --worker` to switch login startup to the thin worker");
        }
        (false, false) => r.note("login", "runs only while its terminal does", "wh up --worker keeps the thin worker running at login"),
    }
}

fn check_state_dir_perms(r: &mut Report, state_dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let shown = crate::paths::tilde(&state_dir.display().to_string());
    match std::fs::metadata(state_dir).map(|m| m.permissions().mode() & 0o077) {
        Ok(0) => r.ok("state", &format!("{shown} is yours alone")),
        Ok(_) => r.bad("state", &format!("{shown} can be read by others"), "chmod 700 it: it holds your keys and the record"),
        Err(_) => r.warn("state", "can't read the state folder's permissions", "check WH_STATE"),
    }
}

fn check_owner_token_at(r: &mut Report, env_set: bool, path: &Path, note_if_missing: bool) {
    if env_set {
        r.ok("token", "owner token provided via WH_OWNER_TOKEN");
    }
    let shown = crate::paths::tilde(&path.display().to_string());
    if path.exists() {
        use std::os::unix::fs::PermissionsExt;
        match std::fs::metadata(path).map(|m| m.permissions().mode() & 0o077) {
            Ok(0) => r.ok("token", &format!("{shown} is 0600 (yours alone)")),
            Ok(_) => r.bad("token", &format!("{shown} can be read by others"), &format!("chmod 600 {shown}")),
            Err(_) => r.warn("token", &format!("can't read permissions on {shown}"), "check owner.token permissions"),
        }
    } else if !env_set && note_if_missing {
        r.note(
            "token",
            &format!("{shown} not found"),
            "if the control plane requires owner tokens, mint one there (`wh auth token create --label laptop --save`) and copy owner.token (0600) here",
        );
    }
}

fn check_journal_file_readonly(r: &mut Report, path: &Path) {
    let shown = crate::paths::tilde(&path.display().to_string());
    if !path.exists() {
        r.note("journal", &format!("{shown} does not exist yet"), "start the thin worker with `wh up --worker`");
        return;
    }
    let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    let wal = PathBuf::from(format!("{}-wal", path.display()));
    let bytes = size(path) + size(&wal);
    let read = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(anyhow::Error::from)
        .and_then(|c| {
            c.busy_timeout(Duration::from_secs(2))?;
            let tables: i64 = c.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'", [], |row| row.get(0))?;
            Ok(tables)
        });
    match read {
        Ok(n) if n > 0 => r.ok("journal", &format!("{shown} ({}, readable)", fmt_bytes(bytes))),
        Ok(_) => r.warn("journal", &format!("{shown} has no worker tables yet"), "start the thin worker with `wh up --worker`"),
        Err(e) => r.bad("journal", &format!("can't read {shown}: {e:#}"), "check permissions or inspect `wh logs --worker`"),
    }
}

fn fmt_bytes(bytes: u64) -> String {
    if bytes >= 1_000_000 {
        format!("{:.1} MB", bytes as f64 / 1_000_000.0)
    } else if bytes >= 1_000 {
        format!("{} KB", bytes / 1_000)
    } else {
        format!("{bytes} B")
    }
}

fn check_worker_links_and_rotation(r: &mut Report, ws: &Value) {
    let links = ws["links"].as_array().cloned().unwrap_or_default();
    if links.is_empty() {
        r.note("link", "not enrolled with a control plane yet", "wh worker enroll --server https://<studio>.<tailnet>.ts.net:7500");
    } else {
        for l in &links {
            let endpoint = l["endpoint"].as_str().unwrap_or("?");
            let label = l["label"].as_str().unwrap_or("?");
            let state = l["state"].as_str().unwrap_or("unknown");
            let why = l["why"].as_str().filter(|s| !s.is_empty());
            let draining = l["draining"] == true;
            let unacked = l["unacked_events"].as_u64().unwrap_or(0);
            let outbox_full = l["outbox_full"] == true;
            let why_suffix = why.map(|w| format!(" ({w})")).unwrap_or_default();
            match state {
                "linked" if draining => r.note(
                    "link",
                    &format!("{endpoint} as {label} · linked (draining: takes no new runs)"),
                    &format!("wh workers undrain {label} on the control plane to accept new runs"),
                ),
                "linked" => r.ok("link", &format!("{endpoint} as {label} · linked")),
                "registering" => r.note("link", &format!("{endpoint} as {label} · registering"), "wait a moment, or inspect `wh logs --worker`"),
                "backing_off" => r.warn("link", &format!("{endpoint} as {label} · backing off{why_suffix}"), "check network/Tailscale and `wh logs --worker`"),
                "stopped" => {
                    r.bad("link", &format!("{endpoint} as {label} · stopped{why_suffix}"), "check `wh worker status`; if revoked, run `wh worker leave --new-key` and enroll again")
                }
                other => r.warn("link", &format!("{endpoint} as {label} · {other}{why_suffix}"), "check `wh worker status` and `wh logs --worker`"),
            }
            if outbox_full {
                r.bad("outbox", &format!("{label} event outbox is full ({unacked} unacked events)"), "restore the link to the control plane so spooled events can flush");
            } else if unacked > 0 && state != "linked" {
                r.note("outbox", &format!("{label} has {unacked} unacked event(s) spooled locally"), "they flush automatically when the link reconnects");
            }
        }
    }
    if let Some(stopped) = ws["rotation"]["stopped"].as_str().filter(|s| !s.is_empty()) {
        r.bad("key", &format!("key rotation stuck: {stopped}"), "ask the control plane for a new rotation code (`wh workers invite NAME --rotate`) and run `wh worker rotate`");
    } else if !ws["rotation"]["pending"].is_null() {
        r.note("key", "key rotation pending control-plane confirmation", "waits automatically; `wh worker status` shows progress");
    }
}

fn check_worker_rex(r: &mut Report, ws: &Value) {
    let rex = &ws["rex"];
    let backend = rex["backend"].as_str().unwrap_or("?");
    let why = rex["why"].as_str().or_else(|| ws["backend"].as_str()).unwrap_or("unknown");
    let setting = rex["setting"].as_str().unwrap_or("auto");
    let instance = rex["instance"].as_str().unwrap_or("");
    let short_inst = &instance[..instance.len().min(12)];
    let host_suffix = if short_inst.is_empty() { String::new() } else { format!(" · host {short_inst}") };
    let cov = ws["coverage"]["coverage"].as_str().unwrap_or("unknown");

    if setting == "api" && why.starts_with("api: not connected") {
        r.bad("rex", why, "is Rex running? `wh worker status` says why; execution.rex is api");
    } else if cov == "failed" {
        let cov_why = ws["coverage"]["why"].as_str().unwrap_or("Rex isn't read now");
        r.bad("rex", &format!("{why}: {cov_why}"), "is Rex running? `rex whoami` says which server it's on");
    } else if cov == "partial" {
        r.warn("rex", &format!("{why}{host_suffix} (partial coverage)"), "check Rex connection; `wh worker status` shows details");
    } else if setting == "auto" && backend == "cli" && std::env::var_os("WH_REX").is_none() {
        r.note("rex", &format!("{why}{host_suffix} (execution.rex is auto)"), "`wh worker status` says why Rex API wasn't used");
    } else {
        r.ok("rex", &format!("{why}{host_suffix} (coverage: {cov})"));
    }
}

fn check_rex_installed(r: &mut Report, installed: bool) {
    if installed {
        r.ok("rex", "Rex CLI is installed");
    } else {
        r.bad("rex", "Rex isn't installed", "install Rex");
    }
}

fn check_worker_json_file(r: &mut Report, path: &Path) -> Option<crate::worker::config::LocalWorkerFile> {
    let shown = crate::paths::tilde(&path.display().to_string());
    match crate::worker::config::validate_local_file(path) {
        Ok(None) => {
            r.note("worker.json", &format!("{shown} not present (using defaults & control-plane config)"), "create it to pin local checkouts, locked_keys, or slots_ceiling");
            None
        }
        Ok(Some(parsed)) => {
            r.ok("worker.json", &format!("{shown} is valid"));
            Some(parsed)
        }
        Err(err) => {
            r.bad("worker.json", &format!("{shown} is invalid: {err}"), &format!("fix {shown} (invalid worker.json is ignored by the worker)"));
            None
        }
    }
}

fn check_worker_config_paths(
    r: &mut Report,
    checkouts: &BTreeMap<String, String>,
    allowed_folders: &[String],
    path_dirs: &[String],
    locked_keys: &BTreeSet<String>,
    slots_ceiling: Option<u32>,
) {
    if checkouts.is_empty() {
        r.note(
            "checkouts",
            "no local repo checkouts configured on this worker",
            "add checkouts in ~/.config/wheelhouse/worker.json or `wh workers config` (otherwise Git runs use bundles)",
        );
    } else {
        for (slug, path) in checkouts {
            let expanded = crate::worker::config::expand_tilde(path);
            let shown = crate::paths::tilde(&expanded.display().to_string());
            if expanded.join(".git").exists() {
                r.ok(slug, &format!("git checkout at {shown}"));
            } else {
                r.warn(
                    slug,
                    &format!("{shown} isn't a git checkout on this Mac"),
                    "clone it there, or update checkouts in ~/.config/wheelhouse/worker.json or `wh workers config`",
                );
            }
        }
    }

    if !allowed_folders.is_empty() {
        let mut missing = Vec::new();
        for f in allowed_folders {
            let expanded = crate::worker::config::expand_tilde(f);
            if !expanded.is_dir() {
                missing.push(crate::paths::tilde(&expanded.display().to_string()));
            }
        }
        if missing.is_empty() {
            r.ok("folders", &format!("{} allowed_folders root{} exist", allowed_folders.len(), if allowed_folders.len() == 1 { "" } else { "s" }));
        } else {
            for m in missing {
                r.warn(
                    "folders",
                    &format!("allowed_folders entry {m} does not exist"),
                    "create it or update allowed_folders in ~/.config/wheelhouse/worker.json or `wh workers config`",
                );
            }
        }
    }

    if !path_dirs.is_empty() {
        let mut missing = Vec::new();
        for d in path_dirs {
            let expanded = crate::worker::config::expand_tilde(d);
            if !expanded.is_dir() {
                missing.push(crate::paths::tilde(&expanded.display().to_string()));
            }
        }
        if missing.is_empty() {
            r.ok("path_dirs", &format!("{} extra PATH dir{} exist", path_dirs.len(), if path_dirs.len() == 1 { "" } else { "s" }));
        } else {
            for m in missing {
                r.warn("path_dirs", &format!("path_dirs entry {m} does not exist"), "create it or update path_dirs in ~/.config/wheelhouse/worker.json or `wh workers config`");
            }
        }
    }

    if !locked_keys.is_empty() {
        let keys: Vec<&str> = locked_keys.iter().map(String::as_str).collect();
        r.note("guardrails", &format!("locally locked keys: {}", keys.join(", ")), "edit ~/.config/wheelhouse/worker.json to change local locks");
    }
    if let Some(cap) = slots_ceiling.filter(|&c| c > 0) {
        r.note("guardrails", &format!("local slots_ceiling = {cap}"), "caps effective concurrency even if the control plane sets more");
    }
}

fn check_worker_power(r: &mut Report, power: &WorkerPowerStatus, live_runs: u64, caffeinate_exists: bool, locked_by_env: bool, locked_keys: &BTreeSet<String>) {
    if cfg!(target_os = "macos") && !caffeinate_exists {
        r.warn("caffeinate", "/usr/bin/caffeinate not found: thin worker can't prevent idle sleep", "check macOS system binaries");
    }
    let src = match power.ac_power {
        Some(true) => "AC power",
        Some(false) => "battery",
        None => "power source unknown",
    };
    if let Some(err) = &power.last_error {
        r.warn("awake", &format!("keep-awake error: {err}"), "check /usr/bin/caffeinate and `wh logs --worker`");
    } else if !power.enabled {
        let fix = if locked_by_env {
            format!("{}=on where the worker starts (overrides worker config), then `wh up --worker`", crate::power::ENV)
        } else if locked_keys.contains("power_keep_awake") {
            "unlock or set power_keep_awake: true in ~/.config/wheelhouse/worker.json".into()
        } else {
            "set power_keep_awake: true in ~/.config/wheelhouse/worker.json or `wh workers config NAME --keep-awake true`".into()
        };
        r.note("awake", &format!("keep-awake is off ({src}): this Mac sleeps when idle"), &fix);
    } else if power.holding_caffeinate {
        r.ok("awake", &format!("holding /usr/bin/caffeinate ({src}); Mac stays awake during active runs"));
    } else if power.ac_power == Some(false) && !power.on_battery {
        r.note(
            "awake",
            "keep-awake is on, currently on battery (lets Mac sleep on battery)",
            "plug in power, or set power_on_battery: true in ~/.config/wheelhouse/worker.json or `wh workers config NAME --on-battery true`",
        );
    } else if live_runs > 0 {
        r.warn(
            "awake",
            &format!("keep-awake is on with {live_runs} active run(s), but /usr/bin/caffeinate is not held ({src})"),
            "check `wh logs --worker` and `pmset -g assertions`",
        );
    } else {
        r.ok("awake", &format!("keep-awake ready ({src}; holds /usr/bin/caffeinate while runs are active)"));
    }
}

// ---- Remote control plane probe ---------------------------------------------------------

#[derive(Clone, Debug)]
enum RemoteStatusResult {
    SkippedLocal,
    NoUrl,
    Ok { status: Value, doctor: Option<Value> },
    Unauthorized(u16),
    HttpError(u16),
    Unreachable(String),
}

fn probe_remote_control(url: &str, fetch_doctor: bool) -> RemoteStatusResult {
    let timeout = Duration::from_secs(5);
    match crate::client::call_http(url, "GET", "/api/status", &[], None, timeout) {
        Ok((200, bytes)) => {
            let status: Value = serde_json::from_slice(&bytes).unwrap_or_default();
            let doctor = if fetch_doctor {
                crate::client::call_http(url, "GET", "/api/v1/doctor", &[], None, timeout).ok().filter(|(st, _)| *st == 200).and_then(|(_, b)| serde_json::from_slice(&b).ok())
            } else {
                None
            };
            RemoteStatusResult::Ok { status, doctor }
        }
        Ok((st @ (401 | 403), _)) => RemoteStatusResult::Unauthorized(st),
        Ok((st, _)) => RemoteStatusResult::HttpError(st),
        Err(e) => RemoteStatusResult::Unreachable(format!("{e:#}")),
    }
}

fn apply_remote_control(r: &mut Report, url: Option<&str>, local_commit: &str, is_thin_worker: bool, install: InstallKind, res: &RemoteStatusResult) {
    let target = url.unwrap_or("control plane");
    match res {
        RemoteStatusResult::SkippedLocal => {
            r.note("remote", "skipped remote control-plane checks (--local)", "run `wh doctor` without --local to verify control plane reachability and auth");
        }
        RemoteStatusResult::NoUrl => {
            if !is_thin_worker {
                r.warn("remote", "no control plane URL configured", "set WH_CONTROL or execution.control in ~/.config/wheelhouse/settings.json");
            }
        }
        RemoteStatusResult::Ok { status, doctor } => {
            let remote_commit = status["commit"].as_str().unwrap_or("unknown");
            r.ok("remote", &format!("{target} reachable (built from {remote_commit})"));
            if local_commit != "unknown" && remote_commit != "unknown" && local_commit != remote_commit {
                let fix = remote_upgrade_fix(install, is_thin_worker);
                if is_thin_worker {
                    r.warn("skew", &format!("this worker runs {local_commit}, while control plane {target} runs {remote_commit}"), fix);
                } else {
                    r.note("version", &format!("this wh is {local_commit}, while control plane {target} runs {remote_commit}"), fix);
                }
            }
            if is_thin_worker && let Some(doc) = doctor.as_ref().filter(|v| v["checks"].is_array()) {
                let non_ok: Vec<_> = fleet_lines(doc).into_iter().filter(|(lvl, _, _, _)| *lvl != "ok").collect();
                if non_ok.is_empty() {
                    r.ok("studio", "control plane fleet health: all checks ok");
                } else {
                    for (lvl, what, text, fix) in non_ok {
                        let hint = match fix.as_deref() {
                            Some(f) if !f.contains("wh up") => format!("on the control plane: {f}"),
                            _ => "run `wh doctor` on the control plane for details".into(),
                        };
                        r.note("studio", &format!("[{lvl}] {what}: {text}"), &hint);
                    }
                }
            }
        }
        RemoteStatusResult::Unauthorized(401) => {
            r.bad(
                "auth",
                &format!("{target} refused CLI auth (HTTP 401): owner token missing or invalid"),
                "mint a whown1_ token on the control plane (`wh auth token create --label laptop --save`) and copy ~/.config/wheelhouse/owner.token (0600) here, or set WH_OWNER_TOKEN",
            );
        }
        RemoteStatusResult::Unauthorized(code) => {
            r.bad("auth", &format!("{target} refused CLI access (HTTP {code})"), "check Tailscale login and ~/.config/wheelhouse/owner.token (whown1_)");
        }
        RemoteStatusResult::HttpError(code) => {
            r.warn("remote", &format!("{target} answered HTTP {code}"), "check the control plane hub (`wh logs` on the control plane)");
        }
        RemoteStatusResult::Unreachable(err) => {
            r.warn("remote", &format!("couldn't reach {target}: {err}"), "check Tailscale and verify the control plane hub is running");
        }
    }
}

// ---- Per-harness local probing + Codex /hooks check -------------------------------------

fn local_probe_path(extra_dirs: &[String]) -> String {
    let mut dirs: Vec<String> = Vec::new();
    for d in extra_dirs {
        let expanded = crate::worker::config::expand_tilde(d).to_string_lossy().into_owned();
        if !expanded.is_empty() && !dirs.contains(&expanded) {
            dirs.push(expanded);
        }
    }
    if let Ok(path) = std::env::var("PATH") {
        for part in path.split(':').filter(|s| !s.is_empty()) {
            if !dirs.iter().any(|d| d == part) {
                dirs.push(part.to_string());
            }
        }
    }
    let home = crate::paths::home();
    for fallback in [
        "/opt/homebrew/bin".to_string(),
        "/usr/local/bin".to_string(),
        home.join(".local/bin").to_string_lossy().into_owned(),
        home.join(".cargo/bin").to_string_lossy().into_owned(),
    ] {
        if !dirs.contains(&fallback) {
            dirs.push(fallback);
        }
    }
    dirs.join(":")
}

fn codex_config_path() -> PathBuf {
    std::env::var_os("CODEX_HOME").filter(|d| !d.is_empty()).map(PathBuf::from).unwrap_or_else(|| crate::paths::home().join(".codex")).join("config.toml")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CodexHooksConfig {
    Disabled,
    Enabled,
    Unspecified,
}

fn codex_hooks_config_state(toml_text: &str) -> CodexHooksConfig {
    let mut in_features = false;
    let mut state = CodexHooksConfig::Unspecified;
    for raw in toml_text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let header = line.trim_start_matches('[').trim_end_matches(']').trim();
            in_features = header == "features";
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim();
            let val = v.trim();
            if (in_features && key == "codex_hooks") || key == "features.codex_hooks" {
                match val {
                    "true" => state = CodexHooksConfig::Enabled,
                    "false" => state = CodexHooksConfig::Disabled,
                    _ => {}
                }
            }
        }
    }
    state
}

fn check_local_harnesses(r: &mut Report, extra_path_dirs: &[String]) {
    let probe = crate::worker::probe::probe_now(&local_probe_path(extra_path_dirs));
    let codex_toml = std::fs::read_to_string(codex_config_path()).ok();
    check_harnesses_with(r, &probe, codex_toml.as_deref());
}

fn check_harnesses_with(r: &mut Report, probe: &ProbeResult, codex_config_toml: Option<&str>) {
    if probe.agents.is_empty() {
        r.note("agents", "no supported agent CLIs found on PATH (claude, codex, agy, pi)", "install an agent CLI, or add its directory to PATH");
        return;
    }
    for cap in &probe.agents {
        let (what, title, file, fix) = match cap.app {
            AgentApp::ClaudeCode => ("claude", "Claude Code", "~/.claude/settings.json", "wh hooks install"),
            AgentApp::Codex => ("codex", "Codex", "~/.codex/hooks.json", "wh hooks install (then trust hooks once via /hooks in codex)"),
            AgentApp::Agy => ("agy", "Antigravity", "~/.gemini/config/hooks.json", "wh hooks install"),
            AgentApp::Pi => ("pi", "Pi", "~/.pi/agent/extensions/wheelhouse.ts", "wh hooks install"),
        };
        if cap.hooks {
            r.ok(what, &format!("{title} hooks installed ({file})"));
            if cap.app == AgentApp::Codex {
                match codex_config_toml.map(codex_hooks_config_state).unwrap_or(CodexHooksConfig::Unspecified) {
                    CodexHooksConfig::Disabled => r.warn(
                        "codex",
                        "Codex hooks are disabled in ~/.codex/config.toml (codex_hooks = false)",
                        "set codex_hooks = true under [features] in ~/.codex/config.toml, then open /hooks in codex to trust them",
                    ),
                    CodexHooksConfig::Enabled => r.note(
                        "codex",
                        "Codex hooks enabled in config.toml; verify trust via /hooks in codex",
                        "run `codex` and open /hooks if a run stalls on 'Hooks need review'",
                    ),
                    CodexHooksConfig::Unspecified => r.note(
                        "codex",
                        "Codex requires hooks to be trusted once interactively",
                        "run `codex` and open /hooks to confirm Wheelhouse's hooks are trusted (if a run stalls on 'Hooks need review')",
                    ),
                }
            }
        } else {
            r.warn(what, &format!("{title} is installed, but Wheelhouse hooks are missing ({file})"), fix);
        }
    }
}

// ---- Wheelhouse.app & hubAddress check --------------------------------------------------

fn read_mac_app_hub_address() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("defaults").args(["read", "dev.wheelhouse.app", "hubAddress"]).stderr(std::process::Stdio::null()).output().ok()?;
        if !out.status.success() {
            return None;
        }
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!s.is_empty()).then_some(s)
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

fn is_loopback_url(raw: &str) -> bool {
    let s = raw.trim();
    let rest = s.strip_prefix("https://").or_else(|| s.strip_prefix("http://")).unwrap_or(s);
    let authority = rest.split('/').next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(h) = host_port.strip_prefix('[') { h.split(']').next().unwrap_or("") } else { host_port.split(':').next().unwrap_or("") };
    matches!(host.to_ascii_lowercase().as_str(), "127.0.0.1" | "localhost" | "::1" | "0.0.0.0")
}

fn check_mac_app_version(r: &mut Report, app: Option<&Path>, cli_version: &str, install: InstallKind) -> bool {
    let missing_fix = app_fix(install, false);
    let mismatch_fix = app_fix(install, true);
    match app {
        Some(p) => {
            let shown = crate::paths::tilde(&p.display().to_string());
            match crate::app::info(p).map(|i| i.version) {
                Some(v) if v == cli_version => r.ok("mac app", &format!("{shown} {v}")),
                Some(v) => r.warn("mac app", &format!("{shown} is {v}, but this wh is {cli_version}"), mismatch_fix),
                None => r.warn("mac app", &format!("{shown} has no version it says"), mismatch_fix),
            }
            true
        }
        None => {
            r.note("mac app", "Wheelhouse.app isn't installed", missing_fix);
            false
        }
    }
}

fn check_mac_app_local(r: &mut Report, app: Option<&Path>, install: InstallKind) {
    check_mac_app_version(r, app, env!("CARGO_PKG_VERSION"), install);
}

fn check_mac_app_remote(r: &mut Report, app: Option<&Path>, hub_address: Option<&str>, expected_control: Option<&str>, install: InstallKind) {
    if check_mac_app_version(r, app, env!("CARGO_PKG_VERSION"), install) {
        check_mac_app_hub_address(r, hub_address, expected_control);
    }
}

fn check_mac_app_hub_address(r: &mut Report, hub_address: Option<&str>, expected_control: Option<&str>) {
    let target = expected_control.unwrap_or("https://<studio>.<tailnet>.ts.net:7500");
    let fix = format!("defaults write dev.wheelhouse.app hubAddress {target} (or set Hub Address in Wheelhouse.app Settings → Hub)");
    match hub_address.map(str::trim).filter(|s| !s.is_empty()) {
        None => r.warn("hubAddress", "Wheelhouse.app hubAddress is unset (defaults to local 127.0.0.1:7500, which has no hub on this Mac)", &fix),
        Some(addr) if is_loopback_url(addr) => r.warn("hubAddress", &format!("Wheelhouse.app hubAddress points to loopback ({addr}), but this Mac has no local hub"), &fix),
        Some(addr) => {
            if let Some(ctrl) = expected_control
                && addr.trim_end_matches('/') != ctrl.trim_end_matches('/')
            {
                r.note("hubAddress", &format!("Wheelhouse.app points to {addr} (enrolled control plane is {ctrl})"), &fix);
            } else {
                r.ok("hubAddress", &format!("Wheelhouse.app points to {addr}"));
            }
        }
    }
}

// ---- Control-plane-only tool checks -----------------------------------------------------

fn check_gh(r: &mut Report) {
    match tool("gh") {
        Some(gh) => {
            let ok = std::process::Command::new(&gh)
                .args(["auth", "status"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if ok {
                r.ok("gh", "signed in: the hub posts and pushes with it, only what you approve");
            } else {
                r.warn("gh", "not signed in", "gh auth login (Review and Build read and write GitHub with it)");
            }
        }
        None => r.warn("gh", "not found", "brew install gh, then gh auth login"),
    }
}

fn check_luajit(r: &mut Report) {
    if tool("luajit").is_some() || std::env::var_os("WH_LUAJIT").is_some() || Path::new("/opt/homebrew/bin/luajit").exists() {
        r.ok("luajit", "found: it reads review.lua and build.lua");
    } else {
        r.warn("luajit", "not found, so review.lua and build.lua can't be read", "brew install luajit");
    }
}

// ---- Fleet checks (`GET /api/v1/doctor`) ------------------------------------------------

/// Fleet v2's checks, as the hub reads them
/// (`GET /api/v1/doctor`, no hub lock): each line `ok`, `note`, `warn` or
/// `bad`, with its fix. A hub older than M3 has none to give.
fn fleet(r: &mut Report) {
    r.section("Fleet");
    let Some(v) = get_local("/api/v1/doctor").filter(|v| v["checks"].is_array()) else {
        r.note("fleet", "the hub didn't say how its fleet is: it may be older than this wh", "wh up, to run this build's hub");
        return;
    };
    apply_fleet(r, &v);
}

/// Apply fleet checks from `/api/v1/doctor` to `r`: a non-ok check with no
/// fix keeps its level and counts, never falling through to `ok`.
fn apply_fleet(r: &mut Report, v: &Value) {
    for (mark, what, text, fix) in fleet_lines(v) {
        let level = match mark {
            "ok" => Level::Ok,
            "note" => Level::Note,
            "warn" => Level::Warn,
            _ => Level::Bad,
        };
        r.emit(level, &what, &text, fix.as_deref());
    }
}

/// Each check as a doctor line: (level, the name it's shown by, its text,
/// its fix).
fn fleet_lines(v: &Value) -> Vec<(&'static str, String, String, Option<String>)> {
    v["checks"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| {
            let level = match c["level"].as_str() {
                Some("note") => "note",
                Some("warn") => "warn",
                Some("bad") => "bad",
                _ => "ok",
            };
            let what = match c["check"].as_str().unwrap_or("fleet") {
                "control_plane" => "control",
                "fleet_crypto" => "fleet keys",
                "workers_reporting" | "quarantined_worker" | "disk" | "command_backlog" | "worker_config" | "worker_version" => "workers",
                "providers" => "providers",
                "duplicate_rex" | "rex_backend" => "rex",
                "rotation" => "key",
                "clock_skew" => "clocks",
                "stalled_attempts" | "queued_nowhere" => "runs",
                "accounts" => "accounts",
                "stopped_streams" | "event_store" | "below_floor" => "events",
                "change_feed" | "unreadable_subjects" => "feed",
                "auth" => "auth",
                "control_repos" => "repos",
                "invites" => "invites",
                "effects" => "effects",
                "lineages" => "lineages",
                _ => "fleet",
            };
            (level, what.to_string(), c["text"].as_str().unwrap_or_default().to_string(), c["fix"].as_str().map(str::to_string))
        })
        .collect()
}

/// Whether Tab completes `wh` in the shell this runs in (its hook exports
/// a mark), or will in the next one (its startup file has the line).
fn completion(r: &mut Report) {
    if let Ok(shell) = std::env::var(crate::complete::MARK) {
        return r.ok("completion", &format!("Tab completes wh in {shell}"));
    }
    let login = std::env::var("SHELL").unwrap_or_default();
    let home = crate::paths::home();
    let (name, rc) = match login.rsplit('/').next() {
        Some("zsh") => ("zsh", std::env::var_os("ZDOTDIR").map(std::path::PathBuf::from).unwrap_or_else(|| home.clone()).join(".zshrc")),
        Some("bash") => ("bash", home.join(".bashrc")),
        _ => return,
    };
    let shown = crate::paths::tilde(&rc.display().to_string());
    if std::fs::read_to_string(&rc).is_ok_and(|s| s.contains("wh completions")) {
        r.note("completion", &format!("{shown} has it, but this shell started before"), "open a new terminal");
    } else {
        r.note("completion", &format!("Tab doesn't complete wh in this {name}"), &format!("add eval \"$(wh completions {name})\" to {shown}"));
    }
}

/// What's kept beside the store: a strands migration that failed, and the
/// copy from before strands (docs/fleet.md).
fn store_files(r: &mut Report) {
    let db = crate::paths::db();
    if let Ok(why) = std::fs::read_to_string(crate::store::strands_failed_path(&db)) {
        r.bad(
            "store",
            &format!("its strands couldn't be made, and it's as it was: {}", why.trim()),
            "install a build from before strands (it runs on this store), and report this",
        );
    }
    let copy = db.with_extension("db.pre-strands");
    if let Ok(m) = std::fs::metadata(&copy) {
        let days = m.modified().ok().and_then(|t| t.elapsed().ok()).map_or(0, |d| d.as_secs() / 86_400);
        r.note(
            "store",
            &format!("a copy from before strands, {} MB, {days} days old: {}", m.len() / 1_000_000, crate::paths::tilde(&copy.display().to_string())),
            "safe to delete once wh verify passes here: a build from before strands runs on this store as it is",
        );
    }
}

/// Run entries a docket's pen took away
/// wait in `exec_record_outbox` until it's back, and are never dropped.
/// Each docket's are listed, with how many and how long, read straight
/// from the store (read only, as the hub's own readers do), so they show
/// with the hub down too.
fn waiting_entries(r: &mut Report) {
    let db = crate::paths::db();
    if !db.exists() {
        return;
    }
    let read = rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(anyhow::Error::from)
        .and_then(|c| {
            c.busy_timeout(std::time::Duration::from_secs(2))?;
            let has: bool = c.query_row("SELECT COUNT(*) > 0 FROM sqlite_master WHERE name = 'exec_record_outbox'", [], |r| r.get(0))?;
            if has { crate::control::record_outbox::waiting(&c) } else { Ok(Vec::new()) }
        });
    match read {
        Ok(rows) => {
            for (what, text, fix) in waiting_lines(&rows, time::OffsetDateTime::now_utc()) {
                r.note(&what, &text, &fix);
            }
        }
        Err(e) => r.warn("records", &format!("can't read the run entries waiting for a pen: {e:#}"), "wh doctor again; wh logs says more"),
    }
}

/// `wh doctor`'s line for each docket with run entries waiting for its
/// pen: "D-62: 2 run entries wait for its pen, queued …", and their age.
fn waiting_lines(rows: &[(String, i64, String)], now: time::OffsetDateTime) -> Vec<(String, String, String)> {
    rows.iter()
        .map(|(docket, n, at)| {
            let age = crate::time::parse(at).map(|t| (now - t).whole_seconds().max(0)).unwrap_or(0);
            let age = match age {
                s if s < 3600 => format!("{}m", s / 60),
                s if s < 2 * 86_400 => format!("{}h", s / 3600),
                s => format!("{} days", s / 86_400),
            };
            let entries = if *n == 1 { "1 run entry waits".to_string() } else { format!("{n} run entries wait") };
            (
                "records".to_string(),
                format!("{docket}: {entries} for its pen, queued {at}"),
                format!("{age} old: they go on the record when {docket} is writable here again; never dropped"),
            )
        })
        .collect()
}

fn tool(name: &str) -> Option<std::path::PathBuf> {
    if name == "gh"
        && let Some(p) = std::env::var_os("WH_GH")
    {
        return Some(p.into());
    }
    crate::paths::which(name).or_else(|| ["/opt/homebrew/bin", "/usr/local/bin"].iter().map(|d| Path::new(d).join(name)).find(|p| p.exists()))
}

/// Local signing key algorithms (ML-DSA-65 vs legacy Ed25519) and outbound
/// post-quantum hybrid TLS (`X25519MLKEM768`) status.
fn crypto_status(r: &mut Report, status: Option<&Value>) {
    let summary = status.and_then(|s| s.get("crypto")).filter(|c| c.is_object()).cloned().or_else(|| get_local("/api/keys")).unwrap_or_else(offline_crypto_summary);
    for (level, what, text, fix) in crypto_lines(&summary) {
        let lvl = match level {
            "ok" => Level::Ok,
            "note" => Level::Note,
            "warn" => Level::Warn,
            _ => Level::Bad,
        };
        r.emit(lvl, &what, &text, fix.as_deref());
    }
}

fn offline_crypto_summary() -> Value {
    let mut keys = Vec::new();
    let dir = crate::paths::keys();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let path = e.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".seed")) else { continue };
            if let Ok(text) = std::fs::read_to_string(&path)
                && let Ok((alg, _)) = crate::crypto::parse_seed_file(&text)
            {
                keys.push(serde_json::json!({
                    "name": name,
                    "algorithm": alg.as_str(),
                    "legacy": alg.is_legacy(),
                    "rotatable": name != crate::hub::CONTROL_KEY,
                }));
            }
        }
    }
    serde_json::json!({
        "keys": keys,
        "tls": {
            "provider": "aws-lc-rs",
            "pq_active": crate::crypto::pq_tls_active(),
            "kx_groups": crate::crypto::tls_kx_names(),
        }
    })
}

fn crypto_lines(v: &Value) -> Vec<(&'static str, String, String, Option<String>)> {
    let mut out = Vec::new();
    let keys = v["keys"].as_array().cloned().unwrap_or_default();
    let mut pq = 0usize;
    let mut legacy_rotatable: Vec<String> = Vec::new();
    let mut legacy_control = false;
    for k in &keys {
        let name = k["name"].as_str().unwrap_or("?");
        let is_legacy = k["legacy"].as_bool().unwrap_or_else(|| k["algorithm"].as_str() == Some("ed25519"));
        let rotatable = k["rotatable"].as_bool().unwrap_or(name != crate::hub::CONTROL_KEY);
        if is_legacy {
            if rotatable {
                legacy_rotatable.push(name.to_string());
            } else {
                legacy_control = true;
            }
        } else {
            pq += 1;
        }
    }
    if !legacy_rotatable.is_empty() {
        let extra = if pq > 0 { format!(" ({pq} ML-DSA-65)") } else { String::new() };
        out.push((
            "note",
            "crypto".to_string(),
            format!("{} legacy Ed25519 local key{}: {}{extra}", legacy_rotatable.len(), if legacy_rotatable.len() == 1 { "" } else { "s" }, legacy_rotatable.join(", ")),
            Some("wh keys rotate --all (keeps historical Ed25519 entries verifiable)".to_string()),
        ));
    } else if pq > 0 {
        out.push(("ok", "crypto".to_string(), format!("{pq} local record key{} using ML-DSA-65 (FIPS 204)", if pq == 1 { "" } else { "s" }), None));
    }
    if legacy_control {
        out.push((
            "note",
            "control key".to_string(),
            "exec-control uses Ed25519 (legacy)".to_string(),
            Some("wh control rotate-key (dual-signed rollover to ML-DSA-65)".to_string()),
        ));
    }
    if v["tls"]["pq_active"] == true {
        out.push(("ok", "tls".to_string(), "outbound HTTPS uses aws-lc-rs with X25519MLKEM768 preferred".to_string(), None));
    } else {
        out.push(("warn", "tls".to_string(), "outbound HTTPS does not prefer X25519MLKEM768".to_string(), Some("upgrade wh so aws-lc-rs PQ TLS is active".to_string())));
    }
    out
}

fn finish(r: Report) -> Result<()> {
    println!();
    match (r.bad, r.warn) {
        (0, 0) => println!("Everything checks out."),
        (0, w) => println!("{w} thing{} to look at.", if w == 1 { "" } else { "s" }),
        (b, _) => bail!("{b} problem{} to fix.", if b == 1 { "" } else { "s" }),
    }
    Ok(())
}

/// How the hub's memory is set up: what it holds and hands out, and how a
/// prompt's memories are found.
fn memory(r: &mut Report) {
    let Some(mem) = get_local("/api/memory/stats").filter(|m| m["find"].is_object()) else {
        r.warn("memory", "the hub didn't say how its memory is set up: it may be older than this wh", "wh up, to run this build's hub");
        return;
    };
    let find = &mem["find"];
    if let Some(why) = find["off"].as_str() {
        // The message starts with the variable that turned it off.
        let var = why.split_whitespace().next().unwrap_or("WH_MEMORY_MODE");
        r.note("memory", why, &format!("unset {var} in the shell you run wh up from, then wh up"));
        if var == "WH_MEMORY_MODE" {
            return;
        }
    }
    let repos = mem["repos"].as_array().cloned().unwrap_or_default();
    let n = |field: &str| repos.iter().map(|x| x[field].as_i64().unwrap_or(0)).sum::<i64>();
    let (handed, waiting) = (n("accepted") + n("agent"), n("pending"));
    let held = repos.iter().filter(|x| ["accepted", "agent", "pending"].iter().any(|f| x[*f].as_i64().unwrap_or(0) > 0)).count();
    let wait = if waiting > 0 { format!(", {waiting} waiting for you (wh memory list --all)") } else { String::new() };
    r.ok("memory", &format!("{handed} memories handed out as prompts fit them, in {held} repos{wait}"));
    let live = find["live"].as_i64().unwrap_or(0);
    if find["embedding"] == true {
        let model = find["model"].as_str().unwrap_or("the model");
        let vectors = find["vectors"].as_i64().map_or("?".to_string(), |v| v.to_string());
        r.ok("meaning", &format!("found by keywords and meaning ({model}; {vectors} of {live} embedded)"));
    } else {
        r.note("meaning", "found by keywords alone: the embedding model isn't here", "wh memory model (about 135 MB)");
    }
    let asked = find["llm_asked"].as_str().unwrap_or("");
    match find["llm"].as_str() {
        Some("off") | None if asked == "claude" => {
            r.warn("pick", "WH_MEMORY_LLM=claude, but the hub found no claude, so no model picks", "export WH_CLAUDE=<path to claude>, then wh up")
        }
        Some("off") | None if asked == "api" => r.warn("pick", "WH_MEMORY_LLM=api, but the hub has no key, so no model picks", "wh memory key, then wh up"),
        Some("off") | None => r.note("pick", "no model picks: the closest above a floor are handed out", "wh memory key, for a model to pick"),
        Some(l) => r.ok("pick", &format!("a model picks from the shortlist ({l})")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::worker::AgentCap;
    use serde_json::json;

    fn has_bare_wh_up(s: &str) -> bool {
        let bytes = s.as_bytes();
        let needle = b"wh up";
        for i in 0..=bytes.len().saturating_sub(needle.len()) {
            if &bytes[i..i + needle.len()] == needle {
                let rest = &s[i + needle.len()..];
                if !rest.starts_with(" --worker") {
                    return true;
                }
            }
        }
        false
    }

    fn assert_never_suggests_bare_wh_up(r: &Report) {
        for e in &r.entries {
            assert!(!has_bare_wh_up(&e.text), "thin worker output must never suggest bare `wh up`: {e:?}");
            if let Some(fix) = &e.fix {
                assert!(!has_bare_wh_up(fix), "thin worker fix must never suggest bare `wh up`: {e:?}");
            }
        }
    }

    fn write_app_bundle(app_dir: &Path, version: &str) {
        std::fs::create_dir_all(app_dir.join("Contents")).unwrap();
        std::fs::write(
            app_dir.join("Contents/Info.plist"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>dev.wheelhouse.app</string>
<key>CFBundleShortVersionString</key><string>{version}</string>
<key>CFBundleVersion</key><string>100</string>
</dict></plist>"#
            ),
        )
        .unwrap();
    }

    /// pen-away.json's `never_returns`: a docket's queued run entries
    /// are listed by docket, with how many and how old.
    #[test]
    fn run_entries_waiting_for_a_pen_are_listed_by_docket_and_age() {
        let f: Value = serde_json::from_str(&std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/execution/v1/api/pen-away.json")).unwrap()).unwrap();
        let now = crate::time::parse("2026-12-12T23:40:05.010Z").unwrap();
        let rows = vec![("D-62".to_string(), 2, "2026-12-12T21:40:05.010Z".to_string()), ("D-9".to_string(), 1, "2026-12-09T23:40:05.010Z".to_string())];
        let lines = waiting_lines(&rows, now);
        assert_eq!(lines[0].1, f["never_returns"]["doctor"].as_str().unwrap(), "pen-away.json's line");
        assert_eq!(lines[0].2, "2h old: they go on the record when D-62 is writable here again; never dropped");
        assert_eq!((lines[1].1.as_str(), lines[1].2.starts_with("3 days old")), ("D-9: 1 run entry waits for its pen, queued 2026-12-09T23:40:05.010Z", true));
    }

    /// Each fleet check is a doctor line, its level and fix kept,
    /// shown under a short name (including providers, worker_config,
    /// worker_version, auth, and control_repos).
    #[test]
    fn fleet_checks_are_doctor_lines() {
        let v = json!({ "checks": [
            { "check": "control_plane", "level": "ok", "text": "control plane c9f0f895, its own worker linked" },
            { "check": "workers_reporting", "level": "warn", "text": "mbp hasn't reported for 12 min", "fix": "wake it, or wh workers drain mbp" },
            { "check": "providers", "level": "warn", "text": "provider yard hasn't reported for 15 min", "fix": "wh providers show yard" },
            { "check": "worker_config", "level": "warn", "text": "mbp is missing Wheelhouse hooks for: codex", "fix": "run `wh hooks install` on mbp" },
            { "check": "worker_version", "level": "warn", "text": "mbp is on commit aaaaaaa (control plane is bbbbbbb)", "fix": "On mbp: git pull && just update" },
            { "check": "auth", "level": "bad", "text": "hub.require_owner_token is on, but no active owner tokens exist", "fix": "wh auth token create --label laptop --save" },
            { "check": "control_repos", "level": "warn", "text": "acme/api has no local checkout or bare mirror on this control plane yet" },
            { "check": "duplicate_rex", "level": "bad", "text": "mbp and mini report the same Rex", "fix": "wh workers revoke mini" },
            { "check": "invites", "level": "note", "text": "1 invite expired unused (mini)", "fix": "none: they're dead" },
            { "check": "effects", "level": "bad", "text": "effect 5ff69b3a (D-40 pr create on acme/api#88) has been unknown for 15 min", "fix": "wh effect show 5ff69b3a, then wh effect resolve 5ff69b3a --as confirmed|failed --reason TEXT" },
            { "check": "lineages", "level": "warn", "text": "build:D-40 (D-40) is parked (checkpoint incomplete)", "fix": "wh lineage show build:D-40" },
            { "check": "something_newer", "level": "weird", "text": "a check this wh doesn't know" },
        ] });
        let lines = fleet_lines(&v);
        let got: Vec<(&str, &str, &str)> = lines.iter().map(|(l, w, t, _)| (*l, w.as_str(), t.as_str())).collect();
        assert_eq!(
            got,
            [
                ("ok", "control", "control plane c9f0f895, its own worker linked"),
                ("warn", "workers", "mbp hasn't reported for 12 min"),
                ("warn", "providers", "provider yard hasn't reported for 15 min"),
                ("warn", "workers", "mbp is missing Wheelhouse hooks for: codex"),
                ("warn", "workers", "mbp is on commit aaaaaaa (control plane is bbbbbbb)"),
                ("bad", "auth", "hub.require_owner_token is on, but no active owner tokens exist"),
                ("warn", "repos", "acme/api has no local checkout or bare mirror on this control plane yet"),
                ("bad", "rex", "mbp and mini report the same Rex"),
                ("note", "invites", "1 invite expired unused (mini)"),
                ("bad", "effects", "effect 5ff69b3a (D-40 pr create on acme/api#88) has been unknown for 15 min"),
                ("warn", "lineages", "build:D-40 (D-40) is parked (checkpoint incomplete)"),
                ("ok", "fleet", "a check this wh doesn't know"),
            ]
        );
        assert_eq!(lines[1].3.as_deref(), Some("wake it, or wh workers drain mbp"));
    }

    /// A non-ok check with no fix keeps its level and
    /// increments warn/bad rather than falling through to ok.
    #[test]
    fn a_non_ok_fleet_check_without_a_fix_is_not_ok() {
        let v = json!({ "checks": [
            { "check": "control_plane", "level": "ok", "text": "ok line" },
            { "check": "invites", "level": "note", "text": "note without fix" },
            { "check": "disk", "level": "warn", "text": "warn without fix" },
            { "check": "duplicate_rex", "level": "bad", "text": "bad without fix" },
        ] });
        let mut r = Report::quiet();
        apply_fleet(&mut r, &v);
        assert_eq!((r.warn, r.bad), (1, 1));
    }

    /// The list reads the store as the record outbox keeps it.
    #[test]
    fn the_list_comes_from_the_queue() {
        let core = crate::hub::test_core();
        let c = core.store.conn();
        for (seq, docket, at) in [(1, "D-62", "2026-12-12T21:40:05.010Z"), (2, "D-62", "2026-12-12T21:41:00.000Z"), (3, "D-3", "2026-12-12T22:00:00.000Z")] {
            c.execute(
                "INSERT INTO exec_record_outbox (seq, docket, kind, data, run_id, queued_at) VALUES (?1, ?2, 'observed', '{}', '8a0c2e4a6c8e0a2c4e6a8c0e2a4c6e8b', ?3)",
                rusqlite::params![seq, docket, at],
            )
            .unwrap();
        }
        let rows = crate::control::record_outbox::waiting(c).unwrap();
        assert_eq!(rows, [("D-62".to_string(), 2, "2026-12-12T21:40:05.010Z".to_string()), ("D-3".to_string(), 1, "2026-12-12T22:00:00.000Z".to_string())]);
    }

    #[test]
    fn host_role_detection_prefers_local_socket_then_disk_signals() {
        // 1. Running hub via /api/v1/worker/mode
        let role = detect_role(&HostSignals { local_mode: Some(json!({"mode": "hub"})), ..Default::default() });
        assert!(matches!(role, HostRole::ControlPlane { running: true, .. }));

        // 2. Running older hub via /api/status fallback
        let role = detect_role(&HostSignals { local_hub_status_ok: true, ..Default::default() });
        assert!(matches!(role, HostRole::ControlPlane { running: true, mode: None }));

        // 3. Running thin worker via /api/v1/worker/mode
        let role = detect_role(&HostSignals { local_mode: Some(json!({"mode": "worker", "control": "https://studio.tail.ts.net:7500/"})), ..Default::default() });
        assert_eq!(
            role,
            HostRole::ThinWorker {
                running: true,
                control_url: Some("https://studio.tail.ts.net:7500".into()),
                mode: Some(json!({"mode": "worker", "control": "https://studio.tail.ts.net:7500/"})),
            }
        );

        // 4. Stopped thin worker via dev.wheelhouse.worker.plist
        let role = detect_role(&HostSignals { worker_plist: true, configured_control_url: Some("https://studio.tail.ts.net:7500".into()), ..Default::default() });
        assert_eq!(role, HostRole::ThinWorker { running: false, control_url: Some("https://studio.tail.ts.net:7500".into()), mode: None });

        // 5. Stopped thin worker via journal.db without wheelhouse.db
        let role = detect_role(&HostSignals { worker_journal: true, hub_db: false, ..Default::default() });
        assert_eq!(role, HostRole::ThinWorker { running: false, control_url: None, mode: None });

        // 6. Stopped thin worker via worker.json without wheelhouse.db
        let role = detect_role(&HostSignals { worker_json: true, hub_db: false, ..Default::default() });
        assert_eq!(role, HostRole::ThinWorker { running: false, control_url: None, mode: None });

        // 7. Stopped control plane via wheelhouse.db (even if embedded worker journal.db exists!)
        let role = detect_role(&HostSignals { worker_journal: true, hub_db: true, ..Default::default() });
        assert_eq!(role, HostRole::ControlPlane { running: false, mode: None });

        // 8. Stopped control plane via hub plist
        let role = detect_role(&HostSignals { hub_plist: true, ..Default::default() });
        assert_eq!(role, HostRole::ControlPlane { running: false, mode: None });

        // 9. Client-only Mac via WH_CONTROL / execution.control or owner.token
        let role = detect_role(&HostSignals { configured_control_url: Some("https://studio.tail.ts.net:7500".into()), ..Default::default() });
        assert_eq!(role, HostRole::ClientOnly { control_url: Some("https://studio.tail.ts.net:7500".into()) });
        let role = detect_role(&HostSignals { has_owner_token: true, ..Default::default() });
        assert_eq!(role, HostRole::ClientOnly { control_url: None });

        // 10. Completely unconfigured Mac
        assert_eq!(detect_role(&HostSignals::default()), HostRole::Unconfigured);
    }

    #[test]
    fn running_thin_worker_has_zero_false_warnings_and_checks_local_state() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-doc-tw-ok-{}", crate::control::store::new_id().short())));
        let state = tmp.join("state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();

        let repo = tmp.join("acme-api");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let allowed_dir = tmp.join("git");
        std::fs::create_dir_all(&allowed_dir).unwrap();
        let bin_dir = tmp.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();

        let worker_json = tmp.join("worker.json");
        std::fs::write(
            &worker_json,
            json!({
                "checkouts": { "acme/api": repo.to_string_lossy() },
                "allowed_folders": [allowed_dir.to_string_lossy()],
                "path_dirs": [bin_dir.to_string_lossy()],
                "locked_keys": ["path_dirs"],
                "slots_ceiling": 4
            })
            .to_string(),
        )
        .unwrap();

        let token_file = tmp.join("owner.token");
        std::fs::write(&token_file, "whown1_deadbeef\n").unwrap();
        std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o600)).unwrap();

        let app_dir = tmp.join("Wheelhouse.app");
        write_app_bundle(&app_dir, env!("CARGO_PKG_VERSION"));

        let ws = json!({
            "version": "0.1.0",
            "commit": "abcdef1234",
            "branch": "main",
            "pid": 4242,
            "uptime_secs": 3600,
            "worker": "5f0c2a9b111111111111111111111111",
            "backend": "api: connected",
            "rex": { "instance": "9d41c7e2a0b30000", "boot": "b1", "backend": "api", "why": "api: connected", "setting": "auto" },
            "coverage": { "coverage": "complete" },
            "journal": { "path": state.join("worker/journal.db").to_string_lossy(), "bytes": 24576, "ok": true },
            "power": { "enabled": true, "on_battery": false, "ac_power": true, "holding_caffeinate": false },
            "config_report": {
                "applied_revision": 2,
                "local": {},
                "effective": {
                    "revision": 2,
                    "checkouts": { "acme/api": repo.to_string_lossy() },
                    "allowed_folders": [allowed_dir.to_string_lossy()],
                    "path_dirs": [bin_dir.to_string_lossy()]
                },
                "locked_keys": ["path_dirs"],
                "slots_ceiling": 4
            },
            "links": [{
                "endpoint": "https://studio.tail.ts.net:7500",
                "label": "mbp",
                "state": "linked",
                "draining": false,
                "unacked_events": 0,
                "outbox_full": false
            }],
            "live": 0,
            "rotation": { "pending": null, "stopped": null }
        });
        let probe = ProbeResult {
            agents: vec![
                AgentCap { app: AgentApp::ClaudeCode, version: None, hooks: true, models: vec![] },
                AgentCap { app: AgentApp::Codex, version: None, hooks: true, models: vec![] },
            ],
            tools: BTreeSet::new(),
        };

        let mut r = Report::quiet();
        evaluate_thin_worker(
            &mut r,
            &ThinWorkerInputs {
                mode: None,
                worker_status: Some(&ws),
                control_url: Some("https://studio.tail.ts.net:7500"),
                cli_commit: "abcdef1234",
                worker_plist: true,
                hub_plist: false,
                state_dir: &state,
                journal_path: &state.join("worker/journal.db"),
                worker_json_path: &worker_json,
                owner_token_env: false,
                owner_token_path: &token_file,
                remote_result: RemoteStatusResult::Ok {
                    status: json!({ "commit": "abcdef1234" }),
                    doctor: Some(json!({ "checks": [{ "check": "control_plane", "level": "ok", "text": "ok" }] })),
                },
                probe: &probe,
                codex_config_toml: Some("[features]\ncodex_hooks = true\n"),
                caffeinate_exists: true,
                keep_awake_env_locked: false,
                mac_app_path: Some(&app_dir),
                mac_app_hub_address: Some("https://studio.tail.ts.net:7500"),
                install: InstallKind::Source,
                check_shell_completion: false,
            },
        );

        assert_eq!((r.bad, r.warn), (0, 0), "healthy thin worker must have zero warnings/errors: {:?}", r.entries);
        assert!(r.entries.iter().any(|e| e.what == "role" && e.text.contains("thin worker")));
        assert!(r.entries.iter().any(|e| e.what == "acme/api" && e.level == Level::Ok));
        assert!(r.entries.iter().any(|e| e.what == "awake" && e.level == Level::Ok && e.text.contains("keep-awake ready")));
        assert!(r.entries.iter().any(|e| e.what == "hubAddress" && e.level == Level::Ok));
        assert!(r.entries.iter().any(|e| e.what == "guardrails" && e.text.contains("path_dirs")));
        assert!(r.entries.iter().any(|e| e.what == "guardrails" && e.text.contains("slots_ceiling = 4")));
        assert!(r.entries.iter().any(|e| e.what == "codex" && e.level == Level::Note && e.text.contains("/hooks")));
        // Zero false control-plane checks:
        for forbidden in ["gh", "luajit", "tailnet", "store", "review", "build", "linear", "memory"] {
            assert!(!r.entries.iter().any(|e| e.what == forbidden), "thin worker must not emit {forbidden}: {:?}", r.entries);
        }
        assert_never_suggests_bare_wh_up(&r);
    }

    #[test]
    fn thin_worker_surfaces_malformed_worker_json_loopback_hub_address_skew_and_power_faults() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-doc-tw-bad-{}", crate::control::store::new_id().short())));
        let state = tmp.join("state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();

        let worker_json = tmp.join("worker.json");
        std::fs::write(&worker_json, "{ malformed json ").unwrap();

        let token_file = tmp.join("owner.token");
        std::fs::write(&token_file, "whown1_badperms\n").unwrap();
        std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o644)).unwrap();

        let app_dir = tmp.join("Wheelhouse.app");
        write_app_bundle(&app_dir, env!("CARGO_PKG_VERSION"));

        let ws = json!({
            "version": "0.1.0",
            "commit": "old1111111",
            "branch": "main",
            "pid": 123,
            "uptime_secs": 120,
            "worker": "5f0c2a9b111111111111111111111111",
            "backend": "api: not connected",
            "rex": { "instance": "", "boot": "", "backend": "api", "why": "api: not connected", "setting": "api" },
            "coverage": { "coverage": "failed", "why": "Rex isn't read now" },
            "journal": { "path": state.join("worker/journal.db").to_string_lossy(), "bytes": 0, "ok": false, "fault": "database disk image is malformed" },
            "power": { "enabled": true, "on_battery": false, "ac_power": true, "holding_caffeinate": false, "last_error": "spawning /usr/bin/caffeinate failed: ENOENT" },
            "config_report": {
                "applied_revision": 1,
                "local": {},
                "effective": {
                    "revision": 1,
                    "checkouts": { "acme/missing": tmp.join("does-not-exist").to_string_lossy() },
                    "allowed_folders": [tmp.join("missing-folder").to_string_lossy()],
                    "path_dirs": [tmp.join("missing-bin").to_string_lossy()]
                },
                "locked_keys": []
            },
            "links": [{
                "endpoint": "https://studio.tail.ts.net:7500",
                "label": "mbp",
                "state": "backing_off",
                "why": "connection refused",
                "draining": false,
                "unacked_events": 12,
                "outbox_full": true
            }],
            "live": 1,
            "rotation": { "pending": null, "stopped": "refused 10 times" }
        });
        let probe = ProbeResult {
            agents: vec![
                AgentCap { app: AgentApp::ClaudeCode, version: None, hooks: false, models: vec![] },
                AgentCap { app: AgentApp::Codex, version: None, hooks: true, models: vec![] },
                AgentCap { app: AgentApp::Agy, version: None, hooks: false, models: vec![] },
                AgentCap { app: AgentApp::Pi, version: None, hooks: false, models: vec![] },
            ],
            tools: BTreeSet::new(),
        };

        let mut r = Report::quiet();
        evaluate_thin_worker(
            &mut r,
            &ThinWorkerInputs {
                mode: None,
                worker_status: Some(&ws),
                control_url: Some("https://studio.tail.ts.net:7500"),
                cli_commit: "new2222222",
                worker_plist: true,
                hub_plist: true,
                state_dir: &state,
                journal_path: &state.join("worker/journal.db"),
                worker_json_path: &worker_json,
                owner_token_env: false,
                owner_token_path: &token_file,
                remote_result: RemoteStatusResult::Unauthorized(401),
                probe: &probe,
                codex_config_toml: Some("[features]\ncodex_hooks = false\n"),
                caffeinate_exists: true,
                keep_awake_env_locked: false,
                mac_app_path: Some(&app_dir),
                mac_app_hub_address: Some("http://127.0.0.1:7500"),
                install: InstallKind::Source,
                check_shell_completion: false,
            },
        );

        assert!(r.entries.iter().any(|e| e.what == "worker.json" && e.level == Level::Bad && e.text.contains("invalid JSON")));
        assert!(r.entries.iter().any(|e| e.what == "hubAddress" && e.level == Level::Warn && e.text.contains("loopback")));
        assert!(r.entries.iter().any(|e| e.what == "version" && e.level == Level::Warn && e.fix.as_deref().unwrap_or("").contains("wh up --worker")));
        assert!(r.entries.iter().any(|e| e.what == "login" && e.level == Level::Warn && e.text.contains("competing hub LaunchAgent")));
        assert!(r.entries.iter().any(|e| e.what == "token" && e.level == Level::Bad && e.fix.as_deref().unwrap_or("").contains("chmod 600")));
        assert!(r.entries.iter().any(|e| e.what == "auth" && e.level == Level::Bad && e.text.contains("HTTP 401")));
        assert!(r.entries.iter().any(|e| e.what == "journal" && e.level == Level::Bad));
        assert!(r.entries.iter().any(|e| e.what == "link" && e.level == Level::Warn && e.text.contains("backing off")));
        assert!(r.entries.iter().any(|e| e.what == "outbox" && e.level == Level::Bad));
        assert!(r.entries.iter().any(|e| e.what == "key" && e.level == Level::Bad && e.text.contains("rotation stuck")));
        assert!(r.entries.iter().any(|e| e.what == "rex" && e.level == Level::Bad));
        assert!(r.entries.iter().any(|e| e.what == "claude" && e.level == Level::Warn));
        assert!(r.entries.iter().any(|e| e.what == "codex" && e.level == Level::Warn && e.text.contains("codex_hooks = false")));
        assert!(r.entries.iter().any(|e| e.what == "agy" && e.level == Level::Warn));
        assert!(r.entries.iter().any(|e| e.what == "pi" && e.level == Level::Warn));
        assert!(r.entries.iter().any(|e| e.what == "acme/missing" && e.level == Level::Warn));
        assert!(r.entries.iter().any(|e| e.what == "folders" && e.level == Level::Warn));
        assert!(r.entries.iter().any(|e| e.what == "path_dirs" && e.level == Level::Warn));
        assert!(r.entries.iter().any(|e| e.what == "awake" && e.level == Level::Warn && e.text.contains("caffeinate")));
        assert_never_suggests_bare_wh_up(&r);
    }

    #[test]
    fn offline_thin_worker_suggests_wh_up_worker_and_skips_control_plane_tools() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-doc-tw-off-{}", crate::control::store::new_id().short())));
        let state = tmp.join("state");
        std::fs::create_dir_all(state.join("worker")).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();

        let journal = state.join("worker/journal.db");
        {
            let c = rusqlite::Connection::open(&journal).unwrap();
            c.execute("CREATE TABLE wj_meta (k TEXT PRIMARY KEY, v TEXT)", []).unwrap();
        }
        let worker_json = tmp.join("worker.json");
        std::fs::write(&worker_json, r#"{ "slots": 2 }"#).unwrap();

        let app_dir = tmp.join("Wheelhouse.app");
        write_app_bundle(&app_dir, env!("CARGO_PKG_VERSION"));

        let probe = ProbeResult { agents: vec![AgentCap { app: AgentApp::ClaudeCode, version: None, hooks: true, models: vec![] }], tools: BTreeSet::new() };

        let mut r = Report::quiet();
        evaluate_offline_thin_worker(
            &mut r,
            &OfflineThinWorkerInputs {
                control_url: Some("https://studio.tail.ts.net:7500"),
                cli_commit: "abcdef1234",
                worker_plist: false,
                hub_plist: false,
                state_dir: &state,
                journal_path: &journal,
                worker_json_path: &worker_json,
                owner_token_env: false,
                owner_token_path: &tmp.join("missing.token"),
                remote_result: RemoteStatusResult::SkippedLocal,
                rex_installed: true,
                probe: &probe,
                codex_config_toml: None,
                caffeinate_exists: true,
                mac_app_path: Some(&app_dir),
                mac_app_hub_address: None,
                install: InstallKind::Source,
                check_shell_completion: false,
            },
        );

        let worker_bad = r.entries.iter().find(|e| e.what == "worker" && e.level == Level::Bad).expect("stopped worker error");
        assert!(worker_bad.fix.as_deref().unwrap_or("").contains("wh up --worker"));
        assert!(r.entries.iter().any(|e| e.what == "journal" && e.level == Level::Ok && e.text.contains("readable")));
        assert!(r.entries.iter().any(|e| e.what == "remote" && e.level == Level::Note && e.text.contains("--local")));
        assert!(r.entries.iter().any(|e| e.what == "hubAddress" && e.level == Level::Warn && e.text.contains("unset")));
        for forbidden in ["gh", "luajit", "tailnet", "store", "review", "build"] {
            assert!(!r.entries.iter().any(|e| e.what == forbidden), "offline thin worker must not check {forbidden}");
        }
        assert_never_suggests_bare_wh_up(&r);
    }

    #[test]
    fn client_only_mac_skips_local_daemon_and_checks_token_remote_and_hub_address() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-doc-client-{}", crate::control::store::new_id().short())));
        std::fs::create_dir_all(&tmp.0).unwrap();
        let token_file = tmp.join("owner.token");
        std::fs::write(&token_file, "whown1_deadbeef\n").unwrap();
        std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let app_dir = tmp.join("Wheelhouse.app");
        write_app_bundle(&app_dir, env!("CARGO_PKG_VERSION"));

        let empty_probe = ProbeResult { agents: vec![], tools: BTreeSet::new() };
        let mut r = Report::quiet();
        evaluate_client_only(
            &mut r,
            &ClientOnlyInputs {
                control_url: Some("https://studio.tail.ts.net:7500"),
                cli_commit: "aaa1111111",
                owner_token_env: false,
                owner_token_path: &token_file,
                remote_result: RemoteStatusResult::Ok { status: json!({ "commit": "bbb2222222" }), doctor: None },
                rex_installed: false,
                probe: &empty_probe,
                codex_config_toml: None,
                mac_app_path: Some(&app_dir),
                mac_app_hub_address: Some("http://localhost:7500"),
                install: InstallKind::Source,
                check_shell_completion: false,
            },
        );

        assert_eq!(r.bad, 0);
        assert_eq!(r.warn, 1, "only loopback hubAddress should warn: {:?}", r.entries);
        assert!(r.entries.iter().any(|e| e.what == "role" && e.text.contains("client-only")));
        assert!(r.entries.iter().any(|e| e.what == "token" && e.level == Level::Ok));
        assert!(r.entries.iter().any(|e| e.what == "remote" && e.level == Level::Ok));
        assert!(r.entries.iter().any(|e| e.what == "version" && e.level == Level::Note));
        assert!(r.entries.iter().any(|e| e.what == "hubAddress" && e.level == Level::Warn && e.text.contains("loopback")));
        for skipped in ["hub", "worker", "gh", "luajit", "worker.json", "awake"] {
            assert!(!r.entries.iter().any(|e| e.what == skipped), "client-only must skip {skipped}");
        }
    }

    #[test]
    fn loopback_url_and_codex_config_parsers_handle_edge_cases() {
        assert!(is_loopback_url("http://127.0.0.1:7500"));
        assert!(is_loopback_url("http://localhost:7500/"));
        assert!(is_loopback_url("http://[::1]:7500"));
        assert!(is_loopback_url("https://LOCALHOST:7500"));
        assert!(!is_loopback_url("https://studio.tail1234.ts.net:7500"));
        assert!(!is_loopback_url("https://localhost.example.com:7500"));

        assert_eq!(codex_hooks_config_state(""), CodexHooksConfig::Unspecified);
        assert_eq!(codex_hooks_config_state("[features]\ncodex_hooks = true\n"), CodexHooksConfig::Enabled);
        assert_eq!(codex_hooks_config_state("[features]\ncodex_hooks = false # off\n"), CodexHooksConfig::Disabled);
        assert_eq!(codex_hooks_config_state("features.codex_hooks = false\n"), CodexHooksConfig::Disabled);
        assert_eq!(codex_hooks_config_state("[other]\ncodex_hooks = false\n"), CodexHooksConfig::Unspecified);
    }

    #[test]
    fn worker_power_reports_all_live_states_accurately() {
        let locked = BTreeSet::new();
        // Holding caffeinate on AC -> Ok.
        let mut r = Report::quiet();
        check_worker_power(
            &mut r,
            &WorkerPowerStatus { enabled: true, on_battery: false, ac_power: Some(true), holding_caffeinate: true, last_error: None },
            1,
            true,
            false,
            &locked,
        );
        assert_eq!((r.bad, r.warn), (0, 0));
        assert!(r.entries.iter().any(|e| e.what == "awake" && e.level == Level::Ok && e.text.contains("holding /usr/bin/caffeinate")));

        // Enabled on battery without on_battery -> Note.
        let mut r = Report::quiet();
        check_worker_power(
            &mut r,
            &WorkerPowerStatus { enabled: true, on_battery: false, ac_power: Some(false), holding_caffeinate: false, last_error: None },
            1,
            true,
            false,
            &locked,
        );
        assert_eq!((r.bad, r.warn), (0, 0));
        assert!(r.entries.iter().any(|e| e.what == "awake" && e.level == Level::Note && e.text.contains("on battery")));

        // Enabled on AC with live runs, NOT holding -> Warn.
        let mut r = Report::quiet();
        check_worker_power(
            &mut r,
            &WorkerPowerStatus { enabled: true, on_battery: false, ac_power: Some(true), holding_caffeinate: false, last_error: None },
            2,
            true,
            false,
            &locked,
        );
        assert_eq!((r.bad, r.warn), (0, 1));
        assert!(r.entries.iter().any(|e| e.what == "awake" && e.level == Level::Warn));

        // Disabled -> Note.
        let mut r = Report::quiet();
        check_worker_power(
            &mut r,
            &WorkerPowerStatus { enabled: false, on_battery: false, ac_power: Some(true), holding_caffeinate: false, last_error: None },
            0,
            true,
            false,
            &locked,
        );
        assert_eq!((r.bad, r.warn), (0, 0));
        assert!(r.entries.iter().any(|e| e.what == "awake" && e.level == Level::Note && e.text.contains("keep-awake is off")));
    }

    #[tokio::test]
    async fn live_thin_worker_socket_local_doctor_succeeds_without_hitting_studio() {
        use std::os::unix::fs::PermissionsExt;
        let _env_lock = crate::settings::ENV_LOCK.lock().await;
        let tmp = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-doc-live-tw-{}", crate::control::store::new_id().short())));
        let state = tmp.join("state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        let sock = state.join("wh.sock");
        let cfg_dir = tmp.join("cfg");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let worker_json = cfg_dir.join("worker.json");
        std::fs::write(&worker_json, r#"{ "slots": 3, "slots_ceiling": 4 }"#).unwrap();

        let mut settings = crate::worker::Settings::new(PathBuf::from("/usr/bin/true"), sock.clone());
        settings.use_local_config = true;
        settings.worker_config_path = Some(worker_json.clone());
        let opts = crate::worker::serve::Options { state_dir: state.clone(), socket: sock.clone(), settings, rex: crate::worker::rex::RexSetting::Cli };
        let running = crate::worker::serve::start(opts).await.unwrap();

        let _env = crate::settings::EnvGuard::set(&[
            ("WH_STATE", Some(state.as_path())),
            ("WH_SOCKET", Some(sock.as_path())),
            ("WH_CONFIG", Some(cfg_dir.as_path())),
            ("WH_WORKER_CONFIG", Some(worker_json.as_path())),
            ("WH_CONTROL", Some(Path::new("http://127.0.0.1:1"))),
            ("WH_LOCAL", Some(Path::new("1"))),
        ]);

        // Verify local-first detection identifies ThinWorker { running: true } and
        // GET /api/v1/worker/mode + GET /api/v1/worker/status expose the new telemetry fields.
        let (role, ws) = tokio::task::spawn_blocking(|| {
            let signals = gather_host_signals();
            let role = detect_role(&signals);
            let ws = get_local("/api/v1/worker/status").expect("local worker status");
            (role, ws)
        })
        .await
        .unwrap();

        match &role {
            HostRole::ThinWorker { running: true, mode: Some(m), .. } => {
                assert_eq!(m["mode"], "worker");
                assert_eq!(m["version"], env!("CARGO_PKG_VERSION"));
                assert_eq!(m["commit"], env!("WH_COMMIT"));
                assert_eq!(m["branch"], env!("WH_BRANCH"));
                assert_eq!(m["pid"], std::process::id());
                assert!(m["uptime_secs"].is_u64());
            }
            other => panic!("expected running ThinWorker, got {other:?}"),
        }
        assert_eq!(ws["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(ws["commit"], env!("WH_COMMIT"));
        assert_eq!(ws["branch"], env!("WH_BRANCH"));
        assert_eq!(ws["pid"], std::process::id());
        assert!(ws["uptime_secs"].is_u64());
        assert!(ws["power"].is_object());
        assert_eq!(ws["config_report"]["effective"]["slots"], 3);
        assert_eq!(ws["config_report"]["slots_ceiling"], 4);

        // Verify `wh --local doctor` skips remote Studio HTTP calls (note, not unreachable warn).
        let mut r = Report::quiet();
        let signals = tokio::task::spawn_blocking(gather_host_signals).await.unwrap();
        let (ctrl, mode_val) = match role {
            HostRole::ThinWorker { control_url, mode, .. } => (control_url, mode),
            _ => unreachable!(),
        };
        let r = tokio::task::spawn_blocking(move || {
            run_thin_worker(&mut r, &signals, ctrl.as_deref(), mode_val.as_ref());
            r
        })
        .await
        .unwrap();

        assert!(r.entries.iter().any(|e| e.what == "role" && e.text.contains("thin worker")));
        assert!(r.entries.iter().any(|e| e.what == "remote" && e.level == Level::Note && e.text.contains("--local")));
        assert!(r.entries.iter().any(|e| e.what == "worker.json" && e.level == Level::Ok));
        assert_never_suggests_bare_wh_up(&r);

        running.stop();
    }

    #[test]
    fn fleet_lines_maps_every_health_check_without_falling_through_to_fleet() {
        let all_checks = [
            ("control_plane", "control"),
            ("workers_reporting", "workers"),
            ("quarantined_worker", "workers"),
            ("disk", "workers"),
            ("command_backlog", "workers"),
            ("worker_config", "workers"),
            ("worker_version", "workers"),
            ("providers", "providers"),
            ("duplicate_rex", "rex"),
            ("rex_backend", "rex"),
            ("rotation", "key"),
            ("clock_skew", "clocks"),
            ("stalled_attempts", "runs"),
            ("queued_nowhere", "runs"),
            ("accounts", "accounts"),
            ("stopped_streams", "events"),
            ("event_store", "events"),
            ("below_floor", "events"),
            ("change_feed", "feed"),
            ("unreadable_subjects", "feed"),
            ("auth", "auth"),
            ("control_repos", "repos"),
            ("invites", "invites"),
            ("effects", "effects"),
            ("lineages", "lineages"),
        ];
        let checks_json: Vec<Value> = all_checks.iter().map(|(c, _)| json!({ "check": c, "level": "ok", "text": c })).collect();
        let lines = fleet_lines(&json!({ "checks": checks_json }));
        assert_eq!(lines.len(), all_checks.len());
        for ((check, want), (_, got, _, _)) in all_checks.iter().zip(lines.iter()) {
            assert_eq!(got, want, "check {check:?} should map to {want:?}, got {got:?}");
            assert_ne!(got, "fleet", "known check {check:?} must not fall through to fleet");
        }
    }

    #[test]
    fn remote_control_plane_summary_filters_ok_checks_and_never_leaks_bare_wh_up() {
        let mut r = Report::quiet();
        let res = RemoteStatusResult::Ok {
            status: json!({ "commit": "bbb2222222" }),
            doctor: Some(json!({ "checks": [
                { "check": "control_plane", "level": "bad", "text": "hub's worker isn't linked", "fix": "restart the hub (wh up)" },
                { "check": "workers_reporting", "level": "ok", "text": "2 workers reporting" },
                { "check": "control_repos", "level": "warn", "text": "acme/api has no local checkout", "fix": "configure a checkout" },
            ] })),
        };
        apply_remote_control(&mut r, Some("https://studio.tail.ts.net:7500"), "aaa1111111", true, InstallKind::Source, &res);

        assert!(r.entries.iter().any(|e| e.what == "remote" && e.level == Level::Ok));
        assert!(r.entries.iter().any(|e| e.what == "skew" && e.level == Level::Warn && e.fix.as_deref().unwrap_or("").contains("wh up --worker")));
        let studio_entries: Vec<&Entry> = r.entries.iter().filter(|e| e.what == "studio").collect();
        assert_eq!(studio_entries.len(), 2, "only non-ok checks should appear in remote summary: {studio_entries:?}");
        assert!(studio_entries.iter().all(|e| e.level == Level::Note));
        assert!(studio_entries.iter().any(|e| e.text.contains("[bad] control")));
        assert!(studio_entries.iter().any(|e| e.text.contains("[warn] repos")));
        assert_never_suggests_bare_wh_up(&r);

        // Also check 403, HTTP 500, and Unreachable error diagnostics.
        let mut r2 = Report::quiet();
        apply_remote_control(&mut r2, Some("https://studio.tail.ts.net:7500"), "aaa1111111", true, InstallKind::Source, &RemoteStatusResult::Unauthorized(403));
        apply_remote_control(&mut r2, Some("https://studio.tail.ts.net:7500"), "aaa1111111", true, InstallKind::Source, &RemoteStatusResult::HttpError(502));
        apply_remote_control(&mut r2, Some("https://studio.tail.ts.net:7500"), "aaa1111111", true, InstallKind::Source, &RemoteStatusResult::Unreachable("timed out".into()));
        assert_eq!((r2.bad, r2.warn), (1, 2));
        assert_never_suggests_bare_wh_up(&r2);
    }

    #[test]
    fn per_harness_hooks_and_mac_app_hub_address_cover_all_branches() {
        let tmp = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-doc-app-{}", crate::control::store::new_id().short())));
        let app_ok = tmp.join("ok/Wheelhouse.app");
        write_app_bundle(&app_ok, env!("CARGO_PKG_VERSION"));
        let app_old = tmp.join("old/Wheelhouse.app");
        write_app_bundle(&app_old, "0.0.1");
        let app_no_plist = tmp.join("empty/Wheelhouse.app");
        std::fs::create_dir_all(&app_no_plist).unwrap();

        // Empty PATH -> note.
        let mut r = Report::quiet();
        check_harnesses_with(&mut r, &ProbeResult { agents: vec![], tools: BTreeSet::new() }, None);
        assert_eq!((r.bad, r.warn), (0, 0));
        assert!(r.entries.iter().any(|e| e.what == "agents" && e.level == Level::Note));

        // Codex installed with hooks + unspecified config.toml -> ok + /hooks trust note.
        let mut r = Report::quiet();
        let probe = ProbeResult {
            agents: vec![
                AgentCap { app: AgentApp::ClaudeCode, version: None, hooks: true, models: vec![] },
                AgentCap { app: AgentApp::Codex, version: None, hooks: true, models: vec![] },
                AgentCap { app: AgentApp::Agy, version: None, hooks: true, models: vec![] },
                AgentCap { app: AgentApp::Pi, version: None, hooks: true, models: vec![] },
            ],
            tools: BTreeSet::new(),
        };
        check_harnesses_with(&mut r, &probe, None);
        assert_eq!((r.bad, r.warn), (0, 0));
        assert!(r.entries.iter().any(|e| e.what == "claude" && e.level == Level::Ok));
        assert!(r.entries.iter().any(|e| e.what == "codex" && e.level == Level::Ok));
        assert!(r.entries.iter().any(|e| e.what == "codex" && e.level == Level::Note && e.fix.as_deref().unwrap_or("").contains("/hooks")));
        assert!(r.entries.iter().any(|e| e.what == "agy" && e.level == Level::Ok));
        assert!(r.entries.iter().any(|e| e.what == "pi" && e.level == Level::Ok));

        // Wheelhouse.app remote hubAddress matrix: missing app, unset, loopback, matching, mismatching.
        let mut r_app = Report::quiet();
        check_mac_app_remote(&mut r_app, None, None, Some("https://studio.tail.ts.net:7500"), InstallKind::Source);
        assert_eq!(r_app.warn, 0, "uninstalled Wheelhouse.app should not warn on hubAddress");

        let mut r_app = Report::quiet();
        check_mac_app_remote(&mut r_app, Some(&app_ok), None, Some("https://studio.tail.ts.net:7500"), InstallKind::Source);
        assert_eq!(r_app.warn, 1);
        assert!(
            r_app
                .entries
                .iter()
                .any(|e| e.what == "hubAddress" && e.level == Level::Warn && e.fix.as_deref().unwrap_or("").contains("defaults write dev.wheelhouse.app hubAddress"))
        );

        let mut r_app = Report::quiet();
        check_mac_app_remote(&mut r_app, Some(&app_ok), Some("https://other.tail.ts.net:7500"), Some("https://studio.tail.ts.net:7500"), InstallKind::Source);
        assert_eq!(r_app.warn, 0);
        assert!(r_app.entries.iter().any(|e| e.what == "hubAddress" && e.level == Level::Note && e.text.contains("enrolled control plane is")));

        // Wheelhouse.app vs wh version mismatch warns across hub (local) and thin-worker/client (remote),
        // recommending `wh setup` / `brew upgrade wheelhouse && wh setup` on Homebrew installs.
        let mut r_local_skew = Report::quiet();
        check_mac_app_local(&mut r_local_skew, Some(&app_old), InstallKind::Homebrew);
        assert_eq!(r_local_skew.warn, 1);
        assert!(r_local_skew.entries.iter().any(|e| e.what == "mac app"
            && e.level == Level::Warn
            && e.text.contains("is 0.0.1")
            && e.fix.as_deref().unwrap_or("").contains("brew upgrade wheelhouse && wh setup")));

        let mut r_remote_skew = Report::quiet();
        check_mac_app_remote(&mut r_remote_skew, Some(&app_old), Some("https://studio.tail.ts.net:7500"), Some("https://studio.tail.ts.net:7500"), InstallKind::Homebrew);
        assert_eq!(r_remote_skew.warn, 1);
        assert!(r_remote_skew.entries.iter().any(|e| e.what == "mac app" && e.level == Level::Warn && e.text.contains("is 0.0.1")));
        assert!(r_remote_skew.entries.iter().any(|e| e.what == "hubAddress" && e.level == Level::Ok));
        assert_never_suggests_bare_wh_up(&r_remote_skew);

        let mut r_no_plist = Report::quiet();
        check_mac_app_local(&mut r_no_plist, Some(&app_no_plist), InstallKind::Bundled);
        assert_eq!(r_no_plist.warn, 1);
        assert!(r_no_plist.entries.iter().any(|e| e.what == "mac app" && e.level == Level::Warn && e.text.contains("no version") && e.fix.as_deref() == Some("wh setup")));

        // Homebrew installs recommend `brew upgrade wheelhouse && wh setup` on remote skew (thin worker & client-only).
        let mut r_brew_tw = Report::quiet();
        apply_remote_control(
            &mut r_brew_tw,
            Some("https://studio.tail.ts.net:7500"),
            "aaa1111111",
            true,
            InstallKind::Homebrew,
            &RemoteStatusResult::Ok { status: json!({ "commit": "bbb2222222" }), doctor: None },
        );
        assert!(r_brew_tw.entries.iter().any(|e| e.what == "skew" && e.level == Level::Warn && e.fix.as_deref() == Some("brew upgrade wheelhouse && wh setup")));
        assert_never_suggests_bare_wh_up(&r_brew_tw);

        let mut r_brew_client = Report::quiet();
        apply_remote_control(
            &mut r_brew_client,
            Some("https://studio.tail.ts.net:7500"),
            "aaa1111111",
            false,
            InstallKind::Homebrew,
            &RemoteStatusResult::Ok { status: json!({ "commit": "bbb2222222" }), doctor: None },
        );
        assert!(r_brew_client.entries.iter().any(|e| e.what == "version" && e.level == Level::Note && e.fix.as_deref() == Some("brew upgrade wheelhouse && wh setup")));

        // Hub plist conflict matrix & offline control plane role.
        let mut r_hub = Report::quiet();
        check_hub_plists(&mut r_hub, true, true);
        assert_eq!(r_hub.warn, 1);
        assert!(r_hub.entries[0].text.contains("competing thin worker"));

        let mut r_hub_off = Report::quiet();
        check_hub_plists(&mut r_hub_off, false, false);
        assert_eq!(r_hub_off.warn, 0);
        assert!(r_hub_off.entries[0].fix.as_deref().unwrap_or("").contains("wh up"));
    }

    #[test]
    fn crypto_doctor_lines_report_pq_legacy_and_tls_status() {
        let pq_all = serde_json::json!({
            "keys": [
                { "name": "owner", "algorithm": "mldsa65", "legacy": false, "rotatable": true },
                { "name": "hub", "algorithm": "mldsa65", "legacy": false, "rotatable": true },
                { "name": "exec-control", "algorithm": "ed25519", "legacy": true, "rotatable": false }
            ],
            "tls": { "provider": "aws-lc-rs", "pq_active": true }
        });
        let lines = crypto_lines(&pq_all);
        assert_eq!(lines[0].0, "ok");
        assert!(lines[0].2.contains("ML-DSA-65"), "{lines:?}");
        assert_eq!(lines[1].0, "note");
        assert!(lines[1].3.as_deref().is_some_and(|f| f.contains("wh control rotate-key")), "{lines:?}");
        assert_eq!(lines[2].0, "ok");
        assert!(lines[2].2.contains("X25519MLKEM768"), "{lines:?}");

        let legacy = serde_json::json!({
            "keys": [
                { "name": "owner", "algorithm": "ed25519", "legacy": true, "rotatable": true },
                { "name": "hub", "algorithm": "mldsa65", "legacy": false, "rotatable": true }
            ],
            "tls": { "provider": "aws-lc-rs", "pq_active": false }
        });
        let lines2 = crypto_lines(&legacy);
        assert_eq!(lines2[0].0, "note");
        assert!(lines2[0].3.as_deref().is_some_and(|f| f.contains("wh keys rotate --all")), "{lines2:?}");
        assert_eq!(lines2[1].0, "warn");
    }
}
