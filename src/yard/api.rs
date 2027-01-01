//! Typed HTTP client for Yard's public API v0 (`/v1`).
//!
//! Speaks Yard's documented JSON contract (`openapi.json` v0) directly over
//! HTTP/HTTPS with zero Wheelhouse-specific assumptions in Yard: Yard remains
//! completely standalone, and Wheelhouse depends only on Yard's public API.

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

/// Yard sandbox phase (`GET /v1/sandboxes/{name}`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Queued,
    Starting,
    Ready,
    Paused,
    Released,
    Failed,
    Deleted,
}

impl Phase {
    pub fn has_pod(self) -> bool {
        matches!(self, Phase::Starting | Phase::Ready)
    }

    pub fn is_live_for_affinity(self) -> bool {
        matches!(self, Phase::Queued | Phase::Starting | Phase::Ready | Phase::Paused | Phase::Released)
    }
}

/// Yard sandbox volume state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VolumeState {
    None,
    Kept,
    Deleted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateCapabilities {
    pub os: String,
    pub arch: String,
    #[serde(default)]
    pub agents: Vec<String>,
    #[serde(default)]
    pub tools: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSlot {
    pub key: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub containers: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct YardTemplate {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    pub capabilities: TemplateCapabilities,
    pub isolation: String,
    pub max: u32,
    #[serde(default)]
    pub tasks: bool,
    #[serde(default)]
    pub files: Vec<FileSlot>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TemplateList {
    pub templates: Vec<YardTemplate>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct IdleOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_after: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_after: Option<String>,
}

impl IdleOverrides {
    pub fn is_empty(&self) -> bool {
        self.after.is_none() && self.waiting_after.is_none() && self.release_after.is_none()
    }
}

/// `PUT /v1/sandboxes/{name}` request body. File values are standard base64 strings.
#[derive(Clone, Debug, Serialize)]
pub struct SandboxSpec {
    pub template: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub annotations: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub files: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "IdleOverrides::is_empty")]
    pub idle: IdleOverrides,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl: Option<String>,
}

impl SandboxSpec {
    pub fn add_file_bytes(&mut self, key: impl Into<String>, bytes: &[u8]) {
        self.files.insert(key.into(), B64.encode(bytes));
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sandbox {
    pub name: String,
    pub uid: String,
    pub template: String,
    pub revision: String,
    pub phase: Phase,
    #[serde(default)]
    pub position: Option<u32>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
    pub generation: u64,
    pub volume: VolumeState,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub annotations: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SandboxList {
    pub sandboxes: Vec<Sandbox>,
    pub cursor: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct SandboxPatch {
    pub annotations: BTreeMap<String, Option<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxEventType {
    Queued,
    Starting,
    Ready,
    Paused,
    Resumed,
    Released,
    Deleted,
    Failed,
    Updated,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxEvent {
    pub seq: u64,
    pub at: String,
    #[serde(rename = "type")]
    pub kind: SandboxEventType,
    pub sandbox: String,
    pub uid: String,
    pub phase: Phase,
    pub generation: u64,
    pub volume: VolumeState,
    pub revision: String,
    #[serde(default)]
    pub position: Option<u32>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "object", rename_all = "snake_case")]
pub enum YardEvent {
    Sandbox(SandboxEvent),
    Task(serde_json::Value),
}

#[derive(Clone, Debug, Deserialize)]
pub struct EventPage {
    pub events: Vec<YardEvent>,
    pub cursor: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ErrorDetail {
    pub code: String,
    pub message: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ErrorBody {
    pub error: ErrorDetail,
    #[serde(default)]
    pub sandbox: Option<Sandbox>,
}

/// Outcome of `PUT /v1/sandboxes/{name}`.
#[derive(Clone, Debug)]
pub enum PutOutcome {
    Created(Sandbox),
    Existing(Sandbox),
    Conflict(Sandbox),
}

impl PutOutcome {
    pub fn sandbox(self) -> Sandbox {
        match self {
            PutOutcome::Created(s) | PutOutcome::Existing(s) | PutOutcome::Conflict(s) => s,
        }
    }
}

/// Outcome of `PATCH /v1/sandboxes/{name}`.
#[derive(Clone, Debug)]
pub enum PatchOutcome {
    Updated(Sandbox),
    PreconditionFailed(Option<Sandbox>),
}

/// Outcome of `GET /v1/events`.
#[derive(Clone, Debug)]
pub enum WatchOutcome {
    Page(EventPage),
    CursorExpired,
}

/// HTTP client for Yard API v0.
#[derive(Clone)]
pub struct YardClient {
    base: String,
    token_file: PathBuf,
    http: reqwest::Client,
    watch_http: reqwest::Client,
}

impl YardClient {
    pub fn new(base_url: &str, token_file: PathBuf) -> Result<Self> {
        let base = base_url.trim().trim_end_matches('/').to_string();
        anyhow::ensure!(base.starts_with("http://") || base.starts_with("https://"), "yard_url must be http(s)://");
        // Yard API is typically in-cluster (ClusterIP) or loopback; ignore ambient container HTTPS_PROXY.
        let http = crate::crypto::http_client_builder().no_proxy().connect_timeout(Duration::from_secs(15)).timeout(Duration::from_secs(30)).build()?;
        let watch_http = crate::crypto::http_client_builder().no_proxy().connect_timeout(Duration::from_secs(15)).timeout(Duration::from_secs(45)).build()?;
        Ok(Self { base, token_file, http, watch_http })
    }

    fn token(&self) -> Result<String> {
        let raw = std::fs::read_to_string(&self.token_file).with_context(|| format!("reading Yard token {}", self.token_file.display()))?;
        let tok = raw.trim().to_string();
        anyhow::ensure!(!tok.is_empty(), "Yard token file {} is empty", self.token_file.display());
        Ok(tok)
    }

    fn auth_header(&self) -> Result<String> {
        Ok(format!("Bearer {}", self.token()?))
    }

    pub async fn healthz(&self) -> Result<()> {
        let url = format!("{}/healthz", self.base);
        let res = self.http.get(&url).send().await.with_context(|| format!("GET {url}"))?;
        let status = res.status();
        let body = res.bytes().await?;
        if !status.is_success() {
            bail!("Yard GET /healthz failed ({}): {}", status.as_u16(), err_msg(&body));
        }
        Ok(())
    }

    pub async fn templates(&self) -> Result<Vec<YardTemplate>> {
        let url = format!("{}/v1/templates", self.base);
        let res = self.http.get(&url).header("authorization", self.auth_header()?).send().await.with_context(|| format!("GET {url}"))?;
        let status = res.status();
        let body = res.bytes().await?;
        if !status.is_success() {
            bail!("Yard GET /v1/templates failed ({}): {}", status.as_u16(), err_msg(&body));
        }
        let list: TemplateList = serde_json::from_slice(&body).context("decoding Yard TemplateList")?;
        Ok(list.templates)
    }

    pub async fn list_sandboxes(&self, labels: &[(&str, &str)]) -> Result<SandboxList> {
        let mut url = format!("{}/v1/sandboxes", self.base);
        if !labels.is_empty() {
            url.push('?');
            for (i, (k, v)) in labels.iter().enumerate() {
                if i > 0 {
                    url.push('&');
                }
                url.push_str("label=");
                url.push_str(&encode_query(&format!("{k}={v}")));
            }
        }
        let res = self.http.get(&url).header("authorization", self.auth_header()?).send().await.with_context(|| format!("GET {url}"))?;
        let status = res.status();
        let body = res.bytes().await?;
        if !status.is_success() {
            bail!("Yard GET /v1/sandboxes failed ({}): {}", status.as_u16(), err_msg(&body));
        }
        serde_json::from_slice(&body).context("decoding Yard SandboxList")
    }

    pub async fn get_sandbox(&self, name: &str) -> Result<Option<Sandbox>> {
        let url = format!("{}/v1/sandboxes/{}", self.base, encode_segment(name));
        let res = self.http.get(&url).header("authorization", self.auth_header()?).send().await.with_context(|| format!("GET {url}"))?;
        let status = res.status();
        let body = res.bytes().await?;
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            bail!("Yard GET /v1/sandboxes/{name} failed ({}): {}", status.as_u16(), err_msg(&body));
        }
        Ok(Some(serde_json::from_slice(&body).context("decoding Yard Sandbox")?))
    }

    pub async fn put_sandbox(&self, name: &str, spec: &SandboxSpec) -> Result<PutOutcome> {
        let url = format!("{}/v1/sandboxes/{}", self.base, encode_segment(name));
        let res = self.http.put(&url).header("authorization", self.auth_header()?).json(spec).send().await.with_context(|| format!("PUT {url}"))?;
        let status = res.status();
        let body = res.bytes().await?;
        match status.as_u16() {
            201 => Ok(PutOutcome::Created(serde_json::from_slice(&body).context("decoding created Yard Sandbox")?)),
            200 => Ok(PutOutcome::Existing(serde_json::from_slice(&body).context("decoding existing Yard Sandbox")?)),
            409 => {
                let err: ErrorBody = serde_json::from_slice(&body).context("decoding Yard 409 conflict")?;
                let sb = err.sandbox.ok_or_else(|| anyhow!("Yard PUT /v1/sandboxes/{name} returned 409 without sandbox: {}", err.error.message))?;
                Ok(PutOutcome::Conflict(sb))
            }
            code => bail!("Yard PUT /v1/sandboxes/{name} failed ({code}): {}", err_msg(&body)),
        }
    }

    pub async fn patch_sandbox(&self, name: &str, revision: &str, annotations: BTreeMap<String, Option<String>>) -> Result<PatchOutcome> {
        let url = format!("{}/v1/sandboxes/{}", self.base, encode_segment(name));
        let patch = SandboxPatch { annotations };
        let res =
            self.http.patch(&url).header("authorization", self.auth_header()?).header("if-match", revision).json(&patch).send().await.with_context(|| format!("PATCH {url}"))?;
        let status = res.status();
        let body = res.bytes().await?;
        match status.as_u16() {
            200 => Ok(PatchOutcome::Updated(serde_json::from_slice(&body).context("decoding patched Yard Sandbox")?)),
            412 => {
                let sb = serde_json::from_slice::<ErrorBody>(&body).ok().and_then(|e| e.sandbox);
                Ok(PatchOutcome::PreconditionFailed(sb))
            }
            code => bail!("Yard PATCH /v1/sandboxes/{name} failed ({code}): {}", err_msg(&body)),
        }
    }

    /// Replace one file slot (`PUT /v1/sandboxes/{name}/files/{key}`) on a live
    /// or paused sandbox. Yard updates the backing Secret so a running pod sees
    /// the new contents under `/run/yard/files/{key}` within ~1 minute.
    pub async fn put_sandbox_file(&self, name: &str, key: &str, bytes: &[u8]) -> Result<Sandbox> {
        let url = format!("{}/v1/sandboxes/{}/files/{}", self.base, encode_segment(name), encode_segment(key));
        let res = self
            .http
            .put(&url)
            .header("authorization", self.auth_header()?)
            .header("content-type", "application/octet-stream")
            .body(bytes.to_vec())
            .send()
            .await
            .with_context(|| format!("PUT {url}"))?;
        let status = res.status();
        let body = res.bytes().await?;
        if !status.is_success() {
            bail!("Yard PUT /v1/sandboxes/{name}/files/{key} failed ({}): {}", status.as_u16(), err_msg(&body));
        }
        serde_json::from_slice(&body).context("decoding Yard Sandbox after file PUT")
    }

    pub async fn resume_sandbox(&self, name: &str) -> Result<Sandbox> {
        let url = format!("{}/v1/sandboxes/{}/resume", self.base, encode_segment(name));
        let res = self.http.post(&url).header("authorization", self.auth_header()?).send().await.with_context(|| format!("POST {url}"))?;
        let status = res.status();
        let body = res.bytes().await?;
        if !status.is_success() {
            bail!("Yard POST /v1/sandboxes/{name}/resume failed ({}): {}", status.as_u16(), err_msg(&body));
        }
        serde_json::from_slice(&body).context("decoding resumed Yard Sandbox")
    }

    pub async fn delete_sandbox(&self, name: &str, keep_volume: bool) -> Result<Option<Sandbox>> {
        let vol = if keep_volume { "keep" } else { "delete" };
        let url = format!("{}/v1/sandboxes/{}?volume={vol}", self.base, encode_segment(name));
        let res = self.http.delete(&url).header("authorization", self.auth_header()?).send().await.with_context(|| format!("DELETE {url}"))?;
        let status = res.status();
        let body = res.bytes().await?;
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            bail!("Yard DELETE /v1/sandboxes/{name}?volume={vol} failed ({}): {}", status.as_u16(), err_msg(&body));
        }
        Ok(Some(serde_json::from_slice(&body).context("decoding deleted Yard Sandbox")?))
    }

    pub async fn watch_events(&self, cursor: Option<&str>, wait_secs: u64, labels: &[(&str, &str)]) -> Result<WatchOutcome> {
        let mut qs = vec![format!("wait={}", wait_secs.min(30))];
        if let Some(c) = cursor {
            qs.push(format!("cursor={}", encode_query(c)));
        }
        for (k, v) in labels {
            qs.push(format!("label={}", encode_query(&format!("{k}={v}"))));
        }
        let url = format!("{}/v1/events?{}", self.base, qs.join("&"));
        let res = self.watch_http.get(&url).header("authorization", self.auth_header()?).send().await.with_context(|| format!("GET {url}"))?;
        let status = res.status();
        let body = res.bytes().await?;
        if status == reqwest::StatusCode::GONE {
            return Ok(WatchOutcome::CursorExpired);
        }
        if !status.is_success() {
            bail!("Yard GET /v1/events failed ({}): {}", status.as_u16(), err_msg(&body));
        }
        Ok(WatchOutcome::Page(serde_json::from_slice(&body).context("decoding Yard EventPage")?))
    }
}

fn err_msg(body: &[u8]) -> String {
    serde_json::from_slice::<ErrorBody>(body)
        .map(|e| format!("{}: {}", e.error.code, e.error.message))
        .unwrap_or_else(|_| crate::runtime::redact_secrets(&String::from_utf8_lossy(body)))
}

fn encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn encode_query(s: &str) -> String {
    encode_segment(s)
}
