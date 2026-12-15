//! Controllers across Macs (Spec: "Controllers", phase 7; docs/fleet.md,
//! "Controllers on either Mac").
//!
//! Two of a hub's loops act for you outward and must run on one Mac only:
//! Review (`review.enabled`) and Build's intake (Build unpaused, with a
//! config: its GitHub-label and Linear intake). Each is on in one hub's own
//! settings; nothing hands it over before a Mac sleeps.
//!
//! - Each hub says in `hello` and `presence` which of them it has on, and
//!   since when (`controller.<name>.since`, its clock).
//! - A hub refuses to turn one on that its peer has on: refused at the
//!   switch, and held at every step of the loop if the two ever are (a
//!   `--peer-away` turn-on, a race): the later turn-on runs, the other
//!   holds and says so. A step that hasn't heard from the peer in 30 s
//!   asks it live first, so a Mac waking doesn't act before it knows.
//! - Macs are named by node id here (`mbp`, `studio`), as `wh fleet`
//!   and the commands that name them do.
//! - Turning one on takes its working state from the peer that had it, in
//!   a signed one-time hand-over, not on the record: Review's PR rows for
//!   the repos this Mac reviews (no history, no text, no paths), Build's
//!   keys already handled. Only from a peer that has it off and drained.

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

use super::{link, presence};
use crate::hub::{Core, Shared, Who};
use crate::review::pr::Pr;

/// The most rows or keys a hand-over carries.
pub const MAX_ROWS: usize = 5000;
/// The most a hand-over's answer may be.
pub const MAX_HANDOVER: usize = 4 << 20;
/// The most repos or teams the receiving Mac names.
const MAX_ASKED: usize = 500;
/// The hand-over's version: an answer without it is an older build's.
pub const HANDOVER_V: i64 = 1;
/// The latest `since` a peer may say: 2100-01-01.
const MAX_SINCE: i64 = 4_102_444_800_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Ctl {
    Review,
    Build,
}

impl Ctl {
    pub const ALL: [Ctl; 2] = [Ctl::Review, Ctl::Build];

    pub fn key(self) -> &'static str {
        match self {
            Ctl::Review => "review",
            Ctl::Build => "build",
        }
    }

    pub fn parse(s: &str) -> Option<Ctl> {
        Ctl::ALL.into_iter().find(|c| c.key() == s)
    }

    /// As people say it.
    pub fn name(self) -> &'static str {
        match self {
            Ctl::Review => "Review",
            Ctl::Build => "Build intake",
        }
    }

    pub fn off_cmd(self) -> &'static str {
        match self {
            Ctl::Review => "wh review off",
            Ctl::Build => "wh build pause",
        }
    }

    pub fn on_cmd(self) -> &'static str {
        match self {
            Ctl::Review => "wh review on",
            Ctl::Build => "wh build resume",
        }
    }

    fn yielded_key(self) -> &'static str {
        match self {
            Ctl::Review => "controller.review.yielded",
            Ctl::Build => "controller.build.yielded",
        }
    }

    fn since_key(self) -> &'static str {
        match self {
            Ctl::Review => "controller.review.since",
            Ctl::Build => "controller.build.since",
        }
    }
}

// ---- this hub's own ----

/// Whether Build has something to take in: a repo, or a Linear team.
/// What Build's intake takes in under `cfg`: the repos whose issues with
/// its GitHub label start a Build, and the Linear teams. Neither: it has no
/// intake (its repos alone, as Review's, take nothing in).
pub fn build_intake(cfg: &crate::build::config::Config) -> (BTreeSet<String>, BTreeSet<String>) {
    let repos = if cfg.github_label.is_some() { cfg.repos.keys().cloned().collect() } else { BTreeSet::new() };
    let teams = cfg.linear.iter().flat_map(|l| l.teams.keys().cloned()).collect();
    (repos, teams)
}

/// Whether Build has an intake to run here, by the config last read.
pub fn build_configured(core: &Core) -> bool {
    core.build.config.as_ref().is_some_and(|(c, ..)| {
        let (r, t) = build_intake(c);
        !r.is_empty() || !t.is_empty()
    })
}

/// Whether `c`'s switch is on in this hub's settings.
pub fn switch(core: &Core, c: Ctl) -> bool {
    match c {
        Ctl::Review => crate::review::enabled(core),
        Ctl::Build => !crate::build::paused(core) && build_configured(core),
    }
}

/// Why `c` yielded here to a peer that runs it, if it did: it stays off
/// until it's turned on here again, which asks that Mac and takes its
/// hand-over. Never only because that Mac turned it off.
pub fn yielded(core: &Core, c: Ctl) -> Option<String> {
    core.link.in_fleet().then(|| core.store.meta_get(c.yielded_key()).ok().flatten().filter(|s| !s.is_empty())).flatten()
}

/// Its switch is written: whatever it yielded to is past.
pub fn switched(core: &mut Core, c: Ctl) -> Result<()> {
    if core.store.meta_get(c.yielded_key())?.is_some_and(|s| !s.is_empty()) {
        core.store.meta_set(c.yielded_key(), "")?;
    }
    core.link.held.remove(c.key());
    Ok(())
}

/// In a fleet, Build's intake runs only once it's turned on here (asked,
/// with the hand-over): a `build.lua` that gains a label or teams, with
/// Build unpaused, doesn't start it by itself. Why, if so.
fn not_turned_on(core: &Core, c: Ctl) -> Option<String> {
    (c == Ctl::Build && core.link.in_fleet() && since(core, c).is_none())
        .then(|| "Build intake isn't on here yet: in a fleet it's turned on with wh build resume, which asks the other Mac first and takes what it already took in".to_string())
}

