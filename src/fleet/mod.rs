//! Fleet identity: this hub's node id and docket prefix (docs/fleet.md).
//!
//! A hub numbers its own dockets under one capital letter (`D-12`, the
//! Studio's `S-3`) and, once `fleet.node` is set, names itself in actor
//! ids by its node (`hub@studio`, `claude-code@studio`). With neither set
//! it is a single, unpaired hub that writes `@local` and `D-`, as before
//! the fleet. A hub's entries from before its node id are `@local` and
//! stay so: until pairing (phase 3) nothing tells one node from another,
//! so the MacBook Pro's `@local` and `@mbp` agents fold as one.
//!
//! A docket id's shape says whose it is, with no settings needed:
//! - `X-n`, one capital letter: a fleet docket, numbered by the node whose
//!   prefix `X` is (this hub's own when `X` is its prefix);
//! - `ACME-n`, 2 to 10 capitals and digits: a Teams workspace's shared
//!   docket (`team::roster::prefix_ok`); `ACME-0` is its member log.
//!
//! The two never overlap, so a shared docket can't be taken for one of
//! this hub's own, nor the other way round.

pub mod answer;
pub mod api;
pub mod backup;
pub mod cli;
pub mod controllers;
pub mod follow;
pub mod link;
pub mod pen;
pub mod presence;
pub mod recap;
pub mod relay;
pub mod roster;
pub mod store;
pub mod tables;
pub mod web;
pub mod wire;
pub mod words;
pub mod work;

use anyhow::{Result, bail, ensure};
use std::collections::BTreeSet;

/// The suffix an actor id carries on a hub with no node id.
pub const LOCAL: &str = "local";
/// The prefix of a hub with no node id: every docket before the fleet.
pub const DEFAULT_PREFIX: &str = "D";
/// The longest number a docket id takes: nine digits, as Teams' ids.
const MAX_DIGITS: usize = 9;

/// Words a node id can't be: the pre-fleet suffix, and names actor ids and
/// addresses already use for something else.
const RESERVED: &[&str] = &["local", "hub", "me", "you", "owner", "agent", "team", "wheelhouse", "fleet", "all", "host", "localhost"];

/// A node id: 2 to 12 lowercase letters and digits, starting with a letter,
/// and not a word Wheelhouse uses for something else. It goes into every
/// actor id this hub signs, so it never changes.
pub fn node_ok(n: &str) -> bool {
    let mut c = n.chars();
    matches!(c.next(), Some('a'..='z')) && (2..=12).contains(&n.len()) && c.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()) && !RESERVED.contains(&n)
}

/// The fleet log's prefix (phase 3: `F-0`), never a node's: a node numbering
/// `F-1` would make `F-` mean two things.
pub const FLEET_LOG_PREFIX: &str = "F";

/// A fleet docket prefix: exactly one capital letter, not `F`. Teams'
/// prefixes are 2 to 10 characters, so the two can never be the same.
pub fn prefix_ok(p: &str) -> bool {
    p.len() == 1 && p.bytes().all(|b| b.is_ascii_uppercase()) && p != FLEET_LOG_PREFIX
}

/// What a docket id is, by its shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    /// `X-n`: a fleet node's docket.
    Fleet,
    /// `ACME-n`: a Teams workspace's shared docket, or its member log (`-0`).
    Team,
}

/// A docket id in its one spelling: `PREFIX-n`, the prefix a capital
/// letter then up to nine capitals and digits, `n` a number with no sign,
/// no leading zero and at most nine digits. `n` is 0 only for a log
/// (`ACME-0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DocketId<'a> {
    pub prefix: &'a str,
    pub n: u64,
}

impl<'a> DocketId<'a> {
    pub fn parse(id: &'a str) -> Option<Self> {
        let (prefix, n) = id.split_once('-')?;
        let mut c = prefix.chars();
        let prefix_shape = matches!(c.next(), Some('A'..='Z')) && prefix.len() <= 10 && c.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
        let n_shape = !n.is_empty() && n.len() <= MAX_DIGITS && n.bytes().all(|b| b.is_ascii_digit()) && (n == "0" || !n.starts_with('0'));
        if !(prefix_shape && n_shape) {
            return None;
        }
        Some(DocketId { prefix, n: n.parse().ok()? })
    }

