//! The worker journal: one worker's reservations,
//! launches, activations, deliveries and event outbox, in its own database
//! (`<WH_STATE>/worker/journal.db`, mode 0600, WAL), even for the embedded
//! worker. Also the worker's identity: its key (`worker/worker.seed`) and ID.
//!
//! Each operation here is one SQLite statement or one transaction
//! ([`Journal::tx`]). The worker holds the journal's lock only around these
//! calls, never while it waits on Rex or takes the hub's lock.
//!
//! `wj_activations.activate` keeps the Activate's exact bytes, so a
//! consumed activation's `Launch` survives a worker restart and the same
//! registered wrapper gets it again.

use anyhow::{Context, Result, anyhow};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::{Path, PathBuf};

use crate::execution::codes::ReasonCode;
use crate::execution::ids::{ActivationId, AttemptRef, BindingGen, BindingId, BootId, ControlId, CorrelationId, Digest, EventId, Id128, OfferId, RunId, WorkerId};
use crate::execution::input::DeliveryDisposition;
use crate::execution::journal::{ActivationUse, CreateOutcome, ExecReport, JournalLaunch, JournalReservation, LaunchVoid, ReservationState, WrapperRegistration};
use crate::execution::wire::{Activate, EventBody, Lane, Stream, StreamCursor, WireCommand, WireEvent};
use crate::execution::workspace::WorkspaceKey;
use crate::record::keys::Key;

const DDL: &str = r#"
CREATE TABLE IF NOT EXISTS wj_meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS wj_commands (
  control TEXT NOT NULL,
  command_id TEXT NOT NULL,
  cmd_seq INTEGER NOT NULL,
  type TEXT NOT NULL,
  disposition TEXT NOT NULL,
  at TEXT NOT NULL,
  PRIMARY KEY (control, command_id),
  UNIQUE (control, cmd_seq)
);
CREATE TABLE IF NOT EXISTS wj_fences (
  control TEXT NOT NULL,
  run_id TEXT NOT NULL,
  n INTEGER NOT NULL,
  at TEXT NOT NULL,
  close_pane INTEGER NOT NULL DEFAULT 0,   -- its cancel asked to close the pane: re-driven until it's gone
  PRIMARY KEY (control, run_id, n)
);
CREATE TABLE IF NOT EXISTS wj_reservations (
  offer_id TEXT PRIMARY KEY,
  control TEXT NOT NULL,
  run_id TEXT NOT NULL,
  n INTEGER NOT NULL,
  slots INTEGER NOT NULL,
  workspace_key TEXT,
  boot_id TEXT NOT NULL,
  lease_until_mono_ms INTEGER NOT NULL,
  state TEXT NOT NULL,
  UNIQUE (control, run_id, n)
);
CREATE UNIQUE INDEX IF NOT EXISTS wj_lock ON wj_reservations(workspace_key)
  WHERE workspace_key IS NOT NULL AND workspace_key NOT LIKE 'folder:%' AND state IN ('held', 'preparing', 'launched');
CREATE TABLE IF NOT EXISTS wj_launches (
  control TEXT NOT NULL,
  binding_id TEXT NOT NULL,
  spawn INTEGER NOT NULL,
  run_id TEXT NOT NULL,
  n INTEGER NOT NULL,
  generation INTEGER NOT NULL,
  correlation TEXT NOT NULL UNIQUE,
  idempotency_key TEXT,
  intent_at TEXT NOT NULL,
  create_state TEXT NOT NULL,
  session TEXT,
  window TEXT,
  block TEXT,
  why TEXT,
  registered_block TEXT,
  registered_pid INTEGER,
  registered_at TEXT,
  void INTEGER NOT NULL DEFAULT 0,
  void_reason TEXT,
  voided_at TEXT,
  label TEXT,                              -- the pane's name in its session (session_label/label), for the sweep to find it by
  PRIMARY KEY (binding_id, spawn)
);
CREATE UNIQUE INDEX IF NOT EXISTS wj_launches_pane ON wj_launches(block) WHERE block IS NOT NULL AND void = 0;
CREATE TABLE IF NOT EXISTS wj_activations (
  control TEXT NOT NULL,
  activation_id TEXT PRIMARY KEY,
  binding_id TEXT NOT NULL UNIQUE,
  boot_id TEXT NOT NULL,
  deadline_mono_ms INTEGER NOT NULL,
  received_at TEXT NOT NULL,
  consumed_at TEXT,
  exec TEXT,
  exec_why TEXT,
  activate TEXT
);
CREATE TABLE IF NOT EXISTS wj_deliveries (
  control TEXT NOT NULL,
  delivery_id TEXT NOT NULL,
  binding_id TEXT NOT NULL,
  generation INTEGER NOT NULL,
  intent_at TEXT NOT NULL,
  disposition TEXT,
  PRIMARY KEY (control, delivery_id)
);
CREATE TABLE IF NOT EXISTS wj_events (
  control TEXT NOT NULL,
  stream TEXT NOT NULL,
  seq INTEGER NOT NULL,
  event_id TEXT NOT NULL UNIQUE,
  lane TEXT NOT NULL,
  digest TEXT NOT NULL,
  bytes TEXT NOT NULL,
  acked INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (control, stream, seq)
);
CREATE TABLE IF NOT EXISTS wj_cursors (
  control TEXT NOT NULL,
  stream TEXT NOT NULL,
  next_seq INTEGER NOT NULL,
  acked INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (control, stream)
);
CREATE TABLE IF NOT EXISTS wj_results (
  control TEXT NOT NULL,
  run_id TEXT NOT NULL,
  n INTEGER NOT NULL,
  name TEXT NOT NULL,
  version INTEGER NOT NULL,
  digest TEXT NOT NULL,
  sent INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (control, run_id, n, name, version)
);
"#;

/// 128 random bits, as an ID.
pub fn random_id() -> Id128 {
    let r = crate::record::keys::random32();
    let mut b = [0u8; 16];
    b.copy_from_slice(&r[..16]);
    Id128::from_bytes(b)
}

/// The worker's own identity: its ID and its Ed25519 key.
#[derive(Clone)]
pub struct Identity {
    pub worker: WorkerId,
    pub key: Key,
}

pub struct Journal {
    conn: Connection,
    path: PathBuf,
}

/// The name a stream has in `wj_events.stream` and `wj_cursors.stream`.
pub fn stream_name(s: &Stream) -> String {
    match s {
        Stream::Attempt { attempt } => format!("attempt:{attempt}"),
        Stream::Principal => "principal".to_string(),
    }
}

fn stream_of(name: &str) -> Result<Stream> {
    if name == "principal" {
        return Ok(Stream::Principal);
    }
    let rest = name.strip_prefix("attempt:").ok_or_else(|| anyhow!("{name} isn't a stream"))?;
    let (run, n) = rest.split_once('.').ok_or_else(|| anyhow!("{name} isn't a stream"))?;
    Ok(Stream::Attempt { attempt: AttemptRef { run: RunId::parse(run)?, n: n.parse()? } })
}

fn lane_name(l: Lane) -> &'static str {
    match l {
        Lane::Control => "control",
        Lane::Input => "input",
        Lane::Run => "run",
        Lane::Telemetry => "telemetry",
    }
}

fn lane_of(s: &str) -> Lane {
    match s {
        "control" => Lane::Control,
        "input" => Lane::Input,
        "telemetry" => Lane::Telemetry,
        _ => Lane::Run,
    }
}

/// A snake-case name from a serde enum, as the journal's text columns keep it.
fn word<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_value(v).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}

fn parse_word<T: serde::de::DeserializeOwned>(s: &str) -> Result<T> {
    serde_json::from_value(serde_json::Value::String(s.to_string())).with_context(|| format!("{s:?} in the journal"))
}

/// One row of `wj_reservations`.
#[derive(Clone, Debug, PartialEq)]
pub struct Reservation {
    pub offer: OfferId,
    pub control: ControlId,
    pub attempt: AttemptRef,
    pub slots: u32,
    pub workspace: Option<WorkspaceKey>,
    pub boot: BootId,
    pub lease_until_mono_ms: u64,
    pub state: ReservationState,
}

impl Reservation {
    pub fn view(&self) -> JournalReservation {
        JournalReservation {
            offer: self.offer,
            attempt: self.attempt,
            slots: self.slots,
            workspace: self.workspace.clone(),
            boot: self.boot,
            lease_until_mono_ms: self.lease_until_mono_ms,
            state: self.state,
        }
    }
}

