//! Following a peer: pull only, read only (Spec: Replication, "The pull
//! loop", "Admission").
//!
//! For each peer: `hello`, then `changes` after the last journal number
//! taken in, in a loop. Every entry is checked before it's stored: its id
//! is the hash of its bytes, its signature verifies by a key the roster
//! names for that node, live when it was signed, in a role that may sign
//! it; the strand is the peer's own and the docket's home is the peer; and
//! it extends the strand held. A duplicate is dropped. A gap asks for the
//! missing range. A different entry where one is held is a fork: that
//! strand stops being followed, both kept, and Attention says so.
//!
//! Cursors are disposable: a lost one, or a peer whose journal started
//! again, falls back to its inventory, strand by strand.

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use sha2::Digest;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use super::link::{self, Live};
use super::roster::{LOG, Roster};
use super::store::{self as fs, Halt, Wire};
use crate::hub::Shared;
use crate::record::{DocketState, Entry, Stored, hex};

/// The most a JSON answer from a peer may be.
const MAX_ANSWER: usize = 24 << 20;
/// The most one entry's bytes may be: as a workspace takes.
pub const MAX_ENVELOPE: usize = crate::team::roster::MAX_ENVELOPE;
/// How long a `changes` call may wait for something new.
const WAIT_SECS: u64 = 25;
/// How long a live call waits to connect before the peer is taken as asleep.
pub const CONNECT: Duration = Duration::from_secs(3);
/// How often `hello` is asked again while following.
const HELLO_EVERY: Duration = Duration::from_secs(600);

fn client() -> reqwest::Client {
    // A Mac asleep on the tailnet doesn't refuse a connection, it just
    // doesn't answer: 3 s is long enough for one that's awake.
    reqwest::Client::builder().timeout(Duration::from_secs(WAIT_SECS + 20)).connect_timeout(CONNECT).build().expect("an HTTP client")
}

/// A response's body, read only up to `cap` bytes: a peer can't make this
/// hub hold more than that.
pub async fn read_capped(mut resp: reqwest::Response, cap: usize) -> Result<Vec<u8>> {
    if resp.content_length().is_some_and(|n| n as usize > cap) {
        bail!("the answer is more than {} MB", cap >> 20);
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        out.extend_from_slice(&chunk);
        ensure!(out.len() <= cap, "the answer is more than {} MB", cap >> 20);
    }
    Ok(out)
}

/// A peer said no, as opposed to not answering.
#[derive(Debug)]
pub struct Refused {
    pub msg: String,
    /// Its clock less this hub's, when it refused for the time.
    pub skew_ms: Option<i64>,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.msg)
    }
}

impl std::error::Error for Refused {}

/// A peer didn't answer at all: asleep, or off the network.
#[derive(Debug)]
pub struct Asleep(pub String);

impl std::fmt::Display for Asleep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} isn't answering: asleep, or off the network", self.0)
    }
}

impl std::error::Error for Asleep {}

/// A peer took a request and then didn't answer in time, or broke off:
/// whether it acted on it can't be told.
#[derive(Debug)]
pub struct NoAnswer(pub String);

impl std::fmt::Display for NoAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NoAnswer {}

/// A peer's fleet log isn't the one this Mac holds (a fork, or it went
/// back). The log is never skipped or stopped like a docket's strand: the
/// pass fails, every time, until it's put right, so no revocation is missed
/// quietly.
#[derive(Debug)]
pub struct LogBroken(pub String);

impl std::fmt::Display for LogBroken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for LogBroken {}

/// Stop following a strand, for `h.why`; the fleet log fails the pass
/// instead (`LogBroken`).
fn stop(core: &crate::hub::Core, h: Halt, envelope: Option<&str>) -> Result<()> {
    if h.docket == LOG {
        return Err(LogBroken(format!(
            "{}'s fleet log isn't this Mac's at #{} ({}): nothing more is taken from {} until it's put right (docs/fleet.md, \"The fleet log forked\")",
            h.node, h.seq, h.why, h.node
        ))
        .into());
    }
    halt(core, h, envelope);
    Ok(())
}

/// A signed request to a peer, and its answer's bytes.
pub async fn call_raw(shared: &Shared, node: &str, method: &str, path: &str, body: Option<&Value>, cap: usize) -> Result<Vec<u8>> {
    let req = request(shared, node, method, path, body)?;
    // Never connected: asleep, nothing went. Sent and then no answer in
    // time, or broken off: it can't be said whether it was taken.
    let resp = req.send().await.map_err(|e| {
        if e.is_connect() {
            anyhow::Error::new(Asleep(node.to_string()))
        } else {
            anyhow::Error::new(NoAnswer(format!("{node} took the request but didn't answer ({e}), so this Mac can't tell whether it went in")))
        }
    })?;
    // Any answer at all: it's awake.
    super::presence::heard(&mut shared.lock(), node);
    let status = resp.status();
    let got = read_capped(resp, cap).await?;
    if !status.is_success() {
        let v: Value = serde_json::from_slice(&got).unwrap_or_default();
        let msg = v["error"].as_str().map(str::to_string).unwrap_or_else(|| String::from_utf8_lossy(&got[..got.len().min(300)]).into_owned());
        // It says how far this hub's clock is from its own; its clock less
        // this one's is the other way round.
        let skew_ms = v["skew_ms"].as_i64().and_then(i64::checked_neg);
        return Err(Refused { msg: format!("{node} refused {path}: {msg}"), skew_ms }.into());
    }
    Ok(got)
}

