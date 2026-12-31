//! Control-plane checkpoint admission, verification and blob GC
//! for writable lineages.
//!
//! - [`take`] admits `EventBody::CheckpointReady` into `exec_checkpoints` as
//!   `pending`.
//! - [`verify`] runs off the hub lock: checks every blob's presence, digest
//!   and size; fetches the bundle into the control plane's own clone and checks
//!   `tip` descends from `base`; checks out a scratch worktree at `tip`,
//!   applies the tar, deletions and exclusions, and recomputes the checkpoint's
//!   `tree_digest`. Under the lock, marks `verified` and advances
//!   `exec_lineages.checkpoint` only for the current generation and a creator
//!   that is `last_writer` or has a higher `lineage_seq`.
//! - [`pinned_blobs`] and [`gc_blobs`] ensure blob GC always preserves every
//!   lineage's current checkpoint manifest and its referenced blobs.

use anyhow::{Context, Result, anyhow};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::BTreeSet;
use std::path::PathBuf;

use super::admit::Disposition;
use super::bundles::{self, Settings};
use super::store as cs;
use crate::execution::codes::ReasonCode;
use crate::execution::ids::{AttemptRef, Digest, GitOid, RunId, WorkerId};
use crate::execution::workspace::{CHECKPOINT_VERSION, Checkpoint};
use crate::hub::Shared;
use crate::store::Tx;

/// Outcome of [`verify`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerifyOutcome {
    /// Verified; `pointer_moved` is true when `exec_lineages.checkpoint` moved to it.
    Verified { pointer_moved: bool },
    /// Refused with its reason (`checkpoint_incomplete` or `checkpoint_mismatch`).
    Refused(ReasonCode),
    /// No such checkpoint row (or already settled).
    Skipped,
}

/// Admit `EventBody::CheckpointReady { checkpoint }` in `admit::batch`'s
/// transaction. Inserts a `pending` row in `exec_checkpoints`
/// only when the attempt's workspace key names `:writable:<cp.lineage>`,
/// `cp.repo` equals the lineage's repo, and `cp.generation` equals the
/// lineage's current generation; otherwise stores the event `late` and never
/// runs hub scratch verification for it.
pub fn take(tx: &mut Tx<'_>, worker: WorkerId, attempt: AttemptRef, digest: &Digest, at: &str) -> Result<(Disposition, Option<ReasonCode>)> {
    let c = tx.conn();
    let Some(a) = cs::attempt(c, attempt)? else {
        return Ok((Disposition::Refused, Some(ReasonCode::Other)));
    };
    if a.worker_id != Some(worker) {
        return Ok((Disposition::Refused, Some(ReasonCode::IdentityConflict)));
    }
    let Some((size, raw)) = c.query_row("SELECT size, bytes FROM blobs WHERE digest = ?1", [digest.hex()], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))).optional()?
    else {
        return Ok((Disposition::Refused, Some(ReasonCode::CheckpointIncomplete)));
    };
    if size < 0 || raw.len() as i64 != size {
        return Ok((Disposition::Refused, Some(ReasonCode::CheckpointIncomplete)));
    }
    let Ok(cp) = serde_json::from_slice::<Checkpoint>(&raw) else {
        return Ok((Disposition::Refused, Some(ReasonCode::CheckpointIncomplete)));
    };
    if cp.v != CHECKPOINT_VERSION || cp.creator != attempt || cp.worker != worker {
        return Ok((Disposition::Refused, Some(ReasonCode::IdentityConflict)));
    }
    // Tie the checkpoint to the attempt's own lineage, repo, and current generation.
    let Some((lin_repo, lin_gen)): Option<(String, u32)> =
        c.query_row("SELECT repo, generation FROM exec_lineages WHERE lineage = ?1", [&cp.lineage], |r| Ok((r.get(0)?, r.get(1)?))).optional()?
    else {
        return Ok((Disposition::Late, None));
    };
    let expected_key = format!("git:{lin_repo}:writable:{}", cp.lineage);
    if a.workspace_key.as_deref() != Some(expected_key.as_str()) || cp.repo != lin_repo || cp.generation != lin_gen {
        return Ok((Disposition::Late, None));
    }
    c.execute(
        "INSERT OR IGNORE INTO exec_checkpoints (digest, lineage, generation, run_id, n, worker_id, tip, tree, files, state, reason, at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'pending', NULL, ?10)",
        params![
            digest.as_str(),
            cp.lineage,
            cp.generation,
            attempt.run.hex(),
            attempt.n,
            worker.hex(),
            cp.tip.as_str(),
            cp.tree.as_str(),
            cp.files.as_ref().map(Digest::as_str),
            at,
        ],
    )?;
    Ok((Disposition::Admitted, None))
}

/// Verify a `pending` checkpoint off the hub lock.
pub async fn verify(shared: &Shared, digest: &Digest) -> Result<VerifyOutcome> {
    let settings = bundles::current_settings();
    verify_with(shared, &settings, digest).await
}