    pub fn shape(&self) -> Shape {
        if self.prefix.len() == 1 { Shape::Fleet } else { Shape::Team }
    }
}

/// Whether `id` is a fleet docket, any node's (`D-12`, `S-3`): not a Teams
/// shared docket, not a log.
pub fn is_fleet(id: &str) -> bool {
    DocketId::parse(id).is_some_and(|d| d.shape() == Shape::Fleet && d.n >= 1)
}

/// A docket's number, for ordering: 12 for `D-12` and `ACME-12`; 0 when
/// it isn't a docket id.
pub fn number(id: &str) -> u64 {
    DocketId::parse(id).map_or(0, |d| d.n)
}

/// Who this hub is: its node id (none on an unpaired hub from before the
/// fleet) and the prefix it numbers its dockets under.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    node: Option<String>,
    prefix: String,
}

impl Default for Identity {
    fn default() -> Self {
        Identity { node: None, prefix: DEFAULT_PREFIX.into() }
    }
}

impl Identity {
    /// A hub with a node id. Both must be valid.
    pub fn new(node: &str, prefix: &str) -> Result<Self> {
        ensure!(node_ok(node), "{node:?} isn't a node id: 2 to 12 lowercase letters and digits, starting with a letter (not local, hub, me…)");
        ensure!(prefix_ok(prefix), "{prefix:?} isn't a docket prefix: one capital letter, as D or S");
        Ok(Identity { node: Some(node.into()), prefix: prefix.into() })
    }

    pub fn node(&self) -> Option<&str> {
        self.node.as_deref()
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    /// What follows `@` in this hub's actor ids: its node, or `local`.
    pub fn suffix(&self) -> &str {
        self.node.as_deref().unwrap_or(LOCAL)
    }

    /// This hub's own actor id: `hub@local`, `hub@studio`.
    pub fn hub_actor(&self) -> String {
        format!("hub@{}", self.suffix())
    }

    /// An agent's actor id on this hub's dockets: `claude-code@studio`.
    pub fn agent_actor(&self, app: &str) -> String {
        format!("{app}@{}", self.suffix())
    }

    /// Whether `id` is one of this hub's own dockets: a fleet docket under
    /// its prefix, spelled exactly. Never a Teams shared docket, never
    /// another node's.
    pub fn owns(&self, id: &str) -> bool {
        DocketId::parse(id).is_some_and(|d| d.shape() == Shape::Fleet && d.prefix == self.prefix && d.n >= 1)
    }

    /// The id of this hub's docket number `n`.
    pub fn docket(&self, n: u64) -> String {
        format!("{}-{n}", self.prefix)
    }

    /// As the apps and `wh` read it.
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({ "node": self.node, "prefix": self.prefix, "suffix": self.suffix() })
    }
}

/// What a store already says about whose it is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recorded {
    /// The node id it was first run under (meta `fleet_node`).
    pub node: Option<String>,
    /// The prefix it was first run under with that node id (meta
    /// `fleet_prefix`): kept from the first start, before any docket.
    pub prefix: Option<String>,
    /// The fleet prefixes its dockets are numbered under, with how many
    /// (`D` for a store from before the fleet; none for a new one).
    pub prefixes: std::collections::BTreeMap<String, usize>,
    /// The handles on its Teams workspace's roster, when it's in one: a node
    /// id taken now can't be one of them (one taken before a teammate joined
    /// stays: what's whose goes by docket shape, never by handle).
    pub handles: BTreeSet<String>,
    /// Whether it has peers (rows in `fleet_peers`): then its node id and
    /// prefix are named, and match its node on the fleet log (`link::load`).
    pub peers: bool,
}

impl Recorded {
    /// From a store's docket ids and its recorded node and prefix.
    pub fn of(node: Option<String>, prefix: Option<String>, docket_ids: impl IntoIterator<Item = impl AsRef<str>>) -> Self {
        let mut prefixes = std::collections::BTreeMap::new();
        for id in docket_ids {
            if let Some(d) = DocketId::parse(id.as_ref()).filter(|d| d.shape() == Shape::Fleet && d.n >= 1) {
                *prefixes.entry(d.prefix.to_string()).or_insert(0) += 1;
            }
        }
        Recorded { node, prefix, prefixes, handles: BTreeSet::new(), peers: false }
    }

    pub fn with_handles(mut self, handles: impl IntoIterator<Item = String>) -> Self {
        self.handles = handles.into_iter().collect();
        self
    }
}

