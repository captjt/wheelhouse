//! Worker-side `RunChecks` (docs/fleet-v2.md §26.7, §28.1, M4-F).
//!
//! Runs a lineage's checks on the worker holding its checkout, always in a
//! detached scratch worktree at `head` (`git worktree add --detach`) and never
//! in the lineage's own worktree, behind `checks::walled`'s rules. Each output
//! is cut to its last 4 MiB and uploaded as a `check_output` blob (§26.5), the
//! scratch worktree is removed after the run, and `ChecksReported` is journaled
//! on `Stream::Principal` only when the control plane negotiated `checks.v1`
//! (V19).

use anyhow::{Context, Result, anyhow, bail};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use super::Worker;
use crate::execution::codes::ReasonCode;
use crate::execution::ids::{ControlId, Digest};
use crate::execution::wire::{CheckReport, EventBody, Lane, RunChecks, Stream, WireCommand};

/// Folder in the worker's state (`<WH_STATE>/worker/lineages`) holding
/// writable lineage worktrees by `<lineage>/<generation>` (§26.4, M4r1-S4).
pub const LINEAGES: &str = "lineages";

/// Folder in the worker's state (`<WH_STATE>/worker/checks`) holding temporary
/// scratch worktrees while `RunChecks` executes.
pub const CHECKS: &str = "checks";

/// Feature name gating `RunChecks` and `ChecksReported` (§28.1, V19).
pub const FEATURE: &str = "checks.v1";

/// Git command timeout for worktree creation and removal.
const GIT_TIMEOUT: Duration = Duration::from_secs(300);

/// Git config preventing background maintenance or relative worktree paths.
const QUIET: [&str; 6] = ["-c", "maintenance.auto=false", "-c", "gc.auto=0", "-c", "worktree.useRelativePaths=false"];

fn safe_component(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && !s.contains(['/', '\\', '\0'])
}

/// The worker's state folder (`<WH_STATE>/worker`), beside `journal.db`.
fn state_root(w: &Worker) -> Result<PathBuf> {
    w.journal(|j| Ok(j.path().parent().map(Path::to_path_buf)))?.filter(|p| p.is_absolute()).ok_or_else(|| anyhow!("the worker's state folder isn't known"))
}

/// Checked subfolder directly inside `state_root` (never a symlink escaping it).
fn checked_sub(root: &Path, name: &str, create: bool) -> Result<Option<PathBuf>> {
    let dir = root.join(name);
    match std::fs::symlink_metadata(&dir) {
        Ok(m) if m.file_type().is_symlink() => bail!("{} is a link: refusing to use it", dir.display()),
        Ok(m) if !m.is_dir() => bail!("{} isn't a folder", dir.display()),
        Ok(_) => {}
        Err(_) if create => std::fs::create_dir_all(&dir).with_context(|| format!("making {}", dir.display()))?,
        Err(_) => return Ok(None),
    }
    let canon = std::fs::canonicalize(&dir)?;
    let root_canon = std::fs::canonicalize(root)?;
    if canon.parent() != Some(root_canon.as_path()) {
        bail!("{} lies outside the worker's state folder", dir.display());
    }
    Ok(Some(canon))
}

/// Path to a lineage's worktree on this worker: `<WH_STATE>/worker/lineages/<lineage>/<generation>` (§26.4).
pub fn lineage_dir(w: &Worker, lineage: &str, generation: u32) -> Result<PathBuf> {
    if !safe_component(lineage) || generation == 0 {
        bail!("invalid lineage {lineage:?} generation {generation}");
    }
    let root = state_root(w)?;
    Ok(root.join(LINEAGES).join(lineage).join(generation.to_string()))
}

/// Verify `lineage_dir` exists as a real folder inside `<worker_state>/lineages` (no symlink escape).
fn verified_lineage_dir(w: &Worker, lineage: &str, generation: u32) -> Result<Option<PathBuf>> {
    if !safe_component(lineage) || generation == 0 {
        bail!("invalid lineage {lineage:?} generation {generation}");
    }
    let root = state_root(w)?;
    let Some(lineages) = checked_sub(&root, LINEAGES, false)? else { return Ok(None) };
    let dir = lineages.join(lineage).join(generation.to_string());
    let Ok(meta) = std::fs::symlink_metadata(&dir) else { return Ok(None) };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Ok(None);
    }
    let canon = std::fs::canonicalize(&dir)?;
    if !canon.starts_with(&lineages) {
        bail!("{} lies outside {}", dir.display(), lineages.display());
    }
    Ok(Some(canon))
}