/// `verify` with explicit clone [`Settings`]. Large blob reads and SHA-256
/// hashes run off the hub lock via [`Store::readers`].
pub async fn verify_with(shared: &Shared, settings: &Settings, digest: &Digest) -> Result<VerifyOutcome> {
    type MemBlobs = (Vec<u8>, Vec<u8>, Option<Vec<u8>>);
    enum Precheck {
        Skip,
        Refuse(ReasonCode),
        Ready(std::sync::Arc<crate::store::Readers>, (String, String, u32, AttemptRef), Option<MemBlobs>),
    }
    // Step 1a: quick metadata check under the lock (no large reads or hashes).
    // Never call `mark_refused` while holding `shared.lock()`!
    let pre = {
        let core = shared.lock();
        let c = core.store.conn();
        type Row = (String, String, u32, String, u32);
        let row: Option<Row> = c
            .query_row("SELECT state, lineage, generation, run_id, n FROM exec_checkpoints WHERE digest = ?1", [digest.as_str()], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .optional()?;
        match row {
            None => Precheck::Skip,
            Some((state, ..)) if state != "pending" => Precheck::Skip,
            Some((_, row_lin, row_gen, run_s, n)) => {
                let Ok(run_id) = RunId::parse(&run_s) else {
                    drop(core);
                    return mark_refused(shared, digest, ReasonCode::IdentityConflict);
                };
                let creator = AttemptRef { run: run_id, n };
                let lin_row: Option<(String, u32)> =
                    c.query_row("SELECT repo, generation FROM exec_lineages WHERE lineage = ?1", [&row_lin], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
                match lin_row {
                    None => Precheck::Refuse(ReasonCode::IdentityConflict),
                    Some((lin_repo, lin_gen)) if row_gen != lin_gen || !attempt_matches_lineage(c, creator, &lin_repo, &row_lin)? => Precheck::Refuse(ReasonCode::IdentityConflict),
                    Some((lin_repo, lin_gen)) => {
                        let readers = core.store.readers();
                        // In-memory test stores have no file for `Readers` to open; read the
                        // raw blob bytes without hashing so hashing still runs off-lock.
                        if readers.read(|_| Ok(())).ok().flatten().is_none() {
                            let loaded = (|| -> Option<MemBlobs> {
                                let cp_bytes = core.store.blob(digest.hex()).ok()??;
                                let cp = serde_json::from_slice::<Checkpoint>(&cp_bytes).ok()?;
                                let bundle_bytes = core.store.blob(cp.bundle.digest.hex()).ok()??;
                                let tar_bytes = match &cp.files {
                                    Some(fd) => Some(core.store.blob(fd.hex()).ok()??),
                                    None => None,
                                };
                                Some((cp_bytes, bundle_bytes, tar_bytes))
                            })();
                            match loaded {
                                Some(mem) => Precheck::Ready(readers, (row_lin, lin_repo, lin_gen, creator), Some(mem)),
                                None => Precheck::Refuse(ReasonCode::CheckpointIncomplete),
                            }
                        } else {
                            Precheck::Ready(readers, (row_lin, lin_repo, lin_gen, creator), None)
                        }
                    }
                }
            }
        }
    };
    let (readers, lin_meta, mem_fallback) = match pre {
        Precheck::Skip => return Ok(VerifyOutcome::Skipped),
        Precheck::Refuse(reason) => return mark_refused(shared, digest, reason),
        Precheck::Ready(r, l, m) => (r, l, m),
    };

    let settings = settings.clone();
    let digest_c = digest.clone();
    let digest_hex = digest.hex().to_string();

    // Steps 1b, 2 & 3: off the lock, read blobs via `Readers` (when file-backed),
    // verify all SHA-256 digests, verify bundle in control plane's clone, and
    // recompute the restored tree in `<WH_STATE>/checkpoints/<digest>`.
    let checked = tokio::task::spawn_blocking(move || -> std::result::Result<Checkpoint, ReasonCode> {
        let (row_lin, lin_repo, lin_gen, creator) = lin_meta;
        let (cp_bytes, bundle_bytes, tar_bytes) = match mem_fallback {
            Some(v) => v,
            None => {
                type LoadedBlobs = (Vec<u8>, Vec<u8>, Option<Vec<u8>>);
                let read_res = readers.read(|rc| -> Result<Option<LoadedBlobs>> {
                    let Some(cp_bytes) = rc.query_row("SELECT bytes FROM blobs WHERE digest = ?1", [digest_c.hex()], |r| r.get::<_, Vec<u8>>(0)).optional()? else {
                        return Ok(None);
                    };
                    let Ok(cp) = serde_json::from_slice::<Checkpoint>(&cp_bytes) else {
                        return Ok(None);
                    };
                    let Some(bundle_bytes) = rc.query_row("SELECT bytes FROM blobs WHERE digest = ?1", [cp.bundle.digest.hex()], |r| r.get::<_, Vec<u8>>(0)).optional()? else {
                        return Ok(None);
                    };
                    let tar_bytes = match &cp.files {
                        Some(fd) => {
                            let Some(b) = rc.query_row("SELECT bytes FROM blobs WHERE digest = ?1", [fd.hex()], |r| r.get::<_, Vec<u8>>(0)).optional()? else {
                                return Ok(None);
                            };
                            Some(b)
                        }
                        None => None,
                    };
                    Ok(Some((cp_bytes, bundle_bytes, tar_bytes)))
                });
                match read_res {
                    Ok(Some(Some(v))) => v,
                    _ => return Err(ReasonCode::CheckpointIncomplete),
                }
            }
        };
        if Digest::of(&cp_bytes) != digest_c {
            return Err(ReasonCode::CheckpointIncomplete);
        }
        let Ok(cp) = serde_json::from_slice::<Checkpoint>(&cp_bytes) else {
            return Err(ReasonCode::CheckpointIncomplete);
        };
        if cp.lineage != row_lin || cp.repo != lin_repo || cp.generation != lin_gen || cp.creator != creator {
            return Err(ReasonCode::IdentityConflict);
        }
        if bundle_bytes.len() as u64 != cp.bundle.bytes || Digest::of(&bundle_bytes) != cp.bundle.digest {
            return Err(ReasonCode::CheckpointIncomplete);
        }
        if let (Some(fd), Some(tb)) = (&cp.files, &tar_bytes)
            && Digest::of(tb) != *fd
        {
            return Err(ReasonCode::CheckpointIncomplete);
        }
        verify_git_and_tree(&settings, &digest_hex, &cp, &bundle_bytes, tar_bytes.as_deref())?;
        Ok(cp)
    })
    .await
    .context("checkpoint verify task failed")?;

    let cp = match checked {
        Ok(cp) => cp,
        Err(reason) => return mark_refused(shared, digest, reason),
    };

    // Step 4: under the lock, mark verified and conditionally move the lineage pointer
    // (lifting a step-2 park if the home worker is online).
    let mut core = shared.lock();
    let at = core.clock.wall();
    let workers = core.workers.clone();
    let stale_ms = u64::from(crate::execution::wire::Tuning::default().stale_after_ms);
    let pointer_moved = core.store.write(|tx| {
        let c = tx.conn();
        c.execute("UPDATE exec_checkpoints SET state = 'verified', reason = NULL WHERE digest = ?1", [digest.as_str()])?;
        advance_pointer(c, &cp, digest, &at, |c, w| {
            let Ok(Some(wr)) = cs::worker(c, w) else { return false };
            if wr.state != "active" {
                return false;
            }
            if wr.kind == "embedded" {
                return true;
            }
            workers.registered(w) && (workers.since(w).as_millis() as u64) < stale_ms
        })
    })?;
    if pointer_moved {
        core.runs.wake();
    }
    Ok(VerifyOutcome::Verified { pointer_moved })
}

/// Verify all currently `pending` checkpoints in `exec_checkpoints`.
pub async fn verify_pending(shared: &Shared) -> Result<Vec<(Digest, VerifyOutcome)>> {
    let settings = bundles::current_settings();
    verify_pending_with(shared, &settings).await
}

/// `verify_pending` with explicit clone [`Settings`].
pub async fn verify_pending_with(shared: &Shared, settings: &Settings) -> Result<Vec<(Digest, VerifyOutcome)>> {
    let pending: Vec<Digest> = {
        let core = shared.lock();
        let mut st = core.store.conn().prepare("SELECT digest FROM exec_checkpoints WHERE state = 'pending' ORDER BY at, digest")?;
        let raw: Vec<String> = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        raw.into_iter().filter_map(|s| Digest::parse(&s).ok()).collect()
    };
    let mut out = Vec::new();
    for d in pending {
        let res = verify_with(shared, settings, &d).await?;
        out.push((d, res));
    }
    Ok(out)
}

fn mark_refused(shared: &Shared, digest: &Digest, reason: ReasonCode) -> Result<VerifyOutcome> {
    let mut core = shared.lock();
    core.store.write(|tx| {
        tx.conn().execute("UPDATE exec_checkpoints SET state = 'refused', reason = ?2 WHERE digest = ?1", params![digest.as_str(), cs::word(&reason)])?;
        Ok(())
    })?;
    Ok(VerifyOutcome::Refused(reason))
}

/// Off-lock verification: fetch bundle into control-plane clone, verify tip &
/// ancestry, apply tar/deletes/exclusions in a scratch worktree, recompute tree.
fn verify_git_and_tree(settings: &Settings, digest_hex: &str, cp: &Checkpoint, bundle_bytes: &[u8], tar_bytes: Option<&[u8]>) -> std::result::Result<(), ReasonCode> {
    let state_dir = crate::paths::state_dir();
    let clone = match settings.resolve_clone(&cp.repo) {
        Some(c) => c,
        None if settings.clones.is_none() => {
            let env = bundles::default_mirror_git_env(&state_dir, &settings.env);
            match bundles::ensure_mirror_sync(&state_dir, &cp.repo, &env, false, &settings.git, settings.network_timeout) {
                Ok(m) => m,
                Err(e) => {
                    say!("checkpoints: mirroring {} failed to verify {digest_hex}: {e:#}", cp.repo);
                    return Err(ReasonCode::CheckpointIncomplete);
                }
            }
        }
        None => {
            say!("checkpoints: no control-plane clone for {} to verify {digest_hex}", cp.repo);
            return Err(ReasonCode::CheckpointIncomplete);
        }
    };
    let lock = bundles::clone_lock(&clone);
    let _held = lock.lock().unwrap_or_else(|e| e.into_inner());

    // Step 3: scratch worktree under `<WH_STATE>/checkpoints/<digest>`
    // (cleaned up before returning). Use a unique subdir inside it if concurrent
    // verifications ever touch the same digest; in tests when `WH_STATE` isn't
    // overridden, keep it under `temp_dir` so live `~/.local/state/wheelhouse`
    // is never touched.
    let base_dir = if std::env::var_os("WH_STATE").is_some() {
        state_dir.join("checkpoints")
    } else if cfg!(test) {
        std::env::temp_dir().join("wh-test-checkpoints")
    } else {
        state_dir.join("checkpoints")
    };
    let tmp_dir = base_dir.join(digest_hex);
    if tmp_dir.exists() {
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
    if std::fs::create_dir_all(&tmp_dir).is_err() {
        return Err(ReasonCode::CheckpointIncomplete);
    }
    struct TempDirGuard(PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _tmp_guard = TempDirGuard(tmp_dir.clone());

    let bundle_file = tmp_dir.join("cp.bundle");
    if std::fs::write(&bundle_file, bundle_bytes).is_err() {
        return Err(ReasonCode::CheckpointIncomplete);
    }

    let Some((src_ref, _)) = cp.bundle.refs.iter().next() else {
        return Err(ReasonCode::CheckpointIncomplete);
    };
    let target_ref = format!("refs/wh/checkpoints/{digest_hex}");
    let refspec = format!("+{src_ref}:{target_ref}");
    let bundle_str = bundle_file.to_string_lossy().into_owned();

    // Always delete the temporary checkpoint ref on both success and failure
    // before releasing `clone_lock` so untrusted objects never stay pinned.
    struct DeleteCheckpointRef<'a> {
        git: &'a std::path::Path,
        env: &'a [(String, String)],
        clone: &'a std::path::Path,
        ref_name: &'a str,
    }
    impl Drop for DeleteCheckpointRef<'_> {
        fn drop(&mut self) {
            let _ = bundles::run_git(self.git, self.env, self.clone, &["update-ref", "-d", self.ref_name]);
        }
    }
    let _ref_guard = DeleteCheckpointRef { git: &settings.git, env: &settings.env, clone: &clone, ref_name: &target_ref };

    let is_headless_mirror = settings.clones.is_none() && bundles::is_mirror_dir(&state_dir, &cp.repo, &clone);
    let mut fetched_mirror = false;

    // `git fetch <bundle>` verifies the bundle against the clone's objects.
    // On a headless bare mirror lacking a prerequisite commit, fetch from origin once and retry.
    if let Err(e) = bundles::run_git(&settings.git, &settings.env, &clone, &["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", &bundle_str, &refspec]) {
        if is_headless_mirror {
            fetched_mirror = true;
            let env = bundles::default_mirror_git_env(&state_dir, &settings.env);
            if bundles::ensure_mirror_locked(&clone, &cp.repo, &env, true, &settings.git, settings.network_timeout).is_ok()
                && bundles::run_git(&settings.git, &settings.env, &clone, &["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", &bundle_str, &refspec]).is_ok()
            {
                // Retried cleanly after fetching missing mirror commits.
            } else {
                say!("checkpoints: bundle fetch failed for {digest_hex}: {e:#}");
                return Err(ReasonCode::CheckpointIncomplete);
            }
        } else {
            say!("checkpoints: bundle fetch failed for {digest_hex}: {e:#}");
            return Err(ReasonCode::CheckpointIncomplete);
        }
    }

    // Verify fetched ref equals `cp.tip` and descends from `cp.base`.
    let got_tip = bundles::run_git(&settings.git, &settings.env, &clone, &["rev-parse", &target_ref]).map(|s| s.trim().to_string()).unwrap_or_default();
    if got_tip != cp.tip.as_str() {
        say!("checkpoints: bundle tip {got_tip} != manifest tip {} for {digest_hex}", cp.tip);
        return Err(ReasonCode::CheckpointMismatch);
    }
    if bundles::run_git(&settings.git, &settings.env, &clone, &["merge-base", "--is-ancestor", cp.base.as_str(), cp.tip.as_str()]).is_err() {
        let retry_ok = if is_headless_mirror && !fetched_mirror {
            let env = bundles::default_mirror_git_env(&state_dir, &settings.env);
            bundles::ensure_mirror_locked(&clone, &cp.repo, &env, true, &settings.git, settings.network_timeout).is_ok()
                && bundles::run_git(&settings.git, &settings.env, &clone, &["merge-base", "--is-ancestor", cp.base.as_str(), cp.tip.as_str()]).is_ok()
        } else {
            false
        };
        if !retry_ok {
            say!("checkpoints: tip {} does not descend from base {} for {digest_hex}", cp.tip, cp.base);
            return Err(ReasonCode::CheckpointMismatch);
        }
    }

    // Scratch worktree at `cp.tip` to recompute tree digest (LFS smudge disabled).
    let wt: PathBuf = tmp_dir.join("wt");
    let wt_str = wt.to_string_lossy().into_owned();
    let checkout_env = no_lfs_env(&settings.env);
    let add = [
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "advice.detachedHead=false",
        "-c",
        "filter.lfs.process=",
        "-c",
        "filter.lfs.smudge=",
        "-c",
        "filter.lfs.required=false",
        "worktree",
        "add",
        "--quiet",
        "--detach",
        &wt_str,
        cp.tip.as_str(),
    ];
    if let Err(e) = bundles::run_git(&settings.git, &checkout_env, &clone, &add) {
        say!("checkpoints: scratch worktree failed for {digest_hex}: {e:#}");
        return Err(ReasonCode::CheckpointIncomplete);
    }

    let verified = crate::worker::checkpoint::apply_and_verify(&wt, cp, tar_bytes);

    // Clean up scratch worktree, temp dir, and checkpoint ref before releasing `clone_lock`.
    let _ = bundles::run_git(&settings.git, &settings.env, &clone, &["worktree", "remove", "-f", "-f", &wt_str]);
    drop(_tmp_guard);
    let _ = bundles::run_git(&settings.git, &settings.env, &clone, &["worktree", "prune"]);
    drop(_ref_guard);

    match verified {
        Ok(_) => Ok(()),
        Err(refusal) => {
            say!("checkpoints: tree verification failed for {digest_hex}: {}", refusal.detail);
            Err(refusal.reason)
        }
    }
}

/// The pointer rule: move `exec_lineages.checkpoint` only if:
/// - `cp.generation == lineage.generation`, AND
/// - `cp.creator` is `last_writer` OR its `exec_attempts.lineage_seq` is
///   strictly greater than the current pointer's creator's `lineage_seq` (and
///   not older than `last_writer`'s `lineage_seq`).
fn advance_pointer(c: &Connection, cp: &Checkpoint, digest: &Digest, at: &str, home_online: impl Fn(&Connection, WorkerId) -> bool) -> Result<bool> {
    type LinRow = (String, u32, String, Option<String>, Option<String>, Option<String>, Option<u32>);
    let Some((lin_repo, gen_now, lin_state, lin_worker_s, cur_cp, lw_run, lw_n)): Option<LinRow> = c
        .query_row("SELECT repo, generation, state, worker_id, checkpoint, last_writer_run, last_writer_n FROM exec_lineages WHERE lineage = ?1", [&cp.lineage], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))
        })
        .optional()?
    else {
        return Ok(false);
    };
    if lin_state == "ended" || cp.repo != lin_repo || cp.generation != gen_now || !attempt_matches_lineage(c, cp.creator, &lin_repo, &cp.lineage)? {
        return Ok(false);
    }
    let last_writer = match (lw_run.as_deref(), lw_n) {
        (Some(r), Some(n)) => RunId::parse(r).ok().map(|run| AttemptRef { run, n }),
        _ => None,
    };
    let is_last_writer = last_writer == Some(cp.creator);
    let creator_seq = attempt_lineage_seq(c, cp.creator)?;
    let last_writer_seq = match last_writer {
        Some(lw) => attempt_lineage_seq(c, lw)?,
        None => None,
    };
    let cur_seq = match cur_cp.as_deref() {
        Some(cur_d) => {
            let cur_creator: Option<(String, u32)> = c.query_row("SELECT run_id, n FROM exec_checkpoints WHERE digest = ?1", [cur_d], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
            match cur_creator {
                Some((r, n)) => match RunId::parse(&r).ok() {
                    Some(run) => attempt_lineage_seq(c, AttemptRef { run, n })?,
                    None => None,
                },
                None => None,
            }
        }
        None => None,
    };

    let should_move = if is_last_writer {
        // Same creator can update pointer with a newer checkpoint (e.g. re-cut).
        creator_seq.is_none() || cur_seq.is_none() || creator_seq >= cur_seq
    } else {
        // Strictly higher `lineage_seq` than current pointer AND not behind `last_writer`.
        match (creator_seq, cur_seq, last_writer_seq) {
            (Some(cs), Some(ps), Some(lws)) => cs > ps && cs >= lws,
            (Some(cs), Some(ps), None) => cs > ps,
            (Some(cs), None, Some(lws)) => cs >= lws,
            (Some(_), None, None) => true,
            _ => false,
        }
    };
    if !should_move {
        return Ok(false);
    }
    // Lift a step-2 park (`state = 'parked'` with `worker_id IS NOT NULL`) when
    // the pointer moves to a verified checkpoint while its home is online.
    let lift_park =
        lin_state == "parked" && (is_last_writer || last_writer.is_none()) && lin_worker_s.as_deref().and_then(|s| WorkerId::parse(s).ok()).is_some_and(|w| home_online(c, w));
    if lift_park {
        c.execute(
            "UPDATE exec_lineages SET checkpoint = ?2, state = 'live', reason = NULL, revision = revision + 1, updated_at = ?3 WHERE lineage = ?1",
            params![cp.lineage, digest.as_str(), at],
        )?;
    } else {
        c.execute("UPDATE exec_lineages SET checkpoint = ?2, revision = revision + 1, updated_at = ?3 WHERE lineage = ?1", params![cp.lineage, digest.as_str(), at])?;
    }
    Ok(true)
}

