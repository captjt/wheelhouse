//! Trusted push mechanics from a verified bundle (docs/fleet-v2.md §25.2, §25.5, §31 V20):
//!
//! The publisher never uses a worker workspace or any checkout an agent can reach.
//! It keeps its own bare clone per repo under `<WH_STATE>/publisher/<owner>/<name>.git`,
//! cloned with `git clone --bare` from the repo's canonical HTTPS URL, fetched from
//! origin, with the verified bundle fetched into `refs/wh/publish/<effect>`, checked
//! for tip and fast-forward ancestry, and pushed with
//! `--force-with-lease=refs/heads/<branch>:<lease_or_empty>`.
//!
//! Every git subprocess runs with `SAFE_GIT`, `ssh_command()`, reset `core.askPass`,
//! `http.proxy`, `http.sslCAInfo`, and `credential.helper`, an environment stripped of
//! inherited `GIT_*` and `*ASKPASS` variables, and a `remote.origin.url` check before
//! any network call.

use std::fs::OpenOptions;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

use super::ProviderError;
use crate::control::store as cs;
use crate::execution::ids::{Digest, EffectId, GitOid};
use crate::fleet::controllers::repo_ok;
use crate::review::{github, rounds};

/// Deadline for every git subprocess the publisher runs (§25.5: 60 s).
pub const GIT_TIMEOUT: Duration = Duration::from_secs(60);

/// Extra config resets applied on every publisher git call alongside `SAFE_GIT` (r2-N-B2, V20).
const HARDENED_GIT_RESETS: [&str; 6] = ["-c", "core.askPass=", "-c", "http.proxy=", "-c", "http.sslCAInfo="];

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
    /// Canonical git remote URL for `repo`. Outside test and fault builds, always GitHub HTTPS.
    pub fn remote_url(&self, repo: &str) -> String {
        let lower = repo.trim().to_ascii_lowercase();
        #[cfg(any(test, feature = "faults"))]
        {
            if let Some((_, base)) = self.extra_env.iter().find(|(k, _)| k == "WH_GIT_BASE") {
                return if base.ends_with(".git") { base.clone() } else { format!("{}/{lower}.git", base.trim_end_matches('/')) };
            }
            if let Ok(base) = std::env::var("WH_GIT_BASE") {
                return if base.ends_with(".git") { base } else { format!("{}/{lower}.git", base.trim_end_matches('/')) };
            }
        }
        format!("https://github.com/{lower}.git")
    }

    /// The credential helper argument matching `build::steps::open_pr` (§25.2).
    pub fn credential_helper_arg(&self) -> String {
        let bin = self.gh_bin.clone().unwrap_or_else(github::gh_bin);
        format!("credential.helper=!'{}' auth git-credential", bin.display())
    }
}

/// Path to the publisher's own bare clone for `repo`: `<state_dir>/publisher/<owner>/<name>.git` (V20).
pub fn bare_clone_path(state_dir: &Path, repo: &str) -> std::result::Result<PathBuf, String> {
    let lower = repo.trim().to_ascii_lowercase();
    if !repo_ok(&lower) {
        return Err(format!("invalid repo slug {repo:?}"));
    }
    let (owner, name) = lower.split_once('/').ok_or_else(|| format!("invalid repo slug {repo:?}"))?;
    Ok(state_dir.join("publisher").join(owner).join(format!("{name}.git")))
}

/// Why bundle verification or preparation failed before pushing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BundleCheckError {
    /// Bundle missing, digest mismatch, corrupt bundle, or tip mismatch (`bundle_bad`, E5i).
    BundleBad(String),
    /// Fast-forward push (`!rewrite`) where `lease` is not an ancestor of `new` (`branch_moved`, E5i).
    NotFastForward(String),
    /// GitHub sign-in expired during origin clone/fetch (E7d + expired-sign-in alert).
    AuthExpired(String),
    /// Local or transient failure before pushing (clone/fetch error, tampered origin, missing commit -> E7d).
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

