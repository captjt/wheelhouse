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
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use super::Worker;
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
/// Unicode-decomposed (NFD/NFKC), HFS+-ignorable, or NTFS trailing-dot rules
/// (r2-SF1).
pub fn is_dot_git_component(seg: &str) -> bool {
    let mut norm = String::with_capacity(seg.len());
    for ch in seg.chars() {
        if matches!(
            ch,
            '\u{00AD}'
                | '\u{0300}'..='\u{036F}'
                | '\u{1AB0}'..='\u{1AFF}'
                | '\u{1DC0}'..='\u{1DFF}'
                | '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{20D0}'..='\u{20FF}'
                | '\u{FE00}'..='\u{FE0F}'
                | '\u{FE20}'..='\u{FE2F}'
                | '\u{FEFF}'
        ) {
            continue;
        }
        let folded = match ch {
            '\u{0130}' | '\u{0131}' | '\u{FF29}' | '\u{FF49}' => 'i',
            '\u{FF0E}' | '\u{3002}' | '\u{FF61}' => '.',
            '\u{FF27}' | '\u{FF47}' => 'g',
            '\u{FF34}' | '\u{FF54}' => 't',
            c => c.to_ascii_lowercase(),
        };
        norm.push(folded);
    }
    let trimmed = norm.trim_end_matches(['.', ' ']);
    trimmed == ".git" || trimmed == "git~1"
}

/// Validate a workspace-relative file path strictly against its normalized form
/// (no leading `/`, no trailing `/` or `/.`, no `//`, no `.` or `..`, no NUL or `\`,
/// and no `.git` component under any case or Unicode normalization).
pub fn safe_rel_path(path: &str) -> Result<PathBuf> {
    if path.is_empty() || path.contains('\0') || path.contains('\\') || path.starts_with('/') || path.ends_with('/') {
        bail!("unsafe relative path {path:?}");
    }
    let mut rebuilt = PathBuf::new();
    for seg in path.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            bail!("unsafe relative path {path:?}");
        }
        if is_dot_git_component(seg) {
            bail!("path {path:?} touches .git");
        }
        let mut comps = Path::new(seg).components();
        match (comps.next(), comps.next()) {
            (Some(Component::Normal(s)), None) if s.to_str() == Some(seg) => rebuilt.push(s),
            _ => bail!("path {path:?} contains disallowed component"),
        }
    }
    if rebuilt.as_os_str().is_empty() || rebuilt.to_str() != Some(path) {
        bail!("path {path:?} is not normalized");
    }
    Ok(rebuilt)
}

/// Walk every parent component of `rel` under `root` with `symlink_metadata`
/// and refuse if any existing ancestor is a symlink (or non-directory). Always
/// returns a path rebuilt strictly from `Component::Normal` segments (never
/// `root.join(raw)`). When `create_parents` is true, creates missing parent
/// directories step by step.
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

/// Walk `worktree` after checkout and refuse any existing/tracked symlink whose
/// target resolves outside `worktree` (using [`symlink_stays_inside`]).
pub fn verify_worktree_symlinks(worktree: &Path) -> std::result::Result<(), Refusal> {
    fn walk(root: &Path, dir: &Path) -> std::result::Result<(), Refusal> {
        let rd = std::fs::read_dir(dir).map_err(|e| Refusal { reason: ReasonCode::PrepareFailed, permanent: false, detail: e.to_string() })?;
        for entry in rd {
            let entry = entry.map_err(|e| Refusal { reason: ReasonCode::PrepareFailed, permanent: false, detail: e.to_string() })?;
            let path = entry.path();
            let rel = path.strip_prefix(root).unwrap_or(&path);
            let rel_str = rel.to_string_lossy();
            if rel_str == ".git" || rel_str == ".tmp/inputs" || rel_str.starts_with(".tmp/inputs/") {
                continue;
            }
            let meta = std::fs::symlink_metadata(&path).map_err(|e| Refusal { reason: ReasonCode::PrepareFailed, permanent: false, detail: e.to_string() })?;
            if meta.file_type().is_symlink() {
                let target = std::fs::read_link(&path).map_err(|e| Refusal { reason: ReasonCode::PrepareFailed, permanent: false, detail: e.to_string() })?;
                if !symlink_stays_inside(root, rel, &target) {
                    return Err(Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: format!("tracked symlink {} escapes worktree", rel.display()) });
                }
            } else if meta.is_dir() {
                walk(root, &path)?;
            }
        }
        Ok(())
    }
    walk(worktree, worktree)
}