fn attempt_matches_lineage(c: &Connection, a: AttemptRef, repo: &str, lineage: &str) -> Result<bool> {
    let key: Option<Option<String>> = c.query_row("SELECT workspace_key FROM exec_attempts WHERE run_id = ?1 AND n = ?2", params![a.run.hex(), a.n], |r| r.get(0)).optional()?;
    let expected = format!("git:{repo}:writable:{lineage}");
    Ok(key.flatten().as_deref() == Some(expected.as_str()))
}

fn attempt_lineage_seq(c: &Connection, a: AttemptRef) -> Result<Option<u64>> {
    let v: Option<Option<i64>> = c.query_row("SELECT lineage_seq FROM exec_attempts WHERE run_id = ?1 AND n = ?2", params![a.run.hex(), a.n], |r| r.get(0)).optional()?;
    Ok(v.flatten().map(|n| n.max(0) as u64))
}

/// Insert a digest string (with or without `sha256:` prefix) into `keep` as bare lowercase hex.
fn add_digest(keep: &mut BTreeSet<String>, s: &str) {
    if let Ok(d) = Digest::parse(s) {
        keep.insert(d.hex().to_string());
    } else {
        let trimmed = s.trim_start_matches("sha256:").to_ascii_lowercase();
        if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
            keep.insert(trimmed);
        }
    }
}

