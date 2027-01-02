//! Provider owner routes and sandbox lifecycle helpers.
//!
//! - `GET /api/v1/providers`: every non-revoked provider as `ProviderView`.
//! - `GET /api/v1/providers/{provider}`: one provider by ID or label.
//! - `POST /api/v1/providers/{provider}/commands`: drain, undrain, revoke, or
//!   grant, checked against `expected_revision` and idempotent by `command_id`
//!   through `exec_owner_commands` (subject `provider:<id>`).
//! - Sandbox helpers: upserting a sandbox's derived `exec_workers` row, waking
//!   a suspended sandbox (`Wake`), and releasing an idle sandbox
//!   (`ReleaseSandbox {keep_volume}`).

// The API's own error body is answered as it is: it isn't boxed.
#![allow(clippy::result_large_err)]

use anyhow::{Result, anyhow};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Digest as _;

use super::accept::api_error;
use super::admit::{self, Effects, End};
use super::enroll::{self, GrantChange, WorkerAction, audit, check_provider_grant, error};
use super::store as cs;
use super::views;
use crate::execution::codes::{ApiError, ErrorCode, Outcome, ReasonCode};
use crate::execution::ids::{AttemptRef, CommandId, ProviderId, RunId, WorkerId};
use crate::execution::transition::{self as tr, Actor, Event};
use crate::execution::wire::{self, Command, Lane};
use crate::execution::worker::{Capabilities, Grant, TrustClass};
use crate::hub::{Shared, Who};

/// `GET /api/v1/providers`, `GET /api/v1/providers/{provider}`, and
/// `POST /api/v1/providers/{provider}/commands`.
pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/v1/providers", get(list_route))
        .route("/api/v1/providers/{provider}", get(one_route))
        .route("/api/v1/providers/{provider}/commands", post(command_route))
}

#[derive(Debug)]
struct Refused(ApiError);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.message)
    }
}

impl std::error::Error for Refused {}

fn refused(code: ErrorCode, message: impl Into<String>) -> anyhow::Error {
    Refused(api_error(code, message)).into()
}

fn unavailable(what: &str, e: &anyhow::Error) -> ApiError {
    let mut api = api_error(ErrorCode::Unavailable, "Wheelhouse couldn't do that just now. Try again.");
    say!("providers: {what} failed ({}): {e:#}", api.correlation);
    api.retry_after_ms = Some(1000);
    api
}

fn as_api(what: &str, e: anyhow::Error) -> ApiError {
    match e.downcast::<Refused>() {
        Ok(Refused(api)) => api,
        Err(e) => unavailable(what, &e),
    }
}

/// Find a provider by its ID or label, the live one first.
pub fn provider_named(c: &Connection, name: &str) -> Result<Option<ProviderId>> {
    let trimmed = name.trim();
    let id: Option<String> = match ProviderId::parse(trimmed) {
        Ok(p) => Some(p.hex()),
        Err(_) => c.query_row("SELECT provider_id FROM exec_providers WHERE label = ?1 ORDER BY state = 'revoked', updated_at DESC LIMIT 1", [trimmed], |r| r.get(0)).optional()?,
    };
    id.map(|i| ProviderId::parse(&i).map_err(|e| anyhow!("{e}"))).transpose()
}

#[allow(clippy::result_large_err)]
fn owner(shared: &Shared, h: &HeaderMap, verified_owner: Option<&crate::control::auth::OwnerToken>) -> std::result::Result<(), ApiError> {
    let Some(_) = h.get(header::AUTHORIZATION) else {
        return Ok(());
    };
    if let Some(tok) = crate::control::auth::parse_bearer(h)
        && tok.starts_with(crate::control::auth::OWNER_TOKEN_PREFIX)
        && (verified_owner.is_some() || crate::control::auth::verify(shared, tok).is_some())
    {
        return Ok(());
    }
    Err(api_error(ErrorCode::Forbidden, "Provider routes are the owner's: an agent token can't use them."))
}

async fn list_route(State(shared): State<Shared>, owner_tok: Option<Extension<crate::control::auth::OwnerToken>>, headers: HeaderMap) -> Response {
    if let Err(e) = owner(&shared, &headers, owner_tok.as_deref()) {
        return error(e);
    }
    let sh = shared.clone();
    match tokio::task::spawn_blocking(move || list(&sh)).await {
        Ok(Ok(v)) => axum::Json(v).into_response(),
        Ok(Err(e)) => error(unavailable("listing providers", &e)),
        Err(e) => error(unavailable("listing providers", &anyhow!("{e}"))),
    }
}

/// `{providers: [ProviderView]}` on a reader (or under the lock in memory).
pub fn list(shared: &Shared) -> Result<Value> {
    let (readers, links, now) = {
        let core = shared.lock();
        (core.store.readers(), core.workers.clone(), core.clock.wall())
    };
    let read_all = |c: &Connection| -> Result<Vec<crate::execution::views::ProviderView>> {
        let mut st = c.prepare("SELECT provider_id FROM exec_providers WHERE state <> 'revoked' ORDER BY label")?;
        let ids: Vec<String> = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let p = ProviderId::parse(&id).map_err(|e| anyhow!("{id:?}: {e}"))?;
            if let Some(v) = views::provider_view(c, p, &links, &now)? {
                out.push(v);
            }
        }
        Ok(out)
    };
    let providers = match readers.read(read_all)? {
        Some(ps) => ps,
        None => read_all(shared.lock().store.conn())?,
    };
    Ok(json!({ "providers": providers }))
}

async fn one_route(State(shared): State<Shared>, Path(name): Path<String>, owner_tok: Option<Extension<crate::control::auth::OwnerToken>>, headers: HeaderMap) -> Response {
    if let Err(e) = owner(&shared, &headers, owner_tok.as_deref()) {
        return error(e);
    }
    let sh = shared.clone();
    match tokio::task::spawn_blocking(move || get_one(&sh, &name)).await {
        Ok(Ok(v)) => axum::Json(v).into_response(),
        Ok(Err(e)) => error(e),
        Err(e) => error(unavailable("reading a provider", &anyhow!("{e}"))),
    }
}

/// One provider's `ProviderView`, by ID or label.
pub fn get_one(shared: &Shared, name: &str) -> std::result::Result<crate::execution::views::ProviderView, ApiError> {
    let (readers, links, now) = {
        let core = shared.lock();
        (core.store.readers(), core.workers.clone(), core.clock.wall())
    };
    let read_one = |c: &Connection| -> Result<Option<crate::execution::views::ProviderView>> {
        let Some(p) = provider_named(c, name)? else { return Ok(None) };
        views::provider_view(c, p, &links, &now)
    };
    let found = match readers.read(read_one) {
        Ok(Some(v)) => v,
        Ok(None) => read_one(shared.lock().store.conn()).map_err(|e| unavailable("reading a provider", &e))?,
        Err(e) => return Err(unavailable("reading a provider", &e)),
    };
    found.ok_or_else(|| api_error(ErrorCode::NotFound, format!("There's no provider {}.", name.trim())))
}

/// `POST /api/v1/providers/{provider}/commands`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderCommand {
    pub command_id: CommandId,
    pub action: WorkerAction,
    pub expected_revision: u64,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub grant: Option<GrantChange>,
}

async fn command_route(
    State(shared): State<Shared>,
    Path(name): Path<String>,
    owner_tok: Option<Extension<crate::control::auth::OwnerToken>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(e) = owner(&shared, &headers, owner_tok.as_deref()) {
        return error(e);
    }
    let cmd: ProviderCommand = match serde_json::from_slice(&body) {
        Ok(c) => c,
        Err(e) => return error(api_error(ErrorCode::Malformed, format!("That isn't a provider command: {e}."))),
    };
    let sh = shared.clone();
    match tokio::task::spawn_blocking(move || command(&sh, &name, &cmd)).await {
        Ok(Ok(v)) => (StatusCode::OK, [(axum::http::header::CONTENT_TYPE, "application/json")], v).into_response(),
        Ok(Err(e)) => error(e),
        Err(e) => error(unavailable("a provider command", &anyhow!("{e}"))),
    }
}

