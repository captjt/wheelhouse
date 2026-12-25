//! The effect ledger:
//!
//! - [`EDGES`] and [`step`]: the pure effect state machine table (E1 to E14,
//!   including E5c, E5i, E7d, E10p, E12, E13, E14) with an exhaustive walk test.
//! - Controller entry points: [`propose`], [`authorize`] (authorizing whole
//!   chains in one transaction), [`invalidate`] (cascading `parent_failed`),
//!   [`deny`], [`resolve`], [`retry_in`], and [`settled`].
//! - Owner API routes ([`routes`]): `GET /api/v1/effects`,
//!   `GET /api/v1/effects/{effect}`, and `POST /api/v1/effects/{effect}/commands`.
//!
//! Every record entry (`observed {what: "effect"}`) goes through
//! `record_outbox::write`, so entries queue while a docket's pen is away.
//! Every parent confirmation calls `control::store::resolve_children`
//! in the same transaction. Every write of `absent_at` or
//! `absence_proved_at` raises `revision`.

#![allow(clippy::result_large_err)]

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get as axum_get, post};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Digest as _;
use tokio::sync::{Notify, watch};

use super::accept::api_error;
use super::hooks;
use super::record_outbox::{self, RunEntry, Written};
use super::store as cs;
use super::views;
use crate::execution::codes::{ApiError, ErrorCode, ReasonCode};
use crate::execution::effect::{Basis, BasisKind, EffectKind, EffectState, EffectView, MAX_SENDS, ParentRef, Payload, PrRef, ProviderReceipt, effect_marker};
use crate::execution::ids::{CommandId, Digest, EffectId, GitOid, Id128, RunId};
use crate::hub::{Shared, Signer, Unwritable, Who};
use crate::store::Tx;

// ---- State machine table -----------------------------------------------------------------

/// Who drives an effect transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EffectActor {
    Controller,
    Owner,
    Publisher,
    Control,
}

impl EffectActor {
    pub const ALL: [EffectActor; 4] = [EffectActor::Controller, EffectActor::Owner, EffectActor::Publisher, EffectActor::Control];
}

/// The trigger of an effect transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EffectOn {
    Propose,
    Authorize,
    Deny,
    Invalidate,
    Send,
    Found,
    Stale,
    Sent,
    Refused,
    Deferred,
    Lost,
    Restarted,
    Absent,
    Resolve,
    Restored,
    Retry,
}

impl EffectOn {
    pub const ALL: [EffectOn; 16] = [
        EffectOn::Propose,
        EffectOn::Authorize,
        EffectOn::Deny,
        EffectOn::Invalidate,
        EffectOn::Send,
        EffectOn::Found,
        EffectOn::Stale,
        EffectOn::Sent,
        EffectOn::Refused,
        EffectOn::Deferred,
        EffectOn::Lost,
        EffectOn::Restarted,
        EffectOn::Absent,
        EffectOn::Resolve,
        EffectOn::Restored,
        EffectOn::Retry,
    ];
}

/// Every named row of the effect state machine's table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EffectEdge {
    E1,
    E2,
    E3,
    E4,
    E5,
    E5c,
    E5i,
    E6,
    E7,
    E7d,
    E8,
    E9,
    E10,
    E10p,
    E11,
    E12Confirmed,
    E12Failed,
    E13,
    E14,
}

impl EffectEdge {
    pub const ALL: [EffectEdge; 19] = [
        EffectEdge::E1,
        EffectEdge::E2,
        EffectEdge::E3,
        EffectEdge::E4,
        EffectEdge::E5,
        EffectEdge::E5c,
        EffectEdge::E5i,
        EffectEdge::E6,
        EffectEdge::E7,
        EffectEdge::E7d,
        EffectEdge::E8,
        EffectEdge::E9,
        EffectEdge::E10,
        EffectEdge::E10p,
        EffectEdge::E11,
        EffectEdge::E12Confirmed,
        EffectEdge::E12Failed,
        EffectEdge::E13,
        EffectEdge::E14,
    ];
}

/// What a lookup produced for `effects::step`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LookupFact {
    Found,
    ProvedAbsent,
    Failed,
}

impl LookupFact {
    pub const ALL: [LookupFact; 3] = [LookupFact::Found, LookupFact::ProvedAbsent, LookupFact::Failed];
}

/// Owner target for E12 (`resolve`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolveAs {
    Confirmed,
    Failed,
}

impl ResolveAs {
    pub const ALL: [ResolveAs; 2] = [ResolveAs::Confirmed, ResolveAs::Failed];
}

/// Facts read by `effects::step`'s guards.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EffectFacts {
    pub lookup: LookupFact,
    pub preconditions: bool,
    pub sends: u32,
    pub has_basis: bool,
    pub current_gen: bool,
    pub ready_to_send: bool,
    pub resolve_as: ResolveAs,
    pub absence_proved: bool,
}

impl Default for EffectFacts {
    fn default() -> Self {
        Self {
            lookup: LookupFact::Failed,
            preconditions: true,
            sends: 0,
            has_basis: false,
            current_gen: true,
            ready_to_send: true,
            resolve_as: ResolveAs::Confirmed,
            absence_proved: false,
        }
    }
}

/// Guard predicate for an edge row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EffectGuard {
    Always,
    HasBasis,
    NotSent,
    ReadyAbsentPreconditions,
    LookupFound,
    PreconditionsBroken,
    CurrentGen,
    AbsentResendWithBasis,
    AbsentResendNoBasis,
    AbsentPreconditionsBroken,
    ResolveConfirmed,
    ResolveFailed,
    RetryAtCapProved,
}

impl EffectGuard {
    pub fn holds(self, f: &EffectFacts) -> bool {
        match self {
            EffectGuard::Always => true,
            EffectGuard::HasBasis => f.has_basis,
            EffectGuard::NotSent => f.sends == 0,
            EffectGuard::ReadyAbsentPreconditions => f.ready_to_send && f.lookup == LookupFact::ProvedAbsent && f.preconditions,
            EffectGuard::LookupFound => f.lookup == LookupFact::Found,
            EffectGuard::PreconditionsBroken => !f.preconditions,
            EffectGuard::CurrentGen => f.current_gen,
            EffectGuard::AbsentResendWithBasis => f.lookup == LookupFact::ProvedAbsent && f.preconditions && f.sends < MAX_SENDS && f.has_basis,
            EffectGuard::AbsentResendNoBasis => f.lookup == LookupFact::ProvedAbsent && f.preconditions && f.sends < MAX_SENDS && !f.has_basis,
            EffectGuard::AbsentPreconditionsBroken => f.lookup == LookupFact::ProvedAbsent && !f.preconditions,
            EffectGuard::ResolveConfirmed => f.resolve_as == ResolveAs::Confirmed,
            EffectGuard::ResolveFailed => f.resolve_as == ResolveAs::Failed,
            EffectGuard::RetryAtCapProved => f.sends >= MAX_SENDS && f.absence_proved,
        }
    }
}

/// One row of the effect state machine's table.
#[derive(Clone, Copy, Debug)]
pub struct EdgeRow {
    pub edge: EffectEdge,
    pub from: &'static [Option<EffectState>],
    pub to: EffectState,
    pub on: EffectOn,
    pub actors: &'static [EffectActor],
    pub guard: EffectGuard,
}

use EffectActor::{Control, Controller, Owner, Publisher};
use EffectState::{Authorized, Confirmed, Denied, Failed, Invalidated, Proposed, Sending, Unknown};

/// The effect state machine's table as data (E1 to E14 with E5c, E5i, E7d, E10p, E12, E13, E14).
pub const EDGES: &[EdgeRow] = &[
    EdgeRow { edge: EffectEdge::E1, from: &[None], to: Proposed, on: EffectOn::Propose, actors: &[Controller, Owner], guard: EffectGuard::Always },
    EdgeRow { edge: EffectEdge::E2, from: &[Some(Proposed)], to: Authorized, on: EffectOn::Authorize, actors: &[Owner, Controller], guard: EffectGuard::HasBasis },
    EdgeRow { edge: EffectEdge::E3, from: &[Some(Proposed)], to: Denied, on: EffectOn::Deny, actors: &[Owner], guard: EffectGuard::Always },
    EdgeRow { edge: EffectEdge::E3, from: &[Some(Authorized)], to: Denied, on: EffectOn::Deny, actors: &[Owner], guard: EffectGuard::NotSent },
    EdgeRow {
        edge: EffectEdge::E4,
        from: &[Some(Proposed), Some(Authorized)],
        to: Invalidated,
        on: EffectOn::Invalidate,
        actors: &[Controller, Owner],
        guard: EffectGuard::Always,
    },
    EdgeRow { edge: EffectEdge::E5, from: &[Some(Authorized)], to: Sending, on: EffectOn::Send, actors: &[Publisher], guard: EffectGuard::ReadyAbsentPreconditions },
    EdgeRow { edge: EffectEdge::E5c, from: &[Some(Authorized)], to: Confirmed, on: EffectOn::Found, actors: &[Publisher], guard: EffectGuard::LookupFound },
    EdgeRow { edge: EffectEdge::E5i, from: &[Some(Authorized)], to: Invalidated, on: EffectOn::Stale, actors: &[Publisher], guard: EffectGuard::PreconditionsBroken },
    EdgeRow { edge: EffectEdge::E6, from: &[Some(Sending)], to: Confirmed, on: EffectOn::Sent, actors: &[Publisher], guard: EffectGuard::CurrentGen },
    EdgeRow { edge: EffectEdge::E7, from: &[Some(Sending)], to: Failed, on: EffectOn::Refused, actors: &[Publisher], guard: EffectGuard::CurrentGen },
    EdgeRow { edge: EffectEdge::E7d, from: &[Some(Sending)], to: Authorized, on: EffectOn::Deferred, actors: &[Publisher], guard: EffectGuard::CurrentGen },
    EdgeRow { edge: EffectEdge::E8, from: &[Some(Sending)], to: Unknown, on: EffectOn::Lost, actors: &[Publisher], guard: EffectGuard::CurrentGen },
    EdgeRow { edge: EffectEdge::E8, from: &[Some(Sending)], to: Unknown, on: EffectOn::Restarted, actors: &[Publisher], guard: EffectGuard::Always },
    EdgeRow { edge: EffectEdge::E9, from: &[Some(Unknown)], to: Confirmed, on: EffectOn::Found, actors: &[Publisher], guard: EffectGuard::LookupFound },
    EdgeRow { edge: EffectEdge::E10, from: &[Some(Unknown)], to: Authorized, on: EffectOn::Absent, actors: &[Publisher], guard: EffectGuard::AbsentResendWithBasis },
    EdgeRow { edge: EffectEdge::E10p, from: &[Some(Unknown)], to: Proposed, on: EffectOn::Absent, actors: &[Publisher], guard: EffectGuard::AbsentResendNoBasis },
    EdgeRow { edge: EffectEdge::E11, from: &[Some(Unknown)], to: Invalidated, on: EffectOn::Absent, actors: &[Publisher], guard: EffectGuard::AbsentPreconditionsBroken },
    EdgeRow { edge: EffectEdge::E12Confirmed, from: &[Some(Unknown)], to: Confirmed, on: EffectOn::Resolve, actors: &[Owner], guard: EffectGuard::ResolveConfirmed },
    EdgeRow { edge: EffectEdge::E12Failed, from: &[Some(Unknown)], to: Failed, on: EffectOn::Resolve, actors: &[Owner], guard: EffectGuard::ResolveFailed },
    EdgeRow { edge: EffectEdge::E13, from: &[Some(Authorized), Some(Sending)], to: Unknown, on: EffectOn::Restored, actors: &[Control], guard: EffectGuard::Always },
    EdgeRow { edge: EffectEdge::E14, from: &[Some(Unknown)], to: Failed, on: EffectOn::Retry, actors: &[Owner], guard: EffectGuard::RetryAtCapProved },
];

/// Outcome of a valid [`step`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EffectStep {
    pub edge: EffectEdge,
    pub to: EffectState,
}

/// Refusal from [`step`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepRefusal {
    NoEdge,
    AmbiguousEdge,
}

impl std::fmt::Display for StepRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StepRefusal::NoEdge => f.write_str("no_edge"),
            StepRefusal::AmbiguousEdge => f.write_str("ambiguous_edge"),
        }
    }
}

/// Evaluate the table for `(state, on, actor)` against `facts`.
pub fn step(state: Option<EffectState>, on: EffectOn, actor: EffectActor, facts: &EffectFacts) -> std::result::Result<EffectStep, StepRefusal> {
    let mut matched: Option<EffectStep> = None;
    for row in EDGES {
        if row.on == on && row.from.contains(&state) && row.actors.contains(&actor) && row.guard.holds(facts) {
            if matched.is_some() {
                return Err(StepRefusal::AmbiguousEdge);
            }
            matched = Some(EffectStep { edge: row.edge, to: row.to });
        }
    }
    matched.ok_or(StepRefusal::NoEdge)
}

// ---- Watches, wakeups, lookup history and retry handlers ---------------------------------

/// Process-wide watch channels so [`settled`] wakes immediately on commits.
fn watches() -> &'static Mutex<HashMap<EffectId, watch::Sender<u64>>> {
    static W: OnceLock<Mutex<HashMap<EffectId, watch::Sender<u64>>>> = OnceLock::new();
    W.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Subscribe to revision ticks for `e`.
pub fn watch_effect(e: EffectId) -> watch::Receiver<u64> {
    let mut map = watches().lock().unwrap_or_else(|x| x.into_inner());
    map.entry(e).or_insert_with(|| watch::channel(0).0).subscribe()
}

/// Wake any caller waiting in [`settled`] for `e`.
pub fn notify(e: EffectId) {
    let mut map = watches().lock().unwrap_or_else(|x| x.into_inner());
    if let Some(tx) = map.get(&e) {
        let next = *tx.borrow() + 1;
        let _ = tx.send(next);
        if tx.receiver_count() == 0 {
            map.remove(&e);
        }
    }
}

/// Shared wakeup signal for the publisher loop.
pub fn publisher_notify() -> Arc<Notify> {
    static N: OnceLock<Arc<Notify>> = OnceLock::new();
    N.get_or_init(|| Arc::new(Notify::new())).clone()
}

/// Wake the publisher loop after an authorization, lookup command, or retry.
pub fn wake_publisher() {
    publisher_notify().notify_one();
}

/// One lookup record kept for `GET /api/v1/effects/{effect}` (the last 10).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LookupRecord {
    pub at: String,
    pub found: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

const MAX_LOOKUPS_PER_EFFECT: usize = 10;
const MAX_LOOKUP_EFFECTS: usize = 2048;

struct LookupHistory {
    by_effect: HashMap<EffectId, VecDeque<LookupRecord>>,
    order: VecDeque<EffectId>,
}

fn lookup_history() -> &'static Mutex<LookupHistory> {
    static H: OnceLock<Mutex<LookupHistory>> = OnceLock::new();
    H.get_or_init(|| Mutex::new(LookupHistory { by_effect: HashMap::new(), order: VecDeque::new() }))
}

/// Record a lookup attempt for `effect` (capped to the last 10 per effect).
pub fn record_lookup(effect: EffectId, at: String, found: &'static str, detail: Option<String>) {
    let mut h = lookup_history().lock().unwrap_or_else(|x| x.into_inner());
    let is_new = !h.by_effect.contains_key(&effect);
    if is_new {
        if h.order.len() >= MAX_LOOKUP_EFFECTS
            && let Some(old) = h.order.pop_front()
        {
            h.by_effect.remove(&old);
        }
        h.order.push_back(effect);
    }
    let q = h.by_effect.entry(effect).or_default();
    if q.len() >= MAX_LOOKUPS_PER_EFFECT {
        q.pop_front();
    }
    q.push_back(LookupRecord { at, found: found.to_string(), detail });
}

/// The last 10 lookup attempts for `effect`, oldest first.
pub fn recent_lookups(effect: EffectId) -> Vec<LookupRecord> {
    let h = lookup_history().lock().unwrap_or_else(|x| x.into_inner());
    h.by_effect.get(&effect).map(|q| q.iter().cloned().collect()).unwrap_or_default()
}

/// Clear lookup history for `effect` (used in tests).
#[cfg(test)]
pub fn clear_lookups(effect: EffectId) {
    let mut h = lookup_history().lock().unwrap_or_else(|x| x.into_inner());
    h.by_effect.remove(&effect);
}

/// Controller callback for `POST /api/v1/effects/{effect}/commands {action: "retry"}`
/// so E14 and `v<n+1>` proposal commit in the same transaction.
pub trait RetryHandler: Send + Sync {
    /// Propose `v<n+1>` (`next_op_key`) for `old` inside `tx`, or return `Ok(None)`
    /// when the retry is queued asynchronously and clients should re-read effects.
    fn retry(&self, tx: &mut Tx<'_>, s: &mut Signer<'_>, old: &EffectView, next_op_key: &str, at: &str) -> Result<Option<EffectId>>;
}

