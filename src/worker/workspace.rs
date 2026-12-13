//! Isolated Git workspaces from the clones this Mac already has
//! (docs/fleet-v2.md §18.11, M3-I; WH-FLEET §8).
//!
//! - **Prepare.** `Prepare { source: LocalClone { repo } }` resolves `repo`
//!   to the checkout Build or Review configures for it here, never to a path
//!   another machine sent. In that clone, with the owner's own access: fetch
//!   `head` if it isn't there, then `git worktree add --detach
//!   <WH_STATE>/worker/ws/<run>.<n> <head>`, its submodules, a check that it's
//!   clean, and `rev-parse HEAD` against `head`. Each mismatch is its own
//!   refusal, and nothing falls back to another source.
//! - **One clone, one git at a time.** The clone is the owner's live Build
//!   and Review checkout, so this worker's fetches and worktree changes on it
//!   are serialized by a per-clone lock. A git lock error (another git ran
//!   there) is `workspace_locked`, retried, never permanent (M3r1-S15).
//! - **Release on every end.** A worktree under `ws/` stays only while a
//!   live reservation names it (held, preparing or launched), a prepare is
//!   making it, or an end kept it (`Settle`'s `retained` or `kept`, kept in
//!   `wj_meta`). Every other one goes: [`run`] removes them as attempts end,
//!   whatever ended them (a receipt, `Settle`, `Void`, `ReleaseOffer`, a
//!   decline, a new boot, a failed preparation), so no end path has to
//!   remember to.
//! - **The sweeper** ([`sweep`], hourly) also removes `retained` worktrees
//!   after 7 days and runs `git worktree prune` in each configured clone.

use anyhow::Result;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use super::Worker;
use crate::clock::Clock;
use crate::execution::codes::ReasonCode;
use crate::execution::ids::{AttemptRef, ControlId, GitOid, OfferId, RunId};
use crate::execution::journal::ReservationState;
use crate::execution::spec::IsolationMode;
use crate::execution::wire::{EventBody, Lane, Stream, WorkspaceDisposition};
use crate::execution::workspace::CodeSource;

/// The folder in the worker's state (`<WH_STATE>/worker`) that holds its
/// isolated worktrees, one per attempt: `ws/<run>.<n>`.
pub const WS: &str = "ws";

/// How often [`run`] sweeps (§18.11).
pub const SWEEP_EVERY: Duration = Duration::from_secs(3600);

/// How long a `retained` worktree is kept for inspection (§18.11).
pub const RETAIN_MS: i64 = 7 * 24 * 3600 * 1000;

/// How long [`run`] waits for an end before it looks anyway.
const LOOK_EVERY: Duration = Duration::from_secs(30);

/// The least time between two looks: an agent's hooks can journal many
/// events a second.
const LOOK_GAP: Duration = Duration::from_secs(1);

/// A fetch's limit (with the owner's own network and credentials).
const FETCH_TIMEOUT: Duration = Duration::from_secs(600);

/// Any other git's limit: a checkout of a large tree, its submodules.
const GIT_TIMEOUT: Duration = Duration::from_secs(300);

/// `wj_meta` keys of the ends that kept a worktree: `ws.<run>.<n>.keep`.
const KEEP_PREFIX: &str = "ws.";
const KEEP_SUFFIX: &str = ".keep";

/// How this worker prepares Git workspaces. `Default` is the hub's: the
/// clones Build and Review configure, whenever `worker::Settings.repos` is
/// set, and `git` on the owner's PATH.
#[derive(Clone, Debug)]
pub struct Settings {
    /// The clones by `owner/name`, in place of Build's and Review's config:
    /// tests and stand-ins.
    pub clones: Option<BTreeMap<String, PathBuf>>,
    /// The git it runs.
    pub git: PathBuf,
    /// More environment for every git it runs: tests keep the owner's own
    /// git config out with it.
    pub env: Vec<(String, String)>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { clones: None, git: PathBuf::from("git"), env: Vec::new() }
    }
}

/// The checkouts Build and Review configure here by `owner/name`
/// (`[repos.<owner/name>] checkout`), each a folder that exists: what
/// `worker::link::configured_repos` lists, with where each one is. Reads
/// both configs (two `lua` processes): never on an async thread.
pub fn configured_clones() -> BTreeMap<String, PathBuf> {
    let repos: Vec<(String, PathBuf)> = match crate::build::config::load() {
        Ok(c) => c.repos.into_iter().map(|(slug, r)| (slug, r.checkout)).collect(),
        Err(_) => crate::review::config::load().map(|c| c.repos.into_iter().map(|(slug, r)| (slug, r.checkout)).collect()).unwrap_or_default(),
    };
    repos.into_iter().filter(|(slug, checkout)| valid_repo(slug) && checkout.is_dir()).collect()
}

/// `owner/name`, each part a GitHub-style name: nothing a path could
/// escape with.
fn valid_repo(repo: &str) -> bool {
    let part = |s: &str| !s.is_empty() && s != "." && s != ".." && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    repo.split_once('/').is_some_and(|(o, n)| part(o) && part(n))
}

