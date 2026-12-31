//! A worker's link to a remote control plane (M2):
//! `ControlLink::Remote`, over HTTPS (or loopback HTTP for a stand-in).
//!
//! - **Enrollment.** `wh worker enroll` asks this hub's worker to
//!   enroll: it sends `Enroll` with the worker's key, checks `Enrolled`'s
//!   signature against the fingerprint in the code, and pins the control
//!   ID, its key, the worker ID it was given, its enrollment and the
//!   endpoint in `wj_meta` (`control.<id>.*`).
//! - **The link.** [`RemoteLink`] signs every request with the worker's
//!   key (`wh-worker-req/v1`), and checks every reply's signature against
//!   the pinned key before anything in it is acted on: `Welcome.signature`,
//!   and each exchange's `x-wh-control-sig`. [`run`] keeps one link per
//!   pin, with backoff; a Register refused 401 (revoked, or enrolled again
//!   elsewhere) stops that link.
//! - **Its attempts.** Admission is the worker's own for a remote control
//!   plane: `/exec` journals `exec: started` with `Started` in
//!   one transaction. A remote attempt's end is its worker's events:
//!   its agent's process gone, under complete coverage, is `Ended` with a
//!   receipt, or `Stopped {process_gone}` once it was canceled.
//! - **Backpressure.** A full outbox declines new offers
//!   (`disk_low`); control and terminal events keep flowing.

use anyhow::{Context, Result, anyhow, bail};
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::Worker;
use super::journal::Launch;
use super::link::{BoxFut, ControlLink};
use crate::control::enroll::{self, Enroll, EnrollKind, Enrolled};
use crate::execution::codes::{ApiError, Outcome, ReasonCode};
use crate::execution::ids::{AttemptRef, AuthorityGen, ControlId, EnrollmentGen, SessionId, WorkerId};
use crate::execution::journal::{ExecReport, ReservationState};
use crate::execution::receipt::{Receipt, ReceiptClass};
use crate::execution::wire::{self, EventBody, ExchangeRequest, ExchangeResponse, Lane, Register, Stream, Welcome};
use crate::record::keys::Key;

/// The `wj_meta` prefix a control plane's pins are under.
const META: &str = "control.";
/// Events the outbox holds for one control plane before new offers are
/// declined `disk_low`: what an hour offline at a busy pace writes.
pub const OUTBOX_LIMIT: u64 = 20_000;

// ---- pins ------------------------------------------------------------------------------

/// What the worker pinned for a control plane at enrollment.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Pin {
    pub control: ControlId,
    /// The worker ID that control plane gave it.
    pub worker: WorkerId,
    pub enrollment: EnrollmentGen,
    /// The control plane's key, `mldsa65:<hex>` (with `pubkey`) or legacy
    /// `ed25519:<hex>`: every reply is checked by it.
    pub key: String,
    /// Standard-base64 raw public key for compact ML-DSA-65 control keys (`None` for Ed25519).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pubkey: Option<String>,
    pub endpoint: String,
    pub label: String,
    pub authority: AuthorityGen,
    /// Why it stopped: revoked, or enrolled again elsewhere (a 401 to its Register).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped: Option<String>,
    /// The control plane's fleet node id (`studio`), as its `/api/fleet`
    /// said at enrollment, when it said one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
}

impl Pin {
    /// Verified public key for this pinned control plane (`mldsa65:` or `ed25519:`).
    pub fn public_key(&self) -> Result<crate::crypto::PublicKey> {
        crate::crypto::PublicKey::from_wire(&self.key, self.pubkey.as_deref())
    }

    /// Unified 128-bit fingerprint of this pinned control key.
    pub fn fingerprint(&self) -> Option<String> {
        self.public_key().ok().map(|pk| pk.fingerprint())
    }

    /// Verify a base64 signature over `lines` against this pinned control key.
    pub fn verify_lines(&self, lines: &str, sig: &str) -> bool {
        enroll::verify_wire(&self.key, self.pubkey.as_deref(), lines, sig)
    }

    /// Verify a dual-signed `ControlKeyRollover` proof transitioning from this
    /// pinned key (`self.key`) to `r.new_key`, returning the verified new
    /// [`crate::crypto::PublicKey`].
    pub fn verify_rollover(&self, r: &wire::ControlKeyRollover) -> Result<crate::crypto::PublicKey> {
        anyhow::ensure!(r.control == self.control, "rollover names control {}, not {}", r.control, self.control);
        anyhow::ensure!(r.old_key == self.key, "rollover old_key {} does not match pinned key {}", r.old_key, self.key);
        let old_pk = self.public_key().context("pinned control key isn't valid")?;
        if let Some(old_pub) = r.old_pubkey.as_deref() {
            let claimed = crate::crypto::PublicKey::from_wire(&r.old_key, Some(old_pub)).context("rollover old_pubkey doesn't match old_key")?;
            anyhow::ensure!(claimed == old_pk, "rollover old_pubkey doesn't match pinned public key");
        }
        let new_pk = crate::crypto::PublicKey::from_wire(&r.new_key, r.new_pubkey.as_deref()).context("rollover new control key isn't valid")?;
        let lines = r.signed_lines();
        anyhow::ensure!(enroll::verify_lines_with(&old_pk, &lines, &r.old_sig), "rollover old_sig does not verify under pinned control key");
        anyhow::ensure!(enroll::verify_lines_with(&new_pk, &lines, &r.new_sig), "rollover new_sig does not verify under new control key");
        Ok(new_pk)
    }

    /// The pin, written whole in one journal transaction: none of its
    /// keys is ever left half written.
    pub(super) fn put(&self, j: &mut super::journal::Journal) -> Result<()> {
        j.tx(|t| self.put_in(t))
    }

    /// Its `control.<id>.` keys, forgotten, then written again, in the
    /// caller's transaction.
    pub(super) fn put_in(&self, t: &super::journal::Tx<'_>) -> Result<()> {
        t.forget_meta(&self.prefix())?;
        #[cfg(test)]
        super::rotate::crash_point("pin.forgotten")?;
        self.write_in(t)
    }

    fn prefix(&self) -> String {
        format!("{META}{}.", self.control)
    }

    fn write_in(&self, t: &super::journal::Tx<'_>) -> Result<()> {
        let p = self.prefix();
        t.set_meta(&format!("{p}key"), &self.key)?;
        if let Some(pk) = &self.pubkey {
            t.set_meta(&format!("{p}pubkey"), pk)?;
        }
        t.set_meta(&format!("{p}worker_id"), &self.worker.hex())?;
        t.set_meta(&format!("{p}enrollment"), &self.enrollment.to_string())?;
        t.set_meta(&format!("{p}endpoint"), &self.endpoint)?;
        t.set_meta(&format!("{p}label"), &self.label)?;
        t.set_meta(&format!("{p}authority"), &self.authority.to_string())?;
        if let Some(s) = &self.stopped {
            t.set_meta(&format!("{p}stopped"), s)?;
        }
        if let Some(n) = &self.node {
            t.set_meta(&format!("{p}node"), n)?;
        }
        Ok(())
    }

    /// The control plane's name, as the laptop's clients label its runs
    /// its fleet node id when it said one at enrollment, else its
    /// endpoint's first host label (`studio` of
    /// `https://studio.<tailnet>.ts.net:7500`), or the host and port for
    /// an address.
    pub fn name(&self) -> String {
        if let Some(n) = self.node.as_deref().filter(|n| crate::identity::node_ok(n)) {
            return n.to_string();
        }
        let rest = self.endpoint.split_once("://").map_or(self.endpoint.as_str(), |(_, r)| r);
        let host = rest.split(['/', '?']).next().unwrap_or(rest);
        let bare = host.rsplit_once(':').filter(|(_, p)| p.chars().all(|c| c.is_ascii_digit())).map_or(host, |(h, _)| h);
        if bare.parse::<std::net::IpAddr>().is_ok() || bare.starts_with('[') || bare == "localhost" || bare.is_empty() {
            return host.to_string();
        }
        bare.split('.').next().unwrap_or(bare).to_string()
    }

    pub(super) fn all(j: &super::journal::Journal) -> Result<Vec<Pin>> {
        let mut by: BTreeMap<String, HashMap<String, String>> = BTreeMap::new();
        for (k, v) in j.metas(META)? {
            let Some((control, field)) = k[META.len()..].split_once('.') else { continue };
            by.entry(control.to_string()).or_default().insert(field.to_string(), v);
        }
        let mut out = Vec::new();
        for (control, f) in by {
            let (Ok(control), Some(Ok(worker)), Some(key), Some(endpoint)) =
                (ControlId::parse(&control), f.get("worker_id").map(|w| WorkerId::parse(w)), f.get("key"), f.get("endpoint"))
            else {
                continue;
            };
            out.push(Pin {
                control,
                worker,
                enrollment: f.get("enrollment").and_then(|e| e.parse().ok()).unwrap_or(1),
                key: key.clone(),
                pubkey: f.get("pubkey").cloned(),
                endpoint: endpoint.clone(),
                label: f.get("label").cloned().unwrap_or_default(),
                authority: f.get("authority").and_then(|e| e.parse().ok()).unwrap_or(1),
                stopped: f.get("stopped").cloned(),
                node: f.get("node").cloned(),
            });
        }
        Ok(out)
    }
}

/// Whether `control` is pinned in this journal.
pub(super) fn pinned(j: &super::journal::Journal, control: ControlId) -> bool {
    j.meta(&format!("{META}{control}.endpoint")).ok().flatten().is_some()
}

/// The `wj_meta` key naming the control plane this worker is embedded in.
const OWN: &str = "own_control";

/// Whether `control` is remote as this journal knows: not its own control
/// plane, once it knows that one; else pinned.
pub(super) fn remote_in(j: &super::journal::Journal, control: ControlId) -> bool {
    match j.meta(OWN).ok().flatten() {
        Some(own) => own != control.hex(),
        None => pinned(j, control),
    }
}