fn retry_handlers() -> &'static RwLock<HashMap<String, Arc<dyn RetryHandler>>> {
    static R: OnceLock<RwLock<HashMap<String, Arc<dyn RetryHandler>>>> = OnceLock::new();
    R.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Register a controller's retry handler (`review`, `build`) at boot.
pub fn register_retry(controller: &'static str, handler: Arc<dyn RetryHandler>) {
    retry_handlers().write().expect("retry handlers lock poisoned").insert(controller.to_string(), handler);
}

/// Controller callback invoked in the same transaction after an owner command
/// (`authorize` or `resolve`) updates one of its effects.
pub trait OwnerCommandHook: Send + Sync {
    fn on_command(&self, tx: &mut Tx<'_>, row: &EffectRow, action: &str, resolve_as: Option<ResolveAs>, at: &str) -> Result<()>;
}

fn owner_command_hooks() -> &'static RwLock<HashMap<String, Arc<dyn OwnerCommandHook>>> {
    static H: OnceLock<RwLock<HashMap<String, Arc<dyn OwnerCommandHook>>>> = OnceLock::new();
    H.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Register a controller's owner-command hook (`build`, etc.) at boot.
pub fn register_owner_command(controller: &'static str, hook: Arc<dyn OwnerCommandHook>) {
    owner_command_hooks().write().expect("owner command hooks lock poisoned").insert(controller.to_string(), hook);
}

#[cfg(test)]
type OwnerHookOverrideMap = HashMap<String, Option<Arc<dyn OwnerCommandHook>>>;

#[cfg(test)]
fn scoped_owner_command_overrides() -> &'static RwLock<OwnerHookOverrideMap> {
    static O: OnceLock<RwLock<OwnerHookOverrideMap>> = OnceLock::new();
    O.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Look up a controller's registered owner-command hook.
pub fn owner_command_hook(controller: &str) -> Option<Arc<dyn OwnerCommandHook>> {
    #[cfg(test)]
    if let Some(over) = scoped_owner_command_overrides().read().expect("owner command overrides lock poisoned").get(controller) {
        return over.clone();
    }
    owner_command_hooks().read().expect("owner command hooks lock poisoned").get(controller).cloned()
}

#[cfg(test)]
pub(crate) fn has_scoped_owner_command_override(controller: &str) -> bool {
    scoped_owner_command_overrides().read().expect("owner command overrides lock poisoned").contains_key(controller)
}

#[cfg(test)]
type RetryOverrideMap = HashMap<String, Option<Arc<dyn RetryHandler>>>;

#[cfg(test)]
fn scoped_retry_overrides() -> &'static RwLock<RetryOverrideMap> {
    static O: OnceLock<RwLock<RetryOverrideMap>> = OnceLock::new();
    O.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Look up a controller's registered retry handler.
pub fn retry_handler(controller: &str) -> Option<Arc<dyn RetryHandler>> {
    #[cfg(test)]
    if let Some(over) = scoped_retry_overrides().read().expect("retry overrides lock poisoned").get(controller) {
        return over.clone();
    }
    retry_handlers().read().expect("retry handlers lock poisoned").get(controller).cloned()
}

#[cfg(test)]
fn retry_test_lock() -> &'static tokio::sync::Mutex<()> {
    static L: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    L.get_or_init(|| tokio::sync::Mutex::new(()))
}

#[cfg(test)]
pub(crate) struct RetryHandlerGuard {
    _lock: tokio::sync::MutexGuard<'static, ()>,
    controller: String,
    prev: Option<Option<Arc<dyn RetryHandler>>>,
    owner_prev: Option<Option<Option<Arc<dyn OwnerCommandHook>>>>,
}

#[cfg(test)]
impl RetryHandlerGuard {
    /// Also install a test-scoped owner-command hook for this guard's controller
    /// (taking precedence over the process-global map) and restore it on drop.
    pub(crate) fn with_owner_command(mut self, hook: Arc<dyn OwnerCommandHook>) -> Self {
        let prev = scoped_owner_command_overrides().write().expect("owner command overrides lock poisoned").insert(self.controller.clone(), Some(hook));
        self.owner_prev = Some(prev);
        self
    }
}

#[cfg(test)]
impl Drop for RetryHandlerGuard {
    fn drop(&mut self) {
        let mut map = scoped_retry_overrides().write().expect("retry overrides lock poisoned");
        match self.prev.take() {
            Some(v) => {
                map.insert(self.controller.clone(), v);
            }
            None => {
                map.remove(&self.controller);
            }
        }
        if let Some(oprev) = self.owner_prev.take() {
            let mut omap = scoped_owner_command_overrides().write().expect("owner command overrides lock poisoned");
            match oprev {
                Some(v) => {
                    omap.insert(self.controller.clone(), v);
                }
                None => {
                    omap.remove(&self.controller);
                }
            }
        }
    }
}

/// Register a test-scoped controller retry handler that takes precedence over
/// the process-global registry (immune to concurrent unguarded `register_retry`
/// calls) and restores the previous override on drop.
#[cfg(test)]
pub(crate) async fn scoped_retry_handler(controller: &str, handler: Arc<dyn RetryHandler>) -> RetryHandlerGuard {
    let lock = retry_test_lock().lock().await;
    let prev = scoped_retry_overrides().write().expect("retry overrides lock poisoned").insert(controller.to_string(), Some(handler));
    RetryHandlerGuard { _lock: lock, controller: controller.to_string(), prev, owner_prev: None }
}

/// Serialize a test that calls boot-time registration (`register_effect_hooks`,
/// `register_hooks`) and restore the process-global registries on drop.
#[cfg(test)]
pub(crate) struct RetryRegistryGuard {
    _lock: tokio::sync::MutexGuard<'static, ()>,
    snapshot: HashMap<String, Arc<dyn RetryHandler>>,
    owner_snapshot: HashMap<String, Arc<dyn OwnerCommandHook>>,
}

#[cfg(test)]
impl Drop for RetryRegistryGuard {
    fn drop(&mut self) {
        let mut map = retry_handlers().write().expect("retry handlers lock poisoned");
        *map = std::mem::take(&mut self.snapshot);
        let mut omap = owner_command_hooks().write().expect("owner command hooks lock poisoned");
        *omap = std::mem::take(&mut self.owner_snapshot);
    }
}

#[cfg(test)]
pub(crate) async fn guard_retry_registry() -> RetryRegistryGuard {
    let lock = retry_test_lock().lock().await;
    let snapshot = retry_handlers().read().expect("retry handlers lock poisoned").clone();
    let owner_snapshot = owner_command_hooks().read().expect("owner command hooks lock poisoned").clone();
    RetryRegistryGuard { _lock: lock, snapshot, owner_snapshot }
}

// ---- Refusal carrier (for clean rollback + typed ApiError) -------------------------------

#[derive(Debug)]
pub(crate) struct Refused(pub ApiError);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.message)
    }
}

impl std::error::Error for Refused {}

pub(crate) fn refused(code: ErrorCode, message: impl Into<String>) -> anyhow::Error {
    Refused(api_error(code, message)).into()
}

fn stale_err(id: EffectId, expected: u64, now: u64) -> anyhow::Error {
    let mut e = api_error(ErrorCode::StaleRevision, format!("Effect {} changed since revision {expected}: it's at {now} now. Look again first.", id.short()));
    e.revision = Some(now);
    Refused(e).into()
}

fn as_api(what: &str, e: anyhow::Error) -> ApiError {
    match e.downcast::<Refused>() {
        Ok(Refused(api)) => api,
        Err(e) => {
            let mut api = api_error(ErrorCode::Unavailable, "Wheelhouse couldn't process that effect command just now. Try again.");
            say!("effects: {what} failed ({}): {e:#}", api.correlation);
            api.retry_after_ms = Some(1000);
            api
        }
    }
}

// ---- Storage row and op_key helpers ------------------------------------------------------

/// Full `exec_effects` row.
#[derive(Clone, Debug)]
pub struct EffectRow {
    pub effect_id: EffectId,
    pub op_key: String,
    pub controller: String,
    pub kind: EffectKind,
    pub docket: String,
    pub run_id: Option<RunId>,
    pub repo: String,
    pub target: String,
    pub payload: Digest,
    pub basis: Option<Basis>,
    pub state: EffectState,
    pub sends: u32,
    pub publisher: Option<u64>,
    pub receipt: Option<ProviderReceipt>,
    pub reason: Option<ReasonCode>,
    pub detail: Option<String>,
    pub resolved_by: Option<String>,
    pub absent_at: Option<String>,
    pub absence_proved_at: Option<String>,
    pub parent: Option<EffectId>,
    pub next_at: Option<String>,
    pub handled_at: Option<String>,
    pub revision: u64,
    pub created_at: String,
    pub updated_at: String,
    pub sent_at: Option<String>,
    pub settled_at: Option<String>,
}

const SELECT_ROW: &str = "SELECT effect_id, op_key, controller, kind, docket, run_id, repo, target, payload, basis, state, sends, publisher, receipt, reason, detail, resolved_by, absent_at, absence_proved_at, parent, next_at, handled_at, revision, created_at, updated_at, sent_at, settled_at FROM exec_effects";

pub(crate) fn row_from_sql(r: &rusqlite::Row<'_>) -> rusqlite::Result<Result<EffectRow>> {
    let effect_id: String = r.get(0)?;
    let op_key: String = r.get(1)?;
    let controller: String = r.get(2)?;
    let kind: String = r.get(3)?;
    let docket: String = r.get(4)?;
    let run_id: Option<String> = r.get(5)?;
    let repo: String = r.get(6)?;
    let target: String = r.get(7)?;
    let payload: String = r.get(8)?;
    let basis: Option<String> = r.get(9)?;
    let state: String = r.get(10)?;
    let sends: u32 = r.get(11)?;
    let publisher: Option<i64> = r.get(12)?;
    let receipt: Option<String> = r.get(13)?;
    let reason: Option<String> = r.get(14)?;
    let detail: Option<String> = r.get(15)?;
    let resolved_by: Option<String> = r.get(16)?;
    let absent_at: Option<String> = r.get(17)?;
    let absence_proved_at: Option<String> = r.get(18)?;
    let parent: Option<String> = r.get(19)?;
    let next_at: Option<String> = r.get(20)?;
    let handled_at: Option<String> = r.get(21)?;
    let revision: i64 = r.get(22)?;
    let created_at: String = r.get(23)?;
    let updated_at: String = r.get(24)?;
    let sent_at: Option<String> = r.get(25)?;
    let settled_at: Option<String> = r.get(26)?;
    Ok((|| {
        Ok(EffectRow {
            effect_id: EffectId::parse(&effect_id).map_err(|e| anyhow!("{effect_id:?}: {e}"))?,
            op_key,
            controller,
            kind: cs::parse(&kind)?,
            docket,
            run_id: run_id.map(|s| RunId::parse(&s).map_err(|e| anyhow!("{s:?}: {e}"))).transpose()?,
            repo,
            target,
            payload: Digest::parse(&payload).map_err(|e| anyhow!("{payload:?}: {e}"))?,
            basis: basis.map(|b| serde_json::from_str(&b).context("effect basis")).transpose()?,
            state: cs::parse(&state)?,
            sends,
            publisher: publisher.map(|p| p.max(0) as u64),
            receipt: receipt.map(|s| serde_json::from_str(&s).context("effect receipt")).transpose()?,
            reason: reason.map(|s| cs::parse(&s)).transpose()?,
            detail,
            resolved_by,
            absent_at,
            absence_proved_at,
            parent: parent.map(|p| EffectId::parse(&p).map_err(|e| anyhow!("{p:?}: {e}"))).transpose()?,
            next_at,
            handled_at,
            revision: revision.max(0) as u64,
            created_at,
            updated_at,
            sent_at,
            settled_at,
        })
    })())
}

/// Read one effect row by ID.
pub fn get(c: &Connection, id: EffectId) -> Result<Option<EffectRow>> {
    let sql = format!("{SELECT_ROW} WHERE effect_id = ?1");
    c.query_row(&sql, [id.hex()], row_from_sql).optional()?.transpose()
}

/// Read all effect rows matching a SQL `WHERE ...` clause (internal helper for publisher).
pub(crate) fn list_where(c: &Connection, clause: &str, args: &[&dyn rusqlite::ToSql]) -> Result<Vec<EffectRow>> {
    let sql = format!("{SELECT_ROW} {clause}");
    let mut st = c.prepare(&sql)?;
    let rows = st.query_map(args, row_from_sql)?.collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter().collect()
}

/// Read and decode an effect's stored payload blob (`blobs.digest` is bare hex).
pub fn payload_of(c: &Connection, digest: &Digest) -> Result<Payload> {
    let bytes: Vec<u8> =
        c.query_row("SELECT bytes FROM blobs WHERE digest = ?1", [digest.hex()], |r| r.get(0)).optional()?.ok_or_else(|| anyhow!("effect payload blob {digest} is missing"))?;
    serde_json::from_slice(&bytes).with_context(|| format!("effect payload blob {digest}"))
}

/// Split an `op_key` into `(action_base, version)` where it ends in `:v<n>` (`n >= 1`).
pub fn parse_op_key(op_key: &str) -> Option<(&str, u32)> {
    let (base, ver) = op_key.rsplit_once(":v")?;
    if base.is_empty() || ver.is_empty() {
        return None;
    }
    let n: u32 = ver.parse().ok()?;
    if n == 0 || n.to_string() != ver {
        return None;
    }
    Some((base, n))
}

/// Build `<base>:v<n+1>` from `<base>:v<n>`.
pub fn next_op_key(op_key: &str) -> Option<String> {
    let (base, n) = parse_op_key(op_key)?;
    Some(format!("{base}:v{}", n.checked_add(1)?))
}

/// Validate a `review_post` marker string (`round=R head=SHA v=N`):
/// requires exactly one valid `round=<n>` (`n >= 1`), one `head=<sha>` matching `head`, and one
/// `v=<v>` matching `expected_v`.
fn validate_review_marker(marker: &str, head: &GitOid, expected_v: u32) -> Result<()> {
    let mut round: Option<u32> = None;
    let mut marker_head: Option<&str> = None;
    let mut version: Option<u32> = None;
    for tok in marker.split_whitespace() {
        if let Some(rest) = tok.strip_prefix("round=") {
            let n: u32 = rest
                .parse::<u32>()
                .ok()
                .filter(|&n| n >= 1 && n.to_string() == rest)
                .ok_or_else(|| refused(ErrorCode::InvalidSpec, format!("Review marker {marker:?} has invalid round token {tok:?}.")))?;
            if round.replace(n).is_some() {
                return Err(refused(ErrorCode::InvalidSpec, format!("Review marker {marker:?} has duplicate round= tokens.")));
            }
        } else if let Some(rest) = tok.strip_prefix("head=") {
            if marker_head.replace(rest).is_some() {
                return Err(refused(ErrorCode::InvalidSpec, format!("Review marker {marker:?} has duplicate head= tokens.")));
            }
        } else if let Some(rest) = tok.strip_prefix("v=") {
            let n: u32 = rest
                .parse::<u32>()
                .ok()
                .filter(|&n| n >= 1 && n.to_string() == rest)
                .ok_or_else(|| refused(ErrorCode::InvalidSpec, format!("Review marker {marker:?} has invalid v token {tok:?}.")))?;
            if version.replace(n).is_some() {
                return Err(refused(ErrorCode::InvalidSpec, format!("Review marker {marker:?} has duplicate v= tokens.")));
            }
        }
    }
    if round.is_none() {
        return Err(refused(ErrorCode::InvalidSpec, format!("Review marker {marker:?} is missing a round=<n> token.")));
    }
    let Some(h) = marker_head else {
        return Err(refused(ErrorCode::InvalidSpec, format!("Review marker {marker:?} is missing a head=<sha> token.")));
    };
    if !h.eq_ignore_ascii_case(head.as_str()) {
        return Err(refused(ErrorCode::InvalidSpec, format!("Review marker {marker:?} has head={h}, expected head={head}.")));
    }
    let Some(v) = version else {
        return Err(refused(ErrorCode::InvalidSpec, format!("Review marker {marker:?} is missing a v={expected_v} token.")));
    };
    if v != expected_v {
        return Err(refused(ErrorCode::InvalidSpec, format!("Review marker {marker:?} has v={v}, expected v={expected_v}.")));
    }
    Ok(())
}

