//! Worker-side checkpoint cutting, packing, restoration and recovery
//! (docs/fleet-v2.md §26.5, §29.4, r2-N7).
//!
//! - [`pack`] delegates to `execution::workspace::pack_ustar` so checkpoint
//!   tars match `m4/checkpoint.json` byte for byte.
//! - [`scan_worktree`] diffs a writable worktree against `tip`, filters
//!   dirty paths through `ustar_split`, records exclusions (`ignored`,
//!   `oversized`, `symlink_outside`, `lfs`, `submodule`), and computes
//!   §26.5's `tree_digest` over every file a restore produces.
//! - [`cut`] cuts the thin bundle (`base..HEAD`), packs the tar, uploads all
//!   three blobs, hits kill point `checkpoint.cut`, and journals
//!   `CheckpointReady` (gated by `checkpoints.v1`, V19).
//! - [`apply_and_verify`] applies a checkpoint's tar, deletions and
//!   exclusions to a clean worktree at `tip` and verifies the recomputed
//!   tree digest matches `cp.tree`.

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use super::Worker;
use super::safe_fs::{self, SafeFsError};
use super::workspace::Refusal;
use crate::execution::codes::ReasonCode;
use crate::execution::ids::{AttemptRef, ControlId, Digest, GitOid};
use crate::execution::wire::{EventBody, Lane, Stream};
use crate::execution::workspace::{CHECKPOINT_VERSION, Checkpoint, ExcludeWhy, Excluded, FileChange, ReturnBundle, pack_ustar, tree_digest, ustar_split};

/// Maximum size of a single dirty file carried in a checkpoint tar (§26.5): 25 MiB.
pub const MAX_FILE_BYTES: u64 = 25 * 1024 * 1024;

/// `wj_meta` key prefix for pending checkpoint cuts that survive `checkpoint.cut` crashes.
pub const PENDING_PREFIX: &str = "cp.pending.";

const QUIET: [&str; 4] = ["-c", "maintenance.auto=false", "-c", "gc.auto=0"];

/// Pack `(path, mode, bytes)` entries into §26.5's reproducible POSIX ustar
/// tar (r2-N7). Reproduces `m4/checkpoint.json`'s tar byte for byte.
pub fn pack<'a>(entries: impl IntoIterator<Item = (&'a str, u32, &'a [u8])>) -> Result<Vec<u8>> {
    pack_ustar(entries).map_err(|e| anyhow!("{e}"))
}

/// Unpack a POSIX ustar tar written by [`pack`] into `path -> bytes`.
pub fn unpack_ustar(tar: &[u8]) -> Result<BTreeMap<String, Vec<u8>>> {
    if tar.len() < 1024 || !tar.len().is_multiple_of(512) {
        bail!("checkpoint tar has invalid length {}", tar.len());
    }
    let mut out = BTreeMap::new();
    let mut off = 0usize;
    while off + 512 <= tar.len() {
        let hdr = &tar[off..off + 512];
        if hdr.iter().all(|&b| b == 0) {
            break;
        }
        if &hdr[257..263] != b"ustar\0" || &hdr[263..265] != b"00" {
            bail!("tar entry at offset {off} is not POSIX ustar");
        }
        let stored_chk = parse_octal(&hdr[148..156]).with_context(|| format!("tar checksum at {off}"))? as u32;
        let calc_chk: u32 = hdr.iter().enumerate().map(|(i, &b)| u32::from(if (148..156).contains(&i) { b' ' } else { b })).sum();
        if stored_chk != calc_chk {
            bail!("tar checksum mismatch at offset {off}: stored {stored_chk:o}, got {calc_chk:o}");
        }
        let name = c_str(&hdr[..100])?;
        let prefix = c_str(&hdr[345..500])?;
        let path = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
        let _ = safe_rel_path(&path)?;
        let size = parse_octal(&hdr[124..136]).with_context(|| format!("tar size for {path}"))? as usize;
        off += 512;
        if off.checked_add(size).is_none_or(|end| end > tar.len()) {
            bail!("tar entry {path} truncated (size {size})");
        }
        let data = tar[off..off + size].to_vec();
        out.insert(path, data);
        let padded = (size + 511) & !511;
        off += padded;
    }
    Ok(out)
}

