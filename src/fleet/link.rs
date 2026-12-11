//! A hub in a fleet: the roster its copy of the fleet log folds to, the
//! root key on the node that holds it, pairing, what it serves its peers,
//! and what it shows you about them (docs/fleet.md, "Pairing").
//!
//! The fleet log is written only by the root key, on the node that holds
//! it (the MacBook Pro), and copied to every node, which checks it from
//! entry 1 before it trusts any of it.

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use super::roster::{self, LOG, Roster};
use super::store as fs;
use super::words;
use crate::hub::Core;
use crate::record::entry::Actor;
use crate::record::{Entry, Envelope, Key, Stored, hex, keys};

/// The agents a node names keys for when it joins: an agent's key is made
/// the first time it speaks, and only the root's node can put a key on the
/// fleet log after.
pub const KNOWN_APPS: &[&str] = &["claude-code", "codex", "agy", "pi"];

/// How long a pairing code answers.
const JOIN_FOR_SECS: u64 = 30 * 60;
/// Wrong answers to a pairing code before it's dropped.
const JOIN_TRIES: u32 = 20;

/// What a hub keeps of its fleet while it runs.
#[derive(Default)]
pub struct Link {
    /// The roster its copy of `F-0` folds to: none before it's in a fleet.
    pub roster: Option<Roster>,
    /// The root key, on the node that holds it.
    pub(crate) root: Option<Key>,
    /// Requests from peers accepted lately: each is accepted once.
    pub seen: super::wire::Seen,
    /// Wakes the follow loop: a peer was added, or `wh fleet sync`.
    pub wake: Arc<tokio::sync::Notify>,
    /// Each peer's state now, by node: as last heard.
    pub live: BTreeMap<String, Live>,
    /// A pairing code this hub handed out (`wh fleet join`).
    pub join: Option<Join>,
    /// What `wh fleet add` fetched with a code, waiting for you to compare
    /// the fingerprint.
    pub adds: Vec<Fetched>,
    /// Which of its dockets this hub serves its peers (`fleet.serve`).
    pub serve: Vec<String>,
    /// The peers that may answer its agents' prompts (`fleet.answer`).
    pub answer: Vec<String>,
    /// Each peer's agents on the dockets it serves this hub, as its hub
    /// last said: shown with its dockets, answered there (`super::answer`).
    pub agents: BTreeMap<String, super::answer::Feed>,
    /// Whether each peer is awake, as last heard (`super::presence`).
    pub presence: BTreeMap<String, super::presence::Presence>,
    /// Their dockets whose agents changed since `/api/state` last looked:
    /// their rows are made again.
    pub agents_moved: std::collections::BTreeSet<String>,
    /// When each peer last made this Mac say something waits on you: a peer
    /// can't flood the notifications and push.
    pub needs_said: BTreeMap<String, std::collections::VecDeque<std::time::Instant>>,
    /// When each peer last had a message or a reply typed into one of this
    /// Mac's panes: a peer can't flood them.
    pub typed_by: BTreeMap<String, std::collections::VecDeque<std::time::Instant>>,
    /// The repos of the folders this Mac's dockets were worked in ([`learn_repos`]).
    pub repos: Repos,
    /// The Mac whose hub pushes to your phone (`fleet.phone_origin`).
    pub phone_origin: Option<String>,
    /// This Mac's own name (its computer name), said in `hello`.
    pub computer_name: Option<String>,
    /// The sealed push relay: the origin's phones, and what's held for its window.
    pub relay: super::relay::Relay,
    /// The pushes each peer sent through this hub lately (as the phone's origin).
    pub pushes_by: BTreeMap<String, std::collections::VecDeque<std::time::Instant>>,
    /// Each peer's agents this Mac said wait on you, by pane: their state
    /// and since. Kept while the peer is asleep, so a blip doesn't say it
    /// again.
    pub needs_told: BTreeMap<String, BTreeMap<String, (String, Option<String>)>>,
    /// Bumped to make each peer's loop start again from `hello` (a strand
    /// followed again, `wh fleet sync`).
    pub epoch: u64,
    /// Peers whose strands are to be compared with their inventory at the
    /// next pass (a strand followed again).
    pub repair: std::collections::BTreeSet<String>,
    /// The runtime servers that are other nodes', by runtime (`rex`: host
    /// names; `herdr`: machine names): this hub keeps off them.
    foreign: BTreeMap<String, std::collections::BTreeSet<String>>,
    /// Woken when that changes: the runtimes let go of a server at once.
    pub foreign_changed: Arc<tokio::sync::Notify>,
    /// What taking peers' entries in has cost, by peer, since the hub started.
    pub took: BTreeMap<String, Took>,
    /// Files peers' entries name that this hub doesn't have yet, by peer.
    blobs: BTreeMap<String, std::collections::BTreeSet<String>>,
    /// The controllers on here that hold, by name, and why (a peer runs
    /// it, or this hub can't tell): `super::controllers`.
    pub held: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct Live {
    pub online: bool,
    pub error: Option<String>,
    /// The peer's clock less this one's (ms), as its last answer showed.
    pub skew_ms: Option<i64>,
    /// What's different about the peer's build, said once.
    pub banner: Option<String>,
    /// It speaks another protocol: not followed until both are updated.
    pub incompatible: bool,
    /// Its fleet log and this Mac's differ (a fork, or it went back): nothing
    /// more is taken from it until that's put right.
    pub log_broken: Option<String>,
    /// Pages of its changes taken (each moving or confirming the cursor):
    /// a pass that took one made progress.
    pub pages: u64,
    /// Passes that ended in an error, since the hub started.
    pub failures: u64,
}

/// What taking a peer's entries in has cost: for the cold seed's report.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct Took {
    pub entries: u64,
    pub pages: u64,
    /// The envelopes' bytes.
    pub bytes: u64,
    /// Hashing and checking signatures, off the lock.
    pub verify_ms: u64,
    /// Storing them: the checks, the fold, the commit (and its fsync).
    pub store_ms: u64,
    pub first_at: Option<String>,
    pub last_at: Option<String>,
}

pub struct Join {
    secret: [u8; 16],
    pub fingerprint: String,
    made: std::time::Instant,
    tries: u32,
}

pub struct Fetched {
    code: String,
    pub node: String,
    pub prefix: String,
    pub url: String,
    secret: [u8; 16],
    keys: Vec<Value>,
    pub fingerprint: String,
    made: std::time::Instant,
}

/// Where the root key's seed is kept: outside `keys/`, so the hub never
/// signs anything but the fleet log with it.
pub fn root_path() -> PathBuf {
    crate::paths::state_dir().join("fleet").join("root.seed")
}

/// Where `wh fleet backup-root` notes that it was backed up.
/// Whether this root key, the one this Mac holds now, was backed up: the
/// note `backup-root` leaves names it, so a fleet made again with a new
/// root isn't taken for backed up.
pub fn root_backed_up(core: &Core) -> bool {
    let Some(root) = core.link.root.as_ref() else { return false };
    std::fs::read_to_string(backed_up_path()).is_ok_and(|t| t.lines().next() == Some(root.keyid().as_str()))
}

pub fn backed_up_path() -> PathBuf {
    crate::paths::state_dir().join("fleet").join("root.backed-up")
}

/// A key's use on the roster, by its name here.
pub fn use_of(name: &str) -> Option<&'static str> {
    match name {
        "owner" => Some("owner"),
        "hub" => Some("hub"),
        n if n.starts_with("agent-") => Some("agent"),
        _ => None,
    }
}