/// Validate a Git branch name against `git check-ref-format --branch` rules.
pub fn branch_ok(branch: &str) -> bool {
    if branch.is_empty() || branch == "@" || branch.starts_with('-') || branch.starts_with('/') || branch.ends_with('/') || branch.starts_with('.') || branch.ends_with('.') {
        return false;
    }
    if branch.contains("..") || branch.contains("//") || branch.contains("@{") {
        return false;
    }
    if branch.bytes().any(|b| b < 0x20 || b == 0x7f || matches!(b, b' ' | b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')) {
        return false;
    }
    for part in branch.split('/') {
        if part.is_empty() || part.starts_with('.') || part.ends_with('.') || part.ends_with(".lock") {
            return false;
        }
    }
    true
}

/// Rewrite version-bound markers inside `payload` when bumping from `old_op_key` to `new_op_key`.
/// Refuses a `ReviewPost` marker that has no valid `v=<n>` token.
pub fn bump_payload_version(old_op_key: &str, new_op_key: &str, payload: &Payload) -> Result<Payload> {
    let old_marker = effect_marker(old_op_key);
    let new_marker = effect_marker(new_op_key);
    match payload {
        Payload::CommentReply { repo, pr, reply_to, body } => {
            let new_body = if body.contains(&old_marker) { body.replace(&old_marker, &new_marker) } else { format!("{body}\n\n{new_marker}") };
            Ok(Payload::CommentReply { repo: repo.clone(), pr: *pr, reply_to: *reply_to, body: new_body })
        }
        Payload::IssueComment { repo, number, body } => {
            let new_body = if body.contains(&old_marker) { body.replace(&old_marker, &new_marker) } else { format!("{body}\n\n{new_marker}") };
            Ok(Payload::IssueComment { repo: repo.clone(), number: *number, body: new_body })
        }
        Payload::ReviewPost { repo, pr, head, marker, review } => {
            let Some((_, old_v)) = parse_op_key(old_op_key) else {
                return Err(refused(ErrorCode::InvalidSpec, format!("Effect op_key {old_op_key:?} has no valid :v<n> suffix.")));
            };
            let Some((_, new_v)) = parse_op_key(new_op_key) else {
                return Err(refused(ErrorCode::InvalidSpec, format!("Effect op_key {new_op_key:?} has no valid :v<n> suffix.")));
            };
            validate_review_marker(marker, head, old_v)?;
            let new_marker_s = marker.split_whitespace().map(|tok| if tok.starts_with("v=") { format!("v={new_v}") } else { tok.to_string() }).collect::<Vec<_>>().join(" ");
            let mut new_review = review.clone();
            if let Some(body) = new_review.get("body").and_then(Value::as_str) {
                let old_html = format!("<!-- pr-review {marker} -->");
                let new_html = format!("<!-- pr-review {new_marker_s} -->");
                new_review["body"] = Value::String(body.replace(&old_html, &new_html));
            }
            Ok(Payload::ReviewPost { repo: repo.clone(), pr: *pr, head: head.clone(), marker: new_marker_s, review: new_review })
        }
        other => Ok(other.clone()),
    }
}

fn payload_repo(p: &Payload) -> &str {
    match p {
        Payload::Push { repo, .. }
        | Payload::PrCreate { repo, .. }
        | Payload::ReviewPost { repo, .. }
        | Payload::CommentReply { repo, .. }
        | Payload::IssueComment { repo, .. }
        | Payload::ReviewersRequest { repo, .. } => repo,
    }
}

/// Write an `observed {what: "effect", ...}` record entry via `record_outbox::write`
/// so entries queue when the docket's pen is away.
pub(crate) fn write_effect_entry(tx: &mut Tx<'_>, s: &mut Signer<'_>, docket: &str, run_id: Option<RunId>, data: Value) -> Result<Written> {
    record_outbox::write(tx, s, RunEntry { docket, kind: "observed", body: None, data, blobs: Vec::new(), run: run_id.unwrap_or(RunId(Id128::from_bytes([0; 16]))), n: None })
}

/// Check if `docket` has an active hold on the record (E2, E5).
pub(crate) fn docket_held(tx: &Tx<'_>, docket: &str) -> Result<bool> {
    Ok(tx.state(docket)?.is_some_and(|st| st.hold.is_some()))
}

// ---- Controller door ---------------------------------------------------------------------

/// A new effect proposed by a controller or owner.
#[derive(Clone, Debug)]
pub struct Proposal {
    pub op_key: String,
    pub controller: &'static str,
    pub docket: String,
    pub run: Option<RunId>,
    pub repo: String,
    pub target: String,
    pub payload: Payload,
    pub parent: Option<EffectId>,
}

/// E1: propose an outward effect.
pub fn propose(tx: &mut Tx<'_>, s: &mut Signer<'_>, p: &Proposal) -> Result<EffectId> {
    propose_at(tx, s, p, &crate::time::now_ms())
}

/// E1 at an explicit timestamp `at` (for deterministic tests and `FakeClock`).
pub fn propose_at(tx: &mut Tx<'_>, s: &mut Signer<'_>, p: &Proposal, at: &str) -> Result<EffectId> {
    if super::publisher::boot_pending(tx.conn()) {
        return Err(refused(ErrorCode::Unavailable, "Publisher has not finished booting yet; try again shortly."));
    }
    // 1. Validate op_key ends in :v<n>, repo is strictly owner/name, branches pass
    //    git check-ref-format, and payloads carry their required markers.
    let Some((base, ver)) = parse_op_key(&p.op_key) else {
        return Err(refused(ErrorCode::InvalidSpec, format!("Effect op_key {:?} must end in :v<n> (n >= 1).", p.op_key)));
    };
    let repo_lower = p.repo.trim().to_ascii_lowercase();
    if !crate::fleet::controllers::repo_ok(&repo_lower) {
        return Err(refused(ErrorCode::InvalidSpec, format!("Effect repo {:?} must be a valid owner/name.", p.repo)));
    }
    if payload_repo(&p.payload).to_ascii_lowercase() != repo_lower {
        return Err(refused(ErrorCode::InvalidSpec, format!("Effect repo {:?} does not match payload repo {:?}.", p.repo, payload_repo(&p.payload))));
    }
    match &p.payload {
        Payload::Push { branch, .. } => {
            if !branch_ok(branch) {
                return Err(refused(ErrorCode::InvalidSpec, format!("Push branch {branch:?} is not a valid git branch name.")));
            }
        }
        Payload::PrCreate { base: pr_base, branch, .. } => {
            if !branch_ok(branch) {
                return Err(refused(ErrorCode::InvalidSpec, format!("PR head branch {branch:?} is not a valid git branch name.")));
            }
            if !branch_ok(pr_base) {
                return Err(refused(ErrorCode::InvalidSpec, format!("PR base branch {pr_base:?} is not a valid git branch name.")));
            }
        }
        Payload::CommentReply { body, .. } | Payload::IssueComment { body, .. } => {
            let expected = effect_marker(&p.op_key);
            if !body.ends_with(&expected) {
                return Err(refused(ErrorCode::InvalidSpec, format!("Comment body must end with {expected}.")));
            }
        }
        Payload::ReviewPost { head, marker, review, .. } => {
            validate_review_marker(marker, head, ver)?;
            let expected_tag = format!("<!-- pr-review {marker} -->");
            let has_tag = review.get("body").and_then(Value::as_str).is_some_and(|b| b.contains(&expected_tag));
            if !has_tag {
                return Err(refused(ErrorCode::InvalidSpec, format!("Review body must contain {expected_tag}.")));
            }
        }
        Payload::ReviewersRequest { .. } => {}
    }

    // 2. Check docket is writable here or queues its entries (pen away is allowed).
    match s.writable(tx, &p.docket) {
        Ok(()) | Err(Unwritable::PenAway { .. }) => {}
        Err(Unwritable::Shared { docket }) => {
            return Err(refused(ErrorCode::DocketNotWritable, format!("{docket} is a shared docket and cannot take effects here.")));
        }
        Err(Unwritable::NotOurs { docket }) => {
            return Err(refused(ErrorCode::DocketNotWritable, format!("{docket} is not one of this hub's dockets.")));
        }
        Err(Unwritable::FleetLog) => {
            return Err(refused(ErrorCode::DocketNotWritable, "The fleet log cannot take effects."));
        }
    }

    let kind = p.payload.kind();
    let payload_bytes = p.payload.to_bytes();
    let payload_digest = Digest::of(&payload_bytes);

    // 3. Validate parent & ParentRef.
    let parent_row = match p.parent {
        Some(pid) => Some(get(tx.conn(), pid)?.ok_or_else(|| refused(ErrorCode::NotFound, format!("Parent effect {} does not exist.", pid.short())))?),
        None => None,
    };
    let parent_kind = parent_row.as_ref().map(|r| r.kind);
    if p.payload.uses_parent_ref() && !ParentRef::allowed(kind, parent_kind) {
        return Err(refused(ErrorCode::InvalidSpec, "ParentRef is only allowed on reviewers_request whose parent is a pr_create effect."));
    }

    // 4. Same op_key idempotency / conflict check (E1).
    let existing: Option<(String, String)> =
        tx.conn().query_row("SELECT effect_id, payload FROM exec_effects WHERE op_key = ?1", [&p.op_key], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    if let Some((existing_id, existing_digest)) = existing {
        if existing_digest == payload_digest.as_str() {
            return EffectId::parse(&existing_id).map_err(|e| anyhow!("{existing_id:?}: {e}"));
        }
        return Err(refused(ErrorCode::RequestConflict, format!("Effect op_key {:?} already exists with a different payload; raise v<n>.", p.op_key)));
    }

    // 5. Check other versions of the same action (<base>:v*).
    // Refuse while any older (or other) version is Sending or Unknown;
    // invalidate any older Proposed or Authorized version (E4, newer_version).
    let like_pat = format!("{base}:v%");
    let siblings = list_where(tx.conn(), "WHERE op_key LIKE ?1 ORDER BY created_at, effect_id", &[&like_pat])?;
    let mut to_invalidate = Vec::new();
    for sib in &siblings {
        let Some((sib_base, sib_ver)) = parse_op_key(&sib.op_key) else { continue };
        if sib_base != base || sib_ver == ver {
            continue;
        }
        if matches!(sib.state, Sending | Unknown) {
            return Err(refused(ErrorCode::InvalidState, format!("Version v{sib_ver} of {base} is still {:?}: wait for it to settle before proposing v{ver}.", sib.state)));
        }
        if sib_ver < ver && matches!(sib.state, Proposed | Authorized) {
            to_invalidate.push(sib.effect_id);
        }
    }

    // Check E1 in the state machine table.
    let actor = if p.controller == hooks::OWNER_CONTROLLER { Owner } else { Controller };
    step(None, EffectOn::Propose, actor, &EffectFacts::default()).map_err(|e| refused(ErrorCode::InvalidState, format!("cannot propose effect: {e}")))?;

    for old_id in to_invalidate {
        invalidate_at(tx, s, old_id, ReasonCode::NewerVersion, at)?;
    }

    // 6. Determine initial display target (resolve immediately if parent already Confirmed).
    let mut target = p.target.clone();
    if p.payload.uses_parent_ref() {
        if let Some(ref pr_row) = parent_row
            && pr_row.state == Confirmed
            && let Some(ref receipt) = pr_row.receipt
            && let Payload::ReviewersRequest { pr: PrRef::Parent(pref), .. } = &p.payload
            && let Some(num) = pref.resolve(receipt)
        {
            target = format!("{repo_lower}#{num}");
        } else if target.is_empty() {
            target = format!("{repo_lower} (the PR its parent opens)");
        }
    } else if target.is_empty() {
        target = default_target(&p.payload, &repo_lower);
    }

    // 7. Store payload blob (bare hex key) and insert exec_effects row.
    tx.put_blob(payload_digest.hex(), &payload_bytes, at)?;
    let id = EffectId(cs::new_id());
    tx.conn().execute(
        "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, run_id, repo, target, payload, state, parent, revision, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'proposed', ?10, 1, ?11, ?11)",
        params![
            id.hex(),
            p.op_key,
            p.controller,
            cs::word(&kind),
            p.docket,
            p.run.map(|r| r.hex()),
            repo_lower,
            target,
            payload_digest.as_str(),
            p.parent.map(|pid| pid.hex()),
            at
        ],
    )?;
    Ok(id)
}

fn default_target(payload: &Payload, repo: &str) -> String {
    match payload {
        Payload::Push { branch, .. } => format!("{repo} refs/heads/{branch}"),
        Payload::PrCreate { branch, .. } => format!("{repo} ({branch})"),
        Payload::ReviewPost { pr, .. } | Payload::CommentReply { pr, .. } => format!("{repo}#{pr}"),
        Payload::IssueComment { number, .. } => format!("{repo}#{number}"),
        Payload::ReviewersRequest { pr: PrRef::Number(n), .. } => format!("{repo}#{n}"),
        Payload::ReviewersRequest { pr: PrRef::Parent(_), .. } => format!("{repo} (the PR its parent opens)"),
    }
}

/// E2: authorize an effect and every waiting (`Proposed`) child in its chain in
/// the same transaction with the same `basis`.
pub fn authorize(tx: &mut Tx<'_>, s: &mut Signer<'_>, e: EffectId, basis: Basis) -> Result<()> {
    authorize_checked(tx, s, e, basis, None, &crate::time::now_ms())
}

/// E2 at an explicit timestamp `at`, with optional payload digest check (`seen`).
pub fn authorize_checked(tx: &mut Tx<'_>, s: &mut Signer<'_>, e: EffectId, basis: Basis, expected_digest: Option<&Digest>, at: &str) -> Result<()> {
    let row = get(tx.conn(), e)?.ok_or_else(|| refused(ErrorCode::NotFound, format!("There is no effect {}.", e.short())))?;
    if docket_held(tx, &row.docket)? {
        return Err(refused(ErrorCode::DocketHeld, format!("{} is on hold; resume it before authorizing effects.", row.docket)));
    }
    if let Some(want) = expected_digest
        && &row.payload != want
    {
        return Err(refused(ErrorCode::StaleRevision, format!("Effect {}'s payload digest changed ({} != {want}). Preview again first.", e.short(), row.payload)));
    }
    let actor = match basis.kind {
        BasisKind::Approval => Owner,
        BasisKind::Policy | BasisKind::Rule => Controller,
    };
    let facts = EffectFacts { has_basis: true, ..Default::default() };
    step(Some(row.state), EffectOn::Authorize, actor, &facts)
        .map_err(|_| refused(ErrorCode::InvalidState, format!("Effect {} is {:?} and cannot be authorized.", e.short(), row.state)))?;

    let basis_json = serde_json::to_string(&basis)?;
    let mut queue = VecDeque::new();
    queue.push_back(row);
    while let Some(cur) = queue.pop_front() {
        if cur.state != Proposed {
            continue;
        }
        tx.conn().execute(
            "UPDATE exec_effects SET state = 'authorized', basis = ?2, revision = revision + 1, updated_at = ?3 WHERE effect_id = ?1",
            params![cur.effect_id.hex(), basis_json, at],
        )?;
        write_effect_entry(
            tx,
            s,
            &cur.docket,
            cur.run_id,
            json!({
                "what": "effect",
                "v": 1,
                "event": "authorized",
                "effect": cur.effect_id.hex(),
                "op_key": cur.op_key,
                "kind": cs::word(&cur.kind),
                "basis": &basis,
            }),
        )?;
        let children = list_where(tx.conn(), "WHERE parent = ?1 ORDER BY created_at, effect_id", &[&cur.effect_id.hex()])?;
        for child in children {
            if child.state == Proposed {
                queue.push_back(child);
            }
        }
    }
    Ok(())
}

/// E4: invalidate a Proposed or Authorized effect, cascading
/// `parent_failed` to any waiting children in the same transaction.
pub fn invalidate(tx: &mut Tx<'_>, s: &mut Signer<'_>, e: EffectId, why: ReasonCode) -> Result<()> {
    invalidate_at(tx, s, e, why, &crate::time::now_ms())
}

/// E4 at an explicit timestamp `at`.
pub fn invalidate_at(tx: &mut Tx<'_>, s: &mut Signer<'_>, e: EffectId, why: ReasonCode, at: &str) -> Result<()> {
    let row = get(tx.conn(), e)?.ok_or_else(|| refused(ErrorCode::NotFound, format!("There is no effect {}.", e.short())))?;
    let actor = if why == ReasonCode::DocketClosed { Owner } else { Controller };
    step(Some(row.state), EffectOn::Invalidate, actor, &EffectFacts::default())
        .map_err(|_| refused(ErrorCode::InvalidState, format!("Effect {} is {:?} and cannot be invalidated.", e.short(), row.state)))?;
    let handled = (row.controller == hooks::OWNER_CONTROLLER).then_some(at);
    tx.conn().execute(
        "UPDATE exec_effects SET state = 'invalidated', reason = ?2, settled_at = ?3, handled_at = COALESCE(handled_at, ?4), next_at = NULL, revision = revision + 1, updated_at = ?3
         WHERE effect_id = ?1",
        params![e.hex(), cs::word(&why), at, handled],
    )?;
    write_effect_entry(
        tx,
        s,
        &row.docket,
        row.run_id,
        json!({
            "what": "effect",
            "v": 1,
            "event": "invalidated",
            "effect": e.hex(),
            "op_key": row.op_key,
            "kind": cs::word(&row.kind),
            "reason": cs::word(&why),
        }),
    )?;
    cascade_parent_failed(tx, s, e, at)?;
    Ok(())
}

/// Whether `child` is an `Unknown` `ReviewersRequest` referencing its parent's
/// PR number (`PrRef::Parent`). Such a child cannot have been sent without a
/// `Confirmed` parent, so it is safe to invalidate when the parent ends
/// `Failed`, `Denied`, or `Invalidated`.
pub(crate) fn is_parent_ref_unknown_child(c: &Connection, child: &EffectRow) -> bool {
    child.state == Unknown && child.kind == EffectKind::ReviewersRequest && matches!(payload_of(c, &child.payload), Ok(Payload::ReviewersRequest { pr: PrRef::Parent(_), .. }))
}

/// Invalidate every waiting (`Proposed`, `Authorized`, or `Unknown`
/// `ReviewersRequest { pr: PrRef::Parent }`) descendant of a parent that ended
/// `Failed`, `Denied`, or `Invalidated` (`parent_failed`).
pub(crate) fn cascade_parent_failed(tx: &mut Tx<'_>, s: &mut Signer<'_>, parent: EffectId, at: &str) -> Result<Vec<EffectId>> {
    let mut invalidated = Vec::new();
    let mut queue = VecDeque::new();
    queue.push_back(parent);
    while let Some(pid) = queue.pop_front() {
        let children = list_where(tx.conn(), "WHERE parent = ?1 ORDER BY created_at, effect_id", &[&pid.hex()])?;
        for child in children {
            if matches!(child.state, Proposed | Authorized) || is_parent_ref_unknown_child(tx.conn(), &child) {
                let handled = (child.controller == hooks::OWNER_CONTROLLER).then_some(at);
                tx.conn().execute(
                    "UPDATE exec_effects SET state = 'invalidated', reason = ?2, settled_at = ?3, handled_at = COALESCE(handled_at, ?4), next_at = NULL, revision = revision + 1, updated_at = ?3
                     WHERE effect_id = ?1",
                    params![child.effect_id.hex(), cs::word(&ReasonCode::ParentFailed), at, handled],
                )?;
                write_effect_entry(
                    tx,
                    s,
                    &child.docket,
                    child.run_id,
                    json!({
                        "what": "effect",
                        "v": 1,
                        "event": "invalidated",
                        "effect": child.effect_id.hex(),
                        "op_key": child.op_key,
                        "kind": cs::word(&child.kind),
                        "reason": cs::word(&ReasonCode::ParentFailed),
                    }),
                )?;
                invalidated.push(child.effect_id);
                queue.push_back(child.effect_id);
            }
        }
    }
    Ok(invalidated)
}

/// E3: deny a Proposed effect, or an Authorized effect not yet sent.
pub fn deny(tx: &mut Tx<'_>, s: &mut Signer<'_>, e: EffectId, at: &str) -> Result<()> {
    let row = get(tx.conn(), e)?.ok_or_else(|| refused(ErrorCode::NotFound, format!("There is no effect {}.", e.short())))?;
    let facts = EffectFacts { sends: row.sends, ..Default::default() };
    step(Some(row.state), EffectOn::Deny, Owner, &facts).map_err(|_| {
        let msg = if row.state == Authorized && row.sends > 0 {
            format!("Effect {} was already sent ({} time{}) and can no longer be denied.", e.short(), row.sends, if row.sends == 1 { "" } else { "s" })
        } else {
            format!("Effect {} is {:?} and cannot be denied.", e.short(), row.state)
        };
        refused(ErrorCode::InvalidState, msg)
    })?;
    let handled = (row.controller == hooks::OWNER_CONTROLLER).then_some(at);
    tx.conn().execute(
        "UPDATE exec_effects SET state = 'denied', settled_at = ?2, handled_at = COALESCE(handled_at, ?3), next_at = NULL, revision = revision + 1, updated_at = ?2
         WHERE effect_id = ?1",
        params![e.hex(), at, handled],
    )?;
    write_effect_entry(
        tx,
        s,
        &row.docket,
        row.run_id,
        json!({
            "what": "effect",
            "v": 1,
            "event": "denied",
            "effect": e.hex(),
            "op_key": row.op_key,
            "kind": cs::word(&row.kind),
        }),
    )?;
    cascade_parent_failed(tx, s, e, at)?;
    Ok(())
}

/// E12: owner resolves an Unknown effect as Confirmed or Failed.
#[allow(clippy::too_many_arguments)]
pub fn resolve(tx: &mut Tx<'_>, s: &mut Signer<'_>, e: EffectId, as_state: ResolveAs, reason: &str, by: &str, receipt: Option<ProviderReceipt>, at: &str) -> Result<()> {
    if reason.trim().is_empty() {
        return Err(refused(ErrorCode::InvalidSpec, "Resolving an effect requires a non-empty reason."));
    }
    let row = get(tx.conn(), e)?.ok_or_else(|| refused(ErrorCode::NotFound, format!("There is no effect {}.", e.short())))?;
    let facts = EffectFacts { resolve_as: as_state, ..Default::default() };
    let next = step(Some(row.state), EffectOn::Resolve, Owner, &facts)
        .map_err(|_| refused(ErrorCode::InvalidState, format!("Effect {} is {:?}; only unknown effects can be resolved.", e.short(), row.state)))?;
    let receipt_json = match (as_state, &receipt) {
        (ResolveAs::Confirmed, Some(r)) => Some(serde_json::to_string(r)?),
        _ => None,
    };
    let handled = (row.controller == hooks::OWNER_CONTROLLER).then_some(at);
    tx.conn().execute(
        "UPDATE exec_effects
         SET state = ?2, reason = 'resolved', detail = ?3, resolved_by = ?4, receipt = ?5, settled_at = ?6, handled_at = COALESCE(handled_at, ?7), next_at = NULL, revision = revision + 1, updated_at = ?6
         WHERE effect_id = ?1",
        params![e.hex(), cs::word(&next.to), reason.trim(), by, receipt_json, at, handled],
    )?;
    if next.to == Confirmed {
        cs::resolve_children(tx.conn(), e, at)?;
    } else {
        cascade_parent_failed(tx, s, e, at)?;
    }
    write_effect_entry(
        tx,
        s,
        &row.docket,
        row.run_id,
        json!({
            "what": "effect",
            "v": 1,
            "event": "resolved",
            "effect": e.hex(),
            "op_key": row.op_key,
            "kind": cs::word(&row.kind),
            "as": cs::word(&next.to),
            "reason": reason.trim(),
            "by": by,
            "receipt": receipt,
        }),
    )?;
    Ok(())
}

/// E14 (from Unknown at `MAX_SENDS` with `absence_proved_at`) and retry from
/// Failed / Invalidated.
///
/// For E14, ends the old row `Failed` (`reason: retried`) and calls `make_next`
/// to propose `v<n+1>` in the SAME transaction, so the v+1 rule holds without a 409.
pub fn retry_in<F>(tx: &mut Tx<'_>, s: &mut Signer<'_>, e: EffectId, at: &str, make_next: F) -> Result<EffectId>
where
    F: FnOnce(&mut Tx<'_>, &mut Signer<'_>, &EffectView, &str) -> Result<EffectId>,
{
    retry_in_opt(tx, s, e, at, |tx, s, old, next_key| make_next(tx, s, old, next_key).map(Some))?.ok_or_else(|| anyhow!("retry handler returned no effect ID"))
}

/// Like [`retry_in`], allowing a controller's retry handler to return `Ok(None)`
/// when the retry is queued asynchronously.
pub fn retry_in_opt<F>(tx: &mut Tx<'_>, s: &mut Signer<'_>, e: EffectId, at: &str, make_next: F) -> Result<Option<EffectId>>
where
    F: FnOnce(&mut Tx<'_>, &mut Signer<'_>, &EffectView, &str) -> Result<Option<EffectId>>,
{
    let row = get(tx.conn(), e)?.ok_or_else(|| refused(ErrorCode::NotFound, format!("There is no effect {}.", e.short())))?;
    let next_key = next_op_key(&row.op_key).ok_or_else(|| refused(ErrorCode::InvalidSpec, format!("Effect op_key {:?} has no :v<n> suffix to increment.", row.op_key)))?;
    let (base, _) = parse_op_key(&row.op_key).expect("parsed above");

    // Check no OTHER version is Sending or Unknown.
    let like_pat = format!("{base}:v%");
    for sib in list_where(tx.conn(), "WHERE op_key LIKE ?1", &[&like_pat])? {
        if sib.effect_id == e {
            continue;
        }
        let Some((sib_base, _)) = parse_op_key(&sib.op_key) else { continue };
        if sib_base == base && matches!(sib.state, Sending | Unknown) {
            return Err(refused(ErrorCode::InvalidState, format!("Another version ({}) of {base} is still {:?}.", sib.op_key, sib.state)));
        }
    }

    match row.state {
        Unknown => {
            let facts = EffectFacts { sends: row.sends, absence_proved: row.absence_proved_at.is_some(), ..Default::default() };
            step(Some(row.state), EffectOn::Retry, Owner, &facts).map_err(|_| {
                refused(ErrorCode::InvalidState, format!("Effect {} cannot be retried from unknown until sends reaches {MAX_SENDS} and absence is proved.", e.short()))
            })?;
            let handled = (row.controller == hooks::OWNER_CONTROLLER).then_some(at);
            tx.conn().execute(
                "UPDATE exec_effects
                 SET state = 'failed', reason = 'retried', settled_at = ?2, handled_at = COALESCE(handled_at, ?3), next_at = NULL, revision = revision + 1, updated_at = ?2
                 WHERE effect_id = ?1",
                params![e.hex(), at, handled],
            )?;
            write_effect_entry(
                tx,
                s,
                &row.docket,
                row.run_id,
                json!({
                    "what": "effect",
                    "v": 1,
                    "event": "failed",
                    "effect": e.hex(),
                    "op_key": row.op_key,
                    "kind": cs::word(&row.kind),
                    "reason": cs::word(&ReasonCode::Retried),
                }),
            )?;
            cascade_parent_failed(tx, s, e, at)?;
        }
        Failed | Invalidated => {
            // Old row stays as it ended.
        }
        other => {
            return Err(refused(ErrorCode::InvalidState, format!("Effect {} is {:?} and cannot be retried.", e.short(), other)));
        }
    }

    let old_view = views::effect_view(tx.conn(), e)?.ok_or_else(|| anyhow!("effect {} disappeared", e.short()))?;
    make_next(tx, s, &old_view, &next_key)
}

/// Wait for `e` to reach a terminal state, up to `timeout`, on its watch.
/// Returns an error if `e` does not exist or cannot be read.
pub async fn settled(shared: &Shared, e: EffectId, timeout: Duration) -> Result<EffectView> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut rx = watch_effect(e);
    loop {
        let view = {
            let core = shared.lock();
            views::effect_view(core.store.conn(), e)?
        };
        let Some(v) = view else {
            return Err(anyhow!("there is no effect {}", e.short()));
        };
        if v.state.is_terminal() {
            return Ok(v);
        }
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return Ok(v);
        }
        let _ = tokio::time::timeout(left.min(Duration::from_secs(2)), rx.changed()).await;
    }
}

