//! The Herdr runtime: herdr-core's `hc` runs the terminals, the Herdr app
//! shows them in spaces and tabs, and the phone app lists them.
//!
//! herdr-core keeps the same OSC 7501 program status that Claude Code,
//! Codex and Antigravity report in Rex, so a Herdr terminal's agent is
//! mirrored, tracked, messaged and approved like a Rex pane's. In the
//! mirror (docs/runtimes.md):
//!
//! | Wheelhouse | Herdr                                     | id                    |
//! | ---------- | ----------------------------------------- | --------------------- |
//! | session    | a space (the `herdr.space` label)         | `herdr:space:<label>` |
//! | window     | a tab (the `herdr.tab` label)             | `herdr:tab:<label>`   |
//! | pane       | a terminal                                | `herdr:<address>`     |
//!
//! A terminal Wheelhouse opens carries `wh.session`, `wh.pane` and `wh.tab`
//! labels with its names, so it's found by name whatever the app calls its
//! space and tab. The app places a labelled terminal in its space and tab
//! whenever it runs; without the app the terminals still run.

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::time::sleep;

use super::{Created, Kind, Place};
use crate::agents;
use crate::hub::Shared;
use crate::mirror::{Mirror, Pane, Record, Session, Window};

/// What starts every Herdr id: panes, sessions and windows.
pub const PREFIX: &str = "herdr:";
const SPACE: &str = "herdr:space:";
const TAB: &str = "herdr:tab:";
/// The Herdr app's bundle id, to bring it to the front.
const APP_BUNDLE: &str = "dev.herdr.app";

/// A terminal's pane id: `t2h` → `herdr:t2h`.
pub fn pane_id(address: &str) -> String {
    format!("{PREFIX}{address}")
}

/// The machine a pane runs on: `dgx` for `herdr:dgx/t7`, none for one on
/// this Mac (`herdr:t7`).
pub fn machine_of(block: &str) -> Option<&str> {
    block.strip_prefix(PREFIX)?.split_once('/').map(|(m, _)| m).filter(|m| !m.is_empty())
}

/// A pane id's terminal address: `herdr:t2h` → `t2h`.
fn address(block: &str) -> &str {
    block.strip_prefix(PREFIX).unwrap_or(block)
}

fn find_bin(env: &str, name: &str, fallback: &str) -> PathBuf {
    if let Some(p) = std::env::var_os(env) {
        return PathBuf::from(p);
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    crate::paths::home().join(fallback)
}

/// `$WH_HC`, else `hc` on PATH, else where herdr-core installs it (a
/// LaunchAgent's PATH is short).
pub fn hc_bin() -> PathBuf {
    find_bin("WH_HC", "hc", ".local/bin/hc")
}

/// `$WH_HERDR_APP`, else `herdr-app` on PATH, else beside `hc`.
fn app_bin() -> PathBuf {
    find_bin("WH_HERDR_APP", "herdr-app", ".local/bin/herdr-app")
}

/// Whether herdr-core is on this Mac.
pub fn installed() -> bool {
    hc_bin().is_file()
}

/// Candidate Unix socket paths where `herdr-core` listens for the active
/// session (`$HC_SOCKET`, else XDG runtime/state dirs, else `~/.local/state`).
fn hc_sockets() -> Vec<PathBuf> {
    if let Some(p) = std::env::var_os("HC_SOCKET").filter(|v| !v.is_empty()) {
        return vec![PathBuf::from(p)];
    }
    let session = std::env::var("HC_SESSION").ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| "default".into());
    let sock = format!("{session}.sock");
    let mut out = Vec::new();
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        let base = PathBuf::from(dir).join("herdr-core");
        out.push(base.join(&session).join(&sock));
        out.push(base.join(&sock));
    }
    if let Some(dir) = std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        out.push(PathBuf::from(dir).join("herdr-core").join(&session).join(&sock));
    }
    out.push(crate::paths::home().join(".local/state/herdr-core").join(&session).join(&sock));
    out
}

/// Whether we probe for a listening `herdr-core` socket before spawning `hc`.
/// Always on for real `hc` (so the hub never wakes/autostarts `herdr-core`),
/// and also on when `HC_SOCKET` is explicitly set (e.g. PB-3 tests).
fn should_check_socket() -> bool {
    std::env::var_os("WH_HC").is_none() || std::env::var_os("HC_SOCKET").is_some_and(|v| !v.is_empty())
}

/// Cached result of probing `herdr-core`'s socket, so bursts of `hc` calls
/// don't reconnect before every command.
#[derive(Default)]
struct CoreProbe {
    cached: Option<(bool, std::time::Instant)>,
    logged_down: bool,
}

const CORE_CACHE_TTL: Duration = Duration::from_secs(2);

static CORE_CHECK: std::sync::Mutex<CoreProbe> = std::sync::Mutex::new(CoreProbe { cached: None, logged_down: false });

/// Drop the cached `core_running()` result so the next check probes immediately.
fn invalidate_core_cache() {
    CORE_CHECK.lock().unwrap_or_else(|e| e.into_inner()).cached = None;
}

fn core_running_with<F>(probe_state: &mut CoreProbe, now: std::time::Instant, paths: &[PathBuf], check: F) -> bool
where
    F: FnOnce(&[PathBuf]) -> bool,
{
    if let Some((ok, at)) = probe_state.cached
        && now.saturating_duration_since(at) < CORE_CACHE_TTL
    {
        return ok;
    }
    let ok = check(paths);
    probe_state.cached = Some((ok, now));
    if ok {
        probe_state.logged_down = false;
    } else if !probe_state.logged_down {
        probe_state.logged_down = true;
        let tried = paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ");
        say!("herdr-core isn't running (no socket at {tried})");
    }
    ok
}

/// Whether `herdr-core` is already listening on its socket, checked without
/// invoking `hc` (which would auto-start the daemon under the hub's env).
/// Cached for 2 s and invalidated on spawn or connect failures.
fn core_running() -> bool {
    if !should_check_socket() {
        return true;
    }
    let paths = hc_sockets();
    let mut state = CORE_CHECK.lock().unwrap_or_else(|e| e.into_inner());
    core_running_with(&mut state, std::time::Instant::now(), &paths, |ps| ps.iter().any(|p| std::os::unix::net::UnixStream::connect(p).is_ok()))
}

/// The local herdr-core.
#[derive(Clone, Debug, Default)]
pub struct Herdr;

/// Starting `hc` itself failed (not installed, permission error, etc.):
/// the process never ran, so nothing could have been typed.
#[derive(Debug)]
struct SpawnError(String);

impl std::fmt::Display for SpawnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SpawnError {}

