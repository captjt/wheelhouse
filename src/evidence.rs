//! Verify (milestone 4): what a docket's work rests on, and what needs your
//! attention beyond your asks.
//!
//! - **Evidence.** A docket with acceptance items in its intent can't be
//!   closed on what was said (DESIGN principle 4). Its done needs something
//!   witnessed (its required checks passed at its latest commit, or its PR
//!   merged) or checkable (its Linear issue completed, its review posted on
//!   GitHub). Without it, you can still close it on your word, with a
//!   reason, and the record says so.
//! - **Verdicts.** A checker's judgment is *said*, by the checker, and the
//!   record shows whether it came from a session other than the builder's.
//! - **Attention.** What's stuck, failing, held, or quiet, across dockets.

use serde_json::{Value, json};

use crate::hub::Core;
use crate::record::{DocketState, Entry};

/// Whether a docket's done needs evidence: its intent has acceptance items
/// (task boxes) to meet.
pub fn needs(st: &DocketState) -> bool {
    st.intent.as_ref().is_some_and(|i| {
        i.body.lines().any(|l| {
            let t = l.trim_start().trim_start_matches(['-', '*', '+']).trim_start();
            t.starts_with("[ ]") || t.starts_with("[x]") || t.starts_with("[X]")
        })
    })
}

/// What a docket's done can rest on, newest first: `{how, what, seq, at}`.
pub fn of(st: &DocketState, entries: &[(i64, Entry)]) -> Vec<Value> {
    let mut out = Vec::new();
    // Its required checks, all passing at one commit.
    let req: Vec<(&String, &crate::record::fold::CheckBrief)> = st.checks.iter().filter(|(_, c)| c.required).collect();
    if !req.is_empty() && req.iter().all(|(_, c)| c.ok) && req.windows(2).all(|w| w[0].1.head == w[1].1.head) {
        let head: String = req[0].1.head.chars().take(7).collect();
        let names: Vec<String> = req.iter().map(|(n, _)| format!("`{n}`")).collect();
        let at = req.iter().map(|(_, c)| c.at.clone()).max().unwrap_or_default();
        let seq = entries.iter().rev().find(|(_, e)| e.kind == "check" && e.data.get("reported_by").is_none()).map(|(s, _)| *s);
        out.push(json!({ "how": "witnessed", "what": format!("{} passed at {head}", names.join(", ")), "seq": seq, "at": at }));
    }
    for (seq, e) in entries.iter().rev() {
        let d = &e.data;
        let line = match (e.kind.as_str(), d["what"].as_str(), d["event"].as_str()) {
            ("observed", Some("build-event"), Some("merged")) => Some(("witnessed", format!("Its PR{} merged", d["pr"].as_i64().map(|n| format!(" #{n}")).unwrap_or_default()))),
            ("observed", Some("review-event"), Some("merged")) => Some(("witnessed", "The PR merged".to_string())),
            ("observed", Some("review-event"), Some("posted")) => Some(("witnessed", "The review posted".to_string())),
            ("link", _, _) if d["kind"] == "github-review" => Some(("checkable", "The review is on GitHub".to_string())),
            ("observed", Some("linear"), _) if d["issue"]["state_type"] == "completed" => {
                Some(("checkable", format!("{} is {} in Linear", d["issue"]["key"].as_str().unwrap_or("The issue"), d["issue"]["state"].as_str().unwrap_or("done"))))
            }
            _ => None,
        };
        if let Some((how, what)) = line
            && !out.iter().any(|o| o["what"] == what)
        {
            out.push(json!({ "how": how, "what": what, "seq": seq, "at": e.at }));
        }
    }
    out.extend(crate::control::checks::evidence_reports(st, entries));
    out
}

