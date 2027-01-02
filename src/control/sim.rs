//! In-process fleet simulator on an injectable `FakeClock`.
//!
//! Runs one control plane on a scratch SQLite store with a shared `FakeClock`
//! and N in-process `ControlLink::Remote` workers over an in-memory axum
//! transport (no TCP or HTTP sockets for worker links), each with its own
//! SQLite journal and seeded scripted timings:
//! - reserve at once;
//! - prepare in 50 to 500 ms;
//! - create, register, and start in 100 to 800 ms;
//! - first output in 10 to 50 ms.
//!
//! Every qualification result produced here is recorded as "passed with
//! stand-ins", labeled **simulated**, with its seed.

#![allow(dead_code)]

#[cfg(test)]
pub mod p04;
#[cfg(test)]
pub mod p05;

use anyhow::{Context, Result, anyhow};
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

use crate::clock::{Clock, FakeClock};
use crate::control::enroll::{self, Enroll, EnrollKind, InviteRequest, Prior};
use crate::control::store as cs;
use crate::control::worker_api::{self, Links, sign_request};
use crate::control::{accept, dispatch};
use crate::execution::binding::{Binding, BindingState};
use crate::execution::codes::{Outcome, ReasonCode};
use crate::execution::ids::{
    ActivationId, AttemptRef, BindingGen, BindingId, BootId, CommandId, ControlId, CorrelationId, DeliveryId, EnrollmentGen, GitOid, OfferId, RequestId, RunId, WorkerId,
};
use crate::execution::input::{Answer, DeliveryDisposition};
use crate::execution::journal::{CreateOutcome, JournalLaunch, JournalReservation, ReservationState, WrapperRegistration};
use crate::execution::receipt::{Receipt, ReceiptClass};
use crate::execution::spec::{AgentApp, AgentProfile, IsolationMode, Placement, Priority, PromptSpec, Resources, RoleKind, RoleSpec, RunSpec, SPEC_VERSION, Target, WorkspaceSpec};
use crate::execution::state::AttemptPhase;
use crate::execution::wire::{
    self, Activate, Bind, CapacityNow, Command, Coverage, Cursors, EventBody, ExchangeRequest, ExchangeResponse, Header, Inventory, Lane, Offer, PaneSeen, Prepare, Principal,
    Register, RuntimeInventory, Stream, Welcome, WireCommand, WorkspaceDisposition,
};
use crate::execution::worker::{AgentCap, Capabilities, CreateIdempotency, Grant, InputCaps, Limits, ProtocolRange, RuntimeCap, RuntimeKind, TrustClass, WorkspaceCaps};
use crate::hub::{Core, Shared};
use crate::record::keys::{Key, Keyring};
use crate::store::Store;
use crate::worker::journal::{Journal, Reservation, random_id};
use crate::worker::link::{BoxFut, ControlLink};
use crate::worker::signer::ReceiptSigner;

#[allow(unused_imports)]
pub use super::sim_provider::{SIM_CRED_TTL_S, SimProvider, SimProviderBuilder, SimSandbox, sandbox_capabilities};

/// Deterministic SplitMix64 generator: every run records its seed.
#[derive(Clone, Debug)]
pub struct Rng {
    state: u64,
}

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng { state: seed }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Inclusive integer range `[lo, hi]`.
    pub fn range(&mut self, lo: u64, hi: u64) -> u64 {
        if hi <= lo {
            return lo;
        }
        lo + (self.next_u64() % (hi - lo + 1))
    }

    pub fn seed32(&mut self) -> [u8; 32] {
        let mut out = [0u8; 32];
        for chunk in out.as_chunks_mut::<8>().0 {
            chunk.copy_from_slice(&self.next_u64().to_le_bytes());
        }
        out
    }

    pub fn req_id(&mut self) -> String {
        format!("{:016x}{:016x}", self.next_u64(), self.next_u64())
    }
}

/// Scripted timing bounds for the simulated world.
#[derive(Clone, Copy, Debug)]
pub struct SimTiming {
    pub prepare_min_ms: u64,
    pub prepare_max_ms: u64,
    pub spawn_min_ms: u64,
    pub spawn_max_ms: u64,
    pub output_min_ms: u64,
    pub output_max_ms: u64,
}

impl Default for SimTiming {
    fn default() -> Self {
        SimTiming { prepare_min_ms: 50, prepare_max_ms: 500, spawn_min_ms: 100, spawn_max_ms: 800, output_min_ms: 10, output_max_ms: 50 }
    }
}

/// Failure returned by the in-memory worker transport for non-200 replies.
#[derive(Debug)]
pub struct SimHttpError {
    pub status: u16,
    pub body: String,
    pub retry_after_ms: Option<u64>,
}

impl std::fmt::Display for SimHttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {}: {}", self.status, self.body)
    }
}

impl std::error::Error for SimHttpError {}

enum SimTransport {
    InMemory(Mutex<Shared>),
    Http { base_url: String, client: reqwest::Client },
}

/// `ControlLink` (with `remote() == true`) targeting a control plane either
/// through `server::router` in memory (`SimLink::new`) or over real loopback
/// HTTP (`SimLink::new_http`, for P04).
pub struct SimLink {
    transport: SimTransport,
    control: ControlId,
    worker: WorkerId,
    enrollment: AtomicU32,
    signer: ReceiptSigner,
    clock: Arc<FakeClock>,
    /// Clock offset added to signed request timestamps, in milliseconds.
    offset_ms: AtomicI64,
    /// When true, every transport call fails immediately as unreachable.
    unreachable: AtomicBool,
    /// Count of HTTP 429 register responses seen on this link.
    register_429s: AtomicUsize,
}

impl SimLink {
    pub fn new(shared: Shared, control: ControlId, worker: WorkerId, enrollment: EnrollmentGen, signer: ReceiptSigner, clock: Arc<FakeClock>) -> Self {
        SimLink {
            transport: SimTransport::InMemory(Mutex::new(shared)),
            control,
            worker,
            enrollment: AtomicU32::new(enrollment),
            signer,
            clock,
            offset_ms: AtomicI64::new(0),
            unreachable: AtomicBool::new(false),
            register_429s: AtomicUsize::new(0),
        }
    }

    pub fn new_http(
        base_url: String,
        client: reqwest::Client,
        control: ControlId,
        worker: WorkerId,
        enrollment: EnrollmentGen,
        signer: ReceiptSigner,
        clock: Arc<FakeClock>,
    ) -> Self {
        SimLink {
            transport: SimTransport::Http { base_url, client },
            control,
            worker,
            enrollment: AtomicU32::new(enrollment),
            signer,
            clock,
            offset_ms: AtomicI64::new(0),
            unreachable: AtomicBool::new(false),
            register_429s: AtomicUsize::new(0),
        }
    }

    pub fn rebind(&self, shared: Shared) {
        if let SimTransport::InMemory(m) = &self.transport {
            *m.lock().unwrap_or_else(|e| e.into_inner()) = shared;
        }
    }

    pub fn set_unreachable(&self, down: bool) {
        self.unreachable.store(down, Ordering::SeqCst);
    }

    pub fn is_unreachable(&self) -> bool {
        self.unreachable.load(Ordering::SeqCst)
    }

    pub fn set_offset_ms(&self, offset_ms: i64) {
        self.offset_ms.store(offset_ms, Ordering::SeqCst);
    }

    pub fn set_enrollment(&self, enrollment: EnrollmentGen) {
        self.enrollment.store(enrollment, Ordering::SeqCst);
    }

    pub fn register_429s(&self) -> usize {
        self.register_429s.load(Ordering::SeqCst)
    }

    /// Wall time for signing requests: real system wall ms + configured skew
    /// offset (matches `worker_api::authenticate`, which checks `x-wh-time`
    /// against `time::unix_ms()`).
    fn sign_time_ms(&self) -> i64 {
        crate::time::unix_ms() + self.offset_ms.load(Ordering::SeqCst)
    }

    pub async fn post_signed(&self, path: &str, body: Vec<u8>) -> Result<(StatusCode, Vec<u8>)> {
        if self.is_unreachable() {
            return Err(anyhow!("worker {} is unreachable", self.worker.short()));
        }
        let enrollment = self.enrollment.load(Ordering::SeqCst);
        let key = self.signer.key();
        let now = self.sign_time_ms();
        let headers = sign_request(&key, self.control, self.worker, enrollment, "POST", path, &body, now);
        match &self.transport {
            SimTransport::InMemory(m) => {
                let shared = m.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let mut builder = axum::http::Request::builder().method("POST").uri(path).header("host", "127.0.0.1:7500").header("content-type", "application/json");
                for (k, v) in headers {
                    builder = builder.header(k, v);
                }
                let req = builder.body(axum::body::Body::from(body))?;
                let res = crate::server::router(shared).oneshot(req).await.map_err(|e| anyhow!("in-memory router error: {e}"))?;
                let status = res.status();
                let bytes = axum::body::to_bytes(res.into_body(), 16 << 20).await.context("reading in-memory reply")?;
                Ok((status, bytes.to_vec()))
            }
            SimTransport::Http { base_url, client } => {
                let url = format!("{base_url}{path}");
                let mut req = client.post(url).header("content-type", "application/json");
                for (k, v) in headers {
                    req = req.header(k, v);
                }
                let res = req.body(body).send().await.context("sending HTTP worker request")?;
                let status = StatusCode::from_u16(res.status().as_u16()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                let bytes = res.bytes().await.context("reading HTTP worker reply")?;
                Ok((status, bytes.to_vec()))
            }
        }
    }
}

impl ControlLink for SimLink {
    fn control(&self) -> ControlId {
        self.control
    }

    fn enrollment(&self) -> EnrollmentGen {
        self.enrollment.load(Ordering::SeqCst)
    }

    fn worker(&self) -> Option<WorkerId> {
        Some(self.worker)
    }

    fn remote(&self) -> bool {
        true
    }

    fn register(&self, r: Register) -> BoxFut<'_, Result<Welcome>> {
        Box::pin(async move {
            let body = serde_json::to_vec(&r)?;
            let (status, bytes) = self.post_signed("/worker/v1/register", body).await?;
            if status == StatusCode::OK {
                let w: Welcome = serde_json::from_slice(&bytes).context("decoding Welcome")?;
                return Ok(w);
            }
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let retry_after_ms = serde_json::from_slice::<Value>(&bytes).ok().and_then(|v| v["error"]["retry_after_ms"].as_u64());
            if status == StatusCode::TOO_MANY_REQUESTS {
                self.register_429s.fetch_add(1, Ordering::SeqCst);
            }
            Err(SimHttpError { status: status.as_u16(), body: text, retry_after_ms }.into())
        })
    }

    fn exchange(&self, r: ExchangeRequest) -> BoxFut<'_, Result<ExchangeResponse>> {
        Box::pin(async move {
            let body = serde_json::to_vec(&r)?;
            let (status, bytes) = self.post_signed("/worker/v1/exchange", body).await?;
            if status == StatusCode::OK {
                let resp: ExchangeResponse = serde_json::from_slice(&bytes).context("decoding ExchangeResponse")?;
                return Ok(resp);
            }
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let retry_after_ms = serde_json::from_slice::<Value>(&bytes).ok().and_then(|v| v["error"]["retry_after_ms"].as_u64());
            Err(SimHttpError { status: status.as_u16(), body: text, retry_after_ms }.into())
        })
    }
}

/// Scripted pending event scheduled on a simulated worker's `FakeClock`.
#[derive(Clone, Debug)]
enum Scripted {
    Prepared {
        at_ms: u64,
        attempt: AttemptRef,
        cwd: String,
        head: Option<GitOid>,
    },
    Bound {
        at_ms: u64,
        attempt: AttemptRef,
        binding: BindingId,
        generation: BindingGen,
        spawn: u32,
        correlation: CorrelationId,
        session: String,
        window: String,
        block: String,
        label: String,
    },
    Started {
        at_ms: u64,
        attempt: AttemptRef,
        activation: ActivationId,
        binding: BindingId,
        generation: BindingGen,
        output_delay_ms: u64,
    },
    FirstOutput {
        at_ms: u64,
        attempt: AttemptRef,
    },
    OfferExpired {
        at_ms: u64,
        offer: OfferId,
        attempt: AttemptRef,
    },
}

impl Scripted {
    fn at_ms(&self) -> u64 {
        match self {
            Scripted::Prepared { at_ms, .. }
            | Scripted::Bound { at_ms, .. }
            | Scripted::Started { at_ms, .. }
            | Scripted::FirstOutput { at_ms, .. }
            | Scripted::OfferExpired { at_ms, .. } => *at_ms,
        }
    }
}

/// Simulated lifecycle timestamps for one attempt (all on `FakeClock::mono_ms`,
/// except `accept_wall_ms` which is real wall elapsed milliseconds for HTTP
/// acceptance).
#[derive(Clone, Debug, Default)]
pub struct AttemptTrace {
    pub submitted_ms: u64,
    pub eligible_ms: Option<u64>,
    pub offered_ms: Option<u64>,
    pub reserved_ms: Option<u64>,
    pub preparing_ms: Option<u64>,
    pub prepared_ms: Option<u64>,
    pub bound_ms: Option<u64>,
    pub started_ms: Option<u64>,
    pub first_output_ms: Option<u64>,
}

/// One in-process simulated remote worker with its own SQLite journal,
/// `ReceiptSigner`, `SimLink` (`ControlLink::Remote`), and scripted runtime.
pub struct SimWorker {
    pub label: String,
    pub worker_id: WorkerId,
    pub enrollment: EnrollmentGen,
    pub control: ControlId,
    pub boot: BootId,
    pub instance: String,
    pub slots: u32,
    pub repos: BTreeSet<String>,
    pub extra_modes: BTreeSet<IsolationMode>,
    pub grant: Grant,
    pub signer: ReceiptSigner,
    pub link: Arc<SimLink>,
    pub journal: Journal,
    pub header: Option<Header>,
    pub clock: Arc<FakeClock>,
    pub timing: SimTiming,
    rng: Rng,
    inv_rev: u64,
    next_pane: AtomicU64,
    panes: BTreeMap<String, PaneSeen>,
    spaces: BTreeMap<OfferId, (String, Option<GitOid>)>,
    pending: Vec<Scripted>,
    /// Scripted fault: expire the next Offer instead of reserving it.
    pub expire_next_offer: bool,
    /// Scripted fault: emit CreateUncertain on the next Bind (real A9 -> Unknown).
    pub create_uncertain_next: bool,
    /// When true, finish an attempt as Succeeded right after emitting FirstOutput.
    pub auto_end_after_output: bool,
    /// Optional delay before register completes (for slow inventory P03).
    pub slow_inventory_ms: u64,
    /// When true, report Partial coverage with empty panes/reservations and all slots free (T22 clause 7).
    pub partial_free_report: bool,
    /// Scripted fault: simulate journal `ENOSPC`, declining new offers with `disk_low` while Cancel works.
    pub journal_enospc: bool,
    /// Count of offers declined due to `disk_low` (`ENOSPC`).
    pub disk_low_declines: usize,
    /// Count of offers declined due to local grant refusal.
    pub grant_declines: usize,
    /// Actuation counter per binding for `Command::Answer` (must never repeat for one prompt/nonce).
    pub actuations: BTreeMap<BindingId, u32>,
    /// Pre-dedupe set of distinct `CommandId`s received over the wire for each
    /// `(binding, nonce)` (recorded before `wj_commands` and `wj_deliveries`
    /// deduplication so at-least-once resend of the same command ID is allowed
    /// while a hub-issued second command ID for the same nonce is caught).
    pub answer_commands_received: BTreeMap<(BindingId, DeliveryId), BTreeSet<CommandId>>,
    /// Count of `DeliveryDisposition::Duplicate` replies emitted by this worker.
    pub duplicate_answer_dispositions: usize,
    /// Active bindings by attempt (`(binding, generation, block)`).
    pub active_bindings: BTreeMap<AttemptRef, (BindingId, BindingGen, String)>,
    pub registered_at_ms: Option<u64>,
    pub first_outputs: BTreeMap<AttemptRef, u64>,
    pub traces: BTreeMap<AttemptRef, AttemptTrace>,
}

impl SimWorker {
    pub fn capabilities(&self) -> Capabilities {
        let mut modes = self.extra_modes.clone();
        if !self.repos.is_empty() {
            modes.insert(IsolationMode::Isolated);
        }
        Capabilities {
            protocol: ProtocolRange { major: wire::PROTOCOL_MAJOR, minor_min: 0, minor_max: wire::PROTOCOL_MINOR },
            features: BTreeSet::new(),
            os: "macos".into(),
            arch: "aarch64".into(),
            agents: vec![AgentCap { app: AgentApp::ClaudeCode, version: Some("1.0".into()), hooks: true, models: vec![] }],
            tools: ["git".into(), "rust".into()].into(),
            runtimes: vec![RuntimeCap {
                kind: RuntimeKind::Rex,
                version: "1.0".into(),
                instance: self.instance.clone(),
                boot: self.boot.hex(),
                create_idempotency: CreateIdempotency::ServerLifetime,
                coverage: true,
                input: InputCaps { readiness: true, paste: true, keys: true, answers: vec![AgentApp::ClaudeCode] },
            }],
            workspace: WorkspaceCaps { folder: true, modes, bundles: false, local_clone: !self.repos.is_empty(), repos: self.repos.clone() },
            limits: Limits { slots: self.slots, disk_free_mb: 32 * 1024, max_bundle_mb: 256 },
            ephemeral: false,
        }
    }

    pub fn inventory(&mut self) -> Result<Inventory> {
        self.inv_rev += 1;
        if self.partial_free_report {
            return Ok(Inventory {
                revision: self.inv_rev,
                base: None,
                runtimes: vec![RuntimeInventory {
                    instance: self.instance.clone(),
                    boot: self.boot.hex(),
                    coverage: Coverage::Partial { missing: vec!["session:sim".into()] },
                    panes: vec![],
                    unmanaged: 0,
                    unmanaged_panes: vec![],
                }],
                reservations: vec![],
                launches: vec![],
                capacity: CapacityNow { slots_total: self.slots, slots_free: self.slots, unmanaged_agents: 0, disk_free_mb: 32 * 1024, draining: false },
                subagents: vec![],
            });
        }
        let (reservations, launches) = self.journal.read(|t| {
            let res: Vec<JournalReservation> = t
                .reservations()?
                .into_iter()
                .filter(|r| r.control == self.control && matches!(r.state, ReservationState::Held | ReservationState::Preparing | ReservationState::Launched))
                .map(|r| r.view())
                .collect();
            let l: Vec<JournalLaunch> = t
                .launches()?
                .into_iter()
                .filter(|l| l.control == self.control && !matches!(l.create, CreateOutcome::NotCreated { .. }) && l.void.is_none())
                .map(|l| l.view())
                .collect();
            Ok((res, l))
        })?;
        let used = reservations.iter().map(|r| r.slots).sum::<u32>();
        let slots_free = self.slots.saturating_sub(used);
        Ok(Inventory {
            revision: self.inv_rev,
            base: None,
            runtimes: vec![RuntimeInventory {
                instance: self.instance.clone(),
                boot: self.boot.hex(),
                coverage: Coverage::Complete,
                panes: self.panes.values().cloned().collect(),
                unmanaged: 0,
                unmanaged_panes: vec![],
            }],
            reservations,
            launches,
            capacity: CapacityNow { slots_total: self.slots, slots_free, unmanaged_agents: 0, disk_free_mb: 32 * 1024, draining: false },
            subagents: vec![],
        })
    }

