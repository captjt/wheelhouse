//! Panes for the agents Wheelhouse runs itself (Review's, Build's): opened
//! in their own session on the spawn runtime (a tab per PR or task), handed
//! their prompt once the agent is ready, and closed when the work is done.
//! A pane already open is driven by its own runtime, whatever the setting
//! says now. (What rex-agent did for rex-reviewer.)

use anyhow::{Result, anyhow, bail};
use std::time::{Duration, Instant};

use super::session_name;
use crate::hub::Shared;
use crate::runtime;
pub use crate::runtime::{Created, Place};

/// The review session's id, if it's open.
pub fn session(shared: &Shared) -> Option<String> {
    session_named(shared, &session_name())
}

/// The id of the session labelled `name` on the spawn runtime, if it's open.
pub fn session_named(shared: &Shared, name: &str) -> Option<String> {
    let kind = runtime::spawn_kind();
    let core = shared.lock();
    // This Mac's server's: a Rex host running Wheelhouse has sessions of its own by these names.
    core.mirror.sessions.values().find(|s| s.runtime == kind && s.label == name && s.host.is_none()).map(|s| s.session_id.clone())
}

/// A pane's root state and when it last changed, or `None` if it's gone.
pub fn state(shared: &Shared, block: &str) -> Option<(String, Option<String>)> {
    let core = shared.lock();
    let p = core.mirror.panes.get(block)?;
    Some(match p.root() {
        Some(r) => (r.state.clone(), r.updated_at.clone()),
        None => ("unknown".into(), None),
    })
}

/// The block of the pane labelled `label` in `session` (or the review session).
pub fn find(shared: &Shared, session: Option<&str>, label: &str) -> Option<String> {
    find_in(shared, session, &session_name(), label)
}

/// The block labelled `label` in `session`, or else in any local session named
/// `name` (checking the spawn runtime first, then any other runtime so panes
/// opened before a runtime switch are still found).
pub fn find_in(shared: &Shared, session: Option<&str>, name: &str, label: &str) -> Option<String> {
    let core = shared.lock();
    if let Some(sid) = session {
        return core.mirror.panes.values().find(|p| p.session_id == sid && p.label == label).map(|p| p.block_id.clone());
    }
    let kind = runtime::spawn_kind();
    let find_in_session = |sid: &str| core.mirror.panes.values().find(|p| p.session_id == sid && p.label == label).map(|p| p.block_id.clone());
    if let Some(s) = core.mirror.sessions.values().find(|s| s.runtime == kind && s.label == name && s.host.is_none())
        && let Some(b) = find_in_session(&s.session_id)
    {
        return Some(b);
    }
    core.mirror.sessions.values().filter(|s| s.runtime != kind && s.label == name && s.host.is_none()).find_map(|s| find_in_session(&s.session_id))
}

/// Open `argv` in a pane labelled `label`, in the review session (made
/// with this pane if it isn't open).
pub async fn open(shared: &Shared, label: &str, cwd: &str, argv: &[String], place: Place<'_>) -> Result<Created> {
    open_in(shared, &session_name(), label, cwd, argv, place).await
}

