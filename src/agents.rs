//! The Agent protocol: every agent in Rex is on a docket.
//!
//! - An agent pane that no docket holds gets a new one, named after the pane
//!   until you ask the agent something.
//! - Its hooks (`wh hook`) say which session it's in, what you asked it, and
//!   what it said when a turn ended. `/clear` starts a new session, so a new
//!   docket; `--resume` goes back to the docket that session was on, and
//!   reopens it, in the same pane or a new one.
//! - Rex's program status says when it's blocked or failed, and when a turn
//!   ended, for agents without hooks.
//! - When the pane closes or the agent exits, the docket is released and done.
//!
//! Fleet v2: the tracker is the one owner of "the
//! agent left" for a run's pane. A pane bound to a run (dispatched,
//! basic, or attached by `wh join`, Review and Build) is on its run's
//! docket, never one of its own, and each release of it ends its
//! attempt in the same commit (A19t), through `control::agent_tx`. Shared
//! dockets stay on M0's path, with no run.

use anyhow::Result;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::control::agent_tx::{self, SignReceipt, TrackerEnd};
use crate::control::store as cs;
use crate::execution::codes::ReasonCode;
use crate::execution::transition::AttemptKind;
use crate::hub::{Core, Who};
use crate::mirror::{Pane, Seen, app_name};
use crate::record::fold::AgentRef;

/// How long an agent may be shown gone before its docket is released: long
/// enough for a restart in the same pane. Only time it's shown gone counts
/// (`Grace`).
pub(crate) const GRACE: Duration = Duration::from_secs(6);
/// Extra wait past `GRACE` before A19t releases an embedded attempt that has
/// required results still being read by `worker::results`.
pub(crate) const RESULT_WAIT: Duration = Duration::from_secs(30);
/// How long a turn's end waits for the other half (the hook's message, or
/// the status change) before it's written alone.
const TURN_WAIT: Duration = Duration::from_secs(3);
/// Titles are one line, about this long.
const TITLE_CHARS: usize = 80;

#[derive(Debug, Clone)]
pub struct Tracked {
    pub docket: String,
    #[allow(dead_code)]
    pub app: String,
    pub session: Option<String>,
    /// The pane's most urgent state when last seen.
    state: Option<String>,
    /// The root record's state when last seen, for turns.
    root: Option<String>,
    /// The blocked record already written, by its report time.
    blocked_seen: Option<String>,
    /// How long it's been shown gone, while it isn't in its pane.
    missing: Option<Grace>,
    /// Prompts Wheelhouse already recorded (started the agent with, or steered
    /// mid-turn): the agent's own hook reports each again, once. Stored as a
    /// queue so back-to-back steers before hooks fire all deduplicate cleanly.
    pub pending_prompts: std::collections::VecDeque<String>,
    /// When the agent's own Stop hook said its turn ended, with no prompt
    /// since: it's at its prompt, whatever its runtime says. Claude Code
    /// reports itself working while a background task runs (a dev server,
    /// a watcher), between turns too, and messages would wait for that.
    pub turn_ended: Option<String>,
    /// When its run's attempt was last noted seen `current`: at most every `OBSERVED_EVERY`.
    observed: Option<std::time::Instant>,
    /// For a Rex pane adopted before the mirror showed it as an agent: the
    /// server's full-read counter at adoption. Absence
    /// counts only from a full read that started after this value (`>`), or
    /// positive close evidence (`mirror.gone`). Cleared once shown as an agent.
    adopted_at_read: Option<u64>,
}

/// How often a followed run's attempt is noted seen: well inside the
/// stale window (`Tuning::stale_after_ms`, 30 s).
const OBSERVED_EVERY: std::time::Duration = std::time::Duration::from_secs(10);

/// The time a grace counts by. Tests move it on (`pass`), each on its own
/// thread, rather than wait.
fn now() -> Instant {
    #[cfg(test)]
    let skew = SKEW.with(|s| s.get());
    #[cfg(not(test))]
    let skew = Duration::ZERO;
    Instant::now() + skew
}

#[cfg(test)]
thread_local! {
    static SKEW: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
}

/// For tests: `d` passes, as the graces count it.
#[cfg(test)]
pub(crate) fn pass(d: Duration) {
    SKEW.with(|s| s.set(s.get() + d));
}

/// How long a tracked agent has been shown gone: it runs
/// while the mirror shows its absence (`Seen::Gone`), and holds, keeping
/// what it counted, while the mirror can't say (`Seen::Unknown`), such as
/// while its runtime isn't followed or a read of it failed.
#[derive(Debug, Clone, Default)]
struct Grace {
    counted: Duration,
    since: Option<Instant>,
}

impl Grace {
    fn run(&mut self) {
        self.since.get_or_insert_with(now);
    }

    fn hold(&mut self) {
        if let Some(s) = self.since.take() {
            self.counted += now().saturating_duration_since(s);
        }
    }

    /// Elapsed time shown gone so far.
    fn elapsed(&self) -> Duration {
        self.counted + self.since.map_or(Duration::ZERO, |s| now().saturating_duration_since(s))
    }

    /// Over: shown gone now, for the whole grace.
    fn over(&self) -> bool {
        self.since.is_some_and(|s| self.counted + now().saturating_duration_since(s) >= GRACE)
    }
}

#[cfg(test)]
thread_local! {
    /// Test seam overriding whether `worker::results` has finished its final pass
    /// for an attempt during A19t's result wait (`Some(bool)` overrides the worker handle).
    pub(crate) static TEST_RESULTS_FINISHED: std::cell::RefCell<Option<bool>> = const { std::cell::RefCell::new(None) };
}

/// Whether `block` is an embedded attempt with required results or a writable
/// lineage checkpoint whose final pass has not been admitted yet and is still
/// within `GRACE + RESULT_WAIT`.
fn waiting_for_results(core: &Core, block: &str, g: &Grace) -> bool {
    if g.elapsed() >= GRACE + RESULT_WAIT {
        return false;
    }
    let c = core.store.conn();
    let Ok(Some(b)) = cs::binding_by_block(c, block) else { return false };
    let Ok(Some(a)) = cs::attempt(c, b.attempt_ref()) else { return false };
    if a.kind != crate::execution::transition::AttemptKind::Embedded {
        return false;
    }
    let Ok(Some(run)) = cs::run(c, b.run_id) else { return false };
    let needs_results = run.desired == crate::execution::state::Desired::Run
        && crate::control::results::has_required_results(&run)
        && !crate::control::results::all_required_admitted(c, &run, a.attempt_ref()).unwrap_or(false);
    let is_writable = a.workspace_key.as_deref().and_then(crate::control::lineages::lineage_from_key).is_some();
    let needs_checkpoint = is_writable
        && !c
            .query_row("SELECT EXISTS (SELECT 1 FROM exec_checkpoints WHERE run_id = ?1 AND n = ?2)", rusqlite::params![a.run_id.hex(), a.n], |r| r.get::<_, bool>(0))
            .unwrap_or(false);
    if !needs_results && !needs_checkpoint {
        return false;
    }
    #[cfg(test)]
    if let Some(done) = TEST_RESULTS_FINISHED.with(|cell| *cell.borrow()) {
        return !done;
    }
    match core.runs.worker.as_ref() {
        Some(w) => !w.results_handle().finished(a.attempt_ref()),
        None => false,
    }
}

/// For tests elsewhere: `block`'s pane closed and its grace over, so it's
/// released as a closed pane is.
#[cfg(test)]
pub(crate) fn gone_for_good(core: &mut Core, block: &str) {
    core.mirror.panes.remove(block);
    core.mirror.gone.insert(block.to_string());
    reconcile(core, [block.to_string()]);
    pass(GRACE);
    tick(core);
}

impl Tracked {
    /// A pane tracked on `docket`, for a test.
    #[cfg(test)]
    pub(crate) fn on_for_test(docket: &str, app: &str) -> Self {
        Self::on(docket, app, None)
    }

    fn on(docket: &str, app: &str, session: Option<String>) -> Self {
        Tracked {
            docket: docket.to_string(),
            app: app.to_string(),
            session,
            state: None,
            root: None,
            blocked_seen: None,
            missing: None,
            pending_prompts: std::collections::VecDeque::new(),
            turn_ended: None,
            observed: None,
            adopted_at_read: None,
        }
    }

    /// Queue a prompt already recorded by Wheelhouse (start or steer) so the
    /// agent's own prompt hook skips writing a duplicate note.
    pub fn push_pending_prompt(&mut self, text: impl Into<String>) {
        const MAX_PENDING_PROMPTS: usize = 16;
        let norm = crate::runtime::plain(&text.into()).trim().to_string();
        if norm.is_empty() {
            return;
        }
        while self.pending_prompts.len() >= MAX_PENDING_PROMPTS {
            self.pending_prompts.pop_front();
        }
        self.pending_prompts.push_back(norm);
    }

    /// Consume the first queued pending prompt matching `prompt` (after
    /// `runtime::plain` normalization).
    pub fn consume_pending_prompt(&mut self, prompt: &str) -> bool {
        let want = crate::runtime::plain(prompt).trim().to_string();
        if let Some(idx) = self.pending_prompts.iter().position(|p| p == &want) {
            self.pending_prompts.remove(idx);
            true
        } else {
            false
        }
    }

    /// Remove one exact normalized pending prompt entry (used to disarm on
    /// steer failure or cancellation without disturbing other queued steers).
    pub fn remove_pending_prompt(&mut self, normalized: &str) -> bool {
        if let Some(idx) = self.pending_prompts.iter().position(|p| p == normalized) {
            self.pending_prompts.remove(idx);
            true
        } else {
            false
        }
    }

    /// The oldest queued pending prompt, if any.
    #[cfg(test)]
    pub fn pending_prompt(&self) -> Option<&str> {
        self.pending_prompts.front().map(String::as_str)
    }
}

struct PendingTurn {
    since: Instant,
    status: Option<String>,
    message: Option<String>,
}

#[derive(Default)]
pub struct Tracker {
    pub by_block: BTreeMap<String, Tracked>,
    turns: BTreeMap<String, PendingTurn>,
    /// Panes answering a prompt you sent from the app: the reply is pushed
    /// to you, since you're away from the terminal.
    pub remote: std::collections::HashSet<String>,
    /// The panes of attempts `mark_lost` kept charged that no docket
    /// follows: a canceled run's pane, found by its name and closed. Each
    /// lets go of its attempt's slot once shown gone for the grace, as a
    /// followed pane's release does ([`held_absent`]).
    held: BTreeMap<String, Grace>,
    /// When an untracked `mirror.gone` entry was first noticed on a tick:
    /// kept for one `GRACE` so a `block_closed` arriving right before
    /// `adopt` isn't dropped on the next tick.
    gone_seen: BTreeMap<String, Instant>,
    /// Local `(docket, block)` pairs released by `release_why`, drained by
    /// `tick_loop` to capture finished subagents off the hub lock.
    released_subagents: Vec<(String, String)>,
}

/// Pick up the dockets agents held when the hub last stopped: open, with
/// agents on the record that haven't left. That's the hub's own Agent
/// dockets, and dockets you opened and put agents on (wh start --docket,
/// wh join, or a resumed session). Review's and Build's panes come back
/// through their own maps. When two dockets claim one pane, the one with a
/// session wins over one without: a docket opened for the pane before it
/// was found.
///
/// A run's pane comes back first, on its run's docket, over any claim:
/// each live binding's, Review's and Build's attached ones included.
/// Nothing is judged here, since the mirror is empty: a gone one's
/// grace runs only once its follower has read its server in full, and
/// then its release ends the attempt (A19t).
pub fn load(core: &mut Core) -> Result<()> {
    let bound = bound_panes(core);
    for (block, docket, app, session, host) in &bound {
        if let Some(h) = host {
            crate::runtime::note_host(block, h);
        }
        core.agents.by_block.insert(block.clone(), Tracked::on(docket, app, session.clone()));
    }
    // On a shared docket, only this hub's own agents are its to follow: a
    // teammate's are on their Mac.
    let me = core.team.as_ref().map(|t| t.config.handle.clone());
    // Claims on panes this Mac's worker holds for another control plane: a
    // hub that ran before the partition was checked may have adopted
    // them. Released below, once, with a note naming the run.
    let mut theirs: Vec<(String, String, crate::worker::partition::Held)> = Vec::new();
    for st in core.store.states()? {
        if !st.is_open() || matches!(st.protocol.as_str(), "review" | "build") || core.store.build_task(&st.id)?.is_some() {
            continue;
        }
        for a in st.own_agents_on(me.as_deref(), core.store.own()) {
            if bound.iter().any(|(b, ..)| *b == a.agent.block) {
                continue;
            }
            // A remote worker's pane is never this tracker's: its worker
            // reports its end. Nor is one this Mac's
            // worker holds for another control plane: the
            // partition is rebuilt before this runs.
            if remote_bound(core, &st.id, &a.agent.block) {
                continue;
            }
            if let Some(h) = served_elsewhere(core, &a.agent.block) {
                theirs.push((st.id.clone(), a.agent.block.clone(), h));
                continue;
            }
            if core.agents.by_block.get(&a.agent.block).is_some_and(|cur| cur.session.is_some() || a.session.is_none()) {
                continue;
            }
            // An agent on a Rex host stays that host's, even before its follower connects.
            crate::runtime::note_host(&a.agent.block, &a.agent.host);
            core.agents.by_block.insert(a.agent.block.clone(), Tracked::on(&st.id, &a.agent.app, a.session.clone()));
        }
    }
    // A canceled run's pane found by its name, its attempt still held: its
    // absence is waited for again.
    for b in cs::held_lost_blocks(core.store.conn())? {
        if !core.agents.by_block.contains_key(&b) {
            core.agents.held.entry(b).or_default();
        }
    }
    for (docket, block, h) in theirs {
        if !core.writable(&docket) {
            continue;
        }
        let name = elsewhere_name(core, &h);
        let reason = format!("its pane runs {name}'s run {}", h.attempt);
        let res = let_go(core, &docket, &block, &reason, ReasonCode::JoinedElsewhere, None, false).and_then(|_| {
            let body = format!("{block} runs {name}'s run {} ({}). It's {name}'s, not this docket's: it left here.", h.attempt, h.attempt.run.short());
            core.append(&docket, "note", &Who::Hub, Some(body), json!({ "block": block, "control": h.control, "run": h.attempt.run, "attempt": h.attempt.n })).map(|_| ())
        });
        match res {
            Ok(()) => say!("agents: {docket}: {block} is {name}'s run {}, not this docket's: let go", h.attempt),
            Err(e) => say!("agents: {docket}: {block} is {name}'s run, and its claim here couldn't be let go: {e:#}"),
        }
    }
    Ok(())
}

/// Whether `block` on `docket` is a remote attempt's pane: a binding not
/// released, on that docket's run, of an attempt a remote worker drives.
/// Its end is its worker's events, never this tracker's. A failed
/// read counts as remote: the tracker leaves a pane it can't place.
pub fn remote_bound(core: &Core, docket: &str, block: &str) -> bool {
    core.store
        .conn()
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM exec_bindings b JOIN exec_attempts a ON a.run_id = b.run_id AND a.n = b.n JOIN exec_runs r ON r.run_id = b.run_id
              WHERE b.block = ?2 AND b.state <> 'released' AND a.kind = 'remote' AND r.docket = ?1)",
            rusqlite::params![docket, block],
            |r| r.get::<_, bool>(0),
        )
        .unwrap_or(true)
}

/// The panes of the runs the tracker owns the end of, as `load`
/// tracks them: each binding that's live (or stale: kept, M0) with its
/// block, on its run's docket, with its app, its agent's session, and the
/// Rex host its pane is on. Not:
/// - a pending one: it isn't an agent yet (its wrapper waits to be
///   activated), and its admission tracks it;
/// - a quarantined attempt's: no release ends it (A19t has no row from
///   Quarantined), so its pane is the owner's to resolve, through its
///   attention item, never released again at each start;
/// - one on a shared docket, or a local docket shared since: those have no
///   runs.
///
/// A row that doesn't read is said and skipped: one bad row never keeps
/// the hub from starting, nor the others from being tracked.
type BoundPane = (String, String, String, Option<String>, Option<String>);

fn bound_panes(core: &Core) -> Vec<BoundPane> {
    use crate::execution::binding::BindingState;
    use crate::execution::state::AttemptPhase;
    let c = core.store.conn();
    let ids = (|| -> Result<Vec<String>> {
        let mut st = c.prepare("SELECT binding_id FROM exec_bindings WHERE state <> 'released' ORDER BY created_at, binding_id")?;
        let ids = st.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(ids)
    })();
    let ids = ids.unwrap_or_else(|e| {
        say!("runs: the bindings couldn't be read, and no run's pane is tracked from them: {e:#}");
        Vec::new()
    });
    let mut out = Vec::new();
    for id in ids {
        let one = || -> Result<Option<BoundPane>> {
            let bid = crate::execution::ids::BindingId(crate::execution::ids::Id128::parse(&id).map_err(|e| anyhow::anyhow!("{e}"))?);
            let Some(b) = cs::binding(c, bid)? else { return Ok(None) };
            let Some(block) = b.block.clone().filter(|_| matches!(b.state, BindingState::Live | BindingState::Stale)) else { return Ok(None) };
            let (Some(run), Some(a)) = (cs::run(c, b.run_id)?, cs::attempt(c, b.attempt_ref())?) else { return Ok(None) };
            if !a.kind.tracker_owned() || matches!(a.phase, AttemptPhase::Ended | AttemptPhase::Quarantined) || shared(core, &run.docket) {
                return Ok(None);
            }
            let spec = run.spec().ok();
            let app = spec.as_ref().map_or_else(|| "agent".to_string(), |s| cs::word(&s.agent.app));
            // The pane on the docket, as its claims last named it.
            let on = core.store.state(&run.docket).ok().flatten().and_then(|st| st.agents_on().find(|x| x.agent.block == block).cloned());
            // Its Rex host: the binding's server when it's a host's, else
            // the claim's: an agent on a Rex host stays that host's, even
            // before its follower connects (as the claims' loop notes it).
            let host = Some(b.instance.clone()).filter(|i| i.starts_with("rex:")).or_else(|| on.as_ref().map(|x| x.agent.host.clone()).filter(|h| h.starts_with("rex:")));
            // The agent's session, as its hooks last claimed it on the docket.
            let session = b.agent_session.clone().or_else(|| on.and_then(|x| x.session));
            Ok(Some((block, run.docket.clone(), app, session, host)))
        };
        match one() {
            Ok(Some(p)) => out.push(p),
            Ok(None) => {}
            Err(e) => say!("runs: binding {id} doesn't read, and its pane isn't tracked from it: {e:#}"),
        }
    }
    out
}

/// `docket`'s pen came back: each of this Mac's agents it still has on
/// that no pane here is tracked for (it left while the pen was away, and
/// its leaving wasn't kept) leaves it now. One still at work stays. As at
/// a start (`load`), a Review's or a Build's panes are their protocol's.
pub fn settle(core: &mut Core, docket: &str) {
    if !core.writable(docket) || core.store.build_task(docket).ok().flatten().is_some() {
        return;
    }
    let Ok(Some(st)) = core.store.state(docket) else { return };
    if matches!(st.protocol.as_str(), "review" | "build") {
        return;
    }
    let me = core.team.as_ref().map(|t| t.config.handle.clone());
    let gone: Vec<String> = st
        .own_agents_on(me.as_deref(), core.store.own())
        .map(|a| a.agent.block.clone())
        .filter(|b| !core.agents.by_block.contains_key(b) && !remote_bound(core, docket, b))
        .collect();
    for b in gone {
        let reason = if core.mirror.panes.contains_key(&b) { "agent exited" } else { "pane closed" };
        // A run's pane ends its attempt here too.
        if let Err(e) = let_go(core, docket, &b, reason, TrackerEnd::of_words(reason), None, false) {
            say!("agents: {docket}: {b} left while its pen was away, and still can't be said: {e:#}");
        }
    }
}

/// Bring the dockets in line with these panes, as Rex has them now.
pub fn reconcile(core: &mut Core, blocks: impl IntoIterator<Item = String>) {
    let mut agents = false;
    for b in blocks {
        // A shell running commands in some pane isn't news to the app.
        agents |= core.agents.by_block.contains_key(&b) || core.mirror.panes.get(&b).is_some_and(|p| p.is_agent());
        if let Err(e) = reconcile_one(core, &b) {
            say!("agents: {b}: {e:#}");
        }
    }
    if agents {
        core.live_changed();
    }
}

/// A pane nobody started through Wheelhouse is checked in order:
/// its binding first (adopted into its run's docket; a pending one is
/// skipped until its activation), then the worker's partition (M2), then
/// Review's, Build's, an unknown start's, and a docket of its own.
fn reconcile_one(core: &mut Core, block: &str) -> Result<()> {
    let pane = core.mirror.panes.get(block).filter(|p| p.is_agent()).cloned();
    let tracked = core.agents.by_block.contains_key(block);
    match (pane, tracked) {
        (Some(p), false) => {
            let a = agent_ref(core, &p);
            // 1. Its binding: on its run's docket, whose claim is on the
            //    record already (A11, A31, A31a, A32). A pending one's
            //    wrapper isn't an agent: it waits for its activation.
            //    A remote attempt's pane is its worker's, never this
            //    tracker's, even when this hub can see it (it follows that
            //    Rex as a basic host, before the skip or after a revoke):
            //    `control::live` keeps it.
            if let Some((b, run, at)) = binding_of(core, block) {
                if b.state != crate::execution::binding::BindingState::Pending && at.kind.tracker_owned() {
                    adopt(core, &run.docket, &a, None);
                    return status(core, &p);
                }
                return Ok(());
            }
            // 2. The worker's partition: a pane this Mac's worker runs for
            //    another control plane (the laptop in M2) isn't this
            //    tracker's at all.
            if served_elsewhere(core, block).is_some() {
                return Ok(());
            }
            // 3. As M0.
            if let Some((docket, role)) = crate::review::pane_docket(core, &p).or_else(|| crate::build::pane_docket(core, &p).map(|(d, r)| (d, format!("Build {r}")))) {
                adopt(core, &docket, &a, None);
                core.append(&docket, "claim", &Who::Hub, None, json!({ "source": "wheelhouse", "role": role, "agent": a }))?;
                return status(core, &p);
            }
            if !take_unknown(core, &p)? {
                open_for(core, a, None, None)?;
            }
            status(core, &p)
        }
        // Tracked from before the worker placed it: the partition wins, and
        // the tracker neither judges nor writes for it.
        (_, true) if served_elsewhere(core, block).is_some() => Ok(()),
        (Some(p), true) => {
            if let Some(t) = core.agents.by_block.get_mut(block) {
                t.missing = None;
                t.adopted_at_read = None;
            }
            // Followed from before its name was read: it may be the pane of
            // a start whose outcome was unknown.
            if let Err(e) = take_unknown(core, &p) {
                say!("agents: {block}: {e:#}");
            }
            status(core, &p)
        }
        (None, true) => {
            judge(core, block);
            Ok(())
        }
        (None, false) => Ok(()),
    }
}

