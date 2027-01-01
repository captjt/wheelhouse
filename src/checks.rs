//! Witnessed checks (milestone 4, Verify). A repo's own checks (`checks` in
//! its table in build.lua) run by the hub itself, at a commit, behind the
//! same wall as the agents. Each writes a `check` entry: the command, the
//! commit it ran at, the patch it covered (the diff from the base, kept by
//! hash), its exit, and its output (kept by hash). The hub watched it run,
//! so it's *witnessed*: unlike an agent saying "tests pass", which is *said*.
//!
//! Checks have teeth: a Build doesn't open its PR, or push a round, on a
//! required check that failed (or didn't run) at that exact commit, unless
//! you say so at the gate, which the record keeps.

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::build::config::CheckSpec;
use crate::execution::ids::{Digest as ExecDigest, GitOid};
use crate::execution::wire::CheckDef;
use crate::execution::workspace::{Checkpoint, ReturnBundle};
use crate::hub::{Shared, Who};
use crate::record::Entry;
use crate::review::rounds::git;
use tokio::io::AsyncReadExt;

/// The most of a check's output that's kept locally: its end, where failures are.
pub const OUTPUT_MAX: usize = 256 * 1024;

/// The most of a `RunChecks` output uploaded as a `check_output` blob:
/// cut to its last 4 MiB before PUT.
pub const REPORT_OUTPUT_MAX: usize = 4 * 1024 * 1024;

/// Digest pinning a check's definition: SHA-256 of `name\nrun\ntimeout_s`.
pub fn def_digest(name: &str, run: &str, timeout_s: u32) -> ExecDigest {
    ExecDigest::of(format!("{name}\n{run}\n{timeout_s}").as_bytes())
}

/// Build a wire `CheckDef` from Build's `CheckSpec`, pinning its digest.
pub fn check_def(spec: &CheckSpec) -> CheckDef {
    let timeout_s = u32::try_from(spec.timeout).unwrap_or(u32::MAX);
    CheckDef { name: spec.name.clone(), run: spec.run.clone(), timeout_s, required: spec.required, digest: def_digest(&spec.name, &spec.run, timeout_s) }
}

/// Dockets with a run going, and its name, so two never overlap.
static RUNNING: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());

/// Repos currently running a dry-run check test from Settings, so two never overlap.
static TESTING_REPO: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

struct TestingRepoGuard(String);
impl Drop for TestingRepoGuard {
    fn drop(&mut self) {
        TESTING_REPO.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.0);
    }
}

/// Errors from [`test_repo_checks`], mapped cleanly to HTTP status codes.
#[derive(Debug)]
pub enum RepoCheckError {
    NotFound(String),
    Conflict(String),
    Bad(String),
}

/// Dry-run one or all saved witnessed checks for `repo` in its local checkout,
/// behind the exact same wall (`run_walled`) as witnessed docket checks.
/// Writes nothing to any docket record.
pub async fn test_repo_checks(shared: &Shared, repo: &str, check_name: Option<&str>) -> std::result::Result<Value, RepoCheckError> {
    let repo = repo.trim();
    if repo.is_empty() {
        return Err(RepoCheckError::Bad("repo is required".into()));
    }
    let shared_cfg = shared.clone();
    let cfg = tokio::task::spawn_blocking(move || crate::build::config(&shared_cfg))
        .await
        .map_err(|e| RepoCheckError::Bad(format!("{e}")))?
        .map_err(|e| RepoCheckError::Bad(format!("{e:#}")))?;
    let repo_cfg = cfg.repos.get(repo).ok_or_else(|| RepoCheckError::NotFound(format!("unknown repo {repo}")))?;
    let want = check_name.map(str::trim).filter(|s| !s.is_empty());
    let specs: Vec<CheckSpec> = match want {
        Some(name) => {
            let found = repo_cfg.checks.iter().find(|s| s.name == name).cloned().ok_or_else(|| RepoCheckError::NotFound(format!("{repo} has no check named {name}")))?;
            vec![found]
        }
        None => {
            if repo_cfg.checks.is_empty() {
                return Err(RepoCheckError::Conflict(format!("{repo} has no checks configured yet")));
            }
            repo_cfg.checks.clone()
        }
    };
    let dir = repo_cfg.checkout.clone();
    if dir.as_os_str().is_empty() || !dir.is_dir() {
        return Err(RepoCheckError::Conflict(format!("{repo} has no local checkout at {} to test checks in", crate::paths::tilde(&dir.to_string_lossy()))));
    }
    let is_wt = git(&dir, &["rev-parse", "--is-inside-work-tree"]).await.ok().is_some_and(|s| s.trim() == "true");
    if !is_wt {
        return Err(RepoCheckError::Conflict(format!("{repo}'s path {} isn't a git working tree", crate::paths::tilde(&dir.to_string_lossy()))));
    }
    let _guard = {
        let mut set = TESTING_REPO.lock().unwrap_or_else(|e| e.into_inner());
        if !set.insert(repo.to_string()) {
            return Err(RepoCheckError::Conflict(format!("{repo}'s checks are already being tested")));
        }
        TestingRepoGuard(repo.to_string())
    };
    let head = git(&dir, &["rev-parse", "HEAD"]).await.ok().map(|s| s.trim().to_string()).unwrap_or_default();
    let dirty = !git(&dir, &["status", "--porcelain", "--untracked-files=no"]).await.unwrap_or_default().trim().is_empty();
    let mut results = Vec::with_capacity(specs.len());
    let mut all_ok = true;
    let mut required_ok = true;
    for spec in &specs {
        let (exit, out, took) = run_walled(&spec.run, spec.timeout, &dir, &cfg.path_dirs, OUTPUT_MAX).await;
        let ok = exit == Some(0);
        if !ok {
            all_ok = false;
            if spec.required {
                required_ok = false;
            }
        }
        results.push(json!({
            "name": spec.name,
            "command": spec.run,
            "required": spec.required,
            "ok": ok,
            "exit": exit,
            "ms": took.as_millis() as u64,
            "output": String::from_utf8_lossy(&out),
        }));
    }
    Ok(json!({
        "repo": repo,
        "dir": crate::paths::tilde(&dir.to_string_lossy()),
        "head": head,
        "dirty": dirty,
        "ok": all_ok,
        "required_ok": required_ok,
        "results": results,
    }))
}

/// Where a docket's checks run, and which.
#[derive(Clone, Debug)]
pub struct Target {
    pub repo: String,
    pub dir: PathBuf,
    /// The commit the change is measured from, for the patch.
    pub base: Option<String>,
    pub specs: Vec<CheckSpec>,
    /// Folders first on PATH (Build's `path`), as the agents have them.
    pub path: Vec<String>,
}

