//! The sealed push relay (fleet phase 8, docs/fleet.md "One app on the
//! phone").
//!
//! The phone subscribes once, on the phone's origin (the Studio), with that
//! hub's VAPID key, which never leaves it. Another Mac (the MacBook Pro)
//! asks the origin for each phone's public keys (`GET /fleet/v1/phones`:
//! an id, `p256dh` and `auth`, never the push service's address), seals
//! each of its pushes for each phone itself (RFC 8291, aes128gcm), and
//! hands the sealed bytes to the origin (`POST /fleet/v1/push/sealed`),
//! which signs them (VAPID) and sends them on. The origin can't read them:
//! a push about a docket the MacBook Pro doesn't serve it leaves no title,
//! word or docket id on the Studio, in its store or its log.
//!
//! Bounds, both sides: at most 16 phones, each push at most 4096 bytes (a
//! push service's limit) with a well-formed aes128gcm header, a request at
//! most 96 KB, 5 pushes per peer in 30 seconds. The sender keeps to the
//! same window: what's over it, or what the origin refuses as too many, is
//! held and goes as one push ("MacBook Pro: 3 asks waiting") once the
//! window opens, never dropped. A phone the origin no longer knows comes
//! back `stale`: the sender asks for the phones again once and sends to the
//! ones it hadn't, never more.

use anyhow::{Context, Result, anyhow, bail, ensure};
use axum::http::StatusCode;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use serde_json::{Value, json};
use sha2::Digest;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{Duration, Instant};
use web_push_native::Auth;
use web_push_native::p256::PublicKey;

use super::link;
use crate::hub::{Core, Shared};
use crate::record::hex;

/// The most phones one sealed push goes to.
pub const MAX_PHONES: usize = 16;
/// A sealed push at most: what a push service takes (RFC 8030 §7.2).
pub const MAX_SEALED: usize = 4096;
/// aes128gcm's header for a push (RFC 8291 §4): salt (16), record size
/// (4), key id length (1), the sender's P-256 key, uncompressed (65).
const HEADER: usize = 16 + 4 + 1 + 65;
/// The least a sealed push can be: its header, a padding delimiter, the tag.
const MIN_SEALED: usize = HEADER + 1 + 16;
/// A sealed push request at most.
pub const MAX_REQUEST: usize = 96 << 10;
/// Pushes a peer sends through the origin in [`WINDOW`].
pub const PER_WINDOW: usize = 5;
/// 30 seconds; a second in tests, so what's held is seen to go.
const WINDOW: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 30 });
/// How long the phones' keys are kept before they're asked for again.
const PHONES_FOR: Duration = Duration::from_secs(600);
/// What a note may be, as JSON, to seal into one push.
const MAX_NOTE: usize = MAX_SEALED - MIN_SEALED;
/// The most of an answer from the origin read.
const MAX_ANSWER: usize = 64 << 10;

/// A phone as the origin hands it out: its keys, under an id. Never its
/// push service's address, which only the origin uses.
#[derive(Clone, Debug)]
pub struct Phone {
    pub id: String,
    key: PublicKey,
    auth: Auth,
}

/// What a hub keeps of the relay while it runs.
#[derive(Default)]
pub struct Relay {
    /// The origin's phones, as it last said: for which origin, and when.
    phones: Option<(String, Instant, Vec<Phone>)>,
    /// When this hub sent its last pushes through the origin.
    sent: VecDeque<Instant>,
    /// Pushes held for the window, to go as one.
    held: u64,
    /// Whether each held was an ask (it says "asks"; otherwise "notifications").
    held_all_asks: bool,
    /// Windows a held push waited on an origin not ready for it (409): a few, then it's dropped, said and counted.
    not_yet: u8,
    /// Whether a task waits to send what's held.
    flushing: bool,
    /// On the origin: when each peer last sent a sealed push.
    by: BTreeMap<String, VecDeque<Instant>>,
}

// ---- the origin ----

/// A phone's id: the first half of its push address's SHA-256, so the
/// address itself never leaves the origin.
pub fn phone_id(endpoint: &str) -> String {
    hex::encode(&sha2::Sha256::digest(endpoint.as_bytes())[..16])
}

/// Whether `from` may push through this hub: it's the phone's origin, and
/// `from` said it pushes through it (until then, this hub pushes `from`'s
/// asks itself, as before).
fn through_me(core: &Core, from: &str) -> std::result::Result<(), (StatusCode, String)> {
    let me = core.fleet.node().unwrap_or("this Mac").to_string();
    if core.link.phone_origin.as_deref() != Some(me.as_str()) {
        return Err((StatusCode::CONFLICT, format!("{me} isn't the phone's origin (fleet.phone_origin)")));
    }
    if link::peer_phone_origin(core, from).as_deref() != Some(me.as_str()) {
        return Err((StatusCode::CONFLICT, format!("{me} hasn't heard that {from} pushes through it yet")));
    }
    Ok(())
}

