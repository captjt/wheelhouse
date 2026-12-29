//! The runtime: Rex, the terminal multiplexer Wheelhouse's agents run in.
//! This is the only way the hub reaches Rex; nothing outside `src/runtime/`
//! names its CLI.
//!
//! Rex provides the runtime verbs (docs/runtimes.md):
//!
//! - **identify**: which pane a process runs in, from its environment
//!   ([`pane_from_env`]).
//! - **observe**: a follower that keeps the hub's [`Mirror`] of its
//!   sessions, panes and their agents' status current ([`rex::follow`]).
//! - **deliver**: type text into a pane and submit it, or press keys.
//! - **lay out**: open, close, rename and show panes.
//!
//! [`Mirror`]: crate::mirror::Mirror

pub mod rex;

use anyhow::Result;
use serde::Serialize;

use crate::mirror::Record;

/// A runtime Wheelhouse knows (Rex).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Rex,
}

pub const ALL: [Kind; 1] = [Kind::Rex];

impl Kind {
    /// Its name in settings, ids and JSON: `rex`.
    pub fn name(self) -> &'static str {
        match self {
            Kind::Rex => "rex",
        }
    }

    /// Its name for people: `Rex`.
    pub fn title(self) -> &'static str {
        match self {
            Kind::Rex => "Rex",
        }
    }

    pub fn parse(s: &str) -> Option<Kind> {
        ALL.into_iter().find(|k| k.name() == s.trim().to_ascii_lowercase())
    }

    pub fn get(self) -> Runtime {
        match self {
            Kind::Rex => match crate::worker::rex::active_adapter() {
                Some(adapter) => Runtime::RexApi(adapter),
                None => Runtime::Rex(rex::Rex::default()),
            },
        }
    }
}

/// The runtime a pane or session id belongs to: Rex.
pub fn of(_id: &str) -> Kind {
    Kind::Rex
}

/// Where the pane `block` runs, as a host id (crate::hosts): `local` or `rex:<host>`.
pub fn host_id(block: &str) -> String {
    rex::host_of(block).map_or_else(|| "local".to_string(), |h| format!("rex:{h}"))
}

/// Note where an agent the record knows runs, from its `host`, so calls
/// about its pane go to its server before that server's follower has it.
pub fn note_host(block: &str, host: &str) {
    if let Some(h) = host.strip_prefix("rex:") {
        rex::remember(block, Some(h));
    }
}

/// The runtime of the pane or session `id`.
/// Local Rex panes route through the installed worker's `RexAdapter` (using
/// native `rex-rs` API when active), while `rex -S` remote hosts stay on CLI.
pub fn for_id(id: &str) -> Runtime {
    if rex::host_of(id).is_some() {
        return Runtime::Rex(rex::Rex::default());
    }
    of(id).get()
}

/// The pane this process runs in, as a pane id, from Rex's `REX_BLOCK`.
pub fn pane_from_env() -> Option<String> {
    std::env::var("REX_BLOCK").ok().filter(|v| !v.trim().is_empty())
}

/// Where Wheelhouse opens the agents it starts (`wh start`, Build, Review): Rex.
pub fn spawn_kind() -> Kind {
    Kind::Rex
}

/// One runtime's link, for the apps: `{connected, error, installed}`.
pub fn link_json(m: &crate::mirror::Mirror, k: Kind) -> serde_json::Value {
    let l = m.link(k);
    serde_json::json!({ "connected": l.connected, "error": l.error, "installed": l.installed })
}

/// Turn a follower's raw CLI/stream error into a short, plain sentence for
/// `/api/state` `runtimes[].error` (never raw CLI invocations or OS paths).
pub fn plain_link_error(k: Kind, raw: Option<&str>) -> String {
    let title = k.title();
    let lower = raw.unwrap_or("").to_ascii_lowercase();
    if lower.contains("missed events") {
        format!("{title} dropped events; reconnecting")
    } else if lower.contains("took over") || lower.contains("timed out") {
        format!("{title} didn't answer in time")
    } else if lower.contains("isn't running")
        || lower.contains("not running")
        || lower.contains("unavailable")
        || lower.contains("connection refused")
        || lower.contains("no such file")
        || lower.contains("session.list")
        || lower.contains("server not running")
    {
        format!("{title} isn't running")
    } else if lower.is_empty() || lower.contains("event stream ended") {
        format!("Lost connection to {title}")
    } else {
        format!("Can't reach {title} right now")
    }
}

/// Redact credentials and high-entropy tokens from runtime stderr/output
/// before logging or surfacing disconnect diagnostics.
pub fn redact_secrets(input: &str) -> String {
    let mut s = redact_url_userinfo(input);
    s = redact_auth_headers(&s);
    s = redact_kv_secrets(&s);
    s = redact_long_tokens(&s);
    redact_fleet_secrets(&s)
}

/// Fleet v2's own secrets, wherever they are: an
/// invite code (`whinv1_`), a run token (`whrun1_`), a sandbox
/// credential (`whsbx1.`), and an owner client token (`whown1_`), each to the
/// end of its token.
pub const FLEET_SECRET_PREFIXES: [&str; 4] = ["whinv1_", "whrun1_", "whsbx1.", "whown1_"];

fn redact_fleet_secrets(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    loop {
        let next = FLEET_SECRET_PREFIXES.iter().filter_map(|p| rest.find(p)).min();
        let Some(at) = next else { break };
        out.push_str(&rest[..at]);
        out.push_str("[redacted]");
        let after = &rest[at..];
        let end = after.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '='))).unwrap_or(after.len());
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