/// Whether `c` is on here: its switch, turned on here if it must be, and
/// it hasn't yielded to a peer.
pub fn on(core: &Core, c: Ctl) -> bool {
    switch(core, c) && not_turned_on(core, c).is_none() && yielded(core, c).is_none()
}

/// When `c` was last turned on here (this hub's clock, ms), if it was since
/// this was kept. One on from before has none, and yields to one that has.
pub fn since(core: &Core, c: Ctl) -> Option<i64> {
    core.store.meta_get(c.since_key()).ok().flatten().and_then(|s| s.parse().ok())
}

/// Keep when `c` was turned on: called as the switch goes from off to on.
pub fn turned_on(core: &mut Core, c: Ctl) -> Result<()> {
    core.store.meta_set(c.since_key(), &link::now_ms().to_string())
}

/// What this hub says of its controllers, in `hello` and `presence`.
pub fn own(core: &Core) -> Value {
    let mut out = serde_json::Map::new();
    for c in Ctl::ALL {
        out.insert(c.key().into(), json!({ "on": on(core, c), "since": since(core, c) }));
    }
    Value::Object(out)
}

// ---- what a peer said ----

/// One controller as a peer said it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Said {
    pub on: bool,
    pub since: Option<i64>,
}

/// A peer's controllers, by controller.
pub type PeerSaid = BTreeMap<Ctl, Said>;

/// What a peer's `controllers` says, checked. Absent (an older build, with
/// no move): every controller off. Present and out of shape: an error, and
/// this hub can't tell, so it holds.
pub fn read_said(v: Option<&Value>) -> std::result::Result<PeerSaid, String> {
    let mut out = PeerSaid::new();
    let Some(v) = v.filter(|v| !v.is_null()) else {
        for c in Ctl::ALL {
            out.insert(c, Said::default());
        }
        return Ok(out);
    };
    let o = v.as_object().ok_or("its controllers aren't an object")?;
    for c in Ctl::ALL {
        let s = match o.get(c.key()) {
            None | Some(Value::Null) => Said::default(),
            Some(e) => {
                let on = e["on"].as_bool().ok_or_else(|| format!("its {} has no on", c.key()))?;
                let since = match &e["since"] {
                    Value::Null => None,
                    n => Some(n.as_i64().filter(|n| (0..=MAX_SINCE).contains(n)).ok_or_else(|| format!("its {} since is out of shape", c.key()))?),
                };
                Said { on, since }
            }
        };
        out.insert(c, s);
    }
    Ok(out)
}

/// Keep what a peer said of its controllers, as it came (in `hello`, or
/// `presence`): `None` when its answer couldn't be read at all.
pub fn keep_said(core: &mut Core, node: &str, v: Option<&Value>) {
    let said = match v {
        Some(answer) => read_said(answer.get("controllers")),
        None => Err("its answer couldn't be read".into()),
    };
    let p = core.link.presence.entry(node.to_string()).or_default();
    p.controllers = Some(said);
    p.controllers_at = Some(link::now_ms());
}

// ---- who runs it ----

/// What this hub knows of one peer, for [`decide`].
#[derive(Clone, Debug, Default)]
pub struct View {
    pub node: String,
    pub name: String,
    pub heard: Option<i64>,
    pub said: Option<std::result::Result<PeerSaid, String>>,
    pub said_at: Option<i64>,
    pub asleep_at: Option<i64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Gate {
    Run,
    /// Don't run it this step, and why: this Mac can't tell yet.
    Hold(String),
    /// A peer runs it, turned on later: it stays off here, and why.
    Yield(String),
    /// Ask this peer live first: not heard from lately.
    Ask(String),
}

/// Whether the peer's turn-on is the later one (it runs): a time beats
/// none, and the same time goes to the lower node id.
fn later(theirs: Option<i64>, them: &str, mine: Option<i64>, me: &str) -> bool {
    match theirs.cmp(&mine) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => them < me,
    }
}

fn hhmm(ms: Option<i64>) -> String {
    ms.and_then(|m| time::OffsetDateTime::from_unix_timestamp(m / 1000).ok())
        .map(|t| format!("{:02}:{:02} UTC", t.hour(), t.minute()))
        .unwrap_or_else(|| "before this was kept".into())
}

/// Whether `c`, on here, runs this step. Pure: each peer as last heard.
pub fn decide(c: Ctl, me: &str, mine: Option<i64>, peers: &[View], now: i64) -> Gate {
    for p in peers {
        let fresh = |t: Option<i64>| t.is_some_and(|t| now.saturating_sub(t) <= presence::SILENT_MS);
        // A connect that failed lately, since it was last heard: asleep, so
        // it runs nothing.
        if fresh(p.asleep_at) && p.asleep_at >= p.heard {
            continue;
        }
        // Not heard lately: asked before this hub acts.
        if !fresh(p.heard) {
            return Gate::Ask(p.node.clone());
        }
        if !fresh(p.said_at) {
            return Gate::Ask(p.node.clone());
        }
        match &p.said {
            None => return Gate::Ask(p.node.clone()),
            Some(Err(why)) => return Gate::Hold(format!("{} waits: this Mac can't read whether {} runs it ({why})", c.name(), p.name)),
            Some(Ok(s)) => {
                let theirs = s.get(&c).copied().unwrap_or_default();
                if theirs.on && later(theirs.since, &p.node, mine, me) {
                    let why = if theirs.since > mine {
                        format!("turned on there later ({})", hhmm(theirs.since))
                    } else {
                        "neither turned on later, and its node id comes first".to_string()
                    };
                    return Gate::Yield(format!(
                        "{} is on here and on {}, {why}: {} runs it, and it stays off here until you turn it on here again ({})",
                        c.name(),
                        p.name,
                        p.name,
                        c.on_cmd()
                    ));
                }
            }
        }
    }
    Gate::Run
}