impl Link {
    /// Files to fetch from `node`, when they aren't here.
    pub fn want_blobs(&mut self, node: &str, digests: Vec<String>) {
        let q = self.blobs.entry(node.to_string()).or_default();
        for d in digests {
            if d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) && q.len() < 100_000 {
                q.insert(d);
            }
        }
    }

    pub fn next_blob(&mut self, node: &str) -> Option<String> {
        self.blobs.get_mut(node)?.pop_first()
    }

    /// Another node's servers of `runtime`, as last kept.
    pub fn foreign(&self, runtime: &str) -> std::collections::BTreeSet<String> {
        self.foreign.get(runtime).cloned().unwrap_or_default()
    }

    /// Start every peer's loop again, from `hello`.
    pub fn restart(&mut self) {
        self.epoch += 1;
        self.wake.notify_waiters();
    }

    pub fn in_fleet(&self) -> bool {
        self.roster.is_some()
    }

    pub fn holds_root(&self) -> bool {
        self.root.is_some()
    }

    /// The node whose fleet docket `docket` is, when it's a peer's: one of
    /// its own this hub holds a copy of. Who writes it is the pen's
    /// (`Core::pen_away`), which reads this only before any pen entry.
    pub fn peer_home(&self, me: &crate::fleet::Identity, docket: &str) -> Option<String> {
        let r = self.roster.as_ref()?;
        if docket == LOG || me.owns(docket) {
            return None;
        }
        r.home_of(docket).map(|n| n.node.clone()).filter(|n| Some(n.as_str()) != me.node())
    }
}

/// Read the fleet log this store holds, check it from entry 1, and check
/// this hub is the node it names: a hub in a fleet starts only as the node
/// its log says it is.
pub fn load(core: &mut Core) -> Result<()> {
    // Which entries name which files, before a peer can ask for one: on
    // every hub, so one paired later has its entries from before.
    let t = std::time::Instant::now();
    let read = fs::files_catch_up(core.store.conn_mut())?;
    if read > 1000 {
        say!("fleet: noted the files {read} entries name, in {} ms", t.elapsed().as_millis());
    }
    let entries = core.store.entries(LOG)?;
    if entries.is_empty() {
        ensure!(!root_path().exists(), "{} is here but this store has no fleet log: put the store back, or move the root key aside", root_path().display());
        ensure!(fs::peers(core.store.conn())?.is_empty(), "this store has peers but no fleet log (F-0), which pairing gave it: put back a copy of the store that has it");
        return Ok(());
    }
    let r = Roster::fold(&entries).context("this store's fleet log (F-0) doesn't check")?;
    let me = core.fleet.node().ok_or_else(|| anyhow!("this store is in fleet {:?}, but fleet.node is unset: set it to the node this Mac is", r.name))?;
    let n = r.nodes.get(me).ok_or_else(|| anyhow!("fleet.node is {me}, but the fleet log has no node {me}"))?;
    ensure!(n.prefix == core.fleet.prefix(), "fleet.prefix is {}, but the fleet log says {me}'s is {}", core.fleet.prefix(), n.prefix);
    if n.revoked_at.is_some() {
        say!("fleet: this node, {me}, was removed from the fleet: its peers take nothing more from it");
    }
    let p = root_path();
    if p.exists() {
        let text = std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
        let seed = hex::decode(text.trim()).ok_or_else(|| anyhow!("{} isn't hex", p.display()))?;
        let k = Key::from_seed("root", &seed)?;
        ensure!(k.keyid() == r.root, "{} isn't this fleet's root key ({})", p.display(), crate::team::roster::short(&r.root));
        // Only the orderer's hub writes the fleet log: the key does nothing
        // anywhere else, so it isn't held there.
        if r.orderer == me {
            core.link.root = Some(k);
        } else {
            say!(
                "fleet: this Mac has the fleet's root key, but {} orders the fleet log and only its hub writes it: the key isn't used here. Keep it off this Mac (docs/fleet.md, \"Losing the Mac that holds the root\")",
                r.orderer
            );
        }
    }
    core.link.roster = Some(r);
    super::pen::roster_moved(core);
    refresh_foreign(core);
    Ok(())
}

/// The runtime servers this hub names as its own in `hello`.
fn own_servers(core: &Core) -> Result<Vec<fs::Server>> {
    Ok(fs::servers(core.store.conn())?.into_iter().filter(|s| Some(s.node.as_str()) == core.fleet.node() && matches!(s.runtime.as_str(), "rex" | "mac")).collect())
}

/// Which servers this hub names as its own, as a short mark: said in
/// `hello` and `presence`, so a peer whose `hello` predates one this hub
/// learned asks `hello` again (`presence::watch`).
pub fn servers_v(core: &Core) -> String {
    let mut names: Vec<String> = own_servers(core).unwrap_or_default().into_iter().map(|s| format!("{}\0{}", s.runtime, s.server)).collect();
    names.sort();
    // FNV-1a: the same on every build, and only ever compared with what
    // the same hub said.
    let h = names.join("\n").bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    format!("{h:016x}")
}

/// Read again which servers are other nodes' (`fleet_servers`): kept so a
/// restarted hub keeps off them before it hears from its peers.
pub fn refresh_foreign(core: &mut Core) {
    let own = core.store.own().to_string();
    let mut f: BTreeMap<String, std::collections::BTreeSet<String>> = BTreeMap::new();
    for s in fs::servers(core.store.conn()).unwrap_or_default() {
        if s.node != own {
            f.entry(s.runtime).or_default().insert(s.server);
        }
    }
    if core.link.foreign != f {
        core.link.foreign = f;
        // A permit, not a wake-up: the Rex hosts loop (its one waiter) may be
        // mid-listing, and must still look again rather than wait a minute.
        core.link.foreign_changed.notify_one();
    }
}

/// Append an entry to the fleet log, signed by the root key, after the
/// same checks every peer makes of it.
fn log_append(core: &mut Core, kind: &str, data: Value) -> Result<Stored> {
    let root = core.link.root.clone().ok_or_else(|| anyhow!("this Mac doesn't hold the fleet's root key: the fleet log is written on the Mac that does"))?;
    let mut r = core.link.roster.clone().unwrap_or_default();
    if let Some(me) = core.fleet.node() {
        ensure!(r.orderer.is_empty() || r.orderer == me, "{} orders the fleet log: only its hub writes it", r.orderer);
    }
    let at = crate::time::now_ms();
    let mut e = Entry::new(LOG, kind, &at, Actor::new("person", "root"));
    e.data = data;
    let env = Envelope::sign(&e.to_bytes(), &root).to_string_compact();
    r.check(&e, &root.keyid(), "")?;
    let s = core.store.append_folded(LOG, &env, kind, &at, &root.keyid(), |_, _| None)?;
    r.apply(s.seq, &s.chain, &s.id, &e, &root.keyid());
    core.link.roster = Some(r);
    crate::memory::roster_moved(&mut core.store);
    super::pen::roster_moved(core);
    resume_waiting(core);
    let _ = core.events.send(json!({ "type": "fleet" }));
    Ok(s)
}

/// A stop's `theirs` when the strand waits for a key the fleet log doesn't
/// name yet: the key's id follows.
pub const WAITS_FOR_KEY: &str = "key:";

/// The fleet log moved on: a strand stopped for a key it didn't name yet
/// is followed again, from what's held, if it names it now. One stopped
/// for anything else stays stopped.
pub fn resume_waiting(core: &mut Core) {
    let Some(r) = core.link.roster.as_ref() else { return };
    let named: Vec<fs::Halt> =
        fs::halted(core.store.conn()).unwrap_or_default().into_iter().filter(|h| h.theirs.strip_prefix(WAITS_FOR_KEY).is_some_and(|k| r.keys.contains_key(k))).collect();
    let mut again = false;
    for h in named {
        if fs::unhalt(core.store.conn(), &h.docket, &h.node).unwrap_or(false) {
            say!("fleet: {}'s strand of {} is followed again: the fleet log names its key now", h.node, h.docket);
            core.link.repair.insert(h.node.clone());
            again = true;
        }
    }
    if again {
        core.link.restart();
    }
}

/// This hub's keys as `key` entries' data, each with its proof, made if
/// they aren't yet: owner, hub, and an agent key for each known app.
fn own_keys(core: &mut Core, fleet: &str) -> Result<Vec<Value>> {
    let node = core.fleet.node().ok_or_else(|| anyhow!("fleet.node is unset: name this Mac first (docs/fleet.md)"))?.to_string();
    let mut names = vec!["owner".to_string(), "hub".to_string()];
    names.extend(KNOWN_APPS.iter().map(|a| format!("agent-{a}@local")));
    for (_, n) in core.store.keys()? {
        if use_of(&n).is_some() && !names.contains(&n) {
            names.push(n);
        }
    }
    let mut out = Vec::new();
    for name in names {
        let at = crate::time::now_ms();
        let (keyid, proof, new) = {
            let (k, new) = core.keys.get_or_create(&name)?;
            (k.keyid(), B64.encode(k.sign(&roster::key_message(fleet, &node, &k.keyid()))), new)
        };
        if new {
            core.store.put_key(&keyid, &name, &at)?;
        }
        let use_ = use_of(&name).expect("named above");
        out.push(json!({ "node": node, "keyid": keyid, "use": use_, "name": name, "proof": proof }));
    }
    Ok(out)
}

