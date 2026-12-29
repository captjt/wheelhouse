//! Checking a docket's record: ids, order, chain, signatures, and payloads.

use serde::Serialize;

use super::{Envelope, Stored, chain, hex};
use crate::crypto::PublicKey;

#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub docket: String,
    pub ok: bool,
    pub entries: usize,
    /// The head the entries chain to, when they do.
    pub head: Option<String>,
    pub problems: Vec<String>,
}

/// Check `entries` (in stored order) against the keys `resolve` knows
/// (supports both `mldsa65:` and legacy `ed25519:`).
pub fn verify_with(docket: &str, entries: &[Stored], resolve: impl Fn(&str) -> Option<PublicKey>) -> Report {
    let mut problems = Vec::new();
    let mut prev = chain::GENESIS;
    let mut chained = true;
    for (i, s) in entries.iter().enumerate() {
        let want_seq = i as i64 + 1;
        let at = format!("#{}", s.seq);
        if s.seq != want_seq {
            problems.push(format!("{at}: expected #{want_seq} here; an entry is missing or out of order"));
        }
        let id = chain::entry_id(s.envelope.as_bytes());
        if chain::id_string(&id) != s.id {
            problems.push(format!("{at}: its bytes don't match its id: the entry was changed"));
        }
        if chained {
            let c = chain::next(&prev, &id);
            if hex::encode(&c) != s.chain {
                problems.push(format!("{at}: the chain breaks here"));
                chained = false;
            }
            prev = c;
        }
        match serde_json::from_str::<Envelope>(&s.envelope) {
            Err(e) => problems.push(format!("{at}: not an envelope: {e}")),
            Ok(env) => {
                if let Err(e) = env.verify_entry_with(&resolve) {
                    problems.push(format!("{at}: {e}"));
                }
                match env.payload_bytes().ok().and_then(|b| serde_json::from_slice::<super::Entry>(&b).ok()) {
                    None => problems.push(format!("{at}: the payload isn't an entry")),
                    Some(e) if e.docket != docket => problems.push(format!("{at}: an entry for {}, not {docket}", e.docket)),
                    Some(e) if e.v != 1 => problems.push(format!("{at}: entry version {}", e.v)),
                    Some(_) => {}
                }
            }
        }
    }
    Report { docket: docket.to_string(), ok: problems.is_empty(), entries: entries.len(), head: (chained && !entries.is_empty()).then(|| hex::encode(&prev)), problems }
}

/// Check `entries` (in stored order) against legacy inline `ed25519:` keys `known` accepts.
pub fn verify(docket: &str, entries: &[Stored], known: impl Fn(&str) -> bool) -> Report {
    verify_with(docket, entries, |k| known(k).then(|| PublicKey::from_ed25519_keyid(k)).flatten())
}