/// Whether a remote's URL names `repo`: its last two path parts, `.git`
/// dropped, case aside (`git@github.com:acme/api.git`,
/// `https://github.com/acme/api`, `/srv/git/acme/api.git`).
pub fn url_names_repo(url: &str, repo: &str) -> bool {
    let url = url.trim().trim_end_matches('/');
    let url = url.strip_suffix(".git").unwrap_or(url);
    let parts: Vec<&str> = url.split(['/', ':']).filter(|p| !p.is_empty()).collect();
    match parts.as_slice() {
        [.., owner, name] => format!("{owner}/{name}").eq_ignore_ascii_case(repo),
        _ => false,
    }
}

/// Why a Prepare was refused: `PrepareFailed`'s fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub reason: ReasonCode,
    pub permanent: bool,
    pub detail: String,
}

impl Refusal {
    fn new(reason: ReasonCode, permanent: bool, detail: impl Into<String>) -> Self {
        Refusal { reason, permanent, detail: detail.into() }
    }
}

/// What a Git Prepare asks, checked from the command alone, before any git
/// runs (A6r's refusals: `unsupported_mode`, `no_source`). The clone itself
/// is resolved by the prepare's task, off the journal's lock.
pub fn check(source: Option<&CodeSource>, repo: &str, mode: IsolationMode) -> std::result::Result<(), Refusal> {
    if mode != IsolationMode::Isolated {
        return Err(Refusal::new(ReasonCode::UnsupportedMode, true, format!("this worker prepares isolated Git workspaces only, not {}", word(&mode))));
    }
    match source {
        Some(CodeSource::LocalClone { repo: from }) if from == repo => {}
        Some(CodeSource::LocalClone { repo: from }) => {
            return Err(Refusal::new(ReasonCode::NoSource, true, format!("the Prepare's clone is {from}, the workspace's repo is {repo}")));
        }
        Some(CodeSource::Bundle { .. }) => return Err(Refusal::new(ReasonCode::UnsupportedMode, true, "this worker takes no bundles (M4)")),
        None => return Err(Refusal::new(ReasonCode::NoSource, true, format!("the Prepare names no source for {repo}"))),
    }
    if !valid_repo(repo) {
        return Err(Refusal::new(ReasonCode::NoSource, true, format!("{repo:?} isn't an owner/name")));
    }
    Ok(())
}

fn word<T: Serialize>(v: &T) -> String {
    serde_json::to_value(v).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}

// ---- running git ----------------------------------------------------------------

#[derive(Debug)]
enum GitError {
    /// The program couldn't be run at all.
    Missing(String),
    Failed(String),
    TimedOut,
}

impl GitError {
    /// Another git holds a lock in the clone (`index.lock`, `shallow.lock`,
    /// a ref's lock): the owner's own Build or Review, or their shell.
    fn locked(&self) -> bool {
        match self {
            GitError::Failed(e) => e.contains(".lock") && (e.contains("File exists") || e.contains("Unable to create") || e.contains("nother git process")),
            _ => false,
        }
    }

    fn text(&self) -> String {
        match self {
            GitError::Missing(e) => e.clone(),
            // A remote's URL can carry a token.
            GitError::Failed(e) => crate::runtime::redact_secrets(e.lines().filter(|l| !l.trim().is_empty()).take(3).collect::<Vec<_>>().join("; ").trim()),
            GitError::TimedOut => "git didn't finish in time".into(),
        }
    }
}

/// The git this worker runs: its program, PATH and environment.
#[derive(Clone)]
struct Git {
    program: PathBuf,
    path: String,
    env: Vec<(String, String)>,
}

impl Git {
    /// `git -C dir <args>`'s stdout. Never prompts (no terminal), and takes
    /// no optional locks, so a read never blocks the owner's own git.
    async fn run(&self, dir: &Path, args: &[&str], timeout: Duration) -> std::result::Result<String, GitError> {
        let mut c = tokio::process::Command::new(&self.program);
        c.arg("-C").arg(dir).args(args);
        c.env("PATH", &self.path).env("GIT_TERMINAL_PROMPT", "0").env("GIT_OPTIONAL_LOCKS", "0").env("LC_ALL", "C");
        for v in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY"] {
            c.env_remove(v);
        }
        for (k, v) in &self.env {
            c.env(k, v);
        }
        c.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true);
        let child = c.spawn().map_err(|e| GitError::Missing(format!("{} can't run here: {e}", self.program.display())))?;
        match tokio::time::timeout(timeout, child.wait_with_output()).await {
            Err(_) => Err(GitError::TimedOut),
            Ok(Err(e)) => Err(GitError::Failed(e.to_string())),
            Ok(Ok(o)) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout).into_owned()),
            Ok(Ok(o)) => {
                let err = String::from_utf8_lossy(&o.stderr).into_owned();
                Err(GitError::Failed(if err.trim().is_empty() { format!("git {} exited with {}", args.first().unwrap_or(&""), o.status) } else { err }))
            }
        }
    }

    /// Whether `oid` is a commit in `dir`'s objects.
    async fn has_commit(&self, dir: &Path, oid: &str) -> bool {
        self.run(dir, &["cat-file", "-e", &format!("{oid}^{{commit}}")], GIT_TIMEOUT).await.is_ok()
    }
}

