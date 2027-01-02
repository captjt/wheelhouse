//! Kubernetes / Yard sandbox worker mode (`wh worker serve --sandbox`).
//!
//! Runs inside a dedicated `worker` container beside the `rex` and `deckhand`
//! containers in a Yard sandbox pod:
//!
//! - Holds the sandbox's private receipt signing key (`/run/yard/files/receipt-seed`)
//!   and journal (`/var/lib/wh-worker`) strictly inside the `worker` container,
//!   never mounted in `rex`.
//! - Authenticates every control-plane HTTP and WebSocket request with a short-lived
//!   `Authorization: Bearer whsbx1.…` credential refreshed from the in-cluster
//!   connector (`cred_url`), proving possession of the receipt key via an
//!   ML-DSA-65 (or legacy Ed25519) signature over `wh-sbx-cred-req/v1`.
//! - Routes outbound TLS to the control plane through the connector's TCP
//!   passthrough relay (`relay`), preserving end-to-end TLS SNI and certificate
//!   verification against the control plane's own hostname.
//! - Prepares Git workspaces from bundles under `workspace_root` (default
//!   `/home/agent/work/wh`, on the shared persistent PVC) and writes scoped
//!   `whrun1_` run tokens under `run_dir` (default `/run/wh/runs`, on the pod's
//!   in-memory `shared_dirs`).
//! - Serves ONLY the wrapper activation endpoints (`/worker/local/v1/*`) on
//!   `socket` (default `/run/wh/activate.sock`, mode `0600`) so the `rex`
//!   container can execute `wh __activate` without exposing worker keys or
//!   admin routes; the agent's own `wh` and hooks call Studio directly via
//!   `WH_CONTROL` + `WH_CONTROL_RELAY` + `WH_RUN_TOKEN_FILE`.
//! - Serves Yard's idle probe on `idle_probe_listen` (default `127.0.0.1:7400`,
//!   `GET /busy`) so `deckhand` never pauses the pod while a workspace prepare,
//!   activation, check, result collection, checkpoint, or outbox flush is active.

use anyhow::{Context, Result, bail};
use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::routing::get;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

use super::observe::StandaloneMirrorObserve;
use super::remote::Pin;
use super::rex::{RexAdapter, RexSetting};
use super::signer::ReceiptSigner;
use super::{Settings, Worker};
use crate::control::enroll;
use crate::execution::ids::{BootId, ControlId, ProviderId, WorkerId};
use crate::execution::journal::ReservationState;
use crate::execution::spec::AgentApp;
use crate::mirror::Mirror;

/// Default bootstrap JSON path written by the Yard connector into the `worker` container's file slot.
pub const DEFAULT_BOOTSTRAP_PATH: &str = "/run/yard/files/bootstrap";
/// Default private receipt seed file path (mounted ONLY in the `worker` container).
pub const DEFAULT_RECEIPT_SEED_PATH: &str = "/run/yard/files/receipt-seed";
/// Default private worker state directory (journal + synced seed, NOT on `/home/agent`).
pub const DEFAULT_STATE_DIR: &str = "/var/lib/wh-worker";
/// Default shared workspace root on the sandbox home PVC (pre-trusted by `yard-entrypoint`).
pub const DEFAULT_WORKSPACE_ROOT: &str = "/home/agent/work/wh";
/// Default shared run-token directory in `shared_dirs`.
pub const DEFAULT_RUN_DIR: &str = "/run/wh/runs";
/// Default wrapper-only activation Unix socket in `shared_dirs`.
pub const DEFAULT_ACTIVATE_SOCKET: &str = "/run/wh/activate.sock";
/// Default wrapper binary path inside the `rex` container.
pub const DEFAULT_WRAPPER_PATH: &str = "/usr/local/bin/wh";
/// Default Rex Unix socket inside the pod.
pub const DEFAULT_REX_SOCKET: &str = "unix:///run/rex/server.sock";
/// Default `deckhand` idle probe bind address.
pub const DEFAULT_IDLE_PROBE_LISTEN: &str = "127.0.0.1:7400";

/// Domain-separation prefix for sandbox-to-connector credential refresh requests.
pub const SANDBOX_CRED_REQ_DOMAIN: &str = "wh-sbx-cred-req/v1";

/// Refresh a cached `whsbx1.` credential once fewer than this many seconds remain.
const REFRESH_MARGIN_SECS: i64 = 180;
/// Periodic run-token renewal interval for long-running sandboxes (tokens live 12 h; renew after 6 h).
const RUN_TOKEN_RENEW_INTERVAL: Duration = Duration::from_secs(30 * 60);

