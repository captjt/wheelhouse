//! `wh fleet`: make a fleet, pair a Mac, back up the root key, and see how
//! following goes (docs/fleet.md, "Pairing").

use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::Subcommand;
use serde_json::{Value, json};
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::backup;
use super::link::{backed_up_path, root_path, write_secret};
use crate::client;
use crate::record::{Key, hex};

#[derive(Subcommand)]
pub enum FleetCmd {
    /// Make a fleet of this Mac: it holds the root key, writes the fleet
    /// log, and adds the others. Once, on the MacBook Pro.
    Init {
        /// The fleet's name, as you'd say it.
        #[arg(long, default_value = "My Macs")]
        name: String,
        /// This Mac's node id: as fleet.node says (checked, not set).
        #[arg(long)]
        node: Option<String>,
        /// This Mac's docket prefix: as fleet.prefix says (checked, not set).
        #[arg(long)]
        prefix: Option<String>,
    },
    /// Ready this Mac to join: prints six words and a pairing code to take
    /// to the Mac that holds the root (wh fleet add there).
    Join {
        /// Where the other Mac reaches this one's hub: https://studio.<tailnet>.ts.net
        #[arg(long)]
        url: String,
    },
    /// Add a Mac that ran wh fleet join, from the Mac that holds the root.
    Add {
        node: String,
        #[arg(long)]
        prefix: String,
        /// The pairing code it printed. Asked for when left out.
        #[arg(long)]
        code: Option<String>,
        /// The six words it showed. Asked for when left out: read them off
        /// the other Mac's screen, not from anything it sent.
        #[arg(long)]
        fingerprint: Option<String>,
        /// Where the other Mac reaches this one's hub: https://mbp.<tailnet>.ts.net
        #[arg(long)]
        url: String,
    },
    /// Seal the root key under a passphrase into FILE, to keep off both
    /// Macs. Before adding any Mac.
    BackupRoot { file: PathBuf },
    /// Open a sealed root key: with --check, only say whether it opens and
    /// which key it is (the drill); without, make it this Mac's root key.
    RestoreRoot {
        file: PathBuf,
        #[arg(long)]
        check: bool,
    },
    /// On the Mac holding the root key: write on the fleet log that NODE is
    /// gone for good (lost, wiped, stolen). Nothing it signs from now is
    /// taken in; each docket whose pen it held comes back to its home. It
    /// can't be undone: a Mac revoked joins again as a new node.
    Revoke {
        node: String,
        #[arg(long)]
        reason: String,
        /// Don't ask to type NODE again.
        #[arg(long)]
        yes: bool,
    },
    /// Stop following every peer. With --drop, take the dockets they
    /// opened out of this Mac's store, whole: it keeps only its own.
    Leave {
        #[arg(long)]
        drop: bool,
    },
    /// Follow a strand this Mac stopped following (a fork, a refusal) again,
    /// from what it holds.
    Follow { docket: String, node: String },
    /// Ask every peer for what's new now.
    Sync,
    /// This Mac's open dockets by repo, your own (OWNER) apart from the
    /// rest, and which are served now: to choose fleet.serve.
    Repos {
        /// Your GitHub login (OWNER), to list your own repos apart from the rest.
        #[arg(long)]
        mine: Option<String>,
    },
    /// Where Review and Build's intake run, whether either waits, and
    /// whether moving one here is safe now (docs/fleet.md, "Controllers on
    /// either Mac").
    Controllers {
        #[arg(long)]
        json: bool,
    },
}

fn call(path: &str, body: Value) -> Result<Value> {
    client::json_within("POST", path, Some(&body), Duration::from_secs(90))
}

