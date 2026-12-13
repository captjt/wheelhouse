//! Isolated Git workspaces (§18.11, T09's clean-Git part): each test makes
//! its own scratch world, a bare `acme/api.git` as the origin and a clone of
//! it as the "configured clone", and drives the worker's own commands. No
//! test reads the owner's real clones or git config.

use super::*;
use crate::clock::FakeClock;
use crate::execution::ids::{CommandId, Digest};
use crate::execution::spec::{AgentApp, AgentProfile, Resources, RoleKind, RoleSpec, WorkspaceSpec};
use crate::execution::wire::{Cancel, Command, Offer, Prepare, ReleaseOffer, Settle, WireCommand};
use crate::execution::workspace::WorkspaceKey;
use crate::worker::Settings as WorkerSettings;
use crate::worker::journal::random_id;
use serde_json::Value;

/// The owner's git config kept out: every git here, the worker's included.
pub(crate) const HERMETIC: [(&str, &str); 2] = [("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_CONFIG_NOSYSTEM", "1")];

/// `git -C dir args`, as a person would run it, in the scratch world.
fn git(dir: &Path, args: &[&str]) -> String {
    let mut c = std::process::Command::new("git");
    c.arg("-C").arg(dir).args(args);
    for (k, v) in
        HERMETIC.iter().chain(&[("GIT_AUTHOR_NAME", "Dana"), ("GIT_AUTHOR_EMAIL", "dana@example.com"), ("GIT_COMMITTER_NAME", "Dana"), ("GIT_COMMITTER_EMAIL", "dana@example.com")])
    {
        c.env(k, v);
    }
    for v in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
        c.env_remove(v);
    }
    let o = c.output().unwrap();
    assert!(o.status.success(), "git {args:?} in {}: {}", dir.display(), String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// The real git's path, for the stand-in scripts that wrap it.
pub(crate) fn real_git() -> String {
    let o = std::process::Command::new("sh").args(["-c", "command -v git"]).output().unwrap();
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// A bare origin, a seed checkout that pushes to it, and the clone the
/// worker is configured with.
pub(crate) struct Scratch {
    pub root: PathBuf,
    pub origin: PathBuf,
    pub seed: PathBuf,
    pub clone: PathBuf,
    /// The commit the clone has (origin's main when it was cloned).
    pub first: GitOid,
}

impl Scratch {
    pub(crate) fn new(root: &Path) -> Scratch {
        let origin = root.join("acme/api.git");
        std::fs::create_dir_all(&origin).unwrap();
        git(&origin, &["init", "-q", "--bare", "-b", "main"]);
        let seed = root.join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        git(&seed, &["init", "-q", "-b", "main"]);
        git(&seed, &["remote", "add", "origin", &origin.to_string_lossy()]);
        std::fs::write(seed.join("README.md"), "acme/api\n").unwrap();
        git(&seed, &["add", "README.md"]);
        git(&seed, &["commit", "-q", "-m", "first"]);
        git(&seed, &["push", "-q", "origin", "HEAD:main"]);
        let first = GitOid::parse(&git(&seed, &["rev-parse", "HEAD"])).unwrap();
        git(root, &["clone", "-q", &origin.to_string_lossy(), "clone"]);
        Scratch { root: root.to_path_buf(), origin, seed, clone: root.join("clone"), first }
    }

    /// A new commit on origin's main the clone hasn't fetched.
    fn push(&self, file: &str, text: &str) -> GitOid {
        if let Some(d) = Path::new(file).parent() {
            std::fs::create_dir_all(self.seed.join(d)).unwrap();
        }
        std::fs::write(self.seed.join(file), text).unwrap();
        git(&self.seed, &["add", file]);
        git(&self.seed, &["commit", "-q", "-m", file]);
        git(&self.seed, &["push", "-q", "origin", "HEAD:main"]);
        GitOid::parse(&git(&self.seed, &["rev-parse", "HEAD"])).unwrap()
    }

    /// A new commit on its own branch from the first, pushed to origin:
    /// neither this one nor another made so contains the other.
    fn push_apart(&self, branch: &str, file: &str, text: &str) -> GitOid {
        git(&self.seed, &["checkout", "-q", "-b", branch, self.first.as_str()]);
        std::fs::write(self.seed.join(file), text).unwrap();
        git(&self.seed, &["add", file]);
        git(&self.seed, &["commit", "-q", "-m", file]);
        git(&self.seed, &["push", "-q", "origin", &format!("HEAD:{branch}")]);
        let head = GitOid::parse(&git(&self.seed, &["rev-parse", "HEAD"])).unwrap();
        git(&self.seed, &["checkout", "-q", "main"]);
        head
    }

    /// The clone's worktrees, as `git worktree list` names them.
    pub(crate) fn worktrees(&self) -> Vec<String> {
        git(&self.clone, &["worktree", "list", "--porcelain"]).lines().filter_map(|l| l.strip_prefix("worktree ").map(str::to_string)).collect()
    }
}

/// A stand-in git: a shell script that runs `body`, then the real git with
/// the same arguments unless `body` exits first.
fn wrapper(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join(name);
    std::fs::write(&p, format!("#!/bin/sh\n{body}\nexec {} \"$@\"\n", real_git())).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

struct H {
    _dir: crate::hub::TestDir,
    s: Scratch,
    w: Worker,
    control: ControlId,
    seq: Mutex<u64>,
}

impl H {
    /// A worker whose one configured clone is the scratch world's, for
    /// `acme/api`.
    fn new(tag: &str, tune: impl FnOnce(&mut WorkerSettings, &Scratch)) -> H {
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-ws-{tag}-{}", random_id().short())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let s = Scratch::new(&dir.0);
        let mut settings = WorkerSettings::new("/bin/wh".into(), dir.0.join("w.sock"));
        settings.path = Some(std::env::var("PATH").unwrap_or_default());
        settings.repos = Some(|| ["acme/api".to_string()].into());
        settings.workspace.clones = Some([("acme/api".to_string(), s.clone.clone())].into());
        settings.workspace.env = HERMETIC.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        tune(&mut settings, &s);
        let w = H::open(&dir.0, settings);
        H { _dir: dir, s, w, control: ControlId(random_id()), seq: Mutex::new(0) }
    }

    fn open(dir: &Path, settings: WorkerSettings) -> Worker {
        Worker::open(&dir.join("worker"), settings, Arc::new(crate::worker::observe::Later::default()), crate::worker::rex::RexAdapter::open(Default::default())).unwrap()
    }

    fn cmd(&self, body: Command) -> WireCommand {
        let mut s = self.seq.lock().unwrap();
        *s += 1;
        WireCommand { cmd_seq: *s, command: CommandId(random_id()), lane: crate::execution::wire::Lane::Run, attempt: None, expected_revision: None, body }
    }

    async fn apply(&self, body: Command) {
        let c = self.cmd(body);
        self.w.apply(self.control, &c).await.unwrap();
    }

    fn git_spec(repo: &str, head: &GitOid, mode: IsolationMode) -> WorkspaceSpec {
        WorkspaceSpec::Git { repo: repo.into(), base: None, head: head.clone(), mode, lineage: None }
    }

    /// Offer an attempt with `ws`, and Prepare it from `source`.
    async fn offer_and_prepare(&self, ws: WorkspaceSpec, source: Option<CodeSource>) -> (AttemptRef, OfferId) {
        let a = AttemptRef { run: RunId(random_id()), n: 1 };
        let offer = OfferId(random_id());
        let key = match &ws {
            WorkspaceSpec::Git { repo, .. } => format!("git:{repo}:isolated:{a}"),
            WorkspaceSpec::Folder { path } => format!("folder:{}:{path}", self.w.worker),
        };
        self.apply(Command::Offer(Offer {
            offer,
            attempt: a,
            spec_digest: Digest::of(b"spec"),
            docket: "D-30".into(),
            role: RoleSpec { kind: RoleKind::Agent, instance: None, label: None, round: None },
            agent: AgentProfile { app: AgentApp::ClaudeCode, model: None, effort: None },
            workspace: ws,
            workspace_key: WorkspaceKey(key),
            resources: Resources { slots: 1 },
            ttl_ms: 60_000,
        }))
        .await;
        self.apply(Command::Prepare(Prepare { offer, attempt: a, source, inputs: vec![], lease_ms: 120_000 })).await;
        (a, offer)
    }

    /// An isolated `acme/api` workspace at `head`, from the local clone.
    async fn prepare(&self, head: &GitOid) -> (AttemptRef, OfferId) {
        self.offer_and_prepare(H::git_spec("acme/api", head, IsolationMode::Isolated), Some(CodeSource::LocalClone { repo: "acme/api".into() })).await
    }

    fn events(&self, a: AttemptRef) -> Vec<Value> {
        let all = self.w.journal(|j| j.unacked(self.control)).unwrap();
        all.into_iter().filter(|e| e.stream == Stream::Attempt { attempt: a }).map(|e| serde_json::from_str::<Value>(&e.bytes).unwrap()).collect()
    }

    fn kinds(&self, a: AttemptRef) -> Vec<String> {
        self.events(a).iter().map(|e| e["type"].as_str().unwrap().to_string()).collect()
    }

    fn last(&self, a: AttemptRef) -> Value {
        self.events(a).pop().expect("an event")
    }

    /// Wait for the prepare's answer, and for its task to finish.
    async fn answered(&self, a: AttemptRef) -> Value {
        for _ in 0..600 {
            let done = self.kinds(a).iter().any(|k| k == "prepared" || k == "prepare_failed");
            if done && !making().contains(&self.w.ws_path(a)) {
                return self.events(a).into_iter().rev().find(|e| e["type"] == "prepared" || e["type"] == "prepare_failed").unwrap();
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("{a} wasn't answered: {:?}", self.kinds(a));
    }

    fn state(&self, offer: OfferId) -> ReservationState {
        self.w.read(|t| t.reservation(offer)).unwrap().unwrap().state
    }

    /// What `list` shows, by folder name.
    fn listed(&self) -> Vec<(String, String)> {
        list(&self.w).unwrap().into_iter().map(|s| (Path::new(&s.path).file_name().unwrap().to_string_lossy().into_owned(), s.state)).collect()
    }
}

/// The refusal a `prepare_failed` event carries.
fn refusal(e: &Value) -> (String, bool, String) {
    assert_eq!(e["type"], "prepare_failed", "{e}");
    (e["reason"].as_str().unwrap().to_string(), e["permanent"].as_bool().unwrap(), e["detail"].as_str().unwrap().to_string())
}

// ---- Prepare: clean Git ----------------------------------------------------------

/// T09 (clean Git): an isolated worktree from the configured clone, at
/// exactly `head`, clean, under `worker/ws/<run>.<n>`; `Preparing` then
/// `Prepared {cwd, head}`. The owner's own checkout isn't touched: its
/// branch, its HEAD and its uncommitted work stay as they were.
#[tokio::test]
async fn a_prepare_makes_a_clean_worktree_at_its_head_from_the_clone() {
    let h = H::new("clean", |_, _| {});
    std::fs::write(h.s.clone.join("README.md"), "the owner's own edit\n").unwrap();
    let before = (git(&h.s.clone, &["rev-parse", "HEAD"]), git(&h.s.clone, &["symbolic-ref", "HEAD"]), git(&h.s.clone, &["status", "--porcelain"]));
    let (a, offer) = h.prepare(&h.s.first).await;
    let e = h.answered(a).await;
    assert_eq!(h.kinds(a), ["reserved", "preparing", "prepared"]);
    let path = h.w.ws_path(a);
    assert_eq!(path, h.w.ws_root().join(a.to_string()));
    assert!(path.starts_with(h._dir.0.join("worker/ws")), "{}", path.display());
    assert_eq!(e["cwd"], path.to_string_lossy().as_ref());
    assert_eq!(e["head"], h.s.first.as_str());
    assert_eq!(git(&path, &["rev-parse", "HEAD"]), h.s.first.as_str());
    assert_eq!(git(&path, &["status", "--porcelain", "--untracked-files=all"]), "");
    assert_eq!(std::fs::read_to_string(path.join("README.md")).unwrap(), "acme/api\n", "the commit, not the owner's edit");
    assert_eq!((git(&h.s.clone, &["rev-parse", "HEAD"]), git(&h.s.clone, &["symbolic-ref", "HEAD"]), git(&h.s.clone, &["status", "--porcelain"])), before);
    // Held for its Bind, with the folder it binds in.
    assert_eq!(h.state(offer), ReservationState::Held);
    assert_eq!(h.w.mem(|m| m.spaces.get(&offer).and_then(|s| s.1.clone())), Some(path.to_string_lossy().into_owned()));
    assert_eq!(h.listed(), [(a.to_string(), "held".to_string())]);
}

/// A head the clone doesn't have yet is fetched from its origin, with the
/// owner's own access, and nothing else in the clone moves: no tags, no
/// `FETCH_HEAD`, its branches where they were.
#[tokio::test]
async fn a_head_the_clone_lacks_is_fetched_from_its_origin() {
    let h = H::new("fetch", |_, _| {});
    let head = h.s.push("src/lib.rs", "pub fn api() {}\n");
    git(&h.s.seed, &["tag", "v1"]);
    git(&h.s.seed, &["push", "-q", "origin", "v1"]);
    let refs = git(&h.s.clone, &["for-each-ref"]);
    let (a, _) = h.prepare(&head).await;
    let e = h.answered(a).await;
    assert_eq!(e["type"], "prepared", "{e}");
    assert_eq!(git(&h.w.ws_path(a), &["rev-parse", "HEAD"]), head.as_str());
    assert!(h.w.ws_path(a).join("src/lib.rs").is_file());
    assert_eq!(git(&h.s.clone, &["for-each-ref"]), refs, "no ref of the clone's moved, and no tag came");
    assert!(!h.s.clone.join(".git/FETCH_HEAD").exists());
}

/// A head its origin doesn't have: `Preparing`, then `revision_unavailable`,
/// not permanent (another worker's clone may have it), and nothing left:
/// no folder, no worktree in the clone, the reservation released.
#[tokio::test]
async fn a_head_its_origin_lacks_is_refused_and_leaves_nothing() {
    let h = H::new("nohead", |_, _| {});
    let missing = GitOid::parse("1111111111111111111111111111111111111111").unwrap();
    let (a, offer) = h.prepare(&missing).await;
    let (reason, permanent, detail) = refusal(&h.answered(a).await);
    assert_eq!((reason.as_str(), permanent), ("revision_unavailable", false), "{detail}");
    assert!(detail.contains(missing.as_str()), "{detail}");
    assert_eq!(h.kinds(a), ["reserved", "preparing", "prepare_failed"], "A6: it failed once preparing began");
    assert!(!h.w.ws_path(a).exists());
    assert_eq!(h.s.worktrees().len(), 1, "{:?}", h.s.worktrees());
    assert_eq!(h.state(offer), ReservationState::Released);
}

// ---- Prepare: a specific refusal for each mismatch (T09) ---------------------------

/// A repo with no clone configured here: `no_source`, permanent, before
/// any `Preparing` (A6r). Never a fallback to another folder.
#[tokio::test]
async fn a_repo_with_no_clone_here_is_refused_before_preparing() {
    let h = H::new("nosource", |_, _| {});
    let (a, offer) = h.offer_and_prepare(H::git_spec("acme/web", &h.s.first, IsolationMode::Isolated), Some(CodeSource::LocalClone { repo: "acme/web".into() })).await;
    let (reason, permanent, detail) = refusal(&h.answered(a).await);
    assert_eq!((reason.as_str(), permanent), ("no_source", true), "{detail}");
    assert!(detail.contains("acme/web"), "{detail}");
    assert_eq!(h.kinds(a), ["reserved", "prepare_failed"]);
    assert_eq!(h.state(offer), ReservationState::Released);
    assert!(!h.w.ws_root().exists() || entries(&h.w.ws_root()).is_empty());
}

/// What the Prepare says is checked before any git runs (A6r): only an
/// isolated workspace, only from a local clone of the same repo, and only
/// an `owner/name` that can't name a path.
#[test]
fn only_an_isolated_workspace_from_its_own_repos_clone_is_taken() {
    let clone = |r: &str| CodeSource::LocalClone { repo: r.into() };
    let refused = |s: Option<&CodeSource>, repo: &str, mode| check(s, repo, mode).map_err(|r| (r.reason, r.permanent)).err();
    assert_eq!(refused(Some(&clone("acme/api")), "acme/api", IsolationMode::Isolated), None);
    assert_eq!(refused(Some(&clone("acme/api")), "acme/api", IsolationMode::Writable), Some((ReasonCode::UnsupportedMode, true)));
    assert_eq!(refused(Some(&clone("acme/api")), "acme/api", IsolationMode::Blind), Some((ReasonCode::UnsupportedMode, true)));
    let bundle = CodeSource::Bundle { digest: Digest::of(b"bundle"), bytes: 6, refs: Default::default() };
    assert_eq!(refused(Some(&bundle), "acme/api", IsolationMode::Isolated), Some((ReasonCode::UnsupportedMode, true)));
    assert_eq!(refused(None, "acme/api", IsolationMode::Isolated), Some((ReasonCode::NoSource, true)));
    assert_eq!(refused(Some(&clone("acme/web")), "acme/api", IsolationMode::Isolated), Some((ReasonCode::NoSource, true)));
    for bad in ["../api", "acme/..", "/etc/passwd", "acme", "acme/api/x", "acme/a b", ""] {
        assert_eq!(refused(Some(&clone(bad)), bad, IsolationMode::Isolated), Some((ReasonCode::NoSource, true)), "{bad:?}");
    }
}

/// The same, through the worker's own Prepare: a writable workspace and a
/// bundle are refused `unsupported_mode` with no `Preparing`, and a folder
/// that isn't on this Mac (a path from another machine) is refused too.
#[tokio::test]
async fn a_mode_or_source_this_worker_doesnt_take_is_refused_by_its_prepare() {
    let h = H::new("modes", |_, _| {});
    let local = Some(CodeSource::LocalClone { repo: "acme/api".into() });
    let (a, _) = h.offer_and_prepare(H::git_spec("acme/api", &h.s.first, IsolationMode::Writable), local.clone()).await;
    assert_eq!(refusal(&h.last(a)).0, "unsupported_mode");
    assert_eq!(h.kinds(a), ["reserved", "prepare_failed"]);
    let bundle = Some(CodeSource::Bundle { digest: Digest::of(b"bundle"), bytes: 6, refs: Default::default() });
    let (b, _) = h.offer_and_prepare(H::git_spec("acme/api", &h.s.first, IsolationMode::Isolated), bundle).await;
    assert_eq!(refusal(&h.last(b)).0, "unsupported_mode");
    let (c, _) = h.offer_and_prepare(H::git_spec("acme/api", &h.s.first, IsolationMode::Isolated), None).await;
    assert_eq!(refusal(&h.last(c)).0, "no_source");
    let (d, _) = h.offer_and_prepare(WorkspaceSpec::Folder { path: "/Users/someone-else/git/acme/api".into() }, None).await;
    let (reason, permanent, detail) = refusal(&h.last(d));
    assert_eq!((reason.as_str(), permanent), ("prepare_failed", true));
    assert!(detail.contains("isn't a folder on this Mac"), "{detail}");
    assert!(entries(&h.w.ws_root()).is_empty());
}

/// A missing tool: no git here is `missing_tool`, permanent, before any
/// `Preparing`.
#[tokio::test]
async fn no_git_here_is_a_missing_tool() {
    let h = H::new("nogit", |s, scratch| s.workspace.git = scratch.root.join("no/such/git"));
    let (a, _) = h.prepare(&h.s.first).await;
    let (reason, permanent, detail) = refusal(&h.answered(a).await);
    assert_eq!((reason.as_str(), permanent), ("missing_tool", true), "{detail}");
    assert!(detail.contains("git"), "{detail}");
    assert_eq!(h.kinds(a), ["reserved", "prepare_failed"]);
}

/// A missing tool: a tree that needs Git LFS, on a Mac without git-lfs, is
/// `missing_tool` (its files would be pointers), and nothing is left.
#[tokio::test]
async fn a_tree_that_needs_git_lfs_needs_git_lfs_here() {
    let h =
        H::new("lfs", |s, scratch| s.workspace.git = wrapper(&scratch.root, "git-without-lfs", "[ \"$3\" = lfs ] && { echo \"git: 'lfs' is not a git command\" >&2; exit 1; }"));
    let head = h.s.push(".gitattributes", "*.bin filter=lfs diff=lfs merge=lfs -text\n");
    let (a, _) = h.prepare(&head).await;
    let (reason, permanent, detail) = refusal(&h.answered(a).await);
    assert_eq!((reason.as_str(), permanent), ("missing_tool", true), "{detail}");
    assert!(detail.contains("git-lfs"), "{detail}");
    assert!(!h.w.ws_path(a).exists());
    assert_eq!(h.s.worktrees().len(), 1);
}

/// A conflicting remote: a clone configured for `acme/api` whose origin is
/// another repo is refused `no_source`, naming what it fetches from.
#[tokio::test]
async fn a_clone_whose_origin_is_another_repo_is_refused() {
    let h = H::new("remote", |_, _| {});
    let other = h.s.root.join("acme/other.git");
    git(&h.s.clone, &["remote", "set-url", "origin", &other.to_string_lossy()]);
    let (a, _) = h.prepare(&h.s.first).await;
    let (reason, permanent, detail) = refusal(&h.answered(a).await);
    assert_eq!((reason.as_str(), permanent), ("no_source", true), "{detail}");
    assert!(detail.contains("acme/other"), "{detail}");
    assert_eq!(h.kinds(a), ["reserved", "prepare_failed"]);
}

/// The actual object format: a SHA-256 head for a SHA-1 clone is refused,
/// permanently, before any fetch.
#[tokio::test]
async fn a_head_in_another_object_format_is_refused() {
    let h = H::new("format", |_, _| {});
    let sha256 = GitOid::parse(&"ab".repeat(32)).unwrap();
    let (a, _) = h.prepare(&sha256).await;
    let (reason, permanent, detail) = refusal(&h.answered(a).await);
    assert_eq!((reason.as_str(), permanent), ("revision_unavailable", true), "{detail}");
    assert!(detail.contains("sha256") && detail.contains("sha1"), "{detail}");
}

/// A submodule: one the owner can fetch is checked out at the commit the
/// head names; one that isn't available here is refused by name
/// (`revision_unavailable`, retried elsewhere), and nothing is left. Git
/// refuses a local path's submodule unless `protocol.file.allow` says so,
/// which stands in for a remote this Mac can't reach.
#[tokio::test]
async fn a_submodule_is_checked_out_or_refused_by_name() {
    let h = H::new("submodule", |_, _| {});
    let lib = h.s.root.join("lib");
    std::fs::create_dir_all(&lib).unwrap();
    git(&lib, &["init", "-q", "-b", "main"]);
    std::fs::write(lib.join("lib.txt"), "lib\n").unwrap();
    git(&lib, &["add", "lib.txt"]);
    git(&lib, &["commit", "-q", "-m", "lib"]);
    let at = git(&lib, &["rev-parse", "HEAD"]);
    git(&h.s.seed, &["-c", "protocol.file.allow=always", "submodule", "add", "-q", &lib.to_string_lossy(), "vendor/lib"]);
    git(&h.s.seed, &["commit", "-q", "-m", "vendor/lib"]);
    git(&h.s.seed, &["push", "-q", "origin", "HEAD:main"]);
    let head = GitOid::parse(&git(&h.s.seed, &["rev-parse", "HEAD"])).unwrap();

    let (a, _) = h.prepare(&head).await;
    let (reason, permanent, detail) = refusal(&h.answered(a).await);
    assert_eq!((reason.as_str(), permanent), ("revision_unavailable", false), "{detail}");
    assert!(detail.contains("vendor/lib"), "{detail}");
    assert!(!h.w.ws_path(a).exists());
    assert_eq!(h.s.worktrees().len(), 1, "{:?}", h.s.worktrees());

    // The same head, where the owner's git may fetch it.
    let h2 = H::new("submodule-ok", |s, _| {
        s.workspace
            .env
            .extend([("GIT_CONFIG_COUNT", "1"), ("GIT_CONFIG_KEY_0", "protocol.file.allow"), ("GIT_CONFIG_VALUE_0", "always")].map(|(k, v)| (k.to_string(), v.to_string())));
    });
    git(&h2.s.clone, &["remote", "set-url", "origin", &h.s.origin.to_string_lossy()]);
    let (b, _) = h2.prepare(&head).await;
    let e = h2.answered(b).await;
    assert_eq!(e["type"], "prepared", "{e}");
    assert_eq!(git(&h2.w.ws_path(b).join("vendor/lib"), &["rev-parse", "HEAD"]), at);
    // And it goes whole when its attempt ends.
    h2.apply(Command::Settle(Settle { attempt: b, outcome: crate::execution::codes::Outcome::Exited, reason: ReasonCode::AgentExited, workspace: None })).await;
    assert_eq!(release(&h2.w).await.unwrap(), [h2.w.ws_path(b)]);
    assert!(!h2.w.ws_path(b).exists());
    assert_eq!(h2.s.worktrees().len(), 1, "{:?}", h2.s.worktrees());
}

/// A dirty pin: a head that doesn't check out clean on this Mac (two paths
/// that differ only in case, on a case-insensitive volume) is refused with
/// the paths, permanently here, never started dirty. On a case-sensitive
/// volume the same head is clean, and prepared.
#[tokio::test]
async fn a_head_that_doesnt_check_out_clean_here_is_refused() {
    let h = H::new("dirty", |_, _| {});
    let blob = |text: &str| {
        let p = h.s.root.join("blob");
        std::fs::write(&p, text).unwrap();
        git(&h.s.seed, &["hash-object", "-w", &p.to_string_lossy()])
    };
    let (a1, a2) = (blob("upper\n"), blob("lower\n"));
    git(&h.s.seed, &["update-index", "--add", "--cacheinfo", &format!("100644,{a1},Case.txt")]);
    git(&h.s.seed, &["update-index", "--add", "--cacheinfo", &format!("100644,{a2},case.txt")]);
    git(&h.s.seed, &["commit", "-q", "-m", "case"]);
    git(&h.s.seed, &["push", "-q", "origin", "HEAD:main"]);
    let head = GitOid::parse(&git(&h.s.seed, &["rev-parse", "HEAD"])).unwrap();
    let probe = h.s.root.join("CaseProbe");
    std::fs::write(&probe, "").unwrap();
    let insensitive = h.s.root.join("caseprobe").exists();

    let (a, _) = h.prepare(&head).await;
    let e = h.answered(a).await;
    if insensitive {
        let (reason, permanent, detail) = refusal(&e);
        assert_eq!((reason.as_str(), permanent), ("prepare_failed", true), "{detail}");
        assert!(detail.contains("doesn't check out clean") && detail.to_lowercase().contains("case.txt"), "{detail}");
        assert!(!h.w.ws_path(a).exists());
        assert_eq!(h.s.worktrees().len(), 1);
    } else {
        assert_eq!(e["type"], "prepared", "{e}");
    }
}

/// A stand-in git that dirties every worktree it adds: the clean check
/// refuses it, whatever the volume, and removes what it made.
#[tokio::test]
async fn a_worktree_that_comes_out_dirty_is_refused() {
    // `-C <clone> -c … -c … worktree add --quiet --detach <path> <head>`: the path is the 11th.
    let body = "if [ \"$7\" = worktree ] && [ \"$8\" = add ]; then {real} \"$@\" || exit $?; echo stray > \"${11}/stray.txt\"; exit 0; fi";
    let h = H::new("dirtied", |s, scratch| s.workspace.git = wrapper(&scratch.root, "git-dirty", &body.replace("{real}", &real_git())));
    let (a, _) = h.prepare(&h.s.first).await;
    let (reason, permanent, detail) = refusal(&h.answered(a).await);
    assert_eq!((reason.as_str(), permanent), ("prepare_failed", true), "{detail}");
    assert!(detail.contains("stray.txt"), "{detail}");
    assert!(!h.w.ws_path(a).exists());
    assert_eq!(h.s.worktrees().len(), 1);
}

/// Another git holding a lock in the owner's clone is `workspace_locked`,
/// retried, never permanent (M3r1-S15).
#[tokio::test]
async fn a_git_lock_in_the_clone_is_retryable() {
    let body = "[ \"$7\" = worktree ] && { echo \"fatal: Unable to create '$2/.git/index.lock': File exists.\" >&2; echo \"Another git process seems to be running in this repository\" >&2; exit 128; }";
    let h = H::new("locked", |s, scratch| s.workspace.git = wrapper(&scratch.root, "git-locked", body));
    let (a, _) = h.prepare(&h.s.first).await;
    let (reason, permanent, detail) = refusal(&h.answered(a).await);
    assert_eq!((reason.as_str(), permanent), ("workspace_locked", false), "{detail}");
    assert!(!h.w.ws_path(a).exists());
    let lock = GitError::Failed("fatal: Unable to create '/x/.git/shallow.lock': File exists.".into());
    assert!(lock.locked());
    assert!(!GitError::Failed("fatal: remote error: upload-pack: not our ref".into()).locked());
}

/// Fetches on one clone never overlap (M3r1-S15): two prepares of heads
/// the clone lacks, at once, each fetch logged as it starts and ends.
#[tokio::test]
async fn fetches_on_one_clone_are_serialized() {
    let body = "if [ \"$3\" = fetch ]; then echo start >> \"$WS_LOG\"; sleep 0.4; {real} \"$@\"; rc=$?; echo end >> \"$WS_LOG\"; exit $rc; fi";
    let h = H::new("serial", |s, scratch| {
        s.workspace.git = wrapper(&scratch.root, "git-slow-fetch", &body.replace("{real}", &real_git()));
        s.workspace.env.push(("WS_LOG".into(), scratch.root.join("fetches.log").to_string_lossy().into_owned()));
    });
    let one = h.s.push_apart("one", "one.txt", "1\n");
    let two = h.s.push_apart("two", "two.txt", "2\n");
    let (a, _) = h.prepare(&one).await;
    let (b, _) = h.prepare(&two).await;
    assert_eq!(h.answered(a).await["type"], "prepared");
    assert_eq!(h.answered(b).await["type"], "prepared");
    let log = std::fs::read_to_string(h.s.root.join("fetches.log")).unwrap();
    assert_eq!(log.lines().collect::<Vec<_>>(), ["start", "end", "start", "end"], "{log}");
}

// ---- release on every end (M3r1-S15) ---------------------------------------------

/// A prepared worktree, and its attempt.
async fn prepared(h: &H) -> (AttemptRef, OfferId) {
    let (a, offer) = h.prepare(&h.s.first).await;
    assert_eq!(h.answered(a).await["type"], "prepared");
    assert!(h.w.ws_path(a).is_dir());
    (a, offer)
}

/// `Settle` (the tracker's end of an embedded attempt) with no disposition
/// releases: the worktree goes, from the clone's list too.
#[tokio::test]
async fn a_settle_removes_its_worktree() {
    let h = H::new("settle", |_, _| {});
    let (a, _) = prepared(&h).await;
    let (b, _) = prepared(&h).await;
    assert!(release(&h.w).await.unwrap().is_empty(), "both are held");
    h.apply(Command::Settle(Settle { attempt: a, outcome: crate::execution::codes::Outcome::Exited, reason: ReasonCode::AgentExited, workspace: None })).await;
    assert_eq!(release(&h.w).await.unwrap(), [h.w.ws_path(a)]);
    assert!(!h.w.ws_path(a).exists() && h.w.ws_path(b).is_dir());
    assert_eq!(h.s.worktrees().len(), 2, "{:?}", h.s.worktrees());
    assert_eq!(h.listed(), [(b.to_string(), "held".to_string())]);
}

/// Every other end releases too, whatever said it: a Cancel before the
/// launch, `ReleaseOffer` (A3, A3w), a `Void` verdict, a receipt's end, a
/// new boot. A launched attempt's worktree stays.
#[tokio::test]
async fn every_end_releases_its_worktree() {
    let h = H::new("ends", |_, _| {});
    let (canceled, _) = prepared(&h).await;
    h.apply(Command::Cancel(Cancel { attempt: canceled, generation: None, reason: ReasonCode::CanceledByOwner, close_pane: true })).await;
    assert_eq!(h.last(canceled)["type"], "stopped");
    let (withdrawn, offer) = prepared(&h).await;
    h.apply(Command::ReleaseOffer(ReleaseOffer { offer, attempt: withdrawn })).await;
    assert_eq!(h.last(withdrawn)["type"], "declined");
    // `Welcome`'s Void and a receipt's end each end the reservation as these do.
    let (voided, offer) = prepared(&h).await;
    h.w.tx(|t| t.set_reservation(offer, ReservationState::Void)).unwrap();
    let (ended, offer) = prepared(&h).await;
    h.w.tx(|t| t.set_reservation(offer, ReservationState::Released)).unwrap();
    let (launched, offer) = prepared(&h).await;
    h.w.tx(|t| t.set_reservation(offer, ReservationState::Launched)).unwrap();
    let mut gone = release(&h.w).await.unwrap();
    gone.sort();
    let mut want: Vec<PathBuf> = [canceled, withdrawn, voided, ended].iter().map(|a| h.w.ws_path(*a)).collect();
    want.sort();
    assert_eq!(gone, want);
    assert_eq!(entries(&h.w.ws_root()).into_iter().map(|e| e.0).collect::<Vec<_>>(), [launched.to_string()]);
    assert_eq!(h.s.worktrees().len(), 2);

    // A new boot voids what never launched (§8.6 step 1); the launched one stays.
    let (held, _) = prepared(&h).await;
    let settings = h.w.settings.clone();
    let reopened = H::open(&h._dir.0, settings);
    assert_eq!(release(&reopened).await.unwrap(), [reopened.ws_path(held)]);
    assert!(reopened.ws_path(launched).is_dir());
}

/// A Cancel while the fetch is still running: `Stopped` ends it at once,
/// no `Prepared` follows, and the worktree the prepare goes on to make is
/// removed by the prepare itself.
#[tokio::test]
async fn a_cancel_while_preparing_leaves_nothing() {
    let body = "[ \"$3\" = fetch ] && sleep 0.5";
    let h = H::new("cancel", |s, scratch| s.workspace.git = wrapper(&scratch.root, "git-slow", body));
    let head = h.s.push("late.txt", "late\n");
    let (a, _) = h.prepare(&head).await;
    for _ in 0..200 {
        if h.kinds(a).contains(&"preparing".to_string()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    h.apply(Command::Cancel(Cancel { attempt: a, generation: None, reason: ReasonCode::CanceledByOwner, close_pane: true })).await;
    assert_eq!(h.kinds(a), ["reserved", "preparing", "stopped"]);
    // The prepare's own end: it finishes, says nothing, and removes what it made.
    for _ in 0..400 {
        if !making().contains(&h.w.ws_path(a)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!making().contains(&h.w.ws_path(a)));
    assert_eq!(h.kinds(a), ["reserved", "preparing", "stopped"]);
    assert!(!h.w.ws_path(a).exists());
    assert_eq!(h.s.worktrees().len(), 1, "{:?}", h.s.worktrees());
}

/// `retained` keeps a worktree for inspection: a look keeps it, and so
/// does the sweep for 7 days; then the sweep removes it and forgets the
/// keep.
#[tokio::test]
async fn a_retained_worktree_is_swept_after_seven_days() {
    let h = H::new("retained", |_, _| {});
    let (a, _) = prepared(&h).await;
    h.apply(Command::Settle(Settle {
        attempt: a,
        outcome: crate::execution::codes::Outcome::Failed,
        reason: ReasonCode::AgentExited,
        workspace: Some(WorkspaceDisposition::Retained),
    }))
    .await;
    assert!(release(&h.w).await.unwrap().is_empty());
    let listed = list(&h.w).unwrap();
    assert_eq!((listed[0].state.as_str(), listed[0].disposition), ("retained", Some(WorkspaceDisposition::Retained)));
    assert!(listed[0].bytes > 0);
    let clock = FakeClock::at(&crate::time::now_ms());
    clock.advance(6 * 24 * 3600 * 1000);
    assert!(sweep(&h.w, &clock).await.unwrap().is_empty());
    assert!(h.w.ws_path(a).is_dir());
    clock.advance(24 * 3600 * 1000 + 1000);
    assert_eq!(sweep(&h.w, &clock).await.unwrap(), [h.w.ws_path(a)]);
    assert!(!h.w.ws_path(a).exists());
    assert!(h.w.journal(|j| j.metas(KEEP_PREFIX)).unwrap().is_empty());
    assert_eq!(h.s.worktrees().len(), 1);
}

/// M4's `kept` (a lineage's handoff) is never swept by age.
#[tokio::test]
async fn a_kept_worktree_stays() {
    let h = H::new("kept", |_, _| {});
    let (a, _) = prepared(&h).await;
    h.apply(Command::Settle(Settle {
        attempt: a,
        outcome: crate::execution::codes::Outcome::Exited,
        reason: ReasonCode::AgentExited,
        workspace: Some(WorkspaceDisposition::Kept),
    }))
    .await;
    let clock = FakeClock::at(&crate::time::now_ms());
    clock.advance(30 * 24 * 3600 * 1000);
    assert!(sweep(&h.w, &clock).await.unwrap().is_empty());
    assert_eq!(h.listed(), [(a.to_string(), "kept".to_string())]);
}

/// The sweep removes what no journal row names (a folder nothing reserved,
/// a stray file, a link: never followed), forgets a keep whose worktree is
/// gone, and prunes the clone's record of a worktree removed by hand.
#[tokio::test]
async fn the_sweep_removes_what_nothing_names_and_prunes_the_clone() {
    let h = H::new("sweep", |_, _| {});
    let (a, _) = prepared(&h).await;
    let (b, offer) = prepared(&h).await;
    h.w.tx(|t| t.set_reservation(offer, ReservationState::Launched)).unwrap();
    // Removed by hand: the clone still lists it until a prune.
    std::fs::remove_dir_all(h.w.ws_path(a)).unwrap();
    assert_eq!(h.s.worktrees().len(), 3);
    let root = h.w.ws_root();
    std::fs::create_dir_all(root.join("leftover/deep")).unwrap();
    std::fs::write(root.join("stray.txt"), "x").unwrap();
    let outside = h.s.root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("keep.txt"), "mine").unwrap();
    std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
    let ghost = AttemptRef { run: RunId(random_id()), n: 2 };
    h.w.keep_workspace(ghost, Some(WorkspaceDisposition::Retained), &crate::time::now_ms()).unwrap();
    let clock = FakeClock::at(&crate::time::now_ms());
    let mut gone = sweep(&h.w, &clock).await.unwrap();
    gone.sort();
    assert_eq!(gone, [root.join("leftover"), root.join("link"), root.join("stray.txt")]);
    assert_eq!(entries(&root).into_iter().map(|e| e.0).collect::<Vec<_>>(), [b.to_string()]);
    assert!(outside.join("keep.txt").is_file(), "a link is removed, never followed");
    assert!(h.w.journal(|j| j.metas(KEEP_PREFIX)).unwrap().is_empty());
    assert_eq!(h.s.worktrees().len(), 2, "pruned: {:?}", h.s.worktrees());
}

/// The look runs by itself as attempts end: woken by `Settle`, which
/// journals no event, and by the events every other end journals.
#[tokio::test]
async fn the_running_look_removes_a_worktree_as_its_attempt_ends() {
    let h = H::new("run", |_, _| {});
    let (a, _) = prepared(&h).await;
    let (b, offer) = prepared(&h).await;
    let looks = tokio::spawn(run(h.w.clone()));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(h.w.ws_path(a).is_dir() && h.w.ws_path(b).is_dir());
    h.apply(Command::Settle(Settle { attempt: a, outcome: crate::execution::codes::Outcome::Exited, reason: ReasonCode::AgentExited, workspace: None })).await;
    h.apply(Command::ReleaseOffer(ReleaseOffer { offer, attempt: b })).await;
    for _ in 0..200 {
        if !h.w.ws_path(a).exists() && !h.w.ws_path(b).exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    looks.abort();
    assert!(!h.w.ws_path(a).exists() && !h.w.ws_path(b).exists());
}

/// What a receipt or `Stopped` says of a workspace: an isolated worktree
/// is released, a folder kept.
#[tokio::test]
async fn an_end_says_released_for_a_worktree_and_kept_for_a_folder() {
    let h = H::new("disposition", |_, _| {});
    let (a, _) = prepared(&h).await;
    assert_eq!(h.w.end_disposition(h.control, a), WorkspaceDisposition::Released);
    let folder = h.s.root.join("folder");
    std::fs::create_dir_all(&folder).unwrap();
    let (f, _) = h.offer_and_prepare(WorkspaceSpec::Folder { path: folder.to_string_lossy().into_owned() }, None).await;
    assert_eq!(h.last(f)["type"], "prepared");
    assert_eq!(h.w.end_disposition(h.control, f), WorkspaceDisposition::Kept);
}

// ---- the clones, and what's registered --------------------------------------------

#[test]
fn a_remote_names_its_repo_by_its_last_two_parts() {
    for url in ["git@github.com:acme/api.git", "https://github.com/acme/api", "https://github.com/Acme/API.git/", "ssh://git@host:22/acme/api.git", "/srv/git/acme/api.git"] {
        assert!(url_names_repo(url, "acme/api"), "{url}");
    }
    for url in ["git@github.com:acme/web.git", "https://github.com/dana/api", "api.git", ""] {
        assert!(!url_names_repo(url, "acme/api"), "{url}");
    }
}

/// The hub's clones are Build's and Review's configured checkouts: the
/// ones that exist, by a valid `owner/name`.
#[tokio::test]
async fn configured_clones_are_the_checkouts_that_exist() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-ws-config-{}", random_id().short())));
    std::fs::create_dir_all(dir.0.join("api")).unwrap();
    let review = dir.0.join("review.lua");
    let api = dir.0.join("api").display().to_string();
    let gone = dir.0.join("gone").display().to_string();
    std::fs::write(&review, format!("return {{ repos = {{ [\"acme/api\"] = {{ checkout = {api:?} }}, [\"acme/gone\"] = {{ checkout = {gone:?} }} }} }}\n")).unwrap();
    let _env = crate::settings::EnvGuard::set(&[
        ("WH_CONFIG", Some(&dir.0)),
        ("WH_SETTINGS", Some(&dir.0.join("settings.json"))),
        ("WH_REVIEW_CONFIG", Some(&review)),
        ("WH_BUILD_CONFIG", Some(&dir.0.join("build.lua"))),
    ]);
    assert_eq!(configured_clones(), [("acme/api".to_string(), dir.0.join("api"))].into());
    assert_eq!(crate::worker::link::configured_repos(), configured_clones().into_keys().collect(), "the repos registered are the clones resolved");
}

/// A change to the repos registers again (§18.11), read at most once a
/// minute.
#[tokio::test]
async fn the_repos_are_watched_for_a_change() {
    let h = H::new("watch", |_, _| {});
    let mut same = RepoWatch::new(["acme/api".to_string()].into());
    assert!(!same.changed(&h.w).await, "not read again within the minute");
    same.checked -= RepoWatch::EVERY;
    assert!(!same.changed(&h.w).await, "read, and the same");
    let mut changed = RepoWatch::new(["acme/api".to_string(), "acme/web".to_string()].into());
    assert!(!changed.changed(&h.w).await);
    changed.checked -= RepoWatch::EVERY;
    assert!(changed.changed(&h.w).await);
}

/// The agent runs in the attempt's own worktree (§18.11): an Activate
/// whose Launch names no folder (the control plane doesn't know the path)
/// gets it, and one naming another path, a path from another machine, is
/// refused.
#[tokio::test]
async fn an_activate_runs_its_agent_in_the_attempts_own_worktree() {
    use crate::execution::ids::{ActivationId, BindingId, CorrelationId};
    use crate::execution::wire::{Activate, Launch};
    let h = H::new("activate", |_, _| {});
    let launch = |cwd: &str| Launch { argv: vec!["claude".into()], env: Default::default(), unset: vec![], cwd: cwd.into(), then_deliver: None, token: false };
    let activate = |a: AttemptRef, binding, cwd: &str| {
        Command::Activate(Activate { attempt: a, activation: ActivationId(random_id()), binding, generation: 1, intent_revision: 3, ttl_ms: 60_000, launch: launch(cwd) })
    };
    for asked in ["", "own"] {
        let (a, _) = prepared(&h).await;
        let binding = BindingId(random_id());
        h.w.tx(|t| t.put_launch(h.control, a, binding, 1, 1, CorrelationId(random_id()), None)).unwrap();
        let own = h.w.ws_path(a).to_string_lossy().into_owned();
        h.apply(activate(a, binding, if asked == "own" { &own } else { asked })).await;
        let act = h.w.read(|t| t.latest_launch(binding)).unwrap().unwrap().activation.and_then(|x| x.activate).expect("journaled");
        assert_eq!(act.launch.cwd, own, "asked {asked:?}");
    }
    let (b, _) = prepared(&h).await;
    let binding = BindingId(random_id());
    h.w.tx(|t| t.put_launch(h.control, b, binding, 1, 1, CorrelationId(random_id()), None)).unwrap();
    h.apply(activate(b, binding, "/Users/someone-else/git/acme/api")).await;
    assert_eq!(h.last(b)["type"], "activation_refused");
    assert!(h.w.read(|t| t.latest_launch(binding)).unwrap().unwrap().activation.is_none());
    // A folder's Launch keeps its own folder.
    let folder = h.s.root.join("folder");
    std::fs::create_dir_all(&folder).unwrap();
    let (f, _) = h.offer_and_prepare(WorkspaceSpec::Folder { path: folder.to_string_lossy().into_owned() }, None).await;
    assert_eq!(h.w.launch_cwd(h.control, f, "/somewhere"), Some("/somewhere".to_string()));
}

/// A look that decided to remove a worktree checks again once it has the
/// clone's lock: one a prepare began making meanwhile stays.
#[tokio::test]
async fn a_look_never_removes_what_a_prepare_began_meanwhile() {
    let h = H::new("race", |_, _| {});
    let (a, offer) = prepared(&h).await;
    h.w.tx(|t| t.set_reservation(offer, ReservationState::Released)).unwrap();
    let lock = clone_lock(&h.s.clone);
    let held = lock.lock().await;
    let w = h.w.clone();
    let look = tokio::spawn(async move { release(&w).await });
    // The look waits on the clone's lock, its mind made up.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!look.is_finished());
    let making = Making::new(&h.w.ws_path(a));
    drop(held);
    assert!(look.await.unwrap().unwrap().is_empty());
    assert!(h.w.ws_path(a).is_dir());
    drop(making);
    assert_eq!(release(&h.w).await.unwrap(), [h.w.ws_path(a)]);
}
