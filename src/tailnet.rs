//! The app on your tailnet. `tailscale serve` publishes the hub's tailnet
//! listener (127.0.0.1:7501) at https://<mac>.<tailnet>.ts.net:7500 and says
//! who is calling (`Tailscale-User-Login`). That listener answers only the
//! Mac's own Tailscale user; the loopback listener (7500) answers this Mac.

use anyhow::{Result, bail};
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;

use crate::hub::Shared;

/// The HTTPS port the app gets on the tailnet.
pub const TAILNET_PORT: u16 = 7500;

pub fn listen_addr() -> Option<std::net::SocketAddr> {
    let v = std::env::var("WH_TAILNET").unwrap_or_else(|_| "127.0.0.1:7501".into());
    if v == "off" { None } else { v.parse().ok() }
}

pub fn tailscale_bin() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("WH_TAILSCALE") {
        return Some(p.into());
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let p = dir.join("tailscale");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let app = PathBuf::from("/Applications/Tailscale.app/Contents/MacOS/Tailscale");
    app.is_file().then_some(app)
}

/// The longest a `tailscale` call may take. While Tailscale starts (after
/// a reboot, or a Mac waking), `tailscale status` can wait without end: a
/// call past this is killed, and treated as no answer.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// The most of a call's output that's read: a tailnet's status, many times over.
const MAX_OUTPUT: u64 = 16 << 20;

/// What a finished `tailscale` call gave.
pub struct Output {
    pub ok: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Run `bin ARGS…` for at most `timeout`: killed past it, an error. Its
/// output is read beside it (a status bigger than a pipe holds can't stall
/// it), at most [`MAX_OUTPUT`] of each.
pub fn call(bin: &std::path::Path, args: &[&str], timeout: Duration) -> Result<Output> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let spawn = || {
        let mut cmd = Command::new(bin);
        cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).env_remove("XPC_SERVICE_NAME");
        // Tailscale.app treats a launch without TERM (such as from launchd) as
        // a GUI launch and fails when the menu bar app is already running.
        if std::env::var_os("TERM").is_none_or(|v| v.is_empty()) {
            cmd.env("TERM", "dumb");
        }
        cmd.spawn()
    };
    // "Text file busy": the file was being written a moment ago (an update
    // of Tailscale, or a test's stand-in): a moment later it runs.
    let mut child = spawn();
    for _ in 0..10 {
        match &child {
            Err(e) if e.raw_os_error() == Some(26) => {
                std::thread::sleep(Duration::from_millis(20));
                child = spawn();
            }
            _ => break,
        }
    }
    let mut child = child?;
    let read = |pipe: Option<Box<dyn Read + Send>>| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(p) = pipe {
                let _ = p.take(MAX_OUTPUT).read_to_end(&mut buf);
            }
            let _ = tx.send(buf);
        });
        rx
    };
    let out = read(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let err = read(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                bail!("{} {} didn't answer within {} s", bin.display(), args.join(" "), timeout.as_secs_f32());
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e.into());
            }
        }
    };
    // It's done; what it wrote is read by now, unless something it started
    // still holds its output open: then what came so far isn't waited for.
    let left = deadline.saturating_duration_since(std::time::Instant::now()).max(Duration::from_millis(200));
    let stdout = out.recv_timeout(left).unwrap_or_default();
    let stderr = err.recv_timeout(Duration::from_millis(200)).unwrap_or_default();
    Ok(Output { ok: status.success(), stdout, stderr })
}

/// `bin ARGS…` read as JSON, or `None`: not there, failed, not JSON, or no
/// answer within `timeout`.
fn json_from(bin: &std::path::Path, args: &[&str], timeout: Duration) -> Option<Value> {
    let out = call(bin, args, timeout).ok()?;
    out.ok.then(|| serde_json::from_slice(&out.stdout).ok()).flatten()
}

fn run_json(args: &[&str]) -> Option<Value> {
    json_from(&tailscale_bin()?, args, CALL_TIMEOUT)
}

