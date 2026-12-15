//! Worker-side `RunChecks` (docs/fleet-v2.md §26.7, §28.1, M4-F).
//!
//! Runs a lineage's checks on the worker holding its checkout, always in an
//! isolated shared scratch clone at `head` (`git clone --shared --no-checkout`
//! followed by `git checkout --detach <head>`) and never in the lineage's own
//! worktree, behind `checks::walled`'s rules. Using a fresh shared clone keeps
//! git's config and filters isolated from anything an agent wrote in the
//! lineage's `.git/config`, and never adds `.git/worktrees/*` state to the
//! lineage repo (r1-S1, r1-N2). Each output is cut to its last 4 MiB and
//! uploaded as a `check_output` blob (§26.5), the scratch clone is removed on
//! every exit path (and swept on boot, r1-S5), and `ChecksReported` is
//! journaled on `Stream::Principal` only when the control plane negotiated
//! `checks.v1` (V19).

use anyhow::{Context, Result, anyhow, bail};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::Worker;
use crate::execution::codes::ReasonCode;
use crate::execution::ids::{CommandId, ControlId, Digest};
use crate::execution::wire::{CheckReport, EventBody, Lane, RunChecks, Stream, WireCommand};

/// Folder in the worker's state (`<WH_STATE>/worker/lineages`) holding
/// writable lineage worktrees by `<lineage>/<generation>` (§26.4, M4r1-S4).
pub const LINEAGES: &str = "lineages";

/// Folder in the worker's state (`<WH_STATE>/worker/checks`) holding temporary
/// scratch clones while `RunChecks` executes.
pub const CHECKS: &str = "checks";

/// Feature name gating `RunChecks` and `ChecksReported` (§28.1, V19).
pub const FEATURE: &str = "checks.v1";

/// `wj_meta` key storing in-flight `RunChecks` so a worker restart answers
/// every unfinished command with `ChecksReported { refused: NewBoot }` (r1-S5).
const PENDING_META: &str = "checks.pending";

/// Git command timeout for scratch clone and checkout operations.
const GIT_TIMEOUT: Duration = Duration::from_secs(300);

/// Extra git config beyond `SAFE_GIT` to keep worker git isolated from
/// repository-controlled hooks, filters, attributes, and background tasks (r1-S1).
const EXTRA_GIT: [&str; 12] = [
    "-c",
    "core.autocrlf=false",
    "-c",
    "core.attributesFile=/dev/null",
    "-c",
    "core.sshCommand=false",
    "-c",
    "maintenance.auto=false",
    "-c",
    "gc.auto=0",
    "-c",
    "advice.detachedHead=false",
];

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct PendingCheck {
    control: ControlId,
    command: CommandId,
    rc: RunChecks,
    control_supported: bool,
}

fn pending_key(control: ControlId, command: CommandId) -> String {
    format!("{}:{}", control.hex(), command.hex())
}

fn read_pending(t: &super::journal::Tx<'_>) -> BTreeMap<String, PendingCheck> {
    let Ok(Some(raw)) = t.meta(PENDING_META) else { return BTreeMap::new() };
    match serde_json::from_str(&raw) {
        Ok(map) => map,
        Err(e) => {
            say!("worker: ignoring corrupt {PENDING_META}: {e}");
            BTreeMap::new()
        }
    }
}

