//! The wrapper (docs/fleet-v2.md §8.3): `wh __activate --correlation <hex>
//! --socket <path>`, what a new pane runs instead of its agent. Its argv
//! holds no task and no secret. It skips `wh`'s startup work (no settings,
//! no hub contact but the socket): `main.rs` hands it the arguments before
//! anything else runs.
//!
//! 1. It announces itself with an OSC 7501 record (B5): id `wh`, app `wh`,
//!    state `working`, its correlation as the title.
//! 2. It registers its pane (`REX_BLOCK`) and pid, retrying while the
//!    socket is down.
//! 3. It polls `activate` for its `Launch`, 120 s in all, then exits 75.
//! 4. It applies the Launch's environment and folder, reports `exec`, and
//!    only on a 200 clears its record (N4) and execs the agent. A transport
//!    failure or a 5xx sends it back to `activate` for the same Launch (N1).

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

/// The whole budget: registering, then waiting for activation (§10.8).
const BUDGET: Duration = Duration::from_secs(120);
/// One `activate` poll: the endpoint holds it up to 25 s.
const POLL: Duration = Duration::from_secs(30);

/// The OSC 7501 report the wrapper makes (§8.3 step 2): ESC ] 7501 ;
/// pairs ESC \. `title` and `msg` are base64 of UTF-8 text, as the Program
/// Status Protocol says; the rest is plain.
pub fn report(correlation: &str) -> String {
    format!("\x1b]7501;state=working:id=wh:app=wh:title={}:msg={}\x1b\\", B64.encode(correlation), B64.encode(MESSAGE))
}

/// The report that clears it (N4): `state=clear` for its id alone.
pub const CLEAR: &str = "\x1b]7501;state=clear:id=wh\x1b\\";

pub const MESSAGE: &str = "Waiting for Wheelhouse to start this agent";

/// `wh __activate …`, when `main` sees it first: its exit status.
pub fn run_if_asked() -> Option<i32> {
    // Never `std::env::args`: it panics on a word that isn't UTF-8, and
    // this runs first for every `wh` command (C9).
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
    // Each call waits no longer than the budget has left (C11): a last poll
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
            // A failed admission: back to activate for the same Launch (N1).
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
        // Only here when the exec failed: say so, and to the worker (N10).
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
    }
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

    /// C11: a call never waits past what the budget has left.
    #[test]
    fn a_call_waits_no_longer_than_the_budget_left() {
        let s = Duration::from_secs;
        assert_eq!(bounded(s(30), s(120)), Some(s(30)));
        assert_eq!(bounded(s(30), Duration::from_millis(1500)), Some(Duration::from_millis(1500)));
        assert_eq!(bounded(s(30), Duration::ZERO), None, "spent: no more calls");
    }

    /// C9: only `__activate` first; a word that isn't UTF-8 is never a panic.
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
}