/// Each peer as this hub last heard it.
fn views(core: &Core) -> Vec<View> {
    if !core.link.in_fleet() {
        return Vec::new();
    }
    super::store::peers(core.store.conn())
        .unwrap_or_default()
        .into_iter()
        .map(|peer| {
            let p = core.link.presence.get(&peer.node).cloned().unwrap_or_default();
            View { name: peer.node.clone(), node: peer.node, heard: p.last_heard, said: p.controllers, said_at: p.controllers_at, asleep_at: p.asleep_at }
        })
        .collect()
}

/// Ask a peer its presence now: what it says is kept, as the presence
/// loop's is. Asleep (it didn't connect): kept as asleep now.
/// `Ok(true)`: it answered; `Ok(false)`: it didn't connect (asleep).
async fn ask(shared: &Shared, node: &str) -> std::result::Result<bool, String> {
    match super::follow::call_raw(shared, node, "GET", "/fleet/v1/presence", None, 1 << 20).await {
        Ok(b) => {
            let v = serde_json::from_slice::<Value>(&b).ok();
            keep_said(&mut shared.lock(), node, v.as_ref());
            Ok(true)
        }
        Err(e) if e.downcast_ref::<super::follow::Asleep>().is_some() => {
            presence::asleep(&mut shared.lock(), node);
            Ok(false)
        }
        Err(e) => Err(clean(&format!("{e:#}"))),
    }
}

/// Whether `c` (on here) runs this step: no peer runs it, or this Mac's
/// turn-on is the later one. Kept for the apps and `wh fleet controllers`,
/// and said in the log once when it changes.
pub async fn may_run(shared: &Shared, c: Ctl) -> bool {
    let mut asked = BTreeSet::new();
    let gate = loop {
        let (me, mine, peers) = {
            let core = shared.lock();
            (core.fleet.node().unwrap_or_default().to_string(), since(&core, c), views(&core))
        };
        match decide(c, &me, mine, &peers, link::now_ms()) {
            Gate::Ask(node) if asked.insert(node.clone()) => {
                if let Err(why) = ask(shared, &node).await {
                    let name = &node;
                    break Gate::Hold(format!("{} waits: this Mac can't tell whether {name} runs it ({why})", c.name()));
                }
            }
            Gate::Ask(node) => {
                let name = &node;
                break Gate::Hold(format!("{} waits: {name} answered, but not whether it runs it", c.name()));
            }
            g => break g,
        }
    };
    let mut core = shared.lock();
    // A peer runs it: it stays off here, said once, until it's turned on
    // here again.
    if let Gate::Yield(why) = &gate {
        say!("fleet: {why}");
        if let Err(e) = core.store.meta_set(c.yielded_key(), why) {
            say!("fleet: keeping that {} yielded: {e:#}", c.name());
        }
        core.link.held.remove(c.key());
        core.live_changed();
        return false;
    }
    let was = core.link.held.get(c.key()).cloned();
    let now = match gate {
        Gate::Hold(why) => Some(why),
        _ => None,
    };
    if was != now {
        match &now {
            Some(why) => say!("fleet: {why}"),
            None => say!("fleet: {} runs here again", c.name()),
        }
        match &now {
            Some(why) => core.link.held.insert(c.key().into(), why.clone()),
            None => core.link.held.remove(c.key()),
        };
        core.live_changed();
    }
    now.is_none()
}

/// What `c` waits on, while its switch is on here: the peer it yielded to,
/// or what this Mac can't tell yet.
pub fn held(core: &Core, c: Ctl) -> Option<String> {
    if !switch(core, c) {
        return None;
    }
    not_turned_on(core, c).or_else(|| yielded(core, c)).or_else(|| core.link.held.get(c.key()).cloned())
}

/// What Attention shows of controllers held here.
pub fn attention(core: &Core) -> Vec<Value> {
    Ctl::ALL
        .into_iter()
        .filter_map(|c| held(core, c).map(|t| json!({ "docket": null, "title": c.name(), "kind": "fleet-controller", "controller": c.key(), "text": t, "at": null })))
        .collect()
}

// ---- the hand-over: the Mac giving it up ----

fn words_ok(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max
}

/// `owner/name`, as GitHub names a repo.
pub fn repo_ok(r: &str) -> bool {
    r.len() <= 200
        && r.split_once('/').is_some_and(|(o, n)| {
            [o, n].iter().all(|p| words_ok(p, 100) && *p != "." && *p != ".." && p.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')))
        })
}

/// A Linear team's key: `ENG`.
pub fn team_ok(t: &str) -> bool {
    words_ok(t, 20) && t.chars().all(|c| c.is_ascii_alphanumeric())
}

/// The list a hand-over's query names: `a,b,c`, each checked.
pub fn read_list(q: Option<&str>, ok: fn(&str) -> bool) -> Result<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    for x in q.unwrap_or_default().split(',').filter(|x| !x.is_empty()) {
        if !ok(x) {
            bail!("{x:?} isn't a name this takes");
        }
        out.insert(x.to_string());
    }
    if out.len() > MAX_ASKED {
        bail!("more than {MAX_ASKED} names");
    }
    Ok(out)
}

/// The states a PR's row moves in. A round in progress never moves.
const MOVES: [&str; 3] = ["queued", "posted", "unrequested"];

