//! The binding (docs/fleet-v2.md §3.7): ties an attempt to a runtime target.
//! The record's `AgentRef` is derived from one; bindings never replace it in
//! the fold.

use serde::{Deserialize, Serialize};

use super::ids::{AttemptRef, BindingGen, BindingId, CorrelationId, WorkerId};
use super::worker::RuntimeKind;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Binding {
    pub binding: BindingId,
    pub attempt: AttemptRef,
    pub generation: BindingGen,
    pub worker: WorkerId,
    pub runtime: RuntimeKind,
    pub instance: String, // RuntimeCap::instance
    pub session: String,  // runtime session id
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<String>,
    pub block: String, // Rex's block id, as the record's `block` (`block:…`)
    pub label: String, // the pane's name (`D-12`, `D-12-2`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session: Option<String>, // from the agent's hooks
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correlation: Option<CorrelationId>, // none for an attached or basic attempt (N7)
    pub state: BindingState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BindingState {
    Pending,  // created, wrapper registered or expected, not activated
    Live,     // activated; the worker owns its input
    Stale,    // coverage partial; kept, frozen timers (M0)
    Released, // pane closed, agent exited, or replaced by a newer generation
}
