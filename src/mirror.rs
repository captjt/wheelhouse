//! A live picture of Rex: its sessions, windows (tabs), panes, and every
//! pane's program status records (OSC 7501). Its follower keeps it current
//! (src/runtime/rex.rs). Ported from rex-inbox.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

use crate::runtime::Kind;

/// The creator Rex gives terminal blocks. Other runtimes' panes are all terminals.
pub const TERMINAL: &str = "com.superlogical.terminal";

/// How much of a runtime's server, session or pane its follower's last read
/// covered. What a read missed isn't taken as gone: it's kept
/// as last read, stale, until a read lands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Coverage {
    /// Read in full.
    Complete,
    /// Read in part: a server some of whose sessions or panes couldn't be
    /// read, or a pane known only from its events so far.
    Partial,
    /// Not read: a server whose session list couldn't be, a session whose
    /// layout couldn't be, a pane whose status couldn't be. What the mirror
    /// holds of it is from before.
    Failed,
}

impl Coverage {
    pub fn is_complete(&self) -> bool {
        *self == Coverage::Complete
    }
}

/// What the mirror shows of a tracked agent's pane, for its docket
/// (evidence outranks liveness). Only `Gone` starts the grace before its
/// docket lets it go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seen {
    /// Its pane is here, running an agent, as last read.
    Agent,
    /// Shown gone: its pane closed, or a full read of it, its session or its
    /// server found no agent there.
    Gone,
    /// Neither is shown: its runtime isn't followed now, or the read that
    /// would say couldn't be made.
    Unknown,
}

/// One program status record, as Rex reports it (other runtimes' status is
/// made into one).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Record {
    /// Empty for the root record.
    #[serde(default)]
    pub id: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub msg: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// The pane's foreground process when the report arrived, as Rex keeps
    /// it (`owner {pid, name}`): what a wrapper's record is checked against.
    /// Absent when Rex couldn't tell.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "lenient_owner")]
    pub owner: Option<Owner>,
}

/// An `owner` that doesn't read is no owner: the record itself is kept.
/// A reader that skipped the whole record would lose an agent's status.
fn lenient_owner<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Owner>, D::Error> {
    let v = Option::<Value>::deserialize(d)?;
    Ok(v.and_then(|v| serde_json::from_value(v).ok()))
}

/// The process that made a status report: Rex's `ReportingProcess`. Compare
/// the name as well as the pid, since the system reuses pids.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Owner {
    pub pid: u32,
    #[serde(default)]
    pub name: String,
}

/// The app a Wheelhouse wrapper reports as while it waits to start an
/// agent (`wh __activate`). Never an agent's.
pub const WRAPPER_APP: &str = "wh";

impl Record {
    pub fn is_root(&self) -> bool {
        self.id.is_empty()
    }

    /// Whether a Wheelhouse wrapper made this record.
    pub fn is_wrapper(&self) -> bool {
        self.effective_app.as_deref().or(self.app.as_deref()) == Some(WRAPPER_APP)
    }
}

/// How urgent a state is, for picking a pane's headline state.
pub fn urgency(state: &str) -> u8 {
    match state {
        "blocked" => 5,
        "error" => 4,
        "working" => 3,
        "done" => 2,
        "idle" => 1,
        _ => 0,
    }
}

/// Wheelhouse's one name for an app Rex may report under another: Rex's
/// own status for the Antigravity CLI says `antigravity`, its binary is `agy`.
pub fn canonical_app(app: &str) -> &str {
    match app {
        "antigravity" => "agy",
        other => other,
    }
}

/// Agents Wheelhouse tracks.
pub fn is_agent_app(app: &str) -> bool {
    matches!(app, "claude-code" | "codex" | "agy" | "pi")
}

pub fn app_name(app: &str) -> &str {
    match app {
        "claude-code" => "Claude Code",
        "codex" => "Codex",
        "agy" | "antigravity" => "Antigravity",
        "pi" => "Pi",
        other => other,
    }
}

/// Screen-derived prompt metadata for a blocked permission prompt (Codex's
/// wordless summary and/or Antigravity's numbered options), keyed by
/// `(record_id, updated_at)`. For Codex, `summary == Some(s)` means the
/// captured screen showed a verified approval or trust overlay; `summary == None`
/// means it was checked and rejected (fail closed). For Antigravity, `options`
/// holds the verified `1..=N` choices read off the screen (empty for unnumbered
/// trust dialogs or unrecognized overlays).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptScreen {
    pub record_id: String,
    pub updated_at: Option<String>,
    pub summary: Option<String>,
    pub options: Vec<crate::approve::PromptOption>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Pane {
    pub runtime: Kind,
    /// The machine it runs on, `None` for this Mac: a Rex host's label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub session_id: String,
    pub block_id: String,
    pub window_id: Option<String>,
    pub label: String,
    pub creator: String,
    /// What the program reported (OSC 7), else the foreground process's.
    pub cwd: Option<String>,
    #[serde(skip)]
    reported_cwd: Option<String>,
    #[serde(skip)]
    process_cwd: Option<String>,
    /// The foreground process's name, such as `claude` or `zsh`.
    pub process: Option<String>,
    /// The foreground process's id, when Rex gave it: with `process`, what
    /// tells a live wrapper from another program.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub records: BTreeMap<String, Record>,
    /// Screen-derived prompt summary for a wordless Codex permission prompt.
    #[serde(skip)]
    pub prompt_screen: Option<PromptScreen>,
    /// How much of it was read: `failed` when its status couldn't be (its
    /// records are from before), `partial` when it's known only from its
    /// events so far.
    #[serde(skip_serializing_if = "Coverage::is_complete")]
    pub coverage: Coverage,
}

