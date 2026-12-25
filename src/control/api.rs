//! The owner API v1: runs and workers, for `wh run`,
//! `wh workers` and the apps. Served on the hub's own listeners with their
//! own checks (`server::router`); the principal is the owner.
//!
//! - Reads take no hub lock: they read through `Store::readers()`.
//! - Every error is `{"error": ApiError}`, with its code's status.
//! - `POST /api/v1/runs` and a cancel go to the dispatcher through
//!   [`Dispatch`], the one seam to `control::dispatch`. Everything else a
//!   command does (mark lost, retry, resolve) commits here, through
//!   `admit::apply`, in one transaction with its command's row.
//! - Clients learn of a run's change from `/api/events`'s `run` event,
//!   which [`announce`] sends for every revision it sees.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::accept::{Accepted, api_error};
use super::admit::{self, Effects, End};
use super::record_outbox::{self, RunEntry};
use super::store::{self as cs, AttemptRow, RunRow};
use crate::execution::codes::{ApiError, ErrorCode, Outcome, ReasonCode};
use crate::execution::ids::{AttemptRef, CommandId, Digest, Revision, RunId, WorkerId};
use crate::execution::spec::{RawPlacement, RawTarget, RunRequest, SPEC_VERSION};
use crate::execution::state::{AttemptPhase, AttemptState, Desired, RunState, RunStatus};
use crate::execution::transition::{self as tr, Actor, Event};
use crate::hub::{Shared, Who};
use crate::store::Tx;

/// The principal every owner API call acts as.
pub const OWNER: &str = "owner";

// ---- the seam to the dispatcher ----------------------------------------------------

/// A cancel, as the owner API asks the dispatcher for one (an owner's
/// cancel). The dispatcher checks the revision again inside its own
/// transaction.
#[derive(Clone, Debug, PartialEq)]
pub struct Cancel {
    pub run: RunId,
    pub expected_revision: Revision,
    pub expected_attempt: Option<u32>,
    pub reason: Option<String>,
    /// Keep the pane open: the attempt ends in the cancel's own commit
    /// (`release_only` and A19t); else the pane is closed after it.
    pub keep_pane: bool,
}

/// A command kept by its ID (`exec_owner_commands`): what it asked,
/// as its digest. The same ID asking the same again gets its first answer.
#[derive(Clone, Debug, PartialEq)]
pub struct OwnerCommand {
    pub id: CommandId,
    pub digest: Digest,
}

/// What `exec_owner_commands` holds for a command's ID.
pub enum Seen {
    New,
    /// Its first answer's bytes.
    Replay(String),
    /// The ID was used for another command.
    Conflict(ApiError),
}