/// The docket page's Verify: its checks, its verdicts, and what its done
/// rests on.
pub fn view(core: &Core, st: &DocketState, entries: &[(i64, Entry)]) -> Value {
    let checks: Vec<Value> = {
        let mut last: std::collections::BTreeMap<String, Value> = Default::default();
        for (seq, e) in entries.iter().filter(|(_, e)| e.kind == "check") {
            let mut d = e.data.clone();
            d["seq"] = json!(seq);
            d["at"] = json!(e.at);
            // Witnessed, or said: a remote run's worker reported it (S1).
            d["mark"] = json!(crate::record::mark(e));
            if let Some(n) = d["name"].as_str() {
                last.insert(n.to_string(), d);
            }
        }
        last.into_values().collect()
    };
    let verdicts: Vec<Value> = entries
        .iter()
        .filter(|(_, e)| e.kind == "verdict")
        .map(|(seq, e)| {
            json!({
                "seq": seq, "at": e.at, "n": e.data["n"], "verdict": e.data["verdict"], "findings": e.data["findings"],
                "summary": e.body, "by": e.actor.id, "role": e.data["role"], "independent": e.data["independent"],
                "head": e.data["head"], "mark": crate::record::mark(e),
            })
        })
        .collect();
    let task = crate::build::get(core, &st.id).ok().flatten();
    let (repo, specs) = match &task {
        Some(t) => (Some(t.repo.clone()), core.build.specs(&t.repo).unwrap_or_default()),
        None => st.home_cwd().and_then(|c| core.build.repo_of(&crate::paths::expand(c))).map(|(r, s)| (Some(r), s)).unwrap_or_default(),
    };
    json!({
        "needs": needs(st),
        "evidence": of(st, entries),
        "checks": checks,
        "repo": repo,
        "configured": specs.iter().map(|s| json!({ "name": s.name, "run": s.run, "required": s.required })).collect::<Vec<_>>(),
        "running": crate::checks::running(&st.id),
        "verdicts": verdicts,
        "hold": st.hold,
        "closed_on": st.closed_on,
    })
}

/// What needs your attention beyond your asks, worst first.
pub fn attention(core: &Core, states: &[std::sync::Arc<DocketState>]) -> Vec<Value> {
    let now = time::OffsetDateTime::now_utc();
    let age = |at: &str| crate::time::parse(at).map(|t| (now - t).whole_seconds()).unwrap_or(0);
    let mut out: Vec<(u8, Value)> = Vec::new();
    for st in states {
        let mut push = |rank: u8, kind: &str, text: String| out.push((rank, json!({ "docket": st.id, "title": st.title, "kind": kind, "text": text, "at": st.updated_at })));
        if let Some(a) = core.build.attention.get(&st.id) {
            push(0, "build", format!("Build: {}", a.text));
        }
        if let Some(why) = &st.hold {
            push(2, "held", format!("On hold: {why}"));
        }
        if st.is_open() {
            // Required ones: an optional check only informs.
            let failing: Vec<&String> = st.checks.iter().filter(|(_, c)| !c.ok && c.required).map(|(n, _)| n).collect();
            if !failing.is_empty() {
                push(1, "failing", format!("Failing: {}", failing.iter().map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", ")));
            }
            let live = crate::agents::lead(core, st).and_then(|b| crate::agents::live(core, &b));
            if let Some(l) = &live
                && l.state == "working"
                && l.since.as_deref().is_some_and(|s| age(s) > 3600)
            {
                push(3, "long", format!("Working for {}h without finishing a turn", age(l.since.as_deref().unwrap_or("")) / 3600));
            }
            if live.is_none() && st.hold.is_none() && age(&st.updated_at) > 7 * 86400 {
                push(4, "quiet", format!("Nothing for {} days, and no agent on it", age(&st.updated_at) / 86400));
            }
        }
        if st.status == "done"
            && let Some(why) = &st.closed_on
            && st.ended_at.as_deref().is_some_and(|e| age(e) < 7 * 86400)
        {
            push(5, "word", format!("Closed on your word: {why}"));
        }
    }
    out.extend(remote_prompts(core, states).into_iter().map(|v| (0, v)));
    out.extend(quarantined(core, states).into_iter().map(|v| (1, v)));
    out.extend(quarantined_workers(core).into_iter().map(|v| (1, v)));
    // wh doctor's bad fleet lines that need an owner (§23.3, §24.2): a
    // worker silent a day, a duplicate Rex, a rotation stuck, a stream
    // stopped at a conflict.
    out.extend(crate::control::health::attention(core).into_iter().map(|v| (1, v)));
    for (key, a) in &core.review.attention {
        let d = crate::review::docket_of(core, key);
        out.push((0, json!({ "docket": d, "title": key, "kind": "review", "text": format!("Review of {key}: {}", a.text), "at": null })));
    }
    out.sort_by_key(|(r, _)| *r);
    out.into_iter().map(|(_, v)| v).collect()
}