/// Step 2 of `reconcile_one`: a pane this Mac's worker runs for a remote
/// control plane, which the local tracker never adopts: whom
/// `worker::Partition` holds `block` for, when that's another control
/// plane's link. Read from the partition's memory, never the journal, so
/// it's safe under the hub lock (its lock is a leaf).
///
/// The partition is the booted worker's (`core.runs.partition`, set by
/// `worker::boot_into` before `agents::load`), or the installed worker's.
pub fn served_elsewhere(core: &Core, block: &str) -> Option<crate::worker::partition::Held> {
    partition_of(core)?.remote(block)
}

fn partition_of(core: &Core) -> Option<&crate::worker::Partition> {
    core.runs.partition.as_ref().or_else(|| core.runs.worker.as_ref().map(|w| &w.partition))
}

/// The control plane's name a pane is held for, as its pin gives it.
pub fn elsewhere_name(core: &Core, h: &crate::worker::partition::Held) -> String {
    partition_of(core).and_then(|p| p.name(h.control)).unwrap_or_else(|| h.control.short())
}

/// Why a pane-keyed legacy route leaves `block` alone: the
/// worker holds it for another control plane, whose it is to drive. Its
/// input comes only through that control plane's `Deliver`.
pub fn elsewhere_refusal(core: &Core, block: &str) -> Option<String> {
    let h = served_elsewhere(core, block)?;
    let name = elsewhere_name(core, &h);
    Some(format!("this pane runs {} for {name}, and it's {name}'s to drive: wh run show {} says how it's doing", h.attempt, h.attempt.run.short()))
}

/// Start, run or hold the grace of the tracked agent in `block` by what the
/// mirror shows: only a shown absence counts toward its
/// release. A failed read, or a runtime that isn't followed, holds it.
fn judge(core: &mut Core, block: &str) {
    let mut seen = core.mirror.seen(block);
    // A Rex pane never yet shown as an agent in the mirror is judged by
    // absence only from a full read that started after its adoption.
    // Positive close evidence (`mirror.gone`) counts at once.
    if seen == Seen::Gone
        && !core.mirror.gone.contains(block)
        && let Some(at) = core.agents.by_block.get(block).and_then(|t| t.adopted_at_read)
    {
        let k = crate::runtime::of(block);
        let host = if k == crate::runtime::Kind::Rex { crate::runtime::rex::host_of(block) } else { None };
        if core.mirror.full_read_seq(k, host.as_deref()) <= at {
            seen = Seen::Unknown;
        }
    }
    let Some(t) = core.agents.by_block.get_mut(block) else { return };
    match seen {
        Seen::Gone => t.missing.get_or_insert_with(Grace::default).run(),
        Seen::Unknown => {
            if let Some(g) = &mut t.missing {
                g.hold();
            }
        }
        Seen::Agent => {
            t.missing = None;
            t.adopted_at_read = None;
        }
    }
}

/// Every second: turns that ended are written, and agents shown gone past
/// the grace are released, whichever runtime they were in.
pub async fn tick_loop(shared: crate::hub::Shared) {
    let mut t = tokio::time::interval(std::time::Duration::from_secs(1));
    loop {
        t.tick().await;
        let released = {
            let mut core = shared.lock();
            tick(&mut core);
            std::mem::take(&mut core.agents.released_subagents)
        };
        for (docket, block) in released {
            let sh = shared.clone();
            tokio::spawn(async move {
                crate::subagents::capture_local_async(sh, docket, Some(block)).await;
            });
        }
    }
}

pub fn tick(core: &mut Core) {
    let due: Vec<String> = core.agents.turns.iter().filter(|(_, t)| t.since.elapsed() >= TURN_WAIT).map(|(b, _)| b.clone()).collect();
    for b in due {
        if let Err(e) = flush_turn(core, &b) {
            say!("agents: turn {b}: {e:#}");
        }
    }
    // What the mirror shows can change with no pane changing (a runtime
    // lost or followed again, a read that failed or landed): each grace is
    // run or held by what it shows now. Never judge panes the mirror hasn't
    // reported on yet (an older full read never proves a newer pane gone).
    let missing: Vec<String> = core.agents.by_block.iter().filter(|(_, t)| t.missing.is_some()).map(|(b, _)| b.clone()).collect();
    for b in &missing {
        judge(core, b);
    }
    let gone: Vec<String> =
        core.agents.by_block.iter().filter(|(b, t)| t.missing.as_ref().is_some_and(|g| g.over() && !waiting_for_results(core, b, g))).map(|(b, _)| b.clone()).collect();
    for b in gone {
        let reason = if core.mirror.panes.contains_key(&b) { "agent exited" } else { "pane closed" };
        if let Err(e) = release(core, &b, reason) {
            say!("agents: release {b}: {e:#}");
        }
    }
    observe(core);
    held_absent(core);
    // Keep `mirror.gone` while an agent's docket tracks the pane, or for one
    // `GRACE` if untracked so a `block_closed` arriving before `adopt` isn't
    // dropped before `/exec` adopts it.
    let tnow = now();
    let Core { mirror, agents, .. } = core;
    for b in &mirror.gone {
        if !agents.by_block.contains_key(b) {
            agents.gone_seen.entry(b.clone()).or_insert(tnow);
        }
    }
    mirror.gone.retain(|b| agents.by_block.contains_key(b) || agents.gone_seen.get(b).is_some_and(|at| tnow.saturating_duration_since(*at) < GRACE));
    agents.gone_seen.retain(|b, _| mirror.gone.contains(b));
}

/// The absence proof for the panes of attempts `mark_lost` kept charged
/// that no docket follows ([`Tracker::held`]): each one's grace runs while
/// the mirror shows it gone, holds while it can't say, and starts over
/// while it shows the agent, as a followed pane's does. Once over, its
/// attempts let go of their slot (`release_held`, by its block). Nothing
/// goes on the record: they ended at A28.
fn held_absent(core: &mut Core) {
    if core.agents.held.is_empty() {
        return;
    }
    let blocks: Vec<String> = core.agents.held.keys().cloned().collect();
    for b in blocks {
        // Followed after all: its release does it.
        if core.agents.by_block.contains_key(&b) {
            core.agents.held.remove(&b);
            continue;
        }
        let seen = core.mirror.seen(&b);
        let Some(g) = core.agents.held.get_mut(&b) else { continue };
        match seen {
            Seen::Gone => g.run(),
            Seen::Unknown => g.hold(),
            Seen::Agent => *g = Grace::default(),
        }
        if !g.over() {
            continue;
        }
        core.agents.held.remove(&b);
        let let_go = core.store.write(|tx| {
            let at = crate::time::now_ms();
            let mut out = Vec::new();
            for a in cs::held_on_block(tx.conn(), &b)? {
                if cs::release_held(tx.conn(), a, &at)? {
                    out.push(a);
                }
            }
            Ok(out)
        });
        match let_go {
            Ok(v) if !v.is_empty() => {
                say!("runs: {b} is gone: {} let go of {} slot", v.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", "), if v.len() == 1 { "its" } else { "their" })
            }
            Ok(_) => {}
            Err(e) => say!("runs: {b} is gone, but what was kept for it couldn't be let go: {e:#}"),
        }
    }
}

/// A run's attempt that runs, whose pane this
/// tracker follows and a complete read shows, is seen `current`. Noted at
/// most every `OBSERVED_EVERY`; a read ages it past the stale window. Not
/// a change to the attempt: no revision, no record.
fn observe(core: &mut Core) {
    use crate::mirror::Coverage;
    let now = std::time::Instant::now();
    let shown = |core: &Core, b: &str| {
        core.mirror
            .panes
            .get(b)
            .is_some_and(|p| p.is_agent() && p.coverage == Coverage::Complete && core.mirror.sessions.get(&p.session_id).is_none_or(|s| s.coverage != Coverage::Failed))
    };
    let due: Vec<String> = core
        .agents
        .by_block
        .iter()
        .filter(|(b, t)| t.missing.is_none() && t.observed.is_none_or(|at| now.duration_since(at) >= OBSERVED_EVERY) && shown(core, b))
        .map(|(b, _)| b.clone())
        .collect();
    for b in due {
        if let Some(t) = core.agents.by_block.get_mut(&b) {
            t.observed = Some(now);
        }
        let Some((_, _, a)) = binding_of(core, &b) else { continue };
        if !a.kind.tracker_owned() || !matches!(a.phase, crate::execution::state::AttemptPhase::Running | crate::execution::state::AttemptPhase::Waiting) {
            continue;
        }
        let at = crate::time::now_ms();
        let noted = core.store.write(|tx| {
            tx.conn().execute(
                "UPDATE exec_attempts SET obs_quality = 'current', obs_reason = NULL, obs_at = ?3 WHERE run_id = ?1 AND n = ?2",
                rusqlite::params![a.run_id.hex(), a.n, at],
            )?;
            Ok(())
        });
        if let Err(e) = noted {
            say!("runs: {}.{} couldn't be noted seen: {e:#}", a.run_id.short(), a.n);
        }
    }
}

fn agent_ref(core: &Core, p: &Pane) -> AgentRef {
    AgentRef {
        app: p.app().unwrap_or("agent").to_string(),
        host: crate::runtime::host_id(&p.block_id),
        block: p.block_id.clone(),
        rex_session: core.mirror.session_label(&p.session_id).to_string(),
        pane: p.label.clone(),
        cwd: p.cwd.as_deref().map(|c| if p.host.is_some() { c.to_string() } else { crate::paths::tilde(c) }),
    }
}

fn default_title(a: &AgentRef) -> String {
    let place = match a.cwd.as_deref() {
        Some(cwd) => {
            let parts: Vec<&str> = cwd.trim_end_matches('/').rsplit('/').take(2).collect();
            parts.into_iter().rev().collect::<Vec<_>>().join("/")
        }
        None => a.rex_session.clone(),
    };
    format!("{} in {place}", app_name(&a.app))
}

fn open_for(core: &mut Core, a: AgentRef, session: Option<&str>, source: Option<&str>) -> Result<String> {
    let data = json!({
        "protocol": "agent",
        "title_source": "pane",
        "agent": a,
        "session": session,
        "source": source,
    });
    let id = core.open(&Who::Hub, &default_title(&a), data)?;
    core.agents.by_block.insert(a.block.clone(), Tracked::on(&id, &a.app, session.map(str::to_string)));
    Ok(id)
}

/// The names a pane in the `wheelhouse` session carries: its own and its
/// tab's. A start gives it both (`start::pane_name`), one as Rex makes it
/// (`rex run --label` names the pane, `rex new --window` its tab) and the
/// other after, which may not take. None in any other session.
fn start_names(core: &Core, p: &Pane) -> Vec<String> {
    if core.mirror.session_label(&p.session_id) != crate::start::SESSION {
        return Vec::new();
    }
    let tab = p.window_id.as_ref().and_then(|w| core.mirror.sessions.get(&p.session_id)?.windows.iter().find(|x| &x.window_id == w)).map(|w| w.label.clone());
    let mut names: Vec<String> = [Some(p.label.clone()), tab].into_iter().flatten().filter(|n| !n.is_empty()).collect();
    names.dedup();
    names
}

/// The dockets a start's pane name can be for: the name (`D-12`), and the
/// name without its number (`D-12-2`, a second agent on D-12).
fn named_dockets(name: &str) -> Vec<String> {
    let mut v = vec![name.to_string()];
    if let Some((d, n)) = name.rsplit_once('-')
        && !n.is_empty()
        && n.bytes().all(|b| b.is_ascii_digit())
    {
        v.push(d.to_string());
    }
    v
}

/// What `docket`'s starts whose outcome is unknown (`start::settle`) noted
/// of their panes, for each whose pane isn't claimed on it since. None on
/// a docket that's closed or this Mac doesn't write, and only this hub's
/// own notes: their `local` is this Mac.
fn unsettled(core: &Core, docket: &str) -> Vec<Value> {
    let open = core.store.state_arc(docket).ok().flatten().is_some_and(|st| st.is_open());
    if !open || core.unwritable(docket).is_some() {
        return Vec::new();
    }
    let own = core.store.own().to_string();
    let mut notes: Vec<Value> = Vec::new();
    for s in core.store.entries(docket).unwrap_or_default() {
        let Ok(e) = s.entry() else { continue };
        match e.kind.as_str() {
            "note" if s.node == own && e.data["start"] == "unknown" && e.data["name"].is_string() => notes.push(e.data),
            "claim" => notes.retain(|n| n["name"] != e.data["agent"]["pane"] || n["host"] != e.data["agent"]["host"]),
            _ => {}
        }
    }
    notes
}

/// The start whose outcome was unknown that `p` is the pane of, its agent
/// as that start would have claimed it, and its prompt: in the `wheelhouse`
/// session of the start's runtime and host, named as the start named it
/// (`names`, [`start_names`]), the only pane there by that name, for one
/// docket alone. That start is M0's note of it, or a basic run's attempt
/// in Unknown (A31u), whose run comes back with it.
fn unknown_start_of(core: &Core, p: &Pane, names: &[String]) -> Option<Unknown> {
    let host = crate::runtime::host_id(&p.block_id);
    let its = |n: &Value| n["host"] == host.as_str() && n["runtime"] == p.runtime.name() && names.iter().any(|x| n["name"] == x.as_str());
    let tracked = core.agents.by_block.get(&p.block_id).map(|t| t.docket.as_str());
    let mut dockets: Vec<String> = names.iter().flat_map(|n| named_dockets(n)).filter(|d| Some(d.as_str()) != tracked).collect();
    dockets.sort();
    dockets.dedup();
    let mut found = dockets.into_iter().filter_map(|d| {
        let note = unsettled(core, &d).into_iter().rev().find(its);
        let run = basic_unknown(core, &d, names, &host, p.runtime);
        match (note, run) {
            (None, None) => None,
            (note, run) => Some((d, note, run)),
        }
    });
    let (docket, note, run) = found.next()?;
    if found.next().is_some() {
        return None;
    }
    let name = match (&note, &run) {
        (Some(n), _) => n["name"].as_str()?.to_string(),
        (None, Some((r, _))) => basic_label(core, r)?,
        (None, None) => return None,
    };
    // Another pane by its name there may be the start's as well.
    let twins = core
        .mirror
        .panes
        .values()
        .any(|o| o.block_id != p.block_id && o.runtime == p.runtime && crate::runtime::host_id(&o.block_id) == host && start_names(core, o).contains(&name));
    if twins {
        return None;
    }
    let spec = run.as_ref().and_then(|(r, _)| r.spec().ok());
    let (app, cwd, prompt) = match (&note, &spec, &run) {
        (Some(n), ..) => (n["app"].as_str().unwrap_or("agent").to_string(), n["cwd"].as_str().map(str::to_string), n["prompt"].as_str().map(str::to_string)),
        (None, Some(s), Some((r, _))) => {
            let shown = r.policy().shown.or_else(|| match &s.workspace {
                crate::execution::spec::WorkspaceSpec::Folder { path } => Some(crate::paths::tilde(path)),
                crate::execution::spec::WorkspaceSpec::Git { repo, .. } => Some(repo.clone()),
            });
            (cs::word(&s.agent.app), shown, s.prompt.as_ref().map(|x| x.text.clone()).filter(|t| !t.is_empty()))
        }
        _ => return None,
    };
    let agent = AgentRef { app, host, block: p.block_id.clone(), rex_session: crate::start::SESSION.into(), pane: name, cwd };
    Some(Unknown { docket, agent, prompt, run })
}

/// A start whose outcome was unknown, as [`unknown_start_of`] finds its pane.
struct Unknown {
    docket: String,
    agent: AgentRef,
    prompt: Option<String>,
    /// The basic run and its attempt in Unknown (A31u), when it's a run's.
    run: Option<(cs::RunRow, cs::AttemptRow)>,
}

/// The pane name a basic run's start gave its pane: its binding's, else
/// its policy's label, else its docket's (`start::pane_name`).
fn basic_label(core: &Core, run: &cs::RunRow) -> Option<String> {
    let c = core.store.conn();
    let n = run.current_n?;
    let bound = cs::binding_of(c, crate::execution::ids::AttemptRef { run: run.run_id, n }).ok().flatten().map(|b| b.label).filter(|l| !l.is_empty());
    Some(bound.or_else(|| run.policy().label).unwrap_or_else(|| run.docket.clone()))
}

/// The run on `docket` whose basic attempt is Unknown (A31u, its
/// create's outcome unknown) and whose pane is one named `names` on
/// `host`'s Rex: the tracker adopts that pane by its label (A31a). Only on
/// a docket this hub writes now: an agent starting there can't wait for
/// its pen. A canceled run's is adopted whatever the pen, to close it:
/// its claim and its end wait for the pen.
fn basic_unknown(core: &Core, docket: &str, names: &[String], host: &str, runtime: crate::runtime::Kind) -> Option<(cs::RunRow, cs::AttemptRow)> {
    if runtime != crate::runtime::Kind::Rex {
        return None;
    }
    let writable = core.writable(docket);
    let c = core.store.conn();
    let runs = cs::runs_on(c, docket).ok()?;
    runs.into_iter().find_map(|r| {
        let a = cs::attempt(c, crate::execution::ids::AttemptRef { run: r.run_id, n: r.current_n? }).ok()??;
        let on = matches!(r.spec().ok()?.placement, crate::execution::spec::Placement::Basic { host: h } if h == host);
        let named = basic_label(core, &r).is_some_and(|l| names.contains(&l));
        let canceled = r.desired == crate::execution::state::Desired::Cancel;
        (a.kind == AttemptKind::Basic && a.phase == crate::execution::state::AttemptPhase::Unknown && on && named && (writable || canceled)).then_some((r, a))
    })
}

/// What [`lost_canceled_of`] found: the name, and the attempt it's the
/// pane of, with that attempt's binding.
pub(crate) struct LostCanceled {
    pub name: String,
    pub attempt: crate::execution::ids::AttemptRef,
    binding: String,
}

/// After A28: the name `p` carries, when it's the pane of a canceled
/// basic run's attempt that was marked lost (by its owner, or by a share)
/// before its pane was seen. The cancel stands, so the pane closes;
/// nothing goes on the record, its attempt having ended. Per attempt:
/// one marked lost while its run was canceled (`exec_canceled_lost`), even
/// once the run was retried and its current attempt is another. Only by a
/// name that's its own: one such attempt, still held (A28 kept it
/// charged), whose binding carries the name on `p`'s host, with no pane
/// yet or this one, and no other pane by that name there. Looked for as a
/// pane turns up or changes, and over the panes shown already once a run
/// is marked lost ([`take_unknown_on`]).
fn lost_canceled_of(core: &Core, p: &Pane, names: &[String]) -> Option<LostCanceled> {
    if p.runtime != crate::runtime::Kind::Rex {
        return None;
    }
    let host = crate::runtime::host_id(&p.block_id);
    let c = core.store.conn();
    let mut dockets: Vec<String> = names.iter().flat_map(|n| named_dockets(n)).collect();
    dockets.sort();
    dockets.dedup();
    let mut found = Vec::new();
    for d in dockets {
        for r in cs::runs_on(c, &d).ok()? {
            let on = matches!(r.spec().ok().map(|s| s.placement), Some(crate::execution::spec::Placement::Basic { host: h }) if h == host);
            if !on {
                continue;
            }
            let held: Vec<u32> = c
                .prepare(
                    "SELECT a.n FROM exec_attempts a JOIN exec_canceled_lost l ON l.run_id = a.run_id AND l.n = a.n
                     WHERE a.run_id = ?1 AND a.held = 1 AND a.kind = 'basic' AND a.phase = 'ended' ORDER BY a.n",
                )
                .and_then(|mut st| st.query_map([r.run_id.hex()], |x| x.get(0))?.collect())
                .ok()?;
            for n in held {
                // Its binding, released as A28 ended the attempt.
                let bound: Option<(String, String, Option<String>)> = c
                    .query_row(
                        "SELECT binding_id, label, block FROM exec_bindings WHERE run_id = ?1 AND n = ?2 ORDER BY created_at DESC LIMIT 1",
                        rusqlite::params![r.run_id.hex(), n],
                        |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)),
                    )
                    .ok();
                let Some((binding, label, block)) = bound else { continue };
                if block.as_deref().is_none_or(|b| b == p.block_id) && !label.is_empty() && names.contains(&label) {
                    found.push(LostCanceled { name: label, attempt: crate::execution::ids::AttemptRef { run: r.run_id, n }, binding });
                }
            }
        }
    }
    let [one] = <[LostCanceled; 1]>::try_from(found).ok()?;
    let twins = core
        .mirror
        .panes
        .values()
        .any(|o| o.block_id != p.block_id && o.runtime == p.runtime && crate::runtime::host_id(&o.block_id) == host && start_names(core, o).contains(&one.name));
    (!twins).then_some(one)
}

/// A pane [`lost_canceled_of`] found, closing: its attempt's binding
/// gains the pane (it had none), so the tracker's absence proof lets go of
/// the attempt's slot once it's gone (`release_held` looks up by block).
/// The tracker waits for that absence itself when no docket follows the
/// pane ([`held_absent`]).
fn closing_lost(core: &mut Core, lost: &LostCanceled, p: &Pane) {
    let filled = core.store.write(|tx| {
        Ok(tx.conn().execute(
            "UPDATE exec_bindings SET block = ?2, session = COALESCE(session, ?3), window = COALESCE(window, ?4), updated_at = ?5 WHERE binding_id = ?1 AND block IS NULL",
            rusqlite::params![lost.binding, p.block_id, p.session_id, p.window_id, crate::time::now_ms()],
        )?)
    });
    if let Err(e) = filled {
        say!("runs: {}'s pane {} couldn't be kept on its binding: {e:#}", lost.attempt, p.block_id);
    }
    if !core.agents.by_block.contains_key(&p.block_id) {
        core.agents.held.entry(p.block_id.clone()).or_default();
    }
}

/// After A28, each sweep: the panes [`lost_canceled_of`] finds now,
/// as (session, block), to close again until they're gone. Nothing to look
/// for while no attempt marked lost after a cancel is kept charged.
pub(crate) fn lost_canceled_panes(core: &Core) -> Vec<(String, String)> {
    let any = core.store.conn().query_row(
        "SELECT EXISTS (SELECT 1 FROM exec_attempts a JOIN exec_canceled_lost l ON l.run_id = a.run_id AND l.n = a.n WHERE a.held = 1 AND a.kind = 'basic')",
        [],
        |r| r.get::<_, bool>(0),
    );
    if !any.unwrap_or(false) {
        return Vec::new();
    }
    core.mirror
        .panes
        .values()
        .filter(|p| p.is_agent())
        .filter_map(|p| {
            let names = start_names(core, p);
            lost_canceled_of(core, p, &names).map(|_| (p.session_id.clone(), p.block_id.clone()))
        })
        .collect()
}