// ---- Owner API routes --------------------------------------------------------------------

const PAGE_MAX: u32 = 200;

/// `/api/v1/effects*` routes, merged into `router()`.
pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/v1/effects", axum_get(list_route))
        .route("/api/v1/effects/{effect}", axum_get(one_route))
        .route("/api/v1/effects/{effect}/payload", axum_get(payload_route))
        .route("/api/v1/effects/{effect}/commands", post(command_route))
}

#[derive(Deserialize)]
struct ListQ {
    #[serde(default)]
    docket: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    limit: Option<String>,
    #[serde(default)]
    after: Option<String>,
}

/// `POST /api/v1/effects/{effect}/commands` body.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EffectCommand {
    pub command_id: CommandId,
    pub action: String,
    pub expected_revision: u64,
    #[serde(default, rename = "as")]
    pub resolve_as: Option<ResolveAs>,
    #[serde(default)]
    pub receipt: Option<ProviderReceipt>,
    #[serde(default)]
    pub reason: Option<String>,
    /// Managed-pane caller tag: any command carrying a `block` is refused.
    #[serde(default)]
    pub block: Option<String>,
}

fn error_resp(e: ApiError) -> Response {
    let status = StatusCode::from_u16(e.code.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, axum::Json(json!({ "error": e }))).into_response()
}

fn ok_json(body: String, replayed: bool) -> Response {
    let mut res = (StatusCode::OK, [(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))], body).into_response();
    if replayed {
        res.headers_mut().insert("x-wh-replayed", HeaderValue::from_static("true"));
    }
    res
}

fn read<R>(shared: &Shared, mut f: impl FnMut(&Connection) -> Result<R>) -> Result<R> {
    let readers = shared.lock().store.readers();
    match readers.read(&mut f)? {
        Some(r) => Ok(r),
        None => f(shared.lock().store.conn()),
    }
}

/// Refuse an effect or lineage command carrying a run token or arriving from
/// an agent pane (resolved server-side via `agents.by_block`, worker-held
/// blocks, or `mirror.panes` `is_agent()`, matching `server::asker`).
/// Verified `whown1_` owner tokens are permitted; run tokens and invalid bearers
/// are refused. The owner's plain shell in a Rex or Herdr pane passes.
pub(crate) fn caller_is_agent_or_token(shared: &Shared, headers: &HeaderMap, block: Option<&str>) -> bool {
    caller_is_agent_or_token_with_owner(shared, headers, None, block)
}

pub(crate) fn caller_is_agent_or_token_with_owner(shared: &Shared, headers: &HeaderMap, verified_owner: Option<&crate::control::auth::OwnerToken>, block: Option<&str>) -> bool {
    if headers.get("x-wh-run-token").and_then(|v| v.to_str().ok()).is_some_and(|t| !t.trim().is_empty()) {
        return true;
    }
    if headers.get(header::AUTHORIZATION).is_some() {
        let valid_owner = crate::control::auth::parse_bearer(headers)
            .is_some_and(|tok| tok.starts_with(crate::control::auth::OWNER_TOKEN_PREFIX) && (verified_owner.is_some() || crate::control::auth::verify(shared, tok).is_some()));
        if !valid_owner {
            return true;
        }
    }
    let body_block = block.map(str::trim).filter(|b| !b.is_empty());
    let hdr_block = headers.get("x-wh-block").and_then(|v| v.to_str().ok()).map(str::trim).filter(|b| !b.is_empty());
    if body_block.is_none() && hdr_block.is_none() {
        return false;
    }
    let core = shared.lock();
    let held = core.runs.worker.as_ref().map(|w| w.partition.blocks()).unwrap_or_default();
    let is_agent_block = |b: &str| core.agents.by_block.contains_key(b) || held.contains(b) || core.mirror.panes.get(b).is_some_and(|p| p.is_agent());
    body_block.is_some_and(is_agent_block) || hdr_block.is_some_and(is_agent_block)
}

async fn list_route(State(shared): State<Shared>, Query(q): Query<ListQ>) -> Response {
    let state_filter: Option<EffectState> = match q.state.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(s) => match cs::parse::<EffectState>(s) {
            Ok(st) => Some(st),
            Err(_) => return error_resp(api_error(ErrorCode::Malformed, format!("Unknown effect state {s:?}."))),
        },
    };
    let limit = match q.limit.as_deref().map(str::parse::<u32>) {
        None => 50,
        Some(Ok(n)) if (1..=PAGE_MAX).contains(&n) => n,
        _ => return error_resp(api_error(ErrorCode::Malformed, format!("limit is a number from 1 to {PAGE_MAX}."))),
    };
    let after = match q.after.as_deref().map(EffectId::parse) {
        None => None,
        Some(Ok(id)) => Some(id),
        Some(Err(_)) => return error_resp(api_error(ErrorCode::Malformed, "after must be an effect ID.")),
    };
    let docket = q.docket.as_deref().map(|d| d.trim().to_ascii_uppercase()).filter(|d| !d.is_empty());
    let sh = shared.clone();
    let res = tokio::task::spawn_blocking(move || read(&sh, |c| list_effects(c, docket.as_deref(), state_filter, limit, after))).await;
    match res {
        Ok(Ok((effects, next))) => axum::Json(json!({ "effects": effects, "next": next.map(|id| id.hex()) })).into_response(),
        Ok(Err(e)) => error_resp(as_api("listing effects", e)),
        Err(e) => error_resp(as_api("listing effects", anyhow!("{e}"))),
    }
}