/// Whether a symlink at `link_rel` inside `root` pointing to `target` stays
/// within `root` when resolved against the real filesystem (canonicalizing the
/// parent and expanding every symlink encountered along `target`).
pub fn symlink_stays_inside(root: &Path, link_rel: &Path, target: &Path) -> bool {
    use std::collections::VecDeque;
    use std::ffi::OsString;

    #[derive(Clone)]
    enum Seg {
        Root,
        Parent,
        Normal(OsString),
    }

    fn push_components(out: &mut Vec<Seg>, p: &Path) -> bool {
        for c in p.components() {
            match c {
                Component::RootDir => out.push(Seg::Root),
                Component::CurDir => {}
                Component::ParentDir => out.push(Seg::Parent),
                Component::Normal(s) => out.push(Seg::Normal(s.to_os_string())),
                Component::Prefix(_) => return false,
            }
        }
        true
    }

    if target.as_os_str().is_empty() {
        return false;
    }
    let Ok(canon_root) = std::fs::canonicalize(root) else {
        return false;
    };
    let parent_path = match link_rel.parent() {
        Some(p) if !p.as_os_str().is_empty() => root.join(p),
        _ => root.to_path_buf(),
    };
    if ensure_no_symlink_ancestors(root, link_rel, false).is_err() {
        return false;
    }
    let Ok(canon_parent) = std::fs::canonicalize(&parent_path) else {
        return false;
    };
    if !canon_parent.starts_with(&canon_root) {
        return false;
    }

    let mut initial = Vec::new();
    if !push_components(&mut initial, target) {
        return false;
    }
    let mut queue: VecDeque<Seg> = initial.into();
    let mut cur = canon_parent;
    let mut hops: usize = 0;

    while let Some(seg) = queue.pop_front() {
        match seg {
            Seg::Root => {
                cur = PathBuf::from("/");
            }
            Seg::Parent => {
                let was_inside = cur.starts_with(&canon_root);
                if !cur.pop() {
                    return false;
                }
                if was_inside && !cur.starts_with(&canon_root) {
                    return false;
                }
            }
            Seg::Normal(s) => {
                cur.push(s);
                if let Ok(meta) = std::fs::symlink_metadata(&cur)
                    && meta.file_type().is_symlink()
                {
                    hops += 1;
                    if hops > 40 {
                        return false;
                    }
                    let Ok(link_target) = std::fs::read_link(&cur) else {
                        return false;
                    };
                    cur.pop();
                    let mut expanded = Vec::new();
                    if !push_components(&mut expanded, &link_target) {
                        return false;
                    }
                    for s in expanded.into_iter().rev() {
                        queue.push_front(s);
                    }
                }
            }
        }
    }

    cur.starts_with(&canon_root)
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

/// Scan `worktree` against `tip`: compute `dirty`, `excluded`, tar inputs, and
/// §26.5's `tree_digest` over every file a restore produces.
pub fn scan_worktree(worktree: &Path, git: &Path, env: &[(String, String)], tip: &GitOid) -> Result<Scanned> {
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
        if path.starts_with(".tmp/inputs/") {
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
        if path.starts_with(".tmp/inputs/") {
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

    // 5. Walk tracked files.
    for (path, (tip_mode, tip_oid)) in &tracked {
        if excluded_map.contains_key(path) {
            continue;
        }
        let full = worktree.join(path);
        let meta = match std::fs::symlink_metadata(&full) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                dirty.push(FileChange::Delete { path: path.clone() });
                continue;
            }
            Err(e) => return Err(e).with_context(|| format!("stat {}", full.display())),
        };
        let (mode, bytes) = match read_worktree_entry(worktree, Path::new(path), &full, &meta)? {
            EntryRead::Ok(m, b) => (m, b),
            EntryRead::Excluded(why) => {
                excluded_map.insert(path.clone(), why);
                continue;
            }
        };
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

    // 6. Walk untracked non-ignored files.
    for path in &untracked {
        if excluded_map.contains_key(path) || tracked.contains_key(path) {
            continue;
        }
        let full = worktree.join(path);
        let Ok(meta) = std::fs::symlink_metadata(&full) else { continue };
        if meta.is_dir() {
            continue;
        }
        let (mode, bytes) = match read_worktree_entry(worktree, Path::new(path), &full, &meta)? {
            EntryRead::Ok(m, b) => (m, b),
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
    Excluded(ExcludeWhy),
}

fn read_worktree_entry(worktree: &Path, rel: &Path, full: &Path, meta: &std::fs::Metadata) -> Result<EntryRead> {
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(full).with_context(|| format!("readlink {}", full.display()))?;
        if !symlink_stays_inside(worktree, rel, &target) {
            return Ok(EntryRead::Excluded(ExcludeWhy::SymlinkOutside));
        }
        let bytes = target.to_string_lossy().as_bytes().to_vec();
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Ok(EntryRead::Excluded(ExcludeWhy::Oversized));
        }
        return Ok(EntryRead::Ok(0o120000, bytes));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Ok(EntryRead::Excluded(ExcludeWhy::Oversized));
    }
    let bytes = std::fs::read(full).with_context(|| format!("reading {}", full.display()))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Ok(EntryRead::Excluded(ExcludeWhy::Oversized));
    }
    let mode = if meta.mode() & 0o111 != 0 { 0o100755 } else { 0o100644 };
    Ok(EntryRead::Ok(mode, bytes))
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
/// clean worktree checked out at `cp.tip`, then compute and verify §26.5's
/// `tree_digest` against `cp.tree`.
pub fn apply_and_verify(worktree: &Path, cp: &Checkpoint, files_tar: Option<&[u8]>) -> std::result::Result<Digest, Refusal> {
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

    // Validate every path and verify checked-out symlinks before touching disk.
    for change in &cp.dirty {
        let path = match change {
            FileChange::Delete { path } | FileChange::Write { path, .. } => path,
        };
        let _ = safe_rel_path(path).map_err(|e| Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: e.to_string() })?;
    }
    for ex in &cp.excluded {
        let _ = safe_rel_path(&ex.path).map_err(|e| Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: e.to_string() })?;
    }
    verify_worktree_symlinks(worktree)?;

    // Pass 1: apply non-symlink writes and deletions, checking every ancestor
    // with `symlink_metadata` so no write or delete ever traverses a symlink.
    let mut deferred_symlinks: Vec<(&str, PathBuf, String)> = Vec::new();
    for change in &cp.dirty {
        match change {
            FileChange::Delete { path } => {
                let rel = safe_rel_path(path).map_err(|e| Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: e.to_string() })?;
                let full = ensure_no_symlink_ancestors(worktree, &rel, false)?;
                if let Ok(meta) = std::fs::symlink_metadata(&full) {
                    if meta.file_type().is_symlink() {
                        return Err(Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: format!("delete target {path} is a symlink") });
                    }
                    if meta.is_dir() {
                        return Err(Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: format!("delete target {path} is a directory") });
                    }
                    let _ = std::fs::remove_file(&full);
                }
            }
            FileChange::Write { path, mode, digest, bytes, .. } => {
                let rel = safe_rel_path(path).map_err(|e| Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: e.to_string() })?;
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
                    deferred_symlinks.push((path.as_str(), rel, target_str.to_string()));
                    continue;
                }
                let full = ensure_no_symlink_ancestors(worktree, &rel, true)?;
                if let Ok(meta) = std::fs::symlink_metadata(&full) {
                    if meta.is_dir() && !meta.file_type().is_symlink() {
                        return Err(Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: format!("write target {path} collides with a directory") });
                    }
                    std::fs::remove_file(&full).map_err(|e| Refusal { reason: ReasonCode::PrepareFailed, permanent: false, detail: e.to_string() })?;
                }
                std::fs::write(&full, data).map_err(|e| Refusal { reason: ReasonCode::PrepareFailed, permanent: false, detail: e.to_string() })?;
                let perm = if *mode & 0o111 != 0 { 0o755 } else { 0o644 };
                std::fs::set_permissions(&full, std::fs::Permissions::from_mode(perm)).map_err(|e| Refusal {
                    reason: ReasonCode::PrepareFailed,
                    permanent: false,
                    detail: e.to_string(),
                })?;
            }
        }
    }

    // Pass 2: remove excluded paths (e.g., oversized tracked files or
    // submodules), refusing any path that traverses or targets a symlink.
    for ex in &cp.excluded {
        let rel = safe_rel_path(&ex.path).map_err(|e| Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: e.to_string() })?;
        let full = ensure_no_symlink_ancestors(worktree, &rel, false)?;
        if let Ok(meta) = std::fs::symlink_metadata(&full) {
            if meta.file_type().is_symlink() {
                return Err(Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: format!("excluded path {} is a symlink", ex.path) });
            }
            if meta.is_dir() {
                let _ = std::fs::remove_dir_all(&full);
            } else {
                let _ = std::fs::remove_file(&full);
            }
        }
    }

    // Pass 3: apply symlink entries last, resolving every target against the
    // real filesystem and re-checking all created symlinks once all are in place.
    for (path, rel, target_str) in &deferred_symlinks {
        let full = ensure_no_symlink_ancestors(worktree, rel, true)?;
        if let Ok(meta) = std::fs::symlink_metadata(&full) {
            if meta.is_dir() && !meta.file_type().is_symlink() {
                return Err(Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: format!("symlink {path} collides with a directory") });
            }
            std::fs::remove_file(&full).map_err(|e| Refusal { reason: ReasonCode::PrepareFailed, permanent: false, detail: e.to_string() })?;
        }
        if !symlink_stays_inside(worktree, rel, Path::new(target_str)) {
            return Err(Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: format!("symlink {path} escapes worktree") });
        }
        std::os::unix::fs::symlink(target_str, &full).map_err(|e| Refusal { reason: ReasonCode::PrepareFailed, permanent: false, detail: e.to_string() })?;
    }
    for (path, rel, target_str) in &deferred_symlinks {
        if !symlink_stays_inside(worktree, rel, Path::new(target_str)) {
            return Err(Refusal { reason: ReasonCode::CheckpointIncomplete, permanent: true, detail: format!("symlink {path} escapes worktree") });
        }
    }

    let computed = compute_worktree_tree(worktree).map_err(|e| Refusal { reason: ReasonCode::PrepareFailed, permanent: false, detail: e.to_string() })?;
    if computed != cp.tree {
        return Err(Refusal { reason: ReasonCode::CheckpointMismatch, permanent: true, detail: "restored tree differs from the checkpoint's".into() });
    }
    Ok(computed)
}

