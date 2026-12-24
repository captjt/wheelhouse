//! The change feed: `GET /api/v1/snapshot`, a
//! consistent starting point in pages, and `GET /api/v1/changes`, the
//! ordered changes after a cursor, with 410 `cursor_expired` for a cursor
//! from another epoch, below the floor, or past the newest change. And the
//! `changes` hint on `/api/events`, for a client holding no long
//! poll.
//!
//! - Every page is one read transaction on a reader of its own, never under
//!   the hub lock: its checks, its rows and its objects agree.
//! - A change row orders its subject, never the object's revision.
//!   Each change carries its row's `seq` and the subject's
//!   current object, built by `control::views`, as the owner API
//!   builds it.
//! - The long poll arms its wait on `Store::changed` before it reads, and
//!   holds no reader while it waits.
//! - Compaction, which raises the floor, is `control::compact`'s.
//!
//! The server merges `routes()` into its router, and `serve` supervises
//! `hints`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use axum::extract::{Extension, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::time::Instant;

use super::accept::api_error;
use super::store as cs;
use super::views::{self, LinkSource};
use crate::execution::codes::{ApiError, ErrorCode};
use crate::execution::feed::{Change, ChangeOp, ChangesPage, Cursor, SnapshotPage, Subject};
use crate::execution::worker::WorkerState;
use crate::hub::{Core, Shared};

/// Meta `exec.changes_floor`: every change at or below it was
/// compacted away, and a cursor below it is 410. Absent: 0.
pub const META_CHANGES_FLOOR: &str = "exec.changes_floor";

/// A page's most items or rows.
pub const MAX_LIMIT: u64 = 500;

/// A snapshot page's items when the caller names no `limit`.
const SNAPSHOT_LIMIT: u64 = 200;

/// The longest a long poll waits. With no `wait_ms`, it doesn't.
pub const MAX_WAIT_MS: u64 = 25_000;

/// How long an ended run stays in a snapshot: 7 days.
const ENDED_SHOWN_MS: i64 = 7 * 24 * 3600 * 1000;

/// The snapshot's kinds, in its order.
const KINDS: [&str; 7] = ["run", "worker", "provider", "pool", "docket", "effect", "lineage"];

/// The `changes` hint comes at most this often.
const HINT_GAP: Duration = Duration::from_millis(250);

// ---- where a worker's link facts come from ---------------------------------------------

/// What a worker's object reads of its link, given the hub: its
/// capacity, its link and its runtimes as last seen.
pub type Links = Arc<dyn Fn(&Core) -> Arc<dyn LinkSource + Send + Sync> + Send + Sync>;

/// Hub-backed `LinkSource` exposing both worker/provider link state and live
/// remote bindings (`Core::live`) for the `/api/v1/snapshot` & `/api/v1/changes` feed.
struct HubLinks {
    workers: super::worker_api::Links,
    live: super::live::Bindings,
}

impl LinkSource for HubLinks {
    fn capacity(&self, w: crate::execution::ids::WorkerId) -> Option<crate::execution::wire::CapacityNow> {
        self.workers.capacity(w)
    }

    fn link(&self, w: crate::execution::ids::WorkerId) -> Option<crate::execution::views::LinkView> {
        self.workers.link(w)
    }

    fn runtimes(&self, w: crate::execution::ids::WorkerId) -> Option<Vec<views::RuntimeSeen>> {
        self.workers.runtimes(w)
    }

    fn provider_link(&self, p: crate::execution::ids::ProviderId) -> Option<crate::execution::views::LinkView> {
        self.workers.provider_link(p)
    }

    fn live_bindings(&self) -> Option<super::live::Bindings> {
        Some(self.live.clone())
    }
}

/// This build's link facts: the hub's `worker_api::Links` + `Core::live`,
/// as the owner routes read them.
fn hub_links() -> Links {
    Arc::new(|core: &Core| Arc::new(HubLinks { workers: core.workers.clone(), live: core.live.clone() }) as Arc<dyn LinkSource + Send + Sync>)
}

// ---- routes ----------------------------------------------------------------------------

/// `/api/v1/snapshot` and `/api/v1/changes`, for the server to merge.
pub fn routes() -> Router<Shared> {
    routes_with(hub_links())
}

