//! Single-leader Codex (ChatGPT Plus / Pro) OAuth token manager for Yard pools.
//!
//! OpenAI Codex OAuth uses **single-use rotating refresh tokens**: if two
//! containers (or a Mac and a sandbox) share the same `auth.json` and both try
//! to refresh, the second gets `refresh_token_reused` and OpenAI revokes the
//! entire session family.
//!
//! To let Codex subscriptions run hands-free across parallel, ephemeral Yard
//! sandboxes without ever logging in again:
//! 1. The cluster gets its own dedicated `codex login --device-auth` session
//!    (independent of any Mac's `~/.codex/auth.json`), mounted into the
//!    connector as a seed file.
//! 2. This manager — guarded by the connector's single-leader Kubernetes Lease
//!    and an in-process `tokio::sync::Mutex` — exclusively owns the rotating
//!    `refresh_token` on the connector's persistent PVC (`codex-auth.state.json`,
//!    mode `0600`), proactively refreshing every ~5 days (safely before Codex's
//!    8-day refresh check and ~10-day access-token TTL).
//! 3. Sandboxes receive a **stripped `auth.json`** containing the fresh
//!    `access_token`, `id_token`, `account_id`, and `last_refresh` — with
//!    `refresh_token: ""` — via Yard's `rex`-only `codex-auth` file slot
//!    (updated live via `PUT /v1/sandboxes/{name}/files/codex-auth`).
//!    Sandboxes never touch `/oauth/token` and can never race on or exfiltrate
//!    the cluster's refresh token.
//! 4. Storing `seed_sha256` alongside the persisted state guarantees connector
//!    restarts keep the newer rotated token rather than reverting to the older
//!    Kubernetes Secret, while uploading a new login to the Secret changes its
//!    SHA-256 and triggers immediate re-adoption.

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

use crate::crypto::write_secret_atomic_0600;
use crate::record::hex;

/// OpenAI's official public OAuth token endpoint used by `codex-cli`.
pub const DEFAULT_CODEX_REFRESH_URL: &str = "https://auth.openai.com/oauth/token";
/// OpenAI's official native OAuth `client_id` used by `codex-cli`.
pub const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
/// Proactive refresh threshold based on `last_refresh` (5 days, well ahead of Codex's 8-day check).
pub const DEFAULT_REFRESH_INTERVAL_SECS: u64 = 5 * 24 * 60 * 60;
/// Proactive refresh lead time before the access token JWT's `exp` (4 days ahead of ~10-day TTL).
pub const DEFAULT_EXPIRY_LEAD_SECS: u64 = 4 * 24 * 60 * 60;
/// Default background tick cadence (60 s: picks up kubelet Secret updates promptly).
pub const DEFAULT_POLL_INTERVAL_SECS: u64 = 60;

const STATE_FILE_NAME: &str = "codex-auth.state.json";
const MIN_RETRY_BACKOFF: Duration = Duration::from_secs(60);
const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(15 * 60);

/// `tokens` block inside Codex's `~/.codex/auth.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexTokens {
    pub id_token: String,
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
}

/// Wire shape of Codex's `~/.codex/auth.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexAuthDotJson {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_mode: Option<String>,
    #[serde(rename = "OPENAI_API_KEY", default)]
    pub openai_api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<CodexTokens>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_refresh: Option<String>,
}

impl CodexAuthDotJson {
    /// True when this auth file holds a ChatGPT OAuth refresh token managed by the connector.
    pub fn has_oauth_refresh_token(&self) -> bool {
        self.tokens.as_ref().is_some_and(|t| !t.refresh_token.trim().is_empty())
    }

