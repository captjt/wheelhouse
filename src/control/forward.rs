//! A start or a run command made on a Mac whose worker also serves the
//! Studio: which control plane it's for,
//! and the relay to the Studio's owner API for what's the Studio's.
//!
//! - **The Studio** is `execution.control`, while this hub's worker holds a
//!   live pin for that endpoint (`wh worker enroll` sets both). Without
//!   one, everything stays here, as in a fleet of one.
//! - **A start** goes to this hub's own control plane when its target is a
//!   docket this hub writes (`Core::unwritable` says none), or one of its
//!   own names it doesn't have (refused here as missing). Anything else
//!   (a new docket, an `S-` docket, a docket whose pen is away) goes to
//!   the Studio's `POST /api/v1/runs` as the owner, with the same request
//!   ID, and its answer comes back as it was given. A run this Mac starts
//!   for the Studio runs on this Mac's worker: the Studio pins it there,
//!   unless the request named a placement. A basic host, Herdr and a
//!   shared docket stay on the legacy paths here.
//! - **A run** is looked up here first; any other ID is the Studio's
//!   (`wh run show`, `wh run cancel` and the rest).
//!
//! The relay holds no lock across the network, and reads the worker's
//! pins with no hub lock held.

use std::time::Duration;

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::accept::api_error;
use crate::execution::codes::{ApiError, ErrorCode};
use crate::execution::ids::{ControlId, RequestId, WorkerId};
use crate::execution::spec::{RawPlacement, RawTarget, RawWorkspace, RunRequest};
use crate::hub::{Core, Shared};

/// The Studio, as this Mac reaches it.
#[derive(Clone, Debug, PartialEq)]
pub struct Studio {
    /// `execution.control`, without a trailing slash.
    pub url: String,
    /// Its name, as the laptop's clients label its runs (`studio`).
    pub name: String,
    pub control: ControlId,
    /// The worker ID the Studio knows this Mac's worker by.
    pub worker: WorkerId,
}

/// The Studio this hub forwards to, if any: `execution.control` set, and
/// this hub's worker pinned to that endpoint and not stopped there.
pub fn studio(shared: &Shared) -> Option<Studio> {
    let url = crate::settings::registry::control_from(&crate::settings::load().ok()?)?;
    let w = shared.lock().runs.worker.clone()?;
    let pin = w.pins().ok()?.into_iter().find(|p| p.stopped.is_none() && crate::settings::registry::control_url(&p.endpoint).as_deref() == Some(url.as_str()))?;
    Some(Studio { name: pin.name(), url, control: pin.control, worker: pin.worker })
}

/// Set (or, with None, clear) `execution.control` (`wh worker enroll` and
/// `wh worker leave`).
pub fn set_control(shared: &Shared, url: Option<&str>) -> anyhow::Result<()> {
    let v = url.and_then(crate::settings::registry::control_url).map_or(Value::Null, Value::String);
    crate::settings::apply_change(shared, &json!({ "execution": { "control": v } })).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(())
}

/// Whether a start for `target` is the Studio's: anything but a
/// docket this hub writes, or one of its own names it doesn't have. A
/// basic host's start, a shared docket's and a Herdr one's stay here.
pub fn goes_there(core: &Core, target: &RawTarget, placement: Option<&RawPlacement>) -> bool {
    if matches!(placement, Some(RawPlacement::Basic { .. })) {
        return false;
    }
    match target {
        RawTarget::NewDocket => true,
        RawTarget::Docket { docket } => {
            let d = docket.trim().to_ascii_uppercase();
            if d.is_empty() || core.team.as_ref().is_some_and(|t| t.shares(&d) || t.aliases.contains_key(&d)) {
                return false;
            }
            if core.unwritable(&d).is_none() {
                return false;
            }
            // One of this hub's own names it doesn't have: refused here.
            let known = core.store.state(&d).ok().flatten().is_some();
            !(core.fleet.owns(&d) && !known)
        }
    }
}

