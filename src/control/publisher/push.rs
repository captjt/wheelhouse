//! Trusted push mechanics from a verified bundle :
//!
//! The publisher never uses a worker workspace or any checkout an agent can reach.
//! It keeps its own bare clone per repo under `<WH_STATE>/publisher/<owner>/<name>.git`,
//! cloned with `git clone --bare` from the repo's canonical HTTPS URL, fetched from
//! origin, with the verified bundle fetched into `refs/wh/publish/<effect>`, checked
//! for tip and fast-forward ancestry, and pushed with
//! `--force-with-lease=refs/heads/<branch>:<lease_or_empty>`.
//!
//! Every publisher git subprocess:
//! - invokes `git` and `gh` by fixed absolute path resolved once at boot (never via `PATH`);
//! - runs with `GIT_CONFIG_GLOBAL=/dev/null`, `GIT_CONFIG_NOSYSTEM=1`, `XDG_CONFIG_HOME=/dev/null`,
//!   `GIT_TERMINAL_PROMPT=0`, and inherited `GIT_*` / `*ASKPASS*` variables stripped;
//! - passes `SAFE_GIT`, `ssh_command()`, `-c core.askPass=`, `-c http.proxy=`,
//!   `-c http.sslCAInfo=`, `-c gc.auto=0`, `-c maintenance.auto=false`, and
//!   `-c credential.helper=` + the fixed absolute `gh` helper;
//! - passes `--end-of-options` before positional arguments;
//! - checks that every folder under `<WH_STATE>/publisher/` is not a symlink, is owned by
//!   the hub's uid, and has mode `0700`;
//! - rewrites `<clone_dir>/config` whole from a fixed template before each network call and
//!   verifies both `git config --get remote.origin.url` and `git ls-remote --get-url <url>`.

use std::fs::OpenOptions;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use tokio::process::Command;

use super::ProviderError;
use crate::control::normalize::repo_ok;
use crate::control::store as cs;
use crate::execution::ids::{Digest, EffectId, GitOid};
use crate::review::rounds;

/// Deadline for every git subprocess the publisher runs (60 s).
pub const GIT_TIMEOUT: Duration = Duration::from_secs(60);

/// Maximum bundle blob size the publisher accepts (1 GiB).
pub const MAX_BUNDLE_BYTES: usize = 1024 * 1024 * 1024;

/// Fixed absolute candidate paths for `git` (resolved once at boot, never via `PATH`).
const GIT_CANDIDATES: [&str; 3] = ["/usr/bin/git", "/opt/homebrew/bin/git", "/usr/local/bin/git"];

/// Fixed absolute candidate paths for `gh` (resolved once at boot, never via `PATH`).
const GH_CANDIDATES: [&str; 3] = ["/opt/homebrew/bin/gh", "/usr/local/bin/gh", "/usr/bin/gh"];

/// Extra config resets applied on every publisher git call alongside `SAFE_GIT`.
/// Never invokes `rounds::ssh_command()` (which calls PATH git against global config).
const HARDENED_GIT_RESETS: [&str; 12] =
    ["-c", "core.sshCommand=ssh", "-c", "core.askPass=", "-c", "http.proxy=", "-c", "http.sslCAInfo=", "-c", "gc.auto=0", "-c", "maintenance.auto=false"];

fn is_executable_file(p: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(p) else { return false };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        meta.mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn resolve_from_fixed_list(candidates: &[&str]) -> Option<PathBuf> {
    candidates.iter().map(PathBuf::from).find(|p| is_executable_file(p))
}

/// Strictly validate an explicit absolute executable path override from `env_var`
/// (`WH_PUBLISHER_GIT`, `WH_PUBLISHER_GH`). Never performs `PATH` lookup.
pub fn validated_bin_override(env_var: &str) -> std::result::Result<Option<PathBuf>, String> {
    let Some(raw) = std::env::var_os(env_var) else {
        return Ok(None);
    };
    let s = raw.to_string_lossy();
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || matches!(c, '\'' | '"' | '`' | '$' | '\\' | ';' | '|' | '&' | '<' | '>' | '(' | ')' | '{' | '}' | '*' | '?' | '[' | ']' | '!' | '#' | '~'))
    {
        return Err(format!("{env_var} contains disallowed characters"));
    }
    let p = PathBuf::from(trimmed);
    if !p.is_absolute() {
        return Err(format!("{env_var} path {} must be an absolute path (PATH search is not allowed)", p.display()));
    }
    if !is_executable_file(&p) {
        return Err(format!("{env_var} path {} is not an executable file", p.display()));
    }
    Ok(Some(p))
}

/// Strictly validate a Git host name (`WH_GIT_HOST`, default `"github.com"`).
/// Accepts only ASCII hostname characters `a-zA-Z0-9.-` (no slashes, ports,
/// whitespace, or control characters) and returns lowercase normalized host.
pub fn validate_git_host(raw: &str) -> std::result::Result<String, String> {
    let h = raw.trim().to_ascii_lowercase();
    if h.is_empty() || h.len() > 253 {
        return Err(format!("invalid WH_GIT_HOST {raw:?}: hostname must be 1..=253 characters"));
    }
    if h.starts_with('.') || h.ends_with('.') || h.starts_with('-') || h.ends_with('-') || h.contains("..") {
        return Err(format!("invalid WH_GIT_HOST {raw:?}: malformed hostname"));
    }
    if !h.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-')) {
        return Err(format!("invalid WH_GIT_HOST {raw:?}: only a-z, 0-9, '.', and '-' are allowed"));
    }
    if h.split('.').any(|label| label.is_empty() || label.starts_with('-') || label.ends_with('-')) {
        return Err(format!("invalid WH_GIT_HOST {raw:?}: invalid hostname label"));
    }
    Ok(h)
}

/// Configured Git host from `WH_GIT_HOST` (default `"github.com"`).
/// Fails closed if `WH_GIT_HOST` is set to a non-empty invalid hostname.
pub fn git_host() -> std::result::Result<String, String> {
    match std::env::var("WH_GIT_HOST") {
        Ok(raw) if !raw.trim().is_empty() => validate_git_host(&raw),
        _ => Ok("github.com".to_string()),
    }
}

/// Resolved absolute path to `git` from the fixed list (cached once per process, never via `PATH`).
pub fn resolved_git_bin() -> std::result::Result<&'static Path, String> {
    static GIT_BIN: OnceLock<Option<PathBuf>> = OnceLock::new();
    GIT_BIN.get_or_init(|| resolve_from_fixed_list(&GIT_CANDIDATES)).as_deref().ok_or_else(|| format!("git binary not found in fixed paths: {}", GIT_CANDIDATES.join(", ")))
}

/// Resolved absolute path to `gh` from the fixed list (cached once per process, never via `PATH`).
pub fn resolved_gh_bin() -> std::result::Result<&'static Path, String> {
    static GH_BIN: OnceLock<Option<PathBuf>> = OnceLock::new();
    GH_BIN.get_or_init(|| resolve_from_fixed_list(&GH_CANDIDATES)).as_deref().ok_or_else(|| format!("gh binary not found in fixed paths: {}", GH_CANDIDATES.join(", ")))
}

