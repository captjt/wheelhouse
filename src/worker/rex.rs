//! The worker's runtime adapter (docs/fleet-v2.md §8.7): Rex only, reached
//! through one type, so the boundary WH-FLEET §9 asks for stays. M1 has its
//! Cli backend alone (§8.8): `crate::runtime::rex::Rex`, which spawns the
//! `rex` CLI and keeps M0's three create outcomes. The Api backend (rex-rs)
//! comes with the dependency in M2 (M2-B owns `Cargo.toml`).
//!
//! Calls take the pane's session as well as its block: the CLI needs both.
//! Nothing here runs under the hub's lock.

use anyhow::{Context, Result};
use serde_json::json;
use std::sync::Mutex;

use crate::execution::input::InputReadiness;
use crate::execution::journal::CreateOutcome;
use crate::execution::spec::AgentApp;
use crate::execution::wire::Place;
use crate::execution::worker::{CreateIdempotency, InputCaps, RuntimeCap, RuntimeKind};
use crate::mirror::Record;
use crate::runtime::rex::Rex;

/// Which backend `execution.rex` asks for. M1 runs Cli whatever it says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RexSetting {
    Auto,
    Api,
    #[default]
    Cli,
}

pub enum RexBackend {
    /// `crate::runtime::rex::Rex`: spawns the rex CLI. M1's only backend.
    Cli(Rex),
}

/// The local Rex server's ids (B5).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RexIds {
    /// `server.status.host_id`, stable across restarts: `RuntimeCap::instance`.
    pub instance: String,
    /// `server.status.instance_id`, new each time Rex starts: `RuntimeCap::boot`.
    pub boot: String,
}

pub struct RexAdapter {
    backend: RexBackend,
    ids: Mutex<RexIds>,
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

impl RexAdapter {
    /// The local Rex. `Api` and `Auto` fall back to Cli in M1: there's no
    /// rex-rs yet, so the worker's `RuntimeCap` says `create_idempotency: none`.
    pub fn open(_setting: RexSetting) -> RexAdapter {
        RexAdapter { backend: RexBackend::Cli(Rex::default()), ids: Mutex::new(RexIds::default()) }
    }

    fn cli(&self) -> &Rex {
        match &self.backend {
            RexBackend::Cli(r) => r,
        }
    }

    pub fn ids(&self) -> RexIds {
        self.ids.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Read `server.status` again. The Cli backend does it whenever the
    /// hub's follower reconnects (N5). The ids before, when they changed:
    /// a new `instance_id` is a Rex restart or restore, and re-runs §8.6.
    pub async fn refresh(&self) -> Result<Option<RexIds>> {
        let v = self.cli().api(None, "server.status", &json!({})).await.context("reading Rex's server.status")?;
        let now = RexIds { instance: v["host_id"].as_str().unwrap_or_default().to_string(), boot: v["instance_id"].as_str().unwrap_or_default().to_string() };
        let mut ids = self.ids.lock().unwrap_or_else(|e| e.into_inner());
        let before = std::mem::replace(&mut *ids, now.clone());
        Ok((before != now).then_some(before))
    }

    pub fn capability(&self) -> RuntimeCap {
        let ids = self.ids();
        RuntimeCap {
            kind: RuntimeKind::Rex,
            version: String::new(),
            instance: ids.instance,
            boot: ids.boot,
            create_idempotency: CreateIdempotency::None,
            coverage: true,
            input: InputCaps { readiness: true, paste: true, keys: true, answers: vec![AgentApp::ClaudeCode, AgentApp::Agy] },
        }
    }

    /// The session with this label in the local Rex, if there is one.
    async fn session(&self, label: &str) -> Result<Option<String>> {
        let list = self.cli().session_list().await?;
        Ok(list["sessions"].as_array().into_iter().flatten().find(|s| s["label"].as_str() == Some(label)).and_then(|s| s["session_id"].as_str().map(str::to_string)))
    }

    /// Open the wrapper in a new pane (§8.3 step 1): M0's three outcomes.
    /// A failure to find the session is a definite "not created": the
    /// create call was never made. Renaming is cosmetic, off the create's way.
    ///
    /// The session the mirror knows is used as it is, with no session list
    /// first: a list costs a Rex call on every start (P01, M1-F). A session
    /// closed since it was read makes Rex refuse the create, which is a
    /// definite no, so then the list is read and the create made once more.
    pub async fn create(&self, req: &CreateReq<'_>) -> CreateOutcome {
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
        let rex = self.cli();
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

    pub async fn records(&self, session: &str, block: &str) -> Result<Vec<Record>> {
        self.cli().records(session, block).await
    }

    /// The pane's foreground process, read now (`com.superlogical.terminal.process`).
    pub async fn foreground(&self, session: &str, block: &str) -> Result<Option<Foreground>> {
        let v = self.cli().block_call(session, block, "process", &json!({})).await?;
        let fg = &v["foreground"];
        Ok(fg["name"].as_str().map(|name| Foreground { name: name.to_string(), pid: fg["pid"].as_u64().and_then(|p| u32::try_from(p).ok()) }))
    }

    pub async fn capture(&self, session: &str, block: &str, lines: usize) -> Result<String> {
        self.cli().capture(session, block, lines).await
    }

    /// §8.5 step 1: the program status and the screen, classified.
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
        let rt = crate::runtime::Runtime::Rex(self.cli().clone());
        match rt.submit_checked(session, block, text, true).await {
            Ok(()) => Typed::Sent,
            Err(e) if crate::runtime::pasted(&e) => Typed::Maybe(format!("{e:#}")),
            Err(e) => Typed::NotSent(format!("{e:#}")),
        }
    }

    pub async fn keys(&self, session: &str, block: &str, keys: &[&str]) -> Result<()> {
        self.cli().send_keys(session, block, keys).await
    }

    /// Cosmetic: never fails a launch.
    pub async fn rename(&self, session: &str, block: &str, name: &str) -> Result<()> {
        self.cli().rename_block(session, block, name).await
    }

    pub async fn close(&self, session: &str, block: &str) -> Result<()> {
        self.cli().close_block(session, block).await
    }
}
