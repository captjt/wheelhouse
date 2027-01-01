//! The fleet's health: `wh doctor`'s
//! "Fleet" checks, each `ok`, `note`, `warn` or `bad` with the fix it
//! prints, from the store on a reader and the hub's memory (its links, its
//! worker), never under the hub lock for longer than taking those facts.
//! `GET /api/v1/doctor` serves them; the Inbox's attention list takes the
//! `bad` ones that need an owner (`attention`), cheaply, under the lock it
//! already holds.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use axum::Router;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use rusqlite::Connection;
use serde::Serialize;
use serde_json::{Value, json};

use super::store as cs;
use super::views::LinkSource;
use crate::execution::ids::WorkerId;
use crate::hub::Shared;

/// How bad a check's finding is, as `wh doctor` marks it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Ok,
    Note,
    Warn,
    Bad,
}

/// One finding: which check, how bad, what it saw, and the fix to print.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Check {
    pub check: &'static str,
    pub level: Level,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
    /// What it's about, as the feed names it (`worker:<id>`, `run:<id>`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    /// When the condition began, for the Inbox's attention items (not serialized
    /// on `/api/v1/doctor`).
    #[serde(skip)]
    pub since: Option<String>,
}

impl Check {
    fn new(check: &'static str, level: Level, text: impl Into<String>, fix: Option<String>) -> Check {
        Check { check, level, text: text.into(), fix, subject: None, since: None }
    }

    fn about(mut self, subject: String) -> Check {
        self.subject = Some(subject);
        self
    }

    fn since(mut self, at: Option<String>) -> Check {
        self.since = at;
        self
    }
}

// ---- what the store doesn't keep ---------------------------------------------------------

/// The skew refusals kept, at most.
const SKEW_KEPT: usize = 64;
/// How long a skew refusal is counted: the last hour.
const SKEW_FOR: Duration = Duration::from_secs(3600);

static SKEW: Mutex<VecDeque<(Instant, WorkerId, i64)>> = Mutex::new(VecDeque::new());

/// A worker's request refused for its clock (outside the signing window): kept an hour
/// for `wh doctor`. `off_ms` is its clock less this one.
pub fn skew_refused(worker: WorkerId, off_ms: i64) {
    let mut kept = SKEW.lock().unwrap_or_else(|e| e.into_inner());
    if kept.len() == SKEW_KEPT {
        kept.pop_front();
    }
    kept.push_back((Instant::now(), worker, off_ms));
}

/// The skew refusals of the last hour: each worker's latest.
fn skew_lately() -> BTreeMap<WorkerId, i64> {
    let kept = SKEW.lock().unwrap_or_else(|e| e.into_inner());
    kept.iter().filter(|(at, _, _)| at.elapsed() < SKEW_FOR).map(|(_, w, off)| (*w, *off)).collect()
}

/// What the checks read of the hub's memory: taken under its lock, read
/// off it.
pub struct Facts {
    /// The wall clock now (`Core.clock`).
    pub now: String,
    pub links: crate::control::worker_api::Links,
    /// This hub's own worker, and whether its link registered.
    pub worker: Option<crate::worker::Worker>,
    pub linked: bool,
    pub settings: crate::settings::registry::ExecutionSettings,
    pub unknown_stall: Duration,
    /// `WH_REX` is set: the CLI's stand-in, so `auto` keeps the CLI.
    pub wh_rex: bool,
    pub skew: BTreeMap<WorkerId, i64>,
    pub unreadable: Vec<String>,
    pub below_floor: u64,
    pub publisher_alerts: Vec<crate::control::publisher::PublisherAlert>,
    pub hub_require_owner_token: bool,
    pub control_repos: BTreeMap<String, std::path::PathBuf>,
    pub state_dir: std::path::PathBuf,
    /// Signing algorithm of the hub's `exec-control` key, if created.
    pub control_key_algorithm: Option<crate::crypto::Algorithm>,
}

impl Facts {
    pub fn of(shared: &Shared) -> Facts {
        Self::of_with(shared, || crate::settings::load().unwrap_or_default())
    }

    /// Read settings once, off the hub lock, then snapshot the hub's memory.
    pub(crate) fn of_with(shared: &Shared, load: impl FnOnce() -> Value) -> Facts {
        let raw = load();
        let settings = crate::settings::registry::execution_settings_from(&raw);
        let hub_require_owner_token = crate::control::auth::HubAuthConfig::from_settings(&raw).effective().require_owner_token;
        let unknown_stall = crate::settings::registry::liveness_settings_from(&raw).unknown_stall;
        let wh_rex = std::env::var_os("WH_REX").is_some();
        let skew = skew_lately();
        let unreadable = crate::control::changes::unreadable_lately();
        let below_floor = crate::control::compact::below_floor_seen();
        let state_dir = crate::paths::state_dir();
        let mut control_repos = BTreeMap::new();
        if let Ok(c) = crate::review::config::load() {
            for (slug, r) in c.repos {
                control_repos.insert(slug, r.checkout);
            }
        }
        if let Ok(c) = crate::build::config::load() {
            for (slug, r) in c.repos {
                control_repos.insert(slug, r.checkout);
            }
        }
        let (now, links, linked, worker, control_id, control_key_algorithm) = {
            let core = shared.lock();
            let ctrl_alg = core.keys.iter().find(|k| k.name == crate::hub::CONTROL_KEY).map(|k| k.algorithm());
            (core.clock.wall(), core.workers.clone(), core.runs.linked(), core.runs.worker.clone(), cs::control_id(core.store.conn()).ok(), ctrl_alg)
        };
        let publisher_alerts = control_id.map(crate::control::publisher::attention_for).unwrap_or_default();
        Facts {
            now,
            links,
            worker,
            linked,
            settings,
            unknown_stall,
            wh_rex,
            skew,
            unreadable,
            below_floor,
            publisher_alerts,
            hub_require_owner_token,
            control_repos,
            state_dir,
            control_key_algorithm,
        }
    }
}

// ---- the checks -------------------------------------------------------------------------

/// Milliseconds from `at` to `now`, both RFC 3339.
fn age_ms(at: &str, now: &str) -> Option<i64> {
    Some(((crate::time::parse(now)? - crate::time::parse(at)?).whole_milliseconds()) as i64)
}

/// A duration in words: `12 min`, `3 h`, `2 days`.
fn span(ms: i64) -> String {
    match ms.max(0) / 1000 {
        s if s < 120 => format!("{s} s"),
        s if s < 2 * 3600 => format!("{} min", s / 60),
        s if s < 2 * 86_400 => format!("{} h", s / 3600),
        s => format!("{} days", s / 86_400),
    }
}

/// A worker as a check reads it.
struct WorkerRow {
    id: WorkerId,
    label: String,
    kind: String,
    key: Option<String>,
    state: String,
    obs_quality: String,
    last_seen_at: Option<String>,
    updated_at: Option<String>,
    caps: Option<Value>,
    config: crate::execution::worker::WorkerConfig,
    config_report: Option<crate::execution::worker::WorkerConfigReport>,
}

