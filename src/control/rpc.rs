//! Transient in-memory RPC hub for `"interactive.v1"` worker operations
//! (screen capture, picker read/pick, pane focus, owner folder browse, live git diff).
//!
//! Ephemeral RPCs travel over the existing signed `/worker/v1/exchange` channel
//! (`ExchangeResponse.rpcs` / `ExchangeRequest.rpc_replies`) and are never persisted
//! to SQLite `exec_outbox` or `exec_events`.
//!
//! Lock discipline: `RpcHub`'s internal mutex is a leaf lock — never held across
//! `.await` and never held while acquiring `Shared::lock()`.

// The API's own error body is returned as it is.
#![allow(clippy::result_large_err)]

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::OptionalExtension;
use serde_json::Value;
use tokio::sync::oneshot;

use super::accept::api_error;
use super::store as cs;
use crate::execution::codes::{ApiError, ErrorCode};
use crate::execution::ids::{CommandId, WorkerId};
use crate::execution::wire::{RpcCommand, RpcReply, RpcRequest};
use crate::hub::Shared;

/// Default RPC timeout for interactive reads/focus/browse.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum queued outbound RPCs per worker before backpressure rejects new ones.
pub const MAX_PENDING_PER_WORKER: usize = 32;
/// Maximum RPC commands dispatched in a single `ExchangeResponse`.
pub const MAX_BATCH: usize = 16;
/// Worker staleness window (matching `control::bindings::STALE_AFTER`).
const STALE_AFTER: Duration = Duration::from_secs(30);

struct Pending {
    worker: WorkerId,
    expires_ms: i64,
    tx: oneshot::Sender<RpcReply>,
}

#[derive(Default)]
struct State {
    pending: HashMap<CommandId, Pending>,
    queues: HashMap<WorkerId, VecDeque<RpcCommand>>,
}

/// Shared, cheaply cloneable transient RPC broker attached to `Core`.
#[derive(Clone, Default)]
pub struct RpcHub(Arc<Mutex<State>>);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl RpcHub {
    /// Remove expired outbound commands and expired waiters.
    fn prune(st: &mut State, now_ms: i64) {
        st.pending.retain(|_, p| p.expires_ms > now_ms && !p.tx.is_closed());
        st.queues.retain(|_, q| {
            q.retain(|c| c.expires_ms > now_ms);
            !q.is_empty()
        });
    }

    /// Enqueue an RPC for `worker` and return its id and reply receiver.
    pub fn enqueue(&self, worker: WorkerId, req: RpcRequest, timeout: Duration) -> std::result::Result<(CommandId, oneshot::Receiver<RpcReply>), ApiError> {
        let now_ms = crate::time::unix_ms();
        let expires_ms = now_ms.saturating_add(i64::try_from(timeout.as_millis()).unwrap_or(10_000).max(1));
        let mut st = lock(&self.0);
        Self::prune(&mut st, now_ms);
        let q = st.queues.entry(worker).or_default();
        if q.len() >= MAX_PENDING_PER_WORKER {
            return Err(api_error(ErrorCode::AdmissionPressure, "Too many interactive requests are waiting on that worker right now. Try again shortly."));
        }
        let rpc_id = CommandId(cs::new_id());
        let (tx, rx) = oneshot::channel();
        q.push_back(RpcCommand { rpc_id, expires_ms, req });
        st.pending.insert(rpc_id, Pending { worker, expires_ms, tx });
        Ok((rpc_id, rx))
    }

    /// Whether `worker` currently has any unexpired queued RPC commands.
    pub fn has_pending(&self, worker: WorkerId) -> bool {
        let now_ms = crate::time::unix_ms();
        let mut st = lock(&self.0);
        Self::prune(&mut st, now_ms);
        st.queues.get(&worker).is_some_and(|q| !q.is_empty())
    }

    /// Drain up to `MAX_BATCH` unexpired queued RPC commands for `worker`.
    pub fn take_for(&self, worker: WorkerId) -> Vec<RpcCommand> {
        let now_ms = crate::time::unix_ms();
        let mut st = lock(&self.0);
        Self::prune(&mut st, now_ms);
        let Some(q) = st.queues.get_mut(&worker) else { return Vec::new() };
        let mut out = Vec::with_capacity(q.len().min(MAX_BATCH));
        while out.len() < MAX_BATCH {
            let Some(cmd) = q.pop_front() else { break };
            if cmd.expires_ms > now_ms {
                out.push(cmd);
            }
        }
        if q.is_empty() {
            st.queues.remove(&worker);
        }
        out
    }

