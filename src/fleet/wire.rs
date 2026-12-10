//! Signed requests between fleet hubs (Spec: Replication, "Transport").
//!
//! Every `/fleet/v1` request carries `x-wh-key` (the caller's hub key),
//! `x-wh-time` (Unix ms) and `x-wh-sig`: the key's Ed25519 signature over
//!
//! ```text
//! wh-fleet-req/v1
//! <fleet id>
//! <destination node>
//! <METHOD>
//! <path and query>
//! <x-wh-time>
//! <hex sha256 of the body>
//! ```
//!
//! The receiver checks the key is a live `hub` key on its roster, for a
//! node other than its own; the time is within 5 minutes of its own; and
//! the signature hasn't been seen before. The window guards against replay
//! only: entries are never held or refused for their time.

use anyhow::{Result, anyhow, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use sha2::Digest;
use std::collections::HashMap;

use super::roster::Roster;
use crate::record::{Key, hex, keys};

/// How far a request's time may be from the receiver's.
pub const WINDOW_MS: i64 = 5 * 60 * 1000;

/// The wire's version: a hub refuses to follow a peer on another.
pub const PROTOCOL: u32 = 1;

/// The lines a request's signature covers.
pub fn message(fleet: &str, to: &str, method: &str, path: &str, time_ms: i64, body: &[u8]) -> Vec<u8> {
    format!("wh-fleet-req/v1\n{fleet}\n{to}\n{}\n{path}\n{time_ms}\n{}", method.to_ascii_uppercase(), hex::encode(&sha2::Sha256::digest(body))).into_bytes()
}

/// The headers that sign a request.
pub fn sign(key: &Key, fleet: &str, to: &str, method: &str, path: &str, body: &[u8], now_ms: i64) -> [(&'static str, String); 3] {
    let sig = key.sign(&message(fleet, to, method, path, now_ms, body));
    [("x-wh-key", key.keyid()), ("x-wh-time", now_ms.to_string()), ("x-wh-sig", B64.encode(sig))]
}

/// A request as it came in.
pub struct Req<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub body: &'a [u8],
    pub key: Option<&'a str>,
    pub time: Option<&'a str>,
    pub sig: Option<&'a str>,
}

/// Why a request was refused.
#[derive(Debug)]
pub enum Refusal {
    /// Its time is this far from the receiver's (theirs less mine): the
    /// caller shows it ("studio's clock is 7 min ahead").
    Skew(i64),
    Other(anyhow::Error),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::Skew(ms) => write!(f, "the request's clock is {} off this hub's: more than 5 minutes", skew_words(*ms)),
            Refusal::Other(e) => write!(f, "{e:#}"),
        }
    }
}

impl From<anyhow::Error> for Refusal {
    fn from(e: anyhow::Error) -> Self {
        Refusal::Other(e)
    }
}

/// A clock difference in words: `7 min ahead`, `42 s behind`.
pub fn skew_words(ms: i64) -> String {
    let way = if ms >= 0 { "ahead" } else { "behind" };
    let s = ms.unsigned_abs() / 1000;
    if s >= 120 { format!("{} min {way}", (s + 30) / 60) } else { format!("{s} s {way}") }
}

/// Requests accepted lately, so each is accepted once. Only a request
/// that checked is remembered: nobody off the roster can fill it up.
#[derive(Default)]
pub struct Seen {
    seen: HashMap<String, i64>,
    pruned_at: i64,
}

/// A request that checked: who sent it, and what it's remembered by.
pub struct Checked {
    pub node: String,
    pub what: String,
}

impl Seen {
    /// Check a request to `me` against `roster` at `now_ms`: the node that
    /// sent it. It's remembered, so the same request is refused after.
    #[cfg(test)]
    pub fn check(&mut self, roster: &Roster, me: &str, req: &Req, now_ms: i64) -> std::result::Result<String, Refusal> {
        let c = verify(roster, me, req, now_ms)?;
        self.remember(&c.what, now_ms)?;
        Ok(c.node)
    }