    /// Build the sandbox-safe `auth.json` bytes. For ChatGPT OAuth sessions,
    /// strips `refresh_token` so ephemeral/parallel sandboxes never race on or
    /// burn the cluster's single-use refresh token. API-key-only files pass
    /// through unchanged.
    pub fn to_sandbox_bytes(&self) -> Result<Vec<u8>> {
        let mut copy = self.clone();
        if let Some(tokens) = copy.tokens.as_mut()
            && !tokens.refresh_token.is_empty()
        {
            tokens.refresh_token.clear();
        }
        serde_json::to_vec_pretty(&copy).context("serializing stripped Codex auth.json")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PersistedCodexState {
    /// SHA-256 hex of the mounted Kubernetes Secret file when this state was seeded.
    seed_sha256: String,
    auth: CodexAuthDotJson,
}

#[derive(Clone, Debug, Deserialize)]
struct RefreshResponse {
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
}

/// Configuration for [`CodexAuthManager`].
#[derive(Clone, Debug)]
pub struct CodexAuthConfig {
    pub state_dir: PathBuf,
    pub seed_file: PathBuf,
    pub refresh_url: String,
    pub refresh_interval: Duration,
    pub expiry_lead: Duration,
}

impl CodexAuthConfig {
    pub fn new(state_dir: PathBuf, seed_file: PathBuf) -> Self {
        Self {
            state_dir,
            seed_file,
            refresh_url: DEFAULT_CODEX_REFRESH_URL.into(),
            refresh_interval: Duration::from_secs(DEFAULT_REFRESH_INTERVAL_SECS),
            expiry_lead: Duration::from_secs(DEFAULT_EXPIRY_LEAD_SECS),
        }
    }
}

/// Outcome of a single [`CodexAuthManager::tick`] call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TickOutcome {
    /// No seed/state available yet.
    NotConfigured,
    /// Existing state is fresh; no push needed.
    Unchanged,
    /// State was newly seeded, re-seeded, or OAuth-refreshed; callers should
    /// push these stripped `auth.json` bytes to live sandboxes.
    Updated(Vec<u8>),
}

struct Inner {
    state: Option<PersistedCodexState>,
    /// Set when OpenAI permanently rejects the refresh token (`refresh_token_reused`,
    /// `refresh_token_invalidated`, `invalid_grant`). Cleared automatically if
    /// the operator uploads a fresh seed Secret (changing `seed_sha256`).
    permanently_invalid: bool,
    last_error: Option<String>,
    retry_after: Option<Instant>,
    retry_backoff: Duration,
}

/// Serialized, persistent Codex OAuth manager owned by the single-leader connector.
pub struct CodexAuthManager {
    cfg: CodexAuthConfig,
    http: reqwest::Client,
    inner: Mutex<Inner>,
}

impl CodexAuthManager {
    pub fn new(cfg: CodexAuthConfig) -> Result<Self> {
        let http =
            crate::crypto::http_client_builder().connect_timeout(Duration::from_secs(10)).timeout(Duration::from_secs(30)).build().context("building Codex OAuth HTTP client")?;
        let persisted = load_state(&cfg.state_dir)?;
        Ok(Self { cfg, http, inner: Mutex::new(Inner { state: persisted, permanently_invalid: false, last_error: None, retry_after: None, retry_backoff: MIN_RETRY_BACKOFF }) })
    }

    /// Report health status (`"ok"` | `"expiring"` | `"permanently_invalid"` | `"unconfigured"`)
    /// and a concise detail string (never containing token material) for `ProviderHealth`.
    pub async fn health(&self) -> (String, Option<String>) {
        let inner = self.inner.lock().await;
        if inner.permanently_invalid {
            let detail = inner.last_error.clone().unwrap_or_else(|| "refresh token rejected permanently; re-seed required".into());
            return ("permanently_invalid".into(), Some(detail));
        }
        let Some(current) = inner.state.as_ref() else {
            return ("unconfigured".into(), Some("no Codex auth seed loaded".into()));
        };
        if !current.auth.has_oauth_refresh_token() {
            return ("ok".into(), Some("API key auth configured".into()));
        }
        if let Some(tokens) = current.auth.tokens.as_ref()
            && let Some(exp) = jwt_exp_secs(&tokens.access_token)
        {
            let now_secs = crate::time::unix_ms() / 1000;
            let remaining = exp - now_secs;
            if remaining <= 0 {
                let extra = inner.last_error.as_deref().map(|e| format!(" ({e})")).unwrap_or_default();
                return ("expiring".into(), Some(format!("access token expired{extra}")));
            }
            if remaining <= self.cfg.expiry_lead.as_secs() as i64 {
                let hours = (remaining / 3600).max(1);
                let extra = inner.last_error.as_deref().map(|e| format!("; last refresh error: {e}")).unwrap_or_default();
                return ("expiring".into(), Some(format!("access token expires in ~{hours}h{extra}")));
            }
        }
        if self.needs_refresh(&current.auth) {
            let detail = inner.last_error.clone().unwrap_or_else(|| "token refresh overdue".into());
            return ("expiring".into(), Some(detail));
        }
        ("ok".into(), Some("OAuth token valid".into()))
    }

