//! Host pools (docs/fleet-v2.md §19.1, §19.6): names a run can be placed
//! by, each with its own allowance (`projects`, `roles`), whose members are
//! the workers whose grant names them (§19.2).
//!
//! - `GET /api/v1/pools`: every pool, host pools by name then each
//!   provider's (`control::views::pools`), on a reader.
//! - `PUT /api/v1/pools/{name}`: with no `expected_revision` it makes the
//!   pool (409 `stale_revision` if it's there: no blind overwrite), at a
//!   new generation (meta `exec.pool_gen` + 1), so a pool removed and made
//!   again under its name is a new one; with it, it changes that revision.
//! - `DELETE /api/v1/pools/{name}`: 404 for a pool there isn't, 409
//!   `invalid_state` naming its members or live runs while it has any.
//!
//! Every command takes a `command_id` and replays through
//! `exec_owner_commands` (subject `pool:<name>`), and goes on `exec_audit`.
//! §21.7's triggers raise a pool's revision and write its change rows.
//! Provider pools are their provider's (M5): nothing here changes them.

// The API's own error body (§3.5) is answered as it is: it isn't boxed.
#![allow(clippy::result_large_err)]

use anyhow::{Result, anyhow};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Digest as _;
use std::collections::BTreeSet;

use super::accept::api_error;
use super::enroll::{audit, error};
use super::store as cs;
use super::views;
use crate::execution::codes::{ApiError, ErrorCode};
use crate::execution::ids::CommandId;
use crate::execution::spec::RoleKind;
use crate::execution::views::PoolView;
use crate::hub::Shared;

/// The meta key of the last pool generation given (§19.5).
pub const META_POOL_GEN: &str = "exec.pool_gen";

/// A host pool's name, and a label's (§19.3): `^[a-z0-9][a-z0-9-]{0,31}$`.
pub fn name_ok(name: &str) -> bool {
    let b = name.as_bytes();
    (1..=32).contains(&b.len()) && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit()) && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// A repo pattern a grant or a pool allows (§18.3 row 5): `*`, `owner/*`
/// or `owner/name`, compared without case.
pub fn pattern_ok(p: &str) -> bool {
    let part = |s: &str| !s.is_empty() && s.len() <= 100 && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    match p.split_once('/') {
        None => p == "*",
        Some((owner, name)) => part(owner) && (name == "*" || part(name)),
    }
}

/// Whether `repo` (`owner/name`) matches any of `patterns` (§18.3 row 5).
pub fn repo_allowed(patterns: &BTreeSet<String>, repo: &str) -> bool {
    let repo = repo.to_ascii_lowercase();
    let Some((owner, _)) = repo.split_once('/') else { return false };
    patterns.iter().any(|p| {
        let p = p.to_ascii_lowercase();
        p == "*" || p == repo || p.strip_suffix("/*").is_some_and(|o| o == owner)
    })
}

/// The first pattern of `patterns` that isn't one, if any.
pub fn bad_pattern(patterns: &BTreeSet<String>) -> Option<&String> {
    patterns.iter().find(|p| !pattern_ok(p))
}

/// The pools of `names` this control plane hasn't defined, by name.
pub fn unknown(c: &Connection, names: &BTreeSet<String>) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for n in names {
        let had: bool = c.query_row("SELECT EXISTS (SELECT 1 FROM exec_pools WHERE name = ?1)", [n], |r| r.get(0))?;
        if !had {
            out.push(n.clone());
        }
    }
    Ok(out)
}

pub fn routes() -> Router<Shared> {
    Router::new().route("/api/v1/pools", get(list_route)).route("/api/v1/pools/{name}", axum::routing::put(put_route).delete(delete_route))
}

/// `PUT /api/v1/pools/{name}`'s body (§19.6).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PutPool {
    pub command_id: CommandId,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub projects: Option<BTreeSet<String>>,
    #[serde(default)]
    pub roles: Option<BTreeSet<RoleKind>>,
    #[serde(default)]
    pub expected_revision: Option<u64>,
}

/// `DELETE /api/v1/pools/{name}`'s body (§19.6).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeletePool {
    pub command_id: CommandId,
    pub expected_revision: u64,
}

/// An `ApiError` carried as an error, so a refusal rolls its transaction back.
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

