//! Live input by binding (the worker's `Deliver`): text typed into a run's pane, and a permission
//! prompt answered, by the worker that holds the pane, never by a label or
//! a block another Mac may also have.
//!
//! - `POST /api/v1/bindings/{binding}/deliveries` queues a `Deliver` on the
//!   input lane and answers 202. The worker's `Delivered` settles its
//!   `exec_deliveries` row ([`delivered`]); `GET …/deliveries/{delivery}`
//!   reads it.
//! - `POST /api/v1/bindings/{binding}/answer` queues an `Answer` and waits
//!   for the worker's word: `confirmed`, `stale`, `unavailable` or
//!   `uncertain`. The worker re-reads the prompt and presses a key only for
//!   the one the person saw (`approve::prompt_digest`), once.
//! - Both are idempotent by their IDs, and refuse a generation that isn't
//!   the binding's current one (409). Neither is ever kept for a worker
//!   that's away: an unreachable worker is `unavailable` at once, and a
//!   command its worker didn't take in time is expired ([`expire`]), so it
//!   can only come back stale.
//! - A delivery that may have gone in (uncertain, or not heard of in time)
//!   blocks more typing into that binding until its word comes, the
//!   binding moves on, or its owner resolves it (T11).

// The API's own error body, answered as it is.
#![allow(clippy::result_large_err)]

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Result, anyhow};
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};

use super::accept::api_error;
use super::record_outbox::{self, RunEntry};
use super::store::{self as cs, BindingRow};
use crate::execution::binding::BindingState;
use crate::execution::codes::{ApiError, ErrorCode};
use crate::execution::ids::DeliveryId;
use crate::execution::ids::{BindingGen, BindingId, Digest, ProviderId, WorkerId};
use crate::execution::input::{Answer, AnswerChoice, Delivery, DeliveryDisposition, DeliveryKind};
use crate::execution::state::AttemptPhase;
use crate::execution::transition::AttemptKind;
use crate::execution::wire::{Command, Lane};
use crate::hub::{Core, Shared, Signer};
use crate::store::Tx;

/// How long an answer waits for its worker's word before it's uncertain.
pub const ANSWER_WAIT: Duration = Duration::from_secs(20);
/// How long an answer waits when waking a suspended/waking sandbox before it's uncertain.
pub const ANSWER_WAKE_WAIT: Duration = Duration::from_secs(90);
/// An answer to a suspended/waking sandbox expires after this TTL on the worker's clock.
pub const ANSWER_WAKE_TTL_MS: u32 = 120_000;
#[cfg(test)]
thread_local! {
    /// For a test that lets an answer's wait run out: its wait, in ms (0: the real one).
    pub(crate) static TEST_ANSWER_WAIT_MS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn answer_wait() -> Duration {
    #[cfg(test)]
    if let ms @ 1.. = TEST_ANSWER_WAIT_MS.with(|t| t.get()) {
        return Duration::from_millis(ms);
    }
    ANSWER_WAIT
}

fn answer_wake_wait() -> Duration {
    #[cfg(test)]
    if let ms @ 1.. = TEST_ANSWER_WAIT_MS.with(|t| t.get()) {
        return Duration::from_millis(ms);
    }
    ANSWER_WAKE_WAIT
}

/// An answer the worker gets later than this, by its clock, presses nothing.
pub const ANSWER_TTL_MS: u32 = 30_000;
/// Past its wait for Ready, how long a delivery's worker has to take it
/// before it's expired.
pub const DELIVERY_GRACE: Duration = Duration::from_secs(20);
/// The longest wait for Ready a caller may ask (an initial prompt's).
pub const MAX_WAIT_MS: u64 = 90_000;
/// A worker quiet this long is away (its link's `stale_after`).
const STALE_AFTER: Duration = Duration::from_secs(30);
/// The longest text pasted into a pane (`server::send_to`'s limit).
const MAX_TEXT: usize = 16_000;

/// `exec_deliveries.kind` for an answer: its choice.
fn answer_kind(c: AnswerChoice) -> &'static str {
    match c {
        AnswerChoice::Approve => "approve",
        AnswerChoice::Deny => "deny",
    }
}

fn is_answer(kind: &str) -> bool {
    matches!(kind, "approve" | "deny")
}

/// The states a row can be in. `queued`: its command waits for the
/// worker, or the worker has it. `expired`: its worker didn't take it in
/// time ([`expire`]); its word may still come. `resolved`: its owner
/// looked at the pane. The rest are the worker's dispositions.
const UNRESOLVED: [&str; 3] = ["queued", "expired", "uncertain"];

fn final_state(s: &str) -> bool {
    matches!(s, "delivered" | "refused" | "stale" | "uncertain" | "resolved")
}

/// A disposition's state word.
fn state_of(d: &DeliveryDisposition) -> &'static str {
    match d {
        DeliveryDisposition::Delivered { .. } => "delivered",
        DeliveryDisposition::Refused { .. } => "refused",
        DeliveryDisposition::Uncertain { .. } => "uncertain",
        DeliveryDisposition::Stale => "stale",
        DeliveryDisposition::Duplicate { first } => state_of(first),
    }
}

/// A duplicate's first disposition, the one that counts.
fn first_of(d: &DeliveryDisposition) -> &DeliveryDisposition {
    match d {
        DeliveryDisposition::Duplicate { first } => first_of(first),
        d => d,
    }
}

// ---- requests ---------------------------------------------------------------------------

/// `POST /api/v1/bindings/{binding}/deliveries`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryRequest {
    pub delivery_id: DeliveryId,
    pub generation: BindingGen,
    pub kind: DeliveryKind,
    pub text: String,
    /// How long the worker may wait for the agent to be ready (0: not at all).
    #[serde(default)]
    pub wait_ms: u64,
    /// Type mid-turn into a working agent (Claude Code, Codex, Antigravity).
    #[serde(default)]
    pub steer: bool,
}

/// `POST /api/v1/bindings/{binding}/answer`: `prompt` is the digest
/// of the prompt the person saw (`approve::prompt_digest`).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnswerRequest {
    pub nonce: DeliveryId,
    pub generation: BindingGen,
    pub prompt: Digest,
    pub choice: AnswerChoice,
    /// Explicit 1-based permission option selected by the owner (e.g. Antigravity
    /// option `1..=N`), verified against `option_label` on the worker's live screen.
    #[serde(default)]
    pub option: Option<u8>,
    /// Exact option label the owner saw when selecting `option`.
    #[serde(default)]
    pub option_label: Option<String>,
}

/// What the person saw, for the `approval` entry a confirmed answer
/// writes: kept here from the tap until the worker's word comes.
#[derive(Clone, Debug, Default)]
pub struct Shown {
    pub record: Option<String>,
    pub words: Option<String>,
    pub by: Option<Value>,
    pub option: Option<u8>,
    pub option_label: Option<String>,
}

static SHOWN: Mutex<Option<HashMap<DeliveryId, Shown>>> = Mutex::new(None);

fn shown_put(id: DeliveryId, s: Shown) {
    SHOWN.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(id, s);
}

fn shown_take(id: DeliveryId) -> Option<Shown> {
    SHOWN.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|m| m.remove(&id))
}

/// Time window in which a remote `UserPromptSubmit` hook can match a
/// Wheelhouse delivery: covers `MAX_WAIT_MS` (90 s) + `DELIVERY_GRACE`
/// (20 s) plus hook delivery slack.
pub(super) const DELIVERY_MATCH_WINDOW_SECS: i64 = 180;

/// One normalized digest for comparing a delivered message against a
/// `UserPromptSubmit` hook in either order: trims both ends.
pub(super) fn normalized_prompt_digest(text: &str) -> Digest {
    Digest::of(format!("wh-prompt-text/v1\n{}", crate::runtime::plain(text).trim()).as_bytes())
}

// ---- the binding, live -------------------------------------------------------------------

/// A binding that takes input now: its row, its run's docket and agent, and
/// its worker's principal.
#[derive(Clone, Debug)]
pub struct Target {
    pub binding: BindingRow,
    pub docket: String,
    pub alias: String,
    pub app: String,
    pub principal: String,
    /// When the attempt is `Suspended` on a sandbox worker, the provider to
    /// send `Wake {sandbox}` to before delivering.
    pub wake_provider: Option<ProviderId>,
}

/// Why input can't go to a binding now.
#[derive(Debug)]
pub enum NotLive {
    /// No such binding.
    Missing,
    /// It names another generation: the current one.
    Generation(BindingGen),
    /// Its pane is gone, its attempt ended or is ending: stale at once.
    Gone(String),
    /// A pane no worker drives (attached, basic): typed into from its docket.
    NotDriven(String),
    /// Its worker is away, or can't see the pane fully now: nothing is kept.
    Away(String),
}

