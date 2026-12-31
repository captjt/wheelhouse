//! The Rex runtime: a thin wrapper over the `rex` CLI, and the follower
//! that mirrors the local Rex server. Wheelhouse talks to Rex only through
//! the documented CLI, so it keeps working as Rex's wire protocol changes.
//! (Ported from rex-inbox.)

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, Command};

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncBufReadExt;
use tokio::io::BufReader;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, sleep_until};

use super::{Created, Kind};
use crate::agents;
use crate::hub::Shared;
use crate::mirror::{Changes, Coverage, Mirror, Pane, Record, Session, SessionSnapshot, TERMINAL, Window};

/// Where the Rex Server app installs the CLI on macOS, for when `rex` is
/// not on PATH (a LaunchAgent's PATH is short).
const APP_REX: &str = "Library/Application Support/com.superlogical.rex/RexServer/Versions/Current/Rex Server.app/Contents/MacOS/rex";

pub fn rex_bin() -> PathBuf {
    if let Some(p) = std::env::var_os("WH_REX") {
        return PathBuf::from(p);
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join("rex");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    crate::paths::home().join(APP_REX)
}

/// Whether the Rex CLI is on this Mac.
pub fn installed() -> bool {
    rex_bin().is_file()
}

/// A Rex server: the local one, or a host from `rex hosts` (`server`, its
/// label, given to `rex -S`). A call about a session or pane on a host goes
/// to that host's server, whichever `Rex` makes it: the followers keep
/// which server each one is on ([`host_of`]).
#[derive(Clone, Debug, Default)]
pub struct Rex {
    pub server: Option<String>,
}

/// Which Rex host each session and pane is on, by id: those on the local
/// server aren't in it. Kept by the hosts' followers, and by the record for
/// the agents it knows (so a host that's slow to answer at startup doesn't
/// have its agents taken for this Mac's).
static HOSTS: std::sync::Mutex<std::collections::BTreeMap<String, String>> = std::sync::Mutex::new(std::collections::BTreeMap::new());

fn hosts_map() -> std::sync::MutexGuard<'static, std::collections::BTreeMap<String, String>> {
    HOSTS.lock().unwrap_or_else(|e| e.into_inner())
}

/// The Rex host a session or pane id is on, `None` for the local server.
pub fn host_of(id: &str) -> Option<String> {
    hosts_map().get(id).cloned()
}

/// Per-server resync wake handles, keyed by Rex host (`None`: local server).
/// `agents::adopt` nudges the follower so a newly adopted pane is confirmed
/// (or proved absent) by a full read that started after adoption.
static RESYNC_NOTIFY: std::sync::Mutex<std::collections::BTreeMap<Option<String>, Arc<tokio::sync::Notify>>> = std::sync::Mutex::new(std::collections::BTreeMap::new());

fn resync_notify(server: Option<&str>) -> Arc<tokio::sync::Notify> {
    RESYNC_NOTIFY.lock().unwrap_or_else(|e| e.into_inner()).entry(server.map(str::to_string)).or_insert_with(|| Arc::new(tokio::sync::Notify::new())).clone()
}

/// Request a full resync on `server` (`None`: local Rex) soon.
pub fn request_resync(server: Option<&str>) {
    resync_notify(server).notify_one();
}

/// Forget every session and pane on `host`: it's gone from `rex hosts`.
fn forget_host(host: &str) {
    hosts_map().retain(|_, h| h != host);
}

/// Note that the session or pane `id` is on `host` (`None`: the local server).
pub fn remember(id: &str, host: Option<&str>) {
    let mut m = hosts_map();
    match host {
        Some(h) => {
            m.insert(id.to_string(), h.to_string());
        }
        None => {
            m.remove(id);
        }
    }
}

/// Whether a failed `rex api call block.event` definitely did not paste into
/// the pane (server unreachable or target missing before pasting).
fn rex_refused_before_paste(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("connection refused")
        || lower.contains("not running")
        || lower.contains("no such file")
        || lower.contains("no such session")
        || lower.contains("session not found")
        || lower.contains("block not found")
        || lower.contains("simulated rex server down")
}

/// Whether a failed `rex new` or `rex run` definitely made nothing, read
/// from Rex's own error line (`Error: …`, what the CLI prints last) and its
/// exit status, never from other text a stray warning could carry:
///
/// - its words were refused as the CLI read them (exit 2, with its usage);
/// - the server wasn't reached (exit 4: no server running there, an
///   unknown host, a socket that isn't there or isn't the caller's);
/// - the session to open it in isn't there (exit 3, `session target … not
///   found`);
/// - the server refused the call by a code that means it made nothing:
///   Rex's create calls fail whole, closing anything they made first.
///
/// Anything else, `timeout` and `internal` among them, may have made the
/// pane: unknown.
fn rex_refused_create(status: Option<i32>, stderr: &str) -> bool {
    let Some(line) = stderr.lines().find_map(|l| l.strip_prefix("Error: ")) else { return false };
    if status == Some(2) && stderr.contains("\nUsage:\n") {
        return true;
    }
    const UNREACHED: [&str; 5] = ["no Rex server is running", "connecting to Rex server", "permission denied connecting to", "no socket at this path", "no host has that label"];
    if status == Some(4) && UNREACHED.iter().any(|p| line.contains(p)) {
        return true;
    }
    if status == Some(3) && line.starts_with("session target ") && line.ends_with(" not found") {
        return true;
    }
    let code = line.rsplit_once(" code=").map(|(_, c)| c.trim_end_matches(')'));
    matches!(
        code,
        Some(
            "bad_request"
                | "not_found"
                | "method_not_found"
                | "session_not_found"
                | "conflict"
                | "not_supported"
                | "refused"
                | "client_unavailable"
                | "too_large"
                | "revision_too_low"
        )
    )
}

/// How long a call that makes a pane may take before its outcome is
/// unknown: as long as any other Rex call.
const CREATE_WAIT: Duration = Duration::from_secs(30);

/// An id in the reply to a call that made a pane. One that's missing means
/// the reply doesn't say what was made, not that nothing was.
fn created_id(v: &Value, call: &str, what: &str) -> Result<String> {
    match v.as_str().filter(|s| !s.is_empty()) {
        Some(id) => Ok(id.to_string()),
        None => Err(super::MaybeCreated(format!("{call}: its reply names no {what}")).into()),
    }
}

impl Rex {
    pub fn on(server: Option<&str>) -> Self {
        Rex { server: server.map(str::to_string) }
    }

    /// The server a call goes to: this `Rex`'s, else the host of the
    /// session (`-s`) or pane (`-b`) it names.
    fn server_for(&self, args: &[&str]) -> Option<String> {
        // Up to `--`: after it are the program's own words.
        let ours = args.iter().position(|a| *a == "--").map_or(args, |i| &args[..i]);
        self.server.clone().or_else(|| ours.windows(2).filter(|w| w[0] == "-s" || w[0] == "-b").find_map(|w| host_of(w[1])))
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(rex_bin());
        // Never let a pane's own location (from either runtime) leak into the hub's calls.
        c.env_remove("REX_SESSION")
            .env_remove("REX_BLOCK")
            .env_remove("REX_CLIENT")
            .env_remove("REX_SERVER")
            .env_remove("HC_TERMINAL_ID")
            .env_remove("HC_SCOPE")
            .env_remove("HC_TERMINAL_SOCKET");
        c.arg("--autostart=false");
        if let Some(h) = self.server_for(args) {
            c.args(["-S", &h]);
        }
        c.stdin(Stdio::null()).kill_on_drop(true);
        c
    }

