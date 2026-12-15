//! Trusted push mechanics from a verified bundle (docs/fleet-v2.md §25.5):
//!
//! The publisher never pushes from a worker's workspace. It verifies the
//! payload's bundle digest, fetches from origin and then fetches the bundle
//! into the control plane's own publishing clone at `refs/wh/publish/<effect>`,
//! checks that `new` is that ref's tip and that `lease` is an ancestor (unless
//! `rewrite` is set), and pushes with
//! `--force-with-lease=refs/heads/<branch>:<lease_or_empty>` so every push is a
//! compare-and-swap on the remote. Every git subprocess uses
//! `review::rounds::SAFE_GIT`, `ssh_command()`, and a safe working folder and
//! environment so checkout hooks and untrusted repo config never run.

use std::fs::OpenOptions;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

use super::ProviderError;
use crate::control::store as cs;
use crate::execution::ids::{Digest, EffectId, GitOid};
use crate::review::{github, rounds};

/// Deadline for every git subprocess the publisher runs (§25.5: 60 s).
pub const GIT_TIMEOUT: Duration = Duration::from_secs(60);

/// Environment overrides for git subprocesses (injectable in tests so tests run
/// the exact production push and ls-remote code, r1-S9).
#[derive(Clone, Debug, Default)]
pub struct GitEnv {
    /// Optional `gh` binary path for `credential.helper` (defaults to `github::gh_bin()`).
    pub gh_bin: Option<PathBuf>,
    /// Optional extra environment variables passed to `git` (and its credential helper).
    pub extra_env: Vec<(String, String)>,
}

impl GitEnv {
    /// Git remote URL for `repo`. Outside test and fault builds, always GitHub HTTPS.
    pub fn remote_url(&self, repo: &str) -> String {
        #[cfg(any(test, feature = "faults"))]
        {
            if let Some((_, base)) = self.extra_env.iter().find(|(k, _)| k == "WH_GIT_BASE") {
                return if base.ends_with(".git") { base.clone() } else { format!("{}/{repo}.git", base.trim_end_matches('/')) };
            }
            if let Ok(base) = std::env::var("WH_GIT_BASE") {
                return if base.ends_with(".git") { base } else { format!("{}/{repo}.git", base.trim_end_matches('/')) };
            }
        }
        format!("https://github.com/{repo}.git")
    }

    /// The credential helper argument matching `build::steps::open_pr` (§25.2).
    pub fn credential_helper_arg(&self) -> String {
        let bin = self.gh_bin.clone().unwrap_or_else(github::gh_bin);
        format!("credential.helper=!'{}' auth git-credential", bin.display())
    }
}

/// Why bundle verification or preparation failed before pushing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BundleCheckError {
    /// Bundle missing, digest mismatch, corrupt bundle, or tip mismatch (`bundle_bad`, E5i).
    BundleBad(String),
    /// Fast-forward push (`!rewrite`) where `lease` is not an ancestor of `new` (`branch_moved`, E5i).
    NotFastForward(String),
    /// GitHub sign-in expired during origin fetch (E7d + expired-sign-in alert).
    AuthExpired(String),
    /// Local or transient failure before pushing (missing checkout, fetch error, missing commit in checkout -> E7d).
    Local(String),
}

impl std::fmt::Display for BundleCheckError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BundleCheckError::BundleBad(s) | BundleCheckError::NotFastForward(s) | BundleCheckError::AuthExpired(s) | BundleCheckError::Local(s) => f.write_str(s),
        }
    }
}

/// Outcome of a `git push` call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PushError {
    /// Local error before contacting remote (E7d).
    Local(String),
    /// GitHub sign-in expired (E7d + expired-sign-in alert).
    AuthExpired(String),
    /// Definite remote refusal (stale lease, non-fast-forward, hook rejection -> E7).
    Rejected(String),
    /// Timeout (60 s), dropped connection, or ambiguous failure after connecting (-> E8).
    Lost(String),
}

impl std::fmt::Display for PushError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PushError::Local(s) | PushError::AuthExpired(s) | PushError::Rejected(s) | PushError::Lost(s) => f.write_str(s),
        }
    }
}

/// Git remote URL for `repo` (GitHub HTTPS; `WH_GIT_BASE` only in test/fault builds).
pub fn remote_url(repo: &str) -> String {
    GitEnv::default().remote_url(repo)
}

/// The credential helper argument matching `build::steps::open_pr` (§25.2).
pub fn credential_helper_arg() -> String {
    GitEnv::default().credential_helper_arg()
}

struct GitOutput {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

enum GitRunError {
    Spawn(String),
    Timeout(String),
}

impl std::fmt::Display for GitRunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GitRunError::Spawn(s) | GitRunError::Timeout(s) => f.write_str(s),
        }
    }
}

