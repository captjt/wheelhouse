//! The CLI's side of the hub: plain HTTP/1.1 over the local unix socket, OR
//! direct HTTP/HTTPS to a remote control plane when `WH_CONTROL` is set or
//! when this Mac runs a thin worker daemon (`wh worker serve`) / has no local
//! hub socket running.

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

static FORCE_LOCAL: AtomicBool = AtomicBool::new(false);

/// Force this CLI invocation to talk only to the local Unix socket (`--local`).
pub fn force_local(on: bool) {
    FORCE_LOCAL.store(on, Ordering::Relaxed);
}

pub(crate) fn is_forced_local() -> bool {
    if FORCE_LOCAL.load(Ordering::Relaxed) {
        return true;
    }
    std::env::var("WH_LOCAL").ok().is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

/// Paths that always target this Mac's local Unix socket (wrapper, managed
/// agent proxy, worker admin, local agent hooks, and local daemon stop).
fn is_local_only_path(path: &str) -> bool {
    let p = path.split('?').next().unwrap_or(path);
    p.starts_with("/worker/local/v1/") || p.starts_with("/agent/v1/") || p == "/api/hook" || p == "/api/v1/worker" || p.starts_with("/api/v1/worker/") || p == "/api/hub/stop"
}

fn normalize_base_url(raw: &str) -> Option<String> {
    let s = raw.trim().trim_end_matches('/');
    if s.is_empty() {
        return None;
    }
    if s.starts_with("http://") || s.starts_with("https://") { Some(s.to_string()) } else { None }
}

/// Resolve the remote control-plane URL when running in remote-first CLI mode:
/// - `WH_CONTROL` env var always wins (unless `--local` / `WH_LOCAL=1`).
/// - Otherwise, if the local socket answers `GET /api/v1/worker/mode` with
///   `{"mode": "worker", ...}` (thin worker daemon), return its active control
///   plane URL (or `execution.control` from settings).
/// - If the local socket is absent, fall back to `execution.control` from
///   `settings.json` (if pointing at a remote control plane).
pub fn remote_control_url() -> Option<String> {
    if run_token().is_some() || is_forced_local() {
        return None;
    }
    if let Ok(raw) = std::env::var("WH_CONTROL")
        && let Some(u) = normalize_base_url(&raw)
    {
        return Some(u);
    }
    let sock = crate::paths::socket();
    if UnixStream::connect(&sock).is_ok() {
        if let Ok((200, bytes)) = call_local("GET", "/api/v1/worker/mode", &[], None, Duration::from_secs(2))
            && let Ok(v) = serde_json::from_slice::<Value>(&bytes)
            && v["mode"].as_str() == Some("worker")
        {
            if let Some(u) = v["control"].as_str().and_then(normalize_base_url) {
                return Some(u);
            }
            return crate::settings::load().ok().and_then(|s| crate::settings::registry::control_from(&s));
        }
        return None;
    }
    crate::settings::load().ok().and_then(|s| crate::settings::registry::control_from(&s))
}

/// One request. `timeout` bounds connecting, writing and reading.
pub fn call(method: &str, path: &str, body: Option<&Value>, timeout: Duration) -> Result<(u16, Vec<u8>)> {
    call_with(method, path, &[], body, timeout)
}

/// A failure after the whole request went out: the hub may have acted on
/// it (`wh start`'s and `wh run`'s exit 3). Downcast an error to it.
#[derive(Debug)]
pub struct AfterSend(pub String);

impl std::fmt::Display for AfterSend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the hub didn't answer: {}", self.0)
    }
}

impl std::error::Error for AfterSend {}

/// `call`, with headers of the caller's (`x-wh-request-id`). Routes directly
/// to a remote control plane over HTTP/HTTPS when remote-first mode applies.
pub fn call_with(method: &str, path: &str, headers: &[(&str, &str)], body: Option<&Value>, timeout: Duration) -> Result<(u16, Vec<u8>)> {
    if !is_local_only_path(path)
        && let Some(base) = remote_control_url()
    {
        return call_http(&base, method, path, headers, body, timeout);
    }
    call_local(method, path, headers, body, timeout)
}

