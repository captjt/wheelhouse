//! The agents' hooks. Claude Code and Codex run `wh hook --agent APP EVENT`
//! at `SessionStart`, `UserPromptSubmit` and `Stop`, with the hook's input on
//! stdin. Antigravity runs `SessionStart`, `PreInvocation` and `Stop`. The
//! hook hands the event to the hub and prints any memory context the hub
//! returned in the agent's hook format; otherwise it prints nothing (or `{}`
//! for Antigravity) and always exits 0, so it never holds up the agent.
//!
//! `wh hooks install` adds the hooks to `~/.claude/settings.json`,
//! `~/.codex/hooks.json` and `~/.gemini/config/hooks.json`, beside whatever
//! hooks are already there.
//!
//! Pi has no hooks file: it loads TypeScript extensions. Ours
//! (`src/pi-extension.ts`) goes in `~/.pi/agent/extensions/wheelhouse.ts`,
//! runs `wh hook --agent pi` with the same three events and fields, and
//! injects any returned memory context in `before_agent_start`.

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
    let has_run_token = crate::client::run_token().is_some();
    let block = crate::runtime::pane_from_env();
    // Outside a Rex pane (and not a managed remote run) there's nothing to put it on.
    if !has_run_token && block.is_none() {
        if let Some(out) = output(agent, event, None) {
            println!("{out}");
        }
        return Ok(());
    }
    let mut payload: Value = serde_json::from_str(&input).unwrap_or(Value::Null);
    if agent == "agy" {
        prepare_agy_payload(event, &mut payload);
    } else if agent == "codex" {
        prepare_codex_payload(&mut payload);
    }
    // Subagent hooks never belong on the parent pane's docket, locally or remotely.
    if crate::memory::is_subagent_hook(&payload) {
        if let Some(out) = output(agent, event, None) {
            println!("{out}");
        }
        return Ok(());
    }
    let mut context = None;
    // A remote run's pane: its worker makes the hook an event on the run's
    // attempt, in order, for the run's control plane, and synchronously fetches
    // centralized memory context on SessionStart / UserPromptSubmit.
    if has_run_token {
        let mode = std::env::var("WH_MEMORY_MODE").ok();
        let auto = std::env::var("WH_MEMORY_AUTO").ok().and_then(|s| crate::memory::switch(&s));
        let mut body = json!({ "event": event, "agent": agent, "block": block, "payload": payload, "memory": mode });
        if let Some(a) = auto {
            body["memory_auto"] = json!(a);
        }
        let memory_off = mode.as_deref().and_then(crate::memory::Mode::parse) == Some(crate::memory::Mode::Off) || auto == Some(false);
        let is_prompt = crate::memory::is_prompt_event(event) && !crate::memory::skip_hook(event, &payload);
        let wait = Duration::from_secs(if is_prompt && !memory_off { 4 } else { 2 });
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
    if let Some(block) = block {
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
        let is_prompt = crate::memory::is_prompt_event(event) && !crate::memory::skip_hook(event, &payload);
        let wait = Duration::from_secs(if is_prompt && !memory_off { 4 } else { 2 });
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

/// Inspect Antigravity hook payloads on the agent's machine (where the
/// conversation DB and `transcript.jsonl` live) to tag subagent hooks
/// (`wh_subagent: true`) and stale reactive-wakeup `PreInvocation` replays
/// (`wh_reactive_wakeup: true`) before sending to a local hub or remote worker.
pub(crate) fn prepare_agy_payload(event: &str, payload: &mut Value) {
    let env_conv = std::env::var("ANTIGRAVITY_CONVERSATION_ID").ok().filter(|s| !s.is_empty());
    let env_root = std::env::var("ANTIGRAVITY_ROOT_CONVERSATION_ID").ok().filter(|s| !s.is_empty());
    let env_app_data = std::env::var("ANTIGRAVITY_APP_DATA_DIR").ok().filter(|s| !s.is_empty()).map(PathBuf::from);
    let default_home = crate::review::agentcli::agy_home();
    prepare_agy_payload_with(event, payload, env_conv.as_deref(), env_root.as_deref(), env_app_data.as_deref(), Some(&default_home));
}

pub(crate) fn prepare_agy_payload_with(event: &str, payload: &mut Value, env_conv: Option<&str>, env_root: Option<&str>, env_app_data: Option<&Path>, default_home: Option<&Path>) {
    if !payload.is_object() {
        return;
    }
    if agy_is_subagent(payload, env_conv, env_root, env_app_data, default_home) {
        if let Some(o) = payload.as_object_mut() {
            o.insert("wh_subagent".into(), json!(true));
        }
        return;
    }
    if event == "PreInvocation"
        && payload["invocationNum"].as_i64().is_none_or(|n| n == 0)
        && agy_is_reactive_wakeup(payload)
        && let Some(o) = payload.as_object_mut()
    {
        o.insert("wh_reactive_wakeup".into(), json!(true));
    }
}

/// Resolve Antigravity's app-data root (`<root>/conversations/<id>.db`) from
/// `transcriptPath` or `artifactDirectoryPath` (`<root>/brain/<id>/...`),
/// falling back to `ANTIGRAVITY_APP_DATA_DIR` or `default_home`.
fn agy_app_data_dir(payload: &Value, env_app_data: Option<&Path>, default_home: Option<&Path>) -> Option<PathBuf> {
    for key in ["transcriptPath", "artifactDirectoryPath"] {
        if let Some(p) = payload[key].as_str().filter(|s| !s.is_empty()) {
            for anc in Path::new(p).ancestors() {
                if anc.file_name().is_some_and(|n| n == "brain")
                    && let Some(root) = anc.parent()
                {
                    return Some(root.to_path_buf());
                }
            }
        }
    }
    env_app_data.map(Path::to_path_buf).or_else(|| default_home.map(Path::to_path_buf))
}

/// Whether an Antigravity hook belongs to a subagent conversation rather than
/// the Rex pane's root conversation.
fn agy_is_subagent(payload: &Value, env_conv: Option<&str>, env_root: Option<&str>, env_app_data: Option<&Path>, default_home: Option<&Path>) -> bool {
    if crate::memory::is_subagent_hook(payload) {
        return true;
    }
    let conv = payload["conversationId"].as_str().filter(|s| !s.is_empty());
    // 1. Environment variable check: when Antigravity sets the root conversation
    // ID for this conversation (or without a conflicting ANTIGRAVITY_CONVERSATION_ID)
    // and it differs from conversationId, this hook is for a subagent.
    if let (Some(c), Some(root)) = (conv, env_root.filter(|s| !s.is_empty()))
        && root != c
        && env_conv.is_none_or(|ec| ec == c)
    {
        return true;
    }
    // 2. Conversation SQLite DB metadata (`trajectory_metadata_blob` fields 5/6),
    // which is already written before SessionStart fires.
    if let Some(c) = conv
        && !c.contains(['/', '\\'])
        && c != "."
        && c != ".."
        && let Some(root_dir) = agy_app_data_dir(payload, env_app_data, default_home)
    {
        let db = root_dir.join("conversations").join(format!("{c}.db"));
        if crate::review::agentcli::agy_db_parent(&db, c).is_some() {
            return true;
        }
    }
    // 3. Transcript fallback: leading SYSTEM_MESSAGE `[Message] ... sender=<parent>`
    // before any USER_INPUT or PLANNER_RESPONSE.
    if let Some(tp) = payload["transcriptPath"].as_str().filter(|s| !s.is_empty())
        && let Some(parent) = crate::review::agentcli::agy_parent_of_file(Path::new(tp))
        && conv.is_none_or(|c| parent != c)
    {
        return true;
    }
    false
}

/// Inspect Codex hook payloads on the agent's machine (where `state_*.sqlite`
/// lives) to tag `thread_spawn` subagent hooks (`wh_subagent: true`) even when
/// Codex omits `agent_id`.
pub(crate) fn prepare_codex_payload(payload: &mut Value) {
    let dir = std::env::var_os("CODEX_HOME").filter(|d| !d.is_empty()).map(PathBuf::from).unwrap_or_else(|| crate::paths::home().join(".codex"));
    prepare_codex_payload_with(payload, &dir);
}

pub(crate) fn prepare_codex_payload_with(payload: &mut Value, codex_dir: &Path) {
    if !payload.is_object() || crate::memory::is_subagent_hook(payload) {
        return;
    }
    let Some(thread) = payload["thread_id"].as_str().or_else(|| payload["thread-id"].as_str()).or_else(|| payload["session_id"].as_str()).filter(|s| !s.is_empty()) else {
        return;
    };
    if codex_thread_is_subagent(codex_dir, thread)
        && let Some(o) = payload.as_object_mut()
    {
        o.insert("wh_subagent".into(), json!(true));
    }
}

fn codex_thread_is_subagent(codex_dir: &Path, thread: &str) -> bool {
    let mut dbs: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(codex_dir)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("state_") && n.ends_with(".sqlite")))
        .filter_map(|p| Some((p.metadata().ok()?.modified().ok()?, p)))
        .collect();
    dbs.sort();
    let Some((_, db)) = dbs.pop() else { return false };
    let ro = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI;
    let query = |c: rusqlite::Connection| -> Option<bool> {
        let _ = c.busy_timeout(Duration::from_millis(50));
        c.query_row("SELECT 1 FROM threads WHERE id = ?1 AND source LIKE '{\"subagent\"%' LIMIT 1", [thread], |r| r.get::<_, i64>(0)).ok().map(|v| v == 1)
    };
    rusqlite::Connection::open_with_flags(&db, ro)
        .ok()
        .and_then(query)
        .or_else(|| rusqlite::Connection::open_with_flags(format!("file:{}?immutable=1", db.display()), ro).ok().and_then(query))
        .unwrap_or(false)
}

