//! Worker-side result marker watcher and stable uploader
//! (docs/fleet-v2.md §26.6, §29.4, M4r1-S16).
//!
//! - [`Results`] is a lock-free leaf (like `Partition`, §8.1): the embedded
//!   worker marks an attempt finished after its final marker check when a pane
//!   disappears, and `agents.rs` reads `finished(attempt)` under the hub lock
//!   so A19t waits up to 30 s past `GRACE` before falling back to `result_missing`.
//! - [`stable_read`] reads the marker's first line and every file's size and
//!   digest twice, `STABLE_WAIT` (2 s) apart, handing over only matching reads.
//! - Every version is journaled in `wj_results` before sending so versions
//!   survive crashes and content keeps its number.

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use sha2::Digest as _;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::Worker;
use super::safe_fs;
use crate::execution::ids::{AttemptRef, ControlId, Digest, GitOid};
use crate::execution::spec::ResultSpec;
use crate::execution::wire::{EventBody, FileRef, Lane, Stream, StreamCursor};
use crate::execution::workspace::ReturnBundle;

/// How often the result watcher polls active attempts (§26.6).
pub const POLL_EVERY: Duration = Duration::from_secs(2);

/// Delay between the two reads of a stable check (§26.6, M4r1-S16).
pub const STABLE_WAIT: Duration = Duration::from_secs(2);

/// `wj_meta` key prefix for active result watch specs so they survive restarts.
pub const WATCH_PREFIX: &str = "results.";

/// Maximum size of a single uploaded result file (contract default: 25 MiB, r5-Nit).
pub const MAX_RESULT_FILE_BYTES: u64 = crate::artifacts::MAX as u64;

/// Maximum size of a result marker file (1 MiB, r5-Nit).
pub const MAX_MARKER_BYTES: u64 = 1024 * 1024;

#[derive(Default)]
struct ResultsState {
    finished: HashSet<AttemptRef>,
    awaiting_ack: HashMap<(ControlId, AttemptRef), u64>,
    /// One pinned workspace root fd per live attempt, opened at Prepare time so
    /// result polls never reopen the workspace root by path (r5-SF3).
    roots: HashMap<AttemptRef, Arc<safe_fs::Root>>,
}

/// Lock-free leaf tracking attempts whose final embedded result check and
/// checkpoint cut finished AND were admitted (acked) by the control plane
/// (§26.6, §8.1, r1-SF7).
#[derive(Clone, Default)]
pub struct Results(Arc<Mutex<ResultsState>>);

impl Results {
    pub fn mark_finished(&self, attempt: AttemptRef) {
        let mut st = self.0.lock().unwrap_or_else(|e| e.into_inner());
        st.awaiting_ack.retain(|(_, a), _| *a != attempt);
        st.finished.insert(attempt);
    }

    /// Record that `(control, attempt)` has finished its final pass and is
    /// waiting for the control plane to acknowledge (admit) through `seq`
    /// before releasing A19t (r1-SF7).
    pub fn mark_awaiting_ack(&self, control: ControlId, attempt: AttemptRef, seq: u64) {
        let mut st = self.0.lock().unwrap_or_else(|e| e.into_inner());
        st.finished.remove(&attempt);
        let cur = st.awaiting_ack.entry((control, attempt)).or_insert(seq);
        if seq > *cur {
            *cur = seq;
        }
    }

    /// Advance any awaiting attempts whose events the control plane just
    /// acknowledged (admitted) in `Welcome.acks` or `ExchangeResponse.acks` (r1-SF7).
    pub fn on_acks(&self, control: ControlId, acks: &[StreamCursor]) {
        if acks.is_empty() {
            return;
        }
        let mut st = self.0.lock().unwrap_or_else(|e| e.into_inner());
        for ack in acks {
            if let Stream::Attempt { attempt } = ack.stream
                && let Some(&need) = st.awaiting_ack.get(&(control, attempt))
                && ack.seq >= need
            {
                st.awaiting_ack.remove(&(control, attempt));
                st.finished.insert(attempt);
            }
        }
    }

    pub fn finished(&self, attempt: AttemptRef) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).finished.contains(&attempt)
    }

    /// Open and pin the workspace root fd for `attempt` without following a
    /// symlink at the root component (r5-SF3).
    pub fn pin_root(&self, attempt: AttemptRef, cwd: &Path) -> Option<Arc<safe_fs::Root>> {
        let root = Arc::new(safe_fs::Root::open(cwd).ok()?);
        self.0.lock().unwrap_or_else(|e| e.into_inner()).roots.insert(attempt, root.clone());
        Some(root)
    }

    /// Return the already-pinned workspace root fd for `attempt`, if any.
    pub fn root(&self, attempt: AttemptRef) -> Option<Arc<safe_fs::Root>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).roots.get(&attempt).cloned()
    }

    /// Release the pinned workspace root fd for `attempt`.
    pub fn unpin_root(&self, attempt: AttemptRef) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).roots.remove(&attempt);
    }

    pub fn forget(&self, attempt: AttemptRef) {
        let mut st = self.0.lock().unwrap_or_else(|e| e.into_inner());
        st.finished.remove(&attempt);
        st.awaiting_ack.retain(|(_, a), _| *a != attempt);
        st.roots.remove(&attempt);
    }
}

