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
/// own agents), with no run starting on it (docs/fleet-v2.md §7.4).
fn movable(core: &Core, docket: &str) -> Result<(), Refused> {
    pen_moves(core, docket)?;
    runs_settled(core, docket)
}

/// Refused while a run's attempt on `docket` blocks a pen move
/// (`transition::blocks_pen`, through `control::store::blocking_pen`):
/// one placing or starting, or one whose state is uncertain, would end up
/// on a docket this Mac no longer writes. A quarantined one doesn't block:
/// the move notes it (V8). M0's `Starting` ticket stays beside this for
/// `start::legacy` (`starting`).
fn runs_settled(core: &Core, docket: &str) -> Result<(), Refused> {
    let blocking = runs_blocking(core, docket);
    if blocking.is_empty() {
        return Ok(());
    }
    let starting = blocking.iter().any(|(_, p)| *p != crate::execution::state::AttemptPhase::Unknown);
    let runs: Vec<&str> = blocking.iter().map(|(a, _)| run_alias(a)).collect();
    let (one, list) = (runs.len() == 1, runs.join(", "));
    Err(refuse(
        StatusCode::CONFLICT,
        match (starting, one) {
            (true, true) => format!("{docket} has a run starting ({list}): try again when it's running, or cancel it"),
            (true, false) => format!("{docket} has runs starting ({list}): try again when they're running, or cancel them"),
            (false, true) => format!("{docket} has a run whose state is uncertain ({list}): try again once it's settled, or cancel it"),
            (false, false) => format!("{docket} has runs whose state is uncertain ({list}): try again once they're settled, or cancel them"),
        },
    ))
}

/// The attempts on `docket` a pen move waits for, by alias (`D-12/r2.1`),
/// with their phase. None when the store can't say: said, and taken as none,
/// as M0 had none.
fn runs_blocking(core: &Core, docket: &str) -> Vec<(String, crate::execution::state::AttemptPhase)> {
    let c = core.store.conn();
    let read = || -> anyhow::Result<Vec<(String, crate::execution::state::AttemptPhase)>> {
        let blocking = crate::control::store::blocking_pen(c, docket)?;
        let mut out = Vec::new();
        for r in crate::control::store::runs_on(c, docket)? {
            for a in crate::control::store::attempts(c, r.run_id)? {
                let alias = format!("{}.{}", r.alias(), a.n);
                if blocking.contains(&alias) {
                    out.push((alias, a.phase));
                }
            }
        }
        Ok(out)
    };
    read().unwrap_or_else(|e| {
        say!("fleet: {docket}'s runs couldn't be read for its pen: {e:#}");
        Vec::new()
    })
}

/// `D-12/r2` of an attempt's alias `D-12/r2.1`.
fn run_alias(attempt: &str) -> &str {
    attempt.rsplit_once('.').map_or(attempt, |(r, _)| r)
}

/// The quarantined attempts on `docket` (V8), by alias, with why: a pen
/// move goes ahead past them and says so on the record first.
fn quarantined(core: &Core, docket: &str) -> Vec<(String, String)> {
    let c = core.store.conn();
    let read = || -> anyhow::Result<Vec<(String, String)>> {
        let mut out = Vec::new();
        for r in crate::control::store::runs_on(c, docket)? {
            for a in crate::control::store::attempts(c, r.run_id)? {
                if a.phase == crate::execution::state::AttemptPhase::Quarantined {
                    let why = a.reason.map(|x| crate::control::store::word(&x).replace('_', " ")).unwrap_or_else(|| "stalled".into());
                    out.push((format!("{}.{}", r.alias(), a.n), why));
                }
            }
        }
        Ok(out)
    };
    read().unwrap_or_else(|e| {
        say!("fleet: {docket}'s runs couldn't be read for its pen: {e:#}");
        Vec::new()
    })
}

/// §7.4, V8: the note a pen move writes on `docket` first, naming each
/// quarantined attempt on it, as `give_with` does for a start under way.
/// Its attempts keep their slots, workspaces and attention items.
fn note_quarantined(core: &mut Core, docket: &str, to: &str) -> Result<(), Refused> {
    let q = quarantined(core, docket);
    if q.is_empty() {
        return Ok(());
    }
    let note = match q.as_slice() {
        [(a, why)] => format!("{a} is quarantined ({why}) as {docket}'s pen went to {to}: it keeps its slot until you retry it or mark it lost."),
        _ => {
            let names: Vec<String> = q.iter().map(|(a, why)| format!("{a} ({why})")).collect();
            format!("{} are quarantined as {docket}'s pen went to {to}: they keep their slots until you retry them or mark them lost.", names.join(", "))
        }
    };
    let aliases: Vec<&str> = q.iter().map(|(a, _)| a.as_str()).collect();
    core.append(docket, "note", &Who::Hub, Some(note), json!({ "via": "pen", "quarantined": aliases })).map_err(|e| refuse(StatusCode::CONFLICT, format!("{e:#}")))?;
    Ok(())
}