    pub fn build_register(&mut self) -> Result<Register> {
        let inv = self.inventory()?;
        let commands_acked = self.journal.commands_acked(self.control)?;
        let written = self.journal.written(self.control)?;
        Ok(Register {
            v: wire::PROTOCOL_MAJOR,
            minor_min: 0,
            minor_max: wire::PROTOCOL_MINOR,
            control: self.control,
            principal: Principal::Worker { worker: self.worker_id, enrollment: self.enrollment },
            boot: self.boot,
            capabilities: Some(self.capabilities()),
            pools: vec![],
            inventory: inv,
            cursors: Cursors { commands_acked, written },
            config_report: None,
        })
    }

    /// Register with the control plane through `SimLink`, applying the Welcome
    /// grant and verdicts.
    pub async fn register(&mut self) -> Result<Welcome> {
        let req = self.build_register()?;
        let welcome = self.link.register(req).await?;
        self.apply_welcome(&welcome)?;
        self.registered_at_ms = Some(self.clock.mono_ms());
        Ok(welcome)
    }

    pub fn apply_welcome(&mut self, welcome: &Welcome) -> Result<()> {
        self.header = Some(welcome.header.clone());
        if let Some(g) = &welcome.grant {
            self.grant = g.clone();
        }
        self.journal.ack(self.control, &welcome.acks)?;
        for v in &welcome.resume {
            if matches!(v.verdict, wire::Verdict::Void) {
                self.journal.tx(|t| {
                    if let Some(r) = t.reservation_of(self.control, v.attempt)? {
                        t.set_reservation(r.offer, ReservationState::Released)?;
                    }
                    Ok(())
                })?;
                self.pending.retain(|s| match s {
                    Scripted::Prepared { attempt, .. }
                    | Scripted::Bound { attempt, .. }
                    | Scripted::Started { attempt, .. }
                    | Scripted::FirstOutput { attempt, .. }
                    | Scripted::OfferExpired { attempt, .. } => *attempt != v.attempt,
                });
            }
        }
        Ok(())
    }

    /// Build an `ExchangeRequest` with the worker's current header, ack cursor,
    /// unacked events, and requested long-poll hold duration (`wait_ms`).
    pub fn build_exchange(&self, wait_ms: u32) -> Result<ExchangeRequest> {
        let Some(header) = self.header.clone() else {
            return Err(anyhow!("worker {} is not registered", self.label));
        };
        let events = self.journal.unacked(self.control)?;
        let ack_commands = self.journal.commands_acked(self.control)?;
        Ok(ExchangeRequest { header, ack_commands, events, inventory: None, wait_ms, rpc_replies: vec![], config_report: None, capabilities: None, provider_health: None })
    }

    /// Spawn an in-flight long-poll exchange (`wait_ms > 0`) against the real
    /// router so the worker sits parked in a held exchange until woken.
    pub fn spawn_held_exchange(&self, wait_ms: u32) -> Result<tokio::task::JoinHandle<Result<ExchangeResponse>>> {
        let req = self.build_exchange(wait_ms)?;
        let link = self.link.clone();
        Ok(tokio::spawn(async move { link.exchange(req).await }))
    }

    /// Apply an `ExchangeResponse` returned by the control plane: update grant,
    /// ack delivered events, and apply returned commands.
    pub fn apply_exchange_response(&mut self, resp: &ExchangeResponse) -> Result<()> {
        if let Some(g) = &resp.grant {
            self.grant = g.clone();
        }
        self.journal.ack(self.control, &resp.acks)?;
        for cmd in &resp.commands {
            self.apply_command(cmd)?;
        }
        Ok(())
    }

    /// Send an immediate (`wait_ms: 0`) exchange to the control plane,
    /// delivering unacked events and applying returned commands.
    pub async fn exchange(&mut self) -> Result<ExchangeResponse> {
        let req = self.build_exchange(0)?;
        let resp = self.link.exchange(req).await?;
        self.apply_exchange_response(&resp)?;
        Ok(resp)
    }

    /// Send an immediate exchange carrying a full `Inventory` snapshot (used
    /// to publish live permission prompts on managed panes to `control::live`).
    pub async fn exchange_with_inventory(&mut self) -> Result<ExchangeResponse> {
        let mut req = self.build_exchange(0)?;
        req.inventory = Some(self.inventory()?);
        let resp = self.link.exchange(req).await?;
        self.apply_exchange_response(&resp)?;
        Ok(resp)
    }

    /// Update a simulated pane's live state and optional permission prompt.
    pub fn set_pane_prompt(&mut self, block: &str, state: &str, prompt: Option<wire::PromptSeen>) {
        if let Some(p) = self.panes.get_mut(block) {
            p.state = Some(state.to_string());
            p.prompt = prompt;
        }
    }

    /// Journal an attempt event on this worker's SQLite outbox.
    pub fn emit_attempt_event(&mut self, attempt: AttemptRef, body: &EventBody) -> Result<wire::WireEvent> {
        let stream = Stream::Attempt { attempt };
        self.journal.tx(|t| t.event(self.control, &stream, Lane::Run, body))
    }

    /// Simulate a worker restart on the same SQLite journal: advance `boot_id`,
    /// clear the link session header, and keep durable journal + live panes.
    pub fn restart_boot(&mut self) -> Result<BootId> {
        let boot = self.journal.begin_boot()?;
        self.boot = boot;
        self.header = None;
        Ok(boot)
    }

    /// Construct a `SimWorker` backed by a real HTTP `SimLink` against a
    /// scratch `wh serve` instance (used by P04).
    #[allow(clippy::too_many_arguments)]
    pub fn new_http(
        label: String,
        worker_id: WorkerId,
        enrollment: EnrollmentGen,
        control: ControlId,
        slots: u32,
        repos: BTreeSet<String>,
        grant: Grant,
        signer: ReceiptSigner,
        link: Arc<SimLink>,
        journal: Journal,
        boot: BootId,
        clock: Arc<FakeClock>,
        timing: SimTiming,
        seed: u64,
    ) -> Self {
        SimWorker {
            instance: format!("rex-sim-{label}"),
            label,
            worker_id,
            enrollment,
            control,
            boot,
            slots,
            repos,
            extra_modes: BTreeSet::new(),
            grant,
            signer,
            link,
            journal,
            header: None,
            clock,
            timing,
            rng: Rng::new(seed),
            inv_rev: 0,
            next_pane: AtomicU64::new(0),
            panes: BTreeMap::new(),
            spaces: BTreeMap::new(),
            pending: Vec::new(),
            expire_next_offer: false,
            create_uncertain_next: false,
            auto_end_after_output: false,
            slow_inventory_ms: 0,
            partial_free_report: false,
            journal_enospc: false,
            disk_low_declines: 0,
            grant_declines: 0,
            actuations: BTreeMap::new(),
            answer_commands_received: BTreeMap::new(),
            duplicate_answer_dispositions: 0,
            active_bindings: BTreeMap::new(),
            registered_at_ms: None,
            first_outputs: BTreeMap::new(),
            traces: BTreeMap::new(),
        }
    }

    /// Execute any scripted events whose due time on `FakeClock` has arrived.
    pub fn tick(&mut self) -> Result<usize> {
        let now = self.clock.mono_ms();
        let mut due = Vec::new();
        let mut later = Vec::new();
        for ev in self.pending.drain(..) {
            if ev.at_ms() <= now {
                due.push(ev);
            } else {
                later.push(ev);
            }
        }
        self.pending = later;
        let count = due.len();
        for ev in due {
            match ev {
                Scripted::OfferExpired { offer, attempt, .. } => {
                    let stream = Stream::Attempt { attempt };
                    self.journal.tx(|t| {
                        if let Some(r) = t.reservation(offer)? {
                            t.set_reservation(r.offer, ReservationState::Released)?;
                        }
                        t.event(self.control, &stream, Lane::Run, &EventBody::Declined { offer, reason: ReasonCode::OfferExpired, permanent: false })?;
                        Ok(())
                    })?;
                }
                Scripted::Prepared { attempt, cwd, head, .. } => {
                    let fenced = self.journal.read(|t| t.fenced(self.control, attempt))?;
                    if fenced {
                        continue;
                    }
                    let stream = Stream::Attempt { attempt };
                    self.journal.tx(|t| {
                        if let Some(r) = t.reservation_of(self.control, attempt)? {
                            t.set_reservation(r.offer, ReservationState::Held)?;
                        }
                        t.event(self.control, &stream, Lane::Run, &EventBody::Prepared { cwd, head, tree: None })?;
                        Ok(())
                    })?;
                    self.traces.entry(attempt).or_default().prepared_ms = Some(now);
                }
                Scripted::Bound { attempt, binding, generation, spawn, correlation, session, window, block, label, .. } => {
                    let fenced = self.journal.read(|t| t.fenced(self.control, attempt))?;
                    if fenced {
                        continue;
                    }
                    let stream = Stream::Attempt { attempt };
                    let b = Binding {
                        binding,
                        attempt,
                        generation,
                        worker: self.worker_id,
                        runtime: RuntimeKind::Rex,
                        instance: self.instance.clone(),
                        session: session.clone(),
                        window: Some(window.clone()),
                        block: block.clone(),
                        label: label.clone(),
                        agent_session: None,
                        correlation: Some(correlation),
                        state: BindingState::Pending,
                    };
                    self.panes.insert(
                        block.clone(),
                        PaneSeen {
                            session: session.clone(),
                            block: block.clone(),
                            label: label.clone(),
                            binding: Some((binding, generation)),
                            correlation: Some(correlation),
                            state: Some("working".into()),
                            input: None,
                            prompt: None,
                        },
                    );
                    self.active_bindings.insert(attempt, (binding, generation, block.clone()));
                    self.journal.tx(|t| {
                        t.set_create(binding, spawn, &CreateOutcome::Created { session, window: Some(window), block: block.clone() })?;
                        t.set_registered(binding, spawn, &WrapperRegistration { pid: 42_000 + spawn, block: block.clone(), at: self.clock.wall() })?;
                        t.event(self.control, &stream, Lane::Run, &EventBody::Bound { binding: b })?;
                        t.event(self.control, &stream, Lane::Run, &EventBody::Registered { binding, block })?;
                        Ok(())
                    })?;
                    self.traces.entry(attempt).or_default().bound_ms = Some(now);
                }
                Scripted::Started { attempt, activation, binding, generation, output_delay_ms, .. } => {
                    let fenced = self.journal.read(|t| t.fenced(self.control, attempt))?;
                    if fenced {
                        continue;
                    }
                    let stream = Stream::Attempt { attempt };
                    self.journal.tx(|t| {
                        t.consume(binding, 1)?;
                        t.event(self.control, &stream, Lane::Run, &EventBody::Started { activation, binding, generation })?;
                        Ok(())
                    })?;
                    self.traces.entry(attempt).or_default().started_ms = Some(now);
                    self.pending.push(Scripted::FirstOutput { at_ms: now + output_delay_ms, attempt });
                }
                Scripted::FirstOutput { attempt, .. } => {
                    self.first_outputs.insert(attempt, now);
                    self.traces.entry(attempt).or_default().first_output_ms = Some(now);
                    if self.auto_end_after_output {
                        self.end_attempt(attempt, Outcome::Exited, ReasonCode::PaneClosed)?;
                    }
                }
            }
        }
        Ok(count)
    }

    fn apply_command(&mut self, cmd: &WireCommand) -> Result<()> {
        // Record every distinct `CommandId` arriving for `(binding, nonce)`
        // BEFORE any stand-in command/delivery dedupe so a hub-issued repeat
        // command cannot hide while allowing at-least-once redelivery of the
        // exact same command ID.
        if let Command::Answer(ans) = &cmd.body {
            self.answer_commands_received.entry((ans.binding, ans.nonce)).or_default().insert(cmd.command);
        }
        let already = self.journal.read(|t| Ok(t.command(self.control, cmd)?.is_some() || t.retired_command(self.control, cmd)?.is_some()))?;
        if already {
            return Ok(());
        }
        let now = self.clock.mono_ms();
        match &cmd.body {
            Command::Offer(o) => self.apply_offer(cmd, o, now),
            Command::Prepare(p) => self.apply_prepare(cmd, p, now),
            Command::Bind(b) => self.apply_bind(cmd, b, now),
            Command::Activate(a) => self.apply_activate(cmd, a, now),
            Command::Cancel(c) => {
                let stream = Stream::Attempt { attempt: c.attempt };
                self.pending.retain(|s| match s {
                    Scripted::Prepared { attempt, .. }
                    | Scripted::Bound { attempt, .. }
                    | Scripted::Started { attempt, .. }
                    | Scripted::FirstOutput { attempt, .. }
                    | Scripted::OfferExpired { attempt, .. } => *attempt != c.attempt,
                });
                self.journal.tx(|t| {
                    t.put_command(self.control, cmd, "accepted")?;
                    t.fence_with(self.control, c.attempt, c.close_pane)?;
                    let never_started = !t.launches_of(self.control, c.attempt)?.iter().any(|l| l.ran());
                    if let Some(r) = t.reservation_of(self.control, c.attempt)? {
                        t.set_reservation(r.offer, ReservationState::Released)?;
                    }
                    t.event(self.control, &stream, Lane::Run, &EventBody::Stopped { never_started, process_gone: true, workspace: WorkspaceDisposition::Released })?;
                    Ok(())
                })?;
                Ok(())
            }
            Command::ReleaseOffer(ro) => {
                self.pending.retain(|s| match s {
                    Scripted::Prepared { attempt, .. }
                    | Scripted::Bound { attempt, .. }
                    | Scripted::Started { attempt, .. }
                    | Scripted::FirstOutput { attempt, .. }
                    | Scripted::OfferExpired { attempt, .. } => *attempt != ro.attempt,
                });
                self.journal.tx(|t| {
                    t.put_command(self.control, cmd, "accepted")?;
                    if let Some(r) = t.reservation(ro.offer)? {
                        t.set_reservation(r.offer, ReservationState::Released)?;
                    }
                    Ok(())
                })?;
                Ok(())
            }
            Command::Settle(s) => {
                self.journal.tx(|t| {
                    t.put_command(self.control, cmd, "accepted")?;
                    if let Some(r) = t.reservation_of(self.control, s.attempt)? {
                        t.set_reservation(r.offer, ReservationState::Released)?;
                    }
                    Ok(())
                })?;
                Ok(())
            }
            Command::Answer(ans) => self.apply_answer(cmd, ans),
            _ => {
                self.journal.tx(|t| t.put_command(self.control, cmd, "accepted"))?;
                Ok(())
            }
        }
    }

    fn apply_answer(&mut self, cmd: &WireCommand, ans: &Answer) -> Result<()> {
        let pane_entry = self.panes.iter().find(|(_, p)| p.binding == Some((ans.binding, ans.generation))).map(|(blk, p)| (blk.clone(), p.prompt.clone()));
        let attempt = self.active_bindings.iter().find(|(_, (b, g, _))| *b == ans.binding && *g == ans.generation).map(|(a, _)| *a);
        let stream = match attempt {
            Some(a) => Stream::Attempt { attempt: a },
            None => Stream::Principal,
        };
        let existing = self.journal.read(|t| t.delivery(self.control, ans.nonce))?;
        if let Some(Some(prev)) = existing {
            self.duplicate_answer_dispositions += 1;
            let dup = DeliveryDisposition::Duplicate { first: Box::new(prev) };
            self.journal.tx(|t| {
                t.put_command(self.control, cmd, "accepted")?;
                t.event(self.control, &stream, Lane::Input, &EventBody::Delivered { delivery: ans.nonce, disposition: dup })?;
                Ok(())
            })?;
            return Ok(());
        }
        let disp = match pane_entry {
            Some((blk, Some(prompt))) if prompt.digest == ans.prompt => {
                *self.actuations.entry(ans.binding).or_insert(0) += 1;
                if let Some(p) = self.panes.get_mut(&blk) {
                    p.prompt = None;
                    p.state = Some("working".into());
                }
                DeliveryDisposition::Delivered { started: true }
            }
            _ => DeliveryDisposition::Stale,
        };
        self.journal.tx(|t| {
            t.put_command(self.control, cmd, "accepted")?;
            t.put_delivery(self.control, ans.nonce, ans.binding, ans.generation)?;
            t.set_delivery(self.control, ans.nonce, &disp)?;
            t.event(self.control, &stream, Lane::Input, &EventBody::Delivered { delivery: ans.nonce, disposition: disp })?;
            Ok(())
        })?;
        Ok(())
    }

    fn grant_refuses(&self, o: &Offer) -> Option<ReasonCode> {
        if !self.grant.roles.contains(&o.role.kind) {
            return Some(ReasonCode::GrantRole);
        }
        let allowed = match &o.workspace {
            WorkspaceSpec::Git { repo, .. } => crate::control::pools::repo_allowed(&self.grant.projects, repo),
            WorkspaceSpec::Folder { .. } => self.grant.trust == TrustClass::Owner,
        };
        (!allowed).then_some(ReasonCode::GrantProject)
    }

    fn apply_offer(&mut self, cmd: &WireCommand, o: &Offer, now: u64) -> Result<()> {
        self.traces.entry(o.attempt).or_default().offered_ms = Some(now);
        if self.expire_next_offer {
            self.expire_next_offer = false;
            self.journal.tx(|t| t.put_command(self.control, cmd, "accepted"))?;
            self.pending.push(Scripted::OfferExpired { at_ms: now + u64::from(o.ttl_ms), offer: o.offer, attempt: o.attempt });
            return Ok(());
        }
        let stream = Stream::Attempt { attempt: o.attempt };
        if self.journal_enospc {
            self.disk_low_declines += 1;
            self.journal.tx(|t| {
                t.put_command(self.control, cmd, "accepted")?;
                t.event(self.control, &stream, Lane::Run, &EventBody::Declined { offer: o.offer, reason: ReasonCode::DiskLow, permanent: false })?;
                Ok(())
            })?;
            return Ok(());
        }
        if let Some(reason) = self.grant_refuses(o) {
            self.grant_declines += 1;
            self.journal.tx(|t| {
                t.put_command(self.control, cmd, "accepted")?;
                t.event(self.control, &stream, Lane::Run, &EventBody::Declined { offer: o.offer, reason, permanent: false })?;
                Ok(())
            })?;
            return Ok(());
        }
        let cwd = match &o.workspace {
            WorkspaceSpec::Folder { path } => (path.clone(), None),
            WorkspaceSpec::Git { repo, head, .. } => (format!("/sim/{}/ws/{}", self.label, o.attempt), (!repo.is_empty()).then_some(head.clone())),
        };
        let res = Reservation {
            offer: o.offer,
            control: self.control,
            attempt: o.attempt,
            workspace: Some(o.workspace_key.clone()),
            slots: o.resources.slots,
            boot: self.boot,
            lease_until_mono_ms: now + u64::from(o.ttl_ms),
            state: ReservationState::Held,
        };
        let reserved = self.journal.tx(|t| {
            t.put_command(self.control, cmd, "accepted")?;
            let held = t.slots_held()? as u32;
            if held.saturating_add(o.resources.slots) > self.slots {
                t.event(self.control, &stream, Lane::Run, &EventBody::Declined { offer: o.offer, reason: ReasonCode::NoCapacity, permanent: false })?;
                return Ok(false);
            }
            match t.reserve(&res)? {
                Ok(()) => {
                    t.event(self.control, &stream, Lane::Run, &EventBody::Reserved { offer: o.offer, workspace: Some(o.workspace_key.clone()) })?;
                    Ok(true)
                }
                Err(_) => {
                    t.event(self.control, &stream, Lane::Run, &EventBody::Declined { offer: o.offer, reason: ReasonCode::WorkspaceLocked, permanent: false })?;
                    Ok(false)
                }
            }
        })?;
        if reserved {
            self.spaces.insert(o.offer, cwd);
            self.traces.entry(o.attempt).or_default().reserved_ms = Some(now);
        }
        Ok(())
    }

