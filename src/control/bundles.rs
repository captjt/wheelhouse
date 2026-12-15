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
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, LazyLock, Mutex};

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

/// Clone resolution and git binary for bundle creation. `Default` uses the
/// host's configured Build/Review clones and `git` on PATH; tests override it.
#[derive(Clone, Debug)]
pub struct Settings {
    pub clones: Option<BTreeMap<String, PathBuf>>,
    pub git: PathBuf,
    pub env: Vec<(String, String)>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { clones: None, git: PathBuf::from("git"), env: Vec::new() }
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
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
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

/// Cut a git bundle (full or thin) from `clone` into bytes, leaving no
/// temporary refs behind in `clone` (§26.4).
pub fn cut_bundle(clone: &Path, git: &Path, env: &[(String, String)], base: Option<&GitOid>, head: &GitOid, full: bool, ref_name: &str) -> Result<CutBundle> {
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

    // Remember any pre-existing ref so we leave the clone's refs untouched.
    let prior_ref = run_git(git, env, clone, &["rev-parse", "--verify", "--quiet", ref_name]).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    run_git(git, env, clone, &["update-ref", ref_name, head.as_str()])?;

    struct RestoreRef<'a> {
        git: &'a Path,
        env: &'a [(String, String)],
        clone: &'a Path,
        ref_name: &'a str,
        prior: Option<String>,
    }
    impl Drop for RestoreRef<'_> {
        fn drop(&mut self) {
            match &self.prior {
                Some(old) => {
                    let _ = run_git(self.git, self.env, self.clone, &["update-ref", self.ref_name, old]);
                }
                None => {
                    let _ = run_git(self.git, self.env, self.clone, &["update-ref", "-d", self.ref_name]);
                }
            }
        }
    }
    let _guard = RestoreRef { git, env, clone, ref_name, prior: prior_ref };

    let tmp_dir = std::env::temp_dir().join(format!("wh-bundle-{}", cs::new_id().hex()));
    std::fs::create_dir_all(&tmp_dir)?;
    let bundle_path = tmp_dir.join("code.bundle");
    let bundle_str = bundle_path.to_string_lossy().into_owned();

    let res = match &eff_base {
        Some(b) => run_git(git, env, clone, &["bundle", "create", &bundle_str, &format!("^{b}"), ref_name]),
        None => run_git(git, env, clone, &["bundle", "create", &bundle_str, ref_name]),
    };
    let bytes = match res {
        Ok(_) => std::fs::read(&bundle_path).context("reading created bundle")?,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&tmp_dir);
            return Err(e);
        }
    };
    let _ = std::fs::remove_dir_all(&tmp_dir);

    let mut refs = BTreeMap::new();
    refs.insert(ref_name.to_string(), head.clone());
    Ok((bytes, refs, eff_base))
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
