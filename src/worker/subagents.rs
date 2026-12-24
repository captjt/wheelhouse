//! Worker-side subagent scanning and `subagents.v1` sync for remote attempts.
//!
//! - Live snapshots refresh at most once every 5 seconds off the async runtime
//!   (`spawn_blocking`) and travel in `Inventory.subagents` (capped at 128 KiB),
//!   waking the remote link only when the snapshot actually changes.
//! - Finished summaries (`done` or `stopped`) are emitted once per change on
//!   `Stream::Attempt` (`Lane::Telemetry`) via `EventBody::Subagents` (chunked
//!   under 48 KiB) at `Stop` hooks and in `before_attempt_end`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use super::Worker;
use super::journal::Launch;
use super::observe::PaneView;
use crate::execution::ids::{AttemptRef, ControlId};
use crate::execution::wire::{AttemptSubagents, EventBody, Lane};
use crate::subagents::{AttemptScan, INVENTORY_SUBAGENTS_MAX_BYTES, RECORD_ENTRY_MAX_BYTES};

const REFRESH_INTERVAL: Duration = Duration::from_secs(5);

/// Infer the canonical agent app name from a launch's argv (`claude`, `codex`, `agy`, `pi`).
pub(crate) fn infer_app_from_argv(argv: &[String]) -> Option<&'static str> {
    let mut skip_next = false;
    for arg in argv {
        if skip_next {
            skip_next = false;
            continue;
        }
        let base = arg.rsplit('/').next().unwrap_or(arg.as_str());
        if base == "env" {
            continue;
        }
        if base == "-u" {
            skip_next = true;
            continue;
        }
        if arg.contains('=') && !arg.starts_with('-') {
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        if let Some(app) = crate::subagents::normalize_app(base) {
            return Some(app);
        }
    }
    None
}

struct ScanInput {
    attempt: AttemptRef,
    app: String,
    session: Option<String>,
    cwd: PathBuf,
    started_at: i64,
    pane_state: Option<String>,
}

impl Worker {
    /// Cached live `Inventory.subagents` for `control`, bounded to 128 KiB and
    /// gated on remote control planes that negotiated `subagents.v1`.
    pub(super) fn cached_inventory_subagents(&self, control: ControlId) -> Vec<AttemptSubagents> {
        if !self.is_remote(control) || !self.control_supports(control, "subagents.v1") {
            return Vec::new();
        }
        let items = self.mem(|m| m.subagents.get(&control).cloned().unwrap_or_default());
        crate::subagents::trim_inventory_subagents(items, INVENTORY_SUBAGENTS_MAX_BYTES)
    }

    /// Clear in-memory subagent caches and emitted fingerprints for an ended attempt.
    pub(super) fn forget_subagents(&self, control: ControlId, attempt: AttemptRef) {
        self.mem(|m| {
            m.attempt_apps.remove(&(control, attempt));
            m.subagents_emitted.retain(|(c, a, _, _), _| !(*c == control && *a == attempt));
            if let Some(list) = m.subagents.get_mut(&control) {
                list.retain(|s| s.attempt != attempt);
                if list.is_empty() {
                    m.subagents.remove(&control);
                }
            }
        });
    }

    fn scan_input_for(&self, l: &Launch, panes: &[PaneView]) -> Option<ScanInput> {
        let activate = l.activation.as_ref().and_then(|a| a.activate.as_ref());
        let cwd = activate
            .map(|a| PathBuf::from(&a.launch.cwd))
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(|| self.workspace_meta(l.control, l.attempt).map(|m| PathBuf::from(m.cwd)))?;
        let session = self.journal(|j| j.meta(&format!("hook.{}.session", l.binding))).ok().flatten().filter(|s| !s.is_empty());
        let meta_agent = self.journal(|j| j.meta(&format!("hook.{}.agent", l.binding))).ok().flatten();
        let pane = l.block().and_then(|b| panes.iter().find(|p| p.block == b));
        let pane_app = pane.and_then(|p| p.records.iter().filter(|r| !r.is_wrapper()).find_map(|r| r.effective_app.as_deref().or(r.app.as_deref())));
        let app = meta_agent
            .as_deref()
            .and_then(crate::subagents::normalize_app)
            .or_else(|| self.mem(|m| m.attempt_apps.get(&(l.control, l.attempt)).and_then(|a| crate::subagents::normalize_app(a))))
            .or_else(|| activate.and_then(|a| infer_app_from_argv(&a.launch.argv)))
            .or_else(|| pane_app.and_then(crate::subagents::normalize_app))?
            .to_string();
        let started_raw = l.activation.as_ref().and_then(|a| a.consumed_at.as_deref()).unwrap_or(&l.intent_at);
        let started_at = crate::time::parse(started_raw).map(|t| t.unix_timestamp()).unwrap_or(0);
        let pane_state = pane.and_then(|p| super::link::pane_state(&p.records));
        Some(ScanInput { attempt: l.attempt, app, session, cwd, started_at, pane_state })
    }

