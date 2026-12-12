//! Receipts (docs/fleet-v2.md §3.10): a worker's signed statement of how an
//! attempt ended, as a DSSE envelope with its own payload type. Signing and
//! verifying live with the record's envelope code (`Envelope::sign_as`,
//! `verify_as`, M1-B); this is the payload.

use serde::{Deserialize, Serialize};

use super::codes::{Outcome, ReasonCode};
use super::ids::{AttemptRef, BindingGen, BindingId, BootId, ControlId, Digest, EnrollmentGen, WorkerId};
use super::wire::WorkspaceDisposition;

pub const RECEIPT_PAYLOAD_TYPE: &str = "application/vnd.wheelhouse.receipt+json";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Receipt {
    pub v: u32,              // 1
    pub class: ReceiptClass, // who saw the end (note: separate from the reason)
    pub control: ControlId,
    pub worker: WorkerId,
    pub enrollment: EnrollmentGen,
    pub boot: BootId,
    pub attempt: AttemptRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<(BindingId, BindingGen)>,
    pub outcome: Outcome,
    pub reason: ReasonCode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    pub events_through: u64,             // the attempt stream's last seq it covers
    pub workspace: WorkspaceDisposition, // what became of its workspace (§3.13)
    // `reason` above is the attempt's end reason (`pane_closed`, `canceled_by_owner`, …),
    // never the class.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<Digest>, // artifacts, return bundles
    pub at: String, // the worker's clock: display only
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptClass {
    Worker,          // a remote worker's own report of the end (A19)
    ObservedExit,    // the tracker saw it end; the embedded worker's key signs on request (A19t)
    ControlObserved, // a basic attempt's end, seen by the hub; signed by `exec-control` (N7)
}