/// Run `git` (optionally with `-C <dir>`) under `rounds::SAFE_GIT`,
/// `rounds::ssh_command()`, reset `core.askPass` / `http.proxy` / `http.sslCAInfo`
/// / `credential.helper`, and an environment stripped of inherited `GIT_*` and
/// `*ASKPASS` variables (r1-B2, r2-N-B2, V20).
async fn run_git_in(dir: Option<&Path>, args: &[&str], env: &GitEnv) -> std::result::Result<GitOutput, GitRunError> {
    let helper = env.credential_helper_arg();
    let mut cmd = Command::new("git");
    if let Some(d) = dir {
        cmd.arg("-C").arg(d);
    }
    cmd.args(rounds::SAFE_GIT).args(rounds::ssh_command()).args(HARDENED_GIT_RESETS).args(["-c", "credential.helper=", "-c", &helper]).args(args);

    // Strip all inherited GIT_*, *ASKPASS*, GIT_SSH_COMMAND, and GIT_CONFIG_* variables
    // before setting the publisher's own environment (r2-N-B2, V20).
    for (k, _) in std::env::vars_os() {
        let up = k.to_string_lossy().to_ascii_uppercase();
        if up.starts_with("GIT_") || up.contains("ASKPASS") {
            cmd.env_remove(&k);
        }
    }

    cmd.env("PATH", github::command_path())
        .env("GIT_TERMINAL_PROMPT", "0")
        .envs(crate::paths::test_git_env())
        .env_remove("CDPATH")
        .current_dir(std::env::temp_dir())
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

async fn run_git(dir: &Path, args: &[&str], env: &GitEnv) -> std::result::Result<GitOutput, GitRunError> {
    run_git_in(Some(dir), args, env).await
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

/// Verify before any network call that `clone_dir`'s effective `remote.origin.url`
/// matches the stored canonical URL and no local `url.*.insteadOf` / `pushInsteadOf`
/// rewrite is present (r2-N-B2, V20).
pub async fn verify_origin_url(clone_dir: &Path, expected_url: &str, env: &GitEnv) -> std::result::Result<(), String> {
    let out = run_git(clone_dir, &["config", "--get", "remote.origin.url"], env).await.map_err(|e| e.to_string())?;
    let actual = out.stdout.trim();
    if out.code != Some(0) || actual != expected_url {
        return Err(format!("publisher clone {} remote.origin.url {:?} does not match canonical URL {:?}", clone_dir.display(), actual, expected_url));
    }
    let rewrite = run_git(clone_dir, &["config", "--local", "--get-regexp", r"^url\..*\.(insteadof|pushinsteadof)$"], env).await.map_err(|e| e.to_string())?;
    if rewrite.code == Some(0) && !rewrite.stdout.trim().is_empty() {
        return Err(format!("publisher clone {} has unexpected local url.insteadOf config", clone_dir.display()));
    }
    Ok(())
}

enum CloneError {
    AuthExpired(String),
    Local(String),
}

/// Ensure the publisher's own bare clone exists at `clone_dir`, cloning with
/// `git clone --bare` from `env.remote_url(repo)` if needed, and verify its
/// `remote.origin.url` matches the canonical URL (V20).
async fn ensure_bare_clone(clone_dir: &Path, repo: &str, env: &GitEnv) -> std::result::Result<(), CloneError> {
    let canonical = env.remote_url(repo);
    if clone_dir.join("HEAD").exists() {
        return verify_origin_url(clone_dir, &canonical, env).await.map_err(CloneError::Local);
    }
    if clone_dir.exists() {
        return Err(CloneError::Local(format!("publisher clone path {} exists and is not a bare repository", clone_dir.display())));
    }
    if let Some(parent) = clone_dir.parent() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        builder.mode(0o700);
        builder.create(parent).map_err(|e| CloneError::Local(format!("creating publisher clone dir {}: {e}", parent.display())))?;
    }
    // Clone atomically into a sibling temp dir, then rename into `clone_dir`.
    let tmp_name = format!("{}.tmp.{}", clone_dir.file_name().and_then(|s| s.to_str()).unwrap_or("repo.git"), cs::new_id().hex());
    let tmp_dir = clone_dir.with_file_name(tmp_name);
    let tmp_str = tmp_dir.to_string_lossy().into_owned();
    let out = run_git_in(None, &["clone", "--bare", "--quiet", &canonical, &tmp_str], env).await.map_err(|e| CloneError::Local(e.to_string()))?;
    if out.code != Some(0) {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let combined = format!("{}\n{}", out.stderr.trim(), out.stdout.trim());
        if is_git_auth_error(&combined) {
            return Err(CloneError::AuthExpired(combined.trim().to_string()));
        }
        return Err(CloneError::Local(format!("git clone --bare failed for {repo}: {}", out.stderr.trim())));
    }
    if let Err(e) = std::fs::rename(&tmp_dir, clone_dir) {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        if !clone_dir.join("HEAD").exists() {
            return Err(CloneError::Local(format!("installing publisher bare clone {}: {e}", clone_dir.display())));
        }
    }
    verify_origin_url(clone_dir, &canonical, env).await.map_err(CloneError::Local)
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

/// `git ls-remote <url> refs/heads/<branch>` using the full ref (§25.5, V20).
/// Returns `Ok(Some(oid))` if the branch exists, `Ok(None)` if absent.
pub async fn ls_remote(clone_dir: &Path, repo: &str, branch: &str) -> std::result::Result<Option<GitOid>, ProviderError> {
    ls_remote_with(clone_dir, repo, branch, &GitEnv::default()).await
}

/// Production `ls-remote` with injectable [`GitEnv`] (r1-S9, r2-N-B2 V20).
pub async fn ls_remote_with(clone_dir: &Path, repo: &str, branch: &str, env: &GitEnv) -> std::result::Result<Option<GitOid>, ProviderError> {
    if let Err(e) = ensure_bare_clone(clone_dir, repo, env).await {
        return Err(match e {
            CloneError::AuthExpired(s) | CloneError::Local(s) => ProviderError::Local(s),
        });
    }
    let url = env.remote_url(repo);
    let full_ref = format!("refs/heads/{branch}");
    let out = run_git(clone_dir, &["ls-remote", &url, &full_ref], env).await.map_err(|e| match e {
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

/// Verify `bundle_bytes` against `expected_digest`, ensure the publisher's bare
/// clone exists with the canonical origin URL, fetch from origin and then fetch
/// the bundle into `clone_dir` at `refs/wh/publish/<effect>`, verify tip ==
/// `new_tip`, and for fast-forward pushes (`!rewrite`) verify `lease` is an
/// ancestor of `new_tip` (r1-S5, r2-N-B2 V20).
/// Returns the local ref `refs/wh/publish/<effect>`.
#[allow(clippy::too_many_arguments)]
pub async fn prepare_bundle_ref(
    clone_dir: &Path,
    repo: &str,
    effect: EffectId,
    bundle_bytes: &[u8],
    expected_digest: &Digest,
    new_tip: &GitOid,
    lease: Option<&GitOid>,
    rewrite: bool,
    env: &GitEnv,
) -> std::result::Result<String, BundleCheckError> {
    let actual_digest = Digest::of(bundle_bytes);
    if &actual_digest != expected_digest {
        return Err(BundleCheckError::BundleBad(format!("bundle digest mismatch: got {actual_digest}, expected {expected_digest}")));
    }

    let tmp = PrivateTempFile::write_new(bundle_bytes).map_err(|e| BundleCheckError::Local(format!("writing temp bundle: {e}")))?;
    let tmp_str = tmp.path().to_string_lossy().into_owned();

    // 1. Discover the bundle ref pointing at `new_tip` (local check, before any network call).
    let out = run_git_in(None, &["bundle", "list-heads", &tmp_str], env).await.map_err(|e| BundleCheckError::Local(e.to_string()))?;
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

    // 2. Ensure the publisher's own bare clone exists and its origin URL matches canonical (V20).
    if let Err(e) = ensure_bare_clone(clone_dir, repo, env).await {
        return Err(match e {
            CloneError::AuthExpired(s) => BundleCheckError::AuthExpired(s),
            CloneError::Local(s) => BundleCheckError::Local(s),
        });
    }

    // 3. First fetch from origin so the publisher's bare clone has current remote commits (r1-S5).
    let url = env.remote_url(repo);
    let origin_out =
        run_git(clone_dir, &["fetch", "--no-tags", "--quiet", &url, "+refs/heads/*:refs/remotes/origin/*"], env).await.map_err(|e| BundleCheckError::Local(e.to_string()))?;
    if origin_out.code != Some(0) {
        let combined = format!("{}\n{}", origin_out.stderr.trim(), origin_out.stdout.trim());
        if is_git_auth_error(&combined) {
            return Err(BundleCheckError::AuthExpired(combined.trim().to_string()));
        }
        return Err(BundleCheckError::Local(format!("git fetch from origin failed: {}", origin_out.stderr.trim())));
    }

    // 4. Fetch the bundle into `refs/wh/publish/<effect>`. A fetch failure defers (E7d, r1-S5).
    let local_ref = format!("refs/wh/publish/{}", effect.hex());
    let refspec = format!("{src_ref}:{local_ref}");
    let fetch_out = run_git(clone_dir, &["fetch", "--no-tags", "--force", &tmp_str, &refspec], env).await.map_err(|e| BundleCheckError::Local(e.to_string()))?;
    if fetch_out.code != Some(0) {
        return Err(BundleCheckError::Local(format!("git fetch from bundle failed: {}", fetch_out.stderr.trim())));
    }

    // 5. Verify the fetched ref's tip matches `new_tip`.
    let rev_out = run_git(clone_dir, &["rev-parse", &local_ref], env).await.map_err(|e| BundleCheckError::Local(e.to_string()))?;
    if rev_out.code != Some(0) || rev_out.stdout.trim() != new_tip.as_str() {
        cleanup_publish_ref(clone_dir, &local_ref).await;
        return Err(BundleCheckError::BundleBad(format!("fetched ref tip {:?} != expected {new_tip} ({})", rev_out.stdout.trim(), rev_out.stderr.trim())));
    }

    // 6. Fast-forward ancestry check: exit 0 = ancestor, exit 1 = not ancestor (`branch_moved`),
    //    exit 128 or other = missing commit / local failure (defer E7d, r1-S5).
    if !rewrite && let Some(lease_oid) = lease {
        let mb = run_git(clone_dir, &["merge-base", "--is-ancestor", lease_oid.as_str(), &local_ref], env).await.map_err(|e| BundleCheckError::Local(e.to_string()))?;
        match mb.code {
            Some(0) => {}
            Some(1) => {
                cleanup_publish_ref(clone_dir, &local_ref).await;
                return Err(BundleCheckError::NotFastForward(format!("lease {lease_oid} is not an ancestor of {new_tip} and rewrite is false")));
            }
            other => {
                cleanup_publish_ref(clone_dir, &local_ref).await;
                return Err(BundleCheckError::Local(format!("git merge-base --is-ancestor failed (exit {other:?}): {}", mb.stderr.trim())));
            }
        }
    }

    Ok(local_ref)
}

/// Remove the temporary `refs/wh/publish/<effect>` ref after a push completes.
pub async fn cleanup_publish_ref(clone_dir: &Path, local_ref: &str) {
    let _ = run_git(clone_dir, &["update-ref", "-d", local_ref], &GitEnv::default()).await;
}

/// Remove any leftover `refs/wh/publish/*` refs in `clone_dir`.
pub async fn cleanup_all_publish_refs(clone_dir: &Path) -> usize {
    if !clone_dir.exists() {
        return 0;
    }
    let env = GitEnv::default();
    let Ok(out) = run_git(clone_dir, &["for-each-ref", "--format=%(refname)", "refs/wh/publish/"], &env).await else {
        return 0;
    };
    if out.code != Some(0) {
        return 0;
    }
    let mut removed = 0usize;
    for line in out.stdout.lines() {
        let r = line.trim();
        if r.starts_with("refs/wh/publish/") {
            cleanup_publish_ref(clone_dir, r).await;
            removed += 1;
        }
    }
    removed
}

/// Walk `<state_dir>/publisher/*/*.git` at boot and clean up leftover `refs/wh/publish/*` refs.
pub async fn cleanup_all_publisher_refs(state_dir: &Path) -> usize {
    let root = state_dir.join("publisher");
    let Ok(owners) = std::fs::read_dir(&root) else {
        return 0;
    };
    let mut total = 0usize;
    for owner in owners.flatten() {
        let owner_dir = owner.path();
        if !owner_dir.is_dir() {
            continue;
        }
        let Ok(repos) = std::fs::read_dir(&owner_dir) else {
            continue;
        };
        for repo in repos.flatten() {
            let p = repo.path();
            if p.is_dir() && p.join("HEAD").exists() {
                total += cleanup_all_publish_refs(&p).await;
            }
        }
    }
    total
}

/// Push `local_ref` to `refs/heads/<branch>` with a compare-and-swap lease
/// (`--force-with-lease=refs/heads/<branch>:<lease_or_empty>`, §25.5, V20).
pub async fn git_push(clone_dir: &Path, repo: &str, branch: &str, local_ref: &str, lease: Option<GitOid>) -> std::result::Result<(), PushError> {
    git_push_with(clone_dir, repo, branch, local_ref, lease, &GitEnv::default()).await
}

/// Production `git push` with injectable [`GitEnv`] (r1-S9, r2-N-B2 V20).
pub async fn git_push_with(clone_dir: &Path, repo: &str, branch: &str, local_ref: &str, lease: Option<GitOid>, env: &GitEnv) -> std::result::Result<(), PushError> {
    if !clone_dir.join("HEAD").exists() {
        return Err(PushError::Local(format!("publisher bare clone {} does not exist", clone_dir.display())));
    }
    let url = env.remote_url(repo);
    if let Err(why) = verify_origin_url(clone_dir, &url, env).await {
        return Err(PushError::Local(why));
    }
    let lease_val = match &lease {
        Some(oid) => oid.as_str().to_string(),
        None => String::new(),
    };
    let lease_arg = format!("--force-with-lease=refs/heads/{branch}:{lease_val}");
    let refspec = format!("{local_ref}:refs/heads/{branch}");

    let out = run_git(clone_dir, &["push", &lease_arg, &url, &refspec], env).await.map_err(|e| match e {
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
