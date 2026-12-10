//! What a hub keeps about its fleet, node-local by design (docs/fleet.md,
//! "Every table, classed"): its peers and where it is in each one's
//! journal, the strands it stopped following, the writes it didn't make to
//! a peer's dockets, and which runtime servers are whose. None of it is on
//! the record, and none of it ever crosses to a peer.
//!
//! And the reads a peer's requests are answered from: the journal, each
//! strand's length and head, one strand's entries.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::record::Stored;

/// The fleet's own tables.
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS fleet_peers (  -- each peer this hub follows, and where it is in that peer's journal
  node TEXT PRIMARY KEY,
  url TEXT NOT NULL,         -- where to reach it, as pairing was told
  journal_id TEXT,           -- the peer's journal it last answered from (a new one: start again from its inventory)
  cursor INTEGER NOT NULL DEFAULT 0,  -- the last journal number of the peer's taken in
  hello TEXT,                -- the peer's last hello, as it said it
  skew_ms INTEGER,           -- the peer's clock less this one's, at its last hello
  last_ok TEXT,
  last_error TEXT,
  updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS fleet_halted (  -- a peer's strand this hub stopped following, and why: a fork is never resolved by itself
  docket TEXT NOT NULL,
  node TEXT NOT NULL,
  seq INTEGER NOT NULL,      -- where it forked: the position held here, and another entry there
  ours TEXT NOT NULL,        -- the entry id held here
  theirs TEXT NOT NULL,      -- the one the peer now shows
  theirs_envelope TEXT,      -- its bytes, kept to look at
  why TEXT NOT NULL,
  at TEXT NOT NULL,
  PRIMARY KEY (docket, node)
);
CREATE TABLE IF NOT EXISTS fleet_writes (  -- each time this hub would have written to a peer's docket (fleet phase 3's count)
  n INTEGER PRIMARY KEY AUTOINCREMENT,
  docket TEXT NOT NULL,
  node TEXT NOT NULL,        -- the docket's home node
  kind TEXT NOT NULL,        -- what it would have written: note, answer, set, intent...
  via TEXT NOT NULL,         -- how: cli, api, hook, message
  outcome TEXT NOT NULL,     -- sent (the peer wrote it, live), asleep (it couldn't), refused
  at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS fleet_writes_docket ON fleet_writes(docket);
CREATE TABLE IF NOT EXISTS fleet_servers (  -- runtime servers and the node each belongs to: a hub touches only its own
  runtime TEXT NOT NULL,     -- rex (its host names), mac (this Mac's names), herdr (machine names)
  server TEXT NOT NULL,      -- the server's own id
  node TEXT NOT NULL,        -- whose it is
  label TEXT,
  seen_at TEXT NOT NULL,
  PRIMARY KEY (runtime, server)
);
CREATE TABLE IF NOT EXISTS fleet_seen (  -- peers' requests that wrote here lately, so none is taken twice, even across a restart
  what TEXT PRIMARY KEY,     -- the key and the hash of what it signed
  at INTEGER NOT NULL        -- when it came, ms: forgotten after twice the window
);
CREATE TABLE IF NOT EXISTS fleet_typed (  -- messages another Mac's hub typed into a pane, till the agent's own hook reports them or its turn ends: never written as yours
  n INTEGER PRIMARY KEY AUTOINCREMENT,
  block TEXT NOT NULL,
  session TEXT,              -- the pane's agent session it was typed into (what the record says of it)
  turns INTEGER NOT NULL DEFAULT 0,  -- the pane's turns begun since, that weren't it: one begun, it's settled at that turn's end
  stops INTEGER NOT NULL DEFAULT 0,  -- turn ends since a steered one was typed, before any turn began
  maybe INTEGER NOT NULL DEFAULT 0,  -- 1 when typing it failed in a way that may have left it out
  text TEXT NOT NULL,
  via TEXT NOT NULL,         -- JSON: the Mac it came from and who it says sent it, as the record names them
  recorded INTEGER NOT NULL DEFAULT 0,  -- 1 once the hub wrote it on the record; till then the hook writes it
  at INTEGER NOT NULL        -- when it was typed, ms
);
CREATE INDEX IF NOT EXISTS fleet_typed_block ON fleet_typed(block);
CREATE TABLE IF NOT EXISTS fleet_files (  -- derived: the files each docket's entries name in their blobs, by strand
  digest TEXT NOT NULL,      -- sha256, hex
  docket TEXT NOT NULL,
  node TEXT NOT NULL,
  PRIMARY KEY (digest, docket, node)
) WITHOUT ROWID;
";

/// An entry as `/fleet/v1/changes` and `strands` send it. Its id isn't
/// sent: the receiver takes it from the bytes.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Wire {
    #[serde(default)]
    pub journal: i64,
    pub docket: String,
    pub node: String,
    pub seq: i64,
    pub chain: String,
    pub envelope: String,
}

impl Wire {
    fn of(journal: i64, s: Stored) -> Self {
        Wire { journal, docket: s.docket, node: s.node, seq: s.seq, chain: s.chain, envelope: s.envelope }
    }

    /// As stored, its id taken from its bytes.
    pub fn stored(&self) -> Stored {
        let id = crate::record::chain::id_string(&crate::record::chain::entry_id(self.envelope.as_bytes()));
        Stored { docket: self.docket.clone(), node: self.node.clone(), seq: self.seq, id, chain: self.chain.clone(), envelope: self.envelope.clone() }
    }
}

/// The journal's last number: 0 for a store with no entries.
pub fn journal_head(c: &Connection) -> Result<i64> {
    Ok(c.query_row("SELECT COALESCE(MAX(journal), 0) FROM entries", [], |r| r.get(0))?)
}

/// This store's journal id: a new one means its numbers started again.
pub fn journal_id(c: &Connection) -> Result<String> {
    Ok(c.query_row("SELECT v FROM meta WHERE k = 'journal_id'", [], |r| r.get(0)).optional()?.unwrap_or_default())
}

/// The most rows `changes` reads for one answer, served or not: an answer
/// is bounded even when little of the journal is served.
const SCAN_MAX: i64 = 20_000;
/// The most entry bytes one answer carries.
const PAGE_BYTES: usize = 8 << 20;

/// Up to `limit` entries of `own`'s strand with journal numbers above
/// `after`, on dockets `served` says go out; and the journal number to ask
/// after next (past what was read, served or not).
pub fn changes(c: &Connection, own: &str, after: i64, limit: usize, served: impl Fn(&str) -> bool) -> Result<(Vec<Wire>, i64)> {
    let mut st = c.prepare_cached("SELECT journal, docket, node, seq, id, chain, envelope FROM entries WHERE journal > ?1 ORDER BY journal LIMIT ?2")?;
    let (mut out, mut next, mut read, mut bytes) = (Vec::new(), after, 0, 0);
    while out.len() < limit && read < SCAN_MAX && bytes < PAGE_BYTES {
        let rows: Vec<(i64, Stored)> = st
            .query_map(params![next, 2000], |r| {
                Ok((r.get(0)?, Stored { docket: r.get(1)?, node: r.get(2)?, seq: r.get(3)?, id: r.get(4)?, chain: r.get(5)?, envelope: r.get(6)? }))
            })?
            .collect::<rusqlite::Result<_>>()?;
        if rows.is_empty() {
            break;
        }
        for (j, s) in rows {
            read += 1;
            if s.node == own && served(&s.docket) {
                bytes += s.envelope.len();
                out.push(Wire::of(j, s));
            }
            next = j;
            if out.len() >= limit || bytes >= PAGE_BYTES {
                break;
            }
        }
    }
    Ok((out, next))
}

/// Each of `node`'s strands: (docket, length, head chain).
pub fn inventory(c: &Connection, node: &str) -> Result<Vec<(String, i64, String)>> {
    // A bare column beside MAX() comes from the row with the max (SQLite).
    let mut st = c.prepare("SELECT docket, MAX(seq), chain FROM entries WHERE node = ?1 GROUP BY docket ORDER BY docket")?;
    let rows = st.query_map(params![node], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// One strand's length and head chain: (0, "") when it has none.
pub fn strand_head(c: &Connection, docket: &str, node: &str) -> Result<(i64, String)> {
    Ok(c.query_row("SELECT seq, chain FROM entries WHERE docket = ?1 AND node = ?2 ORDER BY seq DESC LIMIT 1", params![docket, node], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?
        .unwrap_or((0, String::new())))
}

/// The id of a strand's entry at `seq`.
pub fn strand_id(c: &Connection, docket: &str, node: &str, seq: i64) -> Result<Option<String>> {
    Ok(c.query_row("SELECT id FROM entries WHERE docket = ?1 AND node = ?2 AND seq = ?3", params![docket, node, seq], |r| r.get(0)).optional()?)
}

/// A strand's entries after `after`, at most `limit`.
pub fn strand_after(c: &Connection, docket: &str, node: &str, after: i64, limit: usize) -> Result<Vec<Wire>> {
    let mut st = c.prepare_cached("SELECT journal, docket, node, seq, id, chain, envelope FROM entries WHERE docket = ?1 AND node = ?2 AND seq > ?3 ORDER BY seq LIMIT ?4")?;
    let rows = st.query_map(params![docket, node, after, limit as i64], |r| {
        Ok((r.get::<_, i64>(0)?, Stored { docket: r.get(1)?, node: r.get(2)?, seq: r.get(3)?, id: r.get(4)?, chain: r.get(5)?, envelope: r.get(6)? }))
    })?;
    // As many as fit a page: always one, so a strand always moves.
    let (mut out, mut bytes) = (Vec::new(), 0usize);
    for r in rows {
        let (j, s) = r?;
        bytes += s.envelope.len();
        if !out.is_empty() && bytes > PAGE_BYTES {
            break;
        }
        out.push(Wire::of(j, s));
    }
    Ok(out)
}

/// The dockets whose entries on `node`'s strand name the file `digest` in
/// their blobs (never one whose words merely mention it): a file is served
/// only when one of them is.
pub fn blob_dockets(c: &Connection, node: &str, digest: &str) -> Result<Vec<String>> {
    let mut st = c.prepare_cached(
        "SELECT f.docket FROM fleet_files f WHERE f.digest = ?2 AND f.node = ?1 AND EXISTS (SELECT 1 FROM entries e WHERE e.docket = f.docket AND e.node = f.node)",
    )?;
    let rows = st.query_map(params![node, digest], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The files an entry names in its blobs, as hex digests, read from what
/// it signed. An envelope that doesn't open names none.
pub fn named_files(envelope: &str) -> Vec<String> {
    #[derive(serde::Deserialize)]
    struct Named {
        #[serde(default)]
        blobs: Vec<String>,
    }
    let Ok(env) = serde_json::from_str::<crate::record::Envelope>(envelope) else { return Vec::new() };
    let Ok(bytes) = env.payload_bytes() else { return Vec::new() };
    // Most entries name none, and then never say `blobs`.
    if !bytes.windows(7).any(|w| w == b"\"blobs\"") {
        return Vec::new();
    }
    let Ok(named) = serde_json::from_slice::<Named>(&bytes) else { return Vec::new() };
    named.blobs.into_iter().map(|b| b.strip_prefix("sha256:").unwrap_or(&b).to_ascii_lowercase()).filter(|h| h.len() == 64 && h.bytes().all(|x| x.is_ascii_hexdigit())).collect()
}

/// Keep the files an entry names, in the transaction that stores it, so
/// `fleet_files` is never behind what's stored.
pub fn files_put(c: &Connection, docket: &str, node: &str, envelope: &str) -> Result<()> {
    let named = named_files(envelope);
    if named.is_empty() {
        return Ok(());
    }
    let mut put = c.prepare_cached("INSERT OR IGNORE INTO fleet_files (digest, docket, node) VALUES (?1, ?2, ?3)")?;
    for hex in named {
        put.execute(params![hex, docket, node])?;
    }
    Ok(())
}

/// Bring `fleet_files` up to the last entry stored, from where it was last
/// brought: once for a store from before it (or one an older build wrote
/// to), then only what came since the last start. Run as the hub starts,
/// before it serves anything. Returns how many entries it read.
pub fn files_catch_up(c: &mut Connection) -> Result<usize> {
    let from: i64 = c.query_row("SELECT v FROM meta WHERE k = 'fleet_files_at'", [], |r| r.get::<_, String>(0)).optional()?.and_then(|v| v.parse().ok()).unwrap_or(0);
    let tx = c.transaction()?;
    let (mut read, mut last) = (0, from);
    {
        let mut st = tx.prepare("SELECT journal, docket, node, envelope FROM entries WHERE journal > ?1 ORDER BY journal")?;
        let mut rows = st.query([from])?;
        while let Some(r) = rows.next()? {
            let (j, docket, node, env): (i64, String, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
            read += 1;
            last = j;
            files_put(&tx, &docket, &node, &env)?;
        }
    }
    if last != from {
        tx.execute("INSERT OR REPLACE INTO meta (k, v) VALUES ('fleet_files_at', ?1)", [last.to_string()])?;
    }
    tx.commit()?;
    Ok(read)
}

/// Keep a peer's request that writes, as `what` it signed: false when it's
/// kept already (a replay). Older ones than `keep_ms` are forgotten.
pub fn seen_put(c: &Connection, what: &str, now_ms: i64, keep_ms: i64) -> Result<bool> {
    c.execute("DELETE FROM fleet_seen WHERE at < ?1", params![now_ms - keep_ms])?;
    Ok(c.execute("INSERT OR IGNORE INTO fleet_seen (what, at) VALUES (?1, ?2)", params![what, now_ms])? == 1)
}

// ---- peers ----

/// A peer, as this hub keeps it.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct Peer {
    pub node: String,
    pub url: String,
    pub journal_id: Option<String>,
    pub cursor: i64,
    pub hello: Option<Value>,
    pub skew_ms: Option<i64>,
    pub last_ok: Option<String>,
    pub last_error: Option<String>,
}

/// When a row nothing settled (its pane gone, its agent's hooks not
/// running) is cleared away. Never what a match depends on: that's the
/// pane's turns.
pub const TYPED_FOR_MS: i64 = 7 * 24 * 3600 * 1000;
/// The most such messages one pane waits for at once, of those typed in
/// the last [`TYPED_RECENT_MS`].
pub const TYPED_MAX: i64 = 16;
pub const TYPED_RECENT_MS: i64 = 30 * 60 * 1000;

/// A message another Mac typed into a pane, not yet settled.
pub struct Typed {
    pub n: i64,
    pub text: String,
    /// What the record says of where it came from (`from`, `node`,
    /// `sent_by`, `steer`).
    pub via: Value,
    /// The pane's turns begun since it was typed that weren't it.
    pub turns: i64,
    /// Turn ends since it was steered in, before any turn began.
    pub stops: i64,
    /// Typing it failed in a way that may have left it out.
    pub maybe: bool,
}

impl Typed {
    pub fn steered(&self) -> bool {
        self.via["steer"] == true
    }
}

/// Keep a message another Mac's hub is typing into `block` (its agent in
/// `session`): its id, or `None` when the pane already waits for
/// [`TYPED_MAX`] typed lately.
pub fn typed_put(c: &Connection, block: &str, session: Option<&str>, text: &str, via: &Value, now_ms: i64) -> Result<Option<i64>> {
    c.execute("DELETE FROM fleet_typed WHERE at < ?1", params![now_ms - TYPED_FOR_MS])?;
    let n: i64 = c.query_row("SELECT COUNT(*) FROM fleet_typed WHERE block = ?1 AND at >= ?2", params![block, now_ms - TYPED_RECENT_MS], |r| r.get(0))?;
    if n >= TYPED_MAX {
        return Ok(None);
    }
    // Not on the record yet, whatever the table's default (an upgraded one's is 1).
    c.execute(
        "INSERT INTO fleet_typed (block, session, turns, stops, maybe, text, via, recorded, at) VALUES (?1, ?2, 0, 0, 0, ?3, ?4, 0, ?5)",
        params![block, session, text, via.to_string(), now_ms],
    )?;
    Ok(Some(c.last_insert_rowid()))
}

/// One of them, about to be on the record: whether it's this caller's to
/// write. Not when the hook or a turn end took it first (and wrote it).
pub fn typed_recorded(c: &Connection, n: i64) -> Result<bool> {
    Ok(c.execute("UPDATE fleet_typed SET recorded = 1 WHERE n = ?1 AND recorded = 0", params![n])? == 1)
}

/// One whose write failed: whoever settles it writes it.
pub fn typed_unrecorded(c: &Connection, n: i64) -> Result<()> {
    c.execute("UPDATE fleet_typed SET recorded = 0 WHERE n = ?1", params![n])?;
    Ok(())
}

/// One whose typing failed in a way that may have left it out: written,
/// if it's settled unreported, as perhaps not gone in.
pub fn typed_maybe(c: &Connection, n: i64) -> Result<()> {
    c.execute("UPDATE fleet_typed SET maybe = 1 WHERE n = ?1", params![n])?;
    Ok(())
}

/// `fleet_typed` as an earlier build made it: its rows kept, never dropped
/// (a dropped one's report would be written as yours), as written by the
/// hub that typed them, which they were.
pub fn upgrade(c: &Connection) -> Result<()> {
    let has = |col: &str| -> Result<bool> { Ok(c.prepare("SELECT 1 FROM pragma_table_info('fleet_typed') WHERE name = ?1")?.exists([col])?) };
    for (col, def) in [
        ("via", "TEXT NOT NULL DEFAULT '{\"from\":\"fleet\"}'"),
        ("recorded", "INTEGER NOT NULL DEFAULT 1"),
        ("session", "TEXT"),
        ("turns", "INTEGER NOT NULL DEFAULT 0"),
        ("stops", "INTEGER NOT NULL DEFAULT 0"),
        ("maybe", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        if !has(col)? {
            c.execute_batch(&format!("ALTER TABLE fleet_typed ADD COLUMN {col} {def}"))?;
        }
    }
    Ok(())
}

/// The messages another Mac typed into `block` not yet settled, oldest first.
pub fn typed_waiting(c: &Connection, block: &str) -> Result<Vec<Typed>> {
    let mut st = c.prepare_cached("SELECT n, text, via, turns, stops, maybe FROM fleet_typed WHERE block = ?1 ORDER BY n")?;
    let rows = st.query_map(params![block], |r| {
        let via: String = r.get(2)?;
        Ok(Typed { n: r.get(0)?, text: r.get(1)?, via: serde_json::from_str(&via).unwrap_or(Value::Null), turns: r.get(3)?, stops: r.get(4)?, maybe: r.get::<_, i64>(5)? == 1 })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// A turn of the pane's agent began, and wasn't any of those still waiting
/// (one it was is dropped first): each is settled at this turn's end.
pub fn typed_began(c: &Connection, block: &str) -> Result<()> {
    c.execute("UPDATE fleet_typed SET turns = turns + 1 WHERE block = ?1", params![block])?;
    Ok(())
}

/// The pane's agent's turn ended: the messages settled now, to be written
/// if they aren't on the record, then dropped. Those a turn began after
/// without taking. One steered in mid-turn, before any began, waits: the
/// agent may take it as its next prompt. A turn end with none begun since
/// a message (an earlier turn's, said late) settles nothing.
pub fn typed_turn_ended(c: &Connection, block: &str) -> Result<Vec<Typed>> {
    let mut settled = Vec::new();
    for t in typed_waiting(c, block)? {
        if t.turns >= 1 {
            settled.push(t);
        } else if t.steered() {
            c.execute("UPDATE fleet_typed SET stops = stops + 1 WHERE n = ?1", params![t.n])?;
        }
    }
    Ok(settled)
}

/// One of them, reported, settled, or never typed.
pub fn typed_drop(c: &Connection, n: i64) -> Result<()> {
    c.execute("DELETE FROM fleet_typed WHERE n = ?1", params![n])?;
    Ok(())
}

pub fn peers(c: &Connection) -> Result<Vec<Peer>> {
    let mut st = c.prepare("SELECT node, url, journal_id, cursor, hello, skew_ms, last_ok, last_error FROM fleet_peers ORDER BY node")?;
    let rows = st.query_map([], |r| {
        Ok(Peer {
            node: r.get(0)?,
            url: r.get(1)?,
            journal_id: r.get(2)?,
            cursor: r.get(3)?,
            hello: r.get::<_, Option<String>>(4)?.and_then(|h| serde_json::from_str(&h).ok()),
            skew_ms: r.get(5)?,
            last_ok: r.get(6)?,
            last_error: r.get(7)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn peer_put(c: &Connection, p: &Peer) -> Result<()> {
    c.execute(
        "INSERT INTO fleet_peers (node, url, journal_id, cursor, hello, skew_ms, last_ok, last_error, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT (node) DO UPDATE SET url = ?2, journal_id = ?3, cursor = ?4, hello = ?5, skew_ms = ?6, last_ok = ?7, last_error = ?8, updated_at = ?9",
        params![p.node, p.url, p.journal_id, p.cursor, p.hello.as_ref().map(|h| h.to_string()), p.skew_ms, p.last_ok, p.last_error, crate::time::now_ms()],
    )?;
    Ok(())
}

pub fn peer_remove(c: &Connection, node: &str) -> Result<bool> {
    Ok(c.execute("DELETE FROM fleet_peers WHERE node = ?1", params![node])? > 0)
}

// ---- strands this hub stopped following ----

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Halt {
    pub docket: String,
    pub node: String,
    pub seq: i64,
    pub ours: String,
    pub theirs: String,
    pub why: String,
    pub at: String,
}

pub fn halted(c: &Connection) -> Result<Vec<Halt>> {
    // The fleet log is never stopped (an older build of this branch could).
    let mut st = c.prepare("SELECT docket, node, seq, ours, theirs, why, at FROM fleet_halted WHERE docket <> 'F-0' ORDER BY at")?;
    let rows = st.query_map([], |r| Ok(Halt { docket: r.get(0)?, node: r.get(1)?, seq: r.get(2)?, ours: r.get(3)?, theirs: r.get(4)?, why: r.get(5)?, at: r.get(6)? }))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Stop following a strand. The first reason stands: a strand stopped
/// stays stopped, for what first stopped it.
pub fn halt(c: &Connection, h: &Halt, theirs_envelope: Option<&str>) -> Result<()> {
    anyhow::ensure!(h.docket != crate::fleet::roster::LOG, "the fleet log is never stopped: a pass fails instead");
    c.execute(
        "INSERT OR IGNORE INTO fleet_halted (docket, node, seq, ours, theirs, theirs_envelope, why, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![h.docket, h.node, h.seq, h.ours, h.theirs, theirs_envelope, h.why, h.at],
    )?;
    Ok(())
}

pub fn unhalt(c: &Connection, docket: &str, node: &str) -> Result<bool> {
    Ok(c.execute("DELETE FROM fleet_halted WHERE docket = ?1 AND node = ?2", params![docket, node])? > 0)
}

// ---- writes not made ----

/// Count a write to a peer's docket: what this hub didn't write, and what
/// became of it.
pub fn count_write(c: &Connection, docket: &str, node: &str, kind: &str, via: &str, outcome: &str) -> Result<()> {
    c.execute("INSERT INTO fleet_writes (docket, node, kind, via, outcome, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)", params![docket, node, kind, via, outcome, crate::time::now_ms()])?;
    Ok(())
}

/// The count, as `wh fleet status` and the apps show it: how many, by
/// outcome and by kind, and the last few.
pub fn writes(c: &Connection) -> Result<Value> {
    let total: i64 = c.query_row("SELECT COUNT(*) FROM fleet_writes", [], |r| r.get(0))?;
    let group = |col: &str| -> Result<serde_json::Map<String, Value>> {
        let mut st = c.prepare(&format!("SELECT {col}, COUNT(*) FROM fleet_writes GROUP BY {col} ORDER BY {col}"))?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?.into_iter().map(|(k, n)| (k, Value::from(n))).collect())
    };
    let mut st = c.prepare("SELECT docket, node, kind, via, outcome, at FROM fleet_writes ORDER BY n DESC LIMIT 10")?;
    let last = st
        .query_map([], |r| {
            Ok(serde_json::json!({ "docket": r.get::<_, String>(0)?, "node": r.get::<_, String>(1)?, "kind": r.get::<_, String>(2)?, "via": r.get::<_, String>(3)?, "outcome": r.get::<_, String>(4)?, "at": r.get::<_, String>(5)? }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(serde_json::json!({ "total": total, "by_outcome": group("outcome")?, "by_kind": group("kind")?, "last": last }))
}

// ---- runtime servers ----

/// A runtime server and the node it's whose.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Server {
    pub runtime: String,
    pub server: String,
    pub node: String,
    #[serde(default)]
    pub label: Option<String>,
}

pub fn servers(c: &Connection) -> Result<Vec<Server>> {
    let mut st = c.prepare("SELECT runtime, server, node, label FROM fleet_servers ORDER BY runtime, server")?;
    let rows = st.query_map([], |r| Ok(Server { runtime: r.get(0)?, server: r.get(1)?, node: r.get(2)?, label: r.get(3)? }))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Keep whose a server is. A server this hub has as its own stays its own:
/// a peer's word never takes one from it.
pub fn server_put(c: &Connection, s: &Server, own: &str) -> Result<bool> {
    let was: Option<String> = c.query_row("SELECT node FROM fleet_servers WHERE runtime = ?1 AND server = ?2", params![s.runtime, s.server], |r| r.get(0)).optional()?;
    if was.as_deref().is_some_and(|w| w == own) && s.node != own {
        return Ok(false);
    }
    c.execute(
        "INSERT INTO fleet_servers (runtime, server, node, label, seen_at) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (runtime, server) DO UPDATE SET node = ?3, label = ?4, seen_at = ?5",
        params![s.runtime, s.server, s.node, s.label, crate::time::now_ms()],
    )?;
    Ok(true)
}

/// Take a peer's strands out of this store, and what's kept of them: for
/// leaving the fleet with `--drop`. This store's own strand, and the fleet
/// log, stay. The dockets it held only through that peer go with them.
pub fn drop_strands(c: &mut Connection, node: &str, own: &str) -> Result<(usize, usize)> {
    anyhow::ensure!(node != own, "this hub's own strand is never dropped");
    let tx = c.transaction()?;
    let gone: Vec<String> = {
        let mut st = tx.prepare("SELECT DISTINCT docket FROM entries WHERE node = ?1 AND docket <> ?2")?;
        st.query_map(params![node, super::roster::LOG], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
    };
    let entries = tx.execute("DELETE FROM entries WHERE node = ?1 AND docket <> ?2", params![node, super::roster::LOG])?;
    let mut dockets = 0;
    for d in &gone {
        let left: i64 = tx.query_row("SELECT COUNT(*) FROM entries WHERE docket = ?1", params![d], |r| r.get(0))?;
        if left == 0 {
            dockets += tx.execute("DELETE FROM dockets WHERE id = ?1", params![d])?;
        }
    }
    tx.execute("DELETE FROM fleet_halted WHERE node = ?1", params![node])?;
    // Its servers too: a hub rolled back to following that Mac as a Rex
    // host (phase 1) follows them again.
    tx.execute("DELETE FROM fleet_servers WHERE node = ?1", params![node])?;
    tx.commit()?;
    Ok((entries, dockets))
}

#[cfg(test)]
mod tests {

    /// A store whose `fleet_typed` an earlier build made keeps its rows,
    /// as written by the hub that typed them: never dropped.
    #[test]
    fn an_earlier_fleet_typed_is_upgraded_and_keeps_its_rows() {
        let c = Connection::open_in_memory().unwrap();
        let now = 1_900_000_000_000_i64;
        c.execute_batch("CREATE TABLE fleet_typed (n INTEGER PRIMARY KEY AUTOINCREMENT, block TEXT NOT NULL, text TEXT NOT NULL, at INTEGER NOT NULL)").unwrap();
        c.execute("INSERT INTO fleet_typed (block, text, at) VALUES ('b1', 'hi', ?1)", params![now]).unwrap();
        c.execute_batch(SCHEMA).unwrap();
        upgrade(&c).unwrap();
        upgrade(&c).unwrap();
        let w = typed_waiting(&c, "b1").unwrap();
        assert_eq!((w.len(), w[0].text.as_str(), w[0].via["from"].as_str()), (1, "hi", Some("fleet")));
        assert!(!typed_recorded(&c, w[0].n).unwrap(), "on the record already, as its hub wrote it");
        let n = typed_put(&c, "b1", Some("s-1"), "more", &serde_json::json!({ "from": "fleet", "node": "mbp" }), now).unwrap().unwrap();
        assert!(typed_recorded(&c, n).unwrap() && !typed_recorded(&c, n).unwrap(), "marked once");
        // A turn end with none begun since: nothing settled, a steered one counted.
        let steered = typed_put(&c, "b1", Some("s-1"), "and this", &serde_json::json!({ "steer": true }), now).unwrap().unwrap();
        assert!(typed_turn_ended(&c, "b1").unwrap().is_empty());
        assert_eq!(typed_waiting(&c, "b1").unwrap().iter().map(|t| (t.n, t.stops)).collect::<Vec<_>>(), [(w[0].n, 0), (n, 0), (steered, 1)]);
        // A turn began that wasn't them: all settled at its end.
        typed_began(&c, "b1").unwrap();
        assert_eq!(typed_turn_ended(&c, "b1").unwrap().iter().map(|t| t.n).collect::<Vec<_>>(), [w[0].n, n, steered]);
        // The cap counts only those typed lately.
        for i in 0..TYPED_MAX {
            typed_put(&c, "b2", None, &format!("m{i}"), &serde_json::json!({}), now - TYPED_RECENT_MS - 1).unwrap().unwrap();
        }
        assert!(typed_put(&c, "b2", None, "now", &serde_json::json!({}), now).unwrap().is_some());
    }

    use super::*;

    fn db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(SCHEMA).unwrap();
        c.execute_batch("CREATE TABLE entries (docket TEXT, node TEXT, seq INTEGER); CREATE TABLE dockets (id TEXT);").unwrap();
        c
    }

    fn srv(runtime: &str, server: &str, node: &str) -> Server {
        Server { runtime: runtime.into(), server: server.into(), node: node.into(), label: None }
    }

    #[test]
    fn a_request_that_wrote_is_taken_once_until_its_window_has_passed() {
        let c = db();
        assert!(seen_put(&c, "k\nabc", 1_000, 600_000).unwrap());
        assert!(!seen_put(&c, "k\nabc", 2_000, 600_000).unwrap(), "a replay taken");
        assert!(seen_put(&c, "k\ndef", 2_000, 600_000).unwrap());
        // Long after, forgotten: its time is out of the window by then anyway.
        assert!(seen_put(&c, "k\nabc", 700_000, 600_000).unwrap());
        let n: i64 = c.query_row("SELECT COUNT(*) FROM fleet_seen", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "old ones kept");
    }

    #[test]
    fn a_peer_never_takes_a_server_this_hub_has_as_its_own() {
        let c = db();
        assert!(server_put(&c, &srv("rex", "mbp.ts.net", "mbp"), "mbp").unwrap());
        assert!(!server_put(&c, &srv("rex", "mbp.ts.net", "studio"), "mbp").unwrap(), "a peer claimed this hub's own Rex");
        assert_eq!(servers(&c).unwrap()[0].node, "mbp");
        // A peer's server this hub learns is its own after all is taken back.
        assert!(server_put(&c, &srv("mac", "studio.local", "studio"), "mbp").unwrap());
        assert!(server_put(&c, &srv("mac", "studio.local", "mbp"), "mbp").unwrap());
        assert!(servers(&c).unwrap().iter().all(|s| s.node == "mbp"));
    }

    #[test]
    fn dropping_a_peers_strands_forgets_its_servers_and_keeps_ours() {
        let mut c = db();
        c.execute_batch(
            "INSERT INTO entries VALUES ('S-1', 'studio', 1), ('S-1', 'studio', 2), ('D-1', 'mbp', 1), ('F-0', 'studio', 3); INSERT INTO dockets VALUES ('S-1'), ('D-1');",
        )
        .unwrap();
        server_put(&c, &srv("rex", "studio.ts.net", "studio"), "mbp").unwrap();
        server_put(&c, &srv("rex", "mbp.ts.net", "mbp"), "mbp").unwrap();
        assert_eq!(drop_strands(&mut c, "studio", "mbp").unwrap(), (2, 1));
        assert!(drop_strands(&mut c, "mbp", "mbp").is_err(), "its own strand dropped");
        assert_eq!(servers(&c).unwrap().iter().map(|s| s.server.as_str()).collect::<Vec<_>>(), ["mbp.ts.net"]);
        let left: i64 = c.query_row("SELECT COUNT(*) FROM entries", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 2, "the fleet log and this hub's own strand stay");
    }
}
