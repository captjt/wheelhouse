//! OS-enforced confined filesystem access beneath a workspace root (r4-safe-fs).
//!
//! All filesystem reads, writes, creates, deletions, recursive removals, and
//! directory walks beneath a workspace root (checkpoint apply, worktree scan
//! and cut, results, inputs, and hub verify) go through [`Root`].
//!
//! Confinement uses kernel directory-descriptor operations from `libc` rather
//! than lexical path checks:
//! - Opening a path walks each parent with `openat(dirfd, name, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)`
//!   and opens leaves with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`.
//! - Direct regular-file reads use `O_NOFOLLOW_ANY` (`0x2000_0000`) on macOS
//!   and `SYS_openat2` with `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS` on Linux,
//!   falling back to the component-by-component `openat` walk if unsupported.
//! - Every write, create, symlink, delete, and recursive removal runs relative
//!   to a pinned parent directory fd (`mkdirat`, `openat`, `fchmod`, `renameat`,
//!   `symlinkat`, `unlinkat`, `fstatat(AT_SYMLINK_NOFOLLOW)`, `readlinkat`,
//!   `fdopendir`/`readdir`).
//! - Regular-file reads verify `S_IFREG` via `fstat` on the open fd (refusing
//!   FIFOs, devices, and sockets immediately) and optionally refuse `nlink > 1`.

use sha2::Digest as _;
use std::collections::VecDeque;
use std::ffi::{CStr, CString, OsString};
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};

/// Maximum single path component length allowed by POSIX/APFS/ext4 (r4-Nit).
pub const MAX_COMPONENT_BYTES: usize = 255;

/// Maximum directory nesting depth allowed beneath a workspace root (r5-Nit, N5).
pub const MAX_DIR_DEPTH: usize = 256;

/// macOS `O_NOFOLLOW_ANY` (`<sys/fcntl.h>`): fail with `ELOOP` if any path
/// component (ancestor or leaf) is a symlink. Supported on macOS 11+ (Darwin 20+).
/// Note: XNU rejects `O_NOFOLLOW | O_NOFOLLOW_ANY` together with `EINVAL`;
/// `O_NOFOLLOW_ANY` alone rejects both intermediate and leaf symlinks.
#[cfg(target_os = "macos")]
const O_NOFOLLOW_ANY: libc::c_int = 0x2000_0000;

/// Check once via `uname` whether this macOS kernel is macOS 11 (Darwin 20) or later (r5-SF5).
#[cfg(target_os = "macos")]
fn supports_nofollow_any() -> bool {
    static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        let mut uts = std::mem::MaybeUninit::<libc::utsname>::zeroed();
        // SAFETY: `uts` is valid out memory for `uname`.
        if unsafe { libc::uname(uts.as_mut_ptr()) } != 0 {
            return false;
        }
        // SAFETY: `uname` initialized `uts` on success; `release` is NUL-terminated.
        let rel = unsafe { CStr::from_ptr(uts.assume_init().release.as_ptr()) };
        rel.to_str().ok().and_then(|s| s.split('.').next()).and_then(|m| m.parse::<u32>().ok()).is_some_and(|major| major >= 20)
    })
}

/// Linux `openat2` resolve flags (`<linux/openat2.h>`).
#[cfg(target_os = "linux")]
const RESOLVE_BENEATH: u64 = 0x08;
#[cfg(target_os = "linux")]
const RESOLVE_NO_SYMLINKS: u64 = 0x04;

/// Structured errors returned by [`Root`] operations so callers distinguish
/// permanent input/checkpoint violations from transient I/O errors.
#[derive(Debug)]
pub enum SafeFsError {
    InvalidPath(String),
    NameTooLong(String),
    TooDeep(String),
    SymlinkParent(String),
    NotADirectory(String),
    SymlinkLeaf(String),
    HardLink(String),
    NotRegularFile(String),
    IsDirectory(String),
    Oversized { path: String, limit: u64 },
    EscapesRoot(String),
    NotFound,
    Io(io::Error),
}

impl fmt::Display for SafeFsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SafeFsError::InvalidPath(msg)
            | SafeFsError::NameTooLong(msg)
            | SafeFsError::TooDeep(msg)
            | SafeFsError::SymlinkParent(msg)
            | SafeFsError::NotADirectory(msg)
            | SafeFsError::SymlinkLeaf(msg)
            | SafeFsError::HardLink(msg)
            | SafeFsError::NotRegularFile(msg)
            | SafeFsError::IsDirectory(msg)
            | SafeFsError::EscapesRoot(msg) => f.write_str(msg),
            SafeFsError::Oversized { path, limit } => write!(f, "file {path} exceeds limit of {limit} bytes"),
            SafeFsError::NotFound => f.write_str("path not found"),
            SafeFsError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for SafeFsError {}

/// One worktree entry read for checkpoint scanning via [`Root::read_scan_entry`].
#[derive(Debug)]
pub enum ScannedEntry {
    Regular { mode: u32, bytes: Vec<u8> },
    Symlink { target: PathBuf },
    Missing,
}

/// Entry hashed on the fly during [`Root::walk_tree`] without buffering file
/// contents in memory (r5-SF2).
#[derive(Debug)]
pub struct WalkedEntry {
    pub rel: String,
    pub mode: u32,
    pub digest: crate::execution::ids::Digest,
}

/// Whether a single path component names `.git` under case-insensitive,
/// Unicode-decomposed (NFD/NFKC), HFS+-ignorable, NTFS trailing-dot/space,
/// 8.3 shortname (`git~1`), or NTFS alternate data stream (`.git:*`) rules
/// (r2-SF1, r4-Nit).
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
    let has_colon = norm.contains(':');
    let before_colon = norm.split(':').next().unwrap_or(&norm);
    let trimmed = before_colon.trim_end_matches(['.', ' ']);
    trimmed == ".git" || trimmed == "git~1" || (has_colon && trimmed.starts_with(".git"))
}

/// Whether any component of a symlink target names `.git` (r4-Nit).
pub fn target_touches_dot_git(target: &Path) -> bool {
    for seg in target.to_string_lossy().split(['/', '\\']) {
        if !seg.is_empty() && is_dot_git_component(seg) {
            return true;
        }
    }
    for comp in target.components() {
        if let Component::Normal(s) = comp
            && s.to_str().is_some_and(is_dot_git_component)
        {
            return true;
        }
    }
    false
}

/// Validate a workspace-relative path strictly against its normalized form
/// (no leading or trailing `/`, no `//`, no `.` or `..`, no NUL or `\`, no
/// component over 255 bytes, and no `.git` component).
pub fn validate_rel_path(path: &str) -> Result<Vec<String>, SafeFsError> {
    if path.is_empty() || path.contains('\0') || path.contains('\\') || path.starts_with('/') || path.ends_with('/') {
        return Err(SafeFsError::InvalidPath(format!("unsafe relative path {path:?}")));
    }
    let mut segs = Vec::new();
    let mut rebuilt = PathBuf::new();
    for seg in path.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(SafeFsError::InvalidPath(format!("unsafe relative path {path:?}")));
        }
        if seg.len() > MAX_COMPONENT_BYTES {
            return Err(SafeFsError::NameTooLong(format!("path component exceeds {MAX_COMPONENT_BYTES} bytes in {path:?}")));
        }
        if is_dot_git_component(seg) {
            return Err(SafeFsError::InvalidPath(format!("path {path:?} touches .git")));
        }
        let mut comps = Path::new(seg).components();
        match (comps.next(), comps.next()) {
            (Some(Component::Normal(s)), None) if s.to_str() == Some(seg) => {
                rebuilt.push(s);
                segs.push(seg.to_string());
            }
            _ => return Err(SafeFsError::InvalidPath(format!("path {path:?} contains disallowed component"))),
        }
    }
    if rebuilt.as_os_str().is_empty() || rebuilt.to_str() != Some(path) {
        return Err(SafeFsError::InvalidPath(format!("path {path:?} is not normalized")));
    }
    if segs.len() > MAX_DIR_DEPTH {
        return Err(SafeFsError::TooDeep(format!("path {path:?} exceeds max depth {MAX_DIR_DEPTH}")));
    }
    Ok(segs)
}

/// Canonicalize `path` via `libc::realpath`.
pub fn realpath_of(path: &Path) -> io::Result<PathBuf> {
    let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    // SAFETY: `c_path` is NUL-terminated; passing null output allocates with `malloc`
    // per POSIX.1-2008 and is freed with `libc::free` below.
    let ptr = unsafe { libc::realpath(c_path.as_ptr(), std::ptr::null_mut()) };
    if ptr.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `ptr` is non-null and points to a NUL-terminated C string allocated by `realpath`.
    let bytes = unsafe { CStr::from_ptr(ptr).to_bytes().to_vec() };
    // SAFETY: `ptr` was allocated by `libc::realpath`.
    unsafe { libc::free(ptr.cast()) };
    Ok(PathBuf::from(OsString::from_vec(bytes)))
}

