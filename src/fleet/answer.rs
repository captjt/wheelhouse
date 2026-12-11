//! Answers from the other Mac (docs/fleet.md, "Answering from the other
//! Mac").
//!
//! A hub serves its peers the agents on the dockets it serves them, live:
//! what each is doing, and the prompt it waits on (`/fleet/v1/agents`, a
//! long poll that answers as soon as they change). The peer shows them with
//! those dockets, in its Inbox and its notifications.
//!
//! A peer that `fleet.answer` names may also answer those prompts and type
//! into those panes (`/fleet/v1/answer`): this hub runs the same guards as
//! for an answer from its own app (the prompt unchanged since it was seen,
//! nothing hidden in it, one answer per pane, a served docket), and writes
//! each answer on the docket's record itself, naming the Mac it came from
//! and who on it sent it. Never as you: a peer gets nothing signed by this
//! Mac's owner key. A request is taken once (`fleet_seen`). Any other peer
//! is refused here, and its own hub refuses first, saying how to opt in.
//!
//! The asking side never queues: the other Mac asleep is a plain 503, and
//! an answer whose fate it can't know (no reply in time) says so.

use anyhow::Result;
use axum::http::StatusCode;
use serde_json::{Value, json};
use sha2::Digest;
use std::time::Duration;

use super::link;
use crate::agents::Live;
use crate::hub::{Core, Shared};

/// How long an `agents` call may wait for a change.
pub const WAIT_SECS: u64 = 25;
/// The most agents one peer's answer may list.
const MAX_AGENTS: usize = 256;
/// The longest prompt kept from a peer: longer, it's shown cut, never
/// answered from here.
const MAX_MSG: usize = 64 << 10;
/// The most a peer's answer about its agents may be.
const MAX_FEED: usize = 4 << 20;
/// The most a peer's answer to an action may be (a pane's screen).
const MAX_REPLY: usize = 4 << 20;
/// The most an answer this hub takes from a peer may be.
pub const MAX_ASK: usize = 64 << 10;
/// The actions a peer may take on this Mac's agents through
/// `/fleet/v1/answer`, and the reads that go with them (a question's
/// options, the pane's screen). Approve and deny go to `/fleet/v1/approve`.
pub const ACTIONS: &[&str] = &["picker", "pick", "send", "screen", "reply"];

/// The live plane's version, in `hello` (`live`): 2 has `/fleet/v1/approve`
/// and a nonce and expiry on every answer that acts. A hub sends answers
/// only to a peer that says it speaks this one.
pub const LIVE: u64 = 2;

/// The longest an answer from another Mac stays good: from when its hub
/// sent it, and by the clock of the hub that takes it (Spec: "Approving
/// across Macs").
pub const EXPIRES_MS: i64 = 30_000;

/// A fresh mark for one answer: 16 random bytes, in hex.
pub fn new_nonce() -> String {
    let seed = ed25519_compact::Seed::generate();
    crate::record::hex::encode(&seed[..16])
}

