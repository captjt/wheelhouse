//! Rotation by invite, the worker's side (docs/fleet-v2.md §19.4, M3r1-S10,
//! r2-call5): `wh worker rotate` gives this worker a new key and proves
//! it's the same worker with the old one, so its attempts and their
//! streams go on.
//!
//! 1. The new key is made and written to `worker.seed.next` (0600), and
//!    the `Enroll` it sends (code included, with `prior` signed by the old
//!    key over the `wh-rotate/v1` lines) to `worker.enroll.next` (0600),
//!    both before anything is sent.
//! 2. The `Enroll` goes with signing headers made by the old key, so the
//!    control plane's refusal is signed and bound to it (V14e).
//! 3. An `Enrolled` that verifies (V14h) is applied in one journal call:
//!    `worker.seed.next` renamed over `worker.seed`, the key swapped in the
//!    `ReceiptSigner`, the old enrollment's commands and principal stream
//!    retired (V14c), the pin raised. Then `worker.enroll.next` goes, and
//!    the link starts again on the new pin. A receipt is signed and its
//!    enrollment read under the same journal lock, so none names one
//!    enrollment and carries the other's key.
//! 4. A definite refusal (a signed 403, or a signed final 401) means the
//!    rotation never committed: both files go and the old key stays.
//!    Anything else (a transport failure, a 5xx, a 429, an unsigned
//!    answer) keeps both, and the same `Enroll` is sent again, at boot
//!    too, never a register with the next key first.
//!
//! Commands the control plane moved to the new enrollment keep their
//! `command_id`: one this worker journaled under the old enrollment is
//! journaled again under its new `cmd_seq`, never applied twice
//! (`moved_command`).

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::Worker;
use super::remote::{Pin, Refused};
use crate::control::enroll::{self, Enroll, EnrollKind, Enrolled, Prior};
use crate::execution::ids::ControlId;
use crate::execution::wire::{self, WireCommand};
use crate::record::keys::Key;

/// The next key's seed, hex, beside `worker.seed`.
pub const SEED_NEXT: &str = "worker.seed.next";
/// The `Enroll` a rotation sends, with where it goes.
pub const ENROLL_NEXT: &str = "worker.enroll.next";

/// What `worker.enroll.next` keeps: the `Enroll`, and the control plane and
/// endpoint it's for.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Pending {
    pub control: ControlId,
    pub endpoint: String,
    pub enroll: Enroll,
}

/// How a rotation's `Enroll` was answered.
#[derive(Debug)]
pub enum Sent {
    /// Applied: the worker signs with the new key at the new enrollment.
    Rotated(Pin),
    /// Nothing under way: another finisher applied it already, or it was
    /// dropped (review r1 S2).
    Idle,
    /// Refused for good: the rotation never committed, and the old key stays.
    Refused(String),
    /// No answer to act on: the same `Enroll` goes again later.
    Later(String),
    /// A signed refusal other than a 403 or a 429 (a 400, say): sent again,
    /// at most `MAX_REJECTED` times in a row (review r1 N1).
    Rejected(u16, String),
    /// The finisher stops, its files kept for an owner, said in `wh worker
    /// status`: a refusal signed for an enrollment it can't check, or too
    /// many `Rejected` in a row (review r1 N1).
    Stopped(String),
}

/// Signed refusals other than 403 and 429 in a row before the finisher
/// stops (review r1 N1).
pub const MAX_REJECTED: u32 = 10;

/// The hub's own control plane taking this worker's next key (its rekey,
/// r2-N1), called with that key's ID before the signer swaps to it, so no
/// receipt the tracker signs names the old enrollment with the new key
/// (review r1 N3). `run_installed` sets it.
pub type Rekeyed = std::sync::Arc<dyn Fn(&Worker, &str) + Send + Sync>;

#[cfg(test)]
thread_local! {
    /// A test's crash, by its point's name: that step fails, as a process
    /// killed there would leave it (review r1 S1).
    pub static CRASH_AT: std::cell::RefCell<Option<&'static str>> = const { std::cell::RefCell::new(None) };
}

/// Fails at `point` when a test asked for a crash there.
#[cfg(test)]
pub fn crash_point(point: &'static str) -> Result<()> {
    if CRASH_AT.with(|c| *c.borrow() == Some(point)) {
        bail!("a crash at {point} (a test's)");
    }
    Ok(())
}

