//! The agent's `wh` by token (docs/fleet-v2.md §3.12, §9.6, §10.7): run
//! tokens, their claim, and `/agent/v1/*` on the control plane.
//!
//! - **Run tokens (§3.12).** A remote worker's Activate says `token: true`
//!   (`admit::activate`). Once it consumed the activation, the worker claims
//!   the token, once: `POST /worker/v1/tokens/claim {activation}` gives the
//!   secret, and a second claim gets 410 `gone`. Only the secret's SHA-256
//!   is kept (`exec_tokens.hash`). A token lasts 12 hours, renewed while its
//!   binding lives; it's revoked when its binding's generation moves on or
//!   its attempt ends.
//! - **`/agent/v1/*` (§9.6).** Each route needs its `AgentGrant`. The
//!   token's docket and binding scope every request: a docket named in a
//!   body is never read. A request through a worker's local endpoint is
//!   signed as that worker too, and its token must be for a run on that
//!   worker. There's no route to approve, deny, pick, change Settings, pass
//!   a pen, start, cancel or publish.
//! - The agent is a remote binding's (`control::live::Agent`): its own
//!   words go on the record as the agent, its messages are threaded on its
//!   docket, and its checks are `reported`, never witnessed.

// The API's own error body (§3.5) is answered as it is: it isn't boxed.
#![allow(clippy::result_large_err)]

use anyhow::Result;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Extension, Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Digest as _;
use std::collections::BTreeSet;
use std::time::Duration;

use super::accept::api_error;
use super::live::{self, Agent};
use super::store as cs;
use crate::execution::codes::{ApiError, ErrorCode};
use crate::execution::ids::{ActivationId, TokenId, WorkerId};
use crate::execution::spec::{AgentGrant, RUN_TOKEN_PREFIX, RunScope};
use crate::execution::state::AttemptPhase;
use crate::hub::{Shared, Who};

/// How long a token lasts, unless it's renewed (§10.8).
pub const TOKEN_TTL_SECS: i64 = 12 * 3600;
/// A token used, or swept, with less than this left is renewed.
const RENEW_UNDER_SECS: i64 = 6 * 3600;
/// The largest request an agent sends: `wh attach`'s file, as base64.
pub const BODY_MAX: usize = crate::artifacts::MAX * 4 / 3 + (1 << 20);

// ---- tokens (§3.12) ----------------------------------------------------------------------

