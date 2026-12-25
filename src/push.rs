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

/// Where a push goes: this Mac's own subscriptions, through the phone's
/// origin, or nowhere (the Mac whose docket it is pushes it).
#[derive(Debug, PartialEq)]
pub enum Route {
    Here,
    Through(String),
    /// Sealed here for the phone, and passed on by the origin unread
    /// (`fleet::relay`): this Mac's own dockets it doesn't serve the origin.
    Sealed(String),
    Not,
}

/// Where a push about `docket` goes (`fleet.phone_origin`). Unset: here,
/// as before. Set: a docket of another Mac's is that Mac's to push (it
/// sends it through the origin), so not here; one of this Mac's goes
/// through the origin when it's served there, and here otherwise.
pub fn route(core: &crate::hub::Core, docket: Option<&str>) -> Route {
    let Some(origin) = core.link.phone_origin.clone() else { return Route::Here };
    // The origin relays sealed pushes (fleet phase 8): the phone has only
    // its app, so nothing of this Mac's goes to this Mac's own phones.
    let relays = core.fleet.node() != Some(origin.as_str()) && crate::fleet::web::origin_relays(core, &origin);
    let Some(d) = docket else { return if relays { Route::Sealed(origin) } else { Route::Here } };
    if let Some(holder) = core.pen_away(d) {
        // Written on another Mac (its own, or one whose pen it holds): it
        // pushes it itself, through the same origin, only once it says so.
        // Until then (unset there, or not heard), pushed here as before, so
        // setting one Mac first loses nothing.
        let theirs = crate::fleet::link::peer_phone_origin(core, &holder);
        return if theirs.as_deref() == Some(origin.as_str()) { Route::Not } else { Route::Here };
    }
    if core.fleet.node() == Some(origin.as_str()) {
        return Route::Here;
    }
    let served = crate::fleet::answer::AgentsServed::now(core).is_ok_and(|s| s.has(core, d));
    match (served, relays) {
        (true, _) => Route::Through(origin),
        (false, true) => Route::Sealed(origin),
        (false, false) => Route::Here,
    }
}

/// Where this Mac's pushes go, for Settings: `None` when it pushes its own.
pub fn route_words(core: &crate::hub::Core, subs: usize) -> Option<String> {
    let origin = core.link.phone_origin.as_deref()?;
    if core.fleet.node() == Some(origin) {
        return Some("This Mac is the phone's origin: it pushes for every Mac in the fleet (fleet.phone_origin).".into());
    }
    let n = if subs == 1 { "1 phone".to_string() } else { format!("{subs} phones") };
    if crate::fleet::web::origin_relays(core, origin) {
        let name = crate::fleet::link::peer_name(core, origin);
        // Kept, never removed for you: Unsubscribe them below (docs/fleet.md).
        let unused = if subs == 0 {
            String::new()
        } else {
            format!(" The {n} subscribed here {} unused: unsubscribe {} below.", if subs == 1 { "is" } else { "are" }, if subs == 1 { "it" } else { "them" })
        };
        return Some(format!(
            "Every push goes through {name}'s app: as it is for dockets this Mac serves it, sealed for your phone for the rest. When {name} is asleep, nothing is pushed.{unused}"
        ));
    }
    Some(format!("Pushes go through {origin}. When it's asleep, or for dockets this Mac doesn't serve it, they come from this Mac ({n} subscribed here)."))
}

/// A push sent through the phone's origin; here instead when it's asleep
/// or refuses, never when it may have taken it (a push twice is worse
/// than one missed). Each is counted, with what became of it.
pub async fn through(shared: &Shared, origin: &str, docket: &str, kind: &str, title: &str, body: &str, note: &Value) {
    let ask = json!({ "docket": docket, "kind": kind, "title": title, "body": body });
    let r = crate::fleet::follow::call(shared, origin, "POST", "/fleet/v1/push", Some(&ask)).await;
    let outcome = outcome(&r);
    let relays = {
        let core = shared.lock();
        let _ = crate::fleet::store::count_write(core.store.conn(), docket, origin, kind, "push", outcome);
        crate::fleet::web::origin_relays(&core, origin)
    };
    // The origin relays: the phone has only its app, so never from here.
    if relays {
        // Refused (too many just now, not ready for this Mac yet, its copy of
        // the docket not in yet): sealed instead, held for the window as any
        // sealed push, never dropped. Asleep or unsure: as any push then.
        if outcome == "refused" && r.is_err() {
            say!("push: {origin} refused it as it is: sealed instead");
            crate::fleet::relay::send(shared, origin, Some(docket), kind, note).await;
        } else if outcome != "sent" {
            say!("push: not through {origin} ({outcome}): the phone has only its app, so not from this Mac");
        }
        return;
    }
    if matches!(outcome, "asleep" | "refused") {
        match &r {
            Err(e) => say!("push: not through {origin} ({e:#}): from this Mac"),
            Ok(_) => say!("push: no phone on {origin} took it: from this Mac"),
        }
        match send_all(shared, note).await {
            Ok(n) if n > 0 => {
                let _ = crate::fleet::store::count_write(shared.lock().store.conn(), docket, origin, kind, "push", "here");
            }
            Ok(_) => {}
            Err(e) => say!("push: {e:#}"),
        }
    }
}

