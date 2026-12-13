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
//!   (`below_floor`, admission's check, which counts them).
//! - A held attempt (V8: Ended by mark-lost or a supersede, and still
//!   charged) keeps its events whole until it's released: its stop proof
//!   may still come.
//! - A live stream a conflict stopped keeps its marker
//!   (`<stream>!conflict`), as a tombstone, so it stays stopped.
//!
//! M3-F supervises `run` in `serve`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

use super::changes::META_CHANGES_FLOOR;
use crate::hub::Shared;

/// The newest change rows always kept (§21.5).
pub const KEEP_NEWEST: u64 = 100_000;

/// Rows per transaction (§21.5, §21.6).
pub const BATCH: u64 = 5_000;

/// Event bytes per transaction, beside its rows (M3-D r1): 2 MiB.
pub const BATCH_BYTES: u64 = 2 << 20;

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
    let mut told = below_floor_seen();
    loop {
        t.tick().await;
        let p = pass(&shared, &Keep::from_settings()).await;
        let seen = below_floor_seen();
        match p {
            Ok(p) => {
                if let Some(line) = summary(&p, seen - told) {
                    say!("{line}");
                }
            }
            Err(e) => say!("compaction stopped for this hour: {e:#}"),
        }
        told = seen;
    }
}

/// Compaction's hourly line, with the resends acknowledged at or below a
/// floor since the last one (§21.6's `stale` count); none for an hour with
/// nothing to say.
pub fn summary(p: &Pass, resends: u64) -> Option<String> {
    if *p == Pass::default() && resends == 0 {
        return None;
    }
    Some(format!(
        "compaction: {} change rows, {} events kept as their digests, {} events dropped; {resends} resends at or below a floor acknowledged",
        p.changes, p.tombstoned, p.dropped
    ))
}

/// Compaction's index (M3-D r1): Ended attempts by when they ended, for
/// finding those past a cut. Partial, so no query of another phase reads
/// it (the attention list keeps `exec_attempts_active`). Made at every
/// open, right after `migrate_m3`, which may rebuild `exec_attempts`
/// without it.
pub fn migrate(c: &Connection) -> Result<()> {
    c.execute_batch("CREATE INDEX IF NOT EXISTS exec_attempts_ended ON exec_attempts(ended_at) WHERE phase = 'ended'")?;
    Ok(())
}