/// What this Mac would hand over of `c` to a peer that reviews `repos` (or
/// builds them, and takes in `teams`): the facts, and the rows only when
/// it has `c` off and nothing in flight.
pub fn handover(core: &Core, c: Ctl, repos: &BTreeSet<String>, teams: &BTreeSet<String>) -> Result<Value> {
    let node = core.fleet.node().unwrap_or_default();
    let is_on = on(core, c);
    let mut v = json!({ "v": HANDOVER_V, "controller": c.key(), "node": node, "on": is_on, "since": since(core, c) });
    match c {
        Ctl::Review => {
            let prs = crate::review::all_shared(core)?;
            let config: BTreeSet<String> = core.review.config.as_ref().map(|(cfg, ..)| cfg.repos.keys().cloned().collect()).unwrap_or_default();
            let in_flight: Vec<Value> =
                prs.iter().filter(|p| p.state == "reviewing").take(100).map(|p| json!({ "repo": p.repo, "pr": p.pr, "round": p.round, "phase": p.phase() })).collect();
            // What isn't reviewed at the peer: a repo this Mac reviews, or one
            // it has open PRs of, that the peer's config doesn't name.
            let mut uncovered: BTreeMap<String, usize> = config.iter().filter(|r| !repos.contains(*r)).map(|r| (r.clone(), 0)).collect();
            for p in prs.iter().filter(|p| !p.finished() && !repos.contains(&p.repo)) {
                *uncovered.entry(p.repo.clone()).or_default() += 1;
            }
            v["in_flight"] = json!(in_flight);
            v["uncovered"] = json!(uncovered.into_iter().take(MAX_ASKED).map(|(repo, prs)| json!({ "repo": repo, "prs": prs })).collect::<Vec<_>>());
            let moving = prs.iter().filter(|p| repos.contains(&p.repo) && MOVES.contains(&p.state.as_str())).count();
            if moving > MAX_ROWS {
                v["too_many"] = json!(moving);
            }
            let ready = !is_on && in_flight.is_empty() && moving <= MAX_ROWS;
            v["ready"] = json!(ready);
            if ready {
                let rows: Vec<Value> = prs
                    .iter()
                    .filter(|p| repos.contains(&p.repo) && MOVES.contains(&p.state.as_str()))
                    .map(|p| {
                        json!({
                            "repo": p.repo, "pr": p.pr, "state": p.state, "round": p.round, "head": p.head, "reviewed_head": p.reviewed_head,
                            "requested_at": p.requested_at, "posted_at": p.posted_at, "trigger": p.trigger, "verdict": p.verdict,
                            "docket": crate::review::docket_of(core, &p.key()),
                        })
                    })
                    .collect();
                v["rows"] = json!(rows);
            }
        }
        Ctl::Build => {
            let tasks = crate::build::all(core)?;
            let cfg = core.build.config.as_ref().map(|(cfg, ..)| cfg.clone());
            let queued: Vec<Value> = tasks.iter().filter(|t| t.state == "queued").take(100).map(|t| json!({ "docket": t.docket, "key": t.key })).collect();
            let offers = core.store.meta_get("build.linear.offers").ok().flatten().and_then(|s| serde_json::from_str::<BTreeMap<String, Value>>(&s).ok()).map_or(0, |o| o.len());
            // What its intake takes in that the peer's wouldn't. Its Builds
            // stay with their dockets, so they aren't counted.
            let (mine_r, mine_t) = cfg.as_deref().map(build_intake).unwrap_or_default();
            let uncovered_repos: Vec<Value> = mine_r.iter().filter(|r| !repos.contains(*r)).take(MAX_ASKED).map(|r| json!({ "repo": r })).collect();
            let uncovered_teams: Vec<&String> = mine_t.iter().filter(|t| !teams.contains(*t)).take(MAX_ASKED).collect();
            v["queued"] = json!(queued);
            v["offers"] = json!(offers);
            v["uncovered"] = json!(uncovered_repos);
            v["uncovered_teams"] = json!(uncovered_teams);
            // The keys the peer's intake would take in: a Linear issue of its
            // teams, a GitHub issue of its repos. All of them, or none.
            let handled: BTreeSet<String> = core.store.meta_get("build.linear.handled").ok().flatten().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
            let theirs = |k: &str| match k.split_once('#') {
                Some((repo, _)) => repos.contains(repo),
                None => crate::linear::is_key(k) && k.split_once('-').is_some_and(|(t, _)| teams.contains(t)),
            };
            let keys: BTreeSet<&str> = handled.iter().map(String::as_str).chain(tasks.iter().map(|t| t.key.as_str())).filter(|k| theirs(k)).collect();
            if keys.len() > MAX_ROWS {
                v["too_many"] = json!(keys.len());
            }
            let ready = !is_on && queued.is_empty() && offers == 0 && keys.len() <= MAX_ROWS;
            v["ready"] = json!(ready);
            if ready {
                v["keys"] = json!(keys);
            }
        }
    }
    Ok(v)
}

/// The peer took the hand-over: each review it took says where its next
/// round is, on this Mac's docket, once.
pub fn taken(core: &mut Core, c: Ctl, by: &str, keys: &[String]) -> Result<usize> {
    if c != Ctl::Review || on(core, c) {
        return Ok(0);
    }
    let name = by;
    let mut n = 0;
    for key in keys.iter().take(MAX_ROWS) {
        let Some(mut p) = crate::review::get(core, key)? else { continue };
        if p.extra.get("moved_to").and_then(|m| m["node"].as_str()) == Some(by) || !MOVES.contains(&p.state.as_str()) {
            continue;
        }
        p.extra.insert("moved_to".into(), json!({ "node": by, "at": crate::time::now() }));
        let docket = crate::review::docket_of(core, key);
        core.store.put_review_pr(key, &p.repo, p.pr, docket.as_deref(), &serde_json::to_string(&p)?)?;
        if docket.as_deref().is_some_and(|d| core.writable(d)) {
            crate::review::event(core, &p, "moved", json!({ "to": by, "name": name, "round": p.round }), &Who::Hub)?;
        }
        n += 1;
    }
    if n > 0 {
        core.live_changed();
    }
    Ok(n)
}

// ---- the hand-over: the Mac taking it ----