    /// Periodically refresh live `AttemptSubagents` snapshots for active remote
    /// attempts on control planes that negotiated `subagents.v1`.
    pub(super) async fn refresh_remote_subagents(&self, launches: &[Launch], panes: &[PaneView], only: Option<ControlId>) {
        let mut by_control: HashMap<ControlId, Vec<ScanInput>> = HashMap::new();
        for l in launches {
            if !l.ran() || !self.is_remote(l.control) || !self.control_supports(l.control, "subagents.v1") {
                continue;
            }
            if let Some(input) = self.scan_input_for(l, panes) {
                by_control.entry(l.control).or_default().push(input);
            }
        }

        let mut woke = false;
        if only.is_none() {
            let cleared = self.mem(|m| {
                let before = m.subagents.len();
                m.subagents.retain(|c, _| by_control.contains_key(c));
                m.subagents_at.retain(|c, _| by_control.contains_key(c));
                m.subagents.len() != before
            });
            woke |= cleared;
        }

        for (control, inputs) in by_control {
            let due = self.mem(|m| m.subagents_at.get(&control).is_none_or(|at| at.elapsed() >= REFRESH_INTERVAL));
            if !due {
                continue;
            }
            let scanned = tokio::task::spawn_blocking(move || {
                let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
                let mut items = Vec::new();
                for inp in inputs {
                    if let Some(scan) = crate::subagents::scan_attempt(&inp.app, inp.session.as_deref(), &inp.cwd, inp.started_at, true, inp.pane_state.as_deref(), now)
                        && (!scan.subagents.is_empty() || scan.tracking.is_some())
                    {
                        items.push(AttemptSubagents {
                            attempt: inp.attempt,
                            app: scan.app,
                            session: scan.session,
                            cwd: Some(scan.cwd),
                            tracking: scan.tracking,
                            tracking_note: scan.tracking_note,
                            subagents: scan.subagents,
                        });
                    }
                }
                items.sort_by_key(|x| (x.attempt.run, x.attempt.n));
                crate::subagents::trim_inventory_subagents(items, INVENTORY_SUBAGENTS_MAX_BYTES)
            })
            .await
            .unwrap_or_default();

            let changed = self.mem(|m| {
                m.subagents_at.insert(control, Instant::now());
                let prev = m.subagents.get(&control);
                if scanned.is_empty() {
                    m.subagents.remove(&control).is_some()
                } else if prev != Some(&scanned) {
                    m.subagents.insert(control, scanned);
                    true
                } else {
                    false
                }
            });
            woke |= changed;
        }
        if woke {
            self.events.notify_waiters();
        }
    }

    /// Scan finished subagents for `(control, attempt)` and journal durable
    /// `EventBody::Subagents` events (`Lane::Telemetry`) when `subagents.v1` is
    /// negotiated.
    pub(super) async fn emit_finished_subagents(&self, control: ControlId, attempt: AttemptRef, active: bool) {
        if !self.is_remote(control) || !self.control_supports(control, "subagents.v1") {
            return;
        }
        let launch = match self.read(|t| t.launches_of(control, attempt)) {
            Ok(ls) => ls.into_iter().filter(|l| l.void.is_none()).max_by_key(|l| l.spawn),
            Err(_) => None,
        };
        let Some(l) = launch else { return };
        let panes = self.observe.panes();
        let Some(inp) = self.scan_input_for(&l, &panes) else { return };
        let scan = tokio::task::spawn_blocking(move || {
            let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
            crate::subagents::scan_attempt(&inp.app, inp.session.as_deref(), &inp.cwd, inp.started_at, active, inp.pane_state.as_deref(), now)
        })
        .await
        .ok()
        .flatten();
        if let Some(scan) = scan {
            self.emit_finished_from_scan(control, attempt, &scan);
        }
    }

