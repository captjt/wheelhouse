//! Remote bindings on the control plane.
//!
//! A binding on a remote worker never enters `core.agents.by_block`: its
//! pane is on another Mac, and its block ID means nothing in this hub's
//! mirror. What the control plane knows of it is here instead, keyed by
//! binding:
//!
//! - [`Agent`]: who the remote agent is, from the run, the binding and its
//!   worker (its docket, app, pane and address). Read from the store, so it
//!   holds across a restart.
//! - [`Bindings`]: what its worker's events said lately (the agent's
//!   session, working or between turns, its last turn), for the web's and
//!   the CLI's run views. In memory, per boot.
//! - [`hook`]: a remote `Hook` event, applied in the exchange's commit. It
//!   writes the entries `agents::hook` would for a local pane: the claim
//!   with the agent's session, a prompt's note, a turn.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use super::store as cs;
use crate::execution::ids::{AttemptRef, BindingId, RunId, WorkerId};
use crate::execution::state::AttemptPhase;
use crate::execution::wire::{AttemptSubagents, Coverage, Inventory, PromptSeen};
use crate::hub::{Signer, Who};
use crate::store::Tx;

/// A remote agent, as the control plane knows it.
#[derive(Clone, Debug)]
pub struct Agent {
    pub binding: BindingId,
    pub generation: u32,
    pub attempt: AttemptRef,
    pub run: RunId,
    pub docket: String,
    /// `claude-code`, `codex`, … (the run's spec).
    pub app: String,
    pub worker: WorkerId,
    /// The worker's label (`mbp`).
    pub worker_label: String,
    /// The pane on the worker's Rex, as its worker named it.
    pub block: String,
    pub pane: String,
    /// Display label (`role.label` if set, else `pane`).
    pub label: String,
    /// When the attempt started (RFC 3339).
    pub began_at: String,
    /// The agent's own session, from its first `SessionStart`.
    pub session: Option<String>,
    pub phase: AttemptPhase,
    /// The run's prompt, if it was started with one.
    pub prompt: Option<String>,
}

/// What a message to or from a remote agent names as its pane: its
/// binding, never its block, which another Mac's Rex may also use. This
/// hub's own delivery never finds such a pane in its mirror, so nothing it
/// types can reach a local pane by mistake; a binding's delivery
/// reads the binding back with [`binding_of_key`].
pub fn message_key(binding: BindingId) -> String {
    format!("binding:{}", binding.hex())
}

/// The binding a message key names, if it's one ([`message_key`]).
pub fn binding_of_key(key: &str) -> Option<BindingId> {
    key.strip_prefix("binding:").and_then(|h| BindingId::parse(h).ok())
}

impl Agent {
    /// Its address in messages: the worker, then its pane (`mbp/S-61`).
    pub fn addr(&self) -> String {
        format!("{}/{}", self.worker_label, self.pane)
    }

    /// The actor its own words go on the record as: the agent, in its pane.
    pub fn who(&self) -> Who {
        Who::Agent { app: self.app.clone(), block: self.block.clone(), session: self.session.clone() }
    }

    /// Who it is to `crate::messages`.
    pub fn caller(&self) -> crate::messages::Caller {
        crate::messages::Caller { addr: self.addr(), block: Some(message_key(self.binding)), session: None, who: self.who() }
    }

    /// Whether its attempt is still one a token may act for.
    pub fn live(&self) -> bool {
        !matches!(self.phase, AttemptPhase::Ended)
    }
}

/// Look up an active adopted hand-opened pane (`exec_adopted_panes`) as a remote [`Agent`].
pub fn adopted_agent(c: &Connection, binding: BindingId) -> Result<Option<Agent>> {
    type Row = (String, String, u32, String, String, String, String, String);
    let row: Option<Row> = c
        .query_row(
            "SELECT a.worker_id, a.block, a.generation, a.docket, a.app, a.label, a.created_at, w.label
             FROM exec_adopted_panes a
             JOIN exec_workers w ON w.worker_id = a.worker_id
             WHERE a.binding_id = ?1 AND a.ended_at IS NULL AND w.state IN ('active', 'draining')",
            [binding.hex()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)),
        )
        .optional()?;
    let Some((worker_s, block, generation, docket, app, pane_label, created_at, worker_label)) = row else { return Ok(None) };
    let Ok(worker) = WorkerId::parse(&worker_s) else { return Ok(None) };
    let run = RunId(binding.0);
    let pane = if pane_label.is_empty() { docket.clone() } else { pane_label };
    Ok(Some(Agent {
        binding,
        generation,
        attempt: AttemptRef { run, n: 0 },
        run,
        docket,
        app,
        worker,
        worker_label,
        block,
        label: pane.clone(),
        pane,
        began_at: created_at,
        session: None,
        phase: AttemptPhase::Running,
        prompt: None,
    }))
}

/// The remote agent a binding holds, if it's a remote worker's (never the
/// embedded one's: that pane is the tracker's). Checks both managed bindings
/// (`exec_bindings`) and active adopted panes (`exec_adopted_panes`).
pub fn agent(c: &Connection, binding: BindingId) -> Result<Option<Agent>> {
    let Some(b) = cs::binding(c, binding)? else { return adopted_agent(c, binding) };
    if cs::embedded_worker(c)? == Some(b.worker_id) {
        return Ok(None);
    }
    let (Some(run), Some(a), Some(w)) = (cs::run(c, b.run_id)?, cs::attempt(c, b.attempt_ref())?, cs::worker(c, b.worker_id)?) else { return Ok(None) };
    let spec = run.spec()?;
    let pane = if b.label.is_empty() { run.docket.clone() } else { b.label.clone() };
    let label = spec.role.label.clone().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| pane.clone());
    Ok(Some(Agent {
        binding,
        generation: b.generation,
        attempt: b.attempt_ref(),
        run: run.run_id,
        docket: run.docket.clone(),
        app: cs::word(&spec.agent.app),
        worker: b.worker_id,
        worker_label: w.label,
        block: b.block.clone().unwrap_or_default(),
        pane,
        label,
        began_at: a.created_at,
        session: b.agent_session.clone(),
        phase: a.phase,
        prompt: spec.prompt.map(|p| p.text).filter(|p| !p.trim().is_empty()),
    }))
}

/// The remote agent an attempt's binding holds now.
pub fn agent_of(c: &Connection, a: AttemptRef) -> Result<Option<Agent>> {
    match cs::binding_of(c, a)? {
        Some(b) => agent(c, b.binding_id),
        None => Ok(None),
    }
}

/// The app id (`claude-code`, `codex`, `agy`, `pi`) for any binding, live or ended.
pub fn binding_app(c: &Connection, binding: BindingId) -> Result<Option<String>> {
    let Some(b) = cs::binding(c, binding)? else { return Ok(None) };
    let Some(run) = cs::run(c, b.run_id)? else { return Ok(None) };
    let spec = run.spec()?;
    Ok(Some(cs::word(&spec.agent.app)))
}

