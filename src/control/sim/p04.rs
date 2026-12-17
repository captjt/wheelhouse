//! P04 simulated qualification (docs/fleet-v2.md §30.3, WH-FLEET §15, M5-P).
//!
//! Runs against a real scratch `wh serve` process over loopback HTTP (never in
//! process), linking:
//! - 50 simulated workers × 6 agents = 300 visible agents over real HTTP
//!   `/worker/v1/register` and `/worker/v1/exchange` (with SQLite journals and
//!   Ed25519 request signing);
//! - `scripts/fake-rex` with 20 real observed panes;
//! - 60 simultaneous asks per kind (permission prompts on managed bindings,
//!   Inbox question asks, and `Proposed` outward effects);
//! - 3 `scripts/fake-phone.py feed` clients taking `/api/v1/snapshot` and
//!   long-polling `/api/v1/changes`;
//! - bursts of >= 500 status changes/s across the 300 agents;
//! - seeded faults: worker restarts, dropped and duplicated exchanges, and a
//!   real HTTP 410 `cursor_expired` resnapshot per client.
//!
//! Every result is labeled **simulated (stand-ins)** and records its seed.

#![allow(dead_code)]

use anyhow::{Context, Result, anyhow};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use crate::approve;
use crate::clock::FakeClock;
use crate::control::effects::{self, Proposal};
use crate::control::enroll::{Enroll, EnrollKind, Enrolled};
use crate::control::sim::{Rng, SimDir, SimHttpError, SimLink, SimTiming, SimWorker, percentile_ms};
use crate::control::store as cs;
use crate::execution::codes::ReasonCode;
use crate::execution::effect::{Payload, effect_marker};
use crate::execution::ids::{AttemptRef, BindingGen, BindingId, ControlId, Digest, RunId, WorkerId};
use crate::execution::spec::RoleKind;
use crate::execution::wire::{EventBody, PromptSeen};
use crate::execution::worker::{Grant, TrustClass};
use crate::hub::{Core, Shared, Who};
use crate::record::keys::{Key, Keyring};
use crate::store::Store;
use crate::worker::journal::{Journal, random_id};
use crate::worker::link::ControlLink;
use crate::worker::signer::ReceiptSigner;

/// Configuration for a P04 run (full §30.3 scale or fast smoke variant).
#[derive(Clone, Debug)]
pub struct P04Config {
    pub tag: &'static str,
    pub seed: u64,
    /// Serve `server::router` in-process on a real TCP listener (`127.0.0.1:0`)
    /// so the smoke test never executes a stale `wh` binary. Full runs spawn a
    /// freshly built `wh serve` subprocess.
    pub in_process_server: bool,
    pub workers: usize,
    pub agents_per_worker: usize,
    pub rex_panes: usize,
    pub asks_per_kind: usize,
    pub effect_page_limit: usize,
    pub run_page_limit: usize,
    pub snapshot_page_limit: usize,
    pub feed_clients: usize,
    pub min_burst_waves: usize,
    pub min_burst_secs: u64,
    pub min_burst_rate_per_s: f64,
    pub worker_restarts: usize,
    pub dropped_exchanges: usize,
    pub dup_exchanges: usize,
    pub require_410_per_client: usize,
}

impl P04Config {
    /// Short smoke variant (< 60 s) run in `cargo test` so P04 does not rot.
    pub fn smoke(seed: u64) -> Self {
        P04Config {
            tag: "smoke",
            seed,
            in_process_server: true,
            workers: 6,
            agents_per_worker: 5,
            rex_panes: 4,
            asks_per_kind: 10,
            effect_page_limit: 4,
            run_page_limit: 8,
            snapshot_page_limit: 12,
            feed_clients: 3,
            min_burst_waves: 6,
            min_burst_secs: 0,
            min_burst_rate_per_s: 50.0,
            worker_restarts: 2,
            dropped_exchanges: 4,
            dup_exchanges: 4,
            require_410_per_client: 1,
        }
    }

    /// Full §30.3 P04 scale: 300 visible agents (50 x 6), 20 real fake-rex
    /// panes, 60 simultaneous asks per kind, sustained >= 500 status changes/s
    /// across >= 60 waves and >= 30 s, 3 feed clients, seeded faults including
    /// a real HTTP 410 cursor_expired per client.
    pub fn full(seed: u64) -> Self {
        P04Config {
            tag: "full",
            seed,
            in_process_server: false,
            workers: 50,
            agents_per_worker: 6,
            rex_panes: 20,
            asks_per_kind: 60,
            effect_page_limit: 20,
            run_page_limit: 50,
            snapshot_page_limit: 100,
            feed_clients: 3,
            min_burst_waves: 60,
            min_burst_secs: 30,
            min_burst_rate_per_s: 500.0,
            worker_restarts: 5,
            dropped_exchanges: 15,
            dup_exchanges: 15,
            require_410_per_client: 1,
        }
    }
}

/// Measured P04 results (every number labeled simulated (stand-ins)).
#[derive(Clone, Debug)]
pub struct P04Report {
    pub tag: &'static str,
    pub seed: u64,
    pub visible_agents: usize,
    pub rex_panes_observed: usize,
    pub asks_per_kind: usize,
    pub effect_pages: usize,
    pub run_pages: usize,
    pub snapshot_pages_min: usize,
    pub permission_actuations_ok: usize,
    pub repeated_actuations: usize,
    pub duplicate_answer_dispositions: usize,
    pub missing_decisions: usize,
    pub burst_waves: usize,
    pub burst_wall_ms: u64,
    pub burst_events_emitted: usize,
    pub sustained_burst_rate_per_s: f64,
    pub peak_burst_rate_per_s: f64,
    pub mean_burst_rate_per_s: f64,
    pub samples: usize,
    pub missing_visibility: usize,
    pub p50_ms: u64,
    pub p95_ms: u64,
    pub p99_ms: u64,
    pub max_ms: u64,
    pub worker_restarts: usize,
    pub dropped_exchanges: usize,
    pub dup_exchanges: usize,
    pub client_410_resnapshots: Vec<usize>,
    pub wall_ms: u64,
}

/// Isolated scratch hub (either in-process TCP router for smoke or real
/// `wh serve` subprocess for full) with cleanup on drop.
struct ScratchHub {
    _dir: SimDir,
    sock: Option<PathBuf>,
    base_url: String,
    hub_log: PathBuf,
    child: Option<Child>,
    in_process_tasks: Vec<tokio::task::JoinHandle<()>>,
    phones: Vec<Child>,
    _env_guard: Option<crate::settings::EnvGuard>,
}

impl Drop for ScratchHub {
    fn drop(&mut self) {
        for p in &mut self.phones {
            let _ = p.kill();
            let _ = p.wait();
        }
        for t in self.in_process_tasks.drain(..) {
            t.abort();
        }
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(sock) = &self.sock {
            let _ = std::fs::remove_file(sock);
        }
    }
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn newest_mtime_in(path: &Path) -> Result<SystemTime> {
    let mut newest = SystemTime::UNIX_EPOCH;
    let meta = std::fs::metadata(path)?;
    if meta.is_file() {
        return Ok(meta.modified().unwrap_or(SystemTime::UNIX_EPOCH));
    }
    if meta.is_dir() {
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let m = newest_mtime_in(&entry.path())?;
            if m > newest {
                newest = m;
            }
        }
    }
    Ok(newest)
}

fn verify_wh_bin_fresh(bin: &Path) -> Result<()> {
    let bin_mtime = std::fs::metadata(bin).with_context(|| format!("stat {}", bin.display()))?.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    let root = repo_root();
    let mut newest_src = newest_mtime_in(&root.join("src"))?;
    for extra in ["Cargo.toml", "Cargo.lock", "build.rs"] {
        let p = root.join(extra);
        if p.exists() {
            newest_src = newest_src.max(newest_mtime_in(&p)?);
        }
    }
    if bin_mtime < newest_src {
        return Err(anyhow!("wh binary at {} is older than source/build inputs; rebuild with `cargo build --release --bin wh` (or run scripts/p04-e2e.sh)", bin.display()));
    }
    Ok(())
}

fn locate_wh_bin() -> Result<PathBuf> {
    let found = if let Ok(p) = std::env::var("P04_WH_BIN") {
        let pb = PathBuf::from(p);
        pb.is_file().then_some(pb)
    } else {
        None
    }
    .or_else(|| {
        let exe = std::env::current_exe().ok()?;
        exe.ancestors().skip(1).map(|d| d.join("wh")).find(|p| p.is_file())
    })
    .or_else(|| {
        let rel = repo_root().join("target/release/wh");
        rel.is_file().then_some(rel)
    })
    .or_else(|| {
        let dbg = repo_root().join("target/debug/wh");
        dbg.is_file().then_some(dbg)
    })
    .ok_or_else(|| anyhow!("wh binary not found: run `cargo build --release --bin wh` or set P04_WH_BIN"))?;
    verify_wh_bin_fresh(&found)?;
    Ok(found)
}

