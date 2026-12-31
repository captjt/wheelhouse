//! Isolated Git workspaces from the clones this Mac already has.
//!
//! - **Prepare.** `Prepare { source: LocalClone { repo } }` resolves `repo`
//!   to the checkout Build or Review configures for it here, never to a path
//!   another machine sent. In that clone, with the owner's own access: fetch
//!   `head` if it isn't there, then `git worktree add --detach
//!   <WH_STATE>/worker/ws/<run>.<n> <head>`, its submodules, a check that it's
//!   clean, and `rev-parse HEAD` against `head`. Each mismatch is its own
//!   refusal, and nothing falls back to another source. Nothing it runs
//!   writes the owner's config, refs, tags, `FETCH_HEAD` or submodules.
//! - **One clone, one git at a time.** The clone is the owner's live Build
//!   and Review checkout, so this worker's fetches and worktree changes on it
//!   are serialized by a lock per clone (by its common git dir). A git lock
//!   error (another git ran there) is `workspace_locked`, retried, never
//!   permanent.
//! - **Release on every end, never while in use.** A worktree under `ws/`
//!   stays while a live reservation names it (held, preparing or launched),
//!   a prepare is making it, a pane of its attempt may still be open, or an
//!   end kept it (`Settle`'s `retained` or `kept`, kept in `wj_meta`). [`run`]
//!   removes the rest as attempts end, whatever ended them (a receipt,
//!   `Settle`, `Void`, `ReleaseOffer`, a decline, a new boot, a failed
//!   preparation), so no end path has to remember to; a pane's close is what
//!   lets the worktree of an ended attempt go.
//! - **Only what it made.** It removes a name under `ws/` only when
//!   it parses as an attempt this journal reserved: a link is removed itself
//!   and never followed; a worktree only when git registered it at exactly
//!   that path, in a configured clone; and of a clone's worktree entries,
//!   only its own. A `ws/` that's a link, or outside the worker's state, is
//!   never used. There's no blanket `git worktree prune`.
//! - **The sweeper** ([`sweep`], hourly) also removes kept worktrees after 7
//!   days (unless a pane is still open), forgets keeps whose worktree is
//!   gone, and drops this worker's own entries whose folder is gone.

use anyhow::Result;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use super::Worker;
use super::observe::Seen;
use crate::clock::Clock;
use crate::execution::codes::ReasonCode;
use crate::execution::ids::{AttemptRef, ControlId, GitOid, OfferId, RunId};
use crate::execution::journal::{CreateOutcome, ReservationState};
use crate::execution::spec::{IsolationMode, WorkspaceSpec};
use crate::execution::wire::{EventBody, Lane, Stream, WorkspaceDisposition};
use crate::execution::workspace::CodeSource;

/// The folder in the worker's state (`<WH_STATE>/worker`) that holds its
/// isolated and blind workspaces, one per attempt: `ws/<run>.<n>`.
pub const WS: &str = "ws";

/// The folder in the worker's state (`<WH_STATE>/worker`) that holds
/// writable lineage worktrees by generation: `lineages/<lineage>/<generation>`.
pub const LINEAGES: &str = "lineages";

/// The folder in the worker's state (`<WH_STATE>/worker`) that caches
/// bare repositories cloned from full bundles: `bundle-cache/<owner>/<name>.git`.
pub const BUNDLE_CACHE: &str = "bundle-cache";

/// Allowed `InputRef.purpose` values.
pub const INPUT_PURPOSES: [&str; 6] = ["image", "brief", "file", "context", "draft", "snapshot"];

/// `wj_meta` key prefix for per-attempt workspace metadata (survives restarts).
const META_PREFIX: &str = "wsmeta.";
/// `wj_meta` key prefix for a writable lineage's active generation on this worker.
const LINEAGE_GEN_PREFIX: &str = "lineage.gen.";

/// How often [`run`] sweeps.
pub const SWEEP_EVERY: Duration = Duration::from_secs(3600);

/// How long a kept worktree (`retained`, or M4's `kept`) stays.
pub const RETAIN_MS: i64 = 7 * 24 * 3600 * 1000;

/// How long [`run`] waits for an end before it looks anyway.
const LOOK_EVERY: Duration = Duration::from_secs(30);

/// How soon it looks again while an ended attempt's pane holds a worktree:
/// a pane's close journals nothing.
const PANE_LOOK: Duration = Duration::from_secs(2);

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

/// Config every git this worker runs in the owner's clone carries: no
/// automatic maintenance or gc there, and a worktree's paths absolute, so
/// the owner's repo format never changes (`worktree.useRelativePaths`).
const QUIET: [&str; 6] = ["-c", "maintenance.auto=false", "-c", "gc.auto=0", "-c", "worktree.useRelativePaths=false"];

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
    /// The free space, in MiB, `ws/`'s volume keeps: below it a worktree
    /// isn't made (`disk_low`, retried). The setting `execution.min_disk`.
    pub min_disk_mb: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { clones: None, git: PathBuf::from("git"), env: Vec::new(), min_disk_mb: 2048 }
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

/// A submodule's URL as `git submodule init` would make it: one starting
/// `./` or `../` is relative to the superproject's own remote, one part up
/// per `../` (`git@github.com:acme/api.git` and `../lib.git` give
/// `git@github.com:acme/lib.git`). `None` when it climbs past the host.
pub fn resolve_url(base: &str, url: &str) -> Option<String> {
    if !(url.starts_with("./") || url.starts_with("../")) {
        return Some(url.to_string());
    }
    let mut base = base.trim().trim_end_matches('/').to_string();
    let mut rest = url;
    let mut sep = '/';
    loop {
        if let Some(r) = rest.strip_prefix("./") {
            rest = r;
        } else if let Some(r) = rest.strip_prefix("../") {
            rest = r;
            let scheme = base.find("://").map_or(0, |i| i + 3);
            match base.rfind('/').filter(|i| *i >= scheme && *i > 0) {
                Some(i) => base.truncate(i),
                None => {
                    // scp style, `host:name`: the path ends at the colon.
                    let i = base.rfind(':').filter(|i| *i >= scheme && scheme == 0)?;
                    base.truncate(i);
                    sep = ':';
                }
            }
        } else {
            break;
        }
    }
    (!base.is_empty()).then(|| format!("{base}{sep}{rest}"))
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

/// Validate `Prepare.inputs` names and purposes before any git or download
/// runs (A6r: `invalid_input`, permanent).
pub fn validate_inputs(inputs: &[crate::execution::wire::InputRef]) -> std::result::Result<(), Refusal> {
    for i in inputs {
        if !INPUT_PURPOSES.contains(&i.purpose.as_str()) {
            return Err(Refusal::new(ReasonCode::InvalidInput, true, format!("unsupported input purpose {:?}", i.purpose)));
        }
        if i.name.is_empty() || i.name.len() > 128 || i.name == "." || i.name == ".." || i.name.contains('/') || i.name.contains('\\') || i.name.contains('\0') {
            return Err(Refusal::new(ReasonCode::InvalidInput, true, format!("invalid input file name {:?}", i.name)));
        }
    }
    Ok(())
}

/// Validate a lineage name used in a path (`lineages/<lineage>/<gen>`).
/// Allows `build:D-40` or branch-style `wh/D-40` while forbidding path traversal.
pub fn valid_lineage(lineage: &str) -> bool {
    !lineage.is_empty()
        && lineage.len() <= 128
        && !lineage.starts_with('/')
        && !lineage.ends_with('/')
        && !lineage.contains('\\')
        && !lineage.contains('\0')
        && lineage.split('/').all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// What a Git Prepare asks, checked from the command alone, before any git
/// runs (A6r's refusals: `invalid_input`, `no_source`). The clone or bundle
/// itself is resolved by the prepare's task, off the journal's lock.
pub fn check(
    source: Option<&CodeSource>,
    repo: &str,
    mode: IsolationMode,
    inputs: &[crate::execution::wire::InputRef],
    checkpoint: Option<&crate::execution::ids::Digest>,
) -> std::result::Result<(), Refusal> {
    validate_inputs(inputs)?;
    match source {
        Some(CodeSource::LocalClone { repo: from }) if from == repo => {}
        Some(CodeSource::LocalClone { repo: from }) => {
            return Err(Refusal::new(ReasonCode::NoSource, true, format!("the Prepare's clone is {from}, the workspace's repo is {repo}")));
        }
        Some(CodeSource::Bundle { .. }) => {}
        None if mode == IsolationMode::Writable && checkpoint.is_none() => {}
        None => return Err(Refusal::new(ReasonCode::NoSource, true, format!("the Prepare names no source for {repo}"))),
    }
    if !valid_repo(repo) {
        return Err(Refusal::new(ReasonCode::NoSource, true, format!("{repo:?} isn't an owner/name")));
    }
    Ok(())
}

/// Whether an Offer's workspace key is the one its workspace has:
/// - `isolated`: `git:<repo>:isolated:<attempt>`
/// - `blind`: `git:<repo>:blind:<attempt>`
/// - `writable`: `git:<repo>:writable:<lineage>`
/// - `folder`: never under a `git:` key.
pub fn key_fits(ws: &WorkspaceSpec, key: &str, a: AttemptRef) -> std::result::Result<(), String> {
    let git_mode_key = key.starts_with("git:") && (key.ends_with(&format!(":isolated:{a}")) || key.ends_with(&format!(":blind:{a}")) || key.contains(":writable:"));
    match ws {
        WorkspaceSpec::Git { repo, mode: IsolationMode::Isolated, .. } => {
            let want = format!("git:{repo}:isolated:{a}");
            if key == want { Ok(()) } else { Err(format!("an isolated workspace's key is {want}, not {key}")) }
        }
        WorkspaceSpec::Git { repo, mode: IsolationMode::Blind, .. } => {
            let want = format!("git:{repo}:blind:{a}");
            if key == want { Ok(()) } else { Err(format!("a blind workspace's key is {want}, not {key}")) }
        }
        WorkspaceSpec::Git { repo, mode: IsolationMode::Writable, lineage, .. } => {
            let prefix = format!("git:{repo}:writable:");
            match lineage {
                Some(lin) => {
                    if !valid_lineage(lin) {
                        return Err(format!("invalid lineage name {lin:?}"));
                    }
                    let want = format!("{prefix}{lin}");
                    if key == want { Ok(()) } else { Err(format!("a writable workspace's key is {want}, not {key}")) }
                }
                None => match key.strip_prefix(&prefix) {
                    Some(lin) if valid_lineage(lin) => Ok(()),
                    _ => Err(format!("a writable workspace's key must start with {prefix}, not {key}")),
                },
            }
        }
        WorkspaceSpec::Folder { path } if git_mode_key => Err(format!("the folder {path} is offered under a git workspace key, {key}")),
        WorkspaceSpec::Folder { .. } => Ok(()),
    }
}

fn word<T: Serialize>(v: &T) -> String {
    serde_json::to_value(v).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}

/// Say a refusal to touch something once per process: a look runs every
/// few seconds.
fn say_once(what: String) {
    static SAID: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);
    if SAID.lock().unwrap_or_else(|e| e.into_inner()).insert(what.clone()) {
        say!("worker: {what}");
    }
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

    /// `run` with `QUIET`'s config before `args`.
    async fn quiet(&self, dir: &Path, args: &[&str], timeout: Duration) -> std::result::Result<String, GitError> {
        let all: Vec<&str> = QUIET.iter().copied().chain(args.iter().copied()).collect();
        self.run(dir, &all, timeout).await
    }

    /// Whether `oid` is a commit in `dir`'s objects.
    async fn has_commit(&self, dir: &Path, oid: &str) -> bool {
        self.run(dir, &["cat-file", "-e", &format!("{oid}^{{commit}}")], GIT_TIMEOUT).await.is_ok()
    }

    /// ssh in batch mode for what this git fetches, with the owner's own
    /// ssh command kept (`GIT_SSH_COMMAND`, else the clone's
    /// `core.sshCommand`, else `ssh`): a passphrase can never prompt and
    /// hold the clone's lock.
    async fn batch_ssh(mut self, clone: &Path) -> Git {
        let own = self.env.iter().find(|(k, _)| k == "GIT_SSH_COMMAND").map(|(_, v)| v.clone()).or_else(|| std::env::var("GIT_SSH_COMMAND").ok().filter(|v| !v.trim().is_empty()));
        let own = match own {
            Some(c) => c,
            None => self
                .run(clone, &["config", "--get", "core.sshCommand"], GIT_TIMEOUT)
                .await
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "ssh".into()),
        };
        self.env.retain(|(k, _)| k != "GIT_SSH_COMMAND");
        self.env.push(("GIT_SSH_COMMAND".into(), format!("{own} -o BatchMode=yes")));
        self
    }

    /// Set `GIT_LFS_SKIP_SMUDGE=1` so restore checkouts never execute LFS filters.
    fn skip_lfs_smudge(mut self) -> Git {
        self.env.retain(|(k, _)| k != "GIT_LFS_SKIP_SMUDGE");
        self.env.push(("GIT_LFS_SKIP_SMUDGE".into(), "1".into()));
        self
    }
}