fn redact_url_userinfo(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find("://") {
        let after = &rest[idx + 3..];
        let end = after.find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')' | ']' | '}')).unwrap_or(after.len());
        let auth_part = &after[..end];
        let slash = auth_part.find('/').unwrap_or(auth_part.len());
        if let Some(at) = auth_part[..slash].rfind('@') {
            out.push_str(&rest[..idx + 3]);
            out.push_str("[redacted]");
            out.push_str(&after[at..end]);
            rest = &after[end..];
        } else {
            out.push_str(&rest[..idx + 3]);
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn redact_auth_headers(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let lower = input.to_ascii_lowercase();
    let mut i = 0;
    while i < input.len() {
        let boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if boundary && lower[i..].starts_with("authorization:") {
            let mut pos = i + "authorization:".len();
            while pos < input.len() && bytes[pos].is_ascii_whitespace() && bytes[pos] != b'\n' && bytes[pos] != b'\r' {
                pos += 1;
            }
            // Keep recognized auth scheme word (Bearer, Basic, Token, ApiKey), redact credential after it.
            let scheme = ["bearer ", "basic ", "token ", "apikey "].iter().find(|s| lower[pos..].starts_with(**s)).copied();
            if let Some(sc) = scheme {
                pos += sc.len();
                while pos < input.len() && (bytes[pos] == b' ' || bytes[pos] == b'\t') {
                    pos += 1;
                }
            }
            out.push_str(&input[i..pos]);
            let rest = &input[pos..];
            let tok_len = rest.find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | ')' | ']' | '}')).unwrap_or(rest.len());
            if tok_len > 0 {
                out.push_str("[redacted]");
                i = pos + tok_len;
                continue;
            }
        }
        let matched = ["bearer ", "basic "].iter().find(|p| lower[i..].starts_with(**p)).copied();
        if boundary && let Some(prefix) = matched {
            let p_end = i + prefix.len();
            out.push_str(&input[i..p_end]);
            let rest = &input[p_end..];
            let tok_len = rest.find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | ')' | ']' | '}')).unwrap_or(rest.len());
            if tok_len > 0 {
                out.push_str("[redacted]");
                i = p_end + tok_len;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_kv_secrets(input: &str) -> String {
    // Specific secret-ish names only (bare `key` would eat harmless `key=enter` / `key=build.max_tasks`).
    const KEYS: &[&str] = &[
        "x-api-key", "api_key", "api-key", "apikey", "access_token", "refresh_token", "auth_token", "id_token", "client_secret", "private_key", "secret_key", "signing_key",
        "password", "passwd", "secret", "token",
    ];
    let mut out = String::with_capacity(input.len());
    let lower = input.to_ascii_lowercase();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < input.len() {
        let mut hit = None;
        for k in KEYS {
            if !lower[i..].starts_with(k) {
                continue;
            }
            let quoted_key = i > 0 && (bytes[i - 1] == b'"' || bytes[i - 1] == b'\'');
            let before_ok = quoted_key || i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || matches!(bytes[i - 1], b'_' | b'-'));
            if !before_ok {
                continue;
            }
            let mut pos = i + k.len();
            if quoted_key {
                if pos < bytes.len() && bytes[pos] == bytes[i - 1] {
                    pos += 1;
                } else {
                    continue;
                }
            }
            // Skip optional horizontal whitespace before `=` or `:`.
            while pos < bytes.len() && (bytes[pos] == b' ' || bytes[pos] == b'\t') {
                pos += 1;
            }
            if pos >= bytes.len() || !(bytes[pos] == b'=' || bytes[pos] == b':') {
                continue;
            }
            let sep = bytes[pos];
            pos += 1;
            // Don't treat URL schemes like `token://` as `k: v`.
            if sep == b':' && pos + 1 < bytes.len() && &bytes[pos..pos + 2] == b"//" {
                continue;
            }
            while pos < bytes.len() && (bytes[pos] == b' ' || bytes[pos] == b'\t') {
                pos += 1;
            }
            let val_quote = if pos < bytes.len() && (bytes[pos] == b'"' || bytes[pos] == b'\'') {
                let q = bytes[pos];
                pos += 1;
                Some(q)
            } else {
                None
            };
            hit = Some((pos, val_quote));
            break;
        }
        if let Some((val_start, val_quote)) = hit {
            out.push_str(&input[i..val_start]);
            let rest = &input[val_start..];
            let val_len = match val_quote {
                Some(q) => rest.find(q as char).unwrap_or(rest.len()),
                None => rest.find(|c: char| c.is_whitespace() || matches!(c, '&' | ';' | ',' | '"' | '\'' | ')' | ']' | '}')).unwrap_or(rest.len()),
            };
            if val_len > 0 {
                out.push_str("[redacted]");
                i = val_start + val_len;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_secret_token(word: &str) -> bool {
    let trimmed = word.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | '.' | ':' | '(' | ')' | '[' | ']' | '{' | '}'));
    // Known provider secret prefixes at any realistic length.
    if trimmed.len() >= 12 && ["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_", "sk-ant-", "sk-proj-", "lin_api_", "xoxb-", "xoxp-"].iter().any(|p| trimmed.starts_with(p)) {
        return true;
    }
    // Require 64+ hex digits so 40-char git SHAs and 32-char hashes stay readable.
    if trimmed.len() >= 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return true;
    }
    if trimmed.len() >= 36 && trimmed.starts_with("eyJ") && trimmed.contains('.') {
        return true;
    }
    if trimmed.len() >= 40
        && !trimmed.starts_with('/')
        && !trimmed.starts_with("~/")
        && !trimmed.contains("://")
        && trimmed.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'_' | b'-'))
    {
        let has_digit = trimmed.bytes().any(|b| b.is_ascii_digit());
        let has_upper = trimmed.bytes().any(|b| b.is_ascii_uppercase());
        let has_lower = trimmed.bytes().any(|b| b.is_ascii_lowercase());
        let has_pad = trimmed.ends_with('=');
        let slash_count = trimmed.bytes().filter(|&b| b == b'/').count();
        if (has_pad || (has_digit && has_upper && has_lower)) && slash_count <= 3 {
            return true;
        }
    }
    false
}

fn redact_long_tokens(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let ch = input[i..].chars().next().unwrap();
        if ch.is_whitespace() {
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        let end = input[i..].find(char::is_whitespace).map(|n| i + n).unwrap_or(input.len());
        let word = &input[i..end];
        if let Some(eq) = word.find('=')
            && eq > 0
            && word[..eq].bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            && is_secret_token(&word[eq + 1..])
        {
            out.push_str(&word[..=eq]);
            out.push_str("[redacted]");
        } else if is_secret_token(word) {
            out.push_str("[redacted]");
        } else {
            out.push_str(word);
        }
        i = end;
    }
    out
}

