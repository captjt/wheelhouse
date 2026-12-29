//! Web Push to your phone (from rex-inbox). The app, added to the Home
//! Screen and opened over the tailnet, subscribes with the hub's VAPID key;
//! the hub sends what needs you to the browser's push service, end-to-end
//! encrypted (RFC 8291), so the push service carries it without reading it.

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use serde_json::{Value, json};
use std::time::Duration;
use web_push_native::Auth;
use web_push_native::jwt_simple::algorithms::{ECDSAP256PublicKeyLike, ES256KeyPair};
use web_push_native::p256::PublicKey;
use web_push_native::vapid::VapidSignature;

use crate::hub::Shared;

const GRACE: Duration = Duration::from_secs(2);
/// How long a push service keeps a push for a phone that's off, and how
/// long its VAPID signature is good for.
const VALID: Duration = Duration::from_secs(3600);

/// For tests only: `WH_PUSH_SINK`, an absolute path, read from the
/// environment and never from settings. With it set, each push is written
/// there as a line of JSON and no push service is ever contacted; pushes
/// go on with `WH_NOTIFY=off` (Mac notifications stay off).
pub fn sink() -> Option<std::path::PathBuf> {
    std::env::var_os("WH_PUSH_SINK").map(std::path::PathBuf::from).filter(|p| p.is_absolute())
}

/// Whether this hub pushes now.
pub fn on() -> bool {
    crate::notify::enabled() || sink().is_some()
}

/// The hub's VAPID key pair, made on first use and kept in the state dir.
pub fn vapid() -> Result<ES256KeyPair> {
    let path = crate::paths::state_dir().join("vapid.key");
    if let Ok(text) = std::fs::read_to_string(&path) {
        let raw = B64.decode(text.trim()).context("reading vapid.key")?;
        return ES256KeyPair::from_bytes(&raw).map_err(|e| anyhow!("vapid.key: {e}"));
    }
    let kp = ES256KeyPair::generate();
    std::fs::create_dir_all(crate::paths::state_dir())?;
    // Private from the first byte, not chmodded after.
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?.write_all(B64.encode(kp.to_bytes()).as_bytes())?;
    Ok(kp)
}

pub fn public_key() -> Result<String> {
    Ok(B64.encode(vapid()?.public_key().public_key().to_bytes_uncompressed()))
}

pub fn subscribe(shared: &Shared, sub: &Value, agent: Option<&str>) -> Result<()> {
    let endpoint = sub["endpoint"].as_str().ok_or_else(|| anyhow!("subscription.endpoint is required"))?;
    let p256dh = sub["keys"]["p256dh"].as_str().ok_or_else(|| anyhow!("subscription.keys.p256dh is required"))?;
    let auth = sub["keys"]["auth"].as_str().ok_or_else(|| anyhow!("subscription.keys.auth is required"))?;
    if !endpoint.starts_with("https://") {
        bail!("push endpoints are https URLs");
    }
    // The keys a browser gives: a 16-byte secret and a 65-byte P-256 point.
    if B64.decode(auth).map(|b| b.len()).ok() != Some(16) {
        bail!("subscription.keys.auth isn't a 16-byte key");
    }
    if B64.decode(p256dh).map(|b| b.len()).ok() != Some(65) {
        bail!("subscription.keys.p256dh isn't a P-256 public key");
    }
    shared.lock().store.push_subscribe(endpoint, p256dh, auth, agent)
}

/// Whether `push::run` should schedule Web Push delivery for `ev`.
/// `rex-inbox` pushes this Mac's own local prompts and failures while running,
/// but cannot see a Fleet v2 remote worker's (`binding`).
pub(crate) fn accepts(ev: &Value, rex_inbox: bool) -> bool {
    let kind = ev["type"].as_str().unwrap_or_default();
    if kind != "needs" && kind != "review" && kind != "build" && kind != "turn" && !(kind == "message" && ev["to"] == "me") {
        return false;
    }
    if kind == "needs" && ev["binding"].is_null() && rex_inbox {
        return false;
    }
    true
}

/// Evaluate `notify::still_due` for `ev` and deliver a Web Push if still due.
pub(crate) async fn deliver_event(shared: &Shared, ev: &Value) -> bool {
    let Some(n) = crate::notify::still_due(shared, ev) else { return false };
    let body = if n.body.is_empty() { n.subtitle.clone() } else { format!("{}\n{}", n.subtitle, n.body) };
    let note = json!({ "title": n.title, "body": body, "tag": n.group, "url": format!("/{}", n.path.trim_start_matches('/')) });
    if let Err(e) = send_all(shared, &note).await {
        say!("push: {e:#}");
        return false;
    }
    true
}