/// The settings a hub starts from: `fleet.node` and `fleet.prefix`. Its
/// peers aren't settings: pairing keeps them in the store (`fleet_peers`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub node: Option<String>,
    pub prefix: Option<String>,
    /// Which of its dockets this hub serves its peers (`fleet.serve`).
    pub serve: Vec<String>,
    /// The peers whose hubs may answer this Mac's agents' prompts and type
    /// into their panes (`fleet.answer`): none unless named.
    pub answer: Vec<String>,
    /// The Mac whose hub sends this Mac's pushes to your phone
    /// (`fleet.phone_origin`): none, each Mac pushes its own.
    pub phone_origin: Option<String>,
}

impl Default for Settings {
    /// As a settings.json without them: no node id, and every repo's memory
    /// served once it's paired.
    fn default() -> Self {
        Settings { node: None, prefix: None, serve: vec!["memory:*".to_string()], answer: Vec::new(), phone_origin: None }
    }
}

impl Settings {
    /// From settings.json as a whole. A value of the wrong type is an
    /// error, never read as unset: an identity half-read is worse than a
    /// hub that doesn't start.
    pub fn from_json(s: &serde_json::Value) -> Result<Self> {
        let f = &s["fleet"];
        if !(f.is_null() || f.is_object()) {
            bail!("fleet in settings.json isn't an object");
        }
        let text = |k: &str| -> Result<Option<String>> {
            match &f[k] {
                serde_json::Value::Null => Ok(None),
                serde_json::Value::String(v) if v.trim().is_empty() => Ok(None),
                serde_json::Value::String(v) => Ok(Some(v.clone())),
                other => bail!("fleet.{k} in settings.json is {other}, not text"),
            }
        };
        // An empty list left from phase 2 names no one: it doesn't stop a hub.
        let none = f["peers"].is_null() || f["peers"].as_array().is_some_and(Vec::is_empty);
        ensure!(none, "fleet.peers in settings.json is gone: a Mac's peers are paired with wh fleet join and wh fleet add, and kept in its store. Take it out");
        let serve = match &f["serve"] {
            // Unset: every repo's memory, and nothing else (`[]`: only F-0).
            serde_json::Value::Null => vec!["memory:*".to_string()],
            serde_json::Value::Array(a) => {
                let mut out = Vec::new();
                for p in a {
                    let p = p.as_str().ok_or_else(|| anyhow::anyhow!("fleet.serve in settings.json holds {p}, not text"))?;
                    ensure!(link::serve_pattern_ok(p), "fleet.serve: {p:?} isn't a pattern (*, memory:*, memory:owner/name, owner/name, owner/*)");
                    out.push(p.to_string());
                }
                out
            }
            other => bail!("fleet.serve in settings.json is {other}, not a list"),
        };
        let answer = match &f["answer"] {
            serde_json::Value::Null => Vec::new(),
            serde_json::Value::Array(a) => {
                let mut out: Vec<String> = Vec::new();
                for n in a {
                    let n = n.as_str().ok_or_else(|| anyhow::anyhow!("fleet.answer in settings.json holds {n}, not a node id"))?;
                    ensure!(node_ok(n), "fleet.answer: {n:?} isn't a node id (2 to 12 lowercase letters and digits, as mbp)");
                    if !out.iter().any(|o| o == n) {
                        out.push(n.to_string());
                    }
                }
                out
            }
            other => bail!("fleet.answer in settings.json is {other}, not a list"),
        };
        let phone_origin = text("phone_origin")?;
        if let Some(o) = &phone_origin {
            ensure!(node_ok(o), "fleet.phone_origin: {o:?} isn't a node id (2 to 12 lowercase letters and digits, as studio)");
        }
        Ok(Settings { node: text("node")?, prefix: text("prefix")?, serve, answer, phone_origin })
    }
}