/// Whether a nonce is one this hub reads: 32 lowercase hex digits.
pub fn nonce_ok(n: &str) -> bool {
    n.len() == 32 && n.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether an answer sent at `sent` (the sending hub's `x-wh-time`) that
/// expires at `expires` may still go in at `now`, by this hub's clock:
/// it expires within [`EXPIRES_MS`] of its sending, hasn't, and wasn't
/// sent by a clock so far ahead of this one that it would stay good longer.
/// `Err` says why not, for the Mac that sent it.
pub fn fresh(me: &str, sent: i64, expires: i64, now: i64) -> std::result::Result<(), String> {
    // Every difference saturates: the numbers are a peer's.
    let span = expires.saturating_sub(sent);
    if span <= 0 || span > EXPIRES_MS {
        return Err(format!("an answer must expire within {} s of its sending: nothing was sent", EXPIRES_MS / 1000));
    }
    let off = sent.saturating_sub(now);
    if now > expires {
        let late = now.saturating_sub(expires) / 1000;
        // Well past what a slow network explains: the clocks, most likely.
        let clock = if off.saturating_abs() > 2 * EXPIRES_MS { format!(" The two Macs' clocks differ: the sender's is {}.", clock_words(off, me)) } else { String::new() };
        return Err(format!("The answer expired {late} s before {me} got it, so it wasn't taken: nothing was sent. Answer again if the prompt still waits.{clock}"));
    }
    if off > EXPIRES_MS {
        return Err(format!(
            "The sender's clock is {}, so this answer could stay good too long: nothing was sent. Set the Macs' clocks right, or answer it on {me}.",
            clock_words(off, me)
        ));
    }
    Ok(())
}

/// When a fresh answer stops being good here: when it says, and never
/// more than 30 s after this hub took it, whatever the sender's clock.
pub fn good_until(expires: i64, now: i64) -> i64 {
    expires.min(now.saturating_add(EXPIRES_MS))
}

/// How far a sender's clock is from `me`'s: `59 s ahead of studio's`.
fn clock_words(off: i64, me: &str) -> String {
    let w = super::wire::skew_words(off);
    match w.strip_suffix(" ahead") {
        Some(n) => format!("{n} ahead of {me}'s"),
        None => format!("{} behind {me}'s", w.trim_end_matches(" behind")),
    }
}

/// What an agent acts on instead of reading, at the start of what's typed
/// at its prompt: `!` runs a shell command (Claude Code, Codex, Antigravity,
/// Pi), `/` one of its own commands (all four), `#` writes to its memory
/// (Claude Code). None of it comes from another Mac. `@` only names a file
/// for the agent to read, which it could anyway.
pub const COMMAND_STARTS: [char; 3] = ['!', '/', '#'];

/// Why a message from another Mac isn't typed in: it starts as a command.
pub fn a_command(text: &str) -> Option<String> {
    let t = text.trim_start();
    if t.starts_with(COMMAND_STARTS) {
        return Some("A message from another Mac can't start with !, / or #: the agent would run it as a command, or keep it as its memory. Nothing was sent.".to_string());
    }
    // Nor pass for one of this Mac's own messages to its agents.
    (t.starts_with("[wheelhouse]") || t.starts_with("[rex-inbox]"))
        .then(|| "A message from another Mac can't start as one of this Mac's own messages to its agents. Nothing was sent.".to_string())
}

/// The dockets whose agents a peer may see and answer: this Mac's own that
/// it serves, but never a memory docket. Serving memory (the default)
/// serves its record, not an agent that joined it.
pub struct AgentsServed {
    served: link::Served,
    memory: std::collections::HashSet<String>,
}

impl AgentsServed {
    pub fn now(core: &Core) -> Result<AgentsServed> {
        let memory = core.store.meta_like("memory.docket.")?.into_iter().map(|(_, d)| d).collect();
        Ok(AgentsServed { served: link::served(core)?, memory })
    }

    /// Its own that it serves, or a peer's whose pen it holds (so the
    /// peer sees and answers the agents now working it): only a docket
    /// this hub writes now.
    pub fn has(&self, core: &Core, docket: &str) -> bool {
        ((core.fleet.owns(docket) && self.served.has(docket)) || self.served.penned(docket)) && core.writable(docket) && !self.memory.contains(docket)
    }
}

/// Who an answer came from: a peer's hub, and who on it says they sent it.
#[derive(Clone, Debug)]
pub struct Via {
    pub node: String,
    /// `{type: person}`, or `{type: agent, app}`: the peer's word, kept as
    /// said, never taken as an actor here.
    pub by: Value,
    /// When it stops being good, by this hub's clock (Unix ms): checked
    /// again right before a key goes in.
    pub expires: Option<i64>,
}

impl Via {
    /// Whether this hub still takes it, right before a key goes in:
    /// `fleet.answer` and `fleet.serve` may have changed while it waited on
    /// the pane's runtime.
    pub fn still(&self, core: &Core, docket: &str, block: &str) -> std::result::Result<(), String> {
        if self.expires.is_some_and(|e| link::now_ms() > e) {
            return Err("The answer expired while this Mac read the pane: nothing was sent. Answer again if the prompt still waits.".to_string());
        }
        let served = AgentsServed::now(core).is_ok_and(|s| s.has(core, docket));
        if !(takes_from(core, &self.node) && served) {
            return Err(format!("{} doesn't take this answer any more: nothing was sent", core.fleet.node().unwrap_or("this Mac")));
        }
        // The pane: still one the docket tracks, not a shell an agent left.
        if crate::agents::docket_of(core, block).as_deref() != Some(docket) {
            return Err(format!("{docket}'s agent isn't on it now: nothing was sent"));
        }
        Ok(())
    }

    /// Note it in an entry's data: `from: fleet`, the node, who said.
    pub fn mark(&self, data: &mut Value) {
        if let Some(o) = data.as_object_mut() {
            o.insert("from".into(), json!("fleet"));
            o.insert("node".into(), json!(self.node));
            o.insert("sent_by".into(), self.by.clone());
        }
    }
}

/// A peer's agents, as its hub last said, on the dockets this hub holds of
/// its: checked as they came in.
#[derive(Clone, Debug, Default)]
pub struct Feed {
    /// Whether the peer takes answers from this Mac (its `fleet.answer`).
    pub answers: bool,
    pub agents: Vec<(String, Live)>,
    /// Its agents as last heard, not now: the peer isn't reached. Shown
    /// greyed, waiting on it, with nothing to press.
    pub held: bool,
    /// Since when, ms: after [`HELD_KEEP_MS`] they're let go.
    pub held_since: Option<i64>,
}

/// How long a sleeping peer's agents are kept, greyed: a night, not a
/// weekend. Its asks are said again only when it's back and they still wait.
pub const HELD_KEEP_MS: i64 = 12 * 3600 * 1000;

// ---- this hub's, for its peers ----

/// Whether `node` may answer this hub's agents' prompts.
pub fn takes_from(core: &Core, node: &str) -> bool {
    core.link.answer.iter().any(|n| n == node)
}

/// What a peer not named in `fleet.answer` is told.
pub fn not_taken(me: &str, from: &str) -> String {
    format!("{me} doesn't take answers from {from}: its agents' prompts are answered on {me}. To answer them from {from} too, add {from} to fleet.answer in {me}'s settings")
}

/// The agents on this hub's own dockets that it serves its peers, as they
/// are now, in a stable order.
pub fn own_agents(core: &Core) -> Result<Vec<Value>> {
    let served = AgentsServed::now(core)?;
    let mut out: Vec<(String, String, Value)> = Vec::new();
    for (block, t) in &core.agents.by_block {
        if !served.has(core, &t.docket) {
            continue;
        }
        let Some(l) = crate::agents::live(core, block) else { continue };
        out.push((t.docket.clone(), block.clone(), json!({ "docket": t.docket, "live": l })));
    }
    out.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    Ok(out.into_iter().take(MAX_AGENTS).map(|(_, _, v)| v).collect())
}

/// A short, stable mark of an answer: a peer that has it waits for the
/// next.
pub fn mark(answers: bool, agents: &[Value]) -> String {
    let mut h = sha2::Sha256::new();
    h.update(json!({ "answers": answers, "agents": agents }).to_string());
    crate::record::hex::encode(&h.finalize())
}

// ---- a peer's, here ----

/// Whether `node` takes answers from this Mac: as its agents' answer last
/// said, or else its hello.
pub fn takes_answers(core: &Core, node: &str) -> bool {
    if let Some(f) = core.link.agents.get(node) {
        return f.answers;
    }
    super::store::peers(core.store.conn()).unwrap_or_default().into_iter().find(|p| p.node == node).and_then(|p| p.hello).is_some_and(|h| h["answers"] == true)
}

/// Text a peer sent: at most `max` bytes, and nothing that hides (a
/// control character but, where `lines`, newline and tab). `None` when
/// it's neither.
fn text(v: &Value, max: usize, lines: bool) -> Option<Option<String>> {
    match v {
        Value::Null => Some(None),
        Value::String(s) if s.len() <= max && !s.chars().any(|c| (c.is_control() && !(lines && (c == '\n' || c == '\t'))) || crate::approve::hidden(c)) => Some(Some(s.clone())),
        _ => None,
    }
}

/// One agent as a peer said it, checked: `None` for anything out of shape.
/// It's shown as on `node`; it's answerable here only when the peer takes
/// answers from this Mac, and only when its prompt is plain.
pub fn live_from(node: &str, answers: bool, v: &Value) -> Option<Live> {
    let word = |k: &str, max: usize| {
        v[k].as_str().filter(|s| !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_'))
    };
    let block = text(&v["block"], 200, false)??;
    if block.is_empty() {
        return None;
    }
    let runtime = match v["runtime"].as_str()? {
        "rex" => crate::runtime::Kind::Rex,
        "herdr" => crate::runtime::Kind::Herdr,
        _ => return None,
    };
    let state = v["state"].as_str().filter(|s| matches!(*s, "starting" | "working" | "blocked" | "idle" | "done" | "error"))?.to_string();
    let kind = match &v["kind"] {
        Value::Null => None,
        _ => Some(word("kind", 40)?.to_string()),
    };
    let app = word("app", 40)?.to_string();
    // A prompt too long to keep is shown cut, and never answered from here.
    // One with anything hidden in it is shown as its text only, and never
    // answered from here: what you'd approve isn't what it says.
    let (msg, whole) = match &v["msg"] {
        Value::String(m) if m.len() > MAX_MSG => {
            let mut end = MAX_MSG;
            while !m.is_char_boundary(end) {
                end -= 1;
            }
            (Some(format!("{}…", only_text(&m[..end]))), false)
        }
        Value::String(m) if !crate::approve::plain(Some(m)) => (Some(only_text(m)), false),
        Value::String(m) => (Some(m.clone()), true),
        Value::Null => (None, true),
        _ => return None,
    };
    // Answered from here only with something to check: the owner reads the
    // prompt again and matches the hash of its words, or, with none, of its
    // record and generation. One with neither (or cut, or with anything
    // hidden) says which Mac to answer it on, never a dead button.
    let record = text(&v["record"], 200, false)?;
    let says = v["answerable"] == true;
    let told = !crate::approve::wordless(msg.as_deref()) || record.as_deref().is_some_and(|r| !r.is_empty());
    let answerable = answers && says && whole && told;
    let answer_on = (answers && says && !answerable).then(|| node.to_string());
    Some(Live {
        block,
        runtime,
        host: Some(node.to_string()),
        record,
        answerable,
        short: answerable && v["short"] == true && crate::approve::short(msg.as_deref()),
        pickable: answers && v["pickable"] == true,
        steer: answers && v["steer"] == true,
        stale: v["stale"] == true,
        app,
        state,
        kind,
        msg,
        since: text(&v["since"], 64, false)?,
        rex_session: text(&v["rex_session"], 200, false)?.unwrap_or_default(),
        pane: text(&v["pane"], 200, false)?.unwrap_or_default(),
        cwd: text(&v["cwd"], 1000, false)?,
        // This Mac's word, never the peer's.
        away: false,
        answer_on,
    })
}

/// A peer's answer to `agents`, checked: only dockets that are its, held
/// here, each pane once.
pub fn feed_from(core: &Core, node: &str, v: &Value) -> Feed {
    let answers = v["answers"] == true;
    let live = speaks_live(core, node);
    let mut agents: Vec<(String, Live)> = Vec::new();
    for a in v["agents"].as_array().into_iter().flatten().take(MAX_AGENTS) {
        let Some(docket) = a["docket"].as_str().filter(|d| d.len() <= 40) else { continue };
        if core.pen_away(docket).as_deref() != Some(node) || core.store.state(docket).ok().flatten().is_none() {
            continue;
        }
        // A Mac that can't take this one's answers yet (an older Wheelhouse)
        // shows nothing to press: each press would be refused.
        let Some(l) = live_from(node, answers && live, &a["live"]) else { continue };
        if agents.iter().any(|(_, x)| x.block == l.block) {
            continue;
        }
        agents.push((docket.to_string(), l));
    }
    Feed { answers, agents, held: false, held_since: None }
}

/// Whether a peer named an agent on a docket of its own that isn't held
/// here yet.
fn not_held_yet(core: &Core, node: &str, v: &Value) -> bool {
    v["agents"]
        .as_array()
        .into_iter()
        .flatten()
        .take(MAX_AGENTS)
        .filter_map(|a| a["docket"].as_str().filter(|d| d.len() <= 40))
        .any(|d| core.pen_away(d).as_deref() == Some(node) && core.store.state(d).ok().flatten().is_none())
}

/// How many times a peer may make this Mac say something waits on you, in
/// [`NEEDS_WINDOW`]: one that names new panes every moment can't flood your
/// notifications and phone.
const NEEDS_BURST: usize = 5;
const NEEDS_WINDOW: Duration = Duration::from_secs(30);

/// Keep what a peer said of its agents, and say what newly waits on you.
pub fn keep(core: &mut Core, node: &str, feed: Feed) {
    let before = core.link.agents.insert(node.to_string(), feed.clone()).unwrap_or_default();
    let mut moved: Vec<String> = Vec::new();
    let mut told_now: std::collections::BTreeMap<String, (String, Option<String>)> = std::collections::BTreeMap::new();
    for (d, l) in &feed.agents {
        let was = before.agents.iter().find(|(bd, bl)| bd == d && bl.block == l.block).map(|(_, bl)| bl);
        let same = was.is_some_and(|w| serde_json::to_value(w).ok() == serde_json::to_value(l).ok());
        if !same || before.answers != feed.answers {
            moved.push(d.clone());
        }
        // As for this Mac's own (`agents::status`): Mac notifications and
        // push, once for each prompt or failure, even across a blip that
        // forgot what the peer said. One held back by the limit is said at a
        // later answer, while it still waits.
        if matches!(l.state.as_str(), "blocked" | "error") {
            let key = (l.state.clone(), l.since.clone());
            let told = core.link.needs_told.get(node).and_then(|m| m.get(&l.block)) == Some(&key);
            let said = core.link.needs_said.entry(node.to_string()).or_default();
            while said.front().is_some_and(|t| t.elapsed() > NEEDS_WINDOW) {
                said.pop_front();
            }
            if told {
                told_now.insert(l.block.clone(), key);
            } else if said.len() < NEEDS_BURST {
                said.push_back(std::time::Instant::now());
                let _ = core.events.send(json!({ "type": "needs", "docket": d, "block": l.block, "what": l.state, "updated_at": l.since, "node": node }));
                told_now.insert(l.block.clone(), key);
            }
        }
    }
    core.link.needs_told.insert(node.to_string(), told_now);
    // Gone since: its docket's row is made again too.
    for (d, l) in &before.agents {
        if !feed.agents.iter().any(|(fd, fl)| fd == d && fl.block == l.block) {
            moved.push(d.clone());
        }
    }
    let changed = before.answers != feed.answers || !moved.is_empty();
    core.link.agents_moved.extend(moved);
    if changed {
        core.live_changed();
    }
}

/// A peer's agents aren't known now (it's asleep, or off the network):
/// what it last said is kept, greyed, as waiting on it, and nothing of it
/// can be pressed here (Spec: "Failure modes"). Whether it takes answers
/// from this Mac is kept too, so an answer while it sleeps is tried, and
/// told it's asleep, not how to opt in.
pub fn forget(core: &mut Core, node: &str) {
    if let Some(f) = core.link.agents.get_mut(node)
        && !f.held
    {
        f.held = true;
        f.held_since = Some(super::link::now_ms());
        for (_, l) in f.agents.iter_mut() {
            l.answerable = false;
            l.short = false;
            l.pickable = false;
            l.steer = false;
            l.stale = true;
            l.away = true;
        }
        if !f.agents.is_empty() {
            let moved: Vec<String> = f.agents.iter().map(|(d, _)| d.clone()).collect();
            core.link.agents_moved.extend(moved);
            core.live_changed();
        }
    }
}

/// A peer's agents held longer than [`HELD_KEEP_MS`]: let go, said nowhere.
/// What it says when it's back is shown again (and told only if it's new).
pub fn expire_held(core: &mut Core, node: &str, now: i64) {
    if let Some(f) = core.link.agents.get_mut(node)
        && f.held
        && f.held_since.is_some_and(|t| now.saturating_sub(t) > HELD_KEEP_MS)
        && !f.agents.is_empty()
    {
        let moved: Vec<String> = std::mem::take(&mut f.agents).into_iter().map(|(d, _)| d).collect();
        core.link.agents_moved.extend(moved);
        core.live_changed();
    }
}

/// A peer that's gone: nothing of it kept.
pub fn drop_peer(core: &mut Core, node: &str) {
    core.link.needs_said.remove(node);
    core.link.needs_told.remove(node);
    if let Some(f) = core.link.agents.remove(node).filter(|f| !f.agents.is_empty()) {
        core.link.agents_moved.extend(f.agents.into_iter().map(|(d, _)| d));
        core.live_changed();
    }
}

/// The agents a peer said are on one of its dockets.
pub fn lives<'a>(core: &'a Core, docket: &'a str) -> impl Iterator<Item = &'a Live> + 'a {
    core.link.agents.values().flat_map(|f| f.agents.iter()).filter(move |(d, _)| d == docket).map(|(_, l)| l)
}

pub fn live_of(core: &Core, docket: &str, block: &str) -> Option<Live> {
    lives(core, docket).find(|l| l.block == block).cloned()
}

/// The one of them the apps put first, as `agents::lead` does: what needs
/// you, then what failed, then what works.
pub fn lead(core: &Core, docket: &str) -> Option<String> {
    let rank = |l: &Live| match l.state.as_str() {
        "blocked" => 0,
        "error" => 1,
        "working" => 2,
        _ => 3,
    };
    lives(core, docket).min_by_key(|l| rank(l)).map(|l| l.block.clone())
}

/// Peers' agents that need you, as `/api/state`'s `asks` lists them.
pub fn asks(core: &Core) -> Vec<Value> {
    let mut out = Vec::new();
    for f in core.link.agents.values() {
        for (d, l) in &f.agents {
            let what = match l.state.as_str() {
                "blocked" => "blocked",
                "error" => "failed",
                _ => continue,
            };
            let title = core.store.state(d).ok().flatten().map(|s| s.title);
            out.push(json!({ "docket": d, "block": l.block, "title": title, "what": what, "kind": l.kind, "msg": l.msg, "since": l.since, "app": l.app, "stale": l.stale, "node": l.host, "away": l.away }));
        }
    }
    out
}

/// Follow a peer's agents for as long as it's a peer: its answers, each as
/// soon as they change. Asleep, nothing of its agents is shown.
pub async fn watch(shared: Shared, node: String) {
    let mut mark = String::new();
    let mut backoff = 1u64;
    loop {
        let path = format!("/fleet/v1/agents?since={mark}&wait={WAIT_SECS}");
        let got = super::follow::call_raw(&shared, &node, "GET", &path, None, MAX_FEED).await.and_then(|b| Ok(serde_json::from_slice::<Value>(&b)?));
        match got {
            Ok(v) => {
                backoff = 1;
                // Only a mark this hub could have made goes in a path.
                mark = v["mark"].as_str().filter(|m| m.len() == 64 && m.bytes().all(|b| b.is_ascii_hexdigit())).unwrap_or_default().to_string();
                let early = {
                    let mut core = shared.lock();
                    let feed = feed_from(&core, &node, &v);
                    keep(&mut core, &node, feed);
                    not_held_yet(&core, &node, &v)
                };
                // An agent on a docket of the peer's not here yet (its entries
                // are on their way): asked again soon, not at the peer's next
                // change, so its prompt shows once the docket lands.
                if early {
                    mark.clear();
                }
                // A peer that answers at once, every time, can't make this
                // hub ask it without pause.
                tokio::time::sleep(Duration::from_millis(if early {
                    2000
                } else if mark.is_empty() {
                    5000
                } else {
                    250
                }))
                .await;
            }
            Err(e) => {
                {
                    let mut core = shared.lock();
                    forget(&mut core, &node);
                    if super::store::peers(core.store.conn()).unwrap_or_default().iter().all(|p| p.node != node) {
                        drop_peer(&mut core, &node);
                        return;
                    }
                }
                mark.clear();
                // A hub from before this (no such route) is asked again rarely.
                let secs = if e.downcast_ref::<super::follow::Refused>().is_some() { 60 } else { backoff };
                backoff = (backoff * 2).min(30);
                let wake = shared.lock().link.wake.clone();
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(secs)) => {}
                    _ = wake.notified() => {}
                }
            }
        }
    }
}

