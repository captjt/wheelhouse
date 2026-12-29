//! The agent's `wh` by token: run
//! tokens, their claim, and `/agent/v1/*` on the control plane.
//!
//! - **Run tokens.** A remote worker's Activate says `token: true`
//!   (`admit::activate`). Once it consumed the activation, the worker claims
//!   the token, once: `POST /worker/v1/tokens/claim {activation}` gives the
//!   secret, and a second claim gets 410 `gone`. Only the secret's SHA-256
//!   is kept (`exec_tokens.hash`). A token lasts 12 hours, renewed while its
//!   binding lives; it's revoked when its binding's generation moves on or
//!   its attempt ends.
//! - **`/agent/v1/*`.** Each route needs its `AgentGrant`. The
//!   token's docket and binding scope every request: a docket named in a
//!   body is never read. A request through a worker's local endpoint is
//!   signed as that worker too, and its token must be for a run on that
//!   worker. There's no route to approve, deny, pick, change Settings, pass
//!   a pen, start, cancel or publish.
//! - The agent is a remote binding's (`control::live::Agent`): its own
//!   words go on the record as the agent, its messages are threaded on its
//!   docket, and its checks are `reported`, never witnessed.

// The API's own error body is answered as it is: it isn't boxed.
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
use crate::execution::ids::{ActivationId, BindingId, ControlId, TokenId, WorkerId};
use crate::execution::spec::{AgentGrant, RUN_TOKEN_PREFIX, RunScope};
use crate::execution::state::AttemptPhase;
use crate::hub::{Shared, Who};

/// How long a token lasts, unless it's renewed.
pub const TOKEN_TTL_SECS: i64 = 12 * 3600;
/// A token used, or swept, with less than this left is renewed.
const RENEW_UNDER_SECS: i64 = 6 * 3600;
/// The largest request an agent sends: `wh attach`'s file, as base64.
pub const BODY_MAX: usize = crate::artifacts::MAX * 4 / 3 + (1 << 20);

// ---- tokens ------------------------------------------------------------------------------

/// A run token's secret, as a worker mints it: `whrun1_` and
/// 43 characters of unpadded base64url (50 chars total), derived deterministically
/// via HKDF-SHA-256 + HMAC-SHA-256 from the worker's 32-byte seed:
/// 1. `prf_key = HKDF-SHA-256(ikm = worker_seed, salt = "wh-run-token-salt/v2", info = "wh-run-token-prf/v2")`
/// 2. `tag = HMAC-SHA-256(prf_key, "wh-run-token/v2\n{control}\n{binding}\n{generation}")`
/// 3. `token = "whrun1_" || B64URL(tag)`
///
/// Decoupled from asymmetric signing so hedged FIPS 204 ML-DSA-65 worker keys
/// derive identical tokens across worker restarts. The control plane only ever
/// sees `SHA-256(token)` on `/worker/v1/tokens/claim`.
pub fn mint(key: &crate::record::keys::Key, control: ControlId, binding: BindingId, generation: u32) -> String {
    crate::crypto::derive_run_token_v2(key.seed_bytes(), &control.to_string(), &binding.to_string(), generation)
}