/// Look a command up by its ID, inside the caller's transaction.
pub fn seen(c: &Connection, run: RunId, cmd: &OwnerCommand) -> Result<Seen> {
    let had: Option<(String, String, String)> = c
        .query_row("SELECT subject, digest, response FROM exec_owner_commands WHERE principal = ?1 AND command_id = ?2", params![OWNER, cmd.id.hex()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()?;
    Ok(match had {
        None => Seen::New,
        Some((subject, digest, body)) if subject == format!("run:{}", run.hex()) && digest == cmd.digest.as_str() => Seen::Replay(body),
        Some(_) => {
            let mut e = api_error(ErrorCode::RequestConflict, format!("Command {} was already used for another command. Use a new command ID.", cmd.id.short()));
            e.run = Some(run);
            Seen::Conflict(e)
        }
    })
}

/// A command's 200 (`{run: RunState}`, the run as it is now), kept by its
/// ID in the caller's transaction, so a replay gets these bytes.
pub fn keep(c: &Connection, run: RunId, cmd: &OwnerCommand) -> Result<String> {
    let body = answer(c, run)?;
    c.execute(
        "INSERT INTO exec_owner_commands (principal, command_id, subject, digest, response, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![OWNER, cmd.id.hex(), format!("run:{}", run.hex()), cmd.digest.as_str(), body, crate::time::now_ms()],
    )?;
    Ok(body)
}

/// What the owner API needs of the dispatcher: its `submit` and
/// `cancel`, as the owner, and a retry's next attempt.
/// `control::dispatch::Dispatcher` implements it; tests give a stand-in.
pub trait Dispatch: Send + Sync {
    /// Normalize, accept, then place and drive the run. Returns once the
    /// run is durable; never waits on a runtime.
    #[allow(clippy::result_large_err)] // The API's own error body, answered as it is.
    fn submit(&self, shared: &Shared, req: RunRequest) -> std::result::Result<Accepted, ApiError>;
    /// A20 (or R2 in the queue), as the owner, with the command's row in
    /// the cancel's own commit (`keep`): (the 200's bytes, whether it's a
    /// replay). A racing duplicate gets the first one's bytes.
    #[allow(clippy::result_large_err)]
    fn cancel(&self, shared: &Shared, c: &Cancel, cmd: &OwnerCommand) -> std::result::Result<(String, bool), ApiError>;
    /// After a retry's commit (R5, after A28 for `--supersede`): the run is
    /// queued, and the dispatcher's pass places it, or its fast path when
    /// nothing else waits. A retry is never placed inline.
    fn wake(&self, shared: &Shared, run: RunId);
}

/// `/api/v1/runs*` and `/api/v1/workers*`, on this build's dispatcher.
pub fn routes() -> Router<Shared> {
    routes_with(Arc::new(crate::control::dispatch::Dispatcher))
}

/// The same routes on a dispatcher of the caller's (a test's stand-in).
pub fn routes_with(d: Arc<dyn Dispatch>) -> Router<Shared> {
    Router::new()
        .route("/api/v1/runs", get(runs_list).post(runs_submit))
        .route("/api/v1/runs/{run}", get(runs_one))
        .route("/api/v1/runs/{run}/commands", post(runs_command))
        .route("/api/v1/runs/{run}/results/{digest}", get(runs_result_file))
        .route("/api/v1/workers", get(workers_list))
        .route("/api/v1/workers/{worker}", get(workers_one))
        .route("/api/v1/workers/{worker}/browse", get(workers_browse))
        .layer(Extension(d))
}

// ---- answers ----------------------------------------------------------------------------

/// An `ApiError` as an error, so a refusal rolls its transaction back.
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

/// A refusal about one run, naming it.
fn refused_on(code: ErrorCode, message: impl Into<String>, run: &RunRow) -> anyhow::Error {
    let mut e = api_error(code, message);
    e.run = Some(run.run_id);
    if code == ErrorCode::StaleRevision {
        e.revision = Some(run.revision);
    }
    Refused(e).into()
}

/// A failure's `ApiError`: a refusal as it is; anything else is the
/// store's, logged with its correlation, and answered 503.
fn as_api(e: anyhow::Error) -> ApiError {
    match e.downcast::<Refused>() {
        Ok(Refused(api)) => api,
        Err(e) => {
            let mut api = api_error(ErrorCode::Unavailable, "Wheelhouse couldn't read or write its runs just now. Try again.");
            say!("runs: the owner API failed ({}): {e:#}", api.correlation);
            api.retry_after_ms = Some(1000);
            api
        }
    }
}

/// `{"error": ApiError}` with its status; a 429 says when to try
/// again in `retry-after` too, in whole seconds.
fn error(e: ApiError) -> Response {
    let status = StatusCode::from_u16(e.code.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let wait = (status == StatusCode::TOO_MANY_REQUESTS).then_some(e.retry_after_ms).flatten();
    let mut res = (status, Json(json!({ "error": e }))).into_response();
    if let Some(ms) = wait
        && let Ok(v) = HeaderValue::from_str(&crate::control::admission::retry_after_secs(ms).to_string())
    {
        res.headers_mut().insert(header::RETRY_AFTER, v);
    }
    res
}

/// A JSON body, exact bytes.
fn bytes(status: StatusCode, body: String) -> Response {
    (status, [(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))], body).into_response()
}

fn replayed(mut res: Response) -> Response {
    res.headers_mut().insert("x-wh-replayed", HeaderValue::from_static("true"));
    res
}

/// Read on a reader of its own, never under the hub lock; a store in
/// memory (tests) has none, so it's read under the lock there.
fn read<R>(shared: &Shared, mut f: impl FnMut(&Connection) -> Result<R>) -> Result<R> {
    let readers = shared.lock().store.readers();
    match readers.read(&mut f)? {
        Some(r) => Ok(r),
        None => f(shared.lock().store.conn()),
    }
}

// ---- POST /api/v1/runs ------------------------------------------------------------------

/// The submit: the request read and checked here (400, 422), then the
/// dispatcher's `submit`. 202 with the stored bytes, `Location`, and
/// `x-wh-replayed` on a replay.
async fn runs_submit(State(shared): State<Shared>, Extension(d): Extension<Arc<dyn Dispatch>>, body: Bytes) -> Response {
    let req = match request(&shared, &body) {
        Ok(r) => r,
        Err(e) => return error(e),
    };
    // A run for a docket this hub doesn't write is the Studio's,
    // when this Mac's worker serves one: sent there with its request ID. A
    // request this hub took already is its own, and replays here; one sent
    // there before goes there again, or, the Studio not reached, is never
    // started here.
    match super::forward::route(&shared, Some(req.request_id), true, &req.spec.target, req.spec.placement.as_ref()) {
        super::forward::Route::Here => {}
        super::forward::Route::There(s) => return super::forward::submit(&shared, &s, req).await,
        super::forward::Route::Refuse(e) => return error(e),
    }
    let sh = shared.clone();
    let res = tokio::task::spawn_blocking(move || d.submit(&sh, req).map_err(Box::new)).await;
    match res {
        Ok(Ok(acc)) => submitted(&acc),
        Ok(Err(e)) => error(*e),
        Err(e) => error(as_api(anyhow!("the submit stopped: {e}"))),
    }
}

/// The 202 for an accepted run, or its replay.
fn submitted(acc: &Accepted) -> Response {
    let mut res = bytes(StatusCode::ACCEPTED, acc.body.clone());
    if let Ok(v) = HeaderValue::from_str(&format!("/api/v1/runs/{}", acc.run.hex())) {
        res.headers_mut().insert(header::LOCATION, v);
    }
    if acc.replayed { replayed(res) } else { res }
}

/// A `RunRequest` from the body, with the refusals that come before the
/// dispatcher: a body that isn't one (400 `malformed`, a duplicate field
/// included), another version (400), a required feature this build
/// doesn't know (422 `unsupported_feature`), and what Fleet v2 leaves on
/// the legacy path (422 `invalid_spec`): Herdr and shared dockets.
#[allow(clippy::result_large_err)] // The API's own error body, answered as it is.
fn request(shared: &Shared, body: &[u8]) -> std::result::Result<RunRequest, ApiError> {
    let v: Value = serde_json::from_slice(body).map_err(|e| api_error(ErrorCode::Malformed, format!("The body isn't JSON: {e}.")))?;
    if !v.is_object() || v.get("v").is_none() {
        return Err(api_error(ErrorCode::Malformed, "That isn't a run request: it's an object with \"v\", \"request_id\" and \"spec\"."));
    }
    // The versions first: another version's shape may not read as this one's.
    if v.get("v").and_then(Value::as_u64) != Some(1) {
        return Err(api_error(ErrorCode::UnsupportedVersion, "This hub takes run requests of version 1 (\"v\": 1)."));
    }
    if let Some(sv) = v.get("spec").and_then(|s| s.get("v"))
        && sv.as_u64() != Some(SPEC_VERSION as u64)
    {
        return Err(api_error(ErrorCode::UnsupportedVersion, format!("This hub takes run specs of version {SPEC_VERSION} (\"spec\": {{\"v\": {SPEC_VERSION}}}).")));
    }
    let req: RunRequest = serde_json::from_slice(body).map_err(|e| api_error(ErrorCode::Malformed, format!("That isn't a run request: {e}.")))?;
    if let Some(f) = req.requires.iter().next() {
        return Err(api_error(ErrorCode::UnsupportedFeature, format!("This hub doesn't know the feature {f:?} the request requires.")));
    }
    if let RawTarget::Docket { docket } = &req.spec.target {
        let d = docket.trim().to_ascii_uppercase();
        if shared.lock().team.as_ref().is_some_and(|t| t.shares(&d)) {
            let mut e = api_error(ErrorCode::InvalidSpec, "Shared dockets can't take runs yet: start its agent with wh start.");
            e.docket = Some(d);
            return Err(e);
        }
    }
    let herdr = match &req.spec.placement {
        Some(RawPlacement::Basic { host }) => host.trim().to_ascii_lowercase().starts_with("herdr:"),
        // Anything else runs on this Mac's own worker in M1: Herdr when it spawns there.
        _ => crate::runtime::spawn_kind() == crate::runtime::Kind::Herdr,
    };
    if herdr {
        return Err(api_error(ErrorCode::InvalidSpec, "A fleet runs agents in Rex only: start a Herdr agent with wh start."));
    }
    Ok(req)
}

#[derive(Deserialize)]
struct ResultDownloadQuery {
    #[serde(default)]
    download: Option<String>,
}

/// `GET /api/v1/runs/{run}/results/{digest}`: verify `digest` belongs to an
/// `exec_results` row of `run` (either in `files` or `bundle`), read the bytes
/// from `blobs`, and serve with strict sandbox CSP + `X-Content-Type-Options: nosniff`.
async fn runs_result_file(State(shared): State<Shared>, Path((run, raw_digest)): Path<(String, String)>, Query(q): Query<ResultDownloadQuery>) -> Response {
    let normalized = if raw_digest.starts_with("sha256:") { raw_digest.clone() } else { format!("sha256:{raw_digest}") };
    let want = match Digest::parse(&normalized) {
        Ok(d) => d,
        Err(_) => return error(api_error(ErrorCode::Malformed, format!("{raw_digest:?} isn't a sha256 digest."))),
    };
    enum Lookup {
        RunMissing(ApiError),
        FileMissing(ApiError),
        Found { id: RunId, filename: String, bytes: Vec<u8>, is_bundle: bool },
    }
    let res = read(&shared, |c| -> Result<Lookup> {
        let id = match find_run(c, &run) {
            Ok(id) => id,
            Err(e) => {
                let api = as_api(e);
                return if api.code == ErrorCode::NotFound { Ok(Lookup::RunMissing(api)) } else { Err(Refused(api).into()) };
            }
        };
        let Some(run_row) = cs::run(c, id)? else {
            return Ok(Lookup::RunMissing(api_error(ErrorCode::NotFound, format!("There's no run {run}."))));
        };
        let mut st = c.prepare("SELECT name, files, bundle FROM exec_results WHERE run_id = ?1 ORDER BY n DESC, version DESC")?;
        let rows: Vec<(String, String, Option<String>)> = st.query_map([id.hex()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
        let mut matched: Option<(String, bool)> = None;
        for (res_name, files_json, bundle_json) in rows {
            if let Ok(files) = serde_json::from_str::<Vec<crate::execution::wire::FileRef>>(&files_json)
                && let Some(f) = files.into_iter().find(|f| f.digest == want)
            {
                matched = Some((crate::artifacts::clean_name(&f.path), false));
                break;
            }
            if let Some(bj) = bundle_json
                && let Ok(b) = serde_json::from_str::<crate::execution::workspace::ReturnBundle>(&bj)
                && b.digest == want
            {
                let safe_alias = run_row.alias().replace('/', "-");
                let safe_name = crate::artifacts::clean_name(&format!("{safe_alias}-{res_name}.bundle"));
                matched = Some((safe_name, true));
                break;
            }
        }
        let Some((filename, is_bundle)) = matched else {
            return Ok(Lookup::FileMissing(api_error(ErrorCode::NotFound, format!("Run {} has no result file with digest {}.", run_row.alias(), want))));
        };
        let bytes: Option<Vec<u8>> = c.query_row("SELECT bytes FROM blobs WHERE digest = ?1", [want.hex()], |r| r.get(0)).optional()?;
        let Some(bytes) = bytes else {
            return Ok(Lookup::FileMissing(api_error(ErrorCode::NotFound, format!("Result blob {} is missing from storage.", want))));
        };
        Ok(Lookup::Found { id, filename, bytes, is_bundle })
    });
    let (id, filename, content, is_bundle) = match res {
        Ok(Lookup::Found { id, filename, bytes, is_bundle }) => (id, filename, bytes, is_bundle),
        Ok(Lookup::FileMissing(api)) => return error(api),
        Ok(Lookup::RunMissing(api)) => {
            if let Some(s) = super::forward::studio(&shared) {
                let suffix = if q.download.is_some() { "?download=1" } else { "" };
                let path = format!("/api/v1/runs/{}/results/{}{suffix}", crate::enc(&run), crate::enc(&raw_digest));
                return super::forward::run_call(&s, reqwest::Method::GET, &path, None).await;
            }
            return error(api);
        }
        Err(e) => return error(as_api(e)),
    };
    if let Some(refused) = two_runs(&shared, &run, id).await {
        return error(refused);
    }
    let mut ty = if is_bundle { "application/octet-stream".to_string() } else { crate::artifacts::media_type(&filename).to_string() };
    if ty.starts_with("text/") || ty == "application/json" || ty == "image/svg+xml" {
        ty.push_str("; charset=utf-8");
    }
    let force_download = q.download.is_some() || is_bundle || ty == "application/octet-stream";
    let disposition = format!("{}; filename=\"{}\"", if force_download { "attachment" } else { "inline" }, filename.replace('"', ""));
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, ty),
            (header::CONTENT_DISPOSITION, disposition),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
            (header::CONTENT_SECURITY_POLICY, "default-src 'none'; sandbox".into()),
            (header::CACHE_CONTROL, "private, max-age=31536000, immutable".into()),
        ],
        content,
    )
        .into_response()
}

// ---- GET /api/v1/runs/{run} and the list ---------------------------------------------

async fn runs_one(State(shared): State<Shared>, Path(run): Path<String>) -> Response {
    let settings = super::dispatch::Settings::now();
    let (facts, readers, live) = {
        let core = shared.lock();
        (super::dispatch::facts(&core), core.store.readers(), core.live.clone())
    };
    let go = |c: &Connection| {
        let id = find_run(c, &run)?;
        cs::run(c, id)?.ok_or_else(|| refused(ErrorCode::NotFound, format!("There's no run {run}.")))?;
        Ok((id, shown(c, &facts, &settings, &live, id)?))
    };
    let res = match readers.read(go) {
        Ok(Some(r)) => Ok(r),
        Ok(None) => go(shared.lock().store.conn()),
        Err(e) => Err(e),
    };
    match res {
        Ok((id, v)) => {
            // An alias both hubs gave (a docket whose pen moved between them)
            // is asked about, never guessed.
            if let Some(refused) = two_runs(&shared, &run, id).await {
                return error(refused);
            }
            Json(v).into_response()
        }
        Err(e) => {
            let e = as_api(e);
            match (e.code, super::forward::studio(&shared)) {
                // Any run this hub doesn't have is the Studio's to show.
                (ErrorCode::NotFound, Some(s)) => super::forward::run_call(&s, reqwest::Method::GET, &format!("/api/v1/runs/{}", crate::enc(&run)), None).await,
                _ => error(e),
            }
        }
    }
}

/// When `name` is an alias and the Studio has a run by it too: the refusal
/// that asks which one is meant. Asked only for an alias, and
/// only while this Mac's worker serves a Studio.
async fn two_runs(shared: &Shared, name: &str, here: RunId) -> Option<ApiError> {
    if !name.contains('/') {
        return None;
    }
    let s = super::forward::studio(shared)?;
    let there = super::forward::also_there(&s, name).await?;
    (there != here.hex()).then(|| super::forward::two_runs(&s, name.trim(), &here.hex(), &there))
}

/// A run with its attempts and what's allowed now: the feed's run object
/// (`control::views`), as a command's 200 carries it.
fn view(c: &Connection, id: RunId) -> Result<crate::control::views::RunObject> {
    crate::control::views::run_object(c, id)?.ok_or_else(|| anyhow!("run {id} wasn't kept"))
}

/// `GET /api/v1/runs/{run}`: the run object, plus its `placement`
/// (`Explanation`), `allocations` (`[{attempt, class, amount, state}]`),
/// and for a live remote binding its `live: {state, prompt}`
/// (`control::live`) and any T11 `blocked_by` on its current binding.
fn shown(c: &Connection, facts: &super::dispatch::Facts, settings: &super::dispatch::Settings, live: &super::live::Bindings, id: RunId) -> Result<Value> {
    let mut v = serde_json::to_value(view(c, id)?)?;
    let allocations: Vec<Value> = cs::allocations_of(c, id)?.into_iter().map(|a| json!({ "attempt": a.attempt, "class": a.class, "amount": a.amount, "state": a.state })).collect();
    v["allocations"] = json!(allocations);
    v["placement"] = serde_json::to_value(super::placement::explain_on(c, facts, settings, &id.hex())?)?;
    super::views::enrich_run(c, live, &mut v)?;
    Ok(v)
}

#[derive(Deserialize)]
struct ListQ {
    docket: Option<String>,
    status: Option<String>,
    limit: Option<String>,
    after: Option<String>,
    /// A project key: `repo:acme/api`, `folder:/Users/you/x`, or
    /// `acme/api` for its repo.
    project: Option<String>,
    /// A worker, by ID or label: the runs whose current attempt is on it.
    worker: Option<String>,
}

/// What a list asks for, past its page: its docket, project and worker.
#[derive(Clone, Debug, Default)]
struct Filter {
    docket: Option<String>,
    project: Option<String>,
    worker: Option<String>,
}

/// A project as the list takes it: a key as it is, or `owner/name` as its repo's.
fn project_key(p: &str) -> String {
    let p = p.trim();
    if p.starts_with("repo:") || p.starts_with("folder:") { p.to_string() } else { format!("repo:{p}") }
}

/// The most a page holds.
const PAGE_MAX: u32 = 200;

/// `GET /api/v1/runs?docket=D-12&status=live&limit=50&after=<run>`, with
/// `project=` and `worker=` (M3): newest first, `next` naming where
/// the next page starts. `status=queued` is the runs waiting to be placed.
async fn runs_list(State(shared): State<Shared>, Query(q): Query<ListQ>) -> Response {
    let status = q.status.as_deref().unwrap_or("live");
    if !matches!(status, "live" | "ended" | "all" | "queued") {
        return error(api_error(ErrorCode::Malformed, format!("status is live, queued, ended or all, not {status:?}.")));
    }
    let limit = match q.limit.as_deref().map(str::parse::<u32>) {
        None => 50,
        Some(Ok(n)) if (1..=PAGE_MAX).contains(&n) => n,
        _ => return error(api_error(ErrorCode::Malformed, format!("limit is a number from 1 to {PAGE_MAX}."))),
    };
    let after = match q.after.as_deref().map(RunId::parse) {
        None => None,
        Some(Ok(r)) => Some(r),
        Some(Err(_)) => return error(api_error(ErrorCode::Malformed, "after is a run's ID, as a page's next gives it.")),
    };
    let docket = q.docket.as_deref().map(|d| d.trim().to_ascii_uppercase()).filter(|d| !d.is_empty());
    let project = q.project.as_deref().filter(|p| !p.trim().is_empty()).map(project_key);
    let worker = q.worker.as_deref().map(str::trim).filter(|w| !w.is_empty()).map(str::to_string);
    let live = shared.lock().live.clone();
    let res = read(&shared, |c| {
        let worker = match &worker {
            Some(w) => Some(crate::control::enroll::worker_named(c, w)?.ok_or_else(|| refused(ErrorCode::NotFound, format!("There's no worker {w}.")))?.hex()),
            None => None,
        };
        let (runs, next) = list(c, &Filter { docket: docket.clone(), project: project.clone(), worker }, status, limit, after)?;
        let mut out = Vec::with_capacity(runs.len());
        for r in runs {
            let mut v = serde_json::to_value(r)?;
            super::views::enrich_run(c, &live, &mut v)?;
            out.push(v);
        }
        Ok((out, next))
    });
    match res {
        Ok((runs, next)) => {
            let mut v = json!({ "runs": runs, "next": next });
            // The runs other control planes placed on this Mac, from its
            // worker's journal, labeled with their control plane's name. On
            // the first page of the live ones, for no docket in particular.
            if after.is_none() && docket.is_none() && project.is_none() && worker.is_none() && matches!(status, "live" | "all") {
                let w = shared.lock().runs.worker.clone();
                match w.map(|w| w.elsewhere()) {
                    Some(Ok(e)) if !e.is_empty() => v["elsewhere"] = json!(e),
                    Some(Err(e)) => say!("runs: the worker's journal didn't read for the runs placed here: {e:#}"),
                    _ => {}
                }
            }
            Json(v).into_response()
        }
        Err(e) => error(as_api(e)),
    }
}

/// A page of runs, newest first, with their attempts; and the last one's ID
/// when there's more.
fn list(c: &Connection, f: &Filter, status: &str, limit: u32, after: Option<RunId>) -> Result<(Vec<RunState>, Option<RunId>)> {
    let cursor: Option<(String, String)> = match after {
        Some(a) => Some(
            c.query_row("SELECT created_at, run_id FROM exec_runs WHERE run_id = ?1", [a.hex()], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?
                .ok_or_else(|| refused(ErrorCode::Malformed, format!("There's no run {a} to page after.")))?,
        ),
        None => None,
    };
    let state = match status {
        "live" => "status <> 'ended'",
        "ended" => "status = 'ended'",
        "queued" => "status = 'queued'",
        _ => "1",
    };
    let sql = format!(
        "SELECT run_id FROM exec_runs WHERE {state} AND (?1 IS NULL OR docket = ?1) AND (?2 IS NULL OR (created_at, run_id) < (?2, ?3))
           AND (?5 IS NULL OR project = ?5)
           AND (?6 IS NULL OR EXISTS (SELECT 1 FROM exec_attempts a WHERE a.run_id = exec_runs.run_id AND a.n = exec_runs.current_n AND a.worker_id = ?6))
         ORDER BY created_at DESC, run_id DESC LIMIT ?4"
    );
    let (at, id) = cursor.unzip();
    let mut st = c.prepare(&sql)?;
    let ids: Vec<String> = st.query_map(params![f.docket, at, id, limit + 1, f.project, f.worker], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    let more = ids.len() > limit as usize;
    let mut runs = Vec::new();
    for id in ids.iter().take(limit as usize) {
        let id = RunId::parse(id).map_err(|e| anyhow!("{e}"))?;
        if let Some(s) = cs::run_state(c, id)? {
            runs.push(s);
        }
    }
    let next = if more { runs.last().map(|r| r.run) } else { None };
    Ok((runs, next))
}

/// A run named as the CLI takes it: its ID, an 8-hex (or longer) prefix of
/// it, its alias (`D-57/r1`), or one of its attempts' (`D-57/r1.1`).
fn find_run(c: &Connection, s: &str) -> Result<RunId> {
    let s = s.trim();
    if let Ok(id) = RunId::parse(s) {
        return Ok(id);
    }
    if let Some((docket, rest)) = s.split_once('/') {
        let n = rest.strip_prefix(['r', 'R']).map(|n| n.split('.').next().unwrap_or(n)).and_then(|n| n.parse::<u32>().ok());
        let Some(n) = n else { return Err(refused(ErrorCode::Malformed, format!("{s:?} isn't a run: name one as D-12/r2, or by its ID."))) };
        let docket = docket.trim().to_ascii_uppercase();
        let id: Option<String> = c.query_row("SELECT run_id FROM exec_runs WHERE docket = ?1 AND ordinal = ?2", params![docket, n], |r| r.get(0)).optional()?;
        return match id {
            Some(id) => RunId::parse(&id).map_err(|e| anyhow!("{e}")),
            None => Err(refused(ErrorCode::NotFound, format!("There's no run {docket}/r{n}."))),
        };
    }
    let hex = s.to_ascii_lowercase();
    if (8..32).contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut st = c.prepare("SELECT run_id FROM exec_runs WHERE substr(run_id, 1, ?2) = ?1 LIMIT 2")?;
        let ids: Vec<String> = st.query_map(params![hex, hex.len() as i64], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        return match ids.as_slice() {
            [one] => RunId::parse(one).map_err(|e| anyhow!("{e}")),
            [] => Err(refused(ErrorCode::NotFound, format!("There's no run {s}."))),
            _ => Err(refused(ErrorCode::Malformed, format!("More than one run starts with {s}: give more of its ID, or its alias."))),
        };
    }
    Err(refused(ErrorCode::Malformed, format!("{s:?} isn't a run: name one by its ID, an 8-character prefix of it, or its alias (D-12/r2).")))
}

// ---- POST /api/v1/runs/{run}/commands -----------------------------------------------------

/// A command's body.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandBody {
    command_id: CommandId,
    action: Action,
    expected_revision: Revision,
    #[serde(default)]
    expected_attempt: Option<u32>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default, rename = "as")]
    as_: Option<ResolveAs>,
    #[serde(default)]
    supersede: bool,
    #[serde(default)]
    keep_pane: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Cancel,
    Retry,
    Resolve,
    MarkLost,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ResolveAs {
    Lost,
    Canceled,
}

impl CommandBody {
    /// What the command asks, without its ID: the same intent digests the
    /// same (`exec_owner_commands.digest`).
    fn digest(&self) -> Digest {
        let reason = self.reason.as_deref().map(str::trim).filter(|r| !r.is_empty());
        let v = json!({
            "action": self.action, "expected_revision": self.expected_revision, "expected_attempt": self.expected_attempt,
            "reason": reason, "as": self.as_, "supersede": self.supersede, "keep_pane": self.keep_pane,
        });
        Digest::of(v.to_string().as_bytes())
    }

    fn reason(&self) -> Option<String> {
        self.reason.as_deref().map(str::trim).filter(|r| !r.is_empty()).map(str::to_string)
    }

    fn key(&self) -> OwnerCommand {
        OwnerCommand { id: self.command_id, digest: self.digest() }
    }
}

/// `POST /api/v1/runs/{run}/commands`: cancel (the dispatcher's), retry,
/// resolve and mark_lost (here). 200 `{run: RunState}`; the same
/// command ID with the same body answers its first bytes again, with
/// `x-wh-replayed`.
async fn runs_command(State(shared): State<Shared>, Extension(d): Extension<Arc<dyn Dispatch>>, Path(run): Path<String>, body: Bytes) -> Response {
    // A command for a run this hub doesn't have goes to the Studio, as
    // it was sent (`wh run cancel` and the rest).
    if let Some(s) = super::forward::studio(&shared) {
        let here = read(&shared, |c| {
            let id = find_run(c, &run)?;
            cs::run(c, id)?.ok_or_else(|| refused(ErrorCode::NotFound, format!("There's no run {run}.")))
        })
        .map_err(as_api);
        match here {
            Err(e) if e.code == ErrorCode::NotFound => {
                return super::forward::run_call(&s, reqwest::Method::POST, &format!("/api/v1/runs/{}/commands", crate::enc(&run)), Some(body.to_vec())).await;
            }
            Ok(r) => {
                if let Some(refused) = two_runs(&shared, &run, r.run_id).await {
                    return error(refused);
                }
            }
            Err(_) => {}
        }
    }
    let cmd: CommandBody = match serde_json::from_slice(&body) {
        Ok(c) => c,
        Err(e) => return error(api_error(ErrorCode::Malformed, format!("That isn't a run command: {e}."))),
    };
    match (cmd.action, cmd.reason(), cmd.as_) {
        (Action::MarkLost, None, _) => return error(api_error(ErrorCode::InvalidSpec, "Say why it's lost: mark_lost needs a reason.")),
        (Action::Resolve, _, None) => return error(api_error(ErrorCode::InvalidSpec, "Say how it ended: resolve needs as, lost or canceled.")),
        (Action::Resolve, None, _) => return error(api_error(ErrorCode::InvalidSpec, "Say what proves it stopped: resolve needs a reason.")),
        _ => {}
    }
    let sh = shared.clone();
    let res = tokio::task::spawn_blocking(move || command(&sh, d.as_ref(), &run, &cmd).map_err(Box::new)).await;
    match res {
        Ok(Ok((body, again))) => {
            let res = bytes(StatusCode::OK, body);
            if again { replayed(res) } else { res }
        }
        Ok(Err(e)) => error(*e),
        Err(e) => error(as_api(anyhow!("the command stopped: {e}"))),
    }
}

/// A command, done: (the 200's bytes, whether it's a replay).
#[allow(clippy::result_large_err)] // The API's own error body, answered as it is.
fn command(shared: &Shared, d: &dyn Dispatch, run: &str, cmd: &CommandBody) -> std::result::Result<(String, bool), ApiError> {
    if cmd.action == Action::Cancel {
        return cancel(shared, d, run, cmd);
    }
    let mut core = shared.lock();
    // A27's stop proof is the mirror's (the pane shown gone), read under the
    // same lock as the commit, so nothing moves between.
    let gone = (cmd.action == Action::Resolve).then(|| shown_gone(&core, run)).flatten();
    // R5's new place and aging start on the hub's clock.
    let now = core.clock.wall();
    let res = core.commit(&[Who::Hub], |tx, s| {
        let r = checked(tx.conn(), run, cmd)?;
        let r = match r {
            Checked::Replay(body) => return Ok((body, true, None, false)),
            Checked::Run(r) => *r,
        };
        let current = r.current_n.map(|n| cs::attempt(tx.conn(), AttemptRef { run: r.run_id, n })).transpose()?.flatten();
        let (wake, released) = match cmd.action {
            Action::MarkLost => (None, mark_lost(tx, s, &r, current, cmd, &now)?),
            Action::Resolve => (None, resolve(tx, s, &r, current, cmd, gone).map(|_| false)?),
            Action::Retry => (Some(retry(tx, s, &r, current, cmd, &now)?), false),
            Action::Cancel => unreachable!("taken above"),
        };
        let body = answer(tx.conn(), r.run_id)?;
        remember(tx.conn(), &r, cmd, &body)?;
        Ok((body, false, wake, released))
    });
    if matches!(&res, Ok(((_, false, _, true), _))) {
        core.runs.wake();
    }
    // A canceled run marked lost: its pane, if the mirror shows it already,
    // closes (the cancel stands).
    if cmd.action == Action::MarkLost
        && matches!(&res, Ok(((_, false, _, _), _)))
        && let Ok(Some(r)) = find_run(core.store.conn(), run).and_then(|id| cs::run(core.store.conn(), id))
    {
        crate::agents::take_unknown_on(&mut core, &r.docket);
    }
    drop(core);
    match res {
        Ok(((body, again, wake, _), _)) => {
            if let Some(run) = wake {
                d.wake(shared, run);
            }
            Ok((body, again))
        }
        Err(e) => Err(as_api(e)),
    }
}

/// The current attempt's pane, and whether the mirror shows it gone (A27's
/// stop proof); none when there's no such pane to look at.
fn shown_gone(core: &crate::hub::Core, run: &str) -> Option<(String, bool)> {
    let c = core.store.conn();
    let r = cs::run(c, find_run(c, run).ok()?).ok()??;
    let a = cs::attempt(c, AttemptRef { run: r.run_id, n: r.current_n? }).ok()??;
    let b = cs::binding_of(c, a.attempt_ref()).ok()??;
    let block = b.block.clone()?;
    // A remote attempt's pane is on its worker's Rex: only its worker shows
    // it gone (its inventory, an Inspect's answer, a `Stopped`), never this
    // Mac's mirror.
    let gone = if a.kind == crate::execution::transition::AttemptKind::Remote {
        crate::control::worker_api::shown_gone_by_worker(core, &a, &b)
    } else {
        core.mirror.seen(&block) == crate::mirror::Seen::Gone
    };
    Some((block, gone))
}

/// What a command's checks found: its first answer again, or the run to
/// act on.
enum Checked {
    Replay(String),
    Run(Box<RunRow>),
}

/// A command's checks, inside its transaction: a replay or a conflict by
/// its ID; the run (404); a run that ended, for what only a live one takes
/// (409 `already_ended`); and the revision it was read at (409
/// `stale_revision`, with the current one).
fn checked(c: &Connection, run: &str, cmd: &CommandBody) -> Result<Checked> {
    let id = find_run(c, run)?;
    match seen(c, id, &cmd.key())? {
        Seen::New => {}
        Seen::Replay(body) => return Ok(Checked::Replay(body)),
        Seen::Conflict(e) => return Err(Refused(e).into()),
    }
    let r = cs::run(c, id)?.ok_or_else(|| refused(ErrorCode::NotFound, format!("There's no run {run}.")))?;
    let doing = match cmd.action {
        Action::Cancel => "canceling",
        Action::Retry => "retrying",
        Action::Resolve => "resolving",
        Action::MarkLost => "marking it lost",
    };
    if r.status == RunStatus::Ended && cmd.action != Action::Retry {
        let what = r.outcome.map(|o| cs::word(&o).replace('_', " ")).unwrap_or_else(|| "ended".into());
        return Err(refused_on(ErrorCode::AlreadyEnded, format!("{} already ended: {what}.", r.alias()), &r));
    }
    if r.revision != cmd.expected_revision {
        return Err(refused_on(
            ErrorCode::StaleRevision,
            format!("{} changed since revision {}: it's {} now. Look again before {doing}.", r.alias(), cmd.expected_revision, cs::word(&r.status).replace('_', " ")),
            &r,
        ));
    }
    if let Some(n) = cmd.expected_attempt
        && r.current_n != Some(n)
    {
        let now = r.current_n.map(|c| format!("attempt {c}")).unwrap_or_else(|| "no attempt".into());
        return Err(refused_on(ErrorCode::StaleRevision, format!("{} is on {now} now, not attempt {n}. Look again before {doing}.", r.alias()), &r));
    }
    Ok(Checked::Run(Box::new(r)))
}

/// The 200's body: the run as it is now, with its attempts.
/// With its `permitted`, as `GET /api/v1/runs/{run}` gives it, so a client
/// needn't read the run again.
fn answer(c: &Connection, run: RunId) -> Result<String> {
    Ok(serde_json::to_string(&json!({ "run": view(c, run)? }))?)
}

/// Keep a command's answer by its ID (`exec_owner_commands`).
fn remember(c: &Connection, r: &RunRow, cmd: &CommandBody, body: &str) -> Result<()> {
    c.execute(
        "INSERT INTO exec_owner_commands (principal, command_id, subject, digest, response, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![OWNER, cmd.command_id.hex(), format!("run:{}", r.run_id.hex()), cmd.digest().as_str(), body, crate::time::now_ms()],
    )?;
    Ok(())
}

/// An owner's word on a run, kept with its reason (`exec_audit`).
pub(crate) fn audit(c: &Connection, action: &str, r: &RunRow, reason: Option<&str>) -> Result<()> {
    c.execute(
        "INSERT INTO exec_audit (at, principal, action, subject, reason) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![crate::time::now_ms(), OWNER, action, format!("run:{}", r.run_id.hex()), reason],
    )?;
    Ok(())
}

/// The attempt a command acts on: the run's current one, while it's live.
fn live<'a>(r: &RunRow, current: Option<&'a AttemptRow>, doing: &str) -> Result<&'a AttemptRow> {
    match current {
        Some(a) if a.phase != AttemptPhase::Ended => Ok(a),
        _ => Err(refused_on(ErrorCode::InvalidState, format!("{} has no attempt under way to {doing}.", r.alias()), r)),
    }
}