// ---- clones, their git dirs, and their locks -------------------------------------

/// A path in a git file (`gitdir: …`, `commondir`), as git reads it:
/// relative to the folder that holds the file.
fn resolve_in(base: &Path, p: &str) -> PathBuf {
    let p = Path::new(p.trim());
    if p.is_absolute() { p.to_path_buf() } else { base.join(p) }
}

/// The `gitdir:` a `.git` file names, resolved. Read via `safe_fs` (`O_NOFOLLOW | O_NONBLOCK`,
/// `S_IFREG`, bounded) so a FIFO `.git` can never hang the worker.
fn gitdir_of(dotgit: &Path) -> Option<PathBuf> {
    let bytes = super::safe_fs::read_regular_file_at_path(dotgit, 64 * 1024).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let dir = text.lines().next()?.strip_prefix("gitdir:")?;
    Some(resolve_in(dotgit.parent()?, dir))
}

/// A checkout's common git dir, real path: what its worktrees share, and
/// what the lock is by. Read from the files, without git.
fn common_dir_of(checkout: &Path) -> Option<PathBuf> {
    let dotgit = checkout.join(".git");
    let meta = std::fs::symlink_metadata(&dotgit).ok()?;
    let gitdir = if meta.is_dir() {
        dotgit
    } else if meta.is_file() {
        gitdir_of(&dotgit)?
    } else {
        return None;
    };
    // A linked worktree's (or a submodule's) git dir names its common one.
    let common = match std::fs::read_to_string(gitdir.join("commondir")) {
        Ok(c) => resolve_in(&gitdir, &c),
        Err(_) => gitdir,
    };
    std::fs::canonicalize(common).ok()
}

/// The lock for one clone, by its common git dir: one per process, so
/// every worker in it (tests have several) shares it, and a prepare and a
/// removal always take the same one.
fn clone_lock(common: &Path) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> = LazyLock::new(Default::default);
    LOCKS.lock().unwrap_or_else(|e| e.into_inner()).entry(common.to_path_buf()).or_default().clone()
}

/// The attempts whose worktree a prepare is making now: a look leaves them
/// to it, and a second Prepare for one is ignored.
fn making() -> std::sync::MutexGuard<'static, HashSet<AttemptRef>> {
    static MAKING: LazyLock<Mutex<HashSet<AttemptRef>>> = LazyLock::new(Default::default);
    MAKING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Marks an attempt's worktree as being made until it's dropped: past the
/// prepare's own journal write of how it came out.
struct Making(AttemptRef);

