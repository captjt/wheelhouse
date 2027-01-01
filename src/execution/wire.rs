//! Wire messages and their envelope. Every message is JSON over HTTPS. One
//! endpoint carries steady state (`exchange`), so a worker needs nothing but
//! an HTTP client.

use serde::{Deserialize, Serialize};
use sha2::Digest as _;
use std::collections::{BTreeMap, BTreeSet};

use super::binding::Binding;
use super::codes::{Outcome, ReasonCode};
use super::ids::{
    ActivationId, AttemptRef, AuthorityGen, BindingGen, BindingId, BootId, CommandId, ConnectionGen, ControlId, CorrelationId, DeliveryId, Digest, EnrollmentGen, EventId, GitOid,
    OfferId, ProviderId, Revision, SessionId, WorkerId,
};
use super::input::{Answer, Delivery, DeliveryDisposition, InputReadiness};
use super::journal::{JournalLaunch, JournalReservation};
use super::spec::{AgentApp, AgentProfile, Resources, ResultSpec, RoleSpec, WorkspaceSpec};
use super::state::WakePolicy;
use super::worker::{Affinity, Capabilities, Grant, WorkerConfig, WorkerConfigReport};
use super::workspace::{CodeSource, ReturnBundle, WorkspaceKey};

pub const PROTOCOL_MAJOR: u16 = 1;
pub const PROTOCOL_MINOR: u16 = 1;

/// Features added by protocol minor 1 (M4+).
pub const MINOR_1_FEATURES: [&str; 8] = ["inputs.v1", "results.v1", "checkpoints.v1", "refresh.v1", "checks.v1", "lineages.v1", "finish.v1", "subagents.v1"];

/// Optional minor-1 feature for worker transcript/token usage telemetry over `Lane::Telemetry`.
pub const TELEMETRY_FEATURE: &str = "telemetry.v1";

/// Optional minor-1 feature for transient interactive worker RPCs (screen capture,
/// question picker read/pick, pane focus, owner folder browse, live git diff)
/// and mid-turn steering deliveries.
pub const INTERACTIVE_FEATURE: &str = "interactive.v1";

/// Optional minor-1 feature for live control-plane-managed worker configuration
/// (`Welcome.config`, `ExchangeResponse.config`, `Register.config_report`,
/// `ExchangeRequest.config_report`, and live `ExchangeRequest.capabilities`).
pub const CONFIG_FEATURE: &str = "config.v1";

/// Optional minor-1 feature for reporting hand-opened local Rex agent panes
/// (`RuntimeInventory.unmanaged_panes`) and adopting them onto control-plane
/// dockets (`Command::AdoptPane` / `Command::ReleaseAdopted`).
pub const UNMANAGED_FEATURE: &str = "unmanaged.v1";

/// Optional minor-1 feature for post-quantum ML-DSA-65 signing keys, compact
/// `mldsa65:<64 hex>` key ids with `pubkey` wire binding, and dual-signed
/// `exec-control` key rollover (`Command::RotateControlKey` /
/// `Welcome.control_key_rollover`).
pub const PQ_CRYPTO_FEATURE: &str = "crypto.pq.v1";

/// Optional minor-1 feature for interactive remote Ghostty terminals
/// (`TerminalWrite`, `SendKeys`, `CaptureScreen { format: Some("vt") }`,
/// and worker-initiated live VT streaming via `OpenTerminalStream` /
/// `GET /worker/v1/terminal/{stream_id}`).
pub const TERMINAL_FEATURE: &str = "terminal.v1";

/// Maximum usage rows carried in a single `UsageReported` telemetry event.
pub const MAX_USAGE_ROWS: usize = 256;

/// The protocol minor that introduces a feature: minor 0's are
/// `activation.exec_gate` and `activation.delivery_gate`; minor 1's are M4's
/// seven features.
pub fn feature_minor(feature: &str) -> u16 {
    if matches!(feature, "activation.exec_gate" | "activation.delivery_gate") { 0 } else { 1 }
}

/// Who sends a message to the control plane.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Principal {
    Worker { worker: WorkerId, enrollment: EnrollmentGen },
    Provider { provider: ProviderId, enrollment: EnrollmentGen },
}

impl Principal {
    /// `worker:<id>` or `provider:<id>`, as the signed lines name it.
    pub fn tag(&self) -> String {
        match self {
            Principal::Worker { worker, .. } => format!("worker:{worker}"),
            Principal::Provider { provider, .. } => format!("provider:{provider}"),
        }
    }