fn stale(name: &str, expected: Option<u64>, now: u64) -> anyhow::Error {
    let msg = match expected {
        None => format!("Pool {name} exists already, at revision {now}: change it with its revision, or pick another name."),
        Some(e) => format!("Pool {name} changed since revision {e}: it's at {now} now. Look again first."),
    };
    let mut e = api_error(ErrorCode::StaleRevision, msg);
    e.revision = Some(now);
    Refused(e).into()
}

fn as_api(what: &str, e: anyhow::Error) -> ApiError {
    match e.downcast::<Refused>() {
        Ok(Refused(api)) => api,
        Err(e) => {
            let mut api = api_error(ErrorCode::Unavailable, "Wheelhouse couldn't do that just now. Try again.");
            say!("pools: {what} failed ({}): {e:#}", api.correlation);
            api.retry_after_ms = Some(1000);
            api
        }
    }
}

fn ok_json(body: String) -> Response {
    (StatusCode::OK, [(axum::http::header::CONTENT_TYPE, "application/json")], body).into_response()
}

async fn list_route(State(shared): State<Shared>) -> Response {
    let sh = shared.clone();
    let res = tokio::task::spawn_blocking(move || list(&sh)).await;
    match res {
        Ok(Ok(v)) => axum::Json(v).into_response(),
        Ok(Err(e)) => error(as_api("listing pools", e)),
        Err(e) => error(as_api("listing pools", anyhow!("{e}"))),
    }
}

/// `{pools: [PoolView]}`, read on a reader (or under the lock, for a store
/// in memory).
pub fn list(shared: &Shared) -> Result<Value> {
    let readers = shared.lock().store.readers();
    let pools = match readers.read(views::pools)? {
        Some(p) => p,
        None => views::pools(shared.lock().store.conn())?,
    };
    Ok(json!({ "pools": pools }))
}

async fn put_route(State(shared): State<Shared>, Path(name): Path<String>, body: Bytes) -> Response {
    let req: PutPool = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return error(api_error(ErrorCode::Malformed, format!("That isn't a pool: {e}."))),
    };
    let sh = shared.clone();
    match tokio::task::spawn_blocking(move || put(&sh, &name, &req)).await {
        Ok(Ok(v)) => ok_json(v),
        Ok(Err(e)) => error(e),
        Err(e) => error(as_api("a pool command", anyhow!("{e}"))),
    }
}

async fn delete_route(State(shared): State<Shared>, Path(name): Path<String>, body: Bytes) -> Response {
    let req: DeletePool = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return error(api_error(ErrorCode::Malformed, format!("That isn't a pool's removal: {e}."))),
    };
    let sh = shared.clone();
    match tokio::task::spawn_blocking(move || delete(&sh, &name, &req)).await {
        Ok(Ok(v)) => ok_json(v),
        Ok(Err(e)) => error(e),
        Err(e) => error(as_api("a pool command", anyhow!("{e}"))),
    }
}

/// The hex SHA-256 of a command's body without its ID: what a replay of
/// the same ID must match.
fn digest(v: &Value) -> String {
    crate::record::hex::encode(&sha2::Sha256::digest(serde_json::to_vec(v).unwrap_or_default()))
}