fn alias_of(r: &RunRow, a: &AttemptRow) -> String {
    format!("{}.{}", r.alias(), a.n)
}

/// An attempt's pane, for its `release`.
fn block_of(c: &Connection, a: &AttemptRow) -> Result<String> {
    Ok(cs::binding_of(c, a.attempt_ref())?.and_then(|b| b.block).unwrap_or_default())
}

/// A28's check: never for a writable workspace until its lock is
/// released with proof. In M1 every dispatched workspace is a folder.
fn writable(r: &RunRow, a: &AttemptRow, doing: &str) -> Result<()> {
    let spec = r.spec()?;
    if matches!(spec.workspace, crate::execution::spec::WorkspaceSpec::Git { mode: crate::execution::spec::IsolationMode::Writable, .. }) {
        return Err(refused_on(
            ErrorCode::UnsupportedFeature,
            format!("{} holds a writable workspace: its lock needs stop proof before {doing} (wh run resolve).", alias_of(r, a)),
            r,
        ));
    }
    Ok(())
}

/// A28 on `mark_lost`: the attempt ends `lost` on your word, with
/// no new attempt. Its slot and any lock stay held until stop or absence
/// proof (`held`). Its release, if claimed, and `run ended` with `by`, in
/// one commit with the command. On a revoked worker, the revoke was
/// isolation proof: the hold lets go of its slot, permits and lock at
/// once, in that commit.
fn mark_lost(tx: &mut Tx<'_>, s: &mut crate::hub::Signer<'_>, r: &RunRow, current: Option<AttemptRow>, cmd: &CommandBody, now: &str) -> Result<bool> {
    let a = live(r, current.as_ref(), "mark lost")?;
    let step = tr::step(&a.attempt(), &Event::MarkLost, Actor::Owner).map_err(|_| {
        refused_on(
            ErrorCode::InvalidState,
            format!("{} is {}: only an uncertain or quarantined attempt can be marked lost. Cancel it instead.", alias_of(r, a), cs::word(&a.phase)),
            r,
        )
    })?;
    writable(r, a, "it's marked lost")?;
    let block = block_of(tx.conn(), a)?;
    let fx = Effects {
        end: Some(End::new(Outcome::Lost, ReasonCode::Lost)),
        by: Some(s.owner().to_string()),
        hold: true,
        release: Some(json!({ "reason": "marked lost", "block": block })),
        at: Some(now.to_string()),
        ..Default::default()
    };
    admit::apply(tx, s, r, a, step, fx)?;
    let released = if let Some(w) = a.worker_id
        && cs::worker(tx.conn(), w)?.is_some_and(|w| w.state == "revoked")
    {
        cs::release_held(tx.conn(), a.attempt_ref(), now)?
    } else {
        false
    };
    audit(tx.conn(), "mark_lost", r, cmd.reason().as_deref())?;
    Ok(released)
}