    pub fn enrollment(&self) -> EnrollmentGen {
        match self {
            Principal::Worker { enrollment, .. } | Principal::Provider { enrollment, .. } => *enrollment,
        }
    }
}

/// On every message after Welcome, both ways.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Header {
    pub v: u16,     // PROTOCOL_MAJOR
    pub minor: u16, // negotiated
    pub control: ControlId,
    pub authority: AuthorityGen,
    pub principal: Principal,
    pub session: SessionId,        // from Welcome
    pub connection: ConnectionGen, // from Welcome
    pub boot: BootId,
}

// ---- POST /worker/v1/register ---------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Register {
    pub v: u16,
    pub minor_min: u16,
    pub minor_max: u16,
    pub control: ControlId, // pinned at enrollment: refuse another
    pub principal: Principal,
    pub boot: BootId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Capabilities>, // workers; a provider sends `pools`
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pools: Vec<PoolOffer>,
    pub inventory: Inventory, // always a full snapshot here
    pub cursors: Cursors,
    /// Worker local/effective config and runtime telemetry report (`config.v1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_report: Option<WorkerConfigReport>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Cursors {
    pub commands_acked: u64, // highest contiguous cmd_seq journaled
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub written: Vec<StreamCursor>, // per stream: the highest seq the worker has
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Stream {
    Attempt { attempt: AttemptRef },
    Principal, // worker- or provider-scoped events
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StreamCursor {
    pub stream: Stream,
    pub seq: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Welcome {
    pub header: Header,             // the new session and connection generation
    pub features: BTreeSet<String>, // the negotiated intersection
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<Grant>,
    /// Control-plane managed worker configuration (`config.v1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<WorkerConfig>,
    pub tuning: Tuning,
    pub acks: Vec<StreamCursor>,    // committed cursors, per stream it reported
    pub resume: Vec<ResumeVerdict>, // one per attempt in its inventory
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>, // the control key over the `wh-welcome/v1` lines
    /// Dual-signed `exec-control` key rollover proof (`crypto.pq.v1`), when the
    /// control plane has rotated its signing key and the peer negotiated PQ crypto.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_key_rollover: Option<ControlKeyRollover>,
}

impl Welcome {
    /// The bytes `signature` covers: `wh-welcome/v1`, then the
    /// control ID, authority, principal, enrollment, session, connection and
    /// boot, one a line, with no newline after the last.
    pub fn signed_lines(&self) -> String {
        let h = &self.header;
        format!("wh-welcome/v1\n{}\n{}\n{}\n{}\n{}\n{}\n{}", h.control, h.authority, h.principal.tag(), h.principal.enrollment(), h.session, h.connection, h.boot)
    }
}

/// The bytes an `exchange` or `tokens/claim` reply's `x-wh-control-sig`
/// covers: `wh-exchange-resp/v1`, the control ID, the session,
/// and the lowercase hex SHA-256 of the reply's exact body bytes.
pub fn exchange_reply_lines(control: ControlId, session: SessionId, body: &[u8]) -> String {
    format!("wh-exchange-resp/v1\n{control}\n{session}\n{}", super::ids::hex(&sha2::Sha256::digest(body)))
}

/// The bytes a `register` reply's `x-wh-control-sig` covers:
/// `wh-register-resp/v1`, the control ID, the new session, and the
/// lowercase hex SHA-256 of the reply's exact body bytes.
pub fn register_reply_lines(control: ControlId, session: SessionId, body: &[u8]) -> String {
    format!("wh-register-resp/v1\n{control}\n{session}\n{}", super::ids::hex(&sha2::Sha256::digest(body)))
}

/// The bytes a refusal's `x-wh-control-sig` covers: a non-2xx reply
/// to `register`, `exchange` or `blobs`. `wh-refusal/v1`, the control ID,
/// the worker the request named, the enrollment the control plane holds
/// for it (0 for none), the status, the hex SHA-256 of the reply's body,
/// and the hex SHA-256 of the request's `x-wh-sig` value as sent: bound
/// to that one request, so it can't be replayed onto another.
pub fn refusal_lines(control: ControlId, worker: &str, enrollment: u32, status: u16, body: &[u8], request_sig: &[u8]) -> String {
    format!("wh-refusal/v1\n{control}\n{worker}\n{enrollment}\n{status}\n{}\n{}", super::ids::hex(&sha2::Sha256::digest(body)), super::ids::hex(&sha2::Sha256::digest(request_sig)))
}

/// The header that names a signed request's body by its hex SHA-256:
/// the hash its signed lines cover, so the signature is checked
/// before the body is read.
pub const CONTENT_SHA256: &str = "x-wh-content-sha256";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Tuning {
    pub max_wait_ms: u32,       // 10_000: also the heartbeat
    pub stale_after_ms: u32,    // 30_000: three missed exchanges
    pub offer_ttl_ms: u32,      // 30_000
    pub prepare_lease_ms: u32,  // 120_000, renewed by Preparing
    pub activation_ttl_ms: u32, // 60_000
    pub max_events: u32,        // 256 per exchange
    pub max_event_bytes: u32,   // 65_536
    pub max_body_bytes: u32,    // 1_048_576
}

impl Default for Tuning {
    /// The protocol's default values.
    fn default() -> Self {
        Tuning {
            max_wait_ms: 10_000,
            stale_after_ms: 30_000,
            offer_ttl_ms: 30_000,
            prepare_lease_ms: 120_000,
            activation_ttl_ms: 60_000,
            max_events: 256,
            max_event_bytes: 65_536,
            max_body_bytes: 1_048_576,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResumeVerdict {
    pub attempt: AttemptRef,
    pub verdict: Verdict,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Continue, // verified: keep driving it
    Inspect,  // an Inspect command follows; touch nothing meanwhile
    Stop,     // canceled or superseded while away: stop it and prove it
    Void,     // an offer or reservation this control plane no longer holds: release locally
}

// ---- POST /worker/v1/exchange ----------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExchangeRequest {
    pub header: Header,
    pub ack_commands: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<WireEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inventory: Option<Inventory>, // a delta (base set) or a snapshot
    pub wait_ms: u32, // ≤ tuning.max_wait_ms; 0 answers at once
    /// Replies to transient `RpcCommand`s received in a prior `ExchangeResponse`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rpc_replies: Vec<RpcReply>,
    /// Updated worker config provenance & health report (`config.v1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_report: Option<WorkerConfigReport>,
    /// Updated worker capabilities (`config.v1`), sent whenever slots/repos/tools/agents change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Capabilities>,
    /// Periodic connector self-health report from sandbox providers (`wh doctor` / `ProviderView`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_health: Option<ProviderHealth>,
}

/// Self-reported connector health piggybacked by sandbox providers on `ExchangeRequest`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderHealth {
    #[serde(default)]
    pub yard_ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yard_error: Option<String>,
    /// `"ok"` | `"expiring"` | `"permanently_invalid"` | `"unconfigured"`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_auth: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_auth_detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailscale_socks5_ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailscale_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExchangeResponse {
    pub header: Header,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acks: Vec<StreamCursor>, // committed and contiguous
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<WireCommand>, // every unacked cmd_seq, lane order, bounded
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub need: Vec<Need>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub snapshot_wanted: bool, // inventory gap: send a full snapshot next
    /// (M3) The worker's grant, from the first reply after it changed until its next Register.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<Grant>,
    /// Control-plane managed worker configuration (`config.v1`), pushed whenever revision advances.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<WorkerConfig>,
    /// Transient interactive RPCs to execute off-lock and answer via `ExchangeRequest.rpc_replies`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rpcs: Vec<RpcCommand>,
}

/// An ephemeral interactive RPC dispatched to a worker over `/worker/v1/exchange`
/// when `"interactive.v1"` was negotiated. Never stored in `exec_outbox`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RpcCommand {
    pub rpc_id: CommandId,
    /// Unix epoch milliseconds after which the worker should skip execution.
    pub expires_ms: i64,
    pub req: RpcRequest,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum RpcRequest {
    CaptureScreen {
        binding: BindingId,
        lines: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        format: Option<String>,
    },
    ReadPicker {
        binding: BindingId,
    },
    Pick {
        binding: BindingId,
        act: serde_json::Value,
    },
    FocusPane {
        binding: BindingId,
    },
    BrowseFolders {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    GitDiff {
        attempt: AttemptRef,
        #[serde(default)]
        docket: String,
        #[serde(default)]
        live: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<String>,
        ask: DiffAsk,
    },
    TerminalWrite {
        binding: BindingId,
        data: String,
    },
    SendKeys {
        binding: BindingId,
        keys: Vec<String>,
    },
    OpenTerminalStream {
        stream_id: CommandId,
        binding: BindingId,
        expires_ms: i64,
    },
}

impl RpcRequest {
    /// The optional minor-1 feature a worker must negotiate to handle this RPC.
    pub fn required_feature(&self) -> &'static str {
        match self {
            RpcRequest::TerminalWrite { .. } | RpcRequest::SendKeys { .. } | RpcRequest::OpenTerminalStream { .. } => TERMINAL_FEATURE,
            RpcRequest::CaptureScreen { format: Some(f), .. } if f != "text" => TERMINAL_FEATURE,
            _ => INTERACTIVE_FEATURE,
        }
    }
}

/// Self-contained diff query carried by [`RpcRequest::GitDiff`] (matching the
/// JSON shape of the hub's diff request while keeping the execution protocol isolated).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffAsk {
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub to: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub old_path: Option<String>,
    #[serde(default)]
    pub stat: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RpcReply {
    pub rpc_id: CommandId,
    pub ok: bool,
    #[serde(default)]
    pub payload: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<super::codes::ErrorCode>,
}

/// Served in this order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lane {
    Control,
    Input,
    Run,
    Telemetry,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WireCommand {
    pub cmd_seq: u64, // per principal, from 1, never reused
    pub command: CommandId,
    pub lane: Lane,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<AttemptRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<Revision>, // the attempt's, when it was issued
    pub body: Command,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WireEvent {
    pub stream: Stream,
    pub seq: u64, // per stream, from 1, no gaps
    pub event: EventId,
    pub lane: Lane,
    pub digest: Digest, // over `bytes`, exactly
    /// The EventBody's JSON exactly as the worker journaled it, as a string
    /// (as `wh export` carries an envelope). Never re-serialized.
    pub bytes: String,
}

impl WireEvent {
    /// Whether `digest` is the SHA-256 of `bytes`, exactly.
    pub fn digest_matches(&self) -> bool {
        Digest::of(self.bytes.as_bytes()) == self.digest
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Need {
    pub stream: Stream,
    pub from_seq: u64,
}

// ---- Commands: control plane → worker or provider --------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "body", rename_all = "snake_case")]
pub enum Command {
    Offer(Offer),
    Prepare(Prepare),
    Bind(Bind),
    Activate(Activate),
    Deliver(Delivery),
    Answer(Answer),
    Inspect(Inspect),
    Cancel(Cancel),
    ReleaseOffer(ReleaseOffer),
    Drain(Drain),
    Undrain,
    Revoke(Revoke),
    // provider only
    ReserveCapacity(ReserveCapacity),
    Wake(Wake),
    ReleaseSandbox(ReleaseSandbox),
    Settle(Settle),
    // M4, protocol minor 1
    Refresh(Refresh),               // run lane
    RunChecks(RunChecks),           // run lane
    ReleaseLineage(ReleaseLineage), // control lane
    Finish(Finish),                 // control lane
    // Sprint 4 (`unmanaged.v1`), protocol minor 1 optional feature
    AdoptPane(AdoptPane),           // control lane
    ReleaseAdopted(ReleaseAdopted), // control lane
    // S-173 (`crypto.pq.v1`), protocol minor 1 optional feature
    RotateControlKey(ControlKeyRollover), // control lane
}

impl Command {
    /// The protocol minor 1 feature a peer must have negotiated to receive
    /// this command; none for minor-0 commands.
    pub fn feature(&self) -> Option<&'static str> {
        match self {
            Command::Refresh(_) => Some("refresh.v1"),
            Command::RunChecks(_) => Some("checks.v1"),
            Command::ReleaseLineage(_) => Some("lineages.v1"),
            Command::Finish(_) => Some("finish.v1"),
            Command::AdoptPane(_) | Command::ReleaseAdopted(_) => Some(UNMANAGED_FEATURE),
            Command::RotateControlKey(_) => Some(PQ_CRYPTO_FEATURE),
            Command::Prepare(p) if p.checkpoint.is_some() => Some("checkpoints.v1"),
            Command::Prepare(p) if p.lineage_generation.is_some() => Some("lineages.v1"),
            Command::Activate(a) if !a.results.is_empty() => Some("results.v1"),
            Command::Activate(a) if a.lineage_generation.is_some() => Some("lineages.v1"),
            Command::Activate(a) if a.docket.is_some() => Some("checkpoints.v1"),
            Command::Deliver(d) if d.steer => Some(INTERACTIVE_FEATURE),
            _ => None,
        }
    }

    /// The minimum negotiated protocol minor a worker session must speak to
    /// receive this command.
    pub fn min_minor(&self) -> u16 {
        self.feature().map_or(0, feature_minor)
    }
}

/// Release exactly that generation's worktree of the lineage; a newer generation's is never touched.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReleaseLineage {
    pub lineage: String,
    pub generation: u32,
}

/// A controller's finish: close the attempt's pane and report `Ended`; `desired` is unchanged.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Finish {
    pub attempt: AttemptRef,
    pub generation: BindingGen,
}

/// Adopt an already-running hand-opened local Rex pane onto a control-plane
/// docket without restarting or closing it (`unmanaged.v1`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdoptPane {
    pub block: String,
    pub docket: String,
    pub binding: BindingId,
    pub generation: BindingGen,
}

/// Release a previously adopted pane hold on the worker (`unmanaged.v1`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseAdopted {
    pub binding: BindingId,
}

/// Dual-signed `exec-control` key rollover proof (`crypto.pq.v1`): signed by
/// BOTH the retiring control key (`old_sig`) and the new control key (`new_sig`)
/// over [`ControlKeyRollover::signed_lines`], allowing workers to update their
/// pinned `control.<id>.key` / `control.<id>.pubkey` in `wj_meta` atomically
/// without dropping in-flight runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlKeyRollover {
    pub control: ControlId,
    pub old_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_pubkey: Option<String>,
    pub new_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_pubkey: Option<String>,
    /// Standard-base64 signature by `old_key` over [`ControlKeyRollover::signed_lines`].
    pub old_sig: String,
    /// Standard-base64 signature by `new_key` over [`ControlKeyRollover::signed_lines`].
    pub new_sig: String,
}