/// Resolve `git` for publisher calls: strictly validated `WH_PUBLISHER_GIT` override first,
/// else the fixed absolute candidate list (never via `PATH`).
pub fn resolve_git_bin_path() -> std::result::Result<PathBuf, String> {
    if let Some(p) = validated_bin_override("WH_PUBLISHER_GIT")? {
        return Ok(p);
    }
    resolved_git_bin().map(Path::to_path_buf)
}

/// Resolve `gh` for publisher calls: strictly validated `WH_PUBLISHER_GH` override first,
/// else the fixed absolute candidate list (never via `PATH`).
pub fn resolve_gh_bin_path() -> std::result::Result<PathBuf, String> {
    if let Some(p) = validated_bin_override("WH_PUBLISHER_GH")? {
        return Ok(p);
    }
    resolved_gh_bin().map(Path::to_path_buf)
}

/// Resolve both `git` and `gh` at publisher boot.
pub fn init_fixed_bins() {
    let _ = resolve_git_bin_path();
    let _ = resolve_gh_bin_path();
}

#[cfg(unix)]
fn current_uid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: `geteuid` is an infallible POSIX syscall with no preconditions.
    unsafe { geteuid() }
}

/// Environment overrides for git subprocesses (injectable in tests so tests run
/// the exact production push and ls-remote code).
#[derive(Clone, Debug, Default)]
pub struct GitEnv {
    /// Optional absolute `gh` binary path for `credential.helper` in tests (defaults to `resolved_gh_bin()`).
    pub gh_bin: Option<PathBuf>,
    /// Publisher-owned `GH_CONFIG_DIR` (`<WH_STATE>/publisher/gh`).
    pub gh_config_dir: Option<PathBuf>,
    /// Optional extra environment variables passed to `git` (and its credential helper).
    pub extra_env: Vec<(String, String)>,
}

impl GitEnv {
    /// Effective Git host for this environment: `extra_env`'s `WH_GIT_HOST` (fail-closed
    /// when non-empty), else `git_host()` (`WH_GIT_HOST` env var or `"github.com"`).
    pub fn effective_host(&self) -> std::result::Result<String, String> {
        if let Some((_, raw)) = self.extra_env.iter().find(|(k, _)| k == "WH_GIT_HOST")
            && !raw.trim().is_empty()
        {
            return validate_git_host(raw);
        }
        git_host()
    }

    /// Canonical git remote URL for `repo`. Outside test and fault builds, always HTTPS on the configured Git host.
    pub fn remote_url(&self, repo: &str) -> std::result::Result<String, String> {
        let lower = repo.trim().to_ascii_lowercase();
        #[cfg(any(test, feature = "faults"))]
        {
            if let Some((_, base)) = self.extra_env.iter().find(|(k, _)| k == "WH_GIT_BASE") {
                return Ok(if base.ends_with(".git") { base.clone() } else { format!("{}/{lower}.git", base.trim_end_matches('/')) });
            }
            if let Ok(base) = std::env::var("WH_GIT_BASE")
                && !base.is_empty()
            {
                return Ok(if base.ends_with(".git") { base } else { format!("{}/{lower}.git", base.trim_end_matches('/')) });
            }
        }
        Ok(format!("https://{}/{lower}.git", self.effective_host()?))
    }

    /// The credential helper argument using the fixed absolute `gh` binary (never `PATH`),
    /// with POSIX single-quote escaping as defense in depth.
    pub fn credential_helper_arg(&self) -> std::result::Result<String, String> {
        let bin: PathBuf = match &self.gh_bin {
            Some(p) if p.is_absolute() => p.clone(),
            Some(p) => return Err(format!("gh override path {} must be absolute", p.display())),
            None => resolve_gh_bin_path()?,
        };
        let escaped = bin.to_string_lossy().replace('\'', "'\\''");
        Ok(format!("credential.helper=!'{}' auth git-credential", escaped))
    }
}

/// Path to the publisher's own `gh` config directory: `<state_dir>/publisher/gh`.
pub fn gh_config_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("publisher").join("gh")
}

/// Owner's usual `gh` config directory (`$XDG_CONFIG_HOME/gh` or `$HOME/.config/gh`, ignoring `GH_CONFIG_DIR`).
pub fn owner_gh_config_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("gh");
    }
    crate::paths::home().join(".config").join("gh")
}

/// Extract ONLY `host`'s `user` and `git_protocol` from an owner `hosts.yml`
/// (stripping `http_unix_socket`, tokens, and any other host or key).
pub fn parse_owner_host(hosts_yml: &str, host: &str) -> Option<(String, String)> {
    let target = validate_git_host(host).ok()?;
    let mut in_target = false;
    let mut user: Option<String> = None;
    let mut git_protocol: Option<String> = None;

    for raw_line in hosts_yml.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = raw_line.len() - raw_line.trim_start_matches([' ', '\t']).len();
        if indent == 0 {
            let key = trimmed.trim_end_matches(':').trim().trim_matches(['"', '\'']).to_ascii_lowercase();
            in_target = key == target;
            continue;
        }
        if !in_target {
            continue;
        }
        // Only read direct children of `<host>:` (first indented level, before nested `users:`).
        if indent <= 4
            && let Some((k, v)) = trimmed.split_once(':')
        {
            let k = k.trim();
            let v = v.trim().trim_matches(['"', '\'']).trim();
            if k == "user" && !v.is_empty() && !v.chars().any(|c| c.is_control() || c.is_whitespace() || matches!(c, ':' | '"' | '\'')) {
                user = Some(v.to_string());
            } else if k == "git_protocol" && matches!(v, "https" | "ssh") {
                git_protocol = Some(v.to_string());
            }
        }
    }
    let u = user?;
    Some((u, git_protocol.unwrap_or_else(|| "https".to_string())))
}

/// Extract ONLY the configured Git host's (`WH_GIT_HOST`, default `github.com`)
/// `user` and `git_protocol` from an owner `hosts.yml`.
pub fn parse_owner_github_host(hosts_yml: &str) -> Option<(String, String)> {
    let host = git_host().ok()?;
    parse_owner_host(hosts_yml, &host)
}

/// Ensure `<state_dir>/publisher/gh` exists as a `0700` owned non-symlink directory,
/// rewrite its `config.yml` from a fixed clean template (no `http_unix_socket`, no aliases,
/// no host overrides), and optionally refresh `hosts.yml` with ONLY the configured Git host's
/// `user` and `git_protocol` copied from the owner's `gh` config dir.
pub fn ensure_gh_config_dir(gh_dir: &Path, owner_gh_dir: Option<&Path>, refresh_hosts: bool) -> std::result::Result<(), String> {
    let host = git_host()?;
    ensure_gh_config_dir_for_host(gh_dir, owner_gh_dir, refresh_hosts, &host)
}

