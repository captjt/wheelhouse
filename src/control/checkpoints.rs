//! Control-plane checkpoint admission, verification and blob GC
//! (docs/fleet-v2.md §26.5, §29.4, M4r1-B5, M4r1-S6, r2-N4).
//!
//! - [`take`] admits `EventBody::CheckpointReady` into `exec_checkpoints` as
//!   `pending`.
//! - [`verify`] runs off the hub lock: checks every blob's presence, digest
//!   and size; fetches the bundle into the control plane's own clone and checks
//!   `tip` descends from `base`; checks out a scratch worktree at `tip`,
//!   applies the tar, deletions and exclusions, and recomputes §26.5's
//!   `tree_digest`. Under the lock, marks `verified` and advances
//!   `exec_lineages.checkpoint` only for the current generation and a creator
//!   that is `last_writer` or has a higher `lineage_seq`.
//! - [`pinned_blobs`] and [`gc_blobs`] ensure blob GC always preserves every
//!   lineage's current checkpoint manifest and its referenced blobs (r1-S2).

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
/// transaction (§26.5, §28.1). Inserts a `pending` row in `exec_checkpoints`
/// only when the attempt's workspace key names `:writable:<cp.lineage>`,
/// `cp.repo` equals the lineage's repo, and `cp.generation` equals the
/// lineage's current generation; otherwise stores the event `late` and never
/// runs hub scratch verification for it (r1-B2).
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
    // Tie the checkpoint to the attempt's own lineage, repo, and current generation (r1-B2).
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

/// Verify a `pending` checkpoint off the hub lock (§26.5, M4r1-S6).
pub async fn verify(shared: &Shared, digest: &Digest) -> Result<VerifyOutcome> {
    let settings = bundles::current_settings();
    verify_with(shared, &settings, digest).await
}