/// Push what needs you to every subscribed device (paused live when
/// `WH_NOTIFY=off` or `notify.enabled` is false).
pub async fn run(shared: Shared) {
    let mut rx = shared.lock().events.subscribe();
    loop {
        let ev = match rx.recv().await {
            Ok(ev) => ev,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            Err(_) => return,
        };
        if !on() || !accepts(&ev, crate::notify::rex_inbox_running()) {
            continue;
        }
        let shared = shared.clone();
        tokio::spawn(async move {
            tokio::time::sleep(GRACE).await;
            let _ = deliver_event(&shared, &ev).await;
        });
    }
}

pub async fn send_all(shared: &Shared, note: &Value) -> Result<usize> {
    Ok(send_counted(shared, note).await?.sent)
}

/// What became of a push to this hub's phones: how many push services took
/// it, and how many may have (asked, with no answer). An error means none
/// was sent.
#[derive(Debug, Default, PartialEq)]
pub struct Sent {
    pub sent: usize,
    pub unsure: usize,
}

/// [`send_all`], telling a phone that may have it from one that hasn't.
pub async fn send_counted(shared: &Shared, note: &Value) -> Result<Sent> {
    let subs = shared.lock().store.push_subs()?;
    if subs.is_empty() {
        return Ok(Sent::default());
    }
    // For tests: written down, and no push service contacted at all.
    if let Some(path) = sink() {
        let line = json!({ "note": note, "subs": subs.len(), "at": crate::time::now_ms() });
        write_sink(&path, &line)?;
        return Ok(Sent { sent: subs.len(), unsure: 0 });
    }
    let body = serde_json::to_vec(note)?;
    let sends = subs
        .into_iter()
        .map(|(endpoint, p256dh, auth)| {
            // Sealed here for each phone (RFC 8291), or not at all.
            let sealed = (|| {
                let ua_public = PublicKey::from_sec1_bytes(&B64.decode(&p256dh)?)?;
                let raw = B64.decode(&auth)?;
                anyhow::ensure!(raw.len() == 16, "a subscription's auth key isn't 16 bytes");
                web_push_native::encrypt(body.clone(), &ua_public, &Auth::clone_from_slice(&raw)).map_err(|e| anyhow!("sealing a push: {e:?}"))
            })();
            (endpoint, sealed)
        })
        .collect();
    deliver(shared, sends).await
}

fn write_sink(path: &std::path::Path, line: &Value) -> Result<()> {
    use std::io::Write;
    std::fs::OpenOptions::new().create(true).append(true).open(path)?.write_all(format!("{line}\n").as_bytes())?;
    Ok(())
}

/// Each sealed push signed with this hub's VAPID key and sent to its push
/// service; what became of each kept on its subscription.
async fn deliver(shared: &Shared, sends: Vec<(String, Result<Vec<u8>>)>) -> Result<Sent> {
    // RFC 8292 wants a contact; the app's own address serves.
    let contact = {
        let core = shared.lock();
        core.tailnet_host.as_ref().map(|h| format!("https://{h}:{}", crate::tailnet::TAILNET_PORT)).unwrap_or_else(|| "https://localhost".into())
    };
    let kp = vapid()?;
    let client = crate::crypto::http_client_builder().timeout(Duration::from_secs(15)).build()?;
    let mut out = Sent::default();
    for (endpoint, sealed) in sends {
        // Made here, or not at all; then asked, answered or not.
        let request = sealed.and_then(|body| {
            let uri: axum::http::Uri = endpoint.parse()?;
            let vapid = VapidSignature::sign(&uri, VALID, contact.clone(), &kp)?;
            let request = axum::http::Request::post(uri)
                .header("TTL", VALID.as_secs())
                .header("Content-Encoding", "aes128gcm")
                .header("Content-Type", "application/octet-stream")
                .header("Content-Length", body.len())
                .header("Authorization", vapid.to_string())
                .body(body)?;
            let request: reqwest::Request = request.try_into()?;
            anyhow::Ok(request)
        });
        let outcome = match request {
            // Not connected: no push service has it. Anything later may have.
            Ok(r) => client.execute(r).await.map(|r| r.status()).map_err(|e| (!e.is_connect(), anyhow::Error::from(e))),
            Err(e) => Err((false, e)),
        };
        // Once a push may have gone, what's kept of it never fails the rest.
        let mut core = shared.lock();
        let kept = match outcome {
            Ok(s) if s.is_success() => {
                out.sent += 1;
                core.store.push_result(&endpoint, true)
            }
            // The device unsubscribed or the subscription expired.
            Ok(s) if s.as_u16() == 404 || s.as_u16() == 410 => {
                say!("push: dropping a subscription the push service no longer knows ({s})");
                core.store.push_unsubscribe(&endpoint)
            }
            Ok(s) => {
                say!("push: {s} from the push service");
                core.store.push_result(&endpoint, false)
            }
            Err((asked, e)) => {
                say!("push: {e:#}");
                out.unsure += usize::from(asked);
                core.store.push_result(&endpoint, false)
            }
        };
        if let Err(e) = kept {
            say!("push: {e:#}");
        }
    }
    Ok(out)
}
