//! The agents' hooks. Claude Code runs `wh hook --agent claude-code EVENT`
//! at `SessionStart`, `UserPromptSubmit` and `Stop`, with the hook's input on
//! stdin. The hook hands it to the hub and returns: it prints nothing (Claude
//! Code adds a SessionStart or UserPromptSubmit hook's output to the agent's
//! context) and always exits 0, so it never holds up or changes the agent.
//!
//! `wh hooks install` adds the three to `~/.claude/settings.json` and
//! `~/.codex/hooks.json`, beside whatever hooks are already there.
//!
//! Pi has no hooks file: it loads TypeScript extensions. Ours
//! (`src/pi-extension.ts`) goes in `~/.pi/agent/extensions/wheelhouse.ts`
//! and runs `wh hook --agent pi` with the same three events and the same
//! fields as Claude Code's, so the hub reads them alike.

use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

const EVENTS: [&str; 3] = ["SessionStart", "UserPromptSubmit", "Stop"];
const AGY_EVENTS: [&str; 3] = ["SessionStart", "PreInvocation", "Stop"];
/// Pi's extension, with `"__WH__"` where this `wh`'s path goes.
const PI_EXTENSION: &str = include_str!("pi-extension.ts");
/// What marks the extension as ours, in the file.
const PI_MARK: &str = "wheelhouse-pi-extension";
/// The hook's own timeout in the agent's config, in seconds.
const HOOK_TIMEOUT: u64 = 5;

/// `wh hook --agent APP EVENT`.
pub fn run(agent: &str, event: &str) -> Result<()> {
    let mut input = String::new();
    let _ = std::io::stdin().take(4 << 20).read_to_string(&mut input);
    // Outside a runtime's pane (Rex, Herdr) there's nothing to put it on.
    // Nor from an agent that isn't the pane's own: one its agent runs (an
    // `agy -p` or `claude -p` from a tool's shell) inherits the pane's
    // variables, and its session start would take the pane off its docket.
    let mut context = None;
    // A remote run's pane: its worker makes the hook an event on the run's
    // attempt, in order, for the run's control plane, and synchronously fetches
    // centralized memory context on SessionStart / UserPromptSubmit.
    if crate::client::run_token().is_some() {
        let payload: Value = serde_json::from_str(&input).unwrap_or(Value::Null);
        let block = crate::runtime::pane_from_env();
        let mode = std::env::var("WH_MEMORY_MODE").ok();
        let auto = std::env::var("WH_MEMORY_AUTO").ok().and_then(|s| crate::memory::switch(&s));
        let mut body = json!({ "event": event, "agent": agent, "block": block, "payload": payload, "memory": mode });
        if let Some(a) = auto {
            body["memory_auto"] = json!(a);
        }
        let memory_off = mode.as_deref().and_then(crate::memory::Mode::parse) == Some(crate::memory::Mode::Off) || auto == Some(false);
        let wait = Duration::from_secs(if event == "UserPromptSubmit" && !memory_off { 4 } else { 2 });
        match crate::client::agent("POST", "hook", Some(&body), wait) {
            Ok((200, bytes)) => context = context_in(&bytes),
            Ok((code, bytes)) => log(&format!("{event}: the worker answered {code}: {}", crate::client::agent_error(&bytes))),
            Err(e) => log(&format!("{event}: {e:#}")),
        }
        if let Some(out) = output(agent, event, context.as_deref()) {
            println!("{out}");
        }
        return Ok(());
    }
    // Herdr's panes only, where it's been measured; a Rex pane's hooks go
    // as before.
    let herdr = std::env::var("HC_TERMINAL_ID").is_ok_and(|v| !v.trim().is_empty());
    let pane = crate::runtime::pane_from_env().filter(|_| {
        let own = !herdr || std::env::var_os("WH_HOOK_ANY_AGENT").is_some() || runs_the_pane();
        if !own {
            log(&format!("{event}: from an agent the pane's agent runs ({agent}); not the pane's"));
        }
        own
    });
    if let Some(block) = pane {
        let payload: Value = serde_json::from_str(&input).unwrap_or(Value::Null);
        let mode = std::env::var("WH_MEMORY_MODE").ok();
        let auto = std::env::var("WH_MEMORY_AUTO").ok().and_then(|s| crate::memory::switch(&s));
        let mut body = json!({ "event": event, "agent": agent, "block": block, "payload": payload, "memory": mode });
        // Only when the pane says: unset, the hub decides (crate::memory::auto_pick).
        if let Some(a) = auto {
            body["memory_auto"] = json!(a);
        }
        // A prompt's memory may need a model's pick (crate::memory_find), which
        // the hub answers within 3.5 s; everything else answers at once.
        let memory_off = mode.as_deref().and_then(crate::memory::Mode::parse) == Some(crate::memory::Mode::Off) || auto == Some(false);
        let wait = Duration::from_secs(if event == "UserPromptSubmit" && !memory_off { 4 } else { 2 });
        match crate::client::call("POST", "/api/hook", Some(&body), wait) {
            Ok((200, bytes)) => context = context_in(&bytes),
            Ok((code, _)) => log(&format!("{event}: the hub answered {code}")),
            Err(e) => log(&format!("{event}: {e:#}")),
        }
    }
    if let Some(out) = output(agent, event, context.as_deref()) {
        println!("{out}");
    }
    Ok(())
}

