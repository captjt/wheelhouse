//! Code bundles for M4 workspaces, and A3b when one can't be made.
//!
//! When a worker has no local clone for a repo, has `TrustClass::Sandbox`,
//! is restoring a `moving` lineage, or lacked a thin bundle's prerequisite,
//! the control plane cuts a verified Git bundle from its own clone off the
//! hub lock, keeps it in `blobs` keyed by `(repo, base, head, full)` so a
//! fan-out makes one, and hands it out as `CodeSource::Bundle`.
//!
//! If the bundle cannot be made (missing clone, missing commit, git error),
//! [`fail_a3b`] ends the attempt `not_started` with `bundle_failed` through
//! A3b and requeues the run counted.

use anyhow::{Context, Result, anyhow, bail};
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use super::admit::{self, Effects, End};
use super::store as cs;
use crate::execution::codes::{Outcome, ReasonCode};
use crate::execution::ids::{AttemptRef, Digest, GitOid};
use crate::execution::state::AttemptPhase;
use crate::execution::transition::{self as tr, Actor, Event};
use crate::execution::wire::{self, Command as WireCmd, Lane};
use crate::execution::workspace::CodeSource;
use crate::hub::{Core, Shared, Who};

/// Config every git command on the control plane's clone carries so it never
/// triggers auto-gc, maintenance, or prompts.
const QUIET: [&str; 4] = ["-c", "maintenance.auto=false", "-c", "gc.auto=0"];

/// Default timeout for control-plane network git operations (`ls-remote`, `fetch`).
pub const DEFAULT_NETWORK_TIMEOUT: Duration = Duration::from_secs(60);

/// Clone resolution and git binary for bundle creation. `Default` uses the
/// host's configured Build/Review clones and `git` on PATH; tests override it.
#[derive(Clone, Debug)]
pub struct Settings {
    pub clones: Option<BTreeMap<String, PathBuf>>,
    pub git: PathBuf,
    pub env: Vec<(String, String)>,
    pub network_timeout: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { clones: None, git: PathBuf::from("git"), env: Vec::new(), network_timeout: DEFAULT_NETWORK_TIMEOUT }
    }
}

impl Settings {
    pub fn resolve_clone(&self, repo: &str) -> Option<PathBuf> {
        match &self.clones {
            Some(m) => m.get(repo).cloned(),
            None => resolve_repo_dir(repo, crate::worker::workspace::configured_clones().get(repo).map(PathBuf::as_path), &crate::paths::state_dir()),
        }
    }
}

/// Path to a headless control-plane bare mirror for `repo`:
/// `<state_dir>/mirrors/<owner>/<name>.git`, strictly isolated from the
/// publisher's own `<state_dir>/publisher/<owner>/<name>.git` clones so
/// publisher repack/prune operations never race with bundle cuts, checkpoints,
/// witnessed check repeats, or Review/Build reads.
pub fn mirror_path(state_dir: &Path, repo: &str) -> Result<PathBuf> {
    let lower = repo.trim().to_ascii_lowercase();
    if !crate::fleet::controllers::repo_ok(&lower) {
        bail!("invalid repo slug {repo:?}");
    }
    let (owner, name) = lower.split_once('/').ok_or_else(|| anyhow!("invalid repo slug {repo:?}"))?;
    Ok(state_dir.join("mirrors").join(owner).join(format!("{name}.git")))
}

/// Whether `path` points to the headless bare mirror for `repo` under `state_dir`.
pub fn is_mirror_dir(state_dir: &Path, repo: &str, path: &Path) -> bool {
    let Ok(mirror) = mirror_path(state_dir, repo) else { return false };
    canonical_lock_key(path) == canonical_lock_key(&mirror)
}

/// Resolve a control-plane git directory for `repo`: prefers an existing
/// configured local checkout, falling back to the headless bare mirror at
/// `<state_dir>/mirrors/<owner>/<name>.git` when that bare mirror exists.
pub fn resolve_repo_dir(repo: &str, configured: Option<&Path>, state_dir: &Path) -> Option<PathBuf> {
    if let Some(p) = configured
        && !p.as_os_str().is_empty()
        && p.is_dir()
    {
        return Some(p.to_path_buf());
    }
    if let Ok(bare) = mirror_path(state_dir, repo)
        && bare.join("HEAD").is_file()
    {
        return Some(bare);
    }
    None
}

fn check_mirror_dir(path: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(path).with_context(|| format!("lstat {}", path.display()))?;
    if meta.file_type().is_symlink() {
        bail!("mirror path {} is a symlink", path.display());
    }
    if !meta.is_dir() {
        bail!("mirror path {} is not a directory", path.display());
    }
    Ok(())
}