fn workers(c: &Connection) -> Result<Vec<WorkerRow>> {
    type Row = (String, String, String, Option<String>, String, String, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>);
    let mut st = c.prepare(
        "SELECT worker_id, label, kind, key, state, obs_quality, last_seen_at, updated_at, capabilities, config_json, config_report_json
         FROM exec_workers WHERE state <> 'revoked' ORDER BY label",
    )?;
    let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?)))?;
    let mut out = Vec::new();
    for row in rows {
        let (id, label, kind, key, state, obs_quality, last_seen_at, updated_at, caps, cfg_raw, rep_raw): Row = row?;
        let id = WorkerId::parse(&id).map_err(|e| anyhow!("{id:?}: {e}"))?;
        out.push(WorkerRow {
            id,
            label,
            kind,
            key,
            state,
            obs_quality,
            last_seen_at,
            updated_at,
            caps: caps.and_then(|c| serde_json::from_str(&c).ok()),
            config: cfg_raw.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default(),
            config_report: rep_raw.and_then(|s| serde_json::from_str(&s).ok()),
        });
    }
    Ok(out)
}

fn subject(w: &WorkerRow) -> String {
    format!("worker:{}", w.id.hex())
}

/// Every fleet check, M3's rows (Effects are M4's; record entries waiting
/// for a pen are `wh doctor`'s own, read from the store with the hub down).
pub fn checks(c: &Connection, f: &Facts) -> Result<Vec<Check>> {
    let mut out = Vec::new();
    let ws = workers(c)?;
    control_plane(c, f, &mut out)?;
    fleet_crypto(c, &ws, f, &mut out)?;
    reporting(&ws, f, &mut out);
    providers(c, f, &mut out)?;
    worker_config(&ws, f, &mut out);
    worker_version(&ws, f, &mut out);
    quarantined(c, &ws, &mut out)?;
    duplicate_rex(&ws, &mut out);
    rex_backend(f, &mut out);
    rotation(f, true, &mut out);
    skew(&ws, f, &mut out);
    stalled(c, f, &mut out)?;
    queued_nowhere(c, f, &mut out)?;
    accounts(c, f, &mut out)?;
    backlog(c, &ws, &mut out)?;
    stopped_streams(c, &ws, &mut out)?;
    feed(c, f, &mut out)?;
    event_store(c, &mut out)?;
    disk(&ws, f, &mut out);
    auth(c, f, &mut out)?;
    control_repos(f, &mut out);
    invites(c, f, &mut out)?;
    effects(c, f, &mut out)?;
    lineages(c, f, &mut out)?;
    Ok(out)
}

/// Control plane: its `exec.control_id`, and its own worker enrolled and linked.
fn control_plane(c: &Connection, f: &Facts, out: &mut Vec<Check>) -> Result<()> {
    let id: Option<String> = rusqlite::OptionalExtension::optional(c.query_row("SELECT v FROM meta WHERE k = ?1", [cs::META_CONTROL], |r| r.get(0)))?;
    let embedded = cs::embedded_worker(c)?;
    let fix = || Some("restart the hub (wh up); wh logs | grep 'runs:' says why".to_string());
    match (id, embedded, f.worker.is_some(), f.linked) {
        (None, ..) => out.push(Check::new("control_plane", Level::Bad, "this hub has no control plane ID yet", fix())),
        (_, None, ..) | (_, _, false, _) => out.push(Check::new("control_plane", Level::Bad, "this hub's own worker isn't enrolled, so runs take the old path", fix())),
        (_, _, true, false) => out.push(Check::new("control_plane", Level::Bad, "this hub's own worker isn't linked yet", fix())),
        (Some(id), Some(_), true, true) => out.push(Check::new("control_plane", Level::Ok, format!("control plane {}, its own worker linked", &id[..id.len().min(8)]), None)),
    }
    Ok(())
}