/// The same routes with the caller's link facts (a test's).
pub fn routes_with(links: Links) -> Router<Shared> {
    Router::new().route("/api/v1/snapshot", get(snapshot)).route("/api/v1/changes", get(changes)).layer(Extension(links))
}

// ---- answers ----------------------------------------------------------------------------

/// An `ApiError` as an error: what a page refuses (410, 400).
#[derive(Debug)]
pub(crate) struct Refused(pub(crate) ApiError);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.message)
    }
}

impl std::error::Error for Refused {}

/// A failure's `ApiError`: a refusal as it is; anything else is the
/// store's, logged with its correlation, and answered 503.
fn as_api(e: anyhow::Error) -> ApiError {
    match e.downcast::<Refused>() {
        Ok(Refused(api)) => api,
        Err(e) => {
            let mut api = api_error(ErrorCode::Unavailable, "Wheelhouse couldn't read its changes just now. Try again.");
            say!("changes: the feed failed ({}): {e:#}", api.correlation);
            api.retry_after_ms = Some(1000);
            api
        }
    }
}

/// `{"error": ApiError}` with its status.
fn error(e: ApiError) -> Response {
    let status = StatusCode::from_u16(e.code.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(json!({ "error": e }))).into_response()
}

fn malformed(message: impl Into<String>) -> ApiError {
    api_error(ErrorCode::Malformed, message)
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

/// Every page rechecks its caller. The feed is the owner's alone, on the
/// owner's listeners: no Authorization header (local/Tailscale owner) or a
/// verified `whown1_` owner token passes; a run token (`whrun1_`/`whrt1_`),
/// sandbox credential, or invalid bearer is refused with 403.
#[allow(clippy::result_large_err)] // The API's own error body, answered as it is.
fn owner(shared: &Shared, h: &HeaderMap, verified: Option<&crate::control::auth::OwnerToken>) -> std::result::Result<(), ApiError> {
    if h.get(header::AUTHORIZATION).is_none() {
        return Ok(());
    }
    if verified.is_some() {
        return Ok(());
    }
    if let Some(tok) = crate::control::auth::parse_bearer(h)
        && crate::control::auth::verify(shared, tok).is_some()
    {
        return Ok(());
    }
    Err(api_error(ErrorCode::Forbidden, "The change feed is the owner's: a token can't read it."))
}

// ---- where the feed stands -------------------------------------------------------------

/// The feed's epoch, floor and newest change, as one read sees them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bounds {
    pub epoch: String,
    pub floor: u64,
    pub newest: u64,
}

/// Read in the page's own transaction. `newest` is never below the
/// floor: a feed compacted down to nothing hands out its floor as a
/// snapshot's cursor, never one below it.
pub fn bounds(c: &Connection) -> Result<Bounds> {
    let meta = |k: &str| -> Result<Option<String>> { Ok(c.query_row("SELECT v FROM meta WHERE k = ?1", [k], |r| r.get(0)).optional()?) };
    let epoch = meta(cs::META_CHANGES_EPOCH)?.ok_or_else(|| anyhow!("the store has no change feed epoch ({})", cs::META_CHANGES_EPOCH))?;
    let floor = meta(META_CHANGES_FLOOR)?.and_then(|v| v.parse().ok()).unwrap_or(0);
    let newest: i64 = c.query_row("SELECT COALESCE(MAX(seq), 0) FROM exec_changes", [], |r| r.get(0))?;
    Ok(Bounds { epoch, floor, newest: (newest.max(0) as u64).max(floor) })
}

impl Bounds {
    /// A cursor's or a page token's epoch and seq against them: 410 from
    /// another epoch (the store was restored), below the floor (compacted
    /// away), or past the newest change (a store copied from a backup that
    /// kept its epoch).
    #[allow(clippy::result_large_err)] // The API's own error body, answered as it is.
    pub fn check(&self, epoch: &str, seq: u64) -> std::result::Result<(), ApiError> {
        let gone = |m: &str| Err(api_error(ErrorCode::CursorExpired, m));
        if epoch != self.epoch {
            return gone("That cursor is from before this hub was restored. Take a fresh snapshot.");
        }
        if seq < self.floor {
            return gone("That cursor is older than the changes Wheelhouse keeps. Take a fresh snapshot.");
        }
        if seq > self.newest {
            return gone("That cursor is newer than any change here: the store was replaced. Take a fresh snapshot.");
        }
        Ok(())
    }
}

