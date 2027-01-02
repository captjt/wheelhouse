//! The hub's HTTP API and the web app, on localhost (TCP) and on a unix
//! socket for the CLI and the agents' hooks.
//!
//! - `GET /api/state`: dockets, what needs you, agents.
//! - `GET /api/dockets/{id}`: one docket, its entries, and its check
//!   (`?after=N`: only the entries after seq N).
//! - `POST /api/dockets`, `/api/dockets/{id}/note`, `/set`, `/open`.
//! - `GET /api/dockets/{id}/export`: JSON lines, checkable without the hub.
//! - `POST /api/hook`: from `wh hook`.
//! - `GET /api/events`: server-sent events when anything changes.

use anyhow::{Context, Result};
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use futures_util::SinkExt as _;
use include_dir::{Dir, include_dir};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::{BroadcastStream, ReceiverStream};

use crate::agents;
use crate::hub::{Shared, Who};
use crate::record::{self, DocketState, mark};

static WEB: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/web/dist");

pub fn http_addr() -> Option<std::net::SocketAddr> {
    let v = std::env::var("WH_HTTP").unwrap_or_else(|_| "127.0.0.1:7500".into());
    if v == "off" { None } else { v.parse().ok() }
}

/// Responses eligible for gzip compression on browser and owner API routes.
#[derive(Clone, Copy, Default)]
struct Compressible;

impl tower_http::compression::Predicate for Compressible {
    fn should_compress<B>(&self, response: &axum::http::Response<B>) -> bool
    where
        B: axum::body::HttpBody,
    {
        let status = response.status();
        if !status.is_success() || matches!(status, StatusCode::NO_CONTENT | StatusCode::PARTIAL_CONTENT | StatusCode::NOT_MODIFIED) {
            return false;
        }
        let h = response.headers();
        if h.contains_key(header::CONTENT_ENCODING) || h.contains_key("x-wh-control-sig") || h.contains_key("x-wh-pair") {
            return false;
        }
        if response.body().size_hint().exact().is_some_and(|n| n < 1024) {
            return false;
        }
        let Some(ct) = h.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()) else {
            return false;
        };
        let mime = ct.split(';').next().unwrap_or("").trim();
        let Some((kind, sub)) = mime.split_once('/') else {
            return false;
        };
        let (kind, sub) = (kind.trim(), sub.trim());
        if kind.eq_ignore_ascii_case("text") {
            return !sub.eq_ignore_ascii_case("event-stream");
        }
        if kind.eq_ignore_ascii_case("audio") || kind.eq_ignore_ascii_case("video") {
            return false;
        }
        if kind.eq_ignore_ascii_case("image") {
            return sub.eq_ignore_ascii_case("svg+xml");
        }
        if kind.eq_ignore_ascii_case("application") {
            return sub.eq_ignore_ascii_case("json")
                || sub.eq_ignore_ascii_case("x-ndjson")
                || sub.eq_ignore_ascii_case("manifest+json")
                || sub.eq_ignore_ascii_case("javascript")
                || sub.eq_ignore_ascii_case("xml")
                || sub.eq_ignore_ascii_case("wasm");
        }
        false
    }
}

fn compression_layer() -> tower_http::compression::CompressionLayer<Compressible> {
    tower_http::compression::CompressionLayer::new().gzip(true).quality(tower_http::compression::CompressionLevel::Default).compress_when(Compressible)
}

pub fn router(shared: Shared) -> Router {
    router_inner(shared, false)
}

fn router_inner(shared: Shared, compress: bool) -> Router {
    let mut app_routes = Router::new()
        .route("/api/state", get(state))
        .route("/api/status", get(status))
        .route("/api/fleet", get(fleet))
        .route("/api/dockets", post(new_docket))
        .route("/api/dockets/{id}", get(docket))
        .route("/api/v1/dockets/{id}/usage", get(docket_usage_route))
        .route("/api/v1/dockets/{id}/budget-override", post(docket_budget_override_route))
        .route("/api/dockets/{id}/subagents", get(docket_subagents))
        .route("/api/dockets/{id}/note", post(note))
        .route("/api/dockets/{id}/compose", post(compose))
        .route("/api/calls", post(call_add).layer(axum::extract::DefaultBodyLimit::max(crate::calls::MAX_TRANSCRIPT * 2 + (64 << 10))))
        .route("/api/dockets/{id}/calls/{call}/listen", post(call_listen))
        .route("/api/dockets/{id}/proposals/{n}", post(call_proposal))
        .route("/api/dockets/{id}/set", post(set))
        .route("/api/dockets/{id}/open", post(open_in_rex))
        .route("/api/dockets/{id}/hold", post(hold))
        .route("/api/dockets/{id}/standing", post(standing))
        .route("/api/dockets/{id}/check", post(run_checks))
        .route("/api/dockets/{id}/screen", get(screen))
        .route("/api/dockets/{id}/keys", post(send_keys))
        .route("/api/dockets/{id}/terminal/input", post(terminal_input))
        .route("/api/dockets/{id}/diff", get(docket_diff))
        .route("/api/dockets/{id}/comments", post(comment))
        .route("/api/dockets/{id}/send", post(send))
        .route("/api/dockets/{id}/queue/{q}/cancel", post(unqueue))
        .route("/api/dockets/{id}/approve", post(approve))
        .route("/api/dockets/{id}/deny", post(deny))
        .route("/api/dockets/{id}/picker", get(picker_now))
        .route("/api/dockets/{id}/pick", post(pick))
        .route("/api/dockets/{id}/export", get(export))
        .route("/api/dockets/{id}/record", get(record_view))
        .route("/api/dockets/{id}/record/{seq}", get(record_entry))
        .route("/api/dockets/{id}/verify", get(verify_one))
        .route("/api/dockets/{id}/artifacts", get(artifacts_list).post(artifacts_attach).layer(axum::extract::DefaultBodyLimit::max(crate::artifacts::MAX * 4 / 3 + (1 << 20))))
        .route("/api/blobs/{digest}", get(blob))
        .route("/api/images", post(image_stage).layer(axum::extract::DefaultBodyLimit::max(crate::images::MAX + (64 << 10))))
        .route("/api/dockets/{id}/images", get(images_list))
        .route("/api/verify", get(verify_all))
        .route("/api/keys", get(keys_status))
        .route("/api/keys/rotate", post(keys_rotate))
        .route("/api/dockets/{id}/intent", post(set_intent))
        .route("/api/dockets/{id}/linear", post(link_linear))
        .route("/api/dockets/{id}/brief", get(brief_of))
        .route("/api/dockets/from-linear", post(from_linear))
        .route("/api/linear/search", get(linear_search))
        .route("/api/brief", get(brief_of_pane))
        .route("/api/messages", get(messages_list).post(messages_send))
        .route("/api/messages/wait", get(messages_wait))
        .route("/api/messages/{n}", get(messages_read))
        .route("/api/messages/{n}/reply", post(messages_reply))
        .route("/api/messages/{n}/done", post(messages_done))
        .route("/api/traffic", get(traffic))
        .route("/api/traffic/{kind}/{n}", get(traffic_one))
        .route("/api/panes/name", post(pane_name))
        .route("/api/whoami", get(whoami))
        .route("/api/join", post(join_docket))
        .route("/api/leave", post(leave_docket))
        .route("/api/agents/start", post(start_agent))
        .route("/api/folders", get(folders_list))
        .route("/api/hosts", get(hosts_list))
        .route("/api/hosts/browse", get(hosts_browse))
        .route("/api/hub/stop", post(hub_stop))
        .route("/api/push/key", get(push_key))
        .route("/api/push/subscribe", post(push_subscribe))
        .route("/api/push/unsubscribe", post(push_unsubscribe))
        .route("/api/push/test", post(push_test))
        .route("/api/recap", get(recap))
        .route("/api/build", get(build_status))
        .route("/api/build/start", post(build_start))
        .route("/api/build/settings", post(build_settings))
        .route("/api/build/discard", post(build_discard))
        .route("/api/review", get(review_status))
        .route("/api/review/check", post(review_check))
        .route("/api/import/rex-reviewer", post(import_rex_reviewer))
        .route("/api/review/settings", post(review_settings))
        .route("/api/settings", get(settings_view).post(settings_change))
        .route("/api/settings/schema", get(settings_schema))
        .route("/api/views", get(ui_views_get))
        .route("/api/settings/doc", get(settings_doc).post(settings_doc_save))
        .route("/api/settings/doc/reset", post(settings_doc_reset))
        .route("/api/settings/lua", get(settings_lua_get))
        .route("/api/settings/migrate", post(settings_migrate))
        .route("/api/settings/history", get(settings_history_list))
        .route("/api/settings/history/restore", post(settings_history_restore))
        .route("/api/settings/history/{*id}", get(settings_history_read))
        .route("/api/settings/repos/test-checks", post(settings_test_repo_checks))
        .merge(crate::setup::routes())
        .route("/api/review/pickup", post(review_pickup))
        .route("/api/review/preview", post(review_native_preview))
        .route("/api/review/post", post(review_native_post))
        .route("/api/review/dismiss", post(review_native_dismiss))
        .route("/api/review/retry", post(review_native_retry))
        .route("/api/review/check-now", post(review_native_check_now))
        .route("/api/share", post(share_start))
        .route("/api/share/stop", post(share_stop))
        .route("/api/hook", post(hook))
        .route("/api/memory", get(memory_list).post(memory_remember))
        .route("/api/memory/recall", post(memory_recall))
        .route("/api/memory/forget", post(memory_forget))
        .route("/api/memory/accept", post(memory_accept))
        .route("/api/memory/keep", post(memory_keep))
        .route("/api/memory/stats", get(memory_stats))
        .route("/api/memory/repos", get(memory_repos))
        .route("/api/memory/list", get(memory_view_list))
        .route("/api/memory/one", get(memory_one))
        .route("/api/memory/given", get(memory_given))
        .route("/api/memory/preview", post(memory_preview))
        .route("/api/memory/map", get(memory_map))
        .merge(crate::team::api::routes())
        .merge(crate::control::api::routes())
        .merge(crate::control::auth::routes())
        .merge(crate::control::changes::routes())
        .merge(crate::control::pools::routes())
        .merge(crate::control::providers::routes())
        .merge(crate::control::placement::routes())
        .merge(crate::control::effects::routes())
        .merge(crate::control::lineages::routes())
        .merge(crate::control::health::routes())
        .merge(crate::control::bindings::routes())
        .merge(crate::control::enroll::routes())
        .merge(crate::worker::remote::routes())
        .merge(crate::worker::status::routes())
        .fallback(asset)
        .layer(middleware::from_fn(etag));
    if compress {
        app_routes = app_routes.layer(compression_layer());
    }

    // Streaming and signed worker/agent routes bypass etag and compression.
    let raw_routes = Router::new()
        .route("/api/events", get(events))
        .route("/api/dockets/{id}/terminal/stream", get(terminal_stream))
        .route("/api/dockets/{id}/terminal/ws", get(terminal_ws))
        .merge(crate::control::worker_api::routes(shared.clone()))
        .merge(crate::control::agent_api::routes(shared.clone()));

    app_routes
        .merge(raw_routes)
        // An agent never answers its own permission prompt (crate::peer).
        .layer(middleware::from_fn_with_state(shared.clone(), crate::peer::no_agent_answers))
        .layer(middleware::from_fn_with_state(shared.clone(), guard))
        .with_state(shared)
}

/// A GET's JSON answer carries a tag of its bytes, and a client that
/// already has those bytes (`If-None-Match`) gets 304 and no body: the
/// apps fetch the whole state, and the docket they show, on every change
/// anywhere, and most of it hasn't changed. Event streams and anything
/// that isn't JSON pass as they are.
async fn etag(req: Request, next: Next) -> Response {
    if req.method() != Method::GET {
        return next.run(req).await;
    }
    let have = req.headers().get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()).map(str::to_string);
    let res = next.run(req).await;
    let json = res.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_some_and(|t| t.starts_with("application/json"));
    if res.status() != StatusCode::OK || !json || res.headers().contains_key(header::ETAG) {
        return res;
    }
    let (mut parts, body) = res.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "the hub couldn't read its own answer").into_response();
    };
    let tag = format!("\"{}\"", record::hex::encode(&<sha2::Sha256 as sha2::Digest>::digest(&bytes)[..16]));
    let Ok(value) = header::HeaderValue::from_str(&tag) else { return Response::from_parts(parts, axum::body::Body::from(bytes)) };
    parts.headers.insert(header::ETAG, value.clone());
    // Kept, but asked about again every time.
    parts.headers.entry(header::CACHE_CONTROL).or_insert(header::HeaderValue::from_static("private, no-cache"));
    if have.as_deref().is_some_and(|h| matches_tag(h, &tag)) {
        let mut not = Response::new(axum::body::Body::empty());
        *not.status_mut() = StatusCode::NOT_MODIFIED;
        not.headers_mut().insert(header::ETAG, value);
        if let Some(c) = parts.headers.get(header::CACHE_CONTROL) {
            not.headers_mut().insert(header::CACHE_CONTROL, c.clone());
        }
        return not;
    }
    Response::from_parts(parts, axum::body::Body::from(bytes))
}

/// Whether an `If-None-Match` list names `tag` (weakly, as a GET compares).
fn matches_tag(list: &str, tag: &str) -> bool {
    list.split(',').map(str::trim).any(|t| t == "*" || t.trim_start_matches("W/") == tag)
}

pub async fn serve(shared: Shared) -> Result<()> {
    let sock = crate::paths::socket();
    let _ = std::fs::remove_file(&sock);
    let unix = tokio::net::UnixListener::bind(&sock).with_context(|| format!("binding {}", sock.display()))?;
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600));
    }
    let app = router(shared.clone());
    // Vectors and other words the memory search lacks (crate::memory_find).
    crate::memory_find::warm(shared.clone());
    // The worker's local endpoint is on the socket only, and an agent's
    // `/agent/v1/*` there goes through its worker, which knows each caller's
    // process.
    let unix_app = match crate::worker::installed() {
        Some(w) => crate::worker::local::with_agents(app.clone().merge(crate::worker::local::router(w.clone())), w, Some(shared.clone())),
        None => app.clone(),
    };
    // Each request on the socket knows its peer (crate::peer), and is
    // marked as the socket's, so one served without a peer fails closed.
    let unix_app = unix_app.layer(axum::Extension(crate::peer::OnSocket));
    let on_unix = async { crate::peer::serve(unix, unix_app).await.context("socket") };
    let on_http = async {
        let Some(addr) = http_addr() else { return std::future::pending::<Result<()>>().await };
        let tcp = tokio::net::TcpListener::bind(addr).await.with_context(|| format!("binding {addr}"))?;
        say!("Wheelhouse on http://{addr}");
        crate::peer::serve_http(tcp, app.clone()).await.context("http")
    };
    let tailnet_shared = shared.clone();
    let on_tailnet = async {
        let Some(addr) = crate::tailnet::listen_addr() else { return std::future::pending::<Result<()>>().await };
        let tcp = tokio::net::TcpListener::bind(addr).await.with_context(|| format!("binding {addr}"))?;
        say!("tailnet listener on {addr} (wh web publishes it)");
        serve_tailnet(tcp, tailnet_shared).await.context("tailnet")
    };
    tokio::try_join!(on_unix, on_http, on_tailnet)?;
    Ok(())
}

/// Build the router served on the tailnet listener (`owner_only` outside gzip-enabled routes).
pub(crate) fn tailnet_router(shared: Shared) -> Router {
    router_inner(shared.clone(), true).layer(middleware::from_fn_with_state(shared, owner_only))
}

/// Serve the tailnet listener (`127.0.0.1:7501`, behind `tailscale serve`)
/// through [`crate::peer::serve_http`] so loopback connections from local agent
/// processes forging `tailscale-user-login` are refused.
pub(crate) async fn serve_tailnet(tcp: tokio::net::TcpListener, shared: Shared) -> std::io::Result<()> {
    crate::peer::serve_http(tcp, tailnet_router(shared)).await
}

/// The tailnet listener answers only the Mac's own Tailscale user (or a
/// cryptographic `whown1_` owner token). When `hub.require_owner_token` is
/// enabled, ALL `/api/*` requests (and any non-GET/HEAD request) MUST
/// authenticate with a valid `whown1_` owner token — spoofable browser headers
/// (`Sec-Fetch-Site`, `X-Wheelhouse: web`, `Accept: text/html`) never bypass
/// token enforcement. Ambient `tailscale-user-login` fallback is permitted
/// only for non-`/api/` `GET`/`HEAD` static UI asset requests.
pub(crate) async fn owner_only(State(shared): State<Shared>, mut req: Request, next: Next) -> Response {
    // A worker's routes are signed by its enrolled key on every request:
    // a tagged node or a sandbox carries no
    // Tailscale login. The host-name check still applies (`guard`).
    // So is an agent's, by its run token, and through its worker,
    // by the worker's key too (`control::agent_api`).
    if is_worker_route(req.uri().path()) || crate::control::agent_api::is_route(req.uri().path()) {
        req.extensions_mut().insert(TailnetWorker);
        return next.run(req).await;
    }
    if let Some(tok) = crate::control::auth::parse_bearer(req.headers()).map(str::to_string) {
        if tok.starts_with(crate::control::auth::OWNER_TOKEN_PREFIX) {
            return match crate::control::auth::verify(&shared, &tok) {
                Some(owner_tok) => {
                    req.extensions_mut().insert(owner_tok);
                    req.extensions_mut().insert(ViaTailnet);
                    next.run(req).await
                }
                None => (StatusCode::UNAUTHORIZED, "Invalid or revoked Wheelhouse owner token").into_response(),
            };
        }
        return (StatusCode::FORBIDDEN, "That token can't access owner routes").into_response();
    }
    let auth_cfg = shared.auth_cfg();
    let path = req.uri().path();
    let is_api = path == "/api" || path.starts_with("/api/");
    let is_static_ui = !is_api && matches!(*req.method(), Method::GET | Method::HEAD);
    if auth_cfg.require_owner_token && !is_static_ui {
        return (StatusCode::UNAUTHORIZED, "An owner token (Authorization: Bearer whown1_...) is required for API/CLI access on this hub").into_response();
    }
    let login = req.headers().get("tailscale-user-login").and_then(|v| v.to_str().ok()).map(str::to_string);
    let owner = shared.lock().tailnet_owner.clone();
    match (login, owner) {
        (Some(l), Some(o)) if l.eq_ignore_ascii_case(&o) => {
            req.extensions_mut().insert(ViaTailnet);
            next.run(req).await
        }
        (_, None) => (StatusCode::SERVICE_UNAVAILABLE, "Wheelhouse doesn't know its owner yet: is Tailscale running on the Mac?").into_response(),
        _ => (StatusCode::FORBIDDEN, "Wheelhouse answers only this Mac's Tailscale user").into_response(),
    }
}

// ---- the guard ----

/// Our own host names only (DNS rebinding), and no cross-site writes.
async fn guard(State(shared): State<Shared>, mut req: Request, next: Next) -> Response {
    let via_tailnet = req.extensions().get::<ViaTailnet>().is_some() || req.extensions().get::<TailnetWorker>().is_some();
    let auth_cfg = shared.auth_cfg();
    if !host_ok(req.headers(), via_tailnet, &auth_cfg.allowed_hosts) {
        return (StatusCode::MISDIRECTED_REQUEST, "unknown host").into_response();
    }
    // A worker's call is signed by its enrolled key (`/worker/v1`,
    // `control::worker_api`), and an agent's by its run token: never a
    // browser's, so neither carries a site to check.
    let peer = is_worker_route(req.uri().path()) || crate::control::agent_api::is_route(req.uri().path());
    // Also verify `whown1_` owner tokens on the HTTP listener (for reverse-proxy
    // deployments matching `hub.allowed_hosts`); `peer::no_agent_answers` still
    // enforces local loopback anti-agent checks downstream.
    if !peer
        && req.extensions().get::<crate::control::auth::OwnerToken>().is_none()
        && let Some(tok) = crate::control::auth::parse_bearer(req.headers()).map(str::to_string)
        && tok.starts_with(crate::control::auth::OWNER_TOKEN_PREFIX)
    {
        match crate::control::auth::verify(&shared, &tok) {
            Some(owner_tok) => {
                req.extensions_mut().insert(owner_tok);
            }
            None => return (StatusCode::UNAUTHORIZED, "Invalid or revoked Wheelhouse owner token").into_response(),
        }
    }
    let h = req.headers();
    let api = req.uri().path() == "/api" || req.uri().path().starts_with("/api/");
    let has_owner_token = req.extensions().get::<crate::control::auth::OwnerToken>().is_some();
    let non_loopback_peer = req.extensions().get::<axum::extract::ConnectInfo<crate::peer::TcpPeer>>().is_some_and(|axum::extract::ConnectInfo(tcp)| !tcp.peer.ip().is_loopback());
    let is_static_ui = !api && matches!(*req.method(), Method::GET | Method::HEAD);
    // Non-tailnet requests from a non-loopback TCP peer or admitted via a
    // non-loopback `hub.allowed_hosts` Host header must carry a verified
    // `whown1_` owner token for ALL `/api/*` requests (GET/HEAD included),
    // closing `Host: 127.0.0.1` spoofing on non-loopback `WH_HTTP` binds.
    if !peer && !via_tailnet && !has_owner_token {
        if api && (!is_loopback_host(h) || non_loopback_peer) {
            return (StatusCode::UNAUTHORIZED, "An owner token (Authorization: Bearer whown1_...) is required for remote host API access").into_response();
        }
        if auth_cfg.require_owner_token && non_loopback_peer && !is_static_ui {
            return (StatusCode::UNAUTHORIZED, "An owner token (Authorization: Bearer whown1_...) is required for remote access on this hub").into_response();
        }
    }
    let writes_ok = same_site(h) || has_owner_token;
    if req.method() != Method::GET && req.method() != Method::HEAD && !peer && !writes_ok {
        return (StatusCode::FORBIDDEN, "cross-site request refused").into_response();
    }
    // Browser WebSocket upgrades carry interactive write authority over GET:
    // enforce strict same-origin / owner-token checks to prevent CSWSH.
    let is_ws_upgrade = h.get(header::UPGRADE).and_then(|v| v.to_str().ok()).is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    if is_ws_upgrade && !peer && !has_owner_token && !ws_same_site(h) {
        return (StatusCode::FORBIDDEN, "cross-site WebSocket refused").into_response();
    }
    let mut res = next.run(req).await;
    if api {
        // An answer that differs by who asks is never taken for another's.
        res.headers_mut().append(header::VARY, axum::http::HeaderValue::from_static("Origin"));
    }
    res
}

/// Set on requests that came through the tailnet listener, after the owner check.
#[derive(Clone, Copy)]
pub(crate) struct ViaTailnet;

/// Set on a worker's request that came through the tailnet listener: no
/// owner check (it's signed instead), so it's not `ViaTailnet`, but its
/// tailnet host name is still this Mac's.
#[derive(Clone, Copy)]
pub(crate) struct TailnetWorker;

/// The worker transport's routes, exactly: no
/// other path under `/worker/v1/` skips a check.
fn is_worker_route(path: &str) -> bool {
    crate::control::worker_api::is_route(path)
}

fn host_name(h: &HeaderMap) -> &str {
    let host = h.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
    match host.rsplit_once(':') {
        Some((n, port)) if port.chars().all(|c| c.is_ascii_digit()) => n,
        _ => host,
    }
}

fn is_loopback_host(h: &HeaderMap) -> bool {
    matches!(host_name(h), "127.0.0.1" | "localhost" | "[::1]")
}

/// Loopback names always; a tailnet name through the tailnet listener;
/// or any hostname matching `hub.allowed_hosts` (exact or `*.domain`).
fn host_ok(h: &HeaderMap, via_tailnet: bool, allowed_hosts: &[String]) -> bool {
    let name = host_name(h);
    matches!(name, "127.0.0.1" | "localhost" | "[::1]")
        || (via_tailnet && name.ends_with(".ts.net"))
        || allowed_hosts.iter().any(|pat| crate::control::auth::host_pattern_matches(name, pat))
}

/// A write must carry our header (which forces a CORS preflight that's never
/// answered), and its Origin, when sent, must be this host.
fn same_site(h: &HeaderMap) -> bool {
    if h.get("x-wheelhouse").is_none() {
        return false;
    }
    let Some(origin) = h.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else { return true };
    same_origin(h, origin)
}

/// Browser WebSocket upgrades cannot send custom headers like `X-Wheelhouse`,
/// so verify `Origin` (mandated by RFC 6455) matches this host and
/// `Sec-Fetch-Site` is not cross-site. Non-browser callers without `Origin`
/// must send `X-Wheelhouse` (or authenticate with an owner token).
fn ws_same_site(h: &HeaderMap) -> bool {
    if let Some(site) = h.get("sec-fetch-site").and_then(|v| v.to_str().ok())
        && !site.eq_ignore_ascii_case("same-origin")
        && !site.eq_ignore_ascii_case("none")
    {
        return false;
    }
    if let Some(origin) = h.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        return same_origin(h, origin);
    }
    h.get("x-wheelhouse").is_some()
}

/// Whether `origin` is this host's own: the app this hub serves.
fn same_origin(h: &HeaderMap, origin: &str) -> bool {
    let host = h.get("x-forwarded-host").or_else(|| h.get(header::HOST)).and_then(|v| v.to_str().ok()).unwrap_or("");
    let origin_host = origin.split_once("://").map_or(origin, |(_, rest)| rest);
    origin_host.eq_ignore_ascii_case(host)
}

// ---- handlers ----

pub(crate) type ApiResult = std::result::Result<Json<Value>, (StatusCode, Json<Value>)>;

fn fail(status: StatusCode, msg: impl std::fmt::Display) -> (StatusCode, Json<Value>) {
    (status, Json(json!({ "error": msg.to_string() })))
}

fn api_err(e: crate::execution::codes::ApiError) -> (StatusCode, Json<Value>) {
    let status = StatusCode::from_u16(e.code.status()).unwrap_or(StatusCode::CONFLICT);
    (status, Json(json!({ "error": e.message })))
}

fn internal(e: anyhow::Error) -> (StatusCode, Json<Value>) {
    fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
}

/// A docket as the apps show it: its state, plus what its agents are doing
/// now. `live` is its lead's (`agents::lead`); each of `agents` has its own.
fn view(core: &crate::hub::Core, st: &DocketState) -> Value {
    let remotes: Vec<crate::control::live::ActiveRemote> =
        crate::control::live::active_remotes(core.store.conn(), &core.live).unwrap_or_default().into_iter().filter(|r| r.docket == st.id).collect();
    view_with(core, st, &remotes)
}

fn view_with(core: &crate::hub::Core, st: &DocketState, remotes: &[crate::control::live::ActiveRemote]) -> Value {
    let lead = agents::lead(core, st);
    let live = lead.as_deref().and_then(|b| agents::live(core, b));
    let quick = !st.is_open()
        && st.protocol == "agent"
        && st.prompts <= 1
        && st.ended_at.as_deref().and_then(|e| {
            let start = crate::time::parse(&st.created_at)?;
            let end = crate::time::parse(e)?;
            Some((end - start).whole_seconds() < 300)
        }) == Some(true);
    let mut v = serde_json::to_value(st).unwrap_or_default();
    // The list needs the start of a prompt or turn; the docket's own page
    // reads the whole of it from the record.
    for k in ["last_prompt", "last_turn"] {
        if let Some(t) = v[k].as_str()
            && t.chars().count() > 600
        {
            v[k] = json!(format!("{}…", t.chars().take(600).collect::<String>()));
        }
    }
    v["live"] = json!(live);
    v["lead"] = json!(lead);
    let remote_lead = remotes.iter().min_by_key(|r| r.lead_rank());
    v["remote_live"] = json!(remote_lead.map(crate::control::live::ActiveRemote::docket_json));
    v["remote_agents"] = json!(remotes.iter().map(crate::control::live::ActiveRemote::docket_json).collect::<Vec<_>>());
    v["agents"] = st
        .agents
        .iter()
        .map(|a| {
            let mut x = serde_json::to_value(a).unwrap_or_default();
            let here = a.on() && agents::docket_of(core, &a.agent.block).as_deref() == Some(st.id.as_str());
            x["on"] = json!(a.on());
            x["runtime"] = json!(crate::runtime::of(&a.agent.block));
            x["live"] = json!(if here { agents::live(core, &a.agent.block) } else { None });
            x["addr"] = json!(core.mirror.panes.get(&a.agent.block).filter(|_| here).map(|p| crate::messages::addr_of(core, p)));
            if a.on()
                && a.agent.host.starts_with("worker:")
                && let Some(r) = remotes.iter().find(|r| r.host == a.agent.host && (r.block == a.agent.block || a.agent.block.is_empty()))
            {
                x["remote_live"] = r.docket_json();
            }
            x
        })
        .collect();
    v["quick"] = json!(quick);
    v["short_head"] = json!(st.short_head());
    v
}

/// A docket as the lists show it: `view`, with an intent's start, not its
/// body, no Linear description, and only the agents on it now (a docket's
/// own page has them whole).
fn list_view_with(core: &crate::hub::Core, st: &DocketState, remotes: &[crate::control::live::ActiveRemote]) -> Value {
    let mut v = view_with(core, st, remotes);
    if let Some(b) = v["intent"]["body"].as_str()
        && b.chars().count() > 280
    {
        v["intent"]["body"] = json!(format!("{}…", b.chars().take(280).collect::<String>()));
    }
    if v["linear"].is_object() {
        v["linear"]["description"] = Value::Null;
    }
    if let Some(a) = v["agents"].as_array_mut() {
        a.retain(|x| x["on"] == true);
    }
    v
}

#[derive(Deserialize)]
struct StateQ {
    /// The `cursor` of the last answer this app has: only what changed
    /// since (`crate::listing`). Without it, everything.
    #[serde(default)]
    since: Option<String>,
}

async fn state(State(shared): State<Shared>, axum::extract::Query(q): axum::extract::Query<StateQ>) -> std::result::Result<Response, (StatusCode, Json<Value>)> {
    // One refresh at a time: each one's changes are stamped and taken
    // together (`listing` before the hub's lock, never after).
    let listing = shared.lock().listing.clone();
    let mut listing = listing.lock().unwrap_or_else(|e| e.into_inner());
    let core = shared.lock();
    let revs = core.store.revs().map_err(internal)?;
    let remotes = crate::control::live::active_remotes(core.store.conn(), &core.live).map_err(internal)?;
    let mut remotes_by_docket: std::collections::HashMap<&str, Vec<&crate::control::live::ActiveRemote>> = std::collections::HashMap::new();
    for r in &remotes {
        remotes_by_docket.entry(r.docket.as_str()).or_default().push(r);
    }
    // Every client fetches this on every change: a docket's row is made
    // again only when its state moved or it has agents (local or remote) on it.
    listing.dockets(
        &revs,
        |st| st.agents_on().next().is_some() || remotes_by_docket.contains_key(st.id.as_str()),
        |st| {
            let rs: Vec<crate::control::live::ActiveRemote> = remotes_by_docket.get(st.id.as_str()).into_iter().flat_map(|v| v.iter().map(|r| (*r).clone())).collect();
            list_view_with(&core, st, &rs)
        },
    );
    let by_id: std::collections::HashMap<&str, &DocketState> = revs.iter().map(|r| (r.st.id.as_str(), &*r.st)).collect();

    // What needs you: a blocked or failed agent. One that finished its turn
    // shows as finished on its docket's row, not here.
    let mut asks = Vec::new();
    for (block, t) in &core.agents.by_block {
        let Some(l) = agents::live(&core, block) else { continue };
        let what = match l.state.as_str() {
            "blocked" => "blocked",
            "error" => "failed",
            _ => continue,
        };
        let st = by_id.get(t.docket.as_str());
        let mut ask = json!({
            "docket": t.docket,
            "block": block,
            "title": st.map(|s| s.title.clone()),
            "what": what,
            "kind": l.kind,
            "msg": l.msg,
            "since": l.since,
            "app": l.app,
            "stale": l.stale,
        });
        if !l.options.is_empty() {
            ask["options"] = json!(l.options);
        }
        asks.push(ask);
    }
    // Fleet v2 remote bindings that are blocked on a prompt or failed.
    for r in &remotes {
        let what = match r.state.as_str() {
            "blocked" => "blocked",
            "error" => "failed",
            _ => continue,
        };
        let title = by_id.get(r.docket.as_str()).map(|s| s.title.as_str());
        let mut ask = json!({
            "docket": r.docket,
            "block": r.block,
            "title": title,
            "what": what,
            "kind": r.kind,
            "msg": r.msg,
            "since": r.since,
            "app": r.app,
            "stale": r.unreachable,
            "remote": true,
            "host": r.host,
            "worker": r.worker,
            "binding": r.binding.hex(),
            "run": r.run.hex(),
            "alias": r.alias,
            "generation": r.generation,
            "record": r.record,
            "updated_at": r.updated_at,
            "prompt_digest": r.prompt_digest,
            "unreachable": r.unreachable,
            "blocked_by": r.blocked_by,
        });
        if let Some(opts) = r.prompt.as_ref().filter(|p| !p.options.is_empty()).map(|p| &p.options) {
            ask["options"] = json!(opts);
        }
        asks.push(ask);
    }
    asks.sort_by_key(|a| a["what"] != "blocked");

    let mut agents_now: Vec<Value> = core
        .mirror
        .panes
        .values()
        .filter(|p| p.is_agent())
        .filter_map(|p| {
            let mut v = serde_json::to_value(agents::live(&core, &p.block_id)?).ok()?;
            let docket = agents::docket_of(&core, &p.block_id);
            let role = docket.as_deref().and_then(|d| by_id.get(d)).and_then(|s| s.agents_on().find(|a| a.agent.block == p.block_id)?.role.clone());
            v["docket"] = json!(docket);
            v["role"] = json!(role);
            Some(v)
        })
        .collect();
    for r in &remotes {
        let title = by_id.get(r.docket.as_str()).map(|s| s.title.as_str());
        agents_now.push(r.state_agent_json(title));
    }

    drop(remotes_by_docket);
    drop(by_id);
    drop(core);
    let review = crate::review::watch::status(&shared);
    let build = crate::build::watch::status(&shared);
    let core = shared.lock();

    let messages: Vec<Value> = core.store.messages_where("to_addr = 'me' AND status = 'open'", []).map_err(internal)?.iter().map(|m| crate::messages::view(&core, m)).collect();
    let mut attention = crate::team::member::attention(&core);
    attention.extend(crate::evidence::attention(&core, &core.store.states().map_err(internal)?));
    attention.extend(crate::memory::attention(core.store.conn()));
    let parts = [
        ("review", review),
        ("build", build),
        ("messages", json!(messages)),
        ("owner", json!(core.owner)),
        ("flavor", flavor()),
        ("hooks", json!(crate::hooks::any_installed())),
        ("linear", json!(core.linear_ready)),
        ("rex", crate::runtime::link_json(&core.mirror, crate::runtime::Kind::Rex)),
        ("runtimes", crate::runtime::status(&core.mirror)),
        ("asks", json!(asks)),
        ("agents", json!(agents_now)),
        ("attention", json!(attention)),
        ("team", crate::team::member::status(&core)),
    ];
    let fleet = core.fleet.json();
    drop(core);
    // Off the hub's lock: what changed, and the answer's text.
    for (k, v) in &parts {
        listing.part(k, v);
    }
    // In every answer, a delta too: who this hub is.
    listing.always("fleet", &fleet);
    let body = listing.answer(q.since.as_deref());
    drop(listing);
    Ok(([(header::CONTENT_TYPE, "application/json")], body).into_response())
}

/// Who this hub is: `{node, prefix, suffix}` (docs/fleet.md).
/// `wh` reads the prefix to turn a bare `12` into this hub's `S-12`.
async fn fleet(State(shared): State<Shared>) -> ApiResult {
    Ok(Json(shared.lock().fleet.json()))
}

/// Which hub this is: null for the daily one; for a second one (`WH_FLAVOR`,
/// Wheelhouse Dev's `dev`), its name and the build it runs, which its apps
/// show on a DEV badge.
pub fn flavor() -> Value {
    match std::env::var("WH_FLAVOR").ok().map(|f| f.trim().to_string()).filter(|f| !f.is_empty()) {
        Some(name) => json!({ "name": name, "commit": env!("WH_COMMIT"), "branch": env!("WH_BRANCH") }),
        None => Value::Null,
    }
}

async fn status(State(shared): State<Shared>) -> ApiResult {
    let power = crate::power::report();
    let core = shared.lock();
    let dockets = core.store.states().map_err(internal)?;
    let crypto = keys_summary(&core).map_err(internal)?;
    Ok(Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "commit": env!("WH_COMMIT"),
        "flavor": flavor(),
        "pid": std::process::id(),
        "uptime_secs": core.started.elapsed().as_secs(),
        "fleet": core.fleet.json(),
        "rex": crate::runtime::link_json(&core.mirror, crate::runtime::Kind::Rex),
        "runtimes": crate::runtime::status(&core.mirror),
        "agents": core.mirror.panes.values().filter(|p| p.is_agent()).count(),
        "dockets": { "open": dockets.iter().filter(|d| d.is_open()).count(), "all": dockets.len() },
        "hooks": crate::hooks::any_installed(),
        "tailnet": { "owner": core.tailnet_owner, "url": core.tailnet_host.as_ref().map(|h| format!("https://{h}:{}", crate::tailnet::TAILNET_PORT)) },
        "state_dir": crate::paths::tilde(&crate::paths::state_dir().to_string_lossy()),
        "power": power,
        "crypto": crypto,
    })))
}

fn keys_summary(core: &crate::hub::Core) -> Result<Value> {
    let rows = core.store.key_rows()?;
    let added: std::collections::BTreeMap<String, String> = rows.iter().map(|r| (r.keyid.clone(), r.added_at.clone())).collect();
    let mut active_ids = std::collections::BTreeSet::new();
    let mut active: Vec<Value> = Vec::new();
    for k in core.keys.iter() {
        let keyid = k.keyid();
        active_ids.insert(keyid.clone());
        let alg = k.algorithm();
        active.push(json!({
            "name": k.name,
            "keyid": keyid,
            "algorithm": alg.as_str(),
            "algorithm_label": alg.display_name(),
            "legacy": alg.is_legacy(),
            "created_at": added.get(&keyid),
            "rotatable": k.name != crate::hub::CONTROL_KEY,
        }));
    }
    let historical_count = rows.iter().filter(|r| !active_ids.contains(&r.keyid)).count();
    Ok(json!({
        "keys": active,
        "historical_count": historical_count,
        "tls": {
            "provider": "aws-lc-rs",
            "pq_active": crate::crypto::pq_tls_active(),
            "kx_groups": crate::crypto::tls_kx_names(),
        },
    }))
}

async fn keys_status(State(shared): State<Shared>) -> ApiResult {
    let core = shared.lock();
    Ok(Json(keys_summary(&core).map_err(internal)?))
}

#[derive(Deserialize)]
struct KeysRotateReq {
    #[serde(default)]
    all: bool,
    #[serde(default)]
    targets: Vec<String>,
}

async fn keys_rotate(State(shared): State<Shared>, Json(req): Json<KeysRotateReq>) -> ApiResult {
    let mut targets = req.targets;
    if req.all {
        targets.push("all".into());
    }
    if targets.is_empty() {
        return Err(fail(StatusCode::BAD_REQUEST, "Specify --all, owner, hub, or agents to rotate."));
    }
    let mut core = shared.lock();
    let rotated = core.rotate_local_keys(&targets).map_err(|e| fail(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    let summary = keys_summary(&core).map_err(internal)?;
    Ok(Json(json!({
        "rotated": rotated,
        "keys": summary["keys"],
        "historical_count": summary["historical_count"],
    })))
}

#[derive(Deserialize)]
struct DocketQ {
    /// Only the entries after this seq: the app has the rest. Entries never
    /// change once on the record, so it keeps the ones it has and adds
    /// these. A seq past the docket's last gets the whole page.
    #[serde(default)]
    after: Option<i64>,
}

pub(crate) fn show_docket_json(core: &mut crate::hub::Core, id: &str, after: Option<i64>) -> Result<Option<Value>> {
    let Some(st) = core.store.state(id)? else { return Ok(None) };
    let keys: std::collections::BTreeMap<String, String> = core.store.keys()?.into_iter().collect();
    let mut entries = Vec::new();
    let mut read = Vec::new();
    let stored = core.store.entries(id)?;
    for s in &stored {
        let e = s.entry()?;
        read.push(e.clone());
        let keyid = s.keyid();
        entries.push(json!({
            "seq": s.seq,
            "id": s.id,
            "chain": s.chain,
            "kind": e.kind,
            "at": e.at,
            "actor": e.actor,
            "body": e.body,
            "data": e.data,
            "mark": mark(&e),
            "key": keyid.as_ref().and_then(|k| keys.get(k)),
        }));
    }
    let report = core.verify(id)?;
    let queued: Vec<Value> = core.store.queued_prompts(Some(id))?.into_iter().map(|(q, _, _, body, at)| json!({ "id": q, "body": body, "at": at })).collect();
    let decisions: Vec<Value> = crate::decisions::of_stored(&stored).iter().map(crate::decisions::Decision::json).collect();
    let numbered: Vec<(i64, record::Entry)> = entries.iter().filter_map(|v| v["seq"].as_i64()).zip(read.iter().cloned()).collect();
    let verify_view = crate::evidence::view(core, &st, &numbered);
    let head = stored.last().map_or(0, |s| s.seq);
    let after = after.filter(|a| (0..=head).contains(a));
    if let Some(a) = after {
        entries.retain(|v| v["seq"].as_i64().is_some_and(|n| n > a));
    }
    let mut page = json!({ "docket": view(core, &st), "entries": entries, "head": head, "verify": report, "queued": queued, "decisions": decisions, "evidence": verify_view });
    if let Some(a) = after {
        page["after"] = json!(a);
    }
    Ok(Some(page))
}

async fn docket(State(shared): State<Shared>, Path(id): Path<String>, axum::extract::Query(q): axum::extract::Query<DocketQ>) -> ApiResult {
    if shared.lock().build.config.is_none() {
        let s = shared.clone();
        let _ = tokio::task::spawn_blocking(move || crate::build::config(&s)).await;
    }
    let mut core = shared.lock();
    let st = core.store.state(&id).map_err(internal)?.ok_or_else(|| fail(StatusCode::NOT_FOUND, format!("no docket {id}")))?;
    let keys: std::collections::BTreeMap<String, String> = core.store.keys().map_err(internal)?.into_iter().collect();
    let mut entries = Vec::new();
    let mut read = Vec::new();
    let stored = core.store.entries(&id).map_err(internal)?;
    for s in &stored {
        let e = s.entry().map_err(internal)?;
        read.push(e.clone());
        let keyid = s.keyid();
        entries.push(json!({
            "seq": s.seq,
            "id": s.id,
            "chain": s.chain,
            "kind": e.kind,
            "at": e.at,
            "actor": e.actor,
            "body": e.body,
            "data": e.data,
            "mark": mark(&e),
            "key": keyid.as_ref().and_then(|k| keys.get(k)),
        }));
    }
    let report = core.verify(&id).map_err(internal)?;
    let queued: Vec<Value> = core.store.queued_prompts(Some(&id)).map_err(internal)?.into_iter().map(|(q, _, _, body, at)| json!({ "id": q, "body": body, "at": at })).collect();
    let decisions: Vec<Value> = crate::decisions::of_stored(&stored).iter().map(crate::decisions::Decision::json).collect();
    let numbered: Vec<(i64, record::Entry)> = entries.iter().filter_map(|v| v["seq"].as_i64()).zip(read.iter().cloned()).collect();
    let verify_view = crate::evidence::view(&core, &st, &numbered);
    let head = stored.last().map_or(0, |s| s.seq);
    let after = q.after.filter(|a| (0..=head).contains(a));
    if let Some(a) = after {
        entries.retain(|v| v["seq"].as_i64().is_some_and(|n| n > a));
    }
    let mut page = json!({ "docket": view(&core, &st), "entries": entries, "head": head, "verify": report, "queued": queued, "decisions": decisions, "evidence": verify_view });
    let prices = crate::pricing::Prices::load();
    let exec_settings = crate::settings::registry::execution_settings();
    if let Ok(usage) = core.store.docket_usage(&id, &prices, &exec_settings) {
        page["usage"] = json!(usage);
    }
    if let Some(a) = after {
        page["after"] = json!(a);
    }
    // Calls are kept on your own dockets only (never one shared with a team).
    if core.fleet.owns(&id) && st.shared_as.is_none() {
        let calls = crate::calls::view(&numbered, |c| crate::calls::is_listening(&id, c));
        if calls.as_array().is_some_and(|a| !a.is_empty()) || st.protocol == crate::calls::PROTOCOL {
            page["calls"] = calls;
        }
    }
    Ok(Json(page))
}

/// What the docket's agents spawned: persisted finished subagents merged with
/// live local scans and live remote-worker caches (`subagents.v1`).
async fn docket_subagents(State(shared): State<Shared>, Path(id): Path<String>) -> ApiResult {
    let (entries, local_worker, live_panes, live_remote) = {
        let core = shared.lock();
        let st = core.store.state(&id).map_err(internal)?.ok_or_else(|| fail(StatusCode::NOT_FOUND, format!("no docket {id}")))?;
        let entries: Vec<record::Entry> = core
            .store
            .entries(&id)
            .map_err(internal)?
            .iter()
            .filter_map(|s| s.entry().ok())
            .filter(|e| matches!(e.kind.as_str(), "open" | "claim" | "release" | "subagents"))
            .collect();
        let local_worker = crate::subagents::local_worker_label(core.store.conn());
        let mut live_panes = std::collections::HashMap::new();
        for a in st.agents_on() {
            if let Some(live) = agents::live(&core, &a.agent.block) {
                live_panes.insert(a.agent.block.clone(), live.state);
            }
        }
        let live_remote = core.live.subagents_for_docket(&id);
        (entries, local_worker, live_panes, live_remote)
    };
    let v = tokio::task::spawn_blocking(move || {
        let persisted = crate::subagents::persisted_from_entries(&entries);
        let claims = crate::subagents::claims(&entries);
        let live_local = crate::subagents::of_with(&claims, local_worker.as_deref(), &live_panes);
        crate::subagents::merge(persisted, live_local, &live_remote)
    })
    .await
    .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?;
    Ok(Json(v))
}

#[derive(Deserialize)]
struct NewDocket {
    title: String,
}

async fn new_docket(State(shared): State<Shared>, Json(req): Json<NewDocket>) -> ApiResult {
    let title = req.title.trim();
    if title.is_empty() {
        return Err(fail(StatusCode::BAD_REQUEST, "a docket needs a title"));
    }
    let mut core = shared.lock();
    let id = core.open(&Who::Owner, title, json!({ "protocol": "none", "title_source": "person" })).map_err(internal)?;
    Ok(Json(json!({ "docket": id })))
}

#[derive(Deserialize)]
struct Note {
    body: String,
    /// The pane `wh note` ran in, if any: an agent's pane makes it the agent's.
    #[serde(default)]
    block: Option<String>,
}

/// Resolve who is calling a message, note, or compose route.
///
/// When the peer middleware classified the caller as an agent (`agent` is
/// `Some`), its sender is strictly its classified pane (never `me` /
/// `Who::Owner`). If that pane is not a live agent pane in the mirror, the
/// request is refused with 403 `AGENT_NEEDS_PANE`.
fn resolved_caller_with(
    core: &crate::hub::Core,
    block: Option<&str>,
    agent: Option<&crate::peer::AgentCaller>,
    needs_pane: &str,
) -> std::result::Result<crate::messages::Caller, (StatusCode, Json<Value>)> {
    let Some(a) = agent else {
        return Ok(crate::messages::caller(core, block));
    };
    let c = crate::messages::caller(core, Some(a.block.as_str()));
    if matches!(c.who, Who::Agent { .. }) { Ok(c) } else { Err((StatusCode::FORBIDDEN, Json(json!({ "error": needs_pane, "code": "forbidden" })))) }
}

fn resolved_caller(
    core: &crate::hub::Core,
    block: Option<&str>,
    agent: Option<&crate::peer::AgentCaller>,
) -> std::result::Result<crate::messages::Caller, (StatusCode, Json<Value>)> {
    resolved_caller_with(core, block, agent, crate::peer::AGENT_NEEDS_PANE)
}

async fn note(State(shared): State<Shared>, Path(id): Path<String>, agent: Option<axum::Extension<crate::peer::AgentCaller>>, Json(req): Json<Note>) -> ApiResult {
    let body = req.body.trim();
    if body.is_empty() {
        return Err(fail(StatusCode::BAD_REQUEST, "an empty note"));
    }
    let agent = agent.as_deref();
    let mut core = shared.lock();
    let from = resolved_caller(&core, req.block.as_deref(), agent)?;
    if core.store.state(&id).map_err(internal)?.is_none() {
        return Err(fail(StatusCode::NOT_FOUND, format!("no docket {id}")));
    }
    let s = core.append(&id, "note", &from.who, Some(body.to_string()), Value::Null).map_err(internal)?;
    Ok(Json(json!({ "seq": s.seq, "id": s.id })))
}

#[derive(Deserialize)]
struct Set {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    status: Option<String>,
    /// Close it with nothing witnessed or checkable behind it: on your
    /// word, with why.
    #[serde(default)]
    anyway: bool,
    #[serde(default)]
    reason: Option<String>,
}

async fn set(State(shared): State<Shared>, Path(id): Path<String>, Json(req): Json<Set>) -> ApiResult {
    let mut data = json!({});
    if let Some(t) = req.title.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        data["title"] = json!(t);
        data["title_source"] = json!("person");
    }
    if let Some(s) = req.status.as_deref() {
        if !matches!(s, "todo" | "in_progress" | "done" | "dropped") {
            return Err(fail(StatusCode::BAD_REQUEST, format!("status is todo, in_progress, done or dropped, not {s}")));
        }
        data["status"] = json!(s);
    }
    if data.as_object().is_some_and(|o| o.is_empty()) {
        return Err(fail(StatusCode::BAD_REQUEST, "nothing to set"));
    }
    let mut core = shared.lock();
    let st = core.store.state(&id).map_err(internal)?.ok_or_else(|| fail(StatusCode::NOT_FOUND, format!("no docket {id}")))?;
    // The rule for done: a docket with acceptance items isn't closed on what
    // was said. It needs something witnessed or checkable, or your word.
    if req.status.as_deref() == Some("done") && st.status != "done" && crate::evidence::needs(&st) {
        let entries: Vec<(i64, record::Entry)> = core.store.entries(&id).map_err(internal)?.iter().filter_map(|s| Some((s.seq, s.entry().ok()?))).collect();
        if !crate::evidence::of(&st, &entries).iter().any(|e| matches!(e["how"].as_str(), Some("witnessed" | "checkable"))) {
            if !req.anyway {
                return Err(fail(
                    StatusCode::CONFLICT,
                    format!(
                        "{id} has acceptance items, and nothing witnessed or checkable says they're met yet: no passing checks, no merged PR. Run its checks, or close it on your word, with a reason."
                    ),
                ));
            }
            data["on"] = json!("word");
            data["reason"] = json!(req.reason.as_deref().map(str::trim).filter(|r| !r.is_empty()).unwrap_or("closed on your word"));
        }
    }
    let s = core.append(&id, "set", &Who::Owner, req.reason.clone().filter(|_| data["on"] == "word"), data).map_err(internal)?;
    Ok(Json(json!({ "seq": s.seq })))
}

#[derive(Deserialize)]
struct Hold {
    #[serde(default)]
    reason: Option<String>,
    /// Resume it.
    #[serde(default)]
    off: bool,
}

/// Hold a docket (its protocol takes no steps), or resume it.
async fn hold(State(shared): State<Shared>, Path(id): Path<String>, Json(req): Json<Hold>) -> ApiResult {
    let mut core = shared.lock();
    let st = core.store.state(&id).map_err(internal)?.ok_or_else(|| fail(StatusCode::NOT_FOUND, format!("no docket {id}")))?;
    let data = if req.off {
        if st.hold.is_none() {
            return Err(fail(StatusCode::CONFLICT, format!("{id} isn't on hold")));
        }
        json!({ "hold": null })
    } else {
        json!({ "hold": req.reason.as_deref().map(str::trim).filter(|r| !r.is_empty()).unwrap_or("held") })
    };
    let s = core.append(&id, "set", &Who::Owner, None, data).map_err(internal)?;
    core.build.check_now.notify_one();
    Ok(Json(json!({ "seq": s.seq })))
}

fn require_owner_docket_route(
    shared: &Shared,
    headers: &HeaderMap,
    agent: Option<&crate::peer::AgentCaller>,
    owner_tok: Option<&crate::control::auth::OwnerToken>,
) -> std::result::Result<(), (StatusCode, Json<Value>)> {
    if agent.is_some() {
        return Err(fail(StatusCode::FORBIDDEN, "docket budget routes are owner-only"));
    }
    if headers.get(header::AUTHORIZATION).is_some() {
        let ok = crate::control::auth::parse_bearer(headers)
            .is_some_and(|tok| tok.starts_with(crate::control::auth::OWNER_TOKEN_PREFIX) && (owner_tok.is_some() || crate::control::auth::verify(shared, tok).is_some()));
        if !ok {
            return Err(fail(StatusCode::FORBIDDEN, "docket budget routes are owner-only"));
        }
    }
    Ok(())
}

/// `GET /api/v1/dockets/{id}/usage`: per-docket token, cost, sandbox activity,
/// and budget guardrail state.
async fn docket_usage_route(
    State(shared): State<Shared>,
    Path(id): Path<String>,
    agent: Option<axum::Extension<crate::peer::AgentCaller>>,
    owner_tok: Option<axum::Extension<crate::control::auth::OwnerToken>>,
    headers: HeaderMap,
) -> ApiResult {
    require_owner_docket_route(&shared, &headers, agent.as_deref(), owner_tok.as_deref())?;
    let id = id.trim().to_ascii_uppercase();
    let prices = crate::pricing::Prices::load();
    let exec_settings = crate::settings::registry::execution_settings();
    let core = shared.lock();
    let Some(_) = core.store.state(&id).map_err(internal)? else {
        return Err(fail(StatusCode::NOT_FOUND, format!("no docket {id}")));
    };
    let now = core.clock.wall();
    let usage = crate::store::docket_usage_on(core.store.conn(), &id, &prices, &exec_settings, &now).map_err(internal)?;
    Ok(Json(json!(usage)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BudgetOverrideReq {
    #[serde(default)]
    cap_usd: Option<f64>,
    #[serde(default)]
    unlimited: bool,
}

/// `POST /api/v1/dockets/{id}/budget-override`: owner-only override for a
/// docket's hard cost cap (`cap_usd` or `unlimited`), automatically lifting a
/// `budget_exceeded` docket hold when the override brings the docket under cap.
async fn docket_budget_override_route(
    State(shared): State<Shared>,
    Path(id): Path<String>,
    agent: Option<axum::Extension<crate::peer::AgentCaller>>,
    owner_tok: Option<axum::Extension<crate::control::auth::OwnerToken>>,
    headers: HeaderMap,
    Json(req): Json<BudgetOverrideReq>,
) -> ApiResult {
    require_owner_docket_route(&shared, &headers, agent.as_deref(), owner_tok.as_deref())?;
    if let Some(cap) = req.cap_usd
        && (!cap.is_finite() || cap <= 0.0 || cap > 100_000.0)
    {
        return Err(fail(StatusCode::BAD_REQUEST, "cap_usd must be a positive finite number up to 100000"));
    }
    let id = id.trim().to_ascii_uppercase();
    let prices = crate::pricing::Prices::load();
    let exec_settings = crate::settings::registry::execution_settings();
    let mut core = shared.lock();
    let Some(st) = core.store.state(&id).map_err(internal)? else {
        return Err(fail(StatusCode::NOT_FOUND, format!("no docket {id}")));
    };
    let now = core.clock.wall();
    core.store.set_docket_budget_override(&id, req.cap_usd, req.unlimited, &now).map_err(internal)?;
    let usage = crate::store::docket_usage_on(core.store.conn(), &id, &prices, &exec_settings, &now).map_err(internal)?;
    if req.unlimited {
        let _ = core.store.conn().execute("DELETE FROM meta WHERE k = ?1", [format!("budget.warned.{id}")]);
    }
    if !usage.budget.cap_exceeded && st.hold.as_deref().is_some_and(|h| h.starts_with("budget_exceeded")) {
        core.append(&id, "set", &Who::Owner, None, json!({ "hold": null })).map_err(internal)?;
        core.build.check_now.notify_one();
        core.review.check_now.notify_one();
        core.runs.wake();
    }
    Ok(Json(json!(usage)))
}

#[derive(Deserialize)]
struct Standing {
    /// The decision's key, as the docket's decisions name it.
    key: String,
}

/// Make a docket's decision standing for its repo: it joins the repo's
/// notes, which every later brief there includes, reviewers' too.
async fn standing(State(shared): State<Shared>, Path(id): Path<String>, Json(req): Json<Standing>) -> ApiResult {
    tokio::task::spawn_blocking(move || make_standing(&shared, &id, &req.key)).await.map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?
}

/// The message a question on the record was asked by, as this hub knows
/// it, when it's to or from you. On a shared docket each hub numbers its
/// own copy, so it's found by the question's entry; on this hub's own, by
/// its number.
fn question_message(core: &crate::hub::Core, docket: &str, q: &crate::decisions::Decision) -> anyhow::Result<Option<crate::store::Message>> {
    let mine = |m: &crate::store::Message| m.to_addr == crate::messages::ME || m.from_addr == crate::messages::ME;
    if !core.fleet.owns(docket) {
        let Some(e) = &q.entry else { return Ok(None) };
        return Ok(core.store.messages_where("entry = ?1 AND docket = ?2", rusqlite::params![e, docket])?.into_iter().find(mine));
    }
    let Some(n) = q.message else { return Ok(None) };
    Ok(core.store.message(n)?.filter(|m| mine(m) && m.docket.as_deref() == Some(docket)))
}

/// Make a decision on a docket standing for its repo: its rule goes in the
/// repo's notes (replacing one for the same question), so every later
/// brief there carries it.
fn make_standing(shared: &Shared, id: &str, key: &str) -> ApiResult {
    make_standing_with_hook(shared, id, key, None)
}

fn make_standing_with_hook(shared: &Shared, id: &str, key: &str, before_apply: Option<&dyn Fn(usize)>) -> ApiResult {
    let (id, req) = (id.to_string(), Standing { key: key.to_string() });
    let (d, repo) = {
        let core = shared.lock();
        let st = core.store.state(&id).map_err(internal)?.ok_or_else(|| fail(StatusCode::NOT_FOUND, format!("no docket {id}")))?;
        let d = crate::decisions::of_stored(&core.store.entries(&id).map_err(internal)?)
            .into_iter()
            .find(|d| d.key == req.key)
            .ok_or_else(|| fail(StatusCode::NOT_FOUND, format!("{id} has no decision {}", req.key)))?;
        if let Some(r) = &d.standing {
            return Err(fail(StatusCode::CONFLICT, format!("it stands for {r} already")));
        }
        let repo = crate::build::get(&core, &id)
            .ok()
            .flatten()
            .map(|t| t.repo)
            .or_else(|| st.review.as_ref().and_then(|r| r.key.split('#').next().map(str::to_string)))
            .or_else(|| st.home_cwd().and_then(|c| core.build.repo_of(&crate::paths::expand(c))).map(|(r, _)| r));
        (d, repo)
    };
    let repo = repo.ok_or_else(|| fail(StatusCode::CONFLICT, format!("{id} isn't in a repo Wheelhouse knows, so there's no repo to make it standing for")))?;
    if d.answer.is_none() {
        return Err(fail(StatusCode::CONFLICT, "it has no answer yet"));
    }
    let rule = crate::decisions::rule(&d, &id);
    for attempt in 0..2 {
        let view = settings_now(shared);
        let mut patch = json!({});
        let mut expect = serde_json::Map::new();
        for part in ["build", "review"] {
            let Some(r) = view[part]["config"]["repos"].get(&repo) else { continue };
            let orig_notes = r["notes"].as_str().unwrap_or("");
            if let Some(notes) = crate::decisions::with_rule(orig_notes, &rule) {
                patch[part] = json!({ "repos": { &repo: { "notes": notes } } });
                expect.insert(format!("{part}.repos.{repo}.notes"), json!(orig_notes));
            }
        }
        if patch.as_object().is_some_and(|o| o.is_empty()) {
            return Err(fail(StatusCode::CONFLICT, format!("{repo} has no notes in Build's or Review's config, or the decision's there already")));
        }
        patch["expect"] = Value::Object(expect);
        if let Some(hook) = before_apply {
            hook(attempt);
        }
        match crate::settings::apply_change(shared, &patch) {
            Ok(_) => break,
            Err(crate::settings::SettingsError::Conflict { .. }) if attempt == 0 => continue,
            Err(e) => return Err(settings_err(e)),
        }
    }
    let mut core = shared.lock();
    let s = core.append(&id, "standing", &Who::Owner, Some(rule.clone()), json!({ "repo": repo, "key": d.key, "question": d.question, "answer": d.answer })).map_err(internal)?;
    Ok(Json(json!({ "seq": s.seq, "repo": repo, "rule": rule })))
}

struct RemoteLineageTarget {
    lineage: String,
    repo: String,
    worker_id: crate::execution::ids::WorkerId,
    worker_label: String,
    active_attempt: Option<crate::execution::ids::AttemptRef>,
    fallback_head: Option<String>,
}

/// Run a docket's witnessed checks now; the entries say how they went.
/// When the docket has a live remote Build lineage on another worker, dispatches
/// `Command::RunChecks` to that worker instead of failing on Studio's local disk.
async fn run_checks(State(shared): State<Shared>, Path(id): Path<String>) -> ApiResult {
    let remote_lineage: Option<RemoteLineageTarget> = {
        let core = shared.lock();
        let c = core.store.conn();
        let embedded = crate::control::store::embedded_worker(c).ok().flatten();
        let row = c
            .query_row(
                "SELECT lineage, repo, worker_id, checkpoint, last_writer_run, last_writer_n
                 FROM exec_lineages
                 WHERE docket = ?1 AND state = 'live' AND worker_id IS NOT NULL
                 ORDER BY updated_at DESC LIMIT 1",
                [&id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<u32>>(5)?,
                    ))
                },
            )
            .ok();
        row.and_then(|(lineage, repo, wid_hex, checkpoint, last_run, last_n)| {
            let wid = crate::execution::ids::WorkerId::parse(&wid_hex).ok()?;
            if embedded == Some(wid) {
                return None;
            }
            let label: String = c.query_row("SELECT label FROM exec_workers WHERE worker_id = ?1", [&wid_hex], |r| r.get(0)).unwrap_or_else(|_| wid.short());
            let active_attempt = c
                .query_row(
                    "SELECT a.run_id, a.n FROM exec_attempts a JOIN exec_runs r ON r.run_id = a.run_id
                     WHERE r.docket = ?1 AND r.current_n = a.n AND a.worker_id = ?2 AND a.phase <> 'ended'
                     ORDER BY a.created_at DESC LIMIT 1",
                    rusqlite::params![&id, &wid_hex],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?)),
                )
                .ok()
                .and_then(|(rh, n)| Some(crate::execution::ids::AttemptRef { run: crate::execution::ids::RunId::parse(&rh).ok()?, n }))
                .or_else(|| Some(crate::execution::ids::AttemptRef { run: crate::execution::ids::RunId::parse(last_run.as_deref()?).ok()?, n: last_n? }));
            let fallback_head: Option<String> = crate::build::get(&core, &id)
                .ok()
                .flatten()
                .and_then(|t| t.built_head.or(t.checked_head).or(t.pushed_head))
                .or_else(|| checkpoint.as_deref().and_then(|cp| c.query_row("SELECT tip FROM exec_checkpoints WHERE digest = ?1", [cp], |r| r.get::<_, String>(0)).ok()))
                .or_else(|| {
                    active_attempt.and_then(|a| {
                        crate::control::store::run(c, a.run).ok().flatten().and_then(|r| {
                            r.spec().ok().and_then(|s| match s.workspace {
                                crate::execution::spec::WorkspaceSpec::Git { head, .. } => Some(head.as_str().to_string()),
                                _ => None,
                            })
                        })
                    })
                });
            Some(RemoteLineageTarget { lineage, repo, worker_id: wid, worker_label: label, active_attempt, fallback_head })
        })
    };

    if let Some(RemoteLineageTarget { lineage, repo, worker_id, worker_label, active_attempt, fallback_head }) = remote_lineage {
        let cfg = crate::build::config(&shared).map_err(bad)?;
        let specs = cfg.repos.get(&repo).map(|r| r.checks.clone()).unwrap_or_default();
        if specs.is_empty() {
            return Err(fail(StatusCode::CONFLICT, format!("{repo} has no checks yet: add them in Settings, under Repos, or in build.lua")));
        }
        // Prefer the live HEAD straight off the remote worker's worktree when reachable.
        let live_head = if let Some(attempt) = active_attempt {
            let ask = crate::execution::wire::DiffAsk { stat: true, ..Default::default() };
            crate::control::rpc::call(
                &shared,
                worker_id,
                crate::execution::wire::RpcRequest::GitDiff { attempt, docket: id.clone(), live: Some(true), base: None, ask },
                crate::control::rpc::DEFAULT_TIMEOUT,
            )
            .await
            .ok()
            .and_then(|v| v["head"].as_str().map(str::to_string))
        } else {
            None
        };
        let head_str = live_head.or(fallback_head).ok_or_else(|| fail(StatusCode::CONFLICT, format!("Wheelhouse can't determine {id}'s current commit on {worker_label}.")))?;
        let head_oid = crate::execution::ids::GitOid::parse(&head_str).map_err(|e| fail(StatusCode::CONFLICT, format!("invalid commit {head_str}: {e}")))?;
        let names: Vec<String> = specs.iter().map(|s| s.name.clone()).collect();
        let req = {
            let mut core = shared.lock();
            let at = crate::time::now_ms();
            let res =
                core.store.write(|tx| crate::control::checks::request(tx.conn(), &lineage, &head_oid, &specs, &at)).map_err(|e| fail(StatusCode::CONFLICT, format!("{e:#}")))?;
            if let crate::control::checks::Requested::Queued { worker, .. } = &res {
                core.runs.outbox.notify_waiters();
                core.workers.poke(&crate::control::store::worker_principal(*worker));
            }
            res
        };
        match req {
            crate::control::checks::Requested::Queued { generation, cmd_seq, command, .. } => {
                return Ok(Json(json!({
                    "remote": true,
                    "worker": worker_label,
                    "lineage": lineage,
                    "generation": generation,
                    "head": head_oid,
                    "command": command,
                    "cmd_seq": cmd_seq,
                    "checks": names,
                })));
            }
            crate::control::checks::Requested::UnsupportedFeature { feature, .. } => {
                return Err(fail(StatusCode::CONFLICT, format!("{worker_label} doesn't support {feature} yet: update Wheelhouse on {worker_label}.")));
            }
            crate::control::checks::Requested::Embedded { .. } => {}
        }
    }

    let t = crate::checks::target(&shared, &id).map_err(bad)?;
    if t.specs.is_empty() {
        return Err(fail(StatusCode::CONFLICT, format!("{} has no checks yet: add them in Settings, under Repos, or in build.lua", t.repo)));
    }
    if crate::checks::running(&id) {
        return Err(fail(StatusCode::CONFLICT, format!("{id}'s checks are already running")));
    }
    let names: Vec<String> = t.specs.iter().map(|s| s.name.clone()).collect();
    let run = crate::checks::spawn(&shared, &id, t, "asked");
    Ok(Json(json!({ "run": run, "checks": names })))
}

/// Show the docket's pane in Rex.app, or
/// focus its active Fleet v2 remote binding on the worker's Rex.
async fn open_in_rex(State(shared): State<Shared>, Path(id): Path<String>, axum::extract::Query(q): axum::extract::Query<PaneQuery>) -> ApiResult {
    let remote = crate::control::bindings::remote_on(&shared.lock(), &id, q.block.as_deref()).map_err(|e| fail(StatusCode::CONFLICT, e))?;
    if let Some(b) = remote {
        return crate::control::bindings::focus(&shared, b.binding_id).await.map(Json).map_err(api_err);
    }
    let (session, block, window) = {
        let core = shared.lock();
        let (_, b) = pane_of(&core, &id, q.block.as_deref())?;
        if !core.mirror.connected_for(&b) {
            return Err(fail(StatusCode::CONFLICT, format!("Wheelhouse can't see {} right now, so it can't open the pane", crate::runtime::of(&b).title())));
        }
        let p = core.mirror.panes.get(&b).ok_or_else(|| fail(StatusCode::CONFLICT, "the pane closed"))?;
        (p.session_id.clone(), p.block_id.clone(), p.window_id.clone())
    };
    crate::runtime::for_id(&block).focus(&session, &block, window.as_deref()).await.map_err(|e| fail(StatusCode::CONFLICT, format!("{e:#}")))?;
    Ok(Json(json!({ "ok": true })))
}

/// A pane of the docket's, open now: `want` when it's the docket's, or its
/// lead. `(session, block)`.
fn pane_of(core: &crate::hub::Core, id: &str, want: Option<&str>) -> std::result::Result<(String, String), (StatusCode, Json<Value>)> {
    let st = core.store.state(id).map_err(internal)?.ok_or_else(|| fail(StatusCode::NOT_FOUND, format!("no docket {id}")))?;
    let b = agents::pane_on(core, &st, want).map_err(|e| fail(StatusCode::CONFLICT, e))?;
    core.mirror.panes.get(&b).map(|p| (p.session_id.clone(), p.block_id.clone())).ok_or_else(|| fail(StatusCode::CONFLICT, format!("{id}'s pane isn't open")))
}

#[derive(Deserialize)]
struct ScreenQuery {
    block: Option<String>,
    lines: Option<usize>,
    #[serde(default)]
    format: Option<String>,
}

const DEFAULT_SCREEN_LINES: usize = 400;
const MIN_SCREEN_LINES: usize = 40;
const MAX_SCREEN_LINES: usize = 2000;

fn clamp_screen_lines(lines: Option<usize>) -> usize {
    lines.unwrap_or(DEFAULT_SCREEN_LINES).clamp(MIN_SCREEN_LINES, MAX_SCREEN_LINES)
}

/// The pane's screen and recent scrollback, as text (or ANSI VT when `format=vt`),
/// for a phone or any screen that isn't next to the pane's runtime.
async fn screen(State(shared): State<Shared>, Path(id): Path<String>, axum::extract::Query(q): axum::extract::Query<ScreenQuery>) -> ApiResult {
    let lines = clamp_screen_lines(q.lines);
    let format = match q.format.as_deref() {
        None | Some("text") => None,
        Some("vt") => Some("vt"),
        Some(other) => return Err(fail(StatusCode::BAD_REQUEST, format!("unknown screen format {other:?}"))),
    };
    screen_of_lines(&shared, &id, q.block.as_deref(), lines, format).await
}

/// A docket's pane's screen now: falls back to the active Fleet v2 remote binding via RPC.
async fn screen_of_lines(shared: &Shared, id: &str, want: Option<&str>, lines: usize, format: Option<&str>) -> ApiResult {
    let remote = crate::control::bindings::remote_on(&shared.lock(), id, want).map_err(|e| fail(StatusCode::CONFLICT, e))?;
    if let Some(b) = remote {
        return crate::control::bindings::screen_with_format(shared, b.binding_id, lines, format).await.map(Json).map_err(api_err);
    }
    let (session, block, live) = {
        let core = shared.lock();
        let (s, b) = pane_of(&core, id, want)?;
        if !core.mirror.connected_for(&b) {
            return Err(fail(StatusCode::CONFLICT, format!("Wheelhouse can't see {} right now, so it can't read the pane's screen", crate::runtime::of(&b).title())));
        }
        let live = agents::live(&core, &b);
        (s, b, live)
    };
    let text = if format == Some("vt") {
        let raw = crate::runtime::for_id(&block).capture_vt(&session, &block, lines).await.map_err(|e| fail(StatusCode::CONFLICT, format!("{e:#}")))?;
        crate::runtime::screen_vt(&raw)
    } else {
        crate::runtime::for_id(&block).capture(&session, &block, lines).await.map_err(|e| fail(StatusCode::CONFLICT, format!("{e:#}")))?
    };
    let mut out = json!({ "text": text, "format": format.unwrap_or("text"), "live": live, "at": crate::time::now_ms(), "lines": lines });
    if crate::runtime::rex::host_of(&block).is_none()
        && let Some(rex) = crate::worker::rex::active_adapter()
        && let Ok(Some((cols, rows))) = rex.terminal_size(&session, &block).await
    {
        out["cols"] = json!(cols);
        out["rows"] = json!(rows);
    }
    Ok(Json(out))
}

#[derive(Deserialize)]
struct KeysReq {
    #[serde(default)]
    keys: Vec<String>,
    #[serde(default)]
    block: Option<String>,
}

const MAX_KEYS_PER_CALL: usize = 8;

/// All terminal keys permitted by [`validate_terminal_keys`]. Kept as a shared
/// slice so `worker::rex::key_event` parity is enforced by unit tests.
pub(crate) const ALLOWED_TERMINAL_KEYS: &[&str] = &[
    "enter", "escape", "tab", "shift+tab", "backspace", "space", "up", "down", "left", "right", "ctrl+c", "ctrl+d", "ctrl+e", "ctrl+l", "ctrl+o", "ctrl+r", "ctrl+u", "ctrl+w",
    "ctrl+z", "alt+m", "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "y", "n",
];

/// Validate and normalize terminal keys sent from the web terminal.
/// Only explicit control, navigation, and single prompt choice keys are permitted.
pub(crate) fn validate_terminal_keys(keys: &[String]) -> std::result::Result<Vec<String>, String> {
    if keys.is_empty() {
        return Err("no keys to send".into());
    }
    if keys.len() > MAX_KEYS_PER_CALL {
        return Err(format!("too many keys at once (at most {MAX_KEYS_PER_CALL})"));
    }
    let mut out = Vec::with_capacity(keys.len());
    for raw in keys {
        if raw.chars().any(char::is_control) {
            return Err(format!("key {raw:?} isn't allowed from the web terminal"));
        }
        let k = raw.trim().to_ascii_lowercase();
        if !ALLOWED_TERMINAL_KEYS.contains(&k.as_str()) {
            return Err(format!("key {raw:?} isn't allowed from the web terminal"));
        }
        out.push(k);
    }
    Ok(out)
}

/// Press interactive terminal keys (Esc, Ctrl+C, arrows, Tab, prompt digits) in
/// a docket's local or remote (`terminal.v1`) pane, serialized with typing so
/// keystrokes never race a paste.
async fn send_keys(State(shared): State<Shared>, Path(id): Path<String>, agent: Option<axum::Extension<crate::peer::AgentCaller>>, Json(req): Json<KeysReq>) -> ApiResult {
    if agent.is_some() {
        return Err((StatusCode::FORBIDDEN, Json(json!({ "error": "An agent can't send keys as you; use wh msg to message another agent", "code": "forbidden" }))));
    }
    let valid = validate_terminal_keys(&req.keys).map_err(|e| fail(StatusCode::BAD_REQUEST, e))?;
    let remote = crate::control::bindings::remote_on(&shared.lock(), &id, req.block.as_deref()).map_err(|e| fail(StatusCode::CONFLICT, e))?;
    if let Some(b) = remote {
        return crate::control::bindings::send_keys(&shared, b.binding_id, valid).await.map(Json).map_err(api_err);
    }
    let (session, block) = {
        let core = shared.lock();
        let (s, b) = pane_of(&core, &id, req.block.as_deref())?;
        if !core.mirror.connected_for(&b) {
            return Err(fail(StatusCode::CONFLICT, format!("Wheelhouse can't see {} right now, so it won't send keys to the pane", crate::runtime::of(&b).title())));
        }
        (s, b)
    };
    let _typing = crate::runtime::Typing::wait(&block).await.map_err(|e| fail(StatusCode::CONFLICT, format!("{e:#}")))?;
    let refs: Vec<&str> = valid.iter().map(String::as_str).collect();
    crate::runtime::for_id(&block).keys(&session, &block, &refs).await.map_err(|e| fail(StatusCode::CONFLICT, format!("{e:#}")))?;
    let core = shared.lock();
    core.live_changed();
    Ok(Json(json!({ "ok": true, "keys": valid, "at": crate::time::now_ms() })))
}

#[derive(Deserialize)]
struct TerminalInputReq {
    data: String,
    #[serde(default)]
    block: Option<String>,
}

pub(crate) const MAX_TERMINAL_INPUT: usize = 4096;

/// Translate a single VT input chunk for CLI / stand-in Rex fallback when the
/// live `rex-rs` API socket isn't in use.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FallbackInput<'a> {
    Key(&'static str),
    Paste(&'a str),
}

pub(crate) fn translate_vt_input(data: &str) -> Option<FallbackInput<'_>> {
    match data {
        "" => None,
        "\r" | "\n" => Some(FallbackInput::Key("enter")),
        "\x1b" => Some(FallbackInput::Key("escape")),
        "\t" => Some(FallbackInput::Key("tab")),
        "\x1b[Z" => Some(FallbackInput::Key("shift+tab")),
        "\x7f" | "\x08" => Some(FallbackInput::Key("backspace")),
        " " => Some(FallbackInput::Key("space")),
        "\x1b[A" | "\x1bOA" => Some(FallbackInput::Key("up")),
        "\x1b[B" | "\x1bOB" => Some(FallbackInput::Key("down")),
        "\x1b[C" | "\x1bOC" => Some(FallbackInput::Key("right")),
        "\x1b[D" | "\x1bOD" => Some(FallbackInput::Key("left")),
        "\x03" => Some(FallbackInput::Key("ctrl+c")),
        "\x04" => Some(FallbackInput::Key("ctrl+d")),
        "\x05" => Some(FallbackInput::Key("ctrl+e")),
        "\x0c" => Some(FallbackInput::Key("ctrl+l")),
        "\x0f" => Some(FallbackInput::Key("ctrl+o")),
        "\x12" => Some(FallbackInput::Key("ctrl+r")),
        "\x15" => Some(FallbackInput::Key("ctrl+u")),
        "\x17" => Some(FallbackInput::Key("ctrl+w")),
        "\x1a" => Some(FallbackInput::Key("ctrl+z")),
        "\x1bm" => Some(FallbackInput::Key("alt+m")),
        other => {
            // Strip bracketed paste wrappers if the browser terminal sent them.
            let stripped = other.strip_prefix("\x1b[200~").and_then(|s| s.strip_suffix("\x1b[201~")).unwrap_or(other);
            if stripped.is_empty() { None } else { Some(FallbackInput::Paste(stripped)) }
        }
    }
}

/// Write raw terminal input from `ghostty-web` straight into the pane's PTY.
/// Uses `rex-rs` `Terminal::write` directly when Rex's API is connected, and
/// falls back cleanly to `rex send-key` / `paste` on CLI / stand-in backends.
async fn terminal_input(
    State(shared): State<Shared>,
    Path(id): Path<String>,
    agent: Option<axum::Extension<crate::peer::AgentCaller>>,
    Json(req): Json<TerminalInputReq>,
) -> ApiResult {
    if agent.is_some() {
        return Err((StatusCode::FORBIDDEN, Json(json!({ "error": "An agent can't write to a terminal as you", "code": "forbidden" }))));
    }
    if req.data.is_empty() {
        return Err(fail(StatusCode::BAD_REQUEST, "empty terminal input"));
    }
    if req.data.len() > MAX_TERMINAL_INPUT {
        return Err(fail(StatusCode::BAD_REQUEST, "terminal input chunk is too large"));
    }
    let remote = crate::control::bindings::remote_on(&shared.lock(), &id, req.block.as_deref()).map_err(|e| fail(StatusCode::CONFLICT, e))?;
    if let Some(b) = remote {
        return crate::control::bindings::terminal_write(&shared, b.binding_id, &req.data).await.map(Json).map_err(api_err);
    }
    let (session, block) = {
        let core = shared.lock();
        let (s, b) = pane_of(&core, &id, req.block.as_deref())?;
        if !core.mirror.connected_for(&b) {
            return Err(fail(StatusCode::CONFLICT, format!("Wheelhouse can't see {} right now", crate::runtime::of(&b).title())));
        }
        (s, b)
    };

    // Fast path: live Rex API (`com.superlogical.terminal.write`).
    if crate::runtime::rex::host_of(&block).is_none()
        && let Some(rex) = crate::worker::rex::active_adapter()
    {
        match rex.terminal_write(&session, &block, &req.data).await {
            Ok(Some(_)) => return Ok(Json(json!({ "ok": true }))),
            Ok(None) => {}
            Err(e) => return Err(fail(StatusCode::CONFLICT, format!("writing to Rex pane: {e:#}"))),
        }
    }

    // Fallback path: CLI / stand-in Rex.
    let Some(action) = translate_vt_input(&req.data) else {
        return Ok(Json(json!({ "ok": true })));
    };
    let rt = crate::runtime::for_id(&block);
    match action {
        FallbackInput::Key(k) => {
            rt.keys(&session, &block, &[k]).await.map_err(|e| fail(StatusCode::CONFLICT, format!("{e:#}")))?;
        }
        FallbackInput::Paste(text) => {
            rt.paste(&session, &block, text).await.map_err(|e| fail(StatusCode::CONFLICT, format!("{e:#}")))?;
        }
    }
    Ok(Json(json!({ "ok": true })))
}

/// Live VT byte stream (SSE) for `ghostty-web`.
/// Streams `rex.data.terminal.v1` (`TerminalStream`) directly when Rex's API
/// is connected (initial snapshot + sub-10ms live chunks + resize + theme),
/// and falls back cleanly to VT snapshot diffs for CLI / stand-in / remote panes.
async fn terminal_stream(
    State(shared): State<Shared>,
    Path(id): Path<String>,
    agent: Option<axum::Extension<crate::peer::AgentCaller>>,
    axum::extract::Query(q): axum::extract::Query<PaneQuery>,
) -> std::result::Result<Response, (StatusCode, Json<Value>)> {
    if agent.is_some() {
        return Err((StatusCode::FORBIDDEN, Json(json!({ "error": "An agent can't stream another terminal", "code": "forbidden" }))));
    }

    let remote = crate::control::bindings::remote_on(&shared.lock(), &id, q.block.as_deref()).map_err(|e| fail(StatusCode::CONFLICT, e))?;
    let local_target = if remote.is_none() {
        let core = shared.lock();
        let (s, b) = pane_of(&core, &id, q.block.as_deref())?;
        if !core.mirror.connected_for(&b) {
            return Err(fail(StatusCode::CONFLICT, format!("Wheelhouse can't see {} right now", crate::runtime::of(&b).title())));
        }
        Some((s, b))
    } else {
        None
    };

    let (tx, rx) = tokio::sync::mpsc::channel::<std::result::Result<Event, std::convert::Infallible>>(64);
    let shared_bg = shared.clone();

    tokio::spawn(async move {
        // 1. Live Rex API stream (`rex.data.terminal.v1`) when available.
        if let Some((ref session, ref block)) = local_target
            && crate::runtime::rex::host_of(block).is_none()
            && let Some(rex) = crate::worker::rex::active_adapter()
        {
            match rex.terminal_stream(session, block).await {
                Ok(Some(mut stream)) => {
                    let initial_size = stream.size().await.ok();
                    let mut hello_json = json!({ "mode": "live" });
                    if let Some((cols, rows)) = initial_size {
                        hello_json["cols"] = json!(cols);
                        hello_json["rows"] = json!(rows);
                    }
                    let hello = Event::default().event("hello").data(hello_json.to_string());
                    if tx.send(Ok(hello)).await.is_err() {
                        let _ = stream.close().await;
                        return;
                    }
                    let mut ended_err = None;
                    loop {
                        let next = tokio::select! {
                            _ = tx.closed() => break,
                            r = stream.next_vt_chunk() => r,
                        };
                        match next {
                            Ok(Some(chunk)) => {
                                let ev = match chunk {
                                    crate::worker::rex::LiveTerminalEvent::Output(bytes) => {
                                        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                                        Event::default().event("data").data(json!({ "b64": b64 }).to_string())
                                    }
                                    crate::worker::rex::LiveTerminalEvent::Replace(bytes) => {
                                        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                                        Event::default().event("data").data(json!({ "b64": b64, "replace": true }).to_string())
                                    }
                                    crate::worker::rex::LiveTerminalEvent::Resize(r) => {
                                        Event::default().event("resize").data(json!({ "cols": r.cols, "rows": r.rows }).to_string())
                                    }
                                    crate::worker::rex::LiveTerminalEvent::Theme(t) => Event::default().event("theme").data(
                                        json!({
                                            "fg": t.foreground,
                                            "bg": t.background,
                                            "cursor": t.cursor,
                                            "palette": t.palette,
                                            "scheme": t.scheme,
                                        })
                                        .to_string(),
                                    ),
                                    crate::worker::rex::LiveTerminalEvent::ChildExited { exit_code } => {
                                        Event::default().event("exit").data(json!({ "code": exit_code }).to_string())
                                    }
                                };
                                if tx.send(Ok(ev)).await.is_err() {
                                    break;
                                }
                            }
                            Ok(None) => break,
                            Err(e) => {
                                ended_err = Some(e);
                                break;
                            }
                        }
                    }
                    if let Some(e) = ended_err {
                        say!("terminal stream for {block} ended with error: {e}");
                    }
                    let _ = stream.close().await;
                    if !tx.is_closed() {
                        let _ = tx.send(Ok(Event::default().event("end").data("{}"))).await;
                    }
                    return;
                }
                Ok(None) => {}
                Err(e) => {
                    say!("terminal stream for {block} failed, falling back to snapshot polling: {e:#}");
                }
            }
        }

        // 2. Live remote worker WebSocket stream (`terminal.v1` Phase 2) when available.
        if let Some(ref b) = remote
            && let Some(mut attached) = crate::control::terminal::open_remote_stream(&shared_bg, b.worker_id, b.binding_id).await
        {
            let mut hello_json = json!({ "mode": "live" });
            if let Some((cols, rows)) = attached.initial_size {
                hello_json["cols"] = json!(cols);
                hello_json["rows"] = json!(rows);
            }
            let hello = Event::default().event("hello").data(hello_json.to_string());
            if tx.send(Ok(hello)).await.is_err() {
                drop(attached);
                return;
            }
            loop {
                let next = tokio::select! {
                    _ = tx.closed() => break,
                    ev = attached.event_rx.recv() => ev,
                };
                match next {
                    Some(crate::control::terminal::TerminalEvent::Output(bytes)) => {
                        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                        let ev = Event::default().event("data").data(json!({ "b64": b64 }).to_string());
                        if tx.send(Ok(ev)).await.is_err() {
                            break;
                        }
                    }
                    Some(crate::control::terminal::TerminalEvent::Resize { cols, rows }) => {
                        let ev = Event::default().event("resize").data(json!({ "cols": cols, "rows": rows }).to_string());
                        if tx.send(Ok(ev)).await.is_err() {
                            break;
                        }
                    }
                    Some(crate::control::terminal::TerminalEvent::Theme { fg, bg, cursor, palette, scheme }) => {
                        let ev = Event::default().event("theme").data(json!({ "fg": fg, "bg": bg, "cursor": cursor, "palette": palette, "scheme": scheme }).to_string());
                        if tx.send(Ok(ev)).await.is_err() {
                            break;
                        }
                    }
                    Some(crate::control::terminal::TerminalEvent::Exit { code }) => {
                        let ev = Event::default().event("exit").data(json!({ "code": code }).to_string());
                        if tx.send(Ok(ev)).await.is_err() {
                            break;
                        }
                    }
                    Some(crate::control::terminal::TerminalEvent::End) | None => break,
                }
            }
            drop(attached);
            if !tx.is_closed() {
                let _ = tx.send(Ok(Event::default().event("end").data("{}"))).await;
            }
            return;
        }

        // 3. Fallback snapshot stream (CLI / stand-in Rex / Fleet v2 remote binding).
        let hello = Event::default().event("hello").data(json!({ "mode": "poll" }).to_string());
        if tx.send(Ok(hello)).await.is_err() {
            return;
        }
        let poll_notify = remote.as_ref().map(|b| shared_bg.lock().terminal_streams.poll_notify(b.binding_id));
        let mut last = String::new();
        let mut first = true;
        loop {
            if tx.is_closed() {
                break;
            }
            let captured = if let Some(ref b) = remote {
                let want_vt = crate::control::bindings::worker_supports_feature(&shared_bg.lock(), b.worker_id, crate::execution::wire::TERMINAL_FEATURE);
                crate::control::bindings::screen_with_format(&shared_bg, b.binding_id, 400, want_vt.then_some("vt")).await.ok().and_then(|v| v["text"].as_str().map(str::to_string))
            } else if let Some((ref session, ref block)) = local_target {
                crate::runtime::for_id(block).capture_vt(session, block, 400).await.ok().map(|raw| crate::runtime::screen_vt(&raw))
            } else {
                None
            };

            if let Some(text) = captured
                && (first || text != last)
            {
                first = false;
                last = text.clone();
                let normalized = text.replace("\r\n", "\n").replace('\n', "\r\n");
                let frame = format!("\x1b[2J\x1b[H{normalized}");
                let b64 = base64::engine::general_purpose::STANDARD.encode(frame.as_bytes());
                let ev = Event::default().event("data").data(json!({ "b64": b64, "replace": true }).to_string());
                if tx.send(Ok(ev)).await.is_err() {
                    break;
                }
            }
            if let Some(ref notify) = poll_notify {
                tokio::select! {
                    _ = tx.closed() => break,
                    _ = notify.notified() => {
                        // Brief pause for the remote program to echo keystrokes before capturing.
                        tokio::select! {
                            _ = tx.closed() => break,
                            _ = tokio::time::sleep(Duration::from_millis(80)) => {}
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(550)) => {}
                }
            } else {
                tokio::select! {
                    _ = tx.closed() => break,
                    _ = tokio::time::sleep(Duration::from_millis(550)) => {}
                }
            }
        }
    });

    let sse = Sse::new(ReceiverStream::new(rx)).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)));
    Ok(([(header::X_CONTENT_TYPE_OPTIONS, "nosniff"), (header::CACHE_CONTROL, "no-cache")], sse).into_response())
}

// ---- Bidirectional Browser WebSocket Terminal (`/api/dockets/{id}/terminal/ws`) ----

/// Binary frame tag byte for live appended VT output bytes.
const WS_BIN_DATA: u8 = 0x00;
/// Binary frame tag byte for full-screen replacement snapshots (poll fallback).
const WS_BIN_REPLACE: u8 = 0x01;
/// Maximum payload bytes per binary WebSocket frame sent to the browser.
const BROWSER_WS_MAX_CHUNK: usize = 48 * 1024;
/// Micro-batch window when Rex is actively bursting output.
const BROWSER_WS_BATCH_WINDOW: Duration = Duration::from_millis(4);
/// Idle gap above which the next chunk flushes immediately (0ms typing echo latency).
const BROWSER_WS_QUIET_GAP: Duration = Duration::from_millis(8);
/// Browser WebSocket keepalive ping cadence.
const BROWSER_WS_KEEPALIVE: Duration = Duration::from_secs(15);

/// Control frames sent from the browser web terminal to the hub over `/terminal/ws`.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum BrowserWsMsg {
    Input { data: String },
    Resize { cols: u32, rows: u32 },
    Disown,
    Ping,
}

/// Adaptive 0ms-first / 4ms-burst coalescer for binary VT output frames.
struct OutputBatcher {
    buf: Vec<u8>,
    last_flush: Option<Instant>,
    deadline: Option<tokio::time::Instant>,
}

impl OutputBatcher {
    fn new() -> Self {
        Self { buf: Vec::new(), last_flush: None, deadline: None }
    }

    fn has_pending(&self) -> bool {
        self.buf.len() > 1
    }

    async fn push(&mut self, bytes: &[u8], ws_tx: &mut futures_util::stream::SplitSink<WebSocket, WsMessage>) -> bool {
        if bytes.is_empty() {
            return true;
        }
        // Quiet stream (e.g., interactive keystroke echo): flush immediately with 0ms delay.
        if !self.has_pending() && self.last_flush.is_none_or(|t| t.elapsed() >= BROWSER_WS_QUIET_GAP) {
            for slice in bytes.chunks(BROWSER_WS_MAX_CHUNK) {
                let mut frame = Vec::with_capacity(1 + slice.len());
                frame.push(WS_BIN_DATA);
                frame.extend_from_slice(slice);
                if ws_tx.send(WsMessage::Binary(frame.into())).await.is_err() {
                    return false;
                }
            }
            self.last_flush = Some(Instant::now());
            return true;
        }
        // Active burst: coalesce into <=48 KiB frames over a 4ms window.
        let mut remaining = bytes;
        while !remaining.is_empty() {
            if self.buf.is_empty() {
                self.buf.push(WS_BIN_DATA);
                self.deadline = Some(tokio::time::Instant::now() + BROWSER_WS_BATCH_WINDOW);
            }
            let space = (BROWSER_WS_MAX_CHUNK + 1).saturating_sub(self.buf.len());
            let take = remaining.len().min(space);
            self.buf.extend_from_slice(&remaining[..take]);
            remaining = &remaining[take..];
            if self.buf.len() > BROWSER_WS_MAX_CHUNK && !self.flush(ws_tx).await {
                return false;
            }
        }
        true
    }

    async fn flush(&mut self, ws_tx: &mut futures_util::stream::SplitSink<WebSocket, WsMessage>) -> bool {
        self.deadline = None;
        if self.buf.len() <= 1 {
            self.buf.clear();
            return true;
        }
        let frame = std::mem::take(&mut self.buf);
        self.last_flush = Some(Instant::now());
        ws_tx.send(WsMessage::Binary(frame.into())).await.is_ok()
    }
}

fn parse_browser_ws_msg(msg: WsMessage) -> Option<BrowserWsMsg> {
    match msg {
        WsMessage::Text(text) => serde_json::from_str::<BrowserWsMsg>(&text).ok(),
        WsMessage::Binary(bytes) if bytes.len() > 1 && bytes[0] == WS_BIN_DATA => std::str::from_utf8(&bytes[1..]).ok().map(|s| BrowserWsMsg::Input { data: s.to_string() }),
        _ => None,
    }
}

async fn send_ws_json(ws_tx: &mut futures_util::stream::SplitSink<WebSocket, WsMessage>, val: Value) -> bool {
    ws_tx.send(WsMessage::Text(val.to_string().into())).await.is_ok()
}

#[derive(Deserialize)]
struct TerminalWsQuery {
    #[serde(default)]
    block: Option<String>,
    #[serde(default)]
    cols: Option<u32>,
    #[serde(default)]
    rows: Option<u32>,
}

/// Bidirectional binary WebSocket terminal (`GET /api/dockets/{id}/terminal/ws`).
///
/// Peer agent checks (`peer::no_agent_answers`) and same-origin checks (`guard`)
/// run once at upgrade time instead of per keystroke, eliminating per-key `lsof`/`ps`
/// latency and HTTP serialization. Carries raw coalesced binary VT frames out and
/// pipelined input + Fit `resize` / `disown` control commands in.
/// Optional `?cols=C&rows=R` applies Fit resize BEFORE the initial VT snapshot so
/// Fit views open at exact target dimensions in a single frame with zero flash.
async fn terminal_ws(
    State(shared): State<Shared>,
    Path(id): Path<String>,
    agent: Option<axum::Extension<crate::peer::AgentCaller>>,
    axum::extract::Query(q): axum::extract::Query<TerminalWsQuery>,
    ws: WebSocketUpgrade,
) -> std::result::Result<Response, (StatusCode, Json<Value>)> {
    if agent.is_some() {
        return Err((StatusCode::FORBIDDEN, Json(json!({ "error": "An agent can't stream or type into another terminal", "code": "forbidden" }))));
    }
    let remote = crate::control::bindings::remote_on(&shared.lock(), &id, q.block.as_deref()).map_err(|e| fail(StatusCode::CONFLICT, e))?;
    let local_target = if remote.is_none() {
        let core = shared.lock();
        let (s, b) = pane_of(&core, &id, q.block.as_deref())?;
        if !core.mirror.connected_for(&b) {
            return Err(fail(StatusCode::CONFLICT, format!("Wheelhouse can't see {} right now", crate::runtime::of(&b).title())));
        }
        Some((s, b))
    } else {
        None
    };
    let initial_fit = match (q.cols, q.rows) {
        (Some(c), Some(r)) if c > 0 && r > 0 => Some((c, r)),
        _ => None,
    };

    Ok(ws.max_frame_size(64 * 1024).max_message_size(64 * 1024).on_upgrade(move |socket| drive_browser_terminal_ws(shared, remote, local_target, initial_fit, socket)))
}

async fn drive_browser_terminal_ws(
    shared: Shared,
    remote: Option<crate::control::store::BindingRow>,
    local_target: Option<(String, String)>,
    initial_fit: Option<(u32, u32)>,
    socket: WebSocket,
) {
    let (mut ws_tx, mut ws_rx) = futures_util::StreamExt::split(socket);
    let mut keepalive = tokio::time::interval(BROWSER_WS_KEEPALIVE);
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    keepalive.tick().await;

    // 1. Live local Rex API stream (`rex.data.terminal.v1`) with pipelined writes + Fit resize/disown.
    if let Some((ref session, ref block)) = local_target
        && crate::runtime::rex::host_of(block).is_none()
        && let Some(rex) = crate::worker::rex::active_adapter()
    {
        match rex.terminal_stream(session, block).await {
            Ok(Some(mut stream)) => {
                // If the viewer opened in Fit mode with target dimensions, claim & resize
                // BEFORE emitting `hello` and capturing the initial VT snapshot so frame 0
                // lands at exact target geometry with zero double-snapshot flash.
                if let Some((cols, rows)) = initial_fit {
                    let _ = stream.fit_resize(cols, rows).await;
                }
                let initial_size = stream.size().await.ok();
                let mut hello = json!({ "type": "hello", "mode": "live", "can_resize": true });
                if let Some((cols, rows)) = initial_size {
                    hello["cols"] = json!(cols);
                    hello["rows"] = json!(rows);
                }
                if !send_ws_json(&mut ws_tx, hello).await {
                    let _ = stream.close().await;
                    return;
                }

                // Dedicated FIFO input writer using the stream's attached Rex client so
                // keystrokes never block the output reader or run per-key middleware.
                let writer = stream.writer();
                let (input_tx, mut input_rx) = tokio::sync::mpsc::channel::<String>(128);
                let (err_tx, mut err_rx) = tokio::sync::mpsc::channel::<String>(8);
                let input_task = tokio::spawn(async move {
                    while let Some(data) = input_rx.recv().await {
                        if let Err(e) = writer.write(&data).await {
                            let _ = err_tx.try_send(format!("writing to Rex pane: {e:#}"));
                        }
                    }
                });

                let mut batcher = OutputBatcher::new();
                let mut ended_err = None;
                let mut ended_cleanly = false;
                loop {
                    tokio::select! {
                        biased;
                        _ = async {
                            match batcher.deadline {
                                Some(d) => tokio::time::sleep_until(d).await,
                                None => std::future::pending::<()>().await,
                            }
                        } => {
                            if !batcher.flush(&mut ws_tx).await {
                                break;
                            }
                        }
                        chunk = stream.next_vt_chunk() => {
                            match chunk {
                                Ok(Some(crate::worker::rex::LiveTerminalEvent::Output(bytes))) => {
                                    if !batcher.push(&bytes, &mut ws_tx).await {
                                        break;
                                    }
                                }
                                Ok(Some(crate::worker::rex::LiveTerminalEvent::Replace(bytes))) => {
                                    if !batcher.flush(&mut ws_tx).await {
                                        break;
                                    }
                                    // First slice carries WS_BIN_REPLACE (0x01) so the browser
                                    // swaps in a fresh isolated WASM instance; subsequent slices
                                    // append onto it via WS_BIN_DATA (0x00).
                                    let mut failed = false;
                                    for (i, slice) in bytes.chunks(BROWSER_WS_MAX_CHUNK).enumerate() {
                                        let mut frame = Vec::with_capacity(1 + slice.len());
                                        frame.push(if i == 0 { WS_BIN_REPLACE } else { WS_BIN_DATA });
                                        frame.extend_from_slice(slice);
                                        if ws_tx.send(WsMessage::Binary(frame.into())).await.is_err() {
                                            failed = true;
                                            break;
                                        }
                                    }
                                    if failed {
                                        break;
                                    }
                                }
                                Ok(Some(crate::worker::rex::LiveTerminalEvent::Resize(r))) => {
                                    if !batcher.flush(&mut ws_tx).await
                                        || !send_ws_json(&mut ws_tx, json!({ "type": "resize", "cols": r.cols, "rows": r.rows })).await
                                    {
                                        break;
                                    }
                                }
                                Ok(Some(crate::worker::rex::LiveTerminalEvent::Theme(t))) => {
                                    if !batcher.flush(&mut ws_tx).await
                                        || !send_ws_json(
                                            &mut ws_tx,
                                            json!({ "type": "theme", "fg": t.foreground, "bg": t.background, "cursor": t.cursor, "palette": t.palette, "scheme": t.scheme }),
                                        )
                                        .await
                                    {
                                        break;
                                    }
                                }
                                Ok(Some(crate::worker::rex::LiveTerminalEvent::ChildExited { exit_code })) => {
                                    if !batcher.flush(&mut ws_tx).await
                                        || !send_ws_json(&mut ws_tx, json!({ "type": "exit", "code": exit_code })).await
                                    {
                                        break;
                                    }
                                }
                                Ok(None) => {
                                    ended_cleanly = true;
                                    break;
                                }
                                Err(e) => {
                                    ended_err = Some(e);
                                    break;
                                }
                            }
                        }
                        incoming = ws_rx.next() => {
                            match incoming {
                                Some(Ok(WsMessage::Ping(p))) => {
                                    if ws_tx.send(WsMessage::Pong(p)).await.is_err() {
                                        break;
                                    }
                                }
                                Some(Ok(WsMessage::Pong(_))) => {}
                                Some(Ok(WsMessage::Close(_))) | None | Some(Err(_)) => break,
                                Some(Ok(msg)) => {
                                    if let Some(cmd) = parse_browser_ws_msg(msg) {
                                        match cmd {
                                            BrowserWsMsg::Input { data } => {
                                                if !data.is_empty() && data.len() <= MAX_TERMINAL_INPUT && input_tx.send(data).await.is_err() {
                                                    break;
                                                }
                                            }
                                            BrowserWsMsg::Resize { cols, rows } => {
                                                if let Err(e) = stream.fit_resize(cols, rows).await {
                                                    let _ = send_ws_json(&mut ws_tx, json!({ "type": "error", "message": format!("resize failed: {e:#}") })).await;
                                                }
                                            }
                                            BrowserWsMsg::Disown => {
                                                let _ = stream.disown().await;
                                            }
                                            BrowserWsMsg::Ping => {}
                                        }
                                    }
                                }
                            }
                        }
                        Some(err_msg) = err_rx.recv() => {
                            if !send_ws_json(&mut ws_tx, json!({ "type": "error", "message": err_msg })).await {
                                break;
                            }
                        }
                        _ = keepalive.tick() => {
                            if ws_tx.send(WsMessage::Ping(Vec::new().into())).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                drop(input_tx);
                let _ = input_task.await;
                let _ = batcher.flush(&mut ws_tx).await;
                if let Some(e) = ended_err {
                    say!("terminal ws for {block} ended with error: {e}");
                    let _ = send_ws_json(&mut ws_tx, json!({ "type": "end", "reason": e.to_string() })).await;
                } else if ended_cleanly {
                    let _ = send_ws_json(&mut ws_tx, json!({ "type": "end" })).await;
                }
                let _ = stream.close().await;
                let _ = ws_tx.close().await;
                return;
            }
            Ok(None) => {}
            Err(e) => {
                say!("terminal ws for {block} failed to open live Rex stream, falling back to poll: {e:#}");
            }
        }
    }

    // 2. Live remote worker WebSocket stream (`terminal.v1` Phase 2).
    if let Some(ref b) = remote
        && let Some(mut attached) = crate::control::terminal::open_remote_stream(&shared, b.worker_id, b.binding_id).await
    {
        let can_resize = attached.supports_resize();
        if can_resize && let Some((cols, rows)) = initial_fit {
            let _ = attached.send_resize(cols, rows).await;
        }
        let mut hello = json!({ "type": "hello", "mode": "live", "can_resize": can_resize });
        if let Some((cols, rows)) = attached.initial_size {
            hello["cols"] = json!(cols);
            hello["rows"] = json!(rows);
        }
        if !send_ws_json(&mut ws_tx, hello).await {
            drop(attached);
            return;
        }
        let mut batcher = OutputBatcher::new();
        let mut ended_cleanly = false;
        loop {
            tokio::select! {
                biased;
                _ = async {
                    match batcher.deadline {
                        Some(d) => tokio::time::sleep_until(d).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    if !batcher.flush(&mut ws_tx).await {
                        break;
                    }
                }
                ev = attached.event_rx.recv() => {
                    match ev {
                        Some(crate::control::terminal::TerminalEvent::Output(bytes)) => {
                            if !batcher.push(&bytes, &mut ws_tx).await {
                                break;
                            }
                        }
                        Some(crate::control::terminal::TerminalEvent::Resize { cols, rows }) => {
                            if !batcher.flush(&mut ws_tx).await
                                || !send_ws_json(&mut ws_tx, json!({ "type": "resize", "cols": cols, "rows": rows })).await
                            {
                                break;
                            }
                        }
                        Some(crate::control::terminal::TerminalEvent::Theme { fg, bg, cursor, palette, scheme }) => {
                            if !batcher.flush(&mut ws_tx).await
                                || !send_ws_json(&mut ws_tx, json!({ "type": "theme", "fg": fg, "bg": bg, "cursor": cursor, "palette": palette, "scheme": scheme })).await
                            {
                                break;
                            }
                        }
                        Some(crate::control::terminal::TerminalEvent::Exit { code }) => {
                            if !batcher.flush(&mut ws_tx).await
                                || !send_ws_json(&mut ws_tx, json!({ "type": "exit", "code": code })).await
                            {
                                break;
                            }
                        }
                        Some(crate::control::terminal::TerminalEvent::End) | None => {
                            ended_cleanly = true;
                            break;
                        }
                    }
                }
                incoming = ws_rx.next() => {
                    match incoming {
                        Some(Ok(WsMessage::Ping(p))) => {
                            if ws_tx.send(WsMessage::Pong(p)).await.is_err() {
                                break;
                            }
                        }
                        Some(Ok(WsMessage::Pong(_))) => {}
                        Some(Ok(WsMessage::Close(_))) | None | Some(Err(_)) => break,
                        Some(Ok(msg)) => {
                            if let Some(cmd) = parse_browser_ws_msg(msg) {
                                match cmd {
                                    BrowserWsMsg::Input { data } => {
                                        if !data.is_empty() && data.len() <= MAX_TERMINAL_INPUT && !attached.send_input(data).await {
                                            break;
                                        }
                                    }
                                    BrowserWsMsg::Resize { cols, rows } => {
                                        let _ = attached.send_resize(cols, rows).await;
                                    }
                                    BrowserWsMsg::Disown => {
                                        let _ = attached.send_disown().await;
                                    }
                                    BrowserWsMsg::Ping => {}
                                }
                            }
                        }
                    }
                }
                _ = keepalive.tick() => {
                    if ws_tx.send(WsMessage::Ping(Vec::new().into())).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = batcher.flush(&mut ws_tx).await;
        if ended_cleanly {
            let _ = send_ws_json(&mut ws_tx, json!({ "type": "end" })).await;
        }
        drop(attached);
        let _ = ws_tx.close().await;
        return;
    }

    // 3. Fallback snapshot polling over WebSocket (CLI / stand-in / older remote workers).
    if !send_ws_json(&mut ws_tx, json!({ "type": "hello", "mode": "poll", "can_resize": false })).await {
        return;
    }
    let poll_notify = match remote {
        Some(ref b) => shared.lock().terminal_streams.poll_notify(b.binding_id),
        None => std::sync::Arc::new(tokio::sync::Notify::new()),
    };
    let (input_tx, mut input_rx) = tokio::sync::mpsc::channel::<String>(64);
    let (err_tx, mut err_rx) = tokio::sync::mpsc::channel::<String>(8);
    {
        let shared_in = shared.clone();
        let remote_in = remote.clone();
        let local_in = local_target.clone();
        let notify_in = poll_notify.clone();
        tokio::spawn(async move {
            while let Some(data) = input_rx.recv().await {
                let res: std::result::Result<(), String> = if let Some(ref b) = remote_in {
                    crate::control::bindings::terminal_write(&shared_in, b.binding_id, &data).await.map(|_| ()).map_err(|e| e.message)
                } else if let Some((ref session, ref block)) = local_in {
                    if let Some(action) = translate_vt_input(&data) {
                        let rt = crate::runtime::for_id(block);
                        match action {
                            FallbackInput::Key(k) => rt.keys(session, block, &[k]).await.map_err(|e| format!("{e:#}")),
                            FallbackInput::Paste(text) => rt.paste(session, block, text).await.map_err(|e| format!("{e:#}")),
                        }
                    } else {
                        Ok(())
                    }
                } else {
                    Ok(())
                };
                if let Err(e) = res {
                    let _ = err_tx.try_send(e);
                } else {
                    notify_in.notify_waiters();
                }
            }
        });
    }

    let mut last = String::new();
    let mut first = true;
    let mut next_poll = tokio::time::Instant::now();
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(next_poll) => {
                let captured = if let Some(ref b) = remote {
                    let want_vt = crate::control::bindings::worker_supports_feature(&shared.lock(), b.worker_id, crate::execution::wire::TERMINAL_FEATURE);
                    crate::control::bindings::screen_with_format(&shared, b.binding_id, 400, want_vt.then_some("vt")).await.ok().and_then(|v| v["text"].as_str().map(str::to_string))
                } else if let Some((ref session, ref block)) = local_target {
                    crate::runtime::for_id(block).capture_vt(session, block, 400).await.ok().map(|raw| crate::runtime::screen_vt(&raw))
                } else {
                    None
                };
                if let Some(text) = captured && (first || text != last) {
                    first = false;
                    last = text.clone();
                    let normalized = text.replace("\r\n", "\n").replace('\n', "\r\n");
                    let body = format!("\x1b[2J\x1b[H{normalized}");
                    let mut frame = Vec::with_capacity(1 + body.len());
                    frame.push(WS_BIN_REPLACE);
                    frame.extend_from_slice(body.as_bytes());
                    if ws_tx.send(WsMessage::Binary(frame.into())).await.is_err() {
                        break;
                    }
                }
                next_poll = tokio::time::Instant::now() + Duration::from_millis(550);
            }
            _ = poll_notify.notified() => {
                // Capture promptly ~60ms after a keystroke so typing feels responsive even in CLI mode.
                next_poll = tokio::time::Instant::now() + Duration::from_millis(60);
            }
            incoming = ws_rx.next() => {
                match incoming {
                    Some(Ok(WsMessage::Ping(p))) => {
                        if ws_tx.send(WsMessage::Pong(p)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(WsMessage::Pong(_))) => {}
                    Some(Ok(WsMessage::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(msg)) => {
                        if let Some(BrowserWsMsg::Input { data }) = parse_browser_ws_msg(msg)
                            && !data.is_empty()
                            && data.len() <= MAX_TERMINAL_INPUT
                            && input_tx.send(data).await.is_err()
                        {
                            break;
                        }
                    }
                }
            }
            Some(err_msg) = err_rx.recv() => {
                if !send_ws_json(&mut ws_tx, json!({ "type": "error", "message": err_msg })).await {
                    break;
                }
            }
            _ = keepalive.tick() => {
                if ws_tx.send(WsMessage::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
            }
        }
    }
    drop(input_tx);
    let _ = ws_tx.close().await;
}

#[derive(Deserialize)]
struct DiffQuery {
    from: Option<String>,
    to: Option<String>,
    path: Option<String>,
    old_path: Option<String>,
    /// `1` or `true`: the files and counts, no patch.
    stat: Option<String>,
}

/// Locate a docket's remote Fleet v2 attempt whose worker can answer `GitDiff`.
/// When `active_only` is true, only non-ended current attempts are returned;
/// otherwise falls back to the latest remote attempt (e.g. a retained worktree).
fn remote_diff_target(
    core: &crate::hub::Core,
    docket: &str,
    active_only: bool,
) -> Option<(crate::execution::ids::AttemptRef, crate::execution::ids::WorkerId, String, bool, Option<String>)> {
    let c = core.store.conn();
    let sql = if active_only {
        "SELECT a.run_id, a.n, a.worker_id, w.label, r.role_kind
         FROM exec_attempts a
         JOIN exec_runs r ON r.run_id = a.run_id
         JOIN exec_workers w ON w.worker_id = a.worker_id
         WHERE r.docket = ?1 AND r.current_n = a.n AND a.kind = 'remote' AND a.phase <> 'ended'
           AND w.state IN ('active', 'draining')
         ORDER BY a.created_at DESC LIMIT 1"
    } else {
        "SELECT a.run_id, a.n, a.worker_id, w.label, r.role_kind
         FROM exec_attempts a
         JOIN exec_runs r ON r.run_id = a.run_id
         JOIN exec_workers w ON w.worker_id = a.worker_id
         WHERE r.docket = ?1 AND a.kind = 'remote'
           AND w.state IN ('active', 'draining')
         ORDER BY a.created_at DESC LIMIT 1"
    };
    let (run_hex, n, wid_hex, label, role_kind): (String, u32, String, String, String) =
        c.query_row(sql, [docket], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).ok()?;
    let run = crate::execution::ids::RunId::parse(&run_hex).ok()?;
    let worker = crate::execution::ids::WorkerId::parse(&wid_hex).ok()?;
    if !core.workers.registered(worker) || core.workers.since(worker) >= Duration::from_secs(30) {
        return None;
    }
    let principal = crate::control::store::worker_principal(worker);
    if !crate::control::store::principal_features(c, &principal).ok()?.contains(crate::execution::wire::INTERACTIVE_FEATURE) {
        return None;
    }
    let live = role_kind != "reviewer";
    let base = crate::build::get(core, docket).ok().flatten().and_then(|t| t.base_head).or_else(|| {
        crate::control::store::run(c, run).ok().flatten().and_then(|r| {
            r.spec().ok().and_then(|s| match s.workspace {
                crate::execution::spec::WorkspaceSpec::Git { base: Some(b), .. } => Some(b.as_str().to_string()),
                _ => None,
            })
        })
    });
    Some((crate::execution::ids::AttemptRef { run, n }, worker, label, live, base))
}

async fn fetch_remote_diff(
    shared: &Shared,
    id: &str,
    ask: &crate::diffs::Ask,
    target: (crate::execution::ids::AttemptRef, crate::execution::ids::WorkerId, String, bool, Option<String>),
) -> Result<Value> {
    let (attempt, worker, label, live, base) = target;
    let wire_ask = crate::execution::wire::DiffAsk { from: ask.from.clone(), to: ask.to.clone(), path: ask.path.clone(), old_path: ask.old_path.clone(), stat: ask.stat };
    let mut v = crate::control::rpc::call(
        shared,
        worker,
        crate::execution::wire::RpcRequest::GitDiff { attempt, docket: id.to_string(), live: Some(live), base, ask: wire_ask },
        Duration::from_secs(30),
    )
    .await
    .map_err(|e| anyhow::anyhow!("{}", e.message))?;
    if let Ok((_, points)) = crate::diffs::locate(shared, id) {
        crate::diffs::attach_record_points(&mut v, &points);
    }
    if let Some(o) = v.as_object_mut() {
        o.insert("worker".into(), json!(label));
        o.insert("remote".into(), json!(true));
    }
    Ok(v)
}

/// A docket's code changes: from its base (or any point on its record) to
/// its HEAD, a later point, or what isn't committed yet (`crate::diffs`).
/// When the docket's active attempt runs on a remote worker (or no local checkout
/// matches), fetches the live diff from that worker via `"interactive.v1"` RPC.
async fn docket_diff(State(shared): State<Shared>, Path(id): Path<String>, axum::extract::Query(q): axum::extract::Query<DiffQuery>) -> ApiResult {
    if shared.lock().store.state(&id).map_err(internal)?.is_none() {
        return Err(fail(StatusCode::NOT_FOUND, format!("no docket {id}")));
    }
    let ask = crate::diffs::Ask { from: q.from, to: q.to, path: q.path, old_path: q.old_path, stat: matches!(q.stat.as_deref(), Some("1" | "true")) };
    ask.check().map_err(|e| fail(StatusCode::BAD_REQUEST, format!("{e:#}")))?;

    let active_remote = remote_diff_target(&shared.lock(), &id, true);
    let mut v = if let Some(target) = active_remote {
        match fetch_remote_diff(&shared, &id, &ask, target).await {
            Ok(v) => v,
            Err(remote_err) => crate::diffs::diff(&shared, &id, &ask).await.map_err(|_| fail(StatusCode::CONFLICT, format!("{remote_err:#}")))?,
        }
    } else {
        match crate::diffs::diff(&shared, &id, &ask).await {
            Ok(v) => v,
            Err(local_err) => {
                let fallback = remote_diff_target(&shared.lock(), &id, false);
                if let Some(target) = fallback {
                    fetch_remote_diff(&shared, &id, &ask, target).await.map_err(|_| fail(StatusCode::CONFLICT, format!("{local_err:#}")))?
                } else {
                    return Err(fail(StatusCode::CONFLICT, format!("{local_err:#}")));
                }
            }
        }
    };
    // Its comments, every version's: the app shows those on what it shows.
    if !ask.stat {
        let core = shared.lock();
        let stored = core.store.entries(&id).map_err(internal)?;
        let numbered: Vec<(i64, crate::record::Entry)> = stored.iter().filter_map(|s| Some((s.seq, s.entry().ok()?))).collect();
        let handle = core.team.as_ref().map(|t| t.config.handle.clone());
        let you: Vec<&str> = std::iter::once(core.owner.as_str()).chain(handle.as_deref()).collect();
        v["comments"] = json!(crate::comments::list(&numbered, &you));
    }
    Ok(Json(v))
}

/// A comment on a diff's lines: a note of yours on the record, and the
/// agents on the docket told (`crate::comments`).
async fn comment(State(shared): State<Shared>, Path(id): Path<String>, Json(req): Json<crate::comments::New>) -> ApiResult {
    let (diff, body) = req.checked().map_err(bad)?;
    let mut core = shared.lock();
    if core.store.state(&id).map_err(internal)?.is_none() {
        return Err(fail(StatusCode::NOT_FOUND, format!("no docket {id}")));
    }
    let s = core.append(&id, "note", &Who::Owner, Some(body.clone()), json!({ "via": "diff", "diff": diff })).map_err(internal)?;
    // It's on the record: telling the agents never undoes it.
    let told = if req.tell {
        let text = crate::comments::message(&id, &diff, &body);
        crate::messages::tell(&mut core, &id, &format!("Comment on {}", crate::comments::place(&diff)), &text, s.seq, &s.id, None).unwrap_or_else(|e| {
            say!("couldn't tell {id}'s agents of a comment: {e:#}");
            Vec::new()
        })
    } else {
        Vec::new()
    };
    Ok(Json(json!({ "seq": s.seq, "told": told })))
}

#[derive(Deserialize)]
pub(crate) struct SendReq {
    pub(crate) text: String,
    /// When the agent is busy: queue it for when its turn ends, instead of refusing.
    #[serde(default)]
    pub(crate) queue: bool,
    /// Which of the docket's agents: its lead when not given.
    #[serde(default)]
    pub(crate) block: Option<String>,
    /// While it works: send it now, for it to read at its next step
    /// (Claude Code, Codex, Antigravity), instead of when the turn ends.
    #[serde(default)]
    pub(crate) steer: bool,
    /// The app's mark for this one send, for another Mac's agent: sent
    /// twice, it's typed once.
    #[serde(default)]
    pub(crate) nonce: Option<String>,
}

/// Take back a prompt queued for the agent, before it goes in.
async fn unqueue(State(shared): State<Shared>, Path((id, q)): Path<(String, i64)>) -> ApiResult {
    let mut core = shared.lock();
    if !core.store.set_prompt_status(q, &id, "cancelled").map_err(internal)? {
        return Err(fail(StatusCode::CONFLICT, "it already went in"));
    }
    core.live_changed();
    let _ = core.events.send(json!({ "type": "docket", "docket": id }));
    Ok(Json(json!({ "ok": true })))
}

/// Type a message into the docket's agent and press Enter, if it's between
/// turns (see `agents::can_send`).
async fn send(State(shared): State<Shared>, Path(id): Path<String>, agent: Option<axum::Extension<crate::peer::AgentCaller>>, Json(req): Json<SendReq>) -> ApiResult {
    // `/send` types into a pane as the owner; an agent uses `wh msg`.
    if agent.is_some() {
        return Err((StatusCode::FORBIDDEN, Json(json!({ "error": "An agent can't send as you; use wh msg to message another agent", "code": "forbidden" }))));
    }
    send_to(&shared, id, req).await
}

/// Clears a pre-armed `pending_prompt` if `send_to` with `steer: true` is
/// cancelled before completing without a hook having consumed it.
struct PendingPromptGuard {
    shared: Shared,
    block: String,
    text: String,
    armed: bool,
}

impl Drop for PendingPromptGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut core = self.shared.lock();
        if let Some(t) = core.agents.by_block.get_mut(&self.block) {
            t.remove_pending_prompt(&self.text);
        }
    }
}

/// Type a message into one of a docket's agents (its lead, or `req.block`),
/// or queue it while it works: the app's Chat, and `@agent` in the composer.
pub(crate) async fn send_to(shared: &Shared, id: String, req: SendReq) -> ApiResult {
    let text = req.text.trim_end().to_string();
    if text.trim().is_empty() {
        return Err(fail(StatusCode::BAD_REQUEST, "an empty message"));
    }
    if text.len() > 16_000 {
        return Err(fail(StatusCode::BAD_REQUEST, "that's too long to paste into a pane"));
    }
    // An agent another Mac's worker drives: typed by that worker, by its
    // binding, only once it's ready, and never kept for later.
    let remote = crate::control::bindings::remote_on(&shared.lock(), &id, req.block.as_deref()).map_err(|e| fail(StatusCode::CONFLICT, e))?;
    if let Some(b) = remote {
        return crate::control::bindings::send_with_steer(shared, &b, &text, req.nonce.as_deref(), req.steer).await.map(Json).map_err(|(s, v)| (s, Json(v)));
    }
    let (session, block, app, agent_session, steer) = {
        let mut core = shared.lock();
        let (s, b) = pane_of(&core, &id, req.block.as_deref())?;
        let pane = core.mirror.panes.get(&b).ok_or_else(|| fail(StatusCode::CONFLICT, "the pane closed"))?;
        // Steering an agent at work: it reads it at its next step.
        if req.steer && matches!(pane.root().map(|r| r.state.as_str()), Some("working" | "starting")) {
            let app = pane.app().unwrap_or("agent").to_string();
            if !crate::runtime::steers(&app) {
                return Err(fail(StatusCode::CONFLICT, format!("{} takes messages when its turn ends: queue it", crate::mirror::app_name(&app))));
            }
            if !core.mirror.connected_for(&b) {
                return Err(fail(StatusCode::CONFLICT, format!("Wheelhouse can't see {} right now, so it won't type into the pane", crate::runtime::of(&b).title())));
            }
            let agent_session = core.agents.by_block.get(&b).and_then(|t| t.session.clone());
            (s, b, app, agent_session, true)
        } else {
            if let Err(why) = agents::can_send(pane) {
                // Busy, or waiting on a prompt: it goes in when the turn ends.
                if req.queue && matches!(pane.root().map(|r| r.state.as_str()), Some("working" | "blocked")) {
                    let q = core.store.queue_prompt(&id, &b, &text).map_err(internal)?;
                    core.live_changed();
                    let _ = core.events.send(json!({ "type": "docket", "docket": id }));
                    return Ok(Json(json!({ "ok": true, "queued": q })));
                }
                return Err(fail(StatusCode::CONFLICT, why));
            }
            // A mirror that lost the pane's runtime may be stale.
            if !core.mirror.connected_for(&b) {
                return Err(fail(StatusCode::CONFLICT, format!("Wheelhouse can't see {} right now, so it won't type into the pane", crate::runtime::of(&b).title())));
            }
            let session = core.agents.by_block.get(&b).and_then(|t| t.session.clone());
            (s, b, pane.app().unwrap_or("agent").to_string(), session, false)
        }
    };
    if steer {
        let pending = crate::runtime::plain(&text).trim().to_string();
        // Arm pending_prompts BEFORE awaiting runtime.steer() so a prompt hook
        // (Claude Code/Codex UserPromptSubmit or Antigravity PreInvocation)
        // firing while steer() is still awaiting sees it and does not write a
        // duplicate note, even across back-to-back steers.
        let armed = {
            let mut core = shared.lock();
            if let Some(t) = core.agents.by_block.get_mut(&block)
                && !pending.is_empty()
            {
                t.push_pending_prompt(&pending);
                true
            } else {
                false
            }
        };
        let mut guard = PendingPromptGuard { shared: shared.clone(), block: block.clone(), text: pending, armed };
        if let Err(e) = crate::runtime::for_id(&block).steer(&session, &block, &text).await {
            // Disarm before locking so Drop never re-enters shared.lock().
            guard.armed = false;
            let mut core = shared.lock();
            let consumed = match core.agents.by_block.get_mut(&block) {
                Some(t) if armed => !t.remove_pending_prompt(&guard.text),
                _ => false,
            };
            if consumed {
                let _ = core.append(
                    &id,
                    "note",
                    &Who::Owner,
                    Some(text.clone()),
                    json!({ "via": "prompt", "session": agent_session, "block": block, "from": "wheelhouse", "steer": true }),
                );
                core.agents.remote.insert(block.clone());
                core.live_changed();
            }
            return Err(fail(StatusCode::CONFLICT, format!("{e:#}")));
        }
        guard.armed = false;
        let mut core = shared.lock();
        // On the record as yours, sent mid-turn; pending_prompts was armed
        // before steer() so the agent's hook deduplicates whether it fired
        // before or after steer() returned.
        if let Err(e) =
            core.append(&id, "note", &Who::Owner, Some(text.clone()), json!({ "via": "prompt", "session": agent_session, "block": block, "from": "wheelhouse", "steer": true }))
        {
            if let Some(t) = core.agents.by_block.get_mut(&block) {
                t.remove_pending_prompt(&guard.text);
            }
            return Err(internal(e));
        }
        core.agents.remote.insert(block.clone());
        core.live_changed();
        return Ok(Json(json!({ "ok": true, "steered": true })));
    }
    crate::runtime::for_id(&block).submit(&session, &block, &text).await.map_err(submit_err)?;
    // The agent's prompt hook records it when installed; otherwise the hub does.
    if !crate::hooks::installed_for(&app) {
        let mut core = shared.lock();
        agents::note_prompt(&mut core, &id, &text, agent_session.as_deref(), Some(&block), Some("wheelhouse")).map_err(internal)?;
    }
    let mut core = shared.lock();
    core.agents.remote.insert(block.clone());
    core.live_changed();
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct ComposeReq {
    #[serde(default)]
    text: String,
    /// Images staged with `POST /api/images`, sent with what you typed.
    #[serde(default)]
    images: Vec<crate::images::Ref>,
}

/// The composer's key for a remote agent's target: its binding.
const REMOTE: &str = "binding:";

/// Map typing/delivery errors: `MaybeTyped` and `PastedNoEnter` return 409
/// Conflict (never 500) so no client retries a prompt that may already be in the pane.
fn submit_err(e: anyhow::Error) -> (StatusCode, Json<Value>) {
    if crate::runtime::pasted(&e) { fail(StatusCode::CONFLICT, format!("{e:#}")) } else { internal(e) }
}

/// What you typed in a docket's composer (`crate::compose`): a note, an
/// instruction to its agents, a question for them, a decision, or the
/// prompt for another agent (the app opens Add an agent with it).
async fn compose(State(shared): State<Shared>, Path(id): Path<String>, agent: Option<axum::Extension<crate::peer::AgentCaller>>, Json(req): Json<ComposeReq>) -> ApiResult {
    // Images alone are a note of them.
    let cmd = if req.text.trim().is_empty() && !req.images.is_empty() { crate::compose::Command::Note(String::new()) } else { crate::compose::parse(&req.text).map_err(bad)? };
    // Agents cannot run owner-only compose commands (`/decide`, `@agent`, `/task`).
    if agent.is_some() && matches!(cmd, crate::compose::Command::Decide { .. } | crate::compose::Command::Instruct { .. } | crate::compose::Command::Task { .. }) {
        return Err((StatusCode::FORBIDDEN, Json(json!({ "error": crate::peer::AGENT_OWNER_REPLY.trim_end_matches('.'), "code": "forbidden" }))));
    }
    // Every image checked before anything is kept or sent.
    let checked = crate::images::check(&shared.lock(), &req.images).map_err(bad)?;
    run_command_with(&shared, id, cmd, checked, agent.as_deref()).await
}

/// Carry out a composer command on a docket: what you typed, or a call's
/// proposal you applied (`crate::calls`).
async fn run_command(shared: &Shared, id: String, cmd: crate::compose::Command) -> ApiResult {
    run_command_with(shared, id, cmd, Vec::new(), None).await
}

/// Keep a command's images on the docket, as References, once the command
/// went through: one that's refused keeps nothing on the record.
fn keep_images(core: &mut crate::hub::Core, id: &str, who: &Who, images: &[crate::images::Shared]) -> Result<(), (StatusCode, Json<Value>)> {
    if images.is_empty() {
        return Ok(());
    }
    crate::images::keep(core, id, who, images).map_err(internal)
}

/// A prompt's images: kept like any others, unless you keep your prompts
/// private on this shared docket. Then they stay as private as the prompt:
/// written out here for the agent, and off the shared record.
fn keep_prompt_images(core: &mut crate::hub::Core, id: &str, images: &[crate::images::Shared]) -> Result<(), (StatusCode, Json<Value>)> {
    if crate::team::member::prompts_private(core, id) {
        return Ok(());
    }
    keep_images(core, id, &Who::Owner, images)
}

/// What's typed to an agent, with its images' paths.
fn with_images(shared: &Shared, id: &str, text: &str, images: &[crate::images::Shared]) -> String {
    if images.is_empty() {
        return text.to_string();
    }
    crate::images::with_block(text, &crate::images::block(&shared.lock(), id, images))
}

async fn run_command_with(shared: &Shared, id: String, cmd: crate::compose::Command, images: Vec<crate::images::Shared>, agent: Option<&crate::peer::AgentCaller>) -> ApiResult {
    use crate::compose::Command;
    if shared.lock().store.state(&id).map_err(internal)?.is_none() {
        return Err(fail(StatusCode::NOT_FOUND, format!("no docket {id}")));
    }
    let shown: Vec<Value> = images.iter().map(|k| json!({ "digest": k.digest, "name": k.name })).collect();
    let pinned = crate::images::digests(&images);
    let conflict = |e: anyhow::Error| fail(StatusCode::CONFLICT, format!("{e:#}"));
    match cmd {
        Command::Note(text) => {
            let body =
                if text.trim().is_empty() { format!("Shared {}", if images.len() == 1 { "an image".to_string() } else { format!("{} images", images.len()) }) } else { text };
            let mut core = shared.lock();
            let from = resolved_caller(&core, None, agent)?;
            let s = core.append_with(&id, "note", &from.who, Some(body), crate::images::data_of(&images), pinned).map_err(internal)?;
            keep_images(&mut core, &id, &from.who, &images)?;
            Ok(Json(json!({ "did": "note", "seq": s.seq, "images": shown })))
        }
        Command::Task { prompt } => {
            let prompt = with_images(shared, &id, &prompt, &images);
            keep_prompt_images(&mut shared.lock(), &id, &images)?;
            Ok(Json(json!({ "did": "task", "prompt": prompt, "images": shown })))
        }
        Command::Instruct { to, text } => {
            let targets: Vec<(String, String)> = {
                let core = shared.lock();
                let st = core.store.state(&id).map_err(internal)?.ok_or_else(|| fail(StatusCode::NOT_FOUND, format!("no docket {id}")))?;
                let me = core.team.as_ref().map(|t| t.config.handle.clone());
                let here: Vec<(String, Vec<String>, String)> = st
                    .own_agents_on(me.as_deref(), core.store.own())
                    .filter(|a| agents::docket_of(&core, &a.agent.block).as_deref() == Some(id.as_str()))
                    .filter_map(|a| {
                        let p = core.mirror.panes.get(&a.agent.block)?;
                        let names = crate::compose::names(&[&p.label, &a.agent.pane], a.role.as_deref(), &a.agent.app);
                        let shown = format!("{} ({})", names.first().map(|n| format!("@{n}")).unwrap_or_default(), crate::mirror::app_name(&a.agent.app));
                        Some((a.agent.block.clone(), names, shown))
                    })
                    .collect();
                // Agents another Mac's worker drives for it: by binding.
                let mut here = here;
                for (b, run) in crate::control::bindings::remote_agents(core.store.conn(), &id).map_err(internal)? {
                    let app = run.spec().map(|s| crate::control::store::word(&s.agent.app)).unwrap_or_default();
                    let role = (run.role_kind != crate::execution::spec::RoleKind::Agent).then(|| crate::control::store::word(&run.role_kind));
                    let names = crate::compose::names(&[&b.label], role.as_deref(), &app);
                    let shown = format!("{} ({})", names.first().map(|n| format!("@{n}")).unwrap_or_default(), crate::mirror::app_name(&app));
                    here.push((format!("{REMOTE}{}", b.binding_id), names, shown));
                }
                crate::compose::targets(&to, &here).map_err(conflict)?.into_iter().map(|(b, _, shown)| (b.clone(), shown.clone())).collect()
            };
            // Over the limit with its images' paths: refused below, before anything is kept.
            let here = with_images(shared, &id, &text, &images);
            let mut sent = Vec::new();
            for (block, shown) in targets {
                // A remote agent, by its binding: typed by its worker.
                let remote = block.strip_prefix(REMOTE).and_then(|b| crate::execution::ids::BindingId::parse(b).ok());
                // An agent on another machine can't open a path on this Mac: its images are named.
                let elsewhere = !images.is_empty() && (remote.is_some() || crate::hosts::elsewhere(&shared.lock(), &block).is_some());
                let text = if elsewhere { crate::images::with_block(&text, &crate::images::block_elsewhere(&images)) } else { here.clone() };
                let r = match remote {
                    Some(b) => {
                        let row = crate::control::store::binding(shared.lock().store.conn(), b).ok().flatten();
                        match row {
                            Some(row) => crate::control::bindings::send(shared, &row, &text, None).await.map(Json).map_err(|(s, v)| (s, Json(v))),
                            None => Err(fail(StatusCode::CONFLICT, "that agent's pane is gone")),
                        }
                    }
                    None => send_to(shared, id.clone(), SendReq { text, queue: true, block: Some(block), steer: false, nonce: None }).await,
                };
                sent.push(match r {
                    Ok(Json(v)) => json!({ "to": shown, "ok": true, "queued": v["queued"].is_number() }),
                    Err((_, Json(e))) => json!({ "to": shown, "ok": false, "error": e["error"] }),
                });
            }
            if sent.iter().all(|x| x["ok"] == false) {
                let why: Vec<String> = sent.iter().map(|x| format!("{}: {}", x["to"].as_str().unwrap_or(""), x["error"].as_str().unwrap_or(""))).collect();
                return Err(fail(StatusCode::CONFLICT, why.join("; ")));
            }
            keep_prompt_images(&mut shared.lock(), &id, &images)?;
            Ok(Json(json!({ "did": "instructed", "sent": sent, "images": shown })))
        }
        Command::Ask { question, options } => {
            let mut core = shared.lock();
            let from = resolved_caller(&core, None, agent)?;
            // A short question is its own subject line.
            let subject = (!question.contains('\n') && question.len() <= crate::compose::MAX_SUBJECT).then(|| question.clone());
            let m = crate::messages::send_with(&mut core, &from, &format!("@{id}"), subject, &question, options, crate::images::data_of(&images)).map_err(conflict)?;
            keep_images(&mut core, &id, &from.who, &images)?;
            Ok(Json(json!({ "did": "asked", "message": m.id, "options": m.options, "images": shown })))
        }
        Command::Decide { key, subject, choice, text } => {
            let (out, restand) = {
                let mut core = shared.lock();
                let ds = crate::decisions::of_stored(&core.store.entries(&id).map_err(internal)?);
                let found = crate::compose::question_for(&ds, key.as_deref(), subject.as_deref());
                if let Some(q) = found
                    && let Some(m) = question_message(&core, &id, q).map_err(internal)?
                {
                    // Your answer to it: by its key, the words after the key.
                    let by_key = key.as_deref() == Some(q.key.as_str());
                    let answer = if by_key { text.strip_prefix(q.key.as_str()).unwrap_or(&text).trim().to_string() } else { choice.clone() };
                    let qkey = q.key.clone();
                    let me = crate::messages::caller(&core, None);
                    // Its images on the answer's entry: each hub writes them out as it delivers it.
                    let r = crate::messages::reply_with(&mut core, &me, m.id, &answer, None, crate::images::data_of(&images)).map_err(conflict)?;
                    keep_images(&mut core, &id, &Who::Owner, &images)?;
                    // A question you put to several agents: the others hear the answer too.
                    let mut told = Vec::new();
                    if m.from_addr == crate::messages::ME
                        && let (Some(seq), Some(entry)) = (r.seq, r.entry.clone())
                    {
                        let line = format!("Answered on {id}: {}: {}", q.question, r.choice.as_deref().unwrap_or(&answer));
                        told = crate::messages::tell(&mut core, &id, &line, &line, seq, &entry, r.to_block.as_deref()).unwrap_or_else(|e| {
                            say!("couldn't tell {id}'s agents the answer: {e:#}");
                            Vec::new()
                        });
                    }
                    return Ok(Json(json!({ "did": "answered", "key": qkey, "message": r.id, "choice": r.choice, "told": told })));
                }
                if let Some(k) = key.as_deref().filter(|_| found.is_none()) {
                    return Err(fail(
                        StatusCode::BAD_REQUEST,
                        format!("no question on {id} is {k}: Decisions lists them (a Build's are D1, D2…). For a decision of your own, write /decide Subject: answer"),
                    ));
                }
                if let Some(q) = found.filter(|q| key.as_deref() == Some(q.key.as_str())) {
                    return Err(fail(StatusCode::CONFLICT, format!("{} was between agents, not to or from you", q.key)));
                }
                let okey = crate::decisions::own_key(subject.as_deref().unwrap_or(&choice));
                // Decided again: a rule that stood for it in a repo's notes is replaced.
                let restand = ds.iter().find(|x| x.key == okey).filter(|x| x.answer.as_deref() != Some(choice.as_str())).and_then(|x| x.standing.clone()).is_some();
                let mut data = json!({ "via": "composer", "subject": subject, "choice": choice });
                if !images.is_empty() {
                    data["images"] = json!(images);
                }
                let s = core.append_with(&id, "decision", &Who::Owner, Some(text), data, pinned).map_err(internal)?;
                keep_images(&mut core, &id, &Who::Owner, &images)?;
                let line = match &subject {
                    Some(sub) => format!("Decided on {id}: {sub}: {choice}"),
                    None => format!("Decided on {id}: {choice}"),
                };
                let body = format!("{line}\n\n{}", crate::messages::DECIDED_TAIL);
                // It's on the record already: telling the agents never undoes it.
                let told = crate::messages::tell(&mut core, &id, &format!("Decided: {}", subject.as_deref().unwrap_or(&choice)), &body, s.seq, &s.id, None).unwrap_or_else(|e| {
                    say!("couldn't tell {id}'s agents of the decision: {e:#}");
                    Vec::new()
                });
                (json!({ "did": "decided", "key": okey, "seq": s.seq, "told": told }), restand.then_some(okey))
            };
            let mut out = out;
            if let Some(k) = restand {
                let s_c = shared.clone();
                let id_c = id.clone();
                match tokio::task::spawn_blocking(move || make_standing(&s_c, &id_c, &k)).await {
                    Ok(Ok(v)) => out["standing"] = v["repo"].clone(),
                    Ok(Err((_, Json(e)))) => out["standing_error"] = e["error"].clone(),
                    Err(e) => out["standing_error"] = json!(format!("{e}")),
                }
            }
            Ok(Json(out))
        }
    }
}

#[derive(Deserialize)]
struct CallReq {
    /// The docket the call was on; none for a call of its own.
    #[serde(default)]
    docket: Option<String>,
    #[serde(default)]
    title: Option<String>,
    transcript: String,
}

/// A new call: its transcript kept on its docket (or a docket of its own),
/// and the Listener reading it (`crate::calls`).
async fn call_add(State(shared): State<Shared>, Json(req): Json<CallReq>) -> ApiResult {
    let docket = req.docket.as_deref().map(str::trim).filter(|d| !d.is_empty()).map(str::to_ascii_uppercase);
    let (id, call) = crate::calls::add(&mut shared.lock(), docket.as_deref(), req.title.as_deref(), &req.transcript).map_err(bad)?;
    listen_in_background(&shared, &id, call);
    Ok(Json(json!({ "docket": id, "call": call })))
}

fn listen_in_background(shared: &Shared, id: &str, call: i64) {
    let (sh, id) = (shared.clone(), id.to_string());
    tokio::spawn(async move {
        if let Err(e) = crate::calls::listen(sh, id.clone(), call).await {
            say!("the Listener couldn't read {id}'s call {call}: {e:#}");
        }
    });
}

/// Read a call again: after a failure, or with its docket as it is now.
async fn call_listen(State(shared): State<Shared>, Path((id, call)): Path<(String, i64)>) -> ApiResult {
    {
        let core = shared.lock();
        let st = core.store.state(&id).map_err(internal)?.ok_or_else(|| fail(StatusCode::NOT_FOUND, format!("no docket {id}")))?;
        own_calls(&core, &id, &st)?;
        crate::calls::transcript(&core, &id, call).map_err(|e| fail(StatusCode::NOT_FOUND, format!("{e:#}")))?;
    }
    if crate::calls::is_listening(&id, call) {
        return Err(fail(StatusCode::CONFLICT, "the Listener is reading that call already"));
    }
    listen_in_background(&shared, &id, call);
    Ok(Json(json!({ "listening": true })))
}

#[derive(Deserialize)]
struct ProposalAct {
    /// `apply` or `ignore`.
    action: String,
    /// Fields you changed before applying: docket, subject, choice,
    /// question, options, text, title, intent.
    #[serde(default)]
    edit: Option<Value>,
}

/// Calls are kept on your own dockets, never one shared with a team: its
/// record goes to the workspace.
fn own_calls(core: &crate::hub::Core, id: &str, st: &crate::record::fold::DocketState) -> Result<(), (StatusCode, Json<Value>)> {
    if st.shared_as.is_some() || !crate::identity::is_fleet(id) {
        return Err(fail(StatusCode::BAD_REQUEST, format!("{id} is shared with your team: calls stay on your own dockets")));
    }
    if !core.fleet.owns(id) {
        return Err(fail(StatusCode::BAD_REQUEST, format!("{id} is another Mac's: calls stay on this Mac's own dockets")));
    }
    Ok(())
}

/// One answer at a time, so a proposal is never applied twice.
fn proposal_turn() -> &'static tokio::sync::Mutex<()> {
    static T: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    T.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Apply a call's proposal (as edited), or ignore it. Applying goes through
/// the composer's own paths, and the outcome goes on the record of the
/// docket that keeps the call.
async fn call_proposal(State(shared): State<Shared>, Path((id, n)): Path<(String, usize)>, Json(req): Json<ProposalAct>) -> ApiResult {
    use crate::compose::Command;
    let _turn = proposal_turn().lock().await;
    let (p, scope, transcript, versions) = {
        let core = shared.lock();
        let st = core.store.state(&id).map_err(internal)?.ok_or_else(|| fail(StatusCode::NOT_FOUND, format!("no docket {id}")))?;
        own_calls(&core, &id, &st)?;
        let numbered: Vec<(i64, record::Entry)> = core.store.entries(&id).map_err(internal)?.iter().filter_map(|s| Some((s.seq, s.entry().ok()?))).collect();
        let (p, done) = crate::calls::proposal(&numbered, n).ok_or_else(|| fail(StatusCode::NOT_FOUND, format!("{id} has no proposal {n}")))?;
        if let Some(d) = done {
            return Err(fail(StatusCode::CONFLICT, format!("#{n} was {d} already")));
        }
        let open: Vec<String> = core
            .store
            .states()
            .map_err(internal)?
            .into_iter()
            .filter(|s| s.is_open() && s.protocol != crate::calls::PROTOCOL && core.writable(&s.id))
            .map(|s| s.id.clone())
            .collect();
        let focus = (st.protocol != crate::calls::PROTOCOL).then(|| id.clone());
        let call = p["call"].as_i64().unwrap_or_default();
        let transcript = crate::calls::transcript(&core, &id, call).map_err(internal)?;
        let intent = st.intent.as_ref().filter(|_| focus.is_some()).map(|i| i.body.clone());
        (p, crate::calls::Scope { focus, open, intent }, transcript, st.intent_versions)
    };
    match req.action.as_str() {
        "ignore" => {
            let s = shared.lock().append(&id, "decision", &Who::Owner, Some(format!("Ignored #{n}")), json!({ "proposal": n, "choice": "Ignore" })).map_err(internal)?;
            return Ok(Json(json!({ "ignored": n, "seq": s.seq })));
        }
        "apply" => {}
        other => return Err(fail(StatusCode::BAD_REQUEST, format!("apply or ignore, not {other}"))),
    }
    // What you changed, over what was proposed, checked the same way; too
    // long is said, not cut.
    let limits = [("subject", 200), ("choice", 500), ("question", 1000), ("text", 4000), ("title", 120), ("intent", crate::calls::MAX_INTENT)];
    for (k, max) in limits {
        if req.edit.as_ref().and_then(|e| e[k].as_str()).is_some_and(|x| x.trim().chars().count() > max) {
            return Err(fail(StatusCode::BAD_REQUEST, format!("the {k} is at most {max} characters")));
        }
    }
    if let Some(o) = req.edit.as_ref().and_then(|e| e["options"].as_array())
        && (o.len() > 6 || o.iter().any(|x| x.as_str().is_some_and(|x| x.trim().chars().count() > 80)))
    {
        return Err(fail(StatusCode::BAD_REQUEST, "at most 6 options, each at most 80 characters"));
    }
    let mut v = p.clone();
    let mut edited = serde_json::Map::new();
    for k in ["docket", "subject", "choice", "question", "options", "text", "title", "intent"] {
        if let Some(x) = req.edit.as_ref().and_then(|e| e.get(k))
            && *x != p[k]
        {
            v[k] = x.clone();
            edited.insert(k.into(), x.clone());
        }
    }
    let call = p["call"].as_i64().unwrap_or_default();
    let mut q = crate::calls::Proposal::from_value(&v, n, call, &transcript, &scope).map_err(|e| fail(StatusCode::BAD_REQUEST, e))?;
    if q.kind != "task" && q.docket.is_none() && v["docket"].as_str().is_some_and(|d| !d.trim().is_empty()) {
        return Err(fail(StatusCode::BAD_REQUEST, format!("{} isn't an open docket", v["docket"].as_str().unwrap_or(""))));
    }
    // A docket you cleared in Edit is one to pick, not the call's own.
    if q.kind != "task" && q.kind != "intent" && edited.get("docket").is_some_and(|d| d.as_str().is_none_or(|d| d.trim().is_empty())) {
        return Err(fail(StatusCode::BAD_REQUEST, "pick the docket it's for"));
    }
    // An intent you wrote is yours, as you wrote it: only the Listener's is made inert.
    let mine = edited.get("intent").and_then(Value::as_str).map(|s| s.trim().to_string());
    if q.kind == "intent"
        && let Some(m) = &mine
    {
        if m.is_empty() {
            return Err(fail(StatusCode::BAD_REQUEST, "an intent change with no intent"));
        }
        q.intent = Some(m.clone());
    }
    let need = |what: &str| fail(StatusCode::BAD_REQUEST, format!("pick the docket {what} is for"));
    let result: Value = match q.kind.as_str() {
        "intent" => {
            let d = q.docket.clone().ok_or_else(|| need("this intent"))?;
            let body = q.intent.clone().unwrap_or_default();
            // The version this replaces: the one the call was read against, or,
            // edited, the one you edited against. Moved since, it says so
            // rather than write over what changed.
            let against = if mine.is_some() { req.edit.as_ref().and_then(|e| e["version"].as_u64()).and_then(|v| u32::try_from(v).ok()) } else { q.base };
            let mut core = shared.lock();
            let now_v = core.store.state(&d).map_err(internal)?.map(|s| s.intent_versions).unwrap_or_default();
            if against != Some(now_v) || now_v != versions {
                let how = if mine.is_some() { "while you edited" } else { "since the call was read: Listen again, or Edit this one" };
                return Err(fail(StatusCode::CONFLICT, format!("{d}'s intent changed {how}")));
            }
            let now = core.store.state(&d).map_err(internal)?.and_then(|s| s.intent.map(|i| i.body));
            if now.as_deref().map(str::trim) == Some(body.trim()) {
                return Err(fail(StatusCode::CONFLICT, "that's the intent already"));
            }
            if !crate::team::member::may(&core, &d, "intent") {
                return Err(fail(StatusCode::FORBIDDEN, format!("only an owner (or their agents) changes {d}'s intent")));
            }
            // As `set_intent` saves one: its images pinned by its entry, then kept.
            let body = crate::images::without_files(&body, &core.images_dir);
            let found = crate::images::intent_images(&core, &body).map_err(bad)?;
            let s = core.append_with(&d, "intent", &Who::Owner, Some(body), json!({ "source": "person", "call": call, "proposal": n }), found.digests()).map_err(internal)?;
            crate::images::keep_intent(&mut core, &d, &Who::Owner, found).map_err(internal)?;
            json!({ "docket": d, "did": "intent", "seq": s.seq })
        }
        "decide" => {
            let d = q.docket.clone().ok_or_else(|| need("this decision"))?;
            let choice = q.choice.clone().unwrap_or_default();
            let text = match &q.subject {
                Some(s) => format!("{s}: {choice}"),
                None => choice.clone(),
            };
            let Json(r) = run_command(&shared, d.clone(), Command::Decide { key: None, subject: q.subject.clone(), choice, text }).await?;
            json!({ "docket": d, "did": r["did"], "seq": r["seq"], "key": r["key"], "told": r["told"] })
        }
        "instruct" => {
            let d = q.docket.clone().ok_or_else(|| need("this instruction"))?;
            let Json(r) = run_command(&shared, d.clone(), Command::Instruct { to: "all".into(), text: q.text.clone().unwrap_or_default() }).await?;
            json!({ "docket": d, "did": r["did"], "sent": r["sent"] })
        }
        "ask" => {
            let d = q.docket.clone().ok_or_else(|| need("this question"))?;
            let Json(r) = run_command(&shared, d.clone(), Command::Ask { question: q.question.clone().unwrap_or_default(), options: q.options.clone() }).await?;
            json!({ "docket": d, "did": r["did"], "message": r["message"] })
        }
        _ => {
            let mut core = shared.lock();
            let title = q.title.clone().unwrap_or_default();
            let d = core.open(&Who::Owner, &title, json!({ "protocol": "none", "title_source": "person" })).map_err(internal)?;
            let mut body = q.intent.clone().unwrap_or_else(|| title.clone());
            if !q.quote.is_empty() {
                body.push_str(&format!("\n\n> {}\n\nFrom a call on {id}.", q.quote.lines().collect::<Vec<_>>().join(" ")));
            }
            let s = core.append(&d, "intent", &Who::Owner, Some(body), json!({ "source": "person", "call": call, "from": id, "proposal": n })).map_err(internal)?;
            json!({ "docket": d, "did": "opened", "seq": s.seq })
        }
    };
    let summary = q.summary();
    let edited = (!edited.is_empty()).then_some(Value::Object(edited));
    let s = shared
        .lock()
        .append(&id, "decision", &Who::Owner, Some(format!("Applied #{n}: {summary}")), json!({ "proposal": n, "choice": "Apply", "applied": result, "edited": edited }))
        .map_err(internal)?;
    Ok(Json(json!({ "applied": n, "seq": s.seq, "result": result })))
}

/// Approve or deny the prompt on a docket's agent: here, or on the Mac whose
/// docket it is, by its hub, when it takes answers from this one.
async fn approve(State(shared): State<Shared>, Path(id): Path<String>, Json(seen): Json<crate::approve::Seen>) -> ApiResult {
    answer_prompt(&shared, &id, true, seen).await
}

async fn deny(State(shared): State<Shared>, Path(id): Path<String>, Json(seen): Json<crate::approve::Seen>) -> ApiResult {
    answer_prompt(&shared, &id, false, seen).await
}

async fn answer_prompt(shared: &Shared, id: &str, approve: bool, seen: crate::approve::Seen) -> ApiResult {
    crate::approve::answer(shared, id, approve, &seen).await.map(Json).map_err(|e| fail(StatusCode::CONFLICT, format!("{e:#}")))
}

/// The question picker on a docket's agent, read off its screen now.
async fn picker_now(State(shared): State<Shared>, Path(id): Path<String>, axum::extract::Query(q): axum::extract::Query<PaneQuery>) -> ApiResult {
    let remote = crate::control::bindings::remote_on(&shared.lock(), &id, q.block.as_deref()).map_err(|e| fail(StatusCode::CONFLICT, e))?;
    if let Some(b) = remote {
        return crate::control::bindings::read_picker(&shared, b.binding_id).await.map(Json).map_err(api_err);
    }
    crate::picker::current(&shared, &id, q.block.as_deref()).await.map(Json).map_err(|e| fail(StatusCode::CONFLICT, format!("{e:#}")))
}

/// Answer it: an option, Next, or Back, checked against the pane now.
async fn pick(State(shared): State<Shared>, Path(id): Path<String>, Json(act): Json<crate::picker::Act>) -> ApiResult {
    let remote = crate::control::bindings::remote_on(&shared.lock(), &id, act.block.as_deref()).map_err(|e| fail(StatusCode::CONFLICT, e))?;
    if let Some(b) = remote {
        return crate::control::bindings::pick(&shared, b.binding_id, &act).await.map(Json).map_err(api_err);
    }
    crate::picker::answer(&shared, &id, &act).await.map(Json).map_err(|e| fail(StatusCode::CONFLICT, format!("{e:#}")))
}

async fn export(State(shared): State<Shared>, Path(id): Path<String>) -> Response {
    let core = shared.lock();
    match export_lines(&core, &id) {
        Ok(text) => ([(header::CONTENT_TYPE, "application/x-ndjson")], text).into_response(),
        Err(e) => (StatusCode::NOT_FOUND, format!("{e:#}")).into_response(),
    }
}

/// A docket as JSON lines: a header with the keys it uses, then each entry.
/// Emits `"record/v1"` when all exported keys are legacy Ed25519 and `"record/v2"`
/// (with `"alg"` and base64 `"pub"` on PQ keys) when any exported key is ML-DSA-65.
pub fn export_lines(core: &crate::hub::Core, id: &str) -> Result<String> {
    let entries = core.store.entries(id)?;
    anyhow::ensure!(!entries.is_empty(), "no docket {id}");
    let rows: std::collections::BTreeMap<String, crate::store::KeyRow> = core.store.key_rows()?.into_iter().map(|r| (r.keyid.clone(), r)).collect();
    let used: std::collections::BTreeSet<String> = entries.iter().filter_map(record::Stored::keyid).collect();
    let mut has_pq = false;
    let mut keys: Vec<Value> = Vec::new();
    for k in &used {
        let alg = crate::crypto::Algorithm::from_keyid(k);
        let row = rows.get(k);
        let team_info = core.team.as_ref().and_then(|t| t.roster.keys.get(k));
        let name = row.map(|r| r.name.clone()).or_else(|| team_info.map(|i| i.name.clone()));
        if alg == Some(crate::crypto::Algorithm::MlDsa65) {
            has_pq = true;
            let pubkey = row
                .and_then(|r| r.pubkey.clone())
                .or_else(|| team_info.and_then(|i| i.pubkey.clone()))
                .or_else(|| core.keys.iter().find(|key| key.keyid() == *k).and_then(crate::record::Key::pubkey_base64));
            keys.push(json!({ "keyid": k, "name": name, "alg": "mldsa65", "pub": pubkey }));
        } else {
            keys.push(json!({ "keyid": k, "name": name }));
        }
    }
    let version = if has_pq { "record/v2" } else { "record/v1" };
    let mut out = json!({ "wheelhouse": version, "docket": id, "keys": keys }).to_string();
    out.push('\n');
    for s in entries {
        out.push_str(&json!({ "seq": s.seq, "id": s.id, "chain": s.chain, "envelope": s.envelope }).to_string());
        out.push('\n');
    }
    Ok(out)
}

#[derive(Deserialize)]
struct IntentReq {
    #[serde(default)]
    body: String,
    #[serde(default)]
    block: Option<String>,
    /// Take the linked issue's description as the intent again; from then on
    /// it follows Linear.
    #[serde(default)]
    take_linear: bool,
}

/// A new version of the docket's intent: yours, or an agent's from its pane.
async fn set_intent(State(shared): State<Shared>, Path(id): Path<String>, agent: Option<axum::Extension<crate::peer::AgentCaller>>, Json(req): Json<IntentReq>) -> ApiResult {
    let mut core = shared.lock();
    let agent = agent.as_deref();
    let from = resolved_caller(&core, req.block.as_deref(), agent)?;
    let st = core.store.state(&id).map_err(internal)?.ok_or_else(|| fail(StatusCode::NOT_FOUND, format!("no docket {id}")))?;
    if req.take_linear {
        let l = st.linear.clone().ok_or_else(|| fail(StatusCode::CONFLICT, format!("{id} has no Linear issue")))?;
        let body = l.description.clone().unwrap_or_default();
        let taken_by = if agent.is_some() { from.addr } else { core.owner.clone() };
        let s =
            core.append(&id, "intent", &Who::Hub, Some(body), json!({ "source": "linear", "key": l.key, "updated_at": l.updated_at, "taken_by": taken_by })).map_err(internal)?;
        return Ok(Json(json!({ "seq": s.seq })));
    }
    // Saved back from a brief: without the files it put beside the images' links.
    let body = crate::images::without_files(req.body.trim_end(), &core.images_dir);
    if st.intent.as_ref().is_some_and(|t| t.body == body) {
        return Ok(Json(json!({ "unchanged": true })));
    }
    // Refused before anything's written: on a shared docket, only owners change it.
    if !crate::team::member::may(&core, &id, "intent") {
        return Err(fail(StatusCode::FORBIDDEN, format!("only an owner (or their agents) changes {id}'s intent")));
    }
    let source = if matches!(from.who, Who::Agent { .. }) { "agent" } else { "person" };
    let who = from.who;
    // Its images: every one checked, pinned by the intent's entry, then kept
    // once the intent is on the record (a refused intent keeps none).
    let found = crate::images::intent_images(&core, &body).map_err(bad)?;
    let s = core.append_with(&id, "intent", &who, Some(body), json!({ "source": source }), found.digests()).map_err(internal)?;
    crate::images::keep_intent(&mut core, &id, &who, found).map_err(internal)?;
    Ok(Json(json!({ "seq": s.seq })))
}

#[derive(Deserialize)]
struct LinearKey {
    key: String,
}

fn linear_error(e: anyhow::Error) -> (StatusCode, Json<Value>) {
    let msg = format!("{e:#}");
    let status = if msg.contains("wh setup-linear") { StatusCode::PRECONDITION_REQUIRED } else { StatusCode::BAD_GATEWAY };
    (status, Json(json!({ "error": msg, "setup": status == StatusCode::PRECONDITION_REQUIRED })))
}

/// A new docket from a Linear issue: its title, its link, its description as
/// the intent, and its comments on the thread.
async fn from_linear(State(shared): State<Shared>, Json(req): Json<LinearKey>) -> ApiResult {
    let issue = crate::linear::issue(req.key.trim()).await.map_err(linear_error)?;
    let mut core = shared.lock();
    if let Some(d) = crate::linear::docket_of_issue(&core, &issue.identifier).map_err(internal)? {
        return Ok(Json(json!({ "docket": d, "existing": true })));
    }
    let id = core.open(&Who::Owner, &issue.title, json!({ "protocol": "none", "title_source": "linear", "linear": issue.identifier })).map_err(internal)?;
    crate::linear::link(&mut core, &id, &issue, &Who::Owner).map_err(internal)?;
    Ok(Json(json!({ "docket": id })))
}

async fn link_linear(State(shared): State<Shared>, Path(id): Path<String>, Json(req): Json<LinearKey>) -> ApiResult {
    let issue = crate::linear::issue(req.key.trim()).await.map_err(linear_error)?;
    let mut core = shared.lock();
    let st = core.store.state(&id).map_err(internal)?.ok_or_else(|| fail(StatusCode::NOT_FOUND, format!("no docket {id}")))?;
    if st.linear.as_ref().is_some_and(|l| l.key == issue.identifier) {
        return Ok(Json(json!({ "unchanged": true })));
    }
    crate::linear::link(&mut core, &id, &issue, &Who::Owner).map_err(internal)?;
    Ok(Json(json!({ "linked": issue.identifier })))
}

#[derive(Deserialize)]
struct Search {
    #[serde(default)]
    q: String,
}

async fn linear_search(axum::extract::Query(s): axum::extract::Query<Search>) -> ApiResult {
    let issues = crate::linear::search(&s.q).await.map_err(linear_error)?;
    Ok(Json(json!({ "issues": issues })))
}

async fn brief_of(State(shared): State<Shared>, Path(id): Path<String>, axum::extract::Query(q): axum::extract::Query<PaneQuery>) -> Response {
    let core = shared.lock();
    match crate::brief::brief(&core, &id, q.block.as_deref()) {
        Ok(t) => ([(header::CONTENT_TYPE, "text/markdown; charset=utf-8")], t).into_response(),
        Err(e) => (StatusCode::NOT_FOUND, format!("{e:#}")).into_response(),
    }
}

#[derive(Deserialize)]
struct PaneQ {
    block: String,
}

/// The brief for the docket a pane is on: what `wh brief` runs from an agent.
async fn brief_of_pane(State(shared): State<Shared>, axum::extract::Query(q): axum::extract::Query<PaneQ>) -> Response {
    let core = shared.lock();
    let Some(id) = agents::docket_of(&core, &q.block) else {
        return (StatusCode::NOT_FOUND, "this pane isn't on a docket: name one, as wh brief D-12").into_response();
    };
    match crate::brief::brief(&core, &id, Some(&q.block)) {
        Ok(t) => ([(header::CONTENT_TYPE, "text/markdown; charset=utf-8")], t).into_response(),
        Err(e) => (StatusCode::NOT_FOUND, format!("{e:#}")).into_response(),
    }
}

// ---- messages ----

#[derive(Deserialize)]
struct SendMsg {
    to: String,
    body: String,
    #[serde(default)]
    subject: Option<String>,
    #[serde(default)]
    options: Vec<String>,
    #[serde(default)]
    block: Option<String>,
}

fn bad(e: anyhow::Error) -> (StatusCode, Json<Value>) {
    fail(StatusCode::BAD_REQUEST, format!("{e:#}"))
}

async fn messages_send(State(shared): State<Shared>, agent: Option<axum::Extension<crate::peer::AgentCaller>>, Json(req): Json<SendMsg>) -> ApiResult {
    let agent = agent.as_deref();
    let mut core = shared.lock();
    let from = resolved_caller(&core, req.block.as_deref(), agent)?;
    let m = crate::messages::send(&mut core, &from, &req.to, req.subject, &req.body, req.options).map_err(bad)?;
    Ok(Json(crate::messages::view(&core, &m)))
}

#[derive(Deserialize)]
struct ReplyMsg {
    #[serde(default)]
    body: String,
    #[serde(default)]
    choice: Option<String>,
    #[serde(default)]
    block: Option<String>,
}

async fn messages_reply(State(shared): State<Shared>, Path(n): Path<i64>, agent: Option<axum::Extension<crate::peer::AgentCaller>>, Json(req): Json<ReplyMsg>) -> ApiResult {
    let agent = agent.as_deref();
    let mut core = shared.lock();
    if agent.is_some() && core.store.message(n).map_err(internal)?.is_some_and(|m| m.to_addr == crate::messages::ME) {
        return Err(fail(StatusCode::FORBIDDEN, crate::peer::AGENT_OWNER_REPLY.trim_end_matches('.')));
    }
    let from = resolved_caller(&core, req.block.as_deref(), agent)?;
    let m = crate::messages::reply(&mut core, &from, n, &req.body, req.choice.as_deref()).map_err(bad)?;
    Ok(Json(crate::messages::view(&core, &m)))
}

#[derive(Deserialize)]
struct PaneQuery {
    #[serde(default)]
    block: Option<String>,
}

async fn messages_list(State(shared): State<Shared>, axum::extract::Query(q): axum::extract::Query<PaneQuery>) -> ApiResult {
    let core = shared.lock();
    let who = crate::messages::caller(&core, q.block.as_deref());
    let list = crate::messages::inbox(&core, &who).map_err(internal)?;
    Ok(Json(json!(list.iter().map(|m| crate::messages::view(&core, m)).collect::<Vec<_>>())))
}

async fn messages_read(State(shared): State<Shared>, Path(n): Path<i64>, axum::extract::Query(q): axum::extract::Query<PaneQuery>) -> ApiResult {
    let mut core = shared.lock();
    let who = crate::messages::caller(&core, q.block.as_deref());
    let m = crate::messages::read(&mut core, &who, n).map_err(bad)?;
    let mut v = crate::messages::view(&core, &m);
    if let Some(b) = crate::messages::images_of(&core, &m) {
        v["images"] = json!(b);
    }
    Ok(Json(v))
}

#[derive(Deserialize)]
struct TrafficQ {
    #[serde(default)]
    window: Option<u64>,
    #[serde(default)]
    after: Option<String>,
}

/// The Traffic view's read: messages and queued prompts in a window, or
/// what changed since a cursor. Read-only (src/traffic.rs).
async fn traffic(State(shared): State<Shared>, axum::extract::Query(q): axum::extract::Query<TrafficQ>) -> ApiResult {
    let after = q.after.as_deref().map(crate::traffic::cursor).transpose().map_err(bad)?;
    let core = shared.lock();
    crate::traffic::traffic(&core, crate::traffic::window(q.window), after.as_deref()).map(Json).map_err(internal)
}

/// One message's or queued prompt's whole text, marking nothing read.
async fn traffic_one(State(shared): State<Shared>, Path((kind, n)): Path<(String, i64)>) -> ApiResult {
    if kind != "messages" && kind != "prompts" {
        return Err(fail(StatusCode::NOT_FOUND, format!("there's no {kind} in traffic")));
    }
    let core = shared.lock();
    match crate::traffic::one(&core, &kind, n).map_err(internal)? {
        Some(v) => Ok(Json(v)),
        None => Err(fail(StatusCode::NOT_FOUND, format!("no {} #{n}", if kind == "messages" { "message" } else { "queued prompt" }))),
    }
}

async fn messages_done(State(shared): State<Shared>, Path(n): Path<i64>, agent: Option<axum::Extension<crate::peer::AgentCaller>>) -> ApiResult {
    let mut core = shared.lock();
    if let Some(a) = agent.as_deref() {
        let from = resolved_caller(&core, None, Some(a))?;
        let Some(msg) = core.store.message(n).map_err(internal)? else {
            return Err(fail(StatusCode::NOT_FOUND, format!("no message #{n}")));
        };
        if msg.to_addr == crate::messages::ME {
            return Err(fail(StatusCode::FORBIDDEN, crate::peer::AGENT_OWNER_REPLY.trim_end_matches('.')));
        }
        let is_to = msg.to_block.as_deref() == from.block.as_deref() || msg.to_addr == from.addr;
        let is_from = msg.from_block.as_deref() == from.block.as_deref() || msg.from_addr == from.addr;
        if !(is_to || is_from) {
            return Err(fail(StatusCode::FORBIDDEN, "an agent can close only its own messages"));
        }
    }
    core.store.set_message_status(n, "done", None).map_err(internal)?;
    core.live_changed();
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct WaitQ {
    #[serde(default)]
    block: Option<String>,
    #[serde(default)]
    thread: Option<i64>,
    #[serde(default)]
    timeout: Option<u64>,
}

/// Wait for a message to this pane (or a reply in one thread), up to a timeout.
async fn messages_wait(State(shared): State<Shared>, axum::extract::Query(q): axum::extract::Query<WaitQ>) -> ApiResult {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(q.timeout.unwrap_or(300).min(900));
    let mut rx = shared.lock().events.subscribe();
    let pending = |core: &crate::hub::Core| -> Option<crate::store::Message> {
        let who = crate::messages::caller(core, q.block.as_deref());
        let list = crate::messages::inbox(core, &who).ok()?;
        list.into_iter().find(|m| q.thread.is_none_or(|t| m.reply_to == Some(t) || m.id == t))
    };
    loop {
        {
            let mut core = shared.lock();
            if let Some(m) = pending(&core) {
                let who = crate::messages::caller(&core, q.block.as_deref());
                let m = crate::messages::read(&mut core, &who, m.id).map_err(bad)?;
                return Ok(Json(crate::messages::view(&core, &m)));
            }
        }
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Err(_) => return Err(fail(StatusCode::REQUEST_TIMEOUT, "nothing came before the timeout")),
            Ok(_) => continue,
        }
    }
}

#[derive(Deserialize)]
struct NameReq {
    block: String,
    name: String,
}

#[derive(Deserialize)]
struct JoinReq {
    block: String,
    docket: String,
    #[serde(default)]
    role: Option<String>,
}

/// An agent already running joins a docket, beside the agents on it. It
/// attaches, never allocates: a pane a dispatched
/// run holds is refused with its code, `binding_managed`.
async fn join_docket(State(shared): State<Shared>, Json(req): Json<JoinReq>) -> ApiResult {
    let mut core = shared.lock();
    let role = req.role.as_deref().map(str::trim).filter(|r| !r.is_empty());
    agents::join(&mut core, &req.block, req.docket.trim(), role).map(Json).map_err(|e| match e.downcast_ref::<crate::control::agent_tx::Managed>() {
        Some(m) => (StatusCode::CONFLICT, Json(json!({ "error": m.0, "code": "binding_managed" }))),
        None => fail(StatusCode::CONFLICT, format!("{e:#}")),
    })
}

#[derive(Deserialize)]
struct LeaveReq {
    block: String,
    #[serde(default)]
    reason: Option<String>,
}

/// The pane leaves its docket; the agents still on it keep it.
async fn leave_docket(State(shared): State<Shared>, Json(req): Json<LeaveReq>) -> ApiResult {
    let mut core = shared.lock();
    agents::leave(&mut core, &req.block, req.reason.as_deref()).map(Json).map_err(|e| fail(StatusCode::CONFLICT, format!("{e:#}")))
}

/// Name a pane, so others can reach it by that name.
async fn pane_name(State(shared): State<Shared>, Json(req): Json<NameReq>) -> ApiResult {
    let name = req.name.trim().to_string();
    // A name goes into message headers pasted into other agents' panes, and
    // onto a runtime's command line: letters, digits, `.`, `_` and `-`, not leading.
    let ok = !name.is_empty() && name.len() <= 40 && !name.starts_with(['-', '.']) && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !ok {
        return Err(fail(StatusCode::BAD_REQUEST, "a name is one word of letters, digits, '.', '_' or '-', up to 40, not starting with '-' or '.'"));
    }
    let session = {
        let core = shared.lock();
        // A pane this Mac's worker holds for another control plane keeps the
        // name its run gave it.
        if let Some(why) = agents::elsewhere_refusal(&core, &req.block) {
            return Err((StatusCode::CONFLICT, Json(json!({ "error": why, "code": "binding_managed" }))));
        }
        core.mirror.panes.get(&req.block).map(|p| p.session_id.clone()).ok_or_else(|| fail(StatusCode::NOT_FOUND, "that pane isn't open"))?
    };
    crate::runtime::for_id(&req.block).rename(&session, &req.block, &name).await.map_err(internal)?;
    let mut core = shared.lock();
    if let Some(p) = core.mirror.panes.get_mut(&req.block) {
        p.label = name.clone();
    }
    let addr = core.mirror.panes.get(&req.block).map(|p| crate::messages::addr_of(&core, p)).unwrap_or(name);
    Ok(Json(json!({ "addr": addr })))
}

async fn whoami(State(shared): State<Shared>, axum::extract::Query(q): axum::extract::Query<PaneQuery>) -> ApiResult {
    let core = shared.lock();
    let who = crate::messages::caller(&core, q.block.as_deref());
    let docket = who.block.as_deref().and_then(|b| agents::docket_of(&core, b));
    Ok(Json(json!({ "addr": who.addr, "docket": docket, "agent": who.block.is_some() })))
}

/// `POST /api/agents/start`: `wh start`'s and the
/// apps' body, as a run through the dispatcher (`start::request`). The
/// caller's `x-wh-request-id` replays one start; without it, each request
/// is its own. 200 as today, plus `run`, `attempt` and `request_id`; 400
/// `{error, code}`; 502 `outcome_unknown`.
async fn start_agent(State(shared): State<Shared>, headers: axum::http::HeaderMap, Json(req): Json<crate::control::normalize::Legacy>) -> Response {
    let request = match headers.get("x-wh-request-id") {
        None => None,
        Some(v) => match v.to_str().ok().map(str::trim).and_then(|s| crate::execution::ids::RequestId::parse(s).ok()) {
            Some(id) => Some(id),
            None => {
                return (StatusCode::BAD_REQUEST, Json(json!({ "error": "x-wh-request-id isn't a request ID (32 lowercase hex digits)", "code": "malformed" }))).into_response();
            }
        },
    };
    match crate::start::request(&shared, &req, request).await {
        Ok(v) => Json(v).into_response(),
        Err(a) => {
            let mut res = (StatusCode::from_u16(a.status).unwrap_or(StatusCode::BAD_REQUEST), Json(&a.body)).into_response();
            // Admission's 429 says when to try again.
            if let Some(ms) = a.body["retry_after_ms"].as_u64()
                && let Ok(v) = header::HeaderValue::from_str(&crate::control::admission::retry_after_secs(ms).to_string())
            {
                res.headers_mut().insert(header::RETRY_AFTER, v);
            }
            res
        }
    }
}

#[derive(Deserialize)]
struct FoldersQ {
    #[serde(default)]
    docket: Option<String>,
}

/// Where an agent could start, and where this docket's should.
async fn folders_list(State(shared): State<Shared>, axum::extract::Query(q): axum::extract::Query<FoldersQ>) -> ApiResult {
    crate::start::folders(&shared, q.docket.as_deref()).await.map(Json).map_err(internal)
}

/// Where an agent can start: this Mac and each Rex host.
async fn hosts_list(State(shared): State<Shared>) -> ApiResult {
    Ok(Json(crate::hosts::list(&shared).await))
}

#[derive(Deserialize)]
struct BrowseQ {
    #[serde(default)]
    host: String,
    #[serde(default)]
    path: String,
}

/// The folders in one folder on a host, to pick where an agent starts.
async fn hosts_browse(axum::extract::Query(q): axum::extract::Query<BrowseQ>) -> ApiResult {
    let host = crate::hosts::Host::parse(&q.host).map_err(|e| fail(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    crate::hosts::browse(&host, &q.path).await.map(Json).map_err(|e| fail(StatusCode::BAD_REQUEST, format!("{e:#}")))
}

/// Stop this hub, so `wh up` can hand over to launchd. Not on the tailnet.
async fn hub_stop(req: Request) -> ApiResult {
    if req.extensions().get::<ViaTailnet>().is_some() {
        return Err(fail(StatusCode::FORBIDDEN, "not from the tailnet"));
    }
    say!("stopping: asked to hand over (wh up)");
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        std::process::exit(0);
    });
    Ok(Json(json!({ "stopping": true })))
}

// ---- push ----

async fn push_key() -> ApiResult {
    Ok(Json(json!({ "public_key": crate::push::public_key().map_err(internal)? })))
}

#[derive(Deserialize)]
struct PushSub {
    subscription: Value,
    #[serde(default)]
    agent: Option<String>,
}

async fn push_subscribe(State(shared): State<Shared>, Json(req): Json<PushSub>) -> ApiResult {
    crate::push::subscribe(&shared, &req.subscription, req.agent.as_deref()).map_err(bad)?;
    Ok(Json(json!({ "subscribed": true })))
}

#[derive(Deserialize)]
struct PushUnsub {
    endpoint: String,
}

async fn push_unsubscribe(State(shared): State<Shared>, Json(req): Json<PushUnsub>) -> ApiResult {
    shared.lock().store.push_unsubscribe(&req.endpoint).map_err(internal)?;
    Ok(Json(json!({ "subscribed": false })))
}

async fn push_test(State(shared): State<Shared>) -> ApiResult {
    let note = json!({ "title": "Wheelhouse", "body": "Notifications work. You'll hear when an agent needs you.", "tag": "test", "url": "/" });
    let sent = crate::push::send_all(&shared, &note).await.map_err(internal)?;
    Ok(Json(json!({ "sent": sent })))
}

// ---- Build ----

async fn build_status(State(shared): State<Shared>) -> ApiResult {
    let _ = crate::build::config(&shared);
    Ok(Json(crate::build::watch::status(&shared)))
}

#[derive(Deserialize)]
struct BuildStart {
    /// `D-12`, `owner/name#45`, a GitHub issue URL, or `ENG-142`.
    from: String,
    #[serde(default)]
    repo: Option<String>,
}

async fn build_start(State(shared): State<Shared>, Json(req): Json<BuildStart>) -> ApiResult {
    crate::build::steps::refuse_if_not_intake(&shared).map_err(|e| fail(StatusCode::CONFLICT, format!("{e:#}")))?;
    crate::build::steps::start_from(&shared, &req.from, req.repo.as_deref()).await.map(Json).map_err(|e| fail(StatusCode::BAD_REQUEST, format!("{e:#}")))
}

#[derive(Deserialize)]
struct BuildSettings {
    #[serde(default)]
    paused: Option<bool>,
}

async fn build_settings(State(shared): State<Shared>, Json(req): Json<BuildSettings>) -> ApiResult {
    let change = crate::settings::MetaChange { build_paused: req.paused, ..Default::default() };
    apply_meta_change(&shared, change).await?;
    shared.lock().build.check_now.notify_one();
    Ok(Json(crate::build::watch::status(&shared)))
}

async fn apply_meta_change(shared: &Shared, change: crate::settings::MetaChange) -> Result<(), (StatusCode, Json<Value>)> {
    if change.review_enabled == Some(true) || change.build_paused == Some(false) {
        let refusal = crate::control::role::linked_refusal(&shared.lock());
        if let Some(msg) = refusal {
            return Err(fail(StatusCode::CONFLICT, msg));
        }
    }
    let shared_c = shared.clone();
    tokio::task::spawn_blocking(move || crate::settings::apply_meta(&shared_c, &change).map(|_| ()))
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?
        .map_err(settings_err)
}

#[derive(Deserialize)]
struct BuildDiscard {
    docket: String,
    #[serde(default)]
    why: Option<String>,
}

async fn build_discard(State(shared): State<Shared>, Json(req): Json<BuildDiscard>) -> ApiResult {
    let lock = crate::build::lock(&shared, &req.docket);
    let _g = lock.lock().await;
    let mut t = crate::build::get(&shared.lock(), &req.docket).map_err(internal)?.ok_or_else(|| fail(StatusCode::NOT_FOUND, format!("{} has no Build", req.docket)))?;
    if t.finished() {
        return Err(fail(StatusCode::CONFLICT, format!("{}'s Build is {} already", req.docket, t.state)));
    }
    crate::build::steps::discard(&shared, &mut t, req.why.as_deref().unwrap_or("you discarded it")).await.map_err(internal)?;
    crate::build::save(&mut shared.lock(), &mut t).map_err(internal)?;
    Ok(Json(json!({ "docket": t.docket, "state": t.state })))
}

// ---- Recap ----

#[derive(Deserialize)]
struct RecapQ {
    /// The period's bounds, from the app (in its time zone).
    #[serde(default)]
    since: Option<String>,
    #[serde(default)]
    until: Option<String>,
    #[serde(default)]
    label: Option<String>,
    /// Or `today`, `week`, `30d`, ending now (UTC days), for the CLI.
    #[serde(default)]
    period: Option<String>,
}

async fn recap(State(shared): State<Shared>, axum::extract::Query(q): axum::extract::Query<RecapQ>) -> ApiResult {
    use time::format_description::well_known::Rfc3339;
    let now = time::OffsetDateTime::now_utc();
    let (since, until, label) = match (q.since, q.until) {
        (Some(s), Some(u)) => (s, u, q.label.unwrap_or_else(|| "this period".into())),
        _ => {
            let midnight = now.replace_time(time::Time::MIDNIGHT);
            let (start, label) = match q.period.as_deref().unwrap_or("week") {
                "today" => (midnight, "today"),
                "30d" | "month" => (midnight - time::Duration::days(29), "the last 30 days"),
                _ => (midnight - time::Duration::days(6), "this week"),
            };
            let end = midnight + time::Duration::days(1);
            (start.format(&Rfc3339).unwrap_or_default(), end.format(&Rfc3339).unwrap_or_default(), label.to_string())
        }
    };
    // Off the async workers: it reads a month of entries, taking the hub's
    // lock for one docket at a time, and the transcripts off it.
    let mine = tokio::task::spawn_blocking(move || crate::recap::part(&shared, &since, &until))
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?
        .map_err(|e| fail(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    Ok(Json(crate::recap::shown(mine, &label)))
}

// ---- The Review protocol ----

async fn review_status(State(shared): State<Shared>) -> ApiResult {
    let _ = crate::review::config(&shared);
    Ok(Json(crate::review::watch::status(&shared)))
}

async fn review_check(State(shared): State<Shared>, agent: Option<axum::Extension<crate::peer::AgentCaller>>, body: Option<Json<Value>>) -> ApiResult {
    if let Some(Json(v)) = body
        && v.get("key").and_then(Value::as_str).is_some_and(|k| !k.trim().is_empty())
    {
        let req: ReviewAct = serde_json::from_value(v).map_err(|e| fail(StatusCode::BAD_REQUEST, format!("{e}")))?;
        return review_act(shared, req, "check", agent.as_deref()).await;
    }
    shared.lock().review.check_now.notify_one();
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct ReviewSettings {
    /// Turn the protocol on (importing rex-reviewer's ledger) or off.
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    paused: Option<bool>,
    /// `ask`, `auto`, or `config` (the config's own).
    #[serde(default)]
    post: Option<String>,
    /// Turn on even though rex-reviewer still runs.
    #[serde(default)]
    force: bool,
}

async fn review_settings(State(shared): State<Shared>, Json(req): Json<ReviewSettings>) -> ApiResult {
    let change = crate::settings::MetaChange { review_enabled: req.enabled, review_paused: req.paused, review_post: req.post, force: req.force, ..Default::default() };
    apply_meta_change(&shared, change).await?;
    Ok(Json(crate::review::watch::status(&shared)))
}

// ---- Settings ----

fn settings_err(e: crate::settings::SettingsError) -> (StatusCode, Json<Value>) {
    use crate::settings::SettingsError;
    match e {
        SettingsError::Bad { error, key: Some(k) } => (StatusCode::BAD_REQUEST, Json(json!({ "error": error, "key": k }))),
        SettingsError::Bad { error, key: None } => (StatusCode::BAD_REQUEST, Json(json!({ "error": error }))),
        SettingsError::Conflict { error, conflicts, version } => (StatusCode::CONFLICT, Json(json!({ "error": error, "conflicts": conflicts, "version": version }))),
        SettingsError::DocConflict { error, hash, text } => (StatusCode::CONFLICT, Json(json!({ "error": error, "hash": hash, "text": text }))),
        SettingsError::RuntimeConflict(error) => (StatusCode::CONFLICT, Json(json!({ "error": error }))),
        SettingsError::Broken { error, line, column } => (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({ "error": error, "line": line, "column": column }))),
        SettingsError::Forbidden(error) => (StatusCode::FORBIDDEN, Json(json!({ "error": error }))),
        SettingsError::NotFound(error) => (StatusCode::NOT_FOUND, Json(json!({ "error": error }))),
        SettingsError::Internal(e) => internal(e),
    }
}

fn settings_now(shared: &Shared) -> Value {
    let b = crate::build::config(shared).map_err(|e| format!("{e:#}"));
    let r = crate::review::config(shared).map_err(|e| format!("{e:#}"));
    let spawn = crate::runtime::spawn_kind();
    let snap = crate::settings::ViewSnap::read(&shared.lock(), spawn);
    crate::settings::view_from_snap(&snap, b, r)
}

async fn settings_view(State(shared): State<Shared>) -> ApiResult {
    let v = tokio::task::spawn_blocking(move || settings_now(&shared)).await.map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?;
    Ok(Json(v))
}

async fn settings_schema(State(shared): State<Shared>) -> ApiResult {
    let v = tokio::task::spawn_blocking(move || crate::settings::schema(&shared)).await.map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?;
    Ok(Json(v))
}

async fn ui_views_get(State(shared): State<Shared>) -> ApiResult {
    let v = tokio::task::spawn_blocking(move || crate::views::api_response(&shared)).await.map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?;
    Ok(Json(v))
}

/// Change settings: `{ "build": {…}, "review": {…}, "expect": {…} }`, laid over
/// what's set. `null` removes a value; `expect` enables per-key compare-and-set.
async fn settings_change(State(shared): State<Shared>, Json(patch): Json<Value>) -> ApiResult {
    let change = crate::settings::patch_switches(&patch);
    let v22 = crate::control::role::control_change_refusal_for_patch(&shared.lock(), &patch);
    if let Some(msg) = v22 {
        return Err(fail(StatusCode::CONFLICT, msg));
    }
    if (change.review_enabled == Some(true) || change.build_paused == Some(false))
        && let Some(msg) = crate::control::role::linked_refusal_for_patch(&shared.lock(), &patch)
    {
        return Err(fail(StatusCode::CONFLICT, msg));
    }
    let v = tokio::task::spawn_blocking(move || {
        let ui_only = patch.as_object().is_some_and(|o| o.contains_key("ui") && o.keys().all(|k| k == "ui" || k == "expect"));
        let outcome = crate::settings::apply_change(&shared, &patch)?;
        if !ui_only && let Ok(loaded) = crate::settings::load() {
            shared.reload_auth_cfg(&loaded);
        }
        if ui_only {
            return Ok(json!({
                "ok": true,
                "version": outcome.version,
                "changed": outcome.changed,
                "ui": crate::views::api_response(&shared),
            }));
        }
        Ok(settings_now(&shared))
    })
    .await
    .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?
    .map_err(settings_err)?;
    crate::control::effects::wake_publisher();
    Ok(Json(v))
}

#[derive(Deserialize)]
struct TestRepoChecksReq {
    repo: String,
    #[serde(default)]
    check: Option<String>,
}

/// Dry-run one or all saved witnessed checks for a configured repo against its
/// local checkout, behind the check wall, without writing to any docket record.
async fn settings_test_repo_checks(State(shared): State<Shared>, Json(req): Json<TestRepoChecksReq>) -> ApiResult {
    crate::checks::test_repo_checks(&shared, &req.repo, req.check.as_deref()).await.map(Json).map_err(|e| match e {
        crate::checks::RepoCheckError::NotFound(m) => fail(StatusCode::NOT_FOUND, m),
        crate::checks::RepoCheckError::Conflict(m) => fail(StatusCode::CONFLICT, m),
        crate::checks::RepoCheckError::Bad(m) => fail(StatusCode::BAD_REQUEST, m),
    })
}

#[derive(Deserialize)]
struct DocQ {
    id: String,
}

async fn settings_doc(axum::extract::Query(q): axum::extract::Query<DocQ>) -> ApiResult {
    let v = tokio::task::spawn_blocking(move || crate::settings::doc_checked(&q.id).map(|d| d.json(true)))
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?
        .map_err(settings_err)?;
    Ok(Json(v))
}

#[derive(Deserialize)]
struct DocSave {
    id: String,
    text: String,
    #[serde(default)]
    base: Option<String>,
}

async fn settings_doc_save(State(shared): State<Shared>, Json(req): Json<DocSave>) -> ApiResult {
    let d = tokio::task::spawn_blocking(move || crate::settings::save_doc_with_hub(&shared, &req.id, &req.text, req.base.as_deref()))
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?
        .map_err(settings_err)?;
    Ok(Json(d.json(true)))
}

#[derive(Deserialize)]
struct DocReset {
    id: String,
    #[serde(default)]
    base: Option<String>,
}

async fn settings_doc_reset(State(shared): State<Shared>, Json(q): Json<DocReset>) -> ApiResult {
    let Some(base) = q.base else {
        return Err(fail(StatusCode::BAD_REQUEST, "base hash is required"));
    };
    let v = tokio::task::spawn_blocking(move || crate::settings::reset_doc_with_hub(&shared, &q.id, &base))
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?
        .map_err(settings_err)?;
    Ok(Json(v))
}

#[derive(Deserialize)]
struct LuaQ {
    file: String,
}

async fn settings_lua_get(axum::extract::Query(q): axum::extract::Query<LuaQ>) -> ApiResult {
    let v = tokio::task::spawn_blocking(move || crate::settings::read_lua(&q.file))
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?
        .map_err(settings_err)?;
    Ok(Json(v))
}

#[derive(Deserialize)]
struct MigrateReq {
    #[serde(default)]
    apply: bool,
    #[serde(default)]
    settings_base: Option<String>,
    #[serde(default)]
    lua_base: Option<String>,
}

async fn settings_migrate(State(shared): State<Shared>, Json(req): Json<MigrateReq>) -> ApiResult {
    let v = tokio::task::spawn_blocking(move || {
        if req.apply { crate::settings::migrate::apply(&shared, req.settings_base.as_deref(), req.lua_base.as_deref()) } else { crate::settings::migrate::preview() }
    })
    .await
    .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?
    .map_err(settings_err)?;
    Ok(Json(v))
}

#[derive(Deserialize)]
struct HistoryQ {
    #[serde(default)]
    file: Option<String>,
}

async fn settings_history_list(axum::extract::Query(q): axum::extract::Query<HistoryQ>) -> ApiResult {
    let entries = tokio::task::spawn_blocking(move || crate::settings::history::list(q.file.as_deref()))
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?
        .map_err(settings_err)?;
    Ok(Json(Value::Array(entries.into_iter().map(|e| e.json()).collect())))
}

async fn settings_history_read(Path(id): Path<String>) -> std::result::Result<([(header::HeaderName, &'static str); 1], String), (StatusCode, Json<Value>)> {
    let text = tokio::task::spawn_blocking(move || crate::settings::history::read(&id))
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?
        .map_err(settings_err)?;
    Ok(([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], text))
}

#[derive(Deserialize)]
struct HistoryRestore {
    id: String,
    #[serde(default)]
    base: Option<String>,
}

async fn settings_history_restore(State(shared): State<Shared>, Json(req): Json<HistoryRestore>) -> ApiResult {
    let Some(base) = req.base else {
        return Err(fail(StatusCode::BAD_REQUEST, "base hash is required"));
    };
    crate::control::role::refuse_history_restore(&shared.lock(), &req.id).map_err(|e| fail(StatusCode::CONFLICT, format!("{e:#}")))?;
    let v = tokio::task::spawn_blocking(move || crate::settings::restore_history_with_hub(&shared, &req.id, &base))
        .await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?
        .map_err(settings_err)?;
    crate::control::effects::wake_publisher();
    Ok(Json(v))
}

#[derive(Deserialize)]
struct ImportReq {
    #[serde(default)]
    force: bool,
}

/// Move over from rex-reviewer, once: its config and guides become
/// Wheelhouse's, and its ledger's PRs come in with their rounds.
async fn import_rex_reviewer(State(shared): State<Shared>, Json(req): Json<ImportReq>) -> ApiResult {
    if crate::review::rex_reviewer_running() && !req.force {
        return Err(fail(StatusCode::CONFLICT, "rex-reviewer's watcher is still running: stop it first with rex-reviewer down"));
    }
    let config = if crate::review::config::path().exists() {
        Vec::new()
    } else {
        crate::review::config::import_rex_reviewer().map_err(|e| fail(StatusCode::BAD_REQUEST, format!("{e:#}")))?
    };
    let mut core = shared.lock();
    let prs = crate::review::import(&mut core).map_err(internal)?;
    core.live_changed();
    Ok(Json(json!({
        "config": config.iter().map(|p| crate::paths::tilde(&p.to_string_lossy())).collect::<Vec<_>>(),
        "prs": prs,
    })))
}

#[derive(Deserialize)]
struct PickupReq {
    repo: String,
    pr: i64,
}

async fn review_pickup(State(shared): State<Shared>, Json(req): Json<PickupReq>) -> ApiResult {
    crate::review::rounds::pickup(&shared, &req.repo, req.pr).await.map(Json).map_err(|e| fail(StatusCode::BAD_REQUEST, format!("{e:#}")))
}

#[derive(Deserialize)]
struct ReviewAct {
    /// `owner/name#n`.
    key: String,
    /// The pane asking, from `wh` (`$REX_BLOCK`); none from the app.
    #[serde(default)]
    block: Option<String>,
    /// The digest of the draft the asker saw: a post refuses a changed one.
    #[serde(default)]
    digest: Option<String>,
    /// Optional reviewer name for `retry`.
    #[serde(default)]
    reviewer: Option<String>,
}

/// Who's asking to post: you, the PR's checker, or another agent.
///
/// When the peer middleware classified the caller as an agent (`agent` is
/// `Some`), its verified pane determines whether it is this PR's checker; any
/// other agent is always `Asker::Agent` and can never impersonate `Asker::Owner`
/// by omitting or changing `block`.
fn asker(shared: &Shared, key: &str, block: Option<&str>, agent: Option<&crate::peer::AgentCaller>) -> crate::review::rounds::Asker {
    use crate::review::rounds::Asker;
    let b = match agent {
        Some(a) => a.block.as_str(),
        None => match block {
            Some(b) => b,
            None => return Asker::Owner,
        },
    };
    let core = shared.lock();
    let e = crate::review::get(&core, key).ok().flatten();
    let pane = core.mirror.panes.get(b);
    let is_checker = e.as_ref().is_some_and(|e| {
        e.checker_block.as_deref() == Some(b) || pane.is_some_and(|p| Some(p.label.as_str()) == e.checker_pane.as_deref() && Some(p.session_id.as_str()) == e.session_id.as_deref())
    });
    if is_checker {
        return Asker::Checker;
    }
    if agent.is_some() || core.agents.by_block.contains_key(b) || pane.is_some_and(|p| p.is_agent()) {
        return Asker::Agent(b.to_string());
    }
    Asker::Owner
}

async fn review_act(shared: Shared, req: ReviewAct, what: &str, agent: Option<&crate::peer::AgentCaller>) -> ApiResult {
    let key = req.key.trim().to_string();
    if crate::review::pr::parse_key(&key).is_none() {
        return Err(fail(StatusCode::BAD_REQUEST, format!("{key}: give the PR as owner/name#n")));
    }
    let who = asker(&shared, &key, req.block.as_deref(), agent);
    if matches!(what, "dismiss" | "retry" | "check") && who != crate::review::rounds::Asker::Owner {
        return Err(fail(StatusCode::FORBIDDEN, format!("only you can {what} a review")));
    }
    // In a task of its own: a client that stops waiting (the app gives up
    // after a while; a post with many replies takes longer) doesn't cut a
    // post off between GitHub taking it and the record saying so.
    let what = what.to_string();
    let work = tokio::spawn(async move {
        let lock = crate::review::lock(&shared, &key);
        let _g = lock.lock().await;
        match what.as_str() {
            "preview" => crate::review::rounds::post(&shared, &key, true, who, None).await,
            "post" => crate::review::rounds::post(&shared, &key, false, who, req.digest.as_deref()).await,
            "retry" => crate::review::v2::retry_action(&shared, &key, req.reviewer.as_deref()).await,
            "check" => crate::review::v2::check_now_action(&shared, &key).await,
            _ => crate::review::rounds::dismiss(&shared, &key).await,
        }
    });
    let r = work.await.map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?;
    r.map(Json).map_err(|e| fail(StatusCode::CONFLICT, format!("{e:#}")))
}

async fn review_native_preview(State(shared): State<Shared>, Json(req): Json<ReviewAct>) -> ApiResult {
    review_act(shared, req, "preview", None).await
}

async fn review_native_post(State(shared): State<Shared>, agent: Option<axum::Extension<crate::peer::AgentCaller>>, Json(req): Json<ReviewAct>) -> ApiResult {
    review_act(shared, req, "post", agent.as_deref()).await
}

async fn review_native_dismiss(State(shared): State<Shared>, agent: Option<axum::Extension<crate::peer::AgentCaller>>, Json(req): Json<ReviewAct>) -> ApiResult {
    review_act(shared, req, "dismiss", agent.as_deref()).await
}

async fn review_native_retry(State(shared): State<Shared>, agent: Option<axum::Extension<crate::peer::AgentCaller>>, Json(req): Json<ReviewAct>) -> ApiResult {
    review_act(shared, req, "retry", agent.as_deref()).await
}

async fn review_native_check_now(State(shared): State<Shared>, agent: Option<axum::Extension<crate::peer::AgentCaller>>, Json(req): Json<ReviewAct>) -> ApiResult {
    review_act(shared, req, "check", agent.as_deref()).await
}

#[derive(Deserialize)]
struct ShareReq {
    port: u16,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    ask: Option<String>,
    #[serde(default)]
    options: Vec<String>,
    #[serde(default)]
    block: Option<String>,
}

async fn share_start(State(shared): State<Shared>, agent: Option<axum::Extension<crate::peer::AgentCaller>>, Json(req): Json<ShareReq>) -> ApiResult {
    let from = resolved_caller(&shared.lock(), req.block.as_deref(), agent.as_deref())?;
    if from.block.is_none() {
        return Err(fail(StatusCode::BAD_REQUEST, "share from an agent's pane: the preview lives as long as it does"));
    }
    crate::preview::share(&shared, &from, req.port, req.title, req.ask, req.options).await.map(Json).map_err(|e| fail(StatusCode::BAD_REQUEST, format!("{e:#}")))
}

#[derive(Deserialize)]
struct ShareStop {
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    block: Option<String>,
}

async fn share_stop(State(shared): State<Shared>, agent: Option<axum::Extension<crate::peer::AgentCaller>>, Json(req): Json<ShareStop>) -> ApiResult {
    let from = resolved_caller(&shared.lock(), req.block.as_deref(), agent.as_deref())?;
    let n = crate::preview::stop(&shared, &from, req.port).await.map_err(internal)?;
    Ok(Json(json!({ "stopped": n })))
}

/// Every docket's full check. Each record checks on its own, so the hub's
/// lock is taken for one docket at a time (checking hundreds at once held
/// every agent's hook for over a second), off the async workers.
async fn verify_all(State(shared): State<Shared>) -> ApiResult {
    let reports = tokio::task::spawn_blocking(move || {
        let ids = shared.lock().store.docket_ids()?;
        let mut reports = Vec::new();
        for id in ids {
            reports.push(shared.lock().verify_full(&id)?);
            // The lock isn't fair: taken again at once, it's this loop's
            // again before a hook waiting on it wakes. A moment between
            // dockets lets what's waiting in.
            std::thread::sleep(Duration::from_micros(500));
        }
        Ok::<_, anyhow::Error>(reports)
    })
    .await
    .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?
    .map_err(internal)?;
    let mut reports: Vec<_> = reports;
    reports.sort_by_key(|r| (crate::identity::DocketId::parse(&r.docket).map(|d| d.prefix.to_string()), crate::identity::number(&r.docket)));
    Ok(Json(json!({ "ok": reports.iter().all(|r| r.ok), "dockets": reports })))
}

/// One docket's full check: the record, and every file's bytes.
async fn verify_one(State(shared): State<Shared>, Path(id): Path<String>) -> ApiResult {
    let core = shared.lock();
    // The workspace's member log has no docket page, and checks all the same.
    let log = core.team.as_ref().is_some_and(|t| t.log_id() == id);
    if !log && core.store.state(&id).map_err(internal)?.is_none() {
        return Err(fail(StatusCode::NOT_FOUND, format!("no docket {id}")));
    }
    Ok(Json(serde_json::to_value(core.verify_full(&id).map_err(internal)?).unwrap_or_default()))
}

/// The record as the app reads it: every entry with its id, chain value,
/// key and mark, the keys that signed, and the full check, with each
/// problem placed on its entry.
async fn record_view(State(shared): State<Shared>, Path(id): Path<String>) -> ApiResult {
    let core = shared.lock();
    let st = core.store.state(&id).map_err(internal)?.ok_or_else(|| fail(StatusCode::NOT_FOUND, format!("no docket {id}")))?;
    let names: std::collections::BTreeMap<String, String> = core.store.keys().map_err(internal)?.into_iter().collect();
    let report = core.verify_full(&id).map_err(internal)?;
    let on = |seq: i64| -> Vec<&String> { report.problems.iter().filter(|p| p.starts_with(&format!("#{seq}:"))).collect() };
    let mut entries = Vec::new();
    let mut signed: std::collections::BTreeMap<String, usize> = Default::default();
    for s in core.store.entries(&id).map_err(internal)? {
        let e = s.entry().map_err(internal)?;
        let keyid = s.keyid();
        if let Some(k) = &keyid {
            *signed.entry(k.clone()).or_default() += 1;
        }
        entries.push(json!({
            "seq": s.seq, "id": s.id, "chain": s.chain, "kind": e.kind, "at": e.at, "actor": e.actor,
            "body": e.body, "data": e.data, "blobs": e.blobs, "replaces": e.replaces, "mark": mark(&e),
            "keyid": keyid, "key": keyid.as_ref().and_then(|k| names.get(k)), "problems": on(s.seq),
        }));
    }
    let keys: Vec<Value> = signed.iter().map(|(k, n)| json!({ "keyid": k, "name": names.get(k), "entries": n })).collect();
    Ok(Json(json!({ "docket": id, "title": st.title, "head": st.head, "short_head": st.short_head(), "keys": keys, "verify": report, "entries": entries })))
}

/// One entry exactly as it's stored and signed: its envelope, and the
/// payload the signature covers.
async fn record_entry(State(shared): State<Shared>, Path((id, seq)): Path<(String, i64)>) -> ApiResult {
    let core = shared.lock();
    let s = core.store.entries(&id).map_err(internal)?.into_iter().find(|s| s.seq == seq).ok_or_else(|| fail(StatusCode::NOT_FOUND, format!("{id} has no entry #{seq}")))?;
    let env: record::Envelope = serde_json::from_str(&s.envelope).map_err(|e| internal(e.into()))?;
    let payload = env.payload_bytes().map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    Ok(Json(
        json!({ "seq": s.seq, "id": s.id, "chain": s.chain, "envelope": s.envelope, "payload": payload, "export_line": json!({ "seq": s.seq, "id": s.id, "chain": s.chain, "envelope": s.envelope }).to_string() }),
    ))
}

async fn artifacts_list(State(shared): State<Shared>, Path(id): Path<String>) -> ApiResult {
    let core = shared.lock();
    Ok(Json(json!({ "artifacts": crate::artifacts::list(&core, &id).map_err(internal)? })))
}

#[derive(Deserialize)]
pub(crate) struct Attach {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    name: Option<String>,
    /// The file's bytes, base64.
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    pub(crate) block: Option<String>,
    /// An image kept to compare with one already on the docket (its #):
    /// a screenshot of what was built, against the reference it follows.
    #[serde(default)]
    against: Option<i64>,
}

/// Keep a file or a link on a docket: `wh attach`, or the app.
async fn artifacts_attach(State(shared): State<Shared>, Path(id): Path<String>, agent: Option<axum::Extension<crate::peer::AgentCaller>>, Json(req): Json<Attach>) -> ApiResult {
    let mut core = shared.lock();
    let from = resolved_caller(&core, req.block.as_deref(), agent.as_deref())?;
    attach_as(&mut core, &id, &from, req)
}

/// `artifacts_attach` for a caller already known: a local pane's, or a
/// remote agent's by its run token (`control::agent_api`).
pub(crate) fn attach_as(core: &mut crate::hub::Core, id: &str, from: &crate::messages::Caller, req: Attach) -> ApiResult {
    attach_as_reported(core, id, from, req, None)
}

pub(crate) fn attach_as_reported(core: &mut crate::hub::Core, id: &str, from: &crate::messages::Caller, req: Attach, reported_by: Option<Value>) -> ApiResult {
    use base64::Engine;
    let id = id.to_string();
    if core.store.state(&id).map_err(internal)?.is_none() {
        return Err(fail(StatusCode::NOT_FOUND, format!("no docket {id}")));
    }
    let bytes = match &req.content {
        Some(c) => Some(base64::engine::general_purpose::STANDARD.decode(c).map_err(|e| fail(StatusCode::BAD_REQUEST, format!("content isn't base64: {e}")))?),
        None => None,
    };
    let name = req.name.clone().or_else(|| req.url.as_ref().map(|u| u.rsplit('/').find(|p| !p.is_empty()).unwrap_or("link").to_string())).unwrap_or_else(|| "file".into());
    let source = if matches!(from.who, Who::Agent { .. }) { "agent" } else { "you" };
    let title = req.title.clone().filter(|t| !t.trim().is_empty()).unwrap_or_else(|| crate::artifacts::clean_name(&name));
    let mut extra = json!({});
    // An image its bytes say is one, small enough for an agent to open, is
    // kept as an image. Anything else is kept as a file, as it always was: a
    // full-page screenshot taller than the limits, or a `.png` that isn't one.
    // The same file attached before images had names and fields of their own
    // (as `main` kept it): the same artifact, as it always was.
    if req.against.is_none()
        && let Some(b) = &bytes
    {
        let digest = format!("sha256:{}", crate::record::hex::encode(&<sha2::Sha256 as sha2::Digest>::digest(b)));
        if let Some(seq) = crate::artifacts::existing(core, &id, Some(&digest), None, &crate::artifacts::clean_name(&name), &json!({})).map_err(internal)? {
            return Ok(Json(json!({ "seq": seq, "new": false })));
        }
    }
    let as_image = bytes.as_deref().and_then(|b| crate::images::read(b).ok()).filter(|k| crate::images::fits(k).is_ok());
    let (name, image) = match &as_image {
        Some(k) => {
            extra = json!({ "image": "attached", "width": k.width, "height": k.height });
            (crate::images::name_for(&name, k), true)
        }
        None => (name, false),
    };
    if let Some(n) = req.against {
        if !image {
            let why = match bytes.as_deref().map(crate::images::sniff) {
                Some(Err(e)) => format!("{e}"),
                _ => "it isn't a PNG, JPEG, GIF or WebP".into(),
            };
            return Err(fail(StatusCode::BAD_REQUEST, format!("--against compares an image an agent can open with an image: {why}")));
        }
        let found = crate::images::list(core, &id).map_err(internal)?.into_iter().any(|a| a["seq"] == n);
        if !found {
            return Err(fail(StatusCode::BAD_REQUEST, format!("#{n} isn't an image on {id}: `wh images {id}` lists them")));
        }
        extra["against"] = json!(n);
    }
    if let Some(rb) = reported_by {
        extra["reported_by"] = rb;
    }
    let a = crate::artifacts::New { title, name, bytes, url: req.url.clone(), source: source.into(), group: Some("Attached".into()), extra };
    let (seq, new) = crate::artifacts::attach(core, &id, &from.who, a).map_err(bad)?;
    Ok(Json(json!({ "seq": seq, "new": new })))
}

#[derive(Deserialize)]
struct StageQ {
    #[serde(default)]
    name: Option<String>,
}

/// Stage an image for the composer, the intent or the share sheet: its
/// bytes as the body. Checked to be a PNG, JPEG, GIF or WebP; put in the
/// blob store, on no record until it's sent (`crate::images`).
async fn image_stage(State(shared): State<Shared>, axum::extract::Query(q): axum::extract::Query<StageQ>, body: axum::body::Bytes) -> ApiResult {
    if body.is_empty() {
        return Err(fail(StatusCode::BAD_REQUEST, "no image in the request"));
    }
    let staged = crate::images::stage(&mut shared.lock(), q.name.as_deref().unwrap_or("image"), &body).map_err(bad)?;
    Ok(Json(json!(staged)))
}

/// A docket's images, each written out where an agent on this Mac can open
/// it: `wh images`.
async fn images_list(State(shared): State<Shared>, Path(id): Path<String>) -> ApiResult {
    let core = shared.lock();
    if core.store.state(&id).map_err(internal)?.is_none() {
        return Err(fail(StatusCode::NOT_FOUND, format!("no docket {id}")));
    }
    let mut out = Vec::new();
    for mut a in crate::images::list(&core, &id).map_err(internal)? {
        if let (Some(d), Some(n)) = (a["digest"].as_str(), a["name"].as_str()) {
            match crate::images::materialize(&core, &id, d, n) {
                Ok(p) => a["path"] = json!(p.display().to_string()),
                Err(e) => a["missing"] = json!(format!("{e:#}")),
            }
        }
        out.push(a);
    }
    Ok(Json(json!({ "images": out })))
}

#[derive(Deserialize)]
struct BlobQ {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    download: Option<String>,
}

/// A kept file, by its hash. It can't act as the app: HTML and SVG are
/// sandboxed (scripts, if any, run with no access to this origin), and
/// nothing is sniffed into another type.
async fn blob(State(shared): State<Shared>, Path(digest): Path<String>, axum::extract::Query(q): axum::extract::Query<BlobQ>) -> Response {
    let hex = digest.strip_prefix("sha256:").unwrap_or(&digest).to_string();
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return (StatusCode::BAD_REQUEST, "not a sha256 digest").into_response();
    }
    let found = shared.lock().store.blob(&hex);
    let bytes = match found {
        Ok(Some(b)) => b,
        Ok(None) => return (StatusCode::NOT_FOUND, "no such file").into_response(),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
    };
    let name = crate::artifacts::clean_name(q.name.as_deref().unwrap_or("file"));
    let mut ty = crate::artifacts::media_type(&name).to_string();
    if ty.starts_with("text/") || ty == "application/json" || ty == "image/svg+xml" {
        ty.push_str("; charset=utf-8");
    }
    let disposition = format!("{}; filename=\"{}\"", if q.download.is_some() { "attachment" } else { "inline" }, name.replace('"', ""));
    // A PDF or a raster image can't script, and a sandbox stops the
    // browser's PDF viewer; everything else is sandboxed.
    let plain = ty.starts_with("application/pdf") || (ty.starts_with("image/") && !ty.starts_with("image/svg"));
    let csp = if plain { "frame-ancestors 'self'" } else { "sandbox allow-scripts allow-popups; frame-ancestors 'self'" };
    (
        [
            (header::CONTENT_TYPE, ty),
            (header::CONTENT_DISPOSITION, disposition),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
            (header::CONTENT_SECURITY_POLICY, csp.into()),
            (header::CACHE_CONTROL, "private, max-age=31536000, immutable".into()),
        ],
        bytes,
    )
        .into_response()
}

#[derive(Deserialize)]
struct Hook {
    event: String,
    agent: String,
    block: String,
    #[serde(default)]
    payload: Value,
    /// The session's memory mode (`WH_MEMORY_MODE` where the agent runs).
    #[serde(default)]
    memory: Option<String>,
    /// Hand each prompt its closest memories (`WH_MEMORY_AUTO`); unset, the hub's say.
    #[serde(default)]
    memory_auto: Option<bool>,
}

async fn hook(State(shared): State<Shared>, crate::worker::local::PeerPid(peer): crate::worker::local::PeerPid, Json(req): Json<Hook>) -> ApiResult {
    // A prompt's memory waits 4 s at the client (crate::hooks): answer by 3.5.
    let by = tokio::time::Instant::now() + Duration::from_millis(3_500);
    let mode = crate::memory::Mode::pick(req.memory.as_deref());
    let auto = crate::memory::auto_pick(req.memory_auto);
    let wanted = !crate::memory::skip_hook(&req.event, &req.payload) && crate::memory::wanted(&req.agent, &req.event, mode, auto);
    // A pane this Mac's worker holds for another
    // control plane (one that lost WH_SOCKET) is never a docket's here: its
    // hook goes to the worker, as a `Hook` event on its run's stream.
    // The worker `wh serve` booted, read with no hub lock; a
    // hub with none installed (a test's) is asked under its lock.
    let held = match crate::worker::installed() {
        Some(w) => w.partition.remote(&req.block).map(|h| (w, h)),
        None => {
            let core = shared.lock();
            agents::served_elsewhere(&core, &req.block).and_then(|h| Some((core.runs.worker.clone()?, h)))
        }
    };
    if let Some((w, h)) = held {
        // A hook for a remote pane without its run token must
        // come over the local socket from a process in that pane, never from
        // HTTP or another local process by block alone.
        let Some(pid) = peer else {
            return Err((StatusCode::FORBIDDEN, Json(json!({ "error": "A hook for a remote run's pane must come from that pane over the local socket." }))));
        };
        match w.remote_hook(&req.block, pid, &req.event, &req.agent, &req.payload).await {
            Ok(_) => return Ok(Json(json!({ "worker": true, "control": h.control, "run": h.attempt.run, "attempt": h.attempt.n }))),
            Err(e) => return Err((StatusCode::FORBIDDEN, Json(json!({ "error": e.to_string() })))),
        }
    }
    // The hook's own work first: memory can't hold it up.
    let mut v = agents::hook(&mut shared.lock(), &req.event, &req.agent, &req.block, &req.payload).map_err(internal)?;
    if req.event == "Stop"
        && !crate::memory::is_subagent_hook(&req.payload)
        && let Some(docket) = v["docket"].as_str().filter(|d| !d.is_empty()).map(str::to_string)
    {
        let sh = shared.clone();
        let blk = req.block.clone();
        tokio::spawn(async move {
            crate::subagents::capture_local_async(sh, docket, Some(blk)).await;
        });
    }
    // Which repo: git, off the lock, with a deadline (the client waits 2s).
    let repo = match crate::memory::hook_cwd(&req.payload).filter(|_| wanted) {
        Some(cwd) => {
            let cwd = std::path::PathBuf::from(cwd);
            tokio::time::timeout(Duration::from_millis(1_200), tokio::task::spawn_blocking(move || crate::memory::repo_of_dir(&cwd))).await.ok().and_then(Result::ok).flatten()
        }
        None => None,
    };
    if wanted && repo.is_some() {
        let ask = crate::memory::HookAsk {
            event: &req.event,
            agent: &req.agent,
            mode,
            auto,
            repo,
            docket: None,
            block: &req.block,
            prompt: req.payload["prompt"].as_str().or_else(|| req.payload["lastUserInput"].as_str()),
            session: req.payload["session_id"]
                .as_str()
                .or_else(|| req.payload["thread_id"].as_str())
                .or_else(|| req.payload["thread-id"].as_str())
                .or_else(|| req.payload["conversationId"].as_str())
                .filter(|s| !s.is_empty()),
        };
        // Memory never fails a hook: the agent goes on without it.
        let found = if crate::memory::is_prompt_event(&req.event) {
            // Found in two steps (crate::memory_find), off the lock.
            match (ask.repo.as_deref(), ask.prompt.filter(|p| !p.trim().is_empty() && !crate::agents::from_the_harness(p))) {
                (Some(repo), Some(q)) => match crate::memory_find::find(&shared, repo, q, crate::memory::HANDED, true, 3, by).await {
                    Ok(f) => crate::memory::hand_hits(&mut shared.lock(), &ask, &f.hits, &f.how),
                    Err(e) => Err(e),
                },
                _ => Ok(None),
            }
        } else {
            crate::memory::on_hook(&mut shared.lock(), &ask)
        };
        match found {
            Ok(Some(text)) => {
                if let Some(o) = v.as_object_mut() {
                    o.insert("context".into(), json!(text));
                }
            }
            Ok(None) => {}
            Err(e) => say!("memory for {}: {e:#}", req.block),
        }
    }
    Ok(Json(v))
}

// ---- memory (crate::memory) ----

/// Who a request from `block` is: an agent's pane (one the mirror shows, or
/// one a hook put on a docket) makes it the agent's. Advisory: an agent can
/// leave its pane's variables out, so a person's tier isn't proof (see
/// crate::memory's notes on tiers).
fn who_in(core: &crate::hub::Core, block: Option<&str>) -> Who {
    let Some(b) = block.filter(|b| !b.is_empty()) else { return Who::Owner };
    let pane = core.mirror.panes.get(b).filter(|p| p.is_agent());
    let tracked = core.agents.by_block.get(b);
    if pane.is_none() && tracked.is_none() {
        return Who::Owner;
    }
    let app = pane.and_then(|p| p.app()).or(tracked.map(|t| t.app.as_str())).unwrap_or("agent").to_string();
    Who::Agent { app, block: b.to_string(), session: tracked.and_then(|t| t.session.clone()) }
}

/// The repo a request names, else the one its folder is in (git, off the lock).
async fn repo_in(repo: Option<&str>, cwd: Option<&str>) -> std::result::Result<String, (StatusCode, Json<Value>)> {
    if let Some(r) = repo.map(str::trim).filter(|r| !r.is_empty()) {
        return if crate::memory::valid_repo(r) { Ok(r.to_string()) } else { Err(fail(StatusCode::BAD_REQUEST, format!("`{r}` isn't a repo name (owner/name)"))) };
    }
    let Some(cwd) = cwd.map(std::path::PathBuf::from).filter(|c| c.is_absolute()) else {
        return Err(fail(StatusCode::BAD_REQUEST, "which repo? give --repo, or run it in the repo's folder"));
    };
    let shown = cwd.display().to_string();
    tokio::task::spawn_blocking(move || crate::memory::repo_of_dir(&cwd))
        .await
        .ok()
        .flatten()
        .ok_or_else(|| fail(StatusCode::BAD_REQUEST, format!("{shown} isn't in a git repo: give --repo")))
}

fn refused(e: anyhow::Error) -> (StatusCode, Json<Value>) {
    fail(StatusCode::BAD_REQUEST, format!("{e:#}"))
}

#[derive(Deserialize)]
struct MemoryWrite {
    #[serde(flatten)]
    write: crate::memory::Write,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    block: Option<String>,
}

async fn memory_remember(State(shared): State<Shared>, agent: Option<axum::Extension<crate::peer::AgentCaller>>, Json(mut req): Json<MemoryWrite>) -> ApiResult {
    req.write.repo = repo_in(Some(&req.write.repo), req.cwd.as_deref()).await?;
    let agent = agent.as_deref();
    let done = {
        let mut core = shared.lock();
        let who =
            if agent.is_some() { resolved_caller_with(&core, req.block.as_deref(), agent, crate::peer::AGENT_MEMORY_NEEDS_PANE)?.who } else { who_in(&core, req.block.as_deref()) };
        crate::memory::remember(&mut core, &who, req.write).map_err(refused)?
    };
    // Embed it, and give it other words, in the background.
    crate::memory_find::warm(shared.clone());
    Ok(Json(done))
}

#[derive(Deserialize)]
pub(crate) struct MemoryRecall {
    #[serde(default)]
    pub(crate) query: Option<String>,
    #[serde(default)]
    pub(crate) id: Option<String>,
    #[serde(default)]
    pub(crate) repo: Option<String>,
    #[serde(default)]
    pub(crate) cwd: Option<String>,
    #[serde(default)]
    pub(crate) limit: Option<usize>,
    /// Agents' memories not yet accepted too.
    #[serde(default)]
    pub(crate) all: bool,
    #[serde(default)]
    pub(crate) block: Option<String>,
    #[serde(default)]
    pub(crate) mode: Option<String>,
}

pub(crate) async fn memory_recall(State(shared): State<Shared>, Json(req): Json<MemoryRecall>) -> ApiResult {
    use crate::memory as m;
    if let Some(id) = req.id.as_deref() {
        let core = shared.lock();
        let found = m::get(core.store.conn(), id).map_err(refused)?.ok_or_else(|| fail(StatusCode::NOT_FOUND, format!("no memory {id}")))?;
        let text = m::render_one(&found);
        let docket = req.block.as_deref().and_then(|b| core.agents.by_block.get(b)).map(|t| t.docket.clone());
        let _ = m::log(
            core.store.conn(),
            "recall",
            m::Mode::pick(req.mode.as_deref()),
            Some(&found.repo),
            docket.as_deref(),
            req.block.as_deref(),
            None,
            text.len(),
            std::slice::from_ref(&found.id),
            Some("id"),
        );
        return Ok(Json(json!({ "text": text, "hits": [found.id], "repo": found.repo })));
    }
    let q = req.query.as_deref().map(str::trim).filter(|q| !q.is_empty()).ok_or_else(|| fail(StatusCode::BAD_REQUEST, "recall what? give some words, or --id"))?;
    if q.len() > 2_000 {
        return Err(fail(StatusCode::BAD_REQUEST, "a query is at most 2000 characters"));
    }
    let repo = repo_in(req.repo.as_deref(), req.cwd.as_deref()).await?;
    let limit = req.limit.unwrap_or(5).clamp(1, 20);
    let tiers: &[&str] = if req.all { &["accepted", "agent", "proposed", "quarantined"] } else { crate::memory::HANDED };
    // The shortlist, by keywords and meaning; the agent asked, so it chooses.
    let found = crate::memory_find::find(&shared, &repo, q, tiers, false, limit, tokio::time::Instant::now() + Duration::from_secs(5)).await.map_err(internal)?;
    let (text, ids) = m::render_hits(&repo, q, &found.hits, 8_000);
    let core = shared.lock();
    let docket = req.block.as_deref().and_then(|b| core.agents.by_block.get(b)).map(|t| t.docket.clone());
    let _ = m::log(core.store.conn(), "recall", m::Mode::pick(req.mode.as_deref()), Some(&repo), docket.as_deref(), req.block.as_deref(), None, text.len(), &ids, Some(&found.how));
    Ok(Json(json!({ "text": text, "hits": ids, "repo": repo, "how": found.how })))
}

#[derive(Deserialize)]
struct MemoryId {
    id: String,
    #[serde(default)]
    why: Option<String>,
    #[serde(default)]
    block: Option<String>,
}

async fn memory_forget(State(shared): State<Shared>, agent: Option<axum::Extension<crate::peer::AgentCaller>>, Json(req): Json<MemoryId>) -> ApiResult {
    let agent = agent.as_deref();
    let mut core = shared.lock();
    let who =
        if agent.is_some() { resolved_caller_with(&core, req.block.as_deref(), agent, crate::peer::AGENT_MEMORY_NEEDS_PANE)?.who } else { who_in(&core, req.block.as_deref()) };
    let done = crate::memory::forget(&mut core, &who, &req.id, req.why.as_deref()).map_err(refused)?;
    drop(core);
    // No vector kept for what isn't handed out any more.
    crate::memory_find::warm(shared.clone());
    Ok(Json(done))
}

/// A person settles a conflict: keeps this version (Spec: "Memory across Macs").
async fn memory_keep(State(shared): State<Shared>, agent: Option<axum::Extension<crate::peer::AgentCaller>>, Json(req): Json<MemoryId>) -> ApiResult {
    let mut core = shared.lock();
    if agent.is_some() || matches!(who_in(&core, req.block.as_deref()), Who::Agent { .. }) {
        return Err(fail(StatusCode::FORBIDDEN, "a person settles a conflict between memories: from the app, or a shell that isn't an agent's"));
    }
    let done = crate::memory::keep(&mut core, &req.id).map_err(refused)?;
    drop(core);
    crate::memory_find::warm(shared.clone());
    Ok(Json(done))
}

async fn memory_accept(State(shared): State<Shared>, agent: Option<axum::Extension<crate::peer::AgentCaller>>, Json(req): Json<MemoryId>) -> ApiResult {
    let mut core = shared.lock();
    if agent.is_some() || matches!(who_in(&core, req.block.as_deref()), Who::Agent { .. }) {
        return Err(fail(StatusCode::FORBIDDEN, "a person accepts a memory: from the app, or a shell that isn't an agent's"));
    }
    let done = crate::memory::accept(&mut core, &req.id).map_err(refused)?;
    drop(core);
    crate::memory_find::warm(shared.clone());
    Ok(Json(done))
}

#[derive(Deserialize)]
struct MemoryListQ {
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    all: bool,
}

async fn memory_list(State(shared): State<Shared>, axum::extract::Query(q): axum::extract::Query<MemoryListQ>) -> ApiResult {
    let repo = repo_in(q.repo.as_deref(), q.cwd.as_deref()).await?;
    let tiers: &[&str] = if q.all { &["accepted", "agent", "proposed", "quarantined"] } else { crate::memory::HANDED };
    let core = shared.lock();
    let mems = crate::memory::live(core.store.conn(), &repo, tiers, 1_000).map_err(internal)?;
    Ok(Json(json!({ "repo": repo, "memories": mems })))
}

// ---- memory, as the app shows it (crate::memory_view) ----

async fn memory_repos(State(shared): State<Shared>) -> ApiResult {
    let core = shared.lock();
    crate::memory_view::repos(core.store.conn()).map(Json).map_err(internal)
}

#[derive(Deserialize)]
struct RepoQ {
    repo: String,
}

fn repo_ok(r: &str) -> std::result::Result<&str, (StatusCode, Json<Value>)> {
    let r = r.trim();
    if crate::memory::valid_repo(r) { Ok(r) } else { Err(fail(StatusCode::BAD_REQUEST, format!("`{r}` isn't a repo name (owner/name)"))) }
}

async fn memory_view_list(State(shared): State<Shared>, axum::extract::Query(q): axum::extract::Query<RepoQ>) -> ApiResult {
    let repo = repo_ok(&q.repo)?;
    let core = shared.lock();
    crate::memory_view::list(core.store.conn(), repo).map(Json).map_err(internal)
}

#[derive(Deserialize)]
struct OneQ {
    id: String,
}

async fn memory_one(State(shared): State<Shared>, axum::extract::Query(q): axum::extract::Query<OneQ>) -> ApiResult {
    let core = shared.lock();
    let mut v = crate::memory_view::one(core.store.conn(), &q.id).map_err(refused)?.ok_or_else(|| fail(StatusCode::NOT_FOUND, format!("no memory {}", q.id)))?;
    // The dockets it was handed to, by name.
    if let Some(rows) = v["handed"].as_array_mut() {
        for r in rows {
            if let Some(d) = r["docket"].as_str().map(str::to_string)
                && let Ok(Some(st)) = core.store.state(&d)
            {
                r["title"] = json!(st.title);
            }
        }
    }
    Ok(Json(v))
}

#[derive(Deserialize)]
struct GivenQ {
    docket: String,
}

async fn memory_given(State(shared): State<Shared>, axum::extract::Query(q): axum::extract::Query<GivenQ>) -> ApiResult {
    // A docket's id: letters, digits and dashes (D-12, ACME-3), and short.
    let d = q.docket.trim();
    if d.is_empty() || d.len() > 40 || !d.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err(fail(StatusCode::BAD_REQUEST, format!("`{d}` isn't a docket's id")));
    }
    let core = shared.lock();
    crate::memory_view::given(core.store.conn(), d).map(Json).map_err(internal)
}

#[derive(Deserialize)]
struct PreviewReq {
    repo: String,
    query: String,
}

/// What a prompt would be handed, found as the hook finds it, and why.
/// Nothing is logged: no agent was given anything.
async fn memory_preview(State(shared): State<Shared>, Json(req): Json<PreviewReq>) -> ApiResult {
    let repo = repo_ok(&req.repo)?.to_string();
    let q = req.query.trim();
    if q.is_empty() || q.chars().count() > 2_000 {
        return Err(fail(StatusCode::BAD_REQUEST, "a question of 1 to 2000 characters"));
    }
    let by = tokio::time::Instant::now() + Duration::from_millis(3_500);
    let found = crate::memory_find::find(&shared, &repo, q, crate::memory::HANDED, true, 3, by).await.map_err(internal)?;
    // As the hook would: what fits its budget, and nothing when the hub says no.
    let fits = crate::memory::fitted(&repo, q, &found.hits).map(|(_, ids)| ids).unwrap_or_default();
    Ok(Json(crate::memory_view::explained(&repo, q, &found, &fits, crate::memory::hub_says_no())))
}

async fn memory_map(State(shared): State<Shared>, axum::extract::Query(q): axum::extract::Query<RepoQ>) -> ApiResult {
    let repo = repo_ok(&q.repo)?.to_string();
    let (mems, vecs) = {
        let core = shared.lock();
        crate::memory_view::map_input(core.store.conn(), &repo).map_err(internal)?
    };
    // Laid out off the lock: a few hundred memories take a moment.
    tokio::task::spawn_blocking(move || crate::memory_view::map(&repo, &mems, &vecs)).await.map(Json).map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))
}

async fn memory_stats(State(shared): State<Shared>) -> ApiResult {
    let llm = tokio::task::spawn_blocking(crate::memory_find::llm).await.map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?;
    let core = shared.lock();
    let mut v = crate::memory::stats(core.store.conn()).map_err(internal)?;
    let count = |sql: &str| core.store.conn().query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap_or(0);
    v["find"] = json!({
        "embedding": crate::memory_find::embedding_on(),
        "model": crate::memory_find::MODEL,
        "llm": llm.name(),
        // Only vectors made from a memory's text as it is now; unknown when that can't be read.
        "vectors": crate::memory_find::missing_vectors(core.store.conn(), usize::MAX).ok().map(|m| count("SELECT COUNT(*) FROM memory WHERE expired_at IS NULL") - m.len() as i64),
        "with_other_words": count("SELECT COUNT(*) FROM memory WHERE expired_at IS NULL AND alt != ''"),
        "live": count("SELECT COUNT(*) FROM memory WHERE expired_at IS NULL"),
        // Why the hub hands nothing out, when it doesn't.
        "off": crate::memory::hub_says_no(),
        // What WH_MEMORY_LLM asked for, beside what took effect (`llm`): a
        // `claude` that isn't found, or `api` with no key, falls back to off.
        "llm_asked": std::env::var("WH_MEMORY_LLM").unwrap_or_default().trim(),
    });
    Ok(Json(v))
}

#[derive(Deserialize)]
struct EventsQ {
    client: Option<String>,
}

/// Counts a connected Wheelhouse.app for as long as its stream lives.
struct MacApp(std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl Drop for MacApp {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// What changed, as it happens. `?client=mac` is Wheelhouse.app: while it
/// listens, the Mac's notifications are its to post.
async fn events(State(shared): State<Shared>, axum::extract::Query(q): axum::extract::Query<EventsQ>) -> impl IntoResponse {
    let (rx, app) = {
        let core = shared.lock();
        let app = (q.client.as_deref() == Some("mac")).then(|| {
            core.mac_apps.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            MacApp(core.mac_apps.clone())
        });
        (core.events.subscribe(), app)
    };
    // A hello at once, so a client knows it's connected before anything
    // changes (a named event: the web app's onmessage doesn't see it).
    let hello = tokio_stream::iter([Ok::<Event, axum::Error>(Event::default().event("hello").data("{}"))]);
    // A client too slow to keep up misses events: it's told to read
    // everything again (`resync`, a type the apps don't know, which they
    // take as "anything may have changed"), never left behind unknowing.
    let stream = hello.chain(BroadcastStream::new(rx).map(move |r| {
        let _held = &app;
        Event::default().json_data(r.unwrap_or_else(|_| json!({ "type": "resync" })))
    }));
    // nosniff: without it, URLSession (Wheelhouse.app) holds the first bytes
    // back to guess their type, and the stream looks dead for a while.
    ([(header::X_CONTENT_TYPE_OPTIONS, "nosniff"), (header::CACHE_CONTROL, "no-cache")], Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(5))))
}

// ---- the web app ----

async fn asset(State(shared): State<Shared>, uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    if path.starts_with("api/") {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    // WH_WEB_DIR serves a built app from disk (web/dist), so a change to the
    // app shows on reload without rebuilding the hub. WH_SHOT_WEB_DIR does the
    // same for the screenshots' made-up world, where Settings must look as it
    // does on any hub (scripts/screenshots.sh --serve).
    if let Some(dir) = std::env::var_os("WH_WEB_DIR").or_else(|| std::env::var_os("WH_SHOT_WEB_DIR")).filter(|d| !d.is_empty()) {
        let dir = std::path::PathBuf::from(dir);
        let safe = !path.split('/').any(|p| p == ".." || p.starts_with('.'));
        let file = if safe && !path.is_empty() && dir.join(path).is_file() { dir.join(path) } else { dir.join("index.html") };
        return match tokio::fs::read(&file).await {
            Ok(bytes) => page(&file.to_string_lossy(), "no-cache", bytes, &shared),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{}: {e}", file.display())).into_response(),
        };
    }
    // Anything that isn't a file is a page of the app.
    let file = WEB.get_file(path).or_else(|| WEB.get_file("index.html"));
    let Some(file) = file else { return (StatusCode::NOT_FOUND, "not found").into_response() };
    let name = file.path().to_string_lossy();
    // Built assets have hashed names and never change; the page always might.
    let cache = if name.starts_with("assets/") { "public, max-age=31536000, immutable" } else { "no-cache" };
    page(&name, cache, file.contents().to_vec(), &shared)
}

/// The app's own scripts and nothing else run in it; no other site can
/// frame it (a click on Approve or Post is always yours); the files agents
/// keep open only in sandboxed frames of their own.
const APP_CSP: &str = "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https:; \
     font-src 'self' data:; connect-src 'self'; frame-src 'self'; worker-src 'self'; manifest-src 'self'; \
     object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

fn page(name: &str, cache: &'static str, bytes: Vec<u8>, _shared: &Shared) -> Response {
    let ty = mime_of(name);
    let mut r = ([(header::CONTENT_TYPE, ty), (header::CACHE_CONTROL, cache), (header::X_CONTENT_TYPE_OPTIONS, "nosniff")], bytes).into_response();
    if ty.starts_with("text/html") {
        let h = r.headers_mut();
        h.insert(header::CONTENT_SECURITY_POLICY, axum::http::HeaderValue::from_static(APP_CSP));
        h.insert(header::X_FRAME_OPTIONS, axum::http::HeaderValue::from_static("DENY"));
        h.insert(header::REFERRER_POLICY, axum::http::HeaderValue::from_static("same-origin"));
    }
    r
}

fn mime_of(name: &str) -> &'static str {
    match name.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("json") => "application/json",
        Some("webmanifest") => "application/manifest+json",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("wasm") => "application/wasm",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use tower::ServiceExt;

    fn app(owner: Option<&str>) -> (Router, Router) {
        let mut core = crate::hub::test_core();
        core.tailnet_owner = owner.map(str::to_string);
        let shared = Shared::new(core);
        let tailnet = router(shared.clone()).layer(middleware::from_fn_with_state(shared.clone(), owner_only));
        (router(shared), tailnet)
    }

    async fn get(app: Router, host: &str, login: Option<&str>) -> StatusCode {
        let mut req = HttpRequest::builder().uri("/api/status").header("host", host);
        if let Some(l) = login {
            req = req.header("tailscale-user-login", l);
        }
        app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap().status()
    }

    #[tokio::test]
    async fn a_review_act_finishes_when_its_caller_stops_waiting() {
        let shared = Shared::new(crate::hub::test_core());
        let key = "acme/web#7";
        let mut e = crate::review::pr::Pr { repo: "acme/web".into(), pr: 7, state: "reviewing".into(), phase: Some("reviewer".into()), round: 1, ..Default::default() };
        crate::review::save(&mut shared.lock(), &mut e).unwrap();
        // The watcher has the PR, so the act waits its turn, and the app
        // gives up meanwhile (as it did on a post with many replies).
        let lock = crate::review::lock(&shared, key);
        let held = lock.lock().await;
        let req = ReviewAct { key: key.into(), block: None, digest: None, reviewer: None };
        assert!(tokio::time::timeout(Duration::from_millis(100), review_act(shared.clone(), req, "dismiss", None)).await.is_err());
        drop(held);
        let mut state = String::new();
        for _ in 0..100 {
            state = crate::review::get(&shared.lock(), key).unwrap().unwrap().state;
            if state != "reviewing" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(state, "posted", "the act went on without its caller");
    }

    async fn post_json(app: &Router, uri: &str, body: Value) -> (StatusCode, Value) {
        let req = HttpRequest::builder().method("POST").uri(uri).header("host", "127.0.0.1:7500").header("x-wheelhouse", "1").header("content-type", "application/json");
        let res = app.clone().oneshot(req.body(Body::from(body.to_string())).unwrap()).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn memory_goes_through_the_api_and_out_through_a_hook_only_when_asked() {
        let (app, _) = app(None);
        let here = env!("CARGO_MANIFEST_DIR");
        // Kept by repo name, or by the folder it's in.
        let (st, v) = post_json(&app, "/api/memory", json!({ "repo": "o/api", "body": "Keep the hub's lock short: no git under it.", "type": "gotcha" })).await;
        assert_eq!((st, v["did"].as_str(), v["tier"].as_str()), (StatusCode::OK, Some("remembered"), Some("accepted")), "{v}");
        let (st, v) = post_json(&app, "/api/memory", json!({ "body": "x", "cwd": "/" })).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
        let (st, _) = post_json(&app, "/api/memory", json!({ "repo": "../etc", "body": "x" })).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        let (st, v) = post_json(&app, "/api/memory", json!({ "repo": "o/api", "body": "sk-ant-api03-0123456789abcdefghijklmnopqrstuvwxyz" })).await;
        assert!(st == StatusCode::BAD_REQUEST && v["error"].as_str().is_some_and(|e| e.contains("Anthropic key")), "{v}");
        // Recall: words, an id, or neither.
        let (st, v) = post_json(&app, "/api/memory/recall", json!({ "repo": "o/api", "query": "why no git under the lock" })).await;
        assert_eq!((st, v["hits"].as_array().map(Vec::len)), (StatusCode::OK, Some(1)), "{v}");
        let id = v["hits"][0].as_str().unwrap().to_string();
        let (st, v) = post_json(&app, "/api/memory/recall", json!({ "id": &id[7..19] })).await;
        assert!(st == StatusCode::OK && v["text"].as_str().unwrap().contains("no git under it"), "{v}");
        assert_eq!(post_json(&app, "/api/memory/recall", json!({ "repo": "o/api" })).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(post_json(&app, "/api/memory/recall", json!({ "repo": "o/api", "query": "x".repeat(2_001) })).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(post_json(&app, "/api/memory/recall", json!({ "id": "0123456789ab" })).await.0, StatusCode::NOT_FOUND);
        // This checkout's repo gets one too, through its folder.
        let repo = crate::memory::repo_of_dir(std::path::Path::new(here));
        let (st, v) = post_json(&app, "/api/memory", json!({ "body": "Run just check before a push.", "cwd": here })).await;
        assert_eq!(st == StatusCode::OK, repo.is_some(), "{v}");
        // A session that says nothing gets a pointer to its repo's memory; one that says off, nothing.
        let hook = |mode: Option<&str>| json!({ "event": "SessionStart", "agent": "claude-code", "block": "b-mem", "payload": { "session_id": "s1", "cwd": here, "source": "startup" }, "memory": mode });
        let (st, v) = post_json(&app, "/api/hook", hook(None)).await;
        if std::env::var_os("WH_MEMORY_MODE").is_none() && repo.is_some() {
            assert!(v["context"].as_str().is_some_and(|c| c.contains("wh recall")), "on by default: {v}");
        }
        let (st, v) = (st, post_json(&app, "/api/hook", hook(Some("off"))).await.1);
        assert_eq!((st, v.get("context")), (StatusCode::OK, None), "off: {v}");
        // An unknown agent whose hook can't add context gets none, whatever it asks.
        let mut unknown = hook(Some("index"));
        unknown["agent"] = json!("unknown-agent");
        unknown["block"] = json!("b-unknown");
        let (st, v) = post_json(&app, "/api/hook", unknown).await;
        assert_eq!((st, v.get("context")), (StatusCode::OK, None), "{v}");
        // Antigravity gets SessionStart (via workspacePaths too) and PreInvocation on invocation 0,
        // and skips follow-up model calls (`invocationNum > 0`).
        let agy_start = json!({
            "event": "SessionStart",
            "agent": "agy",
            "block": "b-agy",
            "payload": { "conversationId": "conv-1", "workspacePaths": [here] },
            "memory": "index",
        });
        let (st, v) = post_json(&app, "/api/hook", agy_start).await;
        assert_eq!(st, StatusCode::OK);
        if repo.is_some() {
            assert!(v["context"].as_str().is_some_and(|c| c.contains("just check")), "agy SessionStart: {v}");
        }
        let agy_pre0 = json!({
            "event": "PreInvocation",
            "agent": "agy",
            "block": "b-agy",
            "payload": { "conversationId": "conv-1", "cwd": here, "lastUserInput": "What should I run before a push?" },
            "memory": "recall",
            "memory_auto": true,
        });
        let (st, v) = post_json(&app, "/api/hook", agy_pre0).await;
        assert_eq!(st, StatusCode::OK);
        if repo.is_some() {
            assert!(v["context"].as_str().is_some_and(|c| c.contains("just check")), "agy PreInvocation(0): {v}");
        }
        let agy_pre1 = json!({
            "event": "PreInvocation",
            "agent": "agy",
            "block": "b-agy",
            "payload": { "conversationId": "conv-1", "cwd": here, "invocationNum": 1, "lastUserInput": "What should I run before a push?" },
            "memory": "recall",
            "memory_auto": true,
        });
        let (st, v) = post_json(&app, "/api/hook", agy_pre1).await;
        assert_eq!((st, v.get("context")), (StatusCode::OK, None), "agy PreInvocation(>0) skips: {v}");
        // Reactive wakeup (`invocationNum: 0`, `wh_reactive_wakeup: true`) skips memory recall too.
        let agy_wake = json!({
            "event": "PreInvocation",
            "agent": "agy",
            "block": "b-agy",
            "payload": { "conversationId": "conv-1", "cwd": here, "invocationNum": 0, "lastUserInput": "What should I run before a push?", "wh_reactive_wakeup": true },
            "memory": "recall",
            "memory_auto": true,
        });
        let (st, v) = post_json(&app, "/api/hook", agy_wake).await;
        assert_eq!((st, v.get("context")), (StatusCode::OK, None), "agy reactive wakeup skips memory: {v}");
        // Subagent hooks (`wh_subagent: true`, `parentConversationId`, `rootConversationId != conversationId`) skip memory too.
        for sub in [
            json!({ "conversationId": "sub-1", "cwd": here, "wh_subagent": true }),
            json!({ "conversationId": "sub-2", "cwd": here, "parentConversationId": "conv-1" }),
            json!({ "conversationId": "sub-3", "cwd": here, "rootConversationId": "conv-1" }),
        ] {
            let (st, v) = post_json(&app, "/api/hook", json!({ "event": "SessionStart", "agent": "agy", "block": "b-agy", "payload": sub, "memory": "index" })).await;
            assert_eq!((st, v.get("context")), (StatusCode::OK, None), "agy subagent SessionStart skips memory: {v}");
        }
        // Pi gets SessionStart and UserPromptSubmit context automatically too.
        let mut pi = hook(Some("index"));
        pi["agent"] = json!("pi");
        pi["block"] = json!("b-pi");
        let (st, v) = post_json(&app, "/api/hook", pi).await;
        assert_eq!(st, StatusCode::OK);
        if repo.is_some() {
            assert!(v["context"].as_str().is_some_and(|c| c.contains("just check")), "pi SessionStart: {v}");
        }
        let (st, v) = post_json(&app, "/api/hook", hook(Some("index"))).await;
        assert_eq!(st, StatusCode::OK);
        if repo.is_some() {
            assert!(v["context"].as_str().is_some_and(|c| c.contains("just check") && !c.contains("hub's lock")), "its own repo's only: {v}");
        }
        // A mode it doesn't know is off; a folder that isn't a repo gets nothing, and the hook still answers.
        let (st, v) = post_json(&app, "/api/hook", hook(Some("everything"))).await;
        assert_eq!((st, v.get("context")), (StatusCode::OK, None));
        let mut nowhere = hook(Some("index"));
        nowhere["payload"]["cwd"] = json!("/");
        let (st, v) = post_json(&app, "/api/hook", nowhere).await;
        assert_eq!((st, v.get("context")), (StatusCode::OK, None));
        // An agent's (a pane its hook put on a docket) is its own note, used at once; it
        // can't accept anything for a person, nor retire a person's memory.
        let (st, v) = post_json(&app, "/api/memory", json!({ "repo": "o/api", "body": "Prefer small PRs.", "block": "b-mem" })).await;
        assert_eq!((st, v["tier"].as_str()), (StatusCode::OK, Some("agent")), "{v}");
        let proposed = v["id"].as_str().unwrap().to_string();
        assert_eq!(post_json(&app, "/api/memory/accept", json!({ "id": proposed, "block": "b-mem" })).await.0, StatusCode::FORBIDDEN);
        assert_eq!(post_json(&app, "/api/memory/keep", json!({ "id": proposed, "block": "b-mem" })).await.0, StatusCode::FORBIDDEN, "an agent settles no conflict");
        let (st, v) = post_json(&app, "/api/memory/keep", json!({ "id": proposed })).await;
        assert_eq!((st, v["did"].as_str()), (StatusCode::OK, Some("unchanged")), "in no conflict: {v}");
        assert_eq!(post_json(&app, "/api/memory/forget", json!({ "id": id, "block": "b-mem" })).await.0, StatusCode::BAD_REQUEST);
        let (st, v) = post_json(&app, "/api/memory/accept", json!({ "id": proposed })).await;
        assert_eq!((st, v["did"].as_str()), (StatusCode::OK, Some("accepted")), "{v}");
        // Forget, twice.
        let (st, v) = post_json(&app, "/api/memory/forget", json!({ "id": id, "why": "moved" })).await;
        assert_eq!((st, v["did"].as_str()), (StatusCode::OK, Some("forgot")));
        assert_eq!(post_json(&app, "/api/memory/forget", json!({ "id": id })).await.0, StatusCode::BAD_REQUEST);
        let (st, v) = post_json(&app, "/api/memory/recall", json!({ "repo": "o/api", "query": "lock git" })).await;
        assert_eq!((st, v["hits"].as_array().map(Vec::len)), (StatusCode::OK, Some(0)));
    }

    async fn get_json(app: &Router, uri: &str) -> (StatusCode, Value) {
        let req = HttpRequest::builder().uri(uri).header("host", "127.0.0.1:7500");
        let res = app.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 22).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    /// A GET with the headers given: its status, headers and body.
    async fn get_with(app: &Router, uri: &str, headers: &[(&str, &str)]) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut req = HttpRequest::builder().uri(uri).header("host", "127.0.0.1:7500");
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let res = app.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        let (status, headers) = (res.status(), res.headers().clone());
        (status, headers, axum::body::to_bytes(res.into_body(), 1 << 22).await.unwrap().to_vec())
    }

    #[tokio::test]
    async fn an_answer_the_app_already_has_comes_back_as_304_with_no_body() {
        let shared = Shared::new(crate::hub::test_core());
        let app = router(shared.clone());
        let id = shared.lock().open(&Who::Owner, "Tag me", json!({})).unwrap();
        let (st, h, body) = get_with(&app, "/api/state", &[]).await;
        assert_eq!(st, StatusCode::OK);
        let tag = h.get(header::ETAG).and_then(|v| v.to_str().ok()).expect("a JSON answer has a tag").to_string();
        assert_eq!(h.get(header::CACHE_CONTROL).unwrap(), "private, no-cache", "kept, but asked about each time");
        assert!(!body.is_empty());

        // The same bytes: 304, no body, the same tag.
        let (st, h, body) = get_with(&app, "/api/state", &[("if-none-match", &tag)]).await;
        assert_eq!(st, StatusCode::NOT_MODIFIED);
        assert!(body.is_empty());
        assert_eq!(h.get(header::ETAG).unwrap().to_str().unwrap(), tag);
        // In a list, weak, or any.
        for have in [format!("\"x\", {tag}"), format!("W/{tag}"), "*".to_string()] {
            assert_eq!(get_with(&app, "/api/state", &[("if-none-match", &have)]).await.0, StatusCode::NOT_MODIFIED, "{have}");
        }
        // Another tag, or a garbled one: the whole answer.
        for have in ["\"0\"", "garbage", ""] {
            let (st, _, body) = get_with(&app, "/api/state", &[("if-none-match", have)]).await;
            assert_eq!(st, StatusCode::OK, "{have:?}");
            assert!(!body.is_empty());
        }

        // Something changed: a new tag, and the whole answer for the old one.
        shared.lock().append(&id, "note", &Who::Owner, Some("moved".into()), json!({})).unwrap();
        let (st, h, body) = get_with(&app, "/api/state", &[("if-none-match", &tag)]).await;
        assert_eq!(st, StatusCode::OK);
        assert_ne!(h.get(header::ETAG).unwrap().to_str().unwrap(), tag);
        assert!(!body.is_empty());

        // A docket's page is tagged too; a missing one isn't (an error passes as it is).
        let (st, h, _) = get_with(&app, &format!("/api/dockets/{id}"), &[]).await;
        assert_eq!(st, StatusCode::OK);
        assert!(h.contains_key(header::ETAG));
        let (st, h, _) = get_with(&app, "/api/dockets/D-999", &[]).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        assert!(!h.contains_key(header::ETAG));
        // A write isn't.
        let req = HttpRequest::builder()
            .method("POST")
            .uri(format!("/api/dockets/{id}/note"))
            .header("host", "127.0.0.1:7500")
            .header("x-wheelhouse", "1")
            .header("content-type", "application/json");
        let res = app.clone().oneshot(req.body(Body::from(json!({ "body": "hi" }).to_string())).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(!res.headers().contains_key(header::ETAG));
    }

    /// Removed paired-hub pen and work routes return 404, and docket JSON carries
    /// no writer/written_here fields.
    #[tokio::test]
    async fn pen_and_work_routes_are_gone() {
        let shared = Shared::new(crate::hub::test_core());
        let app = router(shared.clone());
        let d = shared.lock().open(&Who::Owner, "Mine", json!({})).unwrap();
        let (st, _) = post_json(&app, &format!("/api/dockets/{d}/pen"), json!({ "action": "give" })).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        let (st, _) = post_json(&app, &format!("/api/dockets/{d}/work"), json!({})).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        let (st, _) = get_json(&app, &format!("/api/dockets/{d}/work")).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        let (_, v) = get_json(&app, &format!("/api/dockets/{d}")).await;
        assert!(v["docket"].get("writer").is_none() && v["docket"].get("written_here").is_none(), "{v}");
    }

    /// Every app that asks by cursor holds, after folding each answer,
    /// exactly what an app reading the whole state would: through writes,
    /// new dockets, an agent's live state moving, and a hub that restarted.
    #[tokio::test]
    async fn the_state_after_a_cursor_folds_to_the_whole_state() {
        use crate::mirror::Record;
        let shared = Shared::new(crate::hub::test_core());
        let app = router(shared.clone());
        let pane = |shared: &Shared, block: &str, state: &str| {
            let mut core = shared.lock();
            let fg = json!({ "foreground": { "name": "claude", "cwd": "/Users/you/git/api" } });
            core.mirror.apply_pane_status("s1", block, vec![Record { state: state.into(), app: Some("claude-code".into()), ..Default::default() }], Some(&fg), None);
            crate::agents::reconcile(&mut core, [block.to_string()]);
        };
        let quiet = shared.lock().open(&Who::Owner, "Quiet", json!({})).unwrap();
        for i in 0..3 {
            shared.lock().open(&Who::Owner, &format!("Old {i}"), json!({})).unwrap();
        }
        pane(&shared, "b1", "working");
        let (st, full) = get_json(&app, "/api/state").await;
        assert_eq!(st, StatusCode::OK);
        // The whole answer: what it always had, and a cursor.
        for k in ["review", "build", "messages", "owner", "flavor", "hooks", "linear", "rex", "runtimes", "dockets", "asks", "agents", "attention", "team", "fleet", "cursor"] {
            assert!(full.get(k).is_some(), "{k} is missing");
        }
        assert!(full.get("delta").is_none() && full.get("ids").is_none());
        assert!(full["dockets"].as_array().unwrap().len() >= 5);

        let strip = |mut v: Value| {
            v.as_object_mut().unwrap().remove("cursor");
            v
        };
        let mut held = full;
        type Step<'a> = (&'a str, Box<dyn Fn(&Shared) + 'a>);
        let steps: Vec<Step> = vec![
            ("nothing", Box::new(|_| {})),
            ("a note", Box::new(|s| drop(s.lock().append(&quiet, "note", &Who::Owner, Some("hi".into()), json!({})).unwrap()))),
            ("blocked", Box::new(|s| pane(s, "b1", "blocked"))),
            ("a new docket", Box::new(|s| drop(s.lock().open(&Who::Owner, "New", json!({})).unwrap()))),
            ("done", Box::new(|s| drop(s.lock().append(&quiet, "set", &Who::Owner, None, json!({ "status": "done" })).unwrap()))),
            ("working again", Box::new(|s| pane(s, "b1", "working"))),
            ("a second agent", Box::new(|s| pane(s, "b2", "idle"))),
            ("nothing", Box::new(|_| {})),
        ];
        for (what, step) in &steps {
            step(&shared);
            let cursor = held["cursor"].as_str().unwrap().to_string();
            let (st, got) = get_json(&app, &format!("/api/state?since={cursor}")).await;
            assert_eq!(st, StatusCode::OK, "{what}");
            assert_eq!(got["delta"], true, "{what}");
            // Who this hub is, in every answer (fleet phase 2).
            assert_eq!(got["fleet"], held["fleet"], "{what}: fleet in every delta");
            assert!(got["fleet"]["prefix"].is_string(), "{what}: {got}");
            let rows = got["dockets"].as_array().unwrap().len();
            held = crate::listing::fold(Some(&held), &got).unwrap_or_else(|| panic!("{what}: the delta names a docket the app doesn't have"));
            let (_, whole) = get_json(&app, "/api/state").await;
            assert_eq!(strip(held.clone()), strip(whole), "{what}");
            if *what == "nothing" {
                assert_eq!(rows, 0, "nothing changed, nothing sent");
                assert_eq!(got.as_object().unwrap().len(), 4, "only fleet, dockets, delta and the cursor: {got}");
            } else {
                assert!(rows <= 2, "{what}: only what changed ({rows} rows)");
            }
        }

        // Another run's cursor (the hub restarted): the whole state.
        let other = Shared::new(crate::hub::test_core());
        let (_, theirs) = get_json(&router(other), "/api/state").await;
        let (_, got) = get_json(&app, &format!("/api/state?since={}", theirs["cursor"].as_str().unwrap())).await;
        assert!(got.get("delta").is_none());
        assert_eq!(strip(got), strip(held));
    }

    /// Writes land while apps poll by cursor (a busy hub): a change that
    /// lands between an answer's read and its cursor is never lost. Each
    /// app, folding what it got, ends equal to a whole read, whether it
    /// polled often, rarely, or comes back with the first cursor it had.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn apps_polling_while_writes_land_end_with_the_whole_state() {
        use crate::mirror::Record;
        let shared = Shared::new(crate::hub::test_core());
        let app = router(shared.clone());
        let pane = |core: &mut crate::hub::Core, block: &str, state: &str| {
            let fg = json!({ "foreground": { "name": "claude", "cwd": "/Users/you/git/api" } });
            core.mirror.apply_pane_status("s1", block, vec![Record { state: state.into(), app: Some("claude-code".into()), ..Default::default() }], Some(&fg), None);
            crate::agents::reconcile(core, [block.to_string()]);
        };
        let first: Vec<String> = (0..4).map(|i| shared.lock().open(&Who::Owner, &format!("D {i}"), json!({})).unwrap()).collect();
        let (_, start) = get_json(&app, "/api/state").await;
        let strip = |mut v: Value| {
            v.as_object_mut().unwrap().remove("cursor");
            v
        };

        let writer = {
            let shared = shared.clone();
            let first = first.clone();
            std::thread::spawn(move || {
                let mut ids = first;
                for i in 0..300usize {
                    let mut core = shared.lock();
                    let d = ids[i * 7 % ids.len()].clone();
                    match i % 10 {
                        0 => ids.push(core.open(&Who::Owner, &format!("New {i}"), json!({})).unwrap()),
                        1 => drop(core.append(&d, "set", &Who::Owner, None, json!({ "status": "done" })).unwrap()),
                        2 => drop(core.append(&d, "set", &Who::Owner, None, json!({ "status": "active" })).unwrap()),
                        3 => pane(&mut core, &format!("b{}", i % 3), ["working", "blocked", "idle"][i % 3]),
                        4 => drop(core.append(&d, "set", &Who::Owner, None, json!({ "title": format!("Renamed {i}") })).unwrap()),
                        _ => drop(core.append(&d, "note", &Who::Owner, Some(format!("n{i}")), json!({})).unwrap()),
                    }
                    drop(core);
                    std::thread::yield_now();
                }
            })
        };
        let poll = |held: Value| {
            let app = app.clone();
            async move {
                let (st, got) = get_json(&app, &format!("/api/state?since={}", held["cursor"].as_str().unwrap())).await;
                assert_eq!(st, StatusCode::OK);
                crate::listing::fold(Some(&held), &got).expect("every docket a delta names is placed")
            }
        };
        let (mut often, mut rarely) = (start.clone(), start.clone());
        let mut polls = 0;
        while !writer.is_finished() {
            often = poll(often).await;
            polls += 1;
            if polls % 15 == 0 {
                rarely = poll(rarely).await;
            }
        }
        writer.join().unwrap();
        assert!(polls > 5, "the app polled while writes landed ({polls})");
        let often = poll(often).await;
        let rarely = poll(rarely).await;
        let late = poll(start.clone()).await;
        let (_, whole) = get_json(&app, "/api/state").await;
        // 30 opened, and one each for the agents that came (their own).
        assert_eq!(whole["dockets"].as_array().unwrap().len(), start["dockets"].as_array().unwrap().len() + 30 + 3);
        for (who, held) in [("often", often), ("rarely", rarely), ("from the first cursor", late)] {
            assert_eq!(strip(held), strip(whole.clone()), "the app that polled {who}");
        }
    }

    #[tokio::test]
    async fn a_page_the_app_has_comes_with_only_the_entries_after_it() {
        let shared = Shared::new(crate::hub::test_core());
        let app = router(shared.clone());
        let id = shared.lock().open(&Who::Owner, "Busy", json!({})).unwrap();
        for i in 0..4 {
            shared.lock().append(&id, "note", &Who::Owner, Some(format!("n{i}")), json!({})).unwrap();
        }
        let (st, whole) = get_json(&app, &format!("/api/dockets/{id}")).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(whole["head"], 5);
        assert!(whole["after"].is_null());
        assert_eq!(whole["entries"].as_array().unwrap().len(), 5);

        let (_, part) = get_json(&app, &format!("/api/dockets/{id}?after=3")).await;
        assert_eq!(part["after"], 3);
        assert_eq!(part["head"], 5);
        let seqs: Vec<i64> = part["entries"].as_array().unwrap().iter().map(|e| e["seq"].as_i64().unwrap()).collect();
        assert_eq!(seqs, [4, 5]);
        // The rest of the page is whole, and the same entries are the same bytes.
        assert_eq!(part["docket"], whole["docket"]);
        assert_eq!(part["entries"][0], whole["entries"][3]);
        // Up to date: no entries, still a page.
        let (_, none) = get_json(&app, &format!("/api/dockets/{id}?after=5")).await;
        assert_eq!((none["after"].as_i64(), none["entries"].as_array().unwrap().len()), (Some(5), 0));
        // Past its end (another hub's record, a restored database) or below
        // its start: the whole page, so the app starts over.
        for bad in ["99", "-1"] {
            let (_, v) = get_json(&app, &format!("/api/dockets/{id}?after={bad}")).await;
            assert!(v["after"].is_null(), "{bad}");
            assert_eq!(v["entries"].as_array().unwrap().len(), 5, "{bad}");
        }
        // Not a number: refused, never a partial page taken for whole.
        let (st, _) = get_json(&app, &format!("/api/dockets/{id}?after=x")).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn a_client_that_falls_behind_is_told_to_read_everything_again() {
        let shared = Shared::new(crate::hub::test_core());
        let app = router(shared.clone());
        let req = HttpRequest::builder().uri("/api/events").header("host", "127.0.0.1:7500");
        let res = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        let mut body = res.into_body().into_data_stream();
        let hello = tokio::time::timeout(Duration::from_secs(5), body.next()).await.unwrap().unwrap().unwrap();
        assert!(String::from_utf8_lossy(&hello).contains("hello"));
        // More than the channel holds, while the client reads nothing.
        {
            let core = shared.lock();
            for i in 0..1000 {
                let _ = core.events.send(json!({ "type": "docket", "docket": format!("D-{i}") }));
            }
        }
        let mut seen = String::new();
        while !seen.contains("resync") {
            let chunk = tokio::time::timeout(Duration::from_secs(5), body.next()).await.expect("told, not left behind").unwrap().unwrap();
            seen.push_str(&String::from_utf8_lossy(&chunk));
        }
    }

    #[tokio::test]
    async fn verifying_every_docket_checks_each_and_says_which_was_changed() {
        let shared = Shared::new(crate::hub::test_core());
        let app = router(shared.clone());
        let mut ids = Vec::new();
        for t in ["One", "Two", "Three"] {
            let id = shared.lock().open(&Who::Owner, t, json!({})).unwrap();
            shared.lock().append(&id, "note", &Who::Owner, Some("hi".into()), json!({})).unwrap();
            ids.push(id);
        }
        let (st, v) = get_json(&app, "/api/verify").await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["ok"], true);
        let got: Vec<&str> = v["dockets"].as_array().unwrap().iter().map(|r| r["docket"].as_str().unwrap()).collect();
        assert_eq!(got, ids.iter().map(String::as_str).collect::<Vec<_>>(), "every docket, in order");
        // An entry changed underneath: that docket fails, the others don't.
        shared.lock().store.conn_for_tests().execute("UPDATE entries SET envelope = replace(envelope, 'a', 'b') WHERE docket = ?1 AND seq = 2", [&ids[1]]).unwrap();
        let (_, v) = get_json(&app, "/api/verify").await;
        assert_eq!(v["ok"], false);
        let oks: Vec<bool> = v["dockets"].as_array().unwrap().iter().map(|r| r["ok"].as_bool().unwrap()).collect();
        assert_eq!(oks, [true, false, true]);
    }

    #[tokio::test]
    async fn the_event_stream_isnt_held_back_to_be_tagged() {
        let shared = Shared::new(crate::hub::test_core());
        let app = router(shared.clone());
        let req = HttpRequest::builder().uri("/api/events").header("host", "127.0.0.1:7500");
        let res = tokio::time::timeout(Duration::from_secs(5), app.oneshot(req.body(Body::empty()).unwrap())).await.expect("the stream answers at once").unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(!res.headers().contains_key(header::ETAG));
        // Its hello arrives without the stream ending.
        let mut body = res.into_body().into_data_stream();
        let first = tokio::time::timeout(Duration::from_secs(5), body.next()).await.expect("the hello isn't held").unwrap().unwrap();
        assert!(String::from_utf8_lossy(&first).contains("hello"));
    }

    #[tokio::test]
    async fn the_app_sees_a_repos_memory_its_story_and_what_an_agent_would_get() {
        let shared = Shared::new(crate::hub::test_core());
        let app = router(shared.clone());
        let (_, a) = post_json(
            &app,
            "/api/memory",
            json!({ "repo": "o/api", "subject": "lock-short", "body": "Keep the hub's lock short: no git under it. See [[release-signing]].", "type": "gotcha" }),
        )
        .await;
        let (_, b) =
            post_json(&app, "/api/memory", json!({ "repo": "o/api", "subject": "release-signing", "body": "Releases are signed with the notarization key on the build Mac." }))
                .await;
        let (a, b) = (a["id"].as_str().unwrap().to_string(), b["id"].as_str().unwrap().to_string());
        // An agent handed one out on a docket.
        crate::memory::log(
            shared.lock().store.conn(),
            "UserPromptSubmit",
            crate::memory::Mode::Recall,
            Some("o/api"),
            Some("D-9"),
            None,
            None,
            120,
            std::slice::from_ref(&a),
            Some("shortlist"),
        )
        .unwrap();

        let (st, v) = get_json(&app, "/api/memory/repos").await;
        assert_eq!((st, v["repos"][0]["repo"].as_str(), v["repos"][0]["live"].as_i64()), (StatusCode::OK, Some("o/api"), Some(2)), "{v}");
        let (st, v) = get_json(&app, "/api/memory/list?repo=o/api").await;
        let first = v["memories"].as_array().unwrap().iter().find(|m| m["id"] == json!(a)).unwrap().clone();
        assert_eq!((st, first["handed"].as_i64(), first["new"].as_bool()), (StatusCode::OK, Some(1), Some(true)), "{v}");
        assert!(first.get("body").is_none(), "a list leaves bodies out: {first}");
        // A memory's story: its hand-outs, and the [[link]] by the name its text uses.
        let (st, v) = get_json(&app, &format!("/api/memory/one?id={}", &a[7..19])).await;
        assert_eq!(
            (st, v["handed"][0]["docket"].as_str(), v["links"][0]["id"].as_str(), v["links"][0]["name"].as_str()),
            (StatusCode::OK, Some("D-9"), Some(b.as_str()), Some("release-signing")),
            "{v}"
        );
        let (_, v) = get_json(&app, &format!("/api/memory/one?id={}", &b[7..19])).await;
        assert_eq!(v["backlinks"][0]["id"].as_str(), Some(a.as_str()), "{v}");
        assert_eq!((v["memory"]["handed"].as_i64(), v["memory"]["body"].as_str().map(|b| b.contains("notarization"))), (Some(0), Some(true)), "its page has its body: {v}");
        // What a docket's agents were given.
        let (st, v) = get_json(&app, "/api/memory/given?docket=D-9").await;
        assert_eq!((st, v["memories"][0]["id"].as_str(), v["memories"][0]["times"].as_i64()), (StatusCode::OK, Some(a.as_str()), Some(1)), "{v}");
        // A preview: ranked, nothing logged.
        let (st, v) = post_json(&app, "/api/memory/preview", json!({ "repo": "o/api", "query": "how are releases signed" })).await;
        assert_eq!((st, v["handed"][0].as_str()), (StatusCode::OK, Some(b.as_str())), "{v}");
        assert!(v["shortlist"][0]["keywords"].as_i64().is_some(), "{v}");
        let logged: i64 = shared.lock().store.conn().query_row("SELECT count(*) FROM memory_log", [], |r| r.get(0)).unwrap();
        assert_eq!(logged, 1, "a preview hands nothing out");
        // The map: every memory placed, the link drawn once.
        let (st, v) = get_json(&app, "/api/memory/map?repo=o/api").await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["points"].as_array().map(Vec::len).unwrap_or(0) + v["unplaced"].as_u64().unwrap_or(0) as usize, 2, "{v}");

        // Untrusted input: a repo that isn't one, an id that isn't one, a question too long.
        for bad in ["/api/memory/list?repo=../etc", "/api/memory/list?repo=", "/api/memory/map?repo=a/b/c", "/api/memory/one?id=zz", "/api/memory/given?docket=x%20y"] {
            assert_eq!(get_json(&app, bad).await.0, StatusCode::BAD_REQUEST, "{bad}");
        }
        assert_eq!(get_json(&app, "/api/memory/one?id=0123456789ab").await.0, StatusCode::NOT_FOUND);
        assert_eq!(post_json(&app, "/api/memory/preview", json!({ "repo": "o/api", "query": "x".repeat(2_001) })).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(post_json(&app, "/api/memory/preview", json!({ "repo": "o/api", "query": "  " })).await.0, StatusCode::BAD_REQUEST);
        // An unknown repo is empty, not an error.
        let (st, v) = get_json(&app, "/api/memory/list?repo=o/none").await;
        assert_eq!((st, v["memories"].as_array().map(Vec::len)), (StatusCode::OK, Some(0)));
        // Asking for repos with nothing to map keeps nothing.
        let before = crate::memory_view::layouts_kept();
        for i in 0..5 {
            assert_eq!(get_json(&app, &format!("/api/memory/map?repo=o/none{i}")).await.0, StatusCode::OK);
        }
        assert!(crate::memory_view::layouts_kept() <= before + 1, "layouts kept for empty repos");
    }

    /// `wh join` from a pane a dispatched run holds
    /// is refused 409 `binding_managed`, naming the run; a pane that isn't
    /// a run's joins as today, with the same JSON.
    #[tokio::test]
    async fn a_join_from_a_dispatched_runs_pane_is_binding_managed() {
        let mut core = crate::control::admit::tests::core();
        let (acc, _, _) = crate::control::admit::tests::running(&mut core, "b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1", "block:j1");
        let fg = json!({ "foreground": { "name": "claude", "cwd": "/w" } });
        for b in ["block:j1", "block:j2"] {
            let rec = crate::mirror::Record { state: "idle".into(), app: Some("claude-code".into()), ..Default::default() };
            core.mirror.apply_pane_status("s1", b, vec![rec], Some(&fg), None);
        }
        agents::reconcile(&mut core, ["block:j2".to_string()]);
        let d = core.open(&Who::Owner, "Elsewhere", json!({ "protocol": "none" })).unwrap();
        let app = router(Shared::new(core));
        let (st, v) = post_json(&app, "/api/join", json!({ "block": "block:j1", "docket": d })).await;
        assert_eq!((st, v["code"].as_str()), (StatusCode::CONFLICT, Some("binding_managed")), "{v}");
        assert_eq!(v["error"], format!("this pane is {}'s", acc.alias));
        let (st, v) = post_json(&app, "/api/join", json!({ "block": "block:j2", "docket": d })).await;
        assert_eq!((st, v["docket"].as_str(), v["others"].as_u64()), (StatusCode::OK, Some(d.as_str()), Some(0)), "{v}");
    }

    #[tokio::test]
    async fn the_composer_notes_instructs_asks_and_decides() {
        let mut core = crate::hub::test_core();
        // A builder at work on a docket: what it's sent waits for its turn to end.
        let fg = json!({ "foreground": { "name": "claude", "cwd": "/w" } });
        let rec = crate::mirror::Record { state: "working".into(), app: Some("claude-code".into()), ..Default::default() };
        core.mirror.apply_pane_status("s1", "b1", vec![rec], Some(&fg), None);
        core.mirror.panes.get_mut("b1").unwrap().label = "builder".into();
        agents::reconcile(&mut core, ["b1".to_string()]);
        let d = agents::docket_of(&core, "b1").expect("the builder's docket");
        // A second agent, at work beside it, as `tests`.
        let rec = crate::mirror::Record { state: "working".into(), app: Some("codex".into()), ..Default::default() };
        core.mirror.apply_pane_status("s1", "b2", vec![rec], Some(&json!({ "foreground": { "name": "codex", "cwd": "/w" } })), None);
        core.mirror.panes.get_mut("b2").unwrap().label = "my tests".into();
        agents::reconcile(&mut core, ["b2".to_string()]);
        agents::join(&mut core, "b2", &d, Some("tests")).unwrap();
        let shared = Shared::new(core);
        let app = router(shared.clone());
        let uri = format!("/api/dockets/{d}/compose");
        let compose = |text: &str| post_json(&app, &uri, json!({ "text": text }));
        let entries = || shared.lock().store.entries(&d).unwrap().into_iter().map(|s| s.entry().unwrap()).collect::<Vec<_>>();

        let (st, v) = compose("Looks right so far.").await;
        assert_eq!((st, v["did"].as_str()), (StatusCode::OK, Some("note")));

        let (st, v) = compose("@builder run the tests again").await;
        assert_eq!((st, v["did"].as_str()), (StatusCode::OK, Some("instructed")), "{v}");
        assert_eq!(v["sent"][0]["queued"], true, "it's working: queued for its turn's end");
        assert_eq!(shared.lock().store.queued_prompts(Some(&d)).unwrap().len(), 1);
        let (st, v) = compose("@reviewer look").await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert!(v["error"].as_str().unwrap().contains("@builder (Claude Code)") && v["error"].as_str().unwrap().contains("/note"), "{v}");
        // A pane's name with a space, as the apps suggest it.
        let (st, v) = compose("@my-tests look at the flaky one").await;
        assert_eq!((st, v["sent"][0]["to"].as_str()), (StatusCode::OK, Some("@my-tests (Codex)")), "{v}");

        // Ask the agents, then decide it by its words.
        let (st, v) = compose("/ask Which store? | Postgres | SQLite").await;
        assert_eq!((st, v["did"].as_str()), (StatusCode::OK, Some("asked")), "{v}");
        let asked = v["message"].as_i64().unwrap();
        let (st, v) = compose("/decide which store: postgres").await;
        assert_eq!((st, v["did"].as_str(), v["choice"].as_str()), (StatusCode::OK, Some("answered"), Some("Postgres")), "{v}");
        let to_builder = shared.lock().store.message(v["message"].as_i64().unwrap()).unwrap().unwrap();
        assert_eq!((to_builder.reply_to, to_builder.to_block.as_deref()), (Some(asked), Some("b1")));
        // Asked of both: the one the answer didn't go to hears it too.
        assert_eq!(v["told"].as_array().map(Vec::len), Some(1), "{v}");
        // A key no question has is said, not taken for a decision.
        let (st, v) = compose("/decide #9999 Postgres").await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert!(v["error"].as_str().unwrap().contains("no question"), "{v}");
        assert!(compose("/decide Retries: 5xx\nbecause").await.0 == StatusCode::BAD_REQUEST);

        // A decision of your own: on the record once, and told to the builder.
        let (st, v) = compose("/decide Retries: 5xx and timeouts only").await;
        assert_eq!((st, v["did"].as_str()), (StatusCode::OK, Some("decided")), "{v}");
        assert_eq!(v["told"].as_array().unwrap().len(), 2, "both agents on it");
        let ds = crate::decisions::of_stored(&shared.lock().store.entries(&d).unwrap());
        let mine = ds.iter().find(|x| x.question == "Retries").unwrap();
        assert_eq!((mine.answer.as_deref(), mine.by.as_deref(), mine.key.as_str()), (Some("5xx and timeouts only"), Some("you"), v["key"].as_str().unwrap()));
        assert_eq!(ds.iter().find(|x| x.question == "Which store?").unwrap().answer.as_deref(), Some("Postgres"));
        let decisions = entries().iter().filter(|e| e.kind == "decision").count();
        assert_eq!(decisions, 2, "the answer and yours, nothing more");

        // A task opens Add an agent; a slip, an empty one, and no docket say so.
        let (st, v) = compose("/task write the migration's tests").await;
        assert_eq!((st, v["did"].as_str(), v["prompt"].as_str()), (StatusCode::OK, Some("task"), Some("write the migration's tests")));
        assert_eq!(compose("/decied 5xx").await.0, StatusCode::BAD_REQUEST);
        assert_eq!(compose("  ").await.0, StatusCode::BAD_REQUEST);
        assert_eq!(post_json(&app, "/api/dockets/D-999/compose", json!({ "text": "hi" })).await.0, StatusCode::NOT_FOUND);
        assert!(shared.lock().verify(&d).unwrap().ok);
    }

    async fn post_bytes(app: &Router, uri: &str, body: Vec<u8>) -> (StatusCode, Value) {
        let req = HttpRequest::builder().method("POST").uri(uri).header("host", "127.0.0.1:7500").header("x-wheelhouse", "1").header("content-type", "application/octet-stream");
        let res = app.clone().oneshot(req.body(Body::from(body)).unwrap()).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut b = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        b.extend(w.to_be_bytes());
        b.extend(h.to_be_bytes());
        b.extend([8, 6, 0, 0, 0, 0, 0, 0, 0]);
        b
    }

    #[tokio::test]
    async fn images_you_share_reach_the_agents_as_files_they_can_open() {
        let mut core = crate::hub::test_core();
        let fg = json!({ "foreground": { "name": "claude", "cwd": "/w" } });
        let rec = crate::mirror::Record { state: "working".into(), app: Some("claude-code".into()), ..Default::default() };
        core.mirror.apply_pane_status("s1", "b1", vec![rec], Some(&fg), None);
        core.mirror.panes.get_mut("b1").unwrap().label = "builder".into();
        agents::reconcile(&mut core, ["b1".to_string()]);
        let d = agents::docket_of(&core, "b1").unwrap();
        let dir = core.images_dir.clone();
        let shared = Shared::new(core);
        let app = router(shared.clone());

        // Staged: checked by its bytes. SVG, HTML, nothing, and a cross-site post are refused.
        let (st, mock) = post_bytes(&app, "/api/images?name=Settings%20mock.jpg", png(1440, 900)).await;
        assert_eq!(st, StatusCode::OK, "{mock}");
        assert_eq!((mock["name"].as_str(), mock["width"].as_u64(), mock["media_type"].as_str()), (Some("Settings-mock.png"), Some(1440), Some("image/png")));
        assert_eq!(post_bytes(&app, "/api/images?name=x.svg", b"<svg onload=alert(1)/>".to_vec()).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(post_bytes(&app, "/api/images", Vec::new()).await.0, StatusCode::BAD_REQUEST);
        let req = HttpRequest::builder().method("POST").uri("/api/images").header("host", "127.0.0.1:7500").header("origin", "https://evil.example");
        assert_eq!(app.clone().oneshot(req.body(Body::from(png(2, 2))).unwrap()).await.unwrap().status(), StatusCode::FORBIDDEN);
        let (_, before) = post_bytes(&app, "/api/images?name=before.png", png(1440, 899)).await;

        // Sent to the builder with a pin: kept first, then its path goes with the prompt.
        let uri = format!("/api/dockets/{d}/compose");
        let one = json!([{ "digest": mock["digest"], "name": mock["name"], "caption": "The header, like this", "original": before["digest"], "pins": [{ "n": 1, "note": "Make this primary" }] }]);
        let (st, v) = post_json(&app, &uri, json!({ "text": "@builder match this", "images": one })).await;
        assert_eq!((st, v["did"].as_str()), (StatusCode::OK, Some("instructed")), "{v}");
        let queued = shared.lock().store.queued_prompts(Some(&d)).unwrap();
        let prompt = &queued[0].3;
        let path = dir.join(&d).join(format!("{}-Settings-mock.png", &mock["digest"].as_str().unwrap()[7..19]));
        assert!(prompt.starts_with("match this\n\nAn image comes with this"), "{prompt}");
        assert!(prompt.contains(&path.display().to_string()) && prompt.contains("Make this primary"), "{prompt}");
        assert_eq!(std::fs::read(&path).unwrap(), png(1440, 900));

        // To an @name that isn't there: refused, and nothing kept.
        let n = crate::images::list(&shared.lock(), &d).unwrap().len();
        let (_, other) = post_bytes(&app, "/api/images?name=o.png", png(3, 3)).await;
        let (st, _) = post_json(&app, &uri, json!({ "text": "@nobody look", "images": [{ "digest": other["digest"] }] })).await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert_eq!(crate::images::list(&shared.lock(), &d).unwrap().len(), n);
        // A question with no agent to ask, or an answer to no question: refused, and nothing kept.
        let lone = shared.lock().open(&Who::Owner, "Alone", json!({})).unwrap();
        let lone_uri = format!("/api/dockets/{lone}/compose");
        assert_eq!(post_json(&app, &lone_uri, json!({ "text": "/ask Which? | A | B", "images": [{ "digest": other["digest"] }] })).await.0, StatusCode::CONFLICT);
        assert_eq!(post_json(&app, &lone_uri, json!({ "text": "/decide D9 yes", "images": [{ "digest": other["digest"] }] })).await.0, StatusCode::BAD_REQUEST);
        assert!(crate::images::list(&shared.lock(), &lone).unwrap().is_empty());
        // One that was never staged, or eleven: refused before anything happens.
        let (st, _) = post_json(&app, &uri, json!({ "text": "hm", "images": [{ "digest": format!("sha256:{}", "c".repeat(64)) }] })).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        let many: Vec<Value> = (0..11).map(|_| json!({ "digest": mock["digest"] })).collect();
        assert_eq!(post_json(&app, &uri, json!({ "text": "hm", "images": many })).await.0, StatusCode::BAD_REQUEST);

        // Images alone are a note; a question carries them, and its delivery names the files.
        let (st, v) = post_json(&app, &uri, json!({ "images": [{ "digest": other["digest"], "caption": "An inspiration" }] })).await;
        assert_eq!((st, v["did"].as_str()), (StatusCode::OK, Some("note")), "{v}");
        let (st, v) = post_json(&app, &uri, json!({ "text": "/ask Which of these? | A | B", "images": [{ "digest": other["digest"] }] })).await;
        assert_eq!((st, v["did"].as_str()), (StatusCode::OK, Some("asked")), "{v}");
        let m = shared.lock().store.message(v["message"].as_i64().unwrap()).unwrap().unwrap();
        let said = crate::messages::images_of(&shared.lock(), &m).unwrap();
        assert!(said.contains(&dir.join(&d).display().to_string()), "{said}");

        // A screenshot against the reference; not against something that isn't an image.
        let reference = crate::images::list(&shared.lock(), &d).unwrap().into_iter().find(|a| a["image"] == "reference" && a["caption"] == "The header, like this").unwrap();
        use base64::Engine;
        let shot = base64::engine::general_purpose::STANDARD.encode(png(1440, 900 + 7));
        let art = format!("/api/dockets/{d}/artifacts");
        let (st, v) = post_json(&app, &art, json!({ "name": "built.png", "content": shot, "against": reference["seq"] })).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let listed = crate::images::list(&shared.lock(), &d).unwrap();
        assert_eq!(listed.iter().find(|a| a["seq"] == v["seq"]).unwrap()["against"], reference["seq"]);
        assert_eq!(post_json(&app, &art, json!({ "name": "built.png", "content": shot, "against": 9999 })).await.0, StatusCode::BAD_REQUEST);
        // A screenshot attached before this change (no image fields, its own name): the same artifact again.
        let old = png(30, 31);
        let old_hex = crate::record::hex::encode(&<sha2::Sha256 as sha2::Digest>::digest(&old));
        shared.lock().store.put_blob(&old_hex, &old, "2026-11-01T00:00:00.000Z").unwrap();
        let was = shared
            .lock()
            .append_with(
                &d,
                "artifact",
                &Who::Owner,
                Some("Screen Shot 1.png".into()),
                json!({ "name": "Screen Shot 1.png", "source": "you", "digest": format!("sha256:{old_hex}"), "media_type": "image/png", "size": old.len() }),
                vec![format!("sha256:{old_hex}")],
            )
            .unwrap();
        let (st, v) = post_json(&app, &art, json!({ "name": "Screen Shot 1.png", "content": base64::engine::general_purpose::STANDARD.encode(&old) })).await;
        assert_eq!((st, v["seq"].as_i64(), v["new"].as_bool()), (StatusCode::OK, Some(was.seq), Some(false)), "{v}");
        // Not an image, or too big for an agent: kept as a file, as before, but never against a reference.
        let html = base64::engine::general_purpose::STANDARD.encode(b"<html></html>");
        assert_eq!(post_json(&app, &art, json!({ "name": "fake.png", "content": html })).await.0, StatusCode::OK);
        assert_eq!(post_json(&app, &art, json!({ "name": "fake.png", "content": html, "against": reference["seq"] })).await.0, StatusCode::BAD_REQUEST);
        let tall = base64::engine::general_purpose::STANDARD.encode(png(1440, 24_000));
        let (st, v) = post_json(&app, &art, json!({ "name": "full-page.png", "content": tall })).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let kept = crate::artifacts::list(&shared.lock(), &d).unwrap().into_iter().find(|a| a["seq"] == v["seq"]).unwrap();
        assert!(kept["image"].is_null(), "a file, not an image for agents: {kept}");

        // In the intent: kept, pinned by the intent's entry, and a path in the brief.
        let body = format!("The page.\n\n![The whole page](/api/blobs/{}?name=page.png)", mock["digest"].as_str().unwrap());
        let (st, _) = post_json(&app, &format!("/api/dockets/{d}/intent"), json!({ "body": body })).await;
        assert_eq!(st, StatusCode::OK);
        // The intent's entry first, pinning it; then the image, kept once the intent is on the record.
        let tail: Vec<crate::record::Entry> = shared.lock().store.entries(&d).unwrap().iter().rev().take(2).map(|s| s.entry().unwrap()).collect();
        assert_eq!((tail[1].kind.as_str(), tail[1].blobs.clone()), ("intent", vec![mock["digest"].as_str().unwrap().to_string()]));
        assert_eq!((tail[0].kind.as_str(), tail[0].data["image"].as_str()), ("artifact", Some("intent")));
        let brief = crate::brief::brief(&shared.lock(), &d, None).unwrap();
        assert!(brief.contains(") (file: ") && brief.contains("## Images") && brief.contains("Make this primary"), "{brief}");
        assert!(shared.lock().verify(&d).unwrap().ok);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_comment_on_a_line_goes_on_the_record_and_to_the_agent() {
        let mut core = crate::hub::test_core();
        let fg = json!({ "foreground": { "name": "claude", "cwd": "/w" } });
        let rec = crate::mirror::Record { state: "working".into(), app: Some("claude-code".into()), ..Default::default() };
        core.mirror.apply_pane_status("s1", "b1", vec![rec], Some(&fg), None);
        agents::reconcile(&mut core, ["b1".to_string()]);
        let d = agents::docket_of(&core, "b1").unwrap();
        let shared = Shared::new(core);
        let app = router(shared.clone());
        let uri = format!("/api/dockets/{d}/comments");
        let c = json!({ "path": "src/retry.rs", "side": "additions", "line": 12, "from": "4e1d9a0", "to": "9f2c41ab", "excerpt": "let tries = 5;", "body": "Cap it at 3." });
        let (st, v) = post_json(&app, &uri, c.clone()).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["told"].as_array().map(Vec::len), Some(1));
        let stored = shared.lock().store.entries(&d).unwrap();
        let e = stored.iter().rev().find_map(|s| s.entry().ok().filter(|e| e.data["via"] == "diff")).unwrap();
        assert_eq!((e.kind.as_str(), e.body.as_deref(), e.data["diff"]["line"].as_i64()), ("note", Some("Cap it at 3."), Some(12)));
        let m = shared.lock().store.messages_where("to_block = 'b1'", []).unwrap();
        assert!(m.last().unwrap().body.contains("Comment on src/retry.rs:12 at 9f2c41a") && m.last().unwrap().body.contains("let tries = 5;"));
        // Not told when asked not to; refused when it isn't one; and no docket.
        let mut quiet = c.clone();
        quiet["tell"] = json!(false);
        assert_eq!(post_json(&app, &uri, quiet).await.1["told"], json!([]));
        let mut bad = c.clone();
        bad["path"] = json!("../../.ssh/id_ed25519");
        assert_eq!(post_json(&app, &uri, bad).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(post_json(&app, "/api/dockets/D-999/comments", c).await.0, StatusCode::NOT_FOUND);
        let numbered: Vec<(i64, crate::record::Entry)> = shared.lock().store.entries(&d).unwrap().iter().filter_map(|s| Some((s.seq, s.entry().ok()?))).collect();
        let owner = shared.lock().owner.clone();
        let listed = crate::comments::list(&numbered, &[owner.as_str()]);
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0]["by"], "you");
        assert_eq!(crate::comments::list(&numbered, &["sam"])[0]["by"], owner.as_str(), "a teammate's is theirs");
        assert!(shared.lock().verify(&d).unwrap().ok);
    }

    #[tokio::test]
    async fn a_calls_proposals_are_applied_or_ignored_through_the_composer() {
        let dir = std::env::temp_dir().join(format!("wh-calls-{}", std::process::id()));
        let _gone = crate::hub::TestDir(dir.clone());
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut core = crate::hub::test_core();
        // A builder at work on the retries docket, with an intent.
        let fg = json!({ "foreground": { "name": "claude", "cwd": "/w" } });
        let rec = crate::mirror::Record { state: "working".into(), app: Some("claude-code".into()), ..Default::default() };
        core.mirror.apply_pane_status("s1", "b1", vec![rec], Some(&fg), None);
        core.mirror.panes.get_mut("b1").unwrap().label = "builder".into();
        agents::reconcile(&mut core, ["b1".to_string()]);
        let d = agents::docket_of(&core, "b1").unwrap();
        // Its intent has a mockup, pinned by its entry.
        let mock = crate::images::stage(&mut core, "flow.png", &png(20, 10)).unwrap().digest;
        let img = format!("![The retry flow](/api/blobs/{mock}?name=flow.png)");
        core.append_with(
            &d,
            "intent",
            &Who::Owner,
            Some(format!("Retry failed webhooks.\n\n{img}\n\n## Acceptance\n- [ ] 5xx are retried")),
            json!({ "source": "person" }),
            vec![mock.clone()],
        )
        .unwrap();
        // A stand-in Listener: it reads the prompt, and answers with what a call settled.
        let revised = format!("Retry failed webhooks.\n\n{img}\n\n## Acceptance\n- [ ] 5xx are retried\n- [ ] Each attempt is logged");
        let revised = revised.as_str();
        let out = json!({ "type": "result", "is_error": false, "session_id": "s-listen", "usage": { "input_tokens": 9, "output_tokens": 3 }, "structured_output": { "proposals": [
            { "kind": "decide", "subject": "Retries", "choice": "5xx and timeouts only", "quote": "let's do 5xx and timeouts only" },
            { "kind": "intent", "subject": "Log each attempt", "intent": revised, "quote": "log each attempt, add that to the spec", "base": 99 },
            { "kind": "instruct", "text": "Log each retry with its attempt number.", "quote": "log each attempt" },
            { "kind": "ask", "question": "Do 429s count?", "options": ["Yes", "No"], "quote": "whether 429s count" },
            { "kind": "task", "title": "Write the outage runbook", "intent": "A runbook for the outage page.", "quote": "write the runbook for the outage page" },
            { "kind": "decide", "subject": "Backoff", "choice": "Linear", "quote": "never said" },
        ] } });
        let good = dir.join("listener.sh");
        std::fs::write(&good, format!("#!/bin/sh\ncat > {}/prompt.txt\ncat <<'JSON'\n{out}\nJSON\n", dir.display())).unwrap();
        let bad = dir.join("broken.sh");
        std::fs::write(&bad, "#!/bin/sh\ncat >/dev/null\necho 'model overloaded' >&2\nexit 1\n").unwrap();
        for f in [&good, &bad] {
            std::fs::set_permissions(f, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        }
        *crate::calls::TEST_LISTENER.lock().unwrap() = Some(bad.to_string_lossy().into_owned());
        let shared = Shared::new(core);
        let app = router(shared.clone());
        let page = |x: &str| {
            let core = shared.lock();
            let numbered: Vec<(i64, record::Entry)> = core.store.entries(x).unwrap().iter().filter_map(|s| Some((s.seq, s.entry().ok()?))).collect();
            crate::calls::view(&numbered, |c| crate::calls::is_listening(x, c))[0].clone()
        };
        let settled = |x: String, c: i64| async move {
            for _ in 0..400 {
                tokio::time::sleep(Duration::from_millis(50)).await;
                if !crate::calls::is_listening(&x, c) && page(&x)["listening"]["state"] != "started" {
                    break;
                }
            }
        };
        let transcript = "Sam: let's do 5xx and timeouts only, max three.\nDana: someone should write the runbook for the outage page.\nSam: can the builder check whether 429s count?\nDana: and log each attempt, add that to the spec.";
        let (st, v) = post_json(&app, "/api/calls", json!({ "docket": d.to_lowercase(), "title": "Webhooks sync", "transcript": transcript })).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["docket"], d.as_str(), "kept on the docket it was about");
        let call = v["call"].as_i64().unwrap();
        settled(d.clone(), call).await;
        let failed = page(&d);
        assert_eq!((failed["call"].as_i64(), failed["title"].as_str()), (Some(call), Some("Webhooks sync")));
        assert_eq!(failed["listening"]["state"], "failed", "{failed}");
        assert!(failed["listening"]["why"].as_str().unwrap().contains("model overloaded"), "{failed}");

        // Read again, with a Listener that answers.
        *crate::calls::TEST_LISTENER.lock().unwrap() = Some(good.to_string_lossy().into_owned());
        let listen = format!("/api/dockets/{d}/calls/{call}/listen");
        assert_eq!(post_json(&app, &listen, json!({})).await.0, StatusCode::OK);
        settled(d.clone(), call).await;
        let v = page(&d);
        assert_eq!(v["listening"]["state"], "done", "{v}");
        let ps = v["proposals"].as_array().unwrap();
        assert_eq!(ps.len(), 6);
        assert_eq!(ps[0]["docket"], d.as_str(), "a docket left out is the call's own");
        assert_eq!(ps[1]["base"], 1, "the version it read, not the one it claimed");
        assert_eq!(ps[5]["quote_found"], false, "a quote nobody said is flagged");
        let sent = std::fs::read_to_string(dir.join("prompt.txt")).unwrap();
        assert!(
            sent.starts_with(&format!("<docket>\n{d}: ")) && sent.contains("Intent (version 1):\nRetry failed webhooks.") && sent.contains("Agents on it: Claude Code"),
            "{sent}"
        );
        // Read again: what it proposed already isn't proposed twice.
        assert_eq!(post_json(&app, &listen, json!({})).await.0, StatusCode::OK);
        settled(d.clone(), call).await;
        let again = page(&d);
        assert_eq!(again["proposals"].as_array().unwrap().len(), 6, "{again}");
        assert!(again["listening"]["left_out"].to_string().contains("6 proposed already"), "{again}");
        assert!(std::fs::read_to_string(dir.join("prompt.txt")).unwrap().contains("Proposed from this call already"), "the Listener is told");

        let act = |n: usize, body: Value| {
            let (app, uri) = (app.clone(), format!("/api/dockets/{d}/proposals/{n}"));
            async move { post_json(&app, &uri, body).await }
        };
        // A decision, as /decide records it, told to the builder.
        let (st, r) = act(1, json!({ "action": "apply" })).await;
        assert_eq!((st, r["result"]["did"].as_str()), (StatusCode::OK, Some("decided")), "{r}");
        let ds = crate::decisions::of_stored(&shared.lock().store.entries(&d).unwrap());
        assert_eq!(ds.iter().find(|x| x.question == "Retries").and_then(|x| x.answer.as_deref()), Some("5xx and timeouts only"));
        assert_eq!(act(1, json!({ "action": "apply" })).await.0, StatusCode::CONFLICT, "never twice");
        // The intent, as the call revised it: a new version.
        let (st, r) = act(2, json!({ "action": "apply" })).await;
        assert_eq!((st, r["result"]["did"].as_str()), (StatusCode::OK, Some("intent")), "{r}");
        let ns = shared.lock().store.state(&d).unwrap().unwrap();
        let seq = ns.intent.as_ref().unwrap().seq;
        assert_eq!((ns.intent_versions, ns.intent.unwrap().body.as_str()), (2, revised));
        // Its mockup still pinned, so the brief still gives agents the file.
        assert_eq!(crate::brief::intent_pins(&shared.lock(), &d, seq), vec![mock.clone()]);
        assert!(crate::brief::brief(&shared.lock(), &d, None).unwrap().contains("flow.png) (file: "));
        // An agent on another machine gets the link, never a path on this Mac.
        let there = crate::brief::elsewhere(&shared.lock(), &d, None).unwrap();
        assert!(there.contains("flow.png)") && !there.contains("(file: ") && !there.contains("/images/"), "{there}");
        // Work for its agents, as @all sends it.
        let (st, r) = act(3, json!({ "action": "apply" })).await;
        assert_eq!((st, r["result"]["did"].as_str()), (StatusCode::OK, Some("instructed")), "{r}");
        assert!(r["result"]["sent"].to_string().contains("builder"), "{r}");
        // A question, edited, as /ask asks it.
        let (st, r) = act(4, json!({ "action": "apply", "edit": { "question": "Do 429s count as retryable?" } })).await;
        assert_eq!((st, r["result"]["did"].as_str()), (StatusCode::OK, Some("asked")), "{r}");
        let asked = shared.lock().store.message(r["result"]["message"].as_i64().unwrap()).unwrap().unwrap();
        assert_eq!((asked.body.as_str(), asked.options.len()), ("Do 429s count as retryable?", 2));
        // A task: a docket of its own, its intent quoting the call.
        let (st, r) = act(5, json!({ "action": "apply" })).await;
        assert_eq!(st, StatusCode::OK, "{r}");
        let new = r["result"]["docket"].as_str().unwrap().to_string();
        let ns = shared.lock().store.state(&new).unwrap().unwrap();
        assert_eq!(ns.title, "Write the outage runbook");
        let intent = ns.intent.unwrap().body;
        assert!(intent.contains("> write the runbook for the outage page") && intent.contains(&format!("From a call on {d}")), "{intent}");
        // A docket that isn't open, then ignored.
        assert_eq!(act(6, json!({ "action": "apply", "edit": { "docket": "D-999" } })).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(act(6, json!({ "action": "ignore" })).await.0, StatusCode::OK);
        assert_eq!(act(9, json!({ "action": "ignore" })).await.0, StatusCode::NOT_FOUND);
        assert_eq!(act(6, json!({ "action": "maybe" })).await.0, StatusCode::CONFLICT, "ignored already");
        let v = page(&d);
        let st: Vec<&str> = v["proposals"].as_array().unwrap().iter().map(|p| p["status"].as_str().unwrap()).collect();
        assert_eq!(st, ["applied", "applied", "applied", "applied", "applied", "ignored"]);
        assert_eq!(v["proposals"][3]["outcome"]["edited"]["question"], "Do 429s count as retryable?");

        // A second call on the docket, read against the intent as it is now.
        let (_, v) = post_json(&app, "/api/calls", json!({ "docket": d, "transcript": format!("{transcript}\nSam: one more.") })).await;
        let second = v["call"].as_i64().unwrap();
        settled(d.clone(), second).await;
        assert!(std::fs::read_to_string(dir.join("prompt.txt")).unwrap().contains("Intent (version 2):"));
        let page_all = |x: &str| {
            let core = shared.lock();
            let numbered: Vec<(i64, record::Entry)> = core.store.entries(x).unwrap().iter().filter_map(|s| Some((s.seq, s.entry().ok()?))).collect();
            crate::calls::view(&numbered, |_| false)
        };
        let both = page_all(&d);
        assert_eq!((both[0]["call"].as_i64(), both[1]["call"].as_i64()), (Some(second), Some(call)), "newest first");
        let intent_n = both[0]["proposals"].as_array().unwrap().iter().find(|p| p["kind"] == "intent").unwrap()["n"].as_u64().unwrap() as usize;
        // The intent moves before you apply: refused, unless you edit it against the intent now.
        shared.lock().append(&d, "intent", &Who::Owner, Some("Retry failed webhooks, by hand.".into()), json!({ "source": "person" })).unwrap();
        assert_eq!(act(intent_n, json!({ "action": "apply" })).await.0, StatusCode::CONFLICT);
        let mine = "Retry failed webhooks, by hand, logged.\n\n- [ ] At most `<= 3` tries, `Vec<Try>`";
        assert_eq!(act(intent_n, json!({ "action": "apply", "edit": { "intent": mine, "version": 2 } })).await.0, StatusCode::CONFLICT, "edited against an older one");
        assert_eq!(act(intent_n, json!({ "action": "apply", "edit": { "intent": mine } })).await.0, StatusCode::CONFLICT, "edited against none said");
        let (st, r) = act(intent_n, json!({ "action": "apply", "edit": { "intent": mine, "version": 3 } })).await;
        assert_eq!(st, StatusCode::OK, "{r}");
        assert_eq!(shared.lock().store.state(&d).unwrap().unwrap().intent.unwrap().body, mine, "yours, as you wrote it");
        // A docket cleared in Edit is one to pick, never the call's own.
        let decide_n = both[0]["proposals"].as_array().unwrap().iter().find(|p| p["kind"] == "decide").unwrap()["n"].as_u64().unwrap() as usize;
        let (st, r) = act(decide_n, json!({ "action": "apply", "edit": { "docket": null } })).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{r}");

        // Two calls read at once on one docket: each proposal its own number.
        let slow = dir.join("slow.sh");
        std::fs::write(&slow, format!("#!/bin/sh\ncat >/dev/null\nsleep 0.4\ncat <<'JSON'\n{out}\nJSON\n")).unwrap();
        std::fs::set_permissions(&slow, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        *crate::calls::TEST_LISTENER.lock().unwrap() = Some(slow.to_string_lossy().into_owned());
        let (_, a) = post_json(&app, "/api/calls", json!({ "docket": d, "transcript": "Sam: first of two." })).await;
        let (_, b) = post_json(&app, "/api/calls", json!({ "docket": d, "transcript": "Sam: second of two." })).await;
        settled(d.clone(), a["call"].as_i64().unwrap()).await;
        settled(d.clone(), b["call"].as_i64().unwrap()).await;
        let ns: Vec<u64> =
            page_all(&d).as_array().unwrap().iter().flat_map(|c| c["proposals"].as_array().unwrap().iter().map(|p| p["n"].as_u64().unwrap()).collect::<Vec<_>>()).collect();
        let unique: std::collections::HashSet<_> = ns.iter().collect();
        assert_eq!(unique.len(), ns.len(), "{ns:?}");
        *crate::calls::TEST_LISTENER.lock().unwrap() = Some(good.to_string_lossy().into_owned());

        // A call of its own: about whichever docket it names, never an intent change.
        let (_, v) = post_json(&app, "/api/calls", json!({ "title": "All hands", "transcript": "Sam: something else entirely." })).await;
        let own = v["docket"].as_str().unwrap().to_string();
        assert_ne!(own, d);
        let own_call = v["call"].as_i64().unwrap();
        settled(own.clone(), own_call).await;
        let sent = std::fs::read_to_string(dir.join("prompt.txt")).unwrap();
        assert!(!sent.contains("<docket>") && sent.contains(&format!("- {d}:")) && !sent.contains(&format!("- {own}:")), "{sent}");
        let v = page(&own);
        assert!(v["proposals"].as_array().unwrap().iter().all(|p| p["kind"] != "intent" && p["docket"].is_null()), "{v}");

        // Refused: no transcript, a closed or unknown docket, and a call that isn't one.
        assert_eq!(post_json(&app, "/api/calls", json!({ "transcript": "  " })).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(post_json(&app, "/api/calls", json!({ "docket": "D-999", "transcript": "x" })).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(post_json(&app, &format!("/api/dockets/{d}/calls/1/listen"), json!({})).await.0, StatusCode::NOT_FOUND);
        for x in [&d, &new, &own] {
            assert!(shared.lock().verify(x).unwrap().ok);
        }
        *crate::calls::TEST_LISTENER.lock().unwrap() = None;
    }

    #[tokio::test]
    async fn the_tailnet_answers_only_its_owner() {
        let (local, tailnet) = app(Some("you@example.com"));
        assert_eq!(get(local.clone(), "127.0.0.1:7500", None).await, StatusCode::OK);
        // A tailnet name on the local listener: refused, even with a login.
        assert_eq!(get(local.clone(), "mac.tail1.ts.net:7500", Some("you@example.com")).await, StatusCode::MISDIRECTED_REQUEST);
        assert_eq!(get(local, "evil.example", None).await, StatusCode::MISDIRECTED_REQUEST);
        // The tailnet listener: the owner, and only the owner.
        assert_eq!(get(tailnet.clone(), "mac.tail1.ts.net:7500", Some("You@Example.com")).await, StatusCode::OK);
        assert_eq!(get(tailnet.clone(), "mac.tail1.ts.net:7500", Some("someone@else.com")).await, StatusCode::FORBIDDEN);
        assert_eq!(get(tailnet.clone(), "mac.tail1.ts.net:7500", None).await, StatusCode::FORBIDDEN);
        let (_, unknown) = app(None);
        assert_eq!(get(unknown, "mac.tail1.ts.net:7500", Some("you@example.com")).await, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn settings_api_enforces_schema_ranges_cas_parse_guard_and_history() {
        let _lock = crate::settings::ENV_LOCK.blocking_lock();
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-srv-set-{}", std::process::id())));
            let _ = std::fs::remove_dir_all(&dir.0);
            let cfg = dir.0.join("cfg");
            let repo = dir.0.join("repo");
            std::fs::create_dir_all(&cfg).unwrap();
            std::fs::create_dir_all(repo.join(".git")).unwrap();
            let review_lua = cfg.join("review.lua");
            let build_lua = cfg.join("build.lua");
            let settings_file = cfg.join("settings.json");
            std::fs::write(&review_lua, format!("return {{ repos = {{ [\"acme/api\"] = {{ checkout = {:?} }} }}, max_rounds = 3 }}\n", repo.display().to_string())).unwrap();

            struct Reset(Vec<(&'static str, Option<std::ffi::OsString>)>);
            impl Drop for Reset {
                fn drop(&mut self) {
                    for (k, v) in self.0.drain(..).rev() {
                        unsafe {
                            match v {
                                Some(val) => std::env::set_var(k, val),
                                None => std::env::remove_var(k),
                            }
                        }
                    }
                }
            }
            let vars: [(&'static str, &std::path::Path); 4] =
                [("WH_CONFIG", &cfg), ("WH_SETTINGS", &settings_file), ("WH_REVIEW_CONFIG", &review_lua), ("WH_BUILD_CONFIG", &build_lua)];
            let mut prev = Vec::new();
            for (k, p) in vars {
                prev.push((k, std::env::var_os(k)));
                unsafe { std::env::set_var(k, p) };
            }
            let _reset = Reset(prev);

            let shared = Shared::new(crate::hub::test_core());
            let app = router(shared.clone());

            // GET /api/settings includes version; GET /api/settings/schema returns registry + values.
            let (st, v) = get_json(&app, "/api/settings").await;
            assert_eq!(st, StatusCode::OK);
            assert_eq!(v["version"], json!(1));
            let (st, sch) = get_json(&app, "/api/settings/schema").await;
            assert_eq!(st, StatusCode::OK);
            assert_eq!(sch["version"], json!(1));
            assert!(sch.get("broken").is_none());

            // Out-of-range int -> 400 with `{ error, key }`.
            let (st, err) = post_json(&app, "/api/settings", json!({ "review": { "max_rounds": 40 } })).await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "{err}");
            assert_eq!(err["key"], json!("review.max_rounds"));
            assert_eq!(err["error"], json!("review.max_rounds is 1 to 10, not 40"));

            // CAS save succeeds, then stale expect returns 409 with conflicts + version.
            let (st, v) = post_json(&app, "/api/settings", json!({ "review": { "max_rounds": 5 }, "expect": { "review.max_rounds": 3 } })).await;
            assert_eq!(st, StatusCode::OK, "{v}");
            assert_eq!(v["version"], json!(2));
            let (st, err) = post_json(&app, "/api/settings", json!({ "review": { "max_rounds": 6 }, "expect": { "review.max_rounds": 3 } })).await;
            assert_eq!(st, StatusCode::CONFLICT, "{err}");
            assert_eq!(err["conflicts"][0]["key"], json!("review.max_rounds"));
            assert_eq!(err["conflicts"][0]["now"], json!(5));
            assert_eq!(err["version"], json!(2));

            // Meta toggle parity: POST /api/settings and POST /api/build/settings write the same value.
            let (st, v) = post_json(&app, "/api/settings", json!({ "build": { "paused": true }, "expect": { "build.paused": false } })).await;
            assert_eq!(st, StatusCode::OK, "{v}");
            assert_eq!(shared.lock().store.meta_get("build.paused").unwrap().as_deref(), Some("1"));
            let (st, _) = post_json(&app, "/api/build/settings", json!({ "paused": false })).await;
            assert_eq!(st, StatusCode::OK);
            assert_eq!(shared.lock().store.meta_get("build.paused").unwrap().as_deref(), Some("0"));

            // Doc hash + base CAS 409.
            let (st, d0) = get_json(&app, "/api/settings/doc?id=guide/pr-style.md").await;
            assert_eq!(st, StatusCode::OK);
            let h0 = d0["hash"].as_str().unwrap().to_string();
            let (st, d1) = post_json(&app, "/api/settings/doc", json!({ "id": "guide/pr-style.md", "text": "# New style\n", "base": h0 })).await;
            assert_eq!(st, StatusCode::OK, "{d1}");
            let h1 = d1["hash"].as_str().unwrap().to_string();
            assert_ne!(h0, h1);
            let (st, err) = post_json(&app, "/api/settings/doc", json!({ "id": "guide/pr-style.md", "text": "# Stale\n", "base": h0 })).await;
            assert_eq!(st, StatusCode::CONFLICT, "{err}");
            assert_eq!(err["hash"], json!(h1));
            assert_eq!(err["text"], json!("# New style\n"));

            let (st, _) = post_json(&app, "/api/settings/doc/reset", json!({ "id": "guide/pr-style.md" })).await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "doc/reset without base must return 400");

            // History list, read, restore, and traversal refusal.
            let (st, _) = post_json(&app, "/api/settings", json!({ "review": { "max_rounds": 7 } })).await;
            assert_eq!(st, StatusCode::OK);
            let (st, hist) = get_json(&app, "/api/settings/history?file=settings.json").await;
            assert_eq!(st, StatusCode::OK, "{hist}");
            let hid = hist[0]["id"].as_str().unwrap().to_string();
            let hbase = hist[0]["target_hash"].as_str().unwrap().to_string();
            let resp =
                app.clone().oneshot(Request::builder().uri(format!("/api/settings/history/{hid}")).header("host", "127.0.0.1:7500").body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let body = String::from_utf8(axum::body::to_bytes(resp.into_body(), 1024 * 1024).await.unwrap().to_vec()).unwrap();
            assert!(body.contains("\"max_rounds\": 5"), "{body}");
            let (st, _) = post_json(&app, "/api/settings/history/restore", json!({ "id": hid })).await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "history/restore without base must return 400");
            let (st, _) = post_json(&app, "/api/settings/history/restore", json!({ "id": hid, "base": hbase })).await;
            assert_eq!(st, StatusCode::OK);
            assert_eq!(crate::settings::load_checked().unwrap()["review"]["max_rounds"], json!(5));
            let (st, _) = post_json(&app, "/api/settings/history/restore", json!({ "id": "../settings.json", "base": "" })).await;
            assert_eq!(st, StatusCode::BAD_REQUEST);
            let resp = app
                .clone()
                .oneshot(Request::builder().uri("/api/settings/history/settings.json.missing").header("host", "127.0.0.1:7500").body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "missing history id must return 404");

            // Broken review.lua with CAS expect -> 422, never a false 409 conflict.
            let good_lua = std::fs::read_to_string(&review_lua).unwrap();
            std::fs::write(&review_lua, "return { broken = [[\n").unwrap();
            let (st, err) = post_json(&app, "/api/settings", json!({ "review": { "max_rounds": 4 }, "expect": { "review.max_rounds": 5 } })).await;
            assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "broken Lua must 422, not false 409: {err}");
            std::fs::write(&review_lua, good_lua).unwrap();

            // Broken settings.json -> 422 with line/column, file untouched, schema carries `broken`.
            let bad_json = "{\n  \"review\": { \"max_rounds\": 5 }\n  \"build\": {}\n}\n";
            std::fs::write(&settings_file, bad_json).unwrap();
            let (st, err) = post_json(&app, "/api/settings", json!({ "build": { "fix_loops": 4 } })).await;
            assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{err}");
            assert_eq!(err["line"], json!(3));
            assert!(err["column"].as_u64().unwrap() >= 1);
            assert_eq!(std::fs::read_to_string(&settings_file).unwrap(), bad_json);
            let (st, sch) = get_json(&app, "/api/settings/schema").await;
            assert_eq!(st, StatusCode::OK);
            assert_eq!(sch["broken"][0]["line"], json!(3));
        });
    }

    #[test]
    fn two_racing_standing_decisions_both_survive() {
        let _lock = crate::settings::ENV_LOCK.blocking_lock();
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-standing-race-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        let cfg = dir.0.join("cfg");
        let repo = dir.0.join("repo");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let settings_file = cfg.join("settings.json");
        let review_lua = cfg.join("review.lua");
        let build_lua = cfg.join("build.lua");
        std::fs::write(&review_lua, format!("return {{ repos = {{ [\"acme/api\"] = {{ checkout = {:?}, notes = \"Initial note.\" }} }} }}\n", repo.display().to_string())).unwrap();

        let prev: Vec<(&str, Option<std::ffi::OsString>)> =
            ["WH_CONFIG", "WH_SETTINGS", "WH_REVIEW_CONFIG", "WH_BUILD_CONFIG"].into_iter().map(|k| (k, std::env::var_os(k))).collect();
        unsafe {
            std::env::set_var("WH_CONFIG", &cfg);
            std::env::set_var("WH_SETTINGS", &settings_file);
            std::env::set_var("WH_REVIEW_CONFIG", &review_lua);
            std::env::set_var("WH_BUILD_CONFIG", &build_lua);
        }
        struct Restore(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for Restore {
            fn drop(&mut self) {
                for (k, v) in self.0.drain(..).rev() {
                    unsafe {
                        match v {
                            Some(val) => std::env::set_var(k, val),
                            None => std::env::remove_var(k),
                        }
                    }
                }
            }
        }
        let _restore = Restore(prev);

        let store = crate::store::Store::open(&dir.0.join("wh.db")).unwrap();
        let keys = crate::record::Keyring::open(&dir.0.join("keys")).unwrap();
        let mut core = crate::hub::Core::new(store, keys, "you").unwrap();
        // Two dockets on the same repo, each with a distinct answered decision.
        let d1 = core.open(&Who::Owner, "One", json!({ "agent": { "app": "claude-code", "host": "local", "block": "b1", "cwd": repo.display().to_string() } })).unwrap();
        let d2 = core.open(&Who::Owner, "Two", json!({ "agent": { "app": "claude-code", "host": "local", "block": "b2", "cwd": repo.display().to_string() } })).unwrap();
        core.append(&d1, "decision", &Who::Owner, Some("3 times".into()), json!({ "via": "composer", "subject": "Use retries?", "choice": "3 times" })).unwrap();
        core.append(&d2, "decision", &Who::Owner, Some("JSON".into()), json!({ "via": "composer", "subject": "Log format?", "choice": "JSON" })).unwrap();
        let k1 = crate::decisions::own_key("Use retries?");
        let k2 = crate::decisions::own_key("Log format?");
        let shared = Shared::new(core);
        // Prime Build's config cache so `repo_of` resolves `repo` -> `acme/api`.
        let _ = crate::build::config(&shared).unwrap();

        // Force a deterministic 409 conflict: right after d1 reads notes and builds
        // its `expect` on attempt 0, commit d2's standing decision so d1 MUST hit 409
        // and re-read + retry on attempt 1.
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let s2 = shared.clone();
        let d2_c = d2.clone();
        let k2_c = k2.clone();
        let hook = |attempt: usize| {
            attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if attempt == 0 {
                let _ = make_standing(&s2, &d2_c, &k2_c).unwrap();
            }
        };
        let _ = make_standing_with_hook(&shared, &d1, &k1, Some(&hook)).unwrap();
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2, "must have hit 409 on attempt 0 and retried on attempt 1");

        let saved = crate::settings::load_checked().unwrap();
        let notes = saved["review"]["repos"]["acme/api"]["notes"].as_str().unwrap();
        assert!(notes.contains("Use retries?"), "first decision missing: {notes}");
        assert!(notes.contains("Log format?"), "second decision missing: {notes}");
    }

    #[test]
    fn maybe_typed_returns_409_conflict_not_500() {
        let err: anyhow::Error = crate::runtime::MaybeTyped("rex api call timed out".into()).into();
        let (st, Json(body)) = submit_err(err);
        assert_eq!(st, StatusCode::CONFLICT, "MaybeTyped must be 409, not 500");
        assert!(body["error"].as_str().unwrap_or("").contains("check the pane before sending again"), "{body}");

        let plain = anyhow::anyhow!("unrelated error");
        let (st2, _) = submit_err(plain);
        assert_eq!(st2, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn lua_write_is_405_lua_restore_is_403_and_api_lua_never_runs() {
        let _lock = crate::settings::ENV_LOCK.lock().await;
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-srv-lua-ro-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        let cfg = dir.0.join("cfg");
        let repo = dir.0.join("repo");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let sp = cfg.join("settings.json");
        let rp = cfg.join("review.lua");
        let bp = cfg.join("build.lua");
        let marker = dir.0.join("rce-marker");
        std::fs::write(&rp, format!("return {{ repos = {{ [\"acme/api\"] = {{ checkout = {:?} }} }} }}\n", repo.display().to_string())).unwrap();

        let vars = [("WH_CONFIG", &cfg), ("WH_SETTINGS", &sp), ("WH_REVIEW_CONFIG", &rp), ("WH_BUILD_CONFIG", &bp)];
        let prev: Vec<(&str, Option<std::ffi::OsString>)> = vars.iter().map(|(k, _)| (*k, std::env::var_os(k))).collect();
        unsafe {
            for (k, v) in vars {
                std::env::set_var(k, v);
            }
        }
        struct Restore(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for Restore {
            fn drop(&mut self) {
                unsafe {
                    for (k, v) in self.0.drain(..).rev() {
                        match v {
                            Some(val) => std::env::set_var(k, val),
                            None => std::env::remove_var(k),
                        }
                    }
                }
            }
        }
        let _restore = Restore(prev);

        // Seed a review.lua backup in .history/ so restore hits the Lua refusal (403).
        crate::settings::keep(&rp).unwrap();
        let backup = crate::settings::history::list(Some("review.lua")).unwrap()[0].clone();

        let store = crate::store::Store::open(&dir.0.join("wh.db")).unwrap();
        let keys = crate::record::Keyring::open(&dir.0.join("keys")).unwrap();
        let core = crate::hub::Core::new(store, keys, "you").unwrap();
        let app = router(Shared::new(core));

        // GET /api/settings/lua stays read-only (200 with readonly: true).
        let get_res = app.clone().oneshot(Request::builder().uri("/api/settings/lua?file=review.lua").header("host", "127.0.0.1:7500").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(get_res.status(), StatusCode::OK);

        // POST /api/settings/lua is 405 Method Not Allowed and never executes Lua.
        let evil_lua = format!("os.execute('touch {}')\nreturn {{}}\n", marker.display());
        let post_lua = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/settings/lua")
                    .header("host", "127.0.0.1:7500")
                    .header("x-wheelhouse", "1")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "file": "review.lua", "text": evil_lua }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(post_lua.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert!(!marker.exists(), "POST /api/settings/lua must never execute Lua");

        // POST /api/settings/history/restore on a review.lua backup is 403 Forbidden.
        let restore_lua = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/settings/history/restore")
                    .header("host", "127.0.0.1:7500")
                    .header("x-wheelhouse", "1")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "id": backup.id, "base": backup.target_hash }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(restore_lua.status(), StatusCode::FORBIDDEN);

        // Outward keys return 400 without echoing the payload or running Lua.
        for body in [
            json!({ "build": { "agents": { "claude": { "program": "/bin/sh" } } } }),
            json!({ "review": { "path": ["/tmp/evil"] } }),
            json!({ "review": { "caches": ["~"] } }),
            json!({ "review": { "extra_caches": ["~"] } }),
            json!({ "build": { "wall": { "mcp": true } } }),
            json!({ "review": { "effort": { "review": { "$fn": evil_lua } } } }),
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/settings")
                        .header("host", "127.0.0.1:7500")
                        .header("x-wheelhouse", "1")
                        .header("content-type", "application/json")
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST, "expected 400 for {body}");
        }
        assert!(!marker.exists(), "validation must never execute API-supplied Lua");
    }

    /// A reported check (`how: "said"`) appears in
    /// `evidence::of`, yet never satisfies the done gate on a docket with
    /// acceptance items; only a witnessed or checkable entry opens done.
    #[tokio::test]
    async fn reported_check_never_satisfies_done_gate() {
        let shared = Shared::new(crate::hub::test_core());
        let id = {
            let mut core = shared.lock();
            let id = core.open(&Who::Owner, "Verify reported checks", json!({})).unwrap();
            core.append(&id, "intent", &Who::Owner, Some("## Acceptance\n- [ ] Tests pass".into()), json!({})).unwrap();
            core.append(
                &id,
                "observed",
                &Who::Hub,
                Some("test: passed on mbp at 4a5b6c7 (reported)".into()),
                json!({
                    "what": "check-report",
                    "name": "test",
                    "head": "4a5b6c7890123456789012345678901234567890",
                    "ok": true,
                    "dirty": false,
                    "reported_by": { "worker": "11".repeat(16), "label": "mbp" },
                }),
            )
            .unwrap();
            id
        };
        let app = router(shared.clone());
        let set_done = || async {
            let req = axum::http::Request::builder()
                .method(Method::POST)
                .uri(format!("/api/dockets/{id}/set"))
                .header("host", "localhost")
                .header("content-type", "application/json")
                .header("x-wheelhouse", "cli")
                .body(axum::body::Body::from(r#"{"status":"done"}"#))
                .unwrap();
            app.clone().oneshot(req).await.unwrap()
        };

        // Reported check alone: evidence::of is non-empty (`said`), yet done is refused 409.
        let r = set_done().await;
        assert_eq!(r.status(), StatusCode::CONFLICT, "said check-report must never satisfy done");

        // Witnessed check at the same head opens the done gate.
        {
            let mut core = shared.lock();
            core.append(&id, "check", &Who::Hub, None, json!({ "name": "test", "ok": true, "required": true, "head": "4a5b6c7890123456789012345678901234567890" })).unwrap();
        }
        let r = set_done().await;
        assert_eq!(r.status(), StatusCode::OK, "witnessed check must satisfy done");
    }

    /// Changing `execution.control` (via `POST /api/settings` or
    /// `POST /api/settings/history/restore`) is refused with 409 naming the
    /// live v2 Review/Build rounds ("finish or cancel them first"), while v1
    /// rounds, terminal v2 rounds, and unrelated setting patches still pass.
    #[tokio::test]
    async fn r2_v22_live_v2_rounds_refuse_execution_control_change() {
        let _lock = crate::settings::ENV_LOCK.lock().await;
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-control-change-{}", crate::control::store::new_id().short())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let settings_file = dir.0.join("settings.json");
        std::fs::write(&settings_file, "{}").unwrap();
        let _env = crate::settings::EnvGuard::set(&[("WH_CONFIG", Some(dir.0.as_path())), ("WH_SETTINGS", Some(settings_file.as_path()))]);

        let shared = Shared::new(crate::hub::test_core());
        {
            let core = shared.lock();
            let c = core.store.conn();
            // Live v2 Review round -> must block.
            c.execute(
                "INSERT INTO review_prs (key, repo, pr, docket, body, updated_at) VALUES (?1, 'acme/api', 42, 'D-42', ?2, '2026-12-16T12:00:00Z')",
                rusqlite::params!["acme/api#42", json!({ "engine": "v2", "state": "reviewing" }).to_string()],
            )
            .unwrap();
            // Live v2 Build round -> must block.
            c.execute(
                "INSERT INTO build_tasks (docket, body, updated_at) VALUES (?1, ?2, '2026-12-16T12:00:00Z')",
                rusqlite::params!["D-40", json!({ "engine": "v2", "state": "building" }).to_string()],
            )
            .unwrap();
            // Live v1 Review round (`engine: "v1"`) and terminal v2 rounds -> must NOT block.
            c.execute(
                "INSERT INTO review_prs (key, repo, pr, docket, body, updated_at) VALUES (?1, 'acme/api', 11, 'D-11', ?2, '2026-12-16T12:00:00Z')",
                rusqlite::params!["acme/api#11", json!({ "engine": "v1", "state": "reviewing" }).to_string()],
            )
            .unwrap();
            c.execute(
                "INSERT INTO review_prs (key, repo, pr, docket, body, updated_at) VALUES (?1, 'acme/api', 12, 'D-12', ?2, '2026-12-16T12:00:00Z')",
                rusqlite::params!["acme/api#12", json!({ "engine": "v2", "state": "merged" }).to_string()],
            )
            .unwrap();
            c.execute(
                "INSERT INTO build_tasks (docket, body, updated_at) VALUES (?1, ?2, '2026-12-16T12:00:00Z')",
                rusqlite::params!["D-13", json!({ "engine": "v2", "state": "discarded" }).to_string()],
            )
            .unwrap();
        }

        let app = router(shared.clone());
        let post = |uri: &'static str, body: Value| {
            let app = app.clone();
            async move {
                let req = axum::http::Request::builder()
                    .method(Method::POST)
                    .uri(uri)
                    .header("host", "localhost")
                    .header("content-type", "application/json")
                    .header("x-wheelhouse", "cli")
                    .body(axum::body::Body::from(body.to_string()))
                    .unwrap();
                let res = app.oneshot(req).await.unwrap();
                let st = res.status();
                let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
                (st, serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null))
            }
        };

        // 1. Changing execution.control while live v2 rounds exist -> 409 naming both rounds.
        let (st, err) = post("/api/settings", json!({ "execution": { "control": "https://studio.ts.net" } })).await;
        assert_eq!(st, StatusCode::CONFLICT, "must refuse an execution.control change: {err}");
        let msg = err["error"].as_str().unwrap_or("");
        assert!(msg.contains("acme/api#42") && msg.contains("D-40") && msg.contains("finish or cancel them first"), "the error must name live rounds: {msg}");
        assert!(!msg.contains("acme/api#11") && !msg.contains("acme/api#12") && !msg.contains("D-13"), "must not name v1 or terminal rounds: {msg}");

        // 2. Unrelated setting patch (even under `execution`, without changing `execution.control`) still passes (200).
        let (st, ok) = post("/api/settings", json!({ "execution": { "publisher": "hold" } })).await;
        assert_eq!(st, StatusCode::OK, "unrelated patch must pass: {ok}");

        // 3. Restoring a history entry that changes execution.control is also refused 409.
        let hist_dir = dir.0.join(".history");
        std::fs::create_dir_all(&hist_dir).unwrap();
        let hist_id = "settings.json.20261216T120000Z";
        std::fs::write(hist_dir.join(hist_id), r#"{"execution":{"control":"https://studio.ts.net"}}"#).unwrap();
        let base_hash = crate::execution::ids::Digest::of(&std::fs::read(&settings_file).unwrap()).hex().to_string();
        let (st, err) = post("/api/settings/history/restore", json!({ "id": hist_id, "base": base_hash })).await;
        assert_eq!(st, StatusCode::CONFLICT, "must refuse a history restore changing execution.control: {err}");
        assert!(err["error"].as_str().unwrap_or("").contains("finish or cancel them first"), "{err}");

        // 4. Once both live v2 rounds finish, changing execution.control succeeds (200).
        {
            let core = shared.lock();
            let c = core.store.conn();
            c.execute("UPDATE review_prs SET body = ?1 WHERE key = 'acme/api#42'", [json!({ "engine": "v2", "state": "merged" }).to_string()]).unwrap();
            c.execute("UPDATE build_tasks SET body = ?1 WHERE docket = 'D-40'", [json!({ "engine": "v2", "state": "merged" }).to_string()]).unwrap();
        }
        let (st, ok) = post("/api/settings", json!({ "execution": { "control": "https://studio.ts.net" } })).await;
        assert_eq!(st, StatusCode::OK, "changing execution.control must succeed once v2 rounds finish: {ok}");
    }

    /// A live v2 round started between the early
    /// check in `settings_change` / `settings_history_restore` and the locked
    /// write in `apply_change_with_hooks` / `restore_history_with_hub` must
    /// still be refused (409) with `settings.json` unchanged.
    #[tokio::test]
    async fn r3_3_v22_round_started_between_check_and_write_is_refused() {
        let _lock = crate::settings::ENV_LOCK.lock().await;
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-r3-3-v22-{}", crate::control::store::new_id().short())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let settings_file = dir.0.join("settings.json");
        std::fs::write(&settings_file, "{}\n").unwrap();
        let _env = crate::settings::EnvGuard::set(&[("WH_CONFIG", Some(dir.0.as_path())), ("WH_SETTINGS", Some(settings_file.as_path()))]);

        let shared = Shared::new(crate::hub::test_core());
        shared.lock().store.meta_set("r3_3.race", "1").unwrap();
        // Simulated race: on the early check this probe sees nothing and inserts
        // a live v2 round so the second check under `settings_lock` must catch it.
        crate::control::role::register_live_rounds(
            "zz_r3_3_race",
            std::sync::Arc::new(|c: &rusqlite::Connection| {
                let mine: bool = c.query_row("SELECT 1 FROM meta WHERE k = 'r3_3.race'", [], |_| Ok(true)).unwrap_or(false);
                if mine {
                    let _ = c.execute("DELETE FROM meta WHERE k = 'r3_3.race'", []);
                    let _ = c.execute(
                        "INSERT INTO review_prs (key, repo, pr, docket, body, updated_at) VALUES ('acme/api#77', 'acme/api', 77, 'D-77', ?1, '2026-12-16T12:00:00Z')",
                        [json!({ "engine": "v2", "state": "reviewing" }).to_string()],
                    );
                }
                Vec::new()
            }),
        );

        let app = router(shared.clone());
        let post = |uri: &'static str, body: Value| {
            let app = app.clone();
            async move {
                let req = axum::http::Request::builder()
                    .method(Method::POST)
                    .uri(uri)
                    .header("host", "localhost")
                    .header("content-type", "application/json")
                    .header("x-wheelhouse", "cli")
                    .body(axum::body::Body::from(body.to_string()))
                    .unwrap();
                let res = app.oneshot(req).await.unwrap();
                let st = res.status();
                let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
                (st, serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null))
            }
        };

        // 1. `POST /api/settings` race.
        let (st, err) = post("/api/settings", json!({ "execution": { "control": "https://studio.ts.net" } })).await;
        crate::control::role::unregister_live_rounds("zz_r3_3_race");
        assert_eq!(st, StatusCode::CONFLICT, "a race on /api/settings must be refused 409: {err}");
        assert!(err["error"].as_str().unwrap_or("").contains("acme/api#77"), "{err}");
        assert!(crate::settings::load().unwrap().pointer("/execution/control").is_none(), "settings.json must stay unchanged");

        // 2. `POST /api/settings/history/restore` race.
        {
            let mut core = shared.lock();
            core.store.conn().execute("DELETE FROM review_prs WHERE key = 'acme/api#77'", []).unwrap();
            core.store.meta_set("r3_3.restore_race", "1").unwrap();
        }
        let hist_dir = dir.0.join(".history");
        std::fs::create_dir_all(&hist_dir).unwrap();
        let hist_id = "settings.json.20261216T120000Z";
        std::fs::write(hist_dir.join(hist_id), r#"{"execution":{"control":"https://studio.ts.net"}}"#).unwrap();
        let base_hash = crate::execution::ids::Digest::of(&std::fs::read(&settings_file).unwrap()).hex().to_string();

        crate::control::role::register_live_rounds(
            "zz_r3_3_restore_race",
            std::sync::Arc::new(|c: &rusqlite::Connection| {
                let mine: bool = c.query_row("SELECT 1 FROM meta WHERE k = 'r3_3.restore_race'", [], |_| Ok(true)).unwrap_or(false);
                if mine {
                    let _ = c.execute("DELETE FROM meta WHERE k = 'r3_3.restore_race'", []);
                    let _ = c.execute(
                        "INSERT INTO build_tasks (docket, body, updated_at) VALUES ('D-88', ?1, '2026-12-16T12:00:00Z')",
                        [json!({ "engine": "v2", "state": "running" }).to_string()],
                    );
                }
                Vec::new()
            }),
        );
        let (st, err) = post("/api/settings/history/restore", json!({ "id": hist_id, "base": base_hash })).await;
        crate::control::role::unregister_live_rounds("zz_r3_3_restore_race");
        assert_eq!(st, StatusCode::CONFLICT, "a race on history restore must be refused 409: {err}");
        assert!(err["error"].as_str().unwrap_or("").contains("D-88"), "{err}");
        assert!(crate::settings::load().unwrap().pointer("/execution/control").is_none(), "settings.json must stay unchanged after refused restore");
    }

    fn gunzip(bytes: &[u8]) -> Vec<u8> {
        use std::io::Read;
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(bytes).read_to_end(&mut out).expect("valid gzip stream");
        out
    }

    fn has_vary(headers: &HeaderMap, token: &str) -> bool {
        headers.get_all(header::VARY).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(',')).any(|t| t.trim().eq_ignore_ascii_case(token))
    }

    fn seed_compressible_docket(shared: &Shared) -> String {
        let mut core = shared.lock();
        let id = core.open(&Who::Owner, "Compression test docket", json!({})).unwrap();
        for i in 0..8 {
            core.append(&id, "note", &Who::Owner, Some(format!("Entry {i}: repeated docket payload text for gzip compression checks. ").repeat(6)), json!({})).unwrap();
        }
        for i in 0..5 {
            core.open(&Who::Owner, &format!("Other docket {i} with enough title text to push state over one kilobyte"), json!({})).unwrap();
        }
        id
    }

    fn embedded_index_assets() -> (String, String) {
        let assets = WEB.get_dir("assets").expect("built web assets dir");
        let js = assets
            .files()
            .find_map(|f| {
                let name = f.path().file_name()?.to_str()?;
                (name.starts_with("index-") && name.ends_with(".js")).then(|| format!("/assets/{name}"))
            })
            .expect("index-*.js asset");
        let css = assets
            .files()
            .find_map(|f| {
                let name = f.path().file_name()?.to_str()?;
                (name.starts_with("index-") && name.ends_with(".css")).then(|| format!("/assets/{name}"))
            })
            .expect("index-*.css asset");
        (js, css)
    }

    fn tailnet_shared() -> Shared {
        let mut core = crate::hub::test_core();
        core.tailnet_owner = Some("you@example.com".into());
        Shared::new(core)
    }

    async fn tailnet_get_with(tailnet: &Router, uri: &str, headers: &[(&str, &str)]) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut req = HttpRequest::builder().uri(uri).header("host", "studio.tail1.ts.net:7500").header("tailscale-user-login", "you@example.com");
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let res = tailnet.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        let (status, headers) = (res.status(), res.headers().clone());
        (status, headers, axum::body::to_bytes(res.into_body(), 1 << 22).await.unwrap().to_vec())
    }

    #[tokio::test]
    async fn api_and_static_assets_compress_with_gzip_on_tailnet_and_preserve_vary() {
        let shared = tailnet_shared();
        let id = seed_compressible_docket(&shared);
        let tailnet = tailnet_router(shared);
        let (js_path, css_path) = embedded_index_assets();
        let docket_path = format!("/api/dockets/{id}");

        for (path, is_api) in [("/api/state", true), (docket_path.as_str(), true), ("/", false), ("/d/D-1", false), (js_path.as_str(), false), (css_path.as_str(), false)] {
            let (st_plain, h_plain, plain) = tailnet_get_with(&tailnet, path, &[]).await;
            assert_eq!(st_plain, StatusCode::OK, "{path}");
            assert!(h_plain.get(header::CONTENT_ENCODING).is_none(), "{path} uncompressed without Accept-Encoding");
            assert!(plain.len() >= 1024, "{path} should exceed 1 KiB threshold ({} bytes)", plain.len());

            let (st_gz, h_gz, gz) = tailnet_get_with(&tailnet, path, &[("accept-encoding", "gzip")]).await;
            assert_eq!(st_gz, StatusCode::OK, "{path}");
            assert_eq!(h_gz.get(header::CONTENT_ENCODING).and_then(|v| v.to_str().ok()), Some("gzip"), "{path}");
            assert!(has_vary(&h_gz, "accept-encoding"), "{path} must vary on accept-encoding: {:?}", h_gz.get_all(header::VARY));
            if is_api {
                assert!(has_vary(&h_gz, "Origin"), "{path} must preserve Vary: Origin: {:?}", h_gz.get_all(header::VARY));
            }
            assert_eq!(gunzip(&gz), plain, "{path} must decompress to exact original bytes");
            assert!(gz.len() * 10 < plain.len() * 6, "{path} should shrink substantially ({} -> {} bytes)", plain.len(), gz.len());
        }
    }

    #[tokio::test]
    async fn loopback_router_stays_uncompressed_even_with_accept_encoding_gzip() {
        let shared = Shared::new(crate::hub::test_core());
        let id = seed_compressible_docket(&shared);
        let app = router(shared);
        let (js_path, css_path) = embedded_index_assets();
        let docket_path = format!("/api/dockets/{id}");

        for (path, is_api) in [("/api/state", true), (docket_path.as_str(), true), ("/", false), ("/d/D-1", false), (js_path.as_str(), false), (css_path.as_str(), false)] {
            let (st_plain, h_plain, plain) = get_with(&app, path, &[]).await;
            assert_eq!(st_plain, StatusCode::OK, "{path}");
            assert!(h_plain.get(header::CONTENT_ENCODING).is_none(), "{path}");
            assert!(plain.len() >= 1024, "{path} should exceed 1 KiB threshold ({} bytes)", plain.len());

            let (st_gz, h_gz, body_gz) = get_with(&app, path, &[("accept-encoding", "gzip")]).await;
            assert_eq!(st_gz, StatusCode::OK, "{path}");
            assert!(h_gz.get(header::CONTENT_ENCODING).is_none(), "{path} loopback must stay uncompressed");
            assert!(!has_vary(&h_gz, "accept-encoding"), "{path} loopback does not negotiate gzip");
            if is_api {
                assert!(has_vary(&h_gz, "Origin"), "{path} must preserve Vary: Origin");
            }
            assert_eq!(body_gz, plain, "{path} loopback bytes must match uncompressed bytes");
        }
    }

    #[tokio::test]
    async fn etag_and_if_none_match_return_304_uncompressed_with_gzip() {
        let shared = tailnet_shared();
        let id = seed_compressible_docket(&shared);
        let tailnet = tailnet_router(shared);

        for path in ["/api/state".to_string(), format!("/api/dockets/{id}")] {
            let (_, _, plain) = tailnet_get_with(&tailnet, &path, &[]).await;
            let (st1, h1, gz1) = tailnet_get_with(&tailnet, &path, &[("accept-encoding", "gzip")]).await;
            assert_eq!(st1, StatusCode::OK, "{path}");
            let tag = h1.get(header::ETAG).and_then(|v| v.to_str().ok()).expect("ETag present").to_string();
            assert_eq!(h1.get(header::CONTENT_ENCODING).and_then(|v| v.to_str().ok()), Some("gzip"), "{path}");
            assert_eq!(gunzip(&gz1), plain, "{path}");

            let (st2, h2, body2) = tailnet_get_with(&tailnet, &path, &[("if-none-match", &tag), ("accept-encoding", "gzip")]).await;
            assert_eq!(st2, StatusCode::NOT_MODIFIED, "{path}");
            assert!(body2.is_empty(), "{path} 304 must have empty body");
            assert!(h2.get(header::CONTENT_ENCODING).is_none(), "{path} 304 must not carry Content-Encoding");
            assert_eq!(h2.get(header::ETAG).and_then(|v| v.to_str().ok()), Some(tag.as_str()), "{path}");
        }
    }

    #[tokio::test]
    async fn sse_events_stay_uncompressed_and_flush_immediately_with_gzip() {
        let shared = tailnet_shared();
        let tailnet = tailnet_router(shared.clone());
        let req = HttpRequest::builder()
            .uri("/api/events")
            .header("host", "studio.tail1.ts.net:7500")
            .header("tailscale-user-login", "you@example.com")
            .header("accept-encoding", "gzip")
            .body(Body::empty())
            .unwrap();
        let res = tokio::time::timeout(Duration::from_secs(5), tailnet.oneshot(req)).await.expect("SSE answers immediately").unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(res.headers().get(header::CONTENT_ENCODING).is_none(), "SSE must never be gzipped");
        assert!(!res.headers().contains_key(header::ETAG));

        let mut body = res.into_body().into_data_stream();
        let first = tokio::time::timeout(Duration::from_secs(5), body.next()).await.expect("hello frame arrives without closing stream").unwrap().unwrap();
        let first_text = String::from_utf8_lossy(&first);
        assert!(first_text.contains("event: hello"), "expected hello event, got: {first_text:?}");

        let _ = shared.lock().events.send(json!({ "type": "docket", "docket": "D-1" }));
        let second = tokio::time::timeout(Duration::from_secs(5), body.next()).await.expect("live event arrives immediately").unwrap().unwrap();
        let second_text = String::from_utf8_lossy(&second);
        assert!(second_text.contains("\"docket\":\"D-1\""), "expected live event, got: {second_text:?}");
    }

    #[tokio::test]
    async fn signed_worker_endpoints_bypass_compression_even_with_accept_encoding_gzip() {
        use crate::control::worker_api::tests::{Caller, exchange_body, laptop_key, pinned, register_http};
        use crate::control::{enroll, store as cs};
        use crate::execution::ids::{BootId, CommandId, Digest};
        use crate::execution::wire::{self, Command, Drain, ExchangeResponse, InputRef, Lane, Prepare, Welcome};
        use crate::record::Key;

        let shared = tailnet_shared();
        let tailnet = tailnet_router(shared.clone());
        let mut c = Caller::new(&shared, "mbp", laptop_key());
        let control_key = enroll::control_key(&mut shared.lock()).unwrap();

        // Worker routes enter tailnet_router with a tailnet Host and no Tailscale login.
        let send_worker = |mut req: HttpRequest<Body>, gzip: bool| {
            req.headers_mut().insert(header::HOST, header::HeaderValue::from_static("studio.tail1.ts.net:7500"));
            if gzip {
                req.headers_mut().insert(header::ACCEPT_ENCODING, header::HeaderValue::from_static("gzip"));
            }
            let app = tailnet.clone();
            async move {
                let res = app.oneshot(req).await.unwrap();
                let st = res.status();
                let h = res.headers().clone();
                let body = axum::body::to_bytes(res.into_body(), 8 << 20).await.unwrap().to_vec();
                (st, h, body)
            }
        };

        // 1. /worker/v1/register (200 OK) on tailnet_router: exact uncompressed bytes and valid x-wh-control-sig.
        let reg_body = serde_json::to_vec(&c.register_body(BootId(cs::new_id()), "host-mbp")).unwrap();
        let (st, h, bytes) = send_worker(c.request("POST", "/worker/v1/register", &reg_body), true).await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
        assert!(h.get(header::CONTENT_ENCODING).is_none(), "register must not compress");
        let welcome: Welcome = serde_json::from_slice(&bytes).expect("uncompressed Welcome JSON");
        let sig = h.get("x-wh-control-sig").expect("register reply signed").to_str().unwrap();
        assert!(enroll::verify_lines_with(control_key.public_key(), &wire::register_reply_lines(c.control, welcome.header.session, &bytes), sig));

        // 2. /worker/v1/exchange (200 OK with > 2 KiB compressible JSON) on tailnet_router: uncompressed and valid x-wh-control-sig.
        let me = pinned(&shared, c.worker);
        {
            let core = shared.lock();
            let big = Command::Drain(Drain { reason: "repeated drain text for exchange compression bypass check ".repeat(48) });
            cs::outbox_push(core.store.conn(), &cs::worker_principal(c.worker), Lane::Control, Some(me), None, big, &crate::time::now_ms()).unwrap();
        }
        let ex_body = exchange_body(&welcome.header, 0, vec![], 0);
        let (st, h, bytes) = send_worker(c.request("POST", "/worker/v1/exchange", &ex_body), true).await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
        assert!(bytes.len() > 2048, "exchange response must exceed 1 KiB threshold ({} bytes)", bytes.len());
        assert!(h.get(header::CONTENT_ENCODING).is_none(), "exchange must not compress");
        let sig = h.get("x-wh-control-sig").expect("exchange reply signed").to_str().unwrap();
        assert!(enroll::verify_lines_with(control_key.public_key(), &wire::exchange_reply_lines(c.control, welcome.header.session, &bytes), sig));
        let ex: ExchangeResponse = serde_json::from_slice(&bytes).expect("uncompressed ExchangeResponse JSON");
        assert!(!ex.commands.is_empty());

        // 3. /worker/v1/blobs/{digest} (200 OK and 206 Partial Content) on tailnet_router: exact uncompressed bytes.
        let blob_bytes = "compressible worker blob bytes for bypass test ".repeat(96).into_bytes();
        let digest = Digest::of(&blob_bytes);
        let blob_q = format!("/worker/v1/blobs/{}?attempt={}.{}", digest.as_str(), me.run, me.n);
        let (st, _, _) = send_worker(c.request("PUT", &format!("{blob_q}&purpose=artifact"), &blob_bytes), false).await;
        assert_eq!(st, StatusCode::CREATED);
        {
            let core = shared.lock();
            let input = InputRef { digest: digest.clone(), bytes: blob_bytes.len() as u64, name: "payload.txt".into(), purpose: "file".into() };
            let offer = cs::attempt(core.store.conn(), me).unwrap().unwrap().offer_id.unwrap();
            let prep = Command::Prepare(Prepare {
                offer,
                attempt: me,
                source: None,
                inputs: vec![input],
                lease_ms: 1000,
                checkpoint: None,
                lineage_generation: None,
                offer_context: None,
            });
            cs::outbox_push(core.store.conn(), &cs::worker_principal(c.worker), Lane::Run, Some(me), None, prep, &crate::time::now_ms()).unwrap();
        }
        let (st, h, got) = send_worker(c.request("GET", &blob_q, b""), true).await;
        assert_eq!(st, StatusCode::OK);
        assert!(h.get(header::CONTENT_ENCODING).is_none(), "worker blob 200 must not compress");
        assert_eq!(got, blob_bytes);

        c.skew_ms += 1;
        let mut range_req = c.request("GET", &blob_q, b"");
        range_req.headers_mut().insert(header::RANGE, header::HeaderValue::from_static("bytes=0-2047"));
        let (st, h, partial) = send_worker(range_req, true).await;
        assert_eq!(st, StatusCode::PARTIAL_CONTENT);
        assert!(h.get(header::CONTENT_ENCODING).is_none(), "worker blob 206 must not compress");
        assert_eq!(partial, &blob_bytes[..2048]);

        // 4. Signed refusals on /worker/v1/register and /worker/v1/exchange on tailnet_router after revoke.
        let c2 = Caller::new(&shared, "mini", Key::from_seed("worker", &[0x55u8; 32]).unwrap());
        let w2 = register_http(&shared, &c2, BootId(cs::new_id()), "host-mini").await;
        let revoke: enroll::WorkerCommand =
            serde_json::from_value(json!({ "command_id": CommandId(cs::new_id()), "action": "revoke", "expected_enrollment": 1, "reason": "test" })).unwrap();
        enroll::command(&shared, &c2.worker.hex(), &revoke).unwrap();

        let reg2_body = serde_json::to_vec(&c2.register_body(BootId(cs::new_id()), "host-mini")).unwrap();
        let req = c2.request("POST", "/worker/v1/register", &reg2_body);
        let req_sig = req.headers().get("x-wh-sig").unwrap().to_str().unwrap().to_string();
        let (st, h, bytes) = send_worker(req, true).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        assert!(h.get(header::CONTENT_ENCODING).is_none(), "register refusal must not compress");
        let sig = h.get("x-wh-control-sig").expect("register refusal signed").to_str().unwrap();
        assert!(enroll::verify_lines_with(control_key.public_key(), &wire::refusal_lines(c2.control, &c2.worker.hex(), 1, st.as_u16(), &bytes, req_sig.as_bytes()), sig));
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap()["refusal"], "revoked");

        let ex2_body = exchange_body(&w2.header, 0, vec![], 0);
        let req = c2.request("POST", "/worker/v1/exchange", &ex2_body);
        let req_sig = req.headers().get("x-wh-sig").unwrap().to_str().unwrap().to_string();
        let (st, h, bytes) = send_worker(req, true).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        assert!(h.get(header::CONTENT_ENCODING).is_none(), "exchange refusal must not compress");
        let sig = h.get("x-wh-control-sig").expect("exchange refusal signed").to_str().unwrap();
        assert!(enroll::verify_lines_with(control_key.public_key(), &wire::refusal_lines(c2.control, &c2.worker.hex(), 1, st.as_u16(), &bytes, req_sig.as_bytes()), sig));
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap()["refusal"], "revoked");
    }

    #[tokio::test]
    async fn non_compressible_and_small_responses_are_not_gzipped() {
        use tower_http::compression::Predicate;

        let shared = tailnet_shared();
        let mut big_png = png(800, 600);
        big_png.resize(4096, 0x42);
        let png_hex = record::hex::encode(&<sha2::Sha256 as sha2::Digest>::digest(&big_png));
        shared.lock().store.put_blob(&png_hex, &big_png, "2026-12-24T00:00:00.000Z").unwrap();

        let big_md = "# Release notes\nRepeated markdown text for blob compression test.\n".repeat(80).into_bytes();
        let md_hex = record::hex::encode(&<sha2::Sha256 as sha2::Digest>::digest(&big_md));
        shared.lock().store.put_blob(&md_hex, &big_md, "2026-12-24T00:00:00.000Z").unwrap();

        let tailnet = tailnet_router(shared);

        // PNG blob (> 4 KiB): never gzipped.
        let (st, h, body) = tailnet_get_with(&tailnet, &format!("/api/blobs/{png_hex}?name=shot.png"), &[("accept-encoding", "gzip")]).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(h.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()), Some("image/png"));
        assert!(h.get(header::CONTENT_ENCODING).is_none(), "PNG must not be gzipped");
        assert_eq!(body, big_png);

        // Markdown blob (> 4 KiB): gzipped.
        let (st, h, gz) = tailnet_get_with(&tailnet, &format!("/api/blobs/{md_hex}?name=notes.md"), &[("accept-encoding", "gzip")]).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(h.get(header::CONTENT_ENCODING).and_then(|v| v.to_str().ok()), Some("gzip"));
        assert_eq!(gunzip(&gz), big_md);

        // Small JSON (< 1 KiB): never gzipped.
        let (st, h, body) = tailnet_get_with(&tailnet, "/api/fleet", &[("accept-encoding", "gzip")]).await;
        assert_eq!(st, StatusCode::OK);
        assert!(body.len() < 1024, "/api/fleet should stay under 1 KiB ({} bytes)", body.len());
        assert!(h.get(header::CONTENT_ENCODING).is_none(), "small JSON must not be gzipped");
        assert!(serde_json::from_slice::<Value>(&body).is_ok());

        // Predicate unit checks for defense-in-depth rules.
        let make = |status: StatusCode, ct: Option<&str>, extra: &[(&str, &str)], len: usize| {
            let mut b = Response::builder().status(status);
            if let Some(ct) = ct {
                b = b.header(header::CONTENT_TYPE, ct);
            }
            for (k, v) in extra {
                b = b.header(*k, *v);
            }
            b.body(Body::from(vec![b'a'; len])).unwrap()
        };

        for ct in [
            "application/json",
            "application/json; charset=utf-8",
            "application/x-ndjson",
            "application/manifest+json",
            "text/html; charset=utf-8",
            "text/javascript; charset=utf-8",
            "text/css; charset=utf-8",
            "text/plain",
            "image/svg+xml",
            "application/javascript",
            "application/xml",
        ] {
            assert!(Compressible.should_compress(&make(StatusCode::OK, Some(ct), &[], 1024)), "should compress {ct}");
        }

        for ct in [
            "text/event-stream",
            "text/event-stream; charset=utf-8",
            "image/png",
            "image/jpeg",
            "image/webp",
            "image/gif",
            "font/woff",
            "font/woff2",
            "application/pdf",
            "application/gzip",
            "application/zip",
            "application/zstd",
            "application/octet-stream",
            "audio/mpeg",
            "video/mp4",
        ] {
            assert!(!Compressible.should_compress(&make(StatusCode::OK, Some(ct), &[], 4096)), "must not compress {ct}");
        }

        assert!(!Compressible.should_compress(&make(StatusCode::OK, None, &[], 4096)), "missing Content-Type");
        assert!(!Compressible.should_compress(&make(StatusCode::OK, Some("application/json"), &[], 1023)), "under 1024 bytes");
        assert!(!Compressible.should_compress(&make(StatusCode::NO_CONTENT, Some("application/json"), &[], 4096)), "204");
        assert!(!Compressible.should_compress(&make(StatusCode::PARTIAL_CONTENT, Some("application/json"), &[], 4096)), "206");
        assert!(!Compressible.should_compress(&make(StatusCode::NOT_MODIFIED, Some("application/json"), &[], 0)), "304");
        assert!(!Compressible.should_compress(&make(StatusCode::NOT_FOUND, Some("application/json"), &[], 4096)), "404");
        assert!(!Compressible.should_compress(&make(StatusCode::OK, Some("application/json"), &[("content-encoding", "br")], 4096)), "existing content-encoding");
        assert!(!Compressible.should_compress(&make(StatusCode::OK, Some("application/json"), &[("x-wh-control-sig", "abc")], 4096)), "x-wh-control-sig");
        assert!(!Compressible.should_compress(&make(StatusCode::OK, Some("application/json"), &[("x-wh-pair", "abc")], 4096)), "x-wh-pair");
    }

    #[tokio::test]
    async fn api_state_and_snapshot_project_remote_fleet_v2_live_state() {
        use crate::execution::ids::{BindingId, CorrelationId, DeliveryId, Digest, OfferId, RunId, WorkerId};
        use crate::execution::spec::{AgentApp, AgentProfile, Placement, Priority, Resources, RoleKind, RoleSpec, RunSpec, SPEC_VERSION, Target, WorkspaceSpec};
        use crate::execution::wire::{CapacityNow, Coverage, Inventory, PaneSeen, PromptSeen, RuntimeInventory};
        use rusqlite::params;
        use std::collections::BTreeSet;

        let mut core = crate::hub::test_core();
        let docket = core.open(&Who::Owner, "Remote Fleet UI", json!({})).unwrap();
        let now = crate::time::now_ms();
        let worker = WorkerId(crate::control::store::new_id());
        let run = RunId(crate::control::store::new_id());
        let binding = BindingId(crate::control::store::new_id());
        let del = DeliveryId(crate::control::store::new_id());
        let spec = RunSpec {
            v: SPEC_VERSION,
            target: Target::Docket { docket: docket.clone() },
            role: RoleSpec { kind: RoleKind::Builder, instance: None, label: Some("builder".into()), round: None },
            agent: AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
            prompt: None,
            workspace: WorkspaceSpec::Folder { path: "/Users/laptop/git/api".into() },
            placement: Placement::Pin { worker, requires: BTreeSet::new() },
            resources: Resources { slots: 1 },
            priority: Priority::Normal,
            title: None,
        };
        let spec_s = serde_json::to_string(&spec).unwrap();
        {
            let conn = core.store.conn_for_tests();
            conn.execute(
                "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, obs_quality, created_at, updated_at)
                 VALUES (?1, 'host', 'laptop', 'k1', 1, 'active', '{}', 'current', ?2, ?2)",
                params![worker.hex(), now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO exec_runs (run_id, docket, ordinal, role_kind, spec, spec_digest, policy, principal, origin, desired, status, revision, current_n, created_at, updated_at)
                 VALUES (?1, ?2, 1, 'builder', ?3, ?4, '{}', 'owner', 'api', 'run', 'running', 1, 1, ?5, ?5)",
                params![run.hex(), docket, spec_s, Digest::of(spec_s.as_bytes()).as_str(), now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO exec_attempts (run_id, n, worker_id, enrollment, phase, revision, activation, kind, offer_id, workspace_key, created_at, updated_at)
                 VALUES (?1, 1, ?2, 1, 'running', 1, 'required', 'remote', ?3, 'folder:/Users/laptop/git/api', ?4, ?4)",
                params![run.hex(), worker.hex(), OfferId(crate::control::store::new_id()).hex(), now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO exec_bindings (binding_id, run_id, n, generation, worker_id, runtime, instance, session, label, activation, correlation, state, block, created_at, updated_at)
                 VALUES (?1, ?2, 1, 1, ?3, 'rex', 'inst-1', 'wheelhouse', ?4, 'required', ?5, 'live', 'block:42', ?6, ?6)",
                params![binding.hex(), run.hex(), worker.hex(), docket, CorrelationId(crate::control::store::new_id()).hex(), now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO exec_deliveries (delivery_id, binding_id, generation, kind, text_digest, state, text, created_at, updated_at)
                 VALUES (?1, ?2, 1, 'prompt', ?3, 'uncertain', 'check it', ?4, ?4)",
                params![del.hex(), binding.hex(), Digest::of(b"check it").as_str(), now],
            )
            .unwrap();
        }
        // Populate live prompt state via worker inventory.
        let words = "Allow running cargo test?".to_string();
        let whash = crate::approve::prompt_sha256(&words);
        let p_digest = crate::approve::prompt_digest("rec-1", &now, Some(&whash));
        let inv = Inventory {
            revision: 1,
            base: None,
            runtimes: vec![RuntimeInventory {
                instance: "inst-1".into(),
                boot: "b1".into(),
                coverage: Coverage::Complete,
                panes: vec![PaneSeen {
                    block: "block:42".into(),
                    session: "wheelhouse".into(),
                    label: docket.clone(),
                    binding: Some((binding, 1)),
                    correlation: None,
                    state: Some("blocked".into()),
                    input: None,
                    prompt: Some(PromptSeen {
                        kind: "permission".into(),
                        record: "rec-1".into(),
                        updated_at: now.clone(),
                        words: Some(words.clone()),
                        digest: p_digest.clone(),
                        options: Vec::new(),
                    }),
                }],
                unmanaged: 0,
                unmanaged_panes: Vec::new(),
            }],
            reservations: Vec::new(),
            launches: Vec::new(),
            subagents: Vec::new(),
            capacity: CapacityNow { slots_total: 4, slots_free: 3, unmanaged_agents: 0, disk_free_mb: 10000, draining: false },
        };
        core.live.apply_inventory(core.store.conn(), worker, &inv).unwrap();

        let shared = Shared::new(core);
        let app = router(shared.clone());

        // 1. `/api/state` projects remote binding into top-level `agents`, `asks`, and docket `remote_agents`/`remote_live`.
        let (st, state_v) = get_json(&app, "/api/state").await;
        assert_eq!(st, StatusCode::OK, "{state_v}");
        let agents = state_v["agents"].as_array().unwrap();
        let ag = agents.iter().find(|a| a["binding"] == binding.hex()).expect("remote binding must appear in /api/state agents");
        assert_eq!(ag["docket"], docket);
        assert_eq!(ag["title"], "Remote Fleet UI");
        assert_eq!(ag["block"], "block:42");
        assert_eq!(ag["app"], "claude-code");
        assert_eq!(ag["state"], "blocked");
        assert_eq!(ag["host"], "worker:laptop");
        assert_eq!(ag["worker"], "laptop");
        assert_eq!(ag["run"], run.hex());
        assert_eq!(ag["alias"], format!("{docket}/r1"));
        assert_eq!(ag["generation"], 1);
        assert_eq!(ag["remote"], true);
        assert_eq!(ag["unreachable"], false);
        assert_eq!(ag["prompt_digest"], p_digest.as_str());
        assert_eq!(ag["blocked_by"]["delivery"], del.hex());
        assert_eq!(ag["blocked_by"]["state"], "uncertain");
        assert_eq!(ag["short"], true);
        assert_eq!(ag["plain"], true);

        let asks = state_v["asks"].as_array().unwrap();
        assert!(asks.iter().any(|a| a["binding"] == binding.hex() && a["what"] == "blocked" && a["remote"] == true), "asks: {asks:?}");

        let d_row = state_v["dockets"].as_array().unwrap().iter().find(|x| x["id"] == docket).unwrap();
        assert_eq!(d_row["remote_live"]["binding"], binding.hex());
        assert_eq!(d_row["remote_live"]["state"], "blocked");
        assert_eq!(d_row["remote_agents"].as_array().unwrap().len(), 1);

        // 2. `/api/v1/snapshot` run object includes `live` (`state`, `state_since`, `prompt`, `seen`) and `blocked_by`.
        let (st, snap) = get_json(&app, "/api/v1/snapshot?kinds=run").await;
        assert_eq!(st, StatusCode::OK, "{snap}");
        let run_item = snap["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["subject"]["kind"] == "run" && i["subject"]["run"] == run.hex())
            .unwrap_or_else(|| panic!("run in snapshot: {snap}"));
        let run_obj = &run_item["object"];
        assert_eq!(run_obj["live"]["state"], "blocked", "{run_obj}");
        assert!(run_obj["live"]["state_since"].is_string(), "{run_obj}");
        assert_eq!(run_obj["live"]["prompt"]["digest"], p_digest.as_str(), "{run_obj}");
        assert_eq!(run_obj["attempts"][0]["binding"]["blocked_by"]["delivery"], del.hex(), "{run_obj}");
    }

    #[tokio::test]
    async fn premerge_http_guard_tcp_peer_fleet_owner_only_and_whown1_on_owner_routes() {
        use axum::extract::ConnectInfo;
        use std::net::SocketAddr;

        let mut core = crate::hub::test_core();
        core.tailnet_owner = Some("owner@example.com".into());
        let shared = Shared::new(core);
        let owner_tok = crate::control::auth::create(&shared, "laptop-cli").unwrap().token;
        shared.set_auth_cfg(crate::control::auth::HubAuthConfig { allowed_hosts: vec![], require_owner_token: true });

        // 1. Non-loopback TCP peer with spoofed Host: 127.0.0.1:7500 rejected 401 on GET /api/state,
        //    accepted 200 with valid whown1_ bearer token.
        let app = router(shared.clone());
        let non_local = ConnectInfo(crate::peer::TcpPeer { peer: "10.0.0.5:55555".parse::<SocketAddr>().unwrap(), local: "0.0.0.0:7500".parse::<SocketAddr>().unwrap() });
        let mut req = Request::builder().method("GET").uri("/api/state").header("host", "127.0.0.1:7500").body(Body::empty()).unwrap();
        req.extensions_mut().insert(non_local);
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "non-loopback peer spoofing Host: 127.0.0.1 must get 401");

        let mut req_ok =
            Request::builder().method("GET").uri("/api/state").header("host", "127.0.0.1:7500").header("authorization", format!("Bearer {owner_tok}")).body(Body::empty()).unwrap();
        req_ok.extensions_mut().insert(non_local);
        let resp_ok = app.clone().oneshot(req_ok).await.unwrap();
        assert_eq!(resp_ok.status(), StatusCode::OK, "non-loopback peer with valid whown1_ token must pass");

        // 2. Verified whown1_ owner token is accepted (not 403!) on Provider, Effect, and Lineage routes,
        //    while run tokens (whrun1_) are still refused 403.
        let tail = tailnet_router(shared.clone());
        let fake_id = crate::control::store::new_id().hex();
        let prov_list = Request::builder()
            .method("GET")
            .uri("/api/v1/providers")
            .header("host", "studio.ts.net:7500")
            .header("authorization", format!("Bearer {owner_tok}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(tail.clone().oneshot(prov_list).await.unwrap().status(), StatusCode::OK, "whown1_ must work on GET /api/v1/providers");

        let prov_cmd = Request::builder()
            .method("POST")
            .uri("/api/v1/providers/yard/commands")
            .header("host", "studio.ts.net:7500")
            .header("authorization", format!("Bearer {owner_tok}"))
            .header("content-type", "application/json")
            .body(Body::from(format!(r#"{{"command_id":"{fake_id}","action":"drain","expected_revision":1}}"#)))
            .unwrap();
        assert_eq!(tail.clone().oneshot(prov_cmd).await.unwrap().status(), StatusCode::NOT_FOUND, "whown1_ must pass owner check on provider commands");

        let eff_cmd = Request::builder()
            .method("POST")
            .uri(format!("/api/v1/effects/{fake_id}/commands"))
            .header("host", "studio.ts.net:7500")
            .header("authorization", format!("Bearer {owner_tok}"))
            .header("content-type", "application/json")
            .body(Body::from(format!(r#"{{"command_id":"{fake_id}","action":"authorize","expected_revision":1}}"#)))
            .unwrap();
        assert_eq!(tail.clone().oneshot(eff_cmd).await.unwrap().status(), StatusCode::NOT_FOUND, "whown1_ must pass owner check on effect commands");

        let lin_cmd = Request::builder()
            .method("POST")
            .uri("/api/v1/lineages/build:S-999/commands")
            .header("host", "studio.ts.net:7500")
            .header("authorization", format!("Bearer {owner_tok}"))
            .header("content-type", "application/json")
            .body(Body::from(format!(r#"{{"command_id":"{fake_id}","action":"preview_move"}}"#)))
            .unwrap();
        assert_eq!(tail.clone().oneshot(lin_cmd).await.unwrap().status(), StatusCode::NOT_FOUND, "whown1_ must pass owner check on lineage commands");

        // Run tokens (whrun1_) are still refused 403 on provider, effect, and lineage routes (even on loopback HTTP).
        let run_prov = Request::builder()
            .method("GET")
            .uri("/api/v1/providers")
            .header("host", "127.0.0.1:7500")
            .header("authorization", "Bearer whrun1_not_an_owner")
            .body(Body::empty())
            .unwrap();
        assert_eq!(app.clone().oneshot(run_prov).await.unwrap().status(), StatusCode::FORBIDDEN, "whrun1_ must be refused 403 on provider routes");

        let run_eff = Request::builder()
            .method("POST")
            .uri(format!("/api/v1/effects/{fake_id}/commands"))
            .header("host", "127.0.0.1:7500")
            .header("x-wheelhouse", "cli")
            .header("authorization", "Bearer whrun1_not_an_owner")
            .header("content-type", "application/json")
            .body(Body::from(format!(r#"{{"command_id":"{fake_id}","action":"authorize","expected_revision":1}}"#)))
            .unwrap();
        assert_eq!(app.clone().oneshot(run_eff).await.unwrap().status(), StatusCode::FORBIDDEN, "whrun1_ must be refused 403 on effect commands");

        let run_lin = Request::builder()
            .method("POST")
            .uri("/api/v1/lineages/build:S-999/commands")
            .header("host", "127.0.0.1:7500")
            .header("x-wheelhouse", "cli")
            .header("authorization", "Bearer whrun1_not_an_owner")
            .header("content-type", "application/json")
            .body(Body::from(format!(r#"{{"command_id":"{fake_id}","action":"preview_move"}}"#)))
            .unwrap();
        assert_eq!(app.oneshot(run_lin).await.unwrap().status(), StatusCode::FORBIDDEN, "whrun1_ must be refused 403 on lineage commands");
    }

    #[test]
    fn terminal_keys_allowlist_and_screen_lines_clamp() {
        assert_eq!(clamp_screen_lines(None), 400);
        assert_eq!(clamp_screen_lines(Some(1)), 40);
        assert_eq!(clamp_screen_lines(Some(1000)), 1000);
        assert_eq!(clamp_screen_lines(Some(99_999)), 2000);

        let ok = validate_terminal_keys(&["Escape".into(), "  Ctrl+C ".into(), "Shift+Tab".into(), "1".into(), "y".into()]).unwrap();
        assert_eq!(ok, vec!["escape", "ctrl+c", "shift+tab", "1", "y"]);

        assert!(validate_terminal_keys(&[]).is_err(), "empty keys rejected");
        assert!(validate_terminal_keys(&vec!["enter".into(); 9]).is_err(), ">8 keys rejected");
        for bad in ["rm -rf /", "a", "ctrl+alt+del", "cmd+q", "\x1b", "enter\n", "f1"] {
            assert!(validate_terminal_keys(&[bad.into()]).is_err(), "disallowed key {bad:?} must be rejected");
        }
    }

    #[tokio::test]
    async fn send_keys_endpoint_guards_bad_keys_and_missing_panes() {
        let mut core = crate::hub::test_core();
        let id = core.open(&Who::Owner, "Terminal key test", json!({ "protocol": "agent" })).unwrap();
        let shared = Shared::new(core);
        let app = router(shared);

        // Invalid key -> 400 Bad Request
        let bad_req = Request::builder()
            .method("POST")
            .uri(format!("/api/dockets/{id}/keys"))
            .header("host", "127.0.0.1:7500")
            .header("x-wheelhouse", "1")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"keys":["rm -rf /"]}"#))
            .unwrap();
        assert_eq!(app.clone().oneshot(bad_req).await.unwrap().status(), StatusCode::BAD_REQUEST);

        // Empty key list -> 400 Bad Request
        let empty_req = Request::builder()
            .method("POST")
            .uri(format!("/api/dockets/{id}/keys"))
            .header("host", "127.0.0.1:7500")
            .header("x-wheelhouse", "1")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"keys":[]}"#))
            .unwrap();
        assert_eq!(app.clone().oneshot(empty_req).await.unwrap().status(), StatusCode::BAD_REQUEST);

        // Valid key on docket with no open pane -> 409 Conflict
        let closed_req = Request::builder()
            .method("POST")
            .uri(format!("/api/dockets/{id}/keys"))
            .header("host", "127.0.0.1:7500")
            .header("x-wheelhouse", "1")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"keys":["escape"]}"#))
            .unwrap();
        assert_eq!(app.oneshot(closed_req).await.unwrap().status(), StatusCode::CONFLICT);
    }

    #[test]
    fn translate_vt_input_maps_keys_and_unwraps_bracketed_paste() {
        assert_eq!(translate_vt_input("\r"), Some(FallbackInput::Key("enter")));
        assert_eq!(translate_vt_input("\x1b"), Some(FallbackInput::Key("escape")));
        assert_eq!(translate_vt_input("\x03"), Some(FallbackInput::Key("ctrl+c")));
        assert_eq!(translate_vt_input("\x1b[Z"), Some(FallbackInput::Key("shift+tab")));
        assert_eq!(translate_vt_input("\x1b[A"), Some(FallbackInput::Key("up")));
        assert_eq!(translate_vt_input("\x1b[200~hello world\x1b[201~"), Some(FallbackInput::Paste("hello world")));
        assert_eq!(translate_vt_input("a"), Some(FallbackInput::Paste("a")));
        assert_eq!(translate_vt_input(""), None);
    }

    /// Steering a working Antigravity agent records exactly one prompt note
    /// whether `PreInvocation` fires while `runtime.steer()` is still awaiting
    /// or after it returns, and clears `pending_prompt` cleanly if `steer()` fails.
    #[tokio::test]
    async fn local_steer_deduplicates_hook_before_after_and_clears_on_failure() {
        use std::os::unix::fs::PermissionsExt;

        let _env_lock = crate::settings::ENV_LOCK.lock().await;
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-steer-race-{}", crate::control::store::new_id().short())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let pasted = dir.0.join("pasted");
        let release = dir.0.join("release");
        let blocked = dir.0.join("blocked");
        let rex = dir.0.join("fake-rex");
        let script = format!(
            r#"#!/bin/sh
set -eu
if [ "${{1:-}}" = "--autostart=false" ]; then shift; fi
case "${{1:-}} ${{2:-}}" in
  "block call")
    if [ -f "{blocked}" ]; then
      printf '{{"records":[{{"id":"","state":"blocked","kind":"permission","app":"antigravity","msg":"Run tool?"}}]}}\n'
    else
      printf '{{"records":[{{"id":"","state":"working","app":"antigravity"}}]}}\n'
    fi
    ;;
  "api call")
    cat >/dev/null
    : > "{pasted}"
    printf '{{}}\n'
    ;;
  "send-key "*)
    while [ ! -f "{release}" ]; do
      sleep 0.02
    done
    ;;
  "capture "*)
    printf '▸ queued (alt+m to send immediately)\n'
    ;;
  *)
    ;;
esac
"#,
            blocked = blocked.display(),
            pasted = pasted.display(),
            release = release.display(),
        );
        std::fs::write(&rex, script).unwrap();
        std::fs::set_permissions(&rex, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _rex_guard = crate::settings::EnvGuard::set(&[("WH_REX", Some(rex.as_path()))]);

        let shared = Shared::new(crate::hub::test_core());
        let app = router(shared.clone());
        let docket = {
            let mut core = shared.lock();
            core.mirror.set_link(crate::runtime::Kind::Rex, true, None, true);
            let fg = json!({ "foreground": { "name": "agy", "cwd": "/Users/you/git/api" } });
            core.mirror.apply_pane_status(
                "session:s1",
                "block:agy-steer",
                vec![crate::mirror::Record { state: "working".into(), app: Some("antigravity".into()), ..Default::default() }],
                Some(&fg),
                None,
            );
            crate::agents::reconcile(&mut core, ["block:agy-steer".to_string()]);
            crate::agents::hook(&mut core, "SessionStart", "agy", "block:agy-steer", &json!({ "conversationId": "conv-steer", "cwd": "/Users/you/git/api" })).unwrap();
            crate::agents::docket_of(&core, "block:agy-steer").unwrap()
        };

        let notes_for = |body: &str| {
            let core = shared.lock();
            core.store
                .entries(&docket)
                .unwrap()
                .into_iter()
                .filter_map(|s| s.entry().ok())
                .filter(|e| e.kind == "note" && e.data["via"] == "prompt" && e.body.as_deref() == Some(body))
                .collect::<Vec<_>>()
        };

        // Case A: PreInvocation fires WHILE runtime.steer() is awaiting (exact S-160 race).
        let sh_a = shared.clone();
        let dk_a = docket.clone();
        let steer_task = tokio::spawn(async move {
            send_to(&sh_a, dk_a, SendReq { text: "Check the steer race".into(), queue: false, block: Some("block:agy-steer".into()), steer: true, nonce: None }).await
        });
        for _ in 0..200 {
            if pasted.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(pasted.exists(), "stand-in rex should have received paste");
        let (st, _) = post_json(
            &app,
            "/api/hook",
            json!({
                "event": "PreInvocation",
                "agent": "agy",
                "block": "block:agy-steer",
                "payload": { "conversationId": "conv-steer", "invocationNum": 0, "lastUserInput": "Check the steer race" },
                "memory": "off",
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(shared.lock().agents.by_block["block:agy-steer"].pending_prompt().is_none(), "hook consumed pending_prompt mid-steer");
        std::fs::write(&release, "").unwrap();
        let (ok_v,) = (steer_task.await.unwrap().unwrap().0,);
        assert_eq!((ok_v["ok"].as_bool(), ok_v["steered"].as_bool()), (Some(true), Some(true)));
        let found_a = notes_for("Check the steer race");
        assert_eq!(found_a.len(), 1, "mid-steer hook must not produce a second note: {found_a:?}");
        assert_eq!((found_a[0].data["from"].as_str(), found_a[0].data["steer"].as_bool()), (Some("wheelhouse"), Some(true)));
        assert!(shared.lock().agents.by_block["block:agy-steer"].pending_prompt().is_none(), "pending_prompt must stay cleared, not re-armed");

        // A later legitimate repeat of the exact same words is still recorded.
        let (st, _) = post_json(
            &app,
            "/api/hook",
            json!({
                "event": "PreInvocation",
                "agent": "agy",
                "block": "block:agy-steer",
                "payload": { "conversationId": "conv-steer", "invocationNum": 0, "lastUserInput": "Check the steer race" },
                "memory": "off",
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(notes_for("Check the steer race").len(), 2, "later repeat after consumed steer must record");

        // Case B: PreInvocation fires AFTER runtime.steer() returns (with leading space and CRLF normalization).
        let res_b =
            send_to(&shared, docket.clone(), SendReq { text: "  Check after steer  \r\n".into(), queue: false, block: Some("block:agy-steer".into()), steer: true, nonce: None })
                .await
                .unwrap()
                .0;
        assert_eq!(res_b["steered"].as_bool(), Some(true));
        let (st, _) = post_json(
            &app,
            "/api/hook",
            json!({
                "event": "PreInvocation",
                "agent": "agy",
                "block": "block:agy-steer",
                "payload": { "conversationId": "conv-steer", "invocationNum": 0, "lastUserInput": "Check after steer" },
                "memory": "off",
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let found_b: Vec<_> = shared
            .lock()
            .store
            .entries(&docket)
            .unwrap()
            .into_iter()
            .filter_map(|s| s.entry().ok())
            .filter(|e| e.kind == "note" && e.data["via"] == "prompt" && e.body.as_deref().map(str::trim) == Some("Check after steer"))
            .collect();
        assert_eq!(found_b.len(), 1, "post-steer hook must deduplicate against pre-armed pending_prompt: {found_b:?}");
        assert!(shared.lock().agents.by_block["block:agy-steer"].pending_prompt().is_none());

        // Case C: steer() fails (pane blocked on permission prompt) -> 409, zero notes, pending_prompt cleared cleanly.
        std::fs::write(&blocked, "").unwrap();
        let err = send_to(&shared, docket.clone(), SendReq { text: "Failed steer".into(), queue: false, block: Some("block:agy-steer".into()), steer: true, nonce: None }).await;
        assert_eq!(err.unwrap_err().0, StatusCode::CONFLICT);
        assert!(notes_for("Failed steer").is_empty(), "failed steer must not record a note");
        assert!(shared.lock().agents.by_block["block:agy-steer"].pending_prompt().is_none(), "failed steer must clear pending_prompt");
        // Subsequent genuine prompt with the same text is NOT swallowed.
        let (st, _) = post_json(
            &app,
            "/api/hook",
            json!({
                "event": "PreInvocation",
                "agent": "agy",
                "block": "block:agy-steer",
                "payload": { "conversationId": "conv-steer", "invocationNum": 0, "lastUserInput": "Failed steer" },
                "memory": "off",
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(notes_for("Failed steer").len(), 1, "prompt after failed steer must record");

        // Case D: Two consecutive steers before either hook fires deduplicate BOTH cleanly.
        let _ = std::fs::remove_file(&blocked);
        for text in ["First consecutive steer", "Second consecutive steer"] {
            let res =
                send_to(&shared, docket.clone(), SendReq { text: text.into(), queue: false, block: Some("block:agy-steer".into()), steer: true, nonce: None }).await.unwrap().0;
            assert_eq!(res["steered"].as_bool(), Some(true));
        }
        for text in ["First consecutive steer", "Second consecutive steer"] {
            let (st, _) = post_json(
                &app,
                "/api/hook",
                json!({
                    "event": "PreInvocation",
                    "agent": "agy",
                    "block": "block:agy-steer",
                    "payload": { "conversationId": "conv-steer", "invocationNum": 0, "lastUserInput": text },
                    "memory": "off",
                }),
            )
            .await;
            assert_eq!(st, StatusCode::OK);
            assert_eq!(notes_for(text).len(), 1, "consecutive steer {text:?} must record exactly once");
        }
        assert!(shared.lock().agents.by_block["block:agy-steer"].pending_prompts.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn local_hub_routes_use_rex_adapter_in_api_mode_including_live_terminal_stream() {
        let _lock = crate::settings::ENV_LOCK.lock().await;
        // Point WH_REX at a nonexistent binary so any accidental CLI spawn fails loudly.
        let _env = crate::settings::EnvGuard::set(&[("WH_REX", Some(std::path::Path::new("/nonexistent/rex-cli-must-not-run")))]);

        let world = json!({
            "host_id": "host-s166",
            "instance_id": "boot-s166",
            "sessions": [{
                "session_id": "session:wh",
                "label": "wheelhouse",
                "windows": [{
                    "window_id": "window:ship",
                    "label": "ship",
                    "blocks": [{
                        "block_id": "block:ship",
                        "label": "ship",
                        "cwd": "/w",
                        "process": "claude",
                        "pid": 1234,
                        "screen": "screen line 1\nscreen line 2\n❯ ",
                        "records": [{ "state": "idle", "app": "claude-code", "updated_at": "2026-12-29T00:00:00Z" }]
                    }]
                }]
            }]
        });
        let mock = crate::worker::rex::mock::MockRex::start(world).await;
        let adapter = crate::worker::rex::RexAdapter::with_endpoint(crate::worker::rex::RexSetting::Api, mock.server.endpoint());
        adapter.choose().await;
        let _adapter_guard = crate::worker::rex::TestAdapterGuard::install(adapter);

        let mut core = crate::hub::test_core();
        core.mirror.set_link(crate::runtime::Kind::Rex, true, None, true);
        let sess = crate::mirror::Session {
            runtime: crate::runtime::Kind::Rex,
            session_id: "session:wh".into(),
            label: "wheelhouse".into(),
            windows: vec![crate::mirror::Window { window_id: "window:ship".into(), label: "ship".into() }],
            host: None,
            coverage: crate::mirror::Coverage::Complete,
        };
        let _ = core.mirror.apply_session(crate::mirror::SessionSnapshot {
            session: sess,
            blocks: vec![("block:ship".into(), "ship".into(), crate::mirror::TERMINAL.into(), Some("window:ship".into()))],
        });
        core.mirror.apply_pane_status(
            "session:wh",
            "block:ship",
            vec![crate::mirror::Record { state: "idle".into(), app: Some("claude-code".into()), updated_at: Some("2026-12-29T00:00:00Z".into()), ..Default::default() }],
            None,
            None,
        );
        let agent = json!({ "app": "claude-code", "host": "local", "block": "block:ship", "rex_session": "wheelhouse", "pane": "ship" });
        let docket = core.open(&Who::Hub, "S-166 API route test", json!({ "protocol": "agent", "agent": agent })).unwrap();
        crate::agents::load(&mut core).unwrap();
        let shared = Shared::new(core);
        let app = router(shared.clone());

        // 1. GET /screen goes through RexAdapter API.
        let req = Request::builder().method("GET").uri(format!("/api/dockets/{docket}/screen?lines=40")).header("host", "127.0.0.1:7500").body(Body::empty()).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert!(body["text"].as_str().is_some_and(|t| t.contains("screen line 2")), "{body}");

        // 2. POST /keys with y, n, escape goes through RexAdapter API.
        let (st, _) = post_json(&app, &format!("/api/dockets/{docket}/keys"), json!({ "keys": ["y", "n", "escape"] })).await;
        assert_eq!(st, StatusCode::OK);
        let sent_keys: Vec<String> =
            mock.read()["keys"].as_array().unwrap().iter().filter(|k| k["key"]["action"] == "press").filter_map(|k| k["key"]["key"].as_str().map(str::to_string)).collect();
        assert_eq!(sent_keys, vec!["key_y", "key_n", "escape"]);

        // 3. POST /open focuses pane via RexAdapter API.
        let (st, _) = post_json(&app, &format!("/api/dockets/{docket}/open"), json!({})).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(mock.read()["focused"], json!([{ "session": "session:wh", "block": "block:ship" }]));

        // 4. POST /send pastes + presses Enter via RexAdapter API.
        let (st, _) = post_json(&app, &format!("/api/dockets/{docket}/send"), json!({ "text": "Ping over API" })).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(mock.read()["pasted"], json!([{ "block": "block:ship", "text": "Ping over API" }]));

        // 4b. POST /send with steer:true steers a working agent via RexAdapter API.
        mock.edit(|w| w["sessions"][0]["windows"][0]["blocks"][0]["records"][0]["state"] = json!("working"));
        shared.lock().mirror.apply_pane_status(
            "session:wh",
            "block:ship",
            vec![crate::mirror::Record { state: "working".into(), app: Some("claude-code".into()), updated_at: Some("2026-12-29T00:00:01Z".into()), ..Default::default() }],
            None,
            None,
        );
        let (st, steer_body) = post_json(&app, &format!("/api/dockets/{docket}/send"), json!({ "text": "Steer over API", "steer": true })).await;
        assert_eq!(st, StatusCode::OK, "{steer_body}");
        assert_eq!(steer_body["steered"], true);
        assert_eq!(mock.read()["pasted"].as_array().unwrap().len(), 2);

        // 4c. POST /approve checks live records + screen and sends key via RexAdapter API.
        let perm_rec = json!({
            "id": "",
            "state": "blocked",
            "kind": "permission",
            "app": "claude-code",
            "msg": "Run cargo test",
            "updated_at": "2026-12-29T00:00:02Z"
        });
        mock.edit(|w| w["sessions"][0]["windows"][0]["blocks"][0]["records"] = json!([perm_rec]));
        shared.lock().mirror.apply_pane_status(
            "session:wh",
            "block:ship",
            vec![crate::mirror::Record {
                id: String::new(),
                state: "blocked".into(),
                kind: Some("permission".into()),
                app: Some("claude-code".into()),
                msg: Some("Run cargo test".into()),
                updated_at: Some("2026-12-29T00:00:02Z".into()),
                ..Default::default()
            }],
            None,
            None,
        );
        // Clear the permission record as soon as `block.event` receives the approval key so approve() returns quickly.
        let mock_world_for_approve = mock.world.clone();
        mock.server.on("block.event", move |p| {
            let mut w = mock_world_for_approve.lock().unwrap();
            if p["event"]["type"] == "key" {
                w["sessions"][0]["windows"][0]["blocks"][0]["records"] = json!([{ "state": "working", "app": "claude-code", "updated_at": "2026-12-29T00:00:03Z" }]);
                let arr = w["keys"].as_array_mut().unwrap();
                arr.push(json!({ "block": p["block_id"], "key": p["event"]["payload"] }));
                return Ok(json!({}));
            }
            Ok(json!({}))
        });
        let (st, app_body) =
            post_json(&app, &format!("/api/dockets/{docket}/approve"), json!({ "record": "", "msg": "Run cargo test", "updated_at": "2026-12-29T00:00:02Z" })).await;
        assert_eq!(st, StatusCode::OK, "{app_body}");
        assert_eq!(app_body["cleared"], true);

        // 4d. GET /picker reads live records + screen via RexAdapter API.
        mock.edit(|w| {
            w["sessions"][0]["windows"][0]["blocks"][0]["records"] =
                json!([{ "id": "", "state": "blocked", "kind": "question", "app": "claude-code", "updated_at": "2026-12-29T00:00:04Z" }]);
        });
        shared.lock().mirror.apply_pane_status(
            "session:wh",
            "block:ship",
            vec![crate::mirror::Record {
                id: String::new(),
                state: "blocked".into(),
                kind: Some("question".into()),
                app: Some("claude-code".into()),
                updated_at: Some("2026-12-29T00:00:04Z".into()),
                ..Default::default()
            }],
            None,
            None,
        );
        let req = Request::builder().method("GET").uri(format!("/api/dockets/{docket}/picker")).header("host", "127.0.0.1:7500").body(Body::empty()).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let pick_body: Value = serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert_eq!(pick_body["since"], "2026-12-29T00:00:04Z");

        // 5. POST /api/panes/name renames block via RexAdapter API.
        let (st, _) = post_json(&app, "/api/panes/name", json!({ "block": "block:ship", "name": "ship-v2" })).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(mock.read()["sessions"][0]["windows"][0]["blocks"][0]["label"], "ship-v2");

        // 6. POST /terminal/input writes directly via com.superlogical.terminal.write.
        let (st, _) = post_json(&app, &format!("/api/dockets/{docket}/terminal/input"), json!({ "data": "ls\r" })).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(mock.read()["written"], json!([{ "block": "block:ship", "data": "ls\r" }]));

        // 7. GET /terminal/stream emits hello: {"mode":"live"}, streams Output/Resize/Theme/Exit,
        //    and detaches cleanly once the stream finishes.
        let req = Request::builder().method("GET").uri(format!("/api/dockets/{docket}/terminal/stream")).header("host", "127.0.0.1:7500").body(Body::empty()).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mock_stream = tokio::time::timeout(Duration::from_secs(2), mock.next_terminal_stream()).await.expect("data.connect opened live stream");
        assert!(mock.attached_sessions().contains("session:wh"));
        mock_stream.push(b"\x1b[36mlive-vt\x1b[0m");
        mock_stream.push_rex_message(json!({ "type": "resize", "cols": 100, "rows": 30 }));
        mock_stream.push_rex_message(json!({ "type": "theme", "foreground": "#eeeeee", "background": "#111111", "scheme": "dark" }));
        mock_stream.push_rex_message(json!({ "type": "child_exited", "exit_code": 0 }));
        mock_stream.end(1000, "");
        let sse_bytes = tokio::time::timeout(Duration::from_secs(3), axum::body::to_bytes(resp.into_body(), 1 << 20)).await.expect("SSE finished").unwrap();
        let sse = String::from_utf8_lossy(&sse_bytes);
        assert!(sse.contains("event: hello") && sse.contains("\"mode\":\"live\""), "expected live hello in SSE:\n{sse}");
        let expected_b64 = base64::engine::general_purpose::STANDARD.encode(b"\x1b[36mlive-vt\x1b[0m");
        assert!(sse.contains(&expected_b64), "expected VT output chunk in SSE:\n{sse}");
        assert!(sse.contains("event: resize") && sse.contains("\"cols\":100"), "expected resize in SSE:\n{sse}");
        assert!(sse.contains("event: theme") && sse.contains("\"scheme\":\"dark\""), "expected theme in SSE:\n{sse}");
        assert!(sse.contains("event: exit") && sse.contains("\"code\":0"), "expected exit in SSE:\n{sse}");
        assert!(sse.contains("event: end"), "expected end in SSE:\n{sse}");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !mock.attached_sessions().is_empty() {
            assert!(tokio::time::Instant::now() < deadline, "session.detach must run after live stream ends");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // 8. When data.connect fails, /terminal/stream logs and falls back cleanly to mode: "poll".
        mock.server.fail("data.connect", ::rex::ErrorCode::Internal, 500, "stream unavailable");
        let req = Request::builder().method("GET").uri(format!("/api/dockets/{docket}/terminal/stream")).header("host", "127.0.0.1:7500").body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        use tokio_stream::StreamExt as _;
        let mut data_stream = resp.into_body().into_data_stream();
        let mut acc = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !acc.contains("event: data") {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(!rem.is_zero(), "timed out waiting for poll fallback SSE; got:\n{acc}");
            if let Some(Ok(bytes)) = tokio::time::timeout(rem, data_stream.next()).await.expect("frame timeout") {
                acc.push_str(&String::from_utf8_lossy(&bytes));
            }
        }
        assert!(acc.contains("\"mode\":\"poll\""), "expected poll fallback hello:\n{acc}");
        assert!(mock.attached_sessions().is_empty(), "failed data.connect must still detach");
    }

    /// Saving `execution.rex` via `POST /api/settings` (including clearing back
    /// to the default `null` → `"auto"`) and restoring a prior `settings.json`
    /// via `POST /api/settings/history/restore` must hot-reload the hub's
    /// embedded worker `RexAdapter` live without requiring a hub restart.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn settings_change_and_history_restore_hot_reload_embedded_worker_rex_backend() {
        let _lock = crate::settings::ENV_LOCK.lock().await;
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-rex-live-settings-{}", crate::control::store::new_id().short())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let settings_file = dir.0.join("settings.json");
        std::fs::write(&settings_file, "{\"execution\":{\"rex\":\"cli\"}}\n").unwrap();
        let _env = crate::settings::EnvGuard::set(&[("WH_CONFIG", Some(dir.0.as_path())), ("WH_SETTINGS", Some(settings_file.as_path())), ("WH_REX", None)]);

        let mock = crate::worker::rex::mock::MockRex::start(json!({ "sessions": [] })).await;
        let adapter = crate::worker::rex::RexAdapter::with_endpoint(crate::worker::rex::RexSetting::Cli, mock.server.endpoint());
        adapter.choose().await;
        assert_eq!(adapter.in_use().backend, "cli");

        let mut ws = crate::worker::Settings::new(std::path::PathBuf::from("/bin/true"), dir.0.join("wh.sock"));
        ws.use_local_config = true;
        ws.worker_config_path = Some(dir.0.join("worker.json"));
        let worker = crate::worker::Worker::open(&dir.0.join("worker"), ws, std::sync::Arc::new(crate::worker::observe::Later::default()), adapter).unwrap();

        let mut core = crate::hub::test_core();
        core.runs.worker = Some(worker.clone());
        let app = router(Shared::new(core));

        let wait_backend = |w: &crate::worker::Worker, want: &'static str| {
            let w = w.clone();
            async move {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
                while w.rex.in_use().backend != want {
                    assert!(tokio::time::Instant::now() < deadline, "timed out waiting for backend {want}; got {:?}", w.rex.in_use());
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
            }
        };

        // 1. Live switch cli -> auto (resolves to api on MockRex).
        let (st, v) = post_json(&app, "/api/settings", json!({ "execution": { "rex": "auto" } })).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        wait_backend(&worker, "api").await;

        // 2. Live switch auto -> cli.
        let (st, v) = post_json(&app, "/api/settings", json!({ "execution": { "rex": "cli" } })).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        wait_backend(&worker, "cli").await;

        // 3. Clearing execution.rex to null falls back to schema default "auto" (api), not boot initial_rex (cli).
        let (st, v) = post_json(&app, "/api/settings", json!({ "execution": { "rex": null } })).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        wait_backend(&worker, "api").await;

        // 4. Restoring a history snapshot containing `"rex": "cli"` switches live back to cli.
        let (st, hist) = get_json(&app, "/api/settings/history").await;
        assert_eq!(st, StatusCode::OK, "{hist}");
        let cli_id = hist
            .as_array()
            .unwrap()
            .iter()
            .find_map(|e| {
                let id = e["id"].as_str()?;
                let text = crate::settings::history::read(id).ok()?;
                text.contains("\"cli\"").then(|| id.to_string())
            })
            .expect("history entry with cli");
        let base_hash = crate::execution::ids::Digest::of(&std::fs::read(&settings_file).unwrap()).hex().to_string();
        let (st, v) = post_json(&app, "/api/settings/history/restore", json!({ "id": cli_id, "base": base_hash })).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        wait_backend(&worker, "cli").await;
    }

    /// Bidirectional browser WebSocket (`GET /api/dockets/{id}/terminal/ws`):
    /// - Refuses cross-origin / missing-origin upgrades (403 CSWSH protection).
    /// - Accepts same-origin upgrade, sends `hello` with authoritative `cols`/`rows`
    ///   and `can_resize: true` before frame 0.
    /// - Streams coalesced raw binary VT frames (`0x00` tag, zero Base64).
    /// - Pipelines `input` straight into Rex without HTTP round-trips.
    /// - Applies Fit `resize` (`session.own_block` + `terminal.resize`) and `disown`,
    ///   and automatically disowns + detaches when the browser socket closes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn browser_terminal_ws_cswsh_binary_stream_input_and_fit_resize() {
        use futures_util::SinkExt as _;
        use tokio_tungstenite::tungstenite::Message as ClientMsg;
        use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
        use tokio_tungstenite::tungstenite::http::HeaderValue;

        let _lock = crate::settings::ENV_LOCK.lock().await;
        let _env = crate::settings::EnvGuard::set(&[("WH_REX", None)]);

        let mock = crate::worker::rex::mock::MockRex::start(json!({
            "sessions": [{
                "session_id": "session:ws-1",
                "label": "ws",
                "windows": [{
                    "window_id": "window:ws-1",
                    "label": "agent",
                    "blocks": [{
                        "block_id": "block:ws-1",
                        "label": "agent",
                        "cwd": "/tmp",
                        "process": "claude",
                        "pid": 9001,
                        "cols": 140,
                        "rows": 44,
                        "stream_init": "\x1b[32minit-snap\x1b[0m",
                        "records": [{ "app": "claude-code", "state": "idle", "updated_at": "2026-12-29T00:00:00Z" }]
                    }]
                }]
            }]
        }))
        .await;
        let adapter = crate::worker::rex::RexAdapter::with_endpoint(crate::worker::rex::RexSetting::Api, mock.server.endpoint());
        adapter.choose().await;
        let _active_guard = crate::worker::rex::TestAdapterGuard::install(adapter);

        let mut core = crate::hub::test_core();
        core.mirror.set_link(crate::runtime::Kind::Rex, true, None, true);
        let sess = crate::mirror::Session {
            runtime: crate::runtime::Kind::Rex,
            session_id: "session:ws-1".into(),
            label: "ws".into(),
            windows: vec![crate::mirror::Window { window_id: "window:ws-1".into(), label: "agent".into() }],
            host: None,
            coverage: crate::mirror::Coverage::Complete,
        };
        let _ = core.mirror.apply_session(crate::mirror::SessionSnapshot {
            session: sess,
            blocks: vec![("block:ws-1".into(), "agent".into(), crate::mirror::TERMINAL.into(), Some("window:ws-1".into()))],
        });
        core.mirror.apply_pane_status(
            "session:ws-1",
            "block:ws-1",
            vec![crate::mirror::Record { state: "idle".into(), app: Some("claude-code".into()), updated_at: Some("2026-12-29T00:00:00Z".into()), ..Default::default() }],
            None,
            None,
        );
        let agent = json!({ "app": "claude-code", "host": "local", "block": "block:ws-1", "rex_session": "ws", "pane": "agent" });
        let docket = core.open(&Who::Hub, "WS terminal", json!({ "protocol": "agent", "agent": agent })).unwrap();
        crate::agents::load(&mut core).unwrap();
        let shared = Shared::new(core);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, router(shared)).await;
        });

        // 1. Cross-origin WS upgrade -> 403 Forbidden (CSWSH blocked).
        let ws_url = format!("ws://{addr}/api/dockets/{docket}/terminal/ws");
        let mut evil_req = ws_url.as_str().into_client_request().unwrap();
        evil_req.headers_mut().insert("origin", HeaderValue::from_static("https://evil.example"));
        let evil_err = tokio_tungstenite::connect_async(evil_req).await.unwrap_err();
        assert!(evil_err.to_string().contains("403"), "cross-origin WS must be 403, got: {evil_err}");

        // 2. Missing Origin & missing X-Wheelhouse -> 403 Forbidden.
        let bare_req = ws_url.as_str().into_client_request().unwrap();
        let bare_err = tokio_tungstenite::connect_async(bare_req).await.unwrap_err();
        assert!(bare_err.to_string().contains("403"), "originless WS without X-Wheelhouse must be 403, got: {bare_err}");

        // 3. Same-origin WS upgrade -> 101 Switching Protocols + live hello with cols/rows!
        let mut ok_req = ws_url.as_str().into_client_request().unwrap();
        ok_req.headers_mut().insert("origin", HeaderValue::from_str(&format!("http://{addr}")).unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(ok_req).await.expect("same-origin WS connects");

        let hello_msg = tokio::time::timeout(Duration::from_secs(3), ws.next()).await.unwrap().unwrap().unwrap();
        let hello: Value = serde_json::from_str(hello_msg.to_text().unwrap()).unwrap();
        assert_eq!(hello["type"], "hello");
        assert_eq!(hello["mode"], "live");
        assert_eq!(hello["can_resize"], true);
        assert_eq!((hello["cols"].as_u64(), hello["rows"].as_u64()), (Some(140), Some(44)));

        let mock_stream = mock.next_terminal_stream().await;

        // 4. Initial snapshot arrives as raw binary frame prefixed with WS_BIN_DATA (0x00).
        let bin_msg = tokio::time::timeout(Duration::from_secs(3), ws.next()).await.unwrap().unwrap().unwrap();
        let ClientMsg::Binary(bytes) = bin_msg else { panic!("expected binary VT frame, got {bin_msg:?}") };
        assert_eq!(bytes[0], WS_BIN_DATA);
        assert_eq!(&bytes[1..], b"\x1b[32minit-snap\x1b[0m");

        // 5. Pipelined input over WS reaches Rex directly.
        ws.send(ClientMsg::Text(json!({ "type": "input", "data": "echo fast\r" }).to_string().into())).await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let written = mock.read()["written"].as_array().cloned().unwrap_or_default();
            if written.iter().any(|w| w["data"] == "echo fast\r") {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "pipelined WS input did not arrive: {written:?}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // 6. Fit resize claims ownership + resizes Rex PTY, echoing Resize back to browser.
        ws.send(ClientMsg::Text(json!({ "type": "resize", "cols": 60, "rows": 26 }).to_string().into())).await.unwrap();
        let resize_msg = tokio::time::timeout(Duration::from_secs(3), ws.next()).await.unwrap().unwrap().unwrap();
        let resize: Value = serde_json::from_str(resize_msg.to_text().unwrap()).unwrap();
        assert_eq!(resize, json!({ "type": "resize", "cols": 60, "rows": 26 }));
        assert_eq!(mock.calls("session.own_block").len(), 1);

        // 7. Closing browser WS automatically disowns block ownership and detaches session.
        drop(mock_stream);
        let _ = ws.close(None).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !mock.attached_sessions().is_empty() || mock.calls("session.disown_block").is_empty() {
            assert!(tokio::time::Instant::now() < deadline, "closing browser WS must disown and detach");
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(mock.calls("session.disown_block").len(), 1);
        srv.abort();
    }

    #[tokio::test]
    async fn s180_pr4_docket_usage_budget_override_and_guardrails() {
        let _env_lock = crate::settings::ENV_LOCK.lock().await;
        let tmp = std::env::temp_dir().join(format!("wh-pr4-budget-{}", crate::control::store::new_id().short()));
        std::fs::create_dir_all(&tmp).unwrap();
        let settings_path = tmp.join("settings.json");
        std::fs::write(
            &settings_path,
            serde_json::to_string(&json!({
                "execution": {
                    "docket_cost_warn_usd": 0.50,
                    "docket_cost_cap_usd": 1.00,
                    "docket_max_sandboxes": 1
                },
                "prices": {
                    "anthropic": { "claude-opus-4-6": { "input": 10.0, "output": 30.0, "cache_read": 1.0, "cache_write": 12.5 } }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let _env = crate::settings::EnvGuard::set(&[("WH_SETTINGS", Some(settings_path.as_path()))]);

        let mut core = crate::hub::test_core();
        let docket = core.open(&Who::Hub, "PR4 budget guardrails", json!({ "protocol": "agent" })).unwrap();
        // Seed $0.60 spend (over warn $0.50, under cap $1.00).
        core.store
            .put_usage(&[crate::usage::Row {
                file: "claude:budget.jsonl".into(),
                minute: 1_765_000_020,
                provider: "anthropic".into(),
                model: "claude-opus-4-6".into(),
                docket: docket.clone(),
                tokens: [60_000, 0, 0, 0], // $0.60
                write_1h: 0,
            }])
            .unwrap();
        let shared = Shared::new(core);
        let app = router(shared.clone());

        // 1. GET /api/v1/dockets/{id}/usage returns exact DocketUsage JSON; 404 for unknown docket.
        let r_usage =
            app.clone().oneshot(Request::builder().uri(format!("/api/v1/dockets/{docket}/usage")).header("host", "127.0.0.1:7500").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(r_usage.status(), StatusCode::OK);
        let usage_v: Value = serde_json::from_slice(&axum::body::to_bytes(r_usage.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert_eq!(usage_v["docket"], docket);
        assert_eq!(usage_v["cost_micros"], 600_000);
        assert_eq!(usage_v["cost_usd"], 0.6);
        assert_eq!(usage_v["budget"]["warn_exceeded"], true);
        assert_eq!(usage_v["budget"]["cap_exceeded"], false);

        let r_404 = app.clone().oneshot(Request::builder().uri("/api/v1/dockets/D-99999/usage").header("host", "127.0.0.1:7500").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(r_404.status(), StatusCode::NOT_FOUND);

        // 2. GET /api/dockets/{id} includes "usage".
        let r_show = app.clone().oneshot(Request::builder().uri(format!("/api/dockets/{docket}")).header("host", "127.0.0.1:7500").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(r_show.status(), StatusCode::OK);
        let show_v: Value = serde_json::from_slice(&axum::body::to_bytes(r_show.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert_eq!(show_v["usage"]["cost_micros"], 600_000);
        assert_eq!(show_v["usage"]["budget"]["warn_exceeded"], true);

        // 3. Soft warning enforcement fires at most once per docket and surfaces in evidence::attention().
        {
            let mut core = shared.lock();
            let at = core.clock.wall();
            core.commit(&[Who::Hub], |tx, s| crate::control::admit::enforce_docket_budget_in_tx(tx, s, &docket, &at)).unwrap();
            core.commit(&[Who::Hub], |tx, s| crate::control::admit::enforce_docket_budget_in_tx(tx, s, &docket, &at)).unwrap();
            let entries = core.store.entries(&docket).unwrap();
            let warn_notes: Vec<_> = entries.iter().filter_map(|e| e.entry().ok()).filter(|e| e.kind == "note" && e.data["reason"] == "budget_warn").collect();
            assert_eq!(warn_notes.len(), 1, "soft budget warning must record a docket note at most once");
            let states = core.store.states().unwrap();
            let attn = crate::evidence::attention(&core, &states);
            assert!(attn.iter().any(|a| a["docket"] == docket && a["kind"] == "budget"), "budget warning must appear in Attention: {attn:?}");
        }

        // 4. AgentCaller is rejected with 403 on both GET /usage and POST /budget-override.
        let mut req_agent_get = Request::builder().uri(format!("/api/v1/dockets/{docket}/usage")).header("host", "127.0.0.1:7500").body(Body::empty()).unwrap();
        req_agent_get.extensions_mut().insert(crate::peer::AgentCaller { pane: "agent/1".into(), block: "block:1".into() });
        assert_eq!(app.clone().oneshot(req_agent_get).await.unwrap().status(), StatusCode::FORBIDDEN);

        let mut req_agent_post = Request::builder()
            .method("POST")
            .uri(format!("/api/v1/dockets/{docket}/budget-override"))
            .header("host", "127.0.0.1:7500")
            .header("x-wheelhouse", "1")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"unlimited":true}"#))
            .unwrap();
        req_agent_post.extensions_mut().insert(crate::peer::AgentCaller { pane: "agent/1".into(), block: "block:1".into() });
        assert_eq!(app.clone().oneshot(req_agent_post).await.unwrap().status(), StatusCode::FORBIDDEN);

        // 5. Invalid cap_usd -> 400 Bad Request.
        let r_bad_cap = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/v1/dockets/{docket}/budget-override"))
                    .header("host", "127.0.0.1:7500")
                    .header("x-wheelhouse", "1")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"cap_usd":-5.0,"unlimited":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_bad_cap.status(), StatusCode::BAD_REQUEST);

        // 6. Push spend over hard cap ($1.20 >= $1.00) -> live telemetry enforcement places `budget_exceeded` hold,
        //    AND new run submission is refused with 409 `budget_exceeded`.
        {
            let mut core = shared.lock();
            core.store
                .put_usage(&[crate::usage::Row {
                    file: "claude:budget.jsonl".into(),
                    minute: 1_765_000_080,
                    provider: "anthropic".into(),
                    model: "claude-opus-4-6".into(),
                    docket: docket.clone(),
                    tokens: [60_000, 0, 0, 0], // total $1.20
                    write_1h: 0,
                }])
                .unwrap();
            let at = core.clock.wall();
            core.commit(&[Who::Hub], |tx, s| crate::control::admit::enforce_docket_budget_in_tx(tx, s, &docket, &at)).unwrap();
            let st = core.store.state(&docket).unwrap().unwrap();
            assert!(st.hold.as_deref().is_some_and(|h| h.starts_with("budget_exceeded")), "docket must be held on budget cap: {:?}", st.hold);
        }

        let run_body = |req_id: &str, placement: Value| {
            json!({
                "v": 1,
                "request_id": req_id,
                "spec": {
                    "v": 1,
                    "target": { "kind": "docket", "docket": docket },
                    "role": { "kind": "agent" },
                    "agent": { "app": "claude-code" },
                    "prompt": { "text": "test budget" },
                    "workspace": { "kind": "git", "repo": "acme/api", "head": "1111111111111111111111111111111111111111", "mode": "isolated" },
                    "placement": placement
                }
            })
            .to_string()
        };
        let r_refused = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/runs")
                    .header("host", "127.0.0.1:7500")
                    .header("x-wheelhouse", "1")
                    .header("content-type", "application/json")
                    .body(Body::from(run_body("b1000000000000000000000000000001", json!({ "mode": "auto" }))))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_refused.status(), StatusCode::CONFLICT);
        let refused_v: Value = serde_json::from_slice(&axum::body::to_bytes(r_refused.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert_eq!(refused_v["error"]["code"], "budget_exceeded");

        // 7. POST /budget-override raises cap to $5.00 -> automatically lifts `budget_exceeded` hold!
        let r_override = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/v1/dockets/{docket}/budget-override"))
                    .header("host", "127.0.0.1:7500")
                    .header("x-wheelhouse", "1")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"cap_usd":5.0,"unlimited":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_override.status(), StatusCode::OK);
        let ov_v: Value = serde_json::from_slice(&axum::body::to_bytes(r_override.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert_eq!(ov_v["budget"]["override_cap_usd"], 5.0);
        assert_eq!(ov_v["budget"]["effective_cap_usd"], 5.0);
        assert_eq!(ov_v["budget"]["cap_exceeded"], false);
        assert_eq!(shared.lock().store.state(&docket).unwrap().unwrap().hold, None, "budget_exceeded hold must be lifted");

        // 8. Sandbox cap (`docket_max_sandboxes = 1`): insert 1 sandbox attempt -> provider pool submission is refused 409 `budget_exceeded`,
        //    while non-sandbox `auto` submission succeeds (202 Accepted)!
        {
            let core = shared.lock();
            core.store
                .conn()
                .execute_batch(&format!(
                    "INSERT INTO exec_workers (worker_id, kind, label, state, enrollment, obs_quality, grant_json, created_at, updated_at)
                       VALUES ('w_sbx_cap', 'sandbox', 'sb-cap', 'active', 1, 'current', '{{}}', '2026-12-13T10:00:00Z', '2026-12-13T10:00:00Z');
                     INSERT INTO exec_runs (run_id, docket, ordinal, role_kind, spec, spec_digest, policy, principal, origin, status, desired, revision, current_n, created_at, updated_at)
                       VALUES ('r_sbx_cap', '{docket}', 99, 'agent', '{{}}', 'sha256:00', '{{}}', 'owner', 'api', 'ended', 'run', 1, 1, '2026-12-13T10:00:00Z', '2026-12-13T10:05:00Z');
                     INSERT INTO exec_attempts (run_id, n, kind, activation, offer_id, workspace_key, worker_id, phase, obs_quality, revision, created_at, updated_at, ended_at)
                       VALUES ('r_sbx_cap', 1, 'remote', 'required', 'off_cap', 'ws_cap', 'w_sbx_cap', 'ended', 'current', 1, '2026-12-13T10:00:00Z', '2026-12-13T10:05:00Z', '2026-12-13T10:05:00Z');"
                ))
                .unwrap();
        }
        let r_sbx_refused = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/runs")
                    .header("host", "127.0.0.1:7500")
                    .header("x-wheelhouse", "1")
                    .header("content-type", "application/json")
                    .body(Body::from(run_body("b1000000000000000000000000000002", json!({ "mode": "pool", "pool": "yard:rex-claude" }))))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_sbx_refused.status(), StatusCode::CONFLICT);
        let sbx_err: Value = serde_json::from_slice(&axum::body::to_bytes(r_sbx_refused.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert_eq!(sbx_err["error"]["code"], "budget_exceeded");

        let r_host_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/runs")
                    .header("host", "127.0.0.1:7500")
                    .header("x-wheelhouse", "1")
                    .header("content-type", "application/json")
                    .body(Body::from(run_body("b1000000000000000000000000000003", json!({ "mode": "auto" }))))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_host_ok.status(), StatusCode::ACCEPTED);

        // 9. Per-docket override cap enforced even when global execution caps are unset!
        std::fs::write(
            &settings_path,
            serde_json::to_string(&json!({
                "prices": {
                    "anthropic": { "claude-opus-4-6": { "input": 10.0, "output": 30.0, "cache_read": 1.0, "cache_write": 12.5 } }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let r_low_override = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/v1/dockets/{docket}/budget-override"))
                    .header("host", "127.0.0.1:7500")
                    .header("x-wheelhouse", "1")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"cap_usd":1.0,"unlimited":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_low_override.status(), StatusCode::OK);
        let r_override_refused = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/runs")
                    .header("host", "127.0.0.1:7500")
                    .header("x-wheelhouse", "1")
                    .header("content-type", "application/json")
                    .body(Body::from(run_body("b1000000000000000000000000000004", json!({ "mode": "auto" }))))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_override_refused.status(), StatusCode::CONFLICT);
        let ov_err: Value = serde_json::from_slice(&axum::body::to_bytes(r_override_refused.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert_eq!(ov_err["error"]["code"], "budget_exceeded");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn settings_test_repo_checks_and_docket_evidence_refresh() {
        let _lock = crate::settings::ENV_LOCK.lock().await;
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-test-repo-checks-{}", crate::control::store::new_id().hex())));
        let _ = std::fs::remove_dir_all(&dir.0);
        let cfg = dir.0.join("cfg");
        let repo = dir.0.join("repo");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        let run_git = |args: &[&str]| {
            let st = std::process::Command::new("git").args(args).current_dir(&repo).output().unwrap();
            assert!(st.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&st.stderr));
        };
        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["config", "user.email", "t@example.com"]);
        run_git(&["config", "user.name", "Test"]);
        std::fs::write(repo.join("README.md"), "hi\n").unwrap();
        run_git(&["add", "README.md"]);
        run_git(&["commit", "-q", "-m", "init"]);

        let settings_file = cfg.join("settings.json");
        let review_lua = cfg.join("review.lua");
        let build_lua = cfg.join("build.lua");
        let prev: Vec<(&str, Option<std::ffi::OsString>)> =
            ["WH_CONFIG", "WH_SETTINGS", "WH_REVIEW_CONFIG", "WH_BUILD_CONFIG"].into_iter().map(|k| (k, std::env::var_os(k))).collect();
        unsafe {
            std::env::set_var("WH_CONFIG", &cfg);
            std::env::set_var("WH_SETTINGS", &settings_file);
            std::env::set_var("WH_REVIEW_CONFIG", &review_lua);
            std::env::set_var("WH_BUILD_CONFIG", &build_lua);
        }
        struct Restore(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for Restore {
            fn drop(&mut self) {
                for (k, v) in self.0.drain(..).rev() {
                    unsafe {
                        match v {
                            Some(val) => std::env::set_var(k, val),
                            None => std::env::remove_var(k),
                        }
                    }
                }
            }
        }
        let _restore = Restore(prev);

        let store = crate::store::Store::open(&dir.0.join("wh.db")).unwrap();
        let keys = crate::record::Keyring::open(&dir.0.join("keys")).unwrap();
        let mut core = crate::hub::Core::new(store, keys, "you").unwrap();
        let d = core.open(&Who::Owner, "Check test", json!({ "agent": { "app": "claude-code", "host": "local", "block": "b1", "cwd": repo.display().to_string() } })).unwrap();
        let shared = Shared::new(core);
        let app = router(shared.clone());

        // Save repo + checks via POST /api/settings (which clears core.build.config = None).
        let (st, _) = post_json(
            &app,
            "/api/settings",
            json!({
                "build": {
                    "repos": {
                        "acme/api": {
                            "checkout": repo.display().to_string(),
                            "checks": {
                                "ok": { "run": "echo wall=$WH_CHECK", "required": true, "timeout": 30 },
                                "opt": { "run": "echo oops >&2; exit 2", "required": false, "timeout": 30 }
                            }
                        }
                    }
                }
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        // Simulate a cold cache (e.g. right after startup or file-watch invalidation).
        shared.lock().build.config = None;

        // GET /api/dockets/{id} immediately primes build config so evidence.configured is populated.
        let (st, page) = get_json(&app, &format!("/api/dockets/{d}")).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(page["evidence"]["repo"], "acme/api");
        let names: Vec<&str> = page["evidence"]["configured"].as_array().unwrap().iter().filter_map(|c| c["name"].as_str()).collect();
        assert_eq!(names, vec!["ok", "opt"]);

        // Test a single check.
        let (st, one) = post_json(&app, "/api/settings/repos/test-checks", json!({ "repo": "acme/api", "check": "ok" })).await;
        assert_eq!(st, StatusCode::OK, "{one}");
        assert_eq!(one["ok"], true);
        assert_eq!(one["required_ok"], true);
        assert_eq!(one["dirty"], false);
        assert_eq!(one["results"].as_array().unwrap().len(), 1);
        assert_eq!(one["results"][0]["name"], "ok");
        assert!(one["results"][0]["output"].as_str().unwrap().contains("wall=1"));

        // Test all checks (required passes, optional fails).
        let (st, all) = post_json(&app, "/api/settings/repos/test-checks", json!({ "repo": "acme/api" })).await;
        assert_eq!(st, StatusCode::OK, "{all}");
        assert_eq!(all["ok"], false);
        assert_eq!(all["required_ok"], true);
        assert_eq!(all["results"].as_array().unwrap().len(), 2);
        assert_eq!(all["results"][1]["name"], "opt");
        assert_eq!(all["results"][1]["ok"], false);
        assert_eq!(all["results"][1]["exit"], 2);
        assert!(all["results"][1]["output"].as_str().unwrap().contains("oops"));

        // Unknown repo / check -> 404.
        let (st, _) = post_json(&app, "/api/settings/repos/test-checks", json!({ "repo": "acme/missing" })).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        let (st, _) = post_json(&app, "/api/settings/repos/test-checks", json!({ "repo": "acme/api", "check": "nope" })).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }
}
