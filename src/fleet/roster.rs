//! The fleet log (`F-0`) and the roster it folds to: which nodes are in the
//! fleet, under which prefix, and which keys belong to each, in which role
//! (Spec: Identity, "The fleet log, F-0"; docs/fleet.md). Built the way a
//! Teams workspace's member log is (`team::roster`), with nodes in place of
//! members, and one writer: the root key.
//!
//! Every hub folds the log the same way and checks every entry against the
//! rules before it applies it, from entry 1: the root key's hub before it
//! writes one, and every peer as it takes the log in. So a hub can't add a
//! node or a key the root didn't sign for.

use anyhow::{Result, anyhow, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

use crate::record::{Entry, Stored, chain, hex, keys};
use crate::team::roster::{keyid_ok, open_envelope, short};

/// The fleet log's docket id.
pub const LOG: &str = "F-0";

/// A key's role on the roster: what it may sign (decision 3).
pub const USES: &[&str] = &["owner", "hub", "agent"];

/// Kinds only a hub witnesses: never a person's or an agent's to sign.
pub const HUB_ONLY: &[&str] = &["claim", "turn", "release", "check", crate::record::fold::PEN];

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Roster {
    /// The fleet's id: 16 random bytes, hex.
    pub id: String,
    pub name: String,
    /// The root key: it signs this log and nothing else.
    pub root: String,
    /// The node whose entries from before the fleet say `@local`.
    pub local_is: String,
    /// The node whose hub orders this log: the first node added.
    pub orderer: String,
    pub nodes: BTreeMap<String, Node>,
    /// Every key the log has named, by key id. A revoked key stays, marked,
    /// so what it signed before still verifies.
    pub keys: BTreeMap<String, KeyInfo>,
    /// Entries applied, and the chain value after the last.
    pub seq: i64,
    pub head: String,
    /// Every entry's id: an entry is taken once.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub ids: BTreeSet<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Node {
    pub node: String,
    pub prefix: String,
    /// Its Tailscale login, as pairing saw it: to find it, never to name it.
    #[serde(default)]
    pub login: Option<String>,
    pub added_by: String,
    /// The log entry that added it.
    pub since: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<String>,
    /// The fleet log entry that revoked it: what a docket's reclaim names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_seq: Option<i64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct KeyInfo {
    pub node: String,
    /// `owner`, `hub`, or `agent`.
    #[serde(rename = "use")]
    pub use_: String,
    /// The key's name on its node: `owner`, `hub`, `agent-codex@local`.
    pub name: String,
    pub since: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<String>,
}

/// What a key signs to show its node holds it, when the root names it in a
/// `key` entry: nobody can put another's key on the roster as theirs.
pub fn key_message(fleet: &str, node: &str, keyid: &str) -> Vec<u8> {
    format!("wh-fleet-key/v1\n{fleet}\n{node}\n{keyid}").into_bytes()
}

fn s<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str().ok_or_else(|| anyhow!("its data has no {k}"))
}

/// Text of at most `max` characters, with nothing that hides or moves what
/// follows it.
fn plain(t: &str, max: usize) -> bool {
    t.chars().count() <= max && !t.chars().any(|c| c.is_control() || crate::hosts::hides(c))
}

/// When `x` (a time on the record) was at or before `at`: a revocation in
/// force for what was signed at `at`. A time that doesn't read counts as in
/// force: never a way around a revocation.
fn by(x: &Option<String>, at: &str) -> bool {
    match (x.as_deref().and_then(crate::time::parse), crate::time::parse(at)) {
        (Some(r), Some(t)) => r <= t,
        (None, _) => x.is_some(),
        (Some(_), None) => true,
    }
}

impl Roster {
    /// The node whose prefix `p` is.
    pub fn node_by_prefix(&self, p: &str) -> Option<&Node> {
        self.nodes.values().find(|n| n.prefix == p)
    }

    /// The home node of a fleet docket (`D-12`: the node whose prefix is D).
    pub fn home_of(&self, docket: &str) -> Option<&Node> {
        let d = crate::fleet::DocketId::parse(docket)?;
        (d.shape() == crate::fleet::Shape::Fleet).then_some(())?;
        if docket == LOG {
            return self.nodes.get(&self.orderer);
        }
        self.node_by_prefix(d.prefix)
    }

    /// The key and its node, if both were live for what was signed at `at`.
    pub fn live_key(&self, keyid: &str, at: &str) -> Option<(&Node, &KeyInfo)> {
        let k = self.keys.get(keyid)?;
        let n = self.nodes.get(&k.node)?;
        (!by(&k.revoked_at, at) && !by(&n.revoked_at, at)).then_some((n, k))
    }