/// Active Fleet v2 remote binding projected for `/api/state` and docket views.
#[derive(Clone, Debug)]
pub struct ActiveRemote {
    pub docket: String,
    pub block: String,
    pub app: String,
    pub role: Option<String>,
    pub state: String,
    pub since: Option<String>,
    pub msg: Option<String>,
    pub kind: Option<String>,
    pub record: Option<String>,
    pub updated_at: Option<String>,
    pub host: String,
    pub worker: String,
    pub binding: BindingId,
    pub run: RunId,
    pub alias: String,
    pub generation: u32,
    pub unreachable: bool,
    pub blocked_by: Option<Value>,
    pub prompt: Option<PromptSeen>,
    pub prompt_digest: Option<String>,
    pub short: bool,
    pub plain: bool,
    pub last_turn: Option<String>,
    pub turn_at: Option<String>,
    pub terminal_interactive: bool,
    /// Underlying attempt phase (`"suspended"` / `"waking"` when set), surfaced
    /// alongside prompt state so clients know when a blocked sandbox is asleep or waking.
    pub attempt_phase: Option<String>,
}

impl ActiveRemote {
    /// Priority for picking the lead remote agent on a docket:
    /// `blocked` > `error` > `working` > `idle` > other.
    pub fn lead_rank(&self) -> u8 {
        match self.state.as_str() {
            "blocked" => 0,
            "error" => 1,
            "working" => 2,
            "idle" => 3,
            _ => 4,
        }
    }

    /// JSON shape for `/api/state`'s top-level unified `agents` array.
    pub fn state_agent_json(&self, title: Option<&str>) -> Value {
        let mut v = json!({
            "docket": self.docket,
            "title": title,
            "block": self.block,
            "app": self.app,
            "role": self.role,
            "state": self.state,
            "since": self.since,
            "msg": self.msg,
            "kind": self.kind,
            "record": self.record,
            "updated_at": self.updated_at,
            "host": self.host,
            "worker": self.worker,
            "binding": self.binding.hex(),
            "run": self.run.hex(),
            "alias": self.alias,
            "generation": self.generation,
            "remote": true,
            "unreachable": self.unreachable,
            "blocked_by": self.blocked_by,
            "prompt_digest": self.prompt_digest,
            "short": self.short,
            "plain": self.plain,
            "terminal_interactive": self.terminal_interactive,
            "attempt_phase": self.attempt_phase,
        });
        if let Some(opts) = self.prompt.as_ref().filter(|p| !p.options.is_empty()).map(|p| &p.options) {
            v["options"] = json!(opts);
        }
        v
    }

    /// JSON shape for docket `remote_agents` and `remote_live`.
    pub fn docket_json(&self) -> Value {
        json!({
            "docket": self.docket,
            "block": self.block,
            "app": self.app,
            "role": self.role,
            "state": self.state,
            "state_since": self.since,
            "since": self.since,
            "msg": self.msg,
            "worker": self.worker,
            "host": self.host,
            "binding": self.binding.hex(),
            "run": self.run.hex(),
            "alias": self.alias,
            "generation": self.generation,
            "remote": true,
            "unreachable": self.unreachable,
            "terminal_interactive": self.terminal_interactive,
            "prompt": self.prompt,
            "prompt_digest": self.prompt_digest,
            "blocked_by": self.blocked_by,
            "last_turn": self.last_turn,
            "turn_at": self.turn_at,
            "attempt_phase": self.attempt_phase,
        })
    }
}