/// `wh fleet init`: make a fleet of this Mac, holding its root key.
pub fn init(core: &mut Core, name: &str) -> Result<Value> {
    ensure!(!core.link.in_fleet(), "this Mac is in a fleet already");
    let node = core.fleet.node().ok_or_else(|| anyhow!("fleet.node is unset: set fleet.node and fleet.prefix, restart the hub, then make the fleet (docs/fleet.md)"))?.to_string();
    let p = root_path();
    ensure!(!p.exists(), "{} is here already: this Mac made a fleet before. Move it aside first", p.display());
    let seed = keys::random32();
    let root = Key::from_seed("root", &seed)?;
    write_secret(&p, &super::backup::seed_text(&seed))?;
    core.link.root = Some(root.clone());
    let id = hex::encode(&keys::random32()[..16]);
    let made = (|| -> Result<()> {
        log_append(core, "fleet", json!({ "id": id, "name": name.trim(), "root": root.keyid(), "local_is": node }))?;
        log_append(core, "node", json!({ "node": node, "prefix": core.fleet.prefix(), "added_by": "root" }))?;
        for k in own_keys(core, &id)? {
            log_append(core, "key", k)?;
        }
        Ok(())
    })();
    if let Err(e) = made {
        // Nothing half-made stays: a fleet log that doesn't finish its
        // first node is no fleet.
        let _ = core.store.drop_docket(LOG);
        core.link.roster = None;
        core.link.root = None;
        let _ = std::fs::remove_file(&p);
        return Err(e);
    }
    say!("fleet: made {id} as {node}; back the root key up before adding a Mac (wh fleet backup-root)");
    Ok(status(core))
}

/// A file only this user can read, written whole or not at all.
pub fn write_secret(path: &std::path::Path, text: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    // A folder of this hub's own state is kept to you alone; a folder you
    // named (a backup's: a USB drive, ~/Desktop) is left as it is.
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
        if d.starts_with(crate::paths::state_dir()) {
            let _ = std::fs::set_permissions(d, std::os::unix::fs::PermissionsExt::from_mode(0o700));
        }
    }
    // Written beside it under a name nothing else has, then put in place.
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.{}.{}.partial", std::process::id(), hex::encode(&keys::random32()[..6])));
    let done = (|| -> Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp).with_context(|| format!("writing {}", tmp.display()))?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    // A secret is never left half-written under another name.
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

/// A key this hub just made, on the node that holds the root: on the log
/// before anything it signs leaves the hub.
pub fn new_key(core: &mut Core, name: &str) -> Result<()> {
    let Some(use_) = use_of(name) else { return Ok(()) };
    if !core.link.holds_root() {
        return Ok(());
    }
    let Some(r) = core.link.roster.clone() else { return Ok(()) };
    let node = core.fleet.node().unwrap_or_default().to_string();
    let k = core.keys.get_or_create(name)?.0.clone();
    if r.keys.contains_key(&k.keyid()) || (use_ != "agent" && !r.live_now(&node, use_).is_empty()) {
        return Ok(());
    }
    let proof = B64.encode(k.sign(&roster::key_message(&r.id, &node, &k.keyid())));
    log_append(core, "key", json!({ "node": node, "keyid": k.keyid(), "use": use_, "name": name, "proof": proof }))?;
    Ok(())
}

// ---- pairing: the joining Mac ----

/// `wh fleet join`: a pairing code for the Mac that holds the root, and
/// the six words to compare on both screens.
pub fn join(core: &mut Core, url: &str) -> Result<Value> {
    ensure!(!core.link.in_fleet(), "this Mac is in a fleet already");
    let node =
        core.fleet.node().ok_or_else(|| anyhow!("fleet.node is unset: set fleet.node and fleet.prefix in settings.json, restart the hub, then join (docs/fleet.md)"))?.to_string();
    ensure!(words::url_ok(url), "{url} isn't an http(s) address this Mac answers on: pass --url");
    let secret: [u8; 16] = keys::random32()[..16].try_into().expect("16 bytes");
    // The keys are named with their proofs once the fleet's id is known; the
    // fingerprint is over the key ids, made now.
    let keyids: Vec<String> = own_keys(core, "")?.iter().map(|k| k["keyid"].as_str().unwrap_or_default().to_string()).collect();
    let fingerprint = words::fingerprint(&words::identity_bytes(&node, core.fleet.prefix(), &keyids));
    let code = words::code(&secret, url.trim_end_matches('/'));
    core.link.join = Some(Join { secret, fingerprint: fingerprint.clone(), made: std::time::Instant::now(), tries: 0 });
    Ok(json!({ "node": node, "prefix": core.fleet.prefix(), "code": code, "fingerprint": fingerprint, "minutes": JOIN_FOR_SECS / 60 }))
}

/// What a pairing call's MAC covers.
fn pair_message(what: &str, path: &str, body: &[u8]) -> Vec<u8> {
    let mut m = format!("wh-fleet-pair/v1\n{what}\n{path}\n").into_bytes();
    m.extend_from_slice(body);
    m
}

/// A pairing call to this hub: the open code it answers to, checked.
fn check_pair(core: &mut Core, path: &str, body: &[u8], mac: Option<&str>) -> Result<[u8; 16]> {
    let j = core.link.join.as_mut().ok_or_else(|| anyhow!("this Mac isn't waiting to join a fleet: run wh fleet join on it"))?;
    if j.made.elapsed().as_secs() > JOIN_FOR_SECS || j.tries >= JOIN_TRIES {
        core.link.join = None;
        bail!("that pairing code has expired: run wh fleet join again");
    }
    let want = words::hmac(&j.secret, &pair_message("ask", path, body));
    let got = mac.and_then(hex::decode).unwrap_or_default();
    if !words::same(&got, &want) {
        j.tries += 1;
        bail!("that isn't this Mac's pairing code");
    }
    Ok(j.secret)
}

/// An answer to a pairing call, with its MAC.
fn sealed_answer(secret: &[u8; 16], path: &str, v: &Value) -> (String, String) {
    let body = v.to_string();
    let mac = hex::encode(&words::hmac(secret, &pair_message("answer", path, body.as_bytes())));
    (body, mac)
}

/// `POST /fleet/v1/pair/keys`: this joining hub's keys with their proofs
/// for the fleet the caller names.
pub fn pair_keys(core: &mut Core, path: &str, body: &[u8], mac: Option<&str>) -> Result<(String, String)> {
    let secret = check_pair(core, path, body, mac)?;
    let req: Value = serde_json::from_slice(body).context("the pairing call isn't JSON")?;
    let fleet = req["fleet"].as_str().unwrap_or_default();
    ensure!(fleet.len() == 32 && hex::decode(fleet).is_some(), "a fleet id is 16 bytes of hex");
    let node = core.fleet.node().unwrap_or_default().to_string();
    ensure!(req["node"] == node.as_str() && req["prefix"] == core.fleet.prefix(), "this Mac is {node} ({}-), not {} ({}-)", core.fleet.prefix(), req["node"], req["prefix"]);
    let keys = own_keys(core, fleet)?;
    Ok(sealed_answer(&secret, path, &json!({ "node": node, "prefix": core.fleet.prefix(), "keys": keys })))
}