/// Bootstrap configuration placed into a sandbox's `worker` container by the Yard connector.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SandboxBootstrap {
    /// Control plane ID (32 lowercase hex).
    pub control: ControlId,
    /// Control plane public key id (`mldsa65:<64 hex>` or legacy `ed25519:<64 hex>`).
    pub control_key: String,
    /// Standard-base64 ML-DSA-65 control plane public key (required for `mldsa65:`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_pubkey: Option<String>,
    /// Control plane HTTPS URL (`https://studio.<tailnet>.ts.net:7500`).
    pub control_url: String,
    /// Optional TCP TLS-passthrough relay `host:port` (e.g. `wh-yard-relay.wheelhouse-yard.svc.cluster.local:7500`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<String>,
    /// Provider ID that owns this sandbox.
    pub provider: ProviderId,
    /// Sandbox name in Yard (and Wheelhouse `<provider>:<sandbox>`).
    pub sandbox: String,
    /// In-cluster credential refresh endpoint (`http://wh-yard-cred.wheelhouse-yard.svc.cluster.local:7510/v1/credential`).
    pub cred_url: String,
    /// Path to the receipt key seed file (default `/run/yard/files/receipt-seed`).
    #[serde(default)]
    pub receipt_seed_file: Option<PathBuf>,
    /// Private state directory inside the `worker` container (default `/var/lib/wh-worker`).
    #[serde(default)]
    pub state_dir: Option<PathBuf>,
    /// Shared workspace root on the sandbox PVC (default `/home/agent/work/wh`).
    #[serde(default)]
    pub workspace_root: Option<PathBuf>,
    /// Shared run-token directory in `shared_dirs` (default `/run/wh/runs`).
    #[serde(default)]
    pub run_dir: Option<PathBuf>,
    /// Wrapper-only Unix socket in `shared_dirs` (default `/run/wh/activate.sock`).
    #[serde(default)]
    pub socket: Option<PathBuf>,
    /// `wh` binary path inside the `rex` container (default `/usr/local/bin/wh`).
    #[serde(default)]
    pub wrapper: Option<PathBuf>,
    /// Rex server socket endpoint (default `unix:///run/rex/server.sock`).
    #[serde(default)]
    pub rex_socket: Option<String>,
    /// Local bind address for Yard's idle probe (`GET /busy`; default `127.0.0.1:7400`).
    #[serde(default)]
    pub idle_probe_listen: Option<String>,
    /// Agents installed in the `rex` container (advertised in Capabilities).
    #[serde(default)]
    pub agents: Vec<AgentApp>,
    /// Tools installed in the `rex` container (advertised in Capabilities).
    #[serde(default)]
    pub tools: Vec<String>,
    /// Concurrent slots inside this sandbox (default 1).
    #[serde(default)]
    pub slots: Option<u32>,
    /// Max git bundle size in MiB (default 256).
    #[serde(default)]
    pub max_bundle_mb: Option<u32>,
    /// Optional explicit `PATH` override for agent launches (when None, keeps the `rex` container's own `PATH`).
    #[serde(default)]
    pub agent_path: Option<String>,
}

impl SandboxBootstrap {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path).with_context(|| format!("reading sandbox bootstrap {}", path.display()))?;
        let mut cfg: Self = serde_json::from_str(&raw).with_context(|| format!("parsing sandbox bootstrap {}", path.display()))?;
        cfg.control_url = cfg.control_url.trim().trim_end_matches('/').to_string();
        cfg.cred_url = cfg.cred_url.trim().to_string();
        cfg.relay = cfg.relay.take().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        anyhow::ensure!(cfg.control_url.starts_with("https://") || cfg.control_url.starts_with("http://"), "bootstrap control_url must be http(s)://");
        anyhow::ensure!(enroll::sandbox_name_ok(&cfg.sandbox), "invalid sandbox name {:?}", cfg.sandbox);
        crate::crypto::PublicKey::from_wire(&cfg.control_key, cfg.control_pubkey.as_deref()).context("bootstrap control_key/control_pubkey isn't valid")?;
        Ok(cfg)
    }

    pub fn receipt_seed_file(&self) -> PathBuf {
        self.receipt_seed_file.clone().unwrap_or_else(|| PathBuf::from(DEFAULT_RECEIPT_SEED_PATH))
    }

    pub fn state_dir(&self) -> PathBuf {
        self.state_dir.clone().unwrap_or_else(|| PathBuf::from(DEFAULT_STATE_DIR))
    }

    pub fn workspace_root(&self) -> PathBuf {
        self.workspace_root.clone().unwrap_or_else(|| PathBuf::from(DEFAULT_WORKSPACE_ROOT))
    }

    pub fn run_dir(&self) -> PathBuf {
        self.run_dir.clone().unwrap_or_else(|| PathBuf::from(DEFAULT_RUN_DIR))
    }

    pub fn socket(&self) -> PathBuf {
        self.socket.clone().unwrap_or_else(|| PathBuf::from(DEFAULT_ACTIVATE_SOCKET))
    }

    pub fn wrapper(&self) -> PathBuf {
        self.wrapper.clone().unwrap_or_else(|| PathBuf::from(DEFAULT_WRAPPER_PATH))
    }

    pub fn rex_socket(&self) -> String {
        self.rex_socket.clone().unwrap_or_else(|| DEFAULT_REX_SOCKET.to_string())
    }

    pub fn idle_probe_listen(&self) -> String {
        self.idle_probe_listen.clone().unwrap_or_else(|| DEFAULT_IDLE_PROBE_LISTEN.to_string())
    }

    pub fn effective_agents(&self) -> Vec<AgentApp> {
        if self.agents.is_empty() { vec![AgentApp::ClaudeCode] } else { self.agents.clone() }
    }

    pub fn effective_tools(&self) -> Vec<String> {
        if self.tools.is_empty() { ["git", "node", "npm", "rg", "jq"].into_iter().map(String::from).collect() } else { self.tools.clone() }
    }

    pub fn worker_id(&self) -> WorkerId {
        enroll::sandbox_worker(self.provider, &self.sandbox)
    }
}

