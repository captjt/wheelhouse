//! A docket's pen (fleet phase 6): which Mac writes it now. A person
//! passes it, from either Mac's app or CLI, never an agent: giving it from
//! the Mac that holds it, or asking for it from the other. Both are live
//! calls to the other Mac, and fail at once when it's asleep: a pen is
//! never queued, and never taken from a Mac that didn't hand it over.
//!
//! The pen itself is a hub-signed `pen` entry on the docket's one chain,
//! naming the node it goes to and who asked (`record::fold::PEN`); the
//! store refuses any write from a node not holding it.

use super::link;
use crate::hub::{Core, Shared, Who};
use axum::http::StatusCode;
use serde_json::{Value, json};

/// This hub passes pens (`hello`'s `pen`): a peer that doesn't say so is
/// never given one, nor asked.
pub const PEN: u64 = 1;

/// How long an ask waits for the pen to arrive here, once the holder wrote it.
const ARRIVES: std::time::Duration = std::time::Duration::from_millis(if cfg!(test) { 300 } else { 10_000 });

pub type Refused = (StatusCode, String);

fn refuse(s: StatusCode, m: impl Into<String>) -> Refused {
    (s, m.into())
}

/// Whether `node` said it passes pens.
pub fn speaks_pen(core: &Core, node: &str) -> bool {
    super::store::peers(core.store.conn()).unwrap_or_default().into_iter().find(|p| p.node == node).and_then(|p| p.hello).and_then(|h| h["pen"].as_u64()).is_some_and(|v| v >= PEN)
}

/// The node holding `docket`'s pen: this one, or the other Mac.
pub fn holder(core: &Core, docket: &str) -> Option<String> {
    core.pen_away(docket).or_else(|| core.fleet.node().map(str::to_string))
}

/// Whether `docket` is one whose pen may move: a fleet docket this hub
/// holds, and not a memory docket (memory is written on each Mac for its
/// own agents).
fn movable(core: &Core, docket: &str) -> Result<(), Refused> {
    if !crate::fleet::is_fleet(docket) || core.link.roster.is_none() {
        return Err(refuse(StatusCode::CONFLICT, format!("{docket} has no pen to pass: it's on this Mac alone")));
    }
    if core.store.state(docket).ok().flatten().is_none() {
        return Err(refuse(StatusCode::NOT_FOUND, format!("no docket {docket}")));
    }
    // Between two Macs only: the moved entries reach a third through
    // neither of them (each Mac serves what it wrote, and a docket's home
    // follows the Mac holding its pen), so it would be left with a gap.
    let live = core.link.roster.as_ref().map_or(0, |r| r.nodes.values().filter(|n| n.revoked_at.is_none()).count());
    if live > 2 {
        return Err(refuse(StatusCode::CONFLICT, format!("a pen passes between two Macs, and this fleet has {live}: {docket}'s stays where it is")));
    }
    let memory = core.store.meta_like("memory.docket.").unwrap_or_default();
    if memory.iter().any(|(_, d)| d == docket) {
        return Err(refuse(StatusCode::CONFLICT, format!("{docket} keeps a repo's memory: each Mac writes its own, so its pen stays")));
    }
    Ok(())
}

/// The other live node a pen goes to: the one named, or the fleet's only other.
fn other_node(core: &Core, to: Option<&str>) -> Result<String, Refused> {
    let me = core.fleet.node().unwrap_or_default();
    let r = core.link.roster.as_ref().ok_or_else(|| refuse(StatusCode::CONFLICT, "this Mac isn't in a fleet"))?;
    let live: Vec<&String> = r.nodes.iter().filter(|(n, x)| n.as_str() != me && x.revoked_at.is_none()).map(|(n, _)| n).collect();
    match to {
        Some(t) if live.iter().any(|n| n.as_str() == t) => Ok(t.to_string()),
        Some(t) => Err(refuse(StatusCode::BAD_REQUEST, format!("{t} isn't another Mac of this fleet's"))),
        None if live.len() == 1 => Ok(live[0].clone()),
        None if live.is_empty() => Err(refuse(StatusCode::CONFLICT, "there's no other Mac in this fleet to pass the pen to")),
        None => Err(refuse(StatusCode::BAD_REQUEST, "name the Mac the pen goes to (--to)")),
    }
}

