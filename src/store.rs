//! SQLite. `entries` is the truth. `dockets` holds each docket's folded
//! state for speed and can be rebuilt from `entries` at any time.

use anyhow::{Context, Result, anyhow, bail, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;

use crate::record::{DocketState, Stored, chain, hex};

/// A prompt queued for an agent: (id, docket, block, body, created_at).
pub type QueuedPrompt = (i64, String, String, String, String);

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct Message {
    pub id: i64,
    pub docket: Option<String>,
    pub seq: Option<i64>,
    pub from_addr: String,
    pub from_block: Option<String>,
    pub to_addr: String,
    pub to_block: Option<String>,
    pub subject: Option<String>,
    pub body: String,
    pub options: Vec<String>,
    pub reply_to: Option<i64>,
    pub choice: Option<String>,
    pub status: String,
    pub why: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// A preview the message carries: its url, local url, ports, and why
    /// it came down.
    pub preview: Option<serde_json::Value>,
    /// The id of its entry on the record (`sha256:…`): the same on every
    /// hub, so a teammate's hub can answer it (docs/teams.md).
    pub entry: Option<String>,
}

/// A prompt you queued for an agent, as the Traffic view shows it.
#[derive(Clone, Debug)]
pub struct TrafficPrompt {
    pub id: i64,
    pub docket: String,
    pub block: String,
    pub body: String,
    pub status: String,
    pub created_at: String,
    pub sent_at: Option<String>,
}

pub struct Store {
    conn: Connection,
    /// This store's own strand (`own`).
    own: String,
    /// Every docket's state, parsed, once `states` has read them: every
    /// app reads them all on every refresh, and parsing them is most of
    /// what that costs. The writes here keep it in step, each with the
    /// state as read back from what it wrote.
    parsed: std::sync::Mutex<Parsed>,
    /// Connections of their own that only read, for work that needn't hold
    /// the hub's lock (`readers`).
    readers: std::sync::Arc<Readers>,
    /// The Review protocol's PRs, parsed, once `review_parsed` has read
    /// them: the apps' every refresh shows Review's list, and parsing every
    /// PR (hundreds, most finished long ago) was most of what that cost.
    /// `put_review_pr` writes through.
    review: std::sync::Mutex<Option<ReviewRows>>,
    /// Notified after a commit that wrote a change row: the change feed's
    /// long poll arms itself on it before it reads.
    changed: std::sync::Arc<tokio::sync::Notify>,
    /// The newest change `seq` `changed` was notified for: a commit that
    /// wrote none wakes nobody.
    notified_seq: std::sync::atomic::AtomicI64,
}

/// Review's PRs by (repo, number, key): the order the table is read in.
type ReviewRows = std::collections::BTreeMap<(String, i64, String), ReviewRow>;

#[derive(Clone)]
struct ReviewRow {
    docket: Option<String>,
    /// Parsed, or why it isn't.
    pr: std::result::Result<std::sync::Arc<crate::review::pr::Pr>, String>,
}

impl ReviewRow {
    fn read(docket: Option<String>, body: &str) -> Self {
        ReviewRow { docket, pr: serde_json::from_str(body).map(std::sync::Arc::new).map_err(|e| e.to_string()) }
    }
}

/// One of Review's PRs, as `review_parsed` gives it.
pub struct ReviewPr {
    pub key: String,
    pub docket: Option<String>,
    /// Its body, parsed; or why it doesn't parse.
    pub pr: std::result::Result<std::sync::Arc<crate::review::pr::Pr>, String>,
}

/// Dockets' states by (number, newest first; id), each shared (a reader
/// holds it without copying it) and with the revision it was kept at.
#[derive(Default)]
struct Parsed {
    /// None until `revs` reads them, and again when they can't be trusted.
    all: Option<std::collections::BTreeMap<(std::cmp::Reverse<i64>, String), Kept>>,
    /// The last revision given. It never goes back, even when `all` is read
    /// again: a reader keeps what it made from a revision until it moves.
    last: u64,
}

struct Kept {
    rev: u64,
    st: std::sync::Arc<DocketState>,
}

impl Parsed {
    fn put(&mut self, st: DocketState) {
        let Some(all) = self.all.as_mut() else { return };
        self.last += 1;
        all.insert((std::cmp::Reverse(docket_n(&st.id)), st.id.clone()), Kept { rev: self.last, st: std::sync::Arc::new(st) });
    }
}

/// A docket's state as the store keeps it, and its revision: a number that
/// grows each time the state is written, so a reader that kept what it
/// made from revision 7 knows it's still good while the docket's at 7. The
/// numbers start again when the hub does.
#[derive(Clone)]
pub struct Rev {
    pub rev: u64,
    pub st: std::sync::Arc<DocketState>,
}

/// Read-only connections of their own to a store's database (WAL lets them
/// read while the hub writes: each read sees what was committed when it
/// began). Kept for the next read once used; a few at most.
pub struct Readers {
    path: Option<std::path::PathBuf>,
    idle: std::sync::Mutex<Vec<Connection>>,
}

impl Readers {
    /// The most kept idle.
    const KEEP: usize = 4;

    /// Run `f` on a reader, in one read transaction (one snapshot). None
    /// for a store in memory (tests), which has
    /// no file for another connection to open: read it under the lock.
    pub fn read<R>(&self, f: impl FnOnce(&Connection) -> Result<R>) -> Result<Option<R>> {
        let Some(path) = &self.path else { return Ok(None) };
        let had = self.idle.lock().unwrap_or_else(|e| e.into_inner()).pop();
        let c = match had {
            Some(c) => c,
            None => {
                let c = Connection::open_with_flags(
                    path,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX | rusqlite::OpenFlags::SQLITE_OPEN_URI,
                )
                .with_context(|| format!("opening {} to read", path.display()))?;
                c.busy_timeout(std::time::Duration::from_secs(2))?;
                c
            }
        };
        // One snapshot for the whole read: what's written meanwhile (a
        // memory added or expired) isn't half seen.
        let out = c.unchecked_transaction().map_err(anyhow::Error::from).and_then(|tx| {
            let out = f(&tx);
            drop(tx);
            out
        });
        // A reader that failed is let go: the next read opens another.
        if out.is_ok() {
            let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
            if idle.len() < Self::KEEP {
                idle.push(c);
            }
        }
        out.map(Some)
    }
}

/// What `Store::restore_from` did: the store's new feed epoch, its new
/// authority and its new instance.
#[allow(dead_code)] // `wh store restore` shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Restored {
    pub epoch: String,
    pub authority: u64,
    pub instance: String,
    /// Where the store it replaced was moved, with its write-ahead files.
    pub before: std::path::PathBuf,
    /// The control plane IDs, (the replaced store's, the copy's), when they differ.
    pub control: Option<(String, String)>,
}

/// The most entries `insert_ordered_batch` takes at once: a workspace's
/// page.
pub const BATCH_MAX: usize = 500;

/// An entry as a batch's `check` opened it: what the store keeps beside it
/// (its kind, its time, its signer), and `with`, what the caller wants of it.
pub struct Opened<T> {
    pub kind: String,
    pub at: String,
    pub keyid: String,
    pub with: T,
}

/// What a batch kept: what `check` opened of each entry it took, in order;
/// and why it stopped before the rest, if it did. The error is the one the
/// single path gives for that entry (`insert_ordered`, or the caller's
/// `check`), word for word; `stopped_at` says which entry it was.
pub struct Batch<T> {
    pub taken: Vec<T>,
    pub stopped: Option<anyhow::Error>,
}

#[cfg(test)]
impl<T> Batch<T> {
    /// The index in the batch of the entry that stopped it: every one
    /// before it is in, it and every one after aren't (`taken.len()`).
    pub fn stopped_at(&self) -> Option<usize> {
        self.stopped.as_ref().map(|_| self.taken.len())
    }
}

/// One entry waiting in the outbox for the workspace hub.
#[derive(Clone, Debug, serde::Serialize)]
pub struct OutboxRow {
    pub n: i64,
    pub docket: String,
    pub id: String,
    pub envelope: String,
    pub status: String,
    pub why: Option<String>,
    pub created_at: String,
}

/// A docket's number, for ordering: `12` for `D-12`, and for a shared
/// docket's `ACME-12` too.
fn docket_n(id: &str) -> i64 {
    id.rsplit_once('-').and_then(|(_, n)| n.parse().ok()).unwrap_or(0)
}