/// Mark `(control, attempt)` finished once all its journaled events on
/// `Stream::Attempt { attempt }` have been acknowledged (admitted) by `control`
/// (r1-SF7). If none are unacked, marks finished immediately.
pub fn finish_when_acked(worker: &Worker, control: ControlId, attempt: AttemptRef) {
    let stream = Stream::Attempt { attempt };
    let max_unacked = worker.journal(|j| j.unacked(control)).ok().and_then(|evs| evs.into_iter().filter(|e| e.stream == stream).map(|e| e.seq).max());
    match max_unacked {
        Some(seq) => worker.results.mark_awaiting_ack(control, attempt, seq),
        None => worker.results.mark_finished(attempt),
    }
}

/// Persisted result watch specification for one attempt (`wj_meta`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WatchSpec {
    pub control: ControlId,
    pub attempt: AttemptRef,
    pub cwd: String,
    pub docket: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<GitOid>,
    pub specs: Vec<ResultSpec>,
}

pub fn watch_key(control: ControlId, attempt: AttemptRef) -> String {
    format!("{WATCH_PREFIX}{control}.{attempt}")
}

/// One stable snapshot of a result's marker and files.
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub marker: String,
    pub files: Vec<(String, Vec<u8>, Digest)>,
}

fn read_once_root(root: &safe_fs::Root, spec: &ResultSpec) -> Result<Option<Snapshot>> {
    let Ok(marker_bytes) = root.read_regular_file(&spec.marker.file, Some(MAX_MARKER_BYTES), true) else {
        return Ok(None);
    };
    let Ok(marker_text) = String::from_utf8(marker_bytes) else {
        return Ok(None);
    };
    let first = marker_text.lines().next().unwrap_or_default().trim().to_string();
    if !first.starts_with(&spec.marker.prefix) {
        return Ok(None);
    }
    let mut files = Vec::with_capacity(spec.files.len());
    for f in &spec.files {
        let Ok(bytes) = root.read_regular_file(f, Some(MAX_RESULT_FILE_BYTES), true) else {
            return Ok(None);
        };
        let d = Digest::of(&bytes);
        files.push((f.clone(), bytes, d));
    }
    Ok(Some(Snapshot { marker: first, files }))
}

/// §26.6 stable read against a pinned [`safe_fs::Root`] (r5-SF3): read the marker
/// and every file, wait `delay`, then read them again through the same root fd.
pub async fn stable_read_root(root: &safe_fs::Root, spec: &ResultSpec, delay: Duration) -> Result<Option<Snapshot>> {
    let Some(first) = read_once_root(root, spec)? else {
        return Ok(None);
    };
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    let Some(second) = read_once_root(root, spec)? else {
        return Ok(None);
    };
    if first.marker != second.marker || first.files.len() != second.files.len() {
        return Ok(None);
    }
    for (a, b) in first.files.iter().zip(second.files.iter()) {
        if a.0 != b.0 || a.1.len() != b.1.len() || a.2 != b.2 {
            return Ok(None);
        }
    }
    Ok(Some(second))
}

/// §26.6 stable read (M4r1-S16): opens `cwd` via `safe_fs::Root::open` (refusing
/// a symlinked root) and performs [`stable_read_root`].
pub async fn stable_read(cwd: &Path, spec: &ResultSpec, delay: Duration) -> Result<Option<Snapshot>> {
    let Ok(root) = safe_fs::Root::open(cwd) else {
        return Ok(None);
    };
    stable_read_root(&root, spec, delay).await
}

/// Compute the deterministic combined digest stored in `wj_results.digest`
/// over the marker, file digests (in path order), and optional bundle digest.
pub fn snapshot_digest(marker: &str, files: &[FileRef], bundle: Option<&ReturnBundle>) -> String {
    let mut sorted: Vec<(&str, &str)> = files.iter().map(|f| (f.path.as_str(), f.digest.as_str())).collect();
    sorted.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    let mut h = sha2::Sha256::new();
    h.update(b"wh-result/v1\n");
    h.update(marker.as_bytes());
    h.update(b"\n");
    for (p, d) in sorted {
        h.update(p.as_bytes());
        h.update(b" ");
        h.update(d.as_bytes());
        h.update(b"\n");
    }
    if let Some(b) = bundle {
        h.update(b"bundle ");
        h.update(b.digest.as_str().as_bytes());
        h.update(b"\n");
    }
    crate::record::hex::encode(&h.finalize())
}