/// What a `pen` entry says: where it goes, and who asked, on which Mac.
fn data(to: &str, on: &str, how: &str) -> Value {
    json!({ "to": to, "request": { "by": "you", "on": on, "how": how } })
}

/// A live call about a pen to `node`, counted with what became of it.
async fn call(shared: &Shared, node: &str, docket: &str, how: &str, body: Value) -> Result<Value, Refused> {
    let r = super::follow::call(shared, node, "POST", "/fleet/v1/pen", Some(&body)).await;
    let outcome = match &r {
        Ok(_) => "sent",
        Err(e) if e.downcast_ref::<super::follow::Asleep>().is_some() => "asleep",
        Err(e) if e.downcast_ref::<super::follow::NoAnswer>().is_some() => "unknown",
        Err(_) => "refused",
    };
    let _ = super::store::count_write(shared.lock().store.conn(), docket, node, crate::record::fold::PEN, how, outcome);
    r.map_err(|e| match outcome {
        "asleep" => {
            let asleep = super::presence::asleep_words(&shared.lock(), node);
            refuse(StatusCode::SERVICE_UNAVAILABLE, format!("{asleep}: {docket}'s pen didn't move. Try again when it's awake"))
        }
        "unknown" => refuse(StatusCode::GATEWAY_TIMEOUT, format!("{e:#}: look at {docket} on {node} before trying again")),
        _ => refuse(StatusCode::BAD_GATEWAY, format!("{e:#}")),
    })
}

/// The work to hand over with `docket`'s pen, from this Mac's own folder
/// for it, bundled off the lock (`fleet::work`): none when it has no
/// folder here, or it isn't a git worktree. Too big, or git failing, and
/// the pen doesn't move.
async fn pack_work(shared: &Shared, docket: &str) -> Result<Option<(std::path::PathBuf, super::work::Meta)>, Refused> {
    let Some(dir) = super::work::folder(&shared.lock(), docket) else { return Ok(None) };
    match super::work::pack(docket, &dir).await {
        Ok(Some(m)) => Ok(Some((dir, m))),
        Ok(None) => Ok(None),
        Err(e) => Err(refuse(StatusCode::CONFLICT, format!("{e:#}: the pen stays here"))),
    }
}

/// A `pen` entry's data, with the work it hands over.
fn with_work(mut d: Value, work: &Option<(std::path::PathBuf, super::work::Meta)>) -> Value {
    if let Some((_, m)) = work {
        d["work"] = m.json();
    }
    d
}

/// This Mac's worktree for `docket`, handed off to `to`: kept as it was.
fn gave(core: &Core, docket: &str, to: &str, work: &Option<(std::path::PathBuf, super::work::Meta)>) {
    // Only this pen's bundle is served from now on.
    if let Some((_, m)) = work {
        super::work::release(docket, m);
    }
    super::work::forget_bundles(core, docket, work.as_ref().and_then(|(_, m)| m.sha256.as_deref()));
    if let Some((dir, m)) = work
        && let Err(e) = super::work::note(core, docket, "gave", dir, m.branch.as_deref().unwrap_or_default(), to, m)
    {
        say!("fleet: couldn't note {docket}'s worktree as handed off: {e:#}");
    }
}

/// The Mac `docket`'s pen can be handed to from here now, for the apps'
/// Hand to: held here, movable, the fleet's one other live node, and it
/// passes pens. None otherwise (the CLI names the Mac when there are more).
pub fn hand_target(core: &Core, docket: &str) -> Option<String> {
    if core.pen_away(docket).is_some() || movable(core, docket).is_err() {
        return None;
    }
    other_node(core, None).ok().filter(|to| speaks_pen(core, to))
}

