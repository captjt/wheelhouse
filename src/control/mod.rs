//! Fleet v2's control plane: runs, attempts and
//! bindings in the hub store, and the transactions that change them. The
//! types and the state machine are `crate::execution`'s; what's here does
//! the I/O.
//!
//! - `store`: the tables and their rows.
//! - `accept`: a submission becomes a durable run, with replay.
//! - `admit`: an attempt's edge committed, with its record entries;
//!   a worker's events; and `started_embedded`.
//! - `agent_tx`: the tracker's record-writing cores over one transaction.
//! - `record_outbox`: entries a pen that's away can't take now.
//! - `dispatch`: every creation surface's one entry point, placement and
//!   the loop that drives placed runs; cancels.
//! - `embedded`: the control plane and its own worker in one `wh serve`:
//!   `worker::Admit` and the embedded `ControlLink`.
//! - `normalize`: what a caller sent, as the `RunSpec` that's stored.
//! - `liveness`: the stall sweep and its quarantine.
//! - `api`: the owner API v1, `/api/v1/runs*` and `/api/v1/workers*`.
//! - `enroll`: invites, enrollment and the owner's worker commands (M2);
//!   the sandbox credential's check (its interface only).
//! - `worker_api`: the worker transport, `/worker/v1/*`: signed requests,
//!   register, exchange, blobs, freshness.
//! - `agent_api`: run tokens and their claim, and the agent's `wh` by
//!   token, `/agent/v1/*`.
//! - `live`: remote bindings, keyed by binding: who each agent is,
//!   what its worker's events said lately, and its hooks' entries.
//! - `bindings`: live input by binding, `/api/v1/bindings/*`:
//!   deliveries and answers through the worker that holds the pane.
//! - `forward`: on a Mac whose worker serves the Studio too, a start or a
//!   run command that's the Studio's, sent there.
//! - `placement`: why a run waits or where it went, a preview, and the
//!   picker's targets, `/api/v1/runs/{run}/placement` and
//!   `/api/v1/placement/*` (M3).
//! - `views`: what the owner API and the change feed serve for a run, a
//!   worker, a pool and a docket, and `LinkSource` (M3).
//! - `changes`: the change feed, `/api/v1/snapshot` and `/api/v1/changes`,
//!   and the `changes` hint on `/api/events` (M3).
//! - `compact`: the feed's floor and the event store's tombstones and
//!   stream floors (M3).
//! - `pools`: host pools and their routes, `/api/v1/pools*`.
//! - `admission`: run admission limits, the 429 and its wait (M3).
//! - `health`: `wh doctor`'s fleet checks and the fleet's attention items
//!   (M3).
//! - `hooks`: durable controller hooks for settled effects (M4).
//! - `effects`: the effect ledger, state machine, transactions and routes (M4).
//! - `outbox`: producer-side outbox deferral and superseded-command re-queue on Register (M4).
//! - `publisher`: the single credentialed publisher, lookups and push mechanics (M4).
//! - `role`: whether this hub takes new controller work (M4).

pub mod accept;
pub mod admission;
pub mod admit;
pub mod agent_api;
pub mod agent_tx;
pub mod api;
pub mod auth;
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
pub mod rpc;
#[cfg(any(test, feature = "faults"))]
pub mod sim;
#[cfg(any(test, feature = "faults"))]
pub mod sim_provider;
pub mod store;
pub mod views;
pub mod wire;
pub mod worker_api;
