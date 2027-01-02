//! In-process simulated provider and sandbox workers for `control::sim`: a
//! stand-in for a real provider such as Yard.
//!
//! `SimProvider` enrolls as a real provider principal (`kind: "provider"`),
//! registers `PoolOffer`s with `x-wh-provider`, and runs simulated sandboxes
//! inside it. Each sandbox authenticates against the control plane's real HTTP
//! router with a `whsbx1.` bearer credential the provider minted, fetches its
//! `CodeSource::Bundle` blob, drives Prepare -> Bind -> Activate -> Deliver ->
//! Ended (with a DSSE receipt signed by its `receipt_key`), suspends on idle,
//! and wakes on `Wake {sandbox}` with a new boot ID.
//!
//! ## Builder API (for the P05 soak and the provider tests)
//!
//! ```ignore
//! let prov_idx = SimProviderBuilder::new("yard", "rex-claude")
//!     .max(Some(8))
//!     .queue_delay_ms(5_000)
//!     .idle_suspend_ms(Some(60_000))
//!     .build(&mut world)
//!     .await?;
//! ```

#![allow(dead_code)]

use anyhow::{Context, Result, anyhow};
use axum::http::StatusCode;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use tower::ServiceExt;

use crate::clock::{Clock, FakeClock};
use crate::control::enroll::{self, Enroll, EnrollKind, GrantInput, InviteRequest, SandboxClaim};
use crate::control::sim::{Rng, SimWorld};
use crate::control::worker_api::sign_provider_request;
use crate::execution::binding::{Binding, BindingState};
use crate::execution::codes::{Outcome, ReasonCode};
use crate::execution::ids::{AttemptRef, BindingId, BootId, ControlId, CorrelationId, Digest, EnrollmentGen, EventId, OfferId, ProviderId, WorkerId};
use crate::execution::input::DeliveryDisposition;
use crate::execution::journal::{CreateOutcome, JournalLaunch, JournalReservation, ReservationState, WrapperRegistration};
use crate::execution::receipt::{Receipt, ReceiptClass};
use crate::execution::spec::{AgentApp, IsolationMode, RoleKind};
use crate::execution::wire::{
    self, CapacityNow, Command, Coverage, Cursors, EventBody, ExchangeRequest, ExchangeResponse, Header, Inventory, Lane, PaneSeen, PoolOffer, Principal, PromptSeen, Register,
    RuntimeInventory, Stream, Welcome, WireCommand, WireEvent, WorkspaceDisposition,
};
use crate::execution::worker::{Affinity, AgentCap, Capabilities, CreateIdempotency, InputCaps, Limits, ProtocolRange, RuntimeCap, RuntimeKind, WorkspaceCaps};
use crate::execution::workspace::CodeSource;
use crate::hub::Shared;
use crate::record::keys::Key;
use crate::worker::journal::random_id;
use crate::worker::signer::ReceiptSigner;

/// Default TTL minted for simulated sandbox credentials (8 minutes, inside the 600 s a control plane accepts).
pub const SIM_CRED_TTL_S: i64 = 480;

/// Builder for a [`SimProvider`] attached to a [`SimWorld`].
#[derive(Clone, Debug)]
pub struct SimProviderBuilder {
    label: String,
    template: String,
    max: Option<u32>,
    projects: BTreeSet<String>,
    roles: BTreeSet<RoleKind>,
    labels: BTreeSet<String>,
    queue_delay_ms: u64,
    sandbox_register_delay_ms: u64,
    idle_suspend_ms: Option<u64>,
    activation_feature: String,
}

impl SimProviderBuilder {
    /// Start a builder for provider `label` offering pool `<label>:<template>`.
    pub fn new(label: impl Into<String>, template: impl Into<String>) -> Self {
        SimProviderBuilder {
            label: label.into(),
            template: template.into(),
            max: Some(4),
            projects: ["*".to_string()].into(),
            roles: [RoleKind::Agent, RoleKind::Reviewer, RoleKind::Checker, RoleKind::Builder, RoleKind::Helper].into(),
            labels: BTreeSet::new(),
            queue_delay_ms: 0,
            sandbox_register_delay_ms: 0,
            idle_suspend_ms: None,
            activation_feature: "activation.delivery_gate".into(),
        }
    }

    /// Pool capacity cap (`PoolOffer.max`).
    pub fn max(mut self, max: Option<u32>) -> Self {
        self.max = max;
        self
    }

    /// Projects allowed in the provider's grant.
    pub fn projects(mut self, projects: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.projects = projects.into_iter().map(Into::into).collect();
        self
    }

    /// Roles allowed in the provider's grant.
    pub fn roles(mut self, roles: impl IntoIterator<Item = RoleKind>) -> Self {
        self.roles = roles.into_iter().collect();
        self
    }

    /// Labels carried in the provider's grant.
    pub fn labels(mut self, labels: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.labels = labels.into_iter().map(Into::into).collect();
        self
    }

    /// Simulated queueing delay before `CapacityReserved`: when > 0, the
    /// provider emits `CapacityQueued {position: Some(1)}` immediately and
    /// emits `CapacityReserved` after `ms` on the world's `FakeClock`.
    pub fn queue_delay_ms(mut self, ms: u64) -> Self {
        self.queue_delay_ms = ms;
        self
    }

    /// Simulated delay between `CapacityReserved` and the sandbox's first `Register`
    /// (so tests exercise the window between A2 and the sandbox's register).
    pub fn sandbox_register_delay_ms(mut self, ms: u64) -> Self {
        self.sandbox_register_delay_ms = ms;
        self
    }

    /// Automatic idle-suspend timer for running sandboxes on the `FakeClock`.
    pub fn idle_suspend_ms(mut self, ms: Option<u64>) -> Self {
        self.idle_suspend_ms = ms;
        self
    }

    /// Activation feature advertised by the pool's sandboxes (default `activation.delivery_gate`).
    pub fn activation_feature(mut self, feature: impl Into<String>) -> Self {
        self.activation_feature = feature.into();
        self
    }

    /// Invite, enroll (`kind: "provider"`), register, and attach to `world`.
    pub async fn build(self, world: &mut SimWorld) -> Result<usize> {
        let pool_name = format!("{}:{}", self.label, self.template);
        let grant = GrantInput {
            projects: self.projects.clone(),
            roles: self.roles.clone(),
            pools: [pool_name.clone()].into(),
            max_slots: Some(0),
            trust: Some(crate::execution::worker::TrustClass::Sandbox),
            labels: self.labels.clone(),
            ..Default::default()
        };
        let inv = enroll::invite(&world.shared, InviteRequest { label: self.label.clone(), kind: EnrollKind::Provider, rotate: false, grant: Some(grant), ttl_s: None })
            .map_err(|e| anyhow!("provider invite {}: {:?}", self.label, e))?;
        let key = Key::from_seed("provider", &world.rng.seed32())?;
        let enroll_body = serde_json::to_vec(&Enroll {
            v: 1,
            code: inv.code,
            kind: EnrollKind::Provider,
            key: key.keyid(),
            pubkey: key.pubkey_base64(),
            label: self.label.clone(),
            capabilities: None,
            prior: None,
        })?;
        let (status, bytes) = post_raw(world.shared.clone(), "/worker/v1/enroll", Vec::new(), enroll_body).await?;
        if status != StatusCode::OK {
            return Err(anyhow!("provider enroll {} failed ({status}): {}", self.label, String::from_utf8_lossy(&bytes)));
        }
        let enrolled: enroll::Enrolled = serde_json::from_slice(&bytes)?;
        let provider_id = ProviderId(enrolled.worker.0);
        let pool_caps = sandbox_capabilities(&self.label, &self.activation_feature);
        let offer =
            PoolOffer { pool: pool_name, template: self.template, capabilities: pool_caps, affinity: Affinity::Docket, max: self.max, egress_profile: None, isolation: None };
        let seed = world.rng.next_u64();
        let mut p = SimProvider {
            label: self.label,
            provider_id,
            enrollment: enrolled.enrollment,
            control: world.control,
            boot: BootId(random_id()),
            key,
            header: None,
            shared: world.shared.clone(),
            clock: world.clock.clone(),
            rng: Rng::new(seed),
            pools: vec![offer],
            cmd_acked: 0,
            seen_cmd_seqs: BTreeSet::new(),
            principal_seq: 0,
            pending_events: Vec::new(),
            queue_delay_ms: self.queue_delay_ms,
            sandbox_register_delay_ms: self.sandbox_register_delay_ms,
            stop_renewing_queued: false,
            hold_activation: false,
            idle_suspend_ms: self.idle_suspend_ms,
            unreachable: false,
            queued_offers: Vec::new(),
            sandboxes: BTreeMap::new(),
            boot_keys: BTreeMap::new(),
            refused_names: BTreeSet::new(),
            releases: Vec::new(),
            released_offers: Vec::new(),
            revoked: false,
            activation_feature: self.activation_feature,
            sign_offset_ms: 0,
        };
        p.register().await?;
        let idx = world.providers.len();
        world.providers.push(p);
        Ok(idx)
    }
}

/// Standard capabilities advertised by a simulated sandbox pool and its sandboxes.
pub fn sandbox_capabilities(instance_prefix: &str, activation_feature: &str) -> Capabilities {
    Capabilities {
        protocol: ProtocolRange { major: wire::PROTOCOL_MAJOR, minor_min: 0, minor_max: wire::PROTOCOL_MINOR },
        features: [
            activation_feature.to_string(),
            "inputs.v1".into(),
            "results.v1".into(),
            "checkpoints.v1".into(),
            "refresh.v1".into(),
            "checks.v1".into(),
            "lineages.v1".into(),
            "finish.v1".into(),
        ]
        .into(),
        os: "linux".into(),
        arch: "aarch64".into(),
        runtimes: vec![RuntimeCap {
            kind: RuntimeKind::Rex,
            version: "1.0.1".into(),
            instance: format!("sbx-{instance_prefix}"),
            boot: "boot-1".into(),
            create_idempotency: CreateIdempotency::ServerLifetime,
            coverage: true,
            input: InputCaps { readiness: true, paste: true, keys: true, answers: vec![AgentApp::ClaudeCode, AgentApp::Codex] },
        }],
        agents: vec![
            AgentCap { app: AgentApp::ClaudeCode, version: Some("2.0.0".into()), models: vec![], hooks: true },
            AgentCap { app: AgentApp::Codex, version: Some("0.1.0".into()), models: vec![], hooks: true },
        ],
        tools: ["git".into(), "rust".into()].into(),
        workspace: WorkspaceCaps {
            folder: false,
            modes: [IsolationMode::Isolated, IsolationMode::Writable, IsolationMode::Blind].into(),
            local_clone: false,
            bundles: true,
            repos: BTreeSet::new(),
        },
        limits: Limits { slots: 1, disk_free_mb: 32_768, max_bundle_mb: 256 },
        ephemeral: true,
    }
}

#[derive(Clone, Debug)]
struct QueuedOffer {
    offer: OfferId,
    attempt: AttemptRef,
    pool: String,
    affinity_key: String,
    ready_at_ms: u64,
    last_queued_ms: Option<u64>,
}

#[derive(Clone, Debug)]
struct SandboxAttempt {
    attempt: AttemptRef,
    offer: OfferId,
    binding: Option<BindingId>,
    generation: u32,
    correlation: Option<CorrelationId>,
    block: Option<String>,
    label: String,
    started: bool,
    waiting_on_prompt: bool,
    last_activity_ms: u64,
    source_was_bundle: bool,
    fetched_bundle: bool,
}

/// One simulated sandbox worker running inside a [`SimProvider`].
pub struct SimSandbox {
    pub sandbox: String,
    pub worker_id: WorkerId,
    pub boot: BootId,
    pub receipt_signer: ReceiptSigner,
    pub suspended: bool,
    pub volume_wiped: bool,
    pub gone: bool,
    pub header: Option<Header>,
    pub enrollment: EnrollmentGen,
    pub cmd_acked: u64,
    seen_cmd_seqs: BTreeSet<u64>,
    register_after_ms: u64,
    pub inv_rev: u64,
    pub seen_commands: BTreeSet<crate::execution::ids::CommandId>,
    pub delivered_texts: Vec<String>,
    pub last_status: Option<StatusCode>,
    pub source_bundles_seen: Vec<CodeSource>,
    attempt_seqs: BTreeMap<AttemptRef, u64>,
    principal_seq: u64,
    pending_events: Vec<WireEvent>,
    attempts: BTreeMap<AttemptRef, SandboxAttempt>,
    next_block: u64,
    cred_ttl_override_s: Option<i64>,
}

impl SimSandbox {
    fn new(provider: ProviderId, sandbox: String, seed: [u8; 32]) -> Result<Self> {
        let worker_id = enroll::sandbox_worker(provider, &sandbox);
        let key = Key::from_seed("sandbox-receipt", &seed)?;
        Ok(SimSandbox {
            sandbox,
            worker_id,
            boot: BootId(random_id()),
            receipt_signer: ReceiptSigner::new(key),
            suspended: false,
            volume_wiped: false,
            gone: false,
            header: None,
            enrollment: 0,
            cmd_acked: 0,
            seen_cmd_seqs: BTreeSet::new(),
            register_after_ms: 0,
            inv_rev: 0,
            seen_commands: BTreeSet::new(),
            delivered_texts: Vec::new(),
            last_status: None,
            source_bundles_seen: Vec::new(),
            attempt_seqs: BTreeMap::new(),
            principal_seq: 0,
            pending_events: Vec::new(),
            attempts: BTreeMap::new(),
            next_block: 1,
            cred_ttl_override_s: None,
        })
    }

    pub fn receipt_key(&self) -> String {
        self.receipt_signer.key().keyid()
    }

    fn queue_attempt_event(&mut self, attempt: AttemptRef, lane: Lane, body: &EventBody) -> Result<()> {
        let seq = self.attempt_seqs.entry(attempt).or_insert(0);
        *seq += 1;
        let bytes = serde_json::to_string(body)?;
        self.pending_events.push(WireEvent { stream: Stream::Attempt { attempt }, seq: *seq, event: EventId(random_id()), lane, digest: Digest::of(bytes.as_bytes()), bytes });
        Ok(())
    }

    fn queue_principal_event(&mut self, lane: Lane, body: &EventBody) -> Result<()> {
        self.principal_seq += 1;
        let bytes = serde_json::to_string(body)?;
        self.pending_events.push(WireEvent { stream: Stream::Principal, seq: self.principal_seq, event: EventId(random_id()), lane, digest: Digest::of(bytes.as_bytes()), bytes });
        Ok(())
    }

    fn inventory(&mut self, instance: &str) -> Inventory {
        self.inv_rev += 1;
        let mut reservations = Vec::new();
        let mut launches = Vec::new();
        let mut panes = Vec::new();
        if !self.volume_wiped {
            for a in self.attempts.values() {
                reservations.push(JournalReservation {
                    offer: a.offer,
                    attempt: a.attempt,
                    slots: 1,
                    workspace: Some(crate::execution::workspace::WorkspaceKey(format!("git:acme/api:isolated:{}.{}", a.attempt.run.hex(), a.attempt.n))),
                    state: if a.binding.is_some() { ReservationState::Launched } else { ReservationState::Held },
                    boot: self.boot,
                    lease_until_mono_ms: 0,
                });
                if let (Some(b), Some(corr), Some(block)) = (a.binding, a.correlation, a.block.as_ref()) {
                    launches.push(JournalLaunch {
                        binding: b,
                        attempt: a.attempt,
                        generation: a.generation,
                        spawn: 1,
                        correlation: corr,
                        idempotency_key: Some(format!("wh-{}-1", b.hex())),
                        intent_at: crate::time::now_ms(),
                        create: CreateOutcome::Created { session: "wheelhouse".into(), window: Some("1".into()), block: block.clone() },
                        registered: Some(WrapperRegistration { block: block.clone(), pid: 4242, at: crate::time::now_ms() }),
                        activation: None,
                        void: None,
                    });
                    panes.push(PaneSeen {
                        block: block.clone(),
                        session: "wheelhouse".into(),
                        label: a.label.clone(),
                        binding: Some((b, a.generation)),
                        correlation: Some(corr),
                        state: Some(if a.waiting_on_prompt { "blocked".into() } else { "working".into() }),
                        input: None,
                        prompt: a.waiting_on_prompt.then(|| PromptSeen {
                            record: "p1".into(),
                            updated_at: crate::time::now_ms(),
                            kind: "permission".into(),
                            words: Some("Allow command?".into()),
                            digest: Digest::of(b"Allow command?"),
                            options: Vec::new(),
                        }),
                    });
                }
            }
        }
        let used = self.attempts.len() as u32;
        Inventory {
            revision: self.inv_rev,
            base: None,
            runtimes: vec![RuntimeInventory { instance: instance.into(), boot: self.boot.hex(), coverage: Coverage::Complete, panes, unmanaged: 0, unmanaged_panes: vec![] }],
            reservations,
            launches,
            capacity: CapacityNow { slots_total: 1, slots_free: 1u32.saturating_sub(used), unmanaged_agents: 0, disk_free_mb: 32_768, draining: false },
            subagents: vec![],
        }
    }
}

/// In-process simulated Yard provider and its sandboxes.
pub struct SimProvider {
    pub label: String,
    pub provider_id: ProviderId,
    pub enrollment: EnrollmentGen,
    pub control: ControlId,
    pub boot: BootId,
    pub key: Key,
    pub header: Option<Header>,
    shared: Shared,
    clock: Arc<FakeClock>,
    rng: Rng,
    pub pools: Vec<PoolOffer>,
    pub cmd_acked: u64,
    seen_cmd_seqs: BTreeSet<u64>,
    principal_seq: u64,
    pending_events: Vec<WireEvent>,
    pub queue_delay_ms: u64,
    pub sandbox_register_delay_ms: u64,
    pub stop_renewing_queued: bool,
    pub hold_activation: bool,
    pub idle_suspend_ms: Option<u64>,
    pub unreachable: bool,
    queued_offers: Vec<QueuedOffer>,
    pub sandboxes: BTreeMap<String, SimSandbox>,
    /// Per-incarnation `(sandbox, boot) -> receipt_key` map so `mint_credential`
    /// always mints for that incarnation's own key, never by sandbox name.
    boot_keys: BTreeMap<(String, BootId), String>,
    /// Sandbox names refused by the control plane (`ReleaseSandbox.reason == "sandbox_refused"`).
    pub refused_names: BTreeSet<String>,
    /// History of `ReleaseSandbox { sandbox, keep_volume }` commands received.
    pub releases: Vec<(String, bool)>,
    /// History of `ReleaseOffer` offer IDs received.
    pub released_offers: Vec<OfferId>,
    pub revoked: bool,
    activation_feature: String,
    pub sign_offset_ms: i64,
}

impl SimProvider {
    pub fn rebind(&mut self, shared: Shared) {
        self.shared = shared;
        self.header = None;
        for s in self.sandboxes.values_mut() {
            s.header = None;
        }
    }

    pub fn set_unreachable(&mut self, down: bool) {
        self.unreachable = down;
    }

    /// Delay before newly reserved or woken sandboxes send their first `Register`.
    pub fn set_sandbox_register_delay_ms(&mut self, ms: u64) {
        self.sandbox_register_delay_ms = ms;
    }

    /// Fault: stop re-sending `CapacityQueued` renewals after the initial one.
    pub fn set_stop_renewing_queued(&mut self, stop: bool) {
        self.stop_renewing_queued = stop;
    }

    /// Fault: restart the provider with a fresh boot ID and an empty queue.
    pub fn restart_new_boot(&mut self) {
        self.boot = BootId(random_id());
        self.header = None;
        self.queued_offers.clear();
    }

    /// Mint a `whsbx1.` bearer credential signed by this provider's key using
    /// the simulated world's `FakeClock` and bound to that incarnation's
    /// receipt key fingerprint. Never looks up a newer incarnation's
    /// key by sandbox name.
    pub fn mint_credential(&self, sandbox: &str, boot: BootId, ttl_s: i64) -> String {
        let receipt_key = self
            .boot_keys
            .get(&(sandbox.to_string(), boot))
            .cloned()
            .or_else(|| self.sandboxes.get(sandbox).filter(|s| s.boot == boot).map(|s| s.receipt_key()))
            .unwrap_or_else(|| self.key.keyid());
        self.mint_credential_with_key(sandbox, boot, &receipt_key, ttl_s)
    }

    pub fn mint_credential_with_key(&self, sandbox: &str, boot: BootId, receipt_key: &str, ttl_s: i64) -> String {
        let now_s = crate::time::parse(&self.clock.wall()).map(|t| (t.unix_timestamp_nanos() / 1_000_000_000) as i64).unwrap_or_else(|| crate::time::unix_ms().div_euclid(1000));
        let worker = enroll::sandbox_worker(self.provider_id, sandbox);
        let rk = enroll::receipt_key_fingerprint(receipt_key);
        enroll::sandbox_credential(
            &self.key,
            &SandboxClaim { v: 1, control: self.control, provider: self.provider_id, sandbox: sandbox.into(), worker, boot, rk, exp: now_s + ttl_s },
        )
    }

    /// Find the sandbox associated with `docket` (affinity key), if created.
    pub fn sandbox_for_docket(&self, docket: &str) -> Option<&SimSandbox> {
        let name = format!("sb-{}", docket.to_ascii_lowercase());
        self.sandboxes.get(&name)
    }

    pub fn sandbox_for_docket_mut(&mut self, docket: &str) -> Option<&mut SimSandbox> {
        let name = format!("sb-{}", docket.to_ascii_lowercase());
        self.sandboxes.get_mut(&name)
    }

    /// Manually suspend `sandbox`: stops its polling and emits `SandboxSuspended`.
    pub fn suspend_sandbox(&mut self, sandbox: &str) -> Result<()> {
        if let Some(sbx) = self.sandboxes.get_mut(sandbox) {
            sbx.suspended = true;
            sbx.header = None;
        }
        self.queue_principal_event(Lane::Run, &EventBody::SandboxSuspended { sandbox: sandbox.into() })
    }

    /// Fault: delete `sandbox`'s volume.
    /// - `emit_gone = true`: emits `SandboxGone { sandbox, volume_kept: false }` on provider stream.
    /// - `emit_gone = false`: wipes sandbox volume state so on next `Wake` its new boot registers
    ///   with a complete empty inventory (testing new-boot proof reconciliation).
    pub fn delete_volume(&mut self, sandbox: &str, emit_gone: bool) -> Result<()> {
        if let Some(sbx) = self.sandboxes.get_mut(sandbox) {
            sbx.volume_wiped = true;
            if emit_gone {
                sbx.gone = true;
                sbx.suspended = true;
                sbx.header = None;
            }
        }
        if emit_gone {
            self.queue_principal_event(Lane::Run, &EventBody::SandboxGone { sandbox: sandbox.into(), volume_kept: false })?;
        }
        Ok(())
    }

    /// Mark an active attempt on `sandbox` as waiting on a prompt (for A17w wake testing).
    pub fn set_waiting_prompt(&mut self, sandbox: &str, attempt: AttemptRef, waiting: bool) {
        if let Some(sbx) = self.sandboxes.get_mut(sandbox)
            && let Some(a) = sbx.attempts.get_mut(&attempt)
        {
            a.waiting_on_prompt = waiting;
        }
    }

