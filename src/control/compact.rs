//! Compaction (docs/fleet-v2.md §21.5, §21.6): the change feed's floor,
//! and the event store's tombstones and stream floors. Hourly, in batches
//! of 5,000 rows, each in its own transaction under the hub lock.
//!
//! - **The feed** (`changes_batch`): change rows older than
//!   `execution.changes_keep` go, but the newest 100,000 always stay. Only
//!   a prefix by `seq` goes, so meta `exec.changes_floor` (the lowest kept
//!   `seq` − 1) says exactly what's gone; `control::changes` answers a
//!   cursor below it with 410.
//! - **The event store** (`events_batch`): after `execution.events_keep`,
//!   the events of attempts Ended that long ago, and principal-stream
//!   events acked that long ago, lose their bytes and keep `digest`,
//!   `event_id`, `disposition`, `reason` and `entry` (a tombstone), so a
//!   resend is still a duplicate or a conflict, as before. After
//!   `execution.events_drop`, those rows go, and so do an archived
//!   enrollment's (V14c); each stream's `exec_cursors.floor` says how far.
//!   A resend at or below it is acknowledged and admits nothing
//!   (`below_floor`, admission's check).
//! - A held attempt (V8: Ended by mark-lost or a supersede, and still
//!   charged) keeps its events whole until it's released: its stop proof
//!   may still come.
//! - A live stream a conflict stopped keeps its marker
//!   (`<stream>!conflict`), as a tombstone, so it stays stopped.
//!
//! M3-F supervises `run` in `serve`.

use std::time::Duration;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

use super::changes::META_CHANGES_FLOOR;
use crate::hub::Shared;

/// The newest change rows always kept (§21.5).
pub const KEEP_NEWEST: u64 = 100_000;

/// Rows per transaction (§21.5, §21.6).
pub const BATCH: u64 = 5_000;

/// How often compaction runs.
const EVERY: Duration = Duration::from_secs(3600);

/// The first pass waits this long after the hub starts, out of boot's way.
const FIRST_AFTER: Duration = Duration::from_secs(60);

/// How long each kind is kept, in milliseconds (§18.13).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Keep {
    pub changes_ms: u64,
    pub events_keep_ms: u64,
    /// Never less than `events_keep_ms` (the settings say so).
    pub events_drop_ms: u64,
}

impl Keep {
    fn from_settings() -> Keep {
        let s = crate::settings::registry::execution_settings();
        Keep { changes_ms: s.changes_keep_ms, events_keep_ms: s.events_keep_ms, events_drop_ms: s.events_drop_ms }
    }
}

/// What a pass did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pass {
    /// Change rows deleted.
    pub changes: u64,
    /// Event rows that lost their bytes.
    pub tombstoned: u64,
    /// Event rows deleted.
    pub dropped: u64,
}

/// Every hour for as long as the hub runs: supervised in `serve` (M3-F).
#[allow(dead_code)] // M3-F supervises it in `serve`.
pub async fn run(shared: Shared) {
    tokio::time::sleep(FIRST_AFTER).await;
    let mut t = tokio::time::interval(EVERY);
    loop {
        t.tick().await;
        match pass(&shared, &Keep::from_settings()).await {
            Ok(p) if p != Pass::default() => say!("compaction: {} change rows, {} events kept as their digests, {} events dropped", p.changes, p.tombstoned, p.dropped),
            Ok(_) => {}
            Err(e) => say!("compaction stopped for this hour: {e:#}"),
        }
    }
}

/// One pass: the feed, then the event store, each batch in its own
/// transaction under the lock, with the lock let go between them.
pub async fn pass(shared: &Shared, keep: &Keep) -> Result<Pass> {
    let mut out = Pass::default();
    loop {
        let n = {
            let mut core = shared.lock();
            let now = core.clock.wall();
            core.store.write(|tx| changes_batch(tx.conn(), &now, keep.changes_ms, KEEP_NEWEST, BATCH))?
        };
        out.changes += n;
        if n < BATCH {
            break;
        }
        tokio::task::yield_now().await;
    }
    loop {
        let e = {
            let mut core = shared.lock();
            let now = core.clock.wall();
            core.store.write(|tx| events_batch(tx.conn(), &now, keep, BATCH))?
        };
        out.tombstoned += e.tombstoned;
        out.dropped += e.dropped;
        if e.tombstoned + e.dropped < BATCH {
            break;
        }
        tokio::task::yield_now().await;
    }
    Ok(out)
}

/// `now` less `ms`, as the store writes times (RFC 3339, UTC, to the
/// millisecond), so it compares as text; none if `now` doesn't parse.
fn before(now: &str, ms: u64) -> Option<String> {
    let t = crate::time::parse(now)?;
    crate::time::from_unix_ms((t.unix_timestamp_nanos() / 1_000_000) as i64 - i64::try_from(ms).unwrap_or(i64::MAX / 2))
}

// ---- the change feed (§21.5) --------------------------------------------------------------