/// The request as the Studio takes it from this Mac: on this Mac's worker
/// there unless it named a placement (a pin, `auto`, a pool), its folder
/// this Mac's, expanded and canonicalized here.
pub fn for_studio(mut req: RunRequest, s: &Studio) -> RunRequest {
    let here = match req.spec.placement.take() {
        None => {
            req.spec.placement = Some(RawPlacement::Pin { worker: s.worker, requires: Vec::new() });
            true
        }
        Some(RawPlacement::ThisDevice { requires }) => {
            req.spec.placement = Some(RawPlacement::Pin { worker: s.worker, requires });
            true
        }
        Some(p) => {
            let here = matches!(&p, RawPlacement::Pin { worker, .. } if *worker == s.worker);
            req.spec.placement = Some(p);
            here
        }
    };
    if let RawWorkspace::Folder { path } = &req.spec.workspace {
        let home = crate::paths::home().to_string_lossy().into_owned();
        let p = path.trim();
        let expanded = match p {
            "" | "~" => home,
            p if p.starts_with("~/") => format!("{}{}", home.trim_end_matches('/'), &p[1..]),
            p => p.to_string(),
        };
        let path = if here { std::fs::canonicalize(&expanded).map(|p| p.to_string_lossy().into_owned()).unwrap_or(expanded) } else { expanded };
        req.spec.workspace = RawWorkspace::Folder { path };
    }
    req
}

// ---- where a request goes -------------------------------------------------------------------

/// Where a start or a run request goes.
pub enum Route {
    /// This hub's own control plane.
    Here,
    /// The Studio's.
    There(Studio),
    /// Neither: its request ID went to a control plane this hub doesn't
    /// reach now. Never started here a second time.
    Refuse(ApiError),
}

/// Where a request goes: this hub's own when it took that request ID
/// already; the Studio's when it went there before (sent again, the Studio
/// answers it again), or when it's the Studio's now (`goes_there`; only when
/// `there_ok`, so a basic host's or a Herdr start stays here); else here.
pub fn route(shared: &Shared, request: Option<RequestId>, there_ok: bool, target: &RawTarget, placement: Option<&RawPlacement>) -> Route {
    let studio = studio(shared);
    let w = shared.lock().runs.worker.clone();
    if let Some(r) = request {
        if super::dispatch::replay_of(&shared.lock(), &super::dispatch::Submitter::Owner, r).ok().flatten().is_some() {
            return Route::Here;
        }
        if let Some(c) = w.as_ref().and_then(|w| forwarded(w, r)) {
            return match studio {
                Some(s) if s.control == c => Route::There(s),
                _ => Route::Refuse(api_error(
                    ErrorCode::OutcomeUnknown,
                    format!(
                        "Request {} went to control plane {} before, and this Mac doesn't reach it now: its run is there, if it was taken. It isn't started here a second time.",
                        r.short(),
                        c.short()
                    ),
                )),
            };
        }
    }
    match studio {
        Some(s) if there_ok && goes_there(&shared.lock(), target, placement) => Route::There(s),
        _ => Route::Here,
    }
}

/// The `wj_meta` prefix of the request IDs sent to another control plane.
const FORWARDED: &str = "forwarded.";
/// How long a request ID sent elsewhere is remembered here.
const FORWARDED_FOR: u64 = 7 * 24 * 3600;

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Note that `request` went to `control`, before it's sent: the same ID
/// again is never a run here. Older notes are let go.
fn note_forwarded(shared: &Shared, request: RequestId, control: ControlId) {
    let Some(w) = shared.lock().runs.worker.clone() else { return };
    let now = unix_now();
    let res = w.journal(|j| {
        for (k, v) in j.metas(FORWARDED)? {
            let at = v.split_once(' ').and_then(|(_, t)| t.parse::<u64>().ok()).unwrap_or(0);
            if now.saturating_sub(at) > FORWARDED_FOR {
                j.forget_meta(&k)?;
            }
        }
        j.set_meta(&format!("{FORWARDED}{}", request.hex()), &format!("{} {now}", control.hex()))
    });
    if let Err(e) = res {
        say!("runs: request {} went to another control plane, and that couldn't be noted here: {e:#}", request.short());
    }
}

