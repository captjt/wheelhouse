//! The control plane's tables in the hub store:
//! their DDL, run by `store::migrate`, and the rows runs, attempts and
//! bindings are read and written as. Everything here takes a connection,
//! so it runs inside a `Store::write` (`Tx::conn`) or on a reader; nothing
//! here signs an entry or calls a runtime.

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::execution::binding::{Binding, BindingState};
use crate::execution::codes::{Outcome, ReasonCode};
use crate::execution::ids::{ActivationId, AttemptRef, BindingId, ControlId, CorrelationId, Digest, Id128, OfferId, RunId, WorkerId};
use crate::execution::spec::{Priority, RoleKind, RoleSpec, RunSpec};
use crate::execution::state::{ActivationMode, AttemptEnd, AttemptPhase, AttemptState, Desired, Observation, QueueReason, ResultView, RunState, RunStatus};
use crate::execution::transition::{Attempt, AttemptKind};
use crate::execution::wire::FileRef;
use crate::execution::worker::RuntimeKind;

/// The control plane's tables. Every statement is `IF NOT EXISTS`, inside one transaction:
/// a crash never leaves half of it, and older builds ignore these tables.
pub const SCHEMA: &str = r"BEGIN;
CREATE TABLE IF NOT EXISTS exec_workers (  -- every worker: embedded, enrolled hosts, sandboxes, basic hosts
  worker_id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,                      -- embedded | host | sandbox (a basic placement names the embedded worker)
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
-- A cloned or reinstalled key is never two workers (T07).
CREATE UNIQUE INDEX IF NOT EXISTS exec_workers_key ON exec_workers(key) WHERE key IS NOT NULL AND state <> 'revoked';
-- A replaced pod is the same sandbox worker, never new capacity.
CREATE UNIQUE INDEX IF NOT EXISTS exec_workers_sandbox ON exec_workers(provider_id, sandbox) WHERE sandbox IS NOT NULL;

CREATE TABLE IF NOT EXISTS exec_runtimes (  -- one driver per runtime installation
  runtime TEXT NOT NULL CHECK (runtime = 'rex'),  -- Rex only
  instance TEXT NOT NULL,                  -- RuntimeCap::instance: Rex's server.status.host_id
  worker_id TEXT NOT NULL REFERENCES exec_workers(worker_id),
  seen_at TEXT NOT NULL,
  PRIMARY KEY (runtime, instance)
);

CREATE TABLE IF NOT EXISTS exec_providers (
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

CREATE TABLE IF NOT EXISTS exec_invites (  -- one-use enrollment codes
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

CREATE TABLE IF NOT EXISTS exec_runs (
  run_id TEXT PRIMARY KEY,
  docket TEXT NOT NULL,
  ordinal INTEGER NOT NULL,                -- the n in D-12/rn
  role_kind TEXT NOT NULL,
  role_instance TEXT,                      -- NULL for agent
  spec TEXT NOT NULL,                      -- normalized RunSpec, canonical bytes
  spec_digest TEXT NOT NULL,
  policy TEXT NOT NULL,                    -- effective policy, JSON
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
CREATE UNIQUE INDEX IF NOT EXISTS exec_runs_ordinal ON exec_runs(docket, ordinal);
-- One live run per role instance: two builders on one Build can't both be live.
-- A superseded run gives up the role (holds_role = 0) in the same transaction
-- that inserts its successor, though it's still stopping.
CREATE UNIQUE INDEX IF NOT EXISTS exec_runs_role ON exec_runs(role_instance) WHERE role_instance IS NOT NULL AND holds_role = 1;
CREATE INDEX IF NOT EXISTS exec_runs_docket ON exec_runs(docket, status);
CREATE INDEX IF NOT EXISTS exec_runs_status ON exec_runs(status);
-- The run event reads what changed since its high-water mark by this.
CREATE INDEX IF NOT EXISTS exec_runs_updated ON exec_runs(updated_at);

CREATE TABLE IF NOT EXISTS exec_requests (  -- request-ID idempotency
  principal TEXT NOT NULL,
  request_id TEXT NOT NULL,
  spec_digest TEXT NOT NULL,
  run_id TEXT NOT NULL REFERENCES exec_runs(run_id),
  response TEXT NOT NULL,                  -- the original 202 body, exact bytes
  created_at TEXT NOT NULL,
  PRIMARY KEY (principal, request_id)
);

CREATE TABLE IF NOT EXISTS exec_owner_commands (  -- command-ID idempotency for run and worker commands
  principal TEXT NOT NULL,
  command_id TEXT NOT NULL,
  subject TEXT NOT NULL,                   -- run:<id> | worker:<id>
  digest TEXT NOT NULL,                    -- of the command body
  response TEXT NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (principal, command_id)
);

CREATE TABLE IF NOT EXISTS exec_owner_tokens (  -- cryptographic owner client tokens (SHA-256 hash only)
  token_id TEXT PRIMARY KEY,
  label TEXT NOT NULL,
  token_hash TEXT NOT NULL UNIQUE,
  created_at TEXT NOT NULL,
  last_used_at TEXT,
  revoked_at TEXT
);

CREATE TABLE IF NOT EXISTS exec_adopted_panes (  -- hand-opened remote Rex panes adopted onto dockets (`unmanaged.v1`)
  worker_id TEXT NOT NULL REFERENCES exec_workers(worker_id),
  block TEXT NOT NULL,
  binding_id TEXT NOT NULL UNIQUE,
  generation INTEGER NOT NULL DEFAULT 1,
  docket TEXT NOT NULL,
  app TEXT NOT NULL,
  cwd TEXT,
  label TEXT NOT NULL DEFAULT '',
  created_at TEXT NOT NULL,
  ended_at TEXT,
  PRIMARY KEY (worker_id, block)
);
CREATE INDEX IF NOT EXISTS exec_adopted_panes_docket ON exec_adopted_panes(docket) WHERE ended_at IS NULL;

CREATE TABLE IF NOT EXISTS exec_attempts (
  run_id TEXT NOT NULL REFERENCES exec_runs(run_id),
  n INTEGER NOT NULL,
  worker_id TEXT REFERENCES exec_workers(worker_id),       -- NULL while a pool's offer is with its provider
  provider_id TEXT REFERENCES exec_providers(provider_id), -- a pool's
  enrollment INTEGER,
  boot_id TEXT,                            -- the boot that reserved it
  phase TEXT NOT NULL,                     -- AttemptPhase
  prior_phase TEXT,                        -- set exactly while unknown: the phase it left, A23's target
  reason TEXT,
  revision INTEGER NOT NULL,
  activation TEXT NOT NULL CHECK (activation IN ('required', 'not_required')),
  kind TEXT NOT NULL CHECK (kind IN ('remote', 'embedded', 'basic', 'attached')),  -- AttemptKind: set by begin(), never changed
  held INTEGER NOT NULL DEFAULT 0,         -- 1 while an attempt ended by mark_lost, or superseded from Unknown (M3), keeps its slot and workspace lock, until stop or absence proof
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
  CHECK ((activation = 'required') = (offer_id IS NOT NULL AND workspace_key IS NOT NULL)),
  CHECK ((activation = 'required') = (kind IN ('remote', 'embedded'))),
  CHECK (held = 0 OR (phase = 'ended' AND (outcome IS 'lost' OR outcome IS 'superseded')))  -- M3 widened it
);
-- One active attempt per run; with exec_runs_role, one per role instance.
CREATE UNIQUE INDEX IF NOT EXISTS exec_attempts_active ON exec_attempts(run_id) WHERE phase <> 'ended';
-- One writer per mutable workspace. Folders are shared on purpose. A held
-- (marked lost) attempt keeps its lock until stop or absence proof.
CREATE UNIQUE INDEX IF NOT EXISTS exec_attempts_writer ON exec_attempts(workspace_key) WHERE (phase <> 'ended' OR held = 1) AND workspace_key NOT LIKE 'folder:%';
CREATE INDEX IF NOT EXISTS exec_attempts_worker ON exec_attempts(worker_id, phase);

-- Each attempt mark_lost ended (A28) while its run was at desired =
-- cancel. The cancel stands for its pane, whatever the run
-- does next (a retry): it's closed when it turns up by its name.
CREATE TABLE IF NOT EXISTS exec_canceled_lost (
  run_id TEXT NOT NULL,
  n INTEGER NOT NULL,
  at TEXT NOT NULL,
  PRIMARY KEY (run_id, n),
  FOREIGN KEY (run_id, n) REFERENCES exec_attempts(run_id, n)
);

CREATE TABLE IF NOT EXISTS exec_bindings (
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
  activation TEXT NOT NULL CHECK (activation IN ('required', 'not_required')),  -- the attempt's
  correlation TEXT UNIQUE,                 -- dispatched attempts only
  state TEXT NOT NULL,                     -- pending | live | stale | released
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  FOREIGN KEY (run_id, n) REFERENCES exec_attempts(run_id, n),
  CHECK ((activation = 'required') = (correlation IS NOT NULL))
);
-- At most one active binding per attempt, and one per pane.
CREATE UNIQUE INDEX IF NOT EXISTS exec_bindings_attempt ON exec_bindings(run_id, n) WHERE state <> 'released';
CREATE UNIQUE INDEX IF NOT EXISTS exec_bindings_pane ON exec_bindings(instance, block) WHERE block IS NOT NULL AND state <> 'released';

CREATE TABLE IF NOT EXISTS exec_activations (
  activation_id TEXT PRIMARY KEY,
  binding_id TEXT NOT NULL UNIQUE REFERENCES exec_bindings(binding_id), -- one activation per binding, ever
  run_id TEXT NOT NULL,
  n INTEGER NOT NULL,
  intent_revision INTEGER NOT NULL,
  state TEXT NOT NULL,                     -- issued | consumed | refused | fenced
  issued_at TEXT NOT NULL,
  settled_at TEXT
);

CREATE TABLE IF NOT EXISTS exec_allocations (
  run_id TEXT NOT NULL,
  n INTEGER NOT NULL,
  class TEXT NOT NULL,                     -- slot:<worker> (M1); permit:<account> (M3)
  amount INTEGER NOT NULL,
  state TEXT NOT NULL,                     -- provisional | claimed | released
  updated_at TEXT NOT NULL,
  PRIMARY KEY (run_id, n, class)
);

CREATE TABLE IF NOT EXISTS exec_outbox (   -- commands to a principal, kept until acked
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
CREATE INDEX IF NOT EXISTS exec_outbox_pending ON exec_outbox(principal, state, cmd_seq);

CREATE TABLE IF NOT EXISTS exec_events (   -- every event taken or refused: dedupe and evidence
  principal TEXT NOT NULL,
  stream TEXT NOT NULL,                    -- attempt:<run>.<n> | principal
  seq INTEGER NOT NULL,
  event_id TEXT NOT NULL,
  digest TEXT NOT NULL,
  bytes TEXT NOT NULL,                     -- exact; M3 compaction may keep only digest
  disposition TEXT NOT NULL,               -- admitted | late | refused | conflict
  reason TEXT,                             -- a ReasonCode. Refused: no_edge or ambiguous_edge (step()'s), or the failed check's; conflict: stream_conflict
  entry TEXT,                              -- the record entry it produced
  received_at TEXT NOT NULL,
  PRIMARY KEY (principal, stream, seq)
);
CREATE UNIQUE INDEX IF NOT EXISTS exec_events_id ON exec_events(principal, event_id);

CREATE TABLE IF NOT EXISTS exec_cursors (
  principal TEXT NOT NULL,
  stream TEXT NOT NULL,
  committed INTEGER NOT NULL,              -- highest contiguous seq admitted
  PRIMARY KEY (principal, stream)
);

CREATE TABLE IF NOT EXISTS exec_receipts (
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
-- One terminal outcome slot per attempt.
CREATE UNIQUE INDEX IF NOT EXISTS exec_receipts_one ON exec_receipts(run_id, n) WHERE disposition = 'admitted';

CREATE TABLE IF NOT EXISTS exec_deliveries (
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

CREATE TABLE IF NOT EXISTS exec_tokens (   -- M2: run-scoped wh credentials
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

CREATE TABLE IF NOT EXISTS exec_audit (    -- owner actions on workers, providers and invites
  at TEXT NOT NULL,
  principal TEXT NOT NULL,
  action TEXT NOT NULL,                    -- invite | enroll | drain | undrain | revoke | resolve
  subject TEXT NOT NULL,
  reason TEXT
);

-- Record entries a committed edge names that this hub can't sign now,
-- because the docket's pen is away. Drained in `seq` order once the docket
-- is writable here again. Never dropped.
CREATE TABLE IF NOT EXISTS exec_record_outbox (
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
CREATE INDEX IF NOT EXISTS exec_record_outbox_docket ON exec_record_outbox(docket, seq);
COMMIT;
";

/// The columns M3 adds to the control plane's tables, in the order
/// a store gets them. `migrate_m3` adds each one a table doesn't have yet,
/// with `ALTER TABLE … ADD COLUMN`, so a new store and an upgraded one end
/// with the same statement for every table.
pub const M3_COLUMNS: &[(&str, &str)] = &[
    // exec_runs: fairness and placement facts, set at accept (R1) and kept.
    ("exec_runs", "project TEXT"),
    ("exec_runs", "priority TEXT"),
    ("exec_runs", "queue_seq INTEGER"),
    ("exec_runs", "queued_at TEXT"),
    ("exec_runs", "origin_worker TEXT"),
    ("exec_runs", "queue_stage TEXT"),
    // exec_workers: a revision raised only by the change feed's column trigger;
    // the observation a client shows; the negotiated protocol minor.
    ("exec_workers", "revision INTEGER NOT NULL DEFAULT 1"),
    ("exec_workers", "obs_quality TEXT NOT NULL DEFAULT 'unknown'"),
    ("exec_workers", "minor INTEGER NOT NULL DEFAULT 0"),
    // The enrollment that reserved an attempt; `enrollment` follows a rotation.
    ("exec_attempts", "first_enrollment INTEGER"),
    // The worker a rotation invite names.
    ("exec_invites", "rotates TEXT"),
    ("exec_providers", "revision INTEGER NOT NULL DEFAULT 1"),
    // Events at or below it were dropped.
    ("exec_cursors", "floor INTEGER NOT NULL DEFAULT 0"),
    // Delivery text (or serialized answer metadata) and Line 3 note state, kept transactionally.
    ("exec_deliveries", "text TEXT"),
    ("exec_deliveries", "noted TEXT"),
];

/// M3's tables and indexes, each made only if it
/// isn't there.
pub const M3_TABLES: &str = r"
CREATE INDEX IF NOT EXISTS exec_runs_queue ON exec_runs(status, desired, queue_seq);

CREATE TABLE IF NOT EXISTS exec_worker_keys (  -- every key a worker has held, by enrollment
  worker_id TEXT NOT NULL REFERENCES exec_workers(worker_id),
  enrollment INTEGER NOT NULL,
  key TEXT NOT NULL,                       -- ed25519:<hex>
  retired_at TEXT,                         -- set when a rotation or re-enrollment replaces it
  PRIMARY KEY (worker_id, enrollment)
);

-- Charged sums by class, for the recheck and the snapshot.
CREATE INDEX IF NOT EXISTS exec_allocations_class ON exec_allocations(class, state);

CREATE TABLE IF NOT EXISTS exec_pools (    -- host pools; provider pools are in exec_providers.pools
  name TEXT PRIMARY KEY,                   -- ^[a-z0-9][a-z0-9-]{0,31}$
  description TEXT,
  projects TEXT NOT NULL DEFAULT '[]',     -- JSON repo patterns; [] = any
  roles TEXT NOT NULL DEFAULT '[]',        -- JSON RoleKinds; [] = any
  generation INTEGER NOT NULL,             -- meta `exec.pool_gen` + 1 at each create
  revision INTEGER NOT NULL DEFAULT 1,     -- +1 on every change, by the change feed's trigger
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE UNIQUE INDEX IF NOT EXISTS exec_invites_rotate ON exec_invites(rotates) WHERE rotates IS NOT NULL AND used_at IS NULL;

CREATE TABLE IF NOT EXISTS exec_changes (  -- the change feed's rows
  seq INTEGER PRIMARY KEY AUTOINCREMENT,
  subject TEXT NOT NULL,                   -- run:<id> | worker:<id> | provider:<id> | pool:<name> | docket:<D-n> | effect:<id> | lineage:<name>
  revision INTEGER NOT NULL,               -- the subject's revision when the row was written (display only)
  op TEXT NOT NULL CHECK (op IN ('upsert', 'remove')),
  docket TEXT,                             -- for `docket=`: a run's, a docket's, an effect's
  at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS exec_changes_subject ON exec_changes(subject, seq);
";

/// What M3's rows need from rows older than M3, each only where
/// it isn't set: a second open changes nothing.
const M3_BACKFILL: &str = r"
UPDATE exec_runs SET project = CASE json_extract(spec, '$.workspace.kind')
         WHEN 'git' THEN 'repo:' || json_extract(spec, '$.workspace.repo')
         ELSE 'folder:' || json_extract(spec, '$.workspace.path') END
  WHERE project IS NULL AND json_valid(spec);
UPDATE exec_runs SET priority = json_extract(spec, '$.priority') WHERE priority IS NULL AND json_valid(spec);
INSERT OR IGNORE INTO exec_worker_keys (worker_id, enrollment, key)
  SELECT worker_id, enrollment, key FROM exec_workers WHERE key IS NOT NULL;
UPDATE exec_attempts SET first_enrollment = enrollment WHERE first_enrollment IS NULL;
";

/// Every run that hasn't ended takes its place in the queue by rowid, at
/// the upgrade only: a run placing then that R4 later
/// requeues keeps its place before every run made since. Never on a later
/// open, so a place is never given twice; a run an older build makes after
/// the upgrade takes the next place when it's queued (`put_run_moved`).
const M3_QUEUE_BACKFILL: &str = "UPDATE exec_runs SET queue_seq = rowid, queued_at = COALESCE(queue_since, updated_at) WHERE queue_seq IS NULL AND status <> 'ended'";

/// The change feed's triggers: no writer has to
/// remember a change row. Run rows come from the run row and every row
/// below it that its object shows, and never touch `exec_runs.revision`,
/// so `put_run_moved`'s compare holds. Workers, providers and pools get
/// column triggers that raise their revision. Each update trigger fires
/// only when a column it watches holds a new value (`WHEN OLD.x IS NOT
/// NEW.x`): a write of the same value, a heartbeat's `last_seen_at` or an
/// observation's `obs_at`, writes no row. A worker's row that an attempt
/// or an allocation writes is a removal once the worker is revoked, as the
/// worker's own is. A worker's rename reaches what shows its label: its
/// pools' `members` and the runs whose live or held attempts it holds
/// (`worker_label`). A grant that isn't JSON names no pool: it never stops
/// a write to its worker. `exec_results`' trigger is M4's, with its table.
pub const M3_TRIGGERS: &str = r"
CREATE TRIGGER IF NOT EXISTS exec_changes_run_new AFTER INSERT ON exec_runs BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at) VALUES ('run:' || NEW.run_id, NEW.revision, 'upsert', NEW.docket, NEW.updated_at);
END;
CREATE TRIGGER IF NOT EXISTS exec_changes_run AFTER UPDATE OF revision ON exec_runs WHEN OLD.revision IS NOT NEW.revision BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at) VALUES ('run:' || NEW.run_id, NEW.revision, 'upsert', NEW.docket, NEW.updated_at);
END;

CREATE TRIGGER IF NOT EXISTS exec_changes_attempt_new AFTER INSERT ON exec_attempts BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'run:' || r.run_id, r.revision, 'upsert', r.docket, NEW.updated_at FROM exec_runs r WHERE r.run_id = NEW.run_id;
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'worker:' || w.worker_id, w.revision, CASE w.state WHEN 'revoked' THEN 'remove' ELSE 'upsert' END, NULL, NEW.updated_at FROM exec_workers w
  WHERE w.worker_id = NEW.worker_id;
END;
CREATE TRIGGER IF NOT EXISTS exec_changes_attempt AFTER UPDATE OF phase, prior_phase, reason, revision, held, worker_id, placement,
    obs_quality, obs_reason, outcome, end_reason, exit, receipt, enrollment ON exec_attempts
  WHEN OLD.phase IS NOT NEW.phase OR OLD.prior_phase IS NOT NEW.prior_phase OR OLD.reason IS NOT NEW.reason OR OLD.revision IS NOT NEW.revision
    OR OLD.held IS NOT NEW.held OR OLD.worker_id IS NOT NEW.worker_id OR OLD.placement IS NOT NEW.placement OR OLD.obs_quality IS NOT NEW.obs_quality
    OR OLD.obs_reason IS NOT NEW.obs_reason OR OLD.outcome IS NOT NEW.outcome OR OLD.end_reason IS NOT NEW.end_reason OR OLD.exit IS NOT NEW.exit
    OR OLD.receipt IS NOT NEW.receipt OR OLD.enrollment IS NOT NEW.enrollment BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'run:' || r.run_id, r.revision, 'upsert', r.docket, NEW.updated_at FROM exec_runs r WHERE r.run_id = NEW.run_id;
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'worker:' || w.worker_id, w.revision, CASE w.state WHEN 'revoked' THEN 'remove' ELSE 'upsert' END, NULL, NEW.updated_at FROM exec_workers w
  WHERE w.worker_id = NEW.worker_id;
END;

CREATE TRIGGER IF NOT EXISTS exec_changes_binding_new AFTER INSERT ON exec_bindings BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'run:' || r.run_id, r.revision, 'upsert', r.docket, NEW.updated_at FROM exec_runs r WHERE r.run_id = NEW.run_id;
END;
CREATE TRIGGER IF NOT EXISTS exec_changes_binding AFTER UPDATE OF state, generation, instance, session, window, block, label, agent_session ON exec_bindings
  WHEN OLD.state IS NOT NEW.state OR OLD.generation IS NOT NEW.generation OR OLD.instance IS NOT NEW.instance OR OLD.session IS NOT NEW.session
    OR OLD.window IS NOT NEW.window OR OLD.block IS NOT NEW.block OR OLD.label IS NOT NEW.label OR OLD.agent_session IS NOT NEW.agent_session BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'run:' || r.run_id, r.revision, 'upsert', r.docket, NEW.updated_at FROM exec_runs r WHERE r.run_id = NEW.run_id;
END;

CREATE TRIGGER IF NOT EXISTS exec_changes_allocation_new AFTER INSERT ON exec_allocations BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'run:' || r.run_id, r.revision, 'upsert', r.docket, NEW.updated_at FROM exec_runs r WHERE r.run_id = NEW.run_id;
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'worker:' || w.worker_id, w.revision, CASE w.state WHEN 'revoked' THEN 'remove' ELSE 'upsert' END, NULL, NEW.updated_at FROM exec_workers w
  WHERE w.worker_id = (SELECT worker_id FROM exec_attempts WHERE run_id = NEW.run_id AND n = NEW.n);
END;
CREATE TRIGGER IF NOT EXISTS exec_changes_allocation AFTER UPDATE OF state, amount ON exec_allocations
  WHEN OLD.state IS NOT NEW.state OR OLD.amount IS NOT NEW.amount BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'run:' || r.run_id, r.revision, 'upsert', r.docket, NEW.updated_at FROM exec_runs r WHERE r.run_id = NEW.run_id;
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'worker:' || w.worker_id, w.revision, CASE w.state WHEN 'revoked' THEN 'remove' ELSE 'upsert' END, NULL, NEW.updated_at FROM exec_workers w
  WHERE w.worker_id = (SELECT worker_id FROM exec_attempts WHERE run_id = NEW.run_id AND n = NEW.n);
END;

CREATE TRIGGER IF NOT EXISTS exec_changes_worker_new AFTER INSERT ON exec_workers BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at) VALUES ('worker:' || NEW.worker_id, NEW.revision, 'upsert', NULL, NEW.updated_at);
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'pool:' || p.name, p.revision, 'upsert', NULL, NEW.updated_at FROM exec_pools p
  WHERE json_valid(NEW.grant_json) AND p.name IN (SELECT value FROM json_each(NEW.grant_json, '$.pools'));
END;
CREATE TRIGGER IF NOT EXISTS exec_changes_worker AFTER UPDATE OF state, grant_json, label, enrollment, key, capabilities, obs_quality, minor ON exec_workers
  WHEN OLD.state IS NOT NEW.state OR OLD.grant_json IS NOT NEW.grant_json OR OLD.label IS NOT NEW.label OR OLD.enrollment IS NOT NEW.enrollment
    OR OLD.key IS NOT NEW.key OR OLD.capabilities IS NOT NEW.capabilities OR OLD.obs_quality IS NOT NEW.obs_quality OR OLD.minor IS NOT NEW.minor BEGIN
  UPDATE exec_workers SET revision = revision + 1 WHERE worker_id = NEW.worker_id;
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  VALUES ('worker:' || NEW.worker_id, NEW.revision + 1, CASE NEW.state WHEN 'revoked' THEN 'remove' ELSE 'upsert' END, NULL, NEW.updated_at);
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'pool:' || p.name, p.revision, 'upsert', NULL, NEW.updated_at FROM exec_pools p
  WHERE p.name IN (SELECT value FROM json_each(CASE WHEN json_valid(NEW.grant_json) THEN NEW.grant_json ELSE '{}' END, '$.pools')
                   UNION SELECT value FROM json_each(CASE WHEN json_valid(OLD.grant_json) THEN OLD.grant_json ELSE '{}' END, '$.pools'))
    AND (NEW.state IS NOT OLD.state OR NEW.grant_json IS NOT OLD.grant_json OR NEW.label IS NOT OLD.label);
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT DISTINCT 'run:' || r.run_id, r.revision, 'upsert', r.docket, NEW.updated_at FROM exec_runs r JOIN exec_attempts a ON a.run_id = r.run_id
  WHERE a.worker_id = NEW.worker_id AND (a.phase <> 'ended' OR a.held = 1) AND NEW.label IS NOT OLD.label;
END;

CREATE TRIGGER IF NOT EXISTS exec_changes_provider_new AFTER INSERT ON exec_providers BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at) VALUES ('provider:' || NEW.provider_id, NEW.revision, 'upsert', NULL, NEW.updated_at);
END;
CREATE TRIGGER IF NOT EXISTS exec_changes_provider AFTER UPDATE OF state, grant_json, label, enrollment, pools ON exec_providers
  WHEN OLD.state IS NOT NEW.state OR OLD.grant_json IS NOT NEW.grant_json OR OLD.label IS NOT NEW.label OR OLD.enrollment IS NOT NEW.enrollment
    OR OLD.pools IS NOT NEW.pools BEGIN
  UPDATE exec_providers SET revision = revision + 1 WHERE provider_id = NEW.provider_id;
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  VALUES ('provider:' || NEW.provider_id, NEW.revision + 1, CASE NEW.state WHEN 'revoked' THEN 'remove' ELSE 'upsert' END, NULL, NEW.updated_at);
END;

CREATE TRIGGER IF NOT EXISTS exec_changes_pool_new AFTER INSERT ON exec_pools BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at) VALUES ('pool:' || NEW.name, NEW.revision, 'upsert', NULL, NEW.updated_at);
END;
CREATE TRIGGER IF NOT EXISTS exec_changes_pool AFTER UPDATE OF description, projects, roles ON exec_pools
  WHEN OLD.description IS NOT NEW.description OR OLD.projects IS NOT NEW.projects OR OLD.roles IS NOT NEW.roles BEGIN
  UPDATE exec_pools SET revision = revision + 1 WHERE name = NEW.name;
  INSERT INTO exec_changes(subject, revision, op, docket, at) VALUES ('pool:' || NEW.name, NEW.revision + 1, 'upsert', NULL, NEW.updated_at);
END;
CREATE TRIGGER IF NOT EXISTS exec_changes_pool_gone AFTER DELETE ON exec_pools BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at) VALUES ('pool:' || OLD.name, OLD.revision, 'remove', NULL, OLD.updated_at);
END;

CREATE TRIGGER IF NOT EXISTS exec_changes_docket AFTER INSERT ON entries
  WHEN NOT EXISTS (SELECT 1 FROM meta WHERE k = 'exec.changes_bulk') BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at) VALUES ('docket:' || NEW.docket, COALESCE(NEW.journal, NEW.seq), 'upsert', NEW.docket, NEW.at);
END;
";

/// `M3_TRIGGERS`, one `(name, statement)` each, in order: each statement
/// from `CREATE TRIGGER` to its `END`.
pub fn m3_triggers() -> Vec<(&'static str, &'static str)> {
    const HEAD: &str = "CREATE TRIGGER IF NOT EXISTS ";
    let mut out = Vec::new();
    let mut rest = M3_TRIGGERS;
    while let Some(at) = rest.find(HEAD) {
        let from = &rest[at..];
        let len = from.find("\nEND;").map_or(from.len(), |i| i + "\nEND".len());
        let name = from[HEAD.len()..].split_whitespace().next().unwrap_or_default();
        out.push((name, &from[..len]));
        rest = &from[len..];
    }
    out
}

/// Meta keys M3 adds: the next run's place in the queue, when this store
/// took M3 (for replays), the feed's epoch, the flag a bulk import holds,
/// and this store's instance.
pub const META_QUEUE_SEQ: &str = "exec.queue_seq";
pub const META_M3_AT: &str = "exec.m3_at";
pub const META_CHANGES_EPOCH: &str = "exec.changes_epoch";
pub const META_CHANGES_BULK: &str = "exec.changes_bulk";
pub const META_STORE_INSTANCE: &str = "exec.store_instance";

/// The CHECK on `exec_attempts` a store has once M3 widened it to hold superseded attempts.
const V8_WIDENED: &str = "outcome IS 'superseded'";

/// M3's storage, called by `store::migrate` right after the control
/// plane's schema: in one transaction, the widened `held` CHECK (a
/// rebuild of `exec_attempts` by SQLite's twelve steps, with foreign keys
/// off), every M3 column, table and index, the backfills, the meta keys,
/// then the triggers. Run again, it changes nothing. Older builds ignore
/// all of it.
pub fn migrate_m3(c: &Connection, now: &str) -> Result<()> {
    let attempts_sql: String = c.query_row("SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'exec_attempts'", [], |r| r.get(0))?;
    let rebuild = !attempts_sql.contains(V8_WIDENED);
    // A pragma, so outside the transaction: SQLite ignores it inside one.
    let fk: bool = c.query_row("PRAGMA foreign_keys", [], |r| r.get(0))?;
    if rebuild {
        c.execute_batch("PRAGMA foreign_keys = OFF")?;
        let still: bool = c.query_row("PRAGMA foreign_keys", [], |r| r.get(0))?;
        if still {
            bail!("foreign keys are still on: exec_attempts can't be rebuilt safely");
        }
    }
    // What's broken already, before the rebuild: only what it adds fails it.
    let broken = |c: &Connection| -> Result<i64> {
        let mut n = 0;
        for table in ["exec_attempts", "exec_bindings"] {
            n += c.query_row(&format!("SELECT COUNT(*) FROM pragma_foreign_key_check('{table}')"), [], |r| r.get::<_, i64>(0))?;
        }
        Ok(n)
    };
    let out = (|| -> Result<()> {
        let tx = c.unchecked_transaction()?;
        let broken_before = if rebuild { broken(&tx)? } else { 0 };
        if rebuild {
            rebuild_attempts(&tx)?;
        }
        for (table, column) in M3_COLUMNS {
            let name = column.split_whitespace().next().unwrap_or_default();
            let has: bool = tx.query_row("SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)", params![table, name], |r| r.get(0))?;
            if !has {
                tx.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column}"))?;
            }
        }
        tx.execute_batch(M3_TABLES)?;
        tx.execute_batch(M3_BACKFILL)?;
        let upgrading: bool = tx.query_row("SELECT NOT EXISTS (SELECT 1 FROM meta WHERE k = ?1)", [META_M3_AT], |r| r.get(0))?;
        if upgrading {
            tx.execute_batch(M3_QUEUE_BACKFILL)?;
        }
        // The next run enters the queue after every old one.
        let max: i64 = tx.query_row("SELECT COALESCE(MAX(queue_seq), 0) FROM exec_runs", [], |r| r.get(0))?;
        let had: Option<String> = tx.query_row("SELECT v FROM meta WHERE k = ?1", [META_QUEUE_SEQ], |r| r.get(0)).optional()?;
        let had = had.and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
        tx.execute("INSERT OR REPLACE INTO meta (k, v) VALUES (?1, ?2)", params![META_QUEUE_SEQ, max.max(had).to_string()])?;
        tx.execute("INSERT OR IGNORE INTO meta (k, v) VALUES (?1, ?2)", params![META_M3_AT, now])?;
        tx.execute("INSERT OR IGNORE INTO meta (k, v) VALUES (?1, ?2)", params![META_CHANGES_EPOCH, new_epoch()])?;
        // Each made again at every open, so a store keeps no older text of one.
        for (name, statement) in m3_triggers() {
            tx.execute_batch(&format!("DROP TRIGGER IF EXISTS {name};\n{statement};"))?;
        }
        if rebuild {
            let after = broken(&tx)?;
            if after > broken_before {
                bail!("rebuilding exec_attempts would leave {} more row(s) whose parent is gone ({broken_before} before it): nothing was changed", after - broken_before);
            }
        }
        tx.commit()?;
        Ok(())
    })();
    if rebuild && fk {
        c.execute_batch("PRAGMA foreign_keys = ON")?;
    }
    out.context("migrating the fleet's placement tables")
}

// ---- M4's tables, columns, triggers and engine backfill -----------------------------

/// Columns M4 adds to the control plane's tables.
pub const M4_COLUMNS: &[(&str, &str)] = &[
    // A controller's `finish`.
    ("exec_runs", "finish_requested_at TEXT"),
    // The lineage's sequence when this writer attempt took A5; NULL for every other attempt.
    ("exec_attempts", "lineage_seq INTEGER"),
    // The worker's last negotiated feature set, JSON array of strings.
    ("exec_workers", "features TEXT"),
    // Set when Register rewrites a pending row in place as a no-op ReleaseOffer.
    ("exec_outbox", "superseded TEXT"),
    // The original WireCommand JSON before Register rewrote `body`, for producers to re-queue.
    ("exec_outbox", "superseded_body TEXT"),
    // When absence proof completed; present in M4_TABLES for fresh stores,
    // listed here so a store migrated by an earlier build of this branch gains it too.
    ("exec_effects", "absence_proved_at TEXT"),
];

/// M4's tables and indexes, each made only if it isn't there.
/// Note: `exec_effects`'s confirmed CHECK uses `reason IS 'resolved'` so a NULL
/// `receipt` with a NULL `reason` is refused in SQLite rather than passing as NULL.
pub const M4_TABLES: &str = r"
CREATE TABLE IF NOT EXISTS exec_effects (
  effect_id TEXT PRIMARY KEY,
  op_key TEXT NOT NULL UNIQUE,             -- ends in :v<n>
  controller TEXT NOT NULL,                -- review | build | owner
  kind TEXT NOT NULL,                      -- EffectKind
  docket TEXT NOT NULL,
  run_id TEXT,                             -- the run whose result it publishes, if any
  repo TEXT NOT NULL,                      -- `owner/name`, lower-cased
  target TEXT NOT NULL,                    -- display, as EffectView.target
  payload TEXT NOT NULL,                   -- the payload blob's digest (in `blobs`)
  basis TEXT,                              -- Basis, JSON; set by E2
  state TEXT NOT NULL CHECK (state IN ('proposed','authorized','sending','confirmed','unknown','denied','invalidated','failed')),
  sends INTEGER NOT NULL DEFAULT 0,        -- sends that may have reached GitHub (deferrals don't count)
  publisher INTEGER,                       -- the publisher generation that last sent it
  receipt TEXT,                            -- ProviderReceipt, JSON
  reason TEXT,                             -- a ReasonCode
  detail TEXT,                             -- the provider's words, display-safe; or the owner's text on E12
  resolved_by TEXT,                        -- who resolved it at E12
  absent_at TEXT,                          -- the first Absent read counted toward two
  absence_proved_at TEXT,                  -- when absence proof completed; cleared at E10
  parent TEXT REFERENCES exec_effects(effect_id),
  next_at TEXT,                            -- the next lookup or deferred send
  handled_at TEXT,                         -- its controller's hook ran
  revision INTEGER NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  sent_at TEXT,
  settled_at TEXT,
  CHECK (state <> 'confirmed' OR receipt IS NOT NULL OR reason IS 'resolved')
);
CREATE INDEX IF NOT EXISTS exec_effects_state ON exec_effects(state, next_at);
CREATE INDEX IF NOT EXISTS exec_effects_docket ON exec_effects(docket, created_at);
CREATE INDEX IF NOT EXISTS exec_effects_unhandled ON exec_effects(state) WHERE handled_at IS NULL AND state IN ('confirmed','failed','invalidated','denied');
CREATE UNIQUE INDEX IF NOT EXISTS exec_effects_sending ON exec_effects(repo) WHERE state = 'sending';

CREATE TABLE IF NOT EXISTS exec_lineages (   -- one writable workspace lineage per Build
  lineage TEXT PRIMARY KEY,                -- build:<docket>
  repo TEXT NOT NULL,
  docket TEXT NOT NULL,
  worker_id TEXT REFERENCES exec_workers(worker_id),  -- its home; NULL while it moves or before its first attempt
  prev_worker TEXT,                        -- the home it's moving away from, never the restore's
  generation INTEGER NOT NULL DEFAULT 1,   -- +1 each time it moves
  checkpoint TEXT,                         -- the verified checkpoint a move restores: the last writer's
  last_writer_run TEXT,                    -- the attempt that last became its writer (A11, A23a)
  last_writer_n INTEGER,
  writer_seq INTEGER NOT NULL DEFAULT 0,   -- raised at A5 of each writer attempt
  state TEXT NOT NULL CHECK (state IN ('live', 'moving', 'parked', 'ended')),
  reason TEXT,
  revision INTEGER NOT NULL DEFAULT 1,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS exec_checkpoints (
  digest TEXT PRIMARY KEY,                 -- the manifest blob's
  lineage TEXT NOT NULL REFERENCES exec_lineages(lineage),
  generation INTEGER NOT NULL,
  run_id TEXT NOT NULL,
  n INTEGER NOT NULL,
  worker_id TEXT NOT NULL,
  tip TEXT NOT NULL,
  tree TEXT NOT NULL,
  files TEXT,                              -- the tar's digest
  state TEXT NOT NULL CHECK (state IN ('pending', 'verified', 'refused')),
  reason TEXT,
  at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS exec_checkpoints_lineage ON exec_checkpoints(lineage, generation, at);

CREATE TABLE IF NOT EXISTS exec_results (    -- what a role handed back
  run_id TEXT NOT NULL,
  n INTEGER NOT NULL,
  name TEXT NOT NULL,
  version INTEGER NOT NULL,                -- 1, 2, …: a new ready marker with other content
  marker TEXT NOT NULL,                    -- the marker's first line: `READY_TO_POST 2222222`
  files TEXT NOT NULL,                     -- JSON [{path, digest, bytes}]
  bundle TEXT,                             -- a ReturnBundle, JSON, when the spec asked for one
  disposition TEXT NOT NULL CHECK (disposition IN ('admitted', 'late')),
  at TEXT NOT NULL,
  PRIMARY KEY (run_id, n, name, version)
);
";

/// M4's change-feed triggers: `effect:` and `lineage:` subjects (writers
/// raise `revision`), `exec_results`
/// writing a `run:` row without touching `exec_runs.revision`, and a worker
/// rename reaching its active lineages' `label`.
pub const M4_TRIGGERS: &str = r"
CREATE TRIGGER IF NOT EXISTS exec_changes_effect_new AFTER INSERT ON exec_effects BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at) VALUES ('effect:' || NEW.effect_id, NEW.revision, 'upsert', NEW.docket, NEW.updated_at);
END;
CREATE TRIGGER IF NOT EXISTS exec_changes_effect AFTER UPDATE OF revision, state, basis, receipt, reason, handled_at, absent_at, absence_proved_at ON exec_effects
  WHEN OLD.revision IS NOT NEW.revision OR OLD.state IS NOT NEW.state OR OLD.basis IS NOT NEW.basis OR OLD.receipt IS NOT NEW.receipt
    OR OLD.reason IS NOT NEW.reason OR OLD.handled_at IS NOT NEW.handled_at OR OLD.absent_at IS NOT NEW.absent_at
    OR OLD.absence_proved_at IS NOT NEW.absence_proved_at BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at) VALUES ('effect:' || NEW.effect_id, NEW.revision, 'upsert', NEW.docket, NEW.updated_at);
END;

CREATE TRIGGER IF NOT EXISTS exec_changes_lineage_new AFTER INSERT ON exec_lineages BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at) VALUES ('lineage:' || NEW.lineage, NEW.revision, 'upsert', NEW.docket, NEW.updated_at);
END;
CREATE TRIGGER IF NOT EXISTS exec_changes_lineage AFTER UPDATE OF revision ON exec_lineages WHEN OLD.revision IS NOT NEW.revision BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at) VALUES ('lineage:' || NEW.lineage, NEW.revision, 'upsert', NEW.docket, NEW.updated_at);
END;
CREATE TRIGGER IF NOT EXISTS exec_changes_worker_lineage AFTER UPDATE OF label ON exec_workers WHEN OLD.label IS NOT NEW.label BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'lineage:' || l.lineage, l.revision, 'upsert', l.docket, NEW.updated_at FROM exec_lineages l
  WHERE l.worker_id = NEW.worker_id AND l.state <> 'ended';
END;

CREATE TRIGGER IF NOT EXISTS exec_changes_result AFTER INSERT ON exec_results BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'run:' || r.run_id, r.revision, 'upsert', r.docket, NEW.at FROM exec_runs r WHERE r.run_id = NEW.run_id;
END;
";

/// `M4_TRIGGERS`, one `(name, statement)` each, in order.
pub fn m4_triggers() -> Vec<(&'static str, &'static str)> {
    triggers_in(M4_TRIGGERS)
}

fn triggers_in(sql: &'static str) -> Vec<(&'static str, &'static str)> {
    const HEAD: &str = "CREATE TRIGGER IF NOT EXISTS ";
    let mut out = Vec::new();
    let mut rest = sql;
    while let Some(at) = rest.find(HEAD) {
        let from = &rest[at..];
        let len = from.find("\nEND;").map_or(from.len(), |i| i + "\nEND".len());
        let name = from[HEAD.len()..].split_whitespace().next().unwrap_or_default();
        out.push((name, &from[..len]));
        rest = &from[len..];
    }
    out
}

/// Meta key recorded the first time a store runs `migrate_m4`.
pub const META_M4_AT: &str = "exec.m4_at";

/// Engine values stored in `review_prs.body` and `build_tasks.body`.
pub const ENGINE_LEGACY: &str = "legacy";
pub const ENGINE_V2: &str = "v2";

/// Resolve a stored `engine` field. An explicit value wins; a missing `engine` is `"v2"`.
pub fn effective_engine(stored: Option<&str>) -> &'static str {
    match stored {
        Some(ENGINE_LEGACY) => ENGINE_LEGACY,
        Some(ENGINE_V2) | None => ENGINE_V2,
        Some(_) => ENGINE_V2,
    }
}

/// Mark every tracked PR and Build in flight without an
/// `engine` field as `"legacy"`. Finished PRs (`merged`, `closed`, `cleaned`)
/// and Builds (`merged`, `closed`, `discarded`), rows that already carry
/// `engine`, and malformed JSON rows are left untouched. Returns `(prs_marked,
/// builds_marked)`.
pub fn mark_in_flight_legacy(c: &Connection) -> Result<(usize, usize)> {
    let prs = c.execute(
        "UPDATE review_prs SET body = json_set(body, '$.engine', ?1)
         WHERE json_valid(body)
           AND json_type(body) = 'object'
           AND json_extract(body, '$.engine') IS NULL
           AND COALESCE(json_extract(body, '$.state'), '') NOT IN ('merged', 'closed', 'cleaned')",
        [ENGINE_LEGACY],
    )?;
    let builds = c.execute(
        "UPDATE build_tasks SET body = json_set(body, '$.engine', ?1)
         WHERE json_valid(body)
           AND json_type(body) = 'object'
           AND json_extract(body, '$.engine') IS NULL
           AND COALESCE(json_extract(body, '$.state'), '') NOT IN ('merged', 'closed', 'discarded')",
        [ENGINE_LEGACY],
    )?;
    Ok((prs, builds))
}

/// M4's storage, called by `store::migrate`
/// right after M3's migration and compaction's index: in one transaction,
/// adds M4's columns, tables and indexes, marks in-flight PRs and Builds as
/// `legacy` at the upgrade, records `exec.m4_at`, and creates M4's feed
/// triggers. Run again, it changes nothing.
pub fn migrate_m4(c: &Connection, now: &str) -> Result<()> {
    let tx = c.unchecked_transaction()?;
    tx.execute_batch(M4_TABLES)?;
    for (table, column) in M4_COLUMNS {
        let name = column.split_whitespace().next().unwrap_or_default();
        let has: bool = tx.query_row("SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)", params![table, name], |r| r.get(0))?;
        if !has {
            tx.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column}"))?;
        }
    }
    let upgrading: bool = tx.query_row("SELECT NOT EXISTS (SELECT 1 FROM meta WHERE k = ?1)", [META_M4_AT], |r| r.get(0))?;
    if upgrading {
        mark_in_flight_legacy(&tx)?;
    }
    tx.execute("INSERT OR IGNORE INTO meta (k, v) VALUES (?1, ?2)", params![META_M4_AT, now])?;
    for (name, statement) in m4_triggers() {
        tx.execute_batch(&format!("DROP TRIGGER IF EXISTS {name};\n{statement};"))?;
    }
    tx.commit()?;
    Ok(())
}

/// The columns M5 adds to `exec_providers` and `exec_workers`.
pub const M5_COLUMNS: &[(&str, &str)] = &[
    ("exec_providers", "last_seen_at TEXT"),
    ("exec_providers", "obs_quality TEXT NOT NULL DEFAULT 'unknown'"),
    ("exec_providers", "boot_id TEXT"),
    ("exec_providers", "minor INTEGER NOT NULL DEFAULT 0"),
    ("exec_providers", "features TEXT"),
    ("exec_workers", "owner_revoked INTEGER NOT NULL DEFAULT 0"),
    ("exec_workers", "volume_released_at TEXT"),
    ("exec_workers", "config_json TEXT NOT NULL DEFAULT '{}'"),
    ("exec_workers", "config_report_json TEXT"),
    ("exec_workers", "pubkey TEXT"),
    ("exec_worker_keys", "pubkey TEXT"),
    ("exec_providers", "pubkey TEXT"),
    ("exec_providers", "health_json TEXT"),
    ("exec_attempts", "pool TEXT"),
];

/// M5's indexes and additive tables (closed-docket sandbox sweep + owner tokens).
pub const M5_INDEXES: &str = r"
CREATE TABLE IF NOT EXISTS exec_owner_tokens (
  token_id TEXT PRIMARY KEY,
  label TEXT NOT NULL,
  token_hash TEXT NOT NULL UNIQUE,
  created_at TEXT NOT NULL,
  last_used_at TEXT,
  revoked_at TEXT
);
CREATE TABLE IF NOT EXISTS exec_adopted_panes (
  worker_id TEXT NOT NULL REFERENCES exec_workers(worker_id),
  block TEXT NOT NULL,
  binding_id TEXT NOT NULL UNIQUE,
  generation INTEGER NOT NULL DEFAULT 1,
  docket TEXT NOT NULL,
  app TEXT NOT NULL,
  cwd TEXT,
  label TEXT NOT NULL DEFAULT '',
  created_at TEXT NOT NULL,
  ended_at TEXT,
  PRIMARY KEY (worker_id, block)
);
CREATE INDEX IF NOT EXISTS exec_adopted_panes_docket ON exec_adopted_panes(docket) WHERE ended_at IS NULL;
CREATE INDEX IF NOT EXISTS exec_workers_unreleased_sandbox
  ON exec_workers(worker_id)
  WHERE kind = 'sandbox' AND state <> 'revoked' AND volume_released_at IS NULL;
CREATE INDEX IF NOT EXISTS exec_attempts_worker_latest
  ON exec_attempts(worker_id, created_at DESC);
";

/// M5's change-feed triggers: provider pool upserts and removals, plus
/// provider observation quality transitions.
pub const M5_TRIGGERS: &str = r"
CREATE TRIGGER IF NOT EXISTS exec_changes_provider_pools_new AFTER INSERT ON exec_providers
  WHEN NEW.state <> 'revoked' AND json_valid(NEW.pools) BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'pool:' || json_extract(value, '$.pool'), NEW.revision, 'upsert', NULL, NEW.updated_at
  FROM json_each(NEW.pools) WHERE json_extract(value, '$.pool') IS NOT NULL;
END;
CREATE TRIGGER IF NOT EXISTS exec_changes_provider_pools AFTER UPDATE OF state, grant_json, label, enrollment, pools ON exec_providers
  WHEN OLD.state IS NOT NEW.state OR OLD.grant_json IS NOT NEW.grant_json OR OLD.label IS NOT NEW.label OR OLD.enrollment IS NOT NEW.enrollment
    OR OLD.pools IS NOT NEW.pools BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'pool:' || json_extract(value, '$.pool'), NEW.revision + 1, 'upsert', NULL, NEW.updated_at
  FROM json_each(CASE WHEN NEW.state <> 'revoked' AND json_valid(NEW.pools) THEN NEW.pools ELSE '[]' END)
  WHERE json_extract(value, '$.pool') IS NOT NULL;
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'pool:' || json_extract(value, '$.pool'), NEW.revision + 1, 'remove', NULL, NEW.updated_at
  FROM json_each(CASE WHEN json_valid(OLD.pools) THEN OLD.pools ELSE '[]' END)
  WHERE json_extract(value, '$.pool') IS NOT NULL
    AND (NEW.state = 'revoked'
         OR json_extract(value, '$.pool') NOT IN (
           SELECT json_extract(value, '$.pool') FROM json_each(CASE WHEN json_valid(NEW.pools) THEN NEW.pools ELSE '[]' END)
           WHERE json_extract(value, '$.pool') IS NOT NULL
         ));
END;
CREATE TRIGGER IF NOT EXISTS exec_changes_provider_obs AFTER UPDATE OF obs_quality ON exec_providers
  WHEN OLD.obs_quality IS NOT NEW.obs_quality
   AND OLD.state IS NEW.state AND OLD.grant_json IS NEW.grant_json AND OLD.label IS NEW.label
   AND OLD.enrollment IS NEW.enrollment AND OLD.pools IS NEW.pools BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  VALUES ('provider:' || NEW.provider_id, NEW.revision, CASE NEW.state WHEN 'revoked' THEN 'remove' ELSE 'upsert' END, NULL, NEW.updated_at);
END;
CREATE TRIGGER IF NOT EXISTS exec_changes_worker_config AFTER UPDATE OF config_json, config_report_json ON exec_workers
  WHEN (OLD.config_json IS NOT NEW.config_json OR OLD.config_report_json IS NOT NEW.config_report_json)
   AND OLD.state IS NEW.state AND OLD.grant_json IS NEW.grant_json AND OLD.label IS NEW.label
   AND OLD.enrollment IS NEW.enrollment AND OLD.key IS NEW.key AND OLD.capabilities IS NEW.capabilities
   AND OLD.obs_quality IS NEW.obs_quality AND OLD.minor IS NEW.minor BEGIN
  UPDATE exec_workers SET revision = revision + 1 WHERE worker_id = NEW.worker_id;
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  VALUES ('worker:' || NEW.worker_id, NEW.revision + 1, CASE NEW.state WHEN 'revoked' THEN 'remove' ELSE 'upsert' END, NULL, NEW.updated_at);
END;
";

/// `M5_TRIGGERS`, one `(name, statement)` each, in order.
pub fn m5_triggers() -> Vec<(&'static str, &'static str)> {
    const HEAD: &str = "CREATE TRIGGER IF NOT EXISTS ";
    let mut out = Vec::new();
    let mut rest = M5_TRIGGERS;
    while let Some(at) = rest.find(HEAD) {
        let from = &rest[at..];
        let len = from.find("\nEND;").map_or(from.len(), |i| i + "\nEND".len());
        let name = from[HEAD.len()..].split_whitespace().next().unwrap_or_default();
        out.push((name, &from[..len]));
        rest = &from[len..];
    }
    out
}

/// Meta key recorded the first time a store runs `migrate_m5`.
pub const META_M5_AT: &str = "exec.m5_at";

/// M5's storage: provider runtime columns and provider-pool feed triggers.
pub fn migrate_m5(c: &Connection, now: &str) -> Result<()> {
    let tx = c.unchecked_transaction()?;
    for (table, column) in M5_COLUMNS {
        let name = column.split_whitespace().next().unwrap_or_default();
        let has: bool = tx.query_row("SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)", params![table, name], |r| r.get(0))?;
        if !has {
            tx.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column}"))?;
        }
    }
    tx.execute_batch(M5_INDEXES)?;
    tx.execute("INSERT OR IGNORE INTO meta (k, v) VALUES (?1, ?2)", params![META_M5_AT, now])?;
    for (name, statement) in m5_triggers() {
        tx.execute_batch(&format!("DROP TRIGGER IF EXISTS {name};\n{statement};"))?;
    }
    tx.commit()?;
    Ok(())
}