    /// Reconcile the mounted seed file against persisted PVC state and, if due,
    /// perform a single-flight OAuth refresh. Returns [`TickOutcome::Updated`]
    /// whenever sandbox-visible `auth.json` bytes changed (re-seed or refresh).
    pub async fn tick(&self) -> Result<TickOutcome> {
        let mut inner = self.inner.lock().await;
        let mut changed = self.sync_seed_locked(&mut inner)?;
        let Some(current) = inner.state.as_ref() else {
            return Ok(TickOutcome::NotConfigured);
        };
        if current.auth.has_oauth_refresh_token() && !inner.permanently_invalid && self.needs_refresh(&current.auth) {
            let backoff_active = inner.retry_after.is_some_and(|t| Instant::now() < t);
            if !backoff_active {
                match self.refresh_locked(&mut inner).await {
                    Ok(()) => {
                        changed = true;
                        inner.last_error = None;
                        inner.retry_after = None;
                        inner.retry_backoff = MIN_RETRY_BACKOFF;
                    }
                    Err(RefreshErr::Permanent(msg)) => {
                        inner.permanently_invalid = true;
                        inner.last_error = Some(crate::runtime::redact_secrets(&msg));
                        say!("yard codex-auth: refresh rejected permanently ({msg}); run deploy/k8s/create-auth-secrets.sh --codex to upload a fresh session");
                    }
                    Err(RefreshErr::Transient(msg)) => {
                        let wait = inner.retry_backoff;
                        inner.last_error = Some(crate::runtime::redact_secrets(&msg));
                        inner.retry_after = Some(Instant::now() + wait);
                        inner.retry_backoff = (wait * 2).min(MAX_RETRY_BACKOFF);
                        say!("yard codex-auth: transient refresh failure ({msg}); retrying in {}s", wait.as_secs());
                    }
                }
            }
        }
        if changed {
            let bytes = inner.state.as_ref().expect("state present").auth.to_sandbox_bytes()?;
            Ok(TickOutcome::Updated(bytes))
        } else {
            Ok(TickOutcome::Unchanged)
        }
    }

    /// Ensure the seed is synced and (if due) refreshed, then return stripped
    /// `auth.json` bytes ready to mount into a sandbox `rex` container.
    pub async fn sandbox_auth_bytes(&self) -> Result<Option<Vec<u8>>> {
        let _ = self.tick().await?;
        let inner = self.inner.lock().await;
        match inner.state.as_ref() {
            Some(st) => Ok(Some(st.auth.to_sandbox_bytes()?)),
            None => Ok(None),
        }
    }