/// Legacy v1 Ed25519 run token derivation (`SHA-256(ed25519.sign("wh-run-token/v1\n..."))`),
/// retained strictly as a fallback verify check for active in-flight legacy runs during
/// upgrade. Returns `None` for non-Ed25519 keys.
pub fn mint_legacy_ed25519(key: &crate::record::keys::Key, control: ControlId, binding: BindingId, generation: u32) -> Option<String> {
    if key.algorithm() != crate::crypto::Algorithm::Ed25519 {
        return None;
    }
    use base64::Engine;
    let sig = key.sign(format!("wh-run-token/v1\n{control}\n{binding}\n{generation}").as_bytes());
    Some(format!("{RUN_TOKEN_PREFIX}{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(&sig))))
}

/// What's kept of a secret: its SHA-256, as lowercase hex.
pub fn hash(secret: &str) -> String {
    crate::record::hex::encode(&sha2::Sha256::digest(secret.as_bytes()))
}

/// Whether `s` looks like a run token's secret at all.
pub fn is_secret(s: &str) -> bool {
    s.strip_prefix(RUN_TOKEN_PREFIX).is_some_and(|r| r.len() == 43 && r.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
}

fn is_hash(h: &str) -> bool {
    h.len() == 64 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A claim: for the binding an activation was issued for, at
/// one generation, the hash of the secret its worker minted.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClaimReq {
    pub activation: ActivationId,
    pub generation: u32,
    pub hash: String,
}

/// A claimed token, as the claim's reply carries it: never the secret.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Claimed {
    pub token: TokenId,
    pub expires_at: String,
    pub scope: RunScope,
}

/// Every grant a run token carries in M2: all of `AgentGrant`'s.
pub fn grants() -> BTreeSet<AgentGrant> {
    use AgentGrant::*;
    [Brief, Recall, Remember, Note, Send, Reply, Wait, Attach, Images, Hook, Share, Checks].into_iter().collect()
}

/// `POST /worker/v1/tokens/claim`. The activation must
/// be issued or consumed, for an attempt `worker` holds that hasn't ended,
/// and `generation` its binding's now. A claim is keyed by `(binding,
/// generation)`: the same hash again is the same token, renewed (a reply
/// lost on its way is harmless, and a worker renews a live run's token
/// this way); another hash is 410 `gone`. A claim for a newer generation
/// (after a rebound, A29) is a new token, and the older ones are revoked.
pub fn claim(c: &Connection, worker: WorkerId, req: &ClaimReq) -> Result<std::result::Result<Claimed, ApiError>> {
    if !is_hash(&req.hash) {
        return Ok(Err(api_error(ErrorCode::Malformed, "A claim names its secret's SHA-256, as lowercase hex.")));
    }
    let Some((binding, state)) = cs::activation(c, req.activation)? else {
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
    if a.phase == AttemptPhase::Ended || b.state == crate::execution::binding::BindingState::Released {
        return Ok(Err(api_error(ErrorCode::Gone, "That attempt ended: it has no token.")));
    }
    if req.generation != b.generation {
        let mut e = api_error(ErrorCode::StaleRevision, format!("That binding is at generation {} now.", b.generation));
        e.revision = Some(u64::from(b.generation));
        return Ok(Err(e));
    }
    let now = crate::time::now_ms();
    let expires_at = crate::time::ms_ago(-TOKEN_TTL_SECS);
    let had: Option<(String, String, String, Option<String>)> = c
        .query_row("SELECT token_id, hash, scope, revoked_at FROM exec_tokens WHERE binding_id = ?1 AND generation = ?2", params![binding.hex(), b.generation], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .optional()?;
    if let Some((token, h, scope, revoked)) = had {
        if h != req.hash || revoked.is_some() {
            return Ok(Err(api_error(ErrorCode::Gone, "This binding's token at this generation was claimed already.")));
        }
        let token = TokenId::parse(&token)?;
        let mut scope: RunScope = serde_json::from_str(&scope)?;
        scope.expires_at = expires_at.clone();
        c.execute("UPDATE exec_tokens SET expires_at = ?2, scope = ?3 WHERE token_id = ?1", params![token.hex(), expires_at, serde_json::to_string(&scope)?])?;
        return Ok(Ok(Claimed { token, expires_at, scope }));
    }
    let Some(run) = cs::run(c, b.run_id)? else { return Ok(Err(api_error(ErrorCode::NotFound, "That activation's run is gone."))) };
    // Its older generations' tokens die with the generation.
    c.execute("UPDATE exec_tokens SET revoked_at = ?2 WHERE binding_id = ?1 AND generation < ?3 AND revoked_at IS NULL", params![binding.hex(), now, b.generation])?;
    let token = TokenId(cs::new_id());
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
        params![token.hex(), req.hash, run.run_id.hex(), a.n, binding.hex(), b.generation, serde_json::to_string(&scope)?, expires_at, now],
    )?;
    Ok(Ok(Claimed { token, expires_at, scope }))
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

/// When `worker` was last enrolled or rotated: a token claimed before it is
/// the old enrollment's.
fn enrolled_at(c: &Connection, worker: WorkerId) -> Result<Option<String>> {
    Ok(c.query_row("SELECT MAX(at) FROM exec_audit WHERE action IN ('enroll', 'rotate') AND subject = ?1", [cs::worker_principal(worker)], |r| r.get(0)).optional()?.flatten())
}

/// A managed agent's check: `exec_tokens` by hash, not revoked, not
/// expired, its binding's generation current and its attempt not ended
/// (either revokes it now), and its worker neither revoked nor enrolled
/// again since the claim. A host worker's run is reached only
/// through that worker (`via`): bearer-only use is a sandbox's
/// (M5). A token with less than `RENEW_UNDER_SECS` left is renewed, only
/// on a request its worker signed while `active` or `draining`.
pub fn check(c: &Connection, secret: &str, via: Option<WorkerId>) -> Result<std::result::Result<Ctx, ApiError>> {
    if !is_secret(secret) {
        return Ok(Err(refused("That isn't a run token.")));
    }
    #[allow(clippy::type_complexity)]
    let row: Option<(String, String, u32, String, String, Option<String>, Option<String>)> = c
        .query_row("SELECT token_id, binding_id, generation, scope, expires_at, revoked_at, claimed_at FROM exec_tokens WHERE hash = ?1", [hash(secret)], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))
        })
        .optional()?;
    let Some((token, binding, generation, scope, expires_at, revoked_at, claimed_at)) = row else { return Ok(Err(refused("This run token isn't known here."))) };
    let token = TokenId::parse(&token)?;
    if revoked_at.is_some() {
        return Ok(Err(refused("This run token was revoked: its run ended, its agent's session moved on, or its worker was revoked.")));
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
    let Some(w) = cs::worker(c, agent.worker)? else {
        revoke(c, token, &now)?;
        return Ok(Err(refused("This run token's worker is gone.")));
    };
    let again = enrolled_at(c, agent.worker)?.is_some_and(|at| claimed_at.as_deref().is_none_or(|cl| at.as_str() > cl));
    if w.state == "revoked" || again {
        revoke(c, token, &now)?;
        return Ok(Err(refused("This run token's worker was revoked or enrolled again: its runs' tokens died with it.")));
    }
    // A sandbox run token also dies immediately when its provider is revoked.
    if w.kind == "sandbox" {
        let provider_revoked = match cs::sandbox_worker_info(c, agent.worker)? {
            Some((pid, _)) => cs::provider(c, pid)?.is_none_or(|p| p.state == "revoked"),
            None => true,
        };
        if provider_revoked {
            revoke(c, token, &now)?;
            return Ok(Err(refused("This run token's provider was revoked: its runs' tokens died with it.")));
        }
    }
    match via {
        Some(v) if v != agent.worker => return Ok(Err(api_error(ErrorCode::Forbidden, "This run token is for a run on another worker."))),
        Some(_) => {}
        // A Mac's run is reached only through its worker, which knows
        // whose pane is asking; never by the bearer alone.
        None if w.kind != "sandbox" => return Ok(Err(refused("A run on a Mac's worker reaches the control plane through that worker, never by its token alone."))),
        None => {}
    }
    let mut scope: RunScope = serde_json::from_str(&scope)?;
    if via.is_some() && matches!(w.state.as_str(), "active" | "draining") && expires_at < crate::time::ms_ago(-RENEW_UNDER_SECS) {
        scope.expires_at = crate::time::ms_ago(-TOKEN_TTL_SECS);
        c.execute("UPDATE exec_tokens SET expires_at = ?2, scope = ?3 WHERE token_id = ?1", params![token.hex(), scope.expires_at, serde_json::to_string(&scope)?])?;
    }
    Ok(Ok(Ctx { token, scope, agent, via }))
}

fn revoke(c: &Connection, token: TokenId, at: &str) -> Result<()> {
    c.execute("UPDATE exec_tokens SET revoked_at = ?2 WHERE token_id = ?1 AND revoked_at IS NULL", params![token.hex(), at])?;
    Ok(())
}

/// A worker revoked (or enrolled again): every token of its runs dies now.
/// Returns how many.
pub fn revoke_worker(c: &Connection, worker: WorkerId, at: &str) -> Result<usize> {
    Ok(c.execute(
        "UPDATE exec_tokens SET revoked_at = ?2 WHERE revoked_at IS NULL AND binding_id IN (SELECT binding_id FROM exec_bindings WHERE worker_id = ?1)",
        params![worker.hex(), at],
    )?)
}

/// The sweep: tokens whose attempt ended, whose binding's generation moved
/// on or was released, or whose worker was revoked or enrolled again, are
/// revoked. Nothing is renewed here: only a request its worker signed
/// renews one. Returns how many it revoked.
pub fn sweep(c: &Connection) -> Result<usize> {
    let mut st = c.prepare(
        "SELECT t.token_id, t.generation, t.claimed_at, b.generation, b.state, b.worker_id, a.phase, w.state, w.kind, p.state FROM exec_tokens t
         LEFT JOIN exec_bindings b ON b.binding_id = t.binding_id
         LEFT JOIN exec_attempts a ON a.run_id = t.run_id AND a.n = t.n
         LEFT JOIN exec_workers w ON w.worker_id = b.worker_id
         LEFT JOIN exec_providers p ON p.provider_id = w.provider_id
         WHERE t.revoked_at IS NULL",
    )?;
    #[allow(clippy::type_complexity)]
    let rows: Vec<(String, u32, Option<String>, Option<u32>, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>)> = st
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let now = crate::time::now_ms();
    let mut revoked = 0;
    for (token, generation, claimed_at, bgen, bstate, worker, phase, wstate, wkind, pstate) in rows {
        let token = TokenId::parse(&token)?;
        let again = match worker.as_deref().and_then(|w| WorkerId::parse(w).ok()) {
            Some(w) => enrolled_at(c, w)?.is_some_and(|at| claimed_at.as_deref().is_none_or(|cl| at.as_str() > cl)),
            None => true,
        };
        let provider_dead = wkind.as_deref() == Some("sandbox") && pstate.as_deref().is_none_or(|s| s == "revoked");
        let dead = phase.as_deref().is_none_or(|p| p == "ended")
            || bstate.as_deref().is_none_or(|s| s == "released")
            || bgen != Some(generation)
            || wstate.as_deref().is_none_or(|s| s == "revoked")
            || provider_dead
            || again;
        if dead {
            revoke(c, token, &now)?;
            revoked += 1;
        }
    }
    Ok(revoked)
}

/// The token sweep, supervised in `serve`: once a minute. It also lets go
/// of the views of remote bindings that ended (`control::live`).
pub async fn run(shared: Shared) {
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        let core = shared.lock();
        if let Err(e) = sweep(core.store.conn()) {
            say!("run tokens: the sweep failed: {e:#}");
        }
        let gone: Vec<BindingId> = core.live.all().into_iter().map(|(b, _)| b).filter(|b| live::agent(core.store.conn(), *b).ok().flatten().is_none_or(|a| !a.live())).collect();
        for b in gone {
            core.live.forget(b);
        }
    }
}

/// A per-binding rate: at most `burst` at once, refilled at `per_s`.
#[derive(Default)]
pub struct Rates(std::sync::Mutex<std::collections::HashMap<(BindingId, &'static str), Bucket>>);

/// A rate's tokens left, and when they were counted.
type Bucket = (f64, std::time::Instant);

impl Rates {
    /// Take one of `what` for `b`, or how long to wait for one.
    pub fn take(&self, b: BindingId, what: &'static str, per_s: f64, burst: f64) -> std::result::Result<(), u64> {
        let mut m = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let (tokens, at) = m.entry((b, what)).or_insert((burst, std::time::Instant::now()));
        *tokens = (*tokens + at.elapsed().as_secs_f64() * per_s).min(burst);
        *at = std::time::Instant::now();
        if *tokens < 1.0 {
            return Err((((1.0 - *tokens) / per_s) * 1000.0).ceil() as u64);
        }
        *tokens -= 1.0;
        Ok(())
    }
}

/// Notes from one binding: 2 a second, 30 at once.
static NOTES: std::sync::LazyLock<Rates> = std::sync::LazyLock::new(Rates::default);

fn slow(ms: u64) -> Response {
    let mut e = api_error(ErrorCode::AdmissionPressure, "This run writes too fast: it waits a moment.");
    e.retry_after_ms = Some(ms.max(100));
    error(e)
}

// ---- the routes ----------------------------------------------------------------------------

/// The paths under `/agent/v1/`: what the tailnet listener and the site
/// check let through to this module's own authentication.
pub fn is_route(path: &str) -> bool {
    path.starts_with("/agent/v1/")
}

pub fn routes(shared: Shared) -> Router<Shared> {
    Router::new()
        .route("/agent/v1/brief", get(brief))
        .route("/agent/v1/show", get(show))
        .route("/agent/v1/intent", post(intent))
        .route("/agent/v1/set", post(set))
        .route("/agent/v1/whoami", get(whoami))
        .route("/agent/v1/recall", post(recall))
        .route("/agent/v1/memory", post(memory))
        .route("/agent/v1/memory/forget", post(memory_forget))
        .route("/agent/v1/memory/context", post(memory_context))
        .route("/agent/v1/note", post(note))
        .route("/agent/v1/messages", get(messages_list).post(send))
        .route("/agent/v1/messages/wait", get(wait))
        .route("/agent/v1/messages/{n}", get(messages_read))
        .route("/agent/v1/messages/{n}/reply", post(reply))
        .route("/agent/v1/artifacts", post(attach))
        .route("/agent/v1/images", get(images))
        .route("/agent/v1/images/{digest}", get(image))
        .route("/agent/v1/hook", post(hook))
        .route("/agent/v1/share", post(share))
        .route("/agent/v1/share/{message}", get(share_state))
        .route("/agent/v1/share/{message}/down", post(share_down))
        .route("/agent/v1/checks", get(checks_list).post(checks))
        .route_layer(axum::middleware::from_fn_with_state(shared, auth))
        // Nothing else is here: no approve, deny, pick, Settings, pen,
        // start, cancel or publish, and never the web app's page.
        .route("/agent/v1/{*rest}", axum::routing::any(not_here))
        // The body is read in `auth`, after the token, by its route's limit.
        .layer(DefaultBodyLimit::disable())
}

/// The most of a body each route reads: `wh attach`'s file for
/// `artifacts`, a check's output for `checks`, and little for the rest.
pub fn body_limit(path: &str) -> usize {
    match path {
        "/agent/v1/artifacts" => BODY_MAX,
        "/agent/v1/checks" => 1 << 20,
        _ => SMALL_BODY,
    }
}

/// What every route but `artifacts` and `checks` reads at most.
pub const SMALL_BODY: usize = 256 << 10;

async fn not_here() -> Response {
    error(api_error(
        ErrorCode::NotFound,
        "An agent's token reaches brief, show, intent, set, whoami, recall, memory, note, messages, artifacts, images, hook, share and checks, and nothing else.",
    ))
}

/// `{"error": ApiError}`, with its status.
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
/// through one: both checked from the headers, before any of the body is
/// read. The body is then read, up to its route's limit, and a signed
/// request's must be the one its `x-wh-content-sha256` names.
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
    let ctx = {
        let core = shared.lock();
        check(core.store.conn(), &bearer, via.as_ref().map(|a| a.worker))
    };
    let ctx = match ctx {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => return error(e),
        Err(e) => return failed(e),
    };
    let bytes = match axum::body::to_bytes(body, body_limit(parts.uri.path())).await {
        Ok(b) => b,
        Err(_) => return error(api_error(ErrorCode::Malformed, "The request's body is too large for that route.")),
    };
    if via.is_some() {
        let named = parts.headers.get(crate::execution::wire::CONTENT_SHA256).and_then(|v| v.to_str().ok()).unwrap_or_default();
        if super::worker_api::body_hash(&bytes) != named {
            return error(api_error(ErrorCode::Malformed, "The body isn't the one its x-wh-content-sha256 names."));
        }
    }
    let mut req = axum::extract::Request::from_parts(parts, Body::from(bytes));
    req.extensions_mut().insert(ctx);
    if let Some(a) = via {
        req.extensions_mut().insert(a);
    }
    next.run(req).await
}

fn grant(ctx: &Ctx, g: AgentGrant) -> std::result::Result<(), Response> {
    ctx.may(g).map_err(error)
}

fn reported_by(ctx: &Ctx) -> Value {
    json!({ "worker": ctx.agent.worker.hex(), "label": ctx.agent.worker_label })
}

fn check_docket_scope(ctx: &Ctx, requested: Option<&str>) -> std::result::Result<(), Response> {
    if let Some(d) = requested.map(str::trim).filter(|s| !s.is_empty())
        && d != ctx.agent.docket
    {
        return Err(error(api_error(ErrorCode::Forbidden, format!("This run's token is scoped to {} and cannot access {d}.", ctx.agent.docket))));
    }
    Ok(())
}

/// Blind reviewers in a round don't see each other's work.
const BLIND_REFUSAL: &str = "reviewers in a round don't see each other's work";

fn blind_info(c: &Connection, run: crate::execution::ids::RunId) -> Option<(bool, Option<u32>)> {
    let spec = cs::run(c, run).ok().flatten()?.spec().ok()?;
    let blind = matches!(spec.workspace, crate::execution::spec::WorkspaceSpec::Git { mode: crate::execution::spec::IsolationMode::Blind, .. });
    Some((blind, spec.role.round))
}

fn has_live_blind_in_round(c: &Connection, docket: &str, exclude: crate::execution::ids::RunId, round: Option<u32>) -> bool {
    let Ok(mut st) = c.prepare("SELECT run_id, spec FROM exec_runs WHERE docket = ?1 AND run_id <> ?2 AND status <> 'ended'") else {
        return false;
    };
    let rows = st.query_map(params![docket, exclude.hex()], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)));
    let Ok(rows) = rows else { return false };
    for row in rows.flatten() {
        let Ok(spec) = serde_json::from_str::<crate::execution::spec::RunSpec>(&row.1) else { continue };
        let blind = matches!(spec.workspace, crate::execution::spec::WorkspaceSpec::Git { mode: crate::execution::spec::IsolationMode::Blind, .. });
        if blind && (round.is_none() || spec.role.round == round) {
            return true;
        }
    }
    false
}