/// SQLite can't change a CHECK in place: `exec_attempts` is made again
/// with `SCHEMA`'s statement (the widened CHECK) and the columns migrations add
/// to it (`M3_COLUMNS`), its rows copied across with their rowids, and
/// `SCHEMA`'s indexes on it made again. No `ALTER TABLE … RENAME`, which would
/// quote the table's name in its statement: an upgraded store keeps the
/// very statement a new one has. A column the old table has that neither
/// names (a development build's) fails the rebuild, and so the upgrade,
/// whole: nothing is dropped quietly. A later milestone's rebuild (M4's)
/// lists its table's statement and migration columns the same way.
fn rebuild_attempts(c: &Connection) -> Result<()> {
    let statement = |head: &str| -> Result<String> {
        SCHEMA.split(";\n").find(|st| st.lines().any(|l| l.trim_start().starts_with(head))).map(str::to_string).ok_or_else(|| anyhow!("the schema has no {head}"))
    };
    let columns = |table: &str| -> Result<Vec<String>> {
        let mut st = c.prepare("SELECT name FROM pragma_table_info(?1) ORDER BY cid")?;
        Ok(st.query_map([table], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    };
    let old = columns("exec_attempts")?;
    c.execute_batch(&format!("CREATE TABLE exec_attempts_m3 AS SELECT rowid AS m3_rowid, {} FROM exec_attempts ORDER BY rowid; DROP TABLE exec_attempts;", old.join(", ")))?;
    c.execute_batch(&statement("CREATE TABLE IF NOT EXISTS exec_attempts (")?)?;
    for (_, column) in M3_COLUMNS.iter().filter(|(t, _)| *t == "exec_attempts") {
        c.execute_batch(&format!("ALTER TABLE exec_attempts ADD COLUMN {column}"))?;
    }
    let new = columns("exec_attempts")?;
    let unknown: Vec<&String> = old.iter().filter(|x| !new.contains(x)).collect();
    if !unknown.is_empty() {
        bail!("exec_attempts has column(s) this build doesn't know, {unknown:?}: it isn't rebuilt, and nothing was changed");
    }
    let cols = old.join(", ");
    c.execute_batch(&format!("INSERT INTO exec_attempts (rowid, {cols}) SELECT m3_rowid, {cols} FROM exec_attempts_m3 ORDER BY m3_rowid; DROP TABLE exec_attempts_m3;"))?;
    for index in ["exec_attempts_active", "exec_attempts_writer", "exec_attempts_worker"] {
        c.execute_batch(&statement(&format!("CREATE {}INDEX IF NOT EXISTS {index} ", if index == "exec_attempts_worker" { "" } else { "UNIQUE " }))?)?;
    }
    Ok(())
}

/// A new feed epoch: 16 random hex digits.
pub fn new_epoch() -> String {
    crate::record::hex::encode(&crate::record::keys::random32()[..8])
}

/// The file beside a store that keeps a copy of its instance:
/// `<WH_STATE>/store-instance` beside `wheelhouse.db`.
pub const STORE_INSTANCE_FILE: &str = "store-instance";

/// What the store-instance check found at open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Instance {
    /// The store and the file beside it agree.
    Kept,
    /// The store's first open since M3: an instance made, in both places.
    Made,
    /// The store isn't the one the file names (a copy, or no file): a new
    /// feed epoch, a new instance in both places, and the authority raised.
    Rotated { epoch: String, authority: u64 },
}

/// The store-instance check, at every open: a database copied from a
/// backup brings an `exec.store_instance` that doesn't match the file
/// beside it (or there's no file), and a store older than M3 copied where
/// an M3 store was has none while the file is there; either way every
/// client's cursor is made stale (a new `exec.changes_epoch`, 410 for each)
/// and `exec.authority` rises, before anything is served.
/// A whole folder restored with its file (Time Machine, `cp -R` of
/// `WH_STATE`) can't be told from a restart: `wh store restore` is the
/// supported path, and `wh store rotate` follows a folder restore.
pub fn check_instance(c: &Connection, file: &std::path::Path) -> Result<Instance> {
    let had: Option<String> = c.query_row("SELECT v FROM meta WHERE k = ?1", [META_STORE_INSTANCE], |r| r.get(0)).optional()?;
    let beside = match std::fs::read_to_string(file) {
        Ok(v) => Some(v.trim().to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(anyhow!(e).context(format!("reading {}", file.display()))),
    };
    match (had, beside) {
        // A store older than M3 where an M3 store's file is: a restore of
        // an older backup over it.
        (None, Some(_)) => rotate_instance(c, file),
        (None, None) => {
            let made = new_instance();
            c.execute("INSERT OR REPLACE INTO meta (k, v) VALUES (?1, ?2)", params![META_STORE_INSTANCE, made])?;
            write_instance(file, &made)?;
            Ok(Instance::Made)
        }
        (Some(m), Some(b)) if b == m => Ok(Instance::Kept),
        (Some(_), _) => rotate_instance(c, file),
    }
}

/// A restored store's rotation: a new feed epoch and a new store
/// instance, in the store and the file beside it, and `exec.authority`
/// raised by one, in one transaction. `Store::restore_from` and the check
/// at open both use it.
pub fn rotate_instance(c: &Connection, file: &std::path::Path) -> Result<Instance> {
    let (epoch, made, authority) = rotate_meta(c)?;
    // After the store: a crash between the two rotates again at the next
    // open, which is harmless.
    write_instance(file, &made)?;
    Ok(Instance::Rotated { epoch, authority })
}

/// The store's half of a rotation, in one transaction: a new feed epoch, a
/// new store instance and the authority raised by one. What it wrote:
/// (epoch, instance, authority). The file beside the store is the caller's.
///
/// Invariant for `exec.authority_effects_hwm`: `exec_effects` rows are never
/// deleted or replaced in place, so SQLite rowids grow monotonically and every
/// post-restore insert lands strictly above `hwm`. If settled effects are ever
/// compacted or deleted, replace this rowid mark with a per-row
/// `created_authority` column.
pub fn rotate_meta(c: &Connection) -> Result<(String, String, u64)> {
    let (epoch, made) = (new_epoch(), new_instance());
    let tx = c.unchecked_transaction()?;
    let authority = authority(&tx)? + 1;
    let has_effects: bool = tx.query_row("SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'exec_effects')", [], |r| r.get(0))?;
    let effects_hwm: i64 = if has_effects { tx.query_row("SELECT COALESCE(MAX(rowid), 0) FROM exec_effects", [], |r| r.get(0))? } else { 0 };
    for (k, v) in [
        (META_CHANGES_EPOCH, epoch.clone()),
        (META_STORE_INSTANCE, made.clone()),
        (META_AUTHORITY, authority.to_string()),
        (META_AUTHORITY_AT, crate::time::now_ms()),
        (META_AUTHORITY_EFFECTS_HWM, effects_hwm.to_string()),
    ] {
        tx.execute("INSERT OR REPLACE INTO meta (k, v) VALUES (?1, ?2)", params![k, v])?;
    }
    tx.commit()?;
    Ok((epoch, made, authority))
}

fn new_instance() -> String {
    crate::record::hex::encode(&crate::record::keys::random32()[..16])
}

/// Write the file whole or not at all.
pub fn write_instance(file: &std::path::Path, v: &str) -> Result<()> {
    let tmp = file.with_extension("tmp");
    std::fs::write(&tmp, format!("{v}\n")).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, file).with_context(|| format!("writing {}", file.display()))?;
    Ok(())
}

/// Meta keys: this control plane's ID, made once; its authority
/// generation; and its embedded worker.
pub const META_CONTROL: &str = "exec.control_id";
pub const META_AUTHORITY: &str = "exec.authority";
pub const META_AUTHORITY_AT: &str = "exec.authority_at";
pub const META_AUTHORITY_EFFECTS_HWM: &str = "exec.authority_effects_hwm";
pub const META_EMBEDDED: &str = "exec.embedded_worker";

/// A new 128-bit ID: 32 lowercase hex on the wire.
pub fn new_id() -> Id128 {
    #[cfg(test)]
    if let Some(id) = NEXT_IDS.with(|q| q.borrow_mut().pop_front()) {
        return id;
    }
    let r = crate::record::keys::random32();
    let mut b = [0u8; 16];
    b.copy_from_slice(&r[..16]);
    Id128::from_bytes(b)
}

/// An enum's snake-case word, as the tables keep it (`running`, `not_started`).
pub fn word<T: Serialize>(x: &T) -> String {
    match serde_json::to_value(x) {
        Ok(serde_json::Value::String(s)) => s,
        other => panic!("not a one-word enum: {other:?}"),
    }
}

/// An enum from the word a table keeps.
pub fn parse<T: DeserializeOwned>(s: &str) -> Result<T> {
    serde_json::from_value(serde_json::Value::String(s.to_string())).with_context(|| format!("{s:?} isn't a value this build knows"))
}

fn parse_opt<T: DeserializeOwned>(s: Option<String>) -> Result<Option<T>> {
    s.map(|x| parse(&x)).transpose()
}

/// An M3 column's word this build may not know (a newer build's, read
/// after a rollback): none, said once per word, never an error.
fn lenient<T: DeserializeOwned>(column: &str, s: Option<String>) -> Option<T> {
    static SAID: std::sync::Mutex<Option<std::collections::BTreeSet<String>>> = std::sync::Mutex::new(None);
    let word = s?;
    match parse(&word) {
        Ok(v) => Some(v),
        Err(_) => {
            if SAID.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert(format!("{column}={word}")) {
                say!("runs: exec_runs.{column} {word:?} isn't one this build knows: read as none");
            }
            None
        }
    }
}

fn id<T>(s: &str, make: impl FnOnce(Id128) -> T) -> Result<T> {
    Ok(make(Id128::parse(s).map_err(|e| anyhow!("{s:?}: {e}"))?))
}

/// This control plane's ID, made the first time it's asked for.
pub fn control_id(c: &Connection) -> Result<ControlId> {
    c.execute("INSERT OR IGNORE INTO meta (k, v) VALUES (?1, ?2)", params![META_CONTROL, new_id().hex()])?;
    let v: String = c.query_row("SELECT v FROM meta WHERE k = ?1", [META_CONTROL], |r| r.get(0))?;
    id(&v, ControlId)
}

/// This control plane's authority generation: 1 until a deliberate restore.
pub fn authority(c: &Connection) -> Result<u64> {
    let v: Option<String> = c.query_row("SELECT v FROM meta WHERE k = ?1", [META_AUTHORITY], |r| r.get(0)).optional()?;
    Ok(v.and_then(|v| v.parse().ok()).unwrap_or(1))
}

// ---- workers -----------------------------------------------------------------

/// A worker, as `exec_workers` keeps it: the columns the control plane reads.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkerRow {
    pub worker_id: WorkerId,
    pub kind: String,
    pub label: String,
    pub key: Option<String>,
    pub pubkey: Option<String>,
    pub enrollment: u32,
    pub state: String,
}

