BEGIN;
PRAGMA defer_foreign_keys = ON;
CREATE TABLE blobs (  -- files entries name, by the sha256 of their bytes; never changed
  digest TEXT PRIMARY KEY,
  size INTEGER NOT NULL,
  bytes BLOB NOT NULL,
  added_at TEXT NOT NULL
);
CREATE TABLE build_tasks (  -- Build's working state per docket; the story is on the docket
  docket TEXT PRIMARY KEY,
  body TEXT NOT NULL,        -- JSON
  updated_at TEXT NOT NULL
);
CREATE TABLE dockets (  -- derived
  id TEXT PRIMARY KEY,
  n INTEGER NOT NULL,
  state TEXT NOT NULL
);
CREATE TABLE entries (  -- the record: each docket's strands (docs/fleet.md)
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
CREATE TABLE entries_journal (n INTEGER NOT NULL);
CREATE TABLE fleet_files (  -- derived: the files each docket's entries name in their blobs, by strand
  digest TEXT NOT NULL,      -- sha256, hex
  docket TEXT NOT NULL,
  node TEXT NOT NULL,
  PRIMARY KEY (digest, docket, node)
) WITHOUT ROWID;
CREATE TABLE fleet_halted (  -- a peer's strand this hub stopped following, and why: a fork is never resolved by itself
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
CREATE TABLE fleet_nodes (node TEXT PRIMARY KEY, prefix TEXT NOT NULL, revoked INTEGER NOT NULL DEFAULT 0);
CREATE TABLE fleet_peers (  -- each peer this hub follows, and where it is in that peer's journal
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
CREATE TABLE fleet_seen (  -- peers' requests that wrote here lately, so none is taken twice, even across a restart
  what TEXT PRIMARY KEY,     -- the key and the hash of what it signed
  at INTEGER NOT NULL        -- when it came, ms: forgotten after twice the window
);
CREATE TABLE fleet_sent (  -- messages this hub sent a peer for one of its panes or you: a reply from that peer reaches only who sent one
  node TEXT NOT NULL,        -- the peer it went to
  entry TEXT NOT NULL,       -- the id of the entry the peer wrote of it, as the peer said: what a reply names
  addr TEXT NOT NULL,        -- who here sent it: a pane's address, or me
  block TEXT,                -- the sending pane, when it was an agent's
  docket TEXT,               -- the docket that pane was on: a reply reaches it only while it still is
  at INTEGER NOT NULL,       -- when, ms: forgotten after 30 days
  replies INTEGER NOT NULL DEFAULT 0,  -- replies the peer delivered by it: at most REPLIES_PER_MESSAGE
  PRIMARY KEY (node, entry)
);
CREATE TABLE fleet_servers (  -- runtime servers and the node each belongs to: a hub touches only its own
  runtime TEXT NOT NULL,     -- rex (its host names), mac (this Mac's names), herdr (machine names)
  server TEXT NOT NULL,      -- the server's own id
  node TEXT NOT NULL,        -- whose it is
  label TEXT,
  seen_at TEXT NOT NULL,
  PRIMARY KEY (runtime, server)
);
CREATE TABLE fleet_typed (  -- messages another Mac's hub typed into a pane lately: a prompt the agent reports in their words is written as that Mac's, never yours
  n INTEGER PRIMARY KEY AUTOINCREMENT,
  block TEXT NOT NULL,
  text TEXT NOT NULL,
  via TEXT NOT NULL,         -- JSON: the Mac it came from and who it says sent it, as the record names them
  note TEXT,                 -- the id of the hub's note of it, once written
  matched INTEGER NOT NULL DEFAULT 0,  -- times a reported prompt was it, or held it
  at INTEGER NOT NULL        -- when it was typed, ms: forgotten after 6 hours
);
CREATE TABLE fleet_work (  -- a docket's worktree, handed over with its pen (fleet phase 6): kept, never deleted by the hub
  docket TEXT NOT NULL,
  way TEXT NOT NULL,         -- gave (this Mac's worktree, kept as it was) or took (the fresh one made of a peer's bundle)
  path TEXT NOT NULL,        -- the worktree, on this Mac
  branch TEXT NOT NULL,      -- its branch here ('' when detached)
  node TEXT NOT NULL,        -- the Mac it went to, or came from
  head TEXT NOT NULL,        -- the last commit
  tip TEXT NOT NULL,         -- the commit carried: head, or the changes not committed on top of it
  at TEXT NOT NULL
);
CREATE TABLE fleet_writes (  -- each time this hub would have written to a peer's docket (fleet phase 3's count)
  n INTEGER PRIMARY KEY AUTOINCREMENT,
  docket TEXT NOT NULL,
  node TEXT NOT NULL,        -- the docket's home node
  kind TEXT NOT NULL,        -- what it would have written: note, answer, set, intent...
  via TEXT NOT NULL,         -- how: cli, api, hook, message
  outcome TEXT NOT NULL,     -- sent (the peer wrote it, live), asleep (it couldn't), refused
  at TEXT NOT NULL
);
CREATE TABLE keys (
  keyid TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  added_at TEXT NOT NULL
);
CREATE TABLE memory (  -- derived from `memory` entries: one row per version
  n INTEGER PRIMARY KEY,       -- the FTS index's rowid: stable, unlike an implicit rowid
  id TEXT NOT NULL UNIQUE,     -- the entry's id
  docket TEXT NOT NULL,
  seq INTEGER NOT NULL,
  repo TEXT NOT NULL,
  subject TEXT NOT NULL,
  summary TEXT NOT NULL,
  body TEXT NOT NULL,
  type TEXT NOT NULL,
  cites TEXT NOT NULL,         -- JSON array
  source TEXT,                 -- an imported file's name
  source_sha TEXT,
  actor TEXT NOT NULL,
  tier TEXT NOT NULL,          -- accepted, agent, proposed, quarantined
  recorded_at TEXT NOT NULL,
  expired_at TEXT,             -- when a later version or a forget replaced it
  replaced_by TEXT,
  proposes TEXT,               -- an agent's new version of an accepted memory: the one it would replace, once accepted
  aka TEXT NOT NULL DEFAULT '',  -- other words for it, from its writer (on the record)
  alt TEXT NOT NULL DEFAULT '',  -- other words for it, written by a model (memory_alt: derived, not on the record)
  node TEXT NOT NULL DEFAULT '', -- the Mac whose strand it's on: mbp, studio (local: a hub in no fleet)
  signer TEXT NOT NULL DEFAULT '', -- the role of the key that signed it: person (an owner key), agent, hub, unknown
  conflict TEXT,               -- while it's one of two live versions of a memory: the id of the memory they both replace
  doc_sha TEXT NOT NULL DEFAULT ''  -- sha256 of the text embedded (doc_text): its vector's key in memory_vecs
);
CREATE TABLE memory_alt (  -- other words for a memory, so a search in other words finds it
  id TEXT PRIMARY KEY,         -- the memory version's entry id
  alt TEXT NOT NULL,
  model TEXT NOT NULL,
  at TEXT NOT NULL
);
CREATE TABLE memory_entry (
  id TEXT PRIMARY KEY,
  repo TEXT NOT NULL,
  at TEXT NOT NULL,
  keyid TEXT NOT NULL,         -- the key that signed it
  node TEXT NOT NULL,          -- the strand it's on
  signer TEXT NOT NULL,        -- as memory.signer: the key's role, decided again whenever the fleet log moves
  forget INTEGER NOT NULL,     -- 1: it retires what it names and is no version itself
  taint INTEGER NOT NULL,      -- 1: written after untrusted input (or holding what looks like a secret)
  proposes TEXT,
  targets TEXT NOT NULL        -- JSON [[id, also]]: what it names in replaces (also 0), then also_replaces (1)
);
CREATE VIRTUAL TABLE memory_fts USING fts5(subject, summary, body, cites, alt, content='memory', content_rowid='n', tokenize='porter unicode61');
CREATE TABLE memory_log (  -- what the hub handed agents, for the token meter
  n INTEGER PRIMARY KEY,
  at TEXT NOT NULL,
  event TEXT NOT NULL,         -- SessionStart, UserPromptSubmit, recall
  mode TEXT NOT NULL,
  repo TEXT,
  docket TEXT,
  block TEXT,
  session TEXT,
  chars INTEGER NOT NULL,
  ids TEXT NOT NULL,           -- JSON array of the memories it carried
  how TEXT                     -- how they were found: keywords, shortlist, pick:api, pick:claude
);
CREATE TABLE memory_vecs (  -- embeddings, by the text embedded: the same text (an accept, another Mac's copy) once
  model TEXT NOT NULL,
  sha TEXT NOT NULL,           -- sha256 of the text (memory.doc_sha)
  vec BLOB NOT NULL,           -- little-endian f32s, unit length
  PRIMARY KEY (model, sha)
);
CREATE TABLE messages (  -- numbering and delivery; the content is also on the record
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
, preview TEXT, entry TEXT);
CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
CREATE TABLE prompt_queue (  -- what you sent an agent while it worked: typed in when its turn ends
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  docket TEXT NOT NULL,
  block TEXT NOT NULL,
  body TEXT NOT NULL,
  status TEXT NOT NULL,   -- queued | sent | cancelled
  created_at TEXT NOT NULL,
  sent_at TEXT
);
CREATE TABLE push_subs (
  endpoint TEXT PRIMARY KEY,
  p256dh TEXT NOT NULL,
  auth TEXT NOT NULL,
  agent TEXT,
  created_at TEXT NOT NULL,
  last_ok TEXT,
  failures INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE review_prs (  -- the Review protocol's working state per PR; the story is on its docket
  key TEXT PRIMARY KEY,      -- owner/name#n
  repo TEXT NOT NULL,
  pr INTEGER NOT NULL,
  docket TEXT,
  body TEXT NOT NULL,        -- JSON
  updated_at TEXT NOT NULL
);
CREATE TABLE staged_images (  -- images the app put up and hasn't sent yet: let go of after a few days (images.rs)
  digest TEXT PRIMARY KEY,
  at TEXT NOT NULL
);
CREATE TABLE team_outbox (  -- entries signed for a workspace, sent in order (docs/teams.md)
  n INTEGER PRIMARY KEY AUTOINCREMENT,
  docket TEXT NOT NULL,
  id TEXT NOT NULL,          -- sha256:<hex> of envelope
  envelope TEXT NOT NULL,
  status TEXT NOT NULL,      -- queued | held (looks like a secret) | refused
  why TEXT,
  created_at TEXT NOT NULL
);
CREATE TABLE usage (  -- derived: each transcript's model calls by minute, kept after its tool prunes the file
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
  PRIMARY KEY (file, minute, provider, model)
);
INSERT INTO "dockets" VALUES('D-1',1,'{"id":"D-1","title":"Fix the flaky retry test","title_source":"person","status":"in_progress","protocol":"none","prompts":0,"turns":0,"notes":1,"created_at":"2026-12-12T18:14:03.308Z","updated_at":"2026-12-12T18:14:03.354Z","entries":3,"head":"8d94d2936bb1f2af79bc999d6dad60b39b9a92b11bee99228a9fa97eea673321","intent_versions":0,"fold":6}');
INSERT INTO "dockets" VALUES('D-2',2,'{"id":"D-2","title":"Cap webhook retries at three","title_source":"person","status":"todo","protocol":"none","prompts":0,"turns":0,"notes":0,"created_at":"2026-12-12T18:14:03.320Z","updated_at":"2026-12-12T18:14:03.342Z","entries":2,"head":"00563f2b67964387eac33bc8acb837bcd7a19fe6d16c93d8d59c117896b6518f","intent":{"body":"Retries stop after three tries, with backoff","source":"person","by":"you","at":"2026-12-12T18:14:03.342Z","seq":2},"intent_versions":1,"fold":6}');
INSERT INTO "entries" VALUES('D-1','local',1,'sha256:0e8bde8ec1fc208ceede212123ac26db261cd574362bb77fda05f334842d32ae','6ecba254ef2763650cef49ac7e4ee539bc9f4e915c36a68f78995f9ee358d114','open','2026-12-12T18:14:03.308Z','ed25519:13f07e75e7597c0d52b0308ed7ea8e3811fff528dc20bd4c6d1a6a5b72decc0c','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTEiLCJraW5kIjoib3BlbiIsImF0IjoiMjAyNi0xMi0xMlQxODoxNDowMy4zMDhaIiwiYWN0b3IiOnsidHlwZSI6InBlcnNvbiIsImlkIjoieW91In0sImJvZHkiOiJGaXggdGhlIGZsYWt5IHJldHJ5IHRlc3QiLCJkYXRhIjp7InByb3RvY29sIjoibm9uZSIsInRpdGxlX3NvdXJjZSI6InBlcnNvbiJ9fQ==","signatures":[{"keyid":"ed25519:13f07e75e7597c0d52b0308ed7ea8e3811fff528dc20bd4c6d1a6a5b72decc0c","sig":"Nb3iP0O7ryUBTjaouhFhVJjQupLWMz+Rc4sdGzIdTVbrcyyCzwpSEgiSRBzPVW7IGpE0Wkzh7/38sE2Nu5IcBg=="}]}',1,NULL);
INSERT INTO "entries" VALUES('D-2','local',1,'sha256:4a55a4a3a4e23c891f9299d722466cbfde0c812bb2e124226eabca03417cdce4','84bd673d18d9853237367e86811188e32fc2f822e47f3e93fd2f41aefcd7cbe3','open','2026-12-12T18:14:03.320Z','ed25519:13f07e75e7597c0d52b0308ed7ea8e3811fff528dc20bd4c6d1a6a5b72decc0c','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTIiLCJraW5kIjoib3BlbiIsImF0IjoiMjAyNi0xMi0xMlQxODoxNDowMy4zMjBaIiwiYWN0b3IiOnsidHlwZSI6InBlcnNvbiIsImlkIjoieW91In0sImJvZHkiOiJDYXAgd2ViaG9vayByZXRyaWVzIGF0IHRocmVlIiwiZGF0YSI6eyJwcm90b2NvbCI6Im5vbmUiLCJ0aXRsZV9zb3VyY2UiOiJwZXJzb24ifX0=","signatures":[{"keyid":"ed25519:13f07e75e7597c0d52b0308ed7ea8e3811fff528dc20bd4c6d1a6a5b72decc0c","sig":"rHoVK6Sv8250+mdkCyJyi4w4ZTQStCuoJkwxlK8asOxXJUMdnF0kmz/NkLq6F4ct502lETMubp3adbeJOgVABA=="}]}',2,NULL);
INSERT INTO "entries" VALUES('D-1','local',2,'sha256:1275266273f9cbdfe7d8d1478a08398e9fc3b115ed80fd912b5892a8c9894384','23a78882b1a02e68d415a7903b659787d27aed96f05db6daea9c5e7f8a6cce21','note','2026-12-12T18:14:03.331Z','ed25519:13f07e75e7597c0d52b0308ed7ea8e3811fff528dc20bd4c6d1a6a5b72decc0c','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTEiLCJraW5kIjoibm90ZSIsImF0IjoiMjAyNi0xMi0xMlQxODoxNDowMy4zMzFaIiwiYWN0b3IiOnsidHlwZSI6InBlcnNvbiIsImlkIjoieW91In0sImJvZHkiOiJUaGUgZmxha2UgaXMgdGhlIHRpbWVvdXQsIG5vdCB0aGUgcmV0cnkifQ==","signatures":[{"keyid":"ed25519:13f07e75e7597c0d52b0308ed7ea8e3811fff528dc20bd4c6d1a6a5b72decc0c","sig":"oYOIvHRLeX61avP3E81UUPoXVMPVKGwEyvZ6Ose3/FaRCDuRD4dtuu+gcQjVSs9EjWqa8W1JP8+jHxOliNUCBw=="}]}',3,NULL);
INSERT INTO "entries" VALUES('D-2','local',2,'sha256:7ce899ca10341f538161d08b08873746ce374a69fad7a2ec83bd1170388823d3','00563f2b67964387eac33bc8acb837bcd7a19fe6d16c93d8d59c117896b6518f','intent','2026-12-12T18:14:03.342Z','ed25519:13f07e75e7597c0d52b0308ed7ea8e3811fff528dc20bd4c6d1a6a5b72decc0c','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTIiLCJraW5kIjoiaW50ZW50IiwiYXQiOiIyMDI2LTEyLTEyVDE4OjE0OjAzLjM0MloiLCJhY3RvciI6eyJ0eXBlIjoicGVyc29uIiwiaWQiOiJ5b3UifSwiYm9keSI6IlJldHJpZXMgc3RvcCBhZnRlciB0aHJlZSB0cmllcywgd2l0aCBiYWNrb2ZmIiwiZGF0YSI6eyJzb3VyY2UiOiJwZXJzb24ifX0=","signatures":[{"keyid":"ed25519:13f07e75e7597c0d52b0308ed7ea8e3811fff528dc20bd4c6d1a6a5b72decc0c","sig":"jD8ndgLK/jsNeY45Yl0F1EETeHVI40aqc/XGkkBuo+aQlPQo0R11CmtYFwO/khpYeGXS0KmJ5/bYs1U1049iDA=="}]}',4,NULL);
INSERT INTO "entries" VALUES('D-1','local',3,'sha256:eaef85bfb4660cbc9fd142eed072555b7e03fcf108efa4b8e6a5d5fd13edd84d','8d94d2936bb1f2af79bc999d6dad60b39b9a92b11bee99228a9fa97eea673321','set','2026-12-12T18:14:03.354Z','ed25519:13f07e75e7597c0d52b0308ed7ea8e3811fff528dc20bd4c6d1a6a5b72decc0c','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTEiLCJraW5kIjoic2V0IiwiYXQiOiIyMDI2LTEyLTEyVDE4OjE0OjAzLjM1NFoiLCJhY3RvciI6eyJ0eXBlIjoicGVyc29uIiwiaWQiOiJ5b3UifSwiZGF0YSI6eyJzdGF0dXMiOiJpbl9wcm9ncmVzcyJ9fQ==","signatures":[{"keyid":"ed25519:13f07e75e7597c0d52b0308ed7ea8e3811fff528dc20bd4c6d1a6a5b72decc0c","sig":"NGZafjIaSG/xh6uR/3qD/Xen03zQbMpBtSgDI5IcNgZzmlQOZvF1WVvc0ZtLQwTcGPWivVOn2wgPidkSrnzTBg=="}]}',5,NULL);
INSERT INTO "entries_journal" VALUES(5);
INSERT INTO "keys" VALUES('ed25519:ce59750d2177efdfd916e98c4c156e4ea1074ba2e2ca335cf314cb1855e87555','hub','2026-12-12T18:14:03.154Z');
INSERT INTO "keys" VALUES('ed25519:13f07e75e7597c0d52b0308ed7ea8e3811fff528dc20bd4c6d1a6a5b72decc0c','owner','2026-12-12T18:14:03.154Z');
INSERT INTO "meta" VALUES('journal_id','114f821e4ebf17b7410c8f9115d05b90');
INSERT INTO "meta" VALUES('memory.roster','');
INSERT INTO "meta" VALUES('memory.version','5');
INSERT INTO "meta" VALUES('memory.entries','0');
INSERT INTO "meta" VALUES('docket_n','2');
CREATE INDEX entries_id ON entries(docket, id);
CREATE UNIQUE INDEX entries_journal_n ON entries(journal);
CREATE INDEX entries_kind ON entries(kind);
CREATE UNIQUE INDEX entries_seq ON entries(docket, seq);
CREATE INDEX fleet_typed_block ON fleet_typed(block);
CREATE INDEX fleet_work_docket ON fleet_work(docket);
CREATE INDEX fleet_writes_docket ON fleet_writes(docket);
CREATE INDEX memory_conflict ON memory(conflict) WHERE conflict IS NOT NULL;
CREATE INDEX memory_entry_repo ON memory_entry(repo);
CREATE INDEX memory_live ON memory(repo, expired_at);
CREATE INDEX memory_log_docket ON memory_log(docket);
CREATE INDEX memory_log_repo ON memory_log(repo);
CREATE INDEX memory_replaced ON memory(replaced_by);
CREATE INDEX messages_created ON messages(created_at);
CREATE INDEX messages_entry ON messages(entry);
CREATE INDEX messages_status ON messages(status);
CREATE INDEX messages_updated ON messages(updated_at);
CREATE INDEX prompt_queue_status ON prompt_queue(status);
CREATE INDEX usage_minute ON usage(minute);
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
CREATE TRIGGER entries_place AFTER INSERT ON entries WHEN NEW.journal IS NULL BEGIN
  UPDATE entries_journal SET n = n + 1;
  UPDATE entries SET
    journal = (SELECT n FROM entries_journal),
    node = CASE WHEN NEW.node = '' THEN COALESCE((SELECT v FROM meta WHERE k = 'fleet_node'), 'local') ELSE NEW.node END
  WHERE rowid = NEW.rowid;
END;
CREATE TABLE IF NOT EXISTS exec_workers (  -- every worker: embedded, enrolled hosts, sandboxes, basic hosts
  worker_id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,                      -- embedded | host | sandbox (a basic placement names the embedded worker, N7)
  label TEXT NOT NULL,
  key TEXT,                                -- ed25519:<hex>: embedded, host
  provider_id TEXT,                        -- sandbox
  sandbox TEXT,                            -- sandbox: the provider's stable id
  enrollment INTEGER NOT NULL,
  state TEXT NOT NULL,                     -- active | draining | revoked | quarantined
  grant_json TEXT NOT NULL,
  capabilities TEXT,                       -- last Capabilities, JSON
  boot_id TEXT,
  connection INTEGER NOT NULL DEFAULT 0,
  session_id TEXT,
  inventory_rev INTEGER NOT NULL DEFAULT 0,
  commands_acked INTEGER NOT NULL DEFAULT 0,
  last_seen_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS exec_workers_label ON exec_workers(label) WHERE state <> 'revoked';
CREATE TABLE IF NOT EXISTS exec_runs (
  run_id TEXT PRIMARY KEY,
  docket TEXT NOT NULL,
  ordinal INTEGER NOT NULL,                -- the n in D-12/rn
  role_kind TEXT NOT NULL,
  role_instance TEXT,                      -- NULL for agent
  spec TEXT NOT NULL,                      -- normalized RunSpec, canonical bytes
  spec_digest TEXT NOT NULL,
  policy TEXT NOT NULL,                    -- effective policy, JSON (§7.2)
  principal TEXT NOT NULL,                 -- the Submitter: owner | controller:review | controller:build
  origin TEXT NOT NULL,                    -- api | start | join | review | build
  made_docket INTEGER NOT NULL DEFAULT 0,  -- 1: the accept opened the docket
  desired TEXT NOT NULL,                   -- run | cancel
  status TEXT NOT NULL,                    -- RunStatus
  revision INTEGER NOT NULL,
  current_n INTEGER,
  queue_code TEXT,
  queue_text TEXT,
  queue_since TEXT,
  requeues INTEGER NOT NULL DEFAULT 0,
  outcome TEXT,
  parent_run TEXT,
  holds_role INTEGER NOT NULL DEFAULT 1,   -- 0 once ended or superseded: it gives up its role instance
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
COMMIT;