impl Herdr {
    fn command(&self, bin: PathBuf) -> Command {
        let mut c = Command::new(bin);
        // Never let a terminal's own place (from either runtime) leak into
        // the hub's calls: hc takes the caller's terminal as a new one's parent.
        c.env_remove("HC_TERMINAL_ID")
            .env_remove("HC_SCOPE")
            .env_remove("HC_TERMINAL_SOCKET")
            .env_remove("REX_SESSION")
            .env_remove("REX_BLOCK")
            .env_remove("REX_CLIENT")
            .env_remove("REX_SERVER");
        c.stdin(Stdio::null()).kill_on_drop(true);
        c
    }

    async fn run_bin(&self, bin: PathBuf, args: &[&str]) -> Result<String> {
        let name = bin.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut c = self.command(bin.clone());
        c.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
        let child = c.spawn().map_err(|e| SpawnError(format!("running {}: {e}", bin.display())))?;
        // As with Rex: a call that hangs is killed after this long.
        let out = tokio::time::timeout(Duration::from_secs(30), child.wait_with_output())
            .await
            .map_err(|_| anyhow::anyhow!("{name} {} took over 30s", args.first().unwrap_or(&"")))??;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            let err = if err.trim().is_empty() { String::from_utf8_lossy(&out.stdout) } else { err };
            bail!("{name} {}: {}", args.first().unwrap_or(&""), super::redact_secrets(err.trim()));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    async fn hc(&self, args: &[&str]) -> Result<String> {
        if !core_running() {
            return Err(SpawnError("Herdr isn't running".into()).into());
        }
        match self.run_bin(hc_bin(), args).await {
            Ok(out) => Ok(out),
            Err(e) => {
                if e.downcast_ref::<SpawnError>().is_some() || is_unavailable(&format!("{e:#}")) {
                    invalidate_core_cache();
                }
                Err(e)
            }
        }
    }

    async fn hc_json(&self, args: &[&str]) -> Result<Value> {
        let out = self.hc(args).await?;
        let out = out.trim();
        if out.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(out).with_context(|| format!("hc {}: bad JSON", args.first().unwrap_or(&"")))
    }

    /// One terminal's record, as `hc get` gives it.
    async fn get(&self, block: &str) -> Result<Value> {
        self.hc_json(&["get", address(block), "--json"]).await
    }

    /// Paste and press Enter: `hc send`, which waits out a person's
    /// unfinished draft and won't type into a program that's blocked.
    /// Failures after reaching herdr-core (timeout, I/O error) are returned
    /// as `MaybeTyped` so delivery never types the message twice; spawn
    /// failures and known pre-typing refusals (including `unavailable` when
    /// core is down) stay retryable.
    pub async fn submit(&self, block: &str, text: &str) -> Result<()> {
        // After `--`, text that starts with `-` is text, never a flag.
        self.send_once(&["send", address(block), "--json", "--", text]).await
    }

    /// Paste and press Enter into the program's own dialog: `hc send
    /// --force`, which types even though it's blocked.
    pub async fn submit_into_dialog(&self, block: &str, text: &str) -> Result<()> {
        self.send_once(&["send", address(block), "--force", "--json", "--", text]).await
    }

    async fn send_once(&self, args: &[&str]) -> Result<()> {
        if !installed() {
            bail!("herdr-core isn't installed");
        }
        match self.hc(args).await {
            Ok(_) => Ok(()),
            Err(e) => {
                if e.downcast_ref::<SpawnError>().is_some() {
                    return Err(e);
                }
                let msg = format!("{e:#}");
                if refused_before_typing(&msg) { Err(e) } else { Err(super::MaybeTyped(msg).into()) }
            }
        }
    }

    pub async fn keys(&self, block: &str, keys: &[&str]) -> Result<()> {
        if keys.is_empty() {
            bail!("hc keys: no keys given");
        }
        let mut args = vec!["keys", address(block)];
        for k in keys {
            args.push(hc_key(k)?);
        }
        args.push("--json");
        self.hc(&args).await.map(|_| ())
    }

    pub async fn capture(&self, block: &str, lines: usize) -> Result<String> {
        let n = lines.to_string();
        let out = self.hc(&["read", address(block), "--lines", &n]).await?;
        let all: Vec<&str> = out.trim_end().lines().collect();
        Ok(all[all.len().saturating_sub(lines)..].join("\n"))
    }

    /// The terminal's status records, read now: root from `hc get`, merged
    /// with the latest subagent records from `hc events` (`hc get` keeps
    /// only the root record unless a newer herdr-core includes `records`).
    pub async fn records(&self, block: &str) -> Result<Vec<Record>> {
        let addr = address(block);
        let t = self.get(block).await?;
        let sub = if let Some(recs) = subagents_from_value(&t) {
            SUBAGENTS_UNKNOWN.lock().unwrap_or_else(|e| e.into_inner()).remove(addr);
            SUBAGENTS.lock().unwrap_or_else(|e| e.into_inner()).insert(addr.to_string(), recs.clone());
            recs
        } else {
            subagents_for(addr)
        };
        Ok(merge_records(root_record(&t), &sub))
    }

    /// Start `argv` in a new terminal labelled for the space `name` and
    /// either a tab of its own or the anchor's.
    /// The machines herdr-core reaches (`hc machine ls`): each one's `name`,
    /// `host`, and `state` (connected, connecting, needs_login, unreachable).
    pub async fn machines(&self) -> Result<Vec<Value>> {
        if !installed() {
            bail!("herdr-core isn't installed");
        }
        let v = self.hc_json(&["machine", "ls", "--json"]).await?;
        Ok(v["machines"].as_array().cloned().unwrap_or_default())
    }

    /// Run `argv` on `machine` with no terminal (`hc exec --on`), as given,
    /// no shell between: what it wrote, or an error with what it said.
    pub async fn exec_on(&self, machine: &str, argv: &[&str]) -> Result<Vec<u8>> {
        use base64::Engine;
        let mut args = vec!["exec", "--json", "--timeout", "20", "--on", machine, "--"];
        args.extend(argv);
        let v = self.hc_json(&args).await?;
        let b64 = base64::engine::general_purpose::STANDARD;
        let out = b64.decode(v["stdout"].as_str().unwrap_or_default()).context("hc exec: its output")?;
        if v["code"].as_i64() != Some(0) || v["timed_out"].as_bool() == Some(true) {
            let err = b64.decode(v["stderr"].as_str().unwrap_or_default()).unwrap_or_default();
            let err = super::redact_secrets(&String::from_utf8_lossy(&err));
            let why = if v["timed_out"].as_bool() == Some(true) { "it took too long".to_string() } else { err.trim().chars().take(300).collect() };
            bail!("on {machine}: {}", if why.is_empty() { format!("exit {}", v["code"]) } else { why });
        }
        Ok(out)
    }

    /// `on`: the machine to open it on (`hc run --on`), none for this Mac.
    /// Its address is then `machine/t7`.
    pub async fn open(&self, name: &str, label: &str, cwd: &str, argv: &[String], place: Place<'_>, on: Option<&str>) -> Result<Created> {
        if !installed() {
            bail!("Herdr isn't installed: install herdr-core (https://herdr.dev/core/), or set runtime to rex in Settings");
        }
        let space = slug(name);
        let (tab, tab_name, new_tab) = match place {
            Place::Tab => (format!("{space}.{}", slug(label)), label.to_string(), true),
            // `hc run` is layout-blind and has no split-direction flag: sharing
            // the anchor's `herdr.tab` puts it in that tab wherever the Herdr
            // app places splits (`dir` is ignored).
            Place::Beside { anchor, .. } => {
                let a = self.get(anchor).await.context("the pane to open beside")?;
                let labels = &a["labels"];
                match labels["herdr.tab"].as_str() {
                    Some(t) => (t.to_string(), labels["wh.tab"].as_str().unwrap_or(t).to_string(), false),
                    None => (format!("{space}.{}", slug(label)), label.to_string(), true),
                }
            }
        };
        let labels = [
            format!("herdr.space={space}"),
            format!("herdr.tab={tab}"),
            "wh=1".to_string(),
            format!("wh.session={name}"),
            format!("wh.tab={tab_name}"),
            format!("wh.pane={label}"),
        ];
        let mut args: Vec<&str> = vec!["run", "--bg", "--json", "--no-parent", "--no-notify", "--cwd", cwd];
        if let Some(m) = on {
            args.extend(["--on", m]);
        }
        for l in &labels {
            args.extend(["--label", l]);
        }
        args.push("--");
        args.extend(argv.iter().map(String::as_str));
        let v = self.hc_json(&args).await?;
        let addr = v["address"].as_str().context("hc run: no address")?.to_string();
        if new_tab {
            // The app names a space it made after its first terminal's folder
            // and a tab by its number; name them promptly once placed, retrying
            // briefly in case the app hasn't adopted the terminal yet.
            let (space, tab, name, tab_name) = (space.clone(), tab.clone(), name.to_string(), tab_name);
            tokio::spawn(async move {
                if !app_bin().is_file() {
                    return;
                }
                let h = Herdr;
                let mut space_ok = false;
                let mut tab_ok = false;
                let mut last_err = None;
                for wait_ms in [250, 750, 2000] {
                    sleep(Duration::from_millis(wait_ms)).await;
                    if !space_ok {
                        match h.app(&["do", "space.rename", &json!({ "id": space, "name": name }).to_string()]).await {
                            Ok(_) => space_ok = true,
                            Err(e) => last_err = Some(e),
                        }
                    }
                    if !tab_ok {
                        match h.app(&["do", "tab.rename", &json!({ "id": tab, "name": tab_name }).to_string()]).await {
                            Ok(_) => tab_ok = true,
                            Err(e) => last_err = Some(e),
                        }
                    }
                    if space_ok && tab_ok {
                        return;
                    }
                }
                if let Some(e) = last_err {
                    say!("Herdr app rename ({space}/{tab}): {e:#}");
                }
            });
        }
        Ok(Created { session_id: format!("{SPACE}{space}"), window_id: Some(format!("{TAB}{tab}")), block_id: pane_id(&addr) })
    }

    /// End the terminal's program, and remove it.
    pub async fn close(&self, block: &str) -> Result<()> {
        let t = address(block);
        let _ = self.hc(&["kill", t, "--json"]).await;
        self.hc(&["rm", t, "--json"]).await.map(|_| ())
    }

    pub async fn rename(&self, block: &str, name: &str) -> Result<()> {
        let addr = address(block);
        let l = format!("wh.pane={name}");
        self.hc(&["label", addr, &l, "--json"]).await?;
        if app_bin().is_file()
            && let Ok(t) = self.get(block).await
            && let Some(tab) = t["labels"]["herdr.tab"].as_str().filter(|s| !s.is_empty())
            && is_sole_in_tab(tab)
            && let Err(e) = self.app(&["do", "tab.rename", &json!({ "id": tab, "name": name }).to_string()]).await
        {
            say!("Herdr app tab.rename ({tab}): {e:#}");
        }
        Ok(())
    }

    async fn app(&self, args: &[&str]) -> Result<String> {
        let out = self.run_bin(app_bin(), args).await?;
        if out.contains("\"error\"") {
            bail!("herdr-app {}: {}", args.get(1).unwrap_or(&""), out.trim());
        }
        Ok(out)
    }

    /// Show the terminal in the Herdr app, in its tab, and bring the app
    /// to the front.
    pub async fn focus(&self, block: &str) -> Result<()> {
        let addr = address(block);
        if !app_bin().is_file() {
            bail!("the Herdr app isn't installed: the terminal is {addr} (`hc attach {addr}`)");
        }
        self.app(&["do", "agent.focus", &json!({ "terminal": addr }).to_string()]).await.with_context(|| format!("the Herdr app isn't open: attach with `hc attach {addr}`"))?;
        let _ = tokio::process::Command::new("open").args(["-b", APP_BUNDLE]).status().await;
        Ok(())
    }

    /// `hc events --json`: a snapshot of every terminal, then one line per change.
    fn events(&self) -> Result<Child> {
        if !core_running() {
            bail!("Herdr isn't running");
        }
        let mut c = self.command(hc_bin());
        c.args(["events", "--json"]).stdout(Stdio::piped()).stderr(Stdio::piped());
        c.spawn().with_context(|| format!("running {}", hc_bin().display()))
    }
}

/// Whether a failed `hc` call reported `unavailable` (core down/unreachable).
fn is_unavailable(err: &str) -> bool {
    if let Some(start) = err.find('{')
        && let Ok(v) = serde_json::from_str::<Value>(&err[start..])
        && let Some(kind) = v["error"]["kind"].as_str().or_else(|| v["error"]["data"]["kind"].as_str())
    {
        return kind == "unavailable";
    }
    false
}

/// Whether a failed `hc send` definitely never typed into the terminal:
/// `unavailable` (core down/unreachable) or a pre-typing refusal kind
/// (checked in both `error.kind` and JSON-RPC `error.data.kind`).
fn refused_before_typing(err: &str) -> bool {
    if let Some(start) = err.find('{')
        && let Ok(v) = serde_json::from_str::<Value>(&err[start..])
        && let Some(kind) = v["error"]["kind"].as_str().or_else(|| v["error"]["data"]["kind"].as_str())
    {
        return matches!(kind, "unavailable" | "blocked" | "agent_blocked" | "not_found" | "terminal_not_found" | "machine_unknown" | "invalid_args" | "invalid_params");
    }
    false
}

/// Wheelhouse's key names in hc's spelling. Rejects spellings real `hc keys`
/// doesn't accept so a bad name fails loudly instead of slipping through.
fn hc_key(k: &str) -> Result<&str> {
    let mapped = match k {
        "escape" => "esc",
        "return" => "enter",
        other => other,
    };
    if is_valid_hc_key(mapped) { Ok(mapped) } else { bail!("unknown Herdr key: {k:?}") }
}

fn is_valid_hc_key(k: &str) -> bool {
    if k.is_empty() {
        return false;
    }
    let mut rest = k;
    while let Some((mod_, after)) = rest.split_once('+') {
        if !matches!(mod_, "ctrl" | "alt" | "shift") || after.is_empty() {
            return false;
        }
        rest = after;
    }
    matches!(
        rest,
        "enter"
            | "esc"
            | "tab"
            | "backspace"
            | "delete"
            | "space"
            | "up"
            | "down"
            | "left"
            | "right"
            | "home"
            | "end"
            | "pageup"
            | "pagedown"
            | "insert"
            | "f1"
            | "f2"
            | "f3"
            | "f4"
            | "f5"
            | "f6"
            | "f7"
            | "f8"
            | "f9"
            | "f10"
            | "f11"
            | "f12"
    ) || (rest.len() == 1 && rest.bytes().next().is_some_and(|b| (0x21..=0x7e).contains(&b)))
}

/// Latest subagent status records per terminal address from `hc events`:
/// `hc get` returns only the root record, so `Herdr::records` merges these in.
static SUBAGENTS: std::sync::Mutex<BTreeMap<String, Vec<Record>>> = std::sync::Mutex::new(BTreeMap::new());
/// Live Herdr terminal addresses whose subagent records are unknown after a
/// `missed` resync or reconnect (until a `status` event or `records` arrives).
static SUBAGENTS_UNKNOWN: std::sync::Mutex<std::collections::BTreeSet<String>> = std::sync::Mutex::new(std::collections::BTreeSet::new());

fn subagents_for(addr: &str) -> Vec<Record> {
    SUBAGENTS.lock().unwrap_or_else(|e| e.into_inner()).get(addr).cloned().unwrap_or_default()
}

/// Whether `block`'s subagent status records are unconfirmed after a Herdr
/// resync or reconnect, so PB-7 / approval guards should stay conservative.
pub fn subagents_unknown(block: &str) -> bool {
    SUBAGENTS_UNKNOWN.lock().unwrap_or_else(|e| e.into_inner()).contains(address(block))
}

fn subagents_from_value(v: &Value) -> Option<Vec<Record>> {
    let o = v.get("records")?.as_object()?;
    Some(o.iter().filter(|(id, _)| !id.is_empty()).filter_map(|(id, r)| record_of(id, r)).collect())
}

/// Live terminal count per `herdr.tab` label from `hc events`: `wh name`
/// renames the Herdr tab only when this terminal is the sole occupant.
static TAB_COUNTS: std::sync::Mutex<BTreeMap<String, usize>> = std::sync::Mutex::new(BTreeMap::new());

fn tab_counts_of(terms: &BTreeMap<String, Term>) -> BTreeMap<String, usize> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for t in terms.values() {
        if t.rec["state"].as_str().is_some_and(|s| s != "live") {
            continue;
        }
        if let Some(tab) = t.rec["labels"]["herdr.tab"].as_str().filter(|s| !s.is_empty()) {
            *counts.entry(tab.to_string()).or_default() += 1;
        }
    }
    counts
}