fn run_of_block(c: &Connection, block: &str) -> Option<crate::execution::ids::RunId> {
    if let Some(hex) = block.strip_prefix("binding:") {
        let bid = BindingId::parse(hex).ok()?;
        return cs::binding(c, bid).ok().flatten().map(|b| b.run_id);
    }
    let hex: String = c.query_row("SELECT run_id FROM exec_bindings WHERE block = ?1 ORDER BY created_at DESC LIMIT 1", [block], |r| r.get(0)).optional().ok().flatten()?;
    crate::execution::ids::RunId::parse(&hex).ok()
}

fn check_blind_read(c: &Connection, ctx: &Ctx) -> std::result::Result<(), ApiError> {
    let Some((is_blind, _)) = blind_info(c, ctx.agent.run) else { return Ok(()) };
    if is_blind {
        return Err(api_error(ErrorCode::Forbidden, BLIND_REFUSAL));
    }
    Ok(())
}

fn check_blind_note(c: &Connection, ctx: &Ctx) -> std::result::Result<(), ApiError> {
    let Some((is_blind, round)) = blind_info(c, ctx.agent.run) else { return Ok(()) };
    if is_blind || has_live_blind_in_round(c, &ctx.agent.docket, ctx.agent.run, round) {
        return Err(api_error(ErrorCode::Forbidden, BLIND_REFUSAL));
    }
    Ok(())
}

