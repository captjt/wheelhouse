//! The subagents of a docket's agents: what each reviewer, checker, Build
//! agent or other agent on the docket spawned, read live from Claude Code's,
//! Codex's, Antigravity's, and Pi's own files.
//!
//! The docket's record names its agents: each `claim` has the agent's app,
//! host, block, and folder, and hook-tracked agents also carry their session.
//! From there:
//!
//! - Claude Code keeps a session's subagents beside it, in
//!   `~/.claude/projects/<folder>/<session>/subagents/agent-<id>.jsonl`, with
//!   an `agent-<id>.meta.json` (its type, task, parent, model, and finish flag).
//! - Codex keeps threads and spawn edges in its state database; `thread_spawn`
//!   subagents link to their parent thread, and plain or `.zst` rollouts carry
//!   completion events and last words.
//! - Antigravity keeps each conversation in
//!   `~/.gemini/antigravity-cli/conversations/<id>.db` and `brain/<id>/`; a
//!   subagent's first transcript line names its caller (`sender=<id>`), even
//!   when the child ran in another folder or worktree.
//! - Pi has no built-in subagent runtime; extension-driven `subagent` tool
//!   calls/results and subagent `usage` entries are parsed from the parent
//!   session JSONL, and plain Pi sessions report extension-only tracking.
//!
//! Claims whose `host` names a remote worker (`worker:<label>`) are skipped by
//! local disk and database scanners so another Mac's work never matches local
//! files by folder.

use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use crate::record::Entry;
use crate::review::agentcli;

/// A session that began this long before its claim is still the claim's
/// (the claim is written once the pane is up).
const SLACK: i64 = 120;
/// Activity window (seconds) for inferring a subagent is still running while
/// its parent claim is active.
const ACTIVE_WINDOW: i64 = 120;
/// Grace window (seconds) after a parent claim is released for still-writing
/// subagents before treating quiet non-finished work as stopped.
const RELEASED_WRITE_GRACE: i64 = 60;
/// How much of a plain Codex rollout's end is read for its state and last words.
const TAIL: u64 = 512 * 1024;
/// Maximum line length accepted by bounded streaming rollout and session readers.
const MAX_LINE: usize = 16 << 20;
/// Last words are clipped to this many characters.
const LAST_CHARS: usize = 600;
/// Maximum serialized JSON bytes for a single persisted `kind: "subagents"`
/// entry `data` or wire `EventBody::Subagents` event (well under 64 KiB).
pub const RECORD_ENTRY_MAX_BYTES: usize = 48 * 1024;
/// Maximum serialized JSON bytes for `Inventory.subagents` on a worker exchange.
pub const INVENTORY_SUBAGENTS_MAX_BYTES: usize = 128 * 1024;
/// Capability note returned on Pi sessions with no extension-logged subagents.
pub const PI_TRACKING_NOTE: &str = "Pi doesn't record subagents natively unless an extension logs them.";

/// Canonical harness name used by subagent records and scanners.
pub fn normalize_app(app: &str) -> Option<&'static str> {
    match app {
        "claude-code" | "claude" => Some("claude"),
        "codex" => Some("codex"),
        "agy" | "antigravity" => Some("agy"),
        "pi" => Some("pi"),
        _ => None,
    }
}

/// Label of this hub's embedded worker, when enrolled.
pub fn local_worker_label(c: &rusqlite::Connection) -> Option<String> {
    crate::control::store::embedded_worker(c).ok().flatten().and_then(|wid| crate::control::store::worker(c, wid).ok().flatten()).map(|w| w.label)
}

/// One agent on the docket, from its claims.
#[derive(Debug, Clone, PartialEq)]
pub struct Claim {
    pub app: String,
    pub label: String,
    pub cwd: PathBuf,
    pub session: Option<String>,
    pub host: Option<String>,
    pub block: Option<String>,
    /// The review round it worked on, if it's a reviewer or checker.
    pub round: Option<i64>,
    pub from: i64,
    pub until: Option<i64>,
}

/// Whether `host` names a remote worker or remote host whose transcripts live on another Mac.
pub fn is_remote_host(host: Option<&str>, local_worker: Option<&str>) -> bool {
    let Some(h) = host.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    if h == "local" {
        return false;
    }
    if let Some(label) = h.strip_prefix("worker:") {
        return local_worker.is_none_or(|local| local != label);
    }
    h.starts_with("rex:") || h.starts_with("herdr:")
}

/// Parent claim liveness used to resolve non-terminal subagent states.
#[derive(Debug, Clone, Copy, Default)]
struct ParentLiveness {
    active: bool,
    until: Option<i64>,
    /// True when the hub's live mirror confirms every open pane for this
    /// session is currently idle or done at its prompt.
    pane_idle: bool,
}

impl ParentLiveness {
    #[cfg(test)]
    fn active_now() -> Self {
        Self { active: true, until: None, pane_idle: false }
    }
}

/// Resolve a subagent's display state from terminal markers, harness live
/// state, recent file activity, and parent claim liveness.
fn resolve_state(explicit_terminal: Option<&'static str>, harness_running: bool, last_activity: Option<i64>, background: bool, parent: ParentLiveness, now: i64) -> &'static str {
    if let Some(st) = explicit_terminal {
        return st;
    }
    if !parent.active && parent.until.is_some_and(|u| now > u + SLACK) {
        if last_activity.is_some_and(|l| now - l < RELEASED_WRITE_GRACE) {
            return "running";
        }
        return if background { "idle" } else { "stopped" };
    }
    if harness_running {
        return "running";
    }
    if !background && parent.pane_idle {
        return "idle";
    }
    if last_activity.is_some_and(|l| now - l < ACTIVE_WINDOW) {
        return "running";
    }
    "idle"
}

fn epoch(at: &str) -> Option<i64> {
    crate::time::parse(at).map(|t| t.unix_timestamp())
}

fn rfc3339(secs: i64) -> Option<String> {
    time::OffsetDateTime::from_unix_timestamp(secs).ok()?.format(&time::format_description::well_known::Rfc3339).ok()
}

/// The docket's agents, from its record: each claim, until its pane's
/// release. A docket a hook opened, session and all, before its pane was
/// seen names the agent in `open`, and no `claim` follows: that `open` is
/// its claim. One opened without a session isn't: matched by its folder,
/// it would take the sessions of every other pane there.
pub fn claims(entries: &[Entry]) -> Vec<Claim> {
    let mut out: Vec<Claim> = Vec::new();
    for e in entries {
        let d = &e.data;
        match e.kind.as_str() {
            "open" | "claim" => {
                let a = &d["agent"];
                if !a.is_object() || (e.kind == "open" && d["session"].as_str().is_none_or(str::is_empty)) {
                    continue;
                }
                let Some(app) = a["app"].as_str().and_then(normalize_app) else { continue };
                let Some(cwd) = a["cwd"].as_str().filter(|c| !c.is_empty()) else { continue };
                let Some(from) = epoch(&e.at) else { continue };
                let label = d["role"].as_str().or(a["pane"].as_str()).unwrap_or(app).to_string();
                let session = d["session"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
                let host = a["host"].as_str().filter(|h| !h.is_empty()).map(str::to_string);
                let block = a["block"].as_str().filter(|b| !b.is_empty()).map(str::to_string);
                out.push(Claim { app: app.into(), label, cwd: crate::paths::expand(cwd), session, host, block, round: d["round"].as_i64(), from, until: None });
            }
            "release" => {
                let (Some(b), Some(at)) = (d["block"].as_str(), epoch(&e.at)) else { continue };
                if let Some(c) = out.iter_mut().rev().find(|c| c.block.as_deref() == Some(b) && c.until.is_none()) {
                    c.until = Some(at);
                }
            }
            _ => {}
        }
    }
    out
}

/// Of the local claims in `cwd` for `app`, the one a session that began at `t`
/// belongs to: the latest that started before it (with slack), if it still
/// held the pane then.
fn owner<'a>(claims: &'a [Claim], app: &str, cwd: &Path, t: i64, local_worker: Option<&str>) -> Option<&'a Claim> {
    claims
        .iter()
        .filter(|c| !is_remote_host(c.host.as_deref(), local_worker) && c.app == app && c.cwd == cwd && c.session.is_none() && c.from - SLACK <= t)
        .max_by_key(|c| c.from)
        .filter(|c| c.until.is_none_or(|u| t <= u + SLACK))
}

/// The review round under way in `cwd` at `t`: the latest local claim's there.
fn round_at(claims: &[Claim], app: &str, cwd: &Path, t: i64, local_worker: Option<&str>) -> Option<i64> {
    claims
        .iter()
        .filter(|c| !is_remote_host(c.host.as_deref(), local_worker) && c.app == app && c.cwd == cwd && c.round.is_some() && c.from - SLACK <= t)
        .max_by_key(|c| c.from)
        .and_then(|c| c.round)
}

/// Compute liveness for one local `(app, session)` from the claims holding it.
fn session_liveness(claims: &[Claim], app: &str, session: &str, cwd: &Path, local_worker: Option<&str>, live_panes: &HashMap<String, String>) -> ParentLiveness {
    let local = |c: &&Claim| !is_remote_host(c.host.as_deref(), local_worker);
    let named: Vec<&Claim> = claims.iter().filter(local).filter(|c| c.app == app && c.session.as_deref() == Some(session)).collect();
    let held: Vec<&Claim> = if !named.is_empty() { named } else { claims.iter().filter(local).filter(|c| c.app == app && c.session.is_none() && c.cwd == cwd).collect() };
    let active = held.iter().any(|c| c.until.is_none());
    let until = if active { None } else { held.iter().filter_map(|c| c.until).max() };
    let open_states: Vec<&str> = held.iter().filter(|c| c.until.is_none()).filter_map(|c| c.block.as_deref().and_then(|b| live_panes.get(b)).map(String::as_str)).collect();
    let pane_idle = !open_states.is_empty() && open_states.iter().all(|st| matches!(*st, "idle" | "done" | "waiting"));
    ParentLiveness { active, until, pane_idle }
}

// ---- Tree ordering ----

/// Sort an agent's subagents in depth-first parent-to-child order.
/// Direct children of `root_session` are ordered by `started_at`, each
/// immediately followed by its own children sorted by `started_at`. Orphans
/// (whose parent is absent or cyclic) are preserved cleanly at the end.
fn order_tree(root_session: &str, mut subs: Vec<Value>) -> Vec<Value> {
    subs.sort_by(|a, b| {
        let sa = a["started_at"].as_str().unwrap_or("");
        let sb = b["started_at"].as_str().unwrap_or("");
        sa.cmp(sb).then_with(|| a["id"].as_str().unwrap_or("").cmp(b["id"].as_str().unwrap_or("")))
    });
    let mut by_parent: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, sub) in subs.iter().enumerate() {
        let parent = sub["parent"].as_str().unwrap_or(root_session).to_string();
        by_parent.entry(parent).or_default().push(idx);
    }

    fn dfs(parent: &str, depth: i64, subs: &[Value], by_parent: &HashMap<String, Vec<usize>>, visited: &mut [bool], out: &mut Vec<Value>) {
        let Some(children) = by_parent.get(parent) else { return };
        for &idx in children {
            if visited[idx] {
                continue;
            }
            visited[idx] = true;
            let mut item = subs[idx].clone();
            item["depth"] = json!(depth);
            let id = item["id"].as_str().unwrap_or_default().to_string();
            out.push(item);
            if !id.is_empty() && depth < 8 {
                dfs(&id, depth + 1, subs, by_parent, visited, out);
            }
        }
    }

    let mut visited = vec![false; subs.len()];
    let mut out = Vec::with_capacity(subs.len());
    dfs(root_session, 1, &subs, &by_parent, &mut visited, &mut out);

    // Append any orphans whose parent isn't in the tree, preserving their own subtrees.
    for idx in 0..subs.len() {
        if visited[idx] {
            continue;
        }
        visited[idx] = true;
        let item = subs[idx].clone();
        let depth = item["depth"].as_i64().filter(|&d| d >= 1).unwrap_or(1);
        let id = item["id"].as_str().unwrap_or_default().to_string();
        out.push(item);
        if !id.is_empty() && depth < 8 {
            dfs(&id, depth + 1, &subs, &by_parent, &mut visited, &mut out);
        }
    }
    out
}

// ---- Claude Code ----

#[derive(Clone, Default)]
struct ClaudeRead {
    tokens: i64,
    first: Option<String>,
    last: Option<String>,
    words: Option<String>,
    handback: Option<String>,
    model: Option<String>,
}

type Cache = HashMap<PathBuf, (u64, Option<SystemTime>, ClaudeRead)>;

fn cache() -> &'static Mutex<Cache> {
    static C: OnceLock<Mutex<Cache>> = OnceLock::new();
    C.get_or_init(Mutex::default)
}

/// A Claude Code transcript's tokens, first and last times, model, plain text,
/// and `SubagentHandback` message; read again only when the file changed.
fn claude_read(path: &Path) -> ClaudeRead {
    let meta = std::fs::metadata(path).ok();
    let (len, mtime) = (meta.as_ref().map_or(0, |m| m.len()), meta.and_then(|m| m.modified().ok()));
    if let Some((l, m, r)) = cache().lock().unwrap_or_else(|e| e.into_inner()).get(path)
        && *l == len
        && *m == mtime
    {
        return r.clone();
    }
    let mut r = ClaudeRead::default();
    let mut seen = HashSet::new();
    if let Ok(f) = std::fs::File::open(path) {
        for line in std::io::BufReader::new(f).lines().map_while(Result::ok) {
            if line.len() > MAX_LINE {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            if let Some(t) = v["timestamp"].as_str() {
                r.first.get_or_insert_with(|| t.to_string());
                r.last = Some(t.to_string());
            }
            if v["type"] != "assistant" {
                continue;
            }
            let m = &v["message"];
            if let Some(model) = m["model"].as_str().filter(|x| x.starts_with("claude-")) {
                r.model = Some(model.to_string());
            }
            let mut plain_parts = Vec::new();
            for block in m["content"].as_array().into_iter().flatten() {
                match block["type"].as_str() {
                    Some("text") => {
                        if let Some(t) = block["text"].as_str() {
                            plain_parts.push(t);
                        }
                    }
                    Some("tool_use") if block["name"] == "SubagentHandback" => {
                        if let Some(msg) = block["input"]["message"].as_str().filter(|s| !s.trim().is_empty()) {
                            r.handback = Some(msg.to_string());
                        }
                    }
                    _ => {}
                }
            }
            let text = plain_parts.join("\n");
            if !text.trim().is_empty() {
                r.words = Some(text);
            }
            let u = &m["usage"];
            if !u.is_null() && m["id"].as_str().is_none_or(|id| seen.insert(id.to_string())) {
                let n = |k: &str| u[k].as_i64().unwrap_or(0);
                r.tokens += n("input_tokens") + n("cache_read_input_tokens") + n("cache_creation_input_tokens") + n("output_tokens");
            }
        }
    }
    cache().lock().unwrap_or_else(|e| e.into_inner()).insert(path.to_path_buf(), (len, mtime, r.clone()));
    r
}

/// Where a Claude Code session's subagents are: beside it in its folder's
/// project, or (a session resumed elsewhere) in whichever project has it.
fn claude_subagent_dir(claude_root: &Path, cwd: &Path, session: &str) -> Option<PathBuf> {
    let d = claude_project_in(claude_root, cwd).join(session).join("subagents");
    if d.is_dir() {
        return Some(d);
    }
    std::fs::read_dir(claude_root).ok()?.filter_map(Result::ok).map(|e| e.path().join(session).join("subagents")).find(|p| p.is_dir())
}

fn claude_project_in(claude_root: &Path, cwd: &Path) -> PathBuf {
    let s: String = cwd.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    claude_root.join(s)
}

/// Claude Code sessions that began in `cwd` from `from` (seconds) on; a
/// folder's listing is read once into `listings`.
fn claude_sessions(listings: &mut HashMap<PathBuf, Vec<(String, i64)>>, claude_root: &Path, cwd: &Path, from: i64) -> Vec<(String, i64)> {
    let all = listings.entry(cwd.to_path_buf()).or_insert_with(|| claude_listing(claude_root, cwd));
    all.iter().filter(|(_, t)| *t >= from).cloned().collect()
}

/// Every Claude Code session in `cwd`'s project, with when it began.
fn claude_listing(claude_root: &Path, cwd: &Path) -> Vec<(String, i64)> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(claude_project_in(claude_root, cwd)).into_iter().flatten().flatten() {
        let p = e.path();
        if p.extension().is_none_or(|x| x != "jsonl") {
            continue;
        }
        let Some(id) = p.file_stem().and_then(|s| s.to_str()).map(str::to_string) else { continue };
        let born = e.metadata().ok().and_then(|m| m.created().or_else(|_| m.modified()).ok());
        let Some(t) = born.and_then(|b| b.duration_since(SystemTime::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64) else { continue };
        out.push((id, t));
    }
    out
}

fn claude_depth(id: &str, parent_of: &HashMap<String, Option<String>>) -> i64 {
    let mut depth = 1i64;
    let mut cur = id;
    let mut seen = HashSet::new();
    seen.insert(cur);
    while let Some(Some(p)) = parent_of.get(cur) {
        if !seen.insert(p.as_str()) {
            break;
        }
        depth += 1;
        cur = p.as_str();
        if depth >= 8 {
            break;
        }
    }
    depth
}

fn claude_model(meta: &Value, transcript_model: Option<&str>) -> Option<String> {
    fn non_inherit(v: &Value) -> Option<&str> {
        v.as_str().map(str::trim).filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("inherit"))
    }
    let raw = non_inherit(&meta["model"]).or(transcript_model).or_else(|| non_inherit(&meta["pickedEffortModel"]))?;
    Some(agentcli::claude_model_name(raw).unwrap_or_else(|| raw.to_string()))
}

