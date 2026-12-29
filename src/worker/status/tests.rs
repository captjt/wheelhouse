//! `wh worker status`: the full status from a worker's own journal
//! and memory, its links from M2's per-pin view, and the route.

use std::sync::Arc;

use axum::body::Body;
use axum::http::Request;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::*;
use crate::worker::observe::{Observe, PaneView, Seen};

/// The mirror as this test has it: complete, and nothing open.
struct Nothing;

impl Observe for Nothing {
    fn coverage(&self) -> crate::mirror::Coverage {
        crate::mirror::Coverage::Complete
    }
    fn connected(&self) -> bool {
        true
    }
    fn pane(&self, _: &str) -> Seen {
        Seen::Gone
    }
    fn panes(&self) -> Vec<PaneView> {
        Vec::new()
    }
}

fn worker_in(dir: &std::path::Path) -> Worker {
    let settings = crate::worker::Settings::new("/bin/wh".into(), dir.join("w.sock"));
    Worker::open(&dir.join("worker"), settings, Arc::new(Nothing), crate::worker::rex::RexAdapter::open(crate::worker::rex::RexSetting::Cli)).unwrap()
}

/// The status fields from a worker's own journal: its Rex backend and why
/// (`in_use`, as `rex: {backend, why}` too), its journal readable,
/// no links before an enrollment, and a folder under `ws/` it never made
/// shown as `foreign` (the workspace `list`).
#[test]
fn the_status_is_the_workers_own() {
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-status-{}", crate::control::store::new_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let w = worker_in(&dir.0);
    std::fs::create_dir_all(w.ws_root().join("not-ours")).unwrap();
    std::fs::write(w.ws_root().join("not-ours").join("a.txt"), b"twelve bytes").unwrap();
    let s = status(&w).unwrap();
    let v = serde_json::to_value(&s).unwrap();
    for k in [
        "version", "commit", "branch", "pid", "uptime_secs", "worker", "key", "boot", "backend", "rex", "coverage", "journal", "power", "config_report", "links", "reservations",
        "launches", "partition", "workspaces", "live", "rotation", "controls",
    ] {
        assert!(v.get(k).is_some(), "{k} in {v}");
    }
    assert_eq!(s.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(s.commit, env!("WH_COMMIT"));
    assert_eq!(s.branch, env!("WH_BRANCH"));
    assert_eq!(s.pid, std::process::id());
    assert!(!s.power.enabled && !s.power.holding_caffeinate);
    assert_eq!(s.config_report.version.as_deref(), Some(env!("CARGO_PKG_VERSION")));
    assert_eq!((s.worker, s.boot), (w.worker, w.boot));
    assert!(s.backend.starts_with("cli"), "{}", s.backend);
    assert_eq!((s.rex.backend.as_str(), s.rex.setting.as_str()), ("cli", "cli"));
    assert_eq!(s.rex.why, s.backend);
    assert!(s.journal.ok && s.journal.bytes > 0 && s.journal.path.ends_with("journal.db"), "{:?}", s.journal);
    assert_eq!(v["coverage"], json!({ "coverage": "complete" }));
    assert!(s.links.is_empty() && s.reservations.is_empty() && s.launches.is_empty());
    assert_eq!((s.partition, s.live), (0, 0));
    assert_eq!(s.workspaces.len(), 1);
    assert_eq!((s.workspaces[0].state.as_str(), s.workspaces[0].bytes), ("foreign", 12));
    assert_eq!(v["rotation"], json!({ "pending": null, "stopped": null }));
}

/// `LinkStatus` from M2's per-pin view: its states (linked,
/// registering, backing off, stopped with why), the last exchange as a
/// time, the outbox.
#[test]
fn each_pin_is_a_link_status() {
    let pin = |state: &str, stopped: Option<&str>, error: Option<&str>| {
        json!({ "control": "c9f0f895fb98ab9159f51fd0297e236d", "worker": "a3c5e7f9b1d3f5a7c9e1b3d5f7a9c1e3", "enrollment": 2,
            "endpoint": "https://studio.tail1.ts.net:7500", "label": "mbp", "stopped": stopped,
            "link": { "state": state, "connection": 7, "draining": true, "error": error, "last_exchange_ms": 4200 },
            "outbox": { "unacked": 3, "limit": 10000, "full": false } })
    };
    let now = crate::time::parse("2026-12-13T10:00:10.000Z").unwrap();
    let now_ms = (now.unix_timestamp_nanos() / 1_000_000) as i64;
    let ls = links_of(&[pin("linked", None, None), pin("connecting", None, None), pin("failed", None, Some("refused: try again")), pin("stopped", Some("revoked"), None)], now_ms);
    let states: Vec<(&str, Option<&str>)> = ls.iter().map(|l| (l.state.as_str(), l.why.as_deref())).collect();
    assert_eq!(states, [("linked", None), ("registering", None), ("backing_off", Some("refused: try again")), ("stopped", Some("revoked"))]);
    let l = &ls[0];
    assert_eq!((l.label.as_str(), l.enrollment, l.connection, l.unacked_events, l.outbox_full, l.draining), ("mbp", 2, 7, 3, false, true));
    assert_eq!(l.last_exchange_at.as_deref(), Some("2026-12-13T10:00:05.800Z"));
}

/// `GET /api/v1/worker/status` answers this hub's worker's status; with no
/// worker, 404 in the owner API's shape.
#[tokio::test]
async fn the_route_answers_the_hubs_worker() {
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-status-{}", crate::control::store::new_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let get = |shared: crate::hub::Shared| async move {
        let req = Request::builder().uri("/api/v1/worker/status").header("host", "127.0.0.1:7500").body(Body::empty()).unwrap();
        let res = crate::server::router(shared).oneshot(req).await.unwrap();
        let st = res.status().as_u16();
        let v: Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap()).unwrap();
        (st, v)
    };
    let (st, v) = get(crate::hub::Shared::new(crate::hub::test_core())).await;
    if crate::worker::installed().is_none() {
        assert_eq!((st, v["error"]["code"].as_str()), (404, Some("not_found")), "{v}");
    }
    let w = worker_in(&dir.0);
    let mut core = crate::hub::test_core();
    core.runs.worker = Some(w.clone());
    let (st, v) = get(crate::hub::Shared::new(core)).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["worker"], json!(w.worker));
    assert_eq!(v["version"], json!(env!("CARGO_PKG_VERSION")));
    assert_eq!(v["commit"], json!(env!("WH_COMMIT")));
    assert_eq!(v["branch"], json!(env!("WH_BRANCH")));
    assert_eq!(v["rex"]["backend"], "cli");
    assert_eq!(v["pid"], json!(std::process::id()));
    assert!(v["uptime_secs"].is_u64());
    assert!(v["power"].is_object());
    assert!(v["config_report"].is_object());

    // GET /api/v1/worker/mode exposes mode=hub + version/commit/branch/pid/uptime_secs.
    let mut core2 = crate::hub::test_core();
    core2.runs.worker = Some(w.clone());
    let req = Request::builder().uri("/api/v1/worker/mode").header("host", "127.0.0.1:7500").body(Body::empty()).unwrap();
    let res = crate::server::router(crate::hub::Shared::new(core2)).oneshot(req).await.unwrap();
    assert_eq!(res.status().as_u16(), 200);
    let mv: Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap()).unwrap();
    assert_eq!(mv["mode"], "hub");
    assert_eq!(mv["version"], json!(env!("CARGO_PKG_VERSION")));
    assert_eq!(mv["commit"], json!(env!("WH_COMMIT")));
    assert_eq!(mv["branch"], json!(env!("WH_BRANCH")));
    assert_eq!(mv["pid"], json!(std::process::id()));
    assert!(mv["uptime_secs"].is_u64());
}