/// A27: a quarantined attempt ends `lost` or `canceled`, your word,
/// with stop proof: its recorded pane shown gone by the mirror.
fn resolve(tx: &mut Tx<'_>, s: &mut crate::hub::Signer<'_>, r: &RunRow, current: Option<AttemptRow>, cmd: &CommandBody, gone: Option<(String, bool)>) -> Result<()> {
    let a = live(r, current.as_ref(), "resolve")?;
    let step = tr::step(&a.attempt(), &Event::Resolve, Actor::Owner)
        .map_err(|_| refused_on(ErrorCode::InvalidState, format!("{} is {}: only a quarantined attempt is resolved.", alias_of(r, a), cs::word(&a.phase)), r))?;
    let block = block_of(tx.conn(), a)?;
    // No pane on record is the "the create may have run" case (A9, A31u
    // before A7): never proof. Mark lost keeps its slot.
    if block.is_empty() {
        return Err(refused_on(
            ErrorCode::InvalidState,
            format!("{} has no pane on record, and its create may have run, so nothing proves it stopped: mark it lost instead.", alias_of(r, a)),
            r,
        ));
    }
    let proven = gone.as_ref().is_some_and(|(b, g)| *b == block && *g);
    if !proven {
        return Err(refused_on(
            ErrorCode::InvalidState,
            format!("{}'s pane ({block}) isn't shown closed, so nothing proves it stopped: close it first, or mark it lost.", alias_of(r, a)),
            r,
        ));
    }
    let (outcome, reason) = match cmd.as_ {
        Some(ResolveAs::Canceled) => (Outcome::Canceled, ReasonCode::CanceledByOwner),
        _ => (Outcome::Lost, ReasonCode::Lost),
    };
    let fx =
        Effects { end: Some(End::new(outcome, reason)), by: Some(s.owner().to_string()), release: Some(json!({ "reason": "resolved", "block": block })), ..Default::default() };
    admit::apply(tx, s, r, a, step, fx)?;
    audit(tx.conn(), "resolve", r, cmd.reason().as_deref())
}

