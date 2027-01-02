//! Who's calling on the hub's local listeners, and the rule that follows
//! from it: an agent never acts as the owner (S-30's security follow-up, and
//! the lead's decisions since).
//!
//! - On the Unix socket, the kernel gives each connection's peer
//!   (`LOCAL_PEERPID` and `getpeereid` on macOS, `SO_PEERCRED` on Linux),
//!   never anything the caller says ([`Peer`], [`serve`]). If the socket
//!   has no peer to read, or the connecting pid is already gone from the
//!   process table, the check fails closed (403).
//! - On the loopback HTTP listener (`127.0.0.1`), [`TcpPeer`] records the
//!   peer and local TCP addresses ([`serve_http`]). The peer port is mapped
//!   to its process (`lsof` on macOS, `/proc/net/tcp` on Linux) and checked
//!   the same way. If that mapping fails, the request is allowed and the
//!   failure is logged once, so browsers and the Mac app are never locked
//!   out.
//! - Checked routes:
//!   - Guarded (refused with 403 in middleware for any caller descending from
//!     one of this Mac's agent panes): prompt answers (a docket's approve, deny
//!     and pick, and an answer by binding), Settings writes (`/api/settings*`,
//!     `/api/build/settings`, `/api/review/settings`), owner-gated actions
//!     (`POST` to `/api/v1/effects/{effect}/commands`,
//!     `/api/v1/lineages/{lineage}/commands`, `/api/v1/workers/invites`,
//!     `/api/v1/workers/{worker}/commands`,
//!     `/api/v1/bindings/{binding}/deliveries`,
//!     `/api/v1/bindings/{binding}/deliveries/{delivery}/resolve`, and
//!     `/api/review/retry`; `PUT`/`DELETE /api/v1/pools/{name}`), hub setup and
//!     admin (`POST /api/hub/stop`, `POST /api/setup/*`,
//!     `POST /api/push/{subscribe,unsubscribe}`,
//!     `POST /api/import/rex-reviewer`, `POST /api/team/*`, and
//!     `POST /api/v1/worker/{enroll,leave,rotate}`), interactive terminal
//!     routes (`POST /api/dockets/{id}/keys`,
//!     `POST /api/dockets/{id}/terminal/input`,
//!     `GET /api/dockets/{id}/terminal/stream`, and their
//!     `/api/v1/bindings/{binding}/*` equivalents), and owner
//!     replies (`POST /api/messages/{n}/reply` when addressed to `me`,
//!     and `POST /api/dockets/{id}/proposals/{n}`).
//!   - Classified (middleware attaches [`AgentCaller`] so handlers refuse
//!     owner-only actions or attribute the caller strictly to its verified
//!     pane, never `me` or `"person"`): `POST /api/dockets/{id}/compose`
//!     (refuses `/decide`, `/task`, `@agent`; attributes notes and `/ask`),
//!     `POST /api/dockets/{id}/send` (refused for agents),
//!     `POST /api/dockets/{id}/note`, `POST /api/dockets/{id}/intent`,
//!     `POST /api/dockets/{id}/artifacts`, `POST /api/share`,
//!     `POST /api/share/stop`, `POST /api/memory` and `POST /api/memory/forget`
//!     (attributed to the agent's verified pane), `POST /api/memory/{accept,keep}`
//!     (refused for agents), `POST /api/messages`,
//!     `POST /api/messages/{n}/reply` (non-owner threads),
//!     `POST /api/messages/{n}/done` (only messages addressed to or sent by that
//!     agent, never asks addressed to `me`), and `POST /api/review/post` (allows
//!     only the PR's checker under `auto`).
//!   - Kept open to agents: `POST /api/v1/runs/{run}/commands` (so agents can
//!     cancel their own runs), `POST /api/build/{start,discard}`,
//!     `POST /api/review/{pickup,check,dismiss}`, and `POST /api/dockets/{id}/set`.
//! - Agent panes are the mirror's on this Mac: those the tracker follows,
//!   those this Mac's worker holds, and any where an agent runs; each one's
//!   foreground process and its status records' reporters (checking the
//!   reporter's process name as well as its pid, so a reused pid doesn't
//!   refuse an unrelated tree).
//! - The tailnet listener (`127.0.0.1:7501`, behind `tailscale serve`) also
//!   runs through [`serve_http`]: `tailscaled` isn't descended from an agent
//!   pane so remote Tailscale calls pass (`server::owner_only` checks the
//!   Tailscale login), while a local agent forging `tailscale-user-login` over
//!   loopback is refused.
//! - Descent is read from the process table (`ps`), at the moment of the
//!   call. Detached processes, fresh panes started through `rex`, and
//!   tailnet calls from a worker Mac remain outside this check (see
//!   `docs/security.md`).
//!
//! `worker::local::Peer` re-exports this one, so the agent's routes read
//! the same peer.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::extract::connect_info::{ConnectInfo, Connected};
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde_json::json;