    /// Complete an attempt on `sandbox` with a signed DSSE `Receipt` (A19).
    pub fn complete_attempt(&mut self, sandbox: &str, attempt: AttemptRef, outcome: Outcome, exit: i32) -> Result<()> {
        let Some(sbx) = self.sandboxes.get_mut(sandbox) else {
            return Err(anyhow!("no sandbox {sandbox}"));
        };
        let Some(a) = sbx.attempts.remove(&attempt) else {
            return Err(anyhow!("sandbox {sandbox} does not hold attempt {attempt}"));
        };
        let now = self.clock.wall();
        let events_through = sbx.attempt_seqs.get(&attempt).copied().unwrap_or(0);
        let receipt = Receipt {
            v: 1,
            class: ReceiptClass::Worker,
            control: self.control,
            worker: sbx.worker_id,
            enrollment: sbx.enrollment,
            boot: sbx.boot,
            attempt,
            binding: a.binding.map(|b| (b, a.generation)),
            outcome,
            reason: if outcome == Outcome::Failed { ReasonCode::ExecFailed } else { ReasonCode::AgentExited },
            exit: Some(exit),
            events_through,
            workspace: WorkspaceDisposition::Kept,
            outputs: vec![],
            at: now,
        };
        let raw = sbx.receipt_signer.sign(&receipt);
        sbx.queue_attempt_event(attempt, Lane::Run, &EventBody::Ended { receipt: raw })
    }

    /// Force `sandbox` to send a stale/expired `whsbx1` credential on its next request.
    pub fn set_sandbox_cred_ttl(&mut self, sandbox: &str, ttl_s: Option<i64>) {
        if let Some(sbx) = self.sandboxes.get_mut(sandbox) {
            sbx.cred_ttl_override_s = ttl_s;
        }
    }

    fn queue_principal_event(&mut self, lane: Lane, body: &EventBody) -> Result<()> {
        self.principal_seq += 1;
        let bytes = serde_json::to_string(body)?;
        self.pending_events.push(WireEvent { stream: Stream::Principal, seq: self.principal_seq, event: EventId(random_id()), lane, digest: Digest::of(bytes.as_bytes()), bytes });
        Ok(())
    }

    async fn post_provider_signed(&self, path: &str, body: Vec<u8>) -> Result<(StatusCode, Vec<u8>)> {
        let now = crate::time::unix_ms() + self.sign_offset_ms;
        let hdrs: Vec<(String, String)> =
            sign_provider_request(&self.key, self.control, self.provider_id, self.enrollment, "POST", path, &body, now).into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        post_raw(self.shared.clone(), path, hdrs, body).await
    }

    /// Register this provider and its `PoolOffer`s with the control plane.
    pub async fn register(&mut self) -> Result<Welcome> {
        let reservations: Vec<JournalReservation> = self
            .queued_offers
            .iter()
            .map(|q| JournalReservation {
                offer: q.offer,
                attempt: q.attempt,
                slots: 1,
                workspace: None,
                boot: self.boot,
                lease_until_mono_ms: q.ready_at_ms,
                state: ReservationState::Held,
            })
            .collect();
        let reg = Register {
            v: wire::PROTOCOL_MAJOR,
            minor_min: 0,
            minor_max: wire::PROTOCOL_MINOR,
            control: self.control,
            principal: Principal::Provider { provider: self.provider_id, enrollment: self.enrollment },
            boot: self.boot,
            capabilities: None,
            pools: self.pools.clone(),
            inventory: Inventory {
                revision: 0,
                base: None,
                runtimes: vec![],
                reservations,
                launches: vec![],
                capacity: CapacityNow { slots_total: 0, slots_free: 0, unmanaged_agents: 0, disk_free_mb: 0, draining: false },
                subagents: vec![],
            },
            cursors: Cursors {
                commands_acked: self.cmd_acked,
                written: if self.principal_seq > 0 { vec![wire::StreamCursor { stream: Stream::Principal, seq: self.principal_seq }] } else { vec![] },
            },
            config_report: None,
        };
        let (status, bytes) = self.post_provider_signed("/worker/v1/register", serde_json::to_vec(&reg)?).await?;
        if status == StatusCode::UNAUTHORIZED {
            if Self::is_final_revoked(&bytes) {
                self.release_all_on_revoke();
            }
            return Err(anyhow!("provider register failed ({status}): {}", String::from_utf8_lossy(&bytes)));
        }
        if status != StatusCode::OK {
            return Err(anyhow!("provider register failed ({status}): {}", String::from_utf8_lossy(&bytes)));
        }
        let w: Welcome = serde_json::from_slice(&bytes)?;
        self.header = Some(w.header.clone());
        Ok(w)
    }

    /// Run one provider exchange + process any commands received.
    pub async fn exchange(&mut self) -> Result<Option<ExchangeResponse>> {
        if self.unreachable || self.revoked {
            return Ok(None);
        }
        if self.header.is_none() {
            let _ = self.register().await;
        }
        let Some(header) = self.header.clone() else { return Ok(None) };
        let req = ExchangeRequest {
            header,
            ack_commands: self.cmd_acked,
            events: self.pending_events.clone(),
            inventory: None,
            wait_ms: 0,
            rpc_replies: vec![],
            config_report: None,
            capabilities: None,
            provider_health: None,
        };
        let (status, bytes) = self.post_provider_signed("/worker/v1/exchange", serde_json::to_vec(&req)?).await?;
        if status == StatusCode::UNAUTHORIZED {
            self.header = None;
            if Self::is_final_revoked(&bytes) {
                self.release_all_on_revoke();
            }
            return Ok(None);
        }
        if status != StatusCode::OK {
            return Err(anyhow!("provider exchange failed ({status}): {}", String::from_utf8_lossy(&bytes)));
        }
        let resp: ExchangeResponse = serde_json::from_slice(&bytes)?;
        for ack in &resp.acks {
            if ack.stream == Stream::Principal {
                self.pending_events.retain(|e| e.stream != Stream::Principal || e.seq > ack.seq);
            }
        }
        let cmds = resp.commands.clone();
        for cmd in cmds {
            let is_revoke = matches!(cmd.body, Command::Revoke(_));
            self.apply_command(cmd)?;
            if is_revoke {
                break;
            }
        }
        Ok(Some(resp))
    }

    fn apply_command(&mut self, cmd: WireCommand) -> Result<()> {
        if cmd.cmd_seq <= self.cmd_acked {
            return Ok(());
        }
        // Strict contiguous cmd_acked.
        self.seen_cmd_seqs.insert(cmd.cmd_seq);
        while self.seen_cmd_seqs.remove(&(self.cmd_acked + 1)) {
            self.cmd_acked += 1;
        }
        let now_mono = self.clock.mono_ms();
        match cmd.body {
            Command::ReserveCapacity(rc) => {
                self.queued_offers.push(QueuedOffer {
                    offer: rc.offer,
                    attempt: rc.attempt,
                    pool: rc.pool,
                    affinity_key: rc.affinity_key,
                    ready_at_ms: now_mono.saturating_add(self.queue_delay_ms),
                    last_queued_ms: None,
                });
            }
            Command::ReleaseOffer(ro) => {
                self.released_offers.push(ro.offer);
                if let Some(pos) = self.queued_offers.iter().position(|q| q.offer == ro.offer) {
                    self.queued_offers.remove(pos);
                    self.queue_principal_event(Lane::Run, &EventBody::CapacityDeclined { offer: ro.offer, reason: ReasonCode::OfferExpired })?;
                }
            }
            Command::Wake(w) => {
                if let Some(sbx) = self.sandboxes.get_mut(&w.sandbox)
                    && !sbx.gone
                {
                    sbx.suspended = false;
                    sbx.boot = BootId(random_id());
                    let new_boot = sbx.boot;
                    let rk = sbx.receipt_key();
                    sbx.header = None;
                    for a in sbx.attempts.values_mut() {
                        a.last_activity_ms = now_mono;
                    }
                    self.boot_keys.insert((w.sandbox.clone(), new_boot), rk);
                    self.queue_principal_event(Lane::Control, &EventBody::SandboxResumed { sandbox: w.sandbox })?;
                }
            }
            Command::ReleaseSandbox(rs) => {
                self.releases.push((rs.sandbox.clone(), rs.keep_volume));
                if rs.reason.as_deref() == Some("sandbox_refused") {
                    self.refused_names.insert(rs.sandbox.clone());
                }
                if let Some(sbx) = self.sandboxes.get_mut(&rs.sandbox) {
                    sbx.suspended = true;
                    sbx.header = None;
                    if !rs.keep_volume {
                        sbx.gone = true;
                        sbx.attempts.clear();
                    }
                }
            }
            Command::Revoke(_) => {
                self.revoked = true;
                self.header = None;
            }
            Command::Drain(_) | Command::Undrain => {
                let active: Vec<AttemptRef> = self.sandboxes.values().filter(|s| !s.suspended && !s.gone).flat_map(|s| s.attempts.keys().copied()).collect();
                self.queue_principal_event(Lane::Control, &EventBody::Drained { active })?;
            }
            _ => {}
        }
        Ok(())
    }

    fn sandbox_name_for(&self, affinity_key: &str) -> String {
        let base = format!("sb-{}", affinity_key.to_ascii_lowercase());
        if !self.refused_names.contains(&base) {
            return base;
        }
        let mut n = 2u32;
        loop {
            let candidate = format!("{base}-{n}");
            if !self.refused_names.contains(&candidate) {
                return candidate;
            }
            n += 1;
        }
    }

    fn is_final_revoked(bytes: &[u8]) -> bool {
        serde_json::from_slice::<serde_json::Value>(bytes).ok().and_then(|v| v["refusal"].as_str().map(str::to_string)).as_deref() == Some(super::worker_api::REVOKED)
    }

    /// Treat a final `401 {"refusal":"revoked"}` as "release every sandbox".
    fn release_all_on_revoke(&mut self) {
        self.revoked = true;
        self.header = None;
        let names: Vec<String> = self.sandboxes.keys().cloned().collect();
        for name in names {
            if let Some(sbx) = self.sandboxes.get_mut(&name) {
                if !sbx.gone {
                    self.releases.push((name.clone(), false));
                }
                sbx.suspended = true;
                sbx.gone = true;
                sbx.header = None;
                sbx.attempts.clear();
            }
        }
    }

    /// Advance queued capacity reservations, idle-suspend timers, and active sandboxes.
    pub async fn tick_and_drive(&mut self) -> Result<()> {
        let now_mono = self.clock.mono_ms();
        // 1. Advance queued offers (CapacityQueued / CapacityReserved).
        let mut ready = Vec::new();
        let mut newly_queued = Vec::new();
        for q in &mut self.queued_offers {
            if now_mono >= q.ready_at_ms {
                ready.push(q.clone());
            } else {
                let due = match q.last_queued_ms {
                    None => true,
                    Some(prev) => !self.stop_renewing_queued && now_mono.saturating_sub(prev) >= 10_000,
                };
                if due {
                    q.last_queued_ms = Some(now_mono);
                    newly_queued.push(q.offer);
                }
            }
        }
        self.queued_offers.retain(|q| now_mono < q.ready_at_ms);
        for offer in newly_queued {
            self.queue_principal_event(Lane::Run, &EventBody::CapacityQueued { offer, position: Some(1) })?;
        }
        for q in ready {
            let sbx_name = self.sandbox_name_for(&q.affinity_key);
            let mut created_or_woken = false;
            if !self.sandboxes.contains_key(&sbx_name) || self.sandboxes.get(&sbx_name).is_some_and(|s| s.gone) {
                let sbx = SimSandbox::new(self.provider_id, sbx_name.clone(), self.rng.seed32())?;
                self.boot_keys.insert((sbx_name.clone(), sbx.boot), sbx.receipt_key());
                self.sandboxes.insert(sbx_name.clone(), sbx);
                created_or_woken = true;
            }
            let sbx = self.sandboxes.get_mut(&sbx_name).unwrap();
            if sbx.suspended {
                sbx.suspended = false;
                sbx.boot = BootId(random_id());
                sbx.header = None;
                created_or_woken = true;
            }
            let sbx_boot = sbx.boot;
            let sbx_rk = sbx.receipt_key();
            if created_or_woken {
                sbx.register_after_ms = now_mono.saturating_add(self.sandbox_register_delay_ms);
            }
            let worker = sbx.worker_id;
            let receipt_key = sbx_rk.clone();
            sbx.attempts.insert(
                q.attempt,
                SandboxAttempt {
                    attempt: q.attempt,
                    offer: q.offer,
                    binding: None,
                    generation: 1,
                    correlation: None,
                    block: None,
                    label: q.affinity_key.clone(),
                    started: false,
                    waiting_on_prompt: false,
                    last_activity_ms: now_mono,
                    source_was_bundle: false,
                    fetched_bundle: false,
                },
            );
            let receipt_pubkey = sbx.receipt_signer.key().pubkey_base64();
            self.boot_keys.insert((sbx_name.clone(), sbx_boot), sbx_rk);
            self.queue_principal_event(Lane::Run, &EventBody::CapacityReserved { offer: q.offer, sandbox: sbx_name, worker, receipt_key, receipt_pubkey })?;
        }
        // 2. Idle-suspend active sandboxes when configured.
        if let Some(idle_ms) = self.idle_suspend_ms {
            let to_suspend: Vec<String> = self
                .sandboxes
                .iter()
                .filter(|(_, s)| {
                    !s.suspended && !s.gone && !s.attempts.is_empty() && s.attempts.values().all(|a| a.started && now_mono.saturating_sub(a.last_activity_ms) >= idle_ms)
                })
                .map(|(name, _)| name.clone())
                .collect();
            for name in to_suspend {
                self.suspend_sandbox(&name)?;
            }
        }
        // 3. Exchange as the provider itself.
        let _ = self.exchange().await;
        // 4. Drive every awake, non-gone sandbox whose register delay has elapsed.
        if !self.unreachable {
            let names: Vec<String> =
                self.sandboxes.iter().filter(|(_, s)| !s.suspended && !s.gone && (s.header.is_some() || now_mono >= s.register_after_ms)).map(|(n, _)| n.clone()).collect();
            for name in names {
                self.drive_sandbox(&name).await?;
            }
        }
        Ok(())
    }

    async fn drive_sandbox(&mut self, name: &str) -> Result<()> {
        let now_mono = self.clock.mono_ms();
        let (boot, ttl) = {
            let sbx = self.sandboxes.get(name).unwrap();
            (sbx.boot, sbx.cred_ttl_override_s.unwrap_or(SIM_CRED_TTL_S))
        };
        let cred = self.mint_credential(name, boot, ttl);
        let auth_hdr = vec![("authorization".to_string(), format!("Bearer {cred}"))];
        let instance = format!("sbx-{}-{name}", self.label);

        // Register if no session yet.
        let needs_reg = self.sandboxes.get(name).is_some_and(|s| s.header.is_none());
        if needs_reg {
            let reg = {
                let sbx = self.sandboxes.get_mut(name).unwrap();
                let mut caps = sandbox_capabilities(&format!("{}-{name}", self.label), &self.activation_feature);
                if let Some(rt) = caps.runtimes.first_mut() {
                    rt.instance = instance.clone();
                    rt.boot = sbx.boot.hex();
                }
                Register {
                    v: wire::PROTOCOL_MAJOR,
                    minor_min: 0,
                    minor_max: wire::PROTOCOL_MINOR,
                    control: self.control,
                    principal: Principal::Worker { worker: sbx.worker_id, enrollment: sbx.enrollment },
                    boot: sbx.boot,
                    capabilities: Some(caps),
                    pools: vec![],
                    inventory: sbx.inventory(&instance),
                    cursors: Cursors { commands_acked: sbx.cmd_acked, written: vec![] },
                    config_report: None,
                }
            };
            let (status, bytes) = post_raw(self.shared.clone(), "/worker/v1/register", auth_hdr.clone(), serde_json::to_vec(&reg)?).await?;
            self.sandboxes.get_mut(name).unwrap().last_status = Some(status);
            if status != StatusCode::OK {
                return Ok(());
            }
            let welcome: Welcome = serde_json::from_slice(&bytes)?;
            let sbx = self.sandboxes.get_mut(name).unwrap();
            sbx.enrollment = welcome.header.principal.enrollment();
            sbx.header = Some(welcome.header);
        }

        // Exchange.
        let req = {
            let sbx = self.sandboxes.get_mut(name).unwrap();
            let Some(header) = sbx.header.clone() else { return Ok(()) };
            let inv = if !sbx.attempts.is_empty() { Some(sbx.inventory(&instance)) } else { None };
            ExchangeRequest {
                header,
                ack_commands: sbx.cmd_acked,
                events: sbx.pending_events.clone(),
                inventory: inv,
                wait_ms: 0,
                rpc_replies: vec![],
                config_report: None,
                capabilities: None,
                provider_health: None,
            }
        };
        let (status, bytes) = post_raw(self.shared.clone(), "/worker/v1/exchange", auth_hdr.clone(), serde_json::to_vec(&req)?).await?;
        self.sandboxes.get_mut(name).unwrap().last_status = Some(status);
        if status == StatusCode::UNAUTHORIZED {
            self.sandboxes.get_mut(name).unwrap().header = None;
            return Ok(());
        }
        if status != StatusCode::OK {
            return Ok(());
        }
        let resp: ExchangeResponse = serde_json::from_slice(&bytes)?;
        {
            let sbx = self.sandboxes.get_mut(name).unwrap();
            for ack in &resp.acks {
                sbx.pending_events.retain(|e| e.stream != ack.stream || e.seq > ack.seq);
            }
        }
        // Apply commands.
        for cmd in resp.commands {
            let already = {
                let sbx = self.sandboxes.get_mut(name).unwrap();
                // Strict contiguous cmd_acked.
                if cmd.cmd_seq > sbx.cmd_acked {
                    sbx.seen_cmd_seqs.insert(cmd.cmd_seq);
                    while sbx.seen_cmd_seqs.remove(&(sbx.cmd_acked + 1)) {
                        sbx.cmd_acked += 1;
                    }
                }
                !sbx.seen_commands.insert(cmd.command)
            };
            if already {
                continue;
            }
            match cmd.body {
                Command::Prepare(p) => {
                    let mut fetched = false;
                    let mut was_bundle = false;
                    if let Some(src) = &p.source {
                        self.sandboxes.get_mut(name).unwrap().source_bundles_seen.push(src.clone());
                        if let CodeSource::Bundle { digest, .. } = src {
                            was_bundle = true;
                            let path = format!("/worker/v1/blobs/{}?attempt={}.{}", digest.as_str(), p.attempt.run.hex(), p.attempt.n);
                            let (gs, gbytes) = get_raw(self.shared.clone(), &path, auth_hdr.clone()).await?;
                            if gs == StatusCode::OK && Digest::of(&gbytes) == *digest {
                                fetched = true;
                            }
                        }
                    }
                    let sbx = self.sandboxes.get_mut(name).unwrap();
                    if let Some(a) = sbx.attempts.get_mut(&p.attempt) {
                        a.source_was_bundle = was_bundle;
                        a.fetched_bundle = fetched;
                        a.last_activity_ms = now_mono;
                    }
                    sbx.queue_attempt_event(p.attempt, Lane::Run, &EventBody::Preparing { lease_ms: 120_000 })?;
                    sbx.queue_attempt_event(p.attempt, Lane::Run, &EventBody::Prepared { cwd: format!("/workspace/{}", p.attempt.run.short()), head: None, tree: None })?;
                }
                Command::Bind(b) => {
                    let sbx = self.sandboxes.get_mut(name).unwrap();
                    let block = format!("sbx-blk-{}", sbx.next_block);
                    sbx.next_block += 1;
                    if let Some(a) = sbx.attempts.get_mut(&b.attempt) {
                        a.binding = Some(b.binding);
                        a.generation = b.generation;
                        a.correlation = Some(b.correlation);
                        a.block = Some(block.clone());
                        a.label = b.label.clone();
                        a.last_activity_ms = now_mono;
                    }
                    let binding = Binding {
                        binding: b.binding,
                        attempt: b.attempt,
                        generation: b.generation,
                        worker: sbx.worker_id,
                        runtime: RuntimeKind::Rex,
                        instance: instance.clone(),
                        session: "wheelhouse".into(),
                        window: Some("1".into()),
                        block: block.clone(),
                        label: b.label,
                        agent_session: None,
                        correlation: Some(b.correlation),
                        state: BindingState::Pending,
                    };
                    sbx.queue_attempt_event(b.attempt, Lane::Run, &EventBody::Bound { binding })?;
                    sbx.queue_attempt_event(b.attempt, Lane::Run, &EventBody::Registered { binding: b.binding, block })?;
                }
                Command::Activate(act) => {
                    if self.hold_activation {
                        continue;
                    }
                    let sbx = self.sandboxes.get_mut(name).unwrap();
                    if let Some(a) = sbx.attempts.get_mut(&act.attempt) {
                        a.started = true;
                        a.last_activity_ms = now_mono;
                    }
                    sbx.queue_attempt_event(act.attempt, Lane::Control, &EventBody::Started { binding: act.binding, activation: act.activation, generation: act.generation })?;
                }
                Command::Deliver(del) => {
                    let sbx = self.sandboxes.get_mut(name).unwrap();
                    sbx.delivered_texts.push(del.text.clone());
                    for a in sbx.attempts.values_mut() {
                        if a.binding == Some(del.binding) {
                            a.last_activity_ms = now_mono;
                        }
                    }
                    sbx.queue_principal_event(Lane::Input, &EventBody::Delivered { delivery: del.delivery, disposition: DeliveryDisposition::Delivered { started: true } })?;
                }
                Command::Cancel(c) => {
                    let sbx = self.sandboxes.get_mut(name).unwrap();
                    let was_started = sbx.attempts.remove(&c.attempt).is_some_and(|a| a.started);
                    sbx.queue_attempt_event(
                        c.attempt,
                        Lane::Control,
                        &EventBody::Stopped { never_started: !was_started, process_gone: true, workspace: WorkspaceDisposition::Kept },
                    )?;
                }
                _ => {}
            }
        }
        Ok(())
    }
}

async fn post_raw(shared: Shared, path: &str, headers: Vec<(String, String)>, body: Vec<u8>) -> Result<(StatusCode, Vec<u8>)> {
    let mut b = axum::http::Request::builder().method("POST").uri(path).header("host", "127.0.0.1:7500").header("content-type", "application/json");
    for (k, v) in headers {
        b = b.header(k, v);
    }
    let req = b.body(axum::body::Body::from(body))?;
    let res = crate::server::router(shared).oneshot(req).await.map_err(|e| anyhow!("router error: {e}"))?;
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 16 << 20).await.context("reading reply")?;
    Ok((status, bytes.to_vec()))
}