/// The most of a pane's screen that goes to another Mac: its end.
const MAX_SCREEN: usize = MAX_MSG;

/// Text from a peer, or a pane, as only text: whole escape sequences taken
/// out (CSI, OSC and the other string commands, nF, the rest, 7- and 8-bit
/// alike), then every control character but newline and tab, and every
/// character that changes how text shows without being seen. A string
/// command left open ends at the line's end, so it never hides what follows.
pub fn only_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_REPLY));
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
    crate::runtime::plain(&out).chars().filter(|c| !crate::approve::hidden(*c)).collect()
}

/// A pane's screen for another Mac: [`only_text`], its last 64 KB. Done by
/// the hub that reads it, and again by the one that shows it.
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

/// Every string in a peer's reply as [`only_text`], however deep: none of
/// its bytes reaches the apps as anything but text.
/// Whether any was changed.
fn only_text_in(v: &mut Value) -> bool {
    match v {
        Value::String(s) if s.chars().any(crate::approve::hidden) => {
            *s = only_text(s);
            true
        }
        Value::Array(a) => a.iter_mut().fold(false, |c, v| only_text_in(v) | c),
        Value::Object(o) => o.values_mut().fold(false, |c, v| only_text_in(v) | c),
        _ => false,
    }
}

/// What each action's answer holds: nothing else of a peer's reply is kept.
fn reply_keys(action: &str) -> &'static [&'static str] {
    match action {
        "approve" | "deny" => &["answer", "cleared", "recorded", "now"],
        "picker" => &["picker", "since", "typed", "live"],
        "pick" => &["did", "cleared", "picker", "since", "typed", "recorded", "now"],
        "send" => &["ok", "steered"],
        "reply" => &["ok", "choice"],
        "screen" => &["text", "live", "at"],
        _ => &[],
    }
}