use crate::hub::Shared;

/// A connection's peer on the socket: its process and user, from the kernel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Peer {
    pub pid: Option<i32>,
    pub uid: Option<u32>,
}

impl Connected<axum::serve::IncomingStream<'_, tokio::net::UnixListener>> for Peer {
    fn connect_info(stream: axum::serve::IncomingStream<'_, tokio::net::UnixListener>) -> Self {
        match stream.io().peer_cred() {
            Ok(c) => Peer { pid: c.pid(), uid: Some(c.uid()) },
            Err(_) => Peer::default(),
        }
    }
}

/// A connection's endpoints on the loopback HTTP listener.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TcpPeer {
    pub peer: SocketAddr,
    pub local: SocketAddr,
}

impl Connected<axum::serve::IncomingStream<'_, tokio::net::TcpListener>> for TcpPeer {
    fn connect_info(stream: axum::serve::IncomingStream<'_, tokio::net::TcpListener>) -> Self {
        let peer = *stream.remote_addr();
        let local = stream.io().local_addr().unwrap_or(peer);
        TcpPeer { peer, local }
    }
}

/// Marks a request that came on the socket, apart from how it's served: a
/// guarded request on the socket with no [`Peer`] to read is refused, so a
/// socket served without one fails closed, never open.
#[derive(Clone, Copy, Debug)]
pub struct OnSocket;

/// Serve `app` on the socket, each request knowing its peer.
pub async fn serve(listener: tokio::net::UnixListener, app: Router) -> std::io::Result<()> {
    axum::serve(listener, app.into_make_service_with_connect_info::<Peer>()).await
}

/// Serve `app` on the loopback TCP listener, each request knowing its endpoints.
pub async fn serve_http(listener: tokio::net::TcpListener, app: Router) -> std::io::Result<()> {
    axum::serve(listener, app.into_make_service_with_connect_info::<TcpPeer>()).await
}

/// What a guarded route does, so its refusal says why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Guarded {
    Prompt,
    Settings,
    OwnerGate,
    OwnerReply,
    Admin,
    Terminal,
}

impl Guarded {
    fn agent_message(self) -> &'static str {
        match self {
            Guarded::Prompt => AGENT_ANSWER,
            Guarded::Settings => AGENT_SETTINGS,
            Guarded::OwnerGate => AGENT_OWNER_GATE,
            Guarded::OwnerReply => AGENT_OWNER_REPLY,
            Guarded::Admin => AGENT_ADMIN,
            Guarded::Terminal => AGENT_TERMINAL,
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Guarded::Prompt => "answer",
            Guarded::Settings => "Settings change",
            Guarded::OwnerGate => "effect or workspace command",
            Guarded::OwnerReply => "reply to your message",
            Guarded::Admin => "setup change",
            Guarded::Terminal => "terminal request",
        }
    }
}

/// Whether a request answers a permission prompt: `POST` to a docket's
/// approve, deny or pick, or to an answer or pick by binding.
pub fn answers_a_prompt(method: &Method, path: &str) -> bool {
    if method != Method::POST {
        return false;
    }
    let parts: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    matches!(parts.as_slice(), ["", "api", "dockets", _, "approve" | "deny" | "pick"] | ["", "api", "v1", "bindings", _, "answer" | "pick"])
}

/// Whether a request writes Settings: `POST` to `/api/settings*` writes,
/// `/api/build/settings` or `/api/review/settings`.
pub fn writes_settings(method: &Method, path: &str) -> bool {
    if method != Method::POST {
        return false;
    }
    let parts: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    matches!(
        parts.as_slice(),
        ["", "api", "settings"]
            | ["", "api", "settings", "doc"]
            | ["", "api", "settings", "doc", "reset"]
            | ["", "api", "settings", "migrate"]
            | ["", "api", "settings", "history", "restore"]
            | ["", "api", "settings", "repos", "test-checks"]
            | ["", "api", "build", "settings"]
            | ["", "api", "review", "settings"]
    )
}