// ---- the per-clone lock ---------------------------------------------------------

/// The lock for one clone, by its real path: one per process, so every
/// worker in it (tests have several) shares it.
fn clone_lock(clone: &Path) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> = LazyLock::new(Default::default);
    let key = std::fs::canonicalize(clone).unwrap_or_else(|_| clone.to_path_buf());
    LOCKS.lock().unwrap_or_else(|e| e.into_inner()).entry(key).or_default().clone()
}

/// The worktrees a prepare is making now: [`release`] leaves them to it.
fn making() -> std::sync::MutexGuard<'static, HashSet<PathBuf>> {
    static MAKING: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);
    MAKING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Marks a worktree as being made until it's dropped.
struct Making(PathBuf);

impl Making {
    fn new(path: &Path) -> Self {
        making().insert(path.to_path_buf());
        Making(path.to_path_buf())
    }
}

impl Drop for Making {
    fn drop(&mut self) {
        making().remove(&self.0);
    }
}

/// Wakes [`run`]: an end that journals no event of its own (`Settle`).
static WAKE: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// What an end kept, by attempt (`wj_meta`'s `ws.<run>.<n>.keep`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct Keep {
    pub disposition: WorkspaceDisposition,
    /// When it was kept, RFC 3339 (the worker's wall clock).
    pub at: String,
}

fn keep_key(a: AttemptRef) -> String {
    format!("{KEEP_PREFIX}{a}{KEEP_SUFFIX}")
}

/// `<run>.<n>`, as a worktree's folder is named.
fn parse_attempt(name: &str) -> Option<AttemptRef> {
    let (run, n) = name.rsplit_once('.')?;
    let n: u32 = n.parse().ok().filter(|n| *n > 0)?;
    Some(AttemptRef { run: RunId::parse(run).ok()?, n })
}

impl Worker {
    /// `<WH_STATE>/worker/ws`: beside the journal.
    pub fn ws_root(&self) -> PathBuf {
        self.journal(|j| Ok(j.path().parent().map(|d| d.join(WS)))).ok().flatten().unwrap_or_else(|| PathBuf::from(WS))
    }

    /// The folder an attempt's isolated worktree is made in.
    pub fn ws_path(&self, a: AttemptRef) -> PathBuf {
        self.ws_root().join(a.to_string())
    }

    /// The clones it can prepare from, by repo: the settings' own, or
    /// Build's and Review's config when the worker reports repos (the hub's).
    /// Blocking: run it off the async threads.
    fn clones(&self) -> BTreeMap<String, PathBuf> {
        match &self.settings.workspace.clones {
            Some(c) => c.clone(),
            None if self.settings.repos.is_some() => configured_clones(),
            None => BTreeMap::new(),
        }
    }

    async fn clones_now(&self) -> BTreeMap<String, PathBuf> {
        let w = self.clone();
        tokio::task::spawn_blocking(move || w.clones()).await.unwrap_or_default()
    }

    async fn git(&self) -> Git {
        Git { program: self.settings.workspace.git.clone(), path: self.path_env().await, env: self.settings.workspace.env.clone() }
    }

    /// Wake [`run`] to look for worktrees whose attempt ended.
    pub fn release_soon(&self) {
        WAKE.notify_waiters();
    }

    /// Note an end that keeps its worktree (`retained`, or M4's `kept`);
    /// `released` notes nothing. Before the end's own journal write, so
    /// [`release`] never sees the end without it.
    pub(super) fn keep_workspace(&self, a: AttemptRef, d: Option<WorkspaceDisposition>, at: &str) -> Result<()> {
        match d {
            Some(d @ (WorkspaceDisposition::Retained | WorkspaceDisposition::Kept)) => {
                let v = serde_json::to_string(&Keep { disposition: d, at: at.to_string() })?;
                self.journal(|j| j.set_meta(&keep_key(a), &v))
            }
            _ => Ok(()),
        }
    }

    /// What an attempt's end does with its workspace, for the receipt or
    /// `Stopped` that says it: an isolated Git worktree is `released` (it
    /// goes when the attempt ends); a folder is `kept`.
    #[cfg_attr(not(test), allow(dead_code))] // M3-E's `end_remote` says it in a remote receipt.
    pub fn end_disposition(&self, control: ControlId, a: AttemptRef) -> WorkspaceDisposition {
        if self.isolated_git(control, a) { WorkspaceDisposition::Released } else { WorkspaceDisposition::Kept }
    }