/// Every active Fleet v2 remote binding across non-ended remote attempts on
/// active/draining workers (excluding the embedded worker).
pub fn active_remotes(c: &Connection, live: &Bindings) -> Result<Vec<ActiveRemote>> {
    let embedded = cs::embedded_worker(c)?.map(|w| w.hex());
    let mut st = c.prepare(
        "SELECT b.binding_id, b.run_id, b.generation, b.block, b.created_at,
                r.docket, r.ordinal, r.spec,
                w.worker_id, w.label, w.obs_quality,
                a.phase, a.obs_at
         FROM exec_bindings b
         JOIN exec_attempts a ON a.run_id = b.run_id AND a.n = b.n
         JOIN exec_runs r ON r.run_id = b.run_id
         JOIN exec_workers w ON w.worker_id = b.worker_id
         WHERE a.phase <> 'ended'
           AND a.kind = 'remote'
           AND b.state <> 'released'
           AND w.state IN ('active', 'draining')
         ORDER BY b.created_at",
    )?;
    #[allow(clippy::type_complexity)]
    type Row = (String, String, u32, Option<String>, String, String, u32, String, String, String, String, String, Option<String>);
    let rows: Vec<Row> = st
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?, r.get(12)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    let mut terminal_v1_cache: HashMap<String, bool> = HashMap::new();
    let mut has_terminal_v1 = |worker_s: &str| -> bool {
        *terminal_v1_cache.entry(worker_s.to_string()).or_insert_with(|| {
            WorkerId::parse(worker_s)
                .ok()
                .and_then(|w| cs::principal_features(c, &cs::worker_principal(w)).ok())
                .is_some_and(|f| f.contains(crate::execution::wire::TERMINAL_FEATURE))
        })
    };
    for (bid_s, run_s, generation, block, created_at, docket, ordinal, spec_s, worker_s, worker_label, obs_quality, phase_s, obs_at) in rows {
        if embedded.as_deref() == Some(worker_s.as_str()) {
            continue;
        }
        let (Ok(binding), Ok(run)) = (BindingId::parse(&bid_s), RunId::parse(&run_s)) else { continue };
        let Ok(spec) = serde_json::from_str::<crate::execution::spec::RunSpec>(&spec_s) else { continue };
        let app = cs::word(&spec.agent.app);
        let role = match spec.role.label {
            Some(l) if !l.is_empty() => Some(l),
            _ => match spec.role.kind {
                crate::execution::spec::RoleKind::Agent => None,
                k => Some(cs::word(&k)),
            },
        };
        let view = live.get(binding);
        let prompt = view.as_ref().and_then(|v| v.prompt.clone());
        let phase = cs::parse::<crate::execution::state::AttemptPhase>(&phase_s).ok();
        let state = if prompt.is_some() {
            "blocked".to_string()
        } else if phase == Some(crate::execution::state::AttemptPhase::Waking) {
            "waking".to_string()
        } else if phase == Some(crate::execution::state::AttemptPhase::Suspended) {
            "suspended".to_string()
        } else {
            view.as_ref().and_then(|v| v.state.clone()).unwrap_or_else(|| "running".into())
        };
        let attempt_phase = matches!(phase, Some(crate::execution::state::AttemptPhase::Suspended | crate::execution::state::AttemptPhase::Waking)).then(|| phase_s.clone());
        let since = if matches!(phase, Some(crate::execution::state::AttemptPhase::Suspended | crate::execution::state::AttemptPhase::Waking)) && prompt.is_none() {
            obs_at.or_else(|| view.as_ref().and_then(|v| v.state_since.clone())).or(Some(created_at))
        } else {
            view.as_ref()
                .and_then(|v| v.state_since.clone())
                .or_else(|| prompt.as_ref().map(|p| p.updated_at.clone()))
                .or_else(|| view.as_ref().and_then(|v| v.hook_at.clone()))
                .or(Some(created_at))
        };
        let msg =
            prompt.as_ref().and_then(|p| p.words.clone().or_else(|| (!p.record.is_empty()).then(|| p.record.clone()))).or_else(|| view.as_ref().and_then(|v| v.last_turn.clone()));
        let kind = prompt.as_ref().map(|p| p.kind.clone());
        let record = prompt.as_ref().map(|p| p.record.clone());
        let updated_at = prompt.as_ref().map(|p| p.updated_at.clone());
        let prompt_digest = prompt.as_ref().map(|p| p.digest.as_str().to_string());
        let short = prompt.as_ref().is_some_and(|p| p.words.as_deref().is_some_and(|w| w.lines().count() <= 4));
        let plain = prompt.as_ref().is_some_and(|p| p.words.is_some());
        let blocked_by = super::bindings::blocking(c, binding, generation)?.map(|(delivery, st)| json!({ "delivery": delivery, "state": st }));
        let unreachable = obs_quality == "unreachable";
        let terminal_interactive = !unreachable && has_terminal_v1(&worker_s);
        out.push(ActiveRemote {
            alias: format!("{docket}/r{ordinal}"),
            docket,
            block: block.unwrap_or_default(),
            app,
            role,
            state,
            since,
            msg,
            kind,
            record,
            updated_at,
            host: format!("worker:{worker_label}"),
            worker: worker_label,
            binding,
            run,
            generation,
            unreachable,
            blocked_by,
            prompt,
            prompt_digest,
            short,
            plain,
            last_turn: view.as_ref().and_then(|v| v.last_turn.clone()),
            turn_at: view.as_ref().and_then(|v| v.turn_at.clone()),
            terminal_interactive,
            attempt_phase,
        });
    }
    // Also project active adopted hand-opened remote panes (`unmanaged.v1`).
    type AdoptedRow = (String, u32, String, String, String, String, String, String, String);
    let mut ast = c.prepare(
        "SELECT a.binding_id, a.generation, a.block, a.created_at, a.docket, a.app, a.worker_id, w.label, w.obs_quality
         FROM exec_adopted_panes a
         JOIN exec_workers w ON w.worker_id = a.worker_id
         WHERE a.ended_at IS NULL
           AND w.state IN ('active', 'draining')
         ORDER BY a.created_at",
    )?;
    let adopted_rows: Vec<AdoptedRow> =
        ast.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?)))?.collect::<rusqlite::Result<_>>()?;
    for (bid_s, generation, block, created_at, docket, app, worker_s, worker_label, obs_quality) in adopted_rows {
        if embedded.as_deref() == Some(worker_s.as_str()) {
            continue;
        }
        let Ok(binding) = BindingId::parse(&bid_s) else { continue };
        let run = RunId(binding.0);
        let view = live.get(binding);
        let prompt = view.as_ref().and_then(|v| v.prompt.clone());
        let state = if prompt.is_some() { "blocked".to_string() } else { view.as_ref().and_then(|v| v.state.clone()).unwrap_or_else(|| "running".into()) };
        let since = view
            .as_ref()
            .and_then(|v| v.state_since.clone())
            .or_else(|| prompt.as_ref().map(|p| p.updated_at.clone()))
            .or_else(|| view.as_ref().and_then(|v| v.hook_at.clone()))
            .or(Some(created_at));
        let msg =
            prompt.as_ref().and_then(|p| p.words.clone().or_else(|| (!p.record.is_empty()).then(|| p.record.clone()))).or_else(|| view.as_ref().and_then(|v| v.last_turn.clone()));
        let kind = prompt.as_ref().map(|p| p.kind.clone());
        let record = prompt.as_ref().map(|p| p.record.clone());
        let updated_at = prompt.as_ref().map(|p| p.updated_at.clone());
        let prompt_digest = prompt.as_ref().map(|p| p.digest.as_str().to_string());
        let short = prompt.as_ref().is_some_and(|p| p.words.as_deref().is_some_and(|w| w.lines().count() <= 4));
        let plain = prompt.as_ref().is_some_and(|p| p.words.is_some());
        let blocked_by = super::bindings::blocking(c, binding, generation)?.map(|(delivery, st)| json!({ "delivery": delivery, "state": st }));
        let unreachable = obs_quality == "unreachable";
        let terminal_interactive = !unreachable && has_terminal_v1(&worker_s);
        out.push(ActiveRemote {
            alias: format!("{docket}/adopted"),
            docket,
            block,
            app,
            role: None,
            state,
            since,
            msg,
            kind,
            record,
            updated_at,
            host: format!("worker:{worker_label}"),
            worker: worker_label,
            binding,
            run,
            generation,
            unreachable,
            blocked_by,
            prompt,
            prompt_digest,
            short,
            plain,
            last_turn: view.as_ref().and_then(|v| v.last_turn.clone()),
            turn_at: view.as_ref().and_then(|v| v.turn_at.clone()),
            terminal_interactive,
            attempt_phase: None,
        });
    }
    Ok(out)
}

// ---- what the worker's events said lately --------------------------------------------

/// One remote binding as its worker's events left it.
#[derive(Clone, Debug, Default, Serialize)]
pub struct View {
    pub docket: String,
    pub block: String,
    pub worker: String,
    /// The agent's own session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// `working` from a prompt to its turn's end, then `idle`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// When `state` last transitioned to its current value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_since: Option<String>,
    /// The last turn's summary, and when it ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_turn: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hook_at: Option<String>,
    /// The permission prompt waiting in the pane now, from the worker's inventory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<PromptSeen>,
    /// The worker that holds this binding (for clearing on revoke or complete inventory).
    #[serde(skip)]
    worker_id: Option<WorkerId>,
    /// The run's prompt, until the agent's first prompt hook reports it:
    /// already noted on the record by A11, so not noted twice.
    #[serde(skip)]
    pending_prompt: Option<String>,
    /// Normalized agent app (`claude`, `codex`, `agy`, `pi`).
    #[serde(skip)]
    pub app: Option<String>,
    /// Display label for subagent merging (`role` or pane name).
    #[serde(skip)]
    pub label: Option<String>,
    /// Review round, when known.
    #[serde(skip)]
    pub round: Option<i64>,
    /// Attempt start time (RFC 3339).
    #[serde(skip)]
    pub began_at: Option<String>,
    /// Live attempt reference for matching `Inventory.subagents`.
    #[serde(skip)]
    pub attempt: Option<AttemptRef>,
    /// Latest live subagent snapshot reported by the remote worker (`subagents.v1`).
    #[serde(skip)]
    pub subagents: Option<AttemptSubagents>,
    /// Last emitted `"needs"` signature `(what, updated_at, prompt_digest)` so
    /// steady-state inventory polls never spam duplicate notifications.
    #[serde(skip)]
    last_needs: Option<(String, Option<String>, Option<crate::execution::ids::Digest>)>,
}