/// R5, after A28 `superseded` for an uncertain or quarantined
/// attempt when `supersede` is set: the run is queued again for a new
/// attempt, with `run retried` on the record. The dispatcher places it
/// once this commits (its `wake`).
fn retry(tx: &mut Tx<'_>, s: &mut crate::hub::Signer<'_>, r: &RunRow, current: Option<AttemptRow>, cmd: &CommandBody, now: &str) -> Result<RunId> {
    let by = s.owner().to_string();
    let mut r = r.clone();
    if let Some(a) = current.filter(|a| a.phase != AttemptPhase::Ended) {
        match a.phase {
            AttemptPhase::Unknown | AttemptPhase::Quarantined if cmd.supersede => {
                writable(&r, &a, "it's superseded")?;
                let step = tr::step(&a.attempt(), &Event::Supersede, Actor::Owner).map_err(|e| anyhow!("{}: {e}", alias_of(&r, &a)))?;
                let block = block_of(tx.conn(), &a)?;
                // An Unknown attempt may still be running, so superseding
                // it holds it as `mark_lost` does: charged, its lock kept,
                // until stop or absence proof. A revoked worker's runtime is
                // fenced, which is that proof.
                let hold = a.phase == AttemptPhase::Unknown && !on_revoked(tx.conn(), &a)?;
                let fx = Effects {
                    end: Some(End::new(Outcome::Superseded, ReasonCode::SupersededByRun)),
                    by: Some(by.clone()),
                    hold,
                    release: Some(json!({ "reason": "superseded", "block": block })),
                    ..Default::default()
                };
                r = admit::apply(tx, s, &r, &a, step, fx)?.run;
            }
            AttemptPhase::Unknown | AttemptPhase::Quarantined => {
                return Err(refused_on(
                    ErrorCode::InvalidState,
                    format!("{} is {}: retry it with --supersede, which ends it as superseded first.", alias_of(&r, &a), cs::word(&a.phase)),
                    &r,
                ));
            }
            p => {
                return Err(refused_on(ErrorCode::InvalidState, format!("{} is {} now: cancel it before you retry it.", alias_of(&r, &a), cs::word(&p)), &r));
            }
        }
    }
    let rs = tr::run_step(&tr::Run { status: r.status, desired: r.desired, outcome: r.outcome }, &tr::RunEvent::Retry, Actor::Owner).map_err(|_| match r.outcome {
        Some(o) => refused_on(
            ErrorCode::AlreadyEnded,
            format!(
                "{} ended {}: only a run that failed, was lost, never started or was superseded is retried. Start a new run instead.",
                r.alias(),
                cs::word(&o).replace('_', " ")
            ),
            &r,
        ),
        None => refused_on(ErrorCode::InvalidState, format!("{} is {}: there's no ended attempt to retry.", r.alias(), cs::word(&r.status).replace('_', " ")), &r),
    })?;
    if let Some(inst) = &r.role_instance
        && let Some(other) = cs::run_holding(tx.conn(), inst)?
        && other.run_id != r.run_id
    {
        return Err(refused_on(ErrorCode::RoleBusy, format!("{inst} is {}'s now: cancel it first.", other.alias()), &r));
    }
    let c = tx.conn();
    let at = now.to_string();
    let mut next = r.clone();
    next.status = rs.to;
    next.outcome = rs.outcome;
    next.desired = Desired::Run;
    next.holds_role = true;
    next.queue = None;
    // R5 enters the queue last, as R1 does: a new place, and aging from now.
    next.queue_seq = Some(cs::next_queue_seq(c)?);
    next.queued_at = Some(at.clone());
    let next = cs::put_run_moved(c, &r, &next, &at, true)?;
    let n = cs::attempts(c, r.run_id)?.iter().map(|a| a.n).max().unwrap_or(0) + 1;
    let data = json!({ "what": "run", "v": 1, "event": "retried", "run": r.run_id.hex(), "attempt": n, "by": by });
    record_outbox::write(tx, s, RunEntry { docket: &next.docket, kind: "observed", body: None, data, blobs: Vec::new(), run: r.run_id, n: None })?;
    Ok(r.run_id)
}

