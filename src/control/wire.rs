//! Shared request replay window, clock-skew refusal, and replay cache used by
//! signed worker transport (`/worker/v1/*`) and enrollment checks.

use anyhow::{Result, ensure};
use rusqlite::{Connection, params};
use std::collections::HashMap;

/// How far a signed request's timestamp may be from the receiver's clock.
pub const WINDOW_MS: i64 = 5 * 60 * 1000;

/// Schema for the persistent replay table (`fleet_seen`) and its expiry index.
pub const SEEN_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS fleet_seen (  -- requests that wrote here lately, so none is taken twice, even across a restart
  what TEXT PRIMARY KEY,     -- the key and the hash of what it signed
  at INTEGER NOT NULL        -- when it came, ms: forgotten after twice the window
);
-- Its expiry sweep (seen_put) reads by time: workers' requests make it busy.
CREATE INDEX IF NOT EXISTS fleet_seen_at ON fleet_seen(at);
";

/// Why a signed request was refused.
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

impl Seen {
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

/// Keep a signed request that writes, as `what` it signed: false when it's
/// kept already (a replay). Older ones than `keep_ms` are forgotten.
pub fn seen_put(c: &Connection, what: &str, now_ms: i64, keep_ms: i64) -> Result<bool> {
    c.execute("DELETE FROM fleet_seen WHERE at < ?1 AND what NOT LIKE 'nonce:%'", params![now_ms - keep_ms])?;
    Ok(c.execute("INSERT OR IGNORE INTO fleet_seen (what, at) VALUES (?1, ?2)", params![what, now_ms])? == 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skew_words_formats_seconds_and_minutes() {
        assert_eq!(skew_words(42_000), "42 s ahead");
        assert_eq!(skew_words(-42_000), "42 s behind");
        assert_eq!(skew_words(7 * 60_000), "7 min ahead");
        assert_eq!(skew_words(-600_000), "10 min behind");
    }

    #[test]
    fn seen_rejects_replays_in_memory_and_sqlite() {
        let mut seen = Seen::default();
        assert!(seen.remember("k\nabc", 1_000).is_ok());
        assert!(seen.remember("k\nabc", 2_000).unwrap_err().to_string().contains("sent twice"));

        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(SEEN_SCHEMA).unwrap();
        assert!(seen_put(&c, "k\nabc", 1_000, 600_000).unwrap());
        assert!(!seen_put(&c, "k\nabc", 2_000, 600_000).unwrap());
        assert!(seen_put(&c, "k\nabc", 700_000, 600_000).unwrap());
    }
}
