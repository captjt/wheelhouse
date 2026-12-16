//! `wh doctor`: what's set up, what isn't, and what to do about each. It
//! reads the hub's API and this Mac, and changes nothing.

use anyhow::{Result, bail};
use serde_json::Value;
use std::path::Path;

#[derive(Default)]
struct Report {
    bad: usize,
    warn: usize,
}

impl Report {
    fn line(&mut self, mark: &str, what: &str, text: &str, fix: Option<&str>) {
        println!("  {mark} {what:<10} {text}");
        if let Some(f) = fix {
            println!("    {:<10} → {f}", "");
        }
    }
    fn ok(&mut self, what: &str, text: &str) {
        self.line("✓", what, text, None);
    }
    fn note(&mut self, what: &str, text: &str, fix: &str) {
        self.line("·", what, text, Some(fix));
    }
    fn warn(&mut self, what: &str, text: &str, fix: &str) {
        self.warn += 1;
        self.line("!", what, text, Some(fix));
    }
    fn bad(&mut self, what: &str, text: &str, fix: &str) {
        self.bad += 1;
        self.line("✗", what, text, Some(fix));
    }
}

fn git_checkout(p: &str) -> bool {
    crate::paths::expand(p).join(".git").exists()
}

fn get(path: &str) -> Option<Value> {
    crate::client::json("GET", path, None).ok()
}

