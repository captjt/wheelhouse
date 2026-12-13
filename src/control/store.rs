//! The control plane's tables in the hub store (docs/fleet-v2.md §5.2):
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
use crate::execution::spec::{RoleKind, RoleSpec, RunSpec};
use crate::execution::state::{ActivationMode, AttemptEnd, AttemptPhase, AttemptState, Desired, Observation, QueueReason, RunState, RunStatus};
use crate::execution::transition::{Attempt, AttemptKind};
use crate::execution::worker::RuntimeKind;

/// §5.2, statement for statement (a test reads the doc's block and
/// compares). Every statement is `IF NOT EXISTS`, inside one transaction:
/// a crash never leaves half of it, and older builds ignore these tables.
pub const SCHEMA: &str = r"BEGIN;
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
-- A cloned or reinstalled key is never two workers (T07).
CREATE UNIQUE INDEX IF NOT EXISTS exec_workers_key ON exec_workers(key) WHERE key IS NOT NULL AND state <> 'revoked';
-- A replaced pod is the same sandbox worker, never new capacity (D4).
CREATE UNIQUE INDEX IF NOT EXISTS exec_workers_sandbox ON exec_workers(provider_id, sandbox) WHERE sandbox IS NOT NULL;

CREATE TABLE IF NOT EXISTS exec_runtimes (  -- one driver per runtime installation (I06)
  runtime TEXT NOT NULL CHECK (runtime = 'rex'),  -- Rex only (§1)
  instance TEXT NOT NULL,                  -- RuntimeCap::instance: Rex's server.status.host_id (B5)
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
CREATE UNIQUE INDEX IF NOT EXISTS exec_runs_ordinal ON exec_runs(docket, ordinal);
-- One live run per role instance: two builders on one Build can't both be live.
-- A superseded run gives up the role (holds_role = 0) in the same transaction
-- that inserts its successor, though it's still stopping.
CREATE UNIQUE INDEX IF NOT EXISTS exec_runs_role ON exec_runs(role_instance) WHERE role_instance IS NOT NULL AND holds_role = 1;
CREATE INDEX IF NOT EXISTS exec_runs_docket ON exec_runs(docket, status);
CREATE INDEX IF NOT EXISTS exec_runs_status ON exec_runs(status);
-- The run event reads what changed since its high-water mark by this (M1-E r2).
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

CREATE TABLE IF NOT EXISTS exec_attempts (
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
-- One active attempt per run; with exec_runs_role, one per role instance.
CREATE UNIQUE INDEX IF NOT EXISTS exec_attempts_active ON exec_attempts(run_id) WHERE phase <> 'ended';
-- One writer per mutable workspace. Folders are shared on purpose. A held
-- (marked lost, V8) attempt keeps its lock until stop or absence proof.
CREATE UNIQUE INDEX IF NOT EXISTS exec_attempts_writer ON exec_attempts(workspace_key) WHERE (phase <> 'ended' OR held = 1) AND workspace_key NOT LIKE 'folder:%';
CREATE INDEX IF NOT EXISTS exec_attempts_worker ON exec_attempts(worker_id, phase);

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
  activation TEXT NOT NULL CHECK (activation IN ('required', 'not_required')),  -- the attempt's (N7)
  correlation TEXT UNIQUE,                 -- dispatched attempts only
  state TEXT NOT NULL,                     -- pending | live | stale | released
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  FOREIGN KEY (run_id, n) REFERENCES exec_attempts(run_id, n),
  CHECK ((activation = 'required') = (correlation IS NOT NULL))  -- N7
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
  reason TEXT,                             -- V7: a ReasonCode. Refused: no_edge or ambiguous_edge (step()'s), or the failed check's; conflict: stream_conflict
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

-- V2: record entries a committed edge names that this hub can't sign now,
-- because the docket's pen is away. Drained in `seq` order once the docket
-- is writable here again (§5.4 #6). Never dropped.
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

/// Meta keys (§5.1): this control plane's ID, made once; its authority
/// generation; and its embedded worker.
pub const META_CONTROL: &str = "exec.control_id";
pub const META_AUTHORITY: &str = "exec.authority";
pub const META_EMBEDDED: &str = "exec.embedded_worker";

/// A new 128-bit ID: 32 lowercase hex on the wire (§2.1).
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
    pub enrollment: u32,
    pub state: String,
}

pub fn worker(c: &Connection, w: WorkerId) -> Result<Option<WorkerRow>> {
    let row: Option<(String, String, String, Option<String>, u32, String)> = c
        .query_row("SELECT worker_id, kind, label, key, enrollment, state FROM exec_workers WHERE worker_id = ?1", [w.hex()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        })
        .optional()?;
    row.map(|(w, kind, label, key, enrollment, state)| Ok(WorkerRow { worker_id: id(&w, WorkerId)?, kind, label, key, enrollment, state })).transpose()
}

/// The embedded worker (§8.2), once the control plane has enrolled it.
pub fn embedded_worker(c: &Connection) -> Result<Option<WorkerId>> {
    let v: Option<String> = c.query_row("SELECT v FROM meta WHERE k = ?1", [META_EMBEDDED], |r| r.get(0)).optional()?;
    v.map(|v| id(&v, WorkerId)).transpose()
}

/// The control plane enrolls its own embedded worker (§8.2): an
/// `exec_workers` row, `kind: embedded`, the owner's trust and every role,
/// and `exec.embedded_worker` naming it. Again with the same worker: its
/// label and key are kept up to date. A worker ID other than the one named
/// is refused: one embedded worker per control plane.
pub fn enroll_embedded(c: &Connection, worker: WorkerId, label: &str, key: &str, at: &str) -> Result<()> {
    if let Some(had) = embedded_worker(c)?
        && had != worker
    {
        bail!("this control plane's embedded worker is {had}, not {worker}");
    }
    let grant = serde_json::json!({
        "revision": 1,
        "roles": [RoleKind::Agent, RoleKind::Reviewer, RoleKind::Checker, RoleKind::Builder, RoleKind::Helper],
        "max_slots": u32::MAX,
        "trust": "owner",
    });
    c.execute(
        "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, created_at, updated_at)
         VALUES (?1, 'embedded', ?2, ?3, 1, 'active', ?4, ?5, ?5)
         ON CONFLICT (worker_id) DO UPDATE SET label = ?2, key = ?3, updated_at = ?5",
        params![worker.hex(), label, key, grant.to_string(), at],
    )?;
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
}

impl RunRow {
    /// `D-12/r2` (§2.1): for people only.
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

    /// What `GET /api/v1/runs/{run}` and the accept answer show (§3.3).
    pub fn state(&self, attempts: Vec<AttemptState>) -> RunState {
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
            project: None,
            priority: None,
            created_at: self.created_at.clone(),
            updated_at: self.updated_at.clone(),
            attempts,
        }
    }
}

/// Why a queued run waits (`exec_runs.queue_*`; `QueueReason` on the API).
#[derive(Clone, Debug, PartialEq)]
pub struct Queue {
    pub code: ReasonCode,
    pub text: String,
    pub since: String,
    /// The stored reason's stage (§18.10), `exec_runs.queue_stage` (M3, r2-A2).
    pub stage: Option<crate::execution::placement::Stage>,
}

/// The effective policy `exec_runs.policy` keeps (§7.1): what the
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

const RUN_COLS: &str = "run_id, docket, ordinal, role_kind, role_instance, spec, spec_digest, policy, principal, origin, made_docket, desired, status, revision, current_n, queue_code, queue_text, queue_since, requeues, outcome, parent_run, holds_role, created_at, updated_at";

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
}

impl RawRun {
    fn read(self) -> Result<RunRow> {
        let queue = match (self.queue_code, self.queue_text, self.queue_since) {
            (Some(code), text, since) => Some(Queue { code: parse(&code)?, text: text.unwrap_or_default(), since: since.unwrap_or_default(), stage: None }),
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
        })
    }
}