/// The answer a command ID already has, when it's this same command;
/// refused when the ID was another command's.
fn replayed(c: &Connection, command: CommandId, subject: &str, digest: &str) -> Result<Option<String>> {
    let had: Option<(String, String, String)> = c
        .query_row("SELECT subject, digest, response FROM exec_owner_commands WHERE principal = 'owner' AND command_id = ?1", [command.hex()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()?;
    match had {
        Some((s, d, response)) if s == subject && d == digest => Ok(Some(response)),
        Some(_) => Err(refused(ErrorCode::RequestConflict, "This command ID was used for another command: make a new one.")),
        None => Ok(None),
    }
}

fn answered(c: &Connection, command: CommandId, subject: &str, digest: &str, response: &str, at: &str) -> Result<()> {
    c.execute(
        "INSERT INTO exec_owner_commands (principal, command_id, subject, digest, response, created_at) VALUES ('owner', ?1, ?2, ?3, ?4, ?5)",
        params![command.hex(), subject, digest, response, at],
    )?;
    Ok(())
}

fn revision_of(c: &Connection, name: &str) -> Result<Option<u64>> {
    Ok(c.query_row("SELECT revision FROM exec_pools WHERE name = ?1", [name], |r| r.get::<_, i64>(0)).optional()?.map(|r| r as u64))
}

/// §19.6's `PUT`: make the pool, or change the revision named. The answer
/// is its `PoolView`, as JSON.
pub fn put(shared: &Shared, name: &str, req: &PutPool) -> std::result::Result<String, ApiError> {
    if !name_ok(name) {
        return Err(api_error(ErrorCode::InvalidSpec, format!("{name:?} isn't a pool name: 1 to 32 lowercase letters, digits and dashes, starting with a letter or digit.")));
    }
    if let Some(p) = req.projects.as_ref().and_then(bad_pattern) {
        return Err(api_error(ErrorCode::InvalidSpec, format!("{p:?} isn't a project pattern: use *, owner/* or owner/name.")));
    }
    if req.description.as_ref().is_some_and(|d| d.len() > 500) {
        return Err(api_error(ErrorCode::InvalidSpec, "A pool's description is at most 500 characters."));
    }
    let body = json!({ "description": req.description, "projects": req.projects, "roles": req.roles, "expected_revision": req.expected_revision });
    let digest = digest(&body);
    let subject = format!("pool:{name}");
    let mut core = shared.lock();
    let at = core.clock.wall();
    let res = core.store.write(|tx| {
        let c = tx.conn();
        if let Some(r) = replayed(c, req.command_id, &subject, &digest)? {
            return Ok(r);
        }
        let now = revision_of(c, name)?;
        match (req.expected_revision, now) {
            (None, Some(n)) => return Err(stale(name, None, n)),
            (None, None) => {
                // Made again under an old name: never with a live grant that
                // named the old one, which would join it unasked (review r1
                // N6). A removal waits for those, so this guards only what
                // an older build left.
                let named = named_by(c, name)?;
                let invites = invited(c, name, &at)?;
                if !named.is_empty() || !invites.is_empty() {
                    let who = named.iter().chain(&invites).cloned().collect::<Vec<_>>().join(", ");
                    return Err(refused(ErrorCode::InvalidState, format!("Grants still name a pool {name} from before ({who}): change them first, or pick another name.")));
                }
                let generation: u64 =
                    c.query_row("SELECT v FROM meta WHERE k = ?1", [META_POOL_GEN], |r| r.get::<_, String>(0)).optional()?.and_then(|v| v.parse().ok()).unwrap_or(0) + 1;
                c.execute("INSERT OR REPLACE INTO meta (k, v) VALUES (?1, ?2)", params![META_POOL_GEN, generation.to_string()])?;
                c.execute(
                    "INSERT INTO exec_pools (name, description, projects, roles, generation, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
                    params![
                        name,
                        req.description.as_deref().filter(|d| !d.trim().is_empty()),
                        serde_json::to_string(&req.projects.clone().unwrap_or_default())?,
                        serde_json::to_string(&req.roles.clone().unwrap_or_default())?,
                        generation as i64,
                        at
                    ],
                )?;
                audit(c, "owner", "pool", &subject, Some(&format!("made, generation {generation}")), &at)?;
            }
            (Some(_), None) => return Err(refused(ErrorCode::NotFound, format!("There's no pool {name}."))),
            (Some(e), Some(n)) if e != n => return Err(stale(name, Some(e), n)),
            (Some(_), Some(_)) => {
                if let Some(d) = &req.description {
                    c.execute("UPDATE exec_pools SET description = ?2, updated_at = ?3 WHERE name = ?1", params![name, Some(d.as_str()).filter(|d| !d.trim().is_empty()), at])?;
                }
                if let Some(p) = &req.projects {
                    c.execute("UPDATE exec_pools SET projects = ?2, updated_at = ?3 WHERE name = ?1", params![name, serde_json::to_string(p)?, at])?;
                }
                if let Some(r) = &req.roles {
                    c.execute("UPDATE exec_pools SET roles = ?2, updated_at = ?3 WHERE name = ?1", params![name, serde_json::to_string(r)?, at])?;
                }
                audit(c, "owner", "pool", &subject, Some("changed"), &at)?;
            }
        }
        let view: PoolView = views::pool_view(c, name)?.ok_or_else(|| anyhow!("pool {name} went as it was written"))?;
        let response = serde_json::to_string(&view)?;
        answered(c, req.command_id, &subject, &digest, &response, &at)?;
        Ok(response)
    });
    let out = res.map_err(|e| as_api("a pool command", e))?;
    core.runs.wake();
    drop(core);
    Ok(out)
}

/// What keeps a pool: its members (workers not revoked whose grant names
/// it) and its live runs (placed by it, not ended), as a person reads them.
fn holding(c: &Connection, name: &str, at: &str) -> Result<(Vec<String>, Vec<String>, Vec<String>)> {
    let members = views::pool_view(c, name)?.map(|p| p.members.into_iter().map(|m| m.label).collect()).unwrap_or_default();
    let invites = invited(c, name, at)?;
    let mut st = c.prepare(
        "SELECT run_id FROM exec_runs WHERE status <> 'ended' AND json_valid(spec)
           AND json_extract(spec, '$.placement.mode') = 'pool' AND json_extract(spec, '$.placement.pool') = ?1 ORDER BY created_at",
    )?;
    let ids: Vec<String> = st.query_map([name], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    let mut runs = Vec::new();
    for id in ids {
        let run = crate::execution::ids::RunId::parse(&id).map_err(|e| anyhow!("{id:?}: {e}"))?;
        if let Some(r) = cs::run(c, run)? {
            runs.push(r.alias());
        }
    }
    Ok((members, runs, invites))
}

/// The labels of the unused, unexpired invites whose grant names `name`
/// (review r1 N6): the worker each would enroll joins the pool.
fn invited(c: &Connection, name: &str, at: &str) -> Result<Vec<String>> {
    let mut st = c.prepare(
        "SELECT label FROM exec_invites WHERE used_at IS NULL AND expires_at > ?2 AND json_valid(grant_json)
           AND EXISTS (SELECT 1 FROM json_each(grant_json, '$.pools') WHERE value = ?1) ORDER BY label",
    )?;
    Ok(st.query_map(params![name, at], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
}

/// Workers not revoked whose grant names `name`, by label: none once a
/// pool is removed, since its removal waits for them (review r1 N6).
fn named_by(c: &Connection, name: &str) -> Result<Vec<String>> {
    let mut st = c.prepare(
        "SELECT label FROM exec_workers WHERE state <> 'revoked' AND json_valid(grant_json)
           AND EXISTS (SELECT 1 FROM json_each(grant_json, '$.pools') WHERE value = ?1) ORDER BY label",
    )?;
    Ok(st.query_map([name], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
}

/// §19.6's `DELETE`: only a pool with no members, no live runs and no
/// unused invite naming it, at the revision named. The answer is `{removed: name}`, as JSON.
pub fn delete(shared: &Shared, name: &str, req: &DeletePool) -> std::result::Result<String, ApiError> {
    let digest = digest(&json!({ "remove": name, "expected_revision": req.expected_revision }));
    let subject = format!("pool:{name}");
    let mut core = shared.lock();
    let at = core.clock.wall();
    let res = core.store.write(|tx| {
        let c = tx.conn();
        if let Some(r) = replayed(c, req.command_id, &subject, &digest)? {
            return Ok(r);
        }
        let Some(now) = revision_of(c, name)? else { return Err(refused(ErrorCode::NotFound, format!("There's no pool {name}."))) };
        if now != req.expected_revision {
            return Err(stale(name, Some(req.expected_revision), now));
        }
        let (members, runs, invites) = holding(c, name, &at)?;
        if !members.is_empty() || !runs.is_empty() || !invites.is_empty() {
            let mut why = Vec::new();
            if !members.is_empty() {
                why.push(format!("its members {} (change their grants first)", members.join(", ")));
            }
            if !runs.is_empty() {
                why.push(format!("its live runs {} (let them end, or cancel them)", runs.join(", ")));
            }
            if !invites.is_empty() {
                why.push(format!("unused invites for {} that name it (let them expire)", invites.join(", ")));
            }
            return Err(refused(ErrorCode::InvalidState, format!("Pool {name} can't be removed while it has {}.", why.join(" and "))));
        }
        cs::delete_pool(c, name, &at)?;
        audit(c, "owner", "pool", &subject, Some("removed"), &at)?;
        let response = json!({ "removed": name }).to_string();
        answered(c, req.command_id, &subject, &digest, &response, &at)?;
        Ok(response)
    });
    let out = res.map_err(|e| as_api("removing a pool", e))?;
    core.runs.wake();
    drop(core);
    Ok(out)
}

#[cfg(test)]
mod tests;