/// Signed request payload sent from a sandbox worker to the connector's credential endpoint.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CredRequest {
    pub provider: ProviderId,
    pub sandbox: String,
    pub boot: BootId,
    pub ts: i64,
    pub sig: String,
}

/// Response returned by the connector's credential endpoint.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CredResponse {
    pub token: String,
    pub exp: i64,
}

/// Canonical signing input for [`CredRequest`].
pub fn cred_req_lines(provider: ProviderId, sandbox: &str, boot: BootId, ts: i64) -> String {
    format!("{SANDBOX_CRED_REQ_DOMAIN}\n{}\n{sandbox}\n{}\n{ts}", provider.hex(), boot.hex())
}

struct CachedCred {
    token: String,
    exp: i64,
}

/// Manages short-lived `whsbx1.` bearer tokens fetched from the Yard connector.
pub struct SandboxCreds {
    provider: ProviderId,
    sandbox: String,
    boot: BootId,
    cred_url: String,
    signer: ReceiptSigner,
    http: reqwest::Client,
    cache: tokio::sync::Mutex<Option<CachedCred>>,
}

impl SandboxCreds {
    pub fn new(provider: ProviderId, sandbox: String, boot: BootId, cred_url: String, signer: ReceiptSigner) -> Result<Self> {
        // Connector credential endpoint is strictly in-cluster (never through Yard's HTTPS_PROXY).
        let http = crate::crypto::http_client_builder().no_proxy().connect_timeout(Duration::from_secs(15)).timeout(Duration::from_secs(25)).build()?;
        Ok(Self { provider, sandbox, boot, cred_url, signer, http, cache: tokio::sync::Mutex::new(None) })
    }

    /// Return a fresh `whsbx1.` bearer token, refreshing proactively before expiry.
    pub async fn bearer(&self) -> Result<String> {
        let mut guard = self.cache.lock().await;
        let now_s = crate::time::unix_ms() / 1000;
        if let Some(c) = guard.as_ref()
            && now_s + REFRESH_MARGIN_SECS < c.exp
        {
            return Ok(c.token.clone());
        }
        let ts = crate::time::unix_ms();
        let lines = cred_req_lines(self.provider, &self.sandbox, self.boot, ts);
        let key = self.signer.key();
        let sig = B64.encode(key.sign(lines.as_bytes()));
        let req = CredRequest { provider: self.provider, sandbox: self.sandbox.clone(), boot: self.boot, ts, sig };
        let res = self.http.post(&self.cred_url).json(&req).send().await.with_context(|| format!("fetching sandbox credential from {}", self.cred_url))?;
        let status = res.status();
        let body = res.bytes().await.context("reading sandbox credential response")?;
        if !status.is_success() {
            bail!("credential endpoint {} refused ({}): {}", self.cred_url, status.as_u16(), crate::runtime::redact_secrets(&String::from_utf8_lossy(&body)));
        }
        let parsed: CredResponse = serde_json::from_slice(&body).context("parsing sandbox credential response")?;
        anyhow::ensure!(parsed.token.starts_with(enroll::SANDBOX_PREFIX), "credential endpoint returned a non-whsbx1 token");
        let tok = parsed.token.clone();
        *guard = Some(CachedCred { token: parsed.token, exp: parsed.exp });
        Ok(tok)
    }

    /// Drop the cached token (e.g. after a 401 from the control plane) so the next request refreshes immediately.
    pub async fn invalidate(&self) {
        *self.cache.lock().await = None;
    }
}

