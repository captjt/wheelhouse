//! The wrapper: `wh __activate --correlation <hex>
//! --socket <path>`, what a new pane runs instead of its agent. Its argv
//! holds no task and no secret. It skips `wh`'s startup work (no settings,
//! no hub contact but the socket): `main.rs` hands it the arguments before
//! anything else runs.
//!
//! 1. It announces itself with an OSC 7501 record: id `wh`, app `wh`,
//!    state `working`, its correlation as the title.
//! 2. It registers its pane (`REX_BLOCK`) and pid, retrying while the
//!    socket is down.
//! 3. It polls `activate` for its `Launch`, 120 s in all, then exits 75.
//! 4. It applies the Launch's environment and folder, reports `exec`, and
//!    only on a 200 clears its record and execs the agent. A transport
//!    failure or a 5xx sends it back to `activate` for the same Launch.

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::execution::wire::Launch;

pub const SUBCOMMAND: &str = "__activate";

/// Exits: 0 for a pane that gets nothing (a duplicate, a replaced launch,
/// a refusal); 75 when Wheelhouse didn't start it in time; 127 when the
/// agent couldn't be run; 64 for words it doesn't take.
pub const EXIT_NOTHING: i32 = 0;
pub const EXIT_TIMEOUT: i32 = 75;
pub const EXIT_EXEC: i32 = 127;
pub const EXIT_USAGE: i32 = 64;

/// The whole budget: registering, then waiting for activation.
const BUDGET: Duration = Duration::from_secs(120);
/// One `activate` poll: the endpoint holds it up to 25 s.
const POLL: Duration = Duration::from_secs(30);

/// The OSC 7501 report the wrapper makes: ESC ] 7501 ;
/// pairs ESC \. `title` and `msg` are base64 of UTF-8 text, as the Program
/// Status Protocol says; the rest is plain.
pub fn report(correlation: &str) -> String {
    format!("\x1b]7501;state=working:id=wh:app=wh:title={}:msg={}\x1b\\", B64.encode(correlation), B64.encode(MESSAGE))
}

/// The report that clears it: `state=clear` for its id alone.
pub const CLEAR: &str = "\x1b]7501;state=clear:id=wh\x1b\\";

pub const MESSAGE: &str = "Waiting for Wheelhouse to start this agent";

/// `wh __activate …`, when `main` sees it first: its exit status.
pub fn run_if_asked() -> Option<i32> {
    // Never `std::env::args`: it panics on a word that isn't UTF-8, and
    // this runs first for every `wh` command.
    asked(std::env::args_os().skip(1)).map(|rest| run(&rest))
}

/// The wrapper's own words, when the first is `__activate`.
fn asked(mut args: impl Iterator<Item = std::ffi::OsString>) -> Option<Vec<String>> {
    if args.next()? != SUBCOMMAND {
        return None;
    }
    Some(args.map(|a| a.to_string_lossy().into_owned()).collect())
}

struct Args {
    correlation: String,
    socket: PathBuf,
}

fn parse(args: &[String]) -> Option<Args> {
    let (mut correlation, mut socket) = (None, None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--correlation" => correlation = it.next().cloned(),
            "--socket" => socket = it.next().map(PathBuf::from),
            _ => return None,
        }
    }
    let correlation = correlation.filter(|c| crate::execution::ids::CorrelationId::parse(c).is_ok())?;
    Some(Args { correlation, socket: socket? })
}

fn say(text: &str) {
    println!("{text}");
}

/// The pane: its OSC 7501 record, written straight to the terminal.
fn emit(seq: &str) {
    let mut out = std::io::stdout();
    let _ = out.write_all(seq.as_bytes());
    let _ = out.flush();
}