/// Whether the agent that ran this hook is its pane's own: in the
/// foreground of its terminal. The agent is the hook's nearest ancestor
/// that isn't a shell (one may wrap the hook's command). Claude Code runs
/// a hook in a session of its own, with no terminal, so the hook's own
/// terminal can't tell; its agent's can. One the pane's agent started from
/// a tool (Claude Code's run with no terminal) isn't in the foreground.
/// Not caught: one started in a terminal of its own (a tool that makes a
/// PTY), which is that terminal's foreground. When the processes can't be
/// read within a second, it's taken as the pane's, as before.
/// `WH_HOOK_ANY_AGENT` (for tests that play an agent from a script) skips
/// the check.
fn runs_the_pane() -> bool {
    use std::process::{Command, Stdio};
    let me = std::process::id() as i64;
    let Ok(mut child) = Command::new("ps").args(["-A", "-o", "pid=,ppid=,pgid=,tpgid=,tty=,comm="]).stdout(Stdio::piped()).stderr(Stdio::null()).spawn() else {
        return true;
    };
    // Read as it comes (a full pipe would hold ps), for a second at most.
    let mut out = child.stdout.take().expect("piped");
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let t = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(st)) if st.success() => break,
            Ok(None) if t.elapsed() < Duration::from_secs(1) => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return true;
            }
        }
    }
    let table = reader.join().unwrap_or_default();
    in_foreground(&table, me).unwrap_or(true)
}

/// One process, from `ps -o pid=,ppid=,pgid=,tpgid=,tty=,comm=`.
struct Proc {
    ppid: i64,
    pgid: i64,
    tpgid: i64,
    comm: String,
}

/// `ps`'s table, by pid. A line that doesn't read is skipped.
fn processes(table: &str) -> std::collections::HashMap<i64, Proc> {
    table
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            let pid = w.next()?.parse().ok()?;
            let ppid = w.next()?.parse().ok()?;
            let pgid = w.next()?.parse().ok()?;
            let tpgid = w.next()?.parse().ok()?;
            let _tty = w.next()?;
            let comm = w.collect::<Vec<_>>().join(" ");
            Some((pid, Proc { ppid, pgid, tpgid, comm }))
        })
        .collect()
}

/// Whether the agent over `me` (its nearest ancestor that isn't a shell)
/// is in its terminal's foreground. None: the table doesn't say.
fn in_foreground(table: &str, me: i64) -> Option<bool> {
    let ps = processes(table);
    // Shells and wrappers that may sit between an agent and its hook.
    let shell = |comm: &str| {
        let name = comm.rsplit('/').next().unwrap_or(comm).trim_start_matches('-');
        matches!(name, "sh" | "bash" | "zsh" | "dash" | "fish" | "ksh" | "mksh" | "tcsh" | "csh" | "ash" | "nu" | "busybox" | "env" | "timeout" | "stdbuf")
    };
    let mut pid = ps.get(&me)?.ppid;
    for _ in 0..8 {
        // Its parent gone (taken in by launchd or init): it can't tell.
        if pid <= 1 {
            return None;
        }
        let p = ps.get(&pid)?;
        if !shell(&p.comm) {
            // No terminal: tpgid is 0 (macOS) or -1 (Linux).
            return Some(p.tpgid > 0 && p.pgid == p.tpgid);
        }
        pid = p.ppid;
    }
    None
}

/// The memory the hub handed this hook, if any (`crate::memory`).
fn context_in(bytes: &[u8]) -> Option<String> {
    serde_json::from_slice::<Value>(bytes).ok()?["context"].as_str().map(str::to_string).filter(|c| !c.trim().is_empty())
}

/// What the hook prints. Antigravity hooks expect a JSON object. Claude Code
/// adds a SessionStart or UserPromptSubmit hook's output to the agent's
/// context: nothing, unless the hub handed it memory.
fn output(agent: &str, event: &str, context: Option<&str>) -> Option<String> {
    match (agent, event, context) {
        ("agy", _, _) => Some("{}".into()),
        ("claude-code" | "codex", "SessionStart" | "UserPromptSubmit", Some(c)) => {
            Some(json!({ "hookSpecificOutput": { "hookEventName": event, "additionalContext": c } }).to_string())
        }
        _ => None,
    }
}

fn log(line: &str) {
    let dir = crate::paths::state_dir();
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("hook.log")) {
        let _ = writeln!(f, "{} {line}", crate::time::now());
    }
}

// ---- installing ----

fn claude_settings() -> PathBuf {
    let dir = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from).unwrap_or_else(|| crate::paths::home().join(".claude"));
    dir.join("settings.json")
}

fn codex_hooks_file() -> PathBuf {
    let dir = std::env::var_os("CODEX_HOME").filter(|d| !d.is_empty()).map(PathBuf::from).unwrap_or_else(|| crate::paths::home().join(".codex"));
    dir.join("hooks.json")
}

fn agy_hooks_file() -> PathBuf {
    let dir = std::env::var_os("AGY_CONFIG_DIR").map(PathBuf::from).unwrap_or_else(|| crate::paths::home().join(".gemini/config"));
    dir.join("hooks.json")
}