/// Look up an active adopted hand-opened pane (`exec_adopted_panes`) as a
/// synthetic [`BindingRow`] plus `(docket, app, ended)`.
fn adopted_binding_row(c: &Connection, b: BindingId) -> Result<Option<(BindingRow, String, String, bool)>> {
    type Row = (String, String, u32, String, String, String, Option<String>);
    let row: Option<Row> = c
        .query_row("SELECT worker_id, block, generation, docket, app, label, ended_at FROM exec_adopted_panes WHERE binding_id = ?1", [b.hex()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))
        })
        .optional()?;
    let Some((worker_s, block, generation, docket, app, label, ended_at)) = row else { return Ok(None) };
    let Ok(worker_id) = WorkerId::parse(&worker_s) else { return Ok(None) };
    let ended = ended_at.is_some();
    let row = BindingRow {
        binding_id: b,
        run_id: crate::execution::ids::RunId(b.0),
        n: 0,
        generation,
        worker_id,
        instance: String::new(),
        session: None,
        window: None,
        block: Some(block),
        label: if label.is_empty() { docket.clone() } else { label },
        agent_session: None,
        activation: crate::execution::state::ActivationMode::NotRequired,
        correlation: None,
        state: if ended { BindingState::Released } else { BindingState::Live },
    };
    Ok(Some((row, docket, app, ended)))
}

/// The binding `b` as it takes input at `generation`, read now.
pub fn target(core: &Core, b: BindingId, generation: Option<BindingGen>) -> Result<std::result::Result<Target, NotLive>> {
    let c = core.store.conn();
    let Some(binding) = cs::binding(c, b)? else {
        let Some((adopted, docket, app, ended)) = adopted_binding_row(c, b)? else { return Ok(Err(NotLive::Missing)) };
        if let Some(g) = generation
            && g != adopted.generation
        {
            return Ok(Err(NotLive::Generation(adopted.generation)));
        }
        let alias = format!("{docket}/adopted");
        if ended {
            return Ok(Err(NotLive::Gone(format!("{alias}'s agent isn't in that pane now."))));
        }
        if let Some(why) = away(core, adopted.worker_id)? {
            return Ok(Err(NotLive::Away(why)));
        }
        let principal = cs::worker_principal(adopted.worker_id);
        return Ok(Ok(Target { binding: adopted, docket, alias, app, principal, wake_provider: None }));
    };
    let (Some(run), Some(at)) = (cs::run(c, binding.run_id)?, cs::attempt(c, binding.attempt_ref())?) else { return Ok(Err(NotLive::Missing)) };
    let alias = run.alias();
    if let Some(g) = generation
        && g != binding.generation
    {
        return Ok(Err(NotLive::Generation(binding.generation)));
    }
    if !matches!(at.kind, AttemptKind::Remote | AttemptKind::Embedded) {
        return Ok(Err(NotLive::NotDriven(format!("{alias}'s pane isn't one a worker drives: send it from {}.", run.docket))));
    }
    if binding.state == BindingState::Released || run.current_n != Some(binding.n) || matches!(at.phase, AttemptPhase::Ended | AttemptPhase::Stopping) {
        return Ok(Err(NotLive::Gone(format!("{alias}'s agent isn't in that pane now."))));
    }
    let app = run.spec().map(|s| cs::word(&s.agent.app)).unwrap_or_default();
    if binding.state == BindingState::Live && matches!(at.phase, AttemptPhase::Suspended | AttemptPhase::Waking) {
        // A suspended (or already waking) sandbox wakes when a person or command
        // needs it, as long as its provider is active (or draining) and reachable.
        if let Some((provider, _)) = cs::sandbox_worker_info(c, binding.worker_id)? {
            let prov = cs::provider(c, provider)?;
            let active = prov.as_ref().is_some_and(|p| matches!(p.state.as_str(), "active" | "draining"));
            let linked = core.workers.provider_registered(provider) && core.workers.provider_since(provider) < STALE_AFTER;
            if active && linked {
                let principal = cs::worker_principal(binding.worker_id);
                return Ok(Ok(Target { binding, docket: run.docket, alias, app, principal, wake_provider: Some(provider) }));
            }
            let label = prov.map(|p| p.label).unwrap_or_else(|| provider.short());
            return Ok(Err(NotLive::Away(format!("{label} can't wake {alias}'s sandbox right now, so nothing was sent."))));
        }
    }
    if binding.state != BindingState::Live || !matches!(at.phase, AttemptPhase::Running | AttemptPhase::Waiting) {
        return Ok(Err(NotLive::Away(format!("Wheelhouse can't see {alias}'s pane fully now, so nothing was sent."))));
    }
    if let Some(why) = away(core, binding.worker_id)? {
        return Ok(Err(NotLive::Away(why)));
    }
    let principal = cs::worker_principal(binding.worker_id);
    Ok(Ok(Target { binding, docket: run.docket, alias, app, principal, wake_provider: None }))
}