pub fn run(c: &Connection, run: RunId) -> Result<Option<RunRow>> {
    let raw = c.query_row(&format!("SELECT {RUN_COLS} FROM exec_runs WHERE run_id = ?1"), [run.hex()], run_row).optional()?;
    raw.map(RawRun::read).transpose()
}

/// A docket's runs, by ordinal.
/// V12: whether a run on `docket` other than `except` hasn't ended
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
}

/// Insert a run (R1) and give it the docket's next ordinal: its alias's `rn`.
pub fn insert_run(c: &Connection, n: &NewRun<'_>) -> Result<u32> {
    let ordinal: u32 = c.query_row("SELECT COALESCE(MAX(ordinal), 0) + 1 FROM exec_runs WHERE docket = ?1", [n.docket], |r| r.get(0))?;
    c.execute(
        "INSERT INTO exec_runs (run_id, docket, ordinal, role_kind, role_instance, spec, spec_digest, policy, principal, origin, made_docket, desired, status, revision, parent_run, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'run', 'queued', 1, ?12, ?13, ?13)",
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
            n.at
        ],
    )?;
    Ok(ordinal)
}

/// Write a run's changed columns back, a revision on (§3.1: +1 per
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
    let (qc, qt, qs) = match &next.queue {
        Some(q) => (Some(word(&q.code)), Some(q.text.clone()), Some(q.since.clone())),
        None => (None, None, None),
    };
    let n = c.execute(
        "UPDATE exec_runs SET desired = ?2, status = ?3, revision = ?4, current_n = ?5, queue_code = ?6, queue_text = ?7, queue_since = ?8, requeues = ?9,
           outcome = ?10, holds_role = ?11, updated_at = ?12 WHERE run_id = ?1 AND revision = ?13",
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
            was.revision as i64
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

const ATTEMPT_COLS: &str = "run_id, n, worker_id, phase, prior_phase, reason, revision, activation, kind, held, offer_id, workspace_key, outcome, end_reason, exit, receipt, ended_at, created_at, updated_at";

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
    })
}

