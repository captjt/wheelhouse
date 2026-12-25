//! The fleet's routes: `/fleet/v1`, which peers call, signed by their hub
//! keys (Spec: Replication, "Routes"); and `/api/fleet`, the owner's, for
//! `wh fleet` and the apps.
//!
//! A peer reads only what this hub serves: its own strand, of the dockets
//! `fleet.serve` names, and the fleet log. It writes nothing: a note for one
//! of this hub's dockets is written here, by this hub, as a live call
//! (`messages`), and counted on the sender.

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::{Value, json};

use rusqlite::OptionalExtension;

use super::answer;
use super::link;
use super::store as fs;
use super::wire::{self, Refusal, Req};
use crate::hub::{Shared, Who};

/// Signed peer routes (`/fleet/v1/*`) called by other hubs.
pub fn peer_routes() -> Router<Shared> {
    Router::new()
        .route("/fleet/v1/hello", get(hello))
        .route("/fleet/v1/changes", get(changes))
        .route("/fleet/v1/inventory", get(inventory))
        .route("/fleet/v1/strands/{docket}/{node}", get(strand))
        .route("/fleet/v1/blobs/{hex}", get(blob))
        .route("/fleet/v1/messages", post(message))
        .route("/fleet/v1/agents", get(agents))
        .route("/fleet/v1/presence", get(presence))
        .route("/fleet/v1/recap", get(recap))
        .route("/fleet/v1/answer", post(answer))
        .route("/fleet/v1/approve", post(approve))
        .route("/fleet/v1/push", post(push))
        .route("/fleet/v1/phones", get(phones))
        .route("/fleet/v1/push/sealed", post(push_sealed))
        .route("/fleet/v1/pen", post(pen))
        .route("/fleet/v1/pen/{docket}/work", get(pen_work))
        .route("/fleet/v1/controllers/{name}", get(controller_handover))
        .route("/fleet/v1/controllers/{name}/taken", post(controller_taken))
        .route("/fleet/v1/pair/keys", post(pair_keys))
        .route("/fleet/v1/pair/log", post(pair_log))
}

/// Owner API routes (`/api/fleet/*`) for the apps and CLI.
pub fn app_routes() -> Router<Shared> {
    Router::new()
        .route("/api/fleet/init", post(init))
        .route("/api/fleet/join", post(join))
        .route("/api/fleet/add/fetch", post(add_fetch))
        .route("/api/fleet/add", post(add))
        .route("/api/fleet/leave", post(leave))
        .route("/api/fleet/revoke", post(revoke))
        .route("/api/fleet/follow", post(follow_again))
        .route("/api/fleet/sync", post(sync))
        .route("/api/fleet/reply", post(reply_there))
        .route("/api/fleet/repos", get(repos))
        .route("/api/fleet/controllers", get(controllers_status))
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn routes() -> Router<Shared> {
    peer_routes().merge(app_routes())
}

type Answer = std::result::Result<Response, Bad>;

/// A refusal: its status, why, and (refused for its time) how far the
/// caller's clock is from this hub's.
pub struct Bad(StatusCode, String, Option<i64>);

impl IntoResponse for Bad {
    fn into_response(self) -> Response {
        let mut v = json!({ "error": self.1 });
        if let Some(ms) = self.2 {
            v["skew_ms"] = json!(ms);
        }
        (self.0, axum::Json(v)).into_response()
    }
}

fn fail(status: StatusCode, msg: impl std::fmt::Display) -> Bad {
    Bad(status, msg.to_string(), None)
}

fn ok(v: Value) -> Answer {
    Ok(axum::Json(v).into_response())
}

/// The peer a signed request is from, or the answer that refuses it.
fn signed(shared: &Shared, method: &Method, uri: &Uri, h: &HeaderMap, body: &[u8]) -> std::result::Result<String, Bad> {
    signed_at(shared, method, uri, h, body).map(|(node, _)| node)
}

/// [`signed`], and when the peer says it sent it (`x-wh-time`, which its
/// signature covers).
fn signed_at(shared: &Shared, method: &Method, uri: &Uri, h: &HeaderMap, body: &[u8]) -> std::result::Result<(String, i64), Bad> {
    let (r, me) = {
        let core = shared.lock();
        let Some(r) = core.link.roster.clone() else { return Err(fail(StatusCode::NOT_FOUND, "this hub isn't in a fleet")) };
        (r, core.fleet.node().unwrap_or_default().to_string())
    };
    let header = |k: &str| h.get(k).and_then(|v| v.to_str().ok());
    let path = uri.path_and_query().map(|p| p.as_str()).unwrap_or(uri.path());
    let req = Req { method: method.as_str(), path, body, key: header("x-wh-key"), time: header("x-wh-time"), sig: header("x-wh-sig") };
    // The signature checked off the hub's lock.
    let now = link::now_ms();
    let c = match wire::verify(&r, &me, &req, now) {
        Ok(c) => c,
        // How far the caller's clock is from this one's, for it to show.
        Err(Refusal::Skew(ms)) => return Err(Bad(StatusCode::UNAUTHORIZED, Refusal::Skew(ms).to_string(), Some(ms))),
        Err(e) => return Err(fail(StatusCode::UNAUTHORIZED, e)),
    };
    let mut core = shared.lock();
    // The fleet log moved while it waited (a key revoked): checked again.
    if let Some(now_r) = core.link.roster.as_ref().filter(|n| n.seq != r.seq) {
        let me = core.fleet.node().unwrap_or_default().to_string();
        let again = wire::verify(now_r, &me, &req, now).map_err(|e| fail(StatusCode::UNAUTHORIZED, e))?;
        if again.node != c.node {
            return Err(fail(StatusCode::UNAUTHORIZED, "the fleet log changed under the request"));
        }
    }
    core.link.seen.remember(&c.what, now).map_err(|e| fail(StatusCode::UNAUTHORIZED, e))?;
    // A request that writes is remembered in the store too, so a hub that
    // started again doesn't take it a second time within its window.
    if method != Method::GET && method != Method::HEAD {
        let fresh = fs::seen_put(core.store.conn(), &c.what, now, 2 * wire::WINDOW_MS).map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
        if !fresh {
            return Err(fail(StatusCode::UNAUTHORIZED, "a request sent twice"));
        }
    }
    let sent = header("x-wh-time").and_then(|t| t.parse::<i64>().ok()).ok_or_else(|| fail(StatusCode::UNAUTHORIZED, "a request with no time"))?;
    Ok((c.node, sent))
}

/// An answer that acts, from a peer: still good by this hub's clock
/// ([`answer::fresh`]), and its nonce never used before by that peer, after
/// a restart too. The nonce is spent here, whatever comes of the answer:
/// another press is another nonce.
fn fresh_once(shared: &Shared, from: &str, sent: i64, nonce: &Value, expires: &Value) -> std::result::Result<i64, Bad> {
    let (Some(nonce), Some(expires)) = (nonce.as_str().filter(|n| answer::nonce_ok(n)), expires.as_i64()) else {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            format!("an answer that acts carries a nonce (32 lowercase hex digits) and when it expires: {from} runs an older Wheelhouse; update {from}. Nothing was sent."),
        ));
    };
    let core = shared.lock();
    let me = core.fleet.node().unwrap_or("this Mac").to_string();
    let now = link::now_ms();
    answer::fresh(&me, sent, expires, now).map_err(|e| fail(StatusCode::CONFLICT, e))?;
    // Good for 30 s at most by this hub's clock, whatever the sender's says.
    let expires = answer::good_until(expires, now);
    let spent = !fs::nonce_spend(core.store.conn(), from, nonce, link::now_ms()).map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    if spent {
        return Err(fail(
            StatusCode::CONFLICT,
            "This answer was sent already (its nonce is spent), so it isn't taken again: nothing was sent. Look at the prompt before answering again.",
        ));
    }
    Ok(expires)
}