impl Pane {
    pub fn new(session_id: &str, block_id: &str) -> Self {
        let runtime = crate::runtime::of(block_id);
        let host = crate::runtime::rex::host_of(block_id).or_else(|| crate::runtime::rex::host_of(session_id));
        Pane {
            runtime,
            host,
            session_id: session_id.to_string(),
            block_id: block_id.to_string(),
            window_id: None,
            label: String::new(),
            creator: TERMINAL.to_string(),
            cwd: None,
            reported_cwd: None,
            process_cwd: None,
            process: None,
            pid: None,
            records: BTreeMap::new(),
            prompt_screen: None,
            coverage: Coverage::Complete,
        }
    }

    fn refresh_cwd(&mut self) {
        self.cwd = self.reported_cwd.clone().or_else(|| self.process_cwd.clone());
    }

    /// The folder the program reported (OSC 7), as a `file://` URL or a path.
    pub fn set_reported_cwd(&mut self, pwd: Option<&str>) {
        self.reported_cwd = pwd.filter(|s| !s.is_empty()).map(path_of);
        self.refresh_cwd();
    }

    /// The foreground process, from a `{name, cwd}` object; null leaves it.
    pub fn set_foreground(&mut self, fg: &Value) {
        set_process(self, fg);
    }

    pub fn root(&self) -> Option<&Record> {
        self.records.get("")
    }

    /// The agent or program that reports status here, such as `claude-code`.
    /// Before an agent reports anything, the program running says which. A
    /// Wheelhouse wrapper's record (`app: "wh"`) is never taken for the
    /// pane's app, so a wrapper waiting to start an agent isn't an agent,
    /// and one whose record outlived its exec doesn't hide the agent.
    pub fn app(&self) -> Option<&str> {
        fn app(r: &Record) -> Option<&str> {
            r.effective_app.as_deref().or(r.app.as_deref()).filter(|_| !r.is_wrapper())
        }
        self.root().and_then(app).or_else(|| self.records.values().find_map(app)).map(canonical_app).or(match self.process.as_deref() {
            Some("claude") => Some("claude-code"),
            Some("codex") => Some("codex"),
            Some("agy") => Some("agy"),
            Some("pi") => Some("pi"),
            _ => None,
        })
    }

    /// The most urgent record, or `None` with no records.
    pub fn headline(&self) -> Option<&Record> {
        self.records.values().max_by_key(|r| (urgency(&r.state), r.is_root()))
    }

    pub fn is_agent(&self) -> bool {
        self.app().is_some_and(is_agent_app)
    }

    /// Effective prompt text for `r`: Rex's own non-wordless `r.msg`, or the
    /// matching screen-derived summary for a wordless Codex permission prompt.
    pub fn prompt_msg(&self, r: &Record) -> Option<String> {
        if !crate::approve::wordless(r.msg.as_deref()) {
            return r.msg.clone();
        }
        self.prompt_screen.as_ref().filter(|ps| ps.record_id == r.id && ps.updated_at == r.updated_at).and_then(|ps| ps.summary.clone())
    }

    /// Screen-derived numbered permission options for `r` (e.g. Antigravity's
    /// `1..=N` choices), when cached for `(r.id, r.updated_at)`.
    pub fn prompt_options(&self, r: &Record) -> Vec<crate::approve::PromptOption> {
        self.prompt_screen.as_ref().filter(|ps| ps.record_id == r.id && ps.updated_at == r.updated_at).map(|ps| ps.options.clone()).unwrap_or_default()
    }

    /// Whether a Codex permission prompt on `r` is currently answerable:
    /// startup non-approval records (`startup/hooks`, `startup/update`) fail
    /// closed, and wordless Codex prompts require a verified screen-derived
    /// summary before offering Approve/Deny.
    pub fn codex_prompt_answerable(&self, r: &Record) -> bool {
        if self.app() != Some("codex") {
            return true;
        }
        if crate::approve::codex_non_approval_record(&r.id) {
            return false;
        }
        if crate::approve::wordless(r.msg.as_deref()) {
            return self.prompt_msg(r).is_some();
        }
        true
    }