/// An error after a key or text may have gone in: the Mac that asked can't
/// say nothing was sent (a 502 to it, "can't say whether it went in").
#[derive(Debug)]
pub struct MaybeIn(pub String);

impl std::fmt::Display for MaybeIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MaybeIn {}

/// Text a peer sent back, fit to show: no control characters but newlines,
/// and not too long.
fn shown(s: &str) -> String {
    let t: String = s.chars().filter(|c| *c == '\n' || !(c.is_control() || crate::approve::hidden(*c))).take(600).collect();
    t.trim().to_string()
}

/// Whether a peer's hub takes answers in the shape this one sends: its
/// `hello` says the live plane's version.
pub fn speaks_live(core: &Core, node: &str) -> bool {
    super::store::peers(core.store.conn())
        .unwrap_or_default()
        .into_iter()
        .find(|p| p.node == node)
        .and_then(|p| p.hello)
        .and_then(|h| h["live"].as_u64())
        .is_some_and(|v| v >= LIVE)
}

/// An action on one of a peer's dockets (`approve`, `deny`, or one of
/// [`ACTIONS`]), sent to its hub now. `None` when the docket isn't a
/// peer's: this Mac's own, the caller does it here. A peer that doesn't
/// take answers from this Mac is refused here, saying how it could; one
/// asleep is a plain 503. Every action that acts (not a read) carries a
/// nonce (the app's, or one made here) and expires in [`EXPIRES_MS`], and
/// is counted with what became of it.
pub async fn forward(shared: &Shared, docket: &str, action: &str, mut payload: Value) -> Option<std::result::Result<Value, (StatusCode, String)>> {
    let acts = !matches!(action, "picker" | "screen");
    let home = {
        let core = shared.lock();
        let home = core.pen_away(docket)?;
        if !takes_answers(&core, &home) {
            return Some(Err((StatusCode::CONFLICT, crate::agents::peer_refusal(&core, &home, docket))));
        }
        if acts && !speaks_live(&core, &home) {
            return Some(Err((
                StatusCode::CONFLICT,
                format!("{home} runs an older Wheelhouse that doesn't take this Mac's answers: update {home}, or answer it there. Nothing was sent."),
            )));
        }
        home
    };
    // From this Mac's API: the apps, yours (agents never answer prompts).
    let by = json!({ "type": "person" });
    // The app's mark for the press, or one made now; and the time it stops being good.
    let nonce = payload["nonce"].as_str().or(payload["seen"]["nonce"].as_str()).or(payload["act"]["nonce"].as_str()).map(str::to_string);
    let nonce = match nonce {
        Some(n) if nonce_ok(&n) => n,
        Some(_) => return Some(Err((StatusCode::BAD_REQUEST, "an answer's nonce is 32 lowercase hex digits".to_string()))),
        None => new_nonce(),
    };
    let expires = link::now_ms() + EXPIRES_MS;
    let (path, body) = if matches!(action, "approve" | "deny") {
        let seen = &payload["seen"];
        // Only the prompt's hash goes: the other Mac reads its words from the
        // pane. With none, the hash of its record and generation, and only
        // with a record id to tell it from the next one.
        let msg = seen["msg"].as_str();
        let hash = if crate::approve::wordless(msg) {
            match (seen["record"].as_str().filter(|r| !r.is_empty()), seen["updated_at"].as_str()) {
                (Some(r), Some(g)) => crate::approve::wordless_sha256(r, g),
                _ => {
                    return Some(Err((
                        StatusCode::CONFLICT,
                        format!("That prompt has nothing to check it by, so it isn't answered from this Mac: answer it on {home}. Nothing was sent."),
                    )));
                }
            }
        } else {
            crate::approve::prompt_sha256(msg.unwrap_or_default())
        };
        let ask = json!({ "docket": docket, "block": seen["block"], "record": seen["record"], "generation": seen["updated_at"] });
        let body = json!({ "ask": ask, "prompt_sha256": hash, "answer": action, "nonce": nonce, "expires": expires, "by": by });
        ("/fleet/v1/approve", body)
    } else {
        payload["docket"] = json!(docket);
        payload["action"] = json!(action);
        payload["by"] = by;
        if acts {
            payload["nonce"] = json!(nonce);
            payload["expires"] = json!(expires);
            if let Some(a) = payload.get_mut("act").and_then(Value::as_object_mut) {
                a.remove("nonce");
            }
        } else if let Some(o) = payload.as_object_mut() {
            o.remove("nonce");
        }
        ("/fleet/v1/answer", payload)
    };
    let (r, outcome) = ask(shared, &home, docket, action, path, &body).await;
    if acts {
        let _ = super::store::count_write(shared.lock().store.conn(), docket, &home, action, "answer", outcome);
        if outcome == "sent" {
            say!("fleet: sent {home} a {action} on {docket}");
        }
    }
    Some(r)
}