fn ensure_mirror_parents(mirror_dir: &Path) -> Result<()> {
    let Some(owner_dir) = mirror_dir.parent() else {
        bail!("invalid mirror path {}", mirror_dir.display());
    };
    let Some(mirrors_root) = owner_dir.parent() else {
        bail!("invalid mirror path {}", mirror_dir.display());
    };
    if let Some(state_root) = mirrors_root.parent()
        && !state_root.exists()
    {
        std::fs::create_dir_all(state_root).with_context(|| format!("creating {}", state_root.display()))?;
    }
    for dir in [mirrors_root, owner_dir] {
        match std::fs::symlink_metadata(dir) {
            Ok(_) => check_mirror_dir(dir)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(dir).with_context(|| format!("creating {}", dir.display()))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
                }
            }
            Err(e) => return Err(e).with_context(|| format!("lstat {}", dir.display())),
        }
    }
    Ok(())
}

/// Build a hardened git command for headless mirror clone/fetch operations,
/// using `GitEnv` (`remote_url` + optional `gh` credential helper).
fn mirror_git_cmd(git: &Path, dir: Option<&Path>, env: &super::publisher::push::GitEnv, args: &[&str]) -> Result<Command> {
    if let Some(ref gh_cfg) = env.gh_config_dir {
        let host = env.effective_host().map_err(anyhow::Error::msg)?;
        let _ = super::publisher::push::ensure_gh_config_dir_for_host(gh_cfg, None, false, &host);
    }
    let mut cmd = Command::new(git);
    if let Some(d) = dir {
        cmd.arg("-C").arg(d);
    }
    cmd.args(crate::review::rounds::SAFE_GIT).args(QUIET).args(["-c", "core.askPass=", "-c", "credential.helper="]);
    if let Ok(helper) = env.credential_helper_arg() {
        cmd.args(["-c", &helper]);
    }
    cmd.args(args);
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GH_PROMPT_DISABLED", "1")
        .env("NO_COLOR", "1")
        .env("LC_ALL", "C")
        .env_remove("CDPATH");
    for v in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY"] {
        cmd.env_remove(v);
    }
    if let Some(ref gh_cfg) = env.gh_config_dir {
        cmd.env("GH_CONFIG_DIR", gh_cfg);
    }
    for (k, v) in &env.extra_env {
        cmd.env(k, v);
    }
    Ok(cmd)
}

fn run_mirror_git_timeout(mut cmd: Command, what: &str, timeout: Duration) -> Result<String> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().with_context(|| format!("spawning git {what}"))?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stdout_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stderr_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait().with_context(|| format!("waiting on git {what}"))? {
            Some(st) => break st,
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    bail!("git {what} timed out after {} ms", timeout.as_millis());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    };
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    if !status.success() {
        let err = String::from_utf8_lossy(&stderr);
        bail!("git {what} failed: {}", crate::runtime::redact_secrets(err.trim()));
    }
    Ok(String::from_utf8_lossy(&stdout).into_owned())
}

/// Ensure (and optionally fetch from origin) the headless bare mirror at
/// `mirror_dir` while the caller ALREADY holds `clone_lock(mirror_dir)`.
pub(crate) fn ensure_mirror_locked(mirror_dir: &Path, repo: &str, env: &super::publisher::push::GitEnv, fetch_if_exists: bool, git_bin: &Path, timeout: Duration) -> Result<()> {
    let url = env.remote_url(repo).map_err(anyhow::Error::msg)?;
    if mirror_dir.join("HEAD").is_file() {
        check_mirror_dir(mirror_dir)?;
        if fetch_if_exists {
            let cmd = mirror_git_cmd(git_bin, Some(mirror_dir), env, &["fetch", "--no-tags", "--quiet", "--end-of-options", &url, "+refs/heads/*:refs/remotes/origin/*"])?;
            run_mirror_git_timeout(cmd, "fetch mirror", timeout)?;
        }
        return Ok(());
    }
    if mirror_dir.symlink_metadata().is_ok() {
        bail!("mirror path {} exists and is not a bare repository", mirror_dir.display());
    }
    ensure_mirror_parents(mirror_dir)?;
    let tmp_name = format!("{}.tmp.{}", mirror_dir.file_name().and_then(|s| s.to_str()).unwrap_or("repo.git"), cs::new_id().hex());
    let tmp_dir = mirror_dir.with_file_name(tmp_name);
    let tmp_str = tmp_dir.to_string_lossy().into_owned();
    let cmd = mirror_git_cmd(git_bin, None, env, &["clone", "--bare", "--quiet", "--end-of-options", &url, &tmp_str])?;
    if let Err(e) = run_mirror_git_timeout(cmd, "clone --bare mirror", timeout) {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        return Err(e);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp_dir, std::fs::Permissions::from_mode(0o700));
    }
    if let Err(e) = std::fs::rename(&tmp_dir, mirror_dir) {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        if !mirror_dir.join("HEAD").is_file() {
            return Err(e).with_context(|| format!("installing bare mirror {}", mirror_dir.display()));
        }
    }
    Ok(())
}