/// Call the local Unix socket directly (never routed to a remote control plane).
pub fn call_local(method: &str, path: &str, headers: &[(&str, &str)], body: Option<&Value>, timeout: Duration) -> Result<(u16, Vec<u8>)> {
    let sock = crate::paths::socket();
    let mut s = UnixStream::connect(&sock).with_context(|| format!("the hub isn't running ({}): start it with `wh serve` (or `wh worker serve`)", sock.display()))?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    let body = body.map(Value::to_string).unwrap_or_default();
    let extra: String = headers.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nX-Wheelhouse: cli\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    let mut resp = Vec::new();
    s.read_to_end(&mut resp).map_err(|e| AfterSend(e.to_string()))?;
    parse(&resp).map_err(|e| AfterSend(e.to_string()).into())
}

/// Direct HTTP/HTTPS call to a remote Wheelhouse control plane, attaching
/// `X-Wheelhouse: cli` and `Authorization: Bearer <whown1_...>` when an owner
/// token is available via `WH_OWNER_TOKEN` or `~/.config/wheelhouse/owner.token`.
pub fn call_http(base: &str, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&Value>, timeout: Duration) -> Result<(u16, Vec<u8>)> {
    let url = format!("{}{}", base.trim_end_matches('/'), path);
    let method_owned = method.to_string();
    let headers_owned: Vec<(String, String)> = headers.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect();
    let body_bytes = body.map(|v| serde_json::to_vec(v).unwrap_or_default());
    let has_auth = headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("authorization"));
    let owner_token = if has_auth { None } else { crate::control::auth::load_saved_token() };

    let run = move || -> Result<(u16, Vec<u8>)> {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().context("starting HTTP client runtime")?;
        rt.block_on(async move {
            let connect_timeout = timeout.min(Duration::from_secs(10));
            let http = crate::crypto::http_client_builder_for(&url, None).await?.connect_timeout(connect_timeout).timeout(timeout).build().context("building HTTP client")?;
            let m = reqwest::Method::from_bytes(method_owned.as_bytes()).with_context(|| format!("invalid HTTP method {method_owned:?}"))?;
            let mut req = http.request(m, &url).header("X-Wheelhouse", "cli").header("Accept", "application/json").header("Accept-Encoding", "gzip");
            if let Some(tok) = owner_token {
                req = req.header("Authorization", format!("Bearer {tok}"));
            }
            for (k, v) in headers_owned {
                req = req.header(k, v);
            }
            if let Some(bytes) = body_bytes {
                req = req.header("Content-Type", "application/json").body(bytes);
            }
            let resp = req.send().await.map_err(|e| if e.is_connect() { anyhow!("couldn't reach control plane {url}: {e}") } else { AfterSend(e.to_string()).into() })?;
            let status = resp.status().as_u16();
            let gzipped =
                resp.headers().get(reqwest::header::CONTENT_ENCODING).and_then(|v| v.to_str().ok()).is_some_and(|v| v.split(',').any(|t| t.trim().eq_ignore_ascii_case("gzip")));
            let raw = resp.bytes().await.map_err(|e| AfterSend(e.to_string()))?.to_vec();
            let bytes = if gzipped && !raw.is_empty() {
                let mut out = Vec::new();
                flate2::read::GzDecoder::new(&raw[..]).read_to_end(&mut out).map_err(|e| AfterSend(format!("decoding gzip response: {e}")))?;
                out
            } else {
                raw
            };
            Ok((status, bytes))
        })
    };

    // Never nest a Tokio runtime inside an async test thread.
    if tokio::runtime::Handle::try_current().is_ok() { std::thread::spawn(run).join().map_err(|_| anyhow!("remote HTTP client thread panicked"))? } else { run() }
}