/// The control plane `request` was sent to, if it was.
fn forwarded(w: &crate::worker::Worker, request: RequestId) -> Option<ControlId> {
    let v = w.journal(|j| j.meta(&format!("{FORWARDED}{}", request.hex()))).ok().flatten()?;
    ControlId::parse(v.split(' ').next()?).ok()
}

// ---- the relay ----------------------------------------------------------------------------

fn client() -> anyhow::Result<reqwest::Client> {
    Ok(reqwest::Client::builder().timeout(Duration::from_secs(40)).connect_timeout(Duration::from_secs(5)).build()?)
}

/// One call to the Studio's owner API, as the owner: over the tailnet, its
/// `tailscale serve` names the owner's login; on loopback, a stand-in's.
/// `within`, when given, bounds this call (a poll's time left).
async fn call(s: &Studio, method: reqwest::Method, path: &str, body: Option<Vec<u8>>, within: Option<Duration>) -> Result<reqwest::Response, reqwest::Error> {
    let mut rb = client().expect("an HTTP client").request(method, format!("{}{path}", s.url)).header("x-wheelhouse", "1");
    if let Some(b) = body {
        rb = rb.header(header::CONTENT_TYPE, "application/json").body(b);
    }
    if let Some(t) = within {
        rb = rb.timeout(t.max(Duration::from_millis(50)));
    }
    rb.send().await
}

fn error(status: StatusCode, e: ApiError) -> Response {
    (status, axum::Json(json!({ "error": e }))).into_response()
}

/// The Studio can't be reached: nothing reached it, so nothing happened there.
fn unreached(s: &Studio, why: &str) -> ApiError {
    let mut a = api_error(ErrorCode::Unavailable, format!("{} ({}) isn't reached now: nothing was sent, and its work waits until it's back ({why}).", s.name, s.url));
    a.retry_after_ms = Some(5_000);
    a
}

/// The request went out and its answer didn't come back: it may have been
/// taken. The same request ID again gets its first answer.
fn unknown(s: &Studio, request: RequestId, e: &reqwest::Error) -> ApiError {
    api_error(
        ErrorCode::OutcomeUnknown,
        format!("{}'s answer didn't come back ({e}): the run may have started there. Send the same request again (request {}) to see", s.name, request.short()),
    )
}

/// A 502 with no Wheelhouse answer in it: what `tailscale serve` says when
/// the Studio's hub isn't there. Nothing reached Wheelhouse.
fn gateway_only(status: u16, body: &[u8]) -> bool {
    status == 502 && serde_json::from_slice::<Value>(body).ok().is_none_or(|v| v["error"]["code"].as_str().is_none() && v["code"].as_str().is_none())
}

