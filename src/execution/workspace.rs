//! Workspaces and code (docs/fleet-v2.md §3.8), and Build checkpoints (§26.5).

use serde::{Deserialize, Serialize};
use sha2::Digest as _;
use std::collections::BTreeMap;

use super::ids::{AttemptRef, Digest, GitOid, WorkerId};

/// Identifies a workspace for exclusion: project, isolation class, lineage.
/// String form, unique in `exec_workspaces`:
///   folder:<worker>:<path>            shared, never exclusive
///   git:<repo>:isolated:<run>.<n>     one attempt
///   git:<repo>:blind:<run>.<n>        one attempt, its own paths
///   git:<repo>:writable:<lineage>     one writer at a time across attempts
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WorkspaceKey(pub String);

/// [Yard 7] How code reaches a worker. Chosen by policy, never by the caller.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CodeSource {
    /// A host with `local_clone`: resolve `repo` against its configured roots,
    /// fetch with its own access, verify `head`. Owner trust only.
    LocalClone { repo: String },
    /// A verified bundle from the control plane's blob store. The only source
    /// for `TrustClass::Sandbox`. Fetched with GET /worker/v1/blobs/{digest}.
    Bundle {
        digest: Digest,
        bytes: u64,
        refs: BTreeMap<String, GitOid>,
        /// (M4, M4r1-S3) The prerequisite of a thin bundle; none: a full one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<GitOid>,
    },
}

/// [Yard 7] Commits a worker hands back. The control plane's publisher pushes them;
/// no worker holds provider (GitHub) credentials.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReturnBundle {
    pub digest: Digest,
    pub bytes: u64,
    pub base: GitOid,                   // what the bundle builds on
    pub refs: BTreeMap<String, GitOid>, // `refs/heads/wh/D-40` → tip
}

// ---- Checkpoints (§26.5, M4) --------------------------------------------------

pub const CHECKPOINT_VERSION: u32 = 1;

/// A lineage's state at a cut: what a new home restores, and checks it got.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub v: u32,          // CHECKPOINT_VERSION
    pub lineage: String, // `build:D-40`
    pub generation: u32, // the lineage's generation it was cut in
    pub repo: String,
    pub base: GitOid,         // the Build's base: the bundle's prerequisite
    pub tip: GitOid,          // HEAD at the cut
    pub bundle: ReturnBundle, // §3.8: a thin bundle of base..tip, refs `refs/heads/wh/<docket>` → tip
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dirty: Vec<FileChange>, // what differs from `tip` in the worktree, in path order
    /// One tar of every `Write`'s bytes, by path (M4r1-S2): one blob per checkpoint, not one per file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<Digest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded: Vec<Excluded>, // what a restore won't have, listed before anyone relies on it
    pub tree: Digest, // the tree digest after restoring (rule below)
    pub creator: AttemptRef,
    pub worker: WorkerId,
    pub at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "change", rename_all = "snake_case")]
