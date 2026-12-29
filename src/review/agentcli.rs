//! The review agents' command lines (Claude Code, Codex, Antigravity and Pi), and what Wheelhouse
//! reads back from their own logs: which model ran, at what effort, and how
//! many tokens it spent. Ported from rex-reviewer's `agents.lua`,
//! `bin/token-usage` and its byline.

use serde_json::{Value, json};
use std::io::{BufRead, Read};
use std::path::{Path, PathBuf};

use super::config::Config;

/// A random v4 UUID, lowercase.
pub fn uuid_v4() -> String {
    let mut b = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut b);
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

/// `args` with any effort setting replaced by `level` (none: unchanged).
pub fn with_effort(agent: &str, args: &[String], level: Option<&str>) -> Vec<String> {
    let Some(level) = level else { return args.to_vec() };
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let next = args.get(i + 1).map(String::as_str).unwrap_or("");
        let skip = match agent {
            "claude" | "agy" if a == "--effort" => 2,
            "claude" | "agy" if a.starts_with("--effort=") => 1,
            "pi" if a == "--thinking" => 2,
            "pi" if a.starts_with("--thinking=") => 1,
            "codex" if (a == "-c" || a == "--config") && next.starts_with("model_reasoning_effort=") => 2,
            "codex" if a.starts_with("--config=model_reasoning_effort=") => 1,
            _ => 0,
        };
        if skip == 0 {
            out.push(a.clone());
            i += 1;
        } else {
            i += skip;
        }
    }
    match agent {
        "claude" | "agy" => out.extend(["--effort".to_string(), level.to_string()]),
        "pi" => out.extend(["--thinking".to_string(), level.to_string()]),
        _ => out.extend(["-c".to_string(), format!("model_reasoning_effort=\"{level}\"")]),
    }
    out
}

/// Codex's own update check is off: an outdated Codex asks "Update now?"
/// at start, a prompt no reviewer answers, and the round sat on it until
/// the pane-settle timeout.
const CODEX_DEFAULTS: [&str; 8] =
    ["--approve-for-me", "--no-alt-screen", "--disable", "apps", "-c", "plugins.\"github@openai-curated\".enabled=false", "-c", "check_for_update_on_startup=false"];

pub fn program(cfg: &Config, agent: &str) -> String {
    cfg.agent(agent).program.map(|p| crate::paths::expand(&p).to_string_lossy().into_owned()).unwrap_or_else(|| agent.to_string())
}

/// Agent binary name for a dispatched run (embedded or remote worker): never
/// sends the control plane's expanded local path to a remote worker.
pub fn dispatched_program(cfg: &Config, agent: &str) -> String {
    match cfg.agent(agent).program {
        Some(p) if !p.is_empty() && !p.contains('/') && !p.starts_with('~') => p,
        _ => agent.to_string(),
    }
}

fn base_args(cfg: &Config, agent: &str, extra: &[String]) -> Vec<String> {
    let a = cfg.agent(agent);
    let mut args: Vec<String> = match (a.args, agent) {
        (Some(x), _) => x,
        (None, "claude") => vec!["--permission-mode".into(), "auto".into()],
        (None, "agy") => vec!["--mode".into(), "auto".into()],
        // Pi asks before nothing: its wall is in how it's started (`pi_launch`).
        (None, "pi") => Vec::new(),
        (None, _) => CODEX_DEFAULTS.iter().map(|s| s.to_string()).collect(),
    };
    args.extend(a.extra_args);
    args.extend(extra.iter().cloned());
    args
}

static CODEX_MCP: std::sync::Mutex<Option<(std::time::Instant, String, Vec<String>)>> = std::sync::Mutex::new(None);

/// Codex's MCP servers, each switched off (`-c mcp_servers."NAME".enabled=
/// false`): Codex merges `-c mcp_servers={}` with your config and plugins,
/// so an empty list switches nothing off, and your servers (a tracker, a
/// cluster) would route around the wall. Kept ten minutes.
///
/// A plugin's servers (`codex_app`, `cua_repl`) can't be switched off by
/// name: `-c mcp_servers.codex_app.enabled=false` makes a server with no
/// command, and Codex won't start ("invalid transport"). So plugins go off
/// whole (`--disable plugins`), and the servers `codex mcp list --json`
/// still lists with them off are your config's, each named. A Codex that
/// can't list that way (one without the plugins feature, or a listing that
/// failed) gets the `[mcp_servers.NAME]` tables of `~/.codex/config.toml`
/// named, and no `--disable plugins` it might refuse.
pub fn codex_mcp_off(program: &str) -> Vec<String> {
    if let Ok(g) = CODEX_MCP.lock()
        && let Some((at, p, args)) = g.as_ref()
        && p == program
        && at.elapsed() < std::time::Duration::from_secs(600)
    {
        return args.clone();
    }
    // Tests never run your Codex or read your config.
    if cfg!(test) {
        return Vec::new();
    }
    let listed = codex_mcp_listed(program, PLUGINS_OFF);
    // Only a listing is kept: a failed one (a slow wrapper, a timeout) is
    // tried again on the next launch, not trusted for ten minutes.
    let keep = listed.is_some();
    let args = mcp_off_args(listed, codex_mcp_configured);
    if keep && let Ok(mut g) = CODEX_MCP.lock() {
        *g = Some((std::time::Instant::now(), program.to_string(), args.clone()));
    }
    args
}

const PLUGINS_OFF: [&str; 2] = ["--disable", "plugins"];

/// The arguments that switch MCP off: plugins off and each listed server
/// named, when Codex listed its servers with plugins off; otherwise only
/// the servers your config defines, which Codex can always switch off.
/// `-c features.plugins=false` too, so an agent's own
/// `-c features.plugins=true` can't turn plugins (and their servers) back
/// on: `--disable` loses to it.
fn mcp_off_args(listed_without_plugins: Option<Vec<String>>, configured: impl FnOnce() -> Vec<String>) -> Vec<String> {
    match listed_without_plugins {
        Some(names) => PLUGINS_OFF.iter().map(|s| s.to_string()).chain(["-c".to_string(), "features.plugins=false".to_string()]).chain(off_args(&names)).collect(),
        None => off_args(&configured()),
    }
}

/// Codex splits a `-c` key on `.` and takes no quotes (a quoted name is a
/// new server with no command, and Codex won't start), and its server names
/// are letters, digits, `_` and `-`: only those are named.
pub(crate) fn off_args(names: &[String]) -> Vec<String> {
    names
        .iter()
        .filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .flat_map(|n| ["-c".to_string(), format!("mcp_servers.{n}.enabled=false")])
        .collect()
}

/// The folders a Codex agent may write beyond its worktree. A new session
/// takes them as `--add-dir`; a resumed one can't: Codex (0.178) wants to
/// confirm each `--add-dir` in the workspace before it resumes, can't, and
/// quits ("Cannot confirm --add-dir in the current workspace before
/// resuming"), so the pane closes and the round never starts. The same
/// folders go in as the sandbox's writable roots instead, which a resume
/// takes. Each path is a JSON string, which TOML reads as its own.
pub fn codex_dirs<'a>(resume: bool, dirs: impl IntoIterator<Item = &'a Path>) -> Vec<String> {
    let dirs: Vec<String> = dirs.into_iter().map(|d| d.display().to_string()).collect();
    if dirs.is_empty() {
        return Vec::new();
    }
    if !resume {
        return dirs.into_iter().flat_map(|d| ["--add-dir".to_string(), d]).collect();
    }
    vec!["-c".to_string(), format!("sandbox_workspace_write.writable_roots={}", json!(dirs))]
}

/// `codex [flags] mcp list --json`, by name. None when Codex fails (it
/// refuses a feature it doesn't know), times out or prints no list.
fn codex_mcp_listed(program: &str, flags: [&str; 2]) -> Option<Vec<String>> {
    let mut cmd = std::process::Command::new(program);
    cmd.args(flags).args(["mcp", "list", "--json"]).env("PATH", agent_path(&[])).stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(cmd.output());
    });
    let out = rx.recv_timeout(std::time::Duration::from_secs(10)).ok()?.ok()?;
    if !out.status.success() {
        return None;
    }
    let v: Value = serde_json::from_slice(&out.stdout).ok()?;
    Some(v.as_array()?.iter().filter_map(|s| s["name"].as_str().map(str::to_string)).collect())
}

fn codex_mcp_configured() -> Vec<String> {
    let home = std::env::var_os("CODEX_HOME").map(PathBuf::from).unwrap_or_else(|| crate::paths::home().join(".codex"));
    let text = std::fs::read_to_string(home.join("config.toml")).unwrap_or_default();
    let mut names: Vec<String> =
        text.lines().filter_map(|l| l.trim().strip_prefix("[mcp_servers.")?.strip_suffix(']').map(|n| n.split('.').next().unwrap_or(n).trim_matches('"').to_string())).collect();
    names.dedup();
    names
}

static SHELL_PATH: std::sync::Mutex<Option<(std::time::Instant, String)>> = std::sync::Mutex::new(None);