/// One pass: the feed, then the event store, each batch in its own
/// transaction under the lock, with the lock let go between them, until a
/// batch finds nothing left.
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
        // A batch may stop short of its rows at its bytes: only an empty one ends the pass.
        if e == Events::default() {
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
/// `keep_newest` (at least one: the feed is never emptied, M3-D r1),
/// deleted as a prefix by `seq`; then the floor raised to the lowest kept
/// `seq` − 1. How many it deleted.
pub fn changes_batch(c: &Connection, now: &str, keep_ms: u64, keep_newest: u64, batch: u64) -> Result<u64> {
    if keep_newest == 0 {
        bail!("the feed's compaction keeps at least its newest change");
    }
    let Some(cut) = before(now, keep_ms) else { return Ok(0) };
    // The oldest of the newest `keep_newest`: it and everything after it
    // stay. Fewer rows than that: every one stays.
    let Some(newest_kept) = c.query_row("SELECT seq FROM exec_changes ORDER BY seq DESC LIMIT 1 OFFSET ?1", [keep_newest as i64 - 1], |r| r.get::<_, i64>(0)).optional()? else {
        return Ok(0);
    };
    // The first row still young: only the prefix before it is old enough,
    // so the floor says exactly what's gone. A row's age is its `at`, the
    // subject's `updated_at` (or an entry's `at`) when the trigger wrote
    // it, which can be older than the row (an observation's flip keeps the
    // attempt's `updated_at`). Such a row may go sooner than 7 days after
    // it was written, which is never a silent hole, at worst an earlier
    // 410 for a client whose cursor is that old (M3-D r1, N3).
    let young: Option<i64> = c.query_row("SELECT seq FROM exec_changes WHERE at >= ?1 ORDER BY seq LIMIT 1", [&cut], |r| r.get(0)).optional()?;
    let upto = young.map_or(newest_kept, |y| y.min(newest_kept)) - 1;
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

/// Resends acknowledged at or below a floor since the hub started.
static BELOW_FLOOR: AtomicU64 = AtomicU64::new(0);

/// Admission's check (§21.6, a line in `admit::batch`): a resend at `seq`
/// on a stream at or below the floor compaction left, whose row is gone.
/// It's acknowledged (the cursor answered again), admitted nowhere,
/// counted `stale` (here: `below_floor_seen`) and logged `below_floor`.
#[allow(dead_code)] // `admit::batch` calls it (M3-B's line).
pub fn below_floor(c: &Connection, principal: &str, stream: &str, seq: u64) -> Result<bool> {
    let below = stream_floor(c, principal, stream)?;
    let below = below > 0 && seq <= below;
    if below {
        BELOW_FLOOR.fetch_add(1, Ordering::Relaxed);
    }
    Ok(below)
}

/// How many resends `below_floor` found since the hub started: compaction's
/// hourly line says each hour's, and `wh doctor` (M3-F) may show it.
pub fn below_floor_seen() -> u64 {
    BELOW_FLOOR.load(Ordering::Relaxed)
}

/// A stream's floor: 0 when nothing of it was dropped.
pub fn stream_floor(c: &Connection, principal: &str, stream: &str) -> Result<u64> {
    let floor: Option<i64> = c.query_row("SELECT floor FROM exec_cursors WHERE principal = ?1 AND stream = ?2", params![principal, stream], |r| r.get(0)).optional()?;
    Ok(floor.unwrap_or(0).max(0) as u64)
}

/// What a batch may still touch: rows, and the bytes they carry (M3-D r1).
struct Budget {
    rows: u64,
    bytes: u64,
    /// It took a row: past this, a row larger than what's left waits.
    took: bool,
    /// Something didn't fit: the batch ends.
    full: bool,
}

impl Budget {
    fn new(rows: u64, bytes: u64) -> Budget {
        Budget { rows, bytes, took: false, full: rows == 0 }
    }

    /// Whether a row of `size` bytes fits. A batch's first row always does,
    /// so one event larger than the whole budget still moves on.
    fn take(&mut self, size: u64) -> bool {
        if self.full || (self.took && size > self.bytes) {
            self.full = true;
            return false;
        }
        self.rows -= 1;
        self.bytes = self.bytes.saturating_sub(size);
        self.took = true;
        self.full = self.rows == 0;
        true
    }
}

/// One batch of the event store's compaction, at most `batch` rows and
/// `BATCH_BYTES` of their bytes: rows past `events_drop` dropped first,
/// then rows past `events_keep` tombstoned.
pub fn events_batch(c: &Connection, now: &str, keep: &Keep, batch: u64) -> Result<Events> {
    let (Some(keep_cut), Some(drop_cut)) = (before(now, keep.events_keep_ms), before(now, keep.events_drop_ms.max(keep.events_keep_ms))) else {
        return Ok(Events::default());
    };
    let mut out = Events::default();
    let mut b = Budget::new(batch, BATCH_BYTES);

    // Dropped: attempts Ended before the cut, released, with rows left.
    for (principal, stream) in ended_attempts(c, &drop_cut, false)? {
        out.dropped += drop_prefix(c, &principal, &stream, i64::MAX, &mut b)?;
        if b.full {
            return Ok(out);
        }
    }
    // Principal streams, by when each event was acked; an archived
    // enrollment's (`worker:<id>#<n>`) whole, its conflict marker with it.
    for principal in principals(c)? {
        let first_young: Option<i64> = c
            .query_row("SELECT seq FROM exec_events WHERE principal = ?1 AND stream = 'principal' AND received_at >= ?2 ORDER BY seq LIMIT 1", params![principal, drop_cut], |r| {
                r.get(0)
            })
            .optional()?;
        out.dropped += drop_prefix(c, &principal, "principal", first_young.map_or(i64::MAX, |s| s - 1), &mut b)?;
        if principal.contains('#') && !b.full {
            let rows = fitting(c, "principal = ?1 AND stream = 'principal!conflict' AND received_at < ?2", params![principal, drop_cut], &mut b)?;
            out.dropped += c.execute("DELETE FROM exec_events WHERE rowid IN (SELECT value FROM json_each(?1))", [rows])? as u64;
        }
        if b.full {
            return Ok(out);
        }
    }

    // Tombstones: the same, past the shorter cut, conflict markers included.
    for (principal, stream) in ended_attempts(c, &keep_cut, true)? {
        let rows = fitting(c, "principal = ?1 AND stream IN (?2, ?2 || '!conflict') AND bytes <> ''", params![principal, stream], &mut b)?;
        out.tombstoned += c.execute("UPDATE exec_events SET bytes = '' WHERE rowid IN (SELECT value FROM json_each(?1))", [rows])? as u64;
        if b.full {
            return Ok(out);
        }
    }
    for principal in principals(c)? {
        let rows = fitting(c, "principal = ?1 AND stream IN ('principal', 'principal!conflict') AND bytes <> '' AND received_at < ?2", params![principal, keep_cut], &mut b)?;
        out.tombstoned += c.execute("UPDATE exec_events SET bytes = '' WHERE rowid IN (SELECT value FROM json_each(?1))", [rows])? as u64;
        if b.full {
            return Ok(out);
        }
    }
    Ok(out)
}

/// The `exec_events` rows `filter` matches that fit the budget, oldest
/// first, as a JSON array of their rowids, taken from it.
fn fitting(c: &Connection, filter: &str, p: &[&dyn rusqlite::ToSql], b: &mut Budget) -> Result<String> {
    let mut rowids = Vec::new();
    if b.full {
        return Ok("[]".into());
    }
    let mut st = c.prepare(&format!("SELECT rowid, length(bytes) FROM exec_events WHERE {filter} ORDER BY rowid LIMIT {}", b.rows))?;
    let rows: Vec<(i64, i64)> = st.query_map(p, |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    for (rowid, size) in rows {
        if !b.take(size.max(0) as u64) {
            break;
        }
        rowids.push(rowid);
    }
    Ok(serde_json::to_string(&rowids)?)
}

/// Each attempt Ended before `cut` and not held, as (principal, stream),
/// that has rows left to drop, or (with `tombstones`) rows with bytes. It
/// reads `exec_attempts_ended` (`migrate`).
fn ended_attempts(c: &Connection, cut: &str, tombstones: bool) -> Result<Vec<(String, String)>> {
    let has = if tombstones {
        "e.stream IN ('attempt:' || a.run_id || '.' || a.n, 'attempt:' || a.run_id || '.' || a.n || '!conflict') AND e.bytes <> ''"
    } else {
        "e.stream = 'attempt:' || a.run_id || '.' || a.n"
    };
    let mut st = c.prepare(&format!(
        "SELECT 'worker:' || a.worker_id, 'attempt:' || a.run_id || '.' || a.n FROM exec_attempts a
         WHERE a.phase = 'ended' AND a.ended_at < ?1 AND a.held = 0 AND a.worker_id IS NOT NULL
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

/// A stream's rows at or below `upto`, oldest first, as many as fit the
/// budget, dropped; its floor raised to the last one dropped (never past
/// its committed cursor). How many it dropped.
fn drop_prefix(c: &Connection, principal: &str, stream: &str, upto: i64, b: &mut Budget) -> Result<u64> {
    if b.full {
        return Ok(0);
    }
    let mut st = c.prepare(&format!("SELECT seq, length(bytes) FROM exec_events WHERE principal = ?1 AND stream = ?2 AND seq <= ?3 ORDER BY seq LIMIT {}", b.rows))?;
    let rows: Vec<(i64, i64)> = st.query_map(params![principal, stream, upto], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut end = None;
    for (seq, size) in rows {
        if !b.take(size.max(0) as u64) {
            break;
        }
        end = Some(seq);
    }
    let Some(end) = end else { return Ok(0) };
    let n = c.execute("DELETE FROM exec_events WHERE principal = ?1 AND stream = ?2 AND seq <= ?3", params![principal, stream, end])? as u64;
    c.execute("UPDATE exec_cursors SET floor = MAX(floor, MIN(?3, committed)) WHERE principal = ?1 AND stream = ?2", params![principal, stream, end])?;
    Ok(n)
}

#[cfg(test)]
mod tests;