    fn apply_prepare(&mut self, cmd: &WireCommand, p: &Prepare, now: u64) -> Result<()> {
        let stream = Stream::Attempt { attempt: p.attempt };
        let (cwd, head) = self.spaces.get(&p.offer).cloned().unwrap_or_else(|| (format!("/sim/{}/ws/{}", self.label, p.attempt), None));
        self.journal.tx(|t| {
            t.put_command(self.control, cmd, "accepted")?;
            if let Some(r) = t.reservation(p.offer)? {
                t.set_reservation(r.offer, ReservationState::Preparing)?;
            }
            t.event(self.control, &stream, Lane::Run, &EventBody::Preparing { lease_ms: p.lease_ms })?;
            Ok(())
        })?;
        self.traces.entry(p.attempt).or_default().preparing_ms = Some(now);
        let delay = self.rng.range(self.timing.prepare_min_ms, self.timing.prepare_max_ms);
        self.pending.push(Scripted::Prepared { at_ms: now + delay, attempt: p.attempt, cwd, head });
        Ok(())
    }

    fn apply_bind(&mut self, cmd: &WireCommand, b: &Bind, now: u64) -> Result<()> {
        let pane_n = self.next_pane.fetch_add(1, Ordering::SeqCst) + 1;
        let session = format!("session:sim-{}-{pane_n}", self.label);
        let window = format!("window:sim-{}-{pane_n}", self.label);
        let block = format!("block:sim-{}-{pane_n}", self.label);
        let key = format!("wh-{}-{}", b.binding.0.hex(), b.spawn);
        self.journal.tx(|t| {
            t.put_command(self.control, cmd, "accepted")?;
            t.put_launch(self.control, b.attempt, b.binding, b.generation, b.spawn, b.correlation, Some(&key))?;
            t.set_launch_label(b.binding, b.spawn, &format!("{}/{}", b.session_label, b.label))?;
            if let Some(r) = t.reservation_of(self.control, b.attempt)? {
                t.set_reservation(r.offer, ReservationState::Launched)?;
            }
            if self.create_uncertain_next {
                let stream = Stream::Attempt { attempt: b.attempt };
                t.event(self.control, &stream, Lane::Run, &EventBody::CreateUncertain { binding: b.binding, why: "create reply lost".into() })?;
            }
            Ok(())
        })?;
        if self.create_uncertain_next {
            self.create_uncertain_next = false;
            return Ok(());
        }
        // Split the 100-800 ms spawn budget: half for create + register, half for activate + start.
        let spawn_total = self.rng.range(self.timing.spawn_min_ms, self.timing.spawn_max_ms);
        let bind_delay = (spawn_total / 2).max(1);
        self.pending.push(Scripted::Bound {
            at_ms: now + bind_delay,
            attempt: b.attempt,
            binding: b.binding,
            generation: b.generation,
            spawn: b.spawn,
            correlation: b.correlation,
            session,
            window,
            block,
            label: b.label.clone(),
        });
        Ok(())
    }

    fn apply_activate(&mut self, cmd: &WireCommand, a: &Activate, now: u64) -> Result<()> {
        self.journal.tx(|t| {
            t.put_command(self.control, cmd, "accepted")?;
            t.put_activation(self.control, a, self.boot, now + u64::from(a.ttl_ms))?;
            Ok(())
        })?;
        let spawn_total = self.rng.range(self.timing.spawn_min_ms, self.timing.spawn_max_ms);
        let start_delay = (spawn_total - spawn_total / 2).max(1);
        let output_delay = self.rng.range(self.timing.output_min_ms, self.timing.output_max_ms);
        self.pending.push(Scripted::Started {
            at_ms: now + start_delay,
            attempt: a.attempt,
            activation: a.activation,
            binding: a.binding,
            generation: a.generation,
            output_delay_ms: output_delay,
        });
        Ok(())
    }

    /// Sign a real DSSE `Receipt` for `attempt` with this worker's current key
    /// and enrollment (or an explicit `(signer, enrollment)` for old-key
    /// receipt tests) and journal `EventBody::Ended`.
    pub fn end_attempt(&mut self, attempt: AttemptRef, outcome: Outcome, reason: ReasonCode) -> Result<()> {
        self.end_attempt_with(attempt, outcome, reason, &self.signer.clone(), self.enrollment)
    }

    pub fn end_attempt_with(&mut self, attempt: AttemptRef, outcome: Outcome, reason: ReasonCode, signer: &ReceiptSigner, enrollment: EnrollmentGen) -> Result<()> {
        let stream = Stream::Attempt { attempt };
        let at = self.clock.wall();
        let binding = self.journal.read(|t| {
            let ls = t.launches_of(self.control, attempt)?;
            Ok(ls.last().map(|l| (l.binding, l.generation, l.block().map(str::to_string))))
        })?;
        if let Some((_, _, Some(ref blk))) = binding {
            self.panes.remove(blk);
        }
        self.journal.tx(|t| {
            let next_seq = t.next_seq(self.control, &stream)?;
            let receipt = Receipt {
                v: 1,
                class: ReceiptClass::ObservedExit,
                control: self.control,
                worker: self.worker_id,
                enrollment,
                boot: self.boot,
                attempt,
                binding: binding.as_ref().map(|(b, g, _)| (*b, *g)),
                outcome,
                reason,
                exit: Some(0),
                events_through: next_seq.saturating_sub(1),
                workspace: WorkspaceDisposition::Released,
                outputs: vec![],
                at: at.clone(),
            };
            let env = signer.sign(&receipt);
            if let Some(r) = t.reservation_of(self.control, attempt)? {
                t.set_reservation(r.offer, ReservationState::Released)?;
            }
            t.event(self.control, &stream, Lane::Run, &EventBody::Ended { receipt: env })?;
            Ok(())
        })?;
        Ok(())
    }

    /// Rotate this worker's key using a rotation invite code, swapping
    /// signer and enrollment, retiring the old enrollment in the journal, and
    /// re-registering while keeping live attempts intact.
    pub async fn rotate(&mut self, code: &str) -> Result<(Key, EnrollmentGen)> {
        let old_key = self.signer.key();
        let old_enrollment = self.enrollment;
        let new_key = Key::from_seed("worker", &self.rng.seed32())?;
        let sig = enroll::sign_lines(&old_key, &Prior::lines(self.control, self.worker_id, old_enrollment, &new_key.keyid(), code));
        let enroll_req = Enroll {
            v: 1,
            code: code.to_string(),
            kind: EnrollKind::Host,
            key: new_key.keyid(),
            pubkey: new_key.pubkey_base64(),
            label: self.label.clone(),
            capabilities: Some(self.capabilities()),
            prior: Some(Prior { worker: self.worker_id, enrollment: old_enrollment, sig }),
        };
        let body = serde_json::to_vec(&enroll_req)?;
        let (status, bytes) = self.link.post_signed("/worker/v1/enroll", body).await?;
        if status != StatusCode::OK {
            return Err(anyhow!("rotation enroll failed ({status}): {}", String::from_utf8_lossy(&bytes)));
        }
        let enrolled: enroll::Enrolled = serde_json::from_slice(&bytes)?;
        self.journal.retire(self.control, old_enrollment)?;
        self.signer.replace(new_key);
        self.enrollment = enrolled.enrollment;
        self.link.set_enrollment(enrolled.enrollment);
        self.header = None;
        self.register().await?;
        Ok((old_key, old_enrollment))
    }
}

/// Scratch directory removed on drop for a simulated cluster.
pub struct SimDir(pub PathBuf);

impl Drop for SimDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Complete simulated fleet: one control plane on a scratch SQLite
/// store, a shared `FakeClock`, and N in-process `SimWorker` peers.
pub struct SimWorld {
    pub dir: SimDir,
    pub db_path: PathBuf,
    pub keys_dir: PathBuf,
    pub clock: Arc<FakeClock>,
    pub shared: Shared,
    pub control: ControlId,
    pub workers: Vec<SimWorker>,
    pub providers: Vec<SimProvider>,
    pub rng: Rng,
    pub timing: SimTiming,
    seed: u64,
}

impl SimWorld {
    pub fn new(tag: &str, seed: u64) -> Self {
        let dir = SimDir(std::env::temp_dir().join(format!("wh-sim-{tag}-{}", random_id().short())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let db_path = dir.0.join("control").join("wheelhouse.db");
        let keys_dir = dir.0.join("control").join("keys");
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let clock = Arc::new(FakeClock::at(&crate::time::now_ms()));
        let rng = Rng::new(seed);
        let shared = Self::open_control(&db_path, &keys_dir, clock.clone());
        let control = {
            let c = shared.lock();
            cs::control_id(c.store.conn()).unwrap()
        };
        SimWorld { dir, db_path, keys_dir, clock, shared, control, workers: Vec::new(), providers: Vec::new(), rng, timing: SimTiming::default(), seed }
    }

    fn open_control(db_path: &std::path::Path, keys_dir: &std::path::Path, clock: Arc<FakeClock>) -> Shared {
        let store = Store::open(db_path).unwrap();
        let keys = Keyring::open(keys_dir).unwrap();
        let mut core = Core::new_as(store, keys, "sim-owner", crate::identity::Identity::default()).unwrap();
        core.workers = Links::with_clock(clock.clone());
        core.clock = clock;
        Shared::new(core)
    }

    pub fn seed(&self) -> u64 {
        self.seed
    }

    /// Reopen the control plane on the same scratch SQLite store and `FakeClock`,
    /// wiping all in-memory state (`Links`, `Fair`, `Runs::held`, `Admission`)
    /// and rebinding every worker's in-memory transport to the new `Shared`.
    pub fn restart(&mut self) {
        let fresh = Self::open_control(&self.db_path, &self.keys_dir, self.clock.clone());
        self.shared = fresh.clone();
        for w in &mut self.workers {
            w.link.rebind(fresh.clone());
            w.header = None;
        }
        for p in &mut self.providers {
            p.rebind(fresh.clone());
        }
    }

    /// Enroll and register a new remote worker in the simulated fleet.
    pub async fn add_worker(&mut self, label: &str, slots: u32, repos: &[&str], pools: &[&str], labels: &[&str]) -> Result<usize> {
        let idx = self.workers.len();
        let mut grant_json = json!({
            "roles": ["agent", "reviewer", "checker", "builder", "helper"],
            "projects": ["*"],
            "max_slots": slots,
            "trust": "owner",
        });
        if !pools.is_empty() {
            grant_json["pools"] = json!(pools);
        }
        if !labels.is_empty() {
            grant_json["labels"] = json!(labels);
        }
        let inv_req: InviteRequest = serde_json::from_value(json!({ "label": label, "grant": grant_json }))?;
        let inv = enroll::invite(&self.shared, inv_req).map_err(|d| anyhow!("invite {label}: {d:?}"))?;
        let key = Key::from_seed("worker", &self.rng.seed32())?;
        let enrolled = enroll::enroll(
            &self.shared,
            &Enroll { v: 1, code: inv.code, kind: EnrollKind::Host, key: key.keyid(), pubkey: key.pubkey_base64(), label: label.to_string(), capabilities: None, prior: None },
        )
        .map_err(|d| anyhow!("enroll {label}: {d:?}"))?;

        let wdir = self.dir.0.join(format!("worker-{label}-{idx}"));
        let (mut journal, _) = Journal::open(&wdir)?;
        let boot = journal.begin_boot()?;
        let signer = ReceiptSigner::new(key);
        let link = Arc::new(SimLink::new(self.shared.clone(), self.control, enrolled.worker, enrolled.enrollment, signer.clone(), self.clock.clone()));
        let repos_set: BTreeSet<String> = repos.iter().map(|s| s.to_string()).collect();
        let grant = Grant {
            revision: 1,
            projects: ["*".to_string()].into(),
            roles: [RoleKind::Agent, RoleKind::Reviewer, RoleKind::Checker, RoleKind::Builder, RoleKind::Helper].into(),
            pools: pools.iter().map(|s| s.to_string()).collect(),
            max_slots: slots,
            trust: TrustClass::Owner,
            labels: labels.iter().map(|s| s.to_string()).collect(),
        };
        let worker_seed = self.rng.next_u64();
        let mut w = SimWorker {
            label: label.to_string(),
            worker_id: enrolled.worker,
            enrollment: enrolled.enrollment,
            control: self.control,
            boot,
            instance: format!("rex-sim-{label}-{idx}"),
            slots,
            repos: repos_set,
            extra_modes: BTreeSet::new(),
            grant,
            signer,
            link,
            journal,
            header: None,
            clock: self.clock.clone(),
            timing: self.timing,
            rng: Rng::new(worker_seed),
            inv_rev: 0,
            next_pane: AtomicU64::new(0),
            panes: BTreeMap::new(),
            spaces: BTreeMap::new(),
            pending: Vec::new(),
            expire_next_offer: false,
            create_uncertain_next: false,
            auto_end_after_output: false,
            slow_inventory_ms: 0,
            partial_free_report: false,
            journal_enospc: false,
            disk_low_declines: 0,
            grant_declines: 0,
            actuations: BTreeMap::new(),
            answer_commands_received: BTreeMap::new(),
            duplicate_answer_dispositions: 0,
            active_bindings: BTreeMap::new(),
            registered_at_ms: None,
            first_outputs: BTreeMap::new(),
            traces: BTreeMap::new(),
        };
        w.register().await?;
        self.workers.push(w);
        Ok(idx)
    }

    /// Create a scratch docket on the control plane.
    pub fn open_docket(&self, title: &str) -> String {
        self.shared.lock().open(&crate::hub::Who::Hub, title, json!({})).unwrap()
    }

    /// Submit a run directly through `accept::submit_in` (off the fast path, so
    /// the dispatcher's pass schedules it deterministically).
    pub fn submit(&self, docket: &str, mut spec: RunSpec, request_id: &str) -> Result<RunId> {
        spec.target = Target::Docket { docket: docket.to_string() };
        let mut core = self.shared.lock();
        let policy = cs::Policy {
            session_label: "wheelhouse".into(),
            launch: Some(wire::Launch {
                argv: vec!["claude".into()],
                env: BTreeMap::new(),
                unset: vec![],
                cwd: String::new(),
                then_deliver: None,
                token: false,
                disable_codex_mcp: false,
            }),
            ..cs::Policy::default()
        };
        let sub = accept::Submission {
            principal: "owner".to_string(),
            request_id: RequestId::parse(request_id).map_err(|e| anyhow!("request_id {request_id:?}: {e}"))?,
            spec,
            supersede: None,
            origin: "api".to_string(),
            policy,
        };
        accept::submit_in(&mut core, &sub).map(|a| a.run).map_err(|e| anyhow!("submit {:?}: {}", e.code, e.message))
    }

    /// Build a standard isolated Git `RunSpec` for `repo` with `priority` and
    /// `placement`.
    pub fn git_spec(repo: &str, priority: Priority, placement: Placement) -> RunSpec {
        Self::git_spec_mode(repo, IsolationMode::Isolated, None, priority, placement)
    }

    /// Build a Git `RunSpec` with explicit workspace `mode` and optional `lineage`.
    pub fn git_spec_mode(repo: &str, mode: IsolationMode, lineage: Option<&str>, priority: Priority, placement: Placement) -> RunSpec {
        RunSpec {
            v: SPEC_VERSION,
            target: Target::NewDocket,
            role: RoleSpec { kind: RoleKind::Agent, label: None, instance: None, round: None },
            agent: AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
            workspace: WorkspaceSpec::Git { repo: repo.to_string(), base: None, head: GitOid::parse(&"3".repeat(40)).unwrap(), mode, lineage: lineage.map(str::to_string) },
            placement,
            priority,
            prompt: Some(PromptSpec { text: "Simulated task".into(), images: vec![] }),
            resources: Resources { slots: 1 },
            title: None,
        }
    }

    /// One deterministic simulation tick: advance `FakeClock` by `dt_ms`, run
    /// worker scripted timers, run the freshness sweep, run `dispatch::pass`
    /// and `dispatch::drive`, and exchange with every reachable registered
    /// worker.
    pub async fn step(&mut self, dt_ms: u64) -> Result<()> {
        if dt_ms > 0 {
            self.clock.advance(dt_ms);
        }
        for w in &mut self.workers {
            w.tick()?;
        }
        let _ = worker_api::sweep(&self.shared);
        let _ = dispatch::pass(&self.shared);
        {
            let mut core = self.shared.lock();
            let _ = dispatch::drive(&mut core);
        }
        for w in &mut self.workers {
            if w.link.is_unreachable() {
                continue;
            }
            if w.header.is_none() {
                let _ = w.register().await;
            }
            if w.header.is_some() {
                let _ = w.exchange().await;
            }
        }
        for p in &mut self.providers {
            let _ = p.tick_and_drive().await;
        }
        // Drive any newly received events (Reserved -> Prepare, Prepared -> Bind, Bound -> Activate).
        {
            let mut core = self.shared.lock();
            let _ = dispatch::drive(&mut core);
        }
        Ok(())
    }

    /// Step the simulated world by `step_ms` until `pred` returns true or
    /// `max_ms` of simulated time elapses.
    pub async fn run_until(&mut self, max_ms: u64, step_ms: u64, mut pred: impl FnMut(&SimWorld) -> bool) -> Result<()> {
        let mut elapsed = 0u64;
        while !pred(self) {
            if elapsed >= max_ms {
                return Err(anyhow!("simulator did not reach target state within {max_ms} ms of simulated time"));
            }
            self.step(step_ms).await?;
            elapsed += step_ms;
        }
        Ok(())
    }

    pub fn run_row(&self, run: RunId) -> cs::RunRow {
        cs::run(self.shared.lock().store.conn(), run).unwrap().unwrap()
    }

    pub fn current_attempt(&self, run: RunId) -> Option<cs::AttemptRow> {
        let core = self.shared.lock();
        let r = cs::run(core.store.conn(), run).unwrap()?;
        let n = r.current_n?;
        cs::attempt(core.store.conn(), AttemptRef { run, n }).unwrap()
    }

    pub fn attempts(&self, run: RunId) -> Vec<cs::AttemptRow> {
        cs::attempts(self.shared.lock().store.conn(), run).unwrap()
    }

    pub fn phase(&self, run: RunId) -> Option<AttemptPhase> {
        self.current_attempt(run).map(|a| a.phase)
    }

    /// Call the control plane's HTTP router in memory (no TCP socket).
    pub async fn api(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value, axum::http::HeaderMap) {
        let mut req =
            axum::http::Request::builder().method(method).uri(uri).header("host", "127.0.0.1:7500").header("x-wheelhouse", "1").header("content-type", "application/json");
        if method != "GET" && method != "HEAD" {
            req = req.header("origin", "http://127.0.0.1:7500");
        }
        let body = body.map_or_else(axum::body::Body::empty, |b| axum::body::Body::from(b.to_string()));
        let res = crate::server::router(self.shared.clone()).oneshot(req.body(body).unwrap()).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = axum::body::to_bytes(res.into_body(), 16 << 20).await.unwrap();
        let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, v, headers)
    }
}

/// Compute percentile `q` (0.0..=1.0) on a slice of durations in milliseconds.
pub fn percentile_ms(samples: &[u64], q: f64) -> u64 {
    if samples.is_empty() {
        return 0;
    }
    let mut s = samples.to_vec();
    s.sort_unstable();
    let idx = ((s.len() as f64 * q).ceil() as usize).saturating_sub(1).min(s.len() - 1);
    s[idx]
}

#[cfg(test)]
mod tests {
    /// Wall time a simulated step may take before a test calls it hung: a
    /// parallel `cargo test` slows steps far past the product's targets,
    /// which are asserted in simulated time.
    const HANG_MS: u64 = 30_000;