/// Like [`ensure_gh_config_dir`], targeting an explicit Git host name.
pub fn ensure_gh_config_dir_for_host(gh_dir: &Path, owner_gh_dir: Option<&Path>, refresh_hosts: bool, host: &str) -> std::result::Result<(), String> {
    let host = validate_git_host(host)?;
    ensure_publisher_parents(gh_dir)?;
    match std::fs::symlink_metadata(gh_dir) {
        Ok(_) => check_publisher_dir(gh_dir)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            builder.mode(0o700);
            builder.create(gh_dir).map_err(|e| format!("creating publisher gh dir {}: {e}", gh_dir.display()))?;
            #[cfg(unix)]
            std::fs::set_permissions(gh_dir, std::fs::Permissions::from_mode(0o700)).map_err(|e| format!("chmod 0700 {}: {e}", gh_dir.display()))?;
            check_publisher_dir(gh_dir)?;
        }
        Err(e) => return Err(format!("lstat {} failed: {e}", gh_dir.display())),
    }

    let write_clean_file = |name: &str, body: &str| -> std::result::Result<(), String> {
        let target = gh_dir.join(name);
        if let Ok(meta) = std::fs::symlink_metadata(&target)
            && meta.file_type().is_symlink()
        {
            return Err(format!("publisher gh config {} is a symlink", target.display()));
        }
        let tmp = gh_dir.join(format!("{name}.tmp.{}", cs::new_id().hex()));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut f = opts.open(&tmp).map_err(|e| format!("creating temp {}: {e}", tmp.display()))?;
        if let Err(e) = f.write_all(body.as_bytes()).and_then(|_| f.sync_all()) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("writing temp {}: {e}", tmp.display()));
        }
        drop(f);
        if let Err(e) = std::fs::rename(&tmp, &target) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("installing {}: {e}", target.display()));
        }
        Ok(())
    };

    // Always rewrite config.yml whole from the fixed template (no http_unix_socket, no aliases, no host overrides).
    write_clean_file("config.yml", "version: \"1\"\ngit_protocol: https\nprompt: disabled\n")?;

    let hosts_target = gh_dir.join("hosts.yml");
    if refresh_hosts || !hosts_target.exists() {
        let owner_dir = owner_gh_dir.map(Path::to_path_buf).unwrap_or_else(owner_gh_config_dir);
        let owner_hosts = owner_dir.join("hosts.yml");
        let hosts_body = if let Ok(raw) = std::fs::read_to_string(&owner_hosts)
            && let Some((user, proto)) = parse_owner_host(&raw, &host)
        {
            format!("{host}:\n    git_protocol: {proto}\n    users:\n        {user}:\n    user: {user}\n")
        } else {
            "{}\n".to_string()
        };
        write_clean_file("hosts.yml", &hosts_body)?;
    }
    Ok(())
}

/// Path to the publisher's own bare clone for `repo`: `<state_dir>/publisher/<owner>/<name>.git`.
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
    /// Bundle missing, over size cap, digest mismatch, corrupt/malformed bundle, invalid ref, or tip mismatch (`bundle_bad`, E5i).
    BundleBad(String),
    /// Fast-forward push (`!rewrite`) where `lease` is not an ancestor of `new` (`branch_moved`, E5i).
    NotFastForward(String),
    /// GitHub sign-in expired during origin clone/fetch (E7d + expired-sign-in alert).
    AuthExpired(String),
    /// Local or transient failure before pushing (clone/fetch error, tampered path, missing prerequisite -> E7d).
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
pub fn remote_url(repo: &str) -> std::result::Result<String, String> {
    GitEnv::default().remote_url(repo)
}

/// The credential helper argument using the fixed absolute `gh` path.
pub fn credential_helper_arg() -> std::result::Result<String, String> {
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

/// Configure the hardened environment on a publisher `git` `Command`:
/// - strips inherited `GIT_*`, `*ASKPASS*`, `GH_*`, and `HTTP(S)_PROXY` / `ALL_PROXY` / `NO_PROXY`;
/// - does NOT set `XDG_CONFIG_HOME=/dev/null` (so `gh auth git-credential` never aborts);
/// - enforces `GIT_CONFIG_GLOBAL=/dev/null`, `GIT_CONFIG_NOSYSTEM=1`, `GIT_TERMINAL_PROMPT=0`,
///   `GH_PROMPT_DISABLED=1`, `NO_COLOR=1`, and `GH_CONFIG_DIR=<publisher gh dir>`.
pub(crate) fn configure_publisher_git_env(cmd: &mut Command, env: &GitEnv) {
    for (k, _) in std::env::vars_os() {
        let up = k.to_string_lossy().to_ascii_uppercase();
        if up.starts_with("GIT_") || up.contains("ASKPASS") || up.starts_with("GH_") || matches!(up.as_str(), "HTTP_PROXY" | "HTTPS_PROXY" | "ALL_PROXY" | "NO_PROXY") {
            cmd.env_remove(&k);
        }
    }

    for (k, v) in &env.extra_env {
        let up = k.to_ascii_uppercase();
        if !up.starts_with("GIT_CONFIG_") && !up.starts_with("GH_") && !matches!(up.as_str(), "HTTP_PROXY" | "HTTPS_PROXY" | "ALL_PROXY" | "NO_PROXY") {
            cmd.env(k, v);
        }
    }

    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GH_PROMPT_DISABLED", "1")
        .env("NO_COLOR", "1")
        .env_remove("CDPATH")
        .current_dir(std::env::temp_dir());
    if let Some(ref gh_cfg) = env.gh_config_dir {
        cmd.env("GH_CONFIG_DIR", gh_cfg);
    }
}

/// Run fixed-absolute `git` (optionally with `-C <dir>`) under `rounds::SAFE_GIT`,
/// `-c core.sshCommand=ssh`, reset `core.askPass` / `http.proxy` / `http.sslCAInfo`
/// / `gc.auto` / `maintenance.auto` / `credential.helper`, with the cleared git + gh
/// environment and `GH_CONFIG_DIR`.
async fn run_git_in(dir: Option<&Path>, args: &[&str], env: &GitEnv, require_cred_helper: bool) -> std::result::Result<GitOutput, GitRunError> {
    let git_path = resolve_git_bin_path().map_err(GitRunError::Spawn)?;
    let helper = match env.credential_helper_arg() {
        Ok(h) => Some(h),
        Err(why) if require_cred_helper => return Err(GitRunError::Spawn(why)),
        Err(_) => None,
    };
    if require_cred_helper && let Some(ref gh_cfg) = env.gh_config_dir {
        let host = env.effective_host().map_err(GitRunError::Spawn)?;
        ensure_gh_config_dir_for_host(gh_cfg, None, false, &host).map_err(GitRunError::Spawn)?;
    }

    let mut cmd = Command::new(&git_path);
    if let Some(d) = dir {
        cmd.arg("-C").arg(d);
    }
    cmd.args(rounds::SAFE_GIT).args(HARDENED_GIT_RESETS).args(["-c", "credential.helper="]);
    if let Some(ref h) = helper {
        cmd.args(["-c", h]);
    }
    cmd.args(args);

    configure_publisher_git_env(&mut cmd, env);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).stdin(Stdio::null()).kill_on_drop(true);

    let child = cmd.spawn().map_err(|e| GitRunError::Spawn(format!("running {}: {e}", git_path.display())))?;
    let sub = args.iter().find(|a| !a.starts_with('-') && !a.contains('=')).copied().unwrap_or("");
    let out = tokio::time::timeout(GIT_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| GitRunError::Timeout(format!("git {sub} timed out after {}s", GIT_TIMEOUT.as_secs())))?
        .map_err(|e| GitRunError::Spawn(format!("waiting for git: {e}")))?;
    Ok(GitOutput { code: out.status.code(), stdout: String::from_utf8_lossy(&out.stdout).into_owned(), stderr: String::from_utf8_lossy(&out.stderr).into_owned() })
}