    /// A node's live key for `use_` now (its hub key signs its requests).
    pub fn live_now(&self, node: &str, use_: &str) -> Vec<&str> {
        let live = |r: &Option<String>| r.is_none();
        let Some(n) = self.nodes.get(node).filter(|n| live(&n.revoked_at)) else { return Vec::new() };
        self.keys.iter().filter(|(_, k)| k.node == n.node && k.use_ == use_ && live(&k.revoked_at)).map(|(id, _)| id.as_str()).collect()
    }

    /// What a node's actor ids say after `@`: its node id, and `local` for
    /// the node whose entries from before the fleet say so.
    pub fn suffix_is(&self, suffix: &str, node: &str) -> bool {
        suffix == node || (suffix == crate::fleet::LOCAL && node == self.local_is)
    }

    fn key_is_new(&self, keyid: &str) -> Result<()> {
        ensure!(keyid_ok(keyid), "{keyid} isn't an Ed25519 key id");
        ensure!(keyid != self.root, "the root key signs the fleet log only: it's never a node's");
        ensure!(!self.keys.contains_key(keyid), "the key {} is on the fleet log already", short(keyid));
        Ok(())
    }

    /// Whether `e`, signed by `keyid`, may be the log's next entry. Nothing
    /// changes. `id` is the entry's id.
    pub fn check(&self, e: &Entry, keyid: &str, id: &str) -> Result<()> {
        let d = &e.data;
        crate::time::parse(&e.at).ok_or_else(|| anyhow!("its time {} doesn't read", e.at))?;
        ensure!(e.docket == LOG, "the fleet log is {LOG}, not {}", e.docket);
        ensure!(e.actor.typ == "person" && e.actor.id == "root", "fleet log entries are the root's (person root), not {} {}", e.actor.typ, e.actor.id);
        ensure!(e.body.is_none() && e.blobs.is_empty() && e.replaces.is_none(), "a fleet log entry is its data only");
        ensure!(id.is_empty() || !self.ids.contains(id), "that entry is on the fleet log already");
        if self.seq == 0 {
            ensure!(e.kind == "fleet", "the fleet log starts with `fleet`, not `{}`", e.kind);
        } else {
            ensure!(keyid == self.root, "signed by {}, not the fleet's root key", short(keyid));
        }
        match e.kind.as_str() {
            "fleet" => {
                ensure!(self.seq == 0, "a fleet is made once");
                let fid = s(d, "id")?;
                ensure!(fid.len() == 32 && hex::decode(fid).is_some() && fid.bytes().all(|b| !b.is_ascii_uppercase()), "a fleet id is 16 bytes of hex");
                let name = s(d, "name")?;
                ensure!(!name.trim().is_empty() && plain(name, 64), "a fleet needs a name of at most 64 characters");
                ensure!(s(d, "root")? == keyid && keyid_ok(keyid), "entry 1 is signed by the root key it names");
                ensure!(crate::fleet::node_ok(s(d, "local_is")?), "local_is names a node id");
            }
            "node" => {
                let n = s(d, "node")?;
                ensure!(crate::fleet::node_ok(n), "{n:?} isn't a node id");
                ensure!(!self.nodes.contains_key(n), "{n} is in the fleet already: a node id is for life");
                let p = s(d, "prefix")?;
                ensure!(crate::fleet::prefix_ok(p), "{p:?} isn't a docket prefix: one capital letter, not F");
                if let Some(o) = self.node_by_prefix(p) {
                    bail!("{p}- is {}'s prefix already", o.node);
                }
                if let Some(l) = d["login"].as_str() {
                    ensure!(plain(l, 128), "a login of at most 128 characters");
                }
                ensure!(plain(d["added_by"].as_str().unwrap_or(""), 64), "added_by of at most 64 characters");
                if self.nodes.is_empty() {
                    ensure!(n == self.local_is, "the first node is the one whose hub writes the log: {}", self.local_is);
                }
            }
            "key" => {
                let n = s(d, "node")?;
                let node = self.nodes.get(n).ok_or_else(|| anyhow!("no node {n} in the fleet"))?;
                ensure!(node.revoked_at.is_none(), "{n} was removed from the fleet");
                let k = s(d, "keyid")?;
                self.key_is_new(k)?;
                let use_ = s(d, "use")?;
                ensure!(USES.contains(&use_), "a key's use is owner, hub or agent, not {use_}");
                if use_ != "agent" {
                    ensure!(self.live_now(n, use_).is_empty(), "{n} has a live {use_} key already: revoke it first");
                }
                let name = s(d, "name")?;
                ensure!(!name.is_empty() && plain(name, 64), "a key's name is 1 to 64 characters");
                let proof = B64.decode(s(d, "proof")?).map_err(|_| anyhow!("its proof isn't base64"))?;
                ensure!(keys::verify_by(k, &key_message(&self.id, n, k), &proof), "its proof isn't that key's signature: a node names only keys it holds");
            }
            "revoke" => {
                ensure!(plain(d["reason"].as_str().unwrap_or(""), 200), "a reason of at most 200 characters");
                match (d["keyid"].as_str(), d["node"].as_str()) {
                    (Some(k), None) => {
                        let info = self.keys.get(k).ok_or_else(|| anyhow!("no key {} on the fleet log", short(k)))?;
                        ensure!(info.revoked_at.is_none(), "the key {} is revoked already", short(k));
                    }
                    (None, Some(n)) => {
                        let node = self.nodes.get(n).ok_or_else(|| anyhow!("no node {n} in the fleet"))?;
                        ensure!(node.revoked_at.is_none(), "{n} is removed already");
                        ensure!(n != self.orderer, "{n} writes the fleet log: it can't be removed from it");
                    }
                    _ => bail!("a revoke names a keyid or a node, one of them"),
                }
            }
            "purge" => bail!("purging an entry's bytes isn't built yet"),
            other => bail!("`{other}` isn't a fleet log kind"),
        }
        Ok(())
    }

