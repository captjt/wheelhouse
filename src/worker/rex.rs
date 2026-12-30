//! The worker's runtime adapter: Rex only, reached through one type, so
//! the runtime boundary stays in one place. It has two backends: `Api`,
//! rex-rs on the local server's socket, and `Cli`,
//! `crate::runtime::rex::Rex`, which spawns the `rex` CLI and keeps M0's
//! three create outcomes.
//!
//! `execution.rex` picks one. `auto` is Cli when `WH_REX` is set
//! (a stand-in that speaks only the CLI), else Api when Rex answers on its
//! API revision, else Cli. The choice is made on first use and again after
//! each Rex restart, never in `worker::boot`, which calls no runtime.
//! A switch changes the worker's `RuntimeCap`, so its links register again
//! ([`RexAdapter::until_switched`]).
//!
//! The Api backend's connection is shared with the hub's follower of the
//! local Rex: [`RexAdapter::api_client`] hands out the current one,
//! and a new one after each reconnect. Calls take the pane's session as
//! well as its block. Nothing here runs under the hub's lock.

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

use crate::execution::input::InputReadiness;
use crate::execution::journal::CreateOutcome;
use crate::execution::spec::AgentApp;
use crate::execution::wire::Place;
use crate::execution::worker::{CreateIdempotency, InputCaps, RuntimeCap, RuntimeKind};
use crate::mirror::Record;
use crate::runtime::rex::{Rex, api_block, api_call, records_of};

/// Which backend `execution.rex` asks for. The type's default is
/// Cli, so an adapter built without a setting never reaches a real Rex
/// over its API; `execution.rex` itself defaults to `auto`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RexSetting {
    Auto,
    Api,
    #[default]
    Cli,
}

/// The backend in use: rex-rs, or the CLI.
pub enum RexBackend {
    /// rex-rs on the local server's socket.
    Api(ApiRex),
    /// `crate::runtime::rex::Rex`: spawns the rex CLI. The fallback.
    Cli(Rex),
}

/// The local Rex server's ids.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RexIds {
    /// `server.status.host_id`, stable across restarts: `RuntimeCap::instance`.
    pub instance: String,
    /// `server.status.instance_id`, new each time Rex starts: `RuntimeCap::boot`.
    pub boot: String,
}

/// Which backend is in use and why, as `wh worker status --json` says it:
/// `api`, `cli: WH_REX set`, `cli: no common revision`, `cli: fell
/// back after 3 failed reconnects`, and the like.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct InUse {
    /// `api` or `cli`.
    pub backend: &'static str,
    pub why: String,
}

/// How long the Api backend waits. A create's reply is waited for past
/// `create` (never resent meanwhile) until `create_hard`.
#[derive(Clone, Copy, Debug)]
pub struct Waits {
    pub create: Duration,
    pub create_hard: Duration,
    /// Any other call: as long as a CLI call may take.
    pub call: Duration,
    /// Between a paste and each try of its Enter.
    pub enter: [Duration; 3],
    /// After a connect that failed, before the next try: doubling to 30 s.
    pub backoff: Duration,
    /// A whole screen's read, in parts.
    pub capture: Duration,
    /// A connect: rex-rs's handshake, `server.status` and `attach_all`.
    pub connect: Duration,
    /// How long a call waits for a connect another call started, before it
    /// fails.
    pub join: Duration,
}

impl Default for Waits {
    fn default() -> Self {
        Waits {
            create: Duration::from_secs(30),
            create_hard: Duration::from_secs(300),
            call: Duration::from_secs(30),
            enter: [Duration::from_millis(150), Duration::from_millis(300), Duration::from_millis(600)],
            backoff: Duration::from_secs(1),
            capture: Duration::from_secs(60),
            connect: Duration::from_secs(20),
            join: Duration::from_secs(2),
        }
    }
}

/// Reconnects in a row that fail before `auto` falls back to the CLI.
pub const FALLBACK_AFTER: u32 = 3;

struct Choice {
    setting: RexSetting,
    decided: bool,
    /// Setting generation that `decided`/`api`/`why` reflects.
    chosen_gen: u64,
    /// Latest setting generation requested by `set_setting`.
    wanted_gen: u64,
    api: bool,
    why: String,
    /// The `instance_id` the choice was made at: a new one, under `auto`
    /// on the CLI, makes it again.
    at_boot: String,
}

#[derive(Clone)]
pub struct RexAdapter(Arc<RexAdapterInner>);

struct RexAdapterInner {
    cli: Rex,
    api: ApiRex,
    ids: Arc<Mutex<RexIds>>,
    choice: Mutex<Choice>,
    choosing: tokio::sync::Mutex<()>,
    /// Bumped by each switch between backends.
    switches: tokio::sync::watch::Sender<u64>,
}

impl fmt::Debug for RexAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let u = self.in_use();
        f.debug_struct("RexAdapter").field("setting", &self.setting()).field("backend", &u.backend).field("why", &u.why).finish()
    }
}

pub struct CreateReq<'a> {
    pub session_label: &'a str, // `wheelhouse`, Review's, Build's
    /// That session's id as the hub's mirror last read it, if it has one.
    pub session: Option<&'a str>,
    pub label: &'a str, // the pane's name
    pub cwd: &'a str,
    pub argv: &'a [String], // the wrapper's: `wh __activate --correlation …`
    pub place: &'a Place,
    /// `Place::Beside`'s anchor, as a block the worker resolved from its binding.
    pub anchor: Option<&'a str>,
    pub idempotency_key: Option<&'a str>, // `wh-<binding>-<spawn>`; the CLI backend ignores it
}

/// How typing went: the outcomes `runtime::pasted` already tells apart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Typed {
    Sent,
    NotSent(String),
    Maybe(String), // MaybeTyped or PastedNoEnter
}

/// A pane's foreground process, read now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Foreground {
    pub name: String,
    pub pid: Option<u32>,
}

/// The local server's address for the Api backend: `WH_REX_ENDPOINT` when
/// explicitly set (for scratch-server harnesses or benchmarks), else this
/// Mac's default local Rex socket (`Endpoint::default_socket`).
///
/// Matches CLI `Rex::command()`, which strips `REX_SERVER` so a hub or worker
/// started from an unrelated Rex pane never inherits a remote `REX_SERVER`
/// (such as a `wss://` endpoint that `rex-rs` without `tls` cannot dial).
/// A test reaches only a server it names (`with_endpoint`), never this.
fn local_endpoint_from(explicit: Option<&str>) -> std::result::Result<::rex::Endpoint, String> {
    if let Some(raw) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return ::rex::Endpoint::parse(raw).map_err(|e| e.to_string());
    }
    ::rex::Endpoint::default_socket().map(::rex::Endpoint::Unix).map_err(|e| e.to_string())
}

fn local_endpoint() -> std::result::Result<::rex::Endpoint, String> {
    if cfg!(test) {
        return Err("a test reaches Rex's API only at a server it names".into());
    }
    let explicit = std::env::var("WH_REX_ENDPOINT").ok();
    local_endpoint_from(explicit.as_deref())
}

#[cfg(test)]
static TEST_INSTALLED_ADAPTER: Mutex<Option<RexAdapter>> = Mutex::new(None);

/// Scoped test override for [`active_adapter`] so HTTP/runtime tests can route
/// local hub operations through a `MockRex`-backed `RexAdapter` without
/// touching the process-global `worker::INSTALLED` `OnceLock`.
#[cfg(test)]
pub(crate) struct TestAdapterGuard(Option<RexAdapter>);

#[cfg(test)]
impl TestAdapterGuard {
    pub(crate) fn install(adapter: RexAdapter) -> Self {
        let prev = TEST_INSTALLED_ADAPTER.lock().unwrap_or_else(|e| e.into_inner()).replace(adapter);
        TestAdapterGuard(prev)
    }
}

#[cfg(test)]
impl Drop for TestAdapterGuard {
    fn drop(&mut self) {
        *TEST_INSTALLED_ADAPTER.lock().unwrap_or_else(|e| e.into_inner()) = self.0.take();
    }
}

/// The active local `RexAdapter` for hub operations (`runtime::for_id`,
/// `server::terminal_input`, `server::terminal_stream`): the installed worker's
/// adapter, or in tests an optional scoped override.
pub(crate) fn active_adapter() -> Option<RexAdapter> {
    #[cfg(test)]
    {
        let override_adapter = TEST_INSTALLED_ADAPTER.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(a) = override_adapter {
            return Some(a);
        }
    }
    super::installed().map(|w| w.rex.clone())
}

fn wh_rex_set() -> bool {
    std::env::var_os("WH_REX").is_some_and(|v| !v.is_empty())
}

impl RexAdapter {
    /// The local Rex, as `execution.rex` asks. Nothing is read or connected
    /// until first use.
    pub fn open(setting: RexSetting) -> RexAdapter {
        Self::build(setting, local_endpoint(), Waits::default())
    }

    /// As `open`, with the Api backend on `endpoint` (a scratch server, or
    /// `rex::testing::MockServer`).
    pub fn with_endpoint(setting: RexSetting, endpoint: ::rex::Endpoint) -> RexAdapter {
        Self::build(setting, Ok(endpoint), Waits::default())
    }

    #[cfg(test)]
    pub(crate) fn with_waits(setting: RexSetting, endpoint: ::rex::Endpoint, waits: Waits) -> RexAdapter {
        Self::build(setting, Ok(endpoint), waits)
    }

    fn build(setting: RexSetting, endpoint: std::result::Result<::rex::Endpoint, String>, waits: Waits) -> RexAdapter {
        let ids = Arc::new(Mutex::new(RexIds::default()));
        RexAdapter(Arc::new(RexAdapterInner {
            cli: Rex::default(),
            api: ApiRex::new(endpoint, ids.clone(), waits),
            ids,
            choice: Mutex::new(Choice { setting, decided: false, chosen_gen: 0, wanted_gen: 0, api: false, why: "not chosen yet".into(), at_boot: String::new() }),
            choosing: tokio::sync::Mutex::new(()),
            switches: tokio::sync::watch::Sender::new(0),
        }))
    }

    pub fn setting(&self) -> RexSetting {
        self.choice(|c| c.setting)
    }

    /// Whether a live `set_setting` change is awaiting async re-evaluation.
    pub(crate) fn needs_rechoose(&self) -> bool {
        self.choice(|c| c.decided && c.chosen_gen != c.wanted_gen)
    }

    /// Update the desired Rex backend live (`config.v1` / `settings.json` hot
    /// reload). Keeps the previous decision intact until re-evaluation settles
    /// (so `in_use()` never transiently misreports `cli`), switches immediately
    /// to CLI when no I/O is needed, and triggers an off-lock `choose()` task
    /// when probing/connecting Rex's API so active followers (`follow_on`,
    /// `follow_mirror`) and worker links (`until_switched_from`) switch promptly.
    pub fn set_setting(&self, next: RexSetting) {
        enum Action {
            None,
            ImmediateCli { log_why: Option<String>, switched: bool },
            SpawnChoose,
        }
        let at = self.ids().boot;
        let action = self.choice(|c| {
            if c.setting == next {
                return Action::None;
            }
            c.setting = next;
            c.wanted_gen += 1;
            if !c.decided {
                // Pre-first-use (e.g. `worker::boot`): stay lazy until first use.
                return Action::None;
            }
            let immediate_cli = match next {
                RexSetting::Cli => Some("cli: execution.rex is cli".to_string()),
                RexSetting::Auto if wh_rex_set() => Some("cli: WH_REX set".to_string()),
                _ => None,
            };
            if let Some(why) = immediate_cli {
                let was = c.api;
                let log_why = (c.why != why).then(|| why.clone());
                c.api = false;
                c.why = why;
                c.chosen_gen = c.wanted_gen;
                c.at_boot = at;
                return Action::ImmediateCli { log_why, switched: was };
            }
            Action::SpawnChoose
        });
        match action {
            Action::None => {}
            Action::ImmediateCli { log_why, switched } => {
                if let Some(why) = log_why {
                    say!("worker: Rex's backend is {why}");
                }
                if switched {
                    self.0.api.disconnect();
                    self.0.switches.send_modify(|n| *n += 1);
                }
            }
            Action::SpawnChoose => {
                if let Ok(rt) = tokio::runtime::Handle::try_current() {
                    let me = self.clone();
                    rt.spawn(async move {
                        me.choose().await;
                    });
                }
            }
        }
    }