/// Paginated `GET /api/v1/effects` query (newest first by `created_at DESC, effect_id DESC`).
pub fn list_effects(c: &Connection, docket: Option<&str>, state: Option<EffectState>, limit: u32, after: Option<EffectId>) -> Result<(Vec<EffectView>, Option<EffectId>)> {
    let mut clauses = Vec::new();
    let mut owned: Vec<String> = Vec::new();
    if let Some(d) = docket {
        owned.push(d.to_string());
        clauses.push(format!("docket = ?{}", owned.len()));
    }
    if let Some(st) = state {
        owned.push(cs::word(&st));
        clauses.push(format!("state = ?{}", owned.len()));
    }
    if let Some(after_id) = after
        && let Some(cursor_at) = c.query_row("SELECT created_at FROM exec_effects WHERE effect_id = ?1", [after_id.hex()], |r| r.get::<_, String>(0)).optional()?
    {
        owned.push(cursor_at);
        let p1 = owned.len();
        owned.push(after_id.hex());
        let p2 = owned.len();
        clauses.push(format!("(created_at < ?{p1} OR (created_at = ?{p1} AND effect_id < ?{p2}))"));
    }
    let where_sql = if clauses.is_empty() { String::new() } else { format!("WHERE {}", clauses.join(" AND ")) };
    let take = (limit as i64) + 1;
    let sql = format!("SELECT effect_id FROM exec_effects {where_sql} ORDER BY created_at DESC, effect_id DESC LIMIT {take}");
    let mut st = c.prepare(&sql)?;
    let refs: Vec<&dyn rusqlite::ToSql> = owned.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
    let ids: Vec<String> = st.query_map(refs.as_slice(), |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    let has_more = ids.len() > limit as usize;
    let mut out = Vec::with_capacity(ids.len().min(limit as usize));
    for raw in ids.into_iter().take(limit as usize) {
        let id = EffectId::parse(&raw).map_err(|e| anyhow!("{raw:?}: {e}"))?;
        if let Some(v) = views::effect_view(c, id)? {
            out.push(v);
        }
    }
    let next = if has_more { out.last().map(|v| v.effect) } else { None };
    Ok((out, next))
}

async fn one_route(State(shared): State<Shared>, Path(raw_id): Path<String>) -> Response {
    let id = match EffectId::parse(&raw_id) {
        Ok(id) => id,
        Err(_) => return error_resp(api_error(ErrorCode::Malformed, format!("{raw_id:?} isn't an effect ID."))),
    };
    let sh = shared.clone();
    let res = tokio::task::spawn_blocking(move || read(&sh, |c| views::effect_view(c, id))).await;
    match res {
        Ok(Ok(Some(view))) => {
            let mut v = serde_json::to_value(&view).unwrap_or_default();
            v["lookups"] = json!(recent_lookups(id));
            axum::Json(v).into_response()
        }
        Ok(Ok(None)) => error_resp(api_error(ErrorCode::NotFound, format!("There is no effect {}.", id.short()))),
        Ok(Err(e)) => error_resp(as_api("reading effect", e)),
        Err(e) => error_resp(as_api("reading effect", anyhow!("{e}"))),
    }
}

/// Maximum UTF-8 bytes inlined for a `PrCreate` body blob preview.
const PR_BODY_PREVIEW_MAX: usize = 512 << 10;

/// Load and decode an effect's payload blob into structured preview JSON
/// (inlining the `PrCreate` body blob UTF-8 text when present).
pub fn payload_preview(c: &Connection, id: EffectId) -> Result<Option<Value>> {
    let Some(view) = views::effect_view(c, id)? else { return Ok(None) };
    let bytes: Option<Vec<u8>> = c.query_row("SELECT bytes FROM blobs WHERE digest = ?1", [view.payload.hex()], |r| r.get(0)).optional()?;
    let Some(bytes) = bytes else {
        return Err(refused(ErrorCode::NotFound, format!("Payload blob {} for effect {} is missing.", view.payload, id.short())));
    };
    let decoded: Payload = serde_json::from_slice(&bytes).context("decoding effect payload blob")?;
    let mut payload_val = serde_json::to_value(&decoded)?;
    if let Payload::PrCreate { body, .. } = &decoded {
        let body_bytes: Option<Vec<u8>> = c.query_row("SELECT bytes FROM blobs WHERE digest = ?1", [body.hex()], |r| r.get(0)).optional()?;
        if let Some(o) = payload_val.as_object_mut() {
            match body_bytes {
                Some(b) => {
                    let truncated = b.len() > PR_BODY_PREVIEW_MAX;
                    let mut end = if truncated { PR_BODY_PREVIEW_MAX } else { b.len() };
                    while truncated && end > 0 && (b[end] & 0b1100_0000) == 0b1000_0000 {
                        end -= 1;
                    }
                    o.insert("body_text".into(), json!(String::from_utf8_lossy(&b[..end])));
                    o.insert("body_missing".into(), json!(false));
                    if truncated {
                        o.insert("body_truncated".into(), json!(true));
                    }
                }
                None => {
                    o.insert("body_text".into(), Value::Null);
                    o.insert("body_missing".into(), json!(true));
                }
            }
        }
    }
    Ok(Some(json!({
        "effect": view.effect,
        "kind": view.kind,
        "docket": view.docket,
        "repo": view.repo,
        "target": view.target,
        "state": view.state,
        "digest": view.payload,
        "payload": payload_val,
    })))
}

async fn payload_route(State(shared): State<Shared>, Path(raw_id): Path<String>) -> Response {
    let id = match EffectId::parse(&raw_id) {
        Ok(id) => id,
        Err(_) => return error_resp(api_error(ErrorCode::Malformed, format!("{raw_id:?} isn't an effect ID."))),
    };
    let sh = shared.clone();
    let res = tokio::task::spawn_blocking(move || read(&sh, |c| payload_preview(c, id))).await;
    match res {
        Ok(Ok(Some(v))) => axum::Json(v).into_response(),
        Ok(Ok(None)) => error_resp(api_error(ErrorCode::NotFound, format!("There is no effect {}.", id.short()))),
        Ok(Err(e)) => error_resp(as_api("reading effect payload", e)),
        Err(e) => error_resp(as_api("reading effect payload", anyhow!("{e}"))),
    }
}

fn cmd_digest(req: &EffectCommand) -> String {
    let body = json!({
        "action": req.action,
        "expected_revision": req.expected_revision,
        "as": req.resolve_as,
        "receipt": req.receipt,
        "reason": req.reason,
    });
    crate::record::hex::encode(&sha2::Sha256::digest(serde_json::to_vec(&body).unwrap_or_default()))
}

fn replayed(c: &Connection, command: CommandId, subject: &str, digest: &str) -> Result<Option<String>> {
    let had: Option<(String, String, String)> = c
        .query_row("SELECT subject, digest, response FROM exec_owner_commands WHERE principal = 'owner' AND command_id = ?1", [command.hex()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()?;
    match had {
        Some((s, d, response)) if s == subject && d == digest => Ok(Some(response)),
        Some(_) => Err(refused(ErrorCode::RequestConflict, "This command ID was used for another command: make a new one.")),
        None => Ok(None),
    }
}

fn store_owner_cmd(c: &Connection, command: CommandId, subject: &str, digest: &str, response: &str, at: &str) -> Result<()> {
    c.execute(
        "INSERT INTO exec_owner_commands (principal, command_id, subject, digest, response, created_at) VALUES ('owner', ?1, ?2, ?3, ?4, ?5)",
        params![command.hex(), subject, digest, response, at],
    )?;
    Ok(())
}

async fn command_route(
    State(shared): State<Shared>,
    Path(raw_id): Path<String>,
    owner_tok: Option<axum::Extension<crate::control::auth::OwnerToken>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let id = match EffectId::parse(&raw_id) {
        Ok(id) => id,
        Err(_) => return error_resp(api_error(ErrorCode::Malformed, format!("{raw_id:?} isn't an effect ID."))),
    };
    if caller_is_agent_or_token_with_owner(&shared, &headers, owner_tok.as_deref(), None) {
        return error_resp(api_error(ErrorCode::Forbidden, crate::peer::AGENT_OWNER_GATE));
    }
    let req: EffectCommand = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return error_resp(api_error(ErrorCode::Malformed, format!("That isn't an effect command: {e}."))),
    };
    if caller_is_agent_or_token_with_owner(&shared, &headers, owner_tok.as_deref(), req.block.as_deref()) {
        return error_resp(api_error(ErrorCode::Forbidden, crate::peer::AGENT_OWNER_GATE));
    }
    let sh = shared.clone();
    let outcome = tokio::task::spawn_blocking(move || apply_owner_command(&sh, id, &req)).await;
    match outcome {
        Ok(Ok(cmd_out)) => {
            if !cmd_out.replayed {
                notify(id);
                if let Some(new_id) = cmd_out.proposed {
                    notify(new_id);
                }
                if cmd_out.wake_publisher {
                    wake_publisher();
                }
                if cmd_out.drive_hooks {
                    let _ = hooks::drive_unhandled(&shared).await;
                }
            }
            ok_json(cmd_out.body, cmd_out.replayed)
        }
        Ok(Err(e)) => error_resp(e),
        Err(e) => error_resp(as_api("effect command", anyhow!("{e}"))),
    }
}

/// Result of applying an owner command to an effect.
pub struct CommandOutcome {
    pub body: String,
    pub replayed: bool,
    pub wake_publisher: bool,
    pub drive_hooks: bool,
    pub proposed: Option<EffectId>,
}

/// Apply `POST /api/v1/effects/{effect}/commands` synchronously under the hub lock.
pub fn apply_owner_command(shared: &Shared, id: EffectId, req: &EffectCommand) -> std::result::Result<CommandOutcome, ApiError> {
    apply_owner_command_with_retry_lookup(shared, id, req, retry_handler)
}

/// Test helper: apply an owner command using an explicit `Option<Arc<dyn RetryHandler>>`
/// instead of reading the process-global retry registry.
#[cfg(test)]
pub(crate) fn apply_owner_command_with_retry(
    shared: &Shared,
    id: EffectId,
    req: &EffectCommand,
    handler: Option<Arc<dyn RetryHandler>>,
) -> std::result::Result<CommandOutcome, ApiError> {
    apply_owner_command_with_retry_lookup(shared, id, req, |_| handler.clone())
}

fn apply_owner_command_with_retry_lookup(
    shared: &Shared,
    id: EffectId,
    req: &EffectCommand,
    lookup: impl Fn(&str) -> Option<Arc<dyn RetryHandler>>,
) -> std::result::Result<CommandOutcome, ApiError> {
    if !matches!(req.action.as_str(), "authorize" | "deny" | "resolve" | "lookup" | "retry") {
        return Err(api_error(ErrorCode::InvalidSpec, format!("Unknown effect action {:?}: expected authorize, deny, resolve, lookup or retry.", req.action)));
    }
    if req.action == "resolve" && (req.resolve_as.is_none() || req.reason.as_deref().map(str::trim).unwrap_or("").is_empty()) {
        return Err(api_error(ErrorCode::InvalidSpec, "Resolving an effect requires both `as` (confirmed or failed) and a non-empty `reason`."));
    }

    let subject = format!("effect:{}", id.hex());
    let digest = cmd_digest(req);
    let mut core = shared.lock();
    let at = core.clock.wall();
    let owner = core.owner.clone();

    let res = core.commit(&[Who::Hub, Who::Owner], |tx, s| {
        if let Some(prev) = replayed(tx.conn(), req.command_id, &subject, &digest)? {
            return Ok(CommandOutcome { body: prev, replayed: true, wake_publisher: false, drive_hooks: false, proposed: None });
        }
        let row = get(tx.conn(), id)?.ok_or_else(|| refused(ErrorCode::NotFound, format!("There is no effect {}.", id.short())))?;
        if row.revision != req.expected_revision {
            return Err(stale_err(id, req.expected_revision, row.revision));
        }

        let mut wake_publisher = false;
        let mut drive_hooks = false;
        let mut proposed = None;
        let mut deferred_retry = false;

        match req.action.as_str() {
            "authorize" => {
                let detail = req.reason.clone().unwrap_or_else(|| "approved by owner".into());
                // Write the owner's `approval` entry on the record and store its id in Basis.entry.
                let staged = s
                    .sign(
                        tx,
                        &row.docket,
                        "approval",
                        &Who::Owner,
                        None,
                        json!({
                            "what": "effect",
                            "effect": id.hex(),
                            "op_key": row.op_key,
                            "payload": row.payload.as_str(),
                            "detail": detail,
                        }),
                        Vec::new(),
                    )
                    .map_err(|e| refused(ErrorCode::DocketNotWritable, format!("{} cannot record approval here: {e}", row.docket)))?;
                let stored = tx.append_staged(&staged)?;
                let basis = Basis { kind: BasisKind::Approval, entry: Some(stored.id), detail };
                authorize_checked(tx, s, id, basis, None, &at)?;
                if let Some(hook) = owner_command_hook(&row.controller) {
                    hook.on_command(tx, &row, "authorize", None, &at)?;
                }
                wake_publisher = true;
            }
            "deny" => {
                deny(tx, s, id, &at)?;
                drive_hooks = true;
            }
            "resolve" => {
                let as_state = req.resolve_as.expect("checked above");
                let why = req.reason.as_deref().expect("checked above");
                resolve(tx, s, id, as_state, why, &owner, req.receipt.clone(), &at)?;
                if let Some(hook) = owner_command_hook(&row.controller) {
                    hook.on_command(tx, &row, "resolve", Some(as_state), &at)?;
                }
                drive_hooks = true;
                if as_state == ResolveAs::Confirmed {
                    wake_publisher = true;
                }
            }
            "lookup" => {
                if row.state != Unknown {
                    return Err(refused(ErrorCode::InvalidState, format!("Effect {} is {:?}; lookup is only allowed on unknown effects.", id.short(), row.state)));
                }
                // Clear both `next_at` and `absence_proved_at` so an explicit lookup runs
                // even at `MAX_SENDS` with absence previously proved.
                tx.conn().execute(
                    "UPDATE exec_effects SET next_at = NULL, absence_proved_at = NULL, revision = revision + 1, updated_at = ?2 WHERE effect_id = ?1",
                    params![id.hex(), at],
                )?;
                wake_publisher = true;
            }
            "retry" => {
                let ctrl = row.controller.clone();
                let handler = lookup(&ctrl);
                if let Some(h) = handler {
                    let new_id = retry_in_opt(tx, s, id, &at, |tx, s, old, next_key| h.retry(tx, s, old, next_key, &at))?;
                    proposed = new_id;
                    if new_id.is_none() {
                        deferred_retry = true;
                    }
                    if row.state == Unknown {
                        drive_hooks = true;
                    }
                } else if ctrl == "review" {
                    return Err(refused(ErrorCode::InvalidState, "Review hasn't taken over this effect yet."));
                } else if ctrl == "build" {
                    return Err(refused(ErrorCode::InvalidState, "Build hasn't taken over this effect yet."));
                } else {
                    // Owner effects keep the version-bumped fallback.
                    let old_payload = payload_of(tx.conn(), &row.payload)?;
                    let old_op_key = row.op_key.clone();
                    let old_parent = row.parent;
                    let old_run = row.run_id;
                    let old_target = row.target.clone();
                    let new_id = retry_in(tx, s, id, &at, |tx, s, old, next_key| {
                        let bumped = bump_payload_version(&old_op_key, next_key, &old_payload)?;
                        let prop = Proposal {
                            op_key: next_key.to_string(),
                            controller: hooks::OWNER_CONTROLLER,
                            docket: old.docket.clone(),
                            run: old_run,
                            repo: old.repo.clone(),
                            target: old_target,
                            payload: bumped,
                            parent: old_parent,
                        };
                        propose_at(tx, s, &prop, &at)
                    })?;
                    proposed = Some(new_id);
                    if row.state == Unknown {
                        drive_hooks = true;
                    }
                }
            }
            _ => unreachable!("action validated above"),
        }

        let view = views::effect_view(tx.conn(), id)?.ok_or_else(|| anyhow!("effect {} disappeared", id.short()))?;
        let resp_body = if deferred_retry {
            let mut v = serde_json::to_value(&view)?;
            v["retry_queued"] = json!(true);
            v["message"] = json!("Retry queued asynchronously; re-read effects once the new version is proposed.");
            serde_json::to_string(&v)?
        } else {
            serde_json::to_string(&view)?
        };
        store_owner_cmd(tx.conn(), req.command_id, &subject, &digest, &resp_body, &at)?;
        Ok(CommandOutcome { body: resp_body, replayed: false, wake_publisher, drive_hooks, proposed })
    });

    match res {
        Ok((out, _)) => {
            if !out.replayed && matches!(req.action.as_str(), "retry" | "authorize" | "resolve") {
                core.build.check_now.notify_one();
                core.live_changed();
            }
            Ok(out)
        }
        Err(e) => Err(as_api("effect command", e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::ids::GitOid;
    use crate::hub::test_core;
    use axum::body::Body;
    use axum::http::Request;
    use std::collections::HashSet;
    use tower::ServiceExt;

    const AT: &str = "2026-12-13T11:30:00.000Z";
    const SHA1: &str = "4a5b6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e1f2a3b";

    fn oid(s: &str) -> GitOid {
        GitOid::parse(s).unwrap()
    }

    fn approval(detail: &str) -> Basis {
        Basis { kind: BasisKind::Approval, entry: None, detail: detail.into() }
    }

    fn push_proposal(op_key: &str, docket: &str) -> Proposal {
        Proposal {
            op_key: op_key.into(),
            controller: "build",
            docket: docket.into(),
            run: None,
            repo: "Acme/API".into(),
            target: "acme/api refs/heads/wh/D-40".into(),
            payload: Payload::Push { repo: "acme/api".into(), branch: "wh/D-40".into(), new: oid(SHA1), bundle: Digest::of(b"bundle"), lease: None, rewrite: false },
            parent: None,
        }
    }

    fn pr_proposal(op_key: &str, docket: &str, parent: Option<EffectId>) -> Proposal {
        Proposal {
            op_key: op_key.into(),
            controller: "build",
            docket: docket.into(),
            run: None,
            repo: "acme/api".into(),
            target: "acme/api (wh/D-40)".into(),
            payload: Payload::PrCreate {
                repo: "acme/api".into(),
                base: "main".into(),
                branch: "wh/D-40".into(),
                head: oid(SHA1),
                title: "fix: bound retry".into(),
                body: Digest::of(b"PR body"),
                draft: false,
            },
            parent,
        }
    }

    fn reviewers_proposal(op_key: &str, docket: &str, pr: PrRef, parent: Option<EffectId>) -> Proposal {
        Proposal {
            op_key: op_key.into(),
            controller: "build",
            docket: docket.into(),
            run: None,
            repo: "acme/api".into(),
            target: String::new(),
            payload: Payload::ReviewersRequest { repo: "acme/api".into(), pr, reviewers: vec!["dana".into()] },
            parent,
        }
    }

    /// Exhaustive walk over every `(state, on, actor)` with every
    /// combination of guard facts. Proves:
    /// - no two rows ever pass at once (`AmbiguousEdge` never occurs);
    /// - every edge E1..E14 is reached;
    /// - E13 never moves a Proposed row;
    /// - Unknown with no basis never reaches Authorized;
    /// - a failed lookup never passes E10/E10p/E11;
    /// - an older generation never passes E6/E7/E7d/E8(Lost);
    /// - Authorized with `sends > 0` never passes E3.
    #[test]
    fn exhaustive_effect_state_machine_walk() {
        let states: [Option<EffectState>; 9] =
            [None, Some(Proposed), Some(Authorized), Some(Sending), Some(Confirmed), Some(Unknown), Some(Denied), Some(Invalidated), Some(Failed)];
        let sends_vals = [0u32, 1, MAX_SENDS];
        let mut seen_edges = HashSet::new();

        for state in states {
            for on in EffectOn::ALL {
                for actor in EffectActor::ALL {
                    for lookup in LookupFact::ALL {
                        for preconditions in [false, true] {
                            for sends in sends_vals {
                                for has_basis in [false, true] {
                                    for current_gen in [false, true] {
                                        for ready_to_send in [false, true] {
                                            for resolve_as in ResolveAs::ALL {
                                                for absence_proved in [false, true] {
                                                    let facts = EffectFacts { lookup, preconditions, sends, has_basis, current_gen, ready_to_send, resolve_as, absence_proved };
                                                    let res = step(state, on, actor, &facts);
                                                    assert_ne!(res, Err(StepRefusal::AmbiguousEdge), "ambiguous edge for ({state:?}, {on:?}, {actor:?}, {facts:?})");
                                                    if let Ok(s) = res {
                                                        seen_edges.insert(s.edge);
                                                        // Restore invariant: Proposed is never moved by E13.
                                                        if on == EffectOn::Restored {
                                                            assert_ne!(state, Some(Proposed), "E13 must never move Proposed");
                                                        }
                                                        // Basis invariant: Unknown with no basis never reaches Authorized.
                                                        if state == Some(Unknown) && !has_basis {
                                                            assert_ne!(s.to, Authorized, "Unknown with no basis must never reach Authorized");
                                                        }
                                                        // Lookup invariant: failed lookup never leaves Unknown.
                                                        if state == Some(Unknown) && on == EffectOn::Absent {
                                                            assert_eq!(lookup, LookupFact::ProvedAbsent);
                                                        }
                                                        // Generation invariant: older gen never commits E6/E7/E7d/E8(Lost).
                                                        if matches!(on, EffectOn::Sent | EffectOn::Refused | EffectOn::Deferred | EffectOn::Lost) {
                                                            assert!(current_gen);
                                                        }
                                                        // E3 invariant: Authorized with sends > 0 never denied.
                                                        if state == Some(Authorized) && on == EffectOn::Deny {
                                                            assert_eq!(sends, 0);
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        for edge in EffectEdge::ALL {
            assert!(seen_edges.contains(&edge), "edge {edge:?} was never reached in exhaustive walk");
        }
    }

    /// E1, E2 (whole chain), ParentRef validation, repo lower-casing,
    /// and op_key idempotency / v+1 invalidation.
    #[test]
    fn propose_validates_parent_ref_chains_authorize_and_v_plus_one() {
        let mut core = test_core();
        let (ids, _) = core
            .commit(&[Who::Hub], |tx, s| {
                // E1: push -> pr_create -> reviewers_request with ParentRef.
                let push_id = propose_at(tx, s, &push_proposal("build:D-40:open:push:wh/D-40:4a5b:v1", "D-40"), AT)?;
                // Idempotent same op_key + same digest returns same ID.
                let same = propose_at(tx, s, &push_proposal("build:D-40:open:push:wh/D-40:4a5b:v1", "D-40"), AT)?;
                assert_eq!(push_id, same);

                // Repo stored lower-cased.
                let row = get(tx.conn(), push_id)?.unwrap();
                assert_eq!(row.repo, "acme/api");

                // ParentRef under Push parent must be refused (invalid_spec).
                let bad_parent = reviewers_proposal(
                    "build:D-40:open:rerequest:v1",
                    "D-40",
                    PrRef::Parent(ParentRef { from_parent: crate::execution::effect::ParentField::PrNumber }),
                    Some(push_id),
                );
                let err = propose_at(tx, s, &bad_parent, AT).unwrap_err();
                assert_eq!(err.downcast_ref::<Refused>().unwrap().0.code, ErrorCode::InvalidSpec);

                // ParentRef with no parent must also be refused.
                let no_parent =
                    reviewers_proposal("build:D-40:open:rerequest:v1", "D-40", PrRef::Parent(ParentRef { from_parent: crate::execution::effect::ParentField::PrNumber }), None);
                let err = propose_at(tx, s, &no_parent, AT).unwrap_err();
                assert_eq!(err.downcast_ref::<Refused>().unwrap().0.code, ErrorCode::InvalidSpec);

                let pr_id = propose_at(tx, s, &pr_proposal("build:D-40:open:pr:wh/D-40:v1", "D-40", Some(push_id)), AT)?;
                let rev_id = propose_at(
                    tx,
                    s,
                    &reviewers_proposal(
                        "build:D-40:open:rerequest:v1",
                        "D-40",
                        PrRef::Parent(ParentRef { from_parent: crate::execution::effect::ParentField::PrNumber }),
                        Some(pr_id),
                    ),
                    AT,
                )?;
                // Before parent confirms, child target has placeholder.
                assert_eq!(get(tx.conn(), rev_id)?.unwrap().target, "acme/api (the PR its parent opens)");

                // E2 on root authorizes the whole chain in one transaction with one basis.
                authorize_checked(tx, s, push_id, approval("approved open gate"), None, AT)?;
                for id in [push_id, pr_id, rev_id] {
                    let r = get(tx.conn(), id)?.unwrap();
                    assert_eq!(r.state, Authorized);
                    assert_eq!(r.basis.as_ref().unwrap().detail, "approved open gate");
                }

                // Proposing v2 of push invalidates v1 (E4, newer_version) and cascades parent_failed to children.
                let push_v2 = propose_at(tx, s, &push_proposal("build:D-40:open:push:wh/D-40:4a5b:v2", "D-40"), AT)?;
                assert_eq!(get(tx.conn(), push_id)?.unwrap().state, Invalidated);
                assert_eq!(get(tx.conn(), push_id)?.unwrap().reason, Some(ReasonCode::NewerVersion));
                assert_eq!(get(tx.conn(), pr_id)?.unwrap().state, Invalidated);
                assert_eq!(get(tx.conn(), pr_id)?.unwrap().reason, Some(ReasonCode::ParentFailed));
                assert_eq!(get(tx.conn(), rev_id)?.unwrap().state, Invalidated);
                assert_eq!(get(tx.conn(), rev_id)?.unwrap().reason, Some(ReasonCode::ParentFailed));
                assert_eq!(get(tx.conn(), push_v2)?.unwrap().state, Proposed);
                Ok((push_id, pr_id, rev_id, push_v2))
            })
            .unwrap();
        assert_ne!(ids.0, ids.3);
    }

    /// E3 (deny Proposed, deny Authorized unsent, refuse deny after send), E4, E12 (resolve + resolve_children),
    /// and E14 (retry at MAX_SENDS with absence_proved_at proposing v<n+1> in one transaction).
    #[test]
    fn deny_resolve_and_e14_retry_in_one_transaction() {
        let mut core = test_core();
        core.commit(&[Who::Hub], |tx, s| {
            // E3: deny Proposed.
            let e1 = propose_at(tx, s, &push_proposal("build:D-41:open:push:wh/D-41:4a5b:v1", "D-41"), AT)?;
            deny(tx, s, e1, AT)?;
            assert_eq!(get(tx.conn(), e1)?.unwrap().state, Denied);

            // E3: deny Authorized with sends == 0 succeeds; sends == 1 refused.
            let e2 = propose_at(tx, s, &push_proposal("build:D-42:open:push:wh/D-42:4a5b:v1", "D-42"), AT)?;
            authorize_checked(tx, s, e2, approval("ok"), None, AT)?;
            tx.conn().execute("UPDATE exec_effects SET sends = 1 WHERE effect_id = ?1", [e2.hex()])?;
            let err = deny(tx, s, e2, AT).unwrap_err();
            assert_eq!(err.downcast_ref::<Refused>().unwrap().0.code, ErrorCode::InvalidState);

            // E12: resolve Unknown PR as Confirmed resolves child ReviewersRequest target in same tx.
            let pr = propose_at(tx, s, &pr_proposal("build:D-43:open:pr:wh/D-43:v1", "D-43", None), AT)?;
            let rev = propose_at(
                tx,
                s,
                &reviewers_proposal("build:D-43:open:rerequest:v1", "D-43", PrRef::Parent(ParentRef { from_parent: crate::execution::effect::ParentField::PrNumber }), Some(pr)),
                AT,
            )?;
            tx.conn().execute("UPDATE exec_effects SET state = 'unknown', reason = 'lookup_needed' WHERE effect_id = ?1", [pr.hex()])?;
            let rcpt = ProviderReceipt::Pr { number: 88, url: "https://github.com/acme/api/pull/88".into(), reused: false };
            resolve(tx, s, pr, ResolveAs::Confirmed, "checked GitHub, #88 is open", "owner", Some(rcpt), AT)?;
            let pr_after = get(tx.conn(), pr)?.unwrap();
            assert_eq!(pr_after.state, Confirmed);
            assert_eq!(pr_after.reason, Some(ReasonCode::Resolved));
            assert_eq!(pr_after.resolved_by.as_deref(), Some("owner"));
            assert_eq!(get(tx.conn(), rev)?.unwrap().target, "acme/api#88");

            // E14: Unknown at MAX_SENDS without absence_proved_at refused;
            // with absence_proved_at set, E14 marks Failed (retried) and proposes v2 in the SAME tx.
            let reply_v1 = propose_at(
                tx,
                s,
                &Proposal {
                    op_key: "review:acme/api#61:r2:reply:9001:v1".into(),
                    controller: "review",
                    docket: "D-44".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#61".into(),
                    payload: Payload::CommentReply {
                        repo: "acme/api".into(),
                        pr: 61,
                        reply_to: 9001,
                        body: format!("Fixed.\n\n{}", effect_marker("review:acme/api#61:r2:reply:9001:v1")),
                    },
                    parent: None,
                },
                AT,
            )?;
            tx.conn().execute("UPDATE exec_effects SET state = 'unknown', sends = 3, reason = 'lookup_needed' WHERE effect_id = ?1", [reply_v1.hex()])?;
            // Without absence_proved_at -> refused.
            let err = retry_in(tx, s, reply_v1, AT, |_, _, _, _| unreachable!()).unwrap_err();
            assert_eq!(err.downcast_ref::<Refused>().unwrap().0.code, ErrorCode::InvalidState);

            // With absence_proved_at -> succeeds atomically!
            tx.conn().execute("UPDATE exec_effects SET absence_proved_at = ?2, revision = revision + 1 WHERE effect_id = ?1", params![reply_v1.hex(), AT])?;
            let reply_v2 = retry_in(tx, s, reply_v1, AT, |tx, s, old, next_key| {
                assert_eq!(old.state, Failed);
                assert_eq!(old.reason, Some(ReasonCode::Retried));
                assert_eq!(next_key, "review:acme/api#61:r2:reply:9001:v2");
                let prop = Proposal {
                    op_key: next_key.into(),
                    controller: "review",
                    docket: old.docket.clone(),
                    run: old.run,
                    repo: old.repo.clone(),
                    target: old.target.clone(),
                    payload: Payload::CommentReply { repo: "acme/api".into(), pr: 61, reply_to: 9001, body: format!("Fixed.\n\n{}", effect_marker(next_key)) },
                    parent: None,
                };
                propose_at(tx, s, &prop, AT)
            })?;
            assert_eq!(get(tx.conn(), reply_v1)?.unwrap().state, Failed);
            assert_eq!(get(tx.conn(), reply_v1)?.unwrap().reason, Some(ReasonCode::Retried));
            let v2_row = get(tx.conn(), reply_v2)?.unwrap();
            assert_eq!(v2_row.state, Proposed);
            assert_eq!(v2_row.op_key, "review:acme/api#61:r2:reply:9001:v2");
            Ok(())
        })
        .unwrap();
    }

    /// Owner routes: list, detail (with lookups), command replay, stale_revision,
    /// and 403 refusal from a managed pane (`block`) or run token (`Bearer`).
    #[tokio::test]
    async fn routes_serve_effects_replay_commands_and_refuse_panes() {
        let shared = Shared::new(test_core());
        let id = {
            let mut core = shared.lock();
            core.agents.by_block.insert("b1".into(), crate::agents::Tracked::on_for_test("D-50", "claude"));
            core.commit(&[Who::Hub], |tx, s| propose_at(tx, s, &push_proposal("build:D-50:open:push:wh/D-50:4a5b:v1", "D-50"), AT)).unwrap().0
        };
        record_lookup(id, AT.into(), "absent", None);

        let app = routes().with_state(shared.clone());

        // GET /api/v1/effects
        let res = app.clone().oneshot(Request::get("/api/v1/effects?docket=D-50").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert_eq!(body["effects"].as_array().unwrap().len(), 1);
        assert_eq!(body["effects"][0]["effect"], id.hex());

        // GET /api/v1/effects/{effect} includes lookups.
        let res = app.clone().oneshot(Request::get(format!("/api/v1/effects/{}", id.hex())).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert_eq!(body["lookups"].as_array().unwrap().len(), 1);
        assert_eq!(body["lookups"][0]["found"], "absent");

        let cmd_id = CommandId(cs::new_id()).hex();
        // Refused with `block` in body (managed pane).
        let req_block = Request::post(format!("/api/v1/effects/{}/commands", id.hex()))
            .header("content-type", "application/json")
            .body(Body::from(json!({ "command_id": cmd_id, "action": "authorize", "expected_revision": 1, "block": "b1" }).to_string()))
            .unwrap();
        let res = app.clone().oneshot(req_block).await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);

        // Refused with Bearer run token header.
        let req_tok = Request::post(format!("/api/v1/effects/{}/commands", id.hex()))
            .header("content-type", "application/json")
            .header("authorization", "Bearer tok_123")
            .body(Body::from(json!({ "command_id": cmd_id, "action": "authorize", "expected_revision": 1 }).to_string()))
            .unwrap();
        let res = app.clone().oneshot(req_tok).await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);

        // Owner authorize succeeds, and replaying the same command_id returns identical bytes with x-wh-replayed.
        let payload = json!({ "command_id": cmd_id, "action": "authorize", "expected_revision": 1 }).to_string();
        let res1 = app
            .clone()
            .oneshot(Request::post(format!("/api/v1/effects/{}/commands", id.hex())).header("content-type", "application/json").body(Body::from(payload.clone())).unwrap())
            .await
            .unwrap();
        assert_eq!(res1.status(), StatusCode::OK);
        assert!(res1.headers().get("x-wh-replayed").is_none());
        let b1 = axum::body::to_bytes(res1.into_body(), 1 << 20).await.unwrap();
        let v1: Value = serde_json::from_slice(&b1).unwrap();
        assert_eq!(v1["state"], "authorized");
        assert_eq!(v1["revision"], 2);

        let res2 = app
            .clone()
            .oneshot(Request::post(format!("/api/v1/effects/{}/commands", id.hex())).header("content-type", "application/json").body(Body::from(payload)).unwrap())
            .await
            .unwrap();
        assert_eq!(res2.status(), StatusCode::OK);
        assert_eq!(res2.headers().get("x-wh-replayed").and_then(|v| v.to_str().ok()), Some("true"));
        let b2 = axum::body::to_bytes(res2.into_body(), 1 << 20).await.unwrap();
        assert_eq!(b1, b2);
        // Owner authorize wrote an approval entry on the record and stored its sha256 id in Basis.entry.
        let basis_entry = v1["basis"]["entry"].as_str().expect("authorize must record Basis.entry");
        assert!(basis_entry.starts_with("sha256:"), "expected sha256 entry id, got {basis_entry:?}");
        let entries = shared.lock().store.entries("D-50").unwrap();
        assert!(
            entries.iter().any(|e| e.id == basis_entry && e.entry().ok().is_some_and(|ent| ent.kind == "approval" && ent.actor.typ == "person")),
            "approval entry signed by owner must exist on record with matching id"
        );

        clear_lookups(id);
    }

    /// Marker and repo/branch validation: propose_at refuses missing/mismatched markers,
    /// invalid repos, and invalid git branch names; bump_payload_version refuses missing `v=`.
    #[test]
    fn r1_s6_markers_and_repo_branch_validation() {
        let mut core = test_core();
        core.commit(&[Who::Hub], |tx, s| {
            // 1. CommentReply without trailing effect_marker -> InvalidSpec.
            let op_r = "review:acme/api#61:r1:reply:9001:v1";
            let bad_reply = Proposal {
                op_key: op_r.into(),
                controller: "review",
                docket: "D-60".into(),
                run: None,
                repo: "acme/api".into(),
                target: "acme/api#61".into(),
                payload: Payload::CommentReply { repo: "acme/api".into(), pr: 61, reply_to: 9001, body: "Missing marker.".into() },
                parent: None,
            };
            assert_eq!(propose_at(tx, s, &bad_reply, AT).unwrap_err().downcast_ref::<Refused>().unwrap().0.code, ErrorCode::InvalidSpec);

            // 2. IssueComment with marker in the middle (not at end) -> InvalidSpec.
            let op_c = "build:D-60:a1:answers:v1";
            let bad_comment = Proposal {
                op_key: op_c.into(),
                controller: "build",
                docket: "D-60".into(),
                run: None,
                repo: "acme/api".into(),
                target: "acme/api#61".into(),
                payload: Payload::IssueComment { repo: "acme/api".into(), number: 61, body: format!("{} trailing", effect_marker(op_c)) },
                parent: None,
            };
            assert_eq!(propose_at(tx, s, &bad_comment, AT).unwrap_err().downcast_ref::<Refused>().unwrap().0.code, ErrorCode::InvalidSpec);

            // 3. ReviewPost without <!-- pr-review {marker} --> in body -> InvalidSpec.
            let op_rev = "review:acme/api#61:r1:post:v1";
            let bad_rev_body = Proposal {
                op_key: op_rev.into(),
                controller: "review",
                docket: "D-60".into(),
                run: None,
                repo: "acme/api".into(),
                target: "acme/api#61".into(),
                payload: Payload::ReviewPost {
                    repo: "acme/api".into(),
                    pr: 61,
                    head: oid(SHA1),
                    marker: format!("round=1 head={SHA1} v=1"),
                    review: json!({"event": "COMMENT", "commit_id": SHA1, "body": "No HTML tag.", "comments": []}),
                },
                parent: None,
            };
            assert_eq!(propose_at(tx, s, &bad_rev_body, AT).unwrap_err().downcast_ref::<Refused>().unwrap().0.code, ErrorCode::InvalidSpec);

            // 4. ReviewPost with mismatched v=2 on :v1 op_key -> InvalidSpec.
            let bad_rev_ver = Proposal {
                op_key: op_rev.into(),
                controller: "review",
                docket: "D-60".into(),
                run: None,
                repo: "acme/api".into(),
                target: "acme/api#61".into(),
                payload: Payload::ReviewPost {
                    repo: "acme/api".into(),
                    pr: 61,
                    head: oid(SHA1),
                    marker: format!("round=1 head={SHA1} v=2"),
                    review: json!({"event": "COMMENT", "commit_id": SHA1, "body": format!("Hi\n<!-- pr-review round=1 head={SHA1} v=2 -->"), "comments": []}),
                },
                parent: None,
            };
            assert_eq!(propose_at(tx, s, &bad_rev_ver, AT).unwrap_err().downcast_ref::<Refused>().unwrap().0.code, ErrorCode::InvalidSpec);

            // 4b. ReviewPost with missing/bad round= or missing/mismatched head= -> InvalidSpec.
            let other_sha = "5b6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e1f2a3b4c";
            for bad_marker in [
                format!("head={SHA1} v=1"),
                format!("round=0 head={SHA1} v=1"),
                "round=1 v=1".to_string(),
                format!("round=1 head={other_sha} v=1"),
                format!("round=1 round=2 head={SHA1} v=1"),
            ] {
                let p = Proposal {
                    op_key: op_rev.into(),
                    controller: "review",
                    docket: "D-60".into(),
                    run: None,
                    repo: "acme/api".into(),
                    target: "acme/api#61".into(),
                    payload: Payload::ReviewPost {
                        repo: "acme/api".into(),
                        pr: 61,
                        head: oid(SHA1),
                        marker: bad_marker.clone(),
                        review: json!({"event": "COMMENT", "commit_id": SHA1, "body": format!("Hi\n<!-- pr-review {bad_marker} -->"), "comments": []}),
                    },
                    parent: None,
                };
                assert_eq!(propose_at(tx, s, &p, AT).unwrap_err().downcast_ref::<Refused>().unwrap().0.code, ErrorCode::InvalidSpec, "marker {bad_marker:?} must be refused");
            }

            // 5. bump_payload_version refuses a ReviewPost marker missing `v=`.
            let no_v_payload = Payload::ReviewPost {
                repo: "acme/api".into(),
                pr: 61,
                head: oid(SHA1),
                marker: format!("round=1 head={SHA1}"),
                review: json!({"event": "COMMENT", "body": format!("<!-- pr-review round=1 head={SHA1} -->")}),
            };
            assert!(bump_payload_version(op_rev, "review:acme/api#61:r1:post:v2", &no_v_payload).is_err());

            // 6. Invalid repo names -> InvalidSpec.
            for bad_repo in ["acme", "acme/api/extra", "../evil/repo", "acme/a b", "acme/api?x=1"] {
                let mut p = push_proposal("build:D-60:push:b:v1", "D-60");
                p.repo = bad_repo.into();
                if let Payload::Push { ref mut repo, .. } = p.payload {
                    *repo = bad_repo.into();
                }
                assert_eq!(propose_at(tx, s, &p, AT).unwrap_err().downcast_ref::<Refused>().unwrap().0.code, ErrorCode::InvalidSpec, "bad repo {bad_repo:?}");
            }

            // 7. Invalid branch names -> InvalidSpec.
            for bad_branch in ["", "@", "-bad", "a..b", "a//b", "a/b.lock", "a@{1}", "a b", "a~1", "/lead", "trail/"] {
                assert!(!branch_ok(bad_branch), "expected invalid branch {bad_branch:?}");
                let mut p = push_proposal("build:D-60:push:b:v1", "D-60");
                if let Payload::Push { ref mut branch, .. } = p.payload {
                    *branch = bad_branch.into();
                }
                assert_eq!(propose_at(tx, s, &p, AT).unwrap_err().downcast_ref::<Refused>().unwrap().0.code, ErrorCode::InvalidSpec, "bad branch {bad_branch:?}");
            }
            assert!(branch_ok("wh/D-40"));
            assert!(branch_ok("feat/eng-445-retries"));
            Ok(())
        })
        .unwrap();
    }

    /// Retry without a registered handler answers 409 invalid_state
    /// for review/build effects, keeps fallback for owner effects, and settled() returns Err on unknown ID.
    #[tokio::test]
    async fn r1_open2_retry_handler_and_settled_returns_err() {
        let _retry_guard = guard_retry_registry().await;
        let shared = Shared::new(test_core());

        // settled() on unknown effect returns Err instead of panicking.
        let unknown = EffectId(cs::new_id());
        assert!(settled(&shared, unknown, Duration::from_millis(20)).await.is_err());

        let op_rev = "review:acme/api#61:r1:reply:9001:v1";
        let op_bld = "build:D-61:a1:answers:v1";
        let op_own = "owner:D-61:note:v1";

        let (rev_id, bld_id, own_id) = {
            let mut core = shared.lock();
            core.commit(&[Who::Hub], |tx, s| {
                let r = propose_at(
                    tx,
                    s,
                    &Proposal {
                        op_key: op_rev.into(),
                        controller: "review",
                        docket: "D-61".into(),
                        run: None,
                        repo: "acme/api".into(),
                        target: "acme/api#61".into(),
                        payload: Payload::CommentReply { repo: "acme/api".into(), pr: 61, reply_to: 9001, body: format!("Hi.\n\n{}", effect_marker(op_rev)) },
                        parent: None,
                    },
                    AT,
                )?;
                let b = propose_at(
                    tx,
                    s,
                    &Proposal {
                        op_key: op_bld.into(),
                        controller: "build",
                        docket: "D-61".into(),
                        run: None,
                        repo: "acme/api".into(),
                        target: "acme/api#61".into(),
                        payload: Payload::IssueComment { repo: "acme/api".into(), number: 61, body: format!("Ans.\n\n{}", effect_marker(op_bld)) },
                        parent: None,
                    },
                    AT,
                )?;
                let o = propose_at(
                    tx,
                    s,
                    &Proposal {
                        op_key: op_own.into(),
                        controller: hooks::OWNER_CONTROLLER,
                        docket: "D-61".into(),
                        run: None,
                        repo: "acme/api".into(),
                        target: "acme/api#61".into(),
                        payload: Payload::IssueComment { repo: "acme/api".into(), number: 61, body: format!("Note.\n\n{}", effect_marker(op_own)) },
                        parent: None,
                    },
                    AT,
                )?;
                for id in [r, b, o] {
                    tx.conn().execute("UPDATE exec_effects SET state = 'failed', reason = 'provider_refused' WHERE effect_id = ?1", [id.hex()])?;
                }
                Ok((r, b, o))
            })
            .unwrap()
            .0
        };

        let make_retry =
            || EffectCommand { command_id: CommandId(cs::new_id()), action: "retry".into(), expected_revision: 1, resolve_as: None, receipt: None, reason: None, block: None };

        // Review and build without a RetryHandler answer 409 invalid_state (tested
        // via explicit `None` so this never depends on global registry state).
        let err_r = apply_owner_command_with_retry(&shared, rev_id, &make_retry(), None).err().expect("review retry without handler must fail");
        assert_eq!(err_r.code, ErrorCode::InvalidState);
        assert!(err_r.message.contains("Review hasn't taken over"));

        let err_b = apply_owner_command_with_retry(&shared, bld_id, &make_retry(), None).err().expect("build retry without handler must fail");
        assert_eq!(err_b.code, ErrorCode::InvalidState);
        assert!(err_b.message.contains("Build hasn't taken over"));

        // Owner effect keeps fallback and proposes v2 with bumped marker.
        let out_o = apply_owner_command_with_retry(&shared, own_id, &make_retry(), None).unwrap();
        let new_id = out_o.proposed.expect("owner retry must propose v2");
        let new_row = get(shared.lock().store.conn(), new_id).unwrap().unwrap();
        assert_eq!(new_row.op_key, "owner:D-61:note:v2");
        assert_eq!(new_row.state, Proposed);
    }

    /// The owner's plain shell in a Rex pane can authorize an
    /// effect and act on a lineage, while an agent pane (in `agents.by_block`
    /// or `mirror.panes` with `is_agent()`) or a run token is refused with 403.
    #[tokio::test]
    async fn r1_s2_plain_shell_pane_can_authorize_and_agent_pane_cannot() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let shared = Shared::new(crate::hub::test_core());
        let (eff1, eff2, docket) = {
            let mut core = shared.lock();
            let d = core.open(&Who::Owner, "Plain pane test", json!({})).unwrap();
            // Register a plain shell pane (not an agent) and two agent panes:
            // one via `mirror.panes` (`is_agent()`) and one via `agents.by_block`.
            let mut shell = crate::mirror::Pane::new("session:wh", "block:shell");
            shell.process = Some("zsh".into());
            core.mirror.panes.insert("block:shell".into(), shell);

            let mut agent_mirror = crate::mirror::Pane::new("session:wh", "block:agent-mirror");
            agent_mirror.records.insert(String::new(), crate::mirror::Record { app: Some("claude-code".into()), ..Default::default() });
            core.mirror.panes.insert("block:agent-mirror".into(), agent_mirror);

            core.agents.by_block.insert("block:agent-tracked".into(), crate::agents::Tracked::on_for_test(&d, "claude"));

            let op1 = format!("owner:{d}:plain1:v1");
            let op2 = format!("owner:{d}:plain2:v1");
            let (e1, e2) = core
                .commit(&[Who::Hub, Who::Owner], |tx, s| {
                    let a = propose_at(
                        tx,
                        s,
                        &Proposal {
                            op_key: op1.clone(),
                            controller: hooks::OWNER_CONTROLLER,
                            docket: d.clone(),
                            run: None,
                            repo: "acme/api".into(),
                            target: "acme/api#1".into(),
                            payload: Payload::IssueComment { repo: "acme/api".into(), number: 1, body: format!("Hi\n\n{}", effect_marker(&op1)) },
                            parent: None,
                        },
                        AT,
                    )?;
                    let b = propose_at(
                        tx,
                        s,
                        &Proposal {
                            op_key: op2.clone(),
                            controller: hooks::OWNER_CONTROLLER,
                            docket: d.clone(),
                            run: None,
                            repo: "acme/api".into(),
                            target: "acme/api#2".into(),
                            payload: Payload::IssueComment { repo: "acme/api".into(), number: 2, body: format!("Hi\n\n{}", effect_marker(&op2)) },
                            parent: None,
                        },
                        AT,
                    )?;
                    Ok((a, b))
                })
                .unwrap()
                .0;
            (e1, e2, d)
        };

        let app = crate::server::router(shared.clone());

        let send = |uri: String, block: Option<&str>, run_tok: Option<&str>, body: Value| {
            let app = app.clone();
            let block = block.map(str::to_string);
            let run_tok = run_tok.map(str::to_string);
            async move {
                let mut req = Request::builder().method("POST").uri(uri).header("host", "localhost").header("x-wheelhouse", "cli").header("content-type", "application/json");
                if let Some(ref b) = block {
                    req = req.header("x-wh-block", b);
                }
                if let Some(ref t) = run_tok {
                    req = req.header("x-wh-run-token", t);
                }
                let res = app.oneshot(req.body(Body::from(body.to_string())).unwrap()).await.unwrap();
                let st = res.status().as_u16();
                let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
                (st, String::from_utf8_lossy(&bytes).into_owned())
            }
        };

        // 1. Agent panes (mirror is_agent() and agents.by_block) and run tokens are refused (403).
        for (why, block, tok) in
            [("mirror agent pane", Some("block:agent-mirror"), None), ("tracked agent pane", Some("block:agent-tracked"), None), ("run token", None, Some("whrun1_tok"))]
        {
            let mut body = json!({ "command_id": CommandId(cs::new_id()).hex(), "action": "authorize", "expected_revision": 1 });
            if let Some(b) = block {
                body["block"] = json!(b);
            }
            let (st, resp) = send(format!("/api/v1/effects/{}/commands", eff1.hex()), block, tok, body).await;
            assert_eq!(st, 403, "{why} on effect must be refused: {resp}");

            let mut lbody = json!({ "command_id": CommandId(cs::new_id()).hex(), "action": "preview_move" });
            if let Some(b) = block {
                lbody["block"] = json!(b);
            }
            let (st, resp) = send(format!("/api/v1/lineages/build:{docket}/commands"), block, tok, lbody).await;
            assert_eq!(st, 403, "{why} on lineage must be refused: {resp}");
        }

        // 2. Owner's plain shell in a Rex pane (both zsh pane in mirror and plain untracked shell) succeeds!
        let (st, resp) = send(
            format!("/api/v1/effects/{}/commands", eff1.hex()),
            Some("block:shell"),
            None,
            json!({ "command_id": CommandId(cs::new_id()).hex(), "action": "authorize", "expected_revision": 1, "block": "block:shell" }),
        )
        .await;
        assert_eq!(st, 200, "owner plain zsh pane must authorize: {resp}");

        let (st, resp) = send(
            format!("/api/v1/effects/{}/commands", eff2.hex()),
            Some("owner-shell"),
            None,
            json!({ "command_id": CommandId(cs::new_id()).hex(), "action": "authorize", "expected_revision": 1, "block": "owner-shell" }),
        )
        .await;
        assert_eq!(st, 200, "owner plain untracked Rex pane must authorize: {resp}");

        // Lineage route also passes a plain shell pane (404 for absent lineage, never 403).
        let (st, resp) = send(
            format!("/api/v1/lineages/build:{docket}/commands"),
            Some("block:shell"),
            None,
            json!({ "command_id": CommandId(cs::new_id()).hex(), "action": "preview_move", "block": "block:shell" }),
        )
        .await;
        assert_eq!(st, 404, "owner plain zsh pane must pass lineage gate: {resp}");
    }

    #[tokio::test]
    async fn owner_command_hook_is_registered_per_controller_not_hardcoded() {
        let src = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/control/effects.rs")).unwrap();
        let prod = src.split("#[cfg(test)]\nmod tests").next().unwrap();
        assert!(!prod.contains("settle_gate_ask_for_effect"), "control::effects must use a registered per-controller owner-command hook, not hard-code Build");

        let _guard = guard_retry_registry().await;
        crate::build::register_hooks();
        assert!(owner_command_hook("build").is_some(), "build::register_hooks must register build's owner-command hook");

        struct RecordingHook {
            fail_on: Option<&'static str>,
        }
        impl OwnerCommandHook for RecordingHook {
            fn on_command(&self, tx: &mut Tx<'_>, row: &EffectRow, action: &str, resolve_as: Option<ResolveAs>, _at: &str) -> Result<()> {
                if self.fail_on == Some(action) {
                    anyhow::bail!("simulated hook failure on {action}");
                }
                let val = format!("{action}:{:?}:{}", resolve_as, row.effect_id.short());
                tx.conn().execute("INSERT OR REPLACE INTO meta (k, v) VALUES ('test.owner_cmd_hook', ?1)", [val])?;
                Ok(())
            }
        }
        register_owner_command("custom_hook_ctl", Arc::new(RecordingHook { fail_on: None }));

        let shared = Shared::new(crate::hub::test_core());
        let (docket, id_auth, id_res) = {
            let mut core = shared.lock();
            let d = core.open(&Who::Owner, "Hook test", json!({})).unwrap();
            let op1 = format!("custom:{d}:a:v1");
            let op2 = format!("custom:{d}:b:v1");
            let ((id1, id2), _) = core
                .commit(&[Who::Hub], |tx, s| {
                    let e1 = propose_at(
                        tx,
                        s,
                        &Proposal {
                            op_key: op1.clone(),
                            controller: "custom_hook_ctl",
                            docket: d.clone(),
                            run: None,
                            repo: "acme/api".into(),
                            target: "acme/api#1".into(),
                            payload: Payload::IssueComment { repo: "acme/api".into(), number: 1, body: format!("a\n\n{}", effect_marker(&op1)) },
                            parent: None,
                        },
                        "2026-12-16T12:00:00.000Z",
                    )?;
                    let e2 = propose_at(
                        tx,
                        s,
                        &Proposal {
                            op_key: op2.clone(),
                            controller: "custom_hook_ctl",
                            docket: d.clone(),
                            run: None,
                            repo: "acme/api".into(),
                            target: "acme/api#2".into(),
                            payload: Payload::IssueComment { repo: "acme/api".into(), number: 2, body: format!("b\n\n{}", effect_marker(&op2)) },
                            parent: None,
                        },
                        "2026-12-16T12:00:00.000Z",
                    )?;
                    tx.conn().execute("UPDATE exec_effects SET state = 'unknown' WHERE effect_id = ?1", [e2.hex()])?;
                    Ok((e1, e2))
                })
                .unwrap();
            (d, id1, id2)
        };
        let _ = docket;

        // 1. Failing hook rolls back the authorize transaction atomically.
        register_owner_command("custom_hook_ctl", Arc::new(RecordingHook { fail_on: Some("authorize") }));
        let err = apply_owner_command(
            &shared,
            id_auth,
            &EffectCommand {
                command_id: CommandId(cs::new_id()),
                action: "authorize".into(),
                expected_revision: 1,
                reason: Some("ok".into()),
                resolve_as: None,
                receipt: None,
                block: None,
            },
        )
        .err()
        .expect("hook failure must abort authorize");
        assert_eq!(err.code, ErrorCode::Unavailable);
        assert_eq!(get(shared.lock().store.conn(), id_auth).unwrap().unwrap().state, EffectState::Proposed, "hook error must roll back authorize");

        // 2. Succeeding hook runs in the same transaction on authorize and resolve.
        register_owner_command("custom_hook_ctl", Arc::new(RecordingHook { fail_on: None }));
        apply_owner_command(
            &shared,
            id_auth,
            &EffectCommand {
                command_id: CommandId(cs::new_id()),
                action: "authorize".into(),
                expected_revision: 1,
                reason: Some("ok".into()),
                resolve_as: None,
                receipt: None,
                block: None,
            },
        )
        .unwrap();
        let meta_auth = shared.lock().store.meta_get("test.owner_cmd_hook").unwrap().unwrap();
        assert!(meta_auth.starts_with("authorize:None:"), "unexpected hook meta: {meta_auth}");

        apply_owner_command(
            &shared,
            id_res,
            &EffectCommand {
                command_id: CommandId(cs::new_id()),
                action: "resolve".into(),
                expected_revision: 1,
                reason: Some("saw it".into()),
                resolve_as: Some(ResolveAs::Confirmed),
                receipt: Some(ProviderReceipt::Comment { id: 9, url: "u".into() }),
                block: None,
            },
        )
        .unwrap();
        let meta_res = shared.lock().store.meta_get("test.owner_cmd_hook").unwrap().unwrap();
        assert!(meta_res.starts_with("resolve:Some(Confirmed):"), "unexpected resolve hook meta: {meta_res}");
    }

    #[tokio::test]
    async fn scoped_owner_command_hook_restores_on_drop() {
        struct NoopRetry;
        impl RetryHandler for NoopRetry {
            fn retry(&self, _tx: &mut Tx<'_>, _s: &mut Signer<'_>, _old: &EffectView, _next_op_key: &str, _at: &str) -> Result<Option<EffectId>> {
                Ok(None)
            }
        }
        struct NoopOwner;
        impl OwnerCommandHook for NoopOwner {
            fn on_command(&self, _tx: &mut crate::store::Tx<'_>, _row: &EffectRow, _action: &str, _resolve_as: Option<ResolveAs>, _at: &str) -> Result<()> {
                Ok(())
            }
        }

        let ctl = "scoped_owner_hook_test";
        assert!(owner_command_hook(ctl).is_none());
        {
            let _guard = scoped_retry_handler(ctl, Arc::new(NoopRetry)).await.with_owner_command(Arc::new(NoopOwner));
            assert!(has_scoped_owner_command_override(ctl));
            assert!(owner_command_hook(ctl).is_some());
        }
        assert!(!has_scoped_owner_command_override(ctl));
        assert!(owner_command_hook(ctl).is_none());
    }

    #[tokio::test]
    async fn s141_t23_effect_payload_preview_route() {
        let shared = Shared::new(test_core());
        let at = "2026-12-20T12:00:00.000Z";
        let sha1 = GitOid::parse(&"1".repeat(40)).unwrap();
        let sha2 = GitOid::parse(&"2".repeat(40)).unwrap();
        let bundle_d = Digest::of(b"fake-bundle");
        let pr_body = "## Summary\n- Fix remote preview\n";
        let pr_body_d = Digest::of(pr_body.as_bytes());
        let missing_body_d = Digest::of(b"never-stored-body");

        let ids = {
            let mut core = shared.lock();
            let docket = core.open(&Who::Owner, "Effect payload preview test", json!({})).unwrap();
            let (ids, _) = core
                .commit(&[Who::Hub], |tx, s| {
                    tx.conn().execute(
                        "INSERT OR IGNORE INTO blobs (digest, size, bytes, added_at) VALUES (?1, ?2, ?3, ?4)",
                        params![pr_body_d.hex(), pr_body.len() as i64, pr_body.as_bytes(), at],
                    )?;
                    let e_push = propose_at(
                        tx,
                        s,
                        &Proposal {
                            op_key: "build:acme/api:D-1:push:v1".into(),
                            controller: "build",
                            docket: docket.clone(),
                            run: None,
                            repo: "acme/api".into(),
                            target: "acme/api refs/heads/wh/D-1".into(),
                            payload: Payload::Push {
                                repo: "acme/api".into(),
                                branch: "wh/D-1".into(),
                                new: sha2.clone(),
                                bundle: bundle_d.clone(),
                                lease: Some(sha1.clone()),
                                rewrite: true,
                            },
                            parent: None,
                        },
                        at,
                    )?;
                    let e_pr = propose_at(
                        tx,
                        s,
                        &Proposal {
                            op_key: "build:acme/api:D-1:pr:v1".into(),
                            controller: "build",
                            docket: docket.clone(),
                            run: None,
                            repo: "acme/api".into(),
                            target: "acme/api wh/D-1 -> main".into(),
                            payload: Payload::PrCreate {
                                repo: "acme/api".into(),
                                base: "main".into(),
                                branch: "wh/D-1".into(),
                                head: sha2.clone(),
                                title: "feat: remote preview".into(),
                                body: pr_body_d.clone(),
                                draft: false,
                            },
                            parent: None,
                        },
                        at,
                    )?;
                    let e_pr_missing = propose_at(
                        tx,
                        s,
                        &Proposal {
                            op_key: "build:acme/api:D-1:pr-missing:v1".into(),
                            controller: "build",
                            docket: docket.clone(),
                            run: None,
                            repo: "acme/api".into(),
                            target: "acme/api wh/D-1 -> main".into(),
                            payload: Payload::PrCreate {
                                repo: "acme/api".into(),
                                base: "main".into(),
                                branch: "wh/D-1".into(),
                                head: sha2.clone(),
                                title: "draft without body blob".into(),
                                body: missing_body_d.clone(),
                                draft: true,
                            },
                            parent: None,
                        },
                        at,
                    )?;
                    let e_review = propose_at(
                        tx,
                        s,
                        &Proposal {
                            op_key: "review:acme/api#61:r1:post:v1".into(),
                            controller: "review",
                            docket: docket.clone(),
                            run: None,
                            repo: "acme/api".into(),
                            target: "acme/api#61".into(),
                            payload: Payload::ReviewPost {
                                repo: "acme/api".into(),
                                pr: 61,
                                head: sha2.clone(),
                                marker: format!("round=1 head={} v=1", sha2.as_str()),
                                review: json!({
                                    "event": "COMMENT",
                                    "body": format!("Looks good!\n\n{}", crate::execution::effect::review_marker(1, &sha2, 1)),
                                    "comments": [],
                                }),
                            },
                            parent: None,
                        },
                        at,
                    )?;
                    let e_reply = propose_at(
                        tx,
                        s,
                        &Proposal {
                            op_key: "review:acme/api#61:r1:reply:9001:v1".into(),
                            controller: "review",
                            docket: docket.clone(),
                            run: None,
                            repo: "acme/api".into(),
                            target: "acme/api#61".into(),
                            payload: Payload::CommentReply {
                                repo: "acme/api".into(),
                                pr: 61,
                                reply_to: 9001,
                                body: format!("Fixed in 2222222.\n\n{}", effect_marker("review:acme/api#61:r1:reply:9001:v1")),
                            },
                            parent: None,
                        },
                        at,
                    )?;
                    let e_comment = propose_at(
                        tx,
                        s,
                        &Proposal {
                            op_key: "review:acme/api#61:r1:issue:v1".into(),
                            controller: "review",
                            docket: docket.clone(),
                            run: None,
                            repo: "acme/api".into(),
                            target: "acme/api#61".into(),
                            payload: Payload::IssueComment {
                                repo: "acme/api".into(),
                                number: 61,
                                body: format!("Ready for merge.\n\n{}", effect_marker("review:acme/api#61:r1:issue:v1")),
                            },
                            parent: None,
                        },
                        at,
                    )?;
                    let e_reviewers = propose_at(
                        tx,
                        s,
                        &Proposal {
                            op_key: "build:acme/api:D-1:reviewers:v1".into(),
                            controller: "build",
                            docket: docket.clone(),
                            run: None,
                            repo: "acme/api".into(),
                            target: "acme/api reviewers".into(),
                            payload: Payload::ReviewersRequest {
                                repo: "acme/api".into(),
                                pr: PrRef::Parent(ParentRef { from_parent: crate::execution::effect::ParentField::PrNumber }),
                                reviewers: vec!["dana".into(), "alex".into()],
                            },
                            parent: Some(e_pr),
                        },
                        at,
                    )?;
                    Ok((e_push, e_pr, e_pr_missing, e_review, e_reply, e_comment, e_reviewers))
                })
                .unwrap();
            ids
        };
        let (e_push, e_pr, e_pr_missing, e_review, e_reply, e_comment, e_reviewers) = ids;

        let app = routes().with_state(shared.clone());
        let get = |uri: String| {
            let app = app.clone();
            async move {
                let res = app.oneshot(axum::http::Request::builder().uri(uri).body(Body::empty()).unwrap()).await.unwrap();
                let st = res.status();
                let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
                (st, serde_json::from_slice::<Value>(&bytes).unwrap())
            }
        };

        // 1. Push payload
        let (st, v) = get(format!("/api/v1/effects/{}/payload", e_push.hex())).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["kind"], "push");
        assert_eq!(v["payload"]["kind"], "push");
        assert_eq!(v["payload"]["branch"], "wh/D-1");
        assert_eq!(v["payload"]["new"], sha2.as_str());
        assert_eq!(v["payload"]["lease"], sha1.as_str());
        assert_eq!(v["payload"]["rewrite"], true);

        // 2. PrCreate payload inlines body_text from blobs
        let (st, v) = get(format!("/api/v1/effects/{}/payload", e_pr.hex())).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["kind"], "pr_create");
        assert_eq!(v["payload"]["title"], "feat: remote preview");
        assert_eq!(v["payload"]["base"], "main");
        assert_eq!(v["payload"]["branch"], "wh/D-1");
        assert_eq!(v["payload"]["draft"], false);
        assert_eq!(v["payload"]["body_text"], pr_body);
        assert_eq!(v["payload"]["body_missing"], false);

        // 3. PrCreate with missing body blob reports body_missing: true
        let (st, v) = get(format!("/api/v1/effects/{}/payload", e_pr_missing.hex())).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["payload"]["body_missing"], true);
        assert!(v["payload"]["body_text"].is_null());

        // 4. ReviewPost payload
        let (st, v) = get(format!("/api/v1/effects/{}/payload", e_review.hex())).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["payload"]["pr"], 61);
        assert_eq!(v["payload"]["review"]["event"], "COMMENT");
        assert!(v["payload"]["review"]["body"].as_str().unwrap().starts_with("Looks good!"));

        // 5. CommentReply, IssueComment, ReviewersRequest
        let (st, v) = get(format!("/api/v1/effects/{}/payload", e_reply.hex())).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["payload"]["reply_to"], 9001);
        assert!(v["payload"]["body"].as_str().unwrap().starts_with("Fixed in 2222222."));

        let (st, v) = get(format!("/api/v1/effects/{}/payload", e_comment.hex())).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["payload"]["number"], 61);
        assert!(v["payload"]["body"].as_str().unwrap().starts_with("Ready for merge."));

        let (st, v) = get(format!("/api/v1/effects/{}/payload", e_reviewers.hex())).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["payload"]["pr"]["from_parent"], "pr_number");
        assert_eq!(v["payload"]["reviewers"], json!(["dana", "alex"]));

        // 6. Unknown effect -> 404, malformed -> 400
        let (st, _) = get(format!("/api/v1/effects/{}/payload", EffectId(cs::new_id()).hex())).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        let (st, _) = get("/api/v1/effects/not-an-id/payload".into()).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
    }
}
