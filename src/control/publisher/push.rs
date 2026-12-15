//! Trusted push mechanics from a verified bundle (docs/fleet-v2.md §25.5):
//!
//! The publisher never pushes from a worker's workspace. It verifies the
//! payload's bundle digest, fetches the bundle into the control plane's own
//! publishing clone at `refs/wh/publish/<effect>`, checks that `new` is that
//! ref's tip and that `lease` is an ancestor (unless `rewrite` is set), and
//! pushes with `--force-with-lease=refs/heads/<branch>:<lease_or_empty>` so
//! every push is a compare-and-swap on the remote.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

use crate::execution::ids::{Digest, EffectId, GitOid};
use crate::review::github;

/// Deadline for every git subprocess the publisher runs (§25.5: 60 s).
pub const GIT_TIMEOUT: Duration = Duration::from_secs(60);

/// Why bundle verification or preparation failed before pushing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BundleCheckError {
    /// Bundle missing, digest mismatch, corrupt bundle, or tip mismatch (`bundle_bad`, E5i).
    BundleBad(String),
    /// Fast-forward push (`!rewrite`) where `lease` is not an ancestor of `new` (`branch_moved`, E5i).
    NotFastForward(String),
    /// Local environment failure before any remote call (missing checkout, git missing -> E7d).
    Local(String),
}

impl std::fmt::Display for BundleCheckError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BundleCheckError::BundleBad(s) | BundleCheckError::NotFastForward(s) | BundleCheckError::Local(s) => f.write_str(s),
        }
    }
}

/// Outcome of a `git push` call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PushError {
    /// Local error before contacting remote (E7d).
    Local(String),
    /// Definite remote refusal (stale lease, non-fast-forward, hook rejection -> E7).
    Rejected(String),
    /// Timeout (60 s), dropped connection, or ambiguous failure after connecting (-> E8).
    Lost(String),
}

impl std::fmt::Display for PushError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PushError::Local(s) | PushError::Rejected(s) | PushError::Lost(s) => f.write_str(s),
        }
    }
}

/// Git remote URL for `repo` (`WH_GIT_BASE/{repo}.git` in tests, else GitHub HTTPS).
pub fn remote_url(repo: &str) -> String {
    let base = std::env::var("WH_GIT_BASE").unwrap_or_else(|_| "https://github.com".into());
    format!("{}/{repo}.git", base.trim_end_matches('/'))
}

/// The credential helper argument matching `build::steps::open_pr` (§25.2).
pub fn credential_helper_arg() -> String {
    format!("credential.helper=!'{}' auth git-credential", github::gh_bin().display())
}

async fn run_git(cwd: &Path, args: &[&str]) -> std::result::Result<(bool, String, String), String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(cwd)
        .args(args)
        .env("PATH", github::command_path())
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let child = cmd.spawn().map_err(|e| format!("running git: {e}"))?;
    let out = tokio::time::timeout(GIT_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| format!("git {} timed out after {}s", args.first().unwrap_or(&""), GIT_TIMEOUT.as_secs()))?
        .map_err(|e| format!("waiting for git: {e}"))?;
    Ok((out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned()))
}

/// `git ls-remote <url> refs/heads/<branch>` using the full ref (§25.5, M4r1 notes).
/// Returns `Ok(Some(oid))` if the branch exists, `Ok(None)` if absent.
pub async fn ls_remote(checkout: &Path, repo: &str, branch: &str) -> std::result::Result<Option<GitOid>, String> {
    let url = remote_url(repo);
    let helper = credential_helper_arg();
    let full_ref = format!("refs/heads/{branch}");
    let (ok, stdout, stderr) = run_git(checkout, &["-c", "credential.helper=", "-c", &helper, "ls-remote", &url, &full_ref]).await?;
    if !ok {
        return Err(stderr.trim().to_string());
    }
    for line in stdout.lines() {
        let mut parts = line.split_whitespace();
        let (Some(sha), Some(r)) = (parts.next(), parts.next()) else { continue };
        if r == full_ref {
            return GitOid::parse(sha).map(Some).map_err(|e| format!("invalid sha {sha:?} from ls-remote: {e}"));
        }
    }
    Ok(None)
}