/// Live remote-worker subagents for one active agent on a docket, fed into `subagents::merge`.
#[derive(Clone, Debug, PartialEq)]
pub struct RemoteAgentSubagents {
    pub app: String,
    pub label: String,
    pub round: Option<i64>,
    pub session: Option<String>,
    pub cwd: Option<String>,
    pub worker: String,
    pub began_at: Option<String>,
    pub tracking: Option<String>,
    pub tracking_note: Option<String>,
    pub subagents: Vec<Value>,
}

impl View {
    /// `GET /api/v1/runs/{run}` and change-feed `run:<id>`'s `live` object.
    pub fn live_json(&self, seen: Value) -> Value {
        json!({ "state": self.state, "state_since": self.state_since, "prompt": self.prompt, "seen": seen })
    }
}

const PROMPT_RECORD_MAX: usize = 256;
const PROMPT_TIME_MAX: usize = 64;
const PROMPT_WORDS_MAX: usize = 4096;

/// Verify a worker-reported permission prompt before the hub ever displays
/// it: plain characters only, bounded lengths, permission kind, and exact
/// digest match (`approve::prompt_digest`) over `(record, updated_at, words)`.
fn valid_prompt(mut p: PromptSeen) -> Option<PromptSeen> {
    if p.kind != "permission" {
        return None;
    }
    if p.record.len() > PROMPT_RECORD_MAX || p.updated_at.is_empty() || p.updated_at.len() > PROMPT_TIME_MAX {
        return None;
    }
    if !crate::approve::plain(Some(&p.record)) || !crate::approve::plain(Some(&p.updated_at)) {
        return None;
    }
    if let Some(w) = &p.words
        && (w.len() > PROMPT_WORDS_MAX || !crate::approve::plain(Some(w)))
    {
        return None;
    }
    let wordless = crate::approve::wordless(p.words.as_deref());
    if wordless {
        p.words = None;
    }
    let words_hash = p.words.as_deref().map(crate::approve::prompt_sha256);
    if words_hash.is_none() && p.record.is_empty() {
        return None;
    }
    let expected = crate::approve::prompt_digest(&p.record, &p.updated_at, words_hash.as_deref());
    if p.digest != expected {
        return None;
    }
    if !crate::approve::valid_prompt_options(&p.options) {
        return None;
    }
    Some(p)
}

/// A remote binding that newly needs the owner (permission prompt arrived or
/// changed, or pane entered `blocked` / `error`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NeedsEvent {
    pub docket: String,
    pub binding: BindingId,
    pub worker: String,
    pub what: String,
    pub updated_at: Option<String>,
}

impl NeedsEvent {
    /// Event broadcast on `Core::events` (`{"type": "needs", ...}`).
    pub fn to_json(&self) -> Value {
        json!({
            "type": "needs",
            "docket": self.docket,
            "binding": self.binding.hex(),
            "worker": self.worker,
            "what": self.what,
            "updated_at": self.updated_at,
        })
    }
}

/// A remote agent turn written to the record, broadcast on `Core::events`
/// (`{"type": "turn", ...}`) after the commit succeeds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnEvent {
    pub docket: String,
    pub binding: BindingId,
    pub block: String,
    pub worker: String,
    pub app: String,
    pub text: String,
}

impl TurnEvent {
    /// Event broadcast on `Core::events` (`{"type": "turn", ...}`).
    pub fn to_json(&self) -> Value {
        json!({
            "type": "turn",
            "docket": self.docket,
            "binding": self.binding.hex(),
            "block": self.block,
            "worker": self.worker,
            "app": self.app,
            "text": self.text,
        })
    }
}

/// Result of [`hook`]: any record entry written plus any committed turn to broadcast.
#[derive(Clone, Debug, Default)]
pub struct HookOutcome {
    pub entry: Option<String>,
    pub turn: Option<TurnEvent>,
}

/// What changed when a worker's inventory updated [`Bindings`].
#[derive(Clone, Debug, Default)]
pub struct InventoryLive {
    /// Dockets whose waiting permission prompt (or blocked/error state) appeared, changed or cleared.
    pub prompt_dockets: Vec<String>,
    /// Dockets whose live state changed (for a docket-scoped `live` event).
    pub state_dockets: Vec<String>,
    /// Newly arrived or changed waiting prompts / errors on remote bindings (deduplicated).
    pub needs: Vec<NeedsEvent>,
}

/// `control::live::Bindings`: one [`View`] per remote binding, for this
/// boot. Its lock is a leaf.
#[derive(Clone, Default)]
pub struct Bindings(Arc<Mutex<HashMap<BindingId, View>>>);