/// Why `w` can't take input now, if it can't: revoked or quarantined, or a
/// host that hasn't registered this boot or hasn't exchanged lately (a
/// sleeping laptop). Input is never kept for it (T11).
fn away(core: &Core, w: WorkerId) -> Result<Option<String>> {
    let row: Option<(String, String, String)> =
        core.store.conn().query_row("SELECT kind, label, state FROM exec_workers WHERE worker_id = ?1", [w.hex()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
    let Some((kind, label, state)) = row else { return Ok(Some("That pane's worker isn't enrolled here.".into())) };
    if !matches!(state.as_str(), "active" | "draining") {
        return Ok(Some(format!("{label} is {state}, so nothing was sent.")));
    }
    let linked = match kind.as_str() {
        "embedded" => core.runs.linked(),
        _ => core.workers.registered(w) && core.workers.since(w) < STALE_AFTER,
    };
    Ok((!linked).then(|| format!("{label} can't be reached now, so nothing was sent. Nothing waits to be sent later.")))
}

/// The live remote bindings of runs on `docket`, oldest first: the agents
/// another Mac's worker drives for it. An embedded one's pane is in this
/// hub's own mirror, and takes the docket's own path, as today.
pub fn remote_agents(c: &Connection, docket: &str) -> Result<Vec<(BindingRow, crate::control::store::RunRow)>> {
    let ids: Vec<String> = {
        let mut st = c.prepare(
            "SELECT b.binding_id FROM exec_bindings b JOIN exec_runs r ON r.run_id = b.run_id JOIN exec_attempts a ON a.run_id = b.run_id AND a.n = b.n
             WHERE r.docket = ?1 AND r.current_n = b.n AND b.state <> 'released' AND a.kind = 'remote' AND a.phase <> 'ended' ORDER BY b.created_at, b.binding_id",
        )?;
        st.query_map([docket], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
    };
    let mut out = Vec::new();
    for id in ids {
        if let Some(b) = cs::binding(c, BindingId::parse(&id)?)?
            && let Some(r) = cs::run(c, b.run_id)?
        {
            out.push((b, r));
        }
    }
    Ok(out)
}

/// Which remote binding a docket's pane-keyed route means (`send_to`,
/// approve, the composer). A remote agent is named by its binding's ID,
/// never by a pane's block, which two Macs may number alike: a block
/// always means this hub's own pane, as before. With none named,
/// the docket's one remote agent when no agent of its is tracked here.
/// `None`: the docket's own path, as today. Several remote agents and none
/// named is refused: never a guess.
pub fn remote_on(core: &Core, docket: &str, want: Option<&str>) -> std::result::Result<Option<BindingRow>, String> {
    let mut bindings: Vec<BindingRow> = remote_agents(core.store.conn(), docket).map_err(|e| format!("{e:#}"))?.into_iter().map(|(b, _)| b).collect();
    if let Ok(mut st) = core.store.conn().prepare(
        "SELECT a.binding_id FROM exec_adopted_panes a
         JOIN exec_workers w ON w.worker_id = a.worker_id
         WHERE a.docket = ?1 AND a.ended_at IS NULL AND w.state IN ('active', 'draining')
         ORDER BY a.created_at, a.binding_id",
    ) && let Ok(rows) = st.query_map([docket], |r| r.get::<_, String>(0))
    {
        for bid_s in rows.flatten() {
            if let Ok(bid) = BindingId::parse(&bid_s)
                && let Ok(Some((b, _, _, false))) = adopted_binding_row(core.store.conn(), bid)
                && !bindings.iter().any(|x| x.binding_id == b.binding_id)
            {
                bindings.push(b);
            }
        }
    }
    if bindings.is_empty() {
        return Ok(None);
    }
    match want.filter(|w| !w.is_empty()) {
        Some(w) => Ok(bindings.into_iter().find(|b| b.binding_id.hex() == w)),
        None => {
            let tracked = core.agents.by_block.values().any(|t| t.docket == docket);
            match bindings.as_slice() {
                _ if tracked => Ok(None),
                [one] => Ok(Some(one.clone())),
                _ => Err(format!("{docket} has agents on more than one Mac: say which one.")),
            }
        }
    }
}

// ---- deliveries ---------------------------------------------------------------------------

/// What a delivery request came to.
#[derive(Debug)]
pub struct Queued {
    pub delivery: DeliveryId,
    pub state: String,
    pub disposition: Option<DeliveryDisposition>,
    pub replayed: bool,
    /// When to expire it, if it was queued now.
    pub expire_after: Option<Duration>,
}

impl Queued {
    pub fn body(&self) -> Value {
        let mut v = json!({ "delivery": self.delivery, "state": self.state });
        if let Some(d) = &self.disposition {
            v["disposition"] = json!(d);
        }
        v
    }
}

fn refuse(code: ErrorCode, message: impl Into<String>) -> ApiError {
    api_error(code, message)
}

fn digest_of_text(kind: DeliveryKind, text: &str, steer: bool) -> Digest {
    if steer { Digest::of(format!("{}:steer\n{text}", cs::word(&kind)).as_bytes()) } else { Digest::of(format!("{}\n{text}", cs::word(&kind)).as_bytes()) }
}

/// The delivery's row, if it has one.
struct Row {
    binding: BindingId,
    generation: BindingGen,
    kind: String,
    text_digest: String,
    state: String,
    disposition: Option<DeliveryDisposition>,
    text: Option<String>,
    noted: Option<String>,
}

fn row(c: &Connection, id: DeliveryId) -> Result<Option<Row>> {
    type RawRow = (String, u32, String, String, String, Option<String>, Option<String>, Option<String>);
    let r: Option<RawRow> = c
        .query_row("SELECT binding_id, generation, kind, text_digest, state, disposition, text, noted FROM exec_deliveries WHERE delivery_id = ?1", [id.hex()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?))
        })
        .optional()?;
    r.map(|(b, generation, kind, text_digest, state, d, text, noted)| {
        Ok(Row { binding: BindingId::parse(&b)?, generation, kind, text_digest, state, disposition: d.map(|d| serde_json::from_str(&d)).transpose()?, text, noted })
    })
    .transpose()
}

/// The delivery that blocks more typing into `b` at `generation`: one that
/// may have gone in, or whose word hasn't come (T11).
pub fn blocking(c: &Connection, b: BindingId, generation: BindingGen) -> Result<Option<(DeliveryId, String)>> {
    let r: Option<(String, String)> = c
        .query_row(
            "SELECT delivery_id, state FROM exec_deliveries WHERE binding_id = ?1 AND generation = ?2 AND kind NOT IN ('approve', 'deny')
             AND state IN (?3, ?4, ?5) ORDER BY created_at LIMIT 1",
            params![b.hex(), generation, UNRESOLVED[0], UNRESOLVED[1], UNRESOLVED[2]],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    r.map(|(d, s)| Ok((DeliveryId::parse(&d)?, s))).transpose()
}

/// A delivery, under the hub lock: replayed by its ID; refused for
/// another generation (409 `stale_revision`), a binding no worker drives,
/// one whose worker is away (503, nothing kept) or one that unclear input
/// blocks (409 `invalid_state`); stale at once for a binding that's gone;
/// else its row and its `Deliver`, in one commit.
pub fn deliver_in(core: &mut Core, b: BindingId, req: &DeliveryRequest) -> std::result::Result<Queued, ApiError> {
    let text = req.text.trim_end();
    if text.trim().is_empty() {
        return Err(refuse(ErrorCode::Malformed, "That's an empty message."));
    }
    if text.len() > MAX_TEXT {
        return Err(refuse(ErrorCode::Malformed, "That's too long to paste into a pane."));
    }
    let wait_ms = req.wait_ms.min(MAX_WAIT_MS);
    let digest = digest_of_text(req.kind, text, req.steer);
    let store_err = |e: anyhow::Error| {
        let api = refuse(ErrorCode::Unavailable, "Wheelhouse couldn't keep that delivery just now. Try again.");
        say!("bindings: a delivery failed ({}): {e:#}", api.correlation);
        api
    };
    // A replay: its first answer, as it stands now.
    if let Some(r) = row(core.store.conn(), req.delivery_id).map_err(store_err)? {
        if r.binding != b || r.generation != req.generation || r.kind != cs::word(&req.kind) || r.text_digest != digest.as_str() {
            return Err(refuse(ErrorCode::RequestConflict, "That delivery ID was used for another message."));
        }
        return Ok(Queued { delivery: req.delivery_id, state: r.state, disposition: r.disposition, replayed: true, expire_after: None });
    }
    let t = match target(core, b, Some(req.generation)).map_err(store_err)? {
        Ok(t) => t,
        Err(NotLive::Missing) => return Err(refuse(ErrorCode::NotFound, format!("No binding {b}."))),
        Err(NotLive::Generation(now)) => {
            return Err(refuse(ErrorCode::StaleRevision, format!("That pane's agent moved on to generation {now}: look again before sending. Nothing was sent.")));
        }
        Err(NotLive::NotDriven(why)) => return Err(refuse(ErrorCode::InvalidState, why)),
        Err(NotLive::Away(why)) => return Err(refuse(ErrorCode::Unavailable, why)),
        Err(NotLive::Gone(_)) => {
            // Stale at once: kept as such, so a replay says the same.
            let d = DeliveryDisposition::Stale;
            core.store.write(|tx| insert(tx.conn(), req.delivery_id, b, req.generation, &cs::word(&req.kind), digest.as_str(), "stale", Some(&d), None)).map_err(store_err)?;
            return Ok(Queued { delivery: req.delivery_id, state: "stale".into(), disposition: Some(d), replayed: false, expire_after: None });
        }
    };
    if let Some((d, state)) = blocking(core.store.conn(), b, req.generation).map_err(store_err)? {
        let what = if state == "queued" { "is still being typed" } else { "may have gone in" };
        let mut e =
            refuse(ErrorCode::InvalidState, format!("The last message to {} ({d}) {what}. Look at its pane, then resolve that one before typing more. Nothing was sent.", t.alias));
        e.docket = Some(t.docket.clone());
        e.delivery = Some(d);
        e.binding = Some(b);
        return Err(e);
    }
    if req.steer {
        if !crate::runtime::steers(&t.app) {
            return Err(refuse(ErrorCode::InvalidState, format!("{} takes messages when its turn ends: send it without steering.", crate::mirror::app_name(&t.app))));
        }
        let features = cs::principal_features(core.store.conn(), &t.principal).map_err(store_err)?;
        if !features.contains(crate::execution::wire::INTERACTIVE_FEATURE) {
            return Err(refuse(
                ErrorCode::UnsupportedFeature,
                format!("{}'s worker doesn't speak {} yet: send without steering or update Wheelhouse on that worker.", t.alias, crate::execution::wire::INTERACTIVE_FEATURE),
            ));
        }
    }
    let delivery = Delivery {
        delivery: req.delivery_id,
        binding: b,
        generation: req.generation,
        kind: req.kind,
        text: text.to_string(),
        wait_ms,
        dismiss_safe_dialogs: false,
        steer: req.steer,
    };
    let stored_text = (req.kind != DeliveryKind::InitialPrompt).then_some(text);
    let at = core.clock.wall();
    core.store
        .write(|tx| {
            insert(tx.conn(), req.delivery_id, b, req.generation, &cs::word(&req.kind), digest.as_str(), "queued", None, stored_text)?;
            if t.wake_provider.is_some() {
                let _ = super::providers::wake_sandbox(tx.conn(), t.binding.worker_id, &at)?;
            }
            cs::outbox_push(tx.conn(), &t.principal, Lane::Input, Some(t.binding.attempt_ref()), None, Command::Deliver(delivery), &at)?;
            Ok(())
        })
        .map_err(store_err)?;
    poke(core, &t.principal);
    if let Some(p) = t.wake_provider {
        poke(core, &cs::provider_principal(p));
        core.runs.changed(t.binding.run_id);
        core.live_changed_for(std::slice::from_ref(&t.docket));
    }
    // An initial prompt with no wait waits for Ready as long as the worker's `INITIAL_WAIT`.
    let waits = if wait_ms == 0 && req.kind == DeliveryKind::InitialPrompt { crate::worker::deliver::INITIAL_WAIT } else { Duration::from_millis(wait_ms) };
    let grace = if t.wake_provider.is_some() { answer_wake_wait() } else { DELIVERY_GRACE };
    Ok(Queued { delivery: req.delivery_id, state: "queued".into(), disposition: None, replayed: false, expire_after: Some(waits + grace) })
}

#[allow(clippy::too_many_arguments)]
fn insert(
    c: &Connection,
    id: DeliveryId,
    b: BindingId,
    generation: BindingGen,
    kind: &str,
    digest: &str,
    state: &str,
    d: Option<&DeliveryDisposition>,
    text: Option<&str>,
) -> Result<()> {
    let at = crate::time::now_ms();
    c.execute(
        "INSERT INTO exec_deliveries (delivery_id, binding_id, generation, kind, text_digest, state, disposition, text, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
        params![id.hex(), b.hex(), generation, kind, digest, state, d.map(serde_json::to_string).transpose()?, text, at],
    )?;
    Ok(())
}

/// Wake the worker's waiting exchange: the command goes now.
fn poke(core: &Core, principal: &str) {
    core.runs.outbox.notify_waiters();
    core.workers.poke(principal);
}

/// `deliver_in`, taking the lock; a queued delivery is expired once its
/// worker has had its time.
pub fn deliver(shared: &Shared, b: BindingId, req: &DeliveryRequest) -> std::result::Result<Queued, ApiError> {
    let q = deliver_in(&mut shared.lock(), b, req)?;
    if let Some(after) = q.expire_after {
        let (sh, id) = (shared.clone(), q.delivery);
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            if let Err(e) = expire(&sh, id) {
                say!("bindings: {id} couldn't be expired: {e:#}");
            }
        });
    }
    Ok(q)
}