/// The agents at work on `docket` here now, by address: giving its pen
/// is refused while there are any, unless forced.
pub fn agents_here(core: &Core, docket: &str) -> Vec<String> {
    agents_on(core, docket).into_iter().map(|(a, _)| a).collect()
}

/// The agents on `docket` here now: their addresses, and panes.
fn agents_on(core: &Core, docket: &str) -> Vec<(String, String)> {
    core.agents
        .by_block
        .iter()
        // One gone from its pane still counts until its grace is out and
        // it's released: a runtime's mirror replaced marks every agent
        // gone at once, for a few seconds, with none of them gone.
        .filter(|(_, t)| t.docket == docket)
        .map(|(b, _)| (core.mirror.panes.get(b).map(|p| crate::messages::addr_of(core, p)).unwrap_or_else(|| b.clone()), b.clone()))
        .collect()
}

/// Refused while an agent here works `docket`: an ask never takes the pen
/// from under one. Only a person at this Mac hands it over then (give,
/// with --force), and the agents hear it first.
fn at_work(core: &Core, docket: &str) -> Result<(), Refused> {
    let here = agents_on(core, docket);
    if here.is_empty() {
        return Ok(());
    }
    let me = core.fleet.node().unwrap_or("this Mac");
    let names: Vec<&str> = here.iter().map(|(a, _)| a.as_str()).collect();
    Err(refuse(
        StatusCode::CONFLICT,
        format!(
            "{} at work on {docket} on {me}: ask again once {}, or give the pen from {me}",
            names.join(", ") + if names.len() == 1 { " is" } else { " are" },
            if names.len() == 1 { "it's done" } else { "they're done" }
        ),
    ))
}

/// Refused while an agent is starting on `docket` here (`start::Starting`):
/// its claim would come after the pen left. `ask` is how the other Mac
/// says it (a peer asking for the pen, `false` for a give from here).
fn starting(core: &Core, docket: &str, ask: bool) -> Result<(), Refused> {
    let n = core.starting.on(docket);
    if n == 0 {
        return Ok(());
    }
    let me = core.fleet.node().unwrap_or("this Mac");
    let who = if n == 1 { "An agent is".to_string() } else { format!("{n} agents are") };
    Err(refuse(
        StatusCode::CONFLICT,
        if ask {
            format!("{who} starting on {docket} on {me}: ask again once it's done, or give the pen from {me}")
        } else {
            format!(
                "{who} starting on {docket} here: once the pen leaves, nothing it writes on {docket} is kept. Stop it once it's up, or give the pen anyway (--force), and what it writes is counted as skipped"
            )
        },
    ))
}

