//! The single credentialed publisher:
//!
//! - Runs as one supervised task in `wh serve` (`publisher::run(shared)`) only
//!   when `control::role::intake` is true.
//! - Uses Jordan's `gh` login behind the [`Credential`] trait (`GhCredential`).
//! - Enforces one effect in flight per repo (oldest eligible first), parallel
//!   across repos, 60 s deadlines, compare-and-swap leases on every push,
//!   preflight lookups before every send, absence proof rules (2 min + two
//!   reads 60 s apart where required), generation fencing with old-task joins,
//!   E13 restore handling, the `execution.publisher` kill switch, and durable
//!   hooks through `control::hooks`.

pub mod lookup;
pub mod push;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Result, anyhow};
use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::control::effects::{self, EffectActor, EffectFacts, EffectOn, EffectRow, LookupFact, cascade_parent_failed, docket_held, write_effect_entry};
use crate::control::hooks::{self, BoxFuture};
use crate::control::role;
use crate::control::store as cs;
use crate::control::views;
use crate::execution::codes::ReasonCode;
use crate::execution::effect::{ABSENCE_AFTER_MS, ABSENCE_GAP_MS, EffectKind, EffectState, Lookup, MAX_SENDS, Payload, PrRef, ProviderReceipt};
use crate::execution::ids::{ControlId, EffectId, GitOid};
use crate::hub::{Shared, Who};
use crate::settings::registry;

/// Meta key storing the publisher's monotonically increasing generation.
pub const META_PUBLISHER_GEN: &str = "exec.publisher_gen";

/// Meta key storing `exec.authority` as last seen by the publisher (E13).
pub const META_PUBLISHER_AUTHORITY: &str = "exec.publisher_authority";

/// Meta key storing the boot time of the most recent E13 restore sweep.
pub const META_PUBLISHER_RESTORED_AT: &str = "exec.publisher_restored_at";

/// Every provider call has a 60 s deadline.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// Default deferral delay when no `Retry-After` header is given (60 s).
const DEFAULT_DEFER_MS: u64 = 60_000;

/// Minimum continuous local-failure duration before raising publisher attention (10 min).
const LOCAL_FAIL_ATTENTION_MS: u64 = 10 * 60_000;

// ---- HTTP response and Credential trait --------------------------------------------------

/// Parsed response from `gh api --include`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    /// Lower-cased header names.
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

/// Errors from `Credential::api` or `Credential::login`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderError {
    /// Local failure before anything was sent (`gh` missing, not signed in, spawn error -> E7d).
    Local(String),
    /// Timeout (60 s), dropped connection, or unreadable response (-> E8).
    Transport(String),
    /// Non-2xx HTTP response with parsed status and headers.
    Http(HttpResponse),
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProviderError::Local(s) | ProviderError::Transport(s) => f.write_str(s),
            ProviderError::Http(r) => write!(f, "HTTP {}: {}", r.status, compact_detail(&r.body)),
        }
    }
}

/// The one credential interface the publisher uses.
/// Today: Jordan's `gh` login on the Studio ([`GhCredential`]).
pub trait Credential: Send + Sync {
    /// Run `gh api --include` (method, path, optional JSON body) with a 60 s deadline.
    fn api<'a>(&'a self, method: &'a str, path: &'a str, body: Option<String>) -> BoxFuture<'a, std::result::Result<HttpResponse, ProviderError>>;

    /// Return the signed-in GitHub login for this credential.
    fn login<'a>(&'a self) -> BoxFuture<'a, std::result::Result<String, ProviderError>>;

    /// `git ls-remote <url> refs/heads/<branch>` from the publisher's bare clone with a 60 s deadline.
    fn ls_remote<'a>(&'a self, clone_dir: &'a Path, repo: &'a str, branch: &'a str) -> BoxFuture<'a, std::result::Result<Option<GitOid>, ProviderError>>;

    /// `git push --force-with-lease=refs/heads/<branch>:<lease_or_empty> <url> <local_ref>:refs/heads/<branch>`.
    fn git_push<'a>(
        &'a self,
        clone_dir: &'a Path,
        repo: &'a str,
        branch: &'a str,
        local_ref: &'a str,
        lease: Option<GitOid>,
    ) -> BoxFuture<'a, std::result::Result<(), push::PushError>>;

    /// Environment for git subprocesses (injectable in tests).
    fn git_env(&self) -> push::GitEnv {
        push::GitEnv::default()
    }

    /// Pre-send check: verify `gh config get http_unix_socket` is empty before any send.
    fn check_gh_socket<'a>(&'a self) -> BoxFuture<'a, std::result::Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    /// Refresh publisher-owned `<WH_STATE>/publisher/gh` (`config.yml` + `hosts.yml`) at boot
    /// and after an auth-expired result.
    fn refresh_gh_config(&self) -> std::result::Result<(), String> {
        Ok(())
    }
}

/// Parse `gh api --include` stdout (status line, headers, blank line, body).
pub fn parse_http_include(raw: &str) -> std::result::Result<HttpResponse, String> {
    let mut rest = raw;
    loop {
        let trimmed = rest.trim_start_matches(['\r', '\n']);
        if !trimmed.starts_with("HTTP/") {
            return Err(format!("missing HTTP status line in gh output: {}", compact_detail(trimmed)));
        }
        let (head, body) = if let Some(pos) = trimmed.find("\r\n\r\n") {
            (&trimmed[..pos], &trimmed[pos + 4..])
        } else if let Some(pos) = trimmed.find("\n\n") {
            (&trimmed[..pos], &trimmed[pos + 2..])
        } else {
            return Err("missing header/body separator in gh output".into());
        };
        let mut lines = head.lines();
        let status_line = lines.next().ok_or_else(|| "empty HTTP status line".to_string())?;
        let status: u16 = status_line.split_whitespace().nth(1).and_then(|s| s.parse().ok()).ok_or_else(|| format!("invalid HTTP status line {status_line:?}"))?;
        // Skip interim 1xx responses (e.g. 100 Continue).
        if (100..200).contains(&status) {
            rest = body;
            continue;
        }
        let mut headers = BTreeMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        return Ok(HttpResponse { status, headers, body: body.trim_end_matches(['\r', '\n']).to_string() });
    }
}

/// Production [`Credential`] backed by Jordan's `gh` login (fixed absolute path,
/// publisher-owned `GH_CONFIG_DIR`, cleared `GH_*` and proxy env, and fail-closed
/// `http_unix_socket` check before every `gh` call).
#[derive(Default)]
pub struct GhCredential {
    /// Optional absolute binary override for tests (defaults to `push::resolved_gh_bin()`).
    pub gh_override: Option<PathBuf>,
    /// Publisher-owned `GH_CONFIG_DIR` (`<WH_STATE>/publisher/gh`).
    pub gh_config_dir: Option<PathBuf>,
    /// Optional owner `gh` config dir override for tests (defaults to `$XDG_CONFIG_HOME/gh` or `$HOME/.config/gh`).
    pub owner_gh_dir: Option<PathBuf>,
    /// Optional extra env vars (for isolated tests without mutating process env).
    pub extra_env: Vec<(String, String)>,
}

impl GhCredential {
    pub fn new() -> Self {
        // Production and unit-test builds always use fixed `gh` paths and
        // the publisher's own `GH_CONFIG_DIR`, whatever `WH_GH` says. Only
        // `faults` e2e builds honor an absolute `WH_GH` stand-in path.
        #[cfg(feature = "faults")]
        let gh_override = std::env::var_os("WH_GH").filter(|v| !v.is_empty()).map(PathBuf::from).filter(|p| p.is_absolute());
        #[cfg(not(feature = "faults"))]
        let gh_override = None;
        Self { gh_override, gh_config_dir: Some(push::gh_config_dir(&crate::paths::state_dir())), owner_gh_dir: None, extra_env: Vec::new() }
    }

    fn bin(&self) -> std::result::Result<PathBuf, ProviderError> {
        match &self.gh_override {
            Some(p) if p.is_absolute() => Ok(p.clone()),
            Some(p) => Err(ProviderError::Local(format!("gh override path {} must be absolute", p.display()))),
            None => push::resolve_gh_bin_path().map_err(ProviderError::Local),
        }
    }

    /// Spawn `gh` directly with the cleared env and publisher-owned `GH_CONFIG_DIR`.
    async fn run_gh_raw(&self, args: &[&str], stdin: Option<String>) -> std::result::Result<(bool, String, String), ProviderError> {
        #[cfg(test)]
        if self.gh_override.is_none() {
            panic!("control::publisher::GhCredential::run_gh_raw() called in a unit test without a gh_override test stand-in");
        }
        let bin = self.bin()?;
        #[cfg(test)]
        crate::review::github::assert_test_gh_bin_is_standin(&bin, "control::publisher::GhCredential::run_gh_raw()");
        if let Some(ref gh_cfg) = self.gh_config_dir {
            push::ensure_gh_config_dir(gh_cfg, self.owner_gh_dir.as_deref(), false).map_err(ProviderError::Local)?;
        }
        let mut cmd = Command::new(&bin);
        cmd.args(args);

        // Strip all inherited GH_* and HTTP(S)_PROXY / ALL_PROXY / NO_PROXY variables
        // before setting only what the publisher controls.
        for (k, _) in std::env::vars_os() {
            let up = k.to_string_lossy().to_ascii_uppercase();
            if up.starts_with("GH_") || matches!(up.as_str(), "HTTP_PROXY" | "HTTPS_PROXY" | "ALL_PROXY" | "NO_PROXY") {
                cmd.env_remove(&k);
            }
        }

        for (k, v) in &self.extra_env {
            let up = k.to_ascii_uppercase();
            if !up.starts_with("GH_") && !matches!(up.as_str(), "HTTP_PROXY" | "HTTPS_PROXY" | "ALL_PROXY" | "NO_PROXY") {
                cmd.env(k, v);
            }
        }
        cmd.env("GH_PROMPT_DISABLED", "1")
            .env("NO_COLOR", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
            .kill_on_drop(true);
        if let Some(ref gh_cfg) = self.gh_config_dir {
            cmd.env("GH_CONFIG_DIR", gh_cfg);
        }
        let host = push::git_host().map_err(ProviderError::Local)?;
        if host != "github.com" {
            cmd.env("GH_HOST", &host);
        }
        let mut child = cmd.spawn().map_err(|e| ProviderError::Local(format!("cannot run {}: {e}", bin.display())))?;
        if let Some(input) = stdin {
            let mut si = child.stdin.take().ok_or_else(|| ProviderError::Local("gh stdin unavailable".into()))?;
            si.write_all(input.as_bytes()).await.map_err(|e| ProviderError::Local(format!("writing gh stdin: {e}")))?;
            drop(si);
        }
        let out = tokio::time::timeout(CALL_TIMEOUT, child.wait_with_output())
            .await
            .map_err(|_| ProviderError::Transport(format!("gh timed out after {}s", CALL_TIMEOUT.as_secs())))?
            .map_err(|e| ProviderError::Transport(format!("waiting for gh: {e}")))?;
        Ok((out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned()))
    }

    /// Defense-in-depth check: verify both top-level and configured host's
    /// `http_unix_socket` are empty before EVERY `gh` call, failing closed on any non-zero exit.
    async fn check_gh_socket_inner(&self) -> std::result::Result<(), ProviderError> {
        let host = push::git_host().map_err(ProviderError::Local)?;
        let host_args = ["config", "get", "-h", host.as_str(), "http_unix_socket"];
        for args in [&["config", "get", "http_unix_socket"][..], &host_args[..]] {
            let (ok, stdout, stderr) = self.run_gh_raw(args, None).await?;
            if !ok {
                return Err(ProviderError::Local(format!("checking gh http_unix_socket failed: {}", compact_detail(&stderr))));
            }
            if !stdout.trim().is_empty() {
                return Err(ProviderError::Local("gh is set to route requests through a socket".into()));
            }
        }
        Ok(())
    }

    async fn run_gh(&self, args: &[&str], stdin: Option<String>) -> std::result::Result<(bool, String, String), ProviderError> {
        self.check_gh_socket_inner().await?;
        self.run_gh_raw(args, stdin).await
    }
}

impl Credential for GhCredential {
    fn api<'a>(&'a self, method: &'a str, path: &'a str, body: Option<String>) -> BoxFuture<'a, std::result::Result<HttpResponse, ProviderError>> {
        Box::pin(async move {
            let mut args = vec!["api", "--include", "-X", method, path];
            if body.is_some() {
                args.push("--input");
                args.push("-");
            }
            let (ok, stdout, stderr) = self.run_gh(&args, body).await?;
            match parse_http_include(&stdout) {
                Ok(resp) if (200..300).contains(&resp.status) => Ok(resp),
                Ok(resp) => Err(ProviderError::Http(resp)),
                Err(parse_err) => {
                    let err_low = stderr.to_ascii_lowercase();
                    if !ok && (err_low.contains("not logged into") || err_low.contains("gh auth login") || err_low.contains("no such file")) {
                        Err(ProviderError::Local(compact_detail(&stderr)))
                    } else {
                        let msg = if stderr.trim().is_empty() { parse_err } else { compact_detail(&stderr) };
                        Err(ProviderError::Transport(msg))
                    }
                }
            }
        })
    }

    fn login<'a>(&'a self) -> BoxFuture<'a, std::result::Result<String, ProviderError>> {
        Box::pin(async move {
            let resp = self.api("GET", "user", None).await?;
            let v: Value = serde_json::from_str(&resp.body).map_err(|e| ProviderError::Transport(format!("invalid user JSON: {e}")))?;
            let login = v.get("login").and_then(Value::as_str).unwrap_or("").trim().to_string();
            if login.is_empty() {
                return Err(ProviderError::Local("gh returned no signed-in user; run gh auth login".into()));
            }
            Ok(login)
        })
    }

    fn ls_remote<'a>(&'a self, clone_dir: &'a Path, repo: &'a str, branch: &'a str) -> BoxFuture<'a, std::result::Result<Option<GitOid>, ProviderError>> {
        Box::pin(async move { push::ls_remote_with(clone_dir, repo, branch, &self.git_env()).await })
    }

    fn git_push<'a>(
        &'a self,
        clone_dir: &'a Path,
        repo: &'a str,
        branch: &'a str,
        local_ref: &'a str,
        lease: Option<GitOid>,
    ) -> BoxFuture<'a, std::result::Result<(), push::PushError>> {
        Box::pin(async move { push::git_push_with(clone_dir, repo, branch, local_ref, lease, &self.git_env()).await })
    }

    fn git_env(&self) -> push::GitEnv {
        push::GitEnv { gh_bin: self.gh_override.clone(), gh_config_dir: self.gh_config_dir.clone(), extra_env: self.extra_env.clone() }
    }

    fn check_gh_socket<'a>(&'a self) -> BoxFuture<'a, std::result::Result<(), String>> {
        Box::pin(async move { self.check_gh_socket_inner().await.map_err(|e| e.to_string()) })
    }

    fn refresh_gh_config(&self) -> std::result::Result<(), String> {
        if let Some(ref gh_cfg) = self.gh_config_dir {
            push::ensure_gh_config_dir(gh_cfg, self.owner_gh_dir.as_deref(), true)?;
        }
        Ok(())
    }
}