async fn get_raw(shared: Shared, path: &str, headers: Vec<(String, String)>) -> Result<(StatusCode, Vec<u8>)> {
    let mut b = axum::http::Request::builder().method("GET").uri(path).header("host", "127.0.0.1:7500");
    for (k, v) in headers {
        b = b.header(k, v);
    }
    let req = b.body(axum::body::Body::empty())?;
    let res = crate::server::router(shared).oneshot(req).await.map_err(|e| anyhow!("router error: {e}"))?;
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 16 << 20).await.context("reading reply")?;
    Ok((status, bytes.to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::{bindings, bundles, providers, store as cs, worker_api};
    use crate::execution::ids::{CommandId, DeliveryId, GitOid};
    use crate::execution::input::DeliveryKind;
    use crate::execution::placement::Stage;
    use crate::execution::spec::{Placement, Priority};
    use crate::execution::state::{AttemptPhase, Observation, RunStatus};
    use serde_json::Value;

    fn seed_default_bundle(world: &SimWorld) {
        let head = GitOid::parse(&"3".repeat(40)).unwrap();
        let mut core = world.shared.lock();
        bundles::seed_bundle(&mut core, "acme/api", &head, b"# v2 git bundle\nsimulated-bundle-payload\n").unwrap();
    }

    /// A provider run's full life, end to end on `SimProvider`:
    /// Reserve -> Queue (`CapacityQueued`, stage `provider`) -> Reserved (A2, derived worker)
    /// -> Prepare (Bundle only + blob GET) -> Bind -> Activate -> Running
    /// -> Pause (`SandboxSuspended`, A16) -> A3w never withdraws Suspended
    /// -> Deliver triggers `Wake` -> new boot registers -> A17 -> Running
    /// -> Ended (receipt verified against `receipt_key`, A19) -> `ReleaseSandbox {keep_volume}`
    /// -> second run on same docket reuses the same derived worker (1 `exec_workers` row).
    #[tokio::test]
    async fn section_10_9_provider_lifecycle_end_to_end() {
        let mut world = SimWorld::new("provider-lifecycle", 101);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).queue_delay_ms(2_000).build(&mut world).await.unwrap();
        let docket = world.shared.lock().open(&crate::hub::Who::Hub, "Run on Yard", serde_json::json!({ "protocol": "review" })).unwrap();
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req1 = world.rng.req_id();
        let run1 = world.submit(&docket, spec.clone(), &req1).unwrap();

        // Step 1-2: Reserve + Queue (CapacityQueued sets obs unknown {provider_queued} and stage provider).
        world.run_until(1_500, 250, |w| w.run_row(run1).queue.as_ref().is_some_and(|q| q.code == ReasonCode::ProviderQueued && q.stage == Some(Stage::Provider))).await.unwrap();
        let a_queued = world.current_attempt(run1).unwrap();
        assert_eq!(a_queued.phase, AttemptPhase::Offered);
        assert!(a_queued.worker_id.is_none());
        let (st, plc, _) = world.api("GET", &format!("/api/v1/runs/{}/placement", run1.hex()), None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(plc["stage"], "provider");
        let run1_row = world.run_row(run1);
        let obs = cs::attempt_state(world.shared.lock().store.conn(), &run1_row, &a_queued).unwrap().observation;
        assert_eq!(obs, Observation::Unknown { reason: ReasonCode::ProviderQueued });

        // Step 3-4: CapacityReserved (A2) -> Prepare (Bundle only) -> Bind -> Activate -> Running.
        world.run_until(10_000, 250, |w| w.phase(run1) == Some(AttemptPhase::Running)).await.unwrap();
        let a_run = world.current_attempt(run1).unwrap();
        let sbx_worker = a_run.worker_id.expect("sandbox worker bound");
        let sbx_name = format!("sb-{}", docket.to_ascii_lowercase());
        assert_eq!(sbx_worker, enroll::sandbox_worker(world.providers[pidx].provider_id, &sbx_name));
        let sbx = world.providers[pidx].sandboxes.get(&sbx_name).unwrap();
        assert!(sbx.source_bundles_seen.iter().all(|s| matches!(s, CodeSource::Bundle { .. })), "sandboxes only receive Bundle sources");
        assert!(sbx.attempts.get(&a_run.attempt_ref()).unwrap().fetched_bundle, "sandbox fetched bundle blob over whsbx1");

        // Step 5: Pause (`SandboxSuspended` -> A16).
        world.providers[pidx].suspend_sandbox(&sbx_name).unwrap();
        world.run_until(3_000, 250, |w| w.phase(run1) == Some(AttemptPhase::Suspended)).await.unwrap();
        // A3w must NEVER withdraw a Suspended attempt even after stale_after + withdraw_after.
        world.providers[pidx].set_unreachable(true);
        world.step(200_000).await.unwrap();
        assert_eq!(world.phase(run1), Some(AttemptPhase::Suspended), "A3w must never withdraw a Suspended attempt");
        world.providers[pidx].set_unreachable(false);
        world.step(250).await.unwrap();

        // Step 6: Wake on Deliver (`Wake {sandbox}` -> new boot register -> A17 -> Deliver reaches sandbox).
        let binding = cs::binding_of(world.shared.lock().store.conn(), a_run.attempt_ref()).unwrap().unwrap();
        let del_id = DeliveryId(random_id());
        let queued = bindings::deliver(
            &world.shared,
            binding.binding_id,
            &bindings::DeliveryRequest {
                delivery_id: del_id,
                generation: binding.generation,
                kind: DeliveryKind::Message,
                text: "hello woken sandbox".into(),
                wait_ms: 5_000,
                steer: false,
            },
        )
        .unwrap();
        assert_eq!(queued.state, "queued");
        world.run_until(5_000, 250, |w| w.phase(run1) == Some(AttemptPhase::Running)).await.unwrap();
        world.run_until(5_000, 250, |w| w.providers[pidx].sandboxes.get(&sbx_name).is_some_and(|s| s.delivered_texts.iter().any(|t| t == "hello woken sandbox"))).await.unwrap();

        // Step 7: End (A19 verified against receipt_key -> ReleaseSandbox { keep_volume: true } since docket is open).
        world.providers[pidx].complete_attempt(&sbx_name, a_run.attempt_ref(), Outcome::Exited, 0).unwrap();
        world.run_until(5_000, 250, |w| w.run_row(run1).status == RunStatus::Ended).await.unwrap();
        assert_eq!(world.run_row(run1).outcome, Some(Outcome::Exited));
        world.run_until(5_000, 250, |w| !w.providers[pidx].releases.is_empty()).await.unwrap();
        assert_eq!(world.providers[pidx].releases[0], (sbx_name.clone(), true), "open docket keeps volume");

        // Replaced/reused sandbox on same docket uses the SAME derived worker row (not new capacity).
        let req2 = world.rng.req_id();
        let run2 = world.submit(&docket, spec, &req2).unwrap();
        world.run_until(10_000, 250, |w| w.phase(run2) == Some(AttemptPhase::Running)).await.unwrap();
        let a2 = world.current_attempt(run2).unwrap();
        assert_eq!(a2.worker_id, Some(sbx_worker), "same derived worker ID across runs");
        let worker_rows: i64 = world
            .shared
            .lock()
            .store
            .conn()
            .query_row("SELECT COUNT(*) FROM exec_workers WHERE provider_id = ?1", [world.providers[pidx].provider_id.hex()], |r| r.get(0))
            .unwrap();
        assert_eq!(worker_rows, 1, "replaced/resumed sandbox is one exec_workers row");

        // Close docket, then complete run2 -> ReleaseSandbox { keep_volume: false }.
        world.shared.lock().append_with(&docket, "set", &crate::hub::Who::Owner, None, serde_json::json!({ "status": "done" }), vec![]).unwrap();
        world.providers[pidx].complete_attempt(&sbx_name, a2.attempt_ref(), Outcome::Exited, 0).unwrap();
        world.run_until(5_000, 250, |w| w.providers[pidx].releases.len() >= 2).await.unwrap();
        assert_eq!(world.providers[pidx].releases[1], (sbx_name, false), "closed docket drops volume");
    }

    /// A deleted volume reconciles to Lost (when started) or NotStarted
    /// (when never activated) by positive proof, never by time.
    #[tokio::test]
    async fn deleted_volume_reconciles_by_proof_never_by_time() {
        let mut world = SimWorld::new("deleted-volume-reconciles-by", 102);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).build(&mut world).await.unwrap();
        let docket = world.open_docket("Volume loss test");
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req = world.rng.req_id();
        let run = world.submit(&docket, spec, &req).unwrap();
        world.run_until(5_000, 250, |w| w.phase(run) == Some(AttemptPhase::Running)).await.unwrap();
        let sbx_name = format!("sb-{}", docket.to_ascii_lowercase());

        // Suspend and let long time pass with no proof: must NOT become Lost by time!
        world.providers[pidx].suspend_sandbox(&sbx_name).unwrap();
        world.run_until(3_000, 250, |w| w.phase(run) == Some(AttemptPhase::Suspended)).await.unwrap();
        world.step(600_000).await.unwrap();
        assert_eq!(world.phase(run), Some(AttemptPhase::Suspended), "time alone never reconciles a suspended sandbox to Lost");

        // Positive proof: SandboxGone { volume_kept: false } reconciles started attempt to Lost.
        world.providers[pidx].delete_volume(&sbx_name, true).unwrap();
        world.run_until(3_000, 250, |w| w.run_row(run).status == RunStatus::Ended).await.unwrap();
        let a = world.current_attempt(run).unwrap();
        assert_eq!((a.phase, a.outcome, a.end_reason), (AttemptPhase::Ended, Some(Outcome::Lost), Some(ReasonCode::Lost)));

        // Positive proof for an UNSTARTED attempt (Starting, never activated,
        // reached through real Prepare -> Bound -> Registered events):
        // deleted volume reconciles via A22 -> A24 to NotStarted (retryable).
        world.providers[pidx].hold_activation = true;
        let docket2 = world.open_docket("Unstarted volume loss");
        let spec2 = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req2 = world.rng.req_id();
        let run2 = world.submit(&docket2, spec2, &req2).unwrap();
        world
            .run_until(5_000, 250, |w| {
                w.phase(run2) == Some(AttemptPhase::Starting)
                    && w.current_attempt(run2).is_some_and(|a| cs::binding_of(w.shared.lock().store.conn(), a.attempt_ref()).ok().flatten().is_some())
            })
            .await
            .unwrap();
        let sbx2 = format!("sb-{}", docket2.to_ascii_lowercase());
        world.providers[pidx].delete_volume(&sbx2, true).unwrap();
        world.run_until(3_000, 250, |w| w.attempts(run2)[0].phase == AttemptPhase::Ended).await.unwrap();
        let ended2 = &world.attempts(run2)[0];
        assert_eq!((ended2.outcome, ended2.end_reason), (Some(Outcome::NotStarted), Some(ReasonCode::Lost)), "unstarted sandbox with deleted volume reconciles to NotStarted");
    }

    /// A3w withdraws a quiet provider's unbound offer, rewriting a
    /// pending `ReserveCapacity` in place to `ReleaseOffer`, or pushing
    /// `ReleaseOffer` when already acknowledged.
    #[tokio::test]
    async fn quiet_provider_unbound_offer_withdrawn_with_release_offer() {
        let mut world = SimWorld::new("quiet-provider-unbound-offer", 103);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).queue_delay_ms(60_000).build(&mut world).await.unwrap();
        let docket = world.open_docket("Quiet provider test");
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req = world.rng.req_id();
        let run = world.submit(&docket, spec, &req).unwrap();

        // Case 1: provider goes dark BEFORE acknowledging ReserveCapacity (rewritten in place).
        world.providers[pidx].set_unreachable(true);
        world.step(250).await.unwrap();
        assert_eq!(world.phase(run), Some(AttemptPhase::Offered));
        // Advance past stale_after + withdraw_after (150 s) -> A3w withdraws and rewrites in place.
        world.step(160_000).await.unwrap();
        let attempts = world.attempts(run);
        assert_eq!(attempts.len(), 1);
        assert_eq!((attempts[0].phase, attempts[0].outcome, attempts[0].end_reason), (AttemptPhase::Ended, Some(Outcome::NotStarted), Some(ReasonCode::Withdrawn)));
        let pending = cs::outbox_pending(world.shared.lock().store.conn(), &cs::provider_principal(world.providers[pidx].provider_id)).unwrap();
        assert_eq!(pending.len(), 1, "pending ReserveCapacity rewritten in place");
        assert!(matches!(pending[0].body, Command::ReleaseOffer(_)), "rewritten body is ReleaseOffer: {:?}", pending[0]);
        assert_eq!(pending[0].cmd_seq, 1, "cmd_seq preserved without holes");

        // Case 2: provider reconnects, acks ReserveCapacity (queued for 60s), then goes dark -> A3w pushes ReleaseOffer.
        world.providers[pidx].set_unreachable(false);
        world.run_until(5_000, 250, |w| w.phase(run) == Some(AttemptPhase::Offered) && w.attempts(run).len() == 2).await.unwrap();
        // Let provider ack the new ReserveCapacity and send CapacityQueued.
        world.step(500).await.unwrap();
        assert_eq!(world.run_row(run).queue.as_ref().map(|q| q.code), Some(ReasonCode::ProviderQueued));
        // Now provider goes dark -> A3w withdraws and queues a fresh ReleaseOffer.
        world.providers[pidx].set_unreachable(true);
        world.step(160_000).await.unwrap();
        let a2 = world.attempts(run).into_iter().last().unwrap();
        assert_eq!((a2.phase, a2.outcome, a2.end_reason), (AttemptPhase::Ended, Some(Outcome::NotStarted), Some(ReasonCode::Withdrawn)));
        let pending2 = cs::outbox_pending(world.shared.lock().store.conn(), &cs::provider_principal(world.providers[pidx].provider_id)).unwrap();
        assert!(pending2.iter().any(|c| matches!(c.body, Command::ReleaseOffer(_))), "acked ReserveCapacity gets a new ReleaseOffer: {pending2:?}");
    }

    /// Authentication checks: provider signing (`x-wh-provider`), wrong key, clock skew,
    /// replay, body hash mismatch, cross-kind refusal (host key as provider & provider
    /// key as host), and owner-only gate on `/api/v1/providers/{p}/commands`.
    #[tokio::test]
    async fn provider_auth_checks_and_owner_gate() {
        let mut world = SimWorld::new("provider-auth-checks-and", 104);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(2)).build(&mut world).await.unwrap();
        let pid = world.providers[pidx].provider_id;
        let pkey = world.providers[pidx].key.clone();
        let control = world.control;
        let now = crate::time::unix_ms();
        let body = serde_json::to_vec(&ExchangeRequest {
            header: world.providers[pidx].header.clone().unwrap(),
            ack_commands: 0,
            events: vec![],
            inventory: None,
            wait_ms: 0,
            rpc_replies: vec![],
            config_report: None,
            capabilities: None,
            provider_health: None,
        })
        .unwrap();

        let to_vec = |h: [(&str, String); 4]| -> Vec<(String, String)> { h.into_iter().map(|(k, v)| (k.to_string(), v)).collect() };
        // 1. Valid signed exchange succeeds once; exact replay is refused 401!
        let hdrs = to_vec(sign_provider_request(&pkey, control, pid, 1, "POST", "/worker/v1/exchange", &body, now));
        let (st1, _) = post_raw(world.shared.clone(), "/worker/v1/exchange", hdrs.clone(), body.clone()).await.unwrap();
        assert_eq!(st1, StatusCode::OK);
        let (st_replay, _) = post_raw(world.shared.clone(), "/worker/v1/exchange", hdrs, body.clone()).await.unwrap();
        assert_eq!(st_replay, StatusCode::UNAUTHORIZED, "replayed provider request refused");

        // 2. Wrong signing key refused 401.
        let bad_key = Key::from_seed("wrong", &[99u8; 32]).unwrap();
        let bad_hdrs = to_vec(sign_provider_request(&bad_key, control, pid, 1, "POST", "/worker/v1/exchange", &body, now + 1));
        let (st_bad, _) = post_raw(world.shared.clone(), "/worker/v1/exchange", bad_hdrs, body.clone()).await.unwrap();
        assert_eq!(st_bad, StatusCode::UNAUTHORIZED);

        // 3. Clock skew (> 5 min) refused 401.
        let skew_hdrs = to_vec(sign_provider_request(&pkey, control, pid, 1, "POST", "/worker/v1/exchange", &body, now - 400_000));
        let (st_skew, _) = post_raw(world.shared.clone(), "/worker/v1/exchange", skew_hdrs, body.clone()).await.unwrap();
        assert_eq!(st_skew, StatusCode::UNAUTHORIZED);

        // 4. Body hash mismatch refused 400/401.
        let mismatch_hdrs = to_vec(sign_provider_request(&pkey, control, pid, 1, "POST", "/worker/v1/exchange", &body, now + 2));
        let (st_mm, _) = post_raw(world.shared.clone(), "/worker/v1/exchange", mismatch_hdrs, b"{}".to_vec()).await.unwrap();
        assert!(st_mm.is_client_error(), "body hash mismatch refused: {st_mm}");

        // 5. Provider key sent with x-wh-worker (wrong header) refused 401.
        let cross_hdrs = to_vec(worker_api::sign_request(&pkey, control, WorkerId(pid.0), 1, "POST", "/worker/v1/exchange", &body, now + 3));
        let (st_cross, _) = post_raw(world.shared.clone(), "/worker/v1/exchange", cross_hdrs, body.clone()).await.unwrap();
        assert_eq!(st_cross, StatusCode::UNAUTHORIZED, "provider cannot authenticate as host worker");

        // 6. Owner-only gate: provider commands route is classified as OwnerGate by peer::acts_on_owner_gate,
        //    and bearer tokens (agent/sandbox) receive 403 Forbidden on all provider routes.
        assert!(crate::peer::acts_on_owner_gate(&axum::http::Method::POST, "/api/v1/providers/yard/commands"), "provider commands must be owner-gated");
        let agent_hdr = vec![("authorization".to_string(), "Bearer whrun1_fake_agent_token_000000000000000000000000".to_string())];
        let (st_agent_ls, _) = get_raw(world.shared.clone(), "/api/v1/providers", agent_hdr.clone()).await.unwrap();
        assert_eq!(st_agent_ls, StatusCode::FORBIDDEN, "agent bearer refused 403 on GET /api/v1/providers");
        let (st_agent_one, _) = get_raw(world.shared.clone(), "/api/v1/providers/yard", agent_hdr.clone()).await.unwrap();
        assert_eq!(st_agent_one, StatusCode::FORBIDDEN, "agent bearer refused 403 on GET /api/v1/providers/{{p}}");
        let (st_agent_cmd, _) = post_raw(world.shared.clone(), "/api/v1/providers/yard/commands", agent_hdr, b"{}".to_vec()).await.unwrap();
        assert_eq!(st_agent_cmd, StatusCode::FORBIDDEN, "agent bearer refused 403 on POST /api/v1/providers/{{p}}/commands");

        // 7. Provider drain / undrain / grant with expected_revision check.
        let (st_get, pv, _) = world.api("GET", "/api/v1/providers/yard", None).await;
        assert_eq!(st_get, StatusCode::OK);
        let rev = pv["revision"].as_u64().unwrap();
        let cmd_ok = providers::ProviderCommand {
            command_id: CommandId(random_id()),
            action: enroll::WorkerAction::Drain,
            expected_revision: rev,
            reason: Some("maintenance".into()),
            grant: None,
        };
        let v_str = providers::command(&world.shared, "yard", &cmd_ok).unwrap();
        let v: Value = serde_json::from_str(&v_str).unwrap();
        assert_eq!(v["state"], "draining");
        let stale = providers::ProviderCommand { command_id: CommandId(random_id()), action: enroll::WorkerAction::Undrain, expected_revision: rev, reason: None, grant: None };
        assert_eq!(providers::command(&world.shared, "yard", &stale).unwrap_err().code, crate::execution::codes::ErrorCode::StaleRevision);
    }

    /// The second positive-proof path: a wiped volume followed by a fresh boot
    /// registering a complete empty inventory reconciles the started attempt to `Lost`.
    #[tokio::test]
    async fn wiped_volume_new_boot_register_reconciles_to_lost() {
        let mut world = SimWorld::new("wiped-volume-new-boot", 105);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).build(&mut world).await.unwrap();
        let docket = world.open_docket("Wiped volume boot test");
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req = world.rng.req_id();
        let run = world.submit(&docket, spec, &req).unwrap();
        world.run_until(5_000, 250, |w| w.phase(run) == Some(AttemptPhase::Running)).await.unwrap();
        let sbx_name = format!("sb-{}", docket.to_ascii_lowercase());

        // Suspend, then wipe volume WITHOUT emitting SandboxGone (simulates provider
        // replacing the container with a fresh empty volume on Wake).
        world.providers[pidx].suspend_sandbox(&sbx_name).unwrap();
        world.run_until(3_000, 250, |w| w.phase(run) == Some(AttemptPhase::Suspended)).await.unwrap();
        world.providers[pidx].delete_volume(&sbx_name, false).unwrap();
        // Send a delivery so the control plane sends Wake; the sandbox boots fresh with
        // a new boot id and complete empty inventory, reconciling the attempt to Lost.
        let a_pre = world.current_attempt(run).unwrap();
        let binding = cs::binding_of(world.shared.lock().store.conn(), a_pre.attempt_ref()).unwrap().unwrap();
        bindings::deliver(
            &world.shared,
            binding.binding_id,
            &bindings::DeliveryRequest {
                delivery_id: DeliveryId(random_id()),
                generation: binding.generation,
                kind: DeliveryKind::Message,
                text: "wake wiped sandbox".into(),
                wait_ms: 5_000,
                steer: false,
            },
        )
        .unwrap();
        world.run_until(5_000, 250, |w| w.run_row(run).status == RunStatus::Ended).await.unwrap();
        let a = world.current_attempt(run).unwrap();
        assert_eq!((a.phase, a.outcome, a.end_reason), (AttemptPhase::Ended, Some(Outcome::Lost), Some(ReasonCode::Lost)));
    }

    /// A sandbox's run token and its provider's revocation, end to end: the
    /// sandbox claims its run token via `/worker/v1/tokens/claim` with
    /// `whsbx1`, calls `/agent/v1/hook` while active; revoking the provider
    /// immediately refuses sandbox register/exchange, refuses `/agent/v1/hook`, ends
    /// the attempt, and queues `ReleaseSandbox { keep_volume: false }`.
    #[tokio::test]
    async fn v15_v25_sandbox_token_claim_and_provider_revoke_end_to_end() {
        let mut world = SimWorld::new("sandbox-token-and-revoke", 106);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).build(&mut world).await.unwrap();
        let docket = world.open_docket("Sandbox token and revoke");
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req = world.rng.req_id();
        let run = world.submit(&docket, spec, &req).unwrap();
        world.run_until(5_000, 250, |w| w.phase(run) == Some(AttemptPhase::Running)).await.unwrap();

        let a = world.current_attempt(run).unwrap();
        let sbx_name = format!("sb-{}", docket.to_ascii_lowercase());
        let boot = world.providers[pidx].sandboxes.get(&sbx_name).unwrap().boot;
        let cred = world.providers[pidx].mint_credential(&sbx_name, boot, SIM_CRED_TTL_S);
        let auth = vec![("authorization".to_string(), format!("Bearer {cred}"))];

        // Claim the run token over `/worker/v1/tokens/claim`.
        let (binding_id, generation, activation_id) = {
            let core = world.shared.lock();
            let c = core.store.conn();
            let b = cs::binding_of(c, a.attempt_ref()).unwrap().unwrap();
            let act: String = c.query_row("SELECT activation_id FROM exec_activations WHERE binding_id = ?1 LIMIT 1", [b.binding_id.hex()], |r| r.get(0)).unwrap();
            (b.binding_id, b.generation, crate::execution::ids::ActivationId::parse(&act).unwrap())
        };
        let secret = crate::control::agent_api::mint(&world.providers[pidx].key, world.control, binding_id, generation);
        let claim_body =
            serde_json::to_vec(&crate::control::agent_api::ClaimReq { activation: activation_id, generation, hash: crate::control::agent_api::hash(&secret) }).unwrap();
        let (st_claim, claim_bytes) = post_raw(world.shared.clone(), "/worker/v1/tokens/claim", auth.clone(), claim_body).await.unwrap();
        assert_eq!(st_claim, StatusCode::OK, "sandbox claims run token over whsbx1: {}", String::from_utf8_lossy(&claim_bytes));

        // `/agent/v1/brief` succeeds with the claimed token while provider is active (the bearer alone, with no worker signature).
        let agent_hdrs = vec![("authorization".to_string(), format!("Bearer {secret}"))];
        let (st_brief, _) = get_raw(world.shared.clone(), "/agent/v1/brief", agent_hdrs.clone()).await.unwrap();
        assert_eq!(st_brief, StatusCode::OK, "sandbox run token works on /agent/v1/brief");

        // Revoke the provider.
        let (_, pv, _) = world.api("GET", "/api/v1/providers/yard", None).await;
        let rev = pv["revision"].as_u64().unwrap();
        providers::command(
            &world.shared,
            "yard",
            &providers::ProviderCommand {
                command_id: CommandId(random_id()),
                action: enroll::WorkerAction::Revoke,
                expected_revision: rev,
                reason: Some("key leak".into()),
                grant: None,
            },
        )
        .unwrap();

        // 1. Sandbox token on /agent/v1/brief is refused 401 immediately.
        let (st_brief_after, _) = get_raw(world.shared.clone(), "/agent/v1/brief", agent_hdrs).await.unwrap();
        assert_eq!(st_brief_after, StatusCode::UNAUTHORIZED, "revoked provider refuses sandbox run token immediately");

        // 2. Sandbox register & exchange are refused 401 immediately.
        let (st_reg_after, _) = post_raw(world.shared.clone(), "/worker/v1/register", auth.clone(), b"{}".to_vec()).await.unwrap();
        assert_eq!(st_reg_after, StatusCode::UNAUTHORIZED, "revoked provider refuses sandbox register");
        let (st_ex_after, _) = post_raw(world.shared.clone(), "/worker/v1/exchange", auth, b"{}".to_vec()).await.unwrap();
        assert_eq!(st_ex_after, StatusCode::UNAUTHORIZED, "revoked provider refuses sandbox exchange");

        // 3. Running attempt moved through A22 to Unknown (`worker_revoked`).
        let a_after = world.current_attempt(run).unwrap();
        assert_eq!(a_after.phase, AttemptPhase::Unknown, "sandbox running attempt moves through A22 to Unknown on provider revoke");
        assert_eq!(a_after.reason, Some(ReasonCode::WorkerRevoked));

        // 4. ReleaseSandbox { keep_volume: false } and Revoke queued for the provider.
        let pending = cs::outbox_pending(world.shared.lock().store.conn(), &cs::provider_principal(world.providers[pidx].provider_id)).unwrap();
        assert!(
            pending.iter().any(|c| matches!(&c.body, Command::ReleaseSandbox(r) if r.sandbox == sbx_name && !r.keep_volume)),
            "ReleaseSandbox(keep_volume=false) queued: {pending:?}"
        );
        assert!(pending.iter().any(|c| matches!(&c.body, Command::Revoke(_))), "Revoke queued: {pending:?}");
    }

    /// On a hub up > 200 s, a freshly reserved sandbox attempt (before the sandbox
    /// registers) and a reused sandbox paused > 150 s are never withdrawn by A3w;
    /// when A3w DOES withdraw a provider-held sandbox attempt, it sends ReleaseOffer
    /// to `provider:<id>` and runs `release_sandbox_if_idle`.
    #[tokio::test]
    async fn r2_p1_reserved_sandbox_not_withdrawn_on_old_hub_or_paused_reuse() {
        let mut world = SimWorld::new("reserved-sandbox-not-withdrawn", 201);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).sandbox_register_delay_ms(5_000).build(&mut world).await.unwrap();
        // Hub has been up 200 s (provider keeps exchanging so it is fresh).
        for _ in 0..20 {
            world.step(10_000).await.unwrap();
        }
        let docket = world.shared.lock().open(&crate::hub::Who::Hub, "Reserved sandbox review", serde_json::json!({ "protocol": "review" })).unwrap();
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req1 = world.rng.req_id();
        let run1 = world.submit(&docket, spec.clone(), &req1).unwrap();
        // Advance 1 s so CapacityReserved commits while sandbox has NOT registered yet (delay = 5 s).
        world.run_until(2_000, 250, |w| w.phase(run1) == Some(AttemptPhase::Reserved)).await.unwrap();
        // Explicit pass right after A2 must NOT withdraw the Reserved attempt!
        let _ = crate::control::dispatch::pass(&world.shared);
        assert_eq!(world.attempts(run1).len(), 1, "must not withdraw freshly reserved attempt on old hub");
        assert_eq!(world.phase(run1), Some(AttemptPhase::Reserved));

        // Now let the sandbox register after its 5 s delay and reach Running.
        world.run_until(10_000, 250, |w| w.phase(run1) == Some(AttemptPhase::Running)).await.unwrap();
        let a1 = world.current_attempt(run1).unwrap();
        let sbx_name = format!("sb-{}", docket.to_ascii_lowercase());
        // Complete run1 (open review docket -> sandbox suspended/kept), then pause > 150 s (200 s)!
        world.providers[pidx].complete_attempt(&sbx_name, a1.attempt_ref(), Outcome::Exited, 0).unwrap();
        world.run_until(5_000, 250, |w| !w.providers[pidx].releases.is_empty()).await.unwrap();
        for _ in 0..20 {
            world.step(10_000).await.unwrap();
        }
        // Reuse the SAME paused sandbox on run2 with 5 s register delay -> must NOT be withdrawn!
        let req2 = world.rng.req_id();
        let run2 = world.submit(&docket, spec.clone(), &req2).unwrap();
        world.run_until(2_000, 250, |w| w.phase(run2) == Some(AttemptPhase::Reserved)).await.unwrap();
        let _ = crate::control::dispatch::pass(&world.shared);
        assert_eq!(world.attempts(run2).len(), 1, "reused sandbox paused > 150 s must not be withdrawn before registering");
        assert_eq!(world.phase(run2), Some(AttemptPhase::Reserved));
        world.run_until(10_000, 250, |w| w.phase(run2) == Some(AttemptPhase::Running)).await.unwrap();
        let a2 = world.current_attempt(run2).unwrap();
        world.providers[pidx].complete_attempt(&sbx_name, a2.attempt_ref(), Outcome::Exited, 0).unwrap();
        world.run_until(5_000, 250, |w| w.run_row(run2).status == RunStatus::Ended).await.unwrap();

        // Part C: if the provider goes quiet > 150 s while attempt is Reserved (before sandbox registers),
        // A3w withdraws it, sends ReleaseOffer to provider:<id>, and queues ReleaseSandbox.
        let docket3 = world.open_docket("Paused reuse");
        let req3 = world.rng.req_id();
        let run3 = world.submit(&docket3, spec, &req3).unwrap();
        world.run_until(2_000, 250, |w| w.phase(run3) == Some(AttemptPhase::Reserved)).await.unwrap();
        world.providers[pidx].set_unreachable(true);
        world.step(160_000).await.unwrap();
        let a3 = &world.attempts(run3)[0];
        assert_eq!((a3.phase, a3.outcome, a3.end_reason), (AttemptPhase::Ended, Some(Outcome::NotStarted), Some(ReasonCode::Withdrawn)));
        let prov_pending = cs::outbox_pending(world.shared.lock().store.conn(), &cs::provider_principal(world.providers[pidx].provider_id)).unwrap();
        assert!(
            prov_pending.iter().any(|c| matches!(&c.body, Command::ReleaseOffer(ro) if ro.attempt == a3.attempt_ref())),
            "A3w on sandbox attempt must send ReleaseOffer to provider:<id>: {prov_pending:?}"
        );
        let sbx3 = format!("sb-{}", docket3.to_ascii_lowercase());
        assert!(
            prov_pending.iter().any(|c| matches!(&c.body, Command::ReleaseSandbox(rs) if rs.sandbox == sbx3)),
            "A3w on sandbox attempt must run release_sandbox_if_idle: {prov_pending:?}"
        );
    }

    /// An offer's TTL renews on repeated CapacityQueued (surviving > 30 s queue),
    /// lapses via A3w (OfferExpired + ReleaseOffer) when renewals stop even while
    /// the provider stays reachable, and reconciles lost acknowledged offers via A3
    /// on a provider's new-boot Register.
    #[tokio::test]
    async fn r2_p2_offer_ttl_renewal_lapse_and_new_boot_reconciliation() {
        let mut world = SimWorld::new("offer-ttl-renewal-lapse", 202);
        seed_default_bundle(&world);
        // 1. Renewal: queue for 45 s (> 30 s offer_ttl_ms). Provider re-sends CapacityQueued every 10 s -> succeeds!
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).queue_delay_ms(45_000).build(&mut world).await.unwrap();
        let d1 = world.open_docket("Queued renewal");
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req1 = world.rng.req_id();
        let run1 = world.submit(&d1, spec.clone(), &req1).unwrap();
        for _ in 0..8 {
            world.step(5_000).await.unwrap(); // 40 s total, still queueing with renewals
        }
        assert_eq!(world.attempts(run1).len(), 1, "renewed CapacityQueued keeps offer alive past 30 s TTL");
        assert_eq!(world.phase(run1), Some(AttemptPhase::Offered));
        world.run_until(15_000, 1_000, |w| w.phase(run1) == Some(AttemptPhase::Running)).await.unwrap();
        let a1 = world.current_attempt(run1).unwrap();
        let s1 = format!("sb-{}", d1.to_ascii_lowercase());
        world.providers[pidx].complete_attempt(&s1, a1.attempt_ref(), Outcome::Exited, 0).unwrap();
        world.run_until(5_000, 250, |w| w.run_row(run1).status == RunStatus::Ended).await.unwrap();

        // 2. Lapse: provider stops renewing CapacityQueued while still exchanging -> expires past 30 s TTL!
        world.providers[pidx].queue_delay_ms = 120_000;
        world.providers[pidx].set_stop_renewing_queued(true);
        let d2 = world.open_docket("Queued lapse");
        let req2 = world.rng.req_id();
        let run2 = world.submit(&d2, spec.clone(), &req2).unwrap();
        world.run_until(2_000, 250, |w| w.run_row(run2).queue.as_ref().is_some_and(|q| q.code == ReasonCode::ProviderQueued)).await.unwrap();
        // Step 35 s with provider exchanging (so it is NOT quiet), without CapacityQueued renewals.
        for _ in 0..7 {
            world.step(5_000).await.unwrap();
        }
        let a2_first = &world.attempts(run2)[0];
        assert_eq!(
            (a2_first.phase, a2_first.outcome, a2_first.end_reason),
            (AttemptPhase::Ended, Some(Outcome::NotStarted), Some(ReasonCode::OfferExpired)),
            "unrenewed offer must lapse via A3w with OfferExpired"
        );
        assert!(!world.providers[pidx].released_offers.is_empty(), "provider must receive ReleaseOffer on TTL lapse");
        // Cancel run2 so it doesn't interfere with Part 3.
        let _ = crate::control::dispatch::cancel(
            &world.shared,
            &crate::control::dispatch::Submitter::Owner,
            run2,
            crate::control::dispatch::Cancel::plain(crate::control::dispatch::Pane::Close, None),
        );

        // 3. New-boot reconciliation: provider acks ReserveCapacity, then restarts with a new boot (queue lost).
        world.providers[pidx].set_stop_renewing_queued(false);
        let d3 = world.open_docket("Provider new boot");
        let req3 = world.rng.req_id();
        let run3 = world.submit(&d3, spec, &req3).unwrap();
        world.run_until(2_000, 250, |w| w.run_row(run3).queue.as_ref().is_some_and(|q| q.code == ReasonCode::ProviderQueued)).await.unwrap();
        world.providers[pidx].restart_new_boot();
        // Next step re-registers with new boot and empty reservations -> attempt 1 immediately takes A3 (NewBoot)!
        world.step(500).await.unwrap();
        let a3_first = &world.attempts(run3)[0];
        assert_eq!(
            (a3_first.phase, a3_first.outcome, a3_first.end_reason),
            (AttemptPhase::Ended, Some(Outcome::NotStarted), Some(ReasonCode::NewBoot)),
            "provider new-boot Register must void lost acked offers via A3 (NewBoot)"
        );
    }

    /// Canceling a provider-queued run ends it `canceled` (A20 + A3w),
    /// matching how a host run canceled while Offered ends.
    #[tokio::test]
    async fn r2_p3_cancel_provider_offered_matches_host_offered() {
        let mut world = SimWorld::new("cancel-provider-offered-matches", 203);
        seed_default_bundle(&world);
        // 1. Provider run canceled while Offered (ProviderQueued).
        let _pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).queue_delay_ms(60_000).build(&mut world).await.unwrap();
        let dp = world.open_docket("Cancel on provider");
        let spec_p = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req_p = world.rng.req_id();
        let run_p = world.submit(&dp, spec_p, &req_p).unwrap();
        world.run_until(3_000, 250, |w| w.run_row(run_p).queue.as_ref().is_some_and(|q| q.code == ReasonCode::ProviderQueued)).await.unwrap();
        crate::control::dispatch::cancel(
            &world.shared,
            &crate::control::dispatch::Submitter::Owner,
            run_p,
            crate::control::dispatch::Cancel::plain(crate::control::dispatch::Pane::Close, Some("owner cancel".into())),
        )
        .unwrap();
        let rp = world.run_row(run_p);
        let ap = world.attempts(run_p).into_iter().last().unwrap();

        // 2. Host run canceled while Offered (host worker goes dark before answering Offer -> A20 then A3w).
        let h_idx = world.add_worker("mini", 2, &["acme/api"], &[], &[]).await.unwrap();
        let h_id = world.workers[h_idx].worker_id;
        world.workers[h_idx].link.set_unreachable(true);
        let dh = world.open_docket("Cancel on host");
        let spec_h = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pin { worker: h_id, requires: BTreeSet::new() });
        let req_h = world.rng.req_id();
        let run_h = world.submit(&dh, spec_h, &req_h).unwrap();
        let _ = crate::control::dispatch::pass(&world.shared);
        assert_eq!(world.phase(run_h), Some(AttemptPhase::Offered));
        crate::control::dispatch::cancel(
            &world.shared,
            &crate::control::dispatch::Submitter::Owner,
            run_h,
            crate::control::dispatch::Cancel::plain(crate::control::dispatch::Pane::Close, Some("owner cancel".into())),
        )
        .unwrap();
        world.step(160_000).await.unwrap();
        let rh = world.run_row(run_h);
        let ah = world.attempts(run_h).into_iter().last().unwrap();

        assert_eq!((rp.status, rp.outcome), (RunStatus::Ended, Some(Outcome::Canceled)), "provider cancel must end run Canceled");
        assert_eq!((rp.status, rp.outcome), (rh.status, rh.outcome), "provider and host cancels must produce the same run outcome");
        assert_eq!((ap.phase, ap.outcome, ap.end_reason), (ah.phase, ah.outcome, ah.end_reason), "provider and host cancels must produce the same attempt end");
    }

    /// `SandboxGone { volume_kept: true }` updates the observation only,
    /// taking no transition edge (stays Running, does not take A16).
    #[tokio::test]
    async fn r2_p4_sandbox_gone_volume_kept_updates_observation_only() {
        let mut world = SimWorld::new("sandbox-gone-volume-kept", 204);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).build(&mut world).await.unwrap();
        let docket = world.open_docket("Volume kept");
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req = world.rng.req_id();
        let run = world.submit(&docket, spec, &req).unwrap();
        world.run_until(5_000, 250, |w| w.phase(run) == Some(AttemptPhase::Running)).await.unwrap();
        let name = format!("sb-{}", docket.to_ascii_lowercase());
        world.providers[pidx].queue_principal_event(Lane::Run, &EventBody::SandboxGone { sandbox: name, volume_kept: true }).unwrap();
        world.providers[pidx].exchange().await.unwrap();
        assert_eq!(world.phase(run), Some(AttemptPhase::Running), "SandboxGone(volume_kept=true) must not take A16");
        let a = world.current_attempt(run).unwrap();
        let row = world.run_row(run);
        let obs = cs::attempt_state(world.shared.lock().store.conn(), &row, &a).unwrap().observation;
        assert_eq!(obs, Observation::Unknown { reason: ReasonCode::Paused }, "observation reflects pod gone with volume kept");
    }

    /// Answering a permission prompt on a Suspended sandbox queues `Wake { sandbox }`
    /// to its provider (as `deliver_in` does).
    #[tokio::test]
    async fn r2_p6_answer_on_suspended_sandbox_queues_wake() {
        let mut world = SimWorld::new("answer-on-suspended-sandbox", 206);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).build(&mut world).await.unwrap();
        let docket = world.open_docket("Answer wakes sandbox");
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req = world.rng.req_id();
        let run = world.submit(&docket, spec, &req).unwrap();
        world.run_until(5_000, 250, |w| w.phase(run) == Some(AttemptPhase::Running)).await.unwrap();
        let sbx_name = format!("sb-{}", docket.to_ascii_lowercase());
        let a = world.current_attempt(run).unwrap();
        let b = cs::binding_of(world.shared.lock().store.conn(), a.attempt_ref()).unwrap().unwrap();
        world.providers[pidx].suspend_sandbox(&sbx_name).unwrap();
        world.run_until(3_000, 250, |w| w.phase(run) == Some(AttemptPhase::Suspended)).await.unwrap();

        let shared = world.shared.clone();
        let nonce = DeliveryId(random_id());
        let ans_task = tokio::spawn(async move {
            bindings::answer(
                &shared,
                b.binding_id,
                &bindings::AnswerRequest {
                    nonce,
                    generation: b.generation,
                    prompt: Digest::of(b"prompt"),
                    choice: crate::execution::input::AnswerChoice::Approve,
                    option: None,
                    option_label: None,
                },
                bindings::Shown::default(),
            )
            .await
        });
        // Give answer() a moment to commit the Answer + Wake commands to the outbox.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let prov_pending = cs::outbox_pending(world.shared.lock().store.conn(), &cs::provider_principal(world.providers[pidx].provider_id)).unwrap();
        ans_task.abort();
        assert!(
            prov_pending.iter().any(|c| matches!(&c.body, Command::Wake(w) if w.sandbox == sbx_name)),
            "answering a prompt on a Suspended sandbox must queue Wake to provider: {prov_pending:?}"
        );
    }

    /// Provider-sent events on a sandbox's attempt stream are refused and dropped
    /// (a provider's merged attempt stream isn't supported).
    #[tokio::test]
    async fn r2_p7_provider_attempt_stream_event_is_refused() {
        let mut world = SimWorld::new("provider-attempt-stream-event", 207);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).build(&mut world).await.unwrap();
        let docket = world.open_docket("Provider attempt stream");
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req = world.rng.req_id();
        let run = world.submit(&docket, spec, &req).unwrap();
        world.run_until(5_000, 250, |w| w.phase(run) == Some(AttemptPhase::Running)).await.unwrap();
        let a = world.current_attempt(run).unwrap();
        let raw = serde_json::to_string(&EventBody::Waiting { reason: ReasonCode::PermissionPrompt, prompt: None }).unwrap();
        let ev = WireEvent {
            stream: Stream::Attempt { attempt: a.attempt_ref() },
            seq: 1,
            event: EventId(random_id()),
            lane: Lane::Run,
            digest: Digest::of(raw.as_bytes()),
            bytes: raw,
        };
        let principal = Principal::Provider { provider: world.providers[pidx].provider_id, enrollment: 1 };
        let mut core = world.shared.lock();
        let batch = crate::control::admit::batch(&mut core, &principal, &[ev]).unwrap();
        drop(core);
        assert_eq!(batch.dropped.len(), 1, "provider attempt-stream event must be dropped: {batch:?}");
        assert_eq!(world.phase(run), Some(AttemptPhase::Running), "provider attempt-stream event must not move the attempt");
    }

    /// A Review/Build docket stays open after A19 and keeps its
    /// volume (`keep_volume == true`), while an ordinary docket closes `done` on A19
    /// and drops its volume (`keep_volume == false`), as does a pre-closed docket.
    #[tokio::test]
    async fn r2_p9_keep_volume_reads_docket_before_a19_writes() {
        let mut world = SimWorld::new("keep-volume-reads-docket", 209);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).build(&mut world).await.unwrap();
        // Review docket stays open after A19 -> keep_volume == true.
        let d_review = world.shared.lock().open(&crate::hub::Who::Hub, "Review docket stays open", serde_json::json!({ "protocol": "review" })).unwrap();
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req1 = world.rng.req_id();
        let run1 = world.submit(&d_review, spec.clone(), &req1).unwrap();
        world.run_until(5_000, 250, |w| w.phase(run1) == Some(AttemptPhase::Running)).await.unwrap();
        let a1 = world.current_attempt(run1).unwrap();
        let s1 = format!("sb-{}", d_review.to_ascii_lowercase());
        world.providers[pidx].complete_attempt(&s1, a1.attempt_ref(), Outcome::Exited, 0).unwrap();
        world.run_until(5_000, 250, |w| !w.providers[pidx].releases.is_empty()).await.unwrap();
        assert_eq!(world.providers[pidx].releases[0], (s1, true), "review docket stays open and keeps volume");

        // Ordinary docket closes `done` when its last run ends -> keep_volume == false.
        let d_ord = world.open_docket("Ordinary docket");
        let req2 = world.rng.req_id();
        let run2 = world.submit(&d_ord, spec, &req2).unwrap();
        world.run_until(5_000, 250, |w| w.phase(run2) == Some(AttemptPhase::Running)).await.unwrap();
        let a2 = world.current_attempt(run2).unwrap();
        let s2 = format!("sb-{}", d_ord.to_ascii_lowercase());
        world.providers[pidx].complete_attempt(&s2, a2.attempt_ref(), Outcome::Exited, 0).unwrap();
        world.run_until(5_000, 250, |w| w.providers[pidx].releases.len() >= 2).await.unwrap();
        assert_eq!(world.providers[pidx].releases[1], (s2, false), "ordinary docket auto-closes done and drops volume");
    }

    /// SimProvider mints `whsbx1` `exp` from its FakeClock so a 24-hour
    /// simulated run stays authenticated with zero 401s (required for P05).
    #[tokio::test]
    async fn r2_p10_24h_simulated_sandbox_run_has_no_401s() {
        let mut world = SimWorld::new("24h-simulated-sandbox-run", 210);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).build(&mut world).await.unwrap();
        let docket = world.open_docket("24h run");
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req = world.rng.req_id();
        let run = world.submit(&docket, spec, &req).unwrap();
        world.run_until(5_000, 250, |w| w.phase(run) == Some(AttemptPhase::Running)).await.unwrap();
        let sbx_name = format!("sb-{}", docket.to_ascii_lowercase());
        // 288 steps × 5 simulated minutes = 24 simulated hours (keep provider/sandbox exchanging every 5 min?
        // Actually step 15 s or 5 min: with 288 × 5 min we advance 24 h; provider/sandbox refresh on every step).
        for step in 0..288 {
            world.step(300_000).await.unwrap();
            let st = world.providers[pidx].sandboxes.get(&sbx_name).unwrap().last_status;
            assert_eq!(st, Some(StatusCode::OK), "step {step} (t={}m) must not get 401", (step + 1) * 5);
        }
        assert_eq!(world.phase(run), Some(AttemptPhase::Running), "sandbox still Running after 24 simulated hours");
    }

    /// Suspended keeps its `pool:` allocation and releases only `slot:`,
    /// so a paused sandbox still counts against `PoolOffer.max` and waking it
    /// never overcommits the pool.
    #[tokio::test]
    async fn r2_p11_paused_sandbox_keeps_pool_charge_against_max() {
        let mut world = SimWorld::new("paused-sandbox-keeps-pool", 211);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(1)).build(&mut world).await.unwrap();
        let d1 = world.open_docket("Paused pool charge a");
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req1 = world.rng.req_id();
        let run1 = world.submit(&d1, spec.clone(), &req1).unwrap();
        world.run_until(5_000, 250, |w| w.phase(run1) == Some(AttemptPhase::Running)).await.unwrap();
        let s1 = format!("sb-{}", d1.to_ascii_lowercase());
        let a1 = world.current_attempt(run1).unwrap();
        let w1 = a1.worker_id.unwrap();
        world.providers[pidx].suspend_sandbox(&s1).unwrap();
        world.run_until(3_000, 250, |w| w.phase(run1) == Some(AttemptPhase::Suspended)).await.unwrap();

        let pclass = cs::pool_class(world.providers[pidx].provider_id, "yard:rex-claude");
        let sclass = cs::slot_class(w1);
        {
            let core = world.shared.lock();
            assert_eq!(cs::charged(core.store.conn(), &sclass).unwrap(), 0, "A16 releases slot: allocation");
            assert_eq!(cs::charged(core.store.conn(), &pclass).unwrap(), 1, "A16 keeps pool: allocation charged");
        }
        // Second run must queue (NoCapacity) while run1's sandbox is paused at max 1.
        let d2 = world.open_docket("Paused pool charge b");
        let req2 = world.rng.req_id();
        let run2 = world.submit(&d2, spec, &req2).unwrap();
        world.step(1_000).await.unwrap();
        assert_eq!(world.run_row(run2).status, RunStatus::Queued, "paused sandbox still counts against pool max");
        assert_eq!(world.run_row(run2).queue.as_ref().map(|q| q.code), Some(ReasonCode::NoCapacity));

        // Wake run1 -> pool charge stays 1 (never 2).
        let b = cs::binding_of(world.shared.lock().store.conn(), a1.attempt_ref()).unwrap().unwrap();
        bindings::deliver(
            &world.shared,
            b.binding_id,
            &bindings::DeliveryRequest {
                delivery_id: DeliveryId(random_id()),
                generation: b.generation,
                kind: DeliveryKind::Message,
                text: "wake".into(),
                wait_ms: 5_000,
                steer: false,
            },
        )
        .unwrap();
        world.run_until(5_000, 250, |w| w.phase(run1) == Some(AttemptPhase::Running)).await.unwrap();
        let charged = cs::charged(world.shared.lock().store.conn(), &pclass).unwrap();
        assert_eq!(charged, 1, "pool charge remains 1 after wake");
    }

    /// An `obs_quality` flip does not bump provider `revision`, and a single
    /// UPDATE touching both `pools` and `obs_quality` raises `revision` at most once.
    #[test]
    fn r2_p12_provider_obs_flip_does_not_bump_revision_and_single_update_bumps_once() {
        let world = SimWorld::new("provider-obs-flip-does", 212);
        let core = world.shared.lock();
        let c = core.store.conn();
        let pid = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let at = crate::time::now_ms();
        c.execute(
            "INSERT INTO exec_providers (provider_id, label, kind, key, enrollment, state, grant_json, revision, obs_quality, created_at, updated_at)
             VALUES (?1, 'yard', 'yard', 'ed25519:00', 1, 'active', '{}', 1, 'unknown', ?2, ?2)",
            rusqlite::params![pid, at],
        )
        .unwrap();
        // Single UPDATE changing both `pools` and `obs_quality` raises revision from 1 -> 2 (NOT 3).
        c.execute("UPDATE exec_providers SET pools = '[]', obs_quality = 'current', updated_at = ?2 WHERE provider_id = ?1", rusqlite::params![pid, at]).unwrap();
        let rev1: i64 = c.query_row("SELECT revision FROM exec_providers WHERE provider_id = ?1", [pid], |r| r.get(0)).unwrap();
        assert_eq!(rev1, 2, "single UPDATE changing pools + obs_quality must raise revision at most once");
        let ch_before: i64 = c.query_row("SELECT COUNT(*) FROM exec_changes WHERE subject = ?1", [format!("provider:{pid}")], |r| r.get(0)).unwrap();

        // Flipping `obs_quality` alone must NOT raise revision, while still emitting a change row.
        c.execute("UPDATE exec_providers SET obs_quality = 'unreachable', updated_at = ?2 WHERE provider_id = ?1", rusqlite::params![pid, at]).unwrap();
        let rev2: i64 = c.query_row("SELECT revision FROM exec_providers WHERE provider_id = ?1", [pid], |r| r.get(0)).unwrap();
        assert_eq!(rev2, 2, "obs_quality flip alone must not bump provider revision");
        let ch_after: i64 = c.query_row("SELECT COUNT(*) FROM exec_changes WHERE subject = ?1", [format!("provider:{pid}")], |r| r.get(0)).unwrap();
        assert_eq!(ch_after, ch_before + 1, "obs_quality flip still emits a feed change row");
    }

    fn attempt_allocs(world: &SimWorld, me: AttemptRef) -> i64 {
        world
            .shared
            .lock()
            .store
            .conn()
            .query_row("SELECT COUNT(*) FROM exec_allocations WHERE run_id = ?1 AND n = ?2 AND state IN ('provisional', 'claimed')", rusqlite::params![me.run.hex(), me.n], |r| {
                r.get(0)
            })
            .unwrap()
    }

    /// The provider stays linked while the sandbox never registers. The
    /// provider-link grace ends at `execution.sandbox_start_after` (default 600 s),
    /// and the attempt is withdrawn within the allowance plus one pass with its
    /// `slot:` and `pool:` allocations released.
    #[tokio::test]
    async fn r3_p1a_sandbox_never_registers_ends_within_start_allowance() {
        let mut world = SimWorld::new("sandbox-never-registers-ends", 301);
        seed_default_bundle(&world);
        let _pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).sandbox_register_delay_ms(1_000_000_000).build(&mut world).await.unwrap();
        let docket = world.open_docket("Sandbox never registers");
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req = world.rng.req_id();
        let run = world.submit(&docket, spec, &req).unwrap();
        world.run_until(5_000, 250, |w| w.phase(run) == Some(AttemptPhase::Reserved)).await.unwrap();
        let a1_ref = world.attempts(run)[0].attempt_ref();
        // Before 600 s, provider link keeps it alive.
        for _ in 0..55 {
            world.step(10_000).await.unwrap();
        }
        assert_eq!(world.attempts(run)[0].phase, AttemptPhase::Reserved, "stays Reserved inside sandbox_start_after grace");
        // Advance past 600 s + one pass -> attempt 1 ends via A3w and releases allocations.
        for _ in 0..6 {
            world.step(10_000).await.unwrap();
        }
        let a1 = &world.attempts(run)[0];
        assert_eq!(a1.phase, AttemptPhase::Ended, "unregistered sandbox attempt must end within sandbox_start_after + one pass");
        assert_eq!(a1.outcome, Some(Outcome::NotStarted));
        assert_eq!(attempt_allocs(&world, a1_ref), 0, "attempt 1 slot: and pool: allocations must be released");
    }

    /// A sandbox that registered BEFORE `CapacityReserved` and then died
    /// (never exchanged again) is withdrawn within `sandbox_start_after`; and one
    /// that registered before A2, exchanged once after A2, then died is judged by
    /// its own link immediately and withdrawn within `stale_after + withdraw_after`.
    #[tokio::test]
    async fn r3_p1b_sandbox_registered_before_a2_then_dies_is_withdrawn() {
        let mut world = SimWorld::new("sandbox-registered-before-a2", 302);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).build(&mut world).await.unwrap();
        let docket = world.open_docket("Registered before reserve");
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req = world.rng.req_id();
        let run = world.submit(&docket, spec.clone(), &req).unwrap();
        let _ = crate::control::dispatch::pass(&world.shared);
        world.providers[pidx].exchange().await.unwrap();
        let q = world.providers[pidx].queued_offers.remove(0);
        let name = format!("sb-{}", q.affinity_key.to_ascii_lowercase());
        let seed = world.providers[pidx].rng.seed32();
        let sbx = SimSandbox::new(world.providers[pidx].provider_id, name.clone(), seed).unwrap();
        let (worker, rk) = (sbx.worker_id, sbx.receipt_key());
        world.providers[pidx].sandboxes.insert(name.clone(), sbx);
        // Sandbox registers before A2 lands.
        world.providers[pidx].drive_sandbox(&name).await.unwrap();
        world.clock.advance(1_000);
        world.providers[pidx]
            .queue_principal_event(Lane::Run, &EventBody::CapacityReserved { offer: q.offer, sandbox: name.clone(), worker, receipt_key: rk, receipt_pubkey: None })
            .unwrap();
        world.providers[pidx].exchange().await.unwrap();
        assert_eq!(world.phase(run), Some(AttemptPhase::Reserved));
        let a1_ref = world.attempts(run)[0].attempt_ref();
        // Sandbox dies immediately after A2 without exchanging again.
        world.providers[pidx].sandboxes.get_mut(&name).unwrap().suspended = true;
        for _ in 0..61 {
            world.step(10_000).await.unwrap();
        }
        let a1 = &world.attempts(run)[0];
        assert_eq!(a1.phase, AttemptPhase::Ended, "sandbox registered before A2 then dead must end within sandbox_start_after");
        assert_eq!(attempt_allocs(&world, a1_ref), 0, "allocations released");

        // Sub-case 2: sandbox registered before A2, exchanges ONCE after A2, then dies -> withdrawn at ~150 s (not 600 s).
        let mut world2 = SimWorld::new("sandbox-registered-before-a2-2", 303);
        seed_default_bundle(&world2);
        let pidx2 = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).build(&mut world2).await.unwrap();
        world2.providers[pidx2].hold_activation = true;
        let docket2 = world2.open_docket("Registered before reserve 2");
        let req2 = world2.rng.req_id();
        let run2 = world2.submit(&docket2, spec, &req2).unwrap();
        let _ = crate::control::dispatch::pass(&world2.shared);
        world2.providers[pidx2].exchange().await.unwrap();
        let q2 = world2.providers[pidx2].queued_offers.remove(0);
        let name2 = format!("sb-{}", q2.affinity_key.to_ascii_lowercase());
        let seed2 = world2.providers[pidx2].rng.seed32();
        let sbx2 = SimSandbox::new(world2.providers[pidx2].provider_id, name2.clone(), seed2).unwrap();
        let (worker2, rk2) = (sbx2.worker_id, sbx2.receipt_key());
        world2.providers[pidx2].sandboxes.insert(name2.clone(), sbx2);
        // Register before A2.
        world2.providers[pidx2].drive_sandbox(&name2).await.unwrap();
        world2.clock.advance(1_000);
        world2.providers[pidx2]
            .queue_principal_event(Lane::Run, &EventBody::CapacityReserved { offer: q2.offer, sandbox: name2.clone(), worker: worker2, receipt_key: rk2, receipt_pubkey: None })
            .unwrap();
        world2.providers[pidx2].exchange().await.unwrap();
        // Exchange once after A2 (without re-registering), then die before binding.
        world2.clock.advance(1_000);
        world2.providers[pidx2].drive_sandbox(&name2).await.unwrap();
        world2.providers[pidx2].sandboxes.get_mut(&name2).unwrap().suspended = true;
        // 160 s is past stale_after + withdraw_after (150 s) and well below 600 s.
        for _ in 0..16 {
            world2.step(10_000).await.unwrap();
        }
        let a2 = &world2.attempts(run2)[0];
        assert_eq!(a2.phase, AttemptPhase::Ended, "any authenticated exchange after A2 counts as registering -> withdrawn at 150 s");
    }

    /// Canceling a Reserved attempt whose sandbox never registers moves
    /// it to Stopping and ends it through A3w as `canceled` once `sandbox_start_after`
    /// elapses, releasing slot and pool charges.
    #[tokio::test]
    async fn r3_p1c_cancel_while_reserved_unregistered_ends_canceled_within_allowance() {
        let mut world = SimWorld::new("cancel-while-reserved-unregistered", 304);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).sandbox_register_delay_ms(1_000_000_000).build(&mut world).await.unwrap();
        let docket = world.open_docket("Cancel while reserved");
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req = world.rng.req_id();
        let run = world.submit(&docket, spec, &req).unwrap();
        world.run_until(5_000, 250, |w| w.phase(run) == Some(AttemptPhase::Reserved)).await.unwrap();
        let a1_ref = world.attempts(run)[0].attempt_ref();
        crate::control::dispatch::cancel(
            &world.shared,
            &crate::control::dispatch::Submitter::Owner,
            run,
            crate::control::dispatch::Cancel::plain(crate::control::dispatch::Pane::Close, None),
        )
        .unwrap();
        assert_eq!(world.phase(run), Some(AttemptPhase::Stopping));
        for _ in 0..61 {
            world.step(10_000).await.unwrap();
        }
        let a1 = &world.attempts(run)[0];
        assert_eq!(a1.phase, AttemptPhase::Ended, "Stopping on unregistered sandbox must end via A3w past allowance");
        assert_eq!(a1.outcome, Some(Outcome::Canceled));
        assert_eq!(world.run_row(run).status, RunStatus::Ended);
        assert_eq!(world.run_row(run).outcome, Some(Outcome::Canceled));
        assert_eq!(attempt_allocs(&world, a1_ref), 0, "slot: and pool: allocations released");
        let pclass = cs::pool_class(world.providers[pidx].provider_id, "yard:rex-claude");
        assert_eq!(cs::charged(world.shared.lock().store.conn(), &pclass).unwrap(), 0, "pool charge is 0");
    }

    /// `CapacityReserved` naming a sandbox whose row is `revoked` or
    /// `quarantined` after the upsert is refused via A3 with `ReleaseOffer` and
    /// requeue; and `withdraw_with` immediately treats a revoked or quarantined
    /// sandbox row as gone even before the sandbox registers.
    #[tokio::test]
    async fn r3_p1d_s2_reserved_onto_revoked_or_quarantined_sandbox_row_refused_and_withdrawn() {
        for (i, state) in ["revoked", "quarantined"].iter().enumerate() {
            let mut world = SimWorld::new(&format!("reserved-onto-revoked-or-{i}"), 305 + i as u64);
            seed_default_bundle(&world);
            let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).queue_delay_ms(1_000_000_000).build(&mut world).await.unwrap();
            let provider = world.providers[pidx].provider_id;
            let sbx = "sb-bad";
            let w = enroll::sandbox_worker(provider, sbx);
            let k1 = Key::from_seed("k1", &[7u8; 32]).unwrap();
            let at = crate::time::now_ms();
            providers::upsert_sandbox_worker(world.shared.lock().store.conn(), provider, sbx, w, Some(&k1.keyid()), k1.pubkey_base64().as_deref(), None, &at).unwrap();
            world.shared.lock().store.conn().execute("UPDATE exec_workers SET state = ?2 WHERE worker_id = ?1", rusqlite::params![w.hex(), state]).unwrap();

            let docket = world.open_docket(&format!("Reserved onto {state} row"));
            let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
            let req = world.rng.req_id();
            let run = world.submit(&docket, spec, &req).unwrap();
            world.run_until(3_000, 250, |w| !w.providers[pidx].queued_offers.is_empty()).await.unwrap();
            let q = world.providers[pidx].queued_offers.remove(0);
            world.providers[pidx]
                .queue_principal_event(
                    Lane::Run,
                    &EventBody::CapacityReserved { offer: q.offer, sandbox: sbx.into(), worker: w, receipt_key: k1.keyid(), receipt_pubkey: k1.pubkey_base64() },
                )
                .unwrap();
            world.providers[pidx].exchange().await.unwrap();

            let a1 = &world.attempts(run)[0];
            assert_eq!(a1.phase, AttemptPhase::Ended, "A2 onto {state} sandbox row must be refused via A3");
            assert_eq!(a1.outcome, Some(Outcome::NotStarted));
            assert_eq!(attempt_allocs(&world, a1.attempt_ref()), 0, "allocations released after refused A2");
            let pending = cs::outbox_pending(world.shared.lock().store.conn(), &cs::provider_principal(provider)).unwrap();
            let rel_sent = world.providers[pidx].released_offers.contains(&q.offer) || pending.iter().any(|c| matches!(&c.body, Command::ReleaseOffer(ro) if ro.offer == q.offer));
            assert!(rel_sent, "provider must receive ReleaseOffer when A2 onto {state} row is refused");
            assert_eq!(world.run_row(run).status, RunStatus::Queued, "run requeues after refused A2");

            // Also verify withdraw_with treats a Reserved attempt whose sandbox row is
            // later quarantined/revoked as gone immediately (even inside start_after).
            let mut world2 = SimWorld::new(&format!("reserved-onto-revoked-or-w-{i}"), 308 + i as u64);
            seed_default_bundle(&world2);
            let _pidx2 = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).sandbox_register_delay_ms(1_000_000_000).build(&mut world2).await.unwrap();
            let d2 = world2.open_docket(&format!("Withdraw from {state} row"));
            let spec2 = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
            let req2 = world2.rng.req_id();
            let run2 = world2.submit(&d2, spec2, &req2).unwrap();
            world2.run_until(5_000, 250, |w| w.phase(run2) == Some(AttemptPhase::Reserved)).await.unwrap();
            let a_res = world2.attempts(run2)[0].clone();
            let wid = a_res.worker_id.unwrap();
            world2.shared.lock().store.conn().execute("UPDATE exec_workers SET state = ?2 WHERE worker_id = ?1", rusqlite::params![wid.hex(), state]).unwrap();
            let moved = {
                let mut core = world2.shared.lock();
                let clock = core.clock.clone();
                crate::control::dispatch::withdraw(&mut core, clock.as_ref()).unwrap()
            };
            assert!(moved.contains(&run2), "withdraw_with must immediately withdraw Reserved attempt on {state} sandbox row");
            assert_eq!(world2.attempts(run2)[0].phase, AttemptPhase::Ended);
            assert_eq!(attempt_allocs(&world2, a_res.attempt_ref()), 0);
        }
    }

    /// After `SandboxGone { volume_kept: false }`, a recreated
    /// sandbox with a new receipt key has its row reactivated at enrollment 2.
    /// It registers with enrollment 1 (all a fresh pod knows), learns enrollment 2
    /// from the signed Welcome, exchanges at enrollment 2, and completes with a
    /// verified DSSE receipt signed at enrollment 2.
    #[tokio::test]
    async fn r3_p2_recreated_sandbox_learns_raised_enrollment_from_welcome() {
        let mut world = SimWorld::new("recreated-sandbox-learns-raised", 310);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).build(&mut world).await.unwrap();
        let docket = world.shared.lock().open(&crate::hub::Who::Hub, "Recreated sandbox review", serde_json::json!({ "protocol": "review" })).unwrap();
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req1 = world.rng.req_id();
        let run1 = world.submit(&docket, spec.clone(), &req1).unwrap();
        world.run_until(5_000, 250, |w| w.phase(run1) == Some(AttemptPhase::Running)).await.unwrap();
        let name = format!("sb-{}", docket.to_ascii_lowercase());
        let a1 = world.current_attempt(run1).unwrap();
        world.providers[pidx].complete_attempt(&name, a1.attempt_ref(), Outcome::Exited, 0).unwrap();
        world.run_until(5_000, 250, |w| w.run_row(run1).status == RunStatus::Ended).await.unwrap();

        // Volume deleted -> row revoked at enrollment 1.
        world.providers[pidx].delete_volume(&name, true).unwrap();
        world.step(1_000).await.unwrap();
        let wid = enroll::sandbox_worker(world.providers[pidx].provider_id, &name);
        let row_gone = cs::worker(world.shared.lock().store.conn(), wid).unwrap().unwrap();
        assert_eq!(row_gone.state, "revoked");
        assert_eq!(row_gone.enrollment, 1);

        // Next run recreates the sandbox with a new key; a fresh pod names
        // enrollment 0 ("tell me") before Welcome.
        let req2 = world.rng.req_id();
        let run2 = world.submit(&docket, spec, &req2).unwrap();
        world.run_until(3_000, 100, |w| matches!(w.phase(run2), Some(AttemptPhase::Reserved | AttemptPhase::Preparing | AttemptPhase::Running))).await.unwrap();
        {
            let sbx = world.providers[pidx].sandboxes.get_mut(&name).unwrap();
            sbx.enrollment = 0;
            sbx.header = None;
        }
        world.run_until(10_000, 250, |w| w.phase(run2) == Some(AttemptPhase::Running)).await.unwrap();
        assert_eq!(world.providers[pidx].sandboxes[&name].enrollment, 2, "recreated sandbox must adopt enrollment 2 from Welcome");
        assert_eq!(cs::worker(world.shared.lock().store.conn(), wid).unwrap().unwrap().enrollment, 2);

        // Complete run2 with DSSE receipt at the learned enrollment 2.
        let a2 = world.current_attempt(run2).unwrap();
        world.providers[pidx].complete_attempt(&name, a2.attempt_ref(), Outcome::Exited, 0).unwrap();
        world.run_until(5_000, 250, |w| w.run_row(run2).status == RunStatus::Ended).await.unwrap();
        assert_eq!(world.run_row(run2).outcome, Some(Outcome::Exited));
    }

    /// While a provider holds 1 unbound offer, register-before-reserve
    /// creates at most 1 unassigned sandbox row, and rejected ghost names do not insert
    /// per-name entries into `Links.seen`.
    #[tokio::test]
    async fn r3_s1_sandbox_rows_bounded_by_unbound_offers_and_no_seen_growth() {
        let mut world = SimWorld::new("sandbox-rows-bounded-by", 311);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).queue_delay_ms(600_000).build(&mut world).await.unwrap();
        let provider = world.providers[pidx].provider_id;
        let docket = world.open_docket("Bounded sandbox rows");
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req = world.rng.req_id();
        let _run = world.submit(&docket, spec, &req).unwrap();
        let _ = crate::control::dispatch::pass(&world.shared);

        let mut ok_count = 0usize;
        let mut rejected_workers = Vec::new();
        for i in 0..15 {
            let name = format!("ghost-{i:03}");
            let wid = enroll::sandbox_worker(provider, &name);
            let boot = BootId(random_id());
            let cred = world.providers[pidx].mint_credential(&name, boot, SIM_CRED_TTL_S);
            let reg = Register {
                v: wire::PROTOCOL_MAJOR,
                minor_min: 0,
                minor_max: wire::PROTOCOL_MINOR,
                control: world.providers[pidx].control,
                principal: Principal::Worker { worker: wid, enrollment: 1 },
                boot,
                capabilities: None,
                pools: vec![],
                inventory: Inventory {
                    revision: 1,
                    base: None,
                    runtimes: vec![],
                    reservations: vec![],
                    launches: vec![],
                    capacity: CapacityNow { slots_total: 1, slots_free: 1, unmanaged_agents: 0, disk_free_mb: 32_768, draining: false },
                    subagents: vec![],
                },
                cursors: Cursors { commands_acked: 0, written: vec![] },
                config_report: None,
            };
            let (st, _) =
                post_raw(world.shared.clone(), "/worker/v1/register", vec![("authorization".into(), format!("Bearer {cred}"))], serde_json::to_vec(&reg).unwrap()).await.unwrap();
            if st == StatusCode::OK {
                ok_count += 1;
            } else {
                rejected_workers.push(wid);
            }
        }
        let rows: i64 = world.shared.lock().store.conn().query_row("SELECT COUNT(*) FROM exec_workers WHERE provider_id = ?1", [provider.hex()], |r| r.get(0)).unwrap();
        assert_eq!(ok_count, 1, "at most one register-before-reserve per unbound offer");
        assert_eq!(rows, 1, "at most one sandbox row per unbound offer");
        let links = world.shared.lock().workers.clone();
        for wid in rejected_workers {
            assert!(!links.has_seen_worker(wid), "nonexistent sandbox row must not allocate a Links.seen entry");
        }
    }

    /// A worker/sandbox principal cannot send provider-only
    /// events (`Capacity*`, `Sandbox*`) and cannot touch another provider's offer
    /// deadline or reservation tracking.
    #[tokio::test]
    async fn r3_s3_worker_principal_cannot_send_provider_only_events() {
        let mut world = SimWorld::new("worker-principal-cannot-send", 312);
        seed_default_bundle(&world);
        let pidx_a = SimProviderBuilder::new("yarda", "rex-claude").max(Some(4)).queue_delay_ms(600_000).build(&mut world).await.unwrap();
        let pidx_b = SimProviderBuilder::new("yardb", "rex-claude").max(Some(4)).build(&mut world).await.unwrap();
        let da = world.open_docket("Provider-only events A");
        let spec_a = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yarda:rex-claude".into(), requires: BTreeSet::new() });
        let req_a = world.rng.req_id();
        let run_a = world.submit(&da, spec_a, &req_a).unwrap();

        // Start a real sandbox on provider B so it has an active session.
        let db = world.open_docket("Provider-only events B");
        let spec_b = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yardb:rex-claude".into(), requires: BTreeSet::new() });
        let req_b = world.rng.req_id();
        let run_b = world.submit(&db, spec_b, &req_b).unwrap();
        world.run_until(5_000, 250, |w| w.phase(run_b) == Some(AttemptPhase::Running)).await.unwrap();
        let sbx_b = format!("sb-{}", db.to_ascii_lowercase());
        let wb = world.providers[pidx_b].sandboxes[&sbx_b].worker_id;
        let rk = world.providers[pidx_b].sandboxes[&sbx_b].receipt_key();
        let _ = pidx_a;

        // Now capture provider A's live unbound offer and give it a short deadline.
        let _ = crate::control::dispatch::pass(&world.shared);
        let a_att = world.current_attempt(run_a).unwrap();
        assert_eq!(a_att.phase, AttemptPhase::Offered);
        let offer_a = a_att.offer_id.unwrap();
        let links = world.shared.lock().workers.clone();
        links.set_offer_deadline(a_att.attempt_ref(), 5);
        let before_deadline = links.offer_deadline(a_att.attempt_ref()).unwrap();

        // Sandbox B sends every provider-only event on its principal stream.
        for body in [
            EventBody::CapacityQueued { offer: offer_a, position: Some(1) },
            EventBody::CapacityReserved { offer: offer_a, sandbox: sbx_b.clone(), worker: wb, receipt_key: rk, receipt_pubkey: None },
            EventBody::CapacityDeclined { offer: offer_a, reason: ReasonCode::NoCapacity },
            EventBody::SandboxSuspended { sandbox: sbx_b.clone() },
            EventBody::SandboxResumed { sandbox: sbx_b.clone() },
            EventBody::SandboxGone { sandbox: sbx_b.clone(), volume_kept: false },
        ] {
            world.providers[pidx_b].sandboxes.get_mut(&sbx_b).unwrap().queue_principal_event(Lane::Run, &body).unwrap();
        }
        world.providers[pidx_b].drive_sandbox(&sbx_b).await.unwrap();

        let disps: Vec<String> = {
            let core = world.shared.lock();
            let mut st = core.store.conn().prepare("SELECT disposition FROM exec_events WHERE principal = ?1 AND stream = 'principal' ORDER BY seq").unwrap();
            st.query_map([cs::worker_principal(wb)], |r| r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
        };
        assert_eq!(disps.len(), 6, "all 6 provider-only events should be logged");
        assert!(disps.iter().all(|d| d == "refused"), "every provider-only event from a worker principal must be refused, got {disps:?}");
        assert_eq!(links.offer_deadline(a_att.attempt_ref()), Some(before_deadline), "foreign offer deadline must not be renewed by a worker principal");
        assert_eq!(links.sandbox_reserved_at(a_att.attempt_ref()), None, "foreign offer must not gain sandbox_reserved_at from a worker principal");
    }

    /// If the revoked provider's one signed 200 carrying
    /// `[ReleaseSandbox..., Revoke]` is lost in flight, its retry gets a final
    /// `401 {"refusal":"revoked"}`, and the provider treats that as "release
    /// every sandbox".
    #[tokio::test]
    async fn r3_s4_lost_revoke_200_reply_releases_all_sandboxes_on_final_401() {
        let mut world = SimWorld::new("lost-revoke-200-reply", 313);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).build(&mut world).await.unwrap();
        let d1 = world.open_docket("Lost revoke reply a");
        let d2 = world.open_docket("Lost revoke reply b");
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req1 = world.rng.req_id();
        let req2 = world.rng.req_id();
        let run1 = world.submit(&d1, spec.clone(), &req1).unwrap();
        let run2 = world.submit(&d2, spec, &req2).unwrap();
        world.run_until(5_000, 250, |w| w.phase(run1) == Some(AttemptPhase::Running) && w.phase(run2) == Some(AttemptPhase::Running)).await.unwrap();
        let s1 = format!("sb-{}", d1.to_ascii_lowercase());
        let s2 = format!("sb-{}", d2.to_ascii_lowercase());

        // Revoke the provider, then drop its one signed 200 reply.
        let rev = cs::provider(world.shared.lock().store.conn(), world.providers[pidx].provider_id).unwrap().unwrap().revision;
        providers::command(
            &world.shared,
            "yard",
            &providers::ProviderCommand {
                command_id: CommandId(random_id()),
                action: enroll::WorkerAction::Revoke,
                expected_revision: rev,
                reason: Some("lost reply".into()),
                grant: None,
            },
        )
        .unwrap();
        world.shared.lock().workers.clone().faults().drop_replies = 1;

        // First exchange: reply lost (503). Second exchange: final 401 `revoked`.
        let _ = world.providers[pidx].exchange().await;
        assert!(!world.providers[pidx].revoked, "first exchange reply was dropped");
        let _ = world.providers[pidx].exchange().await;

        assert!(world.providers[pidx].revoked, "provider must mark itself revoked on final 401 revoked");
        assert!(world.providers[pidx].releases.contains(&(s1.clone(), false)), "sandbox 1 released on final 401 revoked");
        assert!(world.providers[pidx].releases.contains(&(s2.clone(), false)), "sandbox 2 released on final 401 revoked");
        assert!(world.providers[pidx].sandboxes[&s1].gone && world.providers[pidx].sandboxes[&s2].gone, "all sandboxes marked gone");
    }

    /// An owner's `wh workers revoke` on a sandbox row sticks permanently:
    /// `upsert_sandbox_worker` never reactivates it even with a brand-new receipt key,
    /// and the CLI revoke summary tells the owner the provider must use a new name.
    #[tokio::test]
    async fn r3_s6_owner_revoked_sandbox_sticks_even_with_new_key_and_cli_says_new_name() {
        let mut world = SimWorld::new("owner-revoked-sandbox-sticks", 314);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).build(&mut world).await.unwrap();
        let provider = world.providers[pidx].provider_id;
        let docket = world.open_docket("Owner-revoked sandbox");
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req1 = world.rng.req_id();
        let run1 = world.submit(&docket, spec.clone(), &req1).unwrap();
        world.run_until(5_000, 250, |w| w.phase(run1) == Some(AttemptPhase::Running)).await.unwrap();
        let name = format!("sb-{}", docket.to_ascii_lowercase());
        let wid = enroll::sandbox_worker(provider, &name);

        // Owner revokes the sandbox worker row directly (`wh workers revoke`).
        let enr = cs::worker(world.shared.lock().store.conn(), wid).unwrap().unwrap().enrollment;
        enroll::command(
            &world.shared,
            &wid.hex(),
            &enroll::WorkerCommand {
                command_id: CommandId(random_id()),
                action: enroll::WorkerAction::Revoke,
                expected_enrollment: enr,
                reason: Some("owner revoked sandbox".into()),
                grant: None,
            },
        )
        .unwrap();
        assert_eq!(cs::worker(world.shared.lock().store.conn(), wid).unwrap().unwrap().state, "revoked");

        // Provider tries to reuse the same sandbox name with a BRAND NEW receipt key.
        let fresh_key = Key::from_seed("fresh", &[99u8; 32]).unwrap();
        let at = crate::time::now_ms();
        providers::upsert_sandbox_worker(world.shared.lock().store.conn(), provider, &name, wid, Some(&fresh_key.keyid()), fresh_key.pubkey_base64().as_deref(), None, &at)
            .unwrap();
        let after = cs::worker(world.shared.lock().store.conn(), wid).unwrap().unwrap();
        assert_eq!(after.state, "revoked", "owner-revoked sandbox row must never reactivate even with a new key");
        assert_eq!(after.enrollment, enr, "owner-revoked sandbox row must not bump enrollment");

        // And a CapacityReserved naming that owner-revoked sandbox with a new key is refused via A3.
        world.providers[pidx].queue_delay_ms = 1_000_000_000;
        let d2 = world.open_docket("Owner-revoked sandbox b");
        let req2 = world.rng.req_id();
        let run2 = world.submit(&d2, spec, &req2).unwrap();
        world.run_until(3_000, 250, |w| !w.providers[pidx].queued_offers.is_empty()).await.unwrap();
        let q = world.providers[pidx].queued_offers.remove(0);
        world.providers[pidx]
            .queue_principal_event(
                Lane::Run,
                &EventBody::CapacityReserved { offer: q.offer, sandbox: name.clone(), worker: wid, receipt_key: fresh_key.keyid(), receipt_pubkey: fresh_key.pubkey_base64() },
            )
            .unwrap();
        world.providers[pidx].exchange().await.unwrap();
        assert_eq!(world.attempts(run2)[0].phase, AttemptPhase::Ended, "CapacityReserved onto owner-revoked sandbox must be refused via A3");

        // Verify the CLI revoke text for a sandbox worker mentions using a new sandbox name.
        let msg = crate::runs_cli::worker_command_done_text("revoke", &serde_json::json!({ "kind": "sandbox", "label": format!("yard:{name}") }));
        assert!(msg.to_ascii_lowercase().contains("new sandbox name"), "CLI revoke message for sandbox must tell provider to use a new sandbox name, got: {msg}");
    }

    /// An ordinary docket auto-closes `done` when its last run
    /// ends and releases its sandbox volume (`keep_volume: false`) at once with NO
    /// manual `set`; a Review docket stays open after its run (`keep_volume: true`)
    /// and releases (`keep_volume: false`) when later closed or dropped (including a
    /// direct staged drop inside `core.commit`).
    #[tokio::test]
    async fn r3_p3_kept_volume_released_when_docket_closes_or_drops() {
        let mut world = SimWorld::new("kept-volume-released-when", 315);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).build(&mut world).await.unwrap();
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });

        // 1. Ordinary docket: A19 auto-closes `done` -> volume released (`keep_volume: false`) with NO manual `set`.
        let d_ord = world.open_docket("Ordinary auto-close");
        let req0 = world.rng.req_id();
        let run0 = world.submit(&d_ord, spec.clone(), &req0).unwrap();
        world.run_until(5_000, 250, |w| w.phase(run0) == Some(AttemptPhase::Running)).await.unwrap();
        let s_ord = format!("sb-{}", d_ord.to_ascii_lowercase());
        let a0 = world.current_attempt(run0).unwrap();
        world.providers[pidx].complete_attempt(&s_ord, a0.attempt_ref(), Outcome::Exited, 0).unwrap();
        world.run_until(5_000, 250, |w| w.run_row(run0).status == RunStatus::Ended).await.unwrap();
        world.step(500).await.unwrap();
        assert_eq!(world.shared.lock().store.state(&d_ord).unwrap().map(|s| s.status.clone()), Some("done".into()));
        assert!(
            world.providers[pidx].releases.contains(&(s_ord.clone(), false)),
            "ordinary docket auto-closed by A19 must release volume (keep_volume=false) with no manual set, got {:?}",
            world.providers[pidx].releases
        );

        // 2. Review dockets: stay open after run end (`keep_volume: true`), then release on close/drop.
        for (i, target_status) in ["done", "dropped"].iter().enumerate() {
            let docket = world.shared.lock().open(&crate::hub::Who::Hub, &format!("Review {target_status} {i}"), serde_json::json!({ "protocol": "review" })).unwrap();
            let req = world.rng.req_id();
            let run = world.submit(&docket, spec.clone(), &req).unwrap();
            world.run_until(5_000, 250, |w| w.phase(run) == Some(AttemptPhase::Running)).await.unwrap();
            let name = format!("sb-{}", docket.to_ascii_lowercase());
            let a = world.current_attempt(run).unwrap();
            world.providers[pidx].complete_attempt(&name, a.attempt_ref(), Outcome::Exited, 0).unwrap();
            world.run_until(5_000, 250, |w| w.run_row(run).status == RunStatus::Ended).await.unwrap();
            world.step(500).await.unwrap();
            assert!(world.providers[pidx].releases.contains(&(name.clone(), true)), "review docket keeps volume after run end");
            assert!(!world.providers[pidx].releases.contains(&(name.clone(), false)), "review docket volume not dropped before close/drop");

            if *target_status == "done" {
                world.shared.lock().append(&docket, "set", &crate::hub::Who::Owner, None, serde_json::json!({ "status": "done" })).unwrap();
            } else {
                // Direct staged `set { status: "dropped" }` inside `core.commit` (as `start.rs:1167` does).
                world
                    .shared
                    .lock()
                    .commit(&[crate::hub::Who::Hub], |tx, s| {
                        let set = s.sign(tx, &docket, "set", &crate::hub::Who::Hub, None, serde_json::json!({ "status": "dropped" }), Vec::new())?;
                        tx.append_staged(&set)?;
                        Ok(())
                    })
                    .unwrap();
            }
            world.step(500).await.unwrap();
            assert!(
                world.providers[pidx].releases.contains(&(name.clone(), false)),
                "setting review docket to {target_status} must send ReleaseSandbox{{keep_volume:false}} for idle sandbox {name}"
            );
        }
    }

    /// Canceling an already-canceled provider-queued run is an
    /// idempotent 200 no-op, not 409 `already_ended`.
    #[tokio::test]
    async fn r3_p4_cancel_already_canceled_provider_queued_run_is_idempotent_200() {
        let mut world = SimWorld::new("cancel-already-canceled-provider", 316);
        seed_default_bundle(&world);
        let _pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).queue_delay_ms(60_000).build(&mut world).await.unwrap();
        let docket = world.open_docket("Cancel twice");
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req = world.rng.req_id();
        let run = world.submit(&docket, spec, &req).unwrap();
        world.run_until(3_000, 250, |w| w.run_row(run).queue.as_ref().is_some_and(|q| q.code == ReasonCode::ProviderQueued)).await.unwrap();

        let first = crate::control::dispatch::cancel(
            &world.shared,
            &crate::control::dispatch::Submitter::Owner,
            run,
            crate::control::dispatch::Cancel::plain(crate::control::dispatch::Pane::Close, Some("first".into())),
        )
        .unwrap();
        assert_eq!(first.status, RunStatus::Ended);
        assert_eq!(first.outcome, Some(Outcome::Canceled));

        // A second cancel (a no-op) must succeed with the run, not 409 AlreadyEnded.
        let second = crate::control::dispatch::cancel(
            &world.shared,
            &crate::control::dispatch::Submitter::Owner,
            run,
            crate::control::dispatch::Cancel::plain(crate::control::dispatch::Pane::Close, None),
        );
        assert!(second.is_ok(), "second cancel of provider-queued canceled run must be a 200 no-op, got: {second:?}");
        let st2 = second.unwrap();
        assert_eq!(st2.status, RunStatus::Ended);
        assert_eq!(st2.outcome, Some(Outcome::Canceled));
    }

    /// `sandbox_reserved_at` and `offer_deadlines` are cleared on bind/end/cancel/new-boot,
    /// and `void_unused_provider` notifies `runs.changed` and clears `offer_queued`.
    #[tokio::test]
    async fn r3_p5_offer_tracking_cleared_and_void_unused_provider_notifies() {
        let mut world = SimWorld::new("offer-tracking-cleared-and", 317);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).build(&mut world).await.unwrap();
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });

        // Part A: once a sandbox attempt binds & reaches Running, its sandbox_reserved_at & offer_deadline are cleared.
        let d1 = world.open_docket("Offer tracking a");
        let req1 = world.rng.req_id();
        let run1 = world.submit(&d1, spec.clone(), &req1).unwrap();
        world.run_until(5_000, 250, |w| w.phase(run1) == Some(AttemptPhase::Running)).await.unwrap();
        let a1 = world.current_attempt(run1).unwrap().attempt_ref();
        let links = world.shared.lock().workers.clone();
        assert_eq!(links.sandbox_reserved_at(a1), None, "sandbox_reserved_at must be cleared once attempt leaves Reserved/Preparing");
        assert_eq!(links.offer_deadline(a1), None, "offer_deadline must be cleared once attempt moves past Offered");

        // Part B: canceling a provider-queued offer clears offer_deadline and offer_queued.
        world.providers[pidx].queue_delay_ms = 60_000;
        let d2 = world.open_docket("Offer tracking b");
        let req2 = world.rng.req_id();
        let run2 = world.submit(&d2, spec.clone(), &req2).unwrap();
        world.run_until(3_000, 250, |w| w.run_row(run2).queue.as_ref().is_some_and(|q| q.code == ReasonCode::ProviderQueued)).await.unwrap();
        let a2 = world.current_attempt(run2).unwrap().attempt_ref();
        assert!(links.offer_deadline(a2).is_some());
        crate::control::dispatch::cancel(
            &world.shared,
            &crate::control::dispatch::Submitter::Owner,
            run2,
            crate::control::dispatch::Cancel::plain(crate::control::dispatch::Pane::Close, None),
        )
        .unwrap();
        assert_eq!(links.offer_deadline(a2), None, "cancel must clear offer_deadline");
        assert!(!world.shared.lock().runs.has_offer_queued(a2), "cancel must clear offer_queued");

        // Part C: provider new-boot Register calling void_unused_provider notifies runs.changed and clears tracking.
        let d3 = world.open_docket("Offer tracking c");
        let req3 = world.rng.req_id();
        let run3 = world.submit(&d3, spec, &req3).unwrap();
        world.run_until(3_000, 250, |w| w.run_row(run3).queue.as_ref().is_some_and(|q| q.code == ReasonCode::ProviderQueued)).await.unwrap();
        let a3 = world.current_attempt(run3).unwrap().attempt_ref();
        let mut rx = world.shared.lock().runs.watch(run3);
        let before_ver = *rx.borrow_and_update();
        // Provider restarts with a new boot and empty inventory (lost the acked offer).
        world.providers[pidx].queued_offers.clear();
        world.providers[pidx].boot = BootId(random_id());
        world.providers[pidx].header = None;
        world.providers[pidx].register().await.unwrap();
        let after_ver = *rx.borrow();
        assert!(after_ver > before_ver, "void_unused_provider must notify runs.changed(run)");
        assert_eq!(links.offer_deadline(a3), None, "void_unused_provider must clear offer_deadline");
        assert!(!world.shared.lock().runs.has_offer_queued(a3), "void_unused_provider must clear offer_queued");
    }

    /// After a recreate raises a sandbox row to enrollment 2, a stale incarnation
    /// naming enrollment 1 is refused with final `401 not_enrolled`, the new pod
    /// keeps its session, and nothing is quarantined. A fresh pod naming enrollment 0
    /// (or current enrollment 2) gets 200 with Welcome carrying enrollment 2.
    #[tokio::test]
    async fn r4_2_stale_incarnation_refused_final_not_enrolled_and_fresh_pod_uses_zero() {
        let mut world = SimWorld::new("stale-incarnation-refused-final", 402);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).build(&mut world).await.unwrap();
        let docket = world.shared.lock().open(&crate::hub::Who::Hub, "Stale incarnation review", serde_json::json!({ "protocol": "review" })).unwrap();
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req1 = world.rng.req_id();
        let run1 = world.submit(&docket, spec.clone(), &req1).unwrap();
        world.run_until(5_000, 250, |w| w.phase(run1) == Some(AttemptPhase::Running)).await.unwrap();
        let name = format!("sb-{}", docket.to_ascii_lowercase());
        let old_boot = world.providers[pidx].sandboxes[&name].boot;
        let a1 = world.current_attempt(run1).unwrap();
        world.providers[pidx].complete_attempt(&name, a1.attempt_ref(), Outcome::Exited, 0).unwrap();
        world.run_until(5_000, 250, |w| w.run_row(run1).status == RunStatus::Ended).await.unwrap();

        world.providers[pidx].delete_volume(&name, true).unwrap();
        world.step(1_000).await.unwrap();

        let req2 = world.rng.req_id();
        let run2 = world.submit(&docket, spec, &req2).unwrap();
        world.run_until(10_000, 250, |w| w.phase(run2) == Some(AttemptPhase::Running)).await.unwrap();
        let wid = enroll::sandbox_worker(world.providers[pidx].provider_id, &name);
        let session_before = world.shared.lock().workers.session_of(wid);
        assert_eq!(cs::worker(world.shared.lock().store.conn(), wid).unwrap().unwrap().enrollment, 2);

        // Stale incarnation (old boot, still valid whsbx1, names enrollment 1) -> final 401 not_enrolled.
        let cred_old = world.providers[pidx].mint_credential(&name, old_boot, SIM_CRED_TTL_S);
        let stale_reg = Register {
            v: wire::PROTOCOL_MAJOR,
            minor_min: 0,
            minor_max: wire::PROTOCOL_MINOR,
            control: world.providers[pidx].control,
            principal: Principal::Worker { worker: wid, enrollment: 1 },
            boot: old_boot,
            capabilities: None,
            pools: vec![],
            inventory: Inventory {
                revision: 1,
                base: None,
                runtimes: vec![],
                reservations: vec![],
                launches: vec![],
                capacity: CapacityNow { slots_total: 1, slots_free: 1, unmanaged_agents: 0, disk_free_mb: 32_768, draining: false },
                subagents: vec![],
            },
            cursors: Cursors { commands_acked: 99, written: vec![] },
            config_report: None,
        };
        let (st, body) =
            post_raw(world.shared.clone(), "/worker/v1/register", vec![("authorization".into(), format!("Bearer {cred_old}"))], serde_json::to_vec(&stale_reg).unwrap())
                .await
                .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        assert_eq!(st, StatusCode::UNAUTHORIZED, "stale incarnation naming enrollment 1 must be refused 401, got {st}: {v}");
        assert_eq!(v["refusal"].as_str(), Some(crate::control::worker_api::NOT_ENROLLED), "refusal must be final not_enrolled, got {v}");
        assert_eq!(world.shared.lock().workers.session_of(wid), session_before, "stale incarnation must not supersede the new pod's session");

        // Stepping 30 s: new pod keeps running, row stays active (not quarantined).
        for _ in 0..6 {
            world.step(5_000).await.unwrap();
        }
        let row_after = cs::worker(world.shared.lock().store.conn(), wid).unwrap().unwrap();
        assert_eq!(row_after.state, "active", "new pod must not be quarantined after stale register attempt");
        assert_eq!(world.phase(run2), Some(AttemptPhase::Running));
        assert_eq!(world.providers[pidx].sandboxes[&name].last_status, Some(StatusCode::OK));
    }

    /// When a pool's
    /// pods never start while the provider stays linked, expiring `sandbox_start_after`
    /// is counted against `MAX_REQUEUES` so the run ends instead of cycling forever.
    #[tokio::test]
    async fn r4_3_pool_whose_pods_never_start_ends_run_at_attempt_limit() {
        let mut world = SimWorld::new("pool-whose-pods-never", 403);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).sandbox_register_delay_ms(1_000_000_000).build(&mut world).await.unwrap();
        let docket = world.open_docket("Never starts");
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req = world.rng.req_id();
        let run = world.submit(&docket, spec, &req).unwrap();
        let pclass = cs::pool_class(world.providers[pidx].provider_id, "yard:rex-claude");
        // 45 simulated minutes covers 4 attempts * 600 s (MAX_REQUEUES = 3) plus margin.
        for _ in 0..(6 * 45) {
            world.step(10_000).await.unwrap();
            if world.run_row(run).status == RunStatus::Ended {
                break;
            }
        }
        let row = world.run_row(run);
        let atts = world.attempts(run);
        assert_eq!(row.status, RunStatus::Ended, "run on never-starting pool must end at attempt limit, got {:?} with {} attempts", row.status, atts.len());
        assert_eq!(row.outcome, Some(Outcome::NotStarted));
        assert_eq!(row.requeues, crate::execution::transition::MAX_REQUEUES);
        assert_eq!(atts.len(), crate::execution::transition::MAX_REQUEUES as usize + 1);
        assert_eq!(cs::charged(world.shared.lock().store.conn(), &pclass).unwrap(), 0, "pool charge released once run ends");
    }

    /// A2 onto a
    /// revoked or quarantined sandbox name is counted and sends
    /// `ReleaseSandbox { keep_volume: false, reason: Some("sandbox_refused") }`.
    /// A compliant provider switches to a new sandbox name and succeeds without
    /// churning; a stubborn provider that keeps reusing the refused name ends
    /// the run at `MAX_REQUEUES`.
    #[tokio::test]
    async fn r4_4_refused_sandbox_name_stops_churning_and_switches_name() {
        let mut world = SimWorld::new("refused-sandbox-name-stops", 404);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).build(&mut world).await.unwrap();
        let docket = world.shared.lock().open(&crate::hub::Who::Hub, "Refused name review", serde_json::json!({ "protocol": "review" })).unwrap();
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req1 = world.rng.req_id();
        let run1 = world.submit(&docket, spec.clone(), &req1).unwrap();
        world.run_until(5_000, 250, |w| w.phase(run1) == Some(AttemptPhase::Running)).await.unwrap();
        let name = format!("sb-{}", docket.to_ascii_lowercase());
        let a1 = world.current_attempt(run1).unwrap();
        world.providers[pidx].complete_attempt(&name, a1.attempt_ref(), Outcome::Exited, 0).unwrap();
        world.run_until(5_000, 250, |w| w.run_row(run1).status == RunStatus::Ended).await.unwrap();

        // Owner revokes the sandbox row.
        let wid = enroll::sandbox_worker(world.providers[pidx].provider_id, &name);
        let enr = cs::worker(world.shared.lock().store.conn(), wid).unwrap().unwrap().enrollment;
        enroll::command(
            &world.shared,
            &wid.hex(),
            &enroll::WorkerCommand {
                command_id: CommandId(random_id()),
                action: enroll::WorkerAction::Revoke,
                expected_enrollment: enr,
                reason: Some("owner".into()),
                grant: None,
            },
        )
        .unwrap();
        world.step(1_000).await.unwrap();

        // Part A: compliant SimProvider gets ReleaseSandbox(reason="sandbox_refused"), picks a new name, and reaches Running.
        let req2 = world.rng.req_id();
        let run2 = world.submit(&docket, spec.clone(), &req2).unwrap();
        world.run_until(15_000, 250, |w| w.phase(run2) == Some(AttemptPhase::Running)).await.unwrap();
        let atts2 = world.attempts(run2);
        assert!(atts2.len() <= 2, "compliant provider must switch sandbox name without churning, took {} attempts", atts2.len());
        assert_ne!(atts2.last().unwrap().worker_id, Some(wid), "run2 must run on a new sandbox name/worker");

        // Part B: stubborn provider keeps sending CapacityReserved for the revoked name -> counted refusal ends run at MAX_REQUEUES.
        let mut world_b = SimWorld::new("refused-sandbox-name-stops-b", 405);
        seed_default_bundle(&world_b);
        let pidx_b = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).queue_delay_ms(1_000_000_000).build(&mut world_b).await.unwrap();
        let provider_b = world_b.providers[pidx_b].provider_id;
        let bad = "sb-stubborn";
        let bad_w = enroll::sandbox_worker(provider_b, bad);
        let bad_k = Key::from_seed("bk", &[11u8; 32]).unwrap();
        let at = crate::time::now_ms();
        providers::upsert_sandbox_worker(world_b.shared.lock().store.conn(), provider_b, bad, bad_w, Some(&bad_k.keyid()), bad_k.pubkey_base64().as_deref(), None, &at).unwrap();
        world_b.shared.lock().store.conn().execute("UPDATE exec_workers SET state = 'revoked', owner_revoked = 1 WHERE worker_id = ?1", [bad_w.hex()]).unwrap();
        let d_b = world_b.open_docket("Stubborn provider");
        let req_b = world_b.rng.req_id();
        let run_b = world_b.submit(&d_b, spec, &req_b).unwrap();
        for _ in 0..8 {
            world_b.step(250).await.unwrap();
            if world_b.run_row(run_b).status == RunStatus::Ended {
                break;
            }
            if let Some(q) = world_b.providers[pidx_b].queued_offers.pop() {
                world_b.providers[pidx_b]
                    .queue_principal_event(
                        Lane::Run,
                        &EventBody::CapacityReserved { offer: q.offer, sandbox: bad.into(), worker: bad_w, receipt_key: bad_k.keyid(), receipt_pubkey: bad_k.pubkey_base64() },
                    )
                    .unwrap();
                world_b.providers[pidx_b].exchange().await.unwrap();
            }
        }
        let rb = world_b.run_row(run_b);
        assert_eq!(rb.status, RunStatus::Ended, "stubborn reuse of refused sandbox name must end run at MAX_REQUEUES, got {:?}", rb.status);
        assert_eq!(rb.outcome, Some(Outcome::NotStarted));
        assert_eq!(rb.requeues, crate::execution::transition::MAX_REQUEUES);
    }

    /// A refused A2 onto a
    /// revoked/quarantined row clears `offer_deadline` and `offer_queued` and fires
    /// `runs.changed`.
    #[tokio::test]
    async fn r4_6_refused_a2_clears_tracking_and_notifies_runs_changed() {
        let mut world = SimWorld::new("refused-a2-clears-tracking", 406);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).queue_delay_ms(1_000_000_000).build(&mut world).await.unwrap();
        let provider = world.providers[pidx].provider_id;
        let sbx = "sb-bad-r46";
        let w = enroll::sandbox_worker(provider, sbx);
        let k1 = Key::from_seed("k1", &[12u8; 32]).unwrap();
        let at = crate::time::now_ms();
        providers::upsert_sandbox_worker(world.shared.lock().store.conn(), provider, sbx, w, Some(&k1.keyid()), k1.pubkey_base64().as_deref(), None, &at).unwrap();
        world.shared.lock().store.conn().execute("UPDATE exec_workers SET state = 'revoked' WHERE worker_id = ?1", [w.hex()]).unwrap();
        let docket = world.open_docket("Refused A2");
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req = world.rng.req_id();
        let run = world.submit(&docket, spec, &req).unwrap();
        world.run_until(3_000, 250, |w| !w.providers[pidx].queued_offers.is_empty()).await.unwrap();
        let q = world.providers[pidx].queued_offers.remove(0);
        let a = world.current_attempt(run).unwrap().attempt_ref();
        let links = world.shared.lock().workers.clone();
        let mut rx = world.shared.lock().runs.watch(run);
        let before = *rx.borrow_and_update();
        world.providers[pidx]
            .queue_principal_event(
                Lane::Run,
                &EventBody::CapacityReserved { offer: q.offer, sandbox: sbx.into(), worker: w, receipt_key: k1.keyid(), receipt_pubkey: k1.pubkey_base64() },
            )
            .unwrap();
        world.providers[pidx].exchange().await.unwrap();
        let after = *rx.borrow();
        assert_eq!(world.attempts(run)[0].phase, AttemptPhase::Ended);
        assert_eq!(links.offer_deadline(a), None, "refused A2 must clear offer_deadline");
        assert!(!world.shared.lock().runs.has_offer_queued(a), "refused A2 must clear offer_queued");
        assert!(after > before, "refused A2 must notify runs.changed");
    }

    /// 20 row-less
    /// sandbox names sending `/worker/v1/exchange` and `/worker/v1/register` (with
    /// no offer) are refused and leave zero per-name entries in `Links` (`seen`,
    /// `last`, `exchange_seq`, `boots`, `waiters`).
    #[tokio::test]
    async fn r4_5_rowless_sandbox_names_leave_no_per_name_memory() {
        let mut world = SimWorld::new("rowless-sandbox-names-leave", 407);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).build(&mut world).await.unwrap();
        let provider = world.providers[pidx].provider_id;
        let control = world.providers[pidx].control;
        let authority = cs::authority(world.shared.lock().store.conn()).unwrap();
        let links = world.shared.lock().workers.clone();

        for i in 0..20 {
            let sandbox = format!("ghost-x-{i:03}");
            let w = enroll::sandbox_worker(provider, &sandbox);
            let boot = BootId(random_id());
            let cred = world.providers[pidx].mint_credential(&sandbox, boot, SIM_CRED_TTL_S);
            let auth = vec![("authorization".to_string(), format!("Bearer {cred}"))];

            // 1. Row-less exchange must be refused before `links.begin` / `seen_now_peer`.
            let header = Header {
                v: wire::PROTOCOL_MAJOR,
                minor: 0,
                control,
                authority,
                principal: Principal::Worker { worker: w, enrollment: 1 },
                session: crate::execution::ids::SessionId(random_id()),
                connection: 1,
                boot,
            };
            let ex_body = serde_json::to_vec(&ExchangeRequest {
                header,
                ack_commands: 0,
                events: vec![],
                inventory: None,
                wait_ms: 0,
                rpc_replies: vec![],
                config_report: None,
                capabilities: None,
                provider_health: None,
            })
            .unwrap();
            let (st_ex, _) = post_raw(world.shared.clone(), "/worker/v1/exchange", auth.clone(), ex_body).await.unwrap();
            assert_eq!(st_ex, StatusCode::UNAUTHORIZED);

            // 2. Row-less register (no unbound offer) must be refused without entering `boots`.
            let reg = Register {
                v: wire::PROTOCOL_MAJOR,
                minor_min: 0,
                minor_max: wire::PROTOCOL_MINOR,
                control,
                principal: Principal::Worker { worker: w, enrollment: 0 },
                boot,
                capabilities: None,
                pools: vec![],
                inventory: Inventory {
                    revision: 1,
                    base: None,
                    runtimes: vec![],
                    reservations: vec![],
                    launches: vec![],
                    capacity: CapacityNow { slots_total: 1, slots_free: 1, unmanaged_agents: 0, disk_free_mb: 32_768, draining: false },
                    subagents: vec![],
                },
                cursors: Cursors { commands_acked: 0, written: vec![] },
                config_report: None,
            };
            let (st_reg, _) = post_raw(world.shared.clone(), "/worker/v1/register", auth, serde_json::to_vec(&reg).unwrap()).await.unwrap();
            assert_eq!(st_reg, StatusCode::UNAUTHORIZED);

            assert_eq!(links.exchange_seq(w), 0, "row-less sandbox {sandbox} must leave no exchange_seq entry");
            assert!(!links.has_seen_worker(w), "row-less sandbox {sandbox} must leave no seen entry");
            assert!(!links.has_last_worker(w), "row-less sandbox {sandbox} must leave no last entry");
            assert!(!links.has_boot_worker(w), "row-less sandbox {sandbox} must leave no boots entry");
            assert!(!links.has_waiter_worker(w), "row-less sandbox {sandbox} must leave no waiters entry");
        }
        let rows: i64 = world.shared.lock().store.conn().query_row("SELECT COUNT(*) FROM exec_workers WHERE provider_id = ?1", [provider.hex()], |r| r.get(0)).unwrap();
        assert_eq!(rows, 0);
    }

    /// The receipt-key binding: after a
    /// recreate raises a sandbox row to enrollment 2 with a new receipt key, a
    /// stale incarnation (old boot, credential minted for the old receipt key,
    /// naming enrollment 0) is refused with final `401 not_enrolled` on register,
    /// exchange, and blobs; the new pod keeps its session and is not quarantined.
    #[tokio::test]
    async fn r5_1_v26_stale_incarnation_naming_zero_refused_by_rk_binding() {
        let mut world = SimWorld::new("stale-incarnation-naming-zero", 501);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).build(&mut world).await.unwrap();
        let docket = world.shared.lock().open(&crate::hub::Who::Hub, "Receipt-key binding review", serde_json::json!({ "protocol": "review" })).unwrap();
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req1 = world.rng.req_id();
        let run1 = world.submit(&docket, spec.clone(), &req1).unwrap();
        world.run_until(5_000, 250, |w| w.phase(run1) == Some(AttemptPhase::Running)).await.unwrap();
        let name = format!("sb-{}", docket.to_ascii_lowercase());
        let old_boot = world.providers[pidx].sandboxes[&name].boot;
        let old_cred = world.providers[pidx].mint_credential(&name, old_boot, SIM_CRED_TTL_S);
        let a1 = world.current_attempt(run1).unwrap();
        world.providers[pidx].complete_attempt(&name, a1.attempt_ref(), Outcome::Exited, 0).unwrap();
        world.run_until(5_000, 250, |w| w.run_row(run1).status == RunStatus::Ended).await.unwrap();

        // Delete volume -> recreate sandbox with a brand-new receipt key (enrollment 2).
        world.providers[pidx].delete_volume(&name, true).unwrap();
        world.step(1_000).await.unwrap();
        let req2 = world.rng.req_id();
        let run2 = world.submit(&docket, spec, &req2).unwrap();
        world.run_until(10_000, 250, |w| w.phase(run2) == Some(AttemptPhase::Running)).await.unwrap();
        let wid = enroll::sandbox_worker(world.providers[pidx].provider_id, &name);
        let session_before = world.shared.lock().workers.session_of(wid);
        assert_eq!(cs::worker(world.shared.lock().store.conn(), wid).unwrap().unwrap().enrollment, 2);

        // Stale incarnation (old boot, old receipt-key credential) registers naming enrollment 0.
        let stale_reg = Register {
            v: wire::PROTOCOL_MAJOR,
            minor_min: 0,
            minor_max: wire::PROTOCOL_MINOR,
            control: world.providers[pidx].control,
            principal: Principal::Worker { worker: wid, enrollment: 0 },
            boot: old_boot,
            capabilities: None,
            pools: vec![],
            inventory: Inventory {
                revision: 1,
                base: None,
                runtimes: vec![],
                reservations: vec![],
                launches: vec![],
                capacity: CapacityNow { slots_total: 1, slots_free: 1, unmanaged_agents: 0, disk_free_mb: 32_768, draining: false },
                subagents: vec![],
            },
            cursors: Cursors { commands_acked: 0, written: vec![] },
            config_report: None,
        };
        let auth_old = vec![("authorization".to_string(), format!("Bearer {old_cred}"))];
        let (st_reg, body_reg) = post_raw(world.shared.clone(), "/worker/v1/register", auth_old.clone(), serde_json::to_vec(&stale_reg).unwrap()).await.unwrap();
        let v_reg: serde_json::Value = serde_json::from_slice(&body_reg).unwrap_or_default();
        assert_eq!(st_reg, StatusCode::UNAUTHORIZED, "stale incarnation naming 0 must be refused 401 by the rk check, got {st_reg}: {v_reg}");
        assert_eq!(v_reg["refusal"].as_str(), Some(crate::control::worker_api::NOT_ENROLLED), "an rk mismatch must return final not_enrolled, got {v_reg}");
        assert_eq!(world.shared.lock().workers.session_of(wid), session_before, "new pod's session must stay intact");

        // Stale credential also refused final 401 not_enrolled on exchange and blobs.
        let new_header = world.providers[pidx].sandboxes[&name].header.clone().unwrap();
        let ex_body = serde_json::to_vec(&ExchangeRequest {
            header: new_header,
            ack_commands: 0,
            events: vec![],
            inventory: None,
            wait_ms: 0,
            rpc_replies: vec![],
            config_report: None,
            capabilities: None,
            provider_health: None,
        })
        .unwrap();
        let (st_ex, body_ex) = post_raw(world.shared.clone(), "/worker/v1/exchange", auth_old.clone(), ex_body).await.unwrap();
        let v_ex: serde_json::Value = serde_json::from_slice(&body_ex).unwrap_or_default();
        assert_eq!(st_ex, StatusCode::UNAUTHORIZED, "stale rk on exchange must be 401");
        assert_eq!(v_ex["refusal"].as_str(), Some(crate::control::worker_api::NOT_ENROLLED));

        let a2 = world.current_attempt(run2).unwrap().attempt_ref();
        let app = crate::control::worker_api::routes(world.shared.clone()).with_state(world.shared.clone());
        let blob_req = axum::http::Request::builder()
            .method("GET")
            .uri(format!("/worker/v1/blobs/sha256:{}?attempt={}.{}", "0".repeat(64), a2.run.hex(), a2.n))
            .header("authorization", format!("Bearer {old_cred}"))
            .body(axum::body::Body::empty())
            .unwrap();
        let blob_resp = tower::ServiceExt::oneshot(app, blob_req).await.unwrap();
        assert_eq!(blob_resp.status(), StatusCode::UNAUTHORIZED, "stale rk on blobs must be 401");
        let blob_bytes = axum::body::to_bytes(blob_resp.into_body(), 1 << 20).await.unwrap();
        let v_blob: serde_json::Value = serde_json::from_slice(&blob_bytes).unwrap_or_default();
        assert_eq!(v_blob["refusal"].as_str(), Some(crate::control::worker_api::NOT_ENROLLED));

        // 30 s later: new pod is still active (not quarantined) and run2 stays Running.
        for _ in 0..6 {
            world.step(5_000).await.unwrap();
        }
        let row_after = cs::worker(world.shared.lock().store.conn(), wid).unwrap().unwrap();
        assert_eq!(row_after.state, "active", "new pod must stay active, not quarantined");
        assert_eq!(world.phase(run2), Some(AttemptPhase::Running));
        assert_eq!(world.providers[pidx].sandboxes[&name].last_status, Some(StatusCode::OK));
    }

    /// A refused A2 onto a quarantined sandbox that still has a live attempt MUST
    /// NOT send `ReleaseSandbox { keep_volume: false }` (leaving the quarantined
    /// pod intact for inspection), while still counting the refusal against
    /// `MAX_REQUEUES`.
    #[tokio::test]
    async fn r5_2_refused_a2_on_busy_quarantined_sandbox_does_not_release_volume() {
        let mut world = SimWorld::new("refused-a2-on-busy", 502);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).build(&mut world).await.unwrap();
        let docket = world.shared.lock().open(&crate::hub::Who::Hub, "Quarantined busy", serde_json::json!({ "protocol": "review" })).unwrap();
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req1 = world.rng.req_id();
        let run1 = world.submit(&docket, spec.clone(), &req1).unwrap();
        world.run_until(5_000, 250, |w| w.phase(run1) == Some(AttemptPhase::Running)).await.unwrap();
        let name = format!("sb-{}", docket.to_ascii_lowercase());
        let wid = enroll::sandbox_worker(world.providers[pidx].provider_id, &name);
        world.shared.lock().store.conn().execute("UPDATE exec_workers SET state = 'quarantined' WHERE worker_id = ?1", [wid.hex()]).unwrap();

        let req2 = world.rng.req_id();
        let run2 = world.submit(&docket, spec, &req2).unwrap();
        for _ in 0..16 {
            world.step(1_000).await.unwrap();
            if world.run_row(run2).status == RunStatus::Ended {
                break;
            }
        }
        let a1 = world.attempts(run1).last().cloned().unwrap();
        let rel: Vec<_> = world.providers[pidx].releases.iter().filter(|(n, _)| n == &name).cloned().collect();
        assert_eq!(a1.phase, AttemptPhase::Running, "run1 attempt on quarantined sandbox must stay live for inspection");
        assert!(!rel.iter().any(|(_, keep)| !keep), "busy quarantined sandbox must NOT receive ReleaseSandbox{{keep_volume:false}}, got {rel:?}");
        assert!(!world.providers[pidx].sandboxes[&name].gone, "busy quarantined sandbox must not be torn down");
        assert_eq!(world.run_row(run2).status, RunStatus::Ended, "counted refusal must still end run2 at MAX_REQUEUES");
        assert_eq!(world.run_row(run2).requeues, crate::execution::transition::MAX_REQUEUES);
    }

    /// A docket close that arrives by replication (`store.insert_ordered_batch`,
    /// bypassing `Core::commit`, as `src/fleet/follow.rs:725` does) is picked up by
    /// A3w's periodic sweep (`dispatch::withdraw_with`), releasing the idle sandbox
    /// with `keep_volume: false` exactly ONCE (idempotent across subsequent passes).
    #[tokio::test]
    async fn r5_3_replicated_docket_close_releases_sandbox_once_on_sweep() {
        let mut world = SimWorld::new("replicated-docket-close-releases", 503);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).build(&mut world).await.unwrap();
        let docket = world.shared.lock().open(&crate::hub::Who::Hub, "Replicated close", serde_json::json!({ "protocol": "review" })).unwrap();
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req = world.rng.req_id();
        let run = world.submit(&docket, spec, &req).unwrap();
        world.run_until(5_000, 250, |w| w.phase(run) == Some(AttemptPhase::Running)).await.unwrap();
        let name = format!("sb-{}", docket.to_ascii_lowercase());
        let a = world.current_attempt(run).unwrap();
        world.providers[pidx].complete_attempt(&name, a.attempt_ref(), Outcome::Exited, 0).unwrap();
        world.run_until(5_000, 250, |w| w.run_row(run).status == RunStatus::Ended).await.unwrap();
        world.step(500).await.unwrap();
        assert_eq!(world.providers[pidx].releases, vec![(name.clone(), true)], "review docket keeps volume after run end");

        // Ingest a replicated `set { status: "done" }` via `store.insert_ordered_batch`
        // (as `fleet/follow.rs` / `team/member.rs` do), bypassing `Core::commit`.
        {
            let mut core = world.shared.lock();
            let prev = core.store.entries(&docket).unwrap().last().cloned().unwrap();
            let prev_chain = crate::record::chain::parse_chain(&prev.chain).unwrap();
            let peer_key = Key::from_seed("peer-mac", &[53u8; 32]).unwrap();
            let at = crate::time::now_ms();
            let entry = crate::record::Entry::new(&docket, "set", &at, crate::record::entry::Actor::new("person", "peer-owner")).data(serde_json::json!({ "status": "done" }));
            let env = crate::record::envelope::Envelope::sign(&serde_json::to_vec(&entry).unwrap(), &peer_key);
            let raw_env = serde_json::to_string(&env).unwrap();
            let id_bytes = crate::record::chain::entry_id(raw_env.as_bytes());
            let chain = crate::record::hex::encode(&crate::record::chain::next(&prev_chain, &id_bytes));
            let node = prev.node.clone();
            let stored =
                crate::record::Stored { id: crate::record::chain::id_string(&id_bytes), docket: docket.clone(), node: node.clone(), seq: prev.seq + 1, chain, envelope: raw_env };
            core.store
                .insert_ordered_batch(
                    Some(node.as_str()),
                    &[stored],
                    |_| Ok(crate::store::Opened { kind: "set".into(), at: at.clone(), keyid: peer_key.keyid(), with: entry.clone() }),
                    |s, e, st| {
                        st.get_or_insert_with(|| crate::record::DocketState::new(&s.docket)).apply(&s.node, s.seq, &s.chain, e);
                        true
                    },
                )
                .unwrap();
            assert_eq!(core.store.state(&docket).unwrap().map(|s| s.status.clone()), Some("done".into()));
        }

        // Run multiple passes: A3w's sweep must release the idle sandbox with keep_volume=false
        // exactly ONCE, never sending duplicates across later passes.
        for _ in 0..5 {
            world.step(1_000).await.unwrap();
        }
        let drops: Vec<_> = world.providers[pidx].releases.iter().filter(|(n, keep)| n == &name && !keep).collect();
        assert_eq!(drops.len(), 1, "replicated docket close must release idle sandbox exactly once, got {:?}", world.providers[pidx].releases);
    }

    /// When a pool's sandboxes never start and `sandbox_start_after`
    /// elapses up to `MAX_REQUEUES`, the attempts end with the distinct
    /// `sandbox_start_timeout` reason (not `withdrawn`) and `wh run show`
    /// clearly reports that the sandbox never started.
    #[tokio::test]
    async fn r5_5_start_allowance_end_reason_and_run_show() {
        let mut world = SimWorld::new("start-allowance-end-reason", 505);
        seed_default_bundle(&world);
        let _pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).sandbox_register_delay_ms(1_000_000_000).build(&mut world).await.unwrap();
        let docket = world.open_docket("Start timeout reason");
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req = world.rng.req_id();
        let run = world.submit(&docket, spec, &req).unwrap();
        for _ in 0..(6 * 45) {
            world.step(10_000).await.unwrap();
            if world.run_row(run).status == RunStatus::Ended {
                break;
            }
        }
        assert_eq!(world.run_row(run).status, RunStatus::Ended);
        let atts = world.attempts(run);
        assert_eq!(atts.len(), crate::execution::transition::MAX_REQUEUES as usize + 1);
        for a in &atts {
            assert_eq!(
                a.end_reason.and_then(|r| serde_json::to_value(r).ok()),
                Some(serde_json::json!("sandbox_start_timeout")),
                "attempt {} ended with {:?}, expected sandbox_start_timeout",
                a.n,
                a.end_reason
            );
        }
        let view = {
            let core = world.shared.lock();
            let obj = crate::control::views::run_object(core.store.conn(), run).unwrap().unwrap();
            serde_json::to_value(&obj).unwrap()
        };
        let shown = crate::runs_cli::show_text(&view);
        assert!(shown.contains("sandbox never started"), "wh run show must explain that the sandbox never started, got:\n{shown}");
    }

    /// A new incarnation (key K2, never seen by the control plane) that registers
    /// before its provider's `CapacityReserved{K2}` is admitted gets a **transient**
    /// 401 (no `refusal: "not_enrolled"`), retries with backoff, and succeeds once
    /// A2 lands. Meanwhile, a retired key (K1 in `exec_worker_keys`) still gets a
    /// **final** `401 not_enrolled`.
    #[tokio::test]
    async fn r6_1_v26_new_pod_ahead_of_reserved_gets_transient_401_then_registers() {
        let mut world = SimWorld::new("new-pod-ahead-of", 601);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).build(&mut world).await.unwrap();
        let docket = world.shared.lock().open(&crate::hub::Who::Hub, "New pod race", serde_json::json!({ "protocol": "review" })).unwrap();
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req1 = world.rng.req_id();
        let run1 = world.submit(&docket, spec.clone(), &req1).unwrap();
        world.run_until(5_000, 250, |w| w.phase(run1) == Some(AttemptPhase::Running)).await.unwrap();
        let name = format!("sb-{}", docket.to_ascii_lowercase());
        let k1 = world.providers[pidx].sandboxes[&name].receipt_key();
        let old_boot = world.providers[pidx].sandboxes[&name].boot;
        let a1 = world.current_attempt(run1).unwrap();
        world.providers[pidx].complete_attempt(&name, a1.attempt_ref(), Outcome::Exited, 0).unwrap();
        world.run_until(5_000, 250, |w| w.run_row(run1).status == RunStatus::Ended).await.unwrap();
        world.step(500).await.unwrap();

        // Provider recreates the sandbox (row stays active with K1). Cut off the
        // provider right after ReserveCapacity arrives so CapacityReserved{K2}
        // is queued on the provider but not yet admitted by the control plane.
        world.providers[pidx].sandboxes.get_mut(&name).unwrap().gone = true;
        let req2 = world.rng.req_id();
        let run2 = world.submit(&docket, spec, &req2).unwrap();
        for _ in 0..40 {
            world.step(250).await.unwrap();
            if !world.providers[pidx].queued_offers.is_empty() {
                break;
            }
        }
        assert!(!world.providers[pidx].queued_offers.is_empty(), "provider must have received ReserveCapacity");
        world.providers[pidx].set_unreachable(true);
        world.step(250).await.unwrap();

        let k2 = world.providers[pidx].sandboxes[&name].receipt_key();
        assert_ne!(k2, k1, "recreated sandbox must have a fresh key K2");
        let new_boot = world.providers[pidx].sandboxes[&name].boot;
        let wid = enroll::sandbox_worker(world.providers[pidx].provider_id, &name);
        let cred_k2 = world.providers[pidx].mint_credential_with_key(&name, new_boot, &k2, SIM_CRED_TTL_S);
        let reg_k2 = Register {
            v: 1,
            minor_min: 0,
            minor_max: 1,
            control: world.providers[pidx].control,
            principal: Principal::Worker { worker: wid, enrollment: 0 },
            boot: new_boot,
            capabilities: Some(sandbox_capabilities(&format!("sbx-yard-{name}"), "activation.delivery_gate")),
            pools: vec![],
            inventory: world.providers[pidx].sandboxes.get_mut(&name).unwrap().inventory(&format!("sbx-yard-{name}")),
            cursors: Cursors { commands_acked: 0, written: vec![] },
            config_report: None,
        };
        let (st_race, body_race) =
            post_raw(world.shared.clone(), "/worker/v1/register", vec![("authorization".into(), format!("Bearer {cred_k2}"))], serde_json::to_vec(&reg_k2).unwrap()).await.unwrap();
        let v_race: serde_json::Value = serde_json::from_slice(&body_race).unwrap_or_default();
        assert_eq!(st_race, StatusCode::UNAUTHORIZED);
        assert!(v_race["refusal"].is_null(), "new incarnation K2 ahead of CapacityReserved must get transient 401 (no refusal), got {v_race}");

        // Once the provider reconnects and CapacityReserved{K2} lands, K2 registers cleanly.
        world.providers[pidx].set_unreachable(false);
        world.run_until(10_000, 250, |w| w.phase(run2) == Some(AttemptPhase::Running)).await.unwrap();
        let row2 = cs::worker(world.shared.lock().store.conn(), wid).unwrap().unwrap();
        assert_eq!(row2.enrollment, 2);
        assert_eq!(row2.key.as_deref(), Some(k2.as_str()));

        // Retired key K1 still gets a FINAL `401 not_enrolled`.
        let cred_k1 = world.providers[pidx].mint_credential_with_key(&name, old_boot, &k1, SIM_CRED_TTL_S);
        let reg_k1 = Register {
            v: 1,
            minor_min: 0,
            minor_max: 1,
            control: world.providers[pidx].control,
            principal: Principal::Worker { worker: wid, enrollment: 0 },
            boot: old_boot,
            capabilities: Some(sandbox_capabilities(&format!("sbx-yard-{name}"), "activation.delivery_gate")),
            pools: vec![],
            inventory: Inventory {
                revision: 1,
                base: None,
                runtimes: vec![],
                reservations: vec![],
                launches: vec![],
                capacity: CapacityNow { slots_free: 1, slots_total: 1, unmanaged_agents: 0, disk_free_mb: 32768, draining: false },
                subagents: vec![],
            },
            cursors: Cursors { commands_acked: 0, written: vec![] },
            config_report: None,
        };
        let (st_old, body_old) =
            post_raw(world.shared.clone(), "/worker/v1/register", vec![("authorization".into(), format!("Bearer {cred_k1}"))], serde_json::to_vec(&reg_k1).unwrap()).await.unwrap();
        let v_old: serde_json::Value = serde_json::from_slice(&body_old).unwrap_or_default();
        assert_eq!(st_old, StatusCode::UNAUTHORIZED);
        assert_eq!(v_old["refusal"].as_str(), Some("not_enrolled"), "retired key K1 must still get final 401 not_enrolled, got {v_old}");
    }

    /// `SimProvider::mint_credential` mints per incarnation key (tracked by `(sandbox, boot)`),
    /// never by name. A stale incarnation's credential, minted that way after a recreate,
    /// must be refused with final `401 not_enrolled`, keep the new session, and leave the row active.
    #[tokio::test]
    async fn r6_2_p2z_stale_incarnation_minted_via_sim_refused_by_rk() {
        let mut world = SimWorld::new("stale-incarnation-minted", 602);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).build(&mut world).await.unwrap();
        let docket = world.shared.lock().open(&crate::hub::Who::Hub, "Stale incarnation minted", serde_json::json!({ "protocol": "review" })).unwrap();
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req1 = world.rng.req_id();
        let run1 = world.submit(&docket, spec.clone(), &req1).unwrap();
        world.run_until(5_000, 250, |w| w.phase(run1) == Some(AttemptPhase::Running)).await.unwrap();
        let name = format!("sb-{}", docket.to_ascii_lowercase());
        let old_boot = world.providers[pidx].sandboxes[&name].boot;
        let a1 = world.current_attempt(run1).unwrap();
        world.providers[pidx].complete_attempt(&name, a1.attempt_ref(), Outcome::Exited, 0).unwrap();
        world.run_until(5_000, 250, |w| w.run_row(run1).status == RunStatus::Ended).await.unwrap();
        world.providers[pidx].delete_volume(&name, true).unwrap();
        world.step(1_000).await.unwrap();

        let req2 = world.rng.req_id();
        let run2 = world.submit(&docket, spec, &req2).unwrap();
        world.run_until(10_000, 250, |w| w.phase(run2) == Some(AttemptPhase::Running)).await.unwrap();
        let wid = enroll::sandbox_worker(world.providers[pidx].provider_id, &name);
        let session_before = world.shared.lock().workers.session_of(wid);

        // Mint via `SimProvider::mint_credential` AFTER recreate, passing `old_boot`:
        // must mint for `old_boot`'s incarnation key (K1), NOT the new incarnation's key (K2).
        let cred = world.providers[pidx].mint_credential(&name, old_boot, SIM_CRED_TTL_S);
        let reg = Register {
            v: 1,
            minor_min: 0,
            minor_max: 1,
            control: world.providers[pidx].control,
            principal: Principal::Worker { worker: wid, enrollment: 0 },
            boot: old_boot,
            capabilities: Some(sandbox_capabilities(&format!("sbx-yard-{name}"), "activation.delivery_gate")),
            pools: vec![],
            inventory: Inventory {
                revision: 1,
                base: None,
                runtimes: vec![],
                reservations: vec![],
                launches: vec![],
                capacity: CapacityNow { slots_free: 1, slots_total: 1, unmanaged_agents: 0, disk_free_mb: 32768, draining: false },
                subagents: vec![],
            },
            cursors: Cursors { commands_acked: 0, written: vec![] },
            config_report: None,
        };
        let (st, body) =
            post_raw(world.shared.clone(), "/worker/v1/register", vec![("authorization".into(), format!("Bearer {cred}"))], serde_json::to_vec(&reg).unwrap()).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        assert_eq!(st, StatusCode::UNAUTHORIZED, "stale incarnation minted via SimProvider must be refused, got {st} {v}");
        assert_eq!(v["refusal"].as_str(), Some("not_enrolled"));
        assert_eq!(world.shared.lock().workers.session_of(wid), session_before, "new incarnation's session must stay intact");
        for _ in 0..6 {
            world.step(5_000).await.unwrap();
        }
        let row2 = cs::worker(world.shared.lock().store.conn(), wid).unwrap().unwrap();
        assert_eq!(row2.state, "active", "recreated sandbox must not be quarantined");
    }

    /// `has_closed_docket_sandboxes`
    /// starts from the indexed candidate sandbox rows rather than scanning `exec_attempts`,
    /// so a host-only store with 20k closed-docket attempts pays < 5 ms.
    #[tokio::test]
    async fn r6_3_closed_docket_sweep_fast_on_20k_host_attempts() {
        let mut world = SimWorld::new("closed-docket-sweep-fast", 603);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).build(&mut world).await.unwrap();
        let docket = world.shared.lock().open(&crate::hub::Who::Hub, "Sweep cost", serde_json::json!({ "protocol": "review" })).unwrap();
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req = world.rng.req_id();
        let run1 = world.submit(&docket, spec, &req).unwrap();
        world.run_until(5_000, 250, |w| w.phase(run1) == Some(AttemptPhase::Running)).await.unwrap();
        let name = format!("sb-{}", docket.to_ascii_lowercase());
        let a1 = world.current_attempt(run1).unwrap();
        world.providers[pidx].complete_attempt(&name, a1.attempt_ref(), Outcome::Exited, 0).unwrap();
        world.run_until(5_000, 250, |w| w.run_row(run1).status == RunStatus::Ended).await.unwrap();
        world.step(500).await.unwrap();
        let wid = enroll::sandbox_worker(world.providers[pidx].provider_id, &name);

        let core = world.shared.lock();
        let c = core.store.conn();
        let cols = |t: &str| -> Vec<String> {
            let mut st = c.prepare(&format!("PRAGMA table_info({t})")).unwrap();
            st.query_map([], |r| r.get::<_, String>(1)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
        };
        let clone = |t: &str, wher: &str, n: usize, over: &[(&str, &str)]| {
            let cs_ = cols(t);
            let sel: Vec<String> = cs_.iter().map(|col| over.iter().find(|(k, _)| k == col).map(|(_, e)| e.to_string()).unwrap_or_else(|| col.clone())).collect();
            let sql = format!(
                "WITH RECURSIVE k(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM k WHERE i < {}) INSERT INTO {t} ({}) SELECT {} FROM {t}, k WHERE {wher}",
                n - 1,
                cs_.join(", "),
                sel.join(", ")
            );
            c.execute(&sql, []).unwrap();
        };
        let (nw, m) = (2_000usize, 10usize);
        clone("dockets", &format!("id = '{docket}'"), nw, &[("id", "'DX-' || i")]);
        clone(
            "exec_workers",
            &format!("worker_id = '{}'", wid.hex()),
            nw,
            &[("worker_id", "printf('%032x', 1000000 + i)"), ("sandbox", "'sbx-' || i"), ("label", "'yard:sbx-' || i"), ("key", "key || '-' || i"), ("session_id", "NULL")],
        );
        clone(
            "exec_runs",
            &format!("run_id = '{}'", run1.hex()),
            nw * m,
            &[("run_id", "printf('%032x', 2000000 + i)"), ("docket", &format!("'DX-' || (i / {m})")), ("ordinal", &format!("1000 + (i % {m})")), ("role_instance", "NULL")],
        );
        clone(
            "exec_attempts",
            &format!("run_id = '{}' AND n = 1", run1.hex()),
            nw * m,
            &[
                ("run_id", "printf('%032x', 2000000 + i)"),
                ("worker_id", &format!("printf('%032x', 1000000 + (i / {m}))")),
                ("offer_id", "printf('o%031x', i)"),
                ("workspace_key", "'wk-' || i"),
                ("created_at", "printf('2026-01-01T00:%02d:%02d.%03dZ', (i / 3600) % 60, (i / 60) % 60, i % 1000)"),
            ],
        );
        // Convert the 20k attempts to host-only history on closed dockets with 20 KB states.
        c.execute("UPDATE exec_workers SET kind = 'host', sandbox = NULL, provider_id = NULL WHERE sandbox LIKE 'sbx-%'", []).unwrap();
        c.execute("UPDATE dockets SET state = json_set(state, '$.status', 'done', '$.pad', printf('%.20000c', 'x')) WHERE id LIKE 'DX-%'", []).unwrap();

        // Assert query plan drives from the partial index with no full SCAN of exec_attempts.
        let plan: Vec<String> = {
            let sql = format!("EXPLAIN QUERY PLAN SELECT EXISTS ({})", crate::control::providers::CLOSED_DOCKET_SANDBOXES_SQL);
            let mut st = c.prepare(&sql).unwrap();
            st.query_map([], |r| r.get::<_, String>(3)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
        };
        assert!(!plan.iter().any(|p| p.contains("SCAN a") || p.contains("SCAN exec_attempts")), "closed-docket sweep must not full-scan exec_attempts, got plan {plan:?}");

        let mut best = std::time::Duration::MAX;
        for _ in 0..3 {
            let t = std::time::Instant::now();
            assert!(!crate::control::providers::has_closed_docket_sandboxes(c).unwrap());
            best = best.min(t.elapsed());
        }
        assert!(best.as_millis() < 5, "host-only 20k-attempt sweep pre-check must be < 5 ms, took {best:?}");
    }

    /// `sandbox_refused` on an idle quarantined row stamps `volume_released_at`
    /// so closing the docket later does not send a second `ReleaseSandbox { keep_volume: false }`.
    #[tokio::test]
    async fn r6_4_sandbox_refused_marks_volume_released_so_docket_close_does_not_double_release() {
        let mut world = SimWorld::new("sandbox-refused-marks-volume", 604);
        seed_default_bundle(&world);
        let pidx = SimProviderBuilder::new("yard", "rex-claude").max(Some(4)).build(&mut world).await.unwrap();
        let docket = world.shared.lock().open(&crate::hub::Who::Hub, "Refused once", serde_json::json!({ "protocol": "review" })).unwrap();
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let req1 = world.rng.req_id();
        let run1 = world.submit(&docket, spec.clone(), &req1).unwrap();
        world.run_until(5_000, 250, |w| w.phase(run1) == Some(AttemptPhase::Running)).await.unwrap();
        let name = format!("sb-{}", docket.to_ascii_lowercase());
        let a1 = world.current_attempt(run1).unwrap();
        world.providers[pidx].complete_attempt(&name, a1.attempt_ref(), Outcome::Exited, 0).unwrap();
        world.run_until(5_000, 250, |w| w.run_row(run1).status == RunStatus::Ended).await.unwrap();
        world.step(500).await.unwrap();

        // Quarantine the idle sandbox row (not revoked, so docket-close queries still consider it).
        let wid = enroll::sandbox_worker(world.providers[pidx].provider_id, &name);
        world.shared.lock().store.conn().execute("UPDATE exec_workers SET state = 'quarantined' WHERE worker_id = ?1", [wid.hex()]).unwrap();

        // Start run 2: A2 refuses `sb-d-1` with `sandbox_refused` (sending keep_volume=false once),
        // provider rotates to `sb-d-1-2` and runs run 2 to completion.
        let req2 = world.rng.req_id();
        let run2 = world.submit(&docket, spec, &req2).unwrap();
        world.run_until(10_000, 250, |w| w.phase(run2) == Some(AttemptPhase::Running)).await.unwrap();
        let a2 = world.current_attempt(run2).unwrap();
        let name2 = format!("{name}-2");
        world.providers[pidx].complete_attempt(&name2, a2.attempt_ref(), Outcome::Exited, 0).unwrap();
        world.run_until(5_000, 250, |w| w.run_row(run2).status == RunStatus::Ended).await.unwrap();
        world.step(500).await.unwrap();

        // Close the docket and run several sweep passes: `sb-d-1` was ALREADY released by
        // `sandbox_refused`, so it must never be released a second time.
        world.shared.lock().append(&docket, "set", &crate::hub::Who::Owner, None, serde_json::json!({ "status": "done" })).unwrap();
        for _ in 0..5 {
            world.step(1_000).await.unwrap();
        }
        let drops_old: Vec<_> = world.providers[pidx].releases.iter().filter(|(n, keep)| n == &name && !keep).collect();
        assert_eq!(drops_old.len(), 1, "sandbox_refused row {name} must not receive a second ReleaseSandbox on docket close, got {:?}", world.providers[pidx].releases);
    }
}
