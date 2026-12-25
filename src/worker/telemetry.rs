//! Worker-side transcript / token usage telemetry (`telemetry.v1`).
//!
//! Periodically (~60 s), on `Stop` hooks, and right before a remote attempt
//! completes, the worker scans ONLY that managed remote attempt's matching
//! transcript file(s) (including Claude/Codex/Agy subagents) via
//! [`crate::subagents::Finder`] + [`crate::usage::calls`], buckets calls by
//! `(file_key, minute, provider, model)`, and journals `EventBody::UsageReported`
//! on `Lane::Telemetry` only when rows changed.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use crate::execution::ids::{AttemptRef, ControlId};
use crate::execution::wire::{EventBody, Lane, MAX_USAGE_ROWS, TELEMETRY_FEATURE, UsageRow};

use super::Worker;

/// How often the worker sweep checks open remote attempts for updated usage.
pub const SWEEP_EVERY: Duration = Duration::from_secs(60);

/// Key identifying one minute bucket for one transcript and model.
pub(crate) type RowKey = (String, i64, String, String);
/// Value kept in `Memory::usage_sent` to suppress duplicate telemetry in steady state.
pub(crate) type RowVal = ([i64; 4], i64);

struct AttemptInfo {
    app: String,
    label: String,
    cwd: String,
    session: Option<String>,
    started_at: i64,
}

fn normalize_app(name: &str) -> Option<&'static str> {
    let base = name.rsplit('/').next().unwrap_or(name).trim().to_ascii_lowercase();
    if base == "claude" || base == "claude-code" || base.starts_with("claude-") {
        Some("claude")
    } else if base == "codex" || base.starts_with("codex-") {
        Some("codex")
    } else if base == "agy" || base == "antigravity" || base.starts_with("agy-") {
        Some("agy")
    } else if base == "pi" || base.starts_with("pi-") {
        Some("pi")
    } else {
        None
    }
}

fn session_in_argv(argv: &[String]) -> Option<String> {
    let mut it = argv.iter();
    while let Some(arg) = it.next() {
        if matches!(arg.as_str(), "--session-id" | "--conversation") {
            return it.next().filter(|s| !s.is_empty()).cloned();
        }
        if let Some(v) = arg.strip_prefix("--session-id=").or_else(|| arg.strip_prefix("--conversation="))
            && !v.is_empty()
        {
            return Some(v.to_string());
        }
    }
    None
}

fn attempt_info(w: &Worker, control: ControlId, attempt: AttemptRef) -> Option<AttemptInfo> {
    w.read(|t| {
        let launch = t.launches_of(control, attempt)?.into_iter().filter(|l| l.ran()).max_by_key(|l| l.spawn);
        let Some(l) = launch else { return Ok(None) };
        let Some(act) = l.activation.as_ref().and_then(|a| a.activate.as_ref()) else { return Ok(None) };
        let cwd = act.launch.cwd.clone();
        if cwd.is_empty() {
            return Ok(None);
        }
        let hook_session = t.meta(&format!("hook.{}.session", l.binding))?;
        let hook_agent = t.meta(&format!("hook.{}.agent", l.binding))?;
        let app = hook_agent.as_deref().and_then(normalize_app).or_else(|| act.launch.argv.first().and_then(|p| normalize_app(p)));
        let Some(app) = app else { return Ok(None) };
        let session = hook_session.filter(|s| !s.is_empty()).or_else(|| session_in_argv(&act.launch.argv));
        let started_at = crate::time::parse(&l.intent_at).map(|dt| dt.unix_timestamp()).unwrap_or_else(|| time::OffsetDateTime::now_utc().unix_timestamp());
        let label = l.label.clone().unwrap_or_else(|| app.to_string());
        Ok(Some(AttemptInfo { app: app.to_string(), label, cwd, session, started_at }))
    })
    .ok()
    .flatten()
}