/// A line typed at the terminal, or the next line of stdin when it isn't one.
fn ask(prompt: &str) -> Result<String> {
    if std::io::stdin().is_terminal() {
        eprint!("{prompt}");
        std::io::stderr().flush()?;
    }
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

fn passphrase(prompt: &str) -> Result<String> {
    if std::io::stdin().is_terminal() { Ok(rpassword::prompt_password(prompt)?) } else { ask("") }
}

pub fn run(cmd: Option<FleetCmd>) -> Result<()> {
    match cmd {
        None => print_status(&client::json("GET", "/api/fleet", None)?["fleet"]),
        Some(FleetCmd::Init { name, node, prefix }) => {
            let me = client::json("GET", "/api/fleet", None)?;
            for (flag, want, have) in [("--node", node, &me["node"]), ("--prefix", prefix, &me["prefix"])] {
                if let Some(w) = want {
                    ensure!(have == w.as_str(), "{flag} {w}, but this hub runs as {have}: set fleet.node and fleet.prefix in settings.json and restart it first");
                }
            }
            let v = call("/api/fleet/init", json!({ "name": name }))?;
            println!(
                "Made the fleet {:?}, with this Mac as {} ({}-). Its root key is at {}.",
                v["name"].as_str().unwrap_or(""),
                v["node"].as_str().unwrap_or("?"),
                v["prefix"].as_str().unwrap_or("?"),
                crate::paths::tilde(&root_path().to_string_lossy())
            );
            println!("\nNext, before adding any Mac: wh fleet backup-root FILE, keep FILE off both Macs, and restore it once on the other Mac with --check.");
        }
        Some(FleetCmd::Join { url }) => {
            let v = call("/api/fleet/join", json!({ "url": url }))?;
            println!("This Mac is {} ({}-). On the Mac that holds the root, run:\n", v["node"].as_str().unwrap_or("?"), v["prefix"].as_str().unwrap_or("?"));
            println!(
                "  wh fleet add {} --prefix {} --url <that Mac's address> --code {}\n",
                v["node"].as_str().unwrap_or("?"),
                v["prefix"].as_str().unwrap_or("?"),
                v["code"].as_str().unwrap_or("?")
            );
            println!("It asks for these six words. Read them from this screen, nowhere else:\n\n    {}\n", v["fingerprint"].as_str().unwrap_or("?"));
            println!("The code is a secret, good for {} minutes or until it's used, and only while this hub runs.", v["minutes"]);
        }
        Some(FleetCmd::Add { node, prefix, code, fingerprint, url }) => {
            let code = match code {
                Some(c) => c,
                None => ask("The pairing code the other Mac printed: ")?,
            };
            call("/api/fleet/add/fetch", json!({ "node": node, "prefix": prefix, "code": code }))?;
            let words = match fingerprint {
                Some(w) => w,
                None => {
                    eprintln!("Fetched {node}'s keys. Type the six words {node} shows (they aren't shown here, so you compare them yourself):");
                    ask("> ")?
                }
            };
            let v2 = call("/api/fleet/add", json!({ "code": code, "fingerprint": words, "url": url }));
            match v2 {
                Ok(_) => println!("Added {node} ({prefix}-): it has the fleet log, and each Mac follows the other."),
                Err(e) => bail!("{e:#}\n(this Mac read: {})", if words.is_empty() { "nothing typed".into() } else { format!("{} words typed", words.split_whitespace().count()) }),
            }
        }
        Some(FleetCmd::BackupRoot { file }) => backup_root(&file)?,
        Some(FleetCmd::RestoreRoot { file, check }) => restore_root(&file, check)?,
        Some(FleetCmd::Revoke { node, reason, yes }) => {
            let block = crate::runtime::pane_from_env();
            let plan = call("/api/fleet/revoke", json!({ "node": node, "reason": reason, "dry_run": true, "block": block }))?;
            println!("Revoking {node} is for good. It writes on the fleet log, signed by the root key:");
            let keys: Vec<String> = plan["keys"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|k| format!("{} ({})", crate::team::roster::short(k["keyid"].as_str().unwrap_or_default()), k["use"].as_str().unwrap_or("key")))
                .collect();
            println!("- Its keys stop signing, here and on every Mac: {}", if keys.is_empty() { "none live".to_string() } else { keys.join(", ") });
            let dockets: Vec<&str> = plan["dockets"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            if dockets.is_empty() {
                println!("- It holds no pen of this Mac's dockets.");
            } else {
                println!("- These dockets' pens come back here, and anything {node} wrote on them that this Mac doesn't have is lost: {}", dockets.join(", "));
            }
            println!("- {node} can't join again under that name, and {}- stays its prefix: set it up again as a new node.", plan["prefix"].as_str().unwrap_or("its"));
            if !yes {
                let typed = ask(&format!("Type {node} to revoke it: "))?;
                anyhow::ensure!(typed.trim() == node, "not revoked: {typed:?} isn't {node}");
            }
            let v = call("/api/fleet/revoke", json!({ "node": node, "reason": reason, "block": block }))?;
            println!("{node} is revoked on the fleet log (#{}): nothing it signs from now is taken in.", v["seq"]);
            let back: Vec<&str> = v["pens_back"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            if !back.is_empty() {
                println!("Their pens came back here: {}", back.join(", "));
            }
        }
        Some(FleetCmd::Leave { drop }) => {
            let v = call("/api/fleet/leave", json!({ "drop": drop }))?;
            if drop {
                println!(
                    "Left: following no one, and took out {} entries of {} dockets this Mac held for its peers. Its panes are no longer kept off: stop the other Mac's hub before this one follows them again as a Rex host. wh verify checks what's left.",
                    v["entries_dropped"], v["dockets_dropped"]
                );
            } else {
                println!("Left: following no one. The peers' dockets this Mac holds stay, read only, and their panes stay theirs; wh fleet leave --drop takes both out.");
            }
        }
        Some(FleetCmd::Follow { docket, node }) => {
            call("/api/fleet/follow", json!({ "docket": docket, "node": node }))?;
            println!("Following {node}'s strand of {docket} again, from what this Mac holds.");
        }
        Some(FleetCmd::Sync) => {
            call("/api/fleet/sync", json!({}))?;
            println!("Asked each peer for what's new.");
        }
        Some(FleetCmd::Repos { mine }) => {
            let v = client::json_within("GET", "/api/fleet/repos", None, Duration::from_secs(90))?;
            print_repos(&v, mine.as_deref());
        }
        Some(FleetCmd::Controllers { json }) => {
            let v = client::json_within("GET", "/api/fleet/controllers", None, Duration::from_secs(90))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&v)?);
            } else {
                print_controllers(&v);
            }
        }
    }
    Ok(())
}

