//! Run desired and observed state, and the attempt's phase and observation.

use serde::{Deserialize, Serialize};

use super::binding::Binding;
use super::codes::{Outcome, ReasonCode};
use super::ids::{AttemptRef, Digest, ProviderId, Revision, RunId, WorkerId};
use super::placement::Stage;
use super::spec::{Priority, RoleSpec};
use super::wire::FileRef;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Desired {
    Run,
    Cancel,
}

/// Derived from `desired` and the current attempt. Stored for queries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Queued,
    Placing,
    Starting,
    Running,
    Waiting,
    Suspended,
    Waking,
    Finishing,
    Uncertain,
    Stopping,
    Ended,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunState {
    pub run: RunId,
    pub alias: String, // D-12/r2
    pub docket: String,
    pub role: RoleSpec,
    pub spec_digest: Digest,
    pub desired: Desired,
    pub status: RunStatus,
    pub revision: Revision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<QueueReason>, // while Queued: why it waits
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<u32>, // the attempt that counts now
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Outcome>, // once Ended
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>, // (M3) `exec_runs.project`: who it competes with for its turn
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>, // (M3) `exec_runs.priority`
    pub created_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attempts: Vec<AttemptState>, // oldest first, all of them
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub results: Vec<ResultView>, // (M4) admitted results
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_requested_at: Option<String>, // (M4) a controller's finish
}