/// What the worker keeps in memory of its remote links.
#[derive(Default)]
pub struct Remotes {
    links: Mutex<HashMap<ControlId, LinkState>>,
    /// Each control plane's grant to this worker, as its last Welcome or
    /// reply carried it: what an Offer is judged by.
    grants: Mutex<HashMap<ControlId, (EnrollmentGen, crate::execution::worker::Grant)>>,
    /// One rotation finisher at a time: the run loop's and the owner's
    /// route take turns.
    pub(super) rotating: tokio::sync::Mutex<()>,
    /// Why the rotation's finisher stopped, for `wh worker status`.
    pub(super) rotation_note: Mutex<Option<String>>,
    /// Signed refusals other than 403 and 429 in a row.
    pub(super) rejected: std::sync::atomic::AtomicU32,
    /// The hub's own control plane taking a new key before the signer swaps
    /// to it (`run_installed` sets it).
    pub(super) rekey_hook: Mutex<Option<super::rotate::Rekeyed>>,
    /// Whether each control plane is remote, as the journal says.
    known: Mutex<HashMap<ControlId, bool>>,
    /// Pins changed (an enrollment, a leave): `run` looks again.
    pub changed: tokio::sync::Notify,
}

/// One link as `wh worker status` shows it.
#[derive(Clone, Debug, Default, Serialize)]
pub struct LinkState {
    /// `connecting`, `linked`, `waiting` (told to wait), `stopped`, or `failed`.
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionId>,
    pub connection: u64,
    /// Drained by that control plane: its offers are declined.
    pub draining: bool,
    /// Revoked by it: nothing more is taken from it.
    pub revoked: bool,
    /// The last Welcome's verdicts, one per attempt it held then.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub resume: Vec<wire::ResumeVerdict>,
    /// Streams with an event too large to ever send: refused here.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub refused_streams: Vec<String>,
    /// The enrollment this link registered at: a Revoke it carries stops
    /// that pin only.
    #[serde(skip)]
    enrollment: Option<EnrollmentGen>,
    #[serde(skip)]
    last: Option<Instant>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Worker {
    /// Every control plane this worker enrolled with.
    pub fn pins(&self) -> Result<Vec<Pin>> {
        self.journal(|j| Pin::all(j))
    }

    /// Pre-seed a control-plane pin for Kubernetes / Yard sandbox mode
    /// (sandboxes never call `/worker/v1/enroll`; their control plane pin comes
    /// from the connector's bootstrap file).
    pub fn seed_sandbox_pin(&self, pin: &Pin) -> Result<()> {
        self.journal(|j| pin.put(j))?;
        lock(&self.remote.known).insert(pin.control, true);
        self.remote.changed.notify_waiters();
        Ok(())
    }

    /// Whether `control` is a remote control plane of this worker's: any but
    /// the one it's embedded in, whether it's pinned now or
    /// was left. A worker that hasn't met its own control plane yet (none
    /// installed it) knows a remote one by its pin.
    pub fn is_remote(&self, control: ControlId) -> bool {
        if let Some(r) = lock(&self.remote.known).get(&control) {
            return *r;
        }
        let r = self.journal(|j| Ok(remote_in(j, control))).unwrap_or(false);
        lock(&self.remote.known).insert(control, r);
        r
    }

    /// The control plane this worker is embedded in (`control::embedded::
    /// install`): every other is remote. Kept in the journal, so a boot
    /// knows it before the install (the partition's rebuild).
    pub fn set_own_control(&self, control: ControlId) -> Result<()> {
        self.journal(|j| if j.meta(OWN)?.as_deref() == Some(control.hex().as_str()) { Ok(()) } else { j.set_meta(OWN, &control.hex()) })?;
        lock(&self.remote.known).clear();
        Ok(())
    }

    /// `control`'s grant to this worker, as it last said.
    pub fn grant(&self, control: ControlId) -> Option<crate::execution::worker::Grant> {
        lock(&self.remote.grants).get(&control).map(|(_, g)| g.clone())
    }

    /// Keep `control`'s grant to this worker at `enrollment`: a Welcome's,
    /// or a reply's before any of its commands is applied. Kept by
    /// enrollment: a new enrollment
    /// starts afresh, whatever revision it starts at (an enrollment again
    /// restarts at 1); within one, an older revision is never taken back;
    /// an older enrollment's is never taken at all.
    pub fn set_grant(&self, control: ControlId, enrollment: EnrollmentGen, grant: crate::execution::worker::Grant) {
        let mut g = lock(&self.remote.grants);
        let take = match g.get(&control) {
            None => true,
            Some((had, _)) if enrollment > *had => true,
            Some((had, kept)) => enrollment == *had && kept.revision <= grant.revision,
        };
        if take {
            g.insert(control, (enrollment, grant));
        }
    }

    /// Why `control`'s grant refuses an Offer, if it does:
    /// its role isn't granted (`grant_role`), or its repo matches none of
    /// the grant's patterns, or a folder for a worker without the owner's
    /// trust (`grant_project`), as placement's grant checks judge them. A grant
    /// decline is never permanent: the next pass settles the race. An
    /// Offer doesn't say its pool, so `not_in_pool` stays the scheduler's.
    pub fn grant_refuses(&self, control: ControlId, o: &wire::Offer) -> Option<ReasonCode> {
        let g = self.grant(control)?;
        if !g.roles.contains(&o.role.kind) {
            return Some(ReasonCode::GrantRole);
        }
        let allowed = match &o.workspace {
            crate::execution::spec::WorkspaceSpec::Git { repo, .. } => crate::control::pools::repo_allowed(&g.projects, repo),
            crate::execution::spec::WorkspaceSpec::Folder { .. } => g.trust == crate::execution::worker::TrustClass::Owner,
        };
        (!allowed).then_some(ReasonCode::GrantProject)
    }

    /// One link's state, as `wh worker status` shows it.
    pub fn link(&self, control: ControlId) -> LinkState {
        lock(&self.remote.links).get(&control).cloned().unwrap_or_default()
    }

    /// `control`'s pin changed (a rotation): its link starts again
    /// on the new one.
    pub(super) fn links_changed(&self, control: ControlId) {
        lock(&self.remote.known).insert(control, true);
        lock(&self.remote.links).remove(&control);
        self.remote.changed.notify_waiters();
    }

    /// Note a stream refused here as too large to send.
    pub(super) fn refused_stream(&self, control: ControlId, stream: &str) {
        self.link_state(control, |l| {
            if !l.refused_streams.iter().any(|s| s == stream) {
                l.refused_streams.push(stream.to_string());
            }
        });
    }

    fn link_state(&self, control: ControlId, f: impl FnOnce(&mut LinkState)) {
        f(lock(&self.remote.links).entry(control).or_default());
    }

    #[cfg(test)]
    pub(super) fn set_link_for_tests(&self, control: ControlId, session: Option<SessionId>) {
        self.link_state(control, |l| l.session = session);
    }

    /// Whether offers from `control` are declined now: it drained or
    /// revoked this worker.
    pub fn remote_stopped(&self, control: ControlId) -> bool {
        lock(&self.remote.links).get(&control).is_some_and(|l| l.revoked) || self.remote_draining(control)
    }

    /// Whether `control` drained this worker: kept in the journal, so it
    /// holds across a restart.
    fn remote_draining(&self, control: ControlId) -> bool {
        self.journal(|j| j.meta(&format!("{META}{control}.draining"))).ok().flatten().as_deref() == Some("1")
    }

    /// Whether this worker is draining for `control`, as its inventory says.
    pub fn draining_for(&self, control: ControlId) -> bool {
        if self.is_remote(control) { self.remote_draining(control) } else { self.mem(|m| m.draining) }
    }

    /// Drain and Undrain from a remote control plane: its offers only.
    pub fn remote_drain(&self, control: ControlId, drain: bool) {
        self.link_state(control, |l| l.draining = drain);
        let k = format!("{META}{control}.draining");
        let _ = self.journal(|j| if drain { j.set_meta(&k, "1") } else { j.forget_meta(&k).map(|_| ()) });
    }

    /// Revoke from a remote control plane: nothing more is taken from
    /// it, and its link stops after this exchange (the next one is 401).
    /// The journal is kept for an owner to inspect.
    pub fn remote_revoke(&self, control: ControlId, reason: &str) {
        self.terminal_streams.close_for_control(control);
        let why = format!("revoked: {reason}");
        let mut at = None;
        self.link_state(control, |l| {
            l.revoked = true;
            l.state = "stopped".into();
            l.error = Some(why.clone());
            at = l.enrollment;
        });
        // The pin it came over, and only while it's still that one.
        self.stop_pin_if(control, |p| Some(p.enrollment) == at, &why);
    }

    /// The outbox for `control` is full, so new reservations are
    /// declined `disk_low`. A journal that can't be read counts as full.
    pub fn outbox_full(&self, control: ControlId) -> bool {
        let limit = self.remote_limit();
        self.read(|t| t.unacked_count(control)).map(|n| n >= limit).unwrap_or(true)
    }

    fn remote_limit(&self) -> u64 {
        #[cfg(test)]
        if let Some(n) = OUTBOX_LIMIT_TEST.with(|l| *l.borrow()) {
            return n;
        }
        OUTBOX_LIMIT
    }
}

#[cfg(test)]
thread_local! {
    /// A test's outbox limit (T08's full outbox).
    pub static OUTBOX_LIMIT_TEST: std::cell::RefCell<Option<u64>> = const { std::cell::RefCell::new(None) };
}

// ---- enrollment -------------------------------------------------------------------------

/// Why a request to the control plane was refused: its status, its
/// error, and for a final refusal, why (`revoked`, `not_enrolled`).
/// `verified` says its `x-wh-control-sig` checked against the pin, bound
/// to the request it answers: only then is anything in it acted
/// on. An unsigned refusal could come from anything on the path, so it
/// only ever means "try again later".
#[derive(Debug)]
pub struct Refused {
    pub status: u16,
    pub error: Option<ApiError>,
    pub refusal: Option<String>,
    pub verified: bool,
    /// It carried an `x-wh-control-sig`, whether or not it checked.
    pub signed: bool,
}

/// The longest a refusal's `retry_after_ms` makes a worker wait.
pub const RETRY_AFTER_MAX: Duration = Duration::from_secs(60);

impl Refused {
    /// A refusal as its body says, not yet checked.
    pub(super) fn unsigned(status: u16, body: &[u8]) -> Refused {
        Refused::of(status, body)
    }