/// A request to a peer, signed by this hub's key, ready to send.
pub fn request(shared: &Shared, node: &str, method: &str, path: &str, body: Option<&Value>) -> Result<reqwest::RequestBuilder> {
    let bytes = body.map(|b| b.to_string().into_bytes()).unwrap_or_default();
    let (url, headers) = {
        let mut core = shared.lock();
        let fleet = core.link.roster.as_ref().map(|r| r.id.clone()).ok_or_else(|| anyhow!("this Mac isn't in a fleet"))?;
        let url = fs::peers(core.store.conn())?.into_iter().find(|p| p.node == node).map(|p| p.url).ok_or_else(|| anyhow!("{node} isn't a peer of this Mac's"))?;
        let key = link::hub_key(&mut core)?;
        (format!("{url}{path}"), super::wire::sign(&key, &fleet, node, method, path, &bytes, link::now_ms()))
    };
    let mut req = client().request(method.parse()?, &url);
    for (k, v) in headers {
        req = req.header(k, v);
    }
    if body.is_some() {
        req = req.header("content-type", "application/json").body(bytes);
    }
    Ok(req)
}

pub async fn call(shared: &Shared, node: &str, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
    let got = call_raw(shared, node, method, path, body, MAX_ANSWER).await?;
    serde_json::from_slice(&got).with_context(|| format!("{node}'s answer to {path} isn't JSON"))
}

// ---- the loop ----

/// Follow every peer, for as long as the hub runs: one loop each, started
/// as a peer is added and stopped when it's gone.
pub async fn run(shared: Shared) {
    // What a give or a take-in stopped midway left in the pen folder.
    super::work::sweep(&shared.lock());
    let mut running: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
    // This Mac's own servers: every 5 minutes, and soon again while its
    // Rex doesn't answer (until then a peer's word could name them).
    let mut look_at = std::time::Instant::now();
    let mut repos_at = std::time::Instant::now();
    loop {
        // Listening before anything is read: a peer added meanwhile (its
        // wake sent while this looks at its own servers) isn't missed for
        // the next 5 s.
        let wake = shared.lock().link.wake.clone();
        let woken = wake.notified();
        tokio::pin!(woken);
        woken.as_mut().enable();
        // Each docket's repo, for what's served by repo: every 30 s.
        if shared.lock().link.in_fleet() && std::time::Instant::now() >= repos_at {
            super::link::learn_repos(&shared).await;
            repos_at = std::time::Instant::now() + Duration::from_secs(30);
        }
        if shared.lock().link.in_fleet() && std::time::Instant::now() >= look_at {
            let read = own_servers(&shared).await;
            look_at = std::time::Instant::now() + Duration::from_secs(if read { 300 } else { 15 });
        }
        let peers: Vec<String> = {
            let core = shared.lock();
            if core.link.in_fleet() { fs::peers(core.store.conn()).unwrap_or_default().into_iter().map(|p| p.node).collect() } else { Vec::new() }
        };
        running.retain(|node, h| {
            let keep = peers.contains(node) && !h.is_finished();
            if !keep {
                h.abort();
            }
            keep
        });
        // A peer no longer followed: its agents aren't shown here any more.
        {
            let mut core = shared.lock();
            let gone: Vec<String> = core.link.agents.keys().filter(|n| !peers.contains(n)).cloned().collect();
            for n in gone {
                super::answer::drop_peer(&mut core, &n);
            }
            let quiet: Vec<String> = core.link.presence.keys().filter(|n| !peers.contains(n)).cloned().collect();
            for n in quiet {
                super::presence::drop_peer(&mut core, &n);
            }
        }
        for node in peers {
            running.entry(node.clone()).or_insert_with(|| {
                let (s, n) = (shared.clone(), node.clone());
                // Its record, and its agents now: when either ends (the
                // peer's gone), both do.
                tokio::spawn(async move {
                    tokio::select! {
                        _ = follow_peer(s.clone(), n.clone()) => {}
                        _ = super::answer::watch(s.clone(), n.clone()) => {}
                        _ = super::presence::watch(s, n) => {}
                    }
                })
            });
        }
        tokio::select! {
            _ = woken => {}
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
        }
    }
}

fn set_live(shared: &Shared, node: &str, f: impl FnOnce(&mut Live)) {
    let mut core = shared.lock();
    let l = core.link.live.entry(node.to_string()).or_default();
    f(l);
    let _ = core.events.send(json!({ "type": "fleet" }));
}

