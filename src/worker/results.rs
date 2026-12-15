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
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::Worker;
use super::checkpoint::safe_rel_path;
use crate::execution::ids::{AttemptRef, ControlId, Digest, GitOid};
use crate::execution::spec::ResultSpec;
use crate::execution::wire::{EventBody, FileRef, Lane, Stream};
use crate::execution::workspace::ReturnBundle;

/// How often the result watcher polls active attempts (§26.6).
pub const POLL_EVERY: Duration = Duration::from_secs(2);

/// Delay between the two reads of a stable check (§26.6, M4r1-S16).
pub const STABLE_WAIT: Duration = Duration::from_secs(2);

/// `wj_meta` key prefix for active result watch specs so they survive restarts.
pub const WATCH_PREFIX: &str = "results.";

/// Lock-free leaf tracking attempts whose final embedded result check finished
/// after their pane disappeared (§26.6, §8.1).
#[derive(Clone, Default)]
pub struct Results(Arc<Mutex<HashSet<AttemptRef>>>);

impl Results {
    pub fn mark_finished(&self, attempt: AttemptRef) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).insert(attempt);
    }

    pub fn finished(&self, attempt: AttemptRef) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).contains(&attempt)
    }

    pub fn forget(&self, attempt: AttemptRef) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).remove(&attempt);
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

fn read_once(cwd: &Path, spec: &ResultSpec) -> Result<Option<Snapshot>> {
    let marker_rel = safe_rel_path(&spec.marker.file)?;
    let marker_path = cwd.join(&marker_rel);
    let Ok(marker_text) = std::fs::read_to_string(&marker_path) else {
        return Ok(None);
    };
    let first = marker_text.lines().next().unwrap_or_default().trim().to_string();
    if !first.starts_with(&spec.marker.prefix) {
        return Ok(None);
    }
    let mut files = Vec::with_capacity(spec.files.len());
    for f in &spec.files {
        let rel = safe_rel_path(f)?;
        let full = cwd.join(&rel);
        let Ok(bytes) = std::fs::read(&full) else {
            return Ok(None);
        };
        let d = Digest::of(&bytes);
        files.push((f.clone(), bytes, d));
    }
    Ok(Some(Snapshot { marker: first, files }))
}

/// §26.6 stable read (M4r1-S16): read the marker and every file, wait `delay`,
/// then read them again. Returns `Some` only when the marker's first line and
/// every file's size and digest match both reads.
pub async fn stable_read(cwd: &Path, spec: &ResultSpec, delay: Duration) -> Result<Option<Snapshot>> {
    let Some(first) = read_once(cwd, spec)? else {
        return Ok(None);
    };
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    let Some(second) = read_once(cwd, spec)? else {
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
    if !cwd.is_dir() {
        return Ok(0);
    }
    let mut sent = 0usize;
    for spec in &watch.specs {
        let Some(snap) = stable_read(&cwd, spec, stable_wait).await? else {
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

/// Save a watch spec in `wj_meta`.
pub fn save_watch(worker: &Worker, watch: &WatchSpec) -> Result<()> {
    let key = watch_key(watch.control, watch.attempt);
    let raw = serde_json::to_string(watch)?;
    worker.journal(|j| j.set_meta(&key, &raw))
}

/// Remove a watch spec from `wj_meta`.
pub fn forget_watch(worker: &Worker, control: ControlId, attempt: AttemptRef) -> Result<()> {
    let key = watch_key(control, attempt);
    worker.journal(|j| j.forget_meta(&key)).map(|_| ())
}

/// Run the final result check for `(control, attempt)` and mark it finished in
/// [`Results`] so an embedded A19t release can proceed immediately (§26.6).
pub async fn final_check(worker: &Worker, control: ControlId, attempt: AttemptRef, stable_wait: Duration) -> Result<usize> {
    let n = if let Some(w) = load_watch(worker, control, attempt)? { check_attempt(worker, &w, stable_wait).await? } else { 0 };
    worker.results.mark_finished(attempt);
    Ok(n)
}

/// Background poller: checks every watched attempt every 2 s while it runs,
/// and for embedded attempts whose pane disappeared runs one final check and
/// sets `worker.results.mark_finished(attempt)` (§26.6).
pub async fn run(worker: Worker) {
    loop {
        tokio::time::sleep(POLL_EVERY).await;
        let entries = match worker.journal(|j| j.metas(WATCH_PREFIX)) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for (key, raw) in entries {
            let Ok(watch) = serde_json::from_str::<WatchSpec>(&raw) else {
                let _ = worker.journal(|j| j.forget_meta(&key));
                continue;
            };
            let live = worker
                .read(|t| Ok(t.reservation_of(watch.control, watch.attempt)?.is_some_and(|r| matches!(r.state, crate::execution::journal::ReservationState::Launched))))
                .unwrap_or(false);
            if !live {
                let _ = check_attempt(&worker, &watch, Duration::ZERO).await;
                worker.results.mark_finished(watch.attempt);
                let _ = worker.journal(|j| j.forget_meta(&key));
                continue;
            }
            if let Err(e) = check_attempt(&worker, &watch, STABLE_WAIT).await {
                say!("worker: checking results for {}: {e:#}", watch.attempt);
            }
            // Embedded pane gone: run final check and signal A19t immediately.
            if !worker.is_remote(watch.control)
                && let Ok(launches) = worker.read(|t| t.launches_of(watch.control, watch.attempt))
                && let Some(l) = launches.into_iter().filter(|l| l.void.is_none()).max_by_key(|l| l.spawn)
                && let Some(block) = l.block()
                && matches!(worker.observe.pane(block), super::observe::Seen::Gone)
                && !worker.fresh(block)
            {
                let _ = check_attempt(&worker, &watch, Duration::ZERO).await;
                worker.results.mark_finished(watch.attempt);
            }
        }
    }
}