    fn of(status: u16, body: &[u8]) -> Refused {
        let v: Option<Value> = serde_json::from_slice(body).ok();
        let error = v.as_ref().and_then(|v| serde_json::from_value(v["error"].clone()).ok());
        let refusal = v.as_ref().and_then(|v| v["refusal"].as_str().map(str::to_string));
        Refused { status, error, refusal, verified: false, signed: false }
    }

    /// The control plane says this worker is done there: revoked, or not
    /// enrolled (any more). Only this, signed, stops a link for good.
    pub fn is_final(&self) -> bool {
        self.verified && self.status == 401 && matches!(self.refusal.as_deref(), Some("revoked" | "not_enrolled"))
    }

    /// How long the control plane asked the worker to wait, when it signed
    /// that, at most `RETRY_AFTER_MAX`.
    pub fn retry_after(&self) -> Option<Duration> {
        let ms = self.error.as_ref().and_then(|e| e.retry_after_ms).filter(|_| self.verified)?;
        Some(Duration::from_millis(ms).min(RETRY_AFTER_MAX))
    }

    /// A signed 413: the body was too large for the control plane.
    pub fn too_large(&self) -> bool {
        self.verified && self.status == 413
    }
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let unsigned = if self.verified { "" } else { ", unsigned: taken as passing" };
        match &self.error {
            Some(e) => write!(f, "{} ({}{unsigned})", e.message, self.status),
            None => write!(f, "HTTP {}{unsigned}", self.status),
        }
    }
}

impl std::error::Error for Refused {}

fn client() -> Result<reqwest::Client> {
    Ok(crate::crypto::http_client_builder().timeout(Duration::from_secs(30)).connect_timeout(Duration::from_secs(10)).build()?)
}

/// What a worker knows of its own hub's control plane, so it never enrolls
/// with it: its ID, and its key's fingerprint.
#[derive(Clone, Debug, Default)]
pub struct Own {
    pub control: Option<ControlId>,
    pub fingerprint: Option<String>,
    /// This hub's docket prefix (`D`): a control plane with the same one
    /// would make the same `D-12` mean two dockets.
    pub prefix: Option<String>,
}

/// Who a control plane says it is (`GET /api/fleet`, as the owner): its
/// node id and docket prefix. None when it can't be read; enrolling goes
/// on then, and the enrollment itself says what's wrong.
async fn fleet_of(endpoint: &str) -> Option<(Option<String>, String)> {
    let res = client().ok()?.get(format!("{endpoint}/api/fleet")).header("x-wheelhouse", "1").timeout(Duration::from_secs(10)).send().await.ok()?;
    if !res.status().is_success() {
        return None;
    }
    let v: Value = res.json().await.ok()?;
    let prefix = v["prefix"].as_str()?.to_string();
    Some((v["node"].as_str().map(str::to_string), prefix))
}

/// The worker's own name, unless one is given: this Mac's short host name.
pub fn default_label() -> String {
    let h = std::process::Command::new("scutil").args(["--get", "LocalHostName"]).output().ok().filter(|o| o.status.success());
    let name = h.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_lowercase()).filter(|s| enroll::label_ok(s));
    name.unwrap_or_else(|| "worker".into())
}

impl Worker {
    /// `wh worker enroll`: enroll with the control plane at `server`, check
    /// its reply against the code's fingerprint, then pin it. A link starts
    /// for it at once.
    pub async fn enroll(&self, server: &str, code: &str, name: Option<&str>, own: Option<&Own>) -> Result<Pin> {
        let (_, fp) = enroll::check_code(code)?;
        // A rotation finishing names this worker's next key: an enrollment
        // now would pin the key that's about to go.
        if let Some(p) = self.rotation_pending() {
            bail!("a key rotation with {} is finishing: enroll once it's done (wh worker status shows it). Nothing was sent, and the code is still good", p.endpoint);
        }
        // A code for this hub's own control plane is refused here,
        // before it's sent, so it isn't spent.
        if own.and_then(|o| o.fingerprint.as_deref()) == Some(fp.as_str()) {
            bail!("that code is this hub's own control plane's: a worker doesn't enroll with its own hub. Nothing was sent, and the code is still good");
        }
        let code = code.trim();
        let endpoint = server.trim().trim_end_matches('/').to_string();
        anyhow::ensure!(endpoint.starts_with("https://") || endpoint.starts_with("http://"), "the server is a URL: https://studio.<tailnet>.ts.net:7500");
        // A control plane whose dockets have this hub's
        // prefix would make one name mean two dockets, and a start could go
        // to the wrong one. Refused before the code is sent, so it isn't spent.
        let theirs = fleet_of(&endpoint).await;
        if let (Some((node, p)), Some(mine)) = (&theirs, own.and_then(|o| o.prefix.as_deref()))
            && p == mine
        {
            let who = node.as_deref().unwrap_or(&endpoint);
            bail!(
                "{who} names its dockets {p}-, as this hub does: one name would mean two dockets. Give one hub another prefix first (on the Studio, as a new fleet node: fleet.prefix S). Nothing was sent, and the code is still good"
            );
        }
        if self.settings.probe {
            let _ = self.path_env().await;
        }
        let signer_key = self.signer.key();
        let key = signer_key.keyid();
        let label = name.map(str::to_string).unwrap_or_else(default_label);
        let req = Enroll {
            v: 1,
            code: code.to_string(),
            kind: EnrollKind::Host,
            key: key.clone(),
            pubkey: signer_key.pubkey_base64(),
            label: label.clone(),
            capabilities: Some(self.capabilities()),
            prior: None,
        };
        let res = client()?.post(format!("{endpoint}/worker/v1/enroll")).json(&req).send().await.with_context(|| format!("reaching {endpoint}"))?;
        let status = res.status();
        let body = res.bytes().await?;
        if status == reqwest::StatusCode::FORBIDDEN {
            bail!("the control plane refused the code: it was used, it expired, or it isn't one. Ask for a new one there (wh workers invite {label}).");
        }
        if !status.is_success() {
            return Err(Refused::of(status.as_u16(), &body).into());
        }
        let e: Enrolled = serde_json::from_slice(&body).context("the control plane's reply isn't Enrolled")?;
        // Pinned only once its key is the one the code names, and it signed
        // this reply to this request: the code's hash is in its lines.
        let ctrl_pk = crate::crypto::PublicKey::from_wire(&e.control_key, e.control_pubkey.as_deref()).context("the control plane's key doesn't read: nothing was pinned")?;
        anyhow::ensure!(ctrl_pk.fingerprint() == fp, "the control plane's key isn't the one the code names: nothing was pinned");
        anyhow::ensure!(
            enroll::verify_lines_with(&ctrl_pk, &e.signed_lines(&key, code), &e.signature),
            "the control plane's reply isn't signed by its key for this code: nothing was pinned"
        );
        // Never this hub's own control plane, and never a control ID
        // pinned to another key (until `wh worker leave` for it). The same
        // key enrolling again is a rotation: that control plane's
        // commands and principal stream start again, the old enrollment's
        // kept apart in the journal.
        anyhow::ensure!(Some(e.control) != own.and_then(|o| o.control), "that's this hub's own control plane: nothing was pinned");
        let had = self.pins()?.into_iter().find(|p| p.control == e.control);
        if let Some(old) = &had {
            // The code was spent and made a worker row there: say how to undo it.
            anyhow::ensure!(
                old.key == e.control_key,
                "this worker is pinned to control plane {} with another key: nothing was pinned. The code made worker {} ({}) there: revoke it there (wh workers revoke {} --reason TEXT). To trust the new control plane, leave the old first (wh worker leave --control {})",
                e.control,
                label,
                e.worker.short(),
                label,
                e.control
            );
            // Never an older enrollment than the one pinned.
            anyhow::ensure!(
                e.enrollment > old.enrollment,
                "the reply names enrollment {} with {}, and this worker is pinned at {}: an older enrollment's reply, refused. Nothing was pinned",
                e.enrollment,
                e.control,
                old.enrollment
            );
        }
        let retired = had.as_ref().map_or(e.enrollment.saturating_sub(1), |p| p.enrollment);
        let node = theirs.and_then(|(n, _)| n);
        let control_pubkey = (ctrl_pk.alg == crate::crypto::Algorithm::MlDsa65).then(|| ctrl_pk.encode_base64());
        let pin = Pin {
            control: e.control,
            worker: e.worker,
            enrollment: e.enrollment,
            key: e.control_key,
            pubkey: control_pubkey,
            endpoint,
            label,
            authority: e.authority,
            stopped: None,
            node,
        };
        self.journal(|j| {
            j.tx(|t| {
                t.retire(pin.control, retired)?;
                pin.put_in(t)
            })
        })?;
        lock(&self.remote.known).insert(pin.control, true);
        lock(&self.remote.links).remove(&pin.control);
        self.remote.changed.notify_waiters();
        say!("worker: enrolled with {} as {} ({})", pin.endpoint, pin.label, pin.worker.short());
        Ok(pin)
    }

    /// `wh worker leave`: forget a control plane. Refused while it has
    /// attempts here that haven't ended: finish or cancel them first.
    pub fn leave(&self, control: Option<ControlId>) -> Result<Pin> {
        self.leave_with(control, false).map(|(p, _)| p.expect("a pin, when no new key is asked for"))
    }