    /// Remember a request that checked; a second time, it's refused.
    pub fn remember(&mut self, what: &str, now_ms: i64) -> Result<()> {
        if now_ms - self.pruned_at > WINDOW_MS || self.seen.len() >= 100_000 {
            self.seen.retain(|_, at| now_ms - *at <= 2 * WINDOW_MS);
            self.pruned_at = now_ms;
        }
        ensure!(self.seen.len() < 100_000, "too many requests");
        ensure!(self.seen.insert(what.to_string(), now_ms).is_none(), "a request sent twice");
        Ok(())
    }
}

/// Check a request to `me` against `roster` at `now_ms`, without
/// remembering it: its signature, its time, its key. Needs no lock.
pub fn verify(roster: &Roster, me: &str, req: &Req, now_ms: i64) -> std::result::Result<Checked, Refusal> {
    let (key, time, sig) = match (req.key, req.time, req.sig) {
        (Some(k), Some(t), Some(s)) if k.len() <= 80 && t.len() <= 20 && s.len() <= 128 => (k, t, s),
        (Some(_), Some(_), Some(_)) => return Err(anyhow!("its signing headers are too long").into()),
        _ => return Err(anyhow!("an unsigned request").into()),
    };
    let t: i64 = time.parse().map_err(|_| anyhow!("x-wh-time isn't a number"))?;
    // Any number a sender puts there, checked before its signature: no sum
    // of it may overflow.
    let off = t.checked_sub(now_ms).ok_or_else(|| anyhow!("x-wh-time isn't a time"))?;
    if off.unsigned_abs() > WINDOW_MS as u64 {
        return Err(Refusal::Skew(off));
    }
    Ok(signed(roster, me, req, key, t, sig)?)
}

