//! A member's side of a workspace: the hub on each engineer's Mac.
//!
//! - It keeps a copy of the member log and of every shared docket, under
//!   the workspace's ids and in the workspace's order, and takes a new entry
//!   only if it follows the chain it has and passes the rules.
//! - It writes to a shared docket by signing an entry and putting it in the
//!   outbox; `follow` sends the outbox in order and pulls what's new. An
//!   entry is on the local copy once the workspace hub has ordered it.
//! - It keeps back what never leaves (`shared::redact`), and holds an entry
//!   that looks like a secret until its author says.
//!
//! docs/teams.md is the design.

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD as B64URL};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Digest;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use super::roster::{self, Roster, open_envelope_for_roster, open_envelope_with};
use super::shared::{self, People};
use crate::hub::{Core, Shared, Who};
use crate::record::entry::Actor;
use crate::record::{Entry, Envelope, Key, Stored, chain, hex};

/// What a member's hub keeps about its workspace (in the store's meta).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Config {
    /// The workspace hub's address: `https://ws.tail1234.ts.net`.
    pub url: String,
    pub id: String,
    pub name: String,
    pub prefix: String,
    /// This hub's member: its handle in the workspace.
    pub handle: String,
}

/// A member's hub's live view of its workspace.
pub struct Team {
    pub config: Config,
    pub roster: Roster,
    pub people: BTreeMap<String, People>,
    /// Local dockets shared, by the shared docket they went on as.
    pub aliases: BTreeMap<String, String>,
    /// Shared dockets this hub stopped following, and why: a workspace hub
    /// that changed history, or an entry that broke the rules.
    pub halted: BTreeMap<String, String>,
    /// Whether the last call to the workspace hub got through, and the
    /// last error if not.
    pub online: bool,
    pub last_error: Option<String>,
    pub cursor: u64,
    pub wake: Arc<tokio::sync::Notify>,
    /// One send or pull at a time: the follow loop and `wh team sync`
    /// never take in the same entry twice.
    pub busy: Arc<tokio::sync::Mutex<()>>,
}

impl Team {
    pub fn log_id(&self) -> String {
        format!("{}-0", self.config.prefix)
    }

    /// Whether a docket id is one of this workspace's shared dockets.
    pub fn shares(&self, docket: &str) -> bool {
        shared::docket_ok(&self.config.prefix, docket)
    }

    /// Whether a docket id is a shared docket or the member log.
    pub fn owns_id(&self, docket: &str) -> bool {
        self.shares(docket) || docket == self.log_id()
    }
}

const META: &str = "team";
const ALIASES: &str = "team_aliases";
const HALTED: &str = "team_halted";

/// Load the workspace this hub is a member of, if any, checking its copy of
/// the member log as it folds it.
pub fn load(core: &mut Core) -> Result<()> {
    let Some(c) = core.store.meta_get(META)? else { return Ok(()) };
    let config: Config = serde_json::from_str(&c).context("the team config doesn't read")?;
    core.team = Some(team_of(core, config)?);
    Ok(())
}

/// A workspace's view from this hub's store, checking its copy of the
/// member log as it folds it.
fn team_of(core: &Core, config: Config) -> Result<Team> {
    ensure!(roster::prefix_ok(&config.prefix), "the workspace's prefix {} isn't one", config.prefix);
    let log = format!("{}-0", config.prefix);
    let roster = Roster::fold(&core.store.entries(&log)?).with_context(|| format!("this hub's copy of {log} doesn't check"))?;
    let mut people = BTreeMap::new();
    for id in core.store.docket_ids()? {
        if id == log || !id.starts_with(&format!("{}-", config.prefix)) {
            continue;
        }
        let mut p = People::default();
        for s in core.store.entries(&id)? {
            p.apply(&s.entry()?);
        }
        people.insert(id, p);
    }
    let aliases = core.store.meta_get(ALIASES)?.and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default();
    let halted = core.store.meta_get(HALTED)?.and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default();
    Ok(Team {
        config,
        roster,
        people,
        aliases,
        halted,
        online: false,
        last_error: None,
        cursor: 0,
        wake: Arc::new(tokio::sync::Notify::new()),
        busy: Arc::new(tokio::sync::Mutex::new(())),
    })
}

fn save(core: &mut Core) -> Result<()> {
    let Some(t) = &core.team else { return Ok(()) };
    let (c, a, h) = (serde_json::to_string(&t.config)?, serde_json::to_string(&t.aliases)?, serde_json::to_string(&t.halted)?);
    core.store.meta_set(META, &c)?;
    core.store.meta_set(ALIASES, &a)?;
    core.store.meta_set(HALTED, &h)
}

/// The actor and key name an entry on a shared docket is written as:
/// qualified by member, so `hub@sam`, never `hub@local`.
fn actor(handle: &str, who: &Who) -> (Actor, String) {
    match who {
        Who::Hub => (Actor::new("hub", &format!("hub@{handle}")), "hub".into()),
        Who::Owner => (Actor::new("person", handle), "owner".into()),
        Who::Agent { app, block, session } => {
            (Actor::new("agent", &format!("{app}@{handle}")).with("block", block.as_str()).with("session", session.clone()), format!("agent-{app}@local"))
        }
    }
}

fn key_use(name: &str) -> &'static str {
    if name == "hub" { "hub" } else { "agent" }
}

fn sign(core: &mut Core, key_name: &str, e: &Entry) -> Result<(String, String, bool)> {
    let at = e.at.clone();
    let (envelope, keyid, pubkey, new) = {
        let (k, new) = core.keys.get_or_create(key_name)?;
        (Envelope::sign(&e.to_bytes(), k).to_string_compact(), k.keyid(), k.pubkey_base64(), new)
    };
    if new {
        core.store.put_key_with_pub(&keyid, key_name, pubkey.as_deref(), &at)?;
    }
    Ok((envelope, keyid, new))
}

fn id_of(envelope: &str) -> String {
    chain::id_string(&chain::entry_id(envelope.as_bytes()))
}

/// Make sure the workspace knows a key of this hub's before an entry signed
/// with it goes: a `key` entry, signed by the member key, goes in the
/// outbox ahead of it.
fn register_key(core: &mut Core, key_name: &str, keyid: &str) -> Result<()> {
    let t = core.team.as_ref().ok_or_else(|| anyhow!("not in a workspace"))?;
    let handle = t.config.handle.clone();
    if let Some(k) = t.roster.keys.get(keyid) {
        // Named already: by this member, or else something's wrong.
        ensure!(k.handle == handle, "this hub's key {} is in the workspace as {}'s: tell the workspace's admin", roster::short(keyid), k.handle);
        return Ok(());
    }
    if key_name == "owner" {
        return Ok(());
    }
    let log = t.log_id();
    let roster_snapshot = t.roster.clone();
    let queued = core
        .store
        .outbox()?
        .iter()
        .any(|o| o.docket == log && open_envelope_for_roster(&o.envelope, Some(&roster_snapshot)).is_ok_and(|(e, _)| e.kind == "key" && e.data["keyid"] == keyid));
    if queued {
        return Ok(());
    }
    let wid = t.config.id.clone();
    let e = key_entry(core, &log, &wid, &handle, key_name)?;
    let (env, _, _) = sign(core, "owner", &e)?;
    core.store.outbox_push(&log, &id_of(&env), &env, "queued", None)?;
    Ok(())
}

/// A `key` entry naming this hub's key `key_name`, with the key's own
/// signature to show this member holds it.
fn key_entry(core: &mut Core, log: &str, workspace: &str, handle: &str, key_name: &str) -> Result<Entry> {
    let (keyid, pubkey, proof) = {
        let k = core.keys.get_or_create(key_name)?.0;
        (k.keyid(), k.pubkey_base64(), B64.encode(k.sign(&roster::key_message(workspace, handle, &k.keyid()))))
    };
    let mut e = Entry::new(log, "key", &crate::time::now_ms(), Actor::new("person", handle));
    let mut data = json!({ "keyid": keyid, "use": key_use(key_name), "name": key_name, "proof": proof });
    if let Some(p) = pubkey {
        data["pub"] = json!(p);
    }
    e.data = data;
    Ok(e)
}

/// Whether this hub's person keeps their prompts on `docket` private (a
/// shared one): a prompt's images stay off the shared record too.
pub fn prompts_private(core: &Core, docket: &str) -> bool {
    let Some(t) = &core.team else { return false };
    t.shares(docket) && t.people.get(docket).is_some_and(|p| p.private_prompts.contains(&t.config.handle))
}