/// The meta key a store keeps its node id under (`identity::Recorded`).
const FLEET_NODE: &str = "fleet_node";
const FLEET_PREFIX: &str = "fleet_prefix";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS entries (  -- the record: each docket's strands (docs/fleet.md)
  docket TEXT NOT NULL,
  node TEXT NOT NULL DEFAULT '',  -- the strand's node: whose hub ordered it ('' is this store's own: ENTRIES_PLACE)
  seq INTEGER NOT NULL,
  id TEXT NOT NULL,          -- sha256:<hex> of envelope
  chain TEXT NOT NULL,       -- hex
  kind TEXT NOT NULL,
  at TEXT NOT NULL,
  keyid TEXT NOT NULL,
  envelope TEXT NOT NULL,    -- the exact bytes
  journal INTEGER,           -- this store's own number for it, in the order it was stored (ENTRIES_PLACE)
  pen TEXT,                  -- a `pen` entry's: the node it passed the docket to (ENTRIES_PEN)
  PRIMARY KEY (docket, node, seq)
);
CREATE TABLE IF NOT EXISTS dockets (  -- derived
  id TEXT PRIMARY KEY,
  n INTEGER NOT NULL,
  state TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS messages (  -- numbering and delivery; the content is also on the record
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  docket TEXT,
  seq INTEGER,
  from_addr TEXT NOT NULL,
  from_block TEXT,
  to_addr TEXT NOT NULL,
  to_block TEXT,
  subject TEXT,
  body TEXT NOT NULL,
  options TEXT NOT NULL DEFAULT '[]',
  reply_to INTEGER,
  choice TEXT,
  status TEXT NOT NULL,   -- open (to you) | queued | delivered | read | answered | done | failed
  why TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS push_subs (
  endpoint TEXT PRIMARY KEY,
  p256dh TEXT NOT NULL,
  auth TEXT NOT NULL,
  agent TEXT,
  created_at TEXT NOT NULL,
  last_ok TEXT,
  failures INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS review_prs (  -- the Review protocol's working state per PR; the story is on its docket
  key TEXT PRIMARY KEY,      -- owner/name#n
  repo TEXT NOT NULL,
  pr INTEGER NOT NULL,
  docket TEXT,
  body TEXT NOT NULL,        -- JSON
  updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS build_tasks (  -- Build's working state per docket; the story is on the docket
  docket TEXT PRIMARY KEY,
  body TEXT NOT NULL,        -- JSON
  updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS keys (
  keyid TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  added_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS prompt_queue (  -- what you sent an agent while it worked: typed in when its turn ends
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  docket TEXT NOT NULL,
  block TEXT NOT NULL,
  body TEXT NOT NULL,
  status TEXT NOT NULL,   -- queued | sent | cancelled
  created_at TEXT NOT NULL,
  sent_at TEXT
);
CREATE INDEX IF NOT EXISTS messages_status ON messages(status);
-- Traffic's reads (src/traffic.rs): what changed since a cursor, what was sent in a window.
CREATE INDEX IF NOT EXISTS messages_updated ON messages(updated_at);
CREATE INDEX IF NOT EXISTS messages_created ON messages(created_at);
CREATE INDEX IF NOT EXISTS prompt_queue_status ON prompt_queue(status);
CREATE TABLE IF NOT EXISTS team_outbox (  -- entries signed for a workspace, sent in order (docs/teams.md)
  n INTEGER PRIMARY KEY AUTOINCREMENT,
  docket TEXT NOT NULL,
  id TEXT NOT NULL,          -- sha256:<hex> of envelope
  envelope TEXT NOT NULL,
  status TEXT NOT NULL,      -- queued | held (looks like a secret) | refused
  why TEXT,
  created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS staged_images (  -- images the app put up and hasn't sent yet: let go of after a few days (images.rs)
  digest TEXT PRIMARY KEY,
  at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS blobs (  -- files entries name, by the sha256 of their bytes; never changed
  digest TEXT PRIMARY KEY,
  size INTEGER NOT NULL,
  bytes BLOB NOT NULL,
  added_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS usage (  -- derived: each transcript's model calls by minute, kept after its tool prunes the file
  file TEXT NOT NULL,        -- the transcript, by its id (usage::file_key), wherever its tool moves it
  minute INTEGER NOT NULL,   -- unix seconds, the minute's start
  provider TEXT NOT NULL,
  model TEXT NOT NULL,
  docket TEXT NOT NULL,      -- the docket its calls count for
  input INTEGER NOT NULL,
  cache_read INTEGER NOT NULL,
  cache_write INTEGER NOT NULL,
  output INTEGER NOT NULL,
  write_1h INTEGER NOT NULL DEFAULT 0,  -- of cache_write, what went to Anthropic's 1-hour cache
  worker TEXT NOT NULL DEFAULT '',      -- worker label for remote telemetry rows, '' for local disk
  PRIMARY KEY (file, minute, provider, model)
);
CREATE INDEX IF NOT EXISTS usage_minute ON usage(minute);
";

/// What every entry stored gets: its journal number, the next of this
/// store's own count (`entries_journal`), never one used before, even by an
/// entry since dropped; and, when it came in without one (`''`: an insert
/// by a build from before strands, after a rollback), its strand's node,
/// this store's own (`fleet_node`, else `local`). So a migrated store stays
/// whole under an older build: its appends land on this node's strand with
/// a journal number, and a peer's cursor never skips one.
const ENTRIES_PLACE: &str = "
BEGIN;
CREATE TABLE IF NOT EXISTS entries_journal (n INTEGER NOT NULL);  -- the last journal number given
INSERT INTO entries_journal (n) SELECT COALESCE((SELECT MAX(journal) FROM entries), 0) WHERE NOT EXISTS (SELECT 1 FROM entries_journal);
CREATE UNIQUE INDEX IF NOT EXISTS entries_journal_n ON entries(journal);
-- An older build's append names no journal number (nor node): it's given
-- the next, on this node's strand. Rewriting the row is its cost, so this
-- build names both as it inserts (journal_take), and this fires only for
-- an older build.
DROP TRIGGER IF EXISTS entries_place;
DROP TRIGGER IF EXISTS entries_counted;
CREATE TRIGGER entries_place AFTER INSERT ON entries WHEN NEW.journal IS NULL BEGIN
  UPDATE entries_journal SET n = n + 1;
  UPDATE entries SET
    journal = (SELECT n FROM entries_journal),
    node = CASE WHEN NEW.node = '' THEN COALESCE((SELECT v FROM meta WHERE k = 'fleet_node'), 'local') ELSE NEW.node END
  WHERE rowid = NEW.rowid;
END;
COMMIT;
";

/// A docket is one chain, written by one node at a time: the one holding
/// its pen (fleet phase 6, docs/fleet.md). Whoever ordered its last entry
/// holds it, unless that entry is a `pen`, which passes it to the node it
/// names (`pen`). So each entry goes at one place (`entries_seq`), and only
/// from the node holding the pen there: kept by the database itself, so a
/// build from before the pen, run on this store, can't write a docket
/// whose pen is away either. An empty docket takes its first entry from
/// any node (whose it is, is the fleet log's to say).
///
/// One exception: a node the fleet log revoked holds no pen. Its docket's
/// home takes the pen back with one `pen` to itself (a reclaim), and
/// nothing else, while the revoked node holds it. `fleet_nodes` is the
/// fleet log's nodes as this store last read them: each one's prefix (whose
/// dockets it is home to), and whether it's revoked.
const ENTRIES_PEN: &str = "
BEGIN;
CREATE UNIQUE INDEX IF NOT EXISTS entries_seq ON entries(docket, seq);
CREATE TABLE IF NOT EXISTS fleet_nodes (node TEXT PRIMARY KEY, prefix TEXT NOT NULL, revoked INTEGER NOT NULL DEFAULT 0);
DROP TRIGGER IF EXISTS entries_pen;
CREATE TRIGGER entries_pen BEFORE INSERT ON entries
WHEN COALESCE(
  (SELECT CASE WHEN e.kind = 'pen' AND e.pen IS NOT NULL THEN e.pen ELSE e.node END FROM entries e WHERE e.docket = NEW.docket ORDER BY e.seq DESC LIMIT 1),
  CASE WHEN NEW.node = '' THEN COALESCE((SELECT v FROM meta WHERE k = 'fleet_node'), 'local') ELSE NEW.node END
) IS NOT CASE WHEN NEW.node = '' THEN COALESCE((SELECT v FROM meta WHERE k = 'fleet_node'), 'local') ELSE NEW.node END
AND NOT (
  NEW.kind = 'pen'
  AND NEW.pen IS CASE WHEN NEW.node = '' THEN COALESCE((SELECT v FROM meta WHERE k = 'fleet_node'), 'local') ELSE NEW.node END
  AND (SELECT f.revoked FROM fleet_nodes f WHERE f.node = (SELECT CASE WHEN e.kind = 'pen' AND e.pen IS NOT NULL THEN e.pen ELSE e.node END FROM entries e WHERE e.docket = NEW.docket ORDER BY e.seq DESC LIMIT 1)) = 1
  AND (SELECT f.prefix FROM fleet_nodes f WHERE f.node = NEW.pen) = substr(NEW.docket, 1, instr(NEW.docket, '-') - 1)
)
BEGIN
  SELECT RAISE(ABORT, 'this docket''s pen is another Mac''s: only the Mac holding it writes it');
END;
COMMIT;
";

/// Whether `node` may write `docket`'s next entry, held by `writer`: the
/// writer itself, or the docket's home taking the pen back from a revoked
/// node (`reclaim`: a `pen` to itself). The trigger's rule, said first.
fn may_write(conn: &Connection, docket: &str, writer: &str, node: &str, reclaim: bool) -> Result<()> {
    if writer == node {
        return Ok(());
    }
    if reclaim {
        let revoked: bool = conn.query_row("SELECT revoked FROM fleet_nodes WHERE node = ?1", params![writer], |r| r.get(0)).optional()?.unwrap_or(false);
        let home: Option<String> = conn.query_row("SELECT prefix FROM fleet_nodes WHERE node = ?1", params![node], |r| r.get(0)).optional()?;
        if revoked && home.is_some_and(|p| docket.split_once('-').is_some_and(|(d, _)| d == p)) {
            return Ok(());
        }
    }
    Err(not_the_pen(docket, writer, node))
}

/// The node a `pen` entry passes its docket to, from its bytes: what the
/// store keeps in `pen`. None for any other entry, or one naming no node.
pub fn pen_of(kind: &str, envelope: &str) -> Option<String> {
    if kind != crate::record::fold::PEN {
        return None;
    }
    let env: crate::record::Envelope = serde_json::from_str(envelope).ok()?;
    let e: crate::record::Entry = serde_json::from_slice(&env.payload_bytes().ok()?).ok()?;
    crate::record::fold::pen_to(&e).map(str::to_string)
}

/// A docket's last entry, and who writes the next: (its seq, its chain,
/// the node holding the pen after it). None: the docket has no entries.
fn last_of(conn: &Connection, docket: &str) -> Result<Option<(i64, [u8; 32], String)>> {
    let row: Option<(i64, String, String, String, Option<String>)> = conn
        .prepare_cached("SELECT seq, chain, node, kind, pen FROM entries WHERE docket = ?1 ORDER BY seq DESC LIMIT 1")?
        .query_row(params![docket], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .optional()?;
    let Some((seq, c, node, kind, pen)) = row else { return Ok(None) };
    let prev = chain::parse_chain(&c).context("a stored chain value isn't hex")?;
    let writer = if kind == crate::record::fold::PEN { pen.unwrap_or(node) } else { node };
    Ok(Some((seq, prev, writer)))
}

/// A docket's head as the change feed names it: the journal number
/// of the entry `last_of` reads as its last (its seq when it has none), the
/// number its change row carries.
pub(crate) fn head_of(conn: &Connection, docket: &str) -> Result<Option<i64>> {
    Ok(conn.prepare_cached("SELECT COALESCE(journal, seq) FROM entries WHERE docket = ?1 ORDER BY seq DESC LIMIT 1")?.query_row(params![docket], |r| r.get(0)).optional()?)
}

/// Why `node` may not write `docket` next, held by `writer`.
fn not_the_pen(docket: &str, writer: &str, node: &str) -> anyhow::Error {
    anyhow!("{docket}'s pen is {writer}'s: {node} writes it only once {writer} passes the pen")
}

/// Take the next `n` journal numbers: the first of them. Every insert into
/// `entries` by this build names its number; an older build's is given one
/// by `entries_place`.
fn journal_take(tx: &rusqlite::Transaction, n: i64) -> Result<i64> {
    let last: i64 = tx.query_row("UPDATE entries_journal SET n = n + ?1 RETURNING n", [n], |r| r.get(0))?;
    Ok(last - n + 1)
}

/// An entry as `SELECT docket, node, seq, id, chain, envelope` reads it.
fn stored_row(r: &rusqlite::Row) -> rusqlite::Result<Stored> {
    Ok(Stored { docket: r.get(0)?, node: r.get(1)?, seq: r.get(2)?, id: r.get(3)?, chain: r.get(4)?, envelope: r.get(5)? })
}

/// The strand label of a store's own entries: its node id, or `local` on a
/// hub that has none (`Store::own`).
pub const LOCAL_STRAND: &str = crate::identity::LOCAL;

/// A store from before strands, its entries keyed (docket, seq): made again
/// keyed (docket, node, seq), each entry on this store's own strand (its
/// node id, or `local`), numbered in the order it was stored. Every byte of
/// every entry is kept; ids, chains and seqs don't change. One transaction:
/// a crash leaves the store as it was. The caller keeps a copy first.
fn migrate_strands(conn: &Connection) -> Result<bool> {
    let has_node = conn.prepare("PRAGMA table_info(entries)")?.query_map([], |r| r.get::<_, String>(1))?.collect::<rusqlite::Result<Vec<_>>>()?.iter().any(|c| c == "node");
    if has_node {
        return Ok(false);
    }
    let own: String = conn.query_row("SELECT v FROM meta WHERE k = ?1", [FLEET_NODE], |r| r.get(0)).optional()?.unwrap_or_else(|| LOCAL_STRAND.to_string());
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let done = (|| -> Result<()> {
        conn.execute_batch(
            "CREATE TABLE entries_strands (
               docket TEXT NOT NULL,
               node TEXT NOT NULL DEFAULT '',
               seq INTEGER NOT NULL,
               id TEXT NOT NULL,
               chain TEXT NOT NULL,
               kind TEXT NOT NULL,
               at TEXT NOT NULL,
               keyid TEXT NOT NULL,
               envelope TEXT NOT NULL,
               journal INTEGER,
               PRIMARY KEY (docket, node, seq)
             );",
        )?;
        conn.execute(
            "INSERT INTO entries_strands (docket, node, seq, id, chain, kind, at, keyid, envelope, journal)
             SELECT docket, ?1, seq, id, chain, kind, at, keyid, envelope, ROW_NUMBER() OVER (ORDER BY rowid) FROM entries ORDER BY rowid",
            [&own],
        )?;
        let (old, new): (i64, i64) = conn.query_row("SELECT (SELECT COUNT(*) FROM entries), (SELECT COUNT(*) FROM entries_strands)", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
        if old != new {
            return Err(StrandsFailed(format!("{old} entries, {new} copied")).into());
        }
        conn.execute_batch("DROP TABLE entries; ALTER TABLE entries_strands RENAME TO entries;")?;
        // Each docket's entries are numbered in seq order: a peer takes them
        // in journal order, and a strand only grows by its next entry.
        let disorder: i64 = conn.query_row(
            "SELECT COUNT(*) FROM entries a JOIN entries b ON a.docket = b.docket AND a.node = b.node AND b.seq = a.seq + 1 WHERE b.journal < a.journal",
            [],
            |r| r.get(0),
        )?;
        if disorder != 0 {
            let (n, verb) = if disorder == 1 { ("entry was", "it follows") } else { ("entries were", "they follow") };
            return Err(StrandsFailed(format!("{disorder} {n} stored before the one {verb}")).into());
        }
        conn.execute("INSERT OR REPLACE INTO meta (k, v) VALUES ('journal_id', ?1)", [crate::record::hex::encode(&crate::record::keys::random32()[..16])])?;
        Ok(())
    })();
    match done {
        Ok(()) => {
            conn.execute_batch("COMMIT")?;
            Ok(true)
        }
        // A check that failed is said once and waited on (`wh serve`);
        // anything else (a full disk) is an error like any other, and the
        // hub tries again when it starts again.
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            if e.downcast_ref::<StrandsFailed>().is_some() { Err(e) } else { Err(e.context("making the record's strands")) }
        }
    }
}

/// Making a store's strands failed a check, and nothing in it changed: a
/// build from before strands still runs on it as it is. `wh serve` says so
/// once and waits (docs/fleet.md, "If the migration fails").
#[derive(Debug)]
pub struct StrandsFailed(pub String);

impl std::fmt::Display for StrandsFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "making the record's strands: {}; nothing in the store changed", self.0)
    }
}

impl std::error::Error for StrandsFailed {}

/// Where `wh serve` notes a failed strands migration, for `wh doctor`: beside
/// the store, gone once one succeeds.
pub fn strands_failed_path(db: &Path) -> std::path::PathBuf {
    db.with_extension("db.strands-failed")
}

/// A workspace's docket has one strand, this store's: its entries are
/// ordered by the workspace's hub, and never take a second node's.
fn one_strand(conn: &Connection, docket: &str, node: &str) -> Result<()> {
    let other: Option<String> = conn.query_row("SELECT node FROM entries WHERE docket = ?1 AND node <> ?2 LIMIT 1", params![docket, node], |r| r.get(0)).optional()?;
    if let Some(o) = other {
        bail!("{docket} is {o}'s strand here: a workspace's docket is ordered on one strand, so {node}'s isn't taken");
    }
    Ok(())
}

/// This store's own strand: its node id, or `local`.
fn own_strand(conn: &Connection) -> Result<String> {
    Ok(conn.query_row("SELECT v FROM meta WHERE k = ?1", [FLEET_NODE], |r| r.get(0)).optional()?.unwrap_or_else(|| LOCAL_STRAND.to_string()))
}

/// Before a store from before strands is made again (`migrate_strands`): a
/// whole copy of it beside it, `wheelhouse.db.pre-strands`, kept once, for a
/// rollback (docs/fleet.md). Nothing happens to a store that has strands
/// already, or that has no entries.
fn keep_before_strands(conn: &Connection, path: &Path) -> Result<()> {
    let cols = conn.prepare("PRAGMA table_info(entries)")?.query_map([], |r| r.get::<_, String>(1))?.collect::<rusqlite::Result<Vec<_>>>()?;
    if cols.is_empty() || cols.iter().any(|c| c == "node") {
        return Ok(());
    }
    let n: i64 = conn.query_row("SELECT COUNT(*) FROM entries", [], |r| r.get(0))?;
    let copy = path.with_extension("db.pre-strands");
    if n == 0 || copy.exists() {
        return Ok(());
    }
    let tmp = path.with_extension("db.pre-strands.partial");
    let _ = std::fs::remove_file(&tmp);
    conn.execute("VACUUM INTO ?1", [tmp.to_string_lossy()]).with_context(|| format!("keeping a copy of the store before its strands, in {}", tmp.display()))?;
    std::fs::rename(&tmp, &copy)?;
    say!("store: kept a copy from before strands in {} ({n} entries)", copy.display());
    Ok(())
}

/// A `pen` entry's `pen` column, where a build that didn't know it (the
/// bridge build, rolled back to) stored the entry with none: the trigger
/// and `last_of` read who writes next from it. At each open, so a store
/// that went back and forth is right. Only the column is written, read
/// from the entry's own signed bytes.
fn backfill_pens(conn: &Connection) -> Result<()> {
    let rows: Vec<(String, i64, String)> = conn
        .prepare("SELECT docket, seq, envelope FROM entries WHERE kind = ?1 AND pen IS NULL")?
        .query_map(params![crate::record::fold::PEN], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (docket, seq, envelope) in rows {
        if let Some(to) = pen_of(crate::record::fold::PEN, &envelope) {
            conn.execute("UPDATE entries SET pen = ?1 WHERE docket = ?2 AND seq = ?3 AND pen IS NULL", params![to, docket, seq])?;
        }
    }
    Ok(())
}

/// Columns added after a table was first made.
fn migrate(conn: &Connection) -> Result<()> {
    let has = |table: &str, col: &str| -> Result<bool> {
        let mut st = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let cols: Vec<String> = st.query_map([], |r| r.get::<_, String>(1))?.collect::<rusqlite::Result<_>>()?;
        Ok(cols.iter().any(|c| c == col))
    };
    if !has("messages", "preview")? {
        conn.execute_batch("ALTER TABLE messages ADD COLUMN preview TEXT")?;
    }
    migrate_strands(conn)?;
    conn.execute_batch(ENTRIES_PLACE)?;
    if !has("entries", "pen")? {
        conn.execute_batch("ALTER TABLE entries ADD COLUMN pen TEXT")?;
    }
    backfill_pens(conn)?;
    conn.execute_batch(ENTRIES_PEN).context("two entries stand at one place on a docket: wh verify names it")?;
    // A store made with strands has its journal's id from the start.
    conn.execute("INSERT OR IGNORE INTO meta (k, v) VALUES ('journal_id', ?1)", [crate::record::hex::encode(&crate::record::keys::random32()[..16])])?;
    conn.execute_batch(crate::control::wire::SEEN_SCHEMA)?;
    conn.execute_batch(crate::fleet::store::SCHEMA)?;
    crate::fleet::store::upgrade(conn)?;
    // Fleet v2's control plane: its own tables, in
    // one transaction, each made only if it isn't there. Older builds
    // ignore them.
    conn.execute_batch(crate::control::store::SCHEMA).context("making the control plane's tables")?;
    // M3's columns, tables and triggers,
    // right after them, in one transaction of their own.
    crate::control::store::migrate_m3(conn, &crate::time::now_ms())?;
    // Compaction's index, after it: a rebuild there drops it.
    crate::control::compact::migrate(conn)?;
    // M4's columns, tables, engine backfill and triggers.
    crate::control::store::migrate_m4(conn, &crate::time::now_ms())?;
    // M5's provider columns and provider-pool feed triggers.
    crate::control::store::migrate_m5(conn, &crate::time::now_ms())?;
    conn.execute_batch("CREATE INDEX IF NOT EXISTS entries_id ON entries(docket, id)")?;
    // Memory counts its entries on each write (crate::memory::rebuild_if_stale).
    conn.execute_batch("CREATE INDEX IF NOT EXISTS entries_kind ON entries(kind)")?;
    // The first `usage` (keyed by path) never shipped: it's derived, so it's
    // made again, and the next snapshot keeps everything on disk anew.
    if has("usage", "path")? {
        conn.execute_batch("DROP TABLE usage; DELETE FROM meta WHERE k LIKE 'usage.%';")?;
        conn.execute_batch(SCHEMA)?;
    }
    // Which cache a write went to costs differently (pricing.rs). Minutes
    // kept before this column don't know: the snapshot's mark is dropped
    // (not when it last ran), so the next one reads everything on disk
    // again and replaces them. A transcript already pruned keeps its
    // minutes, costed at the 5-minute cache's price.
    if !has("usage", "write_1h")? {
        conn.execute_batch("BEGIN; ALTER TABLE usage ADD COLUMN write_1h INTEGER NOT NULL DEFAULT 0; DELETE FROM meta WHERE k = 'usage.snapshot'; COMMIT;")?;
    }
    if !has("usage", "worker")? {
        conn.execute_batch("ALTER TABLE usage ADD COLUMN worker TEXT NOT NULL DEFAULT '';")?;
    }
    if !has("messages", "entry")? {
        conn.execute_batch("ALTER TABLE messages ADD COLUMN entry TEXT; CREATE INDEX IF NOT EXISTS messages_entry ON messages(entry)")?;
    }
    conn.execute_batch(crate::memory::SCHEMA)?;
    crate::memory::migrate(conn)?;
    // A prompt the hub was typing when it stopped may or may not have gone
    // in: it's never typed again.
    conn.execute_batch("UPDATE prompt_queue SET status = 'cancelled' WHERE status = 'sending'")?;
    Ok(())
}

/// One write transaction on the store (`Store::write`): what it writes
/// commits together, or not at all. Only what the store's own writes are
/// made of is here; a caller's other rows go through `conn`.
pub struct Tx<'a> {
    tx: rusqlite::Transaction<'a>,
    own: &'a str,
    /// Folded states written, to put in `parsed` once it commits.
    states: Vec<String>,
    /// Entries `append_staged` stored, in order, with what was signed.
    staged: Vec<(Stored, crate::record::Entry)>,
}

#[allow(dead_code)] // Until Fleet v2's control plane (src/control/) writes through it.
impl Tx<'_> {
    /// The transaction's connection, for rows of a caller's own
    /// (`crate::control::store`). Everything it reads sees what this
    /// transaction wrote so far.
    pub fn conn(&self) -> &Connection {
        &self.tx
    }

    /// This store's own strand: its node id, or `local`.
    pub fn own(&self) -> &str {
        self.own
    }

    /// `Store::append_folded`, in this transaction: the next seq and
    /// chain, the pen's rule (`may_write`, and the `entries_pen` trigger
    /// behind it), the journal number, the files it names, and the fold.
    pub fn append_folded(
        &mut self,
        docket: &str,
        envelope: &str,
        kind: &str,
        at: &str,
        keyid: &str,
        fold: impl FnOnce(&Stored, Option<DocketState>) -> Option<DocketState>,
    ) -> Result<Stored> {
        let tx = &self.tx;
        let own = self.own;
        let pen = pen_of(kind, envelope);
        let (seq, prev) = match last_of(tx, docket)? {
            None => (1, chain::GENESIS),
            Some((s, c, w)) => {
                may_write(tx, docket, &w, own, pen.as_deref() == Some(own))?;
                (s + 1, c)
            }
        };
        let id = chain::entry_id(envelope.as_bytes());
        let next = hex::encode(&chain::next(&prev, &id));
        let id = chain::id_string(&id);
        let j = journal_take(tx, 1)?;
        tx.execute(
            "INSERT INTO entries (docket, node, seq, id, chain, kind, at, keyid, envelope, journal, pen) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![docket, own, seq, id, next, kind, at, keyid, envelope, j, pen],
        )?;
        crate::fleet::store::files_put(tx, docket, own, envelope)?;
        let stored = Stored { docket: docket.to_string(), node: own.to_string(), seq, id, chain: next, envelope: envelope.to_string() };
        let was: Option<String> = tx.query_row("SELECT state FROM dockets WHERE id = ?1", params![docket], |r| r.get(0)).optional()?;
        let was = match was {
            Some(s) => Some(serde_json::from_str(&s)?),
            None => None,
        };
        if let Some(st) = fold(&stored, was) {
            let json = serde_json::to_string(&st)?;
            tx.execute("INSERT INTO dockets (id, n, state) VALUES (?1, ?2, ?3) ON CONFLICT (id) DO UPDATE SET state = ?3", params![st.id, docket_n(&st.id), json])?;
            self.states.push(json);
        }
        Ok(stored)
    }

    /// Store an entry `Signer::sign` made, and fold it into its docket's
    /// state as `Core::append` does (`DocketState::apply`).
    pub fn append_staged(&mut self, s: &crate::hub::Staged) -> Result<Stored> {
        let stored = self.append_folded(&s.docket, &s.envelope, &s.kind, &s.at, &s.keyid, |x, was| {
            let mut st = was.unwrap_or_else(|| DocketState::new(&s.docket));
            st.apply(&x.node, x.seq, &x.chain, &s.entry);
            Some(st)
        })?;
        self.staged.push((stored.clone(), s.entry.clone()));
        Ok(stored)
    }

    /// The entries `append_staged` stored so far, in order: for what runs
    /// after the commit (`Core::commit`).
    pub(crate) fn take_staged(&mut self) -> Vec<(Stored, crate::record::Entry)> {
        std::mem::take(&mut self.staged)
    }

    /// Run `f` as one part of this transaction (a SAVEPOINT): on an error,
    /// what it wrote is undone, the parsed states and staged entries with
    /// it, and the rest of the transaction goes on. For a batch whose items
    /// may each be refused (`control::admit::batch`).
    pub fn savepoint<R>(&mut self, f: impl FnOnce(&mut Tx<'_>) -> Result<R>) -> Result<R> {
        let (states, staged) = (self.states.len(), self.staged.len());
        self.tx.execute_batch("SAVEPOINT tx_part")?;
        match f(self) {
            Ok(r) => {
                self.tx.execute_batch("RELEASE tx_part")?;
                Ok(r)
            }
            Err(e) => {
                self.tx.execute_batch("ROLLBACK TO tx_part; RELEASE tx_part")?;
                self.states.truncate(states);
                self.staged.truncate(staged);
                Err(e)
            }
        }
    }

    /// `Store::next_docket`, in this transaction.
    pub fn next_docket(&mut self, fleet: &crate::identity::Identity) -> Result<(String, i64)> {
        let tx = &self.tx;
        let count: String = tx.query_row("SELECT v FROM meta WHERE k = 'docket_n'", [], |r| r.get(0)).optional()?.unwrap_or_else(|| "0".into());
        let mut n: i64 = count.parse().map_err(|_| anyhow::anyhow!("the store's docket count ({count:?}) isn't a number"))?;
        let id = loop {
            n += 1;
            anyhow::ensure!(n > 0 && n <= 999_999_999, "this hub has numbered every docket it can");
            let id = fleet.docket(n as u64);
            let used: bool = tx.query_row("SELECT EXISTS (SELECT 1 FROM entries WHERE docket = ?1) OR EXISTS (SELECT 1 FROM dockets WHERE id = ?1)", params![id], |r| r.get(0))?;
            if !used {
                break id;
            }
        };
        tx.execute("INSERT INTO meta (k, v) VALUES ('docket_n', ?1) ON CONFLICT (k) DO UPDATE SET v = ?1", params![n.to_string()])?;
        Ok((id, n))
    }

    /// `Store::put_blob`, in this transaction.
    pub fn put_blob(&mut self, digest: &str, bytes: &[u8], at: &str) -> Result<()> {
        put_blob(&self.tx, digest, bytes, at)
    }

    /// `Store::put_key`, in this transaction.
    pub fn put_key(&mut self, keyid: &str, name: &str, at: &str) -> Result<()> {
        put_key(&self.tx, keyid, name, at)
    }

    /// A docket's state as this transaction has it, with what it wrote.
    pub fn state(&self, docket: &str) -> Result<Option<DocketState>> {
        let json: Option<String> = self.tx.query_row("SELECT state FROM dockets WHERE id = ?1", params![docket], |r| r.get(0)).optional()?;
        Ok(match json {
            Some(j) => Some(serde_json::from_str(&j)?),
            None => None,
        })
    }
}

/// Keep a file under the sha256 of its bytes (once).
fn put_blob(c: &Connection, digest: &str, bytes: &[u8], at: &str) -> Result<()> {
    c.execute("INSERT OR IGNORE INTO blobs (digest, size, bytes, added_at) VALUES (?1, ?2, ?3, ?4)", params![digest, bytes.len() as i64, bytes, at])?;
    Ok(())
}

/// Name a key this store's entries may be signed by.
fn put_key(c: &Connection, keyid: &str, name: &str, at: &str) -> Result<()> {
    let have: Option<String> = c.query_row("SELECT name FROM keys WHERE keyid = ?1", params![keyid], |r| r.get(0)).optional()?;
    match have {
        Some(n) if n != name => bail!("key {keyid} is already {n}"),
        Some(_) => Ok(()),
        None => {
            c.execute("INSERT INTO keys (keyid, name, added_at) VALUES (?1, ?2, ?3)", params![keyid, name, at])?;
            Ok(())
        }
    }
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        keep_before_strands(&conn, path)?;
        conn.execute_batch(SCHEMA)?;
        migrate(&conn)?;
        let own = own_strand(&conn)?;
        // A store copied from a backup isn't the one the file beside it
        // names: its feed's cursors are made stale before anything is
        // served.
        let beside = path.parent().unwrap_or(Path::new(".")).join(crate::control::store::STORE_INSTANCE_FILE);
        if let crate::control::store::Instance::Rotated { epoch, authority } = crate::control::store::check_instance(&conn, &beside)? {
            say!(
                "{} isn't the store {} names: a copy, or restored. Its change feed starts again (epoch {epoch}), and its authority is now {authority}.",
                path.display(),
                beside.display()
            );
        }
        Ok(Store {
            conn,
            own,
            parsed: Default::default(),
            readers: std::sync::Arc::new(Readers { path: Some(path.to_path_buf()), idle: Default::default() }),
            review: Default::default(),
            changed: Default::default(),
            notified_seq: Default::default(),
        })
    }

    #[cfg(test)]
    pub fn in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        migrate(&conn)?;
        let own = own_strand(&conn)?;
        Ok(Store {
            conn,
            own,
            parsed: Default::default(),
            readers: std::sync::Arc::new(Readers { path: None, idle: Default::default() }),
            review: Default::default(),
            changed: Default::default(),
            notified_seq: Default::default(),
        })
    }

    /// The node this store's own entries are on: its node id, or `local` on
    /// a hub that has none. Every docket this hub writes is on this strand.
    pub fn own(&self) -> &str {
        &self.own
    }

    /// After a commit: `changed` is notified when the newest change `seq`
    /// moved (`sqlite_sequence`, which only grows), and not otherwise.
    fn notify_changed(&self) {
        let seq: i64 = self.conn.query_row("SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'exec_changes'), 0)", [], |r| r.get(0)).unwrap_or(0);
        if self.notified_seq.swap(seq, std::sync::atomic::Ordering::SeqCst) != seq {
            self.changed.notify_waiters();
        }
    }

    /// Notified after each commit of a write, an ordered insert or a
    /// docket's drop that wrote a change row. A waiter arms itself
    /// (`notified()`, then `enable()`) before it reads, since a notice sent
    /// before it armed never reaches it.
    #[allow(dead_code)] // The feed's long poll waits on it.
    pub fn changed(&self) -> std::sync::Arc<tokio::sync::Notify> {
        self.changed.clone()
    }

    /// `wh store restore`, with the hub stopped. Nothing live is
    /// touched until the copy has passed: `backup` is copied beside the
    /// store (a consistent copy, its write-ahead log included), checked (a
    /// Wheelhouse store: `meta` and `entries`, and SQLite's `quick_check`),
    /// and rotated as the check at open would (a new feed epoch, a new store
    /// instance, the authority raised). Then the live store and its
    /// write-ahead files move aside as `<db>.before-restore` (`.2`, `.3`, …
    /// when one is there already), the copy takes its place, and the file
    /// beside it names the copy's instance. What it did, for the CLI to say,
    /// including whether the copy is another control plane's.
    #[allow(dead_code)] // `wh store restore` calls it.
    pub fn restore_from(backup: &Path, db: &Path) -> Result<Restored> {
        use crate::control::store as cs;
        ensure!(backup.is_file(), "{} isn't a file", backup.display());
        if let (Ok(a), Ok(b)) = (backup.canonicalize(), db.canonicalize()) {
            ensure!(a != b, "{} is the store itself", backup.display());
        }
        if let Some(dir) = db.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let control_of = |c: &Connection| -> Option<String> { c.query_row("SELECT v FROM meta WHERE k = ?1", [cs::META_CONTROL], |r| r.get(0)).optional().ok().flatten() };
        let not_ours = |why: String| anyhow!("{} isn't a Wheelhouse store: {why}", backup.display());
        // 1. The copy, beside the store, checked and rotated.
        let tmp = db.with_extension("restoring");
        let _ = std::fs::remove_file(&tmp);
        let copied = (|| -> Result<(String, String, u64, Option<String>)> {
            {
                let src = Connection::open_with_flags(backup, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX)
                    .map_err(|e| not_ours(e.to_string()))?;
                src.execute("VACUUM INTO ?1", [tmp.to_string_lossy()]).map_err(|e| not_ours(e.to_string()))?;
            }
            let c = Connection::open(&tmp)?;
            let check: String = c.query_row("PRAGMA quick_check", [], |r| r.get(0)).map_err(|e| not_ours(e.to_string()))?;
            ensure!(check == "ok", not_ours(format!("SQLite's check says {check}")));
            for table in ["meta", "entries"] {
                let has: bool = c.query_row("SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)", [table], |r| r.get(0))?;
                ensure!(has, not_ours(format!("it has no {table} table")));
            }
            let theirs = control_of(&c);
            let (epoch, instance, authority) = cs::rotate_meta(&c)?;
            Ok((epoch, instance, authority, theirs))
        })();
        let (epoch, instance, authority, theirs) = match copied {
            Ok(x) => x,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
        };
        // 2. The live store aside, whole, then the copy in its place.
        let name = db.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "wheelhouse.db".into());
        let dir = db.parent().unwrap_or(Path::new("."));
        let mut before = dir.join(format!("{name}.before-restore"));
        let mut n = 1;
        while before.exists() {
            n += 1;
            before = dir.join(format!("{name}.before-restore.{n}"));
        }
        let ours = if db.exists() {
            let live = Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX).ok();
            let ours = live.as_ref().and_then(control_of);
            drop(live);
            std::fs::rename(db, &before).with_context(|| format!("moving {} aside", db.display()))?;
            for suffix in ["-wal", "-shm"] {
                let from = dir.join(format!("{name}{suffix}"));
                if from.exists() {
                    std::fs::rename(&from, dir.join(format!("{}{suffix}", before.file_name().unwrap_or_default().to_string_lossy())))?;
                }
            }
            ours
        } else {
            None
        };
        std::fs::rename(&tmp, db).with_context(|| format!("putting {} in place", db.display()))?;
        cs::write_instance(&dir.join(cs::STORE_INSTANCE_FILE), &instance)?;
        // Migrated as any open migrates; the instance now matches.
        drop(Store::open(db)?);
        let control = match (ours, theirs) {
            (Some(a), Some(b)) if a != b => Some((a, b)),
            _ => None,
        };
        Ok(Restored { epoch, authority, instance, before, control })
    }

    /// Read-only connections to the same database, to read without the
    /// hub's lock: take the `Arc` under it, read after letting it go.
    pub fn readers(&self) -> std::sync::Arc<Readers> {
        self.readers.clone()
    }

    fn parsed(&self) -> std::sync::MutexGuard<'_, Parsed> {
        self.parsed.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// After a write of `json` (a docket's state) committed: the parsed
    /// states, if they're kept, have it too.
    fn parsed_put(&self, json: &str) {
        let mut p = self.parsed();
        if p.all.is_none() {
            return;
        }
        match serde_json::from_str::<DocketState>(json) {
            Ok(st) => p.put(st),
            // Can't happen (it was just written from one), but if it did,
            // the store is read again rather than trusted.
            Err(_) => p.all = None,
        }
    }

    /// The parsed states are read again from the table: after a write
    /// around them (`fleet::store::drop_strands`).
    pub fn forget_parsed(&self) {
        self.parsed().all = None;
    }

    /// Take a docket out whole: its entries and its state. Only for one
    /// that never got anywhere (a fleet log whose making failed).
    pub fn drop_docket(&mut self, docket: &str) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM entries WHERE docket = ?1", params![docket])?;
        tx.execute("DELETE FROM dockets WHERE id = ?1", params![docket])?;
        tx.commit()?;
        self.forget_parsed();
        self.notify_changed();
        Ok(())
    }

    /// Every meta key starting with `prefix`, with its value.
    pub fn meta_like(&self, prefix: &str) -> Result<Vec<(String, String)>> {
        let mut st = self.conn.prepare("SELECT k, v FROM meta WHERE substr(k, 1, length(?1)) = ?1 ORDER BY k")?;
        let rows = st.query_map(params![prefix], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The connection, for a module that keeps derived tables of its own
    /// (`crate::memory`).
    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    pub(crate) fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    #[cfg(test)]
    pub fn conn_for_tests(&self) -> &Connection {
        // A test may write around the store: read it again after.
        self.parsed().all = None;
        *self.review.lock().unwrap_or_else(|e| e.into_inner()) = None;
        &self.conn
    }

    /// Queue a prompt for an agent's pane, for when its turn ends.
    pub fn queue_prompt(&mut self, docket: &str, block: &str, body: &str) -> Result<i64> {
        self.conn
            .execute("INSERT INTO prompt_queue (docket, block, body, status, created_at) VALUES (?1, ?2, ?3, 'queued', ?4)", params![docket, block, body, crate::time::now_ms()])?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Queued prompts, oldest first. One docket's, or all.
    pub fn queued_prompts(&self, docket: Option<&str>) -> Result<Vec<QueuedPrompt>> {
        let mut st = self.conn.prepare("SELECT id, docket, block, body, created_at FROM prompt_queue WHERE status = 'queued' AND (?1 IS NULL OR docket = ?1) ORDER BY id")?;
        let rows = st.query_map(params![docket], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Mark a queued prompt `sent` or `cancelled`; false if it wasn't queued.
    /// Move a queued prompt from one status to another, only if it's in
    /// `from`: `queued` → `sending` claims it for typing (so Take back can't
    /// win a race with it), `sending` → `sent` or back to `queued`.
    pub fn move_prompt(&mut self, id: i64, docket: &str, from: &str, to: &str) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE prompt_queue SET status = ?4, sent_at = CASE WHEN ?4 = 'sent' THEN ?5 ELSE sent_at END WHERE id = ?1 AND docket = ?2 AND status = ?3",
            params![id, docket, from, to, crate::time::now_ms()],
        )?;
        Ok(n > 0)
    }

    /// The bodies of these prompts that are `sending` now, in order.
    pub fn prompts_sending(&self, docket: &str, ids: &[i64]) -> Result<Vec<String>> {
        let mut st = self.conn.prepare("SELECT id, body FROM prompt_queue WHERE docket = ?1 AND status = 'sending' ORDER BY id")?;
        let rows = st.query_map(params![docket], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        Ok(rows.filter_map(|r| r.ok()).filter(|(id, _)| ids.contains(id)).map(|(_, b)| b).collect())
    }

    pub fn set_prompt_status(&mut self, id: i64, docket: &str, status: &str) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE prompt_queue SET status = ?3, sent_at = CASE WHEN ?3 = 'sent' THEN ?4 ELSE sent_at END WHERE id = ?1 AND docket = ?2 AND status = 'queued'",
            params![id, docket, status, crate::time::now_ms()],
        )?;
        Ok(n > 0)
    }

    /// Keep a file under the hex sha256 of its bytes (once).
    pub fn put_blob(&mut self, digest: &str, bytes: &[u8], at: &str) -> Result<()> {
        put_blob(&self.conn, digest, bytes, at)
    }

    pub fn blob(&self, digest: &str) -> Result<Option<Vec<u8>>> {
        Ok(self.conn.query_row("SELECT bytes FROM blobs WHERE digest = ?1", params![digest], |r| r.get::<_, Vec<u8>>(0)).optional()?)
    }

    /// The first `n` bytes of a file kept (all of it, if it's shorter).
    pub fn blob_head(&self, digest: &str, n: usize) -> Result<Option<Vec<u8>>> {
        Ok(self.conn.query_row("SELECT substr(bytes, 1, ?2) FROM blobs WHERE digest = ?1", params![digest, n as i64], |r| r.get::<_, Vec<u8>>(0)).optional()?)
    }

    pub fn blob_size(&self, digest: &str) -> Result<Option<u64>> {
        Ok(self.conn.query_row("SELECT size FROM blobs WHERE digest = ?1", params![digest], |r| r.get::<_, i64>(0)).optional()?.map(|n| n.max(0) as u64))
    }

    /// Only for a staged image nothing pins (`images::prune`).
    pub fn delete_blob(&mut self, digest: &str) -> Result<()> {
        self.conn.execute("DELETE FROM blobs WHERE digest = ?1", params![digest])?;
        Ok(())
    }

    /// An image staged by the app, not sent yet.
    pub fn stage(&mut self, digest: &str, at: &str) -> Result<()> {
        self.conn.execute("INSERT OR IGNORE INTO staged_images (digest, at) VALUES (?1, ?2)", params![digest, at])?;
        Ok(())
    }

    /// Sent (or let go of): no longer waiting.
    pub fn unstage(&mut self, digest: &str) -> Result<()> {
        self.conn.execute("DELETE FROM staged_images WHERE digest = ?1", params![digest])?;
        Ok(())
    }

    /// The bytes of the images staged and not sent.
    pub fn staged_bytes(&self) -> Result<u64> {
        Ok(self.conn.query_row("SELECT COALESCE(SUM(b.size), 0) FROM staged_images s JOIN blobs b ON b.digest = s.digest", [], |r| r.get::<_, i64>(0))?.max(0) as u64)
    }

    pub fn staged_before(&self, at: &str) -> Result<Vec<String>> {
        let mut st = self.conn.prepare("SELECT digest FROM staged_images WHERE at < ?1")?;
        let rows = st.query_map(params![at], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn has_blob(&self, digest: &str) -> Result<bool> {
        Ok(self.conn.query_row("SELECT 1 FROM blobs WHERE digest = ?1", params![digest], |_| Ok(())).optional()?.is_some())
    }

    pub fn meta_get(&self, k: &str) -> Result<Option<String>> {
        Ok(self.conn.query_row("SELECT v FROM meta WHERE k = ?1", params![k], |r| r.get::<_, String>(0)).optional()?)
    }

    pub fn meta_set(&mut self, k: &str, v: &str) -> Result<()> {
        self.conn.execute("INSERT INTO meta (k, v) VALUES (?1, ?2) ON CONFLICT (k) DO UPDATE SET v = ?2", params![k, v])?;
        Ok(())
    }

    /// Every PR the Review protocol knows: (key, docket, body), by repo
    /// then number, read from the table (`review_parsed` is what the hub
    /// reads).
    #[cfg(test)]
    pub fn review_prs(&self) -> Result<Vec<(String, Option<String>, String)>> {
        let mut st = self.conn.prepare("SELECT key, docket, body FROM review_prs ORDER BY repo, pr")?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// The PRs with a docket whose links haven't been read (no `integrated_at`):
    /// (key, body). Filtered here so the watcher, under the hub's lock every
    /// step, needn't parse every PR. A body that isn't JSON is left out.
    pub fn review_prs_to_integrate(&self) -> Result<Vec<(String, String)>> {
        let mut st = self.conn.prepare(
            "SELECT key, body FROM review_prs WHERE docket IS NOT NULL
             AND CASE WHEN json_valid(body) THEN json_extract(body, '$.integrated_at') IS NULL ELSE 0 END
             ORDER BY repo, pr",
        )?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn review_pr(&self, key: &str) -> Result<Option<(Option<String>, String)>> {
        Ok(self.conn.query_row("SELECT docket, body FROM review_prs WHERE key = ?1", params![key], |r| Ok((r.get(0)?, r.get(1)?))).optional()?)
    }

    pub fn put_review_pr(&mut self, key: &str, repo: &str, pr: i64, docket: Option<&str>, body: &str) -> Result<()> {
        // The row as written, read back: what the parsed PRs keep.
        let (repo, pr, docket): (String, i64, Option<String>) = self.conn.query_row(
            "INSERT INTO review_prs (key, repo, pr, docket, body, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (key) DO UPDATE SET docket = COALESCE(?4, docket), body = ?5, updated_at = ?6
             RETURNING repo, pr, docket",
            params![key, repo, pr, docket, body, crate::time::now()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let mut cache = self.review.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rows) = cache.as_mut() {
            // Its place is the row's: a key first written under another
            // repo or number keeps that one (the update doesn't change it).
            rows.retain(|(_, _, k), _| k != key);
            rows.insert((repo, pr, key.to_string()), ReviewRow::read(docket, body));
        }
        Ok(())
    }

    /// Every PR the Review protocol knows, parsed, by repo then number:
    /// shared, not copied, and not parsed again until it's written.
    pub fn review_parsed(&self) -> Result<Vec<ReviewPr>> {
        let mut cache = self.review.lock().unwrap_or_else(|e| e.into_inner());
        if cache.is_none() {
            let mut st = self.conn.prepare("SELECT key, repo, pr, docket, body FROM review_prs")?;
            let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, Option<String>>(3)?, r.get::<_, String>(4)?)))?;
            let mut all = ReviewRows::new();
            for row in rows {
                let (key, repo, pr, docket, body) = row?;
                all.insert((repo, pr, key), ReviewRow::read(docket, &body));
            }
            *cache = Some(all);
        }
        Ok(cache.as_ref().map(|all| all.iter().map(|((_, _, key), r)| ReviewPr { key: key.clone(), docket: r.docket.clone(), pr: r.pr.clone() }).collect()).unwrap_or_default())
    }

    pub fn build_tasks(&self) -> Result<Vec<String>> {
        let mut st = self.conn.prepare("SELECT body FROM build_tasks ORDER BY docket")?;
        let rows = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn build_task(&self, docket: &str) -> Result<Option<String>> {
        Ok(self.conn.query_row("SELECT body FROM build_tasks WHERE docket = ?1", params![docket], |r| r.get(0)).optional()?)
    }

    pub fn put_build_task(&mut self, docket: &str, body: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO build_tasks (docket, body, updated_at) VALUES (?1, ?2, ?3) ON CONFLICT (docket) DO UPDATE SET body = ?2, updated_at = ?3",
            params![docket, body, crate::time::now()],
        )?;
        Ok(())
    }

    /// The next docket number, under this hub's prefix (`D-n`, `S-n`).
    /// One count per store: a store's prefix is for life
    /// (`identity::resolve`). A number already used, by a count that fell
    /// behind (a store copied back, a hand edit), is skipped, never reused.
    pub fn next_docket(&mut self, fleet: &crate::identity::Identity) -> Result<(String, i64)> {
        self.write(|tx| tx.next_docket(fleet))
    }

    /// The node id this store was first run under, if any.
    pub fn fleet_node(&self) -> Result<Option<String>> {
        self.meta_get(FLEET_NODE)
    }

    /// What this store already says about whose it is: the node id it was
    /// run under, and the fleet prefixes its own dockets are numbered under
    /// (those it opened: a peer's dockets it holds a copy of aren't its,
    /// nor one it wrote while the peer passed it the pen). Only a docket's
    /// home writes its #1.
    pub fn fleet_recorded(&self) -> Result<crate::identity::Recorded> {
        let own = own_strand(&self.conn)?;
        let mut st = self.conn.prepare("SELECT DISTINCT docket FROM entries WHERE seq = 1 AND node IN (?1, ?2)")?;
        let ids: Vec<String> = st.query_map(params![own, LOCAL_STRAND], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        let peers: bool = self.conn.query_row("SELECT EXISTS (SELECT 1 FROM fleet_peers)", [], |r| r.get(0))?;
        Ok(crate::identity::Recorded { peers, ..crate::identity::Recorded::of(self.meta_get(FLEET_NODE)?, self.meta_get(FLEET_PREFIX)?, ids) })
    }

    /// Keep the node id and prefix this store is run under, the first time:
    /// they're checked at every start after (`identity::resolve`). A hub with
    /// no node id keeps nothing, as before the fleet.
    ///
    /// The first time, the entries it wrote as `local` go on its node's
    /// strand: they were always this node's. True when that moved any, as
    /// a docket's agents are keyed by their strand's node (the caller folds
    /// them again).
    pub fn record_fleet(&mut self, fleet: &crate::identity::Identity) -> Result<bool> {
        let Some(node) = fleet.node() else { return Ok(false) };
        let tx = self.conn.transaction()?;
        for (k, v) in [(FLEET_NODE, node), (FLEET_PREFIX, fleet.prefix())] {
            let was: Option<String> = tx.query_row("SELECT v FROM meta WHERE k = ?1", params![k], |r| r.get(0)).optional()?;
            match was {
                Some(was) if was == v => {}
                Some(was) => anyhow::bail!("this store was written with {k} {was}, not {v}"),
                None => {
                    tx.execute("INSERT INTO meta (k, v) VALUES (?1, ?2)", params![k, v])?;
                }
            }
        }
        let moved = tx.execute("UPDATE entries SET node = ?1 WHERE node = ?2", params![node, LOCAL_STRAND])?;
        // Memory says whose strand each entry is on (who may have signed it): the same move.
        // Only where the table has the column: a store whose memory didn't
        // build again at this start has the older table, rebuilt later.
        for t in ["memory_entry", "memory"] {
            let has: bool = tx.query_row(&format!("SELECT COUNT(*) > 0 FROM pragma_table_info('{t}') WHERE name = 'node'"), [], |r| r.get(0))?;
            if has {
                tx.execute(&format!("UPDATE {t} SET node = ?1 WHERE node = ?2"), params![node, LOCAL_STRAND])?;
            }
        }
        tx.commit()?;
        self.own = node.to_string();
        if moved > 0 {
            say!("store: {moved} entries written before this hub's node id are on {node}'s strand");
        }
        Ok(moved > 0)
    }

    /// Append an envelope to a docket: give it the next seq and chain it.
    /// Store an entry and the docket's state it folds to, in one
    /// transaction: a crash or an error leaves both as they were, never the
    /// entry without its state. `fold` gets the stored entry and the state
    /// so far, and returns the new state (or none, to leave it).
    pub fn append_folded(
        &mut self,
        docket: &str,
        envelope: &str,
        kind: &str,
        at: &str,
        keyid: &str,
        fold: impl FnOnce(&Stored, Option<DocketState>) -> Option<DocketState>,
    ) -> Result<Stored> {
        self.write(|tx| tx.append_folded(docket, envelope, kind, at, keyid, fold))
    }

    /// One write transaction (`BEGIN IMMEDIATE`), for several entries and
    /// other rows that must commit together. On
    /// `Ok`, it commits, then the parsed states take each state written. On
    /// an error or a panic in `f`, nothing is kept: the transaction rolls
    /// back as it's dropped.
    pub fn write<R>(&mut self, f: impl FnOnce(&mut Tx<'_>) -> Result<R>) -> Result<R> {
        let (out, states) = {
            let tx = self.conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let mut t = Tx { tx, own: &self.own, states: Vec::new(), staged: Vec::new() };
            let out = f(&mut t)?;
            let Tx { tx, states, .. } = t;
            tx.commit()?;
            (out, states)
        };
        for json in states {
            self.parsed_put(&json);
        }
        self.notify_changed();
        Ok(out)
    }

    /// Store an entry another hub ordered (a workspace's), at the place it
    /// gave it: only if it's the next one and follows the chain this store
    /// has, so a history that changed underneath is never taken in. Folds
    /// it in the same transaction, as `append_folded` does.
    pub fn insert_ordered(&mut self, s: &Stored, kind: &str, at: &str, keyid: &str, fold: impl FnOnce(&Stored, Option<DocketState>) -> Option<DocketState>) -> Result<()> {
        // On this store's own strand: what `fold` reads is where it went.
        let s = &Stored { node: self.own.clone(), ..s.clone() };
        let tx = self.conn.transaction()?;
        let own = self.own.as_str();
        one_strand(&tx, &s.docket, own)?;
        let last: Option<(i64, String)> = tx
            .query_row("SELECT seq, chain FROM entries WHERE docket = ?1 AND node = ?2 ORDER BY seq DESC LIMIT 1", params![s.docket, own], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let (want, prev) = match last {
            None => (1, chain::GENESIS),
            Some((n, c)) => (n + 1, chain::parse_chain(&c).context("a stored chain value isn't hex")?),
        };
        if s.seq != want {
            bail!("{} #{} doesn't follow #{}", s.docket, s.seq, want - 1);
        }
        let id = chain::entry_id(s.envelope.as_bytes());
        if chain::id_string(&id) != s.id {
            bail!("{} #{}: its bytes don't match its id", s.docket, s.seq);
        }
        if hex::encode(&chain::next(&prev, &id)) != s.chain {
            bail!("{} #{}: it doesn't follow the chain this hub has: the history changed", s.docket, s.seq);
        }
        let j = journal_take(&tx, 1)?;
        tx.execute(
            "INSERT INTO entries (docket, node, seq, id, chain, kind, at, keyid, envelope, journal) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![s.docket, own, s.seq, s.id, s.chain, kind, at, keyid, s.envelope, j],
        )?;
        crate::fleet::store::files_put(&tx, &s.docket, own, &s.envelope)?;
        let was: Option<String> = tx.query_row("SELECT state FROM dockets WHERE id = ?1", params![s.docket], |r| r.get(0)).optional()?;
        let was = match was {
            Some(x) => Some(serde_json::from_str(&x)?),
            None => None,
        };
        let mut wrote = None;
        if let Some(st) = fold(s, was) {
            let json = serde_json::to_string(&st)?;
            tx.execute("INSERT INTO dockets (id, n, state) VALUES (?1, ?2, ?3) ON CONFLICT (id) DO UPDATE SET state = ?3", params![st.id, docket_n(&st.id), json])?;
            wrote = Some(json);
        }
        tx.commit()?;
        if let Some(json) = wrote {
            self.parsed_put(&json);
        }
        self.notify_changed();
        Ok(())
    }

    /// Store a run of entries another hub ordered, each at the place it
    /// gave it, in one transaction, folding each docket's state once at the
    /// end: what `insert_ordered` does for each in turn, at a fraction of
    /// the cost (one commit, one state written per docket, not one each).
    /// For taking in a workspace's page, or another hub's whole record.
    ///
    /// Each entry gets `check`'s checks (its signature, the rules), which
    /// open it: its kind, time, signer, and what `fold` and the caller need
    /// of it. Then the checks `insert_ordered` makes (it's the next on its
    /// docket, its bytes match its id, it follows the chain this store has):
    /// the order of a caller that checks, then calls `insert_ordered`, so
    /// the first that fails says what it would have. `check` may refuse an
    /// entry that `insert_ordered` would then have refused too, so it must
    /// change nothing: what an entry changes goes in `fold`, which is called
    /// once it's in. `fold` applies it to its docket's state (none yet: a
    /// docket with no state), and says whether it changed it.
    ///
    /// It stops at the first entry that fails a check: the ones before it
    /// are kept, as one at a time would have kept them, and the error says
    /// why. A failure of the database, or a panic, keeps none of them. At
    /// most `BATCH_MAX` entries: the caller holds the hub's lock for one
    /// batch at a time.
    pub fn insert_ordered_batch<T>(
        &mut self,
        node: Option<&str>,
        batch: &[Stored],
        mut check: impl FnMut(&Stored) -> Result<Opened<T>>,
        mut fold: impl FnMut(&Stored, &T, &mut Option<DocketState>) -> bool,
    ) -> Result<Batch<T>> {
        ensure!(batch.len() <= BATCH_MAX, "a batch of {} entries: at most {BATCH_MAX}", batch.len());
        // Whose strand the entries go on: a peer's, or this store's own (a
        // workspace's entries, kept here as this hub's copy).
        let node = node.unwrap_or(&self.own).to_string();
        let node = node.as_str();
        let tx = self.conn.transaction()?;
        // A bulk import: no change row per entry, one per docket at the end.
        // The flag never outlives the transaction.
        tx.execute("INSERT OR REPLACE INTO meta (k, v) VALUES (?1, '1')", [crate::control::store::META_CHANGES_BULK])?;
        // Each docket's place (the next seq, the chain so far) and state,
        // read once, kept as the batch goes.
        let mut heads: std::collections::HashMap<String, (i64, [u8; 32], Option<String>)> = Default::default();
        let mut states: Vec<(String, Option<DocketState>, bool)> = Vec::new();
        let mut taken = Vec::with_capacity(batch.len());
        let mut stopped = None;
        {
            let mut was = tx.prepare_cached("SELECT state FROM dockets WHERE id = ?1")?;
            let mut put = tx.prepare_cached(
                "INSERT INTO entries (docket, node, seq, id, chain, kind, at, keyid, envelope, journal, pen) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            )?;
            // The journal numbers this batch takes: the counter is moved once,
            // at its end, by as many as went in.
            let first: i64 = tx.query_row("SELECT n FROM entries_journal", [], |r| r.get(0))?;
            for s in batch {
                // What `fold` reads is where it went: this strand.
                let placed;
                let s = if s.node == node {
                    s
                } else {
                    placed = Stored { node: node.to_string(), ..s.clone() };
                    &placed
                };
                let o = match check(s) {
                    Ok(o) => o,
                    Err(e) => {
                        stopped = Some(e);
                        break;
                    }
                };
                let head = match heads.get(s.docket.as_str()) {
                    Some(h) => h.clone(),
                    None => {
                        let h = match last_of(&tx, &s.docket)? {
                            None => (1, chain::GENESIS, None),
                            Some((n, c, w)) => (n + 1, c, Some(w)),
                        };
                        heads.insert(s.docket.clone(), h.clone());
                        h
                    }
                };
                let (want, prev, writer) = head;
                // Only the node holding the docket's pen writes its next entry.
                let pen = pen_of(&o.kind, &s.envelope);
                if let Some(w) = writer
                    && let Err(e) = may_write(&tx, &s.docket, &w, node, pen.as_deref() == Some(node))
                {
                    stopped = Some(e);
                    break;
                }
                let id = chain::entry_id(s.envelope.as_bytes());
                let next = chain::next(&prev, &id);
                let fails = if s.seq != want {
                    Some(anyhow!("{} #{} doesn't follow #{}", s.docket, s.seq, want - 1))
                } else if chain::id_string(&id) != s.id {
                    Some(anyhow!("{} #{}: its bytes don't match its id", s.docket, s.seq))
                } else if hex::encode(&next) != s.chain {
                    Some(anyhow!("{} #{}: it doesn't follow the chain this hub has: the history changed", s.docket, s.seq))
                } else {
                    None
                };
                if let Some(e) = fails {
                    stopped = Some(e);
                    break;
                }
                put.execute(params![s.docket, node, s.seq, s.id, s.chain, o.kind, o.at, o.keyid, s.envelope, first + 1 + taken.len() as i64, pen])?;
                crate::fleet::store::files_put(&tx, &s.docket, node, &s.envelope)?;
                heads.insert(s.docket.clone(), (want + 1, next, Some(pen.unwrap_or_else(|| node.to_string()))));
                let i = match states.iter().position(|(d, _, _)| *d == s.docket) {
                    Some(i) => i,
                    None => {
                        let st: Option<String> = was.query_row(params![s.docket], |r| r.get(0)).optional()?;
                        let st = match st {
                            Some(j) => Some(serde_json::from_str(&j)?),
                            None => None,
                        };
                        states.push((s.docket.clone(), st, false));
                        states.len() - 1
                    }
                };
                let (_, st, changed) = &mut states[i];
                if fold(s, &o.with, st) {
                    *changed = true;
                }
                taken.push(o.with);
            }
        }
        if !taken.is_empty() {
            journal_take(&tx, taken.len() as i64)?;
        }
        let mut wrote = Vec::new();
        for (_, st, changed) in &states {
            if let (Some(st), true) = (st, changed) {
                let json = serde_json::to_string(st)?;
                tx.execute("INSERT INTO dockets (id, n, state) VALUES (?1, ?2, ?3) ON CONFLICT (id) DO UPDATE SET state = ?3", params![st.id, docket_n(&st.id), json])?;
                wrote.push(json);
            }
        }
        tx.execute("DELETE FROM meta WHERE k = ?1", [crate::control::store::META_CHANGES_BULK])?;
        // One hint per docket the batch took an entry for, at its newest.
        for (docket, _, _) in &states {
            tx.execute(
                "INSERT INTO exec_changes (subject, revision, op, docket, at)
                 SELECT 'docket:' || docket, COALESCE(journal, seq), 'upsert', docket, at FROM entries WHERE docket = ?1 AND node = ?2 ORDER BY seq DESC LIMIT 1",
                params![docket, node],
            )?;
        }
        tx.commit()?;
        for json in &wrote {
            self.parsed_put(json);
        }
        self.notify_changed();
        Ok(Batch { taken, stopped })
    }

    /// Put an entry in the outbox; its number.
    pub fn outbox_push(&mut self, docket: &str, id: &str, envelope: &str, status: &str, why: Option<&str>) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO team_outbox (docket, id, envelope, status, why, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![docket, id, envelope, status, why, crate::time::now_ms()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// The outbox, oldest first: (n, docket, id, envelope, status, why, created_at).
    pub fn outbox(&self) -> Result<Vec<OutboxRow>> {
        let mut st = self.conn.prepare("SELECT n, docket, id, envelope, status, why, created_at FROM team_outbox ORDER BY n")?;
        let rows =
            st.query_map([], |r| Ok(OutboxRow { n: r.get(0)?, docket: r.get(1)?, id: r.get(2)?, envelope: r.get(3)?, status: r.get(4)?, why: r.get(5)?, created_at: r.get(6)? }))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn outbox_set(&mut self, n: i64, status: &str, why: Option<&str>) -> Result<bool> {
        Ok(self.conn.execute("UPDATE team_outbox SET status = ?2, why = ?3 WHERE n = ?1", params![n, status, why])? > 0)
    }

    pub fn outbox_remove(&mut self, n: i64) -> Result<()> {
        self.conn.execute("DELETE FROM team_outbox WHERE n = ?1", params![n])?;
        Ok(())
    }

    /// Save a docket's state as folded again from its entries.
    /// Forget a docket's saved state (one that should never have had one).
    pub fn drop_state(&mut self, id: &str) -> Result<()> {
        if self.conn.execute("DELETE FROM dockets WHERE id = ?1", [id])? > 0 {
            self.parsed().all = None;
        }
        Ok(())
    }

    pub fn put_state(&mut self, st: &DocketState) -> Result<()> {
        let json = serde_json::to_string(st)?;
        self.conn.execute("INSERT INTO dockets (id, n, state) VALUES (?1, ?2, ?3) ON CONFLICT (id) DO UPDATE SET state = ?3", params![st.id, docket_n(&st.id), json])?;
        self.parsed_put(&json);
        Ok(())
    }

    /// A docket's state, folded again from its entries.
    pub fn fold(&self, docket: &str) -> Result<DocketState> {
        let entries = self.entries(docket)?;
        let parsed: Vec<crate::record::Entry> = entries.iter().map(|s| s.entry()).collect::<Result<_>>()?;
        Ok(crate::record::fold::fold(docket, entries.iter().zip(&parsed).map(|(s, e)| (s.node.as_str(), s.seq, s.chain.as_str(), e))))
    }

    pub fn entries(&self, docket: &str) -> Result<Vec<Stored>> {
        let mut st = self.conn.prepare("SELECT docket, node, seq, id, chain, envelope FROM entries WHERE docket = ?1 ORDER BY seq")?;
        let rows = st.query_map(params![docket], stored_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// A docket's entry by its id: on the record, or (on a shared docket)
    /// signed here and waiting for the workspace to order it.
    pub fn entry_by_id(&self, docket: &str, id: &str) -> Result<Option<Stored>> {
        let ordered =
            self.conn.query_row("SELECT docket, node, seq, id, chain, envelope FROM entries WHERE docket = ?1 AND id = ?2", params![docket, id], stored_row).optional()?;
        if ordered.is_some() {
            return Ok(ordered);
        }
        Ok(self
            .conn
            .query_row("SELECT docket, id, envelope FROM team_outbox WHERE docket = ?1 AND id = ?2 ORDER BY n DESC LIMIT 1", params![docket, id], |r| {
                Ok(Stored { docket: r.get(0)?, node: String::new(), seq: 0, id: r.get(1)?, chain: String::new(), envelope: r.get(2)? })
            })
            .optional()?)
    }

    /// Whether a docket has an entry with this id.
    pub fn has_entry(&self, docket: &str, id: &str) -> Result<bool> {
        Ok(self.conn.query_row("SELECT 1 FROM entries WHERE docket = ?1 AND id = ?2", params![docket, id], |_| Ok(())).optional()?.is_some())
    }

    /// How many entries a docket has.
    pub fn entries_len(&self, docket: &str) -> Result<i64> {
        Ok(self.conn.query_row("SELECT COUNT(*) FROM entries WHERE docket = ?1", params![docket], |r| r.get(0))?)
    }

    /// A docket's entries after `after`, at most `limit` of them.
    pub fn entries_after(&self, docket: &str, after: i64, limit: usize) -> Result<Vec<Stored>> {
        let mut st = self.conn.prepare("SELECT docket, node, seq, id, chain, envelope FROM entries WHERE docket = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3")?;
        let rows = st.query_map(params![docket, after, limit as i64], stored_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn state(&self, id: &str) -> Result<Option<DocketState>> {
        if let Some(all) = self.parsed().all.as_ref() {
            return Ok(all.get(&(std::cmp::Reverse(docket_n(id)), id.to_string())).map(|k| (*k.st).clone()));
        }
        let s: Option<String> = self.conn.query_row("SELECT state FROM dockets WHERE id = ?1", params![id], |r| r.get(0)).optional()?;
        Ok(match s {
            Some(s) => Some(serde_json::from_str(&s)?),
            None => None,
        })
    }

    /// A docket's state, shared when the states are kept parsed: nothing
    /// is copied (for a look at one field, many times over).
    pub fn state_arc(&self, id: &str) -> Result<Option<std::sync::Arc<DocketState>>> {
        if let Some(all) = self.parsed().all.as_ref() {
            return Ok(all.get(&(std::cmp::Reverse(docket_n(id)), id.to_string())).map(|k| k.st.clone()));
        }
        Ok(self.state(id)?.map(std::sync::Arc::new))
    }

    /// The fleet log's nodes as the pen's rule reads them (`ENTRIES_PEN`):
    /// (node, prefix, revoked), all of them, replacing what was kept.
    pub fn put_fleet_nodes(&mut self, nodes: &[(String, String, bool)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM fleet_nodes", [])?;
        for (n, p, r) in nodes {
            tx.execute("INSERT INTO fleet_nodes (node, prefix, revoked) VALUES (?1, ?2, ?3)", params![n, p, r])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Every docket, newest first, shared: nothing is copied.
    pub fn states(&self) -> Result<Vec<std::sync::Arc<DocketState>>> {
        Ok(self.revs()?.into_iter().map(|r| r.st).collect())
    }

    /// Every docket, newest first, with its revision.
    pub fn revs(&self) -> Result<Vec<Rev>> {
        let mut p = self.parsed();
        if p.all.is_none() {
            let mut st = self.conn.prepare("SELECT state FROM dockets")?;
            let rows = st.query_map([], |r| r.get::<_, String>(0))?;
            let mut read = Vec::new();
            for row in rows {
                read.push(serde_json::from_str::<DocketState>(&row?)?);
            }
            // Every one gets a revision past any given before.
            p.all = Some(Default::default());
            for st in read {
                p.put(st);
            }
        }
        Ok(p.all.as_ref().map(|all| all.values().map(|k| Rev { rev: k.rev, st: k.st.clone() }).collect()).unwrap_or_default())
    }

    pub fn docket_ids(&self) -> Result<Vec<String>> {
        let mut st = self.conn.prepare("SELECT DISTINCT docket FROM entries")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn insert_message(&mut self, m: &Message) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO messages (docket, seq, from_addr, from_block, to_addr, to_block, subject, body, options, reply_to, choice, status, created_at, updated_at, entry)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13, ?14)",
            params![
                m.docket,
                m.seq,
                m.from_addr,
                m.from_block,
                m.to_addr,
                m.to_block,
                m.subject,
                m.body,
                serde_json::to_string(&m.options)?,
                m.reply_to,
                m.choice,
                m.status,
                m.created_at,
                m.entry
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn message(&self, id: i64) -> Result<Option<Message>> {
        Ok(self.messages_where("id = ?1", params![id])?.into_iter().next())
    }

    pub fn messages_where(&self, cond: &str, args: impl rusqlite::Params) -> Result<Vec<Message>> {
        self.messages_query(&format!("WHERE {cond} ORDER BY id"), args)
    }

    /// Messages the Traffic view shows (`crate::traffic`): with `after`,
    /// every one changed at or since it (oldest change first); without, the
    /// newest created at or since `since`, and every one still in flight.
    /// At most `limit`.
    pub fn messages_traffic(&self, since: &str, after: Option<&str>, limit: usize) -> Result<Vec<Message>> {
        let limit = limit as i64;
        match after {
            Some(a) => self.messages_query("WHERE updated_at >= ?1 ORDER BY updated_at, id LIMIT ?2", params![a, limit]),
            None => self.messages_query("WHERE created_at >= ?1 OR status IN ('queued', 'open', 'waiting') ORDER BY id DESC LIMIT ?2", params![since, limit]),
        }
    }

    /// The latest time any message changed, if there's one.
    pub fn messages_changed_last(&self) -> Result<Option<String>> {
        Ok(self.conn.query_row("SELECT MAX(updated_at) FROM messages", [], |r| r.get(0))?)
    }

    /// Prompts you queued for agents (`prompt_queue`) created at or since
    /// `since`, and every one not typed in yet: newest first, at most `limit`.
    pub fn prompts_traffic(&self, since: &str, after: Option<&str>, limit: usize) -> Result<Vec<TrafficPrompt>> {
        let mut st = self.conn.prepare(
            "SELECT id, docket, block, body, status, created_at, sent_at FROM prompt_queue
             WHERE created_at >= ?1 OR status IN ('queued', 'sending') OR (?3 IS NOT NULL AND sent_at >= ?3)
             ORDER BY id DESC LIMIT ?2",
        )?;
        let rows = st.query_map(params![since, limit as i64, after], |r| {
            Ok(TrafficPrompt { id: r.get(0)?, docket: r.get(1)?, block: r.get(2)?, body: r.get(3)?, status: r.get(4)?, created_at: r.get(5)?, sent_at: r.get(6)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// A prompt queued long ago, for tests of what a window holds.
    #[cfg(test)]
    pub fn backdate_prompt(&self, id: i64, created_at: &str) -> Result<()> {
        self.conn.execute("UPDATE prompt_queue SET created_at = ?2 WHERE id = ?1", params![id, created_at])?;
        Ok(())
    }

    /// One prompt you queued, whatever became of it.
    pub fn prompt(&self, id: i64) -> Result<Option<TrafficPrompt>> {
        let mut st = self.conn.prepare("SELECT id, docket, block, body, status, created_at, sent_at FROM prompt_queue WHERE id = ?1")?;
        let mut rows = st.query_map(params![id], |r| {
            Ok(TrafficPrompt { id: r.get(0)?, docket: r.get(1)?, block: r.get(2)?, body: r.get(3)?, status: r.get(4)?, created_at: r.get(5)?, sent_at: r.get(6)? })
        })?;
        Ok(rows.next().transpose()?)
    }

    fn messages_query(&self, tail: &str, args: impl rusqlite::Params) -> Result<Vec<Message>> {
        let sql = format!(
            "SELECT id, docket, seq, from_addr, from_block, to_addr, to_block, subject, body, options, reply_to, choice, status, why, created_at, updated_at, preview, entry
             FROM messages {tail}"
        );
        let mut st = self.conn.prepare(&sql)?;
        let rows = st.query_map(args, |r| {
            Ok(Message {
                id: r.get(0)?,
                docket: r.get(1)?,
                seq: r.get(2)?,
                from_addr: r.get(3)?,
                from_block: r.get(4)?,
                to_addr: r.get(5)?,
                to_block: r.get(6)?,
                subject: r.get(7)?,
                body: r.get(8)?,
                options: serde_json::from_str(&r.get::<_, String>(9)?).unwrap_or_default(),
                reply_to: r.get(10)?,
                choice: r.get(11)?,
                status: r.get(12)?,
                why: r.get(13)?,
                created_at: r.get(14)?,
                updated_at: r.get(15)?,
                preview: r.get::<_, Option<String>>(16)?.and_then(|p| serde_json::from_str(&p).ok()),
                entry: r.get(17)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_message_preview(&mut self, id: i64, preview: &serde_json::Value) -> Result<()> {
        self.conn.execute("UPDATE messages SET preview = ?2 WHERE id = ?1", params![id, preview.to_string()])?;
        Ok(())
    }

    pub fn set_message_preview_down(&mut self, id: i64, why: &str) -> Result<()> {
        let Some(m) = self.message(id)? else { return Ok(()) };
        let mut p = m.preview.unwrap_or_default();
        p["down"] = serde_json::json!(why);
        self.set_message_preview(id, &p)
    }

    /// The entry a message is on the record as.
    pub fn set_message_entry(&mut self, id: i64, entry: &str) -> Result<()> {
        self.conn.execute("UPDATE messages SET entry = ?2 WHERE id = ?1", params![id, entry])?;
        Ok(())
    }

    pub fn set_message_place(&mut self, id: i64, docket: &str, seq: i64) -> Result<()> {
        self.conn.execute("UPDATE messages SET docket = ?2, seq = ?3 WHERE id = ?1", params![id, docket, seq])?;
        Ok(())
    }

    pub fn set_message_status(&mut self, id: i64, status: &str, why: Option<&str>) -> Result<()> {
        self.conn.execute("UPDATE messages SET status = ?2, why = ?3, updated_at = ?4 WHERE id = ?1", params![id, status, why, crate::time::now_ms()])?;
        Ok(())
    }

    pub fn push_subscribe(&mut self, endpoint: &str, p256dh: &str, auth: &str, agent: Option<&str>) -> Result<()> {
        self.conn.execute(
            "INSERT INTO push_subs (endpoint, p256dh, auth, agent, created_at) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(endpoint) DO UPDATE SET p256dh = ?2, auth = ?3, agent = ?4, failures = 0",
            params![endpoint, p256dh, auth, agent, crate::time::now()],
        )?;
        Ok(())
    }

    pub fn push_unsubscribe(&mut self, endpoint: &str) -> Result<()> {
        self.conn.execute("DELETE FROM push_subs WHERE endpoint = ?1", [endpoint])?;
        Ok(())
    }

    pub fn push_unsubscribe_all(&mut self) -> Result<usize> {
        let n = self.conn.execute("DELETE FROM push_subs", [])?;
        Ok(n)
    }

    /// `(endpoint, p256dh, auth)` for every subscribed device.
    pub fn push_subs(&self) -> Result<Vec<(String, String, String)>> {
        let mut st = self.conn.prepare("SELECT endpoint, p256dh, auth FROM push_subs")?;
        Ok(st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?)
    }

    /// Safe metadata for subscribed push devices (never returns p256dh or auth keys).
    pub fn push_subs_info(&self) -> Result<Vec<serde_json::Value>> {
        let mut st = self.conn.prepare("SELECT endpoint, agent, created_at, last_ok, failures FROM push_subs ORDER BY created_at DESC")?;
        let rows = st
            .query_map([], |r| {
                Ok(serde_json::json!({
                    "endpoint": r.get::<_, String>(0)?,
                    "agent": r.get::<_, Option<String>>(1)?,
                    "created_at": r.get::<_, String>(2)?,
                    "last_ok": r.get::<_, Option<String>>(3)?,
                    "failures": r.get::<_, i64>(4)?,
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn push_result(&mut self, endpoint: &str, ok: bool) -> Result<()> {
        let sql = if ok {
            "UPDATE push_subs SET failures = 0, last_ok = ?2 WHERE endpoint = ?1"
        } else {
            "UPDATE push_subs SET failures = failures + 1 WHERE endpoint = ?1 AND ?2 IS NOT NULL"
        };
        self.conn.execute(sql, params![endpoint, crate::time::now()])?;
        Ok(())
    }

    pub fn put_key(&mut self, keyid: &str, name: &str, at: &str) -> Result<()> {
        put_key(&self.conn, keyid, name, at)
    }

    /// Keep what transcripts' calls came to, a minute at a time, in one
    /// transaction. A minute of a transcript read again replaces all that
    /// was kept for that minute, every model's (the file grew, or a model
    /// is named differently now), so it never counts twice. Minutes not in
    /// `rows` are never removed, so a transcript that's gone still counts.
    /// `rows` must hold each of its (transcript, minute)s whole.
    pub fn put_usage(&mut self, rows: &[crate::usage::Row]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut clear = tx.prepare("DELETE FROM usage WHERE file = ?1 AND minute = ?2")?;
            let mut put = tx.prepare(
                "INSERT INTO usage (file, minute, provider, model, docket, input, cache_read, cache_write, output, write_1h) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT (file, minute, provider, model) DO UPDATE SET docket = ?5, input = ?6, cache_read = ?7, cache_write = ?8, output = ?9, write_1h = ?10",
            )?;
            let mut cleared: std::collections::HashSet<(&str, i64)> = std::collections::HashSet::new();
            for r in rows {
                if cleared.insert((r.file.as_str(), r.minute)) {
                    clear.execute(params![r.file, r.minute])?;
                }
                let [i, cr, cw, o] = r.tokens;
                put.execute(params![r.file, r.minute, r.provider, r.model, r.docket, i, cr, cw, o, r.write_1h])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// The kept usage from `from` up to `until` (unix seconds).
    pub fn usage_between(&self, from: i64, until: i64) -> Result<Vec<crate::usage::Row>> {
        let mut st = self.conn.prepare(
            "SELECT file, minute, provider, model, docket, input, cache_read, cache_write, output, write_1h FROM usage WHERE minute >= ?1 AND minute < ?2 ORDER BY minute, file",
        )?;
        let rows = st.query_map(params![from, until], |r| {
            Ok(crate::usage::Row {
                file: r.get(0)?,
                minute: r.get(1)?,
                provider: r.get(2)?,
                model: r.get(3)?,
                docket: r.get(4)?,
                tokens: [r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?],
                write_1h: r.get(9)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Every key the record knows: `(keyid, name)`.
    pub fn keys(&self) -> Result<Vec<(String, String)>> {
        let mut st = self.conn.prepare("SELECT keyid, name FROM keys ORDER BY added_at")?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

/// Upsert worker-reported usage rows inside an existing SQLite transaction
/// (used by `control::admit` for `EventBody::UsageReported`). Unlike
/// `Store::put_usage`, uses `ON CONFLICT DO UPDATE` without pre-deleting the
/// whole `(file, minute)` so chunked telemetry batches never drop sibling rows.
pub(crate) fn upsert_usage_rows(conn: &Connection, rows: &[crate::usage::Row], worker: &str) -> Result<()> {
    let mut put = conn.prepare(
        "INSERT INTO usage (file, minute, provider, model, docket, input, cache_read, cache_write, output, write_1h, worker)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT (file, minute, provider, model) DO UPDATE SET
           docket = excluded.docket,
           input = excluded.input,
           cache_read = excluded.cache_read,
           cache_write = excluded.cache_write,
           output = excluded.output,
           write_1h = excluded.write_1h,
           worker = excluded.worker",
    )?;
    for r in rows {
        let [i, cr, cw, o] = r.tokens;
        put.execute(params![r.file, r.minute, r.provider, r.model, r.docket, i, cr, cw, o, r.write_1h, worker])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    /// A store whose memory didn't build again at this start (the older
    /// table, no `node`) still takes its node id: memory is rebuilt later.
    #[test]
    fn a_store_with_the_older_memory_table_takes_its_node_id() {
        let mut store = Store::in_memory().unwrap();
        store.conn_for_tests().execute_batch("ALTER TABLE memory DROP COLUMN node; ALTER TABLE memory_entry DROP COLUMN node;").unwrap();
        let s = crate::identity::Settings { node: Some("mbp".into()), prefix: Some("D".into()), serve: Vec::new(), answer: Vec::new(), phone_origin: None };
        let id = crate::identity::resolve(&s, &store.fleet_recorded().unwrap()).unwrap();
        store.record_fleet(&id).unwrap();
        assert_eq!(store.own(), "mbp");
    }

    use super::*;

    /// What the database holds, read past the parsed states.
    fn on_disk(s: &Store) -> Vec<std::sync::Arc<DocketState>> {
        let mut st = s.conn.prepare("SELECT state FROM dockets ORDER BY n DESC, id").unwrap();
        st.query_map([], |r| r.get::<_, String>(0)).unwrap().map(|j| std::sync::Arc::new(serde_json::from_str(&j.unwrap()).unwrap())).collect()
    }

    // ---- batches ----

    /// A small random number source, so a failure names its seed.
    struct Rnd(u64);
    impl Rnd {
        fn n(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }
    }

    /// Records for `dockets` dockets, signed and chained: each docket's
    /// entries in order, of every kind the fold reads.
    fn records(rnd: &mut Rnd, dockets: usize, most: usize) -> Vec<Vec<(Stored, crate::record::Entry)>> {
        use crate::record::entry::Actor;
        use crate::record::{Entry, Envelope, Key};
        use serde_json::json;
        let key = Key::generate("owner");
        (1..=dockets)
            .map(|d| {
                let id = format!("D-{d}");
                let mut prev = chain::GENESIS;
                let n = 1 + rnd.n(most);
                (1..=n)
                    .map(|seq| {
                        let at = format!("2026-12-09T10:{:02}:{:02}.000Z", seq / 60 % 60, seq % 60);
                        let block = format!("b{}", rnd.n(3));
                        let agent = json!({ "app": "claude-code", "host": "local", "block": block, "cwd": "/x" });
                        let status = ["todo", "in_progress", "done"][rnd.n(3)];
                        let e = match (seq, rnd.n(8)) {
                            (1, _) => Entry::new(&id, "open", &at, Actor::new("person", "you")).body(format!("Docket {d}")).data(json!({ "protocol": "agent", "agent": agent })),
                            (_, 0) => Entry::new(&id, "note", &at, Actor::new("person", "you")).body(format!("note {seq}")),
                            (_, 1) => Entry::new(&id, "set", &at, Actor::new("person", "you")).data(json!({ "status": status })),
                            (_, 2) => Entry::new(&id, "intent", &at, Actor::new("person", "you")).body(format!("intent {seq}")),
                            (_, 3) => Entry::new(&id, "claim", &at, Actor::new("hub", "hub@local")).data(json!({ "source": "join", "agent": agent })),
                            (_, 4) => Entry::new(&id, "release", &at, Actor::new("hub", "hub@local")).data(json!({ "block": block })),
                            (_, 5) => Entry::new(&id, "turn", &at, Actor::new("agent", "claude-code@local").with("block", block.as_str())).body(format!("turn {seq}")),
                            (_, 6) => Entry::new(&id, "set", &at, Actor::new("person", "you")).data(json!({ "title": format!("Title {seq}") })),
                            _ => Entry::new(&id, "check", &at, Actor::new("hub", "hub@local")).data(json!({ "name": "test", "ok": rnd.n(2) == 0, "head": "abc" })),
                        };
                        let env = Envelope::sign(&e.to_bytes(), &key).to_string_compact();
                        let eid = chain::entry_id(env.as_bytes());
                        prev = chain::next(&prev, &eid);
                        (Stored { docket: id.clone(), node: "mbp".into(), seq: seq as i64, id: chain::id_string(&eid), chain: hex::encode(&prev), envelope: env }, e)
                    })
                    .collect()
            })
            .collect()
    }

    fn opened(s: &Stored) -> Result<Opened<crate::record::Entry>> {
        let e = s.entry()?;
        Ok(Opened { kind: e.kind.clone(), at: e.at.clone(), keyid: s.keyid().unwrap_or_default(), with: e })
    }

    fn fold_in(s: &Stored, e: &crate::record::Entry, st: &mut Option<DocketState>) -> bool {
        st.get_or_insert_with(|| DocketState::new(&s.docket)).apply(&s.node, s.seq, &s.chain, e);
        true
    }

    /// What one at a time makes of `entries`, in order, up to the first
    /// that doesn't go in.
    fn one_at_a_time(entries: &[Stored]) -> (Store, usize) {
        let mut s = Store::in_memory().unwrap();
        let mut n = 0;
        for x in entries {
            let Ok(o) = opened(x) else { break };
            if s.insert_ordered(x, &o.kind, &o.at, &o.keyid, |x, was| {
                let mut st = was;
                fold_in(x, &o.with, &mut st);
                st
            })
            .is_err()
            {
                break;
            }
            n += 1;
        }
        (s, n)
    }

    fn table(s: &Store, sql: &str) -> Vec<String> {
        let mut st = s.conn.prepare(sql).unwrap();
        st.query_map([], |r| r.get::<_, String>(0)).unwrap().map(Result::unwrap).collect()
    }

    /// Everything a store holds that a batch writes: entries, and states.
    fn contents(s: &Store) -> (Vec<String>, Vec<String>) {
        (
            table(s, "SELECT docket || '#' || seq || ' ' || id || ' ' || chain || ' ' || kind || ' ' || at || ' ' || keyid || ' ' || envelope FROM entries ORDER BY docket, seq"),
            table(s, "SELECT id || ' ' || n || ' ' || state FROM dockets ORDER BY id"),
        )
    }

    /// The feed's docket hints: one change row per
    /// entry taken one at a time, and one per docket for a batch, at its
    /// newest entry, with the bulk flag gone once it commits.
    #[test]
    fn a_batch_writes_one_docket_hint_per_docket() {
        let mut rnd = Rnd(7);
        let recs = records(&mut rnd, 3, 12);
        let all: Vec<Stored> = recs.iter().flatten().map(|(s, _)| s.clone()).collect();
        let hints = |s: &Store| table(s, "SELECT subject || ' ' || revision || ' ' || docket || ' ' || at FROM exec_changes ORDER BY seq");
        let (single, n) = one_at_a_time(&all);
        assert_eq!(n, all.len());
        assert_eq!(hints(&single).len(), all.len(), "one hint per entry, one at a time");
        let mut batched = Store::in_memory().unwrap();
        let b = batched.insert_ordered_batch(None, &all, opened, fold_in).unwrap();
        assert!(b.stopped.is_none());
        let newest = table(
            &batched,
            "SELECT 'docket:' || docket || ' ' || journal || ' ' || docket || ' ' || at FROM entries e WHERE seq = (SELECT MAX(seq) FROM entries WHERE docket = e.docket) ORDER BY docket",
        );
        assert_eq!(hints(&batched), newest, "one hint per docket, at its newest entry");
        assert_eq!(batched.meta_get(crate::control::store::META_CHANGES_BULK).unwrap(), None, "the flag never outlives the batch");
        // A later entry, one at a time, is a hint of its own again.
        let next = records(&mut Rnd(8), 1, 1).remove(0).remove(0).0;
        let next = Stored { docket: "D-9".into(), ..next };
        let _ = batched.insert_ordered(&next, "open", "2026-12-09T11:00:00.000Z", "k", |_, was| was);
        assert_eq!(hints(&batched).len(), recs.len() + 1);
    }

    /// `Store::changed` is notified after a commit that wrote a change row,
    /// so the feed's long poll, armed before it reads, wakes; never for a
    /// write that rolled back, nor for a commit that wrote none (the long
    /// poll doesn't wake for nothing).
    #[tokio::test]
    async fn a_commit_notifies_changed_when_it_wrote_a_change() {
        let mut s = Store::in_memory().unwrap();
        let changed = s.changed();
        let armed = changed.notified();
        tokio::pin!(armed);
        armed.as_mut().enable();
        let failed: Result<()> = s.write(|tx| {
            tx.conn().execute("INSERT INTO exec_pools (name, generation, created_at, updated_at) VALUES ('mac', 1, 'x', 'x')", [])?;
            bail!("rolled back")
        });
        assert!(failed.is_err());
        assert!(tokio::time::timeout(std::time::Duration::from_millis(50), armed.as_mut()).await.is_err(), "nothing committed");
        s.write(|tx| Ok(tx.conn().execute("INSERT INTO meta (k, v) VALUES ('x', '1')", []).map(drop)?)).unwrap();
        assert!(tokio::time::timeout(std::time::Duration::from_millis(50), armed.as_mut()).await.is_err(), "a commit with no change row");
        s.write(|tx| Ok(tx.conn().execute("INSERT INTO exec_pools (name, generation, created_at, updated_at) VALUES ('mac', 1, 'x', 'x')", []).map(drop)?)).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), armed).await.expect("notified after the commit that wrote one");
    }

    /// The same entries give the same store, through a batch or one at a
    /// time: over many random interleavings of the dockets (each docket's
    /// own order is its record's), and batches of every size.
    #[test]
    fn a_batch_folds_to_what_one_at_a_time_does_in_any_order() {
        for seed in 1..=60u64 {
            let mut rnd = Rnd(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
            let dockets = 1 + rnd.n(6);
            let recs = records(&mut rnd, dockets, 40);
            let in_order: Vec<Stored> = recs.iter().flatten().map(|(s, _)| s.clone()).collect();
            let (single, n) = one_at_a_time(&in_order);
            assert_eq!(n, in_order.len());
            // A random interleaving: the next entry of a random docket.
            let mut at = vec![0; recs.len()];
            let mut mixed = Vec::new();
            while mixed.len() < in_order.len() {
                let d = rnd.n(recs.len());
                if at[d] < recs[d].len() {
                    mixed.push(recs[d][at[d]].0.clone());
                    at[d] += 1;
                }
            }
            let mut batched = Store::in_memory().unwrap();
            let _ = batched.states().unwrap(); // its parsed states kept in step too
            let mut i = 0;
            while i < mixed.len() {
                let size = 1 + rnd.n(BATCH_MAX.min(70));
                let page = &mixed[i..(i + size).min(mixed.len())];
                let b = batched.insert_ordered_batch(None, page, opened, fold_in).unwrap();
                assert!(b.stopped.is_none(), "seed {seed}: {:?}", b.stopped);
                assert_eq!(b.taken.len(), page.len());
                i += size;
            }
            assert_eq!(contents(&batched), contents(&single), "seed {seed}");
            let kept: Vec<DocketState> = batched.states().unwrap().iter().map(|s| (**s).clone()).collect();
            let disk: Vec<DocketState> = on_disk(&batched).iter().map(|s| (**s).clone()).collect();
            assert_eq!(kept, disk, "seed {seed}: the parsed states are what's written");
        }
    }

    /// A bad entry in the middle of a batch: the ones before it are in,
    /// it and those after aren't, as one at a time; the batch says why, and
    /// the record goes on from there once the right entry comes.
    #[test]
    fn a_batch_stops_at_a_bad_entry_keeping_the_ones_before_it() {
        let mut rnd = Rnd(7);
        let recs = records(&mut rnd, 3, 30);
        let all: Vec<Stored> = recs.iter().flatten().map(|(s, _)| s.clone()).collect();
        let k = all.len() / 2;
        type Spoil = Box<dyn Fn(&mut Stored)>;
        let breaks: Vec<(&str, Spoil, &str)> = vec![
            ("a gap", Box::new(|s| s.seq += 1), "doesn't follow"),
            ("an entry again", Box::new(|s| s.seq -= 1), "doesn't follow"),
            ("changed bytes", Box::new(|s| s.envelope = s.envelope.replacen('{', "{ ", 1)), "don't match its id"),
            ("another chain", Box::new(|s| s.chain = "00".repeat(32)), "the history changed"),
            ("a chain that isn't hex", Box::new(|s| s.chain = "zz".into()), "the history changed"),
        ];
        for (what, spoil, says) in &breaks {
            let mut bad = all.clone();
            // Not the first of its docket (a gap there reads otherwise).
            let k = (k..all.len()).find(|&i| all[i].seq > 2).unwrap();
            spoil(&mut bad[k]);
            let (single, n) = one_at_a_time(&bad);
            assert_eq!(n, k, "{what}: one at a time stops there too");
            // The bad entry first in its batch, in the middle, and last.
            for (place, from, to) in [("first", k, k + 5), ("in the middle", k - 9, k + 5), ("last", k - 9, k + 1)] {
                let mut s = Store::in_memory().unwrap();
                if from > 0 {
                    let b = s.insert_ordered_batch(None, &bad[..from], opened, fold_in).unwrap();
                    assert!(b.stopped.is_none());
                }
                let b = s.insert_ordered_batch(None, &bad[from..to], opened, fold_in).unwrap();
                assert_eq!(b.stopped_at(), Some(k - from), "{what}, {place}: it names the entry");
                assert_eq!(b.taken.len(), k - from, "{what}, {place}");
                let why = format!("{:#}", b.stopped.expect("it says why"));
                assert!(why.contains(says), "{what}, {place}: {why}");
                assert!(why.starts_with(&format!("{} #{}", bad[k].docket, bad[k].seq)), "{what}, {place}: {why}");
                assert_eq!(contents(&s), contents(&single), "{what}, {place}: what's in is what one at a time took");
                // The right entries now: it goes on.
                let b = s.insert_ordered_batch(None, &all[k..], opened, fold_in).unwrap();
                assert!(b.stopped.is_none());
                assert_eq!(contents(&s), contents(&one_at_a_time(&all).0), "{what}, {place}: and ends where the record does");
            }
        }
        // The caller's check refuses one (a signature, a rule): the same.
        let mut s = Store::in_memory().unwrap();
        let b = s.insert_ordered_batch(None, &all, |x| if x.id == all[k].id { Err(anyhow!("not signed by a key it knows")) } else { opened(x) }, fold_in).unwrap();
        assert_eq!(b.stopped_at(), Some(k));
        assert_eq!(format!("{:#}", b.stopped.unwrap()), "not signed by a key it knows");
        assert_eq!(contents(&s), contents(&one_at_a_time(&all[..k]).0));
        // More than a batch holds is refused whole.
        let many: Vec<Stored> = std::iter::repeat_n(all[0].clone(), BATCH_MAX + 1).collect();
        assert!(Store::in_memory().unwrap().insert_ordered_batch(None, &many, opened, fold_in).is_err());
    }

    /// A batch that fails partway (the database refuses a write, or the
    /// hub panics mid-batch) leaves nothing of itself: not the entries
    /// before the failure, nor any state, kept or parsed.
    #[test]
    fn a_batch_that_crashes_partway_leaves_nothing() {
        let mut rnd = Rnd(11);
        let recs = records(&mut rnd, 2, 30);
        let all: Vec<Stored> = recs.iter().flatten().map(|(s, _)| s.clone()).collect();
        let half = all.len() / 2;
        let mut s = Store::in_memory().unwrap();
        s.insert_ordered_batch(None, &all[..3], opened, fold_in).unwrap();
        let _ = s.states().unwrap();
        let before = contents(&s);
        let parsed: Vec<DocketState> = s.states().unwrap().iter().map(|x| (**x).clone()).collect();

        // A panic in the middle (in the fold): nothing kept.
        let mut n = 0;
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            s.insert_ordered_batch(None, &all[3..], opened, |x, e, st| {
                n += 1;
                assert!(n < half, "the hub went away");
                fold_in(x, e, st)
            })
        }));
        assert!(r.is_err());
        assert_eq!(contents(&s), before);
        assert_eq!(s.states().unwrap().iter().map(|x| (**x).clone()).collect::<Vec<_>>(), parsed);

        // The database refuses one write in the middle: an error, nothing kept.
        let id = &all[half].id;
        s.conn.execute_batch(&format!("CREATE TRIGGER refuse BEFORE INSERT ON entries WHEN NEW.id = '{id}' BEGIN SELECT RAISE(ABORT, 'disk full'); END")).unwrap();
        let err = s.insert_ordered_batch(None, &all[3..], opened, fold_in).err().expect("a failed write fails the batch");
        assert!(format!("{err:#}").contains("disk full"), "{err:#}");
        assert_eq!(contents(&s), before);
        assert_eq!(s.states().unwrap().iter().map(|x| (**x).clone()).collect::<Vec<_>>(), parsed);
        s.conn.execute_batch("DROP TRIGGER refuse").unwrap();
        assert!(s.insert_ordered_batch(None, &all[3..], opened, fold_in).unwrap().stopped.is_none());
        assert_eq!(contents(&s), contents(&one_at_a_time(&all).0));

        // `Store::write`: several appends and rows
        // of a caller's own commit all or nothing.
        let mut w = Store::in_memory().unwrap();
        let _ = w.states().unwrap();
        let mine = |tx: &mut Tx<'_>, x: &Stored| {
            let o = opened(x).unwrap();
            tx.append_folded(&x.docket, &x.envelope, &o.kind, &o.at, &o.keyid, |s, was| {
                let mut st = was;
                fold_in(s, &o.with, &mut st);
                st
            })
        };
        let firsts: Vec<&Stored> = recs.iter().map(|d| &d[0].0).collect();
        w.write(|tx| firsts.iter().try_for_each(|x| mine(tx, x).map(|_| ()))).unwrap();
        let before = contents(&w);
        let parsed: Vec<DocketState> = w.states().unwrap().iter().map(|x| (**x).clone()).collect();
        let seconds: Vec<&Stored> = recs.iter().filter_map(|d| d.get(1).map(|x| &x.0)).collect();
        assert!(seconds.len() == 2, "both dockets have a second entry");
        // A panic after one append (in the fold of the next): nothing kept.
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            w.write(|tx| {
                mine(tx, seconds[0])?;
                tx.conn().execute("INSERT INTO meta (k, v) VALUES ('mine', 'x')", [])?;
                let o = opened(seconds[1]).unwrap();
                tx.append_folded(&seconds[1].docket, &seconds[1].envelope, &o.kind, &o.at, &o.keyid, |_, _| panic!("the hub went away"))
            })
        }));
        assert!(r.is_err());
        assert_eq!(contents(&w), before);
        assert_eq!(w.meta_get("mine").unwrap(), None);
        assert_eq!(w.states().unwrap().iter().map(|x| (**x).clone()).collect::<Vec<_>>(), parsed);
        // An error from the caller after both appends: nothing kept.
        let err = w
            .write(|tx| -> Result<()> {
                mine(tx, seconds[0])?;
                mine(tx, seconds[1])?;
                // The state it reads is what it wrote so far.
                assert_eq!(tx.state(&seconds[1].docket)?.unwrap().entries, 2);
                anyhow::bail!("refused after the fact")
            })
            .unwrap_err();
        assert!(err.to_string().contains("refused after the fact"));
        assert_eq!(contents(&w), before);
        assert_eq!(w.states().unwrap().iter().map(|x| (**x).clone()).collect::<Vec<_>>(), parsed);
        // The database refuses the second: nothing kept.
        w.conn.execute_batch(&format!("CREATE TRIGGER refuse BEFORE INSERT ON entries WHEN NEW.id = '{}' BEGIN SELECT RAISE(ABORT, 'disk full'); END", seconds[1].id)).unwrap();
        let err = w.write(|tx| seconds.iter().try_for_each(|x| mine(tx, x).map(|_| ()))).unwrap_err();
        assert!(format!("{err:#}").contains("disk full"), "{err:#}");
        assert_eq!(contents(&w), before);
        w.conn.execute_batch("DROP TRIGGER refuse").unwrap();
        // It commits: both, and the parsed states have them.
        w.write(|tx| seconds.iter().try_for_each(|x| mine(tx, x).map(|_| ()))).unwrap();
        assert_eq!(w.states().unwrap().iter().map(|x| x.entries).sum::<i64>(), 4);
        assert_eq!(on_disk(&w).iter().map(|x| (**x).clone()).collect::<Vec<_>>(), w.states().unwrap().iter().map(|x| (**x).clone()).collect::<Vec<_>>());
    }

    /// A part of a write that fails is undone, its folded state with it,
    /// and the rest of the write commits (`Tx::savepoint`).
    #[test]
    fn a_failed_part_of_a_write_is_undone_and_the_rest_commits() {
        let mut rnd = Rnd(11);
        let recs = records(&mut rnd, 2, 30);
        assert!(recs[0].len() >= 2, "D-1 has a second entry");
        let mut s = Store::in_memory().unwrap();
        let _ = s.states().unwrap();
        let mine = |tx: &mut Tx<'_>, x: &Stored| {
            let o = opened(x).unwrap();
            tx.append_folded(&x.docket, &x.envelope, &o.kind, &o.at, &o.keyid, |s, was| {
                let mut st = was;
                fold_in(s, &o.with, &mut st);
                st
            })
        };
        s.write(|tx| {
            mine(tx, &recs[0][0].0)?;
            let part = tx.savepoint(|tx| -> Result<()> {
                mine(tx, &recs[1][0].0)?;
                tx.conn().execute("INSERT INTO meta (k, v) VALUES ('part', '1')", [])?;
                anyhow::bail!("refused")
            });
            assert!(part.is_err());
            assert!(tx.state(&recs[1][0].0.docket)?.is_none(), "undone inside the write");
            tx.savepoint(|tx| mine(tx, &recs[0][1].0).map(|_| ()))
        })
        .unwrap();
        assert_eq!(table(&s, "SELECT docket || '#' || seq FROM entries ORDER BY docket, seq"), ["D-1#1", "D-1#2"]);
        assert_eq!(s.meta_get("part").unwrap(), None);
        assert_eq!(
            on_disk(&s).iter().map(|x| (**x).clone()).collect::<Vec<_>>(),
            s.states().unwrap().iter().map(|x| (**x).clone()).collect::<Vec<_>>(),
            "no parsed state of the undone part"
        );
    }

    /// Two entries in one commit replicate as two appends do: each gets
    /// its own journal number, in order, on this node's strand, and a
    /// peer's cursor reads both, then nothing more.
    #[test]
    fn two_entries_in_one_commit_reach_a_peer_in_order() {
        let mut rnd = Rnd(31);
        let recs = records(&mut rnd, 2, 4);
        let mut s = mbp();
        let one = |tx: &mut Tx<'_>, x: &Stored| {
            let o = opened(x).unwrap();
            tx.append_folded(&x.docket, &x.envelope, &o.kind, &o.at, &o.keyid, |_, _| None)
        };
        s.write(|tx| one(tx, &recs[0][0].0).map(|_| ())).unwrap();
        let (seen, cursor) = crate::fleet::store::changes(s.conn(), "mbp", 0, 100, |_| true).unwrap();
        assert_eq!(seen.len(), 1);
        let (a, b) = s.write(|tx| Ok((one(tx, &recs[1][0].0)?, one(tx, &recs[0][1].0)?))).unwrap();
        assert_eq!((a.node.as_str(), b.node.as_str()), ("mbp", "mbp"));
        let (next, end) = crate::fleet::store::changes(s.conn(), "mbp", cursor, 100, |_| true).unwrap();
        assert_eq!(next.iter().map(|w| (w.docket.as_str(), w.seq, w.journal)).collect::<Vec<_>>(), [("D-2", 1, 2), ("D-1", 2, 3)]);
        assert_eq!(next.iter().map(|w| w.envelope.clone()).collect::<Vec<_>>(), [recs[1][0].0.envelope.clone(), recs[0][1].0.envelope.clone()]);
        let (none, _) = crate::fleet::store::changes(s.conn(), "mbp", end, 100, |_| true).unwrap();
        assert!(none.is_empty());
        assert_eq!(crate::fleet::store::journal_head(s.conn()).unwrap(), 3);
    }

    /// The pen's rule holds inside a write as it does for one append: the
    /// refused append fails the write, and what came before it in the same
    /// transaction is gone too.
    #[test]
    fn the_pen_still_refuses_inside_a_write() {
        let d = penned("D-1", &[("mbp", "open", None), ("mbp", "pen", Some("studio")), ("mbp", "note", None)]);
        let mut s = mbp();
        let mut rnd = Rnd(5);
        let other = records(&mut rnd, 2, 2);
        let mine = |tx: &mut Tx<'_>, x: &Stored| {
            let kind = x.entry().unwrap().kind;
            tx.append_folded(&x.docket, &x.envelope, &kind, "2026-12-10T00:00:00.000Z", "k", |_, _| None)
        };
        s.write(|tx| {
            mine(tx, &d[0])?;
            mine(tx, &d[1])
        })
        .unwrap();
        let before = contents(&s);
        let e = s
            .write(|tx| {
                mine(tx, &other[1][0].0)?;
                mine(tx, &d[2])
            })
            .unwrap_err();
        assert!(e.to_string().contains("D-1's pen is studio's"), "{e}");
        assert_eq!(contents(&s), before, "the first append went with it");
        // Under the database's own rule too (the trigger, for an older build).
        let e = s
            .write(|tx| {
                tx.conn().execute("INSERT INTO entries (docket, node, seq, id, chain, kind, at, keyid, envelope) VALUES ('D-1', 'mbp', 3, 'x', 'y', 'note', 'z', 'k', 'e')", [])?;
                Ok(())
            })
            .unwrap_err();
        assert!(format!("{e:#}").contains("pen is another Mac's"), "{e:#}");
        assert_eq!(contents(&s), before);
    }

    /// Another writer appending while a batch runs (another connection to
    /// the same database; in the hub, the lock keeps them apart): it waits
    /// for the batch, or the batch finds it and stops: never a record with
    /// two entries in one place, or a chain that breaks.
    #[test]
    fn an_append_during_a_batch_never_breaks_the_record() {
        let dir = std::env::temp_dir().join(format!("wh-store-batch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("wheelhouse.db");
        let mut rnd = Rnd(13);
        let recs = records(&mut rnd, 2, 40);
        let all: Vec<Stored> = recs.iter().flatten().map(|(s, _)| s.clone()).collect();
        let d1: Vec<Stored> = all.iter().filter(|s| s.docket == "D-1").cloned().collect();
        let mut a = Store::open(&path).unwrap();
        let mut b = Store::open(&path).unwrap();
        b.conn.busy_timeout(std::time::Duration::from_millis(50)).unwrap();
        a.insert_ordered_batch(None, &d1[..2], opened, fold_in).unwrap();

        // Mid-batch, the other writer tries D-1's next entry: it can't get in.
        let next = d1[2].clone();
        let mut tried = None;
        let got = a
            .insert_ordered_batch(None, &d1[2..], opened, |x, e, st| {
                if tried.is_none() {
                    tried = Some(b.append_folded("D-1", &next.envelope, "note", "now", "k", |_, _| None).map(|_| ()));
                }
                fold_in(x, e, st)
            })
            .unwrap();
        assert!(tried.unwrap().is_err(), "the other writer waits on the batch, and gives up");
        assert!(got.stopped.is_none());
        // After the batch, its append lands after the batch's entries.
        let late = b.append_folded("D-1", "{\"late\":1}", "note", "now", "k", |_, _| None).unwrap();
        assert_eq!(late.seq, d1.len() as i64 + 1);

        // A writer that got in first: the batch finds the place taken, and stops there.
        let d2: Vec<Stored> = all.iter().filter(|s| s.docket == "D-2").cloned().collect();
        a.insert_ordered_batch(None, &d2[..1], opened, fold_in).unwrap();
        b.append_folded("D-2", "{\"first\":1}", "note", "now", "k", |_, _| None).unwrap();
        let got = a.insert_ordered_batch(None, &d2[1..], opened, fold_in).unwrap();
        assert!(got.taken.is_empty());
        let why = format!("{:#}", got.stopped.unwrap());
        assert!(why.contains("D-2 #2 doesn't follow #2"), "{why}");
        for d in ["D-1", "D-2"] {
            let r = crate::record::verify::verify(d, &a.entries(d).unwrap(), |_| true);
            assert!(r.problems.iter().all(|p| !p.contains("chain") && !p.contains("order")), "{d}: {:?}", r.problems);
        }
        drop((a, b));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What `review_parsed` keeps is what parsing the table again gives,
    /// after every kind of write there is.
    #[test]
    fn the_parsed_review_prs_stay_what_the_table_holds() {
        use crate::review::pr::Pr;
        let mut s = Store::in_memory().unwrap();
        let fresh = |s: &Store| -> Vec<(String, Option<String>, Option<Pr>)> {
            s.review_prs().unwrap().into_iter().map(|(k, d, body)| (k, d, serde_json::from_str::<Pr>(&body).ok())).collect()
        };
        let kept = |s: &Store| -> Vec<(String, Option<String>, Option<Pr>)> {
            s.review_parsed().unwrap().into_iter().map(|r| (r.key, r.docket, r.pr.ok().map(|p| (*p).clone()))).collect()
        };
        let pr = |repo: &str, n: i64, state: &str| -> String {
            serde_json::to_string(&Pr { repo: repo.into(), pr: n, state: state.into(), title: Some(format!("PR {n}")), ..Default::default() }).unwrap()
        };
        assert!(kept(&s).is_empty(), "none yet, and now they're kept");
        let check = |s: &mut Store, what: &str, write: &dyn Fn(&mut Store)| {
            write(s);
            assert_eq!(kept(s), fresh(s), "after {what}");
        };
        check(&mut s, "a new PR", &|s| s.put_review_pr("o/api#7", "o/api", 7, None, &pr("o/api", 7, "open")).unwrap());
        check(&mut s, "one before it", &|s| s.put_review_pr("o/api#2", "o/api", 2, Some("D-2"), &pr("o/api", 2, "open")).unwrap());
        check(&mut s, "another repo's", &|s| s.put_review_pr("a/web#9", "a/web", 9, None, &pr("a/web", 9, "open")).unwrap());
        check(&mut s, "an update", &|s| s.put_review_pr("o/api#7", "o/api", 7, None, &pr("o/api", 7, "reviewing")).unwrap());
        check(&mut s, "its docket", &|s| s.put_review_pr("o/api#7", "o/api", 7, Some("D-7"), &pr("o/api", 7, "reviewing")).unwrap());
        check(&mut s, "no docket given (it keeps its own)", &|s| s.put_review_pr("o/api#7", "o/api", 7, None, &pr("o/api", 7, "merged")).unwrap());
        assert_eq!(kept(&s)[2].1.as_deref(), Some("D-7"));
        check(&mut s, "dismissed", &|s| s.put_review_pr("o/api#2", "o/api", 2, None, &pr("o/api", 2, "closed")).unwrap());
        check(&mut s, "a body that doesn't read", &|s| s.put_review_pr("a/web#9", "a/web", 9, None, "{not json").unwrap());
        assert!(
            crate::review::all(&{
                let mut c = crate::hub::test_core();
                c.store.put_review_pr("a/web#9", "a/web", 9, None, "{not json").unwrap();
                c
            })
            .is_err(),
            "one that doesn't read fails the read, as before"
        );
        check(&mut s, "read again", &|s| s.put_review_pr("a/web#9", "a/web", 9, None, &pr("a/web", 9, "cleaned")).unwrap());
        check(&mut s, "the same key under another number (its place stays)", &|s| s.put_review_pr("a/web#9", "a/web", 1, None, &pr("a/web", 9, "open")).unwrap());
        check(&mut s, "deleted around the store", &|s| {
            s.conn_for_tests().execute("DELETE FROM review_prs WHERE key = 'o/api#2'", []).unwrap();
        });
        assert_eq!(kept(&s).len(), 2);
        // A failed write changes nothing kept.
        let before = kept(&s);
        s.conn_for_tests().execute_batch("CREATE TRIGGER no BEFORE UPDATE ON review_prs BEGIN SELECT RAISE(ABORT, 'refused'); END").unwrap();
        let _ = s.review_parsed().unwrap();
        assert!(s.put_review_pr("o/api#7", "o/api", 7, None, &pr("o/api", 7, "open")).is_err());
        assert_eq!(kept(&s), before);
        assert_eq!(kept(&s), fresh(&s));
    }

    // ---- strands ----

    #[test]
    fn a_stores_own_dockets_are_those_it_opened() {
        let dir = scratch("own");
        let s = Store::open(&dir.0.join("wheelhouse.db")).unwrap();
        // D-1 its own; S-6 the studio's, which this store (local) wrote #3
        // and #4 of while it held S-6's pen.
        s.conn
            .execute_batch(
                "INSERT INTO entries (docket, node, seq, id, chain, kind, at, keyid, envelope, pen) VALUES
                 ('D-1', 'local', 1, 'sha256:1', '00', 'open', '2026-12-10T00:00:00.000Z', 'k', '{}', NULL),
                 ('S-6', 'studio', 1, 'sha256:2', '00', 'open', '2026-12-10T00:00:00.000Z', 'k', '{}', NULL),
                 ('S-6', 'studio', 2, 'sha256:5', '00', 'pen', '2026-12-10T00:00:00.000Z', 'k', '{}', 'local'),
                 ('S-6', 'local', 3, 'sha256:3', '00', 'note', '2026-12-10T00:00:00.000Z', 'k', '{}', NULL),
                 ('S-6', 'local', 4, 'sha256:4', '00', 'note', '2026-12-10T00:00:00.000Z', 'k', '{}', NULL);",
            )
            .unwrap();
        let r = s.fleet_recorded().unwrap();
        assert_eq!(r.prefixes.into_iter().collect::<Vec<_>>(), [("D".to_string(), 1)]);
    }

    #[test]
    fn a_docket_two_macs_wrote_reads_in_seq_order() {
        let dir = scratch("order");
        let s = Store::open(&dir.0.join("wheelhouse.db")).unwrap();
        // S-6's #3 written by another Mac than #1, #2 and #4, under the pen
        // passed to it and back: read in seq order, never by who wrote it.
        s.conn
            .execute_batch(
                "INSERT INTO entries (docket, node, seq, id, chain, kind, at, keyid, envelope, pen) VALUES
                 ('S-6', 'studio', 1, 'sha256:1', '00', 'open', '2026-12-10T00:00:00.000Z', 'k', '{}', NULL),
                 ('S-6', 'studio', 2, 'sha256:2', '00', 'pen', '2026-12-10T00:00:01.000Z', 'k', '{}', 'mbp'),
                 ('S-6', 'mbp', 3, 'sha256:3', '00', 'pen', '2026-12-10T00:00:02.000Z', 'k', '{}', 'studio'),
                 ('S-6', 'studio', 4, 'sha256:4', '00', 'note', '2026-12-10T00:00:03.000Z', 'k', '{}', NULL);",
            )
            .unwrap();
        let seqs = |v: Vec<Stored>| v.into_iter().map(|s| s.seq).collect::<Vec<_>>();
        assert_eq!(seqs(s.entries("S-6").unwrap()), [1, 2, 3, 4]);
        assert_eq!(seqs(s.entries_after("S-6", 1, 2).unwrap()), [2, 3]);
    }

    /// A folder of its own for a test's store, gone after.
    fn scratch(name: &str) -> crate::hub::TestDir {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("wh-test-store-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        crate::hub::TestDir(d)
    }

    /// A store as a build from before strands made it, its entries keyed
    /// (docket, seq), holding `entries` in the order given.
    fn store_before_strands(path: &Path, node: Option<&str>, entries: &[&Stored]) {
        let c = Connection::open(path).unwrap();
        c.execute_batch(
            "CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
             CREATE TABLE entries (docket TEXT NOT NULL, seq INTEGER NOT NULL, id TEXT NOT NULL, chain TEXT NOT NULL, kind TEXT NOT NULL,
               at TEXT NOT NULL, keyid TEXT NOT NULL, envelope TEXT NOT NULL, PRIMARY KEY (docket, seq));",
        )
        .unwrap();
        if let Some(n) = node {
            c.execute("INSERT INTO meta (k, v) VALUES ('fleet_node', ?1), ('fleet_prefix', 'D')", [n]).unwrap();
        }
        for x in entries {
            let o = opened(x).unwrap();
            c.execute(
                "INSERT INTO entries (docket, seq, id, chain, kind, at, keyid, envelope) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![x.docket, x.seq, x.id, x.chain, o.kind, o.at, o.keyid, x.envelope],
            )
            .unwrap();
        }
    }

    /// Dockets' entries, interleaved as a hub writes them: each docket's in
    /// its own order, the dockets mixed.
    fn interleaved(rnd: &mut Rnd, recs: &[Vec<(Stored, crate::record::Entry)>]) -> Vec<Stored> {
        let mut next = vec![0usize; recs.len()];
        let mut out = Vec::new();
        while next.iter().zip(recs).any(|(n, r)| *n < r.len()) {
            let open: Vec<usize> = (0..recs.len()).filter(|&d| next[d] < recs[d].len()).collect();
            let d = open[rnd.n(open.len())];
            out.push(recs[d][next[d]].0.clone());
            next[d] += 1;
        }
        out
    }

    /// The live store's migration, in small: every entry keeps every byte,
    /// its seq, id and chain; goes on this node's strand; and is numbered
    /// in the order it was stored. A copy of the store from before is kept
    /// beside it, once. Opening it again changes nothing.
    #[test]
    fn a_store_from_before_strands_keeps_every_byte() {
        let mut rnd = Rnd(0x005e_ed0f_5742_a4d5);
        let recs = records(&mut rnd, 9, 40);
        let order = interleaved(&mut rnd, &recs);
        let dir = scratch("strands");
        let path = dir.join("wheelhouse.db");
        store_before_strands(&path, Some("mbp"), &order.iter().collect::<Vec<_>>());
        let before: Vec<String> = {
            let c = Connection::open(&path).unwrap();
            let mut st = c
                .prepare(
                    "SELECT docket || '#' || seq || ' ' || id || ' ' || chain || ' ' || kind || ' ' || at || ' ' || keyid || ' ' || envelope FROM entries ORDER BY docket, seq",
                )
                .unwrap();
            st.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
        };
        let s = Store::open(&path).unwrap();
        assert_eq!(s.own(), "mbp");
        assert_eq!(contents(&s).0, before, "every byte, seq, id and chain kept");
        assert_eq!(table(&s, "SELECT DISTINCT node FROM entries"), ["mbp"]);
        // Numbered 1..n in the order they were stored.
        let journal = table(&s, "SELECT docket || '#' || seq FROM entries ORDER BY journal");
        assert_eq!(journal, order.iter().map(|x| format!("{}#{}", x.docket, x.seq)).collect::<Vec<_>>());
        assert_eq!(
            table(&s, "SELECT CAST(MIN(journal) AS TEXT) || '-' || CAST(MAX(journal) AS TEXT) || ' ' || CAST(COUNT(DISTINCT journal) AS TEXT) FROM entries"),
            [format!("1-{n} {n}", n = order.len())]
        );
        assert_eq!(s.meta_get("journal_id").unwrap().map(|v| v.len()), Some(32));
        // Each docket still verifies, to the head it had.
        for r in &recs {
            let id = &r[0].0.docket;
            let keys: std::collections::BTreeSet<String> = r.iter().filter_map(|(x, _)| x.keyid()).collect();
            let rep = crate::record::verify::verify(id, &s.entries(id).unwrap(), |k| keys.contains(k));
            assert!(rep.ok, "{id}: {:?}", rep.problems);
            assert_eq!(rep.head.as_deref(), Some(r.last().unwrap().0.chain.as_str()));
        }
        // The copy from before: the old layout, every entry.
        let copy = path.with_extension("db.pre-strands");
        let c = Connection::open(&copy).unwrap();
        let n: i64 = c.query_row("SELECT COUNT(*) FROM entries", [], |r| r.get(0)).unwrap();
        assert_eq!(n as usize, order.len());
        assert!(c.prepare("SELECT node FROM entries").is_err(), "the copy is the store as it was");
        let id_before = s.meta_get("journal_id").unwrap();
        drop(s);
        let copied_at = std::fs::metadata(&copy).unwrap().modified().unwrap();
        // Again: nothing moves, nothing's copied again.
        let s = Store::open(&path).unwrap();
        assert_eq!(table(&s, "SELECT docket || '#' || seq FROM entries ORDER BY journal"), journal);
        assert_eq!(s.meta_get("journal_id").unwrap(), id_before);
        assert_eq!(std::fs::metadata(&copy).unwrap().modified().unwrap(), copied_at);
    }

    /// A store whose entries were stored out of order fails the strands
    /// check: the hub says why, and the store is exactly as it was, so a
    /// build from before strands runs on it. Opening again fails again, the
    /// same way, and changes nothing either.
    #[test]
    fn a_failed_strands_migration_leaves_the_store_as_it_was() {
        let mut rnd = Rnd(0x0bad_0de5_7a4d);
        let recs = records(&mut rnd, 3, 6);
        let mut order = interleaved(&mut rnd, &recs);
        // One docket's #2 stored before its #1.
        let first = order.iter().position(|x| x.seq == 1).unwrap();
        let second = order.iter().position(|x| x.seq == 2 && x.docket == order[first].docket).unwrap();
        let moved = order.remove(second);
        order.insert(first, moved);
        let dir = scratch("strands-fail");
        let path = dir.join("wheelhouse.db");
        store_before_strands(&path, Some("mbp"), &order.iter().collect::<Vec<_>>());
        let dump = |p: &Path| -> Vec<String> {
            let c = Connection::open(p).unwrap();
            let mut st = c.prepare("SELECT rowid || ' ' || docket || '#' || seq || ' ' || id || ' ' || chain || ' ' || envelope FROM entries ORDER BY rowid").unwrap();
            st.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
        };
        let before = dump(&path);
        for _ in 0..2 {
            let e = Store::open(&path).err().expect("a store out of order opened");
            let f = e.downcast_ref::<StrandsFailed>().expect("a StrandsFailed");
            assert!(f.0.contains("1 entry was stored before the one it follows"), "{f}");
            assert_eq!(dump(&path), before, "the store changed");
            let c = Connection::open(&path).unwrap();
            assert!(c.prepare("SELECT node FROM entries").is_err(), "entries has strands");
            assert!(c.prepare("SELECT * FROM entries_strands").is_err(), "a half-made table left");
            let journal: Option<String> = c.query_row("SELECT v FROM meta WHERE k = 'journal_id'", [], |r| r.get(0)).optional().unwrap();
            assert_eq!(journal, None);
        }
        assert!(path.with_extension("db.pre-strands").exists(), "the copy from before is kept");
    }

    /// A store from before the hub had a node id migrates as `local`; the
    /// first start under a node id moves those entries to its strand.
    #[test]
    fn a_hub_taking_its_node_id_moves_its_local_entries_to_its_strand() {
        let mut rnd = Rnd(7);
        let recs = records(&mut rnd, 3, 6);
        let dir = scratch("local");
        let path = dir.join("wheelhouse.db");
        store_before_strands(&path, None, &recs.iter().flatten().map(|(x, _)| x).collect::<Vec<_>>());
        let mut s = Store::open(&path).unwrap();
        assert_eq!((s.own(), table(&s, "SELECT DISTINCT node FROM entries")), ("local", vec!["local".to_string()]));
        let mbp = crate::identity::Identity::new("mbp", "D").unwrap();
        assert!(s.record_fleet(&mbp).unwrap(), "its entries moved");
        assert_eq!((s.own(), table(&s, "SELECT DISTINCT node FROM entries")), ("mbp", vec!["mbp".to_string()]));
        assert!(!s.record_fleet(&mbp).unwrap(), "once");
        // A hub with no node id keeps `local`.
        assert!(!Store::in_memory().unwrap().record_fleet(&crate::identity::Identity::default()).unwrap());
    }

    /// After a rollback, a build from before strands appends as it always
    /// did (no node, no journal number): its entry lands on this node's
    /// strand with the next journal number, and one that would take a
    /// place already held is refused.
    #[test]
    fn an_older_build_appending_after_a_rollback_stays_on_this_nodes_strand() {
        let mut rnd = Rnd(11);
        let recs = records(&mut rnd, 2, 5);
        let dir = scratch("rollback");
        let path = dir.join("wheelhouse.db");
        let all: Vec<&Stored> = recs.iter().flatten().map(|(x, _)| x).collect();
        let (first, last) = all.split_at(all.len() - 1);
        store_before_strands(&path, Some("mbp"), first);
        drop(Store::open(&path).unwrap());
        // The older build's insert, word for word.
        let c = Connection::open(&path).unwrap();
        let x = last[0];
        let o = opened(x).unwrap();
        let old_insert = "INSERT INTO entries (docket, seq, id, chain, kind, at, keyid, envelope) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)";
        c.execute(old_insert, params![x.docket, x.seq, x.id, x.chain, o.kind, o.at, o.keyid, x.envelope]).unwrap();
        let (node, journal): (String, i64) =
            c.query_row("SELECT node, journal FROM entries WHERE docket = ?1 AND seq = ?2", params![x.docket, x.seq], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((node.as_str(), journal), ("mbp", all.len() as i64));
        let again = c.execute(old_insert, params![x.docket, x.seq, x.id, x.chain, o.kind, o.at, o.keyid, x.envelope]);
        assert!(again.is_err(), "a place already held");
        drop(c);
        // And the store goes on from there.
        let mut s = Store::open(&path).unwrap();
        let next = s.append_folded(&x.docket, &x.envelope, "note", "2026-12-10T00:00:00.000Z", "k", |_, _| None).unwrap();
        assert_eq!(next.seq, x.seq + 1);
        assert_eq!(table(&s, "SELECT CAST(MAX(journal) AS TEXT) FROM entries"), [(all.len() + 1).to_string()]);
    }

    /// A journal number is never given twice, even when the entry that
    /// had it is gone: a peer past it would never ask for the new one.
    #[test]
    fn a_journal_number_is_never_given_twice() {
        let mut s = Store::in_memory().unwrap();
        for i in 0..3 {
            s.append_folded("D-1", &format!("e{i}"), "note", "2026-12-10T00:00:00.000Z", "k", |_, _| None).unwrap();
        }
        s.conn.execute("DELETE FROM entries WHERE journal = 3", []).unwrap();
        s.append_folded("D-2", "e", "note", "2026-12-10T00:00:00.000Z", "k", |_, _| None).unwrap();
        assert_eq!(table(&s, "SELECT CAST(journal AS TEXT) FROM entries ORDER BY journal"), ["1", "2", "4"]);
    }

    /// A docket's entries, signed and chained as one record: each written
    /// by the node it names (whose hub ordered it), a `pen` passing it on.
    fn penned(docket: &str, items: &[(&str, &str, Option<&str>)]) -> Vec<Stored> {
        use crate::record::entry::Actor;
        use crate::record::{Entry, Envelope, Key};
        let key = Key::generate("hub");
        let mut prev = chain::GENESIS;
        items
            .iter()
            .enumerate()
            .map(|(i, (node, kind, to))| {
                let mut e = Entry::new(docket, kind, &format!("2026-12-10T10:00:{:02}.000Z", i % 60), Actor::new("hub", &format!("hub@{node}")));
                if let Some(to) = to {
                    // To itself: its home taking it back (a reclaim).
                    let how = if to == node { "reclaim" } else { "give" };
                    e.data = serde_json::json!({ "to": to, "request": { "by": "you", "on": node, "how": how, "revoked": "studio" } });
                }
                let env = Envelope::sign(&e.to_bytes(), &key).to_string_compact();
                let id = chain::entry_id(env.as_bytes());
                prev = chain::next(&prev, &id);
                Stored { docket: docket.into(), node: (*node).into(), seq: i as i64 + 1, id: chain::id_string(&id), chain: hex::encode(&prev), envelope: env }
            })
            .collect()
    }

    fn mbp() -> Store {
        let mut s = Store::in_memory().unwrap();
        s.record_fleet(&crate::identity::Identity::new("mbp", "D").unwrap()).unwrap();
        s
    }

    /// A docket is one chain, written by the node holding its pen (fleet
    /// phase 6): a peer's entries go on it only while the pen is the
    /// peer's, this hub's only while it's this hub's, whoever passed it.
    /// A `pen` entry a bridge build stored (it knows no `pen` column) is
    /// read right again when this build opens the store: who writes next
    /// is the Mac it names, not the Mac that wrote it.
    #[test]
    fn a_pen_a_bridge_build_stored_names_its_holder_after_the_upgrade() {
        let dir = scratch("backfill");
        let path = dir.0.join("wheelhouse.db");
        let d = penned("S-1", &[("studio", "open", None), ("studio", "pen", Some("mbp")), ("mbp", "note", None)]);
        {
            let mut s = Store::open(&path).unwrap();
            s.record_fleet(&crate::identity::Identity::new("mbp", "D").unwrap()).unwrap();
            let b = s.insert_ordered_batch(Some("studio"), &d[..2], opened, fold_in).unwrap();
            assert!(b.stopped.is_none());
            // As the bridge build left it.
            s.conn.execute("UPDATE entries SET pen = NULL", []).unwrap();
            let e = s.append_folded("S-1", &d[2].envelope, "note", "2026-12-10T00:00:00.000Z", "k", |_, _| None).unwrap_err().to_string();
            assert!(e.contains("S-1's pen is studio's"), "read wrong without the column: {e}");
        }
        let mut s = Store::open(&path).unwrap();
        assert_eq!(table(&s, "SELECT COALESCE(pen, '-') FROM entries ORDER BY seq"), ["-", "mbp"]);
        assert_eq!(s.append_folded("S-1", &d[2].envelope, "note", "2026-12-10T00:00:00.000Z", "k", |_, _| None).unwrap().chain, d[2].chain);
    }

    #[test]
    fn only_the_node_holding_a_dockets_pen_writes_it() {
        // mbp opens D-1 and writes, passes the pen to the studio, which
        // writes and passes it back; mbp writes again.
        let d = penned(
            "D-1",
            &[("mbp", "open", None), ("mbp", "note", None), ("mbp", "pen", Some("studio")), ("studio", "note", None), ("studio", "pen", Some("mbp")), ("mbp", "note", None)],
        );
        let mut s = mbp();
        let mine = |s: &mut Store, x: &Stored| s.append_folded(&x.docket, &x.envelope, &x.entry().unwrap().kind, "2026-12-10T00:00:00.000Z", "k", |_, _| None);
        for x in &d[..3] {
            assert_eq!(mine(&mut s, x).unwrap().chain, x.chain);
        }
        // The pen is the studio's: nothing more of mbp's, and only the studio's next.
        let e = mine(&mut s, &d[3]).unwrap_err().to_string();
        assert!(e.contains("D-1's pen is studio's"), "{e}");
        let b = s.insert_ordered_batch(Some("studio"), &d[3..5], opened, fold_in).unwrap();
        assert!(b.stopped.is_none() && b.taken.len() == 2, "{:?}", b.stopped);
        // Back with mbp: the studio's next is refused, mbp's goes on.
        let late = penned(
            "D-1",
            &[("mbp", "open", None), ("mbp", "note", None), ("mbp", "pen", Some("studio")), ("studio", "note", None), ("studio", "pen", Some("mbp")), ("studio", "note", None)],
        );
        let b = s.insert_ordered_batch(Some("studio"), &late[5..], opened, fold_in).unwrap();
        assert!(b.stopped.unwrap().to_string().contains("D-1's pen is mbp's"));
        assert_eq!(mine(&mut s, &d[5]).unwrap().chain, d[5].chain);
        // One chain, read in its order, whoever wrote each.
        let held = s.entries("D-1").unwrap();
        assert_eq!(held.iter().map(|x| (x.seq, x.node.as_str())).collect::<Vec<_>>(), [(1, "mbp"), (2, "mbp"), (3, "mbp"), (4, "studio"), (5, "studio"), (6, "mbp")]);
        assert_eq!(held.iter().map(|x| x.chain.clone()).collect::<Vec<_>>(), d.iter().map(|x| x.chain.clone()).collect::<Vec<_>>());
        assert_eq!(table(&s, "SELECT COALESCE(pen, '-') FROM entries ORDER BY seq"), ["-", "-", "studio", "-", "mbp", "-"]);
        // A batch from the peer, the pen passed to it inside the batch.
        let mut t = mbp();
        let b =
            t.insert_ordered_batch(Some("studio"), &penned("S-1", &[("studio", "open", None), ("studio", "pen", Some("mbp")), ("studio", "note", None)]), opened, fold_in).unwrap();
        assert_eq!(b.taken.len(), 2, "the studio's entry after it passed the pen");
        assert!(b.stopped.unwrap().to_string().contains("S-1's pen is mbp's"));
        // The fold says who holds it.
        let st = t.state("S-1").unwrap().unwrap();
        let pen = st.pen.as_ref().unwrap();
        assert_eq!((pen.to.as_str(), pen.from.as_str(), pen.seq, pen.by.as_str()), ("mbp", "studio", 2, "you"));
        // A `pen` naming no node passes nothing.
        let mut u = mbp();
        let bad = penned("D-2", &[("mbp", "open", None), ("mbp", "pen", Some("Studio!")), ("mbp", "note", None)]);
        for x in &bad {
            mine(&mut u, x).unwrap();
        }
        assert!(u.state("D-2").unwrap().is_none_or(|st| st.pen.is_none()));
    }

    /// The pen keeps each docket one chain, written by one node at a
    /// time, whatever order the two Macs hear each other in (fleet phase
    /// 6): over 1,000 seeds, two stores write up to three dockets, passing
    /// pens at random, each pulling the other's journal in pages of random
    /// size at random moments. Along the way the node without the pen
    /// tries to write, here and as a peer, and is refused every time, with
    /// nothing kept. At the end both hold the same chains, fold the same
    /// pens, and `verify::pen` finds nothing; then each kind of forgery
    /// put into a chain is found.
    #[test]
    fn the_pen_keeps_one_chain_whatever_order_the_macs_hear_it_in() {
        use crate::record::entry::Actor;
        use crate::record::{Entry, Envelope, Key};
        let nodes = ["mbp", "studio"];
        let keys = [Key::generate("hub"), Key::generate("hub")];
        let other = |n: usize| 1 - n;
        let sign = |node: usize, e: &Entry| Envelope::sign(&e.to_bytes(), &keys[node]).to_string_compact();
        let fold = |s: &Stored, was: Option<DocketState>| {
            let mut st = was.unwrap_or_else(|| DocketState::new(&s.docket));
            st.apply(&s.node, s.seq, &s.chain, &s.entry().unwrap());
            Some(st)
        };
        let key_of = |k: &str, node: &str| nodes.iter().position(|n| *n == node).is_some_and(|i| keys[i].keyid() == k);
        let (mut refused_here, mut refused_peer, mut found) = (0, 0, 0);
        for seed in 1..=1000u64 {
            let mut rnd = Rnd(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
            let mut stores = [Store::in_memory().unwrap(), Store::in_memory().unwrap()];
            stores[0].record_fleet(&crate::identity::Identity::new("mbp", "D").unwrap()).unwrap();
            stores[1].record_fleet(&crate::identity::Identity::new("studio", "S").unwrap()).unwrap();
            // Each docket: its id, home, the true chain, who holds its pen, how long it gets.
            let count = 1 + rnd.n(3);
            let mut dockets: Vec<(String, usize, Vec<Stored>, usize, usize)> = (0..count)
                .map(|i| {
                    let home = rnd.n(2);
                    (format!("{}-{}", if home == 0 { "D" } else { "S" }, i + 1), home, Vec::new(), home, 3 + rnd.n(25))
                })
                .collect();
            // Each node's journal (what it wrote, in order), and how far the other has read it.
            let mut journal: [Vec<Stored>; 2] = [Vec::new(), Vec::new()];
            let mut cursor = [0usize; 2];
            let held = |s: &Store, d: &str| s.entries(d).unwrap().len();
            let mut clock = 0u32;
            let mut steps = 0;
            loop {
                steps += 1;
                assert!(steps < 100_000, "seed {seed}: no way on");
                let writable: Vec<usize> = (0..dockets.len())
                    .filter(|&i| {
                        let (id, _, c, h, n) = &dockets[i];
                        c.len() < *n && held(&stores[*h], id) == c.len()
                    })
                    .collect();
                let unread = (0..2).any(|n| cursor[n] < journal[other(n)].len());
                if writable.is_empty() && !unread {
                    break;
                }
                if !writable.is_empty() && (!unread || rnd.n(2) == 0) {
                    // The holder, caught up, writes: a note, or (now and then) the pen to the other.
                    let i = writable[rnd.n(writable.len())];
                    let (id, _, chain, h, _) = &mut dockets[i];
                    let h0 = *h;
                    clock += 1;
                    let at = format!("2026-12-10T{:02}:{:02}:{:02}.000Z", clock / 3600 % 24, clock / 60 % 60, clock % 60);
                    let kind = if chain.is_empty() {
                        "open"
                    } else if rnd.n(4) == 0 {
                        "pen"
                    } else {
                        "note"
                    };
                    let mut e = Entry::new(id, kind, &at, Actor::new("hub", &format!("hub@{}", nodes[h0])));
                    if kind == "pen" {
                        e.data = serde_json::json!({ "to": nodes[other(h0)], "request": { "by": "you", "on": nodes[h0], "how": "give" } });
                    }
                    let env = sign(h0, &e);
                    let s = stores[h0].append_folded(id, &env, kind, &at, &keys[h0].keyid(), fold).unwrap_or_else(|e| panic!("seed {seed}: the holder's own write: {e:#}"));
                    let s = Stored { node: nodes[h0].into(), ..s };
                    chain.push(s.clone());
                    journal[h0].push(s);
                    if kind == "pen" {
                        *h = other(h0);
                    }
                    // The other node, caught up too, writes there: refused, nothing kept.
                    let o = other(*h);
                    if rnd.n(3) == 0 && held(&stores[o], id) == chain.len() {
                        let note = Entry::new(id, "note", &at, Actor::new("hub", &format!("hub@{}", nodes[o])));
                        let err = stores[o].append_folded(id, &sign(o, &note), "note", &at, &keys[o].keyid(), fold).unwrap_err().to_string();
                        assert!(err.contains(&format!("{id}'s pen is {}'s", nodes[*h])), "seed {seed}: {err}");
                        assert_eq!(held(&stores[o], id), chain.len(), "seed {seed}");
                        refused_here += 1;
                    }
                } else {
                    // A node reads a page of the other's journal.
                    let n = if cursor[0] < journal[1].len() && (cursor[1] >= journal[0].len() || rnd.n(2) == 0) { 0 } else { 1 };
                    let p = other(n);
                    let k = 1 + rnd.n(8);
                    let page: Vec<Stored> = journal[p][cursor[n]..(cursor[n] + k).min(journal[p].len())].to_vec();
                    let b = stores[n].insert_ordered_batch(Some(nodes[p]), &page, opened, fold_in).unwrap();
                    assert!(b.stopped.is_none() && b.taken.len() == page.len(), "seed {seed}: {:?}", b.stopped);
                    cursor[n] += page.len();
                    // The peer, without the pen where this node is, sends an entry
                    // of its own at the next place: refused, nothing kept.
                    if rnd.n(4) == 0 {
                        for (id, _, chain, h, _) in &dockets {
                            let have = held(&stores[n], id);
                            let Some(last) = chain.get(have.wrapping_sub(1)).filter(|_| have > 0) else { continue };
                            // Who writes after what this node holds.
                            let writer = chain[..have].iter().fold(dockets.iter().find(|x| &x.0 == id).unwrap().1, |w, s| {
                                let e = s.entry().unwrap();
                                if e.kind == "pen" { nodes.iter().position(|x| Some(*x) == e.data["to"].as_str()).unwrap() } else { w }
                            });
                            if writer == p {
                                continue;
                            }
                            let _ = h;
                            let e = Entry::new(id, "note", "2026-12-10T23:59:59.000Z", Actor::new("hub", &format!("hub@{}", nodes[p])));
                            let env = sign(p, &e);
                            let eid = chain::entry_id(env.as_bytes());
                            let prev: [u8; 32] = hex::decode(&last.chain).unwrap().try_into().unwrap();
                            let forged = Stored {
                                docket: id.clone(),
                                node: nodes[p].into(),
                                seq: have as i64 + 1,
                                id: chain::id_string(&eid),
                                chain: hex::encode(&chain::next(&prev, &eid)),
                                envelope: env,
                            };
                            let b = stores[n].insert_ordered_batch(Some(nodes[p]), &[forged], opened, fold_in).unwrap();
                            let why = b.stopped.map(|e| e.to_string()).unwrap_or_default();
                            assert!(b.taken.is_empty() && why.contains("'s pen is"), "seed {seed}: {why}");
                            assert_eq!(held(&stores[n], id), have, "seed {seed}");
                            refused_peer += 1;
                            break;
                        }
                    }
                }
            }
            for (id, home, chain, holder, _) in &dockets {
                for (n, s) in stores.iter().enumerate() {
                    let got = s.entries(id).unwrap();
                    let want: Vec<(i64, String, String, String)> =
                        chain.iter().map(|x| (x.seq, x.id.clone(), x.chain.clone(), if x.node == nodes[n] { String::new() } else { x.node.clone() })).collect();
                    let have: Vec<(i64, String, String, String)> =
                        got.iter().map(|x| (x.seq, x.id.clone(), x.chain.clone(), if x.node == nodes[n] { String::new() } else { x.node.clone() })).collect();
                    assert_eq!(have, want, "seed {seed}: {id} on {}", nodes[n]);
                    let st = s.state(id).unwrap().unwrap();
                    let to = st.pen.as_ref().map(|p| p.to.clone()).unwrap_or_else(|| nodes[*home].to_string());
                    assert_eq!(to, nodes[*holder], "seed {seed}: {id}'s pen on {}", nodes[n]);
                }
                let problems = crate::record::verify::pen(chain, nodes[*home], key_of, |n| nodes.contains(&n), |_| None);
                assert!(problems.is_empty(), "seed {seed}: {problems:?}");
                // Each forgery put into the chain is found.
                if chain.len() < 2 {
                    continue;
                }
                let i = 1 + rnd.n(chain.len() - 1);
                let e = chain[i].entry().unwrap();
                let w = nodes.iter().position(|n| *n == chain[i].node).unwrap();
                let resigned = |node: usize, e: &Entry| Stored { node: nodes[node].into(), envelope: sign(node, e), ..chain[i].clone() };
                let mut forged: Vec<(&str, Vec<Stored>, &str)> = vec![
                    (
                        "written by the other",
                        {
                            let mut c = chain.clone();
                            c[i] = resigned(other(w), &e);
                            c
                        },
                        "while the pen was",
                    ),
                    (
                        "signed by the other's key",
                        {
                            let mut c = chain.clone();
                            c[i] = Stored { envelope: sign(other(w), &e), ..chain[i].clone() };
                            c
                        },
                        "signed by a key that isn't",
                    ),
                ];
                if e.kind == "pen" {
                    let mut to_self = e.clone();
                    to_self.data["to"] = serde_json::json!(nodes[w]);
                    let mut nowhere = e.clone();
                    nowhere.data["to"] = serde_json::json!("laptop");
                    forged.push((
                        "to who holds it",
                        {
                            let mut c = chain.clone();
                            c[i] = resigned(w, &to_self);
                            c
                        },
                        "who holds it",
                    ));
                    forged.push((
                        "to no node",
                        {
                            let mut c = chain.clone();
                            c[i] = resigned(w, &nowhere);
                            c
                        },
                        "no node of the fleet's",
                    ));
                }
                for (what, c, says) in forged {
                    let problems = crate::record::verify::pen(&c, nodes[*home], key_of, |n| nodes.contains(&n), |_| None);
                    assert!(problems.iter().any(|p| p.starts_with(&format!("#{}: ", i + 1)) && p.contains(says)), "seed {seed}, {what} at #{}: {problems:?}", i + 1);
                    found += 1;
                }
            }
        }
        // Every kind of refusal came up, many times over.
        assert!(refused_here > 500 && refused_peer > 500 && found > 2000, "{refused_here} {refused_peer} {found}");
    }

    /// A node the fleet log revoked holds no pen: the docket's home takes
    /// it back with one `pen` to itself, and nothing else goes in before
    /// it; no other node can, nor on another home's docket, nor while the
    /// holder isn't revoked.
    #[test]
    fn a_revoked_nodes_pen_comes_back_to_the_dockets_home_alone() {
        let d = penned("D-1", &[("mbp", "open", None), ("mbp", "pen", Some("studio")), ("mbp", "pen", Some("mbp")), ("mbp", "note", None)]);
        let mut s = mbp();
        let mine = |s: &mut Store, x: &Stored| s.append_folded(&x.docket, &x.envelope, &x.entry().unwrap().kind, "2026-12-10T00:00:00.000Z", "k", |_, _| None);
        for x in &d[..2] {
            mine(&mut s, x).unwrap();
        }
        let nodes =
            |revoked: bool| vec![("mbp".to_string(), "D".to_string(), false), ("studio".to_string(), "S".to_string(), revoked), ("laptop".to_string(), "L".to_string(), false)];
        // The studio isn't revoked: no reclaim, and nothing else of mbp's.
        s.put_fleet_nodes(&nodes(false)).unwrap();
        assert!(mine(&mut s, &d[2]).unwrap_err().to_string().contains("pen is studio's"));
        s.put_fleet_nodes(&nodes(true)).unwrap();
        // Revoked: a note first is still refused; the reclaim goes in, then the note.
        assert!(mine(&mut s, &d[3]).unwrap_err().to_string().contains("pen is studio's"));
        assert_eq!(mine(&mut s, &d[2]).unwrap().seq, 3);
        assert_eq!(mine(&mut s, &d[3]).unwrap().seq, 4);
        // Another node can't take a revoked node's pen: not by a reclaim of
        // its own (it isn't D-1's home), nor raw, as an older build would.
        let mut t = mbp();
        for x in &d[..2] {
            t.append_folded(&x.docket, &x.envelope, &x.entry().unwrap().kind, "2026-12-10T00:00:00.000Z", "k", |_, _| None).unwrap();
        }
        t.put_fleet_nodes(&nodes(true)).unwrap();
        let theirs = penned("D-1", &[("mbp", "open", None), ("mbp", "pen", Some("studio")), ("laptop", "pen", Some("laptop"))]);
        let b = t.insert_ordered_batch(Some("laptop"), &theirs[2..], opened, fold_in).unwrap();
        assert!(b.stopped.unwrap().to_string().contains("pen is studio's"));
        let raw = t.conn.execute(
            "INSERT INTO entries (docket, node, seq, id, chain, kind, at, keyid, envelope, journal, pen) VALUES ('D-1', 'laptop', 3, 'sha256:00', '00', 'pen', 'now', 'k', 'x', 99, 'laptop')",
            [],
        );
        assert!(raw.unwrap_err().to_string().contains("pen is another Mac's"));
        // Nor a reclaim to someone else, raw: only a pen to the writer itself.
        let raw = t.conn.execute(
            "INSERT INTO entries (docket, node, seq, id, chain, kind, at, keyid, envelope, journal, pen) VALUES ('D-1', 'mbp', 3, 'sha256:00', '00', 'pen', 'now', 'k', 'x', 99, 'laptop')",
            [],
        );
        assert!(raw.unwrap_err().to_string().contains("pen is another Mac's"));
        // The home's reclaim, raw, goes in: the trigger's rule is the store's.
        t.conn
            .execute("INSERT INTO entries (docket, node, seq, id, chain, kind, at, keyid, envelope, journal, pen) VALUES ('D-1', 'mbp', 3, 'sha256:00', '00', 'pen', 'now', 'k', 'x', 99, 'mbp')", [])
            .unwrap();
    }

    /// The database keeps the pen too: an insert as a build from before
    /// the pen makes one (no node, the next place after this node's own
    /// last) is refused on a docket whose pen is away, and two entries
    /// never stand at one place.
    #[test]
    fn an_older_builds_insert_is_refused_where_the_pen_is_away() {
        let d = penned("D-1", &[("mbp", "open", None), ("mbp", "pen", Some("studio"))]);
        let mut s = mbp();
        for x in &d {
            s.append_folded(&x.docket, &x.envelope, &x.entry().unwrap().kind, "2026-12-10T00:00:00.000Z", "k", |_, _| None).unwrap();
        }
        s.append_folded("D-2", "e", "note", "2026-12-10T00:00:00.000Z", "k", |_, _| None).unwrap();
        let old = |s: &Store, docket: &str, seq: i64| {
            s.conn.execute(
                "INSERT INTO entries (docket, seq, id, chain, kind, at, keyid, envelope) VALUES (?1, ?2, 'sha256:00', '00', 'note', 'now', 'k', 'x')",
                params![docket, seq],
            )
        };
        let e = old(&s, "D-1", 3).unwrap_err().to_string();
        assert!(e.contains("pen is another Mac's"), "{e}");
        // On a docket whose pen is here, it goes in, on this node's strand.
        old(&s, "D-2", 2).unwrap();
        assert_eq!(table(&s, "SELECT node FROM entries WHERE docket = 'D-2' AND seq = 2"), ["mbp"]);
        // Never a second entry at a held place, from anyone.
        let e = s
            .conn
            .execute(
                "INSERT INTO entries (docket, node, seq, id, chain, kind, at, keyid, envelope, journal) VALUES ('D-2', 'mbp', 2, 'sha256:01', '00', 'note', 'now', 'k', 'y', 999)",
                [],
            )
            .unwrap_err()
            .to_string();
        assert!(e.contains("UNIQUE"), "{e}");
        assert_eq!(table(&s, "SELECT CAST(COUNT(*) AS TEXT) FROM entries"), ["4"]);
    }

    #[test]
    fn a_revision_moves_with_every_write_and_never_goes_back() {
        let mut core = crate::hub::test_core();
        let who = crate::hub::Who::Owner;
        let a = core.open(&who, "One", serde_json::json!({})).unwrap();
        let b = core.open(&who, "Two", serde_json::json!({})).unwrap();
        let rev = |s: &Store, id: &str| s.revs().unwrap().into_iter().find(|r| r.st.id == id).map(|r| r.rev).unwrap();
        let (a1, b1) = (rev(&core.store, &a), rev(&core.store, &b));
        core.append(&a, "note", &who, Some("hi".into()), serde_json::json!({})).unwrap();
        let a2 = rev(&core.store, &a);
        assert!(a2 > a1.max(b1), "a write moves it past every other");
        assert_eq!(rev(&core.store, &b), b1, "another docket's stays");
        // Read again from the database (written around): every revision is
        // past every one given before, so nothing kept from one is trusted.
        let _ = core.store.conn_for_tests();
        assert!(rev(&core.store, &a) > a2 && rev(&core.store, &b) > a2);
        // Shared, not copied: the same state twice is the same allocation.
        let (x, y) = (core.store.states().unwrap(), core.store.states().unwrap());
        assert!(std::sync::Arc::ptr_eq(&x[0], &y[0]));
    }

    #[test]
    fn the_parsed_states_stay_what_the_database_holds() {
        let mut core = crate::hub::test_core();
        let who = crate::hub::Who::Owner;
        // Before anything's parsed: writes don't need them.
        let a = core.open(&who, "One", serde_json::json!({})).unwrap();
        assert_eq!(core.store.states().unwrap(), on_disk(&core.store));
        // Parsed now: each write keeps them in step.
        let b = core.open(&who, "Two", serde_json::json!({})).unwrap();
        core.append(&a, "note", &who, Some("hi".into()), serde_json::json!({})).unwrap();
        core.append(&b, "set", &who, None, serde_json::json!({ "title": "Two, renamed" })).unwrap();
        let mut st = core.store.state(&a).unwrap().unwrap();
        st.title = "Put back".into();
        core.store.put_state(&st).unwrap();
        let all = core.store.states().unwrap();
        assert_eq!(all, on_disk(&core.store));
        assert_eq!(all.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), [b.as_str(), a.as_str()], "newest first");
        assert_eq!(core.store.state(&a).unwrap().unwrap().title, "Put back");
        assert_eq!(core.store.state(&b).unwrap().unwrap().title, "Two, renamed");
        assert_eq!(core.store.state("D-999").unwrap(), None);
        // An entry whose fold leaves the state as it was.
        let before = core.store.state(&a).unwrap();
        core.store.append_folded(&a, "{}", "note", "now", "k", |_, _| None).unwrap();
        assert_eq!(core.store.state(&a).unwrap(), before);
        assert_eq!(core.store.states().unwrap(), on_disk(&core.store));
        // Written around (a test's own SQL): read again.
        core.store.conn_for_tests().execute("DELETE FROM dockets WHERE id = ?1", [&a]).unwrap();
        assert_eq!(core.store.states().unwrap(), on_disk(&core.store));
        assert_eq!(core.store.state(&a).unwrap(), None);
    }

    #[test]
    fn the_first_usage_table_is_made_again_and_its_snapshot_forgotten() {
        let dir = std::env::temp_dir().join(format!("wh-store-usage-{}", std::process::id()));
        let _gone = crate::hub::TestDir(dir.clone());
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("wheelhouse.db");
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch(
                "CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
                 INSERT INTO meta VALUES ('usage.snapshot', '1800000000'), ('other', 'kept');
                 CREATE TABLE usage (path TEXT NOT NULL, minute INTEGER NOT NULL, provider TEXT NOT NULL, model TEXT NOT NULL, docket TEXT NOT NULL,
                   input INTEGER NOT NULL, cache_read INTEGER NOT NULL, cache_write INTEGER NOT NULL, output INTEGER NOT NULL, PRIMARY KEY (path, minute, provider, model));
                 INSERT INTO usage VALUES ('/a.jsonl', 60, 'anthropic', 'Opus 5.5', 'D-1', 1, 0, 0, 0);",
            )
            .unwrap();
        }
        let mut s = Store::open(&db).unwrap();
        assert_eq!(s.meta_get("usage.snapshot").unwrap(), None, "the next snapshot keeps everything anew");
        assert_eq!(s.meta_get("other").unwrap().as_deref(), Some("kept"));
        let r = crate::usage::Row {
            file: "claude:a.jsonl".into(),
            minute: 60,
            provider: "anthropic".into(),
            model: "Opus 5.5".into(),
            docket: "D-1".into(),
            tokens: [2, 0, 0, 0],
            write_1h: 0,
        };
        s.put_usage(std::slice::from_ref(&r)).unwrap();
        assert_eq!(s.usage_between(0, 120).unwrap(), vec![r]);
        drop(s);
        // Opened again: nothing more to do.
        assert_eq!(Store::open(&db).unwrap().usage_between(0, 120).unwrap().len(), 1);
    }

    #[test]
    fn minutes_kept_before_the_1_hour_writes_are_read_again() {
        let dir = std::env::temp_dir().join(format!("wh-store-write-1h-{}", std::process::id()));
        let _gone = crate::hub::TestDir(dir.clone());
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("wheelhouse.db");
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch(
                "CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
                 INSERT INTO meta VALUES ('usage.snapshot', '1800000000'), ('usage.snapshot_ran', '1800000000');
                 CREATE TABLE usage (file TEXT NOT NULL, minute INTEGER NOT NULL, provider TEXT NOT NULL, model TEXT NOT NULL, docket TEXT NOT NULL,
                   input INTEGER NOT NULL, cache_read INTEGER NOT NULL, cache_write INTEGER NOT NULL, output INTEGER NOT NULL, PRIMARY KEY (file, minute, provider, model));
                 INSERT INTO usage VALUES ('claude:a.jsonl', 60, 'anthropic', 'Opus 5.5', 'D-1', 1, 0, 900, 0);",
            )
            .unwrap();
        }
        let mut s = Store::open(&db).unwrap();
        assert_eq!(s.meta_get("usage.snapshot").unwrap(), None, "the next snapshot reads everything on disk again");
        assert_eq!(s.meta_get("usage.snapshot_ran").unwrap().as_deref(), Some("1800000000"), "when it last ran stays");
        let kept = s.usage_between(0, 120).unwrap();
        assert_eq!((kept[0].tokens, kept[0].write_1h), ([1, 0, 900, 0], 0), "kept, not knowing its split");
        // Read again: the minute is replaced, with its split.
        let mut r = kept[0].clone();
        r.write_1h = 800;
        s.put_usage(std::slice::from_ref(&r)).unwrap();
        assert_eq!(s.usage_between(0, 120).unwrap(), vec![r]);
        s.meta_set("usage.snapshot", "1800000100").unwrap();
        drop(s);
        // Opened again: the mark a later snapshot set stays.
        assert_eq!(Store::open(&db).unwrap().meta_get("usage.snapshot").unwrap().as_deref(), Some("1800000100"));
    }

    #[test]
    fn only_docketed_prs_not_yet_integrated_wait_to_be() {
        let mut core = crate::hub::test_core();
        let s = &mut core.store;
        s.put_review_pr("o/a#1", "o/a", 1, Some("D-1"), r#"{"repo":"o/a","pr":1}"#).unwrap();
        s.put_review_pr("o/a#2", "o/a", 2, Some("D-2"), r#"{"repo":"o/a","pr":2,"integrated_at":"2026-12-06T00:00:00Z"}"#).unwrap();
        s.put_review_pr("o/a#3", "o/a", 3, None, r#"{"repo":"o/a","pr":3}"#).unwrap();
        s.put_review_pr("o/a#4", "o/a", 4, Some("D-4"), "not json").unwrap();
        s.put_review_pr("o/a#5", "o/a", 5, Some("D-5"), r#"{"repo":"o/a","pr":5,"integrated_at":null}"#).unwrap();
        let keys: Vec<String> = s.review_prs_to_integrate().unwrap().into_iter().map(|(k, _)| k).collect();
        assert_eq!(keys, ["o/a#1", "o/a#5"], "no docket, already integrated, or unreadable: left out");
    }
}