/// The feed's floor: meta `exec.changes_floor`, 0 when nothing was compacted.
pub fn changes_floor(c: &Connection) -> Result<u64> {
    let v: Option<String> = c.query_row("SELECT v FROM meta WHERE k = ?1", [META_CHANGES_FLOOR], |r| r.get(0)).optional()?;
    Ok(v.and_then(|v| v.parse().ok()).unwrap_or(0))
}

/// One batch of the feed's compaction: at most `batch` of the oldest
/// change rows, each older than `keep_ms` and outside the newest
/// `keep_newest`, deleted as a prefix by `seq`; then the floor raised to
/// the lowest kept `seq` − 1. How many it deleted.
pub fn changes_batch(c: &Connection, now: &str, keep_ms: u64, keep_newest: u64, batch: u64) -> Result<u64> {
    let Some(cut) = before(now, keep_ms) else { return Ok(0) };
    // The oldest of the newest `keep_newest`: it and everything after it stay.
    let newest_kept: Option<i64> = match keep_newest {
        0 => None,
        n => match c.query_row("SELECT seq FROM exec_changes ORDER BY seq DESC LIMIT 1 OFFSET ?1", [n as i64 - 1], |r| r.get(0)).optional()? {
            Some(s) => Some(s),
            // Fewer rows than that: every one stays.
            None => return Ok(0),
        },
    };
    // The first row still young: only the prefix before it is old enough,
    // so the floor says exactly what's gone.
    let young: Option<i64> = c.query_row("SELECT seq FROM exec_changes WHERE at >= ?1 ORDER BY seq LIMIT 1", [&cut], |r| r.get(0)).optional()?;
    let upto = match [newest_kept, young].into_iter().flatten().min() {
        Some(stays) => stays - 1,
        None => c.query_row("SELECT COALESCE(MAX(seq), 0) FROM exec_changes", [], |r| r.get(0))?,
    };
    let end: i64 = c
        .query_row("SELECT seq FROM exec_changes WHERE seq <= ?1 ORDER BY seq LIMIT 1 OFFSET ?2", params![upto, batch.max(1) as i64 - 1], |r| r.get(0))
        .optional()?
        .unwrap_or(upto);
    let n = c.execute("DELETE FROM exec_changes WHERE seq <= ?1", [end])? as u64;
    if n == 0 {
        return Ok(0);
    }
    let lowest: Option<i64> = c.query_row("SELECT MIN(seq) FROM exec_changes", [], |r| r.get(0))?;
    let floor = lowest.map_or(end, |l| l - 1).max(0) as u64;
    let floor = floor.max(changes_floor(c)?);
    c.execute("INSERT OR REPLACE INTO meta (k, v) VALUES (?1, ?2)", params![META_CHANGES_FLOOR, floor.to_string()])?;
    Ok(n)
}

// ---- the event store (§21.6) --------------------------------------------------------------

/// What one batch of the event store's compaction did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Events {
    pub tombstoned: u64,
    pub dropped: u64,
}

/// Admission's check (§21.6, a line in `admit::batch`): a resend at `seq`
/// on a stream at or below the floor compaction left, whose row is gone.
/// It's acknowledged (the cursor answered again), admitted nowhere,
/// counted `stale` and logged `below_floor`.
#[allow(dead_code)] // `admit::batch` calls it (M3-B's line).
pub fn below_floor(c: &Connection, principal: &str, stream: &str, seq: u64) -> Result<bool> {
    let floor: Option<i64> = c.query_row("SELECT floor FROM exec_cursors WHERE principal = ?1 AND stream = ?2", params![principal, stream], |r| r.get(0)).optional()?;
    Ok(floor.is_some_and(|f| f > 0 && seq <= f as u64))
}

/// A stream's floor: 0 when nothing of it was dropped.
pub fn stream_floor(c: &Connection, principal: &str, stream: &str) -> Result<u64> {
    let floor: Option<i64> = c.query_row("SELECT floor FROM exec_cursors WHERE principal = ?1 AND stream = ?2", params![principal, stream], |r| r.get(0)).optional()?;
    Ok(floor.unwrap_or(0).max(0) as u64)
}