/// A docket's checks: its Build's worktree, or, for an agent's docket, its
/// folder when that's inside one of Build's repos.
pub fn target(shared: &Shared, docket: &str) -> Result<Target> {
    let cfg = crate::build::config(shared)?;
    let (task, state) = {
        let core = shared.lock();
        (crate::build::get(&core, docket)?, core.store.state(docket)?)
    };
    if let Some(t) = task.filter(|t| t.worktree.as_deref().is_some_and(|w| Path::new(w).join(".git").exists())) {
        let specs = cfg.repos.get(&t.repo).map(|r| r.checks.clone()).unwrap_or_default();
        return Ok(Target { repo: t.repo.clone(), dir: PathBuf::from(t.worktree.clone().unwrap_or_default()), base: t.base_head.clone(), specs, path: cfg.path_dirs.clone() });
    }
    let cwd = state.as_ref().and_then(|s| s.home_cwd()).map(crate::paths::expand).ok_or_else(|| anyhow!("{docket} has no worktree or folder to check"))?;
    for (repo, r) in &cfg.repos {
        if !r.checkout.as_os_str().is_empty() && cwd.starts_with(&r.checkout) {
            return Ok(Target { repo: repo.clone(), dir: cwd, base: None, specs: r.checks.clone(), path: cfg.path_dirs.clone() });
        }
    }
    bail!("{} isn't in one of Build's repos, so it has no checks", crate::paths::tilde(&cwd.to_string_lossy()))
}

/// The checks for a folder on this Mac: the Build repo whose checkout
/// holds it, by this hub's own settings. A remote run's worker runs them
/// in its run's folder (`wh check` from its pane).
pub fn target_for_dir(cfg: &crate::build::config::Config, cwd: &Path) -> Result<Target> {
    // The same folder by any name it has here (`/var` is `/private/var`).
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    for (repo, r) in &cfg.repos {
        if !r.checkout.as_os_str().is_empty() && (cwd.starts_with(&r.checkout) || real(cwd).starts_with(real(&r.checkout))) {
            return Ok(Target { repo: repo.clone(), dir: cwd.to_path_buf(), base: None, specs: r.checks.clone(), path: cfg.path_dirs.clone() });
        }
    }
    bail!("{} isn't in one of Build's repos, so it has no checks", crate::paths::tilde(&cwd.to_string_lossy()))
}

/// One check a worker ran for a remote run, before it's reported: what a
/// `check` entry's data says, and its output's end.
#[derive(Clone, Debug)]
pub struct Ran {
    pub name: String,
    pub command: String,
    pub required: bool,
    pub head: String,
    pub dirty: bool,
    pub exit: Option<i32>,
    pub ms: u64,
    pub timeout_s: u32,
    pub output: Vec<u8>,
}

/// Run `t`'s checks here, behind the same wall, and send each result as
/// it finishes: the worker reports it to the run's control plane, which
/// keeps it as reported, never witnessed.
pub async fn run_here(t: &Target, each: tokio::sync::mpsc::UnboundedSender<Ran>) -> Result<()> {
    if t.specs.is_empty() {
        bail!("{} has no checks yet: add them in Settings, under Repos, or in build.lua", t.repo);
    }
    let head = git(&t.dir, &["rev-parse", "HEAD"]).await.context("reading HEAD")?.trim().to_string();
    let dirty = !git(&t.dir, &["status", "--porcelain", "--untracked-files=no"]).await.unwrap_or_default().trim().is_empty();
    for spec in &t.specs {
        let (exit, output, took) = run_one(spec, &t.dir, &t.path).await;
        let _ = each.send(Ran {
            name: spec.name.clone(),
            command: spec.run.clone(),
            required: spec.required,
            head: head.clone(),
            dirty,
            exit,
            ms: took.as_millis() as u64,
            timeout_s: u32::try_from(spec.timeout).unwrap_or(u32::MAX),
            output,
        });
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// Keep bytes in the blob store; their `sha256:` name.
fn keep(shared: &Shared, bytes: &[u8]) -> Result<String> {
    let h = hex(bytes);
    shared.lock().store.put_blob(&h, bytes, &crate::time::now_ms())?;
    Ok(format!("sha256:{h}"))
}

/// The wall, as agents have it: no tokens, no SSH agent, a gh that refuses,
/// and every push sent nowhere. A check is the repo's own code, so it gets
/// only the hub's plain environment (`KEEP`), never what a hub started by
/// hand inherited from your terminal (cloud keys, registry tokens).
fn walled(cmd: &mut tokio::process::Command, dir: &Path, path: &[String]) {
    // Where things are and how to reach the network, not secrets: what a
    // toolchain needs and a login shell (`$SHELL -lc`) may not set again.
    const KEEP: &[&str] = &[
        "HOME", "USER", "LOGNAME", "SHELL", "LANG", "LC_ALL", "LC_CTYPE", "TERM", "TMPDIR", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME",
        "SSL_CERT_FILE", "SSL_CERT_DIR", "NODE_EXTRA_CA_CERTS", "REQUESTS_CA_BUNDLE", "HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY", "http_proxy", "https_proxy", "no_proxy",
        "DOCKER_HOST", "JAVA_HOME", "GOPATH", "GOROOT", "OPENSSL_DIR", "CARGO_HOME", "RUSTUP_HOME", "NVM_DIR", "PYENV_ROOT",
    ];
    let empty = crate::paths::state_dir().join("gh-empty");
    let _ = std::fs::create_dir_all(&empty);
    cmd.env_clear();
    for k in KEEP {
        if let Ok(v) = std::env::var(k) {
            cmd.env(k, v);
        }
    }
    let no = crate::review::agentcli::NO_TOKEN;
    cmd.env("GH_TOKEN", no).env("GITHUB_TOKEN", no);
    let never = "https://wheelhouse.invalid/no-push";
    let instead = format!("url.{never}.pushInsteadOf");
    let git = [
        ("remote.origin.pushurl", never.to_string()),
        ("credential.helper", String::new()),
        (instead.as_str(), "https://".to_string()),
        (instead.as_str(), "git@".to_string()),
        (instead.as_str(), "ssh://".to_string()),
    ];
    cmd.env("GIT_CONFIG_COUNT", git.len().to_string());
    for (i, (k, v)) in git.iter().enumerate() {
        cmd.env(format!("GIT_CONFIG_KEY_{i}"), k).env(format!("GIT_CONFIG_VALUE_{i}"), v);
    }
    cmd.env("GH_CONFIG_DIR", &empty)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_SSH_COMMAND", "false")
        // Your shell's PATH, Build's `path` first: what the builder had.
        .env("PATH", crate::review::agentcli::agent_path(path))
        .env("WH_CHECK", "1")
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
}

/// Bounded tail ring buffer: retains only the last `cap` bytes without ever
/// allocating more than `cap` bytes while a check streams output.
struct RingTail {
    buf: Vec<u8>,
    head: usize,
    cap: usize,
}

impl RingTail {
    fn new(cap: usize) -> Self {
        RingTail { buf: Vec::new(), head: 0, cap }
    }

    fn push(&mut self, data: &[u8]) {
        if self.cap == 0 || data.is_empty() {
            return;
        }
        if data.len() >= self.cap {
            let tail = &data[data.len() - self.cap..];
            self.buf.clear();
            self.buf.reserve_exact(self.cap.saturating_sub(self.buf.capacity()));
            self.buf.extend_from_slice(tail);
            self.head = 0;
            return;
        }
        if self.buf.len() < self.cap {
            let free = self.cap - self.buf.len();
            let take = data.len().min(free);
            self.buf.extend_from_slice(&data[..take]);
            if take == data.len() {
                return;
            }
            // Buffer is now full; overwrite from `head` with the remaining bytes.
            for &b in &data[take..] {
                self.buf[self.head] = b;
                self.head = (self.head + 1) % self.cap;
            }
        } else {
            for &b in data {
                self.buf[self.head] = b;
                self.head = (self.head + 1) % self.cap;
            }
        }
    }

    fn into_vec(self) -> Vec<u8> {
        if self.buf.len() < self.cap || self.head == 0 {
            return self.buf;
        }
        let mut out = Vec::with_capacity(self.buf.len());
        out.extend_from_slice(&self.buf[self.head..]);
        out.extend_from_slice(&self.buf[..self.head]);
        out
    }
}

/// Kills a spawned check's entire process group (`killpg`) on timeout or drop
/// so backgrounded children never outlive the check.
struct ProcessGroupGuard {
    pgid: Option<i32>,
}

impl ProcessGroupGuard {
    fn new(child: &tokio::process::Child) -> Self {
        let pgid = child.id().and_then(|p| i32::try_from(p).ok()).filter(|&p| p > 0);
        ProcessGroupGuard { pgid }
    }

    fn kill_now(&mut self) {
        if let Some(pgid) = self.pgid.take() {
            #[cfg(unix)]
            {
                unsafe extern "C" {
                    fn killpg(pgrp: i32, sig: i32) -> i32;
                }
                const SIGKILL: i32 = 9;
                // SAFETY: `pgid` was created with `process_group(0)` and has not been reaped.
                unsafe {
                    killpg(pgid, SIGKILL);
                }
            }
        }
    }

    fn disarm(&mut self) {
        self.pgid = None;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.kill_now();
    }
}

async fn drain_into_ring<R: tokio::io::AsyncRead + Unpin>(mut reader: R, ring: Arc<Mutex<RingTail>>) {
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => ring.lock().unwrap_or_else(|e| e.into_inner()).push(&chunk[..n]),
        }
    }
}

