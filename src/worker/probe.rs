//! Fast, cached, off-lock worker capability probing: installed agent CLIs,
//! real Wheelhouse hook installation status, and available developer tools.
//!
//! Never spawns subprocesses during probing: checks executable binaries directly
//! on the effective `PATH` and reads Wheelhouse's hook status files so probing
//! takes sub-millisecond time and stays safe under tests and background ticks.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::execution::spec::AgentApp;
use crate::execution::worker::AgentCap;

/// How long a cached probe result stays fresh before re-probing on demand.
const CACHE_TTL: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeResult {
    pub agents: Vec<AgentCap>,
    pub tools: BTreeSet<String>,
}

struct Cached {
    at: Instant,
    path_key: String,
    result: ProbeResult,
}

static CACHE: Mutex<Option<Cached>> = Mutex::new(None);

/// Clear the process-wide probe cache (used when `path_dirs` or local config changes).
pub fn invalidate() {
    *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Return the cached probe for `path_env` (re-probing if stale or `path_env` changed).
pub fn probe_cached(path_env: &str) -> ProbeResult {
    {
        let guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = guard.as_ref()
            && c.path_key == path_env
            && c.at.elapsed() < CACHE_TTL
        {
            return c.result.clone();
        }
    }
    let result = probe_now(path_env);
    *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Cached { at: Instant::now(), path_key: path_env.to_string(), result: result.clone() });
    result
}

/// Run a fresh probe against `path_env` and this machine's real Wheelhouse hook files.
pub fn probe_now(path_env: &str) -> ProbeResult {
    probe_with(path_env, crate::hooks::installed_for)
}

/// Pure testable probe over `path_env` and a hook-status callback.
pub fn probe_with(path_env: &str, hooks_for: impl Fn(&str) -> bool) -> ProbeResult {
    let dirs = path_dirs(path_env);
    let has = |bin: &str| find_exe(&dirs, bin).is_some();

    let mut agents = Vec::new();
    // Respect WH_CLAUDE override for Claude Code binary if configured.
    let claude_ok = std::env::var_os("WH_CLAUDE").map(PathBuf::from).is_some_and(|p| is_executable(&p)) || has("claude");
    if claude_ok {
        agents.push(AgentCap { app: AgentApp::ClaudeCode, version: None, hooks: hooks_for("claude-code"), models: vec![] });
    }
    if has("codex") {
        agents.push(AgentCap { app: AgentApp::Codex, version: None, hooks: hooks_for("codex"), models: vec![] });
    }
    if has("agy") {
        agents.push(AgentCap { app: AgentApp::Agy, version: None, hooks: hooks_for("agy"), models: vec![] });
    }
    if has("pi") {
        agents.push(AgentCap { app: AgentApp::Pi, version: None, hooks: hooks_for("pi"), models: vec![] });
    }

    let mut tools = BTreeSet::new();
    if has("git") {
        tools.insert("git".into());
    }
    if has("rustc") && has("cargo") {
        tools.insert("rust".into());
    }
    if has("node") {
        tools.insert("node".into());
    }
    if has("python3") || has("python") {
        tools.insert("python".into());
    }
    if has("xcodebuild") {
        tools.insert("xcode".into());
    }
    if has("docker") {
        tools.insert("docker".into());
    }
    if has("gh") {
        tools.insert("gh".into());
    }
    if has("go") {
        tools.insert("go".into());
    }
    if has("swift") {
        tools.insert("swift".into());
    }

    ProbeResult { agents, tools }
}

/// Legacy deterministic agent list used by unit tests whose `worker::Settings`
/// does not enable live host probing.
pub fn default_agents() -> Vec<AgentCap> {
    [AgentApp::ClaudeCode, AgentApp::Codex, AgentApp::Agy, AgentApp::Pi].into_iter().map(|app| AgentCap { app, version: None, hooks: true, models: vec![] }).collect()
}

fn path_dirs(path_env: &str) -> Vec<PathBuf> {
    std::env::split_paths(path_env).filter(|p| !p.as_os_str().is_empty()).collect()
}

fn find_exe(dirs: &[PathBuf], bin: &str) -> Option<PathBuf> {
    for dir in dirs {
        let candidate = dir.join(bin);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else { return false };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_exe(dir: &Path, name: &str) {
        let p = dir.join(name);
        std::fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn probes_installed_agents_hooks_and_tools_from_path() {
        let tmp = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-probe-{}", crate::control::store::new_id().short())));
        std::fs::create_dir_all(&tmp.0).unwrap();
        mk_exe(&tmp.0, "claude");
        mk_exe(&tmp.0, "codex");
        mk_exe(&tmp.0, "git");
        mk_exe(&tmp.0, "rustc");
        mk_exe(&tmp.0, "cargo");
        mk_exe(&tmp.0, "node");
        mk_exe(&tmp.0, "xcodebuild");
        // Non-executable file must be ignored.
        std::fs::write(tmp.join("docker"), "not executable").unwrap();

        let path_str = tmp.to_string_lossy().into_owned();
        let res = probe_with(&path_str, |app| app == "claude-code");

        assert_eq!(res.agents.len(), 2);
        assert_eq!(res.agents[0].app, AgentApp::ClaudeCode);
        assert!(res.agents[0].hooks);
        assert_eq!(res.agents[1].app, AgentApp::Codex);
        assert!(!res.agents[1].hooks, "missing Codex hooks must report hooks=false");

        let res_both = probe_with(&path_str, |app| matches!(app, "claude-code" | "codex"));
        assert!(res_both.agents[0].hooks);
        assert!(res_both.agents[1].hooks, "installed Codex hooks must report hooks=true");

        assert!(res.tools.contains("git"));
        assert!(res.tools.contains("rust"));
        assert!(res.tools.contains("node"));
        assert!(res.tools.contains("xcode"));
        assert!(!res.tools.contains("docker"));
        assert!(!res.tools.contains("go"));

        // Missing hooks for all agents reports hooks=false accurately.
        let res2 = probe_with(&path_str, |_| false);
        assert!(!res2.agents[0].hooks);
        assert!(!res2.agents[1].hooks);
    }
}