    /// `wh worker leave [--new-key]`: leave a control plane, and with
    /// `new_key` make this worker a new key, so it enrolls as a machine of
    /// its own (a clone's remedy). A new key is refused while
    /// any other control plane is still pinned (its enrollment names the
    /// old key), and while this hub's own runs are live here (their
    /// receipts are signed with it). With nothing pinned, it only makes
    /// the new key. Returns the pin left, and the new key's ID.
    pub fn leave_with(&self, control: Option<ControlId>, new_key: bool) -> Result<(Option<Pin>, Option<String>)> {
        let pins = self.pins()?;
        let pin = match control {
            Some(c) => Some(pins.iter().find(|p| p.control == c).cloned().ok_or_else(|| anyhow!("this worker isn't enrolled with {c}"))?),
            None => match pins.len() {
                0 if new_key => None,
                0 => bail!("this worker isn't enrolled with any control plane"),
                1 => pins.first().cloned(),
                _ => bail!("this worker is enrolled with {} control planes: name one (--control)", pins.len()),
            },
        };
        if new_key {
            let others: Vec<String> = pins.iter().filter(|p| Some(p.control) != pin.as_ref().map(|q| q.control)).map(|p| format!("{} ({})", p.endpoint, p.control)).collect();
            if !others.is_empty() {
                bail!("this worker is still enrolled with {}: a new key would end that enrollment unsaid. Leave it first (wh worker leave --control ID)", others.join(", "));
            }
            let left = pin.as_ref().map(|p| p.control);
            let live = self.read(|t| Ok(super::open_launches(t)?.into_iter().filter(|l| Some(l.control) != left).count()))?;
            if live > 0 {
                bail!("{live} run(s) of this hub's are live here, and their receipts are signed with this key: finish or cancel them first");
            }
        }
        let Some(pin) = pin else {
            return Ok((None, Some(self.new_key()?)));
        };
        self.leave_pin(&pin)?;
        let key = if new_key { Some(self.new_key()?) } else { None };
        Ok((Some(pin), key))
    }

    /// Atomically verify a dual-signed `exec-control` key rollover proof and
    /// update `control.<id>.key` / `control.<id>.pubkey` in `wj_meta` in a
    /// single journal transaction (idempotent if already on `r.new_key`).
    pub fn apply_control_key_rollover(&self, r: &wire::ControlKeyRollover) -> Result<Pin> {
        self.journal(|j| {
            let now = Pin::all(j)?.into_iter().find(|p| p.control == r.control).ok_or_else(|| anyhow!("{} isn't pinned here", r.control))?;
            if now.key == r.new_key {
                // Already rolled over to this key: verify pubkey consistency and stay idempotent.
                let want = crate::crypto::PublicKey::from_wire(&r.new_key, r.new_pubkey.as_deref())?;
                anyhow::ensure!(now.public_key()? == want, "pinned key {} does not match rollover public key", now.key);
                return Ok(now);
            }
            let new_pk = now.verify_rollover(r)?;
            let new_pubkey = (new_pk.alg == crate::crypto::Algorithm::MlDsa65).then(|| new_pk.encode_base64());
            let updated = Pin { key: new_pk.keyid(), pubkey: new_pubkey, ..now.clone() };
            j.tx(|t| {
                let flag = format!("{META}{}.draining", now.control);
                let draining = t.meta(&flag)?;
                updated.put_in(t)?;
                if let Some(v) = draining {
                    t.set_meta(&flag, &v)?;
                }
                Ok(())
            })?;
            say!(
                "worker: updated pinned control key for {} ({}) from {} to {}",
                updated.endpoint,
                updated.control.short(),
                crate::crypto::short_keyid(&now.key),
                crate::crypto::short_keyid(&updated.key)
            );
            Ok(updated)
        })
    }

    /// A new key for this worker, in `worker.seed`, signing from now on.
    /// The hub's own control plane takes it before the signer swaps to it.
    fn new_key(&self) -> Result<String> {
        let key = self.journal(|j| j.new_key())?;
        let id = key.keyid();
        let hook = lock(&self.remote.rekey_hook).clone();
        if let Some(h) = hook {
            h(self, &key);
        }
        self.signer.replace(key);
        say!("worker: made a new key ({id}): enroll it as a machine of its own");
        Ok(id)
    }

    fn leave_pin(&self, pin: &Pin) -> Result<()> {
        let live: Vec<AttemptRef> = self.read(|t| Ok(super::open_launches(t)?.into_iter().filter(|l| l.control == pin.control).map(|l| l.attempt).collect()))?;
        // Never while its attempts are live here, even when it revoked this
        // worker: their panes stay the worker's until their
        // agents end, so this hub never takes a running agent as its own,
        // and their end is said (spooled, for an enrollment again) rather
        // than assumed.
        if !live.is_empty() {
            let list = live.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", ");
            match &pin.stopped {
                None => bail!("{} attempt(s) from {} haven't ended here ({list}): finish or cancel them first", live.len(), pin.endpoint),
                Some(why) => bail!(
                    "{} attempt(s) from {} are still running here ({list}), and it stopped this worker ({why}), so it can't cancel them: quit their agents or close their panes (wh run ls lists them), then leave",
                    live.len(),
                    pin.endpoint
                ),
            }
        }
        let control_hex = pin.control.hex();
        self.journal(|j| {
            j.tx(|t| {
                t.forget_meta(&format!("{META}{}.", pin.control))?;
                t.forget_meta(&format!("{}{control_hex}", super::config::META_CONFIG_PREFIX))?;
                t.forget_meta(&format!("{}{control_hex}.", super::META_ADOPTED_PREFIX))?;
                Ok(())
            })
        })?;
        self.clear_control_state(pin.control);
        // Still another control plane's, pinned or not.
        lock(&self.remote.known).remove(&pin.control);
        lock(&self.remote.links).remove(&pin.control);
        self.remote.changed.notify_waiters();
        say!("worker: left {}", pin.endpoint);
        Ok(())
    }

    /// `wh worker status`: each pin and its link, with the outbox's fill.
    pub fn status(&self) -> Result<Value> {
        let pins = self.pins()?;
        let links = lock(&self.remote.links).clone();
        let mut out = Vec::new();
        for p in pins {
            let l = links.get(&p.control).cloned().unwrap_or_default();
            let (unacked, acked) = self.journal(|j| Ok((j.read(|t| t.unacked_count(p.control))?, j.commands_acked(p.control)?)))?;
            let mut v = serde_json::to_value(&p)?;
            let mut l = l;
            l.draining = self.remote_draining(p.control);
            v["link"] = serde_json::to_value(&l)?;
            v["link"]["last_exchange_ms"] = l.last.map(|t| json!(t.elapsed().as_millis() as u64)).unwrap_or(Value::Null);
            v["outbox"] = json!({ "unacked": unacked, "limit": self.remote_limit(), "full": unacked >= self.remote_limit() });
            v["commands_acked"] = json!(acked);
            out.push(v);
        }
        let live = self.read(|t| Ok(super::open_launches(t)?.len()))?;
        // A rotation under way, and why its finisher stopped.
        let rotation = json!({
            "pending": self.rotation_pending().map(|p| p.endpoint),
            "stopped": lock(&self.remote.rotation_note).clone(),
        });
        let worker_key = self.signer.key();
        Ok(json!({
            "worker": self.worker,
            "key": worker_key.keyid(),
            "key_algorithm": worker_key.algorithm().as_str(),
            "boot": self.boot,
            "live": live,
            "controls": out,
            "rotation": rotation,
        }))
    }
}

// ---- the link ---------------------------------------------------------------------------

/// `ControlLink::Remote`: HTTPS request and response, a bounded
/// long poll, every request signed and every reply checked.
pub struct RemoteLink {
    w: Worker,
    pin: Arc<Mutex<Pin>>,
    client: reqwest::Client,
    session: Mutex<Option<SessionId>>,
}

impl RemoteLink {
    pub fn new(w: &Worker, pin: Pin) -> Result<RemoteLink> {
        Self::new_shared(w, Arc::new(Mutex::new(pin)))
    }

    fn new_shared(w: &Worker, pin: Arc<Mutex<Pin>>) -> Result<RemoteLink> {
        Ok(RemoteLink { w: w.clone(), pin, client: client()?, session: Mutex::new(None) })
    }

    fn pin(&self) -> Pin {
        lock(&self.pin).clone()
    }

    /// POST a signed (or sandbox `Bearer whsbx1.`) body; the status, headers
    /// and body of a 2xx, or `Refused`, checked against the pin when it's signed.
    async fn post(&self, path: &str, body: Vec<u8>) -> Result<(reqwest::header::HeaderMap, axum::body::Bytes)> {
        let pin = self.pin();
        let http = if self.w.sandbox_relay().is_some() || crate::crypto::control_relay().is_some() {
            self.w.http_client_for(&pin.endpoint, Duration::from_secs(30)).await?
        } else {
            self.client.clone()
        };
        for attempt in 0..2u8 {
            let signed = self.w.auth_headers(&pin, "POST", path, &body).await?;
            let request_sig = signed.iter().find(|(k, _)| *k == "x-wh-sig").map(|(_, v)| v.clone()).unwrap_or_default();
            let mut rb = http.post(format!("{}{path}", pin.endpoint)).header("content-type", "application/json").body(body.clone());
            for (k, v) in signed {
                rb = rb.header(k, v);
            }
            let res = rb.send().await.with_context(|| format!("reaching {}", pin.endpoint))?;
            let status = res.status();
            let headers = res.headers().clone();
            let bytes = res.bytes().await?;
            if status == reqwest::StatusCode::UNAUTHORIZED && self.w.is_sandbox() && attempt == 0 {
                self.w.invalidate_sandbox_cred().await;
                continue;
            }
            if !status.is_success() {
                let mut r = Refused::of(status.as_u16(), &bytes);
                r.signed = headers.contains_key("x-wh-control-sig");
                r.verified = headers.get("x-wh-control-sig").and_then(|v| v.to_str().ok()).is_some_and(|sig| self.refusal_signed(&pin, status.as_u16(), &bytes, &request_sig, sig));
                return Err(r.into());
            }
            return Ok((headers, bytes));
        }
        unreachable!()
    }