/// A forced move cancels the attempts that block it (A20, §7.4), through
/// the dispatcher's cancel, before the pen goes: each cancel's own entries
/// go on the record while this Mac still writes it. The attempts it
/// canceled, by alias, for the reply.
fn cancel_for_pen(core: &mut Core, docket: &str, blocking: &[(String, crate::execution::state::AttemptPhase)]) -> Vec<String> {
    if blocking.is_empty() {
        return Vec::new();
    }
    // M1-D1's cancel of each (A20, its pane closed): their aliases.
    crate::control::dispatch::cancel_blocking(core, docket).unwrap_or_else(|e| {
        say!("fleet: {docket}'s pen moves past {} run(s) still starting: they couldn't be canceled: {e:#}", blocking.len());
        Vec::new()
    })
}

/// The pen's own checks: a fleet docket this hub holds, between two Macs,
/// not a memory docket.
fn pen_moves(core: &Core, docket: &str) -> Result<(), Refused> {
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
        pen_moves(&core, docket)?;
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
            runs_settled(&core, docket)?;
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
        runs_settled(&core, docket)?;
    }
    // Forced: the runs it would wait for are canceled first (A20).
    let blocking = runs_blocking(&core, docket);
    let canceled = cancel_for_pen(&mut core, docket, &blocking);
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
    // A quarantined attempt doesn't hold the pen: the move says so first (V8).
    note_quarantined(&mut core, docket, &to)?;
    let s = core.append(docket, crate::record::fold::PEN, &Who::Hub, None, with_work(data(&to, &me, "give"), work)).map_err(|e| refuse(StatusCode::CONFLICT, format!("{e:#}")))?;
    gave(&core, docket, &to, work);
    let agents: Vec<&str> = here.iter().map(|(a, _)| a.as_str()).collect();
    let kept = work.as_ref().map(|(dir, _)| dir.to_string_lossy().to_string());
    let left: Vec<&str> = blocking.iter().map(|(a, _)| a.as_str()).filter(|a| !canceled.iter().any(|c| c == a)).collect();
    let mut v =
        json!({ "docket": docket, "seq": s.seq, "id": s.id, "to": to, "agents_here": agents, "starting": pending, "work": work.as_ref().map(|(_, m)| m.json()), "kept": kept });
    if !blocking.is_empty() {
        v["canceled"] = json!(canceled);
        v["not_canceled"] = json!(left);
    }
    Ok(v)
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
            pen_moves(core, &docket)?;
            if let Some(w) = super::work::waiting(core, &docket) {
                return Err(refuse(StatusCode::CONFLICT, format!("{w}: ask again once it's here")));
            }
            at_work(core, &docket)?;
            starting(core, &docket, true)?;
            // M0's checks first, in M0's order, with M0's words (a start
            // through the route holds its ticket as it did); then the runs
            // M0 had no word for, as `give` checks them (§7.4).
            runs_settled(core, &docket)?;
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
        runs_settled(&core, docket)?;
        note_quarantined(&mut core, docket, from)?;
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
                // What its runs couldn't write while it was away goes first, so
                // settle finds their releases on the record (docs/fleet-v2.md §5.4 #6).
                if let Err(e) = crate::control::record_outbox::drain(core, &docket) {
                    say!("runs: {docket}: the entries that waited for its pen didn't go on the record, so its agents aren't settled yet: {e:#}");
                    continue;
                }
                crate::agents::settle(core, &docket);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::admit::tests as at;
    use crate::control::store as cs;
    use crate::execution::state::AttemptPhase;

    /// mbp, its own embedded worker enrolled, in a fleet with the studio,
    /// serving it everything.
    fn mbp() -> Core {
        use crate::fleet::roster::tests::Log;
        let store = crate::store::Store::in_memory().unwrap();
        let s = crate::fleet::Settings { node: Some("mbp".into()), prefix: Some("D".into()), serve: Vec::new(), answer: Vec::new(), phone_origin: None };
        let id = crate::fleet::resolve(&s, &store.fleet_recorded().unwrap()).unwrap();
        let mut core = Core::new_as(store, crate::record::keys::Keyring::in_memory(), "you", id).unwrap();
        let mh = core.keys.get_or_create("hub").unwrap().0.clone();
        let mo = core.keys.get_or_create("owner").unwrap().0.clone();
        let (mut log, _) = Log::fleet(&[("mbp", "owner", &mo), ("mbp", "hub", &mh)]);
        log.push("node", json!({ "node": "studio", "prefix": "S", "added_by": "root" })).unwrap();
        core.link.roster = Some(log.roster.clone());
        core.link.serve = vec!["*".into()];
        at::enroll(&mut core);
        core
    }

    fn ask(core: &mut Core, d: &str) -> Result<Step, Refused> {
        from_peer(core, "studio", &json!({ "action": "ask", "docket": d, "by": { "type": "person" } }))
    }

    /// The attempt goes Quarantined (A33, `stalled`), as the sweep moves it.
    fn quarantined_now(core: &mut Core, me: crate::execution::ids::AttemptRef) {
        let a = cs::attempt(core.store.conn(), me).unwrap().unwrap();
        let d = crate::control::liveness::Due { attempt: me, kind: a.kind, phase: a.phase, revision: a.revision, act: crate::control::liveness::Act::Quarantine };
        assert!(crate::control::liveness::quarantine(core, &d).unwrap());
    }

    /// §7.4, T01's pen half: a pen move waits for a run starting on its
    /// docket (`blocking_pen`), with the message §7.4 gives; a basic attempt
    /// in Unknown (A31u) doesn't hold it, nor a quarantined one (V8).
    #[test]
    fn a_pen_move_waits_for_a_run_starting() {
        let mut core = mbp();
        let (acc, me, _, _) = at::registered(&mut core, "e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1", "block:p1");
        let d = acc.docket.clone();
        let want = format!("{d} has a run starting ({}): try again when it's running, or cancel it", acc.alias);
        let (s, why) = movable(&core, &d).unwrap_err();
        assert_eq!((s, why.as_str()), (StatusCode::CONFLICT, want.as_str()));
        let (s, why) = ask(&mut core, &d).unwrap_err();
        assert_eq!((s, why), (StatusCode::CONFLICT, want), "the other Mac's ask, refused at the holder");
        assert!(hand_target(&core, &d).is_none(), "no Hand to while it starts");
        // Quarantined: it doesn't hold the pen.
        quarantined_now(&mut core, me);
        assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Quarantined);
        assert!(movable(&core, &d).is_ok());
        assert!(matches!(ask(&mut core, &d), Ok(Step::Hand(x)) if x == d));
        // A basic attempt whose create's outcome is unknown doesn't either (N6).
        let (b, _) = crate::agents::run_tests::basic_unknown_run(&mut core, "e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2", "rex:mini");
        assert!(movable(&core, &b.docket).is_ok());
    }

    /// fleet-e2e's slow start: a start through the route holds M0's ticket
    /// and has a run starting; the other Mac's ask is refused in M0's
    /// words, as `give` refuses it, and the runs' words come only for a
    /// run M0 had no word for.
    #[test]
    fn an_ask_during_a_start_keeps_m0s_words() {
        let mut core = mbp();
        let (acc, _, _, _) = at::registered(&mut core, "e6e6e6e6e6e6e6e6e6e6e6e6e6e6e6e6", "block:p6");
        let d = acc.docket.clone();
        let ticket = core.starting.begin(&d);
        let (s, why) = ask(&mut core, &d).unwrap_err();
        assert_eq!((s, why), (StatusCode::CONFLICT, format!("An agent is starting on {d} on mbp: ask again once it's done, or give the pen from mbp")));
        drop(ticket);
        let (_, why) = ask(&mut core, &d).unwrap_err();
        assert_eq!(why, format!("{d} has a run starting ({}): try again when it's running, or cancel it", acc.alias));
    }

    /// §7.4, V8, api/stalled.json's pen move: a quarantined attempt doesn't
    /// hold the pen, and the move writes a note naming it first, then the
    /// `pen`. The attempt keeps its slot.
    #[tokio::test]
    async fn a_pen_move_past_a_quarantined_attempt_says_so_first() {
        let mut core = mbp();
        let (acc, me, _, _) = at::registered(&mut core, "e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3", "block:p3");
        quarantined_now(&mut core, me);
        let d = acc.docket.clone();
        let n = core.store.entries(&d).unwrap().len();
        let shared = Shared::new(core);
        hand_to(&shared, &d, "studio").await.unwrap();
        let core = shared.lock();
        let e: Vec<_> = core.store.entries(&d).unwrap().iter().map(|s| s.entry().unwrap()).collect();
        assert_eq!(e[n..].iter().map(|x| x.kind.as_str()).collect::<Vec<_>>(), ["note", crate::record::fold::PEN]);
        let alias = format!("{}.1", acc.alias);
        assert_eq!(e[n].actor.typ, "hub");
        assert_eq!(e[n].data, json!({ "via": "pen", "quarantined": [alias] }));
        assert_eq!(
            e[n].body.as_deref(),
            Some(format!("{alias} is quarantined (stalled) as {d}'s pen went to studio: it keeps its slot until you retry it or mark it lost.").as_str())
        );
        assert_eq!(core.pen_away(&d).as_deref(), Some("studio"));
        assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Quarantined);
        let slot: String = core.store.conn().query_row("SELECT state FROM exec_allocations WHERE run_id = ?1", [acc.run.hex()], |r| r.get(0)).unwrap();
        assert_eq!(slot, "claimed", "it keeps its slot");
    }

    /// §7.4: an uncertain run (Unknown after Running) holds the pen too, in
    /// words that say so; once it's running, the pen moves as M0's does
    /// (`at_work` still refuses an ask while its agent works).
    #[test]
    fn an_uncertain_run_holds_the_pen_until_its_settled() {
        let mut core = mbp();
        let (acc, me, _) = at::running(&mut core, "e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4", "block:p4");
        let d = acc.docket.clone();
        assert!(movable(&core, &d).is_ok(), "running: not the runs' to refuse");
        core.commit(&[Who::Hub], |tx, s| {
            use crate::execution::transition::{self as tr, Actor, Event, Evidence};
            let (run, a) = (cs::run(tx.conn(), me.run)?.unwrap(), cs::attempt(tx.conn(), me)?.unwrap());
            let step = tr::step(&a.attempt(), &Event::Reconcile(Evidence::Doubt), Actor::Observer).unwrap();
            crate::control::admit::apply(
                tx,
                s,
                &run,
                &a,
                step,
                crate::control::admit::Effects { reason: Some(crate::execution::codes::ReasonCode::CoverageFailed), ..Default::default() },
            )
        })
        .unwrap();
        let (_, why) = movable(&core, &d).unwrap_err();
        assert_eq!(why, format!("{d} has a run whose state is uncertain ({}): try again once it's settled, or cancel it", acc.alias));
    }

    /// R3-3 (review r4): reclaiming a docket's pen from a revoked node drains
    /// its queued run entries first and then calls `agents::settle`, so a
    /// non-run agent that left while the pen was away gets its release and a
    /// queued run's release is written once.
    #[test]
    fn r3_3_reclaim_from_revoked_node_drains_and_settles_agents() {
        use crate::control::agent_tx::{self, TrackerEnd};
        use crate::execution::codes::ReasonCode;
        let mut core = mbp();
        let (acc, _me, _) = at::running(&mut core, "e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5", "block:run");
        let d = acc.docket.clone();
        // A second, plain (non-run) agent claimed on the same docket.
        let plain = crate::record::fold::AgentRef {
            app: "claude-code".into(),
            host: "mbp".into(),
            block: "block:plain".into(),
            rex_session: "session:1".into(),
            pane: "plain".into(),
            cwd: Some("/tmp".into()),
        };
        core.append(&d, "claim", &Who::Hub, None, json!({ "agent": plain, "session": "s-plain" })).unwrap();
        assert_eq!(core.store.state(&d).unwrap().unwrap().agents_on().count(), 2);
        // Hand the pen to studio.
        core.append(&d, crate::record::fold::PEN, &Who::Hub, None, json!({ "to": "studio", "request": { "by": "you", "on": "mbp", "how": "give" } })).unwrap();
        assert_eq!(core.pen_away(&d).as_deref(), Some("studio"));

        // While the pen is away, the run's pane leaves (queued in record_outbox)
        // and the plain pane is no longer tracked in `core.agents.by_block`.
        core.commit(&[Who::Hub], |tx, s| agent_tx::release_only(tx, s, &d, "block:run", "pane closed", TrackerEnd::new(ReasonCode::PaneClosed))).unwrap();
        assert!(crate::control::record_outbox::waits(core.store.conn(), &d).unwrap());

        // Revoke studio in the fleet roster and reclaim its pens.
        let studio = core.link.roster.as_mut().unwrap().nodes.get_mut("studio").unwrap();
        studio.revoked_at = Some("2026-12-14T00:00:00Z".into());
        studio.revoked_seq = Some(9);
        roster_moved(&mut core);

        assert!(core.pen_away(&d).is_none(), "pen reclaimed");
        assert!(!crate::control::record_outbox::waits(core.store.conn(), &d).unwrap(), "outbox drained");
        let entries: Vec<_> = core.store.entries(&d).unwrap().iter().map(|s| s.entry().unwrap()).collect();
        let releases_for = |block: &str| entries.iter().filter(|e| e.kind == "release" && e.data["block"] == block).count();
        assert_eq!(releases_for("block:run"), 1, "queued run release written once (not doubled by settle)");
        assert_eq!(releases_for("block:plain"), 1, "untracked agent that left while pen was away is settled on reclaim");
        let st = core.store.state(&d).unwrap().unwrap();
        assert_eq!(st.agents_on().count(), 0, "no stale agents left on the docket");
    }
}