/// Read a regular file at `path` (such as a worktree's `.git` pointer file)
/// without following a symlink at the final component and without blocking on
/// a FIFO (`O_NOFOLLOW | O_NONBLOCK`, `S_IFREG`, bounded to `max_bytes`, r5-Nit).
pub fn read_regular_file_at_path(path: &Path, max_bytes: u64) -> Result<Vec<u8>, SafeFsError> {
    let last_os = path.file_name().ok_or_else(|| SafeFsError::InvalidPath(format!("path {} has no filename", path.display())))?;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let parent_c = CString::new(parent.as_os_str().as_bytes()).map_err(|_| SafeFsError::InvalidPath("parent contains NUL".into()))?;
    let last_c = CString::new(last_os.as_bytes()).map_err(|_| SafeFsError::InvalidPath("filename contains NUL".into()))?;
    // SAFETY: `parent_c` is NUL-terminated; returned fd is checked >= 0.
    let raw_parent = unsafe { libc::open(parent_c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    if raw_parent < 0 {
        return Err(map_io_err(io::Error::last_os_error()));
    }
    // SAFETY: `raw_parent` is a newly opened directory fd owned here.
    let parent_fd = unsafe { OwnedFd::from_raw_fd(raw_parent) };
    let label = path.to_string_lossy();
    let fd = open_leaf_nofollow_nonblock(parent_fd.as_fd(), &last_c, &label)?;
    let st = fstat_fd(fd.as_fd())?;
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(SafeFsError::NotRegularFile(format!("path {} is not a regular file", path.display())));
    }
    read_fd_bounded(fd, &label, st.st_size, Some(max_bytes))
}

enum DirHandle<'a> {
    Borrowed(BorrowedFd<'a>),
    Owned(OwnedFd),
}

impl DirHandle<'_> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        match self {
            DirHandle::Borrowed(fd) => *fd,
            DirHandle::Owned(fd) => fd.as_fd(),
        }
    }
}

/// Pinned workspace root directory descriptor with its canonical realpath and device id.
pub struct Root {
    fd: OwnedFd,
    canon: PathBuf,
    dev: libc::dev_t,
}