/// Pin a checkpoint manifest digest plus the `bundle` and `files` blobs inside it.
fn pin_checkpoint_manifest(c: &Connection, cp_str: &str, keep: &mut BTreeSet<String>, seen_manifests: &mut BTreeSet<String>) -> Result<()> {
    add_digest(keep, cp_str);
    if let Ok(d) = Digest::parse(cp_str)
        && seen_manifests.insert(d.hex().to_string())
        && let Some(raw) = c.query_row("SELECT bytes FROM blobs WHERE digest = ?1", [d.hex()], |r| r.get::<_, Vec<u8>>(0)).optional()?
        && let Ok(cp) = serde_json::from_slice::<Checkpoint>(&raw)
    {
        add_digest(keep, cp.bundle.digest.as_str());
        if let Some(f) = &cp.files {
            add_digest(keep, f.as_str());
        }
    }
    Ok(())
}

/// Pin any bundle digest carried by a [`crate::execution::workspace::CodeSource`].
fn pin_code_source(keep: &mut BTreeSet<String>, src: &crate::execution::workspace::CodeSource) {
    if let crate::execution::workspace::CodeSource::Bundle { digest, .. } = src {
        add_digest(keep, digest.as_str());
    }
}

/// Every blob digest (bare lowercase hex) that must be kept by blob GC:
/// - every lineage's current `exec_lineages.checkpoint` manifest and its
///   `bundle` and `files` blobs;
/// - every verified/pending checkpoint of non-ended lineages, including its
///   manifest's `bundle` and `files` blobs;
/// - every admitted/late `exec_results` file and bundle blob;
/// - every `exec_receipts` and `staged_images` blob;
/// - every `exec_effects` payload blob and any inner blob digests it names
///   (`Payload::Push.bundle`, `Payload::PrCreate.body`);
/// - every non-ended `exec_runs` row's staged `inputs`, policy `source` bundle,
///   and prompt `images`;
/// - every pending `exec_outbox` `Prepare`/`Refresh` bundle, inputs, or
///   checkpoint, and every pending `exec_record_outbox` blob;
/// - every active (non-finished) `review_prs` row's `context_blobs`,
///   `prior_check_blob`, and reviewer draft blobs;
/// - every active (non-finished) `build_tasks` row's `v2_built_bundle` blob.
pub fn pinned_blobs(c: &Connection) -> Result<BTreeSet<String>> {
    let mut keep = BTreeSet::new();
    let mut seen_manifests = BTreeSet::new();

    // 1. Every lineage's current checkpoint manifest (even on ended lineages while the row exists),
    //    plus the bundle and files tar referenced inside that manifest.
    let mut st = c.prepare("SELECT checkpoint FROM exec_lineages WHERE checkpoint IS NOT NULL")?;
    let lin_cps: Vec<String> = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    for cp_str in lin_cps {
        pin_checkpoint_manifest(c, &cp_str, &mut keep, &mut seen_manifests)?;
    }

    // 2. Checkpoints of active (non-ended) lineages, including the bundle digest
    //    referenced inside each manifest.
    let mut st = c.prepare(
        "SELECT c.digest, c.files FROM exec_checkpoints c JOIN exec_lineages l ON l.lineage = c.lineage
         WHERE l.state <> 'ended' AND c.state IN ('pending', 'verified')",
    )?;
    let cp_rows: Vec<(String, Option<String>)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    for (d, f) in cp_rows {
        pin_checkpoint_manifest(c, &d, &mut keep, &mut seen_manifests)?;
        if let Some(f) = f {
            add_digest(&mut keep, &f);
        }
    }

    // 3. Result files and return bundles.
    let mut st = c.prepare("SELECT files, bundle FROM exec_results")?;
    let res_rows: Vec<(String, Option<String>)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    for (files_json, bundle_json) in res_rows {
        if let Ok(files) = serde_json::from_str::<Vec<crate::execution::wire::FileRef>>(&files_json) {
            for f in files {
                add_digest(&mut keep, f.digest.as_str());
            }
        }
        if let Some(bj) = bundle_json
            && let Ok(b) = serde_json::from_str::<crate::execution::workspace::ReturnBundle>(&bj)
        {
            add_digest(&mut keep, b.digest.as_str());
        }
    }

    // 4. Receipts and staged images.
    let mut st = c.prepare("SELECT digest FROM exec_receipts")?;
    for d in st.query_map([], |r| r.get::<_, String>(0))?.flatten() {
        add_digest(&mut keep, &d);
    }
    let mut st = c.prepare("SELECT digest FROM staged_images")?;
    for d in st.query_map([], |r| r.get::<_, String>(0))?.flatten() {
        add_digest(&mut keep, &d);
    }

    // 5. Effect payloads and any nested blobs referenced inside them.
    //    `exec_effects` rows are permanent ledger rows (and Failed/Invalidated rows
    //    can be retried via `payload_of`), so pin every existing row's payload and
    //    inner blobs.
    let mut st = c.prepare("SELECT payload FROM exec_effects")?;
    let effect_payloads: Vec<String> = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    for payload_str in effect_payloads {
        add_digest(&mut keep, &payload_str);
        if let Ok(d) = Digest::parse(&payload_str)
            && let Some(raw) = c.query_row("SELECT bytes FROM blobs WHERE digest = ?1", [d.hex()], |r| r.get::<_, Vec<u8>>(0)).optional()?
            && let Ok(payload) = serde_json::from_slice::<crate::execution::effect::Payload>(&raw)
        {
            match payload {
                crate::execution::effect::Payload::Push { bundle, .. } => add_digest(&mut keep, bundle.as_str()),
                crate::execution::effect::Payload::PrCreate { body, .. } => add_digest(&mut keep, body.as_str()),
                crate::execution::effect::Payload::ReviewPost { .. }
                | crate::execution::effect::Payload::CommentReply { .. }
                | crate::execution::effect::Payload::IssueComment { .. }
                | crate::execution::effect::Payload::ReviewersRequest { .. } => {}
            }
        }
    }

    // 6. Staged input blobs, policy source bundles, and prompt images of non-ended runs,
    //    plus ended retriable runs while their docket is still open (so `wh run retry` works >24h later).
    let mut st = c.prepare(
        "SELECT r.policy, r.spec
         FROM exec_runs r
         LEFT JOIN dockets d ON d.id = r.docket
         WHERE r.status <> 'ended'
            OR (
                r.outcome IN ('failed', 'lost', 'not_started', 'superseded')
                AND (d.id IS NULL OR CASE WHEN json_valid(d.state) THEN COALESCE(json_extract(d.state, '$.status'), '') ELSE '' END NOT IN ('done', 'dropped'))
            )",
    )?;
    let run_rows: Vec<(String, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    for (policy_json, spec_json) in run_rows {
        if let Ok(policy) = serde_json::from_str::<cs::Policy>(&policy_json) {
            for inp in super::results::policy_inputs(&policy) {
                add_digest(&mut keep, inp.digest.as_str());
            }
            if let Some(src_val) = policy.rest.get("source")
                && let Ok(src) = serde_json::from_value::<crate::execution::workspace::CodeSource>(src_val.clone())
            {
                pin_code_source(&mut keep, &src);
            }
        }
        if let Ok(spec) = serde_json::from_str::<crate::execution::spec::RunSpec>(&spec_json)
            && let Some(prompt) = spec.prompt
        {
            for img in prompt.images {
                add_digest(&mut keep, img.as_str());
            }
        }
    }

    // 7. Pending worker commands carrying bundle/input/checkpoint digests and
    //    pending record entries queued while a docket's pen is away.
    //    `exec_outbox.body` stores a serialized `wire::WireCommand` (`{cmd_seq, ..., body}`),
    //    with fallback to bare `wire::Command` for legacy/test rows.
    let mut st = c.prepare("SELECT body FROM exec_outbox WHERE state = 'pending'")?;
    let outbox_bodies: Vec<String> = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    for body_json in outbox_bodies {
        let cmd = serde_json::from_str::<crate::execution::wire::WireCommand>(&body_json)
            .map(|wc| wc.body)
            .or_else(|_| serde_json::from_str::<crate::execution::wire::Command>(&body_json));
        if let Ok(cmd) = cmd {
            match cmd {
                crate::execution::wire::Command::Prepare(p) => {
                    if let Some(src) = &p.source {
                        pin_code_source(&mut keep, src);
                    }
                    for inp in &p.inputs {
                        add_digest(&mut keep, inp.digest.as_str());
                    }
                    if let Some(cp) = &p.checkpoint {
                        pin_checkpoint_manifest(c, cp.as_str(), &mut keep, &mut seen_manifests)?;
                    }
                }
                crate::execution::wire::Command::Refresh(r) => pin_code_source(&mut keep, &r.source),
                _ => {}
            }
        }
    }
    let mut st = c.prepare("SELECT blobs FROM exec_record_outbox WHERE blobs IS NOT NULL")?;
    for blobs_json in st.query_map([], |r| r.get::<_, String>(0))?.flatten() {
        if let Ok(digests) = serde_json::from_str::<Vec<String>>(&blobs_json) {
            for d in digests {
                add_digest(&mut keep, &d);
            }
        }
    }

    // 8. Active (non-finished) Review PRs' context blobs, prior checked review,
    //    and reviewer draft blobs.
    let mut st = c.prepare("SELECT body FROM review_prs")?;
    for body_json in st.query_map([], |r| r.get::<_, String>(0))?.flatten() {
        if let Ok(pr) = serde_json::from_str::<crate::review::pr::Pr>(&body_json)
            && !pr.finished()
        {
            for v in &pr.context_blobs {
                if let Ok(inp) = serde_json::from_value::<crate::execution::wire::InputRef>(v.clone()) {
                    add_digest(&mut keep, inp.digest.as_str());
                } else if let Some(d) = v.get("digest").and_then(serde_json::Value::as_str).or_else(|| v.as_str()) {
                    add_digest(&mut keep, d);
                }
            }
            if let Some(prior) = &pr.prior_check_blob {
                add_digest(&mut keep, prior);
            }
            for r in pr.reviewers.values() {
                if let Some(d) = &r.draft_review {
                    add_digest(&mut keep, d);
                }
                if let Some(d) = &r.draft_report {
                    add_digest(&mut keep, d);
                }
            }
        }
    }

    // 9. Active (non-finished) Build tasks' verified return bundle.
    let mut st = c.prepare("SELECT body FROM build_tasks")?;
    for body_json in st.query_map([], |r| r.get::<_, String>(0))?.flatten() {
        if let Ok(task) = serde_json::from_str::<crate::build::Task>(&body_json)
            && !task.finished()
            && let Some(rb) = crate::build::v2::built_bundle(&task)
        {
            add_digest(&mut keep, rb.digest.as_str());
        }
    }

    Ok(keep)
}

/// Garbage-collect unreferenced blobs older than `older_than` (RFC 3339),
/// always preserving [`pinned_blobs`] (including every lineage's current
/// checkpoint manifest) and any blob referenced by record entries.
pub fn gc_blobs(c: &Connection, older_than: &str) -> Result<usize> {
    let mut pinned = pinned_blobs(c)?;
    let pin_envelope = |env_str: &str, pinned: &mut BTreeSet<String>| {
        if let Ok(env) = serde_json::from_str::<crate::record::Envelope>(env_str)
            && let Ok(bytes) = env.payload_bytes()
            && let Ok(e) = serde_json::from_slice::<crate::record::Entry>(&bytes)
        {
            for b in e.blobs {
                pinned.insert(b.trim_start_matches("sha256:").to_ascii_lowercase());
            }
        }
    };
    // Preserve blobs referenced by record entries and queued/held Teams outbox entries.
    let mut st = c.prepare("SELECT envelope FROM entries")?;
    for env_str in st.query_map([], |r| r.get::<_, String>(0))?.flatten() {
        pin_envelope(&env_str, &mut pinned);
    }
    if let Ok(mut st) = c.prepare("SELECT envelope FROM team_outbox") {
        for env_str in st.query_map([], |r| r.get::<_, String>(0))?.flatten() {
            pin_envelope(&env_str, &mut pinned);
        }
    }
    let mut st = c.prepare("SELECT digest FROM blobs WHERE added_at < ?1")?;
    let old: Vec<String> = st.query_map([older_than], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    let mut removed = 0usize;
    for hex in old {
        if !pinned.contains(&hex) {
            removed += c.execute("DELETE FROM blobs WHERE digest = ?1", [&hex])?;
        }
    }
    Ok(removed)
}

/// Periodic hourly blob GC task, supervised beside compaction in `main.rs`.
/// Removes unpinned blobs older than 24 h while always
/// keeping every lineage's current checkpoint manifest and referenced blobs.
pub async fn run_gc(shared: Shared) {
    const FIRST_AFTER: std::time::Duration = std::time::Duration::from_secs(300);
    const EVERY: std::time::Duration = std::time::Duration::from_secs(3600);
    const MAX_AGE_MS: i64 = 24 * 3600 * 1000;

    tokio::time::sleep(FIRST_AFTER).await;
    let mut t = tokio::time::interval(EVERY);
    loop {
        t.tick().await;
        let res = {
            let mut core = shared.lock();
            let now = core.clock.wall();
            let cutoff = crate::time::parse(&now).and_then(|dt| crate::time::from_unix_ms((dt.unix_timestamp_nanos() / 1_000_000) as i64 - MAX_AGE_MS)).unwrap_or(now);
            core.store.write(|tx| gc_blobs(tx.conn(), &cutoff))
        };
        match res {
            Ok(n) if n > 0 => say!("blobs: gc removed {n} unpinned blob(s)"),
            Ok(_) => {}
            Err(e) => say!("blobs: gc stopped for this hour: {e:#}"),
        }
    }
}

/// Build a `Checkpoint` manifest for `restore_from_branch` (clean tree at `tip`,
/// no dirty files, no exclusions) from the control plane's clone off the lock.
#[allow(clippy::too_many_arguments)]
pub(crate) fn make_branch_checkpoint(
    settings: &Settings,
    lineage: &str,
    generation: u32,
    repo: &str,
    base: &GitOid,
    tip: &GitOid,
    ref_name: &str,
    creator: AttemptRef,
    worker: WorkerId,
    at: &str,
) -> Result<(Checkpoint, Vec<u8>, Vec<u8>)> {
    let clone = settings.resolve_clone(repo).ok_or_else(|| anyhow!("control plane has no clone configured for {repo}"))?;
    let (bundle_bytes, bundle_refs, _) = bundles::cut_bundle(&clone, &settings.git, &settings.env, Some(base), tip, false, ref_name)?;
    let bundle_digest = Digest::of(&bundle_bytes);

    // Compute tree digest at `tip` using a scratch worktree.
    let lock = bundles::clone_lock(&clone);
    let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
    let tmp_dir = std::env::temp_dir().join(format!("wh-branch-cp-{}", cs::new_id().hex()));
    std::fs::create_dir_all(&tmp_dir)?;
    let wt = tmp_dir.join("wt");
    let wt_str = wt.to_string_lossy().into_owned();
    let checkout_env = no_lfs_env(&settings.env);
    let add = [
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "advice.detachedHead=false",
        "-c",
        "filter.lfs.process=",
        "-c",
        "filter.lfs.smudge=",
        "-c",
        "filter.lfs.required=false",
        "worktree",
        "add",
        "--quiet",
        "--detach",
        &wt_str,
        tip.as_str(),
    ];
    let tree = match bundles::run_git(&settings.git, &checkout_env, &clone, &add) {
        Ok(_) => {
            let t = crate::worker::checkpoint::compute_worktree_tree(&wt);
            let _ = bundles::run_git(&settings.git, &settings.env, &clone, &["worktree", "remove", "-f", "-f", &wt_str]);
            let _ = std::fs::remove_dir_all(&tmp_dir);
            let _ = bundles::run_git(&settings.git, &settings.env, &clone, &["worktree", "prune"]);
            t?
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(&tmp_dir);
            let _ = bundles::run_git(&settings.git, &settings.env, &clone, &["worktree", "prune"]);
            return Err(e);
        }
    };

    let cp = Checkpoint {
        v: CHECKPOINT_VERSION,
        lineage: lineage.to_string(),
        generation,
        repo: repo.to_string(),
        base: base.clone(),
        tip: tip.clone(),
        bundle: crate::execution::workspace::ReturnBundle { digest: bundle_digest, bytes: bundle_bytes.len() as u64, base: base.clone(), refs: bundle_refs },
        dirty: Vec::new(),
        files: None,
        excluded: Vec::new(),
        tree,
        creator,
        worker,
        at: at.to_string(),
    };
    let cp_bytes = serde_json::to_vec(&cp)?;
    Ok((cp, cp_bytes, bundle_bytes))
}

/// Clone `env` with `GIT_LFS_SKIP_SMUDGE=1` so verify and restore checkouts
/// never invoke Git LFS smudge/process filters.
fn no_lfs_env(env: &[(String, String)]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = env.iter().filter(|(k, _)| k != "GIT_LFS_SKIP_SMUDGE").cloned().collect();
    out.push(("GIT_LFS_SKIP_SMUDGE".into(), "1".into()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::effect::Payload;
    use crate::execution::ids::{EffectId, OfferId};
    use crate::execution::spec::{
        AgentApp, AgentProfile, IsolationMode, Placement, Priority, PromptSpec, Resources, RoleKind, RoleSpec, RunSpec, SPEC_VERSION, Target, WorkspaceSpec,
    };
    use crate::execution::wire::{Command as WireCommand, InputRef, Prepare, Refresh};
    use crate::execution::workspace::{CodeSource, ReturnBundle};
    use crate::review::pr::{Pr, Reviewer};
    use crate::store::Store;
    use serde_json::json;
    use std::collections::{BTreeMap, BTreeSet};

    const OLD_AT: &str = "2026-12-20T00:00:00.000Z";
    const CUTOFF: &str = "2026-12-22T00:00:00.000Z";
    const YOUNG_AT: &str = "2026-12-23T00:00:00.000Z";

    fn oid(ch: char) -> GitOid {
        let s: String = std::iter::repeat_n(ch, 40).collect();
        GitOid::parse(&s).unwrap()
    }

    fn put_blob(store: &mut Store, bytes: &[u8], at: &str) -> Digest {
        let d = Digest::of(bytes);
        store.put_blob(d.hex(), bytes, at).unwrap();
        d
    }

    fn dummy_spec(images: Vec<Digest>) -> RunSpec {
        RunSpec {
            v: SPEC_VERSION,
            target: Target::Docket { docket: "S-1".into() },
            role: RoleSpec { kind: RoleKind::Reviewer, instance: None, label: None, round: Some(1) },
            agent: AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
            prompt: Some(PromptSpec { text: "review".into(), images }),
            workspace: WorkspaceSpec::Git { repo: "acme/api".into(), base: Some(oid('1')), head: oid('2'), mode: IsolationMode::Blind, lineage: None },
            placement: Placement::Auto { requires: BTreeSet::new() },
            resources: Resources { slots: 1 },
            priority: Priority::Normal,
            title: None,
        }
    }

    #[test]
    fn gc_preserves_effect_payloads_and_nested_blobs() {
        let mut store = Store::in_memory().unwrap();

        // 1. Unapproved PrCreate effect with an inner body blob.
        let pr_body = put_blob(&mut store, b"Full rendered PR markdown body", OLD_AT);
        let pr_payload = Payload::PrCreate {
            repo: "acme/api".into(),
            base: "main".into(),
            branch: "wh/s-1".into(),
            head: oid('a'),
            title: "Add feature".into(),
            body: pr_body.clone(),
            draft: false,
        };
        let pr_payload_bytes = pr_payload.to_bytes();
        let pr_payload_digest = put_blob(&mut store, &pr_payload_bytes, OLD_AT);

        // 2. Authorized Push effect with an inner bundle blob.
        let push_bundle = put_blob(&mut store, b"git bundle bytes for push", OLD_AT);
        let push_payload = Payload::Push { repo: "acme/api".into(), branch: "wh/s-1".into(), new: oid('b'), bundle: push_bundle.clone(), lease: None, rewrite: false };
        let push_payload_bytes = push_payload.to_bytes();
        let push_payload_digest = put_blob(&mut store, &push_payload_bytes, OLD_AT);

        // 3. Proposed ReviewPost effect.
        let review_payload = Payload::ReviewPost {
            repo: "acme/api".into(),
            pr: 42,
            head: oid('c'),
            marker: format!("round=1 head={} v=1", oid('c')),
            review: json!({ "event": "COMMENT", "body": format!("Looks good\n<!-- pr-review round=1 head={} v=1 -->", oid('c')), "comments": [] }),
        };
        let review_payload_bytes = review_payload.to_bytes();
        let review_payload_digest = put_blob(&mut store, &review_payload_bytes, OLD_AT);

        // 4. Unreferenced old junk blob + young unreferenced blob.
        let junk_old = put_blob(&mut store, b"unreferenced old junk", OLD_AT);
        let junk_young = put_blob(&mut store, b"unreferenced young blob", YOUNG_AT);

        {
            let c = store.conn_for_tests();
            let e1 = EffectId(cs::new_id());
            let e2 = EffectId(cs::new_id());
            let e3 = EffectId(cs::new_id());
            for (id, op_key, kind, state, payload) in [
                (e1, "build:S-1:open:pr:wh/s-1:v1", "pr_create", "proposed", &pr_payload_digest),
                (e2, "build:S-1:open:push:wh/s-1:v1", "push", "authorized", &push_payload_digest),
                (e3, "review:acme/api#42:r1:post:v1", "review_post", "proposed", &review_payload_digest),
            ] {
                c.execute(
                    "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, revision, created_at, updated_at)
                     VALUES (?1, ?2, 'build', ?3, 'S-1', 'acme/api', 'acme/api', ?4, ?5, 1, ?6, ?6)",
                    params![id.hex(), op_key, kind, payload.as_str(), state, OLD_AT],
                )
                .unwrap();
            }
        }

        let removed = gc_blobs(store.conn(), CUTOFF).unwrap();
        assert_eq!(removed, 1, "only the old unreferenced blob should be collected");
        assert!(store.has_blob(pr_payload_digest.hex()).unwrap(), "PrCreate payload blob preserved");
        assert!(store.has_blob(pr_body.hex()).unwrap(), "PrCreate inner body blob preserved");
        assert!(store.has_blob(push_payload_digest.hex()).unwrap(), "Push payload blob preserved");
        assert!(store.has_blob(push_bundle.hex()).unwrap(), "Push inner bundle blob preserved");
        assert!(store.has_blob(review_payload_digest.hex()).unwrap(), "ReviewPost payload blob preserved");
        assert!(store.has_blob(junk_young.hex()).unwrap(), "young unreferenced blob preserved");
        assert!(!store.has_blob(junk_old.hex()).unwrap(), "old unreferenced blob removed");
    }

    #[test]
    fn gc_preserves_non_ended_run_inputs_source_and_images_but_collects_ended_runs() {
        let mut store = Store::in_memory().unwrap();

        let live_input = put_blob(&mut store, b"queued run brief input", OLD_AT);
        let live_source_bundle = put_blob(&mut store, b"queued run policy source bundle", OLD_AT);
        let live_prompt_img = put_blob(&mut store, b"queued run prompt image", OLD_AT);
        let retriable_open_input = put_blob(&mut store, b"failed retriable run on open docket", OLD_AT);
        let retriable_closed_input = put_blob(&mut store, b"failed retriable run on closed docket", OLD_AT);
        let ended_input = put_blob(&mut store, b"ended run stale input", OLD_AT);
        let junk_old = put_blob(&mut store, b"orphan old blob", OLD_AT);

        let live_run = RunId(cs::new_id());
        let retriable_open_run = RunId(cs::new_id());
        let retriable_closed_run = RunId(cs::new_id());
        let ended_run = RunId(cs::new_id());
        let live_spec = dummy_spec(vec![live_prompt_img.clone()]);
        let ended_spec = dummy_spec(Vec::new());

        let mut live_policy = cs::Policy::default();
        live_policy
            .rest
            .insert("inputs".into(), serde_json::to_value(vec![InputRef { digest: live_input.clone(), bytes: 22, name: "brief.md".into(), purpose: "brief".into() }]).unwrap());
        live_policy
            .rest
            .insert("source".into(), serde_json::to_value(CodeSource::Bundle { digest: live_source_bundle.clone(), bytes: 31, refs: BTreeMap::new(), base: None }).unwrap());

        let make_input_policy = |digest: &Digest| {
            let mut p = cs::Policy::default();
            p.rest.insert("inputs".into(), serde_json::to_value(vec![InputRef { digest: digest.clone(), bytes: 21, name: "brief.md".into(), purpose: "brief".into() }]).unwrap());
            serde_json::to_string(&p).unwrap()
        };

        {
            let c = store.conn_for_tests();
            c.execute("INSERT INTO dockets (id, n, state) VALUES ('S-1', 1, '{\"id\":\"S-1\",\"status\":\"open\"}')", []).unwrap();
            c.execute("INSERT INTO dockets (id, n, state) VALUES ('S-2', 2, '{\"id\":\"S-2\",\"status\":\"done\"}')", []).unwrap();
            let live_spec_s = serde_json::to_string(&live_spec).unwrap();
            let ended_spec_s = serde_json::to_string(&ended_spec).unwrap();
            c.execute(
                "INSERT INTO exec_runs (run_id, docket, ordinal, role_kind, spec, spec_digest, policy, principal, origin, desired, status, revision, created_at, updated_at)
                 VALUES (?1, 'S-1', 1, 'reviewer', ?2, ?3, ?4, 'controller:review', 'review', 'run', 'queued', 1, ?5, ?5)",
                params![live_run.hex(), live_spec_s, Digest::of(live_spec_s.as_bytes()).as_str(), serde_json::to_string(&live_policy).unwrap(), OLD_AT],
            )
            .unwrap();
            c.execute(
                "INSERT INTO exec_runs (run_id, docket, ordinal, role_kind, spec, spec_digest, policy, principal, origin, desired, status, outcome, revision, created_at, updated_at)
                 VALUES (?1, 'S-1', 2, 'reviewer', ?2, ?3, ?4, 'controller:review', 'review', 'run', 'ended', 'completed', 2, ?5, ?5)",
                params![ended_run.hex(), ended_spec_s, Digest::of(ended_spec_s.as_bytes()).as_str(), make_input_policy(&ended_input), OLD_AT],
            )
            .unwrap();
            c.execute(
                "INSERT INTO exec_runs (run_id, docket, ordinal, role_kind, spec, spec_digest, policy, principal, origin, desired, status, outcome, revision, created_at, updated_at)
                 VALUES (?1, 'S-1', 3, 'reviewer', ?2, ?3, ?4, 'controller:review', 'review', 'run', 'ended', 'failed', 2, ?5, ?5)",
                params![retriable_open_run.hex(), ended_spec_s, Digest::of(ended_spec_s.as_bytes()).as_str(), make_input_policy(&retriable_open_input), OLD_AT],
            )
            .unwrap();
            c.execute(
                "INSERT INTO exec_runs (run_id, docket, ordinal, role_kind, spec, spec_digest, policy, principal, origin, desired, status, outcome, revision, created_at, updated_at)
                 VALUES (?1, 'S-2', 1, 'reviewer', ?2, ?3, ?4, 'controller:review', 'review', 'run', 'ended', 'failed', 2, ?5, ?5)",
                params![retriable_closed_run.hex(), ended_spec_s, Digest::of(ended_spec_s.as_bytes()).as_str(), make_input_policy(&retriable_closed_input), OLD_AT],
            )
            .unwrap();
        }

        let removed = gc_blobs(store.conn(), CUTOFF).unwrap();
        assert_eq!(removed, 3, "completed ended run, closed-docket retriable run, and orphan junk should be collected");
        assert!(store.has_blob(live_input.hex()).unwrap(), "queued run input preserved");
        assert!(store.has_blob(live_source_bundle.hex()).unwrap(), "queued run source bundle preserved");
        assert!(store.has_blob(live_prompt_img.hex()).unwrap(), "queued run prompt image preserved");
        assert!(store.has_blob(retriable_open_input.hex()).unwrap(), "retriable failed run on open docket preserved");
        assert!(!store.has_blob(retriable_closed_input.hex()).unwrap(), "retriable failed run on closed docket collected");
        assert!(!store.has_blob(ended_input.hex()).unwrap(), "completed ended run input collected");
        assert!(!store.has_blob(junk_old.hex()).unwrap(), "orphan junk collected");
    }

    #[test]
    fn gc_preserves_active_review_pr_context_blobs_and_collects_closed_prs() {
        let mut store = Store::in_memory().unwrap();

        let active_ctx = put_blob(&mut store, b"active PR pr.diff context", OLD_AT);
        let active_prior = put_blob(&mut store, b"active PR prior checked review", OLD_AT);
        let active_draft_rev = put_blob(&mut store, b"active PR draft review.json", OLD_AT);
        let active_draft_rep = put_blob(&mut store, b"active PR draft report.md", OLD_AT);
        let closed_ctx = put_blob(&mut store, b"closed PR stale context", OLD_AT);

        let mut active_pr = Pr::new("acme/api", 10);
        active_pr.state = "reviewing".into();
        active_pr.context_blobs = vec![serde_json::to_value(InputRef { digest: active_ctx.clone(), bytes: 25, name: "pr.diff".into(), purpose: "context".into() }).unwrap()];
        active_pr.prior_check_blob = Some(active_prior.as_str().to_string());
        active_pr.reviewers.insert(
            "claude".into(),
            Reviewer {
                name: "claude".into(),
                agent: "claude".into(),
                draft_review: Some(active_draft_rev.as_str().to_string()),
                draft_report: Some(active_draft_rep.as_str().to_string()),
                ..Default::default()
            },
        );

        let mut closed_pr = Pr::new("acme/api", 11);
        closed_pr.state = "closed".into();
        closed_pr.context_blobs = vec![serde_json::to_value(InputRef { digest: closed_ctx.clone(), bytes: 23, name: "pr.diff".into(), purpose: "context".into() }).unwrap()];

        {
            let c = store.conn_for_tests();
            c.execute(
                "INSERT INTO review_prs (key, repo, pr, docket, body, updated_at) VALUES (?1, 'acme/api', 10, 'S-10', ?2, ?3)",
                params![active_pr.key(), serde_json::to_string(&active_pr).unwrap(), OLD_AT],
            )
            .unwrap();
            c.execute(
                "INSERT INTO review_prs (key, repo, pr, docket, body, updated_at) VALUES (?1, 'acme/api', 11, 'S-11', ?2, ?3)",
                params![closed_pr.key(), serde_json::to_string(&closed_pr).unwrap(), OLD_AT],
            )
            .unwrap();
        }

        let removed = gc_blobs(store.conn(), CUTOFF).unwrap();
        assert_eq!(removed, 1, "only closed PR context blob should be collected");
        assert!(store.has_blob(active_ctx.hex()).unwrap(), "active PR context blob preserved");
        assert!(store.has_blob(active_prior.hex()).unwrap(), "active PR prior check blob preserved");
        assert!(store.has_blob(active_draft_rev.hex()).unwrap(), "active PR draft_review preserved");
        assert!(store.has_blob(active_draft_rep.hex()).unwrap(), "active PR draft_report preserved");
        assert!(!store.has_blob(closed_ctx.hex()).unwrap(), "closed PR context blob collected");
    }

    #[test]
    fn gc_preserves_non_current_live_checkpoint_bundle_blobs() {
        let mut store = Store::in_memory().unwrap();
        let worker = WorkerId(cs::new_id());
        let run = RunId(cs::new_id());

        let make_cp = |store: &mut Store, lineage: &str, bundle_bytes: &[u8], tar_bytes: Option<&[u8]>, tip_ch: char| -> (Digest, Digest, Option<Digest>) {
            let bd = put_blob(store, bundle_bytes, OLD_AT);
            let td = tar_bytes.map(|b| put_blob(store, b, OLD_AT));
            let cp = Checkpoint {
                v: CHECKPOINT_VERSION,
                lineage: lineage.into(),
                generation: 1,
                repo: "acme/api".into(),
                base: oid('0'),
                tip: oid(tip_ch),
                bundle: ReturnBundle { digest: bd.clone(), bytes: bundle_bytes.len() as u64, base: oid('0'), refs: BTreeMap::new() },
                dirty: Vec::new(),
                files: td.clone(),
                excluded: Vec::new(),
                tree: Digest::of(b"tree"),
                creator: AttemptRef { run, n: 1 },
                worker,
                at: OLD_AT.into(),
            };
            let raw = serde_json::to_vec(&cp).unwrap();
            let cpd = put_blob(store, &raw, OLD_AT);
            (cpd, bd, td)
        };

        // Live lineage with current checkpoint + non-current pending + non-current verified + refused.
        let (cur_cp, cur_bundle, _) = make_cp(&mut store, "build:S-1", b"cur bundle", None, '1');
        let (pend_cp, pend_bundle, pend_tar) = make_cp(&mut store, "build:S-1", b"pending non-current bundle", Some(b"pending tar"), '2');
        let (ver_cp, ver_bundle, _) = make_cp(&mut store, "build:S-1", b"verified non-current bundle", None, '3');
        let (ref_cp, ref_bundle, _) = make_cp(&mut store, "build:S-1", b"refused checkpoint bundle", None, '4');

        // Ended lineage with current checkpoint + non-current verified checkpoint.
        let (end_cur_cp, end_cur_bundle, _) = make_cp(&mut store, "build:S-2", b"ended current bundle", None, '5');
        let (end_old_cp, end_old_bundle, _) = make_cp(&mut store, "build:S-2", b"ended non-current bundle", None, '6');

        {
            let c = store.conn_for_tests();
            c.execute(
                "INSERT INTO exec_lineages (lineage, repo, docket, generation, checkpoint, state, revision, created_at, updated_at)
                 VALUES ('build:S-1', 'acme/api', 'S-1', 1, ?1, 'live', 1, ?2, ?2)",
                params![cur_cp.as_str(), OLD_AT],
            )
            .unwrap();
            c.execute(
                "INSERT INTO exec_lineages (lineage, repo, docket, generation, checkpoint, state, revision, created_at, updated_at)
                 VALUES ('build:S-2', 'acme/api', 'S-2', 1, ?1, 'ended', 1, ?2, ?2)",
                params![end_cur_cp.as_str(), OLD_AT],
            )
            .unwrap();

            for (dig, lin, files, state) in [
                (&cur_cp, "build:S-1", None, "verified"),
                (&pend_cp, "build:S-1", pend_tar.as_ref(), "pending"),
                (&ver_cp, "build:S-1", None, "verified"),
                (&ref_cp, "build:S-1", None, "refused"),
                (&end_cur_cp, "build:S-2", None, "verified"),
                (&end_old_cp, "build:S-2", None, "verified"),
            ] {
                c.execute(
                    "INSERT INTO exec_checkpoints (digest, lineage, generation, run_id, n, worker_id, tip, tree, files, state, at)
                     VALUES (?1, ?2, 1, ?3, 1, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![dig.as_str(), lin, run.hex(), worker.hex(), oid('1').as_str(), Digest::of(b"tree").as_str(), files.map(Digest::as_str), state, OLD_AT],
                )
                .unwrap();
            }
        }

        let removed = gc_blobs(store.conn(), CUTOFF).unwrap();
        // Refused (cp + bundle) and ended non-current (cp + bundle) = 4 blobs removed.
        assert_eq!(removed, 4, "refused and ended non-current checkpoints + bundles should be removed");
        assert!(store.has_blob(cur_cp.hex()).unwrap() && store.has_blob(cur_bundle.hex()).unwrap());
        assert!(store.has_blob(pend_cp.hex()).unwrap(), "non-current pending manifest preserved");
        assert!(store.has_blob(pend_bundle.hex()).unwrap(), "non-current pending bundle preserved");
        assert!(store.has_blob(pend_tar.unwrap().hex()).unwrap(), "non-current pending tar preserved");
        assert!(store.has_blob(ver_cp.hex()).unwrap(), "non-current verified manifest preserved");
        assert!(store.has_blob(ver_bundle.hex()).unwrap(), "non-current verified bundle preserved");
        assert!(store.has_blob(end_cur_cp.hex()).unwrap() && store.has_blob(end_cur_bundle.hex()).unwrap(), "ended lineage current pointer preserved");
        assert!(!store.has_blob(ref_cp.hex()).unwrap() && !store.has_blob(ref_bundle.hex()).unwrap(), "refused checkpoint collected");
        assert!(!store.has_blob(end_old_cp.hex()).unwrap() && !store.has_blob(end_old_bundle.hex()).unwrap(), "ended non-current checkpoint collected");
    }

    #[test]
    fn gc_preserves_pending_outbox_and_record_outbox_blobs() {
        let mut store = Store::in_memory().unwrap();
        let run = RunId(cs::new_id());
        let attempt = AttemptRef { run, n: 1 };

        let prep_bundle = put_blob(&mut store, b"pending prepare bundle", OLD_AT);
        let refresh_bundle = put_blob(&mut store, b"pending refresh bundle", OLD_AT);
        let acked_bundle = put_blob(&mut store, b"acked refresh bundle", OLD_AT);
        let rec_outbox_blob = put_blob(&mut store, b"record outbox check output", OLD_AT);

        let prep_cmd = WireCommand::Prepare(Prepare {
            offer: OfferId(cs::new_id()),
            attempt,
            source: Some(CodeSource::Bundle { digest: prep_bundle.clone(), bytes: 22, refs: BTreeMap::new(), base: None }),
            inputs: Vec::new(),
            lease_ms: 60_000,
            checkpoint: None,
            lineage_generation: None,
            offer_context: None,
        });
        let refresh_cmd = WireCommand::Refresh(Refresh {
            attempt,
            source: CodeSource::Bundle { digest: refresh_bundle.clone(), bytes: 22, refs: BTreeMap::new(), base: None },
            head: oid('7'),
            git_ref: "refs/wh/round-head".into(),
        });
        let acked_cmd = WireCommand::Refresh(Refresh {
            attempt,
            source: CodeSource::Bundle { digest: acked_bundle.clone(), bytes: 20, refs: BTreeMap::new(), base: None },
            head: oid('8'),
            git_ref: "refs/wh/round-head".into(),
        });

        let team_blob = put_blob(&mut store, b"queued team image attachment", OLD_AT);
        let team_entry = crate::record::Entry {
            v: 1,
            docket: "ACME-1".into(),
            kind: "note".into(),
            at: OLD_AT.into(),
            actor: crate::record::entry::Actor::new("person", "owner"),
            body: Some("attached".into()),
            data: serde_json::json!({}),
            blobs: vec![team_blob.as_str().to_string()],
            replaces: None,
        };
        let key = crate::record::keys::Key::generate("owner");
        let team_env = crate::record::Envelope::sign(&serde_json::to_vec(&team_entry).unwrap(), &key);

        let worker = WorkerId(cs::new_id());
        let principal = cs::worker_principal(worker);
        {
            let c = store.conn_for_tests();
            c.execute(
                "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, features, created_at, updated_at)
                 VALUES (?1, 'host', 'w1', 'k1', 1, 'active', '{}', '[\"refresh.v1\"]', ?2, ?2)",
                params![worker.hex(), OLD_AT],
            )
            .unwrap();
            // Push real outbox rows via `cs::outbox_push`, which serializes `wire::WireCommand`.
            cs::outbox_push(c, &principal, crate::execution::wire::Lane::Run, Some(attempt), Some(1), prep_cmd, OLD_AT).unwrap();
            cs::outbox_push(c, &principal, crate::execution::wire::Lane::Run, Some(attempt), Some(1), refresh_cmd, OLD_AT).unwrap();
            let acked_wc = cs::outbox_push(c, &principal, crate::execution::wire::Lane::Run, Some(attempt), Some(1), acked_cmd, OLD_AT).unwrap();
            c.execute("UPDATE exec_outbox SET state = 'acked' WHERE principal = ?1 AND cmd_seq = ?2", params![principal, acked_wc.cmd_seq as i64]).unwrap();
            c.execute(
                "INSERT INTO exec_record_outbox (seq, docket, kind, data, blobs, run_id, queued_at)
                 VALUES (1, 'S-1', 'observed', '{}', ?1, ?2, ?3)",
                params![serde_json::to_string(&vec![rec_outbox_blob.as_str()]).unwrap(), run.hex(), OLD_AT],
            )
            .unwrap();
            c.execute(
                "INSERT INTO team_outbox (docket, id, envelope, status, created_at)
                 VALUES ('ACME-1', 'sha256:team1', ?1, 'queued', ?2)",
                params![serde_json::to_string(&team_env).unwrap(), OLD_AT],
            )
            .unwrap();
        }

        let removed = gc_blobs(store.conn(), CUTOFF).unwrap();
        assert_eq!(removed, 1, "only the acked outbox bundle should be collected");
        assert!(store.has_blob(prep_bundle.hex()).unwrap(), "pending WireCommand::Prepare bundle preserved");
        assert!(store.has_blob(refresh_bundle.hex()).unwrap(), "pending WireCommand::Refresh bundle preserved");
        assert!(store.has_blob(rec_outbox_blob.hex()).unwrap(), "exec_record_outbox blob preserved");
        assert!(store.has_blob(team_blob.hex()).unwrap(), "team_outbox envelope blob preserved");
        assert!(!store.has_blob(acked_bundle.hex()).unwrap(), "acked outbox bundle collected");
    }
}