/// Drain a runtime follower's stderr in the background so it never blocks
/// the child, logging non-empty lines (capped and credential-redacted) and
/// keeping the last line so a lost stream says why it ended.
pub(crate) fn drain_stderr(name: String, stderr: tokio::process::ChildStderr) -> (tokio::task::JoinHandle<()>, std::sync::Arc<std::sync::Mutex<Option<String>>>) {
    let last = std::sync::Arc::new(std::sync::Mutex::new(None));
    let out = last.clone();
    let task = tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut lines = BufReader::new(stderr).lines();
        let mut logged = 0usize;
        while let Ok(Some(line)) = lines.next_line().await {
            let clean: String = redact_secrets(plain(&line).trim()).chars().take(400).collect();
            if clean.is_empty() {
                continue;
            }
            *out.lock().unwrap_or_else(|e| e.into_inner()) = Some(clean.clone());
            if logged < 20 {
                say!("{name} stderr: {clean}");
                logged += 1;
            }
        }
    });
    (task, last)
}

/// Every runtime, for the apps and `wh status`: its name, whether it's
/// followed, how many agents run in it, and whether new agents open there.
pub fn status(m: &crate::mirror::Mirror) -> serde_json::Value {
    status_with_spawn(m, spawn_kind())
}

/// Pure in-memory runtime status using a pre-resolved `spawn` kind (no disk
/// I/O, safe to call under the hub lock).
pub fn status_with_spawn(m: &crate::mirror::Mirror, spawn: Kind) -> serde_json::Value {
    ALL.iter()
        .map(|&k| {
            let mut v = link_json(m, k);
            v["name"] = k.name().into();
            v["title"] = k.title().into();
            v["agents"] = m.panes.values().filter(|p| p.runtime == k && p.is_agent()).count().into();
            v["spawn"] = (k == spawn).into();
            v
        })
        .collect()
}

/// A new pane, as its runtime made it.
#[derive(Debug, Clone)]
pub struct Created {
    pub session_id: String,
    pub window_id: Option<String>,
    pub block_id: String,
}

/// Where a new pane goes in its session.
pub enum Place<'a> {
    /// A tab of its own.
    Tab,
    /// Beside another pane, in its tab: `right`, `left`, `up`, `down`.
    /// A runtime that can't choose a side puts it where it puts splits.
    Beside { anchor: &'a str, dir: &'a str },
}

/// A key, by the names Wheelhouse uses everywhere: `enter`, `escape`,
/// `tab`, `up`, `down`, or one character such as `1`. Each runtime spells
/// them its own way.
pub type Key<'a> = &'a str;

/// The runtime adapter (Rex: pure CLI, or the worker's `RexAdapter` which uses
/// native `rex-rs` API for local panes when active and falls back to CLI).
#[derive(Clone, Debug)]
pub enum Runtime {
    Rex(rex::Rex),
    RexApi(crate::worker::rex::RexAdapter),
}

impl Runtime {
    /// Whether `(session, block)` belongs to a `rex -S` remote Rex host rather
    /// than this Mac's local Rex server.
    fn is_remote_host(session: &str, block: &str) -> bool {
        rex::host_of(block).is_some() || rex::host_of(session).is_some()
    }

    pub fn kind(&self) -> Kind {
        match self {
            Runtime::Rex(_) | Runtime::RexApi(_) => Kind::Rex,
        }
    }

    /// Paste `text` (without Enter), routing local panes through `RexAdapter`
    /// when active and `rex -S` hosts through the CLI.
    pub async fn paste(&self, session: &str, block: &str, text: &str) -> Result<()> {
        match self {
            Runtime::RexApi(a) if !Self::is_remote_host(session, block) => a.paste(session, block, text).await,
            Runtime::RexApi(_) => rex::Rex::default().paste(session, block, text).await,
            Runtime::Rex(r) => r.paste(session, block, text).await,
        }
    }

    /// Paste `text` and press Enter while the caller already holds [`Typing`].
    async fn paste_and_enter(&self, session: &str, block: &str, text: &str) -> Result<()> {
        match self {
            Runtime::RexApi(a) if !Self::is_remote_host(session, block) => a.submit_unlocked(session, block, text).await,
            Runtime::RexApi(_) => rex::Rex::default().submit(session, block, text).await,
            Runtime::Rex(r) => r.submit(session, block, text).await,
        }
    }

    /// Type `text` into the pane the way a person pastes it (no keys in it,
    /// newlines that don't submit early), then press Enter. Only one text
    /// goes into a pane at a time, from anywhere in the hub, so two never
    /// land in one prompt. `check`: read the pane from its runtime first,
    /// and type only if an agent there is between turns now (not a shell
    /// left behind by one that died, whatever the mirror last saw).
    pub async fn submit_checked(&self, session: &str, block: &str, text: &str, check: bool) -> Result<()> {
        let _typing = Typing::wait(block).await?;
        if check {
            between_turns(&self.records(session, block).await?)?;
        }
        let text = plain(text);
        self.paste_and_enter(session, block, &text).await
    }

    pub async fn submit(&self, session: &str, block: &str, text: &str) -> Result<()> {
        self.submit_checked(session, block, text, true).await
    }

    /// Like [`Runtime::submit`], for an agent whose own Stop hook said its
    /// turn ended while its runtime still says working (Claude Code with a
    /// background task running): read from its runtime first, and typed
    /// only into that agent at its prompt, never over a prompt it's
    /// waiting on, never into a shell.
    /// Its screen must show no turn under way either (another Stop hook
    /// can keep the turn going, and says nothing the hub hears), and `still`
    /// must hold after the wait: the hub's word that the turn it saw end is
    /// the last one.
    pub async fn submit_after_turn(&self, session: &str, block: &str, text: &str, still: impl Fn() -> bool) -> Result<()> {
        let _typing = Typing::wait(block).await?;
        let records = self.records(session, block).await?;
        if between_turns(&records).is_err() {
            at_prompt_with_background(&records)?;
            let screen = self.capture(session, block, 40).await?;
            if !claude_at_prompt(&screen) {
                anyhow::bail!("Claude Code's screen shows a turn under way");
            }
        }
        if !still() {
            anyhow::bail!("a turn started since");
        }
        let text = plain(text);
        self.paste_and_enter(session, block, &text).await
    }

    /// Type `text` into a dialog the agent is waiting on (its question's
    /// box for your own words), then press Enter: the agent is blocked, by
    /// design, so nothing checks that it isn't. Only `crate::picker` calls
    /// this, after its own guard.
    pub async fn type_into_dialog(&self, session: &str, block: &str, text: &str) -> Result<()> {
        let _typing = Typing::wait(block).await?;
        let text = plain(text);
        self.paste_and_enter(session, block, &text).await
    }