/// A new run token's secret: `whrun1_` and 43 characters of unpadded
/// base64url (32 random bytes).
pub fn new_secret() -> String {
    use base64::Engine;
    format!("{RUN_TOKEN_PREFIX}{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(crate::record::keys::random32()))
}

/// What's kept of a secret: its SHA-256, as lowercase hex.
pub fn hash(secret: &str) -> String {
    crate::record::hex::encode(&sha2::Sha256::digest(secret.as_bytes()))
}

/// Whether `s` looks like a run token's secret at all.
pub fn is_secret(s: &str) -> bool {
    s.strip_prefix(RUN_TOKEN_PREFIX).is_some_and(|r| r.len() == 43 && r.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
}

/// A claimed token, as the claim's reply carries it (§10.1).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Claimed {
    pub token: TokenId,
    pub secret: String,
    pub expires_at: String,
    pub scope: RunScope,
}

/// Every grant a run token carries in M2: all of `AgentGrant`'s.
pub fn grants() -> BTreeSet<AgentGrant> {
    use AgentGrant::*;
    [Brief, Recall, Remember, Note, Send, Reply, Wait, Attach, Images, Hook, Share, Checks].into_iter().collect()
}

/// `POST /worker/v1/tokens/claim` (§10.7 step 1): the token for the binding
/// an activation was issued for, made now, once. The activation must be
/// issued or consumed, for an attempt `worker` holds that hasn't ended. A
/// second claim, from anyone, is 410 `gone`: the secret is never shown
/// twice, and only its hash is kept.
pub fn claim(c: &Connection, worker: WorkerId, activation: ActivationId) -> Result<std::result::Result<Claimed, ApiError>> {
    let Some((binding, state)) = cs::activation(c, activation)? else {
        return Ok(Err(api_error(ErrorCode::NotFound, "No activation has that ID.")));
    };
    if !matches!(state.as_str(), "issued" | "consumed") {
        return Ok(Err(api_error(ErrorCode::Gone, "That activation was refused or fenced: it has no token.")));
    }
    let Some(b) = cs::binding(c, binding)? else { return Ok(Err(api_error(ErrorCode::NotFound, "That activation's binding is gone."))) };
    let Some(a) = cs::attempt(c, b.attempt_ref())? else { return Ok(Err(api_error(ErrorCode::NotFound, "That activation's attempt is gone."))) };
    if a.worker_id != Some(worker) || b.worker_id != worker {
        return Ok(Err(api_error(ErrorCode::Forbidden, "That activation is another worker's.")));
    }
    if a.phase == AttemptPhase::Ended {
        return Ok(Err(api_error(ErrorCode::Gone, "That attempt ended: it has no token.")));
    }
    let claimed: bool = c.query_row("SELECT EXISTS (SELECT 1 FROM exec_tokens WHERE binding_id = ?1)", [binding.hex()], |r| r.get(0))?;
    if claimed {
        return Ok(Err(api_error(ErrorCode::Gone, "This activation's token was claimed already.")));
    }
    let Some(run) = cs::run(c, b.run_id)? else { return Ok(Err(api_error(ErrorCode::NotFound, "That activation's run is gone."))) };
    let secret = new_secret();
    let token = TokenId(cs::new_id());
    let expires_at = crate::time::ms_ago(-TOKEN_TTL_SECS);
    let scope = RunScope {
        run: run.run_id,
        attempt: a.n,
        docket: run.docket.clone(),
        role: run.role_kind,
        binding,
        generation: b.generation,
        grants: grants(),
        expires_at: expires_at.clone(),
    };
    c.execute(
        "INSERT INTO exec_tokens (token_id, hash, run_id, n, binding_id, generation, scope, expires_at, claimed_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![token.hex(), hash(&secret), run.run_id.hex(), a.n, binding.hex(), b.generation, serde_json::to_string(&scope)?, expires_at, crate::time::now_ms()],
    )?;
    Ok(Ok(Claimed { token, secret, expires_at, scope }))
}

/// A token that checked: whose agent, and what it may do.
#[derive(Clone, Debug)]
pub struct Ctx {
    pub token: TokenId,
    pub scope: RunScope,
    pub agent: Agent,
    /// The worker it came through, when it was signed by one.
    pub via: Option<WorkerId>,
}

impl Ctx {
    fn may(&self, g: AgentGrant) -> std::result::Result<(), ApiError> {
        if self.scope.grants.contains(&g) { Ok(()) } else { Err(api_error(ErrorCode::Forbidden, format!("This run's token doesn't let it {}.", cs::word(&g)))) }
    }
}

fn refused(msg: &str) -> ApiError {
    api_error(ErrorCode::Unauthenticated, msg)
}

/// §10.2's managed-agent row: `exec_tokens` by hash, not revoked, not
/// expired, its binding's generation current and its attempt not ended
/// (either revokes it now). Through a worker (`via`), the token must be
/// for a run on that worker. One with less than `RENEW_UNDER_SECS` left is
/// renewed, as its binding lives.
pub fn check(c: &Connection, secret: &str, via: Option<WorkerId>) -> Result<std::result::Result<Ctx, ApiError>> {
    if !is_secret(secret) {
        return Ok(Err(refused("That isn't a run token.")));
    }
    let row: Option<(String, String, u32, String, String, Option<String>)> = c
        .query_row("SELECT token_id, binding_id, generation, scope, expires_at, revoked_at FROM exec_tokens WHERE hash = ?1", [hash(secret)], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        })
        .optional()?;
    let Some((token, binding, generation, scope, expires_at, revoked_at)) = row else { return Ok(Err(refused("This run token isn't known here."))) };
    let token = TokenId::parse(&token)?;
    if revoked_at.is_some() {
        return Ok(Err(refused("This run token was revoked: its run ended, or its agent's session moved on.")));
    }
    let now = crate::time::now_ms();
    if expires_at < now {
        return Ok(Err(refused("This run token expired.")));
    }
    let binding = crate::execution::ids::BindingId::parse(&binding)?;
    let b = cs::binding(c, binding)?;
    let agent = live::agent(c, binding)?;
    let (Some(b), Some(agent)) = (b, agent) else {
        revoke(c, token, &now)?;
        return Ok(Err(refused("This run token's binding is gone.")));
    };
    if b.generation != generation || b.state == crate::execution::binding::BindingState::Released || !agent.live() {
        revoke(c, token, &now)?;
        return Ok(Err(refused("This run token was revoked: its run ended, or its agent's session moved on.")));
    }
    if via.is_some_and(|w| w != agent.worker) {
        return Ok(Err(api_error(ErrorCode::Forbidden, "This run token is for a run on another worker.")));
    }
    let scope: RunScope = serde_json::from_str(&scope)?;
    if expires_at < crate::time::ms_ago(-RENEW_UNDER_SECS) {
        c.execute("UPDATE exec_tokens SET expires_at = ?2 WHERE token_id = ?1", params![token.hex(), crate::time::ms_ago(-TOKEN_TTL_SECS)])?;
    }
    Ok(Ok(Ctx { token, scope, agent, via }))
}

