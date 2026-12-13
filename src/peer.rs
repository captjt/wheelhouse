//! Who's calling on the hub's socket, and the rule that follows from it: an
//! agent never answers its own permission prompt (S-30's security
//! follow-up, the lead's decision in M3-F).
//!
//! - The socket is served with each connection's peer, from the kernel
//!   (`LOCAL_PEERPID` and `getpeereid` on macOS, `SO_PEERCRED` on Linux),
//!   never from anything the caller says ([`Peer`], [`serve`]).
//! - The routes that answer a prompt (a docket's approve, deny and pick,
//!   and an answer by binding) refuse a caller whose process descends from
//!   a tracked agent pane's: 403, "An agent can't answer a permission
//!   prompt; you do." The panes are the mirror's on this Mac: those the
//!   tracker follows, those this Mac's worker holds, and any where an agent
//!   runs; each one's foreground process and the processes that reported
//!   its status.
//! - The tailnet and loopback listeners can't tell which process is
//!   calling, so they stay as they are: the tailnet answers only the owner's
//!   login, and loopback only this Mac's browsers (`server::guard`).
//! - Descent is read from the process table (`ps`), at the moment of the
//!   call. A process an agent detached from its tree (a daemon, a launchd
//!   job) isn't caught: this keeps an agent's own `wh` and tools from
//!   answering for you, and doesn't contain a hostile one (M5's sandboxes
//!   do).
//!
//! M2-C's `worker::local::Peer` is the same peer, for the agent's routes:
//! when it merges, one type serves both.

use std::collections::BTreeMap;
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

/// Marks a request that came on the socket, apart from how it's served: a
/// prompt's answer on the socket with no [`Peer`] to read is refused, so a
/// socket served without one fails closed, never open.
#[derive(Clone, Copy, Debug)]
pub struct OnSocket;

/// Serve `app` on the socket, each request knowing its peer.
pub async fn serve(listener: tokio::net::UnixListener, app: Router) -> std::io::Result<()> {
    axum::serve(listener, app.into_make_service_with_connect_info::<Peer>()).await
}

/// Whether a request answers a permission prompt: `POST` to a docket's
/// approve, deny or pick, or to an answer by binding (§9.2, M2-D).
pub fn answers_a_prompt(method: &Method, path: &str) -> bool {
    if method != Method::POST {
        return false;
    }
    let parts: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    matches!(parts.as_slice(), ["", "api", "dockets", _, "approve" | "deny" | "pick"] | ["", "api", "v1", "bindings", _, "answer"])
}

/// This Mac's agent panes' processes, by pid, each with its pane: what a
/// caller mustn't descend from. Read under the hub lock, used off it.
pub fn agent_pids(core: &crate::hub::Core) -> BTreeMap<u32, String> {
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
        let name = if pane.label.is_empty() { block.clone() } else { pane.label.clone() };
        if let Some(pid) = pane.pid {
            out.insert(pid, name.clone());
        }
        for r in pane.records.values() {
            if let Some(o) = &r.owner {
                out.insert(o.pid, name.clone());
            }
        }
    }
    out
}

/// The process table, pid to parent pid, from `ps` (a second at most).
fn processes() -> anyhow::Result<BTreeMap<u32, u32>> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut child = Command::new("ps").args(["-A", "-o", "pid=,ppid="]).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    let mut out = child.stdout.take().ok_or_else(|| anyhow::anyhow!("ps gave no output"))?;
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let t = std::time::Instant::now();
    loop {
        match child.try_wait()? {
            Some(st) if st.success() => break,
            Some(st) => anyhow::bail!("ps ended {st}"),
            None if t.elapsed() < Duration::from_secs(1) => std::thread::sleep(Duration::from_millis(5)),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                anyhow::bail!("ps took more than a second");
            }
        }
    }
    Ok(table(&reader.join().unwrap_or_default()))
}

/// `ps -o pid=,ppid=`'s lines as a map; a line that doesn't read is skipped.
pub fn table(text: &str) -> BTreeMap<u32, u32> {
    text.lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            Some((w.next()?.parse().ok()?, w.next()?.parse().ok()?))
        })
        .collect()
}

/// The agent pane `pid` descends from (itself included), if any: its
/// parents walked up the table to the first process (launchd's 1).
pub fn descends(pid: u32, parents: &BTreeMap<u32, u32>, agents: &BTreeMap<u32, String>) -> Option<String> {
    let mut p = pid;
    for _ in 0..256 {
        if let Some(pane) = agents.get(&p) {
            return Some(pane.clone());
        }
        match parents.get(&p) {
            Some(&up) if up > 1 && up != p => p = up,
            _ => return None,
        }
    }
    None
}

/// The refusal, in the route's own shape: the owner API's `{"error":
/// ApiError}` for `/api/v1/*`, the legacy `{"error": text, "code"}` else.
fn refuse(path: &str, message: &str) -> Response {
    if path.starts_with("/api/v1/") {
        let e = crate::control::accept::api_error(crate::execution::codes::ErrorCode::Forbidden, message);
        return (StatusCode::FORBIDDEN, Json(json!({ "error": e }))).into_response();
    }
    (StatusCode::FORBIDDEN, Json(json!({ "error": message.trim_end_matches('.'), "code": "forbidden" }))).into_response()
}

/// The words for an agent's answer.
pub const AGENT_ANSWER: &str = "An agent can't answer a permission prompt; you do.";

/// The middleware on every listener: a prompt's answer from a process on
/// the socket that descends from an agent pane's is refused; one whose
/// process can't be told is refused too. Anything else, and every request
/// on the tailnet and loopback listeners (no peer to read), passes.
pub async fn no_agent_answers(State(shared): State<Shared>, req: Request, next: Next) -> Response {
    if !answers_a_prompt(req.method(), req.uri().path()) {
        return next.run(req).await;
    }
    let path = req.uri().path().to_string();
    let on_socket = req.extensions().get::<OnSocket>().is_some();
    let Some(ConnectInfo(peer)) = req.extensions().get::<ConnectInfo<Peer>>().copied() else {
        if on_socket {
            return refuse(&path, "Wheelhouse can't tell which process is asking on its socket, so it doesn't take this answer from it: answer in the app.");
        }
        // The tailnet and loopback listeners can't tell which process is
        // calling: they stay as they are (see the module's notes).
        return next.run(req).await;
    };
    let Some(pid) = peer.pid.and_then(|p| u32::try_from(p).ok()) else {
        return refuse(&path, "Wheelhouse can't tell which process is asking on its socket, so it doesn't take this answer from it: answer in the app.");
    };
    let agents = agent_pids(&shared.lock());
    let found = tokio::task::spawn_blocking(move || processes().map(|t| descends(pid, &t, &agents))).await;
    match found {
        Ok(Ok(None)) => next.run(req).await,
        Ok(Ok(Some(pane))) => {
            say!("prompts: refused an answer from process {pid}, which runs under {pane}'s agent");
            refuse(&path, AGENT_ANSWER)
        }
        Ok(Err(e)) => {
            say!("prompts: couldn't read the processes to check who answers: {e:#}");
            refuse(&path, "Wheelhouse couldn't tell whether an agent is asking, so it doesn't take this answer: try again, or answer in the app.")
        }
        Err(e) => {
            say!("prompts: the check of who answers stopped: {e}");
            refuse(&path, "Wheelhouse couldn't tell whether an agent is asking, so it doesn't take this answer: try again, or answer in the app.")
        }
    }
}

#[cfg(test)]
mod tests;