/// Pi's own folder: `$PI_CODING_AGENT_DIR`, else `~/.pi/agent`. It's there
/// once Pi is installed.
pub fn pi_agent_dir() -> PathBuf {
    std::env::var("PI_CODING_AGENT_DIR").ok().filter(|d| !d.trim().is_empty()).map(|d| crate::paths::expand(&d)).unwrap_or_else(|| crate::paths::home().join(".pi/agent"))
}

/// Where `wh hooks install` puts Pi's extension.
pub fn pi_extension_path() -> PathBuf {
    pi_agent_dir().join("extensions/wheelhouse.ts")
}

/// The extension, calling `wh` at `exe`: a JSON string is a JavaScript
/// string literal, so no path can end it early.
fn pi_extension(exe: &str) -> Result<String> {
    let lit = serde_json::to_string(exe)?;
    Ok(PI_EXTENSION.replacen("\"__WH__\"", &lit, 1))
}

/// The extension, calling this `wh`.
pub fn pi_extension_text() -> Result<String> {
    pi_extension(&wh_exe()?)
}

/// Whether a file there is ours, from its text: someone else's
/// `wheelhouse.ts` is never written over or deleted.
fn pi_is_ours(text: &str) -> bool {
    text.contains(PI_MARK)
}

/// Whether Pi loads our extension on this machine.
pub fn pi_installed() -> bool {
    std::fs::read_to_string(pi_extension_path()).is_ok_and(|t| pi_is_ours(&t))
}

fn wh_exe() -> Result<String> {
    let exe = std::env::current_exe()?;
    Ok(exe.canonicalize().unwrap_or(exe).to_string_lossy().into_owned())
}

fn command(agent: &str, event: &str) -> Result<String> {
    let exe = wh_exe()?;
    let exe = if exe.contains([' ', '\'', '"']) { format!("'{}'", exe.replace('\'', r"'\''")) } else { exe };
    Ok(format!("{exe} hook --agent {agent} {event}"))
}

fn is_ours_for(hook: &Value, agent: &str) -> bool {
    let needle = format!(" hook --agent {agent} ");
    hook["command"].as_str().is_some_and(|c| c.contains(&needle) && EVENTS.iter().chain(AGY_EVENTS.iter()).any(|ev| c.trim_end().ends_with(ev)))
}

fn is_ours(hook: &Value) -> bool {
    ["claude-code", "codex", "agy"].iter().any(|agent| is_ours_for(hook, agent))
}

fn read(file: &Path) -> Result<Value> {
    match std::fs::read_to_string(file) {
        Ok(s) if s.trim().is_empty() => Ok(json!({})),
        Ok(s) => serde_json::from_str(&s).with_context(|| format!("{} isn't valid JSON", file.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(e).with_context(|| format!("reading {}", file.display())),
    }
}

/// Which of our events a Claude-style hooks config has for `agent`.
fn installed_events_for(config: &Value, agent: &str) -> Vec<&'static str> {
    EVENTS
        .into_iter()
        .filter(|ev| config["hooks"][ev].as_array().is_some_and(|groups| groups.iter().any(|g| g["hooks"].as_array().is_some_and(|hs| hs.iter().any(|h| is_ours_for(h, agent))))))
        .collect()
}

/// Which of our events a Claude Code config has.
fn installed(config: &Value) -> Vec<&'static str> {
    installed_events_for(config, "claude-code")
}

/// Which of our events a Codex `hooks.json` has.
fn codex_installed_events(config: &Value) -> Vec<&'static str> {
    installed_events_for(config, "codex")
}

/// Which of our events an Antigravity `hooks.json` has.
fn agy_installed_events(config: &Value) -> Vec<&'static str> {
    AGY_EVENTS.into_iter().filter(|ev| config["wheelhouse"][ev].as_array().is_some_and(|hs| hs.iter().any(is_ours))).collect()
}

/// Whether Claude Code runs all of our hooks on this machine.
pub fn claude_installed() -> bool {
    read(&claude_settings()).is_ok_and(|c| installed(&c).len() == EVENTS.len())
}

/// Whether Codex runs all of our hooks on this machine.
pub fn codex_installed() -> bool {
    read(&codex_hooks_file()).is_ok_and(|c| codex_installed_events(&c).len() == EVENTS.len())
}

/// Whether Antigravity CLI runs all of our hooks on this machine.
pub fn agy_installed() -> bool {
    read(&agy_hooks_file()).is_ok_and(|c| agy_installed_events(&c).len() == AGY_EVENTS.len())
}

/// Whether hooks are installed for `app` (`claude-code`, `codex`, `agy`, or `pi`).
pub fn installed_for(app: &str) -> bool {
    match app {
        "claude-code" => claude_installed(),
        "codex" => codex_installed(),
        "agy" => agy_installed(),
        "pi" => pi_installed(),
        _ => false,
    }
}

/// Whether any supported agent has our hooks installed.
pub fn any_installed() -> bool {
    claude_installed() || codex_installed() || agy_installed() || pi_installed()
}