/// Runtime context attached to a [`Worker`] running in `--sandbox` mode.
pub struct SandboxRuntime {
    pub bootstrap: SandboxBootstrap,
    pub creds: SandboxCreds,
    pub worker_id: WorkerId,
    last_activity: Mutex<String>,
}

impl SandboxRuntime {
    pub fn touch(&self) {
        *self.last_activity.lock().unwrap_or_else(|e| e.into_inner()) = crate::time::now_ms();
    }

    pub fn last_activity(&self) -> String {
        self.last_activity.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// Idle probe response expected by Yard's `deckhand` (`GET /busy`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IdleProbeBody {
    pub busy: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub last_activity: String,
}

/// Compute whether this sandbox worker is currently busy with work `deckhand` cannot see.
pub fn probe_status(w: &Worker) -> IdleProbeBody {
    let mut reason: Option<String> = None;
    if w.creates_in_flight() > 0 {
        reason = Some("creating Rex pane".into());
    } else if let Ok(prep) = w.read(|t| Ok(t.reservations()?.into_iter().any(|r| r.state == ReservationState::Preparing)))
        && prep
    {
        reason = Some("preparing git workspace".into());
    } else if let Ok(starting) = w.read(|t| Ok(super::open_launches(t)?.into_iter().any(|l| !l.ran() && l.void.is_none() && !l.fenced)))
        && starting
    {
        reason = Some("activating agent launch".into());
    } else if let Some(sb) = w.sandbox()
        && let Ok(unacked) = w.read(|t| t.unacked_count(sb.bootstrap.control))
        && unacked > 0
    {
        reason = Some(format!("{unacked} unacked worker event(s)"));
    }
    let last_activity = if let Some(sb) = w.sandbox() {
        if reason.is_some() {
            sb.touch();
        }
        sb.last_activity()
    } else {
        crate::time::now_ms()
    };
    IdleProbeBody { busy: reason.is_some(), reason, last_activity }
}

async fn busy_handler(State(w): State<Worker>) -> Json<IdleProbeBody> {
    Json(probe_status(&w))
}

/// Serve Yard's idle probe (`GET /busy`) on `listen` until `shutdown`.
pub async fn serve_idle_probe(w: Worker, listen: String, shutdown: Arc<Notify>) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(&listen).await.with_context(|| format!("binding sandbox idle probe on {listen}"))?;
    let app = Router::new().route("/busy", get(busy_handler)).with_state(w);
    let _ = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown.notified().await;
        })
        .await;
    Ok(())
}

/// Live handle returned by [`start`] for tests and graceful shutdown.
pub struct RunningSandbox {
    pub worker: Worker,
    pub mirror: Arc<Mutex<Mirror>>,
    pub shutdown: Arc<Notify>,
    pub probe_addr: std::net::SocketAddr,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl RunningSandbox {
    pub fn stop(mut self) {
        self.shutdown.notify_waiters();
        for t in self.tasks.drain(..) {
            t.abort();
        }
    }
}

impl Drop for RunningSandbox {
    fn drop(&mut self) {
        self.shutdown.notify_waiters();
        for t in self.tasks.drain(..) {
            t.abort();
        }
    }
}

/// Pre-accept workspace trust dialogs for Claude Code, Codex, and Antigravity
/// (`agy`) on a freshly prepared sandbox worktree.
///
/// Yard's `yard-entrypoint` pre-trusts `/home/agent/work`, but Claude Code,
/// Codex, and `agy` match trust by exact project directory path; without this,
/// every per-attempt `/home/agent/work/wh/ws/<run>.<n>` checkout stalls on a
/// trust dialog inside headless gVisor sandboxes. Called ONLY in sandbox mode.
pub(super) fn pretrust_sandbox_workspace(cwd: &Path) {
    let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from) else {
        return;
    };
    let claude_json = home.join(".claude.json");
    if let Err(e) = pretrust_claude_json_at(&claude_json, cwd) {
        say!("sandbox: could not pre-trust {} in {}: {e:#}", cwd.display(), claude_json.display());
    }
    let codex_toml = home.join(".codex/config.toml");
    if let Err(e) = pretrust_codex_toml_at(&codex_toml, cwd) {
        say!("sandbox: could not pre-trust {} in {}: {e:#}", cwd.display(), codex_toml.display());
    }
    let agy_settings = home.join(".gemini/antigravity-cli/settings.json");
    if let Err(e) = pretrust_agy_settings_at(&agy_settings, cwd) {
        say!("sandbox: could not pre-trust {} in {}: {e:#}", cwd.display(), agy_settings.display());
    }
}