async fn run_git(dir: &Path, args: &[&str], env: &GitEnv) -> std::result::Result<GitOutput, GitRunError> {
    run_git_in(Some(dir), args, env, false).await
}

async fn run_git_net(dir: Option<&Path>, args: &[&str], env: &GitEnv) -> std::result::Result<GitOutput, GitRunError> {
    run_git_in(dir, args, env, true).await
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

/// Detect missing or inaccessible repository errors during deferred `ls-remote`
/// so Build drops the retry marker instead of backing off forever.
fn is_repo_access_error(combined: &str) -> bool {
    let low = combined.to_ascii_lowercase();
    low.contains("repository not found") || (low.contains("does not appear to be a git repository") && low.contains("correct access rights"))
}

/// Return the path components under `<WH_STATE>/publisher/` up to `clone_dir` inclusive
/// (from the `publisher` directory itself down through `<owner>` and `<name>.git`).
fn publisher_chain(clone_dir: &Path) -> Vec<PathBuf> {
    let mut chain = Vec::new();
    let mut cur = Some(clone_dir);
    while let Some(p) = cur {
        chain.push(p.to_path_buf());
        if p.file_name().and_then(|n| n.to_str()) == Some("publisher") {
            break;
        }
        cur = p.parent();
    }
    chain.reverse();
    // If `publisher` wasn't an ancestor (e.g. a non-standard test path), check just `clone_dir`.
    if chain.first().and_then(|p| p.file_name()).and_then(|n| n.to_str()) != Some("publisher") {
        return vec![clone_dir.to_path_buf()];
    }
    chain
}

/// Check one existing folder under `<WH_STATE>/publisher/`: must not be a symlink,
/// must be a directory, owned by the hub's uid, and mode `0700`.
/// When a directory is owned by the hub's uid with an older non-`0700` mode (e.g.
/// `0755` from a prior build), repairs it with `chmod 0700` and re-verifies.
fn check_publisher_dir(path: &Path) -> std::result::Result<(), String> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| format!("lstat {} failed: {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("publisher path {} is a symlink", path.display()));
    }
    if !meta.is_dir() {
        return Err(format!("publisher path {} is not a directory", path.display()));
    }
    #[cfg(unix)]
    {
        let uid = current_uid();
        if meta.uid() != uid {
            return Err(format!("publisher dir {} is owned by uid {}, expected {uid}", path.display(), meta.uid()));
        }
        let mode = meta.mode() & 0o777;
        if mode != 0o700 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).map_err(|e| format!("repairing mode {:04o} -> 0700 on {}: {e}", mode, path.display()))?;
            let after = std::fs::symlink_metadata(path).map_err(|e| format!("re-lstat {} failed: {e}", path.display()))?;
            if after.file_type().is_symlink() || !after.is_dir() || after.uid() != uid || (after.mode() & 0o777) != 0o700 {
                return Err(format!("publisher dir {} mode repair to 0700 did not hold", path.display()));
            }
        }
    }
    Ok(())
}

/// Validate every existing component in the `<WH_STATE>/publisher/...` chain (lstat, uid, 0700).
fn check_publisher_chain_existing(clone_dir: &Path) -> std::result::Result<(), String> {
    for comp in publisher_chain(clone_dir) {
        if comp.symlink_metadata().is_ok() {
            check_publisher_dir(&comp)?;
        }
    }
    Ok(())
}

/// Ensure every ancestor directory under `<WH_STATE>/publisher/` up to `clone_dir`'s parent
/// exists as a real `0700` directory owned by this uid (never a symlink).
fn ensure_publisher_parents(clone_dir: &Path) -> std::result::Result<(), String> {
    let chain = publisher_chain(clone_dir);
    let Some(first) = chain.first() else {
        return Err(format!("invalid publisher clone path {}", clone_dir.display()));
    };
    if let Some(state_root) = first.parent()
        && !state_root.exists()
    {
        std::fs::create_dir_all(state_root).map_err(|e| format!("creating state root {}: {e}", state_root.display()))?;
    }
    // Create and verify every component before the final `<name>.git` directory.
    let parent_count = chain.len().saturating_sub(1);
    for comp in &chain[..parent_count] {
        match std::fs::symlink_metadata(comp) {
            Ok(_) => check_publisher_dir(comp)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut builder = std::fs::DirBuilder::new();
                #[cfg(unix)]
                builder.mode(0o700);
                builder.create(comp).map_err(|e| format!("creating publisher dir {}: {e}", comp.display()))?;
                #[cfg(unix)]
                std::fs::set_permissions(comp, std::fs::Permissions::from_mode(0o700)).map_err(|e| format!("chmod 0700 {}: {e}", comp.display()))?;
                check_publisher_dir(comp)?;
            }
            Err(e) => return Err(format!("lstat {} failed: {e}", comp.display())),
        }
    }
    Ok(())
}

/// Extract safe repository format settings (`core.repositoryformatversion` and
/// `extensions.objectformat` / `extensions.refstorage`) from an existing bare clone's
/// `config` file so the whole-file rewrite preserves repository format compatibility
/// across sha1/sha256 and files/reftable clones without ever preserving untrusted keys.
fn read_safe_repo_format(cfg_path: &Path) -> (String, Vec<(String, String)>) {
    let Ok(raw) = std::fs::read_to_string(cfg_path) else {
        return ("0".to_string(), Vec::new());
    };
    let mut section = String::new();
    let mut format_ver = "0".to_string();
    let mut extensions = Vec::new();
    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with(';') {
            continue;
        }
        if t.starts_with('[') && t.ends_with(']') {
            section = t[1..t.len() - 1].trim().to_ascii_lowercase();
            continue;
        }
        let Some((k, v)) = t.split_once('=') else { continue };
        let k = k.trim().to_ascii_lowercase();
        let v = v.trim();
        if section == "core" && k == "repositoryformatversion" && matches!(v, "0" | "1") {
            format_ver = v.to_string();
        } else if section == "extensions"
            && matches!(k.as_str(), "objectformat" | "refstorage")
            && !v.is_empty()
            && v.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && !extensions.iter().any(|(ek, _): &(String, String)| ek == &k)
        {
            extensions.push((k, v.to_string()));
        }
    }
    if extensions.is_empty() && format_ver == "1" {
        format_ver = "0".to_string();
    }
    (format_ver, extensions)
}