/// The pen (fleet phase 6), along a docket's one chain (in stored order):
/// each entry written by the node holding the pen at its place (`node`,
/// whose hub ordered it), and signed with one of that node's keys
/// (`key_of(keyid, node)`); a `pen` entry passes it on, only to a node
/// there is (`is_node`). `home` holds it first. A node the fleet log
/// revoked (`revoked_at`: when) holds no pen from then: the home takes it
/// back with one `pen` to itself, dated at or after. What's wrong, by place.
pub fn pen(entries: &[Stored], home: &str, key_of: impl Fn(&str, &str) -> bool, is_node: impl Fn(&str) -> bool, revoked_at: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let mut problems = Vec::new();
    let mut holder = home.to_string();
    for s in entries {
        let at = format!("#{}", s.seq);
        let e = s.entry().ok();
        // Taken back by its home from a revoked node: the one entry it may write.
        let reclaim = e.as_ref().is_some_and(|e| {
            e.kind == super::fold::PEN
                && super::fold::pen_to(e) == Some(home)
                && e.data["request"]["how"] == "reclaim"
                && revoked_at(&holder).is_some_and(|r| crate::time::parse(&e.at).zip(crate::time::parse(&r)).is_some_and(|(a, r)| a >= r))
        });
        let writer = if reclaim && s.node == home { home.to_string() } else { holder.clone() };
        if s.node != writer {
            problems.push(format!("{at}: written by {}, while the pen was {holder}'s", s.node));
        }
        if let Some(k) = s.keyid()
            && !key_of(&k, &writer)
        {
            problems.push(format!("{at}: signed by a key that isn't {writer}'s, who held the pen"));
        }
        let Some(e) = e else { continue };
        if reclaim && s.node == home {
            holder = home.to_string();
            continue;
        }
        if e.kind == super::fold::PEN {
            match super::fold::pen_to(&e) {
                Some(to) if to == holder => problems.push(format!("{at}: passes the pen to {to}, who holds it")),
                Some(to) if !is_node(to) => problems.push(format!("{at}: passes the pen to {to}, no node of the fleet's")),
                Some(to) => holder = to.to_string(),
                None => problems.push(format!("{at}: a pen entry that names no node")),
            }
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::Algorithm;
    use crate::record::entry::Actor;
    use crate::record::{Entry, Key, fold};

    /// A small docket: three entries, chained.
    fn docket(key: &Key) -> Vec<Stored> {
        let mut prev = chain::GENESIS;
        let mut out = Vec::new();
        let entries = [
            Entry::new("D-1", "open", "2026-11-17T10:00:00.000Z", Actor::new("person", "you")).body("Retry failed webhooks"),
            Entry::new("D-1", "note", "2026-11-17T10:01:00.000Z", Actor::new("person", "you")).body("cap it at 3"),
            Entry::new("D-1", "set", "2026-11-17T10:02:00.000Z", Actor::new("person", "you")).data(serde_json::json!({ "status": "done" })),
        ];
        for (i, e) in entries.iter().enumerate() {
            let env = Envelope::sign(&e.to_bytes(), key).to_string_compact();
            let id = chain::entry_id(env.as_bytes());
            prev = chain::next(&prev, &id);
            out.push(Stored { docket: "D-1".into(), node: "mbp".into(), seq: i as i64 + 1, id: chain::id_string(&id), chain: hex::encode(&prev), envelope: env });
        }
        out
    }

    #[test]
    fn a_whole_record_checks() {
        for alg in [Algorithm::MlDsa65, Algorithm::Ed25519] {
            let key = Key::generate_alg("owner", alg);
            let id = key.keyid();
            let pk = key.public_key().clone();
            let d = docket(&key);
            let r = verify_with("D-1", &d, |k| (k == id).then(|| pk.clone()));
            assert!(r.ok, "{alg}: {:?}", r.problems);
            assert_eq!(r.head.as_deref(), Some(d[2].chain.as_str()));
        }
    }

    #[test]
    fn a_changed_byte_fails() {
        let key = Key::generate("owner");
        let id = key.keyid();
        let pk = key.public_key().clone();
        let mut d = docket(&key);
        d[1].envelope = d[1].envelope.replacen("\"sig\":\"", "\"sig\":\"A", 1);
        let r = verify_with("D-1", &d, |k| (k == id).then(|| pk.clone()));
        assert!(!r.ok);
        assert!(r.problems.iter().any(|p| p.contains("#2") && p.contains("changed")), "{:?}", r.problems);
    }

    #[test]
    fn a_rewritten_entry_with_fresh_ids_still_fails_its_signature() {
        let key = Key::generate("owner");
        let id = key.keyid();
        let pk = key.public_key().clone();
        let mut d = docket(&key);
        // Change the payload, then recompute every id and chain value, as
        // someone rewriting history without the key would.
        let mut env: Envelope = serde_json::from_str(&d[1].envelope).unwrap();
        let mut e: Entry = serde_json::from_slice(&env.payload_bytes().unwrap()).unwrap();
        e.body = Some("cap it at 30".into());
        use base64::Engine;
        env.payload = base64::engine::general_purpose::STANDARD.encode(e.to_bytes());
        d[1].envelope = env.to_string_compact();
        let mut prev = chain::GENESIS;
        for s in d.iter_mut() {
            let i = chain::entry_id(s.envelope.as_bytes());
            prev = chain::next(&prev, &i);
            s.id = chain::id_string(&i);
            s.chain = hex::encode(&prev);
        }
        let r = verify_with("D-1", &d, |k| (k == id).then(|| pk.clone()));
        assert!(!r.ok);
        assert!(r.problems.iter().any(|p| p.contains("#2") && p.contains("signature")), "{:?}", r.problems);
    }

    #[test]
    fn a_removed_entry_fails() {
        let key = Key::generate("owner");
        let id = key.keyid();
        let pk = key.public_key().clone();
        let mut d = docket(&key);
        d.remove(1);
        let r = verify_with("D-1", &d, |k| (k == id).then(|| pk.clone()));
        assert!(!r.ok);
        assert!(r.problems.iter().any(|p| p.contains("missing or out of order")), "{:?}", r.problems);
        assert!(r.problems.iter().any(|p| p.contains("chain breaks")), "{:?}", r.problems);
    }

    #[test]
    fn a_reordered_pair_fails() {
        let key = Key::generate("owner");
        let id = key.keyid();
        let pk = key.public_key().clone();
        let mut d = docket(&key);
        d.swap(1, 2);
        let r = verify_with("D-1", &d, |k| (k == id).then(|| pk.clone()));
        assert!(!r.ok);
        assert!(r.problems.iter().any(|p| p.contains("chain breaks")), "{:?}", r.problems);
    }

    #[test]
    fn an_unknown_key_fails() {
        let key = Key::generate("owner");
        let d = docket(&key);
        let r = verify_with("D-1", &d, |_| None);
        assert!(!r.ok);
    }

    #[test]
    fn mixed_ed25519_and_mldsa65_record_verifies() {
        let old = Key::generate_ed25519("owner");
        let new = Key::generate("owner");
        let mut prev = chain::GENESIS;
        let mut stored = Vec::new();
        for (i, (body, key)) in [("before rotation", &old), ("after rotation", &new)].into_iter().enumerate() {
            let e = Entry::new("D-1", if i == 0 { "open" } else { "note" }, "2026-12-29T10:00:00.000Z", Actor::new("person", "you")).body(body);
            let env = Envelope::sign(&e.to_bytes(), key).to_string_compact();
            let id = chain::entry_id(env.as_bytes());
            prev = chain::next(&prev, &id);
            stored.push(Stored { docket: "D-1".into(), node: "mbp".into(), seq: i as i64 + 1, id: chain::id_string(&id), chain: hex::encode(&prev), envelope: env });
        }
        let map: std::collections::BTreeMap<String, PublicKey> = [(old.keyid(), old.public_key().clone()), (new.keyid(), new.public_key().clone())].into_iter().collect();
        let r = verify_with("D-1", &stored, |k| map.get(k).cloned());
        assert!(r.ok, "{:?}", r.problems);
    }

    #[test]
    fn the_fold_reads_the_record() {
        let key = Key::generate("owner");
        let d = docket(&key);
        let entries: Vec<Entry> = d.iter().map(|s| s.entry().unwrap()).collect();
        let st = fold::fold("D-1", d.iter().zip(&entries).map(|(s, e)| (s.node.as_str(), s.seq, s.chain.as_str(), e)));
        assert_eq!(st.title, "Retry failed webhooks");
        assert_eq!(st.status, "done");
        assert_eq!(st.notes, 1);
        assert_eq!(st.entries, 3);
        assert_eq!(st.head, d[2].chain);
        assert_eq!(st.ended_at.as_deref(), Some("2026-11-17T10:02:00.000Z"));
    }
}
