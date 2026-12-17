//! The worker journal's records: rows of the worker's device-local
//! database, as types, so `wh worker status
//! --json` and tests share them.

use serde::{Deserialize, Serialize};

use super::codes::ReasonCode;
use super::ids::{ActivationId, AttemptRef, BindingGen, BindingId, BootId, CorrelationId, DeliveryId, OfferId};
use super::input::DeliveryDisposition;
use super::workspace::WorkspaceKey;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JournalReservation {
    pub offer: OfferId,
    pub attempt: AttemptRef,
    pub slots: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceKey>,
    pub boot: BootId,             // a reservation from another boot is void
    pub lease_until_mono_ms: u64, // monotonic, this boot only
    pub state: ReservationState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReservationState {
    Held,
    Preparing,
    Launched,
    Released,
    Void,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JournalLaunch {
    pub attempt: AttemptRef,
    pub binding: BindingId,
    pub generation: BindingGen,
    pub correlation: CorrelationId,
    pub spawn: u32, // 1, 2, …: a new spawn gets a new correlation
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>, // `wh-<binding>-<spawn>` when the runtime has one
    pub intent_at: String, // journaled before the runtime call
    pub create: CreateOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registered: Option<WrapperRegistration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activation: Option<ActivationUse>,
    /// The launch's fence (`wj_launches.void`, `void_reason`, `voided_at`).
    /// Set by `WrapperGone`, a registration timeout or a replacement
    /// spawn, in a journal transaction that first checks the activation isn't
    /// consumed. Consuming an activation refuses a voided launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub void: Option<LaunchVoid>,
}

/// Why and when a launch was fenced.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LaunchVoid {
    pub reason: ReasonCode, // `not_created`, `runtime_restarted`, `wrapper_gone`, `activation_expired`, `wrapper_timeout`
    pub at: String,
}

/// Three outcomes for every create path.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "create", rename_all = "snake_case")]
pub enum CreateOutcome {
    Pending, // intent journaled, call not answered yet
    NotCreated {
        why: String,
    }, // definite: nothing launched
    Created {
        session: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<String>,
        block: String,
    },
    Unknown {
        why: String,
    }, // the call may have run
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WrapperRegistration {
    pub block: String, // the wrapper's REX_BLOCK, never HC_TERMINAL_ID
    pub pid: u32,
    pub at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActivationUse {
    pub activation: ActivationId,
    pub consumed_at: String, // journaled before the task goes to the wrapper
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec: Option<ExecReport>,
}

/// `started` only after A11 commits.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "exec", rename_all = "snake_case")]
pub enum ExecReport {
    Admitting,
    Started,
    Failed { why: String },
    Refused { why: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JournalDelivery {
    pub delivery: DeliveryId,
    pub binding: BindingId,
    pub generation: BindingGen,
    pub intent_at: String, // journaled before typing
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disposition: Option<DeliveryDisposition>, // none after a crash mid-type: Uncertain
}