/// One admitted role result shown on `RunState.results`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultView {
    pub attempt: AttemptRef,
    pub name: String,
    pub version: u32,
    pub marker: String,
    pub files: Vec<FileRef>,
    pub at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QueueReason {
    pub code: ReasonCode,
    pub text: String, // display-safe: no other project's names
    pub since: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<Stage>, // (M3) the stored reason's stage, `exec_runs.queue_stage`
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptPhase {
    Offered,     // a durable offer, provisional allocation
    Reserved,    // the worker owns the slot and workspace lock
    Preparing,   // materializing the workspace
    Starting,    // launch intent journaled; create, bind, activate
    Running,     // activation consumed and the agent exec'd
    Waiting,     // on a person: a blocked prompt (reason says which)
    Suspended,   // the sandbox is paused with its state kept; wakeable
    Waking,      // wake has been requested; waiting for the sandbox worker to boot and reconnect
    Finishing,   // the process ended; outputs being collected
    Stopping,    // cancel committed; waiting for stop proof
    Unknown,     // may be running; prior phase and locks kept until resolved
    Quarantined, // contradictory evidence, or stalled; an owner decides
    Ended,       // terminal: see AttemptEnd
}

impl AttemptPhase {
    pub const ALL: [AttemptPhase; 13] = [
        AttemptPhase::Offered,
        AttemptPhase::Reserved,
        AttemptPhase::Preparing,
        AttemptPhase::Starting,
        AttemptPhase::Running,
        AttemptPhase::Waiting,
        AttemptPhase::Suspended,
        AttemptPhase::Waking,
        AttemptPhase::Finishing,
        AttemptPhase::Stopping,
        AttemptPhase::Unknown,
        AttemptPhase::Quarantined,
        AttemptPhase::Ended,
    ];

    pub fn is_terminal(self) -> bool {
        matches!(self, AttemptPhase::Ended)
    }
    /// Holds its workspace lock and allocation (Quarantined too).
    pub fn holds(self) -> bool {
        !self.is_terminal()
    }
    /// Counts against slots (Suspended and Waking keep the workspace lock, free the slot until woken).
    pub fn charges_slot(self) -> bool {
        !matches!(self, AttemptPhase::Ended | AttemptPhase::Suspended | AttemptPhase::Waking | AttemptPhase::Offered)
    }
    /// A pen move on its docket must wait (replaces M0's in-memory pending set).
    /// `control::store::blocking_pen` also skips basic attempts: a basic
    /// attempt in Unknown never blocks the pen, as M0's ticket ends at `settle`.
    /// Quarantined never blocks it: the move notes it on the record.
    /// `transition::blocks_pen` applies both rules.
    pub fn blocks_pen(self) -> bool {
        matches!(self, AttemptPhase::Offered | AttemptPhase::Reserved | AttemptPhase::Preparing | AttemptPhase::Starting | AttemptPhase::Unknown)
    }
}

/// How fresh the live view of an attempt is. Never authoritative history:
/// it changes nothing in AttemptPhase by itself.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "quality", rename_all = "snake_case")]
pub enum Observation {
    /// The worker reported within the stale window, with complete coverage.
    Current { age_ms: u64 },
    /// The worker reports, but coverage of this binding is partial (M0's coverage).
    Stale { age_ms: u64, reason: ReasonCode },
    /// Paused on purpose by its provider: state kept, wakeable.
    Suspended { since: String, wake: WakePolicy },
    /// Wake has been dispatched to the provider; waiting for the sandbox pod to reconnect.
    Waking { since: String },
    /// The worker missed 3 exchange intervals (a sleeping laptop).
    Unreachable { since: String },
    /// Nothing trustworthy: a new boot not yet reconciled, or a gap.
    Unknown { reason: ReasonCode },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakePolicy {
    OnDemand,
    OnAction,
    Never,
}

/// `required` for a dispatched attempt (offer, workspace, wrapper and
/// activation); `not_required` for an attached or basic one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivationMode {
    Required,
    NotRequired,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AttemptState {
    pub attempt: AttemptRef,
    pub alias: String, // D-12/r2.1
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<WorkerId>, // none while a pool's offer is with its provider
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderId>,
    pub worker_label: String, // or the pool's, until a sandbox is reserved
    pub activation: ActivationMode,
    pub phase: AttemptPhase,
    /// While Unknown, the phase it left (`exec_attempts.prior_phase`);
    /// A23's `Prior` target returns to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_phase: Option<AttemptPhase>,
    pub observation: Observation,
    pub revision: Revision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ReasonCode>, // why it's Waiting, Unknown or Quarantined
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<PlacementNote>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<Binding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<AttemptEnd>,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlacementNote {
    pub codes: Vec<ReasonCode>, // why this worker, in order
    pub text: String,           // "This Mac · pinned · folder here"
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AttemptEnd {
    pub outcome: Outcome,
    pub reason: ReasonCode,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<Digest>, // the signed receipt's blob
    /// Evidence that arrived after the outcome was fixed (a late success after a cancel).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub late: Vec<Digest>,
}

#[cfg(test)]
mod tests {
    use super::AttemptPhase::*;
    use super::*;

    #[test]
    fn phase_predicates_follow_section_3_4() {
        let holds: Vec<_> = AttemptPhase::ALL.into_iter().filter(|p| p.holds()).collect();
        assert_eq!(holds.len(), 12, "everything but Ended holds its lock");
        let charges: Vec<_> = AttemptPhase::ALL.into_iter().filter(|p| p.charges_slot()).collect();
        assert_eq!(charges, [Reserved, Preparing, Starting, Running, Waiting, Finishing, Stopping, Unknown, Quarantined]);
        let blocks: Vec<_> = AttemptPhase::ALL.into_iter().filter(|p| p.blocks_pen()).collect();
        assert_eq!(blocks, [Offered, Reserved, Preparing, Starting, Unknown]);
    }

    #[test]
    fn a_quarantined_attempt_keeps_its_slot_but_never_blocks_the_pen() {
        assert!(Quarantined.charges_slot() && Quarantined.holds());
        assert!(!Quarantined.blocks_pen());
    }

    #[test]
    fn decision_enums_are_strict() {
        assert!(serde_json::from_str::<AttemptPhase>("\"paused\"").is_err());
        assert!(serde_json::from_str::<RunStatus>("\"paused\"").is_err());
        assert!(serde_json::from_str::<Desired>("\"stop\"").is_err());
    }
}