/// `POST /fleet/v1/pair/log`: the fleet log, from the Mac that added this
/// one. Checked from entry 1; this Mac must be on it as itself, with its
/// keys. Then it's this hub's, and that Mac its peer.
pub fn pair_log(core: &mut Core, path: &str, body: &[u8], mac: Option<&str>) -> Result<(String, String)> {
    let secret = check_pair(core, path, body, mac)?;
    let req: Value = serde_json::from_slice(body).context("the pairing call isn't JSON")?;
    let wires: Vec<fs::Wire> = serde_json::from_value(req["log"].clone()).context("the fleet log doesn't read")?;
    ensure!(!wires.is_empty() && wires.len() <= 10_000, "a fleet log of {} entries", wires.len());
    let entries: Vec<Stored> = wires.iter().map(fs::Wire::stored).collect();
    let r = Roster::fold(&entries).context("the fleet log doesn't check")?;
    ensure!(entries.iter().all(|s| s.docket == LOG && s.node == r.orderer), "the fleet log's entries aren't all on its writer's strand");
    let me = core.fleet.node().unwrap_or_default().to_string();
    let n = r.nodes.get(&me).ok_or_else(|| anyhow!("the fleet log has no node {me}"))?;
    ensure!(n.prefix == core.fleet.prefix() && n.revoked_at.is_none(), "the fleet log has {me} as {}-, not {}-", n.prefix, core.fleet.prefix());
    for k in own_keys(core, &r.id)? {
        let id = k["keyid"].as_str().unwrap_or_default();
        let on = r.keys.get(id).ok_or_else(|| anyhow!("the fleet log doesn't name this Mac's {} key", k["name"]))?;
        ensure!(
            on.node == me && on.use_ == k["use"].as_str().unwrap_or_default(),
            "the fleet log names this Mac's key {} as {}'s {}",
            crate::team::roster::short(id),
            on.node,
            on.use_
        );
    }
    let from = req["from"]["node"].as_str().unwrap_or_default().to_string();
    let url = req["from"]["url"].as_str().unwrap_or_default().to_string();
    ensure!(from == r.orderer && from != me, "the fleet log comes from its writer, {}, not {from:?}", r.orderer);
    ensure!(words::url_ok(&url), "{url:?} isn't an address to reach {from} at");
    ensure!(core.store.entries_len(LOG)? == 0, "this store has a fleet log already");
    for chunk in entries.chunks(crate::store::BATCH_MAX) {
        let b = core.store.insert_ordered_batch(
            Some(&r.orderer),
            chunk,
            |s| {
                let (e, keyid) = crate::team::roster::open_envelope(&s.envelope)?;
                Ok(crate::store::Opened { kind: e.kind, at: e.at, keyid, with: () })
            },
            |_, _, _| false,
        )?;
        if let Some(e) = b.stopped {
            return Err(e.context("keeping the fleet log"));
        }
    }
    fs::peer_put(core.store.conn(), &fs::Peer { node: from.clone(), url, ..Default::default() })?;
    core.link.roster = Some(r);
    crate::memory::roster_moved(&mut core.store);
    super::pen::roster_moved(core);
    core.link.join = None;
    core.link.restart();
    let _ = core.events.send(json!({ "type": "fleet" }));
    say!("fleet: joined, as {me}; following {from}");
    Ok(sealed_answer(&secret, path, &json!({ "ok": true, "node": me })))
}

// ---- pairing: the Mac that holds the root ----

fn client() -> reqwest::Client {
    reqwest::Client::builder().timeout(std::time::Duration::from_secs(30)).connect_timeout(std::time::Duration::from_secs(10)).build().expect("an HTTP client")
}

/// A pairing call to the joining Mac, and its answer, both checked.
async fn pair_call(url: &str, secret: &[u8; 16], path: &str, body: &Value) -> Result<Value> {
    let bytes = body.to_string().into_bytes();
    let mac = hex::encode(&words::hmac(secret, &pair_message("ask", path, &bytes)));
    let resp = client()
        .post(format!("{url}{path}"))
        .header("content-type", "application/json")
        .header("x-wh-pair", mac)
        .body(bytes)
        .send()
        .await
        .with_context(|| format!("reaching {url}"))?;
    let status = resp.status();
    let their = resp.headers().get("x-wh-pair").and_then(|v| v.to_str().ok()).map(str::to_string);
    let got = super::follow::read_capped(resp, 4 << 20).await?;
    if !status.is_success() {
        let v: Value = serde_json::from_slice(&got).unwrap_or_default();
        bail!("{url} said no: {}", v["error"].as_str().unwrap_or(&String::from_utf8_lossy(&got)));
    }
    let want = words::hmac(secret, &pair_message("answer", path, &got));
    ensure!(words::same(&their.and_then(|t| hex::decode(&t)).unwrap_or_default(), &want), "{url}'s answer isn't signed with the pairing code: it isn't the Mac that gave it");
    serde_json::from_slice(&got).context("its answer isn't JSON")
}

/// `wh fleet add studio --prefix S --code …`, first step: fetch the joining
/// Mac's keys with the code, and say the six words to compare.
pub async fn add_fetch(shared: &crate::hub::Shared, node: &str, prefix: &str, code: &str) -> Result<Value> {
    let fleet = {
        let core = shared.lock();
        let r = core.link.roster.as_ref().ok_or_else(|| anyhow!("this Mac isn't in a fleet: wh fleet init first"))?;
        ensure!(core.link.holds_root(), "this Mac doesn't hold the fleet's root key: add Macs from the one that does");
        ensure!(crate::fleet::node_ok(node), "{node:?} isn't a node id");
        ensure!(crate::fleet::prefix_ok(prefix), "{prefix:?} isn't a docket prefix");
        if let Some(n) = r.nodes.get(node) {
            ensure!(n.prefix == prefix, "{node} is in the fleet as {}-", n.prefix);
        } else if let Some(o) = r.node_by_prefix(prefix) {
            bail!("{prefix}- is {}'s already", o.node);
        }
        ensure!(root_backed_up(&core), "back the root key up first: wh fleet backup-root (and restore it once on another Mac as a drill)");
        r.id.clone()
    };
    let (secret, url) = words::parse_code(code)?;
    let v = pair_call(&url, &secret, "/fleet/v1/pair/keys", &json!({ "fleet": fleet, "node": node, "prefix": prefix })).await?;
    ensure!(v["node"] == node && v["prefix"] == prefix, "{url} is {} ({}-), not {node} ({prefix}-)", v["node"], v["prefix"]);
    let keys: Vec<Value> = v["keys"].as_array().cloned().unwrap_or_default();
    ensure!(!keys.is_empty() && keys.len() <= 64, "{url} named {} keys", keys.len());
    let mut ids = Vec::new();
    for k in &keys {
        ensure!(k["node"] == node, "a key for {}, not {node}", k["node"]);
        let id = k["keyid"].as_str().unwrap_or_default();
        let proof = B64.decode(k["proof"].as_str().unwrap_or_default()).unwrap_or_default();
        ensure!(keys::verify_by(id, &roster::key_message(&fleet, node, id), &proof), "{url}'s key {} doesn't prove itself", crate::team::roster::short(id));
        ids.push(id.to_string());
    }
    ensure!(keys.iter().filter(|k| k["use"] == "owner").count() == 1 && keys.iter().filter(|k| k["use"] == "hub").count() == 1, "a node names one owner key and one hub key");
    let fingerprint = words::fingerprint(&words::identity_bytes(node, prefix, &ids));
    let mut core = shared.lock();
    core.link.adds.retain(|f| f.made.elapsed().as_secs() < JOIN_FOR_SECS && f.code != code);
    core.link.adds.push(Fetched { code: code.to_string(), node: node.into(), prefix: prefix.into(), url, secret, keys, fingerprint, made: std::time::Instant::now() });
    // Never the words: a person reads them off the joining Mac's screen.
    Ok(json!({ "node": node, "prefix": prefix }))
}