/// Synchronously ensure (and optionally fetch) `<state_dir>/mirrors/<owner>/<name>.git`
/// under `clone_lock`.
pub(crate) fn ensure_mirror_sync(state_dir: &Path, repo: &str, env: &super::publisher::push::GitEnv, fetch_if_exists: bool, git_bin: &Path, timeout: Duration) -> Result<PathBuf> {
    let mirror_dir = mirror_path(state_dir, repo)?;
    let lock = clone_lock(&mirror_dir);
    let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
    ensure_mirror_locked(&mirror_dir, repo, env, fetch_if_exists, git_bin, timeout)?;
    Ok(mirror_dir)
}

pub(crate) fn default_mirror_git_env(state_dir: &Path, extra_env: &[(String, String)]) -> super::publisher::push::GitEnv {
    super::publisher::push::GitEnv { gh_config_dir: Some(super::publisher::push::gh_config_dir(state_dir)), extra_env: extra_env.to_vec(), ..Default::default() }
}

/// Return a configured local checkout for `repo` if one exists on this host,
/// otherwise ensure the headless bare mirror at `<state_dir>/mirrors/<owner>/<name>.git`
/// exists (cloning bare from origin if needed) so a completely headless control
/// plane requires zero local user working checkouts.
pub async fn ensure_control_repo(state_dir: &Path, repo: &str, env: &super::publisher::push::GitEnv) -> Result<PathBuf> {
    if let Some(p) = current_settings().clones.as_ref().and_then(|m| m.get(repo)).filter(|p| p.is_dir()).cloned() {
        return Ok(p);
    }
    if let Some(p) = resolve_repo_dir(repo, crate::worker::workspace::configured_clones().get(repo).map(PathBuf::as_path), state_dir) {
        return Ok(p);
    }
    let state = state_dir.to_path_buf();
    let repo_s = repo.to_string();
    let env_c = env.clone();
    let settings = current_settings();
    tokio::task::spawn_blocking(move || ensure_mirror_sync(&state, &repo_s, &env_c, false, &settings.git, settings.network_timeout)).await.context("mirror task failed")?
}

/// Resolve an existing checkout or bare mirror for `repo` (preferring an explicit
/// `configured` path if present and on disk), or lazily mirror it into
/// `<state_dir>/mirrors/<owner>/<name>.git` for headless control-plane use.
pub async fn resolve_or_ensure_repo_dir(repo: &str, configured: Option<&Path>, state_dir: &Path) -> Result<PathBuf> {
    if let Some(p) = resolve_repo_dir(repo, configured, state_dir) {
        return Ok(p);
    }
    if let Some(p) = current_settings().resolve_clone(repo).filter(|p| p.is_dir()) {
        return Ok(p);
    }
    let settings = current_settings();
    let env = default_mirror_git_env(state_dir, &settings.env);
    let state = state_dir.to_path_buf();
    let repo_s = repo.to_string();
    tokio::task::spawn_blocking(move || ensure_mirror_sync(&state, &repo_s, &env, false, &settings.git, settings.network_timeout)).await.context("mirror task failed")?
}

/// Process-wide test/runtime override for control-plane clone settings.
static SETTINGS_OVERRIDE: LazyLock<Mutex<Option<Settings>>> = LazyLock::new(Default::default);

/// Current control-plane bundle settings.
pub fn current_settings() -> Settings {
    SETTINGS_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default()
}

/// Override control-plane clone settings (used by tests and stand-in hubs).
#[cfg(test)]
pub fn set_test_settings(s: Option<Settings>) {
    *SETTINGS_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()) = s;
}

fn canonical_lock_key(path: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(path) {
        return c;
    }
    let mut tail = Vec::new();
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(mut base) = std::fs::canonicalize(parent) {
            for part in tail.into_iter().rev() {
                base.push(part);
            }
            return base;
        }
        cur = parent;
    }
    path.to_path_buf()
}

/// Per-clone lock so concurrent bundle cuts or checkpoint fetches on the same
/// control-plane clone never collide on temporary refs or git locks.
pub(crate) fn clone_lock(clone: &Path) -> Arc<Mutex<()>> {
    static LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = LazyLock::new(Default::default);
    let key = canonical_lock_key(clone);
    LOCKS.lock().unwrap_or_else(|e| e.into_inner()).entry(key).or_default().clone()
}

