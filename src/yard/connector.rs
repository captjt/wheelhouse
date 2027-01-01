//! Stateless Yard sandbox-provider connector (`wh yard serve`).
//!
//! Bridges Wheelhouse's provider protocol (`Principal::Provider`) to Yard's
//! public API v0 (`GET /v1/templates`, `PUT/PATCH/DELETE /v1/sandboxes`,
//! `POST /v1/sandboxes/{name}/resume`, `GET /v1/events`).
//!
//! Keeps only its ML-DSA-65 provider key, control-plane pin, and sequence
//! cursors in `state_dir`. All live sandbox state (provider ownership, affinity
//! hash, receipt public key, and active offers) lives on Yard sandboxes as
//! labels and annotations so restarts reconcile cleanly with zero drift.

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

use super::api::{IdleOverrides, PatchOutcome, Phase, PutOutcome, Sandbox, SandboxEvent, SandboxEventType, SandboxSpec, WatchOutcome, YardClient, YardEvent, YardTemplate};
use super::codex_auth::{
    CodexAuthConfig, CodexAuthManager, DEFAULT_CODEX_REFRESH_URL, DEFAULT_EXPIRY_LEAD_SECS, DEFAULT_POLL_INTERVAL_SECS, DEFAULT_REFRESH_INTERVAL_SECS, TickOutcome,
};
use super::cred::{CredState, DEFAULT_CRED_TTL_SECS, start_cred_server};
use super::lease::{LeaseConfig, acquire_and_hold};
use super::relay::{parse_target_host_port, start_relay};
use crate::control::enroll::{self, Enroll, EnrollKind, Enrolled};
use crate::control::worker_api::sign_provider_request;
use crate::crypto::{Algorithm, PublicKey, ZeroizingSeed, format_seed_file, parse_seed_file, write_secret_atomic_0600, write_seed_atomic_0600};
use crate::execution::codes::ReasonCode;
use crate::execution::ids::{AttemptRef, AuthorityGen, BootId, ControlId, Digest, EnrollmentGen, EventId, OfferId, ProviderId, SessionId};
use crate::execution::journal::{JournalReservation, ReservationState};
use crate::execution::spec::{AgentApp, IsolationMode};
use crate::execution::wire::{
    self, CapacityNow, Command, Cursors, EventBody, ExchangeRequest, ExchangeResponse, Header, Inventory, Lane, PROTOCOL_MAJOR, PROTOCOL_MINOR, PoolOffer, Principal,
    ProviderHealth, Register, ReleaseSandbox, ReserveCapacity, Stream, StreamCursor, Wake, Welcome, WireCommand, WireEvent,
};
use crate::execution::worker::{Affinity, AgentCap, Capabilities, CreateIdempotency, InputCaps, Limits, ProtocolRange, RuntimeCap, RuntimeKind, WorkspaceCaps};
use crate::record::hex;
use crate::record::keys::Key;
use crate::worker::journal::random_id;
use crate::worker::sandbox::SandboxBootstrap;

/// Yard sandbox label storing this connector's `ProviderId` hex.
pub const LABEL_PROVIDER: &str = "wheelhouse.provider";
/// Yard sandbox label storing the truncated SHA-256 hex of the reservation affinity key.
pub const LABEL_AFFINITY: &str = "wheelhouse.affinity";
/// Yard sandbox annotation storing the sandbox's `mldsa65:<hex>` (or `ed25519:<hex>`) receipt key id.
pub const ANN_RECEIPT_KEY: &str = "wheelhouse.receipt-key";
/// Yard sandbox annotation storing the standard-base64 ML-DSA-65 receipt public key (~2.6 KiB, < 4 KiB cap).
pub const ANN_RECEIPT_PUBKEY: &str = "wheelhouse.receipt-pubkey";
/// Yard sandbox annotation storing JSON-encoded pending/active offers for restart reconciliation.
pub const ANN_OFFERS: &str = "wheelhouse.offers";

/// Renewal cadence for queued offers (control plane offer TTL is 30 s).
const QUEUED_RENEW_INTERVAL: Duration = Duration::from_secs(10);
/// Cadence for piggybacking self-health diagnostics (`ProviderHealth`) on exchanges.
const HEALTH_REPORT_INTERVAL: Duration = Duration::from_secs(30);

/// Quick TCP connect probe for a configured `control_socks5` proxy (`host:port`).
pub async fn check_socks5(addr: &str) -> Result<()> {
    let fut = tokio::net::TcpStream::connect(addr);
    match tokio::time::timeout(Duration::from_secs(3), fut).await {
        Ok(Ok(_stream)) => Ok(()),
        Ok(Err(e)) => bail!("TCP connect to SOCKS5 proxy {addr} failed: {e}"),
        Err(_) => bail!("TCP connect to SOCKS5 proxy {addr} timed out after 3s"),
    }
}

/// One mapping from a Wheelhouse pool name (`<provider>:<pool>`) to a Yard template.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PoolMapping {
    /// Wheelhouse pool name (must start with `<provider_label>:` e.g. `mbp-k8s:rex-claude`).
    pub pool: String,
    /// Yard `YardTemplate` name (e.g. `rex-claude-wh`).
    pub template: String,
    /// Optional secret file path mounted into the connector, injected into the sandbox's
    /// `model_token_slot` (default `"token"`, or `"oauth-token"` automatically when the
    /// token begins with `sk-ant-oat` for Claude Pro/Max subscriptions).
    #[serde(default)]
    pub model_token_file: Option<PathBuf>,
    /// File slot key in the Yard template for `model_token_file` (default `"token"`,
    /// or `"oauth-token"` for `sk-ant-oat*` subscription tokens).
    #[serde(default)]
    pub model_token_slot: Option<String>,
    /// Additional Yard `rex`-only auth file slots (`slot_name -> mounted_file_path`), e.g.
    /// `{"oauth-token": "/run/wh-yard/claude-oauth/oauth-token"}`,
    /// `{"claude-credentials": "..."}`, or `{"codex-auth": "..."}`.
    #[serde(default)]
    pub auth_files: BTreeMap<String, PathBuf>,
    /// Wheelhouse agent apps installed in this template (when empty, mapped from Yard's `capabilities.agents`).
    #[serde(default)]
    pub agents: Vec<AgentApp>,
    /// Extra tool names advertised beside Yard's `capabilities.tools`.
    #[serde(default)]
    pub tools: Vec<String>,
    /// Optional pool max cap (clamped to `template.max` when both are set).
    #[serde(default)]
    pub max: Option<u32>,
    /// Optional affinity mode (default `docket`).
    #[serde(default)]
    pub affinity: Option<Affinity>,
    /// Max git bundle size in MiB advertised by sandboxes of this pool (default 256).
    #[serde(default)]
    pub max_bundle_mb: Option<u32>,
    /// Optional idle overrides sent on `PUT /v1/sandboxes/{name}`.
    #[serde(default)]
    pub idle: IdleOverrides,
    /// Optional network egress profile advertised on `PoolOffer` (e.g. `"review"`, `"build"`, `"custom"`).
    #[serde(default)]
    pub egress_profile: Option<String>,
    /// Optional outer wall-clock sandbox TTL passed as `SandboxSpec.ttl` on `PUT /v1/sandboxes/{name}` (e.g. `"4h"`).
    #[serde(default)]
    pub sandbox_ttl: Option<String>,
}

impl PoolMapping {
    fn model_token_slot_for(&self, content: &[u8]) -> &str {
        if let Some(s) = self.model_token_slot.as_deref().filter(|s| !s.is_empty()) {
            return s;
        }
        if std::str::from_utf8(content).is_ok_and(|s| s.trim_start().starts_with("sk-ant-oat")) {
            return "oauth-token";
        }
        "token"
    }
}