fn c_str(slot: &[u8]) -> Result<String> {
    let end = slot.iter().position(|&b| b == 0).unwrap_or(slot.len());
    std::str::from_utf8(&slot[..end]).map(str::to_string).context("tar path is not UTF-8")
}

fn parse_octal(slot: &[u8]) -> Result<u64> {
    let end = slot.iter().position(|&b| b == 0).unwrap_or(slot.len());
    let s = std::str::from_utf8(&slot[..end])?.trim();
    if s.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(s, 8).with_context(|| format!("invalid octal field {s:?}"))
}

/// Whether a single path component names `.git` under case-insensitive,
/// Unicode-decomposed, HFS+-ignorable, NTFS trailing-dot, or alternate-stream rules.
pub fn is_dot_git_component(seg: &str) -> bool {
    safe_fs::is_dot_git_component(seg)
}

/// Whether `path` targets Wheelhouse's reserved `.tmp/inputs` folder.
pub(crate) fn is_tmp_inputs_path(path: &str) -> bool {
    path == ".tmp/inputs" || path.starts_with(".tmp/inputs/")
}

/// Validate a workspace-relative file path strictly against its normalized form.
pub fn safe_rel_path(path: &str) -> Result<PathBuf> {
    let segs = safe_fs::validate_rel_path(path).map_err(|e| anyhow!("{e}"))?;
    let mut out = PathBuf::new();
    for s in segs {
        out.push(s);
    }
    Ok(out)
}

/// Walk every parent component of `rel` under `root` with `symlink_metadata`
/// (retained temporarily until `results.rs` switches to `safe_fs`).
pub fn ensure_no_symlink_ancestors(root: &Path, rel: &Path, create_parents: bool) -> std::result::Result<PathBuf, Refusal> {
    let mut segs: Vec<&std::ffi::OsStr> = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(seg) => segs.push(seg),
            _ => {
                return Err(Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: format!("path {} contains disallowed component", rel.display()) });
            }
        }
    }
    if segs.is_empty() {
        return Err(Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: "empty relative path".into() });
    }
    let (leaf, parents) = segs.split_last().expect("non-empty");
    let mut cur = root.to_path_buf();
    let mut missing = false;
    for seg in parents {
        cur.push(seg);
        if missing {
            continue;
        }
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: format!("path {} traverses a symlink parent", rel.display()) });
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: format!("path {} has a non-directory parent", rel.display()) });
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if create_parents {
                    std::fs::create_dir(&cur).map_err(|e| Refusal { reason: ReasonCode::PrepareFailed, permanent: false, detail: e.to_string() })?;
                } else {
                    missing = true;
                }
            }
            Err(e) => {
                return Err(Refusal { reason: ReasonCode::PrepareFailed, permanent: false, detail: e.to_string() });
            }
        }
    }
    cur.push(leaf);
    Ok(cur)
}

fn map_apply_fs_err(err: SafeFsError) -> Refusal {
    match err {
        SafeFsError::NameTooLong(d) => Refusal { reason: ReasonCode::InvalidInput, permanent: true, detail: d },
        SafeFsError::InvalidPath(d)
        | SafeFsError::SymlinkParent(d)
        | SafeFsError::SymlinkLeaf(d)
        | SafeFsError::HardLink(d)
        | SafeFsError::NotRegularFile(d)
        | SafeFsError::IsDirectory(d)
        | SafeFsError::EscapesRoot(d) => Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: d },
        SafeFsError::Oversized { path, limit } => {
            Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: format!("file {path} exceeds limit of {limit} bytes") }
        }
        SafeFsError::NotFound => Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: "path not found".into() },
        SafeFsError::Io(e) => Refusal { reason: ReasonCode::PrepareFailed, permanent: false, detail: e.to_string() },
    }
}