    fn choice<R>(&self, f: impl FnOnce(&mut Choice) -> R) -> R {
        f(&mut self.0.choice.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn on_api(&self) -> bool {
        self.choice(|c| c.decided && c.api)
    }

    /// The backend in use now. Before the first choice, Cli.
    pub fn backend(&self) -> RexBackend {
        if self.on_api() { RexBackend::Api(self.0.api.clone()) } else { RexBackend::Cli(self.0.cli.clone()) }
    }

    /// Which backend is in use and why, for `wh worker status`.
    pub fn in_use(&self) -> InUse {
        let (api, why) = self.choice(|c| (c.decided && c.api, c.why.clone()));
        if !api {
            return InUse { backend: "cli", why: if why.starts_with("cli") { why } else { format!("cli: {why}") } };
        }
        match self.0.api.last_error() {
            Some(e) if self.0.api.current().is_none() => InUse { backend: "api", why: format!("api: not connected ({e})") },
            _ => InUse { backend: "api", why },
        }
    }

    /// Each switch between backends bumps this. A link waits on it to
    /// register again ([`RexAdapter::until_switched`]).
    pub fn switches(&self) -> tokio::sync::watch::Receiver<u64> {
        self.0.switches.subscribe()
    }

    /// How many switches there have been. Taken before what a switch would
    /// change is read (the backend, the capability), it's what
    /// [`RexAdapter::until_switched_from`] waits from.
    pub fn switch_count(&self) -> u64 {
        *self.0.switches.borrow()
    }

    /// `f`, until it ends or the backend switches. A switch is an
    /// error, so a link's supervisor registers again with the new
    /// `RuntimeCap`: one line where each link is pumped
    /// (`control::embedded::run` and `worker::remote::link_loop`). It counts
    /// from now, before `f` first runs: a pump's register reads the
    /// capability after it.
    pub async fn until_switched<T>(&self, f: impl std::future::Future<Output = Result<T>>) -> Result<T> {
        self.until_switched_from(self.switch_count(), f).await
    }

    /// As `until_switched`, counting from `seen` (a `switch_count` taken
    /// earlier): a switch since then ends it at once.
    pub async fn until_switched_from<T>(&self, seen: u64, f: impl std::future::Future<Output = Result<T>>) -> Result<T> {
        let mut rx = self.switches();
        if *rx.borrow_and_update() != seen {
            return Err(anyhow!("Rex's backend changed (now {})", self.in_use().why));
        }
        tokio::select! {
            r = f => r,
            _ = rx.changed() => Err(anyhow!("Rex's backend changed (now {})", self.in_use().why)),
        }
    }

    /// Note the choice, bumping `switches` when it moves between the
    /// backends' idempotency (a first choice of Cli is no switch: the
    /// worker said `none` before it too).
    #[cfg(test)]
    fn set(&self, api: bool, why: String) {
        self.set_for_gen(None, api, why);
    }

    fn set_for_gen(&self, target_gen: Option<u64>, api: bool, why: String) {
        let at = self.ids().boot;
        let outcome = self.choice(|c| {
            if let Some(target) = target_gen
                && c.wanted_gen != target
            {
                return None;
            }
            let was = c.decided && c.api;
            let new = !c.decided || c.why != why;
            c.decided = true;
            c.chosen_gen = c.wanted_gen;
            c.api = api;
            c.why = why.clone();
            c.at_boot = at;
            Some((was != api, new))
        });
        let Some((switched, new)) = outcome else { return };
        if new {
            say!("worker: Rex's backend is {why}");
        }
        if !api && switched {
            self.0.api.disconnect();
        }
        if switched {
            self.0.switches.send_modify(|n| *n += 1);
        }
    }

    fn pending_choice(&self) -> Option<(RexSetting, u64)> {
        self.choice(|c| (!c.decided || c.chosen_gen != c.wanted_gen).then_some((c.setting, c.wanted_gen)))
    }

    /// Make the choice now if it isn't made yet, or re-evaluate after a live
    /// `set_setting` change.
    pub async fn choose(&self) {
        if self.pending_choice().is_none() {
            return;
        }
        let _one = self.0.choosing.lock().await;
        while let Some((setting, epoch)) = self.pending_choice() {
            self.decide_one(setting, epoch).await;
        }
    }

    async fn decide_one(&self, setting: RexSetting, target_gen: u64) {
        let (api, why) = match setting {
            RexSetting::Cli => (false, "cli: execution.rex is cli".to_string()),
            RexSetting::Auto if wh_rex_set() => (false, "cli: WH_REX set".to_string()),
            RexSetting::Auto => match self.0.api.connect(true).await {
                Ok(_) => (true, "api".to_string()),
                Err(e) if no_common_revision(&e) => (false, "cli: no common revision".to_string()),
                Err(e) => (false, format!("cli: Rex's API didn't answer ({e:#})")),
            },
            // No fallback: a Rex that doesn't answer is the worker's fault,
            // shown by `in_use`.
            RexSetting::Api => {
                if let Err(e) = self.0.api.connect(true).await {
                    say!("worker: Rex's API didn't answer, and execution.rex is api: {e:#}");
                }
                (true, "api".to_string())
            }
        };
        self.set_for_gen(Some(target_gen), api, why);
    }

    /// Under `auto` on the CLI with no stand-in, try Rex's API again now.
    /// The local follower calls it each minute while the `rex` CLI isn't
    /// installed: no `server.status` read can then show it a Rex that came
    /// up since the worker booted.
    pub async fn try_api_again(&self) {
        if self.setting() != RexSetting::Auto || wh_rex_set() || self.on_api() {
            return;
        }
        let _one = self.0.choosing.lock().await;
        let target = self.choice(|c| (c.setting == RexSetting::Auto && !wh_rex_set() && !(c.decided && c.api)).then_some((c.setting, c.wanted_gen)));
        if let Some((setting, epoch)) = target {
            self.decide_one(setting, epoch).await;
        }
    }

    /// The Api backend's connection, for a call or the local follower:
    /// `None` while the backend is Cli. A connection that's gone
    /// is made again, at most once per backoff (1 s, doubling to 30 s);
    /// under `auto`, the third reconnect in a row that fails falls back to
    /// the CLI until Rex restarts or the worker boots.
    pub async fn api_client(&self) -> Result<Option<::rex::Client>> {
        Ok(self.api_client_with_gen().await?.map(|(_, c)| c))
    }

    async fn api_client_with_gen(&self) -> Result<Option<(u64, ::rex::Client)>> {
        self.choose().await;
        if !self.on_api() {
            return Ok(None);
        }
        match self.0.api.connected_with_gen().await {
            Ok(pair) => Ok(Some(pair)),
            Err(e) if self.setting() == RexSetting::Auto && self.0.api.failures() >= FALLBACK_AFTER => {
                say!("worker: Rex's API is gone ({e:#})");
                self.set_for_gen(None, false, format!("cli: fell back after {FALLBACK_AFTER} failed reconnects"));
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// Acquire a refcounted `session.attach` guard for `session` when API mode
    /// is active (`Ok(None)` in CLI mode). Reusable by local Ghostty streams
    /// and remote Fleet v2 terminal streaming (S-167).
    pub async fn attach_session(&self, session: &str) -> Result<Option<SessionAttachGuard>> {
        let Some((conn_gen, client)) = self.api_client_with_gen().await? else {
            return Ok(None);
        };
        self.0.api.attach_session_on(conn_gen, client, session).await.map(Some)
    }

    /// Open a live `rex.data.terminal.v1` stream for `(session, block)` when
    /// API mode is active (`Ok(None)` in CLI mode), automatically managing
    /// refcounted `session.attach` before `data.connect` and `session.detach`
    /// when the last stream on that session closes.
    pub async fn terminal_stream(&self, session: &str, block: &str) -> Result<Option<LiveTerminalStream>> {
        let Some((conn_gen, client)) = self.api_client_with_gen().await? else {
            return Ok(None);
        };
        self.0.api.terminal_stream_on(conn_gen, client, session, block).await.map(Some)
    }

    /// Write raw PTY input bytes via `com.superlogical.terminal.write` when
    /// API mode is active (`Ok(None)` in CLI mode).
    pub async fn terminal_write(&self, session: &str, block: &str, data: &str) -> Result<Option<u64>> {
        let Some(client) = self.api_client().await? else {
            return Ok(None);
        };
        let term = ::rex::Terminal::new(client, ::rex::BlockRef::new(session, block));
        let n = within(self.0.api.0.waits.call, term.write(data)).await.map_err(anyhow::Error::new).context("rex-rs com.superlogical.terminal.write")?;
        Ok(Some(n))
    }

    /// Query the terminal's current `(cols, rows)` via `com.superlogical.terminal.size`
    /// when API mode is active (`Ok(None)` in CLI mode).
    pub async fn terminal_size(&self, session: &str, block: &str) -> Result<Option<(u32, u32)>> {
        let Some(client) = self.api_client().await? else {
            return Ok(None);
        };
        let out = within(self.0.api.0.waits.call, client.call_block(&::rex::BlockRef::new(session, block), ::rex::api::terminal::Size {}))
            .await
            .map_err(anyhow::Error::new)
            .context("rex-rs com.superlogical.terminal.size")?;
        let cols = u32::try_from(out.columns).unwrap_or(80).clamp(MIN_TERMINAL_COLS, MAX_TERMINAL_COLS);
        let rows = u32::try_from(out.rows).unwrap_or(24).clamp(MIN_TERMINAL_ROWS, MAX_TERMINAL_ROWS);
        Ok(Some((cols, rows)))
    }

    pub fn ids(&self) -> RexIds {
        self.0.ids.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Read `server.status` again: on each connection for the Api backend,
    /// whenever the hub's follower reconnects for the Cli backend.
    /// The ids before, when they changed: a new `instance_id` is a Rex
    /// restart or restore, and re-runs recovery. Under `auto` on the CLI, a
    /// new `instance_id` makes the backend's choice again.
    pub async fn refresh(&self) -> Result<Option<RexIds>> {
        self.choose().await;
        let now = match self.api_client().await? {
            Some(c) => status_ids(&c, self.0.api.0.waits.call).await?,
            None => {
                let v = self.0.cli.api(None, "server.status", &json!({})).await.context("reading Rex's server.status")?;
                RexIds { instance: v["host_id"].as_str().unwrap_or_default().to_string(), boot: v["instance_id"].as_str().unwrap_or_default().to_string() }
            }
        };
        let before = std::mem::replace(&mut *self.0.ids.lock().unwrap_or_else(|e| e.into_inner()), now.clone());
        let again = self.choice(|c| choose_again(c.setting, wh_rex_set(), c.decided && c.api, &c.at_boot, &now.boot));
        if again {
            let _one = self.0.choosing.lock().await;
            let target = self.choice(|c| choose_again(c.setting, wh_rex_set(), c.decided && c.api, &c.at_boot, &now.boot).then_some((c.setting, c.wanted_gen)));
            if let Some((setting, epoch)) = target {
                self.decide_one(setting, epoch).await;
            }
        }
        Ok((before != now).then_some(before))
    }

    pub fn capability(&self) -> RuntimeCap {
        let ids = self.ids();
        RuntimeCap {
            kind: RuntimeKind::Rex,
            version: String::new(),
            instance: ids.instance,
            boot: ids.boot,
            // Rex's key, only once the creates carry it.
            create_idempotency: create_idempotency(self.on_api(), KEYS_WIRED),
            coverage: true,
            input: InputCaps { readiness: true, paste: true, keys: true, answers: vec![AgentApp::ClaudeCode, AgentApp::Agy, AgentApp::Codex] },
        }
    }

    /// Which panes another launch holds, for the look after a lost create
    /// reply (the worker's partition). Unset, it's the installed worker's.
    pub fn set_held(&self, held: Held) {
        *self.0.api.0.held.lock().unwrap_or_else(|e| e.into_inner()) = Some(held);
    }

    /// The idempotency key a create of `binding`'s spawn `spawn` sends:
    /// `wh-<binding id>-<spawn>`, on the Api backend; the CLI has none. The
    /// worker journals it with the launch's intent, before the call, and a
    /// new spawn has a new one.
    pub fn create_key(&self, binding: crate::execution::ids::BindingId, spawn: u32) -> Option<String> {
        self.on_api().then(|| format!("wh-{binding}-{spawn}"))
    }

    /// The session with this label in the local Rex, if there is one.
    async fn session(&self, label: &str) -> Result<Option<String>> {
        let list = self.0.cli.session_list().await?;
        Ok(session_labeled(&list, label).into_iter().next())
    }

    /// Open the wrapper in a new pane: M0's three outcomes.
    /// A failure to find the session is a definite "not created": the
    /// create call was never made. Renaming is cosmetic, off the create's way.
    ///
    /// The session the mirror knows is used as it is, with no session list
    /// first: a list costs a Rex call on every start (P01). A session
    /// closed since it was read makes Rex refuse the create, which is a
    /// definite no, so then the list is read and the create made once more.
    pub async fn create(&self, req: &CreateReq<'_>) -> CreateOutcome {
        match self.api_client().await {
            Ok(Some(c)) => return self.0.api.create(&c, req).await,
            Ok(None) => {}
            Err(e) => return CreateOutcome::NotCreated { why: format!("Rex's API isn't reachable, so nothing was sent: {e:#}") },
        }
        if let Some(sid) = req.session {
            match self.create_in(Some(sid.to_string()), req).await {
                CreateOutcome::NotCreated { .. } => {}
                made => return made,
            }
        }
        let session = match self.session(req.session_label).await {
            Ok(s) => s,
            Err(e) => return CreateOutcome::NotCreated { why: format!("{e:#}") },
        };
        self.create_in(session, req).await
    }

    /// The create, in `session` (or in a new session with the label).
    async fn create_in(&self, session: Option<String>, req: &CreateReq<'_>) -> CreateOutcome {
        let rex = &self.0.cli;
        let made = match (&session, req.place, req.anchor) {
            (Some(sid), Place::Beside { dir, .. }, Some(anchor)) => rex.run_in(sid, req.label, req.cwd, req.argv, Some((dir.as_str(), anchor))).await,
            (Some(sid), _, _) => rex.run_in(sid, req.label, req.cwd, req.argv, None).await,
            (None, _, _) => {
                let argv: Vec<&str> = req.argv.iter().map(String::as_str).collect();
                rex.start(None, req.session_label, req.label, req.cwd, &argv).await
            }
        };
        match made {
            Ok(c) => CreateOutcome::Created { session: c.session_id, window: c.window_id, block: c.block_id },
            Err(e) if crate::runtime::maybe_created(&e) => CreateOutcome::Unknown { why: crate::runtime::redact_secrets(&format!("{e:#}")) },
            Err(e) => CreateOutcome::NotCreated { why: crate::runtime::redact_secrets(&format!("{e:#}")) },
        }
    }

    /// The Api backend's connection for a call, or the CLI's (`None`).
    async fn via(&self) -> Result<Option<::rex::Client>> {
        self.api_client().await
    }

    pub async fn records(&self, session: &str, block: &str) -> Result<Vec<Record>> {
        match self.via().await? {
            Some(c) => Ok(records_of(&api_block(&c, session, block, "program_status", json!({})).await?)),
            None => self.0.cli.records(session, block).await,
        }
    }

    /// The pane's foreground process, read now (`com.superlogical.terminal.process`).
    pub async fn foreground(&self, session: &str, block: &str) -> Result<Option<Foreground>> {
        let v = match self.via().await? {
            Some(c) => api_block(&c, session, block, "process", json!({})).await?,
            None => self.0.cli.block_call(session, block, "process", &json!({})).await?,
        };
        let fg = &v["foreground"];
        Ok(fg["name"].as_str().map(|name| Foreground { name: name.to_string(), pid: fg["pid"].as_u64().and_then(|p| u32::try_from(p).ok()) }))
    }

    /// The last `lines` lines of the pane's screen and scrollback, as text.
    pub async fn capture(&self, session: &str, block: &str, lines: usize) -> Result<String> {
        match self.via().await? {
            // Through rex-rs's `Terminal::format`: in replies of at most
            // `max_bytes`, the rest by `blob_read`, since Rex refuses a
            // reply past its 1 MiB message cap (`too_large`) and a
            // long-lived pane's scrollback is larger.
            Some(c) => {
                let term = ::rex::Terminal::new(c, ::rex::BlockRef::new(session, block));
                let params = ::rex::api::terminal::Format { format: Some("text".into()), trim: Some(true), ..Default::default() };
                let text = within(self.0.api.0.waits.capture, term.format(params)).await.map_err(anyhow::Error::new).context("rex-rs com.superlogical.terminal.format")?;
                let all: Vec<&str> = text.trim_end_matches('\n').lines().collect();
                Ok(all[all.len().saturating_sub(lines)..].join("\n"))
            }
            None => self.0.cli.capture(session, block, lines).await,
        }
    }

    /// The last `lines` lines of the pane's screen and scrollback, preserving
    /// ANSI VT sequences (`format: "vt"`).
    pub async fn capture_vt(&self, session: &str, block: &str, lines: usize) -> Result<String> {
        match self.via().await? {
            Some(c) => {
                let term = ::rex::Terminal::new(c, ::rex::BlockRef::new(session, block));
                let params = ::rex::api::terminal::Format { format: Some("vt".into()), trim: Some(true), ..Default::default() };
                let vt = within(self.0.api.0.waits.capture, term.format(params)).await.map_err(anyhow::Error::new).context("rex-rs com.superlogical.terminal.format (vt)")?;
                let all: Vec<&str> = vt.trim_end_matches('\n').lines().collect();
                Ok(all[all.len().saturating_sub(lines)..].join("\n"))
            }
            None => self.0.cli.capture_vt(session, block, lines).await,
        }
    }

    /// The program status and the screen, classified.
    pub async fn readiness(&self, session: &str, block: &str, app: AgentApp) -> (InputReadiness, Vec<String>) {
        let records = self.records(session, block).await.unwrap_or_default();
        let state = records.iter().find(|r| r.is_root()).map(|r| r.state.clone());
        let lines: Vec<String> = match app {
            AgentApp::ClaudeCode => self.capture(session, block, 30).await.map(|s| s.lines().map(str::to_string).collect()).unwrap_or_default(),
            _ => vec![],
        };
        if records.is_empty() && lines.is_empty() {
            return (InputReadiness::Unknown, lines);
        }
        (super::readiness::readiness(app, &lines, state.as_deref()), lines)
    }

    /// Bracketed paste into a pane (without pressing Enter).
    pub async fn paste(&self, session: &str, block: &str, text: &str) -> Result<()> {
        match self.via().await? {
            Some(c) => self.0.api.paste_only(&c, session, block, text).await,
            None => self.0.cli.paste(session, block, text).await,
        }
    }

    /// Paste and press Enter, expecting the caller already holds `Typing::wait(block)`.
    /// Preserves typed `MaybeTyped` and `PastedNoEnter` errors for `runtime::pasted`.
    pub async fn submit_unlocked(&self, session: &str, block: &str, text: &str) -> Result<()> {
        match self.via().await? {
            Some(c) => self.0.api.paste_and_enter_result(&c, session, block, text).await,
            None => self.0.cli.submit(session, block, text).await,
        }
    }

    /// Paste `text` and press Enter, as `runtime::Runtime::submit_checked`
    /// does with `check: true`: one text per pane at a time, only into an
    /// agent between turns, never typed twice.
    pub async fn type_text(&self, session: &str, block: &str, text: &str) -> Typed {
        match self.via().await {
            Ok(Some(c)) => self.0.api.type_text(&c, session, block, text).await,
            Ok(None) => {
                let rt = crate::runtime::Runtime::Rex(self.0.cli.clone());
                match rt.submit_checked(session, block, text, true).await {
                    Ok(()) => Typed::Sent,
                    Err(e) if crate::runtime::pasted(&e) => Typed::Maybe(format!("{e:#}")),
                    Err(e) => Typed::NotSent(format!("{e:#}")),
                }
            }
            Err(e) => Typed::NotSent(format!("Rex's API isn't reachable, so nothing was typed: {e:#}")),
        }
    }

    /// Type `text` into a dialog the agent is waiting on (its question picker's
    /// "Type something" box), then press Enter: skips the `between_turns` check
    /// because the agent is blocked on a question by design.
    pub async fn type_into_dialog(&self, session: &str, block: &str, text: &str) -> Result<()> {
        match self.via().await? {
            Some(c) => {
                let _typing = crate::runtime::Typing::wait(block).await?;
                self.0.api.paste_and_enter_result(&c, session, block, text).await
            }
            None => crate::runtime::Runtime::Rex(self.0.cli.clone()).type_into_dialog(session, block, text).await,
        }
    }

    /// Paste `text` into a working agent mid-turn (`runtime::can_steer`),
    /// pressing Alt+M for Antigravity once queued.
    pub async fn steer_text(&self, session: &str, block: &str, text: &str) -> Typed {
        match self.via().await {
            Ok(Some(c)) => {
                let _typing = match crate::runtime::Typing::wait(block).await {
                    Ok(t) => t,
                    Err(e) => return Typed::NotSent(format!("{e:#}")),
                };
                let records = match api_block(&c, session, block, "program_status", json!({})).await.map(|v| records_of(&v)) {
                    Ok(r) => r,
                    Err(e) => return Typed::NotSent(format!("{e:#}")),
                };
                if let Err(e) = crate::runtime::can_steer(&records) {
                    return Typed::NotSent(format!("{e:#}"));
                }
                let typed = self.0.api.paste_and_enter_unlocked(&c, session, block, text).await;
                if matches!(typed, Typed::Sent) && crate::runtime::is_agy(&records) {
                    self.agy_send_now(session, block).await;
                }
                typed
            }
            Ok(None) => {
                let rt = crate::runtime::Runtime::Rex(self.0.cli.clone());
                match rt.steer(session, block, text).await {
                    Ok(()) => Typed::Sent,
                    Err(e) if crate::runtime::pasted(&e) => Typed::Maybe(format!("{e:#}")),
                    Err(e) => Typed::NotSent(format!("{e:#}")),
                }
            }
            Err(e) => Typed::NotSent(format!("Rex's API isn't reachable, so nothing was typed: {e:#}")),
        }
    }

    /// Antigravity mid-turn send-now (`alt+m`), matching `runtime::Runtime::agy_send_now`.
    async fn agy_send_now(&self, session: &str, block: &str) {
        for wait in [100, 200, 300, 400, 500] {
            tokio::time::sleep(Duration::from_millis(wait)).await;
            let Ok(screen) = self.capture(session, block, 40).await else { continue };
            if !crate::runtime::agy_queued(&screen) {
                continue;
            }
            let working = self
                .records(session, block)
                .await
                .is_ok_and(|r| crate::runtime::can_steer(&r).is_ok() && r.iter().find(|r| r.is_root()).is_some_and(|r| matches!(r.state.as_str(), "working" | "starting")));
            if !working {
                say!("{block}: Antigravity stopped working or is asking something; the message stays queued for its turn's end");
            } else if let Err(e) = self.keys(session, block, &["alt+m"]).await {
                say!("{block}: the message is queued for the turn's end; Alt+M didn't go in: {e:#}");
            }
            return;
        }
    }

    /// Bring `block` to the front in Rex (API `session.focus_block` + best-effort
    /// `session.select`, or CLI `rex focus`).
    pub async fn focus(&self, session: &str, block: &str, window: Option<&str>) -> Result<()> {
        match self.via().await? {
            Some(c) => {
                api_call(&c, "session.focus_block", json!({ "session_id": session, "block_id": block })).await?;
                let mut args = json!({ "session_id": session });
                if let Some(w) = window {
                    args["window_id"] = json!(w);
                }
                let _ = api_call(&c, "client.perform", json!({ "action": "session.select", "args": args })).await;
                Ok(())
            }
            None => self.0.cli.focus(session, block, window).await,
        }
    }

    /// Press keys in a pane, by the names `rex send-key` takes.
    pub async fn keys(&self, session: &str, block: &str, keys: &[&str]) -> Result<()> {
        match self.via().await? {
            // Rex's key events, a press then a release, as `rex send-key`
            // sends them: a program in the kitty keyboard protocol reads
            // what the CLI would give it.
            Some(c) => {
                // Every name is known before anything is pressed.
                let events: Vec<KeyEvent> = keys.iter().map(|k| key_event(k).with_context(|| format!("no key named {k}"))).collect::<Result<_>>()?;
                for k in events {
                    press(&c, session, block, k).await?;
                }
                Ok(())
            }
            None => self.0.cli.send_keys(session, block, keys).await,
        }
    }

    /// Cosmetic: never fails a launch.
    pub async fn rename(&self, session: &str, block: &str, name: &str) -> Result<()> {
        match self.via().await? {
            Some(c) => api_call(&c, "session.set_block_label", json!({ "session_id": session, "block_id": block, "label": name })).await.map(|_| ()),
            None => self.0.cli.rename_block(session, block, name).await,
        }
    }

    pub async fn close(&self, session: &str, block: &str) -> Result<()> {
        match self.via().await? {
            Some(c) => api_call(&c, "block.close", json!({ "session_id": session, "block_id": block })).await.map(|_| ()),
            None => self.0.cli.close_block(session, block).await,
        }
    }
}

/// Whether a read of `server.status` makes the backend's choice again:
/// under `auto`, with no stand-in, on the CLI, when Rex's
/// `instance_id` is new since the choice (a restart, or a Rex that wasn't
/// up when the worker booted).
fn choose_again(setting: RexSetting, wh_rex: bool, on_api: bool, chosen_at: &str, now: &str) -> bool {
    setting == RexSetting::Auto && !wh_rex && !on_api && !now.is_empty() && chosen_at != now
}

/// A key as Rex's key event names it: its physical key, modifiers, the text
/// it types and the code point it types unshifted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct KeyEvent {
    key: &'static str,
    mods: &'static str,
    text: &'static str,
    codepoint: u32,
}

/// The key event for a key named as `rex send-key` takes it, with the
/// fields it sends (seen on a scratch Rex: the same bytes reach a program
/// with the kitty keyboard protocol off, in mode 1 and in mode 31). Supports
/// plain keys, digits, lowercase letters (`y`, `n`, …), and `ctrl+<letter>` /
/// `alt+<letter>` (for `picker`'s `ctrl+e`, terminal controls, and
/// Antigravity's `alt+m`).
fn key_event(name: &str) -> Option<KeyEvent> {
    const DIGITS: [&str; 10] = ["digit_0", "digit_1", "digit_2", "digit_3", "digit_4", "digit_5", "digit_6", "digit_7", "digit_8", "digit_9"];
    const TEXT: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
    const LETTERS: [&str; 26] = [
        "key_a", "key_b", "key_c", "key_d", "key_e", "key_f", "key_g", "key_h", "key_i", "key_j", "key_k", "key_l", "key_m", "key_n", "key_o", "key_p", "key_q", "key_r", "key_s",
        "key_t", "key_u", "key_v", "key_w", "key_x", "key_y", "key_z",
    ];
    const LETTER_TEXT: [&str; 26] = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p", "q", "r", "s", "t", "u", "v", "w", "x", "y", "z"];
    let k = |key, mods, text, codepoint| Some(KeyEvent { key, mods, text, codepoint });
    if let Some(rest) = name.strip_prefix("ctrl+")
        && rest.len() == 1
        && rest.as_bytes()[0].is_ascii_lowercase()
    {
        let b = rest.as_bytes()[0];
        return k(LETTERS[usize::from(b - b'a')], "ctrl", "", u32::from(b));
    }
    if let Some(rest) = name.strip_prefix("alt+")
        && rest.len() == 1
        && rest.as_bytes()[0].is_ascii_lowercase()
    {
        let b = rest.as_bytes()[0];
        return k(LETTERS[usize::from(b - b'a')], "alt", "", u32::from(b));
    }
    match name {
        "enter" | "return" => k("enter", "", "\r", 13),
        "escape" | "esc" => k("escape", "", "", 27),
        "tab" => k("tab", "", "\t", 9),
        "shift+tab" => k("tab", "shift", "", 9),
        "backspace" => k("backspace", "", "", 127),
        "space" => k("space", "", " ", 32),
        "up" => k("arrow_up", "", "", 0),
        "down" => k("arrow_down", "", "", 0),
        "right" => k("arrow_right", "", "", 0),
        "left" => k("arrow_left", "", "", 0),
        d if d.len() == 1 && d.as_bytes()[0].is_ascii_digit() => {
            let i = usize::from(d.as_bytes()[0] - b'0');
            k(DIGITS[i], "", TEXT[i], u32::from(d.as_bytes()[0]))
        }
        l if l.len() == 1 && l.as_bytes()[0].is_ascii_lowercase() => {
            let i = usize::from(l.as_bytes()[0] - b'a');
            k(LETTERS[i], "", LETTER_TEXT[i], u32::from(l.as_bytes()[0]))
        }
        _ => None,
    }
}

/// Press `k` in a pane, then release it, as `rex send-key` does. Once the
/// press went in, the key is pressed: a release that fails changes nothing.
async fn press(c: &::rex::Client, session: &str, block: &str, k: KeyEvent) -> Result<()> {
    let event = |action: &str, text: &str| {
        json!({ "session_id": session, "block_id": block, "event": { "type": "key", "payload": {
            "key": k.key, "mods": k.mods, "consumed_mods": "", "text": text, "unshifted_codepoint": k.codepoint, "composing": false, "action": action
        } } })
    };
    api_call(c, "block.event", event("press", k.text)).await?;
    if let Err(e) = api_call(c, "block.event", event("release", "")).await {
        say!("worker: {}'s release in {block} didn't go in ({e:#}); it was pressed", k.key);
    }
    Ok(())
}

/// Whether the worker's creates carry Rex's key. It turns true in the
/// change that makes `worker::commands` pass `create_key`'s key:
/// `RuntimeCap` claims `server_lifetime` only then, and a test holds the
/// two together.
pub const KEYS_WIRED: bool = true;

/// What `RuntimeCap.create_idempotency` says: Rex's key lasts as long as
/// its server, on the Api backend whose creates send one.
fn create_idempotency(on_api: bool, keys: bool) -> CreateIdempotency {
    if on_api && keys { CreateIdempotency::ServerLifetime } else { CreateIdempotency::None }
}

/// The ids of the sessions labeled `label` in a `session.list` answer.
fn session_labeled(list: &Value, label: &str) -> Vec<String> {
    list["sessions"].as_array().into_iter().flatten().filter(|s| s["label"].as_str() == Some(label)).filter_map(|s| s["session_id"].as_str().map(str::to_string)).collect()
}

/// The correlation in the wrapper's argv (`--correlation <hex>`).
fn correlation_of(argv: &[String]) -> Option<&str> {
    argv.windows(2).find(|w| w[0] == "--correlation").map(|w| w[1].as_str())
}

/// Whether connecting failed because Rex and rex-rs share no API revision.
fn no_common_revision(e: &anyhow::Error) -> bool {
    e.chain().any(|c| matches!(c.downcast_ref::<::rex::Error>(), Some(::rex::Error::NoCommonRevision(_))))
}

/// A rex-rs call, given up on after `wait`: rex-rs's own `Timeout`, which
/// says the server may still finish it.
async fn within<T>(wait: Duration, f: impl std::future::Future<Output = ::rex::Result<T>>) -> ::rex::Result<T> {
    tokio::time::timeout(wait, f).await.unwrap_or(Err(::rex::Error::Timeout(wait)))
}

/// `server.status`'s ids, read on `c`.
async fn status_ids(c: &::rex::Client, wait: Duration) -> Result<RexIds> {
    let v = within(wait, c.call_raw("server.status", Value::Null)).await.context("reading Rex's server.status")?.payload;
    Ok(RexIds { instance: v["host_id"].as_str().unwrap_or_default().to_string(), boot: v["instance_id"].as_str().unwrap_or_default().to_string() })
}

/// Whether the server refused a request: an error that says it made, or
/// typed, nothing. The same codes the CLI backend reads as a refusal
/// (`runtime::rex::rex_refused_create`); `timeout`, `internal` and codes
/// this build doesn't know may have come after the work was done.
fn refused(e: &::rex::Error) -> bool {
    use ::rex::ErrorCode as C;
    match e {
        ::rex::Error::Api { error, .. } => matches!(
            error.code,
            C::BadRequest
                | C::NotFound
                | C::MethodNotFound
                | C::SessionNotFound
                | C::Conflict
                | C::NotSupported
                | C::Refused
                | C::ClientUnavailable
                | C::TooLarge
                | C::RevisionTooLow
        ),
        // Turned down here, before anything went out.
        ::rex::Error::RequestTooLarge { .. } | ::rex::Error::Encode { .. } => true,
        _ => false,
    }
}

// ---- The Api backend --------------------------------------------------------------

/// rex-rs on the local server. Cheap to clone: every clone shares
/// one connection, a new one after each reconnect.
#[derive(Clone)]
pub struct ApiRex(Arc<ApiInner>);

/// Whether another launch holds a pane: the worker's partition (the look
/// after a lost create reply takes no pane it holds, as the sweep doesn't).
pub type Held = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// A connect's outcome, once it's done: its error said, and whether Rex
/// and rex-rs share no API revision (what `auto` falls back on).
type Connected = Option<std::result::Result<(), (String, bool)>>;

enum AttachKind {
    Shared { api: ApiRex, conn_gen: u64, block_slot: Option<(String, String)> },
    Dedicated,
}

/// Refcounted RAII guard holding `session.attach` for one Rex session on a
/// specific `rex-rs` control connection (or a dedicated ephemeral connection
/// when another live stream already holds the shared client's data slot on the
/// same block).
///
/// For shared guards, the first active guard for `(conn_gen, session_id)` sends
/// `session.attach`, concurrent guards share that attachment without duplicate
/// RPCs, and calling [`SessionAttachGuard::detach`] or dropping the last guard
/// sends `session.detach`. Shared between local Ghostty streams (S-166) and
/// remote Fleet v2 terminal streaming (S-167).
pub struct SessionAttachGuard {
    kind: AttachKind,
    client: ::rex::Client,
    session_id: String,
    owned_block: Option<String>,
    armed: bool,
}

impl SessionAttachGuard {
    /// The `rex-rs` client attached to [`Self::session_id`].
    pub fn client(&self) -> &::rex::Client {
        &self.client
    }

    /// The attached Rex session id.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Release this reference and await `session.detach` if it was the last
    /// active holder on this session (and close the control connection if this
    /// guard owns a dedicated stream client). If this guard claimed block
    /// ownership for Fit resizing, disown it first so Rex.app restores its size.
    pub async fn detach(mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let client = self.client.clone();
        let session_id = self.session_id.clone();
        if let Some(block) = self.owned_block.take() {
            disown_block_quiet(&client, &session_id, &block).await;
        }
        match &mut self.kind {
            AttachKind::Shared { api, conn_gen, block_slot } => {
                if let Some((s, b)) = block_slot.take() {
                    api.release_block_slot(*conn_gen, &s, &b);
                }
                api.release_session(*conn_gen, client, session_id).await;
            }
            AttachKind::Dedicated => {
                detach_and_close_dedicated(client, session_id).await;
            }
        }
    }
}

impl Drop for SessionAttachGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let client = self.client.clone();
        let session_id = self.session_id.clone();
        let owned = self.owned_block.take();
        match &mut self.kind {
            AttachKind::Shared { api, conn_gen, block_slot } => {
                let conn_gen = *conn_gen;
                if let Some((s, b)) = block_slot.take() {
                    api.release_block_slot(conn_gen, &s, &b);
                }
                let api = api.clone();
                if let Ok(rt) = tokio::runtime::Handle::try_current() {
                    rt.spawn(async move {
                        if let Some(block) = owned {
                            disown_block_quiet(&client, &session_id, &block).await;
                        }
                        api.release_session(conn_gen, client, session_id).await;
                    });
                }
            }
            AttachKind::Dedicated => {
                if let Ok(rt) = tokio::runtime::Handle::try_current() {
                    rt.spawn(async move {
                        if let Some(block) = owned {
                            disown_block_quiet(&client, &session_id, &block).await;
                        }
                        detach_and_close_dedicated(client, session_id).await;
                    });
                }
            }
        }
    }
}

async fn disown_block_quiet(client: &::rex::Client, session_id: &str, block_id: &str) {
    if !client.is_closed() {
        let _ = tokio::time::timeout(Duration::from_secs(3), client.call_raw("session.disown_block", json!({ "session_id": session_id, "block_ids": [block_id] }))).await;
    }
}

async fn detach_and_close_dedicated(client: ::rex::Client, session_id: String) {
    if !client.is_closed() {
        let _ = tokio::time::timeout(Duration::from_secs(5), client.call_raw("session.detach", json!({ "session_id": session_id }))).await;
        let _ = tokio::time::timeout(Duration::from_secs(1), client.close()).await;
    }
}

/// Minimum/maximum PTY dimensions accepted from browser Fit resize requests.
pub const MIN_TERMINAL_COLS: u32 = 20;
pub const MAX_TERMINAL_COLS: u32 = 1000;
pub const MIN_TERMINAL_ROWS: u32 = 4;
pub const MAX_TERMINAL_ROWS: u32 = 500;

/// Magic header Rex sends on `rex.data.terminal.v1` for native Ghostty binary
/// snapshots (which browser `ghostty-web` WASM cannot parse as VT escape bytes).
const GHOSTSNP_MAGIC: &[u8] = b"GHOSTSNP";

/// Decoded live VT stream event produced by [`LiveTerminalStream::next_vt_chunk`].
///
/// Unlike raw [`::rex::data::TerminalChunk`], binary `GHOSTSNP` initial
/// snapshots from Rex are automatically filtered out and replaced with clean
/// `com.superlogical.terminal.format(format="vt")` snapshots (emitted as
/// [`Self::Replace`]) so browser/remote VT emulators never ingest binary struct
/// dumps and receive cleanly reflowed scrollback across resizes.
#[derive(Debug, Clone)]
pub enum LiveTerminalEvent {
    Output(axum::body::Bytes),
    Replace(axum::body::Bytes),
    Resize(::rex::data::terminal::Resize),
    Theme(::rex::data::terminal::Theme),
    ChildExited { exit_code: i64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SnapPhase {
    Start,
    SkippingGhostSnap,
    Live,
}

/// A live `rex.data.terminal.v1` stream paired with its refcounted
/// [`SessionAttachGuard`]. Closing or dropping the stream automatically
/// disowns any claimed block ownership and releases the session attachment
/// when no other streams use that session.
pub struct LiveTerminalStream {
    stream: ::rex::data::TerminalStream,
    attach: SessionAttachGuard,
    block_id: String,
    call_wait: Duration,
    snap_phase: SnapPhase,
    initial_fit: Option<(u32, u32)>,
    needs_vt_snapshot: bool,
    prefix_buf: Vec<u8>,
    queued: std::collections::VecDeque<LiveTerminalEvent>,
}

impl LiveTerminalStream {
    fn new(stream: ::rex::data::TerminalStream, attach: SessionAttachGuard, block_id: String, call_wait: Duration) -> Self {
        Self {
            stream,
            attach,
            block_id,
            call_wait,
            snap_phase: SnapPhase::Start,
            initial_fit: None,
            needs_vt_snapshot: false,
            prefix_buf: Vec::new(),
            queued: std::collections::VecDeque::new(),
        }
    }

    /// Next raw terminal chunk (`Output`, `Resize`, `Theme`, `ChildExited`), or
    /// `None` once the stream has ended.
    pub async fn next(&mut self) -> ::rex::Result<Option<::rex::data::TerminalChunk>> {
        self.stream.next().await
    }

    /// Next VT-clean terminal event for browser/web emulators.
    ///
    /// Automatically detects Rex's binary `GHOSTSNP` prefix before the first
    /// `Resize` APC, discards those binary bytes, waits briefly for the initial
    /// `Theme` APC, and fetches a full-fidelity VT snapshot via
    /// `com.superlogical.terminal.format` (`format: "vt"`). Subsequent live
    /// `Resize` events stream straight through so browser `libghostty-vt` WASM
    /// reflows in-place in <1ms without re-fetching snapshots.
    ///
    /// Cancel-safe for use in `tokio::select!`: pending `Resize`/`Theme` events
    /// and `needs_vt_snapshot` survive cancellation across polls.
    pub async fn next_vt_chunk(&mut self) -> ::rex::Result<Option<LiveTerminalEvent>> {
        loop {
            if let Some(ev) = self.queued.pop_front() {
                return Ok(Some(ev));
            }
            if self.needs_vt_snapshot {
                let vt = self.format_vt().await;
                self.needs_vt_snapshot = false;
                if let Ok(vt) = vt
                    && !vt.is_empty()
                {
                    return Ok(Some(LiveTerminalEvent::Replace(axum::body::Bytes::from(vt.into_bytes()))));
                }
                continue;
            }
            let Some(chunk) = self.stream.next().await? else {
                if !self.prefix_buf.is_empty() {
                    let bytes = std::mem::take(&mut self.prefix_buf);
                    self.snap_phase = SnapPhase::Live;
                    return Ok(Some(LiveTerminalEvent::Output(axum::body::Bytes::from(bytes))));
                }
                return Ok(None);
            };

            match self.snap_phase {
                SnapPhase::Start => match chunk {
                    ::rex::data::TerminalChunk::Output(bytes) => {
                        if self.prefix_buf.is_empty() && bytes.len() >= GHOSTSNP_MAGIC.len() {
                            if bytes.starts_with(GHOSTSNP_MAGIC) {
                                self.snap_phase = SnapPhase::SkippingGhostSnap;
                                continue;
                            }
                            self.snap_phase = SnapPhase::Live;
                            return Ok(Some(LiveTerminalEvent::Output(bytes)));
                        }
                        self.prefix_buf.extend_from_slice(&bytes);
                        let check_len = self.prefix_buf.len().min(GHOSTSNP_MAGIC.len());
                        if self.prefix_buf[..check_len] != GHOSTSNP_MAGIC[..check_len] {
                            let flushed = std::mem::take(&mut self.prefix_buf);
                            self.snap_phase = SnapPhase::Live;
                            return Ok(Some(LiveTerminalEvent::Output(axum::body::Bytes::from(flushed))));
                        }
                        if self.prefix_buf.len() >= GHOSTSNP_MAGIC.len() {
                            self.prefix_buf.clear();
                            self.snap_phase = SnapPhase::SkippingGhostSnap;
                        }
                    }
                    other => {
                        if !self.prefix_buf.is_empty() {
                            let flushed = std::mem::take(&mut self.prefix_buf);
                            self.queued.push_back(LiveTerminalEvent::Output(axum::body::Bytes::from(flushed)));
                        }
                        self.snap_phase = SnapPhase::Live;
                        if let Some(ev) = Self::map_non_output(other) {
                            self.queued.push_back(ev);
                        }
                    }
                },
                SnapPhase::SkippingGhostSnap => match chunk {
                    ::rex::data::TerminalChunk::Output(_) => {
                        // Drop remaining binary GHOSTSNP snapshot bytes until the post-snapshot Resize APC.
                    }
                    ::rex::data::TerminalChunk::Resize(mut r) => {
                        self.snap_phase = SnapPhase::Live;
                        if let Some((fc, fr)) = self.initial_fit.take() {
                            r.cols = fc;
                            r.rows = fr;
                        }
                        self.queued.push_back(LiveTerminalEvent::Resize(r));
                        // Rex emits the initial Theme APC right after Resize; wait up to 15ms so
                        // the browser receives Resize + Theme BEFORE the initial VT snapshot.
                        self.needs_vt_snapshot = true;
                        if let Ok(Ok(Some(next_chunk))) = tokio::time::timeout(Duration::from_millis(15), self.stream.next()).await {
                            match next_chunk {
                                ::rex::data::TerminalChunk::Theme(t) => {
                                    self.queued.push_back(LiveTerminalEvent::Theme(t));
                                }
                                ::rex::data::TerminalChunk::Output(b) => {
                                    // Preserve live output after the initial snapshot runs.
                                    let vt = self.format_vt().await;
                                    self.needs_vt_snapshot = false;
                                    if let Ok(vt) = vt
                                        && !vt.is_empty()
                                    {
                                        self.queued.push_back(LiveTerminalEvent::Replace(axum::body::Bytes::from(vt.into_bytes())));
                                    }
                                    self.queued.push_back(LiveTerminalEvent::Output(b));
                                }
                                other => {
                                    if let Some(ev) = Self::map_non_output(other) {
                                        self.queued.push_back(ev);
                                    }
                                }
                            }
                        }
                    }
                    other => {
                        if let Some(ev) = Self::map_non_output(other) {
                            self.queued.push_back(ev);
                        }
                    }
                },
                SnapPhase::Live => match chunk {
                    ::rex::data::TerminalChunk::Output(bytes) => {
                        return Ok(Some(LiveTerminalEvent::Output(bytes)));
                    }
                    ::rex::data::TerminalChunk::Resize(r) => {
                        return Ok(Some(LiveTerminalEvent::Resize(r)));
                    }
                    other => {
                        if let Some(ev) = Self::map_non_output(other) {
                            return Ok(Some(ev));
                        }
                    }
                },
            }
        }
    }

    fn map_non_output(chunk: ::rex::data::TerminalChunk) -> Option<LiveTerminalEvent> {
        match chunk {
            ::rex::data::TerminalChunk::Output(b) => Some(LiveTerminalEvent::Output(b)),
            ::rex::data::TerminalChunk::Resize(r) => Some(LiveTerminalEvent::Resize(r)),
            ::rex::data::TerminalChunk::Theme(t) => Some(LiveTerminalEvent::Theme(t)),
            ::rex::data::TerminalChunk::ChildExited { exit_code } => Some(LiveTerminalEvent::ChildExited { exit_code }),
            _ => None,
        }
    }

    /// Fetch a full-fidelity pure-VT snapshot (scrollback + screen + cursor +
    /// modes + style + scrolling region + keyboard modes) directly from Rex.
    pub async fn format_vt(&self) -> Result<String> {
        let term = ::rex::Terminal::new(self.attach.client().clone(), ::rex::BlockRef::new(self.attach.session_id(), &self.block_id));
        let params = ::rex::api::terminal::Format {
            format: Some("vt".into()),
            extra_charsets: Some(true),
            extra_cursor: Some(true),
            extra_keyboard: Some(true),
            extra_modes: Some(true),
            extra_scrolling_region: Some(true),
            extra_style: Some(true),
            ..Default::default()
        };
        within(self.call_wait, term.format(params)).await.map_err(anyhow::Error::new).context("rex-rs com.superlogical.terminal.format (vt)")
    }

    /// Why the stream ended, once [`Self::next`] returned `None`.
    pub fn end(&self) -> Option<&::rex::data::End> {
        self.stream.end()
    }

    /// The attached Rex session id.
    pub fn session_id(&self) -> &str {
        self.attach.session_id()
    }

    /// The streamed Rex block id.
    pub fn block_id(&self) -> &str {
        &self.block_id
    }

    /// Clone a lightweight handle on the stream's attached Rex client for
    /// pipelined `com.superlogical.terminal.write` input calls.
    pub fn writer(&self) -> LiveTerminalWriter {
        LiveTerminalWriter { client: self.attach.client().clone(), session_id: self.attach.session_id().to_string(), block_id: self.block_id.clone(), call_wait: self.call_wait }
    }

    /// Write raw PTY input bytes directly through this stream's attached client.
    pub async fn write(&self, data: &str) -> Result<u64> {
        let term = ::rex::Terminal::new(self.attach.client().clone(), ::rex::BlockRef::new(self.attach.session_id(), &self.block_id));
        within(self.call_wait, term.write(data)).await.map_err(anyhow::Error::new).context("rex-rs com.superlogical.terminal.write")
    }

    /// Query the terminal's current `(cols, rows)` from Rex before pumping the
    /// initial snapshot so the browser sizes its WASM grid before painting.
    pub async fn size(&self) -> Result<(u32, u32)> {
        let out = within(self.call_wait, self.attach.client().call_block(&::rex::BlockRef::new(self.attach.session_id(), &self.block_id), ::rex::api::terminal::Size {}))
            .await
            .map_err(anyhow::Error::new)
            .context("rex-rs com.superlogical.terminal.size")?;
        let cols = u32::try_from(out.columns).unwrap_or(80).clamp(MIN_TERMINAL_COLS, MAX_TERMINAL_COLS);
        let rows = u32::try_from(out.rows).unwrap_or(24).clamp(MIN_TERMINAL_ROWS, MAX_TERMINAL_ROWS);
        Ok((cols, rows))
    }

    /// Claim ownership of this block (`session.own_block`, mode `"take"`) and
    /// resize Rex's PTY to `(cols, rows)` so the pane reflows cleanly to the
    /// browser/mobile viewport. Ownership is automatically disowned on
    /// [`Self::disown`], [`Self::close`], or `Drop`.
    pub async fn fit_resize(&mut self, cols: u32, rows: u32) -> Result<()> {
        let cols = cols.clamp(MIN_TERMINAL_COLS, MAX_TERMINAL_COLS);
        let rows = rows.clamp(MIN_TERMINAL_ROWS, MAX_TERMINAL_ROWS);
        let client = self.attach.client().clone();
        let session_id = self.attach.session_id().to_string();
        if self.attach.owned_block.as_deref() != Some(&self.block_id) {
            within(self.call_wait, client.call_raw("session.own_block", json!({ "session_id": &session_id, "block_ids": [&self.block_id], "mode": "take" })))
                .await
                .map_err(anyhow::Error::new)
                .context("rex-rs session.own_block")?;
            self.attach.owned_block = Some(self.block_id.clone());
        }
        let term = ::rex::Terminal::new(client, ::rex::BlockRef::new(&session_id, &self.block_id));
        within(self.call_wait, term.resize(cols as u64, rows as u64)).await.map_err(anyhow::Error::new).context("rex-rs com.superlogical.terminal.resize")?;
        if !matches!(self.snap_phase, SnapPhase::Live) {
            self.initial_fit = Some((cols, rows));
        }
        Ok(())
    }

    /// Give up ownership of this block (`session.disown_block`) so Rex.app (or
    /// the previous owner) immediately restores its own dimensions.
    pub async fn disown(&mut self) -> Result<()> {
        let Some(block) = self.attach.owned_block.take() else {
            return Ok(());
        };
        within(self.call_wait, self.attach.client().call_raw("session.disown_block", json!({ "session_id": self.attach.session_id(), "block_ids": [block] })))
            .await
            .map_err(anyhow::Error::new)
            .context("rex-rs session.disown_block")?;
        Ok(())
    }

    /// Close the data WebSocket cleanly, disowning block ownership if claimed,
    /// and await refcounted `session.detach`.
    pub async fn close(self) -> Result<()> {
        let _ = tokio::time::timeout(Duration::from_secs(1), self.stream.close()).await;
        self.attach.detach().await;
        Ok(())
    }
}

/// Pipelined writer cloned from a [`LiveTerminalStream`] so input writes can
/// run concurrently with the output read loop without borrowing `stream`.
#[derive(Clone)]
pub struct LiveTerminalWriter {
    client: ::rex::Client,
    session_id: String,
    block_id: String,
    call_wait: Duration,
}

impl LiveTerminalWriter {
    pub async fn write(&self, data: &str) -> Result<u64> {
        let term = ::rex::Terminal::new(self.client.clone(), ::rex::BlockRef::new(&self.session_id, &self.block_id));
        within(self.call_wait, term.write(data)).await.map_err(anyhow::Error::new).context("rex-rs com.superlogical.terminal.write")
    }
}

#[derive(Default)]
struct SessionAttach {
    refs: usize,
}

type SessionAttachEntry = Arc<tokio::sync::Mutex<SessionAttach>>;

struct ApiInner {
    endpoint: std::result::Result<::rex::Endpoint, String>,
    client: Mutex<Option<(u64, ::rex::Client)>>,
    next_conn_gen: AtomicU64,
    /// Refcounted `session.attach` state per `(conn_gen, session_id)`.
    /// Lock order: never hold this map lock across `.await`.
    attaches: Mutex<BTreeMap<(u64, String), SessionAttachEntry>>,
    /// `(conn_gen, session_id, block_id)` currently streaming `rex.data.terminal.v1`
    /// on the shared control client. Rex permits one data stream per `(client,
    /// block, data_ref_id)`, so a concurrent second viewer of the same block
    /// opens a dedicated ephemeral client instead of colliding with `AlreadyConnected`.
    active_block_streams: Mutex<BTreeSet<(u64, String, String)>>,
    /// Each create in flight: key → the server `instance_id` it was sent to.
    keys: Mutex<BTreeMap<String, String>>,
    /// The names of the panes creates in flight are making, `session/label`,
    /// with how many: a name two have is no proof of either.
    names: Mutex<BTreeMap<String, usize>>,
    /// The connect under way, if one is, and when the next may be tried.
    conn: Mutex<Conn>,
    failures: AtomicU32,
    last_error: Mutex<Option<String>>,
    ids: Arc<Mutex<RexIds>>,
    /// Which panes another launch holds; the installed worker's partition when unset.
    held: Mutex<Option<Held>>,
    waits: Waits,
}

#[derive(Default)]
struct Conn {
    wait: Option<Duration>,
    next: Option<Instant>,
    /// The connect under way: no lock is held across it.
    pending: Option<tokio::sync::watch::Receiver<Connected>>,
}

/// What one create call gives, before `create` reads it.
enum Sent {
    Made(CreateOutcome),
    Refused {
        why: String,
        session_not_found: bool,
    },
    /// The connection closed before the reply: maybe made.
    /// `outlived`: it was past its wait first, so it may still run there.
    Lost {
        why: String,
        outlived: bool,
    },
    /// Anything else that came after the request went in.
    Doubt(String),
}

enum CreateAttempt {
    Done(CreateOutcome),
    SessionMissing(String),
}

/// What the look after a lost reply found, matched as the sweep matches.
enum Look {
    Found(CreateOutcome),
    /// A complete read shows nothing this launch made.
    Absent,
    /// Something may be this launch's, and can't be told: never resent.
    Ambiguous(String),
}

impl ApiRex {
    fn new(endpoint: std::result::Result<::rex::Endpoint, String>, ids: Arc<Mutex<RexIds>>, waits: Waits) -> ApiRex {
        ApiRex(Arc::new(ApiInner {
            endpoint,
            client: Mutex::new(None),
            next_conn_gen: AtomicU64::new(0),
            attaches: Mutex::new(BTreeMap::new()),
            active_block_streams: Mutex::new(BTreeSet::new()),
            keys: Mutex::new(BTreeMap::new()),
            names: Mutex::new(BTreeMap::new()),
            conn: Mutex::new(Conn::default()),
            failures: Default::default(),
            last_error: Mutex::new(None),
            ids,
            held: Mutex::new(None),
            waits,
        }))
    }

    /// The connection and its monotonic generation, when it's open.
    fn current_with_gen(&self) -> Option<(u64, ::rex::Client)> {
        self.0.client.lock().unwrap_or_else(|e| e.into_inner()).clone().filter(|(_, c)| !c.is_closed())
    }

    /// The connection, when it's open.
    pub fn current(&self) -> Option<::rex::Client> {
        self.current_with_gen().map(|(_, c)| c)
    }

    /// Drop the cached control client when switching to CLI so switching back
    /// to API opens a fresh connection.
    fn disconnect(&self) {
        *self.0.client.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Connects or reconnects that failed in a row.
    pub fn failures(&self) -> u32 {
        self.0.failures.load(Ordering::SeqCst)
    }

    fn last_error(&self) -> Option<String> {
        self.0.last_error.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The keys of the creates in flight, with the `instance_id` each was sent to.
    pub fn keys_in_flight(&self) -> BTreeMap<String, String> {
        self.0.keys.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn conn(&self) -> std::sync::MutexGuard<'_, Conn> {
        self.0.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The open connection, or a new one. A reconnect keeps the client's
    /// id when the server still holds it (`Client::reconnect`), else it's a
    /// fresh connect. Each new connection reads `server.status` and asks for
    /// every session's events (`session.attach_all`, scope `all`), so it can
    /// call methods on any session. A failure waits out its backoff before
    /// the next try: 1 s, doubling to 30 s.
    pub async fn connected(&self) -> Result<::rex::Client> {
        self.connect(false).await
    }

    async fn connected_with_gen(&self) -> Result<(u64, ::rex::Client)> {
        if let Some(pair) = self.current_with_gen() {
            return Ok(pair);
        }
        let _ = self.connect(false).await?;
        self.current_with_gen().context("Rex's API connection closed as it opened")
    }

    /// Acquire a refcounted `session.attach` guard on the current Rex API
    /// connection, ensuring `data.connect` is permitted for `session_id`.
    pub async fn attach_session(&self, session_id: &str) -> Result<SessionAttachGuard> {
        let (conn_gen, client) = self.connected_with_gen().await?;
        self.attach_session_on(conn_gen, client, session_id).await
    }

    async fn attach_session_on(&self, conn_gen: u64, client: ::rex::Client, session_id: &str) -> Result<SessionAttachGuard> {
        let key = (conn_gen, session_id.to_string());
        let entry = {
            let mut map = self.0.attaches.lock().unwrap_or_else(|e| e.into_inner());
            map.entry(key.clone()).or_insert_with(|| Arc::new(tokio::sync::Mutex::new(SessionAttach::default()))).clone()
        };
        let mut state = entry.lock().await;
        if state.refs == 0 {
            let res = within(self.0.waits.call, client.call_raw("session.attach", json!({ "session_id": session_id }))).await;
            if let Err(e) = res {
                let mut map = self.0.attaches.lock().unwrap_or_else(|e| e.into_inner());
                if Arc::strong_count(&entry) == 2 {
                    map.remove(&key);
                }
                return Err(anyhow::Error::new(e).context(format!("rex-rs session.attach ({session_id})")));
            }
        }
        state.refs += 1;
        drop(state);
        Ok(SessionAttachGuard {
            kind: AttachKind::Shared { api: self.clone(), conn_gen, block_slot: None },
            client,
            session_id: session_id.to_string(),
            owned_block: None,
            armed: true,
        })
    }

    fn claim_block_slot(&self, conn_gen: u64, session: &str, block: &str) -> bool {
        self.0.active_block_streams.lock().unwrap_or_else(|e| e.into_inner()).insert((conn_gen, session.to_string(), block.to_string()))
    }

    fn release_block_slot(&self, conn_gen: u64, session: &str, block: &str) {
        self.0.active_block_streams.lock().unwrap_or_else(|e| e.into_inner()).remove(&(conn_gen, session.to_string(), block.to_string()));
    }

    async fn release_session(&self, conn_gen: u64, client: ::rex::Client, session_id: String) {
        let key = (conn_gen, session_id.clone());
        let entry = {
            let map = self.0.attaches.lock().unwrap_or_else(|e| e.into_inner());
            map.get(&key).cloned()
        };
        let Some(entry) = entry else { return };
        let mut state = entry.lock().await;
        if state.refs == 0 {
            return;
        }
        state.refs -= 1;
        if state.refs == 0 {
            if !client.is_closed()
                && let Err(e) = within(self.0.waits.call, client.call_raw("session.detach", json!({ "session_id": session_id }))).await
            {
                say!("worker: Rex session.detach ({session_id}) failed: {e}");
            }
            let mut map = self.0.attaches.lock().unwrap_or_else(|e| e.into_inner());
            if Arc::strong_count(&entry) == 2 {
                map.remove(&key);
            }
        }
    }

    /// Open a live `rex.data.terminal.v1` stream for `(session, block)`,
    /// acquiring a refcounted `session.attach` before `data.connect` and
    /// releasing it cleanly on error or stream close/drop.
    ///
    /// Uses the shared `wheelhouse-worker` connection for the first stream on
    /// each block (sharing one refcounted `session.attach` across blocks in the
    /// same session). If another viewer is already streaming the exact same
    /// block on the shared client, opens a dedicated ephemeral client so both
    /// viewers receive full live VT snapshots without hitting Rex's per-client
    /// `AlreadyConnected` limit.
    pub async fn terminal_stream(&self, session: &str, block: &str) -> Result<LiveTerminalStream> {
        let (conn_gen, client) = self.connected_with_gen().await?;
        self.terminal_stream_on(conn_gen, client, session, block).await
    }

    async fn terminal_stream_on(&self, conn_gen: u64, client: ::rex::Client, session: &str, block: &str) -> Result<LiveTerminalStream> {
        if !self.claim_block_slot(conn_gen, session, block) {
            return self.open_dedicated_terminal_stream(session, block).await;
        }
        let mut guard = match self.attach_session_on(conn_gen, client, session).await {
            Ok(g) => g,
            Err(e) => {
                self.release_block_slot(conn_gen, session, block);
                return Err(e);
            }
        };
        if let AttachKind::Shared { block_slot, .. } = &mut guard.kind {
            *block_slot = Some((session.to_string(), block.to_string()));
        }
        let term = ::rex::Terminal::new(guard.client().clone(), ::rex::BlockRef::new(session, block));
        match within(self.0.waits.call, term.stream()).await {
            Ok(stream) => Ok(LiveTerminalStream::new(stream, guard, block.to_string(), self.0.waits.call)),
            Err(::rex::Error::Data(::rex::data::DataError::Rejected(::rex::data::RejectReason::AlreadyConnected))) => {
                guard.detach().await;
                self.open_dedicated_terminal_stream(session, block).await
            }
            Err(e) => {
                guard.detach().await;
                Err(anyhow::Error::new(e).context(format!("rex-rs terminal.stream ({session}/{block})")))
            }
        }
    }

    async fn open_dedicated_terminal_stream(&self, session: &str, block: &str) -> Result<LiveTerminalStream> {
        let endpoint = self.0.endpoint.clone().map_err(|e| anyhow!("no address for Rex's API: {e}"))?;
        let client = tokio::time::timeout(
            self.0.waits.connect,
            ::rex::Client::builder().endpoint(endpoint.clone()).name("wheelhouse-terminal").kind("wheelhouse").version(env!("CARGO_PKG_VERSION")).connect(),
        )
        .await
        .map_err(|_| anyhow!("connecting dedicated Rex terminal client took over {:?}", self.0.waits.connect))?
        .map_err(anyhow::Error::new)
        .with_context(|| format!("connecting dedicated Rex terminal client at {endpoint}"))?;
        if let Err(e) = within(self.0.waits.call, client.call_raw("session.attach", json!({ "session_id": session }))).await {
            let _ = tokio::time::timeout(Duration::from_secs(1), client.close()).await;
            return Err(anyhow::Error::new(e).context(format!("rex-rs session.attach ({session})")));
        }
        let guard = SessionAttachGuard { kind: AttachKind::Dedicated, client: client.clone(), session_id: session.to_string(), owned_block: None, armed: true };
        let term = ::rex::Terminal::new(client, ::rex::BlockRef::new(session, block));
        match within(self.0.waits.call, term.stream()).await {
            Ok(stream) => Ok(LiveTerminalStream::new(stream, guard, block.to_string(), self.0.waits.call)),
            Err(e) => {
                guard.detach().await;
                Err(anyhow::Error::new(e).context(format!("rex-rs terminal.stream ({session}/{block})")))
            }
        }
    }

    /// As `connected`, with `now` trying at once, whatever the backoff
    /// says: the backend's choice is made on a fresh try.
    ///
    /// One connect at a time, run as a task of its own with no lock held
    /// across it. The call that starts it waits for it, up to
    /// `waits.connect`; a call that finds one under way waits `waits.join`
    /// at most, then fails, and the connect goes on for the next.
    async fn connect(&self, now: bool) -> Result<::rex::Client> {
        if let Some(c) = self.current() {
            return Ok(c);
        }
        let (mut rx, started) = {
            let mut st = self.conn();
            if let Some(c) = self.current() {
                return Ok(c);
            }
            match st.pending.clone() {
                Some(rx) => (rx, false),
                None => {
                    if let Some(at) = st.next
                        && Instant::now() < at
                        && !now
                    {
                        bail!("Rex's API isn't connected: {} (trying again in {:?})", self.last_error().unwrap_or_default(), at - Instant::now());
                    }
                    let (tx, rx) = tokio::sync::watch::channel(None);
                    st.pending = Some(rx.clone());
                    let me = self.clone();
                    tokio::spawn(async move { me.attempt(tx).await });
                    (rx, true)
                }
            }
        };
        let wait = if started || now { self.0.waits.connect + Duration::from_secs(1) } else { self.0.waits.join };
        let waited = tokio::time::timeout(wait, rx.wait_for(Option::is_some)).await.map(|r| r.map(|done| (*done).clone()));
        let done: Connected = match waited {
            Ok(Ok(done)) => done,
            Ok(Err(_)) => {
                // Its task is gone: the next call starts another.
                let mut st = self.conn();
                if st.pending.as_ref().is_some_and(|p| p.same_channel(&rx)) {
                    st.pending = None;
                }
                bail!("the connect to Rex's API stopped");
            }
            Err(_) => bail!("Rex's API is still connecting, after {wait:?}"),
        };
        match done {
            Some(Ok(())) => self.current().context("Rex's API connection closed as it opened"),
            Some(Err((e, false))) => Err(anyhow!(e)),
            Some(Err((e, true))) => Err(anyhow::Error::new(::rex::Error::NoCommonRevision(e))),
            None => bail!("the connect to Rex's API said nothing"),
        }
    }

    /// One connect, bounded by `waits.connect`: its outcome noted, and the
    /// backoff set from it.
    async fn attempt(&self, tx: tokio::sync::watch::Sender<Connected>) {
        let old = self.0.client.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|(_, c)| c.clone());
        let r = match tokio::time::timeout(self.0.waits.connect, self.open(old.as_ref())).await {
            Ok(r) => r,
            Err(_) => Err(anyhow!("connecting to Rex took over {:?}", self.0.waits.connect)),
        };
        let out = {
            let mut st = self.conn();
            st.pending = None;
            match r {
                Ok((c, ids)) => {
                    let conn_gen = self.0.next_conn_gen.fetch_add(1, Ordering::SeqCst) + 1;
                    *self.0.client.lock().unwrap_or_else(|e| e.into_inner()) = Some((conn_gen, c));
                    *self.0.ids.lock().unwrap_or_else(|e| e.into_inner()) = ids;
                    *self.0.last_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    self.0.failures.store(0, Ordering::SeqCst);
                    (st.wait, st.next) = (None, None);
                    Ok(())
                }
                Err(e) => {
                    self.0.failures.fetch_add(1, Ordering::SeqCst);
                    *self.0.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("{e:#}"));
                    let wait = st.wait.map_or(self.0.waits.backoff, |w| (w * 2).min(Duration::from_secs(30)));
                    (st.wait, st.next) = (Some(wait), Some(Instant::now() + wait));
                    Err((format!("{e:#}"), no_common_revision(&e)))
                }
            }
        };
        let _ = tx.send(Some(out));
    }

    async fn open(&self, old: Option<&::rex::Client>) -> Result<(::rex::Client, RexIds)> {
        let endpoint = self.0.endpoint.clone().map_err(|e| anyhow!("no address for Rex's API: {e}"))?;
        let c = match old {
            Some(o) => o.reconnect().await,
            None => ::rex::Client::builder().endpoint(endpoint.clone()).name("wheelhouse-worker").kind("wheelhouse").version(env!("CARGO_PKG_VERSION")).connect().await,
        }
        .map_err(anyhow::Error::new)
        .with_context(|| format!("connecting to Rex at {endpoint}"))?;
        let ids = status_ids(&c, self.0.waits.call).await?;
        within(self.0.waits.call, c.call_raw("session.attach_all", json!({ "event_scope": "all" }))).await.context("Rex's session.attach_all")?;
        Ok((c, ids))
    }

    /// Which panes another launch holds.
    fn held(&self) -> Held {
        self.0.held.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_else(|| Arc::new(|b: &str| super::installed().is_some_and(|w| w.partition.contains(b))))
    }

    /// Note a create of the pane `name` starting (`true`) or ending.
    fn naming(&self, name: &str, starts: bool) {
        let mut names = self.0.names.lock().unwrap_or_else(|e| e.into_inner());
        let n = names.entry(name.to_string()).or_insert(0);
        *n = if starts { *n + 1 } else { n.saturating_sub(1) };
        if *n == 0 {
            names.remove(name);
        }
    }

    /// A create, with these rules for a reply that's lost: the key
    /// is sent on every create, and a resend is made at most once, to the
    /// same server, only after its connection closed and a complete read
    /// shows nothing made. Never while the first call may still run.
    ///
    /// When `req.session` is already known from the mirror, tries that session
    /// directly without `session.list` first, falling back to `session.list`
    /// only if Rex answers `session_not_found`.
    async fn create(&self, c: &::rex::Client, req: &CreateReq<'_>) -> CreateOutcome {
        if let Some(sid) = req.session {
            let call = match Call::of(req, Some(sid)) {
                Ok(call) => call,
                Err(why) => return CreateOutcome::NotCreated { why },
            };
            match self.create_once(c, req, &call, Some(sid)).await {
                CreateAttempt::Done(o) => return o,
                CreateAttempt::SessionMissing(_) => {}
            }
        }
        // Where it goes: nothing is sent yet, so a failure here made nothing.
        let list = match api_call(c, "session.list", json!({})).await {
            Ok(v) => v,
            Err(e) => return CreateOutcome::NotCreated { why: format!("{e:#}") },
        };
        let session = session_labeled(&list, req.session_label).into_iter().next();
        let call = match Call::of(req, session.as_deref()) {
            Ok(call) => call,
            Err(why) => return CreateOutcome::NotCreated { why },
        };
        match self.create_once(c, req, &call, session.as_deref()).await {
            CreateAttempt::Done(o) => o,
            CreateAttempt::SessionMissing(why) => CreateOutcome::NotCreated { why },
        }
    }

    async fn create_once(&self, c: &::rex::Client, req: &CreateReq<'_>, call: &Call, session: Option<&str>) -> CreateAttempt {
        let boot = self.0.ids.lock().unwrap_or_else(|e| e.into_inner()).boot.clone();
        let name = format!("{}/{}", req.session_label, req.label);
        if let Some(k) = req.idempotency_key {
            self.0.keys.lock().unwrap_or_else(|e| e.into_inner()).insert(k.to_string(), boot.clone());
        }
        self.naming(&name, true);
        let attempt = match self.send(c, call).await {
            Sent::Made(o) => CreateAttempt::Done(o),
            Sent::Refused { why, session_not_found: true } => CreateAttempt::SessionMissing(why),
            Sent::Refused { why, session_not_found: false } => CreateAttempt::Done(CreateOutcome::NotCreated { why }),
            Sent::Doubt(why) => CreateAttempt::Done(CreateOutcome::Unknown { why }),
            Sent::Lost { why, outlived } => CreateAttempt::Done(self.after_loss(req, call, session, &boot, why, !outlived).await),
        };
        self.naming(&name, false);
        if let Some(k) = req.idempotency_key {
            self.0.keys.lock().unwrap_or_else(|e| e.into_inner()).remove(k);
        }
        attempt
    }

    /// One create call. Past `waits.create` it's still the reply or the
    /// connection's close that's waited for, never a resend, until
    /// `waits.create_hard`: then Unknown. A call that went past
    /// its wait is `outlived` when its connection then closes.
    async fn send(&self, c: &::rex::Client, call: &Call) -> Sent {
        let reply = call.send(c);
        tokio::pin!(reply);
        let (r, outlived) = match tokio::time::timeout(self.0.waits.create, &mut reply).await {
            Ok(r) => (r, false),
            Err(_) => {
                say!("worker: Rex hasn't answered {} after {:?}; waiting for its answer, never sending it again", call.name(), self.0.waits.create);
                match tokio::time::timeout(self.0.waits.create_hard.saturating_sub(self.0.waits.create), &mut reply).await {
                    Ok(r) => (r, true),
                    Err(_) => return Sent::Doubt(format!("{}: Rex didn't answer in {:?}, and the call may still finish", call.name(), self.0.waits.create_hard)),
                }
            }
        };
        match r {
            Ok(made) => Sent::Made(made),
            Err(e) if refused(&e) => Sent::Refused {
                session_not_found: matches!(&e, ::rex::Error::Api { error, .. } if error.code == ::rex::ErrorCode::SessionNotFound),
                why: format!("{}: {e}", call.name()),
            },
            Err(e @ (::rex::Error::ConnectionLost(_) | ::rex::Error::Closed)) => Sent::Lost { why: format!("{}: {e}", call.name()), outlived },
            Err(e) => Sent::Doubt(format!("{}: {e}", call.name())),
        }
    }

    /// The reply was lost with its connection. On the
    /// same server, look first: the pane by the wrapper's record with the
    /// launch's correlation, or by its name as the sweep takes one, is the
    /// outcome. A complete read that shows neither sends the same call with
    /// the same key, once, and only when `may_resend`: never a call that
    /// outlived its wait (it may still run on Rex), and never a
    /// call with no key, which Rex couldn't dedupe at all. Another server
    /// (Rex restarted), a read that fails, a look that can't tell, or a
    /// second failure: Unknown, for the worker's recovery to settle.
    async fn after_loss(&self, req: &CreateReq<'_>, call: &Call, session: Option<&str>, boot: &str, why: String, may_resend: bool) -> CreateOutcome {
        let unknown = |more: String| CreateOutcome::Unknown { why: format!("{why}; {more}") };
        let c = match self.connected().await {
            Ok(c) => c,
            Err(e) => return unknown(format!("Rex's API didn't come back to look ({e:#})")),
        };
        let now = match status_ids(&c, self.0.waits.call).await {
            Ok(ids) => ids.boot,
            Err(e) => return unknown(format!("Rex's server.status didn't read ({e:#})")),
        };
        if now != boot {
            return unknown(format!("Rex restarted ({boot} → {now}), so it's never sent again"));
        }
        match self.look(&c, req, session).await {
            Ok(Look::Found(found)) => return found,
            Ok(Look::Absent) => {}
            Ok(Look::Ambiguous(what)) => return unknown(format!("{what}, so it's never sent again")),
            Err(e) => return unknown(format!("the look for its pane failed ({e:#})")),
        }
        if !may_resend {
            return unknown("it went past its wait first, and may still run on Rex: it's never sent again".into());
        }
        if req.idempotency_key.is_none() {
            return unknown("Rex shows no pane for it, and with no key it's never sent again".into());
        }
        say!("worker: {} lost its reply, and Rex shows no pane for it: sending it once more with the same key", call.name());
        match self.send(&c, call).await {
            Sent::Made(o) => o,
            Sent::Refused { why: e, .. } | Sent::Lost { why: e, .. } | Sent::Doubt(e) => unknown(format!("sent again, it failed too ({e})")),
        }
    }

    /// What a complete read shows of a create, matched as the sweep
    /// matches a launch to a pane (`recover.rs`, `facts`). Read: every
    /// terminal pane of the target session (or, for a new
    /// session, of each session with its label), with its status.
    /// - The pane whose `wh` record has the launch's correlation is found.
    /// - Else by its name (`session/label`), when only one pane has it and
    ///   no other create in flight makes it (else it can't be told), and
    ///   that pane isn't held for another launch and has no wrapper's record.
    ///
    /// `Err` when a read fails.
    async fn look(&self, c: &::rex::Client, req: &CreateReq<'_>, session: Option<&str>) -> Result<Look> {
        let sessions = match session {
            Some(s) => vec![s.to_string()],
            None => session_labeled(&api_call(c, "session.list", json!({})).await?, req.session_label),
        };
        let correlation = correlation_of(req.argv);
        let made = |sid: &str, b: &Value| CreateOutcome::Created {
            session: sid.to_string(),
            window: b["window_id"].as_str().map(str::to_string),
            block: b["block_id"].as_str().unwrap_or_default().to_string(),
        };
        let mut named: Vec<(String, Value, Vec<Record>)> = Vec::new();
        for sid in sessions {
            let blocks = api_call(c, "session.list_blocks", json!({ "session_id": sid })).await?;
            for b in blocks["blocks"].as_array().into_iter().flatten().filter(|b| b["creator_name"].as_str() == Some(crate::mirror::TERMINAL)) {
                let Some(id) = b["block_id"].as_str().filter(|s| !s.is_empty()) else { continue };
                let records = records_of(&api_block(c, &sid, id, "program_status", json!({})).await?);
                if let Some(corr) = correlation
                    && records.iter().any(|r| r.is_wrapper() && r.title.as_deref() == Some(corr))
                {
                    return Ok(Look::Found(made(&sid, b)));
                }
                if b["label"].as_str() == Some(req.label) {
                    named.push((sid.clone(), b.clone(), records));
                }
            }
        }
        let name = format!("{}/{}", req.session_label, req.label);
        let others = self.0.names.lock().unwrap_or_else(|e| e.into_inner()).get(&name).copied().unwrap_or(0) > 1;
        if named.len() > 1 || others {
            let what = if others { "another create in flight makes it".to_string() } else { format!("{} panes have it", named.len()) };
            return Ok(Look::Ambiguous(format!("its pane's name {name} can't be told by ({what})")));
        }
        let held = self.held();
        Ok(match named.first() {
            Some((sid, b, records)) if !held(b["block_id"].as_str().unwrap_or_default()) && !records.iter().any(|r| r.is_wrapper()) => Look::Found(made(sid, b)),
            _ => Look::Absent,
        })
    }

    /// Paste and press Enter, as the CLI backend does: one text per
    /// pane at a time, read first (`check: true`), the paste as Rex's
    /// `block.event` (the terminal brackets it when the program asked), then
    /// Enter alone as Rex's key event, retried, never the
    /// paste twice. A retry after a dropped connection goes on a new one, as
    /// the CLI's is a new process.
    async fn type_text(&self, c: &::rex::Client, session: &str, block: &str, text: &str) -> Typed {
        let _typing = match crate::runtime::Typing::wait(block).await {
            Ok(t) => t,
            Err(e) => return Typed::NotSent(format!("{e:#}")),
        };
        match api_block(c, session, block, "program_status", json!({})).await.map(|v| records_of(&v)) {
            Ok(records) => {
                if let Err(e) = crate::runtime::between_turns(&records) {
                    return Typed::NotSent(format!("{e:#}"));
                }
            }
            Err(e) => return Typed::NotSent(format!("{e:#}")),
        }
        self.paste_and_enter_unlocked(c, session, block, text).await
    }

    async fn paste_only(&self, c: &::rex::Client, session: &str, block: &str, text: &str) -> Result<()> {
        let paste = json!({ "session_id": session, "block_id": block, "event": { "type": "paste", "payload": { "text": crate::runtime::plain(text) } } });
        match within(self.0.waits.call, c.call_raw("block.event", paste)).await {
            Ok(_) => Ok(()),
            Err(e) if refused(&e) => Err(anyhow!("block.event: {e}")),
            Err(e) => Err(crate::runtime::MaybeTyped(format!("block.event: {e}")).into()),
        }
    }

    async fn paste_and_enter_result(&self, c: &::rex::Client, session: &str, block: &str, text: &str) -> Result<()> {
        self.paste_only(c, session, block, text).await?;
        let enter = key_event("enter").expect("Enter is a key");
        let mut c = c.clone();
        let mut last = String::new();
        for wait in self.0.waits.enter {
            tokio::time::sleep(wait).await;
            if c.is_closed()
                && let Ok(fresh) = self.connected().await
            {
                c = fresh;
            }
            match press(&c, session, block, enter).await {
                Ok(()) => return Ok(()),
                Err(e) => last = format!("{e:#}"),
            }
        }
        Err(crate::runtime::PastedNoEnter(last).into())
    }

    async fn paste_and_enter_unlocked(&self, c: &::rex::Client, session: &str, block: &str, text: &str) -> Typed {
        match self.paste_and_enter_result(c, session, block, text).await {
            Ok(()) => Typed::Sent,
            Err(e) if crate::runtime::pasted(&e) => Typed::Maybe(format!("{e:#}")),
            Err(e) => Typed::NotSent(format!("{e:#}")),
        }
    }
}

/// A create call as rex-rs sends it.
enum Call {
    Create(::rex::api::session::Create),
    Window(::rex::api::session::NewWindow),
    Split(::rex::api::session::NewSplit),
}

impl Call {
    /// The call for `req`: a new session when `session` is none, else a
    /// tab in it, or a split beside the anchor. No `env`: nothing secret or
    /// per-run goes into Rex's saved environment.
    fn of(req: &CreateReq<'_>, session: Option<&str>) -> std::result::Result<Call, String> {
        use ::rex::api::session::{Create, NewSplit, NewWindow, create::InitialWindow};
        use ::rex::api::terminal::ShellOptions;
        use ::rex::api::types::{Direction, Side};
        let layout = ::rex::layout::Layout::terminal(ShellOptions::command(req.argv.iter().cloned()).cwd(req.cwd)).label(req.label);
        let key = req.idempotency_key.map(str::to_string);
        Ok(match (session, req.place, req.anchor) {
            (None, _, _) => Call::Create(Create {
                label: Some(req.session_label.to_string()),
                initial_windows: vec![InitialWindow { window_label: Some(req.label.to_string()), layout }],
                idempotency_key: key,
            }),
            (Some(sid), Place::Beside { dir, .. }, Some(anchor)) => {
                let (direction, side) = match dir.as_str() {
                    "right" => (Direction::Horizontal, Side::After),
                    "left" => (Direction::Horizontal, Side::Before),
                    "down" | "below" => (Direction::Vertical, Side::After),
                    "up" | "above" => (Direction::Vertical, Side::Before),
                    other => return Err(format!("no split direction {other}")),
                };
                Call::Split(NewSplit {
                    session_id: sid.to_string(),
                    anchor_id: Some(anchor.to_string()),
                    window_id: None,
                    direction,
                    side,
                    ratio: None,
                    layout,
                    focus: Some(false),
                    idempotency_key: key,
                })
            }
            (Some(sid), _, _) => {
                Call::Window(NewWindow { session_id: sid.to_string(), window_label: Some(req.label.to_string()), layout, focus: Some(false), idempotency_key: key })
            }
        })
    }

    fn name(&self) -> &'static str {
        use ::rex::Method;
        match self {
            Call::Create(_) => ::rex::api::session::Create::NAME,
            Call::Window(_) => ::rex::api::session::NewWindow::NAME,
            Call::Split(_) => ::rex::api::session::NewSplit::NAME,
        }
    }

    /// Send it, and read what it made. A reply that names no pane doesn't
    /// say nothing was made: Rex made something (M0's rule).
    async fn send(&self, c: &::rex::Client) -> ::rex::Result<CreateOutcome> {
        let missing = |what: &str| CreateOutcome::Unknown { why: format!("{}: its reply names no {what}", self.name()) };
        let first = |ids: &[Option<String>]| ids.first().cloned().flatten().filter(|s| !s.is_empty());
        Ok(match self {
            Call::Create(p) => {
                let out = c.call(p.clone()).await?;
                let w = out.initial_windows.first();
                match (Some(out.session_id).filter(|s| !s.is_empty()), w.and_then(|w| w.block_ids.first().cloned()).filter(|s| !s.is_empty())) {
                    (Some(session), Some(block)) => CreateOutcome::Created { session, window: w.map(|w| w.window_id.clone()).filter(|s| !s.is_empty()), block },
                    (None, _) => missing("session"),
                    (_, None) => missing("pane"),
                }
            }
            Call::Window(p) => {
                let out = c.call(p.clone()).await?;
                match first(&out.block_ids) {
                    Some(block) => CreateOutcome::Created { session: p.session_id.clone(), window: out.window_id.filter(|s| !s.is_empty()), block },
                    None => missing("pane"),
                }
            }
            Call::Split(p) => {
                let out = c.call(p.clone()).await?;
                match first(&out.block_ids) {
                    Some(block) => CreateOutcome::Created { session: p.session_id.clone(), window: None, block },
                    None => missing("pane"),
                }
            }
        })
    }
}

#[cfg(test)]
pub(crate) mod mock;
#[cfg(test)]
mod tests;