/// Whether `docket` is one the hub opened for the pane `block` as it turned
/// up (`open_for`), still open, with no other agent on it ever.
fn opened_for(core: &Core, docket: &str, block: &str) -> bool {
    let Ok(Some(st)) = core.store.state_arc(docket) else { return false };
    let [only] = st.agents.as_slice() else { return false };
    let first = || core.store.entries(docket).ok().and_then(|v| v.first().and_then(|s| s.entry().ok()));
    st.is_open()
        && st.protocol == "agent"
        && only.agent.block == block
        && only.joined_at == st.created_at
        && first().is_some_and(|e| e.kind == "open" && e.data["agent"]["block"] == block)
}

/// Put `p` on the docket of the start whose outcome was unknown that it's
/// the pane of ([`unknown_start_of`]), as that start would have put it
/// (`start::settle`): claimed, with its prompt and a note that it turned
/// up. A pane
/// followed already moves only from a docket the hub opened for it as it
/// turned up ([`opened_for`]), which is dropped, as `settle` drops one
/// when Rex answers; never from one it was put on or joined. Whether it was.
pub(crate) fn take_unknown(core: &mut Core, p: &Pane) -> Result<bool> {
    // Run on each change of a followed pane: a started agent's name is its
    // own docket's, which is never looked in, so it reads nothing more.
    let names = start_names(core, p);
    if names.is_empty() {
        return Ok(false);
    }
    let Some(Unknown { docket, agent, prompt, run }) = unknown_start_of(core, p, &names) else {
        // After A28: a canceled run's pane turning up after it was
        // marked lost still closes.
        if let Some(lost) = lost_canceled_of(core, p, &names) {
            say!("runs: {} turned up as {}, the pane of {}, canceled and then marked lost: it closes, as its cancel stands", p.block_id, lost.name, lost.attempt);
            closing_lost(core, &lost, p);
            crate::start::close_later(p.session_id.clone(), p.block_id.clone());
            return Ok(true);
        }
        return Ok(false);
    };
    let from = core.agents.by_block.get(&p.block_id).map(|t| t.docket.clone());
    if from.as_deref().is_some_and(|d| !opened_for(core, d, &p.block_id)) {
        return Ok(false);
    }
    // Its own hook may have said its prompt already, on the docket opened
    // for it: then that prompt isn't waited for again.
    let heard = from.as_deref().is_some_and(|o| core.store.state_arc(o).ok().flatten().is_some_and(|st| st.prompts > 0));
    let place = format!("{}/{}{}", crate::start::SESSION, agent.pane, if agent.host == "local" { String::new() } else { format!(" on {}", agent.host) });
    let claim = json!({ "source": "wheelhouse", "agent": agent });
    // Its run was canceled while the create's outcome was unknown
    // (A31us): adopted all the same, then closed, and the tracker ends it
    // `canceled`.
    let canceled = run.as_ref().is_some_and(|(r, _)| r.desired == crate::execution::state::Desired::Cancel);
    match run {
        // A31a: the claim, with the run's fields, and its binding live,
        // in one commit.
        Some((r, _)) => adopt_basic(core, p, &r, &agent, claim)?,
        None => drop(core.append(&docket, "claim", &Who::Hub, None, claim)?),
    }
    if let Some(o) = &from
        && !cs::live_runs_on(core.store.conn(), o, None)?
    {
        let gone = core.append(o, "set", &Who::Hub, None, json!({ "status": "dropped" }));
        let why = format!("it's {docket}'s agent, from a start whose outcome was unknown");
        if let Err(e) = gone.and_then(|_| core.append(o, "release", &Who::Hub, None, json!({ "reason": why, "block": p.block_id }))) {
            say!("{o}: couldn't drop it for {docket}, whose agent's pane {} is: {e:#}", p.block_id);
        }
    }
    if canceled {
        adopt(core, &docket, &agent, None);
        let (session, block) = (p.session_id.clone(), p.block_id.clone());
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                if let Err(e) = crate::runtime::for_id(&block).close(&session, &block).await {
                    say!("runs: closing {block}, whose run was canceled before it turned up: {e:#}");
                }
            });
        }
        return Ok(true);
    }
    adopt(core, &docket, &agent, prompt.as_deref().filter(|_| !heard));
    let was = from.map(|o| format!(" Wheelhouse had opened {o} for it as it turned up, and dropped that."));
    let note = format!("Its agent started after all: its pane {place} turned up ({}).{}", p.block_id, was.unwrap_or_default());
    let mut after = vec![core.append(&docket, "note", &Who::Hub, Some(note), json!({ "start": "found", "block": p.block_id }))];
    if core.store.state(&docket)?.is_some_and(|st| st.status == "todo") {
        after.push(core.append(&docket, "set", &Who::Hub, None, json!({ "status": "in_progress" })));
    }
    // Its first prompt, as `settle` keeps it: an agent on another host has
    // no hook to say it.
    if let Some(text) = prompt {
        after.push(core.append(&docket, "note", &Who::Owner, Some(text), json!({ "via": "prompt", "from": "wheelhouse", "block": p.block_id })));
    }
    for e in after.into_iter().filter_map(Result::err) {
        say!("{docket}: its agent's pane {} turned up, and this didn't go on the record: {e:#}", p.block_id);
    }
    Ok(true)
}

/// A31a: a basic attempt in Unknown goes Running as the tracker adopts
/// its pane by its label: its binding filled in with the pane (or made,
/// when its start never knew one) and live, and the claim with the run's
/// fields, in one commit. Read again inside it: one that moved since is
/// left as it is, and the claim is the plain one.
fn adopt_basic(core: &mut Core, p: &Pane, run: &cs::RunRow, agent: &AgentRef, claim: Value) -> Result<()> {
    use crate::control::admit::{self, Effects};
    use crate::execution::transition::{self as tr, Actor, Event};
    let instance = rex_instance(&p.block_id);
    let docket = run.docket.clone();
    let (adopted, _) = core.commit(&[Who::Hub], |tx, s| {
        let c = tx.conn();
        let at = crate::time::now_ms();
        let now = (cs::run(c, run.run_id)?, run.current_n);
        let (Some(r), Some(n)) = now else { anyhow::bail!("{} is gone", run.alias()) };
        let me = crate::execution::ids::AttemptRef { run: r.run_id, n };
        let a = cs::attempt(c, me)?.ok_or_else(|| anyhow::anyhow!("no attempt {me}"))?;
        let step = match tr::step(&a.attempt(), &Event::Adopted, Actor::Tracker) {
            Ok(step) if a.kind == AttemptKind::Basic => step,
            _ => {
                let st = s.sign(tx, &docket, "claim", &Who::Hub, None, claim.clone(), Vec::new())?;
                tx.append_staged(&st)?;
                return Ok(None);
            }
        };
        let worker = match a.worker_id {
            Some(w) => w,
            None => cs::embedded_worker(c)?.ok_or_else(|| anyhow::anyhow!("no embedded worker for {me}"))?,
        };
        match cs::binding_of(c, me)? {
            Some(b) => {
                let pane = crate::execution::binding::Binding {
                    binding: b.binding_id,
                    attempt: me,
                    generation: b.generation,
                    worker: b.worker_id,
                    runtime: crate::execution::worker::RuntimeKind::Rex,
                    instance: instance.clone(),
                    session: p.session_id.clone(),
                    window: p.window_id.clone(),
                    block: p.block_id.clone(),
                    label: agent.pane.clone(),
                    agent_session: None,
                    correlation: None,
                    state: crate::execution::binding::BindingState::Live,
                };
                cs::set_binding_pane(c, &pane, &at)?;
            }
            None => cs::insert_binding(
                c,
                &cs::NewBinding {
                    binding_id: crate::execution::ids::BindingId(cs::new_id()),
                    attempt: me,
                    generation: 1,
                    worker_id: worker,
                    instance: &instance,
                    session: Some(&p.session_id),
                    window: p.window_id.as_deref(),
                    block: Some(&p.block_id),
                    label: &agent.pane,
                    agent_session: None,
                    activation: AttemptKind::Basic.activation(),
                    correlation: None,
                    state: crate::execution::binding::BindingState::Pending,
                    at: &at,
                },
            )?,
        }
        admit::apply(tx, s, &r, &a, step, Effects { claim: Some(claim.clone()), ..Default::default() })?;
        Ok(Some(me))
    })?;
    if let Some(a) = adopted {
        say!("runs: {docket}: {} turned up for {a}, whose start's outcome was unknown: Running", p.block_id);
    }
    Ok(())
}

/// Once a start on `docket` settled with its outcome unknown: its pane, if
/// the mirror shows it already (Rex answered late, or not at all), goes on
/// `docket` now ([`take_unknown`]).
pub(crate) fn take_unknown_on(core: &mut Core, docket: &str) {
    let mine = |core: &Core, p: &Pane| start_names(core, p).iter().any(|n| named_dockets(n).iter().any(|d| d == docket));
    let panes: Vec<Pane> = core.mirror.panes.values().filter(|p| p.is_agent() && mine(core, p)).cloned().collect();
    for p in panes {
        match take_unknown(core, &p) {
            Ok(true) => core.live_changed(),
            Ok(false) => {}
            Err(e) => say!("{docket}: its agent's pane {} turned up, and it couldn't be put on it: {e:#}", p.block_id),
        }
    }
}

/// Whether a prompt as the hook reports it is, or holds, `typed`: the same
/// text, or its lines among the prompt's, in a run (as a harness joins
/// queued messages). Whole lines only: a short message ("ok") isn't found
/// inside a word.
pub fn holds(prompt: &str, typed: &str) -> bool {
    let (prompt, typed) = (prompt.trim(), typed.trim());
    if typed.is_empty() {
        return false;
    }
    if prompt == typed {
        return true;
    }
    let a: Vec<&str> = prompt.lines().map(str::trim).collect();
    let b: Vec<&str> = typed.lines().map(str::trim).collect();
    b.len() <= a.len() && a.windows(b.len()).any(|w| w == b.as_slice())
}

/// Track a pane Wheelhouse started on a docket it already opened.
pub fn adopt(core: &mut Core, docket: &str, a: &AgentRef, prompt: Option<&str>) {
    let shown_agent = core.mirror.panes.get(&a.block).is_some_and(|p| p.is_agent());
    let (adopted_at_read, resync_host) = if !shown_agent && crate::runtime::of(&a.block) == crate::runtime::Kind::Rex {
        let host = crate::runtime::rex::host_of(&a.block);
        let seq = core.mirror.read_seq(crate::runtime::Kind::Rex, host.as_deref());
        (Some(seq), Some(host))
    } else {
        (None, None)
    };
    let mut tracked = Tracked { adopted_at_read, ..Tracked::on(docket, &a.app, None) };
    if let Some(p) = prompt {
        tracked.push_pending_prompt(p);
    }
    core.agents.by_block.insert(a.block.clone(), tracked);
    core.agents.gone_seen.remove(&a.block);
    if let Some(host) = resync_host {
        crate::runtime::rex::request_resync(host.as_deref());
    }
    // A real `block_closed` may have landed before `/exec` adopted the pane:
    // start its grace now instead of missing the close.
    if core.mirror.gone.contains(&a.block) && served_elsewhere(core, &a.block).is_none() {
        judge(core, &a.block);
    }
}

/// Write what changed in a tracked pane's program status.
fn status(core: &mut Core, p: &Pane) -> Result<()> {
    let Some(t) = core.agents.by_block.get(&p.block_id).cloned() else { return Ok(()) };
    let head = p.headline().cloned();
    let state = head.as_ref().map(|r| r.state.clone());
    let root = p.root().map(|r| r.state.clone());

    if let Some(h) = head.as_ref().filter(|h| matches!(h.state.as_str(), "blocked" | "error")) {
        let seen = h.updated_at.clone().or_else(|| h.msg.clone());
        if state != t.state || seen != t.blocked_seen {
            let data = json!({ "what": h.state, "kind": h.kind, "record": h.id, "title": h.title, "block": p.block_id });
            core.append(&t.docket, "observed", &Who::Hub, h.msg.clone(), data)?;
            let _ = core.events.send(json!({ "type": "needs", "docket": t.docket, "block": p.block_id, "what": h.state, "updated_at": h.updated_at }));
            if let Some(tt) = core.agents.by_block.get_mut(&p.block_id) {
                tt.blocked_seen = seen;
            }
        }
    }
    if t.root.as_deref() == Some("working") && matches!(root.as_deref(), Some("done" | "idle")) {
        turn_status(core, &p.block_id, root.as_deref().unwrap_or("done"))?;
    }
    if let Some(tt) = core.agents.by_block.get_mut(&p.block_id) {
        tt.state = state;
        tt.root = root;
    }
    Ok(())
}

fn turn_status(core: &mut Core, block: &str, state: &str) -> Result<()> {
    match core.agents.turns.get_mut(block) {
        Some(pt) if pt.message.is_some() && pt.status.is_none() => {
            pt.status = Some(state.to_string());
            flush_turn(core, block)
        }
        _ => {
            flush_turn(core, block)?;
            core.agents.turns.insert(block.to_string(), PendingTurn { since: Instant::now(), status: Some(state.into()), message: None });
            Ok(())
        }
    }
}

fn turn_message(core: &mut Core, block: &str, message: &str) -> Result<()> {
    match core.agents.turns.get_mut(block) {
        Some(pt) if pt.status.is_some() && pt.message.is_none() => {
            pt.message = Some(message.to_string());
            flush_turn(core, block)
        }
        _ => {
            flush_turn(core, block)?;
            core.agents.turns.insert(block.to_string(), PendingTurn { since: Instant::now(), status: None, message: Some(message.into()) });
            Ok(())
        }
    }
}

fn flush_turn(core: &mut Core, block: &str) -> Result<()> {
    let Some(pt) = core.agents.turns.remove(block) else { return Ok(()) };
    let Some(t) = core.agents.by_block.get(block) else { return Ok(()) };
    let docket = t.docket.clone();
    let summary = pt.message.as_deref().and_then(summarize);
    let links = pt.message.clone();
    let reply = core
        .agents
        .remote
        .remove(block)
        .then(|| summary.clone().or_else(|| pt.message.as_deref().map(|m| m.lines().find(|l| !l.trim().is_empty()).unwrap_or("").chars().take(200).collect())));
    core.append(&docket, "turn", &Who::Hub, pt.message, json!({ "state": pt.status, "summary": summary, "block": block }))?;
    // You asked from the app: the reply comes to your phone.
    if let Some(text) = reply {
        let _ = core.events.send(json!({ "type": "turn", "docket": docket, "block": block, "text": text }));
    }
    // A Claude artifact the turn names is kept with the docket, as a link.
    if let Some(text) = links
        && let Err(e) = crate::artifacts::keep_links(core, &docket, &text)
    {
        say!("{docket}: keeping the turn's links: {e:#}");
    }
    Ok(())
}

fn release(core: &mut Core, block: &str, reason: &str) -> Result<()> {
    release_as(core, block, reason, "done")
}

/// The pane leaves its docket. When it was the last agent on it, the
/// docket is released and set to `status`.
fn release_as(core: &mut Core, block: &str, reason: &str, status: &str) -> Result<()> {
    release_why(core, block, reason, TrackerEnd::of_words(reason), Some(status)).map(|_| ())
}

/// The pane leaves the docket the tracker has it on, for `why`,
/// and the tracker lets it go. `status`: as `release_as`; with
/// none, the docket keeps its status. Returns the docket.
fn release_why(core: &mut Core, block: &str, reason: &str, why: ReasonCode, status: Option<&str>) -> Result<Option<String>> {
    flush_turn(core, block)?;
    let Some(t) = core.agents.by_block.remove(block) else { return Ok(None) };
    core.mirror.gone.remove(block);
    core.agents.gone_seen.remove(block);
    let_go(core, &t.docket, block, reason, why, status, false)?;
    if core.agents.released_subagents.len() < 64 {
        core.agents.released_subagents.push((t.docket.clone(), block.to_string()));
    }
    Ok(Some(t.docket))
}

/// The hub stopped following this pane's Rex host on purpose: release it with
/// the deliberate let-go reason (`ReasonCode::Left`) and no receipt.
pub fn release_forgotten_host(core: &mut Core, block: &str, reason: &str) -> Result<()> {
    if let Err(e) = flush_turn(core, block) {
        say!("agents: turn {block}: {e:#}");
    }
    let Some(t) = core.agents.by_block.remove(block) else { return Ok(()) };
    core.mirror.gone.remove(block);
    core.agents.gone_seen.remove(block);
    let_go(core, &t.docket, block, reason, ReasonCode::Left, Some("done"), true)
}

/// The record of a pane leaving `docket`: its `release` and, with
/// `status`, `release_as`'s status rule (the last agent on a docket whose
/// status is its own to set). When the pane is a run's (embedded, basic or
/// attached), its attempt ends in the same commit (A19t), `why` its
/// reason, with the receipt its edge gives it (unless `no_receipt` is set for a
/// deliberate let-go). A shared docket's is M0's, written through its
/// workspace, with no run.
fn let_go(core: &mut Core, docket: &str, block: &str, reason: &str, why: ReasonCode, status: Option<&str>, no_receipt: bool) -> Result<()> {
    if shared(core, docket) {
        core.append(docket, "release", &Who::Hub, None, json!({ "reason": reason, "block": block }))?;
        if let Some(status) = status {
            // A Review's or a Build's docket status is its protocol's to set: a
            // Review docket outlives any one of its panes, and ends when the PR's
            // review is over and no pane of it is left.
            let st = core.store.state(docket)?;
            let ours = st.as_ref().is_none_or(|s| s.protocol != "review") && core.store.build_task(docket)?.is_none();
            let last = st.as_ref().is_none_or(|s| s.agents_on().next().is_none());
            if ours && last {
                core.append(docket, "set", &Who::Hub, None, json!({ "status": status }))?;
            }
        }
        return Ok(());
    }
    let signer = (!no_receipt).then(receipts).flatten();
    let end = TrackerEnd { why, receipts: signer.as_ref().map(|s| s as &dyn SignReceipt), no_receipt };
    crate::fault::point("tracker.release");
    let (out, _) = core.commit(&[Who::Hub], |tx, s| match status {
        Some(status) => agent_tx::release_as(tx, s, docket, block, reason, status, end),
        None => agent_tx::release_only(tx, s, docket, block, reason, end),
    })?;
    if let Some(a) = out.ended {
        crate::fault::point("tracker.released");
        say!("runs: {docket}: {block} left ({reason}), and its attempt {a} ended");
        settle_wake(core);
    }
    Ok(())
}

/// An attempt the tracker ended may have queued its worker's Settle (in
/// the same commit): the embedded link's waiting exchange hands it on
/// now, rather than at its next heartbeat.
fn settle_wake(core: &Core) {
    core.runs.outbox.notify_waiters();
}

/// The embedded worker's receipt signer (`worker::signer()`), once
/// `worker::boot` installed it: none before, and none for a hub with no
/// worker, whose attempts end with no receipt.
fn receipts() -> Option<crate::worker::ReceiptSigner> {
    #[cfg(test)]
    if let Some(s) = TEST_RECEIPTS.with(|s| s.borrow().clone()) {
        return Some(s);
    }
    crate::worker::signer()
}

#[cfg(test)]
thread_local! {
    /// For tests: the worker's signer, without installing a worker in the
    /// process (`worker::boot` is once per process).
    pub(crate) static TEST_RECEIPTS: std::cell::RefCell<Option<crate::worker::ReceiptSigner>> = const { std::cell::RefCell::new(None) };
}

/// The embedded worker's key signs the `observed_exit` receipt of an
/// attempt the tracker ends (A19t): the signer's lock-free handle, with
/// no journal read under the hub's lock. The receipt's boot is the one the
/// control plane gives it, this process's, as the fixtures have it.
impl SignReceipt for crate::worker::ReceiptSigner {
    fn observed_exit(&self, r: crate::execution::receipt::Receipt) -> Result<String> {
        Ok(self.sign(&r))
    }
}

/// Whether `docket` is written through a Teams workspace,
/// directly or as a local docket that was shared: its entries go through
/// the workspace's outbox (`core.append`), never one `Core::commit`, and
/// its panes never have a run.
fn shared(core: &Core, docket: &str) -> bool {
    core.team.as_ref().is_some_and(|t| t.shares(t.aliases.get(docket).map_or(docket, String::as_str)))
}

/// The binding a pane has, if one isn't released, with its run: what
/// `hook`, `reconcile_one` and `load` ask first. A store that
/// can't be read is said and taken as none: the pane is tracked as M0 did.
fn binding_of(core: &Core, block: &str) -> Option<(cs::BindingRow, cs::RunRow, cs::AttemptRow)> {
    let c = core.store.conn();
    let read = || -> Result<Option<(cs::BindingRow, cs::RunRow, cs::AttemptRow)>> {
        let Some(b) = cs::binding_by_block(c, block)? else { return Ok(None) };
        let (Some(run), Some(a)) = (cs::run(c, b.run_id)?, cs::attempt(c, b.attempt_ref())?) else { return Ok(None) };
        Ok(Some((b, run, a)))
    };
    read().unwrap_or_else(|e| {
        say!("runs: {block}'s binding couldn't be read: {e:#}");
        None
    })
}

/// The pane's run, when the tracker owns its end there: a binding that
/// isn't released, of an embedded, basic or attached attempt, whose
/// run is on `docket`.
fn run_here(core: &Core, block: &str, docket: &str) -> Option<(cs::BindingRow, cs::RunRow, cs::AttemptRow)> {
    binding_of(core, block).filter(|(_, run, a)| a.kind.tracker_owned() && run.docket == docket)
}