    /// Apply an entry `check` passed.
    pub fn apply(&mut self, seq: i64, chain: &str, id: &str, e: &Entry, keyid: &str) {
        let d = &e.data;
        let st = |k: &str| d[k].as_str().unwrap_or_default().to_string();
        match e.kind.as_str() {
            "fleet" => {
                self.id = st("id");
                self.name = st("name");
                self.root = keyid.to_string();
                self.local_is = st("local_is");
            }
            "node" => {
                let n = st("node");
                if self.nodes.is_empty() {
                    self.orderer = n.clone();
                }
                self.nodes.insert(
                    n.clone(),
                    Node {
                        node: n,
                        prefix: st("prefix"),
                        login: d["login"].as_str().map(str::to_string),
                        added_by: st("added_by"),
                        since: seq,
                        revoked_at: None,
                        revoked_seq: None,
                    },
                );
            }
            "key" => {
                self.keys.insert(st("keyid"), KeyInfo { node: st("node"), use_: st("use"), name: st("name"), since: seq, revoked_at: None });
            }
            "revoke" => {
                if let Some(k) = d["keyid"].as_str().and_then(|k| self.keys.get_mut(k)) {
                    k.revoked_at = Some(e.at.clone());
                }
                if let Some(n) = d["node"].as_str() {
                    if let Some(node) = self.nodes.get_mut(n) {
                        node.revoked_at = Some(e.at.clone());
                        node.revoked_seq = Some(seq);
                    }
                    for k in self.keys.values_mut().filter(|k| k.node == n && k.revoked_at.is_none()) {
                        k.revoked_at = Some(e.at.clone());
                    }
                }
            }
            _ => {}
        }
        self.seq = seq;
        self.head = chain.to_string();
        self.ids.insert(id.to_string());
    }

    /// Check and apply the next stored entry: its place in the chain, its
    /// signature, and the rules.
    pub fn admit(&mut self, s: &Stored) -> Result<()> {
        ensure!(s.docket == LOG, "#{}: an entry of {}, not the fleet log", s.seq, s.docket);
        ensure!(s.seq == self.seq + 1, "#{} doesn't follow #{}", s.seq, self.seq);
        let id = chain::entry_id(s.envelope.as_bytes());
        ensure!(chain::id_string(&id) == s.id, "#{}: its bytes don't match its id", s.seq);
        let prev = if self.seq == 0 { chain::GENESIS } else { chain::parse_chain(&self.head).ok_or_else(|| anyhow!("the head isn't hex"))? };
        ensure!(hex::encode(&chain::next(&prev, &id)) == s.chain, "#{}: the chain breaks here", s.seq);
        let (e, keyid) = open_envelope(&s.envelope)?;
        ensure!(e.docket == LOG, "#{}: an entry for {}, not {LOG}", s.seq, e.docket);
        self.check(&e, &keyid, &s.id).map_err(|err| anyhow!("#{}: {err}", s.seq))?;
        self.apply(s.seq, &s.chain, &s.id, &e, &keyid);
        Ok(())
    }

    /// The roster a whole fleet log folds to, checking every entry from 1.
    pub fn fold(entries: &[Stored]) -> Result<Roster> {
        let mut r = Roster::default();
        for s in entries {
            r.admit(s)?;
        }
        Ok(r)
    }

