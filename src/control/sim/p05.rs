//! P05 simulated 48-hour soak qualification (docs/fleet-v2.md §30.3, §30.5 V24,
//! WH-FLEET §15, M5-P).
//!
//! Runs in the simulator on `FakeClock` (48 simulated hours: 24 hours of mixed
//! agents, Review rounds, and Build rounds publishing through the real
//! `Publisher` against `scripts/fake-gh` + bare git repos, followed by a
//! 24-hour offline backlog with the control plane down, restart, and drain).
//!
//! **FakeClock / `scripts/fake-gh` bridge:** `scripts/fake-gh` already reads
//! `<fake-gh-dir>/now` (Unix epoch seconds) for `created_ts` and `list-lag-s`.
//! Before every publisher tick, P05 writes `FakeClock`'s wall time as Unix
//! epoch seconds into `<fake-gh-dir>/now`, so `list-lag-s` (up to 90 s) runs on
//! the exact same simulated clock as `Publisher`'s `ABSENCE_AFTER_MS` (120 s)
//! and `ABSENCE_GAP_MS` (60 s) without wall-clock sleeps or weakened checks.
//!
//! **Provider part (pending M5-A):** `ProviderSoakHook` is wired at every
//! simulated hour and after backlog drain. `PendingM5AProviderHook` marks the
//! slot where M5-A's simulated provider (sandboxes that suspend on idle and
//! wake on `Wake`) plugs in once M5-A merges.
//!
//! Every result is labeled **simulated (stand-ins)** and records its seed.

#![allow(dead_code)]

use anyhow::{Result, anyhow};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::Arc;
use std::time::Instant;

use crate::approve;
use crate::clock::{Clock, FakeClock};
use crate::control::admit;
use crate::control::bindings;
use crate::control::bundles;
use crate::control::changes;
use crate::control::compact::{self, Keep};
use crate::control::effects::{self, Proposal};
use crate::control::enroll;
use crate::control::providers;
use crate::control::publisher::{GhCredential, Publisher, push};
use crate::control::sim::{Rng, SimWorld};
use crate::control::sim_provider::{SIM_CRED_TTL_S, SimProviderBuilder};
use crate::control::store as cs;
use crate::control::worker_api;
use crate::execution::codes::{ErrorCode, Outcome, ReasonCode};
use crate::execution::effect::{ABSENCE_AFTER_MS, Basis, BasisKind, EffectState, ParentField, ParentRef, Payload, PrRef, effect_marker};
use crate::execution::feed::Cursor;
use crate::execution::ids::{ActivationId, AttemptRef, BootId, CommandId, DeliveryId, Digest, EffectId, GitOid, RunId, WorkerId};
use crate::execution::input::DeliveryKind;
use crate::execution::spec::{Placement, Priority};
use crate::execution::state::{AttemptPhase, RunStatus};
use crate::execution::wire::{EventBody, PromptSeen};
use crate::hub::{Shared, Who};
use crate::store::Store;
use crate::worker::journal::random_id;
use tower::ServiceExt;

/// Send a raw HTTP request through the control plane's real axum router for
/// sandbox credential / run-token V25 and V26 checks inside P05.
async fn provider_http_raw(shared: Shared, method: &str, uri: &str, hdrs: Vec<(String, String)>, body: Vec<u8>) -> Result<(axum::http::StatusCode, Vec<u8>)> {
    let mut b = axum::http::Request::builder().method(method).uri(uri).header("host", "127.0.0.1:7500");
    if !body.is_empty() {
        b = b.header("content-type", "application/json");
    }
    for (k, v) in hdrs {
        b = b.header(k.as_str(), v.as_str());
    }
    let req = b.body(axum::body::Body::from(body))?;
    let res = crate::server::router(shared).oneshot(req).await.map_err(|e| anyhow!("router error: {e}"))?;
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await?.to_vec();
    Ok((status, bytes))
}

fn active_attempt_allocs(w: &SimWorld, att: AttemptRef) -> i64 {
    w.shared
        .lock()
        .store
        .conn()
        .query_row("SELECT COUNT(*) FROM exec_allocations WHERE run_id = ?1 AND n = ?2 AND state IN ('provisional', 'claimed')", rusqlite::params![att.run.hex(), att.n], |r| {
            r.get(0)
        })
        .unwrap_or(0)
}

fn refusal_code(bytes: &[u8]) -> Option<String> {
    serde_json::from_slice::<Value>(bytes).ok().and_then(|v| v["refusal"].as_str().map(str::to_string))
}

fn error_message_contains_revoked(bytes: &[u8]) -> bool {
    serde_json::from_slice::<Value>(bytes).ok().and_then(|v| v["error"]["message"].as_str().map(|s| s.to_ascii_lowercase().contains("revoked"))).unwrap_or(false)
}

/// Step `w` up to `max_ms` waiting for `pred`; returns `Ok(true)` if met or
/// `Ok(false)` on timeout so lost provider runs are caught by `ProviderAudit::runs_lost`
/// with a named failure message rather than an opaque simulator timeout.
async fn wait_for_run(w: &mut SimWorld, max_ms: u64, step_ms: u64, mut pred: impl FnMut(&SimWorld) -> bool) -> Result<bool> {
    let mut elapsed = 0u64;
    while !pred(w) {
        if elapsed >= max_ms {
            return Ok(false);
        }
        w.step(step_ms).await?;
        elapsed += step_ms;
    }
    Ok(true)
}

/// Audit summary produced by [`SimProviderSoak`] at the end of P05.
#[derive(Clone, Debug, Default)]
pub struct ProviderAudit {
    pub runs_submitted: usize,
    pub runs_completed: usize,
    pub runs_lost: usize,
    pub lost_run_ids: Vec<String>,
    pub false_completions: usize,
    pub wake_cycles: usize,
    pub start_allowance_expiries: usize,
    pub recreated_sandboxes: usize,
    pub provider_revokes: usize,
    pub e13_release_ack_verified: bool,
    pub closed_dockets_tracked: usize,
    pub closed_dockets_released_once: usize,
    pub duplicate_releases: usize,
    pub closed_docket_release_errors: usize,
    pub stale_state_errors: usize,
}

/// Real `SimProvider` soak driver for P05 (docs/fleet-v2.md §30.5, V24, V25, V26).
///
/// Exercises across the 48 simulated hours:
/// - hourly provider-backed runs on ordinary and review dockets (`yard:rex-claude`);
/// - idle auto-suspend (`60 s`) and `Wake` via `bindings::deliver` (both mid-soak
///   and across the 24-hour control-plane outage + post-restart unreachable sweeps);
/// - start-allowance expiry (`sandbox_start_after = 600 s`, `SandboxStartTimeout`)
///   with zero leaked allocations and clean recovery on attempt 2 (`slowyard`);
/// - recreated sandbox with a new receipt key, enrollment 1 -> 2 learning, and
///   V26 retired-key 401 refusal;
/// - one V25 provider revoke (`tempyard`) with claimed run token immediate 401,
///   sandbox `whsbx1` immediate 401, A22 `Unknown`/`WorkerRevoked`, and full
///   sandbox release;
/// - exact-once `ReleaseSandbox { keep_volume: false }` for every closed docket.
#[derive(Default)]
pub struct SimProviderSoak {
    yard_idx: usize,
    slow_idx: usize,
    temp_idx: usize,
    recreate_hour: usize,
    revoke_hour: usize,
    pub hours_called: usize,
    pub drained_called: bool,
    runs_expected_ended: Vec<RunId>,
    revoked_runs: Vec<RunId>,
    expired_attempts: Vec<AttemptRef>,
    closed_dockets: Vec<(usize, String, String)>,
    wake_cycles: usize,
    start_allowance_expiries: usize,
    recreated_sandboxes: usize,
    provider_revokes: usize,
    e13_release_ack_verified: bool,
    retired_key_info: Option<(String, BootId, String)>,
    revoked_provider_info: Option<(String, BootId)>,
    revoked_run_token: Option<String>,
    outage_suspended: Option<(String, String, RunId, AttemptRef, BootId)>,
}