/// `verify` with explicit clone [`Settings`]. Large blob reads and SHA-256
/// hashes run off the hub lock via [`Store::readers`] (r1-SF4).
pub async fn verify_with(shared: &Shared, settings: &Settings, digest: &Digest) -> Result<VerifyOutcome> {
    // Step 1a: quick metadata check under the lock (no large reads or hashes).
    let (readers, lin_meta, mem_fallback) = {
        let core = shared.lock();
        let c = core.store.conn();
        type Row = (String, String, u32, String, u32);
        let row: Option<Row> = c
            .query_row("SELECT state, lineage, generation, run_id, n FROM exec_checkpoints WHERE digest = ?1", [digest.as_str()], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .optional()?;
        let Some((state, row_lin, row_gen, run_s, n)) = row else {
            return Ok(VerifyOutcome::Skipped);
        };
        if state != "pending" {
            return Ok(VerifyOutcome::Skipped);
        }
        let Ok(run_id) = RunId::parse(&run_s) else {
            return mark_refused(shared, digest, ReasonCode::IdentityConflict);
        };
        let creator = AttemptRef { run: run_id, n };
        let lin_row: Option<(String, u32)> = c.query_row("SELECT repo, generation FROM exec_lineages WHERE lineage = ?1", [&row_lin], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        let Some((lin_repo, lin_gen)) = lin_row else {
            return mark_refused(shared, digest, ReasonCode::IdentityConflict);
        };
        if row_gen != lin_gen || !attempt_matches_lineage(c, creator, &lin_repo, &row_lin)? {
            return mark_refused(shared, digest, ReasonCode::IdentityConflict);
        }
        let readers = core.store.readers();
        // In-memory test stores have no file for `Readers` to open; read the
        // raw blob bytes without hashing so hashing still runs off-lock.
        let mem = if readers.read(|_| Ok(())).ok().flatten().is_none() {
            let Some(cp_bytes) = core.store.blob(digest.hex())? else {
                return mark_refused(shared, digest, ReasonCode::CheckpointIncomplete);
            };
            let Ok(cp) = serde_json::from_slice::<Checkpoint>(&cp_bytes) else {
                return mark_refused(shared, digest, ReasonCode::CheckpointIncomplete);
            };
            let Some(bundle_bytes) = core.store.blob(cp.bundle.digest.hex())? else {
                return mark_refused(shared, digest, ReasonCode::CheckpointIncomplete);
            };
            let tar_bytes = match &cp.files {
                Some(fd) => {
                    let Some(b) = core.store.blob(fd.hex())? else {
                        return mark_refused(shared, digest, ReasonCode::CheckpointIncomplete);
                    };
                    Some(b)
                }
                None => None,
            };
            Some((cp_bytes, bundle_bytes, tar_bytes))
        } else {
            None
        };
        (readers, (row_lin, lin_repo, lin_gen, creator), mem)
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
    // (lifting a step-2 park if the home worker is online, r1-SF9).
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
    let Some(clone) = settings.resolve_clone(&cp.repo) else {
        say!("checkpoints: no control-plane clone for {} to verify {digest_hex}", cp.repo);
        return Err(ReasonCode::CheckpointIncomplete);
    };
    let lock = bundles::clone_lock(&clone);
    let _held = lock.lock().unwrap_or_else(|e| e.into_inner());

    // §26.5 step 3: scratch worktree under `<WH_STATE>/checkpoints/<digest>`
    // (cleaned up before returning). Use a unique subdir inside it if concurrent
    // verifications ever touch the same digest; in tests when `WH_STATE` isn't
    // overridden, keep it under `temp_dir` so live `~/.local/state/wheelhouse`
    // is never touched.
    let base_dir = if std::env::var_os("WH_STATE").is_some() {
        crate::paths::state_dir().join("checkpoints")
    } else if cfg!(test) {
        std::env::temp_dir().join("wh-test-checkpoints")
    } else {
        crate::paths::state_dir().join("checkpoints")
    };
    let tmp_dir = base_dir.join(digest_hex);
    if tmp_dir.exists() {
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
    if std::fs::create_dir_all(&tmp_dir).is_err() {
        return Err(ReasonCode::CheckpointIncomplete);
    }
    let bundle_file = tmp_dir.join("cp.bundle");
    if std::fs::write(&bundle_file, bundle_bytes).is_err() {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        return Err(ReasonCode::CheckpointIncomplete);
    }

    let Some((src_ref, _)) = cp.bundle.refs.iter().next() else {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        return Err(ReasonCode::CheckpointIncomplete);
    };
    let target_ref = format!("refs/wh/checkpoints/{digest_hex}");
    let refspec = format!("+{src_ref}:{target_ref}");
    let bundle_str = bundle_file.to_string_lossy().into_owned();

    // `git fetch <bundle>` verifies the bundle against the clone's objects.
    if let Err(e) = bundles::run_git(&settings.git, &settings.env, &clone, &["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", &bundle_str, &refspec]) {
        say!("checkpoints: bundle fetch failed for {digest_hex}: {e:#}");
        let _ = std::fs::remove_dir_all(&tmp_dir);
        return Err(ReasonCode::CheckpointIncomplete);
    }

    // Verify fetched ref equals `cp.tip` and descends from `cp.base`.
    let got_tip = bundles::run_git(&settings.git, &settings.env, &clone, &["rev-parse", &target_ref]).map(|s| s.trim().to_string()).unwrap_or_default();
    if got_tip != cp.tip.as_str() {
        say!("checkpoints: bundle tip {got_tip} != manifest tip {} for {digest_hex}", cp.tip);
        let _ = std::fs::remove_dir_all(&tmp_dir);
        return Err(ReasonCode::CheckpointMismatch);
    }
    if bundles::run_git(&settings.git, &settings.env, &clone, &["merge-base", "--is-ancestor", cp.base.as_str(), cp.tip.as_str()]).is_err() {
        say!("checkpoints: tip {} does not descend from base {} for {digest_hex}", cp.tip, cp.base);
        let _ = std::fs::remove_dir_all(&tmp_dir);
        return Err(ReasonCode::CheckpointMismatch);
    }

    // Scratch worktree at `cp.tip` to recompute tree digest (§26.5 step 3, r4-Nit: disable LFS smudge).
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
        let _ = std::fs::remove_dir_all(&tmp_dir);
        return Err(ReasonCode::CheckpointIncomplete);
    }

    let verified = crate::worker::checkpoint::apply_and_verify(&wt, cp, tar_bytes);

    // Clean up scratch worktree and prune stale admin entries before returning (r2-Nit).
    let _ = bundles::run_git(&settings.git, &settings.env, &clone, &["worktree", "remove", "-f", "-f", &wt_str]);
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let _ = bundles::run_git(&settings.git, &settings.env, &clone, &["worktree", "prune"]);

    match verified {
        Ok(_) => Ok(()),
        Err(refusal) => {
            say!("checkpoints: tree verification failed for {digest_hex}: {}", refusal.detail);
            Err(refusal.reason)
        }
    }
}

/// §26.5 pointer rule (M4r1-B5, r2-N4): move `exec_lineages.checkpoint` only if:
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
    // the pointer moves to a verified checkpoint while its home is online (r1-SF9).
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

/// Every blob digest (bare lowercase hex) that must be kept by blob GC:
/// - every lineage's current `exec_lineages.checkpoint` manifest and its
///   `bundle` and `files` blobs (M4-A Round 4 / r1-S2);
/// - every verified/pending checkpoint of non-ended lineages;
/// - every admitted/late `exec_results` file and bundle blob;
/// - every `exec_receipts` blob;
/// - every `staged_images` blob.
pub fn pinned_blobs(c: &Connection) -> Result<BTreeSet<String>> {
    let mut keep = BTreeSet::new();
    let mut add_digest = |s: &str| {
        if let Ok(d) = Digest::parse(s) {
            keep.insert(d.hex().to_string());
        } else {
            let trimmed = s.trim_start_matches("sha256:").to_ascii_lowercase();
            if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
                keep.insert(trimmed);
            }
        }
    };

    // 1. Every lineage's current checkpoint manifest (even on ended lineages while the row exists),
    //    plus the bundle and files tar referenced inside that manifest.
    let mut st = c.prepare("SELECT checkpoint FROM exec_lineages WHERE checkpoint IS NOT NULL")?;
    let lin_cps: Vec<String> = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    for cp_str in lin_cps {
        add_digest(&cp_str);
        if let Ok(d) = Digest::parse(&cp_str)
            && let Some(raw) = c.query_row("SELECT bytes FROM blobs WHERE digest = ?1", [d.hex()], |r| r.get::<_, Vec<u8>>(0)).optional()?
            && let Ok(cp) = serde_json::from_slice::<Checkpoint>(&raw)
        {
            add_digest(cp.bundle.digest.as_str());
            if let Some(f) = &cp.files {
                add_digest(f.as_str());
            }
        }
    }

    // 2. Checkpoints of active (non-ended) lineages.
    let mut st = c.prepare(
        "SELECT c.digest, c.files FROM exec_checkpoints c JOIN exec_lineages l ON l.lineage = c.lineage
         WHERE l.state <> 'ended' AND c.state IN ('pending', 'verified')",
    )?;
    let cp_rows: Vec<(String, Option<String>)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    for (d, f) in cp_rows {
        add_digest(&d);
        if let Some(f) = f {
            add_digest(&f);
        }
    }

    // 3. Result files and return bundles.
    let mut st = c.prepare("SELECT files, bundle FROM exec_results")?;
    let res_rows: Vec<(String, Option<String>)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    for (files_json, bundle_json) in res_rows {
        if let Ok(files) = serde_json::from_str::<Vec<crate::execution::wire::FileRef>>(&files_json) {
            for f in files {
                add_digest(f.digest.as_str());
            }
        }
        if let Some(bj) = bundle_json
            && let Ok(b) = serde_json::from_str::<crate::execution::workspace::ReturnBundle>(&bj)
        {
            add_digest(b.digest.as_str());
        }
    }

    // 4. Receipts and staged images.
    let mut st = c.prepare("SELECT digest FROM exec_receipts")?;
    for d in st.query_map([], |r| r.get::<_, String>(0))?.flatten() {
        add_digest(&d);
    }
    let mut st = c.prepare("SELECT digest FROM staged_images")?;
    for d in st.query_map([], |r| r.get::<_, String>(0))?.flatten() {
        add_digest(&d);
    }

    Ok(keep)
}

/// Garbage-collect unreferenced blobs older than `older_than` (RFC 3339),
/// always preserving [`pinned_blobs`] (including every lineage's current
/// checkpoint manifest, r1-S2) and any blob referenced by record entries.
pub fn gc_blobs(c: &Connection, older_than: &str) -> Result<usize> {
    let mut pinned = pinned_blobs(c)?;
    // Also preserve blobs referenced by record entries.
    let mut st = c.prepare("SELECT envelope FROM entries")?;
    for env_str in st.query_map([], |r| r.get::<_, String>(0))?.flatten() {
        if let Ok(env) = serde_json::from_str::<crate::record::Envelope>(&env_str)
            && let Ok(bytes) = env.payload_bytes()
            && let Ok(e) = serde_json::from_slice::<crate::record::Entry>(&bytes)
        {
            for b in e.blobs {
                pinned.insert(b.trim_start_matches("sha256:").to_ascii_lowercase());
            }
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

/// Periodic hourly blob GC task, supervised beside compaction in `main.rs`
/// (§26.5, r1-S2, r1-Nit). Removes unpinned blobs older than 24 h while always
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
/// never invoke Git LFS smudge/process filters (r4-Nit).
fn no_lfs_env(env: &[(String, String)]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = env.iter().filter(|(k, _)| k != "GIT_LFS_SKIP_SMUDGE").cloned().collect();
    out.push(("GIT_LFS_SKIP_SMUDGE".into(), "1".into()));
    out
}