pub enum FileChange {
    /// mode: 0o100644, 0o100755 or 0o120000 (a symlink: its target is the content).
    /// `untracked`: a file git doesn't track and doesn't ignore (M4r1-S5): carried, so nothing is lost without consent.
    Write {
        path: String,
        mode: u32,
        digest: Digest,
        bytes: u64,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        untracked: bool,
    },
    Delete {
        path: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Excluded {
    pub path: String,
    pub why: ExcludeWhy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExcludeWhy {
    Ignored,
    Oversized,
    SymlinkOutside,
    Lfs,
    Submodule,
    HardLink,
    SpecialFile,
    UnsafePath,
}

/// §26.5's tree digest domain line (`wh-tree/v1\n`).
pub const TREE_DOMAIN: &str = "wh-tree/v1\n";

/// Compute §26.5's tree digest over `(mode, content_digest, path)` entries,
/// sorted in byte order of `path`.
pub fn tree_digest<'a>(entries: impl IntoIterator<Item = (u32, &'a Digest, &'a str)>) -> Digest {
    let mut rows: Vec<(u32, &Digest, &str)> = entries.into_iter().collect();
    rows.sort_by(|a, b| a.2.as_bytes().cmp(b.2.as_bytes()));
    let mut h = sha2::Sha256::new();
    h.update(TREE_DOMAIN.as_bytes());
    for (mode, digest, path) in rows {
        let line = format!("{mode:06o} {} {path}\n", digest.hex());
        h.update(line.as_bytes());
    }
    Digest::parse(&format!("sha256:{}", super::ids::hex(&h.finalize()))).expect("sha256 hex")
}

/// Split a path for POSIX ustar into `(prefix, name)` (§26.5, r2-N7, r1):
/// `name` up to 100 bytes; else split at the leftmost `/` that fits into
/// `prefix` (up to 155) and `name` (up to 100), as Python's `tarfile` does.
/// None when it cannot fit (excluded as `oversized`).
pub fn ustar_split(path: &str) -> Option<(&str, &str)> {
    let b = path.as_bytes();
    if b.is_empty() || b.contains(&0) {
        return None;
    }
    if b.len() <= 100 {
        return Some(("", path));
    }
    for (i, ch) in path.match_indices('/') {
        let prefix = &path[..i];
        let name = &path[i + ch.len()..];
        if !prefix.is_empty() && !name.is_empty() && prefix.len() <= 155 && name.len() <= 100 {
            return Some((prefix, name));
        }
    }
    None
}

/// Pack `(path, mode, bytes)` entries into §26.5's reproducible POSIX ustar
/// tar (r2-N7): sorted by path bytes, regular file entries (`0`), mode
/// `mode & 0o7777`, uid/gid/mtime/devmajor/devminor 0, `ustar\0` + `00`,
/// padded to 512 bytes per entry, ending with two zero blocks.
pub fn pack_ustar<'a>(entries: impl IntoIterator<Item = (&'a str, u32, &'a [u8])>) -> Result<Vec<u8>, String> {
    let mut rows: Vec<(&str, u32, &[u8])> = entries.into_iter().collect();
    rows.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    let mut out = Vec::new();
    for (path, mode, bytes) in rows {
        let (prefix, name) = ustar_split(path).ok_or_else(|| format!("path {path:?} does not fit POSIX ustar"))?;
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        write_octal(&mut h[100..108], u64::from(mode & 0o7777))?;
        write_octal(&mut h[108..116], 0)?;
        write_octal(&mut h[116..124], 0)?;
        write_octal(&mut h[124..136], bytes.len() as u64)?;
        write_octal(&mut h[136..148], 0)?;
        h[148..156].fill(b' ');
        h[156] = b'0';
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        write_octal(&mut h[329..337], 0)?;
        write_octal(&mut h[337..345], 0)?;
        h[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
        let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
        let chk = format!("{sum:06o}\0 ");
        h[148..156].copy_from_slice(chk.as_bytes());
        out.extend_from_slice(&h);
        out.extend_from_slice(bytes);
        let rem = bytes.len() % 512;
        if rem != 0 {
            out.resize(out.len() + (512 - rem), 0);
        }
    }
    out.resize(out.len() + 1024, 0);
    Ok(out)
}

fn write_octal(slot: &mut [u8], value: u64) -> Result<(), String> {
    let width = slot.len() - 1;
    let s = format!("{value:0width$o}");
    if s.len() > width {
        return Err(format!("octal value {value} overflows {width} digits"));
    }
    slot[..width].copy_from_slice(s.as_bytes());
    slot[width] = 0;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ustar_split_handles_short_long_and_oversized_paths() {
        assert_eq!(ustar_split("src/lib.rs"), Some(("", "src/lib.rs")));
        let long = format!("{}/{}", "a".repeat(80), "b".repeat(50));
        assert_eq!(ustar_split(&long), Some((&long[..80], &long[81..])));
        // r1: when multiple `/` splits fit, the leftmost `/` wins (as Python's tarfile).
        let multi = format!("dir1/dir2/{}.rs", "x".repeat(92));
        assert!(multi.len() > 100);
        let (prefix, name) = ustar_split(&multi).expect("fits ustar");
        assert_eq!(prefix, "dir1");
        assert_eq!(name, &multi[5..]);
        assert_eq!(name.len(), 100);
        assert!(prefix.len() <= 155);
        // Packing writes `name` at 0..100 and `prefix` at 345..500 with a valid checksum.
        let tar = pack_ustar([(multi.as_str(), 0o100644, b"ok\n".as_slice())]).unwrap();
        assert_eq!(tar.len(), 2048);
        assert_eq!(&tar[..100], name.as_bytes());
        assert_eq!(&tar[100..108], b"0000644\0");
        assert_eq!(&tar[345..345 + prefix.len()], prefix.as_bytes());
        assert_eq!(tar[345 + prefix.len()], 0);
        let stored_chk = u32::from_str_radix(std::str::from_utf8(&tar[148..154]).unwrap(), 8).unwrap();
        let computed_chk: u32 = tar[..512].iter().enumerate().map(|(i, &b)| u32::from(if (148..156).contains(&i) { b' ' } else { b })).sum();
        assert_eq!(stored_chk, computed_chk);

        let too_long = "a".repeat(101);
        assert_eq!(ustar_split(&too_long), None);
        assert_eq!(ustar_split(""), None);
    }
}
