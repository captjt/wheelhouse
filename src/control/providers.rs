//! Provider owner routes and sandbox lifecycle helpers (docs/fleet-v2.md
//! §10.3, §10.9, §19.6, §23.2, §28.4; M5-A).
//!
//! - `GET /api/v1/providers`: every non-revoked provider as `ProviderView`.
//! - `GET /api/v1/providers/{provider}`: one provider by ID or label.
//! - `POST /api/v1/providers/{provider}/commands`: drain, undrain, revoke, or
//!   grant, checked against `expected_revision` and idempotent by `command_id`
//!   through `exec_owner_commands` (subject `provider:<id>`).
//! - Sandbox helpers: upserting a sandbox's derived `exec_workers` row, waking
//!   a suspended sandbox (`Wake`), and releasing an idle sandbox
//!   (`ReleaseSandbox {keep_volume}`).

// The API's own error body (§3.5) is answered as it is: it isn't boxed.
#![allow(clippy::result_large_err)]

use anyhow::{Result, anyhow};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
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
fn owner(h: &HeaderMap) -> std::result::Result<(), ApiError> {
    match h.get(header::AUTHORIZATION) {
        None => Ok(()),
        Some(_) => Err(api_error(ErrorCode::Forbidden, "Provider routes are the owner's: an agent token can't use them.")),
    }
}