/// Walk `worktree` via `safe_fs` (skipping only top-level `.git`; `.tmp/inputs`
/// is checked) and refuse any symlink whose real-filesystem resolution leaves
/// `worktree`, touches `.git`, or has `..` after a missing component (r4-B1-r3).
pub fn verify_worktree_symlinks(worktree: &Path) -> std::result::Result<(), Refusal> {
    let root = safe_fs::Root::open(worktree).map_err(map_apply_fs_err)?;
    root.verify_all_symlinks().map_err(map_apply_fs_err)
}

/// Whether a symlink at `link_rel` inside `root` pointing to `target` stays
/// within `root` when resolved against the real filesystem via `safe_fs`.
pub fn symlink_stays_inside(root: &Path, link_rel: &Path, target: &Path) -> bool {
    let Ok(r) = safe_fs::Root::open(root) else {
        return false;
    };
    r.symlink_resolves_inside(link_rel, target)
}

fn run_git(git: &Path, env: &[(String, String)], dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let mut cmd = Command::new(git);
    cmd.arg("-C").arg(dir).args(QUIET).args(args);
    cmd.env("GIT_TERMINAL_PROMPT", "0").env("GIT_OPTIONAL_LOCKS", "0").env("LC_ALL", "C");
    for v in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY"] {
        cmd.env_remove(v);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().with_context(|| format!("running {} in {}", git.display(), dir.display()))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("git {} failed: {}", args.first().copied().unwrap_or_default(), err.trim());
    }
    Ok(out.stdout)
}

/// Result of scanning a worktree against `tip`.
#[derive(Debug)]
pub struct Scanned {
    pub dirty: Vec<FileChange>,
    /// Bytes for every `FileChange::Write`, keyed by path.
    pub write_bytes: BTreeMap<String, (u32, Vec<u8>)>,
    pub excluded: Vec<Excluded>,
    pub tree: Digest,
}