/// Whether an attempt's worker is revoked: its runtime instance is fenced.
fn on_revoked(c: &rusqlite::Connection, a: &AttemptRow) -> Result<bool> {
    Ok(match a.worker_id {
        Some(w) => cs::worker(c, w)?.is_some_and(|x| x.state == "revoked"),
        None => false,
    })
}

/// A cancel goes to the dispatcher after this command's checks: the
/// dispatcher checks them again in its own commit, and keeps the command's
/// row in it. A second cancel of a run already canceled changes nothing
/// there: its row alone is kept.
#[allow(clippy::result_large_err)] // The API's own error body, answered as it is.
fn cancel(shared: &Shared, d: &dyn Dispatch, run: &str, cmd: &CommandBody) -> std::result::Result<(String, bool), ApiError> {
    let r = {
        let core = shared.lock();
        match checked(core.store.conn(), run, cmd).map_err(as_api)? {
            Checked::Replay(body) => return Ok((body, true)),
            Checked::Run(r) => *r,
        }
    };
    if r.desired == Desired::Run {
        let quarantined = match r.current_n {
            Some(n) => cs::attempt(shared.lock().store.conn(), AttemptRef { run: r.run_id, n }).map_err(as_api)?.is_some_and(|a| a.phase == AttemptPhase::Quarantined),
            None => false,
        };
        if quarantined {
            let mut e = api_error(ErrorCode::InvalidState, format!("{} is quarantined: retry it, resolve it, or mark it lost.", r.alias()));
            e.run = Some(r.run_id);
            return Err(e);
        }
    }
    // A run already canceled goes to the dispatcher too: a no-op there, in
    // every phase, but for a stuck close it issues again.
    d.cancel(
        shared,
        &Cancel { run: r.run_id, expected_revision: cmd.expected_revision, expected_attempt: cmd.expected_attempt, reason: cmd.reason(), keep_pane: cmd.keep_pane },
        &cmd.key(),
    )
}