async fn list_route(State(shared): State<Shared>, headers: HeaderMap) -> Response {
    if let Err(e) = owner(&headers) {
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

async fn one_route(State(shared): State<Shared>, Path(name): Path<String>, headers: HeaderMap) -> Response {
    if let Err(e) = owner(&headers) {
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

/// `POST /api/v1/providers/{provider}/commands` (§19.6, §28.4).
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

async fn command_route(State(shared): State<Shared>, Path(name): Path<String>, headers: HeaderMap, body: Bytes) -> Response {
    if let Err(e) = owner(&headers) {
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

/// §19.6 / §28.4: drain, undrain, revoke, or grant a provider, checked against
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
                return Ok((provider, Vec::new(), response, false));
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
                // Void pending commands; queue Revoke for the waiting exchange.
                c.execute("UPDATE exec_outbox SET state = 'void' WHERE principal = ?1 AND state = 'pending'", [&subject])?;
                cs::outbox_push(c, &subject, Lane::Control, None, None, Command::Revoke(wire::Revoke { reason: reason.clone() }), &at)?;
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
                    }
                }
                // V25: revoke all sandboxes owned by this provider, their tokens,
                // and their attempts, and queue ReleaseSandbox for each sandbox.
                let sandboxes: Vec<(String, Option<String>)> = {
                    let mut st = tx.conn().prepare("SELECT worker_id, sandbox FROM exec_workers WHERE provider_id = ?1 AND state <> 'revoked'")?;
                    st.query_map([provider.hex()], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?
                };
                for (wid, sbx) in sandboxes {
                    let w = WorkerId::parse(&wid).map_err(|e| anyhow!("{e}"))?;
                    let wp = cs::worker_principal(w);
                    tx.conn().execute("UPDATE exec_outbox SET state = 'void' WHERE principal = ?1 AND state = 'pending'", [&wp])?;
                    tx.conn().execute("UPDATE exec_workers SET state = 'revoked', session_id = NULL, updated_at = ?2 WHERE worker_id = ?1", params![w.hex(), at])?;
                    super::agent_api::revoke_worker(tx.conn(), w, &at)?;
                    enroll::revoked(tx, s, w)?;
                    for a in cs::held_on_worker(tx.conn(), w)? {
                        cs::release_held(tx.conn(), a, &at)?;
                    }
                    if let Some(sandbox) = sbx {
                        cs::outbox_push(tx.conn(), &subject, Lane::Run, None, None, Command::ReleaseSandbox(wire::ReleaseSandbox { sandbox, keep_volume: false }), &at)?;
                    }
                    revoked_sandboxes.push(w);
                }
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
        Ok((provider, revoked_sandboxes, view, true))
    });
    match res {
        Ok(((provider, revoked_sandboxes, view, fresh), _)) => {
            if fresh {
                let links = core.workers.clone();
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

// ---- sandbox lifecycle helpers (§10.3, §10.9) ------------------------------------------

/// Upsert the `exec_workers` row for a sandbox worker under its derived ID
/// (§10.3): `kind: sandbox`, `trust: sandbox`, the provider's grant, and
/// `receipt_key` (when provided by `CapacityReserved`). Keeps one row across
/// pod replacements (`exec_workers_sandbox`).
pub fn upsert_sandbox_worker(
    c: &Connection,
    provider: ProviderId,
    sandbox: &str,
    worker: WorkerId,
    receipt_key: Option<&str>,
    pool_caps: Option<&Capabilities>,
    at: &str,
) -> Result<()> {
    let prov = cs::provider(c, provider)?.ok_or_else(|| anyhow!("no provider {provider}"))?;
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
            let new_key = receipt_key.map(str::to_string).or(row.key.clone());
            c.execute(
                "UPDATE exec_workers SET label = ?2, key = COALESCE(?3, key), state = 'active', grant_json = ?4,
                   capabilities = COALESCE(?5, capabilities), provider_id = ?6, sandbox = ?7, updated_at = ?8 WHERE worker_id = ?1",
                params![worker.hex(), label, new_key, grant_s, caps_s, provider.hex(), sandbox, at],
            )?;
            if let Some(k) = receipt_key {
                enroll::worker_keys(c, worker, None, row.enrollment, k, at)?;
            }
        }
        None => {
            c.execute(
                "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, capabilities, provider_id, sandbox, created_at, updated_at)
                 VALUES (?1, 'sandbox', ?2, ?3, 1, 'active', ?4, ?5, ?6, ?7, ?8, ?8)",
                params![worker.hex(), label, receipt_key, grant_s, caps_s, provider.hex(), sandbox, at],
            )?;
            if let Some(k) = receipt_key {
                enroll::worker_keys(c, worker, None, 1, k, at)?;
            }
        }
    }
    Ok(())
}

/// Queue `Wake {sandbox}` to `worker`'s provider when `worker` is a sandbox
/// and no `Wake` for that sandbox is already pending on its provider's outbox.
/// Returns the provider ID if a Wake was queued (or already pending).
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
    let principal = cs::provider_principal(provider);
    let already: bool = c.query_row(
        "SELECT EXISTS (SELECT 1 FROM exec_outbox WHERE principal = ?1 AND state = 'pending'
           AND json_valid(body) AND json_extract(body, '$.body.type') = 'wake' AND json_extract(body, '$.body.body.sandbox') = ?2)",
        params![principal, sandbox],
        |r| r.get(0),
    )?;
    if !already {
        cs::outbox_push(c, &principal, Lane::Control, None, None, Command::Wake(wire::Wake { sandbox }), at)?;
    }
    Ok(Some(provider))
}

/// Queue `ReleaseSandbox {sandbox, keep_volume}` to `worker`'s provider once
/// `worker` has no other live attempts (§10.9 End step). `keep_volume` follows
/// the docket's state (open -> true, closed -> false).
pub fn release_sandbox_if_idle(c: &Connection, worker: WorkerId, keep_volume: bool, at: &str) -> Result<Option<ProviderId>> {
    let Some((provider, sandbox)) = cs::sandbox_worker_info(c, worker)? else {
        return Ok(None);
    };
    let Some(prov) = cs::provider(c, provider)? else {
        return Ok(None);
    };
    if prov.state == "revoked" {
        return Ok(None);
    }
    let live: i64 = c.query_row("SELECT COUNT(*) FROM exec_attempts WHERE worker_id = ?1 AND phase <> 'ended'", [worker.hex()], |r| r.get(0))?;
    if live > 0 {
        return Ok(None);
    }
    let principal = cs::provider_principal(provider);
    cs::outbox_push(c, &principal, Lane::Run, None, None, Command::ReleaseSandbox(wire::ReleaseSandbox { sandbox, keep_volume }), at)?;
    Ok(Some(provider))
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
            &enroll::Enroll { v: 1, code: inv.code, kind: enroll::EnrollKind::Provider, key: key.keyid(), label: label.into(), capabilities: None, prior: None },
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
                upsert_sandbox_worker(c, provider, sandbox, worker, Some(&sbx_key.keyid()), None, &at)?;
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
        let cred = enroll::sandbox_credential(pkey, &enroll::SandboxClaim { v: 1, control, provider, sandbox: sandbox.into(), worker, boot, exp: now_s + 500 });
        (worker, boot, attempt, cred, secret)
    }

    /// V25: `agent_api::check` refuses a sandbox run token as soon as its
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

    /// V25: revoking a provider refuses its sandboxes' register and exchange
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
            },
            cursors: Cursors { commands_acked: 0, written: vec![] },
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

        let ex_bytes = serde_json::to_vec(&ExchangeRequest { header: welcome.header, ack_commands: 0, events: vec![], inventory: None, wait_ms: 0 }).unwrap();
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
}