/// Fleet signing algorithms: note when `exec-control`, a host worker, or a
/// provider still uses legacy Ed25519 so operators know how to upgrade to ML-DSA-65.
fn fleet_crypto(c: &Connection, ws: &[WorkerRow], f: &Facts, out: &mut Vec<Check>) -> Result<()> {
    let mut legacy_any = false;
    let mut pq_any = false;
    if let Some(alg) = f.control_key_algorithm {
        if alg.is_legacy() {
            legacy_any = true;
            out.push(Check::new("fleet_crypto", Level::Note, "control plane exec-control key uses Ed25519 (legacy)", Some("wh control rotate-key".into())));
        } else {
            pq_any = true;
        }
    }
    for w in ws.iter().filter(|w| w.kind == "host") {
        let Some(alg) = w.key.as_deref().and_then(crate::crypto::Algorithm::from_keyid) else { continue };
        if alg.is_legacy() {
            legacy_any = true;
            out.push(
                Check::new(
                    "fleet_crypto",
                    Level::Note,
                    format!("{} uses Ed25519 (legacy) signing key", w.label),
                    Some(format!("wh workers invite {} --rotate, then run wh worker rotate on {}", w.label, w.label)),
                )
                .about(subject(w)),
            );
        } else {
            pq_any = true;
        }
    }
    let mut st = c.prepare("SELECT provider_id, label, key FROM exec_providers WHERE state <> 'revoked' ORDER BY label")?;
    let provs: Vec<(String, String, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
    for (pid, label, key) in provs {
        let Some(alg) = crate::crypto::Algorithm::from_keyid(&key) else { continue };
        if alg.is_legacy() {
            legacy_any = true;
            out.push(
                Check::new(
                    "fleet_crypto",
                    Level::Note,
                    format!("provider {label} uses Ed25519 (legacy) signing key"),
                    Some(format!("wh providers revoke {label} --reason upgrade, then re-enroll with ML-DSA-65")),
                )
                .about(format!("provider:{pid}")),
            );
        } else {
            pq_any = true;
        }
    }
    if !legacy_any && pq_any {
        out.push(Check::new("fleet_crypto", Level::Ok, "fleet signing keys use ML-DSA-65 (FIPS 204)", None));
    }
    Ok(())
}

/// Workers reporting: an active one unreachable 10 min is `warn`, 24 h `bad`.
fn reporting(ws: &[WorkerRow], f: &Facts, out: &mut Vec<Check>) {
    let mut quiet = 0;
    for w in ws.iter().filter(|w| w.kind == "host" && matches!(w.state.as_str(), "active" | "draining")) {
        let Some(age) = w.last_seen_at.as_deref().and_then(|at| age_ms(at, &f.now)) else { continue };
        let level = match age {
            a if a >= 24 * 3600 * 1000 => Level::Bad,
            a if a >= 10 * 60 * 1000 => Level::Warn,
            _ => continue,
        };
        quiet += 1;
        out.push(
            Check::new("workers_reporting", level, format!("{} hasn't reported for {}", w.label, span(age)), Some(format!("wake it, or wh workers drain {}", w.label)))
                .about(subject(w))
                .since(w.last_seen_at.clone()),
        );
    }
    let hosts = ws.iter().filter(|w| w.kind == "host").count();
    if quiet == 0 && hosts > 0 {
        out.push(Check::new("workers_reporting", Level::Ok, format!("{hosts} worker{} reporting", if hosts == 1 { "" } else { "s" }), None));
    }
}

/// Providers: offline/unreachable, quarantined, draining, 0-pool or grant/offer
/// mismatches, stuck Wake/ReleaseSandbox commands, long-queued offers, stalled
/// waking attempts, orphaned closed-docket sandbox volumes, and connector self-health.
fn providers(c: &Connection, f: &Facts, out: &mut Vec<Check>) -> Result<()> {
    type Row = (String, String, String, String, Option<String>, String, Option<String>, Option<String>);
    let mut st =
        c.prepare("SELECT provider_id, label, state, obs_quality, last_seen_at, grant_json, pools, health_json FROM exec_providers WHERE state <> 'revoked' ORDER BY label")?;
    let rows: Vec<Row> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)))?.collect::<rusqlite::Result<_>>()?;
    if rows.is_empty() {
        return Ok(());
    }
    const STUCK_CMD_MS: i64 = 5 * 60 * 1000;
    const LONG_QUEUED_MS: i64 = 5 * 60 * 1000;
    let wake_limit_ms = f.settings.sandbox_start_after_ms.max(1_000) as i64;
    let mut issues = 0usize;
    for (id, label, state, obs_quality, last_seen_at, grant_json, pools_json, health_json) in &rows {
        let subj = format!("provider:{id}");
        if state == "quarantined" {
            let why: Option<String> = rusqlite::OptionalExtension::optional(c.query_row(
                "SELECT reason FROM exec_audit WHERE action = 'quarantine' AND subject = ?1 ORDER BY rowid DESC LIMIT 1",
                [&subj],
                |r| r.get::<_, Option<String>>(0),
            ))?
            .flatten();
            issues += 1;
            out.push(
                Check::new(
                    "providers",
                    Level::Bad,
                    format!("provider {label} is quarantined: {}", why.unwrap_or_else(|| "contradictory evidence".into())),
                    Some(format!("wh providers revoke {label} --reason TEXT")),
                )
                .about(subj.clone()),
            );
        } else if state == "draining" {
            issues += 1;
            out.push(
                Check::new("providers", Level::Note, format!("provider {label} is draining: it gets no new runs"), Some(format!("wh providers undrain {label}")))
                    .about(subj.clone()),
            );
        } else if obs_quality == "unreachable" || last_seen_at.as_deref().and_then(|at| age_ms(at, &f.now)).is_some_and(|a| a >= 10 * 60 * 1000) {
            let age = last_seen_at.as_deref().and_then(|at| age_ms(at, &f.now));
            let level = if age.is_some_and(|a| a >= 24 * 3600 * 1000) { Level::Bad } else { Level::Warn };
            let text = match age {
                Some(a) => format!("provider {label} hasn't reported for {}", span(a)),
                None => format!("provider {label} is unreachable"),
            };
            issues += 1;
            out.push(Check::new("providers", level, text, Some(format!("wh providers show {label}"))).about(subj.clone()).since(last_seen_at.clone()));
        }

        // 1. Active providers advertising 0 pools, or offering pools blocked by `grant.pools`.
        let offers: Vec<crate::execution::wire::PoolOffer> = pools_json.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_default();
        if state == "active" && pools_json.is_some() && offers.is_empty() {
            issues += 1;
            out.push(
                Check::new(
                    "providers",
                    Level::Warn,
                    format!("provider {label} is active but advertises 0 pools"),
                    Some(format!("check Yard templates and run `wh yard doctor` for {label}")),
                )
                .about(subj.clone()),
            );
        } else if let Ok(grant) = serde_json::from_str::<crate::execution::worker::Grant>(grant_json) {
            let blocked: Vec<String> = offers.iter().filter(|o| !grant.pools.contains(&o.pool)).map(|o| o.pool.clone()).collect();
            if !blocked.is_empty() {
                let mut wanted: Vec<String> = grant.pools.iter().cloned().collect();
                for b in &blocked {
                    if !wanted.contains(b) {
                        wanted.push(b.clone());
                    }
                }
                let pool_list = wanted.join(",");
                issues += 1;
                out.push(
                    Check::new(
                        "providers",
                        Level::Warn,
                        format!("provider {label} offers pool(s) blocked by its grant: {}", blocked.join(", ")),
                        Some(format!("wh providers grant {label} --pools {pool_list}")),
                    )
                    .about(subj.clone()),
                );
            }
        }

        // 2. Provider outbox stuck Wake / ReleaseSandbox commands pending > 5 min.
        let mut cmd_st = c.prepare(
            "SELECT json_extract(body, '$.body.type'), created_at
             FROM exec_outbox
             WHERE principal = ?1 AND state = 'pending'
               AND json_valid(body)
               AND json_extract(body, '$.body.type') IN ('wake', 'release_sandbox')
             ORDER BY created_at",
        )?;
        let stuck_cmds: Vec<(String, String, i64)> = cmd_st
            .query_map([&subj], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter_map(|(kind, at)| age_ms(&at, &f.now).filter(|a| *a >= STUCK_CMD_MS).map(|age| (kind, at, age)))
            .collect();
        if !stuck_cmds.is_empty() {
            let oldest = &stuck_cmds[0];
            issues += 1;
            out.push(
                Check::new(
                    "providers",
                    Level::Warn,
                    format!("provider {label} has {} pending wake/release command(s) stuck for up to {}", stuck_cmds.len(), span(oldest.2)),
                    Some(format!("wh providers show {label}; inspect connector logs")),
                )
                .about(subj.clone())
                .since(Some(oldest.1.clone())),
            );
        }

        // 3. Long-queued provider offers (> 5 min) and attempts stuck in `waking` past `sandbox_start_after`.
        let mut q_st = c.prepare(
            "SELECT run_id, n, COALESCE(obs_at, created_at)
             FROM exec_attempts
             WHERE provider_id = ?1 AND phase = 'offered' AND worker_id IS NULL
             ORDER BY created_at",
        )?;
        let long_queued: Vec<(String, u32, String, i64)> = q_st
            .query_map([id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?, r.get::<_, String>(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter_map(|(rid, n, at)| age_ms(&at, &f.now).filter(|a| *a >= LONG_QUEUED_MS).map(|age| (rid, n, at, age)))
            .collect();
        if !long_queued.is_empty() {
            let oldest = &long_queued[0];
            issues += 1;
            out.push(
                Check::new(
                    "providers",
                    Level::Warn,
                    format!("provider {label} has {} capacity offer(s) queued for up to {}", long_queued.len(), span(oldest.3)),
                    Some(format!("wh providers show {label}; check cluster capacity or pool max")),
                )
                .about(subj.clone())
                .since(Some(oldest.2.clone())),
            );
        }

        let mut w_st = c.prepare("SELECT run_id, n, COALESCE(obs_at, updated_at) FROM exec_attempts WHERE provider_id = ?1 AND phase = 'waking' ORDER BY updated_at")?;
        let stuck_waking: Vec<(String, u32, String, i64)> = w_st
            .query_map([id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?, r.get::<_, String>(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter_map(|(rid, n, at)| age_ms(&at, &f.now).filter(|a| *a >= wake_limit_ms).map(|age| (rid, n, at, age)))
            .collect();
        for (rid, n, since, age) in stuck_waking {
            let alias =
                crate::execution::ids::RunId::parse(&rid).ok().and_then(|r| cs::run(c, r).ok().flatten()).map(|r| r.alias()).unwrap_or_else(|| rid[..rid.len().min(8)].to_string());
            issues += 1;
            out.push(
                Check::new(
                    "providers",
                    Level::Warn,
                    format!("{alias}.{n} has been waking on provider {label} for {} (past execution.sandbox_start_after)", span(age)),
                    Some(format!("wh run show {alias}; check Yard pod events for provider {label}")),
                )
                .about(format!("run:{rid}"))
                .since(Some(since)),
            );
        }

        // 4. Connector self-reported ProviderHealth diagnostics.
        if let Some(h) = health_json.as_deref().and_then(|s| serde_json::from_str::<crate::execution::wire::ProviderHealth>(s).ok()) {
            if !h.yard_ok {
                let err = h.yard_error.as_deref().unwrap_or("Yard API unreachable");
                issues += 1;
                out.push(
                    Check::new(
                        "providers",
                        Level::Bad,
                        format!("provider {label} cannot reach Yard API: {err}"),
                        Some("run `wh yard doctor --config <path>` inside the connector pod and check Yard health".into()),
                    )
                    .about(subj.clone())
                    .since(h.checked_at.clone()),
                );
            }
            match h.codex_auth.as_deref() {
                Some("permanently_invalid") => {
                    let detail = h.codex_auth_detail.as_deref().unwrap_or("refresh token rejected");
                    issues += 1;
                    out.push(
                        Check::new(
                            "providers",
                            Level::Bad,
                            format!("provider {label}'s Codex OAuth session is permanently invalid: {detail}"),
                            Some("re-seed Codex auth secret (`deploy/k8s/create-auth-secrets.sh --codex`)".into()),
                        )
                        .about(subj.clone())
                        .since(h.checked_at.clone()),
                    );
                }
                Some("expiring") => {
                    let detail = h.codex_auth_detail.as_deref().unwrap_or("token nearing expiry");
                    issues += 1;
                    out.push(
                        Check::new(
                            "providers",
                            Level::Warn,
                            format!("provider {label}'s Codex OAuth token is expiring: {detail}"),
                            Some(format!("wh providers show {label}; check connector OAuth refresh logs")),
                        )
                        .about(subj.clone())
                        .since(h.checked_at.clone()),
                    );
                }
                _ => {}
            }
            if h.tailscale_socks5_ok == Some(false) {
                let err = h.tailscale_error.as_deref().unwrap_or("SOCKS5 proxy unreachable");
                issues += 1;
                out.push(
                    Check::new(
                        "providers",
                        Level::Bad,
                        format!("provider {label}'s Tailscale SOCKS5 proxy is down: {err}"),
                        Some("inspect the connector pod's Tailscale sidecar logs and auth key".into()),
                    )
                    .about(subj.clone())
                    .since(h.checked_at.clone()),
                );
            }
        }
    }

    // 5. Orphaned sandbox volumes whose latest docket is closed (`done`/`dropped`).
    let orphaned: Vec<String> = {
        let mut ost = c.prepare(crate::control::providers::CLOSED_DOCKET_SANDBOXES_SQL)?;
        ost.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
    };
    if !orphaned.is_empty() {
        issues += 1;
        out.push(Check::new(
            "providers",
            Level::Warn,
            format!("{} orphaned sandbox volume{} remain unreleased on closed dockets", orphaned.len(), if orphaned.len() == 1 { "" } else { "s" }),
            Some("check provider connectivity (`wh providers ls`); volumes release automatically once the provider exchanges".into()),
        ));
    }

    if issues == 0 {
        out.push(Check::new("providers", Level::Ok, format!("{} provider{} reporting", rows.len(), if rows.len() == 1 { "" } else { "s" }), None));
    }
    Ok(())
}

/// Worker configuration drift & hook hygiene:
/// - Control-plane override set on a key the worker locally locked (or exceeding its local `slots_ceiling`)
/// - Online worker has not applied the control plane's desired config revision yet
/// - Online worker has installed agent CLIs missing Wheelhouse hooks
fn worker_config(ws: &[WorkerRow], f: &Facts, out: &mut Vec<Check>) {
    for w in ws {
        let online = w.kind == "embedded" || w.obs_quality == "current" || f.links.registered(w.id);
        if let Some(rep) = &w.config_report {
            let locked_conflicts: Vec<String> = w.config.set_keys().intersection(&rep.locked_keys).cloned().collect();
            if !locked_conflicts.is_empty() {
                let first = &locked_conflicts[0];
                out.push(
                    Check::new(
                        "worker_config",
                        Level::Warn,
                        format!("{} ignores control-plane override(s) for locally locked key(s): {}", w.label, locked_conflicts.join(", ")),
                        Some(format!("wh workers config {} --clear {first}, or unlock in ~/.config/wheelhouse/worker.json on {}", w.label, w.label)),
                    )
                    .about(subject(w)),
                );
            }
            if let (Some(desired_slots), Some(cap)) = (w.config.slots, rep.slots_ceiling.filter(|&c| c > 0))
                && !rep.locked_keys.contains("slots")
                && (desired_slots == 0 || desired_slots > cap)
            {
                let asked = if desired_slots == 0 { "unlimited".to_string() } else { desired_slots.to_string() };
                out.push(
                    Check::new(
                        "worker_config",
                        Level::Warn,
                        format!("{} clamps control-plane slots ({asked}) to its local slots_ceiling ({cap})", w.label),
                        Some(format!("wh workers config {} --slots {cap}, or raise slots_ceiling in ~/.config/wheelhouse/worker.json on {}", w.label, w.label)),
                    )
                    .about(subject(w)),
                );
            }
        }
        if online && w.config.revision > 0 {
            let applied = w.config_report.as_ref().map_or(0, |r| r.applied_revision);
            if applied < w.config.revision {
                out.push(
                    Check::new(
                        "worker_config",
                        Level::Warn,
                        format!("{} has not applied config rev {} yet (applied rev {applied})", w.label, w.config.revision),
                        Some(format!("wh workers config {}", w.label)),
                    )
                    .about(subject(w)),
                );
            }
        }
        if online && let Some(agents) = w.caps.as_ref().and_then(|c| c["agents"].as_array()) {
            let missing_hooks: Vec<&str> = agents.iter().filter(|a| a["hooks"].as_bool() == Some(false)).filter_map(|a| a["app"].as_str()).collect();
            if !missing_hooks.is_empty() {
                out.push(
                    Check::new(
                        "worker_config",
                        Level::Warn,
                        format!("{} is missing Wheelhouse hooks for: {}", w.label, missing_hooks.join(", ")),
                        Some(format!("run `wh hooks install` on {}", w.label)),
                    )
                    .about(subject(w)),
                );
            }
        }
    }
}

fn usable_commit(raw: &str) -> Option<&str> {
    let s = raw.trim();
    (!s.is_empty() && !s.eq_ignore_ascii_case("unknown")).then_some(s)
}

/// True when a worker commit and control-plane commit are both known and differ
/// (prefix-compatible hex SHAs of 7+ chars count as the same commit).
pub(crate) fn commits_differ(worker_commit: &str, control_commit: &str) -> bool {
    let (Some(w), Some(c)) = (usable_commit(worker_commit), usable_commit(control_commit)) else {
        return false;
    };
    let (wl, cl) = (w.to_ascii_lowercase(), c.to_ascii_lowercase());
    if wl == cl {
        return false;
    }
    let hex = |s: &str| s.len() >= 7 && s.bytes().all(|b| b.is_ascii_hexdigit());
    !(hex(&wl) && hex(&cl) && (wl.starts_with(&cl) || cl.starts_with(&wl)))
}

/// Worker build commit skew: compares every online/recent non-embedded worker's
/// `config_report.commit` against the control plane's `WH_COMMIT`.
fn worker_version(ws: &[WorkerRow], f: &Facts, out: &mut Vec<Check>) {
    worker_version_against(ws, f, env!("WH_COMMIT"), out);
}

fn worker_version_against(ws: &[WorkerRow], f: &Facts, control_commit: &str, out: &mut Vec<Check>) {
    let Some(cc) = usable_commit(control_commit) else { return };
    for w in ws.iter().filter(|w| w.kind != "embedded" && matches!(w.state.as_str(), "active" | "draining")) {
        let online = w.obs_quality == "current" || w.obs_quality == "stale" || f.links.registered(w.id);
        let recent = w.last_seen_at.as_deref().and_then(|at| age_ms(at, &f.now)).is_some_and(|a| a < 24 * 3600 * 1000);
        if !(online || recent) {
            continue;
        }
        let Some(rep) = &w.config_report else { continue };
        match rep.commit.as_deref() {
            None => {
                out.push(
                    Check::new(
                        "worker_version",
                        Level::Note,
                        format!("{} runs an older build that doesn't report its commit (control plane is {cc})", w.label),
                        Some(format!("On {}: git pull && just update", w.label)),
                    )
                    .about(subject(w)),
                );
            }
            Some(wc) if commits_differ(wc, cc) => {
                out.push(
                    Check::new(
                        "worker_version",
                        Level::Warn,
                        format!("{} is on commit {} (control plane is {cc})", w.label, wc.trim()),
                        Some(format!("On {}: git pull && just update", w.label)),
                    )
                    .about(subject(w)),
                );
            }
            Some(_) => {}
        }
    }
}

/// Quarantined workers: any is `bad`, with why; the clone's remedy.
fn quarantined(c: &Connection, ws: &[WorkerRow], out: &mut Vec<Check>) -> Result<()> {
    for w in ws.iter().filter(|w| w.state == "quarantined") {
        let why: Option<String> = rusqlite::OptionalExtension::optional(c.query_row(
            "SELECT reason FROM exec_audit WHERE action = 'quarantine' AND subject = ?1 ORDER BY rowid DESC LIMIT 1",
            [cs::worker_principal(w.id)],
            |r| r.get::<_, Option<String>>(0),
        ))?
        .flatten();
        out.push(
            Check::new(
                "quarantined_worker",
                Level::Bad,
                format!("{} is quarantined: {}", w.label, why.unwrap_or_else(|| "contradictory evidence".into())),
                Some(format!("wh workers revoke {} --reason TEXT, then on each machine wh worker leave --new-key and enroll it again", w.label)),
            )
            .about(subject(w)),
        );
    }
    Ok(())
}

/// Duplicate Rex: a runtime instance two non-quarantined workers report is
/// `bad`. A duplicate that already quarantined one of the workers is reported
/// by `quarantined` (and `evidence::quarantined_workers`), not twice.
fn duplicate_rex(ws: &[WorkerRow], out: &mut Vec<Check>) {
    let mut by: BTreeMap<String, Vec<&WorkerRow>> = BTreeMap::new();
    for w in ws.iter().filter(|w| w.state != "quarantined") {
        for r in w.caps.as_ref().and_then(|c| c["runtimes"].as_array()).into_iter().flatten() {
            if let Some(i) = r["instance"].as_str().filter(|i| !i.is_empty()) {
                by.entry(i.to_string()).or_default().push(w);
            }
        }
    }
    for (instance, owners) in by.into_iter().filter(|(_, o)| o.len() > 1) {
        let labels: Vec<&str> = owners.iter().map(|w| w.label.as_str()).collect();
        let since = owners.iter().filter_map(|w| w.updated_at.clone()).max();
        out.push(
            Check::new(
                "duplicate_rex",
                Level::Bad,
                format!("{} report the same Rex (host {}): one driver per Rex", labels.join(" and "), &instance[..instance.len().min(12)]),
                Some(format!("wh workers revoke {} --reason TEXT, then wh worker leave --new-key there and enroll it again", labels[labels.len() - 1])),
            )
            .since(since),
        );
    }
}

/// Rex backend: the backend in use and why; `cli` while `auto` with
/// no `WH_REX` is a `note`, `api` not connected is `bad`.
fn rex_backend(f: &Facts, out: &mut Vec<Check>) {
    let Some(w) = &f.worker else { return };
    let used = w.rex.in_use();
    let setting = w.rex.setting();
    let fix = Some("wh worker status says why; the setting is execution.rex".to_string());
    let check = if setting == crate::worker::rex::RexSetting::Api && used.why.starts_with("api: not connected") {
        Check::new("rex_backend", Level::Bad, format!("Rex: {}", used.why), fix)
    } else if setting == crate::worker::rex::RexSetting::Auto && used.backend == "cli" && !f.wh_rex {
        Check::new("rex_backend", Level::Note, format!("Rex: {} (execution.rex is auto)", used.why), fix)
    } else {
        Check::new("rex_backend", Level::Ok, format!("Rex: {}", used.why), None)
    };
    out.push(check);
}

/// A rotation of this Mac's worker's key stuck: its finisher
/// stopped is `bad`. With `pending`, one waiting for an answer is a `note`
/// (that reads the journal: never under the hub lock).
fn rotation(f: &Facts, pending: bool, out: &mut Vec<Check>) {
    let Some(w) = &f.worker else { return };
    if let Some((why, at)) = crate::worker::status::rotation_stopped_since(w, &f.now) {
        out.push(
            Check::new(
                "rotation",
                Level::Bad,
                format!("this worker's new key is stuck: {why}"),
                Some("wh worker status; ask for a new rotation code there (wh workers invite NAME --rotate) and run wh worker rotate".into()),
            )
            .since(Some(at)),
        );
    } else if pending && let Some(p) = w.rotation_pending() {
        out.push(Check::new(
            "rotation",
            Level::Note,
            format!("this worker's new key waits for {} to answer", p.endpoint),
            Some("none: it's sent again until it's answered".into()),
        ));
    }
}

/// Clock skew: a worker refused for its clock in the last hour is `warn`.
fn skew(ws: &[WorkerRow], f: &Facts, out: &mut Vec<Check>) {
    for (w, off) in &f.skew {
        let label = ws.iter().find(|x| x.id == *w).map(|x| x.label.clone()).unwrap_or_else(|| w.short());
        out.push(
            Check::new(
                "clock_skew",
                Level::Warn,
                format!("{label}'s clock is {} this one's: its requests are refused", crate::control::wire::skew_words(*off)),
                Some(format!("fix its clock (System Settings › General › Date & Time, or sntp -sS time.apple.com on {label})")),
            )
            .about(format!("worker:{}", w.hex())),
        );
    }
}

/// Stalled attempts: any Quarantined, any Unknown past `unknown_stall`.
fn stalled(c: &Connection, f: &Facts, out: &mut Vec<Check>) -> Result<()> {
    let mut st = c.prepare("SELECT run_id, n, phase, updated_at FROM exec_attempts WHERE phase <> 'ended' AND phase IN ('quarantined', 'unknown') ORDER BY updated_at")?;
    let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    for (run, n, phase, at) in rows {
        let age = age_ms(&at, &f.now).unwrap_or(0);
        if phase == "unknown" && age < f.unknown_stall.as_millis() as i64 {
            continue;
        }
        let rid = crate::execution::ids::RunId::parse(&run).map_err(|e| anyhow!("{run:?}: {e}"))?;
        let alias = cs::run(c, rid)?.map(|r| r.alias()).unwrap_or_else(|| rid.short());
        let text = if phase == "quarantined" { format!("{alias}.{n} is quarantined") } else { format!("{alias}.{n} has been uncertain for {}", span(age)) };
        out.push(
            Check::new(
                "stalled_attempts",
                Level::Warn,
                text,
                Some(format!("wh run show {alias}, then wh run retry {alias} --supersede or wh run mark-lost {alias} --reason TEXT")),
            )
            .about(format!("run:{run}")),
        );
    }
    Ok(())
}

/// Queued with no eligible worker: queued over 10 min at stage `eligibility`.
fn queued_nowhere(c: &Connection, f: &Facts, out: &mut Vec<Check>) -> Result<()> {
    let mut st = c.prepare("SELECT run_id, docket, ordinal, queued_at FROM exec_runs WHERE status = 'queued' AND queue_stage = 'eligibility' ORDER BY queued_at")?;
    let rows =
        st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, u32>(2)?, r.get::<_, Option<String>>(3)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    for (run, docket, n, at) in rows {
        let Some(age) = at.as_deref().and_then(|a| age_ms(a, &f.now)).filter(|a| *a >= 10 * 60 * 1000) else { continue };
        let alias = format!("{docket}/r{n}");
        out.push(
            Check::new("queued_nowhere", Level::Warn, format!("{alias} has waited {} with no worker it can go to", span(age)), Some(format!("wh run why {alias}")))
                .about(format!("run:{run}")),
        );
    }
    Ok(())
}

/// Accounts at their limit: full, with runs waiting on it for 30 min.
fn accounts(c: &Connection, f: &Facts, out: &mut Vec<Check>) -> Result<()> {
    let waiting: Option<String> = rusqlite::OptionalExtension::optional(c.query_row(
        "SELECT MIN(queued_at) FROM exec_runs WHERE status = 'queued' AND queue_stage = 'permits' HAVING COUNT(*) > 0",
        [],
        |r| r.get(0),
    ))?
    .flatten();
    let Some(since) = waiting.as_deref().and_then(|a| age_ms(a, &f.now)).filter(|a| *a >= 30 * 60 * 1000) else { return Ok(()) };
    for a in &f.settings.accounts {
        let charged = cs::charged(c, &cs::permit_class(&a.name))?;
        if a.max > 0 && charged >= u64::from(a.max) {
            out.push(Check::new(
                "accounts",
                Level::Note,
                format!("the {} account is at its limit ({charged} of {}), and runs have waited on it {}", a.name, a.max, span(since)),
                Some("raise its max in execution.accounts, or wait for its runs to end".into()),
            ));
        }
    }
    Ok(())
}

/// Command backlog: a worker with over 1,000 commands pending.
fn backlog(c: &Connection, ws: &[WorkerRow], out: &mut Vec<Check>) -> Result<()> {
    let mut st = c.prepare("SELECT principal, COUNT(*) FROM exec_outbox WHERE state = 'pending' GROUP BY principal HAVING COUNT(*) > 1000")?;
    let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    for (principal, n) in rows {
        let label = ws.iter().find(|w| cs::worker_principal(w.id) == principal).map(|w| w.label.clone()).unwrap_or_else(|| principal.clone());
        out.push(
            Check::new(
                "command_backlog",
                Level::Warn,
                format!("{label} has {n} commands waiting to be taken: it's unreachable or stuck"),
                Some(format!("wh workers show {label}")),
            )
            .about(principal),
        );
    }
    Ok(())
}

/// Held events, stopped streams: a stream a conflict stopped is `bad` while
/// its attempt isn't Ended (or while a non-revoked worker's principal stream
/// has a conflict marker). Lookups use the partial active-attempts index and
/// `exec_events`'s primary key `(principal, stream, seq)`, never scanning the
/// event store.
fn stopped_streams(c: &Connection, ws: &[WorkerRow], out: &mut Vec<Check>) -> Result<()> {
    // 1. Live (non-ended) attempts with a `!conflict` marker.
    let mut live_st = c.prepare("SELECT run_id, n, worker_id FROM exec_attempts WHERE phase <> 'ended' AND worker_id IS NOT NULL ORDER BY worker_id, run_id, n")?;
    let live: Vec<(String, u32, String)> = live_st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut marker = c.prepare("SELECT MIN(received_at) FROM exec_events WHERE principal = ?1 AND stream = ?2")?;
    for (run_id, n, wid) in live {
        let Ok(wid) = WorkerId::parse(&wid) else { continue };
        let Some(w) = ws.iter().find(|w| w.id == wid) else { continue };
        let principal = cs::worker_principal(w.id);
        let stream = format!("attempt:{run_id}.{n}!conflict");
        let at: Option<String> = marker.query_row([&principal, &stream], |r| r.get(0))?;
        let Some(at) = at else { continue };
        let alias = stream_alias(c, &format!("attempt:{run_id}.{n}"))?.unwrap_or_else(|| format!("attempt:{run_id}.{n}"));
        out.push(
            Check::new(
                "stopped_streams",
                Level::Bad,
                format!("{}'s events for {alias} stopped at a conflict: that attempt is quarantined", w.label),
                Some(format!("wh run show {alias}; then inspect {}", w.label)),
            )
            .about(subject(w))
            .since(Some(at)),
        );
    }
    // 2. A non-revoked worker's principal stream stopped at a conflict.
    for w in ws {
        let principal = cs::worker_principal(w.id);
        let at: Option<String> = marker.query_row([&principal, "principal!conflict"], |r| r.get(0))?;
        let Some(at) = at else { continue };
        out.push(
            Check::new(
                "stopped_streams",
                Level::Bad,
                format!("{}'s events for principal stopped at a conflict", w.label),
                Some(format!("wh workers show {}; then inspect {}", w.label, w.label)),
            )
            .about(subject(w))
            .since(Some(at)),
        );
    }
    // 3. A non-revoked provider's principal stream stopped at a conflict.
    let mut prov_st = c.prepare("SELECT provider_id, label FROM exec_providers WHERE state <> 'revoked' ORDER BY label")?;
    let provs: Vec<(String, String)> = prov_st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    for (pid, label) in provs {
        let principal = format!("provider:{pid}");
        let at: Option<String> = marker.query_row([&principal, "principal!conflict"], |r| r.get(0))?;
        let Some(at) = at else { continue };
        out.push(
            Check::new(
                "stopped_streams",
                Level::Bad,
                format!("provider {label}'s events for principal stopped at a conflict"),
                Some(format!("wh providers show {label}; then inspect provider {label}")),
            )
            .about(principal)
            .since(Some(at)),
        );
    }
    Ok(())
}

/// An attempt stream's alias (`D-12/r2.1`), from `attempt:<run>.<n>`.
fn stream_alias(c: &Connection, stream: &str) -> Result<Option<String>> {
    let Some((run, n)) = stream.strip_prefix("attempt:").and_then(|s| s.rsplit_once('.')) else { return Ok(None) };
    let Ok(rid) = crate::execution::ids::RunId::parse(run) else { return Ok(None) };
    Ok(cs::run(c, rid)?.map(|r| format!("{}.{n}", r.alias())))
}

/// Change feed: its epoch, floor and newest change; subjects it
/// couldn't read lately; resends found at or below an event floor.
fn feed(c: &Connection, f: &Facts, out: &mut Vec<Check>) -> Result<()> {
    let epoch: Option<String> = rusqlite::OptionalExtension::optional(c.query_row("SELECT v FROM meta WHERE k = ?1", [cs::META_CHANGES_EPOCH], |r| r.get(0)))?;
    let floor = crate::control::compact::changes_floor(c)?;
    let (rows, newest): (i64, Option<i64>) = c.query_row("SELECT COUNT(*), MAX(seq) FROM exec_changes", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    out.push(Check::new(
        "change_feed",
        Level::Ok,
        format!(
            "change feed: epoch {}, {rows} changes kept, newest {}, compacted below {floor}",
            epoch.as_deref().map(|e| &e[..e.len().min(8)]).unwrap_or("?"),
            newest.unwrap_or(0)
        ),
        None,
    ));
    if !f.unreadable.is_empty() {
        out.push(Check::new(
            "unreadable_subjects",
            Level::Warn,
            format!(
                "the change feed couldn't read {} subject{} lately and sent them as removals; the last: {}",
                f.unreadable.len(),
                if f.unreadable.len() == 1 { "" } else { "s" },
                f.unreadable[f.unreadable.len() - 1]
            ),
            Some("wh logs | grep 'changes:' has each one's correlation".into()),
        ));
    }
    if f.below_floor > 0 {
        out.push(Check::new(
            "below_floor",
            Level::Note,
            format!(
                "{} event{} resent at or below a compacted floor since the hub started: acknowledged, nothing admitted",
                f.below_floor,
                if f.below_floor == 1 { "" } else { "s" }
            ),
            Some("none: a worker restored from an old backup resends them; its Register reconciles it".into()),
        ));
    }
    Ok(())
}

/// The event store: over 1 GB of event bytes is `warn`.
fn event_store(c: &Connection, out: &mut Vec<Check>) -> Result<()> {
    let bytes: i64 = c.query_row("SELECT COALESCE(SUM(length(bytes)), 0) FROM exec_events", [], |r| r.get(0))?;
    if bytes > 1_000_000_000 {
        out.push(Check::new(
            "event_store",
            Level::Warn,
            format!("worker events take {} MB in the store", bytes / 1_000_000),
            Some("lower execution.events_drop, so compaction drops old events sooner".into()),
        ));
    }
    Ok(())
}

/// Disk: a worker under `execution.min_disk` is `warn` (an unknown amount passes).
fn disk(ws: &[WorkerRow], f: &Facts, out: &mut Vec<Check>) {
    let min = f.settings.min_disk_mb;
    if min == 0 {
        return;
    }
    for w in ws {
        let reported = f.links.capacity(w.id).map(|c| c.disk_free_mb).filter(|mb| *mb > 0);
        let reported = reported.or_else(|| w.caps.as_ref().and_then(|c| c["limits"]["disk_free_mb"].as_u64()).filter(|mb| *mb > 0));
        if let Some(mb) = reported.filter(|mb| *mb < min) {
            out.push(
                Check::new("disk", Level::Warn, format!("{} has {mb} MB free, under execution.min_disk ({min} MB)", w.label), Some(format!("free space on {}", w.label)))
                    .about(subject(w)),
            );
        }
    }
}

/// Owner client auth: reports active `whown1_` owner tokens and whether
/// `hub.require_owner_token` is enabled.
fn auth(c: &Connection, f: &Facts, out: &mut Vec<Check>) -> Result<()> {
    let active: i64 = c.query_row("SELECT COUNT(*) FROM exec_owner_tokens WHERE revoked_at IS NULL", [], |r| r.get(0)).unwrap_or(0);
    let plural = if active == 1 { "" } else { "s" };
    match (f.hub_require_owner_token, active) {
        (true, 0) => {
            out.push(Check::new("auth", Level::Bad, "hub.require_owner_token is on, but no active owner tokens exist", Some("wh auth token create --label laptop --save".into())))
        }
        (true, n) => out.push(Check::new("auth", Level::Ok, format!("{n} active owner token{plural}; remote owner API requires bearer auth"), None)),
        (false, 0) => {
            out.push(Check::new("auth", Level::Note, "no owner tokens issued yet (hub.require_owner_token is off)", Some("wh auth token create --label laptop --save".into())))
        }
        (false, n) => out.push(Check::new("auth", Level::Ok, format!("{n} active owner token{plural} (hub.require_owner_token is off)"), None)),
    }
    Ok(())
}

/// Control-plane repos: warns if any configured Review/Build repo has neither
/// a local checkout nor a headless bare mirror on this control plane yet.
fn control_repos(f: &Facts, out: &mut Vec<Check>) {
    if f.control_repos.is_empty() {
        return;
    }
    let mut missing = 0usize;
    for (repo, checkout) in &f.control_repos {
        let ready = crate::control::bundles::resolve_repo_dir(repo, Some(checkout.as_path()), &f.state_dir).is_some();
        if !ready {
            missing += 1;
            out.push(Check::new(
                "control_repos",
                Level::Warn,
                format!("{repo} has no local checkout or bare mirror on this control plane yet"),
                Some(format!("configure a checkout or let the control plane mirror {repo} under mirrors/ on first Review/Build")),
            ));
        }
    }
    if missing == 0 {
        let n = f.control_repos.len();
        out.push(Check::new("control_repos", Level::Ok, format!("{n} control-plane repo{} ready", if n == 1 { "" } else { "s" }), None));
    }
}

/// Invites: unused ones past their expiry are a `note`.
fn invites(c: &Connection, f: &Facts, out: &mut Vec<Check>) -> Result<()> {
    let mut st = c.prepare("SELECT label FROM exec_invites WHERE used_at IS NULL AND expires_at < ?1 ORDER BY expires_at")?;
    let labels = st.query_map([&f.now], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    if !labels.is_empty() {
        out.push(Check::new(
            "invites",
            Level::Note,
            format!("{} invite{} expired unused ({})", labels.len(), if labels.len() == 1 { "" } else { "s" }, labels.join(", ")),
            Some("none: they're dead".into()),
        ));
    }
    Ok(())
}

/// Effects: publisher alerts (auth expired, rate limited,
/// gh socket refusal / local failure), kill switch held, stuck Sending rows
/// past the 60 s deadline, and Unknown effects over 10 min.
fn effects(c: &Connection, f: &Facts, out: &mut Vec<Check>) -> Result<()> {
    use crate::control::publisher::AlertKind;
    for a in &f.publisher_alerts {
        let (level, fix) = match a.kind {
            AlertKind::AuthExpired => (Level::Bad, "gh auth login".to_string()),
            AlertKind::RateLimit => (Level::Warn, "wait for GitHub's rate limit to reset; wh effect ls shows waiting effects".to_string()),
            AlertKind::GhSocket => {
                let dir = crate::paths::tilde(&crate::control::publisher::push::gh_config_dir(&crate::paths::state_dir()).to_string_lossy());
                (Level::Bad, format!("restart the hub (wh up) so it rewrites {dir}, or inspect that folder"))
            }
            AlertKind::LocalFailure => (Level::Bad, "wh logs | grep 'publisher:' says why".to_string()),
            AlertKind::BootFailed => (Level::Bad, "wh logs | grep 'publisher:' says why; fix the issue or restart the hub (wh up)".to_string()),
        };
        out.push(Check::new("effects", level, a.text.clone(), Some(fix)).since(Some(a.since.clone())));
    }
    if !f.settings.publisher_on {
        out.push(Check::new(
            "effects",
            Level::Note,
            "publisher is held (execution.publisher = hold): authorized effects wait until it's on",
            Some("wh settings set execution.publisher on".into()),
        ));
    }
    let mut st = c.prepare(
        "SELECT effect_id, kind, docket, target, state, COALESCE(sent_at, updated_at)
         FROM exec_effects
         WHERE state IN ('unknown', 'sending')
         ORDER BY created_at, effect_id",
    )?;
    let rows = st
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, kind, docket, target, state, since) in rows {
        let Some(age) = age_ms(&since, &f.now) else { continue };
        let short = &id[..id.len().min(8)];
        let kind_words = kind.replace('_', " ");
        if state == "sending" && age >= 2 * 60 * 1000 {
            out.push(
                Check::new(
                    "effects",
                    Level::Bad,
                    format!("effect {short} ({docket} {kind_words} on {target}) has been sending for {} (past the 60 s deadline)", span(age)),
                    Some(format!("wh effect show {short}; restart the hub (wh up) so the publisher moves it to unknown")),
                )
                .about(format!("effect:{id}"))
                .since(Some(since)),
            );
        } else if state == "unknown" && age >= 10 * 60 * 1000 {
            out.push(
                Check::new(
                    "effects",
                    Level::Bad,
                    format!("effect {short} ({docket} {kind_words} on {target}) has been unknown for {}", span(age)),
                    Some(format!("wh effect show {short}, then wh effect resolve {short} --as confirmed|failed --reason TEXT")),
                )
                .about(format!("effect:{id}"))
                .since(Some(since)),
            );
        }
    }
    Ok(())
}

/// Lineages: parked lineages or moving lineages stuck
/// over 10 min without restoring on a worker.
fn lineages(c: &Connection, f: &Facts, out: &mut Vec<Check>) -> Result<()> {
    let mut st = c.prepare("SELECT lineage, docket, state, reason, updated_at FROM exec_lineages WHERE state IN ('parked', 'moving') ORDER BY updated_at, lineage")?;
    let rows = st
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?, r.get::<_, String>(4)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (lineage, docket, state, reason, updated_at) in rows {
        if state == "parked" {
            let why = reason.as_deref().map(|r| r.replace('_', " ")).unwrap_or_else(|| "checkpoint incomplete".into());
            out.push(
                Check::new("lineages", Level::Warn, format!("{lineage} ({docket}) is parked ({why})"), Some(format!("wh lineage show {lineage}")))
                    .about(format!("lineage:{lineage}"))
                    .since(Some(updated_at)),
            );
        } else if state == "moving"
            && let Some(age) = age_ms(&updated_at, &f.now).filter(|a| *a >= 10 * 60 * 1000)
        {
            out.push(
                Check::new(
                    "lineages",
                    Level::Warn,
                    format!("{lineage} ({docket}) has been moving for {} without restoring", span(age)),
                    Some(format!("wh lineage show {lineage}")),
                )
                .about(format!("lineage:{lineage}"))
                .since(Some(updated_at)),
            );
        }
    }
    Ok(())
}

// ---- the route and the attention list ----------------------------------------------------

/// Every check, the facts taken under the lock and the store read on a
/// reader (or under the lock, for a store in memory).
pub fn all(shared: &Shared) -> Result<Vec<Check>> {
    let f = Facts::of(shared);
    let readers = shared.lock().store.readers();
    match readers.read(|c| checks(c, &f))? {
        Some(v) => Ok(v),
        None => checks(shared.lock().store.conn(), &f),
    }
}

/// `GET /api/v1/doctor`: `{checks: [Check]}`.
pub fn routes() -> Router<Shared> {
    Router::new().route("/api/v1/doctor", get(doctor_route))
}

async fn doctor_route(State(shared): State<Shared>) -> Response {
    match tokio::task::spawn_blocking(move || all(&shared)).await {
        Ok(Ok(checks)) => axum::Json(json!({ "checks": checks })).into_response(),
        Ok(Err(e)) => unavailable(&format!("{e:#}")),
        Err(e) => unavailable(&e.to_string()),
    }
}

fn unavailable(why: &str) -> Response {
    let e = crate::control::accept::api_error(crate::execution::codes::ErrorCode::Unavailable, "Wheelhouse couldn't read its fleet just now. Try again.");
    say!("doctor: the fleet checks failed ({}): {why}", e.correlation);
    (axum::http::StatusCode::SERVICE_UNAVAILABLE, axum::Json(json!({ "error": e }))).into_response()
}

/// The fleet's attention items (`wh doctor`'s bad fleet lines as items),
/// under the hub lock the attention list holds: only the cheap
/// checks, and not a quarantined worker (`evidence` lists those already).
/// Each `{docket: null, title, kind: "fleet", check, text, at, actions}`.
pub fn attention(core: &crate::hub::Core) -> Vec<Value> {
    let f = Facts {
        now: core.clock.wall(),
        links: core.workers.clone(),
        worker: core.runs.worker.clone(),
        linked: core.runs.linked(),
        settings: crate::settings::registry::execution_settings_from(&Value::Null),
        unknown_stall: Duration::MAX,
        wh_rex: true,
        skew: BTreeMap::new(),
        unreadable: Vec::new(),
        below_floor: 0,
        publisher_alerts: Vec::new(),
        hub_require_owner_token: false,
        control_repos: BTreeMap::new(),
        state_dir: std::path::PathBuf::new(),
        control_key_algorithm: None,
    };
    let c = core.store.conn();
    let read = || -> Result<Vec<Check>> {
        let ws = workers(c)?;
        let mut out = Vec::new();
        reporting(&ws, &f, &mut out);
        duplicate_rex(&ws, &mut out);
        rotation(&f, false, &mut out);
        // Stopped streams whose attempt isn't Ended: O(live attempts) PK lookups
        // on exec_events, clearing immediately once resolved.
        stopped_streams(c, &ws, &mut out)?;
        Ok(out)
    };
    match read() {
        Ok(checks) => checks
            .into_iter()
            .filter(|c| c.level == Level::Bad)
            .map(|c| {
                let title = c.subject.as_deref().and_then(|s| {
                    if let Some(w) = s.strip_prefix("worker:") {
                        WorkerId::parse(w).ok().and_then(|w| cs::worker(core.store.conn(), w).ok().flatten()).map(|w| w.label)
                    } else if let Some(p) = s.strip_prefix("provider:") {
                        crate::execution::ids::ProviderId::parse(p).ok().and_then(|p| cs::provider(core.store.conn(), p).ok().flatten()).map(|p| p.label)
                    } else {
                        None
                    }
                });
                json!({
                    "docket": null, "title": title.unwrap_or_else(|| "fleet".into()), "kind": "fleet", "check": c.check, "text": c.text,
                    "at": c.since, "subject": c.subject, "actions": c.fix.into_iter().collect::<Vec<_>>(),
                })
            })
            .collect(),
        Err(e) => {
            say!("doctor: the fleet's attention items can't be read: {e:#}");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests;