/// `wh fleet add`, second step: you read the same six words on the joining
/// Mac. The root names it and its keys on the fleet log, and the log goes
/// to it.
pub async fn add_commit(shared: &crate::hub::Shared, code: &str, typed: &str, my_url: &str) -> Result<Value> {
    ensure!(words::url_ok(my_url), "{my_url} isn't an address the other Mac can reach this one at: pass --url");
    let (f, log, me) = {
        let mut core = shared.lock();
        let i = core.link.adds.iter().position(|f| f.code == code).ok_or_else(|| anyhow!("fetch the Mac's keys with this code first"))?;
        let f = core.link.adds.remove(i);
        ensure!(f.made.elapsed().as_secs() < JOIN_FOR_SECS, "that was too long ago: fetch again");
        ensure!(words::same_words(typed, &f.fingerprint), "those aren't the six words this Mac read: nothing was added. Check you're pairing the Mac you think, and fetch again");
        let r = core.link.roster.clone().ok_or_else(|| anyhow!("not in a fleet"))?;
        if !r.nodes.contains_key(&f.node) {
            log_append(&mut core, "node", json!({ "node": f.node, "prefix": f.prefix, "added_by": "root" }))?;
        }
        for k in &f.keys {
            let named = core.link.roster.as_ref().is_some_and(|r| r.keys.contains_key(k["keyid"].as_str().unwrap_or_default()));
            if !named {
                log_append(&mut core, "key", json!({ "node": k["node"], "keyid": k["keyid"], "use": k["use"], "name": k["name"], "proof": k["proof"] }))?;
            }
        }
        let log: Vec<fs::Wire> =
            core.store.entries(LOG)?.into_iter().map(|s| fs::Wire { journal: 0, docket: s.docket, node: s.node, seq: s.seq, chain: s.chain, envelope: s.envelope }).collect();
        let me = core.fleet.node().unwrap_or_default().to_string();
        (f, log, me)
    };
    pair_call(&f.url, &f.secret, "/fleet/v1/pair/log", &json!({ "log": log, "from": { "node": me, "url": my_url.trim_end_matches('/') } })).await?;
    let mut core = shared.lock();
    let had = fs::peers(core.store.conn())?.into_iter().find(|p| p.node == f.node);
    fs::peer_put(core.store.conn(), &fs::Peer { node: f.node.clone(), url: f.url.clone(), ..had.unwrap_or_default() })?;
    core.link.restart();
    say!("fleet: added {} ({}-)", f.node, f.prefix);
    Ok(status(&core))
}

// ---- what's served ----

/// Which of this hub's dockets go out to peers.
pub struct Served {
    all: bool,
    dockets: HashSet<String>,
    /// Another Mac's dockets whose pen has moved (fleet phase 6), by their
    /// home: what this hub wrote on one while it held the pen goes back to
    /// that Mac, and only to it, whatever `fleet.serve` says.
    penned: std::collections::HashMap<String, String>,
    /// This hub's docket prefix: `*` is every docket it numbers, never a
    /// workspace's (`ACME-3`) it keeps a copy of on its own strand.
    prefix: String,
}

impl Served {
    /// `*` on a hub that numbers `prefix`-: what a test serves.
    #[cfg(test)]
    pub fn everything(prefix: &str) -> Served {
        Served { all: true, dockets: HashSet::new(), penned: Default::default(), prefix: prefix.into() }
    }

    /// Served to every peer: this hub's own dockets `fleet.serve` names.
    pub fn has(&self, docket: &str) -> bool {
        docket == LOG || ((self.all || self.dockets.contains(docket)) && crate::fleet::is_fleet(docket) && docket.split_once('-').is_some_and(|(p, _)| p == self.prefix))
    }

    /// Served to `peer`: as `has`, and the peer's own dockets whose pen was
    /// passed to this hub.
    pub fn has_for(&self, docket: &str, peer: &str) -> bool {
        self.has(docket) || self.penned.get(docket).is_some_and(|home| home == peer)
    }

    /// Whether `docket` is a peer's whose pen has moved.
    pub fn penned(&self, docket: &str) -> bool {
        self.penned.contains_key(docket)
    }

    /// A short name for what's served, said in `hello` and each page of
    /// `changes`: when it changes, a peer's cursor may be past entries it
    /// was never sent, so it compares each strand with the inventory.
    pub fn mark(&self) -> String {
        let mut p: Vec<&str> = self.penned.keys().map(String::as_str).collect();
        p.sort_unstable();
        let penned = if p.is_empty() { String::new() } else { format!("+{}", Self::hash(&p)) };
        if self.all {
            return format!("*{penned}");
        }
        let mut d: Vec<&str> = self.dockets.iter().map(String::as_str).collect();
        d.sort_unstable();
        format!("{}{penned}", Self::hash(&d))
    }

    fn hash(d: &[&str]) -> String {
        use sha2::Digest;
        hex::encode(&sha2::Sha256::digest(d.join("\n").as_bytes())[..8])
    }
}

/// A `fleet.serve` pattern: `*`; `memory:*`; `memory:owner/name` or
/// `memory:owner/*`; `owner/name` or `owner/*` (a repo's memory and review
/// dockets).
pub fn serve_pattern_ok(p: &str) -> bool {
    let repo = |r: &str| match r.split_once('/') {
        Some((o, n)) => !o.is_empty() && o != "*" && (n == "*" || crate::memory::valid_repo(r)),
        None => false,
    };
    match p {
        "*" | "memory:*" => true,
        _ => match p.strip_prefix("memory:") {
            Some(r) => repo(r),
            None => repo(p),
        },
    }
}

fn repo_matches(pat: &str, repo: &str) -> bool {
    match pat.strip_suffix("/*") {
        Some(owner) => repo.split_once('/').is_some_and(|(o, _)| o == owner),
        None => pat == repo,
    }
}

// ---- a Mac's name ----

/// A Mac's name as shown: text only, on one line, at most 40 characters.
pub fn clean_name(n: &str) -> String {
    let t: String = n.chars().filter(|c| !c.is_control() && !crate::approve::hidden(*c)).collect();
    t.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(40).collect()
}

/// A peer's name for itself (its computer name, as its `hello` said),
/// cleaned as a label; its node id when it says none.
pub fn peer_name(core: &Core, node: &str) -> String {
    let said = fs::peers(core.store.conn()).ok().and_then(|ps| ps.into_iter().find(|p| p.node == node)).and_then(|p| p.hello).and_then(|h| h["name"].as_str().map(clean_name));
    said.filter(|n| !n.is_empty()).unwrap_or_else(|| node.to_string())
}

/// Every node of the fleet's, with its name as shown: a peer's as its
/// hello said (`peer_name`), this Mac's its own computer name.
pub fn mac_names(core: &Core) -> serde_json::Map<String, Value> {
    let me = core.fleet.node().unwrap_or_default();
    let nodes: Vec<String> = core.link.roster.as_ref().map(|r| r.nodes.keys().cloned().collect()).unwrap_or_default();
    nodes
        .into_iter()
        .map(|n| {
            let name = if n == me { core.link.computer_name.as_deref().map(clean_name).filter(|c| !c.is_empty()).unwrap_or_else(|| n.clone()) } else { peer_name(core, &n) };
            (n, Value::String(name))
        })
        .collect()
}

/// The phone's origin a peer said in its `hello`: `None` when it pushes
/// its own, or said nothing this hub reads.
pub fn peer_phone_origin(core: &Core, node: &str) -> Option<String> {
    let said = fs::peers(core.store.conn()).ok()?.into_iter().find(|p| p.node == node)?.hello?;
    said["phone_origin"].as_str().filter(|n| super::node_ok(n)).map(str::to_string)
}

// ---- a docket's repos ----

/// What a folder on this Mac says its repo is, and when that was read:
/// read again every 10 minutes, so a remote that moves (another owner, a
/// clone over it) moves what's served. `repo` is `None` for a folder that
/// isn't a git repo, or one with no `owner/name` remote.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FolderRepo {
    pub repo: Option<String>,
    pub at: i64,
}

/// What's known of the folders this hub's dockets were worked in, and of
/// each docket, every folder it ever was (`fleet.serve` patterns serve an
/// agent's docket by them): kept in the store too.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Repos {
    pub folders: BTreeMap<String, FolderRepo>,
    /// Each docket's folders, once seen: an agent that worked in a work
    /// repo and moved back doesn't make the docket served again.
    pub dockets: BTreeMap<String, std::collections::BTreeSet<(String, String)>>,
}

const FOLDER_META: &str = "fleet.folder.";
const DOCKET_META: &str = "fleet.folders.";

/// How long what a folder says of its repo is taken as so.
pub const REPO_FRESH_MS: i64 = 10 * 60_000;

/// The most folders looked at in one pass: the rest wait for the next.
const REPOS_PER_PASS: usize = 200;

/// What the store kept: read at start, so what's served doesn't shrink and
/// grow again while it's learned anew.
pub fn load_repos(store: &crate::store::Store) -> Repos {
    let folders = store
        .meta_like(FOLDER_META)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(k, v)| Some((k.strip_prefix(FOLDER_META)?.to_string(), serde_json::from_str(&v).ok()?)))
        .collect();
    let dockets = store
        .meta_like(DOCKET_META)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(k, v)| Some((k.strip_prefix(DOCKET_META)?.to_string(), serde_json::from_str(&v).ok()?)))
        .collect();
    Repos { folders, dockets }
}

