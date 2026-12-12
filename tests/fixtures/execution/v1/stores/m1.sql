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
CREATE TABLE exec_activations (
  activation_id TEXT PRIMARY KEY,
  binding_id TEXT NOT NULL UNIQUE REFERENCES exec_bindings(binding_id), -- one activation per binding, ever
  run_id TEXT NOT NULL,
  n INTEGER NOT NULL,
  intent_revision INTEGER NOT NULL,
  state TEXT NOT NULL,                     -- issued | consumed | refused | fenced
  issued_at TEXT NOT NULL,
  settled_at TEXT
);
CREATE TABLE exec_allocations (
  run_id TEXT NOT NULL,
  n INTEGER NOT NULL,
  class TEXT NOT NULL,                     -- slot:<worker> (M1); permit:<account> (M3)
  amount INTEGER NOT NULL,
  state TEXT NOT NULL,                     -- provisional | claimed | released
  updated_at TEXT NOT NULL,
  PRIMARY KEY (run_id, n, class)
);
CREATE TABLE exec_attempts (
  run_id TEXT NOT NULL REFERENCES exec_runs(run_id),
  n INTEGER NOT NULL,
  worker_id TEXT REFERENCES exec_workers(worker_id),       -- NULL while a pool's offer is with its provider
  provider_id TEXT REFERENCES exec_providers(provider_id), -- a pool's
  enrollment INTEGER,
  boot_id TEXT,                            -- the boot that reserved it
  phase TEXT NOT NULL,                     -- AttemptPhase
  prior_phase TEXT,                        -- set exactly while unknown: the phase it left, A23's target (V7)
  reason TEXT,
  revision INTEGER NOT NULL,
  activation TEXT NOT NULL CHECK (activation IN ('required', 'not_required')),  -- N7
  kind TEXT NOT NULL CHECK (kind IN ('remote', 'embedded', 'basic', 'attached')),  -- AttemptKind: set by begin(), never changed (M1-A r1)
  held INTEGER NOT NULL DEFAULT 0,         -- V8: 1 while an attempt ended by mark_lost keeps its slot and workspace lock, until stop or absence proof
  offer_id TEXT UNIQUE,                    -- dispatched attempts only
  workspace_key TEXT,                      -- dispatched attempts only
  placement TEXT,                          -- PlacementNote, JSON
  obs_quality TEXT NOT NULL DEFAULT 'unknown',
  obs_reason TEXT,
  obs_at TEXT,
  outcome TEXT,
  end_reason TEXT,
  exit INTEGER,
  receipt TEXT,                            -- digest of the admitted receipt's blob
  ended_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (run_id, n),
  CHECK (worker_id IS NOT NULL OR (provider_id IS NOT NULL AND phase IN ('offered', 'ended'))),
  CHECK ((activation = 'required') = (offer_id IS NOT NULL AND workspace_key IS NOT NULL)),  -- N7
  CHECK ((activation = 'required') = (kind IN ('remote', 'embedded'))),  -- M1-A r1
  CHECK (held = 0 OR (phase = 'ended' AND outcome IS 'lost'))            -- V8
);
CREATE TABLE exec_audit (    -- owner actions on workers, providers and invites
  at TEXT NOT NULL,
  principal TEXT NOT NULL,
  action TEXT NOT NULL,                    -- invite | enroll | drain | undrain | revoke | resolve
  subject TEXT NOT NULL,
  reason TEXT
);
CREATE TABLE exec_bindings (
  binding_id TEXT PRIMARY KEY,
  run_id TEXT NOT NULL,
  n INTEGER NOT NULL,
  generation INTEGER NOT NULL,
  worker_id TEXT NOT NULL,
  runtime TEXT NOT NULL CHECK (runtime = 'rex'),
  instance TEXT NOT NULL,
  session TEXT,
  window TEXT,
  block TEXT,
  label TEXT NOT NULL,
  agent_session TEXT,
  activation TEXT NOT NULL CHECK (activation IN ('required', 'not_required')),  -- the attempt's (N7)
  correlation TEXT UNIQUE,                 -- dispatched attempts only
  state TEXT NOT NULL,                     -- pending | live | stale | released
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  FOREIGN KEY (run_id, n) REFERENCES exec_attempts(run_id, n),
  CHECK ((activation = 'required') = (correlation IS NOT NULL))  -- N7
);
CREATE TABLE exec_cursors (
  principal TEXT NOT NULL,
  stream TEXT NOT NULL,
  committed INTEGER NOT NULL,              -- highest contiguous seq admitted
  PRIMARY KEY (principal, stream)
);
CREATE TABLE exec_deliveries (
  delivery_id TEXT PRIMARY KEY,
  binding_id TEXT NOT NULL,
  generation INTEGER NOT NULL,
  kind TEXT NOT NULL,
  text_digest TEXT NOT NULL,
  state TEXT NOT NULL,                     -- queued | sent | delivered | refused | uncertain | stale
  disposition TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE TABLE exec_events (   -- every event taken or refused: dedupe and evidence
  principal TEXT NOT NULL,
  stream TEXT NOT NULL,                    -- attempt:<run>.<n> | principal
  seq INTEGER NOT NULL,
  event_id TEXT NOT NULL,
  digest TEXT NOT NULL,
  bytes TEXT NOT NULL,                     -- exact; M3 compaction may keep only digest
  disposition TEXT NOT NULL,               -- admitted | late | refused | conflict
  reason TEXT,                             -- V7: a ReasonCode. Refused: no_edge or ambiguous_edge (step()'s), or the failed check's; conflict: stream_conflict
  entry TEXT,                              -- the record entry it produced
  received_at TEXT NOT NULL,
  PRIMARY KEY (principal, stream, seq)
);
CREATE TABLE exec_invites (  -- one-use enrollment codes
  invite_id TEXT PRIMARY KEY,
  code_hash TEXT NOT NULL UNIQUE,          -- sha256 of the secret; the secret is never kept
  kind TEXT NOT NULL,                      -- host | provider
  label TEXT NOT NULL,
  grant_json TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  used_at TEXT,
  used_by TEXT,                            -- the worker or provider id it made
  created_at TEXT NOT NULL
);
CREATE TABLE exec_outbox (   -- commands to a principal, kept until acked
  principal TEXT NOT NULL,                 -- worker:<id> | provider:<id>
  cmd_seq INTEGER NOT NULL,
  command_id TEXT NOT NULL UNIQUE,
  lane TEXT NOT NULL,
  run_id TEXT,
  n INTEGER,
  body TEXT NOT NULL,                      -- the WireCommand, JSON
  state TEXT NOT NULL,                     -- pending | acked | void
  created_at TEXT NOT NULL,
  PRIMARY KEY (principal, cmd_seq)
);
CREATE TABLE exec_owner_commands (  -- command-ID idempotency for run and worker commands
  principal TEXT NOT NULL,
  command_id TEXT NOT NULL,
  subject TEXT NOT NULL,                   -- run:<id> | worker:<id>
  digest TEXT NOT NULL,                    -- of the command body
  response TEXT NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (principal, command_id)
);
CREATE TABLE exec_providers (
  provider_id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,                      -- yard
  label TEXT NOT NULL UNIQUE,
  key TEXT NOT NULL UNIQUE,
  enrollment INTEGER NOT NULL,
  state TEXT NOT NULL,
  grant_json TEXT NOT NULL,
  pools TEXT,                              -- last PoolOffer list, JSON
  session_id TEXT,
  connection INTEGER NOT NULL DEFAULT 0,
  commands_acked INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE TABLE exec_receipts (
  run_id TEXT NOT NULL,
  n INTEGER NOT NULL,
  digest TEXT NOT NULL,                    -- its blob in `blobs`
  worker_id TEXT NOT NULL,
  outcome TEXT NOT NULL,
  disposition TEXT NOT NULL,               -- admitted | late
  entry TEXT,
  at TEXT NOT NULL,
  PRIMARY KEY (run_id, n, digest)
);
CREATE TABLE exec_record_outbox (
  seq INTEGER PRIMARY KEY,                 -- the order they're drained in
  docket TEXT NOT NULL,
  kind TEXT NOT NULL,                      -- release | observed | set | note
  body TEXT,                               -- a note's text
  data TEXT NOT NULL,                      -- the entry's data, JSON, as it would have been signed
  blobs TEXT,                              -- JSON list of blob digests it names (a receipt), already in `blobs`
  run_id TEXT NOT NULL,
  n INTEGER,                               -- the attempt; NULL for a run's own entry (R2)
  queued_at TEXT NOT NULL
);
CREATE TABLE exec_requests (  -- request-ID idempotency
  principal TEXT NOT NULL,
  request_id TEXT NOT NULL,
  spec_digest TEXT NOT NULL,
  run_id TEXT NOT NULL REFERENCES exec_runs(run_id),
  response TEXT NOT NULL,                  -- the original 202 body, exact bytes
  created_at TEXT NOT NULL,
  PRIMARY KEY (principal, request_id)
);
CREATE TABLE exec_runs (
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
CREATE TABLE exec_runtimes (  -- one driver per runtime installation (I06)
  runtime TEXT NOT NULL CHECK (runtime = 'rex'),  -- Rex only (§1)
  instance TEXT NOT NULL,                  -- RuntimeCap::instance: Rex's server.status.host_id (B5)
  worker_id TEXT NOT NULL REFERENCES exec_workers(worker_id),
  seen_at TEXT NOT NULL,
  PRIMARY KEY (runtime, instance)
);
CREATE TABLE exec_tokens (   -- M2: run-scoped wh credentials
  token_id TEXT PRIMARY KEY,
  hash TEXT NOT NULL UNIQUE,               -- sha256 of the secret
  run_id TEXT NOT NULL,
  n INTEGER NOT NULL,
  binding_id TEXT NOT NULL,
  generation INTEGER NOT NULL,
  scope TEXT NOT NULL,                     -- RunScope, JSON
  expires_at TEXT NOT NULL,
  claimed_at TEXT,
  revoked_at TEXT
);
CREATE TABLE exec_workers (  -- every worker: embedded, enrolled hosts, sandboxes, basic hosts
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
INSERT INTO "dockets" VALUES('D-1',1,'{"id":"D-1","title":"Run 1","title_source":"person","status":"in_progress","protocol":"agent","prompts":0,"turns":0,"notes":0,"created_at":"2026-12-12T18:04:11.120Z","updated_at":"2026-12-12T18:04:11.120Z","entries":2,"head":"ed923b6b4534ee3ae1b9caaec91a2422d5d9c7904f6c87edcca922d19c7ca7e7","intent_versions":0,"fold":6}');
INSERT INTO "dockets" VALUES('D-2',2,'{"id":"D-2","title":"Run 2","title_source":"person","status":"in_progress","protocol":"agent","prompts":0,"turns":0,"notes":0,"created_at":"2026-12-12T18:04:11.120Z","updated_at":"2026-12-12T18:04:11.120Z","entries":2,"head":"abbcfa028d5d182577c4d03c0372f277b704beaa55376f6cb7cd430bf869983f","intent_versions":0,"fold":6}');
INSERT INTO "dockets" VALUES('D-3',3,'{"id":"D-3","title":"Run 3","title_source":"person","status":"in_progress","protocol":"agent","prompts":0,"turns":0,"notes":0,"created_at":"2026-12-12T18:04:11.120Z","updated_at":"2026-12-12T18:04:11.120Z","entries":2,"head":"30df035fdedf7682c2605de30b9e9cd39a7d4b302957ef2784c17dc59f7fa776","intent_versions":0,"fold":6}');
INSERT INTO "dockets" VALUES('D-4',4,'{"id":"D-4","title":"Run 4","title_source":"person","status":"in_progress","protocol":"agent","prompts":0,"turns":0,"notes":0,"created_at":"2026-12-12T18:04:11.120Z","updated_at":"2026-12-12T18:04:11.120Z","entries":2,"head":"bd6c2d9b8313cc991e43b1a46020d8f7b7ec55e2b06aef6e430e2f17df034f50","intent_versions":0,"fold":6}');
INSERT INTO "dockets" VALUES('D-5',5,'{"id":"D-5","title":"Run 5","title_source":"person","status":"in_progress","protocol":"agent","prompts":0,"turns":0,"notes":0,"created_at":"2026-12-12T18:04:11.120Z","updated_at":"2026-12-12T18:04:11.120Z","entries":2,"head":"0cd61c37a112c210ded6cda288d18bfc6b00a37a5bf923b893cad2a40cc3a365","intent_versions":0,"fold":6}');
INSERT INTO "dockets" VALUES('D-6',6,'{"id":"D-6","title":"Run 6","title_source":"person","status":"in_progress","protocol":"agent","prompts":0,"turns":0,"notes":0,"created_at":"2026-12-12T18:04:11.120Z","updated_at":"2026-12-12T18:04:11.120Z","entries":2,"head":"a52972e0aa70f8ee5d3cb6d63901502d8a6e8dadc8cc9f698ad8bad0219c40b8","intent_versions":0,"fold":6}');
INSERT INTO "dockets" VALUES('D-7',7,'{"id":"D-7","title":"Run 7","title_source":"person","status":"in_progress","protocol":"agent","prompts":0,"turns":0,"notes":0,"created_at":"2026-12-12T18:04:11.120Z","updated_at":"2026-12-12T18:04:11.120Z","entries":2,"head":"3f28f65962baab2fe1faff2906bc6d18c02fc46ccabb93fbf0c958686609f0ab","intent_versions":0,"fold":6}');
INSERT INTO "dockets" VALUES('D-8',8,'{"id":"D-8","title":"Run 8","title_source":"person","status":"in_progress","protocol":"agent","prompts":0,"turns":0,"notes":0,"created_at":"2026-12-12T18:04:11.120Z","updated_at":"2026-12-12T18:04:11.120Z","entries":2,"head":"287fcdf7c9f10ba12ba6b89bb66ceaee0764311edf94e12e2310ee0c09044118","intent_versions":0,"fold":6}');
INSERT INTO "dockets" VALUES('D-9',9,'{"id":"D-9","title":"Run 9","title_source":"person","status":"in_progress","protocol":"agent","prompts":0,"turns":0,"notes":0,"created_at":"2026-12-12T18:04:11.120Z","updated_at":"2026-12-12T18:04:11.120Z","entries":2,"head":"a6d1347e899d26eecc1e2252a8f31b415f72da15e653e375b0fb9d74012eb0bd","intent_versions":0,"fold":6}');
INSERT INTO "dockets" VALUES('D-10',10,'{"id":"D-10","title":"Run 10","title_source":"person","status":"in_progress","protocol":"agent","prompts":0,"turns":0,"notes":0,"created_at":"2026-12-12T18:04:11.120Z","updated_at":"2026-12-12T18:04:11.120Z","entries":2,"head":"533afd47b78654fec25eabfc53f348edc2eaa9138059853e84866dd0a984525c","intent_versions":0,"fold":6}');
INSERT INTO "dockets" VALUES('D-11',11,'{"id":"D-11","title":"Run 11","title_source":"person","status":"in_progress","protocol":"agent","prompts":0,"turns":0,"notes":0,"created_at":"2026-12-12T18:04:11.120Z","updated_at":"2026-12-12T18:04:11.120Z","entries":2,"head":"b3e4071d719e762395c3e332f3e9a13ba1cb92af04455d05959caeb870d9483b","intent_versions":0,"fold":6}');
INSERT INTO "dockets" VALUES('D-12',12,'{"id":"D-12","title":"Run 12","title_source":"person","status":"in_progress","protocol":"agent","prompts":0,"turns":0,"notes":0,"created_at":"2026-12-12T18:04:11.120Z","updated_at":"2026-12-12T18:04:11.120Z","entries":2,"head":"7b6b3a856ad8d3d5f7b11fe0d5a558a39f0fae7e2ae45b2478c35faaf5bafa0e","intent_versions":0,"fold":6}');
INSERT INTO "entries" VALUES('D-1','local',1,'sha256:fab24d159ba2b31402ea831ff6764dd02d8ff94b5587641902bf547469eaa9d3','ff1135f00b71be71fa0153901bf3f7be69b1505aa6c64bf47db471c286d65e9a','open','2026-12-12T18:04:11.120Z','ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTEiLCJraW5kIjoib3BlbiIsImF0IjoiMjAyNi0xMi0xMlQxODowNDoxMS4xMjBaIiwiYWN0b3IiOnsidHlwZSI6Imh1YiIsImlkIjoiaHViQGxvY2FsIn0sImJvZHkiOiJSdW4gMSIsImRhdGEiOnsicHJvdG9jb2wiOiJhZ2VudCJ9fQ==","signatures":[{"keyid":"ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618","sig":"CtBUmLk9kAWyUsNkPdhQV4BVSdwYBVZwOe3yriRU1kKxoGeJFQ5PKuPbt+rJQOlatviUggoZNKHabSNz+7o1Cw=="}]}',1,NULL);
INSERT INTO "entries" VALUES('D-1','local',2,'sha256:4996a92d20926bfc324aa04520833b6ea040b6631e3bc84ae82fb3f405fd904e','ed923b6b4534ee3ae1b9caaec91a2422d5d9c7904f6c87edcca922d19c7ca7e7','observed','2026-12-12T18:04:11.120Z','ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTEiLCJraW5kIjoib2JzZXJ2ZWQiLCJhdCI6IjIwMjYtMTItMTJUMTg6MDQ6MTEuMTIwWiIsImFjdG9yIjp7InR5cGUiOiJodWIiLCJpZCI6Imh1YkBsb2NhbCJ9LCJkYXRhIjp7IndoYXQiOiJydW4iLCJ2IjoxLCJldmVudCI6InJlcXVlc3RlZCIsInJ1biI6IjAxMDEwMTAxMDEwMTAxMDEwMTAxMDEwMTAxMDEwMTAxIn19","signatures":[{"keyid":"ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618","sig":"11xPUEC/6g45PVFzJIIuPX1JEJC3fUnsxYbzGRqypmSPqR633NCaZhvXk5gVnV9NuPUHRhSIB5t1syLCxzPWCQ=="}]}',2,NULL);
INSERT INTO "entries" VALUES('D-2','local',1,'sha256:772338c74298e2e06a4def7b09ff73be4a41cca87f50ed6da4f45fc7d24bee4e','96d1babb7541f4d25eceea68dac6664044cbfe7baf97f7816b49e8556e4cd85d','open','2026-12-12T18:04:11.120Z','ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTIiLCJraW5kIjoib3BlbiIsImF0IjoiMjAyNi0xMi0xMlQxODowNDoxMS4xMjBaIiwiYWN0b3IiOnsidHlwZSI6Imh1YiIsImlkIjoiaHViQGxvY2FsIn0sImJvZHkiOiJSdW4gMiIsImRhdGEiOnsicHJvdG9jb2wiOiJhZ2VudCJ9fQ==","signatures":[{"keyid":"ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618","sig":"oZ9HHnFF+x4emRkyU5+zOUt3ipsPmHPoz02PT0y+KVQYtHE9OXxv8u177D/DNVdGtHAc3jLIxC2m8qhDiuoFAw=="}]}',3,NULL);
INSERT INTO "entries" VALUES('D-2','local',2,'sha256:ccc6bb5fff9f5d9de7c2a0c96e3515787aa1412fbdafe15403fe0c213c24423b','abbcfa028d5d182577c4d03c0372f277b704beaa55376f6cb7cd430bf869983f','observed','2026-12-12T18:04:11.120Z','ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTIiLCJraW5kIjoib2JzZXJ2ZWQiLCJhdCI6IjIwMjYtMTItMTJUMTg6MDQ6MTEuMTIwWiIsImFjdG9yIjp7InR5cGUiOiJodWIiLCJpZCI6Imh1YkBsb2NhbCJ9LCJkYXRhIjp7IndoYXQiOiJydW4iLCJ2IjoxLCJldmVudCI6InJlcXVlc3RlZCIsInJ1biI6IjAyMDIwMjAyMDIwMjAyMDIwMjAyMDIwMjAyMDIwMjAyIn19","signatures":[{"keyid":"ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618","sig":"BZ8v3q23ljsb/QUvfQaENooNrQuZ3LqLq4+tqcwHjU23UTFSm8WHJ16bOnVYeLtZsn9s6z79/ZRypAk/TWaeDQ=="}]}',4,NULL);
INSERT INTO "entries" VALUES('D-3','local',1,'sha256:7f26bb73c6ad5bf61d9726bca9f95eabc0c49eceb806c4de1ab943e69304c06d','91a57b7e8e8f3f60ce46a199608cc1167f2ff7ff7f2ad0f5e03cccb20a971e42','open','2026-12-12T18:04:11.120Z','ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTMiLCJraW5kIjoib3BlbiIsImF0IjoiMjAyNi0xMi0xMlQxODowNDoxMS4xMjBaIiwiYWN0b3IiOnsidHlwZSI6Imh1YiIsImlkIjoiaHViQGxvY2FsIn0sImJvZHkiOiJSdW4gMyIsImRhdGEiOnsicHJvdG9jb2wiOiJhZ2VudCJ9fQ==","signatures":[{"keyid":"ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618","sig":"G1WIVmDWdKov+O9zy1f9QAar+a/9AiZioZaS/HeKnQirtgNIvRJjAW5gS96nektUHn2C3VoXjtuo5jHRpUNYBA=="}]}',5,NULL);
INSERT INTO "entries" VALUES('D-3','local',2,'sha256:1a77882b86836616ff3311624892467d941a7b8dbf24d771a18eb05ef713c61a','30df035fdedf7682c2605de30b9e9cd39a7d4b302957ef2784c17dc59f7fa776','observed','2026-12-12T18:04:11.120Z','ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTMiLCJraW5kIjoib2JzZXJ2ZWQiLCJhdCI6IjIwMjYtMTItMTJUMTg6MDQ6MTEuMTIwWiIsImFjdG9yIjp7InR5cGUiOiJodWIiLCJpZCI6Imh1YkBsb2NhbCJ9LCJkYXRhIjp7IndoYXQiOiJydW4iLCJ2IjoxLCJldmVudCI6InJlcXVlc3RlZCIsInJ1biI6IjAzMDMwMzAzMDMwMzAzMDMwMzAzMDMwMzAzMDMwMzAzIn19","signatures":[{"keyid":"ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618","sig":"q4OqIfnM2O/3jtoWfILhLPLryIl05RcbXOesNa0vUIbREk3r3+9iUq/pSJi1LIdOKbc3zJ/BaCmvwqiRXxiJDw=="}]}',6,NULL);
INSERT INTO "entries" VALUES('D-4','local',1,'sha256:d35002e081ccec6a7914aac7503270a585d1be2b3e521590c248ad50f6a5f63b','5b056fa892914a72d4d09aecb21b67dc3123dac48a03ad856b59698ac4eb128a','open','2026-12-12T18:04:11.120Z','ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTQiLCJraW5kIjoib3BlbiIsImF0IjoiMjAyNi0xMi0xMlQxODowNDoxMS4xMjBaIiwiYWN0b3IiOnsidHlwZSI6Imh1YiIsImlkIjoiaHViQGxvY2FsIn0sImJvZHkiOiJSdW4gNCIsImRhdGEiOnsicHJvdG9jb2wiOiJhZ2VudCJ9fQ==","signatures":[{"keyid":"ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618","sig":"SPBq5D6dxQs+s+ykrQuLP2ERb/A4ORVBF4HqdmQuuxnAMdFDz+/upWoTr++BItW/gJ3rse1wbTlIHrnmMW1pBg=="}]}',7,NULL);
INSERT INTO "entries" VALUES('D-4','local',2,'sha256:a61dbe7fb1675d27d1a812a799e329e29b5a407d06b53b54c3c122ee4b1f6b30','bd6c2d9b8313cc991e43b1a46020d8f7b7ec55e2b06aef6e430e2f17df034f50','observed','2026-12-12T18:04:11.120Z','ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTQiLCJraW5kIjoib2JzZXJ2ZWQiLCJhdCI6IjIwMjYtMTItMTJUMTg6MDQ6MTEuMTIwWiIsImFjdG9yIjp7InR5cGUiOiJodWIiLCJpZCI6Imh1YkBsb2NhbCJ9LCJkYXRhIjp7IndoYXQiOiJydW4iLCJ2IjoxLCJldmVudCI6InJlcXVlc3RlZCIsInJ1biI6IjA0MDQwNDA0MDQwNDA0MDQwNDA0MDQwNDA0MDQwNDA0In19","signatures":[{"keyid":"ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618","sig":"NJ8jnMj5tIQWARlJshiXXcuyaN6w33ZfrmOO84b3npjNE2hCYaya55wYb/dVljTYRG4zWTr6uxFm2FXGR9HDCw=="}]}',8,NULL);
INSERT INTO "entries" VALUES('D-5','local',1,'sha256:ada14636891457ce63990d111db1cbe334dbaa14693f04434dee2664a5803018','c8318412c907fe02f68c2dcbbc497f6bfee92a2ad7f3ccd015396a9f5962830a','open','2026-12-12T18:04:11.120Z','ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTUiLCJraW5kIjoib3BlbiIsImF0IjoiMjAyNi0xMi0xMlQxODowNDoxMS4xMjBaIiwiYWN0b3IiOnsidHlwZSI6Imh1YiIsImlkIjoiaHViQGxvY2FsIn0sImJvZHkiOiJSdW4gNSIsImRhdGEiOnsicHJvdG9jb2wiOiJhZ2VudCJ9fQ==","signatures":[{"keyid":"ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618","sig":"DJWdzoMKxQ7o83q3E60m22B9p2YoHnnYvK4SJGdTOBi/QRwxA6eNw4cODjDsU0OaEov1kOb6JIVI+kAVyDULBA=="}]}',9,NULL);
INSERT INTO "entries" VALUES('D-5','local',2,'sha256:e284986c6fdbf809e95e222e7fbc9aa02ec45e4000ed98606f1317cb771215f7','0cd61c37a112c210ded6cda288d18bfc6b00a37a5bf923b893cad2a40cc3a365','observed','2026-12-12T18:04:11.120Z','ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTUiLCJraW5kIjoib2JzZXJ2ZWQiLCJhdCI6IjIwMjYtMTItMTJUMTg6MDQ6MTEuMTIwWiIsImFjdG9yIjp7InR5cGUiOiJodWIiLCJpZCI6Imh1YkBsb2NhbCJ9LCJkYXRhIjp7IndoYXQiOiJydW4iLCJ2IjoxLCJldmVudCI6InJlcXVlc3RlZCIsInJ1biI6IjA1MDUwNTA1MDUwNTA1MDUwNTA1MDUwNTA1MDUwNTA1In19","signatures":[{"keyid":"ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618","sig":"gSYfMn/qH0INAYXA96uLYjhWuTph1q16i6RrGfyaXsZhVZ6D+nvdcnfYZzbcvTx1Zr3xkJ1VEG5MB6B2KK6yAQ=="}]}',10,NULL);
INSERT INTO "entries" VALUES('D-6','local',1,'sha256:4b49c24ee82d190cc9fc211133313f5003f21dd51378bc03339a7fe0cdf340c3','efee768e24676f6304f3279a651048c532bc94d28b8202d0069ab1d5e3dde1a6','open','2026-12-12T18:04:11.120Z','ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTYiLCJraW5kIjoib3BlbiIsImF0IjoiMjAyNi0xMi0xMlQxODowNDoxMS4xMjBaIiwiYWN0b3IiOnsidHlwZSI6Imh1YiIsImlkIjoiaHViQGxvY2FsIn0sImJvZHkiOiJSdW4gNiIsImRhdGEiOnsicHJvdG9jb2wiOiJhZ2VudCJ9fQ==","signatures":[{"keyid":"ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618","sig":"EMfPakbbRYmuWGHROhMn68cX/NJ2Kygy0qAR1DcHutKlXDmaDHzYwAAmD8AeX/j2WTHU1mKpgBRAztmuZ8PhDw=="}]}',11,NULL);
INSERT INTO "entries" VALUES('D-6','local',2,'sha256:97c5c472318d4924815437aa339849beeb763c1065f07a3a0e37b47616b1b7b0','a52972e0aa70f8ee5d3cb6d63901502d8a6e8dadc8cc9f698ad8bad0219c40b8','observed','2026-12-12T18:04:11.120Z','ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTYiLCJraW5kIjoib2JzZXJ2ZWQiLCJhdCI6IjIwMjYtMTItMTJUMTg6MDQ6MTEuMTIwWiIsImFjdG9yIjp7InR5cGUiOiJodWIiLCJpZCI6Imh1YkBsb2NhbCJ9LCJkYXRhIjp7IndoYXQiOiJydW4iLCJ2IjoxLCJldmVudCI6InJlcXVlc3RlZCIsInJ1biI6IjA2MDYwNjA2MDYwNjA2MDYwNjA2MDYwNjA2MDYwNjA2In19","signatures":[{"keyid":"ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618","sig":"w0YxdQENXL5aa++d63xmWHQZdTj2/l88tN58MsHsO2rCrt0YQ/VL2Zp5dSJj+wxzIvr+bopXdp7TSaXlAW1JBg=="}]}',12,NULL);
INSERT INTO "entries" VALUES('D-7','local',1,'sha256:a9e183c9e066c67d3871b10e4735c208e9c8fc022263ee2882ae3348b2b1a4fb','74a6a054166bc4dea752a831411f0056c363f1c8a0820b0e2b005c585029be26','open','2026-12-12T18:04:11.120Z','ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTciLCJraW5kIjoib3BlbiIsImF0IjoiMjAyNi0xMi0xMlQxODowNDoxMS4xMjBaIiwiYWN0b3IiOnsidHlwZSI6Imh1YiIsImlkIjoiaHViQGxvY2FsIn0sImJvZHkiOiJSdW4gNyIsImRhdGEiOnsicHJvdG9jb2wiOiJhZ2VudCJ9fQ==","signatures":[{"keyid":"ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618","sig":"AlODwn7xkk523EmxQg2EgfSi0VMnDhcElPTBuauLwvdk+FrwzUz1uo77t5LdUgc/NlTpO07hN+Xd8YASrURSAQ=="}]}',13,NULL);
INSERT INTO "entries" VALUES('D-7','local',2,'sha256:fdc2156866642c4c61e676143ab359ea90e3b25777557f5447338b084e2787f6','3f28f65962baab2fe1faff2906bc6d18c02fc46ccabb93fbf0c958686609f0ab','observed','2026-12-12T18:04:11.120Z','ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTciLCJraW5kIjoib2JzZXJ2ZWQiLCJhdCI6IjIwMjYtMTItMTJUMTg6MDQ6MTEuMTIwWiIsImFjdG9yIjp7InR5cGUiOiJodWIiLCJpZCI6Imh1YkBsb2NhbCJ9LCJkYXRhIjp7IndoYXQiOiJydW4iLCJ2IjoxLCJldmVudCI6InJlcXVlc3RlZCIsInJ1biI6IjA3MDcwNzA3MDcwNzA3MDcwNzA3MDcwNzA3MDcwNzA3In19","signatures":[{"keyid":"ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618","sig":"S4eFHtB4uVJxAzYvb/xg5Iw8dk0AYUtzA4CWJlTbBMIsWW9l546dh9Ns1h+6GYTI+GJryxVyOkQ4d1BjTFCMAQ=="}]}',14,NULL);
INSERT INTO "entries" VALUES('D-8','local',1,'sha256:382f13535f871db4a5ea99ec359157eb97bc0eee05ea65b3252aef82e0207af5','2ce823c57b39a067581aaec03a745f2e8c8fbff86423fdc5e0400ca0a69a85bf','open','2026-12-12T18:04:11.120Z','ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTgiLCJraW5kIjoib3BlbiIsImF0IjoiMjAyNi0xMi0xMlQxODowNDoxMS4xMjBaIiwiYWN0b3IiOnsidHlwZSI6Imh1YiIsImlkIjoiaHViQGxvY2FsIn0sImJvZHkiOiJSdW4gOCIsImRhdGEiOnsicHJvdG9jb2wiOiJhZ2VudCJ9fQ==","signatures":[{"keyid":"ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618","sig":"oc4jqkAwuzEZbjLoXy+5GdtilrIeuUDhmBcoOW1MTMhrVHozAWeZWymO11ev/fa6aV2WYZGhQLYQex4pHQ/qAQ=="}]}',15,NULL);
INSERT INTO "entries" VALUES('D-8','local',2,'sha256:10e4aaa4eca6717318bae54f1b25e9174b2e6e7b1676b38d4f4973c6871fc9f0','287fcdf7c9f10ba12ba6b89bb66ceaee0764311edf94e12e2310ee0c09044118','observed','2026-12-12T18:04:11.120Z','ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTgiLCJraW5kIjoib2JzZXJ2ZWQiLCJhdCI6IjIwMjYtMTItMTJUMTg6MDQ6MTEuMTIwWiIsImFjdG9yIjp7InR5cGUiOiJodWIiLCJpZCI6Imh1YkBsb2NhbCJ9LCJkYXRhIjp7IndoYXQiOiJydW4iLCJ2IjoxLCJldmVudCI6InJlcXVlc3RlZCIsInJ1biI6IjA4MDgwODA4MDgwODA4MDgwODA4MDgwODA4MDgwODA4In19","signatures":[{"keyid":"ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618","sig":"4Vs7C5eKLB9vtnlMhQpKnZTZ9Yn2qWOOSzG4rdDQmuL1TTG+l58JTIXW07IjGG2rxVnqRQCTPxkA8iQwlLfOCA=="}]}',16,NULL);
INSERT INTO "entries" VALUES('D-9','local',1,'sha256:e7e7b2e25654227dc7552620b5c7311eae1459bca3f2c69a4e1f7a7d12755507','ec0317ee41f1cfb7d30b12d23add1cd89a8f892b72592201d7277be1e7c1f1f1','open','2026-12-12T18:04:11.120Z','ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTkiLCJraW5kIjoib3BlbiIsImF0IjoiMjAyNi0xMi0xMlQxODowNDoxMS4xMjBaIiwiYWN0b3IiOnsidHlwZSI6Imh1YiIsImlkIjoiaHViQGxvY2FsIn0sImJvZHkiOiJSdW4gOSIsImRhdGEiOnsicHJvdG9jb2wiOiJhZ2VudCJ9fQ==","signatures":[{"keyid":"ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618","sig":"ebFUrgde91uhJFjENvpQ5d4F6BN9LSOFKxS/Ygh0Dwoqfst5S/P4no7HAZXk7aXt0Q9cLfpb6bO8G716Afw7CA=="}]}',17,NULL);
INSERT INTO "entries" VALUES('D-9','local',2,'sha256:ef4fb80eb06a48a58936754c61597cd2ae37b5c132b0b0dff23ce3c792a6863c','a6d1347e899d26eecc1e2252a8f31b415f72da15e653e375b0fb9d74012eb0bd','observed','2026-12-12T18:04:11.120Z','ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTkiLCJraW5kIjoib2JzZXJ2ZWQiLCJhdCI6IjIwMjYtMTItMTJUMTg6MDQ6MTEuMTIwWiIsImFjdG9yIjp7InR5cGUiOiJodWIiLCJpZCI6Imh1YkBsb2NhbCJ9LCJkYXRhIjp7IndoYXQiOiJydW4iLCJ2IjoxLCJldmVudCI6InJlcXVlc3RlZCIsInJ1biI6IjA5MDkwOTA5MDkwOTA5MDkwOTA5MDkwOTA5MDkwOTA5In19","signatures":[{"keyid":"ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618","sig":"fpnXPjkL53DAEhZYSInpN9oC5Pf5+x6PJRMwanCnWc8m5c2O7QwQojwPssne0jHxHcC7ZrFMS3Thye9Xl75vBg=="}]}',18,NULL);
INSERT INTO "entries" VALUES('D-10','local',1,'sha256:b8c8b16bde84d6ad404596142c72998ad7317c5514a1a457e0137250c8a245f5','cb3f9bbb93a11d8f6602c5dc3634b562ee1d722dcf44da1d06a112aea2079b38','open','2026-12-12T18:04:11.120Z','ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTEwIiwia2luZCI6Im9wZW4iLCJhdCI6IjIwMjYtMTItMTJUMTg6MDQ6MTEuMTIwWiIsImFjdG9yIjp7InR5cGUiOiJodWIiLCJpZCI6Imh1YkBsb2NhbCJ9LCJib2R5IjoiUnVuIDEwIiwiZGF0YSI6eyJwcm90b2NvbCI6ImFnZW50In19","signatures":[{"keyid":"ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618","sig":"27Zfn7sPXW7MEW2kz+BBucvSGdq6l65zLuZ+VULFazPhh66Wck+J8dUJOFCCcVSnNKxrIU16bbYN1GwljlvrAw=="}]}',19,NULL);
INSERT INTO "entries" VALUES('D-10','local',2,'sha256:1b501ea6fba57059f9ce4a85caaf57f521886614e534d798c618bb9227eb209a','533afd47b78654fec25eabfc53f348edc2eaa9138059853e84866dd0a984525c','observed','2026-12-12T18:04:11.120Z','ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTEwIiwia2luZCI6Im9ic2VydmVkIiwiYXQiOiIyMDI2LTEyLTEyVDE4OjA0OjExLjEyMFoiLCJhY3RvciI6eyJ0eXBlIjoiaHViIiwiaWQiOiJodWJAbG9jYWwifSwiZGF0YSI6eyJ3aGF0IjoicnVuIiwidiI6MSwiZXZlbnQiOiJyZXF1ZXN0ZWQiLCJydW4iOiIwYTBhMGEwYTBhMGEwYTBhMGEwYTBhMGEwYTBhMGEwYSJ9fQ==","signatures":[{"keyid":"ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618","sig":"Bd574Pcdb13zT37KEGNTbsKjBtlrhK9DyQqKTBAqlFgdXjAHjjj/PVljsmBDiBmFJkRjgixgswpnS+MoekpiCA=="}]}',20,NULL);
INSERT INTO "entries" VALUES('D-11','local',1,'sha256:cd18280b4ff908c50a3fefdec5704f7160666ac14777ecc2d8301d11e66dd249','07b5437d5f98a7c210a839217c94f76c31a5bc507078c21cabfa1fc4fc8b2d23','open','2026-12-12T18:04:11.120Z','ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTExIiwia2luZCI6Im9wZW4iLCJhdCI6IjIwMjYtMTItMTJUMTg6MDQ6MTEuMTIwWiIsImFjdG9yIjp7InR5cGUiOiJodWIiLCJpZCI6Imh1YkBsb2NhbCJ9LCJib2R5IjoiUnVuIDExIiwiZGF0YSI6eyJwcm90b2NvbCI6ImFnZW50In19","signatures":[{"keyid":"ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618","sig":"oLCX7K2W2XoybfeMRBDlEpEapsKT6utJbvmeLGrfHbFT0db6lFnMmO8lNJ3X9ADHjSrFHu4L+aHivsbUSh6jBQ=="}]}',21,NULL);
INSERT INTO "entries" VALUES('D-11','local',2,'sha256:66ffe4d1224b03d764a45ac01cfcae9daf71d9afb2c15474302eabd1511915e1','b3e4071d719e762395c3e332f3e9a13ba1cb92af04455d05959caeb870d9483b','observed','2026-12-12T18:04:11.120Z','ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTExIiwia2luZCI6Im9ic2VydmVkIiwiYXQiOiIyMDI2LTEyLTEyVDE4OjA0OjExLjEyMFoiLCJhY3RvciI6eyJ0eXBlIjoiaHViIiwiaWQiOiJodWJAbG9jYWwifSwiZGF0YSI6eyJ3aGF0IjoicnVuIiwidiI6MSwiZXZlbnQiOiJyZXF1ZXN0ZWQiLCJydW4iOiIwYjBiMGIwYjBiMGIwYjBiMGIwYjBiMGIwYjBiMGIwYiJ9fQ==","signatures":[{"keyid":"ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618","sig":"cXgv8QNk2T7X+il5KTCUp2th5zPM6s5SOqo1cBiliP9L+hiAZLFOLPtDvuZdrq8XGWaRfuGDGplU5HWZNPSyBA=="}]}',22,NULL);
INSERT INTO "entries" VALUES('D-12','local',1,'sha256:91e8f158aeabf1d61a03766ea137a556fb0308643034e92a236dd90f743f48ca','be8e2b2697082c3e8b523964f98ab1f99c683b7d40c6620730129fe8c57802da','open','2026-12-12T18:04:11.120Z','ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTEyIiwia2luZCI6Im9wZW4iLCJhdCI6IjIwMjYtMTItMTJUMTg6MDQ6MTEuMTIwWiIsImFjdG9yIjp7InR5cGUiOiJodWIiLCJpZCI6Imh1YkBsb2NhbCJ9LCJib2R5IjoiUnVuIDEyIiwiZGF0YSI6eyJwcm90b2NvbCI6ImFnZW50In19","signatures":[{"keyid":"ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618","sig":"/4WiupnkOlWkdPr8MDBvXjGXbc/5gUGepVLntETZ6c2vN15/9YilE8J+zv86owAqHH+zmDytvpfyKFRysgROAg=="}]}',23,NULL);
INSERT INTO "entries" VALUES('D-12','local',2,'sha256:ab23b505fc41dfb222e3f7a47692e78d79b7e62b7e64af5d5dbbea13b59edec3','7b6b3a856ad8d3d5f7b11fe0d5a558a39f0fae7e2ae45b2478c35faaf5bafa0e','observed','2026-12-12T18:04:11.120Z','ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618','{"payloadType":"application/vnd.wheelhouse.entry+json","payload":"eyJ2IjoxLCJkb2NrZXQiOiJELTEyIiwia2luZCI6Im9ic2VydmVkIiwiYXQiOiIyMDI2LTEyLTEyVDE4OjA0OjExLjEyMFoiLCJhY3RvciI6eyJ0eXBlIjoiaHViIiwiaWQiOiJodWJAbG9jYWwifSwiZGF0YSI6eyJ3aGF0IjoicnVuIiwidiI6MSwiZXZlbnQiOiJyZXF1ZXN0ZWQiLCJydW4iOiIwYzBjMGMwYzBjMGMwYzBjMGMwYzBjMGMwYzBjMGMwYyJ9fQ==","signatures":[{"keyid":"ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618","sig":"m1phUpL/Wr2298TfGDWlnjaZWQkVK46cHH066x3pmHRir8yoIz+vLeTtmiwBfg/M0Gh9wIl9cvPrPbxKfchQAA=="}]}',24,NULL);
INSERT INTO "entries_journal" VALUES(24);
INSERT INTO "exec_activations" VALUES('a0c2e4a6c8e0a2c4e6a8c0e2a4c6e8a0','85858585858585858585858585858585','05050505050505050505050505050505',1,4,'consumed','2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_allocations" VALUES('02020202020202020202020202020202',1,'slot:5f0c2a9be1d84f7aa0c3e6d1b2f49a77',1,'claimed','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_allocations" VALUES('03030303030303030303030303030303',1,'slot:5f0c2a9be1d84f7aa0c3e6d1b2f49a77',1,'claimed','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_allocations" VALUES('04040404040404040404040404040404',1,'slot:5f0c2a9be1d84f7aa0c3e6d1b2f49a77',1,'claimed','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_allocations" VALUES('05050505050505050505050505050505',1,'slot:5f0c2a9be1d84f7aa0c3e6d1b2f49a77',1,'claimed','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_allocations" VALUES('06060606060606060606060606060606',1,'slot:5f0c2a9be1d84f7aa0c3e6d1b2f49a77',1,'claimed','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_allocations" VALUES('08080808080808080808080808080808',1,'slot:5f0c2a9be1d84f7aa0c3e6d1b2f49a77',1,'claimed','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_allocations" VALUES('09090909090909090909090909090909',1,'slot:5f0c2a9be1d84f7aa0c3e6d1b2f49a77',1,'claimed','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_allocations" VALUES('0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b',1,'slot:5f0c2a9be1d84f7aa0c3e6d1b2f49a77',1,'claimed','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_allocations" VALUES('14141414141414141414141414141414',1,'slot:5f0c2a9be1d84f7aa0c3e6d1b2f49a77',1,'claimed','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_attempts" VALUES('01010101010101010101010101010101',1,'5f0c2a9be1d84f7aa0c3e6d1b2f49a77',NULL,1,NULL,'offered',NULL,NULL,1,'required','embedded',0,'41414141414141414141414141414141','folder:5f0c2a9be1d84f7aa0c3e6d1b2f49a77:/Users/you/git/api1',NULL,'unknown',NULL,NULL,NULL,NULL,NULL,NULL,NULL,'2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_attempts" VALUES('02020202020202020202020202020202',1,'5f0c2a9be1d84f7aa0c3e6d1b2f49a77',NULL,1,NULL,'reserved',NULL,NULL,1,'required','embedded',0,'42424242424242424242424242424242','folder:5f0c2a9be1d84f7aa0c3e6d1b2f49a77:/Users/you/git/api2',NULL,'unknown',NULL,NULL,NULL,NULL,NULL,NULL,NULL,'2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_attempts" VALUES('03030303030303030303030303030303',1,'5f0c2a9be1d84f7aa0c3e6d1b2f49a77',NULL,1,NULL,'preparing',NULL,NULL,1,'required','embedded',0,'43434343434343434343434343434343','folder:5f0c2a9be1d84f7aa0c3e6d1b2f49a77:/Users/you/git/api3',NULL,'unknown',NULL,NULL,NULL,NULL,NULL,NULL,NULL,'2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_attempts" VALUES('04040404040404040404040404040404',1,'5f0c2a9be1d84f7aa0c3e6d1b2f49a77',NULL,1,NULL,'starting',NULL,NULL,1,'required','embedded',0,'44444444444444444444444444444444','folder:5f0c2a9be1d84f7aa0c3e6d1b2f49a77:/Users/you/git/api4',NULL,'unknown',NULL,NULL,NULL,NULL,NULL,NULL,NULL,'2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_attempts" VALUES('05050505050505050505050505050505',1,'5f0c2a9be1d84f7aa0c3e6d1b2f49a77',NULL,1,NULL,'running',NULL,NULL,1,'required','embedded',0,'45454545454545454545454545454545','folder:5f0c2a9be1d84f7aa0c3e6d1b2f49a77:/Users/you/git/api5',NULL,'unknown',NULL,NULL,NULL,NULL,NULL,NULL,NULL,'2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_attempts" VALUES('06060606060606060606060606060606',1,'5f0c2a9be1d84f7aa0c3e6d1b2f49a77',NULL,1,NULL,'waiting',NULL,'permission_prompt',1,'required','embedded',0,'46464646464646464646464646464646','folder:5f0c2a9be1d84f7aa0c3e6d1b2f49a77:/Users/you/git/api6',NULL,'unknown',NULL,NULL,NULL,NULL,NULL,NULL,NULL,'2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_attempts" VALUES('07070707070707070707070707070707',1,'5f0c2a9be1d84f7aa0c3e6d1b2f49a77',NULL,1,NULL,'suspended',NULL,NULL,1,'required','embedded',0,'47474747474747474747474747474747','folder:5f0c2a9be1d84f7aa0c3e6d1b2f49a77:/Users/you/git/api7',NULL,'unknown',NULL,NULL,NULL,NULL,NULL,NULL,NULL,'2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_attempts" VALUES('08080808080808080808080808080808',1,'5f0c2a9be1d84f7aa0c3e6d1b2f49a77',NULL,1,NULL,'finishing',NULL,NULL,1,'required','remote',0,'48484848484848484848484848484848','folder:5f0c2a9be1d84f7aa0c3e6d1b2f49a77:/Users/you/git/api8',NULL,'unknown',NULL,NULL,NULL,NULL,NULL,NULL,NULL,'2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_attempts" VALUES('09090909090909090909090909090909',1,'5f0c2a9be1d84f7aa0c3e6d1b2f49a77',NULL,1,NULL,'stopping',NULL,NULL,1,'required','embedded',0,'49494949494949494949494949494949','folder:5f0c2a9be1d84f7aa0c3e6d1b2f49a77:/Users/you/git/api9',NULL,'unknown',NULL,NULL,NULL,NULL,NULL,NULL,NULL,'2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_attempts" VALUES('0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a',1,'5f0c2a9be1d84f7aa0c3e6d1b2f49a77',NULL,1,NULL,'unknown','starting','create_unknown',1,'not_required','basic',0,NULL,NULL,NULL,'unknown',NULL,NULL,NULL,NULL,NULL,NULL,NULL,'2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_attempts" VALUES('0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b',1,'5f0c2a9be1d84f7aa0c3e6d1b2f49a77',NULL,1,NULL,'quarantined',NULL,'stalled',1,'required','embedded',0,'4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b','folder:5f0c2a9be1d84f7aa0c3e6d1b2f49a77:/Users/you/git/api11',NULL,'unknown',NULL,NULL,NULL,NULL,NULL,NULL,NULL,'2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_attempts" VALUES('0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c',1,'5f0c2a9be1d84f7aa0c3e6d1b2f49a77',NULL,1,NULL,'ended',NULL,NULL,1,'not_required','attached',0,NULL,NULL,NULL,'unknown',NULL,NULL,'exited','pane_closed',NULL,NULL,'2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_attempts" VALUES('14141414141414141414141414141414',1,'5f0c2a9be1d84f7aa0c3e6d1b2f49a77',NULL,1,NULL,'ended',NULL,NULL,1,'required','embedded',1,'60606060606060606060606060606060','git:captjt/wheelhouse:lineage-1',NULL,'unknown',NULL,NULL,'lost','lost',NULL,NULL,'2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_bindings" VALUES('84848484848484848484848484848484','04040404040404040404040404040404',1,1,'5f0c2a9be1d84f7aa0c3e6d1b2f49a77','rex','3f1c2b7a-5d4e-4c3b-9a8f-7e6d5c4b3a21','session:wh-1','window:7','block:94','D-4',NULL,'required','c4c4c4c4c4c4c4c4c4c4c4c4c4c4c4c4','pending','2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_bindings" VALUES('85858585858585858585858585858585','05050505050505050505050505050505',1,1,'5f0c2a9be1d84f7aa0c3e6d1b2f49a77','rex','3f1c2b7a-5d4e-4c3b-9a8f-7e6d5c4b3a21','session:wh-1','window:7','block:95','D-5',NULL,'required','c5c5c5c5c5c5c5c5c5c5c5c5c5c5c5c5','live','2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_bindings" VALUES('86868686868686868686868686868686','06060606060606060606060606060606',1,1,'5f0c2a9be1d84f7aa0c3e6d1b2f49a77','rex','3f1c2b7a-5d4e-4c3b-9a8f-7e6d5c4b3a21','session:wh-1','window:7','block:96','D-6',NULL,'required','c6c6c6c6c6c6c6c6c6c6c6c6c6c6c6c6','live','2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_bindings" VALUES('87878787878787878787878787878787','07070707070707070707070707070707',1,1,'5f0c2a9be1d84f7aa0c3e6d1b2f49a77','rex','3f1c2b7a-5d4e-4c3b-9a8f-7e6d5c4b3a21','session:wh-1','window:7','block:97','D-7',NULL,'required','c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7','live','2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_bindings" VALUES('88888888888888888888888888888888','08080808080808080808080808080808',1,1,'5f0c2a9be1d84f7aa0c3e6d1b2f49a77','rex','3f1c2b7a-5d4e-4c3b-9a8f-7e6d5c4b3a21','session:wh-1','window:7','block:98','D-8',NULL,'required','c8c8c8c8c8c8c8c8c8c8c8c8c8c8c8c8','live','2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_bindings" VALUES('89898989898989898989898989898989','09090909090909090909090909090909',1,1,'5f0c2a9be1d84f7aa0c3e6d1b2f49a77','rex','3f1c2b7a-5d4e-4c3b-9a8f-7e6d5c4b3a21','session:wh-1','window:7','block:99','D-9',NULL,'required','c9c9c9c9c9c9c9c9c9c9c9c9c9c9c9c9','live','2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_bindings" VALUES('8a8a8a8a8a8a8a8a8a8a8a8a8a8a8a8a','0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a',1,1,'5f0c2a9be1d84f7aa0c3e6d1b2f49a77','rex','3f1c2b7a-5d4e-4c3b-9a8f-7e6d5c4b3a21','session:wh-1','window:7','block:100','D-10',NULL,'not_required',NULL,'stale','2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_bindings" VALUES('8b8b8b8b8b8b8b8b8b8b8b8b8b8b8b8b','0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b',1,1,'5f0c2a9be1d84f7aa0c3e6d1b2f49a77','rex','3f1c2b7a-5d4e-4c3b-9a8f-7e6d5c4b3a21','session:wh-1','window:7','block:101','D-11',NULL,'required','cbcbcbcbcbcbcbcbcbcbcbcbcbcbcbcb','live','2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_bindings" VALUES('8c8c8c8c8c8c8c8c8c8c8c8c8c8c8c8c','0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c',1,1,'5f0c2a9be1d84f7aa0c3e6d1b2f49a77','rex','3f1c2b7a-5d4e-4c3b-9a8f-7e6d5c4b3a21','session:wh-1','window:7','block:102','D-12',NULL,'not_required',NULL,'released','2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_cursors" VALUES('worker:5f0c2a9be1d84f7aa0c3e6d1b2f49a77','attempt:02020202020202020202020202020202.1',1);
INSERT INTO "exec_events" VALUES('worker:5f0c2a9be1d84f7aa0c3e6d1b2f49a77','attempt:02020202020202020202020202020202.1',1,'e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1','sha256:y','{"type":"reserved"}','admitted',NULL,NULL,'2026-12-12T18:04:11.120Z');
INSERT INTO "exec_outbox" VALUES('worker:5f0c2a9be1d84f7aa0c3e6d1b2f49a77',1,'c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1','run','0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c',1,'{"type":"settle"}','pending','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_receipts" VALUES('0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c',1,'sha256:z','5f0c2a9be1d84f7aa0c3e6d1b2f49a77','exited','admitted',NULL,'2026-12-12T18:04:11.120Z');
INSERT INTO "exec_record_outbox" VALUES(1,'D-12','release',NULL,'{"reason":"pane closed"}',NULL,'0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c',1,'2026-12-12T18:04:11.120Z');
INSERT INTO "exec_requests" VALUES('owner','d799ea38df6c4621924c0e6580551bf0','sha256:x','05050505050505050505050505050505','{}','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_runs" VALUES('01010101010101010101010101010101','D-1',1,'agent',NULL,'{}','sha256:2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881','{}','owner','api',0,'run','placing',2,1,NULL,NULL,NULL,0,NULL,NULL,1,'2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_runs" VALUES('02020202020202020202020202020202','D-2',1,'agent',NULL,'{}','sha256:2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881','{}','owner','api',0,'run','placing',2,1,NULL,NULL,NULL,0,NULL,NULL,1,'2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_runs" VALUES('03030303030303030303030303030303','D-3',1,'agent',NULL,'{}','sha256:2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881','{}','owner','api',0,'run','placing',2,1,NULL,NULL,NULL,0,NULL,NULL,1,'2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_runs" VALUES('04040404040404040404040404040404','D-4',1,'agent',NULL,'{}','sha256:2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881','{}','owner','api',0,'run','starting',2,1,NULL,NULL,NULL,0,NULL,NULL,1,'2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_runs" VALUES('05050505050505050505050505050505','D-5',1,'agent',NULL,'{}','sha256:2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881','{}','owner','api',0,'run','running',2,1,NULL,NULL,NULL,0,NULL,NULL,1,'2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_runs" VALUES('06060606060606060606060606060606','D-6',1,'agent',NULL,'{}','sha256:2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881','{}','owner','api',0,'run','waiting',2,1,NULL,NULL,NULL,0,NULL,NULL,1,'2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_runs" VALUES('07070707070707070707070707070707','D-7',1,'agent',NULL,'{}','sha256:2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881','{}','owner','api',0,'run','suspended',2,1,NULL,NULL,NULL,0,NULL,NULL,1,'2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_runs" VALUES('08080808080808080808080808080808','D-8',1,'agent',NULL,'{}','sha256:2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881','{}','owner','api',0,'run','finishing',2,1,NULL,NULL,NULL,0,NULL,NULL,1,'2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_runs" VALUES('09090909090909090909090909090909','D-9',1,'agent',NULL,'{}','sha256:2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881','{}','owner','api',0,'cancel','stopping',2,1,NULL,NULL,NULL,0,NULL,NULL,1,'2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_runs" VALUES('0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a','D-10',1,'agent',NULL,'{}','sha256:2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881','{}','owner','api',0,'run','uncertain',2,1,NULL,NULL,NULL,0,NULL,NULL,1,'2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_runs" VALUES('0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b','D-11',1,'agent',NULL,'{}','sha256:2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881','{}','owner','api',0,'run','uncertain',2,1,NULL,NULL,NULL,0,NULL,NULL,1,'2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_runs" VALUES('0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c','D-12',1,'agent',NULL,'{}','sha256:2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881','{}','owner','api',0,'run','ended',2,1,NULL,NULL,NULL,0,'exited',NULL,0,'2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_runs" VALUES('14141414141414141414141414141414','D-12',2,'agent',NULL,'{}','sha256:2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881','{}','owner','api',0,'run','ended',3,1,NULL,NULL,NULL,0,'lost',NULL,0,'2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "exec_workers" VALUES('5f0c2a9be1d84f7aa0c3e6d1b2f49a77','embedded','mbp','ed25519:03a107bff3ce10be1d70dd18e74bc09967e4d6309ba50d5f1ddc8664125531b8',NULL,NULL,1,'active','{"revision":1,"roles":["agent","reviewer","checker","builder","helper"],"max_slots":4294967295,"trust":"owner"}',NULL,NULL,0,NULL,0,0,NULL,'2026-12-12T18:04:11.120Z','2026-12-12T18:04:11.120Z');
INSERT INTO "keys" VALUES('ed25519:fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618','hub','2026-12-12T18:04:11.120Z');
INSERT INTO "meta" VALUES('journal_id','a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0');
INSERT INTO "meta" VALUES('exec.control_id','8f14e45fceea167a5a36dedd4bea2543');
INSERT INTO "meta" VALUES('exec.embedded_worker','5f0c2a9be1d84f7aa0c3e6d1b2f49a77');
CREATE INDEX entries_id ON entries(docket, id);
CREATE UNIQUE INDEX entries_journal_n ON entries(journal);
CREATE INDEX entries_kind ON entries(kind);
CREATE UNIQUE INDEX entries_seq ON entries(docket, seq);
CREATE UNIQUE INDEX exec_attempts_active ON exec_attempts(run_id) WHERE phase <> 'ended';
CREATE INDEX exec_attempts_worker ON exec_attempts(worker_id, phase);
CREATE UNIQUE INDEX exec_attempts_writer ON exec_attempts(workspace_key) WHERE (phase <> 'ended' OR held = 1) AND workspace_key NOT LIKE 'folder:%';
CREATE UNIQUE INDEX exec_bindings_attempt ON exec_bindings(run_id, n) WHERE state <> 'released';
CREATE UNIQUE INDEX exec_bindings_pane ON exec_bindings(instance, block) WHERE block IS NOT NULL AND state <> 'released';
CREATE UNIQUE INDEX exec_events_id ON exec_events(principal, event_id);
CREATE INDEX exec_outbox_pending ON exec_outbox(principal, state, cmd_seq);
CREATE UNIQUE INDEX exec_receipts_one ON exec_receipts(run_id, n) WHERE disposition = 'admitted';
CREATE INDEX exec_record_outbox_docket ON exec_record_outbox(docket, seq);
CREATE INDEX exec_runs_docket ON exec_runs(docket, status);
CREATE UNIQUE INDEX exec_runs_ordinal ON exec_runs(docket, ordinal);
CREATE UNIQUE INDEX exec_runs_role ON exec_runs(role_instance) WHERE role_instance IS NOT NULL AND holds_role = 1;
CREATE INDEX exec_runs_status ON exec_runs(status);
CREATE UNIQUE INDEX exec_workers_key ON exec_workers(key) WHERE key IS NOT NULL AND state <> 'revoked';
CREATE UNIQUE INDEX exec_workers_label ON exec_workers(label) WHERE state <> 'revoked';
CREATE UNIQUE INDEX exec_workers_sandbox ON exec_workers(provider_id, sandbox) WHERE sandbox IS NOT NULL;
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
COMMIT;