impl Root {
    /// Open `path` as a confined workspace root without following a symlink at
    /// the final component (`O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`),
    /// verifying `fstat(fd)`'s `(st_dev, st_ino)` against `lstat` on both the
    /// parent entry and the canonical realpath (r5-SF3).
    pub fn open(path: &Path) -> Result<Self, SafeFsError> {
        if path.as_os_str().is_empty() {
            return Err(SafeFsError::InvalidPath("root path is empty".into()));
        }
        let (fd, canon, fd_st) = if let Some(last_os) = path.file_name() {
            let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
            let parent_c = CString::new(parent.as_os_str().as_bytes()).map_err(|_| SafeFsError::InvalidPath("root parent contains NUL".into()))?;
            let last_c = CString::new(last_os.as_bytes()).map_err(|_| SafeFsError::InvalidPath("root name contains NUL".into()))?;
            // SAFETY: `parent_c` is NUL-terminated; returned fd is checked >= 0.
            let raw_parent = unsafe { libc::open(parent_c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
            if raw_parent < 0 {
                return Err(map_io_err(io::Error::last_os_error()));
            }
            // SAFETY: `raw_parent` is a newly opened directory fd owned here.
            let parent_fd = unsafe { OwnedFd::from_raw_fd(raw_parent) };
            let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
            // SAFETY: `parent_fd` is a valid dirfd and `last_c` is a single NUL-terminated component.
            let raw = unsafe { libc::openat(parent_fd.as_raw_fd(), last_c.as_ptr(), flags) };
            if raw < 0 {
                let err = io::Error::last_os_error();
                return Err(match err.raw_os_error() {
                    Some(libc::ELOOP) => SafeFsError::SymlinkLeaf(format!("root {} is a symlink", path.display())),
                    _ => map_io_err(err),
                });
            }
            // SAFETY: `raw` is a newly opened directory fd owned here.
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            let fd_st = fstat_fd(fd.as_fd())?;
            let at_st = fstatat_nofollow(parent_fd.as_fd(), &last_c)?;
            if at_st.st_dev != fd_st.st_dev || at_st.st_ino != fd_st.st_ino {
                return Err(SafeFsError::SymlinkLeaf(format!("root {} changed during open", path.display())));
            }
            let parent_canon = realpath_of(parent).map_err(map_io_err)?;
            let canon = parent_canon.join(last_os);
            let canon_st = lstat_path(&canon)?;
            if canon_st.st_dev != fd_st.st_dev || canon_st.st_ino != fd_st.st_ino {
                return Err(SafeFsError::SymlinkLeaf(format!("root {} identity mismatch against canonical path", path.display())));
            }
            (fd, canon, fd_st)
        } else {
            let canon = realpath_of(path).map_err(map_io_err)?;
            let c_path = CString::new(canon.as_os_str().as_bytes()).map_err(|_| SafeFsError::InvalidPath("root path contains NUL".into()))?;
            let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
            // SAFETY: `c_path` is NUL-terminated; returned fd is checked >= 0.
            let raw = unsafe { libc::open(c_path.as_ptr(), flags) };
            if raw < 0 {
                return Err(map_io_err(io::Error::last_os_error()));
            }
            // SAFETY: `raw` is a newly opened directory fd owned here.
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            let fd_st = fstat_fd(fd.as_fd())?;
            let canon_st = lstat_path(&canon)?;
            if canon_st.st_dev != fd_st.st_dev || canon_st.st_ino != fd_st.st_ino {
                return Err(SafeFsError::SymlinkLeaf(format!("root {} identity mismatch", path.display())));
            }
            (fd, canon, fd_st)
        };
        Ok(Root { fd, canon, dev: fd_st.st_dev })
    }

    pub fn dev(&self) -> libc::dev_t {
        self.dev
    }

    pub fn canon_path(&self) -> &Path {
        &self.canon
    }

    /// Whether `rel` exists directly under `self` (without following any symlink).
    pub fn lstat_exists(&self, rel: &str) -> Result<bool, SafeFsError> {
        let segs = validate_rel_path(rel)?;
        let (parent, leaf) = match self.open_parent_dir(&segs, false) {
            Ok(v) => v,
            Err(SafeFsError::NotFound) => return Ok(false),
            Err(e) => return Err(e),
        };
        match fstatat_nofollow(parent.as_fd(), &leaf) {
            Ok(_) => Ok(true),
            Err(SafeFsError::NotFound) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Read a regular file at `rel` without following any symlink (ancestor or leaf).
    ///
    /// When `forbid_hardlinks` is true, walks parents to a pinned parent dirfd,
    /// opens the leaf with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, verifies `S_IFREG`
    /// and `st_nlink == 1` via `fstat`, and re-verifies the directory entry with
    /// `fstatat(parent_fd, leaf, AT_SYMLINK_NOFOLLOW)` matching `(st_dev, st_ino)`
    /// and `st_nlink == 1` to close the link/unlink TOCTOU race (r5-SF1).
    pub fn read_regular_file(&self, rel: &str, max_bytes: Option<u64>, forbid_hardlinks: bool) -> Result<Vec<u8>, SafeFsError> {
        let segs = validate_rel_path(rel)?;
        if forbid_hardlinks {
            let (parent, leaf) = self.open_parent_dir(&segs, false)?;
            let fd = open_leaf_nofollow_nonblock(parent.as_fd(), &leaf, rel)?;
            let st = fstat_fd(fd.as_fd())?;
            if st.st_dev != self.dev {
                return Err(SafeFsError::EscapesRoot(format!("path {rel} crosses filesystem mount")));
            }
            if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
                return Err(SafeFsError::NotRegularFile(format!("path {rel} is not a regular file")));
            }
            verify_not_hardlinked(parent.as_fd(), &leaf, &st, rel)?;
            return read_fd_bounded(fd, rel, st.st_size, max_bytes);
        }
        let fd = self.open_leaf_read_direct(rel, &segs)?;
        let st = fstat_fd(fd.as_fd())?;
        if st.st_dev != self.dev {
            return Err(SafeFsError::EscapesRoot(format!("path {rel} crosses filesystem mount")));
        }
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(SafeFsError::NotRegularFile(format!("path {rel} is not a regular file")));
        }
        read_fd_bounded(fd, rel, st.st_size, max_bytes)
    }

    /// Read a worktree entry for `scan_worktree`: walks parents with
    /// `openat(O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)` so symlinked parents are
    /// reported as [`SafeFsError::SymlinkParent`], reads symlink leaves via
    /// `readlinkat`, and opens regular files with `O_NOFOLLOW | O_NONBLOCK`
    /// plus `fstat` checks (`S_IFREG`, `nlink <= 1`, `max_bytes`).
    pub fn read_scan_entry(&self, rel: &str, max_bytes: u64) -> Result<ScannedEntry, SafeFsError> {
        let segs = validate_rel_path(rel)?;
        let (parent, leaf) = match self.open_parent_dir(&segs, false) {
            Ok(v) => v,
            Err(SafeFsError::NotFound) => return Ok(ScannedEntry::Missing),
            Err(e) => return Err(e),
        };
        let lstat = match fstatat_nofollow(parent.as_fd(), &leaf) {
            Ok(st) => st,
            Err(SafeFsError::NotFound) => return Ok(ScannedEntry::Missing),
            Err(e) => return Err(e),
        };
        if lstat.st_dev != self.dev {
            return Err(SafeFsError::EscapesRoot(format!("path {rel} crosses filesystem mount")));
        }
        let ftype = lstat.st_mode & libc::S_IFMT;
        if ftype == libc::S_IFLNK {
            let target = readlinkat_os(parent.as_fd(), &leaf)?;
            return Ok(ScannedEntry::Symlink { target });
        }
        if ftype == libc::S_IFDIR {
            return Err(SafeFsError::IsDirectory(format!("path {rel} is a directory")));
        }
        if ftype != libc::S_IFREG {
            return Err(SafeFsError::NotRegularFile(format!("path {rel} is not a regular file")));
        }
        let fd = open_leaf_nofollow_nonblock(parent.as_fd(), &leaf, rel)?;
        let st = fstat_fd(fd.as_fd())?;
        if st.st_dev != self.dev {
            return Err(SafeFsError::EscapesRoot(format!("path {rel} crosses filesystem mount")));
        }
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(SafeFsError::NotRegularFile(format!("path {rel} is not a regular file")));
        }
        verify_not_hardlinked(parent.as_fd(), &leaf, &st, rel)?;
        let bytes = read_fd_bounded(fd, rel, st.st_size, Some(max_bytes))?;
        let mode = if st.st_mode & 0o111 != 0 { 0o100755 } else { 0o100644 };
        Ok(ScannedEntry::Regular { mode, bytes })
    }

    /// Write `bytes` to a regular file at `rel` with Unix permissions `mode`,
    /// creating missing parent directories via `mkdirat` + `openat(O_NOFOLLOW | O_DIRECTORY)`,
    /// staging in a sibling temp file via `openat(O_CREAT | O_EXCL | O_NOFOLLOW)`,
    /// setting permissions with `fchmod`, and atomically moving into place with `renameat`.
    pub fn write_file(&self, rel: &str, bytes: &[u8], mode: u32, refuse_existing_symlink: bool) -> Result<(), SafeFsError> {
        let segs = validate_rel_path(rel)?;
        let (parent, leaf) = self.open_parent_dir(&segs, true)?;
        match fstatat_nofollow(parent.as_fd(), &leaf) {
            Ok(st) => {
                let ft = st.st_mode & libc::S_IFMT;
                if ft == libc::S_IFDIR {
                    return Err(SafeFsError::IsDirectory(format!("write target {rel} collides with a directory")));
                }
                if refuse_existing_symlink && ft == libc::S_IFLNK {
                    return Err(SafeFsError::SymlinkLeaf(format!("write target {rel} is a symlink")));
                }
            }
            Err(SafeFsError::NotFound) => {}
            Err(e) => return Err(e),
        }
        let tmp_name = unique_tmp_name();
        let tmp_c = CString::new(tmp_name.as_bytes()).expect("ascii tmp name");
        let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `parent` is a valid dirfd, `tmp_c` is NUL-terminated.
        let raw = unsafe { libc::openat(parent.as_fd().as_raw_fd(), tmp_c.as_ptr(), flags, (mode & 0o777) as libc::c_uint) };
        if raw < 0 {
            return Err(map_io_err(io::Error::last_os_error()));
        }
        // SAFETY: `raw` is a newly created fd owned here.
        let mut file = unsafe { File::from_raw_fd(raw) };
        let write_res = (|| -> Result<(), SafeFsError> {
            file.write_all(bytes).map_err(map_io_err)?;
            // SAFETY: `file` holds an open regular-file fd.
            if unsafe { libc::fchmod(file.as_raw_fd(), (mode & 0o777) as libc::mode_t) } != 0 {
                return Err(map_io_err(io::Error::last_os_error()));
            }
            Ok(())
        })();
        drop(file);
        if let Err(e) = write_res {
            let _ = unlinkat_raw(parent.as_fd(), &tmp_c, 0);
            return Err(e);
        }
        // SAFETY: `parent` is a valid dirfd; both C strings are single path components.
        if unsafe { libc::renameat(parent.as_fd().as_raw_fd(), tmp_c.as_ptr(), parent.as_fd().as_raw_fd(), leaf.as_ptr()) } != 0 {
            let err = io::Error::last_os_error();
            let _ = unlinkat_raw(parent.as_fd(), &tmp_c, 0);
            return Err(map_io_err(err));
        }
        Ok(())
    }

    /// Delete a regular file or symlink at `rel` relative to its pinned parent
    /// dirfd using `unlinkat` (which never follows symlinks), refusing directories
    /// and pruning newly-empty ancestor directories up to (not including) root (r5-SF4).
    pub fn unlink_file_or_symlink(&self, rel: &str) -> Result<(), SafeFsError> {
        let segs = validate_rel_path(rel)?;
        let (parent, leaf) = match self.open_parent_dir(&segs, false) {
            Ok(v) => v,
            Err(SafeFsError::NotFound | SafeFsError::NotADirectory(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
        let st = match fstatat_nofollow(parent.as_fd(), &leaf) {
            Ok(st) => st,
            Err(SafeFsError::NotFound) => return Ok(()),
            Err(e) => return Err(e),
        };
        if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
            return Err(SafeFsError::IsDirectory(format!("delete target {rel} is a directory")));
        }
        unlinkat_raw(parent.as_fd(), &leaf, 0)?;
        drop(parent);
        self.prune_empty_parents(&segs);
        Ok(())
    }

    /// Delete a regular file at `rel` relative to its pinned parent dirfd.
    /// Refuses symlinks and directories; ignores `NotFound`.
    pub fn remove_file_no_symlink(&self, rel: &str) -> Result<(), SafeFsError> {
        let segs = validate_rel_path(rel)?;
        let (parent, leaf) = match self.open_parent_dir(&segs, false) {
            Ok(v) => v,
            Err(SafeFsError::NotFound) => return Ok(()),
            Err(e) => return Err(e),
        };
        let st = match fstatat_nofollow(parent.as_fd(), &leaf) {
            Ok(st) => st,
            Err(SafeFsError::NotFound) => return Ok(()),
            Err(e) => return Err(e),
        };
        let ft = st.st_mode & libc::S_IFMT;
        if ft == libc::S_IFLNK {
            return Err(SafeFsError::SymlinkLeaf(format!("delete target {rel} is a symlink")));
        }
        if ft == libc::S_IFDIR {
            return Err(SafeFsError::IsDirectory(format!("delete target {rel} is a directory")));
        }
        unlinkat_raw(parent.as_fd(), &leaf, 0)
    }

    /// Remove a regular file or recursively remove a directory at `rel` using an
    /// iterative O(1)-fd post-order walk (`openat(O_DIRECTORY | O_NOFOLLOW)` +
    /// `unlinkat`, bounded by `MAX_DIR_DEPTH`, same `st_dev`), never following a
    /// symlink. Refuses if the top-level leaf at `rel` is itself a symlink.
    pub fn remove_entry_recursive_no_symlink(&self, rel: &str) -> Result<(), SafeFsError> {
        let segs = validate_rel_path(rel)?;
        let (parent, leaf) = match self.open_parent_dir(&segs, false) {
            Ok(v) => v,
            Err(SafeFsError::NotFound | SafeFsError::NotADirectory(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
        let st = match fstatat_nofollow(parent.as_fd(), &leaf) {
            Ok(st) => st,
            Err(SafeFsError::NotFound) => return Ok(()),
            Err(e) => return Err(e),
        };
        let ft = st.st_mode & libc::S_IFMT;
        if ft == libc::S_IFLNK {
            return Err(SafeFsError::SymlinkLeaf(format!("excluded path {rel} is a symlink")));
        }
        if ft == libc::S_IFDIR {
            drop(parent);
            let mut stack: Vec<(Vec<String>, bool)> = vec![(segs.clone(), false)];
            while let Some((dir_segs, ready_to_rmdir)) = stack.pop() {
                if dir_segs.len() > MAX_DIR_DEPTH {
                    return Err(SafeFsError::TooDeep(format!("directory depth exceeds {MAX_DIR_DEPTH}")));
                }
                if ready_to_rmdir {
                    let (p, l) = match self.open_parent_dir(&dir_segs, false) {
                        Ok(v) => v,
                        Err(SafeFsError::NotFound) => continue,
                        Err(e) => return Err(e),
                    };
                    unlinkat_raw(p.as_fd(), &l, libc::AT_REMOVEDIR)?;
                    continue;
                }
                let dir_fd = match self.open_dir_rel(&dir_segs) {
                    Ok(fd) => fd,
                    Err(SafeFsError::NotFound) => continue,
                    Err(e) => return Err(e),
                };
                let names = read_dir_names(dir_fd.as_fd())?;
                let mut child_dirs: Vec<Vec<String>> = Vec::new();
                for name in names {
                    let st = match fstatat_nofollow(dir_fd.as_fd(), &name) {
                        Ok(st) => st,
                        Err(SafeFsError::NotFound) => continue,
                        Err(e) => return Err(e),
                    };
                    if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
                        if st.st_dev != self.dev {
                            return Err(SafeFsError::EscapesRoot("directory removal crosses filesystem mount".into()));
                        }
                        if dir_segs.len() >= MAX_DIR_DEPTH {
                            return Err(SafeFsError::TooDeep(format!("directory depth exceeds {MAX_DIR_DEPTH}")));
                        }
                        let name_s = name.to_str().map_err(|_| SafeFsError::InvalidPath("non-UTF-8 filename".into()))?.to_string();
                        let mut next = dir_segs.clone();
                        next.push(name_s);
                        child_dirs.push(next);
                    } else {
                        // Regular files and symlinks inside an excluded dir: unlinks the entry itself, never follows symlinks.
                        unlinkat_raw(dir_fd.as_fd(), &name, 0)?;
                    }
                }
                drop(dir_fd);
                stack.push((dir_segs, true));
                for sub in child_dirs {
                    stack.push((sub, false));
                }
            }
        } else {
            unlinkat_raw(parent.as_fd(), &leaf, 0)?;
            drop(parent);
        }
        self.prune_empty_parents(&segs);
        Ok(())
    }

    /// Best-effort confined removal of newly-empty ancestor directories after
    /// deleting or removing `segs`, stopping at the first non-empty directory.
    fn prune_empty_parents(&self, segs: &[String]) {
        if segs.len() <= 1 {
            return;
        }
        for depth in (1..segs.len()).rev() {
            let prefix = &segs[..depth];
            let Ok((parent, leaf)) = self.open_parent_dir(prefix, false) else {
                break;
            };
            // SAFETY: `parent` is a valid dirfd and `leaf` is NUL-terminated.
            if unsafe { libc::unlinkat(parent.as_fd().as_raw_fd(), leaf.as_ptr(), libc::AT_REMOVEDIR) } != 0 {
                break;
            }
        }
    }

    /// Create missing parent directories for `rel` confined under `self` via
    /// `mkdirat` + `openat(O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)` (r5-B).
    pub fn ensure_parent_dir(&self, rel: &str) -> Result<(), SafeFsError> {
        let segs = validate_rel_path(rel)?;
        let _ = self.open_parent_dir(&segs, true)?;
        Ok(())
    }

    /// Create or replace a symlink at `rel` pointing to `target` using `symlinkat`
    /// relative to a pinned parent dirfd. Refuses directories and targets naming `.git`.
    pub fn create_symlink(&self, rel: &str, target: &str) -> Result<(), SafeFsError> {
        if target.is_empty() || target.contains('\0') {
            return Err(SafeFsError::InvalidPath(format!("invalid symlink target for {rel}")));
        }
        if target_touches_dot_git(Path::new(target)) {
            return Err(SafeFsError::EscapesRoot(format!("symlink {rel} target touches .git")));
        }
        let segs = validate_rel_path(rel)?;
        let (parent, leaf) = self.open_parent_dir(&segs, true)?;
        match fstatat_nofollow(parent.as_fd(), &leaf) {
            Ok(st) => {
                if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
                    return Err(SafeFsError::IsDirectory(format!("symlink {rel} collides with a directory")));
                }
                unlinkat_raw(parent.as_fd(), &leaf, 0)?;
            }
            Err(SafeFsError::NotFound) => {}
            Err(e) => return Err(e),
        }
        let c_target = CString::new(target.as_bytes()).map_err(|_| SafeFsError::InvalidPath("symlink target contains NUL".into()))?;
        // SAFETY: `c_target` and `leaf` are NUL-terminated; `parent` is a valid dirfd.
        if unsafe { libc::symlinkat(c_target.as_ptr(), parent.as_fd().as_raw_fd(), leaf.as_ptr()) } != 0 {
            return Err(map_io_err(io::Error::last_os_error()));
        }
        Ok(())
    }

    /// Verify that a symlink located at `link_rel` inside this root with raw
    /// `target` resolves inside `self.canon` on the real filesystem, does not
    /// touch `.git`, and does not contain a `..` component after its first
    /// missing component (r4-B1-r3, r4-Nit).
    pub fn symlink_resolves_inside(&self, link_rel: &Path, target: &Path) -> bool {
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

        if target.as_os_str().is_empty() || target_touches_dot_git(target) {
            return false;
        }
        // Confirm every existing ancestor of `link_rel` is a real non-symlink
        // directory via `openat`; if a trailing parent folder doesn't exist yet
        // (r5-B, e.g. `tools/run -> ../scripts/run.sh`), resolve the existing
        // prefix via `realpath` and join the remaining validated normal segments.
        let Some(link_str) = link_rel.to_str() else { return false };
        let Ok(segs) = validate_rel_path(link_str) else { return false };
        let (_, parents) = segs.split_last().expect("validated non-empty");
        let mut cur_dir = DirHandle::Borrowed(self.fd.as_fd());
        let mut existing_count = 0usize;
        for seg in parents {
            let Ok(c_seg) = CString::new(seg.as_bytes()) else { return false };
            match open_dir_at(cur_dir.as_fd(), &c_seg, seg, self.dev) {
                Ok(fd) => {
                    cur_dir = DirHandle::Owned(fd);
                    existing_count += 1;
                }
                Err(SafeFsError::NotFound) => break,
                Err(_) => return false,
            }
        }
        let mut existing_path = self.canon.clone();
        for seg in &parents[..existing_count] {
            existing_path.push(seg);
        }
        let mut canon_parent = match realpath_of(&existing_path) {
            Ok(p) => p,
            // When `existing_path` exceeds PATH_MAX (r5-Nit, N8), every component up to
            // `existing_count` was already opened via `open_dir_at(O_NOFOLLOW | O_DIRECTORY)`
            // on `self.dev`, so `existing_path` is already canonical under `self.canon`.
            Err(e) if e.raw_os_error() == Some(libc::ENAMETOOLONG) => existing_path,
            Err(_) => return false,
        };
        if !canon_parent.starts_with(&self.canon) {
            return false;
        }
        for seg in &parents[existing_count..] {
            canon_parent.push(seg);
        }

        let mut initial = Vec::new();
        if !push_components(&mut initial, target) {
            return false;
        }
        let mut queue: VecDeque<Seg> = initial.into();
        let mut cur = canon_parent;
        let mut missing_seen = false;
        let mut hops: usize = 0;

        while let Some(seg) = queue.pop_front() {
            match seg {
                Seg::Root => {
                    if missing_seen {
                        return false;
                    }
                    cur = PathBuf::from("/");
                }
                Seg::Parent => {
                    // Never lexically pop across a missing component (closes R1/R3).
                    if missing_seen {
                        return false;
                    }
                    let was_inside = cur.starts_with(&self.canon);
                    if !cur.pop() {
                        return false;
                    }
                    if was_inside && !cur.starts_with(&self.canon) {
                        return false;
                    }
                }
                Seg::Normal(s) => {
                    cur.push(&s);
                    if missing_seen {
                        if !cur.starts_with(&self.canon) {
                            return false;
                        }
                        continue;
                    }
                    let stat_kind = match std::fs::symlink_metadata(&cur) {
                        Ok(meta) if meta.file_type().is_symlink() => Some((true, false)),
                        Ok(meta) => Some((false, meta.is_dir())),
                        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                        // Long path > PATH_MAX inside `self.canon`: stat relative to `self.fd` via dirfds (N8).
                        Err(e) if e.raw_os_error() == Some(libc::ENAMETOOLONG) && cur.starts_with(&self.canon) => {
                            let Ok(rel_cur) = cur.strip_prefix(&self.canon) else { return false };
                            match self.fstatat_rel_path(rel_cur) {
                                Ok(st) => {
                                    let ft = st.st_mode & libc::S_IFMT;
                                    Some((ft == libc::S_IFLNK, ft == libc::S_IFDIR))
                                }
                                Err(SafeFsError::NotFound) => None,
                                Err(_) => return false,
                            }
                        }
                        Err(_) => return false,
                    };
                    match stat_kind {
                        Some((true, _)) => {
                            hops += 1;
                            if hops > 40 {
                                return false;
                            }
                            let link_target = match std::fs::read_link(&cur) {
                                Ok(t) => t,
                                Err(e) if e.raw_os_error() == Some(libc::ENAMETOOLONG) && cur.starts_with(&self.canon) => {
                                    let Ok(rel_cur) = cur.strip_prefix(&self.canon) else { return false };
                                    let Ok(t) = self.readlink_rel_path(rel_cur) else { return false };
                                    t
                                }
                                Err(_) => return false,
                            };
                            if target_touches_dot_git(&link_target) {
                                return false;
                            }
                            cur.pop();
                            let mut expanded = Vec::new();
                            if !push_components(&mut expanded, &link_target) {
                                return false;
                            }
                            for item in expanded.into_iter().rev() {
                                queue.push_front(item);
                            }
                        }
                        Some((false, is_dir)) => {
                            if !is_dir && !queue.is_empty() {
                                missing_seen = true;
                                if !cur.starts_with(&self.canon) {
                                    return false;
                                }
                            }
                        }
                        None => {
                            missing_seen = true;
                            if !cur.starts_with(&self.canon) {
                                return false;
                            }
                        }
                    }
                }
            }
        }

        if !cur.starts_with(&self.canon) {
            return false;
        }
        if !missing_seen {
            match realpath_of(&cur) {
                Ok(real) => real.starts_with(&self.canon),
                Err(e) if e.raw_os_error() == Some(libc::ENAMETOOLONG) => {
                    // Already resolved component-by-component with zero remaining symlinks inside `self.canon`.
                    let Ok(rel_cur) = cur.strip_prefix(&self.canon) else { return false };
                    self.fstatat_rel_path(rel_cur).is_ok()
                }
                Err(_) => false,
            }
        } else {
            true
        }
    }

    /// Walk every entry under `self` iteratively via O(1) dirfds (skipping ONLY
    /// top-level `.git`; `.tmp/inputs` IS checked), refusing depth > `MAX_DIR_DEPTH`,
    /// mount crossings, and any symlink escaping `self.canon`, touching `.git`,
    /// or containing `..` after a missing component (r4-B1-r3, r5-Nit).
    pub fn verify_all_symlinks(&self) -> Result<(), SafeFsError> {
        let mut stack: Vec<Vec<String>> = vec![Vec::new()];
        while let Some(dir_segs) = stack.pop() {
            if dir_segs.len() > MAX_DIR_DEPTH {
                return Err(SafeFsError::TooDeep(format!("directory depth exceeds {MAX_DIR_DEPTH}")));
            }
            let dir_handle = self.open_dir_rel(&dir_segs)?;
            let names = read_dir_names(dir_handle.as_fd())?;
            let mut subdirs: Vec<Vec<String>> = Vec::new();
            for name in names {
                let Ok(name_str) = name.to_str() else {
                    return Err(SafeFsError::InvalidPath("non-UTF-8 filename in worktree".into()));
                };
                if dir_segs.is_empty() && name_str == ".git" {
                    continue;
                }
                let st = fstatat_nofollow(dir_handle.as_fd(), &name)?;
                if st.st_dev != self.dev {
                    return Err(SafeFsError::EscapesRoot(format!("entry {name_str} crosses filesystem mount")));
                }
                let ft = st.st_mode & libc::S_IFMT;
                if ft == libc::S_IFLNK {
                    let mut rel = PathBuf::new();
                    for s in &dir_segs {
                        rel.push(s);
                    }
                    rel.push(name_str);
                    let target = readlinkat_os(dir_handle.as_fd(), &name)?;
                    if !self.symlink_resolves_inside(&rel, &target) {
                        return Err(SafeFsError::EscapesRoot(format!("symlink {} escapes worktree", rel.display())));
                    }
                } else if ft == libc::S_IFDIR {
                    if dir_segs.len() >= MAX_DIR_DEPTH {
                        return Err(SafeFsError::TooDeep(format!("directory depth exceeds {MAX_DIR_DEPTH}")));
                    }
                    let mut next = dir_segs.clone();
                    next.push(name_str.to_string());
                    subdirs.push(next);
                }
            }
            drop(dir_handle);
            for sub in subdirs {
                stack.push(sub);
            }
        }
        Ok(())
    }

    /// Walk every regular file and symlink under `self` iteratively via O(1)
    /// dirfds (skipping `.git` lookalikes, backslash names, and `.tmp/inputs/**`),
    /// streaming SHA-256 hashes over a fixed 64 KiB buffer (r5-SF2, r5-Nit).
    pub fn walk_tree(&self) -> Result<Vec<WalkedEntry>, SafeFsError> {
        let mut out = Vec::new();
        let mut buf = vec![0u8; 64 * 1024];
        let mut stack: Vec<Vec<String>> = vec![Vec::new()];
        while let Some(dir_segs) = stack.pop() {
            if dir_segs.len() > MAX_DIR_DEPTH {
                return Err(SafeFsError::TooDeep(format!("directory depth exceeds {MAX_DIR_DEPTH}")));
            }
            let dir_handle = self.open_dir_rel(&dir_segs)?;
            let names = read_dir_names(dir_handle.as_fd())?;
            let rel_prefix = dir_segs.join("/");
            let mut subdirs: Vec<Vec<String>> = Vec::new();
            for name in names {
                let Ok(name_str) = name.to_str() else {
                    return Err(SafeFsError::InvalidPath("non-UTF-8 filename in worktree".into()));
                };
                if is_dot_git_component(name_str) || name_str.contains('\\') || name_str.len() > MAX_COMPONENT_BYTES {
                    continue;
                }
                let rel = if rel_prefix.is_empty() { name_str.to_string() } else { format!("{rel_prefix}/{name_str}") };
                if rel == ".tmp/inputs" || rel.starts_with(".tmp/inputs/") {
                    continue;
                }
                let st = fstatat_nofollow(dir_handle.as_fd(), &name)?;
                if st.st_dev != self.dev {
                    return Err(SafeFsError::EscapesRoot(format!("path {rel} crosses filesystem mount")));
                }
                let ft = st.st_mode & libc::S_IFMT;
                if ft == libc::S_IFLNK {
                    let target = readlinkat_os(dir_handle.as_fd(), &name)?;
                    let digest = crate::execution::ids::Digest::of(target.to_string_lossy().as_bytes());
                    out.push(WalkedEntry { rel, mode: 0o120000, digest });
                } else if ft == libc::S_IFDIR {
                    if dir_segs.len() >= MAX_DIR_DEPTH {
                        return Err(SafeFsError::TooDeep(format!("directory depth exceeds {MAX_DIR_DEPTH}")));
                    }
                    let mut next = dir_segs.clone();
                    next.push(name_str.to_string());
                    subdirs.push(next);
                } else if ft == libc::S_IFREG {
                    let fd = open_leaf_nofollow_nonblock(dir_handle.as_fd(), &name, &rel)?;
                    let fst = fstat_fd(fd.as_fd())?;
                    if fst.st_dev != self.dev {
                        return Err(SafeFsError::EscapesRoot(format!("path {rel} crosses filesystem mount")));
                    }
                    if (fst.st_mode & libc::S_IFMT) != libc::S_IFREG {
                        return Err(SafeFsError::NotRegularFile(format!("path {rel} is not a regular file")));
                    }
                    let digest = hash_fd_streaming(fd, &mut buf)?;
                    let mode = if fst.st_mode & 0o111 != 0 { 0o100755 } else { 0o100644 };
                    out.push(WalkedEntry { rel, mode, digest });
                }
            }
            drop(dir_handle);
            for sub in subdirs {
                stack.push(sub);
            }
        }
        Ok(out)
    }

    /// Sweep any leftover `.wh-tmp-*` regular files left behind by an interrupted
    /// apply, walking iteratively via O(1) dirfds without following symlinks (r5-Nit).
    pub fn sweep_tmp_files(&self) -> Result<(), SafeFsError> {
        let mut stack: Vec<Vec<String>> = vec![Vec::new()];
        while let Some(dir_segs) = stack.pop() {
            if dir_segs.len() > MAX_DIR_DEPTH {
                return Err(SafeFsError::TooDeep(format!("directory depth exceeds {MAX_DIR_DEPTH}")));
            }
            let dir_handle = self.open_dir_rel(&dir_segs)?;
            let names = read_dir_names(dir_handle.as_fd())?;
            let mut subdirs: Vec<Vec<String>> = Vec::new();
            for name in names {
                let Ok(name_str) = name.to_str() else { continue };
                if dir_segs.is_empty() && name_str == ".git" {
                    continue;
                }
                let Ok(st) = fstatat_nofollow(dir_handle.as_fd(), &name) else { continue };
                if st.st_dev != self.dev {
                    continue;
                }
                let ft = st.st_mode & libc::S_IFMT;
                if ft == libc::S_IFREG && name_str.starts_with(".wh-tmp-") {
                    let _ = unlinkat_raw(dir_handle.as_fd(), &name, 0);
                } else if ft == libc::S_IFDIR && dir_segs.len() < MAX_DIR_DEPTH {
                    let mut next = dir_segs.clone();
                    next.push(name_str.to_string());
                    subdirs.push(next);
                }
            }
            drop(dir_handle);
            for sub in subdirs {
                stack.push(sub);
            }
        }
        Ok(())
    }

    /// Sum byte sizes of entries under `self` iteratively via O(1) dirfds
    /// (bounded by `MAX_DIR_DEPTH`, same `st_dev`, never following symlinks, r5-Nit).
    pub fn total_bytes(&self) -> u64 {
        let mut total = 0u64;
        let mut stack: Vec<Vec<String>> = vec![Vec::new()];
        while let Some(dir_segs) = stack.pop() {
            if dir_segs.len() > MAX_DIR_DEPTH {
                continue;
            }
            let Ok(dir_handle) = self.open_dir_rel(&dir_segs) else { continue };
            let Ok(names) = read_dir_names(dir_handle.as_fd()) else { continue };
            let mut subdirs: Vec<Vec<String>> = Vec::new();
            for name in names {
                let Ok(st) = fstatat_nofollow(dir_handle.as_fd(), &name) else { continue };
                if st.st_dev != self.dev {
                    continue;
                }
                let ft = st.st_mode & libc::S_IFMT;
                if ft == libc::S_IFDIR {
                    if dir_segs.len() < MAX_DIR_DEPTH
                        && let Ok(name_str) = name.to_str()
                    {
                        let mut next = dir_segs.clone();
                        next.push(name_str.to_string());
                        subdirs.push(next);
                    }
                } else if st.st_size > 0 {
                    total = total.saturating_add(st.st_size as u64);
                }
            }
            drop(dir_handle);
            for sub in subdirs {
                stack.push(sub);
            }
        }
        total
    }

    fn fstatat_rel_path(&self, rel: &Path) -> Result<libc::stat, SafeFsError> {
        let segs: Vec<String> = rel
            .components()
            .map(|c| match c {
                Component::Normal(s) => s.to_str().map(str::to_string).ok_or_else(|| SafeFsError::InvalidPath("non-UTF-8 path".into())),
                _ => Err(SafeFsError::InvalidPath("disallowed component".into())),
            })
            .collect::<Result<_, _>>()?;
        if segs.is_empty() {
            return fstat_fd(self.fd.as_fd());
        }
        let (parent, leaf) = self.open_parent_dir(&segs, false)?;
        fstatat_nofollow(parent.as_fd(), &leaf)
    }

    fn readlink_rel_path(&self, rel: &Path) -> Result<PathBuf, SafeFsError> {
        let segs: Vec<String> = rel
            .components()
            .map(|c| match c {
                Component::Normal(s) => s.to_str().map(str::to_string).ok_or_else(|| SafeFsError::InvalidPath("non-UTF-8 path".into())),
                _ => Err(SafeFsError::InvalidPath("disallowed component".into())),
            })
            .collect::<Result<_, _>>()?;
        let (parent, leaf) = self.open_parent_dir(&segs, false)?;
        readlinkat_os(parent.as_fd(), &leaf)
    }

    fn open_dir_rel<'a>(&'a self, segs: &[String]) -> Result<DirHandle<'a>, SafeFsError> {
        if segs.len() > MAX_DIR_DEPTH {
            return Err(SafeFsError::TooDeep(format!("directory depth exceeds {MAX_DIR_DEPTH}")));
        }
        let mut cur = DirHandle::Borrowed(self.fd.as_fd());
        for seg in segs {
            let c_seg = CString::new(seg.as_bytes()).map_err(|_| SafeFsError::InvalidPath("path contains NUL".into()))?;
            let next = open_dir_at(cur.as_fd(), &c_seg, seg, self.dev)?;
            cur = DirHandle::Owned(next);
        }
        Ok(cur)
    }

    fn open_parent_dir<'a>(&'a self, segs: &[String], create_parents: bool) -> Result<(DirHandle<'a>, CString), SafeFsError> {
        if segs.len() > MAX_DIR_DEPTH {
            return Err(SafeFsError::TooDeep(format!("directory depth exceeds {MAX_DIR_DEPTH}")));
        }
        let (leaf_str, parents) = segs.split_last().ok_or_else(|| SafeFsError::InvalidPath("empty relative path".into()))?;
        let leaf = CString::new(leaf_str.as_bytes()).map_err(|_| SafeFsError::InvalidPath("path contains NUL".into()))?;
        let mut cur = DirHandle::Borrowed(self.fd.as_fd());
        for seg in parents {
            let c_seg = CString::new(seg.as_bytes()).map_err(|_| SafeFsError::InvalidPath("path contains NUL".into()))?;
            let next = match open_dir_at(cur.as_fd(), &c_seg, seg, self.dev) {
                Ok(fd) => fd,
                Err(SafeFsError::NotFound) if create_parents => {
                    // SAFETY: `cur` is a valid dirfd and `c_seg` is a validated component.
                    let rc = unsafe { libc::mkdirat(cur.as_fd().as_raw_fd(), c_seg.as_ptr(), 0o755) };
                    if rc != 0 {
                        let e = io::Error::last_os_error();
                        if e.raw_os_error() != Some(libc::EEXIST) {
                            return Err(map_io_err(e));
                        }
                    }
                    open_dir_at(cur.as_fd(), &c_seg, seg, self.dev)?
                }
                Err(e) => return Err(e),
            };
            cur = DirHandle::Owned(next);
        }
        Ok((cur, leaf))
    }

    fn open_leaf_read_direct(&self, rel: &str, segs: &[String]) -> Result<OwnedFd, SafeFsError> {
        #[cfg(target_os = "macos")]
        if supports_nofollow_any() {
            let c_rel = CString::new(rel.as_bytes()).map_err(|_| SafeFsError::InvalidPath("path contains NUL".into()))?;
            // Single atomic kernel traversal forbidding symlinks at every component
            // (ancestor and leaf). XNU rejects combining `O_NOFOLLOW` with
            // `O_NOFOLLOW_ANY` (`EINVAL`), so `O_NOFOLLOW_ANY` is passed alone.
            let flags = libc::O_RDONLY | O_NOFOLLOW_ANY | libc::O_NONBLOCK | libc::O_CLOEXEC;
            // SAFETY: `self.fd` is a valid dirfd and `c_rel` is a validated NUL-terminated relative path.
            let raw = unsafe { libc::openat(self.fd.as_raw_fd(), c_rel.as_ptr(), flags) };
            if raw >= 0 {
                // SAFETY: `raw` is a newly opened fd.
                return Ok(unsafe { OwnedFd::from_raw_fd(raw) });
            }
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::ELOOP) => return Err(SafeFsError::SymlinkLeaf(format!("path {rel} traverses or names a symlink"))),
                Some(libc::ENOENT) => return Err(SafeFsError::NotFound),
                Some(libc::ENOTDIR) => return Err(SafeFsError::NotADirectory(format!("path {rel} has a non-directory parent"))),
                // Fall back to the component walk when the total relative path exceeds PATH_MAX (r5-Nit, N8).
                Some(libc::ENAMETOOLONG) => {}
                _ => return Err(SafeFsError::Io(err)),
            }
        }