fn parse(resp: &[u8]) -> Result<(u16, Vec<u8>)> {
    let split = resp.windows(4).position(|w| w == b"\r\n\r\n").ok_or_else(|| anyhow!("a response without headers"))?;
    let head = String::from_utf8_lossy(&resp[..split]);
    let mut body = resp[split + 4..].to_vec();
    let status: u16 = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).ok_or_else(|| anyhow!("a response without a status"))?;
    let chunked = head.lines().any(|l| {
        let l = l.to_ascii_lowercase();
        l.starts_with("transfer-encoding:") && l.contains("chunked")
    });
    if chunked {
        body = dechunk(&body)?;
    }
    Ok((status, body))
}

fn dechunk(mut b: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = b.windows(2).position(|w| w == b"\r\n").ok_or_else(|| anyhow!("a bad chunk"))?;
        let size = usize::from_str_radix(String::from_utf8_lossy(&b[..eol]).split(';').next().unwrap_or("").trim(), 16)?;
        b = &b[eol + 2..];
        if size == 0 {
            return Ok(out);
        }
        if b.len() < size {
            bail!("a short chunk");
        }
        out.extend_from_slice(&b[..size]);
        b = &b[(size + 2).min(b.len())..];
    }
}

/// A JSON request; an error response becomes an error.
pub fn json(method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
    json_within(method, path, body, Duration::from_secs(15))
}

/// `json`, for a write that takes as long as GitHub does (posting a review
/// and its replies).
pub fn json_within(method: &str, path: &str, body: Option<&Value>, timeout: Duration) -> Result<Value> {
    let (status, bytes) = call(method, path, body, timeout)?;
    let v: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    if !(200..300).contains(&status) {
        let msg = v["error"].as_str().map(str::to_string).unwrap_or_else(|| v.to_string());
        bail!("{msg}");
    }
    Ok(v)
}

// ---- a managed pane's `wh`, by its run token ----

/// The run token of a remote run's pane: the secret in the file
/// `WH_RUN_TOKEN_FILE` names. In such a pane, `wh` reaches the run's control
/// plane through its worker (`WH_SOCKET`), on `/agent/v1/*`, with this.
pub fn run_token() -> Option<String> {
    let file = std::env::var_os("WH_RUN_TOKEN_FILE").filter(|f| !f.is_empty())?;
    let s = std::fs::read_to_string(file).ok()?;
    let s = s.trim();
    (s.starts_with(crate::execution::spec::RUN_TOKEN_PREFIX) && s.len() < 128).then(|| s.to_string())
}

/// The folder a run's own files are in, beside its token: where `wh
/// images` writes what it fetched.
pub fn run_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("WH_RUN_TOKEN_FILE").map(std::path::PathBuf::from).and_then(|f| f.parent().map(|p| p.to_path_buf()))
}

/// One request to `/agent/v1/<path>` with the run's token.
///
/// On a Mac worker, `WH_SOCKET` routes through the local worker Unix socket.
/// Inside a Kubernetes sandbox (where `WH_SOCKET` is unset and `WH_CONTROL` is
/// set), calls go straight to the control plane over HTTPS (honoring
/// `WH_CONTROL_RELAY` if set) using the scoped `whrun1_` bearer token.
pub fn agent(method: &str, path: &str, body: Option<&Value>, timeout: Duration) -> Result<(u16, Vec<u8>)> {
    let token = run_token().ok_or_else(|| anyhow!("this pane's run token can't be read"))?;
    let auth = format!("Bearer {token}");
    let full_path = format!("/agent/v1/{path}");
    let has_socket = std::env::var_os("WH_SOCKET").is_some_and(|v| !v.is_empty());
    if !has_socket
        && !is_forced_local()
        && let Ok(raw) = std::env::var("WH_CONTROL")
        && let Some(base) = normalize_base_url(&raw)
    {
        return call_http(&base, method, &full_path, &[("Authorization", auth.as_str())], body, timeout);
    }
    call_with(method, &full_path, &[("Authorization", auth.as_str())], body, timeout)
}