/// A peer this hub takes answers from (`fleet.answer`), or the answer
/// that says how it could.
fn taken_from(shared: &Shared, from: &str) -> std::result::Result<(), Bad> {
    let core = shared.lock();
    if answer::takes_from(&core, from) {
        return Ok(());
    }
    Err(fail(StatusCode::FORBIDDEN, answer::not_taken(core.fleet.node().unwrap_or("this Mac"), from)))
}

/// The pane a peer's answer is for, pinned now: on a docket of this Mac's
/// that it serves the peer (the same answer for one that isn't as for one
/// that doesn't exist), from a peer `fleet.answer` names, and one the docket
/// tracks, never one that was on it once and was left open (a shell where
/// an agent ran).
fn pane_for(shared: &Shared, from: &str, docket: &str, block: Option<&str>) -> std::result::Result<String, Bad> {
    let core = shared.lock();
    let me = core.fleet.node().unwrap_or("this Mac").to_string();
    if !answer::takes_from(&core, from) {
        return Err(fail(StatusCode::FORBIDDEN, answer::not_taken(&me, from)));
    }
    let served = answer::AgentsServed::now(&core).map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    let unserved = || fail(StatusCode::NOT_FOUND, format!("nothing at {docket} is served here"));
    if !served.has(&core, docket) {
        return Err(unserved());
    }
    let st = core.store.state(docket).ok().flatten().ok_or_else(unserved)?;
    let b = crate::agents::pane_on(&core, &st, block).map_err(|e| fail(StatusCode::CONFLICT, e))?;
    if crate::agents::docket_of(&core, &b).as_deref() != Some(docket) {
        return Err(fail(StatusCode::CONFLICT, format!("{docket}'s agent isn't on it now. Nothing was sent.")));
    }
    Ok(b)
}

/// A pane's block id as a peer names it, or `None` when it names none.
fn block_named(v: &Value) -> std::result::Result<Option<String>, Bad> {
    match v {
        Value::Null => Ok(None),
        Value::String(b) if !b.is_empty() && b.len() <= 200 && !b.chars().any(|c| c.is_control() || crate::approve::hidden(c)) => Ok(Some(b.clone())),
        _ => Err(fail(StatusCode::BAD_REQUEST, "a pane is named by its block id")),
    }
}

async fn hello(State(shared): State<Shared>, method: Method, uri: Uri, h: HeaderMap) -> Answer {
    let from = signed(&shared, &method, &uri, &h, b"")?;
    let core = shared.lock();
    let mut v = link::hello(&core).map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    // Whether this hub takes answers from the one asking.
    v["answers"] = json!(answer::takes_from(&core, &from));
    ok(v)
}

/// Whether this hub is awake (it answered), and how many of its agents on
/// the dockets it serves the peer wait on you: polled every 10 s.
async fn presence(State(shared): State<Shared>, method: Method, uri: Uri, h: HeaderMap) -> Answer {
    signed(&shared, &method, &uri, &h, b"")?;
    // The reviews that wait on you, read off the hub's lock.
    let reviews = crate::review::watch::status(&shared);
    let core = shared.lock();
    super::presence::own(&core, &reviews).map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))).and_then(ok)
}

#[derive(Deserialize)]
struct RecapQ {
    since: String,
    until: String,
}

/// This hub's part of the recap, for the peer asking: its own work's
/// totals, and named only what it serves that peer (decided here, by its
/// own `fleet.serve`) or what's the peer's own (`fleet::recap`). Made in a
/// task of its own that keeps it (`recap::CACHE`) even when the peer stops
/// waiting, so its next ask is answered at once; two at a time at most.
async fn recap(State(shared): State<Shared>, method: Method, uri: Uri, h: HeaderMap, Query(q): Query<RecapQ>) -> Answer {
    use super::recap as rc;
    let from = signed(&shared, &method, &uri, &h, b"")?;
    rc::window_ok(&q.since, &q.until).map_err(|e| fail(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    // What went wrong is said here, in this hub's log; the peer hears only
    // that it couldn't be made (its words could name what isn't served it).
    let asker = from.clone();
    let err = move |e: anyhow::Error| {
        say!("fleet: the recap for {asker} couldn't be made: {e:#}");
        fail(StatusCode::INTERNAL_SERVER_ERROR, "this Mac couldn't make its part")
    };
    let (served, roster) = {
        let core = shared.lock();
        (link::served(&core).map_err(&err)?, core.link.roster.clone())
    };
    let key: rc::Key = (from.clone(), q.since.clone(), q.until.clone(), served.mark());
    let answer = |part: Value| ok(json!({ "v": rc::VERSION, "part": part }));
    if let Some(part) = rc::cached(&key) {
        return answer(part);
    }
    static BUSY: std::sync::OnceLock<std::sync::Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    let busy = BUSY.get_or_init(|| std::sync::Arc::new(tokio::sync::Semaphore::new(2))).clone();
    // A second at most: the peer waits for this one only a little past its own.
    let Ok(Ok(permit)) = tokio::time::timeout(rc::PERMIT_WAIT, busy.acquire_owned()).await else {
        return Err(fail(StatusCode::SERVICE_UNAVAILABLE, "busy making another recap"));
    };
    // Made by the one before it while this waited.
    if let Some(part) = rc::cached(&key) {
        return answer(part);
    }
    let part = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let named = |d: &str| rc::nameable(roster.as_ref(), &served, &from, d);
        let part = rc::fit(crate::recap::part(&shared, &q.since, &q.until, Some(&named))?);
        rc::keep(key, part.clone());
        anyhow::Ok(part)
    })
    .await
    .map_err(|e| err(anyhow::anyhow!("{e}")))?
    .map_err(&err)?;
    answer(part)
}

#[derive(Deserialize)]
struct AgentsQ {
    /// The mark of the answer the peer has: this waits for another.
    #[serde(default)]
    since: Option<String>,
    #[serde(default)]
    wait: Option<u64>,
}

/// The agents on the dockets this hub serves, live, and whether it takes
/// answers from the peer asking: at once when they differ from what the
/// peer has (`since`), else as soon as they change, or at `wait` seconds.
async fn agents(State(shared): State<Shared>, method: Method, uri: Uri, h: HeaderMap, Query(q): Query<AgentsQ>) -> Answer {
    let from = signed(&shared, &method, &uri, &h, b"")?;
    let wait = q.wait.unwrap_or(0).min(30);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(wait);
    loop {
        let (v, mark, mut events) = {
            let core = shared.lock();
            let events = core.events.subscribe();
            let agents = answer::own_agents(&core).map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
            let answers = answer::takes_from(&core, &from);
            let mark = answer::mark(answers, &agents);
            (json!({ "answers": answers, "agents": agents, "mark": mark }), mark, events)
        };
        if q.since.as_deref() != Some(mark.as_str()) || tokio::time::Instant::now() >= deadline {
            return ok(v);
        }
        let moved = async {
            loop {
                match events.recv().await {
                    Ok(e) if matches!(e["type"].as_str(), Some("live" | "fleet" | "docket")) => return,
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => return,
                    Err(_) => std::future::pending::<()>().await,
                }
            }
        };
        if tokio::time::timeout_at(deadline, moved).await.is_err() {
            return ok(v);
        }
    }
}