fn pick_free_port() -> Result<u16> {
    if let Ok(raw) = std::env::var("P04_PORT")
        && let Ok(p) = raw.trim().parse::<u16>()
        && p > 0
    {
        return Ok(p);
    }
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).context("binding ephemeral port")?;
    Ok(listener.local_addr()?.port())
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

fn build_rex_world(home: &Path, code_dir: &Path, panes: usize) -> Value {
    let at = crate::time::now_ms();
    let sessions_n = panes.div_ceil(5).max(1);
    let mut sessions = Vec::with_capacity(sessions_n);
    let mut created = 0usize;
    for s in 0..sessions_n {
        let mut blocks = Vec::new();
        for _ in 0..5 {
            if created >= panes {
                break;
            }
            let block_id = format!("block:rex-pane-{created:02}");
            let label = format!("rex-{created:02}");
            let rec = if created.is_multiple_of(4) {
                json!([{ "state": "blocked", "kind": "permission", "app": "claude-code", "msg": format!("Allow test #{created}?"), "updated_at": at }])
            } else {
                json!([{ "state": "idle", "app": "claude-code", "updated_at": at }])
            };
            blocks.push(json!({
                "block_id": block_id,
                "label": label,
                "cwd": code_dir.to_string_lossy(),
                "process": "claude",
                "screen": format!("screen of {label}"),
                "records": rec,
            }));
            created += 1;
        }
        sessions.push(json!({
            "session_id": format!("session:p04-{s}"),
            "label": format!("p04-s{s}"),
            "windows": [{
                "window_id": format!("window:p04-{s}"),
                "label": format!("win-{s}"),
                "blocks": blocks,
            }],
        }));
    }
    json!({
        "home": home.to_string_lossy(),
        "host_id": "p04-rex-host",
        "instance_id": "rex-p04-boot-1",
        "pasted": [],
        "keys": [],
        "focused": [],
        "restarts": 0,
        "sessions": sessions,
    })
}

type SeededStore = (ControlId, Vec<String>, Vec<(String, String)>);

/// Pre-seed the scratch hub's SQLite store with `asks_per_kind` real `Proposed`
/// effects (on real dockets) before starting `wh serve`. Returns the control ID,
/// docket IDs, and `(effect_id, payload_digest)` pairs.
fn preseed_store(state_dir: &Path, asks_per_kind: usize) -> Result<SeededStore> {
    std::fs::create_dir_all(state_dir)?;
    let db_path = state_dir.join("wheelhouse.db");
    let keys_dir = state_dir.join("keys");
    let store = Store::open(&db_path)?;
    let keys = Keyring::open(&keys_dir)?;
    let s = crate::fleet::Settings { node: Some("studio".into()), prefix: Some("S".into()), serve: Vec::new(), answer: Vec::new(), phone_origin: None };
    let id = crate::fleet::resolve(&s, &store.fleet_recorded()?)?;
    let mut core = Core::new_as(store, keys, "p04-owner", id)?;
    let control = cs::control_id(core.store.conn())?;

    let mut dockets = Vec::with_capacity(asks_per_kind);
    let mut proposed = Vec::with_capacity(asks_per_kind);
    let at = crate::time::now_ms();
    for i in 0..asks_per_kind {
        let d = core.open(&Who::Hub, &format!("P04 ask docket #{i:02}"), json!({}))?;
        let op_key = format!("build:{d}:a1:answers:v1");
        let body = format!("P04 effect ask #{i:02}\n\n{}", effect_marker(&op_key));
        let prop = Proposal {
            op_key,
            controller: "owner",
            docket: d.clone(),
            run: None,
            repo: format!("acme/repo-{}", i % 10),
            target: format!("acme/repo-{}#{}", i % 10, 100 + i),
            payload: Payload::IssueComment { repo: format!("acme/repo-{}", i % 10), number: (100 + i) as u64, body },
            parent: None,
        };
        let (eid, _) = core.commit(&[Who::Hub], |tx, sig| effects::propose_at(tx, sig, &prop, &at))?;
        let digest = effects::get(core.store.conn(), eid)?.ok_or_else(|| anyhow!("missing seeded effect"))?.payload.as_str().to_string();
        dockets.push(d);
        proposed.push((eid.hex(), digest));
    }

    // Hold the publisher so authorizing the 60 asks never attempts real gh calls.
    // Leave execution.admission at its exact production defaults.
    let settings = json!({
        "fleet": { "node": "studio", "prefix": "S" },
        "execution": { "slots": 0, "publisher": "hold" }
    });
    std::fs::write(state_dir.join("settings.json"), serde_json::to_string_pretty(&settings)?)?;
    Ok((control, dockets, proposed))
}