        #[cfg(target_os = "linux")]
        {
            let c_rel = CString::new(rel.as_bytes()).map_err(|_| SafeFsError::InvalidPath("path contains NUL".into()))?;
            #[repr(C)]
            struct OpenHow {
                flags: u64,
                mode: u64,
                resolve: u64,
            }
            let how = OpenHow { flags: (libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC) as u64, mode: 0, resolve: RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS };
            // SAFETY: `SYS_openat2` takes `(dirfd, pathname, &open_how, sizeof(open_how))`.
            let raw = unsafe { libc::syscall(libc::SYS_openat2, self.fd.as_raw_fd(), c_rel.as_ptr(), &how as *const OpenHow, std::mem::size_of::<OpenHow>()) };
            if raw >= 0 {
                // SAFETY: `raw` is a newly opened fd.
                return Ok(unsafe { OwnedFd::from_raw_fd(raw as libc::c_int) });
            }
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::ELOOP) | Some(libc::EXDEV) => return Err(SafeFsError::SymlinkLeaf(format!("path {rel} traverses or names a symlink"))),
                Some(libc::ENOENT) => return Err(SafeFsError::NotFound),
                Some(libc::ENOTDIR) => return Err(SafeFsError::NotADirectory(format!("path {rel} has a non-directory parent"))),
                // Fall back to component walk when `openat2` is unavailable, blocked, or path > PATH_MAX.
                Some(libc::ENOSYS) | Some(libc::EPERM) | Some(libc::ENAMETOOLONG) => {}
                _ => return Err(SafeFsError::Io(err)),
            }
        }

        let (parent, leaf) = self.open_parent_dir(segs, false)?;
        open_leaf_nofollow_nonblock(parent.as_fd(), &leaf, rel)
    }
}