/// An answer to one of this hub's agents from a peer it takes them from
/// (`fleet.answer`): the same guards as from this Mac's own app, on a
/// docket it serves the peer, written on the record by this hub, naming
/// the peer and who on it sent it. One that acts (a pick, a message) is
/// good for 30 seconds and taken once ([`fresh_once`]). Approve and deny
/// come to [`approve`].
async fn answer(State(shared): State<Shared>, method: Method, uri: Uri, h: HeaderMap, body: Bytes) -> Answer {
    if body.len() > answer::MAX_ASK {
        return Err(fail(StatusCode::PAYLOAD_TOO_LARGE, "an answer of at most 64 KB"));
    }
    let (from, sent) = signed_at(&shared, &method, &uri, &h, &body)?;
    let req: Value = serde_json::from_slice(&body).map_err(|_| fail(StatusCode::BAD_REQUEST, "not JSON"))?;
    let docket = req["docket"].as_str().unwrap_or_default().to_string();
    let action = req["action"].as_str().unwrap_or_default().to_string();
    if matches!(action.as_str(), "approve" | "deny") {
        let me = shared.lock().fleet.node().unwrap_or("this Mac").to_string();
        return Err(fail(
            StatusCode::BAD_REQUEST,
            format!("{from} runs an older Wheelhouse than {me}, which takes approvals only in the newer shape: update {from} to answer {me}'s prompts from it. Nothing was sent."),
        ));
    }
    if !answer::ACTIONS.contains(&action.as_str()) {
        return Err(fail(StatusCode::BAD_REQUEST, format!("an answer of kind {action:?}: one of {}", answer::ACTIONS.join(", "))));
    }
    taken_from(&shared, &from)?;
    // An answer that acts: good for 30 s, and taken once.
    let acts = matches!(action.as_str(), "pick" | "send" | "reply");
    let expires = if acts { Some(fresh_once(&shared, &from, sent, &req["nonce"], &req["expires"])?) } else { None };
    if action == "reply" {
        return reply_to_you(&shared, &from, &req).map(|v| axum::Json(v).into_response());
    }
    // Typed into an agent: nothing in it that doesn't show, checked before anything else.
    if action == "send" && req["text"].as_str().is_some_and(|t| !crate::approve::plain(Some(t))) {
        return Err(fail(StatusCode::BAD_REQUEST, "That message has characters in it that don't show, so it isn't typed into the pane. Nothing was sent."));
    }
    if action == "send"
        && let Some(why) = req["text"].as_str().and_then(answer::a_command)
    {
        return Err(fail(StatusCode::BAD_REQUEST, why));
    }
    // The pane it's for: named once, at the top or in what it answers.
    let named = [&req["block"], &req["act"]["block"]].into_iter().filter(|b| !b.is_null()).collect::<Vec<_>>();
    if named.windows(2).any(|w| w[0] != w[1]) {
        return Err(fail(StatusCode::BAD_REQUEST, "an answer names one pane"));
    }
    let block = block_named(named.first().copied().unwrap_or(&Value::Null))?;
    let block = Some(pane_for(&shared, &from, &docket, block.as_deref())?);
    let via = answer::Via { node: from.clone(), by: said_by(&req["by"]), expires };
    // Refused before anything went in; or perhaps in (a 502: the other Mac
    // says it can't tell).
    let refused = |e: anyhow::Error| {
        let status = if e.downcast_ref::<answer::MaybeIn>().is_some() { StatusCode::BAD_GATEWAY } else { StatusCode::CONFLICT };
        fail(status, format!("{e:#}"))
    };
    let bad_shape = |what: &str| fail(StatusCode::BAD_REQUEST, format!("an answer's {what} isn't one this hub reads"));
    let v = match action.as_str() {
        "picker" => crate::picker::current(&shared, &docket, block.as_deref()).await.map_err(refused)?,
        "pick" => {
            let mut act: crate::picker::Act = serde_json::from_value(req["act"].clone()).map_err(|_| bad_shape("answer"))?;
            act.block = block.clone();
            let v = crate::picker::answer(&shared, &docket, &act, Some(&via)).await.map_err(refused)?;
            say!("fleet: {from} answered a question on {docket}");
            v
        }
        "send" => {
            let text = req["text"].as_str().ok_or_else(|| bad_shape("message"))?.to_string();
            // Typed into a pane: counted with its messages and replies.
            typed_by_ok(&mut shared.lock(), &from)?;
            let send = crate::server::SendReq { text, queue: false, block, steer: req["steer"] == true, nonce: None };
            crate::server::send_to(&shared, docket.clone(), send, Some(&via)).await.map(|j| j.0).map_err(|(s, j)| fail(s, j.0["error"].as_str().unwrap_or("refused")))?
        }
        "screen" => {
            let mut v = crate::server::screen_of(&shared, &docket, block.as_deref()).await.map(|j| j.0).map_err(|(s, j)| fail(s, j.0["error"].as_str().unwrap_or("refused")))?;
            // Only text, and only its end, leaves this Mac.
            if let Some(t) = v["text"].as_str().map(answer::screen_text) {
                v["text"] = json!(t);
            }
            v
        }
        _ => unreachable!("checked above"),
    };
    ok(v)
}