    /// Whether the attempt's workspace is an isolated Git worktree of this
    /// worker's own (its reservation's key is `git:`; M3 prepares no other
    /// Git mode).
    pub fn isolated_git(&self, control: ControlId, a: AttemptRef) -> bool {
        let key = self.read(|t| Ok(t.reservation_of(control, a)?.and_then(|r| r.workspace))).ok().flatten();
        key.is_some_and(|k| k.0.starts_with("git:"))
    }

    /// The folder an Activate's `Launch` runs its agent in. A folder's is
    /// the Launch's own (its Prepare checked it). An isolated worktree's is
    /// this worker's own path for it, never one the control plane names
    /// (WH-FLEET §8): an empty `cwd` (the control plane doesn't know it) or
    /// that path is it; any other is `None`, refused.
    pub(super) fn launch_cwd(&self, control: ControlId, a: AttemptRef, asked: &str) -> Option<String> {
        if !self.isolated_git(control, a) {
            return Some(asked.to_string());
        }
        let own = self.ws_path(a).to_string_lossy().into_owned();
        (asked.is_empty() || asked == own).then_some(own)
    }

    // ---- Prepare ------------------------------------------------------------------

    /// A Git Prepare's work, as a task of its own (a fetch can take
    /// minutes; commands after it, a Cancel included, don't wait on it).
    /// `check` passed already, and the reservation is held.
    pub(super) fn start_prepare(&self, control: ControlId, offer: OfferId, a: AttemptRef, repo: String, head: GitOid, lease_ms: u32) {
        let w = self.clone();
        let path = self.ws_path(a);
        let making = Making::new(&path);
        tokio::spawn(async move {
            let _making = making;
            let outcome = w.prepare_git(control, offer, a, &repo, &head, &path, lease_ms).await;
            if let Err(e) = w.prepared_git(control, offer, a, &head, &path, outcome).await {
                say!("worker: {a}'s workspace: {e:#}");
            }
        });
    }

    /// Resolve, check, fetch and make the worktree, under the clone's lock.
    /// `Ok`: the worktree is at `path`, clean at `head`. `Err`: refused, and
    /// nothing is left at `path`.
    #[allow(clippy::too_many_arguments)]
    async fn prepare_git(&self, control: ControlId, offer: OfferId, a: AttemptRef, repo: &str, head: &GitOid, path: &Path, lease_ms: u32) -> std::result::Result<(), Refusal> {
        // Resolved here, never from the control plane (WH-FLEET §8).
        let clones = self.clones_now().await;
        let Some(clone) = clones.get(repo).filter(|c| c.is_dir()).cloned() else {
            return Err(Refusal::new(ReasonCode::NoSource, true, format!("{repo} has no clone configured on this Mac")));
        };
        let git = self.git().await;
        let lock = clone_lock(&clone);
        let _held = lock.lock().await;
        // What the clone is checked for before preparing begins (A6r).
        if let Err(e) = git.run(&clone, &["--version"], GIT_TIMEOUT).await {
            return Err(match e {
                GitError::Missing(_) => Refusal::new(ReasonCode::MissingTool, true, format!("git isn't installed here ({})", e.text())),
                e => Refusal::new(ReasonCode::MissingTool, true, format!("git doesn't run here: {}", e.text())),
            });
        }
        let origin = git.run(&clone, &["remote", "get-url", "origin"], GIT_TIMEOUT).await.map(|s| s.trim().to_string());
        match origin {
            Ok(url) if url_names_repo(&url, repo) => {}
            Ok(url) => {
                let url = crate::runtime::redact_secrets(&url);
                return Err(Refusal::new(ReasonCode::NoSource, true, format!("the clone for {repo} at {} fetches from {url}, which isn't {repo}", clone.display())));
            }
            Err(e) => return Err(Refusal::new(ReasonCode::NoSource, true, format!("the clone for {repo} at {} has no origin: {}", clone.display(), e.text()))),
        }
        // The clone's own object format (WH-FLEET §8): a git too old to say is sha1.
        let format = git.run(&clone, &["rev-parse", "--show-object-format"], GIT_TIMEOUT).await.unwrap_or_default();
        let has = if format.trim() == "sha256" { "sha256" } else { "sha1" };
        let wanted = if head.as_str().len() == 64 { "sha256" } else { "sha1" };
        if has != wanted {
            return Err(Refusal::new(ReasonCode::RevisionUnavailable, true, format!("{head} is a {wanted} id, and the clone for {repo} is {has}")));
        }
        // Preparing begins (A4): only for a reservation still held.
        if !self.preparing(control, offer, a, lease_ms).map_err(|e| Refusal::new(ReasonCode::PrepareFailed, false, format!("{e:#}")))? {
            return Err(Refusal::new(ReasonCode::OfferExpired, false, "the reservation ended before preparing began"));
        }
        let made = self.make_worktree(&git, &clone, repo, head, path).await;
        if made.is_err() {
            remove_locked(&git, &clone, path).await;
        }
        made
    }