/// Run `git -C <dir>` with `rounds::SAFE_GIT`, `rounds::ssh_command()`, the safe
/// environment, and a safe working folder so repo hooks and config cannot run (r1-B2).
async fn run_git(dir: &Path, args: &[&str], env: &GitEnv) -> std::result::Result<GitOutput, GitRunError> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args(rounds::SAFE_GIT)
        .args(rounds::ssh_command())
        .args(args)
        .env("PATH", github::command_path())
        .env("GIT_TERMINAL_PROMPT", "0")
        .envs(crate::paths::test_git_env())
        .env_remove("CDPATH")
        .current_dir(crate::paths::home())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null())
        .kill_on_drop(true);
    for (k, v) in &env.extra_env {
        cmd.env(k, v);
    }
    let child = cmd.spawn().map_err(|e| GitRunError::Spawn(format!("running git: {e}")))?;
    let sub = args.iter().find(|a| !a.starts_with('-') && !a.contains('=')).copied().unwrap_or("");
    let out = tokio::time::timeout(GIT_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| GitRunError::Timeout(format!("git {sub} timed out after {}s", GIT_TIMEOUT.as_secs())))?
        .map_err(|e| GitRunError::Spawn(format!("waiting for git: {e}")))?;
    Ok(GitOutput { code: out.status.code(), stdout: String::from_utf8_lossy(&out.stdout).into_owned(), stderr: String::from_utf8_lossy(&out.stderr).into_owned() })
}

/// Detect expired or missing GitHub credentials in git stderr/stdout.
fn is_git_auth_error(combined: &str) -> bool {
    let low = combined.to_ascii_lowercase();
    low.contains("authentication failed")
        || low.contains("could not read username")
        || low.contains("terminal prompts disabled")
        || low.contains("invalid username or token")
        || low.contains("returned error: 401")
        || low.contains("401 unauthorized")
        || low.contains("not logged into")
        || low.contains("gh auth login")
}

/// RAII private temporary file (`O_CREAT | O_EXCL`, mode `0o600`, 128-bit random name).
struct PrivateTempFile {
    path: PathBuf,
}