// ---- what a caller asks for ------------------------------------------------------------

/// `kinds=` and `docket=`.
#[derive(Clone, Debug, Default)]
pub struct Filter {
    /// None: every kind. A kind this build doesn't serve matches nothing.
    pub kinds: Option<BTreeSet<String>>,
    /// Only that docket's runs, hint, effects and lineages: workers and pools have none.
    pub docket: Option<String>,
}

impl Filter {
    fn kind(&self, k: &str) -> bool {
        self.kinds.as_ref().is_none_or(|ks| ks.contains(k))
    }

    /// A change row's subject and docket.
    fn matches(&self, subject: &str, docket: Option<&str>) -> bool {
        let kind = subject.split_once(':').map_or(subject, |(k, _)| k);
        self.kind(kind) && self.docket.as_deref().is_none_or(|d| docket == Some(d))
    }

    fn of(q: &HashMap<String, String>) -> Filter {
        let kinds = q.get("kinds").map(|v| v.split(',').map(str::trim).filter(|k| !k.is_empty()).map(str::to_string).collect());
        let docket = q.get("docket").map(|d| d.trim().to_ascii_uppercase()).filter(|d| !d.is_empty());
        Filter { kinds, docket }
    }
}

/// A number from the query: its default when absent, at most `max`.
#[allow(clippy::result_large_err)] // The API's own error body, answered as it is.
fn number(q: &HashMap<String, String>, key: &str, default: u64, max: u64) -> std::result::Result<u64, ApiError> {
    match q.get(key) {
        None => Ok(default),
        Some(v) => v.trim().parse::<u64>().map(|n| n.min(max)).map_err(|_| malformed(format!("{key} is a whole number, at most {max}."))),
    }
}

/// A later snapshot page's place: `p1.<epoch>.<cursor seq>.<kind>.<last id>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub epoch: String,
    pub seq: u64,
    kind: usize,
    after: String,
}

impl Token {
    fn write(&self) -> String {
        format!("p1.{}.{}.{}.{}", self.epoch, self.seq, KINDS[self.kind], self.after)
    }

    /// None when it isn't one this build writes (a 400).
    pub fn parse(s: &str) -> Option<Token> {
        let mut parts = s.strip_prefix("p1.")?.splitn(4, '.');
        let (epoch, seq, kind, after) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
        let cursor = Cursor(format!("c1.{epoch}.{seq}"));
        let (epoch, seq) = cursor.parts()?;
        let kind = KINDS.iter().position(|k| *k == kind)?;
        (!after.is_empty()).then(|| Token { epoch: epoch.to_string(), seq, kind, after: after.to_string() })
    }
}

// ---- the objects ------------------------------------------------------------------------

/// A subject's current object as a change at `seq`: an upsert
/// with its object and the object's own revision, or a removal once it's
/// gone (a revoked worker, a deleted pool) or its row says so, with the
/// row's revision. `row` is the change row's op and revision; none for a
/// snapshot item. None for a subject this build doesn't serve (a kind
/// from a newer build),
/// and for a snapshot item that's gone.
///
/// A subject whose object can't be built from what the store holds (a
/// grant that isn't JSON, a value this build can't read) never fails the
/// page: it's logged with a correlation and served as a
/// removal, or left out of a snapshot. Only the database's own failure
/// (busy, full, broken) fails the page, to be asked again.
fn change(c: &Connection, key: &str, seq: u64, row: Option<(ChangeOp, u64)>, links: &dyn LinkSource, now: &str) -> Result<Option<Change>> {
    let Some(subject) = Subject::from_key(key) else { return Ok(None) };
    if matches!(&subject, Subject::Other) {
        return Ok(None);
    }
    // A removal needs no object.
    if let Some((ChangeOp::Remove, revision)) = row {
        return Ok(Some(Change { seq, subject, op: ChangeOp::Remove, revision, object: None }));
    }
    let current = match object(c, &subject, key, links, now) {
        Ok(current) => current,
        Err(e) if the_databases(&e) => return Err(e),
        Err(e) => {
            unreadable(key, row.is_some(), &e);
            return Ok(row.map(|(_, revision)| Change { seq, subject, op: ChangeOp::Remove, revision, object: None }));
        }
    };
    Ok(match (current, row) {
        (Some((object, revision, false)), _) => Some(Change { seq, subject, op: ChangeOp::Upsert, revision, object: Some(object) }),
        // Gone since its row was written: a removal, at the object's last revision.
        (current, Some((_, revision))) => Some(Change { seq, subject, op: ChangeOp::Remove, revision: current.map_or(revision, |c| c.1), object: None }),
        (_, None) => None,
    })
}