    fn sync_seed_locked(&self, inner: &mut Inner) -> Result<bool> {
        if !self.cfg.seed_file.exists() {
            return Ok(false);
        }
        let raw = std::fs::read(&self.cfg.seed_file).with_context(|| format!("reading Codex seed {}", self.cfg.seed_file.display()))?;
        if raw.iter().all(|b| b.is_ascii_whitespace()) {
            return Ok(false);
        }
        let seed_hash = hex::encode(&Sha256::digest(&raw));
        if inner.state.as_ref().is_some_and(|s| s.seed_sha256 == seed_hash) {
            return Ok(false);
        }
        let parsed = validate_auth_json(&raw).with_context(|| format!("parsing Codex auth JSON {}", self.cfg.seed_file.display()))?;
        let was_reseed = inner.state.is_some();
        let next = PersistedCodexState { seed_sha256: seed_hash, auth: parsed };
        save_state(&self.cfg.state_dir, &next)?;
        inner.state = Some(next);
        inner.permanently_invalid = false;
        inner.last_error = None;
        inner.retry_after = None;
        inner.retry_backoff = MIN_RETRY_BACKOFF;
        say!("yard codex-auth: {} Codex auth state from {}", if was_reseed { "re-seeded" } else { "seeded" }, self.cfg.seed_file.display());
        Ok(true)
    }

    fn needs_refresh(&self, auth: &CodexAuthDotJson) -> bool {
        let Some(tokens) = auth.tokens.as_ref() else {
            return false;
        };
        if tokens.refresh_token.trim().is_empty() {
            return false;
        }
        let now_secs = crate::time::unix_ms() / 1000;
        if let Some(exp) = jwt_exp_secs(&tokens.access_token)
            && exp <= now_secs + self.cfg.expiry_lead.as_secs() as i64
        {
            return true;
        }
        match auth.last_refresh.as_deref().and_then(crate::time::parse) {
            Some(dt) => {
                let age_secs = now_secs - dt.unix_timestamp();
                age_secs >= self.cfg.refresh_interval.as_secs() as i64
            }
            None => true,
        }
    }

    async fn refresh_locked(&self, inner: &mut Inner) -> std::result::Result<(), RefreshErr> {
        let refresh_token = inner
            .state
            .as_ref()
            .and_then(|s| s.auth.tokens.as_ref())
            .map(|t| t.refresh_token.clone())
            .filter(|t| !t.is_empty())
            .ok_or_else(|| RefreshErr::Permanent("missing refresh_token".into()))?;

        let req_body = json!({
            "client_id": CODEX_CLIENT_ID,
            "grant_type": "refresh_token",
            "refresh_reason": "proactive_expiry",
            "refresh_token": refresh_token,
        });
        let resp = self
            .http
            .post(&self.cfg.refresh_url)
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .json(&req_body)
            .send()
            .await
            .map_err(|e| RefreshErr::Transient(format!("HTTP error: {e}")))?;

        let status = resp.status();
        let body = resp.bytes().await.map_err(|e| RefreshErr::Transient(format!("reading response: {e}")))?;

        if !status.is_success() {
            let code = extract_oauth_error_code(&body);
            let msg = format!("HTTP {} ({code})", status.as_u16());
            if is_permanent_oauth_error(status.as_u16(), &code) {
                return Err(RefreshErr::Permanent(msg));
            }
            return Err(RefreshErr::Transient(msg));
        }

        let refreshed: RefreshResponse = serde_json::from_slice(&body).map_err(|e| RefreshErr::Transient(format!("decoding refresh response: {e}")))?;
        let has_update = refreshed.access_token.as_deref().is_some_and(|s| !s.is_empty()) || refreshed.refresh_token.as_deref().is_some_and(|s| !s.is_empty());
        if !has_update {
            return Err(RefreshErr::Transient("refresh response contained neither access_token nor refresh_token".into()));
        }

        let st = inner.state.as_mut().expect("state present");
        let tokens = st.auth.tokens.as_mut().expect("tokens present");
        if let Some(acc) = refreshed.access_token.filter(|s| !s.is_empty()) {
            tokens.access_token = acc;
        }
        if let Some(id) = refreshed.id_token.filter(|s| !s.is_empty()) {
            if tokens.account_id.is_none() {
                tokens.account_id = jwt_chatgpt_account_id(&id);
            }
            tokens.id_token = id;
        }
        if let Some(rt) = refreshed.refresh_token.filter(|s| !s.is_empty()) {
            tokens.refresh_token = rt;
        }
        let exp_desc = jwt_exp_secs(&tokens.access_token).and_then(|s| crate::time::from_unix_ms(s * 1000)).unwrap_or_else(|| "unknown".into());
        st.auth.last_refresh = Some(crate::time::now_ms());

        // Persist the newly rotated refresh_token atomically IMMEDIATELY so a
        // crash after HTTP 200 can never lose the new single-use token.
        save_state(&self.cfg.state_dir, st).map_err(|e| RefreshErr::Transient(format!("persisting rotated Codex token: {e:#}")))?;

        say!("yard codex-auth: rotated Codex OAuth session cleanly (access_token exp={exp_desc})");
        Ok(())
    }
}

enum RefreshErr {
    Transient(String),
    Permanent(String),
}

fn state_path(state_dir: &Path) -> PathBuf {
    state_dir.join(STATE_FILE_NAME)
}

fn load_state(state_dir: &Path) -> Result<Option<PersistedCodexState>> {
    let p = state_path(state_dir);
    if !p.exists() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
    let st: PersistedCodexState = serde_json::from_str(&raw).with_context(|| format!("parsing {}", p.display()))?;
    Ok(Some(st))
}

fn save_state(state_dir: &Path, st: &PersistedCodexState) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(st)?;
    write_secret_atomic_0600(&state_path(state_dir), &bytes)
}