/// The Studio's answer, as it gave it: its status, body, content type,
/// `Location` and `x-wh-replayed`, and the control plane it came from. A
/// gateway's bare 502 is the Studio not reached, nothing sent.
async fn relay(s: &Studio, res: reqwest::Response) -> Response {
    let status = StatusCode::from_u16(res.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut keep = Vec::new();
    for h in [
        header::CONTENT_TYPE.as_str(),
        header::CONTENT_DISPOSITION.as_str(),
        header::X_CONTENT_TYPE_OPTIONS.as_str(),
        header::CONTENT_SECURITY_POLICY.as_str(),
        header::CACHE_CONTROL.as_str(),
        header::LOCATION.as_str(),
        "x-wh-replayed",
    ] {
        if let Some(v) = res.headers().get(h).and_then(|v| HeaderValue::from_bytes(v.as_bytes()).ok()) {
            keep.push((h, v));
        }
    }
    let body = match res.bytes().await {
        Ok(b) => b,
        Err(e) => return error(StatusCode::BAD_GATEWAY, api_error(ErrorCode::Unavailable, format!("{}'s answer was cut short: {e}", s.name))),
    };
    if gateway_only(status.as_u16(), &body) {
        return error(StatusCode::SERVICE_UNAVAILABLE, unreached(s, "its gateway answered 502"));
    }
    let mut out = (status, body).into_response();
    for (h, v) in keep {
        out.headers_mut().insert(h, v);
    }
    if let Ok(v) = HeaderValue::from_str(&s.name) {
        out.headers_mut().insert("x-wh-control", v);
    }
    out
}

/// `POST /api/v1/runs` for the Studio: the request with its request ID,
/// placed on this Mac's worker there (`for_studio`), and the 202 or the
/// refusal back as the Studio gave it. The request ID is noted here first.
pub async fn submit(shared: &Shared, s: &Studio, req: RunRequest) -> Response {
    let request = req.request_id;
    let req = for_studio(req, s);
    let body = match serde_json::to_vec(&req) {
        Ok(b) => b,
        Err(e) => return error(StatusCode::BAD_REQUEST, api_error(ErrorCode::Malformed, format!("{e}"))),
    };
    note_forwarded(shared, request, s.control);
    say!("runs: request {} is {}'s: sent there", request.short(), s.name);
    match call(s, reqwest::Method::POST, "/api/v1/runs", Some(body), None).await {
        Ok(res) => relay(s, res).await,
        Err(e) if e.is_connect() => error(StatusCode::SERVICE_UNAVAILABLE, unreached(s, &e.to_string())),
        Err(e) => error(StatusCode::BAD_GATEWAY, unknown(s, request, &e)),
    }
}

/// A GET or a command for a run that isn't this hub's: the Studio's answer.
pub async fn run_call(s: &Studio, method: reqwest::Method, path: &str, body: Option<Vec<u8>>) -> Response {
    let write = method != reqwest::Method::GET;
    match call(s, method, path, body, None).await {
        Ok(res) => relay(s, res).await,
        Err(e) if e.is_connect() || !write => error(StatusCode::SERVICE_UNAVAILABLE, unreached(s, &e.to_string())),
        Err(e) => error(
            StatusCode::BAD_GATEWAY,
            api_error(ErrorCode::OutcomeUnknown, format!("{}'s answer didn't come back ({e}): the command may have been taken there. Look before asking again", s.name)),
        ),
    }
}

/// Whether the Studio has a run by this name too (an alias both hubs gave:
/// a docket whose pen moved between them): its ID. None when it hasn't,
/// or can't be asked now.
pub async fn also_there(s: &Studio, name: &str) -> Option<String> {
    let res = call(s, reqwest::Method::GET, &format!("/api/v1/runs/{}", crate::enc(name)), None, Some(Duration::from_secs(5))).await.ok()?;
    if !res.status().is_success() {
        return None;
    }
    let v: Value = res.json().await.ok()?;
    v["run"].as_str().map(str::to_string)
}

/// The refusal for an alias both hubs gave.
pub fn two_runs(s: &Studio, name: &str, here: &str, there: &str) -> ApiError {
    api_error(
        ErrorCode::Malformed,
        format!("{name} names two runs: this Mac's (run {}) and {}'s (run {}). Name the one you mean by its ID.", &here[..here.len().min(8)], s.name, &there[..there.len().min(8)]),
    )
}

/// A new docket (`wh new`, the apps' New docket, from a title or a Linear
/// issue) for the Studio, when `execution.control` is set: made there, so
/// it's an `S-` docket, as a start's is. Its answer
/// comes back with `control`, the Studio's name. Not reached: refused, saying
/// so: there's no detached mode.
pub async fn new_docket(s: &Studio, path: &str, body: &Value) -> (StatusCode, Value) {
    let bytes = serde_json::to_vec(body).unwrap_or_default();
    say!("dockets: a new docket is {}'s: made there", s.name);
    let unreachable = |why: String| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "error": format!("{} ({}) isn't reached now, and new dockets are made there: nothing was made. Try again once it's back ({why})", s.name, s.url), "code": "unavailable" }),
        )
    };
    let res = match call(s, reqwest::Method::POST, path, Some(bytes), None).await {
        Ok(r) => r,
        Err(e) if e.is_connect() => return unreachable(e.to_string()),
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                json!({ "error": format!("{}'s answer didn't come back ({e}): the docket may have been made there. Look there before making another", s.name), "code": "outcome_unknown" }),
            );
        }
    };
    let status = StatusCode::from_u16(res.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let raw = res.bytes().await.unwrap_or_default();
    if gateway_only(status.as_u16(), &raw) {
        return unreachable("its gateway answered 502".into());
    }
    let mut v: Value = serde_json::from_slice(&raw).unwrap_or_else(|_| json!({ "error": String::from_utf8_lossy(&raw) }));
    if status.is_success() && v.is_object() {
        v["control"] = json!(s.name);
    }
    (status, v)
}