/// Open a pane in the session named `name` on the spawn runtime (made with
/// it if it isn't open).
pub async fn open_in(shared: &Shared, name: &str, label: &str, cwd: &str, argv: &[String], place: Place<'_>) -> Result<Created> {
    let rt = runtime::spawn_kind().get();
    let session = session_named(shared, name);
    let fresh = session.is_none();
    let c = rt.open(session.as_deref(), name, label, cwd, argv, place, None).await?;
    if fresh {
        // Wait for the mirror to see the new session, so the next pane
        // goes in it.
        let t = Instant::now();
        while session_named(shared, name).is_none() && t.elapsed() < Duration::from_secs(10) {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    Ok(c)
}

/// How long `blocked` must hold before a starting agent counts as waiting
/// on a prompt. Antigravity reads as blocked ("Sign in required") for a
/// moment at every start, before its prompt draws; a real question (trust
/// this folder?) stays.
pub const BLOCKED_HOLD: Duration = Duration::from_secs(5);

/// Whether a starting agent has settled, from the states read so far.
/// `blocked` counts only once it has held for `BLOCKED_HOLD`.
#[derive(Default)]
struct Settle {
    blocked_since: Option<Instant>,
}

impl Settle {
    fn observe(&mut self, s: &str, now: Instant) -> Option<String> {
        match s {
            "idle" | "done" | "error" => Some(s.to_string()),
            "blocked" => {
                let since = *self.blocked_since.get_or_insert(now);
                (now.duration_since(since) >= BLOCKED_HOLD).then(|| s.to_string())
            }
            _ => {
                self.blocked_since = None;
                None
            }
        }
    }
}

/// Wait until the agent in `block` settles (idle, done, error, or blocked
/// for `BLOCKED_HOLD`).
pub async fn settled(shared: &Shared, block: &str, timeout: Duration) -> Result<String> {
    let t = Instant::now();
    let mut seen = false;
    let mut settle = Settle::default();
    loop {
        match state(shared, block) {
            Some((s, _)) => {
                seen = true;
                if let Some(s) = settle.observe(&s, Instant::now()) {
                    return Ok(s);
                }
            }
            None if seen => bail!("the pane closed"),
            None => {}
        }
        if t.elapsed() > timeout {
            // Still blocked at the end: a prompt, however briefly it held.
            if settle.blocked_since.is_some() {
                return Ok("blocked".into());
            }
            bail!("it didn't settle within {}s", timeout.as_secs());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Hand the agent its prompt: wait until it isn't busy, paste, then Enter.
/// Agents report idle at start and then go busy while their hooks run, so
/// a busy agent is tried again, up to eight times.
pub async fn deliver(shared: &Shared, session: &str, block: &str, prompt: &str) -> Result<()> {
    let rt = runtime::for_id(block);
    for _ in 0..8 {
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(60) {
            match state(shared, block) {
                None => bail!("the pane closed"),
                Some((s, _)) if s == "working" => tokio::time::sleep(Duration::from_millis(500)).await,
                Some(_) => break,
            }
        }
        // A moment's blocked (Antigravity's start) is waited out; one that
        // holds is a prompt of its own.
        let mut settle = Settle::default();
        let mut now = state(shared, block).map(|s| s.0);
        while now.as_deref() == Some("blocked") && settle.observe("blocked", Instant::now()).is_none() {
            tokio::time::sleep(Duration::from_millis(500)).await;
            now = state(shared, block).map(|s| s.0);
        }
        match now {
            None => bail!("the pane closed"),
            Some(s) if s == "blocked" => bail!("it's waiting on a prompt of its own"),
            Some(s) if s == "working" => {
                tokio::time::sleep(Duration::from_secs(3)).await;
                continue;
            }
            Some(_) => {}
        }
        if !shared.lock().mirror.connected_for(block) {
            bail!("Wheelhouse can't see {} right now", runtime::of(block).title());
        }
        // A task goes to an agent just started, which may not have said
        // it's idle yet: no live check, but one text at a time.
        rt.submit_checked(session, block, prompt, false).await?;
        return Ok(());
    }
    Err(anyhow!("it stayed busy and never took its task"))
}

/// An Antigravity agent's conversation, once it has its first prompt: its
/// hook names it, or its own files do (with the hooks off). An interactive
/// agy starts the conversation only then, so this runs after `deliver`.
pub async fn agy_session(shared: &Shared, block: &str, cwd: &std::path::Path, since: i64) -> Option<String> {
    for _ in 0..30 {
        let hooked = shared.lock().agents.by_block.get(block).and_then(|t| t.session.clone());
        if let Some(s) = hooked.or_else(|| super::agentcli::agy_conversation(cwd, since)) {
            return Some(s);
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    None
}

pub async fn close(session: &str, block: &str) {
    if let Err(e) = runtime::for_id(block).close(session, block).await {
        say!("review: closing {block}: {e:#}");
    }
}

/// The last lines of a pane, to say why an agent didn't start.
pub async fn tail(session: &str, block: &str) -> String {
    runtime::for_id(block).capture(session, block, 15).await.unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mirror::{Pane, Session};

    #[test]
    fn a_moments_blocked_is_not_a_prompt() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        // Antigravity at start: blocked ("Sign in required"), then idle.
        let mut s = Settle::default();
        assert_eq!(s.observe("blocked", at(0)), None);
        assert_eq!(s.observe("blocked", at(500)), None);
        assert_eq!(s.observe("idle", at(1000)).as_deref(), Some("idle"));

        // A trust question stays: blocked once it has held.
        let mut s = Settle::default();
        assert_eq!(s.observe("blocked", at(0)), None);
        assert_eq!(s.observe("blocked", at(4999)), None);
        assert_eq!(s.observe("blocked", at(5000)).as_deref(), Some("blocked"));

        // Working in between starts the hold over.
        let mut s = Settle::default();
        assert_eq!(s.observe("blocked", at(0)), None);
        assert_eq!(s.observe("working", at(4000)), None);
        assert_eq!(s.observe("blocked", at(6000)), None);
        assert_eq!(s.observe("blocked", at(10_999)), None);
        assert_eq!(s.observe("blocked", at(11_000)).as_deref(), Some("blocked"));

        // Done and error settle at once, as before.
        assert_eq!(Settle::default().observe("done", at(0)).as_deref(), Some("done"));
        assert_eq!(Settle::default().observe("error", at(0)).as_deref(), Some("error"));
        assert_eq!(Settle::default().observe("starting", at(0)), None);
    }

    #[test]
    fn find_in_finds_panes_across_runtimes() {
        let mut core = crate::hub::test_core();
        core.mirror.sessions.insert(
            "herdr:space:wheelhouse-builds".into(),
            Session {
                runtime: runtime::Kind::Herdr,
                session_id: "herdr:space:wheelhouse-builds".into(),
                label: "wheelhouse-builds".into(),
                windows: vec![],
                host: None,
                coverage: crate::mirror::Coverage::Complete,
            },
        );
        let mut hp = Pane::new("herdr:space:wheelhouse-builds", "herdr:t7");
        hp.label = "d-12".into();
        core.mirror.panes.insert("herdr:t7".into(), hp);

        core.mirror.sessions.insert(
            "session:builds".into(),
            Session {
                runtime: runtime::Kind::Rex,
                session_id: "session:builds".into(),
                label: "wheelhouse-builds".into(),
                windows: vec![],
                host: None,
                coverage: crate::mirror::Coverage::Complete,
            },
        );
        let mut rp = Pane::new("session:builds", "block:d-13");
        rp.label = "d-13".into();
        core.mirror.panes.insert("block:d-13".into(), rp);

        let shared = Shared::new(core);
        assert_eq!(find_in(&shared, None, "wheelhouse-builds", "d-12").as_deref(), Some("herdr:t7"));
        assert_eq!(find_in(&shared, None, "wheelhouse-builds", "d-13").as_deref(), Some("block:d-13"));
    }
}