impl Making {
    fn new(a: AttemptRef) -> Self {
        making().insert(a);
        Making(a)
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

/// `<run>.<n>`, as a worktree's folder is named: 32 hex digits, a dot, and
/// a count from 1. Nothing else under `ws/` is ever the worker's.
fn parse_attempt(name: &str) -> Option<AttemptRef> {
    let (run, n) = name.rsplit_once('.')?;
    if n.is_empty() || n.starts_with('0') || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(AttemptRef { run: RunId::parse(run).ok()?, n: n.parse().ok()? })
}

/// An ended attempt's pane, as its launch says: its block, whether its
/// create may have made one no block names, and the launch.
type PaneOf = (AttemptRef, Option<String>, bool, (crate::execution::ids::BindingId, u32));

/// Persisted per-attempt workspace metadata (`wj_meta` `ws.meta.<control>.<attempt>`),
/// so `launch_cwd`, `Refresh`, results watching, and `checkpoint::cut` survive restarts.
#[derive(Clone, Debug, Serialize, serde::Deserialize)]
pub struct AttemptWorkspaceMeta {
    pub cwd: String,
    pub mode: IsolationMode,
    pub repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<GitOid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lineage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u32>,
    #[serde(default)]
    pub docket: String,
}

fn meta_key(control: ControlId, a: AttemptRef) -> String {
    format!("{META_PREFIX}{control}.{a}")
}

fn lineage_gen_key(lineage: &str) -> String {
    format!("{LINEAGE_GEN_PREFIX}{lineage}")
}

/// Parameters for preparing a Git workspace (M3 + M4).
#[derive(Clone, Debug)]
pub(super) struct GitPrepareReq {
    pub control: ControlId,
    pub offer: OfferId,
    pub attempt: AttemptRef,
    pub repo: String,
    pub base: Option<GitOid>,
    pub head: GitOid,
    pub mode: IsolationMode,
    pub lineage: Option<String>,
    pub source: Option<CodeSource>,
    pub inputs: Vec<crate::execution::wire::InputRef>,
    pub checkpoint: Option<crate::execution::ids::Digest>,
    pub lineage_generation: Option<u32>,
    pub lease_ms: u32,
    pub docket: String,
}

/// Outcome of a successful `prepare_git_m4`.
struct PreparedOutcome {
    cwd: PathBuf,
    head: GitOid,
    tree: Option<crate::execution::ids::Digest>,
    generation: Option<u32>,
}

/// Why each attempt with a folder under `ws/` keeps it, as read now.
#[derive(Default)]
struct Names {
    /// A reservation held, preparing or launched.
    live: HashSet<AttemptRef>,
    /// Reserved by this journal for a Git workspace, ever: what it may
    /// have made.
    ours: HashSet<AttemptRef>,
    /// Reserved as a `:blind:` clone (standalone git repo under `ws/`).
    blind: HashSet<AttemptRef>,
    /// Ended, with a pane of its own that may still be open.
    panes: HashSet<AttemptRef>,
    kept: BTreeMap<AttemptRef, Keep>,
}

impl Names {
    fn in_use(&self, a: AttemptRef) -> bool {
        self.live.contains(&a) || self.panes.contains(&a)
    }
}

impl Worker {
    fn storage_root(&self) -> Option<PathBuf> {
        if let Some(root) = &self.settings.workspace_root {
            return Some(root.clone());
        }
        self.journal(|j| Ok(j.path().parent().map(|d| d.to_path_buf()))).ok().flatten()
    }

    /// `<WH_STATE>/worker/ws` (or `<workspace_root>/ws` in sandbox mode).
    /// Empty when the root isn't known, which nothing uses (fails closed).
    pub fn ws_root(&self) -> PathBuf {
        self.storage_root().map(|d| d.join(WS)).unwrap_or_default()
    }

    /// `<WH_STATE>/worker/lineages` (or `<workspace_root>/lineages`): writable lineage worktrees by generation.
    pub fn lineages_root(&self) -> PathBuf {
        self.storage_root().map(|d| d.join(LINEAGES)).unwrap_or_default()
    }

    /// Encode a lineage name for a single path segment (`/` -> `%2F`, `%` -> `%25`)
    /// so lineage paths never nest.
    pub fn encode_lineage_segment(lineage: &str) -> String {
        lineage.replace('%', "%25").replace('/', "%2F")
    }

    /// `<WH_STATE>/worker/lineages/<encoded-lineage>/<generation>`.
    /// Exported for `worker::checks`.
    pub fn lineage_dir(&self, lineage: &str, generation: u32) -> PathBuf {
        self.lineages_root().join(Self::encode_lineage_segment(lineage)).join(generation.to_string())
    }

    /// `<WH_STATE>/worker/bundle-cache/<owner>/<name>.git`: bare repo cache for full bundles.
    pub fn bundle_cache_dir(&self, repo: &str) -> PathBuf {
        self.storage_root().map(|d| d.join(BUNDLE_CACHE).join(format!("{repo}.git"))).unwrap_or_default()
    }

    /// Read persisted workspace metadata for `(control, attempt)`.
    pub fn workspace_meta(&self, control: ControlId, a: AttemptRef) -> Option<AttemptWorkspaceMeta> {
        let raw = self.journal(|j| j.meta(&meta_key(control, a))).ok().flatten()?;
        serde_json::from_str(&raw).ok()
    }

    /// Save per-attempt workspace metadata in `wj_meta`.
    pub(super) fn save_workspace_meta(&self, control: ControlId, a: AttemptRef, meta: &AttemptWorkspaceMeta) -> Result<()> {
        let raw = serde_json::to_string(meta)?;
        self.journal(|j| j.set_meta(&meta_key(control, a), &raw))
    }

    /// All persisted per-attempt workspace metadata entries (`wsmeta.<control>.<run>.<n>`).
    pub(super) fn all_workspace_metas(&self) -> Result<Vec<(ControlId, AttemptRef, AttemptWorkspaceMeta)>> {
        let rows = self.journal(|j| j.metas(META_PREFIX))?;
        let mut out = Vec::new();
        for (k, v) in rows {
            let Some(rest) = k.strip_prefix(META_PREFIX) else { continue };
            let mut parts = rest.splitn(3, '.');
            let (Some(c_s), Some(r_s), Some(n_s)) = (parts.next(), parts.next(), parts.next()) else { continue };
            let (Ok(cid), Ok(rid), Ok(n), Ok(meta)) =
                (crate::execution::ids::Id128::parse(c_s), crate::execution::ids::RunId::parse(r_s), n_s.parse::<u32>(), serde_json::from_str::<AttemptWorkspaceMeta>(&v))
            else {
                continue;
            };
            out.push((ControlId(cid), AttemptRef { run: rid, n }, meta));
        }
        Ok(out)
    }

    /// The folder an attempt's isolated or blind workspace is made in.
    pub fn ws_path(&self, a: AttemptRef) -> PathBuf {
        self.ws_root().join(a.to_string())
    }

    /// `ws/`'s real path, if it's the worker's own: a folder (never a
    /// link) right in the worker's state folder. `Ok(None)`: there's none
    /// yet, and `create` is false. `Err`: it's not one to use, and why.
    fn checked_root(&self, create: bool) -> std::result::Result<Option<PathBuf>, String> {
        let root = self.ws_root();
        let Some(state) = root.parent().filter(|p| root.is_absolute() && !p.as_os_str().is_empty()) else {
            return Err("the worker's state folder isn't known".into());
        };
        match std::fs::symlink_metadata(&root) {
            Ok(m) if m.file_type().is_symlink() => return Err(format!("{} is a link: the worker keeps its worktrees in a folder of its own there", root.display())),
            Ok(m) if !m.is_dir() => return Err(format!("{} isn't a folder", root.display())),
            Ok(_) => {}
            Err(_) if create => std::fs::create_dir_all(&root).map_err(|e| format!("making {}: {e}", root.display()))?,
            Err(_) => return Ok(None),
        }
        let (canon, state) = (std::fs::canonicalize(&root).map_err(|e| e.to_string())?, std::fs::canonicalize(state).map_err(|e| e.to_string())?);
        if canon.parent() != Some(state.as_path()) {
            return Err(format!("{} lies outside the worker's state folder", root.display()));
        }
        Ok(Some(canon))
    }

    /// The clones it can prepare from, by repo: legacy Build/Review config (when
    /// enabled), test overrides, plus decoupled worker `checkouts` (from `worker.json`
    /// or pushed by the control plane via `config.v1`). Worker `checkouts` work even
    /// when local Review/Build configs are absent or disabled.
    /// Blocking: run it off the async threads.
    fn clones(&self) -> BTreeMap<String, PathBuf> {
        let mut out = match &self.settings.workspace.clones {
            Some(c) => c.clone(),
            None if self.settings.repos.is_some() => configured_clones(),
            None => BTreeMap::new(),
        };
        for (repo, path) in self.effective_checkouts() {
            if path.is_dir() {
                out.insert(repo, path);
            }
        }
        out
    }

    async fn clones_now(&self) -> BTreeMap<String, PathBuf> {
        let w = self.clone();
        tokio::task::spawn_blocking(move || w.clones()).await.unwrap_or_default()
    }

    /// The configured clones' checkouts and this worker's bundle-cache repos,
    /// by their common git dir: the only repos whose worktrees it ever removes.
    async fn commons_now(&self) -> BTreeMap<PathBuf, PathBuf> {
        let mut out: BTreeMap<PathBuf, PathBuf> = self.clones_now().await.into_values().filter_map(|c| Some((common_dir_of(&c)?, c))).collect();
        if let Some(cache_root) = self.journal(|j| Ok(j.path().parent().map(|d| d.join(BUNDLE_CACHE)))).ok().flatten()
            && cache_root.is_dir()
        {
            collect_bare_repos(&cache_root, &mut out);
        }
        out
    }

    async fn git(&self) -> Git {
        Git { program: self.settings.workspace.git.clone(), path: self.path_env().await, env: self.settings.workspace.env.clone() }
    }

    /// Wake [`run`] to look for worktrees whose attempt ended.
    pub fn release_soon(&self) {
        WAKE.notify_waiters();
    }

    /// Note an end that keeps its worktree (`retained`, or M4's `kept`) for
    /// `control`'s own isolated attempt; `released` notes nothing, nor does
    /// another control plane's word. Before the end's own journal write, so
    /// a look never sees the end without it.
    pub(super) fn keep_workspace(&self, control: ControlId, a: AttemptRef, d: Option<WorkspaceDisposition>, at: &str) -> Result<()> {
        match d {
            Some(d @ (WorkspaceDisposition::Retained | WorkspaceDisposition::Kept)) if self.isolated_git(control, a) => {
                let v = serde_json::to_string(&Keep { disposition: d, at: at.to_string() })?;
                self.journal(|j| j.set_meta(&keep_key(a), &v))
            }
            _ => Ok(()),
        }
    }

    /// What an attempt's end does with its workspace, for the receipt or
    /// `Stopped` that says it: an isolated or blind Git workspace is `released`
    /// (it goes once nothing uses it); a folder or writable lineage is `kept`.
    pub fn end_disposition(&self, control: ControlId, a: AttemptRef) -> WorkspaceDisposition {
        if self.ephemeral_git(control, a) { WorkspaceDisposition::Released } else { WorkspaceDisposition::Kept }
    }

    /// Whether `control`'s attempt has an isolated or blind Git workspace
    /// under `ws/` (`:isolated:<attempt>` or `:blind:<attempt>`).
    pub fn ephemeral_git(&self, control: ControlId, a: AttemptRef) -> bool {
        let key = self.read(|t| Ok(t.reservation_of(control, a)?.and_then(|r| r.workspace))).ok().flatten();
        key.is_some_and(|k| k.0.starts_with("git:") && (k.0.ends_with(&format!(":isolated:{a}")) || k.0.ends_with(&format!(":blind:{a}"))))
    }

    /// Whether `control`'s attempt has an isolated Git worktree of this
    /// worker's own: its reservation's key is `git:<repo>:isolated:<attempt>`,
    /// which the Offer checked against the spec (`key_fits`).
    pub fn isolated_git(&self, control: ControlId, a: AttemptRef) -> bool {
        self.ephemeral_git(control, a)
    }

    /// Whether `control`'s attempt is on a writable lineage (`git:<repo>:writable:<lineage>`).
    pub fn writable_git(&self, control: ControlId, a: AttemptRef) -> bool {
        let key = self.read(|t| Ok(t.reservation_of(control, a)?.and_then(|r| r.workspace))).ok().flatten();
        key.is_some_and(|k| k.0.starts_with("git:") && k.0.contains(":writable:"))
    }

    /// The folder an Activate's `Launch` runs its agent in. A folder's is
    /// the Launch's own (its Prepare checked it). A Git workspace's is this
    /// worker's own path for it, never one the control plane names:
    /// an empty `cwd` (the control plane doesn't know it) or that path is it;
    /// any other is `None`, refused.
    pub(super) fn launch_cwd(&self, control: ControlId, a: AttemptRef, asked: &str) -> Option<String> {
        if let Some(meta) = self.workspace_meta(control, a) {
            return (asked.is_empty() || asked == meta.cwd).then_some(meta.cwd);
        }
        if !self.ephemeral_git(control, a) && !self.writable_git(control, a) {
            return Some(asked.to_string());
        }
        let own = self.ws_path(a).to_string_lossy().into_owned();
        (asked.is_empty() || asked == own).then_some(own)
    }

    /// Materialize `Prepare.inputs` into `<cwd>/.tmp/inputs/<purpose>/<name>`
    /// when `inputs.v1` was negotiated, else `<worker_state>/runs/<run>/<name>`.
    pub(super) async fn materialize_inputs(&self, control: ControlId, a: AttemptRef, cwd: &Path, inputs: &[crate::execution::wire::InputRef]) -> std::result::Result<(), Refusal> {
        if inputs.is_empty() {
            return Ok(());
        }
        let v1 = self.control_supports(control, "inputs.v1");
        let run_dir = self.journal(|j| Ok(j.path().parent().map(|d| d.join("runs").join(a.run.hex())))).ok().flatten().unwrap_or_else(|| cwd.to_path_buf());
        if !v1 {
            std::fs::create_dir_all(&run_dir).map_err(|e| Refusal::new(ReasonCode::PrepareFailed, false, format!("creating {}: {e}", run_dir.display())))?;
        }
        let root_path = if v1 { cwd } else { run_dir.as_path() };
        let fs_root = super::safe_fs::Root::open(root_path).map_err(|e| Refusal::new(ReasonCode::PrepareFailed, false, format!("opening {}: {e}", root_path.display())))?;
        let mut fetched: HashMap<crate::execution::ids::Digest, Vec<u8>> = HashMap::new();
        for inp in inputs {
            let bytes = match fetched.get(&inp.digest) {
                Some(cached) => cached,
                None => {
                    let b =
                        self.get_blob(control, a, &inp.digest).await.map_err(|e| Refusal::new(ReasonCode::PrepareFailed, false, format!("fetching input {}: {e:#}", inp.name)))?;
                    if crate::execution::ids::Digest::of(&b) != inp.digest {
                        return Err(Refusal::new(ReasonCode::PrepareFailed, false, format!("input {} failed size or digest check", inp.name)));
                    }
                    fetched.entry(inp.digest.clone()).or_insert(b)
                }
            };
            if bytes.len() as u64 != inp.bytes {
                return Err(Refusal::new(ReasonCode::PrepareFailed, false, format!("input {} failed size or digest check", inp.name)));
            }
            let rel_s = if v1 { format!(".tmp/inputs/{}/{}", inp.purpose, inp.name) } else { inp.name.clone() };
            fs_root.write_file(&rel_s, bytes, 0o644, true).map_err(|e| match e {
                super::safe_fs::SafeFsError::InvalidPath(d)
                | super::safe_fs::SafeFsError::NameTooLong(d)
                | super::safe_fs::SafeFsError::TooDeep(d)
                | super::safe_fs::SafeFsError::SymlinkParent(d)
                | super::safe_fs::SafeFsError::NotADirectory(d)
                | super::safe_fs::SafeFsError::SymlinkLeaf(d)
                | super::safe_fs::SafeFsError::IsDirectory(d)
                | super::safe_fs::SafeFsError::EscapesRoot(d) => Refusal::new(ReasonCode::InvalidInput, true, d),
                other => Refusal::new(ReasonCode::PrepareFailed, false, format!("writing {rel_s}: {other}")),
            })?;
        }
        Ok(())
    }

    /// Release exactly one generation's worktree for `lineage` (`Command::ReleaseLineage`).
    /// Newer or older generations are never touched.
    pub(super) async fn release_lineage(&self, lineage: &str, generation: u32) -> Result<bool> {
        if !valid_lineage(lineage) {
            return Ok(false);
        }
        let dir = self.lineage_dir(lineage, generation);
        if std::fs::symlink_metadata(&dir).is_err() {
            return Ok(false);
        }
        let git = self.git().await;
        let commons = self.commons_now().await;
        let found = inspect(&dir, &commons, false);
        let removed = match found {
            Found::Ours { checkout, admin } => {
                if let Some(common) = common_dir_of(&checkout) {
                    let lock = clone_lock(&common);
                    let _held = lock.lock().await;
                    remove_found(&git, &dir, Found::Ours { checkout, admin }).await
                } else {
                    tokio::fs::remove_dir_all(&dir).await.is_ok()
                }
            }
            Found::Link => tokio::fs::remove_file(&dir).await.is_ok(),
            _ => tokio::fs::remove_dir_all(&dir).await.is_ok(),
        };
        // Clean up empty parent `<lineages>/<lineage>` directory if no generations remain.
        if let Some(parent) = dir.parent() {
            let _ = std::fs::remove_dir(parent);
        }
        Ok(removed)
    }

    /// Apply `Command::Refresh`: fetch `r.head` from `r.source`
    /// into `r.git_ref` (`refs/wh/round-head`) in the attempt's workspace without
    /// touching its working tree, then journal `EventBody::Refreshed { head }`
    /// when `refresh.v1` was negotiated.
    pub(super) async fn refresh_workspace(&self, control: ControlId, r: &crate::execution::wire::Refresh) -> Result<()> {
        if !r.git_ref.starts_with("refs/wh/") || r.git_ref.contains("..") || r.git_ref.chars().any(char::is_whitespace) {
            anyhow::bail!("unsafe refresh git_ref {:?}", r.git_ref);
        }
        let cwd = self.workspace_meta(control, r.attempt).map(|m| PathBuf::from(m.cwd)).unwrap_or_else(|| self.ws_path(r.attempt));
        if !cwd.is_dir() {
            anyhow::bail!("attempt {} has no workspace at {}", r.attempt, cwd.display());
        }
        let git = self.git().await;
        match &r.source {
            CodeSource::LocalClone { repo } => {
                let clones = self.clones_now().await;
                let clone = clones.get(repo).filter(|c| c.is_dir()).cloned().ok_or_else(|| anyhow::anyhow!("no local clone for {repo}"))?;
                let common = common_dir_of(&clone).ok_or_else(|| anyhow::anyhow!("{} isn't a git clone", clone.display()))?;
                let lock = clone_lock(&common);
                let _held = lock.lock().await;
                if !git.has_commit(&clone, r.head.as_str()).await {
                    let g_ssh = git.clone().batch_ssh(&clone).await;
                    g_ssh
                        .quiet(&clone, &["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", "--recurse-submodules=no", "origin", r.head.as_str()], FETCH_TIMEOUT)
                        .await
                        .map_err(|e| anyhow::anyhow!("fetching {} for refresh: {}", r.head, e.text()))?;
                }
                let clone_str = clone.to_string_lossy().into_owned();
                let refspec = format!("{}:{}", r.head, r.git_ref);
                git.quiet(&cwd, &["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", &clone_str, &refspec], GIT_TIMEOUT)
                    .await
                    .map_err(|e| anyhow::anyhow!("refresh fetch from local clone: {}", e.text()))?;
            }
            CodeSource::Bundle { digest, bytes, refs, .. } => {
                let raw = self.get_blob(control, r.attempt, digest).await?;
                anyhow::ensure!(raw.len() as u64 == *bytes && crate::execution::ids::Digest::of(&raw) == *digest, "refresh bundle digest/size mismatch");
                let tmp = std::env::temp_dir().join(format!("wh-refresh-{}-{}.bundle", r.attempt, super::journal::random_id().short()));
                std::fs::write(&tmp, &raw)?;
                let tmp_s = tmp.to_string_lossy().into_owned();
                let src_ref = refs.keys().next().map(String::as_str).unwrap_or("HEAD");
                let refspec = format!("+{src_ref}:{}", r.git_ref);
                let res = git.quiet(&cwd, &["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", &tmp_s, &refspec], GIT_TIMEOUT).await;
                let _ = std::fs::remove_file(&tmp);
                res.map_err(|e| anyhow::anyhow!("refresh fetch from bundle: {}", e.text()))?;
            }
        }
        let got = git.run(&cwd, &["rev-parse", &r.git_ref], GIT_TIMEOUT).await.map_err(|e| anyhow::anyhow!("verifying refreshed ref: {}", e.text()))?;
        anyhow::ensure!(got.trim() == r.head.as_str(), "refreshed {} is {}, expected {}", r.git_ref, got.trim(), r.head);
        if self.control_supports(control, "refresh.v1") {
            self.tx(|t| t.event(control, &Stream::Attempt { attempt: r.attempt }, Lane::Run, &EventBody::Refreshed { head: r.head.clone() }))?;
            self.events.notify_waiters();
        }
        Ok(())
    }

    /// Whether a prepare is making the attempt's worktree now.
    pub(super) fn making_now(&self, a: AttemptRef) -> bool {
        making().contains(&a)
    }

    // ---- Prepare ------------------------------------------------------------------

    /// A Git Prepare's work, as a task of its own (a fetch, bundle download, or
    /// checkpoint restore can take minutes; commands after it, a Cancel included,
    /// don't wait on it). `check` passed already, and the reservation is held.
    pub(super) fn start_prepare(&self, req: GitPrepareReq) {
        let w = self.clone();
        let making = Making::new(req.attempt);
        tokio::spawn(async move {
            let _making = making;
            let outcome = w.prepare_git_m4(&req).await;
            if let Err(e) = w.prepared_git_m4(&req, outcome).await {
                say!("worker: {}'s workspace: {e:#}", req.attempt);
            }
        });
    }

    /// Prepare `isolated`, `blind`, or `writable` Git workspace from `LocalClone`
    /// or `Bundle`, optionally restoring a checkpoint and materializing `inputs`.
    async fn prepare_git_m4(&self, req: &GitPrepareReq) -> std::result::Result<PreparedOutcome, Refusal> {
        let (control, offer, a, repo, head, mode, lease_ms) = (req.control, req.offer, req.attempt, req.repo.as_str(), &req.head, req.mode, req.lease_ms);
        match (mode, &req.source, &req.checkpoint) {
            // M3 fast path: isolated from LocalClone with no checkpoint.
            (IsolationMode::Isolated, Some(CodeSource::LocalClone { .. }), None) => {
                let path = self.ws_path(a);
                self.prepare_git(control, offer, a, repo, head, &path, lease_ms).await?;
                self.materialize_inputs(control, a, &path, &req.inputs).await?;
                Ok(PreparedOutcome { cwd: path, head: head.clone(), tree: None, generation: None })
            }
            // M4 blind from LocalClone: its own `git clone --shared`, no shared worktree list.
            (IsolationMode::Blind, Some(CodeSource::LocalClone { .. }), None) => {
                let path = self.ws_path(a);
                self.prepare_blind_local(control, offer, a, repo, head, &path, lease_ms).await?;
                self.materialize_inputs(control, a, &path, &req.inputs).await?;
                Ok(PreparedOutcome { cwd: path, head: head.clone(), tree: None, generation: None })
            }
            // M4 isolated or blind from Bundle.
            (IsolationMode::Isolated | IsolationMode::Blind, Some(CodeSource::Bundle { digest, bytes, refs, base }), None) => {
                let path = self.ws_path(a);
                self.prepare_from_bundle(control, offer, a, repo, head, mode, digest, *bytes, refs, base.as_ref(), &path, lease_ms, false).await?;
                self.materialize_inputs(control, a, &path, &req.inputs).await?;
                Ok(PreparedOutcome { cwd: path, head: head.clone(), tree: None, generation: None })
            }
            // M4 writable lineage: restore from checkpoint (`moving`), or reuse/create live worktree.
            (IsolationMode::Writable, source, checkpoint) => {
                let lin = req.lineage.clone().unwrap_or_else(|| a.run.hex());
                if !valid_lineage(&lin) {
                    return Err(Refusal::new(ReasonCode::InvalidInput, true, format!("invalid lineage {lin:?}")));
                }
                if let Some(cp_d) = checkpoint { self.prepare_writable_restore(req, &lin, cp_d).await } else { self.prepare_writable_live(req, &lin, source.as_ref()).await }
            }
            _ => Err(Refusal::new(ReasonCode::UnsupportedMode, true, format!("unsupported workspace prepare combination for {}", word(&mode)))),
        }
    }

    /// Prepare a `blind` workspace as its own `git clone --shared`.
    #[allow(clippy::too_many_arguments)]
    async fn prepare_blind_local(
        &self,
        control: ControlId,
        offer: OfferId,
        a: AttemptRef,
        repo: &str,
        head: &GitOid,
        path: &Path,
        lease_ms: u32,
    ) -> std::result::Result<(), Refusal> {
        let root = match self.checked_root(true) {
            Ok(Some(r)) => r,
            Ok(None) => return Err(Refusal::new(ReasonCode::PrepareFailed, false, "the worker's ws folder couldn't be made")),
            Err(why) => return Err(Refusal::new(ReasonCode::PrepareFailed, true, why)),
        };
        let clones = self.clones_now().await;
        let Some(clone) = clones.get(repo).filter(|c| c.is_dir()).cloned() else {
            return Err(Refusal::new(ReasonCode::NoSource, true, format!("{repo} has no clone configured on this Mac")));
        };
        let Some(common) = common_dir_of(&clone) else {
            return Err(Refusal::new(ReasonCode::NoSource, true, format!("the clone for {repo} at {} isn't a Git checkout", clone.display())));
        };
        let git = self.git().await;
        let lock = clone_lock(&common);
        let _held = lock.lock().await;
        if let Err(e) = git.run(&clone, &["--version"], GIT_TIMEOUT).await {
            return Err(Refusal::new(ReasonCode::MissingTool, true, format!("git isn't available here: {}", e.text())));
        }
        let origin = git.run(&clone, &["remote", "get-url", "origin"], GIT_TIMEOUT).await.map(|s| s.trim().to_string());
        let origin = match origin {
            Ok(url) if url_names_repo(&url, repo) => url,
            Ok(url) => return Err(Refusal::new(ReasonCode::NoSource, true, format!("clone origin {} isn't {repo}", crate::runtime::redact_secrets(&url)))),
            Err(e) => return Err(Refusal::new(ReasonCode::NoSource, true, format!("clone has no origin: {}", e.text()))),
        };
        if !self.preparing(control, offer, a, lease_ms).map_err(|e| Refusal::new(ReasonCode::PrepareFailed, false, format!("{e:#}")))? {
            return Err(Refusal::new(ReasonCode::OfferExpired, false, "the reservation ended before preparing began"));
        }
        let git = git.batch_ssh(&clone).await;
        if !git.has_commit(&clone, head.as_str()).await {
            let fetch = ["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", "--recurse-submodules=no", "origin", head.as_str()];
            match git.quiet(&clone, &fetch, FETCH_TIMEOUT).await {
                Ok(_) => {}
                Err(e) if e.locked() => return Err(Refusal::new(ReasonCode::WorkspaceLocked, false, format!("clone locked: {}", e.text()))),
                Err(e) => return Err(Refusal::new(ReasonCode::RevisionUnavailable, false, format!("{head} couldn't be fetched: {}", e.text()))),
            }
        }
        super::link::refresh_disk(root.clone()).await;
        let free = super::link::disk_free_mb(&root);
        let min_disk = self.effective_min_disk_mb();
        if free > 0 && free < min_disk {
            return Err(Refusal::new(ReasonCode::DiskLow, false, format!("{free} MiB free, below {min_disk} MiB")));
        }
        if std::fs::symlink_metadata(path).is_ok() {
            let _ = tokio::fs::remove_dir_all(path).await;
        }
        let clone_s = clone.to_string_lossy().into_owned();
        let dest_s = path.to_string_lossy().into_owned();
        if let Err(e) = git.quiet(&clone, &["-c", "core.hooksPath=/dev/null", "clone", "--shared", "--no-checkout", "--quiet", &clone_s, &dest_s], GIT_TIMEOUT).await {
            let _ = tokio::fs::remove_dir_all(path).await;
            return Err(Refusal::new(ReasonCode::PrepareFailed, false, format!("git clone --shared failed: {}", e.text())));
        }
        if let Err(e) = git.quiet(path, &["-c", "core.hooksPath=/dev/null", "-c", "advice.detachedHead=false", "checkout", "--quiet", "--detach", head.as_str()], GIT_TIMEOUT).await
        {
            let _ = tokio::fs::remove_dir_all(path).await;
            return Err(Refusal::new(ReasonCode::PrepareFailed, false, format!("checkout {head} failed: {}", e.text())));
        }
        let config = match self.submodules(&git, &origin, path, head).await {
            Ok(c) => c,
            Err(r) => {
                let _ = tokio::fs::remove_dir_all(path).await;
                return Err(r);
            }
        };
        let status: Vec<&str> = config.iter().map(String::as_str).chain(["status", "--porcelain=v1", "--untracked-files=all", "--ignore-submodules=none"]).collect();
        match git.run(path, &status, GIT_TIMEOUT).await {
            Ok(s) if s.trim().is_empty() => {}
            Ok(s) => {
                let _ = tokio::fs::remove_dir_all(path).await;
                return Err(Refusal::new(ReasonCode::PrepareFailed, true, format!("{head} didn't check out clean: {}", s.trim())));
            }
            Err(e) => {
                let _ = tokio::fs::remove_dir_all(path).await;
                return Err(Refusal::new(ReasonCode::PrepareFailed, false, e.text()));
            }
        }
        match git.run(path, &["rev-parse", "HEAD"], GIT_TIMEOUT).await {
            Ok(h) if h.trim() == head.as_str() => Ok(()),
            Ok(h) => {
                let _ = tokio::fs::remove_dir_all(path).await;
                Err(Refusal::new(ReasonCode::PrepareFailed, false, format!("blind clone at {}, not {head}", h.trim())))
            }
            Err(e) => {
                let _ = tokio::fs::remove_dir_all(path).await;
                Err(Refusal::new(ReasonCode::PrepareFailed, false, e.text()))
            }
        }
    }

    /// Prepare an `isolated`, `blind`, or `writable` worktree from a `CodeSource::Bundle`.
    /// When `already_preparing` is true, `Preparing` was already emitted by the caller.
    #[allow(clippy::too_many_arguments)]
    async fn prepare_from_bundle(
        &self,
        control: ControlId,
        offer: OfferId,
        a: AttemptRef,
        repo: &str,
        head: &GitOid,
        mode: IsolationMode,
        digest: &crate::execution::ids::Digest,
        expected_bytes: u64,
        refs: &BTreeMap<String, GitOid>,
        base: Option<&GitOid>,
        path: &Path,
        lease_ms: u32,
        already_preparing: bool,
    ) -> std::result::Result<(), Refusal> {
        if mode != IsolationMode::Writable {
            match self.checked_root(true) {
                Ok(Some(_)) => {}
                Ok(None) => return Err(Refusal::new(ReasonCode::PrepareFailed, false, "the worker's ws folder couldn't be made")),
                Err(why) => return Err(Refusal::new(ReasonCode::PrepareFailed, true, why)),
            }
        }
        if !already_preparing && !self.preparing(control, offer, a, lease_ms).map_err(|e| Refusal::new(ReasonCode::PrepareFailed, false, format!("{e:#}")))? {
            return Err(Refusal::new(ReasonCode::OfferExpired, false, "the reservation ended before preparing began"));
        }
        let fail_bundle = |msg: String| {
            let reason = if already_preparing { ReasonCode::CheckpointIncomplete } else { ReasonCode::BundleBad };
            Refusal::new(reason, true, msg)
        };
        let bundle_bytes = self.get_blob(control, a, digest).await.map_err(|e| fail_bundle(format!("fetching bundle {digest}: {e:#}")))?;
        if bundle_bytes.len() as u64 != expected_bytes || crate::execution::ids::Digest::of(&bundle_bytes) != *digest {
            return Err(fail_bundle(format!("bundle {digest} failed size or digest verification")));
        }
        let tmp_bundle = std::env::temp_dir().join(format!("wh-wbundle-{}-{}.bundle", a, super::journal::random_id().short()));
        std::fs::write(&tmp_bundle, &bundle_bytes).map_err(|e| Refusal::new(ReasonCode::PrepareFailed, false, e.to_string()))?;
        let tmp_s = tmp_bundle.to_string_lossy().into_owned();
        let git = self.git().await;
        let res = self.apply_bundle_to_workspace(&git, repo, head, mode, &tmp_s, refs, base, path, already_preparing).await;
        let _ = std::fs::remove_file(&tmp_bundle);
        res
    }

    #[allow(clippy::too_many_arguments)]
    async fn apply_bundle_to_workspace(
        &self,
        git: &Git,
        repo: &str,
        head: &GitOid,
        mode: IsolationMode,
        bundle_file: &str,
        refs: &BTreeMap<String, GitOid>,
        base: Option<&GitOid>,
        path: &Path,
        is_restore: bool,
    ) -> std::result::Result<(), Refusal> {
        let src_ref = refs.keys().next().map(String::as_str).unwrap_or("HEAD");
        let dest_s = path.to_string_lossy().into_owned();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| Refusal::new(ReasonCode::PrepareFailed, false, e.to_string()))?;
        }
        if std::fs::symlink_metadata(path).is_ok() {
            let _ = tokio::fs::remove_dir_all(path).await;
        }
        if let Some(base_oid) = base {
            // Thin bundle: find a local repo (configured clone or bundle cache) that has `base_oid`.
            let clones = self.clones_now().await;
            let cache = self.bundle_cache_dir(repo);
            let mut target_repo = None;
            if let Some(c) = clones.get(repo).filter(|c| c.is_dir())
                && git.has_commit(c, base_oid.as_str()).await
            {
                target_repo = Some(c.clone());
            } else if cache.is_dir() && git.has_commit(&cache, base_oid.as_str()).await {
                target_repo = Some(cache.clone());
            }
            let Some(repo_dir) = target_repo else {
                return Err(Refusal::new(ReasonCode::RevisionUnavailable, false, format!("thin bundle prerequisite {base_oid} is not in any local clone for {repo}")));
            };
            let lock_key = common_dir_of(&repo_dir).unwrap_or_else(|| repo_dir.clone());
            let lock = clone_lock(&lock_key);
            let _held = lock.lock().await;
            // Verify bundle against this repo, then fetch into a scratch ref under `refs/wh/bundles/`.
            if let Err(e) = git.run(&repo_dir, &["bundle", "verify", bundle_file], GIT_TIMEOUT).await {
                let why = e.text();
                let reason = if why.contains("requires") || why.contains("does not have") {
                    ReasonCode::RevisionUnavailable
                } else if is_restore {
                    ReasonCode::CheckpointIncomplete
                } else {
                    ReasonCode::BundleBad
                };
                return Err(Refusal::new(reason, reason != ReasonCode::RevisionUnavailable, format!("bundle verify failed: {why}")));
            }
            let target_ref = format!("refs/wh/bundles/{}", super::journal::random_id().short());
            let refspec = format!("+{src_ref}:{target_ref}");
            if let Err(e) = git.quiet(&repo_dir, &["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", bundle_file, &refspec], GIT_TIMEOUT).await {
                let reason = if is_restore { ReasonCode::CheckpointIncomplete } else { ReasonCode::BundleBad };
                return Err(Refusal::new(reason, true, format!("bundle fetch failed: {}", e.text())));
            }
            let _ = git.run(&repo_dir, &["update-ref", "-d", &target_ref], GIT_TIMEOUT).await;
            if !git.has_commit(&repo_dir, head.as_str()).await {
                let reason = if is_restore { ReasonCode::CheckpointIncomplete } else { ReasonCode::BundleBad };
                return Err(Refusal::new(reason, true, format!("bundle did not provide commit {head}")));
            }
            if mode == IsolationMode::Blind {
                let repo_s = repo_dir.to_string_lossy().into_owned();
                git.quiet(&repo_dir, &["-c", "core.hooksPath=/dev/null", "clone", "--shared", "--no-checkout", "--quiet", &repo_s, &dest_s], GIT_TIMEOUT)
                    .await
                    .map_err(|e| Refusal::new(ReasonCode::PrepareFailed, false, format!("blind clone from repo failed: {}", e.text())))?;
                let checkout_git = if is_restore { git.clone().skip_lfs_smudge() } else { git.clone() };
                let checkout_args: Vec<&str> = if is_restore {
                    vec![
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
                        "checkout",
                        "--quiet",
                        "--detach",
                        head.as_str(),
                    ]
                } else {
                    vec!["-c", "core.hooksPath=/dev/null", "-c", "advice.detachedHead=false", "checkout", "--quiet", "--detach", head.as_str()]
                };
                checkout_git
                    .quiet(path, &checkout_args, GIT_TIMEOUT)
                    .await
                    .map_err(|e| Refusal::new(ReasonCode::PrepareFailed, false, format!("checkout {head} failed: {}", e.text())))?;
            } else {
                let checkout_git = if is_restore { git.clone().skip_lfs_smudge() } else { git.clone() };
                let add_args: Vec<&str> = if is_restore {
                    vec![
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
                        &dest_s,
                        head.as_str(),
                    ]
                } else {
                    vec!["-c", "core.hooksPath=/dev/null", "-c", "advice.detachedHead=false", "worktree", "add", "--quiet", "--detach", &dest_s, head.as_str()]
                };
                checkout_git
                    .quiet(&repo_dir, &add_args, GIT_TIMEOUT)
                    .await
                    .map_err(|e| Refusal::new(ReasonCode::PrepareFailed, false, format!("worktree add failed: {}", e.text())))?;
            }
        } else {
            // Full bundle: works on an empty worker with no local clone,
            // whatever custom ref name (`refs/wh/head`, `refs/heads/wh/D-40`, etc.) the bundle carries.
            let bad_reason = if is_restore { ReasonCode::CheckpointIncomplete } else { ReasonCode::BundleBad };
            if mode == IsolationMode::Blind {
                std::fs::create_dir_all(path).map_err(|e| Refusal::new(ReasonCode::PrepareFailed, false, e.to_string()))?;
                git.quiet(path, &["init", "--quiet"], GIT_TIMEOUT).await.map_err(|e| Refusal::new(ReasonCode::PrepareFailed, false, format!("git init failed: {}", e.text())))?;
                let target_ref = format!("refs/wh/bundles/{}", super::journal::random_id().short());
                let refspec = format!("+{src_ref}:{target_ref}");
                git.quiet(path, &["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", bundle_file, &refspec], GIT_TIMEOUT)
                    .await
                    .map_err(|e| Refusal::new(bad_reason, true, format!("bundle fetch failed: {}", e.text())))?;
                let _ = git.run(path, &["update-ref", "-d", &target_ref], GIT_TIMEOUT).await;
                let checkout_git = if is_restore { git.clone().skip_lfs_smudge() } else { git.clone() };
                let checkout_args: Vec<&str> = if is_restore {
                    vec![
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
                        "checkout",
                        "--quiet",
                        "--detach",
                        head.as_str(),
                    ]
                } else {
                    vec!["-c", "core.hooksPath=/dev/null", "-c", "advice.detachedHead=false", "checkout", "--quiet", "--detach", head.as_str()]
                };
                checkout_git.quiet(path, &checkout_args, GIT_TIMEOUT).await.map_err(|e| Refusal::new(bad_reason, true, format!("checkout {head} failed: {}", e.text())))?;
            } else {
                let cache = self.bundle_cache_dir(repo);
                if let Some(p) = cache.parent() {
                    std::fs::create_dir_all(p).map_err(|e| Refusal::new(ReasonCode::PrepareFailed, false, e.to_string()))?;
                }
                let lock = clone_lock(&cache);
                let _held = lock.lock().await;
                let cache_s = cache.to_string_lossy().into_owned();
                if !cache.is_dir() {
                    let parent = cache.parent().unwrap_or_else(|| Path::new("/tmp"));
                    git.quiet(parent, &["init", "--bare", "--quiet", &cache_s], GIT_TIMEOUT)
                        .await
                        .map_err(|e| Refusal::new(ReasonCode::PrepareFailed, false, format!("init bundle cache failed: {}", e.text())))?;
                }
                let target_ref = format!("refs/wh/bundles/{}", super::journal::random_id().short());
                let refspec = format!("+{src_ref}:{target_ref}");
                git.quiet(&cache, &["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", bundle_file, &refspec], GIT_TIMEOUT)
                    .await
                    .map_err(|e| Refusal::new(bad_reason, true, format!("bundle fetch into cache failed: {}", e.text())))?;
                let _ = git.run(&cache, &["update-ref", "-d", &target_ref], GIT_TIMEOUT).await;
                if !git.has_commit(&cache, head.as_str()).await {
                    return Err(Refusal::new(bad_reason, true, format!("full bundle did not provide commit {head}")));
                }
                let checkout_git = if is_restore { git.clone().skip_lfs_smudge() } else { git.clone() };
                let add_args: Vec<&str> = if is_restore {
                    vec![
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
                        &dest_s,
                        head.as_str(),
                    ]
                } else {
                    vec!["-c", "core.hooksPath=/dev/null", "-c", "advice.detachedHead=false", "worktree", "add", "--quiet", "--detach", &dest_s, head.as_str()]
                };
                checkout_git
                    .quiet(&cache, &add_args, GIT_TIMEOUT)
                    .await
                    .map_err(|e| Refusal::new(ReasonCode::PrepareFailed, false, format!("worktree add from cache failed: {}", e.text())))?;
            }
        }
        match git.run(path, &["rev-parse", "HEAD"], GIT_TIMEOUT).await {
            Ok(h) if h.trim() == head.as_str() => Ok(()),
            Ok(h) => Err(Refusal::new(ReasonCode::PrepareFailed, false, format!("workspace HEAD is {}, expected {head}", h.trim()))),
            Err(e) => Err(Refusal::new(ReasonCode::PrepareFailed, false, e.text())),
        }
    }