async fn follow_peer(shared: Shared, node: String) {
    let mut backoff = 1u64;
    // The files its entries name that aren't here: from the last run.
    let missing = {
        let readers = shared.lock().store.readers();
        readers.read(|c| missing_blobs(c, &node)).ok().flatten().unwrap_or_default()
    };
    shared.lock().link.want_blobs(&node, missing);
    // Its files' fetcher goes when this loop does (the peer removed, its
    // task aborted): dropping a JoinHandle alone would leave it running.
    struct AbortOnDrop(tokio::task::JoinHandle<()>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let blobs = AbortOnDrop(tokio::spawn(fetch_blobs(shared.clone(), node.clone())));
    loop {
        let pages = shared.lock().link.live.get(&node).map_or(0, |l| l.pages);
        let r = pass(&shared, &node).await;
        let Err(e) = r else { continue };
        // A pass that took a page made progress: its error is tried again
        // soon. One that didn't (a broken fleet log, another protocol, a
        // repair that fails) waits longer each time, though its hello
        // answered.
        let progressed = shared.lock().link.live.get(&node).map_or(0, |l| l.pages) != pages;
        if progressed {
            backoff = 1;
        }
        let msg = format!("{e:#}");
        let skew = e.downcast_ref::<Refused>().and_then(|r| r.skew_ms);
        let asleep = e.downcast_ref::<Asleep>().is_some();
        let was = shared.lock().link.live.get(&node).and_then(|l| l.error.clone());
        if was.as_deref() != Some(&msg) {
            say!("fleet: {node}: {msg}");
        }
        let broken = e.downcast_ref::<LogBroken>().map(|b| b.0.clone());
        let asleep_words = asleep.then(|| super::presence::asleep_words(&shared.lock(), &node));
        set_live(&shared, &node, |l| {
            l.failures += 1;
            l.online = false;
            if broken.is_some() {
                l.log_broken = broken.clone();
            }
            l.error = Some(asleep_words.clone().unwrap_or_else(|| msg.clone()));
            if skew.is_some() {
                l.skew_ms = skew;
            }
        });
        {
            let core = shared.lock();
            if let Some(mut p) = fs::peers(core.store.conn()).unwrap_or_default().into_iter().find(|p| p.node == node) {
                p.last_error = Some(msg);
                if skew.is_some() {
                    p.skew_ms = skew;
                }
                let _ = fs::peer_put(core.store.conn(), &p);
            } else {
                drop(blobs);
                return;
            }
        }
        let wake = shared.lock().link.wake.clone();
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(backoff)) => {}
            _ = wake.notified() => {}
        }
        if !progressed {
            backoff = (backoff * 2).min(if asleep { 30 } else { 120 });
        }
    }
}

/// One connection's worth of following: `hello`, a repair if the cursor
/// can't be trusted, then `changes` until something fails.
async fn pass(shared: &Shared, node: &str) -> Result<()> {
    // Work a pen brought here that didn't come yet (a restart, a failure): again.
    super::work::retry_pending(shared);
    let h = hello(shared, node).await?;
    let peer = fs::peers(shared.lock().store.conn())?.into_iter().find(|p| p.node == node).ok_or_else(|| anyhow!("{node} is no longer a peer"))?;
    let their_journal = h["journal"].as_i64().unwrap_or(0);
    let their_id = h["journal_id"].as_str().unwrap_or_default().to_string();
    let held_any = !fs::inventory(shared.lock().store.conn(), node)?.is_empty();
    let asked = shared.lock().link.repair.remove(node);
    let lost = asked || peer.journal_id.as_deref() != Some(their_id.as_str()) || peer.cursor > their_journal;
    let mut cursor = peer.cursor;
    if lost && held_any {
        // Not trusted: the peer's journal started again, or the cursor is
        // past its end. Each strand against its inventory, from what's
        // held; then changes from the journal's end as it stood before.
        if asked {
            say!("fleet: {node}: comparing each strand with its inventory");
        } else {
            say!("fleet: {node}: its journal isn't the one this Mac followed: repairing from its inventory");
        }
        if let Err(e) = repair(shared, node).await {
            // Asked again at the next pass: the cursor wasn't moved.
            shared.lock().link.repair.insert(node.to_string());
            return Err(e);
        }
        cursor = their_journal;
    } else if lost {
        cursor = 0;
    }
    save_cursor(shared, node, &their_id, cursor)?;
    let started = std::time::Instant::now();
    let (epoch, wake) = {
        let core = shared.lock();
        (core.link.epoch, core.link.wake.clone())
    };
    loop {
        if started.elapsed() > HELLO_EVERY || shared.lock().link.epoch != epoch {
            return Ok(());
        }
        let path = format!("/fleet/v1/changes?after={cursor}&limit=500&wait={WAIT_SECS}");
        let ask = call(shared, node, "GET", &path, None);
        // Started again (a strand followed again, wh fleet sync): at once,
        // not after the wait.
        let page = tokio::select! {
            r = ask => r?,
            _ = wake.notified() => return Ok(()),
        };
        let wires: Vec<Wire> = serde_json::from_value(page["entries"].clone()).context("its changes don't read")?;
        let next = page["next"].as_i64().ok_or_else(|| anyhow!("its changes have no next"))?;
        ensure!(next >= cursor, "its changes went back, from {cursor} to {next}");
        ensure!(wires.iter().all(|w| w.journal > cursor && w.journal <= next), "its changes carry journal numbers outside what it asked for");
        if !wires.is_empty() {
            take_all(shared, node, wires).await?;
        }
        cursor = next;
        save_cursor(shared, node, &their_id, cursor)?;
        set_live(shared, node, |l| {
            l.online = true;
            l.error = None;
            l.log_broken = None;
            l.pages += 1;
        });
        if let (Some(then), Some(now)) = (h["served"].as_str(), page["served"].as_str())
            && then != now
        {
            // Hello again, which compares each strand with the inventory.
            return Ok(());
        }
        // Where its pushes go moved: hello again, so this Mac knows whose
        // asks it pushes.
        if h["phone_origin"] != page["phone_origin"] {
            return Ok(());
        }
        // Its app's address moved (Tailscale named the Mac): hello again,
        // so this Mac answers the phone's app from the right address.
        if page.get("web").is_some() && h["web"] != page["web"] {
            return Ok(());
        }
    }
}

fn save_cursor(shared: &Shared, node: &str, journal_id: &str, cursor: i64) -> Result<()> {
    let core = shared.lock();
    let mut p = fs::peers(core.store.conn())?.into_iter().find(|p| p.node == node).ok_or_else(|| anyhow!("{node} is no longer a peer"))?;
    p.cursor = cursor;
    p.journal_id = Some(journal_id.to_string());
    p.last_ok = Some(crate::time::now_ms());
    p.last_error = None;
    fs::peer_put(core.store.conn(), &p)
}