/// Your interactive shell's PATH (what a terminal of yours has: nvm, Nix,
/// pyenv and the rest that `.zshrc` adds), read with `$SHELL -ilc` and kept
/// for ten minutes. A pane only gets the login shell's, which lacks them.
pub fn shell_path() -> Option<String> {
    if let Some((at, p)) = SHELL_PATH.lock().ok()?.as_ref()
        && at.elapsed() < std::time::Duration::from_secs(600)
    {
        return Some(p.clone());
    }
    let shell = std::env::var("SHELL").ok().filter(|s| s.starts_with('/')).unwrap_or_else(|| "/bin/zsh".into());
    let home = crate::paths::home();
    let mut child = std::process::Command::new(&shell)
        .args(["-ilc", "printf 'WH_PATH=%s\\n' \"$PATH\""])
        .env_clear()
        .env("HOME", &home)
        .env("USER", std::env::var("USER").unwrap_or_default())
        .env("TERM", "dumb")
        .current_dir(&home)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let started = std::time::Instant::now();
    while child.try_wait().ok()?.is_none() {
        if started.elapsed() > std::time::Duration::from_secs(15) {
            let _ = child.kill();
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let out = child.wait_with_output().ok()?;
    let p = String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.strip_prefix("WH_PATH=")).next_back()?.trim().to_string();
    if p.is_empty() {
        return None;
    }
    if let Ok(mut c) = SHELL_PATH.lock() {
        *c = Some((std::time::Instant::now(), p.clone()));
    }
    Some(p)
}

/// The agents' PATH: the config's folders first, then your shell's (or the
/// usual places, if it can't be read), each once.
pub fn agent_path(first: &[String]) -> String {
    let rest = shell_path().unwrap_or_else(super::github::command_path);
    let mut out: Vec<String> = Vec::new();
    for d in first.iter().cloned().chain(rest.split(':').map(str::to_string)) {
        if !d.is_empty() && !out.contains(&d) {
            out.push(d);
        }
    }
    out.join(":")
}

/// The pane's program: `env` with gh signed out, your shell's PATH (the
/// config's `path` first), and Cargo's caches shared; then the agent.
/// Where every push from an agent's pane goes: nowhere.
pub const NEVER: &str = "wheelhouse-agents-never-push:///";

/// A git ignore file with yours and `.tmp/`, for the agents' git.
fn agent_gitignore() -> std::path::PathBuf {
    let p = super::cache_dir().join("agent-gitignore");
    let mine = ["~/.config/git/ignore", "~/.gitignore_global", "~/.gitignore"]
        .iter()
        .map(|f| crate::paths::expand(f))
        .find(|f| f.exists())
        .and_then(|f| std::fs::read_to_string(f).ok())
        .unwrap_or_default();
    let text = format!("{mine}\n# Wheelhouse's, never committed\n.tmp/\n");
    if std::fs::read_to_string(&p).ok().as_deref() != Some(&text) {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::write(&p, &text);
    }
    p
}

/// What the wall sets `GH_TOKEN` to: not a token, so `gh` and GitHub refuse
/// it, and `gh` never looks for yours.
pub const NO_TOKEN: &str = "wheelhouse-wall-no-token";

/// The pane's program for any agent Wheelhouse starts: `env` with the wall
/// up. No GitHub or tracker tokens, no SSH agent, `gh` signed out, and every
/// git push rewritten to fail, so an agent's mistake can't reach GitHub;
/// only the hub writes there, with what you approved. This stops mistakes,
/// not a determined agent running as you: see docs/security.md.
pub fn env_wrapper(wt: &Path, path: &[String]) -> Vec<String> {
    let mut v: Vec<String> = ["env", "-u", "LINEAR_API_KEY", "-u", "WH_LINEAR_KEY", "-u", "SSH_AUTH_SOCK"].iter().map(|s| s.to_string()).collect();
    // A token that works nowhere, rather than none: with none, `gh auth
    // token` reads yours from the Keychain and hands it out.
    v.push(format!("GH_TOKEN={NO_TOKEN}"));
    v.push(format!("GITHUB_TOKEN={NO_TOKEN}"));
    let instead = format!("url.{NEVER}.pushInsteadOf");
    let git: Vec<(String, String)> = vec![
        ("remote.origin.pushurl".into(), NEVER.into()),
        ("credential.helper".into(), String::new()),
        (instead.clone(), "https://".into()),
        (instead.clone(), "git@".into()),
        (instead, "ssh://".into()),
        ("core.excludesFile".into(), agent_gitignore().display().to_string()),
    ];
    v.push(format!("PATH={}", agent_path(path)));
    v.push(format!("GH_CONFIG_DIR={}", wt.join(".tmp/gh-empty").display()));
    v.push("GIT_TERMINAL_PROMPT=0".into());
    v.push("GIT_SSH_COMMAND=false".into());
    v.push(format!("GIT_CONFIG_COUNT={}", git.len()));
    for (i, (k, val)) in git.iter().enumerate() {
        v.push(format!("GIT_CONFIG_KEY_{i}={k}"));
        v.push(format!("GIT_CONFIG_VALUE_{i}={val}"));
    }
    v.push(format!("CARGO_HOME={}", super::cache_dir().join("cargo").display()));
    v
}

/// Environment wrapper for dispatched Fleet v2 runs: strips
/// credentials and blocks `git push` without baking control-plane-local PATH or
/// worktree paths into `argv` (the worker sets its own PATH and workspace cwd).
/// Wall environment variables applied via `Launch.env` for v2 dispatched
/// reviewers and checkers: blocks git pushes and disables
/// interactive credential prompts without wrapping `argv[0]` in `env` or
/// leaking hub-local paths.
pub fn dispatched_env() -> std::collections::BTreeMap<String, String> {
    let mut env = std::collections::BTreeMap::new();
    let instead = format!("url.{NEVER}.pushInsteadOf");
    let git: Vec<(String, String)> = vec![
        ("remote.origin.pushurl".into(), NEVER.into()),
        ("credential.helper".into(), String::new()),
        (instead.clone(), "https://".into()),
        (instead.clone(), "git@".into()),
        (instead, "ssh://".into()),
    ];
    env.insert("GH_CONFIG_DIR".into(), ".tmp/gh-empty".into());
    env.insert("GIT_TERMINAL_PROMPT".into(), "0".into());
    env.insert("GIT_SSH_COMMAND".into(), "false".into());
    env.insert("GIT_CONFIG_COUNT".into(), git.len().to_string());
    for (i, (k, val)) in git.iter().enumerate() {
        env.insert(format!("GIT_CONFIG_KEY_{i}"), k.clone());
        env.insert(format!("GIT_CONFIG_VALUE_{i}"), val.clone());
    }
    env
}

/// Workspace-relative path where `pi-wall.ts` is materialized for dispatched Pi runs.
pub const PI_WALL_INPUT_PATH: &str = ".tmp/inputs/brief/pi-wall.ts";

/// Source text of Pi's wall extension (`src/pi-wall.ts`) for input blob materialization.
pub fn pi_wall_source() -> &'static str {
    PI_WALL
}

/// Wall environment for a dispatched agent (`Launch.env`), adding `WH_PI_DENY`
/// for Pi runs.
pub fn dispatched_env_for(agent: &str, deny: &[&str]) -> std::collections::BTreeMap<String, String> {
    let mut env = dispatched_env();
    if agent == "pi" {
        env.insert("WH_PI_DENY".into(), json!(deny).to_string());
    }
    env
}

/// Wall environment for a dispatched v2 blind reviewer.
pub fn dispatched_reviewer_env(agent: &str) -> std::collections::BTreeMap<String, String> {
    dispatched_env_for(agent, &["wh review dismiss", "wh review post"])
}

/// Wall environment for a dispatched v2 checker (the publisher posts through effects).
pub fn dispatched_checker_env(agent: &str) -> std::collections::BTreeMap<String, String> {
    dispatched_env_for(agent, &["wh review dismiss", "wh review post"])
}

/// Build the argv for a dispatched v2 blind reviewer: runs in the
/// worker's prepared blind workspace with `argv[0]` as the agent name and
/// the wall applied through `Launch.env` / `Launch.unset` and CLI flags.
pub fn dispatched_reviewer(cfg: &Config, agent: &str, extra_args: &[String], effort: Option<&str>, title: &str) -> Vec<String> {
    let args = with_effort(agent, &base_args(cfg, agent, extra_args), effort);
    let mut argv = vec![dispatched_program(cfg, agent)];
    match agent {
        "claude" => {
            argv.extend(["--session-id".to_string(), uuid_v4()]);
            argv.extend(args);
            argv.push("--disallowedTools".into());
            argv.push("Bash(wh review dismiss:*)".into());
            argv.push("Bash(wh review post:*)".into());
            argv.push("--strict-mcp-config".into());
            argv.extend(["-n".to_string(), title.to_string()]);
        }
        "agy" => {
            argv.extend(args);
            argv.extend(["--settings".to_string(), json!({ "permissions": { "deny": ["command(wh review dismiss)", "command(wh review post)", "mcp(*)"] } }).to_string()]);
        }
        "pi" => {
            argv.extend(args);
            argv.extend([
                "--no-session".to_string(),
                "--no-extensions".to_string(),
                "--no-approve".to_string(),
                "--no-mcp".to_string(),
                "-e".to_string(),
                PI_WALL_INPUT_PATH.to_string(),
                "--name".to_string(),
                title.to_string(),
            ]);
        }
        _ => {
            // Codex MCP-disabling flags are appended by the worker at activation
            // time (`wire::Launch.disable_codex_mcp`) so Studio never reads its
            // own `~/.codex/config.toml` for a remote worker.
            argv.extend(args);
        }
    }
    argv
}

/// Build the argv for a dispatched v2 fresh checker: runs in its
/// own isolated workspace reading admitted drafts from `.tmp/inputs/draft/`,
/// with no cross-worktree access and no `wh review post` permission (the
/// publisher posts through effects).
pub fn dispatched_checker(cfg: &Config, repo: &str, effort: Option<&str>, title: &str) -> Vec<String> {
    let agent = cfg.checker_for(repo);
    let mut extra = Vec::new();
    if agent == "codex" {
        extra.extend(["-c".to_string(), "sandbox_workspace_write.network_access=true".to_string()]);
    }
    extra.extend(cfg.checker_extra_args_for(repo).iter().cloned());
    let args = with_effort(agent, &base_args(cfg, agent, &extra), effort);
    let mut argv = vec![dispatched_program(cfg, agent)];
    match agent {
        "claude" => {
            argv.extend(["--session-id".to_string(), uuid_v4()]);
            argv.extend(args);
            argv.push("--allowedTools".into());
            argv.push("Bash(wh review preview:*)".into());
            argv.push("--disallowedTools".into());
            argv.push("Bash(wh review dismiss:*)".into());
            argv.push("Bash(wh review post:*)".into());
            argv.push("--strict-mcp-config".into());
            argv.extend(["-n".to_string(), title.to_string()]);
        }
        "agy" => {
            argv.extend(args);
            argv.extend([
                "--settings".to_string(),
                json!({ "permissions": { "allow": ["command(wh review preview)"], "deny": ["command(wh review dismiss)", "command(wh review post)", "mcp(*)"] } }).to_string(),
            ]);
        }
        "pi" => {
            argv.extend(args);
            argv.extend([
                "--no-session".to_string(),
                "--no-extensions".to_string(),
                "--no-approve".to_string(),
                "--no-mcp".to_string(),
                "-e".to_string(),
                PI_WALL_INPUT_PATH.to_string(),
                "--name".to_string(),
                title.to_string(),
            ]);
        }
        _ => {
            // Codex MCP-disabling flags are appended by the worker at activation
            // time (`wire::Launch.disable_codex_mcp`).
            argv.extend(args);
        }
    }
    argv
}

/// Antigravity's `--settings` for a session Wheelhouse starts in
/// `worktree`: its `permissions`, and the worktree trusted. agy asks
/// whether to trust each folder it hasn't been told to (an exact path, not
/// a parent's), and that question would hold a fresh worktree's pane; a
/// session's settings are never saved, so your own trusted list stays as
/// it is. The path as given and as the system resolves it, since agy
/// compares the folder it runs in.
pub fn agy_settings(worktree: &Path, permissions: Value) -> String {
    let mut trusted = vec![worktree.display().to_string()];
    if let Ok(real) = std::fs::canonicalize(worktree) {
        let real = real.display().to_string();
        if !trusted.contains(&real) {
            trusted.push(real);
        }
    }
    json!({ "trustedWorkspaces": trusted, "permissions": permissions }).to_string()
}

/// What starts an agent, and the session it will have (Claude Code's is
/// chosen up front; Codex's is found after it starts).
pub struct Launch {
    pub argv: Vec<String>,
    pub session: Option<String>,
}

pub struct ReviewerLaunch<'a> {
    pub agent: &'a str,
    pub extra_args: &'a [String],
    pub resume: Option<&'a str>,
    pub worktree: &'a Path,
    /// Writable folders: git's worktree metadata.
    pub dirs: &'a [PathBuf],
    pub caches: &'a [PathBuf],
    pub effort: Option<&'a str>,
    pub title: &'a str,
}

pub fn reviewer(cfg: &Config, l: &ReviewerLaunch) -> Launch {
    let args = with_effort(l.agent, &base_args(cfg, l.agent, l.extra_args), l.effort);
    let mut argv = env_wrapper(l.worktree, &cfg.path_dirs);
    if l.agent == "pi" {
        // Pi takes no folders: it reads and writes wherever you can. No
        // MCP: a reviewer reads the PR, and a tracker's or a cluster's tools
        // would route around the wall.
        return pi_launch(argv, program(cfg, l.agent), args, l.worktree, l.resume, &[], false, l.title);
    }
    argv.push(program(cfg, l.agent));
    if l.agent == "claude" {
        let session = l.resume.map(str::to_string).unwrap_or_else(uuid_v4);
        argv.extend([if l.resume.is_some() { "--resume" } else { "--session-id" }.to_string(), session.clone()]);
        argv.extend(args);
        for d in l.dirs {
            argv.extend(["--add-dir".to_string(), d.display().to_string()]);
        }
        // Caches go through settings, not --add-dir: Claude Code asks to
        // trust every untrusted --add-dir folder, and that prompt would hold
        // the pane.
        let caches: Vec<String> = l.caches.iter().map(|c| c.display().to_string()).collect();
        if !caches.is_empty() {
            argv.extend(["--settings".to_string(), json!({ "permissions": { "additionalDirectories": caches } }).to_string()]);
        }
        // No MCP servers: a reviewer reads the PR, and a tracker's or a
        // cluster's tools would route around the wall.
        argv.push("--strict-mcp-config".into());
        argv.extend(["-n".to_string(), l.title.to_string()]);
        Launch { argv, session: Some(session) }
    } else if l.agent == "agy" {
        if let Some(id) = l.resume {
            argv.extend(["--conversation".to_string(), id.to_string()]);
        }
        argv.extend(args);
        for d in l.dirs.iter().chain(l.caches) {
            argv.extend(["--add-dir".to_string(), d.display().to_string()]);
        }
        argv.extend(["--settings".to_string(), agy_settings(l.worktree, json!({ "deny": ["mcp(*)"] }))]);
        Launch { argv, session: l.resume.map(str::to_string) }
    } else {
        if let Some(t) = l.resume {
            argv.extend(["resume".to_string(), t.to_string()]);
        }
        argv.extend(args);
        argv.extend(codex_mcp_off(&program(cfg, l.agent)));
        argv.extend(codex_dirs(l.resume.is_some(), l.dirs.iter().chain(l.caches).map(PathBuf::as_path)));
        argv.extend(["-C".to_string(), l.worktree.display().to_string()]);
        Launch { argv, session: l.resume.map(str::to_string) }
    }
}