/// One check's result behind the wall: its exit (none when it timed out),
/// its output streamed into a bounded tail buffer (`output_max`), and how long
/// it took. Spawns in its own process group (`process_group(0)`) and kills the
/// entire group on timeout or drop.
pub(crate) async fn run_walled(command: &str, timeout_s: u64, dir: &Path, path: &[String], output_max: usize) -> (Option<i32>, Vec<u8>, Duration) {
    let shell = std::env::var("SHELL").ok().filter(|s| s.starts_with('/')).unwrap_or_else(|| "/bin/zsh".into());
    let mut cmd = tokio::process::Command::new(shell);
    cmd.arg("-lc").arg(command);
    walled(&mut cmd, dir, path);
    cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    cmd.process_group(0);
    let started = Instant::now();
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return (Some(127), format!("couldn't start the check: {e}").into_bytes(), started.elapsed()),
    };
    let mut pg = ProcessGroupGuard::new(&child);
    let ring = Arc::new(Mutex::new(RingTail::new(output_max)));
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_fut = {
        let ring = ring.clone();
        async move {
            if let Some(r) = stdout {
                drain_into_ring(r, ring).await;
            }
        }
    };
    let err_fut = {
        let ring = ring.clone();
        async move {
            if let Some(r) = stderr {
                drain_into_ring(r, ring).await;
            }
        }
    };

    let timed = tokio::time::timeout(Duration::from_secs(timeout_s), async {
        let (status, (), ()) = tokio::join!(child.wait(), out_fut, err_fut);
        status
    })
    .await;

    match timed {
        Ok(Ok(status)) => {
            pg.disarm();
            let tail = std::mem::replace(&mut *ring.lock().unwrap_or_else(|e| e.into_inner()), RingTail::new(0)).into_vec();
            (Some(status.code().unwrap_or(-1)), tail, started.elapsed())
        }
        Ok(Err(e)) => {
            pg.kill_now();
            (Some(-1), format!("the check didn't finish: {e}").into_bytes(), started.elapsed())
        }
        Err(_) => {
            pg.kill_now();
            let _ = child.wait().await;
            (None, format!("timed out after {}s", timeout_s).into_bytes(), started.elapsed())
        }
    }
}

/// One check's result: its exit (none when it timed out) and its output.
async fn run_one(spec: &CheckSpec, dir: &Path, path: &[String]) -> (Option<i32>, Vec<u8>, Duration) {
    run_walled(&spec.run, spec.timeout, dir, path, OUTPUT_MAX).await
}

/// A unique name for one check run on `docket`.
pub fn run_name(docket: &str) -> String {
    format!("{}-{}", docket.to_lowercase(), crate::time::now_ms().replace([':', '.', '-'], ""))
}

/// Run a docket's checks now, at its worktree's HEAD, and write what the
/// hub saw (`check` entries, witnessed). For an embedded lineage's worktree
/// on the hub's own disk, Build calls this directly with no repeat.
#[allow(dead_code)] // Build calls it for embedded lineages.
pub async fn run_witnessed(shared: &Shared, docket: &str, t: &Target, run: &str, why: &str) -> Result<Vec<Value>> {
    self::run(shared, docket, t, run, why).await
}

