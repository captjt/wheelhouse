//! The embedded link: the hub's control plane and
//! its own worker, in one `wh serve`, speaking the worker protocol by
//! direct calls instead of HTTPS. Same messages, sequence numbers and
//! outbox rows as a remote link.
//!
//! - [`install`]: at boot, the control plane enrolls its embedded worker
//!   before the link registers, and admits through the hub.
//! - [`HubAdmit`]: `worker::Admit`, the `/exec` handler's way in. `started`
//!   commits A11 (or A23a) with `agents::adopt` after it, under the same
//!   lock; `exec_failed` ends the attempt through the tracker's
//!   A19t, `failed`, `exec_failed`.
//! - [`Embedded`]: `worker::link::ControlLink`: `register` answers Welcome,
//!   `exchange` admits the worker's events in one commit and
//!   hands back what waits in the outbox, waiting for one when there's none.
//! - [`run`]: the worker's `pump` over that link, supervised.
//!
//! Locks: the worker never holds its journal while it calls in here,
//! and nothing here calls the worker while it holds the hub's.

use anyhow::{Context, Result, bail};
use rusqlite::{OptionalExtension, params};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use super::admit::{self, NotStarted};
use super::dispatch;
use super::store as cs;
use crate::execution::codes::ReasonCode;
use crate::execution::ids::{ControlId, SessionId, WorkerId};
use crate::execution::wire::{self, ExchangeRequest, ExchangeResponse, Header, Principal, Register, ResumeVerdict, Stream, StreamCursor, Verdict, Welcome};
use crate::hub::Shared;
use crate::worker::link::{BoxFut, ControlLink};
use crate::worker::{Admission, Admit, ExecStart, Worker};

/// At boot, before the link registers: the control plane
/// enrolls its embedded worker (`exec_workers`, `kind: embedded`, labeled
/// with the fleet node id or `this-mac`, the owner's trust, every role),
/// the dispatcher takes it, and `/exec` admits through this hub. Without
/// it, starts take the legacy path.
pub fn install(shared: &Shared, w: &Worker) -> Result<()> {
    let control = {
        let mut core = shared.lock();
        let label = core.fleet.node().unwrap_or("this-mac").to_string();
        let k = w.signer.key();
        let key = k.keyid();
        let pubkey = k.pubkey_base64();
        let at = crate::time::now_ms();
        let control = core.store.write(|tx| {
            let c = tx.conn();
            let control = cs::control_id(c)?;
            // A key made while the hub was down is a rekey too:
            // never a key changed in place under its enrollment.
            if cs::embedded_worker(c)? == Some(w.worker) {
                rekey_with_pub(c, w.worker, &key, pubkey.as_deref(), &at)?;
            }
            cs::enroll_embedded_with_pub(c, w.worker, &label, &key, pubkey.as_deref(), &at)?;
            let n = cs::worker(c, w.worker)?.map_or(1, |r| r.enrollment);
            c.execute("INSERT OR IGNORE INTO exec_worker_keys (worker_id, enrollment, key, pubkey) VALUES (?1, ?2, ?3, ?4)", params![w.worker.hex(), i64::from(n), key, pubkey])?;
            Ok(control)
        })?;
        core.runs.worker = Some(w.clone());
        control
    };
    // Every other control plane is remote to it. Its
    // journal, never under the hub lock.
    w.set_own_control(control)?;
    w.set_admit(Arc::new(HubAdmit(shared.clone())));
    w.set_blobs(Arc::new(HubBlobs(shared.clone())));
    Ok(())
}

/// The embedded worker made a new key (`wh worker leave --new-key`, or a
/// rotation with a remote control plane): this control plane takes it as
/// a rotation, so its receipts are checked by the key of
/// their own enrollment from now on.
pub fn rekeyed(shared: &Shared, w: &Worker) -> Result<()> {
    let k = w.signer.key();
    rekeyed_to_with_pub(shared, w, &k.keyid(), k.pubkey_base64().as_deref())
}

/// `rekeyed` with the key the worker is about to sign with: called before
/// its signer swaps, so no tracker receipt names the old enrollment with
/// the new key. The same key again changes nothing.
#[cfg_attr(not(test), allow(dead_code))]
pub fn rekeyed_to(shared: &Shared, w: &Worker, key: &str) -> Result<()> {
    rekeyed_to_with_pub(shared, w, key, None)
}