fn is_sole_in_tab(tab: &str) -> bool {
    TAB_COUNTS.lock().unwrap_or_else(|e| e.into_inner()).get(tab).copied() == Some(1)
}

fn sync_subagents(terms: &BTreeMap<String, Term>) {
    let next: BTreeMap<String, Vec<Record>> =
        terms.iter().filter(|(_, t)| t.rec["state"].as_str().is_none_or(|s| s == "live") && !t.sub.is_empty()).map(|(a, t)| (a.clone(), t.sub.clone())).collect();
    let unknown: std::collections::BTreeSet<String> =
        terms.iter().filter(|(_, t)| t.rec["state"].as_str().is_none_or(|s| s == "live") && t.sub_unknown).map(|(a, _)| a.clone()).collect();
    *SUBAGENTS.lock().unwrap_or_else(|e| e.into_inner()) = next;
    *SUBAGENTS_UNKNOWN.lock().unwrap_or_else(|e| e.into_inner()) = unknown;
    *TAB_COUNTS.lock().unwrap_or_else(|e| e.into_inner()) = tab_counts_of(terms);
}

fn merge_records(root: Option<Record>, sub: &[Record]) -> Vec<Record> {
    root.into_iter().chain(sub.iter().filter(|r| !r.is_root()).cloned()).collect()
}