fn check_blind_message(core: &crate::hub::Core, ctx: &Ctx, to: &str) -> std::result::Result<(), ApiError> {
    let to = to.trim();
    if to == crate::messages::ME {
        return Ok(());
    }
    let c = core.store.conn();
    let Some((is_blind, round)) = blind_info(c, ctx.agent.run) else { return Ok(()) };
    if is_blind {
        return Err(api_error(ErrorCode::Forbidden, BLIND_REFUSAL));
    }
    if to.starts_with('@') {
        if has_live_blind_in_round(c, &ctx.agent.docket, ctx.agent.run, round) {
            return Err(api_error(ErrorCode::Forbidden, BLIND_REFUSAL));
        }
        return Ok(());
    }
    if let Ok(p) = crate::messages::resolve(core, to, None)
        && let Some(target_run) = run_of_block(c, &p.block_id)
        && let Some((true, target_round)) = blind_info(c, target_run)
        && (round.is_none() || target_round == round)
    {
        return Err(api_error(ErrorCode::Forbidden, BLIND_REFUSAL));
    }
    Ok(())
}

fn check_blind_reply(c: &Connection, ctx: &Ctx, m: &crate::store::Message) -> std::result::Result<(), ApiError> {
    let key = live::message_key(ctx.agent.binding);
    let (other_who, other_block) =
        if m.from_block.as_deref() == Some(key.as_str()) { (m.to_addr.as_str(), m.to_block.as_deref()) } else { (m.from_addr.as_str(), m.from_block.as_deref()) };
    if other_who == crate::messages::ME && other_block.is_none() {
        return Ok(());
    }
    let Some((is_blind, round)) = blind_info(c, ctx.agent.run) else { return Ok(()) };
    if is_blind {
        return Err(api_error(ErrorCode::Forbidden, BLIND_REFUSAL));
    }
    if let Some(ob) = other_block
        && let Some(other_run) = run_of_block(c, ob)
        && let Some((true, other_round)) = blind_info(c, other_run)
        && (round.is_none() || other_round == round)
    {
        return Err(api_error(ErrorCode::Forbidden, BLIND_REFUSAL));
    }
    Ok(())
}

/// `GET /agent/v1/brief`: the brief for the token's docket, as its remote pane
/// reads it (the other agents on it are the others, including active sibling
/// remote bindings; images list `wh images` without leaking Studio local paths).
async fn brief(State(shared): State<Shared>, Extension(ctx): Extension<Ctx>) -> Response {
    if let Err(r) = grant(&ctx, AgentGrant::Brief) {
        return r;
    }
    let core = shared.lock();
    if let Err(e) = check_blind_read(core.store.conn(), &ctx) {
        return error(e);
    }
    let me = live::message_key(ctx.agent.binding);
    match crate::brief::remote(&core, &ctx.agent.docket, Some(&me)) {
        Ok(t) => ([(header::CONTENT_TYPE, "text/markdown; charset=utf-8")], t).into_response(),
        Err(e) => error(api_error(ErrorCode::NotFound, format!("{e:#}"))),
    }
}

#[derive(Deserialize)]
struct ShowQ {
    #[serde(default)]
    docket: Option<String>,
}