/// Scan `worktree` against `tip` via `safe_fs`: compute `dirty`, `excluded`,
/// tar inputs, and §26.5's `tree_digest` over every file a restore produces.
///
/// Every file read goes through [`safe_fs::Root::read_scan_entry`] (no symlink
/// parents, `O_NOFOLLOW | O_NONBLOCK`, regular files only, `nlink <= 1`).
/// Symlinked parents (including under `.tmp/inputs/**`) are recorded as
/// `ExcludeWhy::SymlinkOutside` and never read (r4-B-cut). Hard links and
/// non-regular files (FIFOs, devices, sockets) are refused immediately (r4-SF2, r4-SF3).
pub fn scan_worktree(worktree: &Path, git: &Path, env: &[(String, String)], tip: &GitOid) -> Result<Scanned> {
    let root = safe_fs::Root::open(worktree).map_err(|e| anyhow!("opening worktree {}: {e}", worktree.display()))?;

    // 1. Tracked entries at tip: `git ls-tree -r -z <tip>` -> "<mode> <type> <oid>\t<path>\0"
    let raw_tree = run_git(git, env, worktree, &["ls-tree", "-r", "-z", tip.as_str()])?;
    let mut tracked: BTreeMap<String, (u32, String)> = BTreeMap::new();
    let mut excluded_map: BTreeMap<String, ExcludeWhy> = BTreeMap::new();

    for rec in raw_tree.split(|&b| b == 0) {
        if rec.is_empty() {
            continue;
        }
        let s = std::str::from_utf8(rec).context("non-UTF-8 path in git tree")?;
        let Some((meta, path)) = s.split_once('\t') else { continue };
        let mut parts = meta.split_whitespace();
        let mode_str = parts.next().unwrap_or_default();
        let _kind = parts.next().unwrap_or_default();
        let oid = parts.next().unwrap_or_default();
        let mode = u32::from_str_radix(mode_str, 8).unwrap_or(0o100644);
        if mode == 0o160000 {
            excluded_map.insert(path.to_string(), ExcludeWhy::Submodule);
            continue;
        }
        tracked.insert(path.to_string(), (mode, oid.to_string()));
    }

    // 2. Ignored files -> ExcludeWhy::Ignored (skip Wheelhouse's own `.tmp/inputs/`).
    let raw_ignored = run_git(git, env, worktree, &["ls-files", "--others", "--ignored", "--exclude-standard", "-z"])?;
    for rec in raw_ignored.split(|&b| b == 0) {
        if rec.is_empty() {
            continue;
        }
        let path = std::str::from_utf8(rec).context("non-UTF-8 ignored path")?;
        if is_tmp_inputs_path(path) {
            continue;
        }
        excluded_map.entry(path.to_string()).or_insert(ExcludeWhy::Ignored);
    }

    // 3. Untracked non-ignored files (M4r1-S5: carried unless excluded).
    let raw_untracked = run_git(git, env, worktree, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    let mut untracked: BTreeSet<String> = BTreeSet::new();
    for rec in raw_untracked.split(|&b| b == 0) {
        if rec.is_empty() {
            continue;
        }
        let path = std::str::from_utf8(rec).context("non-UTF-8 untracked path")?;
        if is_tmp_inputs_path(path) {
            continue;
        }
        untracked.insert(path.to_string());
    }

    // 4. LFS check across tracked + untracked paths via `git check-attr filter`.
    let all_candidates: Vec<String> = tracked.keys().chain(untracked.iter()).cloned().collect();
    let lfs_paths = detect_lfs_paths(worktree, git, env, &all_candidates)?;
    for p in lfs_paths {
        excluded_map.insert(p, ExcludeWhy::Lfs);
    }

    let mut dirty = Vec::new();
    let mut write_bytes: BTreeMap<String, (u32, Vec<u8>)> = BTreeMap::new();
    let mut tree_entries: Vec<(u32, Digest, String)> = Vec::new();

    // 5. Walk tracked files via `safe_fs`.
    for (path, (tip_mode, tip_oid)) in &tracked {
        if excluded_map.contains_key(path) {
            continue;
        }
        let (mode, bytes) = match read_worktree_entry(&root, path)? {
            EntryRead::Ok(m, b) => (m, b),
            EntryRead::Missing => {
                if !is_tmp_inputs_path(path) {
                    dirty.push(FileChange::Delete { path: path.clone() });
                }
                continue;
            }
            EntryRead::Excluded(why) => {
                excluded_map.insert(path.clone(), why);
                continue;
            }
        };
        // Scan and restore agree on leaving `.tmp/inputs` out of the tree (r4-SF4);
        // symlinked parents under `.tmp/inputs/**` were already recorded excluded above.
        if is_tmp_inputs_path(path) {
            continue;
        }
        let tip_bytes = run_git(git, env, worktree, &["cat-file", "blob", tip_oid])?;
        let changed = mode != *tip_mode || bytes != tip_bytes;
        if changed {
            if ustar_split(path).is_none() {
                excluded_map.insert(path.clone(), ExcludeWhy::Oversized);
                continue;
            }
            let d = Digest::of(&bytes);
            dirty.push(FileChange::Write { path: path.clone(), mode, digest: d.clone(), bytes: bytes.len() as u64, untracked: false });
            write_bytes.insert(path.clone(), (mode, bytes));
            tree_entries.push((mode, d, path.clone()));
        } else {
            let d = Digest::of(&bytes);
            tree_entries.push((mode, d, path.clone()));
        }
    }

    // 6. Walk untracked non-ignored files via `safe_fs`.
    for path in &untracked {
        if excluded_map.contains_key(path) || tracked.contains_key(path) || is_tmp_inputs_path(path) {
            continue;
        }
        let (mode, bytes) = match read_worktree_entry(&root, path)? {
            EntryRead::Ok(m, b) => (m, b),
            EntryRead::Missing => continue,
            EntryRead::Excluded(why) => {
                excluded_map.insert(path.clone(), why);
                continue;
            }
        };
        if ustar_split(path).is_none() {
            excluded_map.insert(path.clone(), ExcludeWhy::Oversized);
            continue;
        }
        let d = Digest::of(&bytes);
        dirty.push(FileChange::Write { path: path.clone(), mode, digest: d.clone(), bytes: bytes.len() as u64, untracked: true });
        write_bytes.insert(path.clone(), (mode, bytes));
        tree_entries.push((mode, d, path.clone()));
    }

    dirty.sort_by(|a, b| change_path(a).as_bytes().cmp(change_path(b).as_bytes()));
    let excluded: Vec<Excluded> = excluded_map.into_iter().map(|(path, why)| Excluded { path, why }).collect();
    let tree = tree_digest(tree_entries.iter().map(|(m, d, p)| (*m, d, p.as_str())));

    Ok(Scanned { dirty, write_bytes, excluded, tree })
}

fn change_path(c: &FileChange) -> &str {
    match c {
        FileChange::Write { path, .. } | FileChange::Delete { path } => path,
    }
}

enum EntryRead {
    Ok(u32, Vec<u8>),
    Missing,
    Excluded(ExcludeWhy),
}

fn read_worktree_entry(root: &safe_fs::Root, rel: &str) -> Result<EntryRead> {
    match root.read_scan_entry(rel, MAX_FILE_BYTES) {
        Ok(safe_fs::ScannedEntry::Missing) => Ok(EntryRead::Missing),
        Ok(safe_fs::ScannedEntry::Symlink { target }) => {
            if !root.symlink_resolves_inside(Path::new(rel), &target) {
                return Ok(EntryRead::Excluded(ExcludeWhy::SymlinkOutside));
            }
            let bytes = target.to_string_lossy().as_bytes().to_vec();
            if bytes.len() as u64 > MAX_FILE_BYTES {
                return Ok(EntryRead::Excluded(ExcludeWhy::Oversized));
            }
            Ok(EntryRead::Ok(0o120000, bytes))
        }
        Ok(safe_fs::ScannedEntry::Regular { mode, bytes }) => Ok(EntryRead::Ok(mode, bytes)),
        Err(SafeFsError::SymlinkParent(_)) => Ok(EntryRead::Excluded(ExcludeWhy::SymlinkOutside)),
        Err(SafeFsError::Oversized { .. }) => Ok(EntryRead::Excluded(ExcludeWhy::Oversized)),
        Err(SafeFsError::IsDirectory(_)) => Ok(EntryRead::Missing),
        Err(SafeFsError::HardLink(msg)) => bail!("refusing hard-linked file in worktree: {msg}"),
        Err(SafeFsError::NotRegularFile(msg)) => bail!("refusing non-regular file in worktree: {msg}"),
        Err(e) => Err(anyhow!("scanning {rel}: {e}")),
    }
}

fn detect_lfs_paths(worktree: &Path, git: &Path, env: &[(String, String)], paths: &[String]) -> Result<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    if paths.is_empty() {
        return Ok(out);
    }
    let mut cmd = Command::new(git);
    cmd.arg("-C").arg(worktree).args(QUIET).args(["check-attr", "filter", "--stdin", "-z"]);
    cmd.env("GIT_TERMINAL_PROMPT", "0").env("GIT_OPTIONAL_LOCKS", "0").env("LC_ALL", "C");
    for v in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY"] {
        cmd.env_remove(v);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().context("spawning git check-attr")?;
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        for p in paths {
            let _ = stdin.write_all(p.as_bytes());
            let _ = stdin.write_all(&[0]);
        }
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Ok(out);
    }
    // `check-attr -z` outputs 3 NUL-terminated fields per item: <path>\0<attr>\0<value>\0
    let mut fields = output.stdout.split(|&b| b == 0);
    while let (Some(p), Some(attr), Some(val)) = (fields.next(), fields.next(), fields.next()) {
        if p.is_empty() {
            break;
        }
        if attr == b"filter"
            && val == b"lfs"
            && let Ok(ps) = std::str::from_utf8(p)
        {
            out.insert(ps.to_string());
        }
    }
    Ok(out)
}