/// Your answer, from the other Mac, to one of this Mac's agents' messages
/// to you (`wh send --to me`), on a docket it serves that Mac (never a
/// memory docket), while it's still open here: the first answer wins, here.
/// Written by this hub as from you through the other Mac (never with this
/// Mac's owner key), naming it, and delivered to the agent as yours.
fn reply_to_you(shared: &Shared, from: &str, req: &Value) -> std::result::Result<Value, Bad> {
    let nothing = || fail(StatusCode::NOT_FOUND, "nothing that answers is here");
    let entry = req["entry"].as_str().filter(|e| e.len() == 71 && e.starts_with("sha256:") && e[7..].bytes().all(|b| b.is_ascii_hexdigit())).ok_or_else(nothing)?;
    let body = req["body"].as_str().unwrap_or_default();
    if body.len() > 64 << 10 || !crate::approve::plain(Some(body)) {
        return Err(fail(StatusCode::BAD_REQUEST, "That answer has characters in it that don't show, or is over 64 KB. Nothing was sent."));
    }
    let choice = match &req["choice"] {
        Value::Null => None,
        Value::String(c) if c.len() <= 200 && crate::approve::plain(Some(c)) => Some(c.clone()),
        _ => return Err(fail(StatusCode::BAD_REQUEST, "an answer's choice is one of the message's options")),
    };
    let mut core = shared.lock();
    let served = answer::AgentsServed::now(&core).map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    let m = core
        .store
        .messages_where("entry = ?1 AND to_addr = 'me' AND from_addr <> ?2", rusqlite::params![entry, crate::messages::HUB])
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?
        .into_iter()
        .next()
        .ok_or_else(nothing)?;
    if !m.docket.as_deref().is_some_and(|d| served.has(&core, d)) {
        return Err(nothing());
    }
    if m.status != "open" {
        return Err(fail(StatusCode::CONFLICT, "That message was answered already. Nothing was sent."));
    }
    let by = said_by(&req["by"]);
    let words = if body.trim().is_empty() { String::new() } else { format!("{}\n\n({})", body.trim_end(), by_words(from, &by)) };
    let you = crate::messages::Caller { addr: crate::messages::ME.into(), block: None, session: None, who: Who::Hub };
    let mut via = json!({});
    answer::Via { node: from.to_string(), by, expires: None }.mark(&mut via);
    let r = crate::messages::reply_with(&mut core, &you, m.id, &words, choice.as_deref(), via).map_err(|e| fail(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    say!("fleet: {from} answered message #{} for you", m.id);
    Ok(json!({ "ok": true, "choice": r.choice }))
}

/// The ask a peer approves or denies: which prompt, in which pane, at
/// which generation (its record's report time).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AskRef {
    docket: String,
    #[serde(default)]
    block: Option<Value>,
    record: String,
    generation: String,
}

/// An approval from another Mac (Spec: "Approving across Macs").
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApproveReq {
    ask: AskRef,
    prompt_sha256: String,
    answer: String,
    nonce: Value,
    expires: Value,
    #[serde(default)]
    by: Value,
}

/// Approve or deny one of this hub's agents' prompts, from a peer it takes
/// answers from: `{ask, prompt_sha256, answer, nonce, expires}`, signed by
/// the peer's hub key. Good for at most 30 seconds from its sending, by
/// this hub's clock, and taken once per nonce, after a restart too. This
/// hub reads the prompt from the pane again and goes on only if it's the
/// one asked about: the same record and generation, still waiting, its
/// words hashing to `prompt_sha256`, the only prompt in the pane, on a
/// pane its docket tracks. It presses the key and writes the approval
/// itself, naming the peer; otherwise it refuses and says why.
async fn approve(State(shared): State<Shared>, method: Method, uri: Uri, h: HeaderMap, body: Bytes) -> Answer {
    if body.len() > answer::MAX_ASK {
        return Err(fail(StatusCode::PAYLOAD_TOO_LARGE, "an answer of at most 64 KB"));
    }
    let (from, sent) = signed_at(&shared, &method, &uri, &h, &body)?;
    let req: ApproveReq = serde_json::from_slice(&body).map_err(|e| fail(StatusCode::BAD_REQUEST, format!("an approval this hub doesn't read: {e}")))?;
    let approve = match req.answer.as_str() {
        "approve" => true,
        "deny" => false,
        _ => return Err(fail(StatusCode::BAD_REQUEST, "an approval's answer is approve or deny")),
    };
    // A record's id may be empty (a runtime that gives none); its generation never is.
    let word = |s: &str| s.len() <= 200 && !s.chars().any(|c| c.is_control() || crate::approve::hidden(c));
    if !(req.ask.docket.len() <= 40 && word(&req.ask.record) && word(&req.ask.generation) && !req.ask.generation.is_empty()) {
        return Err(fail(StatusCode::BAD_REQUEST, "an ask names a docket, a record and its generation"));
    }
    if !(req.prompt_sha256.len() == 64 && req.prompt_sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))) {
        return Err(fail(StatusCode::BAD_REQUEST, "prompt_sha256 is 64 lowercase hex digits"));
    }
    taken_from(&shared, &from)?;
    // Good for 30 s, and taken once: before anything else is read.
    let expires = fresh_once(&shared, &from, sent, &req.nonce, &req.expires)?;
    let docket = req.ask.docket;
    let block = block_named(req.ask.block.as_ref().unwrap_or(&Value::Null))?;
    let block = pane_for(&shared, &from, &docket, block.as_deref())?;
    let via = answer::Via { node: from.clone(), by: said_by(&req.by), expires: Some(expires) };
    let seen =
        crate::approve::Seen { record: req.ask.record, updated_at: Some(req.ask.generation), msg: None, block: Some(block), prompt_sha256: Some(req.prompt_sha256), nonce: None };
    let verb = req.answer;
    let v = crate::approve::answer(&shared, &docket, approve, &seen, Some(&via)).await.map_err(|e| {
        let status = if e.downcast_ref::<answer::MaybeIn>().is_some() { StatusCode::BAD_GATEWAY } else { StatusCode::CONFLICT };
        fail(status, format!("{e:#}"))
    })?;
    say!("fleet: {from} answered a prompt on {docket} ({verb})");
    ok(v)
}

/// A push another Mac sends this one, the phone's origin, for your phone.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PushReq {
    docket: String,
    kind: String,
    title: String,
    body: String,
}

/// The most pushes a peer sends through this hub in 30 seconds.
const PUSHES_PER_30S: usize = 5;

/// Push to your phone for another Mac, as the phone's origin
/// (`fleet.phone_origin`): only about one of that Mac's own dockets held
/// here, so nothing it doesn't serve this one; only text, cut; at most 5
/// in 30 seconds. This hub makes where it opens and how it's grouped, by
/// that Mac's name; the peer's word is only the words.
async fn push(State(shared): State<Shared>, method: Method, uri: Uri, h: HeaderMap, body: Bytes) -> Answer {
    if body.len() > 16 << 10 {
        return Err(fail(StatusCode::PAYLOAD_TOO_LARGE, "a push of at most 16 KB"));
    }
    let from = signed(&shared, &method, &uri, &h, &body)?;
    let req: PushReq = serde_json::from_slice(&body).map_err(|e| fail(StatusCode::BAD_REQUEST, format!("a push this hub doesn't read: {e}")))?;
    let note = {
        let mut core = shared.lock();
        let me = core.fleet.node().unwrap_or("this Mac").to_string();
        if core.link.phone_origin.as_deref() != Some(me.as_str()) {
            return Err(fail(StatusCode::CONFLICT, format!("{me} isn't the phone's origin (fleet.phone_origin): push from your own Mac")));
        }
        if !crate::push::on() {
            return Err(fail(StatusCode::SERVICE_UNAVAILABLE, format!("notifications are off on {me}")));
        }
        // Until its hello says so, this Mac pushes the sender's asks itself
        // (as when it's unset there): taking this one too would push it twice.
        if link::peer_phone_origin(&core, &from).as_deref() != Some(me.as_str()) {
            return Err(fail(StatusCode::CONFLICT, format!("{me} hasn't heard that {from} pushes through it yet: push from your own Mac")));
        }
        if !matches!(req.kind.as_str(), "needs" | "review" | "build" | "turn" | "message") {
            return Err(fail(StatusCode::BAD_REQUEST, "a push's kind is needs, review, build, turn or message"));
        }
        let docket = req.docket;
        if !(docket.len() <= 40 && core.pen_away(&docket).as_deref() == Some(from.as_str()) && core.store.state(&docket).ok().flatten().is_some()) {
            return Err(fail(StatusCode::NOT_FOUND, format!("nothing at {docket} is held here")));
        }
        let q = core.link.pushes_by.entry(from.clone()).or_default();
        while q.front().is_some_and(|t| t.elapsed() > std::time::Duration::from_secs(30)) {
            q.pop_front();
        }
        if q.len() >= PUSHES_PER_30S {
            return Err(fail(StatusCode::TOO_MANY_REQUESTS, format!("{from} sent {PUSHES_PER_30S} pushes in 30 s already")));
        }
        q.push_back(std::time::Instant::now());
        let cut = |t: &str, max: usize| -> String {
            let t = answer::only_text(t);
            let t: String = t.chars().filter(|c| !crate::approve::hidden(*c) || *c == '\n').collect();
            if t.chars().count() <= max { t } else { format!("{}…", t.chars().take(max).collect::<String>()) }
        };
        let name = link::peer_name(&core, &from);
        json!({ "title": cut(&format!("{name}: {}", req.title), 120), "body": cut(&req.body, 1000), "tag": format!("{from}:{docket}"), "url": format!("/#/d/{docket}") })
    };
    // An error is before any phone was asked; otherwise the sender learns
    // whether one took it, or may have, so it never pushes it twice.
    let s = crate::push::send_counted(&shared, &note).await.map_err(|e| fail(StatusCode::BAD_GATEWAY, format!("{e:#}")))?;
    ok(json!({ "sent": s.sent, "unsure": s.unsure }))
}