    use super::*;
    use crate::control::compact;
    use crate::execution::state::RunStatus;
    use crate::settings::registry::{AccountSetting, ExecutionSettings, execution_settings_from};

    struct SettingsGuard;
    impl Drop for SettingsGuard {
        fn drop(&mut self) {
            dispatch::tests::m3::SETTINGS.with(|s| *s.borrow_mut() = None);
        }
    }

    fn with_settings(f: impl FnOnce(&mut ExecutionSettings)) -> SettingsGuard {
        let mut s = execution_settings_from(&json!({}));
        f(&mut s);
        dispatch::tests::m3::SETTINGS.with(|x| *x.borrow_mut() = Some(s));
        SettingsGuard
    }

    fn claude_account(max: u32) -> AccountSetting {
        AccountSetting { name: "claude".into(), apps: [AgentApp::ClaudeCode].into(), workers: ["*".to_string()].into(), max }
    }

    fn auto() -> Placement {
        Placement::Auto { requires: Default::default() }
    }

    fn pin(worker: WorkerId) -> Placement {
        Placement::Pin { worker, requires: Default::default() }
    }

    #[tokio::test]
    async fn sim_smoke_places_prepares_binds_starts_and_ends_a_run() {
        let seed = 0x5100_0001;
        let mut w = SimWorld::new("smoke", seed);
        w.add_worker("w1", 4, &["acme/api"], &[], &[]).await.unwrap();
        let d = w.open_docket("Smoke");
        let rid = w.rng.req_id();
        let run = w.submit(&d, SimWorld::git_spec("acme/api", Priority::Normal, auto()), &rid).unwrap();
        w.run_until(5_000, 50, |w| w.phase(run) == Some(AttemptPhase::Running)).await.unwrap();
        let a = w.current_attempt(run).unwrap();
        assert_eq!(a.phase, AttemptPhase::Running);
        assert_eq!(a.worker_id, Some(w.workers[0].worker_id));
        let ar = AttemptRef { run, n: a.n };
        let tr = w.workers[0].traces.get(&ar).expect("trace recorded");
        assert!(tr.reserved_ms.is_some());
        assert!(tr.prepared_ms.unwrap() >= tr.preparing_ms.unwrap() + 50);
        assert!(tr.started_ms.unwrap() >= tr.bound_ms.unwrap());
        w.workers[0].end_attempt(ar, Outcome::Exited, ReasonCode::PaneClosed).unwrap();
        w.run_until(2_000, 50, |w| w.phase(run) == Some(AttemptPhase::Ended)).await.unwrap();
        assert_eq!(w.current_attempt(run).unwrap().outcome, Some(Outcome::Exited));
    }