/// Apply `cp` (its `dirty` writes/deletions and `excluded` removals) onto a
/// clean worktree checked out at `cp.tip` via `safe_fs`, then verify every
/// symlink in the resulting worktree and recompute §26.5's `tree_digest`
/// against `cp.tree`.
pub fn apply_and_verify(worktree: &Path, cp: &Checkpoint, files_tar: Option<&[u8]>) -> std::result::Result<Digest, Refusal> {
    let root = safe_fs::Root::open(worktree).map_err(map_apply_fs_err)?;
    let has_writes = cp.dirty.iter().any(|c| matches!(c, FileChange::Write { .. }));
    let extracted = match (has_writes, files_tar) {
        (false, _) => BTreeMap::new(),
        (true, None) => return Err(Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: "checkpoint names dirty writes but has no files tar".into() }),
        (true, Some(bytes)) => {
            if let Some(want) = &cp.files
                && Digest::of(bytes) != *want
            {
                return Err(Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: "checkpoint files tar digest mismatch".into() });
            }
            unpack_ustar(bytes).map_err(|e| Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: format!("checkpoint tar invalid: {e}") })?
        }
    };

    // Validate every path, refuse `.tmp/inputs` entries, and verify all
    // checked-out symlinks before touching disk (r4-B1-r3).
    for change in &cp.dirty {
        let path = match change {
            FileChange::Delete { path } | FileChange::Write { path, .. } => path,
        };
        safe_fs::validate_rel_path(path).map_err(map_apply_fs_err)?;
        if is_tmp_inputs_path(path) {
            return Err(Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: format!("checkpoint path {path} targets reserved .tmp/inputs") });
        }
    }
    for ex in &cp.excluded {
        safe_fs::validate_rel_path(&ex.path).map_err(map_apply_fs_err)?;
        if is_tmp_inputs_path(&ex.path) {
            return Err(Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: format!("excluded path {} targets reserved .tmp/inputs", ex.path) });
        }
    }
    if root.lstat_exists(".tmp/inputs").map_err(map_apply_fs_err)? {
        return Err(Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: "tracked entries under .tmp/inputs are not allowed".into() });
    }
    root.verify_all_symlinks().map_err(map_apply_fs_err)?;

    // Pass 1: apply non-symlink writes and deletions relative to pinned dirfds.
    let mut deferred_symlinks: Vec<(&str, String)> = Vec::new();
    for change in &cp.dirty {
        match change {
            FileChange::Delete { path } => {
                root.remove_file_no_symlink(path).map_err(map_apply_fs_err)?;
            }
            FileChange::Write { path, mode, digest, bytes, .. } => {
                let Some(data) = extracted.get(path) else {
                    return Err(Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: format!("checkpoint tar is missing file {path}") });
                };
                if data.len() as u64 != *bytes || Digest::of(data) != *digest {
                    return Err(Refusal {
                        reason: ReasonCode::CheckpointMismatch,
                        permanent: true,
                        detail: format!("file {path} in checkpoint tar does not match manifest digest"),
                    });
                }
                if *mode == 0o120000 {
                    let target_str =
                        std::str::from_utf8(data).map_err(|e| Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: format!("symlink target: {e}") })?;
                    if safe_fs::target_touches_dot_git(Path::new(target_str)) {
                        return Err(Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: format!("symlink {path} target touches .git") });
                    }
                    deferred_symlinks.push((path.as_str(), target_str.to_string()));
                    continue;
                }
                let perm = if *mode & 0o111 != 0 { 0o755 } else { 0o644 };
                root.write_file(path, data, perm, false).map_err(map_apply_fs_err)?;
            }
        }
    }

    // Pass 2: remove excluded paths via dirfd walk (never following symlinks, refusing symlink leaves).
    for ex in &cp.excluded {
        root.remove_entry_recursive_no_symlink(&ex.path).map_err(map_apply_fs_err)?;
    }

    // Pass 3: apply symlink entries last via `symlinkat`.
    for (path, target_str) in &deferred_symlinks {
        if !root.symlink_resolves_inside(Path::new(path), Path::new(target_str)) {
            return Err(Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: format!("symlink {path} escapes worktree") });
        }
        root.create_symlink(path, target_str).map_err(map_apply_fs_err)?;
    }

    // Re-verify EVERY symlink in the worktree (tracked and checkpoint, `.tmp/inputs` included)
    // after the last pass and before computing the tree digest (r4-B1-r3).
    root.verify_all_symlinks().map_err(map_apply_fs_err)?;
    if root.lstat_exists(".tmp/inputs").map_err(map_apply_fs_err)? {
        return Err(Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: "tracked entries under .tmp/inputs are not allowed".into() });
    }

    let computed = compute_worktree_tree_from_root(&root).map_err(map_apply_fs_err)?;
    if computed != cp.tree {
        return Err(Refusal { reason: ReasonCode::CheckpointMismatch, permanent: true, detail: "restored tree differs from the checkpoint's".into() });
    }
    Ok(computed)
}