/// Extract the raw user prompt body from an Antigravity `USER_INPUT` step's
/// `content` (`<USER_REQUEST>\n...\n</USER_REQUEST>...`).
fn extract_agy_user_request(content: &str) -> &str {
    const OPEN: &str = "<USER_REQUEST>";
    const CLOSE: &str = "</USER_REQUEST>";
    if let Some(start) = content.find(OPEN) {
        let after = &content[start + OPEN.len()..];
        for boundary in
            ["</USER_REQUEST>\n<ADDITIONAL_METADATA>", "</USER_REQUEST>\r\n<ADDITIONAL_METADATA>", "</USER_REQUEST>\n<SYSTEM_MESSAGE>", "</USER_REQUEST>\r\n<SYSTEM_MESSAGE>"]
        {
            if let Some(end) = after.rfind(boundary) {
                return after[..end].trim();
            }
        }
        if let Some(end) = after.rfind(CLOSE) {
            return after[..end].trim();
        }
    }
    content.trim()
}

/// Whether a transcript `USER_INPUT` step matches `prompt`, including when
/// Antigravity compact-truncated `content` with `\n<truncated N bytes>\n`.
fn agy_user_input_matches(step: &Value, prompt: &str) -> bool {
    let Some(content) = step["content"].as_str() else { return false };
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return false;
    }
    let extracted = extract_agy_user_request(content);
    if extracted == prompt {
        return true;
    }
    let norm_prompt = prompt.replace("\r\n", "\n");
    let norm_extracted = extracted.replace("\r\n", "\n");
    if norm_extracted == norm_prompt {
        return true;
    }
    let truncated = step["truncated_fields"].as_array().is_some_and(|a| a.iter().any(|v| v.as_str() == Some("content")));
    if !truncated {
        return false;
    }
    if let Some((head, rest)) = norm_extracted.split_once("\n<truncated ") {
        if let Some((_, tail)) = rest.split_once(" bytes>\n")
            && !head.is_empty()
            && !tail.is_empty()
            && norm_prompt.len() >= head.len() + tail.len()
            && norm_prompt.starts_with(head)
            && norm_prompt.ends_with(tail)
        {
            return true;
        }
        // If closing `</USER_REQUEST>` fell inside the truncated region.
        let head = head.strip_prefix("<USER_REQUEST>").map(str::trim_start).unwrap_or(head);
        if head.len() >= 128 && norm_prompt.starts_with(head) {
            return true;
        }
    }
    false
}