/// Every folder a docket was worked in, with the machine it's on (`local`
/// for this Mac): its agents' now, and each it had before.
fn folders_of(core: &Core, st: &crate::record::fold::DocketState) -> std::collections::BTreeSet<(String, String)> {
    let mut all: std::collections::BTreeSet<(String, String)> = st.folders().into_iter().map(|(h, c)| (h.to_string(), c.to_string())).collect();
    if let Some(seen) = core.link.repos.dockets.get(&st.id) {
        all.extend(seen.iter().cloned());
    }
    all
}

/// A docket's repos: only when every folder it was worked in is on this
/// Mac with its repo known; `None` otherwise (served only by `*`).
pub fn repos_of(core: &Core, st: &crate::record::fold::DocketState) -> Option<Vec<String>> {
    let folders = folders_of(core, st);
    if folders.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for (host, cwd) in &folders {
        if host != "local" {
            return None;
        }
        let r = core.link.repos.folders.get(cwd)?.repo.clone()?;
        if !out.contains(&r) {
            out.push(r);
        }
    }
    Some(out)
}

/// The folders to read now: new, or read more than 10 minutes ago.
fn repos_wanted(core: &Core, now: i64) -> Vec<String> {
    let Ok(states) = core.store.states() else { return Vec::new() };
    let mut want = std::collections::BTreeSet::new();
    for st in states.iter().filter(|st| st.review.is_none() && core.fleet.owns(&st.id)) {
        for (host, cwd) in folders_of(core, st) {
            if host == "local" && core.link.repos.folders.get(&cwd).is_none_or(|r| now.saturating_sub(r.at) >= REPO_FRESH_MS) {
                want.insert(cwd);
            }
        }
    }
    want.into_iter().take(REPOS_PER_PASS).collect()
}

/// Learn the repos of folders that are new or due again (git runs off the
/// hub's lock, never from a cache), and keep each docket's folders. When
/// what's served changes, a peer's long poll hears at once.
pub async fn learn_repos(shared: &crate::hub::Shared) {
    let want = repos_wanted(&shared.lock(), now_ms());
    let found = tokio::task::spawn_blocking(move || {
        want.into_iter()
            .map(|cwd| {
                // Only a repo with an owner: a folder's own name isn't one a pattern names.
                let repo = crate::memory::repo_of_dir_now(&crate::paths::expand(&cwd)).filter(|r| r.contains('/'));
                (cwd, repo)
            })
            .collect::<Vec<_>>()
    })
    .await
    .unwrap_or_default();
    let mut core = shared.lock();
    let before = served(&core).map(|s| s.mark()).ok();
    let now = now_ms();
    for (cwd, repo) in found {
        let r = FolderRepo { repo, at: now };
        if let Ok(v) = serde_json::to_string(&r) {
            let _ = core.store.meta_set(&format!("{FOLDER_META}{cwd}"), &v);
        }
        core.link.repos.folders.insert(cwd, r);
    }
    // Each docket's folders, kept: what it was worked in stays its.
    if let Ok(states) = core.store.states() {
        let mine: Vec<_> = states.iter().filter(|st| st.review.is_none() && core.fleet.owns(&st.id)).collect();
        for st in mine {
            let now: std::collections::BTreeSet<(String, String)> = st.folders().into_iter().map(|(h, c)| (h.to_string(), c.to_string())).collect();
            let seen = core.link.repos.dockets.get(&st.id);
            if now.is_empty() || seen.is_some_and(|s| now.is_subset(s)) {
                continue;
            }
            let mut all = seen.cloned().unwrap_or_default();
            all.extend(now);
            if let Ok(v) = serde_json::to_string(&all) {
                let _ = core.store.meta_set(&format!("{DOCKET_META}{}", st.id), &v);
            }
            core.link.repos.dockets.insert(st.id.clone(), all);
        }
    }
    if served(&core).map(|s| s.mark()).ok() != before {
        let _ = core.events.send(json!({ "type": "fleet" }));
    }
}

/// This hub's open dockets by repo, for choosing what to serve
/// (`wh fleet repos`): each repo's count and whether it's served now, and
/// how many have none known.
pub fn repos(core: &Core) -> Result<Value> {
    let served = served(core)?;
    let mut by: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut unknown = 0;
    for st in core.store.states()?.iter().filter(|st| st.is_open() && core.fleet.owns(&st.id)) {
        let repos = match &st.review {
            Some(r) => Some(vec![r.repo.clone()]),
            None => repos_of(core, st),
        };
        match repos {
            Some(rs) => {
                for r in rs {
                    let e = by.entry(r).or_default();
                    e.0 += 1;
                    e.1 += usize::from(served.has(&st.id));
                }
            }
            None => unknown += 1,
        }
    }
    let repos: Vec<Value> = by.into_iter().map(|(r, (n, s))| json!({ "repo": r, "owner": r.split_once('/').map(|(o, _)| o), "open": n, "served": s })).collect();
    Ok(json!({ "repos": repos, "unknown": unknown, "serve": core.link.serve }))
}

/// What this hub serves now, by `fleet.serve`: its own dockets only (a hub
/// never relays another's).
pub fn served(core: &Core) -> Result<Served> {
    let pats = &core.link.serve;
    let all = pats.iter().any(|p| p == "*");
    let mut dockets = HashSet::new();
    if !all && !pats.is_empty() {
        let memory: Vec<(String, String)> = core.store.meta_like("memory.docket.")?;
        for (k, d) in memory {
            let repo = k.trim_start_matches("memory.docket.");
            let on = pats.iter().any(|p| match p.strip_prefix("memory:") {
                Some("*") => true,
                Some(r) => repo_matches(r, repo),
                None => repo_matches(p, repo),
            });
            if on && core.fleet.owns(&d) {
                dockets.insert(d);
            }
        }
        for st in core.store.states()? {
            // A review's repo is its PR's; an agent's docket's, every
            // folder's it was worked in, each served. One not known yet
            // (or on another machine): not served.
            let repos = match &st.review {
                Some(rv) => Some(vec![rv.repo.clone()]),
                None => repos_of(core, &st),
            };
            if let Some(repos) = repos
                && core.fleet.owns(&st.id)
                && repos.iter().all(|r| pats.iter().any(|p| !p.starts_with("memory:") && repo_matches(p, r)))
            {
                dockets.insert(st.id.clone());
            }
        }
    }
    // Another Mac's dockets whose pen moved: what this hub wrote on one goes
    // back to its home. Few: a pen moves by hand.
    let mut penned = std::collections::HashMap::new();
    if let Some(r) = &core.link.roster {
        for st in core.store.states()? {
            if st.pen.is_some()
                && !core.fleet.owns(&st.id)
                && let Some(home) = r.home_of(&st.id).filter(|n| Some(n.node.as_str()) != core.fleet.node())
            {
                penned.insert(st.id.clone(), home.node.clone());
            }
        }
    }
    Ok(Served { all, dockets, penned, prefix: core.fleet.prefix().to_string() })
}

// ---- what you see ----