fn signed(roster: &Roster, me: &str, req: &Req, key: &str, t: i64, sig: &str) -> Result<Checked> {
    let node = roster
        .keys
        .get(key)
        .filter(|k| k.use_ == "hub" && roster.live_now(&k.node, "hub").contains(&key))
        .map(|k| k.node.clone())
        .ok_or_else(|| anyhow!("signed by a key that isn't a live hub key in this fleet"))?;
    ensure!(node != me, "signed by this hub's own key: a request comes from a peer");
    let raw = B64.decode(sig).map_err(|_| anyhow!("x-wh-sig isn't base64"))?;
    let msg = message(&roster.id, me, req.method, req.path, t, req.body);
    ensure!(keys::verify_by(key, &msg, &raw), "the request's signature doesn't match it");
    // Remembered by what was signed, not by the signature's spelling: a
    // second signature over the same request is the same request.
    let what = format!("{key}\n{}", hex::encode(&sha2::Sha256::digest(&msg)));
    Ok(Checked { node, what })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::roster::tests::{Log, key_data};
    use serde_json::json;

    fn fleet() -> (Log, Key, Key) {
        let (m_hub, s_hub) = (Key::generate("hub"), Key::generate("hub"));
        let (mut log, _) = Log::fleet(&[("mbp", "hub", &m_hub)]);
        log.push("node", json!({ "node": "studio", "prefix": "S", "added_by": "root" })).unwrap();
        let d = key_data(&log.roster.id.clone(), "studio", "hub", &s_hub);
        log.push("key", d).unwrap();
        (log, m_hub, s_hub)
    }

    fn req<'a>(h: &'a [(&'static str, String); 3], path: &'a str, body: &'a [u8]) -> Req<'a> {
        Req { method: "GET", path, body, key: Some(&h[0].1), time: Some(&h[1].1), sig: Some(&h[2].1) }
    }

    #[test]
    fn a_peers_request_checks_once() {
        let (log, _, s_hub) = fleet();
        let now = 1_800_000_000_000;
        let h = sign(&s_hub, &log.roster.id, "mbp", "GET", "/fleet/v1/changes?after=3", b"", now);
        let mut seen = Seen::default();
        assert_eq!(seen.check(&log.roster, "mbp", &req(&h, "/fleet/v1/changes?after=3", b""), now + 1000).unwrap(), "studio");
        let again = seen.check(&log.roster, "mbp", &req(&h, "/fleet/v1/changes?after=3", b""), now + 2000).unwrap_err().to_string();
        assert!(again.contains("sent twice"), "{again}");
    }

    #[test]
    fn anything_changed_or_out_of_place_is_refused() {
        let (mut log, m_hub, s_hub) = fleet();
        let now = 1_800_000_000_000;
        let fid = log.roster.id.clone();
        let check = |roster: &Roster, h: &[(&'static str, String); 3], me: &str, path: &str, body: &[u8], at: i64| {
            Seen::default().check(roster, me, &req(h, path, body), at).map_err(|e| e.to_string())
        };
        let h = sign(&s_hub, &fid, "mbp", "GET", "/p", b"", now);
        // Another path, body, destination, fleet; the wrong time; its own key.
        assert!(check(&log.roster, &h, "mbp", "/q", b"", now).unwrap_err().contains("doesn't match"));
        assert!(check(&log.roster, &h, "mbp", "/p", b"x", now).unwrap_err().contains("doesn't match"));
        assert!(check(&log.roster, &h, "studio", "/p", b"", now).unwrap_err().contains("own key"));
        let other_fleet = sign(&s_hub, "ffffffffffffffffffffffffffffffff", "mbp", "GET", "/p", b"", now);
        assert!(check(&log.roster, &other_fleet, "mbp", "/p", b"", now).unwrap_err().contains("doesn't match"));
        let to_studio = sign(&s_hub, &fid, "studio", "GET", "/p", b"", now);
        assert!(check(&log.roster, &to_studio, "mbp", "/p", b"", now).unwrap_err().contains("doesn't match"));
        let mine = sign(&m_hub, &fid, "mbp", "GET", "/p", b"", now);
        assert!(check(&log.roster, &mine, "mbp", "/p", b"", now).unwrap_err().contains("own key"));
        match Seen::default().check(&log.roster, "mbp", &req(&h, "/p", b""), now - 7 * 60_000) {
            Err(Refusal::Skew(ms)) => assert_eq!(skew_words(ms), "7 min ahead"),
            other => panic!("{:?}", other.map_err(|e| e.to_string())),
        }
        assert!(check(&log.roster, &h, "mbp", "/p", b"", now + WINDOW_MS).is_ok(), "the edge of the window");
        // A time at either end of the numbers: refused, before any signature, without overflow.
        for far in [i64::MIN, i64::MAX, -1] {
            let mut odd = h.clone();
            odd[1].1 = far.to_string();
            let e = check(&log.roster, &odd, "mbp", "/p", b"", now).unwrap_err();
            assert!(e.contains("isn't a time") || e.contains("off this hub's"), "{far}: {e}");
        }
        assert!(check(&log.roster, &h, "mbp", "/p", b"", i64::MIN).is_err() && check(&log.roster, &h, "mbp", "/p", b"", i64::MAX).is_err());
        // Not a hub key, or no key at all.
        let stranger = Key::generate("hub");
        assert!(check(&log.roster, &sign(&stranger, &fid, "mbp", "GET", "/p", b"", now), "mbp", "/p", b"", now).unwrap_err().contains("isn't a live hub key"));
        let unsigned = Req { method: "GET", path: "/p", body: b"", key: None, time: None, sig: None };
        assert!(Seen::default().check(&log.roster, "mbp", &unsigned, now).unwrap_err().to_string().contains("unsigned"));
        // Revoked: refused from then on.
        log.push("revoke", json!({ "keyid": s_hub.keyid(), "reason": "rotated" })).unwrap();
        assert!(check(&log.roster, &h, "mbp", "/p", b"", now).unwrap_err().contains("isn't a live hub key"));
        assert_eq!((skew_words(42_000), skew_words(-42_000), skew_words(-600_000)), ("42 s ahead".into(), "42 s behind".into(), "10 min behind".into()));
    }
}
