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
use std::collections::BTreeMap;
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
    decided: bool,
    api: bool,
    why: String,
    /// The `instance_id` the choice was made at: a new one, under `auto`
    /// on the CLI, makes it again.
    at_boot: String,
}

pub struct RexAdapter {
    setting: Mutex<RexSetting>,
    cli: Rex,
    api: ApiRex,
    ids: Arc<Mutex<RexIds>>,
    choice: Mutex<Choice>,
    choosing: tokio::sync::Mutex<()>,
    /// Bumped by each switch between backends.
    switches: tokio::sync::watch::Sender<u64>,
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

/// The local server's address for the Api backend: as the `rex`
/// CLI finds it, `REX_SERVER`, else Rex's default socket. A LaunchAgent's
/// hub has no `REX_SERVER`, so it's the default socket, as the CLI
/// backend's calls (which strip `REX_SERVER`) reach; a scratch server is
/// named by `REX_SERVER`, with `WH_REX` a command naming it too. A test
/// reaches only a server it names (`with_endpoint`), never this.
fn local_endpoint() -> std::result::Result<::rex::Endpoint, String> {
    if cfg!(test) {
        return Err("a test reaches Rex's API only at a server it names".into());
    }
    ::rex::Endpoint::discover().map_err(|e| e.to_string())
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
        RexAdapter {
            setting: Mutex::new(setting),
            cli: Rex::default(),
            api: ApiRex::new(endpoint, ids.clone(), waits),
            ids,
            choice: Mutex::new(Choice { decided: false, api: false, why: "not chosen yet".into(), at_boot: String::new() }),
            choosing: tokio::sync::Mutex::new(()),
            switches: tokio::sync::watch::Sender::new(0),
        }
    }