    /// T06 (simulated): two runs contend for one last slot, one last
    /// permit, and one writable lineage key; repeated killed at
    /// `dispatch.planned` and `dispatch.committed`, and with an offer that
    /// expires at the worker (A3, requeued).
    #[tokio::test]
    async fn t06_contention_kill_points_and_expired_offer() {
        let seed = 0x7060_0001u64;

        // 1. Contention for one last slot (1 worker with 1 slot).
        {
            let _g = with_settings(|s| s.interactive_reserve = 0);
            let mut w = SimWorld::new("t06-slot", seed);
            w.add_worker("w1", 1, &["acme/api"], &[], &[]).await.unwrap();
            let d1 = w.open_docket("Slot A");
            let d2 = w.open_docket("Slot B");
            let (id1, id2) = (w.rng.req_id(), w.rng.req_id());
            let r1 = w.submit(&d1, SimWorld::git_spec("acme/api", Priority::Normal, auto()), &id1).unwrap();
            let r2 = w.submit(&d2, SimWorld::git_spec("acme/api", Priority::Normal, auto()), &id2).unwrap();
            w.run_until(5_000, 50, |w| w.phase(r1) == Some(AttemptPhase::Running) || w.phase(r2) == Some(AttemptPhase::Running)).await.unwrap();
            let (win, wait) = if w.phase(r1) == Some(AttemptPhase::Running) { (r1, r2) } else { (r2, r1) };
            assert_eq!(w.run_row(win).status, RunStatus::Running);
            let wr = w.run_row(wait);
            assert_eq!(wr.status, RunStatus::Queued);
            // Both runs contended in the same pass for 1 slot: the loser stores
            // `fair_share` ("other runs took the free slots first this pass"), and
            // the run keeps that stored capacity-class code without churning on later
            // passes while live `/placement` computes `no_capacity`.
            assert_eq!(wr.queue.as_ref().map(|q| q.code), Some(ReasonCode::FairShare), "slot loser stores fair_share: {:?}", wr.queue);
            let (st, why, _) = w.api("GET", &format!("/api/v1/runs/{}/placement", wait.hex()), None).await;
            assert_eq!(st, StatusCode::OK);
            assert_eq!(why["code"], "no_capacity", "live explanation names no_capacity: {why}");
            // A third run submitted after the slot is already held stores `no_capacity` directly.
            let d3 = w.open_docket("Slot C");
            let id3 = w.rng.req_id();
            let r3 = w.submit(&d3, SimWorld::git_spec("acme/api", Priority::Normal, auto()), &id3).unwrap();
            w.step(50).await.unwrap();
            assert_eq!(w.run_row(r3).queue.as_ref().map(|q| q.code), Some(ReasonCode::NoCapacity), "submitting onto full worker stores no_capacity");
        }

        // 2. Contention for one last permit (2 workers × 4 slots, claude max 1).
        {
            let _g = with_settings(|s| {
                s.interactive_reserve = 0;
                s.accounts = vec![claude_account(1)];
            });
            let mut w = SimWorld::new("t06-permit", seed + 1);
            w.add_worker("w1", 4, &["acme/api"], &[], &[]).await.unwrap();
            w.add_worker("w2", 4, &["acme/api"], &[], &[]).await.unwrap();
            let d1 = w.open_docket("Permit A");
            let d2 = w.open_docket("Permit B");
            let (id1, id2) = (w.rng.req_id(), w.rng.req_id());
            let r1 = w.submit(&d1, SimWorld::git_spec("acme/api", Priority::Normal, auto()), &id1).unwrap();
            let r2 = w.submit(&d2, SimWorld::git_spec("acme/api", Priority::Normal, auto()), &id2).unwrap();
            w.run_until(5_000, 50, |w| w.phase(r1) == Some(AttemptPhase::Running) || w.phase(r2) == Some(AttemptPhase::Running)).await.unwrap();
            let wait = if w.phase(r1) == Some(AttemptPhase::Running) { r2 } else { r1 };
            let (st, why, _) = w.api("GET", &format!("/api/v1/runs/{}/placement", wait.hex()), None).await;
            assert_eq!(st, StatusCode::OK);
            assert_eq!(why["code"], "permit_exhausted", "live explanation names permit_exhausted: {why}");
        }

        // 3. Contention for one writable lineage key (2 workers × 4 slots).
        {
            let _g = with_settings(|s| s.interactive_reserve = 0);
            let mut w = SimWorld::new("t06-lineage", seed + 2);
            w.add_worker("w1", 4, &["acme/api"], &[], &[]).await.unwrap();
            w.add_worker("w2", 4, &["acme/api"], &[], &[]).await.unwrap();
            for worker in &mut w.workers {
                worker.extra_modes.insert(IsolationMode::Writable);
                worker.register().await.unwrap();
            }
            let d1 = w.open_docket("Lineage A");
            let d2 = w.open_docket("Lineage B");
            let (id1, id2) = (w.rng.req_id(), w.rng.req_id());
            let r1 = w.submit(&d1, SimWorld::git_spec_mode("acme/api", IsolationMode::Writable, Some("build-main"), Priority::Normal, auto()), &id1).unwrap();
            let r2 = w.submit(&d2, SimWorld::git_spec_mode("acme/api", IsolationMode::Writable, Some("build-main"), Priority::Normal, auto()), &id2).unwrap();
            w.run_until(5_000, 50, |w| w.phase(r1) == Some(AttemptPhase::Running) || w.phase(r2) == Some(AttemptPhase::Running)).await.unwrap();
            let wait = if w.phase(r1) == Some(AttemptPhase::Running) { r2 } else { r1 };
            let (st, why, _) = w.api("GET", &format!("/api/v1/runs/{}/placement", wait.hex()), None).await;
            assert_eq!(st, StatusCode::OK);
            assert_eq!(why["code"], "workspace_locked", "live explanation names workspace_locked: {why}");
        }

        // 4. Killed at `dispatch.planned`: nothing reserved before restart; re-planned cleanly after restart.
        {
            let _g = with_settings(|s| s.interactive_reserve = 0);
            let mut w = SimWorld::new("t06-planned", seed + 3);
            w.add_worker("w1", 1, &["acme/api"], &[], &[]).await.unwrap();
            let d1 = w.open_docket("Planned A");
            let d2 = w.open_docket("Planned B");
            let (id1, id2) = (w.rng.req_id(), w.rng.req_id());
            let r1 = w.submit(&d1, SimWorld::git_spec("acme/api", Priority::Normal, auto()), &id1).unwrap();
            let r2 = w.submit(&d2, SimWorld::git_spec("acme/api", Priority::Normal, auto()), &id2).unwrap();
            let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _arm = crate::fault::arm_test_kill("dispatch.planned");
                dispatch::pass(&w.shared);
            }));
            assert!(killed.is_err(), "pass must abort at dispatch.planned");
            {
                let c = w.shared.lock();
                let attempts: i64 = c.store.conn().query_row("SELECT COUNT(*) FROM exec_attempts", [], |r| r.get(0)).unwrap();
                let outbox: i64 = c.store.conn().query_row("SELECT COUNT(*) FROM exec_outbox", [], |r| r.get(0)).unwrap();
                assert_eq!((attempts, outbox), (0, 0), "nothing reserved before restart");
            }
            assert!(w.workers[0].journal.read(|t| t.reservations()).unwrap().is_empty());
            w.restart();
            w.run_until(5_000, 50, |w| w.phase(r1) == Some(AttemptPhase::Running) || w.phase(r2) == Some(AttemptPhase::Running)).await.unwrap();
            let (win, wait) = if w.phase(r1) == Some(AttemptPhase::Running) { (r1, r2) } else { (r2, r1) };
            assert_eq!(w.attempts(win).len(), 1);
            assert!(w.attempts(wait).is_empty());
            let (_, why, _) = w.api("GET", &format!("/api/v1/runs/{}/placement", wait.hex()), None).await;
            assert_eq!(why["code"], "no_capacity");
        }

        // 5. Killed at `dispatch.committed`: Offer sits in outbox before restart; resent from outbox after restart.
        {
            let _g = with_settings(|s| s.interactive_reserve = 0);
            let mut w = SimWorld::new("t06-committed", seed + 4);
            w.add_worker("w1", 1, &["acme/api"], &[], &[]).await.unwrap();
            let d1 = w.open_docket("Committed A");
            let d2 = w.open_docket("Committed B");
            let (id1, id2) = (w.rng.req_id(), w.rng.req_id());
            let r1 = w.submit(&d1, SimWorld::git_spec("acme/api", Priority::Normal, auto()), &id1).unwrap();
            let r2 = w.submit(&d2, SimWorld::git_spec("acme/api", Priority::Normal, auto()), &id2).unwrap();
            let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _arm = crate::fault::arm_test_kill("dispatch.committed");
                dispatch::pass(&w.shared);
            }));
            assert!(killed.is_err(), "pass must abort at dispatch.committed");
            {
                let c = w.shared.lock();
                let attempts: i64 = c.store.conn().query_row("SELECT COUNT(*) FROM exec_attempts", [], |r| r.get(0)).unwrap();
                let pending_offers: i64 =
                    c.store.conn().query_row("SELECT COUNT(*) FROM exec_outbox WHERE state = 'pending' AND json_extract(body, '$.body.type') = 'offer'", [], |r| r.get(0)).unwrap();
                assert_eq!((attempts, pending_offers), (1, 1), "offer committed to outbox before restart");
            }
            assert!(w.workers[0].journal.read(|t| t.reservations()).unwrap().is_empty(), "worker has not received offer yet");
            w.restart();
            w.run_until(5_000, 50, |w| w.phase(r1) == Some(AttemptPhase::Running) || w.phase(r2) == Some(AttemptPhase::Running)).await.unwrap();
            let (win, wait) = if w.phase(r1) == Some(AttemptPhase::Running) { (r1, r2) } else { (r2, r1) };
            assert_eq!(w.attempts(win).len(), 1, "original committed offer was resent from outbox, not replaced");
            assert!(w.attempts(wait).is_empty());
            let (_, why, _) = w.api("GET", &format!("/api/v1/runs/{}/placement", wait.hex()), None).await;
            assert_eq!(why["code"], "no_capacity");
        }

        // 6. Offer expires at a real `worker::Worker` (`worker/commands.rs:offer`
        //    + `worker/commands.rs:638` `release_offer` -> `Declined { offer_expired }`,
        //    admitted as A3, requeued, then placed on attempt 2).
        {
            let _g = with_settings(|s| s.interactive_reserve = 0);
            let mut w = SimWorld::new("t06-expire", seed + 5);
            w.add_worker("w2", 2, &["acme/api"], &[], &[]).await.unwrap();
            let w2_id = w.workers[0].worker_id;
            // Temporarily drain w2 so attempt 1 lands on the real Worker.
            w.shared.lock().store.conn().execute("UPDATE exec_workers SET state = 'draining' WHERE worker_id = ?1", [w2_id.hex()]).unwrap();

            let real_dir = w.dir.0.join("t06-real-worker");
            let mut settings = crate::worker::Settings::new(std::path::PathBuf::from("/bin/wh"), w.dir.0.join("t06-real.sock"));
            settings.slots = 2;
            let real_w =
                crate::worker::Worker::open(&real_dir, settings, Arc::new(crate::worker::observe::Later::default()), crate::worker::rex::RexAdapter::open(Default::default()))
                    .unwrap();
            let inv_req: InviteRequest = serde_json::from_value(json!({
                "label": "real-w1",
                "grant": {
                    "roles": ["agent", "reviewer", "checker", "builder", "helper"],
                    "projects": ["*"],
                    "max_slots": 2,
                    "trust": "owner",
                }
            }))
            .unwrap();
            let inv = enroll::invite(&w.shared, inv_req).unwrap();
            let enrolled = enroll::enroll(
                &w.shared,
                &Enroll {
                    v: 1,
                    code: inv.code,
                    kind: EnrollKind::Host,
                    key: real_w.signer.keyid(),
                    pubkey: real_w.signer.key().pubkey_base64(),
                    label: "real-w1".into(),
                    capabilities: None,
                    prior: None,
                },
            )
            .unwrap();
            let real_link = SimLink::new(w.shared.clone(), w.control, enrolled.worker, enrolled.enrollment, real_w.signer.clone(), w.clock.clone());
            let real_caps = Capabilities {
                protocol: ProtocolRange { major: wire::PROTOCOL_MAJOR, minor_min: 0, minor_max: wire::PROTOCOL_MINOR },
                features: BTreeSet::new(),
                os: "macos".into(),
                arch: "aarch64".into(),
                agents: vec![AgentCap { app: AgentApp::ClaudeCode, version: Some("1.0".into()), hooks: true, models: vec![] }],
                tools: ["git".into(), "rust".into()].into(),
                runtimes: vec![RuntimeCap {
                    kind: RuntimeKind::Rex,
                    version: "1.0".into(),
                    instance: "rex-real-w1".into(),
                    boot: real_w.boot.hex(),
                    create_idempotency: CreateIdempotency::ServerLifetime,
                    coverage: true,
                    input: InputCaps { readiness: true, paste: true, keys: true, answers: vec![AgentApp::ClaudeCode] },
                }],
                workspace: WorkspaceCaps { folder: true, modes: [IsolationMode::Isolated].into(), bundles: false, local_clone: true, repos: ["acme/api".to_string()].into() },
                limits: Limits { slots: 2, disk_free_mb: 32 * 1024, max_bundle_mb: 256 },
                ephemeral: false,
            };
            let welcome = real_link
                .register(Register {
                    v: wire::PROTOCOL_MAJOR,
                    minor_min: 0,
                    minor_max: wire::PROTOCOL_MINOR,
                    control: w.control,
                    principal: Principal::Worker { worker: enrolled.worker, enrollment: enrolled.enrollment },
                    boot: real_w.boot,
                    capabilities: Some(real_caps),
                    pools: vec![],
                    inventory: Inventory {
                        revision: 1,
                        base: None,
                        runtimes: vec![RuntimeInventory {
                            instance: "rex-real-w1".into(),
                            boot: real_w.boot.hex(),
                            coverage: Coverage::Complete,
                            panes: vec![],
                            unmanaged: 0,
                            unmanaged_panes: vec![],
                        }],
                        reservations: vec![],
                        launches: vec![],
                        capacity: CapacityNow { slots_total: 2, slots_free: 2, unmanaged_agents: 0, disk_free_mb: 32 * 1024, draining: false },
                        subagents: vec![],
                    },
                    cursors: Cursors { commands_acked: 0, written: vec![] },
                    config_report: None,
                })
                .await
                .unwrap();
            let header = welcome.header.clone();

            let d = w.open_docket("Expire");
            let rid = w.rng.req_id();
            let run = w.submit(&d, SimWorld::git_spec("acme/api", Priority::Normal, auto()), &rid).unwrap();
            let _ = dispatch::pass(&w.shared);

            // Real worker receives Offer, applies it through worker/commands.rs:offer, and reports Reserved.
            let resp = real_link
                .exchange(ExchangeRequest {
                    header: header.clone(),
                    ack_commands: 0,
                    events: vec![],
                    inventory: None,
                    wait_ms: 0,
                    rpc_replies: vec![],
                    config_report: None,
                    capabilities: None,
                    provider_health: None,
                })
                .await
                .unwrap();
            assert_eq!(resp.commands.len(), 1, "real worker got Offer: {:?}", resp.commands);
            let offer_cmd = resp.commands[0].clone();
            let (offer_id, attempt_ref) = match &offer_cmd.body {
                Command::Offer(o) => (o.offer, o.attempt),
                other => panic!("expected Offer, got {other:?}"),
            };
            real_w.apply(w.control, &offer_cmd).await.unwrap();
            assert_eq!(real_w.read(|t| t.reservation(offer_id)).unwrap().unwrap().state, ReservationState::Held);
            let ev1 = real_w.journal(|j| j.unacked(w.control)).unwrap();
            let ack1 = real_w.journal(|j| j.commands_acked(w.control)).unwrap();
            let resp1 = real_link
                .exchange(ExchangeRequest {
                    header: header.clone(),
                    ack_commands: ack1,
                    events: ev1,
                    inventory: None,
                    wait_ms: 0,
                    rpc_replies: vec![],
                    config_report: None,
                    capabilities: None,
                    provider_health: None,
                })
                .await
                .unwrap();
            real_w.journal(|j| j.ack(w.control, &resp1.acks)).unwrap();
            assert_eq!(w.phase(run), Some(AttemptPhase::Reserved), "control plane admitted A2 Reserved from real worker");

            // Route a hand-made `ReleaseOffer` (`cmd_seq + 100`, not emitted by the
            // control plane) directly through the real worker's `commands.rs:638`
            // (`release_offer`) to exercise reservation release and signed
            // `Declined { reason: OfferExpired }` -> control-plane A3 admission.
            let rel_cmd = WireCommand {
                cmd_seq: offer_cmd.cmd_seq + 100,
                command: crate::execution::ids::CommandId(cs::new_id()),
                lane: Lane::Run,
                attempt: Some(attempt_ref),
                expected_revision: None,
                body: Command::ReleaseOffer(wire::ReleaseOffer { offer: offer_id, attempt: attempt_ref }),
            };
            real_w.apply(w.control, &rel_cmd).await.unwrap();
            assert_eq!(real_w.read(|t| t.reservation(offer_id)).unwrap().unwrap().state, ReservationState::Released);
            let ev2 = real_w.journal(|j| j.unacked(w.control)).unwrap();
            let ack2 = real_w.journal(|j| j.commands_acked(w.control)).unwrap();
            let resp2 = real_link
                .exchange(ExchangeRequest {
                    header,
                    ack_commands: ack2,
                    events: ev2,
                    inventory: None,
                    wait_ms: 0,
                    rpc_replies: vec![],
                    config_report: None,
                    capabilities: None,
                    provider_health: None,
                })
                .await
                .unwrap();
            real_w.journal(|j| j.ack(w.control, &resp2.acks)).unwrap();

            // Undrain w2 and drain real-w1 so requeued attempt 2 lands on w2 and runs.
            {
                let core = w.shared.lock();
                core.store.conn().execute("UPDATE exec_workers SET state = 'draining' WHERE worker_id = ?1", [enrolled.worker.hex()]).unwrap();
                core.store.conn().execute("UPDATE exec_workers SET state = 'active' WHERE worker_id = ?1", [w2_id.hex()]).unwrap();
            }
            w.run_until(5_000, 50, |w| w.phase(run) == Some(AttemptPhase::Running)).await.unwrap();
            let atts = w.attempts(run);
            assert_eq!(atts.len(), 2, "attempt 1 expired via real worker commands.rs:638 and requeued to attempt 2: {atts:?}");
            assert_eq!((atts[0].phase, atts[0].outcome, atts[0].end_reason), (AttemptPhase::Ended, Some(Outcome::NotStarted), Some(ReasonCode::OfferExpired)));
            assert_eq!(atts[1].phase, AttemptPhase::Running);
        }
        eprintln!("T06 (simulated, seed 0x{seed:08x}): slot/permit/lineage contention, dispatch.planned, dispatch.committed, and A3 offer_expired passed");
    }

    /// T07 (M3 part, simulated): rotation during live work keeps every
    /// attempt's phase and continues streams (new-key and old-key receipts);
    /// drained worker gets no offers and its unbound ones are withdrawn (A3w);
    /// revoked worker's go as A3 and A22.
    #[tokio::test]
    async fn t07_m3_rotation_drain_and_revoke() {
        let seed = 0x7070_0001u64;
        let _g = with_settings(|s| s.interactive_reserve = 0);
        let mut w = SimWorld::new("t07", seed);
        w.add_worker("w1", 4, &["acme/api"], &[], &[]).await.unwrap();
        w.add_worker("w2", 4, &["acme/api"], &[], &[]).await.unwrap();
        w.add_worker("w3", 4, &["acme/api"], &[], &[]).await.unwrap();

        // 1. Rotation during live work on w1.
        let (d1, d2) = (w.open_docket("Rot 1"), w.open_docket("Rot 2"));
        let w1_id = w.workers[0].worker_id;
        let (id1, id2) = (w.rng.req_id(), w.rng.req_id());
        let r1 = w.submit(&d1, SimWorld::git_spec("acme/api", Priority::Normal, pin(w1_id)), &id1).unwrap();
        let r2 = w.submit(&d2, SimWorld::git_spec("acme/api", Priority::Normal, pin(w1_id)), &id2).unwrap();
        w.run_until(5_000, 50, |w| w.phase(r1) == Some(AttemptPhase::Running) && w.phase(r2) == Some(AttemptPhase::Running)).await.unwrap();

        let (st, inv, _) = w.api("POST", "/api/v1/workers/invites", Some(json!({ "label": "w1", "kind": "host", "rotate": true }))).await;
        assert_eq!(st, StatusCode::CREATED, "rotation invite: {inv}");
        let code = inv["code"].as_str().unwrap().to_string();
        let (old_key, old_enrollment) = w.workers[0].rotate(&code).await.unwrap();
        assert_eq!(w.workers[0].enrollment, 2);
        // Both attempts kept Running phase and moved to enrollment 2.
        for r in [r1, r2] {
            let a = w.current_attempt(r).unwrap();
            assert_eq!(a.phase, AttemptPhase::Running, "attempt kept Running across rotation");
            assert_eq!(a.enrollment, Some(2));
        }
        // r1 ends with a NEW-key (enrollment 2) receipt; r2 ends with an OLD-key (enrollment 1) receipt.
        let a1 = AttemptRef { run: r1, n: 1 };
        let a2 = AttemptRef { run: r2, n: 1 };
        w.workers[0].end_attempt(a1, Outcome::Exited, ReasonCode::PaneClosed).unwrap();
        w.workers[0].end_attempt_with(a2, Outcome::Exited, ReasonCode::PaneClosed, &ReceiptSigner::new(old_key), old_enrollment).unwrap();
        w.run_until(3_000, 50, |w| w.phase(r1) == Some(AttemptPhase::Ended) && w.phase(r2) == Some(AttemptPhase::Ended)).await.unwrap();
        assert_eq!(w.current_attempt(r1).unwrap().outcome, Some(Outcome::Exited));
        assert_eq!(w.current_attempt(r2).unwrap().outcome, Some(Outcome::Exited));

        // 2. Drained worker: gets no new offers, its unbound ones are withdrawn (A3w) and placed elsewhere, live work continues.
        let d_live = w.open_docket("Drain live");
        let id_live = w.rng.req_id();
        let r_live = w.submit(&d_live, SimWorld::git_spec("acme/api", Priority::Normal, pin(w1_id)), &id_live).unwrap();
        w.run_until(5_000, 50, |w| w.phase(r_live) == Some(AttemptPhase::Running)).await.unwrap();

        // Place an unbound auto attempt on w1 by making w2 and w3 unreachable for one pass,
        // then make w1 unreachable before it binds so the offer stays unbound, then drain w1.
        w.workers[1].link.set_unreachable(true);
        w.workers[2].link.set_unreachable(true);
        w.clock.advance(31_000);
        // Keep w1 fresh on the clock.
        w.workers[0].exchange().await.unwrap();
        let _ = worker_api::sweep(&w.shared);
        let d_unb = w.open_docket("Drain unbound");
        let id_unb = w.rng.req_id();
        let r_unb = w.submit(&d_unb, SimWorld::git_spec("acme/api", Priority::Normal, auto()), &id_unb).unwrap();
        // Run just one pass so r_unb is Offered to w1 (still unbound!).
        let _ = dispatch::pass(&w.shared);
        let a_unb = w.current_attempt(r_unb).expect("offered to w1");
        assert_eq!(a_unb.worker_id, Some(w1_id));
        assert_eq!(a_unb.phase, AttemptPhase::Offered);

        // Bring w2 back and drain w1.
        w.workers[1].link.set_unreachable(false);
        w.workers[1].exchange().await.unwrap();
        let cmd_id = w.rng.req_id();
        let (st, v, _) = w
            .api(
                "POST",
                &format!("/api/v1/workers/{}/commands", w1_id.hex()),
                Some(json!({ "command_id": cmd_id, "action": "drain", "expected_enrollment": 2, "reason": "maintenance" })),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "drain w1: {v}");
        let d_new = w.open_docket("After drain");
        let id_new = w.rng.req_id();
        let r_new = w.submit(&d_new, SimWorld::git_spec("acme/api", Priority::Normal, auto()), &id_new).unwrap();
        w.run_until(5_000, 50, |w| w.phase(r_unb) == Some(AttemptPhase::Running) && w.phase(r_new) == Some(AttemptPhase::Running)).await.unwrap();
        let unb_atts = w.attempts(r_unb);
        assert_eq!(unb_atts.len(), 2, "unbound attempt withdrawn and placed again: {unb_atts:?}");
        assert_eq!((unb_atts[0].outcome, unb_atts[0].end_reason), (Some(Outcome::NotStarted), Some(ReasonCode::Withdrawn)));
        assert_eq!(unb_atts[1].worker_id, Some(w.workers[1].worker_id));
        assert_eq!(w.current_attempt(r_new).unwrap().worker_id, Some(w.workers[1].worker_id), "drained w1 got no new offer");
        assert_eq!(w.phase(r_live), Some(AttemptPhase::Running), "live attempt on drained w1 continues");

        // 3. Revoked worker (w3): unbound goes A3 (NotStarted / WorkerRevoked), live goes A22 (Unknown / WorkerRevoked).
        w.workers[2].link.set_unreachable(false);
        w.workers[2].register().await.unwrap();
        let w3_id = w.workers[2].worker_id;
        let (d_r, d_o) = (w.open_docket("Revoke run"), w.open_docket("Revoke offer"));
        let (id_r, id_o) = (w.rng.req_id(), w.rng.req_id());
        let r_run = w.submit(&d_r, SimWorld::git_spec("acme/api", Priority::Normal, pin(w3_id)), &id_r).unwrap();
        w.run_until(5_000, 50, |w| w.phase(r_run) == Some(AttemptPhase::Running)).await.unwrap();
        let r_off = w.submit(&d_o, SimWorld::git_spec("acme/api", Priority::Normal, pin(w3_id)), &id_o).unwrap();
        let _ = dispatch::pass(&w.shared);
        assert_eq!(w.phase(r_off), Some(AttemptPhase::Offered));

        let rev_cmd = w.rng.req_id();
        let (st, v, _) = w
            .api(
                "POST",
                &format!("/api/v1/workers/{}/commands", w3_id.hex()),
                Some(json!({ "command_id": rev_cmd, "action": "revoke", "expected_enrollment": 1, "reason": "compromised" })),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "revoke w3: {v}");
        let off_att = w.attempts(r_off)[0].clone();
        assert_eq!((off_att.phase, off_att.outcome, off_att.end_reason), (AttemptPhase::Ended, Some(Outcome::NotStarted), Some(ReasonCode::WorkerRevoked)));
        let run_att = w.current_attempt(r_run).unwrap();
        assert_eq!((run_att.phase, run_att.reason), (AttemptPhase::Unknown, Some(ReasonCode::WorkerRevoked)));
        eprintln!("T07 (simulated, seed 0x{seed:08x}): rotation during live work, drain + A3w withdrawal, and revoke A3/A22 passed");
    }

    /// T08 (M3 part, simulated): a cursor below the floor resnapshots
    /// and misses nothing; 1,000 queued runs give 429 with a wait; compaction
    /// during traffic loses no admitted event.
    #[tokio::test]
    async fn t08_m3_feed_resnapshot_admission_limit_and_compaction() {
        let seed = 0x7080_0001u64;
        let mut w = SimWorld::new("t08", seed);
        w.add_worker("w1", 8, &["acme/api"], &[], &[]).await.unwrap();
        w.add_worker("w2", 8, &["acme/api"], &[], &[]).await.unwrap();

        // 1. Cursor below floor -> 410 -> resnapshot -> misses nothing.
        let d0 = w.open_docket("Feed 0");
        let id0 = w.rng.req_id();
        let r0 = w.submit(&d0, SimWorld::git_spec("acme/api", Priority::Normal, auto()), &id0).unwrap();
        let (st, snap0, _) = w.api("GET", "/api/v1/snapshot", None).await;
        assert_eq!(st, StatusCode::OK);
        let old_cursor = snap0["cursor"].as_str().unwrap().to_string();

        // Advance past changes_keep (8 days) and add newer runs so compaction advances the floor past old_cursor.
        w.clock.advance(8 * 24 * 3600 * 1000);
        let mut tracked = vec![r0];
        for i in 1..=6 {
            let d = w.open_docket(&format!("Feed {i}"));
            let rid = w.rng.req_id();
            tracked.push(w.submit(&d, SimWorld::git_spec("acme/api", Priority::Normal, auto()), &rid).unwrap());
        }
        w.run_until(6_000, 100, |w| tracked.iter().all(|r| w.phase(*r) == Some(AttemptPhase::Running))).await.unwrap();
        {
            let c = w.shared.lock();
            let now = c.clock.wall();
            let dropped = compact::changes_batch(c.store.conn(), &now, 7 * 24 * 3600 * 1000, 3, 5_000).unwrap();
            assert!(dropped > 0, "compaction dropped old change rows");
        }
        let (st, gone, _) = w.api("GET", &format!("/api/v1/changes?cursor={old_cursor}"), None).await;
        assert_eq!(st, StatusCode::GONE, "cursor below floor must answer 410: {gone}");
        assert_eq!(gone["error"]["code"], "cursor_expired");

        // Resnapshot and follow changes across a new run: zero missing subjects.
        let mut seen_runs: BTreeMap<String, Value> = BTreeMap::new();
        let mut cursor = String::new();
        let mut page: Option<String> = None;
        loop {
            let uri = match &page {
                Some(p) => format!("/api/v1/snapshot?page={p}&limit=2"),
                None => "/api/v1/snapshot?limit=2".to_string(),
            };
            let (st, body, _) = w.api("GET", &uri, None).await;
            assert_eq!(st, StatusCode::OK, "resnapshot: {body}");
            if cursor.is_empty() {
                cursor = body["cursor"].as_str().unwrap().to_string();
            }
            for item in body["items"].as_array().unwrap() {
                if item["subject"]["kind"] == "run" {
                    seen_runs.insert(item["subject"]["run"].as_str().unwrap().to_string(), item["object"].clone());
                }
            }
            page = body["page"].as_str().map(str::to_string);
            if page.is_none() {
                break;
            }
        }
        for r in &tracked {
            assert!(seen_runs.contains_key(&r.hex()), "resnapshot contains run {}", r.hex());
        }
        let d_after = w.open_docket("After resnap");
        let id_after = w.rng.req_id();
        let r_after = w.submit(&d_after, SimWorld::git_spec("acme/api", Priority::Normal, auto()), &id_after).unwrap();
        let (st, ch, _) = w.api("GET", &format!("/api/v1/changes?cursor={cursor}"), None).await;
        assert_eq!(st, StatusCode::OK, "changes after resnapshot: {ch}");
        for item in ch["changes"].as_array().unwrap() {
            if item["subject"]["kind"] == "run" {
                seen_runs.insert(item["subject"]["run"].as_str().unwrap().to_string(), item["object"].clone());
            }
        }
        assert!(seen_runs.contains_key(&r_after.hex()), "client following after resnapshot saw new run");

        // 2. Compaction during live traffic loses no admitted event.
        // End the first wave of runs, age them past events_keep (7d) and events_drop (30d),
        // start wave 2 live traffic, snapshot every live stream's exec_events rows (and
        // admitted exec_changes rows), run compaction interleaved with live traffic, and
        // assert every single live event row (with non-empty body) and live change row survives.
        for r in tracked.iter().copied().chain(std::iter::once(r_after)) {
            if let Some(a) = w.current_attempt(r)
                && let Some(wi) = w.workers.iter().position(|wk| Some(wk.worker_id) == a.worker_id)
            {
                w.workers[wi].end_attempt(AttemptRef { run: r, n: a.n }, Outcome::Exited, ReasonCode::PaneClosed).unwrap();
            }
        }
        w.run_until(4_000, 50, |w| tracked.iter().all(|r| w.phase(*r) == Some(AttemptPhase::Ended))).await.unwrap();
        w.clock.advance(31 * 24 * 3600 * 1000);
        // Keep worker links fresh after the jump.
        for wi in 0..w.workers.len() {
            w.workers[wi].exchange().await.unwrap();
        }
        let mut wave2 = Vec::new();
        for i in 0..6 {
            let d = w.open_docket(&format!("Traffic live {i}"));
            let rid = w.rng.req_id();
            wave2.push(w.submit(&d, SimWorld::git_spec("acme/api", Priority::Normal, auto()), &rid).unwrap());
        }
        w.run_until(10_000, 50, |w| wave2.iter().all(|r| w.phase(*r) == Some(AttemptPhase::Running))).await.unwrap();

        // Snapshot every live stream's admitted exec_events rows and live run exec_changes rows before compaction.
        type EvRow = (String, String, i64, String, String);
        type ChRow = (i64, String, i64, String);
        let read_live_events = |c: &rusqlite::Connection, runs: &[RunId]| -> Vec<EvRow> {
            let streams: BTreeSet<String> = runs.iter().map(|r| format!("attempt:{}.1", r.hex())).collect();
            let mut st = c.prepare("SELECT principal, stream, seq, event_id, bytes FROM exec_events ORDER BY principal, stream, seq").unwrap();
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap().map(Result::unwrap).filter(|(_, s, ..)| streams.contains(s)).collect()
        };
        let read_live_changes = |c: &rusqlite::Connection, runs: &[RunId]| -> Vec<ChRow> {
            let subjects: BTreeSet<String> = runs.iter().map(|r| format!("run:{}", r.hex())).collect();
            let mut st = c.prepare("SELECT seq, subject, revision, op FROM exec_changes ORDER BY seq").unwrap();
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap().map(Result::unwrap).filter(|(_, subj, ..)| subjects.contains(subj)).collect()
        };

        let (live_events_before, live_changes_before) = {
            let c = w.shared.lock();
            (read_live_events(c.store.conn(), &wave2), read_live_changes(c.store.conn(), &wave2))
        };
        assert!(!live_events_before.is_empty(), "live wave2 streams must have admitted exec_events rows before compaction");
        assert!(live_events_before.iter().all(|(_, _, _, _, b)| !b.is_empty()), "live events carry full bytes before compaction");
        assert!(!live_changes_before.is_empty(), "live wave2 runs must have admitted exec_changes rows before compaction");

        // Interleave compaction with more live traffic (wave2b).
        let mut wave2b = Vec::new();
        for i in 0..6 {
            let d = w.open_docket(&format!("Traffic during {i}"));
            let rid = w.rng.req_id();
            wave2b.push(w.submit(&d, SimWorld::git_spec("acme/api", Priority::Normal, auto()), &rid).unwrap());
            w.step(100).await.unwrap();
            if i % 2 == 0 {
                let c = w.shared.lock();
                let now = c.clock.wall();
                let keep = compact::Keep { changes_ms: 7 * 24 * 3600 * 1000, events_keep_ms: 7 * 24 * 3600 * 1000, events_drop_ms: 30 * 24 * 3600 * 1000 };
                let _ = compact::events_batch(c.store.conn(), &now, &keep, 5_000).unwrap();
                let _ = compact::changes_batch(c.store.conn(), &now, keep.changes_ms, 50, 5_000).unwrap();
            }
        }
        // Assert every live event row (including full body) and live change row survived compaction intact!
        let (live_events_after, live_changes_after) = {
            let c = w.shared.lock();
            (read_live_events(c.store.conn(), &wave2), read_live_changes(c.store.conn(), &wave2))
        };
        assert_eq!(live_events_after, live_events_before, "compaction during live traffic must never drop or tombstone any live attempt's admitted exec_events");
        for row in &live_changes_before {
            assert!(live_changes_after.contains(row), "compaction dropped live run change row {row:?}");
        }

        let all_wave2: Vec<RunId> = wave2.iter().copied().chain(wave2b.iter().copied()).collect();
        w.run_until(10_000, 50, |w| all_wave2.iter().all(|r| w.phase(*r) == Some(AttemptPhase::Running))).await.unwrap();
        for &r in &all_wave2 {
            let a = w.current_attempt(r).unwrap();
            let wi = w.workers.iter().position(|wk| Some(wk.worker_id) == a.worker_id).unwrap();
            w.workers[wi].end_attempt(AttemptRef { run: r, n: a.n }, Outcome::Exited, ReasonCode::PaneClosed).unwrap();
        }
        w.run_until(5_000, 50, |w| all_wave2.iter().all(|r| w.phase(*r) == Some(AttemptPhase::Ended))).await.unwrap();
        for &r in &all_wave2 {
            assert_eq!(w.current_attempt(r).unwrap().outcome, Some(Outcome::Exited), "traffic run {} admitted cleanly during compaction", r.hex());
        }
        let floors_raised: i64 = w.shared.lock().store.conn().query_row("SELECT COUNT(*) FROM exec_cursors WHERE floor > 0", [], |r| r.get(0)).unwrap();
        assert!(floors_raised > 0, "compaction raised stream floors for old ended attempts while live traffic continued");

        // 3. 1,000 queued runs give HTTP 429 with retry_after_ms and retry-after header; replays still pass.
        {
            let _env_lock = crate::settings::ENV_LOCK.lock().await;
            let cfg_path = w.dir.0.join("t08-admission-settings.json");
            std::fs::write(&cfg_path, json!({ "execution": { "admission": { "submit_per_s": 0, "submit_burst": 0, "queued_max": 1000, "queued_per_project": 200 } } }).to_string())
                .unwrap();
            let _env = crate::settings::EnvGuard::set(&[("WH_SETTINGS", Some(&cfg_path))]);
            let mut wq = SimWorld::new("t08-1000", seed + 1);
            // No workers enrolled so all 1,000 runs stay queued.
            let d = wq.open_docket("Backlog");
            let mut first_rid = String::new();
            for i in 0..1000 {
                let rid = wq.rng.req_id();
                if i == 0 {
                    first_rid = rid.clone();
                }
                let repo = format!("acme/proj-{}", i % 10);
                wq.submit(&d, SimWorld::git_spec(&repo, Priority::Normal, auto()), &rid).unwrap();
            }
            let queued_count: i64 = wq.shared.lock().store.conn().query_row("SELECT COUNT(*) FROM exec_runs WHERE status = 'queued'", [], |r| r.get(0)).unwrap();
            assert_eq!(queued_count, 1000);
            let over_rid = wq.rng.req_id();
            let mut over_spec = SimWorld::git_spec("acme/proj-99", Priority::Normal, auto());
            over_spec.target = Target::Docket { docket: d.clone() };
            let over_body = json!({ "v": 1, "request_id": over_rid, "spec": over_spec });
            let (st, body, hdrs) = wq.api("POST", "/api/v1/runs", Some(over_body)).await;
            assert_eq!(st, StatusCode::TOO_MANY_REQUESTS, "1,001st queued run must answer 429: {body}");
            assert_eq!(body["error"]["code"], "admission_pressure");
            let wait_ms = body["error"]["retry_after_ms"].as_u64().expect("retry_after_ms");
            assert!(wait_ms >= 5_000, "wait_ms >= 5000: {wait_ms}");
            let ra: u64 = hdrs.get("retry-after").expect("retry-after header").to_str().unwrap().parse().unwrap();
            assert!(ra >= 5, "retry-after header >= 5s: {ra}");

            // Replaying an already-accepted request ID is never refused with 429.
            let mut replay_spec = SimWorld::git_spec("acme/proj-0", Priority::Normal, auto());
            replay_spec.target = Target::Docket { docket: d.clone() };
            let replay_body = json!({ "v": 1, "request_id": first_rid, "spec": replay_spec });
            let (st_r, body_r, _) = wq.api("POST", "/api/v1/runs", Some(replay_body)).await;
            assert_eq!(st_r, StatusCode::ACCEPTED, "replay bypasses 429: {body_r}");
        }
        eprintln!("T08 (simulated, seed 0x{seed:08x}): 410 resnapshot, compaction during traffic, and 1,000-queued 429 passed");
    }

    /// T22 (simulated): every clause:
    /// 1. 200 queued normal runs + late interactive run on 5×4 workers with account max 12;
    /// 2. Quota saturation queues work with free slots;
    /// 3. No run waits past its aging bound plus one pass under spare eligible capacity;
    /// 4. Pin to unreachable worker never blocks its flow;
    /// 5. Draining workers get nothing;
    /// 6. 50 cold reconnects at once get 429 with waits and all link within 30 s;
    /// 7. No Unknown attempt's slot is ever offered.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn t22_m3_fairness_aging_quota_pins_drain_reconnects_and_unknown() {
        let seed = 0x7220_0001u64;

        // Clauses 1 & 2: 200 queued normal runs + late interactive on 5×4 workers, account max 12.
        {
            let _g = with_settings(|s| {
                s.interactive_reserve = 1;
                s.accounts = vec![claude_account(12)];
            });
            let mut w = SimWorld::new("t22-fair", seed);
            for i in 0..5 {
                w.add_worker(&format!("w{i}"), 4, &["acme/noisy", "acme/urgent"], &[], &[]).await.unwrap();
            }
            let d_noisy = w.open_docket("Noisy 200");
            let mut noisy = Vec::with_capacity(200);
            for _ in 0..200 {
                let rid = w.rng.req_id();
                noisy.push(w.submit(&d_noisy, SimWorld::git_spec("acme/noisy", Priority::Normal, auto()), &rid).unwrap());
            }
            w.run_until(5_000, 50, |w| noisy.iter().filter(|r| w.phase(**r) == Some(AttemptPhase::Running)).count() == 12).await.unwrap();
            let live_slots: i64 = w.shared.lock().store.conn().query_row("SELECT COUNT(*) FROM exec_attempts WHERE phase = 'running'", [], |r| r.get(0)).unwrap();
            assert_eq!(live_slots, 12, "quota caps fleet at 12 despite 20 total slots (8 slots free)");
            let queued_noisy = noisy.iter().copied().find(|r| w.run_row(*r).status == RunStatus::Queued).unwrap();
            let (_, why, _) = w.api("GET", &format!("/api/v1/runs/{}/placement", queued_noisy.hex()), None).await;
            assert_eq!(why["code"], "permit_exhausted", "quota saturation queues work with free slots: {why}");

            // Free 1 permit (end 1 running attempt), then submit late interactive run from another project.
            let done_run = noisy.iter().copied().find(|r| w.phase(*r) == Some(AttemptPhase::Running)).unwrap();
            let done_att = w.current_attempt(done_run).unwrap();
            let wi = w.workers.iter().position(|wk| Some(wk.worker_id) == done_att.worker_id).unwrap();
            w.workers[wi].end_attempt(AttemptRef { run: done_run, n: done_att.n }, Outcome::Exited, ReasonCode::PaneClosed).unwrap();
            w.run_until(2_000, 50, |w| w.phase(done_run) == Some(AttemptPhase::Ended)).await.unwrap();
            // Now submit the late interactive run before the next pass (pause pass by submitting then running 1 pass).
            // First fill back to 11? Wait: run_until ran a pass when done_run ended, so 12th noisy might have placed;
            // free one more and submit interactive before stepping so it's in the very next pass!
            let done2 = noisy.iter().copied().find(|r| w.phase(*r) == Some(AttemptPhase::Running)).unwrap();
            let att2 = w.current_attempt(done2).unwrap();
            let wi2 = w.workers.iter().position(|wk| Some(wk.worker_id) == att2.worker_id).unwrap();
            w.workers[wi2].end_attempt(AttemptRef { run: done2, n: att2.n }, Outcome::Exited, ReasonCode::PaneClosed).unwrap();
            w.workers[wi2].exchange().await.unwrap();
            assert_eq!(w.phase(done2), Some(AttemptPhase::Ended));
            let d_urgent = w.open_docket("Urgent interactive");
            let id_u = w.rng.req_id();
            let r_urgent = w.submit(&d_urgent, SimWorld::git_spec("acme/urgent", Priority::Interactive, auto()), &id_u).unwrap();
            // Single pass: the late interactive run places immediately!
            let _ = dispatch::pass(&w.shared);
            assert!(w.current_attempt(r_urgent).is_some(), "late interactive run must place in the very next pass ahead of 188 queued normal runs");
        }

        // Clause 3: with spare eligible capacity, no run waits past its aging bound plus one pass.
        {
            let _g = with_settings(|s| {
                s.interactive_reserve = 1;
                s.normal_ages_ms = 600_000;
                s.background_ages_ms = 1_800_000;
            });
            let mut w = SimWorld::new("t22-aging", seed + 1);
            w.add_worker("w1", 2, &["acme/api"], &[], &[]).await.unwrap();
            let d = w.open_docket("Aging");
            let (id1, id2, id3) = (w.rng.req_id(), w.rng.req_id(), w.rng.req_id());
            let r_occ = w.submit(&d, SimWorld::git_spec("acme/api", Priority::Normal, auto()), &id1).unwrap();
            w.run_until(5_000, 50, |w| w.phase(r_occ) == Some(AttemptPhase::Running)).await.unwrap();
            let r_norm = w.submit(&d, SimWorld::git_spec("acme/api", Priority::Normal, auto()), &id2).unwrap();
            let r_bg = w.submit(&d, SimWorld::git_spec("acme/api", Priority::Background, auto()), &id3).unwrap();
            let _ = dispatch::pass(&w.shared);
            assert_eq!(w.run_row(r_norm).status, RunStatus::Queued, "held behind interactive reserve");
            assert_eq!(w.run_row(r_bg).status, RunStatus::Queued);
            // Advance exactly normal_ages_ms (10 min): r_norm places on the next pass.
            w.clock.advance(600_000);
            w.workers[0].exchange().await.unwrap();
            let _ = dispatch::pass(&w.shared);
            assert!(w.current_attempt(r_norm).is_some(), "normal run placed at its aging bound + 1 pass");
            // Complete r_norm, advance to background_ages_ms + normal_ages_ms (40 min total): r_bg places.
            w.run_until(5_000, 50, |w| w.phase(r_norm) == Some(AttemptPhase::Running)).await.unwrap();
            w.workers[0].end_attempt(AttemptRef { run: r_norm, n: 1 }, Outcome::Exited, ReasonCode::PaneClosed).unwrap();
            w.run_until(2_000, 50, |w| w.phase(r_norm) == Some(AttemptPhase::Ended)).await.unwrap();
            w.clock.advance(1_800_000);
            w.workers[0].exchange().await.unwrap();
            let _ = dispatch::pass(&w.shared);
            assert!(w.current_attempt(r_bg).is_some(), "background run placed at its aging bound + 1 pass");
        }

        // Clauses 4 & 5: pin to unreachable worker never blocks its flow; draining workers get nothing.
        {
            let _g = with_settings(|s| s.interactive_reserve = 0);
            let mut w = SimWorld::new("t22-pin-drain", seed + 2);
            w.add_worker("w0", 4, &["acme/flow"], &[], &[]).await.unwrap();
            w.add_worker("w1", 4, &["acme/flow"], &[], &[]).await.unwrap();
            w.add_worker("w2", 4, &["acme/flow"], &[], &[]).await.unwrap();
            let (w0, w1, w2) = (w.workers[0].worker_id, w.workers[1].worker_id, w.workers[2].worker_id);
            // Make w0 unreachable and drain w1.
            w.workers[0].link.set_unreachable(true);
            w.clock.advance(31_000);
            w.workers[1].exchange().await.unwrap();
            w.workers[2].exchange().await.unwrap();
            let _ = worker_api::sweep(&w.shared);
            let drain_cmd = w.rng.req_id();
            let (st, _, _) = w
                .api(
                    "POST",
                    &format!("/api/v1/workers/{}/commands", w1.hex()),
                    Some(json!({ "command_id": drain_cmd, "action": "drain", "expected_enrollment": 1, "reason": "t22" })),
                )
                .await;
            assert_eq!(st, StatusCode::OK);
            let d = w.open_docket("Pin flow");
            let (id_p, id_a) = (w.rng.req_id(), w.rng.req_id());
            let r_pin = w.submit(&d, SimWorld::git_spec("acme/flow", Priority::Normal, pin(w0)), &id_p).unwrap();
            let r_auto = w.submit(&d, SimWorld::git_spec("acme/flow", Priority::Normal, auto()), &id_a).unwrap();
            let mut extra = Vec::new();
            for _ in 0..3 {
                let rid = w.rng.req_id();
                extra.push(w.submit(&d, SimWorld::git_spec("acme/flow", Priority::Normal, auto()), &rid).unwrap());
            }
            w.run_until(5_000, 50, |w| w.phase(r_auto) == Some(AttemptPhase::Running) && extra.iter().all(|r| w.phase(*r) == Some(AttemptPhase::Running))).await.unwrap();
            assert_eq!(w.run_row(r_pin).status, RunStatus::Queued, "pinned run waits for unreachable w0");
            let (_, why, _) = w.api("GET", &format!("/api/v1/runs/{}/placement", r_pin.hex()), None).await;
            assert_eq!(why["code"], "pinned_worker_offline");
            for r in std::iter::once(r_auto).chain(extra) {
                assert_eq!(w.current_attempt(r).unwrap().worker_id, Some(w2), "only healthy active w2 gets offers (never draining w1 or offline w0)");
            }
        }

        // Clause 6: 50 cold reconnects at once get 429 with waits and all link within 30 s.
        {
            let mut w = SimWorld::new("t22-50-reconnect", seed + 3);
            let mut links = Vec::with_capacity(50);
            let mut regs = Vec::with_capacity(50);
            for i in 0..50 {
                let idx = w.add_worker(&format!("cold-{i:02}"), 4, &["acme/api"], &[], &[]).await.unwrap();
                links.push(w.workers[idx].link.clone());
                regs.push(w.workers[idx].build_register().unwrap());
            }
            // Restart the control plane so all 50 workers perform a cold reconnect simultaneously.
            w.restart();
            let start = std::time::Instant::now();
            let mut tasks = Vec::with_capacity(50);
            for (i, (link, reg)) in links.into_iter().zip(regs.into_iter()).enumerate() {
                tasks.push(tokio::spawn(async move {
                    let mut saw_429 = 0usize;
                    let mut wait_seen = 0u64;
                    loop {
                        match link.register(reg.clone()).await {
                            Ok(_welcome) => return (i, saw_429, wait_seen),
                            Err(e) => {
                                let http = e.downcast_ref::<SimHttpError>().unwrap_or_else(|| panic!("cold-{i}: {e:#}"));
                                assert_eq!(http.status, 429, "cold-{i}: unexpected {http}");
                                let wait = http.retry_after_ms.expect("429 carries retry_after_ms");
                                assert!(wait >= 500, "retry_after_ms >= 500: {wait}");
                                saw_429 += 1;
                                wait_seen = wait_seen.max(wait);
                                tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
                            }
                        }
                    }
                }));
            }
            let mut total_429s = 0usize;
            for t in tasks {
                let (_, c, _) = t.await.unwrap();
                total_429s += c;
            }
            let elapsed = start.elapsed();
            assert!(total_429s > 0, "50 simultaneous cold reconnects must trigger 429 admission waits");
            assert!(elapsed < std::time::Duration::from_secs(30), "all 50 linked within 30 s: {elapsed:?}");
            let linked = w.workers.iter().filter(|wk| w.shared.lock().workers.registered(wk.worker_id)).count();
            assert_eq!(linked, 50);
            eprintln!("T22 clause 6 (simulated, seed 0x{:08x}): 50 cold reconnects saw {total_429s} 429s and all 50 linked in {} ms", seed + 3, elapsed.as_millis());
        }

        // Clause 7: no Unknown attempt's slot is ever offered.
        // Drive r1 to Unknown through the real A9 edge (worker emits EventBody::CreateUncertain
        // -> exchange -> admit::apply), then have active w1 report its slot FREE (slots_free = 1,
        // Partial coverage). The control plane must still charge the Unknown attempt's slot and
        // never offer r2.
        {
            let _g = with_settings(|s| s.interactive_reserve = 0);
            let mut w = SimWorld::new("t22-unknown", seed + 4);
            w.add_worker("w1", 1, &["acme/api"], &[], &[]).await.unwrap();
            let w1_id = w.workers[0].worker_id;
            w.workers[0].create_uncertain_next = true;
            let (d1, d2) = (w.open_docket("Unknown 1"), w.open_docket("Unknown 2"));
            let (id1, id2) = (w.rng.req_id(), w.rng.req_id());
            let r1 = w.submit(&d1, SimWorld::git_spec("acme/api", Priority::Normal, pin(w1_id)), &id1).unwrap();
            w.run_until(5_000, 50, |w| w.phase(r1) == Some(AttemptPhase::Unknown)).await.unwrap();

            // Have active w1 report its 1 slot FREE (slots_free = 1) with Partial coverage.
            w.workers[0].partial_free_report = true;
            w.workers[0].register().await.unwrap();
            assert_eq!(w.phase(r1), Some(AttemptPhase::Unknown), "partial coverage keeps r1 Unknown");
            let cap = crate::control::views::LinkSource::capacity(&w.shared.lock().workers, w1_id).unwrap();
            assert_eq!(cap.slots_free, 1, "worker explicitly reports its slot free");

            let r2 = w.submit(&d2, SimWorld::git_spec("acme/api", Priority::Normal, pin(w1_id)), &id2).unwrap();
            let _ = dispatch::pass(&w.shared);
            assert!(w.attempts(r2).is_empty(), "Unknown attempt's slot must never be offered even when worker reports slots_free=1");
            let (_, why, _) = w.api("GET", &format!("/api/v1/runs/{}/placement", r2.hex()), None).await;
            assert_eq!(why["code"], "no_capacity", "slot still charged to Unknown attempt: {why}");
        }

        eprintln!("T22 (simulated, seed 0x{seed:08x}): all 7 clauses passed");
    }

    /// P02 (simulated): 5, 10, and 50 workers (4 slots each), 100 ready
    /// roles across 10 projects, 3 concurrent client tasks submitting through
    /// the loopback HTTP API, sufficient permits. Reports p95 durable acceptance
    /// (< 250 ms), p95 eligible dispatch to reservation (< 1 s), and separately
    /// queue wait, preparation, spawn, and first output (all simulated).
    #[tokio::test]
    async fn p02_simulated_placement_5_10_and_50_workers() {
        let _env_lock = crate::settings::ENV_LOCK.lock().await;
        let cfg_dir = SimDir(std::env::temp_dir().join(format!("wh-sim-p02-cfg-{}", random_id().short())));
        std::fs::create_dir_all(&cfg_dir.0).unwrap();
        let cfg_path = cfg_dir.0.join("settings.json");
        std::fs::write(
            &cfg_path,
            serde_json::to_string_pretty(&json!({
                "runtime": "rex",
                "execution": {
                    "slots": 4,
                    "accounts": { "claude_code": { "max_concurrent": 256 } },
                    "admission": { "submit_per_s": 1000, "submit_burst": 128, "queued_max": 1000, "queued_per_project": 200 }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let _env = crate::settings::EnvGuard::set(&[("WH_SETTINGS", Some(cfg_path.as_path()))]);

        let repos: Vec<String> = (0..10).map(|i| format!("acme/p{i}")).collect();
        let repo_refs: Vec<&str> = repos.iter().map(String::as_str).collect();
        let head = "3".repeat(40);

        for (n_workers, seed) in [(5usize, 0x9020_0005u64), (10, 0x9020_0010), (50, 0x9020_0050)] {
            let mut w = SimWorld::new(&format!("p02-{n_workers}"), seed);
            for i in 0..n_workers {
                let idx = w.add_worker(&format!("w{i:02}"), 4, &repo_refs, &[], &[]).await.unwrap();
                w.workers[idx].auto_end_after_output = true;
            }
            let dockets: Vec<String> = (0..10).map(|i| w.open_docket(&format!("P02 project {i}"))).collect();

            // Bind real loopback HTTP API for the 3 submitting client tasks.
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let app = crate::server::router(w.shared.clone());
            let server = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });

            let base_url = format!("http://{addr}");
            let mut per_client: [Vec<(usize, String, String, String)>; 3] = [Vec::new(), Vec::new(), Vec::new()];
            for i in 0..100usize {
                let proj = i % 10;
                let req_id = w.rng.req_id();
                per_client[i % 3].push((i, req_id, dockets[proj].clone(), repos[proj].clone()));
            }

            // Run dispatcher passes concurrently while the 3 HTTP clients
            // submit all 100 runs so POST /api/v1/runs acceptance is measured
            // under real hub-lock contention.
            let submitting = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let bg_passes = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let pass_task = {
                let bg_shared = w.shared.clone();
                let bg_sub = submitting.clone();
                let bg_cnt = bg_passes.clone();
                tokio::spawn(async move {
                    while bg_sub.load(std::sync::atomic::Ordering::Relaxed) {
                        let _ = dispatch::pass(&bg_shared);
                        bg_cnt.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                    }
                })
            };

            let clock_for_clients = w.clock.clone();
            let mut client_tasks = Vec::with_capacity(3);
            for jobs in per_client {
                let url = format!("{base_url}/api/v1/runs");
                let origin = base_url.clone();
                let head = head.clone();
                let clk = clock_for_clients.clone();
                client_tasks.push(tokio::spawn(async move {
                    let client = reqwest::Client::new();
                    let mut out = Vec::with_capacity(jobs.len());
                    for (idx, req_id, docket, repo) in jobs {
                        let body = json!({
                            "v": 1,
                            "request_id": req_id,
                            "spec": {
                                "v": 1,
                                "target": { "kind": "docket", "docket": docket },
                                "role": { "kind": "agent" },
                                "agent": { "app": "claude" },
                                "workspace": { "kind": "git", "repo": repo, "head": head, "mode": "isolated" },
                                "placement": { "mode": "auto" },
                                "priority": "normal",
                                "prompt": { "text": format!("P02 role {idx}") }
                            }
                        });
                        let t0 = std::time::Instant::now();
                        let res = client.post(&url).header("x-wheelhouse", "1").header("origin", &origin).json(&body).send().await.unwrap();
                        let status = res.status();
                        let v: Value = res.json().await.unwrap();
                        let accept_wall_ms = t0.elapsed().as_millis() as u64;
                        assert_eq!(status, reqwest::StatusCode::ACCEPTED, "run {idx} submit failed ({status}): {v}");
                        let run_id = RunId::parse(v["run"]["run"].as_str().unwrap_or_else(|| panic!("no run.run in {v}"))).unwrap();
                        out.push((run_id, accept_wall_ms, clk.mono_ms()));
                    }
                    out
                }));
            }

            let mut accepted: BTreeMap<RunId, (u64, u64)> = BTreeMap::new();
            for task in client_tasks {
                for (run_id, wall_ms, sim_ms) in task.await.unwrap() {
                    accepted.insert(run_id, (wall_ms, sim_ms));
                }
            }
            submitting.store(false, std::sync::atomic::Ordering::Relaxed);
            let _ = pass_task.await;
            let concurrent_passes = bg_passes.load(std::sync::atomic::Ordering::Relaxed);
            assert!(concurrent_passes > 0, "P02 ({n_workers} workers): dispatcher must contend with submit");
            server.abort();
            assert_eq!(accepted.len(), 100);

            // Mark a run eligible at the first pass where scheduler::explain,
            // computed from control-plane facts, says it could place (stage past
            // Eligibility, with capacity and permits: code == None and a chosen
            // eligible candidate). Also count fast-path vs pass placements.
            let fast_path_count = {
                let core = w.shared.lock();
                accepted.keys().filter(|r| core.runs.fast_path_runs.contains(r)).count()
            };
            let pass_placed_count = accepted.len() - fast_path_count;

            let mut eligible_sim: BTreeMap<RunId, u64> = BTreeMap::new();
            let mut eligible_wall: BTreeMap<RunId, std::time::Instant> = BTreeMap::new();
            let mut reserve_wall_ms: BTreeMap<RunId, u64> = BTreeMap::new();
            let mut explain_missed = 0usize;

            // Runs already offered during submit (fast path or concurrent pass)
            // were eligible at submit time.
            let start_wall = std::time::Instant::now();
            for &run_id in accepted.keys() {
                if !w.attempts(run_id).is_empty() {
                    eligible_sim.insert(run_id, accepted[&run_id].1);
                    eligible_wall.insert(run_id, start_wall);
                }
            }

            // Step the simulated world in 10 ms simulated ticks until all 100 runs finish.
            let mut elapsed_sim = 0u64;
            let max_sim = 90_000u64;
            loop {
                let done = accepted.keys().filter(|r| w.run_row(**r).status == RunStatus::Ended).count();
                if done == 100 {
                    break;
                }
                assert!(elapsed_sim < max_sim, "P02 ({n_workers} workers): only {done}/100 finished in {max_sim} ms");

                let now_sim = w.clock.mono_ms();
                let now_wall = std::time::Instant::now();

                // Evaluate the planner + scheduler::explain from control-plane
                // facts before the pass runs, marking newly placeable runs at `now_sim`.
                let (f, snap, demand) = {
                    let core = w.shared.lock();
                    let f = dispatch::facts(&core);
                    let (snap, demand) = dispatch::snapshot_on(core.store.conn(), &f, &dispatch::Settings::now()).unwrap();
                    (f, snap, demand)
                };
                if !demand.is_empty() {
                    let plan = crate::scheduler::plan(&snap, &demand, &f.fair);
                    for o in &plan.offers {
                        if accepted.contains_key(&o.run) && !eligible_sim.contains_key(&o.run) {
                            let ex = crate::scheduler::explain(&snap, &demand, &f.fair, o.run);
                            let could_place = !matches!(ex.stage, crate::execution::placement::Stage::Eligibility | crate::execution::placement::Stage::Held)
                                && ex.code.is_none()
                                && ex.candidates.iter().any(|c| c.eligible && c.chosen);
                            if could_place {
                                eligible_sim.insert(o.run, now_sim);
                                eligible_wall.insert(o.run, now_wall);
                            }
                        }
                    }
                }

                let pass_t0 = std::time::Instant::now();
                w.step(10).await.unwrap();
                elapsed_sim += 10;

                for &run_id in accepted.keys() {
                    if !w.attempts(run_id).is_empty() && !eligible_sim.contains_key(&run_id) {
                        explain_missed += 1;
                        eligible_sim.insert(run_id, now_sim);
                        eligible_wall.insert(run_id, pass_t0);
                    }
                    if !reserve_wall_ms.contains_key(&run_id)
                        && let Some(a) = w.current_attempt(run_id)
                        && a.phase != AttemptPhase::Offered
                    {
                        let t0 = eligible_wall.get(&run_id).copied().unwrap_or(pass_t0);
                        reserve_wall_ms.insert(run_id, t0.elapsed().as_millis() as u64);
                    }
                }
            }
            assert_eq!(explain_missed, 0, "P02 ({n_workers} workers): every pass-placed run must be flagged by scheduler::explain");

            // Aggregate per-run traces from all workers.
            let mut traces: BTreeMap<RunId, AttemptTrace> = BTreeMap::new();
            for wk in &w.workers {
                for (att, tr) in &wk.traces {
                    traces.insert(att.run, tr.clone());
                }
            }
            assert_eq!(traces.len(), 100, "all 100 runs traced");

            let mut accept_samples = Vec::with_capacity(100);
            let mut elig_to_res_sim = Vec::with_capacity(100);
            let mut elig_to_res_wall = Vec::with_capacity(100);
            let mut submit_to_res_sim = Vec::with_capacity(100);
            let mut prepare = Vec::with_capacity(100);
            let mut spawn = Vec::with_capacity(100);
            let mut first_output = Vec::with_capacity(100);

            for (run_id, (accept_wall_ms, acc_sim)) in &accepted {
                let tr = &traces[run_id];
                let elig = eligible_sim[run_id];
                let res = tr.reserved_ms.expect("reserved_ms");
                let prep = tr.prepared_ms.expect("prepared_ms");
                let start = tr.started_ms.expect("started_ms");
                let out = tr.first_output_ms.expect("first_output_ms");
                accept_samples.push(*accept_wall_ms);
                elig_to_res_sim.push(res.saturating_sub(elig));
                elig_to_res_wall.push(*reserve_wall_ms.get(run_id).unwrap_or(&0));
                submit_to_res_sim.push(res.saturating_sub(*acc_sim));
                prepare.push(prep.saturating_sub(res));
                spawn.push(start.saturating_sub(prep));
                first_output.push(out.saturating_sub(start));
            }

            let p95_accept = percentile_ms(&accept_samples, 0.95);
            let p50_accept = percentile_ms(&accept_samples, 0.50);
            let max_accept = *accept_samples.iter().max().unwrap();
            let p50_elig_sim = percentile_ms(&elig_to_res_sim, 0.50);
            let p95_elig_sim = percentile_ms(&elig_to_res_sim, 0.95);
            let max_elig_sim = *elig_to_res_sim.iter().max().unwrap();
            let p95_elig_wall = percentile_ms(&elig_to_res_wall, 0.95);
            let p50_sub_res = percentile_ms(&submit_to_res_sim, 0.50);
            let p95_sub_res = percentile_ms(&submit_to_res_sim, 0.95);
            let p50_prep = percentile_ms(&prepare, 0.50);
            let p95_prep = percentile_ms(&prepare, 0.95);
            let p50_spawn = percentile_ms(&spawn, 0.50);
            let p95_spawn = percentile_ms(&spawn, 0.95);
            let p50_out = percentile_ms(&first_output, 0.50);
            let p95_out = percentile_ms(&first_output, 0.95);

            eprintln!(
                "P02 (simulated, workers={n_workers}, slots={}, seed=0x{seed:08x}, fast_path={fast_path_count}, pass={pass_placed_count}, submit_passes={concurrent_passes}): \
                 accept(contended) p50={p50_accept}ms p95={p95_accept}ms max={max_accept}ms | \
                 elig->reserved p50_sim={p50_elig_sim}ms p95_sim={p95_elig_sim}ms max_sim={max_elig_sim}ms p95_wall={p95_elig_wall}ms | \
                 submit->reserved p50_sim={p50_sub_res}ms p95_sim={p95_sub_res}ms | \
                 scripted-world(prepare p50={p50_prep}ms p95={p95_prep}ms, spawn p50={p50_spawn}ms p95={p95_spawn}ms, first_output p50={p50_out}ms p95={p95_out}ms)",
                n_workers * 4,
            );

            assert!(p95_accept < 250, "P02 ({n_workers} workers) p95 durable acceptance {p95_accept} ms >= 250 ms");
            assert!(p95_elig_sim < 1000, "P02 ({n_workers} workers) p95 eligible->reserved (sim) {p95_elig_sim} ms >= 1000 ms");
            // The target is asserted in simulated time just above; wall time
            // is reported, and only a hang fails.
            assert!(p95_elig_wall < HANG_MS, "P02 ({n_workers} workers) p95 eligible->reserved (wall) hung: {p95_elig_wall} ms");
        }
    }

    /// Per-trial stats for P03's pre-sweep mid-hold `auto` placement.
    struct MidHoldStats {
        dead_hits: usize,
        healthy_hits: usize,
        p95_healthy_ms: u64,
        min_dead_ms: u64,
        p50_dead_ms: u64,
        max_dead_ms: u64,
        max_hop_ms: u64,
        mid_hold_dark_wakes: usize,
    }

    /// Model real sleeping laptops in P03: all 50 workers enter
    /// a real `wait_ms = 10_000` held exchange on `server::router`; the first
    /// 10 workers go dark *mid-hold* (their open exchange wakes when an Offer
    /// arrives and writes into the dead connection; the worker drops the reply
    /// and never sends another request). Submits 40 `auto` runs in order and
    /// verifies an unacknowledged offer's withdrawal recovers every dark-worker
    /// offer within `offer_unacked_after` plus 2 passes (10.5 s per dark hop)
    /// with zero repeat offers to any withdrawn worker.
    async fn run_p03_midhold_pre_sweep(w: &mut SimWorld, label: &str) -> MidHoldStats {
        let n_workers = w.workers.len();
        assert_eq!(n_workers, 50);
        let dead: BTreeSet<WorkerId> = w.workers[0..10].iter().map(|wk| wk.worker_id).collect();
        let links = w.shared.lock().workers.clone();

        // Park all 50 workers inside real held exchanges (`wait_ms = 10_000`).
        let seq_before: Vec<u64> = w.workers.iter().map(|wk| links.exchange_seq(wk.worker_id)).collect();
        let mut held: Vec<Option<tokio::task::JoinHandle<Result<ExchangeResponse>>>> = Vec::with_capacity(n_workers);
        for wk in &w.workers {
            held.push(Some(wk.spawn_held_exchange(10_000).unwrap()));
        }
        let wait_t0 = std::time::Instant::now();
        while w.workers.iter().enumerate().any(|(i, wk)| links.exchange_seq(wk.worker_id) <= seq_before[i]) {
            assert!(wait_t0.elapsed() < std::time::Duration::from_secs(5), "P03 ({label}): held exchanges did not arrive");
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }

        // Advance 1 s into the hold (well below stale_after = 30 s) and submit 40 `auto` runs.
        w.clock.advance(1_000);
        let d_pre = w.open_docket(&format!("P03 {label} auto pre-sweep"));
        let pre_t0_sim = w.clock.mono_ms();
        let mut pre_auto = Vec::with_capacity(40);
        for _ in 0..40 {
            let rid = w.rng.req_id();
            pre_auto.push(w.submit(&d_pre, SimWorld::git_spec("acme/api", Priority::Normal, auto()), &rid).unwrap());
        }

        let mut first_dead: BTreeSet<RunId> = BTreeSet::new();
        let mut reserved_sim: BTreeMap<RunId, u64> = BTreeMap::new();
        let mut attempt_offered_sim: BTreeMap<AttemptRef, u64> = BTreeMap::new();
        let mut attempt_hop_ms: Vec<u64> = Vec::new();
        let mut withdrawn_workers: BTreeSet<WorkerId> = BTreeSet::new();
        let mut seen_attempts: BTreeSet<AttemptRef> = BTreeSet::new();
        let mut mid_hold_dark_wakes = 0usize;
        let mut total_dead_attempts = 0usize;
        let mut repeat_silent_offers = 0usize;
        let mut sim_elapsed = 0u64;

        while reserved_sim.len() < 40 && sim_elapsed < 60_000 {
            let step = if sim_elapsed < 100 { 10 } else { 250 };
            let _ = dispatch::pass(&w.shared);
            let now_after_pass = w.clock.mono_ms();

            // Record newly created attempts and newly withdrawn dark-worker attempts.
            for &r in &pre_auto {
                for a in w.attempts(r) {
                    let me = a.attempt_ref();
                    if seen_attempts.insert(me) {
                        attempt_offered_sim.insert(me, now_after_pass);
                        if let Some(wid) = a.worker_id
                            && dead.contains(&wid)
                        {
                            total_dead_attempts += 1;
                            if withdrawn_workers.contains(&wid) {
                                repeat_silent_offers += 1;
                            }
                            if a.n == 1 {
                                first_dead.insert(r);
                            }
                        }
                    }
                    if a.phase == AttemptPhase::Ended
                        && a.end_reason == Some(ReasonCode::Withdrawn)
                        && let Some(wid) = a.worker_id
                        && dead.contains(&wid)
                        && let Some(off_t) = attempt_offered_sim.remove(&me)
                    {
                        attempt_hop_ms.push(now_after_pass.saturating_sub(off_t));
                        withdrawn_workers.insert(wid);
                    }
                }
            }

            // Find every worker with a pending Offer row whose open held exchange was just woken.
            let pending_offer_workers: BTreeSet<WorkerId> = {
                let core = w.shared.lock();
                let mut st = core.store.conn().prepare("SELECT DISTINCT principal FROM exec_outbox WHERE state = 'pending' AND body LIKE '%\"type\":\"offer\"%'").unwrap();
                st.query_map([], |row| row.get::<_, String>(0))
                    .unwrap()
                    .filter_map(Result::ok)
                    .filter_map(|p| p.strip_prefix("worker:").and_then(|hex| WorkerId::parse(hex).ok()))
                    .collect()
            };

            for i in 0..n_workers {
                let wid = w.workers[i].worker_id;
                let woken = pending_offer_workers.contains(&wid) && held[i].is_some();
                let ready = woken || held[i].as_ref().is_some_and(tokio::task::JoinHandle::is_finished);
                if !ready {
                    continue;
                }
                let handle = held[i].take().unwrap();
                let resp = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
                    .await
                    .unwrap_or_else(|_| panic!("P03 ({label}): held exchange for worker {i} did not wake"))
                    .unwrap()
                    .unwrap();
                if i < 10 {
                    // Dark laptop mid-hold: hub wrote the reply into the dead connection,
                    // worker never reads/acks it and never sends another request.
                    if !resp.commands.is_empty() {
                        mid_hold_dark_wakes += 1;
                    }
                } else {
                    // Healthy worker: applies Offer, journals Reserved, and immediately sends
                    // its next exchange to ack the Offer and deliver Reserved, then parks again.
                    w.workers[i].apply_exchange_response(&resp).unwrap();
                    w.workers[i].exchange().await.unwrap();
                    let sb = links.exchange_seq(wid);
                    held[i] = Some(w.workers[i].spawn_held_exchange(10_000).unwrap());
                    let wt = std::time::Instant::now();
                    while links.exchange_seq(wid) <= sb {
                        assert!(wt.elapsed() < std::time::Duration::from_secs(5));
                        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    }
                }
            }

            // Advance simulated time, cycle 10 s long-poll heartbeats for idle healthy
            // workers on FakeClock (matching real wait_ms = 10_000 polls), and tick.
            w.clock.advance(step);
            sim_elapsed += step;
            for i in 10..n_workers {
                let wid = w.workers[i].worker_id;
                if links.since(wid) >= std::time::Duration::from_secs(10) {
                    if let Some(h) = held[i].take() {
                        h.abort();
                    }
                    w.workers[i].exchange().await.unwrap();
                    let sb = links.exchange_seq(wid);
                    held[i] = Some(w.workers[i].spawn_held_exchange(10_000).unwrap());
                    let wt = std::time::Instant::now();
                    while links.exchange_seq(wid) <= sb {
                        assert!(wt.elapsed() < std::time::Duration::from_secs(5));
                        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    }
                }
                let _ = w.workers[i].tick();
            }
            let now_sim = w.clock.mono_ms();
            for &r in &pre_auto {
                if !reserved_sim.contains_key(&r)
                    && let Some(a) = w.current_attempt(r)
                    && matches!(a.phase, AttemptPhase::Reserved | AttemptPhase::Preparing | AttemptPhase::Running)
                {
                    reserved_sim.insert(r, now_sim.saturating_sub(pre_t0_sim));
                }
            }
        }

        // Clean up any remaining open held exchanges and refresh healthy workers' links.
        for h in held.into_iter().flatten() {
            h.abort();
        }
        for wk in &mut w.workers[10..n_workers] {
            wk.exchange().await.unwrap();
        }
        // Mark the 10 dark workers unreachable for subsequent P03 phases.
        for wk in &w.workers[0..10] {
            wk.link.set_unreachable(true);
        }

        assert_eq!(reserved_sim.len(), 40, "P03 ({label}): all 40 pre-sweep auto runs must reserve (got {})", reserved_sim.len());
        assert_eq!(repeat_silent_offers, 0, "P03 ({label}): a withdrawn dark worker must never receive another offer");
        assert!(mid_hold_dark_wakes > 0, "P03 ({label}): expected at least 1 mid-hold dark worker wake");
        assert_eq!(
            mid_hold_dark_wakes, total_dead_attempts,
            "P03 ({label}): every dark-worker offer ({total_dead_attempts}) must have woken a held exchange ({mid_hold_dark_wakes})"
        );

        let mut healthy_pre_ms = Vec::new();
        let mut dead_pre_ms = Vec::new();
        for &r in &pre_auto {
            let dt = reserved_sim[&r];
            if first_dead.contains(&r) {
                dead_pre_ms.push(dt);
                let dark_hops = w.attempts(r).iter().filter(|a| a.worker_id.is_some_and(|wid| dead.contains(&wid))).count() as u64;
                let hop_bound = dark_hops * 10_500 + 250;
                assert!(
                    dt <= hop_bound,
                    "P03 ({label}): run {} took {dt} ms across {dark_hops} dark hop(s), exceeding bound {hop_bound} ms (offer_unacked_after + 2 passes per hop)",
                    r.hex()
                );
            } else {
                healthy_pre_ms.push(dt);
            }
        }

        let p95_healthy_ms = percentile_ms(&healthy_pre_ms, 0.95);
        let min_dead_ms = dead_pre_ms.iter().copied().min().unwrap_or(0);
        let p50_dead_ms = percentile_ms(&dead_pre_ms, 0.50);
        let max_dead_ms = dead_pre_ms.iter().copied().max().unwrap_or(0);
        let max_hop_ms = attempt_hop_ms.iter().copied().max().unwrap_or(0);
        assert!(p95_healthy_ms < 1_000, "P03 ({label}): pre-sweep healthy auto p95 {p95_healthy_ms} ms >= 1000 ms");
        assert!(max_hop_ms <= 10_500, "P03 ({label}): every dark-worker withdrawal must stay within offer_unacked_after + 2 passes (10500 ms), got {max_hop_ms} ms");
        assert!(min_dead_ms <= 10_500, "P03 ({label}): single-hop dead-worker recovery {min_dead_ms} ms > offer_unacked_after + 2 passes (10500 ms)");

        MidHoldStats { dead_hits: dead_pre_ms.len(), healthy_hits: healthy_pre_ms.len(), p95_healthy_ms, min_dead_ms, p50_dead_ms, max_dead_ms, max_hop_ms, mid_hold_dark_wakes }
    }

    /// P03 (simulated): 50 workers register at once, then 10 go dark
    /// mid-hold during real `wait_ms = 10_000` long polls. Reports p95
    /// healthy inventory within 5 s of a register slot opening, mid-hold
    /// offer withdrawal across 5 seeded runs, pinned and post-sweep auto
    /// placements within 1 s, slow inventory inside the register gate,
    /// and clock offsets of ±4 min (accepted) and ±6 min (refused, then fixed).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn p03_simulated_fifty_workers_reconnect_and_skew() {
        let seed = 0x9030_0001u64;

        // Part 1 & Part 2: standard burst (seed) and slow inventory burst (seed + 1).
        for (label, run_seed, slow_max_ms) in [("normal", seed, 0u64), ("slow-inventory", seed + 1, 1_500u64)] {
            let mut w = SimWorld::new(&format!("p03-{label}"), run_seed);
            let mut links = Vec::with_capacity(50);
            let mut regs = Vec::with_capacity(50);
            for i in 0..50usize {
                let idx = w.add_worker(&format!("p03-{i:02}"), 4, &["acme/api"], &[], &[]).await.unwrap();
                if slow_max_ms > 0 {
                    w.workers[idx].slow_inventory_ms = w.rng.range(100, slow_max_ms);
                }
                links.push((w.workers[idx].worker_id, w.workers[idx].link.clone()));
                regs.push(w.workers[idx].build_register().unwrap());
            }
            // Restart so all 50 workers perform a cold register simultaneously.
            w.restart();
            // Hold the register permit inside register_route for each worker's seeded
            // slow_inventory_ms (100-1500 ms), instead of sleeping before calling register.
            if slow_max_ms > 0 {
                let wl = w.shared.lock().workers.clone();
                let mut f = wl.faults();
                for wk in &w.workers {
                    f.register_delays.insert(wk.worker_id, std::time::Duration::from_millis(wk.slow_inventory_ms));
                }
            }

            let burst_start = std::time::Instant::now();
            let mut tasks = Vec::with_capacity(50);
            for ((wid, link), reg) in links.into_iter().zip(regs.into_iter()) {
                let sh = w.shared.clone();
                tasks.push(tokio::spawn(async move {
                    let mut saw_429 = 0usize;
                    loop {
                        let attempt_t0 = std::time::Instant::now();
                        match link.register(reg.clone()).await {
                            Ok(welcome) => {
                                let slot_to_healthy_ms = attempt_t0.elapsed().as_millis() as u64;
                                let total_ms = burst_start.elapsed().as_millis() as u64;
                                assert!(sh.lock().workers.healthy_at(wid).is_some(), "healthy_at recorded on Register");
                                return (wid, welcome, saw_429, slot_to_healthy_ms, total_ms);
                            }
                            Err(e) => {
                                let http = e.downcast_ref::<SimHttpError>().unwrap_or_else(|| panic!("p03 {label}: {e:#}"));
                                assert_eq!(http.status, 429, "p03 {label}: unexpected {http}");
                                let wait = http.retry_after_ms.expect("429 retry_after_ms");
                                saw_429 += 1;
                                tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
                            }
                        }
                    }
                }));
            }

            let mut slot_to_healthy = Vec::with_capacity(50);
            let mut total_to_healthy = Vec::with_capacity(50);
            let mut total_429s = 0usize;
            for (i, t) in tasks.into_iter().enumerate() {
                let (_, welcome, n429, slot_ms, tot_ms) = t.await.unwrap();
                w.workers[i].apply_welcome(&welcome).unwrap();
                slot_to_healthy.push(slot_ms);
                total_to_healthy.push(tot_ms);
                total_429s += n429;
            }
            let p95_slot_ms = percentile_ms(&slot_to_healthy, 0.95);
            let p95_total_ms = percentile_ms(&total_to_healthy, 0.95);
            assert!(total_429s > 0, "P03 ({label}) 50 concurrent registers must hit the 8-permit gate");
            assert!(p95_slot_ms < 5_000, "P03 ({label}) p95 slot->healthy {p95_slot_ms} ms >= 5000 ms");
            if slow_max_ms == 0 {
                assert!(p95_total_ms < 5_000, "P03 ({label}) p95 total->healthy {p95_total_ms} ms >= 5000 ms");
            } else {
                // Slow inventory holds each permit 100-1500 ms so p95 slot->healthy must reflect real read latency (>= 1000 ms).
                assert!(p95_slot_ms >= 1_000, "P03 ({label}) slow inventory p95 slot->healthy should reflect 100-1500 ms hold, got {p95_slot_ms} ms");
            }

            let dead: BTreeSet<WorkerId> = w.workers[0..10].iter().map(|wk| wk.worker_id).collect();

            // 40 `auto` runs submitted while 10 workers go dark mid long-poll (before 30 s staleness).
            let st = run_p03_midhold_pre_sweep(&mut w, label).await;

            // Pinned case: 40 runs pinned to the 40 healthy workers while the 10 are gone (< 1 s).
            let d = w.open_docket(&format!("P03 {label} healthy 40"));
            let place_t0 = std::time::Instant::now();
            let mut healthy_runs = Vec::with_capacity(40);
            for wk in &w.workers[10..50] {
                let wid = wk.worker_id;
                let rid = w.rng.req_id();
                healthy_runs.push(w.submit(&d, SimWorld::git_spec("acme/api", Priority::Normal, pin(wid)), &rid).unwrap());
            }
            w.step(10).await.unwrap();
            w.step(10).await.unwrap();
            let healthy_place_wall_ms = place_t0.elapsed().as_millis() as u64;
            for r in &healthy_runs {
                let a = w.current_attempt(*r).expect("placed on healthy worker");
                assert!(matches!(a.phase, AttemptPhase::Reserved | AttemptPhase::Preparing | AttemptPhase::Running), "P03 ({label}) healthy run not reserved: {:?}", a.phase);
            }
            // Placed within two 10 ms passes of simulated time (the phases
            // above), so within P03's 1 s. Wall time is the machine's load
            // under a parallel `cargo test`: reported, and only a hang fails.
            assert!(healthy_place_wall_ms < HANG_MS, "P03 ({label}) 40 healthy pinned placements hung: {healthy_place_wall_ms} ms");

            // After stale_after (30 s) sweep, auto placement routes only to the 40 healthy workers within 1 s.
            w.clock.advance(31_000);
            for wk in &mut w.workers[10..50] {
                wk.exchange().await.unwrap();
            }
            let swept = worker_api::sweep(&w.shared).unwrap();
            assert_eq!(swept.len(), 10, "exact 10 unreachable workers swept");
            let auto_t0 = std::time::Instant::now();
            let mut auto_runs = Vec::with_capacity(40);
            for _ in 0..40 {
                let rid = w.rng.req_id();
                auto_runs.push(w.submit(&d, SimWorld::git_spec("acme/api", Priority::Normal, auto()), &rid).unwrap());
            }
            w.step(10).await.unwrap();
            w.step(10).await.unwrap();
            let auto_place_wall_ms = auto_t0.elapsed().as_millis() as u64;
            for r in &auto_runs {
                let a = w.current_attempt(*r).expect("auto run placed on healthy worker");
                assert!(!dead.contains(&a.worker_id.unwrap()), "unreachable worker must never receive an offer");
                assert!(matches!(a.phase, AttemptPhase::Reserved | AttemptPhase::Preparing | AttemptPhase::Running));
            }
            // As above: two simulated passes; wall time only guards a hang.
            assert!(auto_place_wall_ms < HANG_MS, "P03 ({label}) 40 post-sweep auto placements hung: {auto_place_wall_ms} ms");

            eprintln!(
                "P03 {label} (simulated, seed=0x{run_seed:08x}): 50 registers ({total_429s} 429s) \
                 p95_slot_to_healthy={p95_slot_ms}ms p95_total_to_healthy={p95_total_ms}ms | \
                 pre-sweep auto (mid-hold): {}/40 hit dead workers ({} mid-hold wakes, healthy {} p95={}ms sim, dead {} min={}ms p50={}ms max={}ms max_hop={}ms sim via withdrawal) | \
                 40 healthy pinned in {healthy_place_wall_ms}ms wall, 40 post-sweep auto in {auto_place_wall_ms}ms wall",
                st.dead_hits, st.mid_hold_dark_wakes, st.healthy_hits, st.p95_healthy_ms, st.dead_hits, st.min_dead_ms, st.p50_dead_ms, st.max_dead_ms, st.max_hop_ms,
            );
        }

        // Part 2b: 5-run reproducibility sweep of mid-hold pre-sweep auto
        // (because WorkerId/RunId use production OS randomness for tie-breaking).
        {
            let mut sweep_stats = Vec::with_capacity(5);
            for k in 0..5u64 {
                let s = 0x9030_0101u64 + k;
                let mut w = SimWorld::new(&format!("p03-midhold-{k}"), s);
                for i in 0..50usize {
                    w.add_worker(&format!("p03-{i:02}"), 4, &["acme/api"], &[], &[]).await.unwrap();
                }
                let st = run_p03_midhold_pre_sweep(&mut w, &format!("sweep-{k}")).await;
                sweep_stats.push(st);
            }
            let min_hits = sweep_stats.iter().map(|s| s.dead_hits).min().unwrap();
            let max_hits = sweep_stats.iter().map(|s| s.dead_hits).max().unwrap();
            let max_healthy_p95 = sweep_stats.iter().map(|s| s.p95_healthy_ms).max().unwrap();
            let min_p50 = sweep_stats.iter().map(|s| s.p50_dead_ms).min().unwrap();
            let max_p50 = sweep_stats.iter().map(|s| s.p50_dead_ms).max().unwrap();
            let min_max = sweep_stats.iter().map(|s| s.max_dead_ms).min().unwrap();
            let max_max = sweep_stats.iter().map(|s| s.max_dead_ms).max().unwrap();
            let max_hop = sweep_stats.iter().map(|s| s.max_hop_ms).max().unwrap();
            eprintln!(
                "P03 mid-hold 5-run range (simulated, seeds=0x90300101..0x90300105): \
                 dead_hits={min_hits}..{max_hits}/40 | healthy_p95<={max_healthy_p95}ms sim | \
                 per_hop_max={max_hop}ms (bound 10500ms) | dead_p50={min_p50}..{max_p50}ms sim | dead_max={min_max}..{max_max}ms sim"
            );
        }

        // Part 3: clock offsets of ±4 min (accepted) and ±6 min (refused with skew, then fixed).
        {
            let skew_seed = seed + 2;
            let mut w = SimWorld::new("p03-skew", skew_seed);
            let w_plus4 = w.add_worker("skew-plus4", 2, &["acme/api"], &[], &[]).await.unwrap();
            let w_minus4 = w.add_worker("skew-minus4", 2, &["acme/api"], &[], &[]).await.unwrap();
            let w_plus6 = w.add_worker("skew-plus6", 2, &["acme/api"], &[], &[]).await.unwrap();
            let w_minus6 = w.add_worker("skew-minus6", 2, &["acme/api"], &[], &[]).await.unwrap();
            w.restart();

            // ±4 min = ±240_000 ms (within WINDOW_MS = 300_000 ms): accepted.
            w.workers[w_plus4].link.set_offset_ms(4 * 60 * 1000);
            w.workers[w_minus4].link.set_offset_ms(-4 * 60 * 1000);
            w.workers[w_plus4].register().await.expect("+4 min skew must be accepted");
            w.workers[w_minus4].register().await.expect("-4 min skew must be accepted");
            assert!(w.shared.lock().workers.registered(w.workers[w_plus4].worker_id));
            assert!(w.shared.lock().workers.registered(w.workers[w_minus4].worker_id));

            // ±6 min = ±360_000 ms (outside WINDOW_MS = 300_000 ms): refused 401 with skew, then accepted once fixed.
            w.workers[w_plus6].link.set_offset_ms(6 * 60 * 1000);
            w.workers[w_minus6].link.set_offset_ms(-6 * 60 * 1000);
            let err_p6 = w.workers[w_plus6].register().await.unwrap_err();
            let http_p6 = err_p6.downcast_ref::<SimHttpError>().expect("HTTP 401 on +6 min skew");
            assert_eq!(http_p6.status, 401);
            assert!(http_p6.body.contains("ahead") && http_p6.body.contains("5 minutes"), "+6 min skew message: {}", http_p6.body);
            assert_eq!(http_p6.retry_after_ms, Some(60_000));

            let err_m6 = w.workers[w_minus6].register().await.unwrap_err();
            let http_m6 = err_m6.downcast_ref::<SimHttpError>().expect("HTTP 401 on -6 min skew");
            assert_eq!(http_m6.status, 401);
            assert!(http_m6.body.contains("behind") && http_m6.body.contains("5 minutes"), "-6 min skew message: {}", http_m6.body);
            assert_eq!(http_m6.retry_after_ms, Some(60_000));

            // Fix both clocks and confirm both register and accept work.
            w.workers[w_plus6].link.set_offset_ms(0);
            w.workers[w_minus6].link.set_offset_ms(0);
            w.workers[w_plus6].register().await.expect("fixed +6 min worker registers");
            w.workers[w_minus6].register().await.expect("fixed -6 min worker registers");
            let d = w.open_docket("P03 post-skew");
            let id_fix = w.rng.req_id();
            let wid_fix = w.workers[w_plus6].worker_id;
            let r_fix = w.submit(&d, SimWorld::git_spec("acme/api", Priority::Normal, pin(wid_fix)), &id_fix).unwrap();
            w.run_until(5_000, 50, |w| w.phase(r_fix) == Some(AttemptPhase::Running)).await.unwrap();
            assert_eq!(w.current_attempt(r_fix).unwrap().worker_id, Some(wid_fix));

            eprintln!("P03 clock-skew (simulated, seed=0x{skew_seed:08x}): ±4 min accepted; ±6 min refused 401 with skew then accepted after fix");
        }
    }
}