/// Whether a request acts on an owner-gated route:
/// - `POST /api/v1/effects/{effect}/commands`
/// - `POST /api/v1/lineages/{lineage}/commands`
/// - `PUT` / `DELETE /api/v1/pools/{name}`
/// - `POST /api/v1/control/rotate-key`
/// - `POST /api/v1/workers/invites`
/// - `POST /api/v1/workers/{worker}/commands`
/// - `POST /api/v1/workers/{worker}/adopt`
/// - `PATCH /api/v1/workers/{worker}/config`
/// - `POST /api/v1/bindings/{binding}/deliveries` (typing into a remote
///   agent's pane, the fleet's `/send`),
///   `POST /api/v1/bindings/{binding}/deliveries/{delivery}/resolve`, and
///   `POST /api/v1/bindings/{binding}/focus`
/// - `GET /api/v1/workers/{worker}/browse`
/// - `POST /api/review/retry`
///
/// `/api/review/post` is handled in `review_native_post` via caller classification
/// and `asker`, so a PR's checker can still post when posting is `auto`.
/// `POST /api/v1/runs/{run}/commands` stays open so agents can cancel their own runs.
pub fn acts_on_owner_gate(method: &Method, path: &str) -> bool {
    let parts: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    match *method {
        Method::POST => matches!(
            parts.as_slice(),
            ["", "api", "v1", "effects", _, "commands"]
                | ["", "api", "v1", "lineages", _, "commands"]
                | ["", "api", "v1", "control", "rotate-key"]
                | ["", "api", "v1", "workers", "invites"]
                | ["", "api", "v1", "workers", _, "commands"]
                | ["", "api", "v1", "workers", _, "adopt"]
                | ["", "api", "v1", "providers", _, "commands"]
                | ["", "api", "v1", "auth", "tokens"]
                | ["", "api", "v1", "bindings", _, "deliveries"]
                | ["", "api", "v1", "bindings", _, "deliveries", _, "resolve"]
                | ["", "api", "v1", "bindings", _, "focus"]
                | ["", "api", "review", "retry"]
        ),
        Method::GET => matches!(parts.as_slice(), ["", "api", "v1", "workers", _, "browse"] | ["", "api", "v1", "auth", "tokens"]),
        Method::PATCH => matches!(parts.as_slice(), ["", "api", "v1", "workers", _, "config"]),
        Method::PUT => matches!(parts.as_slice(), ["", "api", "v1", "pools", _]),
        Method::DELETE => matches!(parts.as_slice(), ["", "api", "v1", "pools", _] | ["", "api", "v1", "auth", "tokens", _]),
        _ => false,
    }
}