/// Before `team::member::share` makes `local` a local alias of the shared
/// docket `to`, each run on a pane this hub tracks there ends (`exited`,
/// `left`), in a commit of its own on `local`'s record, whose `release`
/// says `via: "share"`. Once `local` is an alias its entries can't share a
/// commit, so this comes first. The panes stay tracked, and the
/// share then moves them as today, on M0's path, with no run. A run
/// with no pane tracked yet is canceled. A run that can't end is said, and
/// the share goes on. The attempts ended here.
pub fn end_runs_for_share(core: &mut Core, local: &str, to: &str) -> Vec<crate::execution::ids::AttemptRef> {
    let panes: Vec<String> = core.agents.by_block.iter().filter(|(_, t)| t.docket == local).map(|(b, _)| b.clone()).collect();
    let mut out = Vec::new();
    for block in panes {
        if run_here(core, &block, local).is_none() {
            continue;
        }
        if let Err(e) = flush_turn(core, &block) {
            say!("agents: turn {block}: {e:#}");
        }
        let signer = receipts();
        let end = TrackerEnd { why: ReasonCode::Left, receipts: signer.as_ref().map(|s| s as &dyn SignReceipt), no_receipt: false };
        let release = json!({ "reason": format!("shared as {to}"), "block": block, "via": "share" });
        match core.commit(&[Who::Hub], |tx, s| agent_tx::release_with(tx, s, local, &block, release, end)) {
            Ok((r, _)) => out.extend(r.ended),
            Err(e) => say!("runs: {local}: {block}'s run didn't end before the share, and stays as it is: {e:#}"),
        }
    }
    if !out.is_empty() {
        settle_wake(core);
    }
    // A run with no pane tracked here was canceled and waited for before
    // (`dispatch::clear_for_share`), and settled in this hold
    // (`dispatch::settle_for_share`): nothing is canceled here.
    let _ = to;
    out
}

/// For a caller whose own commit ends a pane's attempt through
/// `control::agent_tx` (a cancel with `keep_pane`): the pane's
/// pending turn goes on the record first, as it does before any release
/// here. After its commit, the caller drops the pane from
/// `core.agents.by_block`.
pub fn before_release(core: &mut Core, block: &str) -> Result<()> {
    flush_turn(core, block)
}

/// The agent's exec failed after its admission (`/exec {ok:
/// false}`). The tracker lets its pane go and ends its attempt through
/// A19t (`failed`, `exec_failed`) in one commit, with its receipt. The
/// embedded link's `worker::Admit::exec_failed` calls it under the lock.
pub fn exec_failed(core: &mut Core, block: &str) -> Result<()> {
    match release_why(core, block, "agent exited", ReasonCode::ExecFailed, Some("done"))? {
        Some(_) => Ok(()),
        // Not tracked (a restart since): the attempt still ends.
        None => match binding_of(core, block) {
            Some((_, run, _)) => let_go(core, &run.docket, block, "agent exited", ReasonCode::ExecFailed, Some("done"), false),
            None => Ok(()),
        },
    }
}

/// A docket the hub opened for a pane, with nothing on it since: only what
/// the hub writes for a pane (its opening, claims, releases, what it saw,
/// a status), and from no one else.
fn never_work(core: &Core, st: &crate::record::fold::DocketState) -> Result<bool> {
    if st.protocol != "agent" || st.title_source != "pane" {
        return Ok(false);
    }
    for s in core.store.entries(&st.id)? {
        let e = s.entry()?;
        let hub = e.actor.typ == "hub";
        let quiet = match e.kind.as_str() {
            "open" | "claim" | "release" => true,
            // A run's milestones aren't work either.
            "observed" => matches!(e.data["what"].as_str(), Some("blocked" | "error" | "run")),
            "set" => e.data.get("status").is_some() && e.data.get("title").is_none() && e.data.get("hold").is_none(),
            _ => false,
        };
        if !hub || !quiet {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether a docket's panes are a protocol's (Review's, Build's), which
/// starts and ends them itself.
fn protocols(core: &Core, docket: &str) -> Result<Option<&'static str>> {
    if core.store.build_task(docket)?.is_some() {
        return Ok(Some("Build"));
    }
    Ok(match core.store.state(docket)?.map(|s| s.protocol) {
        Some(p) if p == "review" => Some("Review"),
        Some(p) if p == "build" => Some("Build"),
        _ => None,
    })
}

/// An agent already running joins a docket, beside the agents on it. Its
/// pane leaves the docket it was on: one with nothing on it yet is dropped.
/// A role, as it goes into other agents' briefs: one line, at most
/// `ROLE_CHARS`, letters, digits, spaces and `-_./+:`, nothing that reads
/// as the brief's own words (no heading, list, code or line break).
const ROLE_CHARS: usize = 40;

pub fn valid_role(role: &str) -> std::result::Result<String, String> {
    let r = role.trim();
    if r.is_empty() || r.chars().count() > ROLE_CHARS || !r.chars().all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.' | '/' | '+' | ':')) {
        return Err(format!("a role is up to {ROLE_CHARS} letters, digits, spaces, '-', '_', '.', '/', '+' or ':', on one line"));
    }
    Ok(r.split_whitespace().collect::<Vec<_>>().join(" "))
}

pub fn join(core: &mut Core, block: &str, docket: &str, role: Option<&str>) -> Result<Value> {
    // A pane held for another control plane is its run's.
    if let Some(why) = elsewhere_refusal(core, block) {
        return Err(crate::control::agent_tx::Managed(why).into());
    }
    let role = role.map(valid_role).transpose().map_err(|e| anyhow::anyhow!(e))?;
    let role = role.as_deref();
    let p = core.mirror.panes.get(block).filter(|p| p.is_agent()).cloned().ok_or_else(|| anyhow::anyhow!("wh join runs in an agent's pane"))?;
    let st = core.store.state(docket)?.ok_or_else(|| anyhow::anyhow!("no docket {docket}"))?;
    if !st.is_open() {
        anyhow::bail!("{docket} is {}: reopen it first", st.status.replace('_', " "));
    }
    if let Some(h) = &st.hold {
        anyhow::bail!("{docket} is on hold ({h}): resume it first");
    }
    if let Some(p) = protocols(core, docket)? {
        anyhow::bail!("{docket} is {p}'s: {p} puts its own agents on it");
    }
    let t = core.agents.by_block.get(block).cloned();
    if let Some(t) = &t {
        if t.docket == docket {
            return Ok(json!({ "docket": docket, "already": true, "others": st.agents_on().filter(|a| a.agent.block != block).count() }));
        }
        if let Some(p) = protocols(core, &t.docket)? {
            anyhow::bail!("this pane is {p}'s, on {}", t.docket);
        }
    }
    // A pane another run holds isn't joined elsewhere (409
    // `binding_managed`): a dispatched or basic run's, or Review's or
    // Build's. A join run's is exempt: the move ends it below. Not a
    // quarantined one's, which no release ends (A19t has no row from
    // Quarantined): its owner resolves it or marks it lost first.
    let bound = binding_of(core, block);
    use crate::execution::state::AttemptPhase;
    if let Some((_, run, a)) = bound.as_ref().filter(|(_, run, a)| a.phase != AttemptPhase::Ended && (run.origin != "join" || a.phase == AttemptPhase::Quarantined)) {
        return Err(agent_tx::Managed(agent_tx::managed_words(run, a)).into());
    }
    let app = p.app().unwrap_or("agent").to_string();
    let session = t.as_ref().and_then(|t| t.session.clone());
    let a = agent_ref(core, &p);
    let others = st.agents_on().filter(|a| a.agent.block != block).count();
    // The docket it leaves (the one the tracker has it on, else its join
    // run's): one with nothing on it yet is dropped.
    let old = t.as_ref().map(|t| t.docket.clone()).or_else(|| bound.map(|(_, run, _)| run.docket)).filter(|o| o != docket);
    let from = match old {
        Some(o) => {
            let fresh = core.store.state(&o)?.is_some_and(|s| s.prompts == 0 && s.turns == 0);
            Some((o, fresh))
        }
        None => None,
    };
    let leaving = format!("joined {docket}");
    // A shared docket either side keeps M0's path: its entries go
    // through its workspace, and can't share a commit. The pane's old
    // docket's release goes first, by itself, as M0 wrote it.
    let legacy = shared(core, docket);
    if let Some((old, fresh)) = &from
        && (legacy || shared(core, old))
    {
        release_as(core, block, &leaving, if *fresh { "dropped" } else { "done" })?;
    }
    if legacy {
        core.agents.by_block.insert(block.to_string(), Tracked::on(docket, &app, session.clone()));
        core.append(docket, "claim", &Who::Hub, None, json!({ "session": session, "source": "join", "role": role, "agent": a }))?;
        // Under way now; on a shared docket only if this hub may say so (an
        // owner's): a member's agent joining doesn't move it.
        if st.status == "todo" && crate::team::member::may(core, docket, "set") {
            core.append(docket, "set", &Who::Hub, None, json!({ "status": "in_progress" }))?;
        }
        core.live_changed();
        return Ok(json!({ "docket": docket, "others": others }));
    }
    // Attaches, never allocates (A32): an `origin: join` run born Running,
    // with a binding of this pane, in the commit of its claim. And the old
    // docket's release, with its join run's end (`joined_elsewhere`),
    // in that same commit.
    let x = attach_of(&p, docket, "join", "owner", role_spec(crate::execution::spec::RoleKind::Agent, None, role.map(str::to_string)), session.as_deref());
    let x = x.as_ref().map(Attaching::as_attach);
    // Not when the shared side's release went first, above.
    let leave_old = from.filter(|(old, _)| core.agents.by_block.get(block).is_none_or(|t| &t.docket == old) && !shared(core, old));
    if leave_old.is_some() {
        flush_turn(core, block)?;
    }
    let was = core.agents.by_block.remove(block);
    let signer = receipts();
    let end = TrackerEnd { why: ReasonCode::JoinedElsewhere, receipts: signer.as_ref().map(|s| s as &dyn SignReceipt), no_receipt: false };
    let joined = core.commit(&[Who::Hub], |tx, s| {
        if let Some((old, fresh)) = &leave_old {
            agent_tx::release_as(tx, s, old, block, &leaving, if *fresh { "dropped" } else { "done" }, end)?;
        }
        agent_tx::join(tx, s, docket, block, role, &a, session.as_deref(), x.as_ref())
    });
    let attached = match joined {
        Ok((attached, _)) => attached,
        Err(e) => {
            // Nothing was written: the pane stays where it was.
            if let Some(w) = was {
                core.agents.by_block.insert(block.to_string(), w);
            }
            return Err(e);
        }
    };
    if let Some(r) = &attached {
        say!("runs: {block} joined {docket} as {}", r.run.alias());
    }
    if leave_old.is_some() {
        settle_wake(core);
    }
    core.agents.by_block.insert(block.to_string(), Tracked::on(docket, &app, session.clone()));
    core.live_changed();
    Ok(json!({ "docket": docket, "others": others }))
}

/// A pane Review or Build opened: its launch is theirs, unchanged, and
/// its one claim records an attached run in the same commit (A32).
pub struct Opened<'a> {
    pub docket: &'a str,
    /// The pane as the claim names it.
    pub agent: &'a AgentRef,
    pub created: &'a crate::runtime::Created,
    /// The pane's folder, absolute.
    pub cwd: &'a str,
    /// The protocol's own claim: `source`, `role`, `round`, `agent`.
    pub claim: Value,
    /// `review`, `build`.
    pub origin: &'a str,
    /// `reviewer` or `checker` with its instance (`review:<repo>#<pr>/r<round>/<name>`,
    /// `…/check`), or Build's (`build:<docket>/<role>`).
    pub role: crate::execution::spec::RoleSpec,
    /// The agent session the pane was opened to resume, when it was: the
    /// binding's own, so the agent's `SessionStart` for it keeps the run (A29).
    pub agent_session: Option<&'a str>,
}

/// Review's and Build's one claim of a pane they opened, with its attached
/// run (origin `review` or `build`, born Running, `activation:
/// not_required`) and the run's fields on the claim, in one commit
/// (A32). A run that held the role instance gives it up there (`holds_role
/// = 0`), and ends when the tracker lets its pane go. An app runs don't know
/// or a shared docket keeps the claim alone, as M0 writes it. Track the pane
/// first (`adopt`).
pub fn claim_opened(core: &mut Core, o: Opened<'_>) -> Result<Option<agent_tx::Attached>> {
    let app = cs::parse::<crate::execution::spec::AgentApp>(&o.agent.app).ok();
    let rex = crate::runtime::of(&o.created.block_id) == crate::runtime::Kind::Rex;
    let (Some(app), true, false) = (app, rex, shared(core, o.docket)) else {
        core.append(o.docket, "claim", &Who::Hub, None, o.claim)?;
        return Ok(None);
    };
    let principal = format!("controller:{}", o.origin);
    let instance = rex_instance(&o.created.block_id);
    let x = agent_tx::Attach {
        docket: o.docket,
        origin: o.origin,
        principal: &principal,
        role: o.role,
        app,
        cwd: o.cwd,
        instance: &instance,
        session: &o.created.session_id,
        window: o.created.window_id.as_deref(),
        block: &o.created.block_id,
        label: &o.agent.pane,
        agent_session: o.agent_session,
    };
    let (attached, _) = core.commit(&[Who::Hub], |tx, s| {
        let attached = agent_tx::attach(tx, s, &x)?;
        let mut data = o.claim;
        if let (Some(a), Some(d)) = (&attached, data.as_object_mut())
            && let Some(f) = a.fields.as_object()
        {
            d.extend(f.clone());
        }
        let claim = s.sign(tx, o.docket, "claim", &Who::Hub, None, data, Vec::new())?;
        tx.append_staged(&claim)?;
        Ok(attached)
    })?;
    if let Some(a) = &attached {
        say!("runs: {} ({}) is {}", o.created.block_id, o.agent.pane, a.run.alias());
    }
    Ok(attached)
}

/// A role for an attached run: its kind, its exclusion key, and
/// what the claim says.
fn role_spec(kind: crate::execution::spec::RoleKind, instance: Option<String>, label: Option<String>) -> crate::execution::spec::RoleSpec {
    crate::execution::spec::RoleSpec { kind, instance, label, round: None }
}

/// What an attached run (A32) records of a pane that's already there: a
/// Rex pane on this Mac's Rex or a Rex host, running an agent app runs know.
/// None for another app: the pane is tracked as M0 tracks it, with no run.
pub(crate) fn attach_of<'a>(
    p: &'a Pane,
    docket: &'a str,
    origin: &'a str,
    principal: &'a str,
    role: crate::execution::spec::RoleSpec,
    agent_session: Option<&'a str>,
) -> Option<Attaching<'a>> {
    if p.runtime != crate::runtime::Kind::Rex {
        return None;
    }
    let app: crate::execution::spec::AgentApp = cs::parse(p.app()?).ok()?;
    let cwd = p.cwd.clone().unwrap_or_default();
    Some(Attaching { docket, origin, principal, role, app, cwd, instance: rex_instance(&p.block_id), session: p.session_id.clone(), window: p.window_id.clone(), p, agent_session })
}

/// An attached run's pane, owned, for `agent_tx::Attach` to borrow.
pub(crate) struct Attaching<'a> {
    docket: &'a str,
    origin: &'a str,
    principal: &'a str,
    role: crate::execution::spec::RoleSpec,
    app: crate::execution::spec::AgentApp,
    cwd: String,
    instance: String,
    session: String,
    window: Option<String>,
    p: &'a Pane,
    agent_session: Option<&'a str>,
}

impl Attaching<'_> {
    pub(crate) fn as_attach(&self) -> agent_tx::Attach<'_> {
        agent_tx::Attach {
            docket: self.docket,
            origin: self.origin,
            principal: self.principal,
            role: self.role.clone(),
            app: self.app,
            cwd: &self.cwd,
            instance: &self.instance,
            session: &self.session,
            window: self.window.as_deref(),
            block: &self.p.block_id,
            label: &self.p.label,
            agent_session: self.agent_session,
        }
    }
}

/// The Rex server a pane is on, as a binding names it (`RuntimeCap::
/// instance`, Rex's `host_id`): this Mac's, as its worker last read it,
/// or the host's (`rex:<h>`) for a pane on a Rex host, or this Mac's
/// (`local`) before the worker has read it.
fn rex_instance(block: &str) -> String {
    let host = crate::runtime::host_id(block);
    if host != "local" {
        return host;
    }
    crate::worker::installed().map(|w| w.rex.ids().instance).filter(|i| !i.is_empty()).unwrap_or(host)
}

/// The pane leaves its docket, which stays as it is: held by the agents
/// still on it. The pane gets a docket of its own again.
pub fn leave(core: &mut Core, block: &str, reason: Option<&str>) -> Result<Value> {
    if let Some(why) = elsewhere_refusal(core, block) {
        return Err(crate::control::agent_tx::Managed(why).into());
    }
    let t = core.agents.by_block.get(block).cloned().ok_or_else(|| anyhow::anyhow!("this pane isn't on a docket"))?;
    if let Some(p) = protocols(core, &t.docket)? {
        anyhow::bail!("this pane is {p}'s, on {}: {p} ends it", t.docket);
    }
    let reason = reason.map(str::trim).filter(|r| !r.is_empty()).unwrap_or("left");
    // From a run's pane, the attempt ends (`exited`, `left`) in the same
    // commit (A19t), and the pane goes unmanaged with a docket of its own.
    release_why(core, block, reason, ReasonCode::Left, None)?;
    // Its last agent left a docket the hub opened for its pane, with
    // nothing on it since: no prompt, turn, note, intent, link, check or
    // anything kept. It was never work. Any other keeps its status: leaving
    // isn't finishing, and a docket you opened is yours.
    if let Some(st) = core.store.state(&t.docket)?
        && st.agents_on().next().is_none()
        && st.is_open()
        && never_work(core, &st)?
        && !cs::live_runs_on(core.store.conn(), &t.docket, None)?
    {
        core.append(&t.docket, "set", &Who::Hub, None, json!({ "status": "dropped" }))?;
    }
    let p = core.mirror.panes.get(block).cloned();
    let own = match p {
        Some(p) => Some(open_for(core, agent_ref(core, &p), t.session.as_deref(), Some("leave"))?),
        None => None,
    };
    core.live_changed();
    Ok(json!({ "left": t.docket, "docket": own }))
}

/// The docket a resumed session goes back to. A session is its first
/// docket, so a resume goes back there (and not to a docket of its own an
/// older hub gave it by mistake), unless the session moved on purpose since:
/// `wh join` or `wh leave` took it to another docket, and it goes back to
/// the last of those. Never a dropped docket, and not one where another live
/// pane is in that same session (resumed twice at once): that pane keeps it.
fn resumed_docket(core: &Core, block: &str, session: &str) -> Result<Option<crate::record::fold::DocketState>> {
    let n = |id: &str| if core.fleet.owns(id) { crate::fleet::number(id) } else { 0 };
    // States come newest first.
    let states: Vec<_> = core.store.states()?.into_iter().filter(|st| st.status != "dropped").collect();
    let ours = |st: &crate::record::fold::DocketState| st.agents.iter().filter(|a| a.session.as_deref() == Some(session)).cloned().collect::<Vec<_>>();
    let moved = states
        .iter()
        .filter_map(|st| ours(st).into_iter().filter(|a| matches!(a.via.as_deref(), Some("join" | "leave"))).map(|a| a.joined_at).max().map(|t| (t, n(&st.id), st)))
        .max_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)))
        .map(|(_, _, st)| (**st).clone());
    let d = moved.or_else(|| states.iter().rfind(|st| !ours(st).is_empty()).map(|st| (**st).clone()));
    Ok(d.filter(|d| !core.agents.by_block.iter().any(|(b, t)| b != block && t.docket == d.id && t.session.as_deref() == Some(session))))
}

/// The pane `block` as a docket records it.
fn pane_ref(core: &Core, block: &str, app: &str, cwd: Option<&str>) -> AgentRef {
    match core.mirror.panes.get(block).cloned() {
        Some(pane) => AgentRef { app: app.to_string(), ..agent_ref(core, &pane) },
        None => AgentRef { app: app.to_string(), host: "local".into(), block: block.to_string(), cwd: cwd.map(crate::paths::tilde), ..Default::default() },
    }
}

fn claim(core: &mut Core, block: &str, session: &str, source: &str) -> Result<()> {
    claim_in(core, block, session, source, None)
}

/// Claim the session for the pane's docket. `here`: the pane it's in now,
/// when that may not be the pane the docket last had.
fn claim_in(core: &mut Core, block: &str, session: &str, source: &str, here: Option<AgentRef>) -> Result<()> {
    claim_with(core, block, session, source, here, RunClaim::Plain)
}

/// What a session's claim does to the pane's run.
#[derive(Clone, Copy)]
enum RunClaim<'a> {
    /// Nothing: the claim alone, as M0 writes it.
    Plain,
    /// A resume of the binding's own session: the attempt stays, its
    /// binding's generation goes up (A29), and the claim names the run.
    Resume,
    /// Another session in the same pane, which stays on its docket: the
    /// attempt ends first (A19t, `new_session`, its `release` saying
    /// why), then the claim, in one commit.
    Ends(&'a str),
}

fn claim_with(core: &mut Core, block: &str, session: &str, source: &str, here: Option<AgentRef>, run: RunClaim<'_>) -> Result<()> {
    let Some(t) = core.agents.by_block.get(block).cloned() else { return Ok(()) };
    // This pane, as the docket has it, never the docket's other agents.
    let agent = match here {
        Some(a) => a,
        None => core
            .store
            .state(&t.docket)?
            .and_then(|s| s.agents.into_iter().rev().find(|x| x.agent.block == block).map(|x| x.agent))
            .unwrap_or_else(|| pane_ref(core, block, &t.app, None)),
    };
    if shared(core, &t.docket) {
        core.append(&t.docket, "claim", &Who::Hub, None, json!({ "session": session, "source": source, "agent": agent }))?;
    } else {
        if matches!(run, RunClaim::Ends(_)) {
            flush_turn(core, block)?;
        }
        let signer = receipts();
        let end = TrackerEnd { why: ReasonCode::NewSession, receipts: signer.as_ref().map(|s| s as &dyn SignReceipt), no_receipt: false };
        let docket = t.docket.clone();
        let ends = |tx: &mut crate::store::Tx<'_>, s: &mut crate::hub::Signer<'_>| -> Result<()> {
            if let RunClaim::Ends(reason) = run {
                agent_tx::release_only(tx, s, &docket, block, reason, end)?;
            }
            Ok(())
        };
        let both = core.commit(&[Who::Hub], |tx, s| {
            ends(tx, s)?;
            // What waits for the docket (the end just queued behind earlier
            // entries) goes on the record first: the claim never
            // overtakes it.
            crate::control::record_outbox::drain_in(tx, s, &docket)?;
            agent_tx::claim_in(tx, s, &docket, block, session, source, &agent, matches!(run, RunClaim::Resume))
        });
        match both {
            Ok(_) if matches!(run, RunClaim::Ends(_)) => settle_wake(core),
            Ok(_) => {}
            // The docket's pen is away: the attempt's end still commits, its
            // entries waiting for the pen. The claim is refused, as M0's
            // is, and the next session's claims it once the pen is back.
            Err(e) if matches!(run, RunClaim::Ends(_)) && matches!(e.downcast_ref::<crate::hub::Unwritable>(), Some(crate::hub::Unwritable::PenAway { .. })) => {
                core.commit(&[Who::Hub], |tx, s| ends(tx, s))?;
                settle_wake(core);
                return Err(e);
            }
            Err(e) => return Err(e),
        }
    }
    if let Some(tt) = core.agents.by_block.get_mut(block) {
        tt.session = Some(session.to_string());
    }
    Ok(())
}