/// Write an entry on a shared docket: redact what never leaves, check it
/// against the rules as this hub knows them, sign it, and put it in the
/// outbox. Its `seq` is 0 until the workspace hub orders it.
pub fn append(core: &mut Core, docket: &str, kind: &str, who: &Who, body: Option<String>, data: Value, blobs: Vec<String>) -> Result<Stored> {
    let t = core.team.as_ref().ok_or_else(|| anyhow!("not in a workspace"))?;
    if let Some(why) = t.halted.get(docket) {
        bail!("{docket} isn't followed: {why}");
    }
    let handle = t.config.handle.clone();
    let people = t.people.get(docket).cloned().unwrap_or_default();
    let (actor, key_name) = actor(&handle, who);
    let (body, data, private) = shared::redact(kind, body, data, people.private_prompts.contains(&handle));
    if let Some(bytes) = &private {
        core.store.put_blob(&hex::encode(&sha2::Sha256::digest(bytes)), bytes, &crate::time::now_ms())?;
    }
    let mut e = Entry::new(docket, kind, &crate::time::now_ms(), actor);
    e.body = body;
    e.data = data;
    e.blobs = blobs;
    // The key it's signed with, made now if it's new.
    let (keyid, key_pub) = {
        let k = core.keys.get_or_create(&key_name)?.0;
        (k.keyid(), k.pubkey_base64())
    };
    // The rules, as this hub knows them, before anything is signed: a
    // refusal here is the caller's to see, not an outbox entry to fail later.
    {
        let t = core.team.as_ref().expect("checked above");
        let mut roster = t.roster.clone();
        if !roster.keys.contains_key(&keyid) {
            // Its `key` entry goes first; check as if it were in.
            roster.keys.insert(
                keyid.clone(),
                roster::KeyInfo { handle: handle.clone(), use_: key_use(&key_name).into(), name: key_name.clone(), since: roster.seq + 1, revoked_at: None, pubkey: key_pub },
            );
        }
        let next = core.store.entries_len(docket)? + core.store.outbox()?.iter().filter(|o| o.docket == docket).count() as i64 + 1;
        shared::check(&roster, &people, docket, next, &e, &keyid, None)?;
    }
    register_key(core, &key_name, &keyid)?;
    let (envelope, _, _) = sign(core, &key_name, &e)?;
    let id = id_of(&envelope);
    let held = shared::secret_in(e.body.as_deref(), &e.data);
    core.store.outbox_push(docket, &id, &envelope, if held.is_some() { "held" } else { "queued" }, held.as_deref().map(|w| format!("it looks like it holds {w}")).as_deref())?;
    if let Some(w) = held {
        say!("{docket}: an entry held back: it looks like it holds {w} (Send anyway or Drop)");
    }
    if let Some(t) = &core.team {
        t.wake.notify_one();
    }
    let _ = core.events.send(json!({ "type": "team" }));
    Ok(Stored { docket: docket.to_string(), node: String::new(), seq: 0, id, chain: String::new(), envelope })
}

/// Whether this hub may write `kind` on a shared docket now (an owner's
/// kinds, for a member who isn't one, can't be).
pub fn may(core: &Core, docket: &str, kind: &str) -> bool {
    let Some(t) = &core.team else { return true };
    if !t.shares(docket) {
        return true;
    }
    !matches!(kind, "intent" | "set") || t.people.get(docket).is_some_and(|p| p.owners.contains(&t.config.handle))
}

// ---- talking to the workspace hub ----

fn client() -> reqwest::Client {
    crate::crypto::http_client_builder().timeout(Duration::from_secs(45)).connect_timeout(Duration::from_secs(10)).build().expect("an HTTP client")
}

/// A signed request to this hub's workspace.
async fn call(shared: &Shared, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
    let bytes = body.map(|b| serde_json::to_vec(b).expect("json")).unwrap_or_default();
    let (url, headers) = {
        let mut core = shared.lock();
        let t = core.team.as_ref().ok_or_else(|| anyhow!("this hub isn't in a workspace: wh team join"))?;
        let (url, wid) = (t.config.url.clone(), t.config.id.clone());
        let key = core.keys.get_or_create("owner")?.0;
        (format!("{}{path}", url.trim_end_matches('/')), super::auth::sign(key, &wid, method, path, &bytes, now_ms()))
    };
    let mut req = client().request(method.parse()?, &url);
    for (k, v) in headers {
        req = req.header(k, v);
    }
    if body.is_some() {
        req = req.header("content-type", "application/json").body(bytes);
    }
    answer(req.send().await.with_context(|| format!("reaching the workspace at {url}"))?).await
}

/// A response's body, read only up to `cap` bytes: a workspace hub can't
/// make this hub hold more than that in memory.
async fn read_capped(mut resp: reqwest::Response, cap: usize) -> Result<Vec<u8>> {
    if resp.content_length().is_some_and(|n| n as usize > cap) {
        bail!("the workspace sent more than {} MB", cap >> 20);
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        out.extend_from_slice(&chunk);
        ensure!(out.len() <= cap, "the workspace sent more than {} MB", cap >> 20);
    }
    Ok(out)
}

/// The most a JSON answer from the workspace may be: a page is at most 4 MB.
const MAX_ANSWER: usize = 16 << 20;

async fn answer(resp: reqwest::Response) -> Result<Value> {
    let status = resp.status();
    let bytes = read_capped(resp, MAX_ANSWER).await?;
    let v: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    if !status.is_success() {
        let msg = v["error"].as_str().map(str::to_string).unwrap_or_else(|| v.to_string());
        return Err(Refused { status: status.as_u16(), msg }.into());
    }
    Ok(v)
}

/// The workspace hub said no (as opposed to not answering).
#[derive(Debug)]
pub struct Refused {
    pub status: u16,
    pub msg: String,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the workspace refused it: {}", self.msg)
    }
}

impl std::error::Error for Refused {}

/// An unsigned request, for before this hub is a member.
async fn call_open(url: &str, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
    let full = format!("{}{path}", url.trim_end_matches('/'));
    let mut req = client().request(method.parse()?, &full);
    if let Some(b) = body {
        req = req.json(b);
    }
    answer(req.send().await.with_context(|| format!("reaching the workspace at {full}"))?).await
}

async fn put_blob(shared: &Shared, digest_hex: &str) -> Result<()> {
    let (url, headers, bytes) = {
        let mut core = shared.lock();
        let bytes = core.store.blob(digest_hex)?.ok_or_else(|| anyhow!("this hub doesn't have the file {digest_hex}"))?;
        let t = core.team.as_ref().ok_or_else(|| anyhow!("not in a workspace"))?;
        let (url, wid) = (t.config.url.clone(), t.config.id.clone());
        let path = format!("/team/v1/blobs/{digest_hex}");
        let key = core.keys.get_or_create("owner")?.0;
        (format!("{}{path}", url.trim_end_matches('/')), super::auth::sign(key, &wid, "PUT", &path, &bytes, now_ms()), bytes)
    };
    let mut req = client().put(&url).body(bytes);
    for (k, v) in headers {
        req = req.header(k, v);
    }
    answer(req.send().await?).await.map(|_| ())
}

async fn get_blob(shared: &Shared, digest_hex: &str) -> Result<()> {
    let (url, headers) = {
        let mut core = shared.lock();
        let t = core.team.as_ref().ok_or_else(|| anyhow!("not in a workspace"))?;
        let (url, wid) = (t.config.url.clone(), t.config.id.clone());
        let path = format!("/team/v1/blobs/{digest_hex}");
        let key = core.keys.get_or_create("owner")?.0;
        (format!("{}{path}", url.trim_end_matches('/')), super::auth::sign(key, &wid, "GET", &path, b"", now_ms()))
    };
    let mut req = client().get(&url);
    for (k, v) in headers {
        req = req.header(k, v);
    }
    let resp = req.send().await?;
    ensure!(resp.status().is_success(), "the workspace doesn't have the file {digest_hex}");
    let bytes = read_capped(resp, crate::artifacts::MAX).await?;
    ensure!(hex::encode(&sha2::Sha256::digest(&bytes)) == digest_hex, "the workspace's file {digest_hex} doesn't match its hash");
    shared.lock().store.put_blob(digest_hex, &bytes, &crate::time::now_ms())
}