fn revoke(c: &Connection, token: TokenId, at: &str) -> Result<()> {
    c.execute("UPDATE exec_tokens SET revoked_at = ?2 WHERE token_id = ?1 AND revoked_at IS NULL", params![token.hex(), at])?;
    Ok(())
}

/// The sweep: tokens whose attempt ended, or whose binding's generation
/// moved on or was released, are revoked; the rest are renewed while their
/// worker is in touch (its binding lives). Returns (revoked, renewed).
pub fn sweep(c: &Connection, reachable: impl Fn(WorkerId) -> bool) -> Result<(usize, usize)> {
    let mut st = c.prepare(
        "SELECT t.token_id, t.generation, t.expires_at, b.generation, b.state, b.worker_id, a.phase FROM exec_tokens t
         LEFT JOIN exec_bindings b ON b.binding_id = t.binding_id
         LEFT JOIN exec_attempts a ON a.run_id = t.run_id AND a.n = t.n
         WHERE t.revoked_at IS NULL",
    )?;
    #[allow(clippy::type_complexity)]
    let rows: Vec<(String, u32, String, Option<u32>, Option<String>, Option<String>, Option<String>)> =
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))?.collect::<rusqlite::Result<_>>()?;
    let now = crate::time::now_ms();
    let (mut revoked, mut renewed) = (0, 0);
    for (token, generation, expires_at, bgen, bstate, worker, phase) in rows {
        let token = TokenId::parse(&token)?;
        let ended = phase.as_deref().is_none_or(|p| p == "ended") || bstate.as_deref().is_none_or(|s| s == "released") || bgen != Some(generation);
        if ended {
            revoke(c, token, &now)?;
            revoked += 1;
            continue;
        }
        let near = expires_at < crate::time::ms_ago(-RENEW_UNDER_SECS);
        if near && expires_at >= now && worker.as_deref().and_then(|w| WorkerId::parse(w).ok()).is_some_and(&reachable) {
            c.execute("UPDATE exec_tokens SET expires_at = ?2 WHERE token_id = ?1", params![token.hex(), crate::time::ms_ago(-TOKEN_TTL_SECS)])?;
            renewed += 1;
        }
    }
    Ok((revoked, renewed))
}

/// The token sweep, supervised in `serve`: once a minute.
pub async fn run(shared: Shared) {
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        let core = shared.lock();
        let links = core.workers.clone();
        let stale = Duration::from_millis(u64::from(crate::execution::wire::Tuning::default().stale_after_ms));
        if let Err(e) = sweep(core.store.conn(), |w| links.since(w) < stale) {
            say!("run tokens: the sweep failed: {e:#}");
        }
    }
}

// ---- the routes (§9.6) ---------------------------------------------------------------------

/// The paths under `/agent/v1/`: what the tailnet listener and the site
/// check let through to this module's own authentication.
pub fn is_route(path: &str) -> bool {
    path.starts_with("/agent/v1/")
}

pub fn routes(shared: Shared) -> Router<Shared> {
    Router::new()
        .route("/agent/v1/brief", get(brief))
        .route("/agent/v1/recall", post(recall))
        .route("/agent/v1/memory", post(memory))
        .route("/agent/v1/note", post(note))
        .route("/agent/v1/messages", post(send))
        .route("/agent/v1/messages/wait", get(wait))
        .route("/agent/v1/messages/{n}/reply", post(reply))
        .route("/agent/v1/artifacts", post(attach))
        .route("/agent/v1/images", get(images))
        .route("/agent/v1/images/{digest}", get(image))
        .route("/agent/v1/hook", post(hook))
        .route("/agent/v1/share", post(share))
        .route("/agent/v1/share/{message}", get(share_state))
        .route("/agent/v1/share/{message}/down", post(share_down))
        .route("/agent/v1/checks", post(checks))
        .route_layer(axum::middleware::from_fn_with_state(shared, auth))
        // Nothing else is here: no approve, deny, pick, Settings, pen,
        // start, cancel or publish, and never the web app's page.
        .route("/agent/v1/{*rest}", axum::routing::any(not_here))
        .layer(DefaultBodyLimit::max(BODY_MAX))
}