/// A rotation stuck: `wh doctor` says it, and it's an
/// attention item, read from the worker's memory under the hub lock.
#[test]
fn a_stuck_rotation_is_an_attention_item() {
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-status-{}", crate::control::store::new_id().short())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let w = worker_in(&dir.0);
    let clock = std::sync::Arc::new(crate::clock::FakeClock::at("2026-12-13T12:00:00.000Z"));
    let mut core = crate::hub::test_core();
    core.clock = clock.clone();
    core.runs.worker = Some(w.clone());
    assert!(crate::control::health::attention(&core).iter().all(|i| i["check"] != "rotation"));
    *w.remote.rotation_note.lock().unwrap() = Some("refused 10 times in a row: wh worker rotate again with a new code".into());
    assert_eq!(rotation_stopped(&w).as_deref(), Some("refused 10 times in a row: wh worker rotate again with a new code"));
    let items = crate::control::health::attention(&core);
    let item = items.iter().find(|i| i["check"] == "rotation").unwrap_or_else(|| panic!("{items:?}"));
    assert_eq!((item["kind"].as_str(), item["title"].as_str()), (Some("fleet"), Some("fleet")));
    assert_eq!(item["text"], "this worker's new key is stuck: refused 10 times in a row: wh worker rotate again with a new code");
    assert_eq!(item["at"].as_str(), Some("2026-12-13T12:00:00.000Z"));
    clock.advance(600_000);
    let later = crate::control::health::attention(&core);
    let item2 = later.iter().find(|i| i["check"] == "rotation").unwrap();
    assert_eq!(item2["at"].as_str(), Some("2026-12-13T12:00:00.000Z"), "at stays pinned to when rotation stopped");
}