// ---- Publisher-level attention items -----------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertKind {
    AuthExpired,
    RateLimit,
    LocalFailure,
    GhSocket,
    BootFailed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PublisherAlert {
    pub kind: AlertKind,
    pub text: String,
    pub since: String,
}

fn alerts_store() -> &'static Mutex<BTreeMap<(ControlId, AlertKind), PublisherAlert>> {
    static A: OnceLock<Mutex<BTreeMap<(ControlId, AlertKind), PublisherAlert>>> = OnceLock::new();
    A.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn local_fail_since() -> &'static Mutex<HashMap<ControlId, String>> {
    static L: OnceLock<Mutex<HashMap<ControlId, String>>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(HashMap::new()))
}

fn raise_alert(control_id: ControlId, kind: AlertKind, text: String, at: &str) {
    let mut m = alerts_store().lock().unwrap_or_else(|e| e.into_inner());
    let entry = m.entry((control_id, kind)).or_insert_with(|| PublisherAlert { kind, text: String::new(), since: at.to_string() });
    entry.text = text;
}

fn clear_alert(control_id: ControlId, kind: AlertKind) {
    alerts_store().lock().unwrap_or_else(|e| e.into_inner()).remove(&(control_id, kind));
}

fn clear_alerts(control_id: ControlId) {
    alerts_store().lock().unwrap_or_else(|e| e.into_inner()).retain(|(cid, _), _| *cid != control_id);
    local_fail_since().lock().unwrap_or_else(|e| e.into_inner()).remove(&control_id);
}

// ---- Boot readiness gate ----------------------------------------------------------------

fn required_boots() -> &'static Mutex<HashSet<ControlId>> {
    static R: OnceLock<Mutex<HashSet<ControlId>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashSet::new()))
}

fn booted_controls() -> &'static Mutex<HashSet<ControlId>> {
    static B: OnceLock<Mutex<HashSet<ControlId>>> = OnceLock::new();
    B.get_or_init(|| Mutex::new(HashSet::new()))
}

fn boot_notify() -> &'static Arc<tokio::sync::Notify> {
    static N: OnceLock<Arc<tokio::sync::Notify>> = OnceLock::new();
    N.get_or_init(|| Arc::new(tokio::sync::Notify::new()))
}

/// Mark this hub's control plane as managed by the publisher supervisor: while
/// `role::intake` is true and the publisher has not finished booting,
/// controllers cannot propose effects.
pub fn require_boot(shared: &Shared) {
    let cid = {
        let core = shared.lock();
        cs::control_id(core.store.conn()).ok()
    };
    if let Some(cid) = cid {
        required_boots().lock().unwrap_or_else(|e| e.into_inner()).insert(cid);
        booted_controls().lock().unwrap_or_else(|e| e.into_inner()).remove(&cid);
    }
}

/// True when this hub's publisher supervisor is active and `Publisher::boot`
/// has not yet completed for the control plane (false in standalone unit tests
/// that never started the publisher supervisor).
pub fn boot_pending(c: &rusqlite::Connection) -> bool {
    let Ok(cid) = cs::control_id(c) else { return false };
    let required = required_boots().lock().unwrap_or_else(|e| e.into_inner()).contains(&cid);
    if !required {
        return false;
    }
    !booted_controls().lock().unwrap_or_else(|e| e.into_inner()).contains(&cid)
}

/// Whether `Publisher::boot` has completed for `control_id` in this process.
pub fn is_booted(control_id: ControlId) -> bool {
    booted_controls().lock().unwrap_or_else(|e| e.into_inner()).contains(&control_id)
}

fn mark_booted(control_id: ControlId) {
    booted_controls().lock().unwrap_or_else(|e| e.into_inner()).insert(control_id);
    boot_notify().notify_waiters();
}

fn clear_booted(control_id: ControlId) {
    booted_controls().lock().unwrap_or_else(|e| e.into_inner()).remove(&control_id);
}

/// Wait until the publisher finishes booting if this hub is its own control
/// plane (`role::intake`). Returns immediately when `execution.control` is set
/// so a linked laptop's in-flight work keeps going.
pub async fn wait_for_boot_if_control(shared: &Shared) {
    let notify = boot_notify();
    loop {
        let notified = notify.notified();
        let ready = {
            let core = shared.lock();
            !role::intake(&core) || !boot_pending(core.store.conn())
        };
        if ready {
            return;
        }
        tokio::select! {
            _ = notified => {}
            _ = tokio::time::sleep(Duration::from_millis(200)) => {}
        }
    }
}

fn note_local_failure(control_id: ControlId, detail: &str, at: &str) {
    let first = {
        let mut guard = local_fail_since().lock().unwrap_or_else(|e| e.into_inner());
        guard.entry(control_id).or_insert_with(|| at.to_string()).clone()
    };
    if let Some(elapsed) = lookup::diff_ms(&first, at)
        && elapsed >= LOCAL_FAIL_ATTENTION_MS as i64
    {
        raise_alert(control_id, AlertKind::LocalFailure, format!("Publisher local failure for over 10 min: {detail}"), &first);
    }
}

/// Active publisher-level attention items for `control_id`.
pub fn attention_for(control_id: ControlId) -> Vec<PublisherAlert> {
    alerts_store().lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|((cid, _), _)| *cid == control_id).map(|(_, a)| a.clone()).collect()
}

/// Active publisher-level attention items (sign-in expired, rate limited,
/// persistent local failure), read for Attention / `wh doctor`.
pub fn attention() -> Vec<PublisherAlert> {
    alerts_store().lock().unwrap_or_else(|e| e.into_inner()).values().cloned().collect()
}

// ---- Active send tasks across generations ------------------------------------------------

struct ActiveTask {
    control_id: ControlId,
    generation: u64,
    abort: tokio::task::AbortHandle,
    done: tokio::sync::watch::Receiver<bool>,
}

struct TaskDoneGuard(tokio::sync::watch::Sender<bool>);

impl Drop for TaskDoneGuard {
    fn drop(&mut self) {
        let _ = self.0.send(true);
    }
}

fn active_tasks() -> &'static Mutex<Vec<ActiveTask>> {
    static T: OnceLock<Mutex<Vec<ActiveTask>>> = OnceLock::new();
    T.get_or_init(|| Mutex::new(Vec::new()))
}

fn track_send_task(control_id: ControlId, generation: u64, abort: tokio::task::AbortHandle, done: tokio::sync::watch::Receiver<bool>) {
    let mut tasks = active_tasks().lock().unwrap_or_else(|e| e.into_inner());
    tasks.retain(|t| !*t.done.borrow() && !t.abort.is_finished());
    tasks.push(ActiveTask { control_id, generation, abort, done });
}

/// Register a send task owned by `(control_id, generation)` so a newer
/// generation of that control plane aborts and joins it before running its
/// boot sweep.
pub fn register_send_task(control_id: ControlId, generation: u64, handle: tokio::task::JoinHandle<()>) {
    let (tx, rx) = tokio::sync::watch::channel(false);
    let inner_abort = handle.abort_handle();
    tokio::spawn(async move {
        let _guard = TaskDoneGuard(tx);
        let _ = handle.await;
    });
    track_send_task(control_id, generation, inner_abort, rx);
}

/// Abort and join every active send task belonging to `control_id` with
/// generation `< current_gen` (called before the boot sweep, off the
/// hub lock).
pub async fn abort_and_join_older(control_id: ControlId, current_gen: u64) -> usize {
    let older: Vec<tokio::sync::watch::Receiver<bool>> = {
        let mut tasks = active_tasks().lock().unwrap_or_else(|e| e.into_inner());
        let mut drained = Vec::new();
        let mut keep = Vec::new();
        for t in tasks.drain(..) {
            if t.control_id == control_id && t.generation < current_gen {
                t.abort.abort();
                drained.push(t.done);
            } else if !*t.done.borrow() && !t.abort.is_finished() {
                keep.push(t);
            }
        }
        *tasks = keep;
        drained
    };
    let count = older.len();
    for mut done in older {
        let _ = done.wait_for(|&d| d).await;
    }
    count
}

// ---- Failed lookup counter (1, 2, 5, 10, 30 min backoff) ---------------------------------

fn failed_lookups() -> &'static Mutex<HashMap<EffectId, u32>> {
    static F: OnceLock<Mutex<HashMap<EffectId, u32>>> = OnceLock::new();
    F.get_or_init(|| Mutex::new(HashMap::new()))
}

fn bump_failed_lookup(id: EffectId) -> u32 {
    let mut m = failed_lookups().lock().unwrap_or_else(|e| e.into_inner());
    let n = m.entry(id).or_insert(0);
    *n = n.saturating_add(1);
    *n
}

fn reset_failed_lookup(id: EffectId) {
    failed_lookups().lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
}

// ---- In-process monotonic timestamps for absence waits -----------------------------------

type MonoSendMap = Mutex<HashMap<(ControlId, EffectId, String), u64>>;
type MonoRestoreMap = Mutex<HashMap<(ControlId, String), u64>>;
type MonoAbsentMap = Mutex<HashMap<(ControlId, EffectId, String), u64>>;

fn mono_send_times() -> &'static MonoSendMap {
    static M: OnceLock<MonoSendMap> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}

fn mono_restore_times() -> &'static MonoRestoreMap {
    static R: OnceLock<MonoRestoreMap> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

fn mono_absent_times() -> &'static MonoAbsentMap {
    static A: OnceLock<MonoAbsentMap> = OnceLock::new();
    A.get_or_init(|| Mutex::new(HashMap::new()))
}

fn record_mono_send(control_id: ControlId, effect_id: EffectId, sent_at: &str, mono_ms: u64) {
    mono_send_times().lock().unwrap_or_else(|e| e.into_inner()).insert((control_id, effect_id, sent_at.to_string()), mono_ms);
}

fn record_mono_restore(control_id: ControlId, restored_at: &str, mono_ms: u64) {
    mono_restore_times().lock().unwrap_or_else(|e| e.into_inner()).insert((control_id, restored_at.to_string()), mono_ms);
}

fn record_mono_absent(control_id: ControlId, effect_id: EffectId, absent_at: &str, mono_ms: u64) {
    mono_absent_times().lock().unwrap_or_else(|e| e.into_inner()).insert((control_id, effect_id, absent_at.to_string()), mono_ms);
}

fn lookup_mono_restore(control_id: ControlId, restored_at: &str) -> Option<u64> {
    mono_restore_times().lock().unwrap_or_else(|e| e.into_inner()).get(&(control_id, restored_at.to_string())).copied()
}

fn lookup_mono_absent(control_id: ControlId, effect_id: EffectId, absent_at: &str) -> Option<u64> {
    mono_absent_times().lock().unwrap_or_else(|e| e.into_inner()).get(&(control_id, effect_id, absent_at.to_string())).copied()
}

fn lookup_mono_start(control_id: ControlId, effect_id: EffectId, eff_sent_at: &str) -> Option<u64> {
    let send_m = mono_send_times().lock().unwrap_or_else(|e| e.into_inner()).get(&(control_id, effect_id, eff_sent_at.to_string())).copied();
    let rest_m = lookup_mono_restore(control_id, eff_sent_at);
    match (send_m, rest_m) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

// ---- Status classification ---------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub enum SendVerdict {
    Confirmed(ProviderReceipt),
    /// 422 "A pull request already exists" on `pr_create`: look up at once -> E6 (`reused: true`).
    AlreadyExists,
    /// Definite provider refusal -> E7 (`Failed`, `provider_refused`).
    Refused(String),
    /// Deferral proving no write -> E7d (`Authorized`, `sends - 1`, `next_at`).
    Defer {
        retry_after_ms: u64,
        alert: Option<(AlertKind, String)>,
        detail: String,
    },
    /// Timeout, dropped connection, other 5xx, unreadable answer -> E8 (`Unknown`, `lookup_needed`).
    Lost(String),
}