pub fn rekeyed_to_with_pub(shared: &Shared, w: &Worker, key: &str, pubkey: Option<&str>) -> Result<()> {
    let mut core = shared.lock();
    if core.runs.worker.as_ref().is_none_or(|x| x.worker != w.worker) {
        return Ok(());
    }
    let at = crate::time::now_ms();
    let moved = core.store.write(|tx| rekey_with_pub(tx.conn(), w.worker, key, pubkey, &at))?;
    if moved {
        core.runs.wake();
        say!("runs: this hub's own worker has a new key (enrollment raised)");
    }
    Ok(())
}

/// The embedded worker's new `key` applied as a rotation's commit does,
/// with no invite or `prior` (the process that holds the old key is the one
/// asking), in the caller's transaction: `enrollment` + 1, the key in
/// `exec_worker_keys` and the old one retired, every attempt not Ended
/// moved to the new enrollment, audited `rotate`. Its commands and
/// principal stream go on as they are: both ends are this process, so
/// nothing from the old enrollment is sent again. The same key again
/// changes nothing. True when it moved.
#[cfg_attr(not(test), allow(dead_code))]
pub fn rekey(c: &rusqlite::Connection, worker: WorkerId, key: &str, at: &str) -> Result<bool> {
    rekey_with_pub(c, worker, key, None, at)
}

pub fn rekey_with_pub(c: &rusqlite::Connection, worker: WorkerId, key: &str, pubkey: Option<&str>, at: &str) -> Result<bool> {
    let Some(row) = cs::worker(c, worker)? else { return Ok(false) };
    if row.key.as_deref() == Some(key) {
        return Ok(false);
    }
    let n = row.enrollment;
    c.execute("UPDATE exec_workers SET key = ?2, pubkey = ?3, enrollment = ?4, updated_at = ?5 WHERE worker_id = ?1", params![worker.hex(), key, pubkey, i64::from(n + 1), at])?;
    crate::control::enroll::worker_keys(c, worker, Some((n, row.key.as_deref(), row.pubkey.as_deref())), n + 1, key, pubkey, at)?;
    crate::control::enroll::move_enrollment(c, worker, n, n + 1, false, at)?;
    crate::control::enroll::audit(c, "owner", "rotate", &cs::worker_principal(worker), Some("rekey"), at)?;
    Ok(true)
}

/// `install` with the worker `wh serve` booted, if it booted one.
pub fn install_booted(shared: &Shared) {
    let Some(w) = crate::worker::installed() else { return };
    if let Err(e) = install(shared, &w) {
        say!("runs: the embedded worker isn't enrolled, so starts take the legacy path: {e:#}");
    }
    // The dispatcher's boot step, here before anything is served: a run submitted in
    // the boot window is never taken for one the last boot left.
    crate::control::dispatch::settle_left(shared);
}

