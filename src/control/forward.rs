//! A start or a run command made on a Mac whose worker also serves the
//! Studio (docs/fleet-v2.md §11, S9; M2-B): which control plane it's for,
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
use crate::execution::codes::ErrorCode;
use crate::execution::ids::{ControlId, RequestId, WorkerId};
use crate::execution::spec::{RawPlacement, RawTarget, RunRequest, WorkspaceSpec};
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

/// Whether a start for `target` is the Studio's (S9): anything but a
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
    if let WorkspaceSpec::Folder { path } = &req.spec.workspace {
        let home = crate::paths::home().to_string_lossy().into_owned();
        let p = path.trim();
        let expanded = match p {
            "" | "~" => home,
            p if p.starts_with("~/") => format!("{}{}", home.trim_end_matches('/'), &p[1..]),
            p => p.to_string(),
        };
        let path = if here { std::fs::canonicalize(&expanded).map(|p| p.to_string_lossy().into_owned()).unwrap_or(expanded) } else { expanded };
        req.spec.workspace = WorkspaceSpec::Folder { path };
    }
    req
}

// ---- the relay ----------------------------------------------------------------------------

fn client() -> anyhow::Result<reqwest::Client> {
    Ok(reqwest::Client::builder().timeout(Duration::from_secs(40)).connect_timeout(Duration::from_secs(5)).build()?)
}

/// One call to the Studio's owner API, as the owner: over the tailnet, its
/// `tailscale serve` names the owner's login; on loopback, a stand-in's.
async fn call(s: &Studio, method: reqwest::Method, path: &str, body: Option<Vec<u8>>) -> Result<reqwest::Response, reqwest::Error> {
    let mut rb = client().expect("an HTTP client").request(method, format!("{}{path}", s.url)).header("x-wheelhouse", "1");
    if let Some(b) = body {
        rb = rb.header(header::CONTENT_TYPE, "application/json").body(b);
    }
    rb.send().await
}

fn error(status: StatusCode, e: crate::execution::codes::ApiError) -> Response {
    (status, axum::Json(json!({ "error": e }))).into_response()
}

/// The Studio can't be reached: nothing was sent, so nothing happened there.
fn unreached(s: &Studio, e: &reqwest::Error) -> crate::execution::codes::ApiError {
    let mut a = api_error(ErrorCode::Unavailable, format!("{} ({}) isn't reached now: its runs wait until it's back. ({e})", s.name, s.url));
    a.retry_after_ms = Some(5_000);
    a
}

/// The request went out and its answer didn't come back: it may have been
/// taken. The same request ID again gets its first answer.
fn unknown(s: &Studio, request: RequestId, e: &reqwest::Error) -> crate::execution::codes::ApiError {
    api_error(
        ErrorCode::OutcomeUnknown,
        format!("{}'s answer didn't come back ({e}): the run may have started there. Send the same request again (request {}) to see", s.name, request.short()),
    )
}