pub fn run(args: &[String]) -> i32 {
    let Some(a) = parse(args) else {
        eprintln!("usage: wh {SUBCOMMAND} --correlation <32 hex> --socket <path>");
        return EXIT_USAGE;
    };
    // Its pane is Rex's: REX_BLOCK, never runtime::pane_from_env (which prefers Herdr's).
    let Some(block) = std::env::var("REX_BLOCK").ok().filter(|b| !b.is_empty()) else {
        eprintln!("wh {SUBCOMMAND} runs in a Rex pane, and REX_BLOCK isn't set here");
        return EXIT_USAGE;
    };
    emit(&report(&a.correlation));
    say(MESSAGE);
    let started = Instant::now();
    let left = || BUDGET.saturating_sub(started.elapsed());
    // Each call waits no longer than the budget has left: a last poll
    // that starts with a second left gives up with it, not 30 s later.
    let within = |most: Duration| bounded(most, left());
    let body = json!({ "correlation": a.correlation, "block": block, "pid": std::process::id() });
    // Register, retrying while the socket is down (the worker restarting).
    let mut backoff = Duration::from_millis(200);
    loop {
        let Some(wait) = within(Duration::from_secs(10)) else { return timeout() };
        match post(&a.socket, super::local::REGISTER, &body, wait) {
            Ok((200, _)) => break,
            Ok((status, v)) if status == 409 || status == 410 || status == 404 => return nothing(&v),
            Ok(_) | Err(_) if left() > backoff => {
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_secs(5));
            }
            _ => return timeout(),
        }
    }
    let poll = json!({ "correlation": a.correlation });
    let mut backoff = Duration::from_millis(200);
    loop {
        let Some(wait) = within(POLL) else { return timeout() };
        let launch = match post(&a.socket, super::local::ACTIVATE, &poll, wait) {
            Ok((200, v)) if super::local::is_wait(&v) => None,
            Ok((200, v)) => match serde_json::from_value::<Launch>(v) {
                Ok(l) => Some(l),
                Err(e) => {
                    eprintln!("Wheelhouse sent a launch this wrapper can't read: {e}");
                    return EXIT_EXEC;
                }
            },
            Ok((status, v)) if (400..500).contains(&status) => return nothing(&v),
            // A 5xx or no answer: poll again, within the budget.
            _ => {
                if left() <= backoff {
                    return timeout();
                }
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_secs(5));
                continue;
            }
        };
        let Some(launch) = launch else {
            if left().is_zero() {
                return timeout();
            }
            continue;
        };
        // Step 5: the environment, the folder, then the exec report.
        if let Err(why) = apply(&launch) {
            let _ = post(&a.socket, super::local::EXEC, &json!({ "correlation": a.correlation, "ok": false, "why": why }), Duration::from_secs(10));
            eprintln!("{why}");
            return EXIT_EXEC;
        }
        match post(&a.socket, super::local::EXEC, &json!({ "correlation": a.correlation, "ok": true }), Duration::from_secs(60)) {
            Ok((200, _)) => {}
            Ok((status, v)) if (400..500).contains(&status) => return nothing(&v),
            // A failed admission: back to activate for the same Launch.
            _ => {
                if left().is_zero() {
                    return timeout();
                }
                std::thread::sleep(backoff);
                continue;
            }
        }
        emit(CLEAR);
        let why = exec(&launch);
        // Only here when the exec failed: say so, and to the worker.
        let _ = post(&a.socket, super::local::EXEC, &json!({ "correlation": a.correlation, "ok": false, "why": why }), Duration::from_secs(10));
        eprintln!("{why}");
        return EXIT_EXEC;
    }
}

/// How long one call may wait: `most`, or what the budget has left if
/// that's less; `None` once it's spent.
pub fn bounded(most: Duration, left: Duration) -> Option<Duration> {
    Some(most.min(left)).filter(|d| !d.is_zero())
}

fn nothing(v: &Value) -> i32 {
    if let Some(m) = v["error"]["message"].as_str() {
        say(m);
    }
    emit(CLEAR);
    EXIT_NOTHING
}

fn timeout() -> i32 {
    say("Wheelhouse didn't start this agent");
    emit(CLEAR);
    EXIT_TIMEOUT
}

/// Read a Yard-mounted Claude subscription OAuth token (`claude setup-token`,
/// `sk-ant-oat01-...`) if present inside a sandbox `rex` container. Checking at
/// activation time guarantees live `PUT /v1/sandboxes/{name}/files/oauth-token`
/// rotations take effect on the next attempt without restarting Rex.
fn read_sandbox_claude_oauth_token() -> Option<String> {
    if let Ok(raw) = std::fs::read_to_string("/run/yard/files/oauth-token") {
        let tok = raw.trim();
        if !tok.is_empty() {
            return Some(tok.to_string());
        }
    }
    if let Ok(raw) = std::fs::read_to_string("/run/yard/files/token") {
        let tok = raw.trim();
        if tok.starts_with("sk-ant-oat") {
            return Some(tok.to_string());
        }
    }
    None
}

/// Sync a Yard-mounted Codex `auth.json` (`/run/yard/files/codex-auth`, kept
/// fresh and stripped of `refresh_token` by the single-leader connector) into
/// `$CODEX_HOME/auth.json` (or `$HOME/.codex/auth.json`) with `0600` atomic
/// write right before exec, so long-lived sandboxes pick up live rotations.
fn sync_sandbox_codex_auth() {
    let src = Path::new("/run/yard/files/codex-auth");
    if !src.is_file() {
        return;
    }
    let codex_home = std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").filter(|v| !v.is_empty()).map(|h| PathBuf::from(h).join(".codex")));
    let Some(dir) = codex_home else { return };
    let _ = sync_sandbox_codex_auth_file(src, &dir.join("auth.json"));
}

