//! Paired-hub fleet subsystem (docs/fleet.md).
//!
//! Hub identity primitives live in [`crate::identity`] and are re-exported
//! here while paired-hub callers remain.

pub mod answer;
pub mod api;
pub mod backup;
pub mod cli;
pub mod controllers;
pub mod follow;
pub mod link;
pub mod pen;
pub mod presence;
pub mod recap;
pub mod relay;
pub mod roster;
pub mod store;
pub mod tables;
pub mod web;
pub mod wire;
pub mod words;
pub mod work;

pub use crate::identity::*;