/// Compute §26.5's `tree_digest` over every file currently in `worktree`
/// (excluding `.git` lookalikes and `.tmp/inputs/`) via `safe_fs`.
pub fn compute_worktree_tree(worktree: &Path) -> Result<Digest> {
    let root = safe_fs::Root::open(worktree).map_err(|e| anyhow!("{e}"))?;
    compute_worktree_tree_from_root(&root).map_err(|e| anyhow!("{e}"))
}

fn compute_worktree_tree_from_root(root: &safe_fs::Root) -> std::result::Result<Digest, SafeFsError> {
    let walked = root.walk_tree()?;
    let mut entries: Vec<(u32, Digest, String)> = Vec::with_capacity(walked.len());
    for item in walked {
        match item {
            safe_fs::WalkedEntry::Regular { rel, mode, bytes } => {
                entries.push((mode, Digest::of(&bytes), rel));
            }
            safe_fs::WalkedEntry::Symlink { rel, target } => {
                let d = Digest::of(target.to_string_lossy().as_bytes());
                entries.push((0o120000, d, rel));
            }
        }
    }
    Ok(tree_digest(entries.iter().map(|(m, d, p)| (*m, d, p.as_str()))))
}

/// Persisted in `wj_meta` while a checkpoint cut is in progress so a crash at
/// `checkpoint.cut` re-cuts from the same worktree on recovery (§29.4).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PendingCut {
    pub control: ControlId,
    pub attempt: AttemptRef,
    pub lineage: String,
    pub generation: u32,
    pub repo: String,
    pub base: GitOid,
    pub worktree: String,
}