/// Ask a peer who it is; keep what it says, its clock and its build.
/// `hello` again, outside a pass: what it says of itself is kept, as a
/// pass's is (`presence::watch`, when its servers changed).
pub async fn rehello(shared: &Shared, node: &str) -> Result<Value> {
    hello(shared, node).await
}

async fn hello(shared: &Shared, node: &str) -> Result<Value> {
    let sent = link::now_ms();
    let h = call(shared, node, "GET", "/fleet/v1/hello", None).await?;
    let back = link::now_ms();
    let (banner, incompatible, macs) = keep_hello(shared, node, &h, sent, back)?;
    if !macs.is_empty() {
        theirs_in_herdr(shared, node, &macs).await;
    }
    if incompatible {
        bail!("{}", banner.unwrap_or_default());
    }
    Ok(h)
}

/// What a peer's `hello` says, kept: its clock, its build, its servers.
fn keep_hello(shared: &Shared, node: &str, h: &Value, sent: i64, back: i64) -> Result<(Option<String>, bool, Vec<String>)> {
    let mut core = shared.lock();
    let r = core.link.roster.clone().ok_or_else(|| anyhow!("not in a fleet"))?;
    ensure!(h["fleet"] == r.id.as_str(), "{node} is in another fleet ({})", h["fleet"]);
    ensure!(h["node"] == node, "the hub at {node}'s address says it's {}", h["node"]);
    let skew = h["time"].as_i64().and_then(|t| t.checked_sub(sent / 2 + back / 2));
    let me = link::hello(&core)?;
    let (banner, incompatible) = link::compare(&me, h, node);
    // Which runtime servers are the peer's: this hub keeps off them.
    let own = core.store.own().to_string();
    let mut macs = Vec::new();
    for s in h["servers"].as_array().into_iter().flatten().take(64) {
        if let Ok(s) = serde_json::from_value::<fs::Server>(s.clone())
            && s.node == node
            && matches!(s.runtime.as_str(), "rex" | "mac")
            && crate::runtime::rex::endpoint_host(&s.server).as_deref() == Some(s.server.as_str())
        {
            if s.runtime == "mac" {
                macs.push(s.server.clone());
            }
            let _ = fs::server_put(core.store.conn(), &fs::Server { label: None, ..s }, &own);
        }
    }
    let mut p = fs::peers(core.store.conn())?.into_iter().find(|p| p.node == node).ok_or_else(|| anyhow!("{node} is no longer a peer"))?;
    // It serves more, or less, than it did: its cursor may be past entries
    // never sent here. Kept on the peer (no journal id), so a restart
    // before the repair still repairs.
    let was = p.hello.as_ref().and_then(|w| w["served"].as_str().map(str::to_string));
    if let (Some(was), Some(now)) = (was, h["served"].as_str())
        && was != now
    {
        say!("fleet: {node} serves other dockets now");
        p.journal_id = None;
        core.link.repair.insert(node.to_string());
    }
    p.hello = Some(h.clone());
    p.skew_ms = skew;
    super::controllers::keep_said(&mut core, node, Some(h));
    fs::peer_put(core.store.conn(), &p)?;
    let l = core.link.live.entry(node.to_string()).or_default();
    l.online = true;
    l.error = None;
    l.skew_ms = skew;
    l.banner = banner.clone();
    l.incompatible = incompatible;
    link::refresh_foreign(&mut core);
    let _ = core.events.send(json!({ "type": "fleet" }));
    Ok((banner, incompatible, macs))
}

// ---- whose servers ----

/// The Herdr machines reached at one of a peer's own host names: its own,
/// with its own hub, so this hub keeps off their terminals.
async fn theirs_in_herdr(shared: &Shared, node: &str, macs: &[String]) {
    let Ok(machines) = crate::runtime::herdr::Herdr.machines().await else { return };
    let mut core = shared.lock();
    let own = core.store.own().to_string();
    for m in machines {
        let (Some(name), Some(host)) = (m["name"].as_str(), m["host"].as_str().and_then(crate::runtime::rex::endpoint_host)) else { continue };
        if macs.contains(&host) && name.len() <= 64 {
            let s = fs::Server { runtime: "herdr".into(), server: name.to_string(), node: node.to_string(), label: Some(host) };
            let known = core.link.foreign("herdr").contains(name);
            if fs::server_put(core.store.conn(), &s, &own).unwrap_or(false) && !known {
                say!("fleet: Herdr's machine {name} is {node}'s, with its own hub: its terminals aren't followed here");
            }
        }
    }
    link::refresh_foreign(&mut core);
}

/// Which runtime servers are this Mac's own: its Rex's host names and its
/// own names, for its peers to keep off.
async fn own_servers(shared: &Shared) -> bool {
    let rex = crate::runtime::rex::Rex::default().own_hosts().await;
    let read = rex.is_ok();
    let rex = rex.unwrap_or_default();
    let local = tokio::process::Command::new("scutil")
        .args(["--get", "LocalHostName"])
        .output()
        .await
        .ok()
        .filter(|o| o.status.success())
        .map(|o| format!("{}.local", String::from_utf8_lossy(&o.stdout).trim()));
    let name = match super::web::test_mac_name() {
        Some(n) => Some(n),
        None => tokio::process::Command::new("scutil")
            .args(["--get", "ComputerName"])
            .output()
            .await
            .ok()
            .filter(|o| o.status.success())
            .map(|o| super::link::clean_name(&String::from_utf8_lossy(&o.stdout)))
            .filter(|n| !n.is_empty()),
    };
    let mut core = shared.lock();
    if name.is_some() {
        core.link.computer_name = name;
    }
    let own = core.store.own().to_string();
    let mut macs: Vec<String> = core.tailnet_host.iter().cloned().chain(local).filter_map(|h| crate::runtime::rex::endpoint_host(&h)).collect();
    macs.dedup();
    for (runtime, names) in [("rex", rex), ("mac", macs)] {
        for n in names {
            let _ = fs::server_put(core.store.conn(), &fs::Server { runtime: runtime.into(), server: n, node: own.clone(), label: None }, &own);
        }
    }
    link::refresh_foreign(&mut core);
    read
}