/// Run a docket's checks now, at its worktree's HEAD, and write what the
/// hub saw. `run` names this run, so its entries can be found together.
async fn run(shared: &Shared, docket: &str, t: &Target, run: &str, why: &str) -> Result<Vec<Value>> {
    if t.specs.is_empty() {
        bail!("{} has no checks yet: add them in Settings, under Repos, or in build.lua", t.repo);
    }
    run_inner(shared, docket, t, run, why, None).await
}

async fn run_inner(shared: &Shared, docket: &str, t: &Target, run: &str, why: &str, reported_passed: Option<&BTreeMap<String, String>>) -> Result<Vec<Value>> {
    let head = git(&t.dir, &["rev-parse", "HEAD"]).await.context("reading HEAD")?.trim().to_string();
    // Uncommitted changes to tracked files: then the check covers more than
    // the commit, and says so.
    let dirty = !git(&t.dir, &["status", "--porcelain", "--untracked-files=no"]).await.unwrap_or_default().trim().is_empty();
    let patch = match &t.base {
        Some(b) => match git(&t.dir, &["diff", "--no-ext-diff", "--no-textconv", &format!("{b}...{head}")]).await {
            Ok(d) if !d.is_empty() => Some(keep(shared, d.as_bytes())?),
            _ => None,
        },
        None => None,
    };
    let mut results = Vec::new();
    for spec in &t.specs {
        let (exit, output, took) = run_one(spec, &t.dir, &t.path).await;
        let ok = exit == Some(0);
        let out = keep(shared, &output)?;
        let mut blobs = vec![out.clone()];
        if let Some(p) = &patch {
            blobs.push(p.clone());
        }
        let short: String = head.chars().take(7).collect();
        let disagreed = if !ok { reported_passed.and_then(|m| m.get(&spec.name)).map(|label| format!(" (passed on {label}, failed here)")) } else { None };
        let body = format!(
            "{}: `{}` · {} at {short}{}{}",
            spec.name,
            spec.run,
            if ok { "passed".to_string() } else { exit.map(|c| format!("failed, exit {c}")).unwrap_or_else(|| "timed out".into()) },
            if dirty { " (with uncommitted changes)" } else { "" },
            disagreed.as_deref().unwrap_or("")
        );
        let data = json!({
            "name": spec.name, "command": spec.run, "required": spec.required,
            "repo": t.repo, "head": head, "base": t.base, "dirty": dirty, "patch": patch,
            "exit": exit, "ok": ok, "ms": took.as_millis() as u64, "output": out, "run": run, "why": why,
        });
        shared.lock().append_with(docket, "check", &Who::Hub, Some(body), data.clone(), blobs)?;
        results.push(data);
    }
    shared.lock().live_changed();
    Ok(results)
}

/// Start a run in the background; its entries say how it went. It's
/// marked running before this returns, so a step that looks right after
/// sees it going. When one is going already, that one's name comes back.
pub fn spawn(shared: &Shared, docket: &str, t: Target, why: &str) -> String {
    let run = run_name(docket);
    {
        let mut going = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = going.get(docket) {
            return r.clone();
        }
        going.insert(docket.to_string(), run.clone());
    }
    let (s, d, r, w) = (shared.clone(), docket.to_string(), run.clone(), why.to_string());
    tokio::spawn(async move {
        let out = self::run(&s, &d, &t, &r, &w).await;
        RUNNING.lock().unwrap_or_else(|e| e.into_inner()).remove(&d);
        if let Err(e) = out {
            say!("checks: {d}: {e:#}");
            let mut core = s.lock();
            let _ = core.append(&d, "observed", &Who::Hub, Some(format!("The checks didn't run: {e:#}")), json!({ "what": "check-error", "run": r }));
            core.build.check_now.notify_one();
        } else {
            s.lock().build.check_now.notify_one();
        }
    });
    run
}

/// Removes `docket` from `RUNNING` even if an async repeat returns early or is dropped.
struct RunningGuard(String);

impl Drop for RunningGuard {
    fn drop(&mut self) {
        RUNNING.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.0);
    }
}

/// Metadata collected briefly under the hub lock so blob reading and SHA-256
/// verification run off the lock via `Store::readers()`.
struct BundleCandidates {
    repo: String,
    build_base: Option<String>,
    cp_digests: Vec<String>,
    result_bundles: Vec<String>,
    readers: Arc<crate::store::Readers>,
}

/// Verified bundle bytes and metadata needed to repeat a lineage's checks at `head`.
struct VerifiedBundle {
    repo: String,
    base: Option<String>,
    bundle: ReturnBundle,
    bytes: Vec<u8>,
}