/// Resolve a worktree's common git directory so worktree add/remove operations
/// on the same repository serialize cleanly.
fn common_dir_of(checkout: &Path) -> PathBuf {
    let dotgit = checkout.join(".git");
    let resolve = |base: &Path, p: &str| {
        let p = Path::new(p.trim());
        if p.is_absolute() { p.to_path_buf() } else { base.join(p) }
    };
    let gitdir = match std::fs::symlink_metadata(&dotgit) {
        Ok(m) if m.is_dir() => dotgit,
        Ok(m) if m.is_file() => std::fs::read_to_string(&dotgit).ok().and_then(|t| t.lines().next()?.strip_prefix("gitdir:").map(|d| resolve(checkout, d))).unwrap_or(dotgit),
        _ => return std::fs::canonicalize(checkout).unwrap_or_else(|_| checkout.to_path_buf()),
    };
    let common = match std::fs::read_to_string(gitdir.join("commondir")) {
        Ok(c) => resolve(&gitdir, &c),
        Err(_) => gitdir,
    };
    std::fs::canonicalize(&common).unwrap_or(common)
}

fn repo_lock(common: &Path) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> = LazyLock::new(Default::default);
    LOCKS.lock().unwrap_or_else(|e| e.into_inner()).entry(common.to_path_buf()).or_default().clone()
}

/// Run `git -C dir <args>` with the worker's configured git binary and clean env.
async fn run_git(w: &Worker, dir: &Path, args: &[&str]) -> Result<String> {
    let path_env = w.path_env().await;
    let mut c = tokio::process::Command::new(&w.settings.workspace.git);
    c.arg("-C").arg(dir).args(args);
    c.env("PATH", &path_env).env("GIT_TERMINAL_PROMPT", "0").env("GIT_OPTIONAL_LOCKS", "0").env("LC_ALL", "C");
    for v in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY"] {
        c.env_remove(v);
    }
    for (k, v) in &w.settings.workspace.env {
        c.env(k, v);
    }
    c.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true);
    let child = c.spawn().with_context(|| format!("running {}", w.settings.workspace.git.display()))?;
    match tokio::time::timeout(GIT_TIMEOUT, child.wait_with_output()).await {
        Err(_) => bail!("git {} timed out", args.first().copied().unwrap_or_default()),
        Ok(Err(e)) => Err(e.into()),
        Ok(Ok(o)) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout).into_owned()),
        Ok(Ok(o)) => {
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            bail!("{}", if err.is_empty() { format!("git exited with {}", o.status) } else { crate::runtime::redact_secrets(&err) })
        }
    }
}

async fn run_git_quiet(w: &Worker, dir: &Path, args: &[&str]) -> Result<String> {
    let all: Vec<&str> = QUIET.iter().copied().chain(args.iter().copied()).collect();
    run_git(w, dir, &all).await
}

/// Best-effort cleanup if the task running `RunChecks` is dropped or cancelled
/// before normal `git worktree remove` runs.
struct ScratchGuard(Option<PathBuf>);

impl ScratchGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ScratchGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take()
            && std::fs::symlink_metadata(&p).is_ok()
        {
            let _ = std::fs::remove_dir_all(&p);
        }
    }
}

async fn remove_scratch(w: &Worker, lineage_path: &Path, scratch: &Path) {
    let s = scratch.to_string_lossy().into_owned();
    let _ = run_git_quiet(w, lineage_path, &["worktree", "remove", "--force", &s]).await;
    if std::fs::symlink_metadata(scratch).is_ok() {
        let _ = std::fs::remove_dir_all(scratch);
    }
}

/// Query-value encoding that preserves `:` (matching `m4/checks.json`'s
/// `lineage=build:D-40`) while encoding reserved query characters.
fn encode_lineage_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Exact path used to PUT a `check_output` blob to the control plane (§26.5, `m4/checks.json`).
pub fn check_output_path(digest: &Digest, lineage: &str, generation: u32) -> String {
    format!("/worker/v1/blobs/{digest}?lineage={}&generation={generation}&purpose=check_output", encode_lineage_query(lineage))
}