// ---- taking entries in ----

/// The shape of what a peer sent, before anything else: its own strand
/// only, a docket id, sizes in bounds.
fn shape_ok(node: &str, w: &Wire) -> Result<()> {
    ensure!(w.node == node, "{node} sent an entry of {}'s strand: a peer serves only its own", w.node);
    ensure!(w.docket.len() <= 64, "an entry on a docket id of {} bytes", w.docket.len());
    ensure!(w.docket == LOG || crate::fleet::is_fleet(&w.docket), "{node} sent an entry of {:?}, which isn't a fleet docket", w.docket);
    ensure!(w.seq >= 1 && w.seq <= 1_000_000_000, "{} #{}: no such position", w.docket, w.seq);
    ensure!(w.envelope.len() <= MAX_ENVELOPE, "{} #{}: an entry of {} bytes", w.docket, w.seq, w.envelope.len());
    ensure!(w.chain.len() == 64 && hex::decode(&w.chain).is_some(), "{} #{}: its chain value isn't hex", w.docket, w.seq);
    Ok(())
}

fn halt(core: &crate::hub::Core, h: Halt, envelope: Option<&str>) {
    say!("fleet: stopped following {}'s strand of {} at #{}: {}", h.node, h.docket, h.seq, h.why);
    let _ = fs::halt(core.store.conn(), &h, envelope);
    let _ = core.events.send(json!({ "type": "fleet" }));
}

/// A page from a peer, in its journal's order. Duplicates are dropped; a
/// fork stops its strand. The strands with a gap (an entry past the next)
/// are named, for the caller to repair: their entries in the page wait for
/// that. A gap in the fleet log takes nothing in: it comes first.
pub async fn take(shared: &Shared, node: &str, wires: Vec<Wire>) -> Result<Vec<String>> {
    // Another node's strand is a peer breaking the protocol: nothing of it.
    for w in &wires {
        ensure!(w.node == node, "{node} sent an entry of {}'s strand: a peer serves only its own", w.node);
    }
    let mut gaps: Vec<String> = Vec::new();
    let fresh: Vec<Wire> = {
        let core = shared.lock();
        let conn = core.store.conn();
        let mut halted: HashSet<String> = fs::halted(conn)?.into_iter().filter(|h| h.node == node).map(|h| h.docket).collect();
        let mut next: HashMap<String, i64> = HashMap::new();
        let mut page: HashMap<(String, i64), String> = HashMap::new();
        let mut out = Vec::new();
        let mut unnamed = 0;
        for w in wires {
            if halted.contains(&w.docket) || gaps.contains(&w.docket) {
                continue;
            }
            // An entry out of shape stops its own strand, not the page: only
            // on a docket the peer writes (its own, or one whose pen it
            // holds), so a peer can't make this hub keep any number of
            // stops. The fleet log is never skipped.
            if let Err(e) = shape_ok(node, &w) {
                ensure!(w.docket != LOG, "{node}'s fleet log: {e:#}");
                let its = core.link.roster.as_ref().and_then(|r| r.home_of(&w.docket)).is_some_and(|n| n.node == node) || core.pen_away(&w.docket).as_deref() == Some(node);
                if !its {
                    unnamed += 1;
                    continue;
                }
                halt(
                    &core,
                    Halt { docket: w.docket.clone(), node: node.into(), seq: w.seq, ours: String::new(), theirs: String::new(), why: format!("{e:#}"), at: crate::time::now_ms() },
                    None,
                );
                halted.insert(w.docket.clone());
                continue;
            }
            // A docket is one chain, whoever holds its pen: the peer's next
            // follows the last held, its own or this hub's.
            let want = match next.get(&w.docket) {
                Some(n) => *n,
                None => fs::docket_head(conn, &w.docket)?.0 + 1,
            };
            let id = w.stored().id;
            if w.seq < want {
                let held = match page.get(&(w.docket.clone(), w.seq)) {
                    Some(i) => Some(i.clone()),
                    None => fs::docket_id(conn, &w.docket, w.seq)?,
                };
                if held.as_deref() != Some(id.as_str()) {
                    let ours = held.unwrap_or_default();
                    stop(
                        &core,
                        Halt {
                            docket: w.docket.clone(),
                            node: node.into(),
                            seq: w.seq,
                            ours,
                            theirs: id,
                            why: "forked: another entry where this Mac holds one".into(),
                            at: crate::time::now_ms(),
                        },
                        Some(&w.envelope),
                    )?;
                    // Nothing more of it, from this page either.
                    halted.insert(w.docket.clone());
                    out.retain(|o: &Wire| o.docket != w.docket);
                }
                continue;
            }
            if w.seq > want {
                gaps.push(w.docket.clone());
                continue;
            }
            next.insert(w.docket.clone(), want + 1);
            page.insert((w.docket.clone(), w.seq), id);
            out.push(w);
        }
        if unnamed > 0 {
            say!("fleet: {node} sent {unnamed} entries out of shape on no docket of its own: left out");
        }
        out
    };
    if gaps.iter().any(|d| d == LOG) {
        return Ok(vec![LOG.to_string()]);
    }
    admit(shared, node, fresh).await?;
    Ok(gaps)
}