/// The fleet as `wh fleet` and the apps show it.
pub fn status(core: &Core) -> Value {
    let Some(r) = &core.link.roster else {
        return json!({ "in_fleet": false, "node": core.fleet.node(), "prefix": core.fleet.prefix(), "joining": core.link.join.as_ref().map(|j| json!({ "fingerprint": j.fingerprint })) });
    };
    let conn = core.store.conn();
    let peers: Vec<Value> = fs::peers(conn)
        .unwrap_or_default()
        .into_iter()
        .map(|p| {
            let live = core.link.live.get(&p.node).cloned().unwrap_or_default();
            json!({ "node": p.node, "url": p.url, "cursor": p.cursor, "journal_id": p.journal_id, "last_ok": p.last_ok, "failures": live.failures, "error": live.error.or(p.last_error),
                    "online": live.online, "skew_ms": live.skew_ms.or(p.skew_ms), "banner": live.banner, "incompatible": live.incompatible,
                    "hello": p.hello, "took": core.link.took.get(&p.node),
                    // Whether its hub takes answers from this Mac, and whether this one takes them from it.
                    "takes_answers": super::answer::takes_answers(core, &p.node), "answers_here": super::answer::takes_from(core, &p.node),
                    // Where its pushes go, as it last said: its asks are pushed here until it says through this Mac's origin.
                    "phone_origin": super::link::peer_phone_origin(core, &p.node),
                    // Display only: never what moves work.
                    "awake": super::presence::awake(core, &p.node), "asleep": (!super::presence::awake(core, &p.node)).then(|| super::presence::asleep_words(core, &p.node)) })
        })
        .collect();
    let nodes: Vec<Value> = r.nodes.values().map(|n| json!({ "node": n.node, "prefix": n.prefix, "since": n.since, "revoked_at": n.revoked_at })).collect();
    let keys: Vec<Value> = r.keys.iter().map(|(id, k)| json!({ "keyid": id, "node": k.node, "use": k.use_, "name": k.name, "revoked_at": k.revoked_at })).collect();
    json!({
        "in_fleet": true,
        "id": r.id,
        "name": r.name,
        "node": core.fleet.node(),
        "prefix": core.fleet.prefix(),
        "root": r.root,
        "holds_root": core.link.holds_root(),
        // Where this Mac's pushes go (`fleet.phone_origin`), and the phones it pushes to itself.
        "phone_origin": core.link.phone_origin,
        "push_subs": core.store.push_subs().map(|s| s.len()).unwrap_or(0),
        // Whether the origin passes this Mac's pushes on sealed (fleet phase 8): it says it relays and is the origin.
        "phone_relays": core.link.phone_origin.as_deref().is_some_and(|o| Some(o) != core.fleet.node() && super::web::origin_relays(core, o)),
        "root_backed_up": root_backed_up(core),
        "orderer": r.orderer,
        "log": r.seq,
        "nodes": nodes,
        // Each Mac's name to show (its computer name, as its hello said;
        // its node id when it said none): "on MacBook Pro's pen".
        "names": mac_names(core),
        "keys": keys,
        "peers": peers,
        "serve": core.link.serve,
        "answer": core.link.answer,
        "halted": fs::halted(conn).unwrap_or_default(),
        "writes": fs::writes(conn).unwrap_or_default(),
        "journal": { "id": fs::journal_id(conn).unwrap_or_default(), "head": fs::journal_head(conn).unwrap_or_default() },
    })
}

/// What needs you about the fleet: a strand that stopped, a clock that's
/// off, a peer on another build.
pub fn attention(core: &Core) -> Vec<Value> {
    if !core.link.in_fleet() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for h in fs::halted(core.store.conn()).unwrap_or_default() {
        let text = if h.theirs.starts_with(WAITS_FOR_KEY) {
            format!("{}'s strand of {} waits at #{} for a key: run wh fleet add {} again on the Mac that holds the root", h.node, h.docket, h.seq, h.node)
        } else if h.theirs.is_empty() {
            format!("{}'s strand of {} stopped at #{}: {}", h.node, h.docket, h.seq, h.why)
        } else {
            format!("{}'s strand of {} forked at #{}", h.node, h.docket, h.seq)
        };
        out.push(json!({ "docket": h.docket, "title": h.docket, "kind": "fleet-halted", "text": text, "at": h.at }));
    }
    for (node, l) in &core.link.live {
        if let Some(ms) = l.skew_ms.filter(|ms| ms.abs() > super::wire::WINDOW_MS) {
            out.push(json!({ "docket": null, "title": node, "kind": "fleet-skew", "text": format!("{node}'s clock is {}", super::wire::skew_words(ms)), "at": null }));
        }
        if let Some(b) = &l.banner {
            out.push(json!({ "docket": null, "title": node, "kind": "fleet-version", "text": b, "at": null }));
        }
        if let Some(b) = &l.log_broken {
            out.push(json!({ "docket": LOG, "title": node, "kind": "fleet-log", "text": b, "at": null }));
        }
    }
    out
}

/// What a peer's `hello` says, against this hub: a banner when its build
/// differs, and whether it can be followed at all.
pub fn compare(me: &Value, peer: &Value, node: &str) -> (Option<String>, bool) {
    let n = |v: &Value, k: &str| v[k].as_u64().unwrap_or(0);
    if n(peer, "protocol") != n(me, "protocol") {
        return (Some(format!("{node} speaks fleet protocol {}, this Mac {}: not followed until both run the same build", n(peer, "protocol"), n(me, "protocol"))), true);
    }
    // Answers between them (approve, a pick, a message typed in) are
    // refused until both speak the same live plane: said, so it's no
    // surprise. An older hub doesn't say it at all (1).
    let live = |v: &Value| v["live"].as_u64().unwrap_or(1);
    if live(peer) != live(me) {
        return (
            Some(format!(
                "{node} answers prompts across Macs in an older or newer way than this Mac (live {} here, {} there): answers between them are refused until both run the same build",
                live(me),
                live(peer)
            )),
            false,
        );
    }
    if n(peer, "fold") != n(me, "fold") {
        return (Some(format!("{node} is on fold {}, this Mac on fold {}", n(peer, "fold"), n(me, "fold"))), false);
    }
    if peer["memory"] != me["memory"] {
        return (Some(format!("{node} is on memory {}, this Mac on memory {}", peer["memory"], me["memory"])), false);
    }
    if peer["commit"] != me["commit"] {
        return (Some(format!("{node} runs build {}, this Mac {}", peer["commit"].as_str().unwrap_or("?"), me["commit"].as_str().unwrap_or("?"))), false);
    }
    (None, false)
}

/// This hub's `hello`.
pub fn hello(core: &Core) -> Result<Value> {
    let r = core.link.roster.as_ref().ok_or_else(|| anyhow!("not in a fleet"))?;
    let conn = core.store.conn();
    Ok(json!({
        "fleet": r.id,
        "node": core.fleet.node(),
        "commit": env!("WH_COMMIT"),
        "fold": crate::record::fold::VERSION,
        "memory": crate::memory::VERSION,
        "protocol": super::wire::PROTOCOL,
        "live": super::answer::LIVE,
        "pen": super::pen::PEN,
        // Its own name, for the other Mac to show: a label, never what's trusted.
        "name": core.link.computer_name,
        // Where its pushes go: the other Mac stops pushing its dockets only
        // once it says they go through the same phone's origin.
        "phone_origin": core.link.phone_origin,
        // Its app's address: the other Mac answers a browser from it
        // (fleet phase 8: one app on the phone), and only from it.
        "web": super::web::own_web(core),
        // It seals its pushes for the phone, and passes a peer's on unread.
        "relay": super::web::RELAY,
        "journal_id": fs::journal_id(conn)?,
        "journal": fs::journal_head(conn)?,
        "log": r.seq,
        "time": now_ms(),
        "served": served(core)?.mark(),
        "servers": own_servers(core)?,
        "servers_v": servers_v(core),
        // Which of Review and Build's intake it has on (phase 7).
        "controllers": super::controllers::own(core),
    }))
}