struct RawAttempt {
    run_id: String,
    n: u32,
    worker_id: Option<String>,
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
}

impl RawAttempt {
    fn read(self) -> Result<AttemptRow> {
        Ok(AttemptRow {
            run_id: id(&self.run_id, RunId)?,
            n: self.n,
            worker_id: self.worker_id.map(|w| id(&w, WorkerId)).transpose()?,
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
        })
    }
}

pub fn attempt(c: &Connection, a: AttemptRef) -> Result<Option<AttemptRow>> {
    let raw = c.query_row(&format!("SELECT {ATTEMPT_COLS} FROM exec_attempts WHERE run_id = ?1 AND n = ?2"), params![a.run.hex(), a.n], attempt_row).optional()?;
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

pub fn insert_attempt(c: &Connection, a: &NewAttempt<'_>) -> Result<()> {
    c.execute(
        "INSERT INTO exec_attempts (run_id, n, worker_id, enrollment, phase, revision, activation, kind, offer_id, workspace_key, placement, created_at, updated_at)
         VALUES (?1, ?2, ?3, 1, ?4, 1, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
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

    /// The §3.7 binding, once its pane is known.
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
/// this first, §7.3). Rex block IDs are the record's `block`.
pub fn binding_by_block(c: &Connection, block: &str) -> Result<Option<BindingRow>> {
    c.query_row(&format!("SELECT {BINDING_COLS} FROM exec_bindings WHERE block = ?1 AND state <> 'released' ORDER BY created_at DESC LIMIT 1"), [block], binding_row)
        .optional()?
        .map(read_binding)
        .transpose()
}

/// Every binding that isn't released, oldest first: what `agents::load`
/// tracks at boot (§7.3).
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

/// Release what an attempt holds (every class). The count of rows released.
pub fn release_allocations(c: &Connection, a: AttemptRef, at: &str) -> Result<usize> {
    Ok(c.execute("UPDATE exec_allocations SET state = 'released', updated_at = ?3 WHERE run_id = ?1 AND n = ?2 AND state <> 'released'", params![a.run.hex(), a.n, at])?)
}

/// V8 (§4.6 point 5): stop or absence proof arrived for an attempt that
/// `mark_lost` ended but kept charged (`held`). Its allocations and its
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

/// The attempts `mark_lost` ended whose pane is `block`: held until the
/// tracker or the worker shows it gone (V8).
pub fn held_on_block(c: &Connection, block: &str) -> Result<Vec<AttemptRef>> {
    let mut st = c.prepare(
        "SELECT a.run_id, a.n FROM exec_attempts a JOIN exec_bindings b ON b.run_id = a.run_id AND b.n = a.n
         WHERE a.held = 1 AND b.block = ?1 ORDER BY a.run_id, a.n",
    )?;
    let rows = st.query_map([block], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter().map(|(r, n)| Ok(AttemptRef { run: id(&r, RunId)?, n })).collect()
}

// ---- the outbox ---------------------------------------------------------------------------

/// `worker:<id>`: the principal a worker's commands go to.
pub fn worker_principal(w: WorkerId) -> String {
    format!("worker:{w}")
}

/// Queue a command for a worker or provider, kept until acknowledged: the
/// principal's next `cmd_seq`, a new command ID. The `WireCommand` is what
/// the row keeps.
pub fn outbox_push(
    c: &Connection,
    principal: &str,
    lane: crate::execution::wire::Lane,
    attempt: Option<AttemptRef>,
    expected_revision: Option<u64>,
    body: crate::execution::wire::Command,
    at: &str,
) -> Result<crate::execution::wire::WireCommand> {
    let seq: u64 = c.query_row("SELECT COALESCE(MAX(cmd_seq), 0) + 1 FROM exec_outbox WHERE principal = ?1", [principal], |r| r.get::<_, i64>(0))? as u64;
    let cmd = crate::execution::wire::WireCommand { cmd_seq: seq, command: crate::execution::ids::CommandId(new_id()), lane, attempt, expected_revision, body };
    c.execute(
        "INSERT INTO exec_outbox (principal, cmd_seq, command_id, lane, run_id, n, body, state, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8)",
        params![principal, seq as i64, cmd.command.hex(), word(&lane), attempt.map(|a| a.run.hex()), attempt.map(|a| a.n), serde_json::to_string(&cmd)?, at],
    )?;
    Ok(cmd)
}

/// The worker journaled every command through `through` (§5.4 #5,
/// `ack_commands`): they're acknowledged, and never sent again. The count.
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
/// (what a blob request checks its Prepare against, §10.1).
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

// ---- the pen (§7.4) ------------------------------------------------------------------

/// The attempts on `docket` a pen move must wait for, by alias
/// (`D-12/r2.1`): `transition::blocks_pen(phase, kind)` (Quarantined never
/// blocks, nor a basic attempt in Unknown, N6, V8).
pub fn blocking_pen(c: &Connection, docket: &str) -> Result<Vec<String>> {
    on_docket(c, docket, |a| crate::execution::transition::blocks_pen(a.phase, a.kind))
}

/// The quarantined attempts on `docket`, by alias: what a pen move notes (V8).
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

/// An attempt as the API shows it (§3.4).
pub fn attempt_state(c: &Connection, run: &RunRow, a: &AttemptRow) -> Result<AttemptState> {
    let label = match a.worker_id {
        Some(w) => worker(c, w)?.map(|x| x.label).unwrap_or_default(),
        None => String::new(),
    };
    let obs: (String, Option<String>, Option<String>) =
        c.query_row("SELECT obs_quality, obs_reason, obs_at FROM exec_attempts WHERE run_id = ?1 AND n = ?2", params![a.run_id.hex(), a.n], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
    // `current` as of `obs_at` (the tracker's complete read showed its pane,
    // review m1-d1 r3a), within the stale window; past it, nothing says so.
    let age = obs.2.as_deref().and_then(crate::time::parse).map(|t| (time::OffsetDateTime::now_utc() - t).whole_milliseconds().max(0) as u64);
    let stale = u64::from(crate::execution::wire::Tuning::default().stale_after_ms);
    let observation = match (obs.0.as_str(), age) {
        ("current", Some(age_ms)) if age_ms <= stale => Observation::Current { age_ms },
        ("current", _) => Observation::Unknown { reason: ReasonCode::Unreconciled },
        // Its remote worker missed `stale_after` (§10.8, M2-A).
        ("unreachable", _) => Observation::Unreachable { since: obs.2.clone().unwrap_or_default() },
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
        provider: None,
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

/// A run with its attempts, as `GET /api/v1/runs/{run}` shows it.
pub fn run_state(c: &Connection, run: RunId) -> Result<Option<RunState>> {
    let Some(r) = self::run(c, run)? else { return Ok(None) };
    let attempts = attempts(c, run)?.iter().map(|a| attempt_state(c, &r, a)).collect::<Result<Vec<_>>>()?;
    Ok(Some(r.state(attempts)))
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