fn claude_subagents(dir: &Path, session: &str, now: i64, parent: ParentLiveness) -> Vec<Value> {
    let mut items: Vec<(String, PathBuf, Value)> = Vec::new();
    let mut parent_of: HashMap<String, Option<String>> = HashMap::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else { continue };
        let Some(id) = name.strip_prefix("agent-").and_then(|n| n.strip_suffix(".jsonl")) else { continue };
        let meta: Value = std::fs::read_to_string(dir.join(format!("agent-{id}.meta.json"))).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let pid = meta["parentAgentId"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
        parent_of.insert(id.to_string(), pid);
        items.push((id.to_string(), p, meta));
    }
    let mut out = Vec::with_capacity(items.len());
    for (id, p, meta) in items {
        let r = claude_read(&p);
        let last = r.last.as_deref().and_then(epoch);
        let explicit = (meta["finished"] == true).then_some("done");
        let background = meta["requestShape"] == "background";
        let state = resolve_state(explicit, false, last, background, parent, now);
        let model = claude_model(&meta, r.model.as_deref());
        let parent_id = meta["parentAgentId"].as_str().filter(|s| !s.is_empty());
        let chain_depth = claude_depth(&id, &parent_of);
        let depth = if parent_id.is_some() { chain_depth } else { meta["spawnDepth"].as_i64().filter(|&d| d >= 1).unwrap_or(chain_depth) };
        let words = r.handback.as_deref().or(r.words.as_deref()).map(clip);
        out.push(json!({
            "id": id,
            "name": meta["agentType"].as_str().unwrap_or("subagent"),
            "task": meta["description"],
            "model": model,
            "effort": Value::Null,
            "state": state,
            "tokens": r.tokens,
            "started_at": r.first,
            "last_at": r.last,
            "words": words,
            "depth": depth,
            "parent": parent_id.unwrap_or(session),
            "background": background,
        }));
    }
    out
}

// ---- Codex ----

#[derive(Clone, Default, Debug, PartialEq)]
struct CodexTail {
    state: Option<&'static str>,
    words: Option<String>,
}

type CodexTailCache = HashMap<PathBuf, (u64, Option<SystemTime>, CodexTail)>;

fn codex_tail_cache() -> &'static Mutex<CodexTailCache> {
    static C: OnceLock<Mutex<CodexTailCache>> = OnceLock::new();
    C.get_or_init(Mutex::default)
}

fn codex_tail_line(tail: &mut CodexTail, line: &str) {
    if !line.contains("\"event_msg\"") {
        return;
    }
    let Ok(v) = serde_json::from_str::<Value>(line) else { return };
    let p = &v["payload"];
    match (v["type"].as_str(), p["type"].as_str()) {
        (Some("event_msg"), Some("task_complete")) => {
            tail.state = Some("done");
            if let Some(m) = p["last_agent_message"].as_str().filter(|s| !s.trim().is_empty()) {
                tail.words = Some(m.to_string());
            }
        }
        (Some("event_msg"), Some("turn_aborted")) => tail.state = Some("stopped"),
        (Some("event_msg"), Some("task_started")) => tail.state = None,
        (Some("event_msg"), Some("agent_message")) => {
            if let Some(m) = p["message"].as_str().filter(|s| !s.trim().is_empty()) {
                tail.words = Some(m.to_string());
            }
        }
        _ => {}
    }
}

/// Stream lines from a Codex rollout (plain or decompressed `.zst`) with a
/// `MAX_LINE` bound so huge tool outputs are skipped without buffering whole.
fn parse_codex_stream(mut from: impl BufRead) -> CodexTail {
    let mut tail = CodexTail::default();
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let mut long = false;
        let mut got_any = false;
        loop {
            let chunk = match from.fill_buf() {
                Ok([]) => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return tail,
                Ok(c) => c,
            };
            got_any = true;
            let (take, end) = match chunk.iter().position(|b| *b == b'\n') {
                Some(i) => (i + 1, true),
                None => (chunk.len(), false),
            };
            if !long && buf.len() + take <= MAX_LINE {
                buf.extend_from_slice(&chunk[..take]);
            } else {
                long = true;
                buf.clear();
            }
            from.consume(take);
            if end {
                break;
            }
        }
        if !got_any {
            break;
        }
        if long || buf.is_empty() {
            continue;
        }
        let line = String::from_utf8_lossy(&buf);
        codex_tail_line(&mut tail, &line);
    }
    tail
}

/// The end of a Codex rollout (plain `.jsonl` or archived `.zst`): whether its
/// last turn completed or aborted, and its last words. Cached by `(path, len, mtime)`.
fn codex_tail(rollout: &str) -> (Option<&'static str>, Option<String>) {
    let p = Path::new(rollout);
    let (actual, compressed) = if p.is_file() {
        (p.to_path_buf(), rollout.ends_with(".zst"))
    } else if !rollout.ends_with(".zst") {
        let z = PathBuf::from(format!("{rollout}.zst"));
        if z.is_file() { (z, true) } else { return (None, None) }
    } else {
        return (None, None);
    };
    let meta = std::fs::metadata(&actual).ok();
    let (len, mtime) = (meta.as_ref().map_or(0, |m| m.len()), meta.and_then(|m| m.modified().ok()));
    if let Some((l, m, t)) = codex_tail_cache().lock().unwrap_or_else(|e| e.into_inner()).get(&actual)
        && *l == len
        && *m == mtime
    {
        return (t.state, t.words.clone());
    }
    let parsed = if compressed {
        let Ok(mut child) = std::process::Command::new("zstd")
            .arg("-dcq")
            .arg(&actual)
            .env("PATH", crate::review::github::command_path())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            return (None, None);
        };
        let tail = child.stdout.take().map(|out| parse_codex_stream(std::io::BufReader::new(out))).unwrap_or_default();
        if !child.wait().is_ok_and(|s| s.success()) {
            return (None, None);
        }
        tail
    } else {
        let Ok(mut f) = std::fs::File::open(&actual) else { return (None, None) };
        let mut skip_partial = false;
        if len > TAIL {
            let _ = f.seek(SeekFrom::Start(len.saturating_sub(TAIL)));
            skip_partial = true;
        }
        let mut reader = std::io::BufReader::new(f);
        if skip_partial {
            let mut discard = Vec::new();
            let _ = reader.read_until(b'\n', &mut discard);
        }
        parse_codex_stream(reader)
    };
    codex_tail_cache().lock().unwrap_or_else(|e| e.into_inner()).insert(actual, (len, mtime, parsed.clone()));
    (parsed.state, parsed.words)
}

/// Codex threads that began in `cwd` from `from` (seconds) on, skipping
/// subagents. Every folder's are read at once into `listings`, the first
/// time: one pass over Codex's threads rather than one for each claim.
fn codex_threads(conn: &rusqlite::Connection, listings: &mut Option<HashMap<PathBuf, Vec<(String, i64)>>>, cwd: &Path, from: i64) -> Vec<(String, i64)> {
    let all = listings.get_or_insert_with(|| {
        let mut by: HashMap<PathBuf, Vec<(String, i64)>> = HashMap::new();
        let rows: Vec<(String, String, i64)> = conn
            .prepare("select cwd, id, created_at from threads where source not like '{%'")
            .and_then(|mut st| st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect())
            .unwrap_or_default();
        for (cwd, id, t) in rows {
            by.entry(PathBuf::from(cwd)).or_default().push((id, t));
        }
        by
    });
    all.get(cwd).into_iter().flatten().filter(|(_, t)| *t >= from).cloned().collect()
}

/// Child thread statuses from `thread_spawn_edges` (empty on older Codex DBs lacking the table).
fn codex_edges(conn: &rusqlite::Connection, parent: &str) -> HashMap<String, String> {
    conn.prepare("select child_thread_id, status from thread_spawn_edges where parent_thread_id = ?1")
        .and_then(|mut st| st.query_map([parent], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?.collect::<rusqlite::Result<HashMap<_, _>>>())
        .unwrap_or_default()
}

fn map_codex_edge_status(status: &str) -> (Option<&'static str>, bool) {
    match status.to_ascii_lowercase().as_str() {
        "completed" => (Some("done"), false),
        "failed" | "stopped" | "interrupted" | "errored" | "cancelled" | "canceled" => (Some("stopped"), false),
        "running" | "blocked" | "in_progress" => (None, true),
        _ => (None, false),
    }
}

/// Every `thread_spawn` subagent under `thread`, nested ones too (`depth` counts up).
/// Skips `other` (`guardian_review`, `memory_consolidation`, `compact`) and `review` threads.
fn codex_subagents(conn: &rusqlite::Connection, thread: &str, now: i64, parent: ParentLiveness, depth: i64, seen: &mut HashSet<String>, out: &mut Vec<Value>) {
    if depth > 4 || !seen.insert(thread.to_string()) {
        return;
    }
    let sql_with_col = "select id, agent_nickname, coalesce(json_extract(source, '$.subagent.thread_spawn.agent_path'), agent_path), agent_role, model, reasoning_effort, tokens_used, created_at, updated_at, rollout_path, title
                        from threads where source like '{\"subagent\"%' and json_valid(source) and json_extract(source, '$.subagent.thread_spawn.parent_thread_id') = ?1 order by created_at";
    let sql_legacy = "select id, agent_nickname, json_extract(source, '$.subagent.thread_spawn.agent_path'), agent_role, model, reasoning_effort, tokens_used, created_at, updated_at, rollout_path, title
                      from threads where source like '{\"subagent\"%' and json_valid(source) and json_extract(source, '$.subagent.thread_spawn.parent_thread_id') = ?1 order by created_at";
    type Row = (String, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>, i64, i64, i64, String, String);
    let query = |sql: &str| -> rusqlite::Result<Vec<Row>> {
        let mut st = conn.prepare(sql)?;
        let mapped = st.query_map([thread], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?)))?;
        mapped.collect()
    };
    let rows = query(sql_with_col).or_else(|_| query(sql_legacy)).unwrap_or_default();
    let edges = codex_edges(conn, thread);
    for (id, nick, path, role, model, effort, tokens, created, updated, rollout, title) in rows {
        let (rollout_state, words) = codex_tail(&rollout);
        let (edge_terminal, edge_running) = edges.get(&id).map(|s| map_codex_edge_status(s)).unwrap_or((None, false));
        let explicit = rollout_state.or(edge_terminal);
        let state = resolve_state(explicit, edge_running, Some(updated), false, parent, now);
        let role = path.as_deref().map(|p| p.trim_start_matches("/root/").trim_start_matches('/').to_string()).filter(|p| !p.is_empty()).or(role);
        let model = model.as_deref().filter(|m| !m.is_empty()).map(crate::usage::codex_model_name);
        out.push(json!({
            "id": id,
            "name": nick.unwrap_or_else(|| "subagent".into()),
            "task": role,
            "title": (!title.is_empty()).then_some(title),
            "model": model,
            "effort": effort,
            "state": state,
            "tokens": tokens,
            "started_at": rfc3339(created),
            "last_at": rfc3339(updated),
            "words": words.as_deref().map(clip),
            "depth": depth,
            "parent": thread,
        }));
        codex_subagents(conn, &id, now, parent, depth + 1, seen, out);
    }
}

// ---- Antigravity ----

/// Folders' session listings, read once for a run of dockets: Claude
/// Code's projects, Codex's threads, and Antigravity's conversations.
#[derive(Default)]
struct Listings {
    claude: HashMap<PathBuf, Vec<(String, i64)>>,
    codex: Option<HashMap<PathBuf, Vec<(String, i64)>>>,
    /// Antigravity's conversations in a folder, updated since the time
    /// kept beside them: a recap's hundreds of dockets in a few folders
    /// look through its conversations once a folder, not once a docket.
    agy: HashMap<PathBuf, (i64, Vec<agentcli::AgyConversation>)>,
    /// Cross-folder parent -> children map across all Antigravity transcripts.
    agy_children: Option<HashMap<String, Vec<agentcli::AgyConversation>>>,
}

/// How much further back than asked a folder's Antigravity conversations
/// are listed the first time, so the next (older) docket's ask is served
/// from the listing.
const AGY_AHEAD: i64 = 30 * 86400;

/// `cwd`'s Antigravity conversations updated since `since`, listed once
/// per folder (again only for an ask from further back).
fn agy_listing(listings: &mut Listings, agy_root: &Path, cwd: &Path, since: i64) -> Vec<agentcli::AgyConversation> {
    let fresh = listings.agy.get(cwd).is_some_and(|(from, _)| *from <= since);
    if !fresh {
        let from = since.saturating_sub(AGY_AHEAD);
        listings.agy.insert(cwd.to_path_buf(), (from, agentcli::agy_conversations(agy_root, cwd, from)));
    }
    listings.agy.get(cwd).map(|(_, all)| all.iter().filter(|c| c.updated >= since).cloned().collect()).unwrap_or_default()
}

/// Every subagent under `conversation` (nested ones too), using the cross-folder
/// parent -> children index so subagents in other worktrees or workspaces are found.
#[allow(clippy::too_many_arguments)]
fn agy_subagents(
    root: &Path,
    children_index: &HashMap<String, Vec<agentcli::AgyConversation>>,
    conversation: &str,
    now: i64,
    parent: ParentLiveness,
    depth: i64,
    seen: &mut HashSet<String>,
    out: &mut Vec<Value>,
) {
    if depth > 4 || !seen.insert(conversation.to_string()) {
        return;
    }
    let Some(kids) = children_index.get(conversation) else { return };
    let caller = agentcli::agy_read(root, conversation);
    for c in kids {
        let r = agentcli::agy_read(root, &c.id);
        // Its task is the prompt it was invoked with: the call that sent it
        // says its role and type.
        let task = agy_task(root, &c.id);
        let call = task.as_deref().and_then(|t| caller.invoked.iter().find(|(p, _, _)| p.trim() == t.trim()));
        let last = r.last.as_deref().and_then(epoch).unwrap_or(c.updated);
        let explicit = if r.stopped {
            Some("stopped")
        } else if r.finished {
            Some("done")
        } else {
            None
        };
        let state = resolve_state(explicit, false, Some(last), false, parent, now);
        // Prefer the last `send_message` addressed to this subagent's caller
        // over empty or boilerplate trailing `PLANNER_RESPONSE` text.
        let sent_to_caller = r.sent_messages.iter().rev().find(|(to, _)| to == conversation).map(|(_, msg)| msg.as_str());
        let words = sent_to_caller.or(r.words.as_deref()).map(clip);
        out.push(json!({
            "id": c.id,
            "name": call.and_then(|(_, _, ty)| ty.clone()).unwrap_or_else(|| "subagent".into()),
            "task": call.and_then(|(_, role, _)| role.clone()).or_else(|| task.as_deref().map(clip)),
            "model": r.model,
            "effort": r.effort,
            "state": state,
            "tokens": r.tokens.iter().sum::<i64>(),
            "started_at": r.first.or_else(|| rfc3339(c.created)),
            "last_at": r.last.or_else(|| rfc3339(c.updated)),
            "words": words,
            "depth": depth,
            "parent": conversation,
        }));
        agy_subagents(root, children_index, &c.id, now, parent, depth + 1, seen, out);
    }
}

/// The prompt a subagent was invoked with: its first step,
/// `[Message] … sender=<id> … content=<prompt>`.
fn agy_task(root: &Path, id: &str) -> Option<String> {
    let f = std::fs::File::open(agentcli::agy_transcript(root, id)).ok()?;
    let mut first = String::new();
    let _ = std::io::BufReader::new(f.take(1 << 20)).read_line(&mut first);
    let v: Value = serde_json::from_str(&first).ok()?;
    let c = v["content"].as_str()?;
    let body = &c[c.find(" content=")? + " content=".len()..];
    Some(body.split("</SYSTEM_MESSAGE>").next().unwrap_or(body).trim().to_string())
}

// ---- Pi ----

struct PiSubagentTarget {
    agent: String,
    task: Option<String>,
}

struct PiSubagentCall {
    id: String,
    started_at: Option<String>,
    targets: Vec<PiSubagentTarget>,
}

struct PiSubagentResult {
    last_at: Option<String>,
    is_error: bool,
    details: Value,
    content_text: Option<String>,
}

fn pi_targets_from_args(args: &Value) -> Vec<PiSubagentTarget> {
    let parsed;
    let obj = if let Some(s) = args.as_str() {
        parsed = serde_json::from_str::<Value>(s).unwrap_or(Value::Null);
        &parsed
    } else {
        args
    };
    let read_one = |v: &Value| {
        let agent = v["agent"].as_str().filter(|s| !s.trim().is_empty()).unwrap_or("subagent").to_string();
        let task = v["task"].as_str().filter(|s| !s.trim().is_empty()).map(str::to_string);
        PiSubagentTarget { agent, task }
    };
    if let Some(tasks) = obj["tasks"].as_array().filter(|a| !a.is_empty()) {
        return tasks.iter().map(read_one).collect();
    }
    if let Some(chain) = obj["chain"].as_array().filter(|a| !a.is_empty()) {
        return chain.iter().map(read_one).collect();
    }
    if obj.is_object() {
        return vec![read_one(obj)];
    }
    vec![PiSubagentTarget { agent: "subagent".into(), task: None }]
}

fn pi_usage_tokens(u: &Value) -> i64 {
    if !u.is_object() {
        return 0;
    }
    let n = |k: &str| u[k].as_i64().or_else(|| u[k].as_str().and_then(|s| s.parse().ok())).unwrap_or(0).clamp(0, 100_000_000);
    n("input") + n("cacheRead") + n("cacheWrite") + n("output")
}

fn pi_text_from_content(content: &Value) -> Option<String> {
    if let Some(s) = content.as_str().filter(|s| !s.trim().is_empty()) {
        return Some(s.to_string());
    }
    let joined = content.as_array()?.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n");
    (!joined.trim().is_empty()).then_some(joined)
}