    /// Type `text` into an agent at work, for it to read at its next step:
    /// read from its runtime first, one text at a time, never into a prompt
    /// it's waiting on.
    pub async fn steer(&self, session: &str, block: &str, text: &str) -> Result<()> {
        let _typing = Typing::wait(block).await?;
        let records = self.records(session, block).await?;
        can_steer(&records)?;
        let text = plain(text);
        self.paste_and_enter(session, block, &text).await?;
        if is_agy(&records) {
            self.agy_send_now(session, block).await;
        }
        Ok(())
    }

    /// Antigravity queues what's typed while it works, under its prompt
    /// ("▸ … (alt+m to send immediately)"), for when the turn ends; Alt+M
    /// hands it to the agent at its next step. Pressed only once the screen
    /// shows it queued and the agent, read again, is still at work and not
    /// waiting on a prompt (where Alt+M, an Esc and an m to some
    /// terminals, could answer it): a turn that ended meanwhile took it as
    /// a prompt already. Otherwise it stays queued for the turn's end.
    async fn agy_send_now(&self, session: &str, block: &str) {
        for wait in [100, 200, 300, 400, 500] {
            tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
            let Ok(screen) = self.capture(session, block, 40).await else { continue };
            if !agy_queued(&screen) {
                continue;
            }
            let working = self
                .records(session, block)
                .await
                .is_ok_and(|r| can_steer(&r).is_ok() && r.iter().find(|r| r.is_root()).is_some_and(|r| matches!(r.state.as_str(), "working" | "starting")));
            if !working {
                say!("{block}: Antigravity stopped working or is asking something; the message stays queued for its turn's end");
            } else if let Err(e) = self.keys(session, block, &["alt+m"]).await {
                say!("{block}: the message is queued for the turn's end; Alt+M didn't go in: {e:#}");
            }
            return;
        }
        say!("{block}: Antigravity didn't show the message queued; it goes in when the turn ends");
    }

    pub async fn keys(&self, session: &str, block: &str, keys: &[Key<'_>]) -> Result<()> {
        match self {
            Runtime::RexApi(a) if !Self::is_remote_host(session, block) => a.keys(session, block, keys).await,
            Runtime::RexApi(_) => rex::Rex::default().send_keys(session, block, keys).await,
            Runtime::Rex(r) => r.send_keys(session, block, keys).await,
        }
    }

    /// The last `lines` lines of the pane, as plain text.
    pub async fn capture(&self, session: &str, block: &str, lines: usize) -> Result<String> {
        match self {
            Runtime::RexApi(a) if !Self::is_remote_host(session, block) => a.capture(session, block, lines).await,
            Runtime::RexApi(_) => rex::Rex::default().capture(session, block, lines).await,
            Runtime::Rex(r) => r.capture(session, block, lines).await,
        }
    }

    /// The last `lines` lines of the pane, preserving ANSI VT control sequences.
    pub async fn capture_vt(&self, session: &str, block: &str, lines: usize) -> Result<String> {
        match self {
            Runtime::RexApi(a) if !Self::is_remote_host(session, block) => a.capture_vt(session, block, lines).await,
            Runtime::RexApi(_) => rex::Rex::default().capture_vt(session, block, lines).await,
            Runtime::Rex(r) => r.capture_vt(session, block, lines).await,
        }
    }

    /// The pane's status records, read from the runtime now rather than
    /// from the mirror (the approval guard).
    pub async fn records(&self, session: &str, block: &str) -> Result<Vec<Record>> {
        match self {
            Runtime::RexApi(a) if !Self::is_remote_host(session, block) => a.records(session, block).await,
            Runtime::RexApi(_) => rex::Rex::default().records(session, block).await,
            Runtime::Rex(r) => r.records(session, block).await,
        }
    }

    /// Open `argv` in a pane labelled `label`, in `cwd`, without taking
    /// focus: in the session `session` (an id), or a new session named
    /// `name` when it's `None`. `on`: another Rex server to open it on, none
    /// for this Mac. An error is a definite "not created", unless it's
    /// [`MaybeCreated`] ([`maybe_created`]): then the pane may be open.
    /// Naming it after it's made never fails the open.
    #[allow(clippy::too_many_arguments)]
    pub async fn open(&self, session: Option<&str>, name: &str, label: &str, cwd: &str, argv: &[String], place: Place<'_>, on: Option<&str>) -> Result<Created> {
        let remote_session = session.is_some_and(|s| rex::host_of(s).is_some());
        if let Runtime::RexApi(a) = self
            && on.is_none()
            && !remote_session
        {
            let (wire_place, anchor) = match place {
                Place::Tab => (crate::execution::wire::Place::Tab, None),
                Place::Beside { anchor, dir } => (
                    crate::execution::wire::Place::Beside { anchor: crate::execution::ids::BindingId(crate::execution::ids::Id128::from_bytes([0; 16])), dir: dir.to_string() },
                    Some(anchor),
                ),
            };
            let req = crate::worker::rex::CreateReq { session_label: name, session, label, cwd, argv, place: &wire_place, anchor, idempotency_key: None };
            return match a.create(&req).await {
                crate::execution::journal::CreateOutcome::Created { session, window, block } => {
                    rex::remember(&session, None);
                    rex::remember(&block, None);
                    Ok(Created { session_id: session, window_id: window, block_id: block })
                }
                crate::execution::journal::CreateOutcome::Unknown { why } => Err(MaybeCreated(why).into()),
                crate::execution::journal::CreateOutcome::Pending => Err(MaybeCreated("Rex create did not settle".into()).into()),
                crate::execution::journal::CreateOutcome::NotCreated { why } => Err(anyhow::anyhow!(why)),
            };
        }
        let r = match (self, on) {
            (_, Some(h)) => rex::Rex::on(Some(h)),
            (Runtime::Rex(r), None) => r.clone(),
            (Runtime::RexApi(_), None) => rex::Rex::default(),
        };
        let c = match session {
            Some(sid) => {
                let split = match place {
                    Place::Tab => None,
                    Place::Beside { anchor, dir } => Some((dir, anchor)),
                };
                r.run_in(sid, label, cwd, argv, split).await?
            }
            None => {
                let a: Vec<&str> = argv.iter().map(String::as_str).collect();
                r.start(None, name, label, cwd, &a).await?
            }
        };
        // Calls about it go to its server from now on: the one it
        // was opened on, or the one its session was already on.
        let server = r.server.clone().or_else(|| rex::host_of(&c.session_id));
        rex::remember(&c.session_id, server.as_deref());
        rex::remember(&c.block_id, server.as_deref());
        Ok(c)
    }

    pub async fn close(&self, session: &str, block: &str) -> Result<()> {
        match self {
            Runtime::RexApi(a) if !Self::is_remote_host(session, block) => a.close(session, block).await,
            Runtime::RexApi(_) => rex::Rex::default().close_block(session, block).await,
            Runtime::Rex(r) => r.close_block(session, block).await,
        }
    }

    /// Name a pane, so others reach it by that name.
    pub async fn rename(&self, session: &str, block: &str, name: &str) -> Result<()> {
        match self {
            Runtime::RexApi(a) if !Self::is_remote_host(session, block) => a.rename(session, block, name).await,
            Runtime::RexApi(_) => rex::Rex::default().rename_block(session, block, name).await,
            Runtime::Rex(r) => r.rename_block(session, block, name).await,
        }
    }

    /// Bring the pane to the front in Rex.
    pub async fn focus(&self, session: &str, block: &str, window: Option<&str>) -> Result<()> {
        match self {
            Runtime::RexApi(a) if !Self::is_remote_host(session, block) => a.focus(session, block, window).await,
            Runtime::RexApi(_) => rex::Rex::default().focus(session, block, window).await,
            Runtime::Rex(r) => r.focus(session, block, window).await,
        }
    }
}

/// Text that's only text when typed into a terminal: no escape sequences
/// (which could end a bracketed paste and type keys), no other control
/// characters but newlines and tabs, and carriage returns as newlines.
pub fn plain(text: &str) -> String {
    text.replace("\r\n", "\n")
        .chars()
        .map(|c| if c == '\r' { '\n' } else { c })
        .filter(|&c| c == '\n' || c == '\t' || !(c.is_control() || ('\u{80}'..='\u{9f}').contains(&c)))
        .collect()
}

/// The most of a pane's screen returned by [`screen_text`]: its last 64 KiB.
pub const MAX_SCREEN: usize = 64 << 10;
const MAX_TEXT_CAP: usize = 4 << 20;

/// Text from a pane or remote payload as plain text only: whole escape
/// sequences removed (CSI, OSC and the other string commands, nF, the rest,
/// 7- and 8-bit alike), then every control character except newline and tab,
/// and every hidden formatting character. A string command left open ends at
/// the line's end, so it never hides what follows.
pub fn only_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_TEXT_CAP));
    let mut it = raw.chars().peekable();
    // A CSI's parameters and intermediates, then its final byte if there is one.
    let csi = |it: &mut std::iter::Peekable<std::str::Chars<'_>>| {
        while it.next_if(|n| ('\u{20}'..='\u{3f}').contains(n)).is_some() {}
        it.next_if(|n| ('\u{40}'..='\u{7e}').contains(n));
    };
    // A string command (OSC, DCS, SOS, PM, APC), up to BEL or ST, or the line's end.
    let string = |it: &mut std::iter::Peekable<std::str::Chars<'_>>| {
        while let Some(n) = it.next_if(|n| *n != '\n') {
            if n == '\u{7}' || n == '\u{9c}' || (n == '\u{1b}' && it.next_if_eq(&'\\').is_some()) {
                break;
            }
        }
    };
    while let Some(c) = it.next() {
        match c {
            '\u{1b}' => match it.next_if(|n| *n != '\n') {
                Some('[') => csi(&mut it),
                Some(']' | 'P' | 'X' | '^' | '_') => string(&mut it),
                // nF (ESC ( B and the like): intermediates, then a final byte.
                Some(n) if ('\u{20}'..='\u{2f}').contains(&n) => {
                    while it.next_if(|n| ('\u{20}'..='\u{2f}').contains(n)).is_some() {}
                    it.next_if(|n| *n != '\n');
                }
                // Any other escape: it and the one character it takes.
                _ => {}
            },
            '\u{9b}' => csi(&mut it),
            '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => string(&mut it),
            _ => out.push(c),
        }
    }
    plain(&out).chars().filter(|c| !crate::approve::hidden(*c)).collect()
}