/// A docket-scoped write for a docket this hub doesn't have, when it's the
/// Studio's (a note on the docket the Studio just made for this Mac):
/// sent there as the owner.
pub async fn docket_write(s: &Studio, path: &str, body: &Value) -> (StatusCode, Value) {
    let bytes = serde_json::to_vec(body).unwrap_or_default();
    match call(s, reqwest::Method::POST, path, Some(bytes), None).await {
        Ok(res) => {
            let status = StatusCode::from_u16(res.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let raw = res.bytes().await.unwrap_or_default();
            if gateway_only(status.as_u16(), &raw) {
                return (StatusCode::SERVICE_UNAVAILABLE, json!({ "error": format!("{} isn't reached now: nothing was sent", s.name), "code": "unavailable" }));
            }
            let mut v: Value = serde_json::from_slice(&raw).unwrap_or_else(|_| json!({ "error": String::from_utf8_lossy(&raw) }));
            if status.is_success() && v.is_object() {
                v["control"] = json!(s.name);
            }
            (status, v)
        }
        Err(e) => (StatusCode::SERVICE_UNAVAILABLE, json!({ "error": format!("{} isn't reached now ({e})", s.name), "code": "unavailable" })),
    }
}

/// `wh start` (and the apps' Add an agent) for the Studio: the legacy body
/// as a run request with the caller's request ID, sent there, then the
/// run followed there until its agent runs, and answered as the legacy
/// route answers: `{docket, block, pane, others, run, attempt,
/// request_id}`, plus `control`, the Studio's name. 400 with its code if
/// the Studio refuses it or it ends unstarted; 400 `unavailable` if it
/// isn't reached (nothing sent); 502 `outcome_unknown` if it isn't running
/// within `wait`, or the answer didn't come back. Each poll gets the time
/// left, never more.
pub async fn start(shared: &Shared, s: &Studio, b: &super::normalize::Legacy, request: RequestId, wait: Duration) -> Result<Value, crate::start::Answer> {
    use crate::start::Answer;
    let deadline = tokio::time::Instant::now() + wait;
    let left = || deadline.saturating_duration_since(tokio::time::Instant::now());
    let raw = super::normalize::raw_of_legacy(b);
    let req = for_studio(RunRequest { v: 1, request_id: request, spec: raw, requires: Default::default(), supersede: None }, s);
    let ids = |mut v: Value, docket: Option<&str>, run: Option<&str>| {
        if let Some(d) = docket {
            v["docket"] = json!(d);
        }
        if let Some(r) = run {
            v["run"] = json!(r);
        }
        v["request_id"] = json!(request.hex());
        v["control"] = json!(s.name);
        v
    };
    let unknown_answer =
        |error: String, docket: Option<&str>, run: Option<&str>| Answer { status: 502, body: ids(json!({ "error": error, "code": "outcome_unknown" }), docket, run) };
    let unreached_answer = |why: String| Answer { status: 400, body: ids(json!({ "error": unreached(s, &why).message.trim_end_matches('.'), "code": "unavailable" }), None, None) };
    let body = serde_json::to_vec(&req).map_err(|e| Answer { status: 400, body: json!({ "error": format!("{e}"), "code": "malformed" }) })?;
    note_forwarded(shared, request, s.control);
    say!("runs: wh start's request {} is {}'s: sent there", request.short(), s.name);
    let res = match call(s, reqwest::Method::POST, "/api/v1/runs", Some(body), Some(left())).await {
        Ok(r) => r,
        Err(e) if e.is_connect() => return Err(unreached_answer(e.to_string())),
        Err(e) => return Err(unknown_answer(unknown(s, request, &e).message, None, None)),
    };
    let status = res.status().as_u16();
    let raw = res.bytes().await.unwrap_or_default();
    if gateway_only(status, &raw) {
        return Err(unreached_answer("its gateway answered 502".into()));
    }
    let v: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    if !(200..300).contains(&status) {
        let e = &v["error"];
        let code = e["code"].as_str().unwrap_or("unavailable");
        let msg = e["message"].as_str().unwrap_or("the Studio refused the start").trim_end_matches('.').to_string();
        let mut body = ids(json!({ "error": format!("{}: {msg}", s.name), "code": code }), e["docket"].as_str(), e["run"].as_str());
        // The Studio's admission: its 429 and wait pass on,
        // so `wh start` sends the same request again after it.
        if let Some(ms) = e["retry_after_ms"].as_u64().filter(|_| status == 429) {
            body["retry_after_ms"] = json!(ms);
        }
        return Err(Answer { status: if matches!(status, 429 | 502) { status } else { 400 }, body });
    }
    let run = v["run"]["run"].as_str().unwrap_or_default().to_string();
    let docket = v["run"]["docket"].as_str().unwrap_or_default().to_string();
    let alias = v["run"]["alias"].as_str().unwrap_or(&run).to_string();
    let path = format!("/api/v1/runs/{run}");
    let mut last = v["run"].clone();
    loop {
        let st = last["status"].as_str().unwrap_or_default();
        let current = last["current"].as_u64();
        let attempt = last["attempts"].as_array().and_then(|a| a.iter().find(|x| x["attempt"]["n"].as_u64() == current).cloned());
        match st {
            "running" | "waiting" | "suspended" | "finishing" => {
                let binding = attempt.as_ref().map(|a| a["binding"].clone()).unwrap_or(Value::Null);
                let label = binding["label"].as_str().unwrap_or(&docket);
                return Ok(ids(
                    json!({ "block": binding["block"], "pane": format!("{}/{label}", crate::start::SESSION), "others": 0, "attempt": current }),
                    Some(&docket),
                    Some(&run),
                ));
            }
            "ended" => {
                let why = attempt.as_ref().and_then(|a| a["end"]["reason"].as_str().or(a["reason"].as_str()).map(str::to_string)).unwrap_or_else(|| "not_started".into());
                let outcome = last["outcome"].as_str().unwrap_or("not_started");
                return Err(Answer {
                    status: 400,
                    body: ids(json!({ "error": format!("its agent didn't start on {} ({})", s.name, why.replace('_', " ")), "code": outcome }), Some(&docket), Some(&run)),
                });
            }
            "uncertain" => {
                return Err(unknown_answer(
                    format!("{docket} stays open on {}: its agent may have started. Look before starting another: wh run show {alias}", s.name),
                    Some(&docket),
                    Some(&run),
                ));
            }
            _ => {}
        }
        if left().is_zero() {
            return Err(unknown_answer(
                format!("{docket}'s agent wasn't running on {} in {} s ({st}): it may still start. Look before starting another: wh run show {alias}", s.name, wait.as_secs()),
                Some(&docket),
                Some(&run),
            ));
        }
        tokio::time::sleep(Duration::from_millis(250).min(left())).await;
        if let Ok(r) = call(s, reqwest::Method::GET, &path, None, Some(left())).await
            && r.status().is_success()
            && let Ok(now) = r.json::<Value>().await
        {
            last = now;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::journal::random_id;

    fn studio() -> Studio {
        Studio { url: "https://studio.example.ts.net:7500".into(), name: "studio".into(), control: ControlId(random_id()), worker: WorkerId(random_id()) }
    }

    fn req(placement: Value, path: &str) -> RunRequest {
        serde_json::from_value(json!({ "v": 1, "request_id": "0123456789abcdef0123456789abcdef", "spec": {
            "v": 1, "target": { "kind": "new_docket" }, "role": { "kind": "agent" }, "agent": { "app": "claude-code" },
            "workspace": { "kind": "folder", "path": path }, "placement": placement,
        } }))
        .unwrap()
    }

    /// A start this Mac sends the Studio runs on this Mac's worker
    /// there, unless it named a placement; its folder is this Mac's, made
    /// absolute here; its request ID is the caller's.
    #[test]
    fn the_studio_places_this_macs_start_on_this_macs_worker() {
        let s = studio();
        let home = crate::paths::home().to_string_lossy().into_owned();
        let r = for_studio(req(json!({ "mode": "this_device" }), "~/w"), &s);
        assert!(matches!(r.spec.placement, Some(RawPlacement::Pin { worker, .. }) if worker == s.worker));
        assert!(matches!(&r.spec.workspace, RawWorkspace::Folder { path } if *path == format!("{home}/w")), "{:?}", r.spec.workspace);
        assert_eq!(r.request_id.hex(), "0123456789abcdef0123456789abcdef");
        let mut none = req(json!(null), "/tmp");
        none.spec.placement = None;
        let r = for_studio(none, &s);
        assert!(matches!(r.spec.placement, Some(RawPlacement::Pin { worker, .. }) if worker == s.worker), "no placement: this Mac's worker");
        let r = for_studio(req(json!({ "mode": "auto" }), "/srv/x"), &s);
        assert!(matches!(r.spec.placement, Some(RawPlacement::Auto { .. })), "auto stays the Studio's to place");
        assert!(matches!(&r.spec.workspace, RawWorkspace::Folder { path } if path == "/srv/x"));
        let other = WorkerId(random_id());
        let r = for_studio(req(json!({ "mode": "pin", "worker": other }), "/srv/x"), &s);
        assert!(matches!(r.spec.placement, Some(RawPlacement::Pin { worker, .. }) if worker == other), "a pin stays");
    }

    /// Routing: a docket this hub writes stays here, and so does one of
    /// its own names it doesn't have, and a basic host's start; a new docket
    /// and another hub's docket go to the Studio.
    #[test]
    fn a_start_goes_to_the_control_plane_whose_docket_it_is() {
        let mut core = crate::hub::test_core();
        let d = core.open(&crate::hub::Who::Hub, "Mine", json!({ "protocol": "agent" })).unwrap();
        let docket = |d: &str| RawTarget::Docket { docket: d.to_string() };
        assert!(!goes_there(&core, &docket(&d), None), "{d} is written here");
        assert!(!goes_there(&core, &docket(&d.to_lowercase()), None), "named in lower case");
        assert!(goes_there(&core, &RawTarget::NewDocket, None), "a new docket is the Studio's");
        assert!(goes_there(&core, &RawTarget::NewDocket, Some(&RawPlacement::ThisDevice { requires: vec![] })));
        assert!(goes_there(&core, &docket("S-61"), None), "the Studio's docket");
        assert!(!goes_there(&core, &docket("D-999"), None), "one of this hub's own names it doesn't have: refused here");
        assert!(!goes_there(&core, &RawTarget::NewDocket, Some(&RawPlacement::Basic { host: "rex:box".into() })), "a basic host is this hub's");
    }
}
