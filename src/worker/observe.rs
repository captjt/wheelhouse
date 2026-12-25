//! What the worker sees of its Rex: `Observe`, over
//! the hub's mirror, which the hub's own Rex follower keeps current. The
//! embedded worker never starts a second follower, and it sees only the
//! local Rex server's panes: never a Rex host's, never a Herdr terminal.

use std::sync::{Arc, OnceLock};

use crate::hub::Shared;
use crate::mirror::{Coverage, Record};
use crate::runtime::Kind;

/// One pane of the local Rex, as last read.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PaneView {
    pub block: String,
    pub session: String,
    pub session_label: String,
    pub window: Option<String>,
    pub label: String,
    pub cwd: Option<String>,
    /// The foreground process's name and pid.
    pub process: Option<String>,
    pub pid: Option<u32>,
    pub records: Vec<Record>,
    /// Whether this pane, its session and the server were read in full.
    pub current: bool,
}

impl PaneView {
    /// The wrapper's status record for `correlation`: `app: "wh"`,
    /// its title the correlation.
    pub fn wrapper_record(&self, correlation: &str) -> Option<&Record> {
        self.records.iter().find(|r| r.is_wrapper() && r.title.as_deref() == Some(correlation))
    }

    /// Whether an agent runs here, as the tracker judges one
    /// (`mirror::Pane::is_agent`): a status record that isn't a wrapper's,
    /// or an agent's process in front.
    pub fn is_agent(&self) -> bool {
        self.records.iter().any(|r| !r.is_wrapper()) || matches!(self.process.as_deref(), Some("claude" | "codex" | "agy" | "pi"))
    }

    /// Whether the foreground process is `name` with `pid`: a wrapper's
    /// liveness, judged by its process, never by a status record.
    pub fn runs(&self, name: &str, pid: u32) -> bool {
        self.pid == Some(pid) && self.process.as_deref() == Some(name)
    }
}

/// What the mirror shows of one pane.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum Seen {
    Here(PaneView),
    /// Shown gone: closed, or missing from a full read of its server.
    Gone,
    /// Neither: the server isn't followed now, or the read that would say failed.
    Unknown,
}

pub trait Observe: Send + Sync {
    /// How much of the local Rex server the mirror covers now (M0).
    fn coverage(&self) -> Coverage;
    /// Whether the hub's follower is connected to the local Rex now.
    fn connected(&self) -> bool;
    fn pane(&self, block: &str) -> Seen;
    /// Every pane of the local Rex.
    fn panes(&self) -> Vec<PaneView>;
    /// The id of the local Rex's session with this label, as last read.
    fn session_id(&self, _label: &str) -> Option<String> {
        None
    }
}

/// The hub's mirror, read under its lock, briefly: never while the
/// worker holds its journal.
pub struct MirrorObserve(pub Shared);

fn local_rex(p: &crate::mirror::Pane) -> bool {
    p.runtime == Kind::Rex && p.host.is_none()
}

fn view(m: &crate::mirror::Mirror, p: &crate::mirror::Pane) -> PaneView {
    PaneView {
        block: p.block_id.clone(),
        session: p.session_id.clone(),
        session_label: m.session_label(&p.session_id).to_string(),
        window: p.window_id.clone(),
        label: p.label.clone(),
        cwd: p.cwd.clone(),
        process: p.process.clone(),
        pid: p.pid,
        records: p.records.values().cloned().collect(),
        current: m.current(&p.block_id),
    }
}

impl Observe for MirrorObserve {
    fn coverage(&self) -> Coverage {
        self.0.lock().mirror.coverage_on(Kind::Rex, None)
    }

    fn connected(&self) -> bool {
        self.0.lock().mirror.link(Kind::Rex).connected
    }

    fn pane(&self, block: &str) -> Seen {
        let core = self.0.lock();
        let m = &core.mirror;
        match m.panes.get(block) {
            Some(p) if local_rex(p) => Seen::Here(view(m, p)),
            Some(_) => Seen::Unknown,
            None if m.gone.contains(block) => Seen::Gone,
            None if m.link(Kind::Rex).connected && m.layout_read_on(Kind::Rex, None) && crate::runtime::rex::host_of(block).is_none() => Seen::Gone,
            None => Seen::Unknown,
        }
    }

    fn panes(&self) -> Vec<PaneView> {
        let core = self.0.lock();
        let m = &core.mirror;
        m.panes.values().filter(|p| local_rex(p)).map(|p| view(m, p)).collect()
    }

    fn session_id(&self, label: &str) -> Option<String> {
        let core = self.0.lock();
        core.mirror.sessions.values().find(|s| s.runtime == Kind::Rex && s.host.is_none() && s.label == label).map(|s| s.session_id.clone())
    }
}