/// Scan only this attempt's transcripts on disk and aggregate them into minute
/// buckets matching `usage::Row` / `recap::attribute`.
fn collect_rows(info: AttemptInfo) -> Vec<UsageRow> {
    let claim = crate::subagents::Claim {
        app: info.app,
        label: info.label,
        cwd: PathBuf::from(info.cwd),
        session: info.session,
        host: None,
        block: None,
        round: None,
        from: info.started_at,
        until: None,
    };
    let mut finder = crate::subagents::Finder::new();
    let transcripts = finder.transcripts(&[claim]);
    if transcripts.is_empty() {
        return Vec::new();
    }
    let mut rows: BTreeMap<RowKey, RowVal> = BTreeMap::new();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    for t in transcripts {
        let canon = std::fs::canonicalize(&t.path).unwrap_or_else(|_| t.path.clone());
        if !seen_paths.insert(canon) {
            continue;
        }
        let Some(calls) = crate::usage::calls(&t.app, &t.path, t.from) else { continue };
        let file = crate::usage::file_key(&t.app, &t.path);
        if file.is_empty() || file.len() > 256 {
            continue;
        }
        for c in calls {
            if c.at < t.from || t.until.is_some_and(|u| c.at > u) {
                continue;
            }
            if c.provider.is_empty() || c.provider.len() > 64 || c.model.is_empty() || c.model.len() > 128 {
                continue;
            }
            let minute = c.at.div_euclid(60) * 60;
            if minute <= 0 {
                continue;
            }
            let entry = rows.entry((file.clone(), minute, c.provider, c.model)).or_insert(([0; 4], 0));
            for (dst, src) in entry.0.iter_mut().zip(c.tokens) {
                *dst = dst.saturating_add(src.max(0)).min(crate::usage::MAX_REPORTED_TOKENS);
            }
            entry.1 = entry.1.saturating_add(c.write_1h.max(0)).min(entry.0[2]);
        }
    }
    rows.into_iter()
        .filter(|(_, (tok, _))| tok.iter().any(|&n| n > 0))
        .map(|((file, minute, provider, model), (tokens, write_1h))| UsageRow { file, minute, provider, model, tokens, write_1h })
        .collect()
}

/// Scan a single remote attempt's transcript(s) off-lock and journal
/// `EventBody::UsageReported` on `Lane::Telemetry` for any new/updated minute
/// rows. Returns the number of rows emitted.
pub async fn flush_attempt(w: &Worker, control: ControlId, attempt: AttemptRef) -> usize {
    if !w.is_remote(control) || !w.control_supports(control, TELEMETRY_FEATURE) {
        return 0;
    }
    let Some(info) = attempt_info(w, control, attempt) else {
        return 0;
    };
    let Ok(rows) = tokio::task::spawn_blocking(move || collect_rows(info)).await else {
        return 0;
    };
    if rows.is_empty() {
        return 0;
    }
    let prev: HashMap<RowKey, RowVal> = w.mem(|m| m.usage_sent.get(&(control, attempt)).cloned().unwrap_or_default());
    let changed: Vec<UsageRow> = rows
        .into_iter()
        .filter(|r| {
            let k = (r.file.clone(), r.minute, r.provider.clone(), r.model.clone());
            prev.get(&k) != Some(&(r.tokens, r.write_1h))
        })
        .collect();
    if changed.is_empty() {
        return 0;
    }
    let mut sent = 0usize;
    for chunk in changed.chunks(MAX_USAGE_ROWS) {
        let batch = chunk.to_vec();
        if let Err(e) = w.emit(control, attempt, Lane::Telemetry, EventBody::UsageReported { rows: batch.clone() }) {
            say!("worker: journaling usage telemetry for {attempt}: {e:#}");
            break;
        }
        w.mem(|m| {
            let map = m.usage_sent.entry((control, attempt)).or_default();
            for r in &batch {
                map.insert((r.file.clone(), r.minute, r.provider.clone(), r.model.clone()), (r.tokens, r.write_1h));
            }
        });
        sent += batch.len();
    }
    sent
}

/// Sweep all open remote attempts and flush any updated usage rows.
pub async fn sweep(w: &Worker) {
    let targets: Vec<(ControlId, AttemptRef)> = match w.read(super::open_launches) {
        Ok(ls) => ls.into_iter().filter(|l| l.ran() && w.is_remote(l.control)).map(|l| (l.control, l.attempt)).collect(),
        Err(_) => return,
    };
    for (control, attempt) in targets {
        flush_attempt(w, control, attempt).await;
    }
}