async fn not_here() -> Response {
    error(api_error(ErrorCode::NotFound, "An agent's token reaches brief, recall, memory, note, messages, artifacts, images, hook, share and checks, and nothing else."))
}

/// `{"error": ApiError}`, with its status (§3.5).
pub fn error(e: ApiError) -> Response {
    let status = StatusCode::from_u16(e.code.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, axum::Json(json!({ "error": e }))).into_response()
}

fn bad(e: anyhow::Error) -> Response {
    error(api_error(ErrorCode::Malformed, format!("{e:#}")))
}

fn failed(e: anyhow::Error) -> Response {
    let e2 = api_error(ErrorCode::Unavailable, "The control plane couldn't do that just now. Try again.");
    say!("agent api ({}): {e:#}", e2.correlation);
    error(e2)
}

/// The bearer token, and a worker's signature when the request came
/// through one: checked before any handler runs. A signed request's body
/// must be the one its `x-wh-content-sha256` names (V14g).
async fn auth(State(shared): State<Shared>, req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let (parts, body) = req.into_parts();
    let bearer = parts.headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")).map(str::trim).map(str::to_string);
    let Some(bearer) = bearer else { return error(refused("An agent's request carries its run token: Authorization: Bearer whrun1_…")) };
    let via = if parts.headers.contains_key("x-wh-worker") {
        match super::worker_api::authenticate(&shared, &parts.method, &parts.uri, &parts.headers) {
            Ok(a) => Some(a),
            Err(d) => return super::worker_api::deny(d),
        }
    } else {
        None
    };
    let bytes = match axum::body::to_bytes(body, BODY_MAX).await {
        Ok(b) => b,
        Err(_) => return error(api_error(ErrorCode::Malformed, "The request's body is too large.")),
    };
    if via.is_some() {
        let named = parts.headers.get(crate::execution::wire::CONTENT_SHA256).and_then(|v| v.to_str().ok()).unwrap_or_default();
        if super::worker_api::body_hash(&bytes) != named {
            return error(api_error(ErrorCode::Malformed, "The body isn't the one its x-wh-content-sha256 names."));
        }
    }
    let ctx = {
        let core = shared.lock();
        check(core.store.conn(), &bearer, via.as_ref().map(|a| a.worker))
    };
    let ctx = match ctx {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => return error(e),
        Err(e) => return failed(e),
    };
    let mut req = axum::extract::Request::from_parts(parts, Body::from(bytes));
    req.extensions_mut().insert(ctx);
    next.run(req).await
}

fn grant(ctx: &Ctx, g: AgentGrant) -> std::result::Result<(), Response> {
    ctx.may(g).map_err(error)
}

/// `GET /agent/v1/brief`: the brief for the token's docket, as its pane
/// reads it (the other agents on it are the others).
async fn brief(State(shared): State<Shared>, Extension(ctx): Extension<Ctx>) -> Response {
    if let Err(r) = grant(&ctx, AgentGrant::Brief) {
        return r;
    }
    let core = shared.lock();
    match crate::brief::brief(&core, &ctx.agent.docket, Some(&ctx.agent.block)) {
        Ok(t) => ([(header::CONTENT_TYPE, "text/markdown; charset=utf-8")], t).into_response(),
        Err(e) => error(api_error(ErrorCode::NotFound, format!("{e:#}"))),
    }
}

#[derive(Deserialize)]
struct RecallReq {
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    id: Option<String>,
    /// The repo, which the agent's `wh` reads from its folder: this control
    /// plane can't see a folder on another Mac.
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    all: bool,
    #[serde(default)]
    mode: Option<String>,
}