    pub fn setting(&self) -> RexSetting {
        *self.setting.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Update the desired Rex backend live (`config.v1` hot reload). Resets the
    /// cached decision when the setting changes so the next operation re-evaluates.
    pub fn set_setting(&self, next: RexSetting) {
        let changed = {
            let mut s = self.setting.lock().unwrap_or_else(|e| e.into_inner());
            if *s == next {
                false
            } else {
                *s = next;
                true
            }
        };
        if changed {
            self.choice(|c| c.decided = false);
        }
    }

    fn choice<R>(&self, f: impl FnOnce(&mut Choice) -> R) -> R {
        f(&mut self.choice.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn on_api(&self) -> bool {
        self.choice(|c| c.decided && c.api)
    }

    /// The backend in use now. Before the first choice, Cli.
    pub fn backend(&self) -> RexBackend {
        if self.on_api() { RexBackend::Api(self.api.clone()) } else { RexBackend::Cli(self.cli.clone()) }
    }

    /// Which backend is in use and why, for `wh worker status`.
    pub fn in_use(&self) -> InUse {
        let (api, why) = self.choice(|c| (c.decided && c.api, c.why.clone()));
        if !api {
            return InUse { backend: "cli", why: if why.starts_with("cli") { why } else { format!("cli: {why}") } };
        }
        match self.api.last_error() {
            Some(e) if self.api.current().is_none() => InUse { backend: "api", why: format!("api: not connected ({e})") },
            _ => InUse { backend: "api", why },
        }
    }

    /// Each switch between backends bumps this. A link waits on it to
    /// register again ([`RexAdapter::until_switched`]).
    pub fn switches(&self) -> tokio::sync::watch::Receiver<u64> {
        self.switches.subscribe()
    }

    /// How many switches there have been. Taken before what a switch would
    /// change is read (the backend, the capability), it's what
    /// [`RexAdapter::until_switched_from`] waits from.
    pub fn switch_count(&self) -> u64 {
        *self.switches.borrow()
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
    fn set(&self, api: bool, why: String) {
        let at = self.ids().boot;
        let (switched, new) = self.choice(|c| {
            let was = c.decided && c.api;
            let new = !c.decided || c.why != why;
            *c = Choice { decided: true, api, why: why.clone(), at_boot: at };
            (was != api, new)
        });
        if new {
            say!("worker: Rex's backend is {why}");
        }
        if switched {
            self.switches.send_modify(|n| *n += 1);
        }
    }

    /// Make the choice now if it isn't made yet.
    pub async fn choose(&self) {
        if self.choice(|c| c.decided) {
            return;
        }
        let _one = self.choosing.lock().await;
        if self.choice(|c| c.decided) {
            return;
        }
        self.decide().await;
    }

    async fn decide(&self) {
        let (api, why) = match self.setting() {
            RexSetting::Cli => (false, "cli: execution.rex is cli".to_string()),
            RexSetting::Auto if wh_rex_set() => (false, "cli: WH_REX set".to_string()),
            RexSetting::Auto => match self.api.connect(true).await {
                Ok(_) => (true, "api".to_string()),
                Err(e) if no_common_revision(&e) => (false, "cli: no common revision".to_string()),
                Err(e) => (false, format!("cli: Rex's API didn't answer ({e:#})")),
            },
            // No fallback: a Rex that doesn't answer is the worker's fault,
            // shown by `in_use`.
            RexSetting::Api => {
                if let Err(e) = self.api.connect(true).await {
                    say!("worker: Rex's API didn't answer, and execution.rex is api: {e:#}");
                }
                (true, "api".to_string())
            }
        };
        self.set(api, why);
    }

    /// Under `auto` on the CLI with no stand-in, try Rex's API again now.
    /// The local follower calls it each minute while the `rex` CLI isn't
    /// installed: no `server.status` read can then show it a Rex that came
    /// up since the worker booted.
    pub async fn try_api_again(&self) {
        if self.setting() != RexSetting::Auto || wh_rex_set() || self.on_api() {
            return;
        }
        let _one = self.choosing.lock().await;
        self.decide().await;
    }

    /// The Api backend's connection, for a call or the local follower:
    /// `None` while the backend is Cli. A connection that's gone
    /// is made again, at most once per backoff (1 s, doubling to 30 s);
    /// under `auto`, the third reconnect in a row that fails falls back to
    /// the CLI until Rex restarts or the worker boots.
    pub async fn api_client(&self) -> Result<Option<::rex::Client>> {
        self.choose().await;
        if !self.on_api() {
            return Ok(None);
        }
        match self.api.connected().await {
            Ok(c) => Ok(Some(c)),
            Err(e) if self.setting() == RexSetting::Auto && self.api.failures() >= FALLBACK_AFTER => {
                say!("worker: Rex's API is gone ({e:#})");
                self.set(false, format!("cli: fell back after {FALLBACK_AFTER} failed reconnects"));
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    pub fn ids(&self) -> RexIds {
        self.ids.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Read `server.status` again: on each connection for the Api backend,
    /// whenever the hub's follower reconnects for the Cli backend.
    /// The ids before, when they changed: a new `instance_id` is a Rex
    /// restart or restore, and re-runs recovery. Under `auto` on the CLI, a
    /// new `instance_id` makes the backend's choice again.
    pub async fn refresh(&self) -> Result<Option<RexIds>> {
        self.choose().await;
        let now = match self.api_client().await? {
            Some(c) => status_ids(&c, self.api.0.waits.call).await?,
            None => {
                let v = self.cli.api(None, "server.status", &json!({})).await.context("reading Rex's server.status")?;
                RexIds { instance: v["host_id"].as_str().unwrap_or_default().to_string(), boot: v["instance_id"].as_str().unwrap_or_default().to_string() }
            }
        };
        let before = std::mem::replace(&mut *self.ids.lock().unwrap_or_else(|e| e.into_inner()), now.clone());
        let again = choose_again(self.setting(), wh_rex_set(), self.on_api(), &self.choice(|c| c.at_boot.clone()), &now.boot);
        if again {
            let _one = self.choosing.lock().await;
            self.decide().await;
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
            input: InputCaps { readiness: true, paste: true, keys: true, answers: vec![AgentApp::ClaudeCode, AgentApp::Agy] },
        }
    }

    /// Which panes another launch holds, for the look after a lost create
    /// reply (the worker's partition). Unset, it's the installed worker's.
    pub fn set_held(&self, held: Held) {
        *self.api.0.held.lock().unwrap_or_else(|e| e.into_inner()) = Some(held);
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
        let list = self.cli.session_list().await?;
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
            Ok(Some(c)) => return self.api.create(&c, req).await,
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
        let rex = &self.cli;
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
            None => self.cli.records(session, block).await,
        }
    }

    /// The pane's foreground process, read now (`com.superlogical.terminal.process`).
    pub async fn foreground(&self, session: &str, block: &str) -> Result<Option<Foreground>> {
        let v = match self.via().await? {
            Some(c) => api_block(&c, session, block, "process", json!({})).await?,
            None => self.cli.block_call(session, block, "process", &json!({})).await?,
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
                let text = within(self.api.0.waits.capture, term.format(params)).await.map_err(anyhow::Error::new).context("rex-rs com.superlogical.terminal.format")?;
                let all: Vec<&str> = text.trim_end_matches('\n').lines().collect();
                Ok(all[all.len().saturating_sub(lines)..].join("\n"))
            }
            None => self.cli.capture(session, block, lines).await,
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

    /// Paste `text` and press Enter, as `runtime::Runtime::submit_checked`
    /// does with `check: true`: one text per pane at a time, only into an
    /// agent between turns, never typed twice.
    pub async fn type_text(&self, session: &str, block: &str, text: &str) -> Typed {
        match self.via().await {
            Ok(Some(c)) => self.api.type_text(&c, session, block, text).await,
            Ok(None) => {
                let rt = crate::runtime::Runtime::Rex(self.cli.clone());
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
            Some(c) => match self.api.paste_and_enter(&c, session, block, text).await {
                Typed::Sent => Ok(()),
                Typed::Maybe(why) => Err(anyhow::Error::new(crate::runtime::MaybeTyped(why))),
                Typed::NotSent(why) => Err(anyhow!(why)),
            },
            None => crate::runtime::Runtime::Rex(self.cli.clone()).type_into_dialog(session, block, text).await,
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
                let typed = self.api.paste_and_enter_unlocked(&c, session, block, text).await;
                if matches!(typed, Typed::Sent) && crate::runtime::is_agy(&records) {
                    self.agy_send_now(session, block).await;
                }
                typed
            }
            Ok(None) => {
                let rt = crate::runtime::Runtime::Rex(self.cli.clone());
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
            None => self.cli.focus(session, block, window).await,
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
            None => self.cli.send_keys(session, block, keys).await,
        }
    }

    /// Cosmetic: never fails a launch.
    pub async fn rename(&self, session: &str, block: &str, name: &str) -> Result<()> {
        match self.via().await? {
            Some(c) => api_call(&c, "session.set_block_label", json!({ "session_id": session, "block_id": block, "label": name })).await.map(|_| ()),
            None => self.cli.rename_block(session, block, name).await,
        }
    }

    pub async fn close(&self, session: &str, block: &str) -> Result<()> {
        match self.via().await? {
            Some(c) => api_call(&c, "block.close", json!({ "session_id": session, "block_id": block })).await.map(|_| ()),
            None => self.cli.close_block(session, block).await,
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
/// plain keys, digits, and `ctrl+<letter>` / `alt+<letter>` (for `picker`'s
/// `ctrl+e` and Antigravity's `alt+m`).
fn key_event(name: &str) -> Option<KeyEvent> {
    const DIGITS: [&str; 10] = ["digit_0", "digit_1", "digit_2", "digit_3", "digit_4", "digit_5", "digit_6", "digit_7", "digit_8", "digit_9"];
    const TEXT: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
    const LETTERS: [&str; 26] = [
        "key_a", "key_b", "key_c", "key_d", "key_e", "key_f", "key_g", "key_h", "key_i", "key_j", "key_k", "key_l", "key_m", "key_n", "key_o", "key_p", "key_q", "key_r", "key_s",
        "key_t", "key_u", "key_v", "key_w", "key_x", "key_y", "key_z",
    ];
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

struct ApiInner {
    endpoint: std::result::Result<::rex::Endpoint, String>,
    client: Mutex<Option<::rex::Client>>,
    /// Each create in flight: key → the server `instance_id` it was sent to.
    keys: Mutex<BTreeMap<String, String>>,
    /// The names of the panes creates in flight are making, `session/label`,
    /// with how many: a name two have is no proof of either.
    names: Mutex<BTreeMap<String, usize>>,
    /// The connect under way, if one is, and when the next may be tried.
    conn: Mutex<Conn>,
    failures: std::sync::atomic::AtomicU32,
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
    Refused(String),
    /// The connection closed before the reply: maybe made.
    /// `outlived`: it was past its wait first, so it may still run there.
    Lost {
        why: String,
        outlived: bool,
    },
    /// Anything else that came after the request went in.
    Doubt(String),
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

    /// The connection, when it's open.
    pub fn current(&self) -> Option<::rex::Client> {
        self.0.client.lock().unwrap_or_else(|e| e.into_inner()).clone().filter(|c| !c.is_closed())
    }

    /// Connects or reconnects that failed in a row.
    pub fn failures(&self) -> u32 {
        self.0.failures.load(std::sync::atomic::Ordering::SeqCst)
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
        let old = self.0.client.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let r = match tokio::time::timeout(self.0.waits.connect, self.open(old.as_ref())).await {
            Ok(r) => r,
            Err(_) => Err(anyhow!("connecting to Rex took over {:?}", self.0.waits.connect)),
        };
        let out = {
            let mut st = self.conn();
            st.pending = None;
            match r {
                Ok((c, ids)) => {
                    *self.0.client.lock().unwrap_or_else(|e| e.into_inner()) = Some(c);
                    *self.0.ids.lock().unwrap_or_else(|e| e.into_inner()) = ids;
                    *self.0.last_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    self.0.failures.store(0, std::sync::atomic::Ordering::SeqCst);
                    (st.wait, st.next) = (None, None);
                    Ok(())
                }
                Err(e) => {
                    self.0.failures.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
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
    async fn create(&self, c: &::rex::Client, req: &CreateReq<'_>) -> CreateOutcome {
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
        let boot = self.0.ids.lock().unwrap_or_else(|e| e.into_inner()).boot.clone();
        let name = format!("{}/{}", req.session_label, req.label);
        if let Some(k) = req.idempotency_key {
            self.0.keys.lock().unwrap_or_else(|e| e.into_inner()).insert(k.to_string(), boot.clone());
        }
        self.naming(&name, true);
        let outcome = match self.send(c, &call).await {
            Sent::Made(o) => o,
            Sent::Refused(why) => CreateOutcome::NotCreated { why },
            Sent::Doubt(why) => CreateOutcome::Unknown { why },
            Sent::Lost { why, outlived } => self.after_loss(req, &call, session.as_deref(), &boot, why, !outlived).await,
        };
        self.naming(&name, false);
        if let Some(k) = req.idempotency_key {
            self.0.keys.lock().unwrap_or_else(|e| e.into_inner()).remove(k);
        }
        outcome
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
            Err(e) if refused(&e) => Sent::Refused(format!("{}: {e}", call.name())),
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
            Sent::Refused(e) | Sent::Lost { why: e, .. } | Sent::Doubt(e) => unknown(format!("sent again, it failed too ({e})")),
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

    async fn paste_and_enter(&self, c: &::rex::Client, session: &str, block: &str, text: &str) -> Typed {
        let _typing = match crate::runtime::Typing::wait(block).await {
            Ok(t) => t,
            Err(e) => return Typed::NotSent(format!("{e:#}")),
        };
        self.paste_and_enter_unlocked(c, session, block, text).await
    }

    async fn paste_and_enter_unlocked(&self, c: &::rex::Client, session: &str, block: &str, text: &str) -> Typed {
        let paste = json!({ "session_id": session, "block_id": block, "event": { "type": "paste", "payload": { "text": crate::runtime::plain(text) } } });
        match within(self.0.waits.call, c.call_raw("block.event", paste)).await {
            Ok(_) => {}
            Err(e) if refused(&e) => return Typed::NotSent(format!("block.event: {e}")),
            Err(e) => return Typed::Maybe(crate::runtime::MaybeTyped(format!("block.event: {e}")).to_string()),
        }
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
                Ok(()) => return Typed::Sent,
                Err(e) => last = format!("{e:#}"),
            }
        }
        Typed::Maybe(crate::runtime::PastedNoEnter(last).to_string())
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