/// An agent API error's words: `{"error": {"message": …}}`, or a string.
pub fn agent_error(bytes: &[u8]) -> String {
    let v: Value = serde_json::from_slice(bytes).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(bytes).into_owned()));
    v["error"]["message"].as_str().or_else(|| v["error"].as_str()).or_else(|| v.as_str()).map(str::to_string).unwrap_or_else(|| v.to_string())
}

/// `agent`, as JSON; an error response becomes an error.
pub fn agent_json(method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
    agent_json_within(method, path, body, Duration::from_secs(30))
}

pub fn agent_json_within(method: &str, path: &str, body: Option<&Value>, timeout: Duration) -> Result<Value> {
    let (status, bytes) = agent(method, path, body, timeout)?;
    if !(200..300).contains(&status) {
        bail!("{}", agent_error(&bytes));
    }
    Ok(serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

pub fn text(path: &str) -> Result<String> {
    let (status, bytes) = call("GET", path, None, Duration::from_secs(15))?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    if !(200..300).contains(&status) {
        bail!("{}", text.trim());
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    #[test]
    fn chunked_bodies() {
        let resp = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        let (status, body) = super::parse(resp).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"hello world");
        let resp = b"HTTP/1.1 404 Not Found\r\ncontent-length: 2\r\n\r\nno";
        assert_eq!(super::parse(resp).unwrap(), (404, b"no".to_vec()));
    }

    #[test]
    fn local_only_paths_include_api_hook() {
        assert!(super::is_local_only_path("/api/hook"));
        assert!(super::is_local_only_path("/api/hook?foo=1"));
        assert!(super::is_local_only_path("/api/v1/worker/status"));
        assert!(super::is_local_only_path("/agent/v1/whoami"));
        assert!(super::is_local_only_path("/worker/local/v1/register"));
        assert!(super::is_local_only_path("/api/hub/stop"));
        assert!(!super::is_local_only_path("/api/state"));
        assert!(!super::is_local_only_path("/api/v1/workers"));
    }

    #[tokio::test]
    async fn call_http_requests_and_decodes_gzip_from_tailnet_router() {
        use std::time::Duration;

        let mut core = crate::hub::test_core();
        core.tailnet_owner = Some("owner@example.com".into());
        for i in 0..8 {
            let id = core.open(&crate::hub::Who::Owner, &format!("Gzip CLI docket {i} with enough payload text to exceed one kilobyte"), serde_json::json!({})).unwrap();
            let _ = core.append(&id, "note", &crate::hub::Who::Owner, Some("Repeated note content for gzip compression over remote CLI. ".repeat(4)), serde_json::json!({}));
        }
        let shared = crate::hub::Shared::new(core);
        let created = crate::control::auth::create(&shared, "gzip-cli").unwrap();
        let app = crate::server::tailnet_router(shared);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = format!("http://{addr}");
        let auth = format!("Bearer {}", created.token);
        // Confirm the tailnet listener genuinely serves gzip when Accept-Encoding: gzip is sent.
        let raw_resp = reqwest::Client::new().get(format!("{base}/api/state")).header("Authorization", &auth).header("Accept-Encoding", "gzip").send().await.unwrap();
        assert_eq!(raw_resp.status(), 200);
        assert_eq!(raw_resp.headers().get(reqwest::header::CONTENT_ENCODING).and_then(|v| v.to_str().ok()), Some("gzip"));

        // Verify call_http sends Accept-Encoding: gzip and transparently decodes the JSON body.
        let (status, bytes) = tokio::task::spawn_blocking(move || super::call_http(&base, "GET", "/api/state", &[("Authorization", auth.as_str())], None, Duration::from_secs(5)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status, 200);
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("decoded gzip JSON");
        assert!(v["dockets"].as_array().is_some_and(|a| a.len() >= 8), "expected decoded dockets in /api/state");
        srv.abort();
    }
}