/// The checker: always a fresh session, allowed to preview (and in auto
/// mode, post) through `wh`, never to dismiss.
pub fn checker(cfg: &Config, repo: &str, worktree: &Path, others: &[PathBuf], effort: Option<&str>, auto: bool, title: &str) -> Launch {
    let agent = cfg.checker_for(repo);
    let mut extra = Vec::new();
    if agent == "codex" {
        // The sandbox needs the network to reach the hub's socket.
        extra.extend(["-c".to_string(), "sandbox_workspace_write.network_access=true".to_string()]);
    }
    extra.extend(cfg.checker_extra_args_for(repo).iter().cloned());
    let args = with_effort(agent, &base_args(cfg, agent, &extra), effort);
    let mut argv = env_wrapper(worktree, &cfg.path_dirs);
    if agent == "pi" {
        // Pi asks before nothing: preview runs, dismiss never, post only on auto.
        let deny: &[&str] = if auto { &["wh review dismiss"] } else { &["wh review dismiss", "wh review post"] };
        return pi_launch(argv, program(cfg, agent), args, worktree, None, deny, false, title);
    }
    argv.push(program(cfg, agent));
    if agent == "claude" {
        let session = uuid_v4();
        argv.extend(["--session-id".to_string(), session.clone()]);
        argv.extend(args);
        for d in others {
            argv.extend(["--add-dir".to_string(), d.display().to_string()]);
        }
        argv.push("--allowedTools".into());
        argv.push("Bash(wh review preview:*)".into());
        if auto {
            argv.push("Bash(wh review post:*)".into());
        }
        argv.push("--disallowedTools".into());
        argv.push("Bash(wh review dismiss:*)".into());
        if !auto {
            argv.push("Bash(wh review post:*)".into());
        }
        argv.push("--strict-mcp-config".into());
        argv.extend(["-n".to_string(), title.to_string()]);
        Launch { argv, session: Some(session) }
    } else if agent == "agy" {
        argv.extend(args);
        for d in others {
            argv.extend(["--add-dir".to_string(), d.display().to_string()]);
        }
        // Whole-word prefixes: agy takes no glob in `command(…)`.
        let mut allow = vec!["command(wh review preview)"];
        let mut deny = vec!["command(wh review dismiss)", "mcp(*)"];
        if auto {
            allow.push("command(wh review post)");
        } else {
            deny.push("command(wh review post)");
        }
        argv.extend(["--settings".to_string(), agy_settings(worktree, json!({ "allow": allow, "deny": deny }))]);
        Launch { argv, session: None }
    } else {
        argv.extend(args);
        argv.extend(codex_mcp_off(&program(cfg, agent)));
        for d in others {
            argv.extend(["--add-dir".to_string(), d.display().to_string()]);
        }
        argv.extend(["-C".to_string(), worktree.display().to_string()]);
        Launch { argv, session: None }
    }
}

/// Pi's wall (src/pi-wall.ts): refuses the commands in `WH_PI_DENY`.
const PI_WALL: &str = include_str!("../pi-wall.ts");

/// Where Pi's wall is, written there now when it isn't this `wh`'s. Pi
/// won't start with an extension it can't load, so a wall that's missing
/// stops the pane rather than leaving it open.
pub fn pi_wall() -> PathBuf {
    let p = super::data_dir().join("pi-wall.ts");
    if !cfg!(test) && std::fs::read_to_string(&p).ok().as_deref() != Some(PI_WALL) {
        let _ = super::write_atomic(&p, PI_WALL);
    }
    p
}

/// Pi's record hooks for Review's and Build's panes: Wheelhouse's own copy,
/// never the one in Pi's folder (a hand-edited one that won't load would
/// stop every pane, since Pi won't start without an `-e` extension).
fn pi_hooks() -> Option<PathBuf> {
    if cfg!(test) || !crate::hooks::pi_installed() {
        return None;
    }
    let text = crate::hooks::pi_extension_text().ok()?;
    let p = super::data_dir().join("pi-hooks.ts");
    if std::fs::read_to_string(&p).ok().as_deref() != Some(text.as_str()) {
        super::write_atomic(&p, &text).ok()?;
    }
    Some(p)
}

/// Pi behind the wall, in worktree `wt`, after `env` and its settings
/// (`argv`): a session chosen up front (or `resume`d by its id) and kept
/// where Wheelhouse reads it, no extensions but Wheelhouse's (yours and a
/// PR's own `.pi/` could route around the wall), no MCP servers unless
/// `mcp`, and the commands in `deny` refused.
#[allow(clippy::too_many_arguments)]
pub fn pi_launch(mut argv: Vec<String>, program: String, args: Vec<String>, wt: &Path, resume: Option<&str>, deny: &[&str], mcp: bool, title: &str) -> Launch {
    let session = resume.map(str::to_string).unwrap_or_else(uuid_v4);
    argv.push(format!("WH_PI_DENY={}", json!(deny)));
    argv.push(program);
    // `--session-id`: this folder's session with that id, made if it's new.
    // `--session-dir` beats `PI_CODING_AGENT_SESSION_DIR` and any
    // `sessionDir` setting, a PR's own `.pi/settings.json` included (Pi
    // reads that one before it decides trust).
    argv.extend(["--session-id".to_string(), session.clone()]);
    argv.extend(["--session-dir".to_string(), pi_project(&pi_sessions_root(), wt).display().to_string()]);
    argv.extend(args);
    argv.extend(["--no-extensions".to_string(), "--no-approve".to_string()]);
    // Pi's MCP is a built-in extension: `--no-extensions` takes it too.
    if mcp {
        argv.extend(["-e".to_string(), "builtin:mcp".to_string()]);
    } else {
        argv.push("--no-mcp".into());
    }
    // Wheelhouse's own: the record's hooks (when installed), then the wall,
    // last, so it sees each command as it will run.
    if let Some(h) = pi_hooks() {
        argv.extend(["-e".to_string(), h.display().to_string()]);
    }
    argv.extend(["-e".to_string(), pi_wall().display().to_string()]);
    argv.extend(["--name".to_string(), title.to_string()]);
    Launch { argv, session: Some(session) }
}

// ---- What the agents' logs say ----

/// Claude Code's folder for a working directory's sessions.
pub fn claude_project(cwd: &Path) -> PathBuf {
    let s: String = cwd.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    crate::paths::home().join(".claude/projects").join(s)
}

/// Where Pi keeps its sessions: `sessions` in its folder.
pub fn pi_sessions_root() -> PathBuf {
    crate::hooks::pi_agent_dir().join("sessions")
}

/// Pi's folder for the sessions in `cwd`, under `root`: the path without
/// its first `/`, each `/`, `\` and `:` a `-`, between `--` and `--`
/// (`/Users/you/git/api` → `--Users-you-git-api--`).
pub fn pi_project(root: &Path, cwd: &Path) -> PathBuf {
    let s = cwd.to_string_lossy();
    let s: String = s.strip_prefix('/').unwrap_or(&s).chars().map(|c| if matches!(c, '/' | '\\' | ':') { '-' } else { c }).collect();
    root.join(format!("--{s}--"))
}

/// A Pi session file's id: `<when>_<id>.jsonl`.
pub fn pi_session_id(file: &Path) -> Option<&str> {
    let name = file.file_name()?.to_str()?.strip_suffix(".jsonl")?;
    name.split_once('_').map(|(_, id)| id).filter(|id| !id.is_empty())
}

/// The file of Pi session `id`: in `cwd`'s folder, else in any folder (a
/// session resumed from another folder stays in its first), else in a
/// folder you told Pi to keep sessions in, where they lie flat.
pub fn pi_transcript(root: &Path, cwd: &Path, id: &str) -> Option<PathBuf> {
    pi_transcript_in(root, &pi_session_dirs(cwd), cwd, id)
}

fn pi_transcript_in(root: &Path, flat: &[PathBuf], cwd: &Path, id: &str) -> Option<PathBuf> {
    let in_dir = |d: &Path| std::fs::read_dir(d).ok()?.filter_map(Result::ok).map(|e| e.path()).find(|p| pi_session_id(p) == Some(id) && p.is_file());
    in_dir(&pi_project(root, cwd)).or_else(|| std::fs::read_dir(root).ok()?.filter_map(Result::ok).find_map(|e| in_dir(&e.path()))).or_else(|| flat.iter().find_map(|d| in_dir(d)))
}