/// What became of an answer sent to a peer: `sent`, `asleep` (never
/// reached: nothing went), `refused` (it said no before anything went in),
/// or `unknown` (it may have gone in: look before answering again).
async fn ask(shared: &Shared, home: &str, docket: &str, action: &str, path: &str, payload: &Value) -> (std::result::Result<Value, (StatusCode, String)>, &'static str) {
    let unknown = |why: &str| (StatusCode::GATEWAY_TIMEOUT, format!("{home} {why}, so this Mac can't say whether it went in: look at {docket} again before answering again"));
    let req = match super::follow::request(shared, home, "POST", path, Some(payload)) {
        Ok(r) => r,
        Err(e) => return (Err((StatusCode::CONFLICT, format!("{e:#}"))), "refused"),
    };
    let resp = match req.send().await {
        Ok(r) => r,
        // Never connected: nothing went.
        Err(e) if e.is_connect() => {
            let (asleep, name) = {
                let core = shared.lock();
                (super::presence::asleep_words(&core, home), super::link::peer_name(&core, home))
            };
            return (Err((StatusCode::SERVICE_UNAVAILABLE, format!("{asleep}: nothing was sent. Answer it on {name}, or here once it's awake"))), "asleep");
        }
        // Sent, perhaps taken, no answer: it can't be said either way.
        Err(e) if e.is_timeout() => return (Err(unknown("didn't answer in time")), "unknown"),
        Err(e) => return (Err(unknown(&format!("stopped answering ({e})"))), "unknown"),
    };
    super::presence::heard(&mut shared.lock(), home);
    let status = resp.status();
    let got = match super::follow::read_capped(resp, MAX_REPLY).await {
        Ok(b) => b,
        Err(e) => return (Err(unknown(&format!("answered, but not all of it came ({e:#})"))), "unknown"),
    };
    let v: Value = serde_json::from_slice(&got).unwrap_or(Value::Null);
    let said = || shown(v["error"].as_str().unwrap_or("no reason given"));
    // It failed on its side: perhaps after the key went in.
    if status.is_server_error() {
        return (Err(unknown(&format!("failed ({})", said()))), "unknown");
    }
    if !status.is_success() {
        let code = match status.as_u16() {
            401 => StatusCode::BAD_GATEWAY,
            404 => StatusCode::NOT_FOUND,
            _ => StatusCode::CONFLICT,
        };
        return (Err((code, format!("{home}: {}", said()))), "refused");
    }
    let Value::Object(mut o) = v else { return (Err(unknown("answered with something that isn't JSON")), "unknown") };
    let keep = reply_keys(action);
    o.retain(|k, _| keep.contains(&k.as_str()));
    // Each of the type the apps read it as: a flag is true or false, never
    // a string that reads as true; a time a string or a number.
    for (k, v) in o.iter_mut() {
        let fits = match k.as_str() {
            "cleared" | "recorded" | "ok" | "steered" | "typed" => v.is_boolean(),
            "answer" | "did" | "now" | "since" | "choice" => v.is_string() || v.is_null(),
            "at" => v.is_i64() || v.is_null(),
            "picker" | "live" => v.is_object() || v.is_null(),
            _ => true,
        };
        if !fits {
            *v = if matches!(k.as_str(), "cleared" | "recorded" | "ok" | "steered" | "typed") { json!(false) } else { Value::Null };
        }
    }
    // A screen's text, cleaned here too, and every other string in it:
    // nothing in it reaches the apps but text.
    match o.get("text") {
        Some(Value::String(t)) => {
            let t = screen_text(t);
            o.insert("text".into(), json!(t));
        }
        Some(_) => {
            o.insert("text".into(), Value::Null);
        }
        None => {}
    }
    let mut hid = false;
    for (k, v) in o.iter_mut() {
        if k != "live" {
            hid |= only_text_in(v) && k == "picker";
        }
    }
    // A question with anything hidden in it isn't answered from here, as on
    // its own Mac: what you'd pick isn't what it says.
    if hid {
        let why = format!("{home}'s question has characters in it that don't show, so it isn't answered from this Mac: answer it on {home}");
        if action == "picker" {
            return (Err((StatusCode::CONFLICT, why)), "refused");
        }
        o.insert("picker".into(), Value::Null);
        o.insert("now".into(), json!(why));
    }
    // Its word on the agent, checked like the rest of what it says of them.
    if let Some(l) = o.get("live").filter(|l| !l.is_null()) {
        let checked = live_from(home, true, l).map(|l| json!(l)).unwrap_or(Value::Null);
        o.insert("live".into(), checked);
    }
    (Ok(Value::Object(o)), "sent")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer_live() -> Value {
        json!({ "block": "block:a1", "runtime": "rex", "host": "elsewhere", "record": "r1", "answerable": true, "short": true, "pickable": false, "steer": true,
            "stale": false, "app": "claude-code", "state": "blocked", "kind": "permission", "msg": "Run cargo test?", "since": "2026-12-09T10:00:00.000Z",
            "rex_session": "fleet", "pane": "agent", "cwd": "~/git/api" })
    }

    /// What a peer says of an agent is checked, shown as on that peer, and
    /// answerable here only when it takes answers from this Mac.
    #[test]
    fn a_peers_agent_is_checked_and_answerable_only_when_it_says_so() {
        let l = live_from("studio", true, &peer_live()).unwrap();
        assert_eq!(l.host.as_deref(), Some("studio"), "shown as on the peer, whatever it said");
        assert!(l.answerable && l.short && l.steer);
        let l = live_from("studio", false, &peer_live()).unwrap();
        assert!(!l.answerable && !l.short && !l.pickable && !l.steer, "a peer that doesn't take answers");
        // A prompt with something hidden in it is shown, never answered from here.
        let mut v = peer_live();
        v["msg"] = json!("Run cargo test?\u{202E}\u{1b}]0;x\u{7}");
        let l = live_from("studio", true, &v).unwrap();
        assert!(!l.answerable && !l.short);
        assert_eq!(l.msg.as_deref(), Some("Run cargo test?"), "shown as its text only");
        // Too long to keep: shown cut, never answered.
        v["msg"] = json!("x".repeat(MAX_MSG + 1));
        let l = live_from("studio", true, &v).unwrap();
        assert!(!l.answerable && l.msg.unwrap().ends_with('…'));
        for (k, bad) in [
            ("block", json!("")),
            ("block", json!("b\u{1b}[2J")),
            ("block", json!("b".repeat(201))),
            ("runtime", json!("tmux")),
            ("state", json!("hacked")),
            ("app", json!("Claude Code")),
            ("kind", json!("perm\nission")),
            ("since", json!("t".repeat(65))),
            ("pane", json!(7)),
        ] {
            let mut v = peer_live();
            v[k] = bad.clone();
            assert!(live_from("studio", true, &v).is_none(), "{k} = {bad} was taken");
        }
    }

    #[test]
    fn who_sent_an_answer_is_kept_beside_the_entry_not_as_its_writer() {
        let mut data = json!({ "decision": "approve", "by": "you" });
        Via { node: "mbp".into(), by: json!({ "type": "person" }), expires: None }.mark(&mut data);
        assert_eq!(data, json!({ "decision": "approve", "by": "you", "from": "fleet", "node": "mbp", "sent_by": { "type": "person" } }));
    }

    /// What a pane shows goes to another Mac as text only: no sequence that
    /// moves a cursor, sets a title, or hides what follows, and only its end.
    #[test]
    fn a_screen_for_another_mac_is_only_text() {
        let raw = "\u{1b}[1;31mred\u{1b}[0m ok\r\n\u{1b}]0;title\u{7}after\u{1b}]8;;https://x\u{1b}\\link\u{1b}]8;;\u{1b}\\\n\u{9b}2Jgone\u{1b}(Bset\u{202E}gnp.exe\t\u{7f}end";
        assert_eq!(screen_text(raw), "red ok\nafterlink\ngoneset\u{202E}gnp.exe\tend".replace('\u{202E}', ""));
        let long = format!("{}{}", "a".repeat(MAX_SCREEN), "é tail");
        let t = screen_text(&long);
        assert!(t.len() <= MAX_SCREEN && t.ends_with("é tail"));
        // An escape cut off at the end takes nothing after it with it.
        assert_eq!(screen_text("ok\u{1b}["), "ok");
        // 8-bit string commands too; one left open ends at the line's end,
        // never hiding the rest of the screen.
        assert_eq!(screen_text("a\u{9d}0;title\u{9c}b\u{90}q\u{1b}\\c"), "abc");
        assert_eq!(screen_text("x\u{1b}]0;never ended\nthe rest\n\u{1b}[31"), "x\nthe rest\n");
        assert_eq!(screen_text("tags\u{E0041}\u{E0042} gone\u{00AD}"), "tags gone");
    }

    /// An answer is good for at most 30 s from its sending, by the clock of
    /// the hub that takes it, and a sender's clock far ahead can't stretch it.
    #[test]
    fn an_answer_is_good_for_thirty_seconds_by_the_owners_clock() {
        let t = 1_000_000;
        assert!(fresh("studio", t, t + 30_000, t + 30_000).is_ok(), "the edge");
        assert!(fresh("studio", t, t + 1, t).is_ok());
        assert!(fresh("studio", t, t + 30_001, t).unwrap_err().starts_with("an answer must expire within 30 s"));
        assert!(fresh("studio", t, t, t).is_err(), "expires as it's sent");
        assert!(fresh("studio", t, t - 5, t).is_err(), "expires before it's sent");
        assert_eq!(
            fresh("studio", t, t + 30_000, t + 41_000).unwrap_err(),
            "The answer expired 11 s before studio got it, so it wasn't taken: nothing was sent. Answer again if the prompt still waits."
        );
        // The sender's clock 2 min behind: expired, and the clocks named.
        assert!(fresh("studio", t - 120_000, t - 90_000, t).unwrap_err().ends_with("the sender's is 2 min behind studio's."));
        // Ahead by 31 s: it would be good for 61 s here.
        assert!(fresh("studio", t + 31_000, t + 61_000, t).unwrap_err().starts_with("The sender's clock is 31 s ahead of studio's"));
        assert!(fresh("studio", t + 29_000, t + 59_000, t).is_ok(), "within the slack");
        assert_eq!(good_until(t + 59_000, t), t + 30_000, "but good for 30 s here at most");
        assert_eq!(good_until(t + 12_000, t), t + 12_000);
        for (sent, exp, now) in [(i64::MIN, i64::MAX, 0), (i64::MAX, i64::MIN, 0), (0, i64::MAX, i64::MIN)] {
            assert!(fresh("studio", sent, exp, now).is_err(), "{sent} {exp} {now}");
        }
    }

    #[test]
    fn a_nonce_is_32_lowercase_hex_digits_and_fresh_each_time() {
        let (a, b) = (new_nonce(), new_nonce());
        assert!(nonce_ok(&a) && nonce_ok(&b) && a != b);
        for bad in ["", "0123", &a.to_uppercase(), &format!("{a}0"), &a.replacen(&a[..1], "g", 1)] {
            assert!(!nonce_ok(bad), "{bad}");
        }
    }

    #[test]
    fn a_mark_moves_with_what_it_marks() {
        let a = [json!({ "docket": "S-1", "live": peer_live() })];
        assert_eq!(mark(true, &a), mark(true, &a));
        assert_ne!(mark(true, &a), mark(false, &a), "answers taken or not");
        assert_ne!(mark(true, &a), mark(true, &[]));
        assert_eq!(mark(true, &a).len(), 64);
    }
}