/// A subject's object from its builder: (object, its revision, whether
/// it's gone); none for one there isn't.
fn object(c: &Connection, subject: &Subject, key: &str, links: &dyn LinkSource, now: &str) -> Result<Option<(Value, u64, bool)>> {
    let value = |v: Result<Value, serde_json::Error>| v.map_err(|e| anyhow!("{key}'s object: {e}"));
    Ok(match subject {
        Subject::Run { run } => match views::run_object(c, *run)? {
            Some(o) => {
                let mut val = value(serde_json::to_value(&o))?;
                if let Some(live) = links.live_bindings() {
                    views::enrich_run(c, &live, &mut val)?;
                }
                Some((val, o.run.revision, false))
            }
            None => None,
        },
        Subject::Worker { worker } => match views::worker_view(c, *worker, links, now)? {
            Some(v) => Some((value(serde_json::to_value(&v))?, v.revision, v.state == WorkerState::Revoked)),
            None => None,
        },
        Subject::Pool { pool } => match views::pool_view(c, pool)? {
            Some(p) => Some((value(serde_json::to_value(&p))?, p.revision, false)),
            None => None,
        },
        Subject::Docket { docket } => views::docket_hint(c, docket)?.map(|h| {
            let head = h["head"].as_u64().unwrap_or(0);
            (h, head, false)
        }),
        Subject::Effect { effect } => match views::effect_view(c, *effect)? {
            Some(e) => Some((value(serde_json::to_value(&e))?, e.revision, false)),
            None => None,
        },
        Subject::Lineage { lineage } => match views::lineage_view(c, lineage)? {
            Some(l) => Some((value(serde_json::to_value(&l))?, l.revision, false)),
            None => None,
        },
        Subject::Provider { provider } => match views::provider_view(c, *provider, links, now)? {
            Some(v) => Some((value(serde_json::to_value(&v))?, v.revision, v.state == WorkerState::Revoked)),
            None => None,
        },
        Subject::Other => None,
    })
}

/// Whether an error is the database's own (busy, locked, full, broken):
/// the page fails and is asked again. Anything else (a value that doesn't
/// parse, a row that's missing) is one subject's.
fn the_databases(e: &anyhow::Error) -> bool {
    e.chain().any(|c| matches!(c.downcast_ref::<rusqlite::Error>(), Some(rusqlite::Error::SqliteFailure(..))))
}

/// The last lines `unreadable` logged, at most this many.
const UNREADABLE_KEPT: usize = 16;

static UNREADABLE: std::sync::Mutex<std::collections::VecDeque<String>> = std::sync::Mutex::new(std::collections::VecDeque::new());

/// A subject that can't be read: logged with a correlation, and kept
/// among the last few for `wh doctor` to show.
fn unreadable(key: &str, served: bool, e: &anyhow::Error) {
    let correlation = &cs::new_id().hex()[..8];
    let what = if served { "sent as a removal" } else { "left out of a snapshot" };
    let line = format!("{key} can't be read, {what} ({correlation}): {e:#}");
    say!("changes: {line}");
    let mut kept = UNREADABLE.lock().unwrap_or_else(|e| e.into_inner());
    if kept.len() == UNREADABLE_KEPT {
        kept.pop_front();
    }
    kept.push_back(line);
}

/// The subjects the feed couldn't read lately, oldest first: for `wh
/// doctor`'s fleet checks.
#[allow(dead_code)] // `wh doctor` shows them.
pub fn unreadable_lately() -> Vec<String> {
    UNREADABLE.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect()
}

// ---- GET /api/v1/snapshot ---------------------------------------------------------------