/// One row of `wj_launches`, with its binding's activation, if any.
#[derive(Clone, Debug)]
pub struct Launch {
    pub control: ControlId,
    pub binding: BindingId,
    pub spawn: u32,
    pub attempt: AttemptRef,
    pub generation: BindingGen,
    pub correlation: CorrelationId,
    pub idempotency_key: Option<String>,
    pub intent_at: String,
    pub create: CreateOutcome,
    pub registered: Option<WrapperRegistration>,
    pub void: Option<LaunchVoid>,
    pub activation: Option<Activation>,
    /// A Cancel fenced its attempt (`wj_fences`).
    pub fenced: bool,
    /// Its pane's name in its session, `session_label/label`.
    pub label: Option<String>,
    /// Its fence's cancel asked to close the pane.
    pub close_fenced: bool,
}

impl Launch {
    /// The pane: the create's, else the registered wrapper's (a registration
    /// proves the creation).
    pub fn block(&self) -> Option<&str> {
        match &self.create {
            CreateOutcome::Created { block, .. } => Some(block),
            _ => self.registered.as_ref().map(|r| r.block.as_str()),
        }
    }

    pub fn session(&self) -> Option<&str> {
        match &self.create {
            CreateOutcome::Created { session, .. } => Some(session),
            _ => None,
        }
    }

    pub fn consumed(&self) -> bool {
        self.activation.as_ref().is_some_and(|a| a.consumed_at.is_some())
    }

    /// The agent ran: its exec was admitted (`exec: started`). A
    /// consumed activation alone isn't that: the wrapper may hold its
    /// Launch with its admission still to come.
    pub fn ran(&self) -> bool {
        matches!(self.activation.as_ref().and_then(|a| a.exec.as_ref()), Some(ExecReport::Started))
    }

    /// Whether a post-admission exec failure was journaled (`ExecReport::Failed`):
    /// the attempt already admitted `Started` on the control plane,
    /// so a remote worker settles it to `Failed/ExecFailed` once its process is gone.
    pub fn exec_failed(&self) -> bool {
        matches!(self.activation.as_ref().and_then(|a| a.exec.as_ref()), Some(ExecReport::Failed { .. }))
    }

    /// The launch's view, for the inventory and `wh worker status`.
    pub fn view(&self) -> JournalLaunch {
        JournalLaunch {
            attempt: self.attempt,
            binding: self.binding,
            generation: self.generation,
            correlation: self.correlation,
            spawn: self.spawn,
            idempotency_key: self.idempotency_key.clone(),
            intent_at: self.intent_at.clone(),
            create: self.create.clone(),
            registered: self.registered.clone(),
            activation: self.activation.as_ref().and_then(|a| Some(ActivationUse { activation: a.activation, consumed_at: a.consumed_at.clone()?, exec: a.exec.clone() })),
            void: self.void.clone(),
        }
    }
}

/// One row of `wj_activations`.
#[derive(Clone, Debug)]
pub struct Activation {
    pub control: ControlId,
    pub activation: ActivationId,
    pub binding: BindingId,
    pub boot: BootId,
    pub deadline_mono_ms: u64,
    pub received_at: String,
    pub consumed_at: Option<String>,
    pub exec: Option<ExecReport>,
    /// The Activate as it arrived (see the module's note).
    pub activate: Option<Activate>,
}

fn exec_of(exec: Option<String>, why: Option<String>) -> Option<ExecReport> {
    let why = why.unwrap_or_default();
    Some(match exec?.as_str() {
        "admitting" => ExecReport::Admitting,
        "started" => ExecReport::Started,
        "failed" => ExecReport::Failed { why },
        _ => ExecReport::Refused { why },
    })
}

fn exec_cols(e: &ExecReport) -> (&'static str, Option<&str>) {
    match e {
        ExecReport::Admitting => ("admitting", None),
        ExecReport::Started => ("started", None),
        ExecReport::Failed { why } => ("failed", Some(why)),
        ExecReport::Refused { why } => ("refused", Some(why)),
    }
}

impl Journal {
    /// Open (or make) `<dir>/journal.db` and the worker's key and ID in
    /// `dir` (`<WH_STATE>/worker`): the folder 0700, the files 0600.
    pub fn open(dir: &Path) -> Result<(Journal, Identity)> {
        Self::open_with_worker_id(dir, None)
    }