/// This hub's clock for fleet requests, Unix ms. `WH_FLEET_CLOCK_MS` moves
/// it (a test's stand-in hubs, to show what skew looks like): it's this
/// hub's own clock, nobody else's.
pub fn now_ms() -> i64 {
    static OFFSET: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    let off = *OFFSET.get_or_init(|| std::env::var("WH_FLEET_CLOCK_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0));
    (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64 + off
}

/// The hub key this hub signs its fleet requests with.
pub fn hub_key(core: &mut Core) -> Result<Key> {
    Ok(core.keys.get_or_create("hub")?.0.clone())
}

/// `wh fleet revoke NODE`: on the Mac holding the root key, write on the
/// fleet log that `node` is gone (lost, wiped, stolen). Nothing it signs
/// from now is taken in anywhere; what it signed before stands. Each
/// docket whose pen it held comes back to its home (`pen::roster_moved`).
/// A person's, never an agent's: the caller refuses agents.
pub fn revoke_node(core: &mut Core, node: &str, reason: &str) -> Result<Value> {
    let plan = revoke_plan(core, node)?;
    let reason = reason.trim();
    ensure!(!reason.is_empty() && reason.len() <= 200, "say why {node} is revoked, in at most 200 characters (--reason)");
    let s = log_append(core, "revoke", json!({ "node": node, "reason": reason }))?;
    // Each that was planned and is written here now (`pen::roster_moved`
    // took it back as the log moved).
    let back: Vec<&str> = plan["dockets"].as_array().into_iter().flatten().filter_map(Value::as_str).filter(|d| core.writable(d)).collect();
    say!("fleet: {node} revoked on the fleet log (#{}): {reason}", s.seq);
    Ok(json!({ "node": node, "seq": s.seq, "keys": plan["keys"], "pens_back": back }))
}

/// What revoking `node` would do, before anything is written: its keys
/// that stop signing, the dockets of this Mac's whose pen it holds (they
/// come back here), and its prefix, kept for it for good.
pub fn revoke_plan(core: &Core, node: &str) -> Result<Value> {
    ensure!(core.link.root.is_some(), "the fleet log is written on the Mac holding the root key: revoke {node} there");
    ensure!(Some(node) != core.fleet.node(), "a Mac can't revoke itself");
    let r = core.link.roster.as_ref().ok_or_else(|| anyhow!("this Mac isn't in a fleet"))?;
    let n = r.nodes.get(node).ok_or_else(|| anyhow!("no node {node} in the fleet"))?;
    ensure!(n.revoked_at.is_none(), "{node} is revoked already");
    let keys: Vec<Value> = r.keys.iter().filter(|(_, k)| k.node == node && k.revoked_at.is_none()).map(|(id, k)| json!({ "keyid": id, "use": k.use_, "name": k.name })).collect();
    let me = core.fleet.node().unwrap_or_default();
    let dockets: Vec<String> =
        core.store.states()?.iter().filter(|st| core.fleet.owns(&st.id) && st.pen.as_ref().is_some_and(|p| p.to == node && p.to != me)).map(|st| st.id.clone()).collect();
    Ok(json!({ "node": node, "prefix": n.prefix, "keys": keys, "dockets": dockets }))
}

/// The dockets whose pen is away, said with what brings each back: this
/// Mac's own, written on another Mac now (left, it would stay read only
/// here for good), and another Mac's, written here now (`--drop` would
/// take what this Mac wrote on it with it, the other Mac not having
/// followed it yet). A Mac the fleet log revoked holds none: its pens
/// come home.
fn pens_away(core: &Core) -> Result<Vec<String>> {
    let me = core.fleet.node().unwrap_or_default();
    let revoked = |n: &str| core.link.roster.as_ref().and_then(|r| r.nodes.get(n)).is_some_and(|x| x.revoked_at.is_some());
    let mut away = Vec::new();
    for st in core.store.states()? {
        let Some(pen) = st.pen.as_ref() else { continue };
        if core.fleet.owns(&st.id) {
            if pen.to != me && !revoked(&pen.to) {
                away.push(format!("{} is written on {} (wh pen ask {})", st.id, pen.to, st.id));
            }
        } else if pen.to == me
            && let Some(home) = core.link.peer_home(&core.fleet, &st.id)
            && !revoked(&home)
        {
            away.push(format!("{} is {home}'s, written here (wh pen give {})", st.id, st.id));
        }
    }
    Ok(away)
}

/// `wh fleet leave`: stop following every peer. With `drop`, take their
/// dockets out of this store too, whole, so it holds only its own (each
/// whole, what a peer wrote on one under its pen too) and the fleet log.
pub fn leave(core: &mut Core, drop: bool) -> Result<Value> {
    ensure!(core.link.in_fleet(), "this Mac isn't in a fleet");
    let away = pens_away(core)?;
    // Only the Mac holding the root revokes: from any other, say which.
    let revoke = if core.link.holds_root() {
        "or revoke a Mac gone for good (wh fleet revoke NODE), which brings its pens home".to_string()
    } else {
        let root = core.link.roster.as_ref().map(|r| r.orderer.clone()).unwrap_or_default();
        format!(
            "or, for a Mac gone for good, revoke it on {root}, which holds the fleet's root and brings its pens home. With {root} itself gone, this Mac goes on in the fleet alone"
        )
    };
    ensure!(away.is_empty(), "a docket's pen is away, so leaving would strand it: {}. Bring each back first, {revoke}", away.join("; "));
    let own = core.store.own().to_string();
    let mut dropped = (0, 0);
    for p in fs::peers(core.store.conn())? {
        fs::peer_remove(core.store.conn(), &p.node)?;
        if drop {
            let (e, d) = fs::drop_strands(core.store.conn_mut(), &p.node, &own)?;
            dropped = (dropped.0 + e, dropped.1 + d);
        }
    }
    core.link.live.clear();
    if drop {
        core.store.forget_parsed();
        crate::memory::rebuild(&mut core.store)?;
        refresh_foreign(core);
    }
    let _ = core.events.send(json!({ "type": "fleet" }));
    Ok(json!({ "left": true, "entries_dropped": dropped.0, "dockets_dropped": dropped.1 }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serve_patterns() {
        for ok in ["*", "memory:*", "memory:captjt/*", "memory:captjt/wheelhouse", "captjt/*", "captjt/wheelhouse"] {
            assert!(serve_pattern_ok(ok), "{ok}");
        }
        for bad in ["", "memory:", "memory", "captjt", "*/x", "memory:*/x", "captjt/../x", "captjt/x y", "memory:captjt"] {
            assert!(!serve_pattern_ok(bad), "{bad}");
        }
        assert!(repo_matches("captjt/*", "captjt/wheelhouse") && !repo_matches("captjt/*", "captjtx/w") && repo_matches("a/b", "a/b") && !repo_matches("a/b", "a/bc"));
    }

    #[test]
    fn what_is_served_has_a_mark_that_moves_with_it() {
        let a = Served { all: false, dockets: ["D-1", "D-2"].map(String::from).into(), penned: Default::default(), prefix: "D".into() };
        let b = Served { all: false, dockets: ["D-2", "D-1"].map(String::from).into(), penned: Default::default(), prefix: "D".into() };
        let c = Served { all: false, dockets: ["D-1", "D-2", "D-3"].map(String::from).into(), penned: Default::default(), prefix: "D".into() };
        let none = Served { all: false, dockets: HashSet::new(), penned: Default::default(), prefix: "D".into() };
        assert_eq!(a.mark(), b.mark());
        assert_ne!(a.mark(), c.mark());
        assert_ne!(none.mark(), a.mark());
        assert_eq!(Served { all: true, dockets: HashSet::new(), penned: Default::default(), prefix: "D".into() }.mark(), "*");
        assert!(none.has(LOG) && !none.has("D-1") && a.has("D-2"));
        // `*` is this hub's own dockets: never a workspace's, nor a peer's.
        let all = Served { all: true, dockets: HashSet::new(), penned: Default::default(), prefix: "D".into() };
        assert!(all.has("D-9") && all.has(LOG));
        for no in ["ACME-3", "ACME-0", "S-1", "DD-1", "D-0", "D-x", "F-1", ""] {
            assert!(!all.has(no), "{no}");
        }
    }

    #[test]
    fn a_peers_build_says_what_differs() {
        let me = json!({ "protocol": 1, "fold": 4, "memory": "4", "commit": "abc" });
        assert_eq!(compare(&me, &me, "studio"), (None, false));
        let (b, stop) = compare(&me, &json!({ "protocol": 1, "fold": 3, "memory": "4", "commit": "def" }), "studio");
        assert_eq!((b.as_deref(), stop), (Some("studio is on fold 3, this Mac on fold 4"), false));
        assert!(compare(&me, &json!({ "protocol": 2, "fold": 4, "memory": "4", "commit": "abc" }), "studio").1);
        assert!(compare(&me, &json!({ "protocol": 1, "fold": 4, "memory": "4", "commit": "def" }), "studio").0.unwrap().contains("build def"));
        // A peer that answers prompts the older way (it doesn't say `live`): said, still followed.
        let now = json!({ "protocol": 1, "fold": 4, "memory": "4", "commit": "abc", "live": 2 });
        let (b, stop) = compare(&now, &me, "studio");
        assert!(!stop && b.unwrap().contains("live 2 here, 1 there"));
        assert_eq!(compare(&now, &now, "studio"), (None, false));
    }
}