/// Collect candidate checkpoint/result metadata under the hub lock (no blob
/// bytes read and no hashing while holding the lock).
fn collect_bundle_candidates(core: &crate::hub::Core, docket: &str, lineage: &str, head: &GitOid) -> Result<BundleCandidates> {
    let c = core.store.conn();
    let row: Option<(String, String, Option<String>)> =
        c.query_row("SELECT repo, docket, checkpoint FROM exec_lineages WHERE lineage = ?1", [lineage], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
    let Some((repo, lin_docket, current_cp)) = row else {
        bail!("no lineage {lineage}");
    };
    if lin_docket != docket {
        bail!("lineage {lineage} belongs to {lin_docket}, not {docket}");
    }
    let build_base = crate::build::get(core, docket)?.and_then(|t| t.base_head);

    let cp_digests: Vec<String> = {
        let mut st = c.prepare(
            "SELECT digest FROM exec_checkpoints
             WHERE lineage = ?1 AND state = 'verified'
             ORDER BY (tip = ?2) DESC, (digest = ?3) DESC, rowid DESC",
        )?;
        st.query_map(params![lineage, head.as_str(), current_cp.as_deref().unwrap_or("")], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
    };

    let result_bundles: Vec<String> = {
        let mut st = c.prepare(
            "SELECT er.bundle FROM exec_results er
             JOIN exec_runs r ON r.run_id = er.run_id
             WHERE r.docket = ?1 AND er.disposition = 'admitted' AND er.bundle IS NOT NULL
             ORDER BY er.rowid DESC",
        )?;
        st.query_map([docket], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
    };

    Ok(BundleCandidates { repo, build_base, cp_digests, result_bundles, readers: core.store.readers() })
}

/// Read blob bytes off the hub lock via `Store::readers()` when backed by a
/// file, falling back to reading raw bytes under the lock only for in-memory
/// test stores (never hashing under the lock). A later change can swap in a
/// chunked blob reader here once >25 MiB chunked storage lands.
fn read_blob_off_lock(shared: &Shared, readers: &crate::store::Readers, hex: &str) -> Result<Option<Vec<u8>>> {
    if let Some(got) = readers.read(|c| Ok(c.query_row("SELECT bytes FROM blobs WHERE digest = ?1", [hex], |r| r.get::<_, Vec<u8>>(0)).optional()?))? {
        return Ok(got);
    }
    shared.lock().store.blob(hex)
}

/// Load and SHA-256-verify the lineage's bundle off the hub lock.
///
/// 1. Checks `exec_checkpoints` (`state = 'verified'`) first.
/// 2. Falls back to an admitted `exec_results.bundle`: integrity rests on the
///    commit id (`head`, checked against the bundle's objects and `rev-parse
///    HEAD` in the scratch clone), not on the bundle's source.
async fn load_verified_bundle_off_lock(shared: Shared, candidates: BundleCandidates, lineage: String, head: GitOid) -> Result<VerifiedBundle> {
    tokio::task::spawn_blocking(move || {
        for digest_str in &candidates.cp_digests {
            let Ok(cp_digest) = ExecDigest::parse(digest_str) else { continue };
            let Some(manifest_bytes) = read_blob_off_lock(&shared, &candidates.readers, cp_digest.hex())? else { continue };
            if ExecDigest::of(&manifest_bytes) != cp_digest {
                continue;
            }
            let Ok(cp) = serde_json::from_slice::<Checkpoint>(&manifest_bytes) else { continue };
            if cp.lineage != lineage {
                continue;
            }
            if cp.tip != head && !cp.bundle.refs.values().any(|oid| *oid == head) {
                continue;
            }
            let Some(bundle_bytes) = read_blob_off_lock(&shared, &candidates.readers, cp.bundle.digest.hex())? else { continue };
            if ExecDigest::of(&bundle_bytes) != cp.bundle.digest {
                continue;
            }
            let base = candidates.build_base.clone().or_else(|| Some(cp.base.as_str().to_string()));
            return Ok(VerifiedBundle { repo: candidates.repo, base, bundle: cp.bundle, bytes: bundle_bytes });
        }

        // Fallback: admitted result ReturnBundle. Integrity rests on the commit id
        // (`head`), verified by git object hash and `rev-parse HEAD`, not on the
        // bundle's source.
        for bundle_json in &candidates.result_bundles {
            let Ok(rb) = serde_json::from_str::<ReturnBundle>(bundle_json) else { continue };
            if !rb.refs.values().any(|oid| *oid == head) {
                continue;
            }
            let Some(bundle_bytes) = read_blob_off_lock(&shared, &candidates.readers, rb.digest.hex())? else { continue };
            if ExecDigest::of(&bundle_bytes) != rb.digest {
                continue;
            }
            let base = candidates.build_base.clone().or_else(|| Some(rb.base.as_str().to_string()));
            return Ok(VerifiedBundle { repo: candidates.repo, base, bundle: rb, bytes: bundle_bytes });
        }

        bail!("no verified bundle for {lineage} at {head}")
    })
    .await?
}

fn safe_path_component(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && !s.contains(['/', '\\', '\0'])
}

/// Unconditionally deletes the repeat's scratch clone directory on drop.
struct RepeatScratchGuard(PathBuf);

impl Drop for RepeatScratchGuard {
    fn drop(&mut self) {
        if std::fs::symlink_metadata(&self.0).is_ok() {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

/// Run git for `repeat` with `SAFE_GIT` flags, inert attributes/filters, and
/// no global/system config.
async fn repeat_git(dir: Option<&Path>, args: &[&str]) -> Result<String> {
    let mut cmd = tokio::process::Command::new("git");
    if let Some(d) = dir {
        cmd.arg("-C").arg(d);
    }
    cmd.args(crate::review::rounds::SAFE_GIT)
        .args([
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.attributesFile=/dev/null",
            "-c",
            "core.sshCommand=false",
            "-c",
            "advice.detachedHead=false",
        ])
        .args(args)
        .env("PATH", crate::review::github::command_path())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("LC_ALL", "C")
        .env_remove("CDPATH")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    for v in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY"] {
        cmd.env_remove(v);
    }
    let child = cmd.spawn().context("running git for repeat")?;
    let out =
        tokio::time::timeout(Duration::from_secs(300), child.wait_with_output()).await.map_err(|_| anyhow!("git {} timed out", args.first().copied().unwrap_or_default()))??;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("{}", if err.is_empty() { format!("git exited with {}", out.status) } else { crate::runtime::redact_secrets(&err) });
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Repeat a lineage's checks on the control plane: clone the
/// control plane's checkout into an isolated `git clone --shared` scratch repo
/// at `<WH_STATE>/checks/<docket>`, fetch the lineage's verified bundle into
/// that scratch repo, check out `head` by id, run `checks::run` behind
/// `checks::walled`, and remove the scratch repo. Writes witnessed `check`
/// entries that `passed_at` reads.
pub async fn repeat(shared: &Shared, docket: &str, lineage: &str, head: &str) -> Result<Vec<Value>> {
    repeat_with_optional_run(shared, docket, lineage, head, None).await
}

async fn repeat_with_optional_run(shared: &Shared, docket: &str, lineage: &str, head: &str, run_id: Option<String>) -> Result<Vec<Value>> {
    let head = GitOid::parse(head).map_err(|e| anyhow!("invalid head for repeat: {e}"))?;
    let cfg = crate::build::config(shared)?;
    let repo = {
        let core = shared.lock();
        core.store
            .conn()
            .query_row("SELECT repo FROM exec_lineages WHERE lineage = ?1", [lineage], |r| r.get::<_, String>(0))
            .optional()?
            .ok_or_else(|| anyhow!("no lineage {lineage}"))?
    };
    let r = cfg.repos.get(&repo).ok_or_else(|| anyhow!("{repo} isn't configured in build.lua"))?;
    let state_dir = crate::paths::state_dir();
    let clone = crate::control::bundles::resolve_or_ensure_repo_dir(&repo, Some(&r.checkout), &state_dir).await?;
    repeat_with_run(shared, docket, lineage, &head, &clone, &r.checks, &cfg.path_dirs, &state_dir, run_id).await
}

/// Testable core of [`repeat`], taking the control plane's clone, check specs,
/// PATH directories and state directory explicitly.
#[cfg_attr(not(test), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
pub async fn repeat_with(
    shared: &Shared,
    docket: &str,
    lineage: &str,
    head: &GitOid,
    clone: &Path,
    specs: &[CheckSpec],
    path_dirs: &[String],
    state_dir: &Path,
) -> Result<Vec<Value>> {
    repeat_with_run(shared, docket, lineage, head, clone, specs, path_dirs, state_dir, None).await
}

#[allow(clippy::too_many_arguments)]
async fn repeat_with_run(
    shared: &Shared,
    docket: &str,
    lineage: &str,
    head: &GitOid,
    clone: &Path,
    specs: &[CheckSpec],
    path_dirs: &[String],
    state_dir: &Path,
    caller_run: Option<String>,
) -> Result<Vec<Value>> {
    if !safe_path_component(docket) {
        bail!("invalid docket name for checks scratch repo: {docket:?}");
    }
    if specs.is_empty() {
        bail!("no checks configured to repeat for {docket}");
    }
    if !clone.is_dir() {
        bail!("the control plane's clone at {} doesn't exist", clone.display());
    }

    // Reserve RUNNING only if the caller (`spawn_repeat`) did not already register it.
    let (run, _running) = match caller_run {
        Some(r) => (r, None),
        None => {
            let r = run_name(docket);
            {
                let mut going = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
                if going.contains_key(docket) {
                    bail!("checks are already running for {docket}");
                }
                going.insert(docket.to_string(), r.clone());
            }
            (r, Some(RunningGuard(docket.to_string())))
        }
    };

    // Brief lock: metadata only; blob read and SHA-256 verification happen off the lock.
    let (candidates, why, reported_passed) = {
        let core = shared.lock();
        let candidates = collect_bundle_candidates(&core, docket, lineage, head)?;
        let entries: Vec<Entry> = core.store.entries(docket)?.iter().filter_map(|s| s.entry().ok()).collect();
        let reports = latest_reports(&entries, head.as_str());
        let mut passed = BTreeMap::new();
        let mut reporter: Option<String> = None;
        for (name, data) in &reports {
            let label = data["reported_by"]["label"].as_str().unwrap_or("worker").to_string();
            reporter = Some(label.clone());
            if data["ok"] == true {
                passed.insert(name.clone(), label);
            }
        }
        let why = match reporter {
            Some(label) => format!("repeat of {label}'s report"),
            None => "repeat".into(),
        };
        (candidates, why, passed)
    };
    let vb = load_verified_bundle_off_lock(shared.clone(), candidates, lineage.to_string(), head.clone()).await?;

    let src_ref = vb
        .bundle
        .refs
        .iter()
        .find_map(|(r, oid)| (oid == head).then(|| r.clone()))
        .or_else(|| vb.bundle.refs.keys().next().cloned())
        .ok_or_else(|| anyhow!("the verified bundle for {lineage} has no refs"))?;
    if src_ref.is_empty() || src_ref.starts_with('-') || src_ref.contains([':', '\0', '\n', '\r']) {
        bail!("invalid bundle ref {src_ref:?} for {lineage}");
    }

    let checks_root = state_dir.join("checks");
    std::fs::create_dir_all(&checks_root).with_context(|| format!("making {}", checks_root.display()))?;
    let scratch = checks_root.join(docket);
    if std::fs::symlink_metadata(&scratch).is_ok() {
        let _ = std::fs::remove_dir_all(&scratch);
    }
    let _scratch_guard = RepeatScratchGuard(scratch.clone());

    // Isolated `git clone --no-hardlinks --no-checkout` of the control plane's
    // clone/mirror, serialized under `bundles::clone_lock` so concurrent mirror
    // fetches or GC never race with cloning or corrupt an active scratch repo
    // (no `--shared` alternates pointing back at the mirror).
    let clone_scratch = |src: PathBuf, dst: PathBuf| async move {
        tokio::task::spawn_blocking(move || -> Result<()> {
            let lock = crate::control::bundles::clone_lock(&src);
            let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
            let src_s = src.to_string_lossy().into_owned();
            let dst_s = dst.to_string_lossy().into_owned();
            let mut cmd = std::process::Command::new("git");
            cmd.args(crate::review::rounds::SAFE_GIT)
                .args([
                    "-c",
                    "maintenance.auto=false",
                    "-c",
                    "gc.auto=0",
                    "-c",
                    "core.autocrlf=false",
                    "-c",
                    "core.attributesFile=/dev/null",
                    "-c",
                    "core.sshCommand=false",
                    "-c",
                    "advice.detachedHead=false",
                    "clone",
                    "--quiet",
                    "--no-hardlinks",
                    "--no-checkout",
                    "--",
                    &src_s,
                    &dst_s,
                ])
                .env("PATH", crate::review::github::command_path())
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_ATTR_NOSYSTEM", "1")
                .env("LC_ALL", "C")
                .env_remove("CDPATH")
                .stdin(std::process::Stdio::null());
            for v in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY"] {
                cmd.env_remove(v);
            }
            let out = cmd.output().context("running git clone for repeat")?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                bail!("{}", if err.is_empty() { format!("git exited with {}", out.status) } else { crate::runtime::redact_secrets(&err) });
            }
            Ok(())
        })
        .await
        .context("repeat clone task failed")?
    };

    clone_scratch(clone.to_path_buf(), scratch.clone()).await.context("cloning scratch repo for repeat")?;

    let bundle_file = checks_root.join(format!(".bundle-{docket}-{}.bundle", crate::control::store::new_id().hex()));
    std::fs::write(&bundle_file, &vb.bytes).with_context(|| format!("writing {}", bundle_file.display()))?;
    let bundle_s = bundle_file.to_string_lossy().into_owned();
    let refname = format!("refs/wh/checks/{docket}");
    let refspec = format!("+{src_ref}:{refname}");
    let mut fetch_res = repeat_git(Some(&scratch), &["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", "--", &bundle_s, &refspec]).await;
    // If cloning from a headless bare mirror lacked a prerequisite commit, lazily
    // fetch the mirror from origin under `clone_lock`, re-clone scratch, and retry once.
    if fetch_res.is_err() && crate::control::bundles::is_mirror_dir(state_dir, &vb.repo, clone) {
        let sd = state_dir.to_path_buf();
        let repo_s = vb.repo.clone();
        let settings = crate::control::bundles::current_settings();
        let refreshed = tokio::task::spawn_blocking(move || {
            let env = crate::control::bundles::default_mirror_git_env(&sd, &settings.env);
            crate::control::bundles::ensure_mirror_sync(&sd, &repo_s, &env, true, &settings.git, settings.network_timeout)
        })
        .await
        .ok()
        .and_then(Result::ok);
        if refreshed.is_some() {
            let _ = std::fs::remove_dir_all(&scratch);
            if clone_scratch(clone.to_path_buf(), scratch.clone()).await.is_ok() {
                fetch_res = repeat_git(Some(&scratch), &["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", "--", &bundle_s, &refspec]).await;
            }
        }
    }
    let _ = std::fs::remove_file(&bundle_file);
    fetch_res.with_context(|| format!("fetching verified bundle for {lineage}"))?;

    let commit_spec = format!("{}^{{commit}}", head.as_str());
    repeat_git(Some(&scratch), &["cat-file", "-e", &commit_spec]).await.with_context(|| format!("commit {head} not in verified bundle for {lineage}"))?;
    repeat_git(Some(&scratch), &["checkout", "--quiet", "--detach", head.as_str()]).await.context("checking out head in repeat scratch repo")?;

    let got_head = repeat_git(Some(&scratch), &["rev-parse", "HEAD"]).await.map(|s| s.trim().to_string())?;
    if got_head != head.as_str() {
        bail!("repeat scratch repo checked out {got_head}, expected {head}");
    }

    let target = Target { repo: vb.repo, dir: scratch.clone(), base: vb.base, specs: specs.to_vec(), path: path_dirs.to_vec() };
    let out = run_inner(shared, docket, &target, &run, &why, Some(&reported_passed)).await;

    drop(_scratch_guard);
    shared.lock().build.check_now.notify_one();
    out
}

/// Start [`repeat`] in the background; matches [`spawn`]'s contract:
/// marks `RUNNING` before returning, returns the existing run name if already
/// running, and passes that exact run name into `repeat` and `check-error`.
#[allow(dead_code)] // Build's loop calls it to trigger background repeats.
pub fn spawn_repeat(shared: &Shared, docket: &str, lineage: &str, head: &str) -> String {
    let run = run_name(docket);
    {
        let mut going = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = going.get(docket) {
            return r.clone();
        }
        going.insert(docket.to_string(), run.clone());
    }
    let (s, d, l, h, r) = (shared.clone(), docket.to_string(), lineage.to_string(), head.to_string(), run.clone());
    tokio::spawn(async move {
        let _guard = RunningGuard(d.clone());
        if let Err(e) = repeat_with_optional_run(&s, &d, &l, &h, Some(r.clone())).await {
            say!("checks: repeat {d} ({l}): {e:#}");
            let mut core = s.lock();
            let _ = core.append(&d, "observed", &Who::Hub, Some(format!("The repeated checks didn't run: {e:#}")), json!({ "what": "check-error", "run": r }));
            core.build.check_now.notify_one();
        }
    });
    run
}

pub fn running(docket: &str) -> bool {
    RUNNING.lock().unwrap_or_else(|e| e.into_inner()).contains_key(docket)
}

/// Each check's latest witnessed result on a docket, by name. One a remote
/// run's worker reported (`reported_by`) isn't witnessed, and never counts
/// here: a gate waits for a trusted runner (M4).
pub fn latest(entries: &[Entry]) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    for e in entries.iter().filter(|e| e.kind == "check" && e.data.get("reported_by").is_none_or(Value::is_null)) {
        if let Some(n) = e.data["name"].as_str() {
            out.insert(n.to_string(), e.data.clone());
        }
    }
    out
}

/// Each check's latest worker-reported `check-report` entry at `head`, by name.
/// Reports are `said`, never witnessed, and never open a gate (`passed_at`).
pub fn latest_reports(entries: &[Entry], head: &str) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    for e in entries.iter().filter(|e| e.kind == "observed" && e.data["what"] == "check-report" && e.data["head"] == head) {
        if let Some(n) = e.data["name"].as_str() {
            out.insert(n.to_string(), e.data.clone());
        }
    }
    out
}

/// Whether the required checks passed at exactly `head`; if not, why, in
/// words. `Ok` when there are no required checks.
pub fn passed_at(specs: &[CheckSpec], entries: &[Entry], head: &str) -> std::result::Result<(), String> {
    let last = latest(entries);
    let mut why = Vec::new();
    for s in specs.iter().filter(|s| s.required) {
        match last.get(&s.name) {
            Some(c) if c["head"] == head && c["ok"] == true && c["dirty"] != true => {}
            Some(c) if c["head"] == head => why.push(format!("`{}` failed", s.name)),
            _ => why.push(format!("`{}` hasn't run at {}", s.name, head.chars().take(7).collect::<String>())),
        }
    }
    if why.is_empty() { Ok(()) } else { Err(why.join(", ")) }
}

/// The witnessed entries of one run: never a reported one.
pub fn of_run<'a>(entries: &'a [Entry], run: &str) -> Vec<&'a Entry> {
    entries.iter().filter(|e| e.kind == "check" && e.data["run"] == run && e.data.get("reported_by").is_none_or(Value::is_null)).collect()
}