/// Top-level JSON configuration for `wh yard serve`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConnectorConfig {
    /// Control plane HTTPS URL (`https://studio.<tailnet>.ts.net:7500`).
    pub control_url: String,
    /// Optional SOCKS5 proxy address (`127.0.0.1:1055`, e.g. Tailscale userspace sidecar).
    #[serde(default)]
    pub control_socks5: Option<String>,
    /// Yard API v0 base URL (`http://yard.yard-system.svc.cluster.local`).
    pub yard_url: String,
    /// File holding the Yard tenant token (`read,manage` scopes; never `attach`).
    pub yard_token_file: PathBuf,
    /// File holding the one-time `whinv1_` provider invite code (read on first boot if not yet enrolled).
    #[serde(default)]
    pub enroll_code_file: Option<PathBuf>,
    /// Provider label in Wheelhouse (e.g. `mbp-k8s`, `gke-us`).
    pub provider_label: String,
    /// Persistent state directory holding `provider.seed`, `pin.json`, and `cursors.json`.
    pub state_dir: PathBuf,
    /// Bind address for the in-cluster TCP TLS-passthrough relay (default `0.0.0.0:7500`).
    #[serde(default = "default_relay_listen")]
    pub relay_listen: String,
    /// Cluster-reachable `host:port` written into each sandbox's bootstrap as `relay`.
    /// When omitted, defaults to the relay's bound address (handy for local tests).
    #[serde(default)]
    pub relay_advertise: Option<String>,
    /// Bind address for the in-cluster credential refresh HTTP server (default `0.0.0.0:7510`).
    #[serde(default = "default_cred_listen")]
    pub cred_listen: String,
    /// Cluster-reachable URL written into each sandbox's bootstrap as `cred_url`.
    /// When omitted, defaults to `http://<cred_bound_addr>/v1/credential`.
    #[serde(default)]
    pub cred_advertise: Option<String>,
    /// Configured pool mappings.
    pub pools: Vec<PoolMapping>,
    /// Optional Kubernetes Lease for single-leader safety.
    #[serde(default)]
    pub k8s_lease: Option<LeaseConfig>,
    /// Sandbox `whsbx1.` credential TTL in seconds (default 480, max 600).
    #[serde(default)]
    pub cred_ttl_secs: Option<i64>,
    /// Optional explicit seed file for single-leader Codex OAuth refresh management.
    /// Defaults to any pool's `auth_files["codex-auth"]` path when present.
    #[serde(default)]
    pub codex_auth_seed_file: Option<PathBuf>,
    /// Optional override for OpenAI's Codex OAuth token refresh endpoint.
    #[serde(default)]
    pub codex_refresh_url: Option<String>,
    /// Proactive Codex OAuth refresh age threshold in seconds (default 5 days).
    #[serde(default)]
    pub codex_refresh_interval_secs: Option<u64>,
    /// Proactive Codex OAuth refresh lead time before access-token JWT `exp` in seconds (default 4 days).
    #[serde(default)]
    pub codex_expiry_lead_secs: Option<u64>,
    /// Background poll interval for Codex OAuth refresh and Secret re-seed checks (default 60 s).
    #[serde(default)]
    pub codex_poll_interval_secs: Option<u64>,
}

fn default_relay_listen() -> String {
    "0.0.0.0:7500".into()
}

fn default_cred_listen() -> String {
    "0.0.0.0:7510".into()
}

impl ConnectorConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path).with_context(|| format!("reading Yard connector config {}", path.display()))?;
        let mut cfg: Self = serde_json::from_str(&raw).with_context(|| format!("parsing Yard connector config {}", path.display()))?;
        cfg.control_url = cfg.control_url.trim().trim_end_matches('/').to_string();
        cfg.yard_url = cfg.yard_url.trim().trim_end_matches('/').to_string();
        cfg.control_socks5 = cfg.control_socks5.take().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        anyhow::ensure!(enroll::label_ok(&cfg.provider_label), "invalid provider_label {:?}", cfg.provider_label);
        anyhow::ensure!(!cfg.pools.is_empty(), "Yard connector config must define at least one pool");
        let prefix = format!("{}:", cfg.provider_label);
        for p in &cfg.pools {
            let suffix = p.pool.strip_prefix(&prefix).ok_or_else(|| anyhow!("pool {:?} must start with provider prefix {:?}", p.pool, prefix))?;
            anyhow::ensure!(crate::control::pools::name_ok(suffix), "pool {:?} has invalid template suffix {:?}", p.pool, suffix);
        }
        Ok(cfg)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ProviderPin {
    control: ControlId,
    provider: ProviderId,
    enrollment: EnrollmentGen,
    control_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    control_pubkey: Option<String>,
    endpoint: String,
    label: String,
    authority: AuthorityGen,
}

impl ProviderPin {
    fn public_key(&self) -> Result<PublicKey> {
        PublicKey::from_wire(&self.control_key, self.control_pubkey.as_deref())
    }

    fn verify_lines(&self, lines: &str, sig: &str) -> bool {
        enroll::verify_wire(&self.control_key, self.control_pubkey.as_deref(), lines, sig)
    }

