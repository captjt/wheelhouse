//! What a hub keeps about its fleet, node-local by design (docs/fleet.md,
//! "Every table, classed"): its peers and where it is in each one's
//! journal, the strands it stopped following, the writes it didn't make to
//! a peer's dockets, and which runtime servers are whose. None of it is on
//! the record, and none of it ever crosses to a peer.

/// The fleet's own tables.
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS fleet_peers (  -- each peer this hub follows, and where it is in that peer's journal
  node TEXT PRIMARY KEY,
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
  runtime TEXT NOT NULL,     -- rex, herdr
  server TEXT NOT NULL,      -- the server's own id
  node TEXT NOT NULL,        -- whose it is
  label TEXT,
  seen_at TEXT NOT NULL,
  PRIMARY KEY (runtime, server)
);
";