/// Compute §26.5's `tree_digest` over every file currently in `worktree`
/// (excluding `.git` and `.tmp/inputs/`).
pub fn compute_worktree_tree(worktree: &Path) -> Result<Digest> {
    let mut entries: Vec<(u32, Digest, String)> = Vec::new();
    walk_tree(worktree, worktree, &mut entries)?;
    Ok(tree_digest(entries.iter().map(|(m, d, p)| (*m, d, p.as_str()))))
}

fn walk_tree(root: &Path, dir: &Path, out: &mut Vec<(u32, Digest, String)>) -> Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        if entry.file_name().to_str().is_some_and(is_dot_git_component) {
            continue;
        }
        let path = entry.path();
        let rel = path.strip_prefix(root).unwrap_or(&path);
        let rel_str = rel.to_string_lossy();
        if rel_str == ".tmp/inputs" || rel_str.starts_with(".tmp/inputs/") {
            continue;
        }
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            let target = std::fs::read_link(&path)?;
            let d = Digest::of(target.to_string_lossy().as_bytes());
            out.push((0o120000, d, rel_str.into_owned()));
        } else if meta.is_dir() {
            walk_tree(root, &path, out)?;
        } else if meta.is_file() {
            let bytes = std::fs::read(&path)?;
            let mode = if meta.mode() & 0o111 != 0 { 0o100755 } else { 0o100644 };
            out.push((mode, Digest::of(&bytes), rel_str.into_owned()));
        }
    }
    Ok(())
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