    /// Prepare a `writable` lineage on its existing home worker (or first attempt):
    /// reuses `<lineages>/<lineage>/<gen>` if already present, else creates it at `head`.
    async fn prepare_writable_live(&self, req: &GitPrepareReq, lin: &str, source: Option<&CodeSource>) -> std::result::Result<PreparedOutcome, Refusal> {
        let generation: u32 = req.lineage_generation.or_else(|| self.journal(|j| j.meta(&lineage_gen_key(lin))).ok().flatten().and_then(|s| s.parse().ok())).unwrap_or(1);
        let path = self.lineage_dir(lin, generation);
        if path.is_dir() && path.join(".git").exists() {
            if !self.preparing(req.control, req.offer, req.attempt, req.lease_ms).map_err(|e| Refusal::new(ReasonCode::PrepareFailed, false, format!("{e:#}")))? {
                return Err(Refusal::new(ReasonCode::OfferExpired, false, "the reservation ended before preparing began"));
            }
            let git = self.git().await;
            let h = git.run(&path, &["rev-parse", "HEAD"], GIT_TIMEOUT).await.map_err(|e| Refusal::new(ReasonCode::PrepareFailed, false, e.text()))?;
            let head = GitOid::parse(h.trim()).map_err(|e| Refusal::new(ReasonCode::PrepareFailed, false, format!("invalid HEAD: {e}")))?;
            self.materialize_inputs(req.control, req.attempt, &path, &req.inputs).await?;
            return Ok(PreparedOutcome { cwd: path, head, tree: None, generation: Some(generation) });
        }
        match source {
            Some(CodeSource::LocalClone { .. }) => {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| Refusal::new(ReasonCode::PrepareFailed, false, e.to_string()))?;
                }
                self.prepare_git(req.control, req.offer, req.attempt, &req.repo, &req.head, &path, req.lease_ms).await?;
            }
            Some(CodeSource::Bundle { digest, bytes, refs, base }) => {
                self.prepare_from_bundle(
                    req.control,
                    req.offer,
                    req.attempt,
                    &req.repo,
                    &req.head,
                    IsolationMode::Writable,
                    digest,
                    *bytes,
                    refs,
                    base.as_ref(),
                    &path,
                    req.lease_ms,
                    false,
                )
                .await?;
            }
            None => return Err(Refusal::new(ReasonCode::NoSource, true, format!("no source and no existing lineage directory for {lin}"))),
        }
        let _ = self.journal(|j| j.set_meta(&lineage_gen_key(lin), &generation.to_string()));
        self.materialize_inputs(req.control, req.attempt, &path, &req.inputs).await?;
        Ok(PreparedOutcome { cwd: path, head: req.head.clone(), tree: None, generation: Some(generation) })
    }

    /// Restore a `moving` writable lineage from `Prepare.checkpoint`:
    /// downloads manifest, prepares clean worktree at `cp.tip` in `lineages/<lin>/<gen>`,
    /// downloads files tar, applies dirty changes and exclusions, verifies tree digest.
    async fn prepare_writable_restore(&self, req: &GitPrepareReq, lin: &str, cp_digest: &crate::execution::ids::Digest) -> std::result::Result<PreparedOutcome, Refusal> {
        if !self.preparing(req.control, req.offer, req.attempt, req.lease_ms).map_err(|e| Refusal::new(ReasonCode::PrepareFailed, false, format!("{e:#}")))? {
            return Err(Refusal::new(ReasonCode::OfferExpired, false, "the reservation ended before preparing began"));
        }
        let cp_bytes = self
            .get_blob(req.control, req.attempt, cp_digest)
            .await
            .map_err(|e| Refusal::new(ReasonCode::CheckpointIncomplete, true, format!("fetching checkpoint {cp_digest}: {e:#}")))?;
        let cp: crate::execution::workspace::Checkpoint =
            serde_json::from_slice(&cp_bytes).map_err(|e| Refusal::new(ReasonCode::CheckpointIncomplete, true, format!("decoding checkpoint {cp_digest}: {e}")))?;
        let generation = req.lineage_generation.unwrap_or(cp.generation + 1);
        let path = self.lineage_dir(lin, generation);

        // Prepare clean worktree at `cp.tip` from `req.source` (or checkpoint's own bundle).
        let prep_res = match &req.source {
            Some(CodeSource::Bundle { digest, bytes, refs, base }) => {
                self.prepare_from_bundle(
                    req.control,
                    req.offer,
                    req.attempt,
                    &req.repo,
                    &cp.tip,
                    IsolationMode::Writable,
                    digest,
                    *bytes,
                    refs,
                    base.as_ref(),
                    &path,
                    req.lease_ms,
                    true,
                )
                .await
            }
            Some(CodeSource::LocalClone { .. }) => {
                // LocalClone with Preparing already sent: use the checkpoint's bundle as thin/full.
                self.prepare_from_bundle(
                    req.control,
                    req.offer,
                    req.attempt,
                    &req.repo,
                    &cp.tip,
                    IsolationMode::Writable,
                    &cp.bundle.digest,
                    cp.bundle.bytes,
                    &cp.bundle.refs,
                    Some(&cp.bundle.base),
                    &path,
                    req.lease_ms,
                    true,
                )
                .await
            }
            None => Err(Refusal::new(ReasonCode::CheckpointIncomplete, true, "restore Prepare has no source bundle")),
        };
        if let Err(r) = prep_res {
            let _ = self.release_lineage(lin, generation).await;
            return Err(r);
        }

        // Download dirty files tar if present.
        let tar_bytes = match &cp.files {
            Some(fd) => {
                let b = self
                    .get_blob(req.control, req.attempt, fd)
                    .await
                    .map_err(|e| Refusal::new(ReasonCode::CheckpointIncomplete, true, format!("fetching checkpoint tar {fd}: {e:#}")))?;
                Some(b)
            }
            None => None,
        };

        // Apply tar, deletions, exclusions and verify recomputed tree digest.
        let tree = match super::checkpoint::apply_and_verify(&path, &cp, tar_bytes.as_deref()) {
            Ok(t) => t,
            Err(r) => {
                let _ = self.release_lineage(lin, generation).await;
                return Err(r);
            }
        };
        let _ = self.journal(|j| j.set_meta(&lineage_gen_key(lin), &generation.to_string()));
        if let Err(r) = self.materialize_inputs(req.control, req.attempt, &path, &req.inputs).await {
            let _ = self.release_lineage(lin, generation).await;
            return Err(r);
        }
        Ok(PreparedOutcome { cwd: path, head: cp.tip, tree: Some(tree), generation: Some(generation) })
    }

    async fn prepared_git_m4(&self, req: &GitPrepareReq, outcome: std::result::Result<PreparedOutcome, Refusal>) -> Result<()> {
        if self.is_sandbox()
            && let Ok(out) = &outcome
        {
            super::sandbox::pretrust_sandbox_workspace(&out.cwd);
        }
        let stream = Stream::Attempt { attempt: req.attempt };
        let said = self.tx(|t| {
            let ours =
                t.reservation(req.offer)?.filter(|r| r.control == req.control && r.boot == self.boot && matches!(r.state, ReservationState::Held | ReservationState::Preparing));
            if ours.is_none() {
                return Ok(false);
            }
            match &outcome {
                Ok(out) => {
                    t.set_reservation(req.offer, ReservationState::Held)?;
                    t.event(
                        req.control,
                        &stream,
                        Lane::Run,
                        &EventBody::Prepared { cwd: out.cwd.to_string_lossy().into_owned(), head: Some(out.head.clone()), tree: out.tree.clone() },
                    )?;
                }
                Err(r) => {
                    t.set_reservation(req.offer, ReservationState::Released)?;
                    t.event(req.control, &stream, Lane::Run, &EventBody::PrepareFailed { reason: r.reason, permanent: r.permanent, detail: r.detail.clone() })?;
                }
            }
            Ok(true)
        })?;
        if said && let Ok(out) = &outcome {
            let cwd_s = out.cwd.to_string_lossy().into_owned();
            // Pin one workspace root fd at Prepare time for subsequent result polls.
            let _ = self.results.pin_root(req.attempt, &out.cwd);
            self.mem(|m| {
                if let Some(s) = m.spaces.get_mut(&req.offer) {
                    s.1 = Some(cwd_s.clone());
                }
            });
            let _ = self.save_workspace_meta(
                req.control,
                req.attempt,
                &AttemptWorkspaceMeta {
                    cwd: cwd_s,
                    mode: req.mode,
                    repo: req.repo.clone(),
                    base: req.base.clone(),
                    lineage: req.lineage.clone(),
                    generation: out.generation,
                    docket: req.docket.clone(),
                },
            );
        }
        if !said
            && let Ok(out) = &outcome
            && req.mode != IsolationMode::Writable
            && let Ok(Some(root)) = self.checked_root(false)
        {
            let commons = self.commons_now().await;
            remove_ws(&self.git().await, &root, &commons, &out.cwd, req.mode == IsolationMode::Blind, || true).await;
        }
        self.events.notify_waiters();
        Ok(())
    }

    /// Resolve, check, fetch and make the worktree, under the clone's lock.
    /// `Ok`: the worktree is at `path`, clean at `head`. `Err`: refused, and
    /// nothing it made is left.
    #[allow(clippy::too_many_arguments)]
    async fn prepare_git(&self, control: ControlId, offer: OfferId, a: AttemptRef, repo: &str, head: &GitOid, path: &Path, lease_ms: u32) -> std::result::Result<(), Refusal> {
        let root = match self.checked_root(true) {
            Ok(Some(r)) => r,
            Ok(None) => return Err(Refusal::new(ReasonCode::PrepareFailed, false, "the worker's ws folder couldn't be made")),
            Err(why) => return Err(Refusal::new(ReasonCode::PrepareFailed, true, why)),
        };
        // Resolved here, never from the control plane.
        let clones = self.clones_now().await;
        let Some(clone) = clones.get(repo).filter(|c| c.is_dir()).cloned() else {
            return Err(Refusal::new(ReasonCode::NoSource, true, format!("{repo} has no clone configured on this Mac")));
        };
        let Some(common) = common_dir_of(&clone) else {
            return Err(Refusal::new(ReasonCode::NoSource, true, format!("the clone for {repo} at {} isn't a Git checkout", clone.display())));
        };
        let git = self.git().await;
        let lock = clone_lock(&common);
        let _held = lock.lock().await;
        // What the clone is checked for before preparing begins (A6r).
        if let Err(e) = git.run(&clone, &["--version"], GIT_TIMEOUT).await {
            return Err(match e {
                GitError::Missing(_) => Refusal::new(ReasonCode::MissingTool, true, format!("git isn't installed here ({})", e.text())),
                e => Refusal::new(ReasonCode::MissingTool, true, format!("git doesn't run here: {}", e.text())),
            });
        }
        let origin = git.run(&clone, &["remote", "get-url", "origin"], GIT_TIMEOUT).await.map(|s| s.trim().to_string());
        let origin = match origin {
            Ok(url) if url_names_repo(&url, repo) => url,
            Ok(url) => {
                let url = crate::runtime::redact_secrets(&url);
                return Err(Refusal::new(ReasonCode::NoSource, true, format!("the clone for {repo} at {} fetches from {url}, which isn't {repo}", clone.display())));
            }
            Err(e) => return Err(Refusal::new(ReasonCode::NoSource, true, format!("the clone for {repo} at {} has no origin: {}", clone.display(), e.text()))),
        };
        // The clone's own object format: a git too old to say is sha1.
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
        let git = git.batch_ssh(&clone).await;
        let at = Source { checkout: &clone, common: &common, root: &root, origin: &origin };
        let made = self.make_worktree(&git, &at, repo, head, path).await;
        if made.is_err() {
            discard(&git, &at, path).await;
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

    /// Fetch (only what isn't here), the free space, the worktree, its
    /// submodules, and the checks that it's clean at `head`. The caller
    /// holds the clone's lock.
    async fn make_worktree(&self, git: &Git, at: &Source<'_>, repo: &str, head: &GitOid, path: &Path) -> std::result::Result<(), Refusal> {
        let clone = at.checkout;
        let locked = |e: &GitError, what: &str| Refusal::new(ReasonCode::WorkspaceLocked, false, format!("another git is using the clone for {repo} ({what}): {}", e.text()));
        // A local clone is an accelerator: a head it has isn't fetched again.
        // Nothing else in the owner's repo moves: no tag, no `FETCH_HEAD`, no
        // submodule, no maintenance.
        if !git.has_commit(clone, head.as_str()).await {
            let fetch = ["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", "--recurse-submodules=no", "origin", head.as_str()];
            match git.quiet(clone, &fetch, FETCH_TIMEOUT).await {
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
        // The free space ws/'s volume keeps (0: not known yet, which passes).
        super::link::refresh_disk(at.root.to_path_buf()).await;
        let free = super::link::disk_free_mb(at.root);
        let min_disk = self.effective_min_disk_mb();
        if free > 0 && free < min_disk {
            return Err(Refusal::new(ReasonCode::DiskLow, false, format!("{free} MiB free where worktrees go, below {min_disk} MiB")));
        }
        // A folder an earlier boot left for this attempt is this worker's own.
        if std::fs::symlink_metadata(path).is_ok() {
            discard(git, at, path).await;
        }
        let dest = path.to_string_lossy();
        // The owner's hooks don't run: nothing but the commit lands in it.
        let add = ["-c", "core.hooksPath=/dev/null", "-c", "advice.detachedHead=false", "worktree", "add", "--quiet", "--detach", &dest, head.as_str()];
        match git.quiet(clone, &add, GIT_TIMEOUT).await {
            Ok(_) => {}
            Err(e) if e.locked() => return Err(locked(&e, "worktree add")),
            Err(e) => return Err(Refusal::new(ReasonCode::PrepareFailed, false, format!("the worktree for {head} couldn't be made: {}", e.text()))),
        }
        let config = self.submodules(git, at.origin, path, head).await?;
        // Clean Git: exactly the commit, nothing else.
        let status: Vec<&str> = config.iter().map(String::as_str).chain(["status", "--porcelain=v1", "--untracked-files=all", "--ignore-submodules=none"]).collect();
        match git.run(path, &status, GIT_TIMEOUT).await {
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
    /// access, or a refusal naming the one that isn't there. Never `submodule
    /// init`, which writes the owner's shared `.git/config`: each one's URL
    /// (resolved against the clone's origin, as init would) and `active`
    /// are given to `submodule update` as `-c`, and returned, for the reads
    /// after. A nested submodule's config is its own git dir's, under this
    /// worktree's entry, so it's initialized there.
    async fn submodules(&self, git: &Git, origin: &str, path: &Path, head: &GitOid) -> std::result::Result<Vec<String>, Refusal> {
        let unavailable = |what: String| Refusal::new(ReasonCode::RevisionUnavailable, false, what);
        let staged = git.run(path, &["ls-files", "--stage", "-z"], GIT_TIMEOUT).await.map_err(|e| unavailable(format!("the tree at {head} can't be read: {}", e.text())))?;
        let links: Vec<&str> = staged.split('\0').filter(|l| l.starts_with("160000 ")).filter_map(|l| l.split_once('\t').map(|(_, p)| p)).collect();
        if links.is_empty() {
            return Ok(Vec::new());
        }
        let listed = git
            .run(path, &["config", "-z", "-f", ".gitmodules", "--get-regexp", r"^submodule\..*\.(path|url)$"], GIT_TIMEOUT)
            .await
            .map_err(|e| unavailable(format!("the submodules at {head} have no .gitmodules: {}", e.text())))?;
        let (mut paths, mut urls) = (BTreeMap::new(), BTreeMap::new());
        for entry in listed.split('\0') {
            let Some((key, value)) = entry.split_once('\n') else { continue };
            let Some(name) = key.strip_prefix("submodule.") else { continue };
            if let Some(name) = name.strip_suffix(".path") {
                paths.insert(value.to_string(), name.to_string());
            } else if let Some(name) = name.strip_suffix(".url") {
                urls.insert(name.to_string(), value.to_string());
            }
        }
        let mut config = Vec::new();
        for link in &links {
            let Some(name) = paths.get(*link) else { return Err(unavailable(format!("submodule {link} at {head} isn't in its .gitmodules"))) };
            let Some(url) = urls.get(name).and_then(|u| resolve_url(origin, u)) else {
                return Err(unavailable(format!("submodule {link} at {head} has no URL this Mac can use")));
            };
            config.extend(["-c".to_string(), format!("submodule.{name}.url={url}"), "-c".to_string(), format!("submodule.{name}.active=true")]);
        }
        let update: Vec<&str> = config.iter().map(String::as_str).chain(["-c", "core.hooksPath=/dev/null", "submodule", "update", "--quiet"]).collect();
        if let Err(e) = git.quiet(path, &update, FETCH_TIMEOUT).await {
            return Err(unavailable(format!("submodule {} at {head} isn't available here: {}", links.join(", "), e.text())));
        }
        for link in &links {
            let sub = path.join(link);
            if sub.join(".gitmodules").is_file()
                && let Err(e) = git.quiet(&sub, &["-c", "core.hooksPath=/dev/null", "submodule", "update", "--init", "--recursive", "--quiet"], FETCH_TIMEOUT).await
            {
                return Err(unavailable(format!("a submodule inside {link} at {head} isn't available here: {}", e.text())));
            }
        }
        let status: Vec<&str> = config.iter().map(String::as_str).chain(["submodule", "status", "--recursive"]).collect();
        let after = git.run(path, &status, GIT_TIMEOUT).await.map_err(|e| unavailable(format!("the submodules at {head} can't be read: {}", e.text())))?;
        let off: Vec<&str> = after.lines().filter(|l| l.starts_with(['-', '+', 'U'])).filter_map(|l| l.split_whitespace().nth(1)).collect();
        if !off.is_empty() {
            return Err(unavailable(format!("submodule {} isn't at the commit {head} names", off.join(", "))));
        }
        Ok(config)
    }

    // ---- what names a worktree ----------------------------------------------------

    /// Why each of `attempts` keeps its folder: the journal first, then the
    /// mirror, with the journal's lock let go.
    fn names(&self, attempts: &HashSet<AttemptRef>) -> Result<Names> {
        let mut n = Names::default();
        // Each ended attempt's panes: by block, or one whose create isn't settled.
        let mut panes: Vec<PaneOf> = Vec::new();
        self.read(|t| {
            for r in t.reservations()? {
                if !attempts.contains(&r.attempt) {
                    continue;
                }
                if let Some(k) = &r.workspace
                    && k.0.starts_with("git:")
                {
                    n.ours.insert(r.attempt);
                    if k.0.contains(":blind:") {
                        n.blind.insert(r.attempt);
                    }
                }
                if matches!(r.state, ReservationState::Held | ReservationState::Preparing | ReservationState::Launched) {
                    n.live.insert(r.attempt);
                }
            }
            for l in t.launches()? {
                if attempts.contains(&l.attempt) && !n.live.contains(&l.attempt) {
                    // A create whose outcome isn't known may have made a pane.
                    let unsure = l.block().is_none() && l.void.is_none() && matches!(l.create, CreateOutcome::Pending | CreateOutcome::Unknown { .. });
                    panes.push((l.attempt, l.block().map(str::to_string), unsure, (l.binding, l.spawn)));
                }
            }
            Ok(())
        })?;
        for (k, v) in self.journal(|j| j.metas(KEEP_PREFIX))? {
            let Some(a) = k.strip_prefix(KEEP_PREFIX).and_then(|k| k.strip_suffix(KEEP_SUFFIX)).and_then(parse_attempt) else { continue };
            if let Ok(keep) = serde_json::from_str::<Keep>(&v) {
                n.kept.insert(a, keep);
            }
        }
        // A pane is in use until the mirror shows it closed: open, or not
        // known (its server unfollowed, a read failed), or made a moment ago.
        for (a, block, unsure, launch) in panes {
            let open = match block {
                Some(b) => !matches!(self.observe.pane(&b), Seen::Gone) || self.fresh(&b),
                // A pane being made now, by a create still under way.
                None => unsure || self.mem(|m| m.names.contains_key(&launch)),
            };
            if open {
                n.panes.insert(a);
            }
        }
        Ok(n)
    }
}

/// Where a prepare makes its worktree: the configured clone, its common
/// git dir and origin, and `ws/`'s real path.
struct Source<'a> {
    checkout: &'a Path,
    common: &'a Path,
    root: &'a Path,
    origin: &'a str,
}

/// The entries under `ws/`, every one, by name.
fn entries(root: &Path) -> Vec<(String, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(root) else { return Vec::new() };
    let mut out: Vec<(String, PathBuf)> = rd.filter_map(|e| e.ok()).map(|e| (e.file_name().to_string_lossy().into_owned(), e.path())).collect();
    out.sort();
    out
}

/// Recursively collect bare git repositories under `dir` (the worker's
/// `bundle-cache/`), keyed by canonical path.
fn collect_bare_repos(dir: &Path, out: &mut BTreeMap<PathBuf, PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.filter_map(|e| e.ok()) {
        let p = e.path();
        if !p.is_dir() {
            continue;
        }
        if p.join("HEAD").is_file() && p.join("objects").is_dir() {
            if let Ok(canon) = std::fs::canonicalize(&p) {
                out.insert(canon.clone(), canon);
            }
        } else {
            collect_bare_repos(&p, out);
        }
    }
}

/// What a name under `ws/` is, read without following a link.
#[derive(Debug)]
enum Found {
    Missing,
    /// A link, or anything that isn't a folder: removed itself, never followed.
    Link,
    /// A real folder with no `.git` of its own: a worktree add that never got far.
    Partial,
    /// A standalone blind git clone reserved by this worker (`git clone --shared` / bundle clone).
    BlindClone,
    /// A worktree git registered at exactly this path, in a configured clone or bundle cache.
    Ours {
        checkout: PathBuf,
        admin: PathBuf,
    },
    /// Anything else: never removed.
    Foreign(String),
}

/// What `path` (`<root>/<name>`, `root` real) is, and whether git would
/// remove this folder, of a configured clone, if asked to.
fn inspect(path: &Path, commons: &BTreeMap<PathBuf, PathBuf>, is_blind: bool) -> Found {
    let Ok(meta) = std::fs::symlink_metadata(path) else { return Found::Missing };
    if !meta.is_dir() {
        return Found::Link;
    }
    let dotgit = path.join(".git");
    match std::fs::symlink_metadata(&dotgit) {
        Err(_) => return Found::Partial,
        Ok(m) if m.is_dir() && is_blind => return Found::BlindClone,
        Ok(m) if !m.is_file() => return Found::Foreign(format!("{}'s .git isn't a worktree's", path.display())),
        Ok(_) => {}
    }
    let Some(admin) = gitdir_of(&dotgit) else { return Found::Foreign(format!("{}'s .git names no git dir", path.display())) };
    let real_dir = std::fs::symlink_metadata(&admin).is_ok_and(|m| m.is_dir());
    let Some(admin) = std::fs::canonicalize(&admin).ok().filter(|_| real_dir) else {
        return Found::Foreign(format!("{}'s .git names {}, which isn't a folder", path.display(), admin.display()));
    };
    let common = admin.parent().filter(|p| p.file_name().is_some_and(|n| n == "worktrees")).and_then(Path::parent).map(Path::to_path_buf);
    let Some(checkout) = common.as_ref().and_then(|c| commons.get(c)) else {
        return Found::Foreign(format!("{} is a worktree of {}, which isn't a clone configured here", path.display(), admin.display()));
    };
    // Where git has it: `<admin>/gitdir` names `<worktree>/.git`.
    let registered = std::fs::read_to_string(admin.join("gitdir")).ok().map(|g| resolve_in(&admin, &g));
    let at = registered.as_deref().filter(|r| r.file_name().is_some_and(|n| n == ".git")).and_then(Path::parent).and_then(|p| std::fs::canonicalize(p).ok());
    if at.is_none() || at != std::fs::canonicalize(path).ok() {
        return Found::Foreign(format!("git has {}'s entry at {}, not here", path.display(), registered.map(|r| r.display().to_string()).unwrap_or_default()));
    }
    Found::Ours { checkout: checkout.clone(), admin }
}

/// This worker's own entries in a clone's `worktrees/`: those whose `gitdir`
/// names a worktree right under `root`, named as an attempt. The owner's
/// own (on a volume that's away, moved in the Finder) are never among them.
fn own_entries(common: &Path, root: &Path) -> Vec<(PathBuf, PathBuf, AttemptRef)> {
    let Ok(rd) = std::fs::read_dir(common.join("worktrees")) else { return Vec::new() };
    let mut out = Vec::new();
    for e in rd.filter_map(|e| e.ok()) {
        let admin = e.path();
        if !std::fs::symlink_metadata(&admin).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let Some(registered) = std::fs::read_to_string(admin.join("gitdir")).ok().map(|g| resolve_in(&admin, &g)) else { continue };
        let Some(worktree) = registered.parent().filter(|_| registered.file_name().is_some_and(|n| n == ".git")) else { continue };
        let Some(a) = worktree.file_name().and_then(|n| parse_attempt(&n.to_string_lossy())) else { continue };
        if worktree.parent().and_then(|p| std::fs::canonicalize(p).ok()).as_deref() == Some(root) {
            out.push((admin, root.join(a.to_string()), a));
        }
    }
    out
}

/// Remove what `inspect` found, the caller holding its clone's lock.
/// True when something went.
async fn remove_found(git: &Git, path: &Path, found: Found) -> bool {
    let gone = match found {
        Found::Missing => return false,
        Found::Foreign(why) => {
            say_once(format!("{why}: left as it is"));
            return false;
        }
        // The link itself, never what it points at.
        Found::Link => tokio::fs::remove_file(path).await,
        Found::Partial | Found::BlindClone => tokio::fs::remove_dir_all(path).await,
        Found::Ours { checkout, admin } => {
            // `-f -f`: a worktree add killed mid-checkout leaves its entry locked.
            let _ = git.quiet(&checkout, &["worktree", "remove", "-f", "-f", &path.to_string_lossy()], GIT_TIMEOUT).await;
            let left = if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) { tokio::fs::remove_dir_all(path).await } else { Ok(()) };
            if std::fs::symlink_metadata(&admin).is_ok_and(|m| m.is_dir()) {
                let _ = tokio::fs::remove_dir_all(&admin).await;
            }
            left
        }
    };
    if let Err(e) = gone {
        say!("worker: {} couldn't be removed: {e}", path.display());
        return false;
    }
    true
}

/// Remove `path` (`<root>/<name>`, `root` real) under `ws/`, if it's this
/// worker's to remove: its clone's lock taken when it's a worktree, and
/// `still` checked again under it (no prepare began making it meanwhile).
/// Then this worker's entry for it, if its folder was gone already. True
/// when something went.
async fn remove_ws(git: &Git, root: &Path, commons: &BTreeMap<PathBuf, PathBuf>, path: &Path, is_blind: bool, still: impl Fn() -> bool) -> bool {
    let found = inspect(path, commons, is_blind);
    let removed = match &found {
        Found::Ours { checkout, .. } => {
            let common = common_dir_of(checkout).unwrap_or_else(|| checkout.clone());
            let lock = clone_lock(&common);
            let _held = lock.lock().await;
            if !still() {
                return false;
            }
            let found = inspect(path, commons, is_blind);
            remove_found(git, path, found).await
        }
        _ if !still() => return false,
        _ => remove_found(git, path, found).await,
    };
    drop_entries(root, commons, path).await;
    removed
}

/// As `remove_ws`, for what a prepare made, its clone's lock held already.
async fn discard(git: &Git, at: &Source<'_>, path: &Path) {
    let commons = BTreeMap::from([(at.common.to_path_buf(), at.checkout.to_path_buf())]);
    let found = inspect(path, &commons, false);
    remove_found(git, path, found).await;
    for (admin, worktree, _) in own_entries(at.common, at.root) {
        if worktree.file_name() == path.file_name() && std::fs::symlink_metadata(&worktree).is_err() {
            let _ = tokio::fs::remove_dir_all(admin).await;
        }
    }
}

/// Drop this worker's own entry for `path` in the configured clones, once
/// its folder is gone and no prepare is making it again.
async fn drop_entries(root: &Path, commons: &BTreeMap<PathBuf, PathBuf>, path: &Path) {
    for common in commons.keys() {
        for (admin, worktree, a) in own_entries(common, root) {
            if worktree.file_name() != path.file_name() || std::fs::symlink_metadata(&worktree).is_ok() {
                continue;
            }
            let lock = clone_lock(common);
            let _held = lock.lock().await;
            if std::fs::symlink_metadata(&worktree).is_err() && !making().contains(&a) {
                let _ = tokio::fs::remove_dir_all(&admin).await;
            }
        }
    }
}

/// Remove every worktree under `ws/` that nothing names: its attempt ended,
/// however it ended, nothing uses it, and the end didn't keep it. Returns
/// what it removed.
pub async fn release(w: &Worker) -> Result<Vec<PathBuf>> {
    Ok(sweep_with(w, None).await?.0)
}

/// The hourly sweep: as [`release`]; and a kept worktree 7 days
/// old goes too (unless a pane is open), a keep with no worktree is
/// forgotten, and this worker's own entries whose folder is gone are
/// dropped from the configured clones.
pub async fn sweep(w: &Worker, clock: &dyn Clock) -> Result<Vec<PathBuf>> {
    Ok(sweep_with(w, Some(clock)).await?.0)
}

/// What a look removed, and whether an ended attempt's open pane kept one.
async fn sweep_with(w: &Worker, full: Option<&dyn Clock>) -> Result<(Vec<PathBuf>, bool)> {
    let root = match w.checked_root(false) {
        Ok(Some(root)) => root,
        Ok(None) => return Ok((Vec::new(), false)),
        Err(why) => {
            say_once(format!("{why}: no worktree there is removed"));
            return Ok((Vec::new(), false));
        }
    };
    // Only names this worker gives: `<run>.<n>`. Acted on under the real
    // root; said as `ws_path` says them.
    let found: Vec<(AttemptRef, PathBuf)> = entries(&root).into_iter().filter_map(|(name, path)| Some((parse_attempt(&name)?, path))).collect();
    if found.is_empty() && full.is_none() {
        return Ok((Vec::new(), false));
    }
    let mut attempts: HashSet<AttemptRef> = found.iter().map(|(a, _)| *a).collect();
    let commons = w.commons_now().await;
    if full.is_some() {
        for common in commons.keys() {
            attempts.extend(own_entries(common, &root).into_iter().map(|e| e.2));
        }
    }
    let names = w.names(&attempts)?;
    let now_ms = full.and_then(|c| crate::time::parse(&c.wall())).map(|t| (t.unix_timestamp_nanos() / 1_000_000) as i64);
    let expired = |k: &Keep| now_ms.zip(crate::time::parse(&k.at)).is_some_and(|(now, at)| now - (at.unix_timestamp_nanos() / 1_000_000) as i64 >= RETAIN_MS);
    let git = w.git().await;
    let mut removed = Vec::new();
    let mut pane_held = false;
    for (a, path) in &found {
        if making().contains(a) || names.live.contains(a) {
            continue;
        }
        if names.panes.contains(a) {
            pane_held = true;
            continue;
        }
        if !names.ours.contains(a) {
            say_once(format!("{} wasn't reserved by this worker's journal: left as it is", path.display()));
            continue;
        }
        let keep = names.kept.get(a);
        if keep.is_some_and(|k| !expired(k)) {
            continue;
        }
        if !remove_ws(&git, &root, &commons, path, names.blind.contains(a), || !making().contains(a)).await {
            continue;
        }
        if keep.is_some() {
            w.journal(|j| j.forget_meta(&keep_key(*a)))?;
        }
        removed.push(w.ws_path(*a));
    }
    if full.is_some() {
        let here: HashSet<AttemptRef> = found.iter().map(|(a, _)| *a).collect();
        // A keep whose worktree is gone keeps nothing.
        for a in names.kept.keys().filter(|a| !here.contains(a)) {
            w.journal(|j| j.forget_meta(&keep_key(*a)))?;
        }
        // This worker's own entries whose folder is gone (removed by hand, a
        // killed add): dropped one by one, never with a blanket prune.
        for common in commons.keys() {
            for (_, worktree, a) in own_entries(common, &root) {
                if !names.in_use(a) && names.ours.contains(&a) {
                    drop_entries(&root, &commons, &worktree).await;
                }
            }
        }
    }
    Ok((removed, pane_held))
}

/// Release on every end, and sweep hourly, for as long as the worker runs:
/// a look after each event the worker journals (every end says one, but
/// `Settle`, which wakes it itself), at most one a second, every 2 s while
/// an ended attempt's open pane holds a worktree (its close journals
/// nothing), and every 30 s anyway. Sweeps first, so what an earlier boot
/// left goes at once.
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
        let full = swept.is_none_or(|t| t.elapsed() >= SWEEP_EVERY);
        if full {
            swept = Some(Instant::now());
        }
        let pass = sweep_with(&w, full.then_some(&clock as &dyn Clock)).await;
        let wait = match pass {
            Ok((gone, held)) => {
                if !gone.is_empty() {
                    say!("worker: removed {} worktree{} whose attempt ended", gone.len(), if gone.len() == 1 { "" } else { "s" });
                }
                if held { PANE_LOOK } else { LOOK_EVERY }
            }
            Err(e) => {
                say!("worker: the workspace sweep: {e:#}");
                LOOK_EVERY
            }
        };
        tokio::select! {
            _ = &mut events => {}
            _ = &mut woken => {}
            _ = tokio::time::sleep(wait) => {}
        }
        tokio::time::sleep(LOOK_GAP.saturating_sub(looked.elapsed())).await;
    }
}

// ---- what `wh worker status` shows ----------------------------------------------

/// One worktree under `ws/`, for `wh worker status --json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WorkspaceStatus {
    /// Its reservation's workspace key (`git:<repo>:isolated:<run>.<n>`), if one names it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt: Option<AttemptRef>,
    /// Its bytes on disk, links not followed.
    pub bytes: u64,
    /// `preparing`, `held`, `launched`; `in_use` (ended, its pane open);
    /// `retained` or `kept` by its end; `ended`, which the next look
    /// removes; or `foreign`, a name the worker never gives, never removed.
    pub state: String,
    /// What its end did with it, once it ended and kept it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disposition: Option<WorkspaceDisposition>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kept_at: Option<String>,
}