/// `GET /agent/v1/show`: the token's own docket's record and state (`wh show`,
/// and `wh intent <docket>` read mode). Rejects cross-docket access.
async fn show(State(shared): State<Shared>, Extension(ctx): Extension<Ctx>, Query(q): Query<ShowQ>) -> Response {
    if let Err(r) = grant(&ctx, AgentGrant::Brief) {
        return r;
    }
    if let Err(r) = check_docket_scope(&ctx, q.docket.as_deref()) {
        return r;
    }
    let mut core = shared.lock();
    if let Err(e) = check_blind_read(core.store.conn(), &ctx) {
        return error(e);
    }
    match crate::server::show_docket_json(&mut core, &ctx.agent.docket, None) {
        Ok(Some(v)) => (StatusCode::OK, axum::Json(v)).into_response(),
        Ok(None) => error(api_error(ErrorCode::NotFound, format!("No docket {}.", ctx.agent.docket))),
        Err(e) => failed(e),
    }
}

#[derive(Deserialize)]
struct IntentReq {
    #[serde(default)]
    docket: Option<String>,
    #[serde(default)]
    body: String,
    #[serde(default)]
    take_linear: bool,
}

/// `POST /agent/v1/intent`: update the token's own docket's intent (`wh intent`).
async fn intent(State(shared): State<Shared>, Extension(ctx): Extension<Ctx>, axum::Json(r): axum::Json<IntentReq>) -> Response {
    if let Err(r) = grant(&ctx, AgentGrant::Note) {
        return r;
    }
    if let Err(r) = check_docket_scope(&ctx, r.docket.as_deref()) {
        return r;
    }
    if let Err(ms) = NOTES.take(ctx.agent.binding, "note", 2.0, 30.0) {
        return slow(ms);
    }
    let mut core = shared.lock();
    if let Err(e) = check_blind_note(core.store.conn(), &ctx) {
        return error(e);
    }
    let id = ctx.agent.docket.clone();
    let Some(st) = (match core.store.state(&id) {
        Ok(st) => st,
        Err(e) => return failed(e),
    }) else {
        return error(api_error(ErrorCode::NotFound, format!("No docket {id}.")));
    };
    if !crate::team::member::may(&core, &id, "intent") {
        return error(api_error(ErrorCode::Forbidden, format!("Only an owner (or their agents) changes {id}'s intent.")));
    }
    let rb = reported_by(&ctx);
    if r.take_linear {
        let Some(l) = st.linear.clone() else {
            return error(api_error(ErrorCode::InvalidState, format!("{id} has no Linear issue.")));
        };
        let body = l.description.clone().unwrap_or_default();
        let data = json!({ "source": "linear", "key": l.key, "updated_at": l.updated_at, "taken_by": ctx.agent.addr(), "reported_by": rb });
        return match core.append(&id, "intent", &Who::Hub, Some(body), data) {
            Ok(s) => (StatusCode::OK, axum::Json(json!({ "seq": s.seq, "docket": id }))).into_response(),
            Err(e) => bad(e),
        };
    }
    let body = crate::images::without_files(r.body.trim_end(), &core.images_dir);
    if st.intent.as_ref().is_some_and(|t| t.body == body) {
        return (StatusCode::OK, axum::Json(json!({ "unchanged": true, "docket": id }))).into_response();
    }
    let found = match crate::images::intent_images(&core, &body) {
        Ok(f) => f,
        Err(e) => return bad(e),
    };
    let who = ctx.agent.who();
    match core.append_with(&id, "intent", &who, Some(body), json!({ "source": "agent", "reported_by": rb }), found.digests()) {
        Ok(s) => {
            if let Err(e) = crate::images::keep_intent(&mut core, &id, &who, found) {
                return failed(e);
            }
            (StatusCode::OK, axum::Json(json!({ "seq": s.seq, "docket": id }))).into_response()
        }
        Err(e) => bad(e),
    }
}

#[derive(Deserialize)]
struct SetReq {
    #[serde(default)]
    docket: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    anyway: bool,
    #[serde(default)]
    reason: Option<String>,
}

/// `POST /agent/v1/set`: update safe agent-writable fields on the token's own
/// docket (`wh set`). Never allows closing on the owner's word (`anyway`).
async fn set(State(shared): State<Shared>, Extension(ctx): Extension<Ctx>, axum::Json(r): axum::Json<SetReq>) -> Response {
    if let Err(r) = grant(&ctx, AgentGrant::Note) {
        return r;
    }
    if let Err(r) = check_docket_scope(&ctx, r.docket.as_deref()) {
        return r;
    }
    if r.anyway {
        return error(api_error(ErrorCode::Forbidden, "An agent can't close a docket on your word; you do."));
    }
    let mut data = json!({});
    if let Some(t) = r.title.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        data["title"] = json!(t);
        data["title_source"] = json!("agent");
    }
    if let Some(s) = r.status.as_deref() {
        if !matches!(s, "todo" | "in_progress" | "done" | "dropped") {
            return error(api_error(ErrorCode::Malformed, format!("Status is todo, in_progress, done or dropped, not {s}.")));
        }
        data["status"] = json!(s);
    }
    if data.as_object().is_some_and(|o| o.is_empty()) {
        return error(api_error(ErrorCode::Malformed, "Nothing to set."));
    }
    data["reported_by"] = reported_by(&ctx);
    let mut core = shared.lock();
    if let Err(e) = check_blind_note(core.store.conn(), &ctx) {
        return error(e);
    }
    let id = ctx.agent.docket.clone();
    let Some(st) = (match core.store.state(&id) {
        Ok(st) => st,
        Err(e) => return failed(e),
    }) else {
        return error(api_error(ErrorCode::NotFound, format!("No docket {id}.")));
    };
    if r.status.as_deref() == Some("done") && st.status != "done" && crate::evidence::needs(&st) {
        let entries: Vec<(i64, crate::record::Entry)> = match core.store.entries(&id) {
            Ok(list) => list.iter().filter_map(|s| Some((s.seq, s.entry().ok()?))).collect(),
            Err(e) => return failed(e),
        };
        if !crate::evidence::of(&st, &entries).iter().any(|e| matches!(e["how"].as_str(), Some("witnessed" | "checkable"))) {
            return error(api_error(
                ErrorCode::InvalidState,
                format!("{id} has acceptance items, and nothing witnessed or checkable says they're met yet: no passing checks, no merged PR."),
            ));
        }
    }
    let _ = r.reason;
    match core.append(&id, "set", &ctx.agent.who(), None, data) {
        Ok(s) => (StatusCode::OK, axum::Json(json!({ "seq": s.seq, "docket": id }))).into_response(),
        Err(e) => bad(e),
    }
}