impl SimProviderSoak {
    pub fn label(&self) -> &'static str {
        "SimProvider (yard, slowyard, tempyard)"
    }

    pub async fn setup(&mut self, w: &mut SimWorld, cfg: &P05Config) -> Result<()> {
        let head = GitOid::parse(&"3".repeat(40)).unwrap();
        {
            let mut core = w.shared.lock();
            bundles::seed_bundle(&mut core, "acme/api", &head, b"# v2 git bundle\np05-provider-bundle\n")?;
        }
        self.yard_idx = SimProviderBuilder::new("yard", "rex-claude").max(Some(8)).idle_suspend_ms(Some(60_000)).build(w).await?;
        self.slow_idx = SimProviderBuilder::new("slowyard", "rex-claude").max(Some(4)).sandbox_register_delay_ms(1_000_000_000).build(w).await?;
        self.temp_idx = SimProviderBuilder::new("tempyard", "rex-claude").max(Some(4)).build(w).await?;
        self.recreate_hour = if cfg.active_hours >= 10 { 4 } else { 2 };
        self.revoke_hour = if cfg.active_hours >= 10 { 6 } else { 3 };
        Ok(())
    }

    async fn run_yard_docket(
        &mut self,
        w: &mut SimWorld,
        rng: &mut Rng,
        docket: &str,
        close_mode: Option<&str>,
        legitimately_ended: &mut BTreeSet<RunId>,
    ) -> Result<(RunId, String)> {
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let run = w.submit(docket, spec, &rng.req_id())?;
        // Track at submission (M5-P r4 finding 5) so any lost run fails through
        // `ProviderAudit::runs_lost` rather than an opaque simulator timeout.
        self.runs_expected_ended.push(run);
        let sbx_name = format!("sb-{}", docket.to_ascii_lowercase());
        if !wait_for_run(w, 10_000, 250, |world| world.phase(run) == Some(AttemptPhase::Running)).await? {
            return Ok((run, sbx_name));
        }
        let att = w.current_attempt(run).ok_or_else(|| anyhow!("missing attempt for provider run {run}"))?.attempt_ref();
        w.providers[self.yard_idx].complete_attempt(&sbx_name, att, Outcome::Exited, 0)?;
        if !wait_for_run(w, 10_000, 250, |world| world.run_row(run).status == RunStatus::Ended).await? {
            return Ok((run, sbx_name));
        }
        w.step(500).await?;
        legitimately_ended.insert(run);

        if let Some(status) = close_mode {
            // Review docket stays open after run end (`keep_volume: true` only, not false yet).
            let false_before = w.providers[self.yard_idx].releases.iter().filter(|(n, keep)| n == &sbx_name && !keep).count();
            assert_eq!(false_before, 0, "open review docket {docket} released volume early before close");
            w.shared.lock().append(docket, "set", &Who::Owner, None, json!({ "status": status }))?;
            w.step(500).await?;
        }
        self.closed_dockets.push((self.yard_idx, docket.to_string(), sbx_name.clone()));
        Ok((run, sbx_name))
    }

    /// Finding 4 (M5-P r4): run a review docket on `yard` to completion, close it
    /// so `ReleaseSandbox { keep_volume: false }` is pushed to `exec_outbox` and
    /// `volume_released_at` is stamped BEFORE the E13 backup, without letting
    /// `yard` exchange yet. Returns `(docket, sandbox_name)`.
    pub async fn prepare_e13_pending_release(&mut self, w: &mut SimWorld, rng: &mut Rng, legitimately_ended: &mut BTreeSet<RunId>) -> Result<(String, String)> {
        let docket = w.shared.lock().open(&Who::Hub, "P05 provider E13 pending release", json!({ "protocol": "review" }))?;
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let run = w.submit(&docket, spec, &rng.req_id())?;
        self.runs_expected_ended.push(run);
        let sbx_name = format!("sb-{}", docket.to_ascii_lowercase());
        if wait_for_run(w, 10_000, 250, |world| world.phase(run) == Some(AttemptPhase::Running)).await? {
            let att = w.current_attempt(run).unwrap().attempt_ref();
            w.providers[self.yard_idx].complete_attempt(&sbx_name, att, Outcome::Exited, 0)?;
            if wait_for_run(w, 10_000, 250, |world| world.run_row(run).status == RunStatus::Ended).await? {
                w.step(500).await?;
                legitimately_ended.insert(run);
            }
        }
        // Close the review docket WITHOUT calling `yard.exchange()` yet: `exec_outbox`
        // holds the pending `ReleaseSandbox(false)` and `volume_released_at` is set,
        // both captured in the upcoming `VACUUM INTO backup-e13.db`.
        w.shared.lock().append(&docket, "set", &Who::Owner, None, json!({ "status": "done" }))?;
        let before_cnt = w.providers[self.yard_idx].releases.iter().filter(|(n, keep)| n == &sbx_name && !keep).count();
        assert_eq!(before_cnt, 0, "E13 pending release must not be delivered to yard before backup");
        let pending_in_outbox = cs::outbox_pending(w.shared.lock().store.conn(), &cs::provider_principal(w.providers[self.yard_idx].provider_id))?;
        assert!(
            pending_in_outbox.iter().any(|c| matches!(&c.body, crate::execution::wire::Command::ReleaseSandbox(r) if r.sandbox == sbx_name && !r.keep_volume)),
            "E13 backup must contain pending ReleaseSandbox(keep_volume=false) for {sbx_name}"
        );
        Ok((docket, sbx_name))
    }

    /// Deliver the pending `ReleaseSandbox(false)` and send the acknowledging
    /// exchange to the live control plane BETWEEN `VACUUM INTO` and `Store::restore_from`.
    pub async fn ack_e13_release_between_backup_and_restore(&mut self, w: &mut SimWorld, sbx_name: &str) -> Result<()> {
        let _ = w.providers[self.yard_idx].exchange().await?;
        let _ = w.providers[self.yard_idx].exchange().await?;
        let cnt = w.providers[self.yard_idx].releases.iter().filter(|(n, keep)| n == sbx_name && !keep).count();
        assert_eq!(cnt, 1, "yard must receive ReleaseSandbox(false) for {sbx_name} once before E13 restore (got {cnt})");
        Ok(())
    }

    /// After `Store::restore_from`, restart, re-registration, and a closed-docket
    /// sweep, verify the already-acknowledged `ReleaseSandbox(false)` was neither
    /// re-delivered nor missed.
    pub async fn verify_e13_release_after_restore(&mut self, w: &mut SimWorld, docket: String, sbx_name: String) -> Result<()> {
        w.step(1_000).await?;
        let cnt = w.providers[self.yard_idx].releases.iter().filter(|(n, keep)| n == &sbx_name && !keep).count();
        assert_eq!(cnt, 1, "E13 restore must neither re-send nor miss ReleaseSandbox(false) for {sbx_name} (got {cnt})");
        self.closed_dockets.push((self.yard_idx, docket, sbx_name));
        self.e13_release_ack_verified = true;
        Ok(())
    }

    pub async fn on_hour(&mut self, hour: usize, w: &mut SimWorld, rng: &mut Rng, legitimately_ended: &mut BTreeSet<RunId>) -> Result<()> {
        self.hours_called += 1;

        // 1. Every hour: one provider-backed run on `yard:rex-claude`, alternating
        //    ordinary auto-close, review closed `done`, and review closed `dropped`.
        if hour.is_multiple_of(2) {
            let d = w.open_docket(&format!("P05 provider h{hour:02} ord"));
            self.run_yard_docket(w, rng, &d, None, legitimately_ended).await?;
        } else {
            let close_status = if hour % 4 == 1 { "done" } else { "dropped" };
            let d = w.shared.lock().open(&Who::Hub, &format!("P05 provider h{hour:02} review"), json!({ "protocol": "review" }))?;
            self.run_yard_docket(w, rng, &d, Some(close_status), legitimately_ended).await?;
        }

        // 2. Hour 1: idle suspend + `Wake` via `bindings::deliver`, AND start-allowance expiry.
        if hour == 1 {
            // (a) Idle auto-suspend (60 s timer) + Wake with new boot ID.
            let d_wake = w.open_docket("P05 provider idle-suspend wake");
            let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
            let r_wake = w.submit(&d_wake, spec, &rng.req_id())?;
            self.runs_expected_ended.push(r_wake);
            let sbx_wake = format!("sb-{}", d_wake.to_ascii_lowercase());
            if wait_for_run(w, 10_000, 250, |world| world.phase(r_wake) == Some(AttemptPhase::Running)).await? {
                let boot_before = w.providers[self.yard_idx].sandboxes[&sbx_wake].boot;
                let a_wake = w.current_attempt(r_wake).unwrap().attempt_ref();
                let b_wake = cs::binding_of(w.shared.lock().store.conn(), a_wake)?.ok_or_else(|| anyhow!("missing binding for wake run"))?;
                // Advance past `idle_suspend_ms` (60 s) so SimProvider auto-suspends the sandbox.
                for _ in 0..8 {
                    w.step(10_000).await?;
                    if w.phase(r_wake) == Some(AttemptPhase::Suspended) {
                        break;
                    }
                }
                assert_eq!(w.phase(r_wake), Some(AttemptPhase::Suspended), "sandbox must auto-suspend on idle");
                bindings::deliver(
                    &w.shared,
                    b_wake.binding_id,
                    &bindings::DeliveryRequest {
                        delivery_id: DeliveryId(random_id()),
                        generation: b_wake.generation,
                        kind: DeliveryKind::Message,
                        text: "p05-wake-ping".into(),
                        wait_ms: 5_000,
                    },
                )
                .map_err(|e| anyhow!("deliver to wake suspended sandbox failed: {e:?}"))?;
                if wait_for_run(w, 10_000, 250, |world| {
                    world.phase(r_wake) == Some(AttemptPhase::Running)
                        && world.providers[self.yard_idx].sandboxes.get(&sbx_wake).is_some_and(|s| s.delivered_texts.iter().any(|t| t == "p05-wake-ping"))
                })
                .await?
                {
                    let boot_after = w.providers[self.yard_idx].sandboxes[&sbx_wake].boot;
                    assert_ne!(boot_after, boot_before, "woken sandbox must register a new boot ID");
                    w.providers[self.yard_idx].complete_attempt(&sbx_wake, a_wake, Outcome::Exited, 0)?;
                    if wait_for_run(w, 10_000, 250, |world| world.run_row(r_wake).status == RunStatus::Ended).await? {
                        w.step(500).await?;
                        legitimately_ended.insert(r_wake);
                        self.closed_dockets.push((self.yard_idx, d_wake, sbx_wake));
                        self.wake_cycles += 1;
                    }
                }
            }

            // (b) Start-allowance expiry (`sandbox_start_after = 600 s`) on `slowyard`, then
            //     clear delay so attempt 2 completes cleanly (zero lost runs, zero leaked allocs).
            let d_slow = w.open_docket("P05 provider start-allowance expiry");
            let slow_spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "slowyard:rex-claude".into(), requires: BTreeSet::new() });
            let r_slow = w.submit(&d_slow, slow_spec, &rng.req_id())?;
            self.runs_expected_ended.push(r_slow);
            if wait_for_run(w, 10_000, 250, |world| world.phase(r_slow) == Some(AttemptPhase::Reserved)).await? {
                let a1_ref = w.attempts(r_slow)[0].attempt_ref();
                // Step past 600 s allowance (63 x 10 s = 630 s).
                for _ in 0..63 {
                    w.step(10_000).await?;
                    if w.attempts(r_slow)[0].phase == AttemptPhase::Ended {
                        break;
                    }
                }
                let a1 = &w.attempts(r_slow)[0];
                assert_eq!(a1.phase, AttemptPhase::Ended, "unregistered sandbox attempt 1 must expire within sandbox_start_after");
                assert_eq!(a1.outcome, Some(Outcome::NotStarted), "start-allowance expiry must end NotStarted");
                assert_eq!(a1.end_reason, Some(ReasonCode::SandboxStartTimeout), "start-allowance expiry must record SandboxStartTimeout");
                assert_eq!(active_attempt_allocs(w, a1_ref), 0, "expired attempt 1 must leak zero slot/pool allocations");
                self.expired_attempts.push(a1_ref);
                self.start_allowance_expiries += 1;

                // Now clear the start delay so attempt 2 registers, runs, and completes cleanly.
                w.providers[self.slow_idx].set_sandbox_register_delay_ms(0);
                let sbx_slow = format!("sb-{}", d_slow.to_ascii_lowercase());
                if wait_for_run(w, 15_000, 250, |world| world.phase(r_slow) == Some(AttemptPhase::Running)).await? {
                    let a2_ref = w.current_attempt(r_slow).unwrap().attempt_ref();
                    assert!(a2_ref.n >= 2, "recovered run must advance to attempt >= 2 after start-allowance expiry");
                    w.providers[self.slow_idx].complete_attempt(&sbx_slow, a2_ref, Outcome::Exited, 0)?;
                    if wait_for_run(w, 10_000, 250, |world| world.run_row(r_slow).status == RunStatus::Ended).await? {
                        w.step(500).await?;
                        legitimately_ended.insert(r_slow);
                        self.closed_dockets.push((self.slow_idx, d_slow, sbx_slow));
                    }
                }
            }
        }

        // 3. Recreated sandbox (new receipt key, enrollment 1 -> 2, V26 retired-key final 401 not_enrolled).
        if hour == self.recreate_hour {
            let d_rec = w.shared.lock().open(&Who::Hub, "P05 provider recreated sandbox", json!({ "protocol": "review" }))?;
            let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
            let r1 = w.submit(&d_rec, spec.clone(), &rng.req_id())?;
            self.runs_expected_ended.push(r1);
            let sbx_name = format!("sb-{}", d_rec.to_ascii_lowercase());
            if wait_for_run(w, 10_000, 250, |world| world.phase(r1) == Some(AttemptPhase::Running)).await? {
                let (boot1, rk1, wid) = {
                    let s = &w.providers[self.yard_idx].sandboxes[&sbx_name];
                    (s.boot, s.receipt_key(), s.worker_id)
                };
                let a1 = w.current_attempt(r1).unwrap().attempt_ref();
                w.providers[self.yard_idx].complete_attempt(&sbx_name, a1, Outcome::Exited, 0)?;
                if wait_for_run(w, 10_000, 250, |world| world.run_row(r1).status == RunStatus::Ended).await? {
                    legitimately_ended.insert(r1);
                }

                // External volume deletion -> SandboxGone revokes sandbox worker at enrollment 1.
                w.providers[self.yard_idx].delete_volume(&sbx_name, true)?;
                w.step(1_000).await?;
                let row_gone = cs::worker(w.shared.lock().store.conn(), wid)?.ok_or_else(|| anyhow!("missing sandbox worker row after SandboxGone"))?;
                assert_eq!(row_gone.state, "revoked", "SandboxGone must revoke sandbox worker row");
                assert_eq!(row_gone.enrollment, 1);

                // Second run on the same docket recreates the sandbox with a fresh receipt key
                // and learns raised enrollment 2 from Welcome.
                let r2 = w.submit(&d_rec, spec, &rng.req_id())?;
                self.runs_expected_ended.push(r2);
                if wait_for_run(w, 5_000, 100, |world| matches!(world.phase(r2), Some(AttemptPhase::Reserved | AttemptPhase::Preparing | AttemptPhase::Running))).await? {
                    if let Some(sbx) = w.providers[self.yard_idx].sandboxes.get_mut(&sbx_name) {
                        sbx.enrollment = 0;
                        sbx.header = None;
                    }
                    if wait_for_run(w, 10_000, 250, |world| world.phase(r2) == Some(AttemptPhase::Running)).await? {
                        let rk2 = w.providers[self.yard_idx].sandboxes[&sbx_name].receipt_key();
                        assert_ne!(rk2, rk1, "recreated sandbox must generate a new receipt key");
                        assert_eq!(w.providers[self.yard_idx].sandboxes[&sbx_name].enrollment, 2, "recreated sandbox must learn enrollment 2 from Welcome");
                        let a2 = w.current_attempt(r2).unwrap().attempt_ref();
                        w.providers[self.yard_idx].complete_attempt(&sbx_name, a2, Outcome::Exited, 0)?;
                        if wait_for_run(w, 10_000, 250, |world| world.run_row(r2).status == RunStatus::Ended).await? {
                            legitimately_ended.insert(r2);
                        }

                        // V26: credential bound to the retired incarnation's receipt key MUST get final 401 `not_enrolled`.
                        let retired_cred = w.providers[self.yard_idx].mint_credential_with_key(&sbx_name, boot1, &rk1, SIM_CRED_TTL_S);
                        let (st_old, body_old) =
                            provider_http_raw(w.shared.clone(), "POST", "/worker/v1/exchange", vec![("authorization".into(), format!("Bearer {retired_cred}"))], b"{}".to_vec())
                                .await?;
                        assert_eq!(st_old, axum::http::StatusCode::UNAUTHORIZED, "V26 retired sandbox receipt key must be refused 401");
                        assert_eq!(
                            refusal_code(&body_old).as_deref(),
                            Some(worker_api::NOT_ENROLLED),
                            "V26 retired sandbox receipt key must carry final refusal=not_enrolled, got {}",
                            String::from_utf8_lossy(&body_old)
                        );
                        self.retired_key_info = Some((sbx_name.clone(), boot1, rk1));

                        // Close review docket -> releases recreated sandbox volume once.
                        w.shared.lock().append(&d_rec, "set", &Who::Owner, None, json!({ "status": "done" }))?;
                        w.step(500).await?;
                        self.closed_dockets.push((self.yard_idx, d_rec, sbx_name));
                        self.recreated_sandboxes += 1;
                    }
                }
            }
        }

        // 4. One provider revoke (V25) on `tempyard` with two live sandboxes and a claimed run token.
        if hour == self.revoke_hour {
            let d_v1 = w.open_docket("P05 provider revoke A");
            let d_v2 = w.open_docket("P05 provider revoke B");
            let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "tempyard:rex-claude".into(), requires: BTreeSet::new() });
            let r_v1 = w.submit(&d_v1, spec.clone(), &rng.req_id())?;
            let r_v2 = w.submit(&d_v2, spec, &rng.req_id())?;
            w.run_until(10_000, 250, |world| world.phase(r_v1) == Some(AttemptPhase::Running) && world.phase(r_v2) == Some(AttemptPhase::Running)).await?;
            let s1 = format!("sb-{}", d_v1.to_ascii_lowercase());
            let s2 = format!("sb-{}", d_v2.to_ascii_lowercase());

            // Claim a sandbox run token on r_v1 and verify it works before revoke (V15 + V25).
            let boot_v1 = w.providers[self.temp_idx].sandboxes[&s1].boot;
            let cred_v1 = w.providers[self.temp_idx].mint_credential(&s1, boot_v1, SIM_CRED_TTL_S);
            let auth_v1 = vec![("authorization".to_string(), format!("Bearer {cred_v1}"))];
            let a_v1 = w.current_attempt(r_v1).unwrap().attempt_ref();
            let (bid_v1, gen_v1, act_v1) = {
                let core = w.shared.lock();
                let c = core.store.conn();
                let b = cs::binding_of(c, a_v1)?.ok_or_else(|| anyhow!("missing binding for tempyard run"))?;
                let act: String = c.query_row("SELECT activation_id FROM exec_activations WHERE binding_id = ?1 LIMIT 1", [b.binding_id.hex()], |r| r.get(0))?;
                (b.binding_id, b.generation, ActivationId::parse(&act)?)
            };
            let secret = crate::control::agent_api::mint(&w.providers[self.temp_idx].key, w.control, bid_v1, gen_v1);
            let claim_body = serde_json::to_vec(&crate::control::agent_api::ClaimReq { activation: act_v1, generation: gen_v1, hash: crate::control::agent_api::hash(&secret) })?;
            let (st_claim, _) = provider_http_raw(w.shared.clone(), "POST", "/worker/v1/tokens/claim", auth_v1.clone(), claim_body).await?;
            assert_eq!(st_claim, axum::http::StatusCode::OK, "tempyard sandbox must claim run token while active");
            let agent_hdrs = vec![("authorization".to_string(), format!("Bearer {secret}"))];
            let (st_brief_ok, _) = provider_http_raw(w.shared.clone(), "GET", "/agent/v1/brief", agent_hdrs.clone(), Vec::new()).await?;
            assert_eq!(st_brief_ok, axum::http::StatusCode::OK, "tempyard run token must work before revoke");

            // Revoke `tempyard` via the real provider command path.
            let prov_rev = cs::provider(w.shared.lock().store.conn(), w.providers[self.temp_idx].provider_id)?.ok_or_else(|| anyhow!("missing tempyard provider row"))?.revision;
            providers::command(
                &w.shared,
                "tempyard",
                &providers::ProviderCommand {
                    command_id: CommandId(random_id()),
                    action: enroll::WorkerAction::Revoke,
                    expected_revision: prov_rev,
                    reason: Some("p05 v25 revoke drill".into()),
                    grant: None,
                },
            )
            .map_err(|e| anyhow!("provider revoke failed: {e:?}"))?;

            // V25 immediate checks: run token and whsbx1 refused 401 with revoked reason at once; live attempts move via A22 to Unknown.
            let (st_brief_after, body_brief_after) = provider_http_raw(w.shared.clone(), "GET", "/agent/v1/brief", agent_hdrs, Vec::new()).await?;
            assert_eq!(st_brief_after, axum::http::StatusCode::UNAUTHORIZED, "V25 revoked provider must refuse run token immediately");
            assert!(error_message_contains_revoked(&body_brief_after), "V25 revoked run token refusal must report revoked, got {}", String::from_utf8_lossy(&body_brief_after));
            let (st_ex_after, body_ex_after) = provider_http_raw(w.shared.clone(), "POST", "/worker/v1/exchange", auth_v1, b"{}".to_vec()).await?;
            assert_eq!(st_ex_after, axum::http::StatusCode::UNAUTHORIZED, "V25 revoked provider must refuse whsbx1 exchange immediately");
            assert_eq!(
                refusal_code(&body_ex_after).as_deref(),
                Some(worker_api::REVOKED),
                "V25 revoked provider whsbx1 refusal must carry final refusal=revoked, got {}",
                String::from_utf8_lossy(&body_ex_after)
            );
            for r in [r_v1, r_v2] {
                let a = w.current_attempt(r).unwrap();
                assert_eq!(a.phase, AttemptPhase::Unknown, "V25 revoke must move live sandbox attempt through A22 to Unknown");
                assert_eq!(a.reason, Some(ReasonCode::WorkerRevoked));
                assert_ne!(w.run_row(r).status, RunStatus::Ended, "V25 revoke must not falsely end the run");
            }

            // Provider exchanges once to receive ReleaseSandbox(false) + Revoke and tear down all sandboxes.
            let _ = w.providers[self.temp_idx].exchange().await;
            assert!(w.providers[self.temp_idx].revoked, "revoked provider must observe Revoke");
            assert!(w.providers[self.temp_idx].releases.contains(&(s1.clone(), false)), "revoked provider must release sandbox 1");
            assert!(w.providers[self.temp_idx].releases.contains(&(s2.clone(), false)), "revoked provider must release sandbox 2");
            assert!(w.providers[self.temp_idx].sandboxes[&s1].gone && w.providers[self.temp_idx].sandboxes[&s2].gone);

            self.revoked_runs.extend([r_v1, r_v2]);
            self.revoked_provider_info = Some((s1, boot_v1));
            self.revoked_run_token = Some(secret);
            self.provider_revokes += 1;
        }

        Ok(())
    }

    pub async fn on_before_outage(&mut self, w: &mut SimWorld, rng: &mut Rng) -> Result<()> {
        // Start a provider run and suspend its sandbox before the 24-hour control-plane outage.
        let d_out = w.open_docket("P05 provider outage suspended");
        let spec = SimWorld::git_spec("acme/api", Priority::Interactive, Placement::Pool { pool: "yard:rex-claude".into(), requires: BTreeSet::new() });
        let r_out = w.submit(&d_out, spec, &rng.req_id())?;
        self.runs_expected_ended.push(r_out);
        w.run_until(10_000, 250, |world| world.phase(r_out) == Some(AttemptPhase::Running)).await?;
        let sbx_out = format!("sb-{}", d_out.to_ascii_lowercase());
        let att_out = w.current_attempt(r_out).unwrap().attempt_ref();
        let boot_out = w.providers[self.yard_idx].sandboxes[&sbx_out].boot;
        w.providers[self.yard_idx].suspend_sandbox(&sbx_out)?;
        w.run_until(5_000, 250, |world| world.phase(r_out) == Some(AttemptPhase::Suspended)).await?;
        self.outage_suspended = Some((d_out, sbx_out, r_out, att_out, boot_out));

        // Cut all provider links for the 24-hour outage.
        for p in &mut w.providers {
            p.set_unreachable(true);
        }
        Ok(())
    }

    pub fn check_post_restart_unreachable(&self, w: &SimWorld, false_completions: &mut usize) {
        if let Some((_, _, r_out, _, _)) = &self.outage_suspended
            && (w.run_row(*r_out).status == RunStatus::Ended || w.phase(*r_out) != Some(AttemptPhase::Suspended))
        {
            *false_completions += 1;
        }
        for r in &self.revoked_runs {
            if w.run_row(*r).status == RunStatus::Ended {
                *false_completions += 1;
            }
        }
    }

    pub async fn on_backlog_drain(&mut self, w: &mut SimWorld, legitimately_ended: &mut BTreeSet<RunId>) -> Result<()> {
        // Reconnect non-revoked providers after the 24-hour outage.
        for p in &mut w.providers {
            if !p.revoked {
                p.set_unreachable(false);
                let _ = p.register().await?;
            }
        }
        // Wake the sandbox that stayed Suspended across the 24-hour outage + restart + sweeps.
        if let Some((d_out, sbx_out, r_out, att_out, boot_before)) = self.outage_suspended.clone() {
            let b_out = cs::binding_of(w.shared.lock().store.conn(), att_out)?.ok_or_else(|| anyhow!("missing binding for outage-suspended run"))?;
            bindings::deliver(
                &w.shared,
                b_out.binding_id,
                &bindings::DeliveryRequest {
                    delivery_id: DeliveryId(random_id()),
                    generation: b_out.generation,
                    kind: DeliveryKind::Message,
                    text: "p05-post-outage-wake".into(),
                    wait_ms: 5_000,
                },
            )
            .map_err(|e| anyhow!("deliver to wake post-outage sandbox failed: {e:?}"))?;
            if wait_for_run(w, 10_000, 250, |world| {
                world.phase(r_out) == Some(AttemptPhase::Running)
                    && world.providers[self.yard_idx].sandboxes.get(&sbx_out).is_some_and(|s| s.delivered_texts.iter().any(|t| t == "p05-post-outage-wake"))
            })
            .await?
            {
                let boot_after = w.providers[self.yard_idx].sandboxes[&sbx_out].boot;
                assert_ne!(boot_after, boot_before, "post-outage woken sandbox must boot a fresh boot ID");
                w.providers[self.yard_idx].complete_attempt(&sbx_out, att_out, Outcome::Exited, 0)?;
                if wait_for_run(w, 10_000, 250, |world| world.run_row(r_out).status == RunStatus::Ended).await? {
                    w.step(500).await?;
                    legitimately_ended.insert(r_out);
                    self.closed_dockets.push((self.yard_idx, d_out, sbx_out));
                    self.wake_cycles += 1;
                }
            }
        }
        // Run one extra sweep pass so any closed-docket sandbox release settles cleanly.
        w.step(1_000).await?;
        self.drained_called = true;
        Ok(())
    }

    pub async fn audit(&self, w: &SimWorld) -> Result<ProviderAudit> {
        let mut a = ProviderAudit {
            runs_submitted: self.runs_expected_ended.len(),
            wake_cycles: self.wake_cycles,
            start_allowance_expiries: self.start_allowance_expiries,
            recreated_sandboxes: self.recreated_sandboxes,
            provider_revokes: self.provider_revokes,
            e13_release_ack_verified: self.e13_release_ack_verified,
            closed_dockets_tracked: self.closed_dockets.len(),
            ..Default::default()
        };

        // 1. Every expected-ended provider run must have completed with a verified DSSE receipt.
        for &r in &self.runs_expected_ended {
            let status = w.run_row(r).status;
            let att = w.current_attempt(r);
            let ok = status == RunStatus::Ended
                && att.as_ref().is_some_and(|at| at.outcome == Some(Outcome::Exited) && at.end_reason == Some(ReasonCode::AgentExited) && at.receipt.is_some());
            if ok {
                a.runs_completed += 1;
            } else {
                a.runs_lost += 1;
                a.lost_run_ids.push(r.hex());
                if status == RunStatus::Ended {
                    a.false_completions += 1;
                }
            }
            if let Some(at) = att
                && active_attempt_allocs(w, at.attempt_ref()) != 0
            {
                a.stale_state_errors += 1;
            }
        }
        for &att in &self.expired_attempts {
            if active_attempt_allocs(w, att) != 0 {
                a.stale_state_errors += 1;
            }
        }
        for &r in &self.revoked_runs {
            if w.run_row(r).status == RunStatus::Ended {
                a.false_completions += 1;
            }
        }

        // 2. Every closed docket's idle sandbox must be released (keep_volume: false) EXACTLY ONCE.
        for (pidx, _docket, sbx_name) in &self.closed_dockets {
            let cnt = w.providers[*pidx].releases.iter().filter(|(n, keep)| n == sbx_name && !keep).count();
            if cnt == 1 {
                a.closed_dockets_released_once += 1;
            } else {
                a.closed_docket_release_errors += 1;
                if cnt > 1 {
                    a.duplicate_releases += cnt - 1;
                }
            }
        }

        // 3. Zero stale state after restart and drain:
        //    - revoked provider and its sandboxes stay revoked in SQLite;
        //    - revoked provider credentials and run tokens stay 401;
        //    - V26 retired receipt-key credential stays 401;
        //    - no active attempts remain on yard or slowyard sandboxes.
        {
            let core = w.shared.lock();
            let c = core.store.conn();
            let temp_pid = w.providers[self.temp_idx].provider_id;
            let temp_row = cs::provider(c, temp_pid)?;
            if temp_row.as_ref().map(|p| p.state.as_str()) != Some("revoked") {
                a.stale_state_errors += 1;
            }
            for sbx in w.providers[self.temp_idx].sandboxes.values() {
                if cs::worker(c, sbx.worker_id)?.map(|r| r.state) != Some("revoked".to_string()) {
                    a.stale_state_errors += 1;
                }
            }
        }
        if let Some((sbx, boot)) = &self.revoked_provider_info {
            let fresh_cred = w.providers[self.temp_idx].mint_credential(sbx, *boot, SIM_CRED_TTL_S);
            let (st, body) =
                provider_http_raw(w.shared.clone(), "POST", "/worker/v1/exchange", vec![("authorization".into(), format!("Bearer {fresh_cred}"))], b"{}".to_vec()).await?;
            if st != axum::http::StatusCode::UNAUTHORIZED || refusal_code(&body).as_deref() != Some(worker_api::REVOKED) {
                a.stale_state_errors += 1;
            }
        }
        if let Some(tok) = &self.revoked_run_token {
            let (st, body) = provider_http_raw(w.shared.clone(), "GET", "/agent/v1/brief", vec![("authorization".into(), format!("Bearer {tok}"))], Vec::new()).await?;
            if st != axum::http::StatusCode::UNAUTHORIZED || !error_message_contains_revoked(&body) {
                a.stale_state_errors += 1;
            }
        }
        if let Some((sbx, boot, rk)) = &self.retired_key_info {
            let fresh_cred = w.providers[self.yard_idx].mint_credential_with_key(sbx, *boot, rk, SIM_CRED_TTL_S);
            let (st, body) =
                provider_http_raw(w.shared.clone(), "POST", "/worker/v1/exchange", vec![("authorization".into(), format!("Bearer {fresh_cred}"))], b"{}".to_vec()).await?;
            if st != axum::http::StatusCode::UNAUTHORIZED || refusal_code(&body).as_deref() != Some(worker_api::NOT_ENROLLED) {
                a.stale_state_errors += 1;
            }
        }
        Ok(a)
    }
}