/// The phones subscribed here, for a peer that pushes through this hub:
/// each one's id and public keys, at most [`MAX_PHONES`].
pub fn phones(core: &Core, from: &str) -> std::result::Result<Value, (StatusCode, String)> {
    through_me(core, from)?;
    let subs = core.store.push_subs().map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    let phones: Vec<Value> = subs.iter().take(MAX_PHONES).map(|(endpoint, p256dh, auth)| json!({ "id": phone_id(endpoint), "p256dh": p256dh, "auth": auth })).collect();
    Ok(json!({ "phones": phones }))
}

/// Whether `b` is shaped as one aes128gcm push (RFC 8188 §2.1, RFC 8291
/// §4): in bounds, its key id an uncompressed P-256 point, one record.
/// What's inside is never read here.
pub fn sealed_ok(b: &[u8]) -> bool {
    if b.len() < MIN_SEALED || b.len() > MAX_SEALED {
        return false;
    }
    let rs = u32::from_be_bytes([b[16], b[17], b[18], b[19]]) as usize;
    b[20] == 65 && b[21] == 0x04 && rs >= 18 && b.len() - HEADER <= rs
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SealedReq {
    phones: Vec<SealedOne>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SealedOne {
    id: String,
    body: String,
}

/// A peer's sealed push, taken: checked for its shape and bounds, then
/// signed and sent on to each phone it names, never opened. Phones it
/// names that aren't subscribed here (any more) come back as `stale`.
pub async fn take(shared: &Shared, from: &str, body: &[u8]) -> std::result::Result<Value, (StatusCode, String)> {
    let bad = |m: &str| (StatusCode::BAD_REQUEST, m.to_string());
    if body.len() > MAX_REQUEST {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, format!("a sealed push of at most {} KB", MAX_REQUEST >> 10)));
    }
    let req: SealedReq = serde_json::from_slice(body).map_err(|_| bad("a sealed push this hub doesn't read"))?;
    if req.phones.is_empty() || req.phones.len() > MAX_PHONES {
        return Err(bad("a sealed push names 1 to 16 phones"));
    }
    let mut seen = BTreeSet::new();
    let mut sealed = Vec::new();
    for p in &req.phones {
        if p.id.len() != 32 || !p.id.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) || !seen.insert(p.id.as_str()) {
            return Err(bad("a phone's id is 32 hex digits, each once"));
        }
        // Its length checked before it's decoded: 4096 bytes is 5462 in base64.
        let b = (p.body.len() <= MAX_SEALED.div_ceil(3) * 4)
            .then(|| B64.decode(&p.body).ok())
            .flatten()
            .filter(|b| sealed_ok(b))
            .ok_or_else(|| bad("a sealed push is one aes128gcm record of at most 4096 bytes"))?;
        sealed.push((p.id.clone(), b));
    }
    let (send, stale) = {
        let mut core = shared.lock();
        through_me(&core, from)?;
        if !crate::push::on() {
            let me = core.fleet.node().unwrap_or("this Mac").to_string();
            return Err((StatusCode::SERVICE_UNAVAILABLE, format!("notifications are off on {me}")));
        }
        let q = core.link.relay.by.entry(from.to_string()).or_default();
        while q.front().is_some_and(|t| t.elapsed() > WINDOW) {
            q.pop_front();
        }
        if q.len() >= PER_WINDOW {
            return Err((StatusCode::TOO_MANY_REQUESTS, format!("{from} sent {PER_WINDOW} pushes in 30 s already")));
        }
        q.push_back(Instant::now());
        let subs: BTreeMap<String, String> =
            core.store.push_subs().map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?.into_iter().map(|(e, _, _)| (phone_id(&e), e)).collect();
        let mut send = Vec::new();
        let mut stale = Vec::new();
        for (id, b) in sealed {
            match subs.get(&id) {
                Some(endpoint) => send.push((endpoint.clone(), id, b)),
                None => stale.push(id),
            }
        }
        (send, stale)
    };
    say!("push: {} sealed from {from}, for {} phone(s)", if send.is_empty() { "nothing to send" } else { "passing on a push" }, send.len());
    let s = crate::push::send_sealed(shared, send).await.map_err(|e| (StatusCode::BAD_GATEWAY, format!("{e:#}")))?;
    Ok(json!({ "sent": s.sent, "unsure": s.unsure, "stale": stale }))
}

// ---- the sender ----

/// This Mac's name on a push, as the phone shows it.
fn own_name(core: &Core) -> String {
    core.link.computer_name.as_deref().map(link::clean_name).filter(|n| !n.is_empty()).unwrap_or_else(|| core.fleet.node().unwrap_or("Another Mac").to_string())
}

/// A note cut to fit one sealed push: its words shortened, never its
/// shape. Title and body are cut by characters, then the body by bytes.
pub fn fit(note: &Value) -> Vec<u8> {
    let s = |k: &str| note[k].as_str().unwrap_or_default().to_string();
    let cut = |t: &str, n: usize| if t.chars().count() <= n { t.to_string() } else { format!("{}…", t.chars().take(n).collect::<String>()) };
    let (title, tag) = (cut(&s("title"), 120), cut(&s("tag"), 120));
    // Where it opens: a path in the app, never another site.
    let url = Some(s("url")).filter(|u| u.starts_with('/') && !u.starts_with("//") && !u.contains('\\') && u.len() <= 200).unwrap_or_else(|| "/".into());
    let mut body = cut(&s("body"), 1000);
    loop {
        let v = serde_json::to_vec(&json!({ "title": title, "body": body, "tag": tag, "url": url })).unwrap_or_default();
        if v.len() <= MAX_NOTE || body.is_empty() {
            return v;
        }
        let keep = body.chars().count().saturating_sub(body.chars().count() / 4 + 1);
        body = body.chars().take(keep).collect();
    }
}