fn pending_key(control: ControlId, attempt: AttemptRef) -> String {
    format!("{PENDING_PREFIX}{control}.{attempt}")
}

/// Cut a checkpoint from `worktree`, upload its bundle, tar and manifest blobs,
/// hit kill point `checkpoint.cut`, and journal `CheckpointReady` (when the
/// control plane negotiated `checkpoints.v1`, V19). Returns the manifest digest.
pub async fn cut(worker: &Worker, pending: &PendingCut) -> Result<Digest> {
    let key = pending_key(pending.control, pending.attempt);
    let pending_json = serde_json::to_string(pending)?;
    worker.journal(|j| j.set_meta(&key, &pending_json))?;

    let wt = PathBuf::from(&pending.worktree);
    let git = worker.settings.workspace.git.clone();
    let env = worker.settings.workspace.env.clone();
    let base = pending.base.clone();
    let lineage = pending.lineage.clone();
    let docket = lineage.strip_prefix("build:").unwrap_or(&lineage).to_string();
    let ref_name = format!("refs/heads/wh/{docket}");

    let (tip, bundle_bytes, bundle_refs, scanned) = tokio::task::spawn_blocking(move || -> Result<_> {
        let tip_out = run_git(&git, &env, &wt, &["rev-parse", "HEAD"])?;
        let tip_str = String::from_utf8_lossy(&tip_out).trim().to_string();
        let tip = GitOid::parse(&tip_str).map_err(|e| anyhow!("invalid HEAD {tip_str:?}: {e}"))?;
        let (bundle_bytes, bundle_refs, _) = crate::control::bundles::cut_bundle(&wt, &git, &env, Some(&base), &tip, false, &ref_name)?;
        let scanned = scan_worktree(&wt, &git, &env, &tip)?;
        Ok((tip, bundle_bytes, bundle_refs, scanned))
    })
    .await
    .context("checkpoint cut task failed")??;

    // Upload bundle (`return_bundle`).
    let bundle_digest = worker.put_blob(pending.control, pending.attempt, "return_bundle", &bundle_bytes).await?;

    // Pack and upload dirty files tar (`checkpoint_files`), if any writes exist.
    let files_digest = if scanned.write_bytes.is_empty() {
        None
    } else {
        let tar_bytes = pack(scanned.write_bytes.iter().map(|(p, (m, b))| (p.as_str(), *m, b.as_slice())))?;
        Some(worker.put_blob(pending.control, pending.attempt, "checkpoint_files", &tar_bytes).await?)
    };

    let worker_id =
        worker.journal(|j| Ok(super::remote::Pin::all(j)?.into_iter().find(|p| p.control == pending.control).map(|p| p.worker))).ok().flatten().unwrap_or(worker.worker);
    let cp = Checkpoint {
        v: CHECKPOINT_VERSION,
        lineage: pending.lineage.clone(),
        generation: pending.generation,
        repo: pending.repo.clone(),
        base: pending.base.clone(),
        tip,
        bundle: ReturnBundle { digest: bundle_digest, bytes: bundle_bytes.len() as u64, base: pending.base.clone(), refs: bundle_refs },
        dirty: scanned.dirty,
        files: files_digest,
        excluded: scanned.excluded,
        tree: scanned.tree,
        creator: pending.attempt,
        worker: worker_id,
        at: crate::time::now_ms(),
    };
    let cp_bytes = serde_json::to_vec(&cp)?;
    let cp_digest = worker.put_blob(pending.control, pending.attempt, "checkpoint", &cp_bytes).await?;

    // §29.4 kill point: bundle & blobs uploaded, `CheckpointReady` not yet journaled.
    crate::fault::point("checkpoint.cut");

    // V19: journal `CheckpointReady` only when the control plane negotiated `checkpoints.v1`.
    let supports = worker.control_supports(pending.control, "checkpoints.v1");
    worker.tx(|t| {
        if supports {
            t.event(pending.control, &Stream::Attempt { attempt: pending.attempt }, Lane::Run, &EventBody::CheckpointReady { checkpoint: cp_digest.clone() })?;
        }
        t.forget_meta(&key)?;
        Ok(())
    })?;
    worker.events.notify_waiters();
    Ok(cp_digest)
}

/// Re-cut any pending checkpoint whose process crashed at `checkpoint.cut`
/// before `CheckpointReady` was journaled (§29.4).
pub async fn recover_pending(worker: &Worker) -> Result<Vec<Digest>> {
    let entries = worker.journal(|j| j.metas(PENDING_PREFIX))?;
    let mut out = Vec::new();
    for (key, val) in entries {
        let Ok(pending) = serde_json::from_str::<PendingCut>(&val) else {
            let _ = worker.journal(|j| j.forget_meta(&key));
            continue;
        };
        if !Path::new(&pending.worktree).is_dir() {
            let _ = worker.journal(|j| j.forget_meta(&key));
            continue;
        }
        match cut(worker, &pending).await {
            Ok(d) => out.push(d),
            Err(e) => say!("worker: recovering checkpoint for {}: {e:#}", pending.attempt),
        }
    }
    Ok(out)
}
