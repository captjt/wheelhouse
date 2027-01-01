//! Why a run is or isn't placed, as data, and the choices a client's
//! placement picker shows. Pure types, shared
//! with clients: the CLI, the web, the phone and the Mac read the same.

use serde::{Deserialize, Serialize};

use super::codes::ReasonCode;
use super::ids::{Revision, RunId, WorkerId};
use super::spec::Priority;
use super::state::RunStatus;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Explanation {
    /// The run, its revision and status when this was computed; all three
    /// none for a preview of a run not made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<Revision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<RunStatus>,
    pub stage: Stage,
    /// The live computation, never the stored `exec_runs.queue_code`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<ReasonCode>,
    pub text: String, // one line, from the stage and code
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<QueueView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<CandidateView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permits: Vec<PermitView>,
    pub at: String,
}

/// Where a run is on its way to an agent: the stage that holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Held,        // pen away, docket held or closed: nothing is tried
    Eligibility, // no candidate passes rows 1 to 12
    Capacity,    // eligible, but slots, the reserve or preparation are full (13 to 15)
    Permits,     // an account is at its limit (16)
    Queue,       // placeable, but other flows go first this pass
    Provider,    // offered to a pool; the provider queued it (CapacityQueued)
    Preparation, // offered, reserved or preparing
    Startup,     // starting: create, wrapper, activation
    Placed,      // running, waiting, suspended, finishing
    Ended,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QueueView {
    pub priority: Priority,  // asked
    pub effective: Priority, // after aging
    pub waited_ms: u64,
    pub ahead_in_flow: u32, // older runs of its own flow still queued
    pub flows: u32,         // flows with queued work of its class
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CandidateView {
    pub kind: String,  // `worker` | `pool`
    pub label: String, // `studio`, `yard:rex-claude`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<WorkerId>,
    pub eligible: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<ReasonCode>, // every failing eligibility row, in order
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slots: Option<(u32, u32)>, // (charged + unmanaged, slots); none: unlimited
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank: Option<Rank>,
    pub score: u32, // the display score; 0 when not eligible
    pub chosen: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PermitView {
    pub account: String,
    pub charged: u32,
    pub max: u32,
}

/// A candidate's place in the order. Compared field by field, the
/// greater first, except `tie`, which is reversed in the comparison (lower first).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rank {
    pub affinity: u8,       // 2 holds the lineage, 1 has the repo locally, 0 neither
    pub origin: bool,       // the submitting endpoint's worker
    pub free_permille: u16, // slots free after this run, per 1,000 of its slots; 1,000 when unlimited
    pub tie: String,        // the tie-break hash: 16 lowercase hex digits; lower wins. A string, so JavaScript clients compare it exactly
}

impl Rank {
    /// The order `plan` takes: (affinity, origin, free_permille) greater first, then `tie` lower first
    /// (16 hex digits compare as their big-endian u64 does).
    pub fn key(&self) -> (u8, bool, u16, std::cmp::Reverse<&str>) {
        (self.affinity, self.origin, self.free_permille, std::cmp::Reverse(self.tie.as_str()))
    }
}

/// One choice in a client's placement picker.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlacementTarget {
    pub kind: TargetKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<WorkerId>, // kind worker
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>, // kind pool
    pub label: String,   // `Auto`, `This Mac`, `mbp`, `mac`
    pub reachable: bool, // auto and pools: any member reachable
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slots: Option<(u32, u32)>, // (used, total); none: unlimited, or a pool
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<String>, // a host pool's worker labels
    pub note: String,    // `6 of 8 free`, `isn't reporting`, `draining`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_sandboxes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_sandboxes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_eligible: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_pools: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    Auto,
    Worker,
    Pool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlacementTargets {
    pub targets: Vec<PlacementTarget>,
    pub default: PlacementDefault,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlacementDefault {
    Auto,
    Worker { worker: WorkerId },
    Pool { pool: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rank(affinity: u8, origin: bool, free_permille: u16, tie: &str) -> Rank {
        Rank { affinity, origin, free_permille, tie: tie.into() }
    }

    #[test]
    fn rank_orders_affinity_origin_and_free_greater_first_and_the_tie_lower_first() {
        let mut ranks = [
            rank(0, false, 1000, "0000000000000000"),
            rank(1, false, 0, "ffffffffffffffff"),
            rank(1, true, 0, "ffffffffffffffff"),
            rank(1, true, 500, "8000000000000000"),
            rank(1, true, 500, "7fffffffffffffff"),
        ];
        ranks.sort_by(|a, b| b.key().cmp(&a.key()));
        let ties: Vec<&str> = ranks.iter().map(|r| r.tie.as_str()).collect();
        assert_eq!(ties, ["7fffffffffffffff", "8000000000000000", "ffffffffffffffff", "ffffffffffffffff", "0000000000000000"]);
        assert_eq!(ranks[2], rank(1, true, 0, "ffffffffffffffff"), "origin before not");
        // 16 hex digits compare as their big-endian u64s.
        let (a, b) = ("00ff000000000000", "0100000000000000");
        assert_eq!(a.cmp(b), u64::from_str_radix(a, 16).unwrap().cmp(&u64::from_str_radix(b, 16).unwrap()));
    }
}