/// The Studio's answer, as it gave it: its status, body, `Location` and
/// `x-wh-replayed`, and the control plane it came from.
async fn relay(s: &Studio, res: reqwest::Response) -> Response {
    let status = StatusCode::from_u16(res.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut keep = Vec::new();
    for h in [header::LOCATION.as_str(), "x-wh-replayed"] {
        if let Some(v) = res.headers().get(h).and_then(|v| HeaderValue::from_bytes(v.as_bytes()).ok()) {
            keep.push((h, v));
        }
    }
    let body = match res.bytes().await {
        Ok(b) => b,
        Err(e) => return error(StatusCode::BAD_GATEWAY, api_error(ErrorCode::Unavailable, format!("{}'s answer was cut short: {e}", s.name))),
    };
    let mut out = (status, [(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))], body).into_response();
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
/// refusal back as the Studio gave it.
pub async fn submit(s: &Studio, req: RunRequest) -> Response {
    let request = req.request_id;
    let req = for_studio(req, s);
    let body = match serde_json::to_vec(&req) {
        Ok(b) => b,
        Err(e) => return error(StatusCode::BAD_REQUEST, api_error(ErrorCode::Malformed, format!("{e}"))),
    };
    say!("runs: request {} is {}'s: sent there", request.short(), s.name);
    match call(s, reqwest::Method::POST, "/api/v1/runs", Some(body)).await {
        Ok(res) => relay(s, res).await,
        Err(e) if e.is_connect() => error(StatusCode::SERVICE_UNAVAILABLE, unreached(s, &e)),
        Err(e) => error(StatusCode::BAD_GATEWAY, unknown(s, request, &e)),
    }
}

/// A GET or a command for a run that isn't this hub's: the Studio's answer.
pub async fn run_call(s: &Studio, method: reqwest::Method, path: &str, body: Option<Vec<u8>>) -> Response {
    let write = method != reqwest::Method::GET;
    match call(s, method, path, body).await {
        Ok(res) => relay(s, res).await,
        Err(e) if e.is_connect() || !write => error(StatusCode::SERVICE_UNAVAILABLE, unreached(s, &e)),
        Err(e) => error(
            StatusCode::BAD_GATEWAY,
            api_error(ErrorCode::OutcomeUnknown, format!("{}'s answer didn't come back ({e}): the command may have been taken there. Look before asking again", s.name)),
        ),
    }
}

/// `wh start` (and the apps' Add an agent) for the Studio: the legacy body
/// as a run request with the caller's request ID, sent there, then the
/// run followed there until its agent runs, and answered as the legacy
/// route answers: `{docket, block, pane, others, run, attempt,
/// request_id}`, plus `control`, the Studio's name. 400 with its code if
/// the Studio refuses it or it ends unstarted; 502 `outcome_unknown` if it
/// isn't running within `wait`, or the answer didn't come back.
pub async fn start(s: &Studio, b: &super::normalize::Legacy, request: RequestId, wait: Duration) -> Result<Value, crate::start::Answer> {
    use crate::start::Answer;
    let deadline = tokio::time::Instant::now() + wait;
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
    let unknown = |error: String, docket: Option<&str>, run: Option<&str>| Answer { status: 502, body: ids(json!({ "error": error, "code": "outcome_unknown" }), docket, run) };
    let body = serde_json::to_vec(&req).map_err(|e| Answer { status: 400, body: json!({ "error": format!("{e}"), "code": "malformed" }) })?;
    say!("runs: wh start's request {} is {}'s: sent there", request.short(), s.name);
    let res = match call(s, reqwest::Method::POST, "/api/v1/runs", Some(body)).await {
        Ok(r) => r,
        Err(e) if e.is_connect() => {
            return Err(Answer { status: 400, body: ids(json!({ "error": unreached(s, &e).message.trim_end_matches('.'), "code": "unavailable" }), None, None) });
        }
        Err(e) => return Err(unknown(unknown_words(s, request, &e), None, None)),
    };
    let status = res.status().as_u16();
    let v: Value = res.json().await.unwrap_or(Value::Null);
    if !(200..300).contains(&status) {
        let e = &v["error"];
        let code = e["code"].as_str().unwrap_or("unavailable");
        let msg = e["message"].as_str().unwrap_or("the Studio refused the start").trim_end_matches('.').to_string();
        return Err(Answer {
            status: if status == 502 { 502 } else { 400 },
            body: ids(json!({ "error": format!("{}: {msg}", s.name), "code": code }), e["docket"].as_str(), e["run"].as_str()),
        });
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
                return Err(unknown(
                    format!("{docket} stays open on {}: its agent may have started. Look before starting another: wh run show {alias}", s.name),
                    Some(&docket),
                    Some(&run),
                ));
            }
            _ => {}
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(unknown(
                format!("{docket}'s agent wasn't running on {} in {} s ({st}): it may still start. Look before starting another: wh run show {alias}", s.name, wait.as_secs()),
                Some(&docket),
                Some(&run),
            ));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        if let Ok(r) = call(s, reqwest::Method::GET, &path, None).await
            && r.status().is_success()
            && let Ok(now) = r.json::<Value>().await
        {
            last = now;
        }
    }
}

fn unknown_words(s: &Studio, request: RequestId, e: &reqwest::Error) -> String {
    unknown(s, request, e).message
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

    /// S9: a start this Mac sends the Studio runs on this Mac's worker
    /// there, unless it named a placement; its folder is this Mac's, made
    /// absolute here; its request ID is the caller's.
    #[test]
    fn the_studio_places_this_macs_start_on_this_macs_worker() {
        let s = studio();
        let home = crate::paths::home().to_string_lossy().into_owned();
        let r = for_studio(req(json!({ "mode": "this_device" }), "~/w"), &s);
        assert!(matches!(r.spec.placement, Some(RawPlacement::Pin { worker, .. }) if worker == s.worker));
        assert!(matches!(&r.spec.workspace, WorkspaceSpec::Folder { path } if *path == format!("{home}/w")), "{:?}", r.spec.workspace);
        assert_eq!(r.request_id.hex(), "0123456789abcdef0123456789abcdef");
        let mut none = req(json!(null), "/tmp");
        none.spec.placement = None;
        let r = for_studio(none, &s);
        assert!(matches!(r.spec.placement, Some(RawPlacement::Pin { worker, .. }) if worker == s.worker), "no placement: this Mac's worker");
        let r = for_studio(req(json!({ "mode": "auto" }), "/srv/x"), &s);
        assert!(matches!(r.spec.placement, Some(RawPlacement::Auto { .. })), "auto stays the Studio's to place");
        assert!(matches!(&r.spec.workspace, WorkspaceSpec::Folder { path } if path == "/srv/x"));
        let other = WorkerId(random_id());
        let r = for_studio(req(json!({ "mode": "pin", "worker": other }), "/srv/x"), &s);
        assert!(matches!(r.spec.placement, Some(RawPlacement::Pin { worker, .. }) if worker == other), "a pin stays");
    }

    /// S9's routing: a docket this hub writes stays here, and so does one of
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