    /// The reservation, still held for this control plane on this boot,
    /// becomes `preparing`, and `Preparing` is said. False when it isn't
    /// held (a Cancel, `Void` or `ReleaseOffer` came first).
    fn preparing(&self, control: ControlId, offer: OfferId, a: AttemptRef, lease_ms: u32) -> Result<bool> {
        let began = self.tx(|t| match t.reservation(offer)? {
            Some(r) if r.control == control && r.boot == self.boot && r.state == ReservationState::Held => {
                t.set_reservation(offer, ReservationState::Preparing)?;
                t.event(control, &Stream::Attempt { attempt: a }, Lane::Run, &EventBody::Preparing { lease_ms })?;
                Ok(true)
            }
            _ => Ok(false),
        })?;
        self.events.notify_waiters();
        Ok(began)
    }

    /// Fetch (only what isn't here), the worktree, its submodules, and the
    /// checks that it's clean at `head`. The caller holds the clone's lock.
    async fn make_worktree(&self, git: &Git, clone: &Path, repo: &str, head: &GitOid, path: &Path) -> std::result::Result<(), Refusal> {
        let locked = |e: &GitError, what: &str| Refusal::new(ReasonCode::WorkspaceLocked, false, format!("another git is using the clone for {repo} ({what}): {}", e.text()));
        // A local clone is an accelerator: a head it has isn't fetched again.
        if !git.has_commit(clone, head.as_str()).await {
            let fetched = git.run(clone, &["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", "origin", head.as_str()], FETCH_TIMEOUT).await;
            match fetched {
                Ok(_) => {}
                Err(e) if e.locked() => return Err(locked(&e, "fetch")),
                Err(e) => return Err(Refusal::new(ReasonCode::RevisionUnavailable, false, format!("{head} couldn't be fetched into the clone for {repo}: {}", e.text()))),
            }
            if !git.has_commit(clone, head.as_str()).await {
                return Err(Refusal::new(ReasonCode::RevisionUnavailable, false, format!("{head} isn't a commit {repo}'s origin has")));
            }
        }
        // Large objects: a tree that needs Git LFS needs git-lfs here, or its
        // files would be pointers.
        let lfs = git.run(clone, &["grep", "-q", "-I", "-e", "filter=lfs", head.as_str(), "--", ":(glob)**/.gitattributes"], GIT_TIMEOUT).await.is_ok();
        if lfs && git.run(clone, &["lfs", "version"], GIT_TIMEOUT).await.is_err() {
            return Err(Refusal::new(ReasonCode::MissingTool, true, format!("{repo} uses Git LFS at {head}, and git-lfs isn't installed here")));
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| Refusal::new(ReasonCode::PrepareFailed, false, format!("making {}: {e}", parent.display())))?;
        }
        // A folder an earlier boot left for this attempt is this worker's own.
        if path.exists() {
            remove_locked(git, clone, path).await;
        }
        let at = path.to_string_lossy();
        // The owner's hooks don't run: nothing but the commit lands in it.
        let added =
            git.run(clone, &["-c", "core.hooksPath=/dev/null", "-c", "advice.detachedHead=false", "worktree", "add", "--quiet", "--detach", &at, head.as_str()], GIT_TIMEOUT).await;
        match added {
            Ok(_) => {}
            Err(e) if e.locked() => return Err(locked(&e, "worktree add")),
            Err(e) => return Err(Refusal::new(ReasonCode::PrepareFailed, false, format!("the worktree for {head} couldn't be made: {}", e.text()))),
        }
        self.submodules(git, path, head).await?;
        // Clean Git: exactly the commit, nothing else.
        let status = git.run(path, &["status", "--porcelain=v1", "--untracked-files=all", "--ignore-submodules=none"], GIT_TIMEOUT).await;
        match status {
            Ok(s) if s.trim().is_empty() => {}
            Ok(s) => {
                let paths: Vec<&str> = s.lines().map(|l| l.get(3..).unwrap_or(l)).take(3).collect();
                let more = s.lines().count().saturating_sub(paths.len());
                let more = if more > 0 { format!(" and {more} more") } else { String::new() };
                return Err(Refusal::new(ReasonCode::PrepareFailed, true, format!("{head} doesn't check out clean on this Mac: {}{more} differ", paths.join(", "))));
            }
            Err(e) => return Err(Refusal::new(ReasonCode::PrepareFailed, false, format!("the worktree's status couldn't be read: {}", e.text()))),
        }
        match git.run(path, &["rev-parse", "HEAD"], GIT_TIMEOUT).await {
            Ok(h) if h.trim() == head.as_str() => Ok(()),
            Ok(h) => Err(Refusal::new(ReasonCode::PrepareFailed, false, format!("the worktree is at {}, not {head}", h.trim()))),
            Err(e) => Err(Refusal::new(ReasonCode::PrepareFailed, false, format!("the worktree's head couldn't be read: {}", e.text()))),
        }
    }

    /// Every submodule at the commit it names, fetched with the owner's own
    /// access, or a refusal naming the one that isn't there.
    async fn submodules(&self, git: &Git, path: &Path, head: &GitOid) -> std::result::Result<(), Refusal> {
        let unavailable = |what: String| Refusal::new(ReasonCode::RevisionUnavailable, false, what);
        let status = |g: Git, p: PathBuf| async move { g.run(&p, &["submodule", "status", "--recursive"], GIT_TIMEOUT).await };
        let first = status(git.clone(), path.to_path_buf()).await.map_err(|e| unavailable(format!("the submodules at {head} can't be read: {}", e.text())))?;
        if first.trim().is_empty() {
            return Ok(());
        }
        if first.lines().any(|l| l.starts_with('-')) {
            let updated = git.run(path, &["-c", "core.hooksPath=/dev/null", "submodule", "update", "--init", "--recursive", "--quiet"], FETCH_TIMEOUT).await;
            if let Err(e) = updated {
                let missing: Vec<&str> = first.lines().filter(|l| l.starts_with('-')).filter_map(|l| l.split_whitespace().nth(1)).collect();
                return Err(unavailable(format!("submodule {} at {head} isn't available here: {}", missing.join(", "), e.text())));
            }
        }
        let after = status(git.clone(), path.to_path_buf()).await.map_err(|e| unavailable(format!("the submodules at {head} can't be read: {}", e.text())))?;
        let off: Vec<&str> = after.lines().filter(|l| l.starts_with(['-', '+', 'U'])).filter_map(|l| l.split_whitespace().nth(1)).collect();
        if !off.is_empty() {
            return Err(unavailable(format!("submodule {} isn't at the commit {head} names", off.join(", "))));
        }
        Ok(())
    }

    /// Say how the prepare came out, if its reservation is still this
    /// prepare's; otherwise (an end came meanwhile) say nothing, and the
    /// worktree goes.
    async fn prepared_git(&self, control: ControlId, offer: OfferId, a: AttemptRef, head: &GitOid, path: &Path, outcome: std::result::Result<(), Refusal>) -> Result<()> {
        let stream = Stream::Attempt { attempt: a };
        let cwd = path.to_string_lossy().into_owned();
        let said = self.tx(|t| {
            let ours = t.reservation(offer)?.filter(|r| r.control == control && r.boot == self.boot && matches!(r.state, ReservationState::Held | ReservationState::Preparing));
            if ours.is_none() {
                return Ok(false);
            }
            match &outcome {
                Ok(()) => {
                    // Prepared: held for its Bind, as a folder's is.
                    t.set_reservation(offer, ReservationState::Held)?;
                    t.event(control, &stream, Lane::Run, &EventBody::Prepared { cwd: cwd.clone(), head: Some(head.clone()) })?;
                }
                Err(r) => {
                    t.set_reservation(offer, ReservationState::Released)?;
                    t.event(control, &stream, Lane::Run, &EventBody::PrepareFailed { reason: r.reason, permanent: r.permanent, detail: r.detail.clone() })?;
                }
            }
            Ok(true)
        })?;
        if said && outcome.is_ok() {
            self.mem(|m| {
                if let Some(s) = m.spaces.get_mut(&offer) {
                    s.1 = Some(cwd.clone());
                }
            });
        }
        if !said && outcome.is_ok() {
            remove(&self.git().await, path).await;
        }
        self.events.notify_waiters();
        Ok(())
    }

    // ---- what names a worktree ----------------------------------------------------

    /// The attempts whose worktree stays: a reservation held, preparing or
    /// launched; and the ends that kept theirs.
    fn named(&self) -> Result<(HashSet<AttemptRef>, BTreeMap<AttemptRef, Keep>)> {
        let live = self.read(|t| {
            Ok(t.reservations()?
                .into_iter()
                .filter(|r| matches!(r.state, ReservationState::Held | ReservationState::Preparing | ReservationState::Launched))
                .map(|r| r.attempt)
                .collect())
        })?;
        let kept = self.journal(|j| j.metas(KEEP_PREFIX))?;
        let kept = kept
            .into_iter()
            .filter_map(|(k, v)| {
                let a = parse_attempt(k.strip_prefix(KEEP_PREFIX)?.strip_suffix(KEEP_SUFFIX)?)?;
                Some((a, serde_json::from_str::<Keep>(&v).ok()?))
            })
            .collect();
        Ok((live, kept))
    }
}