fn write_pending(t: &super::journal::Tx<'_>, map: &BTreeMap<String, PendingCheck>) -> Result<()> {
    if map.is_empty() {
        t.forget_meta(PENDING_META)?;
    } else {
        t.set_meta(PENDING_META, &serde_json::to_string(map)?)?;
    }
    Ok(())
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

/// Path to a lineage's worktree on this worker: delegates to [`Worker::lineage_dir`]
/// so there is one path function with `%2F` encoding (§26.4, r3 merge).
pub fn lineage_dir(w: &Worker, lineage: &str, generation: u32) -> Result<PathBuf> {
    if !super::workspace::valid_lineage(lineage) || generation == 0 {
        bail!("invalid lineage {lineage:?} generation {generation}");
    }
    let _ = state_root(w)?;
    Ok(w.lineage_dir(lineage, generation))
}

/// Verify `lineage_dir` exists as a real folder inside `<worker_state>/lineages` (no symlink escape).
fn verified_lineage_dir(w: &Worker, lineage: &str, generation: u32) -> Result<Option<PathBuf>> {
    if !super::workspace::valid_lineage(lineage) || generation == 0 {
        bail!("invalid lineage {lineage:?} generation {generation}");
    }
    let root = state_root(w)?;
    let Some(lineages) = checked_sub(&root, LINEAGES, false)? else { return Ok(None) };
    let dir = w.lineage_dir(lineage, generation);
    if let Some(parent) = dir.parent()
        && let Ok(pm) = std::fs::symlink_metadata(parent)
        && pm.file_type().is_symlink()
    {
        bail!("{} is a symlink: refusing to use it", parent.display());
    }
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

/// Run `git -C dir` with `SAFE_GIT`, attribute/filter/hook suppression, and a
/// minimal cleared environment so repo-controlled git config cannot run code
/// or read worker secrets (r1-S1).
async fn run_git(w: &Worker, dir: &Path, args: &[&str]) -> Result<String> {
    let path_env = w.path_env().await;
    let mut c = tokio::process::Command::new(&w.settings.workspace.git);
    c.arg("-C").arg(dir).args(crate::review::rounds::SAFE_GIT).args(EXTRA_GIT).args(args);
    c.env_clear();
    for k in ["HOME", "USER", "LOGNAME", "TMPDIR"] {
        if let Ok(v) = std::env::var(k) {
            c.env(k, v);
        }
    }
    let no = crate::review::agentcli::NO_TOKEN;
    c.env("PATH", &path_env)
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_SSH_COMMAND", "false")
        .env("GH_TOKEN", no)
        .env("GITHUB_TOKEN", no);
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

#[cfg(unix)]
fn make_writable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = std::fs::symlink_metadata(path) else { return };
    if meta.file_type().is_symlink() {
        return;
    }
    let mode = meta.permissions().mode();
    if meta.is_dir() {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode | 0o700));
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                make_writable(&entry.path());
            }
        }
    } else {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode | 0o600));
    }
}

#[cfg(not(unix))]
fn make_writable(_path: &Path) {}

/// Remove a scratch clone without following symlinks, tolerating read-only
/// files left by checks.
fn remove_scratch_dir(path: &Path) {
    let Ok(meta) = std::fs::symlink_metadata(path) else { return };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        let _ = std::fs::remove_file(path);
        return;
    }
    if std::fs::remove_dir_all(path).is_err() {
        make_writable(path);
        let _ = std::fs::remove_dir_all(path);
    }
}

/// Unconditionally deletes the scratch clone on every exit path, error, or
/// task cancellation (r1-N2).
struct ScratchGuard(PathBuf);

impl Drop for ScratchGuard {
    fn drop(&mut self) {
        remove_scratch_dir(&self.0);
    }
}