fn percent_decode_segment(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            let val = u8::from_str_radix(hex, 16).ok()?;
            out.push(val);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// If a request is `POST /api/messages/{n}/reply`, return message id `n` so
/// `no_agent_answers` can guard replies to messages addressed to `me`.
pub fn message_reply_id(method: &Method, path: &str) -> Option<i64> {
    if method != Method::POST {
        return None;
    }
    let parts: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    match parts.as_slice() {
        ["", "api", "messages", n, "reply"] => percent_decode_segment(n)?.parse::<i64>().ok(),
        _ => None,
    }
}

/// Whether a request applies a call proposal on a docket:
/// `POST /api/dockets/{id}/proposals/{n}`.
pub fn applies_a_proposal(method: &Method, path: &str) -> bool {
    if method != Method::POST {
        return false;
    }
    let parts: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    matches!(parts.as_slice(), ["", "api", "dockets", _, "proposals", _])
}

/// Whether a request acts on hub setup or admin routes (Jordan's #78):
/// - `POST /api/hub/stop`
/// - `POST /api/keys/rotate`
/// - `POST /api/setup/*` (`secret`, `hooks`, `skill`, `memory/model`, `tailnet`, `push/unsubscribe`)
/// - `POST /api/push/{subscribe,unsubscribe}`
/// - `POST /api/import/rex-reviewer`
/// - `POST /api/team/*` (`create`, `invite`, `join`, `share`, `new`, `role`, `remove`, `outbox/{n}`, `sync`, `dockets/{id}/{follow,people,trust}`)
/// - `POST /api/v1/worker/{enroll,leave,rotate}`
pub fn acts_on_admin(method: &Method, path: &str) -> bool {
    if method != Method::POST {
        return false;
    }
    let parts: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    matches!(
        parts.as_slice(),
        ["", "api", "hub", "stop"]
            | ["", "api", "keys", "rotate"]
            | ["", "api", "setup", _, ..]
            | ["", "api", "push", "subscribe" | "unsubscribe"]
            | ["", "api", "import", "rex-reviewer"]
            | ["", "api", "team", _, ..]
            | ["", "api", "v1", "worker", "enroll" | "leave" | "rotate"]
    )
}

/// Whether a request reads or writes an interactive terminal:
/// - `POST /api/dockets/{id}/keys`
/// - `POST /api/dockets/{id}/terminal/input`
/// - `GET /api/dockets/{id}/terminal/stream`
/// - `GET /api/dockets/{id}/terminal/ws`
/// - `POST /api/v1/bindings/{binding}/keys`
/// - `POST /api/v1/bindings/{binding}/terminal/input`
/// - `GET /api/v1/bindings/{binding}/terminal/stream`
/// - `GET /api/v1/bindings/{binding}/terminal/ws`
pub fn acts_on_terminal(method: &Method, path: &str) -> bool {
    let parts: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    match *method {
        Method::POST => matches!(
            parts.as_slice(),
            ["", "api", "dockets", _, "keys"]
                | ["", "api", "dockets", _, "terminal", "input"]
                | ["", "api", "v1", "bindings", _, "keys"]
                | ["", "api", "v1", "bindings", _, "terminal", "input"]
        ),
        Method::GET => matches!(
            parts.as_slice(),
            ["", "api", "dockets", _, "terminal", "stream"]
                | ["", "api", "dockets", _, "terminal", "ws"]
                | ["", "api", "v1", "bindings", _, "terminal", "stream"]
                | ["", "api", "v1", "bindings", _, "terminal", "ws"]
        ),
        _ => false,
    }
}

/// Whether a request needs the middleware to classify an agent caller and
/// attach [`AgentCaller`] so the handler can refuse owner-only actions or
/// attribute the caller to its own pane (never `me`).
pub fn needs_caller_classification(method: &Method, path: &str) -> bool {
    if acts_on_terminal(method, path) {
        return true;
    }
    if method != Method::POST {
        return false;
    }
    let parts: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    matches!(
        parts.as_slice(),
        ["", "api", "dockets", _, "compose"]
            | ["", "api", "dockets", _, "note"]
            | ["", "api", "dockets", _, "send"]
            | ["", "api", "dockets", _, "intent"]
            | ["", "api", "dockets", _, "artifacts"]
            | ["", "api", "memory"]
            | ["", "api", "memory", "forget" | "keep" | "accept"]
            | ["", "api", "messages"]
            | ["", "api", "messages", _, "reply"]
            | ["", "api", "messages", _, "done"]
            | ["", "api", "review", "post"]
            | ["", "api", "share"]
            | ["", "api", "share", "stop"]
    )
}

/// Whether a request must not come from an agent.
pub fn guarded(method: &Method, path: &str) -> Option<Guarded> {
    if answers_a_prompt(method, path) {
        Some(Guarded::Prompt)
    } else if writes_settings(method, path) {
        Some(Guarded::Settings)
    } else if acts_on_owner_gate(method, path) {
        Some(Guarded::OwnerGate)
    } else if acts_on_admin(method, path) {
        Some(Guarded::Admin)
    } else if acts_on_terminal(method, path) {
        Some(Guarded::Terminal)
    } else if applies_a_proposal(method, path) {
        Some(Guarded::OwnerReply)
    } else {
        None
    }
}

/// One process belonging to an agent pane on this Mac. A record's reporter
/// carries its process name (`mirror::Owner.name`) so a reused pid doesn't
/// refuse an unrelated tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentProc {
    pub pane: String,
    pub block: String,
    pub name: Option<String>,
}

/// Attached to a request when [`no_agent_answers`] traces the caller to one of
/// this Mac's agent panes, so route handlers never treat that caller as `me`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentCaller {
    pub pane: String,
    pub block: String,
}

/// This Mac's agent panes' processes, by pid, each with its pane: what a
/// caller mustn't descend from. Read under the hub lock, used off it.
pub fn agent_pids(core: &crate::hub::Core) -> BTreeMap<u32, AgentProc> {
    let held = core.runs.worker.as_ref().map(|w| w.partition.blocks()).unwrap_or_default();
    let mut out = BTreeMap::new();
    for (block, pane) in &core.mirror.panes {
        // Another machine's pane runs nothing on this one.
        if pane.host.is_some() {
            continue;
        }
        if !(core.agents.by_block.contains_key(block) || held.contains(block) || pane.is_agent()) {
            continue;
        }
        let label = if pane.label.is_empty() { block.clone() } else { pane.label.clone() };
        if let Some(pid) = pane.pid {
            out.insert(pid, AgentProc { pane: label.clone(), block: block.clone(), name: None });
        }
        for r in pane.records.values() {
            if let Some(o) = &r.owner {
                let name = (!o.name.is_empty()).then(|| o.name.clone());
                out.entry(o.pid).or_insert_with(|| AgentProc { pane: label.clone(), block: block.clone(), name });
            }
        }
    }
    out
}