    /// Whether `sig` is the pinned key's over this refusal of this request:
    /// at this worker's enrollment, or at 0 when the control plane holds
    /// none for it.
    fn refusal_signed(&self, pin: &Pin, status: u16, body: &[u8], request_sig: &str, sig: &str) -> bool {
        [pin.enrollment, 0].iter().any(|&n| {
            let lines = wire::refusal_lines(pin.control, &pin.worker.hex(), n, status, body, request_sig.as_bytes());
            pin.verify_lines(&lines, sig)
        })
    }
}

impl ControlLink for RemoteLink {
    fn control(&self) -> ControlId {
        self.pin().control
    }

    fn enrollment(&self) -> EnrollmentGen {
        self.pin().enrollment
    }

    fn worker(&self) -> Option<WorkerId> {
        Some(self.pin().worker)
    }

    fn remote(&self) -> bool {
        true
    }

    /// The Welcome, once its signature checks against the pinned key (or a
    /// verified dual-signed `control_key_rollover`), for this control plane,
    /// at its authority or a newer one.
    fn register(&self, r: Register) -> BoxFut<'_, Result<Welcome>> {
        Box::pin(async move {
            let mut pin = self.pin();
            self.w.link_state(pin.control, |l| l.state = "connecting".into());
            let (headers, body) = self.post("/worker/v1/register", serde_json::to_vec(&r)?).await?;
            let w: Welcome = serde_json::from_slice(&body).context("the control plane's reply isn't a Welcome")?;
            // The whole reply is signed, before any verdict, ack,
            // grant, tuning or feature in it is acted on.
            let reply_sig = headers.get("x-wh-control-sig").and_then(|v| v.to_str().ok()).ok_or_else(|| anyhow!("a Welcome with no x-wh-control-sig: refused"))?;
            let sig = w.signature.as_deref().ok_or_else(|| anyhow!("the Welcome isn't signed: refused"))?;
            let reply_lines = wire::register_reply_lines(pin.control, w.header.session, &body);
            let welcome_lines = w.signed_lines();
            let direct_ok = pin.verify_lines(&reply_lines, reply_sig) && pin.verify_lines(&welcome_lines, sig);
            if !direct_ok {
                // If the control plane rotated its `exec-control` key while we
                // were away, accept ONLY if `Welcome.control_key_rollover` carries
                // a valid dual-signed proof from our pinned key AND both reply
                // signatures verify under the new control key.
                let rolled = if let Some(ref rollover) = w.control_key_rollover
                    && rollover.old_key == pin.key
                {
                    let new_pk = pin.verify_rollover(rollover).context("a Welcome with an invalid control-key rollover proof: refused")?;
                    anyhow::ensure!(enroll::verify_lines_with(&new_pk, &reply_lines, reply_sig), "a Welcome whose body the rolled-over control key didn't sign: refused");
                    anyhow::ensure!(enroll::verify_lines_with(&new_pk, &welcome_lines, sig), "the Welcome isn't signed by the rolled-over control key: refused");
                    let updated = self.w.apply_control_key_rollover(rollover)?;
                    *lock(&self.pin) = updated.clone();
                    pin = updated;
                    true
                } else {
                    false
                };
                if !rolled {
                    anyhow::ensure!(pin.verify_lines(&reply_lines, reply_sig), "a Welcome whose body the pinned control key didn't sign: refused");
                    anyhow::ensure!(pin.verify_lines(&welcome_lines, sig), "the Welcome isn't signed by the pinned control key: refused");
                }
            }
            anyhow::ensure!(w.header.control == pin.control, "a Welcome from another control plane ({}): refused", w.header.control);
            anyhow::ensure!(w.header.authority >= pin.authority, "a Welcome from an older authority ({} < {}): refused", w.header.authority, pin.authority);
            if self.w.is_sandbox() && pin.enrollment == 0 {
                match w.header.principal {
                    wire::Principal::Worker { worker, enrollment } if worker == pin.worker && enrollment > 0 && w.header.boot == r.boot => {
                        pin.enrollment = enrollment;
                        self.w.journal(|j| pin.put(j))?;
                        *lock(&self.pin) = pin.clone();
                    }
                    _ => bail!("a Welcome for another sandbox worker or boot: refused"),
                }
            } else {
                anyhow::ensure!(w.header.principal == r.principal && w.header.boot == r.boot, "a Welcome for another worker or boot: refused");
            }
            *lock(&self.session) = Some(w.header.session);
            if let Some(g) = &w.grant {
                self.w.set_grant(pin.control, pin.enrollment, g.clone());
            }
            self.w.link_state(pin.control, |l| {
                l.state = "linked".into();
                l.error = None;
                l.enrollment = Some(pin.enrollment);
                l.session = Some(w.header.session);
                l.connection = w.header.connection;
                l.last = Some(Instant::now());
                l.resume = w.resume.clone();
            });
            Ok(w)
        })
    }

    /// The reply, once its `x-wh-control-sig` checks against the pinned key
    /// (or a verified dual-signed `Command::RotateControlKey` inside it) over
    /// this session and its exact bytes.
    fn exchange(&self, r: ExchangeRequest) -> BoxFut<'_, Result<ExchangeResponse>> {
        Box::pin(async move {
            let mut pin = self.pin();
            let session = r.header.session;
            let (headers, body) = self.post("/worker/v1/exchange", serde_json::to_vec(&r)?).await?;
            let sig = headers.get("x-wh-control-sig").and_then(|v| v.to_str().ok()).ok_or_else(|| anyhow!("an exchange reply with no x-wh-control-sig: refused"))?;
            let reply_lines = wire::exchange_reply_lines(pin.control, session, &body);
            let reply: ExchangeResponse = if pin.verify_lines(&reply_lines, sig) {
                serde_json::from_slice(&body).context("the control plane's reply isn't an exchange")?
            } else {
                // Check whether the reply carries a dual-signed `Command::RotateControlKey`
                // from our currently pinned control key, and whether the new key signed
                // this reply's exact bytes before trusting anything else in it.
                let candidate: ExchangeResponse = serde_json::from_slice(&body).map_err(|_| anyhow!("an exchange reply the pinned control key didn't sign: refused"))?;
                let rollover = candidate.commands.iter().find_map(|c| match &c.body {
                    wire::Command::RotateControlKey(rot) if rot.old_key == pin.key => Some(rot),
                    _ => None,
                });
                let Some(rollover) = rollover else {
                    bail!("an exchange reply the pinned control key didn't sign: refused");
                };
                let new_pk = pin.verify_rollover(rollover).context("an exchange reply with an invalid control-key rollover: refused")?;
                anyhow::ensure!(enroll::verify_lines_with(&new_pk, &reply_lines, sig), "an exchange reply the rolled-over control key didn't sign: refused");
                let updated = self.w.apply_control_key_rollover(rollover)?;
                *lock(&self.pin) = updated.clone();
                pin = updated;
                candidate
            };
            anyhow::ensure!(reply.header.session == session && reply.header.control == pin.control, "an exchange reply for another session: refused");
            // The grant first: the pump applies the reply's commands only
            // once this returns, so an Offer in it is judged by this grant.
            if let Some(g) = &reply.grant {
                self.w.set_grant(pin.control, pin.enrollment, g.clone());
            }
            self.w.link_state(pin.control, |l| l.last = Some(Instant::now()));
            Ok(reply)
        })
    }
}

/// `run` for the worker `wh serve` booted, if it booted one. A new key it
/// takes (a rotation, or `leave --new-key`) is this hub's own control
/// plane's too, taken before the signer swaps to it.
pub async fn run_installed(shared: crate::hub::Shared) {
    if let Some(w) = super::installed() {
        let rekeyed: super::rotate::Rekeyed = Arc::new(move |w: &Worker, key: &Key| {
            if let Err(e) = crate::control::embedded::rekeyed_to_with_pub(&shared, w, &key.keyid(), key.pubkey_base64().as_deref()) {
                say!("worker: this hub's control plane didn't take the new key: {e:#}");
            }
        });
        *lock(&w.remote.rekey_hook) = Some(rekeyed);
        run(w).await
    }
}

/// The worker's remote links, supervised in `serve`: one per pin, started
/// when it's pinned and stopped when it's left. A link whose Register is
/// refused 401 (revoked, or the worker enrolled again elsewhere) stops. A
/// rotation sent and not answered (at boot, or after a failure) is sent
/// again until it is, by its own task; a next key never sent goes at
/// boot.
pub async fn run(w: Worker) {
    hint_routing(&w);
    w.clean_rotation().await;
    let mut running = Running::default();
    // Stopped with the links when this is (a task aborted drops it).
    let mut finisher = Finisher(None);
    let running = &mut running.0;
    loop {
        let stopped = lock(&w.remote.rotation_note).is_some();
        if !stopped && w.rotation_pending().is_some() && finisher.0.as_ref().is_none_or(|h| h.is_finished()) {
            finisher.0 = Some(tokio::spawn(super::rotate::finish(w.clone())));
        }
        let changed = w.remote.changed.notified();
        let pins = match w.pins() {
            Ok(p) => p,
            Err(e) => {
                say!("worker: reading its pins: {e:#}");
                Vec::new()
            }
        };
        let live: HashMap<ControlId, Pin> = pins.into_iter().filter(|p| p.stopped.is_none()).map(|p| (p.control, p)).collect();
        // A link whose pin changed (enrolled again) starts again on the new
        // one: a stale link never acts for it.
        running.retain(|c, (pin, h)| {
            let keep = live.get(c).is_some_and(|p| same_pin(p, &lock(pin))) && !h.is_finished();
            if !keep {
                h.abort();
            }
            keep
        });
        for (control, p) in live {
            running.entry(control).or_insert_with(|| {
                let shared_pin = Arc::new(Mutex::new(p));
                let h = tokio::spawn(link_loop_shared(w.clone(), shared_pin.clone()));
                (shared_pin, h)
            });
        }
        tokio::select! {
            _ = changed => {}
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
        }
    }
}