/// The last lines of a check's output, for a prompt or a gate.
pub fn tail(shared: &Shared, output: &Value, lines: usize) -> String {
    let Some(hex) = output.as_str().and_then(|d| d.strip_prefix("sha256:")) else { return String::new() };
    let bytes = shared.lock().store.blob(hex).ok().flatten().unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::entry::Actor;

    fn check(name: &str, head: &str, ok: bool) -> Entry {
        Entry {
            v: 1,
            docket: "D-1".into(),
            kind: "check".into(),
            at: "t".into(),
            actor: Actor { typ: "hub".into(), id: "hub@local".into(), extra: Default::default() },
            body: None,
            data: json!({ "name": name, "head": head, "ok": ok, "dirty": false }),
            blobs: vec![],
            replaces: None,
        }
    }

    fn spec(name: &str, required: bool) -> CheckSpec {
        CheckSpec { name: name.into(), run: "true".into(), required, timeout: 60 }
    }

    #[test]
    fn required_checks_must_pass_at_that_exact_commit() {
        let specs = [spec("test", true), spec("lint", false)];
        let entries = vec![check("test", "aaa", false), check("test", "bbb", true), check("lint", "bbb", false)];
        assert_eq!(passed_at(&specs, &entries, "bbb"), Ok(()), "a failing optional check doesn't block");
        assert_eq!(passed_at(&specs, &entries[..1], "aaa"), Err("`test` failed".into()));
        assert_eq!(passed_at(&specs, &entries, "ccc"), Err("`test` hasn't run at ccc".into()));
        assert_eq!(passed_at(&[spec("lint", false)], &[], "x"), Ok(()), "nothing required, nothing to pass");
    }

    #[tokio::test]
    async fn a_check_runs_behind_the_wall() {
        let dir = std::env::temp_dir().join(format!("wh-check-{}", std::process::id()));
        let _gone = crate::hub::TestDir(dir.clone());
        std::fs::create_dir_all(&dir).unwrap();
        let s = CheckSpec { name: "env".into(), run: "echo token=${GH_TOKEN:-none} ssh=${SSH_AUTH_SOCK:-none} check=$WH_CHECK; exit 3".into(), required: true, timeout: 30 };
        // SAFETY: this test alone reads these, in its own child.
        unsafe { std::env::set_var("GH_TOKEN", "secret") };
        unsafe { std::env::set_var("WH_TEST_CLOUD_KEY", "secret") };
        let s = CheckSpec { run: "echo token=${GH_TOKEN:-none} ssh=${SSH_AUTH_SOCK:-none} cloud=${WH_TEST_CLOUD_KEY:-none} check=$WH_CHECK; exit 3".into(), ..s };
        let (exit, out, _) = run_one(&s, &dir, &[]).await;
        assert_eq!(exit, Some(3));
        // A token that works nowhere (so gh never reads yours from the
        // Keychain), and nothing else of the hub's environment.
        assert!(String::from_utf8_lossy(&out).contains("token=wheelhouse-wall-no-token ssh=none cloud=none check=1"), "{}", String::from_utf8_lossy(&out));
        let quick = CheckSpec { name: "slow".into(), run: "sleep 5".into(), required: true, timeout: 1 };
        let (exit, out, _) = run_one(&quick, &dir, &[]).await;
        assert_eq!(exit, None);
        assert!(String::from_utf8_lossy(&out).contains("timed out"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_def_digests_match_m4_checks_fixture() {
        let raw = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/execution/v1/m4/checks.json")).unwrap();
        let f: Value = serde_json::from_str(&raw).unwrap();
        let checks = f["command"]["body"]["body"]["checks"].as_array().unwrap();
        assert_eq!(checks.len(), 2);
        for c in checks {
            let name = c["name"].as_str().unwrap();
            let run = c["run"].as_str().unwrap();
            let timeout_s = c["timeout_s"].as_u64().unwrap() as u32;
            let required = c["required"].as_bool().unwrap();
            let want = c["digest"].as_str().unwrap();
            let def = check_def(&CheckSpec { name: name.into(), run: run.into(), required, timeout: u64::from(timeout_s) });
            assert_eq!(def.digest.as_str(), want, "digest mismatch for {name}");
            assert_eq!(def_digest(name, run, timeout_s).as_str(), want);
        }
    }

    #[tokio::test]
    async fn run_walled_caps_output_to_tail_limit() {
        let dir = std::env::temp_dir().join(format!("wh-check-cap-{}", crate::control::store::new_id().hex()));
        let _gone = crate::hub::TestDir(dir.clone());
        std::fs::create_dir_all(&dir).unwrap();
        let (exit, out, _) = run_walled("printf 'HEAD_MARKER'; printf '%04096d' 0; printf 'TAIL_MARKER'", 30, &dir, &[], 64).await;
        assert_eq!(exit, Some(0));
        assert_eq!(out.len(), 64);
        assert!(String::from_utf8_lossy(&out).ends_with("TAIL_MARKER"));
        assert!(!String::from_utf8_lossy(&out).contains("HEAD_MARKER"));
    }

    /// A timeout kills the entire process group, leaving no backgrounded
    /// children (`sleep 4711 & sleep 4712`) alive.
    #[tokio::test]
    async fn r1_s2_timeout_kills_entire_process_group() {
        struct CleanSleeps;
        impl Drop for CleanSleeps {
            fn drop(&mut self) {
                let _ = std::process::Command::new("pkill").args(["-9", "-f", "sleep 471[12]"]).output();
            }
        }
        let _clean = CleanSleeps;
        let dir = std::env::temp_dir().join(format!("wh-check-pg-{}", crate::control::store::new_id().hex()));
        let _gone = crate::hub::TestDir(dir.clone());
        std::fs::create_dir_all(&dir).unwrap();
        let (exit, out, _) = run_walled("sleep 4711 & sleep 4712", 1, &dir, &[], OUTPUT_MAX).await;
        assert_eq!(exit, None);
        assert!(String::from_utf8_lossy(&out).contains("timed out"), "{}", String::from_utf8_lossy(&out));
        tokio::time::sleep(Duration::from_millis(100)).await;
        let pg = std::process::Command::new("pgrep").args(["-f", "sleep 471[12]"]).output().unwrap();
        assert!(!pg.status.success(), "leftover child processes after timeout: {}", String::from_utf8_lossy(&pg.stdout));
    }

    /// `yes` for 2 s streams into a bounded ring buffer rather than
    /// buffering unbounded output in memory while running.
    #[tokio::test]
    async fn r1_s3_yes_for_2s_stays_bounded_in_memory() {
        fn rss_kib() -> Option<u64> {
            let pid = std::process::id().to_string();
            let out = std::process::Command::new("ps").args(["-o", "rss=", "-p", &pid]).output().ok()?;
            String::from_utf8_lossy(&out.stdout).trim().parse().ok()
        }
        let dir = std::env::temp_dir().join(format!("wh-check-yes-{}", crate::control::store::new_id().hex()));
        let _gone = crate::hub::TestDir(dir.clone());
        std::fs::create_dir_all(&dir).unwrap();
        let before = rss_kib();
        let peak = Arc::new(std::sync::atomic::AtomicU64::new(before.unwrap_or(0)));
        let peak_bg = peak.clone();
        let sampler = tokio::spawn(async move {
            loop {
                if let Some(r) = rss_kib() {
                    peak_bg.fetch_max(r, std::sync::atomic::Ordering::Relaxed);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        let (exit, out, _) = run_walled("yes", 2, &dir, &[], 4096).await;
        sampler.abort();
        assert_eq!(exit, None);
        assert!(String::from_utf8_lossy(&out).contains("timed out"));
        if let Some(b) = before {
            let grew_kib = peak.load(std::sync::atomic::Ordering::Relaxed).saturating_sub(b);
            // Allow headroom for sibling tests allocating in the same test binary while
            // staying far below the multi-GiB spike from unbounded buffering of `yes`.
            assert!(grew_kib < 128 * 1024, "peak RSS grew by {grew_kib} KiB during 2s of `yes` (expected bounded streaming buffer)");
        }
        // Also verify RingTail stays bounded under repeated large writes.
        let mut ring = RingTail::new(64);
        for _ in 0..1024 {
            ring.push(&[b'x'; 4096]);
        }
        assert!(ring.buf.len() <= 64);
        assert!(ring.buf.capacity() <= 64);
        assert_eq!(ring.into_vec().len(), 64);
    }
}