/// A page, its gaps repaired: the fleet log's first, then the page again
/// (what repair took in is dropped as a duplicate), then each other strand.
pub(crate) async fn take_all(shared: &Shared, node: &str, wires: Vec<Wire>) -> Result<()> {
    let mut gaps = take(shared, node, wires.clone()).await?;
    if gaps.iter().any(|d| d == LOG) {
        repair_strand(shared, node, LOG, None).await?;
        gaps = take(shared, node, wires).await?;
        ensure!(!gaps.iter().any(|d| d == LOG), "{node}'s fleet log has a gap it doesn't fill");
    }
    for d in gaps {
        repair_strand(shared, node, &d, None).await?;
    }
    Ok(())
}

/// What admission kept of an entry, for after it's in.
struct Taken {
    e: Option<Entry>,
    roster: Option<Roster>,
}

/// Check entries of a peer's strand and store them, a batch at a time: an
/// entry that fails stops its strand (and only its strand) there.
async fn admit(shared: &Shared, node: &str, wires: Vec<Wire>) -> Result<()> {
    if wires.is_empty() {
        return Ok(());
    }
    let t0 = std::time::Instant::now();
    let bytes: usize = wires.iter().map(|w| w.envelope.len()).sum();
    // Ids and signatures, off the lock.
    let page = wires;
    let (stored, opened) = tokio::task::spawn_blocking(move || {
        let stored: Vec<Stored> = page.iter().map(Wire::stored).collect();
        let opened = stored.iter().map(|s| crate::team::roster::open_envelope(&s.envelope)).collect::<Vec<_>>();
        (stored, opened)
    })
    .await
    .map_err(|e| anyhow!("opening the page stopped: {e}"))?;
    let verify_ms = t0.elapsed().as_millis() as u64;
    let t1 = std::time::Instant::now();
    let count = stored.len() as u64;
    let mut todo: Vec<(Stored, Result<(Entry, String)>)> = stored.into_iter().zip(opened).collect();
    while !todo.is_empty() {
        let n = todo.len().min(crate::store::BATCH_MAX);
        let rest = todo.split_off(n);
        let chunk = std::mem::replace(&mut todo, rest);
        let (entries, opened): (Vec<Stored>, Vec<Result<(Entry, String)>>) = chunk.into_iter().unzip();
        let mut core = shared.lock();
        let me = core.fleet.node().unwrap_or_default().to_string();
        let roster = std::cell::RefCell::new(core.link.roster.clone().ok_or_else(|| anyhow!("not in a fleet"))?);
        let mut opened = opened.into_iter();
        let b = core.store.insert_ordered_batch(
            Some(node),
            &entries,
            |s| {
                let (e, keyid) = match opened.next() {
                    Some(Ok(x)) => x,
                    Some(Err(err)) => return Err(err.context(format!("#{}", s.seq))),
                    None => bail!("an entry with nothing opened"),
                };
                ensure!(e.docket == s.docket, "#{}: an entry of {}, sent as {}", s.seq, e.docket, s.docket);
                let (kind, at) = (e.kind.clone(), e.at.clone());
                if s.docket == LOG {
                    let r = roster.borrow();
                    ensure!(node == r.orderer, "{node} sent fleet log entries: only {} writes it", r.orderer);
                    let mut next = r.clone();
                    drop(r);
                    next.admit(s)?;
                    return Ok(crate::store::Opened { kind, at, keyid, with: Taken { e: None, roster: Some(next) } });
                }
                ensure!(node != me, "an entry of this Mac's own strand, from a peer");
                roster.borrow().admits_new(&s.docket, node, &e, &keyid).map_err(|err| anyhow!("#{}: {err}", s.seq))?;
                // Its first entry only from the Mac whose docket it is; after
                // that, only while the pen is the peer's (the store's rule).
                if s.seq == 1 {
                    let home = roster.borrow().home_of(&s.docket).map(|n| n.node.clone());
                    ensure!(home.as_deref() == Some(node), "#1: {} opens only on its own Mac, not {node}", s.docket);
                }
                Ok(crate::store::Opened { kind, at, keyid, with: Taken { e: Some(e), roster: None } })
            },
            |s, t, st| {
                if let Some(r) = &t.roster {
                    *roster.borrow_mut() = r.clone();
                }
                let Some(e) = &t.e else { return false };
                st.get_or_insert_with(|| DocketState::new(&s.docket)).apply(&s.node, s.seq, &s.chain, e);
                true
            },
        )?;
        let moved = core.link.roster.as_ref().map(|r| r.seq) != Some(roster.borrow().seq);
        core.link.roster = Some(roster.into_inner());
        if moved {
            link::resume_waiting(&mut core);
            super::pen::roster_moved(&mut core);
        }
        let mut blobs = Vec::new();
        // Memory decided once per repo the batch touches, not once an entry.
        let taken: Vec<(&Stored, &Entry)> = entries.iter().zip(&b.taken).filter_map(|(s, t)| Some((s, t.e.as_ref()?))).collect();
        crate::memory::after_batch(&mut core.store, &taken);
        // Vectors for the memories it brought, and none kept for what they retired.
        if !taken.is_empty() && taken.iter().any(|(_, e)| e.kind == "memory") {
            crate::memory_find::warm(shared.clone());
        }
        // The fleet log moved: who signed which memory may have changed.
        if moved {
            crate::memory::roster_moved(&mut core.store);
        }
        for (s, t) in entries.iter().zip(&b.taken) {
            if let Some(e) = &t.e {
                blobs.extend(e.blobs.iter().map(|b| b.strip_prefix("sha256:").unwrap_or(b).to_string()));
                let _ = core.events.send(json!({ "type": "docket", "docket": s.docket }));
            }
        }
        core.link.want_blobs(node, blobs);
        // A pen passed here: what this Mac's agents did on it meanwhile that
        // wasn't kept (leaving it) is said now.
        let arrived: std::collections::BTreeSet<&str> = entries
            .iter()
            .zip(&b.taken)
            .filter_map(|(s, t)| t.e.as_ref().filter(|e| e.kind == crate::record::fold::PEN && e.data["to"].as_str() == Some(me.as_str())).map(|_| s.docket.as_str()))
            .collect();
        for d in arrived {
            // What its runs couldn't write while it was away goes first, so
            // settle finds their releases on the record (docs/fleet-v2.md §5.4 #6).
            // Not drained, settle waits too: it would say a release that's
            // still queued, and the next drain would say it again.
            if let Err(e) = crate::control::record_outbox::drain(&mut core, d) {
                say!("runs: {d}: the entries that waited for its pen didn't go on the record, so its agents aren't settled yet: {e:#}");
                continue;
            }
            crate::agents::settle(&mut core, d);
        }
        // A pen passed here with its work: that comes next, off the lock.
        let with_work =
            b.taken.iter().filter_map(|t| t.e.as_ref()).any(|e| e.kind == crate::record::fold::PEN && e.data["to"].as_str() == Some(me.as_str()) && !e.data["work"].is_null());
        if with_work {
            drop(core);
            super::work::retry_pending(shared);
            core = shared.lock();
        }
        if let Some(err) = b.stopped {
            let bad = &entries[b.taken.len()];
            if bad.docket == LOG {
                // The fleet log can't be skipped: everything after may rest on it.
                return Err(err.context(format!("{node}'s fleet log")));
            }
            let held = fs::docket_id(core.store.conn(), &bad.docket, bad.seq)?.unwrap_or_default();
            // Signed by a key the fleet log doesn't name yet: it waits for it
            // (`theirs` names the key, in this hub's words, never the peer's).
            let signer = serde_json::from_str::<crate::record::Envelope>(&bad.envelope).ok().and_then(|e| e.signatures.first().map(|s| s.keyid.clone()));
            let unnamed = signer.filter(|k| k.len() <= 80 && core.link.roster.as_ref().is_some_and(|r| !r.keys.contains_key(k)));
            let (theirs, why) = match &unnamed {
                Some(k) => (
                    format!("{}{k}", link::WAITS_FOR_KEY),
                    format!("signed by {}, a key the fleet log doesn't name yet: run wh fleet add {node} again on the Mac that holds the root", crate::team::roster::short(k)),
                ),
                None => (String::new(), format!("{err:#}")),
            };
            halt(&core, Halt { docket: bad.docket.clone(), node: node.into(), seq: bad.seq, ours: held, theirs, why, at: crate::time::now_ms() }, None);
            // The rest of the batch, less that strand, goes on.
            let bad = bad.docket.clone();
            let left: Vec<(Stored, Result<(Entry, String)>)> = entries.into_iter().skip(b.taken.len() + 1).zip(opened).filter(|(s, _)| s.docket != bad).collect();
            let mut again = left;
            again.append(&mut todo);
            todo = again;
        }
    }
    let mut core = shared.lock();
    let t = core.link.took.entry(node.to_string()).or_default();
    t.entries += count;
    t.pages += 1;
    t.bytes += bytes as u64;
    t.verify_ms += verify_ms;
    t.store_ms += t1.elapsed().as_millis() as u64;
    let now = crate::time::now_ms();
    t.first_at.get_or_insert_with(|| now.clone());
    t.last_at = Some(now);
    Ok(())
}