/// `GET /agent/v1/whoami`: the remote agent's address, docket, binding, and worker.
async fn whoami(Extension(ctx): Extension<Ctx>) -> Response {
    if let Err(r) = grant(&ctx, AgentGrant::Brief) {
        return r;
    }
    (
        StatusCode::OK,
        axum::Json(json!({
            "addr": ctx.agent.addr(),
            "docket": ctx.agent.docket,
            "agent": true,
            "binding": ctx.agent.binding.hex(),
            "worker": ctx.agent.worker_label,
        })),
    )
        .into_response()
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

/// The run's repo: its Git workspace's, from the spec; else what its
/// worker read from the run's own folder and put in the body it signed
/// (the control plane can't see a folder on another Mac). A caller's own
/// `repo` never reaches here through a worker, which writes it itself.
fn run_repo(shared: &Shared, ctx: &Ctx, body_repo: Option<&str>) -> Option<String> {
    let spec = cs::run(shared.lock().store.conn(), ctx.agent.run).ok().flatten().and_then(|r| r.spec().ok());
    if let Some(crate::execution::spec::WorkspaceSpec::Git { repo, .. }) = spec.map(|s| s.workspace) {
        return Some(repo);
    }
    ctx.via.and(body_repo.map(str::trim).filter(|r| crate::memory::valid_repo(r)).map(str::to_string))
}

/// `POST /agent/v1/recall`: memory, as `wh recall` reads it, from the run's
/// repo only: an `id` of another repo's is not found, and `all` (the
/// memories not yet accepted) is a person's.
async fn recall(State(shared): State<Shared>, Extension(ctx): Extension<Ctx>, axum::Json(r): axum::Json<RecallReq>) -> Response {
    if let Err(r) = grant(&ctx, AgentGrant::Recall) {
        return r;
    }
    if r.all {
        return error(api_error(ErrorCode::Forbidden, "A run's wh recalls what's handed out: the memories waiting for you are yours to read."));
    }
    let Some(repo) = run_repo(&shared, &ctx, r.repo.as_deref()) else {
        return error(api_error(ErrorCode::Malformed, "This run's folder isn't a repo Wheelhouse knows: it has no memories to recall."));
    };
    if let Some(id) = r.id.as_deref() {
        let theirs = crate::memory::get(shared.lock().store.conn(), id).ok().flatten().is_some_and(|m| m.repo == repo);
        if !theirs {
            return error(api_error(ErrorCode::NotFound, format!("No memory {id} in {repo}.")));
        }
    }
    let req = crate::server::MemoryRecall { query: r.query, id: r.id, repo: Some(repo), cwd: None, limit: r.limit, all: false, block: None, mode: r.mode };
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
    // A proposal for the run's own repo, whatever the body named.
    let Some(repo) = run_repo(&shared, &ctx, Some(&w.repo)) else {
        return error(api_error(ErrorCode::Malformed, "This run's folder isn't a repo Wheelhouse knows: it has nowhere to keep a memory."));
    };
    let mut w = w;
    w.repo = repo;
    let rb = reported_by(&ctx);
    let done = {
        let mut core = shared.lock();
        crate::memory::remember_with(&mut core, &ctx.agent.who(), w, Some(rb))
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
struct ForgetReq {
    id: String,
    #[serde(default)]
    why: Option<String>,
    #[serde(default)]
    repo: Option<String>,
}

/// `POST /agent/v1/memory/forget`: retire an agent-tier memory in the run's
/// own repo (`wh forget`). Refuses accepted person memories and cross-repo IDs.
async fn memory_forget(State(shared): State<Shared>, Extension(ctx): Extension<Ctx>, axum::Json(r): axum::Json<ForgetReq>) -> Response {
    if let Err(r) = grant(&ctx, AgentGrant::Remember) {
        return r;
    }
    let Some(repo) = run_repo(&shared, &ctx, r.repo.as_deref()) else {
        return error(api_error(ErrorCode::Malformed, "This run's folder isn't a repo Wheelhouse knows: it has no memories to forget."));
    };
    let rb = reported_by(&ctx);
    let done = {
        let mut core = shared.lock();
        let belongs = crate::memory::get(core.store.conn(), &r.id).ok().flatten().is_some_and(|m| m.repo == repo);
        if !belongs {
            return error(api_error(ErrorCode::NotFound, format!("No memory {} in {repo}.", r.id)));
        }
        crate::memory::forget_with(&mut core, &ctx.agent.who(), &r.id, r.why.as_deref(), Some(rb))
    };
    match done {
        Ok(v) => (StatusCode::OK, axum::Json(v)).into_response(),
        Err(e) => bad(e),
    }
}

#[derive(Deserialize)]
struct MemoryContextReq {
    event: String,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    payload: Value,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    memory: Option<String>,
    #[serde(default)]
    memory_auto: Option<bool>,
}

/// Shared centralized memory-context lookup for remote hooks (`POST /agent/v1/memory/context`,
/// direct-sandbox `POST /agent/v1/hook`, and thin-worker `POST /worker/v1/memory/context`).
/// Runs `memory_find::find` off the hub lock.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn memory_context_lookup(
    shared: &Shared,
    event: &str,
    agent: &str,
    payload: &Value,
    repo: &str,
    docket: Option<&str>,
    block_key: &str,
    fallback_session: Option<&str>,
    memory_mode: Option<&str>,
    memory_auto: Option<bool>,
) -> Option<String> {
    let by = tokio::time::Instant::now() + Duration::from_millis(3_500);
    let mode = crate::memory::Mode::pick(memory_mode);
    let auto = crate::memory::auto_pick(memory_auto);
    if !crate::memory::wanted(agent, event, mode, auto) {
        return None;
    }
    let p = if payload["payload"].is_object() { &payload["payload"] } else { payload };
    if crate::memory::skip_hook(event, p) {
        return None;
    }
    let prompt = p["prompt"].as_str().or_else(|| p["lastUserInput"].as_str());
    let session = p["session_id"]
        .as_str()
        .or_else(|| p["thread_id"].as_str())
        .or_else(|| p["thread-id"].as_str())
        .or_else(|| p["conversationId"].as_str())
        .filter(|s| !s.is_empty())
        .or(fallback_session);
    let ask = crate::memory::HookAsk { event, agent, mode, auto, repo: Some(repo.to_string()), docket, block: block_key, prompt, session };
    let found = if crate::memory::is_prompt_event(event) {
        match prompt.filter(|q| !q.trim().is_empty() && !crate::agents::from_the_harness(q)) {
            Some(q) => match crate::memory_find::find(shared, repo, q, crate::memory::HANDED, true, 3, by).await {
                Ok(f) => crate::memory::hand_hits(&mut shared.lock(), &ask, &f.hits, &f.how),
                Err(e) => Err(e),
            },
            None => Ok(None),
        }
    } else {
        crate::memory::on_hook(&mut shared.lock(), &ask)
    };
    match found {
        Ok(text) => text,
        Err(e) => {
            say!("memory for remote {block_key}: {e:#}");
            None
        }
    }
}

/// Shared centralized memory-context lookup for remote hooks (`POST /agent/v1/memory/context`
/// and direct-sandbox `POST /agent/v1/hook`). Runs `memory_find::find` off the hub lock.
#[allow(clippy::too_many_arguments)]
async fn memory_context_for_hook(
    shared: &Shared,
    ctx: &Ctx,
    event: &str,
    agent_name: Option<&str>,
    payload: &Value,
    body_repo: Option<&str>,
    memory_mode: Option<&str>,
    memory_auto: Option<bool>,
) -> Option<String> {
    let agent = agent_name.filter(|s| !s.is_empty()).unwrap_or(&ctx.agent.app);
    let repo = run_repo(shared, ctx, body_repo)?;
    let block_key = live::message_key(ctx.agent.binding);
    memory_context_lookup(shared, event, agent, payload, &repo, Some(&ctx.agent.docket), &block_key, ctx.agent.session.as_deref(), memory_mode, memory_auto).await
}

/// `POST /agent/v1/memory/context`: synchronous centralized memory hand-out for
/// both Mac workers and direct sandboxes on `SessionStart` / `UserPromptSubmit`.
/// When called through a signed host worker (`x-wh-worker`), attaches
/// `x-wh-control-sig` over `exchange_reply_lines` so the worker verifies response authenticity.
async fn memory_context(
    State(shared): State<Shared>,
    Extension(ctx): Extension<Ctx>,
    via: Option<Extension<super::worker_api::Authed>>,
    axum::Json(r): axum::Json<MemoryContextReq>,
) -> Response {
    if let Err(r) = grant(&ctx, AgentGrant::Hook) {
        return r;
    }
    if let Err(r) = grant(&ctx, AgentGrant::Recall) {
        return r;
    }
    let context = memory_context_for_hook(&shared, &ctx, &r.event, r.agent.as_deref(), &r.payload, r.repo.as_deref(), r.memory.as_deref(), r.memory_auto).await;
    let reply = match context {
        Some(text) => json!({ "context": text }),
        None => json!({}),
    };
    let Ok(bytes) = serde_json::to_vec(&reply) else {
        return failed(anyhow::anyhow!("serializing memory context reply"));
    };
    let mut res = (StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], bytes.clone()).into_response();
    if let Some(Extension(who)) = via {
        let links = shared.lock().workers.clone();
        if let Some(session) = links.session_of(who.worker) {
            let key = {
                let mut core = shared.lock();
                super::enroll::control_key(&mut core).ok()
            };
            if let Some(key) = key {
                let sig = super::enroll::sign_lines(&key, &crate::execution::wire::exchange_reply_lines(who.control, session, &bytes));
                if let Ok(v) = axum::http::HeaderValue::from_str(&sig) {
                    res.headers_mut().insert("x-wh-control-sig", v);
                }
            }
        }
    }
    res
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
    if let Err(ms) = NOTES.take(ctx.agent.binding, "note", 2.0, 30.0) {
        return slow(ms);
    }
    let body = r.body.trim();
    if body.is_empty() {
        return error(api_error(ErrorCode::Malformed, "An empty note."));
    }
    let mut core = shared.lock();
    if let Err(e) = check_blind_note(core.store.conn(), &ctx) {
        return error(e);
    }
    match core.append(&ctx.agent.docket, "note", &ctx.agent.who(), Some(body.to_string()), json!({ "reported_by": reported_by(&ctx) })) {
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
    if let Err(ms) = NOTES.take(ctx.agent.binding, "note", 2.0, 30.0) {
        return slow(ms);
    }
    let mut core = shared.lock();
    if let Err(e) = check_blind_message(&core, &ctx, &r.to) {
        return error(e);
    }
    if let Err(e) = may_message(&core, &ctx, &r.to) {
        return error(e);
    }
    let from = ctx.agent.caller();
    match crate::messages::send_on(&mut core, &from, Some(&ctx.agent.docket), &r.to, r.subject, &r.body, r.options, Value::Null) {
        Ok(m) => (StatusCode::OK, axum::Json(crate::messages::view(&core, &m))).into_response(),
        Err(e) => bad(e),
    }
}

/// A run's `wh` reaches you, its own docket (`@D-12`), and the agents
/// on its own docket by their address; nothing else.
fn may_message(core: &crate::hub::Core, ctx: &Ctx, to: &str) -> std::result::Result<(), ApiError> {
    let to = to.trim();
    let own = &ctx.agent.docket;
    let ok = if to == crate::messages::ME {
        true
    } else if to.starts_with('@') {
        crate::messages::docket_addr(to, &core.fleet).is_some_and(|d| d == *own)
    } else {
        crate::messages::resolve(core, to, None).is_ok_and(|p| crate::agents::docket_of(core, &p.block_id).as_deref() == Some(own.as_str()))
    };
    if ok { Ok(()) } else { Err(api_error(ErrorCode::Forbidden, format!("This run's wh reaches its own docket ({own}) and you: message other dockets from the Studio."))) }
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
    // Its own messages, by its binding's key, never by the address it shows.
    let key = live::message_key(ctx.agent.binding);
    let msg = core.store.message(n).ok().flatten();
    let Some(msg) = msg.filter(|m| m.to_block.as_deref() == Some(key.as_str()) || m.from_block.as_deref() == Some(key.as_str())) else {
        return error(api_error(ErrorCode::NotFound, format!("#{n} isn't to or from this run's agent.")));
    };
    if let Err(e) = check_blind_reply(core.store.conn(), &ctx, &msg) {
        return error(e);
    }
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
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            // A message, or messages missed (lagged): read again.
            Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
            // The hub's events are gone (it's stopping): never spin on them.
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => return error(api_error(ErrorCode::Unavailable, "The control plane is stopping: wait again.")),
            Err(_) => {
                let mut e = api_error(ErrorCode::Unavailable, "Nothing came before the timeout.");
                e.retry_after_ms = None;
                return (StatusCode::REQUEST_TIMEOUT, axum::Json(json!({ "error": e }))).into_response();
            }
        }
    }
}