/// Its worker didn't settle `id` in time. If its command is still
/// unacknowledged, it's rewritten in place (same `cmd_seq` and command ID,
/// so the worker's acknowledgments stay contiguous) to name generation 0,
/// which no binding has: whenever it reaches the worker, it comes back
/// stale and types nothing. If the worker has it already, its word will
/// come. Either way the row is `expired` until then: unclear, so it blocks
/// more typing.
pub fn expire(shared: &Shared, id: DeliveryId) -> Result<bool> {
    let mut core = shared.lock();
    let (done, docket) = core.store.write(|tx| {
        let docket = row(tx.conn(), id)?.and_then(|r| {
            if let Ok(Some(b)) = cs::binding(tx.conn(), r.binding) {
                cs::run(tx.conn(), b.run_id).ok().flatten().map(|run| run.docket)
            } else {
                adopted_binding_row(tx.conn(), r.binding).ok().flatten().map(|(_, d, _, _)| d)
            }
        });
        let done = expire_in(tx.conn(), id)?;
        Ok((done, docket))
    })?;
    if done {
        if let Some(d) = docket {
            core.live_changed_for(&[d]);
        } else {
            core.live_changed();
        }
    }
    Ok(done)
}

fn expire_in(c: &Connection, id: DeliveryId) -> Result<bool> {
    let Some(r) = row(c, id)? else { return Ok(false) };
    if r.state != "queued" {
        return Ok(false);
    }
    neutralize(c, r.binding, id)?;
    c.execute("UPDATE exec_deliveries SET state = 'expired', updated_at = ?2 WHERE delivery_id = ?1", params![id.hex(), crate::time::now_ms()])?;
    Ok(true)
}

/// Where a delivery's command stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommandNow {
    /// None was found.
    Missing,
    /// Not taken by its worker: it names generation 0 now, so it types or
    /// presses nothing whenever it arrives.
    Neutral,
    /// Its worker acknowledged it: it has it, and may still act on it.
    Taken,
}