/// `POST /agent/v1/recall`: memory, as `wh recall` reads it.
async fn recall(State(shared): State<Shared>, Extension(ctx): Extension<Ctx>, axum::Json(r): axum::Json<RecallReq>) -> Response {
    if let Err(r) = grant(&ctx, AgentGrant::Recall) {
        return r;
    }
    if r.id.is_none() && r.repo.as_deref().is_none_or(|x| x.trim().is_empty()) {
        return error(api_error(ErrorCode::Malformed, "Which repo? Give --repo, or run it in the repo's folder."));
    }
    let req = crate::server::MemoryRecall { query: r.query, id: r.id, repo: r.repo, cwd: None, limit: r.limit, all: r.all, block: None, mode: r.mode };
    match crate::server::memory_recall(State(shared), axum::Json(req)).await {
        Ok(v) => v.into_response(),
        Err((s, axum::Json(v))) => error(api_error(code_of(s), v["error"].as_str().unwrap_or("recall failed"))),
    }
}

fn code_of(s: StatusCode) -> ErrorCode {
    match s.as_u16() {
        404 => ErrorCode::NotFound,
        409 => ErrorCode::InvalidState,
        408 | 503 => ErrorCode::Unavailable,
        s if s >= 500 => ErrorCode::Unavailable,
        _ => ErrorCode::Malformed,
    }
}

/// `POST /agent/v1/memory`: an agent's memory is a proposal, never
/// accepted by an agent (as `/api/memory/accept` refuses a pane).
async fn memory(State(shared): State<Shared>, Extension(ctx): Extension<Ctx>, axum::Json(w): axum::Json<crate::memory::Write>) -> Response {
    if let Err(r) = grant(&ctx, AgentGrant::Remember) {
        return r;
    }
    if !crate::memory::valid_repo(w.repo.trim()) {
        return error(api_error(ErrorCode::Malformed, "Which repo? Give --repo, or run it in the repo's folder."));
    }
    let done = {
        let mut core = shared.lock();
        crate::memory::remember(&mut core, &ctx.agent.who(), w)
    };
    match done {
        Ok(v) => {
            crate::memory_find::warm(shared.clone());
            (StatusCode::OK, axum::Json(v)).into_response()
        }
        Err(e) => bad(e),
    }
}

#[derive(Deserialize)]
struct NoteReq {
    body: String,
}

/// `POST /agent/v1/note`: a note on the token's docket, as the agent.
async fn note(State(shared): State<Shared>, Extension(ctx): Extension<Ctx>, axum::Json(r): axum::Json<NoteReq>) -> Response {
    if let Err(r) = grant(&ctx, AgentGrant::Note) {
        return r;
    }
    let body = r.body.trim();
    if body.is_empty() {
        return error(api_error(ErrorCode::Malformed, "An empty note."));
    }
    let mut core = shared.lock();
    match core.append(&ctx.agent.docket, "note", &ctx.agent.who(), Some(body.to_string()), Value::Null) {
        Ok(s) => (StatusCode::OK, axum::Json(json!({ "seq": s.seq, "id": s.id, "docket": ctx.agent.docket }))).into_response(),
        Err(e) => bad(e),
    }
}

#[derive(Deserialize)]
struct SendReq {
    to: String,
    body: String,
    #[serde(default)]
    subject: Option<String>,
    #[serde(default)]
    options: Vec<String>,
}

/// `POST /agent/v1/messages`: `wh send`, from the agent, threaded on its
/// docket.
async fn send(State(shared): State<Shared>, Extension(ctx): Extension<Ctx>, axum::Json(r): axum::Json<SendReq>) -> Response {
    if let Err(r) = grant(&ctx, AgentGrant::Send) {
        return r;
    }
    let mut core = shared.lock();
    let from = ctx.agent.caller();
    match crate::messages::send_on(&mut core, &from, Some(&ctx.agent.docket), &r.to, r.subject, &r.body, r.options, Value::Null) {
        Ok(m) => (StatusCode::OK, axum::Json(crate::messages::view(&core, &m))).into_response(),
        Err(e) => bad(e),
    }
}

#[derive(Deserialize)]
struct ReplyReq {
    #[serde(default)]
    body: String,
    #[serde(default)]
    choice: Option<String>,
}

/// `POST /agent/v1/messages/{n}/reply`: `wh reply`, to a message to or
/// from the agent.
async fn reply(State(shared): State<Shared>, Extension(ctx): Extension<Ctx>, Path(n): Path<i64>, axum::Json(r): axum::Json<ReplyReq>) -> Response {
    if let Err(r) = grant(&ctx, AgentGrant::Reply) {
        return r;
    }
    let mut core = shared.lock();
    let from = ctx.agent.caller();
    match crate::messages::reply(&mut core, &from, n, &r.body, r.choice.as_deref()) {
        Ok(m) => (StatusCode::OK, axum::Json(crate::messages::view(&core, &m))).into_response(),
        Err(e) => bad(e),
    }
}