/// Bring one strand up to the peer's, from what's held: `known` is its
/// length and head there, when the inventory said.
async fn repair_strand(shared: &Shared, node: &str, docket: &str, known: Option<(i64, &str)>) -> Result<()> {
    loop {
        let (len, head) = {
            let core = shared.lock();
            if fs::halted(core.store.conn())?.iter().any(|h| h.node == node && h.docket == docket) {
                return Ok(());
            }
            fs::strand_head(core.store.conn(), docket, node)?
        };
        if let Some((their_len, their_head)) = known {
            if len == their_len {
                if head != their_head {
                    let core = shared.lock();
                    let ours = fs::strand_id(core.store.conn(), docket, node, len)?.unwrap_or_default();
                    stop(
                        &core,
                        Halt {
                            docket: docket.into(),
                            node: node.into(),
                            seq: len,
                            ours,
                            theirs: String::new(),
                            why: "forked: its head isn't the one this Mac holds".into(),
                            at: crate::time::now_ms(),
                        },
                        None,
                    )?;
                }
                return Ok(());
            }
            if len > their_len {
                let core = shared.lock();
                let ours = fs::strand_id(core.store.conn(), docket, node, their_len + 1)?.unwrap_or_default();
                stop(
                    &core,
                    Halt {
                        docket: docket.into(),
                        node: node.into(),
                        seq: their_len + 1,
                        ours,
                        theirs: String::new(),
                        why: format!("{node} now has {their_len} entries where this Mac holds {len}: its record went back"),
                        at: crate::time::now_ms(),
                    },
                    None,
                )?;
                return Ok(());
            }
        }
        // From the last one held, to see it's still theirs.
        let after = (len - 1).max(0);
        let page = call(shared, node, "GET", &format!("/fleet/v1/strands/{docket}/{node}?after={after}&limit=500"), None).await?;
        let wires: Vec<Wire> = serde_json::from_value(page["entries"].clone()).context("its strand doesn't read")?;
        ensure!(wires.iter().all(|w| w.docket == docket), "{node} sent another docket's entries for {docket}");
        let more = wires.iter().any(|w| w.seq > len);
        ensure!(more || known.is_none(), "{node} has more of {docket} and sent none");
        let before = len;
        let gaps = take(shared, node, wires).await?;
        if !gaps.is_empty() {
            // Still a gap with all the peer's strand in hand. This strand
            // stops, said why, and the rest of the peer's are followed on;
            // the fleet log never stops. Only on a docket held here, so a
            // peer can't make this hub keep any number of stops.
            ensure!(docket != LOG, "{node} sent its fleet log with a gap in it");
            let core = shared.lock();
            let conn = core.store.conn();
            let held: bool = conn.query_row("SELECT EXISTS (SELECT 1 FROM entries WHERE docket = ?1)", rusqlite::params![docket], |r| r.get(0))?;
            if !held {
                say!("fleet: {node} sent {docket} with a gap in it, from its first entry: left out");
                return Ok(());
            }
            // What this Mac wrote under the pen is held here already, so
            // what's still missing is lost on the peer (or a third Mac's).
            // Never the bridge build's words for this (pen::clear_old_halts
            // clears those at start).
            let held: Vec<i64> =
                conn.prepare("SELECT seq FROM entries WHERE docket = ?1 ORDER BY seq")?.query_map(rusqlite::params![docket], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            let seq = held.iter().zip(1..).find(|(s, n)| **s != *n).map_or(held.len() as i64 + 1, |(_, n)| n);
            // A pen passed to a third Mac before the gap: what it wrote
            // under it is served by it alone, never passed on (a Mac added
            // after a docket's pen moved).
            let holder: Option<String> = conn
                .query_row(
                    "SELECT pen FROM entries WHERE docket = ?1 AND seq < ?2 AND kind = ?3 ORDER BY seq DESC LIMIT 1",
                    rusqlite::params![docket, seq, crate::record::fold::PEN],
                    |r| r.get(0),
                )
                .ok()
                .flatten();
            let me = core.fleet.node().unwrap_or_default();
            let why = match holder.filter(|h| h != node && h != me && super::node_ok(h)) {
                Some(h) => format!("{docket} was written on {h} under its pen from #{seq}, and only {h} serves what it wrote there: this Mac follows {docket} no further"),
                None => format!("{node}'s strand of {docket} has a gap at #{seq} it doesn't fill"),
            };
            stop(&core, Halt { docket: docket.into(), node: node.into(), seq, ours: String::new(), theirs: String::new(), why, at: crate::time::now_ms() }, None)?;
            return Ok(());
        }
        if !more {
            return Ok(());
        }
        let now = fs::strand_head(shared.lock().store.conn(), docket, node)?.0;
        if now == before {
            return Ok(());
        }
    }
}

/// Compare every strand with the peer's inventory and repair each that
/// differs.
async fn repair(shared: &Shared, node: &str) -> Result<()> {
    let inv = call(shared, node, "GET", "/fleet/v1/inventory", None).await?;
    let list = inv["strands"].as_array().cloned().unwrap_or_default();
    ensure!(list.len() <= 1_000_000, "an inventory of {} strands", list.len());
    // The fleet log first.
    let mut list: Vec<(String, i64, String)> =
        list.iter().map(|s| (s["docket"].as_str().unwrap_or_default().to_string(), s["len"].as_i64().unwrap_or(0), s["head"].as_str().unwrap_or_default().to_string())).collect();
    list.sort_by_key(|(d, _, _)| d != LOG);
    for (docket, len, head) in &list {
        ensure!(docket == LOG || crate::fleet::is_fleet(docket), "an inventory naming {docket:?}");
        let held = fs::strand_head(shared.lock().store.conn(), docket, node)?;
        if held.0 == *len && held.1 == *head {
            continue;
        }
        repair_strand(shared, node, docket, Some((*len, head))).await?;
    }
    Ok(())
}

// ---- files ----

/// Fetch the files a peer's entries name, one at a time, behind the
/// entries: a docket shows before its files are here.
async fn fetch_blobs(shared: Shared, node: String) {
    loop {
        let next = shared.lock().link.next_blob(&node);
        let Some(digest) = next else {
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        };
        let have = shared.lock().store.has_blob(&digest).unwrap_or(true);
        if have {
            continue;
        }
        match call_raw(&shared, &node, "GET", &format!("/fleet/v1/blobs/{digest}"), None, crate::artifacts::MAX).await {
            Ok(bytes) if hex::encode(&sha2::Sha256::digest(&bytes)) == digest => {
                let _ = shared.lock().store.put_blob(&digest, &bytes, &crate::time::now_ms());
            }
            Ok(_) => say!("fleet: {node}'s file {digest} doesn't match its hash: not kept"),
            Err(e) => {
                // Asked again later, when it's next named or the hub starts.
                if e.downcast_ref::<Asleep>().is_some() {
                    shared.lock().link.want_blobs(&node, vec![digest]);
                    tokio::time::sleep(Duration::from_secs(30)).await;
                } else {
                    say!("fleet: {node}'s file {digest} didn't come: {e:#}");
                }
            }
        }
    }
}

/// The files entries on `node`'s strands name that this store doesn't
/// have: asked for at start (`fleet_files`, caught up as the hub loaded).
pub fn missing_blobs(conn: &rusqlite::Connection, node: &str) -> Result<Vec<String>> {
    let mut st = conn.prepare("SELECT DISTINCT f.digest FROM fleet_files f WHERE f.node = ?1 AND NOT EXISTS (SELECT 1 FROM blobs b WHERE b.digest = f.digest)")?;
    let rows = st.query_map([node], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}