/// Add ours for `agent` (or point them at this `wh`), leaving every other hook
/// as it was. Our group goes last in each event's list.
fn install_agent_into(config: &mut Value, agent: &str) -> Result<()> {
    remove_from(config);
    let root = config.as_object_mut().ok_or_else(|| anyhow!("settings isn't a JSON object"))?;
    let hooks = root.entry("hooks").or_insert_with(|| json!({})).as_object_mut().ok_or_else(|| anyhow!("hooks isn't an object"))?;
    for ev in EVENTS {
        let list = hooks.entry(ev).or_insert_with(|| json!([]));
        list.as_array_mut()
            .ok_or_else(|| anyhow!("hooks.{ev} isn't a list"))?
            .push(json!({ "hooks": [{ "type": "command", "command": command(agent, ev)?, "timeout": HOOK_TIMEOUT }] }));
    }
    Ok(())
}

/// Add ours to Claude Code's settings, leaving other hooks untouched.
fn install_into(config: &mut Value) -> Result<()> {
    install_agent_into(config, "claude-code")
}

/// Add ours to Codex's `hooks.json`, leaving other hooks untouched.
fn install_codex_into(config: &mut Value) -> Result<()> {
    install_agent_into(config, "codex")
}

/// Add Wheelhouse's named hook block to Antigravity's `hooks.json`, keeping
/// all other named hooks untouched.
fn install_agy_into(config: &mut Value) -> Result<()> {
    let root = config.as_object_mut().ok_or_else(|| anyhow!("hooks.json isn't a JSON object"))?;
    let mut wh = serde_json::Map::new();
    for ev in AGY_EVENTS {
        wh.insert(ev.to_string(), json!([{ "type": "command", "command": command("agy", ev)?, "timeout": HOOK_TIMEOUT }]));
    }
    root.insert("wheelhouse".into(), Value::Object(wh));
    Ok(())
}

fn remove_agy_from(config: &mut Value) {
    if let Some(root) = config.as_object_mut() {
        root.remove("wheelhouse");
    }
}

fn remove_from(config: &mut Value) {
    // `get_mut`, not `config["hooks"]`: indexing a missing key inserts null,
    // and a settings file with no hooks yet then can't be installed into.
    let Some(hooks) = config.get_mut("hooks").and_then(Value::as_object_mut) else { return };
    for ev in EVENTS {
        let Some(groups) = hooks.get_mut(ev).and_then(Value::as_array_mut) else { continue };
        for g in groups.iter_mut() {
            if let Some(hs) = g["hooks"].as_array_mut() {
                hs.retain(|h| !is_ours(h));
            }
        }
        groups.retain(|g| g["hooks"].as_array().is_none_or(|h| !h.is_empty()));
        if groups.is_empty() {
            hooks.remove(ev);
        }
    }
}

/// Write a config in place: through a symlink to the file it points at, by
/// way of a temporary file beside it, so a failure leaves the old one whole.
fn write(file: &Path, config: &Value) -> Result<()> {
    let mut text = serde_json::to_string_pretty(config)?;
    text.push('\n');
    write_text(file, &text)
}

fn write_text(file: &Path, text: &str) -> Result<()> {
    let target = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    let dir = target.parent().ok_or_else(|| anyhow!("{} has no folder", target.display()))?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let tmp = dir.join(format!(".{}.wh.tmp", target.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()));
    std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    if let Ok(meta) = std::fs::metadata(&target) {
        let _ = std::fs::set_permissions(&tmp, meta.permissions());
    }
    std::fs::rename(&tmp, &target).with_context(|| format!("replacing {}", target.display()))?;
    Ok(())
}

/// Put our extension in Pi's folder `dir` (`extensions/wheelhouse.ts`),
/// calling `wh` at `exe`. None when Pi isn't installed there.
fn install_pi(dir: &Path, exe: &str) -> Result<Option<PathBuf>> {
    if !dir.is_dir() {
        return Ok(None);
    }
    let file = dir.join("extensions/wheelhouse.ts");
    match std::fs::read_to_string(&file) {
        Ok(t) if !pi_is_ours(&t) => anyhow::bail!("{} is someone else's extension: move it, then run `wh hooks install` again", file.display()),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e).with_context(|| format!("reading {}", file.display())),
        _ => {}
    }
    write_text(&file, &pi_extension(exe)?)?;
    Ok(Some(file))
}