fn decode_jwt_payload(jwt: &str) -> Option<Value> {
    let payload_b64 = jwt.split('.').nth(1)?;
    let decoded = URL_SAFE_NO_PAD.decode(payload_b64).or_else(|_| URL_SAFE.decode(payload_b64)).ok()?;
    serde_json::from_slice(&decoded).ok()
}

/// Extract Unix `exp` timestamp (seconds) from a JWT payload without verifying its signature.
pub fn jwt_exp_secs(jwt: &str) -> Option<i64> {
    decode_jwt_payload(jwt)?.get("exp")?.as_i64()
}

fn jwt_chatgpt_account_id(jwt: &str) -> Option<String> {
    decode_jwt_payload(jwt)?.get("https://api.openai.com/auth")?.get("chatgpt_account_id")?.as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

fn extract_oauth_error_code(body: &[u8]) -> String {
    if let Ok(v) = serde_json::from_slice::<Value>(body) {
        if let Some(code) = v.get("error").and_then(|e| e.get("code")).and_then(Value::as_str) {
            return code.to_string();
        }
        if let Some(err) = v.get("error").and_then(Value::as_str) {
            return err.to_string();
        }
        if let Some(code) = v.get("code").and_then(Value::as_str) {
            return code.to_string();
        }
    }
    "unknown_error".into()
}

fn is_permanent_oauth_error(status: u16, code: &str) -> bool {
    if !matches!(status, 400 | 401 | 403) {
        return false;
    }
    matches!(code, "invalid_grant" | "refresh_token_reused" | "refresh_token_invalidated" | "refresh_token_revoked" | "refresh_token_expired" | "token_revoked")
}

/// Helper to sanity-check a Codex auth seed JSON before persisting.
pub fn validate_auth_json(bytes: &[u8]) -> Result<CodexAuthDotJson> {
    let parsed: CodexAuthDotJson = serde_json::from_slice(bytes).context("invalid Codex auth.json")?;
    if parsed.tokens.is_none() && parsed.openai_api_key.as_deref().is_none_or(str::is_empty) {
        bail!("Codex auth.json contains neither ChatGPT OAuth tokens nor OPENAI_API_KEY");
    }
    if let Some(t) = &parsed.tokens
        && t.access_token.trim().is_empty()
    {
        return Err(anyhow!("Codex auth.json tokens.access_token is empty"));
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::TestDir;
    use crate::worker::journal::random_id;
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::routing::post;
    use axum::{Json, Router};
    use std::sync::{Arc, Mutex as StdMutex};

    fn make_jwt(exp_secs: i64, acct: &str) -> String {
        let hdr = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(
            json!({
                "exp": exp_secs,
                "https://api.openai.com/auth": { "chatgpt_account_id": acct, "chatgpt_plan_type": "plus" }
            })
            .to_string(),
        );
        format!("{hdr}.{payload}.sig")
    }

    fn make_auth(exp_secs: i64, refresh_token: &str, last_refresh: &str) -> CodexAuthDotJson {
        CodexAuthDotJson {
            auth_mode: Some("chatgpt".into()),
            openai_api_key: None,
            tokens: Some(CodexTokens {
                id_token: make_jwt(exp_secs, "acct-test"),
                access_token: make_jwt(exp_secs, "acct-test"),
                refresh_token: refresh_token.into(),
                account_id: Some("acct-test".into()),
            }),
            last_refresh: Some(last_refresh.into()),
        }
    }

    #[test]
    fn strip_refresh_token_preserves_access_and_passes_through_api_key() {
        let exp = (crate::time::unix_ms() / 1000) + 10 * 86400;
        let auth = make_auth(exp, "rt_secret_single_use", &crate::time::now_ms());
        assert!(auth.has_oauth_refresh_token());
        let stripped: CodexAuthDotJson = serde_json::from_slice(&auth.to_sandbox_bytes().unwrap()).unwrap();
        assert_eq!(stripped.tokens.as_ref().unwrap().refresh_token, "");
        assert_eq!(stripped.tokens.as_ref().unwrap().access_token, auth.tokens.as_ref().unwrap().access_token);
        assert_eq!(stripped.tokens.as_ref().unwrap().account_id.as_deref(), Some("acct-test"));
        assert!(!stripped.has_oauth_refresh_token());

        let api_only = CodexAuthDotJson { auth_mode: Some("apikey".into()), openai_api_key: Some("sk-proj-test".into()), tokens: None, last_refresh: None };
        assert!(!api_only.has_oauth_refresh_token());
        let pass: CodexAuthDotJson = serde_json::from_slice(&api_only.to_sandbox_bytes().unwrap()).unwrap();
        assert_eq!(pass.openai_api_key.as_deref(), Some("sk-proj-test"));
    }

    #[tokio::test]
    async fn rotates_persists_across_restart_and_reseeds_on_secret_change() {
        let tmp = TestDir(std::env::temp_dir().join(format!("wh-codex-auth-{}", random_id().short())));
        let state_dir = tmp.0.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let seed_file = tmp.0.join("seed-auth.json");

        // Mock OpenAI /oauth/token enforcing strict single-use refresh tokens!
        struct OAuthMock {
            valid_rt: String,
            calls: usize,
            last_req: Option<Value>,
            next_acc: String,
            next_rt: String,
        }
        let now_s = crate::time::unix_ms() / 1000;
        let mock = Arc::new(StdMutex::new(OAuthMock {
            valid_rt: "rt_seed_1".into(),
            calls: 0,
            last_req: None,
            next_acc: make_jwt(now_s + 10 * 86400, "acct-test"),
            next_rt: "rt_rotated_2".into(),
        }));
        let app = Router::new()
            .route(
                "/oauth/token",
                post(|State(m): State<Arc<StdMutex<OAuthMock>>>, Json(req): Json<Value>| async move {
                    let mut st = m.lock().unwrap();
                    st.calls += 1;
                    st.last_req = Some(req.clone());
                    let got_rt = req["refresh_token"].as_str().unwrap_or("");
                    if got_rt != st.valid_rt {
                        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": { "code": "refresh_token_reused" } })));
                    }
                    st.valid_rt = st.next_rt.clone();
                    let out = json!({
                        "access_token": st.next_acc,
                        "id_token": st.next_acc,
                        "refresh_token": st.next_rt,
                    });
                    (StatusCode::OK, Json(out))
                }),
            )
            .with_state(mock.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. Seed with an auth.json whose access_token expires in 2 days (< 4-day lead).
        let old_auth = make_auth(now_s + 2 * 86400, "rt_seed_1", &crate::time::ms_ago(6 * 86400));
        std::fs::write(&seed_file, serde_json::to_vec(&old_auth).unwrap()).unwrap();

        let mut cfg = CodexAuthConfig::new(state_dir.clone(), seed_file.clone());
        cfg.refresh_url = format!("http://{addr}/oauth/token");
        let mgr = CodexAuthManager::new(cfg.clone()).unwrap();

        // First tick seeds AND proactively rotates rt_seed_1 -> rt_rotated_2, returning stripped bytes!
        let bytes = match mgr.tick().await.unwrap() {
            TickOutcome::Updated(b) => b,
            other => panic!("expected Updated, got {other:?}"),
        };
        let sandbox_auth: CodexAuthDotJson = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(sandbox_auth.tokens.as_ref().unwrap().refresh_token, "", "sandbox must never receive refresh_token");
        assert_eq!(sandbox_auth.tokens.as_ref().unwrap().access_token, mock.lock().unwrap().next_acc);
        {
            let m = mock.lock().unwrap();
            assert_eq!(m.calls, 1);
            let req = m.last_req.as_ref().unwrap();
            assert_eq!(req["client_id"].as_str(), Some(CODEX_CLIENT_ID));
            assert_eq!(req["grant_type"].as_str(), Some("refresh_token"));
            assert_eq!(req["refresh_reason"].as_str(), Some("proactive_expiry"));
            assert_eq!(req["refresh_token"].as_str(), Some("rt_seed_1"));
        }

        // Second tick is Unchanged (no extra refresh call).
        assert_eq!(mgr.tick().await.unwrap(), TickOutcome::Unchanged);
        assert_eq!(mock.lock().unwrap().calls, 1);

        // 2. Simulate connector pod restart: same old seed file is still mounted,
        //    but PVC state keeps rt_rotated_2 and NEVER reverts to burned rt_seed_1!
        let mgr2 = CodexAuthManager::new(cfg.clone()).unwrap();
        assert_eq!(mgr2.tick().await.unwrap(), TickOutcome::Unchanged);
        assert_eq!(mock.lock().unwrap().calls, 1, "restart must keep rotated PVC state, not re-burn seed");
        let persisted = load_state(&state_dir).unwrap().unwrap();
        assert_eq!(persisted.auth.tokens.as_ref().unwrap().refresh_token, "rt_rotated_2");

        // 3. Simulate operator uploading a fresh login to the Secret (new seed_sha256):
        //    connector adopts the new seed immediately and returns Updated stripped bytes.
        let fresh_seed = make_auth(now_s + 10 * 86400, "rt_operator_new_3", &crate::time::now_ms());
        std::fs::write(&seed_file, serde_json::to_vec(&fresh_seed).unwrap()).unwrap();
        let bytes2 = match mgr2.tick().await.unwrap() {
            TickOutcome::Updated(b) => b,
            other => panic!("expected Updated after re-seed, got {other:?}"),
        };
        let sbx2: CodexAuthDotJson = serde_json::from_slice(&bytes2).unwrap();
        assert_eq!(sbx2.tokens.as_ref().unwrap().refresh_token, "");
        assert_eq!(load_state(&state_dir).unwrap().unwrap().auth.tokens.as_ref().unwrap().refresh_token, "rt_operator_new_3");

        // 4. Permanent refresh_token_reused error halts retries until a new seed is uploaded.
        let burned_seed = make_auth(now_s + 60, "rt_already_burned", &crate::time::ms_ago(9 * 86400));
        std::fs::write(&seed_file, serde_json::to_vec(&burned_seed).unwrap()).unwrap();
        let _ = mgr2.tick().await.unwrap();
        assert_eq!(mock.lock().unwrap().calls, 2);
        // Subsequent tick does NOT hammer /oauth/token.
        assert_eq!(mgr2.tick().await.unwrap(), TickOutcome::Unchanged);
        assert_eq!(mock.lock().unwrap().calls, 2, "permanent OAuth rejection must stop retries until re-seeded");

        srv.abort();
    }
}