/// How a turn-on goes.
#[derive(Clone, Copy, Debug, Default)]
pub struct Opts {
    /// The peer is gone: turn on without its word or its hand-over.
    pub peer_away: bool,
    /// Turn on although the peer covers repos (or teams) this Mac doesn't.
    pub drop_repos: bool,
}

/// One PR's row as a peer handed it over, checked.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub repo: String,
    pub pr: i64,
    pub state: String,
    pub round: i64,
    pub head: Option<String>,
    pub reviewed_head: Option<String>,
    pub requested_at: Option<String>,
    pub posted_at: Option<String>,
    pub trigger: Option<String>,
    pub verdict: Option<String>,
    pub docket: Option<String>,
}

/// What a turn-on takes: from which peer, and what.
#[derive(Clone, Debug, Default)]
pub struct Taking {
    pub from: Option<String>,
    pub rows: Vec<Row>,
    pub keys: Vec<String>,
    /// What was let go with `--drop-repos`, said on the way.
    pub dropped: Vec<String>,
}

fn opt_str(v: &Value, what: &str, ok: impl Fn(&str) -> bool) -> Result<Option<String>> {
    match v {
        Value::Null => Ok(None),
        Value::String(s) if ok(s) => Ok(Some(s.clone())),
        _ => bail!("its {what} is out of shape"),
    }
}

fn sha_ok(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn at_ok(s: &str) -> bool {
    s.len() <= 40 && time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).is_ok()
}

/// One row, every field checked; a repo this Mac doesn't review is refused.
pub fn read_row(v: &Value, repos: &BTreeSet<String>) -> Result<Row> {
    let repo = v["repo"].as_str().filter(|r| repo_ok(r)).ok_or_else(|| anyhow!("a row's repo is out of shape"))?.to_string();
    if !repos.contains(&repo) {
        bail!("a row for {repo}, which this Mac doesn't review");
    }
    let pr = v["pr"].as_i64().filter(|n| (1..=1_000_000_000).contains(n)).ok_or_else(|| anyhow!("{repo}: its number is out of shape"))?;
    let state = v["state"].as_str().filter(|s| MOVES.contains(s)).ok_or_else(|| anyhow!("{repo}#{pr}: its state isn't one that moves"))?.to_string();
    let round = v["round"].as_i64().filter(|n| (0..=10_000).contains(n)).ok_or_else(|| anyhow!("{repo}#{pr}: its round is out of shape"))?;
    let docket = opt_str(&v["docket"], "docket", |d| super::DocketId::parse(d).is_some_and(|i| i.shape() == super::Shape::Fleet))?;
    Ok(Row {
        head: opt_str(&v["head"], "head", sha_ok)?,
        reviewed_head: opt_str(&v["reviewed_head"], "reviewed head", sha_ok)?,
        requested_at: opt_str(&v["requested_at"], "request time", at_ok)?,
        posted_at: opt_str(&v["posted_at"], "post time", at_ok)?,
        trigger: opt_str(&v["trigger"], "trigger", |t| matches!(t, "request" | "re-request" | "manual"))?,
        verdict: opt_str(&v["verdict"], "verdict", |s| words_ok(s, 40) && s.bytes().all(|b| b.is_ascii_uppercase() || b == b'_'))?,
        repo,
        pr,
        state,
        round,
        docket,
    })
}

/// What a peer covers for `c` that this Mac wouldn't, as its hand-over
/// says: `owner/repo (3 open PRs)`, `Linear team ENG`.
pub fn uncovered(c: Ctl, v: &Value) -> Vec<String> {
    let list = |k: &str| v[k].as_array().cloned().unwrap_or_default();
    let mut out: Vec<String> = list("uncovered")
        .iter()
        .take(MAX_ASKED)
        .filter_map(|u| {
            let repo = u["repo"].as_str().filter(|r| repo_ok(r))?;
            let n = u["prs"].as_u64().unwrap_or(0).min(1_000_000);
            Some(if n > 0 && c == Ctl::Review { format!("{repo} ({n} open PR{})", if n == 1 { "" } else { "s" }) } else { repo.to_string() })
        })
        .collect();
    out.extend(list("uncovered_teams").iter().take(MAX_ASKED).filter_map(|t| t.as_str().filter(|t| team_ok(t)).map(|t| format!("Linear team {t}"))));
    out
}

/// The refusal for what `here` doesn't cover, in words.
pub fn uncovered_words(c: Ctl, here: &str, list: &[String]) -> String {
    let (verb, cfg, stop) = match c {
        Ctl::Review => ("reviewed", "review config", "those PRs stop being reviewed"),
        Ctl::Build => ("taken in", "build.lua", "their issues stop being taken in"),
    };
    format!("not {verb} at {here}: {}. Add them to {here}'s {cfg}, or {stop}: turn it on with --drop-repos to let them go", list.join(", "))
}