/// One row of the process table: its parent pid and command name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proc {
    pub ppid: u32,
    pub comm: String,
}

/// Run a short diagnostic command (`ps` or `lsof`), waiting at most a second.
fn run_brief(program: &str, args: &[&str]) -> anyhow::Result<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut child = Command::new(program).args(args).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    let mut out = child.stdout.take().ok_or_else(|| anyhow::anyhow!("{program} gave no output"))?;
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let t = std::time::Instant::now();
    loop {
        match child.try_wait()? {
            Some(st) if st.success() => break,
            Some(st) => anyhow::bail!("{program} ended {st}"),
            None if t.elapsed() < Duration::from_secs(1) => std::thread::sleep(Duration::from_millis(5)),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                anyhow::bail!("{program} took more than a second");
            }
        }
    }
    Ok(reader.join().unwrap_or_default())
}

/// The process table, pid to parent pid and command, from `ps` (a second at most).
pub(crate) fn processes() -> anyhow::Result<BTreeMap<u32, Proc>> {
    Ok(table(&run_brief("ps", &["-A", "-o", "pid=,ppid=,comm="])?))
}

/// `ps -o pid=,ppid=,comm=`'s lines as a map; a line that doesn't read is skipped.
pub fn table(text: &str) -> BTreeMap<u32, Proc> {
    text.lines()
        .filter_map(|l| {
            let l = l.trim_start();
            let (pid_s, rest) = split_token(l)?;
            let (ppid_s, comm) = split_token(rest)?;
            Some((pid_s.parse().ok()?, Proc { ppid: ppid_s.parse().ok()?, comm: comm.trim().to_string() }))
        })
        .collect()
}

fn split_token(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    if s.is_empty() {
        return None;
    }
    match s.find(char::is_whitespace) {
        Some(i) => Some((&s[..i], &s[i..])),
        None => Some((s, "")),
    }
}

/// The short name of a process from `ps -o comm=` (path and login `-` stripped).
fn comm_name(comm: &str) -> &str {
    let base = comm.rsplit('/').next().unwrap_or(comm);
    base.strip_prefix('-').unwrap_or(base).trim()
}

fn owner_matches(expected: Option<&str>, comm: &str) -> bool {
    match expected {
        None => true,
        Some(want) => !comm.is_empty() && (comm_name(comm) == want || comm == want),
    }
}

/// What walking `pid` up the process table found.
#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PeerCheck {
    /// `pid` itself or an ancestor belongs to this agent pane.
    Agent(String),
    /// `pid` isn't in the process table (for example, it connected, forked, and exited).
    NotFound,
    /// `pid` is in the process table and walks up to pid 1 without hitting an agent.
    Other,
}

/// Check whether `pid` descends from an agent pane, returning the matching
/// [`AgentProc`] when it does.
pub(crate) fn descends_agent(pid: u32, procs: &BTreeMap<u32, Proc>, agents: &BTreeMap<u32, AgentProc>) -> Option<Result<AgentProc, ()>> {
    if pid == 0 || !procs.contains_key(&pid) {
        return Some(Err(()));
    }
    let mut p = pid;
    for _ in 0..256 {
        if let Some(agent) = agents.get(&p) {
            let comm = procs.get(&p).map_or("", |x| x.comm.as_str());
            if owner_matches(agent.name.as_deref(), comm) {
                return Some(Ok(agent.clone()));
            }
        }
        match procs.get(&p) {
            Some(proc) if proc.ppid > 1 && proc.ppid != p => p = proc.ppid,
            _ => return None,
        }
    }
    None
}

/// Check whether `pid` descends from an agent pane (itself included): its
/// parents walked up the table to the first process (launchd's 1). A `pid`
/// missing from `procs` returns [`PeerCheck::NotFound`].
#[cfg(test)]
pub fn descends(pid: u32, procs: &BTreeMap<u32, Proc>, agents: &BTreeMap<u32, AgentProc>) -> PeerCheck {
    match descends_agent(pid, procs, agents) {
        Some(Ok(a)) => PeerCheck::Agent(a.pane),
        Some(Err(())) => PeerCheck::NotFound,
        None => PeerCheck::Other,
    }
}

// ---- loopback TCP port -> pid ------------------------------------------------------------