    /// Whether `e`, on `docket`, signed by `keyid`, on `strand`'s strand,
    /// may be taken in from a peer (Spec: Replication, "Admission"): the
    /// key is on the roster for that node, live when it was signed, in a
    /// role that may sign it; the actor names that node. Whether that node
    /// may write the docket there is the pen's, which the store keeps.
    pub fn admits(&self, docket: &str, strand: &str, e: &Entry, keyid: &str) -> Result<()> {
        ensure!(e.docket == docket, "an entry for {}, not {docket}", e.docket);
        ensure!(docket != LOG, "the fleet log is taken in on its own (Roster::admit)");
        // Whose docket it is: a node's. Who may write it is the pen's, which
        // the store keeps (fleet phase 6).
        self.home_of(docket).ok_or_else(|| anyhow!("{docket} is no node's: its prefix isn't on the fleet log"))?;
        let (node, key) = self.live_key(keyid, &e.at).ok_or_else(|| {
            if self.keys.contains_key(keyid) {
                anyhow!("signed by {}, revoked before {}", short(keyid), e.at)
            } else {
                anyhow!("signed by {}, which isn't on the fleet log yet", short(keyid))
            }
        })?;
        ensure!(node.node == strand, "signed by {}'s key, on {strand}'s strand", node.node);
        let want = match e.actor.typ.as_str() {
            "person" => "owner",
            "hub" => "hub",
            "agent" => "agent",
            other => bail!("an actor of type {other:?}"),
        };
        let a = |w: &str| if w.starts_with(['a', 'e', 'i', 'o', 'u']) { "an" } else { "a" };
        ensure!(key.use_ == want, "{} {} entry signed by {} {} key: {} entries are signed by the {want} key", a(&e.actor.typ), e.actor.typ, a(&key.use_), key.use_, e.actor.typ);
        ensure!(e.actor.typ == "hub" || !HUB_ONLY.contains(&e.kind.as_str()), "a `{}` is witnessed by a hub, never said by {}", e.kind, e.actor.typ);
        if e.actor.typ != "person" {
            let (_, suffix) = e.actor.id.rsplit_once('@').ok_or_else(|| anyhow!("the actor {} names no node", e.actor.id))?;
            ensure!(self.suffix_is(suffix, strand), "the actor {} isn't {strand}'s", e.actor.id);
        }
        // A pen goes only to another node there is, live; or back to its
        // docket's home, from a node the fleet log revoked (a reclaim).
        if e.kind == crate::record::fold::PEN {
            let to = crate::record::fold::pen_to(e).ok_or_else(|| anyhow!("a pen entry that names no node"))?;
            if to == strand {
                let r = &e.data["request"];
                ensure!(r["how"] == "reclaim", "{strand} passes the pen to itself");
                let home = self.home_of(docket).map(|n| n.node.as_str());
                ensure!(home == Some(strand), "only {docket}'s home takes its pen back");
                let gone = r["revoked"].as_str().and_then(|n| self.nodes.get(n)).is_some_and(|n| n.revoked_at.is_some());
                ensure!(gone, "a pen taken back from a node the fleet log hasn't revoked");
                return Ok(());
            }
            let n = self.nodes.get(to).ok_or_else(|| anyhow!("a pen passed to {to}, no node on the fleet log"))?;
            ensure!(n.revoked_at.is_none(), "a pen passed to {to}, which was revoked");
            ensure!(e.data["request"]["by"].as_str().is_some_and(|b| !b.is_empty() && b.len() <= 200), "a pen that names no one who asked for it");
            // The work it hands over, when it does: in shape, every field.
            if !e.data["work"].is_null() {
                super::work::Meta::from_peer(&e.data["work"]).map_err(|err| anyhow!("a pen's work: {err:#}"))?;
            }
        }
        Ok(())
    }