/// The identity a hub starts under, from its settings and what its store
/// already says, or why it can't start, naming the setting that disagrees
/// and what the store holds. The rules:
///
/// - Neither `fleet.node` nor `fleet.prefix` set: `@local` and `D-`,
///   exactly as before the fleet. Not once the store was run under a node
///   id: a hub that signed as `hub@mbp` never goes back to `@local`.
/// - `fleet.node` set: the node's own id, under `fleet.prefix`, which
///   unset means `D`; except on a store with no dockets yet (a new Mac's,
///   the Studio's), which must name its prefix, so it can't start as `D-`
///   by leaving it out. A prefix without a node id is refused.
/// - A node id can't be a handle on this hub's Teams roster.
/// - A hub with peers (paired, phase 3) has a node id; it and the prefix
///   are checked against its node on the fleet log when it loads
///   (`link::load`).
/// - Identity is for life: a store run under another node id, or with its
///   dockets numbered under another prefix, refuses the new one.
pub fn resolve(s: &Settings, rec: &Recorded) -> Result<Identity> {
    let id = match (s.node.as_deref(), s.prefix.as_deref()) {
        (None, None) => {
            ensure!(!rec.peers, "this store has peers (it was paired), but fleet.node is unset: a hub with peers is the node the fleet log has it as");
            if let Some(was) = &rec.node {
                bail!("fleet.node is unset, but this store was written as node {was} (meta fleet_node): set fleet.node to {was} again; a node id is for life");
            }
            Identity::default()
        }
        (None, Some(p)) => bail!("fleet.prefix is {p}, but fleet.node is unset: a prefix goes with a node id (set both, or neither)"),
        (Some(n), p) => {
            ensure!(node_ok(n), "fleet.node {n:?} isn't a node id: 2 to 12 lowercase letters and digits, starting with a letter (not local, hub, me…)");
            if rec.node.is_none() && rec.handles.contains(n) {
                bail!("fleet.node is {n}, a member's handle in this hub's Teams workspace: a node id can't be one, or its agents would read as that teammate's");
            }
            let p = match p {
                Some(p) => p,
                None => {
                    ensure!(
                        !rec.prefixes.is_empty() || rec.prefix.is_some(),
                        "fleet.node is {n}, but fleet.prefix is unset and this store has no dockets yet: a new hub names its prefix (the Studio's is S)"
                    );
                    DEFAULT_PREFIX
                }
            };
            ensure!(prefix_ok(p), "fleet.prefix {p:?} isn't a docket prefix: one capital letter, as D or S (not F, the fleet log's)");
            Identity::new(n, p)?
        }
    };
    if let (Some(was), Some(now)) = (&rec.node, id.node())
        && was != now
    {
        bail!("fleet.node is {now}, but this store was written as node {was} (meta fleet_node): a node id is for life");
    }
    if let Some(was) = &rec.prefix
        && was != id.prefix()
    {
        let set = if s.prefix.is_some() { format!("fleet.prefix is {}", id.prefix()) } else { format!("fleet.prefix is unset ({})", id.prefix()) };
        bail!("{set}, but this store was written with prefix {was} (meta fleet_prefix): a hub's prefix is for life");
    }
    // Every fleet docket whose #1 is on this store's own strand is its own:
    // a peer's are the peer's (`Store::fleet_recorded` counts only those).
    let others: Vec<String> = rec.prefixes.iter().filter(|(p, _)| p.as_str() != id.prefix()).map(|(p, n)| format!("{p}- ({n} docket{})", if *n == 1 { "" } else { "s" })).collect();
    if !others.is_empty() {
        let set = if s.prefix.is_some() { format!("fleet.prefix is {}", id.prefix()) } else { format!("fleet.prefix is unset ({})", id.prefix()) };
        bail!(
            "{set}, but this store's dockets are numbered under {}: a hub's prefix is for life (a Mac that ran a hub by mistake sets its state folder aside first)",
            others.join(", ")
        );
    }
    Ok(id)
}

/// The prefix settings saved while a hub runs would number under, when it
/// isn't the one the hub runs under: until it starts again it numbers no
/// docket, or the first would fix the wrong prefix for life.
pub fn held(running: &Identity, saved: &Settings) -> Option<String> {
    let p = saved.prefix.as_deref().unwrap_or(DEFAULT_PREFIX);
    (p != running.prefix()).then(|| p.to_string())
}