    async fn run(&self, args: &[&str], stdin: Option<String>) -> Result<String> {
        let mut c = self.command(args);
        c.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
        if stdin.is_some() {
            c.stdin(Stdio::piped());
        }
        let mut child = c.spawn().with_context(|| format!("running {}", rex_bin().display()))?;
        if let Some(input) = stdin {
            let mut si = child.stdin.take().expect("piped stdin");
            si.write_all(input.as_bytes()).await?;
            drop(si);
        }
        // A Rex call that hangs mustn't hang the mirror, delivery or a
        // review: it's killed (kill_on_drop) after this long.
        let out = tokio::time::timeout(std::time::Duration::from_secs(30), child.wait_with_output())
            .await
            .map_err(|_| anyhow::anyhow!("rex {} took over 30s", args.first().unwrap_or(&"")))??;
        if !out.status.success() {
            let err = super::redact_secrets(String::from_utf8_lossy(&out.stderr).trim());
            bail!("rex {}: {}", args.join(" "), err);
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    async fn run_json(&self, args: &[&str], stdin: Option<String>) -> Result<Value> {
        let out = self.run(args, stdin).await?;
        let out = out.trim();
        if out.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(out).with_context(|| format!("rex {}: bad JSON", args.join(" ")))
    }

    /// `rex api call [-s SESSION] METHOD -`, with `params` on stdin.
    pub async fn api(&self, session: Option<&str>, method: &str, params: &Value) -> Result<Value> {
        let mut args = vec!["api", "call"];
        if let Some(s) = session {
            args.extend(["-s", s]);
        }
        args.extend([method, "-"]);
        self.run_json(&args, Some(params.to_string())).await
    }

    /// `rex block call -s SESSION -b BLOCK METHOD ARGS`.
    pub async fn block_call(&self, session: &str, block: &str, method: &str, params: &Value) -> Result<Value> {
        let p = params.to_string();
        self.run_json(&["block", "call", "-s", session, "-b", block, method, &p], None).await
    }

    /// `rex focus` plus the app's `session.select`, so the pane is in front.
    pub async fn focus(&self, session: &str, block: &str, window: Option<&str>) -> Result<()> {
        self.run(&["focus", "-s", session, block], None).await?;
        // The app's selection, on the pane's own server too.
        let here = if self.server.is_some() { self.clone() } else { Rex::on(host_of(session).as_deref()) };
        let sel = format!("session_id={session}");
        let mut args = vec!["do", "session.select", &sel];
        let win;
        if let Some(w) = window {
            win = format!("window_id={w}");
            args.push(&win);
        }
        // No app connected is fine: the pane is still focused in Rex.
        let _ = here.run(&args, None).await;
        Ok(())
    }

    /// Paste text into a terminal, the way a person pastes: bracketed, so
    /// newlines don't submit early. Any timeout, decode failure, or unknown
    /// exit after the request was sent is classified as `MaybeTyped` so
    /// delivery never pastes the text twice.
    pub async fn paste(&self, session: &str, block: &str, text: &str) -> Result<()> {
        self.paste_with_timeout(session, block, text, std::time::Duration::from_secs(30)).await
    }

    async fn paste_with_timeout(&self, session: &str, block: &str, text: &str, wait: std::time::Duration) -> Result<()> {
        let text = super::plain(text);
        let params = serde_json::json!({ "block_id": block, "event": { "type": "paste", "payload": { "text": text } } });
        let args = ["api", "call", "-s", session, "block.event", "-"];
        let mut c = self.command(&args);
        c.args(args).stdout(Stdio::piped()).stderr(Stdio::piped()).stdin(Stdio::piped()).kill_on_drop(true);
        let mut child = c.spawn().with_context(|| format!("running {}", rex_bin().display()))?;
        {
            let mut si = child.stdin.take().expect("piped stdin");
            si.write_all(params.to_string().as_bytes()).await.with_context(|| "sending paste request to rex")?;
        }
        // Request has been sent to Rex: from here on, timeouts or bad replies
        // may mean Rex already pasted the text, so classify as `MaybeTyped`.
        let out = match tokio::time::timeout(wait, child.wait_with_output()).await {
            Ok(Ok(out)) => out,
            Ok(Err(e)) => return Err(super::MaybeTyped(format!("rex paste wait failed: {e}")).into()),
            Err(_) => return Err(super::MaybeTyped(format!("rex api call took over {}s", wait.as_secs())).into()),
        };
        if !out.status.success() {
            let err = super::redact_secrets(String::from_utf8_lossy(&out.stderr).trim());
            if rex_refused_before_paste(&err) {
                bail!("rex api call block.event: {err}");
            }
            let detail = if err.is_empty() { format!("exit {}", out.status) } else { err };
            return Err(super::MaybeTyped(detail).into());
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let trimmed = stdout.trim();
        if !trimmed.is_empty()
            && let Err(e) = serde_json::from_str::<Value>(trimmed)
        {
            return Err(super::MaybeTyped(format!("rex api call: bad JSON reply ({e})")).into());
        }
        Ok(())
    }

    /// Start `argv` in a new tab of a session, named `label`, in `cwd`,
    /// without taking focus. With no session id, make the session named
    /// `name` first. (From rex-inbox.) Once Rex gives the new pane's ids,
    /// it's created: naming it after that is cosmetic, and never fails the
    /// start. A failure that may have come after the pane opened is
    /// `MaybeCreated` (`create_json`).
    pub async fn start(&self, session: Option<&str>, name: &str, label: &str, cwd: &str, argv: &[&str]) -> Result<Created> {
        self.start_within(session, name, label, cwd, argv, CREATE_WAIT).await
    }

    async fn start_within(&self, session: Option<&str>, name: &str, label: &str, cwd: &str, argv: &[&str], wait: Duration) -> Result<Created> {
        let (created, first) = match session {
            Some(sid) => {
                let mut args = vec!["run", "-s", sid, "--label", label, "-c", cwd, "--focus=false", "--json", "--"];
                args.extend_from_slice(argv);
                let v = self.create_json(&args, wait).await?;
                (
                    Created { session_id: sid.to_string(), window_id: v["window_id"].as_str().map(str::to_string), block_id: created_id(&v["block_ids"][0], "rex run", "pane")? },
                    false,
                )
            }
            None => {
                let mut args = vec!["new", name, "-c", cwd, "--window", label, "--json", "--"];
                args.extend_from_slice(argv);
                let v = self.create_json(&args, wait).await?;
                let w = &v["initial_windows"][0];
                let c = Created {
                    session_id: created_id(&v["session_id"], "rex new", "session")?,
                    window_id: w["window_id"].as_str().map(str::to_string),
                    block_id: created_id(&w["block_ids"][0], "rex new", "pane")?,
                };
                (c, true)
            }
        };
        // Rex names a new session's first pane after its program: it's
        // named as asked, so it's reached by that name, and its tab too.
        self.name_later(&created, label, first);
        Ok(created)
    }

    /// Name a new pane's tab `label`, and the pane itself when it's a new
    /// session's first (`block`), off the start's way: it's started once
    /// Rex gave its ids, whatever its name. A pane's rename is tried again
    /// twice, a little later, then it's said in the log and left as Rex
    /// named it.
    fn name_later(&self, c: &Created, label: &str, block: bool) {
        if !block && c.window_id.is_none() {
            return;
        }
        let (r, c, label) = (self.clone(), c.clone(), label.to_string());
        tokio::spawn(async move {
            if block {
                let mut last = None;
                for wait_ms in [0, 1000, 4000] {
                    sleep(Duration::from_millis(wait_ms)).await;
                    match r.rename_block(&c.session_id, &c.block_id, &label).await {
                        Ok(()) => {
                            last = None;
                            break;
                        }
                        Err(e) if last.is_none() => {
                            say!("rex: the new pane {} isn't named {label} yet: {e:#}", c.block_id);
                            last = Some(e);
                        }
                        Err(e) => last = Some(e),
                    }
                }
                if let Some(e) = last {
                    say!("rex: left the new pane {} unnamed (it's still {label}'s): {e:#}", c.block_id);
                }
            }
            if let Some(w) = &c.window_id {
                let _ = r.run(&["window", "rename", "-s", &c.session_id, w, &label], None).await;
            }
        });
    }

    /// A call that makes a pane (`rex new`, `rex run`), and its reply.
    /// Not created: the CLI didn't run, or Rex said it refused before
    /// making anything (`rex_refused_create`). Once the request is in, a
    /// timeout, a reply that doesn't read, or any other failure may come
    /// after the pane opened: those are `MaybeCreated`, never a definite no.
    async fn create_json(&self, args: &[&str], wait: Duration) -> Result<Value> {
        // Said by the words before the program's (`--`): never its prompt.
        let ours = args.iter().position(|a| *a == "--").map_or(args, |i| &args[..i]).join(" ");
        let mut c = self.command(args);
        c.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
        let child = c.spawn().with_context(|| format!("running {}", rex_bin().display()))?;
        let out = match tokio::time::timeout(wait, child.wait_with_output()).await {
            Ok(Ok(out)) => out,
            Ok(Err(e)) => return Err(super::MaybeCreated(format!("rex {ours}: {e}")).into()),
            Err(_) => return Err(super::MaybeCreated(format!("rex {ours} took over {}s", wait.as_secs_f32())).into()),
        };
        if !out.status.success() {
            let err = super::redact_secrets(String::from_utf8_lossy(&out.stderr).trim());
            if rex_refused_create(out.status.code(), &err) {
                bail!("rex {ours}: {err}");
            }
            let detail = if err.is_empty() { format!("{}", out.status) } else { err };
            return Err(super::MaybeCreated(format!("rex {ours}: {detail}")).into());
        }
        let reply = String::from_utf8_lossy(&out.stdout);
        serde_json::from_str(reply.trim()).map_err(|e| super::MaybeCreated(format!("rex {ours}: its reply doesn't read ({e})")).into())
    }

    /// Start `argv` in an existing session: in a new tab named `label`, or
    /// split beside `anchor` (`right`, `left`, `above`, `below`).
    pub async fn run_in(&self, session: &str, label: &str, cwd: &str, argv: &[String], split: Option<(&str, &str)>) -> Result<Created> {
        let mut args: Vec<&str> = vec!["run", "-s", session, "--label", label, "-c", cwd, "--focus=false", "--json"];
        if let Some((dir, anchor)) = split {
            args.extend(["--split", dir, "-b", anchor]);
        }
        args.push("--");
        args.extend(argv.iter().map(String::as_str));
        let v = self.create_json(&args, CREATE_WAIT).await?;
        let c = Created { session_id: session.to_string(), window_id: v["window_id"].as_str().map(str::to_string), block_id: created_id(&v["block_ids"][0], "rex run", "pane")? };
        // A tab of its own is named after it; a split leaves its tab's name.
        let tab = Created { window_id: c.window_id.clone().filter(|_| split.is_none()), ..c.clone() };
        self.name_later(&tab, label, false);
        Ok(c)
    }

    /// `rex block close -s SESSION BLOCK`.
    pub async fn close_block(&self, session: &str, block: &str) -> Result<()> {
        self.run(&["block", "close", "-s", session, block], None).await.map(|_| ())
    }

    /// `rex block rename -s SESSION BLOCK NAME`.
    pub async fn rename_block(&self, session: &str, block: &str, name: &str) -> Result<()> {
        self.run(&["block", "rename", "-s", session, block, name], None).await.map(|_| ())
    }

    /// `rex send-key -s SESSION -b BLOCK KEY...`.
    pub async fn send_keys(&self, session: &str, block: &str, keys: &[&str]) -> Result<()> {
        let mut args = vec!["send-key", "-s", session, "-b", block];
        args.extend_from_slice(keys);
        self.run(&args, None).await.map(|_| ())
    }

    /// The last `lines` lines of a terminal, as plain text.
    pub async fn capture(&self, session: &str, block: &str, lines: usize) -> Result<String> {
        let out = self.run(&["capture", "-s", session, "-b", block, "--trim"], None).await?;
        let all: Vec<&str> = out.lines().collect();
        Ok(all[all.len().saturating_sub(lines)..].join("\n"))
    }

    /// The last `lines` lines of a terminal, preserving ANSI VT control sequences.
    pub async fn capture_vt(&self, session: &str, block: &str, lines: usize) -> Result<String> {
        let out = self.run(&["capture", "-s", session, "-b", block, "--format=vt", "--trim"], None).await?;
        let all: Vec<&str> = out.lines().collect();
        Ok(all[all.len().saturating_sub(lines)..].join("\n"))
    }

    /// Start `rex events --all --json`. Read lines from its stdout.
    pub fn events(&self) -> Result<Child> {
        let mut c = self.command(&[]);
        c.args(["events", "--all", "--json"]).stdout(Stdio::piped()).stderr(Stdio::piped());
        c.spawn().with_context(|| format!("running {}", rex_bin().display()))
    }

    /// Paste, a moment for the program to take it, then Enter.
    pub async fn submit(&self, session: &str, block: &str, text: &str) -> Result<()> {
        self.paste(session, block, text).await?;
        // Pasted: from here, a failure is Enter's, retried alone. Pasting
        // again would put the text in the agent's box twice.
        let mut last = None;
        for wait in [150, 300, 600] {
            tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
            match self.send_keys(session, block, &["enter"]).await {
                Ok(()) => return Ok(()),
                Err(e) => last = Some(e),
            }
        }
        Err(super::PastedNoEnter(last.map(|e| format!("{e:#}")).unwrap_or_default()).into())
    }

    /// The pane's program status records (OSC 7501), read now.
    pub async fn records(&self, session: &str, block: &str) -> Result<Vec<Record>> {
        let v = self.block_call(session, block, "program_status", &json!({})).await?;
        Ok(records_of(&v))
    }

    pub async fn session_list(&self) -> Result<Value> {
        self.api(None, "session.list", &json!({})).await
    }

    /// The other Rex servers in `rex hosts` (the local server's and your
    /// home's), never this one: your home lists this Mac as a host for your
    /// other devices, and following it as one would take its panes for
    /// another machine's.
    pub async fn hosts(&self) -> Result<Vec<Value>> {
        if !rex_bin().is_file() {
            bail!("rex binary not found at {}", rex_bin().display());
        }
        let status = self.api(None, "server.status", &json!({})).await?;
        let v = self.run_json(&["hosts", "list", "--json"], None).await?;
        Ok(v["hosts"].as_array().into_iter().flatten().filter(|h| !is_this_server(h, &status)).cloned().collect())
    }

    /// The folders in `path` on the host `server`, through a terminal there
    /// (Rex lists a folder only from a terminal on its machine): any of the
    /// host's the hub follows. It can't say which are git checkouts.
    pub async fn list_dirs(&self, server: &str, path: &str) -> Result<crate::hosts::Listing> {
        let pane = HOST_TERMINALS.lock().unwrap_or_else(|e| e.into_inner()).get(server).cloned();
        let Some((session, block)) = pane else { bail!("no terminal on {server} to read its folders from: open one there in Rex") };
        let asked = if path.is_empty() { "~" } else { path };
        let v = self.block_call(&session, &block, "list_dir", &json!({ "path": asked, "limit": 2000 })).await?;
        match v["status"].as_str() {
            Some("ok") => {}
            Some("missing") => bail!("no folder {asked} on {server}"),
            Some("not_dir") => bail!("{asked} isn't a folder on {server}"),
            Some("denied") => bail!("{server} won't let Rex read {asked}"),
            other => bail!("{server}: {}", other.unwrap_or("no answer")),
        }
        listing_of(&v).with_context(|| format!("{server}: listing {asked}"))
    }

    /// Whether the hub has a terminal on the host `server` to list its folders from.
    pub fn has_terminal(server: &str) -> bool {
        HOST_TERMINALS.lock().unwrap_or_else(|e| e.into_inner()).contains_key(server)
    }
}

/// Whether a `rex hosts` entry is the server `status` (its `server.status`):
/// marked as this machine, with its `host_id`, or reached at one of its own
/// addresses.
fn is_this_server(h: &Value, status: &Value) -> bool {
    let field = |k: &str| if h[k].is_null() { &h["host"][k] } else { &h[k] };
    if field("this_machine").as_bool() == Some(true) {
        return true;
    }
    if let (Some(a), Some(b)) = (field("host_id").as_str(), status["host_id"].as_str())
        && !a.is_empty()
        && a == b
    {
        return true;
    }
    let mine: Vec<&str> = status["listeners"].as_array().into_iter().flatten().filter_map(|l| l["endpoint"].as_str()).collect();
    field("endpoints").as_array().into_iter().flatten().filter_map(Value::as_str).any(|e| mine.contains(&e))
}

/// A host's label in `rex hosts list --json`: on the entry, or on its `host`.
pub fn host_label(h: &Value) -> Option<&str> {
    h["label"].as_str().or_else(|| h["host"]["label"].as_str()).filter(|l| !l.is_empty())
}

/// A terminal on each Rex host, for listing its folders: `(session, block)`.
static HOST_TERMINALS: std::sync::Mutex<std::collections::BTreeMap<String, (String, String)>> = std::sync::Mutex::new(std::collections::BTreeMap::new());

/// What `list_dir` answered, as a host's listing: folders only, not hidden.
fn listing_of(v: &Value) -> Result<crate::hosts::Listing> {
    // What a host says is untrusted: nothing that hides or reorders what's shown (crate::hosts::hides).
    let abs = v["path"].as_str().filter(|p| p.starts_with('/') && !p.chars().any(crate::hosts::hides)).context("it didn't say which folder")?;
    let home = v["home"].as_str().filter(|h| !h.chars().any(crate::hosts::hides)).unwrap_or_default();
    let mut l = crate::hosts::Listing { abs: abs.to_string(), home: home.to_string(), ..Default::default() };
    for e in v["entries"].as_array().into_iter().flatten() {
        let Some(n) = e["name"].as_str() else { continue };
        if e["file"].as_bool() == Some(true) || n.starts_with('.') || !crate::hosts::ok_name(n) {
            continue;
        }
        if l.dirs.len() >= 400 {
            l.more = true;
            break;
        }
        l.dirs.push((n.to_string(), false));
    }
    l.more |= v["truncated"].as_bool() == Some(true);
    Ok(l)
}

/// The records in a `program_status` answer.
pub(crate) fn records_of(v: &Value) -> Vec<Record> {
    v["records"].as_array().map(|a| a.iter().filter_map(|r| serde_json::from_value(r.clone()).ok()).collect()).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Rex's API through rex-rs

/// How long a call on rex-rs may take: as long as a CLI call.
const API_WAIT: Duration = Duration::from_secs(30);

/// A method on rex-rs's connection `c`, by name, with its JSON arguments:
/// its JSON result, as `rex api call` prints it. Given up after 30 s, as a
/// CLI call is.
pub(crate) async fn api_call(c: &::rex::Client, method: &str, payload: Value) -> Result<Value> {
    match tokio::time::timeout(API_WAIT, c.call_raw(method, payload)).await {
        Ok(Ok(r)) => Ok(r.payload),
        Ok(Err(e)) => Err(anyhow::Error::new(e).context(format!("rex-rs {method}"))),
        Err(_) => Err(anyhow::Error::new(::rex::Error::Timeout(API_WAIT)).context(format!("rex-rs {method}"))),
    }
}

/// A terminal block's method by its short name (`program_status`,
/// `process`, `pwd`, `format`, `write`): what `rex block call` prints.
pub(crate) async fn api_block(c: &::rex::Client, session: &str, block: &str, method: &str, args: Value) -> Result<Value> {
    api_call(c, &format!("{TERMINAL}.{method}"), json!({ "session_id": session, "block_id": block, "args": args })).await
}

/// Where a follower reads a Rex server: the CLI (the local server or a
/// host's), or rex-rs on the local server's socket. Both answer
/// in the same JSON, so the snapshot and its reads are one code.
#[derive(Clone)]
pub(crate) enum Src {
    Cli(Rex),
    Api(::rex::Client),
}

impl From<&Rex> for Src {
    fn from(r: &Rex) -> Src {
        Src::Cli(r.clone())
    }
}

impl From<&Src> for Src {
    fn from(s: &Src) -> Src {
        s.clone()
    }
}

impl Src {
    /// The host this reads (`None`: the local server).
    fn server(&self) -> Option<&str> {
        match self {
            Src::Cli(r) => r.server.as_deref(),
            Src::Api(_) => None,
        }
    }

    async fn session_list(&self) -> Result<Value> {
        match self {
            Src::Cli(r) => r.session_list().await,
            Src::Api(c) => api_call(c, "session.list", json!({})).await,
        }
    }

    /// A session method (`session.view`, `session.list_blocks`).
    async fn session_call(&self, sid: &str, method: &str) -> Result<Value> {
        match self {
            Src::Cli(r) => r.api(Some(sid), method, &json!({})).await,
            Src::Api(c) => api_call(c, method, json!({ "session_id": sid })).await,
        }
    }

    async fn block_call(&self, sid: &str, bid: &str, method: &str) -> Result<Value> {
        match self {
            Src::Cli(r) => r.block_call(sid, bid, method, &json!({})).await,
            Src::Api(c) => api_block(c, sid, bid, method, json!({})).await,
        }
    }

    async fn records(&self, sid: &str, bid: &str) -> Result<Vec<Record>> {
        match self {
            Src::Cli(r) => r.records(sid, bid).await,
            Src::Api(_) => Ok(records_of(&self.block_call(sid, bid, "program_status").await?)),
        }
    }

    async fn capture(&self, sid: &str, bid: &str, lines: usize) -> Result<String> {
        match self {
            Src::Cli(r) => r.capture(sid, bid, lines).await,
            Src::Api(c) => {
                let term = ::rex::Terminal::new(c.clone(), ::rex::BlockRef::new(sid, bid));
                let params = ::rex::api::terminal::Format { format: Some("text".into()), trim: Some(true), ..Default::default() };
                let text =
                    tokio::time::timeout(API_WAIT, term.format(params)).await.map_err(|_| anyhow::anyhow!("rex-rs terminal.format timed out"))?.map_err(anyhow::Error::new)?;
                let all: Vec<&str> = text.trim_end_matches('\n').lines().collect();
                Ok(all[all.len().saturating_sub(lines)..].join("\n"))
            }
        }
    }
}

type PromptEnrichKey = (String, String, Option<String>);

/// Keys `(block, record_id, updated_at)` currently being captured for local
/// prompt screen enrichment (Codex summaries and Antigravity options),
/// preventing duplicate concurrent captures.
static ENRICHING_PROMPTS: std::sync::Mutex<Option<std::collections::HashSet<PromptEnrichKey>>> = std::sync::Mutex::new(None);

fn prompt_enrich_take(key: &PromptEnrichKey) -> bool {
    ENRICHING_PROMPTS.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert(key.clone())
}

fn prompt_enrich_release(key: &PromptEnrichKey) {
    if let Some(s) = ENRICHING_PROMPTS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        s.remove(key);
    }
}

/// Off-lock screen capture for local panes that just entered a `blocked`/`permission`
/// state needing screen metadata: populates `Pane::prompt_screen` with Codex's
/// verified summary or Antigravity's numbered options and broadcasts `live_changed()`.
fn spawn_prompt_enrichment(shared: &Shared, src: &Src, blocks: &[String]) {
    let targets: Vec<(String, String, String, String, Option<String>)> = {
        let core = shared.lock();
        blocks.iter().filter_map(|b| core.mirror.panes.get(b)?.needs_prompt_screen()).collect()
    };
    for (app, session, block, record_id, updated_at) in targets {
        let key = (block.clone(), record_id.clone(), updated_at.clone());
        if !prompt_enrich_take(&key) {
            continue;
        }
        let shared = shared.clone();
        let src = src.clone();
        tokio::spawn(async move {
            let mut screen = src.capture(&session, &block, 80).await.ok();
            let parse = |s: Option<&str>| -> (Option<String>, Vec<crate::approve::PromptOption>, bool) {
                match (app.as_str(), s) {
                    ("codex", Some(text)) => {
                        let summary = crate::approve::codex_prompt_summary(text);
                        let got = summary.is_some();
                        (summary, Vec::new(), got)
                    }
                    ("agy", Some(text)) => {
                        let options = crate::approve::agy_options(text).unwrap_or_default();
                        let got = !options.is_empty() || crate::approve::agy_keys(text).is_some();
                        (None, options, got)
                    }
                    _ => (None, Vec::new(), false),
                }
            };
            let (mut summary, mut options, mut got) = parse(screen.as_deref());
            // Retry briefly in case OSC 7501 arrived ahead of the TUI frame.
            for wait_ms in [150u64, 350] {
                if got {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                screen = src.capture(&session, &block, 80).await.ok();
                (summary, options, got) = parse(screen.as_deref());
            }
            {
                let mut core = shared.lock();
                if let Some(p) = core.mirror.panes.get_mut(&block)
                    && p.headline().is_some_and(|h| h.state == "blocked" && h.kind.as_deref() == Some("permission") && h.id == record_id && h.updated_at == updated_at)
                {
                    p.prompt_screen = Some(crate::mirror::PromptScreen { record_id, updated_at, summary, options });
                    core.live_changed();
                }
            }
            prompt_enrich_release(&key);
        });
    }
}

// ---------------------------------------------------------------------------
// Following Rex

/// Follow the local Rex server directly into a standalone `Mirror` (used by
/// the thin `wh worker serve` daemon — no `hub::Core`, `wheelhouse.db`, or
/// local docket tracker).
pub async fn follow_mirror(mirror: Arc<std::sync::Mutex<Mirror>>, worker: Option<crate::worker::Worker>) {
    let adapter = worker.as_ref().map(|w| &w.rex);
    let rex = Rex::on(None);
    let mut backoff = Duration::from_secs(1);
    let mut said_missing = false;
    loop {
        if let Some(a) = adapter {
            a.choose().await;
        }
        let switches = adapter.map(|a| a.switch_count());
        let api = match adapter {
            Some(a) => a.api_client().await,
            None => Ok(None),
        };
        let started = std::time::Instant::now();
        let err = match api {
            Ok(Some(client)) => {
                said_missing = false;
                let run = follow_mirror_api_once(&mirror, client);
                match (adapter, switches) {
                    (Some(a), Some(seen)) => a.until_switched_from(seen, run).await,
                    _ => run.await,
                }
                .err()
                .map(|e| format!("{e:#}"))
            }
            Err(e) => Some(format!("{e:#}")),
            Ok(None) => {
                if !installed() {
                    {
                        let mut m = mirror.lock().unwrap_or_else(|e| e.into_inner());
                        if m.link(Kind::Rex).connected || !said_missing {
                            m.replace_on(Kind::Rex, None, Mirror::default());
                            m.set_link(Kind::Rex, false, None, false);
                        }
                    }
                    said_missing = true;
                    match adapter {
                        Some(a) => {
                            a.try_api_again().await;
                            if matches!(a.backend(), crate::worker::rex::RexBackend::Api(_)) {
                                continue;
                            }
                            let _ = a
                                .until_switched_from(switches.unwrap_or_default(), async {
                                    sleep(Duration::from_secs(60)).await;
                                    Ok(())
                                })
                                .await;
                        }
                        None => sleep(Duration::from_secs(60)).await,
                    }
                    continue;
                }
                said_missing = false;
                match (adapter, switches) {
                    (Some(a), Some(seen)) => a.until_switched_from(seen, follow_mirror_cli_once(&mirror, &rex)).await,
                    _ => follow_mirror_cli_once(&mirror, &rex).await,
                }
                .err()
                .map(|e| format!("{e:#}"))
            }
        };
        let plain = super::plain_link_error(Kind::Rex, err.as_deref());
        let on_api = adapter.is_some_and(|a| matches!(a.backend(), crate::worker::rex::RexBackend::Api(_)));
        mirror.lock().unwrap_or_else(|e| e.into_inner()).set_link(Kind::Rex, false, Some(plain), on_api || installed());
        say!("worker: lost Rex: {}", err.as_deref().unwrap_or("event stream ended"));
        if adapter.map(|a| a.switch_count()) != switches {
            backoff = Duration::from_secs(1);
            continue;
        }
        if started.elapsed() > Duration::from_secs(60) {
            backoff = Duration::from_secs(1);
        }
        sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

fn install_mirror_at(m: &mut Mirror, snap: Snapshot, read_gen: Option<u64>) -> Coverage {
    m.set_link(Kind::Rex, true, None, true);
    let read: BTreeSet<String> = snap.statuses.iter().map(|s| s.block.clone()).collect();
    apply_snapshot(m, snap, None);
    for p in m.panes.values_mut() {
        if p.runtime == Kind::Rex && p.host.is_none() && p.creator == TERMINAL && !read.contains(&p.block_id) {
            p.coverage = Coverage::Failed;
        }
    }
    let coverage = m.settle_coverage(Kind::Rex, None, true);
    if let Some(g) = read_gen
        && m.layout_read_on(Kind::Rex, None)
    {
        m.finish_full_read(Kind::Rex, None, g);
    }
    coverage
}

async fn follow_mirror_cli_once(mirror: &Arc<std::sync::Mutex<Mirror>>, rex: &Rex) -> Result<()> {
    let mut child = rex.events()?;
    let stdout = child.stdout.take().context("events stdout")?;
    let (stderr_task, stderr_last) = match child.stderr.take() {
        Some(err) => {
            let (t, l) = super::drain_stderr("Rex".into(), err);
            (Some(t), Some(l))
        }
        None => (None, None),
    };
    let lines = BufReader::new(stdout).lines();
    let read_gen = mirror.lock().unwrap_or_else(|e| e.into_inner()).begin_full_read(Kind::Rex, None);
    let snap = match snapshot(rex, None).await {
        Ok(s) => s,
        Err(e) => {
            if let Some(task) = stderr_task {
                task.abort();
            }
            return Err(e);
        }
    };
    let coverage = install_mirror_at(&mut mirror.lock().unwrap_or_else(|e| e.into_inner()), snap, Some(read_gen));
    say!("worker: following Rex");
    let res = follow_mirror_feed(mirror, &Src::Cli(rex.clone()), Feed::Cli(lines), coverage).await;
    if let Some(task) = stderr_task {
        let _ = tokio::time::timeout(Duration::from_millis(50), task).await;
    }
    let tail = stderr_last.and_then(|l| l.lock().unwrap_or_else(|e| e.into_inner()).clone());
    match (res, tail) {
        (Err(e), Some(t)) if e.to_string() == "event stream ended" => bail!("event stream ended: {t}"),
        (r, _) => r,
    }
}

async fn follow_mirror_api_once(mirror: &Arc<std::sync::Mutex<Mirror>>, client: ::rex::Client) -> Result<()> {
    let events = client.events();
    let floor = attach_all(&client).await?;
    let src = Src::Api(client);
    let read_gen = mirror.lock().unwrap_or_else(|e| e.into_inner()).begin_full_read(Kind::Rex, None);
    let snap = snapshot(&src, None).await?;
    let coverage = install_mirror_at(&mut mirror.lock().unwrap_or_else(|e| e.into_inner()), snap, Some(read_gen));
    say!("worker: following Rex (its API)");
    follow_mirror_feed(mirror, &src, Feed::Api { events, floor }, coverage).await
}

async fn follow_mirror_feed(mirror: &Arc<std::sync::Mutex<Mirror>>, src: &Src, mut feed: Feed, coverage: Coverage) -> Result<()> {
    let mut pending: BTreeSet<String> = BTreeSet::new();
    let mut pending_all = false;
    let mut deadline: Option<Instant> = None;
    let mut retry = Retry::default();
    retry.after(coverage);
    let wake = resync_notify(None);
    loop {
        tokio::select! {
            got = feed.next() => {
                let ev = match got {
                    Got::Event(ev) => ev,
                    Got::End(e) => return Err(e),
                    Got::Lost(n) => {
                        say!("worker: Rex's events fell behind ({n} missed): reading it all again");
                        {
                            let mut m = mirror.lock().unwrap_or_else(|e| e.into_inner());
                            for p in m.panes.values_mut().filter(|p| p.runtime == Kind::Rex && p.host.is_none()) {
                                if p.coverage == Coverage::Complete {
                                    p.coverage = Coverage::Partial;
                                }
                            }
                            let sessions: Vec<String> = m.sessions.values().filter(|s| s.runtime == Kind::Rex && s.host.is_none()).map(|s| s.session_id.clone()).collect();
                            for sid in sessions {
                                m.unread_session(Kind::Rex, None, &sid);
                            }
                            if let Some(l) = m.links.get_mut(&Kind::Rex).filter(|l| l.connected) {
                                l.coverage = Coverage::Partial;
                                l.events_lost = true;
                            }
                        }
                        let (Src::Api(c), Feed::Api { floor, .. }) = (src, &mut feed) else { continue };
                        *floor = attach_all(c).await?;
                        let read_gen = mirror.lock().unwrap_or_else(|e| e.into_inner()).begin_full_read(Kind::Rex, None);
                        let snap = snapshot(src, None).await?;
                        let cov = install_mirror_at(&mut mirror.lock().unwrap_or_else(|e| e.into_inner()), snap, Some(read_gen));
                        (pending, pending_all, deadline) = (BTreeSet::new(), false, None);
                        retry.after(cov);
                        continue;
                    }
                };
                let changes = apply_event_on(&mut mirror.lock().unwrap_or_else(|e| e.into_inner()), &ev, None);
                if !changes.resync.is_empty() || changes.resync_all {
                    pending.extend(changes.resync);
                    pending_all |= changes.resync_all;
                    deadline.get_or_insert(Instant::now() + Duration::from_millis(300));
                }
            }
            _ = wake.notified() => {
                pending_all = true;
                deadline.get_or_insert(Instant::now() + Duration::from_millis(300));
            }
            _ = async { sleep_until(deadline.unwrap()).await }, if deadline.is_some() => {
                deadline = None;
                let what = if std::mem::take(&mut pending_all) { Fetch::All } else { Fetch::Sessions(std::mem::take(&mut pending)) };
                pending.clear();
                if let Err(e) = resync_mirror(mirror, src, what).await {
                    say!("worker: resync: {e:#}");
                }
                retry.after(mirror.lock().unwrap_or_else(|e| e.into_inner()).coverage_on(Kind::Rex, None));
            }
            _ = async { sleep_until(retry.at.unwrap()).await }, if retry.at.is_some() => {
                retry.at = None;
                if let Err(e) = resync_mirror(mirror, src, Fetch::Missing).await {
                    say!("worker: reading Rex again: {e:#}");
                }
                retry.again(mirror.lock().unwrap_or_else(|e| e.into_inner()).coverage_on(Kind::Rex, None));
            }
        }
    }
}

async fn resync_mirror(mirror: &Arc<std::sync::Mutex<Mirror>>, src: &Src, what: Fetch) -> Result<()> {
    let (known, read_gen) = {
        let mut m = mirror.lock().unwrap_or_else(|e| e.into_inner());
        let known: BTreeSet<String> =
            m.panes.values().filter(|p| p.runtime == Kind::Rex && p.host.is_none() && p.coverage == Coverage::Complete).map(|p| p.block_id.clone()).collect();
        let read_gen = matches!(what, Fetch::All | Fetch::Missing).then(|| m.begin_full_read(Kind::Rex, None));
        (known, read_gen)
    };
    let (sessions, listed) = match what {
        Fetch::Sessions(s) => (s, false),
        Fetch::All | Fetch::Missing => {
            let list = match src.session_list().await {
                Ok(l) => l,
                Err(e) => {
                    mirror.lock().unwrap_or_else(|e| e.into_inner()).settle_coverage(Kind::Rex, None, false);
                    return Err(e);
                }
            };
            let ids = session_ids(&list);
            let mut m = mirror.lock().unwrap_or_else(|e| e.into_inner());
            let _ = m.retain_sessions_on(Kind::Rex, None, &ids);
            let missed = |sid: &String| {
                m.sessions.get(sid).is_none_or(|s| s.coverage != Coverage::Complete) || m.panes.values().any(|p| &p.session_id == sid && p.coverage == Coverage::Failed)
            };
            let ids = if matches!(what, Fetch::Missing) { ids.into_iter().filter(missed).collect() } else { ids };
            (ids, true)
        }
    };
    let snap = snapshot(src, Some((sessions, known))).await?;
    let mut m = mirror.lock().unwrap_or_else(|e| e.into_inner());
    let before = m.coverage_on(Kind::Rex, None);
    let _ = apply_snapshot(&mut m, snap, None);
    let fresh_list = listed;
    let listed = listed || before != Coverage::Failed;
    let _ = m.settle_coverage_list(Kind::Rex, None, listed, fresh_list);
    if let Some(g) = read_gen
        && m.layout_read_on(Kind::Rex, None)
    {
        m.finish_full_read(Kind::Rex, None, g);
    }
    Ok(())
}

/// Follow the local Rex server for as long as the hub runs: a snapshot,
/// then its event stream, with the agent dockets reconciled on every
/// change. Lost, it's followed again, backing off to 30s.
pub async fn follow(shared: Shared) {
    follow_server(shared, None).await
}

/// Follow one Rex server, the local one (`None`) or a host's, for as long
/// as the hub runs (or, for a host, until its follower is stopped). When
/// local Rex isn't installed, clear its part of the mirror and check again
/// every minute, quietly. The local server is followed on rex-rs when the
/// worker's adapter is on its Api backend.
async fn follow_server(shared: Shared, server: Option<String>) {
    let worker = if server.is_none() { crate::worker::installed() } else { None };
    follow_on(shared, server, worker.as_ref().map(|w| &w.rex)).await
}

/// `follow_server`, the local server's follower reading through `adapter`:
/// on rex-rs while its backend is Api, by the CLI otherwise, and again on
/// the other at once when the backend switches.
pub(crate) async fn follow_on(shared: Shared, server: Option<String>, adapter: Option<&crate::worker::rex::RexAdapter>) {
    let rex = Rex::on(server.as_deref());
    let name = server.as_deref().map_or("Rex".to_string(), |h| format!("Rex on {h}"));
    let mut backoff = Duration::from_secs(1);
    let mut said_missing = false;
    loop {
        if let Some(a) = adapter {
            a.choose().await;
        }
        // Counted before the backend is read: a switch in between is seen.
        let switches = adapter.map(|a| a.switch_count());
        let api = match adapter {
            Some(a) => a.api_client().await,
            None => Ok(None),
        };
        let started = std::time::Instant::now();
        let err = match api {
            Ok(Some(client)) => {
                said_missing = false;
                let follow = follow_api_once(&shared, client);
                match (adapter, switches) {
                    (Some(a), Some(seen)) => a.until_switched_from(seen, follow).await,
                    _ => follow.await,
                }
                .err()
                .map(|e| format!("{e:#}"))
            }
            // The Api backend, its connection down: the adapter tries again
            // after its backoff, and under `auto` falls back to the CLI.
            Err(e) => Some(format!("{e:#}")),
            Ok(None) => {
                if server.is_none() && !installed() {
                    {
                        let mut core = shared.lock();
                        if core.mirror.link(Kind::Rex).connected || !said_missing {
                            not_installed(&mut core);
                        }
                    }
                    said_missing = true;
                    match adapter {
                        // Rex's API may be up, or come up meanwhile: a
                        // switch wakes it.
                        Some(a) => {
                            a.try_api_again().await;
                            if matches!(a.backend(), crate::worker::rex::RexBackend::Api(_)) {
                                continue;
                            }
                            let _ = a
                                .until_switched_from(switches.unwrap_or_default(), async {
                                    sleep(Duration::from_secs(60)).await;
                                    Ok(())
                                })
                                .await;
                        }
                        None => sleep(Duration::from_secs(60)).await,
                    }
                    continue;
                }
                said_missing = false;
                match (adapter, switches) {
                    (Some(a), Some(seen)) => a.until_switched_from(seen, follow_once(&shared, &rex)).await,
                    _ => follow_once(&shared, &rex).await,
                }
                .err()
                .map(|e| format!("{e:#}"))
            }
        };
        let plain = super::plain_link_error(Kind::Rex, err.as_deref());
        let on_api = adapter.is_some_and(|a| matches!(a.backend(), crate::worker::rex::RexBackend::Api(_)));
        lost(&mut shared.lock(), server.as_deref(), plain, on_api || installed());
        if let Some(h) = &server {
            HOST_TERMINALS.lock().unwrap_or_else(|e| e.into_inner()).remove(h);
        }
        say!("lost {name}: {}", err.as_deref().unwrap_or("event stream ended"));
        // Switched: followed again at once, on the other backend.
        if adapter.map(|a| a.switch_count()) != switches {
            backoff = Duration::from_secs(1);
            continue;
        }
        if started.elapsed() > Duration::from_secs(60) {
            backoff = Duration::from_secs(1);
        }
        sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

/// Local Rex isn't on this Mac now: its part of the mirror goes. That
/// shows nothing of its agents, so their dockets wait for it.
fn not_installed(core: &mut crate::hub::Core) {
    let mut changed = core.mirror.replace_on(Kind::Rex, None, Mirror::default());
    core.mirror.set_link(Kind::Rex, false, None, false);
    changed.extend(mine_tracked(core, None));
    agents::reconcile(core, changed);
    core.live_changed();
}

/// Server `server`'s follower lost it (`None`: the local one's): its link
/// says why, and each of its agents' graces holds from now, not from the
/// hub's next tick.
fn lost(core: &mut crate::hub::Core, server: Option<&str>, why: String, installed: bool) {
    match server {
        None => core.mirror.set_link(Kind::Rex, false, Some(why), installed),
        Some(h) => core.mirror.set_host_link(h, false, Some(why)),
    }
    let tracked = mine_tracked(core, server);
    agents::reconcile(core, tracked);
    core.live_changed();
}

/// The panes of the agents tracked on server `server` (`None`: the local one).
fn mine_tracked(core: &crate::hub::Core, server: Option<&str>) -> Vec<String> {
    core.agents.by_block.keys().filter(|b| mine(b, server)).cloned().collect()
}

/// Whether the pane `block` is this server's to judge: on it, by the
/// mirror or the record. An agent on a host is never released because the
/// local server doesn't have its pane, nor the other way round.
fn mine(block: &str, server: Option<&str>) -> bool {
    super::of(block) == Kind::Rex && host_of(block).as_deref() == server
}

async fn follow_once(shared: &Shared, rex: &Rex) -> Result<()> {
    let server = rex.server.as_deref();
    let label = server.map_or_else(|| "Rex".to_string(), |h| format!("Rex on {h}"));
    // Start the stream before the snapshot, so nothing falls between them.
    let mut child = rex.events()?;
    let stdout = child.stdout.take().context("events stdout")?;
    let (stderr_task, stderr_last) = match child.stderr.take() {
        Some(err) => {
            let (t, l) = super::drain_stderr(label.clone(), err);
            (Some(t), Some(l))
        }
        None => (None, None),
    };
    let lines = BufReader::new(stdout).lines();

    let read_gen = shared.lock().mirror.begin_full_read(Kind::Rex, server);
    let snap = match snapshot(rex, None).await {
        Ok(s) => s,
        Err(e) => {
            if let Some(task) = stderr_task {
                task.abort();
            }
            return Err(e);
        }
    };
    let (coverage, blocks) = {
        let mut core = shared.lock();
        let cov = install_at(&mut core, snap, server, Some(read_gen));
        let blocks: Vec<String> = core.mirror.panes.values().filter(|p| p.runtime == Kind::Rex && p.host.as_deref() == server).map(|p| p.block_id.clone()).collect();
        (cov, blocks)
    };
    let src = Src::Cli(rex.clone());
    spawn_prompt_enrichment(shared, &src, &blocks);
    match server {
        None => say!("following Rex"),
        Some(h) => say!("following Rex on {h}"),
    }
    let res = follow_feed(shared, &src, Feed::Cli(lines), coverage).await;
    if let Some(task) = stderr_task {
        let _ = tokio::time::timeout(Duration::from_millis(50), task).await;
    }
    let tail = stderr_last.and_then(|l| l.lock().unwrap_or_else(|e| e.into_inner()).clone());
    match (res, tail) {
        (Err(e), Some(t)) if e.to_string() == "event stream ended" => bail!("event stream ended: {t}"),
        (r, _) => r,
    }
}

/// Follow the local Rex server on rex-rs, on the
/// connection the worker's adapter shares: subscribe first, then
/// `session.attach_all` (events with a `seq` above its answer's come after
/// the snapshot), then the same snapshot and events the CLI follower reads,
/// into the same mirror.
pub(crate) async fn follow_api_once(shared: &Shared, client: ::rex::Client) -> Result<()> {
    let events = client.events();
    let floor = attach_all(&client).await?;
    let src = Src::Api(client);
    let read_gen = shared.lock().mirror.begin_full_read(Kind::Rex, None);
    let snap = snapshot(&src, None).await?;
    let (coverage, blocks) = {
        let mut core = shared.lock();
        let cov = install_at(&mut core, snap, None, Some(read_gen));
        let blocks: Vec<String> = core.mirror.panes.values().filter(|p| p.runtime == Kind::Rex && p.host.is_none()).map(|p| p.block_id.clone()).collect();
        (cov, blocks)
    };
    spawn_prompt_enrichment(shared, &src, &blocks);
    say!("following Rex (its API)");
    follow_feed(shared, &src, Feed::Api { events, floor }, coverage).await
}

/// `session.attach_all` with every event (scope `all`, as `rex events
/// --all`): the `seq` it was answered at.
async fn attach_all(c: &::rex::Client) -> Result<u64> {
    let method = "session.attach_all";
    match tokio::time::timeout(API_WAIT, c.call_raw(method, json!({ "event_scope": "all" }))).await {
        Ok(Ok(r)) => Ok(r.seq),
        Ok(Err(e)) => Err(anyhow::Error::new(e).context(format!("rex-rs {method}"))),
        Err(_) => Err(anyhow::Error::new(::rex::Error::Timeout(API_WAIT)).context(format!("rex-rs {method}"))),
    }
}

/// A server's events, as each follower gets them: the lines of `rex events
/// --all --json`, or rex-rs's event stream above the snapshot's `seq`.
enum Feed {
    Cli(tokio::io::Lines<BufReader<tokio::process::ChildStdout>>),
    Api { events: ::rex::Events, floor: u64 },
}

/// What a feed gave next.
enum Got {
    /// An event, as one line of `rex events --all --json`.
    Event(Value),
    /// Rex-rs's subscriber fell behind and missed this many (`EventsLost`).
    Lost(u64),
    /// The stream ended, or the connection did.
    End(anyhow::Error),
}

impl Feed {
    /// The next event. Safe to drop mid-way, as a `select!` does.
    async fn next(&mut self) -> Got {
        match self {
            Feed::Cli(lines) => loop {
                match lines.next_line().await {
                    Ok(Some(l)) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&l) {
                            return Got::Event(v);
                        }
                    }
                    Ok(None) => return Got::End(anyhow::anyhow!("event stream ended")),
                    Err(e) => return Got::End(e.into()),
                }
            },
            Feed::Api { events, floor } => loop {
                match events.recv().await {
                    // Already in the snapshot.
                    Ok(e) if e.seq <= *floor => {}
                    // The frame `rex events` prints: `{type, payload}`.
                    Ok(e) => {
                        if let Ok(v) = serde_json::to_value(&e.event) {
                            return Got::Event(v);
                        }
                    }
                    Err(::rex::Error::EventsLost(n)) => return Got::Lost(n),
                    Err(e) => return Got::End(anyhow::Error::new(e)),
                }
            },
        }
    }
}

/// A follower's loop once its first snapshot is in: each event applied
/// to the mirror, a session its events say changed read again, and what a
/// read missed read again, waiting longer each time. On rex-rs, missed
/// events (`EventsLost`) make the server read in part at once, then read in
/// full again (never silently missed). Ends when the stream does.
async fn follow_feed(shared: &Shared, src: &Src, mut feed: Feed, coverage: Coverage) -> Result<()> {
    let server = src.server();
    let label = server.map_or_else(|| "Rex".to_string(), |h| format!("Rex on {h}"));
    let mut pending: BTreeSet<String> = BTreeSet::new();
    let mut pending_all = false;
    let mut deadline: Option<Instant> = None;
    // What a read missed is read again, waiting longer each time it fails.
    let mut retry = Retry::default();
    retry.after(coverage);
    let wake = resync_notify(server);
    loop {
        tokio::select! {
            got = feed.next() => {
                let ev = match got {
                    Got::Event(ev) => ev,
                    Got::End(e) => return Err(e),
                    Got::Lost(n) => {
                        say!("{label}'s events fell behind ({n} missed): reading it all again");
                        missed_events(&mut shared.lock(), server);
                        let (Src::Api(c), Feed::Api { floor, .. }) = (src, &mut feed) else { continue };
                        *floor = attach_all(c).await?;
                        let read_gen = shared.lock().mirror.begin_full_read(Kind::Rex, server);
                        let snap = snapshot(src, None).await?;
                        let (coverage, blocks) = {
                            let mut core = shared.lock();
                            let cov = install_at(&mut core, snap, server, Some(read_gen));
                            let blocks: Vec<String> =
                                core.mirror.panes.values().filter(|p| p.runtime == Kind::Rex && p.host.as_deref() == server).map(|p| p.block_id.clone()).collect();
                            (cov, blocks)
                        };
                        spawn_prompt_enrichment(shared, src, &blocks);
                        (pending, pending_all, deadline) = (BTreeSet::new(), false, None);
                        retry.after(coverage);
                        continue;
                    }
                };
                let changed_panes: Vec<String> = {
                    let mut core = shared.lock();
                    let changes = apply_event_on(&mut core.mirror, &ev, server);
                    let panes_list: Vec<String> = changes.panes.iter().cloned().collect();
                    if !changes.panes.is_empty() {
                        agents::reconcile(&mut core, changes.panes);
                    }
                    if !changes.resync.is_empty() || changes.resync_all {
                        pending.extend(changes.resync);
                        pending_all |= changes.resync_all;
                        deadline.get_or_insert(Instant::now() + Duration::from_millis(300));
                    }
                    panes_list
                };
                if !changed_panes.is_empty() {
                    spawn_prompt_enrichment(shared, src, &changed_panes);
                }
            }
            _ = wake.notified() => {
                pending_all = true;
                deadline.get_or_insert(Instant::now() + Duration::from_millis(300));
            }
            _ = async { sleep_until(deadline.unwrap()).await }, if deadline.is_some() => {
                deadline = None;
                let what = if std::mem::take(&mut pending_all) { Fetch::All } else { Fetch::Sessions(std::mem::take(&mut pending)) };
                pending.clear();
                if let Err(e) = resync(shared, src, what).await {
                    say!("resync: {e:#}");
                }
                retry.after(shared.lock().mirror.coverage_on(Kind::Rex, server));
            }
            _ = async { sleep_until(retry.at.unwrap()).await }, if retry.at.is_some() => {
                retry.at = None;
                if let Err(e) = resync(shared, src, Fetch::Missing).await {
                    say!("reading {label} again: {e:#}");
                }
                retry.again(shared.lock().mirror.coverage_on(Kind::Rex, server));
            }
        }
    }
}

/// Events from a server were missed (rex-rs's `EventsLost`): what the
/// mirror holds of it is read in part until a full read lands. Every pane
/// on it is read again, its status included, since a missed event may
/// have changed it; and every session on it is unread (`Failed`), so a
/// pane made in the window and missing from the mirror is unknown, never
/// gone.
fn missed_events(core: &mut crate::hub::Core, server: Option<&str>) {
    for p in core.mirror.panes.values_mut().filter(|p| p.runtime == Kind::Rex && p.host.as_deref() == server) {
        if p.coverage == Coverage::Complete {
            p.coverage = Coverage::Partial;
        }
    }
    let sessions: Vec<String> = core.mirror.sessions.values().filter(|s| s.runtime == Kind::Rex && s.host.as_deref() == server).map(|s| s.session_id.clone()).collect();
    for sid in sessions {
        core.mirror.unread_session(Kind::Rex, server, &sid);
    }
    let link = match server {
        None => core.mirror.links.get_mut(&Kind::Rex),
        Some(h) => core.mirror.host_links.get_mut(h),
    };
    if let Some(l) = link.filter(|l| l.connected) {
        l.coverage = Coverage::Partial;
        l.events_lost = true;
        l.error = Some("Rex's events fell behind; reading it all again".into());
    }
    core.live_changed();
}

/// Put a server's first snapshot, after connecting, into the mirror: on top
/// of what it held, so a session or pane the snapshot couldn't read stays as
/// last read, stale. Then every pane on the server, and every agent the
/// record thinks is open on it, is judged again, so dockets whose panes went
/// away while the hub was down are released, once that's shown. Other
/// servers' and runtimes' agents are their followers'. Returns how much of
/// the server the mirror covers now.
#[cfg_attr(not(test), allow(dead_code))]
fn install(core: &mut crate::hub::Core, snap: Snapshot, server: Option<&str>) -> Coverage {
    install_at(core, snap, server, None)
}

fn install_at(core: &mut crate::hub::Core, snap: Snapshot, server: Option<&str>, read_gen: Option<u64>) -> Coverage {
    match server {
        None => core.mirror.set_link(Kind::Rex, true, None, true),
        Some(h) => core.mirror.set_host_link(h, true, None),
    }
    let read: BTreeSet<String> = snap.statuses.iter().map(|s| s.block.clone()).collect();
    apply_snapshot(&mut core.mirror, snap, server);
    // Events were missed while the server wasn't followed: a terminal whose
    // status this snapshot didn't read (one in a session it couldn't read)
    // is as it was before, so unknown until a read lands, and read again.
    for p in core.mirror.panes.values_mut() {
        if p.runtime == Kind::Rex && p.host.as_deref() == server && p.creator == TERMINAL && !read.contains(&p.block_id) {
            p.coverage = Coverage::Failed;
        }
    }
    let coverage = core.mirror.settle_coverage(Kind::Rex, server, true);
    if let Some(g) = read_gen
        && core.mirror.layout_read_on(Kind::Rex, server)
    {
        core.mirror.finish_full_read(Kind::Rex, server, g);
    }
    note_terminal(&core.mirror, server);
    let mut all: BTreeSet<String> = core.mirror.panes.values().filter(|p| p.runtime == Kind::Rex && p.host.as_deref() == server).map(|p| p.block_id.clone()).collect();
    all.extend(core.agents.by_block.keys().filter(|b| mine(b, server)).cloned());
    agents::reconcile(core, all);
    core.live_changed();
    coverage
}

/// How soon a read that missed something is made again, and the longest
/// it waits between tries while reads keep failing.
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);

/// When a follower reads again what its last reads missed. One read at a
/// time, in the follower's own loop, through the snapshot's permits: never
/// more calls at once than a resync makes.
#[derive(Default)]
struct Retry {
    at: Option<Instant>,
    wait: Option<Duration>,
}

impl Retry {
    /// After a read: a server read in full needs no retry; one read in part
    /// gets one, unless it's already due.
    fn after(&mut self, c: Coverage) {
        if c == Coverage::Complete {
            *self = Retry::default();
        } else if self.at.is_none() {
            let wait = *self.wait.get_or_insert(RETRY_FIRST);
            self.at = Some(Instant::now() + wait);
        }
    }

    /// After a retry: another, waiting twice as long, while it still isn't read in full.
    fn again(&mut self, c: Coverage) {
        if c == Coverage::Complete {
            *self = Retry::default();
            return;
        }
        let wait = self.wait.map_or(RETRY_FIRST, |w| (w * 2).min(RETRY_MAX));
        self.wait = Some(wait);
        self.at = Some(Instant::now() + wait);
    }
}

/// One pane's status in a snapshot. A read that failed is `None`.
struct PaneStatus {
    session: String,
    block: String,
    records: Option<Vec<Record>>,
    process: Option<Value>,
    pwd: Option<Value>,
}

struct Snapshot {
    /// Every session on the server, when its list was read; `None` when
    /// only some were fetched.
    all_sessions: Option<BTreeSet<String>>,
    sessions: Vec<SessionSnapshot>,
    /// Sessions asked for whose layout couldn't be read.
    unread: BTreeSet<String>,
    statuses: Vec<PaneStatus>,
}

fn apply_snapshot(m: &mut Mirror, snap: Snapshot, server: Option<&str>) -> BTreeSet<String> {
    let mut changed = BTreeSet::new();
    if let Some(live) = &snap.all_sessions {
        changed.extend(m.retain_sessions_on(Kind::Rex, server, live).panes);
    }
    for s in &snap.sessions {
        remember(&s.session.session_id, server);
        for b in &s.blocks {
            remember(&b.0, server);
        }
    }
    for s in snap.sessions {
        changed.extend(m.apply_session(s).panes);
    }
    // Not read isn't gone: its panes stay as last read, marked stale.
    for sid in snap.unread {
        remember(&sid, server);
        m.unread_session(Kind::Rex, server, &sid);
        changed.extend(m.panes.values().filter(|p| p.session_id == sid).map(|p| p.block_id.clone()));
    }
    for st in snap.statuses {
        // Read in full when its status was. A process that couldn't be read
        // stays as it was: some panes never answer it (one whose program
        // exited), and they'd never be read in full.
        let complete = st.records.is_some();
        m.apply_status(&st.session, &st.block, st.records, st.process.as_ref(), st.pwd.as_ref(), complete);
        changed.insert(st.block);
    }
    changed
}

/// Fetch sessions (all, or `only`), their layouts, and the status of their
/// terminals. With `known`, status is fetched just for panes not in it.
/// A session or a status that can't be read is said so, not left out.
async fn snapshot(src: impl Into<Src>, only: Option<(BTreeSet<String>, BTreeSet<String>)>) -> Result<Snapshot> {
    let rex: Src = src.into();
    let (wanted, all_sessions, known) = match only {
        Some((sessions, known)) => (sessions.into_iter().collect::<Vec<_>>(), None, Some(known)),
        None => {
            let list = rex.session_list().await?;
            let ids = session_ids(&list);
            (ids.iter().cloned().collect(), Some(ids), None)
        }
    };

    let limit = Arc::new(Semaphore::new(8));
    let mut set = JoinSet::new();
    for sid in wanted {
        let limit = limit.clone();
        let rex = rex.clone();
        set.spawn(async move {
            let _permit = limit.acquire_owned().await;
            let r = fetch_session(&rex, &sid).await;
            (sid, r)
        });
    }
    let mut sessions = Vec::new();
    let mut unread = BTreeSet::new();
    while let Some(r) = set.join_next().await {
        match r? {
            (_, Ok(s)) => sessions.push(s),
            // A session can vanish between list and view, or its read fail:
            // either way it wasn't read. The next list says which.
            (sid, Err(e)) => {
                say!("{e:#}");
                unread.insert(sid);
            }
        }
    }

    let mut set = JoinSet::new();
    for s in &sessions {
        for (bid, _, creator, _) in &s.blocks {
            if creator != TERMINAL || known.as_ref().is_some_and(|k| k.contains(bid)) {
                continue;
            }
            let (rex, sid, bid, limit) = (rex.clone(), s.session.session_id.clone(), bid.clone(), limit.clone());
            set.spawn(async move {
                let _permit = limit.acquire_owned().await;
                let records = rex.records(&sid, &bid).await;
                let process = rex.block_call(&sid, &bid, "process").await.ok();
                let pwd = rex.block_call(&sid, &bid, "pwd").await.ok();
                if let Err(e) = &records {
                    say!("{e:#}");
                }
                PaneStatus { session: sid, block: bid, records: records.ok(), process, pwd }
            });
        }
    }
    let mut statuses = Vec::new();
    while let Some(r) = set.join_next().await {
        statuses.push(r?);
    }
    Ok(Snapshot { all_sessions, sessions, unread, statuses })
}

/// The session ids in a `session.list` answer.
fn session_ids(list: &Value) -> BTreeSet<String> {
    list["sessions"].as_array().map(|a| a.iter().filter_map(|s| s["session_id"].as_str().map(str::to_string)).collect()).unwrap_or_default()
}

async fn fetch_session(rex: &Src, sid: &str) -> Result<SessionSnapshot> {
    let view = rex.session_call(sid, "session.view").await?;
    let blocks = rex.session_call(sid, "session.list_blocks").await?;
    let windows = view["windows"]
        .as_array()
        .map(|a| a.iter().filter_map(|w| Some(Window { window_id: w["window_id"].as_str()?.to_string(), label: w["label"].as_str().unwrap_or_default().to_string() })).collect())
        .unwrap_or_default();
    let blocks = blocks["blocks"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|b| {
                    Some((
                        b["block_id"].as_str()?.to_string(),
                        b["label"].as_str().unwrap_or_default().to_string(),
                        b["creator_name"].as_str().unwrap_or_default().to_string(),
                        b["window_id"].as_str().map(str::to_string),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    let session = Session {
        runtime: Kind::Rex,
        session_id: sid.to_string(),
        label: view["label"].as_str().unwrap_or_default().to_string(),
        windows,
        host: rex.server().map(str::to_string),
        coverage: Coverage::Complete,
    };
    Ok(SessionSnapshot { session, blocks })
}

/// What a resync reads.
enum Fetch {
    /// These sessions, after their events said they changed.
    Sessions(BTreeSet<String>),
    /// The session list, then every session on it.
    All,
    /// The session list, then the sessions a read missed: ones new to the
    /// mirror, or whose layout or a pane's status couldn't be read.
    Missing,
}

/// Fetch some sessions again (`Fetch`). Status is fetched only for panes
/// the mirror doesn't hold read in full; events keep the rest current.
async fn resync(shared: &Shared, src: impl Into<Src>, what: Fetch) -> Result<()> {
    let rex: Src = src.into();
    let server = rex.server();
    let (known, laid_out, read_gen) = {
        let mut core = shared.lock();
        let known: BTreeSet<String> =
            core.mirror.panes.values().filter(|p| p.runtime == Kind::Rex && p.host.as_deref() == server && p.coverage == Coverage::Complete).map(|p| p.block_id.clone()).collect();
        let laid_out = core.mirror.layout_read_on(Kind::Rex, server);
        let read_gen = matches!(what, Fetch::All | Fetch::Missing).then(|| core.mirror.begin_full_read(Kind::Rex, server));
        (known, laid_out, read_gen)
    };
    let (sessions, listed) = match what {
        Fetch::Sessions(s) => (s, false),
        Fetch::All | Fetch::Missing => {
            let list = match rex.session_list().await {
                Ok(l) => l,
                Err(e) => {
                    let mut core = shared.lock();
                    core.mirror.settle_coverage(Kind::Rex, server, false);
                    core.live_changed();
                    return Err(e);
                }
            };
            let ids = session_ids(&list);
            let mut core = shared.lock();
            let changed = core.mirror.retain_sessions_on(Kind::Rex, server, &ids).panes;
            agents::reconcile(&mut core, changed);
            let m = &core.mirror;
            let missed = |sid: &String| {
                m.sessions.get(sid).is_none_or(|s| s.coverage != Coverage::Complete) || m.panes.values().any(|p| &p.session_id == sid && p.coverage == Coverage::Failed)
            };
            let ids = if matches!(what, Fetch::Missing) { ids.into_iter().filter(missed).collect() } else { ids };
            (ids, true)
        }
    };
    let snap = snapshot(&rex, Some((sessions, known))).await?;
    let enrich_blocks: Vec<String> = {
        let mut core = shared.lock();
        let before = core.mirror.coverage_on(Kind::Rex, server);
        let mut changed = apply_snapshot(&mut core.mirror, snap, server);
        // A list that failed before still counts until one is read; only a real
        // session-list read (`fresh_list`) clears `events_lost`.
        let fresh_list = listed;
        let listed = listed || before != Coverage::Failed;
        let after = core.mirror.settle_coverage_list(Kind::Rex, server, listed, fresh_list);
        if let Some(g) = read_gen
            && core.mirror.layout_read_on(Kind::Rex, server)
        {
            core.mirror.finish_full_read(Kind::Rex, server, g);
        }
        note_terminal(&core.mirror, server);
        // Every layout read again, or read in full again, or a full read landed
        // (confirming panes adopted before it): judge tracked panes on this server.
        if (!laid_out && core.mirror.layout_read_on(Kind::Rex, server))
            || (before != Coverage::Complete && after == Coverage::Complete)
            || (read_gen.is_some() && core.mirror.layout_read_on(Kind::Rex, server))
        {
            changed.extend(mine_tracked(&core, server));
        }
        if before != after {
            core.live_changed();
        }
        let blocks: Vec<String> = changed.iter().cloned().collect();
        agents::reconcile(&mut core, changed);
        blocks
    };
    if !enrich_blocks.is_empty() {
        spawn_prompt_enrichment(shared, &rex, &enrich_blocks);
    }
    Ok(())
}

/// Keep a terminal on a host for listing its folders: one in its
/// `wheelhouse` session first, else any.
fn note_terminal(m: &Mirror, server: Option<&str>) {
    let Some(h) = server else { return };
    let mut terms: Vec<&Pane> = m.panes.values().filter(|p| p.runtime == Kind::Rex && p.host.as_deref() == Some(h) && p.creator == TERMINAL).collect();
    terms.sort_by_key(|p| (m.session_label(&p.session_id) != crate::start::SESSION, p.block_id.clone()));
    let mut t = HOST_TERMINALS.lock().unwrap_or_else(|e| e.into_inner());
    match terms.first() {
        Some(p) => {
            t.insert(h.to_string(), (p.session_id.clone(), p.block_id.clone()));
        }
        None => {
            t.remove(h);
        }
    }
}

/// Apply one line of a server's `rex events --all --json`: the local
/// server's (`None`) or a host's, whose sessions and panes it notes as on
/// that host.
pub fn apply_event_on(m: &mut Mirror, ev: &Value, server: Option<&str>) -> Changes {
    if let Some(h) = server {
        let p = &ev["payload"];
        if let Some(sid) = p["session_id"].as_str() {
            remember(sid, Some(h));
        }
        if let Some(b) = p["event"]["payload"]["block_id"].as_str() {
            remember(b, Some(h));
        }
    }
    let changes = apply_event(m, ev);
    // A pane that closed is forgotten once the agents have seen it go.
    if server.is_some() && ev["payload"]["event"]["type"].as_str() == Some("block_closed") {
        for b in &changes.panes {
            FORGET.lock().unwrap_or_else(|e| e.into_inner()).push(b.clone());
        }
    }
    changes
}

/// How often `rex hosts` is listed once it lists.
const HOSTS_EVERY: Duration = Duration::from_secs(60);

/// When `rex hosts` is listed next: a minute after a listing that worked,
/// and after one that failed, soon (a second, then twice as long each
/// time, up to the minute). A failure is said once, and again only when
/// its error changes; the first listing after it says so too.
#[derive(Default)]
struct Listing {
    retry: Option<Duration>,
    said: Option<String>,
}

impl Listing {
    /// A listing worked: the wait until the next, and what to say.
    fn listed(&mut self) -> (Duration, Option<String>) {
        self.retry = None;
        (HOSTS_EVERY, self.said.take().map(|_| "listing Rex's hosts again".to_string()))
    }

    /// A listing failed with `err`: the wait until the next, and what to say.
    fn failed(&mut self, err: &str) -> (Duration, Option<String>) {
        let wait = self.retry.unwrap_or(Duration::from_secs(1));
        self.retry = Some((wait * 2).min(HOSTS_EVERY));
        let say = (self.said.as_deref() != Some(err)).then(|| format!("couldn't list Rex's hosts, trying again soon: {err}"));
        self.said = Some(err.to_string());
        (wait, say)
    }
}

/// The Rex hosts' followers: one for each host in `rex hosts`, started when
/// it's added and stopped when it's taken out, the list read every minute
/// ([`Listing`]: sooner after one that failed). A host that's gone takes
/// its panes out of the mirror with it.
pub async fn follow_hosts(shared: Shared) {
    let mut running: std::collections::BTreeMap<String, tokio::task::JoinHandle<()>> = std::collections::BTreeMap::new();
    // How many listings in a row each followed host has been missing from.
    let mut missing: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
    let mut listing = Listing::default();
    loop {
        let listed = Rex::default().hosts().await;
        let (wait, say) = match &listed {
            Ok(_) => listing.listed(),
            Err(e) => listing.failed(&format!("{e:#}")),
        };
        if let Some(s) = say {
            say!("{s}");
        }
        if let Ok(hosts) = listed {
            // An enrolled worker drives its own Rex: one driver per Rex holds.
            let enrolled = enrolled_instances(shared.lock().store.conn());
            let workers: BTreeSet<String> = hosts.iter().filter(|h| entry_host_id(h).is_some_and(|i| enrolled.contains(i))).filter_map(host_label).map(str::to_string).collect();
            let labels: BTreeSet<String> =
                hosts.iter().filter_map(host_label).filter(|l| crate::hosts::Host::parse(&format!("rex:{l}")).is_ok() && !workers.contains(*l)).map(str::to_string).collect();
            for l in &labels {
                missing.remove(l);
                running.entry(l.clone()).or_insert_with(|| tokio::spawn(follow_server(shared.clone(), Some(l.clone()))));
            }
            let absent: Vec<String> = running.keys().filter(|l| !labels.contains(*l)).cloned().collect();
            for l in absent {
                // Gone from one listing can be your home syncing: only a host
                // missing from three in a row, minutes apart, is let go.
                let n = missing.entry(l.clone()).or_insert(0);
                *n += 1;
                if *n < HOST_MISSES && !workers.contains(&l) {
                    continue;
                }
                missing.remove(&l);
                if let Some(t) = running.remove(&l) {
                    t.abort();
                    // Done before its part goes, so it can't put it back.
                    let _ = t.await;
                }
                let why = if workers.contains(&l) { "it's an enrolled worker's, and its worker drives it" } else { "it's no longer in rex hosts" };
                {
                    let mut core = shared.lock();
                    drop_host(&mut core, &l, why);
                }
                say!("stopped following Rex on {l}: {why}");
            }
        }
        // Panes that closed on a host, now the agents have seen them go.
        let closed: Vec<String> = std::mem::take(&mut *FORGET.lock().unwrap_or_else(|e| e.into_inner()));
        if !closed.is_empty() {
            let core = shared.lock();
            for b in closed.iter().filter(|b| !core.mirror.panes.contains_key(*b) && !core.agents.by_block.contains_key(*b)) {
                remember(b, None);
            }
        }
        let changed = shared.lock().rex_hosts_changed.clone();
        tokio::select! {
            _ = sleep(wait) => {}
            _ = changed.notified() => {}
        }
    }
}

pub(crate) fn drop_host(core: &mut crate::hub::Core, host: &str, why: &str) {
    HOST_TERMINALS.lock().unwrap_or_else(|e| e.into_inner()).remove(host);
    RESYNC_NOTIFY.lock().unwrap_or_else(|e| e.into_inner()).remove(&Some(host.to_string()));
    let _ = core.mirror.replace_on(Kind::Rex, Some(host), Mirror::default());
    let reason = format!("stopped following Rex on {host}: {why}");
    // Let go on purpose, not lost: release every tracked pane on this host
    // (including panes never yet shown in the mirror) with the deliberate
    // let-go reason and no receipt before `forget_host` clears its host map.
    for b in mine_tracked(core, Some(host)) {
        if let Err(e) = agents::release_forgotten_host(core, &b, &reason) {
            say!("agents: {b}: {e:#}");
        }
    }
    core.mirror.drop_host_link(host);
    core.live_changed();
    forget_host(host);
}

/// How many `rex hosts` listings in a row a host must be missing from before it's let go.
const HOST_MISSES: u32 = 3;

/// A `rex hosts` entry's Rex installation (`host_id`), as a worker's
/// `RuntimeCap::instance` names it.
pub fn entry_host_id(h: &Value) -> Option<&str> {
    h["host_id"].as_str().or_else(|| h["host"]["host_id"].as_str()).filter(|i| !i.is_empty())
}

/// Which workers' Rex installations are theirs, never a basic host here:
/// every live worker's but this hub's own embedded one (whose
/// Rex is this Mac's), and a revoked one's while any attempt it ran hasn't
/// ended: its agents may still run there.
const ENROLLED: &str = "w.kind <> 'embedded' AND (w.state <> 'revoked' OR EXISTS (SELECT 1 FROM exec_attempts a WHERE a.worker_id = w.worker_id AND a.phase <> 'ended'))";

/// The label of the worker that drives the Rex installation `instance`, if
/// one does ([`ENROLLED`]).
pub fn enrolled_worker(c: &rusqlite::Connection, instance: &str) -> Option<String> {
    c.query_row(&format!("SELECT w.label FROM exec_runtimes r JOIN exec_workers w ON w.worker_id = r.worker_id WHERE r.instance = ?1 AND {ENROLLED}"), [instance], |r| r.get(0))
        .ok()
}

/// The Rex installations enrolled workers drive (`exec_runtimes`,
/// [`ENROLLED`]), never followed here as basic hosts. A store that can't be
/// read gives none, as before M2.
pub fn enrolled_instances(c: &rusqlite::Connection) -> BTreeSet<String> {
    let read = || -> rusqlite::Result<BTreeSet<String>> {
        let mut st = c.prepare(&format!("SELECT r.instance FROM exec_runtimes r JOIN exec_workers w ON w.worker_id = r.worker_id WHERE {ENROLLED}"))?;
        st.query_map([], |r| r.get::<_, String>(0))?.collect()
    };
    read().unwrap_or_default()
}

/// Host panes that closed, to forget once nothing tracks them.
static FORGET: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Apply one line of `rex events --all --json`.
pub fn apply_event(m: &mut Mirror, ev: &Value) -> Changes {
    let mut changes = Changes::default();
    let typ = ev["type"].as_str().unwrap_or_default();
    let payload = &ev["payload"];
    match typ {
        "session_event" => {
            let Some(sid) = s(&payload["session_id"]) else { return changes };
            let inner = &payload["event"];
            let p = &inner["payload"];
            match inner["type"].as_str().unwrap_or_default() {
                "block_event" => apply_block_event(m, &sid, p, &mut changes),
                "block_closed" => {
                    if let Some(b) = s(&p["block_id"]) {
                        // Closed: shown gone, whatever else couldn't be read.
                        m.panes.remove(&b);
                        m.gone.insert(b.clone());
                        changes.panes.insert(b);
                    }
                }
                "block_created" | "session_view_changed" | "session_label_changed" | "window_created" | "window_closed" | "window_label_changed" | "active_window_changed" => {
                    changes.resync.insert(sid);
                }
                "session_destroyed" => changes.resync_all = true,
                _ => {}
            }
        }
        t if t.starts_with("session_") => changes.resync_all = true,
        // An event too large to send, in place of it: what it would have
        // changed is read again (the session, its pane's status
        // included), or everything when it names no session.
        "event_dropped" => match s(&payload["session_id"]) {
            Some(sid) => {
                if let Some(p) = payload["block_id"].as_str().and_then(|b| m.panes.get_mut(b))
                    && p.coverage == Coverage::Complete
                {
                    p.coverage = Coverage::Partial;
                }
                changes.resync.insert(sid);
            }
            None => changes.resync_all = true,
        },
        _ => {}
    }
    changes
}

fn apply_block_event(m: &mut Mirror, sid: &str, p: &Value, changes: &mut Changes) {
    let Some(block) = s(&p["block_id"]) else { return };
    if p["creator_name"].as_str() != Some(TERMINAL) {
        return;
    }
    let name = p["name"].as_str().unwrap_or_default();
    let body = &p["payload"];
    let known = m.panes.contains_key(&block);
    // A closed pane's last events can come after its close (or after the
    // read that showed it gone): these say nothing runs there, so it stays gone.
    if !known && m.gone.contains(&block) && matches!(name, "child_exited" | "program_status_removed") {
        return;
    }
    // Known only from its events until its session's resync reads it.
    let pane = m.panes.entry(block.clone()).or_insert_with(|| {
        let mut p = Pane::new(sid, &block);
        p.coverage = Coverage::Partial;
        p
    });
    if !known {
        m.gone.remove(&block);
        changes.resync.insert(sid.to_string());
    }
    match name {
        "program_status_changed" => {
            let Ok(mut rec) = serde_json::from_value::<Record>(body["record"].clone()) else { return };
            rec.id = body["id"].as_str().unwrap_or_default().to_string();
            // Events queued while a snapshot was taken can be older than it.
            if let Some(old) = pane.records.get(&rec.id) {
                let t = |r: &Record| r.updated_at.as_deref().and_then(crate::time::parse);
                if matches!((t(old), t(&rec)), (Some(a), Some(b)) if b < a) {
                    return;
                }
            }
            if pane.records.get(&rec.id) != Some(&rec) {
                pane.records.insert(rec.id.clone(), rec);
                pane.prune_prompt_screen();
                changes.panes.insert(block);
            }
        }
        "program_status_removed" => {
            match body["ids"].as_array() {
                Some(ids) => {
                    for id in ids.iter().filter_map(Value::as_str) {
                        pane.records.remove(id);
                    }
                }
                None => pane.records.clear(),
            }
            pane.prune_prompt_screen();
            changes.panes.insert(block);
        }
        "child_exited" => {
            pane.set_reported_cwd(None);
            changes.panes.insert(block);
        }
        "process_changed" => {
            if let Some(fg) = body.get("foreground") {
                pane.set_foreground(fg);
            }
            changes.panes.insert(block);
        }
        "pwd_changed" => {
            if let Some(pwd) = body["pwd"].as_str() {
                pane.set_reported_cwd(Some(pwd));
            }
        }
        _ => {}
    }
}

fn s(v: &Value) -> Option<String> {
    v.as_str().map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The local follower on rex-rs.
    mod api;

    #[test]
    fn a_call_goes_to_the_server_its_session_or_pane_is_on() {
        remember("session:rt-a", Some("rt-studio"));
        remember("block:rt-b", Some("rt-studio"));
        let r = Rex::default();
        assert_eq!(r.server_for(&["run", "-s", "session:rt-a", "--label", "x"]).as_deref(), Some("rt-studio"));
        assert_eq!(r.server_for(&["send-key", "-s", "session:rt-local", "-b", "block:rt-b", "enter"]).as_deref(), Some("rt-studio"));
        assert_eq!(r.server_for(&["run", "-s", "session:rt-local"]), None, "the local server's");
        assert_eq!(r.server_for(&["session", "list"]), None);
        assert_eq!(Rex::on(Some("rt-other")).server_for(&["new", "x"]).as_deref(), Some("rt-other"));
        remember("session:rt-a", None);
        assert_eq!(r.server_for(&["run", "-s", "session:rt-a"]), None, "forgotten");
        // An agent the record says is on a host is that host's before its follower has it.
        crate::runtime::note_host("block:rt-c", "rex:rt-studio");
        assert_eq!(host_of("block:rt-c").as_deref(), Some("rt-studio"));
        assert!(mine("block:rt-c", Some("rt-studio")) && !mine("block:rt-c", None), "the local server never releases it");
        assert!(mine("block:rt-d", None));
    }

    #[test]
    fn this_server_is_never_one_of_its_own_hosts() {
        let status = json!({ "host_id": "me", "listeners": [{ "endpoint": "unix:///rex.sock" }, { "endpoint": "mac.ts.net:7600" }] });
        assert!(is_this_server(&json!({ "label": "mac", "this_machine": true }), &status));
        assert!(is_this_server(&json!({ "host": { "label": "mac", "host_id": "me" } }), &status));
        assert!(is_this_server(&json!({ "label": "mac", "endpoints": ["mac.ts.net:7600"] }), &status));
        assert!(!is_this_server(&json!({ "label": "studio", "host_id": "other", "endpoints": ["studio.ts.net"] }), &status));
        assert!(!is_this_server(&json!({ "label": "studio", "host_id": "" }), &json!({ "host_id": "" })), "no id isn't a match");
    }

    #[test]
    fn a_call_s_server_is_read_before_the_program_s_words() {
        remember("session:rt-dd", Some("rt-dd-host"));
        assert_eq!(Rex::default().server_for(&["run", "-s", "session:rt-local2", "--", "claude", "-s", "session:rt-dd"]), None);
        remember("session:rt-dd", None);
    }

    #[test]
    fn a_hosts_listing_is_read_by_label_and_list_dir_by_folders() {
        assert_eq!(host_label(&json!({ "label": "studio" })), Some("studio"));
        assert_eq!(host_label(&json!({ "host": { "label": "studio" } })), Some("studio"));
        assert_eq!(host_label(&json!({ "host": {} })), None);
        let l = listing_of(&json!({
            "path": "/home/jt", "home": "/home/jt", "status": "ok", "truncated": true,
            "entries": [{ "name": "git" }, { "name": ".cache" }, { "name": "notes.txt", "file": true }, { "name": "a/b" }, { "name": "cod\u{202E}gnp.exe" }, { "name": ".." }]
        }))
        .unwrap();
        assert_eq!(l.dirs, vec![("git".to_string(), false)]);
        assert!(l.more && l.abs == "/home/jt");
        assert!(listing_of(&json!({ "status": "ok", "entries": [] })).is_err(), "no folder named: never /");
        assert!(listing_of(&json!({ "path": "/home/\u{202E}x", "entries": [] })).is_err(), "a folder that would show as another");
    }

    #[tokio::test]
    async fn paste_classifies_dropped_reply_as_maybe_typed() {
        let _lock = crate::settings::ENV_LOCK.lock().await;
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-rex-paste-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        std::fs::create_dir_all(&dir.0).unwrap();
        let world = dir.0.join("world.json");
        std::fs::write(&world, r#"{"drop_paste_reply":true,"pasted":[],"sessions":[]}"#).unwrap();

        let prev_rex = std::env::var_os("WH_REX");
        let prev_world = std::env::var_os("WH_WORLD");
        let fake_rex = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/fake-rex");
        unsafe {
            std::env::set_var("WH_REX", &fake_rex);
            std::env::set_var("WH_WORLD", &world);
        }
        let res = Rex::default().paste("session:s1", "block:b1", "Only paste once").await;
        unsafe {
            match prev_rex {
                Some(v) => std::env::set_var("WH_REX", v),
                None => std::env::remove_var("WH_REX"),
            }
            match prev_world {
                Some(v) => std::env::set_var("WH_WORLD", v),
                None => std::env::remove_var("WH_WORLD"),
            }
        }
        let err = res.expect_err("dropped reply must fail");
        assert!(crate::runtime::pasted(&err), "must classify bad JSON as MaybeTyped, got: {err:#}");
        assert!(err.to_string().contains("check the pane before sending again"), "{err}");
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&world).unwrap()).unwrap();
        assert_eq!(saved["pasted"].as_array().map(|a| a.len()), Some(1));

        // 2. Nonzero exit after paste (unknown server failure) -> MaybeTyped.
        let fail_bin = dir.0.join("rex-exit1");
        std::fs::write(&fail_bin, "#!/bin/sh\ncat >/dev/null\necho 'internal server error after paste' >&2\nexit 1\n").unwrap();
        // 3. Pre-paste refusal (connection refused) -> NOT MaybeTyped (safe to retry).
        let refused_bin = dir.0.join("rex-refused");
        std::fs::write(&refused_bin, "#!/bin/sh\ncat >/dev/null\necho 'dial unix: connection refused' >&2\nexit 1\n").unwrap();
        // 4. Timeout after paste -> MaybeTyped (tested with a short 150 ms timeout).
        let hang_bin = dir.0.join("rex-hang");
        std::fs::write(&hang_bin, "#!/bin/sh\ncat >/dev/null\nsleep 5\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for p in [&fail_bin, &refused_bin, &hang_bin] {
                std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }

        let prev_rex2 = std::env::var_os("WH_REX");
        unsafe { std::env::set_var("WH_REX", &fail_bin) };
        let res_exit = Rex::default().paste("session:s1", "block:b1", "Only paste once").await;
        unsafe { std::env::set_var("WH_REX", &refused_bin) };
        let res_refused = Rex::default().paste("session:s1", "block:b1", "Only paste once").await;
        unsafe { std::env::set_var("WH_REX", &hang_bin) };
        let res_timeout = Rex::default().paste_with_timeout("session:s1", "block:b1", "Only paste once", std::time::Duration::from_millis(150)).await;
        unsafe {
            match prev_rex2 {
                Some(v) => std::env::set_var("WH_REX", v),
                None => std::env::remove_var("WH_REX"),
            }
        }

        let err_exit = res_exit.expect_err("nonzero exit after paste must fail");
        assert!(crate::runtime::pasted(&err_exit), "nonzero exit after paste must be MaybeTyped, got: {err_exit:#}");
        let err_refused = res_refused.expect_err("connection refused must fail");
        assert!(!crate::runtime::pasted(&err_refused), "pre-paste connection refused must NOT be MaybeTyped, got: {err_refused:#}");
        let err_timeout = res_timeout.expect_err("timeout after paste must fail");
        assert!(crate::runtime::pasted(&err_timeout), "timeout after paste must be MaybeTyped, got: {err_timeout:#}");
    }

    // --- Coverage (T02): a failed read never finishes live work.

    /// fake-rex as the hub's Rex, on a world of one host, `host`, with one
    /// agent pane in its wheelhouse session. Restores the environment when
    /// dropped; hold `ENV_LOCK` while it lives.
    struct World {
        dir: crate::hub::TestDir,
        path: std::path::PathBuf,
        prev: [Option<std::ffi::OsString>; 2],
        host: &'static str,
        session: &'static str,
        block: &'static str,
    }

    impl World {
        fn new(name: &str, host: &'static str, session: &'static str, block: &'static str) -> World {
            let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-rex-{name}-{}", std::process::id())));
            let _ = std::fs::remove_dir_all(&dir.0);
            std::fs::create_dir_all(&dir.0).unwrap();
            let path = dir.0.join("world.json");
            let pane = json!({ "block_id": block, "label": "ship", "cwd": "/w", "process": "claude", "records": [{ "state": "idle", "app": "claude-code", "updated_at": "2026-12-12T00:00:00Z" }] });
            let part = json!({ "sessions": [{ "session_id": session, "label": "wheelhouse", "windows": [{ "window_id": format!("window:{name}"), "label": "ship", "blocks": [pane] }] }] });
            std::fs::write(&path, json!({ "sessions": [], "hosts": { host: part } }).to_string()).unwrap();
            let prev = [std::env::var_os("WH_REX"), std::env::var_os("WH_WORLD")];
            unsafe {
                std::env::set_var("WH_REX", std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/fake-rex"));
                std::env::set_var("WH_WORLD", &path);
            }
            World { dir, path, prev, host, session, block }
        }

        /// Change the host's part of the world.
        fn edit(&self, f: impl FnOnce(&mut Value)) {
            let mut w: Value = serde_json::from_str(&std::fs::read_to_string(&self.path).unwrap()).unwrap();
            f(&mut w["hosts"][self.host]);
            std::fs::write(&self.path, w.to_string()).unwrap();
        }
    }

    impl Drop for World {
        fn drop(&mut self) {
            unsafe {
                for (k, v) in ["WH_REX", "WH_WORLD"].into_iter().zip(self.prev.iter()) {
                    match v {
                        Some(v) => std::env::set_var(k, v),
                        None => std::env::remove_var(k),
                    }
                }
            }
            let _ = &self.dir;
        }
    }

    /// A hub restarted with a known agent on Rex host `host`: its docket is
    /// open on the record with `block` on it, and nothing is followed yet.
    fn restarted_with(host: &str, block: &str) -> (crate::hub::Shared, String) {
        let mut core = crate::hub::test_core();
        let agent = json!({ "app": "claude-code", "host": format!("rex:{host}"), "block": block, "rex_session": "wheelhouse", "pane": "ship" });
        let d = core.open(&crate::hub::Who::Hub, "Ship it", json!({ "protocol": "agent", "title_source": "pane", "agent": agent })).unwrap();
        core.append(&d, "note", &crate::hub::Who::Owner, Some("Ship it".into()), json!({ "via": "prompt" })).unwrap();
        core.agents.by_block.clear();
        agents::load(&mut core).unwrap();
        assert_eq!(agents::docket_of(&core, block).as_deref(), Some(d.as_str()), "the record's agent is tracked again");
        (crate::hub::Shared::new(core), d)
    }

    /// The docket's status, how many dockets there are, and how many times
    /// `block` was released from `d`.
    fn after(shared: &crate::hub::Shared, d: &str, block: &str) -> (String, usize, usize) {
        let core = shared.lock();
        let st = core.store.state(d).unwrap().unwrap();
        let released = core.store.entries(d).unwrap().iter().filter(|e| e.entry().is_ok_and(|e| e.kind == "release" && e.data["block"] == block)).count();
        (st.status, core.store.states().unwrap().len(), released)
    }

    /// Well past the grace, with the hub's every-second tick between.
    fn wait_out_grace(shared: &crate::hub::Shared) {
        for _ in 0..3 {
            agents::pass(agents::GRACE);
            agents::tick(&mut shared.lock());
        }
    }

    /// Coverage back: the agent is followed again on the same docket, with
    /// no second docket for its pane. Then it exits for real (its pane
    /// closes) and its docket is done, once.
    async fn recovers_then_exits_once(shared: &crate::hub::Shared, world: &World, rex: &Rex, d: &str, dockets: usize) {
        let (host, session, block) = (world.host, world.session, world.block);
        world.edit(|w| {
            w["fail_view"] = json!(false);
            w["fail_status"] = json!(false);
        });
        resync(shared, rex, Fetch::Missing).await.unwrap();
        {
            let core = shared.lock();
            assert_eq!(core.mirror.coverage_on(Kind::Rex, Some(host)), Coverage::Complete);
            let l = agents::live(&core, block).expect("followed again");
            assert!(!l.stale && l.state == "idle", "{l:?}");
            assert_eq!(agents::docket_of(&core, block).as_deref(), Some(d));
        }
        wait_out_grace(shared);
        assert_eq!(after(shared, d, block), ("in_progress".into(), dockets, 0), "no second docket for the pane");

        world.edit(|w| w["sessions"] = json!([{ "session_id": session, "label": "wheelhouse", "windows": [] }]));
        resync(shared, rex, Fetch::Sessions(BTreeSet::from([session.to_string()]))).await.unwrap();
        agents::tick(&mut shared.lock());
        assert_eq!(after(shared, d, block).0, "in_progress", "a closed pane waits out the grace");
        wait_out_grace(shared);
        assert_eq!(after(shared, d, block), ("done".into(), dockets, 1), "a true exit finishes the docket once");
        resync(shared, rex, Fetch::All).await.unwrap();
        wait_out_grace(shared);
        assert_eq!(after(shared, d, block), ("done".into(), dockets, 1), "and only once");
    }

    /// A failed `rex hosts` listing is tried again after 1 s, then twice
    /// as long each time up to a minute, said once per error; one that
    /// works says so and waits the minute again.
    #[test]
    fn a_failed_hosts_listing_is_said_once_and_tried_again_soon() {
        let s = |n: u64| Duration::from_secs(n);
        let mut l = Listing::default();
        let (wait, said) = l.failed("busy");
        assert_eq!(wait, s(1));
        assert!(said.is_some_and(|m| m.contains("busy")));
        let waits: Vec<_> = (0..7).map(|_| l.failed("busy")).collect();
        assert_eq!(waits.iter().map(|w| w.0).collect::<Vec<_>>(), [2, 4, 8, 16, 32, 60, 60].map(s));
        assert!(waits.iter().all(|w| w.1.is_none()), "the same error is said once");
        let (wait, said) = l.failed("gone");
        assert!(wait == s(60) && said.is_some_and(|m| m.contains("gone")), "a new error is said");
        assert_eq!(l.listed(), (s(60), Some("listing Rex's hosts again".into())));
        assert_eq!(l.listed(), (s(60), None));
        assert_eq!(l.failed("busy").0, s(1), "a failure after one that worked starts over");
    }

    /// A first `rex hosts` listing that fails (Rex busy as the hub starts)
    /// is tried again within seconds, not a minute later: the host is
    /// followed, ready for agents, well before then.
    #[tokio::test]
    async fn a_host_is_followed_soon_after_its_listing_fails() {
        let _lock = crate::settings::ENV_LOCK.lock().await;
        let (host, session, block) = ("m0-listing", "session:m0-listing", "block:m0-listing");
        let world = World::new("m0-listing", host, session, block);
        let mut w: Value = serde_json::from_str(&std::fs::read_to_string(&world.path).unwrap()).unwrap();
        w["fail_hosts"] = json!(1);
        std::fs::write(&world.path, w.to_string()).unwrap();
        let shared = Shared::new(crate::hub::test_core());
        let since = std::time::Instant::now();
        let follower = tokio::spawn(follow_hosts(shared.clone()));
        let ready = || shared.lock().mirror.host_links.get(host).is_some_and(|l| l.connected);
        while !ready() && since.elapsed() < Duration::from_secs(20) {
            sleep(Duration::from_millis(100)).await;
        }
        follower.abort();
        let took = since.elapsed();
        let w: Value = serde_json::from_str(&std::fs::read_to_string(&world.path).unwrap()).unwrap();
        assert_eq!(w["fail_hosts"], 0, "the first listing failed");
        assert!(ready() && took < Duration::from_secs(10), "{host} followed after {took:?}");
    }

    #[tokio::test]
    async fn a_failed_session_view_across_a_restart_keeps_the_agent() {
        let _lock = crate::settings::ENV_LOCK.lock().await;
        let (host, session, block) = ("cov-view", "session:cov-view", "block:cov-view");
        let world = World::new("cov-view", host, session, block);
        world.edit(|w| w["fail_view"] = json!([session]));
        let (shared, d) = restarted_with(host, block);
        let dockets = shared.lock().store.states().unwrap().len();

        // The session is listed, but its view fails: the host is ready, and
        // read in part.
        let rex = Rex::on(Some(host));
        let snap = snapshot(&rex, None).await.unwrap();
        let c = install(&mut shared.lock(), snap, Some(host));
        assert_eq!(c, Coverage::Partial);
        {
            let core = shared.lock();
            assert!(core.mirror.connected_for(block));
            assert_eq!(core.mirror.seen(block), crate::mirror::Seen::Unknown, "a pane missing from a partial read isn't gone");
            assert_eq!(core.mirror.sessions[session].coverage, Coverage::Failed);
            assert!(core.mirror.host_links[host].error.as_deref().is_some_and(|e| e.contains("couldn't be read")));
        }
        wait_out_grace(&shared);
        assert_eq!(after(&shared, &d, block), ("in_progress".into(), dockets, 0), "the docket stays open");
        assert_eq!(agents::docket_of(&shared.lock(), block).as_deref(), Some(d.as_str()), "its agent is kept");

        // Still failing on a retry: still kept.
        resync(&shared, &rex, Fetch::Missing).await.unwrap();
        wait_out_grace(&shared);
        assert_eq!(after(&shared, &d, block), ("in_progress".into(), dockets, 0));

        recovers_then_exits_once(&shared, &world, &rex, &d, dockets).await;
    }

    #[tokio::test]
    async fn a_failed_program_status_across_a_restart_keeps_the_agent_as_stale() {
        let _lock = crate::settings::ENV_LOCK.lock().await;
        let (host, session, block) = ("cov-status", "session:cov-status", "block:cov-status");
        let world = World::new("cov-status", host, session, block);
        world.edit(|w| w["fail_status"] = json!([block]));
        let (shared, d) = restarted_with(host, block);
        let dockets = shared.lock().store.states().unwrap().len();

        // The pane is listed, but its status can't be read: unknown, not
        // absent. Its process says it's an agent, shown stale.
        let rex = Rex::on(Some(host));
        let snap = snapshot(&rex, None).await.unwrap();
        assert_eq!(install(&mut shared.lock(), snap, Some(host)), Coverage::Partial);
        {
            let core = shared.lock();
            assert_eq!(core.mirror.panes[block].coverage, Coverage::Failed);
            let l = agents::live(&core, block).expect("kept as read");
            assert!(l.stale, "a pane whose status couldn't be read isn't shown as current: {l:?}");
        }
        wait_out_grace(&shared);
        assert_eq!(after(&shared, &d, block), ("in_progress".into(), dockets, 0), "the docket stays open");

        // Neither its status nor its process read: still unknown, still kept.
        {
            let mut core = shared.lock();
            core.mirror.apply_status(session, block, None, None, None, false);
            core.mirror.panes.get_mut(block).unwrap().process = None;
            assert!(!core.mirror.panes[block].is_agent());
            assert_eq!(core.mirror.seen(block), crate::mirror::Seen::Unknown);
            agents::reconcile(&mut core, [block.to_string()]);
        }
        wait_out_grace(&shared);
        assert_eq!(after(&shared, &d, block), ("in_progress".into(), dockets, 0));

        recovers_then_exits_once(&shared, &world, &rex, &d, dockets).await;
    }

    #[tokio::test]
    async fn a_host_lost_for_longer_than_the_grace_holds_it() {
        let _lock = crate::settings::ENV_LOCK.lock().await;
        let (host, session, block) = ("cov-down", "session:cov-down", "block:cov-down");
        let world = World::new("cov-down", host, session, block);
        let (shared, d) = restarted_with(host, block);
        let dockets = shared.lock().store.states().unwrap().len();
        let rex = Rex::on(Some(host));
        let snap = snapshot(&rex, None).await.unwrap();
        assert_eq!(install(&mut shared.lock(), snap, Some(host)), Coverage::Complete);
        assert!(agents::live(&shared.lock(), block).is_some_and(|l| !l.stale));

        // The agent exits, leaving its shell: shown, so its grace runs.
        let ev = |name: &str, payload: Value| json!({ "type": "session_event", "payload": { "session_id": session, "event": { "type": "block_event", "payload": { "block_id": block, "creator_name": TERMINAL, "name": name, "payload": payload } } } });
        {
            let mut core = shared.lock();
            let mut changed = apply_event_on(&mut core.mirror, &ev("program_status_removed", json!({})), Some(host)).panes;
            changed.extend(apply_event_on(&mut core.mirror, &ev("process_changed", json!({ "foreground": { "name": "zsh", "cwd": "/w" } })), Some(host)).panes);
            agents::reconcile(&mut core, changed);
        }
        agents::pass(Duration::from_secs(2));
        agents::tick(&mut shared.lock());

        // Then the host can't be read at all, for far longer than the grace:
        // its follower is lost, and its session list fails.
        world.edit(|w| w["down"] = json!(true));
        shared.lock().mirror.set_host_link(host, false, Some(super::super::plain_link_error(Kind::Rex, Some("event stream ended"))));
        assert!(snapshot(&rex, None).await.is_err());
        for _ in 0..20 {
            wait_out_grace(&shared);
        }
        assert_eq!(after(&shared, &d, block), ("in_progress".into(), dockets, 0), "lost isn't gone");
        assert!(agents::live(&shared.lock(), block).is_some_and(|l| l.stale));

        // It was restarted in its pane meanwhile. The host is back, read in full.
        world.edit(|w| {
            w["down"] = json!(false);
            w["sessions"][0]["windows"][0]["blocks"][0]["process"] = json!("claude");
        });
        let snap = snapshot(&rex, None).await.unwrap();
        assert_eq!(install(&mut shared.lock(), snap, Some(host)), Coverage::Complete);
        wait_out_grace(&shared);
        assert_eq!(after(&shared, &d, block), ("in_progress".into(), dockets, 0), "the grace held, and the agent is back");

        recovers_then_exits_once(&shared, &world, &rex, &d, dockets).await;
    }

    #[test]
    fn local_rex_gone_from_this_mac_shows_nothing_of_its_agents() {
        let mut core = crate::hub::test_core();
        core.mirror.set_link(Kind::Rex, true, None, true);
        let rec = vec![Record { state: "working".into(), app: Some("claude-code".into()), ..Default::default() }];
        core.mirror.apply_pane_status("session:cov-local", "block:cov-local", rec, None, None);
        agents::reconcile(&mut core, ["block:cov-local".to_string()]);
        let d = agents::docket_of(&core, "block:cov-local").unwrap();
        // The CLI is gone (an update in progress, say): the mirror's part goes.
        not_installed(&mut core);
        for _ in 0..5 {
            agents::pass(agents::GRACE);
            agents::tick(&mut core);
        }
        assert_eq!(agents::docket_of(&core, "block:cov-local").as_deref(), Some(d.as_str()));
        assert!(core.store.state(&d).unwrap().unwrap().is_open());
    }

    // Earlier review probes, kept as regressions.

    #[tokio::test]
    async fn an_absent_agent_is_judged_again_once_every_layout_is_read() {
        let _lock = crate::settings::ENV_LOCK.lock().await;
        let (host, session, p3) = ("cov-probe", "session:cov-probe", "block:cov-probe-p3");
        let world = World::new("cov-probe", host, session, p3);
        world.edit(|w| {
            let s2 = json!({ "session_id": "session:cov-probe-2", "label": "other", "windows": [] });
            w["sessions"].as_array_mut().unwrap().push(s2);
            w["fail_view"] = json!(["session:cov-probe-2"]);
            w["fail_status"] = json!([p3]);
        });
        // B's pane closed while the hub was down.
        let b = "block:cov-probe-b";
        let (shared, d) = restarted_with(host, b);
        let rex = Rex::on(Some(host));
        let snap = snapshot(&rex, None).await.unwrap();
        assert_eq!(install(&mut shared.lock(), snap, Some(host)), Coverage::Partial);
        assert_eq!(shared.lock().mirror.seen(b), crate::mirror::Seen::Unknown);
        // S2 reads now; P3's status still fails, so the host stays read in part.
        world.edit(|w| w["fail_view"] = json!(false));
        resync(&shared, &rex, Fetch::Missing).await.unwrap();
        assert_eq!(shared.lock().mirror.coverage_on(Kind::Rex, Some(host)), Coverage::Partial);
        assert_eq!(shared.lock().mirror.seen(b), crate::mirror::Seen::Gone, "every layout read, B in none");
        for _ in 0..5 {
            resync(&shared, &rex, Fetch::Missing).await.unwrap();
            wait_out_grace(&shared);
        }
        assert_eq!(after(&shared, &d, b), ("done".into(), shared.lock().store.states().unwrap().len(), 1), "B shown gone, and released once");
    }

    #[tokio::test]
    async fn a_status_from_before_a_reconnect_is_read_again() {
        let _lock = crate::settings::ENV_LOCK.lock().await;
        let (host, session, b) = ("cov-probe2", "session:cov-probe2", "block:cov-probe2");
        let world = World::new("cov-probe2", host, session, b);
        let (shared, d) = restarted_with(host, b);
        let rex = Rex::on(Some(host));
        let snap = snapshot(&rex, None).await.unwrap();
        assert_eq!(install(&mut shared.lock(), snap, Some(host)), Coverage::Complete);
        assert!(shared.lock().mirror.panes[b].is_agent());
        // The follower is lost; while it's away the agent exits, leaving a shell.
        shared.lock().mirror.set_host_link(host, false, Some("lost".into()));
        world.edit(|w| {
            w["sessions"][0]["windows"][0]["blocks"][0]["process"] = json!("zsh");
            w["sessions"][0]["windows"][0]["blocks"][0]["records"] = json!([]);
            w["fail_view"] = json!([session]);
        });
        // Reconnected, the session's view fails: its pane's status is from
        // before, events missed, so unknown.
        let snap = snapshot(&rex, None).await.unwrap();
        assert_eq!(install(&mut shared.lock(), snap, Some(host)), Coverage::Partial);
        {
            let core = shared.lock();
            assert_eq!(core.mirror.panes[b].coverage, Coverage::Failed);
            assert!(agents::live(&core, b).is_some_and(|l| l.stale), "kept as last read, and shown stale");
        }
        // The view reads again: so does the status, and the exit shows.
        world.edit(|w| w["fail_view"] = json!(false));
        resync(&shared, &rex, Fetch::Missing).await.unwrap();
        {
            let core = shared.lock();
            assert_eq!(core.mirror.coverage_on(Kind::Rex, Some(host)), Coverage::Complete);
            assert!(!core.mirror.panes[b].is_agent() && core.mirror.panes[b].coverage == Coverage::Complete);
        }
        wait_out_grace(&shared);
        let dockets = shared.lock().store.states().unwrap().len();
        assert_eq!(after(&shared, &d, b), ("done".into(), dockets, 1), "the agent exited while the hub was away");
    }

    #[tokio::test]
    async fn an_exit_seen_before_a_reconnect_doesnt_finish_an_agent_restarted_meanwhile() {
        let _lock = crate::settings::ENV_LOCK.lock().await;
        let (host, session, b) = ("cov-probe3", "session:cov-probe3", "block:cov-probe3");
        let world = World::new("cov-probe3", host, session, b);
        let (shared, d) = restarted_with(host, b);
        let dockets = shared.lock().store.states().unwrap().len();
        let rex = Rex::on(Some(host));
        let snap = snapshot(&rex, None).await.unwrap();
        assert_eq!(install(&mut shared.lock(), snap, Some(host)), Coverage::Complete);
        // The agent exits, leaving its shell: its grace runs.
        let ev = |name: &str, payload: Value| json!({ "type": "session_event", "payload": { "session_id": session, "event": { "type": "block_event", "payload": { "block_id": b, "creator_name": TERMINAL, "name": name, "payload": payload } } } });
        {
            let mut core = shared.lock();
            let mut changed = apply_event_on(&mut core.mirror, &ev("program_status_removed", json!({})), Some(host)).panes;
            changed.extend(apply_event_on(&mut core.mirror, &ev("process_changed", json!({ "foreground": { "name": "zsh", "cwd": "/w" } })), Some(host)).panes);
            agents::reconcile(&mut core, changed);
        }
        agents::pass(Duration::from_secs(2));
        agents::tick(&mut shared.lock());
        // Lost; meanwhile the agent is started again in its pane (the world
        // still runs it). Reconnected, the session's view fails.
        shared.lock().mirror.set_host_link(host, false, Some("lost".into()));
        agents::tick(&mut shared.lock());
        world.edit(|w| w["fail_view"] = json!([session]));
        let snap = snapshot(&rex, None).await.unwrap();
        assert_eq!(install(&mut shared.lock(), snap, Some(host)), Coverage::Partial);
        wait_out_grace(&shared);
        assert_eq!(after(&shared, &d, b).0, "in_progress");
        // The view reads again: the agent is back, not an exit to finish.
        world.edit(|w| w["fail_view"] = json!(false));
        resync(&shared, &rex, Fetch::Missing).await.unwrap();
        wait_out_grace(&shared);
        assert_eq!(after(&shared, &d, b), ("in_progress".into(), dockets, 0), "a running agent finished on stale evidence");
        // It reports its status: still its one docket.
        {
            let mut core = shared.lock();
            let rec = json!({ "id": "", "record": { "state": "working", "app": "claude-code", "updated_at": "2026-12-12T00:01:00Z" } });
            let changed = apply_event_on(&mut core.mirror, &ev("program_status_changed", rec), Some(host)).panes;
            agents::reconcile(&mut core, changed);
            assert_eq!(agents::docket_of(&core, b).as_deref(), Some(d.as_str()));
        }
        assert_eq!(after(&shared, &d, b), ("in_progress".into(), dockets, 0), "no second docket for the pane");
    }

    #[tokio::test]
    async fn a_pane_whose_process_never_answers_is_still_read_in_full() {
        let _lock = crate::settings::ENV_LOCK.lock().await;
        let (host, session, b) = ("cov-proc", "session:cov-proc", "block:cov-proc");
        let world = World::new("cov-proc", host, session, b);
        world.edit(|w| w["fail_process"] = json!(true));
        let (shared, d) = restarted_with(host, b);
        let dockets = shared.lock().store.states().unwrap().len();
        let rex = Rex::on(Some(host));
        let snap = snapshot(&rex, None).await.unwrap();
        // Its status read, its process not: read in full, nothing to retry.
        assert_eq!(install(&mut shared.lock(), snap, Some(host)), Coverage::Complete);
        let mut retry = Retry::default();
        retry.after(shared.lock().mirror.coverage_on(Kind::Rex, Some(host)));
        assert!(retry.at.is_none());
        {
            let core = shared.lock();
            assert_eq!(core.mirror.panes[b].coverage, Coverage::Complete);
            assert!(core.mirror.host_links[host].error.is_none());
            assert!(agents::live(&core, b).is_some_and(|l| !l.stale && l.state == "idle"));
        }
        // It exits for real, its process still never answering: shown, and let go once.
        world.edit(|w| w["sessions"][0]["windows"][0]["blocks"][0]["records"] = json!([]));
        let ev = json!({ "type": "session_event", "payload": { "session_id": session, "event": { "type": "block_event", "payload": { "block_id": b, "creator_name": TERMINAL, "name": "program_status_removed", "payload": {} } } } });
        {
            let mut core = shared.lock();
            let changed = apply_event_on(&mut core.mirror, &ev, Some(host)).panes;
            agents::reconcile(&mut core, changed);
            assert_eq!(core.mirror.seen(b), crate::mirror::Seen::Gone);
        }
        wait_out_grace(&shared);
        assert_eq!(after(&shared, &d, b), ("done".into(), dockets, 1));
    }

    #[test]
    fn a_lost_link_holds_the_grace_at_once_and_late_events_dont_reopen_a_close() {
        let host = "cov-minor";
        remember("session:cov-minor", Some(host));
        remember("block:cov-minor", Some(host));
        let mut core = crate::hub::test_core();
        core.mirror.set_host_link(host, true, None);
        let rec = vec![Record { state: "idle".into(), app: Some("claude-code".into()), ..Default::default() }];
        core.mirror.apply_pane_status("session:cov-minor", "block:cov-minor", rec, None, None);
        agents::reconcile(&mut core, ["block:cov-minor".to_string()]);
        let d = agents::docket_of(&core, "block:cov-minor").unwrap();
        // Its pane closes, then the pane's last events come late.
        let ev = |kind: &str, name: Option<&str>| {
            let inner = match name {
                Some(n) => json!({ "type": kind, "payload": { "block_id": "block:cov-minor", "creator_name": TERMINAL, "name": n, "payload": {} } }),
                None => json!({ "type": kind, "payload": { "block_id": "block:cov-minor" } }),
            };
            json!({ "type": "session_event", "payload": { "session_id": "session:cov-minor", "event": inner } })
        };
        let mut changed = apply_event_on(&mut core.mirror, &ev("block_closed", None), Some(host)).panes;
        for late in ["child_exited", "program_status_removed"] {
            changed.extend(apply_event_on(&mut core.mirror, &ev("block_event", Some(late)), Some(host)).panes);
        }
        assert!(!core.mirror.panes.contains_key("block:cov-minor") && core.mirror.gone.contains("block:cov-minor"), "still closed");
        agents::reconcile(&mut core, changed);
        assert_eq!(core.mirror.seen("block:cov-minor"), crate::mirror::Seen::Gone);

        // An agent whose exit was shown, then its host lost: its grace holds
        // from the loss, before the next tick.
        let rec = vec![Record { state: "idle".into(), app: Some("claude-code".into()), ..Default::default() }];
        core.mirror.apply_pane_status("session:cov-minor", "block:cov-minor-2", rec, None, None);
        remember("block:cov-minor-2", Some(host));
        agents::reconcile(&mut core, ["block:cov-minor-2".to_string()]);
        let d2 = agents::docket_of(&core, "block:cov-minor-2").unwrap();
        core.mirror.apply_pane_status("session:cov-minor", "block:cov-minor-2", vec![], Some(&json!({ "foreground": { "name": "zsh" } })), None);
        agents::reconcile(&mut core, ["block:cov-minor-2".to_string()]);
        agents::pass(Duration::from_secs(5));
        lost(&mut core, Some(host), "lost".into(), true);
        agents::pass(Duration::from_secs(5));
        agents::tick(&mut core);
        assert_eq!(core.store.state(&d).unwrap().unwrap().status, "done", "the closed pane's docket is let go, lost or not");
        assert!(core.store.state(&d2).unwrap().unwrap().is_open(), "5 s shown gone, then 5 s lost: not past the grace");
        // Followed again, its exit still shown: it counted 5 s, none of them lost.
        core.mirror.set_host_link(host, true, None);
        agents::tick(&mut core);
        assert!(core.store.state(&d2).unwrap().unwrap().is_open(), "the lost time didn't count");
        agents::pass(Duration::from_secs(1));
        agents::tick(&mut core);
        assert_eq!(core.store.state(&d2).unwrap().unwrap().status, "done");
    }

    #[test]
    fn a_retry_waits_longer_each_time_up_to_a_bound() {
        let mut r = Retry::default();
        r.after(Coverage::Complete);
        assert!(r.at.is_none(), "nothing missed, nothing to read again");
        r.after(Coverage::Partial);
        assert_eq!(r.wait, Some(RETRY_FIRST));
        let due = r.at;
        r.after(Coverage::Partial);
        assert_eq!(r.at, due, "one retry at a time");
        let mut waits = vec![];
        for _ in 0..8 {
            r.again(Coverage::Failed);
            waits.push(r.wait.unwrap().as_secs());
        }
        assert_eq!(waits, [2, 4, 8, 16, 30, 30, 30, 30]);
        r.again(Coverage::Complete);
        assert!(r.at.is_none() && r.wait.is_none(), "read in full: back to soon");
    }

    #[test]
    fn a_partial_snapshot_keeps_what_it_couldnt_read() {
        let host = "cov-merge";
        remember("session:cov-a", Some(host));
        remember("session:cov-b", Some(host));
        let mut m = Mirror::default();
        m.set_host_link(host, true, None);
        let session = |sid: &str, blocks: &[&str]| SessionSnapshot {
            session: Session { runtime: Kind::Rex, session_id: sid.into(), label: "wheelhouse".into(), windows: vec![], host: Some(host.into()), coverage: Coverage::Complete },
            blocks: blocks.iter().map(|b| (b.to_string(), "x".to_string(), TERMINAL.to_string(), None)).collect(),
        };
        let idle = || Some(vec![Record { state: "idle".into(), app: Some("claude-code".into()), ..Default::default() }]);
        let fg = json!({ "foreground": { "name": "claude" } });
        let status = |sid: &str, b: &str, records: Option<Vec<Record>>| PaneStatus { session: sid.into(), block: b.into(), records, process: Some(fg.clone()), pwd: None };
        let full = Snapshot {
            all_sessions: Some(BTreeSet::from(["session:cov-a".into(), "session:cov-b".into()])),
            sessions: vec![session("session:cov-a", &["block:cov-a1"]), session("session:cov-b", &["block:cov-b1"])],
            unread: BTreeSet::new(),
            statuses: vec![status("session:cov-a", "block:cov-a1", idle()), status("session:cov-b", "block:cov-b1", idle())],
        };
        apply_snapshot(&mut m, full, Some(host));
        assert_eq!(m.settle_coverage(Kind::Rex, Some(host), true), Coverage::Complete);

        // Reconnected: a's view fails, b1's status fails.
        let partial = Snapshot {
            all_sessions: Some(BTreeSet::from(["session:cov-a".into(), "session:cov-b".into()])),
            sessions: vec![session("session:cov-b", &["block:cov-b1"])],
            unread: BTreeSet::from(["session:cov-a".into()]),
            statuses: vec![status("session:cov-b", "block:cov-b1", None)],
        };
        apply_snapshot(&mut m, partial, Some(host));
        assert_eq!(m.settle_coverage(Kind::Rex, Some(host), true), Coverage::Partial);
        assert!(m.panes["block:cov-a1"].is_agent() && m.sessions["session:cov-a"].coverage == Coverage::Failed, "a's pane kept as last read");
        assert_eq!(m.panes["block:cov-b1"].records.len(), 1, "b1's records kept");
        assert_eq!(m.panes["block:cov-b1"].coverage, Coverage::Failed);
        assert!(!m.current("block:cov-a1") && !m.current("block:cov-b1"), "both stale");
        assert_eq!(m.seen("block:cov-elsewhere"), crate::mirror::Seen::Unknown, "a pane in no session read might be in a");

        // The list no longer has a: its pane is shown gone, by a full list.
        let gone = Snapshot {
            all_sessions: Some(BTreeSet::from(["session:cov-b".into()])),
            sessions: vec![session("session:cov-b", &["block:cov-b1"])],
            unread: BTreeSet::new(),
            statuses: vec![status("session:cov-b", "block:cov-b1", idle())],
        };
        apply_snapshot(&mut m, gone, Some(host));
        assert_eq!(m.settle_coverage(Kind::Rex, Some(host), true), Coverage::Complete);
        remember("block:cov-a1", Some(host));
        assert_eq!(m.seen("block:cov-a1"), crate::mirror::Seen::Gone);
        assert!(m.current("block:cov-b1"));
    }

    /// Rex's own error lines, as its CLI prints them (`Error: …` and its
    /// exit status, read from the real CLI with calls that make nothing):
    /// only a refusal that made nothing is "not created".
    #[test]
    fn a_create_is_not_created_only_when_rex_says_it_refused() {
        let no = |status: i32, err: &str| assert!(rex_refused_create(Some(status), err), "not created: {status} {err}");
        let maybe = |status: i32, err: &str| assert!(!rex_refused_create(Some(status), err), "unknown: {status} {err}");
        // Its words refused as the CLI read them.
        no(2, "Error: unknown flag: --definitely-not-a-flag\n\nUsage:\n  rex new [LABEL] [-- COMMAND...] [flags]");
        // No server reached: none running, an unknown host, a socket not there.
        no(4, "Error: no Rex server is running at /tmp/rex.sock, and autostart is disabled");
        no(4, "Error: REX_SERVER: no Rex server is running at /tmp/rex.sock, and autostart is disabled");
        no(
            4,
            "Error: connecting to Rex server: probing https://nowhere: connecting to API control: failed to WebSocket dial: dial tcp: lookup nowhere: no such host\nprobing http://nowhere:7297: …",
        );
        // No session to open it in.
        no(3, "Error: session target \"session:dead\" not found");
        // The server refused it by a code that means nothing was made.
        no(3, "Error: stream response \"control-1\" failed: netapi: no handler for method \"session.create\" (status=404 code=method_not_found)");
        no(1, "Error: stream response \"control-1\" failed: too many sessions (status=409 code=conflict)");
        // Anything else may have made it.
        maybe(1, "Error: stream response \"control-1\" failed: connection lost");
        maybe(1, "Error: stream response \"control-1\" failed: took too long (status=504 code=timeout)");
        maybe(1, "Error: stream response \"control-1\" failed: oops (status=500 code=internal)");
        maybe(1, "Error: stream response \"control-1\" failed: new (status=418 code=teapot)");
        maybe(2, "Error: bad things");
        maybe(4, "Error: lost the server after the request");
        // Only Rex's own error line counts, never a warning before it.
        maybe(1, "warning: connection refused earlier, retried\nError: stream response \"control-1\" failed: connection lost");
        maybe(4, "no Rex server is running, said elsewhere");
        maybe(1, "dial unix: connection refused");
    }

    /// A new pane's outcome: created once Rex gives its ids, a rename
    /// after that never undoing it; not created only when Rex refused
    /// first; unknown when the reply is lost, doesn't read, names nothing,
    /// or doesn't come in time.
    #[tokio::test]
    async fn a_new_pane_is_created_not_created_or_unknown() {
        let _lock = crate::settings::ENV_LOCK.lock().await;
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-rex-create-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        std::fs::create_dir_all(&dir.0).unwrap();
        let world = dir.0.join("world.json");
        let fake_rex = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/fake-rex");
        let script = |name: &str, body: &str| {
            let p = dir.0.join(name);
            std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        };
        let no_block = script("rex-no-block", r#"echo '{"session_id": "session:x", "initial_windows": [{"window_id": "window:x", "block_ids": []}]}'"#);
        let hang = script("rex-hang", "sleep 5");
        let (prev_rex, prev_world) = (std::env::var_os("WH_REX"), std::env::var_os("WH_WORLD"));
        unsafe {
            std::env::set_var("WH_REX", &fake_rex);
            std::env::set_var("WH_WORLD", &world);
        }
        let panes = || -> usize {
            let v: Value = serde_json::from_str(&std::fs::read_to_string(&world).unwrap()).unwrap();
            v["sessions"].as_array().into_iter().flatten().flat_map(|s| s["windows"].as_array().into_iter().flatten()).map(|w| w["blocks"].as_array().map_or(0, Vec::len)).sum()
        };
        let open = |w: &str| {
            std::fs::write(&world, w).unwrap();
            async { Rex::default().start(None, "wheelhouse", "D-7", "/", &["claude", "--", "Fix it"]).await }
        };
        // Rex makes it, then won't name it yet: started, with its ids.
        let made = open(r#"{"fail_rename": 1, "sessions": []}"#).await;
        let made_panes = panes();
        // Refused before anything was made: not created.
        let refused = open(r#"{"fail_open": true, "sessions": []}"#).await;
        let refused_panes = panes();
        // Made, then a reply that doesn't read, or none: unknown.
        let bad = open(r#"{"open_reply": "bad", "sessions": []}"#).await;
        let bad_panes = panes();
        let lost = open(r#"{"open_reply": "lost", "sessions": []}"#).await;
        let lost_panes = panes();
        // A reply that names no pane, and none in time: unknown.
        unsafe { std::env::set_var("WH_REX", &no_block) };
        let nameless = Rex::default().start(None, "wheelhouse", "D-7", "/", &["claude"]).await;
        unsafe { std::env::set_var("WH_REX", &hang) };
        let slow = Rex::default().start_within(Some("session:x"), "wheelhouse", "D-7", "/", &["claude"], Duration::from_millis(150)).await;
        unsafe {
            match prev_rex {
                Some(v) => std::env::set_var("WH_REX", v),
                None => std::env::remove_var("WH_REX"),
            }
            match prev_world {
                Some(v) => std::env::set_var("WH_WORLD", v),
                None => std::env::remove_var("WH_WORLD"),
            }
        }
        let c = made.expect("a pane Rex made but couldn't name is started");
        assert!(c.session_id == "session:wheelhouse" && c.block_id.starts_with("block:D-7-"), "{c:?}");
        assert_eq!(made_panes, 1);
        let e = refused.expect_err("refused");
        assert!(!crate::runtime::maybe_created(&e), "a refusal before anything was made is a definite no: {e:#}");
        assert_eq!(refused_panes, 0);
        assert!(!format!("{e:#}").contains("Fix it"), "an error never carries the prompt: {e:#}");
        for (what, r, n) in [("a reply that doesn't read", bad, bad_panes), ("a lost reply", lost, lost_panes)] {
            let e = r.expect_err(what);
            assert!(crate::runtime::maybe_created(&e), "{what} after the pane opened is unknown: {e:#}");
            assert!(format!("{e:#}").contains("look for its pane"), "{e:#}");
            assert_eq!(n, 1, "{what}: the pane opened");
        }
        assert!(crate::runtime::maybe_created(&nameless.expect_err("no pane named")));
        assert!(crate::runtime::maybe_created(&slow.expect_err("too slow")));
    }

    /// When the `rex` binary is missing (e.g. during a Rex
    /// reinstall), `Rex::hosts()` returns `Err` instead of `Ok([])`, so three
    /// listings with no binary never drop a followed host.
    #[tokio::test]
    async fn r7_sf2_missing_rex_binary_returns_err_and_drops_no_host() {
        let _lock = crate::settings::ENV_LOCK.lock().await;
        let (host, session, block) = ("r7-nobin", "session:r7-nobin", "block:r7-nobin");
        let world = World::new("r7-nobin", host, session, block);
        let shared = Shared::new(crate::hub::test_core());
        let follower = tokio::spawn(follow_hosts(shared.clone()));
        let connected = || shared.lock().mirror.host_links.get(host).is_some_and(|l| l.connected);
        let since = std::time::Instant::now();
        while !connected() && since.elapsed() < Duration::from_secs(10) {
            sleep(Duration::from_millis(50)).await;
        }
        assert!(connected(), "host must be followed first");

        // Point WH_REX at a missing path (simulating a Rex reinstall) and
        // trigger more than HOST_MISSES listings via rex_hosts_changed.
        let missing = world.dir.join("no-such-rex");
        unsafe { std::env::set_var("WH_REX", &missing) };
        let err = Rex::default().hosts().await;
        for _ in 0..4 {
            shared.lock().rex_hosts_changed.notify_one();
            sleep(Duration::from_millis(120)).await;
        }
        let still_followed = shared.lock().mirror.host_links.contains_key(host);
        follower.abort();
        let _ = follower.await;
        drop(world);
        assert!(err.is_err(), "missing rex binary must return Err, not Ok([]): {err:?}");
        assert!(still_followed, "missing rex binary must not drop followed hosts");
    }

    /// After `missed_events`, a session-only
    /// `resync(Fetch::Sessions)` must not clear `events_lost`; only a real
    /// session-list read (`Fetch::All`) clears it.
    #[tokio::test]
    async fn r7_nb_session_resync_after_missed_events_keeps_layout_unread() {
        let _lock = crate::settings::ENV_LOCK.lock().await;
        let (host, session, block) = ("r7-s1a", "session:r7-s1a", "block:r7-s1a");
        let _world = World::new("r7-s1a", host, session, block);
        let shared = Shared::new(crate::hub::test_core());
        let rex = Rex::on(Some(host));
        let snap = snapshot(&rex, None).await.unwrap();
        assert_eq!(install(&mut shared.lock(), snap, Some(host)), Coverage::Complete);
        missed_events(&mut shared.lock(), Some(host));
        assert!(!shared.lock().mirror.layout_read_on(Kind::Rex, Some(host)));
        resync(&shared, &rex, Fetch::Sessions(BTreeSet::from([session.to_string()]))).await.unwrap();
        assert!(!shared.lock().mirror.layout_read_on(Kind::Rex, Some(host)), "session-only resync must not clear events_lost");
        resync(&shared, &rex, Fetch::All).await.unwrap();
        assert!(shared.lock().mirror.layout_read_on(Kind::Rex, Some(host)), "Fetch::All clears events_lost once the session list lands");
    }
}