// ---- GET /api/v1/workers ------------------------------------------------------------------

/// What a worker's view reads of its link, and the time its observation
/// ages to: the hub's `Links` and its clock, taken under the
/// lock and used off it.
fn link_facts(shared: &Shared) -> (crate::control::worker_api::Links, String) {
    let core = shared.lock();
    (core.workers.clone(), core.clock.wall())
}

/// `GET /api/v1/workers`: every worker not revoked, in full, the
/// hub's own first, then by label.
async fn workers_list(State(shared): State<Shared>) -> Response {
    let (links, now) = link_facts(&shared);
    let res = read(&shared, |c| {
        let mut st = c.prepare("SELECT worker_id FROM exec_workers WHERE state <> 'revoked' ORDER BY kind <> 'embedded', label")?;
        let ids: Vec<String> = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        let mut out = Vec::new();
        for id in ids {
            let w = WorkerId::parse(&id).map_err(|e| anyhow!("{e}"))?;
            out.extend(crate::control::views::worker_view(c, w, &links, &now)?);
        }
        Ok(out)
    });
    match res {
        Ok(ws) => Json(json!({ "workers": ws })).into_response(),
        Err(e) => error(as_api(e)),
    }
}

/// One worker, by its ID or label, in full, with its live
/// attempts as `wh run show` shows them (`live`).
async fn workers_one(State(shared): State<Shared>, Path(worker): Path<String>) -> Response {
    let (links, now) = link_facts(&shared);
    let res = read(&shared, |c| {
        let missing = || refused(ErrorCode::NotFound, format!("There's no worker {}.", worker.trim()));
        let w = crate::control::enroll::worker_named(c, &worker)?.ok_or_else(missing)?;
        let view = crate::control::views::worker_view(c, w, &links, &now)?.ok_or_else(missing)?;
        let mut live: Vec<AttemptState> = Vec::new();
        for a in &view.attempts {
            if let (Some(r), Some(at)) = (cs::run(c, a.attempt.run)?, cs::attempt(c, a.attempt)?) {
                live.push(cs::attempt_state(c, &r, &at)?);
            }
        }
        let mut v = serde_json::to_value(&view)?;
        v["live"] = serde_json::to_value(live)?;
        Ok(v)
    });
    match res {
        Ok(v) => Json(v).into_response(),
        Err(e) => {
            let e = as_api(e);
            match (e.code, super::forward::studio(&shared)) {
                // A worker this hub doesn't have is the Studio's to show,
                // as a run is, so `wh run start --on studio` on the laptop pins.
                (ErrorCode::NotFound, Some(s)) => super::forward::run_call(&s, reqwest::Method::GET, &format!("/api/v1/workers/{}", crate::enc(&worker)), None).await,
                _ => error(e),
            }
        }
    }
}

#[derive(Deserialize)]
struct WorkerBrowseQuery {
    #[serde(default)]
    path: Option<String>,
}