/// Once, as the links start: a worker enrolled with a control plane (under
/// an earlier build, before `wh worker enroll` set it) while `execution.control` names
/// none leaves local Review/Build intake enabled and socketless CLI without a
/// default remote control plane. Said, with how to set it.
fn hint_routing(w: &Worker) {
    if w.is_sandbox() {
        return;
    }
    let set = crate::settings::load().ok().and_then(|s| crate::settings::registry::control_from(&s));
    if set.is_some() {
        return;
    }
    for p in w.pins().unwrap_or_default().into_iter().filter(|p| p.stopped.is_none()) {
        say!(
            "worker: enrolled with {} ({}), and execution.control isn't set, so local Review/Build intake stays enabled and socketless CLI won't target {}. To set it: wh settings set execution.control {} (or run `wh up --worker`)",
            p.name(),
            p.endpoint,
            p.name(),
            p.endpoint
        );
    }
}

/// The links `run` keeps, each with the pin it started on: stopped with it
/// (a task aborted drops this).
#[derive(Default)]
struct Running(HashMap<ControlId, (Arc<Mutex<Pin>>, tokio::task::JoinHandle<()>)>);

/// The task finishing a pending rotation, stopped with `run`.
struct Finisher(Option<tokio::task::JoinHandle<()>>);

impl Drop for Finisher {
    fn drop(&mut self) {
        if let Some(h) = &self.0 {
            h.abort();
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        for (_, h) in self.0.values() {
            h.abort();
        }
    }
}

/// Whether two pins are the same enrollment with the same control plane.
fn same_pin(a: &Pin, b: &Pin) -> bool {
    a.control == b.control && a.enrollment == b.enrollment && a.key == b.key && a.pubkey == b.pubkey && a.endpoint == b.endpoint && a.worker == b.worker
}

impl Worker {
    /// Mark `pin` stopped, only while it's still the pin for its control
    /// plane: a stale link never writes onto a newer enrollment.
    pub(crate) fn stop_pin(&self, pin: &Pin, why: &str) -> bool {
        self.stop_pin_if(pin.control, |p| same_pin(p, pin), why)
    }

    /// Mark `control`'s pin stopped if `is` holds for it: read and written
    /// in one journal call, so nothing lands between.
    fn stop_pin_if(&self, control: ControlId, is: impl FnOnce(&Pin) -> bool, why: &str) -> bool {
        self.journal(|j| {
            let now = Pin::all(j)?.into_iter().find(|p| p.control == control);
            match now {
                // The first reason stands (a Revoke's, before its 401's).
                Some(p) if p.stopped.is_some() => Ok(is(&p)),
                Some(p) if is(&p) => {
                    j.set_meta(&format!("{META}{control}.stopped"), why)?;
                    Ok(true)
                }
                _ => Ok(false),
            }
        })
        .unwrap_or(false)
    }
}

/// One link, pumped until it's stopped: a failure is said and tried again
/// with backoff (1 s, doubling to 30 s); a 429 waits what it says; a
/// Register refused 401 stops it.
pub async fn link_loop(w: Worker, pin: Pin) {
    link_loop_shared(w, Arc::new(Mutex::new(pin))).await;
}

async fn link_loop_shared(w: Worker, shared_pin: Arc<Mutex<Pin>>) {
    let initial = lock(&shared_pin).clone();
    let control = initial.control;
    let link = match RemoteLink::new_shared(&w, shared_pin) {
        Ok(l) => Arc::new(l),
        Err(e) => {
            say!("worker: the link to {} can't start: {e:#}", initial.endpoint);
            return;
        }
    };
    let mut backoff = Duration::from_secs(1);
    loop {
        let registered = Instant::now();
        // A switch of Rex's backend changes RuntimeCap: register again
        // counted before the pump's register reads it.
        let seen = w.rex.switch_count();
        let r = w.rex.until_switched_from(seen, w.pump(link.clone())).await;
        let Err(e) = r else { continue };
        let pin = link.pin();
        if w.remote_stopped(control) && lock(&w.remote.links).get(&control).is_some_and(|l| l.revoked) {
            say!("worker: {} revoked this worker: its link stops", pin.endpoint);
            w.stop_pin(&pin, "revoked");
            return;
        }
        let refused = e.downcast_ref::<Refused>();
        let wait = match refused {
            // Only an explicit final refusal stops the link: revoked here, or
            // not enrolled (any more). Any other 401 registers again.
            Some(r) if r.is_final() => {
                let why = r.error.as_ref().map(|e| e.message.clone()).unwrap_or_else(|| "refused".into());
                say!("worker: {} refused this worker ({why}): its link stops", pin.endpoint);
                let stopped = format!("{}: {why}", r.refusal.as_deref().unwrap_or("refused"));
                w.link_state(control, |l| {
                    l.state = "stopped".into();
                    l.error = Some(stopped.clone());
                });
                w.stop_pin(&pin, &stopped);
                return;
            }
            // Only a signed refusal's wait is taken, at most a minute.
            Some(r) if r.retry_after().is_some() => r.retry_after().unwrap_or(RETRY_AFTER_MAX),
            _ => {
                if registered.elapsed() > Duration::from_secs(60) {
                    backoff = Duration::from_secs(1);
                }
                let b = backoff;
                backoff = (backoff * 2).min(Duration::from_secs(30));
                // Jittered, so many workers never retry in step.
                b + Duration::from_millis(u64::from(crate::record::keys::random32()[0]) * b.as_millis().min(1000) as u64 / 255)
            }
        };
        // A 401 on an exchange (an older session): register again.
        *lock(&link.session) = None;
        w.link_state(control, |l| {
            l.state = if refused.is_some_and(|r| r.verified && r.status == 429) { "waiting".into() } else { "failed".into() };
            l.error = Some(crate::runtime::redact_secrets(&format!("{e:#}")));
        });
        say!("worker: the link to {} stopped: {e:#}; again in {} ms", pin.endpoint, wait.as_millis());
        tokio::time::sleep(wait).await;
    }
}

// ---- remote attempts --------------------------------------------------------------------

impl Worker {
    /// Admission on a remote link: the worker admits its own exec. `exec:
    /// started` and `Started` commit in one journal transaction, and the
    /// wrapper hears only after.
    pub(super) fn exec_remote(&self, l: &Launch, a: &super::journal::Activation) -> Result<()> {
        self.tx(|t| {
            t.set_exec(l.binding, &ExecReport::Started)?;
            t.event(
                l.control,
                &Stream::Attempt { attempt: l.attempt },
                Lane::Control,
                &EventBody::Started { activation: a.activation, binding: l.binding, generation: l.generation },
            )?;
            Ok(())
        })?;
        // Held for its control plane before the wrapper hears and execs the
        // agent: the legacy hub never sees it as an agent of its own.
        if let Some(block) = l.block() {
            self.hold_block(l.control, l.attempt, block);
        }
        self.events.notify_waiters();
        if let Some(d) = a.activate.as_ref().and_then(|x| x.launch.then_deliver.clone()) {
            let w = self.clone();
            let control = l.control;
            tokio::spawn(async move { w.deliver(control, &d).await });
        }
        Ok(())
    }

    /// A remote attempt whose agent ran: its end is the worker's. Its
    /// process gone, under complete coverage (its pane shown gone, or its
    /// pane's foreground no longer the agent's pid), for the grace or on a
    /// full pass: `Ended` with a receipt (A19), or `Stopped {process_gone}`
    /// once it was canceled (A21). True when it handled the launch.
    pub(super) async fn settle_remote(&self, l: &Launch, f: &super::recover::Facts, full: bool) -> Result<Option<Option<crate::execution::transition::Evidence>>> {
        use super::observe::Seen;
        use crate::execution::transition::Evidence;
        if !self.is_remote(l.control) || !(l.ran() || l.exec_failed()) {
            return Ok(None);
        }
        // A cancel that asked to close its pane, not proven yet: again, each
        // pass, until it's gone. A standing order: its fence keeps
        // `close_pane` in the journal, so a restart closes it again too.
        if l.fenced
            && !matches!(f.pane, Seen::Gone)
            && (l.close_fenced || self.mem(|m| m.remote_close.contains(&(l.binding, l.spawn))))
            && let Some(block) = l.block()
            && self.close_with_proof(l.session(), block).await
        {
            let outputs = self.before_attempt_end(l.control, l.attempt).await;
            self.end_remote_with_outputs(l, Outcome::Exited, ReasonCode::PaneClosed, outputs)?;
            return Ok(Some(Some(Evidence::Gone)));
        }
        let reg = l.registered.as_ref();
        let gone = match &f.pane {
            Seen::Gone => true,
            Seen::Here(p) => p.pid.is_some() && reg.is_some_and(|r| p.pid != Some(r.pid)),
            Seen::Unknown => false,
        };
        if !gone || !f.complete {
            self.mem(|m| m.remote_gone.remove(&(l.binding, l.spawn)));
            return Ok(Some(Some(if f.complete { Evidence::Live } else { Evidence::Doubt })));
        }
        let since = self.mem(|m| *m.remote_gone.entry((l.binding, l.spawn)).or_insert_with(Instant::now));
        if !full && since.elapsed() < self.settings.gone_grace {
            return Ok(Some(Some(Evidence::Doubt)));
        }
        if l.exec_failed() {
            let outputs = self.before_attempt_end(l.control, l.attempt).await;
            self.end_remote_with_outputs(l, Outcome::Failed, ReasonCode::ExecFailed, outputs)?;
        } else {
            let closed = matches!(f.pane, Seen::Gone);
            let outputs = self.before_attempt_end(l.control, l.attempt).await;
            let why = if closed { ReasonCode::PaneClosed } else { ReasonCode::AgentExited };
            self.end_remote_with_outputs(l, Outcome::Exited, why, outputs)?;
        }
        Ok(Some(Some(Evidence::Gone)))
    }