pub fn worker(c: &Connection, w: WorkerId) -> Result<Option<WorkerRow>> {
    type Raw = (String, String, String, Option<String>, Option<String>, u32, String);
    let row: Option<Raw> = c
        .query_row("SELECT worker_id, kind, label, key, pubkey, enrollment, state FROM exec_workers WHERE worker_id = ?1", [w.hex()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))
        })
        .optional()?;
    row.map(|(w, kind, label, key, pubkey, enrollment, state)| Ok(WorkerRow { worker_id: id(&w, WorkerId)?, kind, label, key, pubkey, enrollment, state })).transpose()
}

/// Read the current `Grant` for `w`, if present.
pub fn worker_grant(c: &Connection, w: WorkerId) -> Result<Option<crate::execution::worker::Grant>> {
    let raw: Option<String> = c.query_row("SELECT grant_json FROM exec_workers WHERE worker_id = ?1", [w.hex()], |r| r.get(0)).optional()?;
    raw.map(|s| serde_json::from_str(&s).map_err(Into::into)).transpose()
}

/// Read the control-plane managed `WorkerConfig` for `w` (defaulting to revision 0 / empty).
pub fn worker_config(c: &Connection, w: WorkerId) -> Result<crate::execution::worker::WorkerConfig> {
    let raw: Option<String> = c.query_row("SELECT config_json FROM exec_workers WHERE worker_id = ?1", [w.hex()], |r| r.get(0)).optional()?;
    Ok(raw.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default())
}

