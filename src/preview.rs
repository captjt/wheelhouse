//! Previews: an app an agent serves on this Mac, for you to look at and
//! answer, from the Mac or the phone (after rex-inbox's `share`).
//!
//! Each preview gets its own HTTPS port on the tailnet (`tailscale serve
//! --https=75xx`), so the app is at `/` and its assets and cookies work as
//! on localhost. Unlike rex-inbox's, it goes through the hub: a proxy that
//! answers only the Mac's Tailscale user, on every request, and passes the
//! request on with Host/Origin set to localhost (so dev servers needn't allow
//! the tailnet name), including bidirectional WebSockets and streaming SSE.
//!
//! The preview rides on a message to you. It comes down when that message
//! is answered or filed, the agent's pane closes, the app stops answering
//! for about 15 seconds, or the agent runs `wh share --stop`.

use anyhow::{Result, anyhow, bail};
use axum::body::Body;
use axum::extract::ws::{Message as AxumWsMsg, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, Request, State};
use axum::http::{HeaderMap, HeaderName, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message as TungMsg;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use crate::hub::Shared;
use crate::messages::Caller;

/// The tailnet HTTPS ports previews take; the proxy behind each listens on
/// that port plus `BACKEND_OFFSET` on loopback.
const PORTS: std::ops::RangeInclusive<u16> = 7510..=7599;
const BACKEND_OFFSET: u16 = 1000;
const SWEEP: Duration = Duration::from_secs(5);
const MISSES: u32 = 3;

pub struct Live {
    pub message: i64,
    pub app_port: u16,
    pub block: Option<String>,
    pub misses: u32,
    task: tokio::task::JoinHandle<()>,
    /// Shared from a remote run's pane: its message is on the run's
    /// control plane, not here, and the worker's own sweep watches it.
    pub remote: bool,
}

pub async fn answers(port: u16) -> bool {
    tokio::time::timeout(Duration::from_secs(1), tokio::net::TcpStream::connect(("127.0.0.1", port))).await.is_ok_and(|r| r.is_ok())
}

async fn tailscale(args: &[&str]) -> Result<()> {
    let bin = crate::tailnet::tailscale_bin().ok_or_else(|| anyhow!("Tailscale isn't installed on this Mac"))?;
    let out = tokio::time::timeout(std::time::Duration::from_secs(30), tokio::process::Command::new(bin).args(args).kill_on_drop(true).output())
        .await
        .map_err(|_| anyhow::anyhow!("tailscale took over 30s"))??;
    if !out.status.success() {
        bail!("tailscale {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// A preview's message: its title, its body with the address, and its
/// options, the same from a local pane and a remote run's.
pub fn words(app_port: u16, url: &str, title: Option<String>, ask: Option<String>, options: Vec<String>) -> (String, String, Vec<String>) {
    let options = if options.is_empty() { vec!["Looks right".to_string(), "Needs work".to_string()] } else { options };
    let title = title.unwrap_or_else(|| format!("Preview of :{app_port}"));
    let body = format!("{}\n\n{url}", ask.as_deref().unwrap_or("Have a look."));
    (title, body, options)
}

/// A preview opened, its message not sent yet.
pub struct Opened {
    pub https_port: u16,
    pub url: String,
    pub local: String,
    task: tokio::task::JoinHandle<()>,
}

/// Share an app the caller's pane serves on `app_port`.
pub async fn share(shared: &Shared, from: &Caller, app_port: u16, title: Option<String>, ask: Option<String>, options: Vec<String>) -> Result<Value> {
    let o = open(shared, app_port).await?;
    let (title, body, options) = words(app_port, &o.url, title, ask, options);
    let mut core = shared.lock();
    let m = crate::messages::send(&mut core, from, crate::messages::ME, Some(title), &body, options)?;
    let preview = json!({ "url": o.url, "local": o.local, "https_port": o.https_port, "app_port": app_port });
    core.store.set_message_preview(m.id, &preview)?;
    core.previews.insert(o.https_port, Live { message: m.id, app_port, block: from.block.clone(), misses: 0, task: o.task, remote: false });
    core.live_changed();
    Ok(json!({ "message": m.id, "url": o.url, "local": o.local }))
}

/// Keep a preview a remote run's control plane sent its message for
/// (`message` is that control plane's): up until the worker's sweep, or
/// this hub's, takes it down.
pub fn keep_remote(shared: &Shared, o: Opened, app_port: u16, block: Option<String>, message: i64) {
    let mut core = shared.lock();
    core.previews.insert(o.https_port, Live { message, app_port, block, misses: 0, task: o.task, remote: true });
    core.live_changed();
}

/// Take down a preview whose message couldn't be sent.
pub async fn abandon(o: Opened) {
    o.task.abort();
    if let Err(e) = tailscale(&["serve", &format!("--https={}", o.https_port), "off"]).await {
        say!("preview {}: {e:#}", o.https_port);
    }
}

/// Whether the preview on `https_port` is still up.
pub fn is_up(shared: &Shared, https_port: u16) -> bool {
    shared.lock().previews.contains_key(&https_port)
}

/// The first preview port this hub hasn't taken whose loopback backend is
/// free, with its listener. Another process can hold a backend: another
/// hub on this Mac (a practice hub beside the live one) or a test, whose
/// tailnet port is then its, too, so it's skipped rather than refused.
async fn bind_backend(taken: &[u16]) -> Result<(u16, u16, tokio::net::TcpListener)> {
    let mut last = None;
    for https_port in PORTS.clone().filter(|p| !taken.contains(p)) {
        let backend = https_port + BACKEND_OFFSET;
        match tokio::net::TcpListener::bind(("127.0.0.1", backend)).await {
            Ok(l) => return Ok((https_port, backend, l)),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => last = Some(backend),
            Err(e) => bail!("binding 127.0.0.1:{backend}: {e}"),
        }
    }
    match last {
        Some(b) => bail!("every preview port is taken (the last, 127.0.0.1:{b}, by another process)"),
        None => bail!("every preview port is taken"),
    }
}

/// Open a preview of `app_port`: its proxy, and its tailnet port.
pub async fn open(shared: &Shared, app_port: u16) -> Result<Opened> {
    if !answers(app_port).await {
        bail!("nothing answers on 127.0.0.1:{app_port}: start the app first");
    }
    let (taken, host) = {
        let core = shared.lock();
        let host = core.tailnet_host.clone().ok_or_else(|| anyhow!("Tailscale isn't running, so there's nowhere to share it"))?;
        if core.previews.values().any(|p| p.app_port == app_port) {
            bail!("{app_port} is already shared; stop it first with `wh share --stop {app_port}`");
        }
        let taken: Vec<u16> = core.previews.keys().copied().collect();
        (taken, host)
    };
    let (https_port, backend, listener) = bind_backend(&taken).await?;
    let app = axum::Router::new().fallback(proxy).with_state((shared.clone(), app_port));
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    if let Err(e) = tailscale(&["serve", "--bg", &format!("--https={https_port}"), &format!("http://127.0.0.1:{backend}")]).await {
        task.abort();
        return Err(e);
    }
    let url = format!("https://{host}:{https_port}/");
    let local = format!("http://127.0.0.1:{app_port}/");
    Ok(Opened { https_port, url, local, task })
}

pub async fn take_down(shared: &Shared, https_port: u16, why: &str) {
    let live = shared.lock().previews.remove(&https_port);
    let Some(live) = live else { return };
    live.task.abort();
    if let Err(e) = tailscale(&["serve", &format!("--https={https_port}"), "off"]).await {
        say!("preview {https_port}: {e:#}");
    }
    let mut core = shared.lock();
    // A remote run's message is on its control plane: the worker says so there.
    if !live.remote {
        let _ = core.store.set_message_preview_down(live.message, why);
    }
    core.live_changed();
}

/// `wh share --stop [PORT]`: the caller's previews, or the one on PORT.
pub async fn stop(shared: &Shared, from: &Caller, app_port: Option<u16>) -> Result<usize> {
    let ports: Vec<u16> = {
        let core = shared.lock();
        core.previews.iter().filter(|(_, p)| app_port.is_none_or(|a| p.app_port == a) && (from.block.is_none() || p.block == from.block)).map(|(k, _)| *k).collect()
    };
    for p in &ports {
        take_down(shared, *p, "the agent stopped it").await;
    }
    Ok(ports.len())
}

/// Every five seconds: take down what's answered, orphaned, or gone quiet.
pub async fn sweep(shared: Shared) {
    loop {
        tokio::time::sleep(SWEEP).await;
        let checks: Vec<(u16, i64, u16, Option<String>, bool)> = shared.lock().previews.iter().map(|(k, p)| (*k, p.message, p.app_port, p.block.clone(), p.remote)).collect();
        for (https_port, msg, app_port, block, remote) in checks {
            let why = {
                let core = shared.lock();
                // A remote run's message is its control plane's: its worker
                // asks there whether you answered.
                let status = if remote { Some("open".to_string()) } else { core.store.message(msg).ok().flatten().map(|m| m.status) };
                if !matches!(status.as_deref(), Some("open")) {
                    Some("you answered it")
                } else if block.as_ref().is_some_and(|b| !core.mirror.panes.contains_key(b) && core.mirror.seen(b) == crate::mirror::Seen::Gone) {
                    Some("the agent's pane closed")
                } else {
                    None
                }
            };
            let why = match why {
                Some(w) => Some(w),
                None if !answers(app_port).await => {
                    let mut core = shared.lock();
                    let quiet = core.previews.get_mut(&https_port).map(|p| {
                        p.misses += 1;
                        p.misses >= MISSES
                    });
                    quiet.unwrap_or(false).then_some("the app stopped answering")
                }
                None => {
                    if let Some(p) = shared.lock().previews.get_mut(&https_port) {
                        p.misses = 0;
                    }
                    None
                }
            };
            if let Some(why) = why {
                take_down(&shared, https_port, why).await;
            }
        }
    }
}

const HOP: [&str; 8] = ["connection", "keep-alive", "proxy-authenticate", "proxy-authorization", "te", "trailer", "transfer-encoding", "upgrade"];

fn copy_headers(from: &HeaderMap, skip: &[&str]) -> Vec<(HeaderName, axum::http::HeaderValue)> {
    from.iter().filter(|(k, _)| !HOP.contains(&k.as_str()) && !skip.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// The preview's proxy: only the owner, then on to the app on loopback
/// (with bidirectional WebSocket relay and unbuffered HTTP/SSE streaming).
async fn proxy(State((shared, app_port)): State<(Shared, u16)>, req: Request) -> Response {
    let login = req.headers().get("tailscale-user-login").and_then(|v| v.to_str().ok()).map(str::to_string);
    let owner = shared.lock().tailnet_owner.clone();
    match (login, owner) {
        (Some(l), Some(o)) if l.eq_ignore_ascii_case(&o) => {}
        _ => return (StatusCode::FORBIDDEN, "This preview answers only the Mac's Tailscale user.").into_response(),
    }
    let path = req.uri().path_and_query().map(|p| p.as_str()).unwrap_or("/").to_string();
    let (mut parts, body) = req.into_parts();
    if let Ok(ws) = WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        let cookie = parts.headers.get("cookie").and_then(|v| v.to_str().ok()).map(str::to_string);
        let proto = parts.headers.get("sec-websocket-protocol").and_then(|v| v.to_str().ok()).map(str::to_string);
        return ws.on_upgrade(move |browser_ws| relay_preview_ws(browser_ws, app_port, path, cookie, proto));
    }
    let Ok(bytes) = axum::body::to_bytes(body, 64 << 20).await else { return (StatusCode::PAYLOAD_TOO_LARGE, "too large").into_response() };
    let client = crate::crypto::http_client_builder().redirect(reqwest::redirect::Policy::none()).connect_timeout(Duration::from_secs(10)).build();
    let Ok(client) = client else { return StatusCode::INTERNAL_SERVER_ERROR.into_response() };
    let mut out = client.request(parts.method.clone(), format!("http://127.0.0.1:{app_port}{path}"));
    for (k, v) in copy_headers(&parts.headers, &["host", "origin", "content-length", "tailscale-user-login", "tailscale-user-name", "tailscale-user-profile-pic"]) {
        out = out.header(k, v);
    }
    out = out.header("host", format!("localhost:{app_port}"));
    if parts.headers.contains_key("origin") {
        out = out.header("origin", format!("http://localhost:{app_port}"));
    }
    match out.body(bytes).send().await {
        Ok(r) => {
            let status = r.status();
            let headers = copy_headers(r.headers(), &["content-length"]);
            // Stream chunks directly so SSE (/api/events, /terminal/stream) flushes immediately without buffering.
            let stream = futures_util::stream::try_unfold(r, |mut resp| async move {
                match resp.chunk().await {
                    Ok(Some(chunk)) => Ok(Some((chunk, resp))),
                    Ok(None) => Ok(None),
                    Err(e) => Err(std::io::Error::other(e)),
                }
            });
            let mut resp = Response::new(Body::from_stream(stream));
            *resp.status_mut() = status;
            for (k, v) in headers {
                resp.headers_mut().append(k, v);
            }
            resp
        }
        Err(e) => (StatusCode::BAD_GATEWAY, format!("the app on :{app_port} didn't answer: {e}")).into_response(),
    }
}

async fn relay_preview_ws(browser_ws: WebSocket, app_port: u16, path: String, cookie: Option<String>, proto: Option<String>) {
    let url = format!("ws://127.0.0.1:{app_port}{path}");
    let Ok(mut req) = url.into_client_request() else {
        return;
    };
    if let Ok(v) = format!("http://localhost:{app_port}").parse() {
        req.headers_mut().insert("origin", v);
    }
    req.headers_mut().insert("sec-fetch-site", axum::http::HeaderValue::from_static("same-origin"));
    if let Some(c) = cookie
        && let Ok(v) = c.parse()
    {
        req.headers_mut().insert("cookie", v);
    }
    if let Some(p) = proto
        && let Ok(v) = p.parse()
    {
        req.headers_mut().insert("sec-websocket-protocol", v);
    }
    let Ok((upstream, _)) = tokio_tungstenite::connect_async(req).await else {
        return;
    };
    let (mut b_tx, mut b_rx) = browser_ws.split();
    let (mut u_tx, mut u_rx) = upstream.split();

    let to_upstream = async {
        while let Some(Ok(msg)) = b_rx.next().await {
            let out = match msg {
                AxumWsMsg::Text(t) => TungMsg::Text(t.to_string().into()),
                AxumWsMsg::Binary(b) => TungMsg::Binary(b),
                AxumWsMsg::Ping(p) => TungMsg::Ping(p),
                AxumWsMsg::Pong(p) => TungMsg::Pong(p),
                AxumWsMsg::Close(_) => {
                    let _ = u_tx.send(TungMsg::Close(None)).await;
                    break;
                }
            };
            if u_tx.send(out).await.is_err() {
                break;
            }
        }
    };
    let to_browser = async {
        while let Some(Ok(msg)) = u_rx.next().await {
            let out = match msg {
                TungMsg::Text(t) => AxumWsMsg::Text(t.to_string().into()),
                TungMsg::Binary(b) => AxumWsMsg::Binary(b),
                TungMsg::Ping(p) => AxumWsMsg::Ping(p),
                TungMsg::Pong(p) => AxumWsMsg::Pong(p),
                TungMsg::Close(_) => {
                    let _ = b_tx.send(AxumWsMsg::Close(None)).await;
                    break;
                }
                TungMsg::Frame(_) => continue,
            };
            if b_tx.send(out).await.is_err() {
                break;
            }
        }
    };
    tokio::select! {
        _ = to_upstream => {}
        _ = to_browser => {}
    }
}

#[cfg(test)]
mod port_tests {
    use super::*;

    /// A backend another process holds is skipped, not refused: the
    /// live hub's share held 127.0.0.1:8510 and a scratch hub's `wh share`
    /// failed "Address already in use" (2026-12-16).
    #[tokio::test]
    async fn a_backend_another_process_holds_is_skipped() {
        let (first, _, held) = bind_backend(&[]).await.unwrap();
        let (next, backend, _l) = bind_backend(&[]).await.unwrap();
        assert_ne!(next, first, "the held one is skipped");
        assert_eq!(backend, next + BACKEND_OFFSET);
        drop(held);
    }

    #[tokio::test]
    async fn proxy_relays_websockets_and_streams_http_only_for_owner() {
        use axum::routing::get;

        // Spin up a tiny upstream app with an SSE-like chunked endpoint and a WS echo endpoint
        // that asserts Host/Origin were rewritten to localhost.
        let upstream_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let app_port = upstream_listener.local_addr().unwrap().port();
        let expected_origin = format!("http://localhost:{app_port}");
        let expected_origin_ws = expected_origin.clone();

        let upstream_app = axum::Router::new()
            .route(
                "/stream",
                get(move |headers: HeaderMap| {
                    let expected_origin = expected_origin.clone();
                    async move {
                        assert_eq!(headers.get("origin").and_then(|v| v.to_str().ok()), Some(expected_origin.as_str()));
                        let chunks = futures_util::stream::iter([
                            Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"data: one\n\n")),
                            Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"data: two\n\n")),
                        ]);
                        (StatusCode::OK, [("content-type", "text/event-stream")], Body::from_stream(chunks))
                    }
                }),
            )
            .route(
                "/ws",
                get(move |ws: WebSocketUpgrade, headers: HeaderMap| {
                    let expected_origin = expected_origin_ws.clone();
                    async move {
                        assert_eq!(headers.get("origin").and_then(|v| v.to_str().ok()), Some(expected_origin.as_str()));
                        ws.on_upgrade(|mut sock| async move {
                            while let Some(Ok(msg)) = sock.next().await {
                                match msg {
                                    AxumWsMsg::Text(t) => {
                                        let _ = sock.send(AxumWsMsg::Text(format!("echo:{t}").into())).await;
                                    }
                                    AxumWsMsg::Binary(b) => {
                                        let mut out = vec![0x01];
                                        out.extend_from_slice(&b);
                                        let _ = sock.send(AxumWsMsg::Binary(out.into())).await;
                                    }
                                    AxumWsMsg::Close(_) => break,
                                    _ => {}
                                }
                            }
                        })
                    }
                }),
            );
        let upstream_task = tokio::spawn(async move {
            let _ = axum::serve(upstream_listener, upstream_app).await;
        });

        let db_path = std::env::temp_dir().join(format!("wh-preview-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db_path);
        let store = crate::store::Store::open(&db_path).unwrap();
        let keys = crate::record::Keyring::in_memory();
        let mut core = crate::hub::Core::new(store, keys, "you").unwrap();
        core.tailnet_owner = Some("jordan@example.com".to_string());
        let shared = Shared::new(core);

        let proxy_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let proxy_port = proxy_listener.local_addr().unwrap().port();
        let proxy_app = axum::Router::new().fallback(proxy).with_state((shared, app_port));
        let proxy_task = tokio::spawn(async move {
            let _ = axum::serve(proxy_listener, proxy_app).await;
        });

        let client = reqwest::Client::new();

        // 1. Non-owner is rejected with 403.
        let unauth = client.get(format!("http://127.0.0.1:{proxy_port}/stream")).header("tailscale-user-login", "intruder@example.com").send().await.unwrap();
        assert_eq!(unauth.status(), StatusCode::FORBIDDEN);

        // 2. Owner receives streamed HTTP/SSE response with rewritten Origin.
        let ok_resp = client
            .get(format!("http://127.0.0.1:{proxy_port}/stream"))
            .header("tailscale-user-login", "jordan@example.com")
            .header("origin", "https://mac.tail.ts.net:7510")
            .send()
            .await
            .unwrap();
        assert_eq!(ok_resp.status(), StatusCode::OK);
        assert_eq!(ok_resp.text().await.unwrap(), "data: one\n\ndata: two\n\n");

        // 3. Owner gets bidirectional text + binary WebSocket relay.
        let mut ws_req = format!("ws://127.0.0.1:{proxy_port}/ws").into_client_request().unwrap();
        ws_req.headers_mut().insert("tailscale-user-login", "jordan@example.com".parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(ws_req).await.unwrap();

        ws.send(TungMsg::Text("hello".into())).await.unwrap();
        let reply = ws.next().await.unwrap().unwrap();
        assert_eq!(reply, TungMsg::Text("echo:hello".into()));

        ws.send(TungMsg::Binary(vec![0x41, 0x42].into())).await.unwrap();
        let bin_reply = ws.next().await.unwrap().unwrap();
        assert_eq!(bin_reply, TungMsg::Binary(vec![0x01, 0x41, 0x42].into()));

        let _ = ws.close(None).await;
        proxy_task.abort();
        upstream_task.abort();
        let _ = std::fs::remove_file(&db_path);
    }
}