    /// Deliver `replies` sent by `worker`, verifying `worker` owns each `rpc_id`.
    pub fn deliver_replies(&self, worker: WorkerId, replies: Vec<RpcReply>) {
        if replies.is_empty() {
            return;
        }
        let mut st = lock(&self.0);
        for rep in replies {
            let owned = st.pending.get(&rep.rpc_id).is_some_and(|p| p.worker == worker);
            if !owned {
                continue;
            }
            if let Some(p) = st.pending.remove(&rep.rpc_id) {
                let _ = p.tx.send(rep);
            }
        }
    }

    /// Cancel an unanswered RPC (on timeout or caller drop).
    pub fn cancel(&self, worker: WorkerId, rpc_id: CommandId) {
        let mut st = lock(&self.0);
        st.pending.remove(&rpc_id);
        if let Some(q) = st.queues.get_mut(&worker) {
            q.retain(|c| c.rpc_id != rpc_id);
            if q.is_empty() {
                st.queues.remove(&worker);
            }
        }
    }
}

/// Check that `worker` is reachable and negotiated `"interactive.v1"`, enqueue
/// `req`, poke the worker's exchange immediately, and wait off-lock up to `timeout`.
/// If the target is a suspended or waking sandbox worker for an interactive RPC,
/// triggers `providers::wake_sandbox()` + pokes its provider and returns a clear
/// retryable `503 Unavailable` (`retry_after_ms`) saying the sandbox is waking.
pub async fn call(shared: &Shared, worker: WorkerId, req: RpcRequest, timeout: Duration) -> std::result::Result<Value, ApiError> {
    let (rpc, rpc_id, rx, label) = {
        let mut core = shared.lock();
        let row: Option<(String, String, String)> = core
            .store
            .conn()
            .query_row("SELECT kind, label, state FROM exec_workers WHERE worker_id = ?1", [worker.hex()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()
            .map_err(|e| api_error(ErrorCode::Unavailable, format!("Wheelhouse couldn't read that worker just now: {e:#}")))?;
        let Some((kind, label, state)) = row else {
            return Err(api_error(ErrorCode::NotFound, "That worker isn't enrolled here."));
        };
        if !matches!(state.as_str(), "active" | "draining") {
            return Err(api_error(ErrorCode::Unavailable, format!("{label} is {state} right now.")));
        }
        let wakes_sandbox = matches!(
            req,
            RpcRequest::Pick { .. }
                | RpcRequest::CaptureScreen { .. }
                | RpcRequest::TerminalWrite { .. }
                | RpcRequest::SendKeys { .. }
                | RpcRequest::OpenTerminalStream { .. }
                | RpcRequest::ReadPicker { .. }
                | RpcRequest::FocusPane { .. }
        );
        let sandbox_asleep = kind == "sandbox"
            && core
                .store
                .conn()
                .query_row("SELECT EXISTS (SELECT 1 FROM exec_attempts WHERE worker_id = ?1 AND phase IN ('suspended', 'waking'))", [worker.hex()], |r| r.get::<_, bool>(0))
                .unwrap_or(false);
        let linked = match kind.as_str() {
            "embedded" => core.runs.linked(),
            _ => core.workers.registered(worker) && core.workers.since(worker) < STALE_AFTER,
        };
        if wakes_sandbox && kind == "sandbox" && (sandbox_asleep || !linked) {
            let at = core.clock.wall();
            let woke = core
                .store
                .write(|tx| super::providers::wake_sandbox(tx.conn(), worker, &at))
                .map_err(|e| api_error(ErrorCode::Unavailable, format!("Wheelhouse couldn't wake {label} just now: {e:#}")))?;
            if let Some(p) = woke {
                core.runs.outbox.notify_waiters();
                core.workers.poke(&cs::provider_principal(p));
                core.live_changed();
                let mut e = api_error(ErrorCode::Unavailable, format!("{label}'s sandbox is waking up. Try again in a few seconds."));
                e.retry_after_ms = Some(3000);
                return Err(e);
            }
        }
        if !linked {
            return Err(api_error(ErrorCode::Unavailable, format!("{label} can't be reached right now.")));
        }
        let principal = cs::worker_principal(worker);
        let features = cs::principal_features(core.store.conn(), &principal).map_err(|e| api_error(ErrorCode::Unavailable, format!("{e:#}")))?;
        let need = req.required_feature();
        if !features.contains(need) {
            return Err(api_error(ErrorCode::UnsupportedFeature, format!("{label} doesn't speak {need} yet: update Wheelhouse on {label}.")));
        }
        let rpc = core.rpc.clone();
        let (rpc_id, rx) = rpc.enqueue(worker, req, timeout)?;
        core.runs.outbox.notify_waiters();
        core.workers.poke(&principal);
        (rpc, rpc_id, rx, label)
    };
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(rep)) if rep.ok => Ok(rep.payload),
        Ok(Ok(rep)) => {
            let code = rep.code.unwrap_or(ErrorCode::InvalidState);
            let msg = rep.error.unwrap_or_else(|| format!("{label} couldn't complete that request."));
            Err(api_error(code, msg))
        }
        Ok(Err(_)) | Err(_) => {
            rpc.cancel(worker, rpc_id);
            Err(api_error(ErrorCode::Unavailable, format!("{label} didn't answer in time.")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Method;
    use serde_json::json;

    #[tokio::test]
    async fn rpc_hub_isolates_workers_and_cleans_up_canceled_rpcs() {
        let hub = RpcHub::default();
        let w1 = WorkerId(cs::new_id());
        let w2 = WorkerId(cs::new_id());
        let (id, mut rx) = hub.enqueue(w1, RpcRequest::BrowseFolders { path: None }, Duration::from_secs(5)).unwrap();
        assert!(hub.has_pending(w1));
        assert!(!hub.has_pending(w2));

        let taken = hub.take_for(w1);
        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0].rpc_id, id);
        assert!(!hub.has_pending(w1));

        // Another worker cannot spoof a reply for w1's rpc_id.
        hub.deliver_replies(w2, vec![RpcReply { rpc_id: id, ok: true, payload: json!({ "spoofed": true }), error: None, code: None }]);
        assert!(rx.try_recv().is_err(), "cross-worker reply must be ignored");

        // The owning worker's reply delivers cleanly.
        hub.deliver_replies(w1, vec![RpcReply { rpc_id: id, ok: true, payload: json!({ "path": "~" }), error: None, code: None }]);
        let rep = rx.await.unwrap();
        assert!(rep.ok);
        assert_eq!(rep.payload["path"], "~");

        // Cancel drops queued command before worker takes it.
        let (id2, _rx2) = hub.enqueue(w1, RpcRequest::BrowseFolders { path: None }, Duration::from_secs(5)).unwrap();
        hub.cancel(w1, id2);
        assert!(!hub.has_pending(w1));
        assert!(hub.take_for(w1).is_empty());
    }

    #[test]
    fn peer_guards_refuse_agents_on_binding_pick_focus_and_worker_browse() {
        use crate::peer::{Guarded, acts_on_owner_gate, answers_a_prompt, guarded};

        let bid = "0123456789abcdef0123456789abcdef";
        assert!(answers_a_prompt(&Method::POST, &format!("/api/v1/bindings/{bid}/pick")));
        assert_eq!(guarded(&Method::POST, &format!("/api/v1/bindings/{bid}/pick")), Some(Guarded::Prompt));

        assert!(acts_on_owner_gate(&Method::POST, &format!("/api/v1/bindings/{bid}/focus")));
        assert_eq!(guarded(&Method::POST, &format!("/api/v1/bindings/{bid}/focus")), Some(Guarded::OwnerGate));

        assert!(acts_on_owner_gate(&Method::GET, "/api/v1/workers/mbp/browse"));
        assert_eq!(guarded(&Method::GET, "/api/v1/workers/mbp/browse"), Some(Guarded::OwnerGate));

        // Read-only screen & picker reads remain allowed for inspection.
        assert_eq!(guarded(&Method::GET, &format!("/api/v1/bindings/{bid}/screen")), None);
        assert_eq!(guarded(&Method::GET, &format!("/api/v1/bindings/{bid}/picker")), None);
    }
}