fn open_dir_at(parent: BorrowedFd<'_>, name: &CStr, label: &str, expected_dev: libc::dev_t) -> Result<OwnedFd, SafeFsError> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `parent` is a valid dirfd and `name` is a NUL-terminated component.
    let raw = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
    if raw < 0 {
        let err = io::Error::last_os_error();
        return Err(match err.raw_os_error() {
            Some(libc::ELOOP) => SafeFsError::SymlinkParent(format!("path {label} traverses a symlink parent")),
            Some(libc::ENOTDIR) => {
                // Distinguish a symlink-to-file (`SymlinkParent`) from a real regular file
                // replacing a tracked folder (`NotADirectory`, r5-SF4).
                if let Ok(st) = fstatat_nofollow(parent, name)
                    && (st.st_mode & libc::S_IFMT) == libc::S_IFLNK
                {
                    SafeFsError::SymlinkParent(format!("path {label} traverses a symlink parent"))
                } else {
                    SafeFsError::NotADirectory(format!("path {label} has a non-directory parent"))
                }
            }
            Some(libc::ENOENT) => SafeFsError::NotFound,
            Some(libc::ENAMETOOLONG) => SafeFsError::NameTooLong(format!("path component {label} is too long")),
            _ => SafeFsError::Io(err),
        });
    }
    // SAFETY: `raw` is a newly opened directory fd.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let st = fstat_fd(fd.as_fd())?;
    if st.st_dev != expected_dev {
        return Err(SafeFsError::EscapesRoot(format!("directory {label} crosses filesystem mount")));
    }
    Ok(fd)
}