/// `wh fleet controllers`, in words: each controller, where it's on, and
/// whether it can move here now.
fn print_controllers(v: &Value) {
    let when = |ms: &Value| {
        ms.as_i64().and_then(|m| time::OffsetDateTime::from_unix_timestamp(m / 1000).ok()).map(|t| format!(" since {:02}:{:02} UTC {}", t.hour(), t.minute(), t.date()))
    };
    for c in v["controllers"].as_array().into_iter().flatten() {
        let name = c["name"].as_str().unwrap_or("?");
        let here = c["node"].as_str().unwrap_or("this Mac");
        let peers: Vec<&Value> = c["peers"].as_array().into_iter().flatten().collect();
        let on_at: Vec<&str> = peers.iter().filter(|p| p["on"] == true).filter_map(|p| p["name"].as_str()).collect();
        let at = match (c["on"] == true, on_at.is_empty()) {
            (true, true) => format!("on here ({here}){}", when(&c["since"]).unwrap_or_default()),
            (true, false) => format!("on here ({here}) and on {}", on_at.join(", ")),
            (false, false) => format!("on {}", on_at.join(", ")),
            (false, true) => "on nowhere".to_string(),
        };
        println!("{name}: {at}");
        if let Some(h) = c["held"].as_str() {
            println!("  held here: {h}");
        }
        if c["on"] == true && c["in_flight"].as_u64().unwrap_or(0) > 0 {
            let what = if c["controller"] == "review" { "round(s) in flight here" } else { "Build(s) queued here" };
            println!("  {} {what}", c["in_flight"]);
        }
        for p in &peers {
            let pn = p["name"].as_str().unwrap_or("?");
            let state = if p["awake"] == true {
                "awake".to_string()
            } else {
                match p["last_heard"].as_i64() {
                    Some(t) => format!("asleep or away (last heard {} ago)", crate::fleet::presence::ago(crate::fleet::link::now_ms().saturating_sub(t))),
                    None => "not heard from".into(),
                }
            };
            println!(
                "  {pn}: {state}{}",
                match p["on"].as_bool() {
                    Some(true) => format!(", {name} on{}", when(&p["since"]).unwrap_or_default()),
                    Some(false) => format!(", {name} off"),
                    None => String::new(),
                }
            );
            match (p["take"]["safe"].as_bool(), p["take"]["why"].as_str()) {
                (Some(true), _) => {
                    println!("    safe to move here now: {} (its working state comes with it)", if c["controller"] == "review" { "wh review on" } else { "wh build resume" })
                }
                (Some(false), Some(why)) => {
                    println!("    not safe to move here now: {why}");
                    if let Some(u) = p["take"]["uncovered"].as_str().filter(|u| !why.contains(u)) {
                        println!("    and: {u}");
                    }
                }
                _ => {}
            }
        }
        if c["on"] == true {
            let off = if c["controller"] == "review" { "wh review pause, then wh review off once nothing is in flight" } else { "wh build pause, once nothing is queued" };
            println!("  to move it away: {off} here; then turn it on at the other Mac");
        }
    }
}

