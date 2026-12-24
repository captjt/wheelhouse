//! Cryptographic owner client authentication (`whown1_...`) and configurable
//! allowed hosts for remote CLI / API access to a central Wheelhouse control
//! plane.
//!
//! - Tokens use 256 bits of CSPRNG entropy (`whown1_` + 64 lowercase hex chars).
//! - Only the SHA-256 hex digest is stored in `exec_owner_tokens.token_hash`;
//!   verification uses a constant-time comparison.
//! - Owner token management routes (`/api/v1/auth/tokens`) are owner-only and
//!   refused to agent processes by `crate::peer::acts_on_owner_gate`.

use anyhow::{Context, Result, bail};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get};
use axum::{Json, Router};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

use super::accept::api_error;
use crate::execution::codes::{ApiError, ErrorCode};
use crate::hub::Shared;

/// Prefix for Wheelhouse cryptographic owner client tokens.
pub const OWNER_TOKEN_PREFIX: &str = "whown1_";
const RAW_TOKEN_HEX_LEN: usize = 64;
const RAW_TOKEN_LEN: usize = OWNER_TOKEN_PREFIX.len() + RAW_TOKEN_HEX_LEN;

/// Request extension attached when a caller authenticates with a valid
/// `Authorization: Bearer whown1_...` owner token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnerToken {
    pub token_id: String,
    pub label: String,
}

/// Live hub host & owner-token policy loaded from `settings.json` (with env
/// overrides `WH_ALLOWED_HOSTS` and `WH_REQUIRE_OWNER_TOKEN`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HubAuthConfig {
    pub allowed_hosts: Vec<String>,
    pub require_owner_token: bool,
}

impl HubAuthConfig {
    pub fn from_settings(s: &Value) -> Self {
        HubAuthConfig { allowed_hosts: crate::settings::registry::allowed_hosts_from(s), require_owner_token: crate::settings::registry::require_owner_token_from(s) }
    }

    /// Load from disk once (returning defaults when `settings.json` is absent
    /// or unreadable).
    pub fn load_disk() -> Self {
        let s = crate::settings::load().unwrap_or_else(|_| json!({}));
        Self::from_settings(&s)
    }

    /// Overlay live environment overrides (`WH_ALLOWED_HOSTS`,
    /// `WH_REQUIRE_OWNER_TOKEN`) on top of the cached config.
    pub fn effective(&self) -> Self {
        let allowed_hosts = match std::env::var("WH_ALLOWED_HOSTS") {
            Ok(raw) => parse_allowed_hosts_csv(&raw),
            Err(_) => self.allowed_hosts.clone(),
        };
        let require_owner_token = match std::env::var("WH_REQUIRE_OWNER_TOKEN") {
            Ok(raw) => matches!(raw.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"),
            Err(_) => self.require_owner_token,
        };
        HubAuthConfig { allowed_hosts, require_owner_token }
    }
}

pub fn parse_allowed_hosts_csv(raw: &str) -> Vec<String> {
    raw.split([',', ' ', '\t', '\n']).map(str::trim).filter(|s| !s.is_empty()).map(str::to_ascii_lowercase).collect()
}

/// Check whether `host_name` (port stripped, case-insensitive) matches one
/// `hub.allowed_hosts` pattern: either an exact hostname (`wh.example.com`) or
/// a single/multi-label wildcard suffix (`*.example.com`, requiring at least
/// one non-empty label before the dot — never bare `*` or `.example.com`).
pub fn host_pattern_matches(host_name: &str, pattern: &str) -> bool {
    let host = host_name.trim().trim_end_matches('.').to_ascii_lowercase();
    let pat = pattern.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() || pat.is_empty() || pat == "*" {
        return false;
    }
    if let Some(suffix) = pat.strip_prefix("*.") {
        if suffix.is_empty() || suffix.contains('*') {
            return false;
        }
        let dot_suffix = format!(".{suffix}");
        host.ends_with(&dot_suffix) && host.len() > dot_suffix.len()
    } else if pat.contains('*') {
        false
    } else {
        host == pat
    }
}

/// Extract the bearer credential from an `Authorization: Bearer <token>` header.
pub fn parse_bearer(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, token) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let tok = token.trim();
    (!tok.is_empty()).then_some(tok)
}