/// Read the worker's last reported `WorkerConfigReport`, if any.
pub fn worker_config_report(c: &Connection, w: WorkerId) -> Result<Option<crate::execution::worker::WorkerConfigReport>> {
    let raw: Option<Option<String>> = c.query_row("SELECT config_report_json FROM exec_workers WHERE worker_id = ?1", [w.hex()], |r| r.get(0)).optional()?;
    Ok(raw.flatten().and_then(|s| serde_json::from_str(&s).ok()))
}

/// A provider, as `exec_providers` keeps it: the columns the control plane reads.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderRow {
    pub provider_id: crate::execution::ids::ProviderId,
    pub kind: String,
    pub label: String,
    pub key: String,
    pub pubkey: Option<String>,
    pub enrollment: u32,
    pub state: String,
    pub revision: u64,
    pub grant_json: String,
    pub pools: Option<String>,
    pub last_seen_at: Option<String>,
    pub obs_quality: String,
    pub health_json: Option<String>,
}

pub fn provider(c: &Connection, p: crate::execution::ids::ProviderId) -> Result<Option<ProviderRow>> {
    type Raw = (String, String, String, String, Option<String>, u32, String, i64, String, Option<String>, Option<String>, String, Option<String>);
    let row: Option<Raw> = c
        .query_row(
            "SELECT provider_id, kind, label, key, pubkey, enrollment, state, revision, grant_json, pools, last_seen_at, obs_quality, health_json FROM exec_providers WHERE provider_id = ?1",
            [p.hex()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?, r.get(12)?)),
        )
        .optional()?;
    row.map(|(pid, kind, label, key, pubkey, enrollment, state, revision, grant_json, pools, last_seen_at, obs_quality, health_json)| {
        Ok(ProviderRow {
            provider_id: id(&pid, crate::execution::ids::ProviderId)?,
            kind,
            label,
            key,
            pubkey,
            enrollment,
            state,
            revision: revision.max(0) as u64,
            grant_json,
            pools,
            last_seen_at,
            obs_quality,
            health_json,
        })
    })
    .transpose()
}