/// The entries under `ws/`: every one, worktree or not.
fn entries(root: &Path) -> Vec<(String, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(root) else { return Vec::new() };
    let mut out: Vec<(String, PathBuf)> = rd.filter_map(|e| e.ok()).map(|e| (e.file_name().to_string_lossy().into_owned(), e.path())).collect();
    out.sort();
    out
}

/// The clone a worktree belongs to, from its own `.git` file
/// (`gitdir: <clone>/.git/worktrees/<id>`, whose `commondir` leads back).
fn clone_of(worktree: &Path) -> Option<PathBuf> {
    let dotgit = std::fs::read_to_string(worktree.join(".git")).ok()?;
    let admin = PathBuf::from(dotgit.trim().strip_prefix("gitdir:")?.trim());
    let common = std::fs::read_to_string(admin.join("commondir")).ok()?;
    let common = std::fs::canonicalize(admin.join(common.trim())).ok()?;
    Some(if common.file_name().is_some_and(|n| n == ".git") { common.parent()?.to_path_buf() } else { common })
}

/// Remove a worktree under `ws/`, its clone's lock taken: through git when
/// its clone is known, then whatever is left.
async fn remove(git: &Git, path: &Path) {
    remove_if(git, path, || true).await;
}

/// As `remove`, if `still` holds once the clone's lock is taken (a look
/// checks again that no prepare has begun making it). True when removed.
async fn remove_if(git: &Git, path: &Path, still: impl Fn() -> bool) -> bool {
    match clone_of(path) {
        Some(clone) => {
            let lock = clone_lock(&clone);
            let _held = lock.lock().await;
            if !still() {
                return false;
            }
            remove_locked(git, &clone, path).await;
        }
        None if !still() => return false,
        None => remove_left(path).await,
    }
    true
}