/// `tailscale ARGS…` for a change (`serve`), within [`CALL_TIMEOUT`]: an
/// error says what it said, or that it didn't answer.
fn run_change(bin: &std::path::Path, args: &[&str]) -> Result<()> {
    let out = call(bin, args, CALL_TIMEOUT)?;
    if !out.ok {
        bail!("tailscale {}: {}", args.first().unwrap_or(&""), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// This Mac's Tailscale user (`WH_OWNER` overrides) and its name on the tailnet.
pub fn owner_and_host(status: Option<&Value>) -> (Option<String>, Option<String>) {
    let owner = std::env::var("WH_OWNER").ok().or_else(|| {
        let s = status?;
        let uid = s["Self"]["UserID"].as_i64()?;
        s["User"][uid.to_string()]["LoginName"].as_str().map(str::to_string)
    });
    let host = status.and_then(|s| s["Self"]["DNSName"].as_str()).map(|d| d.trim_end_matches('.').to_string());
    (owner, host)
}

/// How often the owner is read again once known, and while it isn't yet
/// (Tailscale starting after the hub, or not signed in).
const KNOWN_EVERY: Duration = Duration::from_secs(120);
const UNKNOWN_EVERY: Duration = Duration::from_secs(10);

/// Keep the owner current: Tailscale may start after the hub (D-729). Each
/// read is bounded ([`CALL_TIMEOUT`]), so one that hangs while Tailscale
/// comes up never stops the next; while the owner is unknown it's read
/// again every 10 s, so the tailnet answers soon after Tailscale does.
pub async fn watch(shared: Shared) {
    watch_with(shared, tailscale_bin, CALL_TIMEOUT, UNKNOWN_EVERY, KNOWN_EVERY).await
}

async fn watch_with<B>(shared: Shared, bin: B, timeout: Duration, unknown: Duration, known: Duration)
where
    B: Fn() -> Option<PathBuf> + Clone + Send + 'static,
{
    let mut told_hang = false;
    let mut told_bad = false;
    loop {
        let bin = bin.clone();
        let read = tokio::task::spawn_blocking(move || bin().map(|b| call(&b, &["status", "--json"], timeout)));
        // A backstop: the call is bounded, but the loop never waits on it
        // much longer whatever happens to the thread.
        // `Some`: Tailscale answered (what it said, if it read). `None`: no
        // answer (it hung, or couldn't be run): what was known stands, and
        // it's asked again soon.
        let status = match tokio::time::timeout(timeout + Duration::from_secs(5), read).await {
            Ok(Ok(Some(Ok(out)))) => {
                told_hang = false;
                let parsed = out.ok.then(|| serde_json::from_slice::<Value>(&out.stdout).ok()).flatten();
                if parsed.is_some() {
                    told_bad = false;
                } else if !told_bad {
                    let detail = String::from_utf8_lossy(if out.stderr.is_empty() { &out.stdout } else { &out.stderr });
                    let line = detail.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("non-JSON output");
                    say!("tailnet: tailscale status didn't return JSON ({line}); reading it again in {} s", unknown.as_secs());
                    told_bad = true;
                }
                Some(parsed)
            }
            Ok(Ok(Some(Err(e)))) => {
                if !told_hang {
                    say!("tailnet: {e:#}; reading it again in {} s", unknown.as_secs());
                    told_hang = true;
                }
                None
            }
            Ok(Ok(None)) => Some(None),
            _ => None,
        };
        let Some(status) = status else {
            tokio::time::sleep(unknown).await;
            continue;
        };
        let (owner, host) = owner_and_host(status.as_ref());
        let again = if owner.is_some() { known } else { unknown };
        {
            let mut core = shared.lock();
            if core.tailnet_owner != owner {
                match &owner {
                    Some(o) => say!("tailnet owner: {o}"),
                    None => say!("tailnet owner unknown: the tailnet listener answers 503 until Tailscale says who it is"),
                }
            }
            core.tailnet_owner = owner;
            core.tailnet_host = host;
        }
        tokio::time::sleep(again).await;
    }
}

/// Whether `tailscale serve` proxies the app's port to our listener.
fn served(serve: Option<&Value>, backend: &str) -> Option<bool> {
    let s = serve?;
    Some(s["Web"].as_object().is_some_and(|sites| {
        sites.iter().any(|(site, v)| {
            site.ends_with(&format!(":{TAILNET_PORT}"))
                && v["Handlers"].as_object().is_some_and(|hs| hs.values().any(|h| h["Proxy"].as_str().is_some_and(|p| p.trim_end_matches('/').ends_with(backend))))
        })
    }))
}

/// Programmatic Tailscale publish status for `GET /api/setup`.
pub fn status_info() -> Value {
    let installed = tailscale_bin().is_some();
    if !installed {
        return serde_json::json!({
            "installed": false,
            "running": false,
            "published": false,
            "owner": null,
            "host": null,
            "url": null,
            "https_enabled": false,
        });
    }
    let status = run_json(&["status", "--json"]);
    let (owner, host) = owner_and_host(status.as_ref());
    let running = host.is_some();
    let https_enabled = status.as_ref().is_some_and(|s| s["CertDomains"].as_array().is_some_and(|d| !d.is_empty()));
    let backend = listen_addr().map(|a| format!(":{}", a.port())).unwrap_or_else(|| ":7501".into());
    let published = running && served(run_json(&["serve", "status", "--json"]).as_ref(), &backend) == Some(true);
    let url = host.as_ref().map(|h| format!("https://{h}:{TAILNET_PORT}"));
    serde_json::json!({
        "installed": true,
        "running": running,
        "published": published,
        "owner": owner,
        "host": host,
        "url": url,
        "https_enabled": https_enabled,
    })
}

/// Publish Wheelhouse over `tailscale serve --bg --https=7500`.
pub fn publish() -> Result<Value> {
    let Some(bin) = tailscale_bin() else {
        bail!("Tailscale isn't installed. Install Tailscale, sign in, then try again.");
    };
    let status = run_json(&["status", "--json"]);
    let (_owner, host) = owner_and_host(status.as_ref());
    if host.is_none() {
        bail!("Tailscale isn't running or signed in");
    }
    let https = status.as_ref().map(|s| s["CertDomains"].as_array().is_some_and(|d| !d.is_empty()));
    if https == Some(false) {
        bail!("Turn on HTTPS certificates in the Tailscale admin console (DNS page), then try again.");
    }
    let backend = listen_addr().map(|a| format!(":{}", a.port())).unwrap_or_else(|| ":7501".into());
    let target = format!("http://127.0.0.1{backend}");
    run_change(&bin, &["serve", "--bg", &format!("--https={TAILNET_PORT}"), &target])?;
    Ok(status_info())
}

/// Stop serving Wheelhouse on the tailnet HTTPS port.
pub fn unpublish() -> Result<Value> {
    let Some(bin) = tailscale_bin() else {
        bail!("Tailscale isn't installed");
    };
    run_change(&bin, &["serve", &format!("--https={TAILNET_PORT}"), "off"])?;
    Ok(status_info())
}

/// `wh web`: publish the app on the tailnet if it isn't, and print its address.
pub fn cli(publish: bool) -> Result<()> {
    let Some(bin) = tailscale_bin() else { bail!("Tailscale isn't installed. brew install --cask tailscale-app, sign in, then run wh web") };
    let status = run_json(&["status", "--json"]);
    let (owner, host) = owner_and_host(status.as_ref());
    let Some(host) = host else { bail!("Tailscale isn't running or signed in") };
    let https = status.as_ref().map(|s| s["CertDomains"].as_array().is_some_and(|d| !d.is_empty()));
    if https == Some(false) {
        bail!("turn on HTTPS certificates in the Tailscale admin console (DNS page), then run wh web");
    }
    let backend = listen_addr().map(|a| format!(":{}", a.port())).unwrap_or_else(|| ":7501".into());
    let is_served = served(run_json(&["serve", "status", "--json"]).as_ref(), &backend);
    if is_served != Some(true) {
        if !publish {
            println!("Not on your tailnet yet. Run `wh web --publish` to serve it at https://{host}:{TAILNET_PORT}");
            return Ok(());
        }
        let target = format!("http://127.0.0.1{backend}");
        run_change(&bin, &["serve", "--bg", &format!("--https={TAILNET_PORT}"), &target])?;
    }
    println!("https://{host}:{TAILNET_PORT}");
    println!("Answers only {} (this Mac's Tailscale user). On a phone: Share › Add to Home Screen.", owner.as_deref().unwrap_or("this Mac's Tailscale user"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_owner_host_and_serve() {
        let status = json!({"Self": {"UserID": 7, "DNSName": "mac.tail1.ts.net."}, "User": {"7": {"LoginName": "you@example.com"}}});
        let (o, h) = owner_and_host(Some(&status));
        assert_eq!(o.as_deref(), Some("you@example.com"));
        assert_eq!(h.as_deref(), Some("mac.tail1.ts.net"));
        let serve = json!({"Web": {"mac.tail1.ts.net:7500": {"Handlers": {"/": {"Proxy": "http://127.0.0.1:7501"}}},
                                   "mac.tail1.ts.net:443": {"Handlers": {"/": {"Proxy": "http://127.0.0.1:7430"}}}}});
        assert_eq!(served(Some(&serve), ":7501"), Some(true));
        assert_eq!(served(Some(&serve), ":7600"), Some(false));
        assert_eq!(served(None, ":7501"), None);
    }

    const STATUS: &str = r#"{"Self":{"UserID":7,"DNSName":"mac.tail1.ts.net."},"User":{"7":{"LoginName":"you@example.com"}}}"#;

    /// A stand-in `tailscale` in `dir`: its first `hang` calls never answer
    /// (Tailscale starting), the rest answer `STATUS`.
    fn fake(dir: &std::path::Path, hang: u32) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir).unwrap();
        let p = dir.join("tailscale");
        let script = format!(
            "#!/bin/sh\nn=$(( $(cat '{d}/calls' 2>/dev/null || echo 0) + 1 ))\necho $n > '{d}/calls'\nif [ $n -le {hang} ]; then exec sleep 1000; fi\necho '{STATUS}'\n",
            d = dir.display()
        );
        std::fs::write(&p, script).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    fn scratch(name: &str) -> crate::hub::TestDir {
        crate::hub::TestDir(std::env::temp_dir().join(format!("wh-tailnet-{name}-{}", std::process::id())))
    }

    #[test]
    fn a_call_that_hangs_is_killed_and_said() {
        let d = scratch("hang");
        let bin = fake(&d.0, 1);
        let t = std::time::Instant::now();
        let err = call(&bin, &["status", "--json"], Duration::from_millis(300)).err().expect("no answer is an error");
        assert!(t.elapsed() < Duration::from_secs(3), "killed at its timeout, not waited out: {:?}", t.elapsed());
        assert!(err.to_string().contains("didn't answer within"), "{err}");
        // The next call answers, and is read.
        let v = json_from(&bin, &["status", "--json"], Duration::from_secs(5)).expect("it answers now");
        assert_eq!(owner_and_host(Some(&v)).1.as_deref(), Some("mac.tail1.ts.net"));
        // Not there, or not JSON: no answer, never a panic.
        assert!(json_from(&d.0.join("nothing"), &["status"], Duration::from_secs(1)).is_none());
        assert!(json_from(std::path::Path::new("/bin/echo"), &["not json"], Duration::from_secs(1)).is_none());
    }

    #[test]
    fn output_bigger_than_a_pipe_is_read_whole() {
        // 1 MB on stdout: a call that read only after the exit would stall.
        let v = json_from(std::path::Path::new("/bin/sh"), &["-c", "printf '\"'; head -c 1048576 /dev/zero | tr '\\0' a; printf '\"'"], Duration::from_secs(10));
        assert_eq!(v.and_then(|v| v.as_str().map(str::len)), Some(1 << 20));
    }

    /// D-729: a hub that starts before Tailscale answers (its status call
    /// hangs) learns its owner by itself once Tailscale does, without a
    /// restart, at the quick re-read.
    #[tokio::test]
    async fn the_owner_is_learnt_once_tailscale_answers_after_a_hang() {
        let d = scratch("watch");
        let bin = fake(&d.0, 2);
        let shared = Shared::new(crate::hub::test_core());
        let watching = tokio::spawn(watch_with(shared.clone(), move || Some(bin.clone()), Duration::from_millis(300), Duration::from_millis(100), Duration::from_secs(3600)));
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(shared.lock().tailnet_owner.is_none(), "unknown while its call hangs");
        let t = std::time::Instant::now();
        while shared.lock().tailnet_owner.is_none() && t.elapsed() < Duration::from_secs(10) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        watching.abort();
        assert_eq!(shared.lock().tailnet_owner.as_deref(), Some("you@example.com"), "learnt after two hung calls");
        assert_eq!(shared.lock().tailnet_host.as_deref(), Some("mac.tail1.ts.net"));
        assert_eq!(std::fs::read_to_string(d.0.join("calls")).unwrap().trim(), "3");
    }

    /// Once known, the owner stays known through a call that hangs (a busy
    /// or waking Mac): only Tailscale's own answer changes it.
    #[tokio::test]
    async fn a_known_owner_stands_while_tailscale_hangs() {
        use std::os::unix::fs::PermissionsExt;
        let d = scratch("stands");
        let bin = fake(&d.0, 0);
        let shared = Shared::new(crate::hub::test_core());
        let b = bin.clone();
        let watching = tokio::spawn(watch_with(shared.clone(), move || Some(b.clone()), Duration::from_millis(300), Duration::from_millis(100), Duration::from_millis(100)));
        let t = std::time::Instant::now();
        while shared.lock().tailnet_owner.is_none() && t.elapsed() < Duration::from_secs(10) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(shared.lock().tailnet_owner.as_deref(), Some("you@example.com"));
        std::fs::write(&bin, format!("#!/bin/sh\necho h >> '{}/hung'\nexec sleep 1000\n", d.0.display())).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let t = std::time::Instant::now();
        while std::fs::read_to_string(d.0.join("hung")).map_or(0, |s| s.lines().count()) < 2 && t.elapsed() < Duration::from_secs(10) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let owner = shared.lock().tailnet_owner.clone();
        watching.abort();
        assert!(std::fs::read_to_string(d.0.join("hung")).unwrap().lines().count() >= 2, "it hung twice");
        assert_eq!(owner.as_deref(), Some("you@example.com"), "kept through the hangs");
    }

    #[tokio::test]
    async fn call_sets_term_and_clears_xpc_under_launchd() {
        use std::os::unix::fs::PermissionsExt;
        let _lock = crate::settings::ENV_LOCK.lock().await;
        let _env = crate::settings::EnvGuard::set(&[("TERM", None), ("XPC_SERVICE_NAME", Some(std::path::Path::new("dev.wheelhouse.hub")))]);
        let d = scratch("launchd-env");
        std::fs::create_dir_all(&d.0).unwrap();
        let p = d.0.join("tailscale");
        std::fs::write(&p, "#!/bin/sh\nprintf '{\"term\":\"%s\",\"xpc\":\"%s\"}\\n' \"${TERM:-}\" \"${XPC_SERVICE_NAME:-}\"\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        let v = json_from(&p, &["status", "--json"], Duration::from_secs(5)).expect("valid JSON");
        assert_eq!(v["term"], "dumb", "TERM must be set when parent has none");
        assert_eq!(v["xpc"], "", "XPC_SERVICE_NAME must be cleared");
    }
}