/// The `(provider_id, sandbox)` for a sandbox worker, or `None` for any other worker.
pub fn sandbox_worker_info(c: &Connection, w: WorkerId) -> Result<Option<(crate::execution::ids::ProviderId, String)>> {
    let row: Option<(Option<String>, Option<String>)> =
        c.query_row("SELECT provider_id, sandbox FROM exec_workers WHERE worker_id = ?1 AND kind = 'sandbox'", [w.hex()], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    match row {
        Some((Some(p), Some(s))) => Ok(Some((id(&p, crate::execution::ids::ProviderId)?, s))),
        _ => Ok(None),
    }
}

/// The sandbox worker row for `(provider, sandbox)`, if one exists.
pub fn sandbox_worker_by(c: &Connection, p: crate::execution::ids::ProviderId, sandbox: &str) -> Result<Option<WorkerRow>> {
    type Raw = (String, String, String, Option<String>, Option<String>, u32, String);
    let row: Option<Raw> = c
        .query_row("SELECT worker_id, kind, label, key, pubkey, enrollment, state FROM exec_workers WHERE provider_id = ?1 AND sandbox = ?2", params![p.hex(), sandbox], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))
        })
        .optional()?;
    row.map(|(w, kind, label, key, pubkey, enrollment, state)| Ok(WorkerRow { worker_id: id(&w, WorkerId)?, kind, label, key, pubkey, enrollment, state })).transpose()
}

/// The embedded worker, once the control plane has enrolled it.
pub fn embedded_worker(c: &Connection) -> Result<Option<WorkerId>> {
    let v: Option<String> = c.query_row("SELECT v FROM meta WHERE k = ?1", [META_EMBEDDED], |r| r.get(0)).optional()?;
    v.map(|v| id(&v, WorkerId)).transpose()
}

/// One-shot migration marker recording that pre-M4 embedded worker grants
/// lacking `projects` have been upgraded once without re-widening later owner edits.
const META_EMBEDDED_PROJECTS_MIGRATED: &str = "exec.embedded_projects_migrated";

/// The control plane enrolls its own embedded worker: an
/// `exec_workers` row, `kind: embedded`, the owner's trust and every role,
/// and `exec.embedded_worker` naming it. Again with the same worker: its
/// label and key are kept up to date. A worker ID other than the one named
/// is refused: one embedded worker per control plane.
pub fn enroll_embedded(c: &Connection, worker: WorkerId, label: &str, key: &str, at: &str) -> Result<()> {
    enroll_embedded_with_pub(c, worker, label, key, None, at)
}

/// Like [`enroll_embedded`], also storing the optional base64 raw public key
/// (`Some` for ML-DSA-65, `None` for legacy Ed25519).
pub fn enroll_embedded_with_pub(c: &Connection, worker: WorkerId, label: &str, key: &str, pubkey: Option<&str>, at: &str) -> Result<()> {
    if let Some(had) = embedded_worker(c)?
        && had != worker
    {
        bail!("this control plane's embedded worker is {had}, not {worker}");
    }
    let grant = serde_json::json!({
        "revision": 1,
        "projects": ["*"],
        "roles": [RoleKind::Agent, RoleKind::Reviewer, RoleKind::Checker, RoleKind::Builder, RoleKind::Helper],
        "max_slots": u32::MAX,
        "trust": "owner",
    });
    c.execute(
        "INSERT INTO exec_workers (worker_id, kind, label, key, pubkey, enrollment, state, grant_json, created_at, updated_at)
         VALUES (?1, 'embedded', ?2, ?3, ?4, 1, 'active', ?5, ?6, ?6)
         ON CONFLICT (worker_id) DO UPDATE SET label = ?2, key = ?3, pubkey = ?4, updated_at = ?6",
        params![worker.hex(), label, key, pubkey, grant.to_string(), at],
    )?;
    let migrated: Option<String> = c.query_row("SELECT v FROM meta WHERE k = ?1", [META_EMBEDDED_PROJECTS_MIGRATED], |r| r.get(0)).optional()?;
    if migrated.is_none() {
        c.execute(
            "UPDATE exec_workers
             SET grant_json = json_set(
                     grant_json,
                     '$.projects', json('[\"*\"]'),
                     '$.revision', COALESCE(json_extract(grant_json, '$.revision'), 1) + 1
                 ),
                 updated_at = ?2
             WHERE worker_id = ?1
               AND kind = 'embedded'
               AND (json_type(grant_json, '$.projects') IS NULL OR json_type(grant_json, '$.projects') = 'null')",
            params![worker.hex(), at],
        )?;
        c.execute("INSERT OR REPLACE INTO meta (k, v) VALUES (?1, '1')", [META_EMBEDDED_PROJECTS_MIGRATED])?;
    }
    c.execute("INSERT OR REPLACE INTO meta (k, v) VALUES (?1, ?2)", params![META_EMBEDDED, worker.hex()])?;
    Ok(())
}

// ---- runs ------------------------------------------------------------------------

/// A run, as `exec_runs` keeps it.
#[derive(Clone, Debug, PartialEq)]
pub struct RunRow {
    pub run_id: RunId,
    pub docket: String,
    pub ordinal: u32,
    pub role_kind: RoleKind,
    pub role_instance: Option<String>,
    /// The normalized spec's canonical bytes.
    pub spec: String,
    pub spec_digest: Digest,
    /// The effective policy (`Policy`), JSON.
    pub policy: String,
    pub principal: String,
    pub origin: String,
    pub made_docket: bool,
    pub desired: Desired,
    pub status: RunStatus,
    pub revision: u64,
    pub current_n: Option<u32>,
    pub queue: Option<Queue>,
    pub requeues: u32,
    pub outcome: Option<Outcome>,
    pub parent_run: Option<RunId>,
    pub holds_role: bool,
    pub created_at: String,
    pub updated_at: String,
    /// M3: who it competes with for its turn (`ProjectKey`), set at
    /// accept and kept; none on a run older than M3 whose spec named none.
    pub project: Option<String>,
    /// M3: the spec's priority, for queries.
    pub priority: Option<Priority>,
    /// M3: its place in the queue, set each time R1 or R5 queues it (R4 keeps it).
    pub queue_seq: Option<u64>,
    /// M3: set with `queue_seq`; aging counts from it.
    pub queued_at: Option<String>,
    /// M3: the submitting endpoint's worker, for `auto`.
    pub origin_worker: Option<WorkerId>,
    /// M4: when a controller asked to finish the run.
    pub finish_requested_at: Option<String>,
}

impl RunRow {
    /// `D-12/r2`: for people only.
    pub fn alias(&self) -> String {
        format!("{}/r{}", self.docket, self.ordinal)
    }

    /// The normalized spec it was accepted with.
    pub fn spec(&self) -> Result<RunSpec> {
        serde_json::from_str(&self.spec).with_context(|| format!("{}'s spec", self.alias()))
    }

    /// The effective policy it was accepted with.
    pub fn policy(&self) -> Policy {
        serde_json::from_str(&self.policy).unwrap_or_default()
    }

    /// The role as the API shows it: the spec's, or its kind and instance.
    pub fn role(&self) -> RoleSpec {
        self.spec().map(|s| s.role).unwrap_or(RoleSpec { kind: self.role_kind, instance: self.role_instance.clone(), label: None, round: None })
    }

    /// What `GET /api/v1/runs/{run}` and the accept answer show.
    pub fn state(&self, attempts: Vec<AttemptState>) -> RunState {
        self.state_with(attempts, Vec::new())
    }

    /// [`Self::state`] with the run's admitted results.
    pub fn state_with(&self, attempts: Vec<AttemptState>, results: Vec<ResultView>) -> RunState {
        RunState {
            run: self.run_id,
            alias: self.alias(),
            docket: self.docket.clone(),
            role: self.role(),
            spec_digest: self.spec_digest.clone(),
            desired: self.desired,
            status: self.status,
            revision: self.revision,
            queue: self.queue.as_ref().map(|q| QueueReason { code: q.code, text: q.text.clone(), since: q.since.clone(), stage: q.stage }),
            current: self.current_n,
            outcome: self.outcome,
            project: self.project.clone(),
            priority: self.priority,
            created_at: self.created_at.clone(),
            updated_at: self.updated_at.clone(),
            attempts,
            results,
            finish_requested_at: self.finish_requested_at.clone(),
        }
    }
}

/// Why a queued run waits (`exec_runs.queue_*`; `QueueReason` on the API).
#[derive(Clone, Debug, PartialEq)]
pub struct Queue {
    pub code: ReasonCode,
    pub text: String,
    pub since: String,
    /// The stored reason's stage, `exec_runs.queue_stage` (M3).
    pub stage: Option<crate::execution::placement::Stage>,
}

/// The effective policy `exec_runs.policy` keeps: what the
/// dispatcher derived for the run and the control plane needs again at
/// admission. Fields it doesn't know are kept, for the dispatcher's own.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Policy {
    /// The runtime session the pane opens in (`wheelhouse`, `wheelhouse-review`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session_label: String,
    /// A fixed pane label (Build's), else the docket's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The folder the agent runs in, as the record shows it (`~/git/api`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shown: Option<String>,
    /// What the wrapper execs once activated (A10's `Activate.launch`): the
    /// argv, env, unset and folder the dispatcher derived. None: the run
    /// isn't dispatched (attached, basic).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<crate::execution::wire::Launch>,
    #[serde(flatten)]
    pub rest: serde_json::Map<String, serde_json::Value>,
}

const RUN_COLS: &str = "run_id, docket, ordinal, role_kind, role_instance, spec, spec_digest, policy, principal, origin, made_docket, desired, status, revision, current_n, queue_code, queue_text, queue_since, requeues, outcome, parent_run, holds_role, created_at, updated_at, project, priority, queue_seq, queued_at, origin_worker, queue_stage, finish_requested_at";

fn run_row(r: &rusqlite::Row) -> rusqlite::Result<RawRun> {
    Ok(RawRun {
        run_id: r.get(0)?,
        docket: r.get(1)?,
        ordinal: r.get(2)?,
        role_kind: r.get(3)?,
        role_instance: r.get(4)?,
        spec: r.get(5)?,
        spec_digest: r.get(6)?,
        policy: r.get(7)?,
        principal: r.get(8)?,
        origin: r.get(9)?,
        made_docket: r.get(10)?,
        desired: r.get(11)?,
        status: r.get(12)?,
        revision: r.get(13)?,
        current_n: r.get(14)?,
        queue_code: r.get(15)?,
        queue_text: r.get(16)?,
        queue_since: r.get(17)?,
        requeues: r.get(18)?,
        outcome: r.get(19)?,
        parent_run: r.get(20)?,
        holds_role: r.get(21)?,
        created_at: r.get(22)?,
        updated_at: r.get(23)?,
        project: r.get(24)?,
        priority: r.get(25)?,
        queue_seq: r.get(26)?,
        queued_at: r.get(27)?,
        origin_worker: r.get(28)?,
        queue_stage: r.get(29)?,
        finish_requested_at: r.get(30)?,
    })
}

struct RawRun {
    run_id: String,
    docket: String,
    ordinal: u32,
    role_kind: String,
    role_instance: Option<String>,
    spec: String,
    spec_digest: String,
    policy: String,
    principal: String,
    origin: String,
    made_docket: bool,
    desired: String,
    status: String,
    revision: i64,
    current_n: Option<u32>,
    queue_code: Option<String>,
    queue_text: Option<String>,
    queue_since: Option<String>,
    requeues: u32,
    outcome: Option<String>,
    parent_run: Option<String>,
    holds_role: bool,
    created_at: String,
    updated_at: String,
    project: Option<String>,
    priority: Option<String>,
    queue_seq: Option<i64>,
    queued_at: Option<String>,
    origin_worker: Option<String>,
    queue_stage: Option<String>,
    finish_requested_at: Option<String>,
}

impl RawRun {
    fn read(self) -> Result<RunRow> {
        let queue = match (self.queue_code, self.queue_text, self.queue_since) {
            (Some(code), text, since) => {
                Some(Queue { code: parse(&code)?, text: text.unwrap_or_default(), since: since.unwrap_or_default(), stage: lenient("queue_stage", self.queue_stage) })
            }
            _ => None,
        };
        Ok(RunRow {
            run_id: id(&self.run_id, RunId)?,
            docket: self.docket,
            ordinal: self.ordinal,
            role_kind: parse(&self.role_kind)?,
            role_instance: self.role_instance,
            spec: self.spec,
            spec_digest: Digest::parse(&self.spec_digest).map_err(|e| anyhow!("{e}"))?,
            policy: self.policy,
            principal: self.principal,
            origin: self.origin,
            made_docket: self.made_docket,
            desired: parse(&self.desired)?,
            status: parse(&self.status)?,
            revision: self.revision as u64,
            current_n: self.current_n,
            queue,
            requeues: self.requeues,
            outcome: parse_opt(self.outcome)?,
            parent_run: self.parent_run.map(|p| id(&p, RunId)).transpose()?,
            holds_role: self.holds_role,
            created_at: self.created_at,
            updated_at: self.updated_at,
            project: self.project,
            priority: lenient("priority", self.priority),
            queue_seq: self.queue_seq.map(|n| n as u64),
            queued_at: self.queued_at,
            origin_worker: self.origin_worker.map(|w| id(&w, WorkerId)).transpose()?,
            finish_requested_at: self.finish_requested_at,
        })
    }
}

pub fn run(c: &Connection, run: RunId) -> Result<Option<RunRow>> {
    let raw = c.query_row(&format!("SELECT {RUN_COLS} FROM exec_runs WHERE run_id = ?1"), [run.hex()], run_row).optional()?;
    raw.map(RawRun::read).transpose()
}

/// A docket's runs, by ordinal.
/// Whether a run on `docket` other than `except` hasn't ended
/// (Unknown, Quarantined and Stopping count as live): the docket isn't
/// closed by an automatic close then.
pub fn live_runs_on(c: &Connection, docket: &str, except: Option<RunId>) -> Result<bool> {
    let except = except.map(|r| r.hex()).unwrap_or_default();
    Ok(c.query_row("SELECT EXISTS (SELECT 1 FROM exec_runs WHERE docket = ?1 AND status <> 'ended' AND run_id <> ?2)", params![docket, except], |r| r.get(0))?)
}

pub fn runs_on(c: &Connection, docket: &str) -> Result<Vec<RunRow>> {
    let mut st = c.prepare(&format!("SELECT {RUN_COLS} FROM exec_runs WHERE docket = ?1 ORDER BY ordinal"))?;
    let raws = st.query_map([docket], run_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
    raws.into_iter().map(RawRun::read).collect()
}

/// The live run holding a role instance, if one does (`exec_runs_role`).
pub fn run_holding(c: &Connection, instance: &str) -> Result<Option<RunRow>> {
    let raw = c.query_row(&format!("SELECT {RUN_COLS} FROM exec_runs WHERE role_instance = ?1 AND holds_role = 1"), [instance], run_row).optional()?;
    raw.map(RawRun::read).transpose()
}

/// A new run's row (R1): queued, revision 1, the docket's next ordinal.
pub struct NewRun<'a> {
    pub run_id: RunId,
    pub docket: &'a str,
    pub spec: &'a RunSpec,
    pub spec_bytes: &'a str,
    pub spec_digest: &'a Digest,
    pub policy: &'a str,
    pub principal: &'a str,
    pub origin: &'a str,
    pub made_docket: bool,
    pub parent_run: Option<RunId>,
    pub at: &'a str,
    /// M3: its `ProjectKey`, as normalization decided it; none takes
    /// [`project_of`] the spec.
    pub project: Option<&'a str>,
    /// M3: the submitting endpoint's worker, if one submitted it.
    pub origin_worker: Option<WorkerId>,
}