fn write_0600(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).with_context(|| format!("setting {}'s mode", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
}

fn seed_key(text: &str) -> Result<Key> {
    let seed = crate::record::hex::decode(text.trim()).ok_or_else(|| anyhow!("the next key's seed isn't hex"))?;
    Key::from_seed("worker", &seed)
}

impl Worker {
    /// The folder `worker.seed` and its next key are in.
    fn key_dir(&self) -> Result<PathBuf> {
        self.journal(|j| j.path().parent().map(Path::to_path_buf).ok_or_else(|| anyhow!("the journal has no folder")))
    }

    /// The rotation sent and not answered yet, if there is one.
    pub fn rotation_pending(&self) -> Option<Pending> {
        let dir = self.key_dir().ok()?;
        let text = std::fs::read_to_string(dir.join(ENROLL_NEXT)).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// `wh worker rotate`: a new key for this worker, proven by its old one
    /// to the control plane it's enrolled with (§19.4 step 2). Refused when
    /// more than one control plane is pinned (one key serves every pin, so
    /// the others would lose it), and while a rotation is under way.
    pub async fn rotate(&self, control: Option<ControlId>, code: &str) -> Result<Sent> {
        let _one = self.remote.rotating.lock().await;
        self.prepare_rotation(control, code)?;
        self.finish_locked().await
    }

    /// §19.4 step 2 up to the send: the next key in `worker.seed.next` and
    /// the `Enroll` in `worker.enroll.next`, both kept (0600). What's sent
    /// is `finish_rotation`'s, now or after a crash.
    pub fn prepare_rotation(&self, control: Option<ControlId>, code: &str) -> Result<Pending> {
        let pins: Vec<Pin> = self.pins()?.into_iter().filter(|p| p.stopped.is_none()).collect();
        let pin = match (control, pins.len()) {
            (_, 0) => bail!("this worker isn't enrolled with any control plane: there's no key to rotate there"),
            (_, n) if n > 1 => {
                let named: Vec<String> = pins.iter().map(|p| format!("{} ({})", p.name(), p.control)).collect();
                bail!(
                    "this worker is enrolled with {n} control planes ({}), and one key serves them all: a rotation with one would end the others' enrollments. Leave the others first (wh worker leave --control ID)",
                    named.join(", ")
                )
            }
            (Some(c), _) if pins[0].control != c => bail!("this worker isn't enrolled with {c}"),
            _ => pins[0].clone(),
        };
        if let Some(p) = self.rotation_pending() {
            bail!("a rotation with {} is under way: it finishes when that control plane answers (wh worker status shows it)", p.endpoint);
        }
        let (_, fp) = enroll::check_code(code)?;
        if enroll::fingerprint(&pin.key).as_deref() != Some(fp.as_str()) {
            bail!("that code is another control plane's, not {}'s: nothing was sent, and the code is still good", pin.name());
        }
        let code = code.trim().to_string();
        let dir = self.key_dir()?;
        // The next key and the Enroll, both kept before anything leaves (M3r1-S10a, r2-call5).
        let seed = crate::record::keys::random32();
        let next = Key::from_seed("worker", &seed)?;
        write_0600(&dir.join(SEED_NEXT), format!("{}\n", crate::record::hex::encode(&seed)).as_bytes())?;
        let lines = Prior::lines(pin.control, pin.worker, pin.enrollment, &next.keyid(), &code);
        let prior = Prior { worker: pin.worker, enrollment: pin.enrollment, sig: enroll::sign_lines(&self.signer.key(), &lines) };
        let req = Enroll { v: 1, code, kind: EnrollKind::Host, key: next.keyid(), label: pin.label.clone(), capabilities: Some(self.capabilities()), prior: Some(prior) };
        let pending = Pending { control: pin.control, endpoint: pin.endpoint.clone(), enroll: req };
        write_0600(&dir.join(ENROLL_NEXT), &serde_json::to_vec(&pending)?)?;
        *self.remote.rotation_note.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.remote.rejected.store(0, std::sync::atomic::Ordering::SeqCst);
        say!("worker: rotating its key with {} ({})", pin.name(), pin.endpoint);
        Ok(pending)
    }

    /// Send the kept `Enroll` once, and act on its answer (§19.4 step 4,
    /// r2-call5). One finisher at a time (review r1 S2): the run loop's and
    /// the owner's route take turns, and the second finds it `Idle`.
    pub async fn finish_rotation(&self) -> Result<Sent> {
        let _one = self.remote.rotating.lock().await;
        self.finish_locked().await
    }

    async fn finish_locked(&self) -> Result<Sent> {
        let dir = self.key_dir()?;
        let (seed_path, enroll_path) = (dir.join(SEED_NEXT), dir.join(ENROLL_NEXT));
        let Some(pending) = self.rotation_pending() else {
            // A next key never sent (the Enroll wasn't written): nothing to finish.
            let _ = std::fs::remove_file(&seed_path);
            return Ok(Sent::Idle);
        };
        let Some(pin) = self.pins()?.into_iter().find(|p| p.control == pending.control) else {
            self.drop_rotation();
            return Ok(Sent::Refused(format!("this worker isn't enrolled with {} any more", pending.control)));
        };
        // A pin its control plane stopped (revoked, not enrolled) can't take
        // a rotation: it goes, and the old key stays (review r1 N1).
        if let Some(why) = &pin.stopped {
            self.drop_rotation();
            return Ok(Sent::Refused(format!("{} stopped this worker ({why}): the rotation can't finish there", pin.endpoint)));
        }
        let Some(prior) = pending.enroll.prior.clone() else {
            self.drop_rotation();
            return Ok(Sent::Refused("the kept Enroll isn't a rotation".into()));
        };
        let next = match std::fs::read_to_string(&seed_path) {
            Ok(t) => Some(seed_key(&t)?),
            // Renamed over worker.seed before a crash: the signer has it already.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && self.signer.keyid() == pending.enroll.key => None,
            Err(_) if pin.enrollment > prior.enrollment => {
                // Raised, and its key lost: nothing here can finish it.
                return Ok(self.stop_rotation("the pin was raised, but the next key is gone: revoke this worker there, invite it and enroll it again"));
            }
            Err(_) => {
                self.drop_rotation();
                return Ok(Sent::Refused("the next key is gone: the rotation can't finish, and the old key stays".into()));
            }
        };
        if next.as_ref().is_some_and(|k| k.keyid() != pending.enroll.key) {
            self.drop_rotation();
            return Ok(Sent::Refused("the next key isn't the one the kept Enroll names".into()));
        }
        // Raised already (a verified Enrolled was applied in the journal,
        // and a crash came before the key's rename or swap): finished
        // here, with nothing sent (review r1 S1).
        if pin.enrollment > prior.enrollment {
            let pin = self.apply_key(&pin, next, &seed_path)?;
            let _ = std::fs::remove_file(&enroll_path);
            return Ok(Sent::Rotated(pin));
        }
        let answer = match self.send_rotation(&pending, &pin).await {
            Ok(e) => e,
            Err(e) => return Ok(Sent::Later(format!("{e:#}"))),
        };
        let e = match answer {
            Ok(e) => e,
            Err(r) if r.verified && matches!(r.status, 403) || r.is_final() => {
                self.drop_rotation();
                let why = r.error.as_ref().map(|e| e.message.clone()).unwrap_or_else(|| format!("HTTP {}", r.status));
                say!("worker: {} refused the rotation ({why}): the old key stays", pin.endpoint);
                return Ok(Sent::Refused(why));
            }
            // Signed for an enrollment this worker can't check: its control
            // plane moved on. It may be a forgery on the path, so nothing is
            // dropped; the owner decides (review r1 N1).
            Err(r) if r.status == 403 && r.signed && !r.verified => {
                return Ok(self.stop_rotation(&format!(
                    "{} refused the rotation, signed for an enrollment this worker doesn't hold: revoke it there, or delete {ENROLL_NEXT} and {SEED_NEXT} here",
                    pin.endpoint
                )));
            }
            Err(r) if r.verified && (400..500).contains(&r.status) && r.status != 429 => {
                let n = self.remote.rejected.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                if n >= MAX_REJECTED {
                    return Ok(self.stop_rotation(&format!("{} refused the rotation {n} times ({r}): it isn't sent again until the worker restarts", pin.endpoint)));
                }
                return Ok(Sent::Rejected(r.status, r.to_string()));
            }
            Err(r) => return Ok(Sent::Later(r.to_string())),
        };
        self.remote.rejected.store(0, std::sync::atomic::Ordering::SeqCst);
        // V14h: the reply is the pinned control key's, to this Enroll, for this worker.
        let checks = e.control == pin.control
            && e.worker == pin.worker
            && e.control_key == pin.key
            && e.enrollment > prior.enrollment
            && enroll::verify_lines(&pin.key, &e.signed_lines(&pending.enroll.key, &pending.enroll.code), &e.signature);
        if !checks {
            return Ok(Sent::Later("an Enrolled that doesn't verify against the pin: not applied".into()));
        }
        // The hub's own control plane takes the new key first (review r1 N3).
        let hook = self.remote.rekey_hook.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(h) = hook {
            h(self, &pending.enroll.key);
        }
        let pin = self.apply_rotation(&pin, &e, next, &seed_path)?;
        let _ = std::fs::remove_file(&enroll_path);
        say!("worker: rotated its key with {}: enrollment {}", pin.endpoint, pin.enrollment);
        Ok(Sent::Rotated(pin))
    }

    /// The finisher stops here: said in the log and in `wh worker status`,
    /// its files kept.
    fn stop_rotation(&self, why: &str) -> Sent {
        say!("worker: the rotation stops: {why}");
        *self.remote.rotation_note.lock().unwrap_or_else(|e| e.into_inner()) = Some(why.to_string());
        Sent::Stopped(why.to_string())
    }

    /// The rotation's Enroll, signed as the old key's request so a refusal
    /// comes back signed and bound to it (V14e). `Err` is a transport
    /// failure; `Ok(Err)` a refusal, checked against the pin.
    async fn send_rotation(&self, p: &Pending, pin: &Pin) -> Result<std::result::Result<Enrolled, Refused>> {
        let body = serde_json::to_vec(&p.enroll)?;
        let path = "/worker/v1/enroll";
        let now = crate::fleet::link::now_ms();
        let signed = crate::control::worker_api::sign_request(&self.signer.key(), pin.control, pin.worker, pin.enrollment, "POST", path, &body, now);
        let request_sig = signed.iter().find(|(k, _)| *k == "x-wh-sig").map(|(_, v)| v.clone()).unwrap_or_default();
        let client = reqwest::Client::builder().timeout(Duration::from_secs(30)).connect_timeout(Duration::from_secs(10)).build()?;
        let mut rb = client.post(format!("{}{path}", p.endpoint)).header("content-type", "application/json").body(body);
        for (k, v) in signed {
            rb = rb.header(k, v);
        }
        let res = rb.send().await.with_context(|| format!("reaching {}", p.endpoint))?;
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = res.bytes().await?;
        if status.is_success() {
            return Ok(serde_json::from_slice::<Enrolled>(&bytes).map_err(|_| Refused::unsigned(status.as_u16(), &bytes)));
        }
        let mut r = Refused::unsigned(status.as_u16(), &bytes);
        r.signed = headers.contains_key("x-wh-control-sig");
        r.verified = headers.get("x-wh-control-sig").and_then(|v| v.to_str().ok()).is_some_and(|sig| {
            // At the enrollment it had, the one after it, or none (V14e).
            [pin.enrollment, pin.enrollment + 1, 0].iter().any(|&n| {
                let lines = wire::refusal_lines(pin.control, &pin.worker.hex(), n, status.as_u16(), &bytes, request_sig.as_bytes());
                enroll::verify_lines(&pin.key, &lines, sig)
            })
        });
        Ok(Err(r))
    }

    /// §19.4 step 4: the old enrollment retired (V14c), the pin raised and
    /// its drain kept, in one journal transaction (review r1 S1); then the
    /// new key in `worker.seed` and the signer. All under the journal's
    /// lock, which a receipt's pin read and signature take too (S2). The
    /// pin is read again under that lock: one at or above `e.enrollment`
    /// was raised already, and nothing of the new enrollment's is retired
    /// (S2). The link starts again on the new pin.
    pub(crate) fn apply_rotation(&self, pin: &Pin, e: &Enrolled, next: Option<Key>, seed_path: &Path) -> Result<Pin> {
        let raised = self.journal(|j| {
            let now = Pin::all(j)?.into_iter().find(|p| p.control == pin.control).ok_or_else(|| anyhow!("{} isn't pinned here any more", pin.control))?;
            let raised = if now.enrollment < e.enrollment {
                let raised = Pin { enrollment: e.enrollment, authority: e.authority.max(now.authority), ..now.clone() };
                j.tx(|t| {
                    t.retire(now.control, now.enrollment)?;
                    // A drained worker stays drained, as its row stays `draining` there.
                    let flag = format!("control.{}.draining", now.control);
                    let draining = t.meta(&flag)?;
                    raised.put_in(t)?;
                    if let Some(v) = draining {
                        t.set_meta(&flag, &v)?;
                    }
                    Ok(())
                })?;
                raised
            } else {
                now
            };
            #[cfg(test)]
            crash_point("pin.raised")?;
            self.swap_key(j, next.as_ref(), seed_path)?;
            Ok(raised)
        })?;
        self.links_changed(pin.control);
        Ok(raised)
    }

    /// A rotation whose pin was raised already: only its key's rename and
    /// swap are left (a crash came between them and the journal's commit).
    fn apply_key(&self, pin: &Pin, next: Option<Key>, seed_path: &Path) -> Result<Pin> {
        if let Some(k) = &next {
            let hook = self.remote.rekey_hook.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(h) = hook {
                h(self, &k.keyid());
            }
        }
        self.journal(|j| self.swap_key(j, next.as_ref(), seed_path))?;
        self.links_changed(pin.control);
        say!("worker: finished its rotation with {}: enrollment {}", pin.endpoint, pin.enrollment);
        Ok(pin.clone())
    }

    /// `worker.seed.next` renamed over `worker.seed`, and the signer on the
    /// new key, under the journal lock the caller holds.
    fn swap_key(&self, j: &mut super::journal::Journal, next: Option<&Key>, seed_path: &Path) -> Result<()> {
        let Some(k) = next else { return Ok(()) };
        let dir = j.path().parent().ok_or_else(|| anyhow!("the journal has no folder"))?;
        if seed_path.exists() {
            std::fs::rename(seed_path, dir.join("worker.seed")).context("putting the new key in worker.seed")?;
        }
        self.signer.replace(k.clone());
        Ok(())
    }

    /// At boot: a next key with no `Enroll` beside it was never sent, so it
    /// goes (review r1 N2). One finisher's lock, so no rotation being
    /// prepared loses its key.
    pub async fn clean_rotation(&self) {
        let _one = self.remote.rotating.lock().await;
        if let Ok(dir) = self.key_dir()
            && !dir.join(ENROLL_NEXT).exists()
            && dir.join(SEED_NEXT).exists()
        {
            let _ = std::fs::remove_file(dir.join(SEED_NEXT));
            say!("worker: a next key was made and never sent: it's gone, and the old key stays");
        }
    }

    /// Forget a rotation that can't finish: both files go, the old key stays.
    fn drop_rotation(&self) {
        if let Ok(dir) = self.key_dir() {
            let _ = std::fs::remove_file(dir.join(SEED_NEXT));
            let _ = std::fs::remove_file(dir.join(ENROLL_NEXT));
        }
    }

    /// A command the control plane moved to this worker's new enrollment
    /// (§19.4 step 3) that it journaled under the old one: journaled again
    /// under its new `cmd_seq` with its first disposition, and not applied
    /// again (§10.5: a command is applied at most once). True when it was.
    pub fn moved_command(&self, control: ControlId, cmd: &WireCommand) -> Result<bool> {
        self.tx(|t| match t.retired_command(control, cmd)? {
            Some(disposition) => {
                t.put_command(control, cmd, &disposition)?;
                Ok(true)
            }
            None => Ok(false),
        })
    }
}

/// The finisher for a rotation sent and not answered: the same `Enroll`
/// again with backoff (1 s, doubling to 30 s), until it's applied, refused
/// for good, or stopped (r2-call5, review r1 N1).
pub async fn finish(w: Worker) {
    let mut backoff = Duration::from_secs(1);
    loop {
        match w.finish_rotation().await {
            Ok(Sent::Rotated(_) | Sent::Idle | Sent::Refused(_) | Sent::Stopped(_)) => return,
            Ok(Sent::Later(why)) => say!("worker: the rotation's answer didn't come ({why}); it's sent again in {} s", backoff.as_secs()),
            Ok(Sent::Rejected(status, why)) => say!("worker: the control plane refused the rotation ({status}: {why}); it's sent again in {} s", backoff.as_secs()),
            Err(e) => say!("worker: finishing the rotation: {e:#}; again in {} s", backoff.as_secs()),
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

#[cfg(test)]
pub(crate) mod tests;