fn open_leaf_nofollow_nonblock(parent: BorrowedFd<'_>, leaf: &CStr, rel: &str) -> Result<OwnedFd, SafeFsError> {
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: `parent` is a valid dirfd and `leaf` is a NUL-terminated component.
    let raw = unsafe { libc::openat(parent.as_raw_fd(), leaf.as_ptr(), flags) };
    if raw < 0 {
        let err = io::Error::last_os_error();
        return Err(match err.raw_os_error() {
            Some(libc::ELOOP) => SafeFsError::SymlinkLeaf(format!("path {rel} is a symlink")),
            Some(libc::ENOENT) => SafeFsError::NotFound,
            Some(libc::ENAMETOOLONG) => SafeFsError::NameTooLong(format!("path {rel} is too long")),
            _ => SafeFsError::Io(err),
        });
    }
    // SAFETY: `raw` is a newly opened fd.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

fn fstatat_nofollow(parent: BorrowedFd<'_>, name: &CStr) -> Result<libc::stat, SafeFsError> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `parent` is a valid dirfd, `name` is NUL-terminated, `st` is valid out memory.
    let rc = unsafe { libc::fstatat(parent.as_raw_fd(), name.as_ptr(), st.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW) };
    if rc != 0 {
        return Err(map_io_err(io::Error::last_os_error()));
    }
    // SAFETY: `fstatat` initialized `st` on success.
    Ok(unsafe { st.assume_init() })
}

fn lstat_path(path: &Path) -> Result<libc::stat, SafeFsError> {
    let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| SafeFsError::InvalidPath("path contains NUL".into()))?;
    let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `c_path` is NUL-terminated and `st` is valid out memory.
    let rc = unsafe { libc::lstat(c_path.as_ptr(), st.as_mut_ptr()) };
    if rc != 0 {
        return Err(map_io_err(io::Error::last_os_error()));
    }
    // SAFETY: `lstat` initialized `st` on success.
    Ok(unsafe { st.assume_init() })
}