/// A spec's project by its workspace alone (M3's backfill): `repo:<owner/name>`
/// for Git, `folder:<path>` for a folder. Normalization maps a folder inside
/// a configured repo to its repo; this is the rule without it.
pub fn project_of(spec: &RunSpec) -> String {
    match &spec.workspace {
        crate::execution::spec::WorkspaceSpec::Git { repo, .. } => format!("repo:{repo}"),
        crate::execution::spec::WorkspaceSpec::Folder { path } => format!("folder:{path}"),
    }
}

/// The next place in the queue (`exec.queue_seq` + 1): R1 and R5 take one.
pub fn next_queue_seq(c: &Connection) -> Result<u64> {
    let had: Option<String> = c.query_row("SELECT v FROM meta WHERE k = ?1", [META_QUEUE_SEQ], |r| r.get(0)).optional()?;
    let n = had.and_then(|v| v.parse::<u64>().ok()).unwrap_or(0) + 1;
    c.execute("INSERT OR REPLACE INTO meta (k, v) VALUES (?1, ?2)", params![META_QUEUE_SEQ, n.to_string()])?;
    Ok(n)
}

/// Insert a run (R1) and give it the docket's next ordinal: its alias's `rn`.
/// It enters the queue last: the next `queue_seq`, queued now.
pub fn insert_run(c: &Connection, n: &NewRun<'_>) -> Result<u32> {
    let ordinal: u32 = c.query_row("SELECT COALESCE(MAX(ordinal), 0) + 1 FROM exec_runs WHERE docket = ?1", [n.docket], |r| r.get(0))?;
    let project = n.project.map_or_else(|| project_of(n.spec), str::to_string);
    let queue_seq = next_queue_seq(c)?;
    c.execute(
        "INSERT INTO exec_runs (run_id, docket, ordinal, role_kind, role_instance, spec, spec_digest, policy, principal, origin, made_docket, desired, status, revision, parent_run, created_at, updated_at,
           project, priority, queue_seq, queued_at, origin_worker)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'run', 'queued', 1, ?12, ?13, ?13, ?14, ?15, ?16, ?13, ?17)",
        params![
            n.run_id.hex(),
            n.docket,
            ordinal,
            word(&n.spec.role.kind),
            n.spec.role.instance,
            n.spec_bytes,
            n.spec_digest.as_str(),
            n.policy,
            n.principal,
            n.origin,
            n.made_docket,
            n.parent_run.map(|p| p.hex()),
            n.at,
            project,
            word(&n.spec.priority),
            queue_seq as i64,
            n.origin_worker.map(|w| w.hex())
        ],
    )?;
    Ok(ordinal)
}

/// Write a run's changed columns back, a revision on (+1 per
/// committed change), unless nothing changed.
pub fn put_run(c: &Connection, was: &RunRow, now: &RunRow, at: &str) -> Result<RunRow> {
    put_run_moved(c, was, now, at, false)
}

/// `put_run`, a revision on even when its row is the same: `moved` says
/// its current attempt's phase changed, which is a change of the run's too
/// (Offered to Reserved leaves it `placing`, a revision on).
pub fn put_run_moved(c: &Connection, was: &RunRow, now: &RunRow, at: &str, moved: bool) -> Result<RunRow> {
    if was == now && !moved {
        return Ok(now.clone());
    }
    let mut next = now.clone();
    next.revision = was.revision + 1;
    next.updated_at = at.to_string();
    // A run queued with no place (one an older build made after the
    // upgrade) takes the next one.
    if next.status == RunStatus::Queued && next.queue_seq.is_none() {
        next.queue_seq = Some(next_queue_seq(c)?);
        next.queued_at = Some(at.to_string());
    }
    let (qc, qt, qs, stage) = match &next.queue {
        Some(q) => (Some(word(&q.code)), Some(q.text.clone()), Some(q.since.clone()), q.stage.map(|s| word(&s))),
        None => (None, None, None, None),
    };
    let n = c.execute(
        "UPDATE exec_runs SET desired = ?2, status = ?3, revision = ?4, current_n = ?5, queue_code = ?6, queue_text = ?7, queue_since = ?8, requeues = ?9,
           outcome = ?10, holds_role = ?11, updated_at = ?12, queue_stage = ?14, queue_seq = ?15, queued_at = ?16, finish_requested_at = ?17 WHERE run_id = ?1 AND revision = ?13",
        params![
            next.run_id.hex(),
            word(&next.desired),
            word(&next.status),
            next.revision as i64,
            next.current_n,
            qc,
            qt,
            qs,
            next.requeues,
            next.outcome.map(|o| word(&o)),
            next.holds_role,
            at,
            was.revision as i64,
            stage,
            next.queue_seq.map(|n| n as i64),
            next.queued_at,
            next.finish_requested_at
        ],
    )?;
    if n != 1 {
        bail!("{} changed underneath (revision {})", was.alias(), was.revision);
    }
    Ok(next)
}

// ---- attempts -----------------------------------------------------------------------

/// An attempt, as `exec_attempts` keeps it.
#[derive(Clone, Debug, PartialEq)]
pub struct AttemptRow {
    pub run_id: RunId,
    pub n: u32,
    pub worker_id: Option<WorkerId>,
    pub provider_id: Option<crate::execution::ids::ProviderId>,
    pub phase: AttemptPhase,
    pub prior_phase: Option<AttemptPhase>,
    pub reason: Option<ReasonCode>,
    pub revision: u64,
    pub activation: ActivationMode,
    pub kind: AttemptKind,
    pub held: bool,
    pub offer_id: Option<OfferId>,
    pub workspace_key: Option<String>,
    pub outcome: Option<Outcome>,
    pub end_reason: Option<ReasonCode>,
    pub exit: Option<i32>,
    pub receipt: Option<Digest>,
    pub ended_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// Its worker's enrollment: the one that reserved it, moved forward by a
    /// rotation. Not written by `put_attempt`.
    pub enrollment: Option<u32>,
    /// M3: the enrollment that reserved it: a receipt's
    /// enrollment is at least this.
    pub first_enrollment: Option<u32>,
    /// M4: the lineage's `writer_seq` when this writer attempt
    /// took A5; none for every other attempt.
    pub lineage_seq: Option<u64>,
    /// Provider pool name (`<provider>:<pool>`) when offered to a provider pool
    /// (whether via explicit `Placement::Pool` or opted-in `Placement::Auto`).
    pub pool: Option<String>,
}

impl AttemptRow {
    pub fn attempt_ref(&self) -> AttemptRef {
        AttemptRef { run: self.run_id, n: self.n }
    }

    /// What `step()` knows of it.
    pub fn attempt(&self) -> Attempt {
        Attempt { phase: self.phase, prior: self.prior_phase, kind: self.kind }
    }

    /// How it ended, once it has.
    pub fn end(&self) -> Option<AttemptEnd> {
        Some(AttemptEnd {
            outcome: self.outcome?,
            reason: self.end_reason.unwrap_or(ReasonCode::Other),
            at: self.ended_at.clone().unwrap_or_default(),
            exit: self.exit,
            receipt: self.receipt.clone(),
            late: Vec::new(),
        })
    }
}

const ATTEMPT_COLS: &str = "run_id, n, worker_id, phase, prior_phase, reason, revision, activation, kind, held, offer_id, workspace_key, outcome, end_reason, exit, receipt, ended_at, created_at, updated_at, enrollment, first_enrollment, lineage_seq, provider_id, pool";

#[allow(clippy::type_complexity)]
fn attempt_row(r: &rusqlite::Row) -> rusqlite::Result<RawAttempt> {
    Ok(RawAttempt {
        run_id: r.get(0)?,
        n: r.get(1)?,
        worker_id: r.get(2)?,
        phase: r.get(3)?,
        prior_phase: r.get(4)?,
        reason: r.get(5)?,
        revision: r.get(6)?,
        activation: r.get(7)?,
        kind: r.get(8)?,
        held: r.get(9)?,
        offer_id: r.get(10)?,
        workspace_key: r.get(11)?,
        outcome: r.get(12)?,
        end_reason: r.get(13)?,
        exit: r.get(14)?,
        receipt: r.get(15)?,
        ended_at: r.get(16)?,
        created_at: r.get(17)?,
        updated_at: r.get(18)?,
        enrollment: r.get(19)?,
        first_enrollment: r.get(20)?,
        lineage_seq: r.get(21)?,
        provider_id: r.get(22)?,
        pool: r.get(23)?,
    })
}

struct RawAttempt {
    run_id: String,
    n: u32,
    worker_id: Option<String>,
    provider_id: Option<String>,
    phase: String,
    prior_phase: Option<String>,
    reason: Option<String>,
    revision: i64,
    activation: String,
    kind: String,
    held: bool,
    offer_id: Option<String>,
    workspace_key: Option<String>,
    outcome: Option<String>,
    end_reason: Option<String>,
    exit: Option<i32>,
    receipt: Option<String>,
    ended_at: Option<String>,
    created_at: String,
    updated_at: String,
    enrollment: Option<u32>,
    first_enrollment: Option<u32>,
    lineage_seq: Option<i64>,
    pool: Option<String>,
}

impl RawAttempt {
    fn read(self) -> Result<AttemptRow> {
        Ok(AttemptRow {
            run_id: id(&self.run_id, RunId)?,
            n: self.n,
            worker_id: self.worker_id.map(|w| id(&w, WorkerId)).transpose()?,
            provider_id: self.provider_id.map(|p| id(&p, crate::execution::ids::ProviderId)).transpose()?,
            phase: parse(&self.phase)?,
            prior_phase: parse_opt(self.prior_phase)?,
            reason: parse_opt(self.reason)?,
            revision: self.revision as u64,
            activation: parse(&self.activation)?,
            kind: parse(&self.kind)?,
            held: self.held,
            offer_id: self.offer_id.map(|o| id(&o, OfferId)).transpose()?,
            workspace_key: self.workspace_key,
            outcome: parse_opt(self.outcome)?,
            end_reason: parse_opt(self.end_reason)?,
            exit: self.exit,
            receipt: self.receipt.map(|d| Digest::parse(&d).map_err(|e| anyhow!("{e}"))).transpose()?,
            ended_at: self.ended_at,
            created_at: self.created_at,
            updated_at: self.updated_at,
            enrollment: self.enrollment,
            first_enrollment: self.first_enrollment,
            lineage_seq: self.lineage_seq.map(|n| n as u64),
            pool: self.pool,
        })
    }
}

pub fn attempt(c: &Connection, a: AttemptRef) -> Result<Option<AttemptRow>> {
    let raw = c.query_row(&format!("SELECT {ATTEMPT_COLS} FROM exec_attempts WHERE run_id = ?1 AND n = ?2"), params![a.run.hex(), a.n], attempt_row).optional()?;
    raw.map(RawAttempt::read).transpose()
}

/// Find an attempt by its offer ID (`ReserveCapacity` / `Offer`).
pub fn attempt_by_offer(c: &Connection, offer: OfferId) -> Result<Option<AttemptRow>> {
    let raw = c.query_row(&format!("SELECT {ATTEMPT_COLS} FROM exec_attempts WHERE offer_id = ?1"), [offer.hex()], attempt_row).optional()?;
    raw.map(RawAttempt::read).transpose()
}

/// A run's attempts, oldest first.
pub fn attempts(c: &Connection, run: RunId) -> Result<Vec<AttemptRow>> {
    let mut st = c.prepare(&format!("SELECT {ATTEMPT_COLS} FROM exec_attempts WHERE run_id = ?1 ORDER BY n"))?;
    let raws = st.query_map([run.hex()], attempt_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
    raws.into_iter().map(RawAttempt::read).collect()
}

/// A new attempt's row (`begin`: A1, A30, A32).
pub struct NewAttempt<'a> {
    pub run_id: RunId,
    pub n: u32,
    pub worker_id: WorkerId,
    pub kind: AttemptKind,
    pub phase: AttemptPhase,
    pub offer_id: Option<OfferId>,
    pub workspace_key: Option<&'a str>,
    pub placement: Option<&'a str>,
    pub at: &'a str,
}

/// Its enrollment is its worker's now, and so is its first.
pub fn insert_attempt(c: &Connection, a: &NewAttempt<'_>) -> Result<()> {
    c.execute(
        "INSERT INTO exec_attempts (run_id, n, worker_id, enrollment, first_enrollment, phase, revision, activation, kind, offer_id, workspace_key, placement, created_at, updated_at)
         VALUES (?1, ?2, ?3, COALESCE((SELECT enrollment FROM exec_workers WHERE worker_id = ?3), 1), COALESCE((SELECT enrollment FROM exec_workers WHERE worker_id = ?3), 1),
           ?4, 1, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
        params![a.run_id.hex(), a.n, a.worker_id.hex(), word(&a.phase), word(&a.kind.activation()), word(&a.kind), a.offer_id.map(|o| o.hex()), a.workspace_key, a.placement, a.at],
    )?;
    Ok(())
}

/// Write an attempt's changed columns back, a revision on, unless nothing
/// changed. Refused when it changed underneath (another revision).
pub fn put_attempt(c: &Connection, was: &AttemptRow, now: &AttemptRow, at: &str) -> Result<AttemptRow> {
    put_attempt_moved(c, was, now, at, false)
}

/// `put_attempt`, a revision on even when its row is the same: an edge
/// that only records its binding's facts (A7, A29, A20a) is a committed
/// change of the attempt too.
pub fn put_attempt_moved(c: &Connection, was: &AttemptRow, now: &AttemptRow, at: &str, moved: bool) -> Result<AttemptRow> {
    if was == now && !moved {
        return Ok(now.clone());
    }
    let mut next = now.clone();
    next.revision = was.revision + 1;
    next.updated_at = at.to_string();
    let n = c.execute(
        "UPDATE exec_attempts SET phase = ?3, prior_phase = ?4, reason = ?5, revision = ?6, held = ?7, outcome = ?8, end_reason = ?9, exit = ?10, receipt = ?11,
           ended_at = ?12, updated_at = ?13 WHERE run_id = ?1 AND n = ?2 AND revision = ?14",
        params![
            next.run_id.hex(),
            next.n,
            word(&next.phase),
            next.prior_phase.map(|p| word(&p)),
            next.reason.map(|r| word(&r)),
            next.revision as i64,
            next.held,
            next.outcome.map(|o| word(&o)),
            next.end_reason.map(|r| word(&r)),
            next.exit,
            next.receipt.as_ref().map(|d| d.as_str().to_string()),
            next.ended_at,
            at,
            was.revision as i64
        ],
    )?;
    if n != 1 {
        bail!("attempt {} changed underneath (revision {})", was.attempt_ref(), was.revision);
    }
    Ok(next)
}

// ---- bindings -----------------------------------------------------------------------

/// A binding, as `exec_bindings` keeps it.
#[derive(Clone, Debug, PartialEq)]
pub struct BindingRow {
    pub binding_id: BindingId,
    pub run_id: RunId,
    pub n: u32,
    pub generation: u32,
    pub worker_id: WorkerId,
    pub instance: String,
    pub session: Option<String>,
    pub window: Option<String>,
    pub block: Option<String>,
    pub label: String,
    pub agent_session: Option<String>,
    pub activation: ActivationMode,
    pub correlation: Option<CorrelationId>,
    pub state: BindingState,
}

impl BindingRow {
    pub fn attempt_ref(&self) -> AttemptRef {
        AttemptRef { run: self.run_id, n: self.n }
    }

    /// The attempt's binding, once its pane is known.
    pub fn binding(&self) -> Option<Binding> {
        Some(Binding {
            binding: self.binding_id,
            attempt: self.attempt_ref(),
            generation: self.generation,
            worker: self.worker_id,
            runtime: RuntimeKind::Rex,
            instance: self.instance.clone(),
            session: self.session.clone()?,
            window: self.window.clone(),
            block: self.block.clone()?,
            label: self.label.clone(),
            agent_session: self.agent_session.clone(),
            correlation: self.correlation,
            state: self.state,
        })
    }
}

const BINDING_COLS: &str = "binding_id, run_id, n, generation, worker_id, instance, session, window, block, label, agent_session, activation, correlation, state";

#[allow(clippy::type_complexity)]
fn binding_row(
    r: &rusqlite::Row,
) -> rusqlite::Result<(String, String, u32, u32, String, String, Option<String>, Option<String>, Option<String>, String, Option<String>, String, Option<String>, String)> {
    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?, r.get(12)?, r.get(13)?))
}