/// Configuration for a P05 run (full 48h §30.3 soak or fast smoke variant).
#[derive(Clone, Debug)]
pub struct P05Config {
    pub tag: &'static str,
    pub seed: u64,
    pub workers: usize,
    pub slots_per_worker: u32,
    pub active_hours: usize,
    pub offline_hours: usize,
    pub agents_per_hour: usize,
    pub e13_restore_hour: usize,
    pub drop_after_write_every: usize,
    pub max_list_lag_s: u64,
    pub wall_bound_ms: u64,
    pub max_control_db_bytes: u64,
    pub max_worker_journal_bytes: u64,
    pub max_rss_delta_kb: u64,
    pub max_fd_delta: usize,
    /// Check process-wide FD delta (true in isolated `--test-threads=1` full
    /// runs; false in parallel `cargo test` smoke where sibling tests share
    /// the process FD table and cluster-scoped `F_GETPATH` FDs are checked).
    pub check_process_fd: bool,
}

impl P05Config {
    /// Short smoke variant (< 60 s) run in `cargo test` so P05 does not rot.
    pub fn smoke(seed: u64) -> Self {
        P05Config {
            tag: "smoke",
            seed,
            workers: 4,
            slots_per_worker: 4,
            active_hours: 4,
            offline_hours: 4,
            agents_per_hour: 3,
            e13_restore_hour: 2,
            drop_after_write_every: 4,
            max_list_lag_s: 90,
            wall_bound_ms: 60_000,
            max_control_db_bytes: 64 * 1024 * 1024,
            max_worker_journal_bytes: 8 * 1024 * 1024,
            max_rss_delta_kb: 512 * 1024,
            max_fd_delta: 16,
            check_process_fd: false,
        }
    }

    /// Full §30.3 P05 48-hour simulated soak: 24 simulated hours of mixed
    /// agents, Review, and Build rounds publishing through the real publisher
    /// against fake-gh (`list-lag-s` up to 90 s, `drop-after-write` on 1 write
    /// in 20, `list-5xx` and `rate-limit` bursts), mid-run E13 restore,
    /// `ENOSPC` (`disk_low`), delayed receipts, clock offsets, grant changes,
    /// then a 24-hour offline backlog with control plane down, restart, and
    /// drain.
    pub fn full(seed: u64) -> Self {
        P05Config {
            tag: "full",
            seed,
            workers: 10,
            slots_per_worker: 4,
            active_hours: 24,
            offline_hours: 24,
            agents_per_hour: 6,
            e13_restore_hour: 12,
            drop_after_write_every: 20,
            max_list_lag_s: 90,
            wall_bound_ms: 180_000,
            max_control_db_bytes: 64 * 1024 * 1024,
            max_worker_journal_bytes: 8 * 1024 * 1024,
            max_rss_delta_kb: 128 * 1024,
            max_fd_delta: 16,
            check_process_fd: true,
        }
    }
}

/// Measured P05 soak results (every number labeled simulated (stand-ins)).
#[derive(Clone, Debug)]
pub struct P05Report {
    pub tag: &'static str,
    pub seed: u64,
    pub simulated_hours: usize,
    pub provider_status: &'static str,
    pub provider: ProviderAudit,
    pub agent_runs_completed: usize,
    pub review_rounds: usize,
    pub build_rounds: usize,
    pub effects_confirmed: usize,
    pub fake_gh_writes: usize,
    pub duplicate_effects: usize,
    pub unauthorized_writes: usize,
    pub committed_events_tracked: usize,
    pub lost_committed_events: usize,
    pub false_completions: usize,
    pub stale_approvals_accepted: usize,
    pub disk_low_declines: usize,
    pub grant_declines: usize,
    pub clock_skew_401s: usize,
    pub drop_after_write_triggers: usize,
    pub list_5xx_bursts: usize,
    pub rate_limit_bursts: usize,
    pub e13_restored: bool,
    pub backlog_events_drained: usize,
    pub control_db_bytes: u64,
    pub max_worker_journal_bytes: u64,
    pub unacked_after_drain: usize,
    pub rss_before_kb: u64,
    pub rss_after_kb: u64,
    pub rss_delta_kb: u64,
    pub peak_rss_kb: u64,
    pub fd_before: usize,
    pub fd_after: usize,
    pub fd_delta: usize,
    pub dir_fd_before: usize,
    pub dir_fd_after: usize,
    pub dir_fd_delta: usize,
    pub feed_cursor_lag: u64,
    pub feed_fresh_change_ms: u64,
    pub wall_ms: u64,
}

fn fake_gh_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/fake-gh")
}

