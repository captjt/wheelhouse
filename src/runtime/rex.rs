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
use crate::mirror::{Changes, Mirror, Pane, Record, Session, SessionSnapshot, TERMINAL, Window};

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
            return Ok(Vec::new());
        }
        let status = self.api(None, "server.status", &json!({})).await?;
        let v = self.run_json(&["hosts", "list", "--json"], None).await?;
        Ok(v["hosts"].as_array().into_iter().flatten().filter(|h| !is_this_server(h, &status)).cloned().collect())
    }

    /// The host names this Mac's Rex server is reached at, other than its
    /// own socket and loopback: what a peer hub keeps off (fleet).
    pub async fn own_hosts(&self) -> Result<Vec<String>> {
        if !rex_bin().is_file() {
            return Ok(Vec::new());
        }
        let status = self.api(None, "server.status", &json!({})).await?;
        Ok(own_hosts_of(&status))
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

/// The host name in an endpoint (`https://studio-rex.ts.net:443/x` →
/// `studio-rex.ts.net`), lowercased; none for a socket or loopback.
pub fn endpoint_host(e: &str) -> Option<String> {
    let rest = match e.split_once("://") {
        Some(("unix", _)) => return None,
        Some((_, r)) => r,
        None => e,
    };
    let host = rest.split('/').next().unwrap_or("");
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    let host = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => host.rsplit_once(':').filter(|(_, port)| port.bytes().all(|b| b.is_ascii_digit())).map_or(host, |(h, _)| h),
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let plain = host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'));
    (plain && !host.is_empty() && !matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1")).then_some(host)
}

/// The host names a server is reached at, from its `server.status`: its
/// listeners' (on a Mac, only its socket, which has none) and its tailnet
/// node's, the name another Mac's `rex hosts` reaches it by. Each once.
pub fn own_hosts_of(status: &Value) -> Vec<String> {
    let listeners = status["listeners"].as_array().into_iter().flatten().filter_map(|l| l["endpoint"].as_str());
    let tailnet = [&status["tailscale"]["dns_name"], &status["tailscale"]["https"]["url"]].into_iter().filter_map(Value::as_str);
    let mut out: Vec<String> = Vec::new();
    for h in listeners.chain(tailnet).filter_map(endpoint_host) {
        if !out.contains(&h) {
            out.push(h);
        }
    }
    out
}

/// The host names a `rex hosts` entry is reached at.
pub fn entry_hosts(h: &Value) -> Vec<String> {
    let field = |k: &str| if h[k].is_null() { &h["host"][k] } else { &h[k] };
    field("endpoints").as_array().into_iter().flatten().filter_map(Value::as_str).filter_map(endpoint_host).collect()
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
fn records_of(v: &Value) -> Vec<Record> {
    v["records"].as_array().map(|a| a.iter().filter_map(|r| serde_json::from_value(r.clone()).ok()).collect()).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Following Rex

/// Follow the local Rex server for as long as the hub runs: a snapshot,
/// then its event stream, with the agent dockets reconciled on every
/// change. Lost, it's followed again, backing off to 30s.
pub async fn follow(shared: Shared) {
    follow_server(shared, None).await
}

/// Follow one Rex server, the local one (`None`) or a host's, for as long
/// as the hub runs (or, for a host, until its follower is stopped). When
/// local Rex isn't installed, clear its part of the mirror and check again
/// every minute, quietly.
async fn follow_server(shared: Shared, server: Option<String>) {
    let rex = Rex::on(server.as_deref());
    let name = server.as_deref().map_or("Rex".to_string(), |h| format!("Rex on {h}"));
    let mut backoff = Duration::from_secs(1);
    let mut said_missing = false;
    loop {
        if server.is_none() && !installed() {
            {
                let mut core = shared.lock();
                if core.mirror.link(Kind::Rex).connected || !said_missing {
                    let changed = core.mirror.replace_on(Kind::Rex, None, Mirror::default());
                    core.mirror.set_link(Kind::Rex, false, None, false);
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
        let err = follow_once(&shared, &rex).await.err().map(|e| format!("{e:#}"));
        let plain = super::plain_link_error(Kind::Rex, err.as_deref());
        {
            let mut core = shared.lock();
            match &server {
                None => core.mirror.set_link(Kind::Rex, false, Some(plain), installed()),
                Some(h) => core.mirror.set_host_link(h, false, Some(plain)),
            }
            core.live_changed();
        }
        if let Some(h) = &server {
            HOST_TERMINALS.lock().unwrap_or_else(|e| e.into_inner()).remove(h);
        }
        say!("lost {name}: {}", err.as_deref().unwrap_or("event stream ended"));
        if started.elapsed() > Duration::from_secs(60) {
            backoff = Duration::from_secs(1);
        }
        sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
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
            let (t, l) = super::drain_stderr(label, err);
            (Some(t), Some(l))
        }
        None => (None, None),
    };
    let mut lines = BufReader::new(stdout).lines();

    let snap = match snapshot(rex, None).await {
        Ok(s) => s,
        Err(e) => {
            if let Some(task) = stderr_task {
                task.abort();
            }
            return Err(e);
        }
    };
    {
        let mut core = shared.lock();
        let mut m = Mirror::default();
        apply_snapshot(&mut m, snap, server);
        core.mirror.replace_on(Kind::Rex, server, m);
        match server {
            None => core.mirror.set_link(Kind::Rex, true, None, true),
            Some(h) => core.mirror.set_host_link(h, true, None),
        }
        note_terminal(&core.mirror, server);
        // Every pane on this server now, and every agent the record thinks
        // is open on it, so dockets whose panes went away while the hub was
        // down are released. Other servers' and runtimes' agents are their
        // followers'.
        let mut all: BTreeSet<String> = core.mirror.panes.values().filter(|p| p.runtime == Kind::Rex && p.host.as_deref() == server).map(|p| p.block_id.clone()).collect();
        all.extend(core.agents.by_block.keys().filter(|b| mine(b, server)).cloned());
        agents::reconcile(&mut core, all);
    }
    match server {
        None => say!("following Rex"),
        Some(h) => say!("following Rex on {h}"),
    }

    let mut pending: BTreeSet<String> = BTreeSet::new();
    let mut pending_all = false;
    let mut deadline: Option<Instant> = None;
    let res: Result<()> = loop {
        tokio::select! {
            line = lines.next_line() => {
                let line = match line {
                    Ok(Some(l)) => l,
                    Ok(None) => break Err(anyhow::anyhow!("event stream ended")),
                    Err(e) => break Err(e.into()),
                };
                let Ok(ev) = serde_json::from_str::<Value>(&line) else { continue };
                let mut core = shared.lock();
                let changes = apply_event_on(&mut core.mirror, &ev, server);
                if !changes.panes.is_empty() {
                    agents::reconcile(&mut core, changes.panes);
                }
                if !changes.resync.is_empty() || changes.resync_all {
                    pending.extend(changes.resync);
                    pending_all |= changes.resync_all;
                    deadline.get_or_insert(Instant::now() + Duration::from_millis(300));
                }
            }
            _ = async { sleep_until(deadline.unwrap()).await }, if deadline.is_some() => {
                deadline = None;
                let only = if std::mem::take(&mut pending_all) { None } else { Some(std::mem::take(&mut pending)) };
                pending.clear();
                if let Err(e) = resync(shared, rex, only).await {
                    say!("resync: {e:#}");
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

/// One pane's status in a snapshot: `(session, block, records, process, pwd)`.
type PaneStatus = (String, String, Vec<Record>, Option<Value>, Option<Value>);

struct Snapshot {
    /// `None` when only some sessions were fetched.
    all_sessions: Option<BTreeSet<String>>,
    sessions: Vec<SessionSnapshot>,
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
    for (sid, bid, records, process, pwd) in snap.statuses {
        m.apply_pane_status(&sid, &bid, records, process.as_ref(), pwd.as_ref());
        changed.insert(bid);
    }
    changed
}

/// Fetch sessions (all, or `only`), their layouts, and the status of their
/// terminals. With `known`, status is fetched just for panes new to the mirror.
async fn snapshot(rex: &Rex, only: Option<(BTreeSet<String>, BTreeSet<String>)>) -> Result<Snapshot> {
    let (wanted, all_sessions, known) = match only {
        Some((sessions, known)) => (sessions.into_iter().collect::<Vec<_>>(), None, Some(known)),
        None => {
            let list = rex.session_list().await?;
            let ids: Vec<String> = list["sessions"].as_array().map(|a| a.iter().filter_map(|s| s["session_id"].as_str().map(str::to_string)).collect()).unwrap_or_default();
            let all = ids.iter().cloned().collect();
            (ids, Some(all), None)
        }
    };

    let limit = Arc::new(Semaphore::new(8));
    let mut set = JoinSet::new();
    for sid in wanted {
        let limit = limit.clone();
        let rex = rex.clone();
        set.spawn(async move {
            let _permit = limit.acquire_owned().await;
            fetch_session(&rex, &sid).await
        });
    }
    let mut sessions = Vec::new();
    while let Some(r) = set.join_next().await {
        match r? {
            Ok(s) => sessions.push(s),
            // A session can vanish between list and view.
            Err(e) => say!("{e:#}"),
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
                let status = rex.records(&sid, &bid).await;
                let process = rex.block_call(&sid, &bid, "process", &json!({})).await.ok();
                let pwd = rex.block_call(&sid, &bid, "pwd", &json!({})).await.ok();
                (sid, bid, status, process, pwd)
            });
        }
    }
    let mut statuses = Vec::new();
    while let Some(r) = set.join_next().await {
        let (sid, bid, status, process, pwd) = r?;
        let Ok(records) = status else { continue };
        statuses.push((sid, bid, records, process, pwd));
    }
    Ok(Snapshot { all_sessions, sessions, statuses })
}

async fn fetch_session(rex: &Rex, sid: &str) -> Result<SessionSnapshot> {
    let view = rex.api(Some(sid), "session.view", &json!({})).await?;
    let blocks = rex.api(Some(sid), "session.list_blocks", &json!({})).await?;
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
    let session = Session { runtime: Kind::Rex, session_id: sid.to_string(), label: view["label"].as_str().unwrap_or_default().to_string(), windows, host: rex.server.clone() };
    Ok(SessionSnapshot { session, blocks })
}

/// Fetch some sessions again (or the whole list, with `None`). Status is
/// fetched only for panes new to the mirror; events keep the rest current.
async fn resync(shared: &Shared, rex: &Rex, only: Option<BTreeSet<String>>) -> Result<()> {
    let server = rex.server.as_deref();
    let known: BTreeSet<String> = shared.lock().mirror.panes.values().filter(|p| p.runtime == Kind::Rex && p.host.as_deref() == server).map(|p| p.block_id.clone()).collect();
    let sessions = match only {
        Some(s) => s,
        None => {
            let list = rex.session_list().await?;
            let ids: BTreeSet<String> = list["sessions"].as_array().map(|a| a.iter().filter_map(|s| s["session_id"].as_str().map(str::to_string)).collect()).unwrap_or_default();
            let mut core = shared.lock();
            let changed = core.mirror.retain_sessions_on(Kind::Rex, server, &ids).panes;
            agents::reconcile(&mut core, changed);
            ids
        }
    };
    let snap = snapshot(rex, Some((sessions, known))).await?;
    let mut core = shared.lock();
    let changed = apply_snapshot(&mut core.mirror, snap, server);
    note_terminal(&core.mirror, server);
    agents::reconcile(&mut core, changed);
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

/// The Rex hosts' followers: one for each host in `rex hosts`, started when
/// it's added and stopped when it's taken out, the list read every minute.
/// A host that's gone takes its panes out of the mirror with it.
pub async fn follow_hosts(shared: Shared) {
    let mut running: std::collections::BTreeMap<String, tokio::task::JoinHandle<()>> = std::collections::BTreeMap::new();
    // How many listings in a row each followed host has been missing from.
    let mut missing: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
    loop {
        if let Ok(hosts) = Rex::default().hosts().await {
            // A Mac in the fleet with its own hub runs its own panes: this hub
            // keeps off its Rex, even when it's still in rex hosts (fleet).
            let foreign = shared.lock().link.foreign("rex");
            let theirs: BTreeSet<String> = hosts.iter().filter(|h| entry_hosts(h).iter().any(|e| foreign.contains(e))).filter_map(host_label).map(str::to_string).collect();
            let labels: BTreeSet<String> =
                hosts.iter().filter_map(host_label).filter(|l| crate::hosts::Host::parse(&format!("rex:{l}")).is_ok() && !theirs.contains(*l)).map(str::to_string).collect();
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
                if *n < HOST_MISSES && !theirs.contains(&l) {
                    continue;
                }
                missing.remove(&l);
                if let Some(t) = running.remove(&l) {
                    t.abort();
                    // Done before its part goes, so it can't put it back.
                    let _ = t.await;
                }
                HOST_TERMINALS.lock().unwrap_or_else(|e| e.into_inner()).remove(&l);
                {
                    let mut core = shared.lock();
                    let changed = core.mirror.replace_on(Kind::Rex, Some(&l), Mirror::default());
                    core.mirror.drop_host_link(&l);
                    agents::reconcile(&mut core, changed);
                    core.live_changed();
                }
                forget_host(&l);
                if theirs.contains(&l) {
                    say!("stopped following Rex on {l}: it's another Mac's in the fleet, with its own hub");
                } else {
                    say!("stopped following Rex on {l}: it's no longer in rex hosts");
                }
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
        let changed = shared.lock().link.foreign_changed.clone();
        tokio::select! {
            _ = sleep(Duration::from_secs(60)) => {}
            _ = changed.notified() => {}
        }
    }
}

/// How many `rex hosts` listings in a row a host must be missing from before it's let go.
const HOST_MISSES: u32 = 3;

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
                        m.panes.remove(&b);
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
    let pane = m.panes.entry(block.clone()).or_insert_with(|| Pane::new(sid, &block));
    if !known {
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

    /// A Mac's Rex as `rex server status --json` says it (ids, paths and
    /// names made up): its only listener its socket, its tailnet node in
    /// `tailscale`. That node is what another Mac's `rex hosts` reaches.
    #[test]
    fn a_servers_own_hosts_include_its_tailnet_node() {
        let status = json!({
            "endpoint": "unix:///Users/you/Library/Application%20Support/rex/serve",
            "host_id": "00000000-0000-0000-0000-000000000000",
            "rex_version": "1.0.2",
            "tailscale": {
                "state": "running",
                "dns_name": "Studio-Rex.tail0.ts.net.",
                "tailnet_name": "you@example.com",
                "https": { "state": "available", "url": "https://studio-rex.tail0.ts.net" }
            },
            "listeners": [{
                "endpoint": "unix:///Users/you/Library/Application%20Support/rex/serve",
                "addresses": ["/Users/you/Library/Application Support/rex/server.sock"],
                "transport": "unix",
                "primary": true
            }]
        });
        assert_eq!(own_hosts_of(&status), ["studio-rex.tail0.ts.net"]);
        // A listener on the network too: its host as well, each once.
        let mut more = status.clone();
        more["listeners"].as_array_mut().unwrap().push(json!({ "endpoint": "https://rex.example.net:8443/api" }));
        assert_eq!(own_hosts_of(&more), ["rex.example.net", "studio-rex.tail0.ts.net"]);
        // No tailnet (off, or never set up): the listeners' alone.
        assert!(own_hosts_of(&json!({ "listeners": status["listeners"], "tailscale": { "state": "stopped" } })).is_empty());
        assert!(own_hosts_of(&json!({})).is_empty());
    }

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
        crate::runtime::note_host("herdr:dgx/t1", "herdr:dgx");
        assert_eq!(host_of("block:rt-c").as_deref(), Some("rt-studio"));
        assert!(mine("block:rt-c", Some("rt-studio")) && !mine("block:rt-c", None), "the local server never releases it");
        assert!(mine("block:rt-d", None) && !mine("herdr:t1", None));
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

    /// A new pane's outcome (T03): created once Rex gives its ids, a rename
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
}