/// A pane's screen as [`only_text`], bounded to its last [`MAX_SCREEN`] bytes.
pub fn screen_text(raw: &str) -> String {
    let clean = only_text(raw);
    if clean.len() <= MAX_SCREEN {
        return clean;
    }
    let mut start = clean.len() - MAX_SCREEN;
    while !clean.is_char_boundary(start) {
        start += 1;
    }
    clean[start..].to_string()
}

/// A pane's screen preserving ANSI VT escapes, bounded to its last [`MAX_SCREEN`]
/// bytes. When truncating, advances past the next newline so neither UTF-8
/// characters nor escape sequences are split mid-sequence.
pub fn screen_vt(raw: &str) -> String {
    if raw.len() <= MAX_SCREEN {
        return raw.to_string();
    }
    let mut start = raw.len() - MAX_SCREEN;
    while !raw.is_char_boundary(start) {
        start += 1;
    }
    if let Some(nl) = raw[start..].find('\n') {
        start += nl + 1;
    }
    raw[start..].to_string()
}

/// Whether a pane's records, read now, are an agent between turns: its root
/// record idle or done, from an agent (by the same names the mirror knows:
/// Rex calls Antigravity `antigravity`).
pub fn between_turns(records: &[Record]) -> Result<()> {
    let root = records.iter().find(|r| r.is_root());
    let agent = |r: &Record| r.effective_app.as_deref().or(r.app.as_deref()).map(crate::mirror::canonical_app).is_none_or(crate::mirror::is_agent_app);
    if root.is_some_and(|r| matches!(r.state.as_str(), "idle" | "done") && agent(r)) {
        return Ok(());
    }
    anyhow::bail!("the pane isn't an agent between turns now ({})", root.map_or("no status", |r| r.state.as_str()))
}