    /// Open the journal in `dir`, optionally fixing `worker_id` (used by
    /// Kubernetes sandbox workers whose worker ID is derived deterministically
    /// from `(provider_id, sandbox_name)`).
    pub fn open_with_worker_id(dir: &Path, fixed_worker_id: Option<WorkerId>) -> Result<(Journal, Identity)> {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        set_mode(dir, 0o700);
        let path = dir.join("journal.db");
        let conn = Connection::open(&path).with_context(|| format!("opening {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.busy_timeout(std::time::Duration::from_secs(2))?;
        conn.execute_batch(DDL).context("making the worker journal's tables")?;
        // A journal from before the launch's label: add it.
        let labeled: bool = conn.query_row("SELECT EXISTS (SELECT 1 FROM pragma_table_info('wj_launches') WHERE name = 'label')", [], |r| r.get(0))?;
        if !labeled {
            conn.execute_batch("ALTER TABLE wj_launches ADD COLUMN label TEXT").context("adding the launch's label")?;
        }
        // A journal from before deliveries were per control plane:
        // its rows keep their control plane, now part of the key.
        let per_control: bool = conn.query_row("SELECT pk > 0 FROM pragma_table_info('wj_deliveries') WHERE name = 'control'", [], |r| r.get(0))?;
        if !per_control {
            conn.execute_batch(
                "BEGIN;
                 CREATE TABLE wj_deliveries_keyed (control TEXT NOT NULL, delivery_id TEXT NOT NULL, binding_id TEXT NOT NULL, generation INTEGER NOT NULL,
                   intent_at TEXT NOT NULL, disposition TEXT, PRIMARY KEY (control, delivery_id));
                 INSERT INTO wj_deliveries_keyed SELECT control, delivery_id, binding_id, generation, intent_at, disposition FROM wj_deliveries;
                 DROP TABLE wj_deliveries;
                 ALTER TABLE wj_deliveries_keyed RENAME TO wj_deliveries;
                 COMMIT;",
            )
            .context("keying deliveries by their control plane")?;
        }
        // A journal from before a fence kept its close: add it.
        let closes: bool = conn.query_row("SELECT EXISTS (SELECT 1 FROM pragma_table_info('wj_fences') WHERE name = 'close_pane')", [], |r| r.get(0))?;
        if !closes {
            conn.execute_batch("ALTER TABLE wj_fences ADD COLUMN close_pane INTEGER NOT NULL DEFAULT 0").context("adding the fence's close")?;
        }
        for f in ["journal.db", "journal.db-wal", "journal.db-shm"] {
            set_mode(&dir.join(f), 0o600);
        }
        let mut j = Journal { conn, path };
        let key = load_key(&dir.join("worker.seed"))?;
        let worker = if let Some(w) = fixed_worker_id {
            if j.meta("worker_id")?.as_deref() != Some(w.hex().as_str()) {
                j.set_meta("worker_id", &w.hex())?;
            }
            w
        } else {
            match j.meta("worker_id")? {
                Some(w) => WorkerId::parse(&w).map_err(|e| anyhow!("the journal's worker_id: {e}"))?,
                None => {
                    let w = WorkerId(random_id());
                    j.set_meta("worker_id", &w.hex())?;
                    w
                }
            }
        };
        Ok((j, Identity { worker, key }))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A new ML-DSA-65 key for the worker, in place of `worker.seed` (written
    /// atomically with mode 0600): `wh worker leave --new-key`.
    pub fn new_key(&mut self) -> Result<Key> {
        let dir = self.path.parent().ok_or_else(|| anyhow!("the journal has no folder"))?;
        let path = dir.join("worker.seed");
        let seed = crate::crypto::ZeroizingSeed::random();
        crate::crypto::write_seed_atomic_0600(&path, crate::crypto::Algorithm::MlDsa65, &seed)?;
        Key::from_seed_with_alg("worker", crate::crypto::Algorithm::MlDsa65, seed.as_bytes())
    }

    pub fn meta(&self, k: &str) -> Result<Option<String>> {
        Ok(self.conn.query_row("SELECT v FROM wj_meta WHERE k = ?1", [k], |r| r.get(0)).optional()?)
    }

    pub fn set_meta(&mut self, k: &str, v: &str) -> Result<()> {
        self.conn.execute("INSERT INTO wj_meta (k, v) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v", [k, v])?;
        Ok(())
    }

    /// Every `wj_meta` row whose key starts with `prefix`, by key.
    pub fn metas(&self, prefix: &str) -> Result<Vec<(String, String)>> {
        let mut st = self.conn.prepare("SELECT k, v FROM wj_meta WHERE substr(k, 1, length(?1)) = ?1 ORDER BY k")?;
        let rows = st.query_map([prefix], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Forget every `wj_meta` row whose key starts with `prefix`.
    pub fn forget_meta(&mut self, prefix: &str) -> Result<usize> {
        Ok(self.conn.execute("DELETE FROM wj_meta WHERE substr(k, 1, length(?1)) = ?1", [prefix])?)
    }

    /// A rotation: `control`'s commands and principal stream of the
    /// enrollment before are kept apart under `<control>#<enrollment>`, so
    /// the new enrollment's start at cmd_seq 1 and principal seq 1. Attempt
    /// streams go on.
    pub fn retire(&mut self, control: ControlId, enrollment: u32) -> Result<()> {
        self.tx(|t| t.retire(control, enrollment))
    }

    /// A new boot: its ID in `wj_meta`.
    pub fn begin_boot(&mut self) -> Result<BootId> {
        let boot = BootId(random_id());
        self.set_meta("boot_id", &boot.hex())?;
        Ok(boot)
    }

    /// One journal transaction (BEGIN IMMEDIATE): all of it commits, or none.
    pub fn tx<R>(&mut self, f: impl FnOnce(&Tx<'_>) -> Result<R>) -> Result<R> {
        let tx = self.conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let t = Tx { tx };
        let r = f(&t)?;
        t.tx.commit()?;
        Ok(r)
    }

    /// Reads, outside any write.
    pub fn read<R>(&mut self, f: impl FnOnce(&Tx<'_>) -> Result<R>) -> Result<R> {
        let tx = self.conn.transaction()?;
        let t = Tx { tx };
        f(&t)
    }

    /// Every event not acked yet for `control`, in lane order, each
    /// stream's events contiguous by `seq`.
    pub fn unacked(&self, control: ControlId) -> Result<Vec<WireEvent>> {
        let mut st = self.conn.prepare("SELECT stream, seq, event_id, lane, digest, bytes FROM wj_events WHERE control = ?1 AND acked = 0 ORDER BY stream, seq")?;
        let rows = st.query_map([control.hex()], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (stream, seq, id, lane, digest, bytes) = row?;
            out.push(WireEvent { stream: stream_of(&stream)?, seq: seq as u64, event: EventId::parse(&id)?, lane: lane_of(&lane), digest: Digest::parse(&digest)?, bytes });
        }
        // Lanes in their order, each stream's events kept together, at the
        // first lane any of them is on.
        let mut lane: std::collections::BTreeMap<String, Lane> = std::collections::BTreeMap::new();
        for e in &out {
            let l = lane.entry(stream_name(&e.stream)).or_insert(e.lane);
            *l = (*l).min(e.lane);
        }
        out.sort_by_key(|e| (lane[&stream_name(&e.stream)], stream_name(&e.stream), e.seq));
        Ok(out)
    }

    /// The highest seq written per stream (`Register.cursors.written`).
    pub fn written(&self, control: ControlId) -> Result<Vec<StreamCursor>> {
        let mut st = self.conn.prepare("SELECT stream, next_seq FROM wj_cursors WHERE control = ?1 ORDER BY stream")?;
        let rows = st.query_map([control.hex()], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            let (s, next) = row?;
            out.push(StreamCursor { stream: stream_of(&s)?, seq: (next - 1).max(0) as u64 });
        }
        Ok(out)
    }

    /// Mark everything up to each cursor acked, and drop its bytes (only
    /// after the ack is committed here).
    pub fn ack(&mut self, control: ControlId, acks: &[StreamCursor]) -> Result<()> {
        self.tx(|t| {
            for a in acks {
                let s = stream_name(&a.stream);
                t.tx.execute("DELETE FROM wj_events WHERE control = ?1 AND stream = ?2 AND seq <= ?3", params![control.hex(), s, a.seq as i64])?;
                t.tx.execute("UPDATE wj_cursors SET acked = MAX(acked, ?3) WHERE control = ?1 AND stream = ?2", params![control.hex(), s, a.seq as i64])?;
            }
            Ok(())
        })
    }

    /// The highest contiguous `cmd_seq` journaled for `control` (`ack_commands`).
    pub fn commands_acked(&self, control: ControlId) -> Result<u64> {
        let mut st = self.conn.prepare("SELECT cmd_seq FROM wj_commands WHERE control = ?1 ORDER BY cmd_seq")?;
        let seqs = st.query_map([control.hex()], |r| r.get::<_, i64>(0))?;
        let mut top = 0u64;
        for s in seqs {
            let s = s? as u64;
            if s == top + 1 {
                top = s;
            } else if s > top + 1 {
                break;
            }
        }
        Ok(top)
    }
}

fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
}

/// The worker's seed (atomic 0600), made the first time as ML-DSA-65. Loads
/// legacy bare-hex as Ed25519 and tagged `mldsa65:` as ML-DSA-65 without
/// mutating existing seeds.
fn load_key(path: &Path) -> Result<Key> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let (alg, seed) = crate::crypto::parse_seed_file(&text).with_context(|| format!("parsing {}", path.display()))?;
            Key::from_seed_with_alg("worker", alg, seed.as_bytes())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let seed = crate::crypto::ZeroizingSeed::random();
            crate::crypto::write_seed_atomic_0600(path, crate::crypto::Algorithm::MlDsa65, &seed)?;
            Key::from_seed_with_alg("worker", crate::crypto::Algorithm::MlDsa65, seed.as_bytes())
        }
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// One row of `wj_results`: durable result version tracking
/// so a version number never changes content across a worker crash/restart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResultRecord {
    pub control: ControlId,
    pub attempt: AttemptRef,
    pub name: String,
    pub version: u32,
    pub digest: String,
    pub sent: bool,
}

/// One journal transaction's operations.
pub struct Tx<'a> {
    tx: rusqlite::Transaction<'a>,
}

const LAUNCH_COLS: &str = "l.control, l.binding_id, l.spawn, l.run_id, l.n, l.generation, l.correlation, l.idempotency_key, l.intent_at, l.create_state, l.session, \
    l.window, l.block, l.why, l.registered_block, l.registered_pid, l.registered_at, l.void, l.void_reason, l.voided_at, \
    a.control, a.activation_id, a.boot_id, a.deadline_mono_ms, a.received_at, a.consumed_at, a.exec, a.exec_why, a.activate, \
    f.run_id IS NOT NULL, l.label, COALESCE(f.close_pane, 0)";

fn launch_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Result<Launch>> {
    let s = |i: usize| r.get::<_, Option<String>>(i);
    let (control, binding, spawn, run, n, generation, correlation) =
        (r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?, r.get::<_, i64>(4)?, r.get::<_, i64>(5)?, r.get::<_, String>(6)?);
    let (idem, intent_at, create_state, session, window, block, why) = (s(7)?, r.get::<_, String>(8)?, r.get::<_, String>(9)?, s(10)?, s(11)?, s(12)?, s(13)?);
    let (reg_block, reg_pid, reg_at) = (s(14)?, r.get::<_, Option<i64>>(15)?, s(16)?);
    let (void, void_reason, voided_at) = (r.get::<_, i64>(17)?, s(18)?, s(19)?);
    let (a_control, a_id, a_boot, a_deadline, a_received, a_consumed, a_exec, a_why, a_activate) =
        (s(20)?, s(21)?, s(22)?, r.get::<_, Option<i64>>(23)?, s(24)?, s(25)?, s(26)?, s(27)?, s(28)?);
    let fenced = r.get::<_, bool>(29)?;
    let label = s(30)?;
    let close_fenced = r.get::<_, bool>(31)?;
    Ok((|| {
        let create = match create_state.as_str() {
            "pending" => CreateOutcome::Pending,
            "not_created" => CreateOutcome::NotCreated { why: why.clone().unwrap_or_default() },
            "created" => CreateOutcome::Created {
                session: session.clone().unwrap_or_default(),
                window: window.clone(),
                block: block.clone().ok_or_else(|| anyhow!("a created launch has no block"))?,
            },
            _ => CreateOutcome::Unknown { why: why.clone().unwrap_or_default() },
        };
        let registered = match (reg_block, reg_pid, reg_at) {
            (Some(block), Some(pid), Some(at)) => Some(WrapperRegistration { block, pid: pid as u32, at }),
            _ => None,
        };
        let void =
            (void != 0).then(|| LaunchVoid { reason: void_reason.as_deref().and_then(|r| parse_word(r).ok()).unwrap_or(ReasonCode::Other), at: voided_at.unwrap_or_default() });
        let activation = match (a_control, a_id, a_boot, a_deadline, a_received) {
            (Some(c), Some(id), Some(boot), Some(deadline), Some(received)) => Some(Activation {
                control: ControlId::parse(&c)?,
                activation: ActivationId::parse(&id)?,
                binding: BindingId::parse(&binding)?,
                boot: BootId::parse(&boot)?,
                deadline_mono_ms: deadline as u64,
                received_at: received,
                consumed_at: a_consumed,
                exec: exec_of(a_exec, a_why),
                activate: a_activate.as_deref().map(serde_json::from_str).transpose()?,
            }),
            _ => None,
        };
        Ok(Launch {
            control: ControlId::parse(&control)?,
            binding: BindingId::parse(&binding)?,
            spawn: spawn as u32,
            attempt: AttemptRef { run: RunId::parse(&run)?, n: n as u32 },
            generation: generation as BindingGen,
            correlation: CorrelationId::parse(&correlation)?,
            idempotency_key: idem,
            intent_at,
            create,
            registered,
            void,
            activation,
            fenced,
            label,
            close_fenced,
        })
    })())
}

fn reservation_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Result<Reservation>> {
    let (offer, control, run, n, slots, ws, boot, lease, state) = (
        r.get::<_, String>(0)?,
        r.get::<_, String>(1)?,
        r.get::<_, String>(2)?,
        r.get::<_, i64>(3)?,
        r.get::<_, i64>(4)?,
        r.get::<_, Option<String>>(5)?,
        r.get::<_, String>(6)?,
        r.get::<_, i64>(7)?,
        r.get::<_, String>(8)?,
    );
    Ok((|| {
        Ok(Reservation {
            offer: OfferId::parse(&offer)?,
            control: ControlId::parse(&control)?,
            attempt: AttemptRef { run: RunId::parse(&run)?, n: n as u32 },
            slots: slots as u32,
            workspace: ws.map(WorkspaceKey),
            boot: BootId::parse(&boot)?,
            lease_until_mono_ms: lease as u64,
            state: parse_word(&state)?,
        })
    })())
}

const RESERVATION_COLS: &str = "offer_id, control, run_id, n, slots, workspace_key, boot_id, lease_until_mono_ms, state";

/// What consuming an activation came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Consumed {
    /// Consumed now: its Launch may go to the wrapper.
    Now,
    /// Consumed before: the same Launch goes to the same wrapper again.
    Already,
    /// No launch, or no activation for it yet.
    Missing,
    /// The launch is void.
    Void,
    /// A Cancel fenced the attempt.
    Fenced,
    /// Received in another boot, never consumed: void.
    OtherBoot,
    /// Past its deadline on this boot's monotonic clock.
    Expired,
}

/// Why a reservation wasn't made.
#[derive(Debug, PartialEq, Eq)]
pub enum NotReserved {
    /// Another live reservation holds the workspace (`wj_lock`).
    Locked,
    /// This attempt already has one.
    Exists,
}

impl Tx<'_> {
    /// `Journal::retire` inside a transaction of the caller's (a rotation
    /// raises its pin in the same one).
    pub fn retire(&self, control: ControlId, enrollment: u32) -> Result<()> {
        let old = format!("{control}#{enrollment}");
        self.tx.execute("UPDATE wj_commands SET control = ?2 WHERE control = ?1", params![control.hex(), old])?;
        for table in ["wj_events", "wj_cursors"] {
            self.tx.execute(&format!("UPDATE {table} SET control = ?2 WHERE control = ?1 AND stream = 'principal'"), params![control.hex(), old])?;
        }
        Ok(())
    }

    /// `wj_meta` read, written and forgotten inside a transaction.
    pub fn meta(&self, k: &str) -> Result<Option<String>> {
        Ok(self.tx.query_row("SELECT v FROM wj_meta WHERE k = ?1", [k], |r| r.get(0)).optional()?)
    }

    pub fn set_meta(&self, k: &str, v: &str) -> Result<()> {
        self.tx.execute("INSERT INTO wj_meta (k, v) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v", [k, v])?;
        Ok(())
    }

    pub fn forget_meta(&self, prefix: &str) -> Result<usize> {
        Ok(self.tx.execute("DELETE FROM wj_meta WHERE substr(k, 1, length(?1)) = ?1", [prefix])?)
    }

    // ---- commands and fences ----

    /// The disposition a command got the first time, if it was seen.
    pub fn command(&self, control: ControlId, command: &WireCommand) -> Result<Option<String>> {
        Ok(self
            .tx
            .query_row("SELECT disposition FROM wj_commands WHERE control = ?1 AND command_id = ?2", params![control.hex(), command.command.hex()], |r| r.get(0))
            .optional()?)
    }

    /// A command journaled under one of `control`'s retired enrollments
    /// (`<control>#<n>`), by its ID: its disposition. A rotation
    /// moves a live command to the new enrollment with its ID kept,
    /// and it's applied at most once.
    pub fn retired_command(&self, control: ControlId, command: &WireCommand) -> Result<Option<String>> {
        Ok(self
            .tx
            .query_row(
                "SELECT disposition FROM wj_commands WHERE substr(control, 1, length(?1) + 1) = ?1 || '#' AND command_id = ?2 ORDER BY at DESC LIMIT 1",
                params![control.hex(), command.command.hex()],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Journal a command as applied (accepted, rejected or expired).
    pub fn put_command(&self, control: ControlId, command: &WireCommand, disposition: &str) -> Result<()> {
        let typ = serde_json::to_value(&command.body)?["type"].as_str().unwrap_or_default().to_string();
        self.tx.execute(
            "INSERT INTO wj_commands (control, command_id, cmd_seq, type, disposition, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![control.hex(), command.command.hex(), command.cmd_seq as i64, typ, disposition, crate::time::now_ms()],
        )?;
        Ok(())
    }

    /// A Cancel's fence: an unconsumed activation of this attempt, or a
    /// later Offer for it, is refused from now on.
    pub fn fence(&self, control: ControlId, attempt: AttemptRef) -> Result<()> {
        self.fence_with(control, attempt, false)
    }

    /// `fence`, keeping whether its cancel asked to close the pane: once
    /// any one did, it's closed.
    pub fn fence_with(&self, control: ControlId, attempt: AttemptRef, close_pane: bool) -> Result<()> {
        self.tx.execute(
            "INSERT INTO wj_fences (control, run_id, n, at, close_pane) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (control, run_id, n) DO UPDATE SET close_pane = MAX(close_pane, excluded.close_pane)",
            params![control.hex(), attempt.run.hex(), attempt.n, crate::time::now_ms(), close_pane as i64],
        )?;
        Ok(())
    }

    pub fn fenced(&self, control: ControlId, attempt: AttemptRef) -> Result<bool> {
        Ok(self
            .tx
            .query_row("SELECT 1 FROM wj_fences WHERE control = ?1 AND run_id = ?2 AND n = ?3", params![control.hex(), attempt.run.hex(), attempt.n], |_| Ok(()))
            .optional()?
            .is_some())
    }

    // ---- reservations ----

    /// Insert a held reservation. The `wj_lock` index is the workspace lock.
    pub fn reserve(&self, r: &Reservation) -> Result<std::result::Result<(), NotReserved>> {
        let res = self.tx.execute(
            "INSERT INTO wj_reservations (offer_id, control, run_id, n, slots, workspace_key, boot_id, lease_until_mono_ms, state) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                r.offer.hex(),
                r.control.hex(),
                r.attempt.run.hex(),
                r.attempt.n,
                r.slots,
                r.workspace.as_ref().map(|w| w.0.clone()),
                r.boot.hex(),
                r.lease_until_mono_ms as i64,
                word(&r.state)
            ],
        );
        match res {
            Ok(_) => Ok(Ok(())),
            Err(rusqlite::Error::SqliteFailure(e, Some(msg))) if e.code == rusqlite::ErrorCode::ConstraintViolation => {
                if msg.contains("workspace_key") {
                    Ok(Err(NotReserved::Locked))
                } else {
                    Ok(Err(NotReserved::Exists))
                }
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Slots held now across every control plane: the reservations
    /// held, preparing or launched, whichever link took them.
    pub fn slots_held(&self) -> Result<u64> {
        Ok(self.tx.query_row("SELECT COALESCE(SUM(slots), 0) FROM wj_reservations WHERE state IN ('held', 'preparing', 'launched')", [], |r| r.get::<_, i64>(0))?.max(0) as u64)
    }

    pub fn reservation(&self, offer: OfferId) -> Result<Option<Reservation>> {
        let r = self.tx.query_row(&format!("SELECT {RESERVATION_COLS} FROM wj_reservations WHERE offer_id = ?1"), [offer.hex()], reservation_row).optional()?;
        r.transpose()
    }

    pub fn reservation_of(&self, control: ControlId, attempt: AttemptRef) -> Result<Option<Reservation>> {
        let r = self
            .tx
            .query_row(
                &format!("SELECT {RESERVATION_COLS} FROM wj_reservations WHERE control = ?1 AND run_id = ?2 AND n = ?3"),
                params![control.hex(), attempt.run.hex(), attempt.n],
                reservation_row,
            )
            .optional()?;
        r.transpose()
    }

    pub fn reservations(&self) -> Result<Vec<Reservation>> {
        let mut st = self.tx.prepare(&format!("SELECT {RESERVATION_COLS} FROM wj_reservations ORDER BY offer_id"))?;
        let rows = st.query_map([], reservation_row)?;
        rows.map(|r| r?).collect()
    }

    pub fn set_reservation(&self, offer: OfferId, state: ReservationState) -> Result<()> {
        self.tx.execute("UPDATE wj_reservations SET state = ?2 WHERE offer_id = ?1", params![offer.hex(), word(&state)])?;
        Ok(())
    }

    // ---- launches ----

    /// The launch intent, committed before the runtime call.
    #[allow(clippy::too_many_arguments)]
    pub fn put_launch(
        &self,
        control: ControlId,
        attempt: AttemptRef,
        binding: BindingId,
        generation: BindingGen,
        spawn: u32,
        correlation: CorrelationId,
        key: Option<&str>,
    ) -> Result<()> {
        self.tx.execute(
            "INSERT INTO wj_launches (control, binding_id, spawn, run_id, n, generation, correlation, idempotency_key, intent_at, create_state) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'pending')",
            params![control.hex(), binding.hex(), spawn, attempt.run.hex(), attempt.n, generation, correlation.hex(), key, crate::time::now_ms()],
        )?;
        Ok(())
    }

    /// What the create call came to (M0's three outcomes).
    /// The pane's name in its session, `session_label/label`, as the Bind
    /// named it: what the sweep finds it by when nothing else says (R2-4).
    pub fn set_launch_label(&self, binding: BindingId, spawn: u32, label: &str) -> Result<()> {
        self.tx.execute("UPDATE wj_launches SET label = ?3 WHERE binding_id = ?1 AND spawn = ?2", params![binding.hex(), spawn, label])?;
        Ok(())
    }

    pub fn set_create(&self, binding: BindingId, spawn: u32, outcome: &CreateOutcome) -> Result<()> {
        let (state, session, window, block, why) = match outcome {
            CreateOutcome::Pending => ("pending", None, None, None, None),
            CreateOutcome::NotCreated { why } => ("not_created", None, None, None, Some(why.as_str())),
            CreateOutcome::Created { session, window, block } => ("created", Some(session.as_str()), window.as_deref(), Some(block.as_str()), None),
            CreateOutcome::Unknown { why } => ("unknown", None, None, None, Some(why.as_str())),
        };
        self.tx.execute(
            "UPDATE wj_launches SET create_state = ?3, session = COALESCE(?4, session), window = COALESCE(?5, window), block = COALESCE(?6, block), why = ?7 \
             WHERE binding_id = ?1 AND spawn = ?2",
            params![binding.hex(), spawn, state, session, window, block, why],
        )?;
        Ok(())
    }

    /// Record the wrapper that proved its pane. Only the first: a launch
    /// registered by another pane or pid keeps it, and this says false
    /// The same wrapper again is true, and changes nothing.
    pub fn set_registered(&self, binding: BindingId, spawn: u32, reg: &WrapperRegistration) -> Result<bool> {
        let n = self.tx.execute(
            "UPDATE wj_launches SET registered_block = ?3, registered_pid = ?4, registered_at = COALESCE(registered_at, ?5) \
             WHERE binding_id = ?1 AND spawn = ?2 AND (registered_block IS NULL OR (registered_block = ?3 AND registered_pid = ?4))",
            params![binding.hex(), spawn, reg.block, reg.pid, reg.at],
        )?;
        Ok(n == 1)
    }

    /// Fence a launch. Refused (false) when its binding's activation was
    /// consumed: that one takes the NotAdmitted path instead. A launch
    /// already void stays as it was (false).
    pub fn void_launch(&self, binding: BindingId, spawn: u32, reason: ReasonCode) -> Result<bool> {
        let consumed: bool =
            self.tx.query_row("SELECT consumed_at IS NOT NULL FROM wj_activations WHERE binding_id = ?1", [binding.hex()], |r| r.get(0)).optional()?.unwrap_or(false);
        if consumed {
            return Ok(false);
        }
        let n = self.tx.execute(
            "UPDATE wj_launches SET void = 1, void_reason = ?3, voided_at = ?4 WHERE binding_id = ?1 AND spawn = ?2 AND void = 0",
            params![binding.hex(), spawn, word(&reason), crate::time::now_ms()],
        )?;
        Ok(n == 1)
    }

    fn launches_where(&self, cond: &str, p: impl rusqlite::Params) -> Result<Vec<Launch>> {
        let sql = format!(
            "SELECT {LAUNCH_COLS} FROM wj_launches l LEFT JOIN wj_activations a ON a.binding_id = l.binding_id \
             LEFT JOIN wj_fences f ON f.control = l.control AND f.run_id = l.run_id AND f.n = l.n WHERE {cond} ORDER BY l.intent_at, l.binding_id, l.spawn"
        );
        let mut st = self.tx.prepare(&sql)?;
        let rows = st.query_map(p, launch_row)?;
        rows.map(|r| r?).collect()
    }

    pub fn launch_by_correlation(&self, c: CorrelationId) -> Result<Option<Launch>> {
        Ok(self.launches_where("l.correlation = ?1", [c.hex()])?.into_iter().next())
    }

    pub fn launch(&self, binding: BindingId, spawn: u32) -> Result<Option<Launch>> {
        Ok(self.launches_where("l.binding_id = ?1 AND l.spawn = ?2", params![binding.hex(), spawn])?.into_iter().next())
    }

    /// A binding's newest spawn.
    pub fn latest_launch(&self, binding: BindingId) -> Result<Option<Launch>> {
        Ok(self.launches_where("l.binding_id = ?1", [binding.hex()])?.into_iter().max_by_key(|l| l.spawn))
    }

    /// Every launch of an attempt.
    pub fn launches_of(&self, control: ControlId, attempt: AttemptRef) -> Result<Vec<Launch>> {
        self.launches_where("l.control = ?1 AND l.run_id = ?2 AND l.n = ?3", params![control.hex(), attempt.run.hex(), attempt.n])
    }

    pub fn launches(&self) -> Result<Vec<Launch>> {
        self.launches_where("1", [])
    }

    // ---- activations ----

    /// An Activate received: journaled before anything waits on it.
    pub fn put_activation(&self, control: ControlId, a: &Activate, boot: BootId, deadline_mono_ms: u64) -> Result<()> {
        self.tx.execute(
            "INSERT INTO wj_activations (control, activation_id, binding_id, boot_id, deadline_mono_ms, received_at, activate) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![control.hex(), a.activation.hex(), a.binding.hex(), boot.hex(), deadline_mono_ms as i64, crate::time::now_ms(), serde_json::to_string(a)?],
        )?;
        Ok(())
    }

    /// Consume a binding's activation, unless its launch is void: the
    /// fence and the consume can't both win. True when it's consumed now.
    pub fn consume(&self, binding: BindingId, spawn: u32) -> Result<bool> {
        Ok(self.consume_at(binding, spawn, None)? == Consumed::Now)
    }

    /// Consume a binding's activation, checking in this one transaction
    /// everything that refuses it: a void launch, a Cancel's fence,
    /// and, given this boot and its monotonic now, an activation from
    /// another boot or past its deadline. A consumed one stays consumed:
    /// its Launch goes again to the same wrapper, unless it's fenced since.
    pub fn consume_at(&self, binding: BindingId, spawn: u32, at: Option<(BootId, u64)>) -> Result<Consumed> {
        let Some((void, fenced)) = self
            .tx
            .query_row(
                "SELECT l.void, EXISTS (SELECT 1 FROM wj_fences f WHERE f.control = l.control AND f.run_id = l.run_id AND f.n = l.n) \
                 FROM wj_launches l WHERE l.binding_id = ?1 AND l.spawn = ?2",
                params![binding.hex(), spawn],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?)),
            )
            .optional()?
        else {
            return Ok(Consumed::Missing);
        };
        if void != 0 {
            return Ok(Consumed::Void);
        }
        if fenced {
            return Ok(Consumed::Fenced);
        }
        let Some((boot, deadline, consumed)) = self
            .tx
            .query_row("SELECT boot_id, deadline_mono_ms, consumed_at IS NOT NULL FROM wj_activations WHERE binding_id = ?1", [binding.hex()], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, bool>(2)?))
            })
            .optional()?
        else {
            return Ok(Consumed::Missing);
        };
        if consumed {
            return Ok(Consumed::Already);
        }
        if let Some((this, now)) = at {
            if boot != this.hex() {
                return Ok(Consumed::OtherBoot);
            }
            if now > deadline as u64 {
                return Ok(Consumed::Expired);
            }
        }
        self.tx.execute("UPDATE wj_activations SET consumed_at = ?2 WHERE binding_id = ?1 AND consumed_at IS NULL", params![binding.hex(), crate::time::now_ms()])?;
        Ok(Consumed::Now)
    }

    pub fn set_exec(&self, binding: BindingId, e: &ExecReport) -> Result<()> {
        let (exec, why) = exec_cols(e);
        self.tx.execute("UPDATE wj_activations SET exec = ?2, exec_why = ?3 WHERE binding_id = ?1", params![binding.hex(), exec, why])?;
        Ok(())
    }

    // ---- deliveries ----

    /// A delivery's intent, before typing. False when `control` used the ID
    /// before; another control plane's IDs are its own.
    pub fn put_delivery(&self, control: ControlId, d: crate::execution::ids::DeliveryId, binding: BindingId, generation: BindingGen) -> Result<bool> {
        let n = self.tx.execute(
            "INSERT OR IGNORE INTO wj_deliveries (control, delivery_id, binding_id, generation, intent_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![control.hex(), d.hex(), binding.hex(), generation, crate::time::now_ms()],
        )?;
        Ok(n == 1)
    }

    /// A delivery's disposition: `Some(None)` when its intent is journaled
    /// with no disposition yet; `None` when it was never seen.
    pub fn delivery(&self, control: ControlId, d: crate::execution::ids::DeliveryId) -> Result<Option<Option<DeliveryDisposition>>> {
        let v: Option<Option<String>> =
            self.tx.query_row("SELECT disposition FROM wj_deliveries WHERE control = ?1 AND delivery_id = ?2", [control.hex(), d.hex()], |r| r.get(0)).optional()?;
        v.map(|d| d.map(|s| serde_json::from_str(&s)).transpose().map_err(anyhow::Error::from)).transpose()
    }

    pub fn set_delivery(&self, control: ControlId, d: crate::execution::ids::DeliveryId, disp: &DeliveryDisposition) -> Result<()> {
        self.tx.execute("UPDATE wj_deliveries SET disposition = ?3 WHERE control = ?1 AND delivery_id = ?2", params![control.hex(), d.hex(), serde_json::to_string(disp)?])?;
        Ok(())
    }

    /// At boot, deliveries with intent and no disposition are uncertain
    /// now. Each one's control plane, ID and binding, so it can be told.
    pub fn settle_deliveries(&self) -> Result<Vec<(ControlId, crate::execution::ids::DeliveryId, BindingId, DeliveryDisposition)>> {
        let rows: Vec<(String, String, String)> = {
            let mut st = self.tx.prepare("SELECT control, delivery_id, binding_id FROM wj_deliveries WHERE disposition IS NULL")?;
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?
        };
        let disp = DeliveryDisposition::Uncertain { why: "the worker restarted while typing it".into() };
        let mut out = Vec::new();
        for (c, id, b) in rows {
            let (c, d, b) = (ControlId::parse(&c)?, crate::execution::ids::DeliveryId::parse(&id)?, BindingId::parse(&b)?);
            self.set_delivery(c, d, &disp)?;
            out.push((c, d, b, disp.clone()));
        }
        Ok(out)
    }

    // ---- the event outbox ----

    /// The seq the stream's next event gets.
    pub fn next_seq(&self, control: ControlId, stream: &Stream) -> Result<u64> {
        let next: Option<i64> =
            self.tx.query_row("SELECT next_seq FROM wj_cursors WHERE control = ?1 AND stream = ?2", params![control.hex(), stream_name(stream)], |r| r.get(0)).optional()?;
        Ok(next.unwrap_or(1) as u64)
    }

    /// How many of `stream`'s events wait for `control`'s ack.
    pub fn unacked_on(&self, control: ControlId, stream: &Stream) -> Result<u64> {
        Ok(self
            .tx
            .query_row("SELECT count(*) FROM wj_events WHERE control = ?1 AND stream = ?2 AND acked = 0", params![control.hex(), stream_name(stream)], |r| r.get::<_, i64>(0))?
            as u64)
    }

    /// How many events wait for `control`'s ack: the outbox's fill, for backpressure.
    pub fn unacked_count(&self, control: ControlId) -> Result<u64> {
        Ok(self.tx.query_row("SELECT count(*) FROM wj_events WHERE control = ?1 AND acked = 0", [control.hex()], |r| r.get::<_, i64>(0))? as u64)
    }

    /// Journal an event's exact bytes, with the stream's next seq.
    pub fn event(&self, control: ControlId, stream: &Stream, lane: Lane, body: &EventBody) -> Result<WireEvent> {
        let name = stream_name(stream);
        let next: i64 =
            self.tx.query_row("SELECT next_seq FROM wj_cursors WHERE control = ?1 AND stream = ?2", params![control.hex(), name], |r| r.get(0)).optional()?.unwrap_or(1);
        let bytes = serde_json::to_string(body)?;
        let digest = Digest::of(bytes.as_bytes());
        let event = EventId(random_id());
        self.tx.execute(
            "INSERT INTO wj_events (control, stream, seq, event_id, lane, digest, bytes) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![control.hex(), name, next, event.hex(), lane_name(lane), digest.as_str(), bytes],
        )?;
        self.tx.execute(
            "INSERT INTO wj_cursors (control, stream, next_seq) VALUES (?1, ?2, ?3) ON CONFLICT(control, stream) DO UPDATE SET next_seq = excluded.next_seq",
            params![control.hex(), name, next + 1],
        )?;
        Ok(WireEvent { stream: stream.clone(), seq: next as u64, event, lane, digest, bytes })
    }

    // ---- results (`wj_results`) ----

    /// Every journaled version of result `name` for `(control, attempt)`, in version order.
    pub fn result_versions(&self, control: ControlId, attempt: AttemptRef, name: &str) -> Result<Vec<ResultRecord>> {
        let mut st = self.tx.prepare("SELECT version, digest, sent FROM wj_results WHERE control = ?1 AND run_id = ?2 AND n = ?3 AND name = ?4 ORDER BY version")?;
        let rows = st.query_map(params![control.hex(), attempt.run.hex(), attempt.n, name], |r| {
            Ok(ResultRecord { control, attempt, name: name.to_string(), version: r.get::<_, u32>(0)?, digest: r.get::<_, String>(1)?, sent: r.get::<_, i64>(2)? != 0 })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Record or look up a result snapshot by sequence:
    /// - If the latest recorded version for `(control, attempt, name)` already
    ///   has `digest`, returns `(latest_version, already_sent)` so unchanged
    ///   content keeps its version across polls and restarts.
    /// - Otherwise allocates `latest_version + 1` (starting at 1), inserts with
    ///   `sent = 0`, and returns `(new_version, false)`. Returning to an older
    ///   digest (A -> B -> A) therefore becomes v3, never re-using v1.
    pub fn record_result(&self, control: ControlId, attempt: AttemptRef, name: &str, digest: &str) -> Result<(u32, bool)> {
        let latest: Option<(u32, String, i64)> = self
            .tx
            .query_row(
                "SELECT version, digest, sent FROM wj_results WHERE control = ?1 AND run_id = ?2 AND n = ?3 AND name = ?4 ORDER BY version DESC LIMIT 1",
                params![control.hex(), attempt.run.hex(), attempt.n, name],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        if let Some((ver, last_digest, sent)) = latest {
            if last_digest == digest {
                return Ok((ver, sent != 0));
            }
            let next = ver + 1;
            self.tx.execute(
                "INSERT INTO wj_results (control, run_id, n, name, version, digest, sent) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0)",
                params![control.hex(), attempt.run.hex(), attempt.n, name, next, digest],
            )?;
            return Ok((next, false));
        }
        self.tx.execute(
            "INSERT INTO wj_results (control, run_id, n, name, version, digest, sent) VALUES (?1, ?2, ?3, ?4, 1, ?5, 0)",
            params![control.hex(), attempt.run.hex(), attempt.n, name, digest],
        )?;
        Ok((1, false))
    }

    /// Mark `(control, attempt, name, version)` as sent after journaling `ResultReady`.
    pub fn mark_result_sent(&self, control: ControlId, attempt: AttemptRef, name: &str, version: u32) -> Result<()> {
        self.tx.execute(
            "UPDATE wj_results SET sent = 1 WHERE control = ?1 AND run_id = ?2 AND n = ?3 AND name = ?4 AND version = ?5",
            params![control.hex(), attempt.run.hex(), attempt.n, name, version],
        )?;
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn temp_dir(tag: &str) -> crate::hub::TestDir {
    let dir = std::env::temp_dir().join(format!("wh-worker-{tag}-{}-{}", std::process::id(), random_id().short()));
    let _ = std::fs::remove_dir_all(&dir);
    crate::hub::TestDir(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::bail;

    fn control() -> ControlId {
        ControlId(random_id())
    }

    fn attempt() -> AttemptRef {
        AttemptRef { run: RunId(random_id()), n: 1 }
    }

    fn reservation(control: ControlId, boot: BootId, ws: Option<&str>) -> Reservation {
        Reservation {
            offer: OfferId(random_id()),
            control,
            attempt: attempt(),
            slots: 1,
            workspace: ws.map(|w| WorkspaceKey(w.into())),
            boot,
            lease_until_mono_ms: 30_000,
            state: ReservationState::Held,
        }
    }

    #[test]
    fn the_journal_keeps_its_identity_and_its_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("identity");
        let (_, a) = Journal::open(&dir.0).unwrap();
        let (_, b) = Journal::open(&dir.0).unwrap();
        assert_eq!(a.worker, b.worker, "one worker ID for the journal's life");
        assert_eq!(a.key.keyid(), b.key.keyid(), "one key");
        for f in ["journal.db", "worker.seed"] {
            let mode = std::fs::metadata(dir.0.join(f)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{f}");
        }
        assert_eq!(std::fs::metadata(&dir.0).unwrap().permissions().mode() & 0o777, 0o700);
    }

    /// One live writer per mutable workspace (`wj_lock`); a folder
    /// isn't locked; a released reservation frees its workspace.
    #[test]
    fn the_workspace_lock_takes_one_live_writer() {
        let dir = temp_dir("lock");
        let (mut j, _) = Journal::open(&dir.0).unwrap();
        let (c, boot) = (control(), BootId(random_id()));
        let first = reservation(c, boot, Some("git:acme/api:lineage-1"));
        assert_eq!(j.tx(|t| t.reserve(&first)).unwrap(), Ok(()));
        let second = reservation(c, boot, Some("git:acme/api:lineage-1"));
        assert_eq!(j.tx(|t| t.reserve(&second)).unwrap(), Err(NotReserved::Locked));
        // Folders aren't locked: two runs may share one.
        for _ in 0..2 {
            assert_eq!(j.tx(|t| t.reserve(&reservation(c, boot, Some("folder:w:/Users/you/git/api")))).unwrap(), Ok(()));
        }
        // Released, the workspace is free again.
        j.tx(|t| t.set_reservation(first.offer, ReservationState::Released)).unwrap();
        assert_eq!(j.tx(|t| t.reserve(&second)).unwrap(), Ok(()));
        // Void too.
        j.tx(|t| t.set_reservation(second.offer, ReservationState::Void)).unwrap();
        assert_eq!(j.tx(|t| t.reserve(&reservation(c, boot, Some("git:acme/api:lineage-1")))).unwrap(), Ok(()));
        // One reservation per attempt.
        let mut again = reservation(c, boot, None);
        again.attempt = first.attempt;
        assert_eq!(j.tx(|t| t.reserve(&again)).unwrap(), Err(NotReserved::Exists));
    }

    /// A journal transaction commits whole or not at all.
    #[test]
    fn a_failed_transaction_leaves_nothing() {
        let dir = temp_dir("tx");
        let (mut j, _) = Journal::open(&dir.0).unwrap();
        let c = control();
        let a = attempt();
        let r: Result<()> = j.tx(|t| {
            t.event(c, &Stream::Attempt { attempt: a }, Lane::Run, &EventBody::Resumed)?;
            t.fence(c, a)?;
            bail!("the disk filled")
        });
        assert!(r.is_err());
        assert!(j.unacked(c).unwrap().is_empty());
        assert!(!j.read(|t| t.fenced(c, a)).unwrap());
        assert!(j.written(c).unwrap().is_empty());
    }

    /// Each stream's seq from 1 with no gaps, exact bytes and their
    /// digest, resent until acked, then dropped; streams contiguous; lanes
    /// in order.
    #[test]
    fn events_are_sequenced_per_stream_and_dropped_once_acked() {
        let dir = temp_dir("events");
        let (mut j, _) = Journal::open(&dir.0).unwrap();
        let c = control();
        let (a, b) = (Stream::Attempt { attempt: attempt() }, Stream::Attempt { attempt: attempt() });
        j.tx(|t| {
            t.event(c, &a, Lane::Run, &EventBody::Preparing { lease_ms: 1 })?;
            t.event(c, &b, Lane::Run, &EventBody::Resumed)?;
            t.event(c, &a, Lane::Control, &EventBody::Finishing)?;
            t.event(c, &Stream::Principal, Lane::Control, &EventBody::Drained { active: vec![] })
        })
        .unwrap();
        let ev = j.unacked(c).unwrap();
        assert_eq!(ev.len(), 4);
        assert!(ev.iter().all(|e| e.digest_matches()));
        let of = |s: &Stream| ev.iter().filter(|e| &e.stream == s).map(|e| e.seq).collect::<Vec<_>>();
        assert_eq!((of(&a), of(&b)), (vec![1, 2], vec![1]));
        // Control-lane streams first, each stream's events together.
        let order: Vec<String> = ev.iter().map(|e| format!("{}#{}", stream_name(&e.stream), e.seq)).collect();
        let pos = |s: &str| order.iter().position(|o| o == s).unwrap();
        assert!(pos(&format!("{}#1", stream_name(&a))) + 1 == pos(&format!("{}#2", stream_name(&a))), "{order:?}");
        assert!(pos(&format!("{}#1", stream_name(&b))) > pos(&format!("{}#2", stream_name(&a))), "the run lane after control: {order:?}");
        assert_eq!(j.written(c).unwrap().iter().find(|w| w.stream == a).unwrap().seq, 2);
        j.ack(c, &[StreamCursor { stream: a.clone(), seq: 1 }]).unwrap();
        let left = j.unacked(c).unwrap();
        assert_eq!(left.len(), 3);
        assert!(!left.iter().any(|e| e.stream == a && e.seq == 1), "an acked event is dropped");
        // The next event on a keeps counting after its acked ones.
        let e = j.tx(|t| t.event(c, &a, Lane::Run, &EventBody::Resumed)).unwrap();
        assert_eq!(e.seq, 3);
    }

    /// `ack_commands` is the highest contiguous cmd_seq journaled.
    #[test]
    fn commands_acked_stops_at_a_gap() {
        let dir = temp_dir("cmds");
        let (mut j, _) = Journal::open(&dir.0).unwrap();
        let c = control();
        let cmd = |seq: u64| WireCommand {
            cmd_seq: seq,
            command: crate::execution::ids::CommandId(random_id()),
            lane: Lane::Control,
            attempt: None,
            expected_revision: None,
            body: crate::execution::wire::Command::Undrain,
        };
        let (one, two, four) = (cmd(1), cmd(2), cmd(4));
        j.tx(|t| {
            t.put_command(c, &one, "accepted")?;
            t.put_command(c, &two, "accepted")?;
            t.put_command(c, &four, "accepted")
        })
        .unwrap();
        assert_eq!(j.commands_acked(c).unwrap(), 2);
        assert_eq!(j.read(|t| t.command(c, &two)).unwrap().as_deref(), Some("accepted"));
        assert_eq!(j.read(|t| t.command(c, &cmd(3))).unwrap(), None);
    }

    /// A fence and a consume can't both win, and a consumed activation
    /// is never voided.
    #[test]
    fn the_launch_fence_and_the_consume_exclude_each_other() {
        let dir = temp_dir("fence");
        let (mut j, _) = Journal::open(&dir.0).unwrap();
        let (c, boot) = (control(), BootId(random_id()));
        let launch = |j: &mut Journal| {
            let (a, b) = (attempt(), BindingId(random_id()));
            j.tx(|t| t.put_launch(c, a, b, 1, 1, CorrelationId(random_id()), None)).unwrap();
            let act = Activate {
                attempt: a,
                activation: ActivationId(random_id()),
                binding: b,
                generation: 1,
                intent_revision: 3,
                ttl_ms: 60_000,
                launch: crate::execution::wire::Launch {
                    argv: vec!["claude".into()],
                    env: Default::default(),
                    unset: vec![],
                    cwd: "/w".into(),
                    then_deliver: None,
                    token: false,
                    disable_codex_mcp: false,
                },
                results: vec![],
                docket: None,
                lineage_generation: None,
            };
            j.tx(|t| t.put_activation(c, &act, boot, 60_000)).unwrap();
            b
        };
        // Fenced first: the consume is refused.
        let b = launch(&mut j);
        assert!(j.tx(|t| t.void_launch(b, 1, ReasonCode::WrapperGone)).unwrap());
        assert!(!j.tx(|t| t.consume(b, 1)).unwrap());
        let l = j.read(|t| t.launch(b, 1)).unwrap().unwrap();
        assert_eq!(l.void.as_ref().map(|v| v.reason), Some(ReasonCode::WrapperGone));
        assert!(!l.consumed());
        // Consumed first: the fence is refused, and the launch stays live.
        let b = launch(&mut j);
        assert!(j.tx(|t| t.consume(b, 1)).unwrap());
        assert!(!j.tx(|t| t.consume(b, 1)).unwrap(), "consumed once");
        assert!(!j.tx(|t| t.void_launch(b, 1, ReasonCode::ActivationExpired)).unwrap());
        let l = j.read(|t| t.launch(b, 1)).unwrap().unwrap();
        assert!(l.void.is_none() && l.consumed());
        assert!(l.activation.unwrap().activate.is_some(), "the Launch survives for the same wrapper");
        // Racing threads: exactly one wins, each time.
        let path = dir.0.clone();
        for _ in 0..20 {
            let b = launch(&mut j);
            let p1 = path.clone();
            let p2 = path.clone();
            let fence = std::thread::spawn(move || Journal::open(&p1).unwrap().0.tx(|t| t.void_launch(b, 1, ReasonCode::WrapperGone)).unwrap());
            let consume = std::thread::spawn(move || Journal::open(&p2).unwrap().0.tx(|t| t.consume(b, 1)).unwrap());
            let (f, k) = (fence.join().unwrap(), consume.join().unwrap());
            assert!(f ^ k, "fence {f}, consume {k}: exactly one wins");
        }
    }

    /// The consume reports what refused it, checked in its own
    /// transaction: a fence, a void launch, another boot, a passed deadline.
    #[test]
    fn the_consume_says_what_refused_it() {
        let dir = temp_dir("consume-at");
        let (mut j, _) = Journal::open(&dir.0).unwrap();
        let (c, boot) = (control(), BootId(random_id()));
        let make = |j: &mut Journal, deadline: u64, act_boot: BootId| {
            let (a, b) = (attempt(), BindingId(random_id()));
            j.tx(|t| t.put_launch(c, a, b, 1, 1, CorrelationId(random_id()), None)).unwrap();
            let act = Activate {
                attempt: a,
                activation: ActivationId(random_id()),
                binding: b,
                generation: 1,
                intent_revision: 3,
                ttl_ms: 60_000,
                launch: crate::execution::wire::Launch {
                    argv: vec!["claude".into()],
                    env: Default::default(),
                    unset: vec![],
                    cwd: "/w".into(),
                    then_deliver: None,
                    token: false,
                    disable_codex_mcp: false,
                },
                results: vec![],
                docket: None,
                lineage_generation: None,
            };
            j.tx(|t| t.put_activation(c, &act, act_boot, deadline)).unwrap();
            (a, b)
        };
        let at = Some((boot, 1_000));
        assert_eq!(j.tx(|t| t.consume_at(BindingId(random_id()), 1, at)).unwrap(), Consumed::Missing);
        let (_, b) = make(&mut j, 5_000, boot);
        assert_eq!(j.tx(|t| t.consume_at(b, 1, at)).unwrap(), Consumed::Now);
        assert_eq!(j.tx(|t| t.consume_at(b, 1, at)).unwrap(), Consumed::Already, "the same Launch again");
        let (a, b) = make(&mut j, 5_000, boot);
        j.tx(|t| t.fence(c, a)).unwrap();
        assert_eq!(j.tx(|t| t.consume_at(b, 1, at)).unwrap(), Consumed::Fenced);
        let (_, b) = make(&mut j, 5_000, boot);
        j.tx(|t| t.void_launch(b, 1, ReasonCode::WrapperGone)).unwrap();
        assert_eq!(j.tx(|t| t.consume_at(b, 1, at)).unwrap(), Consumed::Void);
        let (_, b) = make(&mut j, 5_000, BootId(random_id()));
        assert_eq!(j.tx(|t| t.consume_at(b, 1, at)).unwrap(), Consumed::OtherBoot);
        let (_, b) = make(&mut j, 500, boot);
        assert_eq!(j.tx(|t| t.consume_at(b, 1, at)).unwrap(), Consumed::Expired);
        // A consumed one fenced since: refused from now on.
        let (a, b) = make(&mut j, 5_000, boot);
        assert_eq!(j.tx(|t| t.consume_at(b, 1, at)).unwrap(), Consumed::Now);
        j.tx(|t| t.fence(c, a)).unwrap();
        assert_eq!(j.tx(|t| t.consume_at(b, 1, at)).unwrap(), Consumed::Fenced);
        assert!(j.read(|t| t.launch(b, 1)).unwrap().unwrap().fenced, "the launch shows its fence");
    }

    /// A second registrant is refused; the same wrapper again isn't.
    #[test]
    fn a_second_registrant_is_refused() {
        let dir = temp_dir("register");
        let (mut j, _) = Journal::open(&dir.0).unwrap();
        let (c, b) = (control(), BindingId(random_id()));
        j.tx(|t| t.put_launch(c, attempt(), b, 1, 1, CorrelationId(random_id()), None)).unwrap();
        let reg = |block: &str, pid| WrapperRegistration { block: block.into(), pid, at: "x".into() };
        assert!(j.tx(|t| t.set_registered(b, 1, &reg("block:91", 7))).unwrap());
        assert!(j.tx(|t| t.set_registered(b, 1, &reg("block:91", 7))).unwrap(), "the same wrapper");
        assert!(!j.tx(|t| t.set_registered(b, 1, &reg("block:91", 8))).unwrap(), "another pid");
        assert!(!j.tx(|t| t.set_registered(b, 1, &reg("block:92", 7))).unwrap(), "another pane");
    }

    /// The launch's unique pane: one live launch per block.
    #[test]
    fn one_live_launch_per_pane() {
        let dir = temp_dir("pane");
        let (mut j, _) = Journal::open(&dir.0).unwrap();
        let c = control();
        let created = CreateOutcome::Created { session: "session:wh".into(), window: None, block: "block:91".into() };
        let (b1, b2) = (BindingId(random_id()), BindingId(random_id()));
        j.tx(|t| t.put_launch(c, attempt(), b1, 1, 1, CorrelationId(random_id()), None)).unwrap();
        j.tx(|t| t.put_launch(c, attempt(), b2, 1, 1, CorrelationId(random_id()), None)).unwrap();
        j.tx(|t| t.set_create(b1, 1, &created)).unwrap();
        assert!(j.tx(|t| t.set_create(b2, 1, &created)).is_err(), "a second live launch can't name the pane");
        j.tx(|t| t.void_launch(b1, 1, ReasonCode::WrapperGone)).unwrap();
        j.tx(|t| t.set_create(b2, 1, &created)).unwrap();
        let l = j.read(|t| t.launch_by_correlation(t.launch(b2, 1)?.unwrap().correlation)).unwrap().unwrap();
        assert_eq!(l.block(), Some("block:91"));
    }
}