/// Take our extension out of Pi's folder `dir`: whether it was there.
fn remove_pi(dir: &Path) -> Result<bool> {
    let file = dir.join("extensions/wheelhouse.ts");
    match std::fs::read_to_string(&file) {
        Ok(t) if pi_is_ours(&t) => {
            std::fs::remove_file(&file).with_context(|| format!("removing {}", file.display()))?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Programmatic hooks status for `GET /api/setup`.
pub fn status() -> Value {
    let claude = claude_installed();
    let codex = codex_installed();
    let agy = agy_installed();
    let pi = pi_installed();
    let pi_present = pi_agent_dir().is_dir();
    json!({
        "installed": claude || codex || agy || pi,
        "claude": claude,
        "codex": codex,
        "agy": agy,
        "pi": pi,
        "pi_present": pi_present,
        "claude_path": crate::paths::tilde(&claude_settings().to_string_lossy()),
        "codex_path": crate::paths::tilde(&codex_hooks_file().to_string_lossy()),
        "agy_path": crate::paths::tilde(&agy_hooks_file().to_string_lossy()),
        "pi_path": crate::paths::tilde(&pi_extension_path().to_string_lossy()),
    })
}

/// Programmatically install only Claude Code hooks (used when a test hub
/// isolates `CLAUDE_CONFIG_DIR` without isolating `HOME`).
pub fn install_claude_only() -> Result<Value> {
    let file = claude_settings();
    let mut config = read(&file)?;
    install_into(&mut config)?;
    write(&file, &config)?;
    Ok(status())
}

/// Programmatically remove only Claude Code hooks.
pub fn remove_claude_only() -> Result<Value> {
    let file = claude_settings();
    if file.exists() {
        let mut config = read(&file)?;
        remove_from(&mut config);
        write(&file, &config)?;
    }
    Ok(status())
}

/// Programmatically install Wheelhouse hooks into Claude Code, Codex, Antigravity, and Pi (if present).
pub fn install_all() -> Result<Value> {
    let file = claude_settings();
    let mut config = read(&file)?;
    install_into(&mut config)?;
    write(&file, &config)?;

    let codex_file = codex_hooks_file();
    let mut codex_config = read(&codex_file)?;
    install_codex_into(&mut codex_config)?;
    write(&codex_file, &codex_config)?;

    let agy_file = agy_hooks_file();
    let mut agy_config = read(&agy_file)?;
    install_agy_into(&mut agy_config)?;
    write(&agy_file, &agy_config)?;

    let _ = install_pi(&pi_agent_dir(), &wh_exe()?)?;
    Ok(status())
}

/// Programmatically remove Wheelhouse hooks from Claude Code, Codex, Antigravity, and Pi.
pub fn remove_all() -> Result<Value> {
    let file = claude_settings();
    if file.exists() {
        let mut config = read(&file)?;
        remove_from(&mut config);
        write(&file, &config)?;
    }
    let codex_file = codex_hooks_file();
    if codex_file.exists() {
        let mut codex_config = read(&codex_file)?;
        remove_from(&mut codex_config);
        write(&codex_file, &codex_config)?;
    }
    let agy_file = agy_hooks_file();
    if agy_file.exists() {
        let mut agy_config = read(&agy_file)?;
        remove_agy_from(&mut agy_config);
        write(&agy_file, &agy_config)?;
    }
    let _ = remove_pi(&pi_agent_dir())?;
    Ok(status())
}

/// `wh hooks [status | install | remove]`.
pub fn cli(action: Option<&str>) -> Result<()> {
    let file = claude_settings();
    let shown = crate::paths::tilde(&file.to_string_lossy());
    let mut config = read(&file)?;
    let codex_file = codex_hooks_file();
    let codex_shown = crate::paths::tilde(&codex_file.to_string_lossy());
    let mut codex_config = read(&codex_file)?;
    let agy_file = agy_hooks_file();
    let agy_shown = crate::paths::tilde(&agy_file.to_string_lossy());
    let mut agy_config = read(&agy_file)?;
    match action.unwrap_or("status") {
        "status" => {
            let have = installed(&config);
            if have.len() == EVENTS.len() {
                println!("Claude Code  tracked: SessionStart, UserPromptSubmit and Stop hooks in {shown}");
            } else if have.is_empty() {
                println!("Claude Code  no hooks: agents are tracked by pane only. Run `wh hooks install`.");
            } else {
                println!("Claude Code  some hooks ({}): run `wh hooks install`", have.join(", "));
            }
            let agy_have = agy_installed_events(&agy_config);
            if agy_have.len() == AGY_EVENTS.len() {
                println!("Antigravity  tracked: SessionStart, PreInvocation and Stop hooks in {agy_shown}");
            } else if agy_have.is_empty() {
                println!("Antigravity  no hooks: agents are tracked by pane only. Run `wh hooks install`.");
            } else {
                println!("Antigravity  some hooks ({}): run `wh hooks install`", agy_have.join(", "));
            }
            let pi_shown = crate::paths::tilde(&pi_extension_path().to_string_lossy());
            if pi_installed() {
                println!("Pi           tracked: SessionStart, UserPromptSubmit and Stop from the extension {pi_shown}");
            } else if pi_agent_dir().is_dir() {
                println!("Pi           no extension: agents are tracked by pane only. Run `wh hooks install`.");
            } else {
                println!("Pi           not installed");
            }
            let codex_have = codex_installed_events(&codex_config);
            if codex_have.len() == EVENTS.len() {
                println!("Codex        tracked: SessionStart, UserPromptSubmit and Stop hooks in {codex_shown}");
            } else if codex_have.is_empty() {
                println!("Codex        no hooks: agents are tracked by pane only. Run `wh hooks install`.");
            } else {
                println!("Codex        some hooks ({}): run `wh hooks install`", codex_have.join(", "));
            }
        }
        "install" => {
            install_into(&mut config)?;
            write(&file, &config)?;
            println!("Claude Code  added SessionStart, UserPromptSubmit and Stop hooks to {shown}");
            install_codex_into(&mut codex_config)?;
            write(&codex_file, &codex_config)?;
            println!("Codex        added SessionStart, UserPromptSubmit and Stop hooks to {codex_shown}");
            install_agy_into(&mut agy_config)?;
            write(&agy_file, &agy_config)?;
            println!("Antigravity  added SessionStart, PreInvocation and Stop hooks to {agy_shown}");
            match install_pi(&pi_agent_dir(), &wh_exe()?)? {
                Some(f) => println!("Pi           added the extension {}", crate::paths::tilde(&f.to_string_lossy())),
                None => println!("Pi           not installed: skipped"),
            }
            println!("             Codex asks to trust new hooks once via /hooks.");
            println!("             Agents already running pick them up when they next start.");
        }
        "remove" => {
            remove_from(&mut config);
            write(&file, &config)?;
            println!("Claude Code  removed Wheelhouse's hooks from {shown}");
            if codex_file.exists() {
                remove_from(&mut codex_config);
                write(&codex_file, &codex_config)?;
                println!("Codex        removed Wheelhouse's hooks from {codex_shown}");
            }
            if agy_file.exists() {
                remove_agy_from(&mut agy_config);
                write(&agy_file, &agy_config)?;
                println!("Antigravity  removed Wheelhouse's hooks from {agy_shown}");
            }
            if remove_pi(&pi_agent_dir())? {
                println!("Pi           removed the extension {}", crate::paths::tilde(&pi_extension_path().to_string_lossy()));
            }
        }
        other => anyhow::bail!("wh hooks takes status, install or remove, not {other}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_panes_own_agent_reaches_its_pane() {
        // Rows as `ps` printed them for real agents, 2026-12-08.
        // Claude Code in a pane: its hook runs in a session of its own.
        let claude = "  76320 79119 76320 76320 ttys011  /opt/homebrew/bin/claude\n  76360 76320 76360     0 ??       /Users/you/.cargo/bin/wh\n";
        assert_eq!(in_foreground(claude, 76360), Some(true));
        // Through a wrapper that starts it: the agent shares the wrapper's
        // group, the foreground one.
        let wrapper = "  80034 79097 80034 80034 ttys010  /Users/you/bin/agent-wrapper\n  80242 80034 80034 80034 ttys010  /Users/you/.local/bin/agy\n  83086 80242 83086 80034 ttys010  /Users/you/.cargo/bin/wh\n";
        assert_eq!(in_foreground(wrapper, 83086), Some(true));
        // `agy -p` from Claude Code's shell tool: no terminal. This took a
        // pane off its docket (D-534).
        let nested = "  51415 79119 51415 51415 ttys006  /opt/homebrew/bin/claude\n  72971 51415 72971     0 ??       /bin/zsh\n  84767 72971 84766     0 ??       /Users/you/.local/bin/agy\n  84800 84767 84800     0 ??       /Users/you/.cargo/bin/wh\n";
        assert_eq!(in_foreground(nested, 84800), Some(false));
        // A shell wrapping the hook's command is passed over, both ways.
        let wrapped = "  76320 1 76320 76320 ttys011  claude\n  76350 76320 76350 0 ??  /bin/sh\n  76360 76350 76360 0 ??  wh\n";
        assert_eq!(in_foreground(wrapped, 76360), Some(true));
        let nested_wrapped =
            "  51415 1 51415 51415 ttys006  claude\n  72971 51415 72971 0 ??  -zsh\n  84767 72971 84766 0 ??  agy\n  84790 84767 84790 0 ??  sh\n  84800 84790 84800 0 ??  wh\n";
        assert_eq!(in_foreground(nested_wrapped, 84800), Some(false));
        // In the background of its terminal (a job behind another).
        assert_eq!(in_foreground("  10 1 10 20 ttys001  agy\n  11 10 11 20 ttys001  wh\n", 11), Some(false));
        // Linux's -1 for no terminal.
        assert_eq!(in_foreground("  10 1 10 -1 ?  agy\n  11 10 11 -1 ?  wh\n", 11), Some(false));
        // Unreadable: the caller keeps today's behavior.
        assert_eq!(in_foreground("", 11), None);
        assert_eq!(in_foreground("  11 10 11 -1 ?  wh\n", 11), None, "its parent isn't listed");
        assert_eq!(in_foreground("garbage\n  11 x 11 -1 ?  wh\n", 11), None);
        // Its agent exited before it ran: taken in by launchd.
        assert_eq!(in_foreground("  1 0 1 0 ??  /sbin/launchd\n  11 1 11 0 ??  wh\n", 11), None);
        // Wrappers that don't exec are passed over too.
        assert_eq!(in_foreground("  10 1 10 10 ttys1  agy\n  12 10 12 0 ??  timeout\n  13 12 13 0 ??  /bin/ksh\n  14 13 14 0 ??  wh\n", 14), Some(true));
        let shells: String = (2..=11).map(|i| format!("  {i} {} {i} 0 ??  sh\n", i - 1)).collect();
        assert_eq!(in_foreground(&format!("{shells}  99 11 99 0 ??  wh\n"), 99), None, "too many shells to tell");
    }

    #[test]
    fn a_hook_prints_memory_only_where_its_agent_reads_it() {
        let text = "## Memory for o/api\n\n- a \"quoted\" rule";
        let c = Some(text);
        let out: Value = serde_json::from_str(&output("claude-code", "SessionStart", c).unwrap()).unwrap();
        assert_eq!(out["hookSpecificOutput"]["hookEventName"], "SessionStart");
        assert_eq!(out["hookSpecificOutput"]["additionalContext"], text);
        assert!(output("claude-code", "UserPromptSubmit", c).is_some());
        let codex_out: Value = serde_json::from_str(&output("codex", "SessionStart", c).unwrap()).unwrap();
        assert_eq!(codex_out["hookSpecificOutput"]["hookEventName"], "SessionStart");
        assert_eq!(codex_out["hookSpecificOutput"]["additionalContext"], text);
        assert!(output("codex", "UserPromptSubmit", c).is_some());
        assert_eq!(output("codex", "Stop", c), None);
        // Stop's output isn't context; no memory, nothing; other agents, nothing.
        assert_eq!(output("claude-code", "Stop", c), None);
        assert_eq!(output("claude-code", "SessionStart", None), None);
        assert_eq!(output("pi", "SessionStart", c), None);
        // Antigravity always gets its object, memory or not.
        assert_eq!(output("agy", "SessionStart", c).as_deref(), Some("{}"));
        // What the hub sends back: only a non-empty context string counts.
        assert_eq!(context_in(br#"{"docket":"D-1","context":"x"}"#).as_deref(), Some("x"));
        for none in [&br#"{"docket":"D-1"}"#[..], br#"{"context":"  "}"#, br#"{"context":3}"#, b"not json", b""] {
            assert_eq!(context_in(none), None);
        }
    }

    #[test]
    fn install_into_settings_with_no_hooks_yet() {
        // A fresh Mac: settings.json is missing, empty, or has other keys only.
        for start in [json!({}), json!({ "model": "opus" })] {
            let mut c = start.clone();
            install_into(&mut c).unwrap();
            assert!(c["hooks"]["Stop"].as_array().is_some_and(|a| a.len() == 1), "{c}");
            remove_from(&mut c);
            assert!(c["hooks"].as_object().is_some_and(|h| h.is_empty()), "{c}");
        }
    }

    #[test]
    fn install_keeps_other_hooks_and_is_idempotent() {
        let mut config = json!({
            "model": "opus",
            "hooks": {
                "Stop": [{ "hooks": [{ "type": "command", "command": "/x/rex-inbox hook stop" }] }],
                "SessionStart": [{ "matcher": "^startup$", "hooks": [{ "type": "command", "command": "other" }] }]
            }
        });
        install_into(&mut config).unwrap();
        install_into(&mut config).unwrap();
        assert_eq!(installed(&config), EVENTS.to_vec());
        assert_eq!(config["model"], "opus");
        let stop = config["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 2, "rex-inbox's hook, then ours, once");
        assert_eq!(stop[0]["hooks"][0]["command"], "/x/rex-inbox hook stop");
        assert_eq!(config["hooks"]["SessionStart"][0]["hooks"][0]["command"], "other");

        remove_from(&mut config);
        assert!(installed(&config).is_empty());
        assert_eq!(config["hooks"]["Stop"].as_array().unwrap().len(), 1);
        assert!(config["hooks"].get("UserPromptSubmit").is_none());
    }

    #[test]
    fn pi_extension_goes_in_only_where_pi_is_and_never_over_anothers() {
        let root = std::env::temp_dir().join(format!("wh-pi-ext-{}", std::process::id()));
        let _gone = crate::hub::TestDir(root.clone());
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("agent");
        // No Pi: nothing written, not even its folder.
        assert!(install_pi(&dir, "/x/wh").unwrap().is_none());
        assert!(!dir.exists());

        std::fs::create_dir_all(&dir).unwrap();
        let f = install_pi(&dir, "/Users/a b/it's \"wh\"").unwrap().unwrap();
        let text = std::fs::read_to_string(&f).unwrap();
        assert!(pi_is_ours(&text));
        assert!(!text.contains("__WH__"));
        // The path is one string literal, quotes and all.
        assert!(text.contains(r#"const WH: string = "/Users/a b/it's \"wh\"";"#), "{text}");
        // Again: rewritten in place, pointing at the new `wh`.
        install_pi(&dir, "/y/wh").unwrap();
        assert!(std::fs::read_to_string(&f).unwrap().contains(r#"const WH: string = "/y/wh";"#));
        assert!(remove_pi(&dir).unwrap());
        assert!(!f.exists());
        assert!(!remove_pi(&dir).unwrap());

        // Someone else's wheelhouse.ts stays, and stays theirs.
        std::fs::write(&f, "export default function () {}\n").unwrap();
        assert!(install_pi(&dir, "/x/wh").is_err());
        assert!(!remove_pi(&dir).unwrap());
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "export default function () {}\n");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn agy_hooks_install_and_remove_keep_other_hooks() {
        let mut config = json!({
            "lint-checker": {
                "PostToolUse": [{ "matcher": "run_command", "hooks": [{ "type": "command", "command": "./lint.sh" }] }]
            }
        });
        install_agy_into(&mut config).unwrap();
        install_agy_into(&mut config).unwrap();
        assert_eq!(agy_installed_events(&config), AGY_EVENTS.to_vec());
        assert!(config.get("lint-checker").is_some());
        assert_eq!(config["wheelhouse"]["Stop"].as_array().unwrap().len(), 1);
        remove_agy_from(&mut config);
        assert!(agy_installed_events(&config).is_empty());
        assert!(config.get("lint-checker").is_some());
    }

    #[test]
    fn codex_hooks_install_and_remove_preserve_rex_session_start() {
        let mut config = json!({
            "hooks": {
                "SessionStart": [{
                    "hooks": [{
                        "type": "command",
                        "command": "/bin/sh -c 'rex __internal session-start --agent codex --feature-session-naming=false 2>/dev/null || true'",
                        "timeout": 5,
                        "statusMessage": "Loading Rex terminal context"
                    }]
                }]
            }
        });
        install_codex_into(&mut config).unwrap();
        install_codex_into(&mut config).unwrap();
        assert_eq!(codex_installed_events(&config), EVENTS.to_vec());
        assert!(installed(&config).is_empty(), "codex hooks do not count as claude-code hooks");
        let start = config["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(start.len(), 2, "Rex hook preserved first, Wheelhouse second");
        assert!(start[0]["hooks"][0]["command"].as_str().unwrap().contains("rex __internal session-start"));
        assert!(start[1]["hooks"][0]["command"].as_str().unwrap().contains(" hook --agent codex SessionStart"));

        remove_from(&mut config);
        assert!(codex_installed_events(&config).is_empty());
        let start = config["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(start.len(), 1, "Rex hook stays after removal");
        assert!(start[0]["hooks"][0]["command"].as_str().unwrap().contains("rex __internal session-start"));
        assert!(config["hooks"].get("UserPromptSubmit").is_none());
        assert!(config["hooks"].get("Stop").is_none());
    }

    #[test]
    fn codex_hook_payloads_track_session_prompts_and_turns() {
        use crate::mirror::Record;

        let mut core = crate::hub::test_core();
        let fg = json!({ "foreground": { "name": "codex", "cwd": "/Users/you/git/api" } });
        let codex = |state: &str| vec![Record { state: state.into(), app: Some("codex".into()), ..Default::default() }];
        core.mirror.apply_pane_status("s1", "c1", codex("idle"), Some(&fg), None);
        crate::agents::reconcile(&mut core, ["c1".to_string()]);
        let d = crate::agents::docket_of(&core, "c1").unwrap();

        // Standard Codex 0.180.0 payloads (`session_id`, `prompt`, `last_assistant_message`).
        crate::agents::hook(
            &mut core,
            "SessionStart",
            "codex",
            "c1",
            &json!({ "session_id": "019c0000-0000-7000-8000-000000000001", "cwd": "/Users/you/git/api", "source": "startup", "hook_event_name": "SessionStart" }),
        )
        .unwrap();
        crate::agents::hook(
            &mut core,
            "UserPromptSubmit",
            "codex",
            "c1",
            &json!({ "session_id": "019c0000-0000-7000-8000-000000000001", "cwd": "/Users/you/git/api", "prompt": "Audit the retry loop", "turn_id": "t1" }),
        )
        .unwrap();
        // Subagent hook with agent_id is ignored so it does not overwrite parent prompt.
        crate::agents::hook(
            &mut core,
            "UserPromptSubmit",
            "codex",
            "c1",
            &json!({ "session_id": "019c0000-0000-7000-8000-000000000001", "agent_id": "sub-1", "prompt": "Subagent internal prompt" }),
        )
        .unwrap();
        let st = core.store.state(&d).unwrap().unwrap();
        assert_eq!((st.title.as_str(), st.session.as_deref(), st.prompts), ("Audit the retry loop", Some("019c0000-0000-7000-8000-000000000001"), 1));

        core.mirror.apply_pane_status("s1", "c1", codex("working"), Some(&fg), None);
        crate::agents::reconcile(&mut core, ["c1".to_string()]);
        crate::agents::hook(
            &mut core,
            "Stop",
            "codex",
            "c1",
            &json!({ "session_id": "019c0000-0000-7000-8000-000000000001", "stop_hook_active": false, "last_assistant_message": "Retry cap fixed." }),
        )
        .unwrap();
        core.mirror.apply_pane_status("s1", "c1", codex("done"), Some(&fg), None);
        crate::agents::reconcile(&mut core, ["c1".to_string()]);
        let st = core.store.state(&d).unwrap().unwrap();
        assert_eq!((st.turns, st.last_turn.as_deref()), (1, Some("Retry cap fixed.")));

        // Legacy/alternate field spellings (`thread_id`, `last-assistant-message`).
        core.mirror.apply_pane_status("s1", "c2", codex("idle"), Some(&fg), None);
        crate::agents::reconcile(&mut core, ["c2".to_string()]);
        let d2 = crate::agents::docket_of(&core, "c2").unwrap();
        crate::agents::hook(&mut core, "SessionStart", "codex", "c2", &json!({ "thread_id": "019c0000-0000-7000-8000-000000000002", "cwd": "/Users/you/git/api" })).unwrap();
        core.mirror.apply_pane_status("s1", "c2", codex("working"), Some(&fg), None);
        crate::agents::reconcile(&mut core, ["c2".to_string()]);
        crate::agents::hook(&mut core, "Stop", "codex", "c2", &json!({ "thread_id": "019c0000-0000-7000-8000-000000000002", "last-assistant-message": "All checks green." }))
            .unwrap();
        core.mirror.apply_pane_status("s1", "c2", codex("done"), Some(&fg), None);
        crate::agents::reconcile(&mut core, ["c2".to_string()]);
        let st2 = core.store.state(&d2).unwrap().unwrap();
        assert_eq!((st2.session.as_deref(), st2.last_turn.as_deref()), (Some("019c0000-0000-7000-8000-000000000002"), Some("All checks green.")));
    }
}