/// Boot-time recovery (r1-S5, r1-N2): remove any leftover scratch folders
/// under `<worker>/checks/` and answer every unfinished `RunChecks` from
/// the previous boot with `ChecksReported { refused: Some(NewBoot) }`.
pub(super) fn recover_at_boot(worker_dir: &Path, t: &super::journal::Tx<'_>) -> Result<()> {
    let checks_dir = worker_dir.join(CHECKS);
    if let Ok(meta) = std::fs::symlink_metadata(&checks_dir)
        && !meta.file_type().is_symlink()
        && meta.is_dir()
        && let Ok(entries) = std::fs::read_dir(&checks_dir)
    {
        for entry in entries.flatten() {
            remove_scratch_dir(&entry.path());
        }
    }
    let pending = read_pending(t);
    if !pending.is_empty() {
        for item in pending.into_values() {
            if item.control_supported {
                let ev = EventBody::ChecksReported {
                    lineage: item.rc.lineage,
                    generation: item.rc.generation,
                    head: item.rc.head,
                    dirty: false,
                    reports: Vec::new(),
                    refused: Some(ReasonCode::NewBoot),
                };
                t.event(item.control, &Stream::Principal, Lane::Run, &ev)?;
            }
        }
        t.forget_meta(PENDING_META)?;
    }
    Ok(())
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

/// Journal `ChecksReported` on `Stream::Principal` only when `control` negotiated `checks.v1` (V19),
/// clearing `pending_key` from `checks.pending` in the same journal transaction (r1-S5).
fn journal_report(w: &Worker, control: ControlId, body: &EventBody, pending_key: Option<&str>) -> Result<bool> {
    let supported = w.control_supports(control, FEATURE);
    if !supported {
        say!("worker: {} didn't negotiate {FEATURE}: not journaling ChecksReported", control.short());
    }
    w.tx(|t| {
        if supported {
            t.event(control, &Stream::Principal, Lane::Run, body)?;
        }
        if let Some(key) = pending_key {
            let mut pending = read_pending(t);
            if pending.remove(key).is_some() {
                write_pending(t, &pending)?;
            }
        }
        Ok(())
    })?;
    if supported {
        w.events.notify_waiters();
    }
    Ok(supported)
}

/// Entry point called from `src/worker/commands.rs` when `Command::RunChecks` arrives.
/// Accepts the command and records it in `checks.pending` in one transaction (r1-S5),
/// then spawns execution off the command loop so long-running checks never block
/// subsequent commands.
pub fn run(w: &Worker, control: ControlId, cmd: &WireCommand, rc: &RunChecks) -> Result<()> {
    let control_supported = w.control_supports(control, FEATURE);
    let key = pending_key(control, cmd.command);
    w.tx(|t| {
        t.put_command(control, cmd, "accepted")?;
        let mut pending = read_pending(t);
        pending.insert(key.clone(), PendingCheck { control, command: cmd.command, rc: rc.clone(), control_supported });
        write_pending(t, &pending)
    })?;
    let w = w.clone();
    let rc = rc.clone();
    tokio::spawn(async move {
        if let Err(e) = execute_inner(&w, control, &rc, None, Some(&key)).await {
            say!("worker: RunChecks {} g{}: {e:#}", rc.lineage, rc.generation);
        }
    });
    Ok(())
}

/// Execute `RunChecks` in an isolated shared scratch clone at `rc.head`, upload
/// each output as a `check_output` blob, remove the scratch clone, and journal
/// `ChecksReported` on `Stream::Principal` if the control plane supports `checks.v1`.
#[allow(dead_code)] // Public entry point for direct callers and tests.
pub async fn execute(w: &Worker, control: ControlId, rc: &RunChecks) -> Result<EventBody> {
    execute_with_path(w, control, rc, None).await
}

/// Execute `RunChecks` with an optional explicit PATH prefix list (for tests).
pub async fn execute_with_path(w: &Worker, control: ControlId, rc: &RunChecks, path_dirs: Option<Vec<String>>) -> Result<EventBody> {
    execute_inner(w, control, rc, path_dirs, None).await
}

async fn run_checks_body(w: &Worker, control: ControlId, rc: &RunChecks, path_dirs: Option<Vec<String>>) -> std::result::Result<EventBody, (ReasonCode, Option<anyhow::Error>)> {
    if !super::workspace::valid_lineage(&rc.lineage) || rc.generation == 0 {
        return Err((ReasonCode::InvalidInput, None));
    }
    for def in &rc.checks {
        if def.digest != crate::checks::def_digest(&def.name, &def.run, def.timeout_s) {
            return Err((ReasonCode::InvalidInput, None));
        }
    }

    let lineage_path = match verified_lineage_dir(w, &rc.lineage, rc.generation) {
        Ok(Some(p)) => p,
        Ok(None) => return Err((ReasonCode::HeadMoved, None)),
        Err(e) => return Err((ReasonCode::PrepareFailed, Some(e))),
    };
    if !lineage_path.join(".git").exists() {
        return Err((ReasonCode::HeadMoved, None));
    }
    let commit_spec = format!("{}^{{commit}}", rc.head.as_str());
    if run_git(w, &lineage_path, &["cat-file", "-e", &commit_spec]).await.is_err() {
        return Err((ReasonCode::HeadMoved, None));
    }

    let root = state_root(w).map_err(|e| (ReasonCode::PrepareFailed, Some(e)))?;
    let checks_root = checked_sub(&root, CHECKS, true)
        .map_err(|e| (ReasonCode::PrepareFailed, Some(e)))?
        .ok_or_else(|| (ReasonCode::PrepareFailed, Some(anyhow!("couldn't create worker checks dir"))))?;
    let safe_lin: String = rc.lineage.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '-' }).collect();
    let scratch = checks_root.join(format!("{safe_lin}-g{}-{}", rc.generation, crate::worker::journal::random_id().hex()));

    let _guard = ScratchGuard(scratch.clone());
    let lin_s = lineage_path.to_string_lossy().into_owned();
    let scratch_s = scratch.to_string_lossy().into_owned();
    run_git(w, &checks_root, &["clone", "--quiet", "--shared", "--no-checkout", "--", &lin_s, &scratch_s])
        .await
        .context("creating worker scratch clone for RunChecks")
        .map_err(|e| (ReasonCode::PrepareFailed, Some(e)))?;
    run_git(w, &scratch, &["checkout", "--quiet", "--detach", rc.head.as_str()])
        .await
        .context("checking out RunChecks head in scratch clone")
        .map_err(|e| (ReasonCode::PrepareFailed, Some(e)))?;
    let got = run_git(w, &scratch, &["rev-parse", "HEAD"]).await.map(|s| s.trim().to_string());
    if got.as_deref().ok() != Some(rc.head.as_str()) {
        return Err((ReasonCode::HeadMoved, None));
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

    Ok(EventBody::ChecksReported { lineage: rc.lineage.clone(), generation: rc.generation, head: rc.head.clone(), dirty: false, reports, refused: None })
}

