//! Paired-hub admission checks on top of the read-only fleet log model in
//! [`crate::record::fleet_log`].

use anyhow::{Result, anyhow, bail, ensure};

use crate::record::Entry;
pub use crate::record::fleet_log::{LOG, Roster, key_message};
use crate::team::roster::short;

/// Kinds only a hub witnesses: never a person's or an agent's to sign.
pub const HUB_ONLY: &[&str] = &["claim", "turn", "release", "check", crate::record::fold::PEN];

impl Roster {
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
    use crate::record::Key;
    use crate::record::entry::Actor;
    pub use crate::record::fleet_log::tests::{Log, key_data};
    use serde_json::json;

    fn entry(docket: &str, kind: &str, typ: &str, id: &str) -> Entry {
        Entry::new(docket, kind, "2026-12-10T11:00:00.000Z", Actor::new(typ, id))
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