impl PrivateTempFile {
    fn write_new(bytes: &[u8]) -> std::io::Result<Self> {
        let dir = std::env::temp_dir();
        for _ in 0..16 {
            let path = dir.join(format!("wh-pub-{}.bundle", cs::new_id().hex()));
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            opts.mode(0o600);
            match opts.open(&path) {
                Ok(mut f) => {
                    let guard = PrivateTempFile { path };
                    f.write_all(bytes)?;
                    f.sync_all()?;
                    return Ok(guard);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "could not allocate unique temp bundle file"))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PrivateTempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// `git ls-remote <url> refs/heads/<branch>` using the full ref (§25.5, M4r1 notes).
/// Returns `Ok(Some(oid))` if the branch exists, `Ok(None)` if absent.
pub async fn ls_remote(checkout: &Path, repo: &str, branch: &str) -> std::result::Result<Option<GitOid>, ProviderError> {
    ls_remote_with(checkout, repo, branch, &GitEnv::default()).await
}

/// Production `ls-remote` with injectable [`GitEnv`] (r1-S9).
pub async fn ls_remote_with(checkout: &Path, repo: &str, branch: &str, env: &GitEnv) -> std::result::Result<Option<GitOid>, ProviderError> {
    if !checkout.exists() {
        return Err(ProviderError::Local(format!("publishing checkout {} does not exist", checkout.display())));
    }
    let url = env.remote_url(repo);
    let helper = env.credential_helper_arg();
    let full_ref = format!("refs/heads/{branch}");
    let out = run_git(checkout, &["-c", "credential.helper=", "-c", &helper, "ls-remote", &url, &full_ref], env).await.map_err(|e| match e {
        GitRunError::Spawn(s) => ProviderError::Local(s),
        GitRunError::Timeout(s) => ProviderError::Transport(s),
    })?;
    if out.code != Some(0) {
        let combined = format!("{}\n{}", out.stderr.trim(), out.stdout.trim());
        if is_git_auth_error(&combined) {
            return Err(ProviderError::Local(combined.trim().to_string()));
        }
        return Err(ProviderError::Transport(out.stderr.trim().to_string()));
    }
    for line in out.stdout.lines() {
        let mut parts = line.split_whitespace();
        let (Some(sha), Some(r)) = (parts.next(), parts.next()) else { continue };
        if r == full_ref {
            return GitOid::parse(sha).map(Some).map_err(|e| ProviderError::Transport(format!("invalid sha {sha:?} from ls-remote: {e}")));
        }
    }
    Ok(None)
}

/// Verify `bundle_bytes` against `expected_digest`, fetch from origin and then
/// fetch the bundle into `checkout` at `refs/wh/publish/<effect>`, verify tip
/// == `new_tip`, and for fast-forward pushes (`!rewrite`) verify `lease` is an
/// ancestor of `new_tip` (r1-S5).
/// Returns the local ref `refs/wh/publish/<effect>`.
#[allow(clippy::too_many_arguments)]
pub async fn prepare_bundle_ref(
    checkout: &Path,
    repo: &str,
    effect: EffectId,
    bundle_bytes: &[u8],
    expected_digest: &Digest,
    new_tip: &GitOid,
    lease: Option<&GitOid>,
    rewrite: bool,
    env: &GitEnv,
) -> std::result::Result<String, BundleCheckError> {
    if !checkout.exists() {
        return Err(BundleCheckError::Local(format!("publishing checkout {} does not exist", checkout.display())));
    }
    let actual_digest = Digest::of(bundle_bytes);
    if &actual_digest != expected_digest {
        return Err(BundleCheckError::BundleBad(format!("bundle digest mismatch: got {actual_digest}, expected {expected_digest}")));
    }

    let tmp = PrivateTempFile::write_new(bundle_bytes).map_err(|e| BundleCheckError::Local(format!("writing temp bundle: {e}")))?;
    let tmp_str = tmp.path().to_string_lossy().into_owned();

    // 1. Discover the bundle ref pointing at `new_tip`.
    let out = run_git(checkout, &["bundle", "list-heads", &tmp_str], env).await.map_err(|e| BundleCheckError::Local(e.to_string()))?;
    if out.code != Some(0) {
        return Err(BundleCheckError::BundleBad(format!("git bundle list-heads failed: {}", out.stderr.trim())));
    }
    let mut bundle_ref: Option<String> = None;
    for line in out.stdout.lines() {
        let mut parts = line.split_whitespace();
        let (Some(sha), Some(r)) = (parts.next(), parts.next()) else { continue };
        if sha.eq_ignore_ascii_case(new_tip.as_str()) {
            bundle_ref = Some(r.to_string());
            break;
        }
    }
    let Some(src_ref) = bundle_ref else {
        return Err(BundleCheckError::BundleBad(format!("bundle has no head matching tip {new_tip}")));
    };

    // 2. First fetch from origin so the publishing clone has current remote commits (r1-S5).
    let url = env.remote_url(repo);
    let helper = env.credential_helper_arg();
    let origin_out = run_git(checkout, &["-c", "credential.helper=", "-c", &helper, "fetch", "--no-tags", "--quiet", &url, "+refs/heads/*:refs/remotes/origin/*"], env)
        .await
        .map_err(|e| BundleCheckError::Local(e.to_string()))?;
    if origin_out.code != Some(0) {
        let combined = format!("{}\n{}", origin_out.stderr.trim(), origin_out.stdout.trim());
        if is_git_auth_error(&combined) {
            return Err(BundleCheckError::AuthExpired(combined.trim().to_string()));
        }
        return Err(BundleCheckError::Local(format!("git fetch from origin failed: {}", origin_out.stderr.trim())));
    }

    // 3. Fetch the bundle into `refs/wh/publish/<effect>`. A fetch failure defers (E7d, r1-S5).
    let local_ref = format!("refs/wh/publish/{}", effect.hex());
    let refspec = format!("{src_ref}:{local_ref}");
    let fetch_out = run_git(checkout, &["fetch", "--no-tags", "--force", &tmp_str, &refspec], env).await.map_err(|e| BundleCheckError::Local(e.to_string()))?;
    if fetch_out.code != Some(0) {
        return Err(BundleCheckError::Local(format!("git fetch from bundle failed: {}", fetch_out.stderr.trim())));
    }

    // 4. Verify the fetched ref's tip matches `new_tip`.
    let rev_out = run_git(checkout, &["rev-parse", &local_ref], env).await.map_err(|e| BundleCheckError::Local(e.to_string()))?;
    if rev_out.code != Some(0) || rev_out.stdout.trim() != new_tip.as_str() {
        cleanup_publish_ref(checkout, &local_ref).await;
        return Err(BundleCheckError::BundleBad(format!("fetched ref tip {:?} != expected {new_tip} ({})", rev_out.stdout.trim(), rev_out.stderr.trim())));
    }

    // 5. Fast-forward ancestry check: exit 0 = ancestor, exit 1 = not ancestor (`branch_moved`),
    //    exit 128 or other = missing commit / local failure (defer E7d, r1-S5).
    if !rewrite && let Some(lease_oid) = lease {
        let mb = run_git(checkout, &["merge-base", "--is-ancestor", lease_oid.as_str(), &local_ref], env).await.map_err(|e| BundleCheckError::Local(e.to_string()))?;
        match mb.code {
            Some(0) => {}
            Some(1) => {
                cleanup_publish_ref(checkout, &local_ref).await;
                return Err(BundleCheckError::NotFastForward(format!("lease {lease_oid} is not an ancestor of {new_tip} and rewrite is false")));
            }
            other => {
                cleanup_publish_ref(checkout, &local_ref).await;
                return Err(BundleCheckError::Local(format!("git merge-base --is-ancestor failed (exit {other:?}): {}", mb.stderr.trim())));
            }
        }
    }

    Ok(local_ref)
}

/// Remove the temporary `refs/wh/publish/<effect>` ref after a push completes.
pub async fn cleanup_publish_ref(checkout: &Path, local_ref: &str) {
    let _ = run_git(checkout, &["update-ref", "-d", local_ref], &GitEnv::default()).await;
}

/// Remove any leftover `refs/wh/publish/*` refs in `checkout` at publisher boot.
pub async fn cleanup_all_publish_refs(checkout: &Path) -> usize {
    if !checkout.exists() {
        return 0;
    }
    let env = GitEnv::default();
    let Ok(out) = run_git(checkout, &["for-each-ref", "--format=%(refname)", "refs/wh/publish/"], &env).await else {
        return 0;
    };
    if out.code != Some(0) {
        return 0;
    }
    let mut removed = 0usize;
    for line in out.stdout.lines() {
        let r = line.trim();
        if r.starts_with("refs/wh/publish/") {
            cleanup_publish_ref(checkout, r).await;
            removed += 1;
        }
    }
    removed
}

/// Push `local_ref` to `refs/heads/<branch>` with a compare-and-swap lease
/// (`--force-with-lease=refs/heads/<branch>:<lease_or_empty>`, §25.5).
pub async fn git_push(checkout: &Path, repo: &str, branch: &str, local_ref: &str, lease: Option<GitOid>) -> std::result::Result<(), PushError> {
    git_push_with(checkout, repo, branch, local_ref, lease, &GitEnv::default()).await
}

/// Production `git push` with injectable [`GitEnv`] (r1-S9).
pub async fn git_push_with(checkout: &Path, repo: &str, branch: &str, local_ref: &str, lease: Option<GitOid>, env: &GitEnv) -> std::result::Result<(), PushError> {
    if !checkout.exists() {
        return Err(PushError::Local(format!("publishing checkout {} does not exist", checkout.display())));
    }
    let url = env.remote_url(repo);
    let helper = env.credential_helper_arg();
    let lease_val = match &lease {
        Some(oid) => oid.as_str().to_string(),
        None => String::new(),
    };
    let lease_arg = format!("--force-with-lease=refs/heads/{branch}:{lease_val}");
    let refspec = format!("{local_ref}:refs/heads/{branch}");

    let out = run_git(checkout, &["-c", "credential.helper=", "-c", &helper, "push", &lease_arg, &url, &refspec], env).await.map_err(|e| match e {
        GitRunError::Spawn(s) => PushError::Local(s),
        GitRunError::Timeout(s) => PushError::Lost(s),
    })?;
    if out.code == Some(0) {
        return Ok(());
    }
    let combined = format!("{}\n{}", out.stderr.trim(), out.stdout.trim());
    let low = combined.to_ascii_lowercase();
    // Sign-in expired before or at remote auth: defer (E7d) with expired-sign-in alert.
    if is_git_auth_error(&combined) {
        return Err(PushError::AuthExpired(combined.trim().to_string()));
    }
    // Definite rejection indicators prove nothing was updated on the remote (E7).
    if low.contains("[rejected]")
        || low.contains("stale info")
        || low.contains("non-fast-forward")
        || low.contains("fetch first")
        || low.contains("remote rejected")
        || low.contains("protected branch")
        || low.contains("permission to")
        || low.contains("repository not found")
        || low.contains("cannot lock ref")
    {
        return Err(PushError::Rejected(combined.trim().to_string()));
    }
    // Local error before contacting remote: defer (E7d), never E8 (r1-B2).
    if (low.contains("src refspec") && low.contains("does not match any"))
        || low.contains("not a git repository")
        || low.contains("does not appear to be a git repository")
        || low.contains("failed to push some refs") && low.contains("error: src refspec")
        || low.contains("bad object")
        || low.contains("invalid refspec")
    {
        return Err(PushError::Local(combined.trim().to_string()));
    }
    // Anything else (connection reset, 5xx, hung up unexpectedly) may have landed -> E8.
    Err(PushError::Lost(combined.trim().to_string()))
}