/// The phones subscribed here, for a peer that pushes through this hub:
/// their public keys under an id, never their push addresses
/// (`super::relay`).
async fn phones(State(shared): State<Shared>, method: Method, uri: Uri, h: HeaderMap) -> Answer {
    let from = signed(&shared, &method, &uri, &h, b"")?;
    super::relay::phones(&shared.lock(), &from).map_err(|(s, m)| fail(s, m)).and_then(ok)
}

/// A peer's push, sealed for the phones here: passed on unread (`super::relay`).
async fn push_sealed(State(shared): State<Shared>, method: Method, uri: Uri, h: HeaderMap, body: Bytes) -> Answer {
    if body.len() > super::relay::MAX_REQUEST {
        return Err(fail(StatusCode::PAYLOAD_TOO_LARGE, "a sealed push of at most 96 KB"));
    }
    let from = signed(&shared, &method, &uri, &h, &body)?;
    super::relay::take(&shared, &from, &body).await.map_err(|(s, m)| fail(s, m)).and_then(ok)
}

#[derive(Deserialize)]
struct ChangesQ {
    #[serde(default)]
    after: i64,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    wait: Option<u64>,
}

/// Read the store off the hub's lock when it can (a reader), under it
/// when it can't (a store in memory, in tests).
fn read<R>(shared: &Shared, f: impl Fn(&rusqlite::Connection) -> anyhow::Result<R>) -> anyhow::Result<R> {
    let readers = shared.lock().store.readers();
    match readers.read(&f)? {
        Some(r) => Ok(r),
        None => f(shared.lock().store.conn()),
    }
}

async fn changes(State(shared): State<Shared>, method: Method, uri: Uri, h: HeaderMap, Query(q): Query<ChangesQ>) -> Answer {
    let from = signed(&shared, &method, &uri, &h, b"")?;
    let limit = q.limit.unwrap_or(500).clamp(1, crate::store::BATCH_MAX);
    let wait = q.wait.unwrap_or(0).min(30);
    let err = |e: anyhow::Error| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"));
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(wait);
    let mut first: Option<(String, Option<String>, Option<String>)> = None;
    loop {
        let (own, served, origin, web, mut events) = {
            let core = shared.lock();
            (core.store.own().to_string(), link::served(&core).map_err(err)?, core.link.phone_origin.clone(), super::web::own_web(&core), core.events.subscribe())
        };
        let (entries, next) = read(&shared, |c| fs::changes(c, &own, q.after.max(0), limit, |d| served.has_for(d, &from))).map_err(err)?;
        // What's served, or where its pushes go, changed while it waited:
        // the peer hears at once (and says hello again).
        let now = (served.mark(), origin.clone(), web.clone());
        let moved_on = first.get_or_insert_with(|| now.clone()) != &now;
        if !entries.is_empty() || moved_on || tokio::time::Instant::now() >= deadline {
            return ok(json!({ "entries": entries, "next": next, "served": served.mark(), "phone_origin": origin, "web": web }));
        }
        // Nothing yet: wait for the record to move, or the deadline.
        let moved = async {
            loop {
                match events.recv().await {
                    Ok(v) if v["type"] == "docket" || v["type"] == "fleet" => return,
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => return,
                    Err(_) => std::future::pending::<()>().await,
                }
            }
        };
        if tokio::time::timeout_at(deadline, moved).await.is_err() {
            return ok(json!({ "entries": [], "next": next, "served": served.mark(), "phone_origin": origin, "web": web }));
        }
    }
}

async fn inventory(State(shared): State<Shared>, method: Method, uri: Uri, h: HeaderMap) -> Answer {
    let from = signed(&shared, &method, &uri, &h, b"")?;
    let err = |e: anyhow::Error| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"));
    let (own, served) = {
        let core = shared.lock();
        (core.store.own().to_string(), link::served(&core).map_err(err)?)
    };
    let all = read(&shared, |c| fs::inventory(c, &own)).map_err(err)?;
    let strands: Vec<Value> =
        all.into_iter().filter(|(d, _, _)| served.has_for(d, &from)).map(|(d, len, head)| json!({ "docket": d, "node": own, "len": len, "head": head })).collect();
    ok(json!({ "node": own, "strands": strands }))
}

#[derive(Deserialize)]
struct StrandQ {
    #[serde(default)]
    after: i64,
    #[serde(default)]
    limit: Option<usize>,
}

async fn strand(State(shared): State<Shared>, method: Method, uri: Uri, h: HeaderMap, Path((docket, node)): Path<(String, String)>, Query(q): Query<StrandQ>) -> Answer {
    let from = signed(&shared, &method, &uri, &h, b"")?;
    let err = |e: anyhow::Error| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"));
    let (own, served) = {
        let core = shared.lock();
        (core.store.own().to_string(), link::served(&core).map_err(err)?)
    };
    if node != own || !served.has_for(&docket, &from) {
        return Err(fail(StatusCode::NOT_FOUND, format!("{node}'s strand of {docket} isn't served here")));
    }
    let limit = q.limit.unwrap_or(500).clamp(1, crate::store::BATCH_MAX);
    let entries = read(&shared, |c| fs::strand_after(c, &docket, &node, q.after.max(0), limit)).map_err(err)?;
    ok(json!({ "entries": entries }))
}

async fn blob(State(shared): State<Shared>, method: Method, uri: Uri, h: HeaderMap, Path(hex): Path<String>) -> Answer {
    let from = signed(&shared, &method, &uri, &h, b"")?;
    let err = |e: anyhow::Error| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"));
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) {
        return Err(fail(StatusCode::BAD_REQUEST, "a file is named by its sha256, in hex"));
    }
    let (own, served) = {
        let core = shared.lock();
        (core.store.own().to_string(), link::served(&core).map_err(err)?)
    };
    let dockets = read(&shared, |c| fs::blob_dockets(c, &own, &hex)).map_err(err)?;
    if !dockets.iter().any(|d| served.has_for(d, &from)) {
        return Err(fail(StatusCode::NOT_FOUND, "no served entry names that file"));
    }
    // Read off the hub's lock: a file can be 25 MB.
    let bytes = read(&shared, |c| Ok(c.query_row("SELECT bytes FROM blobs WHERE digest = ?1", [&hex], |r| r.get::<_, Vec<u8>>(0)).optional()?)).map_err(err)?;
    match bytes {
        Some(b) => Ok(([(header::CONTENT_TYPE, "application/octet-stream")], b).into_response()),
        None => Err(fail(StatusCode::NOT_FOUND, "this hub doesn't have that file")),
    }
}