/// A label value hc takes: the name, lowercased, with anything but
/// letters, digits, `.`, `_` and `-` made `-`.
fn slug(s: &str) -> String {
    let s: String = s.trim().chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c.to_ascii_lowercase() } else { '-' }).collect();
    if s.is_empty() { "wheelhouse".into() } else { s }
}

/// A terminal's root status as a Rex-shaped record, timed by `status_ms`.
fn root_record(t: &Value) -> Option<Record> {
    let s = t.get("status").filter(|s| s.is_object())?;
    let mut r = record_of("", s)?;
    r.updated_at = t["status_ms"].as_i64().and_then(crate::time::from_unix_ms);
    Some(r)
}

fn record_of(id: &str, v: &Value) -> Option<Record> {
    let str_of = |k: &str| v[k].as_str().filter(|s| !s.is_empty()).map(str::to_string);
    Some(Record {
        id: id.to_string(),
        state: str_of("state")?,
        kind: str_of("kind"),
        app: str_of("app"),
        effective_app: None,
        title: str_of("title"),
        msg: str_of("msg"),
        updated_at: str_of("updated_at").or_else(|| v["status_ms"].as_i64().and_then(crate::time::from_unix_ms)),
        owner: None,
    })
}

// ---------------------------------------------------------------------------
// Following herdr-core

/// One terminal as the follower knows it: its record, the subagents'
/// status records its events carried, and whether subagent records are
/// unconfirmed after a resync/reconnect.
#[derive(Default)]
struct Term {
    rec: Value,
    sub: Vec<Record>,
    sub_unknown: bool,
}

/// `Storefront / Claude Code` → `("Storefront", "Claude Code")`: where the app
/// shows a terminal, from its `where` label.
fn place_of(labels: &Value) -> (Option<&str>, Option<&str>) {
    match labels["where"].as_str() {
        Some(w) => match w.split_once(" / ") {
            Some((space, tab)) => (Some(space), Some(tab)),
            None => (Some(w), None),
        },
        None => (None, None),
    }
}