fn parse_retry_after_ms(headers: &BTreeMap<String, String>) -> Option<u64> {
    let v = headers.get("retry-after")?;
    let secs: u64 = v.trim().parse().ok()?;
    Some(secs.max(1).saturating_mul(1000))
}

fn compact_detail(s: &str) -> String {
    let trimmed = s.trim();
    let clean: String = trimmed.chars().map(|c| if c.is_control() { ' ' } else { c }).take(400).collect();
    if trimmed.chars().count() > 400 { format!("{clean}...") } else { clean }
}

/// Resolve the human-facing name of this control plane host for publisher alerts
/// (fleet node name first, then OS hostname, falling back to `"the control plane"`).
pub fn control_plane_host_name(shared: &Shared) -> String {
    if let Some(node) = shared.lock().fleet.node().map(str::trim).filter(|s| !s.is_empty()) {
        return node.to_string();
    }
    if let Ok(h) = std::env::var("HOSTNAME")
        && !h.trim().is_empty()
    {
        return h.trim().to_string();
    }
    "the control plane".to_string()
}

/// Format the expired-sign-in publisher alert naming the control plane host dynamically.
pub fn auth_expired_alert(host: &str) -> String {
    let h = host.trim();
    let target = if h.is_empty() { "the control plane" } else { h };
    format!("GitHub's sign-in on {target} expired: run `gh auth login` there")
}

/// Classify an HTTP response from a GitHub write against the status table.
pub fn classify_http(kind: EffectKind, payload: &Payload, resp: &HttpResponse) -> SendVerdict {
    classify_http_for(kind, payload, resp, "the control plane")
}

/// Like [`classify_http`], naming the control plane `host` in auth-expired alerts.
pub fn classify_http_for(kind: EffectKind, payload: &Payload, resp: &HttpResponse, host: &str) -> SendVerdict {
    let s = resp.status;
    if (200..300).contains(&s) {
        return match parse_write_receipt(kind, payload, &resp.body) {
            Ok(rcpt) => SendVerdict::Confirmed(rcpt),
            Err(why) => SendVerdict::Lost(format!("unreadable 2xx response: {why}")),
        };
    }
    let detail = extract_github_message(&resp.body);
    let low = resp.body.to_ascii_lowercase();
    if s == 422 && kind == EffectKind::PrCreate && low.contains("already exists") {
        return SendVerdict::AlreadyExists;
    }
    if s == 401 {
        return SendVerdict::Defer { retry_after_ms: DEFAULT_DEFER_MS, alert: Some((AlertKind::AuthExpired, auth_expired_alert(host))), detail: format!("HTTP 401: {detail}") };
    }
    if s == 429 {
        let wait = parse_retry_after_ms(&resp.headers).unwrap_or(DEFAULT_DEFER_MS);
        return SendVerdict::Defer { retry_after_ms: wait, alert: Some((AlertKind::RateLimit, format!("GitHub rate limit hit: {detail}"))), detail: format!("HTTP 429: {detail}") };
    }
    if s == 403 {
        let rl_zero = resp.headers.get("x-ratelimit-remaining").is_some_and(|v| v.trim() == "0");
        let secondary = low.contains("rate limit") || low.contains("secondary rate") || low.contains("abuse detection");
        if rl_zero || secondary {
            let wait = parse_retry_after_ms(&resp.headers).unwrap_or(DEFAULT_DEFER_MS);
            return SendVerdict::Defer {
                retry_after_ms: wait,
                alert: Some((AlertKind::RateLimit, format!("GitHub rate limit hit: {detail}"))),
                detail: format!("HTTP 403 rate limit: {detail}"),
            };
        }
        return SendVerdict::Refused(format!("HTTP 403: {detail}"));
    }
    if s == 503
        && let Some(wait) = parse_retry_after_ms(&resp.headers)
    {
        return SendVerdict::Defer { retry_after_ms: wait, alert: None, detail: format!("HTTP 503 Retry-After: {detail}") };
    }
    if matches!(s, 400 | 404 | 410 | 422) {
        return SendVerdict::Refused(format!("HTTP {s}: {detail}"));
    }
    SendVerdict::Lost(format!("HTTP {s}: {detail}"))
}

fn extract_github_message(body: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        let msg = v.get("message").and_then(Value::as_str).unwrap_or("");
        if let Some(errs) = v.get("errors").and_then(Value::as_array) {
            let extra: Vec<&str> = errs.iter().filter_map(|e| e.get("message").and_then(Value::as_str)).collect();
            if !extra.is_empty() {
                return compact_detail(&format!("{msg}: {}", extra.join("; ")));
            }
        }
        if !msg.is_empty() {
            return compact_detail(msg);
        }
    }
    compact_detail(body)
}

fn parse_write_receipt(kind: EffectKind, payload: &Payload, body: &str) -> std::result::Result<ProviderReceipt, String> {
    let v: Value = serde_json::from_str(body).map_err(|e| format!("invalid JSON: {e}"))?;
    match (kind, payload) {
        (EffectKind::PrCreate, Payload::PrCreate { repo, .. }) => {
            let number = v.get("number").and_then(Value::as_u64).ok_or_else(|| "missing PR number".to_string())?;
            let url = v.get("html_url").or_else(|| v.get("url")).and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| format!("https://github.com/{repo}/pull/{number}"));
            Ok(ProviderReceipt::Pr { number, url, reused: false })
        }
        (EffectKind::ReviewPost, Payload::ReviewPost { repo, pr, .. }) => {
            let id = v.get("id").and_then(Value::as_u64).ok_or_else(|| "missing review id".to_string())?;
            let url = v.get("html_url").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| format!("https://github.com/{repo}/pull/{pr}#pullrequestreview-{id}"));
            let state = v.get("state").and_then(Value::as_str).unwrap_or("COMMENTED").to_string();
            Ok(ProviderReceipt::Review { id, url, state })
        }
        (EffectKind::CommentReply, Payload::CommentReply { repo, pr, .. }) => {
            let id = v.get("id").and_then(Value::as_u64).ok_or_else(|| "missing reply comment id".to_string())?;
            let url = v.get("html_url").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| format!("https://github.com/{repo}/pull/{pr}#discussion_r{id}"));
            Ok(ProviderReceipt::Comment { id, url })
        }
        (EffectKind::IssueComment, Payload::IssueComment { repo, number, .. }) => {
            let id = v.get("id").and_then(Value::as_u64).ok_or_else(|| "missing issue comment id".to_string())?;
            let url = v.get("html_url").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| format!("https://github.com/{repo}/pull/{number}#issuecomment-{id}"));
            Ok(ProviderReceipt::Comment { id, url })
        }
        (EffectKind::ReviewersRequest, Payload::ReviewersRequest { reviewers, .. }) => {
            let list = v
                .get("requested_reviewers")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(|u| u.get("login").and_then(Value::as_str).map(str::to_string)).collect::<Vec<_>>())
                .filter(|l| !l.is_empty())
                .unwrap_or_else(|| reviewers.clone());
            Ok(ProviderReceipt::Requested { reviewers: list })
        }
        _ => Err(format!("unexpected HTTP receipt for {kind:?}")),
    }
}

// ---- The Publisher -----------------------------------------------------------------------

/// Snapshot of a row's CAS columns captured before an off-lock lookup.
#[derive(Clone, Debug)]
struct RowStamp {
    effect_id: EffectId,
    state: EffectState,
    sends: u32,
    sent_at: Option<String>,
    revision: u64,
}

impl RowStamp {
    fn of(row: &EffectRow) -> Self {
        Self { effect_id: row.effect_id, state: row.state, sends: row.sends, sent_at: row.sent_at.clone(), revision: row.revision }
    }

    fn matches(&self, row: &EffectRow) -> bool {
        row.state == self.state && row.sends == self.sends && row.sent_at == self.sent_at && row.revision == self.revision
    }
}

/// The control plane's single credentialed publisher.
#[derive(Clone)]
pub struct Publisher {
    shared: Shared,
    cred: Arc<dyn Credential>,
    control_id: ControlId,
    generation: u64,
    /// State root whose `publisher/<owner>/<name>.git` holds the publisher's own bare clones.
    state_dir: PathBuf,
    /// Dynamic control-plane host name for operator alerts (fleet node / hostname / `"the control plane"`).
    host_name: String,
    /// Optional kill-switch override for tests (`None` reads `execution.publisher` from settings).
    kill_switch_override: Option<Arc<AtomicBool>>,
    /// Optional custom hook registry for isolated tests (`None` uses `hooks::global()`).
    hook_registry: Option<Arc<hooks::Registry>>,
}

impl Publisher {
    /// Start a new publisher generation:
    /// 1. Raise `exec.publisher_gen` in `meta`.
    /// 2. Abort and join every active send task of any older generation.
    /// 3. Run the boot sweep (E13 restore check, then E8 `publisher_restarted`).
    /// 4. Clean up leftover `refs/wh/publish/*` refs in the publisher's own bare clones.
    /// 5. Re-drive every unhandled settled effect's durable hook (`hooks::drive_unhandled`).
    pub async fn boot(shared: Shared, cred: Arc<dyn Credential>) -> Result<Self> {
        Self::boot_with(shared, cred, None, None, None).await
    }

    /// Boot with an optional state-dir override (defaults to `paths::state_dir()`),
    /// optional kill-switch toggle, and optional hook registry.
    pub async fn boot_with(
        shared: Shared,
        cred: Arc<dyn Credential>,
        state_dir: Option<PathBuf>,
        kill_switch_override: Option<Arc<AtomicBool>>,
        hook_registry: Option<Arc<hooks::Registry>>,
    ) -> Result<Self> {
        // 0. Resolve fixed absolute `git` and `gh` paths once at boot (never via PATH).
        push::init_fixed_bins();

        // 1. Allocate the next publisher generation for this control plane.
        let (control_id, generation): (ControlId, u64) = {
            let mut core = shared.lock();
            let cid = cs::control_id(core.store.conn())?;
            let next = core.store.meta_get(META_PUBLISHER_GEN)?.and_then(|s| s.parse::<u64>().ok()).unwrap_or(0) + 1;
            core.store.meta_set(META_PUBLISHER_GEN, &next.to_string())?;
            (cid, next)
        };

        // 2. Abort and join every send task from older generations of this control plane before the boot sweep.
        let joined = abort_and_join_older(control_id, generation).await;
        if joined > 0 {
            say!("publisher: generation {generation} aborted and joined {joined} older send task(s)");
        }

        // 3. Boot sweep: E13 (restore) and E8 (publisher_restarted).
        let (moved, restored_wall, restored_mono) = {
            let mut core = shared.lock();
            let at = core.clock.wall();
            let mono = core.clock.mono_ms();
            let ((moved, did_restore), _) = core.commit(&[Who::Hub], |tx, s| boot_sweep_tx(tx, s, &at))?;
            (moved, did_restore.then_some(at), mono)
        };
        if let Some(ref rw) = restored_wall {
            record_mono_restore(control_id, rw, restored_mono);
        }
        for id in moved {
            effects::notify(id);
        }

        let state_dir = state_dir.unwrap_or_else(crate::paths::state_dir);
        let host_name = control_plane_host_name(&shared);
        let pub_inst = Publisher { shared, cred, control_id, generation, state_dir, host_name, kill_switch_override, hook_registry };

        // 3b. Refresh publisher-owned `<state_dir>/publisher/gh` config & hosts.yml at boot.
        if let Err(why) = pub_inst.cred.refresh_gh_config() {
            say!("publisher: failed to prepare gh config dir at boot: {why}");
        }

        // 4. Clean up any leftover `refs/wh/publish/*` refs in the publisher's own bare clones.
        let (_, dir_alerts) = push::cleanup_all_publisher_refs(&pub_inst.state_dir).await;
        if let Some(first_alert) = dir_alerts.first() {
            let at = pub_inst.shared.lock().clock.wall();
            raise_alert(pub_inst.control_id, AlertKind::LocalFailure, first_alert.clone(), &at);
        }

        // 5. Re-drive durable hooks for any settled effect missing `handled_at`.
        if let Err(e) = pub_inst.drive_unhandled_hooks().await {
            say!("publisher: boot hook redrive failed: {e:#}");
        }

        clear_alert(pub_inst.control_id, AlertKind::BootFailed);
        mark_booted(pub_inst.control_id);
        Ok(pub_inst)
    }

    /// This publisher's control plane ID.
    pub fn control_id(&self) -> ControlId {
        self.control_id
    }

    /// This publisher's generation (`exec.publisher_gen`).
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Active publisher-level attention items for this control plane.
    pub fn alerts(&self) -> Vec<PublisherAlert> {
        attention_for(self.control_id)
    }

    fn publisher_on(&self) -> bool {
        if let Some(ov) = &self.kill_switch_override {
            return ov.load(Ordering::SeqCst);
        }
        registry::execution_settings().publisher_on
    }

    async fn drive_unhandled_hooks(&self) -> Result<usize> {
        match &self.hook_registry {
            Some(reg) => reg.drive_unhandled(&self.shared).await,
            None => hooks::drive_unhandled(&self.shared).await,
        }
    }

    async fn drive_one_hook(&self, e: &crate::execution::effect::EffectView) -> Result<bool> {
        match &self.hook_registry {
            Some(reg) => reg.drive_one(&self.shared, e).await,
            None => hooks::drive_one(&self.shared, e).await,
        }
    }