#[allow(clippy::type_complexity)]
fn read_binding(
    (b, run, n, generation, w, instance, session, window, block, label, agent_session, activation, correlation, state): (
        String,
        String,
        u32,
        u32,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        Option<String>,
        String,
        Option<String>,
        String,
    ),
) -> Result<BindingRow> {
    Ok(BindingRow {
        binding_id: id(&b, BindingId)?,
        run_id: id(&run, RunId)?,
        n,
        generation,
        worker_id: id(&w, WorkerId)?,
        instance,
        session,
        window,
        block,
        label,
        agent_session,
        activation: parse(&activation)?,
        correlation: correlation.map(|x| id(&x, CorrelationId)).transpose()?,
        state: parse(&state)?,
    })
}

pub fn binding(c: &Connection, b: BindingId) -> Result<Option<BindingRow>> {
    c.query_row(&format!("SELECT {BINDING_COLS} FROM exec_bindings WHERE binding_id = ?1"), [b.hex()], binding_row).optional()?.map(read_binding).transpose()
}

/// An attempt's binding that isn't released, if it has one.
pub fn binding_of(c: &Connection, a: AttemptRef) -> Result<Option<BindingRow>> {
    c.query_row(&format!("SELECT {BINDING_COLS} FROM exec_bindings WHERE run_id = ?1 AND n = ?2 AND state <> 'released'"), params![a.run.hex(), a.n], binding_row)
        .optional()?
        .map(read_binding)
        .transpose()
}

/// The binding a pane has, if one isn't released (`agents::hook` asks
/// this first). Rex block IDs are the record's `block`.
pub fn binding_by_block(c: &Connection, block: &str) -> Result<Option<BindingRow>> {
    c.query_row(&format!("SELECT {BINDING_COLS} FROM exec_bindings WHERE block = ?1 AND state <> 'released' ORDER BY created_at DESC LIMIT 1"), [block], binding_row)
        .optional()?
        .map(read_binding)
        .transpose()
}

/// Every binding that isn't released, oldest first: what `agents::load`
/// tracks at boot.
pub fn live_bindings(c: &Connection) -> Result<Vec<BindingRow>> {
    let mut st = c.prepare(&format!("SELECT {BINDING_COLS} FROM exec_bindings WHERE state <> 'released' ORDER BY created_at, binding_id"))?;
    let rows = st.query_map([], binding_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter().map(read_binding).collect()
}

/// A new binding's row.
pub struct NewBinding<'a> {
    pub binding_id: BindingId,
    pub attempt: AttemptRef,
    pub generation: u32,
    pub worker_id: WorkerId,
    pub instance: &'a str,
    pub session: Option<&'a str>,
    pub window: Option<&'a str>,
    pub block: Option<&'a str>,
    pub label: &'a str,
    pub agent_session: Option<&'a str>,
    pub activation: ActivationMode,
    pub correlation: Option<CorrelationId>,
    pub state: BindingState,
    pub at: &'a str,
}

pub fn insert_binding(c: &Connection, b: &NewBinding<'_>) -> Result<()> {
    c.execute(
        "INSERT INTO exec_bindings (binding_id, run_id, n, generation, worker_id, runtime, instance, session, window, block, label, agent_session, activation, correlation, state, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 'rex', ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?15)",
        params![
            b.binding_id.hex(),
            b.attempt.run.hex(),
            b.attempt.n,
            b.generation,
            b.worker_id.hex(),
            b.instance,
            b.session,
            b.window,
            b.block,
            b.label,
            b.agent_session,
            word(&b.activation),
            b.correlation.map(|x| x.hex()),
            word(&b.state),
            b.at
        ],
    )?;
    Ok(())
}

/// Set a binding's state (`pending`, `live`, `stale`, `released`).
pub fn set_binding_state(c: &Connection, b: BindingId, state: BindingState, at: &str) -> Result<()> {
    c.execute("UPDATE exec_bindings SET state = ?2, updated_at = ?3 WHERE binding_id = ?1", params![b.hex(), word(&state), at])?;
    Ok(())
}

/// Fill in a binding's pane once its creation proved it (A7).
pub fn set_binding_pane(c: &Connection, b: &Binding, at: &str) -> Result<()> {
    c.execute(
        "UPDATE exec_bindings SET instance = ?2, session = ?3, window = ?4, block = ?5, label = ?6, updated_at = ?7 WHERE binding_id = ?1",
        params![b.binding.hex(), b.instance, b.session, b.window, b.block, b.label, at],
    )?;
    Ok(())
}

// ---- allocations ---------------------------------------------------------------------

/// The slot an attempt holds on its worker (`slot:<worker>`, M1).
pub fn slot_class(w: WorkerId) -> String {
    format!("slot:{w}")
}

/// Charge an attempt's slot: `provisional` at an offer (A1), `claimed` at
/// a reservation (A2).
pub fn allocate(c: &Connection, a: AttemptRef, class: &str, amount: u32, state: &str, at: &str) -> Result<()> {
    c.execute(
        "INSERT INTO exec_allocations (run_id, n, class, amount, state, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (run_id, n, class) DO UPDATE SET amount = ?4, state = ?5, updated_at = ?6",
        params![a.run.hex(), a.n, class, amount, state, at],
    )?;
    Ok(())
}

/// A permit on an account: `permit:<account>`.
pub fn permit_class(account: &str) -> String {
    format!("permit:{account}")
}

/// A provider pool's capacity: `pool:<provider>:<pool>`.
pub fn pool_class(provider: crate::execution::ids::ProviderId, pool: &str) -> String {
    format!("pool:{provider}:{pool}")
}

/// What a class has charged: its allocations not released, on
/// `exec_allocations_class`. Provisional and held allocations count.
pub fn charged(c: &Connection, class: &str) -> Result<u64> {
    let n: i64 = c.query_row("SELECT COALESCE(SUM(amount), 0) FROM exec_allocations WHERE class = ?1 AND state <> 'released'", [class], |r| r.get(0))?;
    Ok(n.max(0) as u64)
}

/// Every class's charge, for a snapshot: classes with nothing
/// charged aren't listed.
pub fn charges(c: &Connection) -> Result<std::collections::BTreeMap<String, u64>> {
    let mut st = c.prepare("SELECT class, SUM(amount) FROM exec_allocations WHERE state <> 'released' GROUP BY class")?;
    let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows.into_iter().map(|(k, n)| (k, n.max(0) as u64)).collect())
}

/// One allocation, as `wh run show --json` lists a run's.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Allocation {
    pub attempt: AttemptRef,
    pub class: String,
    pub amount: u32,
    pub state: String,
}

/// A run's allocations, by attempt and class.
pub fn allocations_of(c: &Connection, run: RunId) -> Result<Vec<Allocation>> {
    let mut st = c.prepare("SELECT n, class, amount, state FROM exec_allocations WHERE run_id = ?1 ORDER BY n, class")?;
    let rows = st.query_map([run.hex()], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, String>(1)?, r.get::<_, u32>(2)?, r.get::<_, String>(3)?)))?;
    rows.map(|x| x.map(|(n, class, amount, state)| Allocation { attempt: AttemptRef { run, n }, class, amount, state }).map_err(Into::into)).collect()
}

/// Release one class an attempt holds, and nothing else: A16 releases a
/// suspended attempt's slot and keeps its permits. The count
/// of rows released.
pub fn release_class(c: &Connection, a: AttemptRef, class: &str, at: &str) -> Result<usize> {
    Ok(c.execute(
        "UPDATE exec_allocations SET state = 'released', updated_at = ?4 WHERE run_id = ?1 AND n = ?2 AND class = ?3 AND state <> 'released'",
        params![a.run.hex(), a.n, class, at],
    )?)
}

/// Release what an attempt holds (every class). The count of rows released.
pub fn release_allocations(c: &Connection, a: AttemptRef, at: &str) -> Result<usize> {
    Ok(c.execute("UPDATE exec_allocations SET state = 'released', updated_at = ?3 WHERE run_id = ?1 AND n = ?2 AND state <> 'released'", params![a.run.hex(), a.n, at])?)
}

/// Stop or absence proof arrived for an attempt that
/// `mark_lost`, or a supersede of an Unknown attempt (M3), ended
/// but kept charged (`held`). A revoke is isolation proof too. Its allocations and its
/// workspace lock are released, and `held` cleared, in the caller's one
/// transaction. Not an edge: the attempt is already Ended, its revision
/// doesn't move, and nothing goes on the record. False when it wasn't held.
pub fn release_held(c: &Connection, a: AttemptRef, at: &str) -> Result<bool> {
    let n = c.execute("UPDATE exec_attempts SET held = 0, updated_at = ?3 WHERE run_id = ?1 AND n = ?2 AND held = 1", params![a.run.hex(), a.n, at])?;
    if n == 0 {
        return Ok(false);
    }
    release_allocations(c, a, at)?;
    Ok(true)
}