/// Every entry under `ws/`, read-only: the journal, the mirror and the
/// folder, never a control plane. Walks each one for its size, so
/// it's blocking.
pub fn list(w: &Worker) -> Result<Vec<WorkspaceStatus>> {
    let found = entries(&w.ws_root());
    let attempts: HashSet<AttemptRef> = found.iter().filter_map(|(n, _)| parse_attempt(n)).collect();
    let names = w.names(&attempts)?;
    let reservations = w.read(|t| t.reservations())?;
    let mut out = Vec::new();
    for (name, path) in found {
        let a = parse_attempt(&name);
        let r = a.and_then(|a| {
            reservations.iter().filter(|r| r.attempt == a).max_by_key(|r| matches!(r.state, ReservationState::Held | ReservationState::Preparing | ReservationState::Launched))
        });
        let live = r.filter(|r| matches!(r.state, ReservationState::Held | ReservationState::Preparing | ReservationState::Launched));
        let keep = a.and_then(|a| names.kept.get(&a));
        let state = match (a, live, keep) {
            (None, ..) => "foreign".to_string(),
            (_, Some(r), _) => word(&r.state),
            (Some(a), None, _) if names.panes.contains(&a) => "in_use".to_string(),
            (_, None, Some(k)) => word(&k.disposition),
            (_, None, None) => "ended".to_string(),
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
    if let Ok(root) = super::safe_fs::Root::open(path) {
        return root.total_bytes();
    }
    std::fs::symlink_metadata(path).map(|m| if m.is_dir() { 0 } else { m.len() }).unwrap_or(0)
}

// ---- re-registering when the repos change ----------------------------------------

/// The repos a Register sent, checked again at most once a minute: when
/// Build's or Review's config changes them, the link registers again, so
/// the control plane offers by what's here now. `worker::link`'s pump
/// holds one.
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
        let mut now = match w.settings.repos {
            Some(list) => tokio::task::spawn_blocking(list).await.unwrap_or_default(),
            None => BTreeSet::new(),
        };
        now.extend(w.effective_config_repos());
        now != self.sent
    }
}

#[cfg(test)]
pub(crate) mod tests;