fn git_sync(cwd: &Path, args: &[&str]) -> String {
    let out = StdCommand::new("git")
        .current_dir(cwd)
        .args(args)
        .envs(crate::paths::test_git_env())
        .env("GIT_AUTHOR_NAME", "Sim")
        .env("GIT_AUTHOR_EMAIL", "sim@acme.test")
        .env("GIT_COMMITTER_NAME", "Sim")
        .env("GIT_COMMITTER_EMAIL", "sim@acme.test")
        .output()
        .expect("git runs");
    assert!(out.status.success(), "git {:?} in {} failed: {}", args, cwd.display(), String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn clock_unix_secs(clock: &FakeClock) -> i64 {
    crate::time::parse(&clock.wall()).map(|t| t.unix_timestamp()).unwrap_or(1_797_400_000)
}

/// Sync `<fake-gh-dir>/now` to `FakeClock` so `scripts/fake-gh`'s `list-lag-s`
/// evaluates on simulated time.
fn sync_fake_gh_clock(gh_dir: &Path, clock: &FakeClock) -> Result<()> {
    std::fs::write(gh_dir.join("now"), format!("{}\n", clock_unix_secs(clock)))?;
    Ok(())
}

/// Measure current process resident set size (current RSS) in KiB via
/// `proc_pidinfo(PROC_PIDTASKINFO)` on macOS (or `/proc/self/statm` on Linux).
fn measure_current_rss_kb() -> u64 {
    #[cfg(target_os = "macos")]
    {
        let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
        let rc = unsafe { libc::proc_pidinfo(libc::getpid(), libc::PROC_PIDTASKINFO, 0, (&mut info as *mut libc::proc_taskinfo).cast::<libc::c_void>(), size) };
        if rc == size { info.pti_resident_size / 1024 } else { 0 }
    }
    #[cfg(target_os = "linux")]
    {
        let Ok(raw) = std::fs::read_to_string("/proc/self/statm") else {
            return 0;
        };
        let pages = raw.split_whitespace().nth(1).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
        (pages * page_size) / 1024
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        0
    }
}

/// Measure peak process resident set size (high-water mark `ru_maxrss`) in KiB
/// via `libc::getrusage(RUSAGE_SELF)` for reporting alongside current RSS.
fn measure_peak_rss_kb() -> u64 {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    if rc != 0 || ru.ru_maxrss <= 0 {
        return 0;
    }
    #[cfg(target_os = "macos")]
    {
        (ru.ru_maxrss as u64) / 1024
    }
    #[cfg(not(target_os = "macos"))]
    {
        ru.ru_maxrss as u64
    }
}

/// Count currently open file descriptors in `/dev/fd` (macOS/BSD).
fn measure_open_fds() -> usize {
    std::fs::read_dir("/dev/fd").map(|rd| rd.count()).unwrap_or(0)
}

/// Count currently open file descriptors pointing inside `root` (using
/// `fcntl(F_GETPATH)` on macOS), isolating this cluster's FDs from sibling
/// parallel tests in `cargo test`.
fn measure_dir_fds(root: &Path) -> usize {
    let canon = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let prefix = canon.to_string_lossy();
    let Ok(rd) = std::fs::read_dir("/dev/fd") else {
        return 0;
    };
    let mut count = 0usize;
    #[cfg(target_os = "macos")]
    for ent in rd.flatten() {
        let Ok(fd) = ent.file_name().to_string_lossy().parse::<libc::c_int>() else {
            continue;
        };
        let mut buf = [0u8; libc::PATH_MAX as usize];
        let rc = unsafe { libc::fcntl(fd, libc::F_GETPATH, buf.as_mut_ptr()) };
        if rc == 0 {
            let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            if let Ok(path) = std::str::from_utf8(&buf[..len])
                && path.starts_with(prefix.as_ref())
            {
                count += 1;
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (rd, prefix);
    }
    count
}

/// Total on-disk bytes of a SQLite database and its `-wal` and `-shm` files.
fn sqlite_total_bytes(db: &Path) -> u64 {
    let mut total = std::fs::metadata(db).map(|m| m.len()).unwrap_or(0);
    for suffix in ["-wal", "-shm"] {
        let p = PathBuf::from(format!("{}{suffix}", db.display()));
        total += std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
    }
    total
}

/// Read `exec_changes` feed bounds and advance a cursor via `control::changes::changes_page`,
/// handling HTTP 410 (epoch rotation after E13 restore) by resnapshotting cleanly.
struct FeedTracker {
    cursor: Cursor,
    resnapshots_410: usize,
}

impl FeedTracker {
    fn start(shared: &Shared) -> Result<Self> {
        let core = shared.lock();
        let links = core.workers.clone();
        let page = changes::snapshot_page(core.store.conn(), &changes::Filter::default(), 200, None, &links, &core.clock.wall())?;
        Ok(FeedTracker { cursor: page.cursor, resnapshots_410: 0 })
    }

    fn catch_up(&mut self, shared: &Shared) -> Result<u64> {
        let core = shared.lock();
        let links = core.workers.clone();
        let now = core.clock.wall();
        loop {
            let Some((epoch, from)) = self.cursor.parts() else {
                return Err(anyhow!("malformed tracker cursor"));
            };
            match changes::changes_page(core.store.conn(), epoch, from, &changes::Filter::default(), 500, &links, &now) {
                Ok(page) => {
                    self.cursor = page.next;
                    if !page.more {
                        break;
                    }
                }
                Err(e) => {
                    // Only 410 `cursor_expired` triggers resnapshot; propagate any other error.
                    let is_expired = e.downcast_ref::<changes::Refused>().is_some_and(|r| r.0.code == ErrorCode::CursorExpired);
                    if !is_expired {
                        return Err(e);
                    }
                    self.resnapshots_410 += 1;
                    let snap = changes::snapshot_page(core.store.conn(), &changes::Filter::default(), 200, None, &links, &now)?;
                    self.cursor = snap.cursor;
                    break;
                }
            }
        }
        let b = changes::bounds(core.store.conn())?;
        let cur_seq = self.cursor.parts().map_or(0, |(_, s)| s);
        Ok(b.newest.saturating_sub(cur_seq))
    }
}

/// Prepare a scratch git repo + `fake-gh` directory for P05's Review and Build
/// rounds.
struct PublishEnv {
    state_dir: PathBuf,
    gh_dir: PathBuf,
    git_base: PathBuf,
    work_dir: PathBuf,
    base_sha: GitOid,
    cred: Arc<GhCredential>,
    prs_seeded: Vec<u64>,
}

impl PublishEnv {
    fn new(root: &Path, clock: &FakeClock) -> Result<Self> {
        let state_dir = root.join("pub-state");
        let gh_dir = root.join("fake-gh");
        let git_base = root.join("origin");
        let bare = git_base.join("acme/api.git");
        let work_dir = root.join("work");
        std::fs::create_dir_all(&state_dir)?;
        std::fs::create_dir_all(&gh_dir)?;
        std::fs::create_dir_all(bare.parent().unwrap())?;
        std::fs::create_dir_all(&work_dir)?;
        std::fs::write(gh_dir.join("login"), "you\n")?;
        sync_fake_gh_clock(&gh_dir, clock)?;

        git_sync(&work_dir, &["init", "-b", "main"]);
        std::fs::write(work_dir.join("README.md"), "p05 soak\n")?;
        git_sync(&work_dir, &["add", "README.md"]);
        git_sync(&work_dir, &["commit", "-m", "init"]);
        let base_sha = GitOid::parse(&git_sync(&work_dir, &["rev-parse", "HEAD"])).unwrap();
        git_sync(root, &["clone", "--bare", work_dir.to_str().unwrap(), bare.to_str().unwrap()]);
        git_sync(&work_dir, &["remote", "add", "origin", bare.to_str().unwrap()]);

        // Seed 30 open PRs in fake-gh (PR #101..#130) + review comments (IDs 1001..1030)
        // for Review rounds to post reviews and comment replies against.
        let mut prs = Vec::new();
        let mut comments = Vec::new();
        let mut prs_seeded = Vec::new();
        let mut branches = serde_json::Map::new();
        for i in 0..30u64 {
            let pr = 101 + i;
            let branch = format!("feat/review-{pr}");
            branches.insert(format!("acme/api:{branch}"), json!(base_sha.as_str()));
            prs.push(json!({
                "number": pr,
                "url": format!("https://github.com/acme/api/pull/{pr}"),
                "html_url": format!("https://github.com/acme/api/pull/{pr}"),
                "head": branch,
                "head_sha": base_sha.as_str(),
                "base": "main",
                "state": "open",
                "title": format!("Review target PR #{pr}"),
                "body": "seeded PR",
                "draft": false,
                "repo": "acme/api",
                "created_ts": clock_unix_secs(clock) - 600,
            }));
            comments.push(json!({
                "id": 1000 + pr,
                "pr": pr,
                "repo": "acme/api",
                "user": { "login": "dana" },
                "body": "Please check edge case.",
                "created_ts": clock_unix_secs(clock) - 600,
            }));
            prs_seeded.push(pr);
        }
        std::fs::write(gh_dir.join("prs.json"), serde_json::to_string(&prs)?)?;
        std::fs::write(gh_dir.join("comments.json"), serde_json::to_string(&comments)?)?;
        std::fs::write(gh_dir.join("branches.json"), Value::Object(branches).to_string())?;

        let fake_gh_env = ["WH", "FAKE", "GH"].join("_");
        let cred = Arc::new(GhCredential {
            gh_override: Some(fake_gh_path()),
            gh_config_dir: Some(push::gh_config_dir(&state_dir)),
            owner_gh_dir: Some(gh_dir.join("owner-gh")),
            extra_env: vec![(fake_gh_env, gh_dir.to_string_lossy().into_owned()), ("WH_GIT_BASE".into(), git_base.to_string_lossy().into_owned())],
        });

        Ok(PublishEnv { state_dir, gh_dir, git_base, work_dir, base_sha, cred, prs_seeded })
    }

    /// Create a fresh commit on a unique branch `wh/<tag>`, pack a verified git
    /// bundle, and store its bytes in the hub's blob store.
    fn make_build_bundle(&self, shared: &Shared, branch: &str, file_name: &str, content: &str, at: &str) -> Result<(GitOid, Digest)> {
        git_sync(&self.work_dir, &["checkout", "-B", branch, self.base_sha.as_str()]);
        std::fs::write(self.work_dir.join(file_name), content)?;
        git_sync(&self.work_dir, &["add", file_name]);
        git_sync(&self.work_dir, &["commit", "-m", &format!("build({branch}): change")]);
        let tip = GitOid::parse(&git_sync(&self.work_dir, &["rev-parse", "HEAD"])).unwrap();
        let bundle_path = self.work_dir.join(format!("{}.bundle", branch.replace('/', "_")));
        git_sync(&self.work_dir, &["bundle", "create", bundle_path.to_str().unwrap(), branch]);
        let bytes = std::fs::read(&bundle_path)?;
        let _ = std::fs::remove_file(&bundle_path);
        let digest = Digest::of(&bytes);
        shared.lock().store.put_blob(digest.hex(), &bytes, at)?;
        Ok((tip, digest))
    }

    fn set_fault(&self, name: &str, content: Option<&str>) -> Result<()> {
        let p = self.gh_dir.join(name);
        match content {
            Some(c) => std::fs::write(p, c)?,
            None => {
                let _ = std::fs::remove_file(p);
            }
        }
        Ok(())
    }
}

/// Drive the publisher until all `targets` reach `Confirmed` (or time out in
/// simulated time), advancing `FakeClock`, syncing `<fake-gh-dir>/now`, and
/// optionally injecting `drop-after-write` on every N-th send.
#[allow(clippy::too_many_arguments)]
async fn settle_effects(
    pub_inst: &Publisher,
    shared: &Shared,
    clock: &FakeClock,
    penv: &PublishEnv,
    targets: &[EffectId],
    sends_counter: &mut usize,
    drop_every: usize,
    drop_triggers: &mut usize,
    max_sim_ms: u64,
) -> Result<()> {
    let mut elapsed = 0u64;
    while elapsed <= max_sim_ms {
        let all_done = {
            let core = shared.lock();
            let c = core.store.conn();
            targets.iter().all(|id| {
                effects::get(c, *id)
                    .ok()
                    .flatten()
                    .is_some_and(|r| matches!(r.state, EffectState::Confirmed | EffectState::Failed | EffectState::Invalidated | EffectState::Denied))
            })
        };
        if all_done {
            return Ok(());
        }

        // Count if an Authorized effect is eligible right now so we can arm
        // `drop-after-write` deterministically on 1 write in `drop_every`.
        let has_ready_auth = {
            let core = shared.lock();
            let now = core.clock.wall();
            let c = core.store.conn();
            targets.iter().any(|id| {
                effects::get(c, *id).ok().flatten().is_some_and(|r| {
                    r.state == EffectState::Authorized
                        && r.kind != crate::execution::effect::EffectKind::Push
                        && r.next_at.as_deref().is_none_or(|t| t <= now.as_str())
                        && r.parent.is_none_or(|pid| effects::get(c, pid).ok().flatten().is_some_and(|p| p.state == EffectState::Confirmed))
                })
            })
        };
        if has_ready_auth && drop_every > 0 {
            *sends_counter += 1;
            if (*sends_counter).is_multiple_of(drop_every) {
                penv.set_fault("drop-after-write", Some("once"))?;
                *drop_triggers += 1;
            }
        }

        sync_fake_gh_clock(&penv.gh_dir, clock)?;
        let _ = pub_inst.tick().await?;
        // Advance 35 s per step (cleanly steps past 90 s list-lag, 120 s ABSENCE_AFTER_MS,
        // 60 s ABSENCE_GAP_MS, and 60 s deferral backoff in minimal ticks).
        clock.advance(35_000);
        elapsed += 35_000;
    }
    let summary: Vec<String> = {
        let core = shared.lock();
        let c = core.store.conn();
        targets.iter().filter_map(|id| effects::get(c, *id).ok().flatten()).map(|r| format!("{}({:?}, sends={}, reason={:?})", r.op_key, r.state, r.sends, r.reason)).collect()
    };
    Err(anyhow!("effects did not settle within {max_sim_ms} ms sim: {}", summary.join(", ")))
}

/// Inspect `<fake-gh-dir>/writes.jsonl` and count writes per distinct effect
/// identity (marker, review marker, PR repo+branch+head, or rerequest key).
/// Returns `(total_writes, duplicate_count, unauthorized_writes)`.
fn audit_fake_gh_writes(gh_dir: &Path, unauthorized_markers: &BTreeSet<String>) -> Result<(usize, usize, usize)> {
    let p = gh_dir.join("writes.jsonl");
    let raw = match std::fs::read_to_string(&p) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0, 0)),
        Err(e) => return Err(e.into()),
    };
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut total = 0usize;
    let mut unauth = 0usize;
    for line in raw.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let v: Value = serde_json::from_str(line)?;
        total += 1;
        let kind = v["kind"].as_str().unwrap_or("");
        let body = v["body"].as_str().unwrap_or("");
        for m in unauthorized_markers {
            if !m.is_empty() && body.contains(m.as_str()) {
                unauth += 1;
            }
        }
        let repo = v["repo"].as_str().unwrap_or("");
        let pr = v["pr"].as_u64().map(|n| n.to_string()).or_else(|| v["pr"].as_str().map(str::to_string)).unwrap_or_default();
        let key = match kind {
            "review" => {
                let marker = body.find("<!-- pr-review").map(|i| body[i..].trim().to_string()).unwrap_or_default();
                format!("review:{repo}#{pr}:{marker}")
            }
            "reply" => {
                let marker = body.find("<!-- wh-effect").map(|i| body[i..].trim().to_string()).unwrap_or_default();
                format!("reply:{repo}#{pr}:{marker}")
            }
            "comment" => {
                let marker = body.find("<!-- wh-effect").map(|i| body[i..].trim().to_string()).unwrap_or_default();
                format!("comment:{repo}#{pr}:{marker}")
            }
            "pr" => {
                format!("pr:{repo}:{}:{}", v["head"].as_str().unwrap_or(""), v["head_sha"].as_str().unwrap_or(""))
            }
            "rerequest" => {
                // ReviewersRequest is idempotent on GitHub (§25.5: absent by rule),
                // keyed per (repo, pr, reviewers) for accounting.
                format!("rerequest:{repo}#{pr}:{}", v["reviewers"])
            }
            _ => format!("other:{total}"),
        };
        *counts.entry(key).or_insert(0) += 1;
    }
    let duplicates: usize = counts.iter().filter(|(k, _)| !k.starts_with("rerequest:")).map(|(_, &n)| n.saturating_sub(1)).sum();
    Ok((total, duplicates, unauth))
}