/// Run a git command synchronously in `dir`, returning stdout on success.
pub(crate) fn run_git(git: &Path, env: &[(String, String)], dir: &Path, args: &[&str]) -> Result<String> {
    let mut cmd = git_command(git, env, dir, args);
    let out = cmd.output().with_context(|| format!("running {} in {}", git.display(), dir.display()))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("git {} failed: {}", args.first().copied().unwrap_or_default(), err.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Run a git command in `dir` with a hard wall-clock `timeout`, killing and
/// reaping the child process if it stalls.
pub(crate) fn run_git_timeout(git: &Path, env: &[(String, String)], dir: &Path, args: &[&str], timeout: Duration) -> Result<String> {
    let mut cmd = git_command(git, env, dir, args);
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().with_context(|| format!("spawning {} in {}", git.display(), dir.display()))?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stdout_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stderr_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait().with_context(|| format!("waiting on {} in {}", git.display(), dir.display()))? {
            Some(st) => break st,
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    bail!("git {} timed out after {} ms", args.first().copied().unwrap_or_default(), timeout.as_millis());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    };
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    if !status.success() {
        let err = String::from_utf8_lossy(&stderr);
        bail!("git {} failed: {}", args.first().copied().unwrap_or_default(), err.trim());
    }
    Ok(String::from_utf8_lossy(&stdout).into_owned())
}

fn git_command(git: &Path, env: &[(String, String)], dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(git);
    cmd.arg("-C").arg(dir).args(QUIET).args(args);
    cmd.env("GIT_TERMINAL_PROMPT", "0").env("GIT_OPTIONAL_LOCKS", "0").env("LC_ALL", "C");
    for v in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY"] {
        cmd.env_remove(v);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd
}

/// Meta cache key for a bundle `(repo, base, head, full)`.
pub fn cache_key(repo: &str, base: Option<&GitOid>, head: &GitOid, full: bool) -> String {
    let base_part = if full { "full" } else { base.map_or("full", GitOid::as_str) };
    format!("exec.bundle:{repo}:{base_part}:{head}:{}", if full { "full" } else { "thin" })
}

/// Cut a full or thin git bundle from `clone` into bytes, returning
/// `(bytes, refs_map, effective_base)`. Runs synchronously; call off the hub lock.
///
/// - When `full` is true or `base` is `None`: creates a full bundle containing
///   every object reachable from `head`, with `effective_base = None`.
/// - When `full` is false and `base` is `Some(b)`: if `b != head` and `b` is
///   an ancestor of `head` in `clone`, creates a thin bundle `^b <ref>` with
///   `effective_base = Some(b)`; if `b == head` (zero commits between base and
///   head), creates a full bundle of `head` so git never rejects an empty bundle.
///
/// Output of [`cut_bundle`]: `(bundle_bytes, refs_map, effective_base)`.
pub type CutBundle = (Vec<u8>, BTreeMap<String, GitOid>, Option<GitOid>);

/// Cut a git bundle (full or thin) from `clone` into bytes using a private
/// `refs/wh/cut/*` ref (cleaned up on return) so shared owner branches under
/// `refs/heads/*` are never moved.
pub fn cut_bundle(clone: &Path, git: &Path, env: &[(String, String)], base: Option<&GitOid>, head: &GitOid, full: bool, ref_name: &str) -> Result<CutBundle> {
    let lock = clone_lock(clone);
    let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
    cut_bundle_locked(clone, git, env, base, head, full, ref_name)
}

fn cut_bundle_locked(clone: &Path, git: &Path, env: &[(String, String)], base: Option<&GitOid>, head: &GitOid, full: bool, _ref_name: &str) -> Result<CutBundle> {
    run_git(git, env, clone, &["cat-file", "-e", &format!("{head}^{{commit}}")]).with_context(|| format!("clone {} lacks commit {head}", clone.display()))?;

    let eff_base = if !full
        && let Some(b) = base
        && b != head
        && run_git(git, env, clone, &["cat-file", "-e", &format!("{b}^{{commit}}")]).is_ok()
        && run_git(git, env, clone, &["merge-base", "--is-ancestor", b.as_str(), head.as_str()]).is_ok()
    {
        Some(b.clone())
    } else {
        None
    };

    // Use an isolated private ref under `refs/wh/cut/*` so shared owner
    // branches (`refs/heads/wh/*`, `refs/heads/main`, etc.) are never moved.
    let private_ref = format!("refs/wh/cut/{}", cs::new_id().hex());
    run_git(git, env, clone, &["update-ref", &private_ref, head.as_str()])?;

    struct DeleteRef<'a> {
        git: &'a Path,
        env: &'a [(String, String)],
        clone: &'a Path,
        ref_name: &'a str,
    }
    impl Drop for DeleteRef<'_> {
        fn drop(&mut self) {
            let _ = run_git(self.git, self.env, self.clone, &["update-ref", "-d", self.ref_name]);
        }
    }
    let _guard = DeleteRef { git, env, clone, ref_name: &private_ref };

    let tmp_dir = std::env::temp_dir().join(format!("wh-bundle-{}", cs::new_id().hex()));
    std::fs::create_dir_all(&tmp_dir)?;
    let bundle_path = tmp_dir.join("code.bundle");
    let bundle_str = bundle_path.to_string_lossy().into_owned();

    let res = match &eff_base {
        Some(b) => run_git(git, env, clone, &["bundle", "create", &bundle_str, &format!("^{b}"), &private_ref]),
        None => run_git(git, env, clone, &["bundle", "create", &bundle_str, &private_ref]),
    };
    let bytes = match res {
        Ok(_) => std::fs::read(&bundle_path).context("reading created bundle")?,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&tmp_dir);
            return Err(e);
        }
    };
    let _ = std::fs::remove_dir_all(&tmp_dir);

    drop(_guard);
    let mut refs = BTreeMap::new();
    refs.insert(private_ref, head.clone());
    Ok((bytes, refs, eff_base))
}