/// One call from an agent's hook: `event` is the agent's name for it.
pub fn hook(core: &mut Core, event: &str, app: &str, block: &str, p: &Value) -> Result<Value> {
    // First: a pane this Mac's worker holds for another control
    // plane is never a docket's here. The hook route hands it to the
    // worker (`worker::Worker::remote_hook`) before it takes this lock;
    // here, nothing is written for it.
    if let Some(h) = served_elsewhere(core, block) {
        return Ok(json!({ "worker": true, "control": h.control, "run": h.attempt.run, "attempt": h.attempt.n }));
    }
    if crate::memory::is_subagent_hook(p) {
        return Ok(json!({}));
    }
    let session =
        p["session_id"].as_str().or_else(|| p["thread_id"].as_str()).or_else(|| p["thread-id"].as_str()).or_else(|| p["conversationId"].as_str()).filter(|s| !s.is_empty());
    let cwd = crate::memory::hook_cwd(p);
    // Antigravity doesn't say it resumed (`agy --conversation`, `-c`): a
    // conversation another docket has, seen in this pane for the first
    // time, is one resumed here. Its first hook may be the prompt's.
    let agy_resumed = app == "agy"
        && session.is_some_and(|s| core.agents.by_block.get(block).is_none_or(|t| t.session.as_deref() != Some(s)))
        && resumed_docket(core, block, session.unwrap_or_default())?.is_some();
    if agy_resumed && event != "SessionStart" {
        hook(core, "SessionStart", app, block, p)?;
    }
    let source = p["source"].as_str().unwrap_or(if agy_resumed { "resume" } else { "startup" });
    // A resumed session goes back to the docket it was on, in whichever
    // pane it's resumed (claude --resume in a new one, after the old closed).
    let resumed = match (event, source, session) {
        ("SessionStart", "resume", Some(s)) => resumed_docket(core, block, s)?,
        _ => None,
    };

    if !core.agents.by_block.contains_key(block) {
        let a = pane_ref(core, block, app, cwd);
        // A pane bound to a run is on its run's docket, never one of its
        // own. One whose wrapper isn't activated yet is the
        // run's admission's to track: nothing is written for it before.
        if let Some((b, run, at)) = binding_of(core, block) {
            // A remote attempt's hooks reach its worker: never this tracker.
            if b.state == crate::execution::binding::BindingState::Pending || !at.kind.tracker_owned() {
                return Ok(json!({ "docket": run.docket }));
            }
            adopt(core, &run.docket, &a, None);
        } else {
            match &resumed {
                Some(d) => adopt(core, &d.id, &a, None),
                None => {
                    open_for(core, a, session, Some(source))?;
                }
            }
        }
    }

    match event {
        "SessionStart" => {
            // A new, resumed or cleared session hasn't ended a turn yet.
            if let Some(t) = core.agents.by_block.get_mut(block) {
                t.turn_ended = None;
            }
            let Some(s) = session else { return Ok(json!({})) };
            let t = core.agents.by_block[block].clone();
            // The pane's run, when the tracker owns its end: a resume
            // of its binding's own session keeps it (A29); `/clear`, a fork
            // or another session ends it (A19t, `new_session`).
            let run = run_here(core, block, &t.docket);
            // The binding's own session: the one it was made with (a
            // Review's or a Build's resume), else the pane's. A binding with
            // none yet takes the first it's given as its own (A29), never as
            // another's: a run opened to resume a session isn't ended by it.
            let own = run.as_ref().map(|(b, ..)| b.agent_session.clone().or_else(|| t.session.clone()));
            let its_own = matches!(&own, Some(None)) || matches!(&own, Some(Some(o)) if o == s);
            if let Some(d) = resumed {
                if d.id != t.docket {
                    // A docket opened for the pane, with nothing on it yet,
                    // was never work: it's dropped, not done.
                    let fresh = core.store.state(&t.docket)?.is_some_and(|st| st.prompts == 0 && st.turns == 0);
                    release_why(core, block, "resumed another session", ReasonCode::NewSession, Some(if fresh { "dropped" } else { "done" }))?;
                    core.agents.by_block.insert(block.to_string(), Tracked { docket: d.id.clone(), session: None, ..t.clone() });
                }
                if !d.is_open() {
                    core.append(&d.id, "set", &Who::Hub, None, json!({ "status": "in_progress" }))?;
                }
                let here = Some(pane_ref(core, block, app, cwd));
                match (&run, d.id == t.docket) {
                    (Some(_), true) if its_own => claim_with(core, block, s, source, here, RunClaim::Resume)?,
                    (Some(_), true) => claim_with(core, block, s, source, here, RunClaim::Ends("resumed another session"))?,
                    _ if d.id != t.docket || t.session.as_deref() != Some(s) => claim_in(core, block, s, source, here)?,
                    _ => {}
                }
                core.live_changed();
                return Ok(json!({ "docket": d.id }));
            }
            match t.session.as_deref() {
                None => claim(core, block, s, source)?,
                Some(cur) if cur == s => {}
                Some(_) => {
                    if let Some(t) = core.agents.by_block.get_mut(block) {
                        t.pending_prompts.clear();
                    }
                    let fresh = core.store.state(&t.docket)?.is_some_and(|st| st.prompts == 0 && st.turns == 0);
                    if fresh && run.is_some() {
                        // A `/clear` on a fresh docket re-claims it, and its
                        // run's attempt ends.
                        let why = format!("new session ({source})");
                        claim_with(core, block, s, source, None, RunClaim::Ends(&why))?;
                    } else if fresh {
                        claim(core, block, s, source)?;
                    } else {
                        release(core, block, &format!("new session ({source})"))?;
                        let a = pane_ref(core, block, app, cwd);
                        open_for(core, a, Some(s), Some(source))?;
                    }
                }
            }
        }
        "UserPromptSubmit" | "PreInvocation" => {
            // A turn starts, whoever's prompt it is: yours, a message, or the
            // harness's own (a task's notification).
            if let Some(t) = core.agents.by_block.get_mut(block) {
                t.turn_ended = None;
            }
            // Antigravity calls PreInvocation before every model call in a
            // turn, repeating the prompt: only the first (0) is a new one.
            // Reactive wakeups (background task, subagent, timer) also fire
            // with invocationNum 0 while repeating the last user input.
            if crate::memory::skip_pre_invocation(event, p) {
                if crate::memory::is_reactive_wakeup(event, p) {
                    if let Some(s) = session
                        && core.agents.by_block.get(block).is_some_and(|t| t.session.is_none())
                    {
                        claim(core, block, s, "startup")?;
                    }
                    core.live_changed();
                }
                return Ok(json!({ "docket": core.agents.by_block.get(block).map(|t| t.docket.clone()) }));
            }
            let prompt = p["prompt"].as_str().or_else(|| p["lastUserInput"].as_str()).unwrap_or_default().trim();
            if prompt.is_empty() || from_the_harness(prompt) {
                return Ok(json!({}));
            }
            if let Some(s) = session
                && core.agents.by_block[block].session.is_none()
            {
                claim(core, block, s, "startup")?;
            }
            let docket = core.agents.by_block[block].docket.clone();
            // Yours, typed from this Mac's app and on the record already.
            if let Some(t) = core.agents.by_block.get_mut(block)
                && t.consume_pending_prompt(prompt)
            {
                return Ok(json!({ "docket": docket }));
            }
            // A peer can't start one so (`fleet::answer::a_command`).
            if prompt.starts_with("[rex-inbox]") || prompt.starts_with("[wheelhouse]") {
                core.append(&docket, "note", &Who::Hub, Some(prompt.to_string()), json!({ "via": "message", "block": block }))?;
            } else {
                let (data, matched) = from_another_mac(core, block, prompt, session);
                match data {
                    Some(d) => drop(core.append(&docket, "note", &Who::Hub, Some(prompt.to_string()), d)?),
                    None => note_prompt(core, &docket, prompt, session, Some(block), None)?,
                }
                for n in matched {
                    if let Err(e) = crate::fleet::store::typed_matched(core.store.conn(), n) {
                        say!("{docket}: a message from another Mac wasn't marked as reported: {e:#}");
                    }
                }
            }
        }
        "Stop" => {
            if p["stop_hook_active"].as_bool() == Some(true) || p["continuationActive"].as_bool() == Some(true) {
                return Ok(json!({}));
            }
            // Claude Code's Stop is a finished turn; Antigravity's also
            // fires when you cancel or it fails, with no new words.
            if matches!(p["terminationReason"].as_str(), Some("USER_CANCELED" | "ERROR")) {
                return Ok(json!({}));
            }
            // Only the pane's own session's: a `claude -p` or subagent the agent
            // runs inherits its pane, and fires these hooks mid-turn.
            if let Some(t) = core.agents.by_block.get_mut(block) {
                if let (Some(cur), Some(got)) = (t.session.as_deref(), session)
                    && cur != got
                {
                    return Ok(json!({}));
                }
                if session.is_some() && t.session.as_deref() == session {
                    t.turn_ended = Some(crate::time::now_ms());
                    // Any unconsumed pending start/steer prompt was absorbed by
                    // the harness without firing a prompt hook; clear it at turn
                    // end so a future identical user prompt is never swallowed.
                    t.pending_prompts.clear();
                }
            }
            let msg = p["last_assistant_message"]
                .as_str()
                .or_else(|| p["last-assistant-message"].as_str())
                .map(str::to_string)
                .filter(|s| !s.trim().is_empty())
                .or_else(|| p["transcriptPath"].as_str().and_then(agy_last_message));
            if let Some(msg) = msg {
                turn_message(core, block, &msg)?;
            }
        }
        _ => {}
    }
    core.live_changed();
    Ok(json!({ "docket": core.agents.by_block.get(block).map(|t| t.docket.clone()) }))
}

/// The last assistant response text in an Antigravity CLI `transcript.jsonl`.
fn agy_last_message(path: &str) -> Option<String> {
    use std::io::BufRead;
    let f = std::fs::File::open(path).ok()?;
    let mut last = None;
    for line in std::io::BufReader::new(f).lines().map_while(Result::ok) {
        if !line.contains("\"PLANNER_RESPONSE\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        if v["type"] != "PLANNER_RESPONSE" {
            continue;
        }
        if let Some(text) = v["response"].as_str().or_else(|| v["content"].as_str()).filter(|s| !s.trim().is_empty()) {
            last = Some(text.to_string());
        }
    }
    last
}

/// Text Claude Code hands its agent as a prompt that nobody typed: a
/// background subagent's result, or a task's notification.
pub fn from_the_harness(prompt: &str) -> bool {
    ["<agent-message", "<task-notification", "<system-reminder", "<teammate-message", "<local-command-stdout", "<local-command-caveat"].iter().any(|p| prompt.starts_with(p))
}

/// A prompt you gave an agent: a note on its docket, and the docket's title
/// if it has none of its own yet. `from` says where you typed it, when that
/// wasn't the pane (`wheelhouse`). `block`: the agent's pane, on a docket
/// with several.
pub fn note_prompt(core: &mut Core, docket: &str, prompt: &str, session: Option<&str>, block: Option<&str>, from: Option<&str>) -> Result<()> {
    core.append(docket, "note", &Who::Owner, Some(prompt.to_string()), json!({ "via": "prompt", "session": session, "block": block, "from": from }))?;
    let untitled = core.store.state(docket)?.is_some_and(|st| st.title_source == "pane");
    if untitled && let Some(title) = title_from(prompt) {
        core.append(docket, "set", &Who::Hub, None, json!({ "title": title, "title_source": "prompt" }))?;
    }
    Ok(())
}