/// The worker's link to this control plane, pumped until the hub stops: a
/// failed register or exchange is said, and the link starts again a second
/// later.
pub async fn run(shared: Shared) {
    let Some(w) = shared.lock().runs.worker.clone() else { return };
    let link = match Embedded::new(&shared, &w) {
        Ok(l) => Arc::new(l),
        Err(e) => {
            say!("runs: the embedded link can't start: {e:#}");
            return;
        }
    };
    loop {
        // A switch of Rex's backend changes RuntimeCap: register again
        // (counted before the pump's register reads it).
        let seen = w.rex.switch_count();
        if let Err(e) = w.rex.until_switched_from(seen, w.pump(link.clone())).await {
            say!("runs: the embedded link stopped: {e:#}; it starts again in a second");
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

// ---- admission ------------------------------------------------------------------------

/// `worker::Blobs` for the embedded worker: direct access to the hub's blob
/// store, checking the same digest rules without HTTP.
pub struct HubBlobs(pub Shared);

impl crate::worker::Blobs for HubBlobs {
    fn get_blob(&self, _attempt: crate::execution::ids::AttemptRef, digest: &crate::execution::ids::Digest) -> Result<Vec<u8>> {
        let core = self.0.lock();
        let bytes = core.store.blob(digest.hex())?.ok_or_else(|| anyhow::anyhow!("blob {digest} not found"))?;
        Ok(bytes)
    }

    fn put_blob(&self, _attempt: crate::execution::ids::AttemptRef, digest: &crate::execution::ids::Digest, _purpose: &str, bytes: &[u8]) -> Result<()> {
        anyhow::ensure!(crate::execution::ids::Digest::of(bytes) == *digest, "blob bytes do not match {digest}");
        let mut core = self.0.lock();
        let at = core.clock.wall();
        core.store.put_blob(digest.hex(), bytes, &at)?;
        Ok(())
    }

    fn put_lineage_blob(&self, _lineage: &str, _generation: u32, _head: &str, digest: &crate::execution::ids::Digest, bytes: &[u8]) -> Result<()> {
        anyhow::ensure!(crate::execution::ids::Digest::of(bytes) == *digest, "blob bytes do not match {digest}");
        let mut core = self.0.lock();
        let at = core.clock.wall();
        core.store.put_blob(digest.hex(), bytes, &at)?;
        Ok(())
    }
}

/// `worker::Admit` for the hub the worker runs in.
pub struct HubAdmit(pub Shared);

impl Admit for HubAdmit {
    /// `started_embedded` (A11 from Starting, or A23a from
    /// Unknown with prior Starting, idempotent), which runs `agents::adopt`
    /// after its commit under the same lock.
    fn started(&self, s: &ExecStart) -> Admission {
        let mut core = self.0.lock();
        let fill = fill_of(&core, s).unwrap_or_else(|e| {
            say!("runs: {}'s pane couldn't be read to fill in: {e:#}", s.attempt);
            None
        });
        let r = admit::started_embedded_with(&mut core, admit::Exec { binding: s.binding, activation: s.activation, generation: s.generation }, fill);
        core.runs.changed(s.attempt.run);
        core.runs.wake();
        match r {
            Ok(Ok(_)) => Admission::Admitted,
            Ok(Err(NotStarted::Canceled)) => Admission::Refused { reason: ReasonCode::CanceledByOwner, canceled: true },
            Ok(Err(NotStarted::Refused(reason, why))) => {
                say!("runs: {} wasn't admitted ({}): {why}", s.attempt, cs::word(&reason));
                Admission::Refused { reason, canceled: false }
            }
            Err(e) => Admission::Unavailable(format!("{e:#}")),
        }
    }

    /// The agent's exec failed after its admission. The tracker's end
    /// (`agents::exec_failed`): the pane's release and A19t
    /// (`failed`, `exec_failed`) in one commit, with the worker's
    /// `observed_exit` receipt, then `Settle`.
    fn exec_failed(&self, s: &ExecStart, why: &str) {
        let mut core = self.0.lock();
        say!("runs: {}'s agent didn't exec: {why}", s.attempt);
        match crate::agents::exec_failed(&mut core, &s.block) {
            Ok(()) => {
                core.live_changed();
                core.runs.outbox.notify_waiters();
            }
            Err(e) => say!("runs: ending {} after its failed exec: {e:#}", s.attempt),
        }
        core.runs.changed(s.attempt.run);
    }
}

/// A wrapper that registered with no `Bound` after it:
/// its binding has the block from the registration but no session. The
/// pane as the mirror shows it (the exec's session, else the mirror's), for
/// admission to fill in once the `/exec` is admitted (R2-8).
fn fill_of(core: &crate::hub::Core, s: &ExecStart) -> anyhow::Result<Option<admit::Fill>> {
    let Some(b) = cs::binding(core.store.conn(), s.binding)? else { return Ok(None) };
    if b.session.is_some() {
        return Ok(None);
    }
    let pane = core.mirror.panes.get(&s.block).cloned();
    let session = match (s.session.as_str(), &pane) {
        ("", Some(p)) => p.session_id.clone(),
        ("", None) => return Ok(None),
        (x, _) => x.to_string(),
    };
    let window = pane.as_ref().and_then(|p| p.window_id.clone());
    let named = |l: &str| l == b.label || l.strip_prefix(&format!("{}-", b.label)).is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()));
    let label = pane.as_ref().map(|p| p.label.clone()).filter(|l| named(l)).unwrap_or_else(|| b.label.clone());
    Ok(Some(admit::Fill { session, window, label }))
}

// ---- the link ------------------------------------------------------------------------

/// The embedded `ControlLink`: direct calls into the hub's admission and
/// its outbox, under the hub lock, never across an await.
pub struct Embedded {
    shared: Shared,
    control: ControlId,
    worker: WorkerId,
    outbox: Arc<tokio::sync::Notify>,
    /// The worker itself: its grant is set before the commands of the reply
    /// that carries it, as a remote link's is. None in tests that
    /// drive the link alone.
    w: Option<Worker>,
}

impl Embedded {
    pub fn new(shared: &Shared, w: &Worker) -> Result<Embedded> {
        let mut core = shared.lock();
        let control = core.store.write(|tx| cs::control_id(tx.conn()))?;
        Ok(Embedded { shared: shared.clone(), control, worker: w.worker, outbox: core.runs.outbox.clone(), w: Some(w.clone()) })
    }

    #[cfg(test)]
    pub fn for_test(shared: Shared, control: ControlId, worker: WorkerId) -> Embedded {
        let outbox = shared.lock().runs.outbox.clone();
        Embedded { shared, control, worker, outbox, w: None }
    }
}

/// The embedded worker's grant as stored, if it reads as one.
fn grant_of(c: &rusqlite::Connection, w: WorkerId) -> Result<Option<crate::execution::worker::Grant>> {
    let g: Option<String> = c.query_row("SELECT grant_json FROM exec_workers WHERE worker_id = ?1", [w.hex()], |r| r.get(0)).optional()?;
    Ok(g.and_then(|g| serde_json::from_str(&g).ok()))
}

impl ControlLink for Embedded {
    fn control(&self) -> ControlId {
        self.control
    }

    /// A new session and connection for this boot; its Rex
    /// installations kept (`exec_runtimes`, one driver per Rex); the
    /// commands it journaled acknowledged; its streams' committed cursors;
    /// and a verdict for each attempt it holds: `stop` for one canceled
    /// meanwhile, `void` for one this control plane doesn't know, else
    /// `continue`.
    fn register(&self, r: Register) -> BoxFut<'_, Result<Welcome>> {
        Box::pin(async move {
            let Principal::Worker { worker, .. } = r.principal else { bail!("the embedded link takes a worker, not a provider") };
            if worker != self.worker || r.control != self.control {
                bail!("the embedded link is {}'s to {}, not {worker}'s to {}", self.worker, self.control, r.control);
            }
            let Some(minor) = super::worker_api::negotiate(r.v, (r.minor_min, r.minor_max)) else {
                bail!(
                    "this control plane speaks protocol {}.0 to {}.{}; the worker speaks {}.{} to {}.{}",
                    wire::PROTOCOL_MAJOR,
                    wire::PROTOCOL_MAJOR,
                    wire::PROTOCOL_MINOR,
                    r.v,
                    r.minor_min,
                    r.v,
                    r.minor_max
                );
            };
            let tag = r.principal.tag();
            let principal = cs::worker_principal(worker);
            let session = SessionId(cs::new_id());
            let at = crate::time::now_ms();
            let caps = r.capabilities.as_ref().map(serde_json::to_string).transpose()?;
            let report_json = r.config_report.as_ref().map(serde_json::to_string).transpose()?;
            let mut core = self.shared.lock();
            let (connection, authority, acks, resume, grant, config, features) = core.store.write(|tx| {
                let c = tx.conn();
                let prev_features = cs::principal_features(c, &principal)?;
                let features = super::worker_api::negotiated_features(c, &principal, r.capabilities.as_ref(), minor)?;
                let features_json = serde_json::to_string(&features)?;
                c.execute(
                    "UPDATE exec_workers SET connection = connection + 1, session_id = ?2, boot_id = ?3, capabilities = COALESCE(?4, capabilities), last_seen_at = ?5, updated_at = ?5, minor = ?6, features = ?7, config_report_json = COALESCE(?8, config_report_json) WHERE worker_id = ?1",
                    params![worker.hex(), session.hex(), r.boot.hex(), caps, at, i64::from(minor), features_json, report_json],
                )?;
                let connection: i64 = c.query_row("SELECT connection FROM exec_workers WHERE worker_id = ?1", [worker.hex()], |x| x.get(0)).context("the embedded worker isn't enrolled")?;
                for rt in r.inventory.runtimes.iter().filter(|rt| !rt.instance.is_empty()) {
                    c.execute(
                        "INSERT INTO exec_runtimes (runtime, instance, worker_id, seen_at) VALUES ('rex', ?1, ?2, ?3)
                         ON CONFLICT (runtime, instance) DO UPDATE SET worker_id = ?2, seen_at = ?3",
                        params![rt.instance, worker.hex(), at],
                    )?;
                }
                cs::ack_commands(c, &principal, r.cursors.commands_acked)?;
                cs::supersede_unsupported_outbox(c, &principal, &features)?;
                super::lineages::on_worker_registered(c, worker, &at)?;
                if !features.is_subset(&prev_features) {
                    let _ = crate::control::outbox::requeue_superseded(c, &principal, &at)?;
                }
                let mut acks = Vec::new();
                for sc in &r.cursors.written {
                    let committed: Option<i64> =
                        c.query_row("SELECT committed FROM exec_cursors WHERE principal = ?1 AND stream = ?2", params![tag, admit::stream_key(&sc.stream)], |x| x.get(0)).optional()?;
                    if let Some(seq) = committed {
                        acks.push(StreamCursor { stream: sc.stream.clone(), seq: seq as u64 });
                    }
                }
                let mut held: BTreeSet<_> = r.inventory.reservations.iter().map(|x| x.attempt).collect();
                held.extend(r.inventory.launches.iter().map(|x| x.attempt));
                let mut resume = Vec::new();
                for attempt in held {
                    // `void` for what this control plane no longer
                    // holds (an attempt that ended, or one it doesn't know);
                    // `stop` for a live one canceled meanwhile; else `continue`.
                    let verdict = match (cs::run(c, attempt.run)?, cs::attempt(c, attempt)?) {
                        (_, Some(a)) if a.phase == crate::execution::state::AttemptPhase::Ended => Verdict::Void,
                        (Some(run), Some(_)) if run.desired == crate::execution::state::Desired::Cancel => Verdict::Stop,
                        (Some(_), Some(_)) => Verdict::Continue,
                        _ => Verdict::Void,
                    };
                    resume.push(ResumeVerdict { attempt, verdict });
                }
                Ok((connection as u64, cs::authority(c)?, acks, resume, grant_of(c, worker)?, cs::worker_config(c, worker)?, features))
            })?;
            // Its capacity and runtimes, for the views: it has no
            // link of its own to show.
            core.workers.embedded_registered(worker, &r);
            if let Some(g) = &grant {
                core.workers.grant_went(worker, g.revision, true);
            }
            let config_supported = features.contains(wire::CONFIG_FEATURE);
            core.workers.config_went(worker, config.revision, true, config_supported);
            core.runs.set_linked();
            core.runs.wake();
            drop(core);
            let welcome_config = (config_supported && config.revision > 0).then_some(config);
            // Its grant & managed config, before anything the link brings next.
            if let (Some(g), Some(w)) = (&grant, &self.w) {
                w.set_grant(self.control, r.principal.enrollment(), g.clone());
            }
            if let (Some(cfg), Some(w)) = (&welcome_config, &self.w) {
                w.apply_remote_config(self.control, cfg.clone());
            }
            Ok(Welcome {
                header: Header { v: wire::PROTOCOL_MAJOR, minor, control: self.control, authority, principal: r.principal, session, connection, boot: r.boot },
                features,
                grant,
                config: welcome_config,
                tuning: wire::Tuning::default(),
                acks,
                resume,
                signature: None,
                control_key_rollover: None,
            })
        })
    }

    /// The worker's events, then the commands: the worker's journaled commands
    /// acknowledged, its events admitted in one commit, the runs they moved
    /// told, and what's placed driven (Prepare); then every command still
    /// pending, waiting up to `wait_ms` for one when there's none and it
    /// sent nothing.
    fn exchange(&self, req: ExchangeRequest) -> BoxFut<'_, Result<ExchangeResponse>> {
        Box::pin(async move {
            let Principal::Worker { worker, .. } = req.header.principal else { bail!("the embedded link takes a worker, not a provider") };
            if worker != self.worker {
                bail!("{worker} isn't this link's worker");
            }
            let principal = cs::worker_principal(worker);
            let wait = Duration::from_millis(u64::from(req.wait_ms.min(wire::Tuning::default().max_wait_ms)));
            let deadline = tokio::time::Instant::now() + wait;
            let caps_json = req.capabilities.as_ref().map(serde_json::to_string).transpose()?;
            let report_json = req.config_report.as_ref().map(serde_json::to_string).transpose()?;
            let (acks, need, rpc) = {
                let mut core = self.shared.lock();
                let rpc = core.rpc.clone();
                let at = crate::time::now_ms();
                core.store.write(|tx| {
                    cs::ack_commands(tx.conn(), &principal, req.ack_commands)?;
                    tx.conn().execute(
                        "UPDATE exec_workers SET last_seen_at = ?2, commands_acked = MAX(commands_acked, ?3) WHERE worker_id = ?1",
                        params![worker.hex(), at, req.ack_commands as i64],
                    )?;
                    if caps_json.is_some() || report_json.is_some() {
                        tx.conn().execute(
                            "UPDATE exec_workers SET capabilities = COALESCE(?2, capabilities), config_report_json = COALESCE(?3, config_report_json), updated_at = ?4 WHERE worker_id = ?1",
                            params![worker.hex(), caps_json, report_json, at],
                        )?;
                    }
                    Ok(())
                })?;
                if let Some(caps) = &req.capabilities {
                    core.workers.set_runtimes(worker, caps.runtimes.clone());
                    core.runs.wake();
                }
                if let Some(rep) = &req.config_report {
                    core.workers.config_acked(worker, rep.applied_revision);
                }
                let out = if req.events.is_empty() {
                    (Vec::new(), Vec::new())
                } else {
                    let b = admit::batch(&mut core, &req.header.principal, &req.events)?;
                    crate::fault::point("admit.commit");
                    for t in &b.taken {
                        if let Stream::Attempt { attempt } = t.stream {
                            core.runs.changed(attempt.run);
                        }
                    }
                    if let Err(e) = dispatch::drive(&mut core) {
                        say!("runs: driving after the worker's events: {e:#}");
                    }
                    core.runs.wake();
                    (b.acks, b.need)
                };
                (out.0, out.1, rpc)
            };
            if !req.rpc_replies.is_empty() {
                rpc.deliver_replies(worker, req.rpc_replies);
            }
            loop {
                let notified = self.outbox.notified();
                let (commands, grant, config, links) = {
                    let core = self.shared.lock();
                    (cs::outbox_pending(core.store.conn(), &principal)?, grant_of(core.store.conn(), worker)?, cs::worker_config(core.store.conn(), worker)?, core.workers.clone())
                };
                // A changed grant or managed config answers a waiting exchange, and goes
                // on every reply until confirmed.
                let granted = grant.as_ref().is_some_and(|g| links.grant_unsent(worker, g.revision));
                let config_changed = links.config_unsent(worker, config.revision);
                let has_rpcs = rpc.has_pending(worker);
                let done = !commands.is_empty() || !req.events.is_empty() || granted || config_changed || has_rpcs || tokio::time::Instant::now() >= deadline;
                if done {
                    let grant = grant.filter(|g| links.grant_due(worker, g.revision));
                    if let Some(g) = &grant {
                        links.grant_went(worker, g.revision, false);
                        // Applied before the reply's commands.
                        if let Some(w) = &self.w {
                            w.set_grant(self.control, req.header.principal.enrollment(), g.clone());
                        }
                    }
                    let config = links.config_due(worker, config.revision).then_some(config);
                    if let Some(cfg) = &config {
                        links.config_went(worker, cfg.revision, false, true);
                        if let Some(w) = &self.w {
                            w.apply_remote_config(self.control, cfg.clone());
                        }
                    }
                    if commands.iter().any(|c| matches!(c.body, wire::Command::Activate(_))) {
                        crate::fault::point("activate.issued");
                    }
                    let rpcs = rpc.take_for(worker);
                    return Ok(ExchangeResponse { header: req.header.clone(), acks, commands, need, snapshot_wanted: false, grant, config, rpcs });
                }
                tokio::select! {
                    _ = notified => {}
                    _ = tokio::time::sleep_until(deadline) => {}
                }
            }
        })
    }
}

#[cfg(test)]
mod m3;
#[cfg(test)]
pub(crate) mod tests;
