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

/// Wait until the agent in `block` settles (idle, done, blocked or error).
pub async fn settled(shared: &Shared, block: &str, timeout: Duration) -> Result<String> {
    let t = Instant::now();
    let mut seen = false;
    loop {
        match state(shared, block) {
            Some((s, _)) => {
                seen = true;
                if matches!(s.as_str(), "idle" | "done" | "blocked" | "error") {
                    return Ok(s);
                }
            }
            None if seen => bail!("the pane closed"),
            None => {}
        }
        if t.elapsed() > timeout {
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
        match state(shared, block).map(|s| s.0) {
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
    fn find_in_finds_panes_across_runtimes() {
        let mut core = crate::hub::test_core();
        core.mirror.sessions.insert(
            "herdr:space:wheelhouse-builds".into(),
            Session { runtime: runtime::Kind::Herdr, session_id: "herdr:space:wheelhouse-builds".into(), label: "wheelhouse-builds".into(), windows: vec![], host: None },
        );
        let mut hp = Pane::new("herdr:space:wheelhouse-builds", "herdr:t7");
        hp.label = "d-12".into();
        core.mirror.panes.insert("herdr:t7".into(), hp);

        core.mirror.sessions.insert(
            "session:builds".into(),
            Session { runtime: runtime::Kind::Rex, session_id: "session:builds".into(), label: "wheelhouse-builds".into(), windows: vec![], host: None },
        );
        let mut rp = Pane::new("session:builds", "block:d-13");
        rp.label = "d-13".into();
        core.mirror.panes.insert("block:d-13".into(), rp);

        let shared = Shared::new(core);
        assert_eq!(find_in(&shared, None, "wheelhouse-builds", "d-12").as_deref(), Some("herdr:t7"));
        assert_eq!(find_in(&shared, None, "wheelhouse-builds", "d-13").as_deref(), Some("block:d-13"));
    }
}