/// Sealed for each phone: the request the origin takes.
fn seal(phones: &[Phone], note: &[u8]) -> Result<Value> {
    let mut out = Vec::new();
    for p in phones {
        let b = web_push_native::encrypt(note.to_vec(), &p.key, &p.auth).map_err(|e| anyhow!("sealing a push: {e:?}"))?;
        ensure!(sealed_ok(&b), "a sealed push came out of shape ({} bytes)", b.len());
        out.push(json!({ "id": p.id, "body": B64.encode(b) }));
    }
    Ok(json!({ "phones": out }))
}

/// What the origin said, or why it didn't.
enum Said {
    Took(Value),
    TooMany,
    /// The origin isn't ready for it yet (409): it hasn't heard this Mac pushes through it.
    NotYet(String),
    Failed(anyhow::Error),
}

/// Held pushes wait at most this many windows on an origin that isn't ready (`Said::NotYet`).
const NOT_YET_TRIES: u8 = 3;

/// A signed call to the origin, with its status kept (a 429 is held for).
async fn call(shared: &Shared, origin: &str, method: &str, path: &str, body: Option<&Value>) -> Said {
    let req = match super::follow::request(shared, origin, method, path, body) {
        Ok(r) => r,
        Err(e) => return Said::Failed(e),
    };
    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) if e.is_connect() => return Said::Failed(anyhow::Error::new(super::follow::Asleep(origin.to_string()))),
        Err(e) => return Said::Failed(anyhow::Error::new(super::follow::NoAnswer(format!("{origin} took the push but didn't answer ({e})")))),
    };
    super::presence::heard(&mut shared.lock(), origin);
    let status = resp.status();
    let got = match super::follow::read_capped(resp, MAX_ANSWER).await {
        Ok(b) => b,
        Err(e) => return Said::Failed(anyhow::Error::new(super::follow::NoAnswer(format!("{origin}'s answer: {e:#}")))),
    };
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Said::TooMany;
    }
    let v: Value = serde_json::from_slice(&got).unwrap_or_default();
    if status == reqwest::StatusCode::CONFLICT {
        return Said::NotYet(said(&v, "not ready"));
    }
    if !status.is_success() {
        let msg = said(&v, status.as_str());
        return Said::Failed(anyhow!("{origin} refused the push: {msg}"));
    }
    Said::Took(v)
}

/// The origin's phones: as kept, or asked for again (`fresh`, or kept too
/// long, or for another origin). Each one's keys checked as they come.
async fn phones_of(shared: &Shared, origin: &str, fresh: bool) -> Result<Vec<Phone>> {
    if !fresh
        && let Some((o, at, ps)) = &shared.lock().link.relay.phones
        && o == origin
        && at.elapsed() < PHONES_FOR
    {
        return Ok(ps.clone());
    }
    let v = match call(shared, origin, "GET", "/fleet/v1/phones", None).await {
        Said::Took(v) => v,
        Said::TooMany => bail!("{origin} said too many"),
        Said::NotYet(m) => return Err(anyhow::Error::new(NotYetErr(m))),
        Said::Failed(e) => return Err(e),
    };
    let mut out = Vec::new();
    for p in v["phones"].as_array().context("the phones aren't a list")?.iter().take(MAX_PHONES) {
        let (Some(id), Some(k), Some(a)) = (p["id"].as_str(), p["p256dh"].as_str(), p["auth"].as_str()) else { continue };
        let ok_id = id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase());
        let key = B64.decode(k).ok().filter(|b| b.len() == 65).and_then(|b| PublicKey::from_sec1_bytes(&b).ok());
        let auth = B64.decode(a).ok().filter(|b| b.len() == 16).map(|b| Auth::clone_from_slice(&b));
        if let (true, Some(key), Some(auth)) = (ok_id, key, auth) {
            out.push(Phone { id: id.to_string(), key, auth });
        }
    }
    shared.lock().link.relay.phones = Some((origin.to_string(), Instant::now(), out.clone()));
    Ok(out)
}