/// `GET /api/v1/workers/{worker}/browse?path=...`: list folders on an
/// owner-trust host worker (or local filesystem for the embedded worker).
async fn workers_browse(State(shared): State<Shared>, Path(worker): Path<String>, Query(q): Query<WorkerBrowseQuery>) -> Response {
    let checked = match crate::hosts::check_path(q.path.as_deref().unwrap_or("")) {
        Ok(p) => p.to_string(),
        Err(e) => return error(api_error(ErrorCode::Malformed, format!("{e:#}"))),
    };
    let found: std::result::Result<(WorkerId, String, String, String, String), ApiError> = read(&shared, |c| {
        let missing = || refused(ErrorCode::NotFound, format!("There's no worker {}.", worker.trim()));
        let w = crate::control::enroll::worker_named(c, &worker)?.ok_or_else(missing)?;
        let row: Option<(String, String, String, String)> = c
            .query_row("SELECT kind, label, state, grant_json FROM exec_workers WHERE worker_id = ?1", [w.hex()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .optional()?;
        let Some((kind, label, state, grant_json)) = row else { return Err(missing()) };
        Ok((w, kind, label, state, grant_json))
    })
    .map_err(as_api);
    let (wid, kind, label, state, grant_json) = match found {
        Ok(x) => x,
        Err(e) => {
            if e.code == ErrorCode::NotFound
                && let Some(s) = super::forward::studio(&shared)
            {
                let mut url = format!("/api/v1/workers/{}/browse", crate::enc(&worker));
                if !checked.is_empty() {
                    url.push_str(&format!("?path={}", crate::enc(&checked)));
                }
                return super::forward::run_call(&s, reqwest::Method::GET, &url, None).await;
            }
            return error(e);
        }
    };
    if kind == "embedded" {
        let p = checked.clone();
        let host = format!("worker:{label}");
        return match tokio::task::spawn_blocking(move || crate::hosts::list_local(&p)).await {
            Ok(Ok(listing)) => {
                let mut v = listing.json(&host);
                v["worker"] = json!(label);
                v["worker_id"] = json!(wid);
                Json(v).into_response()
            }
            Ok(Err(e)) => error(api_error(ErrorCode::NotFound, format!("{e:#}"))),
            Err(e) => error(api_error(ErrorCode::Unavailable, format!("listing folders stopped: {e}"))),
        };
    }
    if kind != "host" {
        return error(api_error(ErrorCode::Forbidden, format!("{label} is a {kind} worker and doesn't expose host folder browsing.")));
    }
    if !matches!(state.as_str(), "active" | "draining") {
        return error(api_error(ErrorCode::Unavailable, format!("{label} is {state} right now.")));
    }
    let grant: Option<crate::execution::worker::Grant> = serde_json::from_str(&grant_json).ok();
    if !grant.is_some_and(|g| g.trust == crate::execution::worker::TrustClass::Owner) {
        return error(api_error(ErrorCode::Forbidden, format!("{label} doesn't have owner trust, so its folders aren't browsable.")));
    }
    let req = crate::execution::wire::RpcRequest::BrowseFolders { path: (!checked.is_empty()).then_some(checked) };
    match super::rpc::call(&shared, wid, req, super::rpc::DEFAULT_TIMEOUT).await {
        Ok(mut v) => {
            if let Some(o) = v.as_object_mut() {
                o.insert("host".into(), json!(format!("worker:{label}")));
                o.insert("worker".into(), json!(label));
                o.insert("worker_id".into(), json!(wid));
            }
            Json(v).into_response()
        }
        Err(e) => error(e),
    }
}

// ---- the run event ------------------------------------------------------------------------

/// The event `/api/events` sends when a run changes.
pub fn run_event(run: RunId, docket: &str, revision: Revision) -> Value {
    json!({ "type": "run", "run": run.hex(), "docket": docket, "revision": revision })
}

/// How the run event's loop paces its reads.
#[derive(Clone, Copy, Debug)]
pub struct Pace {
    /// At most one read per `gap`: the hub events that come meanwhile are
    /// one read.
    pub gap: Duration,
    /// A read at least this often with no hub event, for a change that
    /// writes no record entry (Offered to Reserved).
    pub idle: Duration,
}

impl Pace {
    /// The hub's: a read at most every 250 ms, and at least every second.
    pub const HUB: Pace = Pace { gap: Duration::from_millis(250), idle: Duration::from_secs(1) };
}

/// The run event at the hub's pace.
pub async fn announce(shared: Shared) {
    announce_paced(shared, Pace::HUB, Arc::default()).await
}

/// Send a `run` event for each new revision of a run: every
/// commit that changes one moves its revision, whoever made it
/// (accept, the dispatcher, the worker's events, the tracker, a command).
///
/// It looks on each other hub event (a record entry is a `docket` event)
/// and every `pace.idle`, but reads at most once per `pace.gap`. Each read
/// is on a reader of its own, never under the hub lock, and takes only
/// the rows changed since its high-water mark, through the
/// `exec_runs_updated` index ([`Mark`]). `reads` counts them.
pub async fn announce_paced(shared: Shared, pace: Pace, reads: Arc<std::sync::atomic::AtomicUsize>) {
    use tokio::sync::broadcast::error::{RecvError, TryRecvError};
    let (mut rx, tx) = {
        let core = shared.lock();
        (core.events.subscribe(), core.events.clone())
    };
    let mut mark = match read(&shared, Mark::start) {
        Ok(m) => m,
        Err(e) => {
            say!("runs: their events start from now, as the runs can't be read: {e:#}");
            Mark::new(crate::time::now_ms())
        }
    };
    let mut last = tokio::time::Instant::now() - pace.gap;
    loop {
        tokio::select! {
            got = rx.recv() => match got {
                // Its own events, and nothing new to look at.
                Ok(v) if v["type"] == "run" => continue,
                Err(RecvError::Closed) => return,
                _ => {}
            },
            _ = tokio::time::sleep(pace.idle) => {}
        }
        tokio::time::sleep_until(last + pace.gap).await;
        // What came while it waited is this read's too.
        loop {
            match rx.try_recv() {
                Ok(_) | Err(TryRecvError::Lagged(_)) => continue,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Closed) => return,
            }
        }
        last = tokio::time::Instant::now();
        reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let now = crate::time::now_ms();
        match read(&shared, |c| mark.since(c, &now)) {
            Ok(changed) => {
                for (run, docket, rev) in changed {
                    let _ = tx.send(run_event(run, &docket, rev));
                }
            }
            Err(e) => say!("runs: reading what changed failed: {e:#}"),
        }
    }
}

/// How far back of its mark a read looks. Commits are serialized under
/// the hub lock and stamped inside it, so one a read can't see yet is
/// stamped no earlier than about that read's time, less how long the
/// commit took. Two in one millisecond share a stamp. The slack, with
/// `sent`, covers all of these, and a small clock correction.
const SLACK_MS: i64 = 10_000;

/// The run event's high-water mark. `at` is the latest `updated_at`
/// read, but never later than that read's own time. `sent` is the
/// revision sent for each run whose row is still in the read window. A read
/// takes the rows from `min(at, now) - SLACK_MS` on, by the index, and
/// sends a run's revision only when it isn't the one already sent. So no
/// revision a read sees is missed, even two commits in one millisecond,
/// and none is sent twice, even after the clock goes back.
pub struct Mark {
    at: String,
    sent: HashMap<RunId, (Revision, String)>,
}

/// What a read takes: the rows changed since a time, oldest first.
pub const RUNS_SINCE: &str = "SELECT run_id, docket, revision, updated_at FROM exec_runs WHERE updated_at >= ?1 ORDER BY updated_at, run_id";

impl Mark {
    fn new(at: String) -> Mark {
        Mark { at, sent: HashMap::new() }
    }

    /// At the latest change there is: what's already there isn't news.
    pub fn start(c: &Connection) -> Result<Mark> {
        let at: Option<String> = c.query_row("SELECT MAX(updated_at) FROM exec_runs", [], |r| r.get(0))?;
        let now = crate::time::now_ms();
        let mut m = Mark::new(at.unwrap_or_else(|| now.clone()));
        m.since(c, &now)?;
        Ok(m)
    }

    /// The revisions changed since the last read, each once: (run, docket,
    /// revision). `now` is this read's time, taken before it reads.
    pub fn since(&mut self, c: &Connection, now: &str) -> Result<Vec<(RunId, String, Revision)>> {
        let from = shift(self.at.as_str().min(now), -SLACK_MS);
        let mut st = c.prepare_cached(RUNS_SINCE)?;
        let rows = st.query_map([&from], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?)))?;
        let mut out = Vec::new();
        for row in rows {
            let (run, docket, rev, at) = row?;
            let run = RunId::parse(&run).map_err(|e| anyhow!("{e}"))?;
            let rev = rev as Revision;
            if self.sent.get(&run).map(|(r, _)| *r) != Some(rev) {
                out.push((run, docket, rev));
            }
            if at > self.at {
                self.at = at.clone();
            }
            self.sent.insert(run, (rev, at));
        }
        // Rows stamped after now (a clock that went back) are read again
        // next time, and `sent` keeps them from going out twice.
        if self.at.as_str() > now {
            self.at = now.to_string();
        }
        self.sent.retain(|_, (_, at)| *at >= from);
        Ok(out)
    }
}

/// `at` (as `time::now_ms` writes it) moved by `ms`, in the same form.
fn shift(at: &str, ms: i64) -> String {
    match crate::time::parse(at) {
        Some(t) => crate::time::from_unix_ms((t.unix_timestamp_nanos() / 1_000_000) as i64 + ms).unwrap_or_else(|| at.to_string()),
        None => at.to_string(),
    }
}

// ---- for the attention list ------------------------------------------------------------

/// The quarantined attempts. `phase <> 'ended'` lets the partial index
/// `exec_attempts_active` serve it: only live attempts are read, never
/// every attempt there ever was. It runs under the hub
/// lock, for each `/api/state`.
pub const QUARANTINED: &str = "SELECT run_id, n, updated_at FROM exec_attempts WHERE phase <> 'ended' AND phase = 'quarantined'";

/// Every quarantined attempt, with its run, oldest change first.
pub fn quarantined(c: &Connection) -> Result<Vec<(RunRow, AttemptRow)>> {
    let mut st = c.prepare_cached(QUARANTINED)?;
    let mut refs = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?, r.get::<_, String>(2)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    refs.sort_by(|a, b| a.2.cmp(&b.2));
    let mut out = Vec::new();
    for (run, n, _) in refs {
        let run = RunId::parse(&run).map_err(|e| anyhow!("{e}"))?;
        if let (Some(r), Some(a)) = (cs::run(c, run)?, cs::attempt(c, AttemptRef { run, n })?) {
            out.push((r, a));
        }
    }
    Ok(out)
}

/// The header `wh start` sends its request ID in; the legacy start
/// route reads it.
pub const REQUEST_ID_HEADER: &str = "x-wh-request-id";

#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
mod m3_tests;