pub fn run() -> Result<()> {
    let mut r = Report::default();
    println!("Wheelhouse doctor\n");

    println!("The hub");
    let Some(status) = get("/api/status") else {
        r.bad("hub", "not running, or not answering on its socket", "wh up (it starts at login after that), or wh serve in a terminal");
        offline(&mut r);
        return finish(r);
    };
    let commit = status["commit"].as_str().unwrap_or("unknown");
    let mine = env!("WH_COMMIT");
    r.ok("hub", &format!("running for {}m (pid {}), built from {commit}", status["uptime_secs"].as_u64().unwrap_or(0) / 60, status["pid"]));
    if commit != mine && commit != "unknown" && mine != "unknown" {
        r.warn("version", &format!("the hub runs {commit}, but this wh is {mine}"), "wh up restarts it on this one");
    }
    if crate::paths::home().join(format!("Library/LaunchAgents/{}.plist", crate::service::label())).exists() {
        r.ok("login", "starts at login (a LaunchAgent)");
    } else {
        r.note("login", "runs only while its terminal does", "wh up keeps it running, and starts it at login");
    }
    let state_dir = crate::paths::state_dir();
    {
        use std::os::unix::fs::PermissionsExt;
        match std::fs::metadata(&state_dir).map(|m| m.permissions().mode() & 0o077) {
            Ok(0) => r.ok("state", &format!("{} is yours alone", crate::paths::tilde(&state_dir.display().to_string()))),
            Ok(_) => r.bad("state", &format!("{} can be read by others", crate::paths::tilde(&state_dir.display().to_string())), "chmod 700 it: it holds your keys and the record"),
            Err(_) => r.warn("state", "can't read the state folder's permissions", "check WH_STATE"),
        }
    }

    store_files(&mut r);
    waiting_entries(&mut r);

    fleet(&mut r);

    println!("\nAgents");
    // Every runtime that's on this Mac should be followed; the one new
    // agents open in must be.
    for rt in status["runtimes"].as_array().into_iter().flatten() {
        let (name, title) = (rt["name"].as_str().unwrap_or("?"), rt["title"].as_str().unwrap_or("?"));
        let spawn = rt["spawn"] == true;
        let hint = match name {
            "herdr" => "is herdr-core running? hc server status",
            _ => "is Rex running? rex whoami says which server it's on",
        };
        if rt["connected"] == true {
            r.ok(name, &format!("following your {}{}", if name == "herdr" { "terminals" } else { "panes" }, if spawn { "; new agents open here" } else { "" }));
        } else if rt["installed"] != true {
            if spawn {
                r.bad(name, &format!("{title} isn't installed, and new agents open in it"), "install it, or set runtime in Settings");
            }
        } else {
            let msg = format!("not connected: {}", rt["error"].as_str().unwrap_or("connecting"));
            if spawn { r.bad(name, &msg, hint) } else { r.warn(name, &msg, hint) }
        }
    }
    if status["hooks"] == true {
        r.ok("hooks", "Claude Code's hooks are on: prompts, turns and /clear reach the record");
    } else {
        r.warn("hooks", "Claude Code's hooks are off: dockets get no prompts, turns or names", "wh hooks install");
    }

    println!("\nTools");
    match tool("gh") {
        Some(gh) => {
            let ok = std::process::Command::new(&gh)
                .args(["auth", "status"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if ok {
                r.ok("gh", "signed in: the hub posts and pushes with it, only what you approve");
            } else {
                r.warn("gh", "not signed in", "gh auth login (Review and Build read and write GitHub with it)");
            }
        }
        None => r.warn("gh", "not found", "brew install gh, then gh auth login"),
    }
    if tool("luajit").is_some() || std::env::var_os("WH_LUAJIT").is_some() || Path::new("/opt/homebrew/bin/luajit").exists() {
        r.ok("luajit", "found: it reads review.lua and build.lua");
    } else {
        r.warn("luajit", "not found, so review.lua and build.lua can't be read", "brew install luajit");
    }
    match status["tailnet"]["url"].as_str() {
        Some(u) => r.ok("tailnet", &format!("{u} (answers only {})", status["tailnet"]["owner"].as_str().unwrap_or("you"))),
        None => r.note("tailnet", "Tailscale not seen: the app is on this Mac only", "install Tailscale for your phone, then wh web --publish"),
    }
    match status["power"]["state"].as_str() {
        Some("awake") => r.ok("awake", "the hub keeps this Mac awake: agents work while it's locked"),
        Some("battery") => r.note("awake", "on battery, so the Mac sleeps as usual", "wh settings set power.on_battery true, to stay awake on battery too"),
        Some("failed") => {
            r.warn("awake", status["power"]["note"].as_str().unwrap_or("macOS wouldn't keep this Mac awake"), "wh doctor again; pmset -g assertions shows who holds what")
        }
        Some(_) => {
            let fix = match status["power"]["locked_by"].as_str() {
                Some(var) => format!("{var}=on where the hub starts (it overrides the setting), then restart the hub"),
                None => "wh settings set power.keep_awake true".into(),
            };
            r.note("awake", "the Mac sleeps when it's idle or locked, and agents stop until it wakes", &fix);
        }
        None => {}
    }

    println!("\nProtocols");
    let state = get("/api/state").unwrap_or_default();
    let settings = get("/api/settings").unwrap_or_default();
    if let Some(e) = settings["set_error"].as_str() {
        r.bad("settings", &format!("settings.json doesn't load: {e}"), "fix it, or move it aside; Settings rewrites it");
    }
    let review = get("/api/review").unwrap_or_default();
    match (review["enabled"].as_bool(), review["config_error"].as_str()) {
        (_, Some(e)) if review["enabled"] == true => r.bad("review", &format!("its config doesn't load: {e}"), "fix review.lua, or the setting named in the error"),
        (Some(true), _) => {
            if review["rex_reviewer_running"] == true {
                r.bad("review", "on, while rex-reviewer's watcher also runs: two tools would review the same PRs", "rex-reviewer down");
            } else if review["paused"] == true {
                r.note("review", "on, paused", "wh review resume");
            } else {
                r.ok("review", &format!("on: a checked review {}", review["post_rule"]["text"].as_str().unwrap_or("waits for you to post it")));
            }
        }
        _ => r.note("review", "off", "set up review.lua (docs/review.md), then wh review on"),
    }
    let build = get("/api/build").unwrap_or_default();
    if let Some(e) = build["config_error"].as_str() {
        r.bad("build", &format!("its config doesn't load: {e}"), "fix build.lua, or the setting named in the error");
    } else if build["paused"] == true {
        r.note("build", "paused: nothing starts or moves on its own", "wh build resume");
    } else {
        r.ok("build", "ready");
    }
    let repos = settings["build"]["config"]["repos"].as_object().cloned().unwrap_or_default();
    for (slug, repo) in &repos {
        let checkout = repo["checkout"].as_str().unwrap_or("");
        if !git_checkout(checkout) {
            r.warn(slug, &format!("{checkout} isn't a git checkout"), "clone it there, or change its checkout in build.lua or review.lua");
        } else if repo["checks"].as_array().is_none_or(|c| c.is_empty()) {
            r.note(slug, "no witnessed checks: done rests on what agents say, and merges", "add its checks in Settings → Repos (docs/verify.md)");
        } else {
            let names: Vec<&str> = repo["checks"].as_array().into_iter().flatten().filter_map(|c| c["name"].as_str()).collect();
            r.ok(slug, &format!("checks: {}", names.join(", ")));
        }
    }
    if state["linear"] == true {
        r.ok("linear", "a key is set: issues link and come in");
    } else {
        r.note("linear", "the hub has no key: it links issues a PR names, but can't read them", "wh setup-linear, so issues seed intents, comments come in, and intake works");
    }
    println!("\nMemory");
    memory(&mut r);

    println!("\nApps");
    let app = ["/Applications/Wheelhouse.app".into(), crate::paths::home().join("Applications/Wheelhouse.app")].into_iter().find(|p: &std::path::PathBuf| p.exists());
    match app {
        Some(p) => r.ok("mac app", &crate::paths::tilde(&p.display().to_string())),
        None => r.note("mac app", "Wheelhouse.app isn't installed", "just app (needs Xcode 26)"),
    }
    completion(&mut r);
    let attention = state["attention"].as_array().map_or(0, Vec::len);
    if attention > 0 {
        r.note("attention", &format!("{attention} docket{} need{} a look", if attention == 1 { "" } else { "s" }, if attention == 1 { "s" } else { "" }), "wh attention");
    }
    finish(r)
}

/// Fleet v2's checks (docs/fleet-v2.md §23.3), as the hub reads them
/// (`GET /api/v1/doctor`, no hub lock): each line `ok`, `note`, `warn` or
/// `bad`, with its fix. A hub older than M3 has none to give.
fn fleet(r: &mut Report) {
    println!("\nFleet");
    let Some(v) = get("/api/v1/doctor").filter(|v| v["checks"].is_array()) else {
        r.note("fleet", "the hub didn't say how its fleet is: it may be older than this wh", "wh up, to run this build's hub");
        return;
    };
    apply_fleet(r, &v);
}

/// Apply fleet checks from `/api/v1/doctor` to `r`: a non-ok check with no
/// fix keeps its level and counts, never falling through to `ok`.
fn apply_fleet(r: &mut Report, v: &Value) {
    for (mark, what, text, fix) in fleet_lines(v) {
        match mark {
            "ok" => r.ok(&what, &text),
            "note" => r.line("·", &what, &text, fix.as_deref()),
            "warn" => {
                r.warn += 1;
                r.line("!", &what, &text, fix.as_deref());
            }
            _ => {
                r.bad += 1;
                r.line("✗", &what, &text, fix.as_deref());
            }
        }
    }
}

/// Each check as a doctor line: (level, the name it's shown by, its text,
/// its fix).
fn fleet_lines(v: &Value) -> Vec<(&'static str, String, String, Option<String>)> {
    v["checks"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| {
            let level = match c["level"].as_str() {
                Some("note") => "note",
                Some("warn") => "warn",
                Some("bad") => "bad",
                _ => "ok",
            };
            let what = match c["check"].as_str().unwrap_or("fleet") {
                "control_plane" => "control",
                "workers_reporting" | "quarantined_worker" | "disk" | "command_backlog" => "workers",
                "duplicate_rex" | "rex_backend" => "rex",
                "rotation" => "key",
                "clock_skew" => "clocks",
                "stalled_attempts" | "queued_nowhere" => "runs",
                "accounts" => "accounts",
                "stopped_streams" | "event_store" | "below_floor" => "events",
                "change_feed" | "unreadable_subjects" => "feed",
                "invites" => "invites",
                "effects" => "effects",
                "lineages" => "lineages",
                _ => "fleet",
            };
            (level, what.to_string(), c["text"].as_str().unwrap_or_default().to_string(), c["fix"].as_str().map(str::to_string))
        })
        .collect()
}

/// Whether Tab completes `wh` in the shell this runs in (its hook exports
/// a mark), or will in the next one (its startup file has the line).
fn completion(r: &mut Report) {
    if let Ok(shell) = std::env::var(crate::complete::MARK) {
        return r.ok("completion", &format!("Tab completes wh in {shell}"));
    }
    let login = std::env::var("SHELL").unwrap_or_default();
    let home = crate::paths::home();
    let (name, rc) = match login.rsplit('/').next() {
        Some("zsh") => ("zsh", std::env::var_os("ZDOTDIR").map(std::path::PathBuf::from).unwrap_or_else(|| home.clone()).join(".zshrc")),
        Some("bash") => ("bash", home.join(".bashrc")),
        _ => return,
    };
    let shown = crate::paths::tilde(&rc.display().to_string());
    if std::fs::read_to_string(&rc).is_ok_and(|s| s.contains("wh completions")) {
        r.note("completion", &format!("{shown} has it, but this shell started before"), "open a new terminal");
    } else {
        r.note("completion", &format!("Tab doesn't complete wh in this {name}"), &format!("add eval \"$(wh completions {name})\" to {shown}"));
    }
}

/// Without a hub: what can still be checked here.
/// What's kept beside the store: a strands migration that failed, and the
/// copy from before strands (docs/fleet.md).
fn store_files(r: &mut Report) {
    let db = crate::paths::db();
    if let Ok(why) = std::fs::read_to_string(crate::store::strands_failed_path(&db)) {
        r.bad(
            "store",
            &format!("its strands couldn't be made, and it's as it was: {}", why.trim()),
            "install a build from before strands (it runs on this store), and report this",
        );
    }
    let copy = db.with_extension("db.pre-strands");
    if let Ok(m) = std::fs::metadata(&copy) {
        let days = m.modified().ok().and_then(|t| t.elapsed().ok()).map_or(0, |d| d.as_secs() / 86_400);
        r.note(
            "store",
            &format!("a copy from before strands, {} MB, {days} days old: {}", m.len() / 1_000_000, crate::paths::tilde(&copy.display().to_string())),
            "safe to delete once wh verify passes here: a build from before strands runs on this store as it is",
        );
    }
}

/// V2 (docs/fleet-v2.md §6.2): run entries a docket's pen took away
/// wait in `exec_record_outbox` until it's back, and are never dropped.
/// Each docket's are listed, with how many and how long, read straight
/// from the store (read only, as the hub's own readers do), so they show
/// with the hub down too.
fn waiting_entries(r: &mut Report) {
    let db = crate::paths::db();
    if !db.exists() {
        return;
    }
    let read = rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(anyhow::Error::from)
        .and_then(|c| {
            c.busy_timeout(std::time::Duration::from_secs(2))?;
            let has: bool = c.query_row("SELECT COUNT(*) > 0 FROM sqlite_master WHERE name = 'exec_record_outbox'", [], |r| r.get(0))?;
            if has { crate::control::record_outbox::waiting(&c) } else { Ok(Vec::new()) }
        });
    match read {
        Ok(rows) => {
            for (what, text, fix) in waiting_lines(&rows, time::OffsetDateTime::now_utc()) {
                r.note(&what, &text, &fix);
            }
        }
        Err(e) => r.warn("records", &format!("can't read the run entries waiting for a pen: {e:#}"), "wh doctor again; wh logs says more"),
    }
}

/// `wh doctor`'s line for each docket with run entries waiting for its
/// pen: "D-62: 2 run entries wait for its pen, queued …", and their age.
fn waiting_lines(rows: &[(String, i64, String)], now: time::OffsetDateTime) -> Vec<(String, String, String)> {
    rows.iter()
        .map(|(docket, n, at)| {
            let age = crate::time::parse(at).map(|t| (now - t).whole_seconds().max(0)).unwrap_or(0);
            let age = match age {
                s if s < 3600 => format!("{}m", s / 60),
                s if s < 2 * 86_400 => format!("{}h", s / 3600),
                s => format!("{} days", s / 86_400),
            };
            let entries = if *n == 1 { "1 run entry waits".to_string() } else { format!("{n} run entries wait") };
            (
                "records".to_string(),
                format!("{docket}: {entries} for its pen, queued {at}"),
                format!("{age} old: they go on the record when {docket}'s pen is back here (wh pen ask {docket}); never dropped"),
            )
        })
        .collect()
}

fn offline(r: &mut Report) {
    store_files(r);
    waiting_entries(r);
    if tool("luajit").is_none() && !Path::new("/opt/homebrew/bin/luajit").exists() {
        r.warn("luajit", "not found, so review.lua and build.lua can't be read", "brew install luajit");
    }
    if tool("gh").is_none() {
        r.warn("gh", "not found", "brew install gh, then gh auth login");
    }
    completion(r);
}

fn tool(name: &str) -> Option<std::path::PathBuf> {
    if name == "gh"
        && let Some(p) = std::env::var_os("WH_GH")
    {
        return Some(p.into());
    }
    crate::paths::which(name).or_else(|| ["/opt/homebrew/bin", "/usr/local/bin"].iter().map(|d| Path::new(d).join(name)).find(|p| p.exists()))
}

fn finish(r: Report) -> Result<()> {
    println!();
    match (r.bad, r.warn) {
        (0, 0) => println!("Everything checks out."),
        (0, w) => println!("{w} thing{} to look at.", if w == 1 { "" } else { "s" }),
        (b, _) => bail!("{b} problem{} to fix.", if b == 1 { "" } else { "s" }),
    }
    Ok(())
}

/// How the hub's memory is set up: what it holds and hands out, and how a
/// prompt's memories are found.
fn memory(r: &mut Report) {
    let Some(mem) = get("/api/memory/stats").filter(|m| m["find"].is_object()) else {
        r.warn("memory", "the hub didn't say how its memory is set up: it may be older than this wh", "wh up, to run this build's hub");
        return;
    };
    let find = &mem["find"];
    if let Some(why) = find["off"].as_str() {
        // The message starts with the variable that turned it off.
        let var = why.split_whitespace().next().unwrap_or("WH_MEMORY_MODE");
        r.note("memory", why, &format!("unset {var} in the shell you run wh up from, then wh up"));
        if var == "WH_MEMORY_MODE" {
            return;
        }
    }
    let repos = mem["repos"].as_array().cloned().unwrap_or_default();
    let n = |field: &str| repos.iter().map(|x| x[field].as_i64().unwrap_or(0)).sum::<i64>();
    let (handed, waiting) = (n("accepted") + n("agent"), n("pending"));
    let held = repos.iter().filter(|x| ["accepted", "agent", "pending"].iter().any(|f| x[*f].as_i64().unwrap_or(0) > 0)).count();
    let wait = if waiting > 0 { format!(", {waiting} waiting for you (wh memory list --all)") } else { String::new() };
    r.ok("memory", &format!("{handed} memories handed out as prompts fit them, in {held} repos{wait}"));
    let live = find["live"].as_i64().unwrap_or(0);
    if find["embedding"] == true {
        let model = find["model"].as_str().unwrap_or("the model");
        let vectors = find["vectors"].as_i64().map_or("?".to_string(), |v| v.to_string());
        r.ok("meaning", &format!("found by keywords and meaning ({model}; {vectors} of {live} embedded)"));
    } else {
        r.note("meaning", "found by keywords alone: the embedding model isn't here", "wh memory model (about 135 MB)");
    }
    let asked = find["llm_asked"].as_str().unwrap_or("");
    match find["llm"].as_str() {
        Some("off") | None if asked == "claude" => {
            r.warn("pick", "WH_MEMORY_LLM=claude, but the hub found no claude, so no model picks", "export WH_CLAUDE=<path to claude>, then wh up")
        }
        Some("off") | None if asked == "api" => r.warn("pick", "WH_MEMORY_LLM=api, but the hub has no key, so no model picks", "wh memory key, then wh up"),
        Some("off") | None => r.note("pick", "no model picks: the closest above a floor are handed out", "wh memory key, for a model to pick"),
        Some(l) => r.ok("pick", &format!("a model picks from the shortlist ({l})")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// V2 (pen-away.json's `never_returns`): a docket's queued run entries
    /// are listed by docket, with how many and how old.
    #[test]
    fn run_entries_waiting_for_a_pen_are_listed_by_docket_and_age() {
        let f: Value = serde_json::from_str(&std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/execution/v1/api/pen-away.json")).unwrap()).unwrap();
        let now = crate::time::parse("2026-12-12T23:40:05.010Z").unwrap();
        let rows = vec![("D-62".to_string(), 2, "2026-12-12T21:40:05.010Z".to_string()), ("D-9".to_string(), 1, "2026-12-09T23:40:05.010Z".to_string())];
        let lines = waiting_lines(&rows, now);
        assert_eq!(lines[0].1, f["never_returns"]["doctor"].as_str().unwrap(), "pen-away.json's line");
        assert_eq!(lines[0].2, "2h old: they go on the record when D-62's pen is back here (wh pen ask D-62); never dropped");
        assert_eq!((lines[1].1.as_str(), lines[1].2.starts_with("3 days old")), ("D-9: 1 run entry waits for its pen, queued 2026-12-09T23:40:05.010Z", true));
    }

    /// §23.3: each fleet check is a doctor line, its level and fix kept,
    /// shown under a short name.
    #[test]
    fn fleet_checks_are_doctor_lines() {
        let v = serde_json::json!({ "checks": [
            { "check": "control_plane", "level": "ok", "text": "control plane c9f0f895, its own worker linked" },
            { "check": "workers_reporting", "level": "warn", "text": "mbp hasn't reported for 12 min", "fix": "wake it, or wh workers drain mbp" },
            { "check": "duplicate_rex", "level": "bad", "text": "mbp and mini report the same Rex", "fix": "wh workers revoke mini" },
            { "check": "invites", "level": "note", "text": "1 invite expired unused (mini)", "fix": "none: they're dead" },
            { "check": "effects", "level": "bad", "text": "effect 5ff69b3a (D-40 pr create on acme/api#88) has been unknown for 15 min", "fix": "wh effect show 5ff69b3a, then wh effect resolve 5ff69b3a --as confirmed|failed --reason TEXT" },
            { "check": "lineages", "level": "warn", "text": "build:D-40 (D-40) is parked (checkpoint incomplete)", "fix": "wh lineage show build:D-40" },
            { "check": "something_newer", "level": "weird", "text": "a check this wh doesn't know" },
        ] });
        let lines = fleet_lines(&v);
        let got: Vec<(&str, &str, &str)> = lines.iter().map(|(l, w, t, _)| (*l, w.as_str(), t.as_str())).collect();
        assert_eq!(
            got,
            [
                ("ok", "control", "control plane c9f0f895, its own worker linked"),
                ("warn", "workers", "mbp hasn't reported for 12 min"),
                ("bad", "rex", "mbp and mini report the same Rex"),
                ("note", "invites", "1 invite expired unused (mini)"),
                ("bad", "effects", "effect 5ff69b3a (D-40 pr create on acme/api#88) has been unknown for 15 min"),
                ("warn", "lineages", "build:D-40 (D-40) is parked (checkpoint incomplete)"),
                ("ok", "fleet", "a check this wh doesn't know"),
            ]
        );
        assert_eq!(lines[1].3.as_deref(), Some("wake it, or wh workers drain mbp"));
    }

    /// Review r1 Nit 7: a non-ok check with no fix keeps its level and
    /// increments warn/bad rather than falling through to ok.
    #[test]
    fn a_non_ok_fleet_check_without_a_fix_is_not_ok() {
        let v = serde_json::json!({ "checks": [
            { "check": "control_plane", "level": "ok", "text": "ok line" },
            { "check": "invites", "level": "note", "text": "note without fix" },
            { "check": "disk", "level": "warn", "text": "warn without fix" },
            { "check": "duplicate_rex", "level": "bad", "text": "bad without fix" },
        ] });
        let mut r = Report::default();
        apply_fleet(&mut r, &v);
        assert_eq!((r.warn, r.bad), (1, 1));
    }

    /// The list reads the store as M1-B's queue keeps it.
    #[test]
    fn the_list_comes_from_the_queue() {
        let core = crate::hub::test_core();
        let c = core.store.conn();
        for (seq, docket, at) in [(1, "D-62", "2026-12-12T21:40:05.010Z"), (2, "D-62", "2026-12-12T21:41:00.000Z"), (3, "D-3", "2026-12-12T22:00:00.000Z")] {
            c.execute(
                "INSERT INTO exec_record_outbox (seq, docket, kind, data, run_id, queued_at) VALUES (?1, ?2, 'observed', '{}', '8a0c2e4a6c8e0a2c4e6a8c0e2a4c6e8b', ?3)",
                rusqlite::params![seq, docket, at],
            )
            .unwrap();
        }
        let rows = crate::control::record_outbox::waiting(c).unwrap();
        assert_eq!(rows, [("D-62".to_string(), 2, "2026-12-12T21:40:05.010Z".to_string()), ("D-3".to_string(), 1, "2026-12-12T22:00:00.000Z".to_string())]);
    }
}