/// The folders you told Pi to keep sessions in, for `cwd`:
/// `PI_CODING_AGENT_SESSION_DIR`, then `sessionDir` in Pi's settings (a
/// relative one is from the folder Pi ran in).
pub fn pi_session_dirs(cwd: &Path) -> Vec<PathBuf> {
    let setting = std::fs::read_to_string(crate::hooks::pi_agent_dir().join("settings.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v["sessionDir"].as_str().map(str::to_string));
    std::env::var("PI_CODING_AGENT_SESSION_DIR")
        .ok()
        .into_iter()
        .chain(setting)
        .filter(|d| !d.trim().is_empty())
        .map(|d| {
            let p = crate::paths::expand(&d);
            if p.is_absolute() { p } else { cwd.join(p) }
        })
        .collect()
}

/// A model's name for people, from the id Pi called it by, whichever
/// provider's, perhaps with a router's prefix (`anthropic/claude-opus-5-5`).
pub fn pi_model_name(id: &str) -> String {
    let id = id.rsplit('/').next().unwrap_or(id);
    if let Some(name) = claude_model_name(id) {
        return name;
    }
    if id.starts_with("gpt-") || (id.starts_with('o') && id[1..].starts_with(|c: char| c.is_ascii_digit())) {
        return crate::usage::codex_model_name(id);
    }
    if id.starts_with("gemini-") {
        return agy_model_name(id).0;
    }
    id.to_string()
}

/// What a Pi session's file says: the model it last called, the thinking
/// level it last ran at, and the tokens it spent.
#[derive(Debug, Default, PartialEq)]
pub struct PiRead {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub tokens: [i64; 4],
}

pub fn pi_read(file: &Path) -> PiRead {
    let mut r = PiRead::default();
    let Ok(f) = std::fs::File::open(file) else { return r };
    // A fork or clone starts with its parent's messages: not its tokens.
    let mut began: Option<String> = None;
    for line in std::io::BufReader::new(f).lines().map_while(Result::ok) {
        if line.len() > 16 << 20 {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        match v["type"].as_str() {
            Some("session") if v["parentSession"].as_str().is_some_and(|p| !p.is_empty()) => began = v["timestamp"].as_str().map(str::to_string),
            Some("model_change") => r.model = v["modelId"].as_str().map(pi_model_name),
            Some("thinking_level_change") => r.effort = v["thinkingLevel"].as_str().map(str::to_string),
            _ => {
                let Some((u, model)) = pi_usage(&v) else { continue };
                if v["type"] == "message"
                    && v["message"]["role"] == "assistant"
                    && let Some(id) = model
                {
                    r.model = Some(pi_model_name(id));
                }
                let copied = match (began.as_deref(), v["timestamp"].as_str()) {
                    (Some(b), Some(at)) => crate::time::parse(at).zip(crate::time::parse(b)).is_some_and(|(a, b)| a < b),
                    _ => false,
                };
                if !copied {
                    add(&mut r.tokens, u);
                }
            }
        }
    }
    r
}

/// The tokens a Pi session entry spent (`[input, cache_read, cache_write,
/// output]`) and the model it names, if any: an assistant message's, a
/// tool's that called a model, a `usage` entry's (cache warming), a
/// compaction's or a branch summary's. All count in Pi's own totals.
pub fn pi_usage(v: &Value) -> Option<([i64; 4], Option<&str>)> {
    let (u, model) = match v["type"].as_str()? {
        "message" => (&v["message"]["usage"], v["message"]["model"].as_str()),
        _ => (&v["usage"], v["model"].as_str()),
    };
    if !u.is_object() {
        return None;
    }
    let n = |k: &str| u[k].as_i64().or_else(|| u[k].as_str().and_then(|s| s.parse().ok())).unwrap_or(0).clamp(0, 100_000_000);
    let t = [n("input"), n("cacheRead"), n("cacheWrite"), n("output")];
    t.iter().any(|x| *x > 0).then_some((t, model.filter(|m| !m.is_empty())))
}

/// A Pi session's file, by its folder and id.
fn pi_last(cwd: &Path, session: &str) -> PiRead {
    pi_transcript(&pi_sessions_root(), cwd, session).map(|f| pi_read(&f)).unwrap_or_default()
}

/// `claude-opus-5-5` → `Opus 5.5`; `claude-sonnet-4-5-20250929` → `Sonnet 4.5`.
pub fn claude_model_name(id: &str) -> Option<String> {
    let mut parts = id.strip_prefix("claude-")?.split('-');
    let family = parts.next()?;
    let mut f = family.chars();
    let family = f.next()?.to_uppercase().chain(f).collect::<String>();
    let nums: Vec<&str> = parts.take_while(|p| (1..=2).contains(&p.len()) && p.chars().all(|c| c.is_ascii_digit())).collect();
    Some(if nums.is_empty() { family } else { format!("{family} {}", nums.join(".")) })
}

/// The last model and effort a Claude Code session ran with.
fn claude_last(cwd: &Path, session: &str) -> (Option<String>, Option<String>) {
    let Ok(f) = std::fs::File::open(claude_project(cwd).join(format!("{session}.jsonl"))) else { return (None, None) };
    let (mut model, mut effort) = (None, None);
    for line in std::io::BufReader::new(f).lines().map_while(Result::ok) {
        if !line.contains("\"assistant\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        if v["type"] != "assistant" {
            continue;
        }
        if let Some(m) = v["message"]["model"].as_str().filter(|m| m.starts_with("claude-")) {
            model = Some(m.to_string());
        }
        if let Some(e) = v["effort"].as_str() {
            effort = Some(e.to_string());
        }
    }
    (model, effort)
}

fn codex_db() -> Option<PathBuf> {
    let dir = crate::paths::home().join(".codex");
    let mut dbs: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(&dir)
        .ok()?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("state_") && n.ends_with(".sqlite")))
        .filter_map(|p| Some((p.metadata().ok()?.modified().ok()?, p)))
        .collect();
    dbs.sort();
    dbs.pop().map(|(_, p)| p)
}

pub fn codex_conn() -> Option<rusqlite::Connection> {
    let db = codex_db()?;
    let ro = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI;
    rusqlite::Connection::open_with_flags(&db, ro).ok().filter(|c| c.query_row("select 1 from threads limit 1", [], |_| Ok(())).is_ok()).or_else(|| {
        // No -shm when Codex isn't running: read it as an immutable file.
        rusqlite::Connection::open_with_flags(format!("file:{}?immutable=1", db.display()), ro).ok()
    })
}

/// The Codex thread started in `cwd` since `since` (seconds), skipping subagents.
pub fn codex_thread(cwd: &Path, since: i64) -> Option<String> {
    let c = codex_conn()?;
    c.query_row(
        "select id from threads where cwd = ?1 and created_at >= ?2 and archived = 0 and source not like '{%' order by created_at desc limit 1",
        rusqlite::params![cwd.to_string_lossy(), since],
        |r| r.get::<_, String>(0),
    )
    .ok()
}

fn codex_model(thread: &str) -> Option<String> {
    let c = codex_conn()?;
    c.query_row("select model from threads where id = ?1", [thread], |r| r.get::<_, Option<String>>(0)).ok().flatten()
}

/// Antigravity CLI's own folder: `conversations/<id>.db` and `brain/<id>/`.
pub fn agy_home() -> PathBuf {
    crate::paths::home().join(".gemini/antigravity-cli")
}

/// Antigravity CLI's transcript for a conversation, under `root`.
pub fn agy_transcript(root: &Path, session: &str) -> PathBuf {
    root.join("brain").join(session).join(".system_generated/logs/transcript.jsonl")
}

/// One Antigravity conversation, from its database and transcript.
#[derive(Debug, Clone, PartialEq)]
pub struct AgyConversation {
    pub id: String,
    pub created: i64,
    pub updated: i64,
    /// The conversation that spawned it, for a subagent: its first step is
    /// a message from its caller, `sender=<id>`.
    pub parent: Option<String>,
}

fn epoch_of(t: std::io::Result<std::time::SystemTime>) -> Option<i64> {
    Some(t.ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64)
}

/// `file://` plus the path, percent-encoded as Antigravity writes it.
fn file_uri(cwd: &Path) -> Vec<u8> {
    let mut out = b"file://".to_vec();
    for &b in cwd.to_string_lossy().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            out.push(b);
        } else {
            out.extend(format!("%{b:02X}").bytes());
        }
    }
    out
}

/// Every string a conversation's metadata (protobuf) holds that starts
/// `file://`, whole: each a field's bytes, as its length (just before it)
/// says, so `/w/pr-7` is never `/w/pr-70`. Read once per change of its
/// database; then a folder is looked up, not searched for.
fn file_strings(blob: &[u8]) -> std::collections::HashSet<Vec<u8>> {
    const AT: &[u8] = b"file://";
    let mut out = std::collections::HashSet::new();
    let mut i = 0;
    while let Some(k) = blob.get(i..).and_then(|rest| rest.windows(AT.len()).position(|w| w == AT)) {
        let start = i + k;
        // A length is a varint of 1 to 3 bytes ending just before: its last
        // byte under 0x80, the others over, and spelled shortest.
        for n in 1..=3usize.min(start) {
            let len = &blob[start - n..start];
            let (last, rest) = len.split_last().expect("n >= 1");
            if *last >= 0x80 || rest.iter().any(|b| *b < 0x80) || (n > 1 && *last == 0) {
                continue;
            }
            let v = len.iter().rev().fold(0usize, |a, b| (a << 7) | usize::from(b & 0x7f));
            if let Some(s) = blob.get(start..start.saturating_add(v)) {
                out.insert(s.to_vec());
            }
        }
        i = start + 1;
    }
    out
}

fn agy_workspace_blob(db: &Path) -> Option<Vec<u8>> {
    let ro = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI;
    let q = |c: rusqlite::Connection| {
        let _ = c.busy_timeout(std::time::Duration::from_millis(50));
        c.query_row("select data from trajectory_metadata_blob limit 1", [], |r| r.get::<_, Vec<u8>>(0)).ok()
    };
    rusqlite::Connection::open_with_flags(db, ro)
        .ok()
        .and_then(q)
        .or_else(|| rusqlite::Connection::open_with_flags(format!("file:{}?immutable=1", db.display()), ro).ok().and_then(q))
}

fn read_proto_varint(data: &[u8], i: &mut usize) -> Option<u64> {
    let mut out = 0u64;
    let mut shift = 0u32;
    while *i < data.len() {
        let b = data[*i];
        *i += 1;
        if shift >= 64 {
            return None;
        }
        out |= u64::from(b & 0x7f) << shift;
        if b < 0x80 {
            return Some(out);
        }
        shift += 7;
    }
    None
}

fn looks_like_agy_conv_id(s: &str) -> bool {
    !s.is_empty() && !s.contains("://") && !s.contains(['/', '\\', ' ', '\t', '\n', '\r'])
}

/// Extract a subagent's parent or root conversation ID from an Antigravity
/// `trajectory_metadata_blob` (protobuf field 5 = parent conversation ID,
/// field 6 = root conversation ID). Returns `None` for root conversations
/// (no field 5, and field 6 equals `conversation_id`).
pub(crate) fn agy_blob_parent(blob: &[u8], conversation_id: &str) -> Option<String> {
    let mut i = 0usize;
    let mut parent: Option<String> = None;
    let mut root: Option<String> = None;
    while i < blob.len() {
        let tag = read_proto_varint(blob, &mut i)?;
        let field = tag >> 3;
        let wire = tag & 7;
        match wire {
            0 => {
                read_proto_varint(blob, &mut i)?;
            }
            1 => {
                i = i.checked_add(8)?;
                if i > blob.len() {
                    return None;
                }
            }
            2 => {
                let len = usize::try_from(read_proto_varint(blob, &mut i)?).ok()?;
                let end = i.checked_add(len)?;
                let bytes = blob.get(i..end)?;
                i = end;
                if (field == 5 || field == 6)
                    && let Ok(s) = std::str::from_utf8(bytes)
                {
                    let s = s.trim();
                    if looks_like_agy_conv_id(s) {
                        if field == 5 {
                            parent = Some(s.to_string());
                        } else {
                            root = Some(s.to_string());
                        }
                    }
                }
            }
            5 => {
                i = i.checked_add(4)?;
                if i > blob.len() {
                    return None;
                }
            }
            _ => break,
        }
    }
    if let Some(p) = parent
        && p != conversation_id
    {
        return Some(p);
    }
    if let Some(r) = root
        && r != conversation_id
    {
        return Some(r);
    }
    None
}

/// The parent or root conversation ID of an Antigravity subagent from its
/// conversation database (`conversations/<id>.db`), if it is not a root
/// conversation.
pub(crate) fn agy_db_parent(db: &Path, conversation_id: &str) -> Option<String> {
    if !db.is_file() {
        return None;
    }
    let blob = agy_workspace_blob(db)?;
    agy_blob_parent(&blob, conversation_id)
}

/// The caller of a subagent conversation, from leading `SYSTEM_MESSAGE` steps
/// of its transcript file (before any `USER_INPUT` or `PLANNER_RESPONSE`).
pub(crate) fn agy_parent_of_file(path: &Path) -> Option<String> {
    let f = std::fs::File::open(path).ok()?;
    let mut reader = std::io::BufReader::new(f.take(2 << 20));
    let mut line = String::new();
    for _ in 0..10 {
        line.clear();
        if reader.read_line(&mut line).ok()? == 0 {
            break;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        match v["type"].as_str() {
            Some("SYSTEM_MESSAGE") => {
                if let Some(c) = v["content"].as_str()
                    && let Some(at) = c.find("[Message] ")
                    && let Some(sender) = c[at..].split_whitespace().find_map(|w| w.strip_prefix("sender="))
                    && !sender.is_empty()
                    && !sender.contains('/')
                {
                    return Some(sender.to_string());
                }
            }
            Some("USER_INPUT" | "PLANNER_RESPONSE") => break,
            _ => {}
        }
    }
    None
}

/// The caller of a subagent conversation, from its first transcript step.
fn agy_parent(root: &Path, id: &str) -> Option<String> {
    agy_parent_of_file(&agy_transcript(root, id))
}

type AgyParentStamp = (Option<std::time::SystemTime>, u64, Option<String>);

fn agy_parent_cache() -> &'static std::sync::Mutex<std::collections::HashMap<PathBuf, AgyParentStamp>> {
    static C: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<PathBuf, AgyParentStamp>>> = std::sync::OnceLock::new();
    C.get_or_init(Default::default)
}

/// Created and updated epochs for an Antigravity conversation, preferring its
/// `.db` (plus `-wal`) timestamps and falling back to its transcript metadata.
fn agy_conversation_times(root: &Path, id: &str, transcript_meta: &std::fs::Metadata) -> (i64, i64) {
    let db = root.join("conversations").join(format!("{id}.db"));
    if let Ok(meta) = std::fs::metadata(&db) {
        let wal = std::fs::metadata(db.with_extension("db-wal")).ok().and_then(|m| epoch_of(m.modified()));
        let updated = epoch_of(meta.modified()).max(wal).unwrap_or(0);
        let created = epoch_of(meta.created()).unwrap_or(updated);
        return (created, updated);
    }
    let updated = epoch_of(transcript_meta.modified()).unwrap_or(0);
    let created = epoch_of(transcript_meta.created()).unwrap_or(updated);
    (created, updated)
}