/// Upload one `check_output` blob to a remote control plane, signed with the worker's key.
async fn put_check_output(w: &Worker, control: ControlId, lineage: &str, generation: u32, digest: &Digest, bytes: &[u8]) -> Result<()> {
    if !w.is_remote(control) {
        return Ok(());
    }
    let pin = w.pins()?.into_iter().find(|p| p.control == control).ok_or_else(|| anyhow!("control plane {} isn't pinned here", control.short()))?;
    let path = check_output_path(digest, lineage, generation);
    let client = reqwest::Client::builder().timeout(Duration::from_secs(60)).connect_timeout(Duration::from_secs(10)).build()?;
    let url = format!("{}{path}", pin.endpoint);
    let mut last_err = None;
    for attempt in 0..3u32 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(200 * u64::from(attempt))).await;
        }
        let now = crate::fleet::link::now_ms();
        let headers = crate::control::worker_api::sign_request(&w.signer.key(), pin.control, pin.worker, pin.enrollment, "PUT", &path, bytes, now);
        let mut rb = client.put(&url).header("content-type", "application/octet-stream").body(bytes.to_vec());
        for (k, v) in headers {
            rb = rb.header(k, v);
        }
        match rb.send().await {
            Ok(res) if res.status().is_success() => return Ok(()),
            Ok(res) => {
                let st = res.status().as_u16();
                let body = res.text().await.unwrap_or_default();
                let err = anyhow!("PUT {path} returned {st}: {}", crate::runtime::redact_secrets(&body));
                if st < 500 && st != 429 {
                    return Err(err);
                }
                last_err = Some(err);
            }
            Err(e) => {
                last_err = Some(anyhow!("PUT {path}: {}", crate::runtime::redact_secrets(&e.to_string())));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("PUT {path} failed")))
}

/// Journal `ChecksReported` on `Stream::Principal` only when `control` negotiated `checks.v1` (V19).
fn journal_report(w: &Worker, control: ControlId, body: &EventBody) -> Result<bool> {
    if !w.control_supports(control, FEATURE) {
        say!("worker: {} didn't negotiate {FEATURE}: not journaling ChecksReported", control.short());
        return Ok(false);
    }
    w.tx(|t| t.event(control, &Stream::Principal, Lane::Run, body))?;
    w.events.notify_waiters();
    Ok(true)
}

/// Entry point called from `src/worker/commands.rs` when `Command::RunChecks` arrives.
/// Accepts the command in the journal and spawns execution off the command loop so
/// long-running checks never block subsequent commands.
pub fn run(w: &Worker, control: ControlId, cmd: &WireCommand, rc: &RunChecks) -> Result<()> {
    w.tx(|t| t.put_command(control, cmd, "accepted"))?;
    let w = w.clone();
    let rc = rc.clone();
    tokio::spawn(async move {
        if let Err(e) = execute(&w, control, &rc).await {
            say!("worker: RunChecks {} g{}: {e:#}", rc.lineage, rc.generation);
        }
    });
    Ok(())
}

/// Execute `RunChecks` in a detached scratch worktree at `rc.head`, upload each
/// output as a `check_output` blob, remove the scratch worktree, and journal
/// `ChecksReported` on `Stream::Principal` if the control plane supports `checks.v1`.
pub async fn execute(w: &Worker, control: ControlId, rc: &RunChecks) -> Result<EventBody> {
    execute_with_path(w, control, rc, None).await
}