/// The Herdr part of the mirror, from every live terminal.
fn build(terms: &BTreeMap<String, Term>) -> Mirror {
    let mut m = Mirror::default();
    for (addr, t) in terms {
        let rec = &t.rec;
        if rec["state"].as_str().is_some_and(|s| s != "live") {
            continue;
        }
        let labels = &rec["labels"];
        let (where_space, where_tab) = place_of(labels);
        let space = labels["herdr.space"].as_str().unwrap_or_default();
        let sid = format!("{SPACE}{space}");
        let session = m.sessions.entry(sid.clone()).or_insert_with(|| Session {
            runtime: Kind::Herdr,
            session_id: sid.clone(),
            label: labels["wh.session"].as_str().or(where_space).map(str::to_string).unwrap_or_else(|| if space.is_empty() { "herdr".into() } else { space.to_string() }),
            windows: vec![],
            host: None,
            coverage: crate::mirror::Coverage::Complete,
        });
        let window_id = labels["herdr.tab"].as_str().map(|t| format!("{TAB}{t}"));
        if let Some(w) = &window_id
            && !session.windows.iter().any(|x| &x.window_id == w)
        {
            let label = labels["wh.tab"].as_str().or(where_tab).unwrap_or(w.trim_start_matches(TAB)).to_string();
            session.windows.push(Window { window_id: w.clone(), label });
        }
        let block = pane_id(addr);
        let mut p = Pane::new(&sid, &block);
        p.window_id = window_id;
        p.label = labels["wh.pane"].as_str().or(rec["name"].as_str()).unwrap_or_default().to_string();
        p.records = root_record(rec).into_iter().chain(t.sub.iter().cloned()).map(|r| (r.id.clone(), r)).collect();
        match rec.get("foreground").filter(|f| f.is_object()) {
            Some(fg) => p.set_foreground(fg),
            None => p.set_reported_cwd(rec["cwd"].as_str()),
        }
        m.panes.insert(block, p);
    }
    m
}