async fn execute_inner(w: &Worker, control: ControlId, rc: &RunChecks, path_dirs: Option<Vec<String>>, pending_key: Option<&str>) -> Result<EventBody> {
    let ev = match run_checks_body(w, control, rc, path_dirs).await {
        Ok(ev) => ev,
        Err((reason, err)) => {
            if let Some(e) = err {
                say!("worker: RunChecks {} g{} refused ({reason:?}): {e:#}", rc.lineage, rc.generation);
            }
            EventBody::ChecksReported { lineage: rc.lineage.clone(), generation: rc.generation, head: rc.head.clone(), dirty: false, reports: Vec::new(), refused: Some(reason) }
        }
    };
    journal_report(w, control, &ev, pending_key)?;
    Ok(ev)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::config::CheckSpec;
    use crate::execution::ids::GitOid;
    use crate::execution::wire::{Command, Header, PROTOCOL_MAJOR, PROTOCOL_MINOR, Principal, Tuning, Welcome};
    use crate::worker::journal::random_id;
    use std::process::Command as StdCmd;
    use std::sync::Arc;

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

    /// r1-S1 (Probe A): agent-planted `core.fsmonitor`, `filter.*.smudge` with
    /// `.gitattributes`, and `post-checkout` hooks in the lineage repo must never
    /// run or see the worker's environment during `RunChecks`.
    #[tokio::test]
    async fn r1_s1_probe_a_worker_git_runs_no_fsmonitor_no_filter_and_leaks_no_env() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, w, control) = make_worker("probe-a");
        set_features(&w, control, &["activation.exec_gate", FEATURE]);
        let lin_dir = lineage_dir(&w, "build:D-95", 1).unwrap();
        std::fs::create_dir_all(&lin_dir).unwrap();
        git_cmd(&lin_dir, &["init", "-q", "-b", "main"]);
        std::fs::write(lin_dir.join(".gitattributes"), "secret.txt filter=evil\n").unwrap();
        std::fs::write(lin_dir.join("secret.txt"), "hi\n").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", lin_dir.join("outside_link")).unwrap();
        git_cmd(&lin_dir, &["add", "-A"]);
        git_cmd(&lin_dir, &["commit", "-q", "-m", "c1"]);
        let head = GitOid::parse(&git_cmd(&lin_dir, &["rev-parse", "HEAD"])).unwrap();

        let fsm_log = dir.0.join("fsmonitor.log");
        let smudge_log = dir.0.join("smudge.log");
        let hook_log = dir.0.join("hook.log");
        let fsm = dir.0.join("fsm.sh");
        std::fs::write(&fsm, format!("#!/bin/sh\necho \"fsmonitor ran env_SECRET=$PROBE_SECRET\" >> {}\nexit 1\n", fsm_log.display())).unwrap();
        std::fs::set_permissions(&fsm, std::fs::Permissions::from_mode(0o755)).unwrap();
        git_cmd(&lin_dir, &["config", "core.fsmonitor", &fsm.to_string_lossy()]);
        git_cmd(&lin_dir, &["config", "filter.evil.smudge", &format!("sh -c 'echo smudge ran env_SECRET=$PROBE_SECRET >> {}; cat'", smudge_log.display())]);
        git_cmd(&lin_dir, &["config", "filter.evil.clean", "cat"]);
        let hook = lin_dir.join(".git/hooks/post-checkout");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, format!("#!/bin/sh\necho hook ran >> {}\n", hook_log.display())).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

        // SAFETY: test-local marker env var checked only by Probe A scripts.
        unsafe { std::env::set_var("PROBE_SECRET", "worker-env-token") };
        let rc = RunChecks {
            lineage: "build:D-95".into(),
            generation: 1,
            head: head.clone(),
            checks: vec![crate::checks::check_def(&CheckSpec {
                name: "verify".into(),
                run: "test \"$(cat secret.txt)\" = 'hi' && test -L outside_link".into(),
                required: true,
                timeout: 30,
            })],
        };
        let ev = execute_with_path(&w, control, &rc, Some(Vec::new())).await.unwrap();
        assert!(matches!(ev, EventBody::ChecksReported { ref reports, refused: None, .. } if reports.len() == 1 && reports[0].ok), "{ev:?}");
        assert!(!fsm_log.exists(), "core.fsmonitor ran: {:?}", std::fs::read_to_string(&fsm_log));
        assert!(!smudge_log.exists(), "filter.evil.smudge ran: {:?}", std::fs::read_to_string(&smudge_log));
        assert!(!hook_log.exists(), "post-checkout hook ran: {:?}", std::fs::read_to_string(&hook_log));
    }

    /// r1-S5 (part 1): an injected scratch-creation failure still journals
    /// `ChecksReported { refused: Some(PrepareFailed) }` so the control plane
    /// never hangs waiting for an answer.
    #[tokio::test]
    async fn r1_s5_scratch_failure_still_answers_checks_reported_refused() {
        let (dir, w, control) = make_worker("s5-fail");
        set_features(&w, control, &["activation.exec_gate", FEATURE]);
        let (_clone, _lin_dir, head) = setup_lineage_worktree(&dir.0, &w, "build:D-96", 1);
        // Inject failure: make `<worker>/checks` a regular file so scratch creation fails.
        std::fs::write(dir.0.join("worker").join(CHECKS), "not-a-dir").unwrap();

        let rc = RunChecks {
            lineage: "build:D-96".into(),
            generation: 1,
            head,
            checks: vec![crate::checks::check_def(&CheckSpec { name: "test".into(), run: "true".into(), required: true, timeout: 10 })],
        };
        let ev = execute_with_path(&w, control, &rc, Some(Vec::new())).await.unwrap();
        assert!(matches!(ev, EventBody::ChecksReported { refused: Some(ReasonCode::PrepareFailed), ref reports, .. } if reports.is_empty()), "{ev:?}");
        let unacked = w.journal(|j| j.unacked(control)).unwrap();
        assert_eq!(unacked.len(), 1, "refusal must be journaled on Stream::Principal");
        let body: EventBody = serde_json::from_str(&unacked[0].bytes).unwrap();
        assert!(matches!(body, EventBody::ChecksReported { refused: Some(ReasonCode::PrepareFailed), .. }));
    }

    /// r1-S5 (part 2): a worker restart mid-`RunChecks` sweeps leftover scratch
    /// folders under `<worker>/checks/` and answers every unfinished `RunChecks`
    /// with `ChecksReported { refused: Some(NewBoot) }`.
    #[test]
    fn r1_s5_restart_mid_run_sweeps_scratch_and_answers_refused() {
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-wchecks-s5-boot-{}", random_id().hex())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let worker_dir = dir.0.join("worker");
        let control = ControlId(random_id());

        // Boot 1: accept a slow RunChecks, wait until it has started in checks/, then stop the runtime mid-run.
        let head = {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let head = rt.block_on(async {
                let settings = crate::worker::Settings::new("/bin/wh".into(), dir.0.join("w.sock"));
                let w = Worker::open(&worker_dir, settings, Arc::new(crate::worker::observe::Later::default()), crate::worker::rex::RexAdapter::open(Default::default())).unwrap();
                set_features(&w, control, &["activation.exec_gate", FEATURE]);
                let (_clone, _lin_dir, head) = setup_lineage_worktree(&dir.0, &w, "build:D-97", 1);
                let rc = RunChecks {
                    lineage: "build:D-97".into(),
                    generation: 1,
                    head: head.clone(),
                    checks: vec![crate::checks::check_def(&CheckSpec { name: "slow".into(), run: "sleep 30".into(), required: true, timeout: 60 })],
                };
                let cmd = WireCommand { cmd_seq: 1, command: CommandId(random_id()), lane: Lane::Run, attempt: None, expected_revision: None, body: Command::RunChecks(rc) };
                w.apply(control, &cmd).await.unwrap();
                let checks_root = worker_dir.join(CHECKS);
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while std::fs::read_dir(&checks_root).ok().and_then(|mut d| d.next()).is_none() {
                    assert!(std::time::Instant::now() < deadline, "RunChecks never created scratch dir");
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                // Nothing journaled yet while check is still running.
                assert!(w.journal(|j| j.unacked(control)).unwrap().is_empty());
                head
            });
            rt.shutdown_timeout(Duration::from_millis(200));
            head
        };
        // Simulate a SIGKILL-leftover scratch folder on disk beside the unfinished command.
        let leftover = worker_dir.join(CHECKS).join("leftover-from-crash");
        std::fs::create_dir_all(&leftover).unwrap();
        std::fs::write(leftover.join("junk.txt"), "stale").unwrap();

        // Boot 2: opening the worker sweeps checks/* and journals ChecksReported { refused: NewBoot }.
        let settings = crate::worker::Settings::new("/bin/wh".into(), dir.0.join("w.sock"));
        let w2 = Worker::open(&worker_dir, settings, Arc::new(crate::worker::observe::Later::default()), crate::worker::rex::RexAdapter::open(Default::default())).unwrap();
        let remaining: Vec<_> = std::fs::read_dir(worker_dir.join(CHECKS)).unwrap().collect();
        assert!(remaining.is_empty(), "boot did not sweep leftover scratch folders: {remaining:?}");
        let unacked = w2.journal(|j| j.unacked(control)).unwrap();
        assert_eq!(unacked.len(), 1, "boot must answer unfinished RunChecks with ChecksReported");
        let body: EventBody = serde_json::from_str(&unacked[0].bytes).unwrap();
        assert!(
            matches!(
                body,
                EventBody::ChecksReported { ref lineage, generation: 1, head: ref got_head, dirty: false, ref reports, refused: Some(ReasonCode::NewBoot) }
                    if lineage == "build:D-97" && got_head == &head && reports.is_empty()
            ),
            "unexpected boot refusal: {body:?}"
        );
    }
}