/// Check every `ResultSpec` in `watch`, stably read any ready marker, upload its
/// files (and optional `ReturnBundle`), record the version in `wj_results`, and
/// journal `EventBody::ResultReady` (gated by `results.v1`, V19).
/// Returns how many new result versions were journaled.
pub async fn check_attempt(worker: &Worker, watch: &WatchSpec, stable_wait: Duration) -> Result<usize> {
    let cwd = PathBuf::from(&watch.cwd);
    let Some(root) = worker.results.root(watch.attempt).or_else(|| worker.results.pin_root(watch.attempt, &cwd)) else {
        return Ok(0);
    };
    let mut sent = 0usize;
    for spec in &watch.specs {
        let Some(snap) = stable_read_root(&root, spec, stable_wait).await? else {
            continue;
        };
        let file_refs: Vec<FileRef> = snap.files.iter().map(|(p, b, d)| FileRef { path: p.clone(), digest: d.clone(), bytes: b.len() as u64 }).collect();

        // Cut return bundle if requested (`spec.bundle`).
        let bundle_pair = if spec.bundle {
            let wt = cwd.clone();
            let git = worker.settings.workspace.git.clone();
            let env = worker.settings.workspace.env.clone();
            let base = watch.base.clone();
            let ref_name = format!("refs/heads/wh/{}", watch.docket);
            let (tip, bytes, refs) = tokio::task::spawn_blocking(move || -> Result<_> {
                let tip_s = crate::control::bundles::run_git(&git, &env, &wt, &["rev-parse", "HEAD"])?;
                let tip = GitOid::parse(tip_s.trim()).map_err(|e| anyhow!("invalid HEAD: {e}"))?;
                let (bytes, refs, _) = crate::control::bundles::cut_bundle(&wt, &git, &env, base.as_ref(), &tip, false, &ref_name)?;
                Ok((tip, bytes, refs))
            })
            .await
            .context("result bundle task failed")??;
            let digest = Digest::of(&bytes);
            let rb = ReturnBundle { digest, bytes: bytes.len() as u64, base: watch.base.clone().unwrap_or(tip), refs };
            Some((rb, bytes))
        } else {
            None
        };

        let combined = snapshot_digest(&snap.marker, &file_refs, bundle_pair.as_ref().map(|(rb, _)| rb));
        let (version, already_sent) = worker.tx(|t| t.record_result(watch.control, watch.attempt, &spec.name, &combined))?;
        if already_sent {
            continue;
        }

        // Upload blobs (`purpose=result` and optional `purpose=return_bundle`).
        for (_, bytes, _) in &snap.files {
            worker.put_blob(watch.control, watch.attempt, "result", bytes).await?;
        }
        if let Some((_, ref b_bytes)) = bundle_pair {
            worker.put_blob(watch.control, watch.attempt, "return_bundle", b_bytes).await?;
        }

        // V19: journal `ResultReady` only when the control plane negotiated `results.v1`.
        let supports = worker.control_supports(watch.control, "results.v1");
        if !supports {
            continue;
        }
        let body = EventBody::ResultReady { name: spec.name.clone(), version, marker: snap.marker.clone(), files: file_refs, bundle: bundle_pair.map(|(rb, _)| rb) };
        worker.tx(|t| {
            t.event(watch.control, &Stream::Attempt { attempt: watch.attempt }, Lane::Run, &body)?;
            t.mark_result_sent(watch.control, watch.attempt, &spec.name, version)?;
            Ok(())
        })?;
        worker.events.notify_waiters();
        sent += 1;
    }
    Ok(sent)
}

/// Load a watch spec for `(control, attempt)` from `wj_meta`.
pub fn load_watch(worker: &Worker, control: ControlId, attempt: AttemptRef) -> Result<Option<WatchSpec>> {
    let key = watch_key(control, attempt);
    let raw = worker.journal(|j| j.meta(&key))?;
    Ok(raw.and_then(|s| serde_json::from_str(&s).ok()))
}

/// Save a watch spec in `wj_meta` and pin its workspace root fd if not yet pinned (r5-SF3).
pub fn save_watch(worker: &Worker, watch: &WatchSpec) -> Result<()> {
    if worker.results.root(watch.attempt).is_none() {
        let _ = worker.results.pin_root(watch.attempt, Path::new(&watch.cwd));
    }
    let key = watch_key(watch.control, watch.attempt);
    let raw = serde_json::to_string(watch)?;
    worker.journal(|j| j.set_meta(&key, &raw))
}