/// Verify `bundle_bytes` against `expected_digest`, fetch the bundle into
/// `checkout` at `refs/wh/publish/<effect>`, verify tip == `new_tip`, and for
/// fast-forward pushes (`!rewrite`) verify `lease` is an ancestor of `new_tip`.
/// Returns the local ref `refs/wh/publish/<effect>`.
pub async fn prepare_bundle_ref(
    checkout: &Path,
    effect: EffectId,
    bundle_bytes: &[u8],
    expected_digest: &Digest,
    new_tip: &GitOid,
    lease: Option<&GitOid>,
    rewrite: bool,
) -> std::result::Result<String, BundleCheckError> {
    if !checkout.exists() {
        return Err(BundleCheckError::Local(format!("publishing checkout {} does not exist", checkout.display())));
    }
    let actual_digest = Digest::of(bundle_bytes);
    if &actual_digest != expected_digest {
        return Err(BundleCheckError::BundleBad(format!("bundle digest mismatch: got {actual_digest}, expected {expected_digest}")));
    }

    let tmp_path = std::env::temp_dir().join(format!("wh-pub-bundle-{}-{}.bundle", effect.hex(), std::process::id()));
    std::fs::write(&tmp_path, bundle_bytes).map_err(|e| BundleCheckError::Local(format!("writing temp bundle: {e}")))?;
    let tmp_str = tmp_path.to_string_lossy().into_owned();

    let res = async {
        // Discover the bundle ref pointing at `new_tip`.
        let (ok, stdout, stderr) = run_git(checkout, &["bundle", "list-heads", &tmp_str]).await.map_err(BundleCheckError::Local)?;
        if !ok {
            return Err(BundleCheckError::BundleBad(format!("git bundle list-heads failed: {}", stderr.trim())));
        }
        let mut bundle_ref: Option<String> = None;
        for line in stdout.lines() {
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

        let local_ref = format!("refs/wh/publish/{}", effect.hex());
        let refspec = format!("{src_ref}:{local_ref}");
        let (ok, _, stderr) = run_git(checkout, &["fetch", "--no-tags", "--force", &tmp_str, &refspec]).await.map_err(BundleCheckError::Local)?;
        if !ok {
            return Err(BundleCheckError::BundleBad(format!("git fetch from bundle failed: {}", stderr.trim())));
        }

        let (ok, stdout, stderr) = run_git(checkout, &["rev-parse", &local_ref]).await.map_err(BundleCheckError::Local)?;
        if !ok || stdout.trim() != new_tip.as_str() {
            return Err(BundleCheckError::BundleBad(format!("fetched ref tip {:?} != expected {new_tip} ({})", stdout.trim(), stderr.trim())));
        }

        if !rewrite && let Some(lease_oid) = lease {
            let (ok, _, _) = run_git(checkout, &["merge-base", "--is-ancestor", lease_oid.as_str(), &local_ref]).await.map_err(BundleCheckError::Local)?;
            if !ok {
                return Err(BundleCheckError::NotFastForward(format!("lease {lease_oid} is not an ancestor of {new_tip} and rewrite is false")));
            }
        }

        Ok(local_ref)
    }
    .await;

    let _ = std::fs::remove_file(&tmp_path);
    res
}

/// Remove the temporary `refs/wh/publish/<effect>` ref after a push completes.
pub async fn cleanup_publish_ref(checkout: &Path, local_ref: &str) {
    let _ = run_git(checkout, &["update-ref", "-d", local_ref]).await;
}

/// Push `local_ref` to `refs/heads/<branch>` with a compare-and-swap lease
/// (`--force-with-lease=refs/heads/<branch>:<lease_or_empty>`, §25.5).
pub async fn git_push(checkout: &Path, repo: &str, branch: &str, local_ref: &str, lease: Option<GitOid>) -> std::result::Result<(), PushError> {
    if !checkout.exists() {
        return Err(PushError::Local(format!("publishing checkout {} does not exist", checkout.display())));
    }
    let url = remote_url(repo);
    let helper = credential_helper_arg();
    let lease_val = match &lease {
        Some(oid) => oid.as_str().to_string(),
        None => String::new(),
    };
    let lease_arg = format!("--force-with-lease=refs/heads/{branch}:{lease_val}");
    let refspec = format!("{local_ref}:refs/heads/{branch}");

    let (ok, stdout, stderr) = run_git(checkout, &["-c", "credential.helper=", "-c", &helper, "push", &lease_arg, &url, &refspec])
        .await
        .map_err(|e| if e.contains("timed out") { PushError::Lost(e) } else { PushError::Local(e) })?;
    if ok {
        return Ok(());
    }
    let combined = format!("{}\n{}", stderr.trim(), stdout.trim());
    let low = combined.to_ascii_lowercase();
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
    // Local error before connecting.
    if low.contains("src refspec") && low.contains("does not match any") {
        return Err(PushError::Local(combined.trim().to_string()));
    }
    // Anything else (connection reset, 5xx, hung up unexpectedly) may have landed -> E8.
    Err(PushError::Lost(combined.trim().to_string()))
}