/// Seed a cached full bundle blob in `blobs` and `meta` for simulated clusters
/// (`control::sim`, and P05's soak) so `prepare_choice` hands out a real
/// `CodeSource::Bundle` without a host git checkout.
#[cfg(any(test, feature = "faults"))]
pub fn seed_bundle(core: &mut Core, repo: &str, head: &GitOid, bytes: &[u8]) -> Result<CodeSource> {
    let digest = Digest::of(bytes);
    let mut refs = BTreeMap::new();
    refs.insert("refs/wh/head".to_string(), head.clone());
    let src = CodeSource::Bundle { digest: digest.clone(), bytes: bytes.len() as u64, refs, base: None };
    let key = cache_key(repo, None, head, true);
    let at = core.clock.wall();
    core.store.put_blob(digest.hex(), bytes, &at)?;
    core.store.meta_set(&key, &serde_json::to_string(&src)?)?;
    Ok(src)
}

/// Look up a cached bundle in SQLite, returning `Some(CodeSource::Bundle)`
/// when the cache entry and its blob are both present.
pub fn cached(c: &rusqlite::Connection, repo: &str, base: Option<&GitOid>, head: &GitOid, full: bool) -> Result<Option<CodeSource>> {
    use rusqlite::OptionalExtension;
    let key = cache_key(repo, base, head, full);
    let Some(raw): Option<String> = c.query_row("SELECT v FROM meta WHERE k = ?1", [&key], |r| r.get(0)).optional()? else { return Ok(None) };
    let Ok(src) = serde_json::from_str::<CodeSource>(&raw) else { return Ok(None) };
    if let CodeSource::Bundle { ref digest, .. } = src {
        let has: bool = c.query_row("SELECT EXISTS (SELECT 1 FROM blobs WHERE digest = ?1)", [digest.hex()], |r| r.get(0))?;
        if has {
            return Ok(Some(src));
        }
    }
    Ok(None)
}

/// Make (or reuse cached) a bundle from the control plane's clone off the hub
/// lock, store it in `blobs` under bare hex, and return `CodeSource::Bundle`.
pub async fn make(shared: &Shared, repo: &str, base: Option<&GitOid>, head: &GitOid, full: bool) -> Result<CodeSource> {
    let settings = current_settings();
    make_with(shared, &settings, repo, base, head, full, "refs/wh/head").await
}