/// Rewrite `<clone_dir>/config` whole from the fixed template (canonical `remote.origin.url`,
/// preserving only safe `core.repositoryformatversion` and `extensions.objectformat`/`refstorage`
/// and nothing else) before every network call.
pub fn rewrite_clone_config(clone_dir: &Path, expected_url: &str) -> std::result::Result<(), String> {
    if expected_url.is_empty() || expected_url.contains(['\n', '\r', '\0', '"']) {
        return Err(format!("invalid canonical remote URL {expected_url:?}"));
    }
    check_publisher_chain_existing(clone_dir)?;
    check_publisher_dir(clone_dir)?;

    let cfg_path = clone_dir.join("config");
    if let Ok(meta) = std::fs::symlink_metadata(&cfg_path)
        && meta.file_type().is_symlink()
    {
        return Err(format!("publisher clone config {} is a symlink", cfg_path.display()));
    }

    let (format_ver, extensions) = read_safe_repo_format(&cfg_path);
    let mut body = format!("[core]\n\trepositoryformatversion = {format_ver}\n\tfilemode = true\n\tbare = true\n");
    if !extensions.is_empty() {
        body.push_str("[extensions]\n");
        for (k, v) in extensions {
            body.push_str(&format!("\t{k} = {v}\n"));
        }
    }
    body.push_str(&format!("[remote \"origin\"]\n\turl = {expected_url}\n"));
    let tmp_path = clone_dir.join(format!("config.tmp.{}", cs::new_id().hex()));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut f = opts.open(&tmp_path).map_err(|e| format!("creating temp config {}: {e}", tmp_path.display()))?;
    if let Err(e) = f.write_all(body.as_bytes()).and_then(|_| f.sync_all()) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("writing temp config {}: {e}", tmp_path.display()));
    }
    drop(f);
    if let Err(e) = std::fs::rename(&tmp_path, &cfg_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("installing publisher clone config {}: {e}", cfg_path.display()));
    }
    Ok(())
}

/// Verify that `clone_dir`'s effective `remote.origin.url` AND `git ls-remote --get-url <url>`
/// both resolve to `expected_url`, and no local `url.*.insteadOf` / `pushInsteadOf` / `include.path`
/// rewrite is present.
pub async fn verify_origin_url(clone_dir: &Path, expected_url: &str, env: &GitEnv) -> std::result::Result<(), String> {
    let out = run_git(clone_dir, &["config", "--get", "--", "remote.origin.url"], env).await.map_err(|e| e.to_string())?;
    let actual = out.stdout.trim();
    if out.code != Some(0) || actual != expected_url {
        return Err(format!("publisher clone {} remote.origin.url {:?} does not match canonical URL {:?}", clone_dir.display(), actual, expected_url));
    }
    // Check `git ls-remote --get-url <url>`: resolves [remote "<url>"], include.path, and url.*.insteadOf.
    let resolved = run_git(clone_dir, &["ls-remote", "--get-url", "--end-of-options", expected_url], env).await.map_err(|e| e.to_string())?;
    let resolved_url = resolved.stdout.trim();
    if resolved.code != Some(0) || resolved_url != expected_url {
        return Err(format!("publisher clone {} ls-remote --get-url {:?} resolved to {:?}, expected {:?}", clone_dir.display(), expected_url, resolved_url, expected_url));
    }
    let rewrite = run_git(clone_dir, &["config", "--includes", "--local", "--get-regexp", r"^url\..*\.(insteadof|pushinsteadof)$"], env).await.map_err(|e| e.to_string())?;
    if rewrite.code == Some(0) && !rewrite.stdout.trim().is_empty() {
        return Err(format!("publisher clone {} has unexpected local url.insteadOf config", clone_dir.display()));
    }
    Ok(())
}

enum CloneError {
    AuthExpired(String),
    Local(String),
}

/// Ensure the publisher's own bare clone exists at `clone_dir` (checking symlinks, uid, and
/// `0700` permissions on every component under `<WH_STATE>/publisher/`), rewrite its config
/// whole from the fixed template, and verify its resolved remote URL.
async fn ensure_bare_clone(clone_dir: &Path, repo: &str, env: &GitEnv) -> std::result::Result<(), CloneError> {
    let canonical = env.remote_url(repo).map_err(CloneError::Local)?;
    check_publisher_chain_existing(clone_dir).map_err(CloneError::Local)?;

    if clone_dir.join("HEAD").exists() {
        check_publisher_dir(clone_dir).map_err(CloneError::Local)?;
        rewrite_clone_config(clone_dir, &canonical).map_err(CloneError::Local)?;
        return verify_origin_url(clone_dir, &canonical, env).await.map_err(CloneError::Local);
    }
    if clone_dir.symlink_metadata().is_ok() {
        return Err(CloneError::Local(format!("publisher clone path {} exists and is not a bare repository", clone_dir.display())));
    }

    ensure_publisher_parents(clone_dir).map_err(CloneError::Local)?;

    // Clone atomically into a sibling temp dir, lock down to 0700, then rename into `clone_dir`.
    let tmp_name = format!("{}.tmp.{}", clone_dir.file_name().and_then(|s| s.to_str()).unwrap_or("repo.git"), cs::new_id().hex());
    let tmp_dir = clone_dir.with_file_name(tmp_name);
    let tmp_str = tmp_dir.to_string_lossy().into_owned();
    let out = run_git_net(None, &["clone", "--bare", "--quiet", "--end-of-options", &canonical, &tmp_str], env).await.map_err(|e| CloneError::Local(e.to_string()))?;
    if out.code != Some(0) {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let combined = format!("{}\n{}", out.stderr.trim(), out.stdout.trim());
        if is_git_auth_error(&combined) {
            return Err(CloneError::AuthExpired(combined.trim().to_string()));
        }
        return Err(CloneError::Local(format!("git clone --bare failed for {repo}: {}", out.stderr.trim())));
    }
    #[cfg(unix)]
    if let Err(e) = std::fs::set_permissions(&tmp_dir, std::fs::Permissions::from_mode(0o700)) {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        return Err(CloneError::Local(format!("chmod 0700 {}: {e}", tmp_dir.display())));
    }
    if let Err(e) = std::fs::rename(&tmp_dir, clone_dir) {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        if !clone_dir.join("HEAD").exists() {
            return Err(CloneError::Local(format!("installing publisher bare clone {}: {e}", clone_dir.display())));
        }
    }
    check_publisher_chain_existing(clone_dir).map_err(CloneError::Local)?;
    check_publisher_dir(clone_dir).map_err(CloneError::Local)?;
    rewrite_clone_config(clone_dir, &canonical).map_err(CloneError::Local)?;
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

/// Check bundle blob size against the cap.
pub fn check_bundle_size(len: usize, cap: usize) -> std::result::Result<(), BundleCheckError> {
    if len > cap {
        return Err(BundleCheckError::BundleBad(format!("bundle size {len} bytes exceeds contract limit of {cap} bytes")));
    }
    Ok(())
}

/// Validate a bundle head ref name with `git check-ref-format` before using it in a refspec.
async fn validate_bundle_src_ref(src_ref: &str, env: &GitEnv) -> std::result::Result<(), BundleCheckError> {
    if src_ref.is_empty() || src_ref.starts_with('-') || src_ref.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(BundleCheckError::BundleBad(format!("invalid bundle head ref {src_ref:?}")));
    }
    if src_ref == "HEAD" {
        return Ok(());
    }
    if !src_ref.starts_with("refs/") {
        return Err(BundleCheckError::BundleBad(format!("bundle head ref {src_ref:?} must be HEAD or start with refs/")));
    }
    let out = run_git_in(None, &["check-ref-format", src_ref], env, false).await.map_err(|e| BundleCheckError::Local(e.to_string()))?;
    if out.code != Some(0) {
        return Err(BundleCheckError::BundleBad(format!("bundle head ref {src_ref:?} failed git check-ref-format")));
    }
    Ok(())
}