/// Structural check for a `whown1_` owner token before hashing/lookup.
pub fn is_owner_token(raw: &str) -> bool {
    raw.len() == RAW_TOKEN_LEN && raw.starts_with(OWNER_TOKEN_PREFIX) && raw[OWNER_TOKEN_PREFIX.len()..].bytes().all(|b| b.is_ascii_hexdigit())
}

/// Constant-time byte comparison to avoid timing side channels on digest checks.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn hash_token(raw: &str) -> String {
    let digest = Sha256::digest(raw.as_bytes());
    crate::record::hex::encode(&digest)
}

fn random_owner_token() -> String {
    let seed = ed25519_compact::Seed::generate();
    format!("{OWNER_TOKEN_PREFIX}{}", crate::record::hex::encode(seed.as_ref()))
}

/// One newly created owner token (the raw `token` is returned only once).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreatedOwnerToken {
    pub token_id: String,
    pub label: String,
    pub token: String,
    pub created_at: String,
}

/// Metadata for an existing owner token (never carries hashes or raw secrets).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OwnerTokenMeta {
    pub token_id: String,
    pub label: String,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<String>,
}

/// Summary of owner token health for `wh doctor`.
#[derive(Clone, Debug, Default)]
pub struct AuthCounts {
    pub active: u64,
    pub revoked: u64,
}

pub fn counts(c: &Connection) -> Result<AuthCounts> {
    let active: i64 = c.query_row("SELECT COUNT(*) FROM exec_owner_tokens WHERE revoked_at IS NULL", [], |r| r.get(0))?;
    let revoked: i64 = c.query_row("SELECT COUNT(*) FROM exec_owner_tokens WHERE revoked_at IS NOT NULL", [], |r| r.get(0))?;
    Ok(AuthCounts { active: active.max(0) as u64, revoked: revoked.max(0) as u64 })
}

/// Create and persist a new cryptographic owner token (storing only its SHA-256 hash).
pub fn create(shared: &Shared, label: &str) -> Result<CreatedOwnerToken> {
    let label = label.trim();
    if label.is_empty() || label.len() > 80 {
        bail!("Token label must be 1 to 80 characters.");
    }
    let token_id = super::store::new_id().hex();
    let token = random_owner_token();
    let token_hash = hash_token(&token);
    let created_at = crate::time::now_ms();
    let mut core = shared.lock();
    core.store.write(|tx| {
        tx.conn().execute("INSERT INTO exec_owner_tokens (token_id, label, token_hash, created_at) VALUES (?1, ?2, ?3, ?4)", params![token_id, label, token_hash, created_at])?;
        super::enroll::audit(tx.conn(), "owner", "auth.token.create", &format!("token:{token_id}"), Some(label), &created_at)?;
        Ok(())
    })?;
    Ok(CreatedOwnerToken { token_id, label: label.to_string(), token, created_at })
}

/// List all owner tokens (metadata only).
pub fn list(shared: &Shared) -> Result<Vec<OwnerTokenMeta>> {
    let read_rows = |c: &Connection| -> Result<Vec<OwnerTokenMeta>> {
        let mut st = c.prepare("SELECT token_id, label, created_at, last_used_at, revoked_at FROM exec_owner_tokens ORDER BY created_at DESC, token_id DESC")?;
        let rows = st
            .query_map([], |r| Ok(OwnerTokenMeta { token_id: r.get(0)?, label: r.get(1)?, created_at: r.get(2)?, last_used_at: r.get(3)?, revoked_at: r.get(4)? }))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    };
    let readers = shared.lock().store.readers();
    match readers.read(read_rows)? {
        Some(rows) => Ok(rows),
        None => read_rows(shared.lock().store.conn()),
    }
}