    /// Path to the publisher's own bare clone for `repo`.
    /// Never reads worker or review/build checkouts.
    fn repo_clone_dir(&self, repo: &str) -> Option<PathBuf> {
        push::bare_clone_path(&self.state_dir, repo).ok()
    }

    /// Run one full publisher pass:
    /// 1. Re-drive unhandled durable hooks.
    /// 2. Process every eligible `Unknown` effect's lookup (even when `execution.publisher = hold`).
    /// 3. Cascade any waiting children whose parent ended Failed/Denied/Invalidated.
    /// 4. If `execution.publisher = on`, pick the oldest eligible `Authorized` effect per repo
    ///    (skipping repos with a `Sending` row, held dockets, unconfirmed parents, `next_at > now`)
    ///    and drive them in parallel across distinct repos.
    ///
    /// Returns the number of effects stepped in this pass.
    pub async fn tick(&self) -> Result<usize> {
        let mut stepped = 0usize;

        if !self.is_current_gen_now()? {
            return Ok(0);
        }

        // 1. Durable hooks.
        let _ = self.drive_unhandled_hooks().await;

        // 2. Unknown lookups (always run, even when kill switch is `hold`).
        let unknown_rows = self.eligible_unknown()?;
        for row in unknown_rows {
            if !self.is_current_gen_now()? {
                return Ok(stepped);
            }
            if self.process_unknown(row).await? {
                stepped += 1;
            }
        }

        // 3. Cascade any waiting children whose parent is already Failed/Denied/Invalidated.
        if !self.is_current_gen_now()? {
            return Ok(stepped);
        }
        self.cascade_orphaned_children()?;

        // 4. Authorized sends (only when kill switch is `on`).
        if !self.publisher_on() || !self.is_current_gen_now()? {
            return Ok(stepped);
        }

        let to_send = self.eligible_authorized_per_repo()?;
        if to_send.is_empty() {
            return Ok(stepped);
        }

        // Different repos run in parallel; each task is registered under `self.generation`
        // so a supervisor restart aborts and joins every older-generation send task.
        let mut handles = Vec::with_capacity(to_send.len());
        for row in to_send {
            let eid = row.effect_id;
            let ekind = row.kind;
            let p = self.clone();
            let res_slot = Arc::new(AtomicBool::new(false));
            let slot_c = res_slot.clone();
            let (done_tx, done_rx) = tokio::sync::watch::channel(false);
            let h = tokio::spawn(async move {
                let _guard = TaskDoneGuard(done_tx);
                match p.process_authorized(row).await {
                    Ok(did) => slot_c.store(did, Ordering::SeqCst),
                    Err(e) => say!("publisher: send failed: {e:#}"),
                }
            });
            track_send_task(self.control_id, self.generation, h.abort_handle(), done_rx);
            handles.push((eid, ekind, h, res_slot));
        }

        for (eid, ekind, h, slot) in handles {
            if let Err(e) = h.await {
                if e.is_panic() {
                    let payload = e.into_panic();
                    let msg = payload.downcast_ref::<String>().map(String::as_str).or_else(|| payload.downcast_ref::<&str>().copied()).unwrap_or("panicked");
                    // Only re-raise in-process test kill panics (`fault::arm_test_kill`).
                    if msg.starts_with("fault: ") && msg.ends_with(" (test kill)") {
                        std::panic::resume_unwind(payload);
                    }
                    // Production panic: move the Sending row to Unknown (E8) so the repo isn't blocked.
                    say!("publisher: send task for effect {} panicked: {msg}", eid.short());
                    let done_at = self.shared.lock().clock.wall();
                    let next_at = if ekind == EffectKind::ReviewersRequest { lookup::add_ms(&done_at, DEFAULT_DEFER_MS) } else { lookup::add_ms(&done_at, ABSENCE_AFTER_MS) };
                    if let Ok(true) = self.commit_e8_lost(eid, &format!("send task panicked: {msg}"), &next_at, &done_at) {
                        effects::notify(eid);
                    }
                }
            } else if slot.load(Ordering::SeqCst) {
                stepped += 1;
            }
        }

        Ok(stepped)
    }

    fn eligible_unknown(&self) -> Result<Vec<EffectRow>> {
        let core = self.shared.lock();
        let c = core.store.conn();
        let now = core.clock.wall();
        let rows = effects::list_where(c, "WHERE state = 'unknown' ORDER BY created_at ASC, effect_id ASC", &[])?;
        let mut eligible = Vec::with_capacity(rows.len());
        for r in rows {
            // If already proved absent at MAX_SENDS, wait for the owner (no polling loop).
            if r.sends >= MAX_SENDS && r.absence_proved_at.is_some() {
                continue;
            }
            if r.next_at.as_deref().is_some_and(|t| t > now.as_str()) {
                continue;
            }
            // A ReviewersRequest child referencing its parent's PR number cannot
            // be looked up until its parent is Confirmed; skip without bumping
            // next_at or recording a failed lookup (mirrors eligible_authorized_per_repo).
            if r.kind == EffectKind::ReviewersRequest
                && let Some(pid) = r.parent
                && matches!(effects::payload_of(c, &r.payload), Ok(Payload::ReviewersRequest { pr: PrRef::Parent(_), .. }))
            {
                let pstate: Option<String> = c.query_row("SELECT state FROM exec_effects WHERE effect_id = ?1", [pid.hex()], |row| row.get(0)).optional()?;
                if pstate.as_deref() != Some("confirmed") {
                    continue;
                }
            }
            eligible.push(r);
        }
        Ok(eligible)
    }