/// Execute `RunChecks` with an optional explicit PATH prefix list (for tests).
pub async fn execute_with_path(w: &Worker, control: ControlId, rc: &RunChecks, path_dirs: Option<Vec<String>>) -> Result<EventBody> {
    let refuse = |reason: ReasonCode| -> Result<EventBody> {
        let ev =
            EventBody::ChecksReported { lineage: rc.lineage.clone(), generation: rc.generation, head: rc.head.clone(), dirty: false, reports: Vec::new(), refused: Some(reason) };
        journal_report(w, control, &ev)?;
        Ok(ev)
    };

    if !safe_component(&rc.lineage) || rc.generation == 0 {
        return refuse(ReasonCode::InvalidInput);
    }
    for def in &rc.checks {
        if def.digest != crate::checks::def_digest(&def.name, &def.run, def.timeout_s) {
            return refuse(ReasonCode::InvalidInput);
        }
    }

    let Some(lineage_path) = verified_lineage_dir(w, &rc.lineage, rc.generation)? else {
        return refuse(ReasonCode::HeadMoved);
    };
    if !lineage_path.join(".git").exists() {
        return refuse(ReasonCode::HeadMoved);
    }
    let commit_spec = format!("{}^{{commit}}", rc.head.as_str());
    if run_git(w, &lineage_path, &["cat-file", "-e", &commit_spec]).await.is_err() {
        return refuse(ReasonCode::HeadMoved);
    }

    let root = state_root(w)?;
    let checks_root = checked_sub(&root, CHECKS, true)?.ok_or_else(|| anyhow!("couldn't create worker checks dir"))?;
    let safe_lin: String = rc.lineage.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '-' }).collect();
    let scratch = checks_root.join(format!("{safe_lin}-g{}-{}", rc.generation, crate::worker::journal::random_id().hex()));

    let common = common_dir_of(&lineage_path);
    let lock = repo_lock(&common);
    let mut guard = ScratchGuard(Some(scratch.clone()));
    {
        let _held = lock.lock().await;
        let scratch_s = scratch.to_string_lossy().into_owned();
        let add = run_git_quiet(
            w,
            &lineage_path,
            &["-c", "core.hooksPath=/dev/null", "-c", "advice.detachedHead=false", "worktree", "add", "--quiet", "--detach", &scratch_s, rc.head.as_str()],
        )
        .await;
        if let Err(e) = add {
            remove_scratch(w, &lineage_path, &scratch).await;
            guard.disarm();
            return Err(e).context("creating worker scratch worktree for RunChecks");
        }
        let got = run_git(w, &scratch, &["rev-parse", "HEAD"]).await.map(|s| s.trim().to_string());
        if got.as_deref().ok() != Some(rc.head.as_str()) {
            remove_scratch(w, &lineage_path, &scratch).await;
            guard.disarm();
            return refuse(ReasonCode::HeadMoved);
        }
    }

    let path_dirs = match path_dirs {
        Some(p) => p,
        None => tokio::task::spawn_blocking(|| crate::build::config::load().map(|c| c.path_dirs).unwrap_or_default()).await.unwrap_or_default(),
    };

    let mut reports = Vec::with_capacity(rc.checks.len());
    for def in &rc.checks {
        let (exit, output, took) = crate::checks::run_walled(&def.run, u64::from(def.timeout_s), &scratch, &path_dirs, crate::checks::REPORT_OUTPUT_MAX).await;
        let ok = exit == Some(0);
        let out_digest = Digest::of(&output);
        if let Err(e) = put_check_output(w, control, &rc.lineage, rc.generation, &out_digest, &output).await {
            say!("worker: check_output upload for {} {} failed: {e:#}", rc.lineage, def.name);
        }
        reports.push(CheckReport { name: def.name.clone(), digest: def.digest.clone(), exit, ok, ms: took.as_millis() as u64, output: out_digest, patch: None });
    }

    {
        let _held = lock.lock().await;
        remove_scratch(w, &lineage_path, &scratch).await;
        guard.disarm();
    }

    let ev = EventBody::ChecksReported { lineage: rc.lineage.clone(), generation: rc.generation, head: rc.head.clone(), dirty: false, reports, refused: None };
    journal_report(w, control, &ev)?;
    Ok(ev)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::config::CheckSpec;
    use crate::execution::ids::{CommandId, GitOid};
    use crate::execution::wire::{Command, Header, PROTOCOL_MAJOR, PROTOCOL_MINOR, Principal, Tuning, Welcome};
    use crate::worker::journal::random_id;
    use std::process::Command as StdCmd;

    fn git_cmd(dir: &Path, args: &[&str]) -> String {
        let out = StdCmd::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@acme.test")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@acme.test")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn make_worker(tag: &str) -> (crate::hub::TestDir, Worker, ControlId) {
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-wchecks-{tag}-{}", random_id().hex())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let settings = crate::worker::Settings::new("/bin/wh".into(), dir.0.join("w.sock"));
        let w =
            Worker::open(&dir.0.join("worker"), settings, Arc::new(crate::worker::observe::Later::default()), crate::worker::rex::RexAdapter::open(Default::default())).unwrap();
        let control = ControlId(random_id());
        (dir, w, control)
    }

    fn set_features(w: &Worker, control: ControlId, features: &[&str]) {
        let set: std::collections::BTreeSet<String> = features.iter().map(|s| s.to_string()).collect();
        w.mem(|m| {
            m.features.insert(control, set);
        });
    }

    /// Create a repo clone + lineage worktree at `<worker_state>/lineages/<lineage>/<gen>`
    /// with one committed file and one uncommitted dirty file in the lineage worktree.
    fn setup_lineage_worktree(base: &Path, w: &Worker, lineage: &str, generation: u32) -> (PathBuf, PathBuf, GitOid) {
        let clone = base.join("clone");
        std::fs::create_dir_all(&clone).unwrap();
        git_cmd(&clone, &["init", "-q", "-b", "main"]);
        std::fs::write(clone.join("hello.txt"), "v1\n").unwrap();
        git_cmd(&clone, &["add", "hello.txt"]);
        git_cmd(&clone, &["commit", "-q", "-m", "init"]);
        let head = GitOid::parse(&git_cmd(&clone, &["rev-parse", "HEAD"])).unwrap();
        let lin_dir = lineage_dir(w, lineage, generation).unwrap();
        std::fs::create_dir_all(lin_dir.parent().unwrap()).unwrap();
        git_cmd(&clone, &["worktree", "add", "-q", "--detach", &lin_dir.to_string_lossy(), head.as_str()]);
        // Uncommitted agent edit in the lineage's own worktree: checks must never see or disturb it.
        std::fs::write(lin_dir.join("agent-wip.txt"), "builder wip\n").unwrap();
        std::fs::write(lin_dir.join("hello.txt"), "dirty-agent-edit\n").unwrap();
        (clone, lin_dir, head)
    }

    #[test]
    fn check_output_path_matches_m4_checks_fixture() {
        let d = Digest::parse("sha256:5d8eb7fa9aaaad703c47ff874f31c1f362721b83011a53057a33547fdd867403").unwrap();
        assert_eq!(
            check_output_path(&d, "build:D-40", 1),
            "/worker/v1/blobs/sha256:5d8eb7fa9aaaad703c47ff874f31c1f362721b83011a53057a33547fdd867403?lineage=build:D-40&generation=1&purpose=check_output"
        );
    }

    #[test]
    fn worker_capabilities_advertises_checks_v1() {
        let (_dir, w, _control) = make_worker("caps");
        assert!(w.capabilities().features.contains(FEATURE));
    }

    /// §26.7 (M4r1-S14): RunChecks runs in a scratch worktree at `head`, never
    /// in the lineage's own worktree; a check that writes/edits files leaves
    /// the lineage worktree untouched, and the scratch worktree is removed after.
    #[tokio::test]
    async fn run_checks_uses_scratch_worktree_and_removes_it_after() {
        let (dir, w, control) = make_worker("scratch");
        set_features(&w, control, &["activation.exec_gate", FEATURE]);
        let (clone, lin_dir, head) = setup_lineage_worktree(&dir.0, &w, "build:D-40", 1);

        let check_spec = CheckSpec {
            name: "test".into(),
            // Prove: (1) committed hello.txt is v1 (not dirty-agent-edit),
            // (2) agent-wip.txt isn't here, (3) cwd != lineage worktree,
            // (4) mutating files in cwd never leaks to lineage worktree.
            run: format!(
                "test \"$(cat hello.txt)\" = 'v1' && test ! -e agent-wip.txt && test \"$(pwd -P)\" != \"{}\" && echo mutated > hello.txt && echo stray > formatter-edit.txt && echo ok-from-scratch",
                std::fs::canonicalize(&lin_dir).unwrap().display()
            ),
            required: true,
            timeout: 30,
        };
        let rc = RunChecks { lineage: "build:D-40".into(), generation: 1, head: head.clone(), checks: vec![crate::checks::check_def(&check_spec)] };
        let ev = execute_with_path(&w, control, &rc, Some(Vec::new())).await.unwrap();
        let EventBody::ChecksReported { lineage, generation, head: got_head, dirty, reports, refused } = ev else {
            panic!("expected ChecksReported");
        };
        assert_eq!((lineage.as_str(), generation, &got_head, dirty, refused), ("build:D-40", 1, &head, false, None));
        assert_eq!(reports.len(), 1);
        assert!(reports[0].ok);
        assert_eq!(reports[0].exit, Some(0));
        assert_eq!(reports[0].digest, crate::checks::check_def(&check_spec).digest);
        assert_eq!(reports[0].output, Digest::of(b"ok-from-scratch\n"));
        assert!(reports[0].patch.is_none());

        // Lineage's own worktree was completely untouched by the check's edits.
        assert_eq!(std::fs::read_to_string(lin_dir.join("hello.txt")).unwrap(), "dirty-agent-edit\n");
        assert_eq!(std::fs::read_to_string(lin_dir.join("agent-wip.txt")).unwrap(), "builder wip\n");
        assert!(!lin_dir.join("formatter-edit.txt").exists());

        // Scratch worktree was removed and git worktree list has only clone + lineage worktree.
        let checks_root = dir.0.join("worker").join(CHECKS);
        let remaining: Vec<_> = std::fs::read_dir(&checks_root).unwrap().collect();
        assert!(remaining.is_empty(), "scratch worktree left behind: {remaining:?}");
        let listed = git_cmd(&clone, &["worktree", "list", "--porcelain"]);
        assert!(!listed.contains("/checks/"), "git still lists scratch worktree:\n{listed}");

        // Journaled on Stream::Principal since control supports checks.v1.
        let unacked = w.journal(|j| j.unacked(control)).unwrap();
        assert_eq!(unacked.len(), 1);
        assert_eq!(unacked[0].stream, Stream::Principal);
    }

    /// Brief: a check that times out produces exit=None, ok=false, and still removes
    /// the scratch worktree.
    #[tokio::test]
    async fn run_checks_timeout_reports_none_exit_and_cleans_scratch_worktree() {
        let (dir, w, control) = make_worker("timeout");
        set_features(&w, control, &["activation.exec_gate", FEATURE]);
        let (clone, _lin_dir, head) = setup_lineage_worktree(&dir.0, &w, "build:D-41", 1);

        let slow = CheckSpec { name: "slow".into(), run: "sleep 5".into(), required: true, timeout: 1 };
        let rc = RunChecks { lineage: "build:D-41".into(), generation: 1, head: head.clone(), checks: vec![crate::checks::check_def(&slow)] };
        let ev = execute_with_path(&w, control, &rc, Some(Vec::new())).await.unwrap();
        let EventBody::ChecksReported { reports, refused, .. } = ev else { panic!("expected ChecksReported") };
        assert!(refused.is_none());
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].exit, None);
        assert!(!reports[0].ok);
        assert_eq!(reports[0].output, Digest::of(b"timed out after 1s"));

        // Scratch worktree removed after timeout too.
        let checks_root = dir.0.join("worker").join(CHECKS);
        assert!(std::fs::read_dir(&checks_root).unwrap().next().is_none());
        assert!(!git_cmd(&clone, &["worktree", "list", "--porcelain"]).contains("/checks/"));
    }

    /// §28.1: a tampered CheckDef digest is refused (`InvalidInput`) without running;
    /// a missing commit or generation is refused (`HeadMoved`).
    #[tokio::test]
    async fn run_checks_refuses_bad_digest_and_missing_head() {
        let (dir, w, control) = make_worker("refuse");
        set_features(&w, control, &["activation.exec_gate", FEATURE]);
        let (_clone, _lin_dir, head) = setup_lineage_worktree(&dir.0, &w, "build:D-42", 1);

        let sentinel = dir.0.join("must-not-run");
        let mut def = crate::checks::check_def(&CheckSpec { name: "evil".into(), run: format!("touch {}", sentinel.display()), required: true, timeout: 10 });
        def.digest = Digest::of(b"wrong-digest");
        let rc = RunChecks { lineage: "build:D-42".into(), generation: 1, head: head.clone(), checks: vec![def] };
        let ev = execute_with_path(&w, control, &rc, Some(Vec::new())).await.unwrap();
        assert!(matches!(ev, EventBody::ChecksReported { refused: Some(ReasonCode::InvalidInput), ref reports, .. } if reports.is_empty()));
        assert!(!sentinel.exists(), "tampered CheckDef must never execute");

        let missing = GitOid::parse("9999999999999999999999999999999999999999").unwrap();
        let ok_def = crate::checks::check_def(&CheckSpec { name: "test".into(), run: "true".into(), required: true, timeout: 10 });
        let rc2 = RunChecks { lineage: "build:D-42".into(), generation: 1, head: missing, checks: vec![ok_def.clone()] };
        let ev2 = execute_with_path(&w, control, &rc2, Some(Vec::new())).await.unwrap();
        assert!(matches!(ev2, EventBody::ChecksReported { refused: Some(ReasonCode::HeadMoved), ref reports, .. } if reports.is_empty()));

        // Non-existent generation also refuses HeadMoved.
        let rc3 = RunChecks { lineage: "build:D-42".into(), generation: 2, head, checks: vec![ok_def] };
        let ev3 = execute_with_path(&w, control, &rc3, Some(Vec::new())).await.unwrap();
        assert!(matches!(ev3, EventBody::ChecksReported { refused: Some(ReasonCode::HeadMoved), ref reports, .. } if reports.is_empty()));
    }

    /// V19 (r1-S3, r2-SF2): ChecksReported is NOT journaled when the control plane's
    /// negotiated features omit `checks.v1`, and IS journaled once negotiated.
    #[tokio::test]
    async fn v19_checks_reported_is_journaled_only_when_control_supports_checks_v1() {
        let (dir, w, control) = make_worker("v19");
        let (_clone, _lin_dir, head) = setup_lineage_worktree(&dir.0, &w, "build:D-43", 1);
        let rc = RunChecks {
            lineage: "build:D-43".into(),
            generation: 1,
            head,
            checks: vec![crate::checks::check_def(&CheckSpec { name: "ok".into(), run: "echo hi".into(), required: true, timeout: 10 })],
        };

        // Control plane without checks.v1: nothing journaled.
        set_features(&w, control, &["activation.exec_gate"]);
        let _ = execute_with_path(&w, control, &rc, Some(Vec::new())).await.unwrap();
        assert!(w.journal(|j| j.unacked(control)).unwrap().is_empty(), "must not journal ChecksReported without checks.v1");

        // Now Welcome negotiates checks.v1: event is journaled on Stream::Principal.
        let welcome = Welcome {
            header: Header {
                v: PROTOCOL_MAJOR,
                minor: PROTOCOL_MINOR,
                control,
                authority: 1,
                principal: Principal::Worker { worker: w.worker, enrollment: 1 },
                session: crate::execution::ids::SessionId(random_id()),
                connection: 1,
                boot: w.boot,
            },
            features: ["activation.exec_gate".to_string(), FEATURE.to_string()].into(),
            grant: None,
            tuning: Tuning::default(),
            acks: vec![],
            resume: vec![],
            signature: None,
        };
        w.mem(|m| {
            m.features.insert(control, welcome.features.clone());
        });
        assert!(w.control_supports(control, FEATURE));
        let _ = execute_with_path(&w, control, &rc, Some(Vec::new())).await.unwrap();
        let unacked = w.journal(|j| j.unacked(control)).unwrap();
        assert_eq!(unacked.len(), 1);
        assert_eq!(unacked[0].stream, Stream::Principal);
    }

    /// `Worker::apply` routes `Command::RunChecks` via `worker::checks::run` (accepted, async).
    #[tokio::test]
    async fn worker_apply_handles_run_checks_command() {
        let (dir, w, control) = make_worker("apply");
        set_features(&w, control, &["activation.exec_gate", FEATURE]);
        let (_clone, _lin_dir, head) = setup_lineage_worktree(&dir.0, &w, "build:D-44", 1);
        let rc = RunChecks {
            lineage: "build:D-44".into(),
            generation: 1,
            head: head.clone(),
            checks: vec![crate::checks::check_def(&CheckSpec { name: "test".into(), run: "echo pass".into(), required: true, timeout: 10 })],
        };
        let cmd = WireCommand { cmd_seq: 1, command: CommandId(random_id()), lane: Lane::Run, attempt: None, expected_revision: None, body: Command::RunChecks(rc) };
        w.apply(control, &cmd).await.unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let unacked = w.journal(|j| j.unacked(control)).unwrap();
            if !unacked.is_empty() {
                assert_eq!(unacked.len(), 1);
                let body: EventBody = serde_json::from_str(&unacked[0].bytes).unwrap();
                assert!(
                    matches!(body, EventBody::ChecksReported { ref lineage, generation: 1, ref reports, refused: None, .. } if lineage == "build:D-44" && reports.len() == 1 && reports[0].ok)
                );
                break;
            }
            assert!(std::time::Instant::now() < deadline, "timed out waiting for ChecksReported");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}