/// Drain, undrain, revoke, or grant a provider, checked against
/// `expected_revision`, idempotent by `command_id` through `exec_owner_commands`.
pub fn command(shared: &Shared, name: &str, cmd: &ProviderCommand) -> std::result::Result<String, ApiError> {
    let mut body = json!({ "action": cmd.action, "expected_revision": cmd.expected_revision, "reason": cmd.reason });
    if let Some(g) = &cmd.grant {
        body["grant"] = json!(g);
    }
    let digest = crate::record::hex::encode(&sha2::Sha256::digest(serde_json::to_vec(&body).unwrap_or_default()));
    let mut core = shared.lock();
    let (links, now) = (core.workers.clone(), core.clock.wall());
    let res = core.commit(&[Who::Hub, Who::Owner], |tx, s| {
        let c = tx.conn();
        let Some(provider) = provider_named(c, name)? else {
            return Err(refused(ErrorCode::NotFound, format!("There's no provider {}.", name.trim())));
        };
        let subject = cs::provider_principal(provider);
        let had: Option<(String, String, String)> = c
            .query_row("SELECT subject, digest, response FROM exec_owner_commands WHERE principal = 'owner' AND command_id = ?1", [cmd.command_id.hex()], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?;
        if let Some((sub, d, response)) = had {
            if sub == subject && d == digest {
                return Ok((provider, Vec::new(), Vec::new(), response, false));
            }
            return Err(refused(ErrorCode::RequestConflict, "This command ID was used for another command: make a new one."));
        }
        let Some(row) = cs::provider(c, provider)? else {
            return Err(refused(ErrorCode::NotFound, format!("There's no provider {}.", name.trim())));
        };
        if row.revision != cmd.expected_revision {
            let mut e =
                api_error(ErrorCode::StaleRevision, format!("{} changed since revision {}: it's at {} now. Look again first.", row.label, cmd.expected_revision, row.revision));
            e.revision = Some(row.revision);
            return Err(Refused(e).into());
        }
        let at = now.clone();
        let reason = cmd.reason.clone().unwrap_or_default();
        let mut revoked_sandboxes = Vec::new();
        let mut ended_attempts = Vec::new();
        match (cmd.action, row.state.as_str()) {
            (_, "revoked") => return Err(refused(ErrorCode::InvalidState, format!("{} is revoked.", row.label))),
            (WorkerAction::Drain, "draining") | (WorkerAction::Undrain, "active") => {}
            (WorkerAction::Drain, _) => {
                c.execute("UPDATE exec_providers SET state = 'draining', updated_at = ?2 WHERE provider_id = ?1", params![provider.hex(), at])?;
                cs::outbox_push(c, &subject, Lane::Control, None, None, Command::Drain(wire::Drain { reason: reason.clone() }), &at)?;
            }
            (WorkerAction::Undrain, "draining") => {
                c.execute("UPDATE exec_providers SET state = 'active', updated_at = ?2 WHERE provider_id = ?1", params![provider.hex(), at])?;
                cs::outbox_push(c, &subject, Lane::Control, None, None, Command::Undrain, &at)?;
            }
            (WorkerAction::Undrain, _) => return Err(refused(ErrorCode::InvalidState, format!("{} isn't draining.", row.label))),
            (WorkerAction::Grant, _) => {
                let Some(change) = &cmd.grant else {
                    return Err(refused(ErrorCode::InvalidSpec, "Say what the grant is (grant)."));
                };
                let was: Grant = serde_json::from_str(&row.grant_json).map_err(|e| anyhow!("{}'s grant isn't one: {e}", row.label))?;
                let next = change.apply(&was);
                check_provider_grant(&row.label, &next)?;
                c.execute("UPDATE exec_providers SET grant_json = ?2, updated_at = ?3 WHERE provider_id = ?1", params![provider.hex(), serde_json::to_string(&next)?, at])?;
            }
            (WorkerAction::Revoke, _) => {
                if reason.trim().is_empty() {
                    return Err(refused(ErrorCode::InvalidSpec, "Say why it's revoked (--reason)."));
                }
                // Void pending commands; queue ReleaseSandbox for every sandbox first and
                // Revoke last (both in Lane::Control) so the revoked principal's sequence
                // ends with Revoke.
                c.execute("UPDATE exec_outbox SET state = 'void' WHERE principal = ?1 AND state = 'pending'", [&subject])?;
                c.execute("UPDATE exec_providers SET state = 'revoked', session_id = NULL, updated_at = ?2 WHERE provider_id = ?1", params![provider.hex(), at])?;
                // End unbound provider offers via A3 (requeued).
                let unbound: Vec<(String, u32)> = {
                    let mut st = c.prepare("SELECT run_id, n FROM exec_attempts WHERE provider_id = ?1 AND worker_id IS NULL AND phase = 'offered' ORDER BY created_at")?;
                    st.query_map([provider.hex()], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?
                };
                for (run, n) in unbound {
                    let me = AttemptRef { run: RunId::parse(&run).map_err(|e| anyhow!("{e}"))?, n };
                    let (Some(r), Some(a)) = (cs::run(tx.conn(), me.run)?, cs::attempt(tx.conn(), me)?) else { continue };
                    if let Ok(step) = tr::step(&a.attempt(), &Event::Revoked, Actor::Observer) {
                        admit::apply(
                            tx,
                            s,
                            &r,
                            &a,
                            step,
                            Effects { end: Some(End { retryable: true, ..End::new(Outcome::NotStarted, ReasonCode::WorkerRevoked) }), ..Default::default() },
                        )?;
                        ended_attempts.push(me);
                    }
                }
                // Revoke all sandboxes owned by this provider, their tokens,
                // and their attempts, and queue ReleaseSandbox before Revoke.
                let sandboxes: Vec<(String, Option<String>)> = {
                    let mut st = tx.conn().prepare("SELECT worker_id, sandbox FROM exec_workers WHERE provider_id = ?1 AND state <> 'revoked' ORDER BY created_at, worker_id")?;
                    st.query_map([provider.hex()], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?
                };
                for (wid, sbx) in sandboxes {
                    let w = WorkerId::parse(&wid).map_err(|e| anyhow!("{e}"))?;
                    let wp = cs::worker_principal(w);
                    tx.conn().execute("UPDATE exec_outbox SET state = 'void' WHERE principal = ?1 AND state = 'pending'", [&wp])?;
                    tx.conn().execute(
                        "UPDATE exec_workers SET state = 'revoked', session_id = NULL, volume_released_at = ?2, updated_at = ?2 WHERE worker_id = ?1",
                        params![w.hex(), at],
                    )?;
                    super::agent_api::revoke_worker(tx.conn(), w, &at)?;
                    ended_attempts.extend(enroll::revoked(tx, s, w)?);
                    for a in cs::held_on_worker(tx.conn(), w)? {
                        cs::release_held(tx.conn(), a, &at)?;
                    }
                    if let Some(sandbox) = sbx {
                        cs::outbox_push(
                            tx.conn(),
                            &subject,
                            Lane::Control,
                            None,
                            None,
                            Command::ReleaseSandbox(wire::ReleaseSandbox { sandbox, keep_volume: false, reason: None }),
                            &at,
                        )?;
                    }
                    revoked_sandboxes.push(w);
                }
                cs::outbox_push(tx.conn(), &subject, Lane::Control, None, None, Command::Revoke(wire::Revoke { reason: reason.clone() }), &at)?;
            }
        }
        let c = tx.conn();
        let action = match cmd.action {
            WorkerAction::Drain => "drain",
            WorkerAction::Undrain => "undrain",
            WorkerAction::Revoke => "revoke",
            WorkerAction::Grant => "grant",
        };
        audit(c, "owner", action, &subject, cmd.reason.as_deref(), &at)?;
        let view = serde_json::to_string(&views::provider_view(c, provider, &links, &at)?.ok_or_else(|| anyhow!("provider {provider} wasn't kept"))?)?;
        c.execute(
            "INSERT INTO exec_owner_commands (principal, command_id, subject, digest, response, created_at) VALUES ('owner', ?1, ?2, ?3, ?4, ?5)",
            params![cmd.command_id.hex(), subject, digest, view, at],
        )?;
        Ok((provider, revoked_sandboxes, ended_attempts, view, true))
    });
    match res {
        Ok(((provider, revoked_sandboxes, ended_attempts, view, fresh), _)) => {
            if fresh {
                let links = core.workers.clone();
                for me in &ended_attempts {
                    core.runs.clear_offer_queued(*me);
                    links.clear_offer_tracking(*me);
                    core.runs.changed(me.run);
                }
                core.runs.outbox.notify_waiters();
                core.runs.wake();
                if cmd.action == WorkerAction::Revoke {
                    for w in &revoked_sandboxes {
                        let cleared = core.live.clear_worker(*w);
                        if !cleared.is_empty() {
                            core.live_changed_for(&cleared);
                            for d in cleared {
                                let _ = core.events.send(json!({ "type": "docket", "docket": d }));
                            }
                        }
                    }
                }
                drop(core);
                if cmd.action == WorkerAction::Revoke {
                    links.forget_provider(provider);
                    for w in revoked_sandboxes {
                        links.forget(w);
                        links.poke(&cs::worker_principal(w));
                    }
                }
                links.poke(&cs::provider_principal(provider));
                say!("providers: {} {:?}", provider.short(), cmd.action);
            }
            Ok(view)
        }
        Err(e) => Err(as_api("a provider command", e)),
    }
}

// ---- sandbox lifecycle helpers ---------------------------------------------------------

/// Upsert the `exec_workers` row for a sandbox worker under its derived ID
/// `kind: sandbox`, `trust: sandbox`, the provider's grant, and
/// `receipt_key` (when provided by `CapacityReserved`). Keeps one row across
/// pod replacements (`exec_workers_sandbox`).
///
/// Rules:
/// - The provider must be `active` or `draining`.
/// - Never clears `quarantined`.
/// - When `receipt_key` differs from the existing row's key, raises `enrollment`,
///   archives the old enrollment's outbox/streams (cmd_seq restarts at 1),
///   retires the old key, revokes old tokens, and reactivates a `revoked` row.
/// - Never reactivates a `revoked` row when the key is unchanged or absent.
/// - Returns the row's current `EnrollmentGen`.
#[allow(clippy::too_many_arguments)]
pub fn upsert_sandbox_worker(
    c: &Connection,
    provider: ProviderId,
    sandbox: &str,
    worker: WorkerId,
    receipt_key: Option<&str>,
    receipt_pubkey: Option<&str>,
    pool_caps: Option<&Capabilities>,
    at: &str,
) -> Result<crate::execution::ids::EnrollmentGen> {
    let prov = cs::provider(c, provider)?.ok_or_else(|| anyhow!("no provider {provider}"))?;
    anyhow::ensure!(matches!(prov.state.as_str(), "active" | "draining"), "provider {} is {}, not active or draining", prov.label, prov.state);
    anyhow::ensure!(enroll::sandbox_name_ok(sandbox), "invalid sandbox name");
    let mut grant: Grant = serde_json::from_str(&prov.grant_json).unwrap_or(Grant {
        revision: 1,
        projects: Default::default(),
        roles: [crate::execution::spec::RoleKind::Agent].into(),
        pools: Default::default(),
        max_slots: 1,
        trust: TrustClass::Sandbox,
        labels: Default::default(),
    });
    grant.trust = TrustClass::Sandbox;
    let grant_s = serde_json::to_string(&grant)?;
    let label = format!("{}:{sandbox}", prov.label);
    let caps_s = pool_caps.map(serde_json::to_string).transpose()?;
    let existing = cs::worker(c, worker)?;
    match existing {
        Some(row) => {
            anyhow::ensure!(row.kind == "sandbox", "worker {worker} is not a sandbox row");
            if row.state == "quarantined" {
                // Quarantine holds until an owner revokes it.
                return Ok(row.enrollment);
            }
            let owner_revoked: bool = c.query_row("SELECT owner_revoked <> 0 FROM exec_workers WHERE worker_id = ?1", [worker.hex()], |r| r.get(0))?;
            if owner_revoked {
                // An owner's `wh workers revoke` on a sandbox row sticks permanently,
                // whatever receipt key the provider later presents; it must pick a new sandbox name.
                return Ok(row.enrollment);
            }
            let key_changed = match (receipt_key, row.key.as_deref()) {
                (Some(new_k), Some(old_k)) => new_k != old_k,
                (Some(_), None) => row.state == "revoked", // fresh key after a keyless revoked row raises enrollment
                (None, _) => false,
            };
            if row.state == "revoked" && !key_changed {
                // Never reactivate a revoked sandbox without a new receipt key.
                return Ok(row.enrollment);
            }
            let enrollment = if key_changed {
                let next = row.enrollment + 1;
                let wp = cs::worker_principal(worker);
                c.execute("UPDATE exec_outbox SET state = 'void' WHERE principal = ?1 AND state = 'pending'", [&wp])?;
                enroll::archive_principal(c, &wp, row.enrollment)?;
                enroll::worker_keys(c, worker, Some((row.enrollment, row.key.as_deref(), row.pubkey.as_deref())), next, receipt_key.unwrap(), receipt_pubkey, at)?;
                super::agent_api::revoke_worker(c, worker, at)?;
                c.execute(
                    "UPDATE exec_workers SET label = ?2, key = ?3, pubkey = ?4, enrollment = ?5, state = 'active', grant_json = ?6,
                       capabilities = COALESCE(?7, capabilities), provider_id = ?8, sandbox = ?9,
                       session_id = NULL, boot_id = NULL, connection = 0, commands_acked = 0, inventory_rev = 0,
                       obs_quality = 'unknown', volume_released_at = NULL, updated_at = ?10 WHERE worker_id = ?1",
                    params![worker.hex(), label, receipt_key, receipt_pubkey, i64::from(next), grant_s, caps_s, provider.hex(), sandbox, at],
                )?;
                next
            } else {
                let new_key = receipt_key.map(str::to_string).or(row.key.clone());
                let new_pub = if receipt_key.is_some() { receipt_pubkey.map(str::to_string) } else { row.pubkey.clone() };
                c.execute(
                    "UPDATE exec_workers SET label = ?2, key = COALESCE(?3, key), pubkey = ?4, grant_json = ?5,
                       capabilities = COALESCE(?6, capabilities), provider_id = ?7, sandbox = ?8, updated_at = ?9 WHERE worker_id = ?1",
                    params![worker.hex(), label, new_key, new_pub, grant_s, caps_s, provider.hex(), sandbox, at],
                )?;
                if let Some(k) = receipt_key {
                    enroll::worker_keys(c, worker, None, row.enrollment, k, receipt_pubkey, at)?;
                }
                row.enrollment
            };
            Ok(enrollment)
        }
        None => {
            c.execute(
                "INSERT INTO exec_workers (worker_id, kind, label, key, pubkey, enrollment, state, grant_json, capabilities, provider_id, sandbox, created_at, updated_at)
                 VALUES (?1, 'sandbox', ?2, ?3, ?4, 1, 'active', ?5, ?6, ?7, ?8, ?9, ?9)",
                params![worker.hex(), label, receipt_key, receipt_pubkey, grant_s, caps_s, provider.hex(), sandbox, at],
            )?;
            if let Some(k) = receipt_key {
                enroll::worker_keys(c, worker, None, 1, k, receipt_pubkey, at)?;
            }
            Ok(1)
        }
    }
}

/// Queue `Wake {sandbox}` to `worker`'s provider when `worker` is a sandbox,
/// atomically transitioning any `Suspended` attempt on `worker` to `Waking`
/// (with `obs_quality = 'waking', obs_reason = 'waking', obs_at = at`, firing
/// `exec_changes` triggers!). Idempotent when already `Waking` or when a
/// `Wake` for that sandbox is already pending on its provider's outbox.
/// Returns the provider ID if a wake applies.
pub fn wake_sandbox(c: &Connection, worker: WorkerId, at: &str) -> Result<Option<ProviderId>> {
    let Some((provider, sandbox)) = cs::sandbox_worker_info(c, worker)? else {
        return Ok(None);
    };
    let Some(prov) = cs::provider(c, provider)? else {
        return Ok(None);
    };
    if prov.state == "revoked" {
        return Ok(None);
    }
    let suspended: Vec<(String, u32)> = {
        let mut st = c.prepare("SELECT run_id, n FROM exec_attempts WHERE worker_id = ?1 AND phase = 'suspended' ORDER BY created_at, run_id, n")?;
        st.query_map([worker.hex()], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?
    };
    let mut transitioned = false;
    for (run_hex, n) in suspended {
        let me = AttemptRef { run: RunId::parse(&run_hex).map_err(|e| anyhow!("{e}"))?, n };
        let (Some(r), Some(a)) = (cs::run(c, me.run)?, cs::attempt(c, me)?) else { continue };
        if let Ok(step) = tr::step(&a.attempt(), &Event::WakeRequested, Actor::Control) {
            let mut next_a = a.clone();
            next_a.phase = step.to;
            next_a.reason = None;
            cs::put_attempt_moved(c, &a, &next_a, at, true)?;
            c.execute("UPDATE exec_attempts SET obs_quality = 'waking', obs_reason = 'waking', obs_at = ?3 WHERE run_id = ?1 AND n = ?2", params![me.run.hex(), me.n, at])?;
            if r.current_n == Some(a.n)
                && let Some(st) = tr::status_of(step.to)
            {
                let mut next_r = r.clone();
                next_r.status = st;
                cs::put_run_moved(c, &r, &next_r, at, true)?;
            }
            transitioned = true;
        }
    }
    let principal = cs::provider_principal(provider);
    let already_pending: bool = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM exec_outbox WHERE principal = ?1 AND state = 'pending'
           AND json_valid(body) AND json_extract(body, '$.body.type') = 'wake' AND json_extract(body, '$.body.body.sandbox') = ?2)",
        params![principal, sandbox],
        |r| r.get(0),
    )?;
    let already_waking: bool =
        !transitioned && c.query_row("SELECT EXISTS (SELECT 1 FROM exec_attempts WHERE worker_id = ?1 AND phase = 'waking')", [worker.hex()], |r| r.get(0))?;
    if !already_pending && !already_waking {
        cs::outbox_push(c, &principal, Lane::Control, None, None, Command::Wake(wire::Wake { sandbox }), at)?;
    }
    Ok(Some(provider))
}

/// Queue `ReleaseSandbox {sandbox, keep_volume}` to `worker`'s provider once
/// `worker` has no other live attempts. `keep_volume` follows
/// the docket's state (open -> true, closed -> false).
pub fn release_sandbox_if_idle(c: &Connection, worker: WorkerId, keep_volume: bool, at: &str) -> Result<Option<ProviderId>> {
    release_sandbox_if_idle_with_reason(c, worker, keep_volume, None, at)
}

/// Queue `ReleaseSandbox {sandbox, keep_volume, reason}` to `worker`'s provider
/// once `worker` has no other live attempts.
pub fn release_sandbox_if_idle_with_reason(c: &Connection, worker: WorkerId, keep_volume: bool, reason: Option<String>, at: &str) -> Result<Option<ProviderId>> {
    let Some((provider, sandbox)) = cs::sandbox_worker_info(c, worker)? else {
        return Ok(None);
    };
    let Some(prov) = cs::provider(c, provider)? else {
        return Ok(None);
    };
    if prov.state == "revoked" {
        return Ok(None);
    }
    if !keep_volume {
        let already_released: bool = c.query_row("SELECT volume_released_at IS NOT NULL FROM exec_workers WHERE worker_id = ?1", [worker.hex()], |r| r.get(0))?;
        if already_released {
            return Ok(None);
        }
    }
    let live: i64 = c.query_row("SELECT COUNT(*) FROM exec_attempts WHERE worker_id = ?1 AND phase <> 'ended'", [worker.hex()], |r| r.get(0))?;
    if live > 0 {
        return Ok(None);
    }
    let principal = cs::provider_principal(provider);
    cs::outbox_push(c, &principal, Lane::Run, None, None, Command::ReleaseSandbox(wire::ReleaseSandbox { sandbox, keep_volume, reason }), at)?;
    if !keep_volume {
        c.execute("UPDATE exec_workers SET volume_released_at = ?2 WHERE worker_id = ?1", params![worker.hex(), at])?;
    }
    Ok(Some(provider))
}

/// When a docket is closed (`done`) or dropped (`dropped`), queue
/// `ReleaseSandbox { keep_volume: false }` for every idle sandbox whose latest
/// attempt affinity is that docket. Returns the providers to poke.
pub fn release_docket_sandboxes(c: &Connection, docket: &str, at: &str) -> Result<Vec<ProviderId>> {
    let workers: Vec<String> = {
        let mut st = c.prepare(
            "SELECT DISTINCT w.worker_id
             FROM exec_workers w
             JOIN exec_attempts a ON a.worker_id = w.worker_id
             JOIN exec_runs r ON r.run_id = a.run_id
             WHERE w.kind = 'sandbox'
               AND w.state <> 'revoked'
               AND w.volume_released_at IS NULL
               AND r.docket = ?1
               AND NOT EXISTS (
                 SELECT 1 FROM exec_attempts live
                 WHERE live.worker_id = w.worker_id AND live.phase <> 'ended'
               )
               AND NOT EXISTS (
                 SELECT 1 FROM exec_attempts newer
                 JOIN exec_runs nr ON nr.run_id = newer.run_id
                 WHERE newer.worker_id = w.worker_id
                   AND newer.created_at > a.created_at
                   AND nr.docket <> ?1
               )",
        )?;
        st.query_map([docket], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
    };
    let mut providers = Vec::new();
    for wid in workers {
        let w = WorkerId::parse(&wid).map_err(|e| anyhow!("{e}"))?;
        let Some((provider, sandbox)) = cs::sandbox_worker_info(c, w)? else { continue };
        let principal = cs::provider_principal(provider);
        let already: bool = c.query_row(
            "SELECT EXISTS (SELECT 1 FROM exec_outbox WHERE principal = ?1 AND state = 'pending'
               AND json_valid(body)
               AND json_extract(body, '$.body.type') = 'release_sandbox'
               AND json_extract(body, '$.body.body.sandbox') = ?2
               AND json_extract(body, '$.body.body.keep_volume') = 0)",
            params![principal, sandbox],
            |r| r.get(0),
        )?;
        if already {
            continue;
        }
        if let Some(p) = release_sandbox_if_idle(c, w, false, at)?
            && !providers.contains(&p)
        {
            providers.push(p);
        }
    }
    Ok(providers)
}

/// A candidate-driven query for idle sandboxes whose latest attempt's
/// docket is closed (`done`) or dropped (`dropped`). Starts from the partial index
/// `exec_workers_unreleased_sandbox`, checks `exec_attempts_worker` for live attempts,
/// seeks the single latest attempt via `exec_attempts_worker_latest`, and only then
/// reads that docket's status (paying ~0 on host-only stores).
pub(crate) const CLOSED_DOCKET_SANDBOXES_SQL: &str = "
  SELECT w.worker_id
  FROM exec_workers w
  WHERE w.kind = 'sandbox'
    AND w.state <> 'revoked'
    AND w.volume_released_at IS NULL
    AND NOT EXISTS (
      SELECT 1 FROM exec_attempts live
      WHERE live.worker_id = w.worker_id AND live.phase <> 'ended'
    )
    AND (
      SELECT CASE WHEN json_valid(d.state) THEN COALESCE(json_extract(d.state, '$.status'), '') ELSE '' END
      FROM exec_attempts a
      JOIN exec_runs r ON r.run_id = a.run_id
      JOIN dockets d ON d.id = r.docket
      WHERE a.worker_id = w.worker_id
      ORDER BY a.created_at DESC, a.rowid DESC
      LIMIT 1
    ) IN ('done', 'dropped')
";

/// Read-only check for whether `sweep_closed_docket_sandboxes` has work to do.
pub fn has_closed_docket_sandboxes(c: &Connection) -> Result<bool> {
    let sql = format!("SELECT EXISTS ({CLOSED_DOCKET_SANDBOXES_SQL})");
    Ok(c.query_row(&sql, [], |r| r.get(0))?)
}

/// An idempotent periodic sweep for idle sandboxes whose latest
/// attempt's docket is closed (`done`) or dropped (`dropped`), catching closes
/// that arrived by replication (`store.insert_ordered_batch` / `insert_ordered`)
/// without passing through `Core::commit`.
pub fn sweep_closed_docket_sandboxes(c: &Connection, at: &str) -> Result<Vec<ProviderId>> {
    let workers: Vec<String> = {
        let mut st = c.prepare(CLOSED_DOCKET_SANDBOXES_SQL)?;
        st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
    };
    let mut providers = Vec::new();
    for wid in workers {
        let w = WorkerId::parse(&wid).map_err(|e| anyhow!("{e}"))?;
        if let Some(p) = release_sandbox_if_idle(c, w, false, at)?
            && !providers.contains(&p)
        {
            providers.push(p);
        }
    }
    Ok(providers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    use crate::control::{agent_api, enroll, worker_api};
    use crate::execution::binding::BindingState;
    use crate::execution::ids::{ActivationId, BindingId, BootId, ControlId, CorrelationId, OfferId};
    use crate::execution::state::{ActivationMode, AttemptPhase};
    use crate::execution::transition::AttemptKind;
    use crate::execution::wire::{CapacityNow, Cursors, ExchangeRequest, Inventory, Principal, Register};
    use crate::record::keys::Key;

    fn test_hub() -> (Shared, ControlId) {
        let shared = crate::control::worker_api::tests::hub();
        let control = {
            let core = shared.lock();
            cs::control_id(core.store.conn()).unwrap()
        };
        (shared, control)
    }

    fn enroll_provider(shared: &Shared, label: &str, seed: u8) -> (ProviderId, Key) {
        let grant = enroll::GrantInput {
            projects: ["*".into()].into(),
            roles: [crate::execution::spec::RoleKind::Agent].into(),
            pools: [format!("{label}:rex-claude")].into(),
            ..Default::default()
        };
        let inv =
            enroll::invite(shared, enroll::InviteRequest { label: label.into(), kind: enroll::EnrollKind::Provider, rotate: false, grant: Some(grant), ttl_s: None }).unwrap();
        let key = Key::from_seed("prov", &[seed; 32]).unwrap();
        let enrolled = enroll::enroll(
            shared,
            &enroll::Enroll {
                v: 1,
                code: inv.code,
                kind: enroll::EnrollKind::Provider,
                key: key.keyid(),
                pubkey: key.pubkey_base64(),
                label: label.into(),
                capabilities: None,
                prior: None,
            },
        )
        .unwrap();
        (ProviderId(enrolled.worker.0), key)
    }

    fn setup_running_sandbox(shared: &Shared, control: ControlId, provider: ProviderId, sandbox: &str, pkey: &Key) -> (WorkerId, BootId, AttemptRef, String, String) {
        let worker = enroll::sandbox_worker(provider, sandbox);
        let boot = BootId(cs::new_id());
        let at = crate::time::now_ms();
        let sbx_key = Key::from_seed("sbx", &[44u8; 32]).unwrap();
        let (attempt, secret) = shared
            .lock()
            .commit(&[Who::Hub, Who::Owner], |tx, s| {
                let docket = "D-99".to_string();
                let open = s.sign(tx, &docket, "open", &Who::Owner, Some("test".into()), json!({ "title": "test" }), Vec::new())?;
                tx.append_staged(&open)?;
                let c = tx.conn();
                upsert_sandbox_worker(c, provider, sandbox, worker, Some(&sbx_key.keyid()), sbx_key.pubkey_base64().as_deref(), None, &at)?;
                let mut spec = crate::control::admit::tests::spec_a();
                spec.placement = crate::execution::spec::Placement::Pool { pool: "yard:rex-claude".into(), requires: Default::default() };
                let run_id = RunId(cs::new_id());
                let spec_json = serde_json::to_string(&spec)?;
                let digest = crate::execution::digest::spec_digest(&spec);
                c.execute(
                    "INSERT INTO exec_runs (run_id, docket, ordinal, role_kind, spec_digest, spec, policy, principal, origin, desired, status, revision, current_n, holds_role, created_at, updated_at, queue_seq, queued_at)
                     VALUES (?1, ?2, 1, 'agent', ?3, ?4, '{}', 'owner', 'api', 'run', 'running', 1, 1, 1, ?5, ?5, 1, ?5)",
                    params![run_id.hex(), docket, digest.as_str(), spec_json, at],
                )?;
                let me = AttemptRef { run: run_id, n: 1 };
                cs::insert_attempt(
                    c,
                    &cs::NewAttempt {
                        run_id,
                        n: 1,
                        worker_id: worker,
                        kind: AttemptKind::Remote,
                        phase: AttemptPhase::Running,
                        offer_id: Some(OfferId(cs::new_id())),
                        workspace_key: Some("git:acme/api:isolated:1"),
                        placement: None,
                        at: &at,
                    },
                )?;
                let binding = BindingId(cs::new_id());
                cs::insert_binding(
                    c,
                    &cs::NewBinding {
                        binding_id: binding,
                        attempt: me,
                        generation: 1,
                        worker_id: worker,
                        instance: "sbx-rex",
                        session: Some("wheelhouse"),
                        window: Some("1"),
                        block: Some("blk-sbx"),
                        label: "D-99",
                        agent_session: None,
                        activation: ActivationMode::Required,
                        correlation: Some(CorrelationId(cs::new_id())),
                        state: BindingState::Live,
                        at: &at,
                    },
                )?;
                let act = ActivationId(cs::new_id());
                c.execute(
                    "INSERT INTO exec_activations (activation_id, binding_id, run_id, n, intent_revision, state, issued_at, settled_at)
                     VALUES (?1, ?2, ?3, ?4, 1, 'consumed', ?5, ?5)",
                    params![act.hex(), binding.hex(), run_id.hex(), 1, at],
                )?;
                let secret = format!("whrun1_{}", "a".repeat(43));
                let hash = crate::record::hex::encode(&sha2::Sha256::digest(secret.as_bytes()));
                agent_api::claim(c, worker, &agent_api::ClaimReq { activation: act, generation: 1, hash })?.unwrap();
                Ok((me, secret))
            })
            .unwrap()
            .0;
        let now_s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        let rk = enroll::receipt_key_fingerprint(&sbx_key.keyid());
        let cred = enroll::sandbox_credential(pkey, &enroll::SandboxClaim { v: 1, control, provider, sandbox: sandbox.into(), worker, boot, rk, exp: now_s + 500 });
        (worker, boot, attempt, cred, secret)
    }

    /// `agent_api::check` refuses a sandbox run token as soon as its
    /// provider is revoked in `exec_providers`, even independently of the
    /// sandbox worker's row.
    #[test]
    fn agent_api_refuses_sandbox_token_when_provider_is_revoked() {
        let (shared, control) = test_hub();
        let (provider, pkey) = enroll_provider(&shared, "yard", 51);
        let (_worker, _boot, _attempt, _cred, secret) = setup_running_sandbox(&shared, control, provider, "sb-tok", &pkey);
        // Works while active.
        assert!(agent_api::check(shared.lock().store.conn(), &secret, None).unwrap().is_ok());
        // Directly mark provider revoked (without touching exec_workers).
        shared.lock().store.conn().execute("UPDATE exec_providers SET state = 'revoked' WHERE provider_id = ?1", [provider.hex()]).unwrap();
        let res = agent_api::check(shared.lock().store.conn(), &secret, None).unwrap();
        assert!(res.is_err(), "sandbox run token must be refused once its provider is revoked");
    }

    /// Revoking a provider refuses its sandboxes' register and exchange
    /// immediately, refuses their run tokens on `/agent/v1/*`, queues
    /// `ReleaseSandbox`, and moves their live attempts via A22.
    #[tokio::test]
    async fn revoking_provider_stops_sandboxes_tokens_and_queues_release_sandbox() {
        let (shared, control) = test_hub();
        let (provider, pkey) = enroll_provider(&shared, "yard", 52);
        let (worker, boot, attempt, cred, secret) = setup_running_sandbox(&shared, control, provider, "sb-rev", &pkey);
        // Sandbox registers cleanly while provider is active.
        let reg = Register {
            v: 1,
            minor_min: 0,
            minor_max: 1,
            control,
            principal: Principal::Worker { worker, enrollment: 1 },
            boot,
            capabilities: None,
            pools: vec![],
            inventory: Inventory {
                revision: 1,
                base: None,
                runtimes: vec![],
                reservations: vec![],
                launches: vec![],
                capacity: CapacityNow { slots_total: 1, slots_free: 0, unmanaged_agents: 0, disk_free_mb: 0, draining: false },
                subagents: vec![],
            },
            cursors: Cursors { commands_acked: 0, written: vec![] },
            config_report: None,
        };
        let app = worker_api::routes(shared.clone()).merge(agent_api::routes(shared.clone())).with_state(shared.clone());
        let reg_bytes = serde_json::to_vec(&reg).unwrap();
        let req = Request::builder()
            .method("POST")
            .uri("/worker/v1/register")
            .header("authorization", format!("Bearer {cred}"))
            .header("content-type", "application/json")
            .body(Body::from(reg_bytes.clone()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "sandbox register succeeds before revoke");
        let welcome: wire::Welcome = serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 1024 * 1024).await.unwrap()).unwrap();

        // Revoke the provider.
        command(
            &shared,
            "yard",
            &ProviderCommand { command_id: CommandId(cs::new_id()), action: WorkerAction::Revoke, expected_revision: 1, reason: Some("compromised".into()), grant: None },
        )
        .unwrap();

        // 1. Live attempt moved via A22 to Unknown (WorkerRevoked).
        let a = cs::attempt(shared.lock().store.conn(), attempt).unwrap().unwrap();
        assert_eq!((a.phase, a.prior_phase, a.reason), (AttemptPhase::Unknown, Some(AttemptPhase::Running), Some(ReasonCode::WorkerRevoked)));

        // 2. Provider outbox contains ReleaseSandbox for sb-rev (plus Revoke).
        let pending = cs::outbox_pending(shared.lock().store.conn(), &cs::provider_principal(provider)).unwrap();
        assert!(
            pending.iter().any(|c| matches!(&c.body, Command::ReleaseSandbox(rs) if rs.sandbox == "sb-rev" && !rs.keep_volume)),
            "ReleaseSandbox must be queued on provider revoke: {pending:?}"
        );
        assert!(pending.iter().any(|c| matches!(&c.body, Command::Revoke(_))), "Revoke must be queued on provider revoke");

        // 3. Sandbox register and exchange are refused at once (401).
        let req_reg2 = Request::builder()
            .method("POST")
            .uri("/worker/v1/register")
            .header("authorization", format!("Bearer {cred}"))
            .header("content-type", "application/json")
            .body(Body::from(reg_bytes))
            .unwrap();
        assert_eq!(app.clone().oneshot(req_reg2).await.unwrap().status(), StatusCode::UNAUTHORIZED);

        let ex_bytes = serde_json::to_vec(&ExchangeRequest {
            header: welcome.header,
            ack_commands: 0,
            events: vec![],
            inventory: None,
            wait_ms: 0,
            rpc_replies: vec![],
            config_report: None,
            capabilities: None,
            provider_health: None,
        })
        .unwrap();
        let req_ex = Request::builder()
            .method("POST")
            .uri("/worker/v1/exchange")
            .header("authorization", format!("Bearer {cred}"))
            .header("content-type", "application/json")
            .body(Body::from(ex_bytes))
            .unwrap();
        assert_eq!(app.clone().oneshot(req_ex).await.unwrap().status(), StatusCode::UNAUTHORIZED);

        // 4. Sandbox run token on /agent/v1/brief is refused (401).
        let req_agent = Request::builder().method("GET").uri("/agent/v1/brief").header("authorization", format!("Bearer {secret}")).body(Body::empty()).unwrap();
        assert_eq!(app.clone().oneshot(req_agent).await.unwrap().status(), StatusCode::UNAUTHORIZED);
    }

    fn r2_test_hub() -> (Shared, ControlId) {
        let shared = crate::control::worker_api::tests::hub();
        let control = cs::control_id(shared.lock().store.conn()).unwrap();
        (shared, control)
    }

    fn r2_enroll_provider(shared: &Shared, label: &str, seed: u8) -> (ProviderId, Key) {
        let grant = enroll::GrantInput {
            projects: ["*".into()].into(),
            roles: [crate::execution::spec::RoleKind::Agent].into(),
            pools: [format!("{label}:rex-claude")].into(),
            ..Default::default()
        };
        let inv =
            enroll::invite(shared, enroll::InviteRequest { label: label.into(), kind: enroll::EnrollKind::Provider, rotate: false, grant: Some(grant), ttl_s: None }).unwrap();
        let key = Key::from_seed("prov", &[seed; 32]).unwrap();
        let enrolled = enroll::enroll(
            shared,
            &enroll::Enroll {
                v: 1,
                code: inv.code,
                kind: enroll::EnrollKind::Provider,
                key: key.keyid(),
                pubkey: key.pubkey_base64(),
                label: label.into(),
                capabilities: None,
                prior: None,
            },
        )
        .unwrap();
        (ProviderId(enrolled.worker.0), key)
    }

    fn r2_inv() -> wire::Inventory {
        wire::Inventory {
            revision: 1,
            base: None,
            runtimes: vec![],
            reservations: vec![],
            launches: vec![],
            capacity: wire::CapacityNow { slots_total: 1, slots_free: 1, unmanaged_agents: 0, disk_free_mb: 0, draining: false },
            subagents: vec![],
        }
    }

    fn r2_mint(pkey: &Key, control: ControlId, provider: ProviderId, sandbox: &str, boot: BootId) -> String {
        let rk = enroll::receipt_key_fingerprint(&Key::from_seed("sbx-rk", &[42u8; 32]).unwrap().keyid());
        r2_mint_with_rk(pkey, control, provider, sandbox, boot, &rk)
    }

    fn r2_mint_with_rk(pkey: &Key, control: ControlId, provider: ProviderId, sandbox: &str, boot: BootId, rk: &str) -> String {
        let now_s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        let worker = enroll::sandbox_worker(provider, sandbox);
        enroll::sandbox_credential(pkey, &enroll::SandboxClaim { v: 1, control, provider, sandbox: sandbox.into(), worker, boot, rk: rk.to_string(), exp: now_s + 480 })
    }

    fn r2_sandbox_reg(control: ControlId, worker: WorkerId, enrollment: u32, boot: BootId) -> wire::Register {
        wire::Register {
            v: 1,
            minor_min: 0,
            minor_max: 1,
            control,
            principal: wire::Principal::Worker { worker, enrollment },
            boot,
            capabilities: None,
            pools: vec![],
            inventory: r2_inv(),
            cursors: wire::Cursors { commands_acked: 0, written: vec![] },
            config_report: None,
        }
    }

    fn r2_provider_reg(control: ControlId, provider: ProviderId, boot: BootId, pools: Vec<wire::PoolOffer>) -> wire::Register {
        wire::Register {
            v: 1,
            minor_min: 0,
            minor_max: 1,
            control,
            principal: wire::Principal::Provider { provider, enrollment: 1 },
            boot,
            capabilities: None,
            pools,
            inventory: r2_inv(),
            cursors: wire::Cursors { commands_acked: 0, written: vec![] },
            config_report: None,
        }
    }

    async fn r2_send(shared: &Shared, method: &str, uri: &str, headers: Vec<(String, String)>, body: Vec<u8>) -> (StatusCode, serde_json::Value) {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;
        let app = crate::control::worker_api::routes(shared.clone()).merge(crate::control::agent_api::routes(shared.clone())).with_state(shared.clone());
        let mut b = Request::builder().method(method).uri(uri).header("content-type", "application/json");
        for (k, v) in headers {
            b = b.header(k, v);
        }
        let resp = app.oneshot(b.body(Body::from(body)).unwrap()).await.unwrap();
        let st = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 4 << 20).await.unwrap();
        (st, serde_json::from_slice(&bytes).unwrap_or(json!({ "raw": String::from_utf8_lossy(&bytes) })))
    }

    fn r2_signed_provider(pkey: &Key, control: ControlId, provider: ProviderId, enrollment: u32, path: &str, body: &[u8]) -> Vec<(String, String)> {
        static NEXT_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
        let now = crate::time::unix_ms();
        let t = NEXT_MS.fetch_max(now, std::sync::atomic::Ordering::SeqCst).max(now) + 1;
        NEXT_MS.store(t, std::sync::atomic::Ordering::SeqCst);
        crate::control::worker_api::sign_provider_request(pkey, control, provider, enrollment, "POST", path, body, t).into_iter().map(|(k, v)| (k.to_string(), v)).collect()
    }

    /// A first sandbox register without an unbound Offered attempt is refused with
    /// transient 401 (no row created); SandboxGone for unknown names creates no rows;
    /// sandbox requests also charge the provider's rate bucket.
    #[tokio::test]
    async fn r2_s1_unbounded_sandbox_rows_and_provider_rate_bucket() {
        let (shared, control) = r2_test_hub();
        let (provider, pkey) = r2_enroll_provider(&shared, "yard", 71);
        // 1. Register before any offer: must be refused with transient 401 and insert 0 rows.
        let boot = BootId(cs::new_id());
        let wid = enroll::sandbox_worker(provider, "ghost-001");
        let cred = r2_mint(&pkey, control, provider, "ghost-001", boot);
        let body = serde_json::to_vec(&r2_sandbox_reg(control, wid, 1, boot)).unwrap();
        let (st, v) = r2_send(&shared, "POST", "/worker/v1/register", vec![("authorization".into(), format!("Bearer {cred}"))], body).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED, "register without offer must be refused 401: {v}");
        assert!(v.get("refusal").is_none(), "refusal must be transient (no final refusal field): {v}");
        let rows: i64 = shared.lock().store.conn().query_row("SELECT COUNT(*) FROM exec_workers WHERE provider_id = ?1", [provider.hex()], |r| r.get(0)).unwrap();
        assert_eq!(rows, 0, "no sandbox row created without an unbound offer");

        // 2. SandboxGone for unknown names inserts 0 rows.
        let pboot = BootId(cs::new_id());
        let preg = serde_json::to_vec(&r2_provider_reg(control, provider, pboot, vec![])).unwrap();
        let (pst, pw) = r2_send(&shared, "POST", "/worker/v1/register", r2_signed_provider(&pkey, control, provider, 1, "/worker/v1/register", &preg), preg).await;
        assert_eq!(pst, StatusCode::OK, "{pw}");
        let header: wire::Header = serde_json::from_value(pw["header"].clone()).unwrap();
        let events: Vec<wire::WireEvent> = (0..5)
            .map(|i| {
                let ev = wire::EventBody::SandboxGone { sandbox: format!("never-{i}"), volume_kept: false };
                let bytes = serde_json::to_string(&ev).unwrap();
                wire::WireEvent {
                    stream: wire::Stream::Principal,
                    seq: i + 1,
                    event: crate::execution::ids::EventId(cs::new_id()),
                    lane: wire::Lane::Run,
                    digest: crate::execution::ids::Digest::of(bytes.as_bytes()),
                    bytes,
                }
            })
            .collect();
        let ex = serde_json::to_vec(&wire::ExchangeRequest {
            header,
            ack_commands: 0,
            events,
            inventory: None,
            wait_ms: 0,
            rpc_replies: vec![],
            config_report: None,
            capabilities: None,
            provider_health: None,
        })
        .unwrap();
        let (est, ev) = r2_send(&shared, "POST", "/worker/v1/exchange", r2_signed_provider(&pkey, control, provider, 1, "/worker/v1/exchange", &ex), ex).await;
        assert_eq!(est, StatusCode::OK, "{ev}");
        let rows_after: i64 = shared.lock().store.conn().query_row("SELECT COUNT(*) FROM exec_workers WHERE provider_id = ?1", [provider.hex()], |r| r.get(0)).unwrap();
        assert_eq!(rows_after, 0, "SandboxGone for unknown names must insert 0 rows");

        // 3. Sandbox requests charge the provider's rate bucket too (burst past RATE_BURST=400 across distinct sandbox names hits 429).
        let mut hit_429 = false;
        for i in 0..500 {
            let s = format!("flood-{i}");
            let b = BootId(cs::new_id());
            let w = enroll::sandbox_worker(provider, &s);
            let c = r2_mint(&pkey, control, provider, &s, b);
            let body = serde_json::to_vec(&r2_sandbox_reg(control, w, 1, b)).unwrap();
            let (st, _) = r2_send(&shared, "POST", "/worker/v1/register", vec![("authorization".into(), format!("Bearer {c}"))], body).await;
            if st == StatusCode::TOO_MANY_REQUESTS {
                hit_429 = true;
                break;
            }
        }
        assert!(hit_429, "flooding distinct sandbox names must trip the provider's rate bucket (429)");
    }

    /// A register racing a revoke re-reads `exec_providers.state` inside the commit
    /// and refuses with final 401 `revoked`, leaving 0 active sandbox rows.
    #[tokio::test]
    async fn r2_s2_register_racing_revoke_refused_final_revoked() {
        use axum::http::{HeaderMap, HeaderValue, Method};
        let (shared, control) = r2_test_hub();
        let (provider, pkey) = r2_enroll_provider(&shared, "yard", 72);
        // Seed an unbound offer so first-register would be allowed while active.
        {
            let at = crate::time::now_ms();
            let core = shared.lock();
            let c = core.store.conn();
            let run_id = RunId(cs::new_id());
            let spec = crate::control::admit::tests::spec_a();
            let digest = crate::execution::digest::spec_digest(&spec);
            c.execute(
                "INSERT INTO exec_runs (run_id, docket, ordinal, role_kind, spec_digest, spec, policy, principal, origin, desired, status, revision, current_n, holds_role, created_at, updated_at, queue_seq, queued_at)
                 VALUES (?1, 'D-72', 1, 'agent', ?2, ?3, '{}', 'owner', 'api', 'run', 'placing', 1, 1, 1, ?4, ?4, 1, ?4)",
                params![run_id.hex(), digest.as_str(), serde_json::to_string(&spec).unwrap(), at],
            )
            .unwrap();
            cs::insert_provider_attempt(
                c,
                &cs::NewProviderAttempt {
                    run_id,
                    n: 1,
                    provider_id: provider,
                    pool: Some("yard:rex-claude"),
                    offer_id: OfferId(cs::new_id()),
                    workspace_key: "git:acme/api:isolated:1",
                    placement: None,
                    at: &at,
                },
            )
            .unwrap();
        }
        let sandbox = "late-race";
        let boot = BootId(cs::new_id());
        let wid = enroll::sandbox_worker(provider, sandbox);
        let cred = r2_mint(&pkey, control, provider, sandbox, boot);
        let mut h = HeaderMap::new();
        h.insert("authorization", HeaderValue::from_str(&format!("Bearer {cred}")).unwrap());
        let who = crate::control::worker_api::authenticate(&shared, &Method::POST, &"/worker/v1/register".parse().unwrap(), &h).expect("authed before revoke");
        // Revoke lands before register commits.
        command(
            &shared,
            "yard",
            &ProviderCommand { command_id: CommandId(cs::new_id()), action: WorkerAction::Revoke, expected_revision: 1, reason: Some("race".into()), grant: None },
        )
        .unwrap();
        let err = crate::control::worker_api::register(&shared, &who, r2_sandbox_reg(control, wid, 1, boot)).expect_err("register after revoke must fail");
        assert_eq!(err.refusal, Some("revoked"), "must return final revoked refusal: {err:?}");
        let active: i64 =
            shared.lock().store.conn().query_row("SELECT COUNT(*) FROM exec_workers WHERE provider_id = ?1 AND state = 'active'", [provider.hex()], |r| r.get(0)).unwrap();
        assert_eq!(active, 0, "no active sandbox row may survive a revoke race");
    }

    /// Revoking a provider queues ReleaseSandbox before Revoke and delivers them
    /// in one signed 200 exchange reply even when the provider is between polls, before the final 401.
    #[tokio::test]
    async fn r2_s3_p5_revoked_provider_delivers_releases_before_revoke_between_polls() {
        let (shared, control) = r2_test_hub();
        let (provider, pkey) = r2_enroll_provider(&shared, "yard", 73);
        let pboot = BootId(cs::new_id());
        let preg = serde_json::to_vec(&r2_provider_reg(control, provider, pboot, vec![])).unwrap();
        let (pst, pw) = r2_send(&shared, "POST", "/worker/v1/register", r2_signed_provider(&pkey, control, provider, 1, "/worker/v1/register", &preg), preg).await;
        assert_eq!(pst, StatusCode::OK, "{pw}");
        let header: wire::Header = serde_json::from_value(pw["header"].clone()).unwrap();
        let wid = enroll::sandbox_worker(provider, "sb-rel");
        let sbx_key = Key::from_seed("sbx-rel", &[73u8; 32]).unwrap();
        {
            let at = crate::time::now_ms();
            let core = shared.lock();
            upsert_sandbox_worker(core.store.conn(), provider, "sb-rel", wid, Some(&sbx_key.keyid()), sbx_key.pubkey_base64().as_deref(), None, &at).unwrap();
        }
        // Revoke while provider is NOT parked in an exchange.
        let rev = cs::provider(shared.lock().store.conn(), provider).unwrap().unwrap().revision;
        command(
            &shared,
            "yard",
            &ProviderCommand { command_id: CommandId(cs::new_id()), action: WorkerAction::Revoke, expected_revision: rev, reason: Some("retire".into()), grant: None },
        )
        .unwrap();
        // Next exchange receives one signed 200 carrying ReleaseSandbox first and Revoke last.
        let ex1 = serde_json::to_vec(&wire::ExchangeRequest {
            header: header.clone(),
            ack_commands: 0,
            events: vec![],
            inventory: None,
            wait_ms: 0,
            rpc_replies: vec![],
            config_report: None,
            capabilities: None,
            provider_health: None,
        })
        .unwrap();
        let (st1, v1) = r2_send(&shared, "POST", "/worker/v1/exchange", r2_signed_provider(&pkey, control, provider, 1, "/worker/v1/exchange", &ex1), ex1).await;
        assert_eq!(st1, StatusCode::OK, "first post-revoke exchange must deliver releases+revoke: {v1}");
        let resp1: wire::ExchangeResponse = serde_json::from_value(v1).unwrap();
        let kinds: Vec<&'static str> = resp1
            .commands
            .iter()
            .map(|c| match c.body {
                Command::ReleaseSandbox(_) => "release_sandbox",
                Command::Revoke(_) => "revoke",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, vec!["release_sandbox", "revoke"], "ReleaseSandbox must precede Revoke: {:?}", resp1.commands);
        assert!(resp1.commands[0].cmd_seq < resp1.commands[1].cmd_seq);
        // Subsequent exchange gets signed final 401 `revoked`.
        let ex2 = serde_json::to_vec(&wire::ExchangeRequest {
            header,
            ack_commands: resp1.commands.last().unwrap().cmd_seq,
            events: vec![],
            inventory: None,
            wait_ms: 0,
            rpc_replies: vec![],
            config_report: None,
            capabilities: None,
            provider_health: None,
        })
        .unwrap();
        let (st2, v2) = r2_send(&shared, "POST", "/worker/v1/exchange", r2_signed_provider(&pkey, control, provider, 1, "/worker/v1/exchange", &ex2), ex2).await;
        assert_eq!(st2, StatusCode::UNAUTHORIZED, "second post-revoke exchange must get 401: {v2}");
        assert_eq!(v2["refusal"], "revoked");
    }

    /// A new receipt_key raises sandbox enrollment & archives old outbox (cmd_seq restarts at 1);
    /// upsert never clears quarantined and never reactivates revoked with the same key;
    /// re-enrolling a revoked provider refuses the old key.
    #[test]
    fn r2_s4_p8_sandbox_reenrollment_quarantine_and_provider_new_key() {
        let (shared, _control) = r2_test_hub();
        let (provider, pkey) = r2_enroll_provider(&shared, "yard", 74);
        let wid = enroll::sandbox_worker(provider, "sb-recreate");
        let k1 = Key::from_seed("sbx-k1", &[11u8; 32]).unwrap();
        let k2 = Key::from_seed("sbx-k2", &[12u8; 32]).unwrap();
        let at = crate::time::now_ms();
        {
            let core = shared.lock();
            let c = core.store.conn();
            upsert_sandbox_worker(c, provider, "sb-recreate", wid, Some(&k1.keyid()), k1.pubkey_base64().as_deref(), None, &at).unwrap();
            // Push a pending command on enrollment 1's stream (cmd_seq = 1).
            cs::outbox_push(c, &cs::worker_principal(wid), Lane::Control, None, None, Command::Drain(wire::Drain { reason: "old".into() }), &at).unwrap();
            // Mark revoked, then upsert with SAME key -> stays revoked!
            c.execute("UPDATE exec_workers SET state = 'revoked' WHERE worker_id = ?1", [wid.hex()]).unwrap();
            let _ = upsert_sandbox_worker(c, provider, "sb-recreate", wid, Some(&k1.keyid()), k1.pubkey_base64().as_deref(), None, &at);
            assert_eq!(cs::worker(c, wid).unwrap().unwrap().state, "revoked", "same key must not reactivate revoked sandbox");

            // Upsert with NEW key -> reactivates, raises enrollment to 2, archives old outbox so next cmd_seq is 1!
            upsert_sandbox_worker(c, provider, "sb-recreate", wid, Some(&k2.keyid()), k2.pubkey_base64().as_deref(), None, &at).unwrap();
            let row = cs::worker(c, wid).unwrap().unwrap();
            assert_eq!(row.state, "active");
            assert_eq!(row.enrollment, 2, "new receipt_key must raise sandbox enrollment");
            let old_pending = cs::outbox_pending(c, &cs::worker_principal(wid)).unwrap();
            assert!(old_pending.is_empty(), "old enrollment's outbox must be archived: {old_pending:?}");
            let next_cmd = cs::outbox_push(c, &cs::worker_principal(wid), Lane::Control, None, None, Command::Drain(wire::Drain { reason: "new".into() }), &at).unwrap();
            assert_eq!(next_cmd.cmd_seq, 1, "cmd_seq must restart at 1 after the archive");

            // Quarantined row must NEVER be cleared by upsert, even with a new key.
            let k3 = Key::from_seed("sbx-k3", &[13u8; 32]).unwrap();
            c.execute("UPDATE exec_workers SET state = 'quarantined' WHERE worker_id = ?1", [wid.hex()]).unwrap();
            let _ = upsert_sandbox_worker(c, provider, "sb-recreate", wid, Some(&k3.keyid()), k3.pubkey_base64().as_deref(), None, &at);
            assert_eq!(cs::worker(c, wid).unwrap().unwrap().state, "quarantined", "upsert must never clear quarantined");
        }

        // Re-enrolling a revoked provider with the SAME key must be refused; NEW key succeeds.
        command(
            &shared,
            "yard",
            &ProviderCommand { command_id: CommandId(cs::new_id()), action: WorkerAction::Revoke, expected_revision: 1, reason: Some("rotate".into()), grant: None },
        )
        .unwrap();
        let inv = enroll::invite(&shared, enroll::InviteRequest { label: "yard".into(), kind: enroll::EnrollKind::Provider, rotate: false, grant: None, ttl_s: None }).unwrap();
        let same_res = enroll::enroll(
            &shared,
            &enroll::Enroll {
                v: 1,
                code: inv.code.clone(),
                kind: enroll::EnrollKind::Provider,
                key: pkey.keyid(),
                pubkey: pkey.pubkey_base64(),
                label: "yard".into(),
                capabilities: None,
                prior: None,
            },
        );
        assert!(same_res.is_err(), "re-enrolling a revoked provider with its old key must be refused");
        let new_key = Key::from_seed("prov-new", &[75u8; 32]).unwrap();
        let ok_res = enroll::enroll(
            &shared,
            &enroll::Enroll {
                v: 1,
                code: inv.code,
                kind: enroll::EnrollKind::Provider,
                key: new_key.keyid(),
                pubkey: new_key.pubkey_base64(),
                label: "yard".into(),
                capabilities: None,
                prior: None,
            },
        );
        assert!(ok_res.is_ok(), "re-enrolling a revoked provider with a new key must succeed: {ok_res:?}");
    }

    /// Provider pool offers whose name is not `<own label>:<template>`
    /// (with valid pool template name) are dropped at register.
    #[tokio::test]
    async fn r2_s5_p13_provider_pool_names_validated_at_register() {
        let (shared, control) = r2_test_hub();
        let (provider, pkey) = r2_enroll_provider(&shared, "yard", 76);
        let caps = crate::control::sim_provider::sandbox_capabilities("yard", "activation.delivery_gate");
        let offers = vec![
            wire::PoolOffer {
                pool: "yard:rex-claude".into(),
                template: "rex-claude".into(),
                capabilities: caps.clone(),
                affinity: crate::execution::worker::Affinity::Docket,
                max: Some(4),
                egress_profile: None,
                isolation: None,
            },
            wire::PoolOffer {
                pool: "mac".into(),
                template: "mac".into(),
                capabilities: caps.clone(),
                affinity: crate::execution::worker::Affinity::Docket,
                max: Some(4),
                egress_profile: None,
                isolation: None,
            },
            wire::PoolOffer {
                pool: "other:gpu".into(),
                template: "gpu".into(),
                capabilities: caps.clone(),
                affinity: crate::execution::worker::Affinity::Docket,
                max: Some(4),
                egress_profile: None,
                isolation: None,
            },
            wire::PoolOffer {
                pool: "yard:wrong".into(),
                template: "rex-claude".into(),
                capabilities: caps,
                affinity: crate::execution::worker::Affinity::Docket,
                max: Some(4),
                egress_profile: None,
                isolation: None,
            },
        ];
        let pboot = BootId(cs::new_id());
        let preg = serde_json::to_vec(&r2_provider_reg(control, provider, pboot, offers)).unwrap();
        let (pst, pw) = r2_send(&shared, "POST", "/worker/v1/register", r2_signed_provider(&pkey, control, provider, 1, "/worker/v1/register", &preg), preg).await;
        assert_eq!(pst, StatusCode::OK, "{pw}");
        let view = get_one(&shared, "yard").unwrap();
        let names: Vec<String> = view.pools.into_iter().map(|p| p.name).collect();
        assert_eq!(names, vec!["yard:rex-claude".to_string()], "only valid <label>:<template> offers kept: {names:?}");
    }

    /// Sandbox names restricted to `[A-Za-z0-9._-]{1,128}`, `deny_unknown_fields` on `SandboxClaim`,
    /// and derived row checked to be `kind = 'sandbox'` with matching `provider_id`.
    #[test]
    fn r2_s6_sandbox_names_deny_unknown_fields_and_row_kind() {
        use base64::Engine;
        let (shared, control) = r2_test_hub();
        let (provider, pkey) = r2_enroll_provider(&shared, "yard", 77);
        let now_ms = crate::time::unix_ms();
        let now_s = now_ms / 1000;
        let pkey_pub = pkey.pubkey_base64();
        let check = enroll::SandboxCheck { control, provider, provider_key: &pkey.keyid(), provider_pubkey: pkey_pub.as_deref(), gone: false, now_ms };

        // Invalid sandbox names refused by verify_sandbox.
        for bad in ["", "bad\nname", "has space", "a/b", &"x".repeat(129)] {
            let boot = BootId(cs::new_id());
            let cred = r2_mint(&pkey, control, provider, bad, boot);
            assert!(enroll::verify_sandbox(&cred, &check).is_err(), "bad sandbox name {bad:?} must be refused");
        }
        // Valid name passes.
        let good = r2_mint(&pkey, control, provider, "sb-d_1.ok", BootId(cs::new_id()));
        assert!(enroll::verify_sandbox(&good, &check).is_ok());

        // Unknown field in SandboxClaim payload refused (deny_unknown_fields).
        let boot = BootId(cs::new_id());
        let wid = enroll::sandbox_worker(provider, "sb-extra");
        let payload = serde_json::to_vec(&json!({
            "v": 1, "control": control, "provider": provider, "sandbox": "sb-extra",
            "worker": wid, "boot": boot, "rk": enroll::receipt_key_fingerprint(&pkey.keyid()), "exp": now_s + 300, "extra_field": true
        }))
        .unwrap();
        let mut msg = b"wh-sandbox-cred/v1\n".to_vec();
        msg.extend_from_slice(&payload);
        let sig = pkey.sign(&msg);
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let raw_cred = format!("whsbx1.{}.{}", b64.encode(&payload), b64.encode(sig));
        assert!(enroll::verify_sandbox(&raw_cred, &check).is_err(), "unknown field in SandboxClaim must be refused");

        // Derived row with kind != 'sandbox' refused at authenticate_sandbox.
        let bad_sbx = "sb-host-collision";
        let coll_wid = enroll::sandbox_worker(provider, bad_sbx);
        let at = crate::time::now_ms();
        shared
            .lock()
            .store
            .conn()
            .execute(
                "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, revision, created_at, updated_at)
                 VALUES (?1, 'host', 'host-coll', ?2, 1, 'active', '{}', 1, ?3, ?3)",
                params![coll_wid.hex(), pkey.keyid(), at],
            )
            .unwrap();
        let cred_coll = r2_mint(&pkey, control, provider, bad_sbx, boot);
        let mut h = axum::http::HeaderMap::new();
        h.insert("authorization", axum::http::HeaderValue::from_str(&format!("Bearer {cred_coll}")).unwrap());
        let auth_res = crate::control::worker_api::authenticate(&shared, &axum::http::Method::POST, &"/worker/v1/register".parse().unwrap(), &h);
        assert!(auth_res.is_err(), "sandbox credential matching a non-sandbox worker row must be refused");
    }

    /// Drain decision: a draining provider's running sandboxes keep authenticating and exchanging.
    #[tokio::test]
    async fn r2_drain_draining_provider_sandboxes_keep_working() {
        let (shared, control) = r2_test_hub();
        let (provider, pkey) = r2_enroll_provider(&shared, "yard", 78);
        let wid = enroll::sandbox_worker(provider, "sb-drain");
        let sbx_key = Key::from_seed("sbx-drain", &[78u8; 32]).unwrap();
        {
            let at = crate::time::now_ms();
            let core = shared.lock();
            upsert_sandbox_worker(core.store.conn(), provider, "sb-drain", wid, Some(&sbx_key.keyid()), sbx_key.pubkey_base64().as_deref(), None, &at).unwrap();
        }
        // Drain the provider.
        command(
            &shared,
            "yard",
            &ProviderCommand { command_id: CommandId(cs::new_id()), action: WorkerAction::Drain, expected_revision: 1, reason: Some("maint".into()), grant: None },
        )
        .unwrap();
        // Existing sandbox can still register and exchange while provider is draining!
        let boot = BootId(cs::new_id());
        let rk = enroll::receipt_key_fingerprint(&sbx_key.keyid());
        let cred = r2_mint_with_rk(&pkey, control, provider, "sb-drain", boot, &rk);
        let reg_body = serde_json::to_vec(&r2_sandbox_reg(control, wid, 1, boot)).unwrap();
        let (st, v) = r2_send(&shared, "POST", "/worker/v1/register", vec![("authorization".into(), format!("Bearer {cred}"))], reg_body).await;
        assert_eq!(st, StatusCode::OK, "draining provider's sandbox must keep registering: {v}");
        let welcome: wire::Welcome = serde_json::from_value(v).unwrap();
        let ex_body = serde_json::to_vec(&wire::ExchangeRequest {
            header: welcome.header,
            ack_commands: 0,
            events: vec![],
            inventory: None,
            wait_ms: 0,
            rpc_replies: vec![],
            config_report: None,
            capabilities: None,
            provider_health: None,
        })
        .unwrap();
        let (st_ex, v_ex) = r2_send(&shared, "POST", "/worker/v1/exchange", vec![("authorization".into(), format!("Bearer {cred}"))], ex_body).await;
        assert_eq!(st_ex, StatusCode::OK, "draining provider's sandbox must keep exchanging: {v_ex}");
    }
}