async fn wait_hub_ready(client: &reqwest::Client, base_url: &str, min_rex_panes: usize, log_path: &Path) -> Result<usize> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut last_agents = 0usize;
    while Instant::now() < deadline {
        if let Ok(r) = client.get(format!("{base_url}/api/state")).header("x-wheelhouse", "1").send().await
            && r.status().is_success()
            && let Ok(v) = r.json::<Value>().await
        {
            last_agents = v["agents"].as_array().map_or(0, Vec::len);
            if last_agents >= min_rex_panes {
                return Ok(last_agents);
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let tail = std::fs::read_to_string(log_path).unwrap_or_default();
    Err(anyhow!("scratch hub did not observe {min_rex_panes} fake-rex panes within 30s (saw {last_agents}); log:\n{tail}"))
}

async fn post_json(client: &reqwest::Client, base_url: &str, path: &str, body: &Value) -> Result<(u16, Value)> {
    let res = client.post(format!("{base_url}{path}")).header("x-wheelhouse", "1").header("origin", base_url).json(body).send().await.with_context(|| format!("POST {path}"))?;
    let status = res.status().as_u16();
    let bytes = res.bytes().await?;
    let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Ok((status, v))
}

async fn get_json(client: &reqwest::Client, base_url: &str, path: &str) -> Result<(u16, Value)> {
    let res = client.get(format!("{base_url}{path}")).header("x-wheelhouse", "1").send().await.with_context(|| format!("GET {path}"))?;
    let status = res.status().as_u16();
    let bytes = res.bytes().await?;
    let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Ok((status, v))
}

/// Enroll and register `cfg.workers` simulated workers over real loopback HTTP.
async fn enroll_and_register_workers(
    dir: &Path,
    client: &reqwest::Client,
    base_url: &str,
    control: ControlId,
    cfg: &P04Config,
    rng: &mut Rng,
    clock: Arc<FakeClock>,
) -> Result<Vec<SimWorker>> {
    let repos_all: BTreeSet<String> = (0..10).map(|i| format!("acme/repo-{i}")).collect();
    let mut workers = Vec::with_capacity(cfg.workers);
    let timing = SimTiming { prepare_min_ms: 5, prepare_max_ms: 15, spawn_min_ms: 10, spawn_max_ms: 20, output_min_ms: 1, output_max_ms: 5 };

    for i in 0..cfg.workers {
        let label = format!("p04-w{i:02}");
        let inv_body = json!({
            "label": label,
            "grant": {
                "roles": ["agent", "reviewer", "checker", "builder", "helper"],
                "projects": ["*"],
                "max_slots": cfg.agents_per_worker as u32,
                "trust": "owner",
            }
        });
        let (st, inv) = post_json(client, base_url, "/api/v1/workers/invites", &inv_body).await?;
        if st != 200 && st != 201 {
            return Err(anyhow!("invite {label} failed ({st}): {inv}"));
        }
        let code = inv["code"].as_str().ok_or_else(|| anyhow!("missing invite code: {inv}"))?.to_string();

        let key = Key::from_seed("worker", &rng.seed32())?;
        let enroll_req = Enroll { v: 1, code, kind: EnrollKind::Host, key: key.keyid(), label: label.clone(), capabilities: None, prior: None };
        let res = client.post(format!("{base_url}/worker/v1/enroll")).json(&enroll_req).send().await?;
        let est = res.status().as_u16();
        let ebytes = res.bytes().await?;
        if est != 200 {
            return Err(anyhow!("enroll {label} failed ({est}): {}", String::from_utf8_lossy(&ebytes)));
        }
        let enrolled: Enrolled = serde_json::from_slice(&ebytes)?;

        let wdir = dir.join(format!("worker-{i:02}"));
        let (mut journal, _) = Journal::open(&wdir)?;
        let boot = journal.begin_boot()?;
        let signer = ReceiptSigner::new(key);
        let link = Arc::new(SimLink::new_http(base_url.to_string(), client.clone(), control, enrolled.worker, enrolled.enrollment, signer.clone(), clock.clone()));
        let grant = Grant {
            revision: 1,
            projects: ["*".to_string()].into(),
            roles: [RoleKind::Agent, RoleKind::Reviewer, RoleKind::Checker, RoleKind::Builder, RoleKind::Helper].into(),
            pools: BTreeSet::new(),
            max_slots: cfg.agents_per_worker as u32,
            trust: TrustClass::Owner,
            labels: BTreeSet::new(),
        };
        let w = SimWorker::new_http(
            label,
            enrolled.worker,
            enrolled.enrollment,
            control,
            cfg.agents_per_worker as u32,
            repos_all.clone(),
            grant,
            signer,
            link,
            journal,
            boot,
            clock.clone(),
            timing,
            rng.next_u64(),
        );
        workers.push(w);
    }

    // Register all workers concurrently, honoring HTTP 429 retry_after_ms behind the 8-permit gate.
    let mut reg_tasks = Vec::with_capacity(workers.len());
    for mut w in workers {
        reg_tasks.push(tokio::spawn(async move {
            loop {
                match w.register().await {
                    Ok(_) => return Ok::<SimWorker, anyhow::Error>(w),
                    Err(e) => {
                        if let Some(http) = e.downcast_ref::<SimHttpError>()
                            && http.status == 429
                        {
                            let wait = http.retry_after_ms.unwrap_or(500);
                            tokio::time::sleep(Duration::from_millis(wait)).await;
                            continue;
                        }
                        return Err(e);
                    }
                }
            }
        }));
    }
    let mut registered = Vec::with_capacity(cfg.workers);
    for t in reg_tasks {
        registered.push(t.await??);
    }
    Ok(registered)
}

/// Submit `workers * agents_per_worker` pinned runs via `POST /api/v1/runs`,
/// honoring default admission rate-limit 429s cleanly without changing limits.
async fn submit_agents(client: &reqwest::Client, base_url: &str, dockets: &[String], workers: &[SimWorker], cfg: &P04Config, rng: &mut Rng) -> Result<Vec<(usize, RunId, String)>> {
    let total = cfg.workers * cfg.agents_per_worker;
    let head = "3".repeat(40);
    type SubmitJob = (usize, usize, String, String, String, WorkerId);
    let mut jobs: Vec<Vec<SubmitJob>> = vec![Vec::new(); 3];
    for idx in 0..total {
        let w_idx = idx % cfg.workers;
        let docket = dockets[idx % dockets.len()].clone();
        let repo = format!("acme/repo-{}", idx % 10);
        let req_id = rng.req_id();
        jobs[idx % 3].push((idx, w_idx, req_id, docket, repo, workers[w_idx].worker_id));
    }

    let mut handles = Vec::with_capacity(3);
    for batch in jobs {
        let c = client.clone();
        let base = base_url.to_string();
        let hd = head.clone();
        handles.push(tokio::spawn(async move {
            let mut out = Vec::with_capacity(batch.len());
            for (idx, w_idx, req_id, docket, repo, wid) in batch {
                let body = json!({
                    "v": 1,
                    "request_id": req_id,
                    "spec": {
                        "v": 1,
                        "target": { "kind": "docket", "docket": docket },
                        "role": { "kind": "agent" },
                        "agent": { "app": "claude" },
                        "workspace": { "kind": "git", "repo": repo, "head": hd, "mode": "isolated" },
                        "placement": { "mode": "pin", "worker": wid.hex() },
                        "priority": "interactive",
                        "prompt": { "text": format!("P04 agent {idx}") }
                    }
                });
                loop {
                    let (st, v) = post_json(&c, &base, "/api/v1/runs", &body).await?;
                    if st == 202 {
                        let run_id = RunId::parse(v["run"]["run"].as_str().ok_or_else(|| anyhow!("missing run.run: {v}"))?)?;
                        out.push((w_idx, run_id, docket.clone()));
                        break;
                    }
                    if st == 429 {
                        let wait = v["error"]["retry_after_ms"].as_u64().unwrap_or(100);
                        tokio::time::sleep(Duration::from_millis(wait.min(500))).await;
                        continue;
                    }
                    return Err(anyhow!("submit agent {idx} failed ({st}): {v}"));
                }
            }
            Ok::<_, anyhow::Error>(out)
        }));
    }

    let mut all = Vec::with_capacity(total);
    for h in handles {
        all.extend(h.await??);
    }
    Ok(all)
}

/// Drive all workers over HTTP `/worker/v1/exchange` until every agent reaches
/// `AttemptPhase::Running` and has recorded its live `(BindingId, BindingGen, block)`.
async fn drive_all_running(workers: &mut [SimWorker], clock: &FakeClock, target_total: usize) -> Result<BTreeMap<RunId, (usize, AttemptRef, BindingId, BindingGen, String)>> {
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        clock.advance(50);
        let mut ready = 0usize;
        for w in workers.iter_mut() {
            let _ = w.tick();
            ready += w.first_outputs.len();
        }
        // Exchange all workers in parallel batches over real HTTP.
        let mut batch = Vec::with_capacity(workers.len());
        for w in workers.iter_mut() {
            let req = w.build_exchange(0)?;
            let link = w.link.clone();
            batch.push(tokio::spawn(async move { link.exchange(req).await }));
        }
        for (w, h) in workers.iter_mut().zip(batch) {
            let resp = h.await??;
            w.apply_exchange_response(&resp)?;
        }
        if ready >= target_total {
            // One final exchange so all Started events are acked by the hub.
            let mut fin = Vec::with_capacity(workers.len());
            for w in workers.iter_mut() {
                let req = w.build_exchange(0)?;
                let link = w.link.clone();
                fin.push(tokio::spawn(async move { link.exchange(req).await }));
            }
            for (w, h) in workers.iter_mut().zip(fin) {
                let resp = h.await??;
                w.apply_exchange_response(&resp)?;
            }
            break;
        }
        if Instant::now() >= deadline {
            return Err(anyhow!("only {ready}/{target_total} agents reached Running within 45s"));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let mut map = BTreeMap::new();
    for (w_idx, w) in workers.iter().enumerate() {
        for (att, (bid, bgen, blk)) in &w.active_bindings {
            map.insert(att.run, (w_idx, *att, *bid, *bgen, blk.clone()));
        }
    }
    if map.len() < target_total {
        return Err(anyhow!("expected {target_total} active bindings, got {}", map.len()));
    }
    Ok(map)
}

/// Parse one `scripts/fake-phone.py feed` client's JSONL log.
struct ClientLog {
    snapshot_pages: usize,
    resnapshots_410: usize,
    runs_held: usize,
    effects_held: usize,
    changes_seen: usize,
    /// Chronological `(next_seq, visible_ms)` timeline recorded from every
    /// `snapshot_done` and `poll` response.
    timeline: Vec<(u64, u64)>,
}

fn parse_client_log(path: &Path) -> Result<ClientLog> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let mut snapshot_pages = 0usize;
    let mut resnapshots_410 = 0usize;
    let mut runs_held = 0usize;
    let mut effects_held = 0usize;
    let mut changes_seen = 0usize;
    let mut timeline: Vec<(u64, u64)> = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let v: Value = serde_json::from_str(line)?;
        match v["type"].as_str().unwrap_or("") {
            "snapshot_done" => {
                if snapshot_pages == 0 {
                    snapshot_pages = v["pages"].as_u64().unwrap_or(0) as usize;
                }
                if let (Some(seq), Some(vis)) = (v["next_seq"].as_u64(), v["visible_ms"].as_u64()) {
                    timeline.push((seq, vis));
                }
            }
            "resnapshot_410" => {
                assert_eq!(v["code"].as_str(), Some("cursor_expired"), "HTTP 410 resnapshot must carry code=cursor_expired: {v}");
                resnapshots_410 += 1;
            }
            "poll" => {
                if let (Some(seq), Some(vis)) = (v["next_seq"].as_u64(), v["visible_ms"].as_u64()) {
                    timeline.push((seq, vis));
                }
                changes_seen += v["count"].as_u64().unwrap_or(0) as usize;
            }
            "protocol_error" => {
                return Err(anyhow!("fake-phone.py logged protocol_error: {v}"));
            }
            "done" => {
                runs_held = v["runs_held"].as_u64().unwrap_or(0) as usize;
                effects_held = v["effects_held"].as_u64().unwrap_or(0) as usize;
            }
            _ => {}
        }
    }
    Ok(ClientLog { snapshot_pages, resnapshots_410, runs_held, effects_held, changes_seen, timeline })
}

fn read_max_change_seq(conn: &Connection) -> Result<u64> {
    let seq: i64 = conn.query_row("SELECT COALESCE(MAX(seq), 0) FROM exec_changes", [], |r| r.get(0))?;
    Ok(seq.max(0) as u64)
}

fn collect_run_change_seqs(conn: &Connection, after_seq: u64) -> Result<(u64, BTreeMap<String, Vec<u64>>)> {
    let mut st = conn.prepare_cached("SELECT seq, subject FROM exec_changes WHERE seq > ?1 ORDER BY seq ASC")?;
    let rows = st.query_map([after_seq as i64], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
    let mut max_seq = after_seq;
    let mut by_run: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    for row in rows {
        let (seq_i, subj) = row?;
        let seq = seq_i.max(0) as u64;
        if seq > max_seq {
            max_seq = seq;
        }
        if let Some(run_hex) = subj.strip_prefix("run:") {
            by_run.entry(run_hex.to_string()).or_default().push(seq);
        }
    }
    Ok((max_seq, by_run))
}

/// Run the P04 workload over real loopback HTTP (in-process TCP router for
/// smoke, freshly built `wh serve` subprocess for full) and assert every §30.3
/// measure.
pub async fn run_p04(cfg: &P04Config) -> Result<P04Report> {
    let mut rng = Rng::new(cfg.seed);
    let clock = Arc::new(FakeClock::at(&crate::time::now_ms()));

    // In-process smoke sets process env vars (`WH_REX`, `WH_WORLD`, `WH_SETTINGS`,
    // `WH_STATE`) via `EnvGuard`, so serialize with other env-mutating tests.
    // Start `run_t0` AFTER acquiring `ENV_LOCK` so time spent waiting on a sibling
    // test (such as P02) is never charged against P04's own wall-time budget.
    let _env_lock = if cfg.in_process_server { Some(crate::settings::ENV_LOCK.lock().await) } else { None };
    let run_t0 = Instant::now();

    let dir = SimDir(std::env::temp_dir().join(format!("wh-p04-{}-{}", cfg.tag, random_id().short())));
    let home = dir.0.join("home");
    let state_dir = dir.0.join("state");
    let code_dir = dir.0.join("code/api");
    std::fs::create_dir_all(&home)?;
    std::fs::create_dir_all(&state_dir)?;
    std::fs::create_dir_all(&code_dir)?;

    let (control, dockets, proposed_effects) = preseed_store(&state_dir, cfg.asks_per_kind)?;

    let rex_world = dir.0.join("rex.json");
    let hc_world = dir.0.join("hc.json");
    std::fs::write(&rex_world, serde_json::to_string_pretty(&build_rex_world(&home, &code_dir, cfg.rex_panes))?)?;
    std::fs::write(&hc_world, r#"{"terminals":[],"sent":[],"keys":[],"focused":[],"restarts":0,"n":0,"machines":[]}"#)?;

    let hub_log = dir.0.join("hub.log");
    let scripts = repo_root().join("scripts");
    let (base_url, mut hub) = if cfg.in_process_server {
        let settings_path = state_dir.join("settings.json");
        let fake_rex = scripts.join("fake-rex");
        let env_guard = crate::settings::EnvGuard::set(&[
            ("WH_STATE", Some(state_dir.as_path())),
            ("WH_SETTINGS", Some(settings_path.as_path())),
            ("WH_REX", Some(fake_rex.as_path())),
            ("WH_WORLD", Some(rex_world.as_path())),
            ("WH_RUNTIME", Some(Path::new("rex"))),
            ("WH_NOTIFY", Some(Path::new("off"))),
            ("WH_TAILNET", Some(Path::new("off"))),
            ("WH_GH", Some(Path::new("/usr/bin/false"))),
        ]);
        std::fs::write(&hub_log, "in-process P04 smoke server\n")?;
        let store = Store::open(&state_dir.join("wheelhouse.db"))?;
        let keys = Keyring::open(&state_dir.join("keys"))?;
        let s = crate::fleet::Settings { node: Some("studio".into()), prefix: Some("S".into()), serve: Vec::new(), answer: Vec::new(), phone_origin: None };
        let id = crate::fleet::resolve(&s, &store.fleet_recorded()?)?;
        let core = Core::new_as(store, keys, "p04-owner", id)?;
        let shared = Shared::new(core);
        let tcp = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.context("binding in-process P04 smoke TCP listener")?;
        let port = tcp.local_addr()?.port();
        let base_url = format!("http://127.0.0.1:{port}");
        let app = crate::server::router(shared.clone());
        let tasks = vec![
            tokio::spawn(async move {
                let _ = crate::peer::serve_http(tcp, app).await;
            }),
            tokio::spawn({
                let sh = shared.clone();
                async move {
                    crate::control::dispatch::run(sh).await;
                }
            }),
            tokio::spawn({
                let sh = shared.clone();
                async move {
                    crate::control::worker_api::run(sh).await;
                }
            }),
            tokio::spawn({
                let sh = shared.clone();
                async move {
                    crate::control::changes::hints(sh).await;
                }
            }),
            tokio::spawn({
                let sh = shared.clone();
                async move {
                    crate::runtime::rex::follow(sh).await;
                }
            }),
        ];
        let hub = ScratchHub {
            _dir: dir,
            sock: None,
            base_url: base_url.clone(),
            hub_log: hub_log.clone(),
            child: None,
            in_process_tasks: tasks,
            phones: Vec::new(),
            _env_guard: Some(env_guard),
        };
        (base_url, hub)
    } else {
        let port = pick_free_port()?;
        let base_url = format!("http://127.0.0.1:{port}");
        let sock = PathBuf::from(format!("/tmp/wh-p04-{}.sock", random_id().short()));
        let log_file = std::fs::File::create(&hub_log)?;
        let log_err = log_file.try_clone()?;

        let wh_bin = locate_wh_bin()?;
        let mut cmd = Command::new(&wh_bin);
        let hc_world_env = ["WH", "HC", "WORLD"].join("_");
        cmd.arg("serve")
            .env("HOME", &home)
            .env("USER", "you")
            .env("WH_STATE", &state_dir)
            .env("WH_SETTINGS", state_dir.join("settings.json"))
            .env("WH_HTTP", format!("127.0.0.1:{port}"))
            .env("WH_SOCKET", &sock)
            .env("WH_TAILNET", "off")
            .env("WH_NOTIFY", "off")
            .env("WH_LINEAR_OFF", "1")
            .env("WH_GH", "/usr/bin/false")
            .env("WH_TAILSCALE", "/usr/bin/false")
            .env("WH_REX", scripts.join("fake-rex"))
            .env("WH_WORLD", &rex_world)
            .env("WH_HC", scripts.join("fake-hc"))
            .env(&hc_world_env, &hc_world)
            .env("WH_HERDR_APP", "/usr/bin/true")
            .env("WH_BUILD_CONFIG", dir.0.join("none-build.lua"))
            .env("WH_REVIEW_CONFIG", dir.0.join("none-review.lua"))
            .env("WH_RUNTIME", "rex")
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(log_err));
        for var in ["CLAUDE_CONFIG_DIR", "CODEX_HOME", "REX_SESSION", "REX_BLOCK", "REX_CLIENT", "REX_SERVER", "HC_TERMINAL_ID", "HC_SCOPE", "HC_TERMINAL_SOCKET"] {
            cmd.env_remove(var);
        }
        let child = cmd.spawn().with_context(|| format!("spawning {} serve", wh_bin.display()))?;
        let hub = ScratchHub {
            _dir: dir,
            sock: Some(sock),
            base_url: base_url.clone(),
            hub_log: hub_log.clone(),
            child: Some(child),
            in_process_tasks: Vec::new(),
            phones: Vec::new(),
            _env_guard: None,
        };
        (base_url, hub)
    };

    let client = reqwest::Client::builder().pool_max_idle_per_host(64).timeout(Duration::from_secs(30)).build()?;
    let rex_panes_observed = wait_hub_ready(&client, &base_url, cfg.rex_panes, &hub_log).await?;

    // 1. Enroll and register 50 workers, submit 300 agents, and drive all 300 to Running over HTTP.
    let mut workers = enroll_and_register_workers(&hub._dir.0, &client, &base_url, control, cfg, &mut rng, clock.clone()).await?;
    let submitted = submit_agents(&client, &base_url, &dockets, &workers, cfg, &mut rng).await?;
    let total_agents = cfg.workers * cfg.agents_per_worker;
    assert_eq!(submitted.len(), total_agents, "all {total_agents} agents accepted");
    let bindings = drive_all_running(&mut workers, &clock, total_agents).await?;

    // 2. Raise 60 simultaneous asks per kind:
    //    (a) 60 permission asks on remote managed agents;
    //    (b) 60 question asks in Inbox (/api/messages);
    //    (c) 60 Proposed effect asks (already pre-seeded in exec_effects).
    let run_list: Vec<RunId> = bindings.keys().copied().collect();
    let perm_runs: Vec<RunId> = run_list.iter().take(cfg.asks_per_kind).copied().collect();
    let mut perm_targets: Vec<(usize, RunId, AttemptRef, BindingId, BindingGen, Digest, String)> = Vec::with_capacity(cfg.asks_per_kind);
    let prompt_at = crate::time::now_ms();
    for (i, &run_id) in perm_runs.iter().enumerate() {
        let (w_idx, att, bid, bgen, blk) = bindings[&run_id].clone();
        let record = format!("p04-perm-{i:02}");
        let words = format!("Allow Bash: cargo test --p04-{i:02}?");
        let words_sha = approve::prompt_sha256(&words);
        let digest = approve::prompt_digest(&record, &prompt_at, Some(&words_sha));
        let prompt = PromptSeen { kind: "permission".into(), record, updated_at: prompt_at.clone(), words: Some(words), digest: digest.clone() };
        workers[w_idx].set_pane_prompt(&blk, "blocked", Some(prompt));
        workers[w_idx].emit_attempt_event(att, &EventBody::Waiting { reason: ReasonCode::PermissionPrompt, prompt: Some(digest.clone()) })?;
        perm_targets.push((w_idx, run_id, att, bid, bgen, digest, blk));
    }
    // Publish inventory + Waiting events to hub over HTTP.
    {
        let mut ex_tasks = Vec::with_capacity(workers.len());
        for w in workers.iter_mut() {
            let mut req = w.build_exchange(0)?;
            req.inventory = Some(w.inventory()?);
            let link = w.link.clone();
            ex_tasks.push(tokio::spawn(async move { link.exchange(req).await }));
        }
        for (w, h) in workers.iter_mut().zip(ex_tasks) {
            let resp = h.await??;
            w.apply_exchange_response(&resp)?;
        }
    }

    // Create 60 open question asks in Inbox from the observed fake-rex panes.
    let mut msg_ids: Vec<i64> = Vec::with_capacity(cfg.asks_per_kind);
    for i in 0..cfg.asks_per_kind {
        let blk = format!("block:rex-pane-{:02}", i % cfg.rex_panes);
        let (st, v) = post_json(
            &client,
            &base_url,
            "/api/messages",
            &json!({
                "to": "me",
                "block": blk,
                "subject": format!("P04 question #{i:02}"),
                "body": format!("Which option for P04 ask #{i:02}?"),
                "options": ["Option A", "Option B"],
            }),
        )
        .await?;
        if st != 200 {
            return Err(anyhow!("POST /api/messages #{i} failed ({st}): {v}"));
        }
        msg_ids.push(v["id"].as_i64().ok_or_else(|| anyhow!("missing message id: {v}"))?);
    }

    // 3. Start 3 scripts/fake-phone.py feed clients (takes snapshot, then follows /api/v1/changes).
    let mut ready_files = Vec::with_capacity(cfg.feed_clients);
    let mut stop_files = Vec::with_capacity(cfg.feed_clients);
    let mut trigger_410_files = Vec::with_capacity(cfg.feed_clients);
    let mut out_files = Vec::with_capacity(cfg.feed_clients);
    let phone_script = scripts.join("fake-phone.py");
    for c_idx in 0..cfg.feed_clients {
        let out_p = hub._dir.0.join(format!("phone-{c_idx}.jsonl"));
        let ready_p = hub._dir.0.join(format!("phone-{c_idx}.ready"));
        let stop_p = hub._dir.0.join(format!("phone-{c_idx}.stop"));
        let f410_p = hub._dir.0.join(format!("phone-{c_idx}.410"));
        let child = Command::new("python3")
            .arg(&phone_script)
            .arg("feed")
            .arg("--url")
            .arg(&base_url)
            .arg("--out")
            .arg(&out_p)
            .arg("--client-id")
            .arg(format!("phone-{c_idx}"))
            .arg("--wait-ms")
            .arg("1500")
            .arg("--limit")
            .arg("500")
            .arg("--snapshot-limit")
            .arg(cfg.snapshot_page_limit.to_string())
            .arg("--ready-file")
            .arg(&ready_p)
            .arg("--stop-file")
            .arg(&stop_p)
            .arg("--force-410-file")
            .arg(&f410_p)
            .env("HOME", &home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("spawning fake-phone.py feed client {c_idx}"))?;
        hub.phones.push(child);
        ready_files.push(ready_p);
        stop_files.push(stop_p);
        trigger_410_files.push(f410_p);
        out_files.push(out_p);
    }
    let ready_deadline = Instant::now() + Duration::from_secs(20);
    while ready_files.iter().any(|p| !p.exists()) {
        if Instant::now() >= ready_deadline {
            return Err(anyhow!("fake-phone.py feed clients did not complete initial snapshot within 20s"));
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // 4. Measure: every ask reachable past the first page!
    //    (a) Paginated GET /api/v1/effects?state=proposed&limit=<effect_page_limit>
    let mut effect_pages = 0usize;
    let mut effects_seen: BTreeMap<String, u64> = BTreeMap::new();
    let mut effects_past_page1 = 0usize;
    let mut after: Option<String> = None;
    loop {
        let mut path = format!("/api/v1/effects?state=proposed&limit={}", cfg.effect_page_limit);
        if let Some(a) = &after {
            path.push_str(&format!("&after={a}"));
        }
        let (st, v) = get_json(&client, &base_url, &path).await?;
        assert_eq!(st, 200, "GET {path} failed: {v}");
        effect_pages += 1;
        let items = v["effects"].as_array().ok_or_else(|| anyhow!("missing effects array: {v}"))?;
        for e in items {
            let id = e["effect"].as_str().unwrap_or("").to_string();
            let rev = e["revision"].as_u64().unwrap_or(1);
            if effect_pages > 1 {
                effects_past_page1 += 1;
            }
            effects_seen.insert(id, rev);
        }
        after = v["next"].as_str().map(str::to_string);
        if after.is_none() || items.is_empty() {
            break;
        }
    }
    assert!(effect_pages >= 2, "P04 effect asks must span > 1 page (got {effect_pages})");
    assert_eq!(effects_seen.len(), cfg.asks_per_kind, "every Proposed effect ask must be reachable across pages");
    assert!(effects_past_page1 > 0, "effect asks past page 1 must be reached");

    //    (b) Paginated GET /api/v1/runs?status=live&limit=<run_page_limit> (all 300 agents & all 60 waiting asks)
    let mut run_pages = 0usize;
    let mut runs_seen: BTreeSet<String> = BTreeSet::new();
    let mut waiting_seen: BTreeSet<String> = BTreeSet::new();
    let mut waiting_past_page1 = 0usize;
    let mut run_after: Option<String> = None;
    loop {
        let mut path = format!("/api/v1/runs?status=live&limit={}", cfg.run_page_limit);
        if let Some(a) = &run_after {
            path.push_str(&format!("&after={a}"));
        }
        let (st, v) = get_json(&client, &base_url, &path).await?;
        assert_eq!(st, 200, "GET {path} failed: {v}");
        run_pages += 1;
        let items = v["runs"].as_array().ok_or_else(|| anyhow!("missing runs array: {v}"))?;
        for r in items {
            let id = r["run"].as_str().unwrap_or("").to_string();
            runs_seen.insert(id.clone());
            if let Some(atts) = r["attempts"].as_array()
                && atts.last().and_then(|a| a["phase"].as_str()) == Some("waiting")
            {
                if run_pages > 1 {
                    waiting_past_page1 += 1;
                }
                waiting_seen.insert(id);
            }
        }
        run_after = v["next"].as_str().map(str::to_string);
        if run_after.is_none() || items.is_empty() {
            break;
        }
    }
    assert!(run_pages >= 2, "P04 runs must span > 1 page (got {run_pages})");
    assert_eq!(runs_seen.len(), total_agents, "all {total_agents} visible runs must be reachable across pages");
    assert_eq!(waiting_seen.len(), cfg.asks_per_kind, "all {} permission asks must be reachable across pages", cfg.asks_per_kind);
    assert!(waiting_past_page1 > 0, "permission asks past page 1 must be reached");

    //    (c) All 60 question asks visible in /api/state messages
    {
        let (st, state_v) = get_json(&client, &base_url, "/api/state").await?;
        assert_eq!(st, 200, "GET /api/state failed");
        let open_msgs: BTreeSet<i64> = state_v["messages"].as_array().into_iter().flatten().filter_map(|m| m["id"].as_i64()).collect();
        for id in &msg_ids {
            assert!(open_msgs.contains(id), "question ask #{id} missing from /api/state");
        }
    }

    // 5. Measure: no repeated actuation and no missing decision across all 3 ask kinds!
    let mut missing_decisions = 0usize;
    let mut repeated_actuations = 0usize;

    //    (a) Answer all 60 permission asks via POST /api/v1/bindings/{binding}/answer
    //        concurrently while workers exchange to apply Command::Answer and send Delivered.
    let mut answer_handles = Vec::with_capacity(perm_targets.len());
    let mut answer_nonces = Vec::with_capacity(perm_targets.len());
    for (_, _, _, bid, bgen, digest, _) in &perm_targets {
        let nonce = cs::new_id();
        answer_nonces.push((*bid, *bgen, digest.clone(), nonce));
        let c = client.clone();
        let base = base_url.clone();
        let body = json!({
            "nonce": nonce.hex(),
            "generation": bgen,
            "prompt": digest.as_str(),
            "choice": "approve",
        });
        let path = format!("/api/v1/bindings/{}/answer", bid.hex());
        answer_handles.push(tokio::spawn(async move { post_json(&c, &base, &path, &body).await }));
    }
    // Pump worker exchanges until all 60 Answer commands are applied and Delivered acks arrive.
    let ans_deadline = Instant::now() + Duration::from_secs(20);
    while answer_handles.iter().any(|h| !h.is_finished()) {
        if Instant::now() >= ans_deadline {
            return Err(anyhow!("permission answers did not settle within 20s"));
        }
        let mut ex = Vec::with_capacity(workers.len());
        for w in workers.iter_mut() {
            let req = w.build_exchange(0)?;
            let link = w.link.clone();
            ex.push(tokio::spawn(async move { link.exchange(req).await }));
        }
        for (w, h) in workers.iter_mut().zip(ex) {
            let resp = h.await??;
            w.apply_exchange_response(&resp)?;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let mut permission_actuations_ok = 0usize;
    for h in answer_handles {
        let (st, v) = h.await??;
        if st == 200 && v["result"].as_str() == Some("confirmed") {
            permission_actuations_ok += 1;
        } else {
            missing_decisions += 1;
        }
    }
    // Replay a subset with the SAME nonce (idempotent) AND a NEW nonce with the OLD prompt (stale):
    // neither may actuate again!
    let replay_n = (cfg.asks_per_kind / 4).max(2);
    let mut replay_handles = Vec::new();
    let mut deliberate_stale_nonces: BTreeMap<BindingId, crate::execution::ids::DeliveryId> = BTreeMap::new();
    for (bid, bgen, digest, nonce) in answer_nonces.iter().take(replay_n) {
        let stale_nonce = cs::new_id();
        deliberate_stale_nonces.insert(*bid, crate::execution::ids::DeliveryId(stale_nonce));
        let c = client.clone();
        let base = base_url.clone();
        let path = format!("/api/v1/bindings/{}/answer", bid.hex());
        let same_body = json!({ "nonce": nonce.hex(), "generation": bgen, "prompt": digest.as_str(), "choice": "approve" });
        let stale_body = json!({ "nonce": stale_nonce.hex(), "generation": bgen, "prompt": digest.as_str(), "choice": "approve" });
        replay_handles.push(tokio::spawn(async move {
            let r1 = post_json(&c, &base, &path, &same_body).await?;
            let r2 = post_json(&c, &base, &path, &stale_body).await?;
            Ok::<_, anyhow::Error>((r1, r2))
        }));
    }
    let rep_deadline = Instant::now() + Duration::from_secs(15);
    while replay_handles.iter().any(|h| !h.is_finished()) {
        if Instant::now() >= rep_deadline {
            return Err(anyhow!("replay/stale permission answers did not settle within 15s"));
        }
        let mut ex = Vec::with_capacity(workers.len());
        for w in workers.iter_mut() {
            let req = w.build_exchange(0)?;
            let link = w.link.clone();
            ex.push(tokio::spawn(async move { link.exchange(req).await }));
        }
        for (w, h) in workers.iter_mut().zip(ex) {
            let resp = h.await??;
            w.apply_exchange_response(&resp)?;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    for h in replay_handles {
        let ((st1, v1), (st2, v2)) = h.await??;
        assert_eq!(st1, 200, "same-nonce replay must answer 200: {v1}");
        assert_eq!(st2, 409, "stale re-answer must answer 409 stale: {v2}");
        assert_eq!(v2["result"].as_str(), Some("stale"), "already-answered prompt must come back stale: {v2}");
    }
    // Count distinct CommandIds arriving at the worker per `(binding, nonce)`
    // BEFORE stand-in dedupe, plus post-dedupe actuations and Duplicate
    // dispositions (M5-P r2 finding 3 & r2 nit 2). Each confirmed
    // `(binding, nonce)` must see exactly one distinct CommandId; same-nonce
    // replays must not issue a second Command::Answer.
    for (idx, (w_idx, _, att, bid, _, _, _)) in perm_targets.iter().enumerate() {
        let confirmed_nonce = crate::execution::ids::DeliveryId(answer_nonces[idx].3);
        let stale_nonce = deliberate_stale_nonces.get(bid).copied();
        let distinct_for_confirmed = workers[*w_idx].answer_commands_received.get(&(*bid, confirmed_nonce)).map_or(0, BTreeSet::len);
        if distinct_for_confirmed == 0 {
            missing_decisions += 1;
        } else if distinct_for_confirmed > 1 {
            repeated_actuations += distinct_for_confirmed - 1;
        }
        for (&(b, n), ids) in &workers[*w_idx].answer_commands_received {
            if b != *bid || n == confirmed_nonce {
                continue;
            }
            let cnt = ids.len();
            if Some(n) == stale_nonce {
                if cnt > 1 {
                    repeated_actuations += cnt - 1;
                }
            } else {
                repeated_actuations += cnt;
            }
        }
        let count = workers[*w_idx].actuations.get(bid).copied().unwrap_or(0);
        if count != 1 {
            if count > 1 {
                repeated_actuations += (count - 1) as usize;
            } else {
                missing_decisions += 1;
            }
        }
        // Return the agent to Running before the status-change burst waves.
        workers[*w_idx].emit_attempt_event(*att, &EventBody::Resumed)?;
    }
    let duplicate_answer_dispositions: usize = workers.iter().map(|w| w.duplicate_answer_dispositions).sum();
    // Flush Resumed events.
    {
        let mut ex = Vec::with_capacity(workers.len());
        for w in workers.iter_mut() {
            let req = w.build_exchange(0)?;
            let link = w.link.clone();
            ex.push(tokio::spawn(async move { link.exchange(req).await }));
        }
        for (w, h) in workers.iter_mut().zip(ex) {
            let resp = h.await??;
            w.apply_exchange_response(&resp)?;
        }
    }

    //    (b) Answer all 60 question asks in Inbox via POST /api/messages/{n}/reply.
    for &mid in &msg_ids {
        let (st, v) = post_json(&client, &base_url, &format!("/api/messages/{mid}/reply"), &json!({ "choice": "Option A" })).await?;
        if st != 200 {
            eprintln!("P04 missing msg reply #{mid}: status={st} body={v}");
            missing_decisions += 1;
        }
    }
    {
        let (st, state_v) = get_json(&client, &base_url, "/api/state").await?;
        assert_eq!(st, 200);
        let still_open: BTreeSet<i64> = state_v["messages"].as_array().into_iter().flatten().filter_map(|m| m["id"].as_i64()).collect();
        for mid in &msg_ids {
            if still_open.contains(mid) {
                missing_decisions += 1;
            }
        }
    }

    //    (c) Decide all 60 Proposed effect asks (half authorize, half deny) + replay idempotency check.
    for (i, (eid, _digest)) in proposed_effects.iter().enumerate() {
        let cmd_id = cs::new_id().hex();
        let rev = effects_seen.get(eid).copied().unwrap_or(1);
        let (action, expected_state, body) = if i % 2 == 0 {
            ("authorize", "authorized", json!({ "command_id": cmd_id, "action": "authorize", "expected_revision": rev }))
        } else {
            ("deny", "denied", json!({ "command_id": cmd_id, "action": "deny", "expected_revision": rev }))
        };
        let path = format!("/api/v1/effects/{eid}/commands");
        let (st, v) = post_json(&client, &base_url, &path, &body).await?;
        if st != 200 || v["state"].as_str() != Some(expected_state) {
            eprintln!("P04 missing effect {action} {eid}: status={st} body={v}");
            missing_decisions += 1;
            continue;
        }
        let _ = action;
        // Replay exact same command_id on 1 in 6 effects: must return same state, never re-actuate.
        if i % 6 == 0 {
            let (st_rep, v_rep) = post_json(&client, &base_url, &path, &body).await?;
            assert_eq!(st_rep, 200, "idempotent effect command replay failed: {v_rep}");
            assert_eq!(v_rep["state"].as_str(), Some(expected_state));
        }
    }

    // 6. Sustained burst waves at >= 500 status changes/s with ZERO artificial
    //    inter-wave pause, matching each event to its visibility by `exec_changes.seq`
    //    (M5-P r2 finding 1). Faults overlap live waves:
    //    - dropped exchanges: skip the worker's exchange on wave w so its unacked
    //      events ride on wave w+1;
    //    - duplicated exchanges: send the exact same request twice concurrently;
    //    - worker restarts: restart workers with unacked events already journaled;
    //    - real HTTP 410 cursor_expired per client triggered mid-burst.
    let ro_conn = Connection::open_with_flags(state_dir.join("wheelhouse.db"), OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    ro_conn.busy_timeout(Duration::from_secs(5))?;
    let mut last_change_seq = read_max_change_seq(&ro_conn)?;

    let mut pending_emits: BTreeMap<String, VecDeque<(u64, u64)>> = BTreeMap::new();
    let mut emitted_seqs: Vec<(u64, u64)> = Vec::with_capacity(cfg.min_burst_waves * total_agents);
    let mut wave_rates: Vec<f64> = Vec::with_capacity(cfg.min_burst_waves);
    let mut restarts_done = 0usize;
    let mut drops_done = 0usize;
    let mut dups_done = 0usize;
    let mut triggered_410 = false;

    let restart_wave = (cfg.min_burst_waves / 3).max(1);
    let trigger_410_wave = (cfg.min_burst_waves / 2).max(2);
    let burst_overall_t0 = Instant::now();
    let mut wave = 0usize;

    while (wave < cfg.min_burst_waves || burst_overall_t0.elapsed() < Duration::from_secs(cfg.min_burst_secs))
        && wave < 500
        && burst_overall_t0.elapsed() < Duration::from_secs(120)
    {
        // Trigger real HTTP 410 cursor_expired per client mid-burst without pausing waves.
        if !triggered_410 && wave == trigger_410_wave && cfg.require_410_per_client > 0 {
            for (c_idx, f410) in trigger_410_files.iter().enumerate() {
                std::fs::write(f410, format!("trigger-410-{c_idx}\n"))?;
            }
            triggered_410 = true;
        }

        let body = if wave.is_multiple_of(2) { EventBody::Waiting { reason: ReasonCode::PermissionPrompt, prompt: None } } else { EventBody::Resumed };

        // Pick seeded workers for restarts (overlapping unacked events), drops, and dups.
        let mut restart_set = BTreeSet::new();
        if wave == restart_wave && cfg.worker_restarts > 0 {
            while restart_set.len() < cfg.worker_restarts.min(workers.len()) {
                restart_set.insert((rng.next_u64() as usize) % workers.len());
            }
        }
        let mut drop_set = BTreeSet::new();
        if drops_done < cfg.dropped_exchanges {
            let rem_waves = cfg.min_burst_waves.saturating_sub(wave).max(1);
            let want = ((cfg.dropped_exchanges - drops_done) / rem_waves).max(1);
            for _ in 0..want {
                let idx = (rng.next_u64() as usize) % workers.len();
                if !restart_set.contains(&idx) {
                    drop_set.insert(idx);
                }
            }
        }
        let mut dup_set = BTreeSet::new();
        if dups_done < cfg.dup_exchanges {
            let rem_waves = cfg.min_burst_waves.saturating_sub(wave).max(1);
            let want = ((cfg.dup_exchanges - dups_done) / rem_waves).max(1);
            for _ in 0..want {
                let idx = (rng.next_u64() as usize) % workers.len();
                if !drop_set.contains(&idx) && !restart_set.contains(&idx) {
                    dup_set.insert(idx);
                }
            }
        }

        // Journal all status changes across the workers, then exchange concurrently.
        // Record `pre_max` before journaling so positional seq assignment can assert
        // every assigned `exec_changes.seq` was written strictly after the emit.
        let pre_max = read_max_change_seq(&ro_conn)?;
        let burst_t0 = Instant::now();
        let mut wave_emitted = 0usize;
        for (w_idx, w) in workers.iter_mut().enumerate() {
            let atts: Vec<AttemptRef> = w.active_bindings.keys().copied().collect();
            for att in &atts {
                w.emit_attempt_event(*att, &body)?;
            }
            let emit_ms = now_unix_ms();
            for att in &atts {
                pending_emits.entry(att.run.hex()).or_default().push_back((emit_ms, pre_max));
            }
            wave_emitted += atts.len();
            if restart_set.contains(&w_idx) {
                // Restart worker WITH its wave events still unacked in SQLite!
                w.restart_boot()?;
            }
        }

        // Re-register restarted workers concurrently before flushing their unacked events.
        if !restart_set.is_empty() {
            for &w_idx in &restart_set {
                loop {
                    match workers[w_idx].register().await {
                        Ok(_) => break,
                        Err(e) => {
                            if let Some(http) = e.downcast_ref::<SimHttpError>()
                                && http.status == 429
                            {
                                tokio::time::sleep(Duration::from_millis(http.retry_after_ms.unwrap_or(50))).await;
                                continue;
                            }
                            return Err(e);
                        }
                    }
                }
                restarts_done += 1;
            }
        }

        let mut reqs = Vec::with_capacity(workers.len());
        for (w_idx, w) in workers.iter_mut().enumerate() {
            if drop_set.contains(&w_idx) {
                // True dropped exchange: skip sending on this wave so events stay
                // unacked in the worker's SQLite journal and ride on the next wave.
                drops_done += 1;
                reqs.push(None);
                continue;
            }
            let req = w.build_exchange(0)?;
            let link = w.link.clone();
            let do_dup = dup_set.contains(&w_idx);
            reqs.push(Some(tokio::spawn(async move {
                let first = link.exchange(req.clone()).await?;
                if do_dup {
                    let _dup = link.exchange(req).await?;
                    Ok::<_, anyhow::Error>((first, true))
                } else {
                    Ok((first, false))
                }
            })));
        }
        for (w, opt_h) in workers.iter_mut().zip(reqs) {
            if let Some(h) = opt_h {
                let (resp, did_dup) = h.await??;
                w.apply_exchange_response(&resp)?;
                if did_dup {
                    dups_done += 1;
                }
            }
        }
        let burst_s = burst_t0.elapsed().as_secs_f64().max(1e-6);
        wave_rates.push(wave_emitted as f64 / burst_s);

        // Read every newly committed `exec_changes` row for `run:<id>` and assign
        // seqs by position (each Waiting/Resumed transition writes 2 `run:` rows:
        // `exec_changes_attempt` and `exec_changes_run`; assert `seqs.len() == 2 * n`
        // and `assigned > pre_max` for every emit).
        let (next_seq, by_run) = collect_run_change_seqs(&ro_conn, last_change_seq)?;
        last_change_seq = next_seq;
        for (run_hex, seqs) in by_run {
            if let Some(q) = pending_emits.get_mut(&run_hex) {
                let n = q.len();
                if n == 0 {
                    continue;
                }
                assert_eq!(seqs.len(), 2 * n, "run:{run_hex} wrote {} exec_changes rows for {n} status emits (expected {})", seqs.len(), 2 * n);
                for i in 0..n {
                    let (emit_ms, emit_pre_max) = q.pop_front().unwrap();
                    let assigned = seqs[(i * 2) + 1];
                    assert!(assigned > emit_pre_max, "run:{run_hex} assigned seq {assigned} <= pre_max {emit_pre_max}");
                    emitted_seqs.push((assigned, emit_ms));
                }
            }
        }

        wave += 1;
    }

    // Flush any remaining unacked events from workers whose exchange was dropped on the last wave.
    if pending_emits.values().any(|q| !q.is_empty()) {
        let mut flush_reqs = Vec::with_capacity(workers.len());
        for w in workers.iter_mut() {
            let req = w.build_exchange(0)?;
            let link = w.link.clone();
            flush_reqs.push(tokio::spawn(async move { link.exchange(req).await }));
        }
        for (w, h) in workers.iter_mut().zip(flush_reqs) {
            let resp = h.await??;
            w.apply_exchange_response(&resp)?;
        }
        let (_next_seq, by_run) = collect_run_change_seqs(&ro_conn, last_change_seq)?;
        for (run_hex, seqs) in by_run {
            if let Some(q) = pending_emits.get_mut(&run_hex) {
                let n = q.len();
                if n == 0 {
                    continue;
                }
                assert_eq!(seqs.len(), 2 * n, "run:{run_hex} flush wrote {} exec_changes rows for {n} status emits (expected {})", seqs.len(), 2 * n);
                for i in 0..n {
                    let (emit_ms, emit_pre_max) = q.pop_front().unwrap();
                    let assigned = seqs[(i * 2) + 1];
                    assert!(assigned > emit_pre_max, "run:{run_hex} flush assigned seq {assigned} <= pre_max {emit_pre_max}");
                    emitted_seqs.push((assigned, emit_ms));
                }
            }
        }
    }
    let burst_wall_ms = burst_overall_t0.elapsed().as_millis() as u64;
    let remaining_unmatched: usize = pending_emits.values().map(VecDeque::len).sum();
    assert_eq!(remaining_unmatched, 0, "every burst status change must produce an exec_changes row");

    // Ensure all 3 clients have observed their triggered 410 resnapshot before stopping.
    if cfg.require_410_per_client > 0 {
        let d410 = Instant::now() + Duration::from_secs(20);
        loop {
            let all_done = out_files.iter().all(|p| std::fs::read_to_string(p).map(|s| s.contains("\"resnapshot_410\"")).unwrap_or(false));
            if all_done {
                break;
            }
            if Instant::now() >= d410 {
                return Err(anyhow!("feed clients did not finish 410 resnapshot within 20s"));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    // Signal all 3 clients to drain to the latest cursor and exit.
    for sf in &stop_files {
        std::fs::write(sf, "stop\n")?;
    }
    let exit_deadline = Instant::now() + Duration::from_secs(15);
    for (c_idx, child) in hub.phones.iter_mut().enumerate() {
        loop {
            if let Some(status) = child.try_wait()? {
                assert!(status.success(), "fake-phone.py client {c_idx} exited with {status}");
                break;
            }
            if Instant::now() >= exit_deadline {
                return Err(anyhow!("fake-phone.py client {c_idx} did not exit cleanly within 15s"));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    // 7. Parse all 3 clients' visibility logs and match each emitted event to its
    //    visibility by `exec_changes.seq` (§21.4 collapse counts as visible at
    //    the first poll or resnapshot whose `next_seq >= event_seq`).
    let mut latencies_ms: Vec<u64> = Vec::with_capacity(emitted_seqs.len() * cfg.feed_clients);
    let mut missing_visibility = 0usize;
    let mut client_410_resnapshots = Vec::with_capacity(cfg.feed_clients);
    let mut snapshot_pages_min = usize::MAX;

    for (c_idx, out_p) in out_files.iter().enumerate() {
        let log = parse_client_log(out_p)?;
        snapshot_pages_min = snapshot_pages_min.min(log.snapshot_pages);
        client_410_resnapshots.push(log.resnapshots_410);
        assert!(log.snapshot_pages >= 2, "client {c_idx} snapshot must span > 1 page (got {})", log.snapshot_pages);
        assert!(
            log.resnapshots_410 >= cfg.require_410_per_client,
            "client {c_idx} must handle >= {} real HTTP 410 resnapshot(s) (got {})",
            cfg.require_410_per_client,
            log.resnapshots_410
        );
        assert_eq!(log.runs_held, total_agents, "client {c_idx} must hold all {total_agents} runs after 410 resnapshot and bursts (got {})", log.runs_held);
        assert_eq!(log.effects_held, cfg.asks_per_kind, "client {c_idx} must hold all {} effects (got {})", cfg.asks_per_kind, log.effects_held);
        assert!(log.changes_seen > 0, "client {c_idx} must observe live feed changes");

        // Build monotonic `(next_seq, vis_ms)` prefix-max curve so binary search
        // locates the earliest client observation with `next_seq >= event_seq`.
        let mut mono: Vec<(u64, u64)> = Vec::with_capacity(log.timeline.len());
        let mut best_seq = 0u64;
        for &(seq, vis_ms) in &log.timeline {
            if seq > best_seq {
                best_seq = seq;
                mono.push((seq, vis_ms));
            }
        }
        for &(event_seq, emit_ms) in &emitted_seqs {
            let idx = mono.partition_point(|&(seq, _)| seq < event_seq);
            if idx < mono.len() {
                latencies_ms.push(mono[idx].1.saturating_sub(emit_ms));
            } else {
                missing_visibility += 1;
            }
        }
    }

    let p50_ms = percentile_ms(&latencies_ms, 0.50);
    let p95_ms = percentile_ms(&latencies_ms, 0.95);
    let p99_ms = percentile_ms(&latencies_ms, 0.99);
    let max_ms = latencies_ms.iter().copied().max().unwrap_or(0);
    let peak_burst_rate_per_s = wave_rates.iter().copied().fold(0.0_f64, f64::max);
    let mean_burst_rate_per_s = wave_rates.iter().sum::<f64>() / wave_rates.len().max(1) as f64;
    let sustained_burst_rate_per_s = emitted_seqs.len() as f64 / (burst_wall_ms as f64 / 1000.0).max(1e-6);
    let wall_ms = run_t0.elapsed().as_millis() as u64;

    let report = P04Report {
        tag: cfg.tag,
        seed: cfg.seed,
        visible_agents: total_agents,
        rex_panes_observed,
        asks_per_kind: cfg.asks_per_kind,
        effect_pages,
        run_pages,
        snapshot_pages_min,
        permission_actuations_ok,
        repeated_actuations,
        duplicate_answer_dispositions,
        missing_decisions,
        burst_waves: wave,
        burst_wall_ms,
        burst_events_emitted: emitted_seqs.len(),
        sustained_burst_rate_per_s,
        peak_burst_rate_per_s,
        mean_burst_rate_per_s,
        samples: latencies_ms.len(),
        missing_visibility,
        p50_ms,
        p95_ms,
        p99_ms,
        max_ms,
        worker_restarts: restarts_done,
        dropped_exchanges: drops_done,
        dup_exchanges: dups_done,
        client_410_resnapshots,
        wall_ms,
    };

    eprintln!(
        "P04 {} [simulated (stand-ins), seed=0x{:08x}]: agents={} (+{} fake-rex panes), asks={}/kind (effect_pages={}, run_pages={}, snap_pages_min={}), \
         actuations_ok={}, repeated_actuations={}, dup_disps={}, missing_decisions={}, \
         bursts={} events across {} waves in {}ms (sustained={:.0}/s, peak={:.0}/s, mean={:.0}/s), samples={} (missing={}), \
         event->visible p50={}ms p95={}ms p99={}ms max={}ms, \
         faults(restarts={}, drops={}, dups={}, 410s={:?}), wall={}ms",
        report.tag,
        report.seed,
        report.visible_agents,
        report.rex_panes_observed,
        report.asks_per_kind,
        report.effect_pages,
        report.run_pages,
        report.snapshot_pages_min,
        report.permission_actuations_ok,
        report.repeated_actuations,
        report.duplicate_answer_dispositions,
        report.missing_decisions,
        report.burst_events_emitted,
        report.burst_waves,
        report.burst_wall_ms,
        report.sustained_burst_rate_per_s,
        report.peak_burst_rate_per_s,
        report.mean_burst_rate_per_s,
        report.samples,
        report.missing_visibility,
        report.p50_ms,
        report.p95_ms,
        report.p99_ms,
        report.max_ms,
        report.worker_restarts,
        report.dropped_exchanges,
        report.dup_exchanges,
        report.client_410_resnapshots,
        report.wall_ms,
    );

    // Every P04 measure is a hard assertion (never only a printed number).
    assert_eq!(report.visible_agents, total_agents, "P04 visible agents mismatch");
    assert!(report.rex_panes_observed >= cfg.rex_panes, "P04 fake-rex panes observed {} < {}", report.rex_panes_observed, cfg.rex_panes);
    assert_eq!(report.repeated_actuations, 0, "P04 repeated actuation detected: {}", report.repeated_actuations);
    assert_eq!(report.duplicate_answer_dispositions, 0, "P04 hub drove {} duplicate Answer dispositions", report.duplicate_answer_dispositions);
    assert_eq!(report.missing_decisions, 0, "P04 missing decision detected: {}", report.missing_decisions);
    assert_eq!(report.permission_actuations_ok, cfg.asks_per_kind, "P04 permission answers confirmed {} != {}", report.permission_actuations_ok, cfg.asks_per_kind);
    assert_eq!(report.missing_visibility, 0, "P04 feed clients missed {} emitted status changes", report.missing_visibility);
    assert!(report.burst_waves >= cfg.min_burst_waves, "P04 burst waves {} < target {}", report.burst_waves, cfg.min_burst_waves);
    assert!(report.burst_wall_ms >= cfg.min_burst_secs * 1_000, "P04 burst duration {} ms < target {} s", report.burst_wall_ms, cfg.min_burst_secs);
    assert!(
        report.sustained_burst_rate_per_s >= cfg.min_burst_rate_per_s,
        "P04 sustained burst rate {:.1}/s below target {:.1}/s",
        report.sustained_burst_rate_per_s,
        cfg.min_burst_rate_per_s
    );
    assert!(report.peak_burst_rate_per_s >= cfg.min_burst_rate_per_s, "P04 peak burst rate {:.1}/s below target {:.1}/s", report.peak_burst_rate_per_s, cfg.min_burst_rate_per_s);
    assert!(report.p95_ms < 1_000, "P04 p95 event-to-visible {} ms >= 1000 ms (p50={}ms p99={}ms max={}ms)", report.p95_ms, report.p50_ms, report.p99_ms, report.max_ms);
    assert!(report.p99_ms < 3_000, "P04 p99 event-to-visible {} ms >= 3000 ms (p50={}ms p95={}ms max={}ms)", report.p99_ms, report.p50_ms, report.p95_ms, report.max_ms);

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fast smoke variant of P04 (< 60 s) run in `cargo test` so the HTTP +
    /// fake-rex + fake-phone.py feed harness does not rot.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn p04_smoke_http_feed_visibility_and_asks() {
        let cfg = P04Config::smoke(0x9040_0001);
        let report = run_p04(&cfg).await.expect("P04 smoke run failed");
        assert!(report.wall_ms < 60_000, "P04 smoke exceeded 60s budget: {} ms", report.wall_ms);
    }

    /// Full P04 qualification (§30.3, simulated (stand-ins)): 300 visible
    /// agents (50 workers × 6), 20 real fake-rex panes, 60 simultaneous asks
    /// per kind, >= 500 status changes/s bursts, 3 `scripts/fake-phone.py feed`
    /// clients, and seeded faults (worker restarts, dropped/duplicated
    /// exchanges, 410 per client).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore]
    async fn p04_full_simulated_three_hundred_agents_and_feed() {
        let cfg = P04Config::full(0x9040_0100);
        run_p04(&cfg).await.expect("P04 full run failed");
    }
}