fn pretrust_claude_json_at(claude_json: &Path, cwd: &Path) -> Result<()> {
    use serde_json::{Map, Value, json};
    let mut root = match std::fs::read_to_string(claude_json) {
        Ok(raw) if !raw.trim().is_empty() => serde_json::from_str::<Value>(&raw).unwrap_or_else(|_| json!({})),
        _ => json!({}),
    };
    if !root.is_object() {
        root = json!({});
    }
    let obj = root.as_object_mut().expect("root is object");
    let projects = obj.entry("projects").or_insert_with(|| Value::Object(Map::new()));
    if !projects.is_object() {
        *projects = Value::Object(Map::new());
    }
    let key = cwd.to_string_lossy().into_owned();
    let entry = projects.as_object_mut().expect("projects is object").entry(key).or_insert_with(|| Value::Object(Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(Map::new());
    }
    entry.as_object_mut().expect("entry is object").insert("hasTrustDialogAccepted".into(), Value::Bool(true));

    if let Some(parent) = claude_json.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = claude_json.with_extension(format!("wh-tmp-{}", super::journal::random_id().short()));
    let bytes = serde_json::to_vec_pretty(&root)?;
    std::fs::write(&tmp, &bytes)?;
    std::fs::rename(&tmp, claude_json)?;
    Ok(())
}

fn pretrust_codex_toml_at(codex_toml: &Path, cwd: &Path) -> Result<()> {
    let key = cwd.to_string_lossy();
    let escaped = key.replace('\\', "\\\\").replace('"', "\\\"");
    let header = format!("[projects.\"{escaped}\"]");
    let existing = std::fs::read_to_string(codex_toml).unwrap_or_default();
    if existing.lines().any(|line| line.trim() == header) {
        return Ok(());
    }
    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    if !updated.is_empty() {
        updated.push('\n');
    }
    updated.push_str(&format!("{header}\ntrust_level = \"trusted\"\n"));
    if let Some(parent) = codex_toml.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = codex_toml.with_extension(format!("wh-tmp-{}", super::journal::random_id().short()));
    std::fs::write(&tmp, updated.as_bytes())?;
    std::fs::rename(&tmp, codex_toml)?;
    Ok(())
}

fn pretrust_agy_settings_at(agy_settings: &Path, cwd: &Path) -> Result<()> {
    use serde_json::{Value, json};
    let mut root = match std::fs::read_to_string(agy_settings) {
        Ok(raw) if !raw.trim().is_empty() => serde_json::from_str::<Value>(&raw).unwrap_or_else(|_| json!({})),
        _ => json!({}),
    };
    if !root.is_object() {
        root = json!({});
    }
    let obj = root.as_object_mut().expect("root is object");
    obj.entry("colorScheme").or_insert_with(|| Value::String("terminal".into()));
    obj.insert("onboardingComplete".into(), Value::Bool(true));
    let list = obj.entry("trustedWorkspaces").or_insert_with(|| Value::Array(Vec::new()));
    if !list.is_array() {
        *list = Value::Array(Vec::new());
    }
    let arr = list.as_array_mut().expect("trustedWorkspaces is array");
    let path_s = cwd.to_string_lossy().into_owned();
    if !arr.iter().any(|v| v.as_str() == Some(path_s.as_str())) {
        arr.push(Value::String(path_s));
    }
    if let Some(parent) = agy_settings.parent() {
        std::fs::create_dir_all(parent)?;
        let onboarding_path = parent.join("onboarding.json");
        let mut onb = match std::fs::read_to_string(&onboarding_path) {
            Ok(raw) if !raw.trim().is_empty() => serde_json::from_str::<Value>(&raw).unwrap_or_else(|_| json!({})),
            _ => json!({}),
        };
        if !onb.is_object() {
            onb = json!({});
        }
        let onb_obj = onb.as_object_mut().expect("onboarding is object");
        onb_obj.insert("onboardingComplete".into(), Value::Bool(true));
        onb_obj.insert("consumerOnboardingComplete".into(), Value::Bool(true));
        onb_obj.insert("enterpriseOnboardingComplete".into(), Value::Bool(true));
        let onb_tmp = onboarding_path.with_extension(format!("wh-tmp-{}", super::journal::random_id().short()));
        std::fs::write(&onb_tmp, serde_json::to_vec_pretty(&onb)?)?;
        std::fs::rename(&onb_tmp, &onboarding_path)?;
    }
    let tmp = agy_settings.with_extension(format!("wh-tmp-{}", super::journal::random_id().short()));
    std::fs::write(&tmp, serde_json::to_vec_pretty(&root)?)?;
    std::fs::rename(&tmp, agy_settings)?;
    Ok(())
}

/// Sync the connector-provided `receipt-seed` file into `<worker_dir>/worker.seed`
/// atomically (mode `0600`) before `Journal::open` so the worker signs receipts
/// and derives `whrun1_` tokens with the exact sandbox receipt key.
fn sync_receipt_seed(seed_src: &Path, worker_dir: &Path) -> Result<()> {
    let raw = std::fs::read_to_string(seed_src).with_context(|| format!("reading sandbox receipt seed {}", seed_src.display()))?;
    let (alg, seed) = crate::crypto::parse_seed_file(&raw).with_context(|| format!("parsing sandbox receipt seed {}", seed_src.display()))?;
    std::fs::create_dir_all(worker_dir).with_context(|| format!("creating {}", worker_dir.display()))?;
    #[cfg(unix)]
    let _ = std::fs::set_permissions(worker_dir, std::fs::Permissions::from_mode(0o700));
    crate::crypto::write_seed_atomic_0600(&worker_dir.join("worker.seed"), alg, &seed)?;
    Ok(())
}

/// Start the sandbox worker daemon using `bootstrap` (used by CLI and integration tests).
pub async fn start(bootstrap: SandboxBootstrap, rex_override: Option<RexAdapter>) -> Result<RunningSandbox> {
    let state_dir = bootstrap.state_dir();
    let worker_dir = state_dir.join("worker");
    let ws_root = bootstrap.workspace_root();
    let run_dir = bootstrap.run_dir();
    let socket = bootstrap.socket();
    let worker_id = bootstrap.worker_id();

    sync_receipt_seed(&bootstrap.receipt_seed_file(), &worker_dir)?;
    std::fs::create_dir_all(&ws_root).with_context(|| format!("creating workspace root {}", ws_root.display()))?;
    std::fs::create_dir_all(&run_dir).with_context(|| format!("creating run dir {}", run_dir.display()))?;
    if let Some(parent) = socket.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("creating socket dir {}", parent.display()))?;
    }

    let rex = match rex_override {
        Some(r) => r,
        None => {
            let ep = ::rex::Endpoint::parse(&bootstrap.rex_socket()).with_context(|| format!("parsing rex socket {:?}", bootstrap.rex_socket()))?;
            RexAdapter::with_endpoint(RexSetting::Api, ep)
        }
    };

    let mut settings = Settings::new(bootstrap.wrapper(), socket.clone());
    settings.slots = bootstrap.slots.unwrap_or(1);
    settings.probe = false;
    settings.use_local_config = false;
    settings.workspace_root = Some(ws_root);
    settings.run_dir_root = Some(run_dir);
    if let Some(p) = &bootstrap.agent_path {
        settings.path = Some(p.clone());
    }

    let mirror = Arc::new(Mutex::new(Mirror::default()));
    let observe = Arc::new(StandaloneMirrorObserve(mirror.clone()));
    let w = Worker::open_with_worker_id(&worker_dir, Some(worker_id), settings, observe, rex)?;

    // Install SandboxRuntime before starting any background link or probe.
    let creds = SandboxCreds::new(bootstrap.provider, bootstrap.sandbox.clone(), w.boot, bootstrap.cred_url.clone(), w.signer.clone())?;
    let runtime = Arc::new(SandboxRuntime { bootstrap: bootstrap.clone(), creds, worker_id, last_activity: Mutex::new(crate::time::now_ms()) });
    w.set_sandbox(runtime);

    // Pre-seed the control-plane pin in `wj_meta` so `remote::run` connects immediately.
    // `enrollment: 0` means "adopt the sandbox row's current enrollment from Welcome"
    // so pod replacements with bumped enrollment generations register cleanly.
    // Preserve any higher `authority` (or rolled-over control key) already persisted on a
    // resumed sandbox's private worker volume.
    let existing_pin = w.pins().ok().and_then(|ps| ps.into_iter().find(|p| p.control == bootstrap.control));
    let pin = Pin {
        control: bootstrap.control,
        worker: worker_id,
        enrollment: 0,
        key: existing_pin.as_ref().map_or_else(|| bootstrap.control_key.clone(), |p| p.key.clone()),
        pubkey: existing_pin.as_ref().map_or_else(|| bootstrap.control_pubkey.clone(), |p| p.pubkey.clone()),
        endpoint: bootstrap.control_url.clone(),
        label: format!("sandbox:{}", bootstrap.sandbox),
        authority: existing_pin.as_ref().map_or(1, |p| p.authority.max(1)),
        stopped: None,
        node: existing_pin.and_then(|p| p.node),
    };
    w.seed_sandbox_pin(&pin)?;
    let _ = w.rex.refresh().await;

    let _ = std::fs::remove_file(&socket);
    let unix_listener = tokio::net::UnixListener::bind(&socket).with_context(|| format!("binding wrapper socket {}", socket.display()))?;
    #[cfg(unix)]
    {
        if let Err(e) = std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)) {
            let _ = std::fs::remove_file(&socket);
            return Err(e).with_context(|| format!("setting 0600 on {}", socket.display()));
        }
    }

    let probe_listener = tokio::net::TcpListener::bind(&bootstrap.idle_probe_listen()).await.with_context(|| format!("binding idle probe on {}", bootstrap.idle_probe_listen()))?;
    let probe_addr = probe_listener.local_addr()?;

    let shutdown = Arc::new(Notify::new());
    // Serve ONLY `/worker/local/v1/*` on the shared wrapper socket (no admin or `/agent/v1/*` proxy).
    let wrapper_app = super::local::router(w.clone());
    let probe_app = Router::new().route("/busy", get(busy_handler)).with_state(w.clone());

    let mut tasks = Vec::new();
    // 1. Standalone Rex mirror follower over the pod's shared Rex socket.
    let m_follow = mirror.clone();
    let w_follow = w.clone();
    tasks.push(tokio::spawn(async move {
        crate::runtime::rex::follow_mirror(m_follow, Some(w_follow)).await;
    }));
    // On resume from pause (persisted journal already holds open launches), wait briefly for
    // `rex` to finish restoring its sessions so the first `Register` reports Complete coverage
    // with the restored pane rather than racing ahead of `rex` startup.
    let has_open_launches = w.read(|t| Ok(!super::open_launches(t)?.is_empty())).unwrap_or(false);
    if has_open_launches {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while w.observe.coverage() != crate::mirror::Coverage::Complete && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let _ = w.rex.refresh().await;
    }
    // 2. Worker core loop (boot reconciliation, sweep, liveness, cleanup).
    let w_run = w.clone();
    tasks.push(tokio::spawn(async move {
        w_run.run().await;
    }));
    // 2b. Result marker watcher + return-bundle uploader (`results.v1`) and workspace cleanup.
    let w_res = w.clone();
    tasks.push(tokio::spawn(async move {
        super::results::run(w_res).await;
    }));
    let w_ws = w.clone();
    tasks.push(tokio::spawn(async move {
        super::workspace::run(w_ws).await;
    }));
    // 3. Control-plane link (Register, Exchange, RPC, terminal.v1) using Bearer whsbx1.
    let w_rem = w.clone();
    tasks.push(tokio::spawn(async move {
        super::remote::run(w_rem).await;
    }));
    // 4. Wrapper activation Unix socket (`/run/wh/activate.sock`).
    let sd_sock = shutdown.clone();
    tasks.push(tokio::spawn(async move {
        let _ = tokio::select! {
            res = crate::peer::serve(unix_listener, wrapper_app) => res,
            _ = sd_sock.notified() => Ok(()),
        };
    }));
    // 5. Yard idle probe HTTP server (`GET /busy`).
    let sd_probe = shutdown.clone();
    tasks.push(tokio::spawn(async move {
        let _ = axum::serve(probe_listener, probe_app)
            .with_graceful_shutdown(async move {
                sd_probe.notified().await;
            })
            .await;
    }));
    // 6. Periodic run-token renewal for direct-to-Studio sandbox agents.
    let w_renew = w.clone();
    let sd_renew = shutdown.clone();
    tasks.push(tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = sd_renew.notified() => break,
                _ = tokio::time::sleep(RUN_TOKEN_RENEW_INTERVAL) => {
                    let launches = w_renew.read(super::open_launches).unwrap_or_default();
                    for l in launches {
                        if l.ran()
                            && l.activation.as_ref().and_then(|a| a.activate.as_ref()).is_some_and(|a| a.launch.token)
                            && let Err(e) = w_renew.claim_token(&l, false).await
                        {
                            say!("sandbox: renewing run token for {}: {e:#}", l.attempt);
                        }
                    }
                }
            }
        }
    }));

    say!("sandbox worker listening (sandbox={}, worker={}, probe={probe_addr}, socket={})", bootstrap.sandbox, worker_id.short(), socket.display());
    Ok(RunningSandbox { worker: w, mirror, shutdown, probe_addr, tasks })
}