/// Revoke an owner token by ID (or unique hex prefix >= 8 chars). Returns `true` if a token was found and revoked (or already revoked).
pub fn revoke(shared: &Shared, id_or_prefix: &str) -> Result<Option<OwnerTokenMeta>> {
    let needle = id_or_prefix.trim();
    if needle.is_empty() {
        bail!("Give a token ID to revoke.");
    }
    let revoked_at = crate::time::now_ms();
    let mut core = shared.lock();
    core.store.write(|tx| {
        let c = tx.conn();
        let mut matches: Vec<OwnerTokenMeta> = {
            let mut st = c.prepare("SELECT token_id, label, created_at, last_used_at, revoked_at FROM exec_owner_tokens WHERE token_id = ?1 OR token_id LIKE ?2")?;
            let prefix = format!("{needle}%");
            st.query_map(params![needle, prefix], |r| {
                Ok(OwnerTokenMeta { token_id: r.get(0)?, label: r.get(1)?, created_at: r.get(2)?, last_used_at: r.get(3)?, revoked_at: r.get(4)? })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        if matches.is_empty() {
            return Ok(None);
        }
        if matches.len() > 1 {
            bail!("Token prefix {needle:?} matches {} tokens; give more characters.", matches.len());
        }
        let mut meta = matches.remove(0);
        if meta.revoked_at.is_none() {
            c.execute("UPDATE exec_owner_tokens SET revoked_at = ?2 WHERE token_id = ?1", params![meta.token_id, revoked_at])?;
            super::enroll::audit(c, "owner", "auth.token.revoke", &format!("token:{}", meta.token_id), Some(&meta.label), &revoked_at)?;
            meta.revoked_at = Some(revoked_at.clone());
        }
        Ok(Some(meta))
    })
}

/// Verify a raw `whown1_...` bearer token against `exec_owner_tokens`.
/// Uses a read-only reader first (no hub lock on the hot path), checks the
/// hash in constant time, and refreshes `last_used_at` at most once per minute.
pub fn verify(shared: &Shared, raw: &str) -> Option<OwnerToken> {
    if !is_owner_token(raw) {
        return None;
    }
    type TokenRow = (String, String, String, Option<String>);
    let want_hash = hash_token(raw);
    let lookup = |c: &Connection| -> Result<Option<TokenRow>> {
        let row: Option<TokenRow> = c
            .query_row("SELECT token_id, label, token_hash, last_used_at FROM exec_owner_tokens WHERE token_hash = ?1 AND revoked_at IS NULL", [&want_hash], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .optional()?;
        Ok(row)
    };
    let readers = shared.lock().store.readers();
    let row = match readers.read(lookup) {
        Ok(Some(found)) => found,
        Ok(None) => lookup(shared.lock().store.conn()).ok().flatten(),
        Err(_) => return None,
    }?;
    if !constant_time_eq(row.2.as_bytes(), want_hash.as_bytes()) {
        return None;
    }
    let now = crate::time::now_ms();
    // Rate-limit `last_used_at` writes to once per minute prefix (`YYYY-MM-DDTHH:MM`).
    let should_touch = row.3.as_deref().is_none_or(|prev| prev.get(..16) != now.get(..16));
    if should_touch {
        let token_id = row.0.clone();
        let mut core = shared.lock();
        let _ = core.store.write(|tx| {
            tx.conn().execute("UPDATE exec_owner_tokens SET last_used_at = ?2 WHERE token_id = ?1", params![token_id, now])?;
            Ok(())
        });
    }
    Some(OwnerToken { token_id: row.0, label: row.1 })
}

// ---- saved client token file (`~/.config/wheelhouse/owner.token`, 0600) ----

/// Path where `wh auth token create --save` keeps the owner's remote CLI token
/// (outside any run or agent directory).
pub fn owner_token_path() -> PathBuf {
    if let Some(p) = std::env::var_os("WH_OWNER_TOKEN_FILE").filter(|s| !s.is_empty()) {
        return PathBuf::from(p);
    }
    crate::review::config::dir().join("owner.token")
}

/// Read the owner token for remote CLI calls: `WH_OWNER_TOKEN` env var first,
/// then `~/.config/wheelhouse/owner.token`.
pub fn load_saved_token() -> Option<String> {
    if let Ok(raw) = std::env::var("WH_OWNER_TOKEN") {
        let t = raw.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    let p = owner_token_path();
    let text = std::fs::read_to_string(p).ok()?;
    let t = text.trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// Save a raw owner token to `owner_token_path()` with mode `0600`.
pub fn save_token(token: &str) -> Result<PathBuf> {
    let p = owner_token_path();
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    std::fs::write(&p, format!("{}\n", token.trim())).with_context(|| format!("writing {}", p.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).with_context(|| format!("chmod 0600 {}", p.display()))?;
    }
    Ok(p)
}

// ---- owner HTTP routes (`/api/v1/auth/tokens`) ----

pub fn routes() -> Router<Shared> {
    Router::new().route("/api/v1/auth/tokens", get(list_route).post(create_route)).route("/api/v1/auth/tokens/{token_id}", delete(revoke_route))
}

fn err_resp(e: ApiError) -> Response {
    let status = StatusCode::from_u16(e.code.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(json!({ "error": e }))).into_response()
}

#[derive(Deserialize)]
struct CreateBody {
    #[serde(default)]
    label: String,
}

async fn create_route(State(shared): State<Shared>, Json(body): Json<CreateBody>) -> Response {
    let label = if body.label.trim().is_empty() { "cli".to_string() } else { body.label.trim().to_string() };
    let sh = shared.clone();
    match tokio::task::spawn_blocking(move || create(&sh, &label)).await {
        Ok(Ok(created)) => (StatusCode::CREATED, Json(created)).into_response(),
        Ok(Err(e)) => err_resp(api_error(ErrorCode::InvalidSpec, format!("{e:#}"))),
        Err(e) => err_resp(api_error(ErrorCode::Unavailable, format!("creating owner token: {e}"))),
    }
}

async fn list_route(State(shared): State<Shared>) -> Response {
    let sh = shared.clone();
    match tokio::task::spawn_blocking(move || list(&sh)).await {
        Ok(Ok(tokens)) => Json(json!({ "tokens": tokens })).into_response(),
        Ok(Err(e)) => err_resp(api_error(ErrorCode::Unavailable, format!("{e:#}"))),
        Err(e) => err_resp(api_error(ErrorCode::Unavailable, format!("listing owner tokens: {e}"))),
    }
}

async fn revoke_route(State(shared): State<Shared>, Path(token_id): Path<String>) -> Response {
    let sh = shared.clone();
    let tid = token_id.clone();
    match tokio::task::spawn_blocking(move || revoke(&sh, &tid)).await {
        Ok(Ok(Some(meta))) => Json(meta).into_response(),
        Ok(Ok(None)) => err_resp(api_error(ErrorCode::NotFound, format!("No owner token {token_id:?} found."))),
        Ok(Err(e)) => err_resp(api_error(ErrorCode::InvalidSpec, format!("{e:#}"))),
        Err(e) => err_resp(api_error(ErrorCode::Unavailable, format!("revoking owner token: {e}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_token_create_verify_list_and_revoke() {
        let shared = Shared::new(crate::hub::test_core());
        let created = create(&shared, "mbp-cli").unwrap();
        assert!(is_owner_token(&created.token));
        assert_eq!(created.label, "mbp-cli");

        // Stored as hash only; verify succeeds and updates last_used_at.
        let verified = verify(&shared, &created.token).expect("valid token");
        assert_eq!(verified.token_id, created.token_id);
        assert_eq!(verified.label, "mbp-cli");

        // Run tokens and malformed strings never verify.
        assert!(verify(&shared, "whrun1_0123456789abcdef").is_none());
        assert!(verify(&shared, &format!("{OWNER_TOKEN_PREFIX}{}", "0".repeat(64))).is_none());

        // List returns metadata only.
        let items = list(&shared).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].token_id, created.token_id);
        assert!(items[0].last_used_at.is_some());
        assert!(items[0].revoked_at.is_none());

        // Revoke by prefix invalidates immediately.
        let revoked = revoke(&shared, &created.token_id[..8]).unwrap().expect("revoked");
        assert!(revoked.revoked_at.is_some());
        assert!(verify(&shared, &created.token).is_none());
    }

    #[test]
    fn allowed_host_matching_exact_and_wildcard() {
        assert!(host_pattern_matches("wh.example.com", "wh.example.com"));
        assert!(host_pattern_matches("WH.Example.Com", "wh.example.com"));
        assert!(host_pattern_matches("studio.internal.net", "*.internal.net"));
        assert!(host_pattern_matches("a.b.internal.net", "*.internal.net"));
        assert!(!host_pattern_matches("internal.net", "*.internal.net"));
        assert!(!host_pattern_matches("evil-internal.net", "*.internal.net"));
        assert!(!host_pattern_matches("anything.com", "*"));
        assert!(!host_pattern_matches(".internal.net", "*.internal.net"));
    }

    #[tokio::test]
    async fn tailnet_owner_token_require_policy_changes_feed_allowed_hosts_and_remote_cli() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let shared = Shared::new(crate::hub::test_core());
        shared.lock().tailnet_owner = Some("jordan@example.com".into());
        shared.set_auth_cfg(HubAuthConfig { allowed_hosts: vec!["wh.example.com".into(), "*.internal.net".into()], require_owner_token: true });

        let created = create(&shared, "mbp-cli").unwrap();
        let tailnet_app = crate::server::router(shared.clone()).layer(axum::middleware::from_fn_with_state(shared.clone(), crate::server::owner_only));

        // 1. Ambient tailscale-user-login from a CLI/non-browser caller is rejected 401 when require_owner_token=true.
        let req = Request::builder()
            .uri("/api/v1/snapshot")
            .header("host", "studio.tailnet.ts.net")
            .header("tailscale-user-login", "jordan@example.com")
            .header("x-wheelhouse", "cli")
            .body(Body::empty())
            .unwrap();
        let res = tailnet_app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        // 2. Spoofable browser headers (`Sec-Fetch-Site`, `Sec-Fetch-Mode`, `X-Wheelhouse: web`, `Accept: text/html`)
        //    MUST NEVER bypass `hub.require_owner_token = true` on `/api/*` requests.
        let req = Request::builder()
            .uri("/api/v1/snapshot")
            .header("host", "studio.tailnet.ts.net")
            .header("tailscale-user-login", "jordan@example.com")
            .header("sec-fetch-site", "same-origin")
            .body(Body::empty())
            .unwrap();
        let res = tailnet_app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        let req = Request::builder()
            .uri("/api/v1/snapshot")
            .header("host", "studio.tailnet.ts.net")
            .header("tailscale-user-login", "jordan@example.com")
            .header("sec-fetch-mode", "cors")
            .header("x-wheelhouse", "web")
            .header("accept", "text/html")
            .body(Body::empty())
            .unwrap();
        let res = tailnet_app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        // 2b. Non-`/api/` GET/HEAD static UI requests still allow `tailscale-user-login` fallback,
        //     while non-GET/HEAD non-`/api/` requests still require a token.
        let req =
            Request::builder().method("GET").uri("/").header("host", "studio.tailnet.ts.net").header("tailscale-user-login", "jordan@example.com").body(Body::empty()).unwrap();
        let res = tailnet_app.clone().oneshot(req).await.unwrap();
        assert_ne!(res.status(), StatusCode::UNAUTHORIZED);
        assert_ne!(res.status(), StatusCode::FORBIDDEN);

        let req =
            Request::builder().method("POST").uri("/").header("host", "studio.tailnet.ts.net").header("tailscale-user-login", "jordan@example.com").body(Body::empty()).unwrap();
        let res = tailnet_app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        // 2c. Non-tailnet HTTP requests admitted solely via `hub.allowed_hosts` (non-loopback Host)
        //     MUST require a valid `whown1_` owner token even on GET/HEAD `/api/*` requests.
        let http_app = crate::server::router(shared.clone());
        let req = Request::builder().method("GET").uri("/api/v1/snapshot").header("host", "wh.example.com").body(Body::empty()).unwrap();
        let res = http_app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "non-loopback allowed_hosts GET /api/ must refuse without owner token");

        let req = Request::builder().method("HEAD").uri("/api/v1/snapshot").header("host", "wh.example.com").body(Body::empty()).unwrap();
        let res = http_app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "non-loopback allowed_hosts HEAD /api/ must refuse without owner token");

        let req = Request::builder()
            .method("GET")
            .uri("/api/v1/snapshot")
            .header("host", "wh.example.com")
            .header("authorization", format!("Bearer {}", created.token))
            .body(Body::empty())
            .unwrap();
        let res = http_app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "non-loopback allowed_hosts GET /api/ must pass with whown1_ owner token");

        let req = Request::builder().method("GET").uri("/api/v1/snapshot").header("host", "127.0.0.1:7500").body(Body::empty()).unwrap();
        let res = http_app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "loopback HTTP GET /api/ remains open");

        // 3. Valid whown1_ owner token passes on /api/v1/snapshot & /api/v1/changes (even without tailscale-user-login).
        let req =
            Request::builder().uri("/api/v1/snapshot").header("host", "wh.example.com").header("authorization", format!("Bearer {}", created.token)).body(Body::empty()).unwrap();
        let res = tailnet_app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let snap_bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let snap: Value = serde_json::from_slice(&snap_bytes).unwrap();
        let cursor = snap["cursor"].as_str().expect("snapshot cursor");

        let req = Request::builder()
            .uri(format!("/api/v1/changes?cursor={cursor}"))
            .header("host", "api.internal.net")
            .header("authorization", format!("Bearer {}", created.token))
            .body(Body::empty())
            .unwrap();
        let res = tailnet_app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        // 4. Unknown host is refused 421 Misdirected Request.
        let req = Request::builder()
            .uri("/api/v1/snapshot")
            .header("host", "evil.attacker.com")
            .header("authorization", format!("Bearer {}", created.token))
            .body(Body::empty())
            .unwrap();
        let res = tailnet_app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::MISDIRECTED_REQUEST);

        // 5. Run token / non-owner bearer is refused 403 on owner routes and /api/v1/snapshot.
        let req = Request::builder().uri("/api/v1/snapshot").header("host", "wh.example.com").header("authorization", "Bearer whrt1_deadbeef").body(Body::empty()).unwrap();
        let res = tailnet_app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);

        // 6. Remote-first client::call_http talks directly to a live listener with Bearer whown1_.
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = crate::server::serve_tailnet(tcp, shared).await;
        });
        let base = format!("http://{addr}");
        let auth_hdr = format!("Bearer {}", created.token);
        let (b1, a1) = (base.clone(), auth_hdr.clone());
        let (st, bytes) = tokio::task::spawn_blocking(move || {
            crate::client::call_http(&b1, "GET", "/api/v1/auth/tokens", &[("Authorization", a1.as_str())], None, std::time::Duration::from_secs(5))
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(st, 200, "body: {}", String::from_utf8_lossy(&bytes));
        let listed: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(listed["tokens"].as_array().unwrap().len(), 1);

        // Without token on require_owner_token=true tailnet listener -> 401.
        let b2 = base.clone();
        let (st2, _) =
            tokio::task::spawn_blocking(move || crate::client::call_http(&b2, "GET", "/api/v1/auth/tokens", &[], None, std::time::Duration::from_secs(5))).await.unwrap().unwrap();
        assert_eq!(st2, 401);
        srv.abort();
    }
}