/// Cross-folder parent -> children index across all Antigravity transcripts under
/// `root/brain`, reading only line 1 of each transcript and caching by `(mtime, len)`.
pub fn agy_children_index(root: &Path) -> std::collections::HashMap<String, Vec<AgyConversation>> {
    let brain = root.join("brain");
    let mut by_parent: std::collections::HashMap<String, Vec<AgyConversation>> = std::collections::HashMap::new();
    let mut listed = std::collections::HashSet::new();
    let cache = agy_parent_cache();
    for e in std::fs::read_dir(&brain).into_iter().flatten().flatten() {
        let p = e.path();
        if !p.is_dir() {
            continue;
        }
        let Some(id) = p.file_name().and_then(|n| n.to_str()).filter(|n| !n.starts_with('.')).map(str::to_string) else { continue };
        let tpath = agy_transcript(root, &id);
        let Ok(tmeta) = std::fs::metadata(&tpath) else { continue };
        listed.insert(tpath.clone());
        let (mtime, len) = (tmeta.modified().ok(), tmeta.len());
        let cached = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&tpath).filter(|(m, l, _)| *m == mtime && *l == len).map(|(_, _, p)| p.clone());
        let parent = match cached {
            Some(p) => p,
            None => {
                let p = agy_parent_of_file(&tpath);
                cache.lock().unwrap_or_else(|e| e.into_inner()).insert(tpath, (mtime, len, p.clone()));
                p
            }
        };
        if let Some(parent_id) = parent {
            let (created, updated) = agy_conversation_times(root, &id, &tmeta);
            by_parent.entry(parent_id.clone()).or_default().push(AgyConversation { id, created, updated, parent: Some(parent_id) });
        }
    }
    cache.lock().unwrap_or_else(|e| e.into_inner()).retain(|k, _| !k.starts_with(&brain) || listed.contains(k));
    for kids in by_parent.values_mut() {
        kids.sort_by_key(|c| c.created);
    }
    by_parent
}

/// What a conversation's files said while they're unchanged: its metadata
/// (the folder it's in) and its caller. Reading them opens a database
/// each, and Recap asks for every docket's conversations, so they're read
/// again only when the database (or its WAL) changes.
#[derive(Clone)]
struct AgySeen {
    stamp: AgyStamp,
    /// The folders it names (`file_strings`).
    folders: std::collections::HashSet<Vec<u8>>,
    /// Its caller, once its transcript has been read (one that wasn't
    /// written yet is read again next time).
    parent: Option<Option<String>>,
}

/// A conversation database's and its WAL's modified time and length.
type AgyStamp = (Option<std::time::SystemTime>, u64, Option<std::time::SystemTime>, u64);

fn agy_seen() -> &'static std::sync::Mutex<std::collections::HashMap<PathBuf, AgySeen>> {
    static C: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<PathBuf, AgySeen>>> = std::sync::OnceLock::new();
    C.get_or_init(Default::default)
}

/// The caller of a conversation, and whether its transcript was there to say.
fn agy_parent_read(root: &Path, id: &str) -> (Option<String>, bool) {
    (agy_parent(root, id), agy_transcript(root, id).is_file())
}

/// Antigravity conversations in `cwd` that moved from `since` (seconds)
/// on, subagents too, oldest first.
pub fn agy_conversations(root: &Path, cwd: &Path, since: i64) -> Vec<AgyConversation> {
    let uri = file_uri(cwd);
    let dir = root.join("conversations");
    let mut out = Vec::new();
    let mut listed = std::collections::HashSet::new();
    let seen = agy_seen();
    for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.extension().is_none_or(|x| x != "db") {
            continue;
        }
        let Some(id) = p.file_stem().and_then(|s| s.to_str()).map(str::to_string) else { continue };
        listed.insert(p.clone());
        let meta = e.metadata().ok();
        let wal_meta = std::fs::metadata(p.with_extension("db-wal")).ok();
        let wal = wal_meta.as_ref().and_then(|m| epoch_of(m.modified()));
        let updated = meta.as_ref().and_then(|m| epoch_of(m.modified())).max(wal).unwrap_or(0);
        if updated < since {
            continue;
        }
        let stamp: AgyStamp = (
            meta.as_ref().and_then(|m| m.modified().ok()),
            meta.as_ref().map_or(0, |m| m.len()),
            wal_meta.as_ref().and_then(|m| m.modified().ok()),
            wal_meta.as_ref().map_or(0, |m| m.len()),
        );
        // Read again only when it changed; looked at under the lock, never
        // copied out (a recap asks for hundreds of folders).
        let known = seen.lock().unwrap_or_else(|e| e.into_inner()).get(&p).filter(|s| s.stamp == stamp).map(|s| (s.folders.contains(&uri), s.parent.clone()));
        let (here, parent) = match known {
            Some(k) => k,
            // One that can't be read now isn't remembered: it's tried again.
            None => match agy_workspace_blob(&p) {
                Some(blob) => {
                    let folders = file_strings(&blob);
                    let here = folders.contains(&uri);
                    seen.lock().unwrap_or_else(|e| e.into_inner()).insert(p.clone(), AgySeen { stamp, folders, parent: None });
                    (here, None)
                }
                None => continue,
            },
        };
        if !here {
            continue;
        }
        let parent = match parent {
            Some(parent) => parent,
            None => {
                let (parent, read) = agy_parent_read(root, &id);
                if read && let Some(s) = seen.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&p).filter(|s| s.stamp == stamp) {
                    s.parent = Some(parent.clone());
                }
                parent
            }
        };
        let created = meta.as_ref().and_then(|m| epoch_of(m.created())).unwrap_or(updated);
        out.push(AgyConversation { parent, id, created, updated });
    }
    // Forget the ones that are gone from this folder.
    seen.lock().unwrap_or_else(|e| e.into_inner()).retain(|k, _| !k.starts_with(&dir) || listed.contains(k));
    out.sort_by_key(|c| c.created);
    out
}

/// The Antigravity conversation started in `cwd` since `since` (seconds),
/// skipping subagents. An interactive agy starts its conversation with its
/// first prompt, so look after the prompt goes in.
pub fn agy_conversation(cwd: &Path, since: i64) -> Option<String> {
    agy_conversations(&agy_home(), cwd, since).into_iter().rev().find(|c| c.parent.is_none() && c.created >= since).map(|c| c.id)
}

/// What an Antigravity transcript says: model and effort last run with,
/// tokens (`[input, cache_read, cache_write, output]`), last words, when it
/// began and last moved, whether its last step finished or stopped, the
/// subagents it invoked (`Prompt` -> (`Role`, `TypeName`)), and any
/// `send_message` calls (`Recipient` -> `Message`).
#[derive(Debug, Default)]
pub struct AgyRead {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub tokens: [i64; 4],
    pub words: Option<String>,
    pub first: Option<String>,
    pub last: Option<String>,
    pub finished: bool,
    pub stopped: bool,
    pub invoked: Vec<(String, Option<String>, Option<String>)>,
    pub sent_messages: Vec<(String, String)>,
}

pub fn agy_read(root: &Path, session: &str) -> AgyRead {
    let mut r = AgyRead::default();
    let Ok(f) = std::fs::File::open(agy_transcript(root, session)) else { return r };
    let n = |v: &Value| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())).unwrap_or(0);
    // Tool arguments are JSON-encoded strings: `"\"Reply with pong.\""`.
    let arg = |v: &Value| v.as_str().map(|s| serde_json::from_str::<String>(s).unwrap_or_else(|_| s.to_string()));
    for line in std::io::BufReader::new(f).lines().map_while(Result::ok) {
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        if let Some(at) = v["created_at"].as_str() {
            r.first.get_or_insert_with(|| at.to_string());
            r.last = Some(at.to_string());
        }
        if v["type"] != "PLANNER_RESPONSE" {
            r.finished = false;
            r.stopped = false;
            continue;
        }
        if let Some(m) = v["model"].as_str().filter(|m| !m.is_empty()) {
            let (pretty, eff) = agy_model_name(m);
            r.model = Some(pretty);
            if eff.is_some() {
                r.effort = eff;
            }
        }
        for (i, k) in ["input_tokens", "cache_read_tokens", "cache_write_tokens", "output_tokens"].iter().enumerate() {
            r.tokens[i] += n(&v[k]);
        }
        if let Some(t) = v["content"].as_str().or_else(|| v["response"].as_str()).filter(|t| !t.trim().is_empty()) {
            r.words = Some(t.to_string());
        }
        let calls = v["tool_calls"].as_array().map(Vec::as_slice).unwrap_or_default();
        for c in calls {
            match c["name"].as_str() {
                Some("invoke_subagent") => {
                    if let Some(p) = arg(&c["args"]["Prompt"]) {
                        r.invoked.push((p, arg(&c["args"]["Role"]), arg(&c["args"]["TypeName"])));
                    }
                }
                Some("send_message") => {
                    if let (Some(to), Some(msg)) = (arg(&c["args"]["Recipient"]), arg(&c["args"]["Message"]))
                        && !msg.trim().is_empty()
                    {
                        r.sent_messages.push((to, msg));
                    }
                }
                _ => {}
            }
        }
        let status = v["status"].as_str().unwrap_or("");
        r.stopped = status.eq_ignore_ascii_case("ERROR") || status.eq_ignore_ascii_case("CANCELLED") || status.eq_ignore_ascii_case("CANCELED");
        r.finished = calls.is_empty() && status.eq_ignore_ascii_case("DONE");
    }
    r
}