/// Remove a watch spec from `wj_meta` and release its pinned workspace root fd.
pub fn forget_watch(worker: &Worker, control: ControlId, attempt: AttemptRef) -> Result<()> {
    worker.results.unpin_root(attempt);
    let key = watch_key(control, attempt);
    worker.journal(|j| j.forget_meta(&key)).map(|_| ())
}

/// Run the final result check for `(control, attempt)` and arm `Results` to
/// mark finished once all journaled events are admitted/acked (§26.6, r1-SF7).
pub async fn final_check(worker: &Worker, control: ControlId, attempt: AttemptRef, stable_wait: Duration) -> Result<usize> {
    let n = if let Some(w) = load_watch(worker, control, attempt)? { check_attempt(worker, &w, stable_wait).await? } else { 0 };
    finish_when_acked(worker, control, attempt);
    Ok(n)
}

/// Whether an embedded attempt's pane is gone and past fresh startup grace.
fn embedded_pane_gone(worker: &Worker, control: ControlId, attempt: AttemptRef) -> bool {
    !worker.is_remote(control)
        && worker
            .read(|t| t.launches_of(control, attempt))
            .ok()
            .and_then(|ls| ls.into_iter().filter(|l| l.void.is_none()).max_by_key(|l| l.spawn))
            .and_then(|l| l.block().map(str::to_string))
            .is_some_and(|block| matches!(worker.observe.pane(&block), super::observe::Seen::Gone) && !worker.fresh(&block))
}

/// Background poller: checks every watched attempt concurrently every 2 s while
/// it runs (r1-SF7), and for embedded attempts (results or writable builders,
/// r1-SF2) whose pane disappeared runs one final check + checkpoint cut and
/// arms `Results` to release A19t once the control plane acknowledges admission.
pub async fn run(worker: Worker) {
    loop {
        tokio::time::sleep(POLL_EVERY).await;
        let entries = match worker.journal(|j| j.metas(WATCH_PREFIX)) {
            Ok(e) => e,
            Err(_) => continue,
        };
        let mut seen_attempts: HashSet<(ControlId, AttemptRef)> = HashSet::new();
        let mut set = tokio::task::JoinSet::new();
        for (key, raw) in entries {
            let Ok(watch) = serde_json::from_str::<WatchSpec>(&raw) else {
                let _ = worker.journal(|j| j.forget_meta(&key));
                continue;
            };
            seen_attempts.insert((watch.control, watch.attempt));
            let w = worker.clone();
            set.spawn(async move {
                let live = w
                    .read(|t| Ok(t.reservation_of(watch.control, watch.attempt)?.is_some_and(|r| matches!(r.state, crate::execution::journal::ReservationState::Launched))))
                    .unwrap_or(false);
                if !live {
                    let _ = check_attempt(&w, &watch, Duration::ZERO).await;
                    if !w.is_remote(watch.control) {
                        let _ = w.cut_attempt_checkpoint(watch.control, watch.attempt).await;
                    }
                    finish_when_acked(&w, watch.control, watch.attempt);
                    w.results.unpin_root(watch.attempt);
                    let _ = w.journal(|j| j.forget_meta(&key));
                    return;
                }
                if let Err(e) = check_attempt(&w, &watch, STABLE_WAIT).await {
                    say!("worker: checking results for {}: {e:#}", watch.attempt);
                }
                if embedded_pane_gone(&w, watch.control, watch.attempt) {
                    let _ = check_attempt(&w, &watch, Duration::ZERO).await;
                    let _ = w.cut_attempt_checkpoint(watch.control, watch.attempt).await;
                    finish_when_acked(&w, watch.control, watch.attempt);
                }
            });
        }
        // Embedded writable-lineage builders without `policy.results` still cut
        // a checkpoint at their end so A19t's embedded receipt names it (r1-SF2).
        if let Ok(metas) = worker.all_workspace_metas() {
            for (control, attempt, meta) in metas {
                if worker.is_remote(control) || meta.mode != crate::execution::spec::IsolationMode::Writable || seen_attempts.contains(&(control, attempt)) {
                    continue;
                }
                let live = worker
                    .read(|t| Ok(t.reservation_of(control, attempt)?.is_some_and(|r| matches!(r.state, crate::execution::journal::ReservationState::Launched))))
                    .unwrap_or(false);
                if live && embedded_pane_gone(&worker, control, attempt) {
                    let w = worker.clone();
                    set.spawn(async move {
                        let _ = w.cut_attempt_checkpoint(control, attempt).await;
                        finish_when_acked(&w, control, attempt);
                    });
                }
            }
        }
        while set.join_next().await.is_some() {}
    }
}