/// Follow herdr-core for as long as the hub runs. Not installed, it's
/// looked for again every minute, quietly; lost, it's followed again,
/// backing off to 30s.
pub async fn follow(shared: Shared) {
    let mut backoff = Duration::from_secs(1);
    let mut said_missing = false;
    loop {
        if !installed() {
            SUBAGENTS.lock().unwrap_or_else(|e| e.into_inner()).clear();
            SUBAGENTS_UNKNOWN.lock().unwrap_or_else(|e| e.into_inner()).clear();
            TAB_COUNTS.lock().unwrap_or_else(|e| e.into_inner()).clear();
            {
                let mut core = shared.lock();
                if core.mirror.link(Kind::Herdr).connected || !said_missing {
                    let changed = core.mirror.replace(Kind::Herdr, Mirror::default());
                    core.mirror.set_link(Kind::Herdr, false, None, false);
                    agents::reconcile(&mut core, changed);
                    core.live_changed();
                }
            }
            said_missing = true;
            sleep(Duration::from_secs(60)).await;
            continue;
        }
        said_missing = false;
        let started = std::time::Instant::now();
        let err = follow_once(&shared).await.err().map(|e| format!("{e:#}"));
        invalidate_core_cache();
        let plain = super::plain_link_error(Kind::Herdr, err.as_deref());
        {
            let mut core = shared.lock();
            core.mirror.set_link(Kind::Herdr, false, Some(plain), installed());
            core.live_changed();
        }
        say!("lost Herdr: {}", err.as_deref().unwrap_or("event stream ended"));
        if started.elapsed() > Duration::from_secs(60) {
            backoff = Duration::from_secs(1);
        }
        sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

/// What applying one `hc events --json` line did.
#[derive(Debug, PartialEq, Eq)]
enum EventEffect {
    Snapshot,
    Changed,
    Ignored,
}

/// Apply one parsed `hc events --json` line to `terms` and `stale`.
/// Returns an error on `missed`, which tells the follower to resync from a
/// fresh snapshot.
fn apply_event(terms: &mut BTreeMap<String, Term>, stale: &mut BTreeMap<String, (u32, tokio::time::Instant)>, msg: &Value, now: tokio::time::Instant) -> Result<EventEffect> {
    if let Some(all) = msg["terminals"].as_array() {
        *terms = all
            .iter()
            .filter_map(|t| {
                let addr = t["address"].as_str()?.to_string();
                let is_live = t["state"].as_str().is_none_or(|s| s == "live");
                let (sub, sub_unknown) = match subagents_from_value(t) {
                    Some(recs) => (recs, false),
                    // Any snapshot without `records` (first connect after hub
                    // restart OR a resync after reconnect) leaves subagent
                    // prompts unconfirmed until `hc get` or a `status` event.
                    None => (vec![], is_live),
                };
                Some((addr, Term { rec: t.clone(), sub, sub_unknown }))
            })
            .collect();
        stale.clear();
        for (addr, t) in terms.iter() {
            if t.sub_unknown {
                stale.insert(addr.clone(), (0, now));
            }
        }
        return Ok(EventEffect::Snapshot);
    }
    match msg["method"].as_str() {
        // Events were dropped: start again from a snapshot.
        Some("missed") => bail!("hc missed events"),
        Some("event") => {}
        _ => return Ok(EventEffect::Ignored),
    }
    let p = &msg["params"];
    let Some(addr) = p["terminal"].as_str().map(str::to_string) else { return Ok(EventEffect::Ignored) };
    let data = &p["data"];
    match p["type"].as_str().unwrap_or_default() {
        "created" => {
            terms.insert(addr.clone(), Term { rec: data.clone(), sub: vec![], sub_unknown: false });
            stale.remove(&addr);
        }
        "removed" | "finished" => {
            terms.remove(&addr);
            stale.remove(&addr);
        }
        "status" => {
            let t = terms.entry(addr.clone()).or_default();
            t.rec["status"] = data["status"].clone();
            t.rec["status_ms"] = json!(time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000);
            t.sub = data["records"].as_object().map(|o| o.iter().filter(|(id, _)| !id.is_empty()).filter_map(|(id, r)| record_of(id, r)).collect()).unwrap_or_default();
            t.sub_unknown = false;
            stale.insert(addr, (0, now));
        }
        "labels" => terms.entry(addr).or_default().rec["labels"] = data["labels"].clone(),
        "title" => terms.entry(addr).or_default().rec["title"] = data["title"].clone(),
        "foreground" => terms.entry(addr).or_default().rec["foreground"] = data.clone(),
        _ => return Ok(EventEffect::Ignored),
    }
    Ok(EventEffect::Changed)
}

/// Apply a completed `hc get` refresh to a tracked terminal, adopting any
/// subagent `records` returned and clearing `sub_unknown` so a blocked pane
/// cannot stay stuck refusing approval after a restart or resync.
fn apply_get_refresh(t: &mut Term, fresh: &Value) {
    for k in ["status", "status_ms", "foreground", "labels", "title", "state"] {
        if let Some(v) = fresh.get(k) {
            t.rec[k] = v.clone();
        }
    }
    if let Some(recs) = subagents_from_value(fresh) {
        t.sub = recs;
    }
    t.sub_unknown = false;
}

async fn follow_once(shared: &Shared) -> Result<()> {
    let h = Herdr;
    let mut child = h.events()?;
    let stdout = child.stdout.take().context("events stdout")?;
    let (stderr_task, stderr_last) = match child.stderr.take() {
        Some(err) => {
            let (t, l) = super::drain_stderr("Herdr".into(), err);
            (Some(t), Some(l))
        }
        None => (None, None),
    };
    let mut lines = BufReader::new(stdout).lines();
    let mut terms: BTreeMap<String, Term> = BTreeMap::new();
    let mut first = true;
    // Terminals whose status changed: read again with `hc get` for the
    // exact report time the approval guard compares, retrying with backoff
    // until it lands or the terminal goes away.
    let mut stale: BTreeMap<String, (u32, tokio::time::Instant)> = BTreeMap::new();
    let mut tick = tokio::time::interval(Duration::from_millis(300));
    let res = loop {
        tokio::select! {
            _ = tick.tick(), if !stale.is_empty() => {
                let now = tokio::time::Instant::now();
                let due: Vec<(String, u32)> = stale.iter().filter(|(addr, (_, at))| *at <= now && terms.contains_key(*addr)).map(|(a, (n, _))| (a.clone(), *n)).collect();
                // Drop entries whose terminal is no longer tracked.
                stale.retain(|addr, _| terms.contains_key(addr));
                let mut updated = false;
                for (addr, tries) in due {
                    match h.get(&addr).await {
                        Ok(fresh) => {
                            stale.remove(&addr);
                            if let Some(t) = terms.get_mut(&addr) {
                                apply_get_refresh(t, &fresh);
                                updated = true;
                            }
                        }
                        Err(e) => {
                            let next_tries = tries.saturating_add(1);
                            if tries == 0 {
                                say!("Herdr refresh {addr} failed, will retry: {e:#}");
                            }
                            if terms.contains_key(&addr) {
                                let shift = tries.min(4);
                                let wait = Duration::from_millis(300u64.saturating_mul(1u64 << shift)).min(Duration::from_secs(5));
                                stale.insert(addr, (next_tries, tokio::time::Instant::now() + wait));
                            }
                        }
                    }
                }
                if updated {
                    publish(shared, &terms, false);
                }
            }
            line = lines.next_line() => {
                let line = match line {
                    Ok(Some(l)) => l,
                    Ok(None) => break Err(anyhow::anyhow!("event stream ended")),
                    Err(e) => break Err(e.into()),
                };
                let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
                match apply_event(&mut terms, &mut stale, &msg, tokio::time::Instant::now()) {
                    Ok(EventEffect::Snapshot) => {
                        publish(shared, &terms, first);
                        if first {
                            say!("following Herdr");
                        }
                        first = false;
                    }
                    Ok(EventEffect::Changed) => publish(shared, &terms, false),
                    Ok(EventEffect::Ignored) => {}
                    Err(e) => break Err(e),
                }
            }
        }
    };
    if let Some(task) = stderr_task {
        let _ = tokio::time::timeout(Duration::from_millis(50), task).await;
    }
    let tail = stderr_last.and_then(|l| l.lock().unwrap_or_else(|e| e.into_inner()).clone());
    match (res, tail) {
        (Err(e), Some(t)) if e.to_string() == "event stream ended" => bail!("event stream ended: {t}"),
        (r, _) => r,
    }
}

/// Put the terminals in the mirror, and reconcile the dockets of panes that
/// changed. The first time, also every agent the record thinks is open in
/// Herdr, so dockets whose terminals went away while the hub was down are
/// released.
fn publish(shared: &Shared, terms: &BTreeMap<String, Term>, first: bool) {
    sync_subagents(terms);
    let mut m = build(terms);
    let mut core = shared.lock();
    // Another fleet Mac's machine runs its own hub: its terminals aren't
    // this hub's to follow, hook, approve or paste into.
    let foreign = core.link.foreign("herdr");
    if !foreign.is_empty() {
        m.panes.retain(|b, _| machine_of(b).is_none_or(|x| !foreign.contains(x)));
        m.sessions.retain(|_, s| s.host.as_deref().is_none_or(|h| !foreign.contains(h)));
    }
    let mut changed = core.mirror.replace(Kind::Herdr, m);
    if first {
        core.mirror.set_link(Kind::Herdr, true, None, true);
        changed.extend(core.mirror.panes.values().filter(|p| p.runtime == Kind::Herdr).map(|p| p.block_id.clone()));
        changed.extend(core.agents.by_block.keys().filter(|b| super::of(b) == Kind::Herdr).cloned());
        core.live_changed();
    }
    if !changed.is_empty() {
        agents::reconcile(&mut core, changed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term(addr: &str, labels: Value, status: Value) -> (String, Term) {
        let rec = json!({ "address": addr, "state": "live", "cwd": "/w", "labels": labels, "status": status, "status_ms": 1795481147023i64,
                          "foreground": { "name": "claude", "cwd": "/w/repo" } });
        (addr.to_string(), Term { rec, sub: vec![], sub_unknown: false })
    }

    #[test]
    fn terminals_become_sessions_tabs_and_panes() {
        let terms: BTreeMap<String, Term> = [
            term(
                "t2h",
                json!({ "herdr.space": "sp36", "herdr.tab": "tb77", "where": "Storefront / Claude Code" }),
                json!({ "state": "blocked", "kind": "permission", "app": "claude-code", "msg": "Run ls?" }),
            ),
            term(
                "t3a",
                json!({ "herdr.space": "wheelhouse", "herdr.tab": "wheelhouse.d-12", "wh.session": "wheelhouse", "wh.tab": "D-12", "wh.pane": "D-12", "where": "rex-hub / 1" }),
                json!({ "state": "idle", "app": "codex" }),
            ),
            term("t3b", json!({}), Value::Null),
        ]
        .into_iter()
        .collect();
        let m = build(&terms);

        let p = &m.panes["herdr:t2h"];
        assert_eq!(p.runtime, Kind::Herdr);
        assert_eq!(p.session_id, "herdr:space:sp36");
        assert_eq!(m.session_label("herdr:space:sp36"), "Storefront");
        assert_eq!(m.sessions["herdr:space:sp36"].windows[0].label, "Claude Code");
        let r = p.root().unwrap();
        assert_eq!((r.state.as_str(), r.kind.as_deref(), r.msg.as_deref()), ("blocked", Some("permission"), Some("Run ls?")));
        assert_eq!(r.updated_at.as_deref(), Some("2026-11-24T00:45:47.023Z"));
        assert_eq!(p.app(), Some("claude-code"));
        assert_eq!(p.cwd.as_deref(), Some("/w/repo"));

        // Wheelhouse's own: found by its names, whatever the app calls them.
        let q = &m.panes["herdr:t3a"];
        assert_eq!((m.session_label(&q.session_id), q.label.as_str()), ("wheelhouse", "D-12"));
        assert_eq!(m.sessions[&q.session_id].windows[0].label, "D-12");

        // A terminal with no space or status is still a pane, not an agent.
        let s = &m.panes["herdr:t3b"];
        assert_eq!(m.session_label(&s.session_id), "herdr");
        assert!(s.root().is_none());
    }

    #[test]
    fn a_finished_terminal_is_no_pane() {
        let (a, mut t) = term("t9", json!({}), Value::Null);
        t.rec["state"] = json!("finished");
        let m = build(&[(a, t)].into_iter().collect());
        assert!(m.panes.is_empty());
    }

    #[test]
    fn keys_and_names() {
        assert_eq!(hc_key("escape").unwrap(), "esc");
        assert_eq!(hc_key("return").unwrap(), "enter");
        assert_eq!(hc_key("1").unwrap(), "1");
        assert_eq!(hc_key("left").unwrap(), "left");
        assert_eq!(hc_key("right").unwrap(), "right");
        assert_eq!(hc_key("up").unwrap(), "up");
        assert_eq!(hc_key("ctrl+e").unwrap(), "ctrl+e");
        assert_eq!(hc_key("alt+m").unwrap(), "alt+m");
        assert_eq!(hc_key("backspace").unwrap(), "backspace");
        for bad in ["", "meta+m", "bogus", "ctrl+", "ctrl+bogus", "\x1b"] {
            assert!(hc_key(bad).is_err(), "{bad:?} should be rejected");
        }
        assert_eq!(slug("wheelhouse-reviews"), "wheelhouse-reviews");
        assert_eq!(slug("D-12 · builder"), "d-12---builder");
        assert_eq!(address("herdr:t2h"), "t2h");
        assert_eq!(pane_id("t2h"), "herdr:t2h");
    }

    #[test]
    fn send_refusals_vs_may_have_typed() {
        assert!(refused_before_typing(r#"hc send: {"error":{"kind":"unavailable","message":"herdr-core is not running"}}"#));
        assert!(refused_before_typing(r#"hc send: {"error":{"code":-32000,"message":"core down","data":{"kind":"unavailable"}}}"#));
        assert!(refused_before_typing(r#"hc send: {"error":{"kind":"blocked","message":"blocked"}}"#));
        assert!(refused_before_typing(r#"hc send: {"error":{"kind":"not_found","message":"no terminal"}}"#));
        assert!(!refused_before_typing(r#"hc send: {"error":{"kind":"io","message":"send failed after typing"}}"#));
        assert!(!refused_before_typing("hc send took over 30s"));
    }

    #[test]
    fn tab_counts_distinguish_solo_and_shared_tabs() {
        let terms: BTreeMap<String, Term> = [
            term("t1", json!({ "herdr.space": "w", "herdr.tab": "w.solo" }), json!({ "state": "idle" })),
            term("t2", json!({ "herdr.space": "w", "herdr.tab": "w.shared" }), json!({ "state": "idle" })),
            term("t3", json!({ "herdr.space": "w", "herdr.tab": "w.shared" }), json!({ "state": "idle" })),
        ]
        .into_iter()
        .collect();
        let counts = tab_counts_of(&terms);
        assert_eq!(counts.get("w.solo"), Some(&1));
        assert_eq!(counts.get("w.shared"), Some(&2));
    }

    #[test]
    fn incremental_events_update_terms_and_subagents() {
        let mut terms = BTreeMap::new();
        let mut stale = BTreeMap::new();
        let now = tokio::time::Instant::now();

        let snap = json!({"terminals": [{"address": "t1", "state": "live", "cwd": "/w", "labels": {"herdr.space": "s", "wh.pane": "a"}, "status": {"state": "idle", "app": "claude-code"}, "status_ms": 1000}]});
        assert_eq!(apply_event(&mut terms, &mut stale, &snap, now).unwrap(), EventEffect::Snapshot);
        assert!(terms.contains_key("t1"));
        assert!(terms["t1"].sub_unknown, "snapshot without records starts sub_unknown");
        assert!(stale.contains_key("t1"), "snapshot without records schedules hc get refresh");

        let created = json!({"method": "event", "params": {"terminal": "t2", "type": "created", "data": {"address": "t2", "state": "live", "cwd": "/w", "labels": {"herdr.space": "s", "wh.pane": "b"}, "status": {"state": "idle", "app": "claude-code"}, "status_ms": 2000}}});
        assert_eq!(apply_event(&mut terms, &mut stale, &created, now).unwrap(), EventEffect::Changed);
        assert!(terms.contains_key("t2"));

        let status = json!({"method": "event", "params": {"terminal": "t2", "type": "status", "data": {
            "status": {"state": "working", "app": "claude-code"},
            "records": {
                "": {"state": "working", "app": "claude-code"},
                "sub1": {"state": "blocked", "kind": "permission", "app": "claude-code", "msg": "Run ls?", "updated_at": "2026-12-06T10:00:00Z"}
            }
        }}});
        assert_eq!(apply_event(&mut terms, &mut stale, &status, now).unwrap(), EventEffect::Changed);
        assert!(stale.contains_key("t2"));
        assert_eq!(terms["t2"].sub.len(), 1);
        assert_eq!(terms["t2"].sub[0].id, "sub1");
        let merged = merge_records(root_record(&terms["t2"].rec), &terms["t2"].sub);
        assert_eq!(merged.len(), 2);

        let labels = json!({"method": "event", "params": {"terminal": "t2", "type": "labels", "data": {"labels": {"herdr.space": "s", "wh.pane": "critic"}}}});
        assert_eq!(apply_event(&mut terms, &mut stale, &labels, now).unwrap(), EventEffect::Changed);
        assert_eq!(terms["t2"].rec["labels"]["wh.pane"], "critic");

        let fg = json!({"method": "event", "params": {"terminal": "t2", "type": "foreground", "data": {"name": "claude", "cwd": "/w/sub"}}});
        assert_eq!(apply_event(&mut terms, &mut stale, &fg, now).unwrap(), EventEffect::Changed);
        assert_eq!(terms["t2"].rec["foreground"]["cwd"], "/w/sub");

        let finished = json!({"method": "event", "params": {"terminal": "t2", "type": "finished", "data": {}}});
        assert_eq!(apply_event(&mut terms, &mut stale, &finished, now).unwrap(), EventEffect::Changed);
        assert!(!terms.contains_key("t2"));
        assert!(!stale.contains_key("t2"));

        let missed = json!({"method": "missed", "params": {}});
        assert!(apply_event(&mut terms, &mut stale, &missed, now).is_err());

        // First snapshot after a hub restart (without `records`) marks blocked/working
        // terminals `sub_unknown` and schedules an `hc get` refresh; the refresh clears
        // `sub_unknown` even when `hc get` omits `records` (today's herdr-core), AND
        // populates subagents when `records` is present.
        let restart_snap = json!({"terminals": [
            {"address": "t-blocked", "state": "live", "cwd": "/w", "labels": {"herdr.space": "s"}, "status": {"state": "blocked", "kind": "permission", "app": "claude-code", "msg": "Allow?"}, "status_ms": 3000},
            {"address": "t-sub", "state": "live", "cwd": "/w", "labels": {"herdr.space": "s"}, "status": {"state": "working", "app": "claude-code"}, "status_ms": 3000}
        ]});
        assert_eq!(apply_event(&mut terms, &mut stale, &restart_snap, now).unwrap(), EventEffect::Snapshot);
        assert!(terms["t-blocked"].sub_unknown, "restart snapshot without records must mark subagents unknown");
        assert!(terms["t-sub"].sub_unknown);
        assert!(stale.contains_key("t-blocked"));
        assert!(stale.contains_key("t-sub"));
        sync_subagents(&terms);
        assert!(subagents_unknown("herdr:t-blocked"));
        assert!(subagents_unknown("herdr:t-sub"));

        // `hc get` without `records` (today's herdr-core) clears `sub_unknown` so a blocked pane never sticks.
        apply_get_refresh(
            terms.get_mut("t-blocked").unwrap(),
            &json!({"status": {"state": "blocked", "kind": "permission", "app": "claude-code", "msg": "Allow?"}, "status_ms": 3001}),
        );
        assert!(!terms["t-blocked"].sub_unknown, "hc get refresh must clear sub_unknown even without records");

        // `hc get` with `records` adopts the pending subagent prompt AND clears `sub_unknown`.
        apply_get_refresh(
            terms.get_mut("t-sub").unwrap(),
            &json!({
                "status": {"state": "working", "app": "claude-code"},
                "status_ms": 3002,
                "records": {
                    "": {"state": "working", "app": "claude-code"},
                    "sub-pending": {"state": "blocked", "kind": "permission", "app": "claude-code", "msg": "Run rm?", "updated_at": "2026-12-06T10:00:00Z"}
                }
            }),
        );
        assert!(!terms["t-sub"].sub_unknown);
        assert_eq!(terms["t-sub"].sub.len(), 1);
        assert_eq!(terms["t-sub"].sub[0].id, "sub-pending");
        sync_subagents(&terms);
        assert!(!subagents_unknown("herdr:t-blocked"));
        assert!(!subagents_unknown("herdr:t-sub"));
        assert_eq!(subagents_for("t-sub").len(), 1);
    }

    static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    async fn rejects_unknown_keys_before_calling_hc() {
        let _guard = ENV_LOCK.lock().await;
        let prev_hc = std::env::var_os("WH_HC");
        let prev_sock = std::env::var_os("HC_SOCKET");
        unsafe {
            std::env::set_var("WH_HC", "/usr/bin/true");
            std::env::remove_var("HC_SOCKET");
        }
        let res = Herdr.keys("herdr:t1", &["meta+m"]).await;
        match prev_hc {
            Some(v) => unsafe { std::env::set_var("WH_HC", v) },
            None => unsafe { std::env::remove_var("WH_HC") },
        }
        match prev_sock {
            Some(v) => unsafe { std::env::set_var("HC_SOCKET", v) },
            None => unsafe { std::env::remove_var("HC_SOCKET") },
        }
        let err = res.expect_err("PB-9: unknown key must be refused before invoking hc");
        assert!(err.to_string().contains("meta+m"), "clear error naming the key: {err:#}");
    }

    #[tokio::test]
    async fn core_running_checks_listening_socket_without_spawning_hc() {
        let _guard = ENV_LOCK.lock().await;
        let prev_hc = std::env::var_os("WH_HC");
        let prev_sock = std::env::var_os("HC_SOCKET");
        let sock = std::env::temp_dir().join(format!("wh-pb3-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        unsafe {
            std::env::set_var("WH_HC", "/usr/bin/true");
            std::env::set_var("HC_SOCKET", &sock);
        }
        invalidate_core_cache();
        assert!(!core_running(), "missing socket must report core not running");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        invalidate_core_cache();
        assert!(core_running(), "listening socket must report core running");
        drop(listener);
        let _ = std::fs::remove_file(&sock);
        invalidate_core_cache();
        assert!(!core_running(), "removed socket must report core not running again");
        match prev_hc {
            Some(v) => unsafe { std::env::set_var("WH_HC", v) },
            None => unsafe { std::env::remove_var("WH_HC") },
        }
        match prev_sock {
            Some(v) => unsafe { std::env::set_var("HC_SOCKET", v) },
            None => unsafe { std::env::remove_var("HC_SOCKET") },
        }
        invalidate_core_cache();
    }

    #[test]
    fn core_running_cache_hits_expires_and_invalidates() {
        let mut state = CoreProbe::default();
        let paths = vec![PathBuf::from("/tmp/wh-test-missing.sock")];
        let t0 = std::time::Instant::now();
        let mut probes = 0usize;

        // First call probes and caches false; logged_down flips true once.
        assert!(!core_running_with(&mut state, t0, &paths, |_| {
            probes += 1;
            false
        }));
        assert_eq!(probes, 1);
        assert!(state.logged_down);

        // Within 2 s TTL: cache hit, no probe.
        assert!(!core_running_with(&mut state, t0 + Duration::from_secs(1), &paths, |_| {
            probes += 1;
            true
        }));
        assert_eq!(probes, 1);

        // Past 2 s TTL: re-probes, flips to true, resets logged_down.
        assert!(core_running_with(&mut state, t0 + CORE_CACHE_TTL, &paths, |_| {
            probes += 1;
            true
        }));
        assert_eq!(probes, 2);
        assert!(!state.logged_down);

        // Invalidation forces immediate re-probe even within TTL.
        state.cached = None;
        assert!(!core_running_with(&mut state, t0 + CORE_CACHE_TTL + Duration::from_millis(100), &paths, |_| {
            probes += 1;
            false
        }));
        assert_eq!(probes, 3);
        assert!(state.logged_down);
    }

    #[test]
    fn replacing_herdr_leaves_rex_alone() {
        let mut m = Mirror::default();
        m.apply_pane_status("session:1", "block:1", vec![], None, None);
        let terms: BTreeMap<String, Term> = [term("t1", json!({ "herdr.space": "s" }), json!({ "state": "idle", "app": "codex" }))].into_iter().collect();
        let changed = m.replace(Kind::Herdr, build(&terms));
        assert_eq!(changed, ["herdr:t1".to_string()].into_iter().collect());
        assert!(m.panes.contains_key("block:1"));
        // The same again changes nothing; an empty Herdr drops only its own.
        assert!(m.replace(Kind::Herdr, build(&terms)).is_empty());
        let changed = m.replace(Kind::Herdr, Mirror::default());
        assert_eq!(changed, ["herdr:t1".to_string()].into_iter().collect());
        assert_eq!(m.panes.keys().collect::<Vec<_>>(), ["block:1"]);
    }
}
