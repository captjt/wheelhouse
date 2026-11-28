//! Teams: a workspace joins each engineer's own Wheelhouse into one, so a
//! team works on shared dockets and its agents work together across
//! machines, on one signed record. docs/teams.md is the design.
//!
//! - `roster`: the member log and who's in the workspace.
//! - `shared`: who may write what on a shared docket, and what a member's
//!   hub keeps back.
//! - `auth`: requests a member's hub signs for the workspace hub.
//! - `member`: a member's hub: its copy of the workspace, the outbox,
//!   joining and sharing.
//! - `workspace`: the workspace hub, `wh serve --workspace`.

/// The team protocol this hub speaks, under `/team/v1`. It only grows:
/// a change an older hub can't read is protocol 2, under `/team/v2`, and a
/// major version (docs/teams.md, Versions).
pub const PROTOCOL: u64 = 1;

pub mod api;
pub mod auth;
pub mod member;
pub mod roster;
pub mod shared;
pub mod workspace;