/// One batch of the event store's compaction: at most about `batch` rows
/// dropped (rows past `events_drop`), then tombstoned (rows past
/// `events_keep`).
pub fn events_batch(c: &Connection, now: &str, keep: &Keep, batch: u64) -> Result<Events> {
    let (Some(keep_cut), Some(drop_cut)) = (before(now, keep.events_keep_ms), before(now, keep.events_drop_ms.max(keep.events_keep_ms))) else {
        return Ok(Events::default());
    };
    let mut out = Events::default();
    let mut left = batch;

    // Dropped: attempts Ended before the cut, released, with rows left.
    for (principal, stream) in ended_attempts(c, &drop_cut, false)? {
        if left == 0 {
            return Ok(out);
        }
        let n = drop_prefix(c, &principal, &stream, i64::MAX, left)?;
        out.dropped += n;
        left -= n.min(left);
    }
    // Principal streams, by when each event was acked; an archived
    // enrollment's (`worker:<id>#<n>`) whole, its conflict marker with it.
    for principal in principals(c)? {
        if left == 0 {
            return Ok(out);
        }
        let first_young: Option<i64> = c
            .query_row("SELECT seq FROM exec_events WHERE principal = ?1 AND stream = 'principal' AND received_at >= ?2 ORDER BY seq LIMIT 1", params![principal, drop_cut], |r| {
                r.get(0)
            })
            .optional()?;
        let n = drop_prefix(c, &principal, "principal", first_young.map_or(i64::MAX, |s| s - 1), left)?;
        out.dropped += n;
        left -= n.min(left);
        if principal.contains('#') && left > 0 {
            let n = c.execute(
                "DELETE FROM exec_events WHERE rowid IN (SELECT rowid FROM exec_events WHERE principal = ?1 AND stream = 'principal!conflict' AND received_at < ?2 LIMIT ?3)",
                params![principal, drop_cut, left as i64],
            )? as u64;
            out.dropped += n;
            left -= n.min(left);
        }
    }

    // Tombstones: the same, past the shorter cut, conflict markers included.
    for (principal, stream) in ended_attempts(c, &keep_cut, true)? {
        if left == 0 {
            return Ok(out);
        }
        let n = c.execute(
            "UPDATE exec_events SET bytes = '' WHERE rowid IN (SELECT rowid FROM exec_events WHERE principal = ?1 AND stream IN (?2, ?2 || '!conflict') AND bytes <> '' LIMIT ?3)",
            params![principal, stream, left as i64],
        )? as u64;
        out.tombstoned += n;
        left -= n.min(left);
    }
    for principal in principals(c)? {
        if left == 0 {
            return Ok(out);
        }
        let n = c.execute(
            "UPDATE exec_events SET bytes = '' WHERE rowid IN (SELECT rowid FROM exec_events
               WHERE principal = ?1 AND stream IN ('principal', 'principal!conflict') AND bytes <> '' AND received_at < ?2 LIMIT ?3)",
            params![principal, keep_cut, left as i64],
        )? as u64;
        out.tombstoned += n;
        left -= n.min(left);
    }
    Ok(out)
}

/// Each attempt Ended before `cut` and not held, as (principal, stream),
/// that has rows left to drop, or (with `tombstones`) rows with bytes.
fn ended_attempts(c: &Connection, cut: &str, tombstones: bool) -> Result<Vec<(String, String)>> {
    let has = if tombstones {
        "e.stream IN ('attempt:' || a.run_id || '.' || a.n, 'attempt:' || a.run_id || '.' || a.n || '!conflict') AND e.bytes <> ''"
    } else {
        "e.stream = 'attempt:' || a.run_id || '.' || a.n"
    };
    let mut st = c.prepare(&format!(
        "SELECT 'worker:' || a.worker_id, 'attempt:' || a.run_id || '.' || a.n FROM exec_attempts a
         WHERE a.phase = 'ended' AND a.held = 0 AND a.ended_at IS NOT NULL AND a.ended_at < ?1 AND a.worker_id IS NOT NULL
           AND EXISTS (SELECT 1 FROM exec_events e WHERE e.principal = 'worker:' || a.worker_id AND {has})
         ORDER BY a.ended_at, a.run_id, a.n"
    ))?;
    let out = st.query_map([cut], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    Ok(out)
}

/// Every principal with a principal stream, live or archived (V14c).
fn principals(c: &Connection) -> Result<Vec<String>> {
    let mut st = c.prepare("SELECT principal FROM exec_cursors WHERE stream = 'principal' ORDER BY principal")?;
    let out = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    Ok(out)
}

/// A stream's rows at or below `upto`, oldest first, at most `budget` of
/// them, dropped; its floor raised to the last one dropped (never past its
/// committed cursor). How many it dropped.
fn drop_prefix(c: &Connection, principal: &str, stream: &str, upto: i64, budget: u64) -> Result<u64> {
    if budget == 0 {
        return Ok(0);
    }
    let end: Option<i64> = c
        .query_row(
            "SELECT seq FROM exec_events WHERE principal = ?1 AND stream = ?2 AND seq <= ?3 ORDER BY seq LIMIT 1 OFFSET ?4",
            params![principal, stream, upto, budget as i64 - 1],
            |r| r.get(0),
        )
        .optional()?;
    let end = match end {
        Some(e) => e,
        None => match c
            .query_row("SELECT MAX(seq) FROM exec_events WHERE principal = ?1 AND stream = ?2 AND seq <= ?3", params![principal, stream, upto], |r| r.get::<_, Option<i64>>(0))?
        {
            Some(e) => e,
            None => return Ok(0),
        },
    };
    let n = c.execute("DELETE FROM exec_events WHERE principal = ?1 AND stream = ?2 AND seq <= ?3", params![principal, stream, end])? as u64;
    c.execute("UPDATE exec_cursors SET floor = MAX(floor, MIN(?3, committed)) WHERE principal = ?1 AND stream = ?2", params![principal, stream, end])?;
    Ok(n)
}

#[cfg(test)]
mod tests;