/// One push sealed and handed to the origin, for every phone it has. A
/// phone it says is stale: the phones asked for once more, and the push
/// sent to those it hadn't gone to. The counts the origin gave.
async fn deliver(shared: &Shared, origin: &str, note: &[u8]) -> Said {
    let phones = match phones_of(shared, origin, false).await {
        Ok(p) => p,
        Err(e) => return e.downcast::<NotYetErr>().map_or_else(Said::Failed, |n| Said::NotYet(n.0)),
    };
    if phones.is_empty() {
        return Said::Took(json!({ "sent": 0, "unsure": 0 }));
    }
    let body = match seal(&phones, note) {
        Ok(b) => b,
        Err(e) => return Said::Failed(e),
    };
    let first = match call(shared, origin, "POST", "/fleet/v1/push/sealed", Some(&body)).await {
        Said::Took(v) => v,
        other => return other,
    };
    let stale: BTreeSet<String> = first["stale"].as_array().into_iter().flatten().filter_map(|s| s.as_str().map(str::to_string)).collect();
    if stale.is_empty() {
        return Said::Took(first);
    }
    // Once: the phones again, and only those this push hasn't reached.
    let went: BTreeSet<String> = phones.iter().map(|p| p.id.clone()).filter(|id| !stale.contains(id)).collect();
    let again: Vec<Phone> = match phones_of(shared, origin, true).await {
        Ok(ps) => ps.into_iter().filter(|p| !went.contains(&p.id) && !stale.contains(&p.id)).collect(),
        Err(_) => Vec::new(),
    };
    if again.is_empty() {
        return Said::Took(first);
    }
    let n = |v: &Value, k: &str| v[k].as_u64().unwrap_or(0);
    // A second push through the origin: counted in this Mac's window too.
    shared.lock().link.relay.sent.push_back(Instant::now());
    match seal(&again, note) {
        Ok(body) => match call(shared, origin, "POST", "/fleet/v1/push/sealed", Some(&body)).await {
            Said::Took(v) => Said::Took(json!({ "sent": n(&first, "sent") + n(&v, "sent"), "unsure": n(&first, "unsure") + n(&v, "unsure") })),
            // The new phone not reached: held, so it hears of it in the next one.
            Said::TooMany => Said::TooMany,
            Said::NotYet(m) => Said::NotYet(m),
            Said::Failed(_) => Said::Took(first),
        },
        Err(_) => Said::Took(first),
    }
}

/// A push of this Mac's, sealed for the phone and sent through the origin.
/// Over the window, or refused as too many, it's held, and what's held
/// goes as one push when the window opens. Never pushed from this Mac's
/// own subscriptions: with the origin asleep, the phone isn't pushed.
pub async fn send(shared: &Shared, origin: &str, docket: Option<&str>, kind: &str, note: &Value) {
    let note = {
        let mut core = shared.lock();
        if !window_open(&mut core.link.relay) {
            hold(shared, &mut core, origin, docket, kind, "held");
            return;
        }
        let name = own_name(&core);
        let mut n = note.clone();
        n["title"] = json!(format!("{name}: {}", note["title"].as_str().unwrap_or_default()));
        fit(&n)
    };
    let said = deliver(shared, origin, &note).await;
    let mut core = shared.lock();
    let outcome = match &said {
        Said::TooMany => {
            hold(shared, &mut core, origin, docket, kind, "held");
            return;
        }
        // Set on this Mac first, or the origin restarted and hasn't heard it yet: held, not dropped.
        Said::NotYet(m) => {
            say!("push: {origin} isn't ready for it yet ({m}): held");
            hold(shared, &mut core, origin, docket, kind, "not yet");
            return;
        }
        Said::Took(v) => crate::push::outcome(&Ok(v.clone())),
        Said::Failed(e) => {
            say!("push: not through {origin}: {e:#}");
            failed(e)
        }
    };
    let _ = super::store::count_write(core.store.conn(), docket.unwrap_or(""), origin, kind, "sealed", outcome);
}

/// What became of a push the origin didn't take: asleep (nothing went),
/// unknown (it may have), or refused.
fn failed(e: &anyhow::Error) -> &'static str {
    if e.downcast_ref::<super::follow::Asleep>().is_some() {
        "asleep"
    } else if e.downcast_ref::<super::follow::NoAnswer>().is_some() {
        "unknown"
    } else {
        "refused"
    }
}

/// Whether a push may go now: nothing held, and fewer than [`PER_WINDOW`]
/// in the last [`WINDOW`]. Taken from the window when it may.
fn window_open(r: &mut Relay) -> bool {
    while r.sent.front().is_some_and(|t| t.elapsed() > WINDOW) {
        r.sent.pop_front();
    }
    if r.held > 0 || r.sent.len() >= PER_WINDOW {
        return false;
    }
    r.sent.push_back(Instant::now());
    true
}

/// One more push held, and a task to send what's held once the window
/// opens, if none waits already.
fn hold(shared: &Shared, core: &mut Core, origin: &str, docket: Option<&str>, kind: &str, why: &str) {
    let r = &mut core.link.relay;
    r.held_all_asks = (r.held == 0 || r.held_all_asks) && kind == "needs";
    r.held = r.held.saturating_add(1);
    let _ = super::store::count_write(core.store.conn(), docket.unwrap_or(""), origin, kind, "sealed", if why == "held" { "held" } else { "not yet" });
    if core.link.relay.flushing {
        return;
    }
    core.link.relay.flushing = true;
    let (shared, origin) = (shared.clone(), origin.to_string());
    tokio::spawn(async move { flush(shared, origin).await });
}

