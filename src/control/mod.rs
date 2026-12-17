//! Fleet v2's control plane (docs/fleet-v2.md §5, §7): runs, attempts and
//! bindings in the hub store, and the transactions that change them. The
//! types and the state machine are `crate::execution`'s; what's here does
//! the I/O.
//!
//! - `store`: the tables (§5.2) and their rows.
//! - `accept`: a submission becomes a durable run (§5.4 #1), with replay.
//! - `admit`: an edge of §4.2 committed, with its record entries (§6.2);
//!   a worker's events (§5.4 #4, #5); and `started_embedded` (B2).
//! - `agent_tx`: the tracker's record-writing cores over one transaction (S1).
//! - `record_outbox`: entries a pen that's away can't take now (V2).
//! - `dispatch`: every creation surface's one entry point, placement and
//!   the loop that drives placed runs (§7.1, §5.4 #2); cancels (N3).
//! - `embedded`: the control plane and its own worker in one `wh serve`:
//!   `worker::Admit` and the embedded `ControlLink` (§8.1).
//! - `normalize`: what a caller sent, as the `RunSpec` that's stored (§3.2).
//! - `liveness`: the stall sweep and its quarantine (§4.6, V8).
//! - `api`: the owner API v1, `/api/v1/runs*` and `/api/v1/workers*` (§9).
//! - `enroll`: invites, enrollment and the owner's worker commands (§10.3,
//!   §9.2's M2 rows); the sandbox credential's check (S5, contract only).
//! - `worker_api`: the worker transport, `/worker/v1/*` (§10.1, §10.2,
//!   §10.4–§10.8): signed requests, register, exchange, blobs, freshness.
//! - `agent_api`: run tokens and their claim, and the agent's `wh` by
//!   token, `/agent/v1/*` (§9.6, §10.7).
//! - `live`: remote bindings, keyed by binding (B6): who each agent is,
//!   what its worker's events said lately, and its hooks' entries.
//! - `bindings`: live input by binding, `/api/v1/bindings/*` (§9.2, M2-D):
//!   deliveries and answers through the worker that holds the pane.
//! - `forward`: on a Mac whose worker serves the Studio too, a start or a
//!   run command that's the Studio's, sent there (§11, S9).
//! - `placement`: why a run waits or where it went, a preview, and the
//!   picker's targets, `/api/v1/runs/{run}/placement` and
//!   `/api/v1/placement/*` (§18.10, §24.1, M3).
//! - `views`: what the owner API and the change feed serve for a run, a
//!   worker, a pool and a docket (§21.1, §23.2), and `LinkSource` (M3).
//! - `changes`: the change feed, `/api/v1/snapshot` and `/api/v1/changes`,
//!   and the `changes` hint on `/api/events` (§21, M3).
//! - `compact`: the feed's floor and the event store's tombstones and
//!   stream floors (§21.5, §21.6, M3).
//! - `pools`: host pools and their routes, `/api/v1/pools*` (§19.1, §19.6).
//! - `admission`: run admission limits, the 429 and its wait (§20, M3).
//! - `health`: `wh doctor`'s fleet checks and the fleet's attention items
//!   (§23.3, M3).
//! - `hooks`: durable controller hooks for settled effects (§25.8, M4).
//! - `effects`: the effect ledger, state machine, transactions and routes (§25.4, §25.8, §28.4, M4).
//! - `outbox`: V19 producer-side outbox deferral and superseded-command re-queue on Register (§28.1, §31 V19, M4).
//! - `publisher`: the single credentialed publisher, lookups and push mechanics (§25.2, §25.5, §25.6, M4).
//! - `role`: whether this hub takes new controller work (§25.1, M4).

pub mod accept;
pub mod admission;
pub mod admit;
pub mod agent_api;
pub mod agent_tx;
pub mod api;
pub mod bindings;
pub mod bundles;
pub mod changes;
pub mod checkpoints;
pub mod checks;
pub mod compact;
pub mod dispatch;
pub mod effects;
pub mod embedded;
pub mod enroll;
pub mod forward;
pub mod health;
pub mod hooks;
pub mod lineages;
pub mod live;
pub mod liveness;
#[cfg(test)]
mod m4_workspace_tests;
pub mod normalize;
pub mod outbox;
pub mod placement;
pub mod pools;
pub mod providers;
pub mod publisher;
pub mod record_outbox;
pub mod results;
pub mod role;
#[cfg(any(test, feature = "faults"))]
pub mod sim;
#[cfg(any(test, feature = "faults"))]
pub mod sim_provider;
pub mod store;
pub mod views;
pub mod worker_api;