/// A change to `fleet.node` or `fleet.prefix` through Settings, checked
/// against the identity the hub runs under and its store: one that would
/// stop the hub at its next start is refused now.
pub fn check_change(s: &Settings, rec: &Recorded) -> Result<()> {
    resolve(s, rec).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(node: Option<&str>, prefix: Option<&str>) -> Settings {
        Settings { node: node.map(Into::into), prefix: prefix.map(Into::into), ..Settings::default() }
    }

    fn rec(node: Option<&str>, ids: &[&str]) -> Recorded {
        Recorded::of(node.map(Into::into), None, ids)
    }

    #[test]
    fn node_ids() {
        for ok in ["mbp", "studio", "m2", "a1b2c3d4e5f6", "ab"] {
            assert!(node_ok(ok), "{ok}");
        }
        for bad in [
            "", "m", "Mbp", "1mbp", "mac-studio", "mac_studio", "mbp ", " mbp", "a1b2c3d4e5f6g", "local", "hub", "me", "all", "studio.local", "stüdio", "mbp\n",
            "jordans-macbook-pro",
        ] {
            assert!(!node_ok(bad), "{bad:?}");
        }
    }

    #[test]
    fn prefixes() {
        for ok in ["D", "S", "A", "Z"] {
            assert!(prefix_ok(ok), "{ok}");
        }
        for bad in ["", "d", "DS", "D-", "1", "Ä", " D", "D ", "ACME", "F", "f"] {
            assert!(!prefix_ok(bad), "{bad:?}");
        }
        assert!(Identity::new("node", "F").is_err());
        let e = resolve(&Settings { node: Some("studio".into()), prefix: Some("F".into()), serve: Vec::new(), answer: Vec::new(), phone_origin: None }, &Recorded::default())
            .unwrap_err()
            .to_string();
        assert!(e.contains("not F, the fleet log's"), "{e}");
        // No fleet prefix is a Teams prefix, and no Teams prefix a fleet one.
        for p in ('A'..='Z').filter(|c| *c != 'F').map(String::from) {
            assert!(prefix_ok(&p) && !crate::team::roster::prefix_ok(&p), "{p}");
        }
        for t in ["AC", "ACME", "D2", "SS", "ABCDEFGHIJ"] {
            assert!(crate::team::roster::prefix_ok(t) && !prefix_ok(t), "{t}");
        }
    }

    #[test]
    fn ids_parse_in_one_spelling() {
        assert_eq!(DocketId::parse("D-12"), Some(DocketId { prefix: "D", n: 12 }));
        assert_eq!(DocketId::parse("S-1").map(|d| d.shape()), Some(Shape::Fleet));
        assert_eq!(DocketId::parse("ACME-12").map(|d| d.shape()), Some(Shape::Team));
        assert_eq!(DocketId::parse("ACME-0"), Some(DocketId { prefix: "ACME", n: 0 }));
        assert_eq!(DocketId::parse("D-999999999").map(|d| d.n), Some(999_999_999));
        for bad in [
            "", "D", "D-", "-12", "d-12", "D12", "D-012", "D-00", "D--1", "D-+1", "D-1 ", " D-1", "D-1a", "D-1-2", "D-1000000000", "ACMEACMEACM-1", "1D-1", "D_1", "D-١", "Ｄ-1",
            "D-1\n", "../D-1", "D-1/x",
        ] {
            assert_eq!(DocketId::parse(bad), None, "{bad:?}");
        }
        assert!(is_fleet("D-1") && is_fleet("S-40") && !is_fleet("D-0") && !is_fleet("ACME-3") && !is_fleet("F-0") && !is_fleet("d-1"));
        assert_eq!((number("D-12"), number("ACME-7"), number("junk")), (12, 7, 0));
    }

    #[test]
    fn identity_names_its_actors() {
        let local = Identity::default();
        assert_eq!((local.hub_actor(), local.agent_actor("codex"), local.prefix(), local.node()), ("hub@local".into(), "codex@local".into(), "D", None));
        let studio = Identity::new("studio", "S").unwrap();
        assert_eq!((studio.hub_actor(), studio.agent_actor("claude-code")), ("hub@studio".into(), "claude-code@studio".into()));
        assert!(Identity::new("local", "D").is_err() && Identity::new("mbp", "DD").is_err() && Identity::new("MBP", "D").is_err());
        assert_eq!(studio.json()["suffix"], "studio");
        assert_eq!(local.json(), serde_json::json!({ "node": null, "prefix": "D", "suffix": "local" }));
    }

    #[test]
    fn owns_only_its_own_prefix() {
        let mbp = Identity::new("mbp", "D").unwrap();
        let studio = Identity::new("studio", "S").unwrap();
        assert!(mbp.owns("D-1") && mbp.owns("D-612") && !mbp.owns("S-1") && !mbp.owns("D-0") && !mbp.owns("DS-1") && !mbp.owns("D-01"));
        assert!(studio.owns("S-3") && !studio.owns("D-3") && !studio.owns("SS-3") && !studio.owns("s-3"));
        // A Teams prefix that starts with this hub's letter is still a team's.
        assert!(!mbp.owns("DEV-4") && !studio.owns("SAM-4") && !Identity::default().owns("D2-4"));
    }

    /// Every id a hub can make parses back as its own, and as nobody
    /// else's; every Teams id and every other node's id is never its own.
    #[test]
    fn every_id_a_hub_makes_is_its_own_and_only_its_own() {
        let mut ids = Vec::new();
        let ns = [1u64, 2, 9, 10, 11, 99, 100, 595, 612, 1000, 99_999, 123_456_789, 999_999_999];
        let letters = || ('A'..='Z').filter(|c| *c != 'F');
        for p in letters() {
            let me = Identity::new("node", &p.to_string()).unwrap();
            for &n in &ns {
                let id = me.docket(n);
                let d = DocketId::parse(&id).unwrap_or_else(|| panic!("{id} doesn't parse"));
                assert_eq!((d.prefix, d.n, d.shape()), (me.prefix(), n, Shape::Fleet), "{id}");
                assert!(me.owns(&id) && is_fleet(&id) && number(&id) == n, "{id}");
                for q in letters().filter(|q| *q != p) {
                    assert!(!Identity::new("other", &q.to_string()).unwrap().owns(&id), "{q} owns {id}");
                }
                ids.push(id);
            }
        }
        // The fleet log and anything numbered under F are never a hub's own.
        for &n in &[0u64, 1, 2, 612] {
            let id = format!("F-{n}");
            assert!(letters().all(|q| !Identity::new("node", &q.to_string()).unwrap().owns(&id)) && !Identity::default().owns(&id), "{id}");
        }
        // Teams ids, made the way a workspace hub makes them.
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rand = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..5000 {
            let len = 2 + (rand() % 9) as usize;
            let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
            let mut p = String::from((b'A' + (rand() % 26) as u8) as char);
            while p.len() < len {
                p.push(alphabet[(rand() % alphabet.len() as u64) as usize] as char);
            }
            assert!(crate::team::roster::prefix_ok(&p), "{p}");
            let id = format!("{p}-{}", 1 + rand() % 999_999_999);
            assert!(crate::team::shared::docket_ok(&p, &id), "{id}");
            assert_eq!(DocketId::parse(&id).map(|d| d.shape()), Some(Shape::Team), "{id}");
            for q in letters() {
                assert!(!Identity::new("node", &q.to_string()).unwrap().owns(&id), "{id} taken for {q}'s");
            }
            assert!(!Identity::default().owns(&id) && !is_fleet(&id), "{id}");
            // Its log too.
            assert!(!Identity::default().owns(&format!("{p}-0")));
        }
        // Random bytes never parse into an id that isn't spelled exactly so.
        for _ in 0..20000 {
            let len = (rand() % 12) as usize;
            let s: String = (0..len).map(|_| b"DS-0129aZ_ /."[(rand() % 13) as usize] as char).collect();
            if let Some(d) = DocketId::parse(&s) {
                assert_eq!(format!("{}-{}", d.prefix, d.n), s, "{s:?} parsed loosely");
            }
        }
        assert_eq!(ids.len(), 25 * ns.len());
    }

    #[test]
    fn unset_is_exactly_as_before() {
        assert_eq!(resolve(&Settings::default(), &rec(None, &[])).unwrap(), Identity::default());
        // The MacBook Pro's store from before the fleet.
        assert_eq!(resolve(&Settings::default(), &rec(None, &["D-1", "D-614", "ACME-0", "ACME-3"])).unwrap(), Identity::default());
    }

    #[test]
    fn the_mbp_takes_its_node_id_once() {
        let before = rec(None, &["D-1", "D-614"]);
        let mbp = resolve(&set(Some("mbp"), Some("D")), &before).unwrap();
        assert_eq!((mbp.node(), mbp.prefix(), mbp.hub_actor().as_str()), (Some("mbp"), "D", "hub@mbp"));
        let after = rec(Some("mbp"), &["D-1", "D-615"]);
        assert!(resolve(&set(Some("mbp"), Some("D")), &after).is_ok());
        // Never back to @local, never another name.
        assert_eq!(
            resolve(&Settings::default(), &after).unwrap_err().to_string(),
            "fleet.node is unset, but this store was written as node mbp (meta fleet_node): set fleet.node to mbp again; a node id is for life"
        );
        assert_eq!(
            resolve(&set(Some("studio"), Some("D")), &after).unwrap_err().to_string(),
            "fleet.node is studio, but this store was written as node mbp (meta fleet_node): a node id is for life"
        );
        // Unset, the prefix is D: this Mac's.
        assert_eq!(resolve(&set(Some("mbp"), None), &before).unwrap(), mbp);
        assert_eq!(resolve(&set(Some("mbp"), None), &after).unwrap().prefix(), "D");
    }

    #[test]
    fn a_prefix_is_for_life() {
        // The Studio's stray hub: D- dockets, and now asked to be S.
        let stray = rec(None, &["D-1", "D-2"]);
        let e = resolve(&set(Some("studio"), Some("S")), &stray).unwrap_err().to_string();
        assert_eq!(
            e,
            "fleet.prefix is S, but this store's dockets are numbered under D- (2 dockets): a hub's prefix is for life (a Mac that ran a hub by mistake sets its state folder aside first)"
        );
        // A fresh Studio store.
        assert_eq!(resolve(&set(Some("studio"), Some("S")), &rec(None, &[])).unwrap().prefix(), "S");
        // Teams dockets don't count.
        assert!(resolve(&set(Some("studio"), Some("S")), &rec(None, &["ACME-0", "ACME-4", "S-1"])).is_ok());
        assert_eq!(rec(None, &["D-1", "D-2", "ACME-0", "ACME-4", "S-1", "d-3", "D-0"]).prefixes, [("D".to_string(), 2), ("S".to_string(), 1)].into());
        // The MacBook Pro can't renumber.
        assert!(resolve(&set(Some("mbp"), Some("M")), &rec(None, &["D-1"])).is_err());
    }

    #[test]
    fn a_new_hub_names_its_prefix_and_peers_need_both() {
        // The Studio, fresh: leaving its prefix out would make it D.
        let e = resolve(&set(Some("studio"), None), &rec(None, &[])).unwrap_err().to_string();
        assert!(e.contains("fleet.prefix is unset and this store has no dockets yet"), "{e}");
        // A store with only a team's dockets is still new.
        assert!(resolve(&set(Some("studio"), None), &rec(None, &["ACME-0", "ACME-2"])).is_err());
        // A store that numbers S takes S unset as D, and says so.
        let e = resolve(&set(Some("studio"), None), &rec(None, &["S-1"])).unwrap_err().to_string();
        assert!(e.starts_with("fleet.prefix is unset (D), but this store's dockets are numbered under S- (1 docket)"), "{e}");
        assert_eq!(
            resolve(&set(None, Some("S")), &rec(None, &[])).unwrap_err().to_string(),
            "fleet.prefix is S, but fleet.node is unset: a prefix goes with a node id (set both, or neither)"
        );
        let paired = |r: Recorded| Recorded { peers: true, ..r };
        assert!(resolve(&Settings::default(), &paired(rec(None, &[]))).unwrap_err().to_string().contains("a hub with peers is the node"));
        // Its prefix unset is D, as a store that numbers D- has it.
        assert!(resolve(&set(Some("mbp"), None), &paired(rec(None, &["D-1"]))).is_ok());
        assert!(resolve(&set(Some("studio"), Some("S")), &paired(rec(None, &[]))).is_ok());
        for (n, p) in [("local", "D"), ("Studio", "S"), ("studio", "s"), ("studio", "SS"), ("s", "S"), ("mac-studio", "S")] {
            assert!(resolve(&set(Some(n), Some(p)), &rec(None, &[])).is_err(), "{n} {p}");
        }
    }

    #[test]
    fn a_node_id_is_never_a_teammates_handle() {
        let team = rec(None, &["D-1"]).with_handles(["jordan".to_string(), "sam".to_string()]);
        let e = resolve(&set(Some("sam"), Some("D")), &team).unwrap_err().to_string();
        assert!(e.contains("a member's handle in this hub's Teams workspace"), "{e}");
        assert!(resolve(&set(Some("jordan"), Some("D")), &team).is_err(), "nor yours");
        assert!(resolve(&set(Some("mbp"), Some("D")), &team).is_ok());
        // A teammate who joins as sam after this hub took sam keeps it starting:
        // what's whose goes by docket shape, never by handle.
        let taken = rec(Some("sam"), &["D-1"]).with_handles(["sam".to_string()]);
        assert_eq!(resolve(&set(Some("sam"), Some("D")), &taken).unwrap().hub_actor(), "hub@sam");
    }

    #[test]
    fn the_prefix_is_kept_before_the_first_docket() {
        // A Studio that ran as S with no dockets yet can't come back as T, nor D.
        let s = Recorded::of(Some("studio".into()), Some("S".into()), Vec::<String>::new());
        assert_eq!(resolve(&set(Some("studio"), Some("S")), &s).unwrap().prefix(), "S");
        assert_eq!(
            resolve(&set(Some("studio"), Some("T")), &s).unwrap_err().to_string(),
            "fleet.prefix is T, but this store was written with prefix S (meta fleet_prefix): a hub's prefix is for life"
        );
        assert_eq!(
            resolve(&set(Some("studio"), None), &s).unwrap_err().to_string(),
            "fleet.prefix is unset (D), but this store was written with prefix S (meta fleet_prefix): a hub's prefix is for life"
        );
        // The MacBook Pro, its node id taken with its prefix unset: kept as D.
        let m = Recorded::of(Some("mbp".into()), Some("D".into()), ["D-1"]);
        assert!(resolve(&set(Some("mbp"), None), &m).is_ok());
        assert!(resolve(&set(Some("mbp"), Some("D")), &m).is_ok());
    }

    #[test]
    fn settings_saved_for_another_prefix_hold_the_running_hub() {
        let d = Identity::default();
        assert_eq!(held(&d, &set(None, None)), None);
        assert_eq!(held(&d, &set(Some("mbp"), None)), None);
        assert_eq!(held(&d, &set(Some("mbp"), Some("D"))), None);
        assert_eq!(held(&d, &set(Some("studio"), Some("S"))), Some("S".into()));
        let s = Identity::new("studio", "S").unwrap();
        assert_eq!(held(&s, &set(Some("studio"), Some("S"))), None);
        assert_eq!(held(&s, &set(None, None)), Some("D".into()));
    }

    #[test]
    fn settings_read_strictly() {
        let read = |v: serde_json::Value| Settings::from_json(&v);
        assert_eq!(read(serde_json::json!({})).unwrap(), Settings::default());
        assert_eq!(read(serde_json::json!({ "fleet": { "node": "", "prefix": " " } })).unwrap(), Settings::default());
        assert_eq!(read(serde_json::json!({ "fleet": { "node": "studio", "prefix": "S" } })).unwrap(), set(Some("studio"), Some("S")));
        // Phase 2's seam is gone: peers are paired, never set.
        let e = read(serde_json::json!({ "fleet": { "peers": [{ "node": "mbp" }] } })).unwrap_err().to_string();
        assert!(e.contains("fleet.peers in settings.json is gone"), "{e}");
        // An empty one, as phase 2 could leave it, names no one: the hub starts.
        assert_eq!(read(serde_json::json!({ "fleet": { "node": "mbp", "prefix": "D", "peers": [] } })).unwrap(), set(Some("mbp"), Some("D")));
        for bad in [
            serde_json::json!({ "fleet": "studio" }),
            serde_json::json!({ "fleet": { "node": 3 } }),
            serde_json::json!({ "fleet": { "prefix": ["S"] } }),
            serde_json::json!({ "fleet": { "peers": "mbp" } }),
            serde_json::json!({ "fleet": { "answer": "mbp" } }),
            serde_json::json!({ "fleet": { "answer": [7] } }),
            serde_json::json!({ "fleet": { "answer": ["MBP"] } }),
            serde_json::json!({ "fleet": { "answer": ["*"] } }),
        ] {
            assert!(read(bad.clone()).is_err(), "{bad}");
        }
        // No one answers this Mac's prompts unless named; each named once.
        assert!(read(serde_json::json!({ "fleet": { "node": "studio", "prefix": "S" } })).unwrap().answer.is_empty());
        assert_eq!(read(serde_json::json!({ "fleet": { "answer": ["mbp", "mbp"] } })).unwrap().answer, ["mbp"]);
    }
}