    /// If this pane is waiting on a permission prompt that benefits from
    /// screen capture — a wordless Codex permission prompt (for its summary)
    /// or an Antigravity permission prompt (for its numbered options) — and
    /// hasn't been checked yet for `(record_id, updated_at)`, return
    /// `(app, session_id, block_id, record_id, updated_at)`.
    pub fn needs_prompt_screen(&self) -> Option<(String, String, String, String, Option<String>)> {
        let app = self.app()?;
        let h = self.headline()?;
        if h.state != "blocked" || h.kind.as_deref() != Some("permission") {
            return None;
        }
        let wanted = match app {
            "codex" => crate::approve::wordless(h.msg.as_deref()) && !crate::approve::codex_non_approval_record(&h.id),
            "agy" => crate::approve::plain(h.msg.as_deref()),
            _ => false,
        };
        if !wanted {
            return None;
        }
        if self.prompt_screen.as_ref().is_some_and(|ps| ps.record_id == h.id && ps.updated_at == h.updated_at) {
            return None;
        }
        Some((app.to_string(), self.session_id.clone(), self.block_id.clone(), h.id.clone(), h.updated_at.clone()))
    }

    /// Codex-only helper preserved for existing tests.
    #[cfg(test)]
    pub fn needs_codex_prompt_screen(&self) -> Option<(String, String, String, Option<String>)> {
        let (app, session, block, record_id, updated_at) = self.needs_prompt_screen()?;
        (app == "codex").then_some((session, block, record_id, updated_at))
    }