/// One snapshot page, in one read transaction. Page one fixes the
/// cursor at the newest change first, then reads current objects: live
/// runs and runs ended in the last 7 days (with `docket=`, every run on
/// it), every worker and pool not removed, open dockets' hints; in kind
/// order, then by id. A later page reads after its token's place, current
/// state, under the same cursor. Anything that changed after the cursor
/// has a change row after it, so the first `changes` page delivers it.
pub fn snapshot_page(c: &Connection, f: &Filter, limit: u64, token: Option<&Token>, links: &dyn LinkSource, now: &str) -> Result<SnapshotPage> {
    let b = bounds(c)?;
    let seq = match token {
        None => b.newest,
        Some(t) => {
            b.check(&t.epoch, t.seq).map_err(Refused)?;
            t.seq
        }
    };
    let limit = limit.clamp(1, MAX_LIMIT) as usize;
    // One more than a page: whether there's a next page.
    let want = limit + 1;
    let mut items: Vec<(usize, String, Change)> = Vec::new();
    let from = token.map_or(0, |t| t.kind);
    for (i, kind) in KINDS.iter().enumerate().skip(from) {
        if !f.kind(kind) {
            continue;
        }
        let mut after = token.filter(|t| t.kind == i).map(|t| t.after.clone());
        while items.len() < want {
            let need = want - items.len();
            let got = ids(c, kind, f, after.as_deref(), need, now)?;
            let n = got.len();
            for id in got {
                if let Some(ch) = change(c, &format!("{kind}:{id}"), seq, None, links, now)?
                    && ch.op == ChangeOp::Upsert
                {
                    items.push((i, id.clone(), ch));
                }
                after = Some(id);
            }
            if n < need {
                break;
            }
        }
    }
    let page = (items.len() > limit).then(|| {
        let (kind, after, _) = &items[limit - 1];
        Token { epoch: b.epoch.clone(), seq, kind: *kind, after: after.clone() }.write()
    });
    items.truncate(limit);
    Ok(SnapshotPage { cursor: Cursor::at(&b.epoch, seq), items: items.into_iter().map(|(_, _, c)| c).collect(), page })
}