impl Bindings {
    fn with<R>(&self, f: impl FnOnce(&mut HashMap<BindingId, View>) -> R) -> R {
        f(&mut self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// One binding's view, if its worker said anything this boot.
    pub fn get(&self, b: BindingId) -> Option<View> {
        self.with(|m| m.get(&b).cloned())
    }

    /// Every view, by binding.
    pub fn all(&self) -> Vec<(BindingId, View)> {
        self.with(|m| m.iter().map(|(k, v)| (*k, v.clone())).collect())
    }

    /// Forget a binding that ended.
    pub fn forget(&self, b: BindingId) {
        self.with(|m| m.remove(&b));
    }

    /// Live remote-worker subagents currently cached for `docket`.
    pub fn subagents_for_docket(&self, docket: &str) -> Vec<RemoteAgentSubagents> {
        self.with(|m| {
            m.values()
                .filter(|v| v.docket == docket)
                .filter_map(|v| {
                    let s = v.subagents.as_ref()?;
                    let app = crate::subagents::normalize_app(&s.app).or_else(|| v.app.as_deref().and_then(crate::subagents::normalize_app))?.to_string();
                    let label = v.label.clone().filter(|l| !l.trim().is_empty()).unwrap_or_else(|| app.clone());
                    let session = s.session.clone().or_else(|| v.session.clone()).filter(|x| !x.is_empty());
                    Some(RemoteAgentSubagents {
                        app,
                        label,
                        round: v.round,
                        session,
                        cwd: s.cwd.clone(),
                        worker: v.worker.clone(),
                        began_at: v.began_at.clone(),
                        tracking: s.tracking.clone(),
                        tracking_note: s.tracking_note.clone(),
                        subagents: s.subagents.clone(),
                    })
                })
                .collect()
        })
    }

    /// Merge newly admitted durable subagent summaries into the binding's live
    /// view right away so open docket pages see them before the next inventory.
    pub fn note_admitted_subagents(&self, a: &Agent, app: &str, session: &str, cwd: Option<&str>, admitted: &[Value]) {
        if admitted.is_empty() {
            return;
        }
        self.update(a, |v| {
            if v.session.is_none() && !session.is_empty() {
                v.session = Some(session.to_string());
            }
            let entry = v.subagents.get_or_insert_with(|| AttemptSubagents {
                attempt: a.attempt,
                app: app.to_string(),
                session: Some(session.to_string()),
                cwd: cwd.map(str::to_string),
                tracking: None,
                tracking_note: None,
                subagents: Vec::new(),
            });
            if entry.session.is_none() && !session.is_empty() {
                entry.session = Some(session.to_string());
            }
            if entry.cwd.is_none() && cwd.is_some() {
                entry.cwd = cwd.map(str::to_string);
            }
            for item in admitted {
                let id = item["id"].as_str().unwrap_or("");
                if !id.is_empty()
                    && let Some(pos) = entry.subagents.iter().position(|x| x["id"].as_str() == Some(id))
                {
                    entry.subagents[pos] = item.clone();
                } else {
                    entry.subagents.push(item.clone());
                }
            }
            if !entry.subagents.is_empty() {
                entry.tracking = None;
                entry.tracking_note = None;
            }
        });
    }

    /// Test helper: override `state_since` on an existing view to simulate age.
    #[cfg(test)]
    pub fn set_state_since(&self, b: BindingId, at: Option<String>) {
        self.with(|m| {
            if let Some(v) = m.get_mut(&b) {
                v.state_since = at;
            }
        });
    }

    /// Clear waiting prompts and live subagent caches for every binding held by
    /// `worker` (e.g. on revoke), returning the dockets whose live view changed.
    pub fn clear_worker(&self, worker: WorkerId) -> Vec<String> {
        let mut dockets = Vec::new();
        self.with(|m| {
            for v in m.values_mut() {
                if v.worker_id == Some(worker) {
                    let had_prompt = v.prompt.take().is_some();
                    let cleared_subs = v.subagents.take().is_some();
                    let was_needing = matches!(v.state.as_deref(), Some("blocked" | "error"));
                    if had_prompt || cleared_subs || was_needing {
                        if was_needing {
                            v.state = None;
                            v.state_since = None;
                        }
                        v.last_needs = None;
                        if !dockets.contains(&v.docket) {
                            dockets.push(v.docket.clone());
                        }
                    }
                }
            }
        });
        dockets
    }

    /// Project a single remote binding's live state and optional waiting
    /// permission prompt immediately (used when auto-adopting an unmanaged pane
    /// so notifications & Inbox fire before the worker's next round-trip).
    pub fn project_pane(&self, a: &Agent, state: Option<String>, prompt: Option<PromptSeen>) -> InventoryLive {
        let mut out = InventoryLive::default();
        let prompt = if crate::approve::answers(&a.app) { prompt.and_then(valid_prompt) } else { None };
        let now = crate::time::now_ms();
        self.with(|m| {
            let v = m.entry(a.binding).or_insert_with(|| View {
                docket: a.docket.clone(),
                block: a.block.clone(),
                worker: a.worker_label.clone(),
                worker_id: Some(a.worker),
                session: a.session.clone(),
                pending_prompt: None,
                app: crate::subagents::normalize_app(&a.app).map(str::to_string),
                label: Some(a.label.clone()),
                round: None,
                began_at: Some(a.began_at.clone()),
                attempt: Some(a.attempt),
                ..View::default()
            });
            v.docket = a.docket.clone();
            v.block = a.block.clone();
            v.worker_id = Some(a.worker);
            v.worker = a.worker_label.clone();
            v.app = crate::subagents::normalize_app(&a.app).map(str::to_string);
            v.label = Some(a.label.clone());
            v.began_at = Some(a.began_at.clone());
            v.attempt = Some(a.attempt);
            let old_prompt = v.prompt.clone();
            let old_state = v.state.clone();
            v.prompt = prompt;
            if let Some(st) = state {
                v.state = Some(st);
            } else if v.state.as_deref() == Some("blocked") && v.prompt.is_none() {
                v.state = None;
            }
            if v.state != old_state {
                v.state_since = v.state.as_ref().map(|_| now.clone());
            }
            let was_needing = matches!(old_state.as_deref(), Some("blocked" | "error"));
            let now_needing = matches!(v.state.as_deref(), Some("blocked" | "error"));
            if (v.prompt != old_prompt || was_needing != now_needing) && !out.prompt_dockets.contains(&a.docket) {
                out.prompt_dockets.push(a.docket.clone());
            }
            if v.state != old_state && !out.state_dockets.contains(&a.docket) {
                out.state_dockets.push(a.docket.clone());
            }
            let needs_now = if let Some(p) = &v.prompt {
                Some(("blocked".to_string(), Some(p.updated_at.clone()), Some(p.digest.clone())))
            } else if now_needing {
                let what = v.state.clone().unwrap_or_else(|| "blocked".into());
                Some((what, v.state_since.clone(), None))
            } else {
                None
            };
            if let Some(key) = needs_now {
                if v.last_needs.as_ref() != Some(&key) {
                    out.needs.push(NeedsEvent { docket: a.docket.clone(), binding: a.binding, worker: a.worker_label.clone(), what: key.0.clone(), updated_at: key.1.clone() });
                    v.last_needs = Some(key);
                }
            } else {
                v.last_needs = None;
            }
        });
        out
    }

    /// Update views from `worker`'s inventory (`PaneSeen.state`, `PaneSeen.prompt`,
    /// and `Inventory.subagents`), returning the dockets whose live state or prompt changed.
    pub fn apply_inventory(&self, c: &Connection, worker: WorkerId, inv: &Inventory) -> Result<InventoryLive> {
        use std::collections::HashSet;
        let mut out = InventoryLive::default();
        let mut seen = HashSet::new();
        let mut updates = Vec::new();
        for rt in &inv.runtimes {
            for p in &rt.panes {
                let Some((bid, _gen)) = p.binding else { continue };
                seen.insert(bid);
                let Some(a) = agent(c, bid)? else { continue };
                if a.worker != worker || !a.live() {
                    continue;
                }
                let prompt = if crate::approve::answers(&a.app) { p.prompt.clone().and_then(valid_prompt) } else { None };
                updates.push((a, p.state.clone(), prompt));
            }
        }
        let mut sub_updates: Vec<(Agent, AttemptSubagents)> = Vec::new();
        let mut sub_bindings: HashSet<BindingId> = HashSet::new();
        for s in &inv.subagents {
            let Some(a) = agent_of(c, s.attempt)? else { continue };
            if a.worker != worker || !a.live() {
                continue;
            }
            sub_bindings.insert(a.binding);
            sub_updates.push((a, s.clone()));
        }
        let subagents_feature = cs::principal_features(c, &cs::worker_principal(worker)).is_ok_and(|f| f.contains("subagents.v1"));
        let complete = !inv.runtimes.is_empty() && inv.runtimes.iter().all(|rt| matches!(rt.coverage, Coverage::Complete));
        let now = crate::time::now_ms();
        self.with(|m| {
            let init_view = |a: &Agent| View {
                docket: a.docket.clone(),
                block: a.block.clone(),
                worker: a.worker_label.clone(),
                worker_id: Some(a.worker),
                session: a.session.clone(),
                pending_prompt: if a.session.is_none() { a.prompt.clone() } else { None },
                app: crate::subagents::normalize_app(&a.app).map(str::to_string),
                label: Some(a.label.clone()),
                round: None,
                began_at: Some(a.began_at.clone()),
                attempt: Some(a.attempt),
                ..View::default()
            };
            for (a, state, prompt) in updates {
                let v = m.entry(a.binding).or_insert_with(|| init_view(&a));
                v.worker_id = Some(a.worker);
                v.worker = a.worker_label.clone();
                v.app = crate::subagents::normalize_app(&a.app).map(str::to_string);
                v.label = Some(a.label.clone());
                v.began_at = Some(a.began_at.clone());
                v.attempt = Some(a.attempt);
                let old_prompt = v.prompt.clone();
                let old_state = v.state.clone();
                v.prompt = prompt;
                if let Some(st) = state {
                    v.state = Some(st);
                } else if v.state.as_deref() == Some("blocked") && v.prompt.is_none() {
                    v.state = None;
                }
                if v.state != old_state {
                    v.state_since = v.state.as_ref().map(|_| now.clone());
                }
                let was_needing = matches!(old_state.as_deref(), Some("blocked" | "error"));
                let now_needing = matches!(v.state.as_deref(), Some("blocked" | "error"));
                if (v.prompt != old_prompt || was_needing != now_needing) && !out.prompt_dockets.contains(&a.docket) {
                    out.prompt_dockets.push(a.docket.clone());
                }
                if v.state != old_state && !out.state_dockets.contains(&a.docket) {
                    out.state_dockets.push(a.docket.clone());
                }
                let needs_now = if let Some(p) = &v.prompt {
                    Some(("blocked".to_string(), Some(p.updated_at.clone()), Some(p.digest.clone())))
                } else if now_needing {
                    let what = v.state.clone().unwrap_or_else(|| "blocked".into());
                    Some((what, v.state_since.clone(), None))
                } else {
                    None
                };
                if let Some(key) = needs_now {
                    if v.last_needs.as_ref() != Some(&key) {
                        out.needs.push(NeedsEvent { docket: a.docket.clone(), binding: a.binding, worker: a.worker_label.clone(), what: key.0.clone(), updated_at: key.1.clone() });
                        v.last_needs = Some(key);
                    }
                } else {
                    v.last_needs = None;
                }
            }
            for (a, s) in sub_updates {
                let v = m.entry(a.binding).or_insert_with(|| init_view(&a));
                v.worker_id = Some(a.worker);
                v.app = crate::subagents::normalize_app(&a.app).map(str::to_string);
                v.label = Some(a.label.clone());
                v.began_at = Some(a.began_at.clone());
                v.attempt = Some(a.attempt);
                if v.session.is_none() && s.session.is_some() {
                    v.session = s.session.clone();
                }
                if v.subagents.as_ref() != Some(&s) {
                    v.subagents = Some(s);
                    if !out.state_dockets.contains(&a.docket) {
                        out.state_dockets.push(a.docket.clone());
                    }
                }
            }
            if subagents_feature {
                for (bid, v) in m.iter_mut() {
                    if v.worker_id == Some(worker) && !sub_bindings.contains(bid) && v.subagents.take().is_some() && !out.state_dockets.contains(&v.docket) {
                        out.state_dockets.push(v.docket.clone());
                    }
                }
            }
            if complete {
                for (bid, v) in m.iter_mut() {
                    if v.worker_id == Some(worker) && !seen.contains(bid) {
                        let had_prompt = v.prompt.take().is_some();
                        let had_subs = !sub_bindings.contains(bid) && v.subagents.take().is_some();
                        let was_needing = matches!(v.state.as_deref(), Some("blocked" | "error"));
                        v.last_needs = None;
                        if had_prompt || had_subs || was_needing {
                            if was_needing {
                                v.state = None;
                                v.state_since = None;
                            }
                            if !out.state_dockets.contains(&v.docket) {
                                out.state_dockets.push(v.docket.clone());
                            }
                            if (had_prompt || was_needing) && !out.prompt_dockets.contains(&v.docket) {
                                out.prompt_dockets.push(v.docket.clone());
                            }
                        }
                    }
                }
            }
        });
        Ok(out)
    }

    fn update<R>(&self, a: &Agent, f: impl FnOnce(&mut View) -> R) -> R {
        self.with(|m| {
            let v = m.entry(a.binding).or_insert_with(|| View {
                docket: a.docket.clone(),
                block: a.block.clone(),
                worker: a.worker_label.clone(),
                worker_id: Some(a.worker),
                session: a.session.clone(),
                // A fresh agent's first prompt is the run's.
                pending_prompt: if a.session.is_none() { a.prompt.clone() } else { None },
                app: crate::subagents::normalize_app(&a.app).map(str::to_string),
                label: Some(a.label.clone()),
                round: None,
                began_at: Some(a.began_at.clone()),
                attempt: Some(a.attempt),
                ..View::default()
            });
            v.worker_id = Some(a.worker);
            v.app = crate::subagents::normalize_app(&a.app).map(str::to_string);
            v.label = Some(a.label.clone());
            v.began_at = Some(a.began_at.clone());
            v.attempt = Some(a.attempt);
            v.hook_at = Some(crate::time::now_ms());
            f(v)
        })
    }
}

// ---- hooks -----------------------------------------------------------------------------

/// The most of a hook's text that's kept from one event: a prompt, or a
/// turn's last message. The worker cuts them too, to fit an event (64 KiB).
pub const HOOK_TEXT_MAX: usize = 16 * 1024;

/// A remote `Hook` event for an adopted hand-opened pane (`Stream::Principal`
/// with `data.binding`), applied in the exchange's commit.
#[allow(clippy::too_many_arguments)]
pub fn hook_adopted(
    tx: &mut Tx<'_>,
    s: &mut Signer<'_>,
    live: &Bindings,
    worker: WorkerId,
    binding: BindingId,
    event: &str,
    session: Option<&str>,
    p: &Value,
) -> Result<HookOutcome> {
    let p = if p["payload"].is_object() { &p["payload"] } else { p };
    let Some(agent) = adopted_agent(tx.conn(), binding)? else { return Ok(HookOutcome::default()) };
    if agent.worker != worker || s.writable(tx, &agent.docket).is_err() {
        return Ok(HookOutcome::default());
    }
    if crate::memory::is_subagent_hook(p) {
        return Ok(HookOutcome::default());
    }
    let session = session
        .or_else(|| p["session_id"].as_str())
        .or_else(|| p["thread_id"].as_str())
        .or_else(|| p["thread-id"].as_str())
        .or_else(|| p["conversationId"].as_str())
        .filter(|s| !s.is_empty());
    live.update(&agent, |v| {
        if let Some(sess) = session {
            v.session = Some(sess.to_string());
        }
    });
    match event {
        "UserPromptSubmit" | "PreInvocation" => {
            if crate::memory::is_reactive_wakeup(event, p) {
                live.update(&agent, |v| {
                    v.state = Some("working".into());
                    v.state_since = v.hook_at.clone();
                });
                return Ok(HookOutcome::default());
            }
            if crate::memory::skip_pre_invocation(event, p) {
                return Ok(HookOutcome::default());
            }
            let prompt = p["prompt"].as_str().or_else(|| p["lastUserInput"].as_str()).unwrap_or_default().trim();
            if prompt.is_empty() || crate::agents::from_the_harness(prompt) {
                return Ok(HookOutcome::default());
            }
            live.update(&agent, |v| {
                v.state = Some("working".into());
                v.state_since = v.hook_at.clone();
            });
            let block = agent.block.clone();
            let matched = match_delivery(tx.conn(), agent.binding, agent.generation, prompt)?;
            if matched == DeliveryMatch::AlreadyNoted {
                return Ok(HookOutcome::default());
            }
            let from = if matched == DeliveryMatch::NoteAsWheelhouse { json!("wheelhouse") } else { Value::Null };
            let entry = put(tx, s, &agent, "note", &Who::Owner, Some(prompt.to_string()), json!({ "via": "prompt", "session": session, "block": block, "from": from }))?;
            Ok(HookOutcome { entry: Some(entry), turn: None })
        }
        "Stop" => {
            if p["stop_hook_active"].as_bool() == Some(true) || p["continuationActive"].as_bool() == Some(true) {
                return Ok(HookOutcome::default());
            }
            if matches!(p["terminationReason"].as_str(), Some("USER_CANCELED" | "ERROR")) {
                return Ok(HookOutcome::default());
            }
            let msg = p["last_assistant_message"].as_str().or_else(|| p["last-assistant-message"].as_str()).map(str::to_string).filter(|m| !m.trim().is_empty());
            let summary = msg.as_deref().and_then(crate::agents::summarize);
            let at = crate::time::now_ms();
            live.update(&agent, |v| {
                v.state = Some("idle".into());
                v.state_since = Some(at.clone());
                v.turn_at = Some(at.clone());
                v.pending_prompt = None;
                if summary.is_some() {
                    v.last_turn = summary.clone();
                }
            });
            let Some(msg) = msg else { return Ok(HookOutcome::default()) };
            let text = summary.clone().unwrap_or_else(|| msg.lines().find(|l| !l.trim().is_empty()).unwrap_or("").chars().take(200).collect());
            let block = agent.block.clone();
            let entry = put(tx, s, &agent, "turn", &Who::Hub, Some(msg.clone()), json!({ "state": "done", "summary": summary, "block": block }))?;
            let turn = TurnEvent { docket: agent.docket, binding: agent.binding, block, worker: agent.worker_label, app: agent.app, text };
            Ok(HookOutcome { entry: Some(entry), turn: Some(turn) })
        }
        _ => Ok(HookOutcome::default()),
    }
}

/// A remote `Hook` event on attempt `a`'s stream, applied in the exchange's
/// commit: the entries `agents::hook` writes for a local pane, keyed by the
/// binding. `SessionStart` claims the session the first time (a later,
/// different one is the worker's to end: its `Ended` comes next);
/// `UserPromptSubmit` notes the prompt (the run's own first prompt is on the
/// record already, A11); `Stop` writes the turn. Nothing for an attempt
/// that ended, or a docket this hub can't write now. Returns the entry it
/// wrote, for `exec_events.entry`.
pub fn hook(tx: &mut Tx<'_>, s: &mut Signer<'_>, live: &Bindings, a: AttemptRef, event: &str, session: Option<&str>, p: &Value) -> Result<HookOutcome> {
    // Either shape a worker sends: the payload's fields beside `agent`
    // (`worker::local::hook_data`), or the whole payload under `payload`.
    let p = if p["payload"].is_object() { &p["payload"] } else { p };
    let Some(mut agent) = agent_of(tx.conn(), a)? else { return Ok(HookOutcome::default()) };
    if !agent.live() {
        return Ok(HookOutcome::default());
    }
    if s.writable(tx, &agent.docket).is_err() {
        return Ok(HookOutcome::default());
    }
    if crate::memory::is_subagent_hook(p) {
        return Ok(HookOutcome::default());
    }
    let session = session
        .or_else(|| p["session_id"].as_str())
        .or_else(|| p["thread_id"].as_str())
        .or_else(|| p["thread-id"].as_str())
        .or_else(|| p["conversationId"].as_str())
        .filter(|s| !s.is_empty());
    // Its view, as it is before this hook (a fresh agent's holds the run's
    // prompt, which its first prompt shows).
    live.update(&agent, |_| ());
    match event {
        "SessionStart" => {
            let Some(sess) = session else { return Ok(HookOutcome::default()) };
            if agent.session.is_some() {
                // The same session again, or another one (`/clear`, a
                // resume): the latter ends the attempt through its worker.
                live.update(&agent, |v| {
                    v.state = None;
                    v.state_since = None;
                });
                return Ok(HookOutcome::default());
            }
            let source = p["source"].as_str().unwrap_or("startup");
            let id = claim(tx, s, &mut agent, sess, source)?;
            live.update(&agent, |v| {
                v.session = Some(sess.to_string());
                v.state = None;
                v.state_since = None;
            });
            Ok(HookOutcome { entry: Some(id), turn: None })
        }
        "UserPromptSubmit" | "PreInvocation" => {
            if crate::memory::is_reactive_wakeup(event, p) {
                live.update(&agent, |v| {
                    v.state = Some("working".into());
                    v.state_since = v.hook_at.clone();
                });
                return Ok(HookOutcome::default());
            }
            if crate::memory::skip_pre_invocation(event, p) {
                return Ok(HookOutcome::default());
            }
            let prompt = p["prompt"].as_str().or_else(|| p["lastUserInput"].as_str()).unwrap_or_default().trim();
            if prompt.is_empty() || crate::agents::from_the_harness(prompt) {
                return Ok(HookOutcome::default());
            }
            let mut first = None;
            if let Some(sess) = session
                && agent.session.is_none()
            {
                first = Some(claim(tx, s, &mut agent, sess, "startup")?);
            }
            let started = live.update(&agent, |v| {
                v.state = Some("working".into());
                v.state_since = v.hook_at.clone();
                if session.is_some() {
                    v.session = agent.session.clone();
                }
                let pending = v.pending_prompt.take();
                pending.as_deref().is_some_and(|x| crate::agents::holds(x, prompt) || crate::runtime::plain(x).trim() == crate::runtime::plain(prompt).trim())
            });
            // The run's own prompt, on the record already from A11.
            if started {
                return Ok(HookOutcome { entry: first, turn: None });
            }
            let block = agent.block.clone();
            let entry = if prompt.starts_with("[rex-inbox]") || prompt.starts_with("[wheelhouse]") {
                put(tx, s, &agent, "note", &Who::Hub, Some(prompt.to_string()), json!({ "via": "message", "block": block }))?
            } else {
                let matched = match_delivery(tx.conn(), agent.binding, agent.generation, prompt)?;
                if matched == DeliveryMatch::AlreadyNoted {
                    return Ok(HookOutcome { entry: first, turn: None });
                }
                let from = if matched == DeliveryMatch::NoteAsWheelhouse { json!("wheelhouse") } else { Value::Null };
                let n = put(tx, s, &agent, "note", &Who::Owner, Some(prompt.to_string()), json!({ "via": "prompt", "session": session, "block": block, "from": from }))?;
                let untitled = tx.state(&agent.docket)?.is_some_and(|st| st.title_source == "pane");
                if untitled && let Some(title) = crate::agents::title_from(prompt) {
                    put(tx, s, &agent, "set", &Who::Hub, None, json!({ "title": title, "title_source": "prompt" }))?;
                }
                n
            };
            Ok(HookOutcome { entry: Some(entry), turn: None })
        }
        "Stop" => {
            if p["stop_hook_active"].as_bool() == Some(true) || p["continuationActive"].as_bool() == Some(true) {
                return Ok(HookOutcome::default());
            }
            if matches!(p["terminationReason"].as_str(), Some("USER_CANCELED" | "ERROR")) {
                return Ok(HookOutcome::default());
            }
            // Only the pane's own session's: a `claude -p` the agent runs
            // inherits its pane, and fires these hooks mid-turn.
            if session.is_none() || agent.session.as_deref() != session {
                return Ok(HookOutcome::default());
            }
            let msg = p["last_assistant_message"].as_str().or_else(|| p["last-assistant-message"].as_str()).map(str::to_string).filter(|m| !m.trim().is_empty());
            let summary = msg.as_deref().and_then(crate::agents::summarize);
            let at = crate::time::now_ms();
            live.update(&agent, |v| {
                v.state = Some("idle".into());
                v.state_since = Some(at.clone());
                v.turn_at = Some(at.clone());
                v.pending_prompt = None;
                if summary.is_some() {
                    v.last_turn = summary.clone();
                }
            });
            let Some(msg) = msg else { return Ok(HookOutcome::default()) };
            let text = summary.clone().unwrap_or_else(|| msg.lines().find(|l| !l.trim().is_empty()).unwrap_or("").chars().take(200).collect());
            let block = agent.block.clone();
            let entry = put(tx, s, &agent, "turn", &Who::Hub, Some(msg.clone()), json!({ "state": "done", "summary": summary, "block": block }))?;
            if let Err(e) = crate::artifacts::keep_links_in(tx, s, &agent.docket, &msg) {
                say!("{}: keeping the turn's links: {e:#}", agent.docket);
            }
            let turn = TurnEvent { docket: agent.docket, binding: agent.binding, block, worker: agent.worker_label, app: agent.app, text };
            Ok(HookOutcome { entry: Some(entry), turn: Some(turn) })
        }
        _ => Ok(HookOutcome::default()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeliveryMatch {
    None,
    NoteAsWheelhouse,
    AlreadyNoted,
}

/// Match `prompt` against a recent Wheelhouse delivery for this binding:
/// trims both ends, uses one digest, bounds matches to the
/// delivery's time window, and updates `exec_deliveries.noted` inside the
/// transaction so both arrival orders note it once and survive rollbacks.
fn match_delivery(c: &Connection, b: BindingId, generation: u32, prompt: &str) -> Result<DeliveryMatch> {
    let want = super::bindings::normalized_prompt_digest(prompt);
    let now = time::OffsetDateTime::now_utc();
    let window = super::bindings::DELIVERY_MATCH_WINDOW_SECS;
    let mut st = c.prepare(
        "SELECT delivery_id, text, noted, state, created_at, updated_at FROM exec_deliveries
         WHERE binding_id = ?1 AND generation = ?2 AND kind IN ('message', 'instruction')
           AND state IN ('queued', 'delivered', 'expired') AND COALESCE(noted, '') NOT IN ('hook', 'both')
         ORDER BY created_at ASC",
    )?;
    type Candidate = (String, Option<String>, Option<String>, String, String, String);
    let rows: Vec<Candidate> =
        st.query_map(params![b.hex(), generation], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?.collect::<rusqlite::Result<_>>()?;
    for (delivery_id, text, noted, state, created_at, updated_at) in rows {
        let ref_at = if state == "delivered" { &updated_at } else { &created_at };
        let within = crate::time::parse(ref_at).is_some_and(|t| (now - t).whole_seconds().abs() <= window);
        if !within {
            continue;
        }
        let Some(text) = text else { continue };
        if super::bindings::normalized_prompt_digest(&text) != want {
            continue;
        }
        if noted.as_deref() == Some("delivered") {
            c.execute("UPDATE exec_deliveries SET noted = 'both' WHERE delivery_id = ?1", [&delivery_id])?;
            return Ok(DeliveryMatch::AlreadyNoted);
        }
        c.execute("UPDATE exec_deliveries SET noted = 'hook' WHERE delivery_id = ?1", [&delivery_id])?;
        return Ok(DeliveryMatch::NoteAsWheelhouse);
    }
    Ok(DeliveryMatch::None)
}

/// The claim of the agent's first session, as `agent_tx::claim_in` writes
/// a local pane's: its session, its source, and the agent as the start's
/// claim named it. The binding keeps the session (`agent_session`).
fn claim(tx: &mut Tx<'_>, s: &mut Signer<'_>, agent: &mut Agent, session: &str, source: &str) -> Result<String> {
    let c = tx.conn();
    c.execute(
        "UPDATE exec_bindings SET agent_session = ?2, updated_at = ?3 WHERE binding_id = ?1 AND agent_session IS NULL",
        params![agent.binding.hex(), session, crate::time::now_ms()],
    )?;
    let (Some(run), Some(b)) = (cs::run(c, agent.run)?, cs::binding(c, agent.binding)?) else { anyhow::bail!("{} has no binding", agent.attempt) };
    let started = super::admit::remote_claim(c, &run, &b, agent.worker)?;
    agent.session = Some(session.to_string());
    put(tx, s, agent, "claim", &Who::Hub, None, json!({ "session": session, "source": source, "agent": started["agent"] }))
}

/// One entry of a remote hook's, as `agents::hook` writes it, plus
/// `reported_by`: it rests on the worker's report, so it's marked said,
/// never witnessed, whatever its actor.
fn put(tx: &mut Tx<'_>, s: &mut Signer<'_>, agent: &Agent, kind: &str, who: &Who, body: Option<String>, mut data: Value) -> Result<String> {
    data["reported_by"] = json!({ "worker": agent.worker, "label": agent.worker_label });
    let st = s.sign(tx, &agent.docket, kind, who, body, data, Vec::new())?;
    Ok(tx.append_staged(&st)?.id)
}

#[cfg(test)]
pub(crate) mod tests;