/// Parse `lsof -nP -iTCP@... -sTCP:ESTABLISHED -F pn` output for the client
/// pids whose socket goes from `peer` to `local`.
pub fn parse_lsof_pids(text: &str, peer: SocketAddr, local: SocketAddr) -> Vec<u32> {
    let want = format!("{peer}->{local}");
    let mut pid: Option<u32> = None;
    let mut out = Vec::new();
    for line in text.lines() {
        if let Some(p) = line.strip_prefix('p') {
            pid = p.parse().ok();
        } else if let Some(name) = line.strip_prefix('n')
            && name == want
            && let Some(p) = pid
            && !out.contains(&p)
        {
            out.push(p);
        }
    }
    out
}

/// Format an IPv4 or IPv6 loopback socket address as Linux `/proc/net/tcp{,6}` does.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn proc_net_addr(addr: SocketAddr) -> String {
    match addr {
        SocketAddr::V4(v4) => {
            let n = u32::from_ne_bytes(v4.ip().octets());
            format!("{n:08X}:{:04X}", v4.port())
        }
        SocketAddr::V6(v6) => {
            let b = v6.ip().octets();
            let mut hex = String::with_capacity(32);
            for &chunk in b.as_chunks::<4>().0 {
                let w = u32::from_ne_bytes(chunk);
                hex.push_str(&format!("{w:08X}"));
            }
            format!("{hex}:{:04X}", v6.port())
        }
    }
}

/// Parse `/proc/net/tcp` (or `tcp6`) for the socket inode whose local address
/// is `peer` and remote address is `local` in ESTABLISHED (`01`) state.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub fn parse_proc_net_inode(text: &str, peer: SocketAddr, local: SocketAddr) -> Option<u64> {
    let want_local = proc_net_addr(peer);
    let want_remote = proc_net_addr(local);
    for line in text.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 10 && cols[1].eq_ignore_ascii_case(&want_local) && cols[2].eq_ignore_ascii_case(&want_remote) && cols[3] == "01" {
            let inode: u64 = cols[9].parse().ok()?;
            if inode > 0 {
                return Some(inode);
            }
        }
    }
    None
}

/// Map a loopback TCP connection's peer port to the pid(s) holding the client socket.
#[cfg(target_os = "macos")]
fn loopback_pids(peer: SocketAddr, local: SocketAddr) -> anyhow::Result<Vec<u32>> {
    let lsof = if std::path::Path::new("/usr/sbin/lsof").exists() { "/usr/sbin/lsof" } else { "lsof" };
    let filter = match peer {
        SocketAddr::V4(_) => format!("-iTCP@{}:{}", peer.ip(), peer.port()),
        SocketAddr::V6(_) => format!("-iTCP@[{}]:{}", peer.ip(), peer.port()),
    };
    let out = run_brief(lsof, &["-nP", &filter, "-sTCP:ESTABLISHED", "-F", "pn"])?;
    let pids = parse_lsof_pids(&out, peer, local);
    if pids.is_empty() {
        anyhow::bail!("lsof found no process owning {peer}->{local}");
    }
    Ok(pids)
}