    fn verify_rollover(&self, r: &wire::ControlKeyRollover) -> Result<PublicKey> {
        anyhow::ensure!(r.control == self.control, "rollover control mismatch");
        anyhow::ensure!(r.old_key == self.control_key, "rollover old_key mismatch");
        let old_pk = self.public_key()?;
        let new_pk = PublicKey::from_wire(&r.new_key, r.new_pubkey.as_deref())?;
        let lines = r.signed_lines();
        anyhow::ensure!(enroll::verify_lines_with(&old_pk, &lines, &r.old_sig), "rollover old_sig invalid");
        anyhow::ensure!(enroll::verify_lines_with(&new_pk, &lines, &r.new_sig), "rollover new_sig invalid");
        Ok(new_pk)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PersistedCursors {
    commands_acked: u64,
    principal_seq: u64,
    #[serde(default)]
    seen_commands: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct OfferRecord {
    offer: OfferId,
    attempt: AttemptRef,
}

#[derive(Clone, Debug)]
struct QueuedEntry {
    offer: OfferId,
    sandbox: String,
    position: Option<u32>,
    last_sent: Instant,
}

struct SharedState {
    pin: ProviderPin,
    cursors: PersistedCursors,
    pending_events: Vec<WireEvent>,
    /// Offers currently waiting in Yard's `queued` phase, keyed by `OfferId`.
    queued_offers: HashMap<OfferId, QueuedEntry>,
    /// Sandboxes explicitly refused (`reason == "sandbox_refused"`), never reused for new offers.
    refused_sandboxes: HashSet<String>,
    /// Latest known Yard sandbox phases (for deduplicating suspended/resumed/gone events).
    phases: HashMap<String, Phase>,
    draining: bool,
    revoked: bool,
    inv_rev: u64,
}

/// Live handle returned by [`start`] for tests and CLI shutdown.
pub struct RunningConnector {
    pub provider_id: ProviderId,
    pub control_id: ControlId,
    pub relay_addr: SocketAddr,
    pub cred_addr: SocketAddr,
    pub shutdown: Arc<Notify>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl RunningConnector {
    pub fn stop(mut self) {
        self.shutdown.notify_waiters();
        for t in self.tasks.drain(..) {
            t.abort();
        }
    }
}

impl Drop for RunningConnector {
    fn drop(&mut self) {
        self.shutdown.notify_waiters();
        for t in self.tasks.drain(..) {
            t.abort();
        }
    }
}

fn load_or_create_provider_key(state_dir: &Path) -> Result<Key> {
    std::fs::create_dir_all(state_dir).with_context(|| format!("creating {}", state_dir.display()))?;
    #[cfg(unix)]
    let _ = std::fs::set_permissions(state_dir, std::fs::Permissions::from_mode(0o700));
    let seed_path = state_dir.join("provider.seed");
    if seed_path.exists() {
        let raw = std::fs::read_to_string(&seed_path).with_context(|| format!("reading {}", seed_path.display()))?;
        let (alg, seed) = parse_seed_file(&raw).with_context(|| format!("parsing {}", seed_path.display()))?;
        return Key::from_seed_with_alg("yard-provider", alg, seed.as_bytes());
    }
    let seed = ZeroizingSeed::random();
    write_seed_atomic_0600(&seed_path, Algorithm::MlDsa65, &seed)?;
    Key::from_seed_with_alg("yard-provider", Algorithm::MlDsa65, seed.as_bytes())
}

fn save_pin(state_dir: &Path, pin: &ProviderPin) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(pin)?;
    write_secret_atomic_0600(&state_dir.join("pin.json"), &bytes)
}

fn load_pin(state_dir: &Path) -> Result<Option<ProviderPin>> {
    let path = state_dir.join("pin.json");
    if !path.exists() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    Ok(Some(serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?))
}

fn load_cursors(state_dir: &Path) -> PersistedCursors {
    let path = state_dir.join("cursors.json");
    std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

fn save_cursors(state_dir: &Path, cursors: &PersistedCursors) {
    if let Ok(bytes) = serde_json::to_vec(cursors) {
        let _ = write_secret_atomic_0600(&state_dir.join("cursors.json"), &bytes);
    }
}

/// Deterministic affinity label value (32 lowercase hex, within Kubernetes' 63-char label limit).
pub fn affinity_hash(affinity_key: &str) -> String {
    hex::encode(&Sha256::digest(affinity_key.as_bytes())[..16])
}

/// Deterministic Yard sandbox name (`wh-<16 hex>`): valid DNS label, stable on
/// retry of the same offer, and always fresh for a new offer after revoke.
pub fn sandbox_name_for(provider: ProviderId, affinity_key: &str, offer: OfferId) -> String {
    let d = Sha256::digest(format!("wh-yard-sandbox/v1\n{provider}\n{affinity_key}\n{offer}").as_bytes());
    format!("wh-{}", hex::encode(&d[..8]))
}

fn parse_offers_ann(sb: &Sandbox) -> Vec<OfferRecord> {
    sb.annotations.get(ANN_OFFERS).and_then(|s| serde_json::from_str::<Vec<OfferRecord>>(s).ok()).unwrap_or_default()
}

fn map_yard_agent(name: &str) -> Option<AgentApp> {
    match name.trim().to_ascii_lowercase().as_str() {
        "claude" | "claude-code" => Some(AgentApp::ClaudeCode),
        "codex" => Some(AgentApp::Codex),
        "agy" | "antigravity" => Some(AgentApp::Agy),
        "pi" => Some(AgentApp::Pi),
        _ => None,
    }
}

fn map_yard_arch(arch: &str) -> String {
    match arch {
        "arm64" => "aarch64".into(),
        "amd64" => "x86_64".into(),
        other => other.into(),
    }
}

fn build_pool_offers(cfg: &ConnectorConfig, templates: &[YardTemplate]) -> Vec<PoolOffer> {
    let by_name: HashMap<&str, &YardTemplate> = templates.iter().map(|t| (t.name.as_str(), t)).collect();
    let mut offers = Vec::new();
    for m in &cfg.pools {
        let Some(t) = by_name.get(m.template.as_str()) else {
            say!("yard connector: template {:?} for pool {:?} not offered by Yard (skipping)", m.template, m.pool);
            continue;
        };
        let agents: Vec<AgentCap> = if !m.agents.is_empty() {
            m.agents.iter().map(|&app| AgentCap { app, version: None, hooks: true, models: vec![] }).collect()
        } else {
            let mut list: Vec<AgentCap> =
                t.capabilities.agents.iter().filter_map(|a| map_yard_agent(a)).map(|app| AgentCap { app, version: None, hooks: true, models: vec![] }).collect();
            if list.is_empty() {
                list.push(AgentCap { app: AgentApp::ClaudeCode, version: None, hooks: true, models: vec![] });
            }
            list
        };
        let mut tools: BTreeSet<String> = t.capabilities.tools.iter().cloned().collect();
        tools.extend(m.tools.iter().cloned());
        let iso = t.isolation.trim().to_ascii_lowercase();
        if !iso.is_empty() {
            tools.insert(iso.clone());
        }
        let isolation = (!iso.is_empty()).then_some(iso);
        let egress_profile = m.egress_profile.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let caps = Capabilities {
            protocol: ProtocolRange { major: PROTOCOL_MAJOR, minor_min: 0, minor_max: PROTOCOL_MINOR },
            features: [
                "activation.exec_gate",
                "activation.delivery_gate",
                "inputs.v1",
                "results.v1",
                "checkpoints.v1",
                "refresh.v1",
                crate::worker::checks::FEATURE,
                "lineages.v1",
                "finish.v1",
                "subagents.v1",
                wire::TELEMETRY_FEATURE,
                wire::INTERACTIVE_FEATURE,
                wire::PQ_CRYPTO_FEATURE,
                wire::TERMINAL_FEATURE,
            ]
            .into_iter()
            .map(String::from)
            .collect(),
            os: t.capabilities.os.clone(),
            arch: map_yard_arch(&t.capabilities.arch),
            runtimes: vec![RuntimeCap {
                kind: RuntimeKind::Rex,
                version: "1.0.1".into(),
                instance: format!("yard-template-{}", t.name),
                boot: "template".into(),
                create_idempotency: CreateIdempotency::ServerLifetime,
                coverage: true,
                input: InputCaps { readiness: true, paste: true, keys: true, answers: [AgentApp::ClaudeCode, AgentApp::Codex].into() },
            }],
            agents,
            tools,
            workspace: WorkspaceCaps {
                folder: false,
                modes: [IsolationMode::Isolated, IsolationMode::Blind, IsolationMode::Writable].into(),
                local_clone: false,
                bundles: true,
                repos: BTreeSet::new(),
            },
            limits: Limits { slots: 1, disk_free_mb: 8192, max_bundle_mb: m.max_bundle_mb.unwrap_or(256) },
            ephemeral: true,
        };
        let max = match (m.max, t.max) {
            (Some(cap), tmax) if tmax > 0 => Some(cap.min(tmax)),
            (Some(cap), _) => Some(cap),
            (None, tmax) if tmax > 0 => Some(tmax),
            (None, _) => None,
        };
        let prefix = format!("{}:", cfg.provider_label);
        let pool_template = m.pool.strip_prefix(&prefix).unwrap_or(&t.name).to_string();
        offers.push(PoolOffer {
            pool: m.pool.clone(),
            template: pool_template,
            capabilities: caps,
            affinity: m.affinity.unwrap_or(Affinity::Docket),
            max,
            egress_profile,
            isolation,
        });
    }
    offers
}

async fn control_http_client(control_url: &str, relay_local: SocketAddr, timeout: Duration) -> Result<reqwest::Client> {
    let relay_str = format!("127.0.0.1:{}", relay_local.port());
    let mut b = crate::crypto::http_client_builder_for(control_url, Some(&relay_str)).await?;
    b = b.connect_timeout(Duration::from_secs(10)).timeout(timeout);
    b.build().context("building connector control-plane HTTP client")
}

async fn enroll_provider(cfg: &ConnectorConfig, key: &Key, relay_local: SocketAddr) -> Result<ProviderPin> {
    let code_file = cfg.enroll_code_file.as_ref().ok_or_else(|| anyhow!("provider not enrolled and enroll_code_file is not set"))?;
    let code = std::fs::read_to_string(code_file).with_context(|| format!("reading enroll code {}", code_file.display()))?.trim().to_string();
    anyhow::ensure!(!code.is_empty(), "enroll_code_file {} is empty", code_file.display());
    let (_, fp) = enroll::check_code(&code)?;
    let req = Enroll {
        v: 1,
        code: code.clone(),
        kind: EnrollKind::Provider,
        key: key.keyid(),
        pubkey: key.pubkey_base64(),
        label: cfg.provider_label.clone(),
        capabilities: None,
        prior: None,
    };
    let http = control_http_client(&cfg.control_url, relay_local, Duration::from_secs(30)).await?;
    let url = format!("{}/worker/v1/enroll", cfg.control_url);
    // Retry transient transport errors for up to 60 s so the connector smoothly waits
    // for a Tailscale userspace sidecar (`127.0.0.1:1055`) to come up on cold pod start.
    let deadline = Instant::now() + Duration::from_secs(60);
    let res = loop {
        match http.post(&url).json(&req).send().await {
            Ok(r) => break r,
            Err(e) if cfg.control_socks5.is_some() && Instant::now() < deadline => {
                say!("yard connector: waiting to reach {url} via relay ({e}); retrying in 2s");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(e) => return Err(e).with_context(|| format!("enrolling provider at {url}")),
        }
    };
    let status = res.status();
    let body = res.bytes().await?;
    if !status.is_success() {
        bail!("provider enroll refused ({}): {}", status.as_u16(), crate::runtime::redact_secrets(&String::from_utf8_lossy(&body)));
    }
    let e: Enrolled = serde_json::from_slice(&body).context("decoding Enrolled reply")?;
    let ctrl_pk = PublicKey::from_wire(&e.control_key, e.control_pubkey.as_deref()).context("invalid control_key in Enrolled")?;
    anyhow::ensure!(ctrl_pk.fingerprint() == fp, "control plane key fingerprint does not match invite code");
    anyhow::ensure!(enroll::verify_lines_with(&ctrl_pk, &e.signed_lines(&key.keyid(), &code), &e.signature), "Enrolled reply signature did not verify");
    let control_pubkey = (ctrl_pk.alg == Algorithm::MlDsa65).then(|| ctrl_pk.encode_base64());
    let pin = ProviderPin {
        control: e.control,
        provider: ProviderId(e.worker.0),
        enrollment: e.enrollment,
        control_key: e.control_key,
        control_pubkey,
        endpoint: cfg.control_url.clone(),
        label: cfg.provider_label.clone(),
        authority: e.authority,
    };
    save_pin(&cfg.state_dir, &pin)?;
    say!("yard connector: enrolled provider {} ({}) with {} (key {})", pin.label, pin.provider.short(), pin.endpoint, crate::crypto::short_keyid(&key.keyid()));
    Ok(pin)
}

/// Start the Yard connector (TCP relay, credential server, optional K8s Lease,
/// Yard watcher, and control-plane exchange loop).
pub async fn start(cfg: ConnectorConfig) -> Result<RunningConnector> {
    let key = Arc::new(load_or_create_provider_key(&cfg.state_dir)?);
    let yard = YardClient::new(&cfg.yard_url, cfg.yard_token_file.clone())?;
    let shutdown = Arc::new(Notify::new());
    let mut tasks = Vec::new();

    // 1. Start the TCP TLS-passthrough relay first so even initial enrollment
    //    reaches Studio through the Tailscale SOCKS5 sidecar when configured.
    let (target_host, target_port) = parse_target_host_port(&cfg.control_url)?;
    let (relay_addr, relay_task) = start_relay(&cfg.relay_listen, target_host, target_port, cfg.control_socks5.clone(), shutdown.clone()).await?;
    tasks.push(relay_task);

    // 2. Acquire Kubernetes Lease before enrolling or registering with Studio.
    if let Some(lease_cfg) = cfg.k8s_lease.clone() {
        let lease_task = acquire_and_hold(lease_cfg, shutdown.clone(), shutdown.clone()).await?;
        tasks.push(lease_task);
    }

    // 3. Load persisted pin or enroll once using `enroll_code_file`.
    let pin = match load_pin(&cfg.state_dir)? {
        Some(mut p) => {
            if p.endpoint != cfg.control_url {
                p.endpoint = cfg.control_url.clone();
                save_pin(&cfg.state_dir, &p)?;
            }
            p
        }
        None => enroll_provider(&cfg, &key, relay_addr).await?,
    };
    let provider_id = pin.provider;
    let control_id = pin.control;

    // 4. Start the in-cluster sandbox credential refresh server.
    let cred_state =
        CredState { control: pin.control, provider: pin.provider, provider_key: key.clone(), yard: yard.clone(), ttl_secs: cfg.cred_ttl_secs.unwrap_or(DEFAULT_CRED_TTL_SECS) };
    let (cred_addr, cred_task) = start_cred_server(&cfg.cred_listen, cred_state, shutdown.clone()).await?;
    tasks.push(cred_task);

    // 4b. Initialize single-leader Codex OAuth manager (strictly AFTER acquiring the
    //     Kubernetes Lease so two connector pods can never race on a single-use refresh_token).
    let codex_seed = cfg.codex_auth_seed_file.clone().or_else(|| cfg.pools.iter().find_map(|p| p.auth_files.get("codex-auth").cloned()));
    let codex_auth = match codex_seed {
        Some(seed_file) => {
            let codex_cfg = CodexAuthConfig {
                state_dir: cfg.state_dir.clone(),
                seed_file,
                refresh_url: cfg.codex_refresh_url.clone().unwrap_or_else(|| DEFAULT_CODEX_REFRESH_URL.into()),
                refresh_interval: Duration::from_secs(cfg.codex_refresh_interval_secs.unwrap_or(DEFAULT_REFRESH_INTERVAL_SECS)),
                expiry_lead: Duration::from_secs(cfg.codex_expiry_lead_secs.unwrap_or(DEFAULT_EXPIRY_LEAD_SECS)),
            };
            Some(Arc::new(CodexAuthManager::new(codex_cfg)?))
        }
        None => None,
    };

    let relay_advertise = cfg.relay_advertise.clone().unwrap_or_else(|| format!("127.0.0.1:{}", relay_addr.port()));
    let cred_advertise = cfg.cred_advertise.clone().unwrap_or_else(|| format!("http://127.0.0.1:{}/v1/credential", cred_addr.port()));

    let state = Arc::new(Mutex::new(SharedState {
        pin,
        cursors: load_cursors(&cfg.state_dir),
        pending_events: Vec::new(),
        queued_offers: HashMap::new(),
        refused_sandboxes: HashSet::new(),
        phases: HashMap::new(),
        draining: false,
        revoked: false,
        inv_rev: 0,
    }));
    let wake_exchange = Arc::new(Notify::new());

    let runner = Arc::new(Connector {
        cfg: cfg.clone(),
        key,
        yard,
        codex_auth,
        boot: BootId(random_id()),
        relay_local: relay_addr,
        relay_advertise,
        cred_advertise,
        state,
        wake_exchange: wake_exchange.clone(),
        shutdown: shutdown.clone(),
    });

    // 5. Yard event watcher task.
    let r_watch = runner.clone();
    tasks.push(tokio::spawn(async move {
        r_watch.yard_watch_loop().await;
    }));
    // 6. Queued offer renewal task (every 10 s).
    let r_renew = runner.clone();
    tasks.push(tokio::spawn(async move {
        r_renew.queued_renew_loop().await;
    }));
    // 6b. Single-leader Codex OAuth refresh & live sandbox file push loop.
    if runner.codex_auth.is_some() {
        let r_codex = runner.clone();
        tasks.push(tokio::spawn(async move {
            r_codex.codex_refresh_loop().await;
        }));
    }
    // 7. Studio provider register + exchange loop.
    let r_ctrl = runner.clone();
    tasks.push(tokio::spawn(async move {
        r_ctrl.control_loop().await;
    }));

    say!("yard connector ready (provider={}, id={}, relay={relay_addr}, cred={cred_addr})", cfg.provider_label, provider_id.short());
    Ok(RunningConnector { provider_id, control_id, relay_addr, cred_addr, shutdown, tasks })
}

struct Connector {
    cfg: ConnectorConfig,
    key: Arc<Key>,
    yard: YardClient,
    codex_auth: Option<Arc<CodexAuthManager>>,
    boot: BootId,
    relay_local: SocketAddr,
    relay_advertise: String,
    cred_advertise: String,
    state: Arc<Mutex<SharedState>>,
    wake_exchange: Arc<Notify>,
    shutdown: Arc<Notify>,
}

impl Connector {
    fn lock(&self) -> std::sync::MutexGuard<'_, SharedState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn queue_event(&self, lane: Lane, body: EventBody) {
        let raw = serde_json::to_string(&body).expect("event body serializes");
        let digest = Digest::of(raw.as_bytes());
        let mut st = self.lock();
        st.cursors.principal_seq += 1;
        let seq = st.cursors.principal_seq;
        save_cursors(&self.cfg.state_dir, &st.cursors);
        st.pending_events.push(WireEvent { stream: Stream::Principal, seq, event: EventId(random_id()), lane, digest, bytes: raw });
        drop(st);
        self.wake_exchange.notify_waiters();
    }

    fn pin(&self) -> ProviderPin {
        self.lock().pin.clone()
    }

    async fn post_signed(&self, http: &reqwest::Client, path: &str, body: Vec<u8>) -> Result<(u16, reqwest::header::HeaderMap, axum::body::Bytes, String)> {
        let pin = self.pin();
        let now = crate::time::unix_ms();
        let headers = sign_provider_request(&self.key, pin.control, pin.provider, pin.enrollment, "POST", path, &body, now);
        let req_sig = headers.iter().find(|(k, _)| *k == "x-wh-sig").map(|(_, v)| v.clone()).unwrap_or_default();
        let mut rb = http.post(format!("{}{path}", pin.endpoint)).header("content-type", "application/json").body(body);
        for (k, v) in headers {
            rb = rb.header(k, v);
        }
        let res = rb.send().await.with_context(|| format!("POST {}{path}", pin.endpoint))?;
        let status = res.status().as_u16();
        let hdrs = res.headers().clone();
        let bytes = res.bytes().await?;
        Ok((status, hdrs, bytes, req_sig))
    }

    fn build_inventory(&self, sandboxes: &[Sandbox]) -> Inventory {
        let mut st = self.lock();
        st.inv_rev += 1;
        let mut reservations = Vec::new();
        for sb in sandboxes {
            if !sb.phase.is_live_for_affinity() {
                continue;
            }
            for rec in parse_offers_ann(sb) {
                reservations.push(JournalReservation {
                    offer: rec.offer,
                    attempt: rec.attempt,
                    slots: 1,
                    workspace: None,
                    boot: self.boot,
                    lease_until_mono_ms: 0,
                    state: ReservationState::Held,
                });
            }
        }
        Inventory {
            revision: st.inv_rev,
            base: None,
            runtimes: vec![],
            reservations,
            launches: vec![],
            capacity: CapacityNow { slots_free: 0, slots_total: 0, unmanaged_agents: 0, disk_free_mb: 0, draining: st.draining },
            subagents: vec![],
        }
    }

    async fn control_loop(&self) {
        let mut backoff = Duration::from_secs(1);
        loop {
            if self.lock().revoked {
                say!("yard connector: provider revoked; stopping control-plane loop");
                return;
            }
            let r = self.run_session().await;
            if self.lock().revoked {
                say!("yard connector: provider revoked; exiting session loop");
                return;
            }
            match r {
                Ok(()) => backoff = Duration::from_secs(1),
                Err(e) => {
                    say!("yard connector: control-plane session ended: {e:#}; reconnecting in {} ms", backoff.as_millis());
                    tokio::select! {
                        _ = self.shutdown.notified() => return,
                        _ = tokio::time::sleep(backoff) => {}
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                }
            }
        }
    }

    async fn probe_health(&self) -> ProviderHealth {
        let (yard_ok, yard_error) = match self.yard.templates().await {
            Ok(_) => (true, None),
            Err(e) => (false, Some(crate::runtime::redact_secrets(&format!("{e:#}")))),
        };
        let (codex_auth, codex_auth_detail) = match &self.codex_auth {
            Some(mgr) => {
                let (st, detail) = mgr.health().await;
                (Some(st), detail)
            }
            None => (Some("unconfigured".into()), None),
        };
        let (tailscale_socks5_ok, tailscale_error) = match self.cfg.control_socks5.as_deref() {
            Some(addr) => match check_socks5(addr).await {
                Ok(()) => (Some(true), None),
                Err(e) => (Some(false), Some(format!("{e:#}"))),
            },
            None => (None, None),
        };
        ProviderHealth { yard_ok, yard_error, codex_auth, codex_auth_detail, tailscale_socks5_ok, tailscale_error, checked_at: Some(crate::time::now_ms()) }
    }

    async fn run_session(&self) -> Result<()> {
        let pin = self.pin();
        let http = control_http_client(&pin.endpoint, self.relay_local, Duration::from_secs(35)).await?;
        let templates = self.yard.templates().await.context("fetching Yard templates")?;
        let pools = build_pool_offers(&self.cfg, &templates);
        let prov_hex = pin.provider.hex();
        let sb_list = self.yard.list_sandboxes(&[(LABEL_PROVIDER, &prov_hex)]).await.context("listing Yard sandboxes")?;
        {
            let mut st = self.lock();
            for sb in &sb_list.sandboxes {
                st.phases.insert(sb.name.clone(), sb.phase);
                if sb.phase == Phase::Queued {
                    for rec in parse_offers_ann(sb) {
                        st.queued_offers.entry(rec.offer).or_insert_with(|| QueuedEntry {
                            offer: rec.offer,
                            sandbox: sb.name.clone(),
                            position: sb.position,
                            last_sent: Instant::now() - QUEUED_RENEW_INTERVAL,
                        });
                    }
                }
            }
        }
        let inventory = self.build_inventory(&sb_list.sandboxes);
        let (commands_acked, principal_seq) = {
            let st = self.lock();
            (st.cursors.commands_acked, st.cursors.principal_seq)
        };
        let written = if principal_seq > 0 { vec![StreamCursor { stream: Stream::Principal, seq: principal_seq }] } else { vec![] };
        let reg = Register {
            v: PROTOCOL_MAJOR,
            minor_min: 0,
            minor_max: PROTOCOL_MINOR,
            control: pin.control,
            principal: Principal::Provider { provider: pin.provider, enrollment: pin.enrollment },
            boot: self.boot,
            capabilities: None,
            pools,
            inventory,
            cursors: Cursors { commands_acked, written },
            config_report: None,
        };
        let (status, headers, body, req_sig) = self.post_signed(&http, "/worker/v1/register", serde_json::to_vec(&reg)?).await?;
        if !(200..300).contains(&status) {
            self.check_final_refusal(&pin, status, &headers, &body, &req_sig);
            bail!("register returned {status}: {}", crate::runtime::redact_secrets(&String::from_utf8_lossy(&body)));
        }
        let welcome: Welcome = serde_json::from_slice(&body).context("decoding Welcome")?;
        self.verify_welcome(&welcome, &headers, &body)?;
        self.apply_acks(&welcome.acks);
        say!("yard connector: registered with {} (session {}, {} pool(s))", pin.endpoint, welcome.header.session.short(), reg.pools.len());

        let mut header: Header = welcome.header;
        let max_wait_ms = welcome.tuning.max_wait_ms.clamp(1_000, 10_000);
        let mut last_health_at: Option<Instant> = None;
        loop {
            let notified = self.wake_exchange.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let (ack_commands, events, wait_ms) = {
                let st = self.lock();
                let evs: Vec<WireEvent> = st.pending_events.iter().take(welcome.tuning.max_events as usize).cloned().collect();
                let w = if evs.is_empty() { max_wait_ms } else { 0 };
                (st.cursors.commands_acked, evs, w)
            };
            let provider_health = if last_health_at.is_none_or(|t| t.elapsed() >= HEALTH_REPORT_INTERVAL) {
                last_health_at = Some(Instant::now());
                Some(self.probe_health().await)
            } else {
                None
            };
            let idle = events.is_empty();
            let req = ExchangeRequest {
                header: header.clone(),
                ack_commands,
                events,
                inventory: None,
                wait_ms,
                rpc_replies: vec![],
                config_report: None,
                capabilities: None,
                provider_health,
            };
            let fut = self.post_signed(&http, "/worker/v1/exchange", serde_json::to_vec(&req)?);
            let res = tokio::select! {
                _ = self.shutdown.notified() => return Ok(()),
                res = fut => Some(res),
                _ = &mut notified, if idle => None,
            };
            let Some(res) = res else { continue };
            let (status, headers, body, req_sig) = res?;
            let cur_pin = self.pin();
            if !(200..300).contains(&status) {
                self.check_final_refusal(&cur_pin, status, &headers, &body, &req_sig);
                bail!("exchange returned {status}: {}", crate::runtime::redact_secrets(&String::from_utf8_lossy(&body)));
            }
            let reply = self.verify_exchange(&cur_pin, header.session, &headers, &body)?;
            header = reply.header;
            self.apply_acks(&reply.acks);
            for cmd in reply.commands {
                if let Err(e) = self.apply_command(&cmd).await {
                    say!("yard connector: command {} failed: {e:#}", cmd.cmd_seq);
                }
            }
            if self.lock().revoked {
                return Ok(());
            }
            if self.lock().pending_events.is_empty() && wait_ms == 0 {
                tokio::select! {
                    _ = self.shutdown.notified() => return Ok(()),
                    _ = self.wake_exchange.notified() => {}
                    _ = tokio::time::sleep(Duration::from_millis(25)) => {}
                }
            }
        }
    }

    fn check_final_refusal(&self, pin: &ProviderPin, status: u16, headers: &reqwest::header::HeaderMap, body: &[u8], req_sig: &str) {
        if status != 401 {
            return;
        }
        let Some(sig) = headers.get("x-wh-control-sig").and_then(|v| v.to_str().ok()) else { return };
        let verified = [pin.enrollment, 0].iter().any(|&n| {
            let lines = wire::refusal_lines(pin.control, &pin.provider.hex(), n, status, body, req_sig.as_bytes());
            pin.verify_lines(&lines, sig)
        });
        if !verified {
            return;
        }
        let refusal = serde_json::from_slice::<serde_json::Value>(body).ok().and_then(|v| v["refusal"].as_str().map(str::to_string));
        if matches!(refusal.as_deref(), Some("revoked" | "not_enrolled")) {
            say!("yard connector: received verified final 401 ({:?}); stopping", refusal);
            self.lock().revoked = true;
            self.shutdown.notify_waiters();
        }
    }

    fn verify_welcome(&self, w: &Welcome, headers: &reqwest::header::HeaderMap, body: &[u8]) -> Result<()> {
        let mut pin = self.pin();
        let reply_sig = headers.get("x-wh-control-sig").and_then(|v| v.to_str().ok()).ok_or_else(|| anyhow!("Welcome missing x-wh-control-sig"))?;
        let sig = w.signature.as_deref().ok_or_else(|| anyhow!("Welcome missing body signature"))?;
        let reply_lines = wire::register_reply_lines(pin.control, w.header.session, body);
        let welcome_lines = w.signed_lines();
        if !(pin.verify_lines(&reply_lines, reply_sig) && pin.verify_lines(&welcome_lines, sig)) {
            if let Some(ref rot) = w.control_key_rollover
                && rot.old_key == pin.control_key
            {
                let new_pk = pin.verify_rollover(rot)?;
                anyhow::ensure!(enroll::verify_lines_with(&new_pk, &reply_lines, reply_sig), "Welcome reply sig invalid under rolled-over key");
                anyhow::ensure!(enroll::verify_lines_with(&new_pk, &welcome_lines, sig), "Welcome sig invalid under rolled-over key");
                pin.control_key = new_pk.keyid();
                pin.control_pubkey = (new_pk.alg == Algorithm::MlDsa65).then(|| new_pk.encode_base64());
                save_pin(&self.cfg.state_dir, &pin)?;
                self.lock().pin = pin;
            } else {
                bail!("Welcome signature did not verify under pinned control key");
            }
        }
        Ok(())
    }

    fn verify_exchange(&self, pin: &ProviderPin, session: SessionId, headers: &reqwest::header::HeaderMap, body: &[u8]) -> Result<ExchangeResponse> {
        let sig = headers.get("x-wh-control-sig").and_then(|v| v.to_str().ok()).ok_or_else(|| anyhow!("ExchangeResponse missing x-wh-control-sig"))?;
        let lines = wire::exchange_reply_lines(pin.control, session, body);
        if pin.verify_lines(&lines, sig) {
            return serde_json::from_slice(body).context("decoding ExchangeResponse");
        }
        let candidate: ExchangeResponse = serde_json::from_slice(body).context("decoding ExchangeResponse for rollover check")?;
        let rot = candidate
            .commands
            .iter()
            .find_map(|c| match &c.body {
                Command::RotateControlKey(r) if r.old_key == pin.control_key => Some(r),
                _ => None,
            })
            .ok_or_else(|| anyhow!("ExchangeResponse signature invalid"))?;
        let new_pk = pin.verify_rollover(rot)?;
        anyhow::ensure!(enroll::verify_lines_with(&new_pk, &lines, sig), "ExchangeResponse sig invalid under rolled-over key");
        let mut updated = pin.clone();
        updated.control_key = new_pk.keyid();
        updated.control_pubkey = (new_pk.alg == Algorithm::MlDsa65).then(|| new_pk.encode_base64());
        save_pin(&self.cfg.state_dir, &updated)?;
        self.lock().pin = updated;
        Ok(candidate)
    }

    fn apply_acks(&self, acks: &[StreamCursor]) {
        let mut st = self.lock();
        for a in acks {
            if a.stream == Stream::Principal {
                st.pending_events.retain(|e| e.stream != Stream::Principal || e.seq > a.seq);
            }
        }
    }

    fn mark_command_seen(&self, cmd: &WireCommand) -> bool {
        let id = cmd.command.hex();
        let mut st = self.lock();
        if st.cursors.seen_commands.iter().any(|s| s == &id) {
            if cmd.cmd_seq > st.cursors.commands_acked {
                st.cursors.commands_acked = cmd.cmd_seq;
                save_cursors(&self.cfg.state_dir, &st.cursors);
            }
            return false;
        }
        st.cursors.seen_commands.push(id);
        if st.cursors.seen_commands.len() > 2048 {
            let drain = st.cursors.seen_commands.len() - 2048;
            st.cursors.seen_commands.drain(..drain);
        }
        if cmd.cmd_seq > st.cursors.commands_acked {
            st.cursors.commands_acked = cmd.cmd_seq;
        }
        save_cursors(&self.cfg.state_dir, &st.cursors);
        true
    }

    async fn apply_command(&self, cmd: &WireCommand) -> Result<()> {
        if !self.mark_command_seen(cmd) {
            return Ok(());
        }
        match &cmd.body {
            Command::ReserveCapacity(rc) => self.handle_reserve(rc).await?,
            Command::Wake(w) => self.handle_wake(w).await?,
            Command::ReleaseSandbox(rs) => self.handle_release(rs).await?,
            Command::Drain(_) => {
                self.lock().draining = true;
                self.queue_event(Lane::Control, EventBody::Drained { active: vec![] });
            }
            Command::Undrain => {
                self.lock().draining = false;
                self.queue_event(Lane::Control, EventBody::Drained { active: vec![] });
            }
            Command::Revoke(r) => {
                say!("yard connector: revoked by control plane ({})", r.reason);
                self.lock().revoked = true;
            }
            Command::RotateControlKey(rot) => {
                let mut pin = self.pin();
                if pin.control_key != rot.new_key {
                    let new_pk = pin.verify_rollover(rot)?;
                    pin.control_key = new_pk.keyid();
                    pin.control_pubkey = (new_pk.alg == Algorithm::MlDsa65).then(|| new_pk.encode_base64());
                    save_pin(&self.cfg.state_dir, &pin)?;
                    self.lock().pin = pin;
                }
            }
            _ => {
                self.queue_event(
                    Lane::Control,
                    EventBody::CommandRejected { command: cmd.command, reason: ReasonCode::Other, detail: "provider takes only provider commands".into() },
                );
            }
        }
        Ok(())
    }

    async fn handle_reserve(&self, rc: &ReserveCapacity) -> Result<()> {
        let Some(mapping) = self.cfg.pools.iter().find(|p| p.pool == rc.pool).cloned() else {
            self.queue_event(Lane::Run, EventBody::CapacityDeclined { offer: rc.offer, reason: ReasonCode::UnsupportedMode });
            return Ok(());
        };
        if self.lock().draining {
            self.queue_event(Lane::Run, EventBody::CapacityDeclined { offer: rc.offer, reason: ReasonCode::Declined });
            return Ok(());
        }
        let pin = self.pin();
        let prov_hex = pin.provider.hex();
        let aff_hash = affinity_hash(&rc.affinity_key);
        let offer_rec = OfferRecord { offer: rc.offer, attempt: rc.attempt };

        // 1. Look for an existing live sandbox owned by this provider for the same affinity & template.
        // Never reuse when the pool mapping sets `affinity = none`, and never double-book a
        // single-slot Yard sandbox that already holds another active offer in `ANN_OFFERS`.
        if mapping.affinity != Some(Affinity::None) {
            let existing = self.yard.list_sandboxes(&[(LABEL_PROVIDER, &prov_hex), (LABEL_AFFINITY, &aff_hash)]).await?;
            let refused = self.lock().refused_sandboxes.clone();
            if let Some(sb) = existing.sandboxes.into_iter().find(|s| {
                if s.template != mapping.template || !s.phase.is_live_for_affinity() || refused.contains(&s.name) {
                    return false;
                }
                let existing_offers = parse_offers_ann(s);
                if existing_offers.iter().any(|o| o.offer == rc.offer || o.attempt == rc.attempt) {
                    return true;
                }
                // Yard sandboxes currently have `slots == 1`: do not reuse if another offer is still active.
                existing_offers.is_empty()
            }) {
                let mut sb = if matches!(sb.phase, Phase::Paused | Phase::Released) { self.yard.resume_sandbox(&sb.name).await? } else { sb };
                if mapping.auth_files.contains_key("codex-auth") {
                    self.refresh_and_push_codex_auth_to(&sb.name).await;
                }
                sb = self.append_offer_annotation(&sb, &offer_rec).await?;
                self.finish_reservation(rc.offer, &sb);
                return Ok(());
            }
        }

        // 2. Otherwise create a fresh Yard sandbox with a deterministic name & ML-DSA-65 receipt key.
        let name = sandbox_name_for(pin.provider, &rc.affinity_key, rc.offer);
        let receipt_seed = ZeroizingSeed::random();
        let receipt_key = Key::from_seed_with_alg(&name, Algorithm::MlDsa65, receipt_seed.as_bytes())?;
        let rk_id = receipt_key.keyid();
        let rk_pub = receipt_key.pubkey_base64();

        let bootstrap = SandboxBootstrap {
            control: pin.control,
            control_key: pin.control_key.clone(),
            control_pubkey: pin.control_pubkey.clone(),
            control_url: pin.endpoint.clone(),
            relay: Some(self.relay_advertise.clone()),
            provider: pin.provider,
            sandbox: name.clone(),
            cred_url: self.cred_advertise.clone(),
            receipt_seed_file: None,
            state_dir: None,
            workspace_root: None,
            run_dir: None,
            socket: None,
            wrapper: None,
            rex_socket: None,
            idle_probe_listen: None,
            agents: mapping.agents.clone(),
            tools: mapping.tools.clone(),
            slots: Some(1),
            max_bundle_mb: mapping.max_bundle_mb,
            agent_path: None,
        };
        let bootstrap_bytes = serde_json::to_vec(&bootstrap)?;
        let seed_text = format_seed_file(Algorithm::MlDsa65, &receipt_seed);

        let mut labels = BTreeMap::new();
        labels.insert(LABEL_PROVIDER.into(), prov_hex);
        labels.insert(LABEL_AFFINITY.into(), aff_hash);

        let mut annotations = BTreeMap::new();
        annotations.insert(ANN_RECEIPT_KEY.into(), rk_id);
        if let Some(pub_b64) = rk_pub {
            annotations.insert(ANN_RECEIPT_PUBKEY.into(), pub_b64);
        }
        annotations.insert(ANN_OFFERS.into(), serde_json::to_string(&vec![&offer_rec])?);

        let ttl = mapping.sandbox_ttl.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let mut spec = SandboxSpec { template: mapping.template.clone(), labels, annotations, env: BTreeMap::new(), files: BTreeMap::new(), idle: mapping.idle.clone(), ttl };
        spec.add_file_bytes("receipt-seed", seed_text.as_bytes());
        spec.add_file_bytes("bootstrap", &bootstrap_bytes);
        if let Some(tok_path) = &mapping.model_token_file {
            if tok_path.exists() {
                let tok = std::fs::read(tok_path).with_context(|| format!("reading model_token_file {}", tok_path.display()))?;
                if !tok.is_empty() {
                    let slot = mapping.model_token_slot_for(&tok);
                    if slot != "receipt-seed" && slot != "bootstrap" {
                        spec.add_file_bytes(slot, &tok);
                    }
                }
            } else {
                say!("yard connector: model_token_file {} not found; creating sandbox {} without it", tok_path.display(), name);
            }
        }
        for (slot, path) in &mapping.auth_files {
            if slot == "receipt-seed" || slot == "bootstrap" || slot.is_empty() {
                continue;
            }
            if slot == "codex-auth"
                && let Some(mgr) = &self.codex_auth
            {
                match mgr.sandbox_auth_bytes().await {
                    Ok(Some(bytes)) => spec.add_file_bytes(slot, &bytes),
                    Ok(None) => {}
                    Err(e) => say!("yard connector: Codex auth manager failed for sandbox {name}: {e:#}"),
                }
                continue;
            }
            if path.exists() {
                let bytes = std::fs::read(path).with_context(|| format!("reading auth_files[{slot:?}] {}", path.display()))?;
                if !bytes.is_empty() {
                    spec.add_file_bytes(slot, &bytes);
                }
            }
        }

        match self.yard.put_sandbox(&name, &spec).await {
            Ok(PutOutcome::Created(sb) | PutOutcome::Existing(sb) | PutOutcome::Conflict(sb)) => {
                // On 409 Conflict (retry after restart), adopt the existing sandbox's receipt key annotations.
                self.finish_reservation(rc.offer, &sb);
            }
            Err(e) => {
                say!("yard connector: PUT /v1/sandboxes/{name} failed: {e:#}");
                self.queue_event(Lane::Run, EventBody::CapacityDeclined { offer: rc.offer, reason: ReasonCode::PrepareFailed });
            }
        }
        Ok(())
    }

    async fn append_offer_annotation(&self, initial: &Sandbox, rec: &OfferRecord) -> Result<Sandbox> {
        let mut sb = initial.clone();
        for _ in 0..3 {
            let mut offers = parse_offers_ann(&sb);
            if offers.iter().any(|o| o.offer == rec.offer) {
                return Ok(sb);
            }
            offers.push(rec.clone());
            let mut patch = BTreeMap::new();
            patch.insert(ANN_OFFERS.into(), Some(serde_json::to_string(&offers)?));
            match self.yard.patch_sandbox(&sb.name, &sb.revision, patch).await? {
                PatchOutcome::Updated(next) => return Ok(next),
                PatchOutcome::PreconditionFailed(Some(latest)) => sb = latest,
                PatchOutcome::PreconditionFailed(None) => {
                    sb = self.yard.get_sandbox(&sb.name).await?.ok_or_else(|| anyhow!("sandbox {} vanished during PATCH", sb.name))?;
                }
            }
        }
        Ok(sb)
    }

    fn finish_reservation(&self, offer: OfferId, sb: &Sandbox) {
        let pin = self.pin();
        self.lock().phases.insert(sb.name.clone(), sb.phase);
        match sb.phase {
            Phase::Queued => {
                self.lock().queued_offers.insert(offer, QueuedEntry { offer, sandbox: sb.name.clone(), position: sb.position, last_sent: Instant::now() });
                self.queue_event(Lane::Run, EventBody::CapacityQueued { offer, position: sb.position });
            }
            Phase::Starting | Phase::Ready => {
                self.lock().queued_offers.remove(&offer);
                let Some(rk) = sb.annotations.get(ANN_RECEIPT_KEY).cloned() else {
                    say!("yard connector: sandbox {} missing {ANN_RECEIPT_KEY}; declining offer {}", sb.name, offer.short());
                    self.queue_event(Lane::Run, EventBody::CapacityDeclined { offer, reason: ReasonCode::PrepareFailed });
                    return;
                };
                let rpk = sb.annotations.get(ANN_RECEIPT_PUBKEY).cloned();
                let worker = enroll::sandbox_worker(pin.provider, &sb.name);
                self.queue_event(Lane::Run, EventBody::CapacityReserved { offer, sandbox: sb.name.clone(), worker, receipt_key: rk, receipt_pubkey: rpk });
            }
            Phase::Failed | Phase::Deleted | Phase::Paused | Phase::Released => {
                self.lock().queued_offers.remove(&offer);
                self.queue_event(Lane::Run, EventBody::CapacityDeclined { offer, reason: ReasonCode::PrepareFailed });
            }
        }
    }

    async fn handle_wake(&self, w: &Wake) -> Result<()> {
        match self.yard.resume_sandbox(&w.sandbox).await {
            Ok(sb) => {
                self.lock().phases.insert(sb.name.clone(), sb.phase);
                if self.pool_uses_codex_auth(&sb.template) {
                    self.refresh_and_push_codex_auth_to(&sb.name).await;
                }
                self.queue_event(Lane::Control, EventBody::SandboxResumed { sandbox: sb.name });
            }
            Err(e) => {
                say!("yard connector: wake {} failed: {e:#}", w.sandbox);
            }
        }
        Ok(())
    }

    fn pool_uses_codex_auth(&self, template: &str) -> bool {
        self.cfg.pools.iter().any(|p| p.template == template && p.auth_files.contains_key("codex-auth"))
    }

    async fn refresh_and_push_codex_auth_to(&self, sandbox_name: &str) {
        let Some(mgr) = &self.codex_auth else { return };
        match mgr.sandbox_auth_bytes().await {
            Ok(Some(bytes)) => {
                if let Err(e) = self.yard.put_sandbox_file(sandbox_name, "codex-auth", &bytes).await {
                    say!("yard codex-auth: pushing codex-auth to sandbox {sandbox_name} failed: {e:#}");
                }
            }
            Ok(None) => {}
            Err(e) => say!("yard codex-auth: preparing sandbox auth failed: {e:#}"),
        }
    }

    async fn push_codex_auth_to_live_sandboxes(&self, bytes: &[u8]) {
        let prov_hex = self.pin().provider.hex();
        let list = match self.yard.list_sandboxes(&[(LABEL_PROVIDER, &prov_hex)]).await {
            Ok(l) => l,
            Err(e) => {
                say!("yard codex-auth: listing live sandboxes for token push failed: {e:#}");
                return;
            }
        };
        let mut pushed = 0usize;
        for sb in &list.sandboxes {
            if !sb.phase.is_live_for_affinity() || !self.pool_uses_codex_auth(&sb.template) {
                continue;
            }
            match self.yard.put_sandbox_file(&sb.name, "codex-auth", bytes).await {
                Ok(_) => pushed += 1,
                Err(e) => say!("yard codex-auth: pushing rotated auth to sandbox {} failed: {e:#}", sb.name),
            }
        }
        if pushed > 0 {
            say!("yard codex-auth: pushed refreshed stripped auth.json to {pushed} live sandbox(es)");
        }
    }

    async fn codex_refresh_loop(&self) {
        let Some(mgr) = self.codex_auth.clone() else { return };
        let poll = Duration::from_secs(self.cfg.codex_poll_interval_secs.unwrap_or(DEFAULT_POLL_INTERVAL_SECS).max(1));
        // On connector startup, sync/refresh and reconcile any live sandboxes
        // that may have missed a push across a connector restart (Yard file PUT
        // is a no-op when bytes are unchanged).
        match mgr.sandbox_auth_bytes().await {
            Ok(Some(bytes)) => self.push_codex_auth_to_live_sandboxes(&bytes).await,
            Ok(None) => {}
            Err(e) => say!("yard codex-auth: startup sync failed: {e:#}"),
        }
        loop {
            tokio::select! {
                _ = self.shutdown.notified() => return,
                _ = tokio::time::sleep(poll) => {}
            }
            match mgr.tick().await {
                Ok(TickOutcome::Updated(bytes)) => {
                    self.push_codex_auth_to_live_sandboxes(&bytes).await;
                }
                Ok(TickOutcome::NotConfigured | TickOutcome::Unchanged) => {}
                Err(e) => say!("yard codex-auth: refresh tick failed: {e:#}"),
            }
        }
    }

    async fn clear_offers_annotation(&self, initial: &Sandbox) {
        let mut sb = initial.clone();
        for _ in 0..3 {
            if parse_offers_ann(&sb).is_empty() {
                return;
            }
            let mut patch = BTreeMap::new();
            patch.insert(ANN_OFFERS.into(), None);
            match self.yard.patch_sandbox(&sb.name, &sb.revision, patch).await {
                Ok(PatchOutcome::Updated(_)) => return,
                Ok(PatchOutcome::PreconditionFailed(Some(latest))) => sb = latest,
                Ok(PatchOutcome::PreconditionFailed(None)) => match self.yard.get_sandbox(&sb.name).await {
                    Ok(Some(latest)) => sb = latest,
                    _ => return,
                },
                Err(e) => {
                    say!("yard connector: clearing {ANN_OFFERS} on released sandbox {} failed: {e:#}", sb.name);
                    return;
                }
            }
        }
    }

    async fn handle_release(&self, rs: &ReleaseSandbox) -> Result<()> {
        let refused = rs.reason.as_deref() == Some("sandbox_refused");
        if refused {
            self.lock().refused_sandboxes.insert(rs.sandbox.clone());
        }
        let keep_volume = if refused { false } else { rs.keep_volume };
        let res = self.yard.delete_sandbox(&rs.sandbox, keep_volume).await?;
        let volume_kept = match res {
            Some(sb) => {
                self.lock().phases.insert(sb.name.clone(), sb.phase);
                let kept = keep_volume && sb.phase == Phase::Released;
                if kept {
                    self.clear_offers_annotation(&sb).await;
                }
                kept
            }
            None => false,
        };
        self.lock().queued_offers.retain(|_, q| q.sandbox != rs.sandbox);
        self.queue_event(Lane::Run, EventBody::SandboxGone { sandbox: rs.sandbox.clone(), volume_kept });
        Ok(())
    }

    async fn queued_renew_loop(&self) {
        loop {
            tokio::select! {
                _ = self.shutdown.notified() => return,
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
            let due: Vec<(OfferId, Option<u32>)> = {
                let mut st = self.lock();
                let now = Instant::now();
                let mut out = Vec::new();
                for entry in st.queued_offers.values_mut() {
                    if now.duration_since(entry.last_sent) >= QUEUED_RENEW_INTERVAL {
                        entry.last_sent = now;
                        out.push((entry.offer, entry.position));
                    }
                }
                out
            };
            for (offer, position) in due {
                self.queue_event(Lane::Run, EventBody::CapacityQueued { offer, position });
            }
        }
    }

    async fn yard_watch_loop(&self) {
        let prov_hex = self.pin().provider.hex();
        let mut cursor: Option<String> = None;
        loop {
            if cursor.is_none() {
                match self.yard.list_sandboxes(&[(LABEL_PROVIDER, &prov_hex)]).await {
                    Ok(list) => {
                        for sb in &list.sandboxes {
                            self.reconcile_sandbox_state(sb);
                        }
                        cursor = Some(list.cursor);
                    }
                    Err(e) => {
                        say!("yard watch: list_sandboxes failed: {e:#}");
                        tokio::select! {
                            _ = self.shutdown.notified() => return,
                            _ = tokio::time::sleep(Duration::from_secs(3)) => continue,
                        }
                    }
                }
            }
            let label_filter = [(LABEL_PROVIDER, prov_hex.as_str())];
            let fut = self.yard.watch_events(cursor.as_deref(), 25, &label_filter);
            let outcome = tokio::select! {
                _ = self.shutdown.notified() => return,
                res = fut => res,
            };
            match outcome {
                Ok(WatchOutcome::CursorExpired) => {
                    say!("yard watch: cursor expired (410); relisting sandboxes");
                    cursor = None;
                }
                Ok(WatchOutcome::Page(page)) => {
                    cursor = Some(page.cursor);
                    for ev in page.events {
                        if let YardEvent::Sandbox(se) = ev {
                            self.on_sandbox_event(&se).await;
                        }
                    }
                }
                Err(e) => {
                    say!("yard watch: events poll failed: {e:#}");
                    tokio::select! {
                        _ = self.shutdown.notified() => return,
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                    }
                }
            }
        }
    }

    fn reconcile_sandbox_state(&self, sb: &Sandbox) {
        let pending: Vec<OfferId> = self.lock().queued_offers.iter().filter(|(_, q)| q.sandbox == sb.name).map(|(o, _)| *o).collect();
        if !pending.is_empty() && sb.phase != Phase::Queued {
            for offer in pending {
                self.finish_reservation(offer, sb);
            }
        } else {
            self.lock().phases.insert(sb.name.clone(), sb.phase);
        }
    }

    async fn on_sandbox_event(&self, ev: &SandboxEvent) {
        let prev = self.lock().phases.insert(ev.sandbox.clone(), ev.phase);
        let pending_offers: Vec<OfferId> = self.lock().queued_offers.iter().filter(|(_, q)| q.sandbox == ev.sandbox).map(|(o, _)| *o).collect();

        if !pending_offers.is_empty() {
            match ev.phase {
                Phase::Queued => {
                    let mut st = self.lock();
                    for o in &pending_offers {
                        if let Some(q) = st.queued_offers.get_mut(o) {
                            q.position = ev.position;
                        }
                    }
                }
                Phase::Starting | Phase::Ready => {
                    if let Ok(Some(sb)) = self.yard.get_sandbox(&ev.sandbox).await {
                        for offer in pending_offers {
                            self.finish_reservation(offer, &sb);
                        }
                    }
                }
                Phase::Failed | Phase::Deleted => {
                    for offer in pending_offers {
                        self.lock().queued_offers.remove(&offer);
                        self.queue_event(Lane::Run, EventBody::CapacityDeclined { offer, reason: ReasonCode::PrepareFailed });
                    }
                }
                _ => {}
            }
        }

        if prev == Some(ev.phase) {
            return;
        }
        match ev.kind {
            SandboxEventType::Paused => {
                self.queue_event(Lane::Control, EventBody::SandboxSuspended { sandbox: ev.sandbox.clone() });
            }
            SandboxEventType::Resumed => {
                self.queue_event(Lane::Control, EventBody::SandboxResumed { sandbox: ev.sandbox.clone() });
            }
            SandboxEventType::Released => {
                self.queue_event(Lane::Run, EventBody::SandboxGone { sandbox: ev.sandbox.clone(), volume_kept: true });
            }
            SandboxEventType::Deleted => {
                self.queue_event(Lane::Run, EventBody::SandboxGone { sandbox: ev.sandbox.clone(), volume_kept: false });
            }
            _ => {}
        }
    }
}