    /// The end of a remote attempt whose process is gone: `Stopped
    /// {process_gone}` if it was canceled, else `Ended` with the worker's
    /// receipt, in one journal transaction with its reservation released.
    /// Said even when its reservation went already (an `Ended` before the
    /// cancel came: the cancel's stop still needs its proof, A21).
    pub(super) fn end_remote(&self, l: &Launch, closed: bool) -> Result<()> {
        self.end_remote_as(l, if closed { ReasonCode::PaneClosed } else { ReasonCode::AgentExited })
    }

    /// `end_remote`, for `reason`: also a new session in the pane, which
    /// ends the attempt as `/clear` ends a local one (`new_session`).
    pub(super) fn end_remote_as(&self, l: &Launch, reason: ReasonCode) -> Result<()> {
        self.end_remote_with(l, Outcome::Exited, reason)
    }

    /// End a remote attempt with a worker-signed receipt naming `outcome`
    /// and `reason` (A19): `Exited` on exit/close/new session, `Failed` on
    /// post-admission `ExecFailed`.
    pub(super) fn end_remote_with(&self, l: &Launch, outcome: Outcome, reason: ReasonCode) -> Result<()> {
        self.end_remote_with_outputs(l, outcome, reason, Vec::new())
    }

    /// `end_remote_with`, naming `outputs` (e.g. a checkpoint manifest digest)
    /// in the signed receipt.
    pub(super) fn end_remote_with_outputs(&self, l: &Launch, outcome: Outcome, reason: ReasonCode, outputs: Vec<crate::execution::ids::Digest>) -> Result<()> {
        let stream = Stream::Attempt { attempt: l.attempt };
        let workspace = self.end_disposition(l.control, l.attempt);
        // The pin read and the receipt signed under one journal lock: a
        // rotation swaps the key and raises the pin under it too, so
        // a receipt never names one enrollment with the other's key.
        let said = self.journal(|j| {
            let Some(pin) = Pin::all(j)?.into_iter().find(|p| p.control == l.control) else { bail!("{}'s control plane isn't pinned here", l.attempt) };
            j.tx(|t| {
                let open = match t.reservation_of(l.control, l.attempt)? {
                    Some(r) if matches!(r.state, ReservationState::Held | ReservationState::Preparing | ReservationState::Launched) => {
                        t.set_reservation(r.offer, ReservationState::Released)?;
                        true
                    }
                    _ => false,
                };
                let fenced = t.fenced(l.control, l.attempt)?;
                if fenced {
                    t.event(l.control, &stream, Lane::Control, &EventBody::Stopped { never_started: false, process_gone: true, workspace })?;
                    return Ok(true);
                }
                if !open {
                    return Ok(false);
                }
                let receipt = Receipt {
                    v: 1,
                    class: ReceiptClass::Worker,
                    control: l.control,
                    worker: pin.worker,
                    enrollment: pin.enrollment,
                    boot: self.boot,
                    attempt: l.attempt,
                    binding: Some((l.binding, l.generation)),
                    outcome,
                    reason,
                    exit: None,
                    events_through: t.next_seq(l.control, &stream)?,
                    workspace,
                    outputs: outputs.clone(),
                    at: crate::time::now_ms(),
                };
                t.event(l.control, &stream, Lane::Control, &EventBody::Ended { receipt: self.signer.sign(&receipt) })?;
                Ok(true)
            })
        })?;
        // Kept until its end is acknowledged: the sweep lets it go.
        if let Some(b) = l.block() {
            self.release_block(l.control, b);
        }
        self.results.forget(l.attempt);
        self.mem(|m| {
            m.remote_gone.remove(&(l.binding, l.spawn));
            m.remote_close.remove(&(l.binding, l.spawn));
        });
        if said {
            self.events.notify_waiters();
        }
        Ok(())
    }

    /// A Cancel (or Welcome's Stop) of a remote attempt whose agent ran:
    /// its pane closed (or, keeping it, the agent interrupted), then its
    /// process gone proves the stop (A21) as the sweep sees it. One whose
    /// end was said already (its process gone) says `Stopped` now. True
    /// when it handled the launch.
    pub(super) async fn stop_remote(&self, l: &Launch, close_pane: bool) -> Result<bool> {
        if !self.is_remote(l.control) || !(l.ran() || l.exec_failed()) {
            return Ok(false);
        }
        let ended = self.read(|t| {
            Ok(t.reservation_of(l.control, l.attempt)?.is_none_or(|r| !matches!(r.state, ReservationState::Held | ReservationState::Preparing | ReservationState::Launched)))
        })?;
        if ended {
            let outputs = self.before_attempt_end(l.control, l.attempt).await;
            self.end_remote_with_outputs(l, Outcome::Exited, ReasonCode::PaneClosed, outputs)?;
            return Ok(true);
        }
        let Some(block) = l.block() else { return Ok(true) };
        if close_pane {
            // Until its close is proven, each sweep tries again.
            self.mem(|m| m.remote_close.insert((l.binding, l.spawn)));
            if self.close_with_proof(l.session(), block).await {
                let outputs = self.before_attempt_end(l.control, l.attempt).await;
                self.end_remote_with_outputs(l, Outcome::Exited, ReasonCode::PaneClosed, outputs)?;
            }
        } else {
            let session = l.session().map(str::to_string).or_else(|| match self.observe.pane(block) {
                super::observe::Seen::Here(p) => Some(p.session),
                _ => None,
            });
            if let Some(s) = session {
                let _ = self.rex.keys(&s, block, &["escape"]).await;
            }
        }
        Ok(true)
    }
    /// Fetch a blob from `control` for `attempt`.
    /// Uses local [`Blobs`] for the embedded control plane (or tests) and signed
    /// `GET /worker/v1/blobs/{digest}?attempt=<run>.<n>` for a remote control plane.
    pub async fn get_blob(&self, control: ControlId, attempt: AttemptRef, digest: &crate::execution::ids::Digest) -> Result<Vec<u8>> {
        if !self.is_remote(control)
            && let Some(b) = self.blobs()
        {
            let bytes = b.get_blob(attempt, digest)?;
            anyhow::ensure!(crate::execution::ids::Digest::of(&bytes) == *digest, "blob {digest} failed digest check");
            return Ok(bytes);
        }
        if let Some(b) = self.blobs()
            && self.journal(|j| Ok(Pin::all(j)?.into_iter().find(|p| p.control == control))).ok().flatten().is_none()
        {
            let bytes = b.get_blob(attempt, digest)?;
            anyhow::ensure!(crate::execution::ids::Digest::of(&bytes) == *digest, "blob {digest} failed digest check");
            return Ok(bytes);
        }
        let pin = self.journal(|j| Ok(Pin::all(j)?.into_iter().find(|p| p.control == control)))?.ok_or_else(|| anyhow!("control {} isn't pinned here", control.short()))?;
        let path = format!("/worker/v1/blobs/{digest}?attempt={attempt}");
        let url = format!("{}{path}", pin.endpoint.trim_end_matches('/'));
        let http = self.http_client_for(&pin.endpoint, Duration::from_secs(60)).await?;
        for retry in 0..2u8 {
            let headers = self.auth_headers(&pin, "GET", &path, b"").await?;
            let mut req = http.get(&url);
            for (k, v) in headers {
                req = req.header(k, v);
            }
            let res = req.send().await.with_context(|| format!("GET {path}"))?;
            let status = res.status().as_u16();
            let body = res.bytes().await?;
            if status == 401 && self.is_sandbox() && retry == 0 {
                self.invalidate_sandbox_cred().await;
                continue;
            }
            if !(200..300).contains(&status) {
                bail!("GET {path} failed ({status}): {}", String::from_utf8_lossy(&body));
            }
            let bytes = body.to_vec();
            anyhow::ensure!(crate::execution::ids::Digest::of(&bytes) == *digest, "downloaded blob {digest} failed digest verification");
            return Ok(bytes);
        }
        unreachable!()
    }

    /// Upload a blob to `control` for `attempt` with `purpose`. Blobs over 25 MiB
    /// upload in 16 MiB chunks via `/worker/v1/blobs/{digest}/chunks/{i}`.
    pub async fn put_blob(&self, control: ControlId, attempt: AttemptRef, purpose: &str, bytes: &[u8]) -> Result<crate::execution::ids::Digest> {
        let digest = crate::execution::ids::Digest::of(bytes);
        if !self.is_remote(control)
            && let Some(b) = self.blobs()
        {
            b.put_blob(attempt, &digest, purpose, bytes)?;
            return Ok(digest);
        }
        if let Some(b) = self.blobs()
            && self.journal(|j| Ok(Pin::all(j)?.into_iter().find(|p| p.control == control))).ok().flatten().is_none()
        {
            b.put_blob(attempt, &digest, purpose, bytes)?;
            return Ok(digest);
        }
        let pin = self.journal(|j| Ok(Pin::all(j)?.into_iter().find(|p| p.control == control)))?.ok_or_else(|| anyhow!("control {} isn't pinned here", control.short()))?;
        let query = format!("attempt={attempt}&purpose={purpose}");
        self.put_blob_http(&pin, &digest, &query, bytes).await?;
        Ok(digest)
    }

    /// Upload a `check_output` blob to `control` for `(lineage, generation, head)`.
    #[allow(dead_code)] // For `RunChecks` outputs.
    pub async fn put_lineage_blob(&self, control: ControlId, lineage: &str, generation: u32, head: &str, bytes: &[u8]) -> Result<crate::execution::ids::Digest> {
        let digest = crate::execution::ids::Digest::of(bytes);
        if !self.is_remote(control)
            && let Some(b) = self.blobs()
        {
            b.put_lineage_blob(lineage, generation, head, &digest, bytes)?;
            return Ok(digest);
        }
        let pin = self.journal(|j| Ok(Pin::all(j)?.into_iter().find(|p| p.control == control)))?.ok_or_else(|| anyhow!("control {} isn't pinned here", control.short()))?;
        let query = format!("lineage={lineage}&generation={generation}&head={head}&purpose=check_output");
        self.put_blob_http(&pin, &digest, &query, bytes).await?;
        Ok(digest)
    }