/// `GET /agent/v1/messages`: `wh inbox` for the run's agent.
async fn messages_list(State(shared): State<Shared>, Extension(ctx): Extension<Ctx>) -> Response {
    if let Err(r) = grant(&ctx, AgentGrant::Wait) {
        return r;
    }
    let core = shared.lock();
    let who = ctx.agent.caller();
    match crate::messages::inbox(&core, &who) {
        Ok(list) => (StatusCode::OK, axum::Json(json!(list.iter().map(|m| crate::messages::view(&core, m)).collect::<Vec<_>>()))).into_response(),
        Err(e) => failed(e),
    }
}

/// `GET /agent/v1/messages/{n}`: `wh read N`, only for a message addressed to
/// or sent by this run's agent.
async fn messages_read(State(shared): State<Shared>, Extension(ctx): Extension<Ctx>, Path(n): Path<i64>) -> Response {
    if let Err(r) = grant(&ctx, AgentGrant::Wait) {
        return r;
    }
    let mut core = shared.lock();
    let key = live::message_key(ctx.agent.binding);
    let msg = core.store.message(n).ok().flatten();
    let Some(msg) = msg.filter(|m| m.to_block.as_deref() == Some(key.as_str()) || m.from_block.as_deref() == Some(key.as_str())) else {
        return error(api_error(ErrorCode::NotFound, format!("#{n} isn't to or from this run's agent.")));
    };
    if let Err(e) = check_blind_reply(core.store.conn(), &ctx, &msg) {
        return error(e);
    }
    let who = ctx.agent.caller();
    match crate::messages::read(&mut core, &who, n) {
        Ok(m) => (StatusCode::OK, axum::Json(crate::messages::view(&core, &m))).into_response(),
        Err(e) => bad(e),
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
    if let Err(e) = check_blind_note(core.store.conn(), &ctx) {
        return error(e);
    }
    let rb = reported_by(&ctx);
    match crate::server::attach_as_reported(&mut core, &ctx.agent.docket, &ctx.agent.caller(), r, Some(rb)) {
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
    if let Err(e) = check_blind_read(core.store.conn(), &ctx) {
        return error(e);
    }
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
    if let Err(e) = check_blind_read(core.store.conn(), &ctx) {
        return error(e);
    }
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
    agent: Option<String>,
    #[serde(default)]
    payload: Value,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    memory: Option<String>,
    #[serde(default)]
    memory_auto: Option<bool>,
}

/// `POST /agent/v1/hook`: a hook from an agent that reaches the control
/// plane directly (a sandbox). Through a worker, hooks come as `Hook`
/// events on the attempt's stream instead; both apply through
/// `control::live::hook`. Also computes & returns centralized memory
/// context for `SessionStart` / `UserPromptSubmit` in one round trip.
async fn hook(State(shared): State<Shared>, Extension(ctx): Extension<Ctx>, axum::Json(r): axum::Json<HookReq>) -> Response {
    if let Err(r) = grant(&ctx, AgentGrant::Hook) {
        return r;
    }
    // A Mac's worker sends hooks as events on the run's stream.
    if ctx.via.is_some() {
        return error(api_error(ErrorCode::Forbidden, "A worker sends its run's hooks as Hook events, on its exchange."));
    }
    if crate::memory::is_subagent_hook(&r.payload) {
        return (StatusCode::OK, axum::Json(json!({ "docket": ctx.agent.docket }))).into_response();
    }
    let committed = {
        let mut core = shared.lock();
        let live = core.live.clone();
        let session = r.payload["session_id"]
            .as_str()
            .or_else(|| r.payload["thread_id"].as_str())
            .or_else(|| r.payload["thread-id"].as_str())
            .or_else(|| r.payload["conversationId"].as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let res = core.commit(&[Who::Hub, Who::Owner], |tx, s| live::hook(tx, s, &live, ctx.agent.attempt, &r.event, session.as_deref(), &r.payload));
        match res {
            Ok((outcome, _)) => {
                if let Some(turn) = outcome.turn {
                    let _ = core.events.send(turn.to_json());
                }
                core.live_changed();
                Ok(())
            }
            Err(e) => Err(e),
        }
    };
    if let Err(e) = committed {
        return bad(e);
    }
    let context = if ctx.scope.grants.contains(&AgentGrant::Recall) {
        memory_context_for_hook(&shared, &ctx, &r.event, r.agent.as_deref(), &r.payload, r.repo.as_deref(), r.memory.as_deref(), r.memory_auto).await
    } else {
        None
    };
    let mut out = json!({ "docket": ctx.agent.docket });
    if let Some(text) = context {
        out["context"] = json!(text);
    }
    (StatusCode::OK, axum::Json(out)).into_response()
}

#[derive(Deserialize)]
struct ShareReq {
    port: u16,
    /// The preview's address, on the worker that serves it: its worker
    /// opened it on its own loopback service.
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

#[derive(Deserialize)]
struct ChecksQ {
    #[serde(default)]
    repo: Option<String>,
}

/// `GET /agent/v1/checks`: Studio's configured check specs for the run's repo,
/// so remote workers run Studio's checks without needing a local `build.lua`.
async fn checks_list(State(shared): State<Shared>, Extension(ctx): Extension<Ctx>, Query(q): Query<ChecksQ>) -> Response {
    if let Err(r) = grant(&ctx, AgentGrant::Checks) {
        return r;
    }
    let Some(repo) = run_repo(&shared, &ctx, q.repo.as_deref()) else {
        return error(api_error(ErrorCode::InvalidState, "This run's folder isn't in one of Build's repos, so it has no checks."));
    };
    let cfg = match crate::build::config(&shared) {
        Ok(c) => c,
        Err(e) => return error(api_error(ErrorCode::InvalidState, format!("Studio's build settings don't read: {e:#}"))),
    };
    let Some(r) = cfg.repos.get(&repo) else {
        return error(api_error(ErrorCode::InvalidState, format!("{repo} isn't in one of Build's repos, so it has no checks.")));
    };
    (StatusCode::OK, axum::Json(json!({ "repo": repo, "checks": r.checks }))).into_response()
}

/// One check the worker ran, as it reports it.
#[derive(Deserialize)]
struct CheckReq {
    name: String,
    command: String,
    head: String,
    #[serde(default)]
    dirty: bool,
    #[serde(default)]
    exit: Option<i32>,
    ms: u64,
    #[serde(default)]
    timeout_s: Option<u32>,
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
    let out_digest = crate::execution::ids::Digest::parse(&out).expect("valid sha256 digest");
    let (body, data) =
        crate::control::checks::agent_check_report(&name, &command, r.timeout_s.unwrap_or(1200), &head, r.dirty, ok, r.exit, r.ms, &out_digest, worker, &ctx.agent.worker_label);
    match core.append_with(&ctx.agent.docket, "observed", &Who::Hub, Some(body), data, vec![out]) {
        Ok(s) => {
            core.live_changed();
            (StatusCode::OK, axum::Json(json!({ "seq": s.seq, "id": s.id }))).into_response()
        }
        Err(e) => bad(e),
    }
}

#[cfg(test)]
mod blind_tests;
#[cfg(test)]
mod r2;
#[cfg(test)]
mod r2_api;
#[cfg(test)]
mod r3;
#[cfg(test)]
mod r5;
#[cfg(test)]
mod r6;
#[cfg(test)]
mod s141_t14;
#[cfg(test)]
pub(crate) mod tests;