/// Give `docket`'s pen, held here, to the other Mac (`to`, or the fleet's
/// only other): it says first that it's awake and holds the docket, then
/// this hub writes the pen. Not while an agent here works the docket,
/// unless `force`: then each is told first, and what it would write after
/// is counted as skipped (`Core::append_entry`). Not while the work the
/// pen brought here isn't here yet, unless `without_work`: then it goes
/// without any. A person's action: the caller refuses agents.
pub async fn give(shared: &Shared, docket: &str, to: Option<&str>, force: bool, without_work: bool) -> Result<Value, Refused> {
    let to = {
        let core = shared.lock();
        movable(&core, docket)?;
        let here = agents_on(&core, docket);
        if !here.is_empty() && !force {
            let names: Vec<&str> = here.iter().map(|(a, _)| a.as_str()).collect();
            return Err(refuse(
                StatusCode::CONFLICT,
                format!(
                    "{} on {docket} here: once the pen leaves, nothing it writes on {docket} is kept. Stop it first, or give the pen anyway (--force), and what it writes is counted as skipped",
                    names.join(", ")
                ),
            ));
        }
        if let Some(h) = core.pen_away(docket) {
            return Err(refuse(StatusCode::CONFLICT, format!("{docket}'s pen is {h}'s: ask for it (wh pen ask {docket})")));
        }
        if !force {
            starting(&core, docket, false)?;
        }
        let to = other_node(&core, to)?;
        if !speaks_pen(&core, &to) {
            return Err(refuse(StatusCode::CONFLICT, format!("{to} runs a Wheelhouse that doesn't pass pens: update {to}. The pen stays here")));
        }
        let served = link::served(&core).map_err(|e| refuse(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
        if !served.has_for(docket, &to) {
            return Err(refuse(
                StatusCode::CONFLICT,
                format!("{docket} isn't served to {to}, so it can't write it: serve it to {to} first (fleet.serve, in Settings; wh fleet repos says what's served)"),
            ));
        }
        to
    };
    // The work goes with it, bundled first: nothing moves when it can't be.
    // Not while the work the pen brought here isn't here: what's here is
    // older, and bundling it would undo what the other Mac handed over.
    // Given without work, none goes.
    let waiting = super::work::waiting(&shared.lock(), docket);
    let work = match waiting {
        _ if without_work => None,
        Some(w) => {
            return Err(refuse(
                StatusCode::CONFLICT,
                format!("{w}: take it in first (wh pen work {docket} --retry), or give the pen without work (--without-work); what's on the other Mac stays there"),
            ));
        }
        None => pack_work(shared, docket).await?,
    };
    let given = give_with(shared, docket, &to, &work, force).await;
    if given.is_err()
        && let Some((_, m)) = &work
    {
        super::work::discard(&shared.lock(), docket, m);
    }
    given
}

/// The rest of a give, its work bundled: offered, then written. Forced,
/// it goes while agents work the docket here, or start on it: each one at
/// work is told, and a start under way is said on the record first.
async fn give_with(shared: &Shared, docket: &str, to: &str, work: &Option<(std::path::PathBuf, super::work::Meta)>, force: bool) -> Result<Value, Refused> {
    let to = to.to_string();
    let repo = work.as_ref().map(|(_, m)| m.repo.clone());
    call(shared, &to, docket, "give", json!({ "action": "offer", "docket": docket, "by": { "type": "person" }, "repo": repo })).await?;
    let mut core = shared.lock();
    let me = core.fleet.node().unwrap_or_default().to_string();
    // It may have moved while the other Mac answered, or an agent may
    // have started on it.
    if let Some(h) = core.pen_away(docket) {
        return Err(refuse(StatusCode::CONFLICT, format!("{docket}'s pen went to {h} meanwhile")));
    }
    let pending = core.starting.on(docket);
    if !force {
        starting(&core, docket, false)?;
    }
    // Each agent here hears it first, on the record while it's still written here.
    let here = agents_on(&core, docket);
    let hub = crate::messages::Caller { addr: crate::messages::HUB.into(), block: None, session: None, who: Who::Hub };
    for (addr, block) in &here {
        // By its pane id: exact, in any runtime.
        let told = crate::messages::send(
            &mut core,
            &hub,
            block,
            Some(format!("{docket} is written on {to} now")),
            &format!(
                "You gave {docket}'s pen to {to}: from now this Mac doesn't write {docket}. Your turns, notes and claims on it here are counted, not kept. Stop here, and go on on {to}, or ask for the pen back (wh pen ask {docket}, a person's)."
            ),
            Vec::new(),
        );
        if let Err(e) = told {
            say!("fleet: couldn't tell {addr} that {docket}'s pen left: {e:#}");
        }
    }
    // A start under way here: on the record before the pen goes, as the
    // last thing this Mac writes on it, so it's never left unsaid. Its
    // pane, once open, is followed here, and the start says it isn't kept.
    if pending > 0 {
        let what = if pending == 1 { "An agent was".to_string() } else { format!("{pending} agents were") };
        let note = format!("{what} starting on {docket} on {me} as its pen went to {to}: what it writes on {docket} there is counted, not kept.");
        core.append(docket, "note", &Who::Hub, Some(note), json!({ "via": "pen", "starting": pending })).map_err(|e| refuse(StatusCode::CONFLICT, format!("{e:#}")))?;
    }
    let s = core.append(docket, crate::record::fold::PEN, &Who::Hub, None, with_work(data(&to, &me, "give"), work)).map_err(|e| refuse(StatusCode::CONFLICT, format!("{e:#}")))?;
    gave(&core, docket, &to, work);
    let agents: Vec<&str> = here.iter().map(|(a, _)| a.as_str()).collect();
    let kept = work.as_ref().map(|(dir, _)| dir.to_string_lossy().to_string());
    Ok(json!({ "docket": docket, "seq": s.seq, "id": s.id, "to": to, "agents_here": agents, "starting": pending, "work": work.as_ref().map(|(_, m)| m.json()), "kept": kept }))
}

/// Ask the Mac holding `docket`'s pen for it: its hub passes it here now,
/// or says why not. Waits a moment for the pen to arrive. A person's
/// action: the caller refuses agents.
pub async fn ask(shared: &Shared, docket: &str) -> Result<Value, Refused> {
    let holder = {
        let core = shared.lock();
        movable(&core, docket)?;
        let Some(h) = core.pen_away(docket) else {
            return Err(refuse(StatusCode::CONFLICT, format!("{docket}'s pen is this Mac's already")));
        };
        if !speaks_pen(&core, &h) {
            return Err(refuse(StatusCode::CONFLICT, format!("{h} runs a Wheelhouse that doesn't pass pens: update {h}, or write {docket} there")));
        }
        h
    };
    let v = call(shared, &holder, docket, "ask", json!({ "action": "ask", "docket": docket, "by": { "type": "person" } })).await?;
    let seq = v["seq"].as_i64().unwrap_or(0);
    // Followed here: the holder's changes wake on it, so it's taken in at once.
    let until = tokio::time::Instant::now() + ARRIVES;
    let here = loop {
        if shared.lock().pen_away(docket).is_none() {
            break true;
        }
        if tokio::time::Instant::now() >= until {
            break false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    };
    Ok(json!({ "docket": docket, "seq": seq, "id": v["id"], "from": holder, "here": here, "work": v["work"] }))
}

/// What a peer's pen call comes to: an answer now, or the pen to hand
/// over to it (its work bundled first, off the lock: [`hand_to`]).
#[derive(Debug)]
pub enum Step {
    Answer(Value),
    Hand(String),
}

/// A peer's call about a pen, checked: `ask` (it wants the pen this hub
/// holds: written now, to it) or `offer` (it would give this hub the pen:
/// say whether it's taken). Only a person's, as the peer says; only a
/// docket served to the peer. The answer for one that isn't is the same
/// as for one that doesn't exist.
pub fn from_peer(core: &mut Core, from: &str, req: &Value) -> Result<Step, Refused> {
    let docket = req["docket"].as_str().filter(|d| d.len() <= 40 && crate::fleet::is_fleet(d)).unwrap_or_default().to_string();
    let nothing = || refuse(StatusCode::NOT_FOUND, format!("nothing at {docket} is served here"));
    if docket.is_empty() || core.store.state(&docket).ok().flatten().is_none() {
        return Err(nothing());
    }
    if req["by"]["type"] != "person" {
        return Err(refuse(StatusCode::FORBIDDEN, "a person passes a pen, never an agent"));
    }
    let live = core.link.roster.as_ref().and_then(|r| r.nodes.get(from)).is_some_and(|n| n.revoked_at.is_none());
    if !live {
        return Err(refuse(StatusCode::FORBIDDEN, format!("{from} isn't a live node of this fleet's")));
    }
    match req["action"].as_str().unwrap_or_default() {
        "ask" => {
            let served = link::served(core).map_err(|e| refuse(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
            if !core.writable(&docket) || !served.has_for(&docket, from) {
                return Err(nothing());
            }
            movable(core, &docket)?;
            if let Some(w) = super::work::waiting(core, &docket) {
                return Err(refuse(StatusCode::CONFLICT, format!("{w}: ask again once it's here")));
            }
            at_work(core, &docket)?;
            starting(core, &docket, true)?;
            Ok(Step::Hand(docket))
        }
        "offer" => {
            // Only from the Mac holding it, on one held here and taken in
            // without a stop: this hub can write from where it is.
            if core.pen_away(&docket).as_deref() != Some(from) {
                return Err(refuse(StatusCode::CONFLICT, format!("{docket}'s pen isn't {from}'s here: this Mac hasn't caught up with it yet")));
            }
            let halted = super::store::halted(core.store.conn()).unwrap_or_default().iter().any(|h| h.docket == docket);
            if halted {
                return Err(refuse(StatusCode::CONFLICT, format!("this Mac stopped following {docket}: see wh fleet")));
            }
            movable(core, &docket)?;
            // Its work comes too: this Mac needs a clone of its repo to take it in.
            if let Some(repo) = req["repo"].as_str() {
                let known = crate::memory::valid_repo(repo) && core.link.repos.folders.values().any(|f| f.repo.as_deref() == Some(repo));
                if !known {
                    return Err(refuse(
                        StatusCode::CONFLICT,
                        format!("{docket}'s work is in a clone of {repo}, and this Mac has none it knows of: open {repo} here once, then pass the pen"),
                    ));
                }
            }
            Ok(Step::Answer(json!({ "docket": docket, "taken": true })))
        }
        _ => Err(refuse(StatusCode::BAD_REQUEST, "a pen call is ask or offer")),
    }
}

/// Hand `docket`'s pen to `from`, which asked for it: its work bundled
/// first, then the pen written, if it's still this Mac's.
pub async fn hand_to(shared: &Shared, docket: &str, from: &str) -> Result<Value, Refused> {
    let work = pack_work(shared, docket).await?;
    let mut core = shared.lock();
    let written = (|| {
        if !core.writable(docket) {
            return Err(refuse(StatusCode::CONFLICT, format!("{docket}'s pen left this Mac meanwhile")));
        }
        // An agent may have come to it, or started on it, while the work was bundled.
        at_work(&core, docket)?;
        starting(&core, docket, true)?;
        core.append(docket, crate::record::fold::PEN, &Who::Hub, None, with_work(data(from, from, "ask"), &work)).map_err(|e| refuse(StatusCode::CONFLICT, format!("{e:#}")))
    })();
    let s = match written {
        Ok(s) => s,
        Err(e) => {
            if let Some((_, m)) = &work {
                super::work::discard(&core, docket, m);
            }
            return Err(e);
        }
    };
    gave(&core, docket, from, &work);
    say!("fleet: {docket}'s pen went to {from}, asked for there");
    Ok(json!({ "docket": docket, "seq": s.seq, "id": s.id, "work": work.as_ref().map(|(_, m)| m.json()) }))
}

/// The fleet log moved (taken in, or written here): the pen's rule reads
/// its nodes again, and each docket of this hub's whose pen a node it
/// revoked holds comes back here, with a `pen` to itself naming the
/// revocation (a reclaim). Only a revoked node's: the fleet log is the
/// root's alone, so nothing else takes a pen without its holder.
pub fn roster_moved(core: &mut Core) {
    let Some(r) = core.link.roster.clone() else { return };
    clear_old_halts(core);
    let nodes: Vec<(String, String, bool)> = r.nodes.values().map(|n| (n.node.clone(), n.prefix.clone(), n.revoked_at.is_some())).collect();
    if let Err(e) = core.store.put_fleet_nodes(&nodes) {
        say!("fleet: couldn't keep the fleet's nodes for the pen: {e:#}");
        return;
    }
    let me = core.fleet.node().unwrap_or_default().to_string();
    let held: Vec<(String, String)> = core
        .store
        .states()
        .unwrap_or_default()
        .iter()
        .filter(|st| core.fleet.owns(&st.id))
        .filter_map(|st| st.pen.as_ref().filter(|p| p.to != me).map(|p| (st.id.clone(), p.to.clone())))
        .collect();
    for (docket, holder) in held {
        let Some(n) = r.nodes.get(&holder).filter(|n| n.revoked_at.is_some()) else { continue };
        let data = json!({ "to": me, "request": { "by": "fleet log", "on": me, "how": "reclaim", "revoked": holder, "log": n.revoked_seq } });
        match core.append(&docket, crate::record::fold::PEN, &Who::Hub, None, data) {
            Ok(s) => {
                say!("fleet: {docket}'s pen came back here from {holder}, which the fleet log revoked (#{})", s.seq);
                // What its runs couldn't write while it was away (docs/fleet-v2.md §5.4 #6).
                if let Err(e) = crate::control::record_outbox::drain(core, &docket) {
                    say!("runs: {docket}: the entries that waited for its pen didn't go on the record: {e:#}");
                }
            }
            Err(e) => say!("fleet: couldn't take {docket}'s pen back from {holder}: {e:#}"),
        }
    }
}

/// What a build from before the pen said when it stopped a peer's strand
/// of a docket that wasn't the peer's own.
const OLD_HOME_ONLY: &str = "until two Macs write one docket, only its home node does";

/// What the bridge build (the last before the pen, the first a Mac rolls
/// back to) says when it stops a strand because two Macs wrote the docket.
/// Its words exactly: the bridge never changes them.
const BRIDGE_TWO_WRITERS: &str = "written by two Macs, which a later build allows: this build can't follow it; update to follow it again";

/// After an upgrade from a build before the pen: a peer's strand it
/// stopped only because the docket wasn't the peer's own is followed again
/// where this docket's record says the pen went to the peer before the
/// stopped entry; one the bridge stopped because two Macs wrote the docket
/// is followed again whatever (this build follows a docket as one chain,
/// and stops it again with its own reason if it must). Each one cleared is
/// logged; any other stop stays.
pub fn clear_old_halts(core: &mut Core) {
    let halts = super::store::halted(core.store.conn()).unwrap_or_default();
    for h in halts.iter().filter(|h| h.why == BRIDGE_TWO_WRITERS) {
        match super::store::unhalt(core.store.conn(), &h.docket, &h.node) {
            Ok(true) => say!("fleet: following {}'s strand of {} again: an older build stopped it at #{} as written by two Macs", h.node, h.docket, h.seq),
            Ok(false) => {}
            Err(e) => say!("fleet: couldn't follow {}'s strand of {} again: {e:#}", h.node, h.docket),
        }
    }
    for h in halts.iter().filter(|h| h.why.contains(OLD_HOME_ONLY)) {
        let passed = core
            .store
            .entries(&h.docket)
            .unwrap_or_default()
            .iter()
            .any(|s| s.seq < h.seq && s.entry().is_ok_and(|e| e.kind == crate::record::fold::PEN && crate::record::fold::pen_to(&e) == Some(h.node.as_str())));
        if !passed {
            continue;
        }
        match super::store::unhalt(core.store.conn(), &h.docket, &h.node) {
            Ok(true) => say!(
                "fleet: following {}'s strand of {} again: an older build stopped it at #{} as not {}'s, and the pen had gone to {} before it",
                h.node,
                h.docket,
                h.seq,
                h.node,
                h.node
            ),
            Ok(false) => {}
            Err(e) => say!("fleet: couldn't follow {}'s strand of {} again: {e:#}", h.node, h.docket),
        }
    }
}