    /// Emit deduplicated, chunked `EventBody::Subagents` events from `scan`.
    pub(crate) fn emit_finished_from_scan(&self, control: ControlId, attempt: AttemptRef, scan: &AttemptScan) -> usize {
        if !self.control_supports(control, "subagents.v1") {
            return 0;
        }
        let Some(session) = scan.session.as_deref().filter(|s| !s.is_empty()) else { return 0 };
        let mut to_emit = Vec::new();
        let mut staged_fps = Vec::new();
        self.mem(|m| {
            for sub in &scan.subagents {
                let compact = crate::subagents::compact_subagent(sub.clone());
                let fp = crate::subagents::fingerprint(&compact);
                let Some(id) = compact["id"].as_str().filter(|s| !s.is_empty()).map(str::to_string) else { continue };
                let key = (control, attempt, session.to_string(), id);
                if crate::subagents::should_record(m.subagents_emitted.get(&key), &fp) {
                    staged_fps.push((key, fp));
                    to_emit.push(compact);
                }
            }
        });
        if to_emit.is_empty() {
            return 0;
        }
        let overhead = serde_json::to_vec(&EventBody::Subagents { app: scan.app.clone(), session: session.to_string(), cwd: Some(scan.cwd.clone()), subagents: Vec::new() })
            .map_or(128, |v| v.len());
        let chunks = crate::subagents::chunk_subagent_items(overhead, to_emit, RECORD_ENTRY_MAX_BYTES);
        let mut emitted = 0usize;
        for chunk in chunks {
            if chunk.is_empty() {
                continue;
            }
            let body = EventBody::Subagents { app: scan.app.clone(), session: session.to_string(), cwd: Some(scan.cwd.clone()), subagents: chunk };
            if let Err(e) = self.emit(control, attempt, Lane::Telemetry, body) {
                say!("worker: emitting subagents for {attempt}: {e:#}");
                return emitted;
            }
            emitted += 1;
        }
        if emitted > 0 {
            self.mem(|m| {
                for (k, fp) in staged_fps {
                    m.subagents_emitted.insert(k, fp);
                }
            });
        }
        emitted
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::ids::RunId;
    use crate::worker::journal::random_id;
    use serde_json::json;

    #[test]
    fn worker_emit_finished_gates_on_feature_dedupes_and_chunks() {
        let dir = crate::worker::journal::temp_dir("subagents-emit");
        let settings = crate::worker::Settings::new("/bin/wh".into(), dir.0.join("w.sock"));
        let w =
            Worker::open(&dir.0.join("worker"), settings, std::sync::Arc::new(crate::worker::observe::Later::default()), crate::worker::rex::RexAdapter::open(Default::default()))
                .unwrap();
        let control = ControlId(random_id());
        let attempt = AttemptRef { run: RunId(random_id()), n: 1 };

        let scan = AttemptScan {
            app: "claude".into(),
            session: Some("sess-1".into()),
            cwd: "~/acme".into(),
            tracking: None,
            tracking_note: None,
            subagents: vec![
                json!({ "id": "running-1", "state": "running", "tokens": 50, "words": "Still working", "depth": 1, "parent": "sess-1" }),
                json!({ "id": "done-1", "state": "done", "tokens": 200, "words": "All green.", "depth": 1, "parent": "sess-1" }),
            ],
        };

        // Without `subagents.v1` negotiated: emits nothing.
        assert_eq!(w.emit_finished_from_scan(control, attempt, &scan), 0);
        assert!(w.journal(|j| j.unacked(control)).unwrap().is_empty());

        // Enable `subagents.v1`: emits only `done-1` on Lane::Telemetry.
        w.mem(|m| m.features.insert(control, ["subagents.v1".to_string()].into()));
        assert_eq!(w.emit_finished_from_scan(control, attempt, &scan), 1);
        let unacked = w.journal(|j| j.unacked(control)).unwrap();
        assert_eq!(unacked.len(), 1);
        assert_eq!(unacked[0].lane, Lane::Telemetry);
        let body: EventBody = serde_json::from_str(&unacked[0].bytes).unwrap();
        match body {
            EventBody::Subagents { app, session, subagents, .. } => {
                assert_eq!((app.as_str(), session.as_str()), ("claude", "sess-1"));
                assert_eq!(subagents.len(), 1);
                assert_eq!(subagents[0]["id"], json!("done-1"));
            }
            other => panic!("expected Subagents event, got {other:?}"),
        }

        // Repeat with unchanged scan: deduped to 0 new events.
        assert_eq!(w.emit_finished_from_scan(control, attempt, &scan), 0);

        // Large batch of finished subagents splits cleanly under 48 KiB per event.
        let big = AttemptScan {
            app: "claude".into(),
            session: Some("sess-1".into()),
            cwd: "~/acme".into(),
            tracking: None,
            tracking_note: None,
            subagents: (0..120)
                .map(|i| json!({ "id": format!("bulk-{i:03}"), "state": "done", "tokens": 100, "words": "x".repeat(600), "depth": 1, "parent": "sess-1" }))
                .collect(),
        };
        let chunks = w.emit_finished_from_scan(control, attempt, &big);
        assert!(chunks >= 2, "120 large subagents split into multiple events: got {chunks}");
        for ev in w.journal(|j| j.unacked(control)).unwrap() {
            assert!(ev.bytes.len() <= RECORD_ENTRY_MAX_BYTES, "event {} bytes exceeds 48 KiB", ev.bytes.len());
        }
    }
}
