//! A live picture of every runtime the hub follows (Rex, Herdr): their
//! sessions, windows (tabs), panes, and every pane's program status records
//! (OSC 7501). Each runtime's follower keeps its own part current
//! (src/runtime/). Ported from rex-inbox.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

use crate::runtime::Kind;

/// The creator Rex gives terminal blocks. Other runtimes' panes are all terminals.
pub const TERMINAL: &str = "com.superlogical.terminal";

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
}

impl Record {
    pub fn is_root(&self) -> bool {
        self.id.is_empty()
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

#[derive(Clone, Debug, Serialize)]
pub struct Pane {
    pub runtime: Kind,
    /// The machine it runs on, `None` for this Mac: a Rex host's label, or a
    /// Herdr machine's name (`dgx` in `herdr:dgx/t7`).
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
    pub records: BTreeMap<String, Record>,
}

impl Pane {
    pub fn new(session_id: &str, block_id: &str) -> Self {
        let runtime = crate::runtime::of(block_id);
        let host = match runtime {
            Kind::Rex => crate::runtime::rex::host_of(block_id).or_else(|| crate::runtime::rex::host_of(session_id)),
            Kind::Herdr => crate::runtime::herdr::machine_of(block_id).map(str::to_string),
        };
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
            records: BTreeMap::new(),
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
    /// Before an agent reports anything, the program running says which.
    pub fn app(&self) -> Option<&str> {
        self.root()
            .and_then(|r| r.effective_app.as_deref().or(r.app.as_deref()))
            .or_else(|| self.records.values().find_map(|r| r.effective_app.as_deref().or(r.app.as_deref())))
            .map(canonical_app)
            .or(match self.process.as_deref() {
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
    /// The Rex host it's on, `None` for the local server (a Herdr space
    /// holds every machine's terminals).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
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
#[derive(Clone, Debug, Default, Serialize)]
pub struct Link {
    pub connected: bool,
    pub error: Option<String>,
    /// Whether the runtime is on this Mac at all. One that isn't is no
    /// error: it just isn't followed.
    pub installed: bool,
}

#[derive(Debug, Default, Serialize)]
pub struct Mirror {
    pub links: BTreeMap<Kind, Link>,
    /// Each Rex host's follower, by its label.
    pub host_links: BTreeMap<String, Link>,
    pub sessions: BTreeMap<String, Session>,
    pub panes: BTreeMap<String, Pane>,
}

fn s(v: &Value) -> Option<String> {
    v.as_str().map(str::to_string)
}

impl Mirror {
    pub fn link(&self, k: Kind) -> Link {
        self.links.get(&k).cloned().unwrap_or_default()
    }

    pub fn set_link(&mut self, k: Kind, connected: bool, error: Option<String>, installed: bool) {
        self.links.insert(k, Link { connected, error, installed });
    }

    pub fn set_host_link(&mut self, host: &str, connected: bool, error: Option<String>) {
        self.host_links.insert(host.to_string(), Link { connected, error, installed: true });
    }

    pub fn drop_host_link(&mut self, host: &str) {
        self.host_links.remove(host);
    }

    /// Whether the pane or session `id` is followed now: its runtime, or
    /// for one on a Rex host, that host. A mirror that lost it may be stale.
    pub fn connected_for(&self, id: &str) -> bool {
        let k = crate::runtime::of(id);
        if k == Kind::Rex
            && let Some(h) = crate::runtime::rex::host_of(id)
        {
            return self.host_links.get(&h).is_some_and(|l| l.connected);
        }
        self.links.get(&k).is_some_and(|l| l.connected)
    }

    /// Put `fresh` in place of everything this mirror holds for runtime
    /// `k`, keeping the other runtimes' parts. The panes that came, went or
    /// changed.
    pub fn replace(&mut self, k: Kind, fresh: Mirror) -> BTreeSet<String> {
        self.replace_on(k, None, fresh)
    }

    /// As [`Mirror::replace`], for one of runtime `k`'s servers: a Rex
    /// host's (`server`) or the local one's, keeping the others'. Herdr has
    /// one server, here, for every machine.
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
            self.panes.insert(b, p);
        }
        self.sessions.retain(|_, s| !on_server(s.runtime, s.host.as_deref(), k, server));
        self.sessions.extend(fresh.sessions);
        changed
    }

    pub fn session_label(&self, session_id: &str) -> &str {
        self.sessions.get(session_id).map_or("", |s| s.label.as_str())
    }

    /// Replace one session's layout, keeping the records of panes that stay.
    pub fn apply_session(&mut self, snap: SessionSnapshot) -> Changes {
        let mut changes = Changes::default();
        let sid = snap.session.session_id.clone();
        let keep: BTreeSet<&String> = snap.blocks.iter().map(|b| &b.0).collect();
        let gone: Vec<String> = self.panes.values().filter(|p| p.session_id == sid && !keep.contains(&p.block_id)).map(|p| p.block_id.clone()).collect();
        for b in gone {
            self.panes.remove(&b);
            changes.panes.insert(b);
        }
        for (block_id, label, creator, window_id) in snap.blocks {
            let p = self.panes.entry(block_id.clone()).or_insert_with(|| Pane::new(&sid, &block_id));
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
    /// local one) that no longer exist.
    pub fn retain_sessions_on(&mut self, k: Kind, server: Option<&str>, live: &BTreeSet<String>) -> Changes {
        let mut changes = Changes::default();
        self.sessions.retain(|id, s| !on_server(s.runtime, s.host.as_deref(), k, server) || live.contains(id));
        let gone: Vec<String> =
            self.panes.values().filter(|p| on_server(p.runtime, p.host.as_deref(), k, server) && !live.contains(&p.session_id)).map(|p| p.block_id.clone()).collect();
        for b in gone {
            self.panes.remove(&b);
            changes.panes.insert(b);
        }
        changes
    }

    /// Set a pane's records, process and reported folder from a snapshot.
    pub fn apply_pane_status(&mut self, session_id: &str, block_id: &str, records: Vec<Record>, process: Option<&Value>, pwd: Option<&Value>) {
        let p = self.panes.entry(block_id.to_string()).or_insert_with(|| Pane::new(session_id, block_id));
        p.records = records.into_iter().map(|r| (r.id.clone(), r)).collect();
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
        m.sessions.insert(sid.into(), Session { runtime: Kind::Rex, session_id: sid.into(), label: "wheelhouse".into(), windows: vec![], host: host.map(str::to_string) });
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
    fn a_herdr_terminal_on_a_machine_says_which() {
        assert_eq!(Pane::new("herdr:space:x", "herdr:dgx/t7").host.as_deref(), Some("dgx"));
        assert_eq!(Pane::new("herdr:space:x", "herdr:t7").host, None);
        assert_eq!(crate::runtime::host_id("herdr:dgx/t7"), "herdr:dgx");
        assert_eq!(crate::runtime::host_id("herdr:t7"), "local");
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
        // even when a wrapper (here `viper`) is the foreground process.
        m.apply_pane_status(
            "s",
            "d",
            vec![Record { state: "idle".into(), app: Some("antigravity".into()), effective_app: Some("antigravity".into()), ..Default::default() }],
            Some(&fg("viper")),
            None,
        );
        assert_eq!(m.panes["d"].app(), Some("agy"));
        assert!(m.panes["d"].is_agent());
    }

    #[test]
    fn pi_is_an_agent_though_its_process_is_node() {
        let mut m = Mirror::default();
        // Before it reports: Rex names the process `node`, started as `pi`;
        // Herdr gives its argv.
        let rex = json!({ "foreground": { "name": "node", "argv0": "pi", "cwd": "/w" } });
        let herdr = json!({ "foreground": { "name": "node", "argv": ["/Users/you/.local/bin/pi", ""], "cwd": "/w" } });
        let server = json!({ "foreground": { "name": "node", "argv0": "node", "argv": ["node", "server.js"], "cwd": "/w" } });
        let impostor = json!({ "foreground": { "name": "zsh", "argv0": "pi", "cwd": "/w" } });
        m.apply_pane_status("s", "a", vec![], Some(&rex), None);
        m.apply_pane_status("s", "b", vec![], Some(&herdr), None);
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