    async fn put_blob_http(&self, pin: &Pin, digest: &crate::execution::ids::Digest, query: &str, bytes: &[u8]) -> Result<()> {
        let http = self.http_client_for(&pin.endpoint, Duration::from_secs(60)).await?;
        let base = pin.endpoint.trim_end_matches('/');
        if bytes.len() <= crate::artifacts::MAX {
            let path = format!("/worker/v1/blobs/{digest}?{query}");
            for retry in 0..2u8 {
                let headers = self.auth_headers(pin, "PUT", &path, bytes).await?;
                let mut req = http.put(format!("{base}{path}")).body(bytes.to_vec());
                for (k, v) in headers {
                    req = req.header(k, v);
                }
                let res = req.send().await.with_context(|| format!("PUT {path}"))?;
                let status = res.status().as_u16();
                if status == 401 && self.is_sandbox() && retry == 0 {
                    self.invalidate_sandbox_cred().await;
                    continue;
                }
                if !(200..300).contains(&status) {
                    let body = res.text().await.unwrap_or_default();
                    bail!("PUT {path} failed ({status}): {body}");
                }
                return Ok(());
            }
            unreachable!()
        }
        let chunk_size = crate::control::worker_api::CHUNK_SIZE;
        let total = bytes.len().div_ceil(chunk_size) as u32;
        for (i, chunk) in bytes.chunks(chunk_size).enumerate() {
            let path = format!("/worker/v1/blobs/{digest}/chunks/{i}?total={total}&{query}");
            for retry in 0..2u8 {
                let headers = self.auth_headers(pin, "PUT", &path, chunk).await?;
                let mut req = http.put(format!("{base}{path}")).body(chunk.to_vec());
                for (k, v) in headers {
                    req = req.header(k, v);
                }
                let res = req.send().await.with_context(|| format!("PUT {path}"))?;
                let status = res.status().as_u16();
                if status == 401 && self.is_sandbox() && retry == 0 {
                    self.invalidate_sandbox_cred().await;
                    continue;
                }
                if !(200..300).contains(&status) {
                    let body = res.text().await.unwrap_or_default();
                    bail!("PUT {path} failed ({status}): {body}");
                }
                break;
            }
        }
        Ok(())
    }
}

// ---- the owner's routes on this hub (`wh worker`) --------------------------------------

pub fn routes() -> Router<crate::hub::Shared> {
    Router::new()
        .route("/api/v1/worker", get(status_route))
        .route("/api/v1/worker/enroll", post(enroll_route))
        .route("/api/v1/worker/leave", post(leave_route))
        .route("/api/v1/worker/rotate", post(rotate_route))
}

#[derive(Deserialize)]
struct RotateBody {
    code: String,
    #[serde(default)]
    control: Option<ControlId>,
}

/// `wh worker rotate`: this worker's new key, proven by the old
/// one. Applied: this hub's own control plane takes the new key too (its
/// rekey). Sent with no answer yet: 202, and the worker sends it
/// again until one comes.
async fn rotate_route(State(shared): State<crate::hub::Shared>, axum::Json(b): axum::Json<RotateBody>) -> Response {
    let Some(w) = this_worker(&shared) else { return fail(StatusCode::NOT_FOUND, "This hub runs no worker") };
    match w.rotate(b.control, &b.code).await {
        Ok(super::rotate::Sent::Rotated(pin)) => {
            if let Err(e) = crate::control::embedded::rekeyed(&shared, &w) {
                say!("worker: this hub's control plane didn't take the new key: {e:#}");
            }
            axum::Json(json!({ "rotated": true, "pin": pin, "key": w.signer.keyid() })).into_response()
        }
        Ok(super::rotate::Sent::Refused(why)) => fail(StatusCode::FORBIDDEN, format!("The control plane refused the rotation ({why}): this worker keeps its key")),
        Ok(super::rotate::Sent::Stopped(why)) => fail(StatusCode::CONFLICT, format!("The rotation stopped: {why}")),
        Ok(super::rotate::Sent::Idle) => fail(StatusCode::CONFLICT, "No rotation is under way"),
        Ok(super::rotate::Sent::Later(why) | super::rotate::Sent::Rejected(_, why)) => {
            // The run loop's finisher sends it again until it's answered.
            w.remote.changed.notify_waiters();
            (StatusCode::ACCEPTED, axum::Json(json!({ "rotated": false, "pending": true, "why": crate::runtime::redact_secrets(&why) }))).into_response()
        }
        Err(e) => fail(StatusCode::CONFLICT, format!("{e:#}")),
    }
}

fn this_worker(shared: &crate::hub::Shared) -> Option<Worker> {
    shared.lock().runs.worker.clone().or_else(super::installed)
}

fn fail(status: StatusCode, msg: impl std::fmt::Display) -> Response {
    let code = match status {
        StatusCode::NOT_FOUND => crate::execution::codes::ErrorCode::NotFound,
        StatusCode::CONFLICT => crate::execution::codes::ErrorCode::InvalidState,
        StatusCode::BAD_REQUEST => crate::execution::codes::ErrorCode::Malformed,
        StatusCode::FORBIDDEN => crate::execution::codes::ErrorCode::Forbidden,
        _ => crate::execution::codes::ErrorCode::Unavailable,
    };
    let mut e = crate::control::accept::api_error(code, crate::runtime::redact_secrets(&msg.to_string()));
    e.message = e.message.trim_end_matches('.').to_string() + ".";
    (status, axum::Json(json!({ "error": e }))).into_response()
}

async fn status_route(State(shared): State<crate::hub::Shared>) -> Response {
    let Some(w) = this_worker(&shared) else { return fail(StatusCode::NOT_FOUND, "This hub runs no worker") };
    match w.status() {
        Ok(v) => axum::Json(v).into_response(),
        Err(e) => fail(StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}")),
    }
}

#[derive(Deserialize)]
struct EnrollBody {
    server: String,
    code: String,
    #[serde(default)]
    name: Option<String>,
}

async fn enroll_route(State(shared): State<crate::hub::Shared>, axum::Json(b): axum::Json<EnrollBody>) -> Response {
    let Some(w) = this_worker(&shared) else { return fail(StatusCode::NOT_FOUND, "This hub runs no worker") };
    if let Some(n) = &b.name
        && !enroll::label_ok(n)
    {
        return fail(StatusCode::BAD_REQUEST, "A worker's name is 1 to 40 letters, digits, dashes, dots or underscores");
    }
    let own = {
        let core = shared.lock();
        Own {
            control: core
                .store
                .conn()
                .query_row("SELECT v FROM meta WHERE k = ?1", [crate::control::store::META_CONTROL], |r| r.get::<_, String>(0))
                .ok()
                .and_then(|c| ControlId::parse(&c).ok()),
            // Read, never made: a hub with no control key has none to match.
            fingerprint: core.keys.iter().find(|k| k.name == crate::hub::CONTROL_KEY).map(|k| k.public_key().fingerprint()),
            prefix: Some(core.fleet.prefix().to_string()),
        }
    };
    match w.enroll(&b.server, &b.code, b.name.as_deref(), Some(&own)).await {
        Ok(p) => {
            // `execution.control` names the Studio control plane: disables
            // local Review/Build intake on a full hub and provides the default
            // control-plane URL for thin-worker or socketless CLI calls.
            let set = crate::control::role::set_control(&shared, Some(&p.endpoint));
            let control_error = set.as_ref().err().map(|e| format!("{e:#}"));
            if let Some(e) = &control_error {
                say!("worker: enrolled, but execution.control wasn't set: {e}");
            }
            axum::Json(json!({ "pin": p, "control_set": set.is_ok(), "control_error": control_error })).into_response()
        }
        Err(e) => {
            let status = match e.downcast_ref::<Refused>() {
                Some(r) => StatusCode::from_u16(r.status).unwrap_or(StatusCode::BAD_GATEWAY),
                None if format!("{e:#}").contains("refused the code") => StatusCode::FORBIDDEN,
                None => StatusCode::BAD_GATEWAY,
            };
            fail(status, format!("{e:#}"))
        }
    }
}

#[derive(Deserialize, Default)]
struct LeaveBody {
    #[serde(default)]
    control: Option<ControlId>,
    /// Make this worker a new key too.
    #[serde(default)]
    new_key: bool,
}

async fn leave_route(State(shared): State<crate::hub::Shared>, body: axum::body::Bytes) -> Response {
    let Some(w) = this_worker(&shared) else { return fail(StatusCode::NOT_FOUND, "This hub runs no worker") };
    let b: LeaveBody = if body.is_empty() { LeaveBody::default() } else { serde_json::from_slice(&body).unwrap_or_default() };
    match w.leave_with(b.control, b.new_key) {
        Ok((p, key)) => {
            // `execution.control` named the control plane left: cleared.
            let named = crate::settings::load().ok().and_then(|s| crate::settings::registry::control_from(&s));
            if let Some(left) = &p
                && named.is_some()
                && named == crate::settings::registry::control_url(&left.endpoint)
                && let Err(e) = crate::control::role::set_control(&shared, None)
            {
                say!("worker: left {}, but execution.control still names it: {e:#}", left.endpoint);
            }
            // This hub's own control plane checks its worker's receipts by
            // the key it enrolled: the new one, from now on.
            if key.is_some()
                && let Err(e) = crate::control::embedded::rekeyed(&shared, &w)
            {
                say!("worker: this hub's control plane didn't take the new key: {e:#}");
            }
            axum::Json(json!({ "left": p, "key": key })).into_response()
        }
        Err(e) => fail(StatusCode::CONFLICT, format!("{e:#}")),
    }
}

#[cfg(test)]
mod m3;
#[cfg(test)]
mod r2;
#[cfg(test)]
mod r3;
#[cfg(test)]
mod r4;
#[cfg(test)]
pub(crate) mod tests;