impl ControlKeyRollover {
    /// Domain-separated continuity statement signed by both `old_key` and `new_key`:
    /// `wh-control-rotate/v1\n<control>\n<old_key>\n<new_key>`.
    pub fn signed_lines(&self) -> String {
        format!("wh-control-rotate/v1\n{}\n{}\n{}", self.control, self.old_key, self.new_key)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Refresh {
    pub attempt: AttemptRef,
    pub source: CodeSource, // LocalClone, or a Bundle of base..head
    pub head: GitOid,
    pub git_ref: String, // `refs/wh/round-head`: fetched into, never checked out
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunChecks {
    pub lineage: String,
    pub generation: u32,       // a report names it; another generation's is late
    pub head: GitOid,          // refused (`ChecksReported` with no reports, reason head_moved) if the lineage has no such commit
    pub checks: Vec<CheckDef>, // run in a scratch worktree at `head`
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckDef {
    pub name: String,
    pub run: String,
    pub timeout_s: u32,
    pub required: bool,
    pub digest: Digest,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Offer {
    pub offer: OfferId,
    pub attempt: AttemptRef,
    pub spec_digest: Digest,
    pub docket: String,
    pub role: RoleSpec,
    pub agent: AgentProfile,
    pub workspace: WorkspaceSpec,
    pub workspace_key: WorkspaceKey,
    pub resources: Resources,
    pub ttl_ms: u32, // from receipt, on the worker's monotonic clock
}

/// Offer metadata carried inside `Prepare` for sandbox workers whose attempt
/// was reserved via a provider (`ReserveCapacity` / `CapacityReserved`) without
/// a prior `Command::Offer` to the sandbox worker itself.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PrepareOffer {
    pub docket: String,
    pub workspace: WorkspaceSpec,
    pub workspace_key: WorkspaceKey,
    pub agent: AgentApp,
    pub resources: Resources,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Prepare {
    pub offer: OfferId,
    pub attempt: AttemptRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<CodeSource>, // none for a Folder
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<InputRef>, // images and files to materialize
    pub lease_ms: u32,
    /// (M4) Checkpoint manifest digest to restore onto a moving lineage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<Digest>,
    /// (M4) Target generation of a writable lineage; sent only when `lineages.v1` (or `checkpoints.v1` with `checkpoint`) was negotiated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lineage_generation: Option<u32>,
    /// Sandbox-only offer context (populated only for provider-reserved sandbox attempts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offer_context: Option<PrepareOffer>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InputRef {
    pub digest: Digest,
    pub bytes: u64,
    pub name: String,    // a file name, never a path
    pub purpose: String, // `image`, `brief`, `file`
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Bind {
    pub attempt: AttemptRef,
    pub binding: BindingId,
    pub generation: BindingGen,
    pub spawn: u32,                 // 1, or 2 after a definite NotCreated (A8a)
    pub correlation: CorrelationId, // new for each spawn
    pub session_label: String,      // `wheelhouse`, `wheelhouse-review`
    pub label: String,              // the base name (`D-12`); the worker picks the free one (`D-12-2`) in its own Rex (N)
    pub place: Place,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Place {
    Tab,
    Beside { anchor: BindingId, dir: String }, // `right`, `left`, `up`, `down`
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Activate {
    pub attempt: AttemptRef,
    pub activation: ActivationId,
    pub binding: BindingId,
    pub generation: BindingGen,
    pub intent_revision: Revision, // the run's revision it was checked at
    pub ttl_ms: u32,
    pub launch: Launch,
    /// (M4) Role result specs to watch; sent only when `results.v1` was negotiated.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub results: Vec<ResultSpec>,
    /// (M4) Docket name for results and checkpoints; sent only when `results.v1` or `checkpoints.v1` was negotiated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docket: Option<String>,
    /// (M4) Writable lineage generation; sent only when `lineages.v1` was negotiated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lineage_generation: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Launch {
    /// The agent's argv after the wrapper. From the control plane's policy:
    /// `start::program` and `start::prompt_args` for `wh start`, `wall::argv`
    /// or `agentcli::reviewer` for Build and Review. Never from a caller.
    pub argv: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>, // non-secret: the run's, the binding's and the socket's variables; never PATH: the worker adds its own
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unset: Vec<String>, // the other runtime's pane variables (start.rs:116)
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub then_deliver: Option<Delivery>, // a prompt pasted once Ready (M2 onward; Review and Build from M4)
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub token: bool, // claim a run token before exec
    /// Append the worker's own Codex MCP-disabling flags (`codex_mcp_off`)
    /// at activation time so the control plane never reads its own
    /// `~/.codex/config.toml` for a remote worker.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disable_codex_mcp: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Inspect {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<AttemptRef>, // none: the whole inventory
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Cancel {
    pub attempt: AttemptRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<BindingGen>,
    pub reason: ReasonCode,
    pub close_pane: bool, // interactive: false keeps your terminal
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReleaseOffer {
    pub offer: OfferId,
    pub attempt: AttemptRef,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Drain {
    pub reason: String,
}

/// Stop new work, close the session, keep the journal.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Revoke {
    pub reason: String,
}

// ---- Events: worker or provider → control plane ----------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventBody {
    // attempt stream
    Reserved {
        offer: OfferId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<WorkspaceKey>,
    },
    Declined {
        offer: OfferId,
        reason: ReasonCode,
        permanent: bool,
    },
    Preparing {
        lease_ms: u32,
    },
    Prepared {
        cwd: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head: Option<GitOid>,
        /// (M4) Recomputed tree digest after restoring a checkpoint.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tree: Option<Digest>,
    },
    PrepareFailed {
        reason: ReasonCode,
        permanent: bool,
        detail: String,
    },
    /// Created, identity known (CreateOutcome::Created).
    Bound {
        binding: Binding,
    },
    NotCreated {
        binding: BindingId,
        why: String,
    },
    CreateUncertain {
        binding: BindingId,
        why: String,
    },
    /// The wrapper proved its pane.
    Registered {
        binding: BindingId,
        block: String,
    },
    Started {
        activation: ActivationId,
        binding: BindingId,
        generation: BindingGen,
    },
    ActivationRefused {
        activation: ActivationId,
        reason: ReasonCode,
    },
    ExecFailed {
        binding: BindingId,
        why: String,
    },
    /// The launch fenced first (unconsumed), then closed with proof;
    /// `wrapper_timeout` past the register deadline.
    WrapperGone {
        binding: BindingId,
        reason: ReasonCode,
    },
    /// Consumed, but `/exec` refused it or it was never admitted; closed
    /// with proof; from Unknown too.
    NotAdmitted {
        activation: ActivationId,
        binding: BindingId,
        reason: ReasonCode,
    },
    /// A newer generation (new agent session).
    Rebound {
        binding: Binding,
    },
    Waiting {
        reason: ReasonCode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<Digest>,
    },
    Resumed,
    Suspended {
        wake: WakePolicy,
    },
    Woken,
    /// M2: the agent's hooks, from the local endpoint.
    Hook {
        event: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<String>,
        data: serde_json::Value,
    },
    Delivered {
        delivery: DeliveryId,
        disposition: DeliveryDisposition,
    },
    Finishing,
    /// The receipt's DSSE envelope, exact bytes.
    Ended {
        receipt: String,
    },
    Stopped {
        never_started: bool,
        process_gone: bool,
        workspace: WorkspaceDisposition,
    },
    // principal stream
    Drained {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        active: Vec<AttemptRef>,
    },
    CommandRejected {
        command: CommandId,
        reason: ReasonCode,
        detail: String,
    },
    // provider principal stream
    CapacityQueued {
        offer: OfferId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        position: Option<u32>,
    },
    /// `receipt_key`: `mldsa65:<hex>` (with `receipt_pubkey`) or legacy `ed25519:<hex>`, the sandbox's own.
    CapacityReserved {
        offer: OfferId,
        sandbox: String,
        worker: WorkerId,
        receipt_key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        receipt_pubkey: Option<String>,
    },
    CapacityDeclined {
        offer: OfferId,
        reason: ReasonCode,
    },
    SandboxSuspended {
        sandbox: String,
    },
    SandboxResumed {
        sandbox: String,
    },
    SandboxGone {
        sandbox: String,
        volume_kept: bool,
    },
    // M4, protocol minor 1
    // attempt stream
    ResultReady {
        name: String,
        version: u32,
        marker: String,
        files: Vec<FileRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bundle: Option<ReturnBundle>,
    },
    CheckpointReady {
        checkpoint: Digest,
    },
    Refreshed {
        head: GitOid,
    },
    /// Durable finished subagent summaries captured on a worker at turn or attempt end (`subagents.v1`).
    Subagents {
        app: String,
        session: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        subagents: Vec<serde_json::Value>,
    },
    // principal stream (a lineage outlives its attempts)
    ChecksReported {
        lineage: String,
        generation: u32,
        head: GitOid,
        dirty: bool,
        reports: Vec<CheckReport>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        refused: Option<ReasonCode>,
    },
    // telemetry (optional feature `telemetry.v1`, emitted on `Lane::Telemetry`)
    UsageReported {
        rows: Vec<UsageRow>,
    },
}

impl EventBody {
    /// The protocol minor 1 feature a control plane must have negotiated before
    /// the worker sends this event; none for minor-0 events.
    pub fn feature(&self) -> Option<&'static str> {
        match self {
            EventBody::ResultReady { .. } => Some("results.v1"),
            EventBody::CheckpointReady { .. } => Some("checkpoints.v1"),
            EventBody::Prepared { tree: Some(_), .. } => Some("checkpoints.v1"),
            EventBody::Refreshed { .. } => Some("refresh.v1"),
            EventBody::Subagents { .. } => Some("subagents.v1"),
            EventBody::ChecksReported { .. } => Some("checks.v1"),
            EventBody::UsageReported { .. } => Some(TELEMETRY_FEATURE),
            _ => None,
        }
    }
}

fn is_zero_i64(n: &i64) -> bool {
    *n == 0
}

/// One minute of one transcript's model calls, reported by a worker to the
/// control plane (`EventBody::UsageReported`) so Studio's Recap includes
/// remote worker token spend without reading remote disks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRow {
    pub file: String,
    pub minute: i64,
    pub provider: String,
    pub model: String,
    pub tokens: [i64; 4],
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub write_1h: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRef {
    pub path: String,
    pub digest: Digest,
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckReport {
    pub name: String,
    pub digest: Digest,
    #[serde(default)]
    pub exit: Option<i32>,
    pub ok: bool,
    pub ms: u64,
    pub output: Digest,
    #[serde(default)]
    pub patch: Option<Digest>,
}

/// Retained: failed work kept for inspection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceDisposition {
    Kept,
    Released,
    Retained,
}

// ---- Inventory --------------------------------------------------------------

/// Live subagents snapshot for one active attempt on a worker (`subagents.v1`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AttemptSubagents {
    pub attempt: AttemptRef,
    pub app: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tracking: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tracking_note: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagents: Vec<serde_json::Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Inventory {
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<u64>, // none: a snapshot; else a delta on `base`
    pub runtimes: Vec<RuntimeInventory>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reservations: Vec<JournalReservation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub launches: Vec<JournalLaunch>,
    pub capacity: CapacityNow,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagents: Vec<AttemptSubagents>,
}

/// A hand-opened local Rex agent pane reported by an owner-class worker
/// when `"unmanaged.v1"` is negotiated and `report_unmanaged` is enabled.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnmanagedPane {
    pub block: String,
    pub session: String,
    pub session_label: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<PromptSeen>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RuntimeInventory {
    pub instance: String,
    pub boot: String, // Rex's instance_id when read
    pub coverage: Coverage,
    /// Managed and adopted panes.
    pub panes: Vec<PaneSeen>,
    pub unmanaged: u32,
    /// Hand-opened local agent panes reported when `"unmanaged.v1"` is active.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmanaged_panes: Vec<UnmanagedPane>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "coverage", rename_all = "snake_case")]
pub enum Coverage {
    Complete,
    Partial { missing: Vec<String> },
    Failed { why: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptSeen {
    pub record: String,
    pub updated_at: String,
    pub kind: String,
    #[serde(default)]
    pub words: Option<String>,
    pub digest: Digest,
    /// Numbered permission options read off the pane's screen (e.g. Antigravity's
    /// `1..=N` choices), omitted when only binary Approve/Deny applies.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<super::input::PromptOption>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PaneSeen {
    pub block: String,
    pub session: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<(BindingId, BindingGen)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correlation: Option<CorrelationId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>, // program status: idle, working, blocked, …
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<InputReadiness>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<PromptSeen>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CapacityNow {
    pub slots_free: u32,
    pub slots_total: u32,
    pub unmanaged_agents: u32, // observed load that isn't ours
    pub disk_free_mb: u64,
    pub draining: bool,
}

// ---- Provider messages ----------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PoolOffer {
    pub pool: String, // `yard:rex-claude`
    pub template: String,
    pub capabilities: Capabilities, // what a sandbox from it can do
    pub affinity: Affinity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReserveCapacity {
    pub offer: OfferId,
    pub attempt: AttemptRef,
    pub pool: String,
    pub affinity_key: String, // the docket, or the workspace lineage
    pub resources: Resources,
    pub ttl_ms: u32, // renewed while the provider reports CapacityQueued
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Wake {
    pub sandbox: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReleaseSandbox {
    pub sandbox: String,
    pub keep_volume: bool,
    /// Optional reason for releasing the sandbox (e.g. `"sandbox_refused"` when
    /// A2 named a revoked or quarantined sandbox row).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// The control plane ended this attempt itself (the tracker's release of
/// an embedded attempt). Free its reservation and lock; send nothing more for it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Settle {
    pub attempt: AttemptRef,
    pub outcome: Outcome,
    pub reason: ReasonCode,
    /// (M3) What becomes of its workspace; none: `released`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceDisposition>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_unit_command_has_no_body() {
        assert_eq!(serde_json::to_value(Command::Undrain).unwrap(), json!({"type": "undrain"}));
        assert!(matches!(serde_json::from_value::<Command>(json!({"type": "undrain"})).unwrap(), Command::Undrain));
    }

    #[test]
    fn commands_and_events_are_strict() {
        assert!(serde_json::from_value::<Command>(json!({"type": "reboot", "body": {}})).is_err());
        assert!(serde_json::from_value::<EventBody>(json!({"type": "teleported"})).is_err());
    }

    #[test]
    fn snapshot_wanted_and_token_are_left_out_when_false() {
        let r: ExchangeResponse = serde_json::from_value(json!({"header": {"v": 1, "minor": 0, "control": "c9f0f895fb98ab9159f51fd0297e236d", "authority": 1,
            "principal": {"kind": "worker", "worker": "a3c5e7f9b1d3f5a7c9e1b3d5f7a9c1e3", "enrollment": 1}, "session": "5e55a1b2c3d4e5f6a7b8c9d0e1f2a3b4", "connection": 3,
            "boot": "4a6c8e0b2d4f6a8c0e2b4d6f8a0c2e4b"}}))
        .unwrap();
        assert!(!r.snapshot_wanted);
        assert!(!serde_json::to_string(&r).unwrap().contains("snapshot_wanted"));
        let l = Launch { argv: vec!["claude".into()], env: BTreeMap::new(), unset: vec![], cwd: "/x".into(), then_deliver: None, token: false, disable_codex_mcp: false };
        assert_eq!(serde_json::to_string(&l).unwrap(), r#"{"argv":["claude"],"cwd":"/x"}"#);
    }

    #[test]
    fn tuning_defaults_are_section_3_13s() {
        let t = Tuning::default();
        assert_eq!((t.max_wait_ms, t.stale_after_ms, t.offer_ttl_ms, t.prepare_lease_ms), (10_000, 30_000, 30_000, 120_000));
        assert_eq!((t.activation_ttl_ms, t.max_events, t.max_event_bytes, t.max_body_bytes), (60_000, 256, 65_536, 1_048_576));
    }
}