/// Make `id`'s command type or press nothing, if its worker hasn't taken
/// it: rewritten in place to name generation 0 (and `ttl_ms: 0`), with the
/// same `cmd_seq` and command ID, so the worker's acknowledgments stay
/// contiguous. A command the worker acknowledged can't be called back.
fn neutralize(c: &Connection, binding: BindingId, id: DeliveryId) -> Result<CommandNow> {
    let b = match cs::binding(c, binding)? {
        Some(b) => b,
        None => match adopted_binding_row(c, binding)? {
            Some((b, _, _, _)) => b,
            None => return Ok(CommandNow::Missing),
        },
    };
    let principal = cs::worker_principal(b.worker_id);
    let mut st = c.prepare("SELECT cmd_seq, state, body FROM exec_outbox WHERE principal = ?1 AND lane = 'input' AND run_id = ?2 AND n = ?3")?;
    let rows: Vec<(i64, String, String)> = st.query_map(params![principal, b.run_id.hex(), b.n], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut found = CommandNow::Missing;
    for (seq, state, body) in rows {
        let mut cmd: crate::execution::wire::WireCommand = serde_json::from_str(&body)?;
        let hit = match &mut cmd.body {
            Command::Deliver(d) if d.delivery == id => {
                d.generation = 0;
                true
            }
            Command::Answer(a) if a.nonce == id => {
                a.generation = 0;
                a.ttl_ms = 0;
                true
            }
            _ => false,
        };
        if !hit {
            continue;
        }
        if state == "pending" {
            c.execute("UPDATE exec_outbox SET body = ?3 WHERE principal = ?1 AND cmd_seq = ?2", params![principal, seq, serde_json::to_string(&cmd)?])?;
            found = CommandNow::Neutral;
        } else {
            return Ok(CommandNow::Taken);
        }
    }
    Ok(found)
}

/// At boot, before any worker registers: every delivery or answer still
/// queued from the last boot is expired, so a worker coming back never
/// types or presses something kept from before.
pub fn expire_left(shared: &Shared) {
    let mut core = shared.lock();
    let r = core.store.write(|tx| {
        let ids: Vec<String> = {
            let mut st = tx.conn().prepare("SELECT delivery_id FROM exec_deliveries WHERE state = 'queued'")?;
            st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
        };
        let mut n = 0;
        for id in ids {
            if expire_in(tx.conn(), DeliveryId::parse(&id)?)? {
                n += 1;
            }
        }
        Ok(n)
    });
    match r {
        Ok(0) => {}
        Ok(n) => say!("bindings: {n} delivery(ies) from before the restart expired: none is typed late"),
        Err(e) => say!("bindings: expiring deliveries from before the restart: {e:#}"),
    }
}

/// The owner looked at the pane: an unclear delivery stops blocking.
pub fn resolve(shared: &Shared, b: BindingId, id: DeliveryId) -> std::result::Result<Value, ApiError> {
    let mut core = shared.lock();
    let r = row(core.store.conn(), id).map_err(|e| refuse(ErrorCode::Unavailable, format!("{e:#}")))?;
    let Some(r) = r.filter(|r| r.binding == b && !is_answer(&r.kind)) else { return Err(refuse(ErrorCode::NotFound, format!("No delivery {id} to that binding."))) };
    if r.state == "resolved" {
        return Ok(json!({ "delivery": id, "state": "resolved" }));
    }
    if !matches!(r.state.as_str(), "expired" | "uncertain") {
        return Err(refuse(ErrorCode::InvalidState, format!("That delivery is {}: there's nothing to resolve.", r.state)));
    }
    let taken = core
        .store
        .write(|tx| {
            // Its command can't type it late, unless its worker has it already.
            let taken = r.state == "expired" && neutralize(tx.conn(), b, id)? == CommandNow::Taken;
            tx.conn().execute("UPDATE exec_deliveries SET state = 'resolved', updated_at = ?2 WHERE delivery_id = ?1", params![id.hex(), crate::time::now_ms()])?;
            Ok(taken)
        })
        .map_err(|e| refuse(ErrorCode::Unavailable, format!("{e:#}")))?;
    let docket = if let Ok(Some(br)) = cs::binding(core.store.conn(), b) {
        cs::run(core.store.conn(), br.run_id).ok().flatten().map(|r| r.docket)
    } else {
        adopted_binding_row(core.store.conn(), b).ok().flatten().map(|(_, d, _, _)| d)
    };
    if let Some(d) = docket {
        core.live_changed_for(&[d]);
    } else {
        core.live_changed();
    }
    let mut v = json!({ "delivery": id, "state": "resolved" });
    if taken {
        v["note"] = json!("Its Mac has it already and hasn't said how it went, so it may still type it. Look at the pane.");
    }
    Ok(v)
}

/// A delivery or answer as it stands: its state and disposition.
pub fn read_one(c: &Connection, id: DeliveryId) -> Result<Option<Value>> {
    Ok(row(c, id)?.map(|r| {
        let mut v = json!({ "delivery": id, "binding": r.binding, "generation": r.generation, "kind": r.kind, "state": r.state });
        if let Some(d) = r.disposition {
            v["disposition"] = json!(d);
        }
        v
    }))
}

/// Wait up to `wait` for `id` to settle, or to be expired (its first
/// caller stopped waiting): its state and disposition then.
pub async fn settled(shared: &Shared, id: DeliveryId, wait: Duration) -> Result<(String, Option<DeliveryDisposition>)> {
    let until = tokio::time::Instant::now() + wait;
    loop {
        let r = row(shared.lock().store.conn(), id)?.ok_or_else(|| anyhow!("no delivery {id}"))?;
        if final_state(&r.state) || r.state == "expired" || tokio::time::Instant::now() >= until {
            return Ok((r.state, r.disposition));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// ---- a docket's Chat and the composer ----------------------------------------------------

/// How long a message to a remote agent from a docket's Chat or the
/// composer's `@agent` may wait for the agent to be ready. Never queued
/// for later: past this it's refused, and nothing was typed.
pub const SEND_WAIT_MS: u64 = 10_000;

/// A refusal's reason in words.
fn refused_words(r: &crate::execution::input::InputReadiness, screen: &[String]) -> String {
    use crate::execution::input::InputReadiness as R;
    match r {
        R::Busy => "Its agent is in a turn. Send it again when the turn ends. Nothing was typed.".into(),
        R::Dialog { title, .. } => format!("Its agent is waiting on a prompt ({title}). Answer that first. Nothing was typed."),
        R::SignIn => "Its agent wants you to sign in, in its pane. Nothing was typed.".into(),
        R::Draft => "Someone typed in its box and didn't send it. Look at the pane first. Nothing was typed.".into(),
        R::Ready | R::Unknown => match screen.first() {
            Some(why) if screen.len() == 1 => format!("{why} Nothing was typed."),
            _ => "Wheelhouse can't tell whether its agent is ready for a message, so nothing was typed. Look at the pane.".into(),
        },
    }
}

/// A message to the agent of remote binding `b` from a docket's Chat or the
/// composer: delivered by its worker (`nonce`, the app's mark, makes a
/// second send of it a replay), waited for, and said as the docket's own
/// send says it. 409: nothing typed. 502: it may have gone in, and it
/// blocks more typing into that pane until it's resolved (T11).
pub async fn send(shared: &Shared, b: &BindingRow, text: &str, nonce: Option<&str>) -> std::result::Result<Value, (StatusCode, Value)> {
    send_with_steer(shared, b, text, nonce, false).await
}

/// Like [`send`], optionally steering a working agent mid-turn (`steer: true`).
pub async fn send_with_steer(shared: &Shared, b: &BindingRow, text: &str, nonce: Option<&str>, steer: bool) -> std::result::Result<Value, (StatusCode, Value)> {
    let id = nonce.and_then(|n| DeliveryId::parse(n).ok()).unwrap_or_else(|| DeliveryId(cs::new_id()));
    let req = DeliveryRequest { delivery_id: id, generation: b.generation, kind: DeliveryKind::Message, text: text.to_string(), wait_ms: SEND_WAIT_MS, steer };
    let q = deliver(shared, b.binding_id, &req).map_err(|e| {
        let status = StatusCode::from_u16(e.code.status()).unwrap_or(StatusCode::CONFLICT);
        let mut body = json!({ "error": e.message });
        if let Some(d) = e.delivery {
            body["delivery"] = json!(d);
        }
        if let Some(bind) = e.binding {
            body["binding"] = json!(bind);
        }
        (status, body)
    })?;
    let (state, d) = if q.state == "queued" {
        settled(shared, id, Duration::from_millis(SEND_WAIT_MS) + Duration::from_secs(5))
            .await
            .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, json!({ "error": format!("{e:#}") })))?
    } else {
        (q.state, q.disposition)
    };
    let maybe = |why: &str| {
        (
            StatusCode::BAD_GATEWAY,
            json!({
                "error": format!("{why}. It may have gone in: look at the pane. More messages to it wait until you resolve this one."),
                "delivery": id,
                "binding": b.binding_id,
            }),
        )
    };
    match (state.as_str(), d.as_ref().map(first_of)) {
        ("delivered", _) => {
            let mut v = json!({ "ok": true, "delivery": id, "binding": b.binding_id });
            if steer {
                v["steered"] = json!(true);
            }
            Ok(v)
        }
        ("refused", Some(DeliveryDisposition::Refused { readiness, screen })) => Err((StatusCode::CONFLICT, json!({ "error": refused_words(readiness, screen) }))),
        ("stale", _) => Err((StatusCode::CONFLICT, json!({ "error": "That agent moved on: a new session, or its pane closed. Nothing was typed." }))),
        ("resolved", _) => Err((StatusCode::CONFLICT, json!({ "error": "That message was resolved already." }))),
        (_, Some(DeliveryDisposition::Uncertain { why })) => Err(maybe(why.trim_end_matches('.'))),
        _ => Err(maybe("Its Mac hasn't said whether it went in")),
    }
}

// ---- answers -------------------------------------------------------------------------------

/// What an answer came to: `confirmed`, `stale`, `unavailable` or
/// `uncertain`, with why in words.
#[derive(Clone, Debug, PartialEq)]
pub struct Answered {
    pub result: &'static str,
    pub why: Option<String>,
    /// The prompt went away after its key.
    pub cleared: bool,
}

impl Answered {
    fn new(result: &'static str, why: impl Into<String>) -> Self {
        Answered { result, why: Some(why.into()), cleared: false }
    }

    /// Its status and body: 200 confirmed or unavailable, 409 stale, 502
    /// uncertain.
    pub fn response(&self, nonce: DeliveryId) -> (StatusCode, Value) {
        let mut v = json!({ "result": self.result, "nonce": nonce });
        if let Some(w) = &self.why {
            v["why"] = json!(w);
        }
        match self.result {
            "confirmed" => {
                v["cleared"] = json!(self.cleared);
                (StatusCode::OK, v)
            }
            "stale" => {
                v["error"] = json!(refuse(ErrorCode::StaleRevision, self.why.clone().unwrap_or_default()));
                (StatusCode::CONFLICT, v)
            }
            "uncertain" => {
                v["error"] = json!(refuse(ErrorCode::OutcomeUnknown, self.why.clone().unwrap_or_default()));
                (StatusCode::BAD_GATEWAY, v)
            }
            _ => (StatusCode::OK, v),
        }
    }
}

/// A worker's disposition of an answer, as the answer's result.
fn answered(state: &str, d: Option<&DeliveryDisposition>) -> Answered {
    match (state, d.map(first_of)) {
        ("delivered", Some(DeliveryDisposition::Delivered { started })) => Answered { result: "confirmed", why: None, cleared: *started },
        ("stale", _) => Answered::new("stale", "The prompt changed since you saw it, or was answered already. Nothing was sent."),
        ("refused", Some(DeliveryDisposition::Refused { screen, .. })) => {
            Answered::new("unavailable", screen.first().cloned().unwrap_or_else(|| "Wheelhouse can't answer that prompt. Answer it in Rex.".into()))
        }
        ("uncertain", Some(DeliveryDisposition::Uncertain { why })) => Answered::new("uncertain", why.clone()),
        _ => Answered::new("uncertain", "Its Mac hasn't said whether the key went in. Look at the pane before answering again."),
    }
}

/// An answer: replayed by its nonce; refused before anything is sent
/// for another generation (stale), a binding that's gone (stale), a worker
/// that's away or an agent whose prompts Wheelhouse doesn't answer
/// (unavailable). Else its row and its `Answer` in one commit, then the
/// worker's word, waited for up to `ANSWER_WAIT`: past that it's expired,
/// and uncertain.
pub async fn answer(shared: &Shared, b: BindingId, req: &AnswerRequest, shown: Shown) -> std::result::Result<Answered, ApiError> {
    if req.option.is_none() && req.option_label.is_some() {
        return Err(refuse(ErrorCode::Malformed, "Option label requires an option number."));
    }
    if let Some(n) = req.option {
        if !(1..=9).contains(&n) {
            return Err(refuse(ErrorCode::Malformed, format!("Option {n} must be between 1 and 9.")));
        }
        let lbl = req.option_label.as_deref().map(str::trim).unwrap_or("");
        if lbl.is_empty() || lbl.len() > crate::approve::MAX_OPTION_LABEL || !crate::approve::plain(Some(lbl)) {
            return Err(refuse(ErrorCode::Malformed, "That option label is missing or has hidden characters. Answer it in Rex."));
        }
    }
    let digest = match (req.option, req.option_label.as_deref()) {
        (Some(n), Some(lbl)) => Digest::of(format!("{}\n{}\n{n}\n{lbl}", req.prompt.as_str(), answer_kind(req.choice)).as_bytes()),
        _ => Digest::of(format!("{}\n{}", req.prompt.as_str(), answer_kind(req.choice)).as_bytes()),
    };
    let store_err = |e: anyhow::Error| {
        let api = refuse(ErrorCode::Unavailable, "Wheelhouse couldn't keep that answer just now. Nothing was sent.");
        say!("bindings: an answer failed ({}): {e:#}", api.correlation);
        api
    };
    let (queued, wait) = {
        let mut core = shared.lock();
        let replay = row(core.store.conn(), req.nonce).map_err(store_err)?;
        match replay {
            Some(r) if r.binding != b || r.generation != req.generation || r.text_digest != digest.as_str() => {
                return Err(refuse(ErrorCode::RequestConflict, "That nonce was used for another answer."));
            }
            // The same tap again: the first one's word, when it comes.
            Some(_) => {
                let waking = target(&core, b, Some(req.generation)).ok().and_then(Result::ok).is_some_and(|t| t.wake_provider.is_some());
                (false, if waking { answer_wake_wait() } else { answer_wait() })
            }
            None => {
                let t = match target(&core, b, Some(req.generation)).map_err(store_err)? {
                    Ok(t) => t,
                    Err(NotLive::Missing) => return Err(refuse(ErrorCode::NotFound, format!("No binding {b}."))),
                    Err(NotLive::Generation(now)) => {
                        return Ok(Answered::new("stale", format!("That pane's agent moved on to generation {now} since you saw the prompt. Nothing was sent.")));
                    }
                    Err(NotLive::Gone(why)) => return Ok(Answered::new("stale", format!("{why} Nothing was sent."))),
                    Err(NotLive::NotDriven(why)) | Err(NotLive::Away(why)) => return Ok(Answered::new("unavailable", why)),
                };
                if !crate::approve::answers(&t.app) {
                    return Ok(Answered::new("unavailable", format!("Wheelhouse doesn't answer {}'s prompts yet. Answer it in Rex.", crate::mirror::app_name(&t.app))));
                }
                // Fill Shown {record, words, option, option_label} from control::live / request.
                let mut shown = shown;
                if shown.record.is_none()
                    && shown.words.is_none()
                    && let Some(p) = core.live.get(b).and_then(|v| v.prompt).filter(|p| p.digest == req.prompt)
                {
                    shown.record = Some(p.record);
                    shown.words = p.words;
                }
                if shown.option.is_none() {
                    shown.option = req.option;
                }
                if shown.option_label.is_none() {
                    shown.option_label = req.option_label.clone();
                }
                let (ttl_ms, wait) = if t.wake_provider.is_some() { (ANSWER_WAKE_TTL_MS, answer_wake_wait()) } else { (ANSWER_TTL_MS, answer_wait()) };
                let a = Answer {
                    nonce: req.nonce,
                    binding: b,
                    generation: req.generation,
                    prompt: req.prompt.clone(),
                    choice: req.choice,
                    option: req.option,
                    option_label: req.option_label.clone(),
                    issued_at_ms: crate::time::unix_ms().max(0) as u64,
                    ttl_ms,
                };
                let at = core.clock.wall();
                let wake_provider = core
                    .store
                    .write(|tx| {
                        insert(tx.conn(), req.nonce, b, req.generation, answer_kind(req.choice), digest.as_str(), "queued", None, Some(req.prompt.as_str()))?;
                        cs::outbox_push(tx.conn(), &t.principal, Lane::Input, Some(t.binding.attempt_ref()), None, Command::Answer(a), &at)?;
                        if t.wake_provider.is_some() { super::providers::wake_sandbox(tx.conn(), t.binding.worker_id, &at) } else { Ok(None) }
                    })
                    .map_err(store_err)?;
                shown_put(req.nonce, shown);
                poke(&core, &t.principal);
                if let Some(p) = wake_provider {
                    poke(&core, &cs::provider_principal(p));
                    core.runs.changed(t.binding.run_id);
                    core.live_changed_for(std::slice::from_ref(&t.docket));
                }
                // Expired on time even when this caller goes away first (a
                // phone's request timed out): never pressed late.
                let (sh, id) = (shared.clone(), req.nonce);
                tokio::spawn(async move {
                    tokio::time::sleep(wait).await;
                    if let Err(e) = expire(&sh, id) {
                        say!("bindings: answer {id} couldn't be expired: {e:#}");
                    }
                });
                (true, wait)
            }
        }
    };
    let (state, d) = settled(shared, req.nonce, wait).await.map_err(store_err)?;
    if state == "queued" && queued {
        // Not heard of in time: it can't be pressed late (no
        // approval waits in an outbox).
        expire(shared, req.nonce).map_err(store_err)?;
    }
    Ok(answered(&state, d.as_ref()))
}

// ---- the worker's word ------------------------------------------------------------------

/// A worker's `Delivered` (an event handled beside the transition table), in its batch's
/// transaction: the row of a delivery or answer to one of that worker's
/// bindings takes its disposition, unless it's settled already. A
/// confirmed answer writes its `approval` entry, and a confirmed message
/// notes its text on the docket's record as "from Wheelhouse" (Line 3).
/// Any other ID (another control plane's, an initial prompt's) changes nothing.
pub fn delivered(tx: &mut Tx<'_>, s: &mut Signer<'_>, _live: &super::live::Bindings, worker: WorkerId, id: DeliveryId, disp: &DeliveryDisposition) -> Result<()> {
    let c = tx.conn();
    let Some(r) = row(c, id)? else { return Ok(()) };
    let (b, adopted_docket) = match cs::binding(c, r.binding)? {
        Some(b) => (b, None),
        None => match adopted_binding_row(c, r.binding)? {
            Some((b, docket, _, _)) => (b, Some(docket)),
            None => return Ok(()),
        },
    };
    if b.worker_id != worker || !matches!(r.state.as_str(), "queued" | "expired") {
        return Ok(());
    }
    let first = first_of(disp);
    c.execute(
        "UPDATE exec_deliveries SET state = ?2, disposition = ?3, updated_at = ?4 WHERE delivery_id = ?1",
        params![id.hex(), state_of(first), serde_json::to_string(first)?, crate::time::now_ms()],
    )?;
    let docket_and_run = match adopted_docket {
        Some(d) => Some((d, b.run_id, None)),
        None => cs::run(c, b.run_id)?.map(|run| (run.docket, run.run_id, Some(b.n))),
    };
    if is_answer(&r.kind)
        && let DeliveryDisposition::Delivered { started } = first
        && let Some((docket, run_id, opt_n)) = docket_and_run
    {
        let label: String = c.query_row("SELECT label FROM exec_workers WHERE worker_id = ?1", [worker.hex()], |r| r.get(0)).unwrap_or_default();
        let shown = shown_take(id).unwrap_or_default();
        let mut data = json!({
            "decision": r.kind, "by": shown.by.unwrap_or_else(|| json!("unknown")), "kind": "permission", "block": b.block, "binding": b.binding_id,
            "generation": b.generation, "worker": label, "nonce": id, "cleared": started,
        });
        if let Some(prompt) = r.text.as_deref().filter(|s| !s.is_empty()) {
            data["prompt"] = json!(prompt);
        }
        // The app showed a prompt with no words: the record says so.
        if shown.record.is_some() && shown.words.is_none() {
            data["wordless"] = json!(true);
        }
        if let Some(rec) = shown.record {
            data["record"] = json!(rec);
        }
        if let Some(opt) = shown.option {
            data["option"] = json!(opt);
        }
        if let Some(lbl) = shown.option_label {
            data["option_label"] = json!(lbl);
        }
        record_outbox::write(tx, s, RunEntry { docket: &docket, kind: "approval", body: shown.words, data, blobs: Vec::new(), run: run_id, n: opt_n })?;
    } else if !is_answer(&r.kind) && r.kind != "initial_prompt" && matches!(first, DeliveryDisposition::Delivered { .. }) {
        if r.noted.as_deref() == Some("hook") {
            tx.conn().execute("UPDATE exec_deliveries SET noted = 'both' WHERE delivery_id = ?1", [id.hex()])?;
        } else if r.noted.is_none()
            && let Some(raw) = r.text.as_deref()
            && let text = raw.trim()
            && !text.is_empty()
            && let Some((docket, _, _)) = docket_and_run
            && s.writable(tx, &docket).is_ok()
        {
            let data = json!({
                "via": "prompt",
                "session": b.agent_session,
                "block": b.block,
                "from": "wheelhouse",
                "binding": b.binding_id,
                "delivery": id,
            });
            let st = s.sign(tx, &docket, "note", &crate::hub::Who::Owner, Some(text.to_string()), data, Vec::new())?;
            tx.append_staged(&st)?;
            let untitled = tx.state(&docket)?.is_some_and(|st| st.title_source == "pane");
            if untitled && let Some(title) = crate::agents::title_from(text) {
                let st = s.sign(tx, &docket, "set", &crate::hub::Who::Hub, None, json!({ "title": title, "title_source": "prompt" }), Vec::new())?;
                tx.append_staged(&st)?;
            }
            tx.conn().execute("UPDATE exec_deliveries SET noted = 'delivered' WHERE delivery_id = ?1", [id.hex()])?;
        }
    }
    Ok(())
}

// ---- interactive RPCs (screen, picker, pick, focus) -----------------------------------------

fn rpc_target(core: &mut Core, b: BindingId) -> std::result::Result<(Target, Value), ApiError> {
    let t = match target(core, b, None).map_err(|e| refuse(ErrorCode::Unavailable, format!("{e:#}")))? {
        Ok(t) => t,
        Err(NotLive::Missing) => return Err(refuse(ErrorCode::NotFound, format!("No binding {b}."))),
        Err(NotLive::Generation(now)) => return Err(refuse(ErrorCode::StaleRevision, format!("That binding moved to generation {now}."))),
        Err(NotLive::Gone(why)) => return Err(refuse(ErrorCode::InvalidState, why)),
        Err(NotLive::NotDriven(why)) => return Err(refuse(ErrorCode::InvalidState, why)),
        Err(NotLive::Away(why)) => return Err(refuse(ErrorCode::Unavailable, why)),
    };
    if t.wake_provider.is_some() {
        let at = core.clock.wall();
        let woken = core.store.write(|tx| super::providers::wake_sandbox(tx.conn(), t.binding.worker_id, &at)).map_err(|e| refuse(ErrorCode::Unavailable, format!("{e:#}")))?;
        if let Some(p) = woken {
            poke(core, &cs::provider_principal(p));
            core.runs.changed(t.binding.run_id);
            core.live_changed_for(std::slice::from_ref(&t.docket));
        }
        let mut api = refuse(ErrorCode::Unavailable, format!("{}'s sandbox is waking up. Try again in a few seconds.", t.alias));
        api.retry_after_ms = Some(3000);
        return Err(api);
    }
    let live =
        super::live::active_remotes(core.store.conn(), &core.live).ok().and_then(|all| all.into_iter().find(|r| r.binding == b).map(|r| r.docket_json())).unwrap_or(Value::Null);
    Ok((t, live))
}

/// Whether `worker` has negotiated `feature` on its current link.
pub fn worker_supports_feature(core: &Core, worker: WorkerId, feature: &str) -> bool {
    cs::principal_features(core.store.conn(), &cs::worker_principal(worker)).ok().is_some_and(|f| f.contains(feature))
}

/// Capture the pane screen of binding `b` via `"interactive.v1"` (or `"terminal.v1"` for `format = Some("vt")`) RPC.
pub async fn screen(shared: &Shared, b: BindingId, lines: usize) -> std::result::Result<Value, ApiError> {
    screen_with_format(shared, b, lines, None).await
}

/// Capture the pane screen of binding `b` in `"text"` (default) or `"vt"` (ANSI color) format.
pub async fn screen_with_format(shared: &Shared, b: BindingId, lines: usize, format: Option<&str>) -> std::result::Result<Value, ApiError> {
    let wire_format = match format {
        None | Some("text") => None,
        Some("vt") => Some("vt".to_string()),
        Some(other) => return Err(refuse(ErrorCode::Malformed, format!("Unknown screen capture format {other:?}."))),
    };
    let (t, live) = rpc_target(&mut shared.lock(), b)?;
    let mut payload = super::rpc::call(
        shared,
        t.binding.worker_id,
        crate::execution::wire::RpcRequest::CaptureScreen { binding: b, lines: lines.clamp(1, 600), format: wire_format },
        super::rpc::DEFAULT_TIMEOUT,
    )
    .await?;
    if let Some(o) = payload.as_object_mut() {
        o.insert("binding".into(), json!(b));
        o.insert("live".into(), live);
        o.insert("remote".into(), json!(true));
    }
    Ok(payload)
}

/// Write raw terminal input bytes into remote binding `b` (`terminal.v1`).
/// Uses the fast-path live terminal WebSocket when one is attached for `b`,
/// falling back cleanly to `RpcRequest::TerminalWrite` over `/worker/v1/exchange`.
pub async fn terminal_write(shared: &Shared, b: BindingId, data: &str) -> std::result::Result<Value, ApiError> {
    if data.is_empty() {
        return Err(refuse(ErrorCode::Malformed, "empty terminal input"));
    }
    if data.len() > crate::server::MAX_TERMINAL_INPUT {
        return Err(refuse(ErrorCode::Malformed, "terminal input chunk is too large"));
    }
    let (t, streams) = {
        let mut core = shared.lock();
        let (t, _) = rpc_target(&mut core, b)?;
        (t, core.terminal_streams.clone())
    };
    match streams.try_fast_input(t.binding.worker_id, b, data).await {
        super::terminal::FastInputOutcome::Sent => {
            return Ok(json!({ "ok": true, "binding": b, "via": "ws" }));
        }
        super::terminal::FastInputOutcome::WorkerError(msg) => {
            return Err(refuse(ErrorCode::InvalidState, msg));
        }
        super::terminal::FastInputOutcome::NoStream => {}
    }
    let mut payload =
        super::rpc::call(shared, t.binding.worker_id, crate::execution::wire::RpcRequest::TerminalWrite { binding: b, data: data.to_string() }, super::rpc::DEFAULT_TIMEOUT)
            .await?;
    streams.poke_poll(b);
    if let Some(o) = payload.as_object_mut() {
        o.insert("binding".into(), json!(b));
    }
    Ok(payload)
}

/// Press validated interactive terminal keys into remote binding `b` (`terminal.v1`).
pub async fn send_keys(shared: &Shared, b: BindingId, keys: Vec<String>) -> std::result::Result<Value, ApiError> {
    let valid = crate::server::validate_terminal_keys(&keys).map_err(|e| refuse(ErrorCode::Malformed, e))?;
    let (t, streams) = {
        let mut core = shared.lock();
        let (t, _) = rpc_target(&mut core, b)?;
        (t, core.terminal_streams.clone())
    };
    let mut payload = super::rpc::call(shared, t.binding.worker_id, crate::execution::wire::RpcRequest::SendKeys { binding: b, keys: valid }, super::rpc::DEFAULT_TIMEOUT).await?;
    streams.poke_poll(b);
    shared.lock().live_changed();
    if let Some(o) = payload.as_object_mut() {
        o.insert("binding".into(), json!(b));
    }
    Ok(payload)
}

/// Read the question picker currently displayed in binding `b`'s pane via `"interactive.v1"` RPC.
pub async fn read_picker(shared: &Shared, b: BindingId) -> std::result::Result<Value, ApiError> {
    let (t, live) = rpc_target(&mut shared.lock(), b)?;
    let mut payload = super::rpc::call(shared, t.binding.worker_id, crate::execution::wire::RpcRequest::ReadPicker { binding: b }, super::rpc::DEFAULT_TIMEOUT).await?;
    if let Some(o) = payload.as_object_mut() {
        o.insert("binding".into(), json!(b));
        o.insert("live".into(), live);
        o.insert("remote".into(), json!(true));
    }
    Ok(payload)
}

/// Answer the question picker on binding `b` via `"interactive.v1"` RPC and
/// record the `approval` entry on the docket's record whenever anything went in.
pub async fn pick(shared: &Shared, b: BindingId, act: &crate::picker::Act) -> std::result::Result<Value, ApiError> {
    let (t, _) = rpc_target(&mut shared.lock(), b)?;
    let raw_act = serde_json::to_value(act).map_err(|e| refuse(ErrorCode::Malformed, format!("Invalid picker action: {e}")))?;
    let mut payload = match super::rpc::call(shared, t.binding.worker_id, crate::execution::wire::RpcRequest::Pick { binding: b, act: raw_act }, Duration::from_secs(15)).await {
        Ok(v) => v,
        Err(e) if e.code == ErrorCode::Unavailable && e.retry_after_ms.is_some() => return Err(e),
        Err(e) if e.code == ErrorCode::Unavailable => {
            return Err(refuse(ErrorCode::OutcomeUnknown, format!("{} Look at the pane before answering again.", e.message)));
        }
        Err(e) => return Err(e),
    };
    let meta = payload.as_object_mut().and_then(|o| o.remove("record_meta"));
    let recorded = if let Some(m) = meta {
        let mut core = shared.lock();
        let owner = core.owner.clone();
        let worker_label: String =
            core.store.conn().query_row("SELECT label FROM exec_workers WHERE worker_id = ?1", [t.binding.worker_id.hex()], |r| r.get(0)).unwrap_or_default();
        let body = m["body"].as_str().map(str::to_string);
        let data = json!({
            "decision": "answer",
            "by": owner,
            "kind": "question",
            "action": m["action"],
            "question": m["question"],
            "choice": m["choice"],
            "keys": m["keys"],
            "partial": m["partial"],
            "block": m["block"],
            "binding": b,
            "generation": t.binding.generation,
            "worker": worker_label,
        });
        match core.commit(&[crate::hub::Who::Hub, crate::hub::Who::Owner], |tx, s| {
            record_outbox::write(tx, s, RunEntry { docket: &t.docket, kind: "approval", body, data, blobs: Vec::new(), run: t.binding.run_id, n: Some(t.binding.n) })?;
            Ok(())
        }) {
            Ok(_) => true,
            Err(e) => {
                say!("{}: remote picker answer went in, but wasn't recorded: {e:#}", t.docket);
                false
            }
        }
    } else {
        false
    };
    if payload["partial"] == true {
        let msg = payload["error"].as_str().unwrap_or("Only part of that went in. Look at the pane before answering again.");
        return Err(refuse(ErrorCode::OutcomeUnknown, msg));
    }
    if let Some(o) = payload.as_object_mut() {
        o.insert("recorded".into(), json!(recorded));
        o.insert("binding".into(), json!(b));
    }
    Ok(payload)
}

/// Focus binding `b`'s pane on its worker's Rex via `"interactive.v1"` RPC.
pub async fn focus(shared: &Shared, b: BindingId) -> std::result::Result<Value, ApiError> {
    let (t, _) = rpc_target(&mut shared.lock(), b)?;
    let _ = super::rpc::call(shared, t.binding.worker_id, crate::execution::wire::RpcRequest::FocusPane { binding: b }, super::rpc::DEFAULT_TIMEOUT).await?;
    Ok(json!({ "ok": true, "binding": b }))
}

// ---- routes ---------------------------------------------------------------------------------

/// `/api/v1/bindings/*`, on the hub's own listeners and checks.
pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/v1/bindings/{binding}/deliveries", post(deliveries_post))
        .route("/api/v1/bindings/{binding}/deliveries/{delivery}", get(deliveries_get))
        .route("/api/v1/bindings/{binding}/deliveries/{delivery}/resolve", post(deliveries_resolve))
        .route("/api/v1/bindings/{binding}/answer", post(answer_post))
        .route("/api/v1/bindings/{binding}/screen", get(screen_get))
        .route("/api/v1/bindings/{binding}/picker", get(picker_get))
        .route("/api/v1/bindings/{binding}/pick", post(pick_post))
        .route("/api/v1/bindings/{binding}/focus", post(focus_post))
}

#[derive(Deserialize)]
struct ScreenQuery {
    #[serde(default)]
    lines: Option<usize>,
    #[serde(default)]
    format: Option<String>,
}

async fn screen_get(State(shared): State<Shared>, Path(binding): Path<String>, Query(q): Query<ScreenQuery>) -> Response {
    let b = match ids(&binding, None) {
        Ok((b, _)) => b,
        Err(e) => return error(e),
    };
    match screen_with_format(&shared, b, q.lines.unwrap_or(400), q.format.as_deref()).await {
        Ok(v) => (StatusCode::OK, Json(v)).into_response(),
        Err(e) => error(e),
    }
}

async fn picker_get(State(shared): State<Shared>, Path(binding): Path<String>) -> Response {
    let b = match ids(&binding, None) {
        Ok((b, _)) => b,
        Err(e) => return error(e),
    };
    match read_picker(&shared, b).await {
        Ok(v) => (StatusCode::OK, Json(v)).into_response(),
        Err(e) => error(e),
    }
}

async fn pick_post(State(shared): State<Shared>, Path(binding): Path<String>, bytes: Bytes) -> Response {
    let (b, act) = match ids(&binding, None).and_then(|(b, _)| Ok((b, body::<crate::picker::Act>(&bytes)?))) {
        Ok(r) => r,
        Err(e) => return error(e),
    };
    match pick(&shared, b, &act).await {
        Ok(v) => (StatusCode::OK, Json(v)).into_response(),
        Err(e) => error(e),
    }
}

async fn focus_post(State(shared): State<Shared>, Path(binding): Path<String>) -> Response {
    let b = match ids(&binding, None) {
        Ok((b, _)) => b,
        Err(e) => return error(e),
    };
    match focus(&shared, b).await {
        Ok(v) => (StatusCode::OK, Json(v)).into_response(),
        Err(e) => error(e),
    }
}

fn error(e: ApiError) -> Response {
    let status = StatusCode::from_u16(e.code.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(json!({ "error": e }))).into_response()
}

fn body<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> std::result::Result<T, ApiError> {
    serde_json::from_slice(bytes).map_err(|e| refuse(ErrorCode::Malformed, format!("That body doesn't read: {e}.")))
}

fn ids(binding: &str, delivery: Option<&str>) -> std::result::Result<(BindingId, Option<DeliveryId>), ApiError> {
    let b = BindingId::parse(binding).map_err(|e| refuse(ErrorCode::Malformed, format!("{e}")))?;
    let d = delivery.map(DeliveryId::parse).transpose().map_err(|e| refuse(ErrorCode::Malformed, format!("{e}")))?;
    Ok((b, d))
}

async fn deliveries_post(State(shared): State<Shared>, Path(binding): Path<String>, bytes: Bytes) -> Response {
    let r = ids(&binding, None).and_then(|(b, _)| Ok((b, body::<DeliveryRequest>(&bytes)?))).and_then(|(b, req)| deliver(&shared, b, &req));
    match r {
        Ok(q) => {
            let mut res = (StatusCode::ACCEPTED, Json(q.body())).into_response();
            if q.replayed {
                res.headers_mut().insert("x-wh-replayed", HeaderValue::from_static("true"));
            }
            res
        }
        Err(e) => error(e),
    }
}

async fn deliveries_get(State(shared): State<Shared>, Path((binding, delivery)): Path<(String, String)>) -> Response {
    let (b, d) = match ids(&binding, Some(&delivery)) {
        Ok((b, Some(d))) => (b, d),
        Ok(_) => unreachable!(),
        Err(e) => return error(e),
    };
    let r = read_one(shared.lock().store.conn(), d);
    match r {
        Ok(Some(v)) if v["binding"] == json!(b) => (StatusCode::OK, Json(v)).into_response(),
        Ok(_) => error(refuse(ErrorCode::NotFound, format!("No delivery {d} to that binding."))),
        Err(e) => error(refuse(ErrorCode::Unavailable, format!("{e:#}"))),
    }
}

async fn deliveries_resolve(State(shared): State<Shared>, Path((binding, delivery)): Path<(String, String)>) -> Response {
    match ids(&binding, Some(&delivery)).and_then(|(b, d)| resolve(&shared, b, d.expect("given"))) {
        Ok(v) => (StatusCode::OK, Json(v)).into_response(),
        Err(e) => error(e),
    }
}

async fn answer_post(State(shared): State<Shared>, Path(binding): Path<String>, bytes: Bytes) -> Response {
    let req = match ids(&binding, None).and_then(|(b, _)| Ok((b, body::<AnswerRequest>(&bytes)?))) {
        Ok(r) => r,
        Err(e) => return error(e),
    };
    let by = json!(shared.lock().owner.clone());
    match answer(&shared, req.0, &req.1, Shown { by: Some(by), ..Default::default() }).await {
        Ok(a) => {
            let (status, v) = a.response(req.1.nonce);
            (status, Json(v)).into_response()
        }
        Err(e) => error(e),
    }
}

#[cfg(test)]
mod r2;
#[cfg(test)]
mod t11;
#[cfg(test)]
pub(crate) mod tests;