fn fstat_fd(fd: BorrowedFd<'_>) -> Result<libc::stat, SafeFsError> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `fd` is a valid open fd and `st` is valid out memory.
    let rc = unsafe { libc::fstat(fd.as_raw_fd(), st.as_mut_ptr()) };
    if rc != 0 {
        return Err(map_io_err(io::Error::last_os_error()));
    }
    // SAFETY: `fstat` initialized `st` on success.
    Ok(unsafe { st.assume_init() })
}

/// Verify that an opened regular file is not hard-linked outside the workspace
/// and was not unlinked/replaced between `openat` and `fstat` (r5-SF1).
fn verify_not_hardlinked(parent: BorrowedFd<'_>, leaf: &CStr, fd_st: &libc::stat, rel: &str) -> Result<(), SafeFsError> {
    if fd_st.st_nlink != 1 {
        return Err(SafeFsError::HardLink(format!("path {rel} is a hard link (nlink={})", fd_st.st_nlink)));
    }
    let at_st = match fstatat_nofollow(parent, leaf) {
        Ok(st) => st,
        Err(SafeFsError::NotFound) => return Err(SafeFsError::HardLink(format!("path {rel} disappeared during open"))),
        Err(e) => return Err(e),
    };
    if at_st.st_dev != fd_st.st_dev || at_st.st_ino != fd_st.st_ino || at_st.st_nlink != 1 {
        return Err(SafeFsError::HardLink(format!("path {rel} failed hard-link identity check (nlink={})", at_st.st_nlink)));
    }
    Ok(())
}

fn readlinkat_os(parent: BorrowedFd<'_>, name: &CStr) -> Result<PathBuf, SafeFsError> {
    let mut cap = 256usize;
    loop {
        let mut buf = vec![0u8; cap];
        // SAFETY: `parent` is a valid dirfd, `name` is NUL-terminated, `buf` has `cap` writable bytes.
        let n = unsafe { libc::readlinkat(parent.as_raw_fd(), name.as_ptr(), buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
        if n < 0 {
            return Err(map_io_err(io::Error::last_os_error()));
        }
        let n = n as usize;
        if n < cap {
            buf.truncate(n);
            return Ok(PathBuf::from(OsString::from_vec(buf)));
        }
        cap = cap.saturating_mul(2);
        if cap > 64 * 1024 {
            return Err(SafeFsError::NameTooLong("symlink target exceeds 64 KiB".into()));
        }
    }
}

fn unlinkat_raw(parent: BorrowedFd<'_>, name: &CStr, flags: libc::c_int) -> Result<(), SafeFsError> {
    // SAFETY: `parent` is a valid dirfd and `name` is NUL-terminated.
    if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), flags) } != 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOENT) {
            return Ok(());
        }
        return Err(map_io_err(err));
    }
    Ok(())
}

fn set_errno(val: libc::c_int) {
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "netbsd", target_os = "openbsd", target_os = "dragonfly"))]
    // SAFETY: `__error` returns a valid thread-local pointer to `errno`.
    unsafe {
        *libc::__error() = val;
    }
    #[cfg(target_os = "linux")]
    // SAFETY: `__errno_location` returns a valid thread-local pointer to `errno`.
    unsafe {
        *libc::__errno_location() = val;
    }
}