/// As `remove`, the caller holding the clone's lock.
async fn remove_locked(git: &Git, clone: &Path, path: &Path) {
    let at = path.to_string_lossy();
    if path.join(".git").is_file() {
        let _ = git.run(clone, &["worktree", "remove", "--force", &at], GIT_TIMEOUT).await;
    }
    remove_left(path).await;
    let _ = git.run(clone, &["worktree", "prune"], GIT_TIMEOUT).await;
}

/// A folder (or a stray file or link: never followed) gone from `ws/`.
async fn remove_left(path: &Path) {
    let Ok(meta) = tokio::fs::symlink_metadata(path).await else { return };
    let gone = if meta.is_dir() { tokio::fs::remove_dir_all(path).await } else { tokio::fs::remove_file(path).await };
    if let Err(e) = gone {
        say!("worker: {} couldn't be removed: {e}", path.display());
    }
}

/// Remove every worktree under `ws/` that nothing names: its attempt ended,
/// however it ended, and the end didn't keep it. Returns what it removed.
pub async fn release(w: &Worker) -> Result<Vec<PathBuf>> {
    sweep_with(w, None).await
}

/// The hourly sweep (§18.11): as [`release`], and a `retained` worktree
/// kept 7 days goes too, a keep with no worktree is forgotten, and each
/// configured clone's `git worktree prune` runs.
pub async fn sweep(w: &Worker, clock: &dyn Clock) -> Result<Vec<PathBuf>> {
    sweep_with(w, Some(clock)).await
}

async fn sweep_with(w: &Worker, full: Option<&dyn Clock>) -> Result<Vec<PathBuf>> {
    let root = w.ws_root();
    let found = entries(&root);
    if found.is_empty() && full.is_none() {
        return Ok(Vec::new());
    }
    let (live, kept) = w.named()?;
    let now_ms = full.and_then(|c| crate::time::parse(&c.wall())).map(|t| (t.unix_timestamp_nanos() / 1_000_000) as i64);
    let expired = |k: &Keep| {
        k.disposition == WorkspaceDisposition::Retained
            && now_ms.zip(crate::time::parse(&k.at)).is_some_and(|(now, at)| now - (at.unix_timestamp_nanos() / 1_000_000) as i64 >= RETAIN_MS)
    };
    let git = w.git().await;
    let mut removed = Vec::new();
    let mut names = HashSet::new();
    for (name, path) in found {
        let a = parse_attempt(&name);
        if let Some(a) = a {
            names.insert(a);
        }
        if making().contains(&path) || a.is_some_and(|a| live.contains(&a)) {
            continue;
        }
        let keep = a.and_then(|a| kept.get(&a));
        if keep.is_some_and(|k| !expired(k)) {
            continue;
        }
        if !remove_if(&git, &path, || !making().contains(&path)).await {
            continue;
        }
        if let (Some(a), Some(_)) = (a, keep) {
            w.journal(|j| j.forget_meta(&keep_key(a)))?;
        }
        removed.push(path);
    }
    if full.is_some() {
        // A keep whose worktree is gone keeps nothing.
        for a in kept.keys().filter(|a| !names.contains(a)) {
            w.journal(|j| j.forget_meta(&keep_key(*a)))?;
        }
        for clone in w.clones_now().await.into_values() {
            let lock = clone_lock(&clone);
            let _held = lock.lock().await;
            let _ = git.run(&clone, &["worktree", "prune"], GIT_TIMEOUT).await;
        }
    }
    Ok(removed)
}