#[derive(Deserialize)]
struct WaitQ {
    #[serde(default)]
    thread: Option<i64>,
    #[serde(default)]
    timeout: Option<u64>,
}

/// `GET /agent/v1/messages/wait`: `wh wait`, for a message to the agent
/// (or a reply in one thread), up to a timeout.
async fn wait(State(shared): State<Shared>, Extension(ctx): Extension<Ctx>, Query(q): Query<WaitQ>) -> Response {
    if let Err(r) = grant(&ctx, AgentGrant::Wait) {
        return r;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(q.timeout.unwrap_or(300).min(900));
    let mut rx = shared.lock().events.subscribe();
    let who = ctx.agent.caller();
    loop {
        {
            let mut core = shared.lock();
            let pending = crate::messages::inbox(&core, &who).ok().and_then(|l| l.into_iter().find(|m| q.thread.is_none_or(|t| m.reply_to == Some(t) || m.id == t)));
            if let Some(m) = pending {
                return match crate::messages::read(&mut core, &who, m.id) {
                    Ok(m) => (StatusCode::OK, axum::Json(crate::messages::view(&core, &m))).into_response(),
                    Err(e) => bad(e),
                };
            }
        }
        if tokio::time::timeout_at(deadline, rx.recv()).await.is_err() {
            let mut e = api_error(ErrorCode::Unavailable, "Nothing came before the timeout.");
            e.retry_after_ms = None;
            return (StatusCode::REQUEST_TIMEOUT, axum::Json(json!({ "error": e }))).into_response();
        }
    }
}

/// `POST /agent/v1/artifacts`: `wh attach`, kept on the token's docket as
/// the agent's (an image with `against` is compared with one already there).
async fn attach(State(shared): State<Shared>, Extension(ctx): Extension<Ctx>, axum::Json(mut r): axum::Json<crate::server::Attach>) -> Response {
    if let Err(r) = grant(&ctx, AgentGrant::Attach) {
        return r;
    }
    r.block = None;
    let mut core = shared.lock();
    match crate::server::attach_as(&mut core, &ctx.agent.docket, &ctx.agent.caller(), r) {
        Ok(axum::Json(mut v)) => {
            v["docket"] = json!(ctx.agent.docket);
            (StatusCode::OK, axum::Json(v)).into_response()
        }
        Err((s, axum::Json(v))) => error(api_error(code_of(s), v["error"].as_str().unwrap_or("attaching failed"))),
    }
}

/// `GET /agent/v1/images`: the docket's images, each with its digest and
/// name, its caption and pins; the agent's `wh` fetches each one's bytes
/// (`/agent/v1/images/{digest}`) to where it runs.
async fn images(State(shared): State<Shared>, Extension(ctx): Extension<Ctx>) -> Response {
    if let Err(r) = grant(&ctx, AgentGrant::Images) {
        return r;
    }
    let core = shared.lock();
    match crate::images::list(&core, &ctx.agent.docket) {
        Ok(list) => (StatusCode::OK, axum::Json(json!({ "docket": ctx.agent.docket, "images": list }))).into_response(),
        Err(e) => failed(e),
    }
}

/// `GET /agent/v1/images/{digest}`: one image's bytes, only if it's one of
/// the token's docket's images.
async fn image(State(shared): State<Shared>, Extension(ctx): Extension<Ctx>, Path(digest): Path<String>) -> Response {
    if let Err(r) = grant(&ctx, AgentGrant::Images) {
        return r;
    }
    let core = shared.lock();
    let list = match crate::images::list(&core, &ctx.agent.docket) {
        Ok(l) => l,
        Err(e) => return failed(e),
    };
    let Some(found) = list.iter().find(|a| a["digest"].as_str() == Some(digest.as_str())) else {
        return error(api_error(ErrorCode::NotFound, "No image on this docket has that digest."));
    };
    let hex = digest.strip_prefix("sha256:").unwrap_or(&digest);
    match core.store.blob(hex) {
        Ok(Some(b)) => {
            let ty = crate::artifacts::media_type(found["name"].as_str().unwrap_or("image")).to_string();
            ([(header::CONTENT_TYPE, ty)], Bytes::from(b)).into_response()
        }
        Ok(None) => error(api_error(ErrorCode::NotFound, "That image's bytes aren't kept here.")),
        Err(e) => failed(e),
    }
}

#[derive(Deserialize)]
struct HookReq {
    event: String,
    #[serde(default)]
    payload: Value,
}

/// `POST /agent/v1/hook`: a hook from an agent that reaches the control
/// plane directly (a sandbox). Through a worker, hooks come as `Hook`
/// events on the attempt's stream instead (§10.7 step 3); both apply
/// through `control::live::hook`.
async fn hook(State(shared): State<Shared>, Extension(ctx): Extension<Ctx>, axum::Json(r): axum::Json<HookReq>) -> Response {
    if let Err(r) = grant(&ctx, AgentGrant::Hook) {
        return r;
    }
    let mut core = shared.lock();
    let live = core.live.clone();
    let session = r.payload["session_id"].as_str().map(str::to_string);
    let res = core.commit(&[Who::Hub, Who::Owner], |tx, s| live::hook(tx, s, &live, ctx.agent.attempt, &r.event, session.as_deref(), &r.payload));
    match res {
        Ok(_) => {
            core.live_changed();
            (StatusCode::OK, axum::Json(json!({ "docket": ctx.agent.docket }))).into_response()
        }
        Err(e) => bad(e),
    }
}

#[derive(Deserialize)]
struct ShareReq {
    port: u16,
    /// The preview's address, on the worker that serves it (WH-FLEET §9
    /// step 4): its worker opened it on its own loopback service.
    url: String,
    #[serde(default)]
    local: Option<String>,
    #[serde(default)]
    https_port: Option<u16>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    ask: Option<String>,
    #[serde(default)]
    options: Vec<String>,
}

/// `POST /agent/v1/share`: a preview the agent's worker opened, as a
/// message to you, as `wh share` sends it from a local pane.
async fn share(State(shared): State<Shared>, Extension(ctx): Extension<Ctx>, axum::Json(r): axum::Json<ShareReq>) -> Response {
    if let Err(r) = grant(&ctx, AgentGrant::Share) {
        return r;
    }
    if ctx.via.is_none() {
        return error(api_error(ErrorCode::Forbidden, "A preview is opened by the worker that runs the agent: share through its local endpoint."));
    }
    if !(r.url.starts_with("https://") || r.url.starts_with("http://")) {
        return error(api_error(ErrorCode::Malformed, "A preview's address is a URL."));
    }
    let (title, body, options) = crate::preview::words(r.port, &r.url, r.title, r.ask, r.options);
    let mut core = shared.lock();
    let from = ctx.agent.caller();
    let m = match crate::messages::send_on(&mut core, &from, Some(&ctx.agent.docket), crate::messages::ME, Some(title), &body, options, Value::Null) {
        Ok(m) => m,
        Err(e) => return bad(e),
    };
    let preview = json!({ "url": r.url, "local": r.local, "https_port": r.https_port, "app_port": r.port, "worker": ctx.agent.worker_label });
    if let Err(e) = core.store.set_message_preview(m.id, &preview) {
        return failed(e);
    }
    core.live_changed();
    (StatusCode::OK, axum::Json(json!({ "message": m.id, "url": r.url, "local": r.local }))).into_response()
}

/// A preview's message, only if the agent sent it.
fn own_message(core: &crate::hub::Core, ctx: &Ctx, n: i64) -> std::result::Result<crate::store::Message, Response> {
    let key = live::message_key(ctx.agent.binding);
    match core.store.message(n) {
        Ok(Some(m)) if m.from_block.as_deref() == Some(key.as_str()) => Ok(m),
        Ok(_) => Err(error(api_error(ErrorCode::NotFound, format!("#{n} isn't a message this agent sent.")))),
        Err(e) => Err(failed(e)),
    }
}

/// `GET /agent/v1/share/{message}`: whether a preview's message is still
/// open, for its worker's sweep (it comes down once you answer).
async fn share_state(State(shared): State<Shared>, Extension(ctx): Extension<Ctx>, Path(n): Path<i64>) -> Response {
    if let Err(r) = grant(&ctx, AgentGrant::Share) {
        return r;
    }
    let core = shared.lock();
    match own_message(&core, &ctx, n) {
        Ok(m) => (StatusCode::OK, axum::Json(json!({ "message": n, "status": m.status }))).into_response(),
        Err(r) => r,
    }
}

#[derive(Deserialize)]
struct DownReq {
    #[serde(default)]
    why: Option<String>,
}

/// `POST /agent/v1/share/{message}/down`: the worker took the preview down.
async fn share_down(State(shared): State<Shared>, Extension(ctx): Extension<Ctx>, Path(n): Path<i64>, axum::Json(r): axum::Json<DownReq>) -> Response {
    if let Err(r) = grant(&ctx, AgentGrant::Share) {
        return r;
    }
    let mut core = shared.lock();
    if let Err(r) = own_message(&core, &ctx, n) {
        return r;
    }
    let why = r.why.unwrap_or_else(|| "the agent stopped it".into());
    match core.store.set_message_preview_down(n, &why) {
        Ok(_) => {
            core.live_changed();
            (StatusCode::OK, axum::Json(json!({ "message": n }))).into_response()
        }
        Err(e) => failed(e),
    }
}

/// One check the worker ran, as it reports it.
#[derive(Deserialize)]
struct CheckReq {
    run: String,
    name: String,
    command: String,
    #[serde(default)]
    required: bool,
    #[serde(default)]
    repo: Option<String>,
    head: String,
    #[serde(default)]
    dirty: bool,
    #[serde(default)]
    exit: Option<i32>,
    ms: u64,
    /// The output's end, base64 (at most 256 KiB of it).
    #[serde(default)]
    output: String,
}

/// `POST /agent/v1/checks`: a check the agent's worker ran in its
/// checkout, on the record as **reported** (`reported_by`), never
/// witnessed: no trusted runner watched it (M4 repeats them). It never
/// counts at a Build's gate (`checks::latest`).
async fn checks(State(shared): State<Shared>, Extension(ctx): Extension<Ctx>, axum::Json(r): axum::Json<CheckReq>) -> Response {
    use base64::Engine;
    if let Err(r) = grant(&ctx, AgentGrant::Checks) {
        return r;
    }
    let Some(worker) = ctx.via else {
        return error(api_error(ErrorCode::Forbidden, "A check is reported by the worker that ran it: report through its local endpoint."));
    };
    let output = match base64::engine::general_purpose::STANDARD.decode(r.output.as_bytes()) {
        Ok(b) if b.len() <= crate::checks::OUTPUT_MAX => b,
        Ok(_) => return error(api_error(ErrorCode::Malformed, "A check's output is at most 256 KiB.")),
        Err(e) => return error(api_error(ErrorCode::Malformed, format!("The output isn't base64: {e}."))),
    };
    let one_line = |s: &str, max: usize| s.chars().take(max).collect::<String>().replace(['\n', '\r'], " ");
    let (name, command, head) = (one_line(&r.name, 80), one_line(&r.command, 2000), one_line(&r.head, 64));
    let ok = r.exit == Some(0);
    let mut core = shared.lock();
    let hex = crate::record::hex::encode(&sha2::Sha256::digest(&output));
    if let Err(e) = core.store.put_blob(&hex, &output, &crate::time::now_ms()) {
        return failed(e);
    }
    let out = format!("sha256:{hex}");
    let short: String = head.chars().take(7).collect();
    let body = format!(
        "{name}: `{command}` · {} at {short}{} · reported by {}",
        if ok { "passed".to_string() } else { r.exit.map(|c| format!("failed, exit {c}")).unwrap_or_else(|| "timed out".into()) },
        if r.dirty { " (with uncommitted changes)" } else { "" },
        ctx.agent.worker_label
    );
    let data = json!({
        "name": name, "command": command, "required": r.required, "repo": r.repo, "head": head, "base": null, "dirty": r.dirty, "patch": null,
        "exit": r.exit, "ok": ok, "ms": r.ms, "output": out, "run": one_line(&r.run, 80), "why": "asked",
        "reported_by": { "worker": worker, "label": ctx.agent.worker_label }, "attempt": ctx.agent.attempt.to_string(),
    });
    match core.append_with(&ctx.agent.docket, "check", &Who::Hub, Some(body), data, vec![out]) {
        Ok(s) => {
            core.live_changed();
            (StatusCode::OK, axum::Json(json!({ "seq": s.seq, "id": s.id }))).into_response()
        }
        Err(e) => bad(e),
    }
}

#[cfg(test)]
mod tests;