    fn cascade_orphaned_children(&self) -> Result<()> {
        let mut core = self.shared.lock();
        let at = core.clock.wall();
        let parents: Vec<EffectId> = {
            let c = core.store.conn();
            let mut st = c.prepare(
                "SELECT DISTINCT p.effect_id, ch.state, ch.kind, ch.payload FROM exec_effects p
                 JOIN exec_effects ch ON ch.parent = p.effect_id
                 WHERE p.state IN ('failed', 'denied', 'invalidated')
                   AND (ch.state IN ('proposed', 'authorized') OR (ch.state = 'unknown' AND ch.kind = 'reviewers_request'))",
            )?;
            let rows: Vec<(String, String, String, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<rusqlite::Result<_>>()?;
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for (pid_s, ch_state, _ch_kind, ch_payload) in rows {
                let needs_cascade = if ch_state == "unknown" {
                    crate::execution::ids::Digest::parse(&ch_payload)
                        .ok()
                        .is_some_and(|d| matches!(effects::payload_of(c, &d), Ok(Payload::ReviewersRequest { pr: PrRef::Parent(_), .. })))
                } else {
                    true
                };
                if needs_cascade
                    && let Ok(pid) = EffectId::parse(&pid_s)
                    && seen.insert(pid)
                {
                    out.push(pid);
                }
            }
            out
        };
        if parents.is_empty() {
            return Ok(());
        }
        let (cascaded, _) = core.commit(&[Who::Hub], |tx, s| {
            let mut all = Vec::new();
            for pid in &parents {
                all.extend(cascade_parent_failed(tx, s, *pid, &at)?);
            }
            Ok(all)
        })?;
        for cid in cascaded {
            effects::notify(cid);
        }
        Ok(())
    }

    /// Pick the oldest eligible `Authorized` effect per repo:
    /// skips repos with a `Sending` effect, held dockets, unconfirmed parents, and `next_at > now`.
    fn eligible_authorized_per_repo(&self) -> Result<Vec<EffectRow>> {
        let core = self.shared.lock();
        let c = core.store.conn();
        let now = core.clock.wall();
        let mut sending_repos: HashSet<String> = {
            let mut st = c.prepare("SELECT DISTINCT repo FROM exec_effects WHERE state = 'sending'")?;
            st.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<HashSet<_>>>()?
        };
        let rows = effects::list_where(c, "WHERE state = 'authorized' ORDER BY created_at ASC, effect_id ASC", &[])?;
        let mut chosen = Vec::new();
        for row in rows {
            if sending_repos.contains(&row.repo) {
                continue;
            }
            if row.next_at.as_deref().is_some_and(|t| t > now.as_str()) {
                continue;
            }
            // Docket hold check (E5).
            if core.store.state(&row.docket)?.is_some_and(|st| st.hold.is_some()) {
                continue;
            }
            // Parent must be Confirmed (E5).
            if let Some(pid) = row.parent {
                let pstate: Option<String> = c.query_row("SELECT state FROM exec_effects WHERE effect_id = ?1", [pid.hex()], |r| r.get(0)).optional()?;
                if pstate.as_deref() != Some("confirmed") {
                    continue;
                }
            }
            sending_repos.insert(row.repo.clone());
            chosen.push(row);
        }
        Ok(chosen)
    }

    /// Resolve `ParentRef` for a `ReviewersRequest` from its Confirmed parent's receipt.
    fn resolve_pr_number(&self, row: &EffectRow, payload: &Payload) -> Result<Option<u64>> {
        let Payload::ReviewersRequest { pr, .. } = payload else { return Ok(None) };
        match pr {
            PrRef::Number(n) => Ok(Some(*n)),
            PrRef::Parent(pref) => {
                let Some(pid) = row.parent else {
                    return Ok(None);
                };
                let core = self.shared.lock();
                let Some(parent) = effects::get(core.store.conn(), pid)? else {
                    return Ok(None);
                };
                if parent.state != EffectState::Confirmed {
                    return Ok(None);
                }
                Ok(parent.receipt.as_ref().and_then(|r| pref.resolve(r)))
            }
        }
    }

    /// Compute the effective `sent_at` for absence proof:
    /// `max(row.sent_at, exec.publisher_restored_at)` whenever `restored_at` is
    /// within `ABSENCE_AFTER_MS + ABSENCE_GAP_MS` of the preflight. Inside one
    /// boot (when a monotonic timestamp is recorded for `restored_at`), window
    /// membership uses the monotonic clock so a forward wall-clock step cannot
    /// drop a re-proposed row out of the window.
    fn effective_sent_at(&self, row: &EffectRow, started_at: &str, mono_now: u64) -> Result<Option<String>> {
        let restored_at = {
            let core = self.shared.lock();
            core.store.meta_get(META_PUBLISHER_RESTORED_AT)?
        };
        let window_u64 = ABSENCE_AFTER_MS + ABSENCE_GAP_MS;
        let window_ms = window_u64 as i64;
        let active_restored = restored_at.filter(|r| {
            let within_now = match lookup_mono_restore(self.control_id, r) {
                Some(mono_r) => mono_now.saturating_sub(mono_r) <= window_u64,
                None => lookup::diff_ms(r, started_at).is_none_or(|d| d <= window_ms),
            };
            let within_absent = row.absent_at.as_deref().is_some_and(|a| match (lookup_mono_restore(self.control_id, r), lookup_mono_absent(self.control_id, row.effect_id, a)) {
                (Some(mono_r), Some(mono_a)) => mono_a.saturating_sub(mono_r) <= window_u64,
                _ => lookup::diff_ms(r, a).is_none_or(|d| d <= window_ms),
            });
            within_now || within_absent
        });
        Ok(match (row.sent_at.as_deref(), active_restored.as_deref()) {
            (None, None) => None,
            (Some(s), None) => Some(s.to_string()),
            (None, Some(r)) => Some(r.to_string()),
            (Some(s), Some(r)) => {
                if lookup::diff_ms(s, r).is_some_and(|d| d > 0) {
                    Some(r.to_string())
                } else {
                    Some(s.to_string())
                }
            }
        })
    }

    /// Remaining monotonic wait (ms) before `ABSENCE_AFTER_MS` has elapsed inside this
    /// process boot. Prevents a forward wall-clock step from shortening the wait
    /// inside one boot, while keeping the wall clock across boots (when no in-process
    /// monotonic record exists).
    fn mono_wait_remaining_ms(&self, row: &EffectRow, eff_sent_at: Option<&str>, mono_now: u64) -> Option<u64> {
        if row.kind == EffectKind::ReviewersRequest {
            return None;
        }
        let sent = eff_sent_at?;
        let mono_start = lookup_mono_start(self.control_id, row.effect_id, sent)?;
        let elapsed = mono_now.saturating_sub(mono_start);
        ABSENCE_AFTER_MS.checked_sub(elapsed).filter(|&r| r > 0)
    }

    /// Remaining monotonic wait (ms) for the 60 s gap (`ABSENCE_GAP_MS`) between two
    /// `Absent` reads inside this process boot.
    fn mono_gap_remaining_ms(&self, row: &EffectRow, mono_now: u64) -> Option<u64> {
        if !lookup::needs_two_reads(row.kind) {
            return None;
        }
        let abs = row.absent_at.as_deref()?;
        let mono_abs = lookup_mono_absent(self.control_id, row.effect_id, abs)?;
        let elapsed = mono_now.saturating_sub(mono_abs);
        ABSENCE_GAP_MS.checked_sub(elapsed).filter(|&r| r > 0)
    }

    /// Process one `Unknown` effect's lookup (E9 / E10 / E10p / E11 / `absent_at` / `absence_proved_at`).
    async fn process_unknown(&self, row: EffectRow) -> Result<bool> {
        if !self.is_current_gen_now()? {
            return Ok(false);
        }
        let stamp = RowStamp::of(&row);
        let (started_at, mono_started) = {
            let core = self.shared.lock();
            (core.clock.wall(), core.clock.mono_ms())
        };
        let eff_sent_at = self.effective_sent_at(&row, &started_at, mono_started)?;
        // Whenever `effective_sent_at` is set (after E5, after E13 restore, or inside the
        // post-restore window) and kind != ReviewersRequest, defer
        // the lookup until `effective_sent_at + 2 min` on BOTH wall clock and in-boot monotonic clock.
        if row.kind != EffectKind::ReviewersRequest
            && let Some(ref sent) = eff_sent_at
        {
            match lookup::diff_ms(sent, &started_at) {
                None => {
                    let n = bump_failed_lookup(row.effect_id);
                    let next = lookup::add_ms(&started_at, lookup::failed_lookup_backoff_ms(n));
                    effects::record_lookup(row.effect_id, started_at.clone(), "failed", Some(format!("unparseable sent_at {sent:?}")));
                    let _ = self.update_next_at_fenced(&stamp, &next, None, &started_at)?;
                    return Ok(false);
                }
                Some(elapsed) if elapsed < ABSENCE_AFTER_MS as i64 => {
                    let next = lookup::add_ms(sent, ABSENCE_AFTER_MS);
                    let _ = self.update_next_at_fenced(&stamp, &next, None, &started_at)?;
                    return Ok(false);
                }
                Some(_) => {}
            }
            if let Some(rem) = self.mono_wait_remaining_ms(&row, Some(sent), mono_started) {
                let next = lookup::add_ms(&started_at, rem);
                let _ = self.update_next_at_fenced(&stamp, &next, None, &started_at)?;
                return Ok(false);
            }
        }

        let payload = {
            let core = self.shared.lock();
            effects::payload_of(core.store.conn(), &row.payload)?
        };
        let resolved_pr = self.resolve_pr_number(&row, &payload)?;
        let clone_dir = self.repo_clone_dir(&row.repo);

        // Run lookup off the hub lock. In Unknown (E9, including E13 restored rows),
        // a found PR may have been created by this effect, so `reused` is false.
        let outcome = lookup::check(&*self.cred, &payload, &row.op_key, false, resolved_pr, clone_dir.as_deref()).await;
        if !self.is_current_gen_now()? {
            return Ok(false);
        }
        let now = self.shared.lock().clock.wall();

        match outcome.lookup {
            Lookup::Found { receipt } => {
                reset_failed_lookup(row.effect_id);
                clear_alerts(self.control_id);
                effects::record_lookup(row.effect_id, started_at, "found", None);
                let view = self.commit_e9(row.effect_id, receipt, &now)?;
                if let Some(v) = view {
                    effects::notify(row.effect_id);
                    let _ = self.drive_one_hook(&v).await;
                    return Ok(true);
                }
                Ok(false)
            }
            Lookup::Failed { why } => {
                if why.contains("gh is set to route requests through a socket") && self.is_current_gen_now()? {
                    raise_alert(self.control_id, AlertKind::GhSocket, "gh is set to route requests through a socket".into(), &now);
                }
                let n = bump_failed_lookup(row.effect_id);
                let backoff = lookup::failed_lookup_backoff_ms(n);
                let next = lookup::add_ms(&now, backoff);
                effects::record_lookup(row.effect_id, started_at, "failed", Some(why));
                let _ = self.update_next_at_fenced(&stamp, &next, None, &now)?;
                Ok(false)
            }
            Lookup::Absent => {
                reset_failed_lookup(row.effect_id);
                clear_alerts(self.control_id);
                effects::record_lookup(row.effect_id, started_at.clone(), "absent", None);
                if let Some(rem) = self.mono_gap_remaining_ms(&row, mono_started) {
                    let next = lookup::add_ms(&now, rem);
                    let _ = self.update_next_at_fenced(&stamp, &next, None, &now)?;
                    return Ok(false);
                }
                match lookup::evaluate_absence(row.kind, eff_sent_at.as_deref(), row.absent_at.as_deref(), &started_at) {
                    lookup::AbsenceVerdict::InvalidTimestamp(why) => {
                        let n = bump_failed_lookup(row.effect_id);
                        let next = lookup::add_ms(&now, lookup::failed_lookup_backoff_ms(n));
                        effects::record_lookup(row.effect_id, started_at, "failed", Some(why));
                        let _ = self.update_next_at_fenced(&stamp, &next, None, &now)?;
                        Ok(false)
                    }
                    lookup::AbsenceVerdict::WaitUntil(next) => {
                        let _ = self.update_next_at_fenced(&stamp, &next, None, &now)?;
                        Ok(false)
                    }
                    lookup::AbsenceVerdict::RecordFirstAbsent { absent_at, next_at } => {
                        // Every write of `absent_at` raises `revision` and is fenced.
                        if self.record_first_absent_fenced(&stamp, &absent_at, &next_at, &now)? {
                            record_mono_absent(self.control_id, row.effect_id, &absent_at, mono_started);
                            effects::notify(row.effect_id);
                            return Ok(true);
                        }
                        Ok(false)
                    }
                    lookup::AbsenceVerdict::Proved => {
                        match outcome.precondition {
                            Err(why) => {
                                // E11: Unknown -> Invalidated (fenced + CAS).
                                let view = self.commit_e11(&stamp, why, &now)?;
                                if let Some(v) = view {
                                    effects::notify(row.effect_id);
                                    let _ = self.drive_one_hook(&v).await;
                                    return Ok(true);
                                }
                                Ok(false)
                            }
                            Ok(()) => {
                                if row.sends >= MAX_SENDS {
                                    // At MAX_SENDS: record `absence_proved_at` (fenced + CAS).
                                    if self.record_absence_proved_fenced(&stamp, &now)? {
                                        effects::notify(row.effect_id);
                                        return Ok(true);
                                    }
                                    Ok(false)
                                } else {
                                    // E10 (basis set -> Authorized) or E10p (basis none -> Proposed), fenced + CAS.
                                    let changed = self.commit_e10_or_e10p(&stamp, &now)?;
                                    if changed {
                                        effects::notify(row.effect_id);
                                    }
                                    Ok(changed)
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Process one eligible `Authorized` effect: preflight -> E5c/E5i/E5 -> provider write -> E6/E7/E7d/E8.
    async fn process_authorized(&self, row: EffectRow) -> Result<bool> {
        if !self.is_current_gen_now()? {
            return Ok(false);
        }
        let stamp = RowStamp::of(&row);
        let (started_at, mono_started) = {
            let core = self.shared.lock();
            (core.clock.wall(), core.clock.mono_ms())
        };
        let eff_sent_at = self.effective_sent_at(&row, &started_at, mono_started)?;
        let payload = {
            let core = self.shared.lock();
            effects::payload_of(core.store.conn(), &row.payload)?
        };
        let resolved_pr = self.resolve_pr_number(&row, &payload)?;
        if matches!(payload, Payload::ReviewersRequest { pr: PrRef::Parent(_), .. }) && resolved_pr.is_none() {
            // Parent was Confirmed without a PR number receipt (e.g. resolved without receipt).
            let now = self.shared.lock().clock.wall();
            if let Some(v) = self.commit_e5i(&stamp, ReasonCode::InvalidInput, &now)? {
                effects::notify(row.effect_id);
                let _ = self.drive_one_hook(&v).await;
                return Ok(true);
            }
            return Ok(false);
        }

        let clone_dir = self.repo_clone_dir(&row.repo);

        // 1. Preflight lookup off the hub lock.
        let outcome = lookup::check(&*self.cred, &payload, &row.op_key, row.sends == 0, resolved_pr, clone_dir.as_deref()).await;
        if !self.is_current_gen_now()? {
            return Ok(false);
        }
        let now = self.shared.lock().clock.wall();

        match outcome.lookup {
            Lookup::Found { receipt } => {
                reset_failed_lookup(row.effect_id);
                clear_alerts(self.control_id);
                effects::record_lookup(row.effect_id, started_at, "found", None);
                if let Some(v) = self.commit_e5c(row.effect_id, receipt, &now)? {
                    effects::notify(row.effect_id);
                    let _ = self.drive_one_hook(&v).await;
                    return Ok(true);
                }
                return Ok(false);
            }
            Lookup::Failed { why } => {
                if why.contains("gh is set to route requests through a socket") && self.is_current_gen_now()? {
                    raise_alert(self.control_id, AlertKind::GhSocket, "gh is set to route requests through a socket".into(), &now);
                }
                let n = bump_failed_lookup(row.effect_id);
                let next = lookup::add_ms(&now, lookup::failed_lookup_backoff_ms(n));
                effects::record_lookup(row.effect_id, started_at, "failed", Some(why));
                let _ = self.update_next_at_fenced(&stamp, &next, None, &now)?;
                return Ok(false);
            }
            Lookup::Absent => {
                reset_failed_lookup(row.effect_id);
                effects::record_lookup(row.effect_id, started_at.clone(), "absent", None);
                if let Some(rem) = self.mono_wait_remaining_ms(&row, eff_sent_at.as_deref(), mono_started).or_else(|| self.mono_gap_remaining_ms(&row, mono_started)) {
                    let next = lookup::add_ms(&now, rem);
                    let _ = self.update_next_at_fenced(&stamp, &next, None, &now)?;
                    return Ok(false);
                }
                match lookup::evaluate_absence(row.kind, eff_sent_at.as_deref(), row.absent_at.as_deref(), &started_at) {
                    lookup::AbsenceVerdict::InvalidTimestamp(why) => {
                        let n = bump_failed_lookup(row.effect_id);
                        let next = lookup::add_ms(&now, lookup::failed_lookup_backoff_ms(n));
                        effects::record_lookup(row.effect_id, started_at, "failed", Some(why));
                        let _ = self.update_next_at_fenced(&stamp, &next, None, &now)?;
                        return Ok(false);
                    }
                    lookup::AbsenceVerdict::WaitUntil(next) => {
                        let _ = self.update_next_at_fenced(&stamp, &next, None, &now)?;
                        return Ok(false);
                    }
                    lookup::AbsenceVerdict::RecordFirstAbsent { absent_at, next_at } => {
                        if self.record_first_absent_fenced(&stamp, &absent_at, &next_at, &now)? {
                            record_mono_absent(self.control_id, row.effect_id, &absent_at, mono_started);
                            effects::notify(row.effect_id);
                            return Ok(true);
                        }
                        return Ok(false);
                    }
                    lookup::AbsenceVerdict::Proved => {}
                }
            }
        }

        // Check preflight preconditions (E5i if broken).
        if let Err(why) = outcome.precondition {
            if let Some(v) = self.commit_e5i(&stamp, why, &now)? {
                effects::notify(row.effect_id);
                let _ = self.drive_one_hook(&v).await;
                return Ok(true);
            }
            return Ok(false);
        }

        // For Push: verify and fetch the bundle into the publisher's own bare clone BEFORE E5.
        let mut prepared_push_ref: Option<(PathBuf, String)> = None;
        if let Payload::Push { ref repo, ref new, ref bundle, ref lease, rewrite, .. } = payload {
            let Some(dir) = clone_dir.clone() else {
                note_local_failure(self.control_id, &format!("invalid repo slug for publisher bare clone: {repo}"), &now);
                let next = lookup::add_ms(&now, DEFAULT_DEFER_MS);
                let _ = self.update_next_at_fenced(&stamp, &next, None, &now)?;
                return Ok(false);
            };
            let bundle_bytes: Option<Vec<u8>> = {
                let core = self.shared.lock();
                core.store.blob(bundle.hex())?
            };
            let Some(bytes) = bundle_bytes else {
                if let Some(v) = self.commit_e5i(&stamp, ReasonCode::BundleBad, &now)? {
                    effects::notify(row.effect_id);
                    let _ = self.drive_one_hook(&v).await;
                    return Ok(true);
                }
                return Ok(false);
            };
            let git_env = self.cred.git_env();
            match push::prepare_bundle_ref(&dir, repo, row.effect_id, &bytes, bundle, new, lease.as_ref(), rewrite, &git_env).await {
                Ok(local_ref) => prepared_push_ref = Some((dir, local_ref)),
                Err(push::BundleCheckError::BundleBad(_)) => {
                    if let Some(v) = self.commit_e5i(&stamp, ReasonCode::BundleBad, &now)? {
                        effects::notify(row.effect_id);
                        let _ = self.drive_one_hook(&v).await;
                        return Ok(true);
                    }
                    return Ok(false);
                }
                Err(push::BundleCheckError::NotFastForward(_)) => {
                    if let Some(v) = self.commit_e5i(&stamp, ReasonCode::BranchMoved, &now)? {
                        effects::notify(row.effect_id);
                        let _ = self.drive_one_hook(&v).await;
                        return Ok(true);
                    }
                    return Ok(false);
                }
                Err(push::BundleCheckError::AuthExpired(why)) => {
                    let _ = self.cred.refresh_gh_config();
                    if self.is_current_gen_now()? {
                        raise_alert(self.control_id, AlertKind::AuthExpired, auth_expired_alert(&self.host_name), &now);
                    }
                    let next = lookup::add_ms(&now, DEFAULT_DEFER_MS);
                    let detail = compact_detail(&why);
                    if self.update_next_at_fenced(&stamp, &next, Some(&detail), &now)? {
                        effects::notify(row.effect_id);
                    }
                    return Ok(false);
                }
                Err(push::BundleCheckError::Local(why)) => {
                    if self.is_current_gen_now()? {
                        note_local_failure(self.control_id, &why, &now);
                    }
                    let next = lookup::add_ms(&now, DEFAULT_DEFER_MS);
                    let detail = compact_detail(&why);
                    if self.update_next_at_fenced(&stamp, &next, Some(&detail), &now)? {
                        effects::notify(row.effect_id);
                    }
                    return Ok(false);
                }
            }
        }

        // For PrCreate: load the exact PR body text blob before E5.
        let pr_body_text: Option<String> = if let Payload::PrCreate { ref body, .. } = payload {
            let bytes = self.shared.lock().store.blob(body.hex())?;
            let Some(b) = bytes else {
                if let Some(v) = self.commit_e5i(&stamp, ReasonCode::BundleBad, &now)? {
                    effects::notify(row.effect_id);
                    let _ = self.drive_one_hook(&v).await;
                    return Ok(true);
                }
                return Ok(false);
            };
            Some(String::from_utf8(b).map_err(|e| anyhow!("PR body blob {body} is not UTF-8: {e}"))?)
        } else {
            None
        };

        // Pre-send check: refuse to send if `gh config get http_unix_socket` is non-empty.
        if let Err(why) = self.cred.check_gh_socket().await {
            if let Some((dir, lref)) = prepared_push_ref {
                push::cleanup_publish_ref(&dir, &lref).await;
                push::prune_unreferenced(&dir).await;
            }
            if self.is_current_gen_now()? {
                raise_alert(self.control_id, AlertKind::GhSocket, why.clone(), &now);
            }
            let next = lookup::add_ms(&now, DEFAULT_DEFER_MS);
            let detail = compact_detail(&why);
            if self.update_next_at_fenced(&stamp, &next, Some(&detail), &now)? {
                effects::notify(row.effect_id);
            }
            return Ok(false);
        }

        // 2. Commit E5 (Authorized -> Sending) BEFORE the request leaves.
        let (sent_at, sent_mono) = {
            let core = self.shared.lock();
            (core.clock.wall(), core.clock.mono_ms())
        };
        if !self.commit_e5(&stamp, &sent_at)? {
            if let Some((dir, lref)) = prepared_push_ref {
                push::cleanup_publish_ref(&dir, &lref).await;
            }
            return Ok(false);
        }
        record_mono_send(self.control_id, row.effect_id, &sent_at, sent_mono);
        effects::notify(row.effect_id);

        // Kill point 1: E5 committed, request not sent yet.
        crate::fault::point("publisher.sending");

        // 3. Execute the provider write off the hub lock.
        let verdict = self.execute_write(&payload, resolved_pr, prepared_push_ref.as_ref().map(|(d, r)| (d.as_path(), r.as_str())), pr_body_text.as_deref()).await;

        if let Some((dir, lref)) = prepared_push_ref {
            push::cleanup_publish_ref(&dir, &lref).await;
            push::prune_unreferenced(&dir).await;
        }

        // Kill point 2: provider answered, E6/E7/E7d/E8 not committed yet.
        crate::fault::point("publisher.sent");

        // 4. Handle 422 "A pull request already exists" by looking up at once.
        let verdict = match verdict {
            SendVerdict::AlreadyExists => {
                if let Payload::PrCreate { ref repo, ref branch, ref head, .. } = payload {
                    let check = lookup::check_pr_create(&*self.cred, repo, branch, head, true, clone_dir.as_deref()).await;
                    match check.lookup {
                        Lookup::Found { receipt } => SendVerdict::Confirmed(receipt),
                        Lookup::Failed { why } => SendVerdict::Lost(format!("422 already exists, lookup failed: {why}")),
                        Lookup::Absent => SendVerdict::Lost("422 already exists, but lookup did not find the PR yet".into()),
                    }
                } else {
                    SendVerdict::Refused("unexpected 422 already exists".into())
                }
            }
            other => other,
        };

        // 5. Commit E6 / E7 / E7d / E8 guarded by `row.publisher == Some(self.gen)`.
        let done_at = self.shared.lock().clock.wall();
        match verdict {
            SendVerdict::Confirmed(receipt) => {
                clear_alerts(self.control_id);
                if let Some(v) = self.commit_e6(row.effect_id, receipt, &done_at)? {
                    effects::notify(row.effect_id);
                    // Kill point 3: E6 committed, durable hook not run yet.
                    crate::fault::point("publisher.confirmed");
                    let _ = self.drive_one_hook(&v).await;
                    return Ok(true);
                }
                Ok(false)
            }
            SendVerdict::Refused(detail) => {
                if let Some(v) = self.commit_e7(row.effect_id, &detail, &done_at)? {
                    effects::notify(row.effect_id);
                    let _ = self.drive_one_hook(&v).await;
                    return Ok(true);
                }
                Ok(false)
            }
            SendVerdict::Defer { retry_after_ms, alert, detail } => {
                if let Some((kind, text)) = alert {
                    if kind == AlertKind::AuthExpired {
                        let _ = self.cred.refresh_gh_config();
                    }
                    raise_alert(self.control_id, kind, text, &done_at);
                }
                let next_at = lookup::add_ms(&done_at, retry_after_ms);
                let committed = self.commit_e7d(row.effect_id, &next_at, &detail, &done_at)?;
                if committed {
                    effects::notify(row.effect_id);
                }
                Ok(committed)
            }
            SendVerdict::Lost(detail) => {
                let next_at = if row.kind == EffectKind::ReviewersRequest { lookup::add_ms(&done_at, DEFAULT_DEFER_MS) } else { lookup::add_ms(&sent_at, ABSENCE_AFTER_MS) };
                let committed = self.commit_e8_lost(row.effect_id, &detail, &next_at, &done_at)?;
                if committed {
                    effects::notify(row.effect_id);
                }
                Ok(committed)
            }
            SendVerdict::AlreadyExists => unreachable!("handled above"),
        }
    }

    async fn execute_write(&self, payload: &Payload, resolved_pr: Option<u64>, prepared_push: Option<(&Path, &str)>, pr_body: Option<&str>) -> SendVerdict {
        match payload {
            Payload::Push { repo, branch, new, lease, .. } => {
                let Some((dir, local_ref)) = prepared_push else {
                    return SendVerdict::Defer { retry_after_ms: DEFAULT_DEFER_MS, alert: None, detail: "push bundle was not prepared".into() };
                };
                match self.cred.git_push(dir, repo, branch, local_ref, lease.clone()).await {
                    Ok(()) => SendVerdict::Confirmed(ProviderReceipt::Pushed { branch: branch.clone(), sha: new.clone() }),
                    Err(push::PushError::Rejected(why)) => SendVerdict::Refused(why),
                    Err(push::PushError::AuthExpired(why)) => {
                        SendVerdict::Defer { retry_after_ms: DEFAULT_DEFER_MS, alert: Some((AlertKind::AuthExpired, auth_expired_alert(&self.host_name))), detail: why }
                    }
                    Err(push::PushError::Local(why)) => {
                        note_local_failure(self.control_id, &why, &self.shared.lock().clock.wall());
                        SendVerdict::Defer { retry_after_ms: DEFAULT_DEFER_MS, alert: None, detail: why }
                    }
                    Err(push::PushError::Lost(why)) => SendVerdict::Lost(why),
                }
            }
            Payload::PrCreate { repo, base, branch, title, draft, .. } => {
                let body_json = json!({
                    "title": title,
                    "head": branch,
                    "base": base,
                    "body": pr_body.unwrap_or(""),
                    "draft": draft,
                })
                .to_string();
                let path = format!("repos/{repo}/pulls");
                self.execute_http_write(EffectKind::PrCreate, payload, "POST", &path, body_json).await
            }
            Payload::ReviewPost { repo, pr, review, .. } => {
                let path = format!("repos/{repo}/pulls/{pr}/reviews");
                self.execute_http_write(EffectKind::ReviewPost, payload, "POST", &path, review.to_string()).await
            }
            Payload::CommentReply { repo, pr, reply_to, body } => {
                let path = format!("repos/{repo}/pulls/{pr}/comments/{reply_to}/replies");
                self.execute_http_write(EffectKind::CommentReply, payload, "POST", &path, json!({ "body": body }).to_string()).await
            }
            Payload::IssueComment { repo, number, body } => {
                let path = format!("repos/{repo}/issues/{number}/comments");
                self.execute_http_write(EffectKind::IssueComment, payload, "POST", &path, json!({ "body": body }).to_string()).await
            }
            Payload::ReviewersRequest { repo, pr, reviewers } => {
                let num = match (resolved_pr, pr) {
                    (Some(n), _) => n,
                    (None, PrRef::Number(n)) => *n,
                    (None, PrRef::Parent(_)) => return SendVerdict::Refused("parent PR number not resolved".into()),
                };
                let path = format!("repos/{repo}/pulls/{num}/requested_reviewers");
                self.execute_http_write(EffectKind::ReviewersRequest, payload, "POST", &path, json!({ "reviewers": reviewers }).to_string()).await
            }
        }
    }

    async fn execute_http_write(&self, kind: EffectKind, payload: &Payload, method: &str, path: &str, body: String) -> SendVerdict {
        match self.cred.api(method, path, Some(body)).await {
            Ok(resp) => classify_http_for(kind, payload, &resp, &self.host_name),
            Err(ProviderError::Http(resp)) => classify_http_for(kind, payload, &resp, &self.host_name),
            Err(ProviderError::Local(why)) => {
                note_local_failure(self.control_id, &why, &self.shared.lock().clock.wall());
                SendVerdict::Defer { retry_after_ms: DEFAULT_DEFER_MS, alert: None, detail: why }
            }
            Err(ProviderError::Transport(why)) => SendVerdict::Lost(why),
        }
    }

    // ---- Transactional commits for publisher edges (E5, E5c, E5i, E6, E7, E7d, E8, E9, E10, E10p, E11) ----

    /// Check inside a write transaction that `exec.publisher_gen` in `meta` still
    /// matches this publisher's generation.
    fn is_current_gen(&self, c: &rusqlite::Connection) -> Result<bool> {
        let meta_gen: Option<u64> = c.query_row("SELECT v FROM meta WHERE k = ?1", [META_PUBLISHER_GEN], |r| r.get::<_, String>(0)).optional()?.and_then(|s| s.parse().ok());
        Ok(meta_gen == Some(self.generation))
    }

    fn is_current_gen_now(&self) -> Result<bool> {
        let core = self.shared.lock();
        self.is_current_gen(core.store.conn())
    }

    fn update_next_at_fenced(&self, stamp: &RowStamp, next_at: &str, detail: Option<&str>, at: &str) -> Result<bool> {
        let mut core = self.shared.lock();
        core.store.write(|tx| {
            if !self.is_current_gen(tx.conn())? {
                return Ok(false);
            }
            let n = tx.conn().execute(
                "UPDATE exec_effects
                 SET next_at = ?2,
                     detail = COALESCE(?3, detail),
                     revision = CASE WHEN ?3 IS NOT NULL THEN revision + 1 ELSE revision END,
                     updated_at = ?4
                 WHERE effect_id = ?1 AND state = ?5 AND sends = ?6 AND sent_at IS ?7 AND revision = ?8",
                params![stamp.effect_id.hex(), next_at, detail, at, cs::word(&stamp.state), stamp.sends, stamp.sent_at, stamp.revision as i64],
            )?;
            Ok(n > 0)
        })
    }

    fn record_first_absent_fenced(&self, stamp: &RowStamp, absent_at: &str, next_at: &str, at: &str) -> Result<bool> {
        let mut core = self.shared.lock();
        core.store.write(|tx| {
            if !self.is_current_gen(tx.conn())? {
                return Ok(false);
            }
            let n = tx.conn().execute(
                "UPDATE exec_effects SET absent_at = ?2, next_at = ?3, revision = revision + 1, updated_at = ?4
                 WHERE effect_id = ?1 AND state = ?5 AND sends = ?6 AND sent_at IS ?7 AND revision = ?8",
                params![stamp.effect_id.hex(), absent_at, next_at, at, cs::word(&stamp.state), stamp.sends, stamp.sent_at, stamp.revision as i64],
            )?;
            Ok(n > 0)
        })
    }

    fn record_absence_proved_fenced(&self, stamp: &RowStamp, at: &str) -> Result<bool> {
        let mut core = self.shared.lock();
        core.store.write(|tx| {
            if !self.is_current_gen(tx.conn())? {
                return Ok(false);
            }
            let n = tx.conn().execute(
                "UPDATE exec_effects SET absence_proved_at = ?2, next_at = NULL, revision = revision + 1, updated_at = ?2
                 WHERE effect_id = ?1 AND state = 'unknown' AND sends = ?3 AND sent_at IS ?4 AND revision = ?5",
                params![stamp.effect_id.hex(), at, stamp.sends, stamp.sent_at, stamp.revision as i64],
            )?;
            Ok(n > 0)
        })
    }

    fn commit_e5(&self, stamp: &RowStamp, at: &str) -> Result<bool> {
        if !self.publisher_on() {
            return Ok(false);
        }
        let id = stamp.effect_id;
        let mut core = self.shared.lock();
        let (ok, _) = core.commit(&[Who::Hub], |tx, _s| {
            if !self.is_current_gen(tx.conn())? {
                say!("publisher: refusing E5 from stale generation {} for effect {}", self.generation, id.short());
                return Ok(false);
            }
            let Some(row) = effects::get(tx.conn(), id)? else { return Ok(false) };
            if !stamp.matches(&row) || row.state != EffectState::Authorized || docket_held(tx, &row.docket)? {
                return Ok(false);
            }
            if let Some(pid) = row.parent {
                let pstate: Option<String> = tx.conn().query_row("SELECT state FROM exec_effects WHERE effect_id = ?1", [pid.hex()], |r| r.get(0)).optional()?;
                if pstate.as_deref() != Some("confirmed") {
                    return Ok(false);
                }
            }
            // Enforce one effect in flight per repo (also guarded by UNIQUE INDEX exec_effects_sending).
            let busy: bool = tx.conn().query_row("SELECT EXISTS (SELECT 1 FROM exec_effects WHERE repo = ?1 AND state = 'sending')", [&row.repo], |r| r.get(0))?;
            if busy {
                return Ok(false);
            }
            let facts = EffectFacts { ready_to_send: true, lookup: LookupFact::ProvedAbsent, preconditions: true, ..Default::default() };
            effects::step(Some(row.state), EffectOn::Send, EffectActor::Publisher, &facts).map_err(|e| anyhow!("E5 refused: {e}"))?;
            let n = tx.conn().execute(
                "UPDATE exec_effects
                 SET state = 'sending', sends = sends + 1, publisher = ?2, sent_at = ?3, absent_at = NULL, absence_proved_at = NULL, next_at = NULL, revision = revision + 1, updated_at = ?3
                 WHERE effect_id = ?1 AND state = 'authorized' AND sends = ?4 AND sent_at IS ?5 AND revision = ?6",
                params![id.hex(), self.generation as i64, at, stamp.sends, stamp.sent_at, stamp.revision as i64],
            )?;
            Ok(n > 0)
        })?;
        Ok(ok)
    }

    fn commit_e5c(&self, id: EffectId, receipt: ProviderReceipt, at: &str) -> Result<Option<crate::execution::effect::EffectView>> {
        let mut core = self.shared.lock();
        let (view, _) = core.commit(&[Who::Hub], |tx, s| {
            if !self.is_current_gen(tx.conn())? {
                return Ok(None);
            }
            let Some(row) = effects::get(tx.conn(), id)? else { return Ok(None) };
            let facts = EffectFacts { lookup: LookupFact::Found, ..Default::default() };
            if effects::step(Some(row.state), EffectOn::Found, EffectActor::Publisher, &facts).is_err() {
                return Ok(None);
            }
            let handled = (row.controller == hooks::OWNER_CONTROLLER).then_some(at);
            let n = tx.conn().execute(
                "UPDATE exec_effects
                 SET state = 'confirmed', receipt = ?2, settled_at = ?3, handled_at = COALESCE(handled_at, ?4), next_at = NULL, revision = revision + 1, updated_at = ?3
                 WHERE effect_id = ?1 AND state = 'authorized'",
                params![id.hex(), serde_json::to_string(&receipt)?, at, handled],
            )?;
            if n == 0 {
                return Ok(None);
            }
            cs::resolve_children(tx.conn(), id, at)?;
            write_effect_entry(
                tx,
                s,
                &row.docket,
                row.run_id,
                json!({ "what": "effect", "v": 1, "event": "confirmed", "effect": id.hex(), "op_key": row.op_key, "kind": cs::word(&row.kind), "receipt": receipt }),
            )?;
            views::effect_view(tx.conn(), id)
        })?;
        Ok(view)
    }

    fn commit_e5i(&self, stamp: &RowStamp, why: ReasonCode, at: &str) -> Result<Option<crate::execution::effect::EffectView>> {
        let id = stamp.effect_id;
        let mut core = self.shared.lock();
        let (view, _) = core.commit(&[Who::Hub], |tx, s| {
            if !self.is_current_gen(tx.conn())? {
                return Ok(None);
            }
            let Some(row) = effects::get(tx.conn(), id)? else { return Ok(None) };
            if !stamp.matches(&row) {
                return Ok(None);
            }
            let facts = EffectFacts { preconditions: false, ..Default::default() };
            if effects::step(Some(row.state), EffectOn::Stale, EffectActor::Publisher, &facts).is_err() {
                return Ok(None);
            }
            let handled = (row.controller == hooks::OWNER_CONTROLLER).then_some(at);
            let n = tx.conn().execute(
                "UPDATE exec_effects
                 SET state = 'invalidated', reason = ?2, settled_at = ?3, handled_at = COALESCE(handled_at, ?4), next_at = NULL, revision = revision + 1, updated_at = ?3
                 WHERE effect_id = ?1 AND state = 'authorized' AND sends = ?5 AND sent_at IS ?6 AND revision = ?7",
                params![id.hex(), cs::word(&why), at, handled, stamp.sends, stamp.sent_at, stamp.revision as i64],
            )?;
            if n == 0 {
                return Ok(None);
            }
            write_effect_entry(
                tx,
                s,
                &row.docket,
                row.run_id,
                json!({ "what": "effect", "v": 1, "event": "invalidated", "effect": id.hex(), "op_key": row.op_key, "kind": cs::word(&row.kind), "reason": cs::word(&why) }),
            )?;
            cascade_parent_failed(tx, s, id, at)?;
            views::effect_view(tx.conn(), id)
        })?;
        Ok(view)
    }

    /// E6: Sending -> Confirmed (guarded by `meta.exec.publisher_gen` and `row.publisher == Some(self.gen)`).
    pub(crate) fn commit_e6(&self, id: EffectId, receipt: ProviderReceipt, at: &str) -> Result<Option<crate::execution::effect::EffectView>> {
        let mut core = self.shared.lock();
        let (view, _) = core.commit(&[Who::Hub], |tx, s| {
            let Some(row) = effects::get(tx.conn(), id)? else { return Ok(None) };
            let current_gen = self.is_current_gen(tx.conn())? && row.publisher == Some(self.generation);
            let facts = EffectFacts { current_gen, ..Default::default() };
            if effects::step(Some(row.state), EffectOn::Sent, EffectActor::Publisher, &facts).is_err() {
                say!("publisher: dropping stale E6 for effect {} (state={:?}, row_gen={:?}, my_gen={})", id.short(), row.state, row.publisher, self.generation);
                return Ok(None);
            }
            let handled = (row.controller == hooks::OWNER_CONTROLLER).then_some(at);
            tx.conn().execute(
                "UPDATE exec_effects
                 SET state = 'confirmed', receipt = ?2, settled_at = ?3, handled_at = COALESCE(handled_at, ?4), next_at = NULL, revision = revision + 1, updated_at = ?3
                 WHERE effect_id = ?1 AND state = 'sending' AND publisher = ?5",
                params![id.hex(), serde_json::to_string(&receipt)?, at, handled, self.generation as i64],
            )?;
            cs::resolve_children(tx.conn(), id, at)?;
            write_effect_entry(
                tx,
                s,
                &row.docket,
                row.run_id,
                json!({ "what": "effect", "v": 1, "event": "confirmed", "effect": id.hex(), "op_key": row.op_key, "kind": cs::word(&row.kind), "receipt": receipt }),
            )?;
            views::effect_view(tx.conn(), id)
        })?;
        Ok(view)
    }

    /// E7: Sending -> Failed (`provider_refused`, guarded by `meta.exec.publisher_gen` and `self.gen`).
    pub(crate) fn commit_e7(&self, id: EffectId, detail: &str, at: &str) -> Result<Option<crate::execution::effect::EffectView>> {
        let mut core = self.shared.lock();
        let (view, _) = core.commit(&[Who::Hub], |tx, s| {
            let Some(row) = effects::get(tx.conn(), id)? else { return Ok(None) };
            let current_gen = self.is_current_gen(tx.conn())? && row.publisher == Some(self.generation);
            let facts = EffectFacts { current_gen, ..Default::default() };
            if effects::step(Some(row.state), EffectOn::Refused, EffectActor::Publisher, &facts).is_err() {
                say!("publisher: dropping stale E7 for effect {} (row_gen={:?}, my_gen={})", id.short(), row.publisher, self.generation);
                return Ok(None);
            }
            let handled = (row.controller == hooks::OWNER_CONTROLLER).then_some(at);
            tx.conn().execute(
                "UPDATE exec_effects
                 SET state = 'failed', reason = 'provider_refused', detail = ?2, settled_at = ?3, handled_at = COALESCE(handled_at, ?4), next_at = NULL, revision = revision + 1, updated_at = ?3
                 WHERE effect_id = ?1 AND state = 'sending' AND publisher = ?5",
                params![id.hex(), compact_detail(detail), at, handled, self.generation as i64],
            )?;
            write_effect_entry(
                tx,
                s,
                &row.docket,
                row.run_id,
                json!({ "what": "effect", "v": 1, "event": "failed", "effect": id.hex(), "op_key": row.op_key, "kind": cs::word(&row.kind), "reason": "provider_refused", "detail": compact_detail(detail) }),
            )?;
            cascade_parent_failed(tx, s, id, at)?;
            views::effect_view(tx.conn(), id)
        })?;
        Ok(view)
    }

    /// E7d: Sending -> Authorized (`sends - 1`: deferrals don't count, guarded by `meta.exec.publisher_gen` and `self.gen`).
    pub(crate) fn commit_e7d(&self, id: EffectId, next_at: &str, detail: &str, at: &str) -> Result<bool> {
        let mut core = self.shared.lock();
        let (ok, _) = core.commit(&[Who::Hub], |tx, _s| {
            let Some(row) = effects::get(tx.conn(), id)? else { return Ok(false) };
            let current_gen = self.is_current_gen(tx.conn())? && row.publisher == Some(self.generation);
            let facts = EffectFacts { current_gen, ..Default::default() };
            if effects::step(Some(row.state), EffectOn::Deferred, EffectActor::Publisher, &facts).is_err() {
                say!("publisher: dropping stale E7d for effect {} (row_gen={:?}, my_gen={})", id.short(), row.publisher, self.generation);
                return Ok(false);
            }
            let next_sends = row.sends.saturating_sub(1);
            tx.conn().execute(
                "UPDATE exec_effects
                 SET state = 'authorized', sends = ?2, next_at = ?3, detail = ?4, revision = revision + 1, updated_at = ?5
                 WHERE effect_id = ?1 AND state = 'sending' AND publisher = ?6",
                params![id.hex(), next_sends, next_at, compact_detail(detail), at, self.generation as i64],
            )?;
            Ok(true)
        })?;
        Ok(ok)
    }

    /// E8 (Lost): Sending -> Unknown (`lookup_needed`, guarded by `meta.exec.publisher_gen` and `self.gen`).
    pub(crate) fn commit_e8_lost(&self, id: EffectId, detail: &str, next_at: &str, at: &str) -> Result<bool> {
        let mut core = self.shared.lock();
        let (ok, _) = core.commit(&[Who::Hub], |tx, s| {
            let Some(row) = effects::get(tx.conn(), id)? else { return Ok(false) };
            let current_gen = self.is_current_gen(tx.conn())? && row.publisher == Some(self.generation);
            let facts = EffectFacts { current_gen, ..Default::default() };
            if effects::step(Some(row.state), EffectOn::Lost, EffectActor::Publisher, &facts).is_err() {
                say!("publisher: dropping stale E8 for effect {} (row_gen={:?}, my_gen={})", id.short(), row.publisher, self.generation);
                return Ok(false);
            }
            tx.conn().execute(
                "UPDATE exec_effects
                 SET state = 'unknown', reason = 'lookup_needed', detail = ?2, absent_at = NULL, absence_proved_at = NULL, next_at = ?3, revision = revision + 1, updated_at = ?4
                 WHERE effect_id = ?1 AND state = 'sending' AND publisher = ?5",
                params![id.hex(), compact_detail(detail), next_at, at, self.generation as i64],
            )?;
            write_effect_entry(
                tx,
                s,
                &row.docket,
                row.run_id,
                json!({ "what": "effect", "v": 1, "event": "unknown", "effect": id.hex(), "op_key": row.op_key, "kind": cs::word(&row.kind), "reason": "lookup_needed" }),
            )?;
            Ok(true)
        })?;
        Ok(ok)
    }

    /// E9: Unknown -> Confirmed (fenced on current gen, resolves children in the same transaction).
    fn commit_e9(&self, id: EffectId, receipt: ProviderReceipt, at: &str) -> Result<Option<crate::execution::effect::EffectView>> {
        let mut core = self.shared.lock();
        let (view, _) = core.commit(&[Who::Hub], |tx, s| {
            if !self.is_current_gen(tx.conn())? {
                return Ok(None);
            }
            let Some(row) = effects::get(tx.conn(), id)? else { return Ok(None) };
            let facts = EffectFacts { lookup: LookupFact::Found, ..Default::default() };
            if effects::step(Some(row.state), EffectOn::Found, EffectActor::Publisher, &facts).is_err() {
                return Ok(None);
            }
            let handled = (row.controller == hooks::OWNER_CONTROLLER).then_some(at);
            let n = tx.conn().execute(
                "UPDATE exec_effects
                 SET state = 'confirmed', receipt = ?2, reason = NULL, settled_at = ?3, handled_at = COALESCE(handled_at, ?4), next_at = NULL, revision = revision + 1, updated_at = ?3
                 WHERE effect_id = ?1 AND state = 'unknown'",
                params![id.hex(), serde_json::to_string(&receipt)?, at, handled],
            )?;
            if n == 0 {
                return Ok(None);
            }
            cs::resolve_children(tx.conn(), id, at)?;
            write_effect_entry(
                tx,
                s,
                &row.docket,
                row.run_id,
                json!({ "what": "effect", "v": 1, "event": "confirmed", "effect": id.hex(), "op_key": row.op_key, "kind": cs::word(&row.kind), "receipt": receipt }),
            )?;
            views::effect_view(tx.conn(), id)
        })?;
        Ok(view)
    }

    /// E10 (basis set -> Authorized) or E10p (basis none -> Proposed), fenced on current gen
    /// and CAS-checked against `stamp` (`sends`, `sent_at`, `revision`).
    /// Clears `reason` (or sets `'restored'` for E10p), `absent_at`, `absence_proved_at`, and `sent_at`
    /// (so the next send's preflight runs immediately after proved absence).
    fn commit_e10_or_e10p(&self, stamp: &RowStamp, at: &str) -> Result<bool> {
        let id = stamp.effect_id;
        let mut core = self.shared.lock();
        let (ok, _) = core.commit(&[Who::Hub], |tx, _s| {
            if !self.is_current_gen(tx.conn())? {
                return Ok(false);
            }
            let Some(row) = effects::get(tx.conn(), id)? else { return Ok(false) };
            if !stamp.matches(&row) {
                return Ok(false);
            }
            let facts = EffectFacts { lookup: LookupFact::ProvedAbsent, preconditions: true, sends: row.sends, has_basis: row.basis.is_some(), ..Default::default() };
            let Ok(step_res) = effects::step(Some(row.state), EffectOn::Absent, EffectActor::Publisher, &facts) else {
                return Ok(false);
            };
            let next_reason: Option<&str> = if step_res.to == EffectState::Proposed { Some("restored") } else { None };
            let n = tx.conn().execute(
                "UPDATE exec_effects
                 SET state = ?2, reason = ?3, absent_at = NULL, absence_proved_at = NULL, sent_at = NULL, next_at = NULL, revision = revision + 1, updated_at = ?4
                 WHERE effect_id = ?1 AND state = 'unknown' AND sends = ?5 AND sent_at IS ?6 AND revision = ?7",
                params![id.hex(), cs::word(&step_res.to), next_reason, at, stamp.sends, stamp.sent_at, stamp.revision as i64],
            )?;
            Ok(n > 0)
        })?;
        Ok(ok)
    }

    /// E11: Unknown -> Invalidated (proved absent and precondition broken, fenced + CAS).
    fn commit_e11(&self, stamp: &RowStamp, why: ReasonCode, at: &str) -> Result<Option<crate::execution::effect::EffectView>> {
        let id = stamp.effect_id;
        let mut core = self.shared.lock();
        let (view, _) = core.commit(&[Who::Hub], |tx, s| {
            if !self.is_current_gen(tx.conn())? {
                return Ok(None);
            }
            let Some(row) = effects::get(tx.conn(), id)? else { return Ok(None) };
            if !stamp.matches(&row) {
                return Ok(None);
            }
            let facts = EffectFacts { lookup: LookupFact::ProvedAbsent, preconditions: false, ..Default::default() };
            if effects::step(Some(row.state), EffectOn::Absent, EffectActor::Publisher, &facts).is_err() {
                return Ok(None);
            }
            let handled = (row.controller == hooks::OWNER_CONTROLLER).then_some(at);
            let n = tx.conn().execute(
                "UPDATE exec_effects
                 SET state = 'invalidated', reason = ?2, absence_proved_at = ?3, settled_at = ?3, handled_at = COALESCE(handled_at, ?4), next_at = NULL, revision = revision + 1, updated_at = ?3
                 WHERE effect_id = ?1 AND state = 'unknown' AND sends = ?5 AND sent_at IS ?6 AND revision = ?7",
                params![id.hex(), cs::word(&why), at, handled, stamp.sends, stamp.sent_at, stamp.revision as i64],
            )?;
            if n == 0 {
                return Ok(None);
            }
            write_effect_entry(
                tx,
                s,
                &row.docket,
                row.run_id,
                json!({ "what": "effect", "v": 1, "event": "invalidated", "effect": id.hex(), "op_key": row.op_key, "kind": cs::word(&row.kind), "reason": cs::word(&why) }),
            )?;
            cascade_parent_failed(tx, s, id, at)?;
            views::effect_view(tx.conn(), id)
        })?;
        Ok(view)
    }
}

/// Boot sweep transaction:
/// - E13: if `exec.authority` differs from `exec.publisher_authority`, move every
///   `Authorized` and `Sending` row to `Unknown` (`restored`), leaving `Proposed` alone.
/// - E8 (`restarted`): move every remaining `Sending` row to `Unknown` (`publisher_restarted`).
/// - Update `exec.publisher_authority` to `exec.authority`.
fn boot_sweep_tx(tx: &mut crate::store::Tx<'_>, s: &mut crate::hub::Signer<'_>, at: &str) -> Result<(Vec<EffectId>, bool)> {
    let authority = cs::authority(tx.conn())?;
    let prev_authority: Option<u64> =
        tx.conn().query_row("SELECT v FROM meta WHERE k = ?1", [META_PUBLISHER_AUTHORITY], |r| r.get::<_, String>(0)).optional()?.and_then(|v| v.parse().ok());

    let authority_effects_hwm: Option<i64> =
        tx.conn().query_row("SELECT v FROM meta WHERE k = ?1", [cs::META_AUTHORITY_EFFECTS_HWM], |r| r.get::<_, String>(0)).optional()?.and_then(|v| v.parse().ok());
    let has_non_terminal: bool =
        tx.conn().query_row("SELECT EXISTS(SELECT 1 FROM exec_effects WHERE state IN ('proposed', 'authorized', 'sending', 'unknown'))", [], |r| r.get(0))?;
    // E13 triggers when `exec.authority` differs from `exec.publisher_authority`, OR when
    // `exec.publisher_authority` is missing and either `exec.authority > 1` (pre-M4-upgrade
    // backup restored) or any non-terminal row exists.
    let is_restore = match prev_authority {
        Some(prev) => prev != authority,
        None => authority > 1 || has_non_terminal,
    };

    let mut moved = Vec::new();

    if is_restore {
        // Persist the restore timestamp so rows re-proposed after a restore (missing from
        // the restored ledger) also require the full 2 min + two-read proof.
        tx.conn().execute("INSERT INTO meta (k, v) VALUES (?1, ?2) ON CONFLICT (k) DO UPDATE SET v = ?2", params![META_PUBLISHER_RESTORED_AT, at])?;

        // E13: use the `exec_effects` rowid high-water mark recorded in `rotate_meta`'s
        // transaction, so wall-clock skew between backup and restore hosts never
        // skips pre-restore rows. Rows with `rowid > hwm` were proposed after the
        // rotation and stay out of E13's `restored` sweep (still observing
        // `exec.publisher_restored_at` on preflight). When no HWM exists (older
        // backup or direct authority bump), sweep all matching rows.
        // - Authorized and Sending rows at or below the mark move to Unknown (`restored`)
        //   with sent_at = boot time and absent_at / absence_proved_at cleared.
        // - Proposed and Unknown rows at or below the mark keep their state, but ALSO
        //   reset sent_at = boot time and clear absent_at and absence_proved_at so no
        //   restored row carries an old absence proof.
        let rows = match authority_effects_hwm {
            Some(hwm) => effects::list_where(tx.conn(), "WHERE state IN ('authorized', 'sending') AND rowid <= ?1 ORDER BY created_at, effect_id", &[&hwm])?,
            None => effects::list_where(tx.conn(), "WHERE state IN ('authorized', 'sending') ORDER BY created_at, effect_id", &[])?,
        };
        for row in rows {
            effects::step(Some(row.state), EffectOn::Restored, EffectActor::Control, &EffectFacts::default()).map_err(|e| anyhow!("E13 refused: {e}"))?;
            tx.conn().execute(
                "UPDATE exec_effects SET state = 'unknown', reason = 'restored', sent_at = ?2, absent_at = NULL, absence_proved_at = NULL, next_at = NULL, revision = revision + 1, updated_at = ?2 WHERE effect_id = ?1",
                params![row.effect_id.hex(), at],
            )?;
            write_effect_entry(
                tx,
                s,
                &row.docket,
                row.run_id,
                json!({ "what": "effect", "v": 1, "event": "unknown", "effect": row.effect_id.hex(), "op_key": row.op_key, "kind": cs::word(&row.kind), "reason": "restored" }),
            )?;
            moved.push(row.effect_id);
        }
        let reset_rows = match authority_effects_hwm {
            Some(hwm) => effects::list_where(
                tx.conn(),
                "WHERE state IN ('proposed', 'unknown') AND rowid <= ?1 AND (sent_at IS NOT ?2 OR absent_at IS NOT NULL OR absence_proved_at IS NOT NULL OR next_at IS NOT NULL) ORDER BY created_at, effect_id",
                &[&hwm, &at],
            )?,
            None => effects::list_where(
                tx.conn(),
                "WHERE state IN ('proposed', 'unknown') AND (sent_at IS NOT ?1 OR absent_at IS NOT NULL OR absence_proved_at IS NOT NULL OR next_at IS NOT NULL) ORDER BY created_at, effect_id",
                &[&at],
            )?,
        };
        for row in reset_rows {
            tx.conn().execute(
                "UPDATE exec_effects SET sent_at = ?2, absent_at = NULL, absence_proved_at = NULL, next_at = NULL, revision = revision + 1, updated_at = ?2 WHERE effect_id = ?1",
                params![row.effect_id.hex(), at],
            )?;
            moved.push(row.effect_id);
        }
    }

    // E8 (`restarted`): every remaining Sending row moves to Unknown.
    let sending = effects::list_where(tx.conn(), "WHERE state = 'sending' ORDER BY created_at, effect_id", &[])?;
    for row in sending {
        effects::step(Some(row.state), EffectOn::Restarted, EffectActor::Publisher, &EffectFacts::default()).map_err(|e| anyhow!("E8 restarted refused: {e}"))?;
        tx.conn().execute(
            "UPDATE exec_effects SET state = 'unknown', reason = 'publisher_restarted', absent_at = NULL, absence_proved_at = NULL, next_at = NULL, revision = revision + 1, updated_at = ?2 WHERE effect_id = ?1",
            params![row.effect_id.hex(), at],
        )?;
        write_effect_entry(
            tx,
            s,
            &row.docket,
            row.run_id,
            json!({ "what": "effect", "v": 1, "event": "unknown", "effect": row.effect_id.hex(), "op_key": row.op_key, "kind": cs::word(&row.kind), "reason": "publisher_restarted" }),
        )?;
        moved.push(row.effect_id);
    }

    tx.conn().execute("INSERT INTO meta (k, v) VALUES (?1, ?2) ON CONFLICT (k) DO UPDATE SET v = ?2", params![META_PUBLISHER_AUTHORITY, authority.to_string()])?;
    Ok((moved, is_restore))
}

/// The supervised publisher loop spawned by `wh serve`.
/// Runs only when `control::role::intake` is true (this hub is its own control plane).
/// Retries a failed boot with exponential backoff while raising an attention item,
/// and re-boots if `execution.control` toggles at runtime.
pub async fn run(shared: Shared) {
    let step_ms: u64 = std::env::var("WH_LOOP_STEP_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(5_000).max(50);
    let boot_shared = shared.clone();
    run_with(shared, Duration::from_millis(step_ms), Duration::from_secs(1), Duration::from_secs(60), move || {
        let s = boot_shared.clone();
        async move { Publisher::boot(s, Arc::new(GhCredential::new())).await }
    })
    .await;
}

/// Testable core of [`run`]: waits for `role::intake`, retries failed boots
/// with exponential backoff while raising `AlertKind::BootFailed`, and ticks
/// while `role::intake` holds.
pub async fn run_with<F, Fut>(shared: Shared, step: Duration, base_backoff: Duration, max_backoff: Duration, mut boot: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Publisher>>,
{
    let wake = effects::publisher_notify();
    require_boot(&shared);

    'outer: loop {
        // Wait until this hub is its own control plane (`execution.control` unset).
        loop {
            let (is_control, cid) = {
                let core = shared.lock();
                (role::intake(&core), cs::control_id(core.store.conn()).ok())
            };
            if is_control {
                break;
            }
            if let Some(cid) = cid {
                clear_booted(cid);
                clear_alert(cid, AlertKind::BootFailed);
            }
            tokio::select! {
                _ = wake.notified() => {}
                _ = tokio::time::sleep(step) => {}
            }
        }

        let mut backoff = base_backoff;
        let publisher = loop {
            let (is_control, cid, at) = {
                let core = shared.lock();
                (role::intake(&core), cs::control_id(core.store.conn()).ok(), core.clock.wall())
            };
            if !is_control {
                if let Some(cid) = cid {
                    clear_alert(cid, AlertKind::BootFailed);
                }
                continue 'outer;
            }
            if let Some(cid) = cid {
                required_boots().lock().unwrap_or_else(|e| e.into_inner()).insert(cid);
            }
            match boot().await {
                Ok(p) => {
                    clear_alert(p.control_id, AlertKind::BootFailed);
                    mark_booted(p.control_id);
                    break p;
                }
                Err(e) => {
                    say!("publisher: failed to boot (retrying in {}s): {e:#}", backoff.as_secs().max(1));
                    if let Some(cid) = cid {
                        raise_alert(cid, AlertKind::BootFailed, format!("Publisher failed to boot: {e:#}"), &at);
                    }
                    tokio::time::sleep(backoff).await;
                    backoff = backoff.saturating_mul(2).min(max_backoff);
                }
            }
        };

        // Note: setting and unsetting `execution.control` within one step isn't
        // noticed here, which is harmless because this publisher is already booted
        // for this control plane and no other control plane ran in between.
        loop {
            let is_control = {
                let core = shared.lock();
                role::intake(&core)
            };
            if !is_control {
                clear_booted(publisher.control_id);
                continue 'outer;
            }
            if let Err(e) = publisher.tick().await {
                say!("publisher: tick error: {e:#}");
            }
            tokio::select! {
                _ = wake.notified() => {}
                _ = tokio::time::sleep(step) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests;