/// Release on every end, and sweep hourly, for as long as the worker runs:
/// a look after each event the worker journals (every end says one, but
/// `Settle`, which wakes it itself), at most one a second, and every 30 s
/// anyway. Sweeps first, so what an earlier boot left goes at once.
pub async fn run(w: Worker) {
    let clock = crate::clock::SystemClock;
    let mut swept: Option<Instant> = None;
    loop {
        let events = w.events.notified();
        let woken = WAKE.notified();
        tokio::pin!(events, woken);
        events.as_mut().enable();
        woken.as_mut().enable();
        let looked = Instant::now();
        let pass = if swept.is_none_or(|t| t.elapsed() >= SWEEP_EVERY) {
            swept = Some(Instant::now());
            sweep(&w, &clock).await
        } else {
            release(&w).await
        };
        match pass {
            Ok(gone) if !gone.is_empty() => say!("worker: removed {} worktree{} whose attempt ended", gone.len(), if gone.len() == 1 { "" } else { "s" }),
            Ok(_) => {}
            Err(e) => say!("worker: the workspace sweep: {e:#}"),
        }
        tokio::select! {
            _ = &mut events => {}
            _ = &mut woken => {}
            _ = tokio::time::sleep(LOOK_EVERY) => {}
        }
        tokio::time::sleep(LOOK_GAP.saturating_sub(looked.elapsed())).await;
    }
}

// ---- what `wh worker status` shows (§23.4, M3-F) ----------------------------------

/// One worktree under `ws/`, for `wh worker status --json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(not(test), allow(dead_code))] // M3-F's `wh worker status` (§23.4).
pub struct WorkspaceStatus {
    /// Its reservation's workspace key (`git:<repo>:isolated:<run>.<n>`), if one names it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt: Option<AttemptRef>,
    /// Its bytes on disk, links not followed.
    pub bytes: u64,
    /// `preparing`, `held`, `launched`; `retained` or `kept` by its end; or
    /// `ended`, which the next look removes.
    pub state: String,
    /// What its end did with it, once it ended and kept it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disposition: Option<WorkspaceDisposition>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kept_at: Option<String>,
}

/// Every worktree under `ws/`, read-only: the journal and the folder,
/// never a control plane (§23.4). Walks each one for its size, so it's
/// blocking.
#[cfg_attr(not(test), allow(dead_code))] // M3-F's `worker::status::status()` calls it (§23.4).
pub fn list(w: &Worker) -> Result<Vec<WorkspaceStatus>> {
    let reservations = w.read(|t| t.reservations())?;
    let (_, kept) = w.named()?;
    let mut out = Vec::new();
    for (name, path) in entries(&w.ws_root()) {
        let a = parse_attempt(&name);
        let r = a.and_then(|a| {
            reservations.iter().filter(|r| r.attempt == a).max_by_key(|r| matches!(r.state, ReservationState::Held | ReservationState::Preparing | ReservationState::Launched))
        });
        let live = r.filter(|r| matches!(r.state, ReservationState::Held | ReservationState::Preparing | ReservationState::Launched));
        let keep = a.and_then(|a| kept.get(&a));
        let state = match (live, keep) {
            (Some(r), _) => word(&r.state),
            (None, Some(k)) => word(&k.disposition),
            (None, None) => "ended".to_string(),
        };
        out.push(WorkspaceStatus {
            key: r.and_then(|r| r.workspace.as_ref().map(|k| k.0.clone())),
            path: path.to_string_lossy().into_owned(),
            attempt: a,
            bytes: bytes_of(&path),
            state,
            disposition: if live.is_none() { keep.map(|k| k.disposition) } else { None },
            kept_at: if live.is_none() { keep.map(|k| k.at.clone()) } else { None },
        });
    }
    Ok(out)
}

fn bytes_of(path: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else { return 0 };
    if !meta.is_dir() {
        return meta.len();
    }
    std::fs::read_dir(path).map(|rd| rd.filter_map(|e| e.ok()).map(|e| bytes_of(&e.path())).sum()).unwrap_or(0)
}

// ---- re-registering when the repos change (§18.11) --------------------------------

/// The repos a Register sent, checked again at most once a minute: when
/// Build's or Review's config changes them, the link registers again, so
/// the control plane offers by what's here now. `worker::link`'s pump
/// holds one (M3-A's file: a line sent).
#[cfg_attr(not(test), allow(dead_code))]
pub struct RepoWatch {
    sent: BTreeSet<String>,
    checked: Instant,
}

#[cfg_attr(not(test), allow(dead_code))]
impl RepoWatch {
    /// How often the config is read again (two `lua` processes).
    pub const EVERY: Duration = Duration::from_secs(60);

    pub fn new(sent: BTreeSet<String>) -> Self {
        RepoWatch { sent, checked: Instant::now() }
    }

    /// Whether the repos now differ from those sent, read at most once per
    /// `EVERY`, off the async threads.
    pub async fn changed(&mut self, w: &Worker) -> bool {
        if self.checked.elapsed() < Self::EVERY {
            return false;
        }
        self.checked = Instant::now();
        let Some(list) = w.settings.repos else { return false };
        let now = tokio::task::spawn_blocking(list).await.unwrap_or_default();
        now != self.sent
    }
}

#[cfg(test)]
pub(crate) mod tests;