    /// An entry this hub doesn't hold yet, from a peer: as `admits`, and its
    /// key and node not revoked at all. An entry's time is its signer's word,
    /// so once a key is revoked, nothing more of it is taken in, whatever
    /// time it says; what was taken in before stands (`wh verify`).
    pub fn admits_new(&self, docket: &str, strand: &str, e: &Entry, keyid: &str) -> Result<()> {
        self.admits(docket, strand, e, keyid)?;
        let k = self.keys.get(keyid).ok_or_else(|| anyhow!("signed by {}, which isn't on the fleet log yet", short(keyid)))?;
        ensure!(k.revoked_at.is_none(), "signed by {}, revoked at {}: nothing more of it is taken in", short(keyid), k.revoked_at.as_deref().unwrap_or("?"));
        let n = self.nodes.get(&k.node).ok_or_else(|| anyhow!("signed by a key of no node"))?;
        ensure!(n.revoked_at.is_none(), "{} was revoked at {}: nothing more of it is taken in", n.node, n.revoked_at.as_deref().unwrap_or("?"));
        Ok(())
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::record::entry::Actor;
    use crate::record::{Envelope, Key};
    use serde_json::json;

    /// A fleet log being written, as the root's hub writes it.
    #[derive(Clone)]
    pub struct Log {
        pub entries: Vec<Stored>,
        pub roster: Roster,
        seed: [u8; 32],
    }

    impl Log {
        pub fn root(&self) -> Key {
            Key::from_seed("root", &self.seed).unwrap()
        }

        pub fn order(&self, e: Entry, key: &Key) -> Stored {
            let env = Envelope::sign(&e.to_bytes(), key).to_string_compact();
            let id = chain::entry_id(env.as_bytes());
            let prev = self.entries.last().map(|s| chain::parse_chain(&s.chain).unwrap()).unwrap_or(chain::GENESIS);
            Stored {
                docket: LOG.into(),
                node: "mbp".into(),
                seq: self.entries.len() as i64 + 1,
                id: chain::id_string(&id),
                chain: hex::encode(&chain::next(&prev, &id)),
                envelope: env,
            }
        }

        pub fn push_as(&mut self, kind: &str, data: Value, key: &Key) -> Result<Stored> {
            let e = Entry { data, ..Entry::new(LOG, kind, "2026-12-10T10:00:00.000Z", Actor::new("person", "root")) };
            let s = self.order(e, key);
            self.roster.admit(&s)?;
            self.entries.push(s.clone());
            Ok(s)
        }

        pub fn push(&mut self, kind: &str, data: Value) -> Result<Stored> {
            let root = self.root();
            self.push_as(kind, data, &root)
        }

        /// A fleet `mbp` makes, with its keys.
        pub fn fleet(keys: &[(&str, &str, &Key)]) -> (Log, Key) {
            let mut log = Log { entries: Vec::new(), roster: Roster::default(), seed: keys::random32() };
            let root = log.root();
            log.push("fleet", json!({ "id": "0123456789abcdef0123456789abcdef", "name": "My Macs", "root": root.keyid(), "local_is": "mbp" })).unwrap();
            log.push("node", json!({ "node": "mbp", "prefix": "D", "added_by": "root" })).unwrap();
            for (node, use_, k) in keys {
                let d = key_data(&log.roster.id, node, use_, k);
                log.push("key", d).unwrap();
            }
            (log, root)
        }
    }

    pub fn key_data(fleet: &str, node: &str, use_: &str, k: &Key) -> Value {
        json!({ "node": node, "keyid": k.keyid(), "use": use_, "name": k.name, "proof": B64.encode(k.sign(&key_message(fleet, node, &k.keyid()))) })
    }

    fn entry(docket: &str, kind: &str, typ: &str, id: &str) -> Entry {
        Entry::new(docket, kind, "2026-12-10T11:00:00.000Z", Actor::new(typ, id))
    }

    #[test]
    fn a_fleet_log_folds_and_checks_from_entry_one() {
        let (owner, hub, agent) = (Key::generate("owner"), Key::generate("hub"), Key::generate("agent-codex@local"));
        let (mut log, root) = Log::fleet(&[("mbp", "owner", &owner), ("mbp", "hub", &hub), ("mbp", "agent", &agent)]);
        assert_eq!((log.roster.orderer.as_str(), log.roster.local_is.as_str(), log.roster.root.clone()), ("mbp", "mbp", root.keyid()));
        let s_hub = Key::generate("hub");
        log.push_as("node", json!({ "node": "studio", "prefix": "S", "login": "you@example.com", "added_by": "you" }), &root).unwrap();
        log.push_as("key", key_data(&log.roster.id, "studio", "hub", &s_hub), &root).unwrap();
        let again = Roster::fold(&log.entries).unwrap();
        assert_eq!(again, log.roster);
        assert_eq!(again.home_of("S-3").map(|n| n.node.as_str()), Some("studio"));
        assert_eq!(again.home_of("D-12").map(|n| n.node.as_str()), Some("mbp"));
        assert_eq!(again.home_of(LOG).map(|n| n.node.as_str()), Some("mbp"));
        assert!(again.home_of("ACME-3").is_none() && again.home_of("T-1").is_none());
        assert_eq!(again.live_now("studio", "hub"), [s_hub.keyid().as_str()]);
    }

    #[test]
    fn only_the_root_writes_the_log_and_only_what_its_rules_allow() {
        let owner = Key::generate("owner");
        let (mut log, root) = Log::fleet(&[("mbp", "owner", &owner)]);
        let fid = log.roster.id.clone();
        let k = Key::generate("hub");
        // Another key, even a node's own: refused.
        let e = log.push_as("key", key_data(&fid, "mbp", "hub", &k), &owner).unwrap_err().to_string();
        assert!(e.contains("not the fleet's root key"), "{e}");
        let bad: Vec<(&str, Value, &str)> = vec![
            ("node", json!({ "node": "studio", "prefix": "D", "added_by": "x" }), "is mbp's prefix already"),
            ("node", json!({ "node": "mbp", "prefix": "M", "added_by": "x" }), "in the fleet already"),
            ("node", json!({ "node": "Studio", "prefix": "S", "added_by": "x" }), "isn't a node id"),
            ("node", json!({ "node": "studio", "prefix": "F", "added_by": "x" }), "isn't a docket prefix"),
            ("node", json!({ "node": "studio", "prefix": "SS", "added_by": "x" }), "isn't a docket prefix"),
            ("node", json!({ "node": "studio", "prefix": "S", "login": "a\u{202e}b", "added_by": "x" }), "login"),
            ("key", json!({ "node": "nope", "keyid": k.keyid(), "use": "hub", "name": "hub", "proof": "" }), "no node nope"),
            ("key", json!({ "node": "mbp", "keyid": k.keyid(), "use": "root", "name": "hub", "proof": "" }), "a key's use is"),
            ("key", json!({ "node": "mbp", "keyid": owner.keyid(), "use": "agent", "name": "x", "proof": "" }), "on the fleet log already"),
            ("key", json!({ "node": "mbp", "keyid": root.keyid(), "use": "agent", "name": "x", "proof": "" }), "never a node's"),
            ("key", key_data(&fid, "mbp", "owner", &k), "has a live owner key already"),
            ("key", json!({ "node": "mbp", "keyid": k.keyid(), "use": "hub", "name": "hub", "proof": B64.encode(k.sign(b"something else")) }), "isn't that key's signature"),
            // A proof made for another fleet, or another node, isn't this one's.
            (
                "key",
                json!({ "node": "mbp", "keyid": k.keyid(), "use": "hub", "name": "hub", "proof": B64.encode(k.sign(&key_message("ffffffffffffffffffffffffffffffff", "mbp", &k.keyid()))) }),
                "isn't that key's signature",
            ),
            ("revoke", json!({ "node": "mbp" }), "writes the fleet log"),
            ("revoke", json!({ "keyid": k.keyid() }), "no key"),
            ("revoke", json!({ "keyid": owner.keyid(), "node": "mbp" }), "one of them"),
            ("purge", json!({ "ids": [] }), "isn't built yet"),
            ("fleet", json!({ "id": fid, "name": "again", "root": root.keyid(), "local_is": "mbp" }), "made once"),
            ("member", json!({}), "isn't a fleet log kind"),
        ];
        for (kind, data, why) in bad {
            let e = log.push_as(kind, data.clone(), &root).unwrap_err().to_string();
            assert!(e.contains(why), "{kind} {data}: {e}");
        }
        // A person writing as someone other than root; an entry with a body.
        let mut e = Entry { data: key_data(&fid, "mbp", "hub", &k), ..Entry::new(LOG, "key", "2026-12-10T10:00:00.000Z", Actor::new("person", "you")) };
        assert!(log.roster.check(&e, &root.keyid(), "").unwrap_err().to_string().contains("the root's"));
        e.actor = Actor::new("person", "root");
        e.body = Some("hi".into());
        assert!(log.roster.check(&e, &root.keyid(), "").unwrap_err().to_string().contains("its data only"));
        // An entry taken once.
        let s = log.push("key", key_data(&fid, "mbp", "hub", &k)).unwrap();
        let mut r = log.roster.clone();
        r.seq -= 1;
        assert!(r.check(&s.entry().unwrap(), &root.keyid(), &s.id).unwrap_err().to_string().contains("already"));
    }

    #[test]
    fn a_log_that_was_changed_doesnt_fold() {
        let owner = Key::generate("owner");
        let (log, _) = Log::fleet(&[("mbp", "owner", &owner)]);
        let mut gone = log.entries.clone();
        gone.remove(1);
        assert!(Roster::fold(&gone).is_err());
        let mut swapped = log.entries.clone();
        swapped[2].envelope = swapped[2].envelope.replacen("\"sig\":\"", "\"sig\":\"A", 1);
        assert!(Roster::fold(&swapped).is_err());
        // A log that doesn't start with `fleet`.
        assert!(Roster::fold(&log.entries[1..]).is_err());
    }

    #[test]
    fn admission_takes_only_a_live_key_in_its_role_on_its_home_strand() {
        let (owner, hub, agent) = (Key::generate("owner"), Key::generate("hub"), Key::generate("agent-codex@local"));
        let (mut log, _) = Log::fleet(&[("mbp", "owner", &owner), ("mbp", "hub", &hub), ("mbp", "agent", &agent)]);
        let (s_owner, s_hub) = (Key::generate("owner"), Key::generate("hub"));
        log.push("node", json!({ "node": "studio", "prefix": "S", "added_by": "root" })).unwrap();
        let fid = log.roster.id.clone();
        log.push("key", key_data(&fid, "studio", "owner", &s_owner)).unwrap();
        log.push("key", key_data(&fid, "studio", "hub", &s_hub)).unwrap();
        let r = &log.roster;
        // The live record's shapes: person/owner, hub/hub (@local too), agent/agent.
        assert!(r.admits("D-12", "mbp", &entry("D-12", "note", "person", "you"), &owner.keyid()).is_ok());
        assert!(r.admits("D-12", "mbp", &entry("D-12", "turn", "hub", "hub@local"), &hub.keyid()).is_ok());
        assert!(r.admits("D-12", "mbp", &entry("D-12", "claim", "hub", "hub@mbp"), &hub.keyid()).is_ok());
        assert!(r.admits("D-12", "mbp", &entry("D-12", "memory", "agent", "codex@local"), &agent.keyid()).is_ok());
        assert!(r.admits("S-3", "studio", &entry("S-3", "open", "hub", "hub@studio"), &s_hub.keyid()).is_ok());
        let refused: Vec<(&str, &str, Entry, String, &str)> = vec![
            // A peer claiming the other's strand, node or keys.
            ("S-3", "studio", entry("S-3", "note", "hub", "hub@mbp"), hub.keyid(), "signed by mbp's key, on studio's strand"),
            ("S-3", "studio", entry("S-3", "note", "hub", "hub@mbp"), s_hub.keyid(), "isn't studio's"),
            // `@local` is mbp's only.
            ("S-3", "studio", entry("S-3", "note", "hub", "hub@local"), s_hub.keyid(), "isn't studio's"),
            // Roles.
            ("D-12", "mbp", entry("D-12", "note", "person", "you"), hub.keyid(), "signed by the owner key"),
            ("D-12", "mbp", entry("D-12", "note", "hub", "hub@mbp"), owner.keyid(), "signed by the hub key"),
            ("D-12", "mbp", entry("D-12", "note", "agent", "codex@mbp"), owner.keyid(), "signed by the agent key"),
            ("D-12", "mbp", entry("D-12", "turn", "agent", "codex@mbp"), agent.keyid(), "witnessed by a hub"),
            ("D-12", "mbp", entry("D-12", "claim", "person", "you"), owner.keyid(), "witnessed by a hub"),
            ("D-12", "mbp", entry("D-12", "note", "robot", "x"), owner.keyid(), "an actor of type"),
            ("D-12", "mbp", entry("D-12", "note", "hub", "hub"), hub.keyid(), "names no node"),
            // Not on the roster; not a fleet docket; the root.
            ("D-12", "mbp", entry("D-12", "note", "person", "you"), Key::generate("x").keyid(), "isn't on the fleet log"),
            ("T-1", "mbp", entry("T-1", "note", "person", "you"), owner.keyid(), "is no node's"),
            ("ACME-1", "mbp", entry("ACME-1", "note", "person", "you"), owner.keyid(), "is no node's"),
            ("D-12", "mbp", entry("D-13", "note", "person", "you"), owner.keyid(), "an entry for D-13"),
            (LOG, "mbp", entry(LOG, "node", "person", "root"), log.roster.root.clone(), "on its own"),
        ];
        for (d, strand, e, k, why) in refused {
            let err = r.admits(d, strand, &e, &k).unwrap_err().to_string();
            assert!(err.contains(why), "{d} {strand} {} {}: {err}", e.actor.typ, e.actor.id);
        }
        // Another Mac's docket, from the studio: whether its pen is the
        // studio's is the store's to say (fleet phase 6), not the log's.
        assert!(r.admits("D-12", "studio", &entry("D-12", "note", "hub", "hub@studio"), &s_hub.keyid()).is_ok());
        // A pen: from a hub, to another node there is.
        let pen = |to: &str| {
            let mut e = entry("D-12", "pen", "hub", "hub@mbp");
            e.data = json!({ "to": to, "request": { "by": "you" } });
            e
        };
        assert!(r.admits("D-12", "mbp", &pen("studio"), &hub.keyid()).is_ok());
        // Taken back by its home only from a node the log revoked.
        let reclaim = |revoked: &str| {
            let mut e = pen("mbp");
            e.data["request"] = json!({ "by": "fleet log", "how": "reclaim", "revoked": revoked });
            e
        };
        let err = r.admits("D-12", "mbp", &reclaim("studio"), &hub.keyid()).unwrap_err().to_string();
        assert!(err.contains("hasn't revoked"), "{err}");
        let mut by_studio = reclaim("mbp");
        by_studio.data["to"] = json!("studio");
        by_studio.actor = Actor::new("hub", "hub@studio");
        let err = r.admits("D-12", "studio", &by_studio, &s_hub.keyid()).unwrap_err().to_string();
        assert!(err.contains("only D-12's home"), "{err}");
        for (e, k, why) in [
            (pen("mbp"), hub.keyid(), "passes the pen to itself"),
            (pen("ghost"), hub.keyid(), "no node on the fleet log"),
            (pen("Bad Node"), hub.keyid(), "names no node"),
            (
                {
                    let mut e = pen("studio");
                    e.data["request"] = json!({});
                    e
                },
                hub.keyid(),
                "no one who asked",
            ),
            (
                {
                    let mut e = pen("studio");
                    e.actor = Actor::new("person", "you");
                    e
                },
                owner.keyid(),
                "witnessed by a hub",
            ),
        ] {
            let err = r.admits("D-12", "mbp", &e, &k).unwrap_err().to_string();
            assert!(err.contains(why), "{err}");
        }
    }

    #[test]
    fn a_revoked_key_signs_nothing_from_then_and_what_it_signed_before_stands() {
        let (owner, hub) = (Key::generate("owner"), Key::generate("hub"));
        let (mut log, _) = Log::fleet(&[("mbp", "owner", &owner), ("mbp", "hub", &hub)]);
        log.push("node", json!({ "node": "studio", "prefix": "S", "added_by": "root" })).unwrap();
        let s_hub = Key::generate("hub");
        log.push("key", key_data(&log.roster.id.clone(), "studio", "hub", &s_hub)).unwrap();
        // Revoked at 10:00 (the test log's time).
        log.push("revoke", json!({ "node": "studio", "reason": "stolen" })).unwrap();
        let at = |t: &str| Entry::new("S-3", "note", t, Actor::new("hub", "hub@studio"));
        assert!(log.roster.admits("S-3", "studio", &at("2026-12-10T09:59:59.999Z"), &s_hub.keyid()).is_ok());
        // Held from before stands; nothing new comes, whatever time it says.
        let err = log.roster.admits_new("S-3", "studio", &at("2026-12-10T09:59:59.999Z"), &s_hub.keyid()).unwrap_err().to_string();
        assert!(err.contains("nothing more of it is taken in"), "{err}");
        for t in ["2026-12-10T10:00:00.000Z", "2026-12-11T00:00:00.000Z", "not a time"] {
            assert!(log.roster.admits("S-3", "studio", &at(t), &s_hub.keyid()).is_err(), "{t}");
        }
        assert!(log.roster.live_now("studio", "hub").is_empty());
        // Its prefix stays its: no other node takes S.
        assert!(log.push("node", json!({ "node": "studio2", "prefix": "S", "added_by": "root" })).is_err());
        // A key revoked alone: the node's others stand, and a new hub key can follow.
        log.push("revoke", json!({ "keyid": hub.keyid(), "reason": "rotated" })).unwrap();
        let hub2 = Key::generate("hub");
        log.push("key", key_data(&log.roster.id.clone(), "mbp", "hub", &hub2)).unwrap();
        assert_eq!(log.roster.live_now("mbp", "hub"), [hub2.keyid().as_str()]);
        assert!(log.roster.admits("D-1", "mbp", &Entry::new("D-1", "note", "2026-12-12T00:00:00Z", Actor::new("person", "you")), &owner.keyid()).is_ok());
        let early = Entry::new("D-1", "turn", "2026-12-01T00:00:00Z", Actor::new("hub", "hub@mbp"));
        assert!(log.roster.admits("D-1", "mbp", &early, &hub.keyid()).is_ok(), "signed before it was revoked");
        assert!(log.roster.admits_new("D-1", "mbp", &early, &hub.keyid()).is_err(), "a backdated entry under a revoked key");
        assert!(log.roster.admits_new("D-1", "mbp", &Entry::new("D-1", "turn", "2026-12-12T00:00:00Z", Actor::new("hub", "hub@mbp")), &hub2.keyid()).is_ok());
    }
}