fn print_repos(v: &Value, mine: Option<&str>) {
    let repos: Vec<&Value> = v["repos"].as_array().into_iter().flatten().collect();
    let serve = v["serve"].as_array().map(|a| a.iter().filter_map(|p| p.as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default();
    println!("Serving now: {}", if serve.is_empty() { "the fleet log only".to_string() } else { serve });
    let line = |r: &Value| {
        let (n, s) = (r["open"].as_u64().unwrap_or(0), r["served"].as_u64().unwrap_or(0));
        let shown = if s == 0 {
            "not served".to_string()
        } else if s == n {
            "served".to_string()
        } else {
            format!("{s} served")
        };
        println!("  {:<40} {n:>3} open  {shown}", r["repo"].as_str().unwrap_or(""));
    };
    let is_mine = |r: &&&Value| mine.is_some_and(|m| r["owner"].as_str().is_some_and(|o| o.eq_ignore_ascii_case(m)));
    if let Some(m) = mine {
        println!("Yours ({m}/…):");
        repos.iter().filter(is_mine).for_each(|r| line(r));
        println!("Others (work and other owners; serve one only where its policy allows):");
    }
    repos.iter().filter(|r| !is_mine(r)).for_each(|r| line(r));
    let unknown = v["unknown"].as_u64().unwrap_or(0);
    if unknown > 0 {
        println!("  {unknown} open dockets with no repo known (not a git repo with a remote, or on another machine): served only by \"*\"");
    }
    println!("To serve your own: wh settings set fleet.serve '[\"OWNER/*\",\"memory:*\"]'. Never \"*\" on a Mac with work repos.");
}

/// Where this Mac's pushes go, as `wh fleet` says it (`fleet.phone_origin`,
/// docs/fleet.md): the origin pushes for the fleet; a Mac whose origin
/// relays seals everything for it and pushes nothing itself; before the
/// origin says it relays, as phase 5 had it.
fn phone_lines(v: &Value) -> Vec<String> {
    let subs = v["push_subs"].as_u64().unwrap_or(0);
    let phones = |n: u64| if n == 1 { "1 phone".to_string() } else { format!("{n} phones") };
    let Some(o) = v["phone_origin"].as_str() else { return Vec::new() };
    if Some(o) == v["node"].as_str() {
        return vec![format!("Phone: this Mac pushes for the fleet (fleet.phone_origin); {} subscribed here", phones(subs))];
    }
    if v["phone_relays"] == true {
        let mut out = vec![
            format!("Phone: every push goes through {o}: as it is for what it's served, sealed for the phone for the rest."),
            format!("  Too many at once, or {o} not ready yet: held, then sent as one. When {o} is asleep, nothing is pushed: not from this Mac either."),
        ];
        if subs > 0 {
            out.push(format!("  The {} subscribed here {} unused: unsubscribe in Settings → Notifications.", phones(subs), if subs == 1 { "is" } else { "are" }));
        }
        return out;
    }
    vec![
        format!("Phone: pushes go through {o} for what it's served; when it's asleep, or for the rest, from this Mac ({} subscribed here).", phones(subs)),
        format!("  Not sealed through {o} yet: it hasn't said it relays and is the phone's origin (an older build, or fleet.phone_origin unset there)."),
    ]
}

fn print_status(v: &Value) {
    if v["in_fleet"] != true {
        println!("Not in a fleet. This Mac is {} ({}-).", v["node"].as_str().unwrap_or("unnamed"), v["prefix"].as_str().unwrap_or("D"));
        if let Some(f) = v["joining"]["fingerprint"].as_str() {
            println!("Waiting to be added, showing: {f}");
        }
        return;
    }
    println!(
        "Fleet {:?} ({}), this Mac {} ({}-){}",
        v["name"].as_str().unwrap_or(""),
        v["id"].as_str().unwrap_or(""),
        v["node"].as_str().unwrap_or("?"),
        v["prefix"].as_str().unwrap_or("?"),
        if v["holds_root"] == true { ", holding the root key" } else { "" }
    );
    if v["holds_root"] == true && v["root_backed_up"] != true {
        println!("  The root key isn't backed up: wh fleet backup-root FILE");
    }
    println!("  Root key {}; fleet log {} entries", crate::team::roster::short(v["root"].as_str().unwrap_or("")), v["log"]);
    for n in v["nodes"].as_array().into_iter().flatten() {
        let keys = v["keys"].as_array().into_iter().flatten().filter(|k| k["node"] == n["node"] && k["revoked_at"].is_null()).count();
        println!(
            "  node {:<10} {}-  {keys} keys{}",
            n["node"].as_str().unwrap_or(""),
            n["prefix"].as_str().unwrap_or(""),
            if n["revoked_at"].is_null() { "" } else { "  (removed)" }
        );
    }
    let serve = v["serve"].as_array().map(|a| a.iter().filter_map(|p| p.as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default();
    println!("  Serving: {}", if serve.is_empty() { "the fleet log only (fleet.serve)".to_string() } else { serve });
    for l in phone_lines(v) {
        println!("  {l}");
    }
    for p in v["peers"].as_array().into_iter().flatten() {
        // Not following: unheard for 30 s, it's asleep (and when it was last
        // heard); heard, its own error says why.
        let state = match (p["online"] == true, p["asleep"].as_str()) {
            (true, _) => "following".to_string(),
            (false, Some(a)) => a.to_string(),
            (false, None) => p["error"].as_str().unwrap_or("not reached yet").to_string(),
        };
        println!("  peer {:<10} {}  at journal {}  {state}", p["node"].as_str().unwrap_or(""), p["url"].as_str().unwrap_or(""), p["cursor"]);
        if let Some(b) = p["banner"].as_str() {
            println!("    {b}");
        }
        if let Some(ms) = p["skew_ms"].as_i64().filter(|ms| ms.abs() > 1000) {
            println!("    its clock is {}", super::wire::skew_words(ms));
        }
        let node = p["node"].as_str().unwrap_or("");
        match (p["takes_answers"] == true, p["answers_here"] == true) {
            (true, true) => println!("    answers each other's prompts (fleet.answer on both)"),
            (true, false) => println!("    takes this Mac's answers to its prompts; {node} doesn't answer this Mac's (fleet.answer)"),
            (false, true) => println!("    answers this Mac's prompts (fleet.answer); its own are answered there"),
            (false, false) => println!("    prompts are answered on the Mac that runs the agent (fleet.answer)"),
        }
    }
    for h in v["halted"].as_array().into_iter().flatten() {
        println!(
            "  stopped: {}'s strand of {} at #{}: {}  (wh fleet follow {} {})",
            h["node"].as_str().unwrap_or(""),
            h["docket"].as_str().unwrap_or(""),
            h["seq"],
            h["why"].as_str().unwrap_or(""),
            h["docket"].as_str().unwrap_or(""),
            h["node"].as_str().unwrap_or("")
        );
    }
    let w = &v["writes"];
    if w["total"].as_i64().unwrap_or(0) > 0 {
        let by = |k: &str| w[k].as_object().map(|o| o.iter().map(|(k, n)| format!("{k} {n}")).collect::<Vec<_>>().join(", ")).unwrap_or_default();
        println!("  Writes to a peer's dockets: {} ({}; {})", w["total"], by("by_outcome"), by("by_kind"));
    } else {
        println!("  Writes to a peer's dockets: none");
    }
}

fn read_seed(path: &Path) -> Result<[u8; 32]> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    hex::decode(text.trim()).and_then(|s| s.try_into().ok()).ok_or_else(|| anyhow!("{} isn't a key's seed", path.display()))
}

fn backup_root(file: &Path) -> Result<()> {
    let seed = read_seed(&root_path()).context("this Mac doesn't hold the fleet's root key")?;
    ensure!(!file.exists(), "{} is there already: pick a new file", file.display());
    let pass = passphrase(&format!("A passphrase for the root key (at least {} characters): ", backup::MIN_PASSPHRASE))?;
    let again = passphrase("Again: ")?;
    ensure!(pass == again, "the two passphrases differ: nothing was written");
    let sealed = backup::seal(&seed, &pass)?;
    // Opened again before it's called a backup.
    ensure!(backup::open(&sealed, &pass)? == seed, "the sealed copy didn't open to the same key: nothing was written");
    write_secret(file, &serde_json::to_string_pretty(&sealed)?)?;
    write_secret(&backed_up_path(), &format!("{}\n{}\n", sealed.keyid, crate::time::now_ms()))?;
    println!("Sealed the root key {} into {}.", crate::team::roster::short(&sealed.keyid), file.display());
    println!("Keep it off both Macs (a USB key in a drawer, a password manager), with the passphrase kept apart from it.");
    println!("Then restore it once on the other Mac as a drill: wh fleet restore-root FILE --check");
    Ok(())
}

fn restore_root(file: &Path, check: bool) -> Result<()> {
    let text = std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    let sealed: backup::Sealed = serde_json::from_str(&text).with_context(|| format!("{} isn't a root key backup", file.display()))?;
    let pass = passphrase("The backup's passphrase: ")?;
    let seed = backup::open(&sealed, &pass)?;
    let keyid = Key::from_seed("root", &seed)?.keyid();
    // The fleet this hub is in, if it's running and in one.
    let fleet = client::json("GET", "/api/fleet", None).ok().map(|v| v["fleet"].clone()).filter(|f| f["in_fleet"] == true);
    let fleet_root = fleet.as_ref().and_then(|f| f["root"].as_str().map(str::to_string));
    if check {
        println!("It opens: the root key {keyid}.");
        match fleet_root {
            Some(r) if r == keyid => println!("It's this fleet's root key."),
            Some(r) => bail!("it isn't this fleet's root key, {}", crate::team::roster::short(&r)),
            None => println!("Compare it with the root key wh fleet shows on the Mac that holds it."),
        }
        return Ok(());
    }
    // Restored only where it can be used: the Mac that orders the fleet
    // log, its hub running. The log's orderer doesn't move (yet), so the
    // key does nothing on another Mac.
    let f = fleet.as_ref().ok_or_else(|| {
        anyhow!("this Mac's hub isn't running, or isn't in a fleet: the root key is restored only on the Mac that orders the fleet log, with its hub running. Nothing was restored")
    })?;
    let (me, orderer) = (f["node"].as_str().unwrap_or_default(), f["orderer"].as_str().unwrap_or_default());
    ensure!(
        me == orderer,
        "{orderer} orders this fleet's log, and only its hub writes it: on {me} the root key could add or remove no Mac. Restore it on {orderer}; if {orderer} is lost, see \"Losing the Mac that holds the root\" in docs/fleet.md. Nothing was restored"
    );
    if let Some(r) = &fleet_root {
        ensure!(*r == keyid, "it isn't this fleet's root key, {}: nothing was restored", crate::team::roster::short(r));
    }
    let p = root_path();
    if p.exists() {
        ensure!(read_seed(&p)? == seed, "{} holds another key: move it aside first", p.display());
        println!("This Mac holds that root key already.");
        return Ok(());
    }
    write_secret(&p, &backup::seed_text(&seed))?;
    println!("Restored the root key {keyid} to {}. Restart the hub (wh down && wh up) for it to write the fleet log.", crate::paths::tilde(&p.to_string_lossy()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn wh_fleet_says_where_pushes_really_go() {
        let st = |origin: Option<&str>, relays: bool, subs: u64| json!({ "node": "mbp", "phone_origin": origin, "phone_relays": relays, "push_subs": subs });
        assert!(phone_lines(&st(None, false, 2)).is_empty(), "unset: nothing to say");
        assert_eq!(phone_lines(&st(Some("mbp"), false, 1)), ["Phone: this Mac pushes for the fleet (fleet.phone_origin); 1 phone subscribed here"]);
        // The origin relays: everything through it, sealed for what it isn't served; nothing from here, ever.
        let relay = phone_lines(&st(Some("studio"), true, 2)).join("\n");
        assert!(relay.contains("every push goes through studio") && relay.contains("sealed for the phone for the rest"), "{relay}");
        assert!(relay.contains("held, then sent as one") && relay.contains("When studio is asleep, nothing is pushed: not from this Mac either"), "{relay}");
        assert!(relay.contains("The 2 phones subscribed here are unused"), "{relay}");
        assert!(!relay.contains("from this Mac ("), "never says this Mac pushes: {relay}");
        assert!(!phone_lines(&st(Some("studio"), true, 0)).join("\n").contains("unused"));
        // Not yet: as phase 5 had it, and why.
        let before = phone_lines(&st(Some("studio"), false, 1)).join("\n");
        assert!(before.contains("when it's asleep, or for the rest, from this Mac (1 phone subscribed here)") && before.contains("Not sealed through studio yet"), "{before}");
    }
}