fn pi_last_words_from_messages(messages: &Value) -> Option<String> {
    let mut last = None;
    for msg in messages.as_array().into_iter().flatten() {
        if msg["role"] != "assistant" {
            continue;
        }
        if let Some(t) = pi_text_from_content(&msg["content"]) {
            last = Some(t);
        }
    }
    last
}

/// Extension-recorded subagents from a Pi session JSONL:
/// - `subagent` tool calls + `toolResult` (`details.results` `SingleResult[]`)
/// - In-flight `subagent` tool calls without a matching `toolResult` yet
/// - Standalone `{"type": "usage", "kind": "subagent"}` entries not covered by tool results
fn pi_subagents(path: &Path, session: &str, now: i64, parent: ParentLiveness) -> Vec<Value> {
    let Ok(f) = std::fs::File::open(path) else { return Vec::new() };
    let mut calls: Vec<PiSubagentCall> = Vec::new();
    let mut results: HashMap<String, PiSubagentResult> = HashMap::new();
    let mut usage_subs: Vec<Value> = Vec::new();

    for line in std::io::BufReader::new(f).lines().map_while(Result::ok) {
        if line.len() > MAX_LINE || (!line.contains("\"subagent\"") && !line.contains("\"toolResult\"")) {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        let ts = v["timestamp"].as_str().map(str::to_string);
        match v["type"].as_str() {
            Some("message") => {
                let m = &v["message"];
                match m["role"].as_str() {
                    Some("assistant") => {
                        for block in m["content"].as_array().into_iter().flatten() {
                            if block["type"] == "toolCall" && block["name"] == "subagent" {
                                let id = block["id"].as_str().filter(|s| !s.is_empty()).map(str::to_string).unwrap_or_else(|| format!("pi-call-{}", calls.len()));
                                let targets = pi_targets_from_args(&block["arguments"]);
                                calls.push(PiSubagentCall { id, started_at: ts.clone(), targets });
                            }
                        }
                    }
                    Some("toolResult") => {
                        let tool_name = m["toolName"].as_str().or_else(|| v["toolName"].as_str());
                        if tool_name != Some("subagent") {
                            continue;
                        }
                        let Some(call_id) = m["toolCallId"].as_str().or_else(|| v["toolCallId"].as_str()).filter(|s| !s.is_empty()) else {
                            continue;
                        };
                        let details = if m["details"].is_object() { m["details"].clone() } else { v["details"].clone() };
                        let is_error = m["isError"] == true || v["isError"] == true;
                        let content_text = pi_text_from_content(&m["content"]);
                        results.insert(call_id.to_string(), PiSubagentResult { last_at: ts, is_error, details, content_text });
                    }
                    _ => {}
                }
            }
            Some("usage") if v["kind"] == "subagent" => {
                usage_subs.push(v);
            }
            _ => {}
        }
    }

    let mut out = Vec::new();
    let mut covered_call_ids: HashSet<String> = HashSet::new();

    for call in &calls {
        if let Some(res) = results.get(&call.id) {
            covered_call_ids.insert(call.id.clone());
            if let Some(arr) = res.details["results"].as_array().filter(|a| !a.is_empty()) {
                for (idx, item) in arr.iter().enumerate() {
                    let sub_id = if arr.len() == 1 { call.id.clone() } else { format!("{}:{idx}", call.id) };
                    let target = call.targets.get(idx);
                    let name = item["agent"].as_str().filter(|s| !s.trim().is_empty()).or_else(|| target.map(|t| t.agent.as_str())).unwrap_or("subagent");
                    let task = item["task"].as_str().filter(|s| !s.trim().is_empty()).map(str::to_string).or_else(|| target.and_then(|t| t.task.clone()));
                    let model = item["model"].as_str().filter(|m| !m.is_empty()).map(agentcli::pi_model_name);
                    let tokens = pi_usage_tokens(&item["usage"]);
                    let (explicit, harness_running) = match item["status"].as_str().map(str::to_ascii_lowercase).as_deref() {
                        Some("completed" | "done") => (Some("done"), false),
                        Some("failed" | "aborted" | "error" | "stopped" | "cancelled" | "canceled") => (Some("stopped"), false),
                        Some("pending" | "running") => (None, true),
                        _ => {
                            let failed = item["exitCode"].as_i64().is_some_and(|c| c != 0) || matches!(item["stopReason"].as_str(), Some("error" | "aborted")) || res.is_error;
                            (Some(if failed { "stopped" } else { "done" }), false)
                        }
                    };
                    let last = res.last_at.as_deref().and_then(epoch).or_else(|| call.started_at.as_deref().and_then(epoch));
                    let state = resolve_state(explicit, harness_running, last, false, parent, now);
                    let words = pi_last_words_from_messages(&item["messages"])
                        .or_else(|| item["errorMessage"].as_str().filter(|s| !s.trim().is_empty()).map(str::to_string))
                        .or_else(|| (arr.len() == 1).then(|| res.content_text.clone()).flatten());
                    out.push(json!({
                        "id": sub_id,
                        "name": name,
                        "task": task,
                        "model": model,
                        "effort": Value::Null,
                        "state": state,
                        "tokens": tokens,
                        "started_at": call.started_at,
                        "last_at": res.last_at.as_ref().or(call.started_at.as_ref()),
                        "words": words.as_deref().map(clip),
                        "depth": 1,
                        "parent": session,
                    }));
                }
            } else {
                let state = if res.is_error { "stopped" } else { "done" };
                for (idx, target) in call.targets.iter().enumerate() {
                    let sub_id = if call.targets.len() == 1 { call.id.clone() } else { format!("{}:{idx}", call.id) };
                    out.push(json!({
                        "id": sub_id,
                        "name": target.agent,
                        "task": target.task,
                        "model": Value::Null,
                        "effort": Value::Null,
                        "state": state,
                        "tokens": 0,
                        "started_at": call.started_at,
                        "last_at": res.last_at.as_ref().or(call.started_at.as_ref()),
                        "words": res.content_text.as_deref().map(clip),
                        "depth": 1,
                        "parent": session,
                    }));
                }
            }
        } else {
            // In-flight `subagent` toolCall with no matching toolResult yet.
            let last = call.started_at.as_deref().and_then(epoch);
            let harness_running = parent.active && !parent.pane_idle;
            let state = resolve_state(None, harness_running, last, false, parent, now);
            for (idx, target) in call.targets.iter().enumerate() {
                let sub_id = if call.targets.len() == 1 { call.id.clone() } else { format!("{}:{idx}", call.id) };
                out.push(json!({
                    "id": sub_id,
                    "name": target.agent,
                    "task": target.task,
                    "model": Value::Null,
                    "effort": Value::Null,
                    "state": state,
                    "tokens": 0,
                    "started_at": call.started_at,
                    "last_at": call.started_at,
                    "words": Value::Null,
                    "depth": 1,
                    "parent": session,
                }));
            }
        }
    }

    // Standalone `{"type": "usage", "kind": "subagent"}` entries not covered by a subagent toolResult.
    for (idx, u) in usage_subs.iter().enumerate() {
        let covered = u["toolCallId"].as_str().is_some_and(|id| covered_call_ids.contains(id));
        if covered {
            continue;
        }
        let id = u["id"].as_str().filter(|s| !s.is_empty()).map(str::to_string).unwrap_or_else(|| format!("usage-{idx}"));
        let name = u["agent"].as_str().filter(|s| !s.trim().is_empty()).unwrap_or("subagent");
        let task = u["note"].as_str().or_else(|| u["task"].as_str()).filter(|s| !s.trim().is_empty());
        let model = u["model"].as_str().filter(|m| !m.is_empty()).map(agentcli::pi_model_name);
        let tokens = pi_usage_tokens(&u["usage"]);
        let ts = u["timestamp"].as_str();
        out.push(json!({
            "id": id,
            "name": name,
            "task": task,
            "model": model,
            "effort": Value::Null,
            "state": "done",
            "tokens": tokens,
            "started_at": ts,
            "last_at": ts,
            "words": Value::Null,
            "depth": 1,
            "parent": session,
        }));
    }

    out
}

fn clip(s: &str) -> String {
    let s = s.trim();
    if s.chars().count() <= LAST_CHARS {
        return s.to_string();
    }
    let mut t: String = s.chars().take(LAST_CHARS).collect();
    t.push('…');
    t
}

// ---- A docket's ----

/// (label, round, cwd, began) of an (app, session).
type Session = (String, Option<i64>, PathBuf, i64);

/// The docket's local agents' sessions, each `(app, session)` once with the
/// claim it belongs to. Remote worker claims (`host: "worker:<other>"`) are
/// never scanned against this Mac's disk or database. Named session claims
/// take precedence over legacy folder+time claims.
#[allow(clippy::too_many_arguments)]
fn collect(
    claims: &[Claim],
    local_worker: Option<&str>,
    claude_root: &Path,
    conn: Option<&rusqlite::Connection>,
    agy_root: &Path,
    pi_root: &Path,
    listings: &mut Listings,
) -> BTreeMap<(String, String), Session> {
    let mut sessions: BTreeMap<(String, String), Session> = BTreeMap::new();
    let mut named_ids: HashSet<(String, String)> = HashSet::new();
    let local_claims: Vec<&Claim> = claims.iter().filter(|c| !is_remote_host(c.host.as_deref(), local_worker)).collect();

    // Pass 1: claims with an explicit session recorded by hooks.
    for c in &local_claims {
        if let Some(s) = &c.session {
            named_ids.insert((c.app.clone(), s.clone()));
            sessions.entry((c.app.clone(), s.clone())).or_insert_with(|| (c.label.clone(), c.round, c.cwd.clone(), c.from));
        }
    }

    // Pass 2: legacy session-less claims matched by folder and time, never stealing a named session.
    let mut put_unnamed = |app: &str, s: String, c: &Claim, t: i64| {
        if named_ids.contains(&(app.to_string(), s.clone())) {
            return;
        }
        sessions.entry((app.to_string(), s)).or_insert_with(|| (c.label.clone(), c.round, c.cwd.clone(), t));
    };

    for c in local_claims.iter().copied().filter(|c| c.app == "claude" && c.session.is_none()) {
        for (s, t) in claude_sessions(&mut listings.claude, claude_root, &c.cwd, c.from - SLACK) {
            if owner(claims, "claude", &c.cwd, t, local_worker).is_some_and(|o| std::ptr::eq(o, c)) {
                put_unnamed("claude", s, c, t);
            }
        }
    }
    if let Some(conn) = conn {
        for c in local_claims.iter().copied().filter(|c| c.app == "codex" && c.session.is_none()) {
            for (s, t) in codex_threads(conn, &mut listings.codex, &c.cwd, c.from - SLACK) {
                if owner(claims, "codex", &c.cwd, t, local_worker).is_some_and(|o| std::ptr::eq(o, c)) {
                    put_unnamed("codex", s, c, t);
                }
            }
        }
    }
    for c in local_claims.iter().copied().filter(|c| c.app == "agy" && c.session.is_none()) {
        let first = local_claims.iter().filter(|x| x.app == "agy" && x.cwd == c.cwd).map(|x| x.from).min().unwrap_or(c.from);
        let all = agy_listing(listings, agy_root, &c.cwd, first - SLACK);
        for x in all.iter().filter(|x| x.parent.is_none() && x.created >= c.from - SLACK) {
            if owner(claims, "agy", &c.cwd, x.created, local_worker).is_some_and(|o| std::ptr::eq(o, c)) {
                put_unnamed("agy", x.id.clone(), c, x.created);
            }
        }
    }
    for c in local_claims.iter().copied().filter(|c| c.app == "pi" && c.session.is_none()) {
        for (s, t) in pi_listing(&agentcli::pi_project(pi_root, &c.cwd)) {
            if t >= c.from - SLACK && owner(claims, "pi", &c.cwd, t, local_worker).is_some_and(|o| std::ptr::eq(o, c)) {
                put_unnamed("pi", s, c, t);
            }
        }
    }
    sessions
}

/// Every Pi session in one of its folders, with when it began.
fn pi_listing(dir: &Path) -> Vec<(String, i64)> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        let Some(id) = agentcli::pi_session_id(&p).filter(|id| plain_id(id)).map(str::to_string) else { continue };
        let born = e.metadata().ok().and_then(|m| m.created().or_else(|_| m.modified()).ok());
        let Some(t) = born.and_then(|b| b.duration_since(SystemTime::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64) else { continue };
        out.push((id, t));
    }
    out
}

/// A transcript a docket's agent wrote, and the span (unix seconds) the
/// docket's claims held its session over: its calls outside that are some
/// other work's. `named`: a claim names the session (not found by folder).
#[derive(Debug, Clone, PartialEq)]
pub struct Transcript {
    pub app: String,
    pub path: PathBuf,
    pub from: i64,
    pub until: Option<i64>,
    pub named: bool,
}

/// A session or conversation id that's only an id: letters, digits, `-`
/// and `_` (never a path).
fn plain_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// What finding many dockets' sessions shares: Codex's database, Claude Code's
/// projects, and Antigravity's cross-folder children index.
pub struct Finder {
    conn: Option<rusqlite::Connection>,
    claude_root: PathBuf,
    agy_root: PathBuf,
    pi_root: PathBuf,
    listings: Listings,
    codex: Option<CodexTree>,
    local_worker: Option<String>,
}

/// Every Codex thread's rollout, and which threads each one spawned.
#[derive(Default)]
struct CodexTree {
    rollout: HashMap<String, String>,
    children: HashMap<String, Vec<String>>,
}

fn codex_tree(conn: &rusqlite::Connection) -> CodexTree {
    let mut t = CodexTree::default();
    let sql = "select id, rollout_path, case when source like '{\"subagent\"%' and json_valid(source) then json_extract(source, '$.subagent.thread_spawn.parent_thread_id') end from threads";
    let rows: Vec<(String, String, Option<String>)> =
        conn.prepare(sql).and_then(|mut st| st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect()).unwrap_or_default();
    for (id, rollout, parent) in rows {
        if let Some(p) = parent {
            t.children.entry(p).or_default().push(id.clone());
        }
        t.rollout.insert(id, rollout);
    }
    t
}

fn claude_projects_root() -> PathBuf {
    crate::paths::home().join(".claude/projects")
}

impl Finder {
    pub fn new() -> Self {
        Finder {
            conn: agentcli::codex_conn(),
            claude_root: claude_projects_root(),
            agy_root: agentcli::agy_home(),
            pi_root: agentcli::pi_sessions_root(),
            listings: Listings::default(),
            codex: None,
            local_worker: None,
        }
    }

    /// Name this hub's embedded worker so its claims stay local while other
    /// workers' claims are skipped.
    pub fn with_local_worker(mut self, label: Option<String>) -> Self {
        self.local_worker = label;
        self
    }

    /// Every file a docket's local agents wrote their model calls to: each
    /// agent's own transcript and its subagents' (including cross-folder
    /// Antigravity children), with the span its claims held the session over.
    pub fn transcripts(&mut self, claims: &[Claim]) -> Vec<Transcript> {
        let sessions = collect(claims, self.local_worker.as_deref(), &self.claude_root, self.conn.as_ref(), &self.agy_root, &self.pi_root, &mut self.listings);
        let mut found: Vec<(String, PathBuf, String)> = Vec::new();
        let mut all = Vec::new();
        for ((app, session), (_, _, cwd, _)) in sessions {
            // Session ids come from agents' hooks: only a plain id names a file.
            if !plain_id(&session) {
                continue;
            }
            found.clear();
            let out = &mut found;
            match app.as_str() {
                "claude" => {
                    let own = claude_project_in(&self.claude_root, &cwd).join(format!("{session}.jsonl"));
                    let Some(own) = (if own.is_file() { Some(own) } else { claude_find(&self.claude_root, &session) }) else { continue };
                    // Its subagents are beside it.
                    let subs = own.with_extension("").join("subagents");
                    out.push(("claude".to_string(), own, session.clone()));
                    for e in std::fs::read_dir(subs).into_iter().flatten().flatten() {
                        let p = e.path();
                        if p.extension().is_some_and(|x| x == "jsonl") {
                            out.push(("claude".into(), p, session.clone()));
                        }
                    }
                }
                "codex" => {
                    let tree = self.codex.get_or_insert_with(|| self.conn.as_ref().map(codex_tree).unwrap_or_default());
                    let mut ids = vec![session.clone()];
                    let mut seen_ids: HashSet<String> = [session.clone()].into_iter().collect();
                    let mut i = 0;
                    // Its subagents, and theirs.
                    while i < ids.len() && ids.len() < 256 {
                        for child in tree.children.get(&ids[i]).into_iter().flatten() {
                            if seen_ids.insert(child.clone()) {
                                ids.push(child.clone());
                            }
                        }
                        i += 1;
                    }
                    out.extend(ids.iter().filter_map(|id| tree.rollout.get(id)).map(|p| ("codex".to_string(), PathBuf::from(p), session.clone())));
                }
                "agy" => {
                    let agy_children = self.listings.agy_children.get_or_insert_with(|| agentcli::agy_children_index(&self.agy_root));
                    let mut ids = vec![session.clone()];
                    let mut seen_ids: HashSet<String> = [session.clone()].into_iter().collect();
                    let mut i = 0;
                    // Its subagents across all workspaces/folders, and theirs.
                    while i < ids.len() && ids.len() < 256 {
                        let id = ids[i].clone();
                        for child in agy_children.get(&id).into_iter().flatten() {
                            if seen_ids.insert(child.id.clone()) {
                                ids.push(child.id.clone());
                            }
                        }
                        i += 1;
                    }
                    out.extend(ids.iter().filter(|id| plain_id(id)).map(|id| ("agy".to_string(), agentcli::agy_transcript(&self.agy_root, id), session.clone())));
                }
                "pi" => {
                    let Some(p) = agentcli::pi_transcript(&self.pi_root, &cwd, &session) else { continue };
                    out.push(("pi".to_string(), p, session.clone()));
                }
                _ => {}
            }
            // The local claims that held it: one naming it, or (a session found by
            // its folder) the session-less ones in that folder.
            let local_worker = self.local_worker.as_deref();
            let held: Vec<&Claim> = claims
                .iter()
                .filter(|c| !is_remote_host(c.host.as_deref(), local_worker) && c.app == app && (c.session.as_deref() == Some(&session) || (c.session.is_none() && c.cwd == cwd)))
                .collect();
            let named = held.iter().any(|c| c.session.is_some());
            let from = held.iter().map(|c| c.from).min().unwrap_or(i64::MIN / 2) - SLACK;
            let until = if held.iter().any(|c| c.until.is_none()) { None } else { held.iter().filter_map(|c| c.until).max().map(|u| u + SLACK) };
            all.extend(found.drain(..).map(|(app, path, _)| Transcript { app, path, from, until, named }));
        }
        all
    }
}