/// Whether a pane's records, read now, can be Claude Code at its prompt
/// with a background task running: its root record working, Claude Code's,
/// and nothing waiting on a prompt. Only with its Stop hook's word that the
/// turn ended ([`Runtime::submit_after_turn`]).
pub fn at_prompt_with_background(records: &[Record]) -> Result<()> {
    let root = records.iter().find(|r| r.is_root());
    let app = root.and_then(|r| r.effective_app.as_deref().or(r.app.as_deref())).map(crate::mirror::canonical_app);
    let waiting = records.iter().any(|r| r.state == "blocked");
    match root {
        Some(r) if !waiting && app == Some("claude-code") && r.state == "working" => Ok(()),
        _ => anyhow::bail!("the pane isn't an agent between turns now ({})", root.map_or("no status", |r| r.state.as_str())),
    }
}

/// Whether Claude Code's screen shows it at its prompt: under the input
/// box's last rule, its footer, and no "esc to interrupt" (shown while a
/// turn is under way). A screen it can't make out isn't one at its prompt.
pub fn claude_at_prompt(screen: &str) -> bool {
    let rule = |l: &str| {
        let t = l.trim();
        t.chars().count() >= 8 && t.chars().all(|c| c == '─')
    };
    let lines: Vec<&str> = screen.lines().map(str::trim_end).collect();
    let Some(last) = lines.iter().rposition(|l| rule(l)) else { return false };
    // The input box: a rule, the `❯` line(s), the rule found.
    let input = lines[..last].iter().rev().take_while(|l| !rule(l)).count();
    let top = last.checked_sub(input + 1);
    if input == 0 || top.is_none_or(|t| !rule(lines[t])) {
        return false;
    }
    !lines[last + 1..].iter().any(|l| l.contains("esc to interrupt"))
}

/// Agents that take what's typed while they work, and read it at their
/// next step: steering. Others get it when the turn ends. Antigravity
/// takes it with Alt+M ([`Runtime::steer`]).
pub fn steers(app: &str) -> bool {
    matches!(crate::mirror::canonical_app(app), "claude-code" | "codex" | "agy")
}

/// Whether a pane's root record is Antigravity's.
pub(crate) fn is_agy(records: &[Record]) -> bool {
    records.iter().find(|r| r.is_root()).and_then(|r| r.effective_app.as_deref().or(r.app.as_deref())).is_some_and(|a| crate::mirror::canonical_app(a) == "agy")
}

/// Whether Antigravity's screen shows a message queued under its prompt,
/// waiting for Alt+M: the hint ends the line right over the input box's
/// rule, and the message (wrapped or not) starts with `▸` over it. The
/// same words printed anywhere else on the screen don't count.
pub(crate) fn agy_queued(screen: &str) -> bool {
    let rule = |l: &str| {
        let t = l.trim();
        t.chars().count() >= 8 && t.chars().all(|c| c == '─')
    };
    let lines: Vec<&str> = screen.lines().map(str::trim_end).collect();
    // The input box: a rule, the `>` line, a rule, then only its footer.
    let Some(top) = (1..lines.len().saturating_sub(1)).rev().find(|&i| rule(lines[i]) && lines[i + 1].starts_with('>') && lines.get(i + 2).is_some_and(|l| rule(l))) else {
        return false;
    };
    if !lines[top - 1].ends_with("(alt+m to send immediately)") {
        return false;
    }
    lines[..top].iter().rev().take(12).take_while(|l| !rule(l) && !l.trim().is_empty()).any(|l| l.starts_with('▸'))
}

/// Whether a pane's records, read now, are an agent that can be steered:
/// at work (or between turns), never waiting on a prompt of its own.
pub fn can_steer(records: &[Record]) -> Result<()> {
    let root = records.iter().find(|r| r.is_root());
    let app = root.and_then(|r| r.effective_app.as_deref().or(r.app.as_deref())).unwrap_or("");
    let waiting = records.iter().any(|r| r.state == "blocked");
    match root {
        Some(r) if !waiting && steers(app) && matches!(r.state.as_str(), "working" | "starting" | "idle" | "done") => Ok(()),
        _ => anyhow::bail!("the agent can't take a message now ({})", root.map_or("no status", |r| r.state.as_str())),
    }
}

/// The panes being typed into now: one text at a time per pane.
static TYPING: std::sync::Mutex<std::collections::BTreeSet<String>> = std::sync::Mutex::new(std::collections::BTreeSet::new());

pub struct Typing(String);

impl Typing {
    pub fn take(block: &str) -> Option<Self> {
        TYPING.lock().unwrap_or_else(|e| e.into_inner()).insert(block.to_string()).then(|| Typing(block.to_string()))
    }

    /// Wait (a few seconds at most) for the pane to be free.
    pub async fn wait(block: &str) -> Result<Self> {
        for _ in 0..50 {
            if let Some(t) = Self::take(block) {
                return Ok(t);
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        anyhow::bail!("something else is being typed into that pane")
    }
}

impl Drop for Typing {
    fn drop(&mut self) {
        TYPING.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.0);
    }
}

/// The text went in, but Enter didn't: it's waiting in the agent's box.
/// Typing it again would put it there twice, so it isn't tried again.
#[derive(Debug)]
pub struct PastedNoEnter(pub String);

impl std::fmt::Display for PastedNoEnter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "it was pasted, but Enter didn't go in ({}): press Enter in the pane", self.0)
    }
}

impl std::error::Error for PastedNoEnter {}

/// A paste/send timed out or failed after reaching the runtime: the text may
/// already be in the terminal, so it isn't tried again.
#[derive(Debug)]
pub struct MaybeTyped(pub String);

impl std::fmt::Display for MaybeTyped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "it may have been typed into the pane before the runtime failed ({}): check the pane before sending again", self.0)
    }
}

impl std::error::Error for MaybeTyped {}

/// Whether an error from typing means don't type it again.
pub fn pasted(e: &anyhow::Error) -> bool {
    e.downcast_ref::<PastedNoEnter>().is_some() || e.downcast_ref::<MaybeTyped>().is_some()
}

/// A call that makes a pane failed after it reached the runtime: it timed
/// out, its reply didn't read, or the runtime failed without saying it
/// refused first. The pane may be open, with its task, so it isn't opened
/// again. A Rex open has three outcomes: created (its ids), not created
/// (any other error), and this one, unknown.
#[derive(Debug)]
pub struct MaybeCreated(pub String);

impl std::fmt::Display for MaybeCreated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "it may have opened before the runtime failed ({}): look for its pane before starting it again", self.0)
    }
}

