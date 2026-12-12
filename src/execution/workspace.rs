//! Workspaces and code (docs/fleet-v2.md §3.8).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use super::ids::{Digest, GitOid};

/// Identifies a workspace for exclusion: project, isolation class, lineage.
/// String form, unique in `exec_workspaces`:
///   folder:<worker>:<path>            shared, never exclusive
///   git:<repo>:isolated:<run>.<n>     one attempt
///   git:<repo>:blind:<run>.<n>        one attempt, its own paths
///   git:<repo>:writable:<lineage>     one writer at a time across attempts
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WorkspaceKey(pub String);

/// [Yard 7] How code reaches a worker. Chosen by policy, never by the caller.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CodeSource {
    /// A host with `local_clone`: resolve `repo` against its configured roots,
    /// fetch with its own access, verify `head`. Owner trust only.
    LocalClone { repo: String },
    /// A verified bundle from the control plane's blob store. The only source
    /// for `TrustClass::Sandbox`. Fetched with GET /worker/v1/blobs/{digest}.
    Bundle { digest: Digest, bytes: u64, refs: BTreeMap<String, GitOid> },
}

/// [Yard 7] Commits a worker hands back. The control plane's publisher pushes them;
/// no worker holds provider (GitHub) credentials.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReturnBundle {
    pub digest: Digest,
    pub bytes: u64,
    pub base: GitOid,                   // what the bundle builds on
    pub refs: BTreeMap<String, GitOid>, // `refs/heads/wh/D-40` → tip
}