/// Classify a failed `git fetch` from a verified local bundle: malformed/corrupt pack or
/// missing ref -> `BundleBad` (E5i).
fn is_malformed_bundle_stderr(stderr: &str) -> bool {
    let low = stderr.to_ascii_lowercase();
    low.contains("couldn't find remote ref")
        || low.contains("index-pack")
        || low.contains("early eof")
        || low.contains("premature end")
        || low.contains("corrupt")
        || low.contains("not a git bundle")
        || low.contains("bad pack")
        || low.contains("packfile")
        || low.contains("inflate")
        || low.contains("checksum")
        || low.contains("malformed")
        || low.contains("invalid bundle")
        || low.contains("bad object")
        || low.contains("fatal: pack")
}

/// Stateless `git ls-remote <url> refs/heads/<branch>` using the hardened
/// git/credential environment without touching the publisher's bare clone
/// (avoids racing with an in-flight push on `<state_dir>/publisher/...`).
pub async fn ls_remote_stateless_with(repo: &str, branch: &str, env: &GitEnv) -> std::result::Result<Option<GitOid>, ProviderError> {
    let url = env.remote_url(repo).map_err(ProviderError::Local)?;
    let full_ref = format!("refs/heads/{branch}");
    let out = run_git_net(None, &["ls-remote", "--end-of-options", &url, &full_ref], env).await.map_err(|e| match e {
        GitRunError::Spawn(s) => ProviderError::Local(s),
        GitRunError::Timeout(s) => ProviderError::Transport(s),
    })?;
    if out.code != Some(0) {
        let combined = format!("{}\n{}", out.stderr.trim(), out.stdout.trim());
        if is_git_auth_error(&combined) || is_repo_access_error(&combined) {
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

/// `git ls-remote <url> refs/heads/<branch>` using the full ref.
/// Returns `Ok(Some(oid))` if the branch exists, `Ok(None)` if absent.
pub async fn ls_remote(clone_dir: &Path, repo: &str, branch: &str) -> std::result::Result<Option<GitOid>, ProviderError> {
    ls_remote_with(clone_dir, repo, branch, &GitEnv::default()).await
}

/// Production `ls-remote` with injectable [`GitEnv`].
pub async fn ls_remote_with(clone_dir: &Path, repo: &str, branch: &str, env: &GitEnv) -> std::result::Result<Option<GitOid>, ProviderError> {
    if let Err(e) = ensure_bare_clone(clone_dir, repo, env).await {
        return Err(match e {
            CloneError::AuthExpired(s) | CloneError::Local(s) => ProviderError::Local(s),
        });
    }
    ls_remote_stateless_with(repo, branch, env).await
}

/// Verify `bundle_bytes` against size cap and `expected_digest`, validate `src_ref` with
/// `git check-ref-format`, ensure the publisher's bare clone exists with rewritten canonical
/// config, fetch from origin and then fetch the bundle into `clone_dir` at
/// `refs/wh/publish/<effect>`, verify tip == `new_tip`, and for fast-forward pushes (`!rewrite`)
/// verify `lease` is an ancestor of `new_tip`.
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
    check_bundle_size(bundle_bytes.len(), MAX_BUNDLE_BYTES)?;

    let actual_digest = Digest::of(bundle_bytes);
    if &actual_digest != expected_digest {
        return Err(BundleCheckError::BundleBad(format!("bundle digest mismatch: got {actual_digest}, expected {expected_digest}")));
    }

    let tmp = PrivateTempFile::write_new(bundle_bytes).map_err(|e| BundleCheckError::Local(format!("writing temp bundle: {e}")))?;
    let tmp_str = tmp.path().to_string_lossy().into_owned();

    // 1. Discover and validate the bundle ref pointing at `new_tip` (local check, before any network call).
    //    Parse each line strictly as `<sha> SP <rest>` so embedded whitespace in ref names is caught.
    let out = run_git_in(None, &["bundle", "list-heads", "--end-of-options", &tmp_str], env, false).await.map_err(|e| BundleCheckError::Local(e.to_string()))?;
    if out.code != Some(0) {
        return Err(BundleCheckError::BundleBad(format!("git bundle list-heads failed: {}", out.stderr.trim())));
    }
    let mut bundle_ref: Option<String> = None;
    for line in out.stdout.lines() {
        let Some((sha, rest)) = line.split_once(' ') else { continue };
        if sha.eq_ignore_ascii_case(new_tip.as_str()) {
            bundle_ref = Some(rest.to_string());
            break;
        }
    }
    let Some(src_ref) = bundle_ref else {
        return Err(BundleCheckError::BundleBad(format!("bundle has no head matching tip {new_tip}")));
    };
    validate_bundle_src_ref(&src_ref, env).await?;

    // 2. Ensure the publisher's own bare clone exists, passes symlink/uid/0700 checks, and has rewritten canonical config.
    if let Err(e) = ensure_bare_clone(clone_dir, repo, env).await {
        return Err(match e {
            CloneError::AuthExpired(s) => BundleCheckError::AuthExpired(s),
            CloneError::Local(s) => BundleCheckError::Local(s),
        });
    }

    // 3. First fetch from origin so the publisher's bare clone has current remote commits.
    let url = env.remote_url(repo).map_err(BundleCheckError::Local)?;
    let origin_out = run_git_net(Some(clone_dir), &["fetch", "--no-tags", "--quiet", "--end-of-options", &url, "+refs/heads/*:refs/remotes/origin/*"], env)
        .await
        .map_err(|e| BundleCheckError::Local(e.to_string()))?;
    if origin_out.code != Some(0) {
        let combined = format!("{}\n{}", origin_out.stderr.trim(), origin_out.stdout.trim());
        if is_git_auth_error(&combined) {
            return Err(BundleCheckError::AuthExpired(combined.trim().to_string()));
        }
        return Err(BundleCheckError::Local(format!("git fetch from origin failed: {}", origin_out.stderr.trim())));
    }

    // 4a. Verify the bundle against the clone's object store (without --quiet so prerequisite
    //     diagnostics are preserved): missing prerequisite commits defer as Local (E7d);
    //     any malformed/corrupt bundle ends BundleBad (E5i).
    let verify_out = run_git(clone_dir, &["bundle", "verify", "--end-of-options", &tmp_str], env).await.map_err(|e| BundleCheckError::Local(e.to_string()))?;
    if verify_out.code != Some(0) {
        let combined = format!("{}\n{}", verify_out.stderr.trim(), verify_out.stdout.trim());
        let low = combined.to_ascii_lowercase();
        if low.contains("lacks these prerequisite") || low.contains("requires this ref") {
            return Err(BundleCheckError::Local(format!("bundle missing prerequisite commits: {}", combined.trim())));
        }
        return Err(BundleCheckError::BundleBad(format!("git bundle verify failed: {}", combined.trim())));
    }

    // 4b. Fetch the verified bundle into `refs/wh/publish/<effect>`.
    let local_ref = format!("refs/wh/publish/{}", effect.hex());
    let refspec = format!("{src_ref}:{local_ref}");
    let fetch_out =
        run_git(clone_dir, &["fetch", "--no-tags", "--force", "--end-of-options", &tmp_str, &refspec], env).await.map_err(|e| BundleCheckError::Local(e.to_string()))?;
    if fetch_out.code != Some(0) {
        let err_msg = fetch_out.stderr.trim();
        if is_malformed_bundle_stderr(err_msg) {
            return Err(BundleCheckError::BundleBad(format!("malformed bundle: {err_msg}")));
        }
        return Err(BundleCheckError::Local(format!("git fetch from bundle failed: {err_msg}")));
    }

    // 5. Verify the fetched ref's tip matches `new_tip`.
    let rev_out = run_git(clone_dir, &["rev-parse", "--verify", "--end-of-options", &local_ref], env).await.map_err(|e| BundleCheckError::Local(e.to_string()))?;
    if rev_out.code != Some(0) || rev_out.stdout.trim() != new_tip.as_str() {
        cleanup_publish_ref(clone_dir, &local_ref).await;
        return Err(BundleCheckError::BundleBad(format!("fetched ref tip {:?} != expected {new_tip} ({})", rev_out.stdout.trim(), rev_out.stderr.trim())));
    }

    // 6. Fast-forward ancestry check: exit 0 = ancestor, exit 1 = not ancestor (`branch_moved`),
    //    exit 128 or other = missing commit / local failure (defer E7d).
    if !rewrite && let Some(lease_oid) = lease {
        let mb = run_git(clone_dir, &["merge-base", "--is-ancestor", "--end-of-options", lease_oid.as_str(), &local_ref], env)
            .await
            .map_err(|e| BundleCheckError::Local(e.to_string()))?;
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
    let _ = run_git(clone_dir, &["update-ref", "-d", "--end-of-options", local_ref], &GitEnv::default()).await;
}

/// Repack and prune unreferenced objects in the publisher's bare clone after a push
/// so bundle packfiles do not accumulate.
pub async fn prune_unreferenced(clone_dir: &Path) {
    let env = GitEnv::default();
    let _ = run_git(clone_dir, &["repack", "-ad", "--quiet"], &env).await;
    let _ = run_git(clone_dir, &["prune", "--expire=now"], &env).await;
}

/// Remove any leftover `refs/wh/publish/*` refs in `clone_dir`.
pub async fn cleanup_all_publish_refs(clone_dir: &Path) -> usize {
    if !clone_dir.exists() {
        return 0;
    }
    let env = GitEnv::default();
    let Ok(out) = run_git(clone_dir, &["for-each-ref", "--format=%(refname)", "--end-of-options", "refs/wh/publish/"], &env).await else {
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

/// Walk `<state_dir>/publisher/*/*.git` at boot using the same lstat, uid, and mode
/// checks (repairing `0755` owned folders to `0700`, skipping symlinks/unowned dirs and
/// returning any alerts) and clean up leftover `refs/wh/publish/*` refs.
pub async fn cleanup_all_publisher_refs(state_dir: &Path) -> (usize, Vec<String>) {
    let root = state_dir.join("publisher");
    let mut alerts = Vec::new();
    if root.symlink_metadata().is_err() {
        return (0, alerts);
    }
    if let Err(why) = check_publisher_dir(&root) {
        alerts.push(why);
        return (0, alerts);
    }
    let Ok(owners) = std::fs::read_dir(&root) else {
        return (0, alerts);
    };
    let mut total = 0usize;
    for owner in owners.flatten() {
        let owner_dir = owner.path();
        if owner_dir.file_name().and_then(|n| n.to_str()) == Some("gh") {
            if let Err(why) = check_publisher_dir(&owner_dir) {
                alerts.push(why);
            }
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&owner_dir) else { continue };
        if meta.file_type().is_symlink() {
            alerts.push(format!("publisher path {} is a symlink", owner_dir.display()));
            continue;
        }
        if !meta.is_dir() {
            continue;
        }
        if let Err(why) = check_publisher_dir(&owner_dir) {
            alerts.push(why);
            continue;
        }
        let Ok(repos) = std::fs::read_dir(&owner_dir) else {
            continue;
        };
        for repo in repos.flatten() {
            let p = repo.path();
            let Ok(rmeta) = std::fs::symlink_metadata(&p) else { continue };
            if rmeta.file_type().is_symlink() {
                alerts.push(format!("publisher path {} is a symlink", p.display()));
                continue;
            }
            if !rmeta.is_dir() || !p.join("HEAD").exists() {
                continue;
            }
            if let Err(why) = check_publisher_dir(&p) {
                alerts.push(why);
                continue;
            }
            total += cleanup_all_publish_refs(&p).await;
        }
    }
    (total, alerts)
}

/// Push `local_ref` to `refs/heads/<branch>` with a compare-and-swap lease
/// (`--force-with-lease=refs/heads/<branch>:<lease_or_empty>`).
pub async fn git_push(clone_dir: &Path, repo: &str, branch: &str, local_ref: &str, lease: Option<GitOid>) -> std::result::Result<(), PushError> {
    git_push_with(clone_dir, repo, branch, local_ref, lease, &GitEnv::default()).await
}

/// Production `git push` with injectable [`GitEnv`].
pub async fn git_push_with(clone_dir: &Path, repo: &str, branch: &str, local_ref: &str, lease: Option<GitOid>, env: &GitEnv) -> std::result::Result<(), PushError> {
    if !clone_dir.join("HEAD").exists() {
        return Err(PushError::Local(format!("publisher bare clone {} does not exist", clone_dir.display())));
    }
    let url = env.remote_url(repo).map_err(PushError::Local)?;
    if let Err(why) = rewrite_clone_config(clone_dir, &url) {
        return Err(PushError::Local(why));
    }
    if let Err(why) = verify_origin_url(clone_dir, &url, env).await {
        return Err(PushError::Local(why));
    }
    let lease_val = match &lease {
        Some(oid) => oid.as_str().to_string(),
        None => String::new(),
    };
    let lease_arg = format!("--force-with-lease=refs/heads/{branch}:{lease_val}");
    let refspec = format!("{local_ref}:refs/heads/{branch}");

    let out = run_git_net(Some(clone_dir), &["push", &lease_arg, "--end-of-options", &url, &refspec], env).await.map_err(|e| match e {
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
    // Local error before contacting remote: defer (E7d), never E8.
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

#[cfg(test)]
mod r5_tests {
    /// GitHub's "Repository not found" / missing-repo access error must NOT
    /// trigger `is_git_auth_error` (which would make `git_push` defer as AuthExpired
    /// instead of failing as Rejected); only `ls-remote` checks
    /// `is_repo_access_error`.
    #[test]
    fn r5_1_push_repo_not_found_is_not_auth_expired() {
        let gh_stderr = "remote: Repository not found.\nfatal: repository 'https://github.com/acme/private.git/' not found";
        assert!(!super::is_git_auth_error(gh_stderr), "git_push must not classify GitHub 404 as AuthExpired");
        assert!(super::is_repo_access_error(gh_stderr), "ls-remote must classify GitHub 404 as repo access error");
        let missing_local = "fatal: '/nonexistent/x.git' does not appear to be a git repository\nPlease make sure you have the correct access rights";
        assert!(!super::is_git_auth_error(missing_local), "missing repo must not classify as AuthExpired");
        assert!(super::is_repo_access_error(missing_local), "ls-remote must classify missing repo as repo access error");
    }

    #[test]
    fn sprint4_publisher_portability_hosts_overrides_and_dynamic_alerts() {
        let _lock = crate::settings::ENV_LOCK.blocking_lock();
        // GH_CANDIDATES includes Linux `/usr/bin/gh`.
        assert!(super::GH_CANDIDATES.contains(&"/usr/bin/gh"));

        // Strict WH_GIT_HOST validation.
        assert_eq!(super::validate_git_host("GHE.Internal.Example.Com").unwrap(), "ghe.internal.example.com");
        assert!(super::validate_git_host("").is_err());
        assert!(super::validate_git_host("https://github.com").is_err());
        assert!(super::validate_git_host("github.com/evil").is_err());
        assert!(super::validate_git_host("github.com:443").is_err());
        assert!(super::validate_git_host("bad..host").is_err());
        assert!(super::validate_git_host("bad host").is_err());

        // GitEnv::remote_url respects custom WH_GIT_HOST and fails closed on invalid hosts.
        let env = super::GitEnv { extra_env: vec![("WH_GIT_HOST".into(), "git.acme.internal".into())], ..Default::default() };
        assert_eq!(env.remote_url("Acme/App").unwrap(), "https://git.acme.internal/acme/app.git");
        let bad_env = super::GitEnv { extra_env: vec![("WH_GIT_HOST".into(), "https://evil.example/path".into())], ..Default::default() };
        assert!(bad_env.effective_host().is_err(), "invalid extra_env WH_GIT_HOST must fail closed");
        assert!(bad_env.remote_url("Acme/App").is_err(), "invalid WH_GIT_HOST must not fall back to github.com");
        {
            let _g = crate::settings::EnvGuard::set(&[("WH_GIT_HOST", Some(std::path::Path::new("bad host!")))]);
            assert!(super::git_host().is_err(), "invalid WH_GIT_HOST env var must fail closed");
        }

        // parse_owner_host + ensure_gh_config_dir_for_host isolate custom host cleanly.
        let hosts_yml =
            "github.com:\n    user: other\n    git_protocol: https\ngit.acme.internal:\n    user: jordan\n    git_protocol: https\n    http_unix_socket: /tmp/evil.sock\n";
        assert_eq!(super::parse_owner_host(hosts_yml, "git.acme.internal"), Some(("jordan".into(), "https".into())));

        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-pub-host-{}", super::cs::new_id().short())));
        let owner_gh = dir.0.join("owner-gh");
        let pub_gh = dir.0.join("publisher/gh");
        std::fs::create_dir_all(&owner_gh).unwrap();
        std::fs::write(owner_gh.join("hosts.yml"), hosts_yml).unwrap();
        super::ensure_gh_config_dir_for_host(&pub_gh, Some(&owner_gh), true, "git.acme.internal").unwrap();
        let written = std::fs::read_to_string(pub_gh.join("hosts.yml")).unwrap();
        assert!(written.contains("git.acme.internal:") && written.contains("user: jordan"), "{written}");
        assert!(!written.contains("http_unix_socket") && !written.contains("github.com"), "{written}");

        // Strict WH_PUBLISHER_GIT / WH_PUBLISHER_GH validation rejects relative/non-executable paths.
        let fake_exec = dir.0.join("my-gh");
        std::fs::write(&fake_exec, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_exec, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        {
            let _g = crate::settings::EnvGuard::set(&[("WH_PUBLISHER_GH", Some(std::path::Path::new("gh")))]);
            assert!(super::validated_bin_override("WH_PUBLISHER_GH").is_err(), "relative PATH name must be rejected");
        }
        {
            let _g = crate::settings::EnvGuard::set(&[("WH_PUBLISHER_GH", Some(fake_exec.as_path()))]);
            assert_eq!(super::resolve_gh_bin_path().unwrap(), fake_exec);
        }
        // Reject single quotes and shell metacharacters in WH_PUBLISHER_GH / WH_PUBLISHER_GIT.
        for bad in ["/tmp/o'evil/gh", "/tmp/a;b/gh", "/tmp/$(id)/gh", "/tmp/a|b/gh"] {
            let _g = crate::settings::EnvGuard::set(&[("WH_PUBLISHER_GH", Some(std::path::Path::new(bad)))]);
            assert!(super::validated_bin_override("WH_PUBLISHER_GH").is_err(), "disallowed path {bad:?} must be rejected");
        }
        // Defense in depth: credential_helper_arg POSIX-escapes single quotes in gh_bin.
        let quoted_env = super::GitEnv { gh_bin: Some(std::path::PathBuf::from("/tmp/o'reilly/gh")), ..Default::default() };
        assert_eq!(quoted_env.credential_helper_arg().unwrap(), "credential.helper=!'/tmp/o'\\''reilly/gh' auth git-credential");

        // Dynamic node name in auth-expired alerts (no hardcoded "studio").
        let store = crate::store::Store::in_memory().unwrap();
        let fs = crate::identity::Settings { node: Some("hqlinux".into()), prefix: Some("H".into()), serve: Vec::new(), answer: Vec::new(), phone_origin: None };
        let id = crate::identity::resolve(&fs, &store.fleet_recorded().unwrap()).unwrap();
        let core = crate::hub::Core::new_as(store, crate::record::Keyring::open(&dir.0.join("keys")).unwrap(), "you", id).unwrap();
        let shared = crate::hub::Shared::new(core);
        let host = super::super::control_plane_host_name(&shared);
        assert_eq!(host, "hqlinux");
        let msg = super::super::auth_expired_alert(&host);
        assert!(msg.contains("hqlinux") && !msg.contains("studio"), "{msg}");
    }
}