impl std::error::Error for MaybeCreated {}

/// Whether an error from opening a pane means it may be open anyway.
pub fn maybe_created(e: &anyhow::Error) -> bool {
    e.downcast_ref::<MaybeCreated>().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_agent_between_turns_is_typed_into() {
        let rec = |state: &str, app: Option<&str>| Record { state: state.into(), app: app.map(str::to_string), ..Default::default() };
        for app in ["claude-code", "codex", "agy", "antigravity"] {
            assert!(between_turns(&[rec("idle", Some(app))]).is_ok(), "{app}");
        }
        assert!(between_turns(&[rec("done", None)]).is_ok());
        assert!(between_turns(&[rec("working", Some("claude-code"))]).is_err());
        assert!(between_turns(&[rec("blocked", Some("claude-code"))]).is_err());
        assert!(between_turns(&[rec("idle", Some("zsh"))]).is_err(), "not an agent");
        assert!(between_turns(&[]).is_err(), "no status: a shell");
    }

    #[test]
    fn only_agents_that_take_it_are_steered_at_work() {
        let rec = |state: &str, app: &str| Record { state: state.into(), app: Some(app.into()), ..Default::default() };
        // Claude Code at its prompt with a background task (its Stop hook's
        // word): only Claude Code at work, never one waiting on a prompt.
        assert!(at_prompt_with_background(&[rec("working", "claude-code")]).is_ok());
        assert!(at_prompt_with_background(&[rec("idle", "claude-code")]).is_err(), "between_turns covers that");
        assert!(at_prompt_with_background(&[rec("working", "codex")]).is_err());
        assert!(at_prompt_with_background(&[rec("blocked", "claude-code")]).is_err());
        assert!(at_prompt_with_background(&[rec("working", "claude-code"), Record { id: "p".into(), state: "blocked".into(), ..Default::default() }]).is_err());
        assert!(at_prompt_with_background(&[]).is_err());
        let rule = "─".repeat(40);
        let mid = format!("✻ Calculating… (21s · ↓ 1.8k tokens)\n{rule}\n❯ \n{rule}\n  ⏵⏵ auto mode on · 1 shell · esc to interrupt · ↓ to manage\n");
        let idle = format!("● Done.\n\n{rule}\n❯ \n{rule}\n  ⏵⏵ auto mode on · 1 shell · ↓ to manage\n");
        assert!(!claude_at_prompt(&mid), "a turn under way");
        assert!(claude_at_prompt(&idle));
        assert!(!claude_at_prompt("$ ls\nfoo\n"), "no input box");
        assert!(!claude_at_prompt(&format!("{rule}\n  footer\n")), "half a box");
        // The words in what it said, above the box, don't count.
        assert!(claude_at_prompt(&format!("press esc to interrupt it\n{rule}\n❯ \n{rule}\n  ⏵⏵ 1 shell\n")));
        assert!(can_steer(&[rec("working", "claude-code")]).is_ok());
        assert!(can_steer(&[rec("working", "codex")]).is_ok());
        assert!(can_steer(&[rec("idle", "claude-code")]).is_ok());
        assert!(can_steer(&[rec("working", "agy")]).is_ok());
        assert!(can_steer(&[rec("working", "antigravity")]).is_ok(), "Rex's own name for it");
        assert!(can_steer(&[rec("working", "pi")]).is_err(), "Pi gets it when the turn ends");
        assert!(can_steer(&[rec("blocked", "antigravity")]).is_err());
        assert!(is_agy(&[rec("working", "antigravity")]) && !is_agy(&[rec("working", "claude-code")]) && !is_agy(&[]));
        assert!(can_steer(&[rec("blocked", "claude-code")]).is_err(), "never into a prompt it's waiting on");
        let sub = Record { id: "t1".into(), state: "blocked".into(), app: Some("claude-code".into()), ..Default::default() };
        assert!(can_steer(&[rec("working", "claude-code"), sub]).is_err(), "nor while a subagent waits");
        assert!(can_steer(&[]).is_err());
    }

    #[test]
    fn antigravity_shows_what_it_queued() {
        let rule = "─".repeat(40);
        let screen = |queue: &str| format!("⣟  Loading...\n{queue}\n{rule}\n>\n{rule}\n  Press up to edit queued messages");
        let real = std::fs::read_to_string(format!("{}/tests/fixtures/agy/queued.txt", env!("CARGO_MANIFEST_DIR"))).unwrap();
        assert!(agy_queued(&real));
        assert!(agy_queued(&screen("▸ Also include BANANA. (alt+m to send immediately)")));
        // A long one, wrapped.
        assert!(agy_queued(&screen("▸ Also include BANANA and a lot more words\n  that wrap onto the next line (alt+m to send immediately)")));
        // Sent with Alt+M already, or nothing queued.
        assert!(!agy_queued(&screen("▸ Also include BANANA.\n  ⎿  Sending to agent...")));
        assert!(!agy_queued(&format!("{rule}\n>\n{rule}\n? for shortcuts")));
        // The same words printed by the agent, not over the input box.
        assert!(!agy_queued(&format!("▸ say (alt+m to send immediately)\n● Done.\n{rule}\n>\n{rule}\n? for shortcuts")));
        assert!(!agy_queued("▸ x (alt+m to send immediately)"));
    }

    #[test]
    fn one_text_at_a_time_per_pane() {
        let a = Typing::take("b1").expect("free");
        assert!(Typing::take("b1").is_none());
        assert!(Typing::take("b2").is_some());
        drop(a);
        assert!(Typing::take("b1").is_some());
    }

    #[test]
    fn a_paste_carries_no_keys() {
        // An escape that would end a bracketed paste, then Enter and Shift-Tab.
        let evil = "fix it\x1b[201~\r\x1b[Zrm -rf ~\x07\u{9b}2J";
        assert_eq!(plain(evil), "fix it[201~\n[Zrm -rf ~2J");
        assert_eq!(plain("a\r\nb\tc\u{7f}"), "a\nb\tc");
        assert_eq!(plain("ünïcode ✓ stays"), "ünïcode ✓ stays");
    }

    #[test]
    fn an_id_names_its_runtime() {
        assert_eq!(of("block:01a20af7-41b2"), Kind::Rex);
        assert_eq!(of("session:01a2"), Kind::Rex);
        assert_eq!(of("a1"), Kind::Rex);
        assert_eq!(Kind::parse(" Rex"), Some(Kind::Rex));
        assert_eq!(Kind::parse("herdr"), None);
        assert_eq!(Kind::parse("tmux"), None);
    }

    #[test]
    fn pasted_flags_dont_retry_errors() {
        let rex_err: anyhow::Error = PastedNoEnter("timeout".into()).into();
        let maybe_err: anyhow::Error = MaybeTyped("rex send took over 30s".into()).into();
        let plain_err = anyhow::anyhow!("not running");
        assert!(pasted(&rex_err));
        assert!(pasted(&maybe_err));
        assert!(!pasted(&plain_err));
        assert!(maybe_err.to_string().contains("may have been typed into the pane before the runtime failed"));
        assert!(maybe_err.to_string().contains("check the pane before sending again"));
    }

    #[test]
    fn plain_link_error_never_leaks_raw_cli() {
        assert_eq!(plain_link_error(Kind::Rex, Some("rex api call session.list -: ")), "Rex isn't running");
        assert_eq!(plain_link_error(Kind::Rex, Some("rex missed events")), "Rex dropped events; reconnecting");
        assert_eq!(plain_link_error(Kind::Rex, Some("event stream ended: broken pipe")), "Lost connection to Rex");
        assert_eq!(plain_link_error(Kind::Rex, Some("rex events took over 30s")), "Rex didn't answer in time");
        assert_eq!(plain_link_error(Kind::Rex, Some("unexpected exit 42")), "Can't reach Rex right now");
    }

    #[test]
    fn spawn_kind_is_always_rex() {
        assert_eq!(spawn_kind(), Kind::Rex);
    }

    #[test]
    fn redact_secrets_strips_fleet_v2_secrets() {
        let code = "whinv1_9n2kQf0aZbXc7Lm3Rt5Vw8Yp1Ds4Gh6Jk0Uq2Ei9Oa.9f2c41ab0d3e5f71";
        let cases = [
            (format!("wh worker enroll --code {code} --server https://studio"), "wh worker enroll --code [redacted] --server https://studio".to_string()),
            ("token whrun1_abcDEF123-_xyz in a log".to_string(), "token [redacted] in a log".to_string()),
            ("token whown1_0123456789abcdef0123456789abcdef in a log".to_string(), "token [redacted] in a log".to_string()),
            ("Authorization: Bearer whsbx1.eyJ2IjoxfQ.c2ln".to_string(), "Authorization: Bearer [redacted]".to_string()),
            (format!("{{\"code\":\"{code}\"}}"), "{\"code\":\"[redacted]\"}".to_string()),
        ];
        for (raw, want) in cases {
            let red = redact_secrets(&raw);
            assert_eq!(red, want, "from {raw:?}");
            for p in FLEET_SECRET_PREFIXES {
                assert!(!red.contains(p), "{p} leaked in {red:?}");
            }
        }
    }

    #[test]
    fn redact_secrets_strips_credentials_and_keeps_normal_paths() {
        // Must be preserved intact (git SHAs, harmless key= values, normal file paths).
        let keep_cases = [
            "commit 4af7f881234567890abcdef1234567890abcdef1 failed to cherry-pick",
            "hc keys sent key=enter to t2",
            "setting key=build.max_tasks updated",
            "path=/Users/jordan/git/wheelhouse/long-project-name/src/main.rs",
        ];
        for raw in keep_cases {
            assert_eq!(redact_secrets(raw), raw, "over-redacted harmless input: {raw}");
        }

        // Must be redacted across all credential formats (including short secret values).
        let redact_cases: &[(&str, &str, &str)] = &[
            (
                "dial https://alice:s3cr3t@api.example.com/v1?token=abc123&api_key=xyz789",
                "alice:s3cr3t",
                "dial https://[redacted]@api.example.com/v1?token=[redacted]&api_key=[redacted]",
            ),
            ("Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.payload.sig", "eyJhbGci", "Authorization: Bearer [redacted]"),
            ("Authorization: token ghp_short123", "ghp_short123", "Authorization: token [redacted]"),
            ("password: x", ": x", "password: [redacted]"),
            ("{\"token\":\"x\",\"api_key\": \"short\"}", "short", "{\"token\":\"[redacted]\",\"api_key\": \"[redacted]\"}"),
            ("X-Api-Key: k9", "k9", "X-Api-Key: [redacted]"),
            ("hex=deadbeef0123456789abcdef0123456789abcdef0123456789abcdef01234567", "deadbeef", "hex=[redacted]"),
            ("b64=QWxhZGRpbjpvcGVuIHNlc2FtZTEyMzQ1Njc4OTAxMjM0NTY3ODkwPQ==", "QWxhZGRp", "b64=[redacted]"),
            ("failed with ghp_1234567890abcd", "ghp_1234567890abcd", "failed with [redacted]"),
        ];
        for &(raw, secret, expected) in redact_cases {
            let red = redact_secrets(raw);
            assert!(!red.contains(secret), "secret {secret:?} leaked in {red:?} (from {raw:?})");
            assert_eq!(red, expected, "unexpected redaction for {raw:?}");
        }
    }

    #[test]
    fn screen_text_keeps_only_plain_text_tail() {
        let raw = "\u{1b}[1;31mred\u{1b}[0m ok\r\n\u{1b}]0;title\u{7}after\u{1b}]8;;https://x\u{1b}\\link\u{1b}]8;;\u{1b}\\\n\u{9b}2Jgone\u{1b}(Bset\u{202E}gnp.exe\t\u{7f}end";
        assert_eq!(screen_text(raw), "red ok\nafterlink\ngoneset\u{202E}gnp.exe\tend".replace('\u{202E}', ""));
        let long = format!("{}{}", "a".repeat(MAX_SCREEN), "é tail");
        let t = screen_text(&long);
        assert!(t.len() <= MAX_SCREEN && t.ends_with("é tail"));
        assert_eq!(screen_text("ok\u{1b}["), "ok");
        assert_eq!(screen_text("a\u{9d}0;title\u{9c}b\u{90}q\u{1b}\\c"), "abc");
        assert_eq!(screen_text("x\u{1b}]0;never ended\nthe rest\n\u{1b}[31"), "x\nthe rest\n");
        assert_eq!(screen_text("tags\u{E0041}\u{E0042} gone\u{00AD}"), "tags gone");
    }
}