/// `make` with explicit [`Settings`] and ref name.
pub async fn make_with(shared: &Shared, settings: &Settings, repo: &str, base: Option<&GitOid>, head: &GitOid, full: bool, ref_name: &str) -> Result<CodeSource> {
    {
        let core = shared.lock();
        if let Some(hit) = cached(core.store.conn(), repo, base, head, full)? {
            return Ok(hit);
        }
    }
    let settings = settings.clone();
    let repo_s = repo.to_string();
    let base_c = base.cloned();
    let head_c = head.clone();
    let ref_s = ref_name.to_string();
    let (bytes, refs, eff_base) = tokio::task::spawn_blocking(move || {
        let state_dir = crate::paths::state_dir();
        if let Some(clone) = settings.resolve_clone(&repo_s) {
            let lock = clone_lock(&clone);
            let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
            match cut_bundle_locked(&clone, &settings.git, &settings.env, base_c.as_ref(), &head_c, full, &ref_s) {
                Ok(res) => return Ok(res),
                Err(first_err) if settings.clones.is_none() && is_mirror_dir(&state_dir, &repo_s, &clone) => {
                    // Headless bare mirror lacked the commit: lazily fetch from origin and retry once.
                    let env = default_mirror_git_env(&state_dir, &settings.env);
                    if ensure_mirror_locked(&clone, &repo_s, &env, true, &settings.git, settings.network_timeout).is_ok() {
                        return cut_bundle_locked(&clone, &settings.git, &settings.env, base_c.as_ref(), &head_c, full, &ref_s);
                    }
                    return Err(first_err);
                }
                Err(e) => return Err(e),
            }
        }
        if settings.clones.is_none() {
            let mirror = mirror_path(&state_dir, &repo_s)?;
            let lock = clone_lock(&mirror);
            let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
            let env = default_mirror_git_env(&state_dir, &settings.env);
            ensure_mirror_locked(&mirror, &repo_s, &env, true, &settings.git, settings.network_timeout)?;
            return cut_bundle_locked(&mirror, &settings.git, &settings.env, base_c.as_ref(), &head_c, full, &ref_s);
        }
        bail!("control plane has no clone configured for {repo_s}")
    })
    .await
    .context("bundle task failed")??;

    let digest = Digest::of(&bytes);
    let src = CodeSource::Bundle { digest: digest.clone(), bytes: bytes.len() as u64, refs, base: eff_base };
    let key = cache_key(repo, base, head, full);
    let json = serde_json::to_string(&src)?;
    {
        let mut core = shared.lock();
        let at = core.clock.wall();
        core.store.put_blob(digest.hex(), &bytes, &at)?;
        core.store.meta_set(&key, &json)?;
    }
    Ok(src)
}