/// The held attempts (ended by `mark_lost`, or superseded from Unknown) whose
/// pane is `block`: held until the tracker or the worker shows it gone.
pub fn held_on_block(c: &Connection, block: &str) -> Result<Vec<AttemptRef>> {
    let mut st = c.prepare(
        "SELECT a.run_id, a.n FROM exec_attempts a JOIN exec_bindings b ON b.run_id = a.run_id AND b.n = a.n
         WHERE a.held = 1 AND b.block = ?1 ORDER BY a.run_id, a.n",
    )?;
    let rows = st.query_map([block], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter().map(|(r, n)| Ok(AttemptRef { run: id(&r, RunId)?, n })).collect()
}

/// The panes of the attempts marked lost after their run's cancel (R5-1)
/// that are still held, once a pane was found for them by its name: what
/// the tracker waits to see gone.
pub fn held_lost_blocks(c: &Connection) -> Result<Vec<String>> {
    let mut st = c.prepare(
        "SELECT DISTINCT b.block FROM exec_attempts a JOIN exec_canceled_lost l ON l.run_id = a.run_id AND l.n = a.n
         JOIN exec_bindings b ON b.run_id = a.run_id AND b.n = a.n
         WHERE a.held = 1 AND a.kind = 'basic' AND b.block IS NOT NULL ORDER BY b.block",
    )?;
    Ok(st.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Remove a host pool, its change row's `at` the clock's `at`: a
/// trigger can't read the clock, so its `updated_at` is set first (no
/// change row: the pool trigger watches what a client shows) and
/// `exec_changes_pool_gone` writes it. False when there's no such pool.
pub fn delete_pool(c: &Connection, name: &str, at: &str) -> Result<bool> {
    c.execute("UPDATE exec_pools SET updated_at = ?2 WHERE name = ?1", params![name, at])?;
    Ok(c.execute("DELETE FROM exec_pools WHERE name = ?1", [name])? == 1)
}

/// The held attempts on a worker: what a revoke releases, since revoking
/// fences its runtime instance.
pub fn held_on_worker(c: &Connection, w: WorkerId) -> Result<Vec<AttemptRef>> {
    let mut st = c.prepare("SELECT run_id, n FROM exec_attempts WHERE held = 1 AND worker_id = ?1 ORDER BY run_id, n")?;
    let rows = st.query_map([w.hex()], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter().map(|(r, n)| Ok(AttemptRef { run: id(&r, RunId)?, n })).collect()
}

// ---- the outbox ---------------------------------------------------------------------------

/// A new attempt offered to a provider pool (`begin`: A1 with `ReserveCapacity`).
pub struct NewProviderAttempt<'a> {
    pub run_id: RunId,
    pub n: u32,
    pub provider_id: crate::execution::ids::ProviderId,
    pub pool: Option<&'a str>,
    pub offer_id: OfferId,
    pub workspace_key: &'a str,
    pub placement: Option<&'a str>,
    pub at: &'a str,
}

/// Insert an Offered attempt held by a provider (`worker_id = NULL`).
pub fn insert_provider_attempt(c: &Connection, a: &NewProviderAttempt<'_>) -> Result<()> {
    c.execute(
        "INSERT INTO exec_attempts (run_id, n, worker_id, provider_id, pool, enrollment, first_enrollment, phase, revision, activation, kind, offer_id, workspace_key, placement, created_at, updated_at)
         VALUES (?1, ?2, NULL, ?3, ?8, COALESCE((SELECT enrollment FROM exec_providers WHERE provider_id = ?3), 1), COALESCE((SELECT enrollment FROM exec_providers WHERE provider_id = ?3), 1),
           'offered', 1, 'required', 'remote', ?4, ?5, ?6, ?7, ?7)",
        params![a.run_id.hex(), a.n, a.provider_id.hex(), a.offer_id.hex(), a.workspace_key, a.placement, a.at, a.pool],
    )?;
    Ok(())
}

/// `worker:<id>`: the principal a worker's commands go to.
pub fn worker_principal(w: WorkerId) -> String {
    format!("worker:{w}")
}

/// `provider:<id>`: the principal a provider's commands go to.
pub fn provider_principal(p: crate::execution::ids::ProviderId) -> String {
    format!("provider:{p}")
}

/// Reason written into `exec_outbox.superseded` when Register rewrites a pending
/// command whose required feature is no longer negotiated.
pub const SUPERSEDED_FEATURE: &str = "feature";

/// Typed refusal from [`outbox_push`]. Implements `std::error::Error` so
/// `?` into `anyhow::Result` keeps working for callers that do not branch on it.
#[derive(Debug)]
pub enum OutboxError {
    /// The principal's negotiated features do not include the feature this
    /// command requires.
    UnsupportedFeature { principal: String, feature: &'static str },
    /// Underlying database or serialization error.
    Db(anyhow::Error),
}

impl std::fmt::Display for OutboxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OutboxError::UnsupportedFeature { principal, feature } => write!(f, "{principal} did not negotiate feature {feature}"),
            OutboxError::Db(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for OutboxError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            OutboxError::UnsupportedFeature { .. } => None,
            OutboxError::Db(e) => Some(e.as_ref()),
        }
    }
}

impl From<rusqlite::Error> for OutboxError {
    fn from(e: rusqlite::Error) -> Self {
        OutboxError::Db(e.into())
    }
}

impl From<serde_json::Error> for OutboxError {
    fn from(e: serde_json::Error) -> Self {
        OutboxError::Db(e.into())
    }
}

impl From<anyhow::Error> for OutboxError {
    fn from(e: anyhow::Error) -> Self {
        OutboxError::Db(e)
    }
}

/// The negotiated features stored for `principal`.
/// For `worker:<id>`, reads `exec_workers.features` when set by Register, else
/// intersects `exec_workers.capabilities.features` with the control plane's
/// `FEATURES` and `feature_minor <= minor`.
pub fn principal_features(c: &Connection, principal: &str) -> Result<std::collections::BTreeSet<String>> {
    let Some(wid) = principal.strip_prefix("worker:") else {
        return Ok(std::collections::BTreeSet::new());
    };
    let row: Option<(Option<String>, Option<String>, i64)> =
        c.query_row("SELECT features, capabilities, minor FROM exec_workers WHERE worker_id = ?1", [wid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
    let Some((features_json, caps_json, minor)) = row else {
        return Ok(std::collections::BTreeSet::new());
    };
    if let Some(json) = features_json {
        return Ok(serde_json::from_str(&json).unwrap_or_default());
    }
    let minor = u16::try_from(minor.max(0)).unwrap_or(0);
    let Some(caps_str) = caps_json else {
        return Ok(std::collections::BTreeSet::new());
    };
    let Ok(caps) = serde_json::from_str::<crate::execution::worker::Capabilities>(&caps_str) else {
        return Ok(std::collections::BTreeSet::new());
    };
    Ok(caps.features.into_iter().filter(|f| crate::control::worker_api::FEATURES.contains(&f.as_str()) && crate::execution::wire::feature_minor(f) <= minor).collect())
}

/// Queue a command for a worker or provider, kept until acknowledged: the
/// principal's next `cmd_seq`, a new command ID. Refuses with
/// [`OutboxError::UnsupportedFeature`] when the command requires a minor-1
/// feature the principal's negotiated features do not include.
pub fn outbox_push(
    c: &Connection,
    principal: &str,
    lane: crate::execution::wire::Lane,
    attempt: Option<AttemptRef>,
    expected_revision: Option<u64>,
    body: crate::execution::wire::Command,
    at: &str,
) -> std::result::Result<crate::execution::wire::WireCommand, OutboxError> {
    if let Some(feature) = body.feature() {
        let negotiated = principal_features(c, principal)?;
        if !negotiated.contains(feature) {
            return Err(OutboxError::UnsupportedFeature { principal: principal.to_string(), feature });
        }
    }
    let seq: u64 = c.query_row("SELECT COALESCE(MAX(cmd_seq), 0) + 1 FROM exec_outbox WHERE principal = ?1", [principal], |r| r.get::<_, i64>(0))? as u64;
    let cmd = crate::execution::wire::WireCommand { cmd_seq: seq, command: crate::execution::ids::CommandId(new_id()), lane, attempt, expected_revision, body };
    c.execute(
        "INSERT INTO exec_outbox (principal, cmd_seq, command_id, lane, run_id, n, body, state, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8)",
        params![principal, seq as i64, cmd.command.hex(), word(&lane), attempt.map(|a| a.run.hex()), attempt.map(|a| a.n), serde_json::to_string(&cmd)?, at],
    )?;
    Ok(cmd)
}

/// A pending outbox command that Register rewrote in place as a minor-0 no-op
/// `ReleaseOffer` because the worker's features no longer covered it.
#[derive(Clone, Debug)]
pub struct SupersededCommand {
    pub principal: String,
    pub cmd_seq: u64,
    pub command: crate::execution::ids::CommandId,
    pub reason: String,
    pub original: crate::execution::wire::WireCommand,
    pub created_at: String,
}

/// Rewrite every pending command for `principal` whose required
/// feature is not in `features` in place as `ReleaseOffer {offer, attempt}`
/// naming the real offer (`p.offer`) when the command is a `Prepare`
/// and nil only when the command names no offer, preserving `cmd_seq`,
/// `command_id`, and `state = 'pending'` so `ack_commands` advances without a
/// hole. Records `superseded = 'feature'` and the original `WireCommand` JSON
/// so producers can re-queue once the feature returns.
pub fn supersede_unsupported_outbox(c: &Connection, principal: &str, features: &std::collections::BTreeSet<String>) -> Result<Vec<SupersededCommand>> {
    let mut st = c.prepare("SELECT cmd_seq, body, created_at FROM exec_outbox WHERE principal = ?1 AND state = 'pending' ORDER BY cmd_seq")?;
    let rows: Vec<(i64, String, String)> = st.query_map([principal], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for (seq, body_json, created_at) in rows {
        let orig: crate::execution::wire::WireCommand = serde_json::from_str(&body_json)?;
        let Some(feat) = orig.body.feature() else { continue };
        if features.contains(feat) {
            continue;
        }
        let offer = match &orig.body {
            crate::execution::wire::Command::Prepare(p) => p.offer,
            _ => OfferId(Id128::from_bytes([0; 16])),
        };
        let attempt = orig
            .attempt
            .or(match &orig.body {
                crate::execution::wire::Command::Prepare(p) => Some(p.attempt),
                crate::execution::wire::Command::Refresh(r) => Some(r.attempt),
                crate::execution::wire::Command::Finish(f) => Some(f.attempt),
                _ => None,
            })
            .unwrap_or(AttemptRef { run: RunId(Id128::from_bytes([0; 16])), n: 0 });
        let noop = crate::execution::wire::WireCommand {
            cmd_seq: orig.cmd_seq,
            command: orig.command,
            lane: orig.lane,
            attempt: orig.attempt,
            expected_revision: orig.expected_revision,
            body: crate::execution::wire::Command::ReleaseOffer(crate::execution::wire::ReleaseOffer { offer, attempt }),
        };
        c.execute(
            "UPDATE exec_outbox SET body = ?3, superseded = ?4, superseded_body = ?5 WHERE principal = ?1 AND cmd_seq = ?2",
            params![principal, seq, serde_json::to_string(&noop)?, SUPERSEDED_FEATURE, body_json],
        )?;
        out.push(SupersededCommand {
            principal: principal.to_string(),
            cmd_seq: seq as u64,
            command: orig.command,
            reason: SUPERSEDED_FEATURE.to_string(),
            original: orig,
            created_at,
        });
    }
    Ok(out)
}

/// Query commands for `principal` that Register superseded with `reason`,
/// ordered by `cmd_seq`, so a producer can re-queue them once the feature returns.
pub fn outbox_superseded(c: &Connection, principal: &str, reason: &str) -> Result<Vec<SupersededCommand>> {
    let mut st = c.prepare(
        "SELECT cmd_seq, command_id, superseded, superseded_body, created_at
         FROM exec_outbox
         WHERE principal = ?1 AND superseded = ?2 AND superseded_body IS NOT NULL
         ORDER BY cmd_seq",
    )?;
    let rows: Vec<(i64, String, String, String, String)> =
        st.query_map(params![principal, reason], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::with_capacity(rows.len());
    for (seq, cmd_id, rsn, body_json, created_at) in rows {
        let command = crate::execution::ids::CommandId::parse(&cmd_id).map_err(|e| anyhow!("{cmd_id:?}: {e}"))?;
        let original: crate::execution::wire::WireCommand = serde_json::from_str(&body_json)?;
        out.push(SupersededCommand { principal: principal.to_string(), cmd_seq: seq as u64, command, reason: rsn, original, created_at });
    }
    Ok(out)
}

/// Clear the `superseded` marker on an outbox row once its producer has handled
/// or re-queued the command.
pub fn clear_superseded_outbox(c: &Connection, principal: &str, cmd_seq: u64) -> Result<bool> {
    Ok(c.execute(
        "UPDATE exec_outbox SET superseded = NULL, superseded_body = NULL WHERE principal = ?1 AND cmd_seq = ?2 AND superseded IS NOT NULL",
        params![principal, cmd_seq as i64],
    )? == 1)
}

/// The worker journaled every command through `through`
/// (`ack_commands`): they're acknowledged, and never sent again. The count.
pub fn ack_commands(c: &Connection, principal: &str, through: u64) -> Result<usize> {
    Ok(c.execute("UPDATE exec_outbox SET state = 'acked' WHERE principal = ?1 AND cmd_seq <= ?2 AND state = 'pending'", params![principal, through as i64])?)
}

/// The commands waiting for `principal`, in `cmd_seq` order.
pub fn outbox_pending(c: &Connection, principal: &str) -> Result<Vec<crate::execution::wire::WireCommand>> {
    let mut st = c.prepare("SELECT body FROM exec_outbox WHERE principal = ?1 AND state = 'pending' ORDER BY cmd_seq")?;
    let rows = st.query_map([principal], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    rows.iter().map(|b| Ok(serde_json::from_str(b)?)).collect()
}

#[cfg(test)]
thread_local! {
    /// For a test that replays a fixture: the IDs `new_id` gives next, in order.
    pub static NEXT_IDS: std::cell::RefCell<std::collections::VecDeque<Id128>> = const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
}

/// Every command issued for an attempt, whatever came of it, oldest first
/// (what a blob request checks its Prepare against).
pub fn outbox_of(c: &Connection, a: AttemptRef) -> Result<Vec<crate::execution::wire::WireCommand>> {
    let mut st = c.prepare("SELECT body FROM exec_outbox WHERE run_id = ?1 AND n = ?2 ORDER BY rowid")?;
    let rows = st.query_map(params![a.run.hex(), a.n], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    rows.iter().map(|b| Ok(serde_json::from_str(b)?)).collect()
}

/// Every Bind issued for an attempt, oldest first: the spawn a `NotCreated`
/// names is its place here (A8a, A8).
pub fn binds_of(c: &Connection, a: AttemptRef) -> Result<Vec<crate::execution::wire::Bind>> {
    let mut st = c.prepare("SELECT body FROM exec_outbox WHERE run_id = ?1 AND n = ?2 ORDER BY rowid")?;
    let rows = st.query_map(params![a.run.hex(), a.n], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::new();
    for b in rows {
        let cmd: crate::execution::wire::WireCommand = serde_json::from_str(&b)?;
        if let crate::execution::wire::Command::Bind(bind) = cmd.body {
            out.push(bind);
        }
    }
    Ok(out)
}

// ---- the pen -------------------------------------------------------------------------

/// The attempts on `docket` a pen move must wait for, by alias
/// (`D-12/r2.1`): `transition::blocks_pen(phase, kind)` (Quarantined never
/// blocks, nor a basic attempt in Unknown).
pub fn blocking_pen(c: &Connection, docket: &str) -> Result<Vec<String>> {
    on_docket(c, docket, |a| crate::execution::transition::blocks_pen(a.phase, a.kind))
}

/// The quarantined attempts on `docket`, by alias: what a pen move notes.
pub fn quarantined_on(c: &Connection, docket: &str) -> Result<Vec<String>> {
    on_docket(c, docket, |a| a.phase == AttemptPhase::Quarantined)
}

fn on_docket(c: &Connection, docket: &str, keep: impl Fn(&AttemptRow) -> bool) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for r in runs_on(c, docket)? {
        for a in attempts(c, r.run_id)? {
            if keep(&a) {
                out.push(format!("{}.{}", r.alias(), a.n));
            }
        }
    }
    Ok(out)
}

// ---- views ----------------------------------------------------------------------------

/// An attempt as the API shows it.
pub fn attempt_state(c: &Connection, run: &RunRow, a: &AttemptRow) -> Result<AttemptState> {
    let label = match (a.worker_id, a.provider_id) {
        (Some(w), _) => worker(c, w)?.map(|x| x.label).unwrap_or_default(),
        (None, Some(p)) => provider(c, p)?.map(|x| x.label).unwrap_or_default(),
        (None, None) => String::new(),
    };
    let obs: (String, Option<String>, Option<String>) =
        c.query_row("SELECT obs_quality, obs_reason, obs_at FROM exec_attempts WHERE run_id = ?1 AND n = ?2", params![a.run_id.hex(), a.n], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
    // `current` as of `obs_at` (the tracker's complete read showed its pane),
    // within the stale window; past it, nothing says so.
    let age = obs.2.as_deref().and_then(crate::time::parse).map(|t| (time::OffsetDateTime::now_utc() - t).whole_milliseconds().max(0) as u64);
    let stale = u64::from(crate::execution::wire::Tuning::default().stale_after_ms);
    let observation = match (a.phase, obs.0.as_str(), age) {
        (AttemptPhase::Waking, _, _) => Observation::Waking { since: obs.2.clone().unwrap_or_else(|| a.updated_at.clone()) },
        (_, "waking", _) if !matches!(a.phase, AttemptPhase::Running | AttemptPhase::Waiting | AttemptPhase::Ended) => {
            Observation::Waking { since: obs.2.clone().unwrap_or_else(|| a.updated_at.clone()) }
        }
        (AttemptPhase::Suspended, _, _) => {
            crate::execution::state::Observation::Suspended { since: obs.2.clone().unwrap_or_else(|| a.updated_at.clone()), wake: crate::execution::state::WakePolicy::OnDemand }
        }
        (_, "suspended", _) if !matches!(a.phase, AttemptPhase::Running | AttemptPhase::Waiting | AttemptPhase::Ended) => {
            crate::execution::state::Observation::Suspended { since: obs.2.clone().unwrap_or_else(|| a.updated_at.clone()), wake: crate::execution::state::WakePolicy::OnDemand }
        }
        (_, "current", Some(age_ms)) if age_ms <= stale => Observation::Current { age_ms },
        (_, "current", _) => Observation::Unknown { reason: ReasonCode::Unreconciled },
        // Its remote worker missed `stale_after`.
        (_, "unreachable", _) => Observation::Unreachable { since: obs.2.clone().unwrap_or_default() },
        _ => Observation::Unknown { reason: parse_opt(obs.1)?.unwrap_or(ReasonCode::Unreconciled) },
    };
    let binding = match binding_of(c, a.attempt_ref())? {
        Some(b) => b.binding(),
        None => None,
    };
    Ok(AttemptState {
        attempt: a.attempt_ref(),
        alias: format!("{}.{}", run.alias(), a.n),
        worker: a.worker_id,
        provider: a.provider_id,
        worker_label: label,
        activation: a.activation,
        phase: a.phase,
        prior_phase: a.prior_phase,
        observation,
        revision: a.revision,
        reason: a.reason,
        placement: None,
        binding,
        end: a.end(),
        created_at: a.created_at.clone(),
    })
}

/// When `parent` confirms, resolve and store each child's
/// `target` from the parent's `ProviderReceipt` and raise the child's
/// `revision` so the change feed emits an `effect:` row. `effect_view` reads
/// only the stored target. Returns how many children changed.
pub fn resolve_children(c: &Connection, parent: crate::execution::ids::EffectId, at: &str) -> Result<usize> {
    use crate::execution::effect::{Payload, PrRef, ProviderReceipt};
    let parent_row: Option<(String, Option<String>)> =
        c.query_row("SELECT state, receipt FROM exec_effects WHERE effect_id = ?1", [parent.hex()], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    let Some((state, Some(receipt_json))) = parent_row else { return Ok(0) };
    if state != "confirmed" {
        return Ok(0);
    }
    let parent_receipt: ProviderReceipt = serde_json::from_str(&receipt_json).with_context(|| format!("parent effect {parent}'s receipt"))?;
    let mut st = c.prepare("SELECT effect_id, kind, repo, target, payload FROM exec_effects WHERE parent = ?1")?;
    let children: Vec<(String, String, String, String, String)> =
        st.query_map([parent.hex()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut updated = 0usize;
    for (child_id, kind, repo, target, payload_digest) in children {
        let resolved_number = if let Ok(d) = Digest::parse(&payload_digest)
            && let Some(bytes) = c.query_row("SELECT bytes FROM blobs WHERE digest = ?1", [d.hex()], |r| r.get::<_, Vec<u8>>(0)).optional()?
        {
            let payload: Payload = match serde_json::from_slice(&bytes) {
                Ok(p) => p,
                Err(e) => {
                    let detail = format!("malformed payload blob: {e}");
                    say!("effects: child {child_id} of parent {parent} has a malformed payload blob: {e}");
                    c.execute(
                        "UPDATE exec_effects SET reason = ?2, detail = ?3, revision = revision + 1, updated_at = ?4 WHERE effect_id = ?1",
                        params![child_id, word(&crate::execution::codes::ReasonCode::InvalidInput), detail, at],
                    )?;
                    continue;
                }
            };
            match payload {
                Payload::ReviewersRequest { pr: PrRef::Parent(pref), .. } => pref.resolve(&parent_receipt),
                _ => None,
            }
        } else if kind == "reviewers_request" && !target.contains('#') {
            match &parent_receipt {
                ProviderReceipt::Pr { number, .. } => Some(*number),
                _ => None,
            }
        } else {
            None
        };
        let Some(number) = resolved_number else { continue };
        let new_target = format!("{repo}#{number}");
        if new_target != target {
            c.execute(
                "UPDATE exec_effects SET target = ?2, next_at = CASE WHEN state = 'unknown' THEN NULL ELSE next_at END, revision = revision + 1, updated_at = ?3 WHERE effect_id = ?1",
                params![child_id, new_target, at],
            )?;
            updated += 1;
        }
    }
    Ok(updated)
}

/// Every admitted result version for `run`, ordered by attempt, name and
/// version. Late results are never included.
pub fn admitted_results(c: &Connection, run: RunId) -> Result<Vec<ResultView>> {
    let mut st = c.prepare("SELECT n, name, version, marker, files, at FROM exec_results WHERE run_id = ?1 AND disposition = 'admitted' ORDER BY n, name, version")?;
    let rows = st
        .query_map([run.hex()], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, String>(1)?, r.get::<_, u32>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::with_capacity(rows.len());
    for (n, name, version, marker, files_json, at) in rows {
        let files: Vec<FileRef> = serde_json::from_str(&files_json).with_context(|| format!("run {run} result {name} v{version}'s files"))?;
        out.push(ResultView { attempt: AttemptRef { run, n }, name, version, marker, files, at });
    }
    Ok(out)
}

/// A run with its attempts and admitted results, as `GET /api/v1/runs/{run}` shows it.
pub fn run_state(c: &Connection, run: RunId) -> Result<Option<RunState>> {
    let Some(r) = self::run(c, run)? else { return Ok(None) };
    let attempts = attempts(c, run)?.iter().map(|a| attempt_state(c, &r, a)).collect::<Result<Vec<_>>>()?;
    let results = admitted_results(c, run)?;
    Ok(Some(r.state_with(attempts, results)))
}

/// The run an activation was issued for, if one was (A10's row).
pub fn activation(c: &Connection, a: ActivationId) -> Result<Option<(BindingId, String)>> {
    let row: Option<(String, String)> =
        c.query_row("SELECT binding_id, state FROM exec_activations WHERE activation_id = ?1", [a.hex()], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    row.map(|(b, s)| Ok((id(&b, BindingId)?, s))).transpose()
}

/// The activation issued for a binding, if any: (its id, its state).
pub fn activation_of(c: &Connection, b: BindingId) -> Result<Option<(ActivationId, String)>> {
    let row: Option<(String, String)> =
        c.query_row("SELECT activation_id, state FROM exec_activations WHERE binding_id = ?1", [b.hex()], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    row.map(|(a, s)| Ok((id(&a, ActivationId)?, s))).transpose()
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod m3_tests;

#[cfg(test)]
mod m4_tests;