fn now_ms() -> i64 {
    (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

// ---- following ----

/// Send the outbox and follow the workspace, for as long as the hub runs.
pub async fn follow(shared: Shared) {
    let mut backoff = 1u64;
    loop {
        let wake = shared.lock().team.as_ref().map(|t| t.wake.clone());
        let Some(wake) = wake else {
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        };
        let pass = async {
            send(&shared).await?;
            pull(&shared, 25).await
        };
        let r = tokio::select! {
            r = pass => r,
            // Something new to send: start again, without waiting out the poll.
            _ = wake.notified() => Ok(()),
        };
        let pause = {
            let mut core = shared.lock();
            let Some(t) = core.team.as_mut() else { continue };
            match r {
                Ok(()) => {
                    if !t.online {
                        say!("workspace {}: connected", t.config.prefix);
                    }
                    t.online = true;
                    t.last_error = None;
                    backoff = 1;
                    None
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    if t.online || t.last_error.as_deref() != Some(&msg) {
                        say!("workspace {}: {msg}", t.config.prefix);
                    }
                    t.online = false;
                    t.last_error = Some(msg);
                    let wait = backoff;
                    backoff = (backoff * 2).min(30);
                    Some(wait)
                }
            }
        };
        if let Some(secs) = pause {
            tokio::time::sleep(Duration::from_secs(secs)).await;
        }
        let _ = shared.lock().events.send(json!({ "type": "team" }));
    }
}

/// Send what's queued in the outbox, in order. One the workspace refuses
/// is marked and kept for you to see; the rest go on.
pub async fn send(shared: &Shared) -> Result<()> {
    let busy = shared.lock().team.as_ref().map(|t| t.busy.clone());
    let Some(busy) = busy else { return Ok(()) };
    let _one = busy.lock().await;
    loop {
        let (next, log, pks) = {
            let core = shared.lock();
            let Some(t) = &core.team else { return Ok(()) };
            let mut pks = t.roster.pubkeys();
            if let Ok(local) = core.store.pubkey_map() {
                pks.extend(local);
            }
            (core.store.outbox()?.into_iter().find(|o| o.status == "queued"), t.log_id(), pks)
        };
        let Some(o) = next else { return Ok(()) };
        let (e, _) = open_envelope_with(&o.envelope, |k| pks.get(k).cloned())?;
        let mut missing = None;
        for b in &e.blobs {
            let h = b.strip_prefix("sha256:").unwrap_or(b);
            if !shared.lock().store.has_blob(h)? {
                missing = Some(h.to_string());
                break;
            }
            put_blob(shared, h).await?;
        }
        if let Some(h) = missing {
            // Never sendable: set aside, so the rest of the outbox goes on.
            shared.lock().store.outbox_set(o.n, "refused", Some(&format!("it names a file this hub doesn't have ({})", &h[..h.len().min(12)])))?;
            continue;
        }
        let path = if o.docket == log { "/team/v1/log".to_string() } else { format!("/team/v1/dockets/{}", o.docket) };
        match call(shared, "POST", &path, Some(&json!({ "envelope": o.envelope }))).await {
            Ok(v) => {
                let mut core = shared.lock();
                core.store.outbox_remove(o.n)?;
                // Take it in now when it's the next one; else `pull` will.
                if let Ok(s) = serde_json::from_value::<Stored>(v["stored"].clone()) {
                    let next = core.store.entries_len(&s.docket)? + 1;
                    if s.seq == next
                        && let Err(err) = admit(&mut core, &s)
                    {
                        say!("{}: {err:#}", s.docket);
                    }
                }
            }
            // The workspace refused the entry itself; a refusal of who's
            // asking (401, 403) or a slow-down (429) is tried again later.
            Err(err) if err.downcast_ref::<Refused>().is_some_and(|r| (400..500).contains(&r.status) && !matches!(r.status, 401 | 403 | 408 | 429)) => {
                let msg = err.downcast_ref::<Refused>().map(|r| r.msg.clone()).unwrap_or_default();
                say!("{}: the workspace refused an entry: {msg}", o.docket);
                shared.lock().store.outbox_set(o.n, "refused", Some(&msg))?;
            }
            Err(err) => return Err(err),
        }
    }
}

/// Take in what's new on the workspace: the member log first, then each
/// shared docket. `wait` is how long the workspace may hold the question
/// open for something new.
pub async fn pull(shared: &Shared, wait: u64) -> Result<()> {
    let cursor = shared.lock().team.as_ref().map_or(0, |t| t.cursor);
    // The long wait comes first, outside the turn: a `wh team sync` meanwhile
    // goes ahead, and this pull takes in only what's still new after it.
    let ch = call(shared, "GET", &format!("/team/v1/changes?cursor={cursor}&wait={wait}"), None).await?;
    let busy = shared.lock().team.as_ref().map(|t| t.busy.clone());
    let Some(busy) = busy else { return Ok(()) };
    let _one = busy.lock().await;
    let log = shared.lock().team.as_ref().map(Team::log_id).unwrap_or_default();
    follow_one(shared, &log, ch["log"].as_i64().unwrap_or(0)).await?;
    for (d, n) in ch["dockets"].as_object().into_iter().flatten() {
        let skip = shared.lock().team.as_ref().is_none_or(|t| t.halted.contains_key(d) || !t.shares(d));
        if skip {
            continue;
        }
        if let Err(e) = follow_one(shared, d, n.as_i64().unwrap_or(0)).await {
            if e.downcast_ref::<Refused>().is_some() || e.downcast_ref::<reqwest::Error>().is_some() {
                return Err(e);
            }
            halt(shared, d, &format!("{e:#}"));
        }
    }
    if let Some(t) = shared.lock().team.as_mut() {
        t.cursor = ch["cursor"].as_u64().unwrap_or(0);
    }
    Ok(())
}

fn halt(shared: &Shared, docket: &str, why: &str) {
    let mut core = shared.lock();
    say!("{docket}: stopped following it: {why}");
    if let Some(t) = core.team.as_mut() {
        t.halted.insert(docket.to_string(), why.to_string());
    }
    let _ = save(&mut core);
}

/// Bring one docket (or the member log) up to `remote` entries.
async fn follow_one(shared: &Shared, docket: &str, remote: i64) -> Result<()> {
    loop {
        let local = shared.lock().store.entries_len(docket)?;
        if local >= remote {
            ensure!(local == remote || remote == 0, "{docket}: this hub has {local} entries and the workspace says it has {remote}: entries were dropped");
            return Ok(());
        }
        let log = shared.lock().team.as_ref().map(Team::log_id).unwrap_or_default();
        let path = if docket == log { format!("/team/v1/log?after={local}") } else { format!("/team/v1/dockets/{docket}?after={local}") };
        let page = call(shared, "GET", &path, None).await?;
        let entries: Vec<Stored> = serde_json::from_value(page["entries"].clone()).context("the workspace's entries don't read")?;
        ensure!(!entries.is_empty(), "{docket}: the workspace said there's more and sent nothing");
        // Only what was there when it said how many: a later entry may be
        // signed by a key whose `key` entry this pull hasn't taken in yet.
        let entries: Vec<Stored> = entries.into_iter().filter(|s| s.seq <= remote).collect();
        ensure!(entries.iter().any(|s| s.seq > local), "{docket}: the workspace sent nothing new");
        // The files each entry names, off the lock, before any is taken in.
        // What fails stops the page there: the entries before it are taken
        // in all the same, as one at a time they were.
        let mut ready = entries.len();
        let mut failed = None;
        'files: for (i, s) in entries.iter().enumerate() {
            if s.docket != docket {
                (ready, failed) = (i, Some(anyhow!("the workspace sent an entry of {} for {docket}", s.docket)));
                break;
            }
            for b in s.entry().map(|e| e.blobs).unwrap_or_default() {
                let h = b.strip_prefix("sha256:").unwrap_or(&b).to_string();
                let have = shared.lock().store.has_blob(&h);
                let got = match have {
                    Ok(true) => Ok(()),
                    Ok(false) => get_blob(shared, &h).await,
                    Err(e) => Err(e),
                };
                if let Err(e) = got {
                    (ready, failed) = (i, Some(e));
                    break 'files;
                }
            }
        }
        // Each opened (its signature checked) off the lock: it needs nothing
        // of the hub's beyond a snapshot of known roster public keys. Then a
        // batch at a time, each in one hold of the lock.
        let pks = shared.lock().team.as_ref().map(|t| t.roster.pubkeys()).unwrap_or_default();
        let page = entries[..ready].to_vec();
        let mut opened = tokio::task::spawn_blocking(move || open_all(&page, &pks)).await.map_err(|e| anyhow!("opening the page stopped: {e}"))?.into_iter();
        for chunk in entries[..ready].chunks(crate::store::BATCH_MAX) {
            take_in(&mut shared.lock(), docket, chunk, opened.by_ref().take(chunk.len()).collect())?;
        }
        if let Some(e) = failed {
            return Err(e);
        }
    }
}

/// A page of `docket` from the workspace, each `opened` by `open_all`, in
/// one batch: the ones this hub has already (or that came earlier in the
/// page) are skipped when they're the same entry and refused as a fork
/// when they're not, deciding which are new in the same hold of the lock
/// as taking them in (a send may take one in between pages). As `admit`
/// one at a time: the entries before one that fails are taken in.
fn take_in(core: &mut Core, docket: &str, page: &[Stored], opened: Vec<Result<(Entry, String)>>) -> Result<()> {
    let have = core.store.entries_len(docket)?;
    let (mut fresh, mut open, mut forked): (Vec<&Stored>, _, _) = (Vec::new(), Vec::new(), None);
    for (s, o) in page.iter().zip(opened) {
        let same =
            if s.seq <= have { core.store.entries_after(docket, s.seq - 1, 1)?.first().map(|m| m.id == s.id) } else { fresh.iter().find(|f| f.seq == s.seq).map(|f| f.id == s.id) };
        match same {
            Some(true) => {}
            Some(false) => {
                forked = Some(anyhow!("#{}: the workspace now shows another entry where this hub has one: the history forked", s.seq));
                break;
            }
            None => {
                fresh.push(s);
                open.push(o);
            }
        }
    }
    let fresh: Vec<Stored> = fresh.into_iter().cloned().collect();
    admit_batch(core, &fresh, open)?;
    forked.map_or(Ok(()), Err)
}

/// Check one entry the workspace ordered and take it in: it follows the
/// chain this hub has, it's signed by a key the roster names, and it
/// passes the rules.
pub fn admit(core: &mut Core, s: &Stored) -> Result<()> {
    let t = core.team.as_mut().ok_or_else(|| anyhow!("not in a workspace"))?;
    let log = t.log_id();
    ensure!(id_of(&s.envelope) == s.id, "#{}: its bytes don't match its id: it was changed after it was ordered", s.seq);
    let (e, keyid) = open_envelope_for_roster(&s.envelope, Some(&t.roster)).map_err(|e| anyhow!("#{}: {e:#}", s.seq))?;
    if s.docket == log {
        let mut r = t.roster.clone();
        r.admit(s)?;
        core.store.insert_ordered(s, &e.kind, &e.at, &keyid, |_, _| None)?;
        let t = core.team.as_mut().expect("checked");
        t.roster = r;
        return Ok(());
    }
    ensure!(t.shares(&s.docket), "{} isn't one of this workspace's dockets", s.docket);
    // An entry is on a docket once: an old one ordered again (a revoked
    // trust, a past promotion) is refused.
    ensure!(!core.store.has_entry(&s.docket, &s.id)?, "#{}: that entry is on {} already: it was sent again", s.seq, s.docket);
    let t = core.team.as_mut().expect("checked");
    let people = t.people.get(&s.docket).cloned().unwrap_or_default();
    // Signed by a key the log names, valid when it was written: a member
    // removed since still wrote what they wrote before, and nothing after.
    shared::check(&t.roster.as_of(&e.at), &people, &s.docket, s.seq, &e, &keyid, None)?;
    let d = s.docket.clone();
    core.store.insert_ordered(s, &e.kind, &e.at, &keyid, |st, was| {
        let mut x = was.unwrap_or_else(|| crate::record::DocketState::new(&d));
        x.apply(&st.node, st.seq, &st.chain, &e);
        Some(x)
    })?;
    let t = core.team.as_mut().expect("checked");
    let now = t.people.entry(s.docket.clone()).or_default();
    now.apply(&e);
    let people = now.clone();
    let speaker = t.roster.any_key(&keyid).map(|(m, _)| m.handle.clone()).unwrap_or_default();
    let _ = core.events.send(json!({ "type": "docket", "docket": s.docket }));
    // What it means for this hub (a message, a question, an answer) is
    // worked out once it's safely in; a problem there doesn't undo it.
    if let Err(err) = on_admitted(core, s, &e, &speaker, &people) {
        say!("{} #{}: {err:#}", s.docket, s.seq);
    }
    Ok(())
}

/// `admit` for each of `page` in turn, a batch at a time
/// (`Store::insert_ordered_batch`): one transaction and one state written
/// per docket, not one each. The same checks, in the same order, with the
/// same outcome: it stops at the first entry that fails one, with the ones
/// before it taken in.
#[cfg(test)]
pub fn admit_all(core: &mut Core, page: &[Stored]) -> Result<()> {
    let pks = core.team.as_ref().map(|t| t.roster.pubkeys()).unwrap_or_default();
    let mut opened = open_all(page, &pks).into_iter();
    for chunk in page.chunks(crate::store::BATCH_MAX) {
        admit_batch(core, chunk, opened.by_ref().take(chunk.len()).collect())?;
    }
    Ok(())
}

/// `admit`'s first checks of each entry: its bytes are what its id says,
/// and it opens (a signature that verifies, an entry inside). They need
/// nothing of the hub's beyond a snapshot of known public keys, so they're
/// made off its lock. Keys introduced earlier in the same page (on `ACME-0`)
/// are tracked in `pks` so subsequent entries in that page verify too.
fn open_all(page: &[Stored], initial_pks: &BTreeMap<String, crate::crypto::PublicKey>) -> Vec<Result<(Entry, String)>> {
    let mut pks = initial_pks.clone();
    page.iter()
        .map(|s| {
            ensure!(id_of(&s.envelope) == s.id, "#{}: its bytes don't match its id: it was changed after it was ordered", s.seq);
            let (e, keyid) = open_envelope_with(&s.envelope, |k| pks.get(k).cloned()).map_err(|e| anyhow!("#{}: {e:#}", s.seq))?;
            if s.docket.ends_with("-0") {
                let added = match e.kind.as_str() {
                    "workspace" | "join" => e.data["key"].as_str().and_then(|k| crate::crypto::PublicKey::from_wire(k, e.data["pub"].as_str()).ok().map(|pk| (k.to_string(), pk))),
                    "key" => e.data["keyid"].as_str().and_then(|k| crate::crypto::PublicKey::from_wire(k, e.data["pub"].as_str()).ok().map(|pk| (k.to_string(), pk))),
                    _ => None,
                };
                if let Some((k, pk)) = added {
                    pks.insert(k, pk);
                }
            }
            Ok((e, keyid))
        })
        .collect()
}

/// What a batch keeps of each entry it took, for after it's in.
struct Admitted {
    e: Entry,
    keyid: String,
    /// The docket's people as they stood just after it (none on the member log).
    people: Option<People>,
    /// The roster just after it (an entry of the member log).
    roster: Option<Roster>,
}

/// `page`, each `opened` by `open_all`, in one batch.
fn admit_batch(core: &mut Core, page: &[Stored], opened: Vec<Result<(Entry, String)>>) -> Result<()> {
    ensure!(opened.len() == page.len(), "{} entries, {} opened", page.len(), opened.len());
    let t = core.team.as_ref().ok_or_else(|| anyhow!("not in a workspace"))?;
    let log = t.log_id();
    // An entry is on a docket once: one this hub has, or one before it in
    // the page (an old one ordered again is refused).
    let mut seen = std::collections::HashSet::new();
    let mut again = Vec::with_capacity(page.len());
    for s in page {
        again.push(!seen.insert((s.docket.as_str(), s.id.as_str())) || core.store.has_entry(&s.docket, &s.id)?);
    }
    // What the entries change, as each goes in (`fold`: a check changes
    // nothing, since the store may still refuse the entry after it), kept
    // aside until the batch is in.
    let roster = std::cell::RefCell::new(t.roster.clone());
    let people = std::cell::RefCell::new(t.people.clone());
    let mut opened = opened.into_iter();
    let mut i = 0;
    let batch = core.store.insert_ordered_batch(
        None,
        page,
        |s| {
            let k = i;
            i += 1;
            let (e, keyid) = opened.next().expect("one each")?;
            let (kind, at) = (e.kind.clone(), e.at.clone());
            if s.docket == log {
                let mut r = roster.borrow().clone();
                r.admit(s)?;
                return Ok(crate::store::Opened { kind, at, keyid: keyid.clone(), with: Admitted { e, keyid, people: None, roster: Some(r) } });
            }
            ensure!(t.shares(&s.docket), "{} isn't one of this workspace's dockets", s.docket);
            ensure!(!again[k], "#{}: that entry is on {} already: it was sent again", s.seq, s.docket);
            let mut now = people.borrow().get(&s.docket).cloned().unwrap_or_default();
            // Signed by a key the log names, valid when it was written.
            shared::check(&roster.borrow().as_of(&e.at), &now, &s.docket, s.seq, &e, &keyid, None)?;
            now.apply(&e);
            Ok(crate::store::Opened { kind, at, keyid: keyid.clone(), with: Admitted { e, keyid, people: Some(now), roster: None } })
        },
        |s, a, st| {
            if let Some(r) = &a.roster {
                *roster.borrow_mut() = r.clone();
            }
            let Some(p) = &a.people else { return false };
            people.borrow_mut().insert(s.docket.clone(), p.clone());
            st.get_or_insert_with(|| crate::record::DocketState::new(&s.docket)).apply(&s.node, s.seq, &s.chain, &a.e);
            true
        },
    )?;
    let (roster, people) = (roster.into_inner(), people.into_inner());
    let t = core.team.as_mut().expect("checked");
    t.roster = roster;
    t.people = people;
    for (s, a) in page.iter().zip(batch.taken) {
        let Some(people) = a.people else { continue };
        let speaker = core.team.as_ref().and_then(|t| t.roster.any_key(&a.keyid)).map(|(m, _)| m.handle.clone()).unwrap_or_default();
        let _ = core.events.send(json!({ "type": "docket", "docket": s.docket }));
        if let Err(err) = on_admitted(core, s, &a.e, &speaker, &people) {
            say!("{} #{}: {err:#}", s.docket, s.seq);
        }
    }
    match batch.stopped {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

// ---- joining and sharing ----

/// A workspace hub this hub can talk to: the same protocol. One from
/// before `hello` said (0.1.0) speaks protocol 1.
fn protocol_ok(hello: &Value) -> Result<()> {
    let theirs = match &hello["protocol"] {
        Value::Null => 1,
        v => v.as_u64().ok_or_else(|| anyhow!("the workspace hub's protocol doesn't read"))?,
    };
    let version = hello["version"].as_str().unwrap_or("0.1.0");
    ensure!(
        theirs == super::PROTOCOL,
        "the workspace hub runs wh {version} (team protocol {theirs}), and this wh {} speaks protocol {}: {}",
        env!("CARGO_PKG_VERSION"),
        super::PROTOCOL,
        if theirs > super::PROTOCOL { "upgrade this wh" } else { "the workspace hub needs upgrading first" }
    );
    Ok(())
}

/// What `wh team create` sends: a new workspace, made by this hub's owner.
pub async fn create(shared: &Shared, url: &str, setup: &str, name: &str, prefix: &str, handle: &str, login: Option<String>) -> Result<Value> {
    ensure!(shared.lock().team.is_none(), "this hub is in a workspace already");
    ensure!(roster::handle_ok(handle), "{handle} isn't a handle: lowercase letters, digits, - and _, starting with a letter");
    ensure!(roster::prefix_ok(prefix), "{prefix} isn't a prefix: 2 to 10 capital letters and digits, starting with a letter");
    let hello = call_open(url, "GET", "/team/v1/hello", None).await?;
    protocol_ok(&hello)?;
    ensure!(hello["workspace"] == false, "{url} has a workspace already ({})", hello["name"].as_str().unwrap_or("?"));
    let wid = hex::encode(&crate::record::keys::random32()[..16]);
    let log = format!("{prefix}-0");
    let entries = {
        let mut core = shared.lock();
        let login = login.or_else(|| core.tailnet_owner.clone());
        let (owner, owner_pub) = {
            let k = core.keys.get_or_create("owner")?.0;
            (k.keyid(), k.pubkey_base64())
        };
        let mut e = Entry::new(&log, "workspace", &crate::time::now_ms(), Actor::new("person", handle));
        let mut data = json!({ "id": wid, "name": name, "prefix": prefix, "handle": handle, "key": owner, "login": login });
        if let Some(p) = owner_pub {
            data["pub"] = json!(p);
        }
        e.data = data;
        let mut out = vec![sign(&mut core, "owner", &e)?.0];
        out.extend(key_entries(&mut core, &log, &wid, handle)?);
        out
    };
    let v = call_open(url, "POST", "/team/v1/create", Some(&json!({ "setup": setup, "entries": entries }))).await?;
    become_member(shared, Config { url: url.to_string(), id: wid, name: name.to_string(), prefix: prefix.to_string(), handle: handle.to_string() }).await?;
    Ok(v)
}

/// `key` entries for every key this hub has besides its owner's.
fn key_entries(core: &mut Core, log: &str, workspace: &str, handle: &str) -> Result<Vec<String>> {
    core.keys.get_or_create("hub")?;
    let names: Vec<String> = core.keys.iter().filter(|k| k.name != "owner").map(|k| k.name.clone()).collect();
    let mut out = Vec::new();
    for name in names {
        let e = key_entry(core, log, workspace, handle, &name)?;
        out.push(sign(core, "owner", &e)?.0);
    }
    Ok(out)
}

/// Save the config, take in the member log, and start following.
async fn become_member(shared: &Shared, config: Config) -> Result<()> {
    {
        let mut core = shared.lock();
        let t = team_of(&core, config.clone())?;
        core.team = Some(t);
    }
    // Nothing's kept until the member log checks and has this hub's member
    // in it: a workspace that answers wrongly leaves this hub as it was.
    let checked = async {
        pull(shared, 0).await?;
        let core = shared.lock();
        let t = core.team.as_ref().ok_or_else(|| anyhow!("not in a workspace"))?;
        ensure!(t.roster.id == config.id, "the workspace's member log is for another workspace");
        ensure!(t.roster.prefix == config.prefix, "the workspace's member log has another prefix");
        ensure!(t.roster.members.get(&config.handle).is_some_and(|m| m.active()), "the member log doesn't have {} in it", config.handle);
        Ok(())
    }
    .await;
    let mut core = shared.lock();
    match checked {
        Ok(()) => save(&mut core),
        Err(e) => {
            core.team = None;
            Err(e)
        }
    }
}

/// An invite code: everything `wh team join` needs, in one paste.
#[derive(Serialize, Deserialize)]
struct Code {
    /// The workspace hub's address.
    u: String,
    /// The workspace's id.
    w: String,
    /// The invite entry's id.
    i: String,
    /// The handle it's for.
    h: String,
    /// The invite key's seed, hex: never sent to anyone.
    s: String,
    /// Invite key algorithm (`"mldsa65"`; defaults to legacy `"ed25519"` when omitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    a: Option<String>,
}

/// `wh team invite`: an invite for `handle`, as a code to hand them.
pub async fn invite(shared: &Shared, handle: &str, role: &str, hours: i64) -> Result<Value> {
    ensure!(roster::handle_ok(handle), "{handle} isn't a handle");
    ensure!((1..=24 * 14).contains(&hours), "an invite lasts 1 hour to 14 days");
    let seed = crate::crypto::ZeroizingSeed::random();
    let ik = Key::from_seed_with_alg("invite", crate::crypto::Algorithm::MlDsa65, seed.as_bytes())?;
    let (envelope, url, wid) = {
        let mut core = shared.lock();
        let t = core.team.as_ref().ok_or_else(|| anyhow!("this hub isn't in a workspace"))?;
        let (log, me, url, wid) = (t.log_id(), t.config.handle.clone(), t.config.url.clone(), t.config.id.clone());
        let expires = crate::time::from_unix_ms(now_ms() + hours * 3_600_000).ok_or_else(|| anyhow!("a time out of range"))?;
        let mut e = Entry::new(&log, "invite", &crate::time::now_ms(), Actor::new("person", &me));
        let mut data = json!({ "handle": handle, "role": role, "pub": ik.keyid(), "expires": expires });
        if let Some(p) = ik.pubkey_base64() {
            data["pubkey"] = json!(p);
        }
        e.data = data;
        // Checked here first, so a refusal says why in plain words.
        let keyid = core.keys.get_or_create("owner")?.0.keyid();
        core.team.as_ref().expect("checked").roster.check(&e, &keyid, "")?;
        (sign(&mut core, "owner", &e)?.0, url, wid)
    };
    let v = call(shared, "POST", "/team/v1/log", Some(&json!({ "envelope": envelope }))).await?;
    let stored: Stored = serde_json::from_value(v["stored"].clone())?;
    {
        let mut core = shared.lock();
        if stored.seq == core.store.entries_len(&stored.docket)? + 1 {
            admit(&mut core, &stored)?;
        }
    }
    let code = Code { u: url, w: wid, i: stored.id.clone(), h: handle.to_string(), s: hex::encode(seed.as_bytes()), a: Some(ik.algorithm().as_str().to_string()) };
    Ok(json!({ "code": format!("whi1.{}", B64URL.encode(serde_json::to_vec(&code)?)), "handle": handle, "role": role, "hours": hours }))
}

/// `wh team join CODE`.
pub async fn join(shared: &Shared, code: &str, login: Option<String>, name: Option<String>) -> Result<Value> {
    ensure!(shared.lock().team.is_none(), "this hub is in a workspace already");
    let raw = code.trim().strip_prefix("whi1.").ok_or_else(|| anyhow!("that isn't an invite code (they start whi1.)"))?;
    let c: Code =
        serde_json::from_slice(&B64URL.decode(raw).map_err(|_| anyhow!("that invite code is cut off or changed"))?).map_err(|_| anyhow!("that invite code doesn't read"))?;
    let seed = hex::decode(&c.s).filter(|s| s.len() == 32).ok_or_else(|| anyhow!("that invite code's secret doesn't read"))?;
    let alg = match c.a.as_deref() {
        None => crate::crypto::Algorithm::Ed25519,
        Some(name) => crate::crypto::Algorithm::from_name(name).ok_or_else(|| anyhow!("that invite code names an unsupported algorithm {name:?}"))?,
    };
    let ik = Key::from_seed_with_alg("invite", alg, &seed)?;
    let hello = call_open(&c.u, "GET", "/team/v1/hello", None).await?;
    protocol_ok(&hello)?;
    ensure!(hello["id"].as_str() == Some(c.w.as_str()), "{} is another workspace than the invite's", c.u);
    let prefix = hello["prefix"].as_str().ok_or_else(|| anyhow!("the workspace didn't say its prefix"))?.to_string();
    ensure!(roster::prefix_ok(&prefix), "the workspace's prefix {prefix:?} isn't one");
    let log = format!("{prefix}-0");
    let entries = {
        let mut core = shared.lock();
        let login = login.or_else(|| core.tailnet_owner.clone());
        let (me, me_pub) = {
            let k = core.keys.get_or_create("owner")?.0;
            (k.keyid(), k.pubkey_base64())
        };
        let proof = B64.encode(ik.sign(&roster::join_message(&c.w, &c.i, &me)));
        let mut e = Entry::new(&log, "join", &crate::time::now_ms(), Actor::new("person", &c.h));
        let mut data = json!({ "invite": c.i, "handle": c.h, "key": me, "login": login, "name": name.unwrap_or_else(|| c.h.clone()), "proof": proof });
        if let Some(p) = me_pub {
            data["pub"] = json!(p);
        }
        e.data = data;
        let mut out = vec![sign(&mut core, "owner", &e)?.0];
        out.extend(key_entries(&mut core, &log, &c.w, &c.h)?);
        out
    };
    let v = call_open(&c.u, "POST", "/team/v1/join", Some(&json!({ "entries": entries }))).await?;
    let name = v["name"].as_str().unwrap_or("").to_string();
    become_member(shared, Config { url: c.u.clone(), id: c.w.clone(), name: name.clone(), prefix: prefix.clone(), handle: c.h.clone() }).await?;
    Ok(json!({ "workspace": name, "prefix": prefix, "handle": c.h }))
}

/// `wh team share D-12`: put a local docket on the workspace, its history
/// with it. The local docket ends at the share and stays an alias.
pub async fn share(shared: &Shared, local: &str) -> Result<Value> {
    let st = {
        let core = shared.lock();
        let t = core.team.as_ref().ok_or_else(|| anyhow!("this hub isn't in a workspace: wh team join"))?;
        ensure!(!t.owns_id(local), "{local} is shared already");
        ensure!(core.fleet.owns(local), "{local} isn't one of this hub's dockets");
        let st = core.store.state(local)?.ok_or_else(|| anyhow!("no docket {local}"))?;
        if let Some(to) = &st.shared_as {
            bail!("{local} was shared as {to}");
        }
        ensure!(!matches!(st.protocol.as_str(), "review" | "build"), "{local} is {}'s; sharing protocol dockets comes later", st.protocol);
        st
    };
    // The docket keeps no live run once it's shared. One share of it at a
    // time.
    {
        let mut core = shared.lock();
        if !core.runs.sharing.insert(local.to_string()) {
            bail!("{local} is being shared already");
        }
    }
    let _sharing = Sharing { shared: shared.clone(), docket: local.to_string() };
    // Each live run not on a tracked pane is canceled and waited for,
    // without the lock; one that won't end refuses the share, with nothing
    // made on the workspace and nothing marked lost.
    crate::control::dispatch::clear_for_share(shared, local, crate::control::dispatch::SHARE_WAIT).await.map_err(|e| anyhow!(e))?;
    // The local history stays here: it has your approvals and prompts in it,
    // unredacted. The share names it by its head, so you can show it later.
    let id = open_shared(shared, json!({ "local": local, "head": st.head, "entries": st.entries, "title": st.title, "status": st.status, "protocol": st.protocol, "intent": st.intent.as_ref().map(|i| i.body.clone()) }), vec![]).await?;
    {
        let mut core = shared.lock();
        // In this hold: everything rechecked; the canceled basic
        // runs left Unknown marked lost; anything else live refuses. (The
        // workspace has the shared docket by now: said, for its owner.)
        if let Err(e) = crate::control::dispatch::settle_for_share(&mut core, local) {
            say!("teams: {local} wasn't shared, though the workspace has {id} for it now: {e}");
            bail!(e);
        }
        // Fleet v2: each run on a pane here ends on `local`'s own record
        // first (`left`, via the share), before `local` becomes an alias;
        // its panes then move as below, with no run.
        crate::agents::end_runs_for_share(&mut core, local, &id);
        core.append(local, "set", &Who::Owner, None, json!({ "shared_as": id }))?;
        if let Some(t) = core.team.as_mut() {
            t.aliases.insert(local.to_string(), id.clone());
        }
        save(&mut core)?;
        // The intent's images: a share carries no files, so the intent is
        // written again on the shared docket, pinning them, for teammates'
        // hubs to fetch.
        if let Some(body) = st.intent.as_ref().map(|i| i.body.clone()) {
            match crate::images::intent_images(&core, &body) {
                Ok(found) if !found.digests().is_empty() => {
                    let digests = found.digests();
                    let kept = core
                        .append_with(&id, "intent", &Who::Owner, Some(body), json!({ "source": "person", "images_from": local }), digests)
                        .and_then(|_| crate::images::keep_intent(&mut core, &id, &Who::Owner, found));
                    if let Err(e) = kept {
                        say!("{id}: the intent's images didn't go with it: {e:#}");
                    }
                }
                Ok(_) => {}
                Err(e) => say!("{id}: the intent's images didn't go with it: {e:#}"),
            }
        }
        // This hub's agents on it go with it.
        let moving: Vec<String> = core.agents.by_block.iter().filter(|(_, t)| t.docket == local).map(|(b, _)| b.clone()).collect();
        for b in moving {
            if let Err(e) = crate::agents::join(&mut core, &b, &id, None) {
                say!("{id}: {b} didn't move over: {e:#}");
            }
        }
    }
    Ok(json!({ "docket": id, "from": local }))
}

/// `wh new --team`: a docket opened straight on the workspace.
pub async fn new_shared(shared: &Shared, title: &str) -> Result<Value> {
    ensure!(!title.trim().is_empty(), "a docket needs a title");
    let id = open_shared(shared, json!({ "title": title.trim(), "status": "todo", "protocol": "none" }), vec![]).await?;
    Ok(json!({ "docket": id }))
}

async fn open_shared(shared: &Shared, mut data: Value, blobs: Vec<String>) -> Result<String> {
    let v = call(shared, "POST", "/team/v1/dockets", Some(&json!({}))).await?;
    let id = v["id"].as_str().ok_or_else(|| anyhow!("the workspace didn't give a number"))?.to_string();
    let envelope = {
        let mut core = shared.lock();
        let t = core.team.as_ref().ok_or_else(|| anyhow!("not in a workspace"))?;
        ensure!(t.shares(&id), "the workspace gave {id}, which isn't one of its numbers");
        let me = t.config.handle.clone();
        data["owners"] = json!([me]);
        let mut e = Entry::new(&id, "share", &crate::time::now_ms(), Actor::new("person", &me));
        e.data = data;
        e.blobs = blobs;
        sign(&mut core, "owner", &e)?.0
    };
    let v = call(shared, "POST", &format!("/team/v1/dockets/{id}"), Some(&json!({ "envelope": envelope }))).await?;
    let s: Stored = serde_json::from_value(v["stored"].clone())?;
    let mut core = shared.lock();
    admit(&mut core, &s)?;
    Ok(id)
}

/// Write a member log entry now (a role, a removal), not through the outbox.
pub async fn log_entry(shared: &Shared, kind: &str, data: Value) -> Result<Value> {
    let envelope = {
        let mut core = shared.lock();
        let t = core.team.as_ref().ok_or_else(|| anyhow!("this hub isn't in a workspace"))?;
        let mut e = Entry::new(&t.log_id(), kind, &crate::time::now_ms(), Actor::new("person", &t.config.handle));
        e.data = data;
        let keyid = core.keys.get_or_create("owner")?.0.keyid();
        core.team.as_ref().expect("checked").roster.check(&e, &keyid, "")?;
        sign(&mut core, "owner", &e)?.0
    };
    let v = call(shared, "POST", "/team/v1/log", Some(&json!({ "envelope": envelope }))).await?;
    pull(shared, 0).await?;
    Ok(v)
}

/// What `wh team` (and the apps) show.
pub fn status(core: &Core) -> Value {
    let Some(t) = &core.team else { return json!({ "workspace": null }) };
    let outbox = core.store.outbox().unwrap_or_default();
    let members: Vec<Value> = t
        .roster
        .members
        .values()
        .map(
            |m| json!({ "handle": m.handle, "name": m.name, "role": m.role, "login": m.login, "active": m.active(), "joined_at": m.joined_at, "you": m.handle == t.config.handle }),
        )
        .collect();
    let dockets: Vec<Value> = t
        .people
        .iter()
        .map(|(d, p)| {
            let st = core.store.state(d).ok().flatten();
            json!({ "id": d, "title": st.as_ref().map(|s| s.title.clone()), "status": st.as_ref().map(|s| s.status.clone()), "owners": p.owners, "members": p.members,
                "agents": st.as_ref().map(|s| s.agents_on().map(|a| json!({ "member": a.member, "app": a.agent.app, "pane": a.agent.pane, "role": a.role })).collect::<Vec<_>>()),
                "halted": t.halted.get(d) })
        })
        .collect();
    json!({
        "workspace": { "name": t.config.name, "prefix": t.config.prefix, "url": t.config.url, "id": t.config.id, "you": t.config.handle },
        "online": t.online,
        "error": t.last_error,
        "members": members,
        "dockets": dockets,
        "aliases": t.aliases,
        "outbox": outbox.iter().map(|o| json!({ "n": o.n, "docket": o.docket, "status": o.status, "why": o.why, "at": o.created_at })).collect::<Vec<_>>(),
        "halted": t.halted,
        "log": { "entries": t.roster.seq, "head": t.roster.head },
    })
}

/// Attention items: refused and held entries, and dockets not followed.
pub fn attention(core: &Core) -> Vec<Value> {
    let Some(t) = &core.team else { return vec![] };
    let mut out = Vec::new();
    for o in core.store.outbox().unwrap_or_default() {
        match o.status.as_str() {
            "held" => out.push(json!({ "docket": o.docket, "title": o.docket, "kind": "team-held", "text": format!("Held back from the workspace: {}. wh team send {} or wh team drop {}", o.why.unwrap_or_default(), o.n, o.n), "at": o.created_at })),
            "refused" => out.push(json!({ "docket": o.docket, "title": o.docket, "kind": "team-refused", "text": format!("The workspace refused an entry: {}", o.why.unwrap_or_default()), "at": o.created_at })),
            _ => {}
        }
    }
    for (d, why) in &t.halted {
        out.push(json!({ "docket": d, "title": d, "kind": "team-halted", "text": format!("Not followed: {why}"), "at": null }));
    }
    out
}

/// `wh team follow ACME-12`: try a docket this hub stopped following again,
/// from the entry it last took in. What made it stop is refused again if
/// the workspace still serves it.
pub fn follow_again(core: &mut Core, docket: &str) -> Result<()> {
    let t = core.team.as_mut().ok_or_else(|| anyhow!("this hub isn't in a workspace"))?;
    ensure!(t.halted.remove(docket).is_some(), "{docket} is followed already");
    t.wake.notify_one();
    save(core)
}

/// `wh team send N` (a held entry goes after all) or `wh team drop N`.
pub fn release_held(core: &mut Core, n: i64, send: bool) -> Result<()> {
    let row = core.store.outbox()?.into_iter().find(|o| o.n == n).ok_or_else(|| anyhow!("nothing in the outbox numbered {n}"))?;
    ensure!(matches!(row.status.as_str(), "held" | "refused"), "#{n} is {}, not held", row.status);
    if send {
        ensure!(row.status == "held", "#{n} was refused by the workspace; it can only be dropped");
        core.store.outbox_set(n, "queued", None)?;
        if let Some(t) = &core.team {
            t.wake.notify_one();
        }
    } else {
        core.store.outbox_remove(n)?;
    }
    Ok(())
}

/// Check this hub's copy of a shared docket (or the member log): ids,
/// order, chain and signatures with the roster's keys, and the rules for
/// every entry, from the start.
pub fn verify(t: &Team, docket: &str, entries: &[Stored]) -> crate::record::verify::Report {
    let mut r = crate::record::verify::verify_with(docket, entries, |k| t.roster.pubkey_of(k));
    if docket == t.log_id() {
        if let Err(e) = Roster::fold(entries) {
            r.problems.push(format!("{e:#}"));
        }
    } else {
        let mut people = People::default();
        let mut seen = std::collections::BTreeSet::new();
        for s in entries {
            let Ok((e, keyid)) = open_envelope_for_roster(&s.envelope, Some(&t.roster)) else { continue };
            if !seen.insert(s.id.clone()) {
                r.problems.push(format!("#{}: the same entry as an earlier one: it was sent again", s.seq));
            }
            // Checked with the roster as it stood when it was written: a
            // member removed since wrote this while they were in.
            if let Err(err) = shared::check(&t.roster.as_of(&e.at), &people, docket, s.seq, &e, &keyid, None) {
                r.problems.push(format!("#{}: {err:#}", s.seq));
            }
            people.apply(&e);
        }
    }
    if let Some(why) = t.halted.get(docket) {
        r.problems.push(format!("not followed: {why}"));
    }
    r.ok = r.problems.is_empty();
    r
}

// ---- messages across hubs ----

/// A pane on a teammate's Mac, as a message's block names it here:
/// `team:sam:block:sam-1` is Sam's `block:sam-1`. The block is empty for
/// a person (Sam, in a shell).
pub fn remote_block(b: &str) -> Option<(String, String)> {
    let rest = b.strip_prefix("team:")?;
    let (member, block) = rest.split_once(':')?;
    Some((member.to_string(), block.to_string()))
}

const GATES: &str = "team_gates";

fn gates(core: &Core) -> BTreeMap<String, i64> {
    core.store.meta_get(GATES).ok().flatten().and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default()
}

fn save_gates(core: &mut Core, g: &BTreeMap<String, i64>) -> Result<()> {
    core.store.meta_set(GATES, &serde_json::to_string(g)?)
}

/// What a teammate's entry means for this hub, once it's in: a message for
/// one of its agents, a question for its person, or an answer to one.
/// Nothing here goes back on the record: a gate is this hub's own ask.
/// `people`: the docket's as they stood just after the entry.
fn on_admitted(core: &mut Core, s: &Stored, e: &Entry, speaker: &str, people: &People) -> Result<()> {
    let Some(t) = &core.team else { return Ok(()) };
    let me = t.config.handle.clone();
    if speaker == me || !matches!(e.kind.as_str(), "note" | "question" | "decision") || e.data.get("message").is_none() {
        return Ok(());
    }
    let d = &e.data;
    let person = e.actor.typ == "person";
    let from_addr = if person { speaker.to_string() } else { format!("{speaker}/{}", d["from"].as_str().unwrap_or("agent")) };
    let from_block = format!("team:{speaker}:{}", crate::record::fold::block_of(e).unwrap_or(""));
    let subject = d["subject"].as_str().map(str::to_string);
    let options: Vec<String> = d["options"].as_array().into_iter().flatten().filter_map(|o| o.as_str().map(str::to_string)).collect();
    let body = e.body.clone().unwrap_or_default();

    // An answer to a question this hub has open: the first one stands. Only
    // from a person who may answer on this docket: an owner, or anyone on
    // it when the owners said members answer. Never an agent's.
    if let Some(x) = d["answers"].as_str() {
        let may = person && (people.owners.contains(speaker) || (people.answer == "members" && people.on(speaker)));
        // Or the asking agent's own person, answering on their Mac: this
        // hub's copy of their agent's question is withdrawn.
        let own_asker = |q: &crate::store::Message| person && q.from_block.as_deref().and_then(remote_block).is_some_and(|(m, _)| m == speaker);
        let open: Vec<crate::store::Message> = core
            .store
            .messages_where("entry = ?1 AND docket = ?2 AND to_addr = 'me' AND status = 'open'", rusqlite::params![x, s.docket])?
            .into_iter()
            .filter(|q| may || own_asker(q))
            .collect();
        if !open.is_empty() {
            for q in open {
                core.store.set_message_status(q.id, "answered", Some(&format!("answered by {speaker}")))?;
                // This hub's own agent asked: the answer goes to it.
                if let Some(b) = q.from_block.as_deref().filter(|b| remote_block(b).is_none()) {
                    let mut m = crate::store::Message {
                        from_addr: speaker.to_string(),
                        from_block: Some(from_block.clone()),
                        to_addr: q.from_addr.clone(),
                        to_block: Some(b.to_string()),
                        subject: q.subject.as_ref().map(|s| format!("Re: {}", s.trim_start_matches("Re: "))),
                        body: body.clone(),
                        reply_to: Some(q.id),
                        choice: d["choice"].as_str().map(str::to_string),
                        status: "queued".into(),
                        created_at: crate::time::now_ms(),
                        docket: Some(s.docket.clone()),
                        seq: Some(s.seq),
                        entry: Some(s.id.clone()),
                        ..Default::default()
                    };
                    m.id = core.store.insert_message(&m)?;
                }
            }
            let _ = core.events.send(json!({ "type": "message" }));
            return Ok(());
        }
    }

    // A message for this hub's agents on the docket.
    let targets: Vec<String> =
        d["team_to"].as_array().into_iter().flatten().filter(|r| r["member"] == me.as_str()).filter_map(|r| r["block"].as_str().map(str::to_string)).collect();
    if !targets.is_empty() {
        let trusted = people.trust.contains(&(me.clone(), speaker.to_string()));
        for b in targets {
            // Only to an agent of this hub's still on the docket.
            let here = core.agents.by_block.get(&b).is_some_and(|x| x.docket == s.docket);
            let Some(p) = core.mirror.panes.get(&b).filter(|_| here).cloned() else { continue };
            let mut m = crate::store::Message {
                from_addr: from_addr.clone(),
                from_block: Some(from_block.clone()),
                to_addr: crate::messages::addr_of(core, &p),
                to_block: Some(b.clone()),
                subject: subject.clone(),
                body: body.clone(),
                options: options.clone(),
                choice: d["choice"].as_str().map(str::to_string),
                status: if trusted { "queued".into() } else { "waiting".into() },
                created_at: crate::time::now_ms(),
                docket: Some(s.docket.clone()),
                seq: Some(s.seq),
                entry: Some(s.id.clone()),
                ..Default::default()
            };
            m.id = core.store.insert_message(&m)?;
            if !trusted {
                gate(core, &m, speaker)?;
            }
        }
        let _ = core.events.send(json!({ "type": "message" }));
        return Ok(());
    }

    // A teammate's agent asking its people: here too when this hub's person
    // is an owner (or anyone on it may answer).
    if !person && d["to"] == "me" && d.get("replies_to").is_none() {
        let answers = people.owners.contains(&me) || (people.answer == "members" && people.on(&me));
        if answers {
            let mut m = crate::store::Message {
                from_addr,
                from_block: Some(from_block),
                to_addr: crate::messages::ME.into(),
                subject,
                body,
                options,
                status: "open".into(),
                created_at: crate::time::now_ms(),
                docket: Some(s.docket.clone()),
                seq: Some(s.seq),
                entry: Some(s.id.clone()),
                ..Default::default()
            };
            m.id = core.store.insert_message(&m)?;
            let _ = core.events.send(json!({ "type": "message", "id": m.id, "to": crate::messages::ME }));
        }
    }
    Ok(())
}

/// Ask this hub's person whether a teammate's message goes in. The ask is
/// theirs alone: it's in their Inbox, never on the shared record.
fn gate(core: &mut Core, held: &crate::store::Message, speaker: &str) -> Result<()> {
    let preview: String = held.body.chars().take(600).collect();
    let mut m = crate::store::Message {
        from_addr: crate::messages::HUB.into(),
        to_addr: crate::messages::ME.into(),
        subject: Some(format!("{speaker}'s agent wants to message {}", held.to_addr)),
        body: format!("From {} on {}:\n\n{preview}", held.from_addr, held.docket.as_deref().unwrap_or("?")),
        options: vec!["Deliver".into(), "Drop".into(), format!("Let {speaker}'s agents through")],
        status: "open".into(),
        created_at: crate::time::now_ms(),
        docket: held.docket.clone(),
        ..Default::default()
    };
    m.id = core.store.insert_message(&m)?;
    let mut g = gates(core);
    g.insert(m.id.to_string(), held.id);
    save_gates(core, &g)?;
    let _ = core.events.send(json!({ "type": "message", "id": m.id, "to": crate::messages::ME }));
    Ok(())
}

/// Your answer to a gate: the held message goes in, is dropped, or goes in
/// with every later one from that teammate's agents on that docket.
pub fn gate_answered(core: &mut Core, ask: i64, choice: Option<&str>) -> Result<()> {
    let mut g = gates(core);
    let Some(held) = g.get(&ask.to_string()).copied() else { return Ok(()) };
    let Some(choice) = choice else { return Ok(()) };
    let m = core.store.message(held)?.ok_or_else(|| anyhow!("the held message #{held} is gone"))?;
    let speaker = m.from_block.as_deref().and_then(remote_block).map(|(s, _)| s).unwrap_or_default();
    match choice {
        "Deliver" => core.store.set_message_status(held, "queued", None)?,
        "Drop" => core.store.set_message_status(held, "dropped", Some("you dropped it"))?,
        c if c.starts_with("Let ") => {
            let d = m.docket.clone().ok_or_else(|| anyhow!("the held message has no docket"))?;
            core.append(&d, "trust", &Who::Owner, None, json!({ "teammate": speaker, "on": true }))?;
            if let Some(t) = core.team.as_mut() {
                let me = t.config.handle.clone();
                t.people.entry(d.clone()).or_default().trust.insert((me, speaker.clone()));
            }
            // Everything else of theirs waiting on this docket goes in too.
            let pending: Vec<i64> = core
                .store
                .messages_where("status = 'waiting' AND docket = ?1", rusqlite::params![d])?
                .into_iter()
                .filter(|w| w.from_block.as_deref().and_then(remote_block).is_some_and(|(s, _)| s == speaker))
                .map(|w| w.id)
                .collect();
            for id in pending {
                core.store.set_message_status(id, "queued", None)?;
            }
            for (a, h) in g.clone() {
                if core.store.message(h)?.is_some_and(|x| x.status == "queued") {
                    g.remove(&a);
                    let _ = core.store.set_message_status(a.parse().unwrap_or(0), "answered", None);
                }
            }
        }
        _ => return Ok(()),
    }
    g.remove(&ask.to_string());
    save_gates(core, &g)?;
    core.live_changed();
    Ok(())
}

/// The share under way for a docket: another one of it is refused
/// until this one ends, however it ends.
struct Sharing {
    shared: Shared,
    docket: String,
}

impl Drop for Sharing {
    fn drop(&mut self) {
        self.shared.lock().runs.sharing.remove(&self.docket);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::team::roster::tests::{Log, T0, create, entry, invite_and_join, key_entry};

    /// A member's hub (Jordan's) in the workspace `log` folds.
    fn member(log: &Log) -> Core {
        let mut core = crate::hub::test_core();
        core.team = Some(Team {
            config: Config { url: "https://ws.example.ts.net".into(), id: log.roster.id.clone(), name: "Acme".into(), prefix: "ACME".into(), handle: "jordan".into() },
            roster: Roster::default(),
            people: BTreeMap::new(),
            aliases: BTreeMap::new(),
            halted: BTreeMap::new(),
            online: false,
            last_error: None,
            cursor: 0,
            wake: Default::default(),
            busy: Default::default(),
        });
        core
    }

    /// A shared docket as the workspace ordered it: shared by Jordan, Sam
    /// added, notes and messages from both, a title and an intent.
    fn docket(jordan: &Key, sam: &Key, sams_hub: &Key) -> Vec<Stored> {
        let mut out: Vec<Stored> = Vec::new();
        let mut push = |e: Entry, key: &Key| {
            let env = Envelope::sign(&e.to_bytes(), key).to_string_compact();
            let id = chain::entry_id(env.as_bytes());
            let prev = out.last().map(|s| chain::parse_chain(&s.chain).unwrap()).unwrap_or(chain::GENESIS);
            out.push(Stored {
                docket: "ACME-1".into(),
                node: String::new(),
                seq: out.len() as i64 + 1,
                id: chain::id_string(&id),
                chain: hex::encode(&chain::next(&prev, &id)),
                envelope: env,
            });
        };
        let d = |kind: &str, who: &str, data: Value| entry("ACME-1", kind, who, data);
        push(d("share", "jordan", json!({ "title": "Retry webhooks", "owners": ["jordan"], "protocol": "none", "status": "todo" })), jordan);
        push(d("people", "jordan", json!({ "handle": "sam", "action": "add", "role": "member" })), jordan);
        for i in 0..30 {
            let (who, key) = if i % 3 == 0 { ("sam", sam) } else { ("jordan", jordan) };
            let mut e = d("note", who, json!({}));
            e.body = Some(format!("note {i}"));
            push(e, key);
        }
        // Sam's agent asks its people: Jordan, an owner, is one.
        let mut q = Entry::new("ACME-1", "note", T0, Actor::new("agent", "codex@sam"));
        q.data = json!({ "message": true, "to": "me", "subject": "Which queue?", "from": "codex" });
        q.body = Some("SQS or Redis?".into());
        push(q, sams_hub);
        push(d("set", "jordan", json!({ "title": "Retry failed webhooks" })), jordan);
        let mut i = d("intent", "jordan", json!({}));
        i.body = Some("Retries cap at 3.".into());
        push(i, jordan);
        out
    }

    /// What a member's hub holds of the workspace: its store's entries and
    /// states, the roster and people it folded, and its messages.
    /// Entries with signers, states, the roster, people, and how many messages.
    type Holds = (Vec<(Stored, String)>, Vec<Option<crate::record::DocketState>>, Roster, BTreeMap<String, People>, usize);

    fn holds(core: &Core) -> Holds {
        let t = core.team.as_ref().unwrap();
        let mut entries = Vec::new();
        for d in ["ACME-0", "ACME-1"] {
            for s in core.store.entries(d).unwrap() {
                let kid = s.keyid().unwrap_or_default();
                entries.push((s, kid));
            }
        }
        let states = ["ACME-0", "ACME-1"].iter().map(|d| core.store.state(d).unwrap()).collect();
        (entries, states, t.roster.clone(), t.people.clone(), core.store.messages_where("1 = 1", []).unwrap().len())
    }

    fn summary(h: &Holds) -> String {
        let ids: Vec<String> = h.0.iter().map(|(s, k)| format!("{}#{} {} {k}", s.docket, s.seq, s.id)).collect();
        format!("{ids:?} {:?} {:?} {:?} {}", h.1, h.2, h.3, h.4)
    }

    /// Taking in a page in one batch leaves the member's hub exactly as
    /// taking it in one entry at a time does: the record, the states, the
    /// roster, who's on the docket, and the messages it raised. And a bad
    /// entry mid-page stops both at the same place.
    #[test]
    fn a_page_taken_in_as_a_batch_is_what_one_at_a_time_takes_in() {
        let (jordan, sam, eve) = (Key::generate("jordan"), Key::generate("sam"), Key::generate("eve"));
        let mut log = create(&jordan);
        invite_and_join(&mut log, ("jordan", &jordan), "sam", "member", &sam).unwrap();
        let sams_hub = Key::generate("sam-hub");
        let ke = key_entry(&log, "sam", &sams_hub, "hub", "Sam's Mac");
        log.push(ke, &sam).unwrap();
        let page = docket(&jordan, &sam, &sams_hub);

        let mut one = member(&log);
        for s in log.entries.iter().chain(&page) {
            admit(&mut one, s).unwrap();
        }
        let mut batch = member(&log);
        admit_all(&mut batch, &log.entries).unwrap();
        admit_all(&mut batch, &page).unwrap();
        let (a, b) = (holds(&one), holds(&batch));
        assert_eq!(summary(&b), summary(&a));
        assert_eq!(b.4, 1, "Sam's agent's question reached Jordan");
        // The log and the docket in one page: the same again.
        let mut mixed = member(&log);
        admit_all(&mut mixed, &log.entries.iter().chain(&page).cloned().collect::<Vec<_>>()).unwrap();
        assert_eq!(summary(&holds(&mixed)), summary(&a));

        // A bad entry, first in the page or mid-page: both stop at it, say
        // the same, and hold the same (no trace of a docket refused at its
        // first entry, either).
        let signed_by = |k: usize, key: &Key| {
            let mut bad = page.clone();
            let mut e = page[k].entry().unwrap();
            e.at = T0.into();
            let env = Envelope::sign(&e.to_bytes(), key).to_string_compact();
            let id = chain::entry_id(env.as_bytes());
            let prev = if k == 0 { chain::GENESIS } else { chain::parse_chain(&page[k - 1].chain).unwrap() };
            bad[k] = Stored { envelope: env, id: chain::id_string(&id), chain: hex::encode(&chain::next(&prev, &id)), ..page[k].clone() };
            bad
        };
        let tampered = |k: usize| {
            let mut bad = page.clone();
            bad[k].envelope = bad[k].envelope.replacen('{', "{ ", 1);
            bad
        };
        let gap = |k: usize| {
            let mut bad = page.clone();
            bad[k].seq += 1;
            bad
        };
        let cases: Vec<(&str, usize, Vec<Stored>, &str)> = vec![
            ("a key no member holds, mid-page", 12, signed_by(12, &eve), "isn't an active member's"),
            ("a key no member holds, first", 0, signed_by(0, &eve), "isn't an active member's"),
            ("changed bytes", 12, tampered(12), "it was changed after it was ordered"),
            ("changed bytes, first", 0, tampered(0), "it was changed after it was ordered"),
            ("a gap", 12, gap(12), "doesn't follow"),
        ];
        for (what, k, bad, says) in cases {
            let mut one = member(&log);
            admit_all(&mut one, &log.entries).unwrap();
            let mut said = None;
            for s in &bad {
                if let Err(e) = admit(&mut one, s) {
                    said = Some(format!("{e:#}"));
                    break;
                }
            }
            let mut batch = member(&log);
            admit_all(&mut batch, &log.entries).unwrap();
            let err = format!("{:#}", admit_all(&mut batch, &bad).unwrap_err());
            assert_eq!(Some(err.clone()), said, "{what}: the same refusal");
            assert!(err.contains(says), "{what}: {err}");
            assert_eq!(summary(&holds(&batch)), summary(&holds(&one)), "{what}");
            assert_eq!(batch.store.entries_len("ACME-1").unwrap(), k as i64, "{what}");
            if k == 0 {
                assert!(!batch.team.as_ref().unwrap().people.contains_key("ACME-1"), "{what}: nobody's on a docket it never took in");
            }
        }

        // The same entry sent again later in the page is refused, as one at a time.
        let mut again = page[..5].to_vec();
        again.push(Stored { seq: 6, ..page[4].clone() });
        let mut batch = member(&log);
        admit_all(&mut batch, &log.entries).unwrap();
        assert!(admit_all(&mut batch, &again).is_err());
        assert_eq!(batch.store.entries_len("ACME-1").unwrap(), 5);
    }

    /// Following a docket, a page that repeats an entry this hub has (or
    /// one earlier in the page) skips it, as one at a time did; one that
    /// shows another entry in its place is a fork, refused after the
    /// entries before it are in.
    #[test]
    fn a_followed_page_skips_what_this_hub_has_and_refuses_a_fork() {
        let (jordan, sam) = (Key::generate("jordan"), Key::generate("sam"));
        let mut log = create(&jordan);
        invite_and_join(&mut log, ("jordan", &jordan), "sam", "member", &sam).unwrap();
        let sams_hub = Key::generate("sam-hub");
        let ke = key_entry(&log, "sam", &sams_hub, "hub", "Sam's Mac");
        log.push(ke, &sam).unwrap();
        let page = docket(&jordan, &sam, &sams_hub);
        let mut whole = member(&log);
        admit_all(&mut whole, &log.entries).unwrap();
        admit_all(&mut whole, &page).unwrap();

        let mut core = member(&log);
        admit_all(&mut core, &log.entries).unwrap();
        admit_all(&mut core, &page[..10]).unwrap();
        // From #6: #6-#10 it has, #14 twice, then the rest.
        let mut repeats: Vec<Stored> = page[5..14].to_vec();
        repeats.push(page[13].clone());
        repeats.extend_from_slice(&page[14..]);
        let pks = core.team.as_ref().unwrap().roster.pubkeys();
        take_in(&mut core, "ACME-1", &repeats, open_all(&repeats, &pks)).unwrap();
        assert_eq!(summary(&holds(&core)), summary(&holds(&whole)));

        // Another entry where this hub has #8, after #6-#7 (which it has)
        // and before new ones: refused as a fork, nothing after it taken.
        let mut core = member(&log);
        admit_all(&mut core, &log.entries).unwrap();
        admit_all(&mut core, &page[..10]).unwrap();
        let mut forked = page[5..].to_vec();
        forked[2] = Stored { id: page[20].id.clone(), ..forked[2].clone() };
        let pks = core.team.as_ref().unwrap().roster.pubkeys();
        let err = format!("{:#}", take_in(&mut core, "ACME-1", &forked, open_all(&forked, &pks)).unwrap_err());
        assert!(err.contains("#8") && err.contains("forked"), "{err}");
        assert_eq!(core.store.entries_len("ACME-1").unwrap(), 10);
        // In the page itself: #12 twice, the second another entry.
        let mut core = member(&log);
        admit_all(&mut core, &log.entries).unwrap();
        let mut forked = page[..12].to_vec();
        forked.push(Stored { id: page[20].id.clone(), ..page[11].clone() });
        forked.extend_from_slice(&page[12..]);
        let pks = core.team.as_ref().unwrap().roster.pubkeys();
        let err = format!("{:#}", take_in(&mut core, "ACME-1", &forked, open_all(&forked, &pks)).unwrap_err());
        assert!(err.contains("#12") && err.contains("forked"), "{err}");
        assert_eq!(core.store.entries_len("ACME-1").unwrap(), 12, "the ones before it are in");
    }

    #[test]
    fn a_workspace_hub_on_another_protocol_is_refused_with_who_upgrades() {
        assert!(protocol_ok(&json!({ "workspace": true, "protocol": super::super::PROTOCOL, "version": "0.2.0" })).is_ok());
        // From before hello said: protocol 1.
        assert!(protocol_ok(&json!({ "workspace": false })).is_ok());
        let newer = protocol_ok(&json!({ "protocol": super::super::PROTOCOL + 1, "version": "9.0.0" })).unwrap_err().to_string();
        assert!(newer.contains("wh 9.0.0") && newer.contains("upgrade this wh"), "{newer}");
        let older = protocol_ok(&json!({ "protocol": 0, "version": "0.0.1" })).unwrap_err().to_string();
        assert!(older.contains("workspace hub needs upgrading first"), "{older}");
        assert!(protocol_ok(&json!({ "protocol": "one" })).is_err());
        assert!(protocol_ok(&json!({ "protocol": -1 })).is_err());
    }
}