/// A Claude Code session's transcript in whichever project has it (one
/// resumed in another folder).
fn claude_find(claude_root: &Path, session: &str) -> Option<PathBuf> {
    std::fs::read_dir(claude_root).ok()?.filter_map(Result::ok).map(|e| e.path().join(format!("{session}.jsonl"))).find(|p| p.is_file())
}

/// Each of the docket's local agents (one per session) with its subagents,
/// newest agent first; `running`, `total` and `tokens` sum them.
#[allow(dead_code)]
pub fn of(claims: &[Claim]) -> Value {
    of_with(claims, None, &HashMap::new())
}

/// Like [`of`], passing this hub's embedded worker label (if any) and live
/// pane states for host filtering and state resolution.
pub fn of_with(claims: &[Claim], local_worker: Option<&str>, live_panes: &HashMap<String, String>) -> Value {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let conn = agentcli::codex_conn();
    of_with_roots(claims, local_worker, live_panes, now, &claude_projects_root(), conn.as_ref(), &agentcli::agy_home(), &agentcli::pi_sessions_root())
}

#[allow(clippy::too_many_arguments)]
fn of_with_roots(
    claims: &[Claim],
    local_worker: Option<&str>,
    live_panes: &HashMap<String, String>,
    now: i64,
    claude_root: &Path,
    conn: Option<&rusqlite::Connection>,
    agy_root: &Path,
    pi_root: &Path,
) -> Value {
    let mut listings = Listings::default();
    let sessions = collect(claims, local_worker, claude_root, conn, agy_root, pi_root, &mut listings);
    let mut agy_children: Option<HashMap<String, Vec<agentcli::AgyConversation>>> = None;
    let (mut running, mut total, mut tokens) = (0, 0, 0i64);
    let mut agents = Vec::new();
    for ((app, session), (label, round, cwd, began)) in sessions {
        let parent = session_liveness(claims, &app, &session, &cwd, local_worker, live_panes);
        let subs = match app.as_str() {
            "claude" => claude_subagent_dir(claude_root, &cwd, &session).map(|d| claude_subagents(&d, &session, now, parent)).unwrap_or_default(),
            "codex" => {
                let mut v = Vec::new();
                if let Some(conn) = conn {
                    let mut seen = HashSet::new();
                    codex_subagents(conn, &session, now, parent, 1, &mut seen, &mut v);
                }
                v
            }
            "agy" => {
                let index = agy_children.get_or_insert_with(|| agentcli::agy_children_index(agy_root));
                let mut v = Vec::new();
                let mut seen = HashSet::new();
                agy_subagents(agy_root, index, &session, now, parent, 1, &mut seen, &mut v);
                v
            }
            "pi" => agentcli::pi_transcript(pi_root, &cwd, &session).map(|p| pi_subagents(&p, &session, now, parent)).unwrap_or_default(),
            _ => Vec::new(),
        };
        running += subs.iter().filter(|s| s["state"] == "running").count();
        total += subs.len();
        tokens += subs.iter().filter_map(|s| s["tokens"].as_i64()).sum::<i64>();
        // A reviewer's session goes on from round to round: each subagent
        // is the round's whose claim was latest when it started.
        let mut by_round: BTreeMap<Option<i64>, Vec<Value>> = BTreeMap::new();
        for sub in subs {
            let t = sub["started_at"].as_str().and_then(epoch).unwrap_or(began);
            let r = if round.is_some() { round_at(claims, &app, &cwd, t, local_worker).or(round) } else { None };
            by_round.entry(r).or_default().push(sub);
        }
        if by_round.is_empty() {
            by_round.insert(round, Vec::new());
        }
        for (r, subs) in by_round {
            let subs = order_tree(&session, subs);
            let first = subs.iter().filter_map(|x| x["started_at"].as_str().and_then(epoch)).min().unwrap_or(began);
            let mut agent = json!({
                "app": app,
                "label": label,
                "round": r,
                "session": session,
                "cwd": crate::paths::tilde(&cwd.to_string_lossy()),
                "began_at": rfc3339(first),
                "subagents": subs,
            });
            if app == "pi" && agent["subagents"].as_array().is_some_and(Vec::is_empty) {
                agent["tracking"] = json!("extension");
                agent["tracking_note"] = json!(PI_TRACKING_NOTE);
            }
            agents.push(((r.unwrap_or(0), first), agent));
        }
    }
    agents.sort_by_key(|(k, _)| std::cmp::Reverse(*k));
    json!({ "agents": agents.into_iter().map(|(_, a)| a).collect::<Vec<_>>(), "running": running, "total": total, "tokens": tokens })
}

// ---- Record persistence, deduplication, chunking, remote scans, and merge ----

/// Deduplication fingerprint for one finished subagent summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentFingerprint {
    pub state: String,
    pub words: Option<String>,
    pub tokens: i64,
    pub model: Option<String>,
    pub task: Option<String>,
    pub parent: Option<String>,
    pub depth: i64,
}

/// Whether `state` is terminal and eligible for durable record persistence.
pub fn is_terminal_state(state: Option<&str>) -> bool {
    matches!(state, Some("done" | "stopped"))
}