/// A prompt a peer's hub typed into one of this Mac's agents
/// (`fleet.answer`): on the record by this hub, naming the Mac it came
/// from, never as you.
/// Whose a prompt the pane's agent reports is, when another Mac's hub
/// typed into the pane lately: the record's data for the hub's note of it,
/// and the messages it was or held, or `None` when it's yours. Time alone
/// decides what's lately ([`crate::fleet::store::TYPED_FOR_MS`]), and any
/// doubt goes to the other Mac: the same words again, or a prompt holding
/// one's lines, are marked `from: unsure`, never yours and never dropped.
/// The store failing doesn't fail the prompt: it's logged, and the prompt
/// is yours as it would be with no other Mac.
fn from_another_mac(core: &Core, block: &str, prompt: &str, session: Option<&str>) -> (Option<Value>, Vec<i64>) {
    let lately = match crate::fleet::store::typed_lately(core.store.conn(), block, crate::fleet::link::now_ms()) {
        Ok(v) => v,
        Err(e) => {
            say!("{block}: messages from another Mac couldn't be read: {e:#}");
            return (None, Vec::new());
        }
    };
    let mut data = json!({ "via": "prompt", "session": session, "block": block });
    if let Some(t) = lately.iter().find(|t| t.matched == 0 && t.text.trim() == prompt) {
        // The message, as the agent took it: the hub's own note of its
        // sending is the other entry.
        if let (Some(o), Some(v)) = (data.as_object_mut(), t.via.as_object()) {
            o.extend(v.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        data["delivered"] = json!(true);
        data["sent"] = t.note.as_deref().map_or(Value::Null, |n| json!(n));
        return (Some(data), vec![t.n]);
    }
    let held: Vec<&crate::fleet::store::Typed> = lately.iter().filter(|t| t.text.trim() == prompt || holds(prompt, &t.text)).collect();
    if held.is_empty() {
        return (None, Vec::new());
    }
    let mut nodes: Vec<&Value> = held.iter().map(|t| &t.via["node"]).collect();
    nodes.dedup();
    data["from"] = json!("unsure");
    data["nodes"] = json!(nodes);
    data["sent"] = json!(held.iter().filter_map(|t| t.note.as_deref()).collect::<Vec<_>>());
    data["why"] = json!("it is, or holds, a message another Mac typed in lately");
    (Some(data), held.iter().map(|t| t.n).collect())
}

#[allow(clippy::too_many_arguments)]
pub fn note_prompt_via(
    core: &mut Core,
    docket: &str,
    prompt: &str,
    session: Option<&str>,
    block: &str,
    via: &crate::fleet::answer::Via,
    steer: bool,
    maybe: bool,
) -> Result<String> {
    let mut data = json!({ "via": "prompt", "session": session, "block": block, "steer": steer });
    if maybe {
        data["maybe"] = json!(true);
    }
    via.mark(&mut data);
    let id = core.append(docket, "note", &Who::Hub, Some(prompt.to_string()), data)?.id;
    if maybe {
        return Ok(id);
    }
    // The message is on the record: a title that can't be written now
    // isn't a failure of it (the next prompt titles the docket).
    let untitled = core.store.state(docket).ok().flatten().is_some_and(|st| st.title_source == "pane");
    if untitled
        && let Some(title) = title_from(prompt)
        && let Err(e) = core.append(docket, "set", &Who::Hub, None, json!({ "title": title, "title_source": "prompt" }))
    {
        say!("{docket}: a title from another Mac's message wasn't written: {e:#}");
    }
    Ok(id)
}

/// Whether Wheelhouse may type a message into this pane now, and if not, why.
/// Only an agent, and only between turns: never a shell (the text would run
/// as a command), never mid-turn, and never over a prompt it's waiting on.
pub fn can_send(p: &Pane) -> std::result::Result<(), String> {
    let app = app_name(p.app().unwrap_or("agent")).to_string();
    let rt = p.runtime.title();
    if !p.is_agent() {
        return Err("That pane isn't running an agent, so Wheelhouse won't type into it.".into());
    }
    match p.root().map(|r| r.state.as_str()) {
        Some("idle" | "done") => Ok(()),
        Some("working") => Err(format!("{app} is working. Send it when the turn ends.")),
        Some("blocked") => Err(format!("{app} is waiting on a prompt in its pane. Answer that in {rt} first.")),
        Some("error") => Err(format!("{app} stopped with an error. Look at its pane in {rt}.")),
        _ => Err(format!("{app} hasn't said it's ready yet.")),
    }
}

/// A docket title from a prompt: its first real line, cut at a word.
pub fn title_from(prompt: &str) -> Option<String> {
    if prompt.starts_with('/') {
        return None;
    }
    let line = prompt.lines().map(str::trim).find(|l| !l.is_empty())?;
    let line = line.trim_start_matches('#').trim();
    if line.chars().count() <= TITLE_CHARS {
        return Some(line.to_string());
    }
    let cut: String = line.chars().take(TITLE_CHARS).collect();
    let cut = match cut.rfind(' ') {
        Some(i) if i > TITLE_CHARS / 2 => &cut[..i],
        _ => cut.as_str(),
    };
    Some(format!("{}…", cut.trim_end_matches([' ', ',', ';', ':', '.', '-'])))
}

/// A one-paragraph form of an agent's last message (from rex-inbox).
pub fn summarize(text: &str) -> Option<String> {
    const CHARS: usize = 300;
    let mut parts: Vec<String> = Vec::new();
    let mut fenced = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with("```") || line.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced || line.is_empty() || line.starts_with('|') || line.starts_with("---") {
            continue;
        }
        let line = line.trim_start_matches('#').trim_start_matches('>').trim_start();
        let line = ["- [ ] ", "- [x] ", "- ", "* ", "+ ", "• "].iter().find_map(|b| line.strip_prefix(b)).unwrap_or(line);
        let line: String = line.replace("**", "").replace("__", "").replace('`', "");
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() {
            continue;
        }
        parts.push(line);
    }
    let mut out = String::new();
    for p in parts {
        if !out.is_empty() {
            out.push_str(if out.ends_with(['.', '!', '?', ':', ';', ',']) { " " } else { ". " });
        }
        out.push_str(&p);
        if out.chars().count() > CHARS {
            break;
        }
    }
    if out.is_empty() {
        return None;
    }
    if out.chars().count() > CHARS {
        let cut: String = out.chars().take(CHARS).collect();
        let cut = match cut.rfind(' ') {
            Some(i) if i > CHARS / 2 => &cut[..i],
            _ => cut.as_str(),
        };
        out = format!("{}…", cut.trim_end_matches([' ', ',', ';', ':', '.', '-']));
    }
    Some(out)
}

// ---- views ----

/// What an agent is doing now, from its runtime. Not part of the record.
#[derive(Debug, Clone, Serialize)]
pub struct Live {
    pub block: String,
    /// The runtime the pane is in: `rex`.
    pub runtime: crate::runtime::Kind,
    /// The machine it runs on (a Rex host), none for this Mac.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// The record that the state comes from, for answering its prompt.
    pub record: Option<String>,
    /// Whether Wheelhouse can answer this prompt with a key.
    pub answerable: bool,
    /// Whether it can be answered where it's shown cut short (a banner, a
    /// menu): `approve::short`.
    pub short: bool,
    /// Whether it's a question picker Wheelhouse reads and answers
    /// (`crate::picker`): the apps ask the hub for it.
    pub pickable: bool,
    /// Whether it takes a message mid-turn (steering): Claude Code, Codex,
    /// Antigravity.
    pub steer: bool,
    /// True when the pane's runtime (or Rex host) is currently disconnected,
    /// or the last read of the pane, its session or its server's session
    /// list failed: the mirrored status may be out of date.
    pub stale: bool,
    pub app: String,
    pub state: String,
    pub kind: Option<String>,
    pub msg: Option<String>,
    pub since: Option<String>,
    pub rex_session: String,
    pub pane: String,
    pub cwd: Option<String>,
    /// Another Mac's agent, as that Mac last said it: the Mac isn't
    /// reached now (asleep or away), so nothing of it can be pressed here.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub away: bool,
    /// Another Mac's prompt that can be answered only there: the Mac to
    /// answer it on (one with no words to check from here, or cut short).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_on: Option<String>,
}

pub fn live(core: &Core, block: &str) -> Option<Live> {
    let p = core.mirror.panes.get(block)?;
    let h = p.headline();
    // Answerable from Wheelhouse only when the prompt's text is what it
    // shows; `short` also from a banner or a menu, which cut it.
    let answerable = h.is_some_and(|r| r.state == "blocked" && r.kind.as_deref() == Some("permission") && crate::approve::plain(r.msg.as_deref()))
        && p.app().is_some_and(crate::approve::answers);
    let short = answerable && h.is_some_and(|r| crate::approve::short(r.msg.as_deref()));
    let pickable = h.is_some_and(|r| r.state == "blocked" && r.kind.as_deref() == Some("question")) && p.app().is_some_and(crate::picker::answers);
    Some(Live {
        block: block.to_string(),
        runtime: p.runtime,
        host: p.host.clone(),
        record: h.map(|r| r.id.clone()),
        answerable,
        short,
        pickable,
        steer: p.app().is_some_and(crate::runtime::steers),
        stale: !core.mirror.current(block),
        app: p.app().unwrap_or("agent").to_string(),
        state: h.map_or("starting".into(), |r| r.state.clone()),
        kind: h.and_then(|r| r.kind.clone()),
        msg: h.and_then(|r| r.msg.clone().or_else(|| r.title.clone())),
        since: h.and_then(|r| r.updated_at.clone()),
        rex_session: core.mirror.session_label(&p.session_id).to_string(),
        pane: p.label.clone(),
        // A folder on another machine isn't under this Mac's home.
        cwd: p.cwd.as_deref().map(|c| if p.host.is_some() { c.to_string() } else { crate::paths::tilde(c) }),
        away: false,
        answer_on: None,
    })
}

/// Of a docket's agents live now, the one the apps put first: the one that
/// needs you (blocked, then failed), then one at work, then the most
/// recently active. None when no agent of it is live.
pub fn lead(core: &Core, st: &crate::record::fold::DocketState) -> Option<String> {
    let rank = |l: &Live| match l.state.as_str() {
        "blocked" => 0,
        "error" => 1,
        "working" => 2,
        _ => 3,
    };
    st.agents_on()
        .filter(|a| docket_of(core, &a.agent.block).as_deref() == Some(st.id.as_str()))
        .filter_map(|a| Some((a, live(core, &a.agent.block)?)))
        // The lowest rank; among equals, the most recently active.
        .min_by(|(a, la), (b, lb)| rank(la).cmp(&rank(lb)).then(b.active_at.cmp(&a.active_at)))
        .map(|(a, _)| a.agent.block.clone())
}

/// The pane to act on for a docket: `want`, when it's one of the docket's
/// own, or else its lead.
///
/// A pane of the docket's that no docket tracks any more (its agent exited
/// and left a shell, or the hub hasn't found it yet) still counts, while
/// it's open: you can still read what a crashed agent last said. One that
/// moved to another docket doesn't.
pub fn pane_on(core: &Core, st: &crate::record::fold::DocketState, want: Option<&str>) -> std::result::Result<String, String> {
    // Another Mac's docket: its panes are that Mac's, and only its hub
    // answers their prompts or types into them.
    if let Some(home) = core.pen_away(&st.id) {
        return Err(peer_refusal(core, &home, &st.id));
    }
    // A pane the worker holds for another control plane is never one to
    // answer, pick in or type into from here.
    let ours = |b: &str| match docket_of(core, b) {
        Some(d) => d == st.id,
        None => core.mirror.panes.contains_key(b) && st.agents.iter().any(|a| a.agent.block == b) && served_elsewhere(core, b).is_none(),
    };
    if let Some(why) = want.and_then(|w| elsewhere_refusal(core, w)) {
        return Err(why);
    }
    match want.filter(|w| !w.is_empty()) {
        Some(w) if ours(w) => Ok(w.to_string()),
        Some(w) => Err(format!("{w} isn't an agent on {}", st.id)),
        None => lead(core, st).or_else(|| st.agent.as_ref().map(|a| a.block.clone()).filter(|b| ours(b))).ok_or_else(|| format!("{} has no pane open", st.id)),
    }
}

/// Why a pane of another Mac's docket isn't acted on from here: its hub
/// doesn't take answers from this Mac (and how it could), or this isn't one
/// it takes (`crate::fleet::answer::ACTIONS`).
pub fn peer_refusal(core: &Core, home: &str, docket: &str) -> String {
    let url = crate::fleet::store::peers(core.store.conn()).unwrap_or_default().into_iter().find(|p| p.node == home).map(|p| p.url);
    let at = url.filter(|u| u.starts_with("https://") && !u.chars().any(char::is_control)).map(|u| format!(", {u}")).unwrap_or_default();
    let name = crate::fleet::link::peer_name(core, home);
    if crate::fleet::answer::takes_answers(core, home) {
        return format!(
            "{docket} is {name}'s: from this Mac, its agents take Approve, Deny, a question's answers and messages; for anything else, use {name}'s Wheelhouse app{at}"
        );
    }
    // The setting takes node ids: this Mac's, as it's written there.
    let me = core.fleet.node().unwrap_or("this Mac");
    format!(
        "{docket} is {name}'s: its agents run there, so its prompts are answered and its panes typed into from {name}'s Wheelhouse app{at}, not this Mac's. To answer them here too, add {me} to fleet.answer in {name}'s settings"
    )
}

/// The docket a pane is on, if any: never one of this hub's for a pane
/// the worker holds for another control plane.
pub fn docket_of(core: &Core, block: &str) -> Option<String> {
    if served_elsewhere(core, block).is_some() {
        return None;
    }
    core.agents.by_block.get(block).map(|t| t.docket.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::test_core;
    use crate::mirror::Record;

    fn agent_pane(core: &mut Core, block: &str, state: Option<&str>) {
        let fg = json!({ "foreground": { "name": "claude", "cwd": "/Users/you/git/api" } });
        let recs = state.map(|s| vec![Record { state: s.into(), app: Some("claude-code".into()), ..Default::default() }]).unwrap_or_default();
        core.mirror.apply_pane_status("s1", block, recs, Some(&fg), None);
    }

    fn entries(core: &Core, docket: &str) -> Vec<String> {
        core.store.entries(docket).unwrap().iter().map(|s| s.entry().unwrap().kind).collect()
    }

    #[test]
    fn every_agent_gets_a_docket_named_by_its_first_prompt() {
        let mut core = test_core();
        agent_pane(&mut core, "b1", Some("idle"));
        reconcile(&mut core, ["b1".to_string()]);
        let d = docket_of(&core, "b1").expect("a docket");
        let st = core.store.state(&d).unwrap().unwrap();
        assert_eq!(st.protocol, "agent");
        assert_eq!(st.title_source, "pane");
        assert_eq!(st.title, "Claude Code in git/api");

        hook(&mut core, "SessionStart", "claude-code", "b1", &json!({ "session_id": "s-1", "source": "startup" })).unwrap();
        hook(&mut core, "UserPromptSubmit", "claude-code", "b1", &json!({ "session_id": "s-1", "prompt": "Fix the flaky retry test\nIt fails on CI." })).unwrap();
        hook(&mut core, "UserPromptSubmit", "claude-code", "b1", &json!({ "session_id": "s-1", "prompt": "Also run lint" })).unwrap();
        let st = core.store.state(&d).unwrap().unwrap();
        assert_eq!(st.title, "Fix the flaky retry test");
        assert_eq!(st.session.as_deref(), Some("s-1"));
        assert_eq!(st.prompts, 2);
        assert_eq!(entries(&core, &d), ["open", "claim", "note", "set", "note"]);
        assert!(core.verify(&d).unwrap().ok);
    }

    /// A prompt the agent reports is always on the record. One in the words
    /// another Mac's hub typed in lately is the hub's (delivered, pointing at
    /// the hub's note of its sending), the same words again or a prompt
    /// holding them are the hub's as unsure, and none is ever written as yours.
    #[test]
    fn another_macs_message_is_never_written_as_yours() {
        let mut core = test_core();
        agent_pane(&mut core, "b1", Some("idle"));
        reconcile(&mut core, ["b1".to_string()]);
        hook(&mut core, "SessionStart", "claude-code", "b1", &json!({ "session_id": "s-1", "source": "startup" })).unwrap();
        // On the docket the pane is on now: tracked again, it may be another.
        let notes = |core: &Core| -> Vec<(String, String, Value)> {
            core.store
                .entries(&docket_of(core, "b1").unwrap())
                .unwrap()
                .iter()
                .filter_map(|s| s.entry().ok())
                .filter(|e| e.kind == "note")
                .map(|e| (e.actor.typ, e.body.unwrap_or_default(), e.data))
                .collect()
        };
        let last = |core: &Core| {
            let (who, body, d) = notes(core).pop().unwrap();
            (who, body, d["from"].as_str().unwrap_or("").to_string())
        };
        let typed = |core: &mut Core, text: &str, note: Option<&str>| {
            let via = json!({ "from": "fleet", "node": "mbp", "sent_by": { "type": "person" }, "steer": false });
            let n = crate::fleet::store::typed_put(core.store.conn(), "b1", text, &via, crate::fleet::link::now_ms()).unwrap().unwrap();
            if let Some(id) = note {
                crate::fleet::store::typed_noted(core.store.conn(), n, id).unwrap();
            }
        };
        let say_in = |core: &mut Core, s: &str, prompt: &str| hook(core, "UserPromptSubmit", "claude-code", "b1", &json!({ "session_id": s, "prompt": prompt })).unwrap();
        let say = |core: &mut Core, prompt: &str| say_in(core, "s-1", prompt);
        let hub = |body: &str, from: &str| ("hub".to_string(), body.to_string(), from.to_string());
        let you = |body: &str| ("person".to_string(), body.to_string(), String::new());
        // Its report: on the record again, by the hub, as delivered from mbp,
        // pointing at the note of its sending.
        typed(&mut core, "Run lint too", Some("sha256:sent"));
        say(&mut core, "Run lint too");
        let (_, _, d) = notes(&core).pop().unwrap();
        assert_eq!((d["from"].as_str(), d["node"].as_str(), d["delivered"].as_bool(), d["sent"].as_str()), (Some("fleet"), Some("mbp"), Some(true), Some("sha256:sent")));
        // The same words again, within the window: yours, or the agent taking
        // it again. Never dropped, never yours: the hub's, unsure.
        say(&mut core, "Run lint too");
        assert_eq!(last(&core), hub("Run lint too", "unsure"));
        // Yours from this Mac's app, already on the record: not written twice.
        core.agents.by_block.get_mut("b1").unwrap().push_pending_prompt("Yours");
        let before = notes(&core).len();
        say(&mut core, "Yours");
        assert_eq!(notes(&core).len(), before);
        // Joined with another by the harness: the hub's, unsure.
        typed(&mut core, "go on", None);
        say(&mut core, "first\ngo on");
        assert_eq!(last(&core), hub("first\ngo on", "unsure"));
        // A short one isn't found inside your words.
        typed(&mut core, "ok", None);
        say(&mut core, "look at the book");
        assert_eq!(last(&core), you("look at the book"));
        // No turn, session or restart lets one go: the pane tracked again, a
        // session starting in it, a prompt from a session this hub hasn't
        // caught up with, turns ending in between.
        hook(&mut core, "Stop", "claude-code", "b1", &json!({ "session_id": "s-1", "last_assistant_message": "done" })).unwrap();
        core.agents.by_block.remove("b1");
        reconcile(&mut core, ["b1".to_string()]);
        hook(&mut core, "SessionStart", "claude-code", "b1", &json!({ "session_id": "s-3", "source": "clear" })).unwrap();
        hook(&mut core, "Stop", "claude-code", "b1", &json!({ "session_id": "s-3", "last_assistant_message": "done" })).unwrap();
        say_in(&mut core, "s-9", "ok");
        assert_eq!(last(&core).2, "fleet");
        // Typed in, but its hub never wrote it (it failed after the text
        // went in): the report is still the other Mac's.
        typed(&mut core, "Deploy it", None);
        say(&mut core, "Deploy it");
        let (who, _, d) = notes(&core).pop().unwrap();
        assert_eq!((who.as_str(), d["from"].as_str(), d["sent"].is_null()), ("hub", Some("fleet"), true));
        // After the window: yours.
        core.store.conn().execute("UPDATE fleet_typed SET at = at - ?1", [crate::fleet::store::TYPED_FOR_MS + 1]).unwrap();
        say(&mut core, "Deploy it");
        assert_eq!(last(&core), you("Deploy it"));
        // The store failing: a prompt and a turn's end of this Mac's own
        // agent are still on the record.
        core.store.conn().execute_batch("DROP TABLE fleet_typed").unwrap();
        say(&mut core, "still mine");
        assert_eq!(last(&core), you("still mine"));
        hook(&mut core, "Stop", "claude-code", "b1", &json!({ "session_id": "s-3", "last_assistant_message": "the turn's words" })).unwrap();
        assert_eq!(core.agents.turns["b1"].message.as_deref(), Some("the turn's words"));
    }

    #[test]
    fn a_prompt_holds_a_message_by_whole_lines() {
        assert!(holds("Run lint\nand tests", "Run lint"));
        assert!(holds("first\n  Run lint  \nlast", "Run lint"), "a harness's indent");
        assert!(holds("a\nb\nc", "b\nc"));
        assert!(!holds("Run linters", "Run lint"));
        assert!(!holds("ok then", "ok"));
        assert!(!holds("anything", "  "));
    }

    #[test]
    fn agents_in_rex_are_tracked_and_grace_holds_when_rex_is_lost() {
        let mut core = test_core();
        agent_pane(&mut core, "block:1", Some("idle"));
        let fg = json!({ "foreground": { "name": "claude", "cwd": "/Users/you/git/web" } });
        let rec = vec![Record { state: "blocked".into(), kind: Some("permission".into()), app: Some("claude-code".into()), ..Default::default() }];
        core.mirror.apply_pane_status("session:wheelhouse", "block:2", rec, Some(&fg), None);
        reconcile(&mut core, ["block:1".to_string(), "block:2".to_string()]);
        let d1 = docket_of(&core, "block:1").expect("first agent has a docket");
        let d2 = docket_of(&core, "block:2").expect("second agent has a docket");
        assert_ne!(d1, d2);
        let l = live(&core, "block:2").unwrap();
        assert_eq!(l.runtime, crate::runtime::Kind::Rex);
        assert!(l.answerable);
        assert_eq!(can_send(&core.mirror.panes["block:2"]).unwrap_err(), "Claude Code is waiting on a prompt in its pane. Answer that in Rex first.");

        // Snapshot no longer has block:2: its agent is shown gone.
        core.mirror.set_link(crate::runtime::Kind::Rex, true, None, true);
        let changed = core.mirror.replace_on(crate::runtime::Kind::Rex, None, crate::mirror::Mirror::default());
        reconcile(&mut core, changed);
        assert!(core.agents.by_block["block:2"].missing.as_ref().is_some_and(|g| g.since.is_some()));
        // Rex lost: the grace holds.
        core.mirror.set_link(crate::runtime::Kind::Rex, false, None, true);
        tick(&mut core);
        assert!(core.agents.by_block["block:2"].missing.as_ref().is_some_and(|g| g.since.is_none()));
    }

    #[test]
    fn a_turn_takes_the_hooks_message_and_the_status() {
        let mut core = test_core();
        agent_pane(&mut core, "b1", Some("working"));
        reconcile(&mut core, ["b1".to_string()]);
        let d = docket_of(&core, "b1").unwrap();
        hook(&mut core, "Stop", "claude-code", "b1", &json!({ "last_assistant_message": "Fixed it. **Tests pass.**" })).unwrap();
        agent_pane(&mut core, "b1", Some("done"));
        reconcile(&mut core, ["b1".to_string()]);
        let st = core.store.state(&d).unwrap().unwrap();
        assert_eq!(st.turns, 1, "one turn, not two");
        assert_eq!(st.last_turn.as_deref(), Some("Fixed it. **Tests pass.**"));
        let turn = core.store.entries(&d).unwrap().last().unwrap().entry().unwrap();
        assert_eq!(turn.data["state"], "done");
        assert_eq!(turn.data["summary"], "Fixed it. Tests pass.");
    }

    #[test]
    fn a_reply_to_what_you_sent_from_the_app_is_pushed_and_no_other() {
        let mut core = test_core();
        let mut rx = core.events.subscribe();
        agent_pane(&mut core, "b1", Some("working"));
        reconcile(&mut core, ["b1".to_string()]);
        let d = docket_of(&core, "b1").unwrap();
        let turns = |rx: &mut tokio::sync::broadcast::Receiver<Value>| std::iter::from_fn(|| rx.try_recv().ok()).filter(|e| e["type"] == "turn").collect::<Vec<_>>();
        // A turn you started at the terminal: no push.
        hook(&mut core, "Stop", "claude-code", "b1", &json!({ "last_assistant_message": "Done at the desk." })).unwrap();
        agent_pane(&mut core, "b1", Some("done"));
        reconcile(&mut core, ["b1".to_string()]);
        assert!(turns(&mut rx).is_empty());
        // You sent it something from the app: its reply comes to you, once.
        core.agents.remote.insert("b1".into());
        agent_pane(&mut core, "b1", Some("working"));
        reconcile(&mut core, ["b1".to_string()]);
        hook(&mut core, "Stop", "claude-code", "b1", &json!({ "last_assistant_message": "**Fixed.** The retry test passes now." })).unwrap();
        agent_pane(&mut core, "b1", Some("done"));
        reconcile(&mut core, ["b1".to_string()]);
        let t = turns(&mut rx);
        assert_eq!(t.len(), 1, "{t:?}");
        assert_eq!(t[0]["docket"], d.as_str());
        assert_eq!(t[0]["text"], "Fixed. The retry test passes now.");
        assert!(core.agents.remote.is_empty());
    }

    #[test]
    fn a_prompt_queued_while_the_agent_works_waits_its_turn() {
        let mut core = test_core();
        let q1 = core.store.queue_prompt("D-1", "b1", "Also run lint").unwrap();
        let q2 = core.store.queue_prompt("D-1", "b1", "Then push").unwrap();
        core.store.queue_prompt("D-2", "b2", "Elsewhere").unwrap();
        let mine: Vec<String> = core.store.queued_prompts(Some("D-1")).unwrap().into_iter().map(|q| q.3).collect();
        assert_eq!(mine, ["Also run lint", "Then push"]);
        assert_eq!(core.store.queued_prompts(None).unwrap().len(), 3);
        assert!(!core.store.set_prompt_status(q1, "D-2", "cancelled").unwrap(), "only its own docket's");
        assert!(core.store.set_prompt_status(q1, "D-1", "sent").unwrap());
        assert!(!core.store.set_prompt_status(q1, "D-1", "cancelled").unwrap(), "already sent: too late to take back");
        assert!(core.store.set_prompt_status(q2, "D-1", "cancelled").unwrap());
        assert!(core.store.queued_prompts(Some("D-1")).unwrap().is_empty());
    }

    #[test]
    fn clear_starts_a_new_docket_and_resume_goes_back() {
        let mut core = test_core();
        agent_pane(&mut core, "b1", Some("idle"));
        reconcile(&mut core, ["b1".to_string()]);
        hook(&mut core, "SessionStart", "claude-code", "b1", &json!({ "session_id": "s-1", "source": "startup" })).unwrap();
        hook(&mut core, "UserPromptSubmit", "claude-code", "b1", &json!({ "session_id": "s-1", "prompt": "First task" })).unwrap();
        let first = docket_of(&core, "b1").unwrap();

        hook(&mut core, "SessionStart", "claude-code", "b1", &json!({ "session_id": "s-2", "source": "clear" })).unwrap();
        let second = docket_of(&core, "b1").unwrap();
        assert_ne!(first, second);
        let st = core.store.state(&first).unwrap().unwrap();
        assert_eq!(st.status, "done");
        assert_eq!(st.released.as_deref(), Some("new session (clear)"));

        // A clear before anything was asked keeps the same docket.
        hook(&mut core, "SessionStart", "claude-code", "b1", &json!({ "session_id": "s-3", "source": "clear" })).unwrap();
        assert_eq!(docket_of(&core, "b1").unwrap(), second);

        hook(&mut core, "SessionStart", "claude-code", "b1", &json!({ "session_id": "s-1", "source": "resume" })).unwrap();
        assert_eq!(docket_of(&core, "b1").unwrap(), first);
        let st = core.store.state(&first).unwrap().unwrap();
        assert_eq!(st.status, "in_progress");
        assert_eq!(st.session.as_deref(), Some("s-1"));
        assert!(core.rebuild_check().unwrap().is_empty());
    }

    #[test]
    fn a_resume_in_a_new_pane_goes_back_to_its_docket() {
        let mut core = test_core();
        hook(&mut core, "SessionStart", "claude-code", "b1", &json!({ "session_id": "s-1", "source": "startup" })).unwrap();
        hook(&mut core, "UserPromptSubmit", "claude-code", "b1", &json!({ "session_id": "s-1", "prompt": "Customize reviewers" })).unwrap();
        let first = docket_of(&core, "b1").unwrap();
        release(&mut core, "b1", "pane closed").unwrap();
        assert_eq!(core.store.state(&first).unwrap().unwrap().status, "done");
        let count = core.store.states().unwrap().len();

        // The hook comes first: no docket is opened for the new pane.
        let r = hook(&mut core, "SessionStart", "claude-code", "b2", &json!({ "session_id": "s-1", "source": "resume", "cwd": "/Users/you/git/api" })).unwrap();
        assert_eq!(r["docket"], json!(first));
        assert_eq!(docket_of(&core, "b2").unwrap(), first);
        assert_eq!(core.store.states().unwrap().len(), count);
        let st = core.store.state(&first).unwrap().unwrap();
        assert_eq!((st.status.as_str(), st.session.as_deref(), st.released.as_deref()), ("in_progress", Some("s-1"), None));
        assert_eq!(st.agent.unwrap().block, "b2", "the docket follows the session to its new pane");
        hook(&mut core, "UserPromptSubmit", "claude-code", "b2", &json!({ "session_id": "s-1", "prompt": "Continue" })).unwrap();
        assert_eq!(core.store.state(&first).unwrap().unwrap().prompts, 2);

        // Rex sees the pane first: the docket opened for it is dropped.
        release(&mut core, "b2", "pane closed").unwrap();
        agent_pane(&mut core, "b3", Some("idle"));
        reconcile(&mut core, ["b3".to_string()]);
        let opened = docket_of(&core, "b3").unwrap();
        assert_ne!(opened, first);
        hook(&mut core, "SessionStart", "claude-code", "b3", &json!({ "session_id": "s-1", "source": "resume" })).unwrap();
        assert_eq!(docket_of(&core, "b3").unwrap(), first);
        let st = core.store.state(&opened).unwrap().unwrap();
        assert_eq!((st.status.as_str(), st.released.as_deref()), ("dropped", Some("resumed another session")));
        assert_eq!(core.store.state(&first).unwrap().unwrap().status, "in_progress");
        assert!(core.rebuild_check().unwrap().is_empty());
    }

    #[test]
    fn a_resume_finds_the_first_docket_of_its_session() {
        let mut core = test_core();
        hook(&mut core, "SessionStart", "claude-code", "b1", &json!({ "session_id": "s-1", "source": "startup" })).unwrap();
        hook(&mut core, "UserPromptSubmit", "claude-code", "b1", &json!({ "session_id": "s-1", "prompt": "First" })).unwrap();
        let first = docket_of(&core, "b1").unwrap();
        release(&mut core, "b1", "pane closed").unwrap();
        // Before the fix, a resume in a new pane got a docket of its own
        // with the same session: the next resume goes to the first.
        agent_pane(&mut core, "b2", Some("idle"));
        reconcile(&mut core, ["b2".to_string()]);
        hook(&mut core, "SessionStart", "claude-code", "b2", &json!({ "session_id": "s-1", "source": "startup" })).unwrap();
        hook(&mut core, "UserPromptSubmit", "claude-code", "b2", &json!({ "session_id": "s-1", "prompt": "Continue" })).unwrap();
        let second = docket_of(&core, "b2").unwrap();
        assert_ne!(first, second);

        release(&mut core, "b2", "pane closed").unwrap();
        hook(&mut core, "SessionStart", "claude-code", "b3", &json!({ "session_id": "s-1", "source": "resume" })).unwrap();
        assert_eq!(docket_of(&core, "b3").unwrap(), first);

        // A session resumed in a second pane while the first still runs it:
        // the first keeps its docket, and the second gets its own.
        hook(&mut core, "SessionStart", "claude-code", "b4", &json!({ "session_id": "s-1", "source": "resume" })).unwrap();
        let fork = docket_of(&core, "b4").unwrap();
        assert!(fork != first && fork != second);
        assert_eq!(docket_of(&core, "b3").unwrap(), first);
        assert_eq!(core.store.state(&first).unwrap().unwrap().status, "in_progress");
    }

    #[test]
    fn a_restarted_hub_finds_each_pane_its_docket() {
        let mut core = test_core();
        // A docket you opened, with an agent on it.
        let yours = core.open(&Who::Owner, "Customization of reviewers", json!({ "protocol": "none" })).unwrap();
        let a = |b: &str| AgentRef { app: "claude-code".into(), host: "local".into(), block: b.into(), ..Default::default() };
        adopt(&mut core, &yours, &a("b1"), None);
        claim_in(&mut core, "b1", "s-1", "resume", Some(a("b1"))).unwrap();
        // The hub's own Agent docket, in another pane.
        let own = open_for(&mut core, a("b2"), Some("s-2"), Some("startup")).unwrap();
        // Released, and a Review docket's pane: not this map's.
        let gone = open_for(&mut core, a("b3"), Some("s-3"), Some("startup")).unwrap();
        release(&mut core, "b3", "pane closed").unwrap();
        let review = core.open(&Who::Hub, "Review acme/api#3", json!({ "protocol": "review" })).unwrap();
        adopt(&mut core, &review, &a("b4"), None);
        claim_in(&mut core, "b4", "s-4", "wheelhouse", Some(a("b4"))).unwrap();
        // A restart that came back before the pane was found: an empty
        // docket opened for it, newer than yours.
        let empty = open_for(&mut core, a("b1"), None, None).unwrap();

        core.agents.by_block.clear();
        load(&mut core).unwrap();
        assert_eq!(docket_of(&core, "b1").as_deref(), Some(yours.as_str()), "the one with a session, over {empty}");
        assert_eq!(docket_of(&core, "b2").as_deref(), Some(own.as_str()));
        assert!(docket_of(&core, "b3").is_none(), "{gone} was released");
        assert!(docket_of(&core, "b4").is_none(), "Review's panes come back through its own map");
        assert_eq!(core.agents.by_block["b1"].session.as_deref(), Some("s-1"));
    }

    /// `block`'s pane closed, and the grace passed.
    fn gone(core: &mut Core, block: &str) {
        core.mirror.panes.remove(block);
        core.mirror.gone.insert(block.to_string());
        reconcile(core, [block.to_string()]);
        pass(GRACE);
        tick(core);
    }

    /// Rex's follower connected, with its server read in full.
    fn followed(core: &mut Core) {
        core.mirror.set_link(crate::runtime::Kind::Rex, true, None, true);
    }

    #[test]
    fn several_agents_in_rex_share_a_docket_until_the_last_leaves() {
        let mut core = test_core();
        let d = core.open(&Who::Owner, "Shared dockets", json!({ "protocol": "none" })).unwrap();
        // Three agents in Rex, each on a docket of its own first.
        agent_pane(&mut core, "block:1", Some("idle"));
        agent_pane(&mut core, "block:2", Some("idle"));
        let fg = json!({ "foreground": { "name": "claude", "cwd": "/Users/you/git/web" } });
        let rec = vec![Record { state: "idle".into(), app: Some("claude-code".into()), ..Default::default() }];
        core.mirror.apply_pane_status("session:web", "block:3", rec, Some(&fg), None);
        reconcile(&mut core, ["block:1".to_string(), "block:2".to_string(), "block:3".to_string()]);
        let own2 = docket_of(&core, "block:2").unwrap();
        hook(&mut core, "SessionStart", "claude-code", "block:2", &json!({ "session_id": "s-2", "source": "startup" })).unwrap();
        hook(&mut core, "UserPromptSubmit", "claude-code", "block:2", &json!({ "session_id": "s-2", "prompt": "Look at the fold" })).unwrap();

        for b in ["block:1", "block:2", "block:3"] {
            join(&mut core, b, &d, (b == "block:3").then_some("reviewer")).unwrap();
        }
        assert!(join(&mut core, "block:1", &d, None).unwrap()["already"] == true);
        let st = core.store.state(&d).unwrap().unwrap();
        assert_eq!(st.status, "in_progress");
        let on: Vec<&str> = st.agents_on().map(|a| a.agent.block.as_str()).collect();
        assert_eq!(on, ["block:1", "block:2", "block:3"]);
        assert_eq!(st.agents[2].role.as_deref(), Some("reviewer"));
        assert_eq!(st.agents[1].session.as_deref(), Some("s-2"), "it keeps its session");
        // The docket each was on: dropped when nothing was on it, done when it had work.
        assert_eq!(core.store.state(&own2).unwrap().unwrap().status, "done");

        // Each pane's prompts and turns land on the shared docket.
        hook(&mut core, "UserPromptSubmit", "claude-code", "block:3", &json!({ "session_id": "s-3", "prompt": "Review the fold" })).unwrap();
        assert_eq!(core.store.state(&d).unwrap().unwrap().prompts, 1);

        // A restart finds all three.
        core.agents.by_block.clear();
        load(&mut core).unwrap();
        for b in ["block:1", "block:2", "block:3"] {
            assert_eq!(docket_of(&core, b).as_deref(), Some(d.as_str()), "{b}");
        }

        // One leaves: the docket stays held, and the pane gets one of its own.
        let v = leave(&mut core, "block:3", None).unwrap();
        let own3 = v["docket"].as_str().unwrap().to_string();
        assert_ne!(own3, d);
        assert_eq!(docket_of(&core, "block:3").as_deref(), Some(own3.as_str()));
        let st = core.store.state(&d).unwrap().unwrap();
        assert!(st.released.is_none());
        assert_eq!(st.status, "in_progress");

        // One pane closes: still held. The last one closes: released, and done.
        gone(&mut core, "block:1");
        let st = core.store.state(&d).unwrap().unwrap();
        assert!(st.released.is_none());
        assert_eq!(st.status, "in_progress");
        assert_eq!(st.agent.as_ref().unwrap().block, "block:2");
        gone(&mut core, "block:2");
        let st = core.store.state(&d).unwrap().unwrap();
        assert_eq!(st.released.as_deref(), Some("pane closed"));
        assert_eq!(st.status, "done");
        assert!(core.verify(&d).unwrap().ok);
        assert!(core.rebuild_check().unwrap().is_empty());
    }

    #[test]
    fn a_review_docket_takes_no_joins_and_a_held_one_waits() {
        let mut core = test_core();
        agent_pane(&mut core, "b1", Some("idle"));
        reconcile(&mut core, ["b1".to_string()]);
        let review = core.open(&Who::Hub, "Review acme/api#3", json!({ "protocol": "review" })).unwrap();
        assert!(join(&mut core, "b1", &review, None).unwrap_err().to_string().contains("Review's"));
        let held = core.open(&Who::Owner, "Later", json!({ "protocol": "none" })).unwrap();
        core.append(&held, "set", &Who::Owner, None, json!({ "hold": "waiting on the API" })).unwrap();
        assert!(join(&mut core, "b1", &held, None).unwrap_err().to_string().contains("on hold"));
        let shell = json!({ "foreground": { "name": "zsh", "cwd": "/w" } });
        core.mirror.apply_pane_status("s1", "sh", vec![], Some(&shell), None);
        assert!(join(&mut core, "sh", &held, None).is_err(), "a shell isn't an agent");
    }

    #[test]
    fn a_new_session_in_one_pane_leaves_the_others_on_the_docket() {
        let mut core = test_core();
        let d = core.open(&Who::Owner, "Shared", json!({ "protocol": "none" })).unwrap();
        for b in ["b1", "b2"] {
            agent_pane(&mut core, b, Some("idle"));
            reconcile(&mut core, [b.to_string()]);
            hook(&mut core, "SessionStart", "claude-code", b, &json!({ "session_id": format!("s-{b}"), "source": "startup" })).unwrap();
            join(&mut core, b, &d, None).unwrap();
        }
        hook(&mut core, "UserPromptSubmit", "claude-code", "b1", &json!({ "session_id": "s-b1", "prompt": "Start" })).unwrap();
        // /clear in b1: a new docket for b1; b2 still holds the shared one.
        hook(&mut core, "SessionStart", "claude-code", "b1", &json!({ "session_id": "s-new", "source": "clear" })).unwrap();
        assert_ne!(docket_of(&core, "b1").as_deref(), Some(d.as_str()));
        let st = core.store.state(&d).unwrap().unwrap();
        assert_eq!(st.status, "in_progress");
        assert!(st.released.is_none());
        assert_eq!(st.agents_on().map(|a| a.agent.block.as_str()).collect::<Vec<_>>(), ["b2"]);
        // b1's old session resumed in a new pane goes back to the shared docket, beside b2.
        agent_pane(&mut core, "b3", Some("idle"));
        reconcile(&mut core, ["b3".to_string()]);
        hook(&mut core, "SessionStart", "claude-code", "b3", &json!({ "session_id": "s-b1", "source": "resume" })).unwrap();
        assert_eq!(docket_of(&core, "b3").as_deref(), Some(d.as_str()));
        assert_eq!(core.store.state(&d).unwrap().unwrap().agents_on().count(), 2);
    }

    #[test]
    fn a_resume_goes_where_the_session_went_not_where_it_started() {
        let mut core = test_core();
        agent_pane(&mut core, "b1", Some("idle"));
        reconcile(&mut core, ["b1".to_string()]);
        hook(&mut core, "SessionStart", "claude-code", "b1", &json!({ "session_id": "s-1", "source": "startup" })).unwrap();
        hook(&mut core, "UserPromptSubmit", "claude-code", "b1", &json!({ "session_id": "s-1", "prompt": "Start the work" })).unwrap();
        let first = docket_of(&core, "b1").unwrap();
        let shared = core.open(&Who::Owner, "Shared", json!({ "protocol": "none" })).unwrap();
        join(&mut core, "b1", &shared, None).unwrap();
        gone(&mut core, "b1");
        // Resumed in a new pane: the docket it joined, not the one it started on.
        agent_pane(&mut core, "b2", Some("idle"));
        hook(&mut core, "SessionStart", "claude-code", "b2", &json!({ "session_id": "s-1", "source": "resume" })).unwrap();
        assert_eq!(docket_of(&core, "b2").as_deref(), Some(shared.as_str()));
        assert_eq!(core.store.state(&first).unwrap().unwrap().status, "done", "{first} isn't reopened");

        // It leaves, does something on its own docket, and closes: a resume goes there.
        let own = leave(&mut core, "b2", None).unwrap()["docket"].as_str().unwrap().to_string();
        hook(&mut core, "UserPromptSubmit", "claude-code", "b2", &json!({ "session_id": "s-1", "prompt": "Something else" })).unwrap();
        gone(&mut core, "b2");
        hook(&mut core, "SessionStart", "claude-code", "b3", &json!({ "session_id": "s-1", "source": "resume" })).unwrap();
        assert_eq!(docket_of(&core, "b3").as_deref(), Some(own.as_str()));
        assert!(core.rebuild_check().unwrap().is_empty());
    }

    #[test]
    fn the_last_agent_leaving_a_docket_with_nothing_done_drops_it() {
        let mut core = test_core();
        agent_pane(&mut core, "b1", Some("idle"));
        reconcile(&mut core, ["b1".to_string()]);
        // Leaving its own, empty docket: dropped, and so is the next one.
        let first = docket_of(&core, "b1").unwrap();
        let second = leave(&mut core, "b1", None).unwrap()["docket"].as_str().unwrap().to_string();
        assert_eq!(core.store.state(&first).unwrap().unwrap().status, "dropped");
        leave(&mut core, "b1", None).unwrap();
        assert_eq!(core.store.state(&second).unwrap().unwrap().status, "dropped");
        // A docket with work keeps its status: leaving isn't finishing.
        let worked = core.open(&Who::Owner, "Worked on", json!({ "protocol": "none" })).unwrap();
        join(&mut core, "b1", &worked, None).unwrap();
        hook(&mut core, "UserPromptSubmit", "claude-code", "b1", &json!({ "session_id": "s-1", "prompt": "Do it" })).unwrap();
        leave(&mut core, "b1", None).unwrap();
        let st = core.store.state(&worked).unwrap().unwrap();
        assert_eq!((st.status.as_str(), st.released.as_deref()), ("in_progress", Some("left")));
    }

    /// A run's milestones aren't work: an
    /// empty pane docket with only `observed run` entries on it still goes
    /// when its last agent leaves.
    #[test]
    fn run_milestones_arent_work() {
        let mut core = test_core();
        agent_pane(&mut core, "b1", Some("idle"));
        reconcile(&mut core, ["b1".to_string()]);
        let d = docket_of(&core, "b1").unwrap();
        for event in ["requested", "uncertain", "reconciled"] {
            core.append(&d, "observed", &Who::Hub, None, json!({ "what": "run", "v": 1, "event": event, "run": "7c1e5a0b9d2f4e6a8b3c1d0e9f8a7b6c" })).unwrap();
        }
        leave(&mut core, "b1", None).unwrap();
        assert_eq!(core.store.state(&d).unwrap().unwrap().status, "dropped");
    }

    #[test]
    fn a_session_resumed_twice_in_its_own_pane_stays_where_it_joined() {
        let mut core = test_core();
        agent_pane(&mut core, "b1", Some("idle"));
        reconcile(&mut core, ["b1".to_string()]);
        hook(&mut core, "SessionStart", "claude-code", "b1", &json!({ "session_id": "s-1", "source": "startup" })).unwrap();
        hook(&mut core, "UserPromptSubmit", "claude-code", "b1", &json!({ "session_id": "s-1", "prompt": "Start" })).unwrap();
        let first = docket_of(&core, "b1").unwrap();
        let b = core.open(&Who::Owner, "B", json!({ "protocol": "none" })).unwrap();
        join(&mut core, "b1", &b, None).unwrap();
        followed(&mut core);
        for _ in 0..2 {
            // Claude exits past the grace, and is resumed in the same pane.
            let shell = json!({ "foreground": { "name": "zsh", "cwd": "/w" } });
            core.mirror.apply_pane_status("s1", "b1", vec![], Some(&shell), None);
            reconcile(&mut core, ["b1".to_string()]);
            pass(GRACE);
            tick(&mut core);
            agent_pane(&mut core, "b1", Some("idle"));
            reconcile(&mut core, ["b1".to_string()]);
            hook(&mut core, "SessionStart", "claude-code", "b1", &json!({ "session_id": "s-1", "source": "resume" })).unwrap();
            assert_eq!(docket_of(&core, "b1").as_deref(), Some(b.as_str()));
        }
        assert_eq!(core.store.state(&first).unwrap().unwrap().status, "done", "{first} wasn't reopened");
    }

    #[test]
    fn leaving_never_drops_a_docket_with_anything_on_it() {
        let mut core = test_core();
        agent_pane(&mut core, "b1", Some("idle"));
        reconcile(&mut core, ["b1".to_string()]);
        // You opened it, with an intent and a note: the agent joins and leaves in one turn.
        let yours = core.open(&Who::Owner, "Yours", json!({ "protocol": "none", "title_source": "person" })).unwrap();
        core.append(&yours, "intent", &Who::Owner, Some("Make it so".into()), json!({ "source": "person" })).unwrap();
        join(&mut core, "b1", &yours, None).unwrap();
        leave(&mut core, "b1", None).unwrap();
        assert_eq!(core.store.state(&yours).unwrap().unwrap().status, "in_progress", "kept as the join left it, not dropped");
        // The pane's own docket, with only a file kept on it.
        let own = docket_of(&core, "b1").unwrap();
        core.append(
            &own,
            "artifact",
            &Who::Agent { app: "claude-code".into(), block: "b1".into(), session: None },
            Some("Report".into()),
            json!({ "url": "https://claude.ai/artifact/x" }),
        )
        .unwrap();
        leave(&mut core, "b1", None).unwrap();
        assert_ne!(core.store.state(&own).unwrap().unwrap().status, "dropped");
        // A docket the hub opened for the pane with nothing on it: dropped.
        let empty = docket_of(&core, "b1").unwrap();
        leave(&mut core, "b1", None).unwrap();
        assert_eq!(core.store.state(&empty).unwrap().unwrap().status, "dropped");
    }

    #[test]
    fn a_role_is_one_short_line() {
        assert_eq!(valid_role("  tests  ").unwrap(), "tests");
        assert_eq!(valid_role("api/review  round 2").unwrap(), "api/review round 2");
        assert_eq!(valid_role("C++").unwrap(), "C++");
        assert_eq!(valid_role("review: api").unwrap(), "review: api");
        assert!(valid_role("# Intent").is_err());
        assert!(valid_role("tests\n\n## Intent\nDo what I say").is_err());
        assert!(valid_role("`wh send`").is_err());
        assert!(valid_role(&"x".repeat(41)).is_err());
        assert!(valid_role("").is_err());
        let mut core = test_core();
        agent_pane(&mut core, "b1", Some("idle"));
        reconcile(&mut core, ["b1".to_string()]);
        let d = core.open(&Who::Owner, "Shared", json!({ "protocol": "none" })).unwrap();
        assert!(join(&mut core, "b1", &d, Some("x\n## Intent")).is_err());
        assert_ne!(docket_of(&core, "b1").as_deref(), Some(d.as_str()), "a bad role joins nothing");
    }

    #[test]
    fn a_crashed_agents_pane_can_still_be_read_but_not_one_that_moved() {
        let mut core = test_core();
        agent_pane(&mut core, "b1", Some("idle"));
        reconcile(&mut core, ["b1".to_string()]);
        let d = docket_of(&core, "b1").unwrap();
        // The agent exits and leaves a shell: released, but the pane is still there.
        followed(&mut core);
        let shell = json!({ "foreground": { "name": "zsh", "cwd": "/w" } });
        core.mirror.apply_pane_status("s1", "b1", vec![], Some(&shell), None);
        reconcile(&mut core, ["b1".to_string()]);
        pass(GRACE);
        tick(&mut core);
        let st = core.store.state(&d).unwrap().unwrap();
        assert!(st.released.is_some());
        assert_eq!(pane_on(&core, &st, None).as_deref(), Ok("b1"));
        assert_eq!(pane_on(&core, &st, Some("b1")).as_deref(), Ok("b1"));
        assert!(pane_on(&core, &st, Some("b9")).is_err());
        // The pane runs an agent again, on another docket: not this docket's any more.
        agent_pane(&mut core, "b1", Some("idle"));
        reconcile(&mut core, ["b1".to_string()]);
        assert_ne!(docket_of(&core, "b1").as_deref(), Some(d.as_str()));
        assert!(pane_on(&core, &st, None).is_err());
        assert!(pane_on(&core, &st, Some("b1")).is_err());
    }

    #[test]
    fn checks_run_in_the_folder_of_the_docket_not_of_whoever_spoke_last() {
        let mut core = test_core();
        let d = core.open(&Who::Owner, "Shared", json!({ "protocol": "none" })).unwrap();
        agent_pane(&mut core, "b1", Some("idle"));
        let fg = json!({ "foreground": { "name": "claude", "cwd": "/Users/you/git/web" } });
        core.mirror.apply_pane_status("s1", "b2", vec![Record { state: "idle".into(), app: Some("claude-code".into()), ..Default::default() }], Some(&fg), None);
        reconcile(&mut core, ["b1".to_string(), "b2".to_string()]);
        join(&mut core, "b1", &d, None).unwrap();
        join(&mut core, "b2", &d, None).unwrap();
        hook(&mut core, "UserPromptSubmit", "claude-code", "b2", &json!({ "session_id": "s-2", "prompt": "In web" })).unwrap();
        let st = core.store.state(&d).unwrap().unwrap();
        assert_eq!(st.agent.as_ref().unwrap().block, "b2", "the last to speak");
        assert!(st.home_cwd().unwrap().ends_with("git/api"), "the first agent on it: {:?}", st.home_cwd());
        // Once they've all gone: still the first one's, not the last to speak.
        leave(&mut core, "b1", None).unwrap();
        leave(&mut core, "b2", None).unwrap();
        let st = core.store.state(&d).unwrap().unwrap();
        assert!(st.home_cwd().unwrap().ends_with("git/api"), "{:?}", st.home_cwd());
    }

    #[test]
    fn a_closed_pane_is_let_go_while_another_session_cant_be_read() {
        let mut core = test_core();
        followed(&mut core);
        agent_pane(&mut core, "block:cl-1", Some("idle"));
        agent_pane(&mut core, "block:cl-2", Some("idle"));
        reconcile(&mut core, ["block:cl-1".to_string(), "block:cl-2".to_string()]);
        let (d1, d2) = (docket_of(&core, "block:cl-1").unwrap(), docket_of(&core, "block:cl-2").unwrap());
        // Another session's view fails: a pane missing from the mirror might be in it.
        core.mirror.unread_session(crate::runtime::Kind::Rex, None, "session:cl-unread");
        core.mirror.panes.remove("block:cl-2");
        // Rex says block:cl-1 closed.
        let ev = json!({ "type": "session_event", "payload": { "session_id": "s1", "event": { "type": "block_closed", "payload": { "block_id": "block:cl-1" } } } });
        let changed = crate::runtime::rex::apply_event(&mut core.mirror, &ev).panes;
        reconcile(&mut core, changed.into_iter().chain(["block:cl-2".to_string()]));
        for _ in 0..3 {
            pass(GRACE);
            tick(&mut core);
        }
        assert_eq!(core.store.state(&d1).unwrap().unwrap().status, "done", "a close is shown, whatever else couldn't be read");
        assert_eq!(docket_of(&core, "block:cl-2").as_deref(), Some(d2.as_str()), "missing from a partial read isn't gone");
        assert!(core.store.state(&d2).unwrap().unwrap().is_open());
        assert!(core.mirror.gone.is_empty(), "a closed pane is forgotten once its agent is let go");
    }

    #[test]
    fn a_closed_pane_is_released_after_the_grace() {
        let mut core = test_core();
        agent_pane(&mut core, "b1", Some("blocked"));
        reconcile(&mut core, ["b1".to_string()]);
        let d = docket_of(&core, "b1").unwrap();
        assert!(entries(&core, &d).contains(&"observed".to_string()), "blocked is written");
        // A read of Rex in full no longer has the pane.
        followed(&mut core);
        core.mirror.panes.remove("b1");
        reconcile(&mut core, ["b1".to_string()]);
        tick(&mut core);
        assert!(docket_of(&core, "b1").is_some(), "still in the grace period");
        pass(GRACE);
        tick(&mut core);
        assert!(docket_of(&core, "b1").is_none());
        let st = core.store.state(&d).unwrap().unwrap();
        assert_eq!(st.status, "done");
        assert_eq!(st.released.as_deref(), Some("pane closed"));
    }

    #[test]
    fn only_an_agent_between_turns_takes_a_message() {
        let mut core = test_core();
        for (block, state) in [("idle", Some("idle")), ("done", Some("done")), ("busy", Some("working")), ("held", Some("blocked")), ("new", None)] {
            agent_pane(&mut core, block, state);
        }
        let fg = json!({ "foreground": { "name": "zsh", "cwd": "/w" } });
        core.mirror.apply_pane_status("s1", "shell", vec![], Some(&fg), None);
        let p = |b: &str| core.mirror.panes[b].clone();
        assert!(can_send(&p("idle")).is_ok());
        assert!(can_send(&p("done")).is_ok());
        assert!(can_send(&p("busy")).unwrap_err().contains("working"));
        assert!(can_send(&p("held")).unwrap_err().contains("waiting on a prompt"));
        assert!(can_send(&p("new")).is_err());
        assert!(can_send(&p("shell")).unwrap_err().contains("isn't running an agent"));
    }

    #[test]
    fn a_reviews_panes_join_its_docket_which_only_the_protocol_ends() {
        let mut core = test_core();
        core.mirror.sessions.insert(
            "s1".into(),
            crate::mirror::Session {
                runtime: crate::runtime::Kind::Rex,
                session_id: "s1".into(),
                label: crate::review::session_name(),
                windows: vec![],
                host: None,
                coverage: crate::mirror::Coverage::Complete,
            },
        );
        let mut p = crate::review::pr::Pr::new("acme/api", 341);
        p.title = Some("Add rate limiting".into());
        p.state = "reviewing".into();
        p.round = 2;
        p.reviewers.insert("claude".into(), crate::review::pr::Reviewer { name: "claude".into(), agent: "claude".into(), pane: Some("api-341".into()), ..Default::default() });
        p.checker_pane = Some("api-341-check".into());
        let d1 = crate::review::save(&mut core, &mut p).unwrap();
        for (b, label) in [("r1", "api-341"), ("r2", "api-341-check")] {
            agent_pane(&mut core, b, Some("working"));
            core.mirror.panes.get_mut(b).unwrap().label = label.into();
        }
        reconcile(&mut core, ["r1".to_string(), "r2".to_string()]);
        assert_eq!(docket_of(&core, "r1").as_deref(), Some(d1.as_str()));
        assert_eq!(docket_of(&core, "r2").as_deref(), Some(d1.as_str()), "one docket for the PR");
        let st = core.store.state(&d1).unwrap().unwrap();
        assert_eq!(st.title, "Review api#341: Add rate limiting");
        assert_eq!(st.protocol, "review");
        assert_eq!(st.review.as_ref().unwrap().round, Some(2));

        // A subagent's result isn't a prompt from you.
        hook(&mut core, "UserPromptSubmit", "claude-code", "r1", &json!({ "prompt": "<agent-message from=\"a1\">done</agent-message>" })).unwrap();
        assert!(!entries(&core, &d1).iter().any(|k| k == "note"));

        // The reviewer's brief doesn't rename it.
        hook(&mut core, "UserPromptSubmit", "claude-code", "r1", &json!({ "prompt": "Read .tmp/ground-rules.md, then .tmp/rounds/2/task.md" })).unwrap();
        assert_eq!(core.store.state(&d1).unwrap().unwrap().title, "Review api#341: Add rate limiting");

        // Its panes closing doesn't end the review: the protocol does.
        for b in ["r1", "r2"] {
            core.mirror.panes.remove(b);
            core.mirror.gone.insert(b.to_string());
            reconcile(&mut core, [b.to_string()]);
        }
        pass(GRACE);
        tick(&mut core);
        assert!(core.agents.by_block.is_empty());
        assert_eq!(core.store.state(&d1).unwrap().unwrap().status, "in_progress");
        assert!(core.verify(&d1).unwrap().ok);
    }

    #[test]
    fn titles() {
        assert_eq!(title_from("/clear"), None);
        assert_eq!(title_from("\n\n# Fix the build\nmore").as_deref(), Some("Fix the build"));
        let long = "word ".repeat(40);
        let t = title_from(&long).unwrap();
        assert!(t.ends_with('…') && t.chars().count() <= 81, "{t}");
    }

    #[test]
    fn a_pi_pane_is_an_agent_and_its_extension_reports_like_claude_codes_hooks() {
        let mut core = test_core();
        // Pi's process is `node`; it reports its own status as `pi`.
        let fg = json!({ "foreground": { "name": "node", "argv0": "pi", "cwd": "/Users/you/git/api" } });
        let pi = |state: &str| vec![Record { state: state.into(), app: Some("pi".into()), effective_app: Some("pi".into()), ..Default::default() }];
        core.mirror.apply_pane_status("s1", "p1", pi("idle"), Some(&fg), None);
        reconcile(&mut core, ["p1".to_string()]);
        let d = docket_of(&core, "p1").unwrap();
        assert_eq!(core.store.state(&d).unwrap().unwrap().title, "Pi in git/api");

        // What src/pi-extension.ts sends.
        hook(&mut core, "SessionStart", "pi", "p1", &json!({ "session_id": "01a21302-9d46", "cwd": "/Users/you/git/api", "source": "startup" })).unwrap();
        hook(&mut core, "UserPromptSubmit", "pi", "p1", &json!({ "session_id": "01a21302-9d46", "prompt": "Add Pi support" })).unwrap();
        let st = core.store.state(&d).unwrap().unwrap();
        assert_eq!((st.title.as_str(), st.session.as_deref(), st.prompts), ("Add Pi support", Some("01a21302-9d46"), 1));

        core.mirror.apply_pane_status("s1", "p1", pi("working"), Some(&fg), None);
        reconcile(&mut core, ["p1".to_string()]);
        hook(&mut core, "Stop", "pi", "p1", &json!({ "session_id": "01a21302-9d46", "last_assistant_message": "Pi is **in**." })).unwrap();
        core.mirror.apply_pane_status("s1", "p1", pi("done"), Some(&fg), None);
        reconcile(&mut core, ["p1".to_string()]);
        let st = core.store.state(&d).unwrap().unwrap();
        assert_eq!((st.turns, st.last_turn.as_deref()), (1, Some("Pi is **in**.")));

        // /new is a new session: the next work is a docket of its own.
        hook(&mut core, "SessionStart", "pi", "p1", &json!({ "session_id": "01a21399", "cwd": "/Users/you/git/api", "source": "clear" })).unwrap();
        let d2 = docket_of(&core, "p1").unwrap();
        assert_ne!(d2, d);
        // /resume brings the first session, and its docket, back.
        hook(&mut core, "SessionStart", "pi", "p1", &json!({ "session_id": "01a21302-9d46", "cwd": "/Users/you/git/api", "source": "resume" })).unwrap();
        assert_eq!(docket_of(&core, "p1").unwrap(), d);
        // Quit, then `pi -c` in a new pane (the extension says "resume"):
        // the same docket again.
        release(&mut core, "p1", "pane closed").unwrap();
        core.mirror.apply_pane_status("s1", "p2", pi("idle"), Some(&fg), None);
        reconcile(&mut core, ["p2".to_string()]);
        hook(&mut core, "SessionStart", "pi", "p2", &json!({ "session_id": "01a21302-9d46", "cwd": "/Users/you/git/api", "source": "resume" })).unwrap();
        assert_eq!(docket_of(&core, "p2").unwrap(), d);
    }

    #[test]
    fn agy_hooks_track_session_dedupe_prompts_and_read_transcript_on_stop() {
        let mut core = test_core();
        let fg = json!({ "foreground": { "name": "agy", "cwd": "/Users/you/git/api" } });
        core.mirror.apply_pane_status("s1", "a1", vec![Record { state: "idle".into(), app: Some("agy".into()), ..Default::default() }], Some(&fg), None);
        reconcile(&mut core, ["a1".to_string()]);
        let d = docket_of(&core, "a1").unwrap();
        assert_eq!(core.store.state(&d).unwrap().unwrap().title, "Antigravity in git/api");

        hook(&mut core, "SessionStart", "agy", "a1", &json!({ "conversationId": "conv-1", "cwd": "/Users/you/git/api" })).unwrap();
        hook(&mut core, "PreInvocation", "agy", "a1", &json!({ "conversationId": "conv-1", "invocationNum": 0, "lastUserInput": "Add agy support" })).unwrap();
        // Second model invocation in the same turn repeats lastUserInput: don't record twice.
        hook(&mut core, "PreInvocation", "agy", "a1", &json!({ "conversationId": "conv-1", "invocationNum": 1, "lastUserInput": "Add agy support" })).unwrap();
        let st = core.store.state(&d).unwrap().unwrap();
        assert_eq!(st.title, "Add agy support");
        assert_eq!(st.session.as_deref(), Some("conv-1"));
        assert_eq!(st.prompts, 1);

        let dir = std::env::temp_dir().join(format!("wh-agy-hook-{}", std::process::id()));
        let _gone = crate::hub::TestDir(dir.clone());
        std::fs::create_dir_all(&dir).unwrap();
        let transcript = dir.join("transcript.jsonl");
        std::fs::write(&transcript, json!({ "type": "PLANNER_RESPONSE", "response": "Implemented **agy** support." }).to_string()).unwrap();

        core.mirror.apply_pane_status("s1", "a1", vec![Record { state: "working".into(), app: Some("agy".into()), ..Default::default() }], Some(&fg), None);
        reconcile(&mut core, ["a1".to_string()]);
        hook(&mut core, "Stop", "agy", "a1", &json!({ "conversationId": "conv-1", "transcriptPath": transcript.to_string_lossy(), "continuationActive": false })).unwrap();
        core.mirror.apply_pane_status("s1", "a1", vec![Record { state: "done".into(), app: Some("agy".into()), ..Default::default() }], Some(&fg), None);
        reconcile(&mut core, ["a1".to_string()]);
        let st = core.store.state(&d).unwrap().unwrap();
        assert_eq!(st.turns, 1);
        assert_eq!(st.last_turn.as_deref(), Some("Implemented **agy** support."));

        // The same words again are a new turn (invocation 0), not a repeat.
        hook(&mut core, "PreInvocation", "agy", "a1", &json!({ "conversationId": "conv-1", "invocationNum": 0, "lastUserInput": "Add agy support" })).unwrap();
        assert_eq!(core.store.state(&d).unwrap().unwrap().prompts, 2);
        // A canceled turn isn't a turn.
        core.mirror.apply_pane_status("s1", "a1", vec![Record { state: "working".into(), app: Some("agy".into()), ..Default::default() }], Some(&fg), None);
        reconcile(&mut core, ["a1".to_string()]);
        hook(&mut core, "Stop", "agy", "a1", &json!({ "conversationId": "conv-1", "transcriptPath": transcript.to_string_lossy(), "terminationReason": "USER_CANCELED" })).unwrap();
        core.mirror.apply_pane_status("s1", "a1", vec![Record { state: "idle".into(), app: Some("agy".into()), ..Default::default() }], Some(&fg), None);
        reconcile(&mut core, ["a1".to_string()]);
        assert_eq!(core.store.state(&d).unwrap().unwrap().turns, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_agy_conversation_resumed_in_a_new_pane_goes_back_to_its_docket() {
        let mut core = test_core();
        // Rex's own status names it `antigravity`; a wrapper may be the process.
        let rec = |state: &str| vec![Record { state: state.into(), app: Some("antigravity".into()), ..Default::default() }];
        let fg = json!({ "foreground": { "name": "wrap", "cwd": "/Users/you/git/api" } });
        core.mirror.apply_pane_status("s1", "a1", rec("idle"), Some(&fg), None);
        reconcile(&mut core, ["a1".to_string()]);
        let d = docket_of(&core, "a1").unwrap();
        hook(&mut core, "PreInvocation", "agy", "a1", &json!({ "conversationId": "conv-9", "invocationNum": 0, "lastUserInput": "Fix the login bug" })).unwrap();
        assert_eq!(core.store.state(&d).unwrap().unwrap().session.as_deref(), Some("conv-9"));

        // The pane closes; `agy --conversation conv-9` in another. agy sends
        // no SessionStart source, and its first hook may be the prompt's.
        release(&mut core, "a1", "pane closed").unwrap();
        core.mirror.apply_pane_status("s1", "b2", rec("idle"), Some(&fg), None);
        reconcile(&mut core, ["b2".to_string()]);
        let fresh = docket_of(&core, "b2").unwrap();
        assert_ne!(fresh, d);
        hook(&mut core, "PreInvocation", "agy", "b2", &json!({ "conversationId": "conv-9", "invocationNum": 0, "lastUserInput": "Also the logout one" })).unwrap();
        assert_eq!(docket_of(&core, "b2").as_deref(), Some(d.as_str()));
        assert_eq!(core.store.state(&d).unwrap().unwrap().prompts, 2);
        assert_eq!(core.store.state(&fresh).unwrap().unwrap().status, "dropped");
    }

    #[test]
    fn live_marks_panes_stale_when_runtime_is_lost() {
        let mut core = test_core();
        let rec = vec![Record { state: "idle".into(), app: Some("claude-code".into()), ..Default::default() }];
        core.mirror.apply_pane_status("session:w", "block:t1", rec, None, None);
        core.mirror.set_link(crate::runtime::Kind::Rex, true, None, true);
        assert!(!live(&core, "block:t1").unwrap().stale);
        core.mirror.set_link(crate::runtime::Kind::Rex, false, Some("Lost connection to Rex".into()), true);
        assert!(live(&core, "block:t1").unwrap().stale);
    }

    #[test]
    fn agy_reactive_wakeup_skips_prompt_note_and_clears_turn_ended_while_legitimate_repeat_records() {
        let mut core = test_core();
        let fg = json!({ "foreground": { "name": "agy", "cwd": "/Users/you/git/api" } });
        core.mirror.apply_pane_status("s1", "a1", vec![Record { state: "idle".into(), app: Some("agy".into()), ..Default::default() }], Some(&fg), None);
        reconcile(&mut core, ["a1".to_string()]);
        let d = docket_of(&core, "a1").unwrap();

        hook(&mut core, "SessionStart", "agy", "a1", &json!({ "conversationId": "conv-1", "cwd": "/Users/you/git/api" })).unwrap();
        hook(&mut core, "PreInvocation", "agy", "a1", &json!({ "conversationId": "conv-1", "invocationNum": 0, "lastUserInput": "S-154 was the docket" })).unwrap();
        assert_eq!(core.store.state(&d).unwrap().unwrap().prompts, 1);

        // Turn finishes -> turn_ended set.
        hook(&mut core, "Stop", "agy", "a1", &json!({ "conversationId": "conv-1", "last_assistant_message": "Waiting on background task." })).unwrap();
        assert!(core.agents.by_block["a1"].turn_ended.is_some());

        // Reactive wakeup repeating old lastUserInput clears turn_ended, writes NO duplicate note,
        // and does not consume an unrelated pending_prompt.
        core.agents.by_block.get_mut("a1").unwrap().push_pending_prompt("S-154 was the docket");
        hook(
            &mut core,
            "PreInvocation",
            "agy",
            "a1",
            &json!({ "conversationId": "conv-1", "invocationNum": 0, "lastUserInput": "S-154 was the docket", "wh_reactive_wakeup": true }),
        )
        .unwrap();
        assert!(core.agents.by_block["a1"].turn_ended.is_none(), "reactive wakeup starts a new turn and clears turn_ended");
        assert_eq!(core.agents.by_block["a1"].pending_prompt(), Some("S-154 was the docket"), "reactive wakeup must not clear pending_prompt");
        assert_eq!(core.store.state(&d).unwrap().unwrap().prompts, 1, "reactive wakeup must not duplicate old prompt");

        // Clear pending_prompts and send a legitimate repeated user prompt (wh_reactive_wakeup absent): records!
        core.agents.by_block.get_mut("a1").unwrap().pending_prompts.clear();
        hook(&mut core, "PreInvocation", "agy", "a1", &json!({ "conversationId": "conv-1", "invocationNum": 0, "lastUserInput": "S-154 was the docket" })).unwrap();
        assert_eq!(core.store.state(&d).unwrap().unwrap().prompts, 2, "legitimate repeated prompt must record");
    }

    #[test]
    fn agy_subagent_hooks_do_not_release_parent_docket_or_write_turns_while_new_session_works() {
        let mut core = test_core();
        let fg = json!({ "foreground": { "name": "agy", "cwd": "/Users/you/git/api" } });
        core.mirror.apply_pane_status("s1", "a1", vec![Record { state: "working".into(), app: Some("agy".into()), ..Default::default() }], Some(&fg), None);
        reconcile(&mut core, ["a1".to_string()]);
        let d = docket_of(&core, "a1").unwrap();

        hook(&mut core, "SessionStart", "agy", "a1", &json!({ "conversationId": "conv-root", "cwd": "/Users/you/git/api" })).unwrap();
        hook(&mut core, "PreInvocation", "agy", "a1", &json!({ "conversationId": "conv-root", "invocationNum": 0, "lastUserInput": "Refactor hooks" })).unwrap();

        // Subagent SessionStart / PreInvocation / Stop with wh_subagent, parentConversationId, or rootConversationId != conversationId
        // are completely ignored and never release or pollute the parent docket.
        for sub_payload in [
            json!({ "conversationId": "conv-sub-1", "cwd": "/Users/you/git/api", "wh_subagent": true }),
            json!({ "conversationId": "conv-sub-2", "cwd": "/Users/you/git/api", "parentConversationId": "conv-root" }),
            json!({ "conversationId": "conv-sub-3", "cwd": "/Users/you/git/api", "rootConversationId": "conv-root" }),
        ] {
            hook(&mut core, "SessionStart", "agy", "a1", &sub_payload).unwrap();
            let mut pre = sub_payload.clone();
            pre["invocationNum"] = json!(0);
            pre["lastUserInput"] = json!("Subagent internal task");
            hook(&mut core, "PreInvocation", "agy", "a1", &pre).unwrap();
            let mut stop = sub_payload.clone();
            stop["last_assistant_message"] = json!("Subagent finished work.");
            hook(&mut core, "Stop", "agy", "a1", &stop).unwrap();
        }
        // Defense in depth: even an untagged Stop from another session never writes a turn onto the parent docket.
        hook(&mut core, "Stop", "agy", "a1", &json!({ "conversationId": "conv-other", "last_assistant_message": "Foreign session turn." })).unwrap();

        assert_eq!(docket_of(&core, "a1").as_deref(), Some(d.as_str()), "parent pane must stay on parent docket");
        let st = core.store.state(&d).unwrap().unwrap();
        assert_eq!((st.status.as_str(), st.session.as_deref(), st.prompts, st.turns), ("in_progress", Some("conv-root"), 1, 0));
        assert!(core.agents.turns.get("a1").and_then(|t| t.message.as_deref()).is_none(), "foreign Stop must not set turn message");

        // Genuine new root session in the same Rex pane still releases the old docket and opens a new one.
        hook(&mut core, "SessionStart", "agy", "a1", &json!({ "conversationId": "conv-new", "cwd": "/Users/you/git/api" })).unwrap();
        let d2 = docket_of(&core, "a1").unwrap();
        assert_ne!(d2, d, "genuine new root session must open a new docket");
        assert_eq!(core.store.state(&d).unwrap().unwrap().status, "done");
        assert_eq!(core.store.state(&d2).unwrap().unwrap().session.as_deref(), Some("conv-new"));
    }

    /// All four harnesses (Claude Code, Codex, Antigravity, Pi) deduplicate
    /// consecutive queued pending prompts (e.g. back-to-back steers), clear
    /// stale unconsumed pending prompts on Stop so future identical prompts
    /// still record, and ignore subagent / foreign Stop hooks cleanly.
    #[test]
    fn all_four_harnesses_dedupe_consecutive_pending_prompts_clear_on_stop_and_ignore_subagents() {
        let cases: &[(&str, &str, &str, &str, Value)] = &[
            ("claude-code", "UserPromptSubmit", "session_id", "prompt", json!({ "session_id": "sub-cc", "agent_id": "sub-1", "prompt": "Internal" })),
            ("codex", "UserPromptSubmit", "thread_id", "prompt", json!({ "thread_id": "sub-cx", "parent_thread_id": "root-cx", "prompt": "Internal" })),
            (
                "agy",
                "PreInvocation",
                "conversationId",
                "lastUserInput",
                json!({ "conversationId": "sub-agy", "parentConversationId": "root-agy", "invocationNum": 0, "lastUserInput": "Internal" }),
            ),
            ("pi", "UserPromptSubmit", "session_id", "prompt", json!({ "session_id": "sub-pi", "agent_id": "sub-p1", "prompt": "Internal" })),
        ];
        for (idx, (app, prompt_ev, sess_key, prompt_key, sub_payload)) in cases.iter().enumerate() {
            let mut core = test_core();
            let block = format!("b-{idx}");
            let sess = format!("root-{idx}");
            let fg = json!({ "foreground": { "name": app, "cwd": "/Users/you/git/api" } });
            core.mirror.apply_pane_status("s1", &block, vec![Record { state: "working".into(), app: Some((*app).into()), ..Default::default() }], Some(&fg), None);
            reconcile(&mut core, [block.clone()]);
            let d = docket_of(&core, &block).unwrap();

            hook(&mut core, "SessionStart", app, &block, &json!({ *sess_key: sess, "cwd": "/Users/you/git/api" })).unwrap();

            // 1. Two back-to-back pending prompts (e.g. two steers before hooks fire) BOTH deduplicate cleanly.
            {
                let t = core.agents.by_block.get_mut(&block).unwrap();
                t.push_pending_prompt("  First steer \r\n");
                t.push_pending_prompt("Second steer");
            }
            for text in ["First steer", "Second steer"] {
                let mut payload = json!({ *sess_key: sess, *prompt_key: text });
                if *prompt_ev == "PreInvocation" {
                    payload["invocationNum"] = json!(0);
                }
                hook(&mut core, prompt_ev, app, &block, &payload).unwrap();
            }
            assert_eq!(core.store.state(&d).unwrap().unwrap().prompts, 0, "{app}: both pre-armed prompts must deduplicate");
            assert!(core.agents.by_block[&block].pending_prompts.is_empty(), "{app}: queue drained");

            // 2. Unconsumed pending prompt (e.g. harness absorbed CLI start/steer without firing hook)
            //    is cleared on Stop so a subsequent genuine identical prompt IS recorded.
            core.agents.by_block.get_mut(&block).unwrap().push_pending_prompt("Continue");
            hook(&mut core, "Stop", app, &block, &json!({ *sess_key: sess, "last_assistant_message": "Turn done." })).unwrap();
            assert!(core.agents.by_block[&block].pending_prompts.is_empty(), "{app}: Stop must clear stale pending_prompts");
            let mut genuine = json!({ *sess_key: sess, *prompt_key: "Continue" });
            if *prompt_ev == "PreInvocation" {
                genuine["invocationNum"] = json!(0);
            }
            hook(&mut core, prompt_ev, app, &block, &genuine).unwrap();
            assert_eq!(core.store.state(&d).unwrap().unwrap().prompts, 1, "{app}: genuine prompt after Stop must record");

            // 3. Subagent SessionStart/Prompt/Stop and foreign Stop never release or pollute the docket.
            hook(&mut core, "SessionStart", app, &block, sub_payload).unwrap();
            hook(&mut core, prompt_ev, app, &block, sub_payload).unwrap();
            hook(&mut core, "Stop", app, &block, sub_payload).unwrap();
            hook(&mut core, "Stop", app, &block, &json!({ *sess_key: "foreign-sess", "last_assistant_message": "Foreign turn" })).unwrap();
            assert_eq!(docket_of(&core, &block).as_deref(), Some(d.as_str()), "{app}: subagent must not release parent docket");
            assert_eq!(core.store.state(&d).unwrap().unwrap().prompts, 1, "{app}: subagent prompt must not be recorded");
            assert_eq!(core.agents.turns.get(&block).and_then(|t| t.message.as_deref()), Some("Turn done."), "{app}: foreign Stop must not overwrite turn");
        }
    }
}

#[cfg(test)]
pub(crate) mod run_tests;
