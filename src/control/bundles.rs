//! Code bundles for M4 workspaces (docs/fleet-v2.md §26.4, §27.1 A3b).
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
            None => crate::worker::workspace::configured_clones().remove(repo),
        }
    }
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

/// Per-clone lock so concurrent bundle cuts or checkpoint fetches on the same
/// control-plane clone never collide on temporary refs or git locks.
pub(crate) fn clone_lock(clone: &Path) -> Arc<Mutex<()>> {
    static LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = LazyLock::new(Default::default);
    let key = std::fs::canonicalize(clone).unwrap_or_else(|_| clone.to_path_buf());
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
/// reaping the child process if it stalls (r2-SF2).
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

/// Meta cache key for a bundle `(repo, base, head, full)` (§26.4).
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
/// `refs/heads/*` are never moved (§26.4, r1-Nit).
pub fn cut_bundle(clone: &Path, git: &Path, env: &[(String, String)], base: Option<&GitOid>, head: &GitOid, full: bool, _ref_name: &str) -> Result<CutBundle> {
    let lock = clone_lock(clone);
    let _held = lock.lock().unwrap_or_else(|e| e.into_inner());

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
/// (`control::sim`, M5-A/M5-P) so `prepare_choice` hands out a real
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
/// lock, store it in `blobs` under bare hex, and return `CodeSource::Bundle` (§26.4).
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
        let clone = settings.resolve_clone(&repo_s).ok_or_else(|| anyhow!("control plane has no clone configured for {repo_s}"))?;
        cut_bundle(&clone, &settings.git, &settings.env, base_c.as_ref(), &head_c, full, &ref_s)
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

/// A3b (§27.1): bundle creation failed before `Prepare` was sent.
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