/// Build the deduplication fingerprint for one subagent JSON object.
pub fn fingerprint(sub: &Value) -> SubagentFingerprint {
    SubagentFingerprint {
        state: sub["state"].as_str().unwrap_or("").to_string(),
        words: sub["words"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
        tokens: sub["tokens"].as_i64().unwrap_or(0),
        model: sub["model"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
        task: sub["task"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
        parent: sub["parent"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
        depth: sub["depth"].as_i64().unwrap_or(1),
    }
}

/// Whether `next` should be persisted given the latest recorded fingerprint `prev`.
/// Only terminal states (`done` or `stopped`) are persisted, unchanged items are
/// skipped, and a previously `done` item never regresses to `stopped`.
pub fn should_record(prev: Option<&SubagentFingerprint>, next: &SubagentFingerprint) -> bool {
    if !is_terminal_state(Some(&next.state)) {
        return false;
    }
    let Some(prev) = prev else { return true };
    if prev == next {
        return false;
    }
    if prev.state == "done" && next.state == "stopped" {
        return false;
    }
    true
}

/// Clip long text fields on a subagent summary before persisting or transmitting.
pub fn compact_subagent(mut sub: Value) -> Value {
    if let Some(obj) = sub.as_object_mut() {
        if let Some(w) = obj.get("words").and_then(Value::as_str).map(clip) {
            obj.insert("words".into(), json!(w));
        }
        if let Some(t) = obj.get("task").and_then(Value::as_str).map(clip) {
            obj.insert("task".into(), json!(t));
        }
        if let Some(t) = obj.get("title").and_then(Value::as_str).map(clip) {
            obj.insert("title".into(), json!(t));
        }
    }
    sub
}

/// Latest recorded fingerprint per `(app, session, subagent_id)` across a
/// sequence of `kind: "subagents"` entry `data` objects.
pub fn recorded_fingerprints_from_data<'a>(items: impl IntoIterator<Item = &'a Value>) -> HashMap<(String, String, String), SubagentFingerprint> {
    let mut map = HashMap::new();
    for data in items {
        let Some(app) = data["app"].as_str().and_then(normalize_app) else { continue };
        let Some(session) = data["session"].as_str().filter(|s| !s.is_empty()) else { continue };
        for sub in data["subagents"].as_array().into_iter().flatten() {
            let Some(id) = sub["id"].as_str().filter(|s| !s.is_empty()) else { continue };
            map.insert((app.to_string(), session.to_string(), id.to_string()), fingerprint(sub));
        }
    }
    map
}

/// Latest recorded fingerprint per `(app, session, subagent_id)` across a docket's entries.
pub fn recorded_fingerprints(entries: &[Entry]) -> HashMap<(String, String, String), SubagentFingerprint> {
    recorded_fingerprints_from_data(entries.iter().filter(|e| e.kind == "subagents").map(|e| &e.data))
}

/// Plain English body line for a `kind: "subagents"` entry.
pub fn finished_body(count: usize) -> String {
    if count == 1 { "1 subagent finished".into() } else { format!("{count} subagents finished") }
}

fn shrink_subagent_to_fit(mut sub: Value, budget: usize) -> Value {
    if serde_json::to_vec(&sub).map_or(0, |v| v.len()) <= budget {
        return sub;
    }
    for cap in [240usize, 80, 0] {
        if let Some(obj) = sub.as_object_mut() {
            for field in ["words", "title", "task"] {
                if let Some(s) = obj.get(field).and_then(Value::as_str) {
                    if cap == 0 {
                        obj.insert(field.into(), Value::Null);
                    } else if s.chars().count() > cap {
                        let mut cut: String = s.chars().take(cap).collect();
                        cut.push('…');
                        obj.insert(field.into(), json!(cut));
                    }
                }
            }
        }
        if serde_json::to_vec(&sub).map_or(0, |v| v.len()) <= budget {
            break;
        }
    }
    sub
}

/// Pack `subs` into one or more complete `data` objects cloning `base`, keeping
/// every serialized object at or under `max_bytes` bytes.
pub fn chunk_subagents(base: &Value, subs: Vec<Value>, max_bytes: usize) -> Vec<Value> {
    if subs.is_empty() {
        return Vec::new();
    }
    let make = |items: &[Value]| {
        let mut d = base.clone();
        d["subagents"] = Value::Array(items.to_vec());
        d
    };
    let empty_len = serde_json::to_vec(&make(&[])).map_or(256, |v| v.len());
    let single_budget = max_bytes.saturating_sub(empty_len + 16);

    let mut out = Vec::new();
    let mut cur: Vec<Value> = Vec::new();
    for raw in subs {
        let item = shrink_subagent_to_fit(compact_subagent(raw), single_budget);
        cur.push(item);
        let size = serde_json::to_vec(&make(&cur)).map_or(usize::MAX, |v| v.len());
        if size > max_bytes && cur.len() > 1 {
            let last = cur.pop().expect("cur.len() > 1");
            out.push(make(&cur));
            cur.clear();
            cur.push(last);
        }
    }
    if !cur.is_empty() {
        out.push(make(&cur));
    }
    out
}

/// Pack `subs` into chunks so `base_overhead + serialized_array_len <= max_bytes`.
pub fn chunk_subagent_items(base_overhead: usize, subs: Vec<Value>, max_bytes: usize) -> Vec<Vec<Value>> {
    if subs.is_empty() {
        return Vec::new();
    }
    let single_budget = max_bytes.saturating_sub(base_overhead + 16);
    let mut out = Vec::new();
    let mut cur: Vec<Value> = Vec::new();
    for raw in subs {
        let item = shrink_subagent_to_fit(compact_subagent(raw), single_budget);
        cur.push(item);
        let arr_len = serde_json::to_vec(&cur).map_or(usize::MAX, |v| v.len());
        if base_overhead.saturating_add(arr_len) > max_bytes && cur.len() > 1 {
            let last = cur.pop().expect("cur.len() > 1");
            out.push(std::mem::take(&mut cur));
            cur.push(last);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Bound `Inventory.subagents` to `max_bytes` serialized bytes by dropping oldest
/// subagent items first while preserving attempt metadata.
pub fn trim_inventory_subagents(mut items: Vec<crate::execution::wire::AttemptSubagents>, max_bytes: usize) -> Vec<crate::execution::wire::AttemptSubagents> {
    for item in &mut items {
        for s in &mut item.subagents {
            *s = compact_subagent(s.clone());
        }
    }
    while serde_json::to_vec(&items).map_or(usize::MAX, |v| v.len()) > max_bytes {
        // Trim the largest attempt's oldest finished subagent first, else its oldest subagent.
        let Some((idx, _)) = items.iter().enumerate().filter(|(_, a)| !a.subagents.is_empty()).max_by_key(|(_, a)| a.subagents.len()) else {
            items.pop();
            continue;
        };
        let pos = items[idx].subagents.iter().position(|s| is_terminal_state(s["state"].as_str())).unwrap_or(0);
        items[idx].subagents.remove(pos);
    }
    items
}

/// Local scan result for one active or ending worker attempt (`subagents.v1`).
#[derive(Clone, Debug, PartialEq)]
pub struct AttemptScan {
    pub app: String,
    pub session: Option<String>,
    pub cwd: String,
    pub tracking: Option<String>,
    pub tracking_note: Option<String>,
    pub subagents: Vec<Value>,
}

/// Scan local harness files for one attempt on this Mac (Claude Code, Codex,
/// Antigravity, or Pi).
pub fn scan_attempt(app: &str, session: Option<&str>, cwd: &Path, started_at: i64, active: bool, pane_state: Option<&str>, now: i64) -> Option<AttemptScan> {
    let conn = agentcli::codex_conn();
    scan_attempt_with_roots(app, session, cwd, started_at, active, pane_state, now, &claude_projects_root(), conn.as_ref(), &agentcli::agy_home(), &agentcli::pi_sessions_root())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn scan_attempt_with_roots(
    app: &str,
    session: Option<&str>,
    cwd: &Path,
    started_at: i64,
    active: bool,
    pane_state: Option<&str>,
    now: i64,
    claude_root: &Path,
    conn: Option<&rusqlite::Connection>,
    agy_root: &Path,
    pi_root: &Path,
) -> Option<AttemptScan> {
    let app = normalize_app(app)?;
    let mut listings = Listings::default();
    let resolved_session = match session.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => Some(s.to_string()),
        None => match app {
            "claude" => claude_sessions(&mut listings.claude, claude_root, cwd, started_at - SLACK).into_iter().max_by_key(|(_, t)| *t).map(|(id, _)| id),
            "codex" => conn.and_then(|c| codex_threads(c, &mut listings.codex, cwd, started_at - SLACK).into_iter().max_by_key(|(_, t)| *t).map(|(id, _)| id)),
            "agy" => agy_listing(&mut listings, agy_root, cwd, started_at - SLACK)
                .into_iter()
                .filter(|c| c.parent.is_none() && c.created >= started_at - SLACK)
                .max_by_key(|c| c.created)
                .map(|c| c.id),
            "pi" => pi_listing(&agentcli::pi_project(pi_root, cwd)).into_iter().filter(|(_, t)| *t >= started_at - SLACK).max_by_key(|(_, t)| *t).map(|(id, _)| id),
            _ => None,
        },
    };
    let pane_idle = active && pane_state.is_some_and(|st| matches!(st, "idle" | "done" | "waiting"));
    let parent = ParentLiveness { active, until: if active { None } else { Some(now) }, pane_idle };

    let subs = match resolved_session.as_deref() {
        Some(sid) => {
            let raw = match app {
                "claude" => claude_subagent_dir(claude_root, cwd, sid).map(|d| claude_subagents(&d, sid, now, parent)).unwrap_or_default(),
                "codex" => {
                    let mut v = Vec::new();
                    if let Some(c) = conn {
                        let mut seen = HashSet::new();
                        codex_subagents(c, sid, now, parent, 1, &mut seen, &mut v);
                    }
                    v
                }
                "agy" => {
                    let idx = agentcli::agy_children_index(agy_root);
                    let mut v = Vec::new();
                    let mut seen = HashSet::new();
                    agy_subagents(agy_root, &idx, sid, now, parent, 1, &mut seen, &mut v);
                    v
                }
                "pi" => agentcli::pi_transcript(pi_root, cwd, sid).map(|p| pi_subagents(&p, sid, now, parent)).unwrap_or_default(),
                _ => Vec::new(),
            };
            order_tree(sid, raw).into_iter().map(compact_subagent).collect()
        }
        None => Vec::new(),
    };
    let (tracking, tracking_note) = if app == "pi" && subs.is_empty() { (Some("extension".into()), Some(PI_TRACKING_NOTE.into())) } else { (None, None) };
    Some(AttemptScan { app: app.to_string(), session: resolved_session, cwd: crate::paths::tilde(&cwd.to_string_lossy()), tracking, tracking_note, subagents: subs })
}

/// Overlay `live` fields onto `base`, letting `live` win for state and every
/// non-null / non-empty field while preserving persisted values when `live`
/// lacks them.
fn merge_sub_value(base: Option<Value>, live: Value) -> Value {
    let Some(mut prev) = base else { return live };
    let (Some(pobj), Some(lobj)) = (prev.as_object_mut(), live.as_object()) else { return live };
    for (k, v) in lobj {
        let missing_or_empty = v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty());
        if k == "state" || !missing_or_empty || !pobj.contains_key(k) {
            pobj.insert(k.clone(), v.clone());
        }
    }
    prev
}

/// Reconstruct persisted finished subagent groups from a docket's `kind: "subagents"` entries.
pub fn persisted_from_entries(entries: &[Entry]) -> Value {
    #[derive(Default)]
    struct Bucket {
        app: String,
        label: String,
        round: Option<i64>,
        session: String,
        cwd: String,
        began_at: Option<String>,
        worker: Option<String>,
        subs: BTreeMap<String, Value>,
    }
    let mut buckets: BTreeMap<(String, String, Option<i64>), Bucket> = BTreeMap::new();
    for e in entries.iter().filter(|e| e.kind == "subagents") {
        let d = &e.data;
        let Some(app) = d["app"].as_str().and_then(normalize_app) else { continue };
        let Some(session) = d["session"].as_str().filter(|s| !s.is_empty()) else { continue };
        let round = d["round"].as_i64();
        let worker = d["reported_by"]["label"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| d["host"].as_str().and_then(|h| h.strip_prefix("worker:")).filter(|s| !s.is_empty()))
            .map(str::to_string);
        let b = buckets.entry((app.to_string(), session.to_string(), round)).or_insert_with(|| Bucket {
            app: app.to_string(),
            label: d["label"].as_str().unwrap_or(app).to_string(),
            round,
            session: session.to_string(),
            cwd: d["cwd"].as_str().unwrap_or("").to_string(),
            began_at: d["began_at"].as_str().map(str::to_string).or_else(|| Some(e.at.clone())),
            worker: worker.clone(),
            subs: BTreeMap::new(),
        });
        if let Some(lbl) = d["label"].as_str().filter(|s| !s.trim().is_empty()) {
            b.label = lbl.to_string();
        }
        if let Some(c) = d["cwd"].as_str().filter(|s| !s.trim().is_empty()) {
            b.cwd = c.to_string();
        }
        if b.began_at.is_none()
            && let Some(at) = d["began_at"].as_str()
        {
            b.began_at = Some(at.to_string());
        }
        if worker.is_some() {
            b.worker = worker;
        }
        for sub in d["subagents"].as_array().into_iter().flatten() {
            let Some(id) = sub["id"].as_str().filter(|s| !s.is_empty()) else { continue };
            let prev = b.subs.remove(id);
            b.subs.insert(id.to_string(), merge_sub_value(prev, sub.clone()));
        }
    }
    let mut agents = Vec::new();
    let (mut running, mut total, mut tokens) = (0usize, 0usize, 0i64);
    for (_, b) in buckets {
        let subs = order_tree(&b.session, b.subs.into_values().collect());
        running += subs.iter().filter(|s| s["state"] == "running").count();
        total += subs.len();
        tokens += subs.iter().filter_map(|s| s["tokens"].as_i64()).sum::<i64>();
        let first = subs.iter().filter_map(|x| x["started_at"].as_str().and_then(epoch)).min().or_else(|| b.began_at.as_deref().and_then(epoch)).unwrap_or(0);
        let mut agent = json!({
            "app": b.app,
            "label": b.label,
            "round": b.round,
            "session": b.session,
            "cwd": b.cwd,
            "began_at": b.began_at.or_else(|| rfc3339(first)),
            "subagents": subs,
        });
        if let Some(w) = b.worker {
            agent["worker"] = json!(w);
        }
        agents.push(((b.round.unwrap_or(0), first), agent));
    }
    agents.sort_by_key(|(k, _)| std::cmp::Reverse(*k));
    json!({ "agents": agents.into_iter().map(|(_, a)| a).collect::<Vec<_>>(), "running": running, "total": total, "tokens": tokens })
}

/// Merge persisted record subagents, live local scans, and live remote-worker
/// subagents into the unified `GET /api/dockets/{id}/subagents` payload.
pub fn merge(persisted: Value, live_local: Value, live_remote: &[crate::control::live::RemoteAgentSubagents]) -> Value {
    struct Bucket {
        app: String,
        label: String,
        round: Option<i64>,
        session: Option<String>,
        cwd: String,
        began_at: Option<String>,
        worker: Option<String>,
        tracking: Option<String>,
        tracking_note: Option<String>,
        subs: BTreeMap<String, Value>,
    }
    let mut buckets: BTreeMap<(String, String, Option<i64>), Bucket> = BTreeMap::new();

    let mut fold_agent_value = |a: &Value, is_live: bool| {
        let Some(app) = a["app"].as_str().and_then(normalize_app) else { return };
        let session = a["session"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
        let round = a["round"].as_i64();
        let worker = a["worker"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
        let label = a["label"].as_str().filter(|s| !s.trim().is_empty()).unwrap_or(app).to_string();
        let key_session = session.clone().unwrap_or_else(|| format!("_anon:{}:{label}", worker.as_deref().unwrap_or("local")));
        let b = buckets.entry((app.to_string(), key_session, round)).or_insert_with(|| Bucket {
            app: app.to_string(),
            label: label.clone(),
            round,
            session: session.clone(),
            cwd: a["cwd"].as_str().unwrap_or("").to_string(),
            began_at: a["began_at"].as_str().map(str::to_string),
            worker: worker.clone(),
            tracking: a["tracking"].as_str().map(str::to_string),
            tracking_note: a["tracking_note"].as_str().map(str::to_string),
            subs: BTreeMap::new(),
        });
        if is_live {
            if !label.is_empty() {
                b.label = label;
            }
            if let Some(c) = a["cwd"].as_str().filter(|s| !s.is_empty()) {
                b.cwd = c.to_string();
            }
            if let Some(t) = a["began_at"].as_str() {
                b.began_at = Some(t.to_string());
            }
            if worker.is_some() {
                b.worker = worker;
            }
            if let Some(tr) = a["tracking"].as_str() {
                b.tracking = Some(tr.to_string());
            }
            if let Some(tn) = a["tracking_note"].as_str() {
                b.tracking_note = Some(tn.to_string());
            }
        }
        for sub in a["subagents"].as_array().into_iter().flatten() {
            let Some(id) = sub["id"].as_str().filter(|s| !s.is_empty()) else { continue };
            let prev = b.subs.remove(id);
            b.subs.insert(id.to_string(), merge_sub_value(prev, sub.clone()));
        }
    };

    for a in persisted["agents"].as_array().into_iter().flatten() {
        fold_agent_value(a, false);
    }
    for a in live_local["agents"].as_array().into_iter().flatten() {
        fold_agent_value(a, true);
    }
    for r in live_remote {
        let Some(app) = normalize_app(&r.app) else { continue };
        let key_session = r.session.clone().unwrap_or_else(|| format!("_remote:{}:{}", r.worker, r.label));
        let b = buckets.entry((app.to_string(), key_session, r.round)).or_insert_with(|| Bucket {
            app: app.to_string(),
            label: r.label.clone(),
            round: r.round,
            session: r.session.clone(),
            cwd: r.cwd.clone().unwrap_or_default(),
            began_at: r.began_at.clone(),
            worker: Some(r.worker.clone()),
            tracking: r.tracking.clone(),
            tracking_note: r.tracking_note.clone(),
            subs: BTreeMap::new(),
        });
        b.worker = Some(r.worker.clone());
        if !r.label.trim().is_empty() {
            b.label = r.label.clone();
        }
        if let Some(c) = r.cwd.as_deref().filter(|s| !s.is_empty()) {
            b.cwd = c.to_string();
        }
        if b.began_at.is_none() {
            b.began_at = r.began_at.clone();
        }
        if r.tracking.is_some() {
            b.tracking = r.tracking.clone();
        }
        if r.tracking_note.is_some() {
            b.tracking_note = r.tracking_note.clone();
        }
        for sub in &r.subagents {
            let Some(id) = sub["id"].as_str().filter(|s| !s.is_empty()) else { continue };
            let prev = b.subs.remove(id);
            b.subs.insert(id.to_string(), merge_sub_value(prev, sub.clone()));
        }
    }

    let mut agents = Vec::new();
    let (mut running, mut total, mut tokens) = (0usize, 0usize, 0i64);
    for (_, b) in buckets {
        let root_session = b.session.as_deref().unwrap_or("");
        let subs = order_tree(root_session, b.subs.into_values().collect());
        running += subs.iter().filter(|s| s["state"] == "running").count();
        total += subs.len();
        tokens += subs.iter().filter_map(|s| s["tokens"].as_i64()).sum::<i64>();
        let first = subs.iter().filter_map(|x| x["started_at"].as_str().and_then(epoch)).min().or_else(|| b.began_at.as_deref().and_then(epoch)).unwrap_or(0);
        let mut agent = json!({
            "app": b.app,
            "label": b.label,
            "round": b.round,
            "session": b.session,
            "cwd": b.cwd,
            "began_at": b.began_at.or_else(|| rfc3339(first)),
            "subagents": subs,
        });
        if let Some(w) = b.worker {
            agent["worker"] = json!(w);
        }
        if agent["subagents"].as_array().is_some_and(Vec::is_empty) {
            if let Some(tr) = b.tracking {
                agent["tracking"] = json!(tr);
            } else if b.app == "pi" {
                agent["tracking"] = json!("extension");
            }
            if let Some(tn) = b.tracking_note {
                agent["tracking_note"] = json!(tn);
            } else if b.app == "pi" {
                agent["tracking_note"] = json!(PI_TRACKING_NOTE);
            }
        }
        agents.push(((b.round.unwrap_or(0), first), agent));
    }
    agents.sort_by_key(|(k, _)| std::cmp::Reverse(*k));
    json!({ "agents": agents.into_iter().map(|(_, a)| a).collect::<Vec<_>>(), "running": running, "total": total, "tokens": tokens })
}

struct PendingLocalRecord {
    app: String,
    session: String,
    base: Value,
    subs: Vec<Value>,
}

#[allow(clippy::too_many_arguments)]
fn prepare_local_records(
    entries: &[Entry],
    block: Option<&str>,
    local_worker: Option<&str>,
    live_panes: &HashMap<String, String>,
    now: i64,
    claude_root: &Path,
    conn: Option<&rusqlite::Connection>,
    agy_root: &Path,
    pi_root: &Path,
) -> Vec<PendingLocalRecord> {
    let all_claims = claims(entries);
    let target_claims: Vec<Claim> = match block {
        Some(b) => all_claims.iter().filter(|c| c.block.as_deref() == Some(b) && !is_remote_host(c.host.as_deref(), local_worker)).cloned().collect(),
        None => all_claims.iter().filter(|c| !is_remote_host(c.host.as_deref(), local_worker)).cloned().collect(),
    };
    if target_claims.is_empty() {
        return Vec::new();
    }
    let scanned = of_with_roots(&target_claims, local_worker, live_panes, now, claude_root, conn, agy_root, pi_root);
    let mut recorded = recorded_fingerprints(entries);
    let mut out = Vec::new();
    for agent in scanned["agents"].as_array().into_iter().flatten() {
        let Some(app) = agent["app"].as_str().and_then(normalize_app) else { continue };
        let Some(session) = agent["session"].as_str().filter(|s| !s.is_empty()) else { continue };
        let mut fresh = Vec::new();
        for sub in agent["subagents"].as_array().into_iter().flatten() {
            let compact = compact_subagent(sub.clone());
            let fp = fingerprint(&compact);
            let Some(id) = compact["id"].as_str().filter(|s| !s.is_empty()).map(str::to_string) else { continue };
            let key = (app.to_string(), session.to_string(), id);
            if should_record(recorded.get(&key), &fp) {
                recorded.insert(key, fp);
                fresh.push(compact);
            }
        }
        if fresh.is_empty() {
            continue;
        }
        let matching = target_claims.iter().rev().find(|c| c.app == app && c.session.as_deref() == Some(session)).or_else(|| target_claims.iter().rev().find(|c| c.app == app));
        let mut base = json!({
            "app": app,
            "label": agent["label"],
            "round": agent["round"],
            "session": session,
            "cwd": agent["cwd"],
            "began_at": agent["began_at"],
        });
        if let Some(blk) = block.or_else(|| matching.and_then(|c| c.block.as_deref())) {
            base["block"] = json!(blk);
        }
        if let Some(host) = matching.and_then(|c| c.host.as_deref()) {
            base["host"] = json!(host);
        } else {
            base["host"] = json!("local");
        }
        out.push(PendingLocalRecord { app: app.to_string(), session: session.to_string(), base, subs: fresh });
    }
    out
}

fn append_local_records(core: &mut crate::hub::Core, docket: &str, pending: Vec<PendingLocalRecord>) -> usize {
    if pending.is_empty() || !core.writable(docket) {
        return 0;
    }
    // Re-check against the docket's latest entries under the lock to prevent
    // duplicate entries when Stop hook and pane release race.
    let existing: Vec<Entry> = match core.store.entries(docket) {
        Ok(stored) => stored.iter().filter_map(|s| s.entry().ok()).filter(|e| e.kind == "subagents").collect(),
        Err(_) => return 0,
    };
    let mut recorded = recorded_fingerprints(&existing);
    let mut appended = 0usize;
    for rec in pending {
        let mut still_fresh = Vec::new();
        for sub in rec.subs {
            let fp = fingerprint(&sub);
            let Some(id) = sub["id"].as_str().filter(|s| !s.is_empty()).map(str::to_string) else { continue };
            let key = (rec.app.clone(), rec.session.clone(), id);
            if should_record(recorded.get(&key), &fp) {
                recorded.insert(key, fp);
                still_fresh.push(sub);
            }
        }
        if still_fresh.is_empty() {
            continue;
        }
        for chunk in chunk_subagents(&rec.base, still_fresh, RECORD_ENTRY_MAX_BYTES) {
            let count = chunk["subagents"].as_array().map_or(0, Vec::len);
            if count == 0 {
                continue;
            }
            match core.append(docket, "subagents", &crate::hub::Who::Hub, Some(finished_body(count)), chunk) {
                Ok(_) => appended += 1,
                Err(e) => say!("subagents: recording on {docket}: {e:#}"),
            }
        }
    }
    appended
}

/// Capture newly finished local subagents for `docket` (optionally scoped to
/// `block`) off the hub lock and persist at most one compact entry per turn.
pub async fn capture_local_async(shared: crate::hub::Shared, docket: String, block: Option<String>) {
    let snapshot = {
        let core = shared.lock();
        if !core.writable(&docket) {
            return;
        }
        let Ok(Some(st)) = core.store.state(&docket) else { return };
        let Ok(stored) = core.store.entries(&docket) else { return };
        let entries: Vec<Entry> = stored.iter().filter_map(|s| s.entry().ok()).filter(|e| matches!(e.kind.as_str(), "open" | "claim" | "release" | "subagents")).collect();
        let local_worker = local_worker_label(core.store.conn());
        let mut live_panes = HashMap::new();
        for a in st.agents_on() {
            if let Some(live) = crate::agents::live(&core, &a.agent.block) {
                live_panes.insert(a.agent.block.clone(), live.state);
            }
        }
        (entries, local_worker, live_panes)
    };
    let (entries, local_worker, live_panes) = snapshot;
    let blk = block.clone();
    let pending = tokio::task::spawn_blocking(move || {
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        let conn = agentcli::codex_conn();
        prepare_local_records(
            &entries,
            blk.as_deref(),
            local_worker.as_deref(),
            &live_panes,
            now,
            &claude_projects_root(),
            conn.as_ref(),
            &agentcli::agy_home(),
            &agentcli::pi_sessions_root(),
        )
    })
    .await
    .unwrap_or_default();
    if pending.is_empty() {
        return;
    }
    let mut core = shared.lock();
    let _ = append_local_records(&mut core, &docket, pending);
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn capture_local_with_roots(
    core: &mut crate::hub::Core,
    docket: &str,
    block: Option<&str>,
    now: i64,
    claude_root: &Path,
    conn: Option<&rusqlite::Connection>,
    agy_root: &Path,
    pi_root: &Path,
) -> usize {
    if !core.writable(docket) {
        return 0;
    }
    let Ok(stored) = core.store.entries(docket) else { return 0 };
    let entries: Vec<Entry> = stored.iter().filter_map(|s| s.entry().ok()).filter(|e| matches!(e.kind.as_str(), "open" | "claim" | "release" | "subagents")).collect();
    let local_worker = local_worker_label(core.store.conn());
    let pending = prepare_local_records(&entries, block, local_worker.as_deref(), &HashMap::new(), now, claude_root, conn, agy_root, pi_root);
    append_local_records(core, docket, pending)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(kind: &str, at: &str, data: Value) -> Entry {
        serde_json::from_value(json!({ "v": 1, "docket": "D-1", "kind": kind, "at": at, "actor": { "type": "hub", "id": "hub@local" }, "data": data })).unwrap()
    }

    #[test]
    fn a_records_claims_name_its_agents_until_their_panes_close() {
        let es = [
            entry(
                "claim",
                "2026-11-20T13:31:20Z",
                json!({ "source": "wheelhouse", "role": "codex reviewer", "agent": { "app": "codex", "host": "local", "block": "b1", "pane": "storefront-793", "cwd": "/w/pr-793" } }),
            ),
            entry("claim", "2026-11-20T13:51:23Z", json!({ "source": "wheelhouse", "role": "checker", "agent": { "app": "codex", "block": "b2", "cwd": "/w/pr-793" } })),
            entry("release", "2026-11-20T13:58:22Z", json!({ "reason": "pane closed", "block": "b1" })),
            entry(
                "claim",
                "2026-11-20T16:38:22Z",
                json!({ "session": "s-1", "source": "startup", "agent": { "app": "claude-code", "host": "worker:mbp", "block": "b3", "pane": "shell", "cwd": "/r" } }),
            ),
            entry("claim", "2026-11-20T16:40:00Z", json!({ "agent": { "app": "rex", "cwd": "/r" } })),
        ];
        let cs = claims(&es);
        assert_eq!(cs.len(), 3, "an app that isn't an agent is left out");
        assert_eq!((cs[0].label.as_str(), cs[0].until.is_some(), cs[0].host.as_deref(), cs[0].block.as_deref()), ("codex reviewer", true, Some("local"), Some("b1")));
        assert_eq!((cs[1].label.as_str(), cs[1].until, cs[1].block.as_deref()), ("checker", None, Some("b2")));
        assert_eq!((cs[2].app.as_str(), cs[2].session.as_deref(), cs[2].host.as_deref()), ("claude", Some("s-1"), Some("worker:mbp")));
        assert!(is_remote_host(cs[2].host.as_deref(), None));
        assert!(is_remote_host(cs[2].host.as_deref(), Some("studio")));
        assert!(!is_remote_host(cs[2].host.as_deref(), Some("mbp")));
        assert!(!is_remote_host(cs[0].host.as_deref(), Some("studio")));

        let t_checker = cs[1].from + 30;
        assert_eq!(owner(&cs, "codex", Path::new("/w/pr-793"), t_checker, None).map(|c| c.label.as_str()), Some("checker"));
        assert_eq!(owner(&cs, "codex", Path::new("/w/pr-793"), cs[0].from + 10, None).map(|c| c.label.as_str()), Some("codex reviewer"));
        assert_eq!(owner(&cs, "codex", Path::new("/w/other"), t_checker, None), None);
        let mut rounds = cs.clone();
        rounds[0].round = Some(1);
        rounds[1].round = Some(1);
        rounds.push(Claim { round: Some(2), from: cs[1].from + 3600, until: None, ..cs[0].clone() });
        assert_eq!(round_at(&rounds, "codex", Path::new("/w/pr-793"), cs[0].from + 60, None), Some(1));
        assert_eq!(round_at(&rounds, "codex", Path::new("/w/pr-793"), cs[1].from + 3700, None), Some(2));
        let only_reviewer = &cs[..1];
        assert_eq!(owner(only_reviewer, "codex", Path::new("/w/pr-793"), cs[0].until.unwrap() + 3600, None), None);
    }

    #[test]
    fn a_docket_a_hook_opened_names_its_agent_in_the_open() {
        let pane = |app: &str, b: &str| json!({ "app": app, "block": b, "pane": "D-1", "cwd": "/w" });
        let cs = claims(&[entry("open", "2026-11-25T14:00:00Z", json!({ "protocol": "agent", "agent": pane("pi", "p1"), "session": "s-1", "source": "startup" }))]);
        assert_eq!(cs.len(), 1);
        assert_eq!((cs[0].app.as_str(), cs[0].session.as_deref()), ("pi", Some("s-1")));

        let cs = claims(&[
            entry("open", "2026-11-25T14:00:00Z", json!({ "protocol": "agent", "agent": pane("claude-code", "b1") })),
            entry("claim", "2026-11-25T14:00:02Z", json!({ "session": "s-2", "source": "startup", "agent": pane("claude-code", "b1") })),
            entry("release", "2026-11-25T15:00:00Z", json!({ "block": "b1", "reason": "pane closed" })),
        ]);
        assert_eq!(cs.len(), 1, "{cs:?}");
        assert_eq!((cs[0].session.as_deref(), cs[0].until), (Some("s-2"), epoch("2026-11-25T15:00:00Z")));

        let cs = claims(&[
            entry("open", "2026-11-25T14:00:00Z", json!({ "protocol": "agent", "agent": pane("codex", "b2") })),
            entry("open", "2026-11-25T14:00:00Z", json!({ "protocol": "none" })),
        ]);
        assert!(cs.is_empty(), "{cs:?}");
    }

    #[test]
    fn only_a_plain_session_id_names_a_file() {
        assert!(plain_id("01a20b4f-50c1-70e3-ae70-28a8998a2f12"));
        for bad in ["", "../../etc/x", "a/b", "a.jsonl", &"x".repeat(129)] {
            assert!(!plain_id(bad), "{bad}");
        }
    }

    #[test]
    fn codex_threads_are_read_once_and_found_by_folder_and_time() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(
            "create table threads (id text, cwd text, created_at integer, source text);
             insert into threads values ('a', '/w/one', 100, 'cli'), ('b', '/w/one', 200, 'cli'), ('c', '/w/two', 150, 'vscode'),
               ('sub', '/w/one', 300, '{\"subagent\":{}}');",
        )
        .unwrap();
        let mut memo = None;
        assert_eq!(codex_threads(&c, &mut memo, Path::new("/w/one"), 0), [("a".to_string(), 100), ("b".to_string(), 200)], "not its subagents");
        assert_eq!(codex_threads(&c, &mut memo, Path::new("/w/one"), 150), [("b".to_string(), 200)]);
        assert_eq!(codex_threads(&c, &mut memo, Path::new("/w/two"), 0), [("c".to_string(), 150)]);
        assert!(codex_threads(&c, &mut memo, Path::new("/w/none"), 0).is_empty());
        c.execute_batch("insert into threads values ('d', '/w/one', 400, 'cli')").unwrap();
        assert_eq!(codex_threads(&c, &mut memo, Path::new("/w/one"), 0).len(), 2);
        assert_eq!(codex_threads(&c, &mut None, Path::new("/w/one"), 0).len(), 3, "the next run sees it");
        let bad = rusqlite::Connection::open_in_memory().unwrap();
        assert!(codex_threads(&bad, &mut None, Path::new("/w/one"), 0).is_empty());
    }

    #[test]
    fn a_codex_rollouts_end_says_whether_its_done() {
        let dir = std::env::temp_dir().join(format!("wh-subagents-{}", std::process::id()));
        let _gone = crate::hub::TestDir(dir.clone());
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let r = dir.join("rollout.jsonl");
        let line = |t: &str, extra: Value| {
            let mut p = json!({ "type": t });
            p.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            json!({ "type": "event_msg", "payload": p }).to_string()
        };
        std::fs::write(&r, [line("task_started", json!({})), line("agent_message", json!({ "message": "Reading the migration." }))].join("\n")).unwrap();
        assert_eq!(codex_tail(&r.to_string_lossy()), (None, Some("Reading the migration.".into())));
        std::fs::write(&r, [line("task_started", json!({})), line("task_complete", json!({ "last_agent_message": "Migration 154 leaves links ambiguous." }))].join("\n")).unwrap();
        assert_eq!(codex_tail(&r.to_string_lossy()), (Some("done"), Some("Migration 154 leaves links ambiguous.".into())));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_claude_subagent_reads_from_its_transcript_and_meta() {
        let dir = std::env::temp_dir().join(format!("wh-subagents-claude-{}", std::process::id()));
        let _gone = crate::hub::TestDir(dir.clone());
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let usage = json!({ "input_tokens": 10, "cache_read_input_tokens": 100, "cache_creation_input_tokens": 5, "output_tokens": 20 });
        let lines = [
            json!({ "type": "user", "timestamp": "2026-11-20T17:00:00Z", "message": { "role": "user", "content": "Research it" } }),
            json!({ "type": "assistant", "timestamp": "2026-11-20T17:00:05Z", "message": { "id": "m1", "model": "claude-opus-5-5", "content": [{ "type": "tool_use" }], "usage": usage } }),
            json!({ "type": "assistant", "timestamp": "2026-11-20T17:00:06Z", "message": { "id": "m1", "model": "claude-opus-5-5", "content": [{ "type": "text", "text": "Found it." }], "usage": usage } }),
        ];
        std::fs::write(dir.join("agent-a1.jsonl"), lines.iter().map(Value::to_string).collect::<Vec<_>>().join("\n")).unwrap();
        std::fs::write(
            dir.join("agent-a1.meta.json"),
            r#"{"agentType":"general-purpose","description":"Research AIUC-1","model":"claude-opus-5-5","finished":true,"spawnDepth":1}"#,
        )
        .unwrap();
        let subs = claude_subagents(&dir, "sess-1", epoch("2026-11-20T17:01:00Z").unwrap(), ParentLiveness::active_now());
        assert_eq!(subs.len(), 1);
        let s = &subs[0];
        assert_eq!(
            (s["name"].as_str(), s["task"].as_str(), s["state"].as_str(), s["parent"].as_str()),
            (Some("general-purpose"), Some("Research AIUC-1"), Some("done"), Some("sess-1"))
        );
        assert_eq!(s["tokens"], json!(135), "a response's usage counts once");
        assert_eq!((s["model"].as_str(), s["words"].as_str()), (Some("Opus 5.5"), Some("Found it.")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_agy_subagent_is_the_conversation_its_caller_invoked() {
        let root = std::env::temp_dir().join(format!("wh-subagents-agy-{}", std::process::id()));
        let _gone = crate::hub::TestDir(root.clone());
        let _ = std::fs::remove_dir_all(&root);
        let wt = PathBuf::from("/w/pr-9");
        let call = json!([{ "name": "invoke_subagent", "args": { "Prompt": "\"Reply with pong.\"", "Role": "\"Ping Responder\"", "TypeName": "\"research\"" } }]);
        agentcli::fake_agy(
            &root,
            "main",
            &wt,
            &[
                json!({ "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": "2026-11-23T23:57:36Z", "model": "gemini-4-neon-medium", "input_tokens": 10, "tool_calls": call }),
            ],
        );
        agentcli::fake_agy(
            &root,
            "kid",
            &wt,
            &[
                json!({ "type": "SYSTEM_MESSAGE", "created_at": "2026-11-23T23:57:39Z", "content": "<SYSTEM_MESSAGE>\n[Message] timestamp=2026-11-23T23:57:39Z sender=main priority=MESSAGE_PRIORITY_HIGH content=Reply with pong.\n</SYSTEM_MESSAGE>" }),
                json!({ "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": "2026-11-23T23:57:43Z", "model": "gemini-4-neon-medium", "input_tokens": 7, "output_tokens": 3, "content": "Sent pong to caller." }),
            ],
        );
        let idx = agentcli::agy_children_index(&root);
        let mut subs = Vec::new();
        let mut seen = HashSet::new();
        agy_subagents(&root, &idx, "main", epoch("2026-11-23T23:58:00Z").unwrap(), ParentLiveness::active_now(), 1, &mut seen, &mut subs);
        assert_eq!(subs.len(), 1);
        let s = &subs[0];
        assert_eq!((s["id"].as_str(), s["name"].as_str(), s["task"].as_str(), s["state"].as_str()), (Some("kid"), Some("research"), Some("Ping Responder"), Some("done")));
        assert_eq!((s["tokens"].as_i64(), s["model"].as_str(), s["words"].as_str()), (Some(10), Some("Gemini 4 Neon"), Some("Sent pong to caller.")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_pi_agents_session_is_found_by_its_id_or_its_folder() {
        let root = std::env::temp_dir().join(format!("wh-subagents-pi-{}", std::process::id()));
        let _gone = crate::hub::TestDir(root.clone());
        let _ = std::fs::remove_dir_all(&root);
        let cwd = PathBuf::from("/Users/you/git/api");
        let dir = agentcli::pi_project(&root, &cwd);
        assert_eq!(dir.file_name().unwrap(), "--Users-you-git-api--");
        std::fs::create_dir_all(&dir).unwrap();
        let named = dir.join("2026-11-25T14-01-08-166Z_01a21302-9d46-70b8-8140-c80e75e0a0bb.jsonl");
        std::fs::write(&named, "{}\n").unwrap();
        let elsewhere = agentcli::pi_project(&root, Path::new("/Users/you/git/web"));
        std::fs::create_dir_all(&elsewhere).unwrap();
        let moved = elsewhere.join("2026-11-25T09-00-00-000Z_old-1.jsonl");
        std::fs::write(&moved, "{}\n").unwrap();
        std::fs::write(dir.join("notes.txt"), "").unwrap();

        let es = [
            entry(
                "claim",
                "2026-11-25T14:00:00Z",
                json!({ "session": "01a21302-9d46-70b8-8140-c80e75e0a0bb", "source": "startup", "agent": { "app": "pi", "block": "b1", "pane": "D-3", "cwd": "/Users/you/git/api" } }),
            ),
            entry(
                "claim",
                "2026-11-25T14:00:00Z",
                json!({ "session": "old-1", "source": "resume", "agent": { "app": "pi", "block": "b2", "pane": "D-4", "cwd": "/Users/you/git/api" } }),
            ),
        ];
        let cs = claims(&es);
        assert_eq!(cs.iter().map(|c| c.app.as_str()).collect::<Vec<_>>(), ["pi", "pi"]);
        let mut f = Finder {
            conn: None,
            claude_root: root.join("claude-none"),
            agy_root: root.join("none"),
            pi_root: root.clone(),
            listings: Listings::default(),
            codex: None,
            local_worker: None,
        };
        let mut paths: Vec<PathBuf> = f.transcripts(&cs).into_iter().map(|t| t.path).collect();
        paths.sort();
        let mut want = vec![named.clone(), moved.clone()];
        want.sort();
        assert_eq!(paths, want);

        let unnamed = [entry("claim", "2026-01-01T00:00:00Z", json!({ "source": "startup", "agent": { "app": "pi", "block": "b3", "pane": "D-5", "cwd": "/Users/you/git/api" } }))];
        let found: Vec<PathBuf> = f.transcripts(&claims(&unnamed)).into_iter().map(|t| t.path).collect();
        assert_eq!(found, vec![named]);
        assert_eq!(agentcli::pi_session_id(Path::new("x/notes.jsonl")), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    fn fixture_dir(rel: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/subagents").join(rel)
    }

    fn read_jsonl_fixture(path: &Path) -> Vec<Value> {
        std::fs::read_to_string(path).unwrap().lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    fn copy_dir_files(src: &Path, dst: &Path) {
        std::fs::create_dir_all(dst).unwrap();
        for e in std::fs::read_dir(src).unwrap() {
            let p = e.unwrap().path();
            if p.is_file() {
                std::fs::copy(&p, dst.join(p.file_name().unwrap())).unwrap();
            }
        }
    }

    #[test]
    fn fixture_claude_handback_nesting_inherit_and_release_states() {
        let root = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-sub-fix-claude-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&root.0);
        let cwd = PathBuf::from("/w/acme");
        let claude_root = root.0.join("claude");
        let sub_dir = claude_project_in(&claude_root, &cwd).join("sess-claude").join("subagents");
        copy_dir_files(&fixture_dir("claude"), &sub_dir);

        let claim = |until: Option<i64>| Claim {
            app: "claude".into(),
            label: "lead".into(),
            cwd: cwd.clone(),
            session: Some("sess-claude".into()),
            host: Some("local".into()),
            block: Some("b1".into()),
            round: None,
            from: epoch("2026-12-20T09:59:00Z").unwrap(),
            until,
        };

        // Active parent within 120s of unfinished/bg writes.
        let v = of_with_roots(&[claim(None)], None, &HashMap::new(), epoch("2026-12-20T10:02:00Z").unwrap(), &claude_root, None, &root.0.join("agy"), &root.0.join("pi"));
        let subs = v["agents"][0]["subagents"].as_array().unwrap();
        let ids: Vec<&str> = subs.iter().map(|s| s["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec!["root1", "nested2", "unfinished", "bg"], "depth-first tree order with nested2 directly under root1");

        let root1 = &subs[0];
        assert_eq!(root1["model"], json!("Opus 5.5"), "inherit resolves from transcript model");
        assert_eq!(root1["words"], json!("Auth middleware rejects expired tokens on every route."), "SubagentHandback preferred over plain text");
        assert_eq!(root1["tokens"], json!(2740), "duplicate msg-1 usage counted once");
        assert_eq!((root1["state"].as_str(), root1["parent"].as_str(), root1["depth"].as_i64()), (Some("done"), Some("sess-claude"), Some(1)));

        let nested2 = &subs[1];
        assert_eq!(nested2["model"], json!("Sonnet 4.5"), "inherit falls back to pickedEffortModel when transcript has no model");
        assert_eq!(nested2["words"], json!("Token parser rejects malformed UTF-8 headers."));
        assert_eq!((nested2["state"].as_str(), nested2["parent"].as_str(), nested2["depth"].as_i64()), (Some("done"), Some("root1"), Some(2)));

        assert_eq!(subs[2]["state"], json!("running"), "unfinished within 120s active window");
        assert_eq!(subs[3]["state"], json!("running"), "background within 120s active window");

        // Active parent past 120s window -> quiet subagents become idle (not stuck running for 600s).
        let v_quiet = of_with_roots(&[claim(None)], None, &HashMap::new(), epoch("2026-12-20T10:04:00Z").unwrap(), &claude_root, None, &root.0.join("agy"), &root.0.join("pi"));
        let subs_quiet = v_quiet["agents"][0]["subagents"].as_array().unwrap();
        assert_eq!(subs_quiet[2]["state"], json!("idle"));
        assert_eq!(subs_quiet[3]["state"], json!("idle"));

        // Released parent past SLACK and quiet >= 60s -> foreground unfinished becomes stopped; background stays idle.
        let v_rel = of_with_roots(
            &[claim(epoch("2026-12-20T10:01:30Z"))],
            None,
            &HashMap::new(),
            epoch("2026-12-20T10:04:00Z").unwrap(),
            &claude_root,
            None,
            &root.0.join("agy"),
            &root.0.join("pi"),
        );
        let subs_rel = v_rel["agents"][0]["subagents"].as_array().unwrap();
        assert_eq!(subs_rel[0]["state"], json!("done"));
        assert_eq!(subs_rel[2]["state"], json!("stopped"), "released parent marks quiet unfinished foreground subagent stopped");
        assert_eq!(subs_rel[3]["state"], json!("idle"), "released parent keeps quiet background subagent idle");
    }

    #[test]
    fn fixture_codex_edges_zst_filtering_and_named_session_precedence() {
        let root = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-sub-fix-codex-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&root.0);
        let rollouts = root.0.join("rollouts");
        copy_dir_files(&fixture_dir("codex"), &rollouts);

        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "create table threads (
                id text primary key,
                cwd text not null,
                created_at integer not null,
                updated_at integer not null,
                source text not null,
                agent_nickname text,
                agent_path text,
                agent_role text,
                model text,
                reasoning_effort text,
                tokens_used integer not null,
                rollout_path text not null,
                title text not null
             );
             create table thread_spawn_edges (
                parent_thread_id text not null,
                child_thread_id text not null primary key,
                status text not null
             );",
        )
        .unwrap();

        let t0 = epoch("2026-12-20T10:00:00Z").unwrap();
        let spawn = |parent: &str, path: &str| json!({ "subagent": { "thread_spawn": { "parent_thread_id": parent, "agent_path": path } } }).to_string();
        let insert = |id: &str,
                      created: i64,
                      updated: i64,
                      source: &str,
                      nick: Option<&str>,
                      apath: Option<&str>,
                      role: Option<&str>,
                      model: Option<&str>,
                      tokens: i64,
                      rollout: &str,
                      title: &str| {
            conn.execute(
                "insert into threads values (?1, '/w/acme', ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'high', ?9, ?10, ?11)",
                rusqlite::params![id, created, updated, source, nick, apath, role, model, tokens, rollout, title],
            )
            .unwrap();
        };

        insert("codex-parent", t0, t0 + 20, "cli", None, None, None, Some("gpt-5.4-codex"), 100, "", "Parent");
        insert("codex-named", t0 + 2, t0 + 15, "cli", None, None, None, Some("gpt-5.4-codex"), 80, "", "Named");

        let done_p = rollouts.join("rollout-done.jsonl").display().to_string();
        let abort_p = rollouts.join("rollout-aborted.jsonl").display().to_string();
        let restart_p = rollouts.join("rollout-restarted.jsonl").display().to_string();
        // DB stores plain `.jsonl` path while only `.jsonl.zst` exists on disk.
        let archived_plain = rollouts.join("rollout-archived.jsonl").display().to_string();
        let archived_zst = rollouts.join("rollout-archived.jsonl.zst");

        insert("c-done", t0 + 5, t0 + 25, &spawn("codex-parent", "/root/reviewer"), Some("Atlas"), None, Some("explorer"), Some("gpt-5.4-codex"), 500, &done_p, "Review migration");
        insert(
            "c-grandchild",
            t0 + 8,
            t0 + 22,
            &spawn("c-done", "/root/reviewer/sub"),
            Some("Nova"),
            None,
            Some("worker"),
            Some("gpt-5.4-mini"),
            200,
            &abort_p,
            "Check lock order",
        );
        insert(
            "c-archived",
            t0 + 10,
            t0 + 30,
            &spawn("codex-parent", ""),
            Some("Archive"),
            Some("/root/archived_check"),
            Some("explorer"),
            Some("gpt-5.4-codex"),
            450,
            &archived_plain,
            "Archived diff",
        );
        insert("c-running", t0 + 12, t0 + 15, &spawn("codex-parent", "/root/verifier"), Some("Pulse"), None, Some("worker"), Some("gpt-5.4-codex"), 120, &restart_p, "Follow-up");
        insert(
            "c-edge-failed",
            t0 + 14,
            t0 + 16,
            &spawn("codex-parent", "/root/runner"),
            Some("Runner"),
            None,
            Some("worker"),
            Some("gpt-5.4-codex"),
            90,
            "/nonexistent/rollout.jsonl",
            "Failed edge",
        );

        // Non-thread_spawn subagents that must be filtered out.
        insert("c-guard", t0 + 15, t0 + 16, r#"{"subagent":{"other":"guardian_review"}}"#, Some("Guard"), None, None, None, 50, "", "Guardian");
        insert("c-mem", t0 + 16, t0 + 17, r#"{"subagent":{"other":"memory_consolidation"}}"#, Some("Mem"), None, None, None, 50, "", "Memory");
        insert("c-compact", t0 + 17, t0 + 18, r#"{"subagent":{"other":"compact"}}"#, Some("Compact"), None, None, None, 50, "", "Compact");
        insert("c-review", t0 + 18, t0 + 19, r#"{"subagent":"review"}"#, Some("Review"), None, None, None, 50, "", "Review");

        // Subagent on the named session.
        insert("c-named-kid", t0 + 20, t0 + 25, &spawn("codex-named", "/root/named_kid"), Some("NamedKid"), None, None, Some("gpt-5.4-codex"), 75, &done_p, "Named kid");

        for (p, c, st) in [
            ("codex-parent", "c-done", "completed"),
            ("c-done", "c-grandchild", "running"), // rollout turn_aborted overrides edge running
            ("codex-parent", "c-archived", "completed"),
            ("codex-parent", "c-running", "running"),
            ("codex-parent", "c-edge-failed", "failed"),
            ("codex-named", "c-named-kid", "completed"),
        ] {
            conn.execute("insert into thread_spawn_edges values (?1, ?2, ?3)", rusqlite::params![p, c, st]).unwrap();
        }

        let claims_active = vec![
            Claim {
                app: "codex".into(),
                label: "named-lead".into(),
                cwd: PathBuf::from("/w/acme"),
                session: Some("codex-named".into()),
                host: None,
                block: Some("b-named".into()),
                round: None,
                from: t0,
                until: None,
            },
            Claim {
                app: "codex".into(),
                label: "legacy-reviewer".into(),
                cwd: PathBuf::from("/w/acme"),
                session: None,
                host: None,
                block: Some("b-legacy".into()),
                round: None,
                from: t0 - 5,
                until: None,
            },
        ];

        let v = of_with_roots(&claims_active, None, &HashMap::new(), t0 + 300, &root.0.join("claude"), Some(&conn), &root.0.join("agy"), &root.0.join("pi"));
        let agents = v["agents"].as_array().unwrap();
        assert_eq!(agents.len(), 2, "named claim and legacy claim resolve to two distinct Codex sessions");

        let named_agent = agents.iter().find(|a| a["session"] == "codex-named").unwrap();
        assert_eq!(named_agent["label"], json!("named-lead"), "legacy folder claim never steals named session");
        assert_eq!(named_agent["subagents"].as_array().unwrap().len(), 1);

        let parent_agent = agents.iter().find(|a| a["session"] == "codex-parent").unwrap();
        assert_eq!(parent_agent["label"], json!("legacy-reviewer"));
        let subs = parent_agent["subagents"].as_array().unwrap();
        let ids: Vec<&str> = subs.iter().map(|s| s["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec!["c-done", "c-grandchild", "c-archived", "c-running", "c-edge-failed"], "other/review threads filtered; grandchild nested directly under c-done");

        assert_eq!(
            (subs[0]["state"].as_str(), subs[0]["model"].as_str(), subs[0]["task"].as_str(), subs[0]["depth"].as_i64()),
            (Some("done"), Some("GPT-5.4 Codex"), Some("reviewer"), Some(1))
        );
        assert_eq!(subs[0]["words"], json!("Migration 154 preserves all foreign keys."));

        assert_eq!(
            (subs[1]["state"].as_str(), subs[1]["parent"].as_str(), subs[1]["depth"].as_i64()),
            (Some("stopped"), Some("c-done"), Some(2)),
            "rollout turn_aborted overrides running edge"
        );
        assert_eq!(subs[1]["words"], json!("Checking nested lock order."));

        assert_eq!((subs[2]["state"].as_str(), subs[2]["words"].as_str()), (Some("done"), Some("Archived zst findings verified.")), ".zst rollout decompressed cleanly");
        // Verify .zst tail is cached in memory by actual `.zst` path.
        assert!(codex_tail_cache().lock().unwrap().contains_key(&archived_zst), "archived .zst rollout cached by actual path");

        assert_eq!(subs[3]["state"], json!("running"), "task_started cleared prior task_complete and edge is running");
        assert_eq!(subs[3]["words"], json!("Running follow-up verification."));
        assert_eq!(subs[4]["state"], json!("stopped"), "edge failed status maps to stopped even without rollout");

        // When parent claim is released past SLACK and quiet >= 60s, c-running transitions to stopped.
        let released = vec![Claim {
            app: "codex".into(),
            label: "legacy-reviewer".into(),
            cwd: PathBuf::from("/w/acme"),
            session: Some("codex-parent".into()),
            host: None,
            block: None,
            round: None,
            from: t0,
            until: Some(t0 + 40),
        }];
        let v_rel = of_with_roots(&released, None, &HashMap::new(), t0 + 300, &root.0.join("claude"), Some(&conn), &root.0.join("agy"), &root.0.join("pi"));
        let c_run = v_rel["agents"][0]["subagents"].as_array().unwrap().iter().find(|s| s["id"] == "c-running").unwrap();
        assert_eq!(c_run["state"], json!("stopped"));

        // Legacy Codex DB lacking `thread_spawn_edges` table and `agent_path` column still works cleanly.
        let legacy = rusqlite::Connection::open_in_memory().unwrap();
        legacy
            .execute_batch(
                "create table threads (
                    id text primary key, cwd text, created_at integer, updated_at integer, source text,
                    agent_nickname text, agent_role text, model text, reasoning_effort text,
                    tokens_used integer, rollout_path text, title text
                 );",
            )
            .unwrap();
        legacy
            .execute(
                "insert into threads values ('c-leg', '/w/acme', ?1, ?2, ?3, 'Legacy', 'explorer', 'gpt-5.4-codex', 'medium', 100, ?4, 'Legacy task')",
                rusqlite::params![t0 + 5, t0 + 10, spawn("p-leg", "/root/legacy_sub"), done_p],
            )
            .unwrap();
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        codex_subagents(&legacy, "p-leg", t0 + 20, ParentLiveness::active_now(), 1, &mut seen, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!((out[0]["id"].as_str(), out[0]["task"].as_str(), out[0]["state"].as_str()), (Some("c-leg"), Some("legacy_sub"), Some("done")));
    }

    #[test]
    fn fixture_agy_cross_folder_nesting_send_message_and_stopped() {
        let root = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-sub-fix-agy-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&root.0);
        let agy_root = root.0.join("agy");
        let fx = fixture_dir("agy");

        let wt_main = PathBuf::from("/w/acme");
        let wt_child = PathBuf::from("/w/acme-wt");
        let wt_grand = PathBuf::from("/w/acme-wt2");

        agentcli::fake_agy(&agy_root, "main", &wt_main, &read_jsonl_fixture(&fx.join("main.jsonl")));
        agentcli::fake_agy(&agy_root, "child-cross-folder", &wt_child, &read_jsonl_fixture(&fx.join("child-cross-folder.jsonl")));
        agentcli::fake_agy(&agy_root, "grandchild", &wt_grand, &read_jsonl_fixture(&fx.join("grandchild.jsonl")));
        agentcli::fake_agy(&agy_root, "child-cancelled", &wt_child, &read_jsonl_fixture(&fx.join("child-cancelled.jsonl")));
        agentcli::fake_agy(&agy_root, "child-error", &wt_child, &read_jsonl_fixture(&fx.join("child-error.jsonl")));

        let claims = vec![Claim {
            app: "agy".into(),
            label: "lead".into(),
            cwd: wt_main.clone(),
            session: Some("main".into()),
            host: Some("local".into()),
            block: Some("b-agy".into()),
            round: None,
            from: epoch("2026-12-20T09:59:00Z").unwrap(),
            until: None,
        }];

        let v = of_with_roots(&claims, None, &HashMap::new(), epoch("2026-12-20T10:05:00Z").unwrap(), &root.0.join("claude"), None, &agy_root, &root.0.join("pi"));
        let subs = v["agents"][0]["subagents"].as_array().unwrap();
        let ids: Vec<&str> = subs.iter().map(|s| s["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec!["child-cross-folder", "grandchild", "child-cancelled", "child-error"], "cross-folder and depth-2 subagents found and ordered depth-first");

        let c1 = &subs[0];
        assert_eq!(c1["name"], json!("research"));
        assert_eq!(c1["task"], json!("Queue Auditor"));
        assert_eq!(c1["words"], json!("Found 3 race conditions in worker queue."), "send_message to caller preferred over peer message and boilerplate PLANNER_RESPONSE");
        assert_eq!((c1["state"].as_str(), c1["parent"].as_str(), c1["depth"].as_i64()), (Some("done"), Some("main"), Some(1)));

        let gc = &subs[1];
        assert_eq!((gc["task"].as_str(), gc["model"].as_str(), gc["effort"].as_str()), (Some("Lock Auditor"), Some("Gemini 4 Helium"), Some("low")));
        assert_eq!((gc["state"].as_str(), gc["parent"].as_str(), gc["depth"].as_i64()), (Some("done"), Some("child-cross-folder"), Some(2)));
        assert_eq!(gc["words"], json!("Confirmed lock ordering in store.rs."));

        assert_eq!(subs[2]["state"], json!("stopped"), "CANCELLED status maps to stopped");
        assert_eq!(subs[3]["state"], json!("stopped"), "ERROR status maps to stopped");

        // Finder::transcripts also discovers cross-folder Antigravity subagents and nested children for Recap.
        let mut finder = Finder {
            conn: None,
            claude_root: root.0.join("claude"),
            agy_root: agy_root.clone(),
            pi_root: root.0.join("pi"),
            listings: Listings::default(),
            codex: None,
            local_worker: None,
        };
        let mut paths: Vec<PathBuf> = finder.transcripts(&claims).into_iter().map(|t| t.path).collect();
        paths.sort();
        let mut want: Vec<PathBuf> =
            ["main", "child-cross-folder", "grandchild", "child-cancelled", "child-error"].into_iter().map(|id| agentcli::agy_transcript(&agy_root, id)).collect();
        want.sort();
        assert_eq!(paths, want);

        // Removing a brain directory prunes it from agy_children_index.
        std::fs::remove_dir_all(agy_root.join("brain/child-error")).unwrap();
        let idx = agentcli::agy_children_index(&agy_root);
        let main_kids: Vec<&str> = idx["main"].iter().map(|c| c.id.as_str()).collect();
        assert!(!main_kids.contains(&"child-error"), "deleted brain dir pruned: {main_kids:?}");
    }

    #[test]
    fn fixture_pi_extension_subagents_and_plain_tracking_metadata() {
        let root = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-sub-fix-pi-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&root.0);
        let cwd = PathBuf::from("/w/acme");
        let pi_root = root.0.join("pi");
        copy_dir_files(&fixture_dir("pi"), &agentcli::pi_project(&pi_root, &cwd));

        let ext_claim = |until: Option<i64>| Claim {
            app: "pi".into(),
            label: "pi-ext".into(),
            cwd: cwd.clone(),
            session: Some("pi-ext-session".into()),
            host: Some("local".into()),
            block: Some("b-pi-ext".into()),
            round: None,
            from: epoch("2026-12-20T09:59:00Z").unwrap(),
            until,
        };
        let plain_claim = Claim {
            app: "pi".into(),
            label: "pi-plain".into(),
            cwd: cwd.clone(),
            session: Some("pi-plain-session".into()),
            host: Some("local".into()),
            block: Some("b-pi-plain".into()),
            round: None,
            from: epoch("2026-12-20T10:59:00Z").unwrap(),
            until: None,
        };

        let mut working_panes = HashMap::new();
        working_panes.insert("b-pi-ext".to_string(), "working".to_string());
        let v = of_with_roots(
            &[ext_claim(None), plain_claim.clone()],
            None,
            &working_panes,
            epoch("2026-12-20T10:05:00Z").unwrap(),
            &root.0.join("claude"),
            None,
            &root.0.join("agy"),
            &pi_root,
        );
        let agents = v["agents"].as_array().unwrap();
        let ext = agents.iter().find(|a| a["session"] == "pi-ext-session").unwrap();
        assert!(ext.get("tracking").is_none(), "session with extension subagents omits empty tracking note");
        let subs = ext["subagents"].as_array().unwrap();
        assert_eq!(subs.len(), 7, "single + 2 parallel + 2 chain + 1 in-flight + 1 uncovered usage; covered usage deduplicated");

        let by_id = |id: &str| subs.iter().find(|s| s["id"] == id).unwrap_or_else(|| panic!("missing {id} in {subs:?}"));
        let single = by_id("call-single");
        assert_eq!(
            (single["name"].as_str(), single["model"].as_str(), single["tokens"].as_i64(), single["state"].as_str()),
            (Some("scout"), Some("Opus 5.5"), Some(1090), Some("done"))
        );
        assert_eq!(single["words"], json!("Found 4 auth routes."));
        assert_eq!((single["parent"].as_str(), single["depth"].as_i64()), (Some("pi-ext-session"), Some(1)));

        let par0 = by_id("call-par:0");
        assert_eq!(
            (par0["name"].as_str(), par0["state"].as_str(), par0["model"].as_str(), par0["words"].as_str()),
            (Some("checker"), Some("done"), Some("Sonnet 4.5"), Some("All migrations valid."))
        );
        let par1 = by_id("call-par:1");
        assert_eq!(
            (par1["name"].as_str(), par1["state"].as_str(), par1["model"].as_str(), par1["words"].as_str()),
            (Some("linter"), Some("stopped"), Some("Haiku 4.5"), Some("Clippy exited with status 101"))
        );

        let ch0 = by_id("call-chain:0");
        let ch1 = by_id("call-chain:1");
        assert_eq!((ch0["name"].as_str(), ch0["model"].as_str(), ch0["words"].as_str()), (Some("planner"), Some("Gemini 4 Neon"), Some("Plan ready.")));
        assert_eq!((ch1["name"].as_str(), ch1["model"].as_str(), ch1["words"].as_str()), (Some("builder"), Some("GPT-5.4 Codex"), Some("Patch applied.")));

        let inflight = by_id("call-inflight");
        assert_eq!((inflight["name"].as_str(), inflight["task"].as_str(), inflight["state"].as_str()), (Some("verifier"), Some("Run integration suite"), Some("running")));

        let extra = by_id("u-extra");
        assert_eq!(
            (extra["name"].as_str(), extra["task"].as_str(), extra["model"].as_str(), extra["tokens"].as_i64(), extra["state"].as_str()),
            (Some("helper"), Some("Index symbols"), Some("GPT-5.4 Codex"), Some(600), Some("done"))
        );

        // Plain Pi session exposes explicit extension capability metadata.
        let plain = agents.iter().find(|a| a["session"] == "pi-plain-session").unwrap();
        assert_eq!(plain["subagents"], json!([]));
        assert_eq!(plain["tracking"], json!("extension"));
        assert_eq!(plain["tracking_note"], json!(PI_TRACKING_NOTE));

        // If the parent pane is idle at prompt and past 120s, an unclosed in-flight Pi toolCall becomes idle.
        let mut idle_panes = HashMap::new();
        idle_panes.insert("b-pi-ext".to_string(), "idle".to_string());
        let v_idle = of_with_roots(&[ext_claim(None)], None, &idle_panes, epoch("2026-12-20T10:05:00Z").unwrap(), &root.0.join("claude"), None, &root.0.join("agy"), &pi_root);
        let inf_idle = v_idle["agents"][0]["subagents"].as_array().unwrap().iter().find(|s| s["id"] == "call-inflight").unwrap();
        assert_eq!(inf_idle["state"], json!("idle"));

        // Released parent past SLACK and quiet >= 60s -> in-flight Pi toolCall becomes stopped.
        let v_rel = of_with_roots(
            &[ext_claim(epoch("2026-12-20T10:02:10Z"))],
            None,
            &HashMap::new(),
            epoch("2026-12-20T10:05:00Z").unwrap(),
            &root.0.join("claude"),
            None,
            &root.0.join("agy"),
            &pi_root,
        );
        let inf_rel = v_rel["agents"][0]["subagents"].as_array().unwrap().iter().find(|s| s["id"] == "call-inflight").unwrap();
        assert_eq!(inf_rel["state"], json!("stopped"));
    }

    #[test]
    fn remote_worker_claims_never_scan_local_disk_or_db() {
        let root = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-sub-remote-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&root.0);
        let cwd = PathBuf::from("/w/acme");
        let claude_root = root.0.join("claude");
        let proj = claude_project_in(&claude_root, &cwd);
        std::fs::create_dir_all(proj.join("local-s1/subagents")).unwrap();
        std::fs::write(proj.join("local-s1.jsonl"), "{}\n").unwrap();
        copy_dir_files(&fixture_dir("claude"), &proj.join("local-s1/subagents"));

        let remote_claims = vec![
            Claim {
                app: "claude".into(),
                label: "mbp-build".into(),
                cwd: cwd.clone(),
                session: None,
                host: Some("worker:mbp".into()),
                block: Some("b1".into()),
                round: None,
                from: 0,
                until: None,
            },
            Claim {
                app: "claude".into(),
                label: "rex-build".into(),
                cwd: cwd.clone(),
                session: None,
                host: Some("rex:mini".into()),
                block: Some("b2".into()),
                round: None,
                from: 0,
                until: None,
            },
            Claim {
                app: "claude".into(),
                label: "herdr-build".into(),
                cwd: cwd.clone(),
                session: None,
                host: Some("herdr:mbp".into()),
                block: Some("b3".into()),
                round: None,
                from: 0,
                until: None,
            },
        ];

        let v_studio = of_with_roots(&remote_claims, Some("studio"), &HashMap::new(), 1_000_000, &claude_root, None, &root.0.join("agy"), &root.0.join("pi"));
        assert_eq!(v_studio["agents"], json!([]), "remote worker and remote host claims never scan local disk");

        let mut finder = Finder {
            conn: None,
            claude_root: claude_root.clone(),
            agy_root: root.0.join("agy"),
            pi_root: root.0.join("pi"),
            listings: Listings::default(),
            codex: None,
            local_worker: Some("studio".into()),
        };
        assert!(finder.transcripts(&remote_claims).is_empty());

        // Same claim matches when evaluated on its own worker (`local_worker == Some("mbp")`).
        let v_mbp = of_with_roots(&remote_claims[..1], Some("mbp"), &HashMap::new(), 1_000_000, &claude_root, None, &root.0.join("agy"), &root.0.join("pi"));
        assert_eq!(v_mbp["agents"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn order_tree_handles_interleaved_timestamps_orphans_and_cycles() {
        let sub = |id: &str, parent: &str, started: &str| json!({ "id": id, "parent": parent, "started_at": started, "depth": 1 });
        let ordered = order_tree(
            "root",
            vec![
                sub("b", "root", "2026-12-20T10:00:02Z"),
                sub("a1", "a", "2026-12-20T10:00:05Z"),
                sub("a", "root", "2026-12-20T10:00:01Z"),
                sub("a1i", "a1", "2026-12-20T10:00:06Z"),
                sub("orphan-child", "orphan", "2026-12-20T10:00:08Z"),
                sub("orphan", "missing-parent", "2026-12-20T10:00:07Z"),
                sub("cyc1", "cyc2", "2026-12-20T10:00:09Z"),
                sub("cyc2", "cyc1", "2026-12-20T10:00:10Z"),
            ],
        );
        let pairs: Vec<(&str, i64)> = ordered.iter().map(|v| (v["id"].as_str().unwrap(), v["depth"].as_i64().unwrap())).collect();
        assert_eq!(pairs, vec![("a", 1), ("a1", 2), ("a1i", 3), ("b", 1), ("orphan", 1), ("orphan-child", 2), ("cyc1", 1), ("cyc2", 2)]);
    }

    #[test]
    fn resolve_state_honors_terminal_released_and_activity_windows() {
        let active = ParentLiveness { active: true, until: None, pane_idle: false };
        let active_idle = ParentLiveness { active: true, until: None, pane_idle: true };
        let released = ParentLiveness { active: false, until: Some(1000), pane_idle: false };
        // Terminal always wins.
        assert_eq!(resolve_state(Some("done"), true, Some(1000), false, active, 1005), "done");
        assert_eq!(resolve_state(Some("stopped"), true, Some(1000), false, active, 1005), "stopped");
        // Active parent: harness_running or < 120s -> running; >= 120s -> idle.
        assert_eq!(resolve_state(None, true, Some(1000), false, active, 2000), "running");
        assert_eq!(resolve_state(None, false, Some(1000), false, active, 1119), "running");
        assert_eq!(resolve_state(None, false, Some(1000), false, active, 1120), "idle");
        // Active parent with pane confirmed idle: non-background without harness_running resolves to idle even within 120s.
        assert_eq!(resolve_state(None, false, Some(1000), false, active_idle, 1005), "idle");
        assert_eq!(resolve_state(None, false, Some(1000), true, active_idle, 1005), "running");
        assert_eq!(resolve_state(None, true, Some(1000), false, active_idle, 1005), "running");
        // Released parent past SLACK (1000 + 120 = 1120): recent write (< 60s) -> running; quiet foreground -> stopped; quiet background -> idle.
        assert_eq!(resolve_state(None, true, Some(1190), false, released, 1200), "running");
        assert_eq!(resolve_state(None, true, Some(1100), false, released, 1200), "stopped");
        assert_eq!(resolve_state(None, false, Some(1100), true, released, 1200), "idle");
    }

    #[test]
    fn finder_with_local_worker_keeps_embedded_and_skips_remote() {
        let root = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-sub-finder-lw-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&root.0);
        let cwd = PathBuf::from("/w/acme");
        let claude_root = root.0.join("claude");
        let proj = claude_project_in(&claude_root, &cwd);
        std::fs::create_dir_all(&proj).unwrap();
        let emb_file = proj.join("s-emb.jsonl");
        let rem_file = proj.join("s-rem.jsonl");
        std::fs::write(&emb_file, "{}\n").unwrap();
        std::fs::write(&rem_file, "{}\n").unwrap();

        let cs = vec![
            Claim {
                app: "claude".into(),
                label: "studio-run".into(),
                cwd: cwd.clone(),
                session: Some("s-emb".into()),
                host: Some("worker:studio".into()),
                block: Some("b1".into()),
                round: None,
                from: 100,
                until: None,
            },
            Claim {
                app: "claude".into(),
                label: "mbp-run".into(),
                cwd: cwd.clone(),
                session: Some("s-rem".into()),
                host: Some("worker:mbp".into()),
                block: Some("b2".into()),
                round: None,
                from: 100,
                until: None,
            },
        ];

        let mut finder = Finder {
            conn: None,
            claude_root: claude_root.clone(),
            agy_root: root.0.join("agy"),
            pi_root: root.0.join("pi"),
            listings: Listings::default(),
            codex: None,
            local_worker: None,
        }
        .with_local_worker(Some("studio".into()));
        let paths: Vec<PathBuf> = finder.transcripts(&cs).into_iter().map(|t| t.path).collect();
        assert_eq!(paths, vec![emb_file], "embedded worker claim kept while remote worker claim is skipped");

        let mut finder_none =
            Finder { conn: None, claude_root, agy_root: root.0.join("agy"), pi_root: root.0.join("pi"), listings: Listings::default(), codex: None, local_worker: None };
        assert!(finder_none.transcripts(&cs).is_empty(), "without local_worker, worker:* claims are skipped");
    }

    #[test]
    fn chunk_subagents_splits_over_48kib_and_shrinks_oversized_single() {
        let base = json!({
            "app": "claude",
            "label": "lead",
            "round": Value::Null,
            "session": "sess-chunk",
            "cwd": "~/acme",
            "began_at": "2026-12-20T10:00:00Z",
            "host": "local",
        });
        let long_words = "w".repeat(600);
        let subs: Vec<Value> = (0..120)
            .map(|i| {
                json!({
                    "id": format!("sub-{i:03}"),
                    "name": "research",
                    "task": format!("Inspect module {i}"),
                    "model": "Opus 5.5",
                    "state": "done",
                    "tokens": 1000 + i,
                    "started_at": "2026-12-20T10:00:00Z",
                    "last_at": "2026-12-20T10:00:10Z",
                    "words": long_words,
                    "depth": 1,
                    "parent": "sess-chunk",
                })
            })
            .collect();
        let chunks = chunk_subagents(&base, subs, RECORD_ENTRY_MAX_BYTES);
        assert!(chunks.len() >= 2, "120 large subagents split into multiple chunks: got {}", chunks.len());
        let mut seen = Vec::new();
        for ch in &chunks {
            let bytes = serde_json::to_vec(ch).unwrap().len();
            assert!(bytes <= RECORD_ENTRY_MAX_BYTES, "chunk {bytes} exceeds 48 KiB");
            for s in ch["subagents"].as_array().unwrap() {
                seen.push(s["id"].as_str().unwrap().to_string());
            }
        }
        assert_eq!(seen.len(), 120, "all 120 subagents preserved without loss or duplication");

        // Tiny budget still shrinks a single item cleanly to fit.
        let one = vec![json!({ "id": "big", "state": "done", "words": "x".repeat(500), "task": "y".repeat(500), "title": "z".repeat(500) })];
        let tiny = chunk_subagents(&json!({ "app": "claude", "session": "s" }), one, 300);
        assert_eq!(tiny.len(), 1);
        assert!(serde_json::to_vec(&tiny[0]).unwrap().len() <= 300);
    }

    #[tokio::test]
    async fn record_persistence_dedupes_survives_file_deletion_and_verifies() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;

        let root = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-sub-persist-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&root.0);
        let cwd = PathBuf::from("/w/acme");
        let claude_root = root.0.join("claude");
        let sub_dir = claude_project_in(&claude_root, &cwd).join("sess-claude").join("subagents");
        copy_dir_files(&fixture_dir("claude"), &sub_dir);

        let mut core = crate::hub::test_core();
        let d = core.open(&crate::hub::Who::Owner, "Test persistence", json!({ "protocol": "agent" })).unwrap();
        core.append(
            &d,
            "claim",
            &crate::hub::Who::Hub,
            None,
            json!({
                "session": "sess-claude",
                "source": "startup",
                "role": "lead",
                "agent": { "app": "claude-code", "host": "local", "block": "b1", "pane": "lead", "cwd": "/w/acme" }
            }),
        )
        .unwrap();

        // Turn 1 (10:02:00Z): root1 and nested2 are done; unfinished & bg are still running -> 1 entry with only the 2 finished items.
        let t1 = epoch("2026-12-20T10:02:00Z").unwrap();
        let n1 = capture_local_with_roots(&mut core, &d, Some("b1"), t1, &claude_root, None, &root.0.join("agy"), &root.0.join("pi"));
        assert_eq!(n1, 1, "one compact subagents entry for turn 1");

        let sub_entries: Vec<Entry> = core.store.entries(&d).unwrap().iter().filter_map(|s| s.entry().ok()).filter(|e| e.kind == "subagents").collect();
        assert_eq!(sub_entries.len(), 1);
        assert_eq!(sub_entries[0].body.as_deref(), Some("2 subagents finished"));
        assert_eq!(crate::record::mark(&sub_entries[0]), "witnessed");
        let ids1: Vec<&str> = sub_entries[0].data["subagents"].as_array().unwrap().iter().map(|s| s["id"].as_str().unwrap()).collect();
        assert_eq!(ids1, vec!["root1", "nested2"], "running subagents are not persisted");

        // Repeated capture with no changes writes 0 entries (exact deduplication).
        let n2 = capture_local_with_roots(&mut core, &d, Some("b1"), t1 + 5, &claude_root, None, &root.0.join("agy"), &root.0.join("pi"));
        assert_eq!(n2, 0, "unchanged finished subagents are not duplicated");

        // Mark unfinished as finished -> next capture writes 1 new entry with ONLY unfinished.
        std::fs::write(
            sub_dir.join("agent-unfinished.meta.json"),
            r#"{"agentType":"general-purpose","description":"Run long check","model":"claude-haiku-4-5-20251001","finished":true,"requestShape":"foreground"}"#,
        )
        .unwrap();
        let n3 = capture_local_with_roots(&mut core, &d, Some("b1"), t1 + 10, &claude_root, None, &root.0.join("agy"), &root.0.join("pi"));
        assert_eq!(n3, 1);
        let sub_entries: Vec<Entry> = core.store.entries(&d).unwrap().iter().filter_map(|s| s.entry().ok()).filter(|e| e.kind == "subagents").collect();
        assert_eq!(sub_entries.len(), 2);
        assert_eq!(sub_entries[1].body.as_deref(), Some("1 subagent finished"));
        let ids2: Vec<&str> = sub_entries[1].data["subagents"].as_array().unwrap().iter().map(|s| s["id"].as_str().unwrap()).collect();
        assert_eq!(ids2, vec!["unfinished"]);

        // `wh verify` passes on the docket containing `kind: "subagents"` entries.
        let report = core.verify(&d).unwrap();
        assert!(report.ok, "verify failed: {:?}", report.problems);

        // Delete harness files on disk -> GET /api/dockets/{id}/subagents STILL returns all 3 finished subagents from the record.
        std::fs::remove_dir_all(&claude_root).unwrap();
        let shared = crate::hub::Shared::new(core);
        let app = crate::server::router(shared);
        let resp = app.oneshot(Request::builder().uri(format!("/api/dockets/{d}/subagents")).header("host", "127.0.0.1:7500").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!((v["running"].as_u64(), v["total"].as_u64()), (Some(0), Some(3)));
        let subs = v["agents"][0]["subagents"].as_array().unwrap();
        let ids: Vec<&str> = subs.iter().map(|s| s["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec!["root1", "nested2", "unfinished"], "persisted subagents retain tree order after file deletion");
        assert_eq!(subs[0]["words"], json!("Auth middleware rejects expired tokens on every route."));
        assert_eq!(subs[0]["model"], json!("Opus 5.5"));
        assert_eq!(subs[1]["parent"], json!("root1"));
        assert_eq!(subs[1]["depth"], json!(2));
        assert_eq!(subs[2]["state"], json!("done"));
    }

    #[test]
    fn merge_deduplicates_live_and_persisted_without_double_counting() {
        let persisted = json!({
            "agents": [{
                "app": "claude",
                "label": "lead",
                "round": Value::Null,
                "session": "s-1",
                "cwd": "~/acme",
                "began_at": "2026-12-20T10:00:00Z",
                "worker": "mbp",
                "subagents": [
                    { "id": "a", "name": "research", "task": "Check A", "model": "Opus 5.5", "state": "done", "tokens": 500, "started_at": "2026-12-20T10:00:01Z", "words": "Persisted answer A", "depth": 1, "parent": "s-1" },
                    { "id": "b", "name": "Explore", "task": "Check B", "model": "Sonnet 4.5", "state": "stopped", "tokens": 200, "started_at": "2026-12-20T10:00:02Z", "words": "Stopped B", "depth": 1, "parent": "s-1" }
                ]
            }],
            "running": 0,
            "total": 2,
            "tokens": 700
        });
        let live_remote = vec![crate::control::live::RemoteAgentSubagents {
            app: "claude".into(),
            label: "lead".into(),
            round: None,
            session: Some("s-1".into()),
            cwd: Some("~/acme".into()),
            worker: "mbp".into(),
            began_at: Some("2026-12-20T10:00:00Z".into()),
            tracking: None,
            tracking_note: None,
            subagents: vec![
                // Same `a` as persisted (live lacks words -> preserves persisted words; tokens updated).
                json!({ "id": "a", "name": "research", "task": "Check A", "model": "Opus 5.5", "state": "done", "tokens": 500, "started_at": "2026-12-20T10:00:01Z", "words": Value::Null, "depth": 1, "parent": "s-1" }),
                // New live running subagent `c`.
                json!({ "id": "c", "name": "research", "task": "Check C", "model": "Opus 5.5", "state": "running", "tokens": 150, "started_at": "2026-12-20T10:00:05Z", "words": "Working...", "depth": 2, "parent": "a" }),
            ],
        }];
        let merged = merge(persisted, json!({ "agents": [], "running": 0, "total": 0, "tokens": 0 }), &live_remote);
        assert_eq!((merged["running"].as_u64(), merged["total"].as_u64(), merged["tokens"].as_i64()), (Some(1), Some(3), Some(850)));
        assert_eq!(merged["agents"].as_array().unwrap().len(), 1);
        assert_eq!(merged["agents"][0]["worker"], json!("mbp"));
        let subs = merged["agents"][0]["subagents"].as_array().unwrap();
        let ids: Vec<&str> = subs.iter().map(|s| s["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec!["a", "c", "b"], "depth-first tree order with c nested under a");
        assert_eq!(subs[0]["words"], json!("Persisted answer A"), "persisted words preserved when live omits them");
        assert_eq!(subs[1]["state"], json!("running"));
    }
}