/// Whether an Antigravity `PreInvocation` (`invocationNum == 0`) is a reactive
/// wakeup (background command, subagent completion, timer) repeating an earlier
/// already-answered `USER_INPUT` rather than a new user prompt.
///
/// Genuine user turns append a new `USER_INPUT` step *after* the last
/// `PLANNER_RESPONSE` before `PreInvocation` fires (even if the user typed the
/// exact same words again). Missing or unreadable transcripts fall back to
/// `false` so legitimate prompts are never dropped.
pub(crate) fn agy_is_reactive_wakeup(payload: &Value) -> bool {
    use std::io::BufRead;
    let prompt = payload["lastUserInput"].as_str().or_else(|| payload["prompt"].as_str()).unwrap_or_default().trim();
    if prompt.is_empty() {
        return false;
    }
    let Some(path) = payload["transcriptPath"].as_str().filter(|s| !s.is_empty()) else {
        return false;
    };
    let Ok(f) = std::fs::File::open(path) else {
        return false;
    };
    let mut last_user: Option<(usize, Value)> = None;
    let mut last_planner: Option<usize> = None;
    let mut reader = std::io::BufReader::new(f);
    let mut line = String::new();
    let mut idx = 0usize;
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                if (line.contains("\"USER_INPUT\"") || line.contains("\"PLANNER_RESPONSE\""))
                    && let Ok(v) = serde_json::from_str::<Value>(&line)
                {
                    match v["type"].as_str() {
                        Some("USER_INPUT") => last_user = Some((idx, v)),
                        Some("PLANNER_RESPONSE") => last_planner = Some(idx),
                        _ => {}
                    }
                }
                idx += 1;
            }
            Err(_) => return false,
        }
    }
    let (Some((user_idx, user_val)), Some(planner_idx)) = (last_user, last_planner) else {
        return false;
    };
    planner_idx > user_idx && agy_user_input_matches(&user_val, prompt)
}

/// The memory the hub handed this hook, if any (`crate::memory`).
fn context_in(bytes: &[u8]) -> Option<String> {
    serde_json::from_slice::<Value>(bytes).ok()?["context"].as_str().map(str::to_string).filter(|c| !c.trim().is_empty())
}

