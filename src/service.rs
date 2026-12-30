//! Running the hub as a LaunchAgent: `wh up`, `down`, `logs` (from rex-inbox).

use anyhow::{Context, Result, bail};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use crate::paths::home;

/// The daily hub's LaunchAgent.
pub const LABEL: &str = "dev.wheelhouse.hub";

/// The thin worker daemon's LaunchAgent (`wh up --worker`).
pub const WORKER_LABEL: &str = "dev.wheelhouse.worker";

/// This hub's LaunchAgent: `$WH_LABEL` for a second hub beside the daily one
/// (Wheelhouse Dev's is `dev.wheelhouse.hub.dev`), else [`LABEL`].
pub fn label() -> String {
    label_from(std::env::var("WH_LABEL").ok())
}

fn label_from(env: Option<String>) -> String {
    env.map(|l| l.trim().to_string()).filter(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')).unwrap_or_else(|| LABEL.to_string())
}

/// A second hub (its own label) has its own state and address too, so its
/// LaunchAgent never starts on the daily hub's database or port.
fn second_hub_ok(label: &str, set: impl Fn(&str) -> bool) -> Result<()> {
    if label == LABEL {
        return Ok(());
    }
    for var in ["WH_STATE", "WH_HTTP"] {
        if !set(var) {
            bail!("WH_LABEL={label} is a second hub: give it its own {var} too (wh-dev does)");
        }
    }
    Ok(())
}

/// The daily hub, not a second one.
pub(crate) fn is_daily() -> bool {
    label() == LABEL
}

fn daily() -> bool {
    is_daily()
}
/// The label early builds used: `wh up` and `wh down` retire it.
const OLD_LABEL: &str = "io.github.captjt.wheelhouse";

/// Stop and remove the LaunchAgent early builds installed, if it's there.
fn retire_old(domain: &str) {
    let old = home().join(format!("Library/LaunchAgents/{OLD_LABEL}.plist"));
    if old.exists() {
        let _ = Command::new("launchctl").args(["bootout", &format!("{domain}/{OLD_LABEL}")]).output();
        let _ = std::fs::remove_file(&old);
    }
}

pub(crate) fn hub_plist_path() -> PathBuf {
    plist()
}

fn plist() -> PathBuf {
    home().join(format!("Library/LaunchAgents/{}.plist", label()))
}

pub fn log() -> PathBuf {
    log_for(&label())
}

pub fn worker_log() -> PathBuf {
    home().join("Library/Logs/wheelhouse-worker.log")
}

pub(crate) fn worker_plist_path() -> PathBuf {
    worker_plist()
}

fn worker_plist() -> PathBuf {
    home().join(format!("Library/LaunchAgents/{WORKER_LABEL}.plist"))
}

fn log_for(label: &str) -> PathBuf {
    if label == LABEL { home().join("Library/Logs/wheelhouse.log") } else { home().join(format!("Library/Logs/{label}.log")) }
}

fn domain() -> Result<String> {
    Ok(format!("gui/{}", std::fs::metadata(home())?.uid()))
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Whether this Mac's local hub answers on its Unix socket (never routed to a
/// remote control plane).
pub fn hub_answers() -> bool {
    crate::client::call_local("GET", "/api/status", &[], None, Duration::from_secs(2)).is_ok_and(|(s, _)| s == 200)
}

/// Whether this Mac's thin worker daemon (`wh worker serve`) answers on its
/// local Unix socket.
pub fn worker_answers() -> bool {
    crate::client::call_local("GET", "/api/v1/worker/mode", &[], None, Duration::from_secs(2)).is_ok_and(|(s, _)| s == 200)
}

fn local_socket_busy() -> bool {
    std::os::unix::net::UnixStream::connect(crate::paths::socket()).is_ok()
}

fn wait_socket_clear(limit: Duration) -> bool {
    let deadline = std::time::Instant::now() + limit;
    while local_socket_busy() {
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    true
}

fn stop_foreground() -> Result<()> {
    let _ = crate::client::call_local("POST", "/api/hub/stop", &[], Some(&serde_json::json!({})), Duration::from_secs(3));
    if !wait_socket_clear(Duration::from_secs(3)) {
        bail!("another Wheelhouse daemon is running on {} and didn't stop; stop it, then try again", crate::paths::socket().display());
    }
    Ok(())
}

fn launchd_has(domain: &str, label: &str) -> Result<bool> {
    Ok(Command::new("launchctl").args(["print", &format!("{domain}/{label}")]).output()?.status.success())
}

fn launch_path() -> String {
    // A LaunchAgent's PATH is short: add rex, Homebrew, ~/.local/bin, cargo, Tailscale.
    let rex_dir = crate::runtime::rex::rex_bin().parent().map(|p| p.display().to_string()).unwrap_or_default();
    let local_bin = home().join(".local/bin").display().to_string();
    let cargo = home().join(".cargo/bin").display().to_string();
    [rex_dir.as_str(), "/opt/homebrew/bin", "/usr/local/bin", &local_bin, &cargo, "/usr/bin", "/bin", "/usr/sbin", "/sbin"].join(":")
}

fn plist_xml(label: &str, args: &[&str], env: &str, log: &std::path::Path, interactive: bool) -> String {
    let mut argv = String::new();
    for arg in args {
        argv.push_str(&format!("    <string>{}</string>\n", xml(arg)));
    }
    let proc_type = if interactive { "  <key>ProcessType</key><string>Interactive</string>\n" } else { "" };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{label}</string>
  <key>ProgramArguments</key>
  <array>
{argv}  </array>
  <key>EnvironmentVariables</key>
  <dict>
{env}  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>10</integer>
{proc_type}  <key>StandardOutPath</key><string>{log}</string>
  <key>StandardErrorPath</key><string>{log}</string>
</dict>
</plist>
"#,
        label = xml(label),
        log = xml(&log.display().to_string()),
    )
}

pub fn up() -> Result<()> {
    let label = label();
    second_hub_ok(&label, |var| std::env::var_os(var).is_some())?;
    let exe = crate::paths::stable_exe()?;
    if exe.components().any(|c| c.as_os_str() == "target") {
        eprintln!("wh: note: running from a build folder ({}); `cargo install --path .` gives a stable path", exe.display());
    }
    let domain = domain()?;
    if daily() && (launchd_has(&domain, WORKER_LABEL)? || worker_plist().exists()) {
        // Switching back from thin worker to full hub: remove the competing
        // worker plist so both don't race over wh.sock at next login.
        let _ = Command::new("launchctl").args(["bootout", &format!("{domain}/{WORKER_LABEL}")]).output();
        let _ = std::fs::remove_file(worker_plist());
        wait_socket_clear(Duration::from_secs(3));
        println!("stopped the thin worker LaunchAgent ({WORKER_LABEL})");
    }
    if local_socket_busy() && !launchd_has(&domain, &label)? {
        // A hub or worker started by hand in a pane: hand over to launchd.
        stop_foreground()?;
        println!("stopped the hub that was running by hand");
    }
    let path = launch_path();
    let mut env = format!("    <key>PATH</key><string>{}</string>\n", xml(&path));
    // SHELL too: agents get your interactive shell's PATH, from the shell you use.
    // And what makes a second hub one: its label, config and what it leaves alone.
    for var in [
        "WH_STATE",
        "WH_SOCKET",
        "WH_HTTP",
        "WH_TAILNET",
        "WH_REX",
        "WH_OWNER",
        "WH_LABEL",
        "WH_FLAVOR",
        "WH_CONFIG",
        "WH_SETTINGS",
        "WH_NOTIFY",
        "WH_LINEAR_OFF",
        "WH_REVIEW_CONFIG",
        "WH_BUILD_CONFIG",
        "WH_REVIEW_DATA",
        "WH_BUILD_DATA",
        "WH_REVIEW_CACHE",
        "WH_REVIEW_SESSION",
        "WH_BUILD_SESSION",
        "WH_GH",
        "WH_TAILSCALE",
        "USER",
        "HOME",
        "SHELL",
        // Memory's switches and budgets (never a key: `wh memory key` keeps it in the Keychain).
        "WH_MEMORY_MODE",
        "WH_MEMORY_AUTO",
        "WH_MEMORY_AUTO_BUDGET",
        "WH_MEMORY_INDEX_BUDGET",
        "WH_MEMORY_DIGEST_BUDGET",
        "WH_MEMORY_LLM",
        "WH_MEMORY_EMBED",
        "WH_MEMORY_FLOOR",
        "WH_MEMORY_PICK_MS",
        "WH_CLAUDE",
    ] {
        if let Ok(v) = std::env::var(var) {
            // A pane's own switch would become every session's.
            if matches!(var, "WH_MEMORY_MODE" | "WH_MEMORY_AUTO") {
                println!("note: {var}={v} goes to the hub, where it applies to every session; unset it here and run wh up again if it was meant for one pane");
            }
            env.push_str(&format!("    <key>{var}</key><string>{}</string>\n", xml(&v)));
        }
    }
    let log = log();
    let exe_str = exe.display().to_string();
    let body = plist_xml(&label, &[&exe_str, "serve"], &env, &log, true);
    for dir in [plist().parent().map(PathBuf::from), log.parent().map(PathBuf::from)].into_iter().flatten() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(plist(), body).with_context(|| format!("writing {}", plist().display()))?;
    // Replace a running one, so `up` also picks up a new binary.
    if daily() {
        retire_old(&domain);
    }
    let _ = Command::new("launchctl").args(["bootout", &format!("{domain}/{label}")]).output();
    std::thread::sleep(Duration::from_millis(500));
    let out = Command::new("launchctl").args(["bootstrap", &domain, &plist().display().to_string()]).output()?;
    if !out.status.success() {
        bail!("launchctl bootstrap: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    for _ in 0..80 {
        if hub_answers() {
            println!("Wheelhouse is up ({label}); logs: {}", crate::paths::tilde(&log.display().to_string()));
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!("the hub didn't answer within 8s; see {}", log.display())
}

/// `wh up --worker`: run the thin worker daemon (`wh worker serve`) at login
/// via launchd (`dev.wheelhouse.worker`). When using the default socket, stops
/// and removes any competing full-hub LaunchAgent (`dev.wheelhouse.hub`) so
/// both don't race over `wh.sock` on reboot.
pub fn up_worker() -> Result<()> {
    let exe = crate::paths::stable_exe()?;
    if exe.components().any(|c| c.as_os_str() == "target") {
        eprintln!("wh: note: running from a build folder ({}); `cargo install --path .` gives a stable path", exe.display());
    }
    let domain = domain()?;
    let default_sock = std::env::var_os("WH_STATE").is_none() && std::env::var_os("WH_SOCKET").is_none();
    let hub_plist = home().join(format!("Library/LaunchAgents/{LABEL}.plist"));
    if default_sock && (launchd_has(&domain, LABEL)? || hub_plist.exists()) {
        retire_old(&domain);
        let _ = Command::new("launchctl").args(["bootout", &format!("{domain}/{LABEL}")]).output();
        let _ = std::fs::remove_file(&hub_plist);
        wait_socket_clear(Duration::from_secs(3));
        println!("stopped the hub LaunchAgent ({LABEL})");
    }
    if local_socket_busy() && !launchd_has(&domain, WORKER_LABEL)? {
        stop_foreground()?;
        println!("stopped the daemon that was running by hand");
    }
    let path = launch_path();
    let mut env = format!("    <key>PATH</key><string>{}</string>\n", xml(&path));
    for var in ["WH_STATE", "WH_SOCKET", "WH_CONFIG", "WH_SETTINGS", "WH_REX", "WH_CONTROL", "WH_CLAUDE", "USER", "HOME", "SHELL"] {
        if let Ok(v) = std::env::var(var) {
            env.push_str(&format!("    <key>{var}</key><string>{}</string>\n", xml(&v)));
        }
    }
    let log = worker_log();
    let exe_str = exe.display().to_string();
    let body = plist_xml(WORKER_LABEL, &[&exe_str, "worker", "serve"], &env, &log, true);
    let plist_path = worker_plist();
    for dir in [plist_path.parent(), log.parent()].into_iter().flatten() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&plist_path, body).with_context(|| format!("writing {}", plist_path.display()))?;
    let _ = Command::new("launchctl").args(["bootout", &format!("{domain}/{WORKER_LABEL}")]).output();
    std::thread::sleep(Duration::from_millis(500));
    wait_socket_clear(Duration::from_secs(2));
    let out = Command::new("launchctl").args(["bootstrap", &domain, &plist_path.display().to_string()]).output()?;
    if !out.status.success() {
        bail!("launchctl bootstrap: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    for _ in 0..80 {
        if worker_answers() {
            println!("Wheelhouse worker is up ({WORKER_LABEL}); logs: {}", crate::paths::tilde(&log.display().to_string()));
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!("the worker didn't answer within 8s; see {}", log.display())
}

pub fn down() -> Result<()> {
    let domain = domain()?;
    if daily() {
        retire_old(&domain);
    }
    let out = Command::new("launchctl").args(["bootout", &format!("{domain}/{}", label())]).output()?;
    if !out.status.success() {
        if daily() && launchd_has(&domain, WORKER_LABEL)? {
            return down_worker();
        }
        if !hub_answers() && !worker_answers() {
            println!("Wheelhouse wasn't running");
            return Ok(());
        }
    }
    println!("Wheelhouse stopped");
    Ok(())
}

/// `wh down --worker`.
pub fn down_worker() -> Result<()> {
    let out = Command::new("launchctl").args(["bootout", &format!("{}/{WORKER_LABEL}", domain()?)]).output()?;
    if !out.status.success() && !worker_answers() {
        println!("Wheelhouse worker wasn't running");
        return Ok(());
    }
    println!("Wheelhouse worker stopped");
    Ok(())
}

pub fn logs(lines: usize, worker: bool) -> Result<()> {
    let path = if worker || (daily() && worker_answers() && !hub_answers()) { worker_log() } else { log() };
    let text = tail(&path, 256 * 1024);
    let all: Vec<&str> = text.lines().collect();
    for l in &all[all.len().saturating_sub(lines)..] {
        println!("{l}");
    }
    Ok(())
}

/// The last `bytes` of a file, from a line's start.
fn tail(path: &std::path::Path, bytes: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else { return String::new() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(bytes)));
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf).into_owned();
    if len > bytes { text.split_once('\n').map(|(_, rest)| rest.to_string()).unwrap_or(text) } else { text }
}

/// Keep a log that's always open for appending (launchd's, the hooks')
/// small: past `max`, its last part is kept beside it as `.1`, and it starts
/// over. Writers append, so they carry on at the new end.
pub fn trim_log(path: &std::path::Path, max: u64) {
    if std::fs::metadata(path).map(|m| m.len()).unwrap_or(0) <= max {
        return;
    }
    let kept = tail(path, max / 4);
    let _ = std::fs::write(path.with_extension("log.1"), kept);
    if let Ok(f) = std::fs::OpenOptions::new().write(true).open(path) {
        let _ = f.set_len(0);
    }
}

/// Trim the hub's logs now and every hour.
pub async fn trim_logs(_shared: crate::hub::Shared) {
    loop {
        trim_log(&log(), 8 << 20);
        trim_log(&crate::paths::state_dir().join("hook.log"), 2 << 20);
        tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
    }
}

/// A workspace hub's LaunchAgent, beside (never instead of) the daily hub.
const WORKSPACE_LABEL: &str = "dev.wheelhouse.workspace";

/// `wh up --workspace`: run a workspace hub at login on this Mac, for a
/// team on an always-on Mac (docs/teams.md). Its state and address are its
/// own: `~/.local/state/wheelhouse-workspace` and 127.0.0.1:7700.
pub fn up_workspace() -> Result<()> {
    let exe = crate::paths::stable_exe()?;
    let addr = crate::team::workspace::http_addr()?;
    let log = home().join("Library/Logs/wheelhouse-workspace.log");
    let path = ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"].join(":");
    let mut env = format!("    <key>PATH</key><string>{}</string>\n", xml(&path));
    for var in ["WH_WORKSPACE_HTTP", "USER", "HOME"] {
        if let Ok(v) = std::env::var(var) {
            env.push_str(&format!("    <key>{var}</key><string>{}</string>\n", xml(&v)));
        }
    }
    // Its own state, whatever WH_STATE the shell has for the daily hub.
    env.push_str(&format!("    <key>WH_STATE</key><string>{}</string>\n", xml(&home().join(".local/state/wheelhouse-workspace").display().to_string())));
    let body = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{WORKSPACE_LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>serve</string>
    <string>--workspace</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
{env}  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>StandardOutPath</key><string>{log}</string>
  <key>StandardErrorPath</key><string>{log}</string>
</dict>
</plist>
"#,
        exe = xml(&exe.display().to_string()),
        log = xml(&log.display().to_string()),
    );
    let plist = home().join(format!("Library/LaunchAgents/{WORKSPACE_LABEL}.plist"));
    for dir in [plist.parent(), log.parent()].into_iter().flatten() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&plist, body).with_context(|| format!("writing {}", plist.display()))?;
    let domain = domain()?;
    let _ = Command::new("launchctl").args(["bootout", &format!("{domain}/{WORKSPACE_LABEL}")]).output();
    std::thread::sleep(Duration::from_millis(500));
    let out = Command::new("launchctl").args(["bootstrap", &domain, &plist.display().to_string()]).output()?;
    if !out.status.success() {
        bail!("launchctl bootstrap: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    for _ in 0..80 {
        if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok() {
            println!("The workspace hub is up on {addr} ({WORKSPACE_LABEL}). Publish it on your tailnet: tailscale serve --bg {}", addr.port());
            println!("Its setup code (until a workspace is made) is in {}", crate::paths::tilde(&log.display().to_string()));
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!("the workspace hub didn't answer within 8s; see {}", log.display())
}

/// `wh down --workspace`.
pub fn down_workspace() -> Result<()> {
    let out = Command::new("launchctl").args(["bootout", &format!("{}/{WORKSPACE_LABEL}", domain()?)]).output()?;
    println!("{}", if out.status.success() { "The workspace hub stopped" } else { "The workspace hub wasn't running" });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_hub_has_its_own_label_and_log() {
        assert_eq!(label_from(None), LABEL);
        assert_eq!(label_from(Some(" ".into())), LABEL);
        assert_eq!(label_from(Some("dev.wheelhouse.hub.dev".into())), "dev.wheelhouse.hub.dev");
        // Nothing that could leave ~/Library/LaunchAgents.
        assert_eq!(label_from(Some("../evil".into())), LABEL);
        assert!(log_for(LABEL).ends_with("Library/Logs/wheelhouse.log"));
        assert!(log_for("dev.wheelhouse.hub.dev").ends_with("Library/Logs/dev.wheelhouse.hub.dev.log"));
    }

    #[test]
    fn a_second_hub_never_starts_on_the_daily_ones_state() {
        let dev = "dev.wheelhouse.hub.dev";
        assert!(second_hub_ok(LABEL, |_| false).is_ok(), "the daily hub needs nothing set");
        assert!(second_hub_ok(dev, |_| false).is_err());
        assert!(second_hub_ok(dev, |v| v == "WH_STATE").is_err(), "its own address too");
        assert!(second_hub_ok(dev, |v| v == "WH_HTTP").is_err(), "its own state too");
        assert!(second_hub_ok(dev, |_| true).is_ok());
    }

    #[test]
    fn worker_plist_runs_thin_worker_with_local_bin_in_path() {
        let path = launch_path();
        assert!(path.contains(".local/bin"), "LaunchAgent PATH should keep ~/.local/bin: {path}");
        assert!(path.contains(".cargo/bin"), "LaunchAgent PATH should keep ~/.cargo/bin: {path}");
        let env = format!("    <key>PATH</key><string>{}</string>\n", xml(&path));
        let xml_doc = plist_xml(WORKER_LABEL, &["/Users/you/.cargo/bin/wh", "worker", "serve"], &env, std::path::Path::new("/Users/you/Library/Logs/wheelhouse-worker.log"), true);
        assert!(xml_doc.contains("<string>dev.wheelhouse.worker</string>"));
        assert!(xml_doc.contains("<string>/Users/you/.cargo/bin/wh</string>\n    <string>worker</string>\n    <string>serve</string>"));
        assert!(xml_doc.contains("<key>RunAtLoad</key><true/>"));
        assert!(xml_doc.contains("<key>KeepAlive</key><true/>"));
        assert!(xml_doc.contains("<key>ProcessType</key><string>Interactive</string>"));
        assert!(xml_doc.contains("wheelhouse-worker.log"));
        assert!(worker_log().ends_with("Library/Logs/wheelhouse-worker.log"));
    }

    #[test]
    fn hub_and_worker_plists_use_stable_homebrew_opt_exe() {
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-svc-opt-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        let bin = dir.join("Cellar/wheelhouse/0.2.0/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("wh"), "").unwrap();
        std::fs::create_dir_all(dir.join("opt")).unwrap();
        std::os::unix::fs::symlink("../Cellar/wheelhouse/0.2.0", dir.join("opt/wheelhouse")).unwrap();

        let stable = crate::paths::stable_exe_for(&bin.join("wh"));
        let stable_str = stable.display().to_string();
        assert!(stable_str.ends_with("opt/wheelhouse/bin/wh"), "expected opt link, got {stable_str}");
        assert!(!stable_str.contains("Cellar"), "Cellar path must not leak into plist: {stable_str}");

        let env = format!("    <key>PATH</key><string>{}</string>\n", xml(&launch_path()));
        let hub_xml = plist_xml(LABEL, &[&stable_str, "serve"], &env, std::path::Path::new("/Users/you/Library/Logs/wheelhouse.log"), true);
        assert!(hub_xml.contains(&format!("<string>{stable_str}</string>\n    <string>serve</string>")));
        assert!(!hub_xml.contains("Cellar"));

        let worker_xml = plist_xml(WORKER_LABEL, &[&stable_str, "worker", "serve"], &env, std::path::Path::new("/Users/you/Library/Logs/wheelhouse-worker.log"), true);
        assert!(worker_xml.contains(&format!("<string>{stable_str}</string>\n    <string>worker</string>\n    <string>serve</string>")));
        assert!(!worker_xml.contains("Cellar"));
    }
}