/// A note on one of this hub's dockets, or a message to one of its panes,
/// from a peer, written here now: the peer never writes this hub's record.
async fn message(State(shared): State<Shared>, method: Method, uri: Uri, h: HeaderMap, body: Bytes) -> Answer {
    let from = signed(&shared, &method, &uri, &h, &body)?;
    let req: Value = serde_json::from_slice(&body).map_err(|_| fail(StatusCode::BAD_REQUEST, "not JSON"))?;
    let text = req["body"].as_str().unwrap_or_default().trim();
    if text.is_empty() || text.len() > 64 << 10 {
        return Err(fail(StatusCode::BAD_REQUEST, "a note of 1 byte to 64 KB"));
    }
    // Typed into a pane, or shown: nothing in it that doesn't show.
    if !crate::approve::plain(Some(text)) || !req["subject"].as_str().is_none_or(|s| crate::approve::plain(Some(s))) {
        return Err(fail(StatusCode::BAD_REQUEST, "That message has characters in it that don't show. Nothing was sent."));
    }
    let mut core = shared.lock();
    match req["kind"].as_str().unwrap_or_default() {
        "note" => {
            let docket = req["docket"].as_str().unwrap_or_default();
            // Only a docket this hub writes now (its own, or one whose pen
            // it holds), and only what the peer can see: one this hub serves it.
            if !crate::fleet::is_fleet(docket) || !core.writable(docket) {
                return Err(fail(StatusCode::NOT_FOUND, format!("nothing at {docket} is served here")));
            }
            if core.store.state(docket).ok().flatten().is_none() || !link::served(&core).is_ok_and(|s| s.has_for(docket, &from)) {
                return Err(fail(StatusCode::NOT_FOUND, format!("nothing at {docket} is served here")));
            }
            // Written by this hub, as what it was told: never signed by this
            // Mac's owner key, whoever the peer says wrote it.
            let by = said_by(&req["by"]);
            let body = format!("{text}\n\n({})", by_words(&from, &by));
            let s = core.append(docket, "note", &Who::Hub, Some(body), json!({ "via": from, "by": by })).map_err(|e| fail(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
            ok(json!({ "docket": docket, "seq": s.seq, "id": s.id }))
        }
        "message" => {
            typed_by_ok(&mut core, &from)?;
            let to = req["to"].as_str().unwrap_or_default();
            if to.is_empty() || to.len() > 200 {
                return Err(fail(StatusCode::BAD_REQUEST, "a message names who it's to"));
            }
            // A pane of this Mac's by name, or the agents on one of its
            // dockets (`@S-3`): never you (`me`), nor another Mac's address.
            let to_ok = match to.strip_prefix('@') {
                Some(d) => crate::fleet::is_fleet(d) && core.writable(d),
                None => to != "me" && !to.contains(['/', ':', '@']) && !to.chars().any(char::is_control),
            };
            if !to_ok {
                return Err(fail(StatusCode::FORBIDDEN, format!("a peer's message goes to a pane or a docket of this Mac's, not {to:?}")));
            }
            // It's written on a docket (the one named, or the pane's): only
            // one served to the peer, and the same answer for one that isn't
            // as for one that doesn't exist.
            let served = link::served(&core).map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
            // A pane that isn't on a docket, or no such pane, answers the
            // same as an unserved docket: a peer can't learn pane names.
            let lands = match to.strip_prefix('@') {
                Some(d) => Some(d.to_string()),
                None => crate::messages::resolve(&core, to, None).ok().and_then(|p| crate::agents::docket_of(&core, &p.block_id.clone())),
            };
            if !lands.is_some_and(|d| served.has_for(&d, &from) && core.writable(&d) && core.store.state(&d).ok().flatten().is_some()) {
                return Err(fail(StatusCode::NOT_FOUND, format!("nothing at {to} is served here")));
            }
            // Written by this hub, as what it was told: never from you (`me`),
            // so nothing a peer sends is signed by this Mac's owner key. From
            // the other Mac (`fleet:<node>`), so a reply goes back there.
            let by = said_by(&req["by"]);
            let subject = req["subject"].as_str().filter(|s| s.len() <= 200).map(|s| s.to_string());
            let m = crate::messages::send(&mut core, &peer_caller(&from, &req["from"]), to, subject, &format!("{text}\n\n({})", by_words(&from, &by)), Vec::new())
                .map_err(|e| fail(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
            ok(json!({ "n": m.id, "entry": m.entry }))
        }
        // A reply to a message one of this hub's panes (or you) sent the
        // peer, naming the entry the peer wrote of it: it goes to who sent
        // that, and nowhere else. Anything else answers as nothing here.
        "reply" => {
            let entry = req["in_reply_to"].as_str().filter(|e| e.len() <= 80 && e.starts_with("sha256:") && e[7..].bytes().all(|b| b.is_ascii_hexdigit())).unwrap_or_default();
            let nothing = || fail(StatusCode::NOT_FOUND, "nothing that message answers is here");
            let (addr, block, sent_on) =
                fs::sent_get(core.store.conn(), &from, entry, link::now_ms()).map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?.ok_or_else(nothing)?;
            // The pane that sent it, if it's still open; or you.
            let to = match &block {
                // Still an agent's pane: never typed into a shell it left.
                // On a docket served to the peer now, as a message's must be.
                Some(b) if core.mirror.panes.get(b).is_some_and(|p| p.is_agent()) => {
                    let served = link::served(&core).map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
                    // And on the docket it sent it from: a pane that's another
                    // docket's agent now never gets the reply.
                    let on = crate::agents::docket_of(&core, b);
                    if on.is_none() || on != sent_on || !on.is_some_and(|d| served.has_for(&d, &from) && core.store.state(&d).ok().flatten().is_some()) {
                        return Err(fail(StatusCode::NOT_FOUND, "the pane that sent that message isn't open now"));
                    }
                    b.clone()
                }
                Some(_) => return Err(fail(StatusCode::NOT_FOUND, "the pane that sent that message isn't open now")),
                None if addr == crate::messages::ME => addr.clone(),
                None => return Err(nothing()),
            };
            typed_by_ok(&mut core, &from)?;
            if !fs::sent_reply(core.store.conn(), &from, entry).map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))? {
                return Err(fail(StatusCode::TOO_MANY_REQUESTS, format!("that message had its {} replies already: send a new message to go on", fs::REPLIES_PER_MESSAGE)));
            }
            let by = said_by(&req["by"]);
            let subject = req["subject"].as_str().filter(|s| s.len() <= 200).map(|s| if s.starts_with("Re: ") { s.to_string() } else { format!("Re: {s}") });
            let m = crate::messages::send(
                &mut core,
                &peer_caller(&from, &req["from"]),
                &to,
                subject,
                &format!("{text}\n\n({}, replying to your message)", by_words(&from, &by)),
                Vec::new(),
            )
            .map_err(|e| fail(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
            say!("fleet: {from} replied to a message sent from this Mac");
            ok(json!({ "n": m.id, "entry": m.entry }))
        }
        other => Err(fail(StatusCode::BAD_REQUEST, format!("a message of kind {other:?}: note, message or reply"))),
    }
}

/// The most messages and replies a peer has typed into this Mac's panes in
/// a minute.
const TYPED_PER_MINUTE: usize = 20;

/// Whether `from` may have one more message or reply typed into a pane here
/// now, counted when it may.
fn typed_by_ok(core: &mut crate::hub::Core, from: &str) -> std::result::Result<(), Bad> {
    let q = core.link.typed_by.entry(from.to_string()).or_default();
    while q.front().is_some_and(|t| t.elapsed() > std::time::Duration::from_secs(60)) {
        q.pop_front();
    }
    if q.len() >= TYPED_PER_MINUTE {
        return Err(fail(StatusCode::TOO_MANY_REQUESTS, format!("{from} sent {TYPED_PER_MINUTE} messages in a minute already: try again in a minute")));
    }
    q.push_back(std::time::Instant::now());
    Ok(())
}

/// Who a message from a peer is from, here: the peer's hub (`fleet:<node>`,
/// so a reply goes back to it), with the sender's address as the peer says
/// it, for show only (`studio/fleet/agent`).
fn peer_caller(node: &str, label: &Value) -> crate::messages::Caller {
    let label = label
        .as_str()
        .filter(|l| !l.is_empty() && l.len() <= 120 && !l.chars().any(|c| c.is_control() || crate::approve::hidden(c) || c == '@'))
        .map(|l| if l == crate::messages::ME { "you" } else { l })
        .unwrap_or("someone");
    crate::messages::Caller { addr: format!("{node}/{label}"), block: Some(format!("{}{node}", crate::messages::FLEET_FROM)), session: None, who: Who::Hub }
}

/// Who a peer says wrote a note or message it forwards: a person, or an
/// agent and its app. Its word only: kept in the entry's data and said in
/// its text, never taken as an actor here.
fn said_by(v: &Value) -> Value {
    match v["type"].as_str() {
        Some("agent") => {
            let app = v["app"].as_str().filter(|a| !a.is_empty() && a.len() <= 40 && a.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')).unwrap_or("agent");
            json!({ "type": "agent", "app": app })
        }
        Some("person") => json!({ "type": "person" }),
        // What it didn't say, or said in a way this hub doesn't know.
        _ => json!({ "type": "unknown" }),
    }
}

#[cfg(test)]
#[test]
fn who_a_peer_says_sent_it_is_unknown_unless_it_says() {
    assert_eq!(said_by(&json!({ "type": "person" })), json!({ "type": "person" }));
    assert_eq!(said_by(&json!({ "type": "agent", "app": "claude-code\u{202E}" })), json!({ "type": "agent", "app": "agent" }));
    for v in [Value::Null, json!({}), json!({ "type": "root" }), json!("person")] {
        assert_eq!(said_by(&v), json!({ "type": "unknown" }), "{v}");
    }
    assert_eq!(by_words("mbp", &json!({ "type": "unknown" })), "from mbp, which didn't say who");
}

fn by_words(node: &str, by: &Value) -> String {
    match by["type"].as_str() {
        Some("agent") => format!("from an agent ({}) on {node}", by["app"].as_str().unwrap_or("agent")),
        Some("person") => format!("from you, on {node}"),
        _ => format!("from {node}, which didn't say who"),
    }
}

/// Who wrote what this hub forwards to a peer, as it says: an agent's pane,
/// or you.
pub fn by_of(core: &crate::hub::Core, block: Option<&str>) -> Value {
    match block.and_then(|b| core.mirror.panes.get(b)).filter(|p| p.is_agent()) {
        Some(p) => json!({ "type": "agent", "app": p.app().unwrap_or("agent") }),
        None => json!({ "type": "person" }),
    }
}

fn paired(r: anyhow::Result<(String, String)>) -> Answer {
    match r {
        Ok((body, mac)) => Ok(([(header::CONTENT_TYPE, "application/json".to_string()), (header::HeaderName::from_static("x-wh-pair"), mac)], body).into_response()),
        Err(e) => Err(fail(StatusCode::FORBIDDEN, format!("{e:#}"))),
    }
}

async fn pair_keys(State(shared): State<Shared>, uri: Uri, h: HeaderMap, body: Bytes) -> Answer {
    let mac = h.get("x-wh-pair").and_then(|v| v.to_str().ok());
    paired(link::pair_keys(&mut shared.lock(), uri.path(), &body, mac))
}

async fn pair_log(State(shared): State<Shared>, uri: Uri, h: HeaderMap, body: Bytes) -> Answer {
    let mac = h.get("x-wh-pair").and_then(|v| v.to_str().ok());
    paired(link::pair_log(&mut shared.lock(), uri.path(), &body, mac))
}

// ---- the owner's ----

fn bad(e: anyhow::Error) -> Bad {
    fail(StatusCode::BAD_REQUEST, format!("{e:#}"))
}

#[derive(Deserialize)]
struct InitReq {
    name: String,
}

async fn init(State(shared): State<Shared>, axum::Json(req): axum::Json<InitReq>) -> Answer {
    link::init(&mut shared.lock(), &req.name).map_err(bad).and_then(ok)
}

#[derive(Deserialize)]
struct JoinReq {
    url: String,
}

async fn join(State(shared): State<Shared>, axum::Json(req): axum::Json<JoinReq>) -> Answer {
    link::join(&mut shared.lock(), &req.url).map_err(bad).and_then(ok)
}

#[derive(Deserialize)]
struct FetchReq {
    node: String,
    prefix: String,
    code: String,
}

async fn add_fetch(State(shared): State<Shared>, axum::Json(req): axum::Json<FetchReq>) -> Answer {
    link::add_fetch(&shared, &req.node, &req.prefix, &req.code).await.map_err(bad).and_then(ok)
}

#[derive(Deserialize)]
struct AddReq {
    code: String,
    fingerprint: String,
    url: String,
}

async fn add(State(shared): State<Shared>, axum::Json(req): axum::Json<AddReq>) -> Answer {
    link::add_commit(&shared, &req.code, &req.fingerprint, &req.url).await.map_err(bad).and_then(ok)
}

#[derive(Deserialize)]
struct LeaveReq {
    #[serde(default)]
    drop: bool,
}

async fn leave(State(shared): State<Shared>, axum::Json(req): axum::Json<LeaveReq>) -> Answer {
    link::leave(&mut shared.lock(), req.drop).map_err(bad).and_then(ok)
}

#[derive(Deserialize)]
struct RevokeReq {
    node: String,
    #[serde(default)]
    reason: String,
    /// Only say what it would do.
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    block: Option<String>,
}

/// Revoke a node on the fleet log: yours, never an agent's.
async fn revoke(State(shared): State<Shared>, axum::Json(req): axum::Json<RevokeReq>) -> Answer {
    let mut core = shared.lock();
    if by_of(&core, req.block.as_deref())["type"] == "agent" || req.block.as_deref().is_some_and(|b| core.agents.by_block.contains_key(b)) {
        return Err(fail(StatusCode::FORBIDDEN, "a person revokes a Mac: from a shell that isn't an agent's"));
    }
    if req.dry_run {
        return link::revoke_plan(&core, &req.node).map_err(bad).and_then(ok);
    }
    link::revoke_node(&mut core, &req.node, &req.reason).map_err(bad).and_then(ok)
}

#[derive(Deserialize)]
struct FollowReq {
    docket: String,
    node: String,
}

async fn follow_again(State(shared): State<Shared>, axum::Json(req): axum::Json<FollowReq>) -> Answer {
    let mut core = shared.lock();
    let was = fs::unhalt(core.store.conn(), &req.docket, &req.node).map_err(bad)?;
    if !was {
        return Err(fail(StatusCode::NOT_FOUND, format!("{}'s strand of {} isn't stopped", req.node, req.docket)));
    }
    // From its inventory: the strand is compared again from what's held.
    core.link.repair.insert(req.node.clone());
    core.link.restart();
    ok(json!({ "following": true }))
}

#[derive(Deserialize)]
struct ReplyThere {
    docket: String,
    entry: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    choice: Option<String>,
    #[serde(default)]
    nonce: Option<String>,
}

/// Answer another Mac's agent's message to you, from here: sent to that
/// Mac's hub now, which writes it (`reply_to_you` there). Only for a docket
/// of the other Mac's; never queued.
async fn reply_there(State(shared): State<Shared>, axum::Json(req): axum::Json<ReplyThere>) -> Answer {
    if req.body.trim().is_empty() && req.choice.is_none() {
        return Err(fail(StatusCode::BAD_REQUEST, "an empty reply"));
    }
    let payload = json!({ "entry": req.entry, "body": req.body, "choice": req.choice, "nonce": req.nonce });
    let Some(r) = answer::forward(&shared, &req.docket, "reply", payload).await else {
        return Err(fail(StatusCode::BAD_REQUEST, format!("{} is this Mac's: answer its messages with wh reply", req.docket)));
    };
    let v = r.map_err(|(s, m)| fail(s, m))?;
    let home = {
        let core = shared.lock();
        core.pen_away(&req.docket)
    };
    if let Some(home) = home {
        super::presence::answered(&mut shared.lock(), &home, &req.entry);
    }
    ok(v)
}

#[derive(Deserialize)]
struct HandoverQ {
    #[serde(default)]
    repos: Option<String>,
    #[serde(default)]
    teams: Option<String>,
}

/// A peer asks for this Mac's hand-over of a controller, to turn it on
/// there (`fleet::controllers`): the facts (whether it's on here, what's in
/// flight, what the peer doesn't cover), and its working state for the
/// repos the peer names, only when it's off here and drained. Reads only.
async fn controller_handover(State(shared): State<Shared>, Path(name): Path<String>, method: Method, uri: Uri, h: HeaderMap, Query(q): Query<HandoverQ>) -> Answer {
    use super::controllers as ctl;
    signed(&shared, &method, &uri, &h, b"")?;
    let c = ctl::Ctl::parse(&name).ok_or_else(|| fail(StatusCode::NOT_FOUND, "no such controller"))?;
    let repos = ctl::read_list(q.repos.as_deref(), ctl::repo_ok).map_err(|e| fail(StatusCode::BAD_REQUEST, format!("repos: {e:#}")))?;
    let teams = ctl::read_list(q.teams.as_deref(), ctl::team_ok).map_err(|e| fail(StatusCode::BAD_REQUEST, format!("teams: {e:#}")))?;
    // Its config read now, so what it reviews counts even while it's off.
    match c {
        ctl::Ctl::Review => {
            let _ = crate::review::config(&shared);
        }
        ctl::Ctl::Build => {
            let _ = crate::build::config(&shared);
        }
    }
    let core = shared.lock();
    ctl::handover(&core, c, &repos, &teams).map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))).and_then(ok)
}

/// The peer took this Mac's hand-over: each review it took says so here.
async fn controller_taken(State(shared): State<Shared>, Path(name): Path<String>, method: Method, uri: Uri, h: HeaderMap, body: Bytes) -> Answer {
    use super::controllers as ctl;
    let from = signed(&shared, &method, &uri, &h, &body)?;
    let c = ctl::Ctl::parse(&name).ok_or_else(|| fail(StatusCode::NOT_FOUND, "no such controller"))?;
    let req: Value = serde_json::from_slice(&body).map_err(|_| fail(StatusCode::BAD_REQUEST, "not JSON"))?;
    let keys: Vec<String> = req["keys"]
        .as_array()
        .filter(|a| a.len() <= ctl::MAX_ROWS)
        .ok_or_else(|| fail(StatusCode::BAD_REQUEST, format!("keys: a list of at most {}", ctl::MAX_ROWS)))?
        .iter()
        .map(|k| k.as_str().filter(|k| crate::review::pr::parse_key(k).is_some_and(|(r, _)| ctl::repo_ok(&r))).map(str::to_string))
        .collect::<Option<_>>()
        .ok_or_else(|| fail(StatusCode::BAD_REQUEST, "a key isn't owner/name#N"))?;
    let mut core = shared.lock();
    let n = ctl::taken(&mut core, c, &from, &keys).map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    ok(json!({ "noted": n }))
}

/// Where each controller runs, whether it's held, and whether moving it
/// here is safe now: `wh fleet controllers`.
async fn controllers_status(State(shared): State<Shared>) -> Answer {
    ok(super::controllers::status(&shared).await)
}

/// This Mac's open dockets by repo, and what's served: to choose `fleet.serve`.
async fn repos(State(shared): State<Shared>) -> Answer {
    link::learn_repos(&shared).await;
    link::repos(&shared.lock()).map(ok).map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?
}

/// A peer's call about a pen: `ask` or `offer` (`fleet::pen`).
async fn pen(State(shared): State<Shared>, method: Method, uri: Uri, h: HeaderMap, body: Bytes) -> Answer {
    let from = signed(&shared, &method, &uri, &h, &body)?;
    let req: Value = serde_json::from_slice(&body).map_err(|_| fail(StatusCode::BAD_REQUEST, "not JSON"))?;
    let step = {
        let mut core = shared.lock();
        super::pen::from_peer(&mut core, &from, &req).map_err(|(s, m)| fail(s, m))?
    };
    match step {
        super::pen::Step::Answer(v) => ok(v),
        super::pen::Step::Hand(docket) => ok(super::pen::hand_to(&shared, &docket, &from).await.map_err(|(s, m)| fail(s, m))?),
    }
}

/// The work a docket's pen handed to the peer asking (`fleet::work`): its
/// bundle, only to the node this hub's last pen entry on it names, and
/// only the one that entry's hash names. Anything else is not there.
async fn pen_work(State(shared): State<Shared>, Path(docket): Path<String>, method: Method, uri: Uri, h: HeaderMap, body: Bytes) -> Answer {
    let from = signed(&shared, &method, &uri, &h, &body)?;
    let nothing = || fail(StatusCode::NOT_FOUND, "no work handed over here");
    let file = {
        let core = shared.lock();
        super::work::handed(&core, &docket, &from).ok_or_else(nothing)?
    };
    let bytes = tokio::task::spawn_blocking(move || super::work::read_handed(&file)).await.map_err(|_| nothing())?.ok_or_else(nothing)?;
    Ok(([(header::CONTENT_TYPE, "application/octet-stream")], bytes).into_response())
}

async fn sync(State(shared): State<Shared>) -> Answer {
    shared.lock().link.restart();
    ok(json!({ "ok": true }))
}

/// A note or message for a peer, sent to it now: it writes it, on its own
/// record, or says no. Never queued: asleep, it fails, plainly. Each is
/// counted, with what became of it.
pub async fn send_live(shared: &Shared, home: &str, docket: &str, kind: &str, payload: Value) -> std::result::Result<Value, (StatusCode, String)> {
    let r = super::follow::call(shared, home, "POST", "/fleet/v1/messages", Some(&payload)).await;
    let outcome = match &r {
        Ok(_) => "sent",
        Err(e) if e.downcast_ref::<super::follow::Asleep>().is_some() => "asleep",
        // Taken, then no answer: it may have been written.
        Err(e) if e.downcast_ref::<super::follow::NoAnswer>().is_some() => "unknown",
        Err(_) => "refused",
    };
    let _ = fs::count_write(shared.lock().store.conn(), docket, home, kind, "live", outcome);
    r.map_err(|e| match outcome {
        "asleep" => {
            let asleep = super::presence::asleep_words(&shared.lock(), home);
            (StatusCode::SERVICE_UNAVAILABLE, format!("{asleep}: the {kind} wasn't sent. Try again when it's awake, or leave it on one of this Mac's dockets"))
        }
        "unknown" => (StatusCode::GATEWAY_TIMEOUT, format!("{e:#}: look at the other Mac's record before sending the {kind} again")),
        _ => (StatusCode::BAD_GATEWAY, format!("{e:#}")),
    })
}