/// What the hook prints. Claude Code and Codex read `hookSpecificOutput`.
/// Antigravity expects a strict protojson object (`injectSteps` with a
/// `systemMessage`, or `{}`). Pi's extension reads `{"context": ...}` on
/// stdout and injects it in `before_agent_start`.
fn output(agent: &str, event: &str, context: Option<&str>) -> Option<String> {
    match (agent, event, context) {
        ("claude-code" | "codex", "SessionStart" | "UserPromptSubmit", Some(c)) => {
            Some(json!({ "hookSpecificOutput": { "hookEventName": event, "additionalContext": c } }).to_string())
        }
        ("agy", "SessionStart" | "PreInvocation", Some(c)) => Some(json!({ "injectSteps": [{ "systemMessage": { "systemMessage": c } }] }).to_string()),
        ("agy", _, _) => Some("{}".into()),
        ("pi", "SessionStart" | "UserPromptSubmit", Some(c)) => Some(json!({ "context": c }).to_string()),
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
    Ok(crate::paths::stable_exe()?.to_string_lossy().into_owned())
}

fn command_with_exe(exe: &str, agent: &str, event: &str) -> String {
    let exe = if exe.contains([' ', '\'', '"']) { format!("'{}'", exe.replace('\'', r"'\''")) } else { exe.to_string() };
    format!("{exe} hook --agent {agent} {event}")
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

/// Add ours for `agent` (or point them at `exe`), leaving every other hook
/// as it was. Our group goes last in each event's list.
fn install_agent_into_with(config: &mut Value, agent: &str, exe: &str) -> Result<()> {
    remove_from(config);
    let root = config.as_object_mut().ok_or_else(|| anyhow!("settings isn't a JSON object"))?;
    let hooks = root.entry("hooks").or_insert_with(|| json!({})).as_object_mut().ok_or_else(|| anyhow!("hooks isn't an object"))?;
    for ev in EVENTS {
        let list = hooks.entry(ev).or_insert_with(|| json!([]));
        list.as_array_mut()
            .ok_or_else(|| anyhow!("hooks.{ev} isn't a list"))?
            .push(json!({ "hooks": [{ "type": "command", "command": command_with_exe(exe, agent, ev), "timeout": HOOK_TIMEOUT }] }));
    }
    Ok(())
}

/// Add ours for `agent` (or point them at this `wh`), leaving every other hook
/// as it was. Our group goes last in each event's list.
fn install_agent_into(config: &mut Value, agent: &str) -> Result<()> {
    install_agent_into_with(config, agent, &wh_exe()?)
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
fn install_agy_into_with(config: &mut Value, exe: &str) -> Result<()> {
    let root = config.as_object_mut().ok_or_else(|| anyhow!("hooks.json isn't a JSON object"))?;
    let mut wh = serde_json::Map::new();
    for ev in AGY_EVENTS {
        wh.insert(ev.to_string(), json!([{ "type": "command", "command": command_with_exe(exe, "agy", ev), "timeout": HOOK_TIMEOUT }]));
    }
    root.insert("wheelhouse".into(), Value::Object(wh));
    Ok(())
}

fn install_agy_into(config: &mut Value) -> Result<()> {
    install_agy_into_with(config, &wh_exe()?)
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
        // Stop's output isn't context; no memory, nothing; unknown agents, nothing.
        assert_eq!(output("claude-code", "Stop", c), None);
        assert_eq!(output("claude-code", "SessionStart", None), None);
        assert_eq!(output("unknown", "SessionStart", c), None);
        // Pi's extension reads `{"context": ...}` on SessionStart and UserPromptSubmit.
        let pi_out: Value = serde_json::from_str(&output("pi", "SessionStart", c).unwrap()).unwrap();
        assert_eq!(pi_out["context"], text);
        let pi_prompt: Value = serde_json::from_str(&output("pi", "UserPromptSubmit", c).unwrap()).unwrap();
        assert_eq!(pi_prompt["context"], text);
        assert_eq!(output("pi", "Stop", c), None);
        assert_eq!(output("pi", "SessionStart", None), None);
        // Antigravity uses strict protojson `injectSteps` with a `systemMessage`, or `{}`.
        let agy_start: Value = serde_json::from_str(&output("agy", "SessionStart", c).unwrap()).unwrap();
        assert_eq!(agy_start["injectSteps"][0]["systemMessage"]["systemMessage"], text);
        let agy_pre: Value = serde_json::from_str(&output("agy", "PreInvocation", c).unwrap()).unwrap();
        assert_eq!(agy_pre["injectSteps"][0]["systemMessage"]["systemMessage"], text);
        assert_eq!(output("agy", "SessionStart", None).as_deref(), Some("{}"));
        assert_eq!(output("agy", "PreInvocation", None).as_deref(), Some("{}"));
        assert_eq!(output("agy", "Stop", c).as_deref(), Some("{}"));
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

    fn write_agy_meta_db(db: &Path, fields: &[(u64, &str)]) {
        if let Some(p) = db.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        let mut blob = Vec::new();
        for (field_num, val) in fields {
            let tag = (*field_num << 3) | 2;
            let mut v = tag;
            loop {
                let mut b = (v & 0x7f) as u8;
                v >>= 7;
                if v != 0 {
                    b |= 0x80;
                }
                blob.push(b);
                if v == 0 {
                    break;
                }
            }
            let bytes = val.as_bytes();
            let mut ln = bytes.len() as u64;
            loop {
                let mut b = (ln & 0x7f) as u8;
                ln >>= 7;
                if ln != 0 {
                    b |= 0x80;
                }
                blob.push(b);
                if ln == 0 {
                    break;
                }
            }
            blob.extend_from_slice(bytes);
        }
        let c = rusqlite::Connection::open(db).unwrap();
        c.execute_batch("CREATE TABLE IF NOT EXISTS trajectory_metadata_blob (id TEXT PRIMARY KEY, data BLOB)").unwrap();
        c.execute("INSERT OR REPLACE INTO trajectory_metadata_blob VALUES ('main', ?1)", [blob]).unwrap();
    }

    #[test]
    fn agy_reactive_wakeup_detection_distinguishes_wakeups_from_legitimate_repeats_and_falls_back_safely() {
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-agy-wakeup-{}", crate::control::store::new_id().short())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let tp = dir.0.join("transcript.jsonl");
        let write_lines = |lines: &[Value]| {
            std::fs::write(&tp, lines.iter().map(Value::to_string).collect::<Vec<_>>().join("\n") + "\n").unwrap();
        };

        // 1. First user turn (USER_INPUT with no PLANNER_RESPONSE yet): genuine prompt.
        write_lines(&[json!({
            "step_index": 0,
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "content": "<USER_REQUEST>\nAudit the hook path\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nnow\n</ADDITIONAL_METADATA>"
        })]);
        let mut p = json!({ "conversationId": "conv-1", "invocationNum": 0, "lastUserInput": "Audit the hook path", "transcriptPath": tp });
        prepare_agy_payload_with("PreInvocation", &mut p, None, None, None, None);
        assert!(p.get("wh_reactive_wakeup").is_none(), "first turn must not be marked reactive wakeup: {p}");

        // 2. Reactive wakeup after PLANNER_RESPONSE repeating the same lastUserInput: marked!
        write_lines(&[
            json!({ "step_index": 0, "type": "USER_INPUT", "source": "USER_EXPLICIT", "content": "<USER_REQUEST>\nAudit the hook path\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nnow\n</ADDITIONAL_METADATA>" }),
            json!({ "step_index": 1, "type": "PLANNER_RESPONSE", "status": "DONE", "content": "Running tests in background." }),
            json!({ "step_index": 2, "type": "SYSTEM_MESSAGE", "content": "[Message] sender=conv-1/task-5 content=done" }),
        ]);
        let mut p = json!({ "conversationId": "conv-1", "invocationNum": 0, "lastUserInput": "Audit the hook path", "transcriptPath": tp });
        prepare_agy_payload_with("PreInvocation", &mut p, None, None, None, None);
        assert_eq!(p["wh_reactive_wakeup"].as_bool(), Some(true), "reactive wakeup must be marked: {p}");

        // 3. Reactive wakeup after a compact-truncated USER_INPUT (>4KB): still marked!
        let head = "A".repeat(250);
        let middle = "M".repeat(500);
        let tail = "Z".repeat(250);
        let full_prompt = format!("{head}{middle}{tail}");
        write_lines(&[
            json!({
                "step_index": 0,
                "type": "USER_INPUT",
                "source": "USER_EXPLICIT",
                "truncated_fields": ["content"],
                "content": format!("<USER_REQUEST>\n{head}\n<truncated 500 bytes>\n{tail}\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nnow\n</ADDITIONAL_METADATA>")
            }),
            json!({ "step_index": 1, "type": "PLANNER_RESPONSE", "status": "DONE", "content": "Working on it." }),
        ]);
        let mut p = json!({ "conversationId": "conv-1", "invocationNum": 0, "lastUserInput": full_prompt, "transcriptPath": tp });
        prepare_agy_payload_with("PreInvocation", &mut p, None, None, None, None);
        assert_eq!(p["wh_reactive_wakeup"].as_bool(), Some(true), "truncated USER_INPUT reactive wakeup must be marked: {p}");

        // 4. Legitimate repeated user prompt ("Continue" twice in a row): fresh USER_INPUT after PLANNER_RESPONSE -> NOT marked!
        write_lines(&[
            json!({ "step_index": 0, "type": "USER_INPUT", "source": "USER_EXPLICIT", "content": "<USER_REQUEST>\nContinue\n</USER_REQUEST>" }),
            json!({ "step_index": 1, "type": "PLANNER_RESPONSE", "status": "DONE", "content": "Step 1 done." }),
            json!({ "step_index": 2, "type": "USER_INPUT", "source": "USER_EXPLICIT", "content": "<USER_REQUEST>\nContinue\n</USER_REQUEST>" }),
        ]);
        let mut p = json!({ "conversationId": "conv-1", "invocationNum": 0, "lastUserInput": "Continue", "transcriptPath": tp });
        prepare_agy_payload_with("PreInvocation", &mut p, None, None, None, None);
        assert!(p.get("wh_reactive_wakeup").is_none(), "legitimate repeated prompt must record: {p}");

        // 5. A GENERIC tool output containing literal "PLANNER_RESPONSE" after USER_INPUT does not fool the scanner.
        write_lines(&[
            json!({ "step_index": 0, "type": "USER_INPUT", "source": "USER_EXPLICIT", "content": "<USER_REQUEST>\nCheck grep\n</USER_REQUEST>" }),
            json!({ "step_index": 1, "type": "GENERIC", "content": "match: \"PLANNER_RESPONSE\"" }),
        ]);
        let mut p = json!({ "conversationId": "conv-1", "invocationNum": 0, "lastUserInput": "Check grep", "transcriptPath": tp });
        prepare_agy_payload_with("PreInvocation", &mut p, None, None, None, None);
        assert!(p.get("wh_reactive_wakeup").is_none(), "GENERIC output mentioning PLANNER_RESPONSE is not a planner step: {p}");

        // 6. Different new prompt even if transcript has older PLANNER_RESPONSE > USER_INPUT (flush-lag safety): NOT marked!
        write_lines(&[
            json!({ "step_index": 0, "type": "USER_INPUT", "source": "USER_EXPLICIT", "content": "<USER_REQUEST>\nOld prompt\n</USER_REQUEST>" }),
            json!({ "step_index": 1, "type": "PLANNER_RESPONSE", "status": "DONE", "content": "Done." }),
        ]);
        let mut p = json!({ "conversationId": "conv-1", "invocationNum": 0, "lastUserInput": "Brand new prompt", "transcriptPath": tp });
        prepare_agy_payload_with("PreInvocation", &mut p, None, None, None, None);
        assert!(p.get("wh_reactive_wakeup").is_none(), "different prompt text must not be skipped: {p}");

        // 7. Missing transcriptPath, nonexistent file, or corrupt content fall back safely to recording.
        let mut no_path = json!({ "conversationId": "conv-1", "invocationNum": 0, "lastUserInput": "Hello" });
        prepare_agy_payload_with("PreInvocation", &mut no_path, None, None, None, None);
        assert!(no_path.get("wh_reactive_wakeup").is_none());

        let mut missing_file = json!({ "conversationId": "conv-1", "invocationNum": 0, "lastUserInput": "Hello", "transcriptPath": dir.0.join("does-not-exist.jsonl") });
        prepare_agy_payload_with("PreInvocation", &mut missing_file, None, None, None, None);
        assert!(missing_file.get("wh_reactive_wakeup").is_none());

        std::fs::write(&tp, "not valid json\n{broken\n").unwrap();
        let mut corrupt = json!({ "conversationId": "conv-1", "invocationNum": 0, "lastUserInput": "Hello", "transcriptPath": tp });
        prepare_agy_payload_with("PreInvocation", &mut corrupt, None, None, None, None);
        assert!(corrupt.get("wh_reactive_wakeup").is_none());
    }

    #[test]
    fn agy_subagent_detection_catches_db_transcript_env_and_payload_while_allowing_root_and_new_sessions() {
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-agy-sub-{}", crate::control::store::new_id().short())));
        let root_dir = dir.0.join("antigravity-cli");
        let root_id = "11111111-1111-1111-1111-111111111111";
        let sub_id = "22222222-2222-2222-2222-222222222222";
        let new_root_id = "33333333-3333-3333-3333-333333333333";

        // Write real-shaped Antigravity conversation DBs:
        // root_id has field 6 == root_id (no field 5).
        // sub_id has field 5 == root_id and field 6 == root_id.
        // new_root_id has field 6 == new_root_id (e.g. /clear or fresh agy in same pane).
        write_agy_meta_db(&root_dir.join(format!("conversations/{root_id}.db")), &[(6, root_id), (7, "file:///Users/you/git/api")]);
        write_agy_meta_db(&root_dir.join(format!("conversations/{sub_id}.db")), &[(5, root_id), (6, root_id), (7, "file:///Users/you/git/api")]);
        write_agy_meta_db(&root_dir.join(format!("conversations/{new_root_id}.db")), &[(6, new_root_id), (7, "file:///Users/you/git/api")]);

        // 1. Subagent SessionStart detected via DB even BEFORE transcript.jsonl exists on disk.
        let sub_tp = root_dir.join(format!("brain/{sub_id}/.system_generated/logs/transcript.jsonl"));
        let mut p = json!({ "conversationId": sub_id, "transcriptPath": sub_tp });
        prepare_agy_payload_with("SessionStart", &mut p, None, None, None, None);
        assert_eq!(p["wh_subagent"].as_bool(), Some(true), "subagent DB must flag SessionStart before transcript exists: {p}");
        assert!(crate::memory::is_subagent_hook(&p));

        // 2. Root conversation SessionStart and genuine new root session are NOT flagged as subagents.
        let root_tp = root_dir.join(format!("brain/{root_id}/.system_generated/logs/transcript.jsonl"));
        let mut p_root = json!({ "conversationId": root_id, "transcriptPath": root_tp });
        prepare_agy_payload_with("SessionStart", &mut p_root, Some(root_id), Some(root_id), None, None);
        assert!(!crate::memory::is_subagent_hook(&p_root), "root conversation must not be flagged: {p_root}");

        let new_tp = root_dir.join(format!("brain/{new_root_id}/.system_generated/logs/transcript.jsonl"));
        let mut p_new = json!({ "conversationId": new_root_id, "transcriptPath": new_tp });
        prepare_agy_payload_with("SessionStart", &mut p_new, None, None, None, None);
        assert!(!crate::memory::is_subagent_hook(&p_new), "genuine new root session must not be flagged: {p_new}");

        // 3. Legacy/fake DB blob with file:// URI in field 6 is never mistaken for a rootConversationId.
        let fake_id = "44444444-4444-4444-4444-444444444444";
        write_agy_meta_db(&root_dir.join(format!("conversations/{fake_id}.db")), &[(6, "file:///Users/you/git/api")]);
        let fake_tp = root_dir.join(format!("brain/{fake_id}/.system_generated/logs/transcript.jsonl"));
        let mut p_fake = json!({ "conversationId": fake_id, "transcriptPath": fake_tp });
        prepare_agy_payload_with("SessionStart", &mut p_fake, None, None, None, None);
        assert!(!crate::memory::is_subagent_hook(&p_fake), "file:// URI in field 6 must not flag subagent: {p_fake}");

        // 4. Transcript fallback (no DB): catches [Message] sender=<parent> on line 0 OR line 1 after a SessionStart hook step.
        let no_db_tp = dir.0.join("sub-transcript.jsonl");
        std::fs::write(
            &no_db_tp,
            [
                json!({ "step_index": 0, "type": "SYSTEM_MESSAGE", "content": "The following system message was injected by a SessionStart hook:" }),
                json!({ "step_index": 1, "type": "SYSTEM_MESSAGE", "content": format!("<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-28T19:40:29Z sender={root_id} content=Do work\n</SYSTEM_MESSAGE>") }),
            ]
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
                + "\n",
        )
        .unwrap();
        let mut p_t = json!({ "conversationId": "sub-no-db", "transcriptPath": no_db_tp });
        prepare_agy_payload_with("Stop", &mut p_t, None, None, None, None);
        assert_eq!(p_t["wh_subagent"].as_bool(), Some(true), "transcript fallback must catch subagent even after line-0 SessionStart step: {p_t}");

        // 5. Root transcript with background task sender (<cid>/task-57) is NOT a subagent.
        let task_tp = dir.0.join("root-task.jsonl");
        std::fs::write(
            &task_tp,
            [
                json!({ "step_index": 0, "type": "USER_INPUT", "content": "<USER_REQUEST>\nRun cargo test\n</USER_REQUEST>" }),
                json!({ "step_index": 1, "type": "SYSTEM_MESSAGE", "content": format!("[Message] sender={root_id}/task-57 content=finished") }),
            ]
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
                + "\n",
        )
        .unwrap();
        let mut p_task = json!({ "conversationId": root_id, "transcriptPath": task_tp });
        prepare_agy_payload_with("Stop", &mut p_task, None, None, None, None);
        assert!(!crate::memory::is_subagent_hook(&p_task), "background task message must not mark root as subagent: {p_task}");

        // 6. Env var signal: matching ANTIGRAVITY_CONVERSATION_ID with different ANTIGRAVITY_ROOT_CONVERSATION_ID flags subagent;
        //    ambient mismatched ANTIGRAVITY_CONVERSATION_ID does not falsely flag an unrelated root conversation.
        let mut p_env = json!({ "conversationId": "sub-env" });
        prepare_agy_payload_with("SessionStart", &mut p_env, Some("sub-env"), Some(root_id), None, None);
        assert_eq!(p_env["wh_subagent"].as_bool(), Some(true));

        let mut p_ambient = json!({ "conversationId": "other-root" });
        prepare_agy_payload_with("SessionStart", &mut p_ambient, Some(root_id), Some(root_id), None, None);
        assert!(!crate::memory::is_subagent_hook(&p_ambient), "unrelated ambient ANTIGRAVITY_CONVERSATION_ID must not falsely flag: {p_ambient}");

        // 7. Explicit payload fields (parentConversationId / rootConversationId != conversationId).
        assert!(crate::memory::is_subagent_hook(&json!({ "conversationId": "sub-1", "parentConversationId": "root-1" })));
        assert!(crate::memory::is_subagent_hook(&json!({ "conversationId": "sub-1", "rootConversationId": "root-1" })));
        assert!(!crate::memory::is_subagent_hook(&json!({ "conversationId": "root-1", "rootConversationId": "root-1" })));
    }

    #[test]
    fn extract_agy_user_request_ignores_closing_tag_in_trailing_system_message() {
        let content = "<USER_REQUEST>\nFix the hook bug\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\ntime: now\n</ADDITIONAL_METADATA>\n<SYSTEM_MESSAGE>\nMemory mentioned </USER_REQUEST> tag\n</SYSTEM_MESSAGE>";
        assert_eq!(extract_agy_user_request(content), "Fix the hook bug");
    }

    #[test]
    fn codex_subagent_detection_checks_state_sqlite_and_explicit_fields() {
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-codex-sub-{}", crate::control::store::new_id().short())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let db = rusqlite::Connection::open(dir.0.join("state_5.sqlite")).unwrap();
        db.execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY, source TEXT NOT NULL)").unwrap();
        db.execute("INSERT INTO threads (id, source) VALUES ('t-root', 'cli')", []).unwrap();
        db.execute("INSERT INTO threads (id, source) VALUES ('t-sub', '{\"subagent\":{\"thread_spawn\":{\"parent_thread_id\":\"t-root\"}}}')", []).unwrap();
        drop(db);

        let mut p_root = json!({ "thread_id": "t-root", "prompt": "Ship it" });
        prepare_codex_payload_with(&mut p_root, &dir.0);
        assert!(!crate::memory::is_subagent_hook(&p_root), "root codex thread must not be flagged: {p_root}");

        let mut p_sub = json!({ "thread_id": "t-sub", "prompt": "Subagent task" });
        prepare_codex_payload_with(&mut p_sub, &dir.0);
        assert_eq!(p_sub["wh_subagent"].as_bool(), Some(true), "codex thread_spawn subagent must be flagged: {p_sub}");
        assert!(crate::memory::is_subagent_hook(&p_sub));

        // Explicit payload fields catch Codex subagents even without local DB.
        assert!(crate::memory::is_subagent_hook(&json!({ "thread_id": "t-sub", "parent_thread_id": "t-root" })));
        assert!(crate::memory::is_subagent_hook(&json!({ "thread_id": "t-sub", "source": { "subagent": { "thread_spawn": { "parent_thread_id": "t-root" } } } })));
        assert!(!crate::memory::is_subagent_hook(&json!({ "thread_id": "t-root", "parent_thread_id": "t-root" })));
    }

    #[test]
    fn all_four_harnesses_write_stable_homebrew_opt_exe() {
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-hooks-opt-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        let bin = dir.join("Cellar/wheelhouse/0.2.0/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("wh"), "").unwrap();
        std::fs::create_dir_all(dir.join("opt")).unwrap();
        std::os::unix::fs::symlink("../Cellar/wheelhouse/0.2.0", dir.join("opt/wheelhouse")).unwrap();

        let stable = crate::paths::stable_exe_for(&bin.join("wh")).to_string_lossy().into_owned();
        assert!(stable.ends_with("opt/wheelhouse/bin/wh") && !stable.contains("Cellar"), "{stable}");

        // 1. Claude Code
        let mut claude = json!({});
        install_agent_into_with(&mut claude, "claude-code", &stable).unwrap();
        for ev in EVENTS {
            let cmd = claude["hooks"][ev][0]["hooks"][0]["command"].as_str().unwrap();
            assert!(cmd.contains("opt/wheelhouse/bin/wh") && !cmd.contains("Cellar"), "claude {ev}: {cmd}");
        }

        // 2. Codex
        let mut codex = json!({});
        install_agent_into_with(&mut codex, "codex", &stable).unwrap();
        for ev in EVENTS {
            let cmd = codex["hooks"][ev][0]["hooks"][0]["command"].as_str().unwrap();
            assert!(cmd.contains("opt/wheelhouse/bin/wh") && !cmd.contains("Cellar"), "codex {ev}: {cmd}");
        }

        // 3. Antigravity
        let mut agy = json!({});
        install_agy_into_with(&mut agy, &stable).unwrap();
        for ev in AGY_EVENTS {
            let cmd = agy["wheelhouse"][ev][0]["command"].as_str().unwrap();
            assert!(cmd.contains("opt/wheelhouse/bin/wh") && !cmd.contains("Cellar"), "agy {ev}: {cmd}");
        }

        // 4. Pi
        let pi_dir = dir.join("pi-agent");
        std::fs::create_dir_all(&pi_dir).unwrap();
        let pi_file = install_pi(&pi_dir, &stable).unwrap().unwrap();
        let pi_text = std::fs::read_to_string(&pi_file).unwrap();
        assert!(pi_text.contains("opt/wheelhouse/bin/wh") && !pi_text.contains("Cellar"), "pi: {pi_text}");
    }
}