fn sync_sandbox_codex_auth_file(src: &Path, dst: &Path) -> std::io::Result<bool> {
    let bytes = std::fs::read(src)?;
    if bytes.is_empty() {
        return Ok(false);
    }
    if let Ok(existing) = std::fs::read(dst)
        && existing == bytes
    {
        return Ok(false);
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = dst.with_extension(format!("json.tmp.{}", std::process::id()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&tmp, &bytes)?;
    }
    std::fs::rename(&tmp, dst)?;
    Ok(true)
}

/// Sync Yard-mounted Antigravity (`agy`) OAuth files (`/run/yard/files/agy-oauth-token-unified`,
/// legacy `agy-oauth-token`, and `agy-oauth-session`) into `$HOME/.gemini/antigravity-cli/`
/// with `0600` atomic writes right before exec so resumed sandboxes pick up Secret updates.
fn sync_sandbox_agy_auth() {
    let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()).map(PathBuf::from) else {
        return;
    };
    let dir = home.join(".gemini/antigravity-cli");
    let unified_src = Path::new("/run/yard/files/agy-oauth-token-unified");
    let legacy_src = Path::new("/run/yard/files/agy-oauth-token");
    let session_src = Path::new("/run/yard/files/agy-oauth-session");
    if unified_src.is_file() {
        let _ = sync_sandbox_codex_auth_file(unified_src, &dir.join("antigravity-oauth-token-unified"));
        if !session_src.is_file() && !dir.join("antigravity-oauth-token-unified-session").exists() {
            let _ = std::fs::create_dir_all(&dir);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                let _ = std::fs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(dir.join("antigravity-oauth-token-unified-session"));
            }
        }
    }
    if legacy_src.is_file() {
        let _ = sync_sandbox_codex_auth_file(legacy_src, &dir.join("antigravity-oauth-token"));
    }
    if session_src.is_file() {
        let _ = sync_sandbox_codex_auth_file(session_src, &dir.join("antigravity-oauth-token-unified-session"));
    }
}

/// The Launch's environment and folder, in this process, before its exec.
fn apply(l: &Launch) -> Result<(), String> {
    // SAFETY: the wrapper is single-threaded: nothing reads the environment meanwhile.
    unsafe {
        for k in &l.unset {
            std::env::remove_var(k);
        }
        for (k, v) in &l.env {
            std::env::set_var(k, v);
        }
        if !l.env.contains_key("CLAUDE_CODE_OAUTH_TOKEN")
            && let Some(tok) = read_sandbox_claude_oauth_token()
        {
            std::env::set_var("CLAUDE_CODE_OAUTH_TOKEN", tok);
            std::env::remove_var("ANTHROPIC_API_KEY");
        }
    }
    sync_sandbox_codex_auth();
    sync_sandbox_agy_auth();
    std::env::set_current_dir(&l.cwd).map_err(|e| format!("can't change to {}: {e}", l.cwd))?;
    if l.argv.is_empty() {
        return Err("the launch names no program".into());
    }
    Ok(())
}

/// `execvp` the agent: returns only when it couldn't, with why.
fn exec(l: &Launch) -> String {
    use std::os::unix::process::CommandExt;
    let err = std::process::Command::new(&l.argv[0]).args(&l.argv[1..]).exec();
    format!("couldn't run {}: {err}", l.argv[0])
}

/// One request on the worker's socket: plain HTTP/1.1, as `wh`'s own client.
fn post(sock: &Path, path: &str, body: &Value, timeout: Duration) -> std::io::Result<(u16, Value)> {
    let mut s = UnixStream::connect(sock)?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    let body = body.to_string();
    write!(s, "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())?;
    let mut resp = Vec::new();
    s.read_to_end(&mut resp)?;
    let bad = || std::io::Error::new(std::io::ErrorKind::InvalidData, "a response that doesn't read");
    let split = resp.windows(4).position(|w| w == b"\r\n\r\n").ok_or_else(bad)?;
    let head = String::from_utf8_lossy(&resp[..split]);
    let status: u16 = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).ok_or_else(bad)?;
    let mut rest = resp[split + 4..].to_vec();
    if head.lines().any(|l| l.to_ascii_lowercase().starts_with("transfer-encoding:") && l.to_ascii_lowercase().contains("chunked")) {
        rest = dechunk(&rest).ok_or_else(bad)?;
    }
    let v = if rest.is_empty() { Value::Null } else { serde_json::from_slice(&rest).unwrap_or(Value::Null) };
    Ok((status, v))
}