/// What became of a push sent through the origin. Taken by no phone there,
/// for sure (`refused`, `asleep`): this Mac pushes it from its own. One
/// that may have reached a phone (`unknown`) is never pushed again.
pub fn outcome(r: &Result<Value>) -> &'static str {
    let n = |v: &Value, k: &str| v[k].as_u64().unwrap_or(0);
    match r {
        Ok(v) if n(v, "sent") > 0 => "sent",
        Ok(v) if n(v, "unsure") > 0 || !v["sent"].is_u64() => "unknown",
        Ok(_) => "refused",
        Err(e) if e.downcast_ref::<crate::fleet::follow::Asleep>().is_some() => "asleep",
        Err(e) if e.downcast_ref::<crate::fleet::follow::NoAnswer>().is_some() => "unknown",
        Err(_) => "refused",
    }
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
/// but cannot see another Mac's (`node`) or a Fleet v2 remote worker's (`binding`).
pub(crate) fn accepts(ev: &Value, rex_inbox: bool) -> bool {
    let kind = ev["type"].as_str().unwrap_or_default();
    if kind != "needs" && kind != "review" && kind != "build" && kind != "turn" && !(kind == "message" && ev["to"] == "me") {
        return false;
    }
    if kind == "needs" && ev["node"].is_null() && ev["binding"].is_null() && rex_inbox {
        return false;
    }
    true
}

/// Evaluate `notify::still_due` for `ev` and deliver a Web Push if still due.
pub(crate) async fn deliver_event(shared: &Shared, ev: &Value) -> bool {
    let Some(n) = crate::notify::still_due(shared, ev) else { return false };
    let body = if n.body.is_empty() { n.subtitle.clone() } else { format!("{}\n{}", n.subtitle, n.body) };
    let note = json!({ "title": n.title, "body": body, "tag": n.group, "url": format!("/{}", n.path.trim_start_matches('/')) });
    let to = route(&shared.lock(), n.docket.as_deref());
    match (to, n.docket.as_deref()) {
        (Route::Not, _) => false,
        (Route::Through(origin), Some(d)) => {
            through(shared, &origin, d, n.kind, &n.title, &body, &note).await;
            true
        }
        (Route::Sealed(origin), d) => {
            crate::fleet::relay::send(shared, &origin, d, n.kind, &note).await;
            true
        }
        _ => {
            if let Err(e) = send_all(shared, &note).await {
                say!("push: {e:#}");
                return false;
            }
            true
        }
    }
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

/// Pushes another Mac sealed for this hub's phones (`fleet::relay`),
/// signed and sent on unread: `(endpoint, phone id, sealed bytes)`. A test
/// sink gets the sealed bytes only, never anything readable.
pub async fn send_sealed(shared: &Shared, sends: Vec<(String, String, Vec<u8>)>) -> Result<Sent> {
    if sends.is_empty() {
        return Ok(Sent::default());
    }
    if let Some(path) = sink() {
        let sealed: Vec<Value> = sends.iter().map(|(_, id, b)| json!({ "phone": id, "body": B64.encode(b) })).collect();
        let line = json!({ "sealed": sealed, "subs": sends.len(), "at": crate::time::now_ms() });
        write_sink(&path, &line)?;
        return Ok(Sent { sent: sends.len(), unsure: 0 });
    }
    deliver(shared, sends.into_iter().map(|(e, _, b)| (e, Ok(b))).collect()).await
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
    let client = reqwest::Client::builder().timeout(Duration::from_secs(15)).build()?;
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