/// A peer's hand-over of `c`, read and judged on this Mac (`here`): what's
/// taken, or why not. Nothing in it is taken unless all of it reads.
#[allow(clippy::too_many_arguments)]
pub fn read_handover(c: Ctl, here: &str, from: &str, name: &str, v: &Value, repos: &BTreeSet<String>, teams: &BTreeSet<String>, opts: Opts) -> Result<Taking> {
    if v["controller"] != c.key() || v["node"] != from {
        bail!("{name}'s hand-over isn't its {}'s", c.name());
    }
    if v["on"] == true {
        bail!("{} is on at {name}: turn it off there first ({}), then turn it on here", c.name(), c.off_cmd());
    }
    let list = |k: &str| v[k].as_array().cloned().unwrap_or_default();
    match c {
        Ctl::Review => {
            let busy = list("in_flight");
            if !busy.is_empty() {
                // Its words, as far as they read: never text of its own.
                let n = |v: &Value| v.as_i64().filter(|n| (0..=1_000_000_000).contains(n)).map_or("?".to_string(), |n| n.to_string());
                let what: Vec<String> =
                    busy.iter().take(5).map(|r| format!("round {} of {}#{}", n(&r["round"]), r["repo"].as_str().filter(|r| repo_ok(r)).unwrap_or("a repo"), n(&r["pr"]))).collect();
                bail!(
                    "{} in flight on {name} ({}{}): let {} post, or dismiss {}, there first",
                    if busy.len() == 1 { "a round is" } else { "rounds are" },
                    what.join(", "),
                    if busy.len() > 5 { format!(" and {} more", busy.len() - 5) } else { String::new() },
                    if busy.len() == 1 { "it" } else { "them" },
                    if busy.len() == 1 { "it" } else { "them" }
                );
            }
        }
        Ctl::Build => {
            let queued = list("queued");
            if !queued.is_empty() {
                let what: Vec<&str> = queued.iter().take(5).filter_map(|q| q["docket"].as_str().filter(|d| super::DocketId::parse(d).is_some())).collect();
                bail!(
                    "{} Build{} queued on {name} ({}): start or discard {} there first",
                    queued.len(),
                    if queued.len() == 1 { " is" } else { "s are" },
                    what.join(", "),
                    if queued.len() == 1 { "it" } else { "them" }
                );
            }
            let offers = v["offers"].as_u64().unwrap_or(0);
            if offers > 0 {
                bail!(
                    "{offers} Linear offer{} wait{} for your answer on {name}: answer {} there first",
                    if offers == 1 { "" } else { "s" },
                    if offers == 1 { "s" } else { "" },
                    if offers == 1 { "it" } else { "them" }
                );
            }
        }
    }
    if let Some(n) = v["too_many"].as_u64() {
        bail!("{name} has {n} {} to hand over, more than a hand-over carries ({MAX_ROWS}): nothing was taken", if c == Ctl::Review { "PRs" } else { "handled issues" });
    }
    if v["ready"] != true {
        bail!("{name} isn't ready to hand {} over", c.name());
    }
    let dropped = uncovered(c, v);
    if !dropped.is_empty() && !opts.drop_repos {
        bail!("{}", uncovered_words(c, here, &dropped));
    }
    let mut t = Taking { from: Some(from.to_string()), dropped, ..Default::default() };
    match c {
        Ctl::Review => {
            let rows = list("rows");
            if rows.len() > MAX_ROWS {
                bail!("{name} handed over more than {MAX_ROWS} rows");
            }
            let mut seen = BTreeSet::new();
            for r in &rows {
                let row = read_row(r, repos).map_err(|e| anyhow!("{name}'s hand-over: {e:#}; nothing was taken"))?;
                if !seen.insert((row.repo.clone(), row.pr)) {
                    bail!("{name}'s hand-over has {}#{} twice; nothing was taken", row.repo, row.pr);
                }
                t.rows.push(row);
            }
        }
        Ctl::Build => {
            let keys = list("keys");
            if keys.len() > MAX_ROWS {
                bail!("{name} handed over more than {MAX_ROWS} keys");
            }
            for k in &keys {
                let k = k.as_str().ok_or_else(|| anyhow!("{name}'s hand-over: a key isn't text; nothing was taken"))?;
                let ok = match k.split_once('#') {
                    Some((repo, n)) => repos.contains(repo) && n.parse::<i64>().is_ok_and(|n| n > 0) && repo_ok(repo),
                    None => crate::linear::is_key(k) && k.len() <= 40 && k.split_once('-').is_some_and(|(team, _)| teams.contains(team)),
                };
                if !ok {
                    bail!("{name}'s hand-over: {:?} isn't an issue this Mac takes in; nothing was taken", k.chars().take(60).collect::<String>());
                }
                t.keys.push(k.to_string());
            }
        }
    }
    Ok(t)
}

/// The repos (and teams) this Mac covers for `c`, from its config.
fn covers(shared: &Shared, c: Ctl) -> Result<(BTreeSet<String>, BTreeSet<String>)> {
    match c {
        Ctl::Review => {
            let cfg = crate::review::config(shared)?;
            Ok((cfg.repos.keys().cloned().collect(), BTreeSet::new()))
        }
        Ctl::Build => Ok(build_intake(&*crate::build::config(shared)?)),
    }
}

/// Why `c` couldn't run here: this Mac's config gives it nothing to do.
fn nothing_here(c: Ctl) -> String {
    match c {
        Ctl::Review => "this Mac's review config names no repos: add them to its review.lua first".into(),
        Ctl::Build => "this Mac's Build has no intake: give its build.lua a GitHub label (sources.github.label) or Linear teams (sources.linear) first".into(),
    }
}

/// A peer's words in a message here: what doesn't show taken out, and cut.
pub fn clean(s: &str) -> String {
    let mut out: String =
        s.chars().map(|c| if c.is_control() || matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}') { ' ' } else { c }).take(600).collect();
    if s.chars().count() > 600 {
        out.push('…');
    }
    out
}