fn dechunk(mut b: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = b.windows(2).position(|w| w == b"\r\n")?;
        let size = usize::from_str_radix(String::from_utf8_lossy(&b[..eol]).split(';').next()?.trim(), 16).ok()?;
        b = &b[eol + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(b.get(..size)?);
        b = b.get(size + 2..).unwrap_or_default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bytes the wrapper writes, as the Program Status Protocol has
    /// them: `ESC ] 7501 ;` pairs `ESC \`, `title` and `msg` in base64.
    #[test]
    fn the_report_and_its_clear() {
        let c = "c0441e1a7f3b5d9e2a4c6e8f0b2d4f6a";
        let r = report(c);
        assert!(r.starts_with("\x1b]7501;state=working:id=wh:app=wh:title=") && r.ends_with("\x1b\\"));
        let pairs: std::collections::BTreeMap<&str, &str> = r[7..r.len() - 2].split(':').filter_map(|p| p.split_once('=')).collect();
        assert_eq!(String::from_utf8(B64.decode(pairs["title"]).unwrap()).unwrap(), c);
        assert_eq!(String::from_utf8(B64.decode(pairs["msg"]).unwrap()).unwrap(), MESSAGE);
        assert!(r.len() < 4096 && pairs["title"].len() <= 256, "within the protocol's limits");
        assert_eq!(CLEAR, "\x1b]7501;state=clear:id=wh\x1b\\");
    }

    /// A call never waits past what the budget has left.
    #[test]
    fn a_call_waits_no_longer_than_the_budget_left() {
        let s = Duration::from_secs;
        assert_eq!(bounded(s(30), s(120)), Some(s(30)));
        assert_eq!(bounded(s(30), Duration::from_millis(1500)), Some(Duration::from_millis(1500)));
        assert_eq!(bounded(s(30), Duration::ZERO), None, "spent: no more calls");
    }

    /// Only `__activate` first; a word that isn't UTF-8 is never a panic.
    #[test]
    fn it_runs_only_when_asked_and_reads_any_word() {
        use std::os::unix::ffi::OsStringExt;
        let os = |v: &[&[u8]]| v.iter().map(|b| std::ffi::OsString::from_vec(b.to_vec())).collect::<Vec<_>>();
        assert_eq!(asked(os(&[b"show", b"D-1"]).into_iter()), None);
        assert_eq!(asked(os(&[b"\xff\xfe"]).into_iter()), None);
        assert_eq!(asked(os(&[]).into_iter()), None);
        assert_eq!(asked(os(&[b"__activate", b"--socket", b"/s\xff"]).into_iter()), Some(vec!["--socket".to_string(), "/s\u{fffd}".to_string()]));
    }

    #[test]
    fn its_words() {
        let ok = |v: &[&str]| parse(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>()).is_some();
        assert!(ok(&["--correlation", "c0441e1a7f3b5d9e2a4c6e8f0b2d4f6a", "--socket", "/tmp/wh.sock"]));
        assert!(!ok(&["--correlation", "C0441E1A7F3B5D9E2A4C6E8F0B2D4F6A", "--socket", "/tmp/wh.sock"]), "an ID is lowercase hex");
        assert!(!ok(&["--correlation", "c0441e1a7f3b5d9e2a4c6e8f0b2d4f6a"]), "a socket is needed");
        assert!(!ok(&["--correlation", "c0441e1a7f3b5d9e2a4c6e8f0b2d4f6a", "--socket", "/s", "--", "claude"]), "no task in its argv");
    }

    #[test]
    fn syncs_rotated_sandbox_codex_auth_atomically_0600() {
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-wrap-codex-{}", crate::worker::journal::random_id().short())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let src = dir.0.join("codex-auth");
        let dst = dir.0.join("codex-home/auth.json");
        std::fs::write(&src, br#"{"tokens":{"access_token":"tok1","refresh_token":""}}"#).unwrap();

        assert!(sync_sandbox_codex_auth_file(&src, &dst).unwrap(), "initial sync writes file");
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), r#"{"tokens":{"access_token":"tok1","refresh_token":""}}"#);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&dst).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert!(!sync_sandbox_codex_auth_file(&src, &dst).unwrap(), "unchanged bytes skip rewrite");

        std::fs::write(&src, br#"{"tokens":{"access_token":"tok2","refresh_token":""}}"#).unwrap();
        assert!(sync_sandbox_codex_auth_file(&src, &dst).unwrap(), "rotated bytes overwrite cleanly");
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), r#"{"tokens":{"access_token":"tok2","refresh_token":""}}"#);
    }
}