/// Drop in-memory dedupe state once a remote attempt has ended.
pub fn forget(w: &Worker, control: ControlId, attempt: AttemptRef) {
    w.mem(|m| {
        m.usage_sent.remove(&(control, attempt));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::ids::{Digest, OfferId, RunId, WorkerId};
    use crate::execution::spec::{AgentApp, AgentProfile, Placement, Priority, Resources, RoleKind, RoleSpec, RunSpec, SPEC_VERSION, Target, WorkspaceSpec};
    use crate::execution::state::AttemptPhase;
    use crate::execution::wire::{Principal, Stream, WireEvent};
    use crate::hub::Who;
    use serde_json::json;
    use std::collections::BTreeSet;

    /// End-to-end test: worker scans a remote attempt's Claude transcript + subagent
    /// file, emits `UsageReported` on `Lane::Telemetry`, Studio admits it into
    /// `usage`, and `recap` includes the worker's tokens & API cost — while a
    /// steady-state rescan emits nothing.
    #[tokio::test]
    async fn worker_telemetry_flows_over_wire_into_studio_usage_and_recap() {
        use crate::control::agent_api::tests::{Pane, driver, until};
        use crate::control::dispatch::tests::wh_bin;
        use crate::worker::remote::tests::{pair, until_phase};

        let _lock = crate::settings::ENV_LOCK.lock().await;
        let home_dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-t16-home-{}", crate::control::store::new_id().hex())));
        std::fs::create_dir_all(&home_dir.0).unwrap();
        let _env = crate::settings::EnvGuard::set(&[("HOME", Some(&home_dir.0))]);

        let (_d, a, b, pin) = pair("t16tel").await;
        driver(&b);

        let run = a.submit(pin.worker, &b.work, "Ship usage telemetry");
        until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
        let docket = a.run(run).docket;
        let attempt = AttemptRef { run, n: 1 };
        let mut p = Pane::of(&b, run);

        // Write a real Claude Code transcript + subagent transcript under the isolated HOME.
        let sess = format!("sess-t16-{}", crate::control::store::new_id().short());
        let proj = crate::review::agentcli::claude_project(&b.work);
        let sub_dir = proj.join(&sess).join("subagents");
        std::fs::create_dir_all(&sub_dir).unwrap();
        let now_dt = time::OffsetDateTime::now_utc();
        let ts = now_dt.format(&time::format_description::well_known::Rfc3339).unwrap();
        let main_line = json!({
            "type": "assistant",
            "timestamp": ts,
            "message": {
                "id": "msg_main_1",
                "model": "claude-opus-4-6",
                "usage": {
                    "input_tokens": 1_000,
                    "cache_read_input_tokens": 20_000,
                    "cache_creation_input_tokens": 5_000,
                    "cache_creation": { "ephemeral_1h_input_tokens": 2_000 },
                    "output_tokens": 500
                }
            }
        });
        let sub_line = json!({
            "type": "assistant",
            "timestamp": ts,
            "message": {
                "id": "msg_sub_1",
                "model": "claude-sonnet-4-6",
                "usage": {
                    "input_tokens": 400,
                    "cache_read_input_tokens": 1_000,
                    "cache_creation_input_tokens": 0,
                    "output_tokens": 100
                }
            }
        });
        std::fs::write(proj.join(format!("{sess}.jsonl")), format!("{main_line}\n")).unwrap();
        std::fs::write(sub_dir.join("agent-sub1.jsonl"), format!("{sub_line}\n")).unwrap();

        // Fire SessionStart hook so the worker learns the attempt's session_id.
        let hook_cmd = format!("printf '%s' '{{\"session_id\":\"{sess}\",\"cwd\":\"{}\"}}' | '{}' hook --agent claude-code SessionStart", b.work.display(), wh_bin().display());
        let (rc, _, err) = p.sh(&hook_cmd).await;
        assert_eq!(rc, 0, "SessionStart hook: {err}");

        // First flush emits 2 rows (main session + subagent) on Lane::Telemetry.
        let emitted = flush_attempt(&b.w, pin.control, attempt).await;
        assert_eq!(emitted, 2, "expected main + subagent rows emitted");
        // Steady state with no file changes emits 0 rows.
        assert_eq!(flush_attempt(&b.w, pin.control, attempt).await, 0, "steady state must emit nothing");

        // Wait until Studio admits both rows into its `usage` table with docket + worker attribution.
        let from_sec = now_dt.unix_timestamp() - 3600;
        let to_sec = now_dt.unix_timestamp() + 3600;
        until("Studio admits worker usage rows", || a.shared.lock().store.usage_between(from_sec, to_sec).unwrap().len() >= 2).await;

        let rows = a.shared.lock().store.usage_between(from_sec, to_sec).unwrap();
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(rows.iter().all(|r| r.docket == docket), "{rows:?}");
        let worker_col: String = a.shared.lock().store.conn().query_row("SELECT worker FROM usage LIMIT 1", [], |r| r.get(0)).unwrap();
        assert_eq!(worker_col, "mbp");

        // Studio's Recap now includes the worker's tokens (28,000) and non-zero API cost,
        // even without scanning any remote disk!
        let since = (now_dt - time::Duration::hours(1)).format(&time::format_description::well_known::Rfc3339).unwrap();
        let until_ts = (now_dt + time::Duration::hours(1)).format(&time::format_description::well_known::Rfc3339).unwrap();
        // Switch HOME to an empty directory to prove Studio's Recap reads from its `usage`
        // table rather than touching any local transcript files on disk.
        let empty_home = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-t16-studio-empty-{}", crate::control::store::new_id().hex())));
        std::fs::create_dir_all(&empty_home.0).unwrap();
        let _studio_env = crate::settings::EnvGuard::set(&[("HOME", Some(&empty_home.0))]);

        let recap = crate::recap::recap(&mut a.shared.lock(), &since, &until_ts, "Today").unwrap();
        assert_eq!(recap["usage"]["tokens"].as_i64(), Some(28_000), "recap usage: {}", recap["usage"]);
        assert!(recap["usage"]["cost"].as_f64().unwrap_or(0.0) > 0.0, "recap cost must be > 0: {}", recap["usage"]);
        let by_docket = recap["usage"]["dockets"].as_array().unwrap();
        assert!(by_docket.iter().any(|d| d["id"] == docket && d["tokens"] == 28_000), "dockets: {by_docket:?}");
    }

    /// Studio's Recap must NOT attribute a local Codex transcript on Studio to a
    /// remote worker's docket even when both share the exact same `cwd` path.
    #[test]
    fn studio_recap_does_not_misattribute_local_codex_transcript_to_remote_worker_docket() {
        let _lock = crate::settings::ENV_LOCK.blocking_lock();
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-t16-codex-{}", crate::control::store::new_id().hex())));
        let home = dir.0.join("home");
        let shared_cwd = dir.0.join("repo");
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::create_dir_all(&shared_cwd).unwrap();
        let _env = crate::settings::EnvGuard::set(&[("HOME", Some(&home))]);

        // Set up a local Studio Codex thread + rollout in `shared_cwd`.
        let now_dt = time::OffsetDateTime::now_utc();
        let now_s = now_dt.unix_timestamp();
        let ts = now_dt.format(&time::format_description::well_known::Rfc3339).unwrap();
        let rollout = home.join(".codex").join("rollout-local-1.jsonl");
        std::fs::write(
            &rollout,
            format!(
                "{}\n{}\n",
                json!({ "type": "turn_context", "timestamp": ts, "payload": { "model": "gpt-5.4" } }),
                json!({
                    "type": "event_msg",
                    "timestamp": ts,
                    "payload": {
                        "type": "token_count",
                        "info": {
                            "total_token_usage": {
                                "input_tokens": 5000,
                                "cached_input_tokens": 1000,
                                "output_tokens": 500
                            }
                        }
                    }
                })
            ),
        )
        .unwrap();
        let codex_db = home.join(".codex").join("state_5.sqlite");
        {
            let conn = rusqlite::Connection::open(&codex_db).unwrap();
            conn.execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY, cwd TEXT, source TEXT, created_at INTEGER, updated_at INTEGER, rollout_path TEXT);").unwrap();
            conn.execute(
                "INSERT INTO threads (id, cwd, source, created_at, updated_at, rollout_path) VALUES ('th-local-1', ?1, 'cli', ?2, ?2, ?3)",
                rusqlite::params![shared_cwd.to_string_lossy().as_ref(), now_s, rollout.to_string_lossy().as_ref()],
            )
            .unwrap();
        }

        // Open a docket with ONLY a remote worker claim (`host: "worker:laptop"`) in `shared_cwd`.
        let mut core = crate::hub::test_core();
        let remote_docket = core.open(&Who::Owner, "Remote laptop codex run", json!({})).unwrap();
        core.append(
            &remote_docket,
            "claim",
            &Who::Hub,
            None,
            json!({
                "source": "wheelhouse",
                "agent": {
                    "app": "codex",
                    "host": "worker:laptop",
                    "block": "block:99",
                    "rex_session": "wheelhouse",
                    "pane": remote_docket,
                    "cwd": shared_cwd.to_string_lossy(),
                }
            }),
        )
        .unwrap();

        // Verify Finder with local-worker filtering skips the remote worker claim completely.
        let entries: Vec<_> = core.store.entries(&remote_docket).unwrap().into_iter().filter_map(|s| s.entry().ok()).collect();
        let claims = crate::subagents::claims(&entries);
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].host.as_deref(), Some("worker:laptop"));
        let mut finder = crate::subagents::Finder::new().with_local_worker(Some("studio".into()));
        assert!(finder.transcripts(&claims).is_empty(), "remote worker claims must not trigger local disk discovery");

        let since = (now_dt - time::Duration::hours(1)).format(&time::format_description::well_known::Rfc3339).unwrap();
        let until_ts = (now_dt + time::Duration::hours(1)).format(&time::format_description::well_known::Rfc3339).unwrap();
        let recap = crate::recap::recap(&mut core, &since, &until_ts, "Today").unwrap();
        assert_eq!(recap["usage"]["tokens"].as_i64(), Some(0), "Studio's local Codex transcript must NOT be attributed to remote worker docket: {}", recap["usage"]);

        // Now add a genuine local claim (`host: "local"`) on another docket in `shared_cwd`
        // and verify Studio STILL attributes its own local Codex transcript to that local docket.
        let local_docket = core.open(&Who::Owner, "Local studio codex run", json!({})).unwrap();
        core.append(
            &local_docket,
            "claim",
            &Who::Hub,
            None,
            json!({
                "source": "wheelhouse",
                "agent": {
                    "app": "codex",
                    "host": "local",
                    "block": "block:1",
                    "rex_session": "wheelhouse",
                    "pane": local_docket,
                    "cwd": shared_cwd.to_string_lossy(),
                }
            }),
        )
        .unwrap();
        let recap2 = crate::recap::recap(&mut core, &since, &until_ts, "Today").unwrap();
        assert_eq!(recap2["usage"]["tokens"].as_i64(), Some(5_500), "local Studio claim still counts local Codex tokens: {}", recap2["usage"]);
        let by_docket = recap2["usage"]["dockets"].as_array().unwrap();
        assert!(by_docket.iter().any(|d| d["id"] == local_docket && d["tokens"] == 5_500));
        assert!(!by_docket.iter().any(|d| d["id"] == remote_docket));
    }

    /// Control-plane admission rejects invalid/unbounded UsageReported batches
    /// and attempts owned by a different worker.
    #[test]
    fn admit_validates_bounds_and_worker_ownership_on_usage_reported() {
        let mut c = crate::hub::test_core();
        let now = crate::time::now_ms();
        let docket = c.open(&Who::Owner, "Telemetry validation", json!({})).unwrap();
        let w1 = WorkerId(crate::control::store::new_id());
        let w2 = WorkerId(crate::control::store::new_id());
        let run = RunId(crate::control::store::new_id());
        let attempt = AttemptRef { run, n: 1 };
        let spec = RunSpec {
            v: SPEC_VERSION,
            target: Target::Docket { docket: docket.clone() },
            role: RoleSpec { kind: RoleKind::Agent, instance: None, label: None, round: None },
            agent: AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
            prompt: None,
            workspace: WorkspaceSpec::Folder { path: "/tmp/w".into() },
            placement: Placement::Pin { worker: w1, requires: BTreeSet::new() },
            resources: Resources { slots: 1 },
            priority: Priority::Normal,
            title: None,
        };
        let spec_s = serde_json::to_string(&spec).unwrap();
        {
            let conn = c.store.conn_for_tests();
            for (w, lbl, key) in [(w1, "laptop", "k1"), (w2, "other", "k2")] {
                conn.execute(
                    "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, created_at, updated_at)
                     VALUES (?1, 'host', ?2, ?3, 1, 'active', '{}', ?4, ?4)",
                    rusqlite::params![w.hex(), lbl, key, now],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO exec_runs (run_id, docket, ordinal, role_kind, spec, spec_digest, policy, principal, origin, desired, status, revision, current_n, created_at, updated_at)
                 VALUES (?1, ?2, 1, 'agent', ?3, ?4, '{}', 'owner', 'api', 'run', 'running', 1, 1, ?5, ?5)",
                rusqlite::params![run.hex(), docket, spec_s, Digest::of(spec_s.as_bytes()).as_str(), now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO exec_attempts (run_id, n, worker_id, enrollment, phase, revision, activation, kind, offer_id, workspace_key, created_at, updated_at)
                 VALUES (?1, 1, ?2, 1, 'running', 1, 'required', 'remote', ?3, 'folder:/tmp/w', ?4, ?4)",
                rusqlite::params![run.hex(), w1.hex(), OfferId(crate::control::store::new_id()).hex(), now],
            )
            .unwrap();
        }
        let mk_ev = |seq: u64, rows: Vec<UsageRow>| {
            let bytes = serde_json::to_string(&EventBody::UsageReported { rows }).unwrap();
            WireEvent {
                stream: Stream::Attempt { attempt },
                seq,
                event: crate::execution::ids::EventId(crate::control::store::new_id()),
                lane: Lane::Telemetry,
                digest: Digest::of(bytes.as_bytes()),
                bytes,
            }
        };

        // Bad rows: negative tokens, write_1h > cache_write, too many rows (> 256).
        let bad_neg = mk_ev(
            1,
            vec![UsageRow { file: "claude:a.jsonl".into(), minute: 1700000040, provider: "anthropic".into(), model: "Opus 4.6".into(), tokens: [-1, 0, 0, 0], write_1h: 0 }],
        );
        let bad_1h = mk_ev(
            2,
            vec![UsageRow { file: "claude:a.jsonl".into(), minute: 1700000040, provider: "anthropic".into(), model: "Opus 4.6".into(), tokens: [10, 0, 5, 1], write_1h: 9 }],
        );
        let bad_many = mk_ev(
            3,
            (0..=MAX_USAGE_ROWS)
                .map(|i| UsageRow {
                    file: format!("claude:f{i}.jsonl"),
                    minute: 1700000040,
                    provider: "anthropic".into(),
                    model: "Opus 4.6".into(),
                    tokens: [1, 0, 0, 1],
                    write_1h: 0,
                })
                .collect(),
        );
        let good = mk_ev(
            4,
            vec![UsageRow { file: "claude:ok.jsonl".into(), minute: 1700000040, provider: "anthropic".into(), model: "Opus 4.6".into(), tokens: [100, 200, 50, 25], write_1h: 20 }],
        );

        // Wrong worker is dropped without writing usage.
        let res_other = crate::control::admit::batch(&mut c, &Principal::Worker { worker: w2, enrollment: 1 }, std::slice::from_ref(&good)).unwrap();
        assert_eq!(res_other.dropped.len(), 1);
        assert!(c.store.usage_between(1700000000, 1700000100).unwrap().is_empty());

        // Owning worker: bad events refused, good event admitted.
        let res = crate::control::admit::batch(&mut c, &Principal::Worker { worker: w1, enrollment: 1 }, &[bad_neg, bad_1h, bad_many, good]).unwrap();
        let refused_count = res.taken.iter().filter(|t| t.disposition == crate::control::admit::Disposition::Refused).count();
        assert_eq!(refused_count, 3, "all 3 invalid telemetry events must be refused: {:?}", res.taken);
        let kept = c.store.usage_between(1700000000, 1700000100).unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!((kept[0].docket.as_str(), kept[0].tokens, kept[0].write_1h), (docket.as_str(), [100, 200, 50, 25], 20));
    }
}