/// A query value, percent-encoded.
fn enc(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn joined(s: &BTreeSet<String>) -> String {
    s.iter().map(|x| enc(x)).collect::<Vec<_>>().join(",")
}

/// The path a hand-over of `c` is asked at.
pub fn handover_path(c: Ctl, repos: &BTreeSet<String>, teams: &BTreeSet<String>) -> String {
    format!("/fleet/v1/controllers/{}?repos={}&teams={}", c.key(), joined(repos), joined(teams))
}

/// Ask `node` for its hand-over of `c`, as this Mac covers it.
pub async fn fetch(shared: &Shared, c: Ctl, node: &str, repos: &BTreeSet<String>, teams: &BTreeSet<String>) -> Result<Value> {
    let got = super::follow::call_raw(shared, node, "GET", &handover_path(c, repos, teams), None, MAX_HANDOVER).await?;
    // An older build answers a route it doesn't know with the app's page.
    serde_json::from_slice::<Value>(&got)
        .ok()
        .filter(|v| v["v"] == HANDOVER_V)
        .ok_or_else(|| anyhow!("{node} answered with no hand-over: it runs an older Wheelhouse. Update both Macs to the same build first"))
}

/// Refuse turning Review or Build on here when `execution.control` links this
/// hub to another control plane (docs/fleet-v2.md §25.1, M4r1-B4, #23).
pub fn refuse_if_linked(core: &Core) -> Result<()> {
    if let Some(msg) = crate::control::role::linked_refusal(core) {
        bail!("{msg}");
    }
    Ok(())
}

/// Before `c` is turned on here: refused when linked to another control plane
/// (§25.1), or when a peer runs it or can't be asked (unless `--peer-away`),
/// and the peer's hand-over read. Nothing is written yet.
pub async fn prepare_on(shared: &Shared, c: Ctl, opts: Opts) -> Result<Taking> {
    let peers: Vec<(String, String)> = {
        let core = shared.lock();
        refuse_if_linked(&core)?;
        if !core.link.in_fleet() {
            return Ok(Taking::default());
        }
        super::store::peers(core.store.conn())?.into_iter().map(|p| (p.node.clone(), p.node)).collect()
    };
    let (repos, teams) = covers(shared, c)?;
    let mut taking = Taking::default();
    for (name, node) in peers {
        // Its word now, live: never only what was last heard.
        let answered = match ask(shared, &node).await {
            Ok(a) => a,
            Err(why) => bail!("{} wasn't turned on: this Mac can't tell whether {name} runs it ({}). Try again once it answers", c.name(), clean(&why)),
        };
        if !answered {
            if opts.peer_away {
                say!("fleet: {} turned on here with {name} away, without its hand-over", c.name());
                continue;
            }
            let last = shared.lock().link.presence.get(&node).and_then(|p| p.last_heard);
            let said = shared.lock().link.presence.get(&node).and_then(|p| p.controllers.clone()).and_then(|s| s.ok()).and_then(|s| s.get(&c).copied());
            let what = match (said, last) {
                (Some(s), Some(t)) => format!("it last said {} is {} ({} ago)", c.name(), if s.on { "on" } else { "off" }, presence::ago(link::now_ms().saturating_sub(t))),
                _ => "it hasn't been heard from".into(),
            };
            bail!(
                "{} wasn't turned on: {name} is asleep or away, and {what}. Wake it to move {} (its working state comes with it), or, if {name} is gone, turn it on with --peer-away: {} will run here without the hand-over, and if {name} comes back with it on, it stays off there, as this turn-on is later",
                c.name(),
                c.name(),
                c.name()
            );
        }
        let theirs = shared.lock().link.presence.get(&node).and_then(|p| p.controllers.clone());
        match theirs {
            Some(Ok(s)) if s.get(&c).is_some_and(|s| s.on) => {
                bail!(
                    "{} is on at {name}{}: turn it off there first ({}), then turn it on here",
                    c.name(),
                    s.get(&c).and_then(|s| s.since).map(|t| format!(" (since {})", hhmm(Some(t)))).unwrap_or_default(),
                    c.off_cmd()
                )
            }
            Some(Err(why)) => bail!("{} wasn't turned on: this Mac can't read whether {name} runs it ({why})", c.name()),
            _ => {}
        }
        let v = fetch(shared, c, &node, &repos, &teams).await.map_err(|e| anyhow!("{} wasn't turned on: {}", c.name(), clean(&format!("{e:#}"))))?;
        let here = shared.lock().fleet.node().unwrap_or("this Mac").to_string();
        let t = read_handover(c, &here, &node, &name, &v, &repos, &teams, opts).map_err(|e| anyhow!("{} wasn't turned on: {}", c.name(), clean(&format!("{e:#}"))))?;
        taking.from = t.from;
        taking.rows.extend(t.rows);
        taking.keys.extend(t.keys);
        taking.dropped.extend(t.dropped);
    }
    Ok(taking)
}

/// Whether `r` is newer than the row this Mac has: a later round, or the
/// same round asked or posted later.
fn newer(r: &Row, mine: &Pr) -> bool {
    (r.round, r.requested_at.as_deref(), r.posted_at.as_deref()) > (mine.round, mine.requested_at.as_deref(), mine.posted_at.as_deref())
}

/// Take what a turn-on read: Review's rows (new ones, or newer than this
/// Mac's), Build's handled keys. Returns the review keys taken.
pub fn import(core: &mut Core, c: Ctl, t: &Taking) -> Result<Vec<String>> {
    let Some(from) = t.from.as_deref() else { return Ok(Vec::new()) };
    let mut took = Vec::new();
    match c {
        Ctl::Review => {
            let now = crate::time::now();
            for r in &t.rows {
                let key = format!("{}#{}", r.repo, r.pr);
                let moved_from = json!({ "node": from, "docket": r.docket, "round": r.round, "at": now });
                let (mut p, docket) = match crate::review::get(core, &key)? {
                    None => {
                        let mut p = Pr::new(&r.repo, r.pr);
                        p.created_at = Some(now.clone());
                        (p, None)
                    }
                    Some(mine) if newer(r, &mine) => (mine, crate::review::docket_of(core, &key)),
                    Some(mut mine) => {
                        // Nothing newer there: this Mac's stands, and it's here again.
                        if mine.extra.remove("moved_to").is_some() {
                            let d = crate::review::docket_of(core, &key);
                            core.store.put_review_pr(&key, &mine.repo, mine.pr, d.as_deref(), &serde_json::to_string(&mine)?)?;
                        }
                        continue;
                    }
                };
                p.state = r.state.clone();
                p.round = r.round;
                p.head = r.head.clone();
                p.reviewed_head = r.reviewed_head.clone();
                p.requested_at = r.requested_at.clone();
                p.posted_at = r.posted_at.clone();
                p.trigger = r.trigger.clone();
                p.verdict = r.verdict.clone();
                // What a round of this Mac's left behind is no longer so.
                p.phase = None;
                p.round_head = None;
                p.post_decision = None;
                p.start_error = None;
                p.start_failed_epoch = None;
                p.updated_at = Some(now.clone());
                p.extra.remove("moved_to");
                p.extra.insert("moved_from".into(), moved_from);
                core.store.put_review_pr(&key, &p.repo, p.pr, docket.as_deref(), &serde_json::to_string(&p)?)?;
                // A docket of its own already: the next round goes on it, and
                // it says where the rounds between were.
                if docket.as_deref().is_some_and(|d| core.writable(d)) {
                    continued(core, &p)?;
                }
                took.push(key);
            }
        }
        Ctl::Build => {
            if !t.keys.is_empty() {
                let mut h: BTreeSet<String> = core.store.meta_get("build.linear.handled")?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
                h.extend(t.keys.iter().cloned());
                core.store.meta_set("build.linear.handled", &serde_json::to_string(&h)?)?;
            }
        }
    }
    core.live_changed();
    Ok(took)
}

/// On a moved PR's docket: where its rounds were before, once.
pub fn continued(core: &mut Core, p: &Pr) -> Result<()> {
    let Some(m) = p.extra.get("moved_from").filter(|m| m.is_object()).cloned() else { return Ok(()) };
    let name = m["node"].as_str().unwrap_or_default();
    crate::review::event(core, p, "continued", json!({ "from_node": m["node"], "from_docket": m["docket"], "name": name, "rounds": m["round"] }), &Who::Hub)
}

/// Tell the peer its hand-over was taken: it says so on its dockets.
pub async fn tell_taken(shared: &Shared, c: Ctl, from: &str, keys: Vec<String>) {
    if keys.is_empty() {
        return;
    }
    let path = format!("/fleet/v1/controllers/{}/taken", c.key());
    if let Err(e) = super::follow::call_raw(shared, from, "POST", &path, Some(&json!({ "keys": keys })), 1 << 20).await {
        say!("fleet: {from} wasn't told its {} hand-over was taken: {}", c.name(), clean(&format!("{e:#}")));
    }
}

// ---- the check: `wh fleet controllers` ----

/// Where each controller runs, whether it waits, and whether moving it is
/// safe now; asking the peers live.
pub async fn status(shared: &Shared) -> Value {
    let peers: Vec<(String, String)> = {
        let core = shared.lock();
        if core.link.in_fleet() { super::store::peers(core.store.conn()).unwrap_or_default().into_iter().map(|p| (p.node.clone(), p.node)).collect() } else { Vec::new() }
    };
    for (node, _) in &peers {
        let _ = ask(shared, node).await;
    }
    let mut out = Vec::new();
    for c in Ctl::ALL {
        let (here_on, here_since, here_held, in_flight, me) = {
            let core = shared.lock();
            let in_flight = match c {
                Ctl::Review => crate::review::all_shared(&core).unwrap_or_default().iter().filter(|p| p.state == "reviewing").count(),
                Ctl::Build => crate::build::all(&core).unwrap_or_default().iter().filter(|t| t.state == "queued").count(),
            };
            (on(&core, c), since(&core, c), held(&core, c), in_flight, core.fleet.node().unwrap_or("this Mac").to_string())
        };
        let covers = covers(shared, c);
        let mut ps = Vec::new();
        for (node, name) in &peers {
            let (awake, last, said) = {
                let core = shared.lock();
                let p = core.link.presence.get(node).cloned().unwrap_or_default();
                // Awake, and no connect failed since it was last heard.
                let answering = presence::awake(&core, node) && !(p.asleep_at.is_some() && p.asleep_at >= p.last_heard);
                (answering, p.last_heard, p.controllers.clone())
            };
            let said = said.and_then(|s| s.ok()).and_then(|s| s.get(&c).copied());
            // Moving it here from this peer: its hand-over, judged as a
            // turn-on would; what this Mac wouldn't cover named even while
            // it's still on there.
            let take = if here_on || !awake {
                Value::Null
            } else {
                match &covers {
                    Err(e) => json!({ "safe": false, "why": format!("this Mac's config: {e:#}") }),
                    // Nothing this Mac would run: turning it on here does nothing.
                    Ok((repos, teams)) if repos.is_empty() && teams.is_empty() => json!({ "safe": false, "why": nothing_here(c) }),
                    Ok((repos, teams)) => match fetch(shared, c, node, repos, teams).await {
                        Ok(v) => {
                            let left = uncovered(c, &v);
                            let not = (!left.is_empty()).then(|| uncovered_words(c, &me, &left));
                            match read_handover(c, &me, node, name, &v, repos, teams, Opts::default()) {
                                Ok(t) => json!({ "safe": true, "rows": t.rows.len() + t.keys.len() }),
                                Err(e) => json!({ "safe": false, "why": clean(&format!("{e:#}")), "uncovered": not.map(|n| clean(&n)) }),
                            }
                        }
                        Err(e) => json!({ "safe": false, "why": clean(&format!("{e:#}")) }),
                    },
                }
            };
            ps.push(json!({ "node": node, "name": name, "awake": awake, "last_heard": last, "on": said.map(|s| s.on), "since": said.and_then(|s| s.since), "take": take }));
        }
        out.push(json!({ "controller": c.key(), "name": c.name(), "node": me, "on": here_on, "since": here_since, "held": here_held, "in_flight": in_flight, "peers": ps }));
    }
    json!({ "controllers": out })
}

#[cfg(test)]
mod tests;