/// A3b: bundle creation failed before `Prepare` was sent.
/// Ends the `Offered` or `Reserved` attempt `not_started` with `bundle_failed`,
/// releases allocations, queues `ReleaseOffer` to its worker, and requeues the
/// run (R4, counted). No record entry is written when requeued.
pub fn fail_a3b(core: &mut Core, me: AttemptRef, why: &str) -> Result<bool> {
    let at = core.clock.wall();
    let (ended, _) = core.commit(&[Who::Hub], |tx, s| {
        let c = tx.conn();
        let (Some(r), Some(a)) = (cs::run(c, me.run)?, cs::attempt(c, me)?) else { return Ok(false) };
        if !matches!(a.phase, AttemptPhase::Offered | AttemptPhase::Reserved) {
            return Ok(false);
        }
        // Guard: no Prepare was ever sent for this attempt.
        let prepared: bool = c.query_row(
            "SELECT EXISTS (SELECT 1 FROM exec_outbox WHERE run_id = ?1 AND n = ?2 AND body LIKE '%\"type\":\"prepare\"%')",
            rusqlite::params![me.run.hex(), me.n],
            |x| x.get(0),
        )?;
        if prepared {
            return Ok(false);
        }
        let Ok(step) = tr::step(&a.attempt(), &Event::SourceFailed, Actor::Control) else {
            return Ok(false);
        };
        if let (Some(w), Some(offer)) = (a.worker_id, a.offer_id) {
            let release = WireCmd::ReleaseOffer(wire::ReleaseOffer { offer, attempt: me });
            cs::outbox_push(c, &cs::worker_principal(w), Lane::Run, Some(me), Some(a.revision), release, &at)?;
        }
        let fx = Effects {
            end: Some(End { retryable: true, counted: true, ..End::new(Outcome::NotStarted, ReasonCode::BundleFailed) }),
            queue: Some((ReasonCode::BundleFailed, format!("Waiting · couldn't make a bundle for the workspace ({why})"))),
            at: Some(at.clone()),
            ..Default::default()
        };
        admit::apply(tx, s, &r, &a, step, fx)?;
        Ok(true)
    })?;
    if ended {
        core.runs.changed(me.run);
        core.runs.outbox.notify_waiters();
        core.runs.wake();
    }
    Ok(ended)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::ids::{RunId, WorkerId};

    fn git_sync(dir: &Path, args: &[&str]) -> String {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(dir).args(args);
        cmd.env("GIT_AUTHOR_NAME", "test").env("GIT_AUTHOR_EMAIL", "test@test").env("GIT_COMMITTER_NAME", "test").env("GIT_COMMITTER_EMAIL", "test@test");
        for (k, v) in crate::paths::test_git_env() {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Sprint 4 Task 4.3: a completely headless control plane (ZERO local user
    /// working checkout!) mirrors a repo via `ensure_control_repo` into
    /// `<WH_STATE>/mirrors/<owner>/<name>.git` (isolated from `publisher/`), and runs:
    /// 1. `bundles::cut_bundle` (thin & full)
    /// 2. `checkpoints::make_branch_checkpoint` + `checkpoints::verify_with` (cleaning `refs/wh/checkpoints/*`)
    /// 3. `checks::repeat_with` (cloning an isolated `--no-hardlinks` scratch repo from the bare mirror)
    #[tokio::test]
    async fn headless_bare_mirror_supports_bundles_checkpoints_and_repeat_checks() {
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-s4-headless-{}", cs::new_id().short())));
        let origin_bare = dir.0.join("origin/acme/headless.git");
        let seed_wt = dir.0.join("seed-wt");
        let state_dir = dir.0.join("state");
        std::fs::create_dir_all(&origin_bare).unwrap();
        std::fs::create_dir_all(&seed_wt).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();

        // Seed a bare origin with 2 commits and a passing check script, then DELETE seed_wt so ZERO user checkout exists!
        git_sync(&origin_bare, &["init", "--bare", "-b", "main"]);
        git_sync(&seed_wt, &["init", "-b", "main"]);
        std::fs::write(seed_wt.join("README.md"), "v1\n").unwrap();
        git_sync(&seed_wt, &["add", "."]);
        git_sync(&seed_wt, &["commit", "-m", "initial"]);
        let base_sha = git_sync(&seed_wt, &["rev-parse", "HEAD"]);
        std::fs::write(seed_wt.join("README.md"), "v2\n").unwrap();
        std::fs::write(seed_wt.join("check.txt"), "ok\n").unwrap();
        git_sync(&seed_wt, &["add", "."]);
        git_sync(&seed_wt, &["commit", "-m", "second"]);
        let head_sha = git_sync(&seed_wt, &["rev-parse", "HEAD"]);
        git_sync(&seed_wt, &["remote", "add", "origin", origin_bare.to_str().unwrap()]);
        git_sync(&seed_wt, &["push", "origin", "main"]);
        std::fs::remove_dir_all(&seed_wt).unwrap();
        assert!(!seed_wt.exists(), "zero user working checkout must exist");

        let base_oid = GitOid::parse(&base_sha).unwrap();
        let head_oid = GitOid::parse(&head_sha).unwrap();

        // Point GitEnv at our temp bare origin and a fake executable gh helper.
        let fake_gh = dir.0.join("fake-gh");
        std::fs::write(&fake_gh, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let git_env = crate::control::publisher::push::GitEnv {
            gh_bin: Some(fake_gh),
            gh_config_dir: Some(crate::control::publisher::push::gh_config_dir(&state_dir)),
            extra_env: vec![("WH_GIT_BASE".into(), dir.0.join("origin").to_string_lossy().into_owned())],
        };

        // 1. ensure_control_repo mirrors into <state_dir>/mirrors/acme/headless.git (bare, isolated from publisher/).
        let bare = ensure_control_repo(&state_dir, "acme/headless", &git_env).await.unwrap();
        assert_eq!(bare, mirror_path(&state_dir, "acme/headless").unwrap());
        assert!(!state_dir.join("publisher/acme/headless.git").exists(), "headless mirror must stay isolated from publisher/");
        assert!(bare.join("HEAD").is_file());
        assert_eq!(resolve_repo_dir("acme/headless", Some(&dir.0.join("no-such-checkout")), &state_dir), Some(bare.clone()));

        let settings = Settings {
            clones: Some(BTreeMap::from([("acme/headless".into(), bare.clone())])),
            git: PathBuf::from("git"),
            env: crate::paths::test_git_env().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            network_timeout: DEFAULT_NETWORK_TIMEOUT,
        };

        // 2. bundles::cut_bundle (thin & full) directly from bare mirror.
        let (thin_bytes, thin_refs, eff_base) = cut_bundle(&bare, &settings.git, &settings.env, Some(&base_oid), &head_oid, false, "refs/wh/head").unwrap();
        assert!(!thin_bytes.is_empty());
        assert_eq!(eff_base, Some(base_oid.clone()));
        assert_eq!(thin_refs.values().next(), Some(&head_oid));

        // 3. checkpoints::make_branch_checkpoint + verify_with directly against bare mirror.
        let shared = Shared::new(crate::hub::test_core());
        let docket = shared.lock().open(&Who::Owner, "headless test", serde_json::json!({})).unwrap();
        let lineage = format!("build:{docket}");
        let attempt = AttemptRef { run: RunId(cs::new_id()), n: 1 };
        let worker = WorkerId(cs::new_id());
        let now = crate::time::now_ms();

        let (cp, cp_manifest_bytes, cp_bundle_bytes) =
            crate::control::checkpoints::make_branch_checkpoint(&settings, &lineage, 1, "acme/headless", &base_oid, &head_oid, "refs/wh/head", attempt, worker, &now).unwrap();
        let cp_digest = Digest::of(&cp_manifest_bytes);
        let cp_bundle_digest = cp.bundle.digest.clone();
        {
            let mut core = shared.lock();
            core.store.put_blob(cp_bundle_digest.hex(), &cp_bundle_bytes, &now).unwrap();
            core.store.put_blob(cp_digest.hex(), &cp_manifest_bytes, &now).unwrap();
            let ws_key = format!("git:acme/headless:writable:{lineage}");
            cs::enroll_embedded(core.store.conn(), worker, "mbp", "ed25519:test", &now).unwrap();
            core.store
                .conn()
                .execute(
                    "INSERT INTO exec_runs (run_id, docket, ordinal, role_kind, spec, spec_digest, policy, principal, origin, desired, status, revision, created_at, updated_at)
                     VALUES (?1, ?2, 1, 'builder', '{}', 'sha256:0', '{}', 'owner', 'api', 'run', 'running', 1, ?3, ?3)",
                    rusqlite::params![attempt.run.hex(), docket, now],
                )
                .unwrap();
            core.store
                .conn()
                .execute(
                    "INSERT INTO exec_attempts (run_id, n, worker_id, phase, revision, activation, kind, offer_id, workspace_key, created_at, updated_at)
                     VALUES (?1, 1, ?2, 'running', 1, 'required', 'remote', ?3, ?4, ?5, ?5)",
                    rusqlite::params![attempt.run.hex(), worker.hex(), cs::new_id().hex(), ws_key, now],
                )
                .unwrap();
            core.store
                .conn()
                .execute(
                    "INSERT INTO exec_lineages (lineage, repo, docket, generation, state, created_at, updated_at)
                     VALUES (?1, 'acme/headless', ?2, 1, 'live', ?3, ?3)",
                    rusqlite::params![lineage, docket, now],
                )
                .unwrap();
            core.store
                .conn()
                .execute(
                    "INSERT INTO exec_checkpoints (digest, lineage, generation, run_id, n, worker_id, tip, tree, state, at)
                     VALUES (?1, ?2, 1, ?3, 1, ?4, ?5, ?6, 'pending', ?7)",
                    rusqlite::params![cp_digest.as_str(), lineage, attempt.run.hex(), worker.hex(), head_oid.as_str(), cp.tree.as_str(), now],
                )
                .unwrap();
        }
        let outcome = crate::control::checkpoints::verify_with(&shared, &settings, &cp_digest).await.unwrap();
        assert!(matches!(outcome, crate::control::checkpoints::VerifyOutcome::Verified { .. }), "verify_with failed: {outcome:?}");
        let leftover_refs = git_sync(&bare, &["for-each-ref", "refs/wh/checkpoints/"]);
        assert!(leftover_refs.is_empty(), "checkpoint verification must clean refs/wh/checkpoints/*, found: {leftover_refs}");

        // 3b. Failing verify_with (tip mismatch) must ALSO clean refs/wh/checkpoints/*.
        let mut bad_cp = cp.clone();
        bad_cp.tip = base_oid.clone();
        let bad_bytes = serde_json::to_vec(&bad_cp).unwrap();
        let bad_digest = Digest::of(&bad_bytes);
        {
            let mut core = shared.lock();
            core.store.put_blob(bad_digest.hex(), &bad_bytes, &now).unwrap();
            core.store
                .conn()
                .execute(
                    "INSERT INTO exec_checkpoints (digest, lineage, generation, run_id, n, worker_id, tip, tree, state, at)
                     VALUES (?1, ?2, 1, ?3, 1, ?4, ?5, ?6, 'pending', ?7)",
                    rusqlite::params![bad_digest.as_str(), lineage, attempt.run.hex(), worker.hex(), base_oid.as_str(), cp.tree.as_str(), now],
                )
                .unwrap();
        }
        let bad_outcome = crate::control::checkpoints::verify_with(&shared, &settings, &bad_digest).await.unwrap();
        assert_eq!(bad_outcome, crate::control::checkpoints::VerifyOutcome::Refused(ReasonCode::CheckpointMismatch));
        let leftover_after_err = git_sync(&bare, &["for-each-ref", "refs/wh/checkpoints/"]);
        assert!(leftover_after_err.is_empty(), "failing checkpoint verification must still clean refs/wh/checkpoints/*, found: {leftover_after_err}");

        // 4. checks::repeat_with runs against an isolated `--no-hardlinks` scratch clone of the bare mirror!
        let specs = vec![crate::build::config::CheckSpec { name: "has-file".into(), run: "test -f check.txt".into(), required: true, timeout: 30 }];
        let results = crate::checks::repeat_with(&shared, &docket, &lineage, &head_oid, &bare, &specs, &[], &state_dir).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["ok"], serde_json::json!(true), "repeat check failed: {results:?}");
    }
}