/// `gemini-4-neon-medium` → `("Gemini 4 Neon", Some("medium"))`.
pub fn agy_model_name(id: &str) -> (String, Option<String>) {
    let mut parts: Vec<&str> = id.split('-').filter(|p| !p.is_empty()).collect();
    let effort = parts.last().copied().filter(|e| super::config::LEVELS.contains(e)).map(str::to_string);
    if effort.is_some() {
        parts.pop();
    }
    let name = parts
        .into_iter()
        .map(|p| {
            let mut c = p.chars();
            match c.next() {
                Some(first) => first.to_uppercase().chain(c).collect::<String>(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    (if name.is_empty() { id.to_string() } else { name }, effort)
}

/// A fake Antigravity conversation under `root` for tests: its database
/// names `cwd` as Antigravity's does (a length-prefixed `file://` string).
#[cfg(test)]
pub fn fake_agy(root: &Path, id: &str, cwd: &Path, lines: &[Value]) {
    std::fs::create_dir_all(root.join("conversations")).unwrap();
    let uri = file_uri(cwd);
    let mut blob = vec![0x0a, 0x24];
    blob.extend_from_slice(b"f2347147-0e29-4db4-89b5-d0e6e9816683");
    blob.push(0x32);
    blob.push(uri.len() as u8);
    blob.extend_from_slice(&uri);
    blob.push(0x7a);
    let c = rusqlite::Connection::open(root.join("conversations").join(format!("{id}.db"))).unwrap();
    c.execute_batch("create table trajectory_metadata_blob (id text primary key, data blob)").unwrap();
    c.execute("insert into trajectory_metadata_blob values ('main', ?1)", [blob]).unwrap();
    let t = agy_transcript(root, id);
    std::fs::create_dir_all(t.parent().unwrap()).unwrap();
    std::fs::write(t, lines.iter().map(Value::to_string).collect::<Vec<_>>().join("\n")).unwrap();
}

/// The last model and effort an Antigravity CLI conversation ran with.
fn agy_last(session: &str) -> (Option<String>, Option<String>) {
    let r = agy_read(&agy_home(), session);
    (r.model, r.effort)
}

/// How a harness and model sign a review: `Claude Code (Opus 5.5)`.
pub fn display_name(agent: &str, cwd: &Path, session: Option<&str>) -> String {
    match agent {
        "claude" => match session.and_then(|s| claude_last(cwd, s).0).and_then(|m| claude_model_name(&m)) {
            Some(m) => format!("Claude Code ({m})"),
            None => "Claude Code".into(),
        },
        "agy" => match session.and_then(|s| agy_last(s).0) {
            Some(m) => format!("Antigravity ({m})"),
            None => "Antigravity".into(),
        },
        "pi" => match session.and_then(|s| pi_last(cwd, s).model) {
            Some(m) => format!("Pi ({m})"),
            None => "Pi".into(),
        },
        _ => {
            let model = session.and_then(codex_model);
            let shown = model.as_ref().map(|m| {
                let cache = std::fs::read_to_string(crate::paths::home().join(".codex/models_cache.json")).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok());
                cache
                    .and_then(|c| c["models"].as_array().and_then(|a| a.iter().find(|x| x["slug"] == m.as_str()).and_then(|x| x["display_name"].as_str().map(str::to_string))))
                    .unwrap_or_else(|| m.clone())
            });
            match shown {
                Some(m) => format!("Codex ({m})"),
                None => "Codex".into(),
            }
        }
    }
}

/// The effort a session last ran at, from its log.
pub fn session_effort(agent: &str, cwd: &Path, session: Option<&str>) -> Option<String> {
    let s = session?;
    match agent {
        "claude" => claude_last(cwd, s).1,
        "agy" => agy_last(s).1,
        "pi" => pi_last(cwd, s).effort,
        _ => {
            let c = codex_conn()?;
            c.query_row("select reasoning_effort from threads where id = ?1", [s], |r| r.get::<_, Option<String>>(0)).ok().flatten()
        }
    }
}

/// "A, B and C".
pub fn byline(names: &[String]) -> String {
    let mut seen: Vec<&String> = Vec::new();
    for n in names {
        if !seen.contains(&n) {
            seen.push(n);
        }
    }
    match seen.len() {
        0 => "Wheelhouse".into(),
        1 => seen[0].clone(),
        n => format!("{} and {}", seen[..n - 1].iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "), seen[n - 1]),
    }
}

fn walk_jsonl(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            walk_jsonl(&p, out);
        } else if p.extension().is_some_and(|x| x == "jsonl") {
            out.push(p);
        }
    }
}

fn usage(input: i64, cache_read: i64, cache_write: i64, output: i64) -> Value {
    json!({ "input": input, "cache_read": cache_read, "cache_write": cache_write, "output": output, "total": input + cache_read + cache_write + output })
}

fn add(sum: &mut [i64; 4], u: [i64; 4]) {
    for i in 0..4 {
        sum[i] += u[i];
    }
}

/// Tokens spent in a worktree, by agent: `{claude: {input, cache_read,
/// cache_write, output, total}, codex: {…}, agy: {…}, pi: {…}, total}`. Every session with this
/// cwd counts: reviewers, checkers, subagents.
pub fn tokens(wt: &Path) -> Value {
    let mut out = serde_json::Map::new();
    let mut total = 0;

    let mut files = Vec::new();
    walk_jsonl(&claude_project(wt), &mut files);
    let mut seen = std::collections::HashSet::new();
    let mut c = [0i64; 4];
    for f in files {
        let Ok(file) = std::fs::File::open(&f) else { continue };
        for line in std::io::BufReader::new(file).lines().map_while(Result::ok) {
            if !line.contains("\"usage\"") {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            let u = &v["message"]["usage"];
            if v["type"] != "assistant" || u.is_null() {
                continue;
            }
            // A response in several blocks repeats its usage on each line.
            if let Some(id) = v["message"]["id"].as_str()
                && !seen.insert(id.to_string())
            {
                continue;
            }
            let n = |k: &str| u[k].as_i64().unwrap_or(0);
            add(&mut c, [n("input_tokens"), n("cache_read_input_tokens"), n("cache_creation_input_tokens"), n("output_tokens")]);
        }
    }
    if c.iter().any(|x| *x > 0) {
        let u = usage(c[0], c[1], c[2], c[3]);
        total += u["total"].as_i64().unwrap_or(0);
        out.insert("claude".into(), u);
    }

    if let Some(conn) = codex_conn() {
        let mut x = [0i64; 4];
        let rows: Vec<(Option<i64>, Option<String>)> = conn
            .prepare("select tokens_used, rollout_path from threads where cwd = ?1")
            .and_then(|mut st| st.query_map([wt.to_string_lossy()], |r| Ok((r.get(0)?, r.get(1)?)))?.collect())
            .unwrap_or_default();
        for (used, rollout) in rows {
            match rollout.as_deref().and_then(codex_usage) {
                Some(u) => add(&mut x, u),
                None => add(&mut x, [used.unwrap_or(0), 0, 0, 0]),
            }
        }
        if x.iter().any(|v| *v > 0) {
            let u = usage(x[0], x[1], x[2], x[3]);
            total += u["total"].as_i64().unwrap_or(0);
            out.insert("codex".into(), u);
        }
    }
    let mut g = [0i64; 4];
    let root = agy_home();
    for c in agy_conversations(&root, wt, 0) {
        add(&mut g, agy_read(&root, &c.id).tokens);
    }
    if g.iter().any(|v| *v > 0) {
        let u = usage(g[0], g[1], g[2], g[3]);
        total += u["total"].as_i64().unwrap_or(0);
        out.insert("agy".into(), u);
    }
    let mut p = [0i64; 4];
    for e in std::fs::read_dir(pi_project(&pi_sessions_root(), wt)).into_iter().flatten().flatten() {
        if pi_session_id(&e.path()).is_some() {
            add(&mut p, pi_read(&e.path()).tokens);
        }
    }
    if p.iter().any(|v| *v > 0) {
        let u = usage(p[0], p[1], p[2], p[3]);
        total += u["total"].as_i64().unwrap_or(0);
        out.insert("pi".into(), u);
    }
    out.insert("total".into(), json!(total));
    Value::Object(out)
}

/// A Codex rollout's last token count (also from an archived `.zst`).
fn codex_usage(rollout: &str) -> Option<[i64; 4]> {
    let text = match std::fs::read_to_string(rollout) {
        Ok(t) => t,
        Err(_) => {
            let z = format!("{rollout}.zst");
            if !Path::new(&z).exists() {
                return None;
            }
            let out = std::process::Command::new("zstd").args(["-dcq", &z]).env("PATH", super::github::command_path()).output().ok()?;
            String::from_utf8_lossy(&out.stdout).into_owned()
        }
    };
    let line = text.lines().rev().filter(|l| l.contains("\"token_count\"")).find_map(|l| {
        let v: Value = serde_json::from_str(l).ok()?;
        (!v["payload"]["info"].is_null()).then_some(v)
    })?;
    let t = &line["payload"]["info"]["total_token_usage"];
    let n = |k: &str| t[k].as_i64().unwrap_or(0);
    // `input_tokens` holds the cached and the written input too (usage.rs).
    let (cached, written) = (n("cached_input_tokens"), n("cache_write_input_tokens"));
    Some([n("input_tokens").saturating_sub(cached).saturating_sub(written).max(0), cached, written, n("output_tokens")])
}

/// Two token counts' sum, by agent.
pub fn add_tokens(a: &Value, b: &Value) -> Value {
    let mut out = serde_json::Map::new();
    let mut total = 0;
    for agent in super::config::AGENTS {
        if a[agent].is_null() && b[agent].is_null() {
            continue;
        }
        let mut u = serde_json::Map::new();
        for f in super::rules::TOKEN_FIELDS {
            u.insert(f.into(), json!(a[agent][f].as_i64().unwrap_or(0) + b[agent][f].as_i64().unwrap_or(0)));
        }
        total += u["total"].as_i64().unwrap_or(0);
        out.insert(agent.into(), Value::Object(u));
    }
    out.insert("total".into(), json!(total));
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn codex_never_stops_to_offer_an_update() {
        let cfg = crate::review::config::from_value("/x".into(), serde_json::json!({ "repos": { "o/api": { "checkout": "/src/api" } } })).unwrap();
        let a = base_args(&cfg, "codex", &[]);
        assert!(a.windows(2).any(|w| w == ["-c", "check_for_update_on_startup=false"]), "{a:?}");
    }

    #[test]
    fn effort_replaces_whatever_was_there() {
        assert_eq!(with_effort("claude", &s(&["--model", "m", "--effort", "high"]), Some("xhigh")), s(&["--model", "m", "--effort", "xhigh"]));
        assert_eq!(with_effort("claude", &s(&["--effort=low"]), Some("max")), s(&["--effort", "max"]));
        assert_eq!(with_effort("claude", &s(&["--effort", "high"]), None), s(&["--effort", "high"]));
        assert_eq!(
            with_effort("codex", &s(&["-c", "model=\"x\"", "-c", "model_reasoning_effort=high", "--config=model_reasoning_effort=low"]), Some("medium")),
            s(&["-c", "model=\"x\"", "-c", "model_reasoning_effort=\"medium\""])
        );
    }

    #[test]
    fn model_names_and_bylines() {
        assert_eq!(claude_model_name("claude-opus-5-5").as_deref(), Some("Opus 5.5"));
        assert_eq!(claude_model_name("claude-sonnet-4-5-20250929").as_deref(), Some("Sonnet 4.5"));
        assert_eq!(claude_model_name("gpt-6"), None);
        assert_eq!(byline(&s(&["A", "B", "A", "C"])), "A, B and C");
        assert_eq!(byline(&s(&["A", "A"])), "A");
        let u = uuid_v4();
        assert_eq!((u.len(), &u[14..15]), (36, "4"));
    }

    #[test]
    fn claude_reviewers_and_checkers_start_as_rex_reviewer_started_them() {
        let raw = json!({
            "repos": { "o/api": { "checkout": "/r" } }, "reviewers": ["claude"], "checker": "claude",
            "agents": { "claude": { "program": "/bin/claude", "extra_args": ["--model", "claude-opus-5-5", "--effort", "high"] } }
        });
        let cfg = super::super::config::from_value("/x".into(), raw).unwrap();
        let wt = PathBuf::from("/w/pr-7");
        let l = reviewer(
            &cfg,
            &ReviewerLaunch {
                agent: "claude",
                extra_args: &[],
                resume: None,
                worktree: &wt,
                dirs: &[PathBuf::from("/r/.git/worktrees")],
                caches: &[PathBuf::from("/c/npm")],
                effort: Some("xhigh"),
                title: "wheelhouse review o/api#7",
            },
        );
        let a = l.argv.join(" ");
        assert!(a.starts_with("env -u LINEAR_API_KEY -u WH_LINEAR_KEY -u SSH_AUTH_SOCK GH_TOKEN=wheelhouse-wall-no-token GITHUB_TOKEN=wheelhouse-wall-no-token PATH="), "{a}");
        assert!(a.contains("GIT_CONFIG_KEY_2=url.wheelhouse-agents-never-push:///.pushInsteadOf GIT_CONFIG_VALUE_2=https://"), "{a}");
        assert!(a.contains(" GH_CONFIG_DIR=/w/pr-7/.tmp/gh-empty GIT_TERMINAL_PROMPT=0 GIT_SSH_COMMAND=false"), "{a}");
        assert!(a.contains(&format!("/bin/claude --session-id {} --permission-mode auto --model claude-opus-5-5 --effort xhigh --add-dir /r/.git/worktrees --settings {{\"permissions\":{{\"additionalDirectories\":[\"/c/npm\"]}}}} --strict-mcp-config -n", l.session.as_deref().unwrap())), "{a}");
        let c = checker(&cfg, "o/api", &wt, &[], Some("high"), false, "t");
        let a = c.argv.join(" ");
        assert!(a.contains("--allowedTools Bash(wh review preview:*) --disallowedTools Bash(wh review dismiss:*) Bash(wh review post:*) --strict-mcp-config -n t"), "{a}");
        let c = checker(&cfg, "o/api", &wt, &[], None, true, "t");
        assert!(c.argv.join(" ").contains("--allowedTools Bash(wh review preview:*) Bash(wh review post:*) --disallowedTools Bash(wh review dismiss:*) --strict-mcp-config -n"));
    }

    #[test]
    fn pi_reviewers_and_checkers_start_behind_the_wall() {
        assert_eq!(with_effort("pi", &s(&["--model", "m", "--thinking", "low", "--thinking=off"]), Some("xhigh")), s(&["--model", "m", "--thinking", "xhigh"]));
        let raw = json!({
            "repos": { "o/api": { "checkout": "/r" } }, "reviewers": ["pi"], "checker": "pi",
            "agents": { "pi": { "program": "/bin/pi", "extra_args": ["--model", "anthropic/claude-opus-5-5", "-e", "/x/provider.ts"] } }
        });
        let cfg = super::super::config::from_value("/x".into(), raw).unwrap();
        let wt = PathBuf::from("/w/pr-7");
        let launch = |resume| {
            reviewer(
                &cfg,
                &ReviewerLaunch {
                    agent: "pi",
                    extra_args: &[],
                    resume,
                    worktree: &wt,
                    dirs: &[PathBuf::from("/r/.git/worktrees")],
                    caches: &[PathBuf::from("/c/npm")],
                    effort: Some("high"),
                    title: "wheelhouse review o/api#7",
                },
            )
        };
        let l = launch(None);
        let a = l.argv.join(" ");
        let id = l.session.clone().unwrap();
        assert!(a.starts_with("env -u LINEAR_API_KEY -u WH_LINEAR_KEY -u SSH_AUTH_SOCK GH_TOKEN=wheelhouse-wall-no-token"), "{a}");
        // The deny list goes to the wall through env, before the program.
        assert!(a.contains(&format!(" WH_PI_DENY=[] /bin/pi --session-id {id} --session-dir ")), "{a}");
        // Kept where Wheelhouse reads it, whatever a PR's .pi/settings.json says.
        let dir = l.argv.iter().position(|x| x == "--session-dir").map(|i| l.argv[i + 1].clone()).unwrap();
        assert_eq!(PathBuf::from(&dir), pi_project(&pi_sessions_root(), &wt));
        assert!(a.contains(" --model anthropic/claude-opus-5-5 -e /x/provider.ts --thinking high --no-extensions --no-approve --no-mcp -e "), "{a}");
        assert!(l.argv.windows(2).any(|w| w[0] == "-e" && w[1].ends_with("pi-wall.ts")), "{a}");
        assert!(a.ends_with("pi-wall.ts --name wheelhouse review o/api#7"), "the wall is the last extension: {a}");
        assert!(!a.contains("--add-dir"), "Pi takes no folders: {a}");
        // A resumed reviewer is its session again, by id.
        let r = launch(Some("01a21302-9d46"));
        assert_eq!(r.session.as_deref(), Some("01a21302-9d46"));
        assert!(r.argv.join(" ").contains("/bin/pi --session-id 01a21302-9d46 "));

        let deny = |c: &Launch| c.argv.iter().find_map(|x| x.strip_prefix("WH_PI_DENY=")).map(|j| serde_json::from_str::<Vec<String>>(j).unwrap()).unwrap();
        let c = checker(&cfg, "o/api", &wt, &[PathBuf::from("/w/other")], Some("high"), false, "t");
        assert_eq!(deny(&c), ["wh review dismiss", "wh review post"]);
        assert!(c.session.is_some(), "a checker's session is known up front");
        assert_eq!(deny(&checker(&cfg, "o/api", &wt, &[], None, true, "t")), ["wh review dismiss"], "on auto, it posts");
    }

    #[test]
    fn r1_7_dispatched_pi_and_other_apps_keep_wall_and_program_name() {
        let raw = json!({
            "repos": { "o/api": { "checkout": "/r" } },
            "reviewers": ["pi", "claude", "agy", "codex"],
            "checker": "pi",
            "agents": {
                "pi": { "program": "~/hub-only/bin/pi", "extra_args": ["--model", "anthropic/claude-opus-5-5"] },
                "claude": { "program": "/opt/hub-only/bin/claude" },
                "agy": { "program": "~/hub-only/bin/agy" },
                "codex": { "program": "/opt/hub-only/bin/codex" }
            }
        });
        let cfg = super::super::config::from_value("/x".into(), raw).unwrap();

        // Pi dispatched reviewer keeps its full wall and sends agent name, not hub path.
        let pi_rev = dispatched_reviewer(&cfg, "pi", &[], Some("high"), "wheelhouse review o/api#7 pi");
        assert_eq!(pi_rev[0], "pi", "dispatched argv[0] must be agent name, not hub path: {pi_rev:?}");
        assert!(pi_rev.contains(&"--no-extensions".to_string()), "{pi_rev:?}");
        assert!(pi_rev.contains(&"--no-approve".to_string()), "{pi_rev:?}");
        assert!(pi_rev.contains(&"--no-mcp".to_string()), "{pi_rev:?}");
        assert!(pi_rev.windows(2).any(|w| w[0] == "-e" && w[1].ends_with("pi-wall.ts")), "{pi_rev:?}");
        assert!(pi_rev.windows(2).any(|w| w[0] == "--name" && w[1] == "wheelhouse review o/api#7 pi"), "{pi_rev:?}");

        // Pi dispatched checker keeps its full wall.
        let pi_chk = dispatched_checker(&cfg, "o/api", Some("high"), "wheelhouse review o/api#7 check");
        assert_eq!(pi_chk[0], "pi", "{pi_chk:?}");
        assert!(pi_chk.contains(&"--no-extensions".to_string()), "{pi_chk:?}");
        assert!(pi_chk.contains(&"--no-approve".to_string()), "{pi_chk:?}");
        assert!(pi_chk.contains(&"--no-mcp".to_string()), "{pi_chk:?}");
        assert!(pi_chk.windows(2).any(|w| w[0] == "-e" && w[1].ends_with("pi-wall.ts")), "{pi_chk:?}");

        // Other apps keep disallowed tools and send agent names, not hub paths.
        let claude_rev = dispatched_reviewer(&cfg, "claude", &[], Some("high"), "t");
        assert_eq!(claude_rev[0], "claude", "{claude_rev:?}");
        assert!(claude_rev.contains(&"--disallowedTools".to_string()), "{claude_rev:?}");
        assert!(claude_rev.contains(&"Bash(wh review post:*)".to_string()), "{claude_rev:?}");
        assert!(claude_rev.contains(&"Bash(wh review dismiss:*)".to_string()), "{claude_rev:?}");
        assert!(claude_rev.contains(&"--strict-mcp-config".to_string()), "{claude_rev:?}");

        let agy_rev = dispatched_reviewer(&cfg, "agy", &[], None, "t");
        assert_eq!(agy_rev[0], "agy", "{agy_rev:?}");
        let agy_settings = agy_rev.windows(2).find_map(|w| (w[0] == "--settings").then(|| w[1].as_str())).unwrap();
        assert!(agy_settings.contains("command(wh review post)") && agy_settings.contains("command(wh review dismiss)") && agy_settings.contains("mcp(*)"), "{agy_settings}");

        let codex_rev = dispatched_reviewer(&cfg, "codex", &[], None, "t");
        assert_eq!(codex_rev[0], "codex", "{codex_rev:?}");

        // Dispatched env carries WH_PI_DENY for Pi and wall env for all apps.
        let pi_rev_env = dispatched_reviewer_env("pi");
        assert_eq!(pi_rev_env.get("GH_CONFIG_DIR").map(String::as_str), Some(".tmp/gh-empty"));
        assert_eq!(pi_rev_env.get("GIT_SSH_COMMAND").map(String::as_str), Some("false"));
        let rev_deny: Vec<String> = serde_json::from_str(pi_rev_env.get("WH_PI_DENY").expect("WH_PI_DENY on Pi reviewer")).unwrap();
        assert!(rev_deny.contains(&"wh review post".to_string()) && rev_deny.contains(&"wh review dismiss".to_string()), "{rev_deny:?}");

        let pi_chk_env = dispatched_checker_env("pi");
        let chk_deny: Vec<String> = serde_json::from_str(pi_chk_env.get("WH_PI_DENY").expect("WH_PI_DENY on Pi checker")).unwrap();
        assert!(chk_deny.contains(&"wh review post".to_string()) && chk_deny.contains(&"wh review dismiss".to_string()), "{chk_deny:?}");
        assert!(!dispatched_reviewer_env("claude").contains_key("WH_PI_DENY"));
    }

    #[test]
    fn a_pi_session_kept_in_a_folder_you_chose_is_found_there() {
        let dir = std::env::temp_dir().join(format!("wh-pi-flat-{}", std::process::id()));
        let _gone = crate::hub::TestDir(dir.clone());
        let _ = std::fs::remove_dir_all(&dir);
        let (root, flat) = (dir.join("sessions"), dir.join("mine"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&flat).unwrap();
        let f = flat.join("2026-11-25T14-00-00-000Z_s-7.jsonl");
        std::fs::write(&f, "{}\n").unwrap();
        assert_eq!(pi_transcript_in(&root, std::slice::from_ref(&flat), Path::new("/w"), "s-7"), Some(f));
        assert_eq!(pi_transcript_in(&root, &[], Path::new("/w"), "s-7"), None);
        assert_eq!(pi_transcript_in(&root, &[flat], Path::new("/w"), "s-8"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pi_sessions_model_effort_and_tokens_come_from_its_file() {
        let dir = std::env::temp_dir().join(format!("wh-pi-read-{}", std::process::id()));
        let _gone = crate::hub::TestDir(dir.clone());
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("2026-11-25T14-01-08-166Z_s1.jsonl");
        let u = |i: i64| json!({ "input": i, "output": 2, "cacheRead": 100, "cacheWrite": 10 });
        let lines = [
            json!({ "type": "session", "version": 3, "id": "s1", "timestamp": "2026-11-25T15:00:00Z", "cwd": "/w", "parentSession": "/x/parent.jsonl" }),
            json!({ "type": "model_change", "provider": "anthropic", "modelId": "claude-sonnet-5-5" }),
            json!({ "type": "message", "timestamp": "2026-11-25T14:00:00Z", "message": { "role": "assistant", "model": "claude-sonnet-5-5", "usage": u(1000) } }),
            json!({ "type": "thinking_level_change", "thinkingLevel": "xhigh" }),
            json!({ "type": "message", "timestamp": "2026-11-25T15:01:00Z", "message": { "role": "user", "content": "go" } }),
            json!({ "type": "message", "timestamp": "2026-11-25T15:02:00Z", "message": { "role": "assistant", "model": "claude-opus-5-5", "usage": u(4) } }),
            json!({ "type": "usage", "kind": "cache_warm", "timestamp": "2026-11-25T15:20:00Z", "model": "claude-haiku-5-5", "usage": { "cacheRead": 1000 } }),
        ];
        std::fs::write(&f, lines.iter().map(Value::to_string).collect::<Vec<_>>().join("\n") + "\nnot json\n").unwrap();
        let r = pi_read(&f);
        // The fork's copied call isn't its own; a cache warming is, but it
        // isn't the model the session runs.
        assert_eq!(r, PiRead { model: Some("Opus 5.5".into()), effort: Some("xhigh".into()), tokens: [4, 1100, 10, 2] });
        assert_eq!(pi_read(&dir.join("missing.jsonl")), PiRead::default());
        assert_eq!(pi_model_name("openrouter/google/gemini-4-neon"), "Gemini 4 Neon");
        assert_eq!(pi_model_name("qwen3-coder"), "qwen3-coder");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agy_reviewers_and_checkers_start_with_mode_effort_and_permissions() {
        assert_eq!(with_effort("agy", &s(&["--model", "m", "--effort", "high"]), Some("xhigh")), s(&["--model", "m", "--effort", "xhigh"]));
        assert_eq!(agy_model_name("gemini-4-neon-medium"), ("Gemini 4 Neon".into(), Some("medium".into())));
        let raw = json!({
            "repos": { "o/api": { "checkout": "/r" } }, "reviewers": ["agy"], "checker": "agy",
            "agents": { "agy": { "program": "/bin/agy", "extra_args": ["--model", "gemini-4-neon"] } }
        });
        let cfg = super::super::config::from_value("/x".into(), raw).unwrap();
        let wt = PathBuf::from("/w/pr-7");
        let l = reviewer(
            &cfg,
            &ReviewerLaunch {
                agent: "agy",
                extra_args: &[],
                resume: Some("conv-123"),
                worktree: &wt,
                dirs: &[PathBuf::from("/r/.git/worktrees")],
                caches: &[PathBuf::from("/c/npm")],
                effort: Some("high"),
                title: "wheelhouse review o/api#7",
            },
        );
        let a = l.argv.join(" ");
        assert!(a.contains("/bin/agy --conversation conv-123 --mode auto --model gemini-4-neon --effort high --add-dir /r/.git/worktrees --add-dir /c/npm"), "{a}");
        // Its worktree is trusted for the session, or agy's trust question
        // would hold the pane; MCP is still denied.
        let s = settings_of(&l.argv);
        assert_eq!(s["trustedWorkspaces"], json!(["/w/pr-7"]), "{s}");
        assert_eq!(s["permissions"]["deny"], json!(["mcp(*)"]), "{s}");
        let c = checker(&cfg, "o/api", &wt, &[], Some("high"), false, "t");
        let s = settings_of(&c.argv);
        assert_eq!(s["trustedWorkspaces"], json!(["/w/pr-7"]), "{s}");
        let a = c.argv.join(" ");
        assert!(a.contains("--mode auto --model gemini-4-neon --effort high --settings"), "{a}");
        assert!(a.contains("command(wh review preview)") && a.contains("command(wh review dismiss)") && a.contains("command(wh review post)"), "{a}");
        // agy takes no glob in a command: none has one. MCP is denied whole.
        assert!(!a.split("command(").skip(1).any(|c| c.split(')').next().unwrap_or("").contains('*')), "{a}");
        assert!(a.contains("\"mcp(*)\""), "{a}");
    }
    /// The JSON after `--settings`, parsed.
    fn settings_of(argv: &[String]) -> Value {
        let i = argv.iter().position(|a| a == "--settings").expect("--settings");
        serde_json::from_str(&argv[i + 1]).expect("settings JSON")
    }

    #[test]
    fn agy_trusts_the_worktree_as_given_and_as_resolved() {
        let root = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-agy-trust-{}", std::process::id())));
        let real = root.0.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = root.0.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let resolved = std::fs::canonicalize(&real).unwrap().display().to_string();
        let s: Value = serde_json::from_str(&agy_settings(&link, json!({ "deny": ["mcp(*)"] }))).unwrap();
        assert_eq!(s["trustedWorkspaces"], json!([link.display().to_string(), resolved]));
        assert_eq!(s["permissions"], json!({ "deny": ["mcp(*)"] }));
        // Once only when the path is already the resolved one.
        let s: Value = serde_json::from_str(&agy_settings(Path::new(&resolved), json!({}))).unwrap();
        assert_eq!(s["trustedWorkspaces"], json!([resolved]));
        // A folder not made yet is trusted as given.
        let s: Value = serde_json::from_str(&agy_settings(&root.0.join("gone"), json!({}))).unwrap();
        assert_eq!(s["trustedWorkspaces"], json!([root.0.join("gone").display().to_string()]));
    }

    #[test]
    fn codex_gets_each_mcp_server_switched_off_by_name() {
        let a = off_args(&["linear".into(), "k8s-prod".into(), "odd\"name".into(), "a.b".into()]);
        assert_eq!(a, ["-c", "mcp_servers.linear.enabled=false", "-c", "mcp_servers.k8s-prod.enabled=false"], "unquoted; nothing Codex couldn't name");
    }

    #[test]
    fn a_resumed_codex_reviewer_takes_its_folders_as_config_not_add_dir() {
        let raw = json!({ "repos": { "o/api": { "checkout": "/r" } }, "reviewers": ["codex"], "checker": "claude" });
        let cfg = super::super::config::from_value("/x".into(), raw).unwrap();
        let wt = PathBuf::from("/w/pr-7");
        let launch = |resume| {
            reviewer(
                &cfg,
                &ReviewerLaunch {
                    agent: "codex",
                    extra_args: &[],
                    resume,
                    worktree: &wt,
                    dirs: &[PathBuf::from("/r/.git/worktrees")],
                    caches: &[PathBuf::from("/c/my \"npm\"")],
                    effort: None,
                    title: "t",
                },
            )
        };
        // A new session: --add-dir, as ever.
        let a = launch(None).argv.join(" ");
        assert!(a.contains(" --add-dir /r/.git/worktrees --add-dir /c/my \"npm\" -C /w/pr-7"), "{a}");
        // Resumed: Codex quits on --add-dir ("Cannot confirm --add-dir in
        // the current workspace before resuming"), so no --add-dir at all.
        let l = launch(Some("01a1a315-667f"));
        let a = l.argv.join(" ");
        assert!(a.contains("codex resume 01a1a315-667f "), "{a}");
        assert!(!a.contains("--add-dir"), "{a}");
        let i = l.argv.iter().position(|x| x.starts_with("sandbox_workspace_write.writable_roots=")).expect(&a);
        assert_eq!(l.argv[i - 1], "-c");
        assert_eq!(l.argv[i], r#"sandbox_workspace_write.writable_roots=["/r/.git/worktrees","/c/my \"npm\""]"#);
        assert_eq!(l.argv[i + 1..], ["-C", "/w/pr-7"]);
        assert!(codex_dirs(true, std::iter::empty()).is_empty(), "no folders, no -c");
    }

    #[test]
    fn codex_turns_plugins_off_whole_and_names_only_servers_it_can_switch_off() {
        // Listed with plugins off: a plugin's server (codex_app) isn't in
        // the list, so it's never named; naming it stops Codex starting.
        let a = mcp_off_args(Some(vec!["linear".into(), "k8s_dev".into()]), || panic!("the config isn't read when Codex listed"));
        assert_eq!(a, ["--disable", "plugins", "-c", "features.plugins=false", "-c", "mcp_servers.linear.enabled=false", "-c", "mcp_servers.k8s_dev.enabled=false"]);
        // Codex couldn't list that way: only the config's tables, and no
        // `--disable plugins` a Codex without the feature would refuse.
        let a = mcp_off_args(None, || vec!["linear".into()]);
        assert_eq!(a, ["-c", "mcp_servers.linear.enabled=false"]);
    }

    #[test]
    fn a_folder_is_a_whole_string_field_by_its_length() {
        let field = |tag: u8, s: &[u8]| {
            let mut v = vec![tag];
            let mut n = s.len();
            loop {
                let b = (n & 0x7f) as u8;
                n >>= 7;
                if n == 0 {
                    v.push(b);
                    break;
                }
                v.push(b | 0x80);
            }
            v.extend_from_slice(s);
            v
        };
        let long = format!("file:///w/{}", "x".repeat(300));
        let mut blob = field(0x0a, b"file:///w/pr-70");
        blob.extend(field(0x92, b"file:///w/a"));
        blob.extend(field(0x0a, long.as_bytes()));
        // A length that runs past the end names nothing.
        blob.extend([0x0a, 0x7f]);
        blob.extend(b"file:///w/cut");
        let got = file_strings(&blob);
        assert!(got.contains(b"file:///w/pr-70".as_slice()));
        assert!(!got.contains(b"file:///w/pr-7".as_slice()), "a prefix of a field isn't the field");
        assert!(got.contains(b"file:///w/a".as_slice()), "after a tag over 0x80");
        assert!(got.contains(long.as_bytes()), "a two-byte length");
        assert!(!got.iter().any(|s| s.starts_with(b"file:///w/cut")));
        assert!(file_strings(b"file://").is_empty() && file_strings(b"").is_empty());
    }

    #[test]
    fn agy_conversations_are_found_by_folder_and_read_from_their_transcripts() {
        assert_eq!(file_uri(Path::new("/w/My Code")), b"file:///w/My%20Code".to_vec());
        let root = std::env::temp_dir().join(format!("wh-agy-read-{}", std::process::id()));
        let _gone = crate::hub::TestDir(root.clone());
        let _ = std::fs::remove_dir_all(&root);
        let (wt, other) = (PathBuf::from("/w/pr-7"), PathBuf::from("/w/pr-70"));
        let planner = |content: &str, calls: Value, tokens: Value| {
            let mut v = json!({ "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": "2026-11-23T23:57:36Z", "model": "gemini-4-neon-high", "input_tokens": tokens[0], "cache_read_tokens": tokens[1], "output_tokens": tokens[2], "content": content });
            if !calls.is_null() {
                v["tool_calls"] = calls;
            }
            v
        };
        let call = json!([{ "name": "invoke_subagent", "args": { "Prompt": "\"Find the flaky test.\"", "Role": "\"Test Hunter\"", "TypeName": "\"research\"" } }]);
        fake_agy(
            &root,
            "main",
            &wt,
            &[
                json!({ "type": "USER_INPUT", "created_at": "2026-11-23T23:57:35Z", "content": "<USER_REQUEST>\nReview it\n</USER_REQUEST>" }),
                planner("", call, json!([100, 0, 10])),
                // Older transcripts write counts as strings.
                planner("Looks good.", Value::Null, json!(["20", "300", "5"])),
            ],
        );
        fake_agy(
            &root,
            "sub",
            &wt,
            &[
                json!({ "type": "SYSTEM_MESSAGE", "created_at": "2026-11-23T23:57:39Z", "content": "<SYSTEM_MESSAGE>\n[Message] timestamp=2026-11-23T23:57:39Z sender=main priority=MESSAGE_PRIORITY_HIGH content=Find the flaky test.\n</SYSTEM_MESSAGE>" }),
                planner("", json!([{ "name": "send_message", "args": {} }]), json!([1, 2, 3])),
            ],
        );
        fake_agy(&root, "elsewhere", &other, &[planner("x", Value::Null, json!([1, 0, 1]))]);

        let cs = agy_conversations(&root, &wt, 0);
        let ids: Vec<(&str, Option<&str>)> = cs.iter().map(|c| (c.id.as_str(), c.parent.as_deref())).collect();
        assert!(ids.contains(&("main", None)) && ids.contains(&("sub", Some("main"))) && ids.len() == 2, "/w/pr-7 isn't /w/pr-70: {ids:?}");
        assert!(agy_conversations(&root, &wt, i64::MAX).is_empty(), "nothing moved since then");

        // Read again, it's the same (from what was kept)…
        assert_eq!(agy_conversations(&root, &wt, 0), cs);
        // …until a conversation's database changes: then it's read again.
        let moved = root.join("conversations/elsewhere.db");
        let c = rusqlite::Connection::open(&moved).unwrap();
        let mut blob: Vec<u8> = c.query_row("select data from trajectory_metadata_blob", [], |r| r.get(0)).unwrap();
        let (old, new) = (file_uri(&other), file_uri(&wt));
        let at = blob.windows(old.len()).position(|w| w == old.as_slice()).unwrap();
        blob.splice(at - 1..at + old.len(), std::iter::once(new.len() as u8).chain(new.iter().copied()));
        c.execute("update trajectory_metadata_blob set data = ?1", [blob]).unwrap();
        c.execute_batch("create table more (x); insert into more values (zeroblob(8192))").unwrap();
        drop(c);
        let ids: Vec<String> = agy_conversations(&root, &wt, 0).into_iter().map(|c| c.id).collect();
        assert!(ids.contains(&"elsewhere".to_string()), "moved to /w/pr-7: {ids:?}");
        // One that's gone isn't kept.
        std::fs::remove_file(&moved).unwrap();
        assert_eq!(agy_conversations(&root, &wt, 0), cs);
        assert!(!agy_seen().lock().unwrap().contains_key(&moved), "forgotten");

        let r = agy_read(&root, "main");
        assert_eq!((r.model.as_deref(), r.effort.as_deref()), (Some("Gemini 4 Neon"), Some("high")));
        assert_eq!(r.tokens, [120, 300, 0, 15]);
        assert_eq!((r.words.as_deref(), r.finished), (Some("Looks good."), true));
        assert_eq!(r.invoked, vec![("Find the flaky test.".to_string(), Some("Test Hunter".to_string()), Some("research".to_string()))]);
        assert!(!agy_read(&root, "sub").finished, "its last step called a tool");
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod shell {
    /// `cargo test print_agent_path -- --ignored --nocapture` shows what the
    /// agents get on this Mac.
    #[test]
    #[ignore]
    fn print_agent_path() {
        println!("WH_AGENT_PATH={}", super::agent_path(&["/first".into()]));
    }
}

#[cfg(test)]
mod agy_live {
    /// `WH_AGY_CWD=/path cargo test agy_live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn print_agy_folder() {
        let cwd = std::path::PathBuf::from(std::env::var("WH_AGY_CWD").unwrap());
        let root = super::agy_home();
        for c in super::agy_conversations(&root, &cwd, 0) {
            let r = super::agy_read(&root, &c.id);
            println!("{} parent={:?} model={:?} tokens={:?} finished={} invoked={}", c.id, c.parent, r.model, r.tokens, r.finished, r.invoked.len());
        }
        println!("newest top-level: {:?}", super::agy_conversation(&cwd, 0));
        println!("tokens: {}", super::tokens(&cwd));
    }
}