#[cfg(target_os = "linux")]
fn loopback_pids(peer: SocketAddr, local: SocketAddr) -> anyhow::Result<Vec<u32>> {
    let path = if peer.is_ipv4() { "/proc/net/tcp" } else { "/proc/net/tcp6" };
    let text = std::fs::read_to_string(path)?;
    let inode = parse_proc_net_inode(&text, peer, local).ok_or_else(|| anyhow::anyhow!("{path} had no ESTABLISHED socket for {peer}->{local}"))?;
    let target = format!("socket:[{inode}]");
    let mut pids = Vec::new();
    for entry in std::fs::read_dir("/proc")? {
        let Ok(entry) = entry else { continue };
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        let Ok(fds) = std::fs::read_dir(entry.path().join("fd")) else { continue };
        for fd in fds.flatten() {
            if std::fs::read_link(fd.path()).ok().and_then(|p| p.to_str().map(str::to_string)).as_deref() == Some(target.as_str()) {
                pids.push(pid);
                break;
            }
        }
    }
    if pids.is_empty() {
        anyhow::bail!("no /proc/<pid>/fd held {target}");
    }
    Ok(pids)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn loopback_pids(peer: SocketAddr, local: SocketAddr) -> anyhow::Result<Vec<u32>> {
    anyhow::bail!("loopback pid lookup isn't supported on this OS ({peer}->{local})")
}

/// Log a loopback mapping failure once per hub run so browsers and the Mac app
/// aren't spammed or locked out.
static LOOPBACK_LOGGED: AtomicBool = AtomicBool::new(false);

fn log_loopback_once(why: &str) {
    if !LOOPBACK_LOGGED.swap(true, Ordering::Relaxed) {
        say!("prompts: couldn't map a loopback caller to its process, letting it through ({why})");
    }
}

/// Check a loopback connection with injectable lookup functions (for tests):
/// returns `Some((pid, pane))` if an agent owns the peer socket, or `None`
/// (allowing the request, calling `on_fail` if mapping or `ps` failed).
#[cfg(test)]
pub(crate) fn check_loopback_with(
    peer: SocketAddr,
    local: SocketAddr,
    agents: &BTreeMap<u32, AgentProc>,
    map: impl FnOnce(SocketAddr, SocketAddr) -> anyhow::Result<Vec<u32>>,
    read_procs: impl FnOnce() -> anyhow::Result<BTreeMap<u32, Proc>>,
    on_fail: impl FnOnce(&str),
) -> Option<(u32, String)> {
    check_loopback_agent_with(peer, local, agents, map, read_procs, on_fail).map(|(pid, a)| (pid, a.pane))
}

fn check_loopback_agent_with(
    peer: SocketAddr,
    local: SocketAddr,
    agents: &BTreeMap<u32, AgentProc>,
    map: impl FnOnce(SocketAddr, SocketAddr) -> anyhow::Result<Vec<u32>>,
    read_procs: impl FnOnce() -> anyhow::Result<BTreeMap<u32, Proc>>,
    on_fail: impl FnOnce(&str),
) -> Option<(u32, AgentProc)> {
    let pids = match map(peer, local) {
        Ok(p) if !p.is_empty() => p,
        Ok(_) => {
            on_fail(&format!("no process found for {peer}->{local}"));
            return None;
        }
        Err(e) => {
            on_fail(&format!("{e:#}"));
            return None;
        }
    };
    let procs = match read_procs() {
        Ok(t) => t,
        Err(e) => {
            on_fail(&format!("ps failed: {e:#}"));
            return None;
        }
    };
    for pid in pids {
        if let Some(Ok(agent)) = descends_agent(pid, &procs, agents) {
            return Some((pid, agent));
        }
    }
    None
}

/// The refusal, in the route's own shape: the owner API's `{"error":
/// ApiError}` for `/api/v1/*`, the legacy `{"error": text, "code"}` else.
pub(crate) fn refuse(path: &str, message: &str) -> Response {
    if path.starts_with("/api/v1/") {
        let e = crate::control::accept::api_error(crate::execution::codes::ErrorCode::Forbidden, message);
        return (StatusCode::FORBIDDEN, Json(json!({ "error": e }))).into_response();
    }
    (StatusCode::FORBIDDEN, Json(json!({ "error": message.trim_end_matches('.'), "code": "forbidden" }))).into_response()
}

/// The words for an agent's answer.
pub const AGENT_ANSWER: &str = "An agent can't answer a permission prompt; you do.";
/// The words for an agent's Settings change.
pub const AGENT_SETTINGS: &str = "An agent can't change Settings; you do.";
/// The words for an agent's effect or lineage command.
pub const AGENT_OWNER_GATE: &str = "An agent can't do this; it's yours to do (GitHub effects, workspaces, and the fleet's workers, pools and deliveries).";
/// The words for an agent answering a message addressed to the owner.
pub const AGENT_OWNER_REPLY: &str = "An agent can't answer for you; you do.";
/// The words for an agent calling hub setup or admin routes (#78).
pub const AGENT_ADMIN: &str = "An agent can't change the hub's setup; you do.";
/// The words for an agent calling interactive terminal routes (keys, input, stream).
pub const AGENT_TERMINAL: &str = "An agent can't stream or type into another terminal; you do.";
/// The words when an agent caller has no live agent pane to attribute to.
pub const AGENT_NEEDS_PANE: &str = "an agent's message needs its pane (REX_BLOCK)";
/// The words when an agent calls a memory write route with no live agent pane.
pub const AGENT_MEMORY_NEEDS_PANE: &str = "an agent's memory needs its pane (REX_BLOCK)";

enum PeerDecision {
    Other,
    Agent { pid: u32, loopback: bool, caller: AgentCaller },
    SocketFail(&'static str),
}

async fn classify_peer(shared: &Shared, on_socket: bool, unix_peer: Option<Peer>, tcp_peer: Option<TcpPeer>, noun: &str) -> PeerDecision {
    // 1. Unix socket: kernel peer credentials, fail closed.
    if let Some(peer) = unix_peer {
        let Some(pid) = peer.pid.and_then(|p| u32::try_from(p).ok()) else {
            return PeerDecision::SocketFail("Wheelhouse can't tell which process is asking on its socket, so it doesn't take this request: use the app.");
        };
        let agents = agent_pids(&shared.lock());
        let found = tokio::task::spawn_blocking(move || processes().map(|t| descends_agent(pid, &t, &agents))).await;
        return match found {
            Ok(Ok(None)) => PeerDecision::Other,
            Ok(Ok(Some(Ok(agent)))) => PeerDecision::Agent { pid, loopback: false, caller: AgentCaller { pane: agent.pane, block: agent.block } },
            Ok(Ok(Some(Err(())))) => {
                say!("prompts: refused a {noun} from process {pid}, which is no longer in the process table");
                PeerDecision::SocketFail("Wheelhouse can't find the process that connected on its socket, so it doesn't take this request: try again, or use the app.")
            }
            Ok(Err(e)) => {
                say!("prompts: couldn't read the processes to check who asks: {e:#}");
                PeerDecision::SocketFail("Wheelhouse couldn't tell whether an agent is asking, so it doesn't take this request: try again, or use the app.")
            }
            Err(e) => {
                say!("prompts: the check of who asks stopped: {e}");
                PeerDecision::SocketFail("Wheelhouse couldn't tell whether an agent is asking, so it doesn't take this request: try again, or use the app.")
            }
        };
    }

    if on_socket {
        return PeerDecision::SocketFail("Wheelhouse can't tell which process is asking on its socket, so it doesn't take this request: use the app.");
    }

    // 2. Loopback HTTP (including tailnet listener behind `tailscale serve`):
    //    map peer TCP port to pid; allow and log once if mapping fails.
    if let Some(tcp) = tcp_peer
        && tcp.peer.ip().is_loopback()
    {
        let agents = agent_pids(&shared.lock());
        let found = tokio::task::spawn_blocking(move || check_loopback_agent_with(tcp.peer, tcp.local, &agents, loopback_pids, processes, log_loopback_once)).await;
        return match found {
            Ok(Some((pid, agent))) => PeerDecision::Agent { pid, loopback: true, caller: AgentCaller { pane: agent.pane, block: agent.block } },
            Ok(None) => PeerDecision::Other,
            Err(e) => {
                log_loopback_once(&format!("check task stopped: {e}"));
                PeerDecision::Other
            }
        };
    }

    // 3. Non-loopback TCP listener (or test router without ConnectInfo): passes.
    PeerDecision::Other
}

/// The middleware on every listener: guarded routes called from a process
/// descending from an agent pane are refused on the Unix socket (fail closed
/// if peer or process table can't be read) and on loopback HTTP (including the
/// tailnet listener behind `tailscale serve`, where `tailscaled` passes and a
/// local agent forging `tailscale-user-login` is refused; allow and log once
/// if port-to-pid mapping fails). Routes that need caller attribution receive
/// [`AgentCaller`] in request extensions when the caller is an agent.
pub async fn no_agent_answers(State(shared): State<Shared>, mut req: Request, next: Next) -> Response {
    let guarded_kind = if let Some(k) = guarded(req.method(), req.uri().path()) {
        Some(k)
    } else if let Some(msg_id) = message_reply_id(req.method(), req.uri().path()) {
        let to_owner = {
            let core = shared.lock();
            core.store.message(msg_id).ok().flatten().is_some_and(|m| m.to_addr == crate::messages::ME)
        };
        to_owner.then_some(Guarded::OwnerReply)
    } else {
        None
    };

    let classify_only = guarded_kind.is_none() && needs_caller_classification(req.method(), req.uri().path());
    if guarded_kind.is_none() && !classify_only {
        return next.run(req).await;
    }

    let path = req.uri().path().to_string();
    let noun = guarded_kind.map_or("request", Guarded::noun);
    let on_socket = req.extensions().get::<OnSocket>().is_some();
    let unix_peer = req.extensions().get::<ConnectInfo<Peer>>().copied().map(|c| c.0);
    let tcp_peer = req.extensions().get::<ConnectInfo<TcpPeer>>().copied().map(|c| c.0);
    match classify_peer(&shared, on_socket, unix_peer, tcp_peer, noun).await {
        PeerDecision::Other => next.run(req).await,
        PeerDecision::SocketFail(msg) => refuse(&path, msg),
        PeerDecision::Agent { pid, loopback, caller } => {
            if let Some(kind) = guarded_kind {
                if loopback {
                    say!("prompts: refused a loopback {} from process {pid}, which runs under {}'s agent", kind.noun(), caller.pane);
                } else {
                    say!("prompts: refused a {} from process {pid}, which runs under {}'s agent", kind.noun(), caller.pane);
                }
                refuse(&path, kind.agent_message())
            } else {
                req.extensions_mut().insert(caller);
                next.run(req).await
            }
        }
    }
}

#[cfg(test)]
mod tests;