/// Standalone local Rex mirror for `wh worker serve` (no `hub::Core` or
/// `wheelhouse.db`). Fed directly by `runtime::rex::follow_mirror`.
pub struct StandaloneMirrorObserve(pub Arc<std::sync::Mutex<crate::mirror::Mirror>>);

impl Observe for StandaloneMirrorObserve {
    fn coverage(&self) -> Coverage {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).coverage_on(Kind::Rex, None)
    }

    fn connected(&self) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).link(Kind::Rex).connected
    }

    fn pane(&self, block: &str) -> Seen {
        let m = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match m.panes.get(block) {
            Some(p) if local_rex(p) => Seen::Here(view(&m, p)),
            Some(_) => Seen::Unknown,
            None if m.gone.contains(block) => Seen::Gone,
            None if m.link(Kind::Rex).connected && m.layout_read_on(Kind::Rex, None) && crate::runtime::rex::host_of(block).is_none() => Seen::Gone,
            None => Seen::Unknown,
        }
    }

    fn panes(&self) -> Vec<PaneView> {
        let m = self.0.lock().unwrap_or_else(|e| e.into_inner());
        m.panes.values().filter(|p| local_rex(p)).map(|p| view(&m, p)).collect()
    }

    fn session_id(&self, label: &str) -> Option<String> {
        let m = self.0.lock().unwrap_or_else(|e| e.into_inner());
        m.sessions.values().find(|s| s.runtime == Kind::Rex && s.host.is_none() && s.label == label).map(|s| s.session_id.clone())
    }
}

/// An `Observe` installed after the worker boots: `worker::boot` runs
/// before the hub's `Shared` exists. Until then it sees nothing, and
/// says so: coverage failed, every pane unknown.
#[derive(Default)]
pub struct Later(OnceLock<Arc<dyn Observe>>);

impl Later {
    pub fn set(&self, o: Arc<dyn Observe>) {
        let _ = self.0.set(o);
    }
}

impl Observe for Later {
    fn coverage(&self) -> Coverage {
        self.0.get().map_or(Coverage::Failed, |o| o.coverage())
    }

    fn connected(&self) -> bool {
        self.0.get().is_some_and(|o| o.connected())
    }

    fn pane(&self, block: &str) -> Seen {
        self.0.get().map_or(Seen::Unknown, |o| o.pane(block))
    }

    fn panes(&self) -> Vec<PaneView> {
        self.0.get().map(|o| o.panes()).unwrap_or_default()
    }

    fn session_id(&self, label: &str) -> Option<String> {
        self.0.get().and_then(|o| o.session_id(label))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_mirror_shows_local_rex_panes_with_their_process() {
        let shared = Shared::new(crate::hub::test_core());
        {
            let mut core = shared.lock();
            let m = &mut core.mirror;
            m.set_link(Kind::Rex, true, None, true);
            m.sessions.insert(
                "session:obs".into(),
                crate::mirror::Session {
                    runtime: Kind::Rex,
                    session_id: "session:obs".into(),
                    label: "wheelhouse".into(),
                    windows: vec![],
                    host: None,
                    coverage: Coverage::Complete,
                },
            );
            let rec = Record { id: "wh".into(), state: "working".into(), app: Some("wh".into()), title: Some("c0ffee".into()), ..Default::default() };
            m.apply_pane_status("session:obs", "block:obs-1", vec![rec], Some(&json!({ "foreground": { "name": "wh", "pid": 41 } })), None);
            m.settle_coverage(Kind::Rex, None, true);
        }
        let o = MirrorObserve(shared.clone());
        assert_eq!(o.coverage(), Coverage::Complete);
        let Seen::Here(p) = o.pane("block:obs-1") else { panic!("the pane is here") };
        assert!(p.runs("wh", 41) && !p.runs("wh", 42) && !p.runs("zsh", 41));
        assert!(p.wrapper_record("c0ffee").is_some() && p.wrapper_record("other").is_none());
        assert_eq!(p.session_label, "wheelhouse");
        assert_eq!(o.pane("block:obs-missing"), Seen::Gone, "missing from a full read");
        shared.lock().mirror.set_link(Kind::Rex, false, None, true);
        assert_eq!(o.pane("block:obs-missing"), Seen::Unknown, "not followed: unknown");
        let later = Later::default();
        assert_eq!((later.coverage(), later.pane("block:obs-1")), (Coverage::Failed, Seen::Unknown));
        later.set(Arc::new(MirrorObserve(shared)));
        assert!(matches!(later.pane("block:obs-1"), Seen::Here(_)));
    }
}