/// CLI entrypoint for `wh worker serve --sandbox [--bootstrap PATH]`.
pub fn run_cli(bootstrap_path: Option<PathBuf>) -> Result<()> {
    let path =
        bootstrap_path.or_else(|| std::env::var_os("WH_SANDBOX_BOOTSTRAP").filter(|v| !v.is_empty()).map(PathBuf::from)).unwrap_or_else(|| PathBuf::from(DEFAULT_BOOTSTRAP_PATH));
    let bootstrap = SandboxBootstrap::load(&path)?;
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async move {
        let running = start(bootstrap, None).await?;
        let sd = running.shutdown.clone();
        #[cfg(unix)]
        {
            let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).context("installing SIGTERM handler")?;
            tokio::select! {
                _ = sd.notified() => {}
                _ = tokio::signal::ctrl_c() => {}
                _ = sigterm.recv() => {}
            }
        }
        #[cfg(not(unix))]
        {
            tokio::select! {
                _ = sd.notified() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
        }
        running.stop();
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pretrust_helpers_cover_claude_codex_and_agy_without_dropping_existing_fields() {
        let dir = super::super::journal::temp_dir("pretrust");
        std::fs::create_dir_all(&dir.0).unwrap();
        let wt = Path::new("/home/agent/work/wh/ws/abc.1");

        let claude_cfg = dir.0.join(".claude.json");
        std::fs::write(&claude_cfg, r#"{"hasCompletedOnboarding":true,"projects":{"/home/agent/work":{"hasTrustDialogAccepted":true}}}"#).unwrap();
        pretrust_claude_json_at(&claude_cfg, wt).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&claude_cfg).unwrap()).unwrap();
        assert_eq!(parsed["hasCompletedOnboarding"], true);
        assert_eq!(parsed["projects"]["/home/agent/work"]["hasTrustDialogAccepted"], true);
        assert_eq!(parsed["projects"]["/home/agent/work/wh/ws/abc.1"]["hasTrustDialogAccepted"], true);

        let codex_cfg = dir.0.join(".codex/config.toml");
        std::fs::create_dir_all(codex_cfg.parent().unwrap()).unwrap();
        std::fs::write(&codex_cfg, "[features]\ncodex_hooks = true\n").unwrap();
        pretrust_codex_toml_at(&codex_cfg, wt).unwrap();
        pretrust_codex_toml_at(&codex_cfg, wt).unwrap(); // idempotent
        let toml_text = std::fs::read_to_string(&codex_cfg).unwrap();
        assert!(toml_text.contains("codex_hooks = true"));
        assert_eq!(toml_text.matches("[projects.\"/home/agent/work/wh/ws/abc.1\"]").count(), 1);
        assert!(toml_text.contains("trust_level = \"trusted\""));

        let agy_cfg = dir.0.join(".gemini/antigravity-cli/settings.json");
        std::fs::create_dir_all(agy_cfg.parent().unwrap()).unwrap();
        std::fs::write(&agy_cfg, r#"{"verbosity":"medium","trustedWorkspaces":["/home/agent/work"]}"#).unwrap();
        pretrust_agy_settings_at(&agy_cfg, wt).unwrap();
        pretrust_agy_settings_at(&agy_cfg, wt).unwrap(); // idempotent
        let agy_parsed: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&agy_cfg).unwrap()).unwrap();
        assert_eq!(agy_parsed["verbosity"], "medium");
        assert_eq!(agy_parsed["colorScheme"], "terminal");
        assert_eq!(agy_parsed["onboardingComplete"], true);
        assert_eq!(agy_parsed["trustedWorkspaces"], serde_json::json!(["/home/agent/work", "/home/agent/work/wh/ws/abc.1"]));
        let onb_parsed: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.0.join(".gemini/antigravity-cli/onboarding.json")).unwrap()).unwrap();
        assert_eq!(onb_parsed["onboardingComplete"], true);
        assert_eq!(onb_parsed["consumerOnboardingComplete"], true);
        assert_eq!(onb_parsed["enterpriseOnboardingComplete"], true);
    }

    #[test]
    fn sandbox_codex_flags_add_hook_trust_bypass_idempotently() {
        let mk = |argv: &[&str]| crate::execution::wire::Launch {
            argv: argv.iter().map(|s| s.to_string()).collect(),
            env: Default::default(),
            unset: vec![],
            cwd: "/home/agent/work".into(),
            then_deliver: None,
            token: true,
            disable_codex_mcp: false,
        };
        let mut codex = mk(&["codex", "--approve-for-me", "--no-alt-screen"]);
        super::super::local::apply_sandbox_codex_flags(&mut codex);
        super::super::local::apply_sandbox_codex_flags(&mut codex);
        assert_eq!(codex.argv, vec!["codex", "--dangerously-bypass-hook-trust", "--approve-for-me", "--no-alt-screen"]);

        let mut abs_codex = mk(&["/usr/local/bin/codex", "--no-alt-screen"]);
        super::super::local::apply_sandbox_codex_flags(&mut abs_codex);
        assert_eq!(abs_codex.argv, vec!["/usr/local/bin/codex", "--dangerously-bypass-hook-trust", "--no-alt-screen"]);

        let mut claude = mk(&["claude", "--permission-mode", "auto"]);
        super::super::local::apply_sandbox_codex_flags(&mut claude);
        assert_eq!(claude.argv, vec!["claude", "--permission-mode", "auto"]);
    }
}
