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

/// The mirror as a test sets it: complete coverage, and each pane open
/// (here) or closed (gone).
#[derive(Default)]
struct Panes(Mutex<HashMap<String, Option<crate::worker::observe::PaneView>>>);

impl Panes {
    fn open(&self, block: &str) {
        let p = crate::worker::observe::PaneView { block: block.into(), session: "session:wh".into(), session_label: "wheelhouse".into(), current: true, ..Default::default() };
        self.0.lock().unwrap().insert(block.into(), Some(p));
    }

    /// The mirror can't say: its server isn't followed now.
    fn unknown(&self, block: &str) {
        self.0.lock().unwrap().insert(block.into(), None);
    }

    fn close(&self, block: &str) {
        self.0.lock().unwrap().remove(block);
    }
}

impl crate::worker::observe::Observe for Panes {
    fn coverage(&self) -> crate::mirror::Coverage {
        crate::mirror::Coverage::Complete
    }
    fn connected(&self) -> bool {
        true
    }
    fn pane(&self, block: &str) -> crate::worker::observe::Seen {
        match self.0.lock().unwrap().get(block) {
            Some(Some(p)) => crate::worker::observe::Seen::Here(p.clone()),
            Some(None) => crate::worker::observe::Seen::Unknown,
            None => crate::worker::observe::Seen::Gone,
        }
    }
    fn panes(&self) -> Vec<crate::worker::observe::PaneView> {
        self.0.lock().unwrap().values().flatten().cloned().collect()
    }
}