    /// Drop any cached `prompt_screen` that no longer matches the current
    /// blocked permission headline.
    pub fn prune_prompt_screen(&mut self) {
        let keep = self.prompt_screen.as_ref().is_some_and(|ps| {
            self.headline().is_some_and(|h| h.state == "blocked" && h.kind.as_deref() == Some("permission") && h.id == ps.record_id && h.updated_at == ps.updated_at)
        });
        if !keep {
            self.prompt_screen = None;
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Window {
    pub window_id: String,
    pub label: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Session {
    pub runtime: Kind,
    pub session_id: String,
    pub label: String,
    pub windows: Vec<Window>,
    /// The Rex host it's on, `None` for the local server.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// `failed` when its layout couldn't be read: its panes are as last
    /// read, and one it has now may be missing.
    #[serde(skip_serializing_if = "Coverage::is_complete")]
    pub coverage: Coverage,
}

/// What a session snapshot holds, fetched outside the hub's lock.
#[derive(Debug)]
pub struct SessionSnapshot {
    pub session: Session,
    /// `(block_id, label, creator, window_id)`.
    pub blocks: Vec<(String, String, String, Option<String>)>,
}

/// What an event changed, so the hub knows what to recompute.
#[derive(Debug, Default)]
pub struct Changes {
    /// Panes whose records changed (or that closed).
    pub panes: BTreeSet<String>,
    /// Sessions whose layout or labels need fetching again.
    pub resync: BTreeSet<String>,
    /// The session list changed.
    pub resync_all: bool,
}

/// Whether the hub is following a runtime now, and why not.
#[derive(Clone, Debug, Serialize)]
pub struct Link {
    pub connected: bool,
    pub error: Option<String>,
    /// Whether the runtime is on this Mac at all. One that isn't is no
    /// error: it just isn't followed.
    pub installed: bool,
    /// How much of the server its follower's reads cover now: `failed`
    /// while it isn't followed or its session list couldn't be read.
    pub coverage: Coverage,
    /// Events from this server were missed (`EventsLost`): its session list
    /// and layouts are unread until a full re-read lands, even when no
    /// sessions are in the mirror yet.
    #[serde(skip)]
    pub events_lost: bool,
}

impl Default for Link {
    fn default() -> Self {
        Link { connected: false, error: None, installed: false, coverage: Coverage::Failed, events_lost: false }
    }
}

#[derive(Debug, Default, Serialize)]
pub struct Mirror {
    pub links: BTreeMap<Kind, Link>,
    /// Each Rex host's follower, by its label.
    pub host_links: BTreeMap<String, Link>,
    pub sessions: BTreeMap<String, Session>,
    pub panes: BTreeMap<String, Pane>,
    /// Panes shown gone: closed (Rex's `block_closed`), or missing from a
    /// full read of their session or of their server's session list. Kept
    /// while an agent's docket still tracks them (`agents::tick`).
    #[serde(skip)]
    pub gone: BTreeSet<String>,
    /// Per-server full-read generation: raised when a full read starts, and
    /// recorded in `full_read_seq` once that read lands with every layout read.
    /// A never-shown tracked pane is judged by absence
    /// only from a full read that started after its adoption.
    #[serde(skip)]
    read_seq: BTreeMap<(Kind, Option<String>), u64>,
    #[serde(skip)]
    full_read_seq: BTreeMap<(Kind, Option<String>), u64>,
}

fn s(v: &Value) -> Option<String> {
    v.as_str().map(str::to_string)
}

impl Mirror {
    pub fn link(&self, k: Kind) -> Link {
        self.links.get(&k).cloned().unwrap_or_default()
    }

    /// Note whether runtime `k` is followed. Connected, it's taken as read
    /// in full until its follower says otherwise (`settle_coverage`).
    pub fn set_link(&mut self, k: Kind, connected: bool, error: Option<String>, installed: bool) {
        self.links.insert(k, Link { connected, error, installed, coverage: if connected { Coverage::Complete } else { Coverage::Failed }, events_lost: false });
    }

    pub fn set_host_link(&mut self, host: &str, connected: bool, error: Option<String>) {
        let coverage = if connected { Coverage::Complete } else { Coverage::Failed };
        self.host_links.insert(host.to_string(), Link { connected, error, installed: true, coverage, events_lost: false });
    }

    pub fn drop_host_link(&mut self, host: &str) {
        self.host_links.remove(host);
    }

    pub fn read_seq(&self, k: Kind, server: Option<&str>) -> u64 {
        self.read_seq.get(&(k, server.map(str::to_string))).copied().unwrap_or(0)
    }

    pub fn full_read_seq(&self, k: Kind, server: Option<&str>) -> u64 {
        self.full_read_seq.get(&(k, server.map(str::to_string))).copied().unwrap_or(0)
    }

    /// Note that a full read of `(k, server)` is starting now, before any
    /// lock release, and return its generation.
    pub fn begin_full_read(&mut self, k: Kind, server: Option<&str>) -> u64 {
        let entry = self.read_seq.entry((k, server.map(str::to_string))).or_insert(0);
        *entry += 1;
        *entry
    }

    /// Note that the full read started at `started_gen` landed with every
    /// layout on `(k, server)` read.
    pub fn finish_full_read(&mut self, k: Kind, server: Option<&str>, started_gen: u64) {
        let entry = self.full_read_seq.entry((k, server.map(str::to_string))).or_insert(0);
        if started_gen > *entry {
            *entry = started_gen;
        }
    }

    pub fn events_lost_on(&self, k: Kind, server: Option<&str>) -> bool {
        let l = match server {
            Some(h) if k == Kind::Rex => self.host_links.get(h),
            _ => self.links.get(&k),
        };
        l.is_some_and(|l| l.connected && l.events_lost)
    }

    /// The link of the server the pane or session `id` is on: its
    /// runtime's, or for one on a Rex host, that host's.
    fn link_of(&self, id: &str) -> Option<&Link> {
        let k = crate::runtime::of(id);
        if k == Kind::Rex
            && let Some(h) = crate::runtime::rex::host_of(id)
        {
            return self.host_links.get(&h);
        }
        self.links.get(&k)
    }

    /// Whether the pane or session `id` is followed now: its runtime, or
    /// for one on a Rex host, that host. A mirror that lost it may be stale.
    pub fn connected_for(&self, id: &str) -> bool {
        self.link_of(id).is_some_and(|l| l.connected)
    }

    /// Whether what the mirror holds of pane `block` is current: its server
    /// followed and its session list read, and the pane and its session
    /// read when last asked. A pane as it was before a failed read is
    /// stale, for the apps to say so.
    pub fn current(&self, block: &str) -> bool {
        let Some(l) = self.link_of(block).filter(|l| l.connected) else { return false };
        let read = |p: &Pane| p.coverage != Coverage::Failed && self.sessions.get(&p.session_id).is_none_or(|s| s.coverage != Coverage::Failed);
        l.coverage != Coverage::Failed && self.panes.get(block).is_some_and(read)
    }

    /// What the mirror shows of the agent in pane `block`. A
    /// pane that isn't here, or isn't an agent's, is shown gone only by a
    /// close, or by a full read: of the pane, while its server is followed,
    /// or of every session on its server. A failed or missing read shows
    /// nothing either way.
    pub fn seen(&self, block: &str) -> Seen {
        let link = self.link_of(block).filter(|l| l.connected);
        match self.panes.get(block) {
            Some(p) if p.is_agent() => Seen::Agent,
            Some(p) => {
                let read = p.coverage == Coverage::Complete && self.sessions.get(&p.session_id).is_none_or(|s| s.coverage != Coverage::Failed);
                if link.is_some() && read { Seen::Gone } else { Seen::Unknown }
            }
            None if self.gone.contains(block) => Seen::Gone,
            None => {
                let k = crate::runtime::of(block);
                let server = if k == Kind::Rex { crate::runtime::rex::host_of(block) } else { None };
                if link.is_some() && self.layout_read_on(k, server.as_deref()) { Seen::Gone } else { Seen::Unknown }
            }
        }
    }

    /// Whether runtime `k`'s server `server` is followed with its session
    /// list and every session's layout read, so a pane missing from them
    /// all isn't there.
    pub fn layout_read_on(&self, k: Kind, server: Option<&str>) -> bool {
        let l = match server {
            Some(h) if k == Kind::Rex => self.host_links.get(h),
            _ => self.links.get(&k),
        };
        if l.is_none_or(|l| !l.connected || l.coverage == Coverage::Failed || l.events_lost) {
            return false;
        }
        !self.sessions.values().any(|s| on_server(s.runtime, s.host.as_deref(), k, server) && s.coverage == Coverage::Failed)
    }

    /// How much of runtime `k`'s server `server` the mirror covers now,
    /// `Failed` while it isn't followed.
    pub fn coverage_on(&self, k: Kind, server: Option<&str>) -> Coverage {
        let l = match server {
            Some(h) if k == Kind::Rex => self.host_links.get(h),
            _ => self.links.get(&k),
        };
        l.filter(|l| l.connected).map_or(Coverage::Failed, |l| l.coverage)
    }

    /// Note how much of runtime `k`'s server `server` its follower has
    /// read, `listed`: whether its session list was. Complete when every
    /// session and pane on it was read too. A server read in part says so
    /// in its link's error, the apps' reason for its stale panes.
    pub fn settle_coverage(&mut self, k: Kind, server: Option<&str>, listed: bool) -> Coverage {
        self.settle_coverage_list(k, server, listed, listed)
    }

    /// As [`Mirror::settle_coverage`], with `fresh_list` distinguishing a real
    /// session-list read from a session-only resync: only a real session-list
    /// read clears `events_lost`.
    pub fn settle_coverage_list(&mut self, k: Kind, server: Option<&str>, listed: bool, fresh_list: bool) -> Coverage {
        let on = |runtime: Kind, host: Option<&str>| on_server(runtime, host, k, server);
        let unread = self.sessions.values().any(|s| on(s.runtime, s.host.as_deref()) && s.coverage == Coverage::Failed)
            || self.panes.values().any(|p| on(p.runtime, p.host.as_deref()) && p.coverage == Coverage::Failed);
        let lost = !fresh_list && self.events_lost_on(k, server);
        let c = match (listed, unread || lost) {
            (false, _) => Coverage::Failed,
            (true, true) => Coverage::Partial,
            (true, false) => Coverage::Complete,
        };
        let name = match server {
            Some(h) if k == Kind::Rex => format!("{} on {h}", k.title()),
            _ => k.title().to_string(),
        };
        let l = match server {
            Some(h) if k == Kind::Rex => self.host_links.get_mut(h),
            _ => self.links.get_mut(&k),
        };
        if let Some(l) = l.filter(|l| l.connected) {
            l.coverage = c;
            if fresh_list {
                l.events_lost = false;
            }
            l.error = match (c, l.events_lost) {
                (Coverage::Complete, _) => None,
                (Coverage::Partial, true) => Some("Rex's events fell behind; reading it all again".into()),
                (Coverage::Partial, false) => Some(format!("Some panes in {name} couldn't be read; retrying")),
                (Coverage::Failed, _) => Some(format!("{name}'s sessions couldn't be listed; retrying")),
            };
        }
        c
    }

    /// Put `fresh` in place of everything this mirror holds for one of
    /// runtime `k`'s servers: a Rex host's (`server`) or the local one's,
    /// keeping the others'. The panes that came, went or changed.
    pub fn replace_on(&mut self, k: Kind, server: Option<&str>, fresh: Mirror) -> BTreeSet<String> {
        let as_json = |p: &Pane| serde_json::to_value(p).ok();
        let old: BTreeMap<String, Pane> = {
            let ids: Vec<String> = self.panes.values().filter(|p| on_server(p.runtime, p.host.as_deref(), k, server)).map(|p| p.block_id.clone()).collect();
            ids.into_iter().filter_map(|b| self.panes.remove(&b).map(|p| (b, p))).collect()
        };
        let mut changed: BTreeSet<String> = old.keys().filter(|b| !fresh.panes.contains_key(*b)).cloned().collect();
        for (b, p) in fresh.panes {
            if old.get(&b).map(as_json) != Some(as_json(&p)) {
                changed.insert(b.clone());
            }
            self.gone.remove(&b);
            self.panes.insert(b, p);
        }
        self.sessions.retain(|_, s| !on_server(s.runtime, s.host.as_deref(), k, server));
        self.sessions.extend(fresh.sessions);
        changed
    }

    pub fn session_label(&self, session_id: &str) -> &str {
        self.sessions.get(session_id).map_or("", |s| s.label.as_str())
    }

    /// Replace one session's layout, read in full, keeping the records of
    /// panes that stay. One it no longer has is shown gone; one new to it
    /// is read only in part until its status is.
    pub fn apply_session(&mut self, snap: SessionSnapshot) -> Changes {
        let mut changes = Changes::default();
        let sid = snap.session.session_id.clone();
        let keep: BTreeSet<&String> = snap.blocks.iter().map(|b| &b.0).collect();
        let gone: Vec<String> = self.panes.values().filter(|p| p.session_id == sid && !keep.contains(&p.block_id)).map(|p| p.block_id.clone()).collect();
        for b in gone {
            self.panes.remove(&b);
            self.gone.insert(b.clone());
            changes.panes.insert(b);
        }
        for (block_id, label, creator, window_id) in snap.blocks {
            self.gone.remove(&block_id);
            let p = self.panes.entry(block_id.clone()).or_insert_with(|| Pane { coverage: Coverage::Partial, ..Pane::new(&sid, &block_id) });
            let moved = p.label != label || p.window_id != window_id;
            p.label = label;
            p.creator = creator;
            p.window_id = window_id;
            if moved {
                changes.panes.insert(block_id);
            }
        }
        self.sessions.insert(sid, snap.session);
        changes
    }

    /// Drop the sessions of runtime `k`'s server `server` (`None`: the
    /// local one) that no longer exist, by its session list, read in full:
    /// their panes are shown gone.
    pub fn retain_sessions_on(&mut self, k: Kind, server: Option<&str>, live: &BTreeSet<String>) -> Changes {
        let mut changes = Changes::default();
        self.sessions.retain(|id, s| !on_server(s.runtime, s.host.as_deref(), k, server) || live.contains(id));
        let gone: Vec<String> =
            self.panes.values().filter(|p| on_server(p.runtime, p.host.as_deref(), k, server) && !live.contains(&p.session_id)).map(|p| p.block_id.clone()).collect();
        for b in gone {
            self.panes.remove(&b);
            self.gone.insert(b.clone());
            changes.panes.insert(b);
        }
        changes
    }

    /// A session of runtime `k`'s server `server` whose layout couldn't be
    /// read: its panes stay as last read, stale. One never read before is
    /// kept as a name only, so a pane missing from the mirror might be in it.
    pub fn unread_session(&mut self, k: Kind, server: Option<&str>, session_id: &str) {
        let s = self.sessions.entry(session_id.to_string()).or_insert_with(|| Session {
            runtime: k,
            session_id: session_id.to_string(),
            label: String::new(),
            windows: vec![],
            host: server.map(str::to_string),
            coverage: Coverage::Failed,
        });
        s.coverage = Coverage::Failed;
    }

    /// Set a pane's records, process and reported folder from a snapshot
    /// that read them in full.
    #[cfg(test)]
    pub fn apply_pane_status(&mut self, session_id: &str, block_id: &str, records: Vec<Record>, process: Option<&Value>, pwd: Option<&Value>) {
        self.apply_status(session_id, block_id, Some(records), process, pwd, true);
    }

    /// As `apply_pane_status`, for a read that may have failed in part
    /// (`complete` false): `None` records leave the pane's as they were, and
    /// it's marked unread until a read lands. A failed status means
    /// unknown, not absent.
    pub fn apply_status(&mut self, session_id: &str, block_id: &str, records: Option<Vec<Record>>, process: Option<&Value>, pwd: Option<&Value>, complete: bool) {
        self.gone.remove(block_id);
        let p = self.panes.entry(block_id.to_string()).or_insert_with(|| Pane::new(session_id, block_id));
        p.coverage = if complete { Coverage::Complete } else { Coverage::Failed };
        if let Some(records) = records {
            p.records = records.into_iter().map(|r| (r.id.clone(), r)).collect();
            p.prune_prompt_screen();
        }
        if let Some(fg) = process.and_then(|v| v.get("foreground")) {
            set_process(p, fg);
        }
        if let Some(path) = pwd.and_then(|v| v["pwd"].as_str()).filter(|s| !s.is_empty()) {
            p.reported_cwd = Some(path_of(path));
            p.refresh_cwd();
        }
    }
}

/// Whether something of runtime `runtime` on `host` is server `server`'s
/// of runtime `k`: Rex has a server per host, Herdr one for every machine.
fn on_server(runtime: Kind, host: Option<&str>, k: Kind, server: Option<&str>) -> bool {
    runtime == k && (k != Kind::Rex || host == server)
}

/// Runtimes whose process name hides the program they run: Pi is `node`.
const INTERPRETERS: [&str; 2] = ["node", "bun"];

/// An agent an interpreter runs, by the name it was started as: Rex says
/// `argv0`, Herdr `argv`. Only agents Wheelhouse knows this way are named,
/// so `node server.js` stays `node`.
fn launcher(fg: &Value) -> Option<String> {
    let argv0 = fg["argv0"].as_str().or_else(|| fg["argv"][0].as_str())?;
    let base = argv0.rsplit('/').next().unwrap_or(argv0);
    (base == "pi").then(|| base.to_string())
}

fn set_process(p: &mut Pane, fg: &Value) {
    if fg.is_null() {
        return;
    }
    p.process = s(&fg["name"]).map(|name| launcher(fg).filter(|_| INTERPRETERS.contains(&name.as_str())).unwrap_or(name));
    p.pid = fg["pid"].as_u64().and_then(|n| u32::try_from(n).ok());
    if let Some(cwd) = s(&fg["cwd"]) {
        p.process_cwd = Some(cwd);
        p.refresh_cwd();
    }
}

/// Shells report their folder (OSC 7) as `file://host/path`, percent-encoded.
pub fn path_of(pwd: &str) -> String {
    let Some(rest) = pwd.strip_prefix("file://") else { return pwd.to_string() };
    let path = match rest.find('/') {
        Some(i) => &rest[i..],
        None => return pwd.to_string(),
    };
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        // Two hex digits after `%`, checked as bytes: slicing the str could
        // cut a multibyte character (`100%日本`) and panic.
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
            && let Ok(b) = u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("zz"), 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod path_tests {
    #[test]
    fn a_percent_before_a_multibyte_character_isnt_a_panic() {
        assert_eq!(super::path_of("file://mac/Users/j/100%%E6%97%A5"), "/Users/j/100%日");
        assert_eq!(super::path_of("file://mac/Users/j/100%日本"), "/Users/j/100%日本");
        assert_eq!(super::path_of("file://mac/a%2"), "/a%2");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A Rex session with one pane, on a host or the local server.
    fn rex_part(sid: &str, block: &str, host: Option<&str>) -> Mirror {
        crate::runtime::rex::remember(sid, host);
        crate::runtime::rex::remember(block, host);
        let mut m = Mirror::default();
        m.sessions.insert(
            sid.into(),
            Session { runtime: Kind::Rex, session_id: sid.into(), label: "wheelhouse".into(), windows: vec![], host: host.map(str::to_string), coverage: Coverage::Complete },
        );
        m.panes.insert(block.into(), Pane::new(sid, block));
        m
    }

    #[test]
    fn each_rex_server_s_part_is_its_own() {
        let mut m = Mirror::default();
        m.replace_on(Kind::Rex, None, rex_part("session:mt-local", "block:mt-local", None));
        m.replace_on(Kind::Rex, Some("mt-studio"), rex_part("session:mt-studio", "block:mt-studio", Some("mt-studio")));
        assert_eq!(m.panes["block:mt-studio"].host.as_deref(), Some("mt-studio"));
        assert_eq!(m.panes["block:mt-local"].host, None);

        // The local server's snapshot doesn't take the host's panes away, nor the other way round.
        let changed = m.replace_on(Kind::Rex, None, rex_part("session:mt-local", "block:mt-local", None));
        assert!(changed.is_empty());
        assert!(m.panes.contains_key("block:mt-studio") && m.sessions.contains_key("session:mt-studio"));
        let gone = m.retain_sessions_on(Kind::Rex, Some("mt-studio"), &BTreeSet::new()).panes;
        assert_eq!(gone, BTreeSet::from(["block:mt-studio".to_string()]));
        assert!(m.panes.contains_key("block:mt-local") && m.sessions.contains_key("session:mt-local"), "the local server's stay");
        assert!(!m.sessions.contains_key("session:mt-studio"));
        let gone = m.retain_sessions_on(Kind::Rex, None, &BTreeSet::new()).panes;
        assert_eq!(gone, BTreeSet::from(["block:mt-local".to_string()]));
    }

    #[test]
    fn a_pane_on_a_host_is_followed_when_its_host_is() {
        let mut m = rex_part("session:mt-c", "block:mt-c", Some("mt-c-host"));
        m.set_link(Kind::Rex, true, None, true);
        assert!(!m.connected_for("block:mt-c"), "its host's follower hasn't connected");
        m.set_host_link("mt-c-host", true, None);
        assert!(m.connected_for("block:mt-c") && m.connected_for("session:mt-c"));
        m.set_link(Kind::Rex, false, None, true);
        assert!(m.connected_for("block:mt-c"), "the local server going doesn't take the host's with it");
        m.drop_host_link("mt-c-host");
        assert!(!m.connected_for("block:mt-c"));
    }

    #[test]
    fn osc7_paths() {
        assert_eq!(path_of("file://localhost/Users/j/code/acme-api"), "/Users/j/code/acme-api");
        assert_eq!(path_of("file://mac.local/Users/j/My%20Code"), "/Users/j/My Code");
        assert_eq!(path_of("/already/a/path"), "/already/a/path");
    }

    #[test]
    fn an_agent_is_one_before_it_reports() {
        let mut m = Mirror::default();
        let fg = |name: &str| json!({ "foreground": { "name": name, "cwd": "/w" } });
        m.apply_pane_status("s", "a", vec![], Some(&fg("codex")), None);
        m.apply_pane_status("s", "b", vec![], Some(&fg("zsh")), None);
        assert_eq!(m.panes["a"].app(), Some("codex"));
        assert!(m.panes["a"].is_agent());
        assert!(!m.panes["b"].is_agent());
        let r = Record { state: "idle".into(), app: Some("claude-code".into()), ..Default::default() };
        m.apply_pane_status("s", "a", vec![r], Some(&fg("codex")), None);
        assert_eq!(m.panes["a"].app(), Some("claude-code"));
        m.apply_pane_status("s", "c", vec![], Some(&fg("agy")), None);
        assert_eq!(m.panes["c"].app(), Some("agy"));
        assert!(m.panes["c"].is_agent());
        assert_eq!(app_name("agy"), "Antigravity");
        // Rex's own status for the Antigravity CLI names it `antigravity`,
        // even when a wrapper (here `wrap`) is the foreground process.
        m.apply_pane_status(
            "s",
            "d",
            vec![Record { state: "idle".into(), app: Some("antigravity".into()), effective_app: Some("antigravity".into()), ..Default::default() }],
            Some(&fg("wrap")),
            None,
        );
        assert_eq!(m.panes["d"].app(), Some("agy"));
        assert!(m.panes["d"].is_agent());
    }

    /// A Wheelhouse wrapper's status record (`app: "wh"`) is never
    /// the pane's app, before or after its exec; Rex's `owner` on a record
    /// and the foreground pid are kept.
    #[test]
    fn a_wrapper_is_never_an_agent_and_its_owner_and_pid_are_kept() {
        let mut m = Mirror::default();
        let wrapper: Record = serde_json::from_value(json!({
            "id": "wh", "state": "working", "app": "wh", "title": "c0441e1a7f3b5d9e2a4c6e8f0b2d4f6a",
            "msg": "Waiting for Wheelhouse to start this agent", "updated_at": "2026-12-12T18:04:12.000Z",
            "owner": { "pid": 48213, "name": "wh" }
        }))
        .unwrap();
        assert_eq!(wrapper.owner, Some(Owner { pid: 48213, name: "wh".into() }));
        assert!(wrapper.is_wrapper() && !wrapper.is_root());
        let fg = |name: &str, pid: u32| json!({ "foreground": { "pid": pid, "name": name, "cwd": "/w" } });
        m.apply_pane_status("s", "w", vec![wrapper.clone()], Some(&fg("wh", 48213)), None);
        let p = &m.panes["w"];
        assert_eq!((p.app(), p.is_agent()), (None, false), "a waiting wrapper isn't an agent");
        assert_eq!((p.process.as_deref(), p.pid), (Some("wh"), Some(48213)));
        // Its record left behind after the exec doesn't hide the agent.
        m.apply_pane_status("s", "w", vec![wrapper], Some(&fg("claude", 48213)), None);
        assert_eq!(m.panes["w"].app(), Some("claude-code"));
        assert!(m.panes["w"].is_agent());
        // A foreground with no pid leaves none.
        m.apply_pane_status("s", "w", vec![], Some(&json!({ "foreground": { "name": "zsh" } })), None);
        assert_eq!(m.panes["w"].pid, None);
        // A wrapper's record serializes its owner as Rex gives it.
        let r = Record { state: "working".into(), app: Some(WRAPPER_APP.into()), owner: Some(Owner { pid: 7, name: "wh".into() }), ..Default::default() };
        assert_eq!(serde_json::to_value(&r).unwrap()["owner"], json!({ "pid": 7, "name": "wh" }));
    }

    /// An `owner` that doesn't read is no owner, and the record stays.
    #[test]
    fn a_record_with_a_bad_owner_is_kept() {
        for owner in [json!({ "name": "claude" }), json!("garbage"), json!(null)] {
            let r: Record = serde_json::from_value(json!({ "state": "blocked", "app": "claude-code", "owner": owner })).unwrap();
            assert_eq!((r.state.as_str(), r.owner), ("blocked", None));
        }
    }

    #[test]
    fn pi_is_an_agent_though_its_process_is_node() {
        let mut m = Mirror::default();
        // Before it reports: Rex names the process `node`, started as `pi`,
        // or passes its argv.
        let rex = json!({ "foreground": { "name": "node", "argv0": "pi", "cwd": "/w" } });
        let argv = json!({ "foreground": { "name": "node", "argv": ["/Users/you/.local/bin/pi", ""], "cwd": "/w" } });
        let server = json!({ "foreground": { "name": "node", "argv0": "node", "argv": ["node", "server.js"], "cwd": "/w" } });
        let impostor = json!({ "foreground": { "name": "zsh", "argv0": "pi", "cwd": "/w" } });
        m.apply_pane_status("s", "a", vec![], Some(&rex), None);
        m.apply_pane_status("s", "b", vec![], Some(&argv), None);
        m.apply_pane_status("s", "c", vec![], Some(&server), None);
        m.apply_pane_status("s", "d", vec![], Some(&impostor), None);
        assert_eq!(m.panes["a"].app(), Some("pi"));
        assert_eq!(m.panes["b"].app(), Some("pi"));
        assert!(m.panes["a"].is_agent() && m.panes["b"].is_agent());
        assert_eq!(m.panes["c"].process.as_deref(), Some("node"));
        assert!(!m.panes["c"].is_agent(), "a node server isn't an agent");
        assert!(!m.panes["d"].is_agent(), "only an interpreter's argv0 counts");
        // Once it reports, its own status says so (OSC 7501 `pi`).
        m.apply_pane_status(
            "s",
            "e",
            vec![Record { state: "working".into(), app: Some("pi".into()), ..Default::default() }],
            Some(&json!({ "foreground": { "name": "node" } })),
            None,
        );
        assert_eq!(m.panes["e"].app(), Some("pi"));
        assert_eq!(app_name("pi"), "Pi");
    }
}