/// The one push for what was held: "MacBook Pro: 3 asks waiting".
fn held_note(name: &str, n: u64, asks: bool, node: &str) -> Value {
    let (s, them) = if n == 1 { ("", "it") } else { ("s", "them") };
    let (what, body) = if asks { ("ask", format!("Open the Inbox to answer {them}.")) } else { ("notification", "Open the Inbox to see what's new.".to_string()) };
    json!({ "title": format!("{name}: {n} {what}{s} waiting"), "body": body, "tag": format!("held:{node}"), "url": "/#/inbox" })
}

/// What the origin said went wrong, as it may be shown and logged: one
/// line, no control characters, at most 200 characters.
fn said(v: &Value, or: &str) -> String {
    v["error"].as_str().unwrap_or(or).chars().filter(|c| !c.is_control()).take(200).collect()
}

/// An origin's 409, carried through `phones_of`.
#[derive(Debug)]
struct NotYetErr(String);

impl std::fmt::Display for NotYetErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "not ready: {}", self.0)
    }
}

impl std::error::Error for NotYetErr {}

/// What's held, as one push, once the window opens: "MacBook Pro: 3 asks
/// waiting". Refused as too many again, it waits another window.
async fn flush(shared: Shared, origin: String) {
    loop {
        let wait = {
            let core = shared.lock();
            core.link.relay.sent.front().map(|t| WINDOW.saturating_sub(t.elapsed())).unwrap_or_default()
        };
        tokio::time::sleep(wait + Duration::from_millis(50)).await;
        let note = {
            let mut core = shared.lock();
            let r = &mut core.link.relay;
            while r.sent.front().is_some_and(|t| t.elapsed() > WINDOW) {
                r.sent.pop_front();
            }
            if r.sent.len() >= PER_WINDOW {
                continue;
            }
            let n = std::mem::take(&mut r.held);
            let asks = std::mem::take(&mut r.held_all_asks);
            if n == 0 {
                r.flushing = false;
                return;
            }
            r.sent.push_back(Instant::now());
            let name = own_name(&core);
            (n, asks, fit(&held_note(&name, n, asks, core.fleet.node().unwrap_or_default())))
        };
        let said = deliver(&shared, &origin, &note.2).await;
        let mut core = shared.lock();
        let r = &mut core.link.relay;
        let again = |r: &mut Relay| {
            r.held_all_asks = (r.held == 0 || r.held_all_asks) && note.1;
            r.held = r.held.saturating_add(note.0);
        };
        match said {
            Said::TooMany => again(r),
            Said::NotYet(m) if r.not_yet < NOT_YET_TRIES => {
                r.not_yet += 1;
                again(r);
                say!("push: {origin} isn't ready for what's held yet ({m}): another window");
            }
            Said::NotYet(m) => {
                r.not_yet = 0;
                say!("push: {origin} wasn't ready for {} held in {NOT_YET_TRIES} windows ({m}): not sent", note.0);
                let _ = super::store::count_write(core.store.conn(), "", &origin, "held", "sealed", "refused");
            }
            Said::Took(v) => {
                r.not_yet = 0;
                let _ = super::store::count_write(core.store.conn(), "", &origin, "held", "sealed", crate::push::outcome(&Ok(v)));
            }
            // Asleep or refused: as any push then, not sent (the phone has only the origin's app), said and counted.
            Said::Failed(e) => {
                core.link.relay.not_yet = 0;
                say!("push: what was held didn't go through {origin}: {e:#}");
                let _ = super::store::count_write(core.store.conn(), "", &origin, "held", "sealed", failed(&e));
            }
        }
        if core.link.relay.held == 0 {
            core.link.relay.flushing = false;
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::web::RELAY;
    use crate::hub::Shared;
    use web_push_native::p256::SecretKey;

    fn phone() -> (SecretKey, Auth, Phone) {
        let secret = SecretKey::random(&mut web_push_native::p256::elliptic_curve::rand_core::OsRng);
        let auth = Auth::clone_from_slice(&[7u8; 16]);
        let p = Phone { id: phone_id("https://push.example/1"), key: secret.public_key(), auth };
        (secret, auth, p)
    }

    /// Sealed here, only the phone opens it: the origin's checks pass on
    /// the bytes without reading them.
    #[test]
    fn a_sealed_push_opens_only_with_the_phones_key() {
        let (secret, auth, p) = phone();
        let note = fit(&json!({ "title": "mbp: Deploy the side project?", "body": "Claude Code asks", "tag": "mbp:D-9", "url": "/#/d/D-9" }));
        let body = seal(std::slice::from_ref(&p), &note).unwrap();
        let b = B64.decode(body["phones"][0]["body"].as_str().unwrap()).unwrap();
        assert!(sealed_ok(&b));
        assert!(!b.windows(6).any(|w| w == b"Deploy"), "no words in the clear");
        assert_eq!(web_push_native::decrypt(b.clone(), &secret, &auth).unwrap(), note);
        let other = SecretKey::random(&mut web_push_native::p256::elliptic_curve::rand_core::OsRng);
        assert!(web_push_native::decrypt(b, &other, &auth).is_err(), "another key opens nothing");
    }

    #[test]
    fn a_sealed_push_out_of_shape_is_refused() {
        let (_, _, p) = phone();
        let good = B64.decode(seal(&[p], b"{}").unwrap()["phones"][0]["body"].as_str().unwrap()).unwrap();
        assert!(sealed_ok(&good));
        let with = |f: &dyn Fn(&mut Vec<u8>)| {
            let mut b = good.clone();
            f(&mut b);
            sealed_ok(&b)
        };
        assert!(!with(&|b| b.truncate(MIN_SEALED - 1)), "too short");
        assert!(!with(&|b| b.resize(MAX_SEALED + 1, 0)), "too long");
        assert!(!with(&|b| b[20] = 64), "a key id that isn't a P-256 point");
        assert!(!with(&|b| b[21] = 0x02), "a compressed key");
        assert!(!with(&|b| b[16..20].copy_from_slice(&17u32.to_be_bytes())), "a record size too small");
        assert!(!with(&|b| b[16..20].copy_from_slice(&18u32.to_be_bytes())), "more than one record");
        assert!(!sealed_ok(&[]));
    }

    #[test]
    fn a_note_fits_one_push_and_opens_only_in_the_app() {
        let long = "長".repeat(5000);
        let n = fit(&json!({ "title": long, "body": long, "tag": "t", "url": "/#/d/D-1" }));
        assert!(n.len() <= MAX_NOTE, "{}", n.len());
        let v: Value = serde_json::from_slice(&n).unwrap();
        assert!(v["title"].as_str().unwrap().chars().count() <= 121);
        for (url, want) in [("/#/d/D-1", "/#/d/D-1"), ("https://evil.example", "/"), ("//evil.example", "/"), ("/\\evil", "/"), ("", "/")] {
            let v: Value = serde_json::from_slice(&fit(&json!({ "title": "t", "url": url }))).unwrap();
            assert_eq!(v["url"], want, "{url}");
        }
    }

    #[test]
    fn the_window_lets_five_through_then_holds() {
        let mut r = Relay::default();
        for _ in 0..PER_WINDOW {
            assert!(window_open(&mut r));
        }
        assert!(!window_open(&mut r), "the sixth in 30 s waits");
        let mut r = Relay { held: 1, ..Default::default() };
        assert!(!window_open(&mut r), "nothing overtakes what's held");
        let old = Instant::now().checked_sub(WINDOW + Duration::from_secs(1)).unwrap();
        let mut r = Relay { sent: std::iter::repeat_n(old, PER_WINDOW).collect(), ..Default::default() };
        assert!(window_open(&mut r), "the window moved on");
        assert_eq!(r.sent.len(), 1);
    }

    #[test]
    fn a_phones_id_is_never_its_address() {
        let id = phone_id("https://push.example/abc");
        assert_eq!(id.len(), 32);
        assert!(!id.contains("push"));
        assert_ne!(id, phone_id("https://push.example/abd"));
    }

    /// Two hubs over HTTP, as the MacBook Pro and the Studio: the MacBook
    /// Pro's push reaches the stand-in phone, sealed; the Studio's sink only
    /// ever holds ciphertext; a burst over the window goes as one push; a
    /// 429 is held, never dropped; a stale phone is asked for once.
    #[tokio::test]
    async fn the_studio_passes_the_macbook_pros_push_on_unread() {
        use crate::fleet::roster::tests::{Log, key_data};
        use crate::record::Key;
        let _env = crate::settings::ENV_LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!("wh-test-relay-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let _gone = crate::hub::TestDir(dir.clone());
        let hub = |node: &str, prefix: &str| {
            let d = dir.join(node);
            std::fs::create_dir_all(&d).unwrap();
            let store = crate::store::Store::open(&d.join("wheelhouse.db")).unwrap();
            let s = crate::fleet::Settings { node: Some(node.into()), prefix: Some(prefix.into()), serve: Vec::new(), answer: Vec::new(), phone_origin: Some("studio".into()) };
            let id = crate::fleet::resolve(&s, &store.fleet_recorded().unwrap()).unwrap();
            let mut core = Core::new_as(store, crate::record::keys::Keyring::open(&d.join("keys")).unwrap(), "you", id).unwrap();
            core.link.phone_origin = Some("studio".into());
            core
        };
        let mut mbp = hub("mbp", "D");
        let mut studio = hub("studio", "S");
        let mhub = mbp.keys.get_or_create("hub").unwrap().0.clone();
        let (mut log, _) = Log::fleet(&[("mbp", "owner", &Key::generate("owner")), ("mbp", "hub", &mhub)]);
        log.push("node", json!({ "node": "studio", "prefix": "S", "added_by": "root" })).unwrap();
        let shub = studio.keys.get_or_create("hub").unwrap().0.clone();
        let fid = log.roster.id.clone();
        log.push("key", key_data(&fid, "studio", "hub", &shub)).unwrap();
        mbp.link.roster = Some(log.roster.clone());
        studio.link.roster = Some(log.roster.clone());
        // The stand-in phone: its key pair made here; its push service never reached.
        let (secret, auth, _) = phone();
        let p256dh = B64.encode(secret.public_key().to_sec1_bytes());
        studio.store.push_subscribe("https://push.invalid/phone/1", &p256dh, &B64.encode(auth), None).unwrap();
        let peer = |node: &str, url: &str, hello: Value| super::super::store::Peer { node: node.into(), url: url.into(), hello: Some(hello), ..Default::default() };
        super::super::store::peer_put(studio.store.conn(), &peer("mbp", "http://127.0.0.1:9", json!({ "phone_origin": "studio", "relay": RELAY }))).unwrap();
        let studio = Shared::new(studio);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = super::super::api::routes().with_state(studio.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        super::super::store::peer_put(mbp.store.conn(), &peer("studio", &url, json!({ "phone_origin": "studio", "relay": RELAY }))).unwrap();
        let mbp = Shared::new(mbp);
        let sink = dir.join("studio-pushes.jsonl");
        let prev = (std::env::var_os("WH_PUSH_SINK"), std::env::var_os("WH_NOTIFY"));
        unsafe {
            std::env::set_var("WH_NOTIFY", "off");
            std::env::set_var("WH_PUSH_SINK", &sink);
        }
        let lines = || std::fs::read_to_string(&sink).unwrap_or_default().lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).collect::<Vec<_>>();
        let open = |line: &Value, secret: &SecretKey, auth: &Auth| -> Value {
            let b = B64.decode(line["sealed"][0]["body"].as_str().unwrap()).unwrap();
            serde_json::from_slice(&web_push_native::decrypt(b, secret, auth).unwrap()).unwrap()
        };
        let title = "Deploy the private client project?";
        let ask = json!({ "title": title, "body": "Claude Code asks", "tag": "mbp:D-4", "url": "/#/d/D-4" });

        // A docket it doesn't serve the Studio: sealed, through the Studio.
        assert_eq!(crate::push::route(&mbp.lock(), Some("D-4")), crate::push::Route::Sealed("studio".into()));
        send(&mbp, "studio", Some("D-4"), "needs", &ask).await;
        let got = lines();
        assert_eq!(got.len(), 1, "{got:?}");
        let text = std::fs::read_to_string(&sink).unwrap();
        assert!(!text.contains("Deploy") && !text.contains("D-4") && !text.contains("Claude"), "the Studio's sink only ever has ciphertext: {text}");
        assert!(got[0].get("note").is_none());
        let note = open(&got[0], &secret, &auth);
        assert_eq!((note["title"].as_str(), note["url"].as_str()), (Some(format!("mbp: {title}").as_str()), Some("/#/d/D-4")));

        // A burst: five in the window go, the rest are held and go as one.
        for _ in 0..6 {
            send(&mbp, "studio", Some("D-4"), "needs", &ask).await;
        }
        assert_eq!(lines().len(), 5, "the window's five, then held");
        tokio::time::sleep(WINDOW * 3).await;
        let got = lines();
        assert_eq!(got.len(), 6, "what was held went once the window opened: {got:?}");
        let held = open(&got[5], &secret, &auth);
        assert_eq!((held["title"].as_str(), held["url"].as_str()), (Some("mbp: 2 asks waiting"), Some("/#/inbox")), "{held}");
        assert!(!mbp.lock().link.relay.flushing);

        // The Studio says too many (its window, not this Mac's): held, never dropped.
        tokio::time::sleep(WINDOW * 2).await;
        mbp.lock().link.relay.sent.clear();
        studio.lock().link.relay.by.insert("mbp".into(), std::iter::repeat_n(Instant::now(), PER_WINDOW).collect());
        send(&mbp, "studio", Some("D-4"), "needs", &ask).await;
        assert_eq!(lines().len(), 6, "refused as too many");
        assert_eq!(mbp.lock().link.relay.held, 1);
        tokio::time::sleep(WINDOW * 3).await;
        let got = lines();
        assert_eq!(got.len(), 7);
        assert_eq!(open(&got[6], &secret, &auth)["title"], "mbp: 1 ask waiting");

        // The phone moved: the old one is stale, asked for once, sent to the new one.
        tokio::time::sleep(WINDOW * 2).await;
        let (secret2, auth2, _) = phone();
        studio.lock().store.push_unsubscribe("https://push.invalid/phone/1").unwrap();
        studio.lock().store.push_subscribe("https://push.invalid/phone/2", &B64.encode(secret2.public_key().to_sec1_bytes()), &B64.encode(auth2), None).unwrap();
        send(&mbp, "studio", Some("D-4"), "needs", &ask).await;
        let got = lines();
        assert_eq!(got.len(), 8, "once to the new phone, no loop: {got:?}");
        assert_eq!(got[7]["sealed"][0]["phone"].as_str(), Some(phone_id("https://push.invalid/phone/2").as_str()));
        assert_eq!(open(&got[7], &secret2, &auth2)["title"], format!("mbp: {title}"));

        // What the Studio refuses: shapes and bounds, before anything is sent.
        let one = |id: &str, body: &str| json!({ "phones": [{ "id": id, "body": body }] }).to_string();
        let good = seal(&[Phone { id: phone_id("https://push.invalid/phone/2"), key: secret2.public_key(), auth: auth2 }], b"{}").unwrap();
        let gid = good["phones"][0]["id"].as_str().unwrap().to_string();
        let gbody = good["phones"][0]["body"].as_str().unwrap().to_string();
        studio.lock().link.relay.by.clear();
        for (what, body) in [
            ("not JSON", "nope".to_string()),
            ("no phones", json!({ "phones": [] }).to_string()),
            ("an id that isn't one", one("xyz", &gbody)),
            ("an id in capitals", one(&gid.to_uppercase(), &gbody)),
            ("not base64", one(&gid, "!!!")),
            ("not a push", one(&gid, &B64.encode([0u8; 200]))),
            ("too big", one(&gid, &B64.encode(vec![0u8; MAX_SEALED + 1]))),
            ("one phone twice", json!({ "phones": [{ "id": gid, "body": gbody }, { "id": gid, "body": gbody }] }).to_string()),
            ("too many phones", json!({ "phones": (0..17).map(|i| json!({ "id": format!("{i:032x}"), "body": gbody })).collect::<Vec<_>>() }).to_string()),
            ("a field of its own", json!({ "phones": [{ "id": gid, "body": gbody }], "url": "https://evil.example" }).to_string()),
        ] {
            let r = take(&studio, "mbp", body.as_bytes()).await;
            assert_eq!(r.as_ref().map_err(|e| e.0), Err(StatusCode::BAD_REQUEST), "{what}: {r:?}");
        }
        assert_eq!(take(&studio, "mbp", &vec![b' '; MAX_REQUEST + 1]).await.map_err(|e| e.0), Err(StatusCode::PAYLOAD_TOO_LARGE));
        // Only from a Mac that said it pushes through the Studio, and only to the Studio as the origin.
        assert_eq!(take(&studio, "other", one(&gid, &gbody).as_bytes()).await.map_err(|e| e.0), Err(StatusCode::CONFLICT));
        assert_eq!(phones(&studio.lock(), "other").map_err(|e| e.0), Err(StatusCode::CONFLICT));
        let ps = phones(&studio.lock(), "mbp").unwrap();
        assert!(!ps.to_string().contains("push.invalid"), "a phone's address never leaves the Studio: {ps}");
        studio.lock().link.phone_origin = None;
        assert_eq!(take(&studio, "mbp", one(&gid, &gbody).as_bytes()).await.map_err(|e| e.0), Err(StatusCode::CONFLICT));
        assert_eq!(lines().len(), 8, "nothing refused was sent");

        // Not the origin yet (set on this Mac first, or it restarted): held,
        // not dropped, and sent once it is. Not an ask: said as what it is.
        tokio::time::sleep(WINDOW * 2).await;
        mbp.lock().link.relay = Relay::default();
        send(&mbp, "studio", Some("D-4"), "turn", &ask).await;
        assert_eq!((lines().len(), mbp.lock().link.relay.held), (8, 1), "held while the Studio isn't ready");
        studio.lock().link.phone_origin = Some("studio".into());
        tokio::time::sleep(WINDOW * 3).await;
        let got = lines();
        assert_eq!(got.len(), 9, "sent once it was: {got:?}");
        assert_eq!(open(&got[8], &secret2, &auth2)["title"], "mbp: 1 notification waiting");
        // Sent as it is (a docket it serves the Studio) but refused there (its
        // copy not in yet; too many; not ready): sealed instead, never dropped.
        tokio::time::sleep(WINDOW * 2).await;
        mbp.lock().link.relay = Relay::default();
        crate::push::through(&mbp, "studio", "D-4", "needs", title, "Claude Code asks", &ask).await;
        let got = lines();
        assert_eq!(got.len(), 10, "refused as it is, sent sealed: {got:?}");
        assert_eq!(open(&got[9], &secret2, &auth2)["title"], format!("mbp: {title}"));
        // Only an origin that says it's the origin relays: until it does, pushed here as before.
        super::super::store::peer_put(mbp.lock().store.conn(), &peer("studio", &url, json!({ "relay": RELAY }))).unwrap();
        assert_eq!(crate::push::route(&mbp.lock(), Some("D-4")), crate::push::Route::Here);
        super::super::store::peer_put(mbp.lock().store.conn(), &peer("studio", &url, json!({ "phone_origin": "studio", "relay": RELAY }))).unwrap();

        // The Studio asleep: nothing pushed, from anywhere.
        mbp.lock().link.relay = Relay::default();
        super::super::store::peer_put(mbp.lock().store.conn(), &peer("studio", "http://127.0.0.1:9", json!({ "phone_origin": "studio", "relay": RELAY }))).unwrap();
        send(&mbp, "studio", Some("D-4"), "needs", &ask).await;
        assert_eq!(lines().len(), 10);
        unsafe {
            match prev.0 {
                Some(v) => std::env::set_var("WH_PUSH_SINK", v),
                None => std::env::remove_var("WH_PUSH_SINK"),
            }
            match prev.1 {
                Some(v) => std::env::set_var("WH_NOTIFY", v),
                None => std::env::remove_var("WH_NOTIFY"),
            }
        }
    }
}