struct H {
    _dir: crate::hub::TestDir,
    s: Scratch,
    w: Worker,
    panes: Arc<Panes>,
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
        let panes = Arc::new(Panes::default());
        let w = H::open(&dir.0, settings, panes.clone());
        H { _dir: dir, s, w, panes, control: ControlId(random_id()), seq: Mutex::new(0) }
    }

    fn open(dir: &Path, settings: WorkerSettings, panes: Arc<Panes>) -> Worker {
        Worker::open(&dir.join("worker"), settings, panes, crate::worker::rex::RexAdapter::open(Default::default())).unwrap()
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
        let (a, offer) = self.offer(ws, None).await;
        self.apply(Command::Prepare(Prepare { offer, attempt: a, source, inputs: vec![], lease_ms: 120_000, checkpoint: None, lineage_generation: None })).await;
        (a, offer)
    }

    /// Offer an attempt with `ws`, under `key` or the one §3.8 gives it.
    async fn offer(&self, ws: WorkspaceSpec, key: Option<&str>) -> (AttemptRef, OfferId) {
        let a = AttemptRef { run: RunId(random_id()), n: 1 };
        let offer = OfferId(random_id());
        let key = match (&ws, key) {
            (_, Some(k)) => k.replace("<a>", &a.to_string()).replace("<run>", &a.run.hex()),
            (WorkspaceSpec::Git { repo, mode, .. }, None) => format!("git:{repo}:{}:{a}", word(mode)),
            (WorkspaceSpec::Folder { path }, None) => format!("folder:{}:{path}", self.w.worker),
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
            if done && !making().contains(&a) {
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
    let refused = |s: Option<&CodeSource>, repo: &str, mode| check(s, repo, mode, &[], None).map_err(|r| (r.reason, r.permanent)).err();
    assert_eq!(refused(Some(&clone("acme/api")), "acme/api", IsolationMode::Isolated), None);
    assert_eq!(refused(Some(&clone("acme/api")), "acme/api", IsolationMode::Writable), None);
    assert_eq!(refused(Some(&clone("acme/api")), "acme/api", IsolationMode::Blind), None);
    let bundle = CodeSource::Bundle { digest: Digest::of(b"bundle"), bytes: 6, refs: Default::default(), base: None };
    assert_eq!(refused(Some(&bundle), "acme/api", IsolationMode::Isolated), None);
    assert_eq!(refused(None, "acme/api", IsolationMode::Isolated), Some((ReasonCode::NoSource, true)));
    assert_eq!(refused(Some(&clone("acme/web")), "acme/api", IsolationMode::Isolated), Some((ReasonCode::NoSource, true)));
    for bad in ["../api", "acme/..", "/etc/passwd", "acme", "acme/api/x", "acme/a b", ""] {
        assert_eq!(refused(Some(&clone(bad)), bad, IsolationMode::Isolated), Some((ReasonCode::NoSource, true)), "{bad:?}");
    }
}

/// A missing source or a folder that isn't on this Mac is refused by Prepare (A6r).
#[tokio::test]
async fn a_mode_or_source_this_worker_doesnt_take_is_refused_by_its_prepare() {
    let h = H::new("modes", |_, _| {});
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
    // `… worktree add --quiet --detach <path> <head>`: the path follows `--detach`.
    let body = "case \" $* \" in *\" worktree add \"*) {real} \"$@\" || exit $?; next=; for x; do [ -n \"$next\" ] && { wt=$x; break; }; [ \"$x\" = --detach ] && next=1; done; echo stray > \"$wt/stray.txt\"; exit 0;; esac";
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
    let body = "case \" $* \" in *\" worktree add \"*) { echo \"fatal: Unable to create '$2/.git/index.lock': File exists.\" >&2; echo \"Another git process seems to be running in this repository\" >&2; exit 128; };; esac";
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
    let body = "case \" $* \" in *\" fetch \"*) echo start >> \"$WS_LOG\"; sleep 0.4; {real} \"$@\"; rc=$?; echo end >> \"$WS_LOG\"; exit $rc;; esac";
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
    let reopened = H::open(&h._dir.0, settings, h.panes.clone());
    assert_eq!(release(&reopened).await.unwrap(), [reopened.ws_path(held)]);
    assert!(reopened.ws_path(launched).is_dir());
}

/// A Cancel while the fetch is still running: `Stopped` ends it at once,
/// no `Prepared` follows, and the worktree the prepare goes on to make is
/// removed by the prepare itself.
#[tokio::test]
async fn a_cancel_while_preparing_leaves_nothing() {
    let body = "case \" $* \" in *\" fetch \"*) sleep 0.5;; esac";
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
        if !making().contains(&a) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!making().contains(&a));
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

/// The sweep removes only what the worker made and nothing names (S3, S1):
/// a link where a worktree was (the link alone, never followed), and the
/// clone's entry for a worktree removed by hand. A name that isn't an
/// attempt's, or an attempt this journal never reserved, is left; a keep
/// whose worktree is gone is forgotten.
#[tokio::test]
async fn the_sweep_removes_only_what_the_worker_made() {
    let h = H::new("sweep", |_, _| {});
    let (gone, offer) = prepared(&h).await;
    h.w.tx(|t| t.set_reservation(offer, ReservationState::Released)).unwrap();
    // Removed by hand: the clone still lists it until its entry is dropped.
    std::fs::remove_dir_all(h.w.ws_path(gone)).unwrap();
    let (b, offer) = prepared(&h).await;
    h.w.tx(|t| t.set_reservation(offer, ReservationState::Launched)).unwrap();
    assert_eq!(h.s.worktrees().len(), 3);
    let root = h.w.ws_root();
    std::fs::create_dir_all(root.join("leftover/deep")).unwrap();
    std::fs::write(root.join("stray.txt"), "x").unwrap();
    let outside = h.s.root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("keep.txt"), "mine").unwrap();
    std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
    // A link under an attempt's name this worker reserved and ended.
    let (linked, offer) = h.offer(H::git_spec("acme/api", &h.s.first, IsolationMode::Isolated), None).await;
    h.w.tx(|t| t.set_reservation(offer, ReservationState::Released)).unwrap();
    std::os::unix::fs::symlink(&outside, h.w.ws_path(linked)).unwrap();
    // An attempt's name this journal never reserved.
    let foreign = AttemptRef { run: RunId(random_id()), n: 1 };
    std::fs::create_dir_all(h.w.ws_path(foreign)).unwrap();
    let ghost = AttemptRef { run: RunId(random_id()), n: 2 };
    let keep = serde_json::to_string(&Keep { disposition: WorkspaceDisposition::Retained, at: crate::time::now_ms() }).unwrap();
    h.w.journal(|j| j.set_meta(&keep_key(ghost), &keep)).unwrap();
    let clock = FakeClock::at(&crate::time::now_ms());
    assert_eq!(sweep(&h.w, &clock).await.unwrap(), [h.w.ws_path(linked)]);
    let mut left: Vec<String> = entries(&root).into_iter().map(|e| e.0).collect();
    left.sort();
    let mut want = vec![b.to_string(), foreign.to_string(), "leftover".to_string(), "link".to_string(), "stray.txt".to_string()];
    want.sort();
    assert_eq!(left, want);
    let states: BTreeMap<String, String> = list(&h.w).unwrap().into_iter().map(|s| (Path::new(&s.path).file_name().unwrap().to_string_lossy().into_owned(), s.state)).collect();
    assert_eq!((states["stray.txt"].as_str(), states[&b.to_string()].as_str(), states[&foreign.to_string()].as_str()), ("foreign", "launched", "ended"));
    assert!(outside.join("keep.txt").is_file(), "a link is removed, never followed");
    assert!(h.w.journal(|j| j.metas(KEEP_PREFIX)).unwrap().is_empty());
    let listed = h.s.worktrees();
    assert_eq!(listed.len(), 2, "its own entry dropped: {listed:?}");
    assert!(!listed.iter().any(|w| w.ends_with(&gone.to_string())));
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
        Command::Activate(Activate {
            attempt: a,
            activation: ActivationId(random_id()),
            binding,
            generation: 1,
            intent_revision: 3,
            ttl_ms: 60_000,
            launch: launch(cwd),
            results: vec![],
            docket: None,
            lineage_generation: None,
        })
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
    let lock = clone_lock(&common_dir_of(&h.s.clone).unwrap());
    let held = lock.lock().await;
    let w = h.w.clone();
    let look = tokio::spawn(async move { release(&w).await });
    // The look waits on the clone's lock, its mind made up.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!look.is_finished());
    let making = Making::new(a);
    drop(held);
    assert!(look.await.unwrap().unwrap().is_empty());
    assert!(h.w.ws_path(a).is_dir());
    drop(making);
    assert_eq!(release(&h.w).await.unwrap(), [h.w.ws_path(a)]);
}

// ---- round 2: delete only what the worker made, never while it's in use ----

fn settle(a: AttemptRef, reason: ReasonCode, workspace: Option<WorkspaceDisposition>) -> Command {
    Command::Settle(Settle { attempt: a, outcome: crate::execution::codes::Outcome::Exited, reason, workspace })
}

/// The attempt's pane, made: its launch with a block, its reservation
/// launched, and the pane open in the mirror.
fn in_a_pane(h: &H, a: AttemptRef, offer: OfferId, block: &str) {
    use crate::execution::ids::{BindingId, CorrelationId};
    use crate::execution::journal::CreateOutcome;
    let binding = BindingId(random_id());
    h.w.tx(|t| {
        t.put_launch(h.control, a, binding, 1, 1, CorrelationId(random_id()), None)?;
        t.set_create(binding, 1, &CreateOutcome::Created { session: "session:wh".into(), window: None, block: block.into() })?;
        t.set_reservation(offer, ReservationState::Launched)
    })
    .unwrap();
    h.panes.open(block);
}

/// B1: however the attempt ended (`/clear` or another session's resume,
/// a cancel that keeps the pane, `wh leave`, a join elsewhere, or an end
/// that releases), its worktree stays while its pane is open, or while the
/// mirror can't say, and goes once the pane is shown closed.
#[tokio::test]
async fn a_worktree_stays_while_its_pane_is_open() {
    let h = H::new("pane", |_, _| {});
    let ends = [
        (ReasonCode::NewSession, None),
        (ReasonCode::CanceledByOwner, None),
        (ReasonCode::Left, None),
        (ReasonCode::JoinedElsewhere, None),
        (ReasonCode::AgentExited, Some(WorkspaceDisposition::Released)),
    ];
    let mut held = Vec::new();
    for (i, (reason, d)) in ends.into_iter().enumerate() {
        let (a, offer) = prepared(&h).await;
        let block = format!("block:{i}");
        in_a_pane(&h, a, offer, &block);
        h.apply(settle(a, reason, d)).await;
        held.push((a, block));
    }
    assert!(release(&h.w).await.unwrap().is_empty(), "every pane is open");
    assert!(list(&h.w).unwrap().iter().all(|s| s.state == "in_use"), "{:?}", list(&h.w).unwrap());
    let clock = FakeClock::at(&crate::time::now_ms());
    clock.advance(8 * 24 * 3600 * 1000);
    assert!(sweep(&h.w, &clock).await.unwrap().is_empty(), "nor does the sweep take one");
    let (fog, _) = held[0].clone();
    h.panes.unknown(&held[0].1);
    assert!(release(&h.w).await.unwrap().is_empty(), "a pane the mirror can't see may be open");
    for (a, block) in &held {
        assert!(h.w.ws_path(*a).is_dir());
        h.panes.close(block);
        assert_eq!(release(&h.w).await.unwrap(), [h.w.ws_path(*a)], "gone once {block} closed");
    }
    assert!(!h.w.ws_path(fog).exists());
    assert_eq!(h.s.worktrees().len(), 1);
}

/// B1: the pane's close is what lets the worktree go: the running look
/// removes it within seconds of the close, not before.
#[tokio::test]
async fn a_worktree_goes_soon_after_its_pane_closes() {
    let h = H::new("pane-run", |_, _| {});
    let (a, offer) = prepared(&h).await;
    in_a_pane(&h, a, offer, "block:7");
    h.apply(settle(a, ReasonCode::NewSession, None)).await;
    let looks = tokio::spawn(run(h.w.clone()));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(h.w.ws_path(a).is_dir(), "kept while its pane is open");
    h.panes.close("block:7");
    for _ in 0..200 {
        if !h.w.ws_path(a).exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    looks.abort();
    assert!(!h.w.ws_path(a).exists(), "removed after its pane closed");
}

/// S2: a link where a worktree was is removed, never followed: the
/// owner's own worktree it points at stays, with its uncommitted work.
#[tokio::test]
async fn a_link_in_ws_is_never_followed() {
    let h = H::new("link", |_, _| {});
    let owner = h.s.root.join("owner-feature");
    git(&h.s.clone, &["worktree", "add", "-q", "-b", "feature", &owner.to_string_lossy()]);
    std::fs::write(owner.join("wip.txt"), "uncommitted\n").unwrap();
    let (a, _) = prepared(&h).await;
    let p = h.w.ws_path(a);
    git(&h.s.clone, &["worktree", "remove", "--force", &p.to_string_lossy()]);
    std::os::unix::fs::symlink(&owner, &p).unwrap();
    h.apply(settle(a, ReasonCode::AgentExited, None)).await;
    assert_eq!(release(&h.w).await.unwrap(), std::slice::from_ref(&p));
    assert!(std::fs::symlink_metadata(&p).is_err(), "the link went");
    assert_eq!(std::fs::read_to_string(owner.join("wip.txt")).unwrap(), "uncommitted\n");
    assert_eq!(h.s.worktrees().len(), 2, "the owner's worktree is still the clone's: {:?}", h.s.worktrees());
}

/// S2: a folder that git would remove as some other worktree, or as a
/// worktree of a clone that isn't configured here, is left alone.
#[tokio::test]
async fn a_worktree_git_registered_elsewhere_is_left_alone() {
    let h = H::new("elsewhere", |_, _| {});
    let owner = h.s.root.join("owner-feature");
    git(&h.s.clone, &["worktree", "add", "-q", "-b", "feature", &owner.to_string_lossy()]);
    std::fs::write(owner.join("wip.txt"), "uncommitted\n").unwrap();
    // Its `.git` names the owner's worktree's entry.
    let (a, offer) = prepared(&h).await;
    std::fs::copy(owner.join(".git"), h.w.ws_path(a).join(".git")).unwrap();
    h.w.tx(|t| t.set_reservation(offer, ReservationState::Released)).unwrap();
    // A worktree of another repo, under an attempt this worker reserved.
    let other = h.s.root.join("other");
    std::fs::create_dir_all(&other).unwrap();
    git(&other, &["init", "-q", "-b", "main"]);
    git(&other, &["commit", "-q", "--allow-empty", "-m", "other"]);
    let (b, offer) = h.offer(H::git_spec("acme/api", &h.s.first, IsolationMode::Isolated), None).await;
    h.w.tx(|t| t.set_reservation(offer, ReservationState::Released)).unwrap();
    std::fs::create_dir_all(h.w.ws_root()).unwrap();
    git(&other, &["worktree", "add", "-q", "--detach", &h.w.ws_path(b).to_string_lossy()]);
    assert!(release(&h.w).await.unwrap().is_empty());
    assert!(h.w.ws_path(a).is_dir() && h.w.ws_path(b).is_dir());
    assert_eq!(std::fs::read_to_string(owner.join("wip.txt")).unwrap(), "uncommitted\n");
    assert_eq!(git(&other, &["worktree", "list", "--porcelain"]).lines().filter(|l| l.starts_with("worktree ")).count(), 2);
}

/// S1: no blanket prune. The owner's worktree on a volume that's away
/// keeps its entry (its branch, its staged work); only this worker's own
/// entries go.
#[tokio::test]
async fn only_the_workers_own_worktree_entries_are_dropped() {
    let h = H::new("prune", |_, _| {});
    let vol = h.s.root.join("vol");
    std::fs::create_dir_all(&vol).unwrap();
    let owner = vol.join("owner-feature");
    git(&h.s.clone, &["worktree", "add", "-q", "-b", "feature", &owner.to_string_lossy()]);
    std::fs::write(owner.join("wip.txt"), "staged\n").unwrap();
    git(&owner, &["add", "wip.txt"]);
    let away = h.s.root.join("vol.away");
    std::fs::rename(&vol, &away).unwrap();
    let (a, _) = prepared(&h).await;
    h.apply(settle(a, ReasonCode::AgentExited, None)).await;
    let (b, offer) = prepared(&h).await;
    std::fs::remove_dir_all(h.w.ws_path(b)).unwrap();
    h.w.tx(|t| t.set_reservation(offer, ReservationState::Released)).unwrap();
    assert_eq!(release(&h.w).await.unwrap(), [h.w.ws_path(a)]);
    let clock = FakeClock::at(&crate::time::now_ms());
    sweep(&h.w, &clock).await.unwrap();
    std::fs::rename(&away, &vol).unwrap();
    assert_eq!(git(&owner, &["diff", "--cached", "--name-only"]), "wip.txt", "the owner's staged work is still there");
    let listed = h.s.worktrees();
    assert_eq!(listed.len(), 2, "{listed:?}");
    assert!(listed.iter().any(|w| w.ends_with("owner-feature")));
}

/// S3: a `ws/` that's a link (moved to a bigger disk) is never swept,
/// and nothing is prepared into it.
#[tokio::test]
async fn a_linked_ws_root_is_never_used() {
    let h = H::new("rootlink", |_, _| {});
    let big = h.s.root.join("BigDisk");
    std::fs::create_dir_all(big.join("photos")).unwrap();
    std::fs::write(big.join("photos/a.jpg"), "a").unwrap();
    std::fs::write(big.join("notes.txt"), "mine").unwrap();
    let root = h.w.ws_root();
    let _ = std::fs::remove_dir_all(&root);
    std::os::unix::fs::symlink(&big, &root).unwrap();
    let (a, _) = h.prepare(&h.s.first).await;
    let (reason, _, detail) = refusal(&h.answered(a).await);
    assert_eq!(reason, "prepare_failed", "{detail}");
    let clock = FakeClock::at(&crate::time::now_ms());
    assert!(sweep(&h.w, &clock).await.unwrap().is_empty());
    assert!(release(&h.w).await.unwrap().is_empty());
    assert!(big.join("photos/a.jpg").is_file() && big.join("notes.txt").is_file());
    assert!(!big.join(a.to_string()).exists());
}

/// S4: a `worktree add` killed mid-checkout (a timeout, the hub stopping)
/// leaves a locked entry. It's the worker's own, so it goes.
#[tokio::test]
async fn a_killed_worktree_add_leaves_no_entry_behind() {
    let real = real_git();
    let body = format!("case \" $* \" in *\" worktree add \"*) {real} \"$@\" & pid=$!; sleep 1; kill -9 $pid; echo killed >&2; exit 137;; esac");
    let h = H::new("killed", |s, scratch| {
        s.workspace.git = wrapper(&scratch.root, "git-killed", &body);
        s.workspace.env.extend(
            [
                ("GIT_CONFIG_COUNT", "2"),
                ("GIT_CONFIG_KEY_0", "filter.slow.smudge"),
                ("GIT_CONFIG_VALUE_0", "sleep 3; cat"),
                ("GIT_CONFIG_KEY_1", "filter.slow.clean"),
                ("GIT_CONFIG_VALUE_1", "cat"),
            ]
            .map(|(k, v)| (k.to_string(), v.to_string())),
        );
    });
    h.s.push(".gitattributes", "*.slow filter=slow\n");
    let head = h.s.push("a.slow", "slow\n");
    let (a, _) = h.prepare(&head).await;
    assert_eq!(refusal(&h.answered(a).await).0, "prepare_failed");
    let clock = FakeClock::at(&crate::time::now_ms());
    sweep(&h.w, &clock).await.unwrap();
    assert!(!h.w.ws_path(a).exists());
    assert_eq!(h.s.worktrees().len(), 1, "no entry left, locked or not: {:?}", h.s.worktrees());
}

/// S5: a second Prepare for an offer being prepared, or prepared already
/// (bound or not), is ignored: the worktree isn't touched again, and the
/// reservation stands.
#[tokio::test]
async fn a_second_prepare_never_touches_the_worktree() {
    let body = "case \" $* \" in *\" worktree add \"*) sleep 0.6;; esac";
    let h = H::new("again", |s, scratch| s.workspace.git = wrapper(&scratch.root, "git-slow-add", body));
    let (a, offer) = h.prepare(&h.s.first).await;
    let again = || {
        Command::Prepare(Prepare {
            offer,
            attempt: a,
            source: Some(CodeSource::LocalClone { repo: "acme/api".into() }),
            inputs: vec![],
            lease_ms: 120_000,
            checkpoint: None,
            lineage_generation: None,
        })
    };
    for _ in 0..400 {
        if h.kinds(a).iter().any(|k| k == "preparing") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    h.apply(again()).await;
    assert_eq!(h.answered(a).await["type"], "prepared");
    let mark = h.w.ws_path(a).join("agent-wrote-this.txt");
    std::fs::write(&mark, "x").unwrap();
    h.apply(again()).await;
    assert_eq!(h.state(offer), ReservationState::Held);
    h.w.tx(|t| t.set_reservation(offer, ReservationState::Launched)).unwrap();
    h.apply(again()).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(h.kinds(a), ["reserved", "preparing", "prepared"]);
    assert_eq!(h.state(offer), ReservationState::Launched);
    assert!(mark.is_file(), "the prepared worktree wasn't made again");
}

/// A bare repo at `root/acme/<name>.git` with one commit.
fn bare_with_commit(root: &Path, name: &str) -> PathBuf {
    let bare = root.join(format!("acme/{name}.git"));
    std::fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "-q", "--bare", "-b", "main"]);
    let seed = root.join(format!("{name}-seed"));
    std::fs::create_dir_all(&seed).unwrap();
    git(&seed, &["init", "-q", "-b", "main"]);
    std::fs::write(seed.join(format!("{name}.txt")), "1\n").unwrap();
    git(&seed, &["add", "."]);
    git(&seed, &["commit", "-q", "-m", "1"]);
    git(&seed, &["push", "-q", &bare.to_string_lossy(), "HEAD:main"]);
    bare
}

const FILE_OK: [(&str, &str); 3] = [("GIT_CONFIG_COUNT", "1"), ("GIT_CONFIG_KEY_0", "protocol.file.allow"), ("GIT_CONFIG_VALUE_0", "always")];

/// S6: a submodule is checked out without a word to the owner's
/// `.git/config` (no `submodule init`), its relative URL resolved against
/// the clone's origin.
#[tokio::test]
async fn a_submodule_never_writes_the_owners_config() {
    let h = H::new("subconfig", |s, _| s.workspace.env.extend(FILE_OK.map(|(k, v)| (k.to_string(), v.to_string()))));
    bare_with_commit(&h.s.root, "lib");
    git(&h.s.seed, &["-c", "protocol.file.allow=always", "submodule", "add", "-q", "../lib.git", "vendor/lib"]);
    git(&h.s.seed, &["commit", "-q", "-m", "vendor/lib"]);
    git(&h.s.seed, &["push", "-q", "origin", "HEAD:main"]);
    let head = GitOid::parse(&git(&h.s.seed, &["rev-parse", "HEAD"])).unwrap();
    let before = std::fs::read_to_string(h.s.clone.join(".git/config")).unwrap();
    let (a, _) = h.prepare(&head).await;
    let e = h.answered(a).await;
    assert_eq!(e["type"], "prepared", "{e}");
    assert!(h.w.ws_path(a).join("vendor/lib/lib.txt").is_file());
    assert_eq!(std::fs::read_to_string(h.s.clone.join(".git/config")).unwrap(), before, "the owner's config is as it was");
    h.apply(settle(a, ReasonCode::AgentExited, None)).await;
    assert_eq!(release(&h.w).await.unwrap(), [h.w.ws_path(a)]);
    assert_eq!(std::fs::read_to_string(h.s.clone.join(".git/config")).unwrap(), before);
}

/// S7: isolation comes from the offered workspace: a Git workspace offered
/// under any key but `git:<repo>:isolated:<attempt>`, or a folder under a
/// `git:` key, is declined, and nothing is reserved.
#[tokio::test]
async fn a_workspace_offered_under_another_key_is_declined() {
    let h = H::new("keys", |_, _| {});
    let git_ws = H::git_spec("acme/api", &h.s.first, IsolationMode::Isolated);
    for key in ["folder:x:/elsewhere", "git:acme/api:<run>", "git:acme/web:isolated:<a>", "git:acme/api:isolated:0123456789abcdef0123456789abcdef.1"] {
        let (a, offer) = h.offer(git_ws.clone(), Some(key)).await;
        let e = h.last(a);
        assert_eq!((e["type"].as_str(), e["permanent"].as_bool()), (Some("declined"), Some(true)), "{key}: {e}");
        assert!(h.w.read(|t| t.reservation(offer)).unwrap().is_none(), "{key}");
    }
    let folder = h.s.root.join("folder");
    std::fs::create_dir_all(&folder).unwrap();
    let (f, _) = h.offer(WorkspaceSpec::Folder { path: folder.to_string_lossy().into_owned() }, Some("git:acme/api:isolated:<a>")).await;
    assert_eq!(h.last(f)["type"], "declined");
}

/// N1: the fetch never recurses into the owner's submodules, nor runs
/// their maintenance.
#[tokio::test]
async fn the_fetch_never_touches_the_owners_submodules() {
    let h = H::new("subfetch", |s, _| s.workspace.env.extend(FILE_OK.map(|(k, v)| (k.to_string(), v.to_string()))));
    let lib = bare_with_commit(&h.s.root, "lib");
    git(&h.s.seed, &["-c", "protocol.file.allow=always", "submodule", "add", "-q", &lib.to_string_lossy(), "vendor/lib"]);
    git(&h.s.seed, &["commit", "-q", "-m", "vendor/lib"]);
    git(&h.s.seed, &["push", "-q", "origin", "HEAD:main"]);
    git(&h.s.clone, &["pull", "-q", "--ff-only"]);
    git(&h.s.clone, &["-c", "protocol.file.allow=always", "submodule", "update", "-q", "--init"]);
    let sub = h.s.clone.join("vendor/lib");
    // lib moves on, with a new branch, and the superproject follows it.
    let libseed = h.s.root.join("lib-seed");
    std::fs::write(libseed.join("lib.txt"), "2\n").unwrap();
    git(&libseed, &["commit", "-q", "-am", "2"]);
    git(&libseed, &["push", "-q", &lib.to_string_lossy(), "HEAD:main", "HEAD:refs/heads/extra"]);
    git(&h.s.seed.join("vendor/lib"), &["-c", "protocol.file.allow=always", "pull", "-q", "origin", "main"]);
    git(&h.s.seed, &["commit", "-q", "-am", "bump"]);
    git(&h.s.seed, &["push", "-q", "origin", "HEAD:main"]);
    let head = GitOid::parse(&git(&h.s.seed, &["rev-parse", "HEAD"])).unwrap();
    let before = git(&sub, &["for-each-ref", "--format=%(refname) %(objectname)"]);
    let (a, _) = h.prepare(&head).await;
    assert_eq!(h.answered(a).await["type"], "prepared");
    assert_eq!(git(&sub, &["for-each-ref", "--format=%(refname) %(objectname)"]), before, "the owner's submodule refs didn't move");
}

/// N2: the owner's `worktree.useRelativePaths` never changes their repo's
/// format: the worker's worktree is made with absolute paths.
#[tokio::test]
async fn the_owners_repo_format_never_changes() {
    let h = H::new("relpaths", |_, _| {});
    git(&h.s.clone, &["config", "worktree.useRelativePaths", "true"]);
    let before = std::fs::read_to_string(h.s.clone.join(".git/config")).unwrap();
    let (a, _) = h.prepare(&h.s.first).await;
    assert_eq!(h.answered(a).await["type"], "prepared");
    assert_eq!(std::fs::read_to_string(h.s.clone.join(".git/config")).unwrap(), before);
    h.apply(settle(a, ReasonCode::AgentExited, None)).await;
    assert_eq!(release(&h.w).await.unwrap(), [h.w.ws_path(a)]);
    assert_eq!(h.s.worktrees().len(), 1);
}

/// N3: a keep counts only when this control plane's own attempt is the
/// one kept; and a kept worktree ages out after 7 days too, unless its
/// pane is still open.
#[tokio::test]
async fn a_keep_is_the_attempts_own_and_ages_out() {
    let h = H::new("keeps", |_, _| {});
    let (a, _) = prepared(&h).await;
    let other = ControlId(random_id());
    let c = h.cmd(settle(a, ReasonCode::AgentExited, Some(WorkspaceDisposition::Retained)));
    h.w.apply(other, &c).await.unwrap();
    h.apply(settle(a, ReasonCode::AgentExited, None)).await;
    assert_eq!(release(&h.w).await.unwrap(), [h.w.ws_path(a)], "another control plane's keep doesn't count");
    let (k, _) = prepared(&h).await;
    h.apply(settle(k, ReasonCode::AgentExited, Some(WorkspaceDisposition::Kept))).await;
    let (open, offer) = prepared(&h).await;
    in_a_pane(&h, open, offer, "block:k");
    h.apply(settle(open, ReasonCode::AgentExited, Some(WorkspaceDisposition::Kept))).await;
    let clock = FakeClock::at(&crate::time::now_ms());
    clock.advance(6 * 24 * 3600 * 1000);
    assert!(sweep(&h.w, &clock).await.unwrap().is_empty());
    clock.advance(24 * 3600 * 1000 + 1000);
    assert_eq!(sweep(&h.w, &clock).await.unwrap(), [h.w.ws_path(k)]);
    assert!(h.w.ws_path(open).is_dir(), "its pane is open");
}

/// N5: no ssh passphrase can prompt and hold the clone's lock: the fetch
/// runs ssh in batch mode, keeping the owner's own ssh command.
#[tokio::test]
async fn a_fetch_never_waits_on_an_ssh_prompt() {
    let body = "case \" $* \" in *\" fetch \"*) echo \"$GIT_SSH_COMMAND\" >> \"$WS_LOG\";; esac";
    let h = H::new("batch", |s, scratch| {
        s.workspace.git = wrapper(&scratch.root, "git-ssh-log", body);
        s.workspace.env.push(("WS_LOG".into(), scratch.root.join("ssh.log").to_string_lossy().into_owned()));
    });
    let head = h.s.push("one.txt", "1\n");
    let (a, _) = h.prepare(&head).await;
    assert_eq!(h.answered(a).await["type"], "prepared");
    git(&h.s.clone, &["config", "core.sshCommand", "ssh -i ~/.ssh/acme"]);
    let head = h.s.push("two.txt", "2\n");
    let (b, _) = h.prepare(&head).await;
    assert_eq!(h.answered(b).await["type"], "prepared");
    let log = std::fs::read_to_string(h.s.root.join("ssh.log")).unwrap();
    assert_eq!(log.lines().collect::<Vec<_>>(), ["ssh -o BatchMode=yes", "ssh -i ~/.ssh/acme -o BatchMode=yes"], "{log}");
}

/// N5: below the free space `ws/`'s volume keeps, no worktree is made:
/// `disk_low`, retried, and nothing is left.
#[tokio::test]
async fn a_worktree_needs_its_free_space() {
    let h = H::new("disk", |s, _| s.workspace.min_disk_mb = u64::MAX);
    let (a, offer) = h.prepare(&h.s.first).await;
    let (reason, permanent, detail) = refusal(&h.answered(a).await);
    assert_eq!((reason.as_str(), permanent), ("disk_low", false), "{detail}");
    assert!(!h.w.ws_path(a).exists());
    assert_eq!(h.state(offer), ReservationState::Released);
    assert_eq!(h.s.worktrees().len(), 1);
}

/// N4: a configured clone that's itself a linked worktree (the owner's
/// second checkout) works, and its lock is by the common git dir it
/// shares with the main checkout: the same lock a removal takes.
#[tokio::test]
async fn a_clone_that_is_a_linked_worktree_shares_its_lock() {
    let linked = Arc::new(Mutex::new(PathBuf::new()));
    let l2 = linked.clone();
    let h = H::new("linked", move |s, scratch| {
        let second = scratch.root.join("second");
        git(&scratch.clone, &["worktree", "add", "-q", "-b", "second", &second.to_string_lossy()]);
        s.workspace.clones = Some([("acme/api".to_string(), second.clone())].into());
        *l2.lock().unwrap() = second;
    });
    let second = linked.lock().unwrap().clone();
    let common = common_dir_of(&second).unwrap();
    assert_eq!(common, common_dir_of(&h.s.clone).unwrap(), "one common git dir for both checkouts");
    let (a, _) = prepared(&h).await;
    assert_eq!(common_dir_of(&h.w.ws_path(a)).unwrap(), common, "a removal locks what the prepare locked");
    h.apply(settle(a, ReasonCode::AgentExited, None)).await;
    assert_eq!(release(&h.w).await.unwrap(), [h.w.ws_path(a)]);
    assert_eq!(h.s.worktrees().len(), 2, "the owner's two checkouts: {:?}", h.s.worktrees());
}

#[test]
fn a_relative_submodule_url_resolves_against_the_origin() {
    for (base, url, want) in [
        ("git@github.com:acme/api.git", "../lib.git", Some("git@github.com:acme/lib.git")),
        ("git@github.com:api.git", "../lib.git", Some("git@github.com:lib.git")),
        ("https://github.com/acme/api", "../lib", Some("https://github.com/acme/lib")),
        ("https://github.com/acme/api.git/", "../../dana/lib.git", Some("https://github.com/dana/lib.git")),
        ("/srv/git/acme/api.git", "./vendor", Some("/srv/git/acme/api.git/vendor")),
        ("https://github.com/acme/api", "https://example.com/x.git", Some("https://example.com/x.git")),
        ("https://github.com/api", "../../../x.git", None),
    ] {
        assert_eq!(resolve_url(base, url).as_deref(), want, "{base} + {url}");
    }
}

#[test]
fn an_offers_key_must_be_its_workspaces() {
    let a = AttemptRef { run: RunId(random_id()), n: 2 };
    let head = GitOid::parse(&"a".repeat(40)).unwrap();
    let isolated = H::git_spec("acme/api", &head, IsolationMode::Isolated);
    assert!(key_fits(&isolated, &format!("git:acme/api:isolated:{a}"), a).is_ok());
    for key in [format!("git:acme/api:isolated:{}.1", a.run), format!("git:acme/web:isolated:{a}"), format!("git:acme/api:{}", a.run), "folder:x:/tmp".into()] {
        assert!(key_fits(&isolated, &key, a).is_err(), "{key}");
    }
    let writable = H::git_spec("acme/api", &head, IsolationMode::Writable);
    assert!(key_fits(&writable, "git:acme/api:writable:wh/D-40", a).is_ok());
    assert!(key_fits(&writable, &format!("git:acme/api:isolated:{a}"), a).is_err());
    let folder = WorkspaceSpec::Folder { path: "/tmp".into() };
    assert!(key_fits(&folder, "folder:x:/tmp", a).is_ok());
    assert!(key_fits(&folder, "git:acme/api:main", a).is_ok(), "a folder's lock under any other key, as M2's tests take it");
    assert!(key_fits(&folder, &format!("git:acme/api:isolated:{a}"), a).is_err());
}

/// Regression (M4-Q): two `InputRef`s sharing a content-addressed digest (e.g.
/// empty `checks.json` and `threads.json` both `[]`) must fetch the blob only
/// once per attempt; otherwise two back-to-back `GET /worker/v1/blobs/{digest}`
/// requests in the same millisecond collide in `Links::remember` (HTTP 401 replay)
/// and fail `Prepare` with `prepare_failed`.
#[tokio::test]
async fn materialize_inputs_deduplicates_blob_fetches_by_digest() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingBlobs {
        body: Vec<u8>,
        gets: AtomicUsize,
    }
    impl crate::worker::Blobs for CountingBlobs {
        fn get_blob(&self, _attempt: AttemptRef, _digest: &crate::execution::ids::Digest) -> anyhow::Result<Vec<u8>> {
            self.gets.fetch_add(1, Ordering::SeqCst);
            Ok(self.body.clone())
        }
        fn put_blob(&self, _attempt: AttemptRef, _digest: &crate::execution::ids::Digest, _purpose: &str, _bytes: &[u8]) -> anyhow::Result<()> {
            Ok(())
        }
        fn put_lineage_blob(&self, _lineage: &str, _generation: u32, _head: &str, _digest: &crate::execution::ids::Digest, _bytes: &[u8]) -> anyhow::Result<()> {
            Ok(())
        }
    }

    let h = H::new("dedup-inputs", |_, _| {});
    let body = b"[]".to_vec();
    let digest = crate::execution::ids::Digest::of(&body);
    let blobs = Arc::new(CountingBlobs { body: body.clone(), gets: AtomicUsize::new(0) });
    h.w.set_blobs(blobs.clone());
    let cwd = h._dir.0.join("ws-dedup");
    std::fs::create_dir_all(&cwd).unwrap();
    let a = AttemptRef { run: RunId(random_id()), n: 1 };
    let inputs = vec![
        crate::execution::wire::InputRef { purpose: "context".into(), name: "checks.json".into(), digest: digest.clone(), bytes: body.len() as u64 },
        crate::execution::wire::InputRef { purpose: "context".into(), name: "threads.json".into(), digest: digest.clone(), bytes: body.len() as u64 },
    ];
    h.w.materialize_inputs(h.control, a, &cwd, &inputs).await.unwrap();
    assert_eq!(blobs.gets.load(Ordering::SeqCst), 1, "identical digest must be fetched once, not twice");
    let run_dir = h.w.journal(|j| Ok(j.path().parent().unwrap().join("runs").join(a.run.hex()))).unwrap();
    assert_eq!(std::fs::read(run_dir.join("checks.json")).or_else(|_| std::fs::read(cwd.join(".tmp/inputs/context/checks.json"))).unwrap(), b"[]");
    assert_eq!(std::fs::read(run_dir.join("threads.json")).or_else(|_| std::fs::read(cwd.join(".tmp/inputs/context/threads.json"))).unwrap(), b"[]");
}