/// Up to `n` ids of one kind after `after`, in id order.
fn ids(c: &Connection, kind: &str, f: &Filter, after: Option<&str>, n: usize, now: &str) -> Result<Vec<String>> {
    let after = after.unwrap_or("");
    let n = n as i64;
    let rows = |sql: &str, p: &[&dyn rusqlite::ToSql]| -> Result<Vec<String>> {
        let mut st = c.prepare(sql)?;
        let out = st.query_map(p, |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<_>>()?;
        Ok(out)
    };
    match (kind, &f.docket) {
        ("run", Some(d)) => rows("SELECT run_id FROM exec_runs WHERE docket = ?1 AND run_id > ?2 ORDER BY run_id LIMIT ?3", params![d, after, n]),
        ("run", None) => {
            let since = crate::time::parse(now).map(|t| (t.unix_timestamp_nanos() / 1_000_000) as i64 - ENDED_SHOWN_MS).and_then(crate::time::from_unix_ms).unwrap_or_default();
            rows("SELECT run_id FROM exec_runs WHERE (status <> 'ended' OR updated_at >= ?1) AND run_id > ?2 ORDER BY run_id LIMIT ?3", params![since, after, n])
        }
        // Workers and pools have no docket: `docket=` leaves them out, as
        // their change rows are.
        ("worker", None) => rows("SELECT worker_id FROM exec_workers WHERE state <> 'revoked' AND worker_id > ?1 ORDER BY worker_id LIMIT ?2", params![after, n]),
        ("provider", None) => rows("SELECT provider_id FROM exec_providers WHERE state <> 'revoked' AND provider_id > ?1 ORDER BY provider_id LIMIT ?2", params![after, n]),
        ("pool", None) => {
            let mut all = rows("SELECT name FROM exec_pools WHERE name > ?1 ORDER BY name", params![after])?;
            for p in views::provider_pools(c)? {
                if p.name.as_str() > after {
                    all.push(p.name);
                }
            }
            all.sort();
            all.dedup();
            all.truncate(n.max(0) as usize);
            Ok(all)
        }
        ("docket", Some(d)) => rows("SELECT id FROM dockets WHERE id = ?1 AND id > ?2", params![d, after]),
        ("docket", None) => rows(
            "SELECT id FROM dockets WHERE CASE WHEN json_valid(state) THEN COALESCE(json_extract(state, '$.status'), '') ELSE '' END NOT IN ('done', 'dropped')
             AND id > ?1 ORDER BY id LIMIT ?2",
            params![after, n],
        ),
        ("effect", Some(d)) => rows("SELECT effect_id FROM exec_effects WHERE docket = ?1 AND effect_id > ?2 ORDER BY effect_id LIMIT ?3", params![d, after, n]),
        ("effect", None) => {
            let since = crate::time::parse(now).map(|t| (t.unix_timestamp_nanos() / 1_000_000) as i64 - ENDED_SHOWN_MS).and_then(crate::time::from_unix_ms).unwrap_or_default();
            rows(
                "SELECT effect_id FROM exec_effects WHERE (state NOT IN ('confirmed', 'denied', 'invalidated', 'failed') OR COALESCE(settled_at, updated_at) >= ?1) AND effect_id > ?2 ORDER BY effect_id LIMIT ?3",
                params![since, after, n],
            )
        }
        ("lineage", Some(d)) => rows("SELECT lineage FROM exec_lineages WHERE docket = ?1 AND state <> 'ended' AND lineage > ?2 ORDER BY lineage LIMIT ?3", params![d, after, n]),
        ("lineage", None) => rows("SELECT lineage FROM exec_lineages WHERE state <> 'ended' AND lineage > ?1 ORDER BY lineage LIMIT ?2", params![after, n]),
        _ => Ok(Vec::new()),
    }
}

async fn snapshot(
    State(shared): State<Shared>,
    Extension(links): Extension<Links>,
    verified: Option<Extension<crate::control::auth::OwnerToken>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(e) = owner(&shared, &headers, verified.as_ref().map(|e| &e.0)) {
        return error(e);
    }
    let f = Filter::of(&q);
    let limit = match number(&q, "limit", SNAPSHOT_LIMIT, MAX_LIMIT) {
        Ok(n) => n,
        Err(e) => return error(e),
    };
    let token = match q.get("page") {
        None => None,
        Some(p) => match Token::parse(p) {
            Some(t) => Some(t),
            None => return error(malformed("That page token isn't one Wheelhouse wrote. Take a fresh snapshot.")),
        },
    };
    let (links, clock) = {
        let core = shared.lock();
        (links(&core), core.clock.clone())
    };
    match read(&shared, |c| snapshot_page(c, &f, limit, token.as_ref(), &*links, &clock.wall())) {
        Ok(page) => Json(page).into_response(),
        Err(e) => error(as_api(e)),
    }
}

// ---- GET /api/v1/changes ----------------------------------------------------------------

/// One read of the changes after `from`, in one read
/// transaction: the cursor checked, up to `limit` rows scanned in order,
/// those matching the filter kept, each subject once at its last row's
/// place with its current object. `next` is the highest seq scanned,
/// matched or not, so a filtered poll never scans the tail again; `more`
/// says a row past it exists.
pub fn changes_page(c: &Connection, epoch: &str, from: u64, f: &Filter, limit: u64, links: &dyn LinkSource, now: &str) -> Result<ChangesPage> {
    let b = bounds(c)?;
    b.check(epoch, from).map_err(Refused)?;
    let limit = limit.clamp(1, MAX_LIMIT);
    type Row = (i64, String, i64, String, Option<String>);
    let mut st = c.prepare("SELECT seq, subject, revision, op, docket FROM exec_changes WHERE seq > ?1 ORDER BY seq LIMIT ?2")?;
    let rows: Vec<Row> = st.query_map(params![from as i64, limit as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<rusqlite::Result<_>>()?;
    let high = rows.last().map_or(from, |r| r.0 as u64);
    let more = rows.len() as u64 == limit && c.query_row("SELECT EXISTS (SELECT 1 FROM exec_changes WHERE seq > ?1)", [high as i64], |r| r.get::<_, bool>(0))?;
    // Collapse: each subject once, at its last row's place.
    let mut last: BTreeMap<&str, usize> = BTreeMap::new();
    for (i, r) in rows.iter().enumerate() {
        if f.matches(&r.1, r.4.as_deref()) {
            last.insert(&r.1, i);
        }
    }
    let mut keep: Vec<usize> = last.into_values().collect();
    keep.sort_unstable();
    let mut changes = Vec::with_capacity(keep.len());
    for i in keep {
        let (seq, subject, revision, op, _) = &rows[i];
        let op = if op == "remove" { ChangeOp::Remove } else { ChangeOp::Upsert };
        changes.extend(change(c, subject, *seq as u64, Some((op, (*revision).max(0) as u64)), links, now)?);
    }
    Ok(ChangesPage { changes, next: Cursor::at(&b.epoch, high), more })
}

/// The long poll: a read with nothing for the caller arms its
/// wait on `changed` first, then reads (each read takes a reader and lets
/// it go), then waits, holding nothing, until a change or `deadline`. A
/// notice sent before the wait was armed would never reach it
/// (`notify_waiters`), so it's armed before every read. Each read starts
/// at the highest seq the last one scanned. At the deadline: the last
/// page, empty, its `next` where the scan got to.
pub async fn follow(changed: &Notify, deadline: Instant, from: u64, mut read: impl FnMut(u64) -> Result<ChangesPage>) -> Result<ChangesPage> {
    let mut from = from;
    loop {
        let armed = changed.notified();
        let mut armed = std::pin::pin!(armed);
        armed.as_mut().enable();
        let page = read(from)?;
        if !page.changes.is_empty() || page.more || Instant::now() >= deadline {
            return Ok(page);
        }
        from = page.next.parts().map_or(from, |(_, seq)| seq);
        if tokio::time::timeout_at(deadline, armed).await.is_err() {
            return Ok(page);
        }
    }
}

async fn changes(
    State(shared): State<Shared>,
    Extension(links): Extension<Links>,
    verified: Option<Extension<crate::control::auth::OwnerToken>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(e) = owner(&shared, &headers, verified.as_ref().map(|e| &e.0)) {
        return error(e);
    }
    let Some(cursor) = q.get("cursor").map(|c| Cursor(c.trim().to_string())) else {
        return error(malformed("Changes start from a cursor: take a snapshot first (GET /api/v1/snapshot)."));
    };
    let Some((epoch, from)) = cursor.parts() else {
        return error(malformed("That cursor isn't one Wheelhouse wrote. Take a fresh snapshot."));
    };
    let f = Filter::of(&q);
    let (limit, wait) = match (number(&q, "limit", MAX_LIMIT, MAX_LIMIT), number(&q, "wait_ms", 0, MAX_WAIT_MS)) {
        (Ok(l), Ok(w)) => (l, w),
        (Err(e), _) | (_, Err(e)) => return error(e),
    };
    let (changed, links, clock) = {
        let core = shared.lock();
        (core.store.changed(), links(&core), core.clock.clone())
    };
    let deadline = Instant::now() + Duration::from_millis(wait);
    let page = follow(&changed, deadline, from, |from| read(&shared, |c| changes_page(c, epoch, from, &f, limit, &*links, &clock.wall()))).await;
    match page {
        Ok(page) => Json(page).into_response(),
        Err(e) => error(as_api(e)),
    }
}

// ---- the hint on /api/events -------------------------------------------------------------

/// `/api/events`' `{"type": "changes", "seq": N}`: after each
/// commit that wrote a change row, at most one per 250 ms, so a client
/// holding no long poll knows to ask. Supervised in `serve`.
pub async fn hints(shared: Shared) {
    hints_every(shared, HINT_GAP).await
}

/// The hint, at most once per `gap`.
pub async fn hints_every(shared: Shared, gap: Duration) {
    let (changed, events) = {
        let core = shared.lock();
        (core.store.changed(), core.events.clone())
    };
    let newest = |shared: &Shared| read(shared, |c| Ok(c.query_row("SELECT COALESCE(MAX(seq), 0) FROM exec_changes", [], |r| r.get::<_, i64>(0))?.max(0) as u64));
    let mut told = newest(&shared).unwrap_or(0);
    loop {
        let armed = changed.notified();
        let mut armed = std::pin::pin!(armed);
        armed.as_mut().enable();
        match newest(&shared) {
            Ok(seq) if seq > told => {
                let _ = events.send(hint(seq));
                told = seq;
                // What commits meanwhile is the next hint's.
                tokio::time::sleep(gap).await;
                continue;
            }
            Ok(seq) => told = seq,
            Err(e) => say!("changes: reading the newest change failed: {e:#}"),
        }
        armed.await;
    }
}

/// The hint's body.
pub fn hint(seq: u64) -> Value {
    json!({ "type": "changes", "seq": seq })
}

#[cfg(test)]
mod tests;