fn read_dir_names(dir: BorrowedFd<'_>) -> Result<Vec<CString>, SafeFsError> {
    // Open an independent directory file description via `openat(dir, ".", ...)`
    // so `fdopendir`/`readdir` has its own read offset and never shares `dir`'s (r5-Nit).
    // SAFETY: `dir` is an open directory fd and `c"."` is NUL-terminated.
    let dup = unsafe { libc::openat(dir.as_raw_fd(), c".".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    if dup < 0 {
        return Err(map_io_err(io::Error::last_os_error()));
    }
    // SAFETY: `dup` transfers ownership to `fdopendir`.
    let raw_dir = unsafe { libc::fdopendir(dup) };
    if raw_dir.is_null() {
        let err = io::Error::last_os_error();
        // SAFETY: `fdopendir` failed, so we still own `dup`.
        unsafe { libc::close(dup) };
        return Err(map_io_err(err));
    }
    struct DirGuard(*mut libc::DIR);
    impl Drop for DirGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` is a valid `DIR*` returned by `fdopendir`.
            unsafe { libc::closedir(self.0) };
        }
    }
    let guard = DirGuard(raw_dir);
    let mut names = Vec::new();
    loop {
        // Clear `errno` before `readdir` and check after NULL so I/O errors are never truncated (r5-Nit).
        set_errno(0);
        // SAFETY: `guard.0` is an open `DIR*`.
        let ent = unsafe { libc::readdir(guard.0) };
        if ent.is_null() {
            let err = io::Error::last_os_error();
            if err.raw_os_error().unwrap_or(0) != 0 {
                return Err(map_io_err(err));
            }
            break;
        }
        // SAFETY: `ent` is valid until the next `readdir` call; `d_name` is NUL-terminated.
        let c_name = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
        let bytes = c_name.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        names.push(c_name.to_owned());
    }
    Ok(names)
}

fn hash_fd_streaming(fd: OwnedFd, buf: &mut [u8]) -> Result<crate::execution::ids::Digest, SafeFsError> {
    let mut file = File::from(fd);
    let mut hasher = sha2::Sha256::new();
    loop {
        let n = file.read(buf).map_err(map_io_err)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let hex = crate::record::hex::encode(&hasher.finalize());
    crate::execution::ids::Digest::parse(&format!("sha256:{hex}")).map_err(|e| SafeFsError::InvalidPath(e.to_string()))
}

fn read_fd_bounded(fd: OwnedFd, rel: &str, stat_size: libc::off_t, max_bytes: Option<u64>) -> Result<Vec<u8>, SafeFsError> {
    if let Some(limit) = max_bytes
        && stat_size >= 0
        && (stat_size as u64) > limit
    {
        return Err(SafeFsError::Oversized { path: rel.to_string(), limit });
    }
    let mut file = File::from(fd);
    let mut bytes = Vec::new();
    match max_bytes {
        Some(limit) => {
            Read::by_ref(&mut file).take(limit.saturating_add(1)).read_to_end(&mut bytes).map_err(map_io_err)?;
            if bytes.len() as u64 > limit {
                return Err(SafeFsError::Oversized { path: rel.to_string(), limit });
            }
        }
        None => {
            file.read_to_end(&mut bytes).map_err(map_io_err)?;
        }
    }
    Ok(bytes)
}

fn unique_tmp_name() -> String {
    format!(".wh-tmp-{}", super::journal::random_id().hex())
}

fn map_io_err(err: io::Error) -> SafeFsError {
    match err.raw_os_error() {
        Some(libc::ENOENT) => SafeFsError::NotFound,
        Some(libc::ENAMETOOLONG) => SafeFsError::NameTooLong(err.to_string()),
        Some(libc::ELOOP) => SafeFsError::SymlinkLeaf(err.to_string()),
        _ => SafeFsError::Io(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    fn tmp_root(tag: &str) -> (PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("wh-safefs-{tag}-{}-{}", std::process::id(), unique_tmp_name()));
        let ws = base.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        (base, ws)
    }

    #[test]
    fn macos_symlinked_tmpdir_and_write_read_remove_roundtrip() {
        let (base, ws) = tmp_root("rt");
        let root = Root::open(&ws).unwrap();
        // On macOS, TMPDIR often lives under `/var -> /private/var`; canon_path must resolve it.
        assert_eq!(root.canon_path(), realpath_of(&ws).unwrap());

        root.write_file("a/b/hello.txt", b"hello\n", 0o644, true).unwrap();
        let got = root.read_regular_file("a/b/hello.txt", Some(1024), true).unwrap();
        assert_eq!(got, b"hello\n");

        root.remove_file_no_symlink("a/b/hello.txt").unwrap();
        assert!(matches!(root.read_regular_file("a/b/hello.txt", None, true), Err(SafeFsError::NotFound)));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn refuses_symlink_parent_leaf_hardlink_and_fifo_without_blocking() {
        let (base, ws) = tmp_root("guards");
        let secret_dir = base.join("secret");
        std::fs::create_dir_all(&secret_dir).unwrap();
        std::fs::write(secret_dir.join("k"), b"SECRET").unwrap();
        std::fs::write(base.join("outside.txt"), b"OUT").unwrap();

        std::os::unix::fs::symlink(&secret_dir, ws.join("dir_lnk")).unwrap();
        std::os::unix::fs::symlink(secret_dir.join("k"), ws.join("leaf_lnk")).unwrap();
        std::fs::hard_link(base.join("outside.txt"), ws.join("hl.txt")).unwrap();
        let fifo = ws.join("pipe");
        let fifo_c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);

        let root = Root::open(&ws).unwrap();
        assert!(root.read_regular_file("dir_lnk/k", None, true).is_err());
        assert!(root.read_regular_file("leaf_lnk", None, true).is_err());
        assert!(matches!(root.read_regular_file("hl.txt", None, true), Err(SafeFsError::HardLink(_))));
        assert!(matches!(root.read_scan_entry("dir_lnk/k", 1024), Err(SafeFsError::SymlinkParent(_))));
        assert!(matches!(root.read_scan_entry("hl.txt", 1024), Err(SafeFsError::HardLink(_))));

        // FIFO must be refused immediately without blocking.
        let t0 = Instant::now();
        assert!(matches!(root.read_regular_file("pipe", None, true), Err(SafeFsError::NotRegularFile(_))));
        assert!(matches!(root.read_scan_entry("pipe", 1024), Err(SafeFsError::NotRegularFile(_))));
        assert!(t0.elapsed() < Duration::from_secs(1), "FIFO check must not block");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn refuses_name_over_255_bytes_and_dot_git_streams_and_targets() {
        let long = "a".repeat(256);
        assert!(matches!(validate_rel_path(&long), Err(SafeFsError::NameTooLong(_))));
        for bad in [".git", ".GIT", ".git:x", ".git::$INDEX_ALLOCATION", ".GIT:stream", "a/.git:foo/b", ".git.", "git~1"] {
            assert!(validate_rel_path(bad).is_err(), "{bad:?} must be refused");
        }
        assert!(validate_rel_path(".gitattributes").is_ok());
        assert!(validate_rel_path(".gitmodules").is_ok());
        assert!(target_touches_dot_git(Path::new("../wt/.git/hooks")));
        assert!(target_touches_dot_git(Path::new(".GIT")));
        assert!(target_touches_dot_git(Path::new("sub/.git:stream")));
        assert!(!target_touches_dot_git(Path::new("README.md")));
    }

    #[test]
    fn dangling_missing_dotdot_symlink_and_recursive_removal_with_nested_symlink() {
        let (base, ws) = tmp_root("dangling");
        let victim = base.join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("keep.txt"), b"precious").unwrap();

        std::fs::create_dir_all(ws.join("sub")).unwrap();
        std::os::unix::fs::symlink("n/../victim", ws.join("sub/link")).unwrap();
        let root = Root::open(&ws).unwrap();
        assert!(root.verify_all_symlinks().is_err(), "dangling missing/.. must be refused");

        // Recursive removal removes a folder containing a symlink to victim without touching victim.
        std::fs::create_dir_all(ws.join("ex/inner")).unwrap();
        std::fs::write(ws.join("ex/inner/f.txt"), b"x").unwrap();
        std::os::unix::fs::symlink(&victim, ws.join("ex/inner/esc")).unwrap();
        root.remove_entry_recursive_no_symlink("ex").unwrap();
        assert!(!ws.join("ex").exists());
        assert!(victim.join("keep.txt").exists(), "recursive removal must never follow symlinks");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn atomic_rename_swap_never_leaks_secret_through_safe_fs() {
        unsafe extern "C" {
            fn renamex_np(from: *const libc::c_char, to: *const libc::c_char, flags: u32) -> libc::c_int;
        }
        let (base, ws) = tmp_root("race");
        let secret = base.join("secret");
        std::fs::create_dir_all(ws.join("d")).unwrap();
        std::fs::create_dir_all(&secret).unwrap();
        std::fs::write(secret.join("id"), b"TOP-SECRET\n").unwrap();
        std::fs::write(ws.join("d/id"), b"decoy\n").unwrap();
        std::os::unix::fs::symlink(&secret, ws.join("lnk")).unwrap();

        let a = CString::new(ws.join("d").as_os_str().as_bytes()).unwrap();
        let b = CString::new(ws.join("lnk").as_os_str().as_bytes()).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let flipper = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    unsafe { renamex_np(a.as_ptr(), b.as_ptr(), 0x2) };
                }
            })
        };

        let root = Root::open(&ws).unwrap();
        let started = Instant::now();
        let mut leaked = 0usize;
        while started.elapsed() < Duration::from_secs(2) {
            if let Ok(bytes) = root.read_regular_file("d/id", Some(1024), true)
                && bytes == b"TOP-SECRET\n"
            {
                leaked += 1;
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        let _ = flipper.join();
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(leaked, 0, "safe_fs must never follow a swapped symlink ancestor");
    }
}