fn last_heard(at: Option<&str>) -> String {
    let Some(at) = at.filter(|s| !s.is_empty()) else {
        return "last heard unknown".into();
    };
    let secs = crate::time::parse(at).map(|t| (time::OffsetDateTime::now_utc() - t).whole_seconds().max(0));
    match secs {
        Some(s) if s < 60 => format!("last heard {s}s ago"),
        Some(s) if s < 3600 => format!("last heard {}m ago", s / 60),
        Some(s) if s < 86400 => format!("last heard {}h ago", s / 3600),
        Some(s) => format!("last heard {}d ago", s / 86400),
        None => format!("last heard {at}"),
    }
}

/// A remote binding waiting on a permission prompt or blocked without an
/// answerable prompt (`control::live`, M2 Line 1, r1-S1, r1-S4, r1-N6):
/// one attention item per binding. Unreachable workers and unanswerable
/// blocked panes show without actions.
fn remote_prompts(core: &Core, states: &[std::sync::Arc<DocketState>]) -> Vec<Value> {
    use crate::execution::binding::BindingState;
    use crate::execution::state::AttemptPhase;
    use rusqlite::OptionalExtension;
    let c = core.store.conn();
    let mut views = core.live.all();
    views.sort_by_key(|(b, _)| *b);
    let mut out = Vec::new();
    for (binding, view) in views {
        let blocked = view.state.as_deref() == Some("blocked");
        if view.prompt.is_none() && !blocked {
            continue;
        }
        let Some(agent) = crate::control::live::agent(c, binding).ok().flatten() else { continue };
        if !matches!(agent.phase, AttemptPhase::Running | AttemptPhase::Waiting) {
            continue;
        }
        let Some(run) = crate::control::store::run(c, agent.run).ok().flatten() else { continue };
        if run.current_n != Some(agent.attempt.n) {
            continue;
        }
        let Some(row) = crate::control::store::binding(c, binding).ok().flatten() else { continue };
        if row.state == BindingState::Released {
            continue;
        }
        let Some(w) = crate::control::store::worker(c, agent.worker).ok().flatten() else { continue };
        if !matches!(w.state.as_str(), "active" | "draining") {
            continue;
        }
        let Some(st) = states.iter().find(|s| s.id == agent.docket) else { continue };
        let w_obs: Option<(String, Option<String>)> =
            c.query_row("SELECT obs_quality, last_seen_at FROM exec_workers WHERE worker_id = ?1", [agent.worker.hex()], |r| Ok((r.get(0)?, r.get(1)?))).optional().ok().flatten();
        let a_obs: Option<(String, Option<String>)> = c
            .query_row("SELECT obs_quality, obs_at FROM exec_attempts WHERE run_id = ?1 AND n = ?2", rusqlite::params![agent.run.hex(), agent.attempt.n], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()
            .ok()
            .flatten();
        let unreachable = w_obs.as_ref().is_some_and(|(q, _)| q == "unreachable") || a_obs.as_ref().is_some_and(|(q, _)| q == "unreachable");
        let heard_at = w_obs.as_ref().and_then(|(_, at)| at.as_deref()).or_else(|| a_obs.as_ref().and_then(|(_, at)| at.as_deref()));
        let alias = run.alias();
        let answerable_prompt = view.prompt.filter(|_| crate::approve::answers(&agent.app));
        if let Some(p) = answerable_prompt {
            let (text, actions) = if unreachable {
                let heard = last_heard(heard_at);
                let t = match p.words.as_deref().map(str::trim).filter(|w| !w.is_empty()) {
                    Some(words) => format!("{alias} on {} ({heard}) asks: {words}", agent.worker_label),
                    None => format!("{alias} on {} ({heard}) asks for permission", agent.worker_label),
                };
                (t, json!([]))
            } else {
                let t = match p.words.as_deref().map(str::trim).filter(|w| !w.is_empty()) {
                    Some(words) => format!("{alias} on {} asks: {words}", agent.worker_label),
                    None => format!("{alias} on {} asks for permission", agent.worker_label),
                };
                (t, json!(["approve", "deny"]))
            };
            out.push(json!({
                "kind": "prompt",
                "docket": agent.docket,
                "title": st.title,
                "run": agent.run.hex(),
                "alias": alias,
                "binding": binding.hex(),
                "generation": agent.generation,
                "worker": agent.worker_label,
                "prompt": {
                    "record": p.record,
                    "updated_at": p.updated_at,
                    "kind": p.kind,
                    "words": p.words,
                    "digest": p.digest.as_str(),
                },
                "text": text,
                "at": p.updated_at,
                "actions": actions,
            }));
        } else if blocked {
            let text = if unreachable {
                format!("{alias} on {} ({}) is waiting: answer it in its pane", agent.worker_label, last_heard(heard_at))
            } else {
                format!("{alias} on {} is waiting: answer it in its pane", agent.worker_label)
            };
            out.push(json!({
                "kind": "prompt",
                "docket": agent.docket,
                "title": st.title,
                "run": agent.run.hex(),
                "alias": alias,
                "binding": binding.hex(),
                "generation": agent.generation,
                "worker": agent.worker_label,
                "prompt": Value::Null,
                "text": text,
                "at": view.hook_at,
                "actions": [],
            }));
        }
    }
    out
}

/// A quarantined attempt waits on its owner (docs/fleet-v2.md §4.6, V8):
/// `{docket, kind: "quarantined", run, text, actions}`, one per attempt,
/// with Inspect, Retry (a new attempt) and Mark lost as the commands that
/// do them. The text says where it stalled (starting, or while uncertain)
/// or, for a conflict, why it's quarantined.
fn quarantined(core: &Core, states: &[std::sync::Arc<DocketState>]) -> Vec<Value> {
    let held = match crate::control::api::quarantined(core.store.conn()) {
        Ok(q) => q,
        Err(e) => {
            say!("runs: the quarantined attempts can't be read: {e:#}");
            return Vec::new();
        }
    };
    let mut out = Vec::new();
    for (r, a) in held {
        let Some(st) = states.iter().find(|s| s.id == r.docket) else { continue };
        let (run, attempt) = (r.alias(), format!("{}.{}", r.alias(), a.n));
        // V11b: stalled while stopping (its run canceled): its pane closed,
        // then resolved, or marked lost; a retry would start it again.
        if a.reason == Some(crate::execution::codes::ReasonCode::Stalled) && r.desired == crate::execution::state::Desired::Cancel && stalled_stopping(core, &r, &a) {
            out.push(json!({
                "docket": r.docket, "title": st.title, "kind": "quarantined", "run": r.run_id.hex(), "alias": run, "at": a.updated_at,
                "text": format!("{attempt} stalled while stopping: close its pane and resolve it, or mark it lost"),
                "actions": [format!("wh run show {run}"), format!("wh run resolve {run} --as canceled --reason TEXT"), format!("wh run mark-lost {run} --reason TEXT")],
            }));
            continue;
        }
        let text = match a.reason {
            Some(crate::execution::codes::ReasonCode::Stalled) => {
                let was = if stalled_uncertain(core, &r, &a) { "while uncertain" } else { "starting" };
                format!("{attempt} stalled {was}: inspect it, retry it, or mark it lost")
            }
            why => {
                let why = why.map(|w| crate::control::store::word(&w).replace('_', " ")).unwrap_or_else(|| "contradictory evidence".into());
                format!("{attempt} is quarantined ({why}): inspect it, retry it, or mark it lost")
            }
        };
        out.push(json!({
            "docket": r.docket, "title": st.title, "kind": "quarantined", "run": r.run_id.hex(), "alias": run, "text": text, "at": a.updated_at,
            "actions": [format!("wh run show {run}"), format!("wh run retry {run} --supersede"), format!("wh run mark-lost {run} --reason TEXT")],
        }));
    }
    out
}

/// A quarantined worker waits on its owner (Proto-S8): two machines
/// registering as one, or two workers driving one Rex. `{docket: null,
/// kind: "worker", worker, text, actions}`, one per worker, saying why
/// and that revoking it is the way out.
fn quarantined_workers(core: &Core) -> Vec<Value> {
    // Label, worker ID, when it changed, and the latest quarantine's reason.
    type Row = (String, String, String, Option<String>);
    let read = || -> anyhow::Result<Vec<Row>> {
        let c = core.store.conn();
        let mut st = c.prepare(
            "SELECT w.label, w.worker_id, w.updated_at,
                    (SELECT a.reason FROM exec_audit a WHERE a.action = 'quarantine' AND a.subject = 'worker:' || w.worker_id ORDER BY a.rowid DESC LIMIT 1)
             FROM exec_workers w WHERE w.state = 'quarantined' ORDER BY w.label",
        )?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    };
    match read() {
        Ok(rows) => rows
            .into_iter()
            .map(|(label, id, at, why)| {
                let why = why.unwrap_or_else(|| "contradictory evidence".into());
                json!({
                    "docket": null, "title": label, "kind": "worker", "worker": id, "at": at,
                    "text": format!("Worker {label} is quarantined ({why}): revoke it, then on each machine run wh worker leave --new-key and enroll it on its own"),
                    "actions": [format!("wh workers revoke {label} --reason TEXT"), "wh worker leave --new-key".to_string()],
                })
            })
            .collect(),
        Err(e) => {
            say!("workers: the quarantined workers can't be read: {e:#}");
            Vec::new()
        }
    }
}

/// Whether a stalled attempt stalled in Stopping (V11b): its A33 entry
/// says `was: stopping`. Read once per attempt revision, and kept.
fn stalled_stopping(core: &Core, r: &crate::control::store::RunRow, a: &crate::control::store::AttemptRow) -> bool {
    type Kept = std::collections::HashMap<crate::execution::ids::AttemptRef, (u64, bool)>;
    static KEPT: std::sync::OnceLock<std::sync::Mutex<Kept>> = std::sync::OnceLock::new();
    let me = a.attempt_ref();
    let kept = KEPT.get_or_init(Default::default);
    if let Some((rev, was)) = kept.lock().unwrap_or_else(|e| e.into_inner()).get(&me)
        && *rev == a.revision
    {
        return *was;
    }
    let run = r.run_id.hex();
    let was = core.store.entries(&r.docket).ok().is_some_and(|entries| {
        entries
            .iter()
            .rev()
            .filter_map(|s| s.entry().ok())
            .find(|e| e.kind == "observed" && e.data["event"] == "quarantined" && e.data["run"] == run.as_str() && e.data["attempt"].as_u64() == Some(a.n as u64))
            .is_some_and(|e| e.data["was"] == "stopping")
    });
    let mut kept = kept.lock().unwrap_or_else(|e| e.into_inner());
    if kept.len() >= 4096 {
        kept.clear();
    }
    kept.insert(me, (a.revision, was));
    was
}

/// Whether a stalled attempt was uncertain when it stalled (A33 leaves
/// Starting or Unknown), worked out cheaply (review r1, E4). A33 clears
/// `prior_phase`, so the row alone can't always tell.
/// - An attempt whose binding went live ran, and can only have stalled
///   Unknown (it can't go back to Starting). That's the common case, and
///   it reads only its binding.
/// - One that never ran stalled either Starting or Unknown with prior
///   Starting (a lost create reply). Only its record tells: its last `run
///   uncertain` against its last `run reconciled`. That's read once per
///   attempt revision, and kept.
fn stalled_uncertain(core: &Core, r: &crate::control::store::RunRow, a: &crate::control::store::AttemptRow) -> bool {
    use crate::execution::binding::BindingState;
    let me = a.attempt_ref();
    if let Ok(Some(b)) = crate::control::store::binding_of(core.store.conn(), me)
        && matches!(b.state, BindingState::Live | BindingState::Stale)
    {
        return true;
    }
    type Kept = std::collections::HashMap<crate::execution::ids::AttemptRef, (u64, bool)>;
    static KEPT: std::sync::OnceLock<std::sync::Mutex<Kept>> = std::sync::OnceLock::new();
    let kept = KEPT.get_or_init(Default::default);
    if let Some((rev, was)) = kept.lock().unwrap_or_else(|e| e.into_inner()).get(&me)
        && *rev == a.revision
    {
        return *was;
    }
    let run = r.run_id.hex();
    let was = core.store.entries(&r.docket).ok().is_some_and(|entries| {
        entries
            .iter()
            .rev()
            .filter_map(|s| s.entry().ok())
            .filter(|e| e.kind == "observed" && e.data["what"] == "run" && e.data["run"] == run.as_str() && e.data["attempt"].as_u64() == Some(a.n as u64))
            .find_map(|e| match e.data["event"].as_str() {
                Some("uncertain") => Some(true),
                Some("reconciled") => Some(false),
                _ => None,
            })
            .unwrap_or(false)
    });
    let mut kept = kept.lock().unwrap_or_else(|e| e.into_inner());
    // Quarantined attempts are few: this only bounds a hub that runs for years.
    if kept.len() >= 4096 {
        kept.clear();
    }
    kept.insert(me, (a.revision, was));
    was
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::entry::Actor;
    use crate::record::fold::CheckBrief;

    fn e(kind: &str, data: Value) -> Entry {
        Entry {
            v: 1,
            docket: "D-1".into(),
            kind: kind.into(),
            at: "2026-11-18T01:00:00Z".into(),
            actor: Actor { typ: "hub".into(), id: "hub@local".into(), extra: Default::default() },
            body: None,
            data,
            blobs: vec![],
            replaces: None,
        }
    }

    /// V8, §4.6 (stalled.json): a quarantined attempt is an attention item
    /// with its three actions, in `wh attention`'s list and the Inbox's;
    /// it says it stalled while uncertain, or starting; it's gone once the
    /// attempt is marked lost.
    /// Review m1-d1 r3a (M2-E's line 3): a quarantined run's attention
    /// item carries its alias beside its ID, so the web and the phone show
    /// it with no second read.
    #[test]
    fn r4_a_quarantined_runs_attention_item_names_its_alias() {
        let mut c = crate::control::admit::tests::core();
        let (acc, _) = crate::control::api::tests::quarantined(&mut c, "d799ea38df6c4621924c0e6580551bf0", "block:136");
        let states = c.store.states().unwrap();
        let item = attention(&c, &states).into_iter().find(|a| a["kind"] == "quarantined").unwrap();
        assert_eq!((item["run"].as_str(), item["alias"].as_str()), (Some(acc.run.hex().as_str()), Some(acc.alias.as_str())));
    }

    #[test]
    fn a_quarantined_attempt_needs_its_owner() {
        use crate::control::admit::tests::{core, registered};
        use crate::control::api::tests::{quarantined, to_phase};
        use crate::execution::codes::ReasonCode;
        use crate::execution::transition::{Actor, Event};
        let f: Value = serde_json::from_str(&std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/execution/v1/api/stalled.json")).unwrap()).unwrap();
        let mut c = core();
        let (acc, _) = quarantined(&mut c, "d799ea38df6c4621924c0e6580551bf0", "block:133");
        let states = c.store.states().unwrap();
        let items: Vec<Value> = attention(&c, &states).into_iter().filter(|a| a["kind"] == "quarantined").collect();
        let mut want = f["steps"][1]["attention"].clone();
        let alias = acc.alias.clone();
        want["docket"] = json!(acc.docket);
        want["run"] = json!(acc.run.hex());
        want["text"] = json!(want["text"].as_str().unwrap().replace("D-61/r1", &alias));
        want["actions"] = json!(want["actions"].as_array().unwrap().iter().map(|a| a.as_str().unwrap().replace("D-61/r1", &alias)).collect::<Vec<_>>());
        let got = &items[0];
        for k in ["docket", "kind", "run", "text", "actions"] {
            assert_eq!(got[k], want[k], "{k}");
        }
        assert_eq!(items.len(), 1);

        // Stalled while starting: registered, never started, then A33.
        let mut c = core();
        let (acc2, me2, _, _) = registered(&mut c, "e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1", "block:8");
        to_phase(&mut c, me2, Event::Stalled, Actor::Control, ReasonCode::Stalled);
        let states = c.store.states().unwrap();
        let a = attention(&c, &states).into_iter().find(|a| a["kind"] == "quarantined").unwrap();
        assert_eq!(a["text"], format!("{}.1 stalled starting: inspect it, retry it, or mark it lost", acc2.alias));
        // A conflict says so.
        let mut c = core();
        let (acc3, me3, _, _) = registered(&mut c, "e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2", "block:9");
        to_phase(&mut c, me3, Event::Conflict, Actor::Observer, ReasonCode::IdentityConflict);
        let states = c.store.states().unwrap();
        let a = attention(&c, &states).into_iter().find(|a| a["kind"] == "quarantined").unwrap();
        assert_eq!(a["text"], format!("{}.1 is quarantined (identity conflict): inspect it, retry it, or mark it lost", acc3.alias));
    }

    /// E4 (review r1): the stall's text comes from the attempt's own rows
    /// where they can tell, and its record is read at most once per
    /// attempt revision, not on every `/api/state`. With the docket's
    /// entries gone from the store after the first look:
    /// - an attempt that ran still reads "stalled while uncertain", from
    ///   its live binding;
    /// - one that never ran (its create's reply lost, A9) still reads what
    ///   its record said the first time.
    #[test]
    fn the_stall_text_doesnt_read_the_record_each_time() {
        use crate::control::admit::tests::{core, last_bind, offer, send, spec_a, submission};
        use crate::control::api::tests::{quarantined, to_phase};
        use crate::execution::codes::ReasonCode;
        use crate::execution::transition::{Actor, Event};
        use crate::execution::wire::EventBody;
        let texts = |c: &Core| -> Vec<String> {
            let states = c.store.states().unwrap();
            attention(c, &states).into_iter().filter(|a| a["kind"] == "quarantined").map(|a| a["text"].as_str().unwrap().to_string()).collect()
        };
        let forget = |c: &Core, docket: &str| {
            c.store.conn().execute("DELETE FROM entries WHERE docket = ?1", [docket]).unwrap();
            assert!(c.store.entries(docket).unwrap().is_empty());
        };

        let mut c = core();
        let (acc, _) = quarantined(&mut c, "e4000000000000000000000000000001", "block:133");
        forget(&c, &acc.docket);
        assert_eq!(texts(&c), [format!("{}.1 stalled while uncertain: inspect it, retry it, or mark it lost", acc.alias)], "from its live binding");

        let mut c = core();
        let acc = crate::control::accept::submit_in(&mut c, &submission(spec_a(), "e4000000000000000000000000000002")).unwrap();
        let a = offer(&mut c, acc.run);
        let me = a.attempt_ref();
        send(&mut c, me, &[EventBody::Reserved { offer: a.offer_id.unwrap(), workspace: None }, EventBody::Prepared { cwd: "/Users/you/git/api".into(), head: None, tree: None }]);
        let bind = last_bind(&c, me);
        send(&mut c, me, &[EventBody::CreateUncertain { binding: bind.binding, why: "lost".into() }]);
        to_phase(&mut c, me, Event::Stalled, Actor::Control, ReasonCode::Stalled);
        let want = [format!("{}.1 stalled while uncertain: inspect it, retry it, or mark it lost", acc.alias)];
        assert_eq!(texts(&c), want, "its record, the first time");
        forget(&c, &acc.docket);
        assert_eq!(texts(&c), want, "kept, not read again");
    }

    #[test]
    fn done_rests_on_what_was_witnessed_or_can_be_checked() {
        let mut st = DocketState::default();
        assert!(!needs(&st));
        st.intent = Some(crate::record::fold::IntentRef { body: "Retries.\n\n## Acceptance\n- [ ] A 5xx retries".into(), ..Default::default() });
        assert!(needs(&st));
        assert!(of(&st, &[]).is_empty(), "said isn't evidence");
        st.checks.insert("test".into(), CheckBrief { ok: true, head: "abc1234ff".into(), at: "t".into(), required: true });
        st.checks.insert("lint".into(), CheckBrief { ok: false, head: "abc1234ff".into(), at: "t".into(), required: false });
        let ev = of(&st, &[]);
        assert_eq!(ev[0]["what"], "`test` passed at abc1234", "an optional check's failure doesn't count against it");
        st.checks.insert("test".into(), CheckBrief { ok: false, head: "abc1234ff".into(), at: "t".into(), required: true });
        let entries = vec![
            (5, e("observed", json!({ "what": "build-event", "event": "merged", "pr": 45 }))),
            (6, e("observed", json!({ "what": "linear", "issue": { "key": "ENG-7", "state": "Done", "state_type": "completed" } }))),
        ];
        let ev = of(&st, &entries);
        let whats: Vec<&str> = ev.iter().filter_map(|x| x["what"].as_str()).collect();
        assert_eq!(whats, vec!["ENG-7 is Done in Linear", "Its PR #45 merged"]);
        assert_eq!(ev[0]["how"], "checkable");
    }

    /// §26.7 (M4-G, M4-F line 1): `evidence::of` includes reported check
    /// `said` lines with the three repeat states and never promotes them to
    /// `witnessed` or `checkable`.
    #[test]
    fn reported_checks_appear_as_said_with_repeat_state() {
        let head = "4a5b6c7890123456789012345678901234567890";
        let report = e(
            "observed",
            json!({
                "what": "check-report",
                "name": "test",
                "head": head,
                "ok": true,
                "dirty": false,
                "reported_by": { "worker": "11".repeat(16), "label": "mbp" },
            }),
        );
        let mut st = DocketState::default();
        // Not repeated yet.
        let ev = of(&st, &[(10, report.clone())]);
        assert_eq!(ev.len(), 1);
        assert_eq!((ev[0]["how"].as_str(), ev[0]["what"].as_str()), (Some("said"), Some("`test` passed on mbp at 4a5b6c7, not repeated here yet")));

        // Repeated here and failed.
        st.checks.insert("test".into(), CheckBrief { ok: false, head: head.into(), at: "t2".into(), required: true });
        let ev = of(&st, &[(10, report.clone())]);
        assert_eq!(ev.len(), 1);
        assert_eq!((ev[0]["how"].as_str(), ev[0]["what"].as_str()), (Some("said"), Some("`test` passed on mbp at 4a5b6c7, failed here")));

        // Repeated here and passed: witnessed line plus the said report line.
        st.checks.insert("test".into(), CheckBrief { ok: true, head: head.into(), at: "t3".into(), required: true });
        let ev = of(&st, &[(10, report)]);
        assert_eq!(ev.len(), 2);
        assert_eq!((ev[0]["how"].as_str(), ev[0]["what"].as_str()), (Some("witnessed"), Some("`test` passed at 4a5b6c7")));
        assert_eq!((ev[1]["how"].as_str(), ev[1]["what"].as_str()), (Some("said"), Some("`test` passed on mbp at 4a5b6c7")));
    }
}