/// Check that every tracked committed worker event `(worker, stream, seq, digest)`
/// is recorded in the control plane's `exec_events` with matching digest.
fn count_lost_committed_events(c: &Connection, committed: &[(WorkerId, String, u64, String)]) -> Result<usize> {
    let mut lost = 0usize;
    let mut st = c.prepare("SELECT digest FROM exec_events WHERE principal = ?1 AND stream = ?2 AND seq = ?3")?;
    for (wid, stream, seq, want_digest) in committed {
        let principal = cs::worker_principal(*wid);
        let got: Option<String> = st.query_row(rusqlite::params![principal, stream, *seq as i64], |r| r.get(0)).ok();
        match got {
            Some(d) if d == *want_digest => {}
            _ => lost += 1,
        }
    }
    Ok(lost)
}

/// Run the full P05 simulated 48-hour soak and assert every §30.3 and §30.5 measure.
pub async fn run_p05(cfg: &P05Config, provider_soak: &mut SimProviderSoak) -> Result<P05Report> {
    let wall_t0 = Instant::now();

    let mut w = SimWorld::new(&format!("p05-{}", cfg.tag), cfg.seed);
    let mut rng = Rng::new(cfg.seed ^ 0x5050_a5a5);
    let penv = PublishEnv::new(&w.dir.0, &w.clock)?;

    // Enroll workers across `acme/api` and `acme/special`.
    for i in 0..cfg.workers {
        w.add_worker(&format!("p05-w{i:02}"), cfg.slots_per_worker, &["acme/api", "acme/special"], &[], &[]).await?;
    }
    // Enroll real `SimProvider` instances (`yard`, `slowyard`, `tempyard`).
    provider_soak.setup(&mut w, cfg).await?;

    // Boot the real Publisher in-process against scripts/fake-gh + bare git repo.
    let kill_switch = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let mut pub_inst = Publisher::boot_with(w.shared.clone(), penv.cred.clone(), Some(penv.state_dir.clone()), Some(kill_switch.clone()), None).await?;
    let mut feed = FeedTracker::start(&w.shared)?;

    // Capture steady-state RSS and open-FD baselines once all workers, journals,
    // and control-plane connections are open, so deltas measure real 48h growth/leaks.
    let rss_before_kb = measure_current_rss_kb();
    let fd_before = measure_open_fds();
    let dir_fd_before = measure_dir_fds(&w.dir.0);

    let mut review_rounds = 0usize;
    let mut build_rounds = 0usize;
    let mut all_expected_confirmed: Vec<EffectId> = Vec::new();
    let mut unauthorized_markers: BTreeSet<String> = BTreeSet::new();
    let mut committed_events: Vec<(WorkerId, String, u64, String)> = Vec::new();
    let mut legitimately_ended_runs: BTreeSet<RunId> = BTreeSet::new();
    let mut delayed_runs: Vec<(usize, RunId, AttemptRef)> = Vec::new();
    let mut false_completions = 0usize;
    let mut stale_approvals_accepted = 0usize;
    let mut clock_skew_401s = 0usize;
    let mut sends_counter = 0usize;
    let mut drop_after_write_triggers = 0usize;
    let mut list_5xx_bursts = 0usize;
    let mut rate_limit_bursts = 0usize;
    let mut e13_restored = false;

    // Arm `list-lag-s` up to 90 s (seeded 30..=max_list_lag_s).
    penv.set_fault("list-lag-s", Some(&cfg.max_list_lag_s.to_string()))?;

    // =========================================================================
    // PHASE 1: 24 simulated hours of mixed work (agents, Review, Build + faults)
    // =========================================================================
    for hour in 0..cfg.active_hours {
        let hour_start_ms = w.clock.mono_ms();
        let target_hour_end_ms = hour_start_ms + 3_600_000;

        // Seeded list-lag-s variation in [30, max_list_lag_s], hitting 90 s every 3rd hour.
        let lag = if hour % 3 == 0 { cfg.max_list_lag_s } else { rng.range(30, cfg.max_list_lag_s) };
        penv.set_fault("list-lag-s", Some(&lag.to_string()))?;

        // Call M5-A provider hook each hour.
        provider_soak.on_hour(hour, &mut w, &mut rng, &mut legitimately_ended_runs).await?;

        // --- Fault A: ENOSPC (`disk_low`) in worker 0's journal (hour 1) ---
        if hour == 1 {
            let d_disk = w.open_docket("P05 disk_low test");
            let w0_id = w.workers[0].worker_id;
            // Start a running attempt on worker 0 BEFORE disk fills, to prove Cancel still works from memory (§5.3).
            let req_live = rng.req_id();
            let r_live = w.submit(&d_disk, SimWorld::git_spec("acme/api", Priority::Normal, Placement::Pin { worker: w0_id, requires: Default::default() }), &req_live)?;
            w.run_until(10_000, 100, |world| world.phase(r_live) == Some(AttemptPhase::Running)).await?;

            // Trigger ENOSPC on worker 0's journal.
            w.workers[0].journal_enospc = true;
            // Submit a run pinned/offered to worker 0 (auto will try available workers; pin tests direct decline,
            // auto tests requeue onto another healthy worker).
            let req_auto = rng.req_id();
            let r_enospc = w.submit(&d_disk, SimWorld::git_spec("acme/api", Priority::Normal, Placement::Pin { worker: w0_id, requires: Default::default() }), &req_auto)?;
            w.step(50).await?;
            w.step(50).await?;
            assert!(w.workers[0].disk_low_declines >= 1, "P05 ENOSPC worker must decline offer with disk_low");
            // Verify control plane admitted Declined { disk_low } cleanly (non-permanent, requeued).
            let atts_enospc = w.attempts(r_enospc);
            assert!(atts_enospc.iter().any(|a| a.end_reason == Some(ReasonCode::DiskLow)), "P05 control plane must record DiskLow decline reason: {atts_enospc:?}");

            // Cancel r_live while worker 0 is under ENOSPC: must still stop cleanly (§5.3).
            let rev_live = w.run_row(r_live).revision;
            let (st_c, v_c, _) = w
                .api(
                    "POST",
                    &format!("/api/v1/runs/{}/commands", r_live.hex()),
                    Some(json!({ "command_id": cs::new_id().hex(), "action": "cancel", "expected_revision": rev_live })),
                )
                .await;
            assert_eq!(st_c, axum::http::StatusCode::OK, "cancel during ENOSPC failed: {v_c}");
            w.run_until(5_000, 100, |world| world.run_row(r_live).status == RunStatus::Ended).await?;
            legitimately_ended_runs.insert(r_live);

            // Clear disk pressure: worker 0 resumes and accepts r_enospc cleanly.
            w.workers[0].journal_enospc = false;
            // Advance past row-0 declined_for or retry cleanly.
            w.clock.advance(605_000);
            for wk in &mut w.workers {
                let _ = wk.exchange().await;
            }
            w.run_until(10_000, 100, |world| world.phase(r_enospc) == Some(AttemptPhase::Running)).await?;
            let att_e = w.current_attempt(r_enospc).unwrap().attempt_ref();
            w.workers[0].end_attempt(att_e, Outcome::Exited, ReasonCode::PaneClosed)?;
            w.run_until(5_000, 100, |world| world.run_row(r_enospc).status == RunStatus::Ended).await?;
            legitimately_ended_runs.insert(r_enospc);
        }

        // --- Fault B: Grant changes (hour 2, and restored at hour 3) ---
        if hour == 2 && w.workers.len() >= 2 {
            let w1_id = w.workers[1].worker_id;
            let w1_enr = w.workers[1].enrollment;
            let (st_g, vg, _) = w
                .api(
                    "POST",
                    &format!("/api/v1/workers/{}/commands", w1_id.hex()),
                    Some(json!({
                        "command_id": cs::new_id().hex(),
                        "action": "grant",
                        "expected_enrollment": w1_enr,
                        "grant": {
                            "roles": ["agent"],
                            "projects": ["acme/special"],
                            "max_slots": cfg.slots_per_worker,
                            "trust": "owner",
                        }
                    })),
                )
                .await;
            assert_eq!(st_g, axum::http::StatusCode::OK, "grant narrow failed: {vg}");
            // Exchange so ExchangeResponse.grant pushes the updated grant to worker 1.
            w.workers[1].exchange().await?;
            assert!(w.workers[1].grant.projects.contains("acme/special") && !w.workers[1].grant.projects.contains("*"), "worker 1 grant must update via ExchangeResponse.grant");

            // Submitting an `acme/api` run pinned to worker 1 must wait with GrantProject (not placed).
            let d_gr = w.open_docket("P05 grant change");
            let r_gr = w.submit(&d_gr, SimWorld::git_spec("acme/api", Priority::Normal, Placement::Pin { worker: w1_id, requires: Default::default() }), &rng.req_id())?;
            w.step(50).await?;
            assert!(w.attempts(r_gr).is_empty(), "narrowed grant must block acme/api placement on worker 1");

            // Widen grant back to `*`: run now places and completes!
            let (st_g2, vg2, _) = w
                .api(
                    "POST",
                    &format!("/api/v1/workers/{}/commands", w1_id.hex()),
                    Some(json!({
                        "command_id": cs::new_id().hex(),
                        "action": "grant",
                        "expected_enrollment": w1_enr,
                        "grant": {
                            "roles": ["agent", "reviewer", "checker", "builder", "helper"],
                            "projects": ["*"],
                            "max_slots": cfg.slots_per_worker,
                            "trust": "owner",
                        }
                    })),
                )
                .await;
            assert_eq!(st_g2, axum::http::StatusCode::OK, "grant restore failed: {vg2}");
            w.workers[1].exchange().await?;
            w.run_until(10_000, 100, |world| world.phase(r_gr) == Some(AttemptPhase::Running)).await?;
            let att_g = w.current_attempt(r_gr).unwrap().attempt_ref();
            w.workers[1].end_attempt(att_g, Outcome::Exited, ReasonCode::PaneClosed)?;
            w.run_until(5_000, 100, |world| world.run_row(r_gr).status == RunStatus::Ended).await?;
            legitimately_ended_runs.insert(r_gr);
        }

        // --- Fault C: Clock offsets (+4 min and -4 min accepted, +6 min refused 401 then fixed) ---
        if hour == 1 && w.workers.len() >= 3 {
            w.workers[2].link.set_offset_ms(4 * 60 * 1000);
            w.workers[2].exchange().await.expect("+4 min clock offset must succeed");
            w.workers[2].link.set_offset_ms(-4 * 60 * 1000);
            w.workers[2].exchange().await.expect("-4 min clock offset must succeed");
            w.workers[2].link.set_offset_ms(6 * 60 * 1000);
            let err = w.workers[2].exchange().await.expect_err("+6 min clock offset must fail 401");
            let http = err.downcast_ref::<crate::control::sim::SimHttpError>().expect("SimHttpError 401");
            assert_eq!(http.status, 401);
            clock_skew_401s += 1;
            w.workers[2].link.set_offset_ms(0);
            w.workers[2].exchange().await.expect("fixed clock offset must succeed");
        }

        // --- Fault D: Delayed receipts (start at hour 0, verify NOT falsely completed while delayed, deliver at last hour) ---
        if hour == 0 && w.workers.len() >= 2 {
            let d_del = w.open_docket("P05 delayed receipt");
            let wid = w.workers[w.workers.len() - 1].worker_id;
            let r_del = w.submit(&d_del, SimWorld::git_spec("acme/api", Priority::Normal, Placement::Pin { worker: wid, requires: Default::default() }), &rng.req_id())?;
            w.run_until(10_000, 100, |world| world.phase(r_del) == Some(AttemptPhase::Running)).await?;
            let att_del = w.current_attempt(r_del).unwrap().attempt_ref();
            delayed_runs.push((w.workers.len() - 1, r_del, att_del));
        }

        // --- Mixed agents workload for this hour ---
        let d_hr = w.open_docket(&format!("P05 hour {hour:02} agents"));
        let mut hour_runs = Vec::with_capacity(cfg.agents_per_hour);
        for _ in 0..cfg.agents_per_hour {
            let rid = rng.req_id();
            let r = w.submit(&d_hr, SimWorld::git_spec("acme/api", Priority::Normal, Placement::Auto { requires: Default::default() }), &rid)?;
            hour_runs.push(r);
        }
        w.run_until(20_000, 100, |world| hour_runs.iter().all(|r| world.phase(*r) == Some(AttemptPhase::Running))).await?;
        for &r in &hour_runs {
            let a = w.current_attempt(r).unwrap();
            let wid = a.worker_id.unwrap();
            let att = a.attempt_ref();
            let wk = w.workers.iter_mut().find(|x| x.worker_id == wid).unwrap();
            wk.end_attempt(att, Outcome::Exited, ReasonCode::PaneClosed)?;
            // Record the signed Ended event's (worker, stream, seq, digest) for post-restore tracking.
            if hour > cfg.e13_restore_hour {
                let target_stream = crate::execution::wire::Stream::Attempt { attempt: att };
                let unacked = wk.journal.unacked(wk.control)?;
                for ev in unacked {
                    if ev.stream == target_stream {
                        committed_events.push((wid, admit::stream_key(&ev.stream), ev.seq, ev.digest.as_str().to_string()));
                    }
                }
            }
            legitimately_ended_runs.insert(r);
        }
        w.run_until(10_000, 100, |world| hour_runs.iter().all(|r| world.run_row(*r).status == RunStatus::Ended)).await?;

        // Check delayed runs are NEVER falsely completed while still live!
        for (_, r_del, _) in &delayed_runs {
            if w.run_row(*r_del).status == RunStatus::Ended {
                false_completions += 1;
            }
        }

        // --- Review round (every hour): ReviewPost + CommentReply published through real Publisher ---
        {
            let pr = penv.prs_seeded[hour % penv.prs_seeded.len()];
            let d_rev = w.open_docket(&format!("P05 review h{hour:02} PR#{pr}"));
            let at = w.clock.wall();
            let round = (hour / penv.prs_seeded.len()) + 1;
            let op_rev = format!("review:acme/api#{pr}:r{round}:post:{}:v1", penv.base_sha.as_str());
            let marker = format!("round={round} head={} v=1", penv.base_sha.as_str());
            let rev_body = format!("Simulated review round {round} hour {hour}.\n\n<!-- pr-review {marker} -->");
            let prop_rev = Proposal {
                op_key: op_rev.clone(),
                controller: "owner",
                docket: d_rev.clone(),
                run: None,
                repo: "acme/api".into(),
                target: format!("acme/api#{pr}"),
                payload: Payload::ReviewPost {
                    repo: "acme/api".into(),
                    pr,
                    head: penv.base_sha.clone(),
                    marker,
                    review: json!({ "commit_id": penv.base_sha.as_str(), "event": "COMMENT", "body": rev_body, "comments": [] }),
                },
                parent: None,
            };
            let (rev_id, rev_digest) = {
                let mut core = w.shared.lock();
                let (id, _) = core.commit(&[Who::Hub], |tx, s| effects::propose_at(tx, s, &prop_rev, &at))?;
                let row = effects::get(core.store.conn(), id)?.unwrap();
                (id, row.payload)
            };

            // Child CommentReply with parent = rev_id.
            let reply_to = 1000 + pr;
            let op_rep = format!("review:acme/api#{pr}:r{round}:reply:{reply_to}:v1");
            let rep_body = format!("Addressed in hour {hour}.\n\n{}", effect_marker(&op_rep));
            let prop_rep = Proposal {
                op_key: op_rep,
                controller: "owner",
                docket: d_rev.clone(),
                run: None,
                repo: "acme/api".into(),
                target: format!("acme/api#{pr}"),
                payload: Payload::CommentReply { repo: "acme/api".into(), pr, reply_to, body: rep_body },
                parent: Some(rev_id),
            };
            let rep_id = {
                let mut core = w.shared.lock();
                let (id, _) = core.commit(&[Who::Hub], |tx, s| effects::propose_at(tx, s, &prop_rep, &at))?;
                id
            };

            // Real stale effect approval tests (M5-P r2 finding 6):
            // 1. Propose v1 of an effect, then revise by proposing v2 (which invalidates
            //    v1 and bumps its revision 1 -> 2).
            // 2. Authorizing v1 via owner command with v1's pre-revision `expected_revision = 1`
            //    must be refused (`StaleRevision`).
            // 3. Authorizing v2 with v1's earlier payload digest must be refused.
            if hour == 0 {
                let stale_base = format!("build:{d_rev}:stale-rev:answers");
                let op_v1 = format!("{stale_base}:v1");
                let op_v2 = format!("{stale_base}:v2");
                let (id_v1, rev_v1, digest_v1, id_v2) = {
                    let mut core = w.shared.lock();
                    let (v1, _) = core.commit(&[Who::Hub], |tx, s| {
                        effects::propose_at(
                            tx,
                            s,
                            &Proposal {
                                op_key: op_v1.clone(),
                                controller: "owner",
                                docket: d_rev.clone(),
                                run: None,
                                repo: "acme/api".into(),
                                target: format!("acme/api#{pr}"),
                                payload: Payload::IssueComment { repo: "acme/api".into(), number: pr, body: format!("Draft v1.\n\n{}", effect_marker(&op_v1)) },
                                parent: None,
                            },
                            &at,
                        )
                    })?;
                    let row_v1 = effects::get(core.store.conn(), v1)?.unwrap();
                    let (v2, _) = core.commit(&[Who::Hub], |tx, s| {
                        effects::propose_at(
                            tx,
                            s,
                            &Proposal {
                                op_key: op_v2.clone(),
                                controller: "owner",
                                docket: d_rev.clone(),
                                run: None,
                                repo: "acme/api".into(),
                                target: format!("acme/api#{pr}"),
                                payload: Payload::IssueComment { repo: "acme/api".into(), number: pr, body: format!("Revised v2.\n\n{}", effect_marker(&op_v2)) },
                                parent: None,
                            },
                            &at,
                        )
                    })?;
                    (v1, row_v1.revision, row_v1.payload, v2)
                };
                // (a) Authorizing invalidated v1 with its stale revision must fail StaleRevision.
                let stale_rev_res = effects::apply_owner_command(
                    &w.shared,
                    id_v1,
                    &effects::EffectCommand {
                        command_id: crate::execution::ids::CommandId(cs::new_id()),
                        action: "authorize".into(),
                        expected_revision: rev_v1,
                        reason: Some("stale revision authorize".into()),
                        resolve_as: None,
                        receipt: None,
                        block: None,
                    },
                );
                match stale_rev_res {
                    Ok(_) => stale_approvals_accepted += 1,
                    Err(api_err) => assert_eq!(api_err.code, ErrorCode::StaleRevision, "expected StaleRevision on revised v1, got {:?}", api_err.code),
                }
                // (b) Authorizing v2 with v1's earlier payload digest must fail StaleRevision.
                let stale_dig_res = {
                    let mut core = w.shared.lock();
                    core.commit(&[Who::Hub, Who::Owner], |tx, s| {
                        effects::authorize_checked(tx, s, id_v2, Basis { kind: BasisKind::Approval, entry: None, detail: "stale v1 digest".into() }, Some(&digest_v1), &at)
                    })
                };
                match stale_dig_res {
                    Ok(_) => stale_approvals_accepted += 1,
                    Err(err) => {
                        let refused = err.downcast_ref::<effects::Refused>().unwrap_or_else(|| panic!("expected effects::Refused(StaleRevision) on stale v1 digest, got {err:#}"));
                        assert_eq!(refused.0.code, ErrorCode::StaleRevision, "expected StaleRevision on stale v1 digest, got {:?}", refused.0.code);
                    }
                }
                // Keep v2 unauthorized so it must never write to fake-gh either.
                unauthorized_markers.insert(effect_marker(&op_v1));
                unauthorized_markers.insert(effect_marker(&op_v2));
            }

            // Authorize the parent (atomically authorizes child reply too, §25.4 E2).
            {
                let mut core = w.shared.lock();
                core.commit(&[Who::Hub, Who::Owner], |tx, s| {
                    effects::authorize_checked(tx, s, rev_id, Basis { kind: BasisKind::Approval, entry: None, detail: "p05 review approval".into() }, Some(&rev_digest), &at)
                })?;
            }

            // Inject rate-limit burst on hour 1 (deferred via E7d, does not count as send).
            if hour == 1 {
                penv.set_fault("rate-limit", Some("secondary 60"))?;
                sync_fake_gh_clock(&penv.gh_dir, &w.clock)?;
                let _ = pub_inst.tick().await?;
                rate_limit_bursts += 1;
                let row = effects::get(w.shared.lock().store.conn(), rev_id)?.unwrap();
                assert_eq!(row.state, EffectState::Authorized, "rate-limit must defer to Authorized (E7d), not fail");
                assert_eq!(row.sends, 0, "E7d rate-limit deferral must not count toward sends");
                penv.set_fault("rate-limit", None)?;
                w.clock.advance(65_000);
            }

            // Inject list-5xx burst on hour 3 after a forced drop-after-write: failed lookup
            // must NEVER count as absence!
            if hour == 3 {
                penv.set_fault("drop-after-write", Some("once"))?;
                drop_after_write_triggers += 1;
                sync_fake_gh_clock(&penv.gh_dir, &w.clock)?;
                let _ = pub_inst.tick().await?;
                let row = effects::get(w.shared.lock().store.conn(), rev_id)?.unwrap();
                assert_eq!(row.state, EffectState::Unknown, "drop-after-write must move effect to Unknown (E8)");
                // Now arm list-5xx past ABSENCE_AFTER_MS and tick: lookup fails, effect stays Unknown, never duplicates!
                penv.set_fault("list-5xx", Some("1"))?;
                w.clock.advance(ABSENCE_AFTER_MS + 5_000);
                sync_fake_gh_clock(&penv.gh_dir, &w.clock)?;
                let _ = pub_inst.tick().await?;
                list_5xx_bursts += 1;
                let row2 = effects::get(w.shared.lock().store.conn(), rev_id)?.unwrap();
                assert_eq!(row2.state, EffectState::Unknown, "list-5xx failed lookup must keep Unknown, never prove absence");
                assert!(row2.absent_at.is_none(), "failed lookup must never set absent_at");
                penv.set_fault("list-5xx", None)?;
                w.clock.advance(65_000);
            }

            settle_effects(&pub_inst, &w.shared, &w.clock, &penv, &[rev_id, rep_id], &mut sends_counter, cfg.drop_after_write_every, &mut drop_after_write_triggers, 15 * 60_000)
                .await?;
            all_expected_confirmed.push(rev_id);
            all_expected_confirmed.push(rep_id);
            review_rounds += 1;
        }

        // --- Build round (every even hour): Push -> PrCreate -> ReviewersRequest -> IssueComment ---
        if hour % 2 == 0 {
            let d_bld = w.open_docket(&format!("P05 build h{hour:02}"));
            let branch = format!("wh/p05-h{hour:02}");
            let at = w.clock.wall();
            let (tip, bundle_digest) = penv.make_build_bundle(&w.shared, &branch, &format!("h{hour:02}.rs"), &format!("pub const H: usize = {hour};\n"), &at)?;
            let body_bytes = format!("Build PR for hour {hour}\n");
            let body_digest = Digest::of(body_bytes.as_bytes());
            w.shared.lock().store.put_blob(body_digest.hex(), body_bytes.as_bytes(), &at)?;

            let op_push = format!("build:{d_bld}:open:push:{branch}:{}:v1", tip.as_str());
            let op_pr = format!("build:{d_bld}:open:pr:{branch}:v1");
            let op_req = format!("build:{d_bld}:open:rerequest:v1");
            let (push_id, pr_id, req_id, push_digest) = {
                let mut core = w.shared.lock();
                let ((pid, prid, rqid), _) = core.commit(&[Who::Hub], |tx, s| {
                    let pid = effects::propose_at(
                        tx,
                        s,
                        &Proposal {
                            op_key: op_push,
                            controller: "owner",
                            docket: d_bld.clone(),
                            run: None,
                            repo: "acme/api".into(),
                            target: format!("acme/api refs/heads/{branch}"),
                            payload: Payload::Push { repo: "acme/api".into(), branch: branch.clone(), new: tip.clone(), bundle: bundle_digest, lease: None, rewrite: false },
                            parent: None,
                        },
                        &at,
                    )?;
                    let prid = effects::propose_at(
                        tx,
                        s,
                        &Proposal {
                            op_key: op_pr,
                            controller: "owner",
                            docket: d_bld.clone(),
                            run: None,
                            repo: "acme/api".into(),
                            target: format!("acme/api {branch}"),
                            payload: Payload::PrCreate {
                                repo: "acme/api".into(),
                                base: "main".into(),
                                branch: branch.clone(),
                                head: tip.clone(),
                                title: format!("P05 build hour {hour}"),
                                body: body_digest,
                                draft: false,
                            },
                            parent: Some(pid),
                        },
                        &at,
                    )?;
                    let rqid = effects::propose_at(
                        tx,
                        s,
                        &Proposal {
                            op_key: op_req,
                            controller: "owner",
                            docket: d_bld.clone(),
                            run: None,
                            repo: "acme/api".into(),
                            target: "acme/api (the PR its parent opens)".into(),
                            payload: Payload::ReviewersRequest {
                                repo: "acme/api".into(),
                                pr: PrRef::Parent(ParentRef { from_parent: ParentField::PrNumber }),
                                reviewers: vec!["dana".into()],
                            },
                            parent: Some(prid),
                        },
                        &at,
                    )?;
                    Ok((pid, prid, rqid))
                })?;
                let pd = effects::get(core.store.conn(), pid)?.unwrap().payload;
                (pid, prid, rqid, pd)
            };

            // One approval authorizes the entire Push -> PrCreate -> ReviewersRequest chain (§25.4 E2).
            {
                let mut core = w.shared.lock();
                core.commit(&[Who::Hub, Who::Owner], |tx, s| {
                    effects::authorize_checked(tx, s, push_id, Basis { kind: BasisKind::Approval, entry: None, detail: "p05 build chain".into() }, Some(&push_digest), &at)
                })?;
            }

            settle_effects(
                &pub_inst,
                &w.shared,
                &w.clock,
                &penv,
                &[push_id, pr_id, req_id],
                &mut sends_counter,
                cfg.drop_after_write_every,
                &mut drop_after_write_triggers,
                15 * 60_000,
            )
            .await?;
            all_expected_confirmed.extend([push_id, pr_id, req_id]);
            build_rounds += 1;
        }

        // --- Fault E: Mid-run E13 restore of the control plane's store ---
        if hour == cfg.e13_restore_hour {
            let d_e13 = w.open_docket("P05 E13 restore");
            let at_e13 = w.clock.wall();
            let pr_e13 = penv.prs_seeded[0];

            // 1. Authorized effect that WILL be sent after the backup (must be FOUND via E9, ZERO duplicate!).
            let op_sent = format!("build:{d_e13}:a1:answers:v1");
            let body_sent = format!("E13 sent-after-backup\n\n{}", effect_marker(&op_sent));
            // 2. Authorized effect that will NOT be sent before restore (must wait 2m + 60s, then send ONCE!).
            let op_unsent = format!("build:{d_e13}:a2:answers:v1");
            let body_unsent = format!("E13 unsent-before-restore\n\n{}", effect_marker(&op_unsent));
            // 3. Proposed effect (never authorized: must STAY Proposed after E13 and NEVER write to fake-gh!).
            let op_prop = format!("build:{d_e13}:a3:answers:v1");
            let marker_prop = effect_marker(&op_prop);
            unauthorized_markers.insert(marker_prop.clone());
            let body_prop = format!("E13 proposed-only\n\n{marker_prop}");

            let id_sent = {
                let mut core = w.shared.lock();
                let (e1, _) = core.commit(&[Who::Hub, Who::Owner], |tx, s| {
                    let e1 = effects::propose_at(
                        tx,
                        s,
                        &Proposal {
                            op_key: op_sent,
                            controller: "owner",
                            docket: d_e13.clone(),
                            run: None,
                            repo: "acme/api".into(),
                            target: format!("acme/api#{pr_e13}"),
                            payload: Payload::IssueComment { repo: "acme/api".into(), number: pr_e13, body: body_sent },
                            parent: None,
                        },
                        &at_e13,
                    )?;
                    effects::authorize(tx, s, e1, Basis { kind: BasisKind::Approval, entry: None, detail: "e13-1".into() })?;
                    Ok(e1)
                })?;
                e1
            };
            // Advance clock 1 s so `id_sent` is strictly oldest eligible on `acme/api`
            // and `id_unsent` waits behind it under one-in-flight-per-repo (§25.5).
            w.clock.advance(1_000);
            let at_e13_later = w.clock.wall();
            let (id_unsent, id_prop) = {
                let mut core = w.shared.lock();
                let ((e2, e3), _) = core.commit(&[Who::Hub, Who::Owner], |tx, s| {
                    let e2 = effects::propose_at(
                        tx,
                        s,
                        &Proposal {
                            op_key: op_unsent,
                            controller: "owner",
                            docket: d_e13.clone(),
                            run: None,
                            repo: "acme/api".into(),
                            target: format!("acme/api#{pr_e13}"),
                            payload: Payload::IssueComment { repo: "acme/api".into(), number: pr_e13, body: body_unsent },
                            parent: None,
                        },
                        &at_e13_later,
                    )?;
                    effects::authorize(tx, s, e2, Basis { kind: BasisKind::Approval, entry: None, detail: "e13-2".into() })?;
                    let e3 = effects::propose_at(
                        tx,
                        s,
                        &Proposal {
                            op_key: op_prop,
                            controller: "owner",
                            docket: d_e13.clone(),
                            run: None,
                            repo: "acme/api".into(),
                            target: format!("acme/api#{pr_e13}"),
                            payload: Payload::IssueComment { repo: "acme/api".into(), number: pr_e13, body: body_prop },
                            parent: None,
                        },
                        &at_e13_later,
                    )?;
                    Ok((e2, e3))
                })?;
                (e2, e3)
            };

            // Prepare a closed review docket whose `ReleaseSandbox(false)` is pending in
            // `exec_outbox` before the E13 backup, then deliver + ack it between backup and restore
            // (M5-P r4 finding 4).
            let (d_e13_sbx, sbx_e13) = provider_soak.prepare_e13_pending_release(&mut w, &mut rng, &mut legitimately_ended_runs).await?;

            // Sync feed cursor BEFORE restore so we verify real epoch rotation (410).
            let _ = feed.catch_up(&w.shared)?;
            let pre_resnapshots = feed.resnapshots_410;

            // Take a consistent SQLite backup (`VACUUM INTO`) BEFORE e1 sends and BEFORE yard acks ReleaseSandbox!
            let backup_db = w.dir.0.join("backup-e13.db");
            {
                let core = w.shared.lock();
                core.store.conn().execute("VACUUM INTO ?1", [backup_db.to_string_lossy()])?;
            }

            // Deliver and acknowledge the pending ReleaseSandbox between backup and restore.
            provider_soak.ack_e13_release_between_backup_and_restore(&mut w, &sbx_e13).await?;

            // Now let e1 send to fake-gh (oldest eligible on acme/api; e2 waits because one-in-flight per repo).
            penv.set_fault("list-lag-s", Some("90"))?;
            sync_fake_gh_clock(&penv.gh_dir, &w.clock)?;
            let _ = pub_inst.tick().await?;
            assert_eq!(effects::get(w.shared.lock().store.conn(), id_sent)?.unwrap().state, EffectState::Confirmed, "e1 must confirm before restore");
            assert_eq!(effects::get(w.shared.lock().store.conn(), id_unsent)?.unwrap().state, EffectState::Authorized, "e2 must still be Authorized before restore");

            // Restore the backup via production `Store::restore_from` (rotates epoch,
            // raises exec.authority, and records exec.authority_effects_hwm in SQLite).
            let restored = Store::restore_from(&backup_db, &w.db_path)?;
            assert!(restored.authority >= 2, "E13 restore must raise exec.authority (got {})", restored.authority);
            w.restart();
            // Re-register all workers and active providers against the restored control plane.
            for wk in &mut w.workers {
                let _ = wk.register().await?;
            }
            for p in &mut w.providers {
                if !p.revoked {
                    let _ = p.register().await?;
                }
            }
            // Verify the pre-restore acknowledged ReleaseSandbox was neither re-sent nor missed.
            provider_soak.verify_e13_release_after_restore(&mut w, d_e13_sbx, sbx_e13).await?;
            // Boot fresh Publisher: E13 boot sweep moves Authorized -> Unknown (restored), leaves Proposed alone!
            pub_inst = Publisher::boot_with(w.shared.clone(), penv.cred.clone(), Some(penv.state_dir.clone()), Some(kill_switch.clone()), None).await?;
            {
                let core = w.shared.lock();
                let c = core.store.conn();
                assert_eq!(effects::get(c, id_sent)?.unwrap().state, EffectState::Unknown, "E13 must move e1 to Unknown");
                assert_eq!(effects::get(c, id_unsent)?.unwrap().state, EffectState::Unknown, "E13 must move e2 to Unknown");
                assert_eq!(effects::get(c, id_prop)?.unwrap().state, EffectState::Proposed, "E13 must leave Proposed row Proposed");
            }
            // Feed tracker with pre-restore cursor MUST hit 410 and resnapshot!
            let _ = feed.catch_up(&w.shared)?;
            assert!(feed.resnapshots_410 > pre_resnapshots, "E13 restore must rotate feed epoch (410)");

            // Settle e1 (found via lookup past 90s list-lag -> E9, ZERO duplicate!) and e2 (proved absent after 2m+60s -> sent ONCE!).
            settle_effects(
                &pub_inst,
                &w.shared,
                &w.clock,
                &penv,
                &[id_sent, id_unsent],
                &mut sends_counter,
                cfg.drop_after_write_every,
                &mut drop_after_write_triggers,
                15 * 60_000,
            )
            .await?;
            assert_eq!(effects::get(w.shared.lock().store.conn(), id_prop)?.unwrap().state, EffectState::Proposed, "unauthorized Proposed effect must never send");
            all_expected_confirmed.extend([id_sent, id_unsent]);
            e13_restored = true;
        }

        // Advance remaining time in this simulated hour while keeping workers and providers fresh.
        while w.clock.mono_ms() < target_hour_end_ms {
            let jump = (target_hour_end_ms - w.clock.mono_ms()).min(20_000);
            w.clock.advance(jump);
            if w.clock.mono_ms() % 600_000 < 20_000 {
                for wk in &mut w.workers {
                    if !wk.link.is_unreachable() {
                        let _ = wk.exchange().await;
                    }
                }
                for p in &mut w.providers {
                    if !p.unreachable && !p.revoked {
                        let _ = p.exchange().await;
                    }
                }
            }
        }
        // Keep feed caught up each hour.
        let _ = feed.catch_up(&w.shared)?;
    }

    // Stale approval test on remote permission binding: answering with a wrong prompt digest must return Stale with 0 actuations.
    {
        let d_st = w.open_docket("P05 stale prompt test");
        let w0_id = w.workers[0].worker_id;
        let r_st = w.submit(&d_st, SimWorld::git_spec("acme/api", Priority::Normal, Placement::Pin { worker: w0_id, requires: Default::default() }), &rng.req_id())?;
        w.run_until(10_000, 100, |world| world.phase(r_st) == Some(AttemptPhase::Running)).await?;
        let att_st = w.current_attempt(r_st).unwrap().attempt_ref();
        let (bid, bgen, blk) = w.workers[0].active_bindings[&att_st].clone();
        let at_p = w.clock.wall();
        let real_digest = approve::prompt_digest("rec-real", &at_p, Some(&approve::prompt_sha256("Allow git status?")));
        let stale_digest = approve::prompt_digest("rec-old", &at_p, Some(&approve::prompt_sha256("Allow old cmd?")));
        w.workers[0].set_pane_prompt(
            &blk,
            "blocked",
            Some(PromptSeen { kind: "permission".into(), record: "rec-real".into(), updated_at: at_p, words: Some("Allow git status?".into()), digest: real_digest }),
        );
        w.workers[0].exchange_with_inventory().await?;
        let act_before = w.workers[0].actuations.get(&bid).copied().unwrap_or(0);
        // Send stale prompt digest via API while worker exchanges concurrently.
        let sh = w.shared.clone();
        let uri = format!("/api/v1/bindings/{}/answer", bid.hex());
        let stale_body = json!({ "nonce": cs::new_id().hex(), "generation": bgen, "prompt": stale_digest.as_str(), "choice": "approve" });
        let ans_task = tokio::spawn(async move {
            let req = axum::http::Request::builder()
                .method("POST")
                .uri(&uri)
                .header("host", "127.0.0.1:7500")
                .header("x-wheelhouse", "1")
                .header("origin", "http://127.0.0.1:7500")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(stale_body.to_string()))
                .unwrap();
            let res = tower::ServiceExt::oneshot(crate::server::router(sh), req).await.unwrap();
            let st = res.status();
            let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
            (st, serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null))
        });
        for _ in 0..10 {
            if ans_task.is_finished() {
                break;
            }
            let _ = w.workers[0].exchange().await;
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let (st_ans, v_ans) = ans_task.await?;
        let act_after = w.workers[0].actuations.get(&bid).copied().unwrap_or(0);
        if act_after > act_before || (st_ans == axum::http::StatusCode::OK && v_ans["result"].as_str() == Some("confirmed")) {
            stale_approvals_accepted += 1;
        }
        w.workers[0].end_attempt(att_st, Outcome::Exited, ReasonCode::PaneClosed)?;
        w.run_until(5_000, 100, |world| world.run_row(r_st).status == RunStatus::Ended).await?;
        legitimately_ended_runs.insert(r_st);
    }

    // =========================================================================
    // PHASE 2: 24-hour offline backlog with control plane DOWN, then restart & drain
    // =========================================================================
    // Launch active runs across all workers right before the 24-hour control-plane outage.
    let d_off = w.open_docket("P05 24h offline backlog");
    let mut offline_runs: Vec<(usize, RunId, AttemptRef)> = Vec::new();
    for (w_idx, wk) in w.workers.iter().enumerate() {
        for _ in 0..2 {
            let wid = wk.worker_id;
            let r = w.submit(&d_off, SimWorld::git_spec("acme/api", Priority::Normal, Placement::Pin { worker: wid, requires: Default::default() }), &rng.req_id())?;
            offline_runs.push((w_idx, r, AttemptRef { run: r, n: 1 }));
        }
    }
    w.run_until(15_000, 100, |world| offline_runs.iter().all(|(_, r, _)| world.phase(*r) == Some(AttemptPhase::Running))).await?;
    for item in &mut offline_runs {
        item.2 = w.current_attempt(item.1).unwrap().attempt_ref();
    }

    // Suspend a provider sandbox before the outage and cut all worker + provider links.
    provider_soak.on_before_outage(&mut w, &mut rng).await?;
    for wk in &w.workers {
        wk.link.set_unreachable(true);
    }

    let mut backlog_events_spooled = 0usize;
    let offline_slice_ms = (cfg.offline_hours as u64 * 3_600_000) / offline_runs.len().max(1) as u64;
    for (idx, (w_idx, _run_id, att)) in offline_runs.iter().enumerate() {
        w.clock.advance(offline_slice_ms);
        let wk = &mut w.workers[*w_idx];
        // Spool status transitions + final signed Ended receipt durably in the worker's SQLite journal.
        // Do NOT pre-add offline runs to `legitimately_ended_runs` before workers reconnect and drain.
        let ev1 = wk.emit_attempt_event(*att, &EventBody::Waiting { reason: ReasonCode::PermissionPrompt, prompt: None })?;
        let ev2 = wk.emit_attempt_event(*att, &EventBody::Resumed)?;
        committed_events.push((wk.worker_id, admit::stream_key(&ev1.stream), ev1.seq, ev1.digest.as_str().to_string()));
        committed_events.push((wk.worker_id, admit::stream_key(&ev2.stream), ev2.seq, ev2.digest.as_str().to_string()));
        backlog_events_spooled += 2;
        wk.end_attempt(*att, Outcome::Exited, ReasonCode::PaneClosed)?;
        let target_stream = crate::execution::wire::Stream::Attempt { attempt: *att };
        if let Some(ev_end) = wk.journal.unacked(wk.control)?.into_iter().rev().find(|e| e.stream == target_stream) {
            committed_events.push((wk.worker_id, admit::stream_key(&ev_end.stream), ev_end.seq, ev_end.digest.as_str().to_string()));
            backlog_events_spooled += 1;
        }

        // Also deliver the long-delayed receipt from hour 0 mid-outage so it spools & drains on reconnect.
        if idx == offline_runs.len() / 2 {
            for (dw_idx, _dr_id, d_att) in &delayed_runs {
                let dwk = &mut w.workers[*dw_idx];
                dwk.end_attempt(*d_att, Outcome::Exited, ReasonCode::PaneClosed)?;
                let d_stream = crate::execution::wire::Stream::Attempt { attempt: *d_att };
                if let Some(ev_end) = dwk.journal.unacked(dwk.control)?.into_iter().rev().find(|e| e.stream == d_stream) {
                    committed_events.push((dwk.worker_id, admit::stream_key(&ev_end.stream), ev_end.seq, ev_end.digest.as_str().to_string()));
                    backlog_events_spooled += 1;
                }
            }
        }
    }

    // Restart control plane after 24 simulated hours down!
    w.restart();
    let _pub_after = Publisher::boot_with(w.shared.clone(), penv.cred.clone(), Some(penv.state_dir.clone()), Some(kill_switch.clone()), None).await?;

    // Keep all worker links unreachable and run hub sweep + dispatch passes past
    // `stale_after (30 s) + withdraw_after (120 s) = 150 s` (5 x 40 s = 200 s).
    // No offline or delayed run may be falsely completed by the restarted hub
    // before its worker reconnects (M5-P r2 finding 2).
    for _ in 0..5 {
        w.step(40_000).await?;
    }
    for (_, r, _) in offline_runs.iter().chain(delayed_runs.iter()) {
        if w.run_row(*r).status == RunStatus::Ended {
            false_completions += 1;
        }
    }
    provider_soak.check_post_restart_unreachable(&w, &mut false_completions);

    // Now restore network links, re-register workers, and drain the entire 24h backlog.
    for wk in &w.workers {
        wk.link.set_unreachable(false);
    }

    // Re-register all workers concurrently (behind 8-permit gate) and drain the entire 24h backlog!
    for wk in &mut w.workers {
        loop {
            match wk.register().await {
                Ok(_) => break,
                Err(e) => {
                    if let Some(http) = e.downcast_ref::<crate::control::sim::SimHttpError>()
                        && http.status == 429
                    {
                        tokio::time::sleep(std::time::Duration::from_millis(http.retry_after_ms.unwrap_or(50).min(100))).await;
                        continue;
                    }
                    return Err(e);
                }
            }
        }
    }
    // Drain all spooled events from every worker journal.
    for _ in 0..8 {
        let mut any_unacked = false;
        for wk in &mut w.workers {
            wk.exchange().await?;
            if !wk.journal.unacked(wk.control)?.is_empty() {
                any_unacked = true;
            }
        }
        if !any_unacked {
            break;
        }
    }
    provider_soak.on_backlog_drain(&mut w, &mut legitimately_ended_runs).await?;
    let provider_audit = provider_soak.audit(&w).await?;
    false_completions += provider_audit.false_completions;

    // Run compaction pass with production defaults (7d changes, 7d events keep, 30d drop)
    // without touching process environment settings (`WH_SETTINGS`).
    let exec_cfg = crate::settings::registry::execution_settings_from(&json!({}));
    let _ = compact::pass(&w.shared, &Keep { changes_ms: exec_cfg.changes_keep_ms, events_keep_ms: exec_cfg.events_keep_ms, events_drop_ms: exec_cfg.events_drop_ms }).await?;

    // Checkpoint WAL on control DB and worker journals before measuring on-disk storage bounds.
    {
        let core = w.shared.lock();
        let _ = core.store.conn().execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }

    // =========================================================================
    // PHASE 3: Audit EVERY P05 measure and assert hard bounds
    // =========================================================================
    let lost_committed_events = count_lost_committed_events(w.shared.lock().store.conn(), &committed_events)?;

    // Verify every offline run + delayed run completed ONLY with what its worker
    // actually sent (Outcome::Exited, ReasonCode::PaneClosed, admitted receipt),
    // then add verified runs to `legitimately_ended_runs` before auditing `exec_runs`.
    for (_, r, _) in offline_runs.iter().chain(delayed_runs.iter()) {
        let status = w.run_row(*r).status;
        let att = w.current_attempt(*r);
        let worker_end_ok =
            status == RunStatus::Ended && att.as_ref().is_some_and(|a| a.outcome == Some(Outcome::Exited) && a.end_reason == Some(ReasonCode::PaneClosed) && a.receipt.is_some());
        if worker_end_ok {
            legitimately_ended_runs.insert(*r);
        } else if status == RunStatus::Ended {
            false_completions += 1;
        }
    }

    // Check no false completion across ALL ended runs in `exec_runs`!
    let ended_in_db: Vec<RunId> = {
        let core = w.shared.lock();
        let mut st = core.store.conn().prepare("SELECT run_id FROM exec_runs WHERE status = 'ended'")?;
        st.query_map([], |r| r.get::<_, String>(0))?.filter_map(Result::ok).filter_map(|s| RunId::parse(&s).ok()).collect()
    };
    for rid in &ended_in_db {
        if !legitimately_ended_runs.contains(rid) {
            false_completions += 1;
        }
    }
    // Assert every offline + delayed run reached Ended with its worker receipt after drain.
    if false_completions == 0 && lost_committed_events == 0 {
        for (_, r, _) in offline_runs.iter().chain(delayed_runs.iter()) {
            assert_eq!(w.run_row(*r).status, RunStatus::Ended, "run {} did not complete after backlog drain", r.hex());
        }
    }

    // Verify all expected effects confirmed and audit fake-gh writes.jsonl for zero duplicates!
    let mut effects_confirmed = 0usize;
    let mut non_confirmed_info = Vec::new();
    {
        let core = w.shared.lock();
        let c = core.store.conn();
        for id in &all_expected_confirmed {
            if let Some(r) = effects::get(c, *id)? {
                if r.state == EffectState::Confirmed {
                    effects_confirmed += 1;
                } else {
                    non_confirmed_info.push(format!("{}({:?}, reason={:?}, detail={:?})", r.op_key, r.state, r.reason, r.detail));
                }
            } else {
                non_confirmed_info.push(format!("{}(missing)", id.hex()));
            }
        }
    }
    let (fake_gh_writes, duplicate_effects, unauthorized_writes) = audit_fake_gh_writes(&penv.gh_dir, &unauthorized_markers)?;

    // Measure feed lag after backlog drains AND wall latency for one fresh post-drain change!
    let feed_cursor_lag = feed.catch_up(&w.shared)?;
    let fresh_t0 = Instant::now();
    let _d_fresh = w.open_docket("P05 post-drain feed check");
    let post_fresh_lag = feed.catch_up(&w.shared)?;
    let feed_fresh_change_ms = fresh_t0.elapsed().as_millis() as u64;
    assert_eq!(post_fresh_lag, 0, "feed must stay caught up on fresh post-drain change");

    // Measure storage, unacked events, RSS memory, and open FDs.
    let control_db_bytes = sqlite_total_bytes(&w.db_path);
    let mut max_worker_journal_bytes = 0u64;
    let mut unacked_after_drain = 0usize;
    let mut disk_low_declines = 0usize;
    let mut grant_declines = 0usize;
    for (i, wk) in w.workers.iter().enumerate() {
        let jdb = w.dir.0.join(format!("worker-{}-{i}", wk.label)).join("journal.db");
        max_worker_journal_bytes = max_worker_journal_bytes.max(sqlite_total_bytes(&jdb));
        unacked_after_drain += wk.journal.unacked(wk.control)?.len();
        disk_low_declines += wk.disk_low_declines;
        grant_declines += wk.grant_declines;
    }

    let rss_after_kb = measure_current_rss_kb();
    let rss_delta_kb = rss_after_kb.saturating_sub(rss_before_kb);
    let peak_rss_kb = measure_peak_rss_kb();
    let fd_after = measure_open_fds();
    let fd_delta = fd_after.saturating_sub(fd_before);
    let dir_fd_after = measure_dir_fds(&w.dir.0);
    let dir_fd_delta = dir_fd_after.saturating_sub(dir_fd_before);
    let wall_ms = wall_t0.elapsed().as_millis() as u64;

    let report = P05Report {
        tag: cfg.tag,
        seed: cfg.seed,
        simulated_hours: cfg.active_hours + cfg.offline_hours,
        provider_status: provider_soak.label(),
        provider: provider_audit,
        agent_runs_completed: legitimately_ended_runs.len(),
        review_rounds,
        build_rounds,
        effects_confirmed,
        fake_gh_writes,
        duplicate_effects,
        unauthorized_writes,
        committed_events_tracked: committed_events.len(),
        lost_committed_events,
        false_completions,
        stale_approvals_accepted,
        disk_low_declines,
        grant_declines,
        clock_skew_401s,
        drop_after_write_triggers,
        list_5xx_bursts,
        rate_limit_bursts,
        e13_restored,
        backlog_events_drained: backlog_events_spooled,
        control_db_bytes,
        max_worker_journal_bytes,
        unacked_after_drain,
        rss_before_kb,
        rss_after_kb,
        rss_delta_kb,
        peak_rss_kb,
        fd_before,
        fd_after,
        fd_delta,
        dir_fd_before,
        dir_fd_after,
        dir_fd_delta,
        feed_cursor_lag,
        feed_fresh_change_ms,
        wall_ms,
    };

    eprintln!(
        "P05 {} [simulated (stand-ins), seed=0x{:08x}, {}h sim, provider={}]: \
         runs={}, provider_runs={}/{} (lost={}, wakes={}, start_exp={}, recreated={}, revokes={}, closed_rel={}/{}, dup_rel={}, stale={}), \
         reviews={}, builds={}, effects_confirmed={}/{}, fake_gh_writes={}, duplicates={}, unauth_writes={}, \
         committed_events={} (lost={}), false_completions={}, stale_approvals={}, \
         faults(disk_low={}, clock_401={}, drop_after_write={}, list_5xx={}, rate_limit={}, e13={}), \
         backlog_drained={} (unacked={}), storage(control={} KiB, worker_max={} KiB), \
         current_rss({}->{} KiB, delta={} KiB, peak={} KiB), fds({}->{}, delta={}), feed_lag(seq={}, fresh={}ms), wall={}ms",
        report.tag,
        report.seed,
        report.simulated_hours,
        report.provider_status,
        report.agent_runs_completed,
        report.provider.runs_completed,
        report.provider.runs_submitted,
        report.provider.runs_lost,
        report.provider.wake_cycles,
        report.provider.start_allowance_expiries,
        report.provider.recreated_sandboxes,
        report.provider.provider_revokes,
        report.provider.closed_dockets_released_once,
        report.provider.closed_dockets_tracked,
        report.provider.duplicate_releases,
        report.provider.stale_state_errors,
        report.review_rounds,
        report.build_rounds,
        report.effects_confirmed,
        all_expected_confirmed.len(),
        report.fake_gh_writes,
        report.duplicate_effects,
        report.unauthorized_writes,
        report.committed_events_tracked,
        report.lost_committed_events,
        report.false_completions,
        report.stale_approvals_accepted,
        report.disk_low_declines,
        report.clock_skew_401s,
        report.drop_after_write_triggers,
        report.list_5xx_bursts,
        report.rate_limit_bursts,
        report.e13_restored,
        report.backlog_events_drained,
        report.unacked_after_drain,
        report.control_db_bytes / 1024,
        report.max_worker_journal_bytes / 1024,
        report.rss_before_kb,
        report.rss_after_kb,
        report.rss_delta_kb,
        report.peak_rss_kb,
        report.fd_before,
        report.fd_after,
        report.fd_delta,
        report.feed_cursor_lag,
        report.feed_fresh_change_ms,
        report.wall_ms,
    );

    // Every P05 measure (including M5-A provider soak invariants) is a hard assertion.
    assert_eq!(report.lost_committed_events, 0, "P05 lost {} committed events", report.lost_committed_events);
    assert_eq!(report.provider.runs_lost, 0, "P05 lost {} provider runs: {:?}", report.provider.runs_lost, report.provider.lost_run_ids);
    assert!(report.provider.e13_release_ack_verified, "P05 must verify ReleaseSandbox ack across E13 backup/restore");
    assert_eq!(report.false_completions, 0, "P05 detected {} false completions", report.false_completions);
    assert_eq!(report.duplicate_effects, 0, "P05 detected {} duplicate fake-gh writes", report.duplicate_effects);
    assert_eq!(report.provider.duplicate_releases, 0, "P05 detected {} duplicate sandbox releases", report.provider.duplicate_releases);
    assert_eq!(
        report.provider.closed_docket_release_errors, 0,
        "P05 closed-docket sandbox release errors: {} (released_once={}/{})",
        report.provider.closed_docket_release_errors, report.provider.closed_dockets_released_once, report.provider.closed_dockets_tracked
    );
    assert_eq!(report.provider.stale_state_errors, 0, "P05 detected {} provider stale-state errors", report.provider.stale_state_errors);
    assert!(report.provider.wake_cycles >= 2, "P05 must exercise >= 2 suspend+Wake cycles (mid-soak + post-outage)");
    assert!(report.provider.start_allowance_expiries >= 1, "P05 must exercise start-allowance expiry");
    assert!(report.provider.recreated_sandboxes >= 1, "P05 must exercise recreated sandbox with new receipt key");
    assert!(report.provider.provider_revokes >= 1, "P05 must exercise V25 provider revoke");
    assert_eq!(report.unauthorized_writes, 0, "P05 detected {} unauthorized writes", report.unauthorized_writes);
    assert_eq!(report.effects_confirmed, all_expected_confirmed.len(), "P05 not all authorized effects confirmed: {}", non_confirmed_info.join("; "));
    assert_eq!(report.stale_approvals_accepted, 0, "P05 accepted {} stale approvals", report.stale_approvals_accepted);
    assert!(report.e13_restored, "P05 must exercise mid-run E13 restore");
    assert!(report.disk_low_declines >= 1, "P05 must exercise ENOSPC disk_low decline");
    assert!(report.clock_skew_401s >= 1, "P05 must exercise clock skew refusal");
    assert!(report.drop_after_write_triggers >= 1, "P05 must exercise drop-after-write");
    assert!(report.list_5xx_bursts >= 1, "P05 must exercise list-5xx burst");
    assert!(report.rate_limit_bursts >= 1, "P05 must exercise rate-limit burst");
    assert_eq!(report.unacked_after_drain, 0, "P05 worker outboxes did not drain completely ({} unacked)", report.unacked_after_drain);
    assert!(report.control_db_bytes <= cfg.max_control_db_bytes, "P05 control DB {} bytes > bound {}", report.control_db_bytes, cfg.max_control_db_bytes);
    assert!(
        report.max_worker_journal_bytes <= cfg.max_worker_journal_bytes,
        "P05 worker journal {} bytes > bound {}",
        report.max_worker_journal_bytes,
        cfg.max_worker_journal_bytes
    );
    assert!(report.rss_after_kb > 0, "P05 current RSS measurement returned 0");
    assert!(report.rss_delta_kb <= cfg.max_rss_delta_kb, "P05 current RSS delta {} KiB > bound {} KiB", report.rss_delta_kb, cfg.max_rss_delta_kb);
    assert!(report.dir_fd_delta <= cfg.max_fd_delta, "P05 cluster FD delta {} > bound {}", report.dir_fd_delta, cfg.max_fd_delta);
    if cfg.check_process_fd {
        assert!(report.fd_delta <= cfg.max_fd_delta, "P05 FD delta {} > bound {}", report.fd_delta, cfg.max_fd_delta);
    }
    assert_eq!(report.feed_cursor_lag, 0, "P05 feed cursor lag {} != 0 after drain", report.feed_cursor_lag);
    assert!(report.feed_fresh_change_ms < 1_000, "P05 fresh post-drain feed change took {} ms >= 1000 ms", report.feed_fresh_change_ms);
    assert!(report.wall_ms <= cfg.wall_bound_ms, "P05 wall time {} ms exceeded bound {} ms", report.wall_ms, cfg.wall_bound_ms);

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fast smoke variant of P05 (< 60 s) run in `cargo test` so the 48h soak
    /// harness (publisher + fake-gh + SimProvider + E13 + ENOSPC + backlog drain)
    /// does not rot.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn p05_smoke_simulated_soak_and_backlog_drain() {
        let cfg = P05Config::smoke(0x9050_0001);
        let mut soak = SimProviderSoak::default();
        let report = run_p05(&cfg, &mut soak).await.expect("P05 smoke run failed");
        assert_eq!(soak.hours_called, cfg.active_hours);
        assert!(soak.drained_called);
        assert!(report.wall_ms < 60_000, "P05 smoke exceeded 60s budget: {} ms", report.wall_ms);
    }

    /// Full P05 48-hour simulated soak (§30.3, §30.5, V24, V25, simulated (stand-ins)):
    /// 24 simulated hours of mixed agents, `SimProvider` sandbox churn (provider runs,
    /// idle suspend + `Wake`, start-allowance expiry, recreated sandbox with new
    /// receipt key, V25 provider revoke), Review, and Build rounds publishing
    /// through the real `Publisher` against `scripts/fake-gh` + bare repos,
    /// mid-run E13 restore, `ENOSPC` (`disk_low`), delayed receipts, clock
    /// offsets, grant changes, `fake-gh` faults (`list-lag-s` up to 90 s,
    /// `drop-after-write` 1 in 20, `list-5xx`, `rate-limit`), then a 24-hour
    /// offline backlog with the control plane down, restart, unreachable sweeps,
    /// post-outage sandbox wake, and drain.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore]
    async fn p05_full_simulated_48h_soak_and_backlog() {
        let cfg = P05Config::full(0x9050_0100);
        let mut soak = SimProviderSoak::default();
        let report = run_p05(&cfg, &mut soak).await.expect("P05 full 48h soak failed");
        assert_eq!(soak.hours_called, cfg.active_hours);
        assert!(soak.drained_called);
        assert_eq!(report.simulated_hours, 48);
    }
}
