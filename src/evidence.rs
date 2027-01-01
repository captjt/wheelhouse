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

/// Whether a record entry is a check run (either hub-witnessed `check` or
/// worker-reported `observed` `check-report`).
fn is_check_entry(e: &Entry) -> bool {
    e.kind == "check" || (e.kind == "observed" && e.data["what"] == "check-report")
}

/// The docket page's Verify: its checks, its verdicts, and what its done
/// rests on.
pub fn view(core: &Core, st: &DocketState, entries: &[(i64, Entry)]) -> Value {
    let task = crate::build::get(core, &st.id).ok().flatten();
    let (repo, specs) = match &task {
        Some(t) => (Some(t.repo.clone()), core.build.specs(&t.repo).unwrap_or_default()),
        None => st.home_cwd().and_then(|c| core.build.repo_of(&crate::paths::expand(c))).map(|(r, s)| (Some(r), s)).unwrap_or_default(),
    };
    let checks: Vec<Value> = {
        let mut last: std::collections::BTreeMap<String, Value> = Default::default();
        for (seq, e) in entries.iter().filter(|(_, e)| is_check_entry(e)) {
            let mut d = e.data.clone();
            let mark = crate::record::mark(e);
            d["seq"] = json!(seq);
            d["at"] = json!(e.at);
            // Witnessed, or said: a remote run's worker reported it.
            d["mark"] = json!(mark);
            if d["output_missing"] == true {
                d["output"] = Value::Null;
            }
            let Some(name) = d["name"].as_str().map(str::to_string) else { continue };
            let spec = specs.iter().find(|s| s.name == name);
            if d.get("command").is_none_or(Value::is_null)
                && let Some(spec) = spec
            {
                d["command"] = json!(spec.run);
            }
            if d.get("required").is_none_or(Value::is_null) {
                d["required"] = json!(spec.is_none_or(|s| s.required));
            }
            // Don't let a worker-reported (`said`) check overwrite a hub-witnessed
            // check for the exact same commit and cleanliness state.
            let keep_witnessed = last.get(&name).is_some_and(|prev| {
                prev["mark"] == "witnessed" && mark == "said" && prev["head"] == d["head"] && prev["dirty"].as_bool().unwrap_or(false) == d["dirty"].as_bool().unwrap_or(false)
            });
            if !keep_witnessed {
                last.insert(name, d);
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

/// Active Fleet v2 remote bindings grouped by docket: whether any non-ended
/// remote binding is live on an active/draining worker, plus the oldest
/// `working` start timestamp (`(worker_label, since)`) seen in `core.live`.
struct RemoteActivity {
    /// Dockets with at least one active remote binding.
    active: std::collections::HashSet<String>,
    /// Longest-working remote binding per docket: `(worker_label, working_since)`.
    working: std::collections::HashMap<String, (String, String)>,
}

fn remote_activity(core: &Core) -> RemoteActivity {
    let mut out = RemoteActivity { active: Default::default(), working: Default::default() };
    let c = core.store.conn();
    let Ok(mut st) = c.prepare(
        "SELECT b.binding_id, r.docket, a.phase, w.label
         FROM exec_bindings b
         JOIN exec_runs r ON r.run_id = b.run_id
         JOIN exec_attempts a ON a.run_id = b.run_id AND a.n = b.n
         JOIN exec_workers w ON w.worker_id = b.worker_id
         WHERE r.current_n = b.n
           AND b.state <> 'released'
           AND a.kind = 'remote'
           AND a.phase <> 'ended'
           AND w.state IN ('active', 'draining')",
    ) else {
        return out;
    };
    let rows: Vec<(String, String, String, String)> =
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).ok().map(|it| it.filter_map(Result::ok).collect()).unwrap_or_default();
    for (bid_hex, docket, phase, worker_label) in rows {
        out.active.insert(docket.clone());
        if !matches!(phase.as_str(), "running" | "waiting") {
            continue;
        }
        let Ok(bid) = crate::execution::ids::BindingId::parse(&bid_hex) else { continue };
        let Some(view) = core.live.get(bid) else { continue };
        if view.state.as_deref() != Some("working") {
            continue;
        }
        let Some(since) = view.state_since.as_deref().or(view.hook_at.as_deref()) else { continue };
        let replace = out.working.get(&docket).is_none_or(|(_, cur)| since < cur.as_str());
        if replace {
            out.working.insert(docket, (worker_label, since.to_string()));
        }
    }
    out
}

/// What needs your attention beyond your asks, worst first.
pub fn attention(core: &Core, states: &[std::sync::Arc<DocketState>]) -> Vec<Value> {
    let now = time::OffsetDateTime::now_utc();
    let age = |at: &str| crate::time::parse(at).map(|t| (now - t).whole_seconds()).unwrap_or(0);
    let remote = remote_activity(core);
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
            let has_remote = remote.active.contains(&st.id);
            let mut long_emitted = false;
            if let Some(l) = &live
                && l.state == "working"
                && l.since.as_deref().is_some_and(|s| age(s) > 3600)
            {
                push(3, "long", format!("Working for {}h without finishing a turn", age(l.since.as_deref().unwrap_or("")) / 3600));
                long_emitted = true;
            }
            if !long_emitted
                && let Some((worker_label, since)) = remote.working.get(&st.id)
                && age(since) > 3600
            {
                let hrs = age(since) / 3600;
                let text = if worker_label.is_empty() {
                    format!("Working for {hrs}h without finishing a turn")
                } else {
                    format!("Working on {worker_label} for {hrs}h without finishing a turn")
                };
                push(3, "long", text);
            }
            if live.is_none() && !has_remote && st.hold.is_none() && age(&st.updated_at) > 7 * 86400 {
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
    // wh doctor's bad fleet lines that need an owner: a
    // worker silent a day, a duplicate Rex, a rotation stuck, a stream
    // stopped at a conflict.
    out.extend(crate::control::health::attention(core).into_iter().map(|v| (1, v)));
    // Budget warning markers (set once per docket by budget guardrail enforcement).
    let budget_warned: std::collections::HashMap<String, String> = core
        .store
        .conn()
        .prepare("SELECT k, v FROM meta WHERE k LIKE 'budget.warned.%'")
        .ok()
        .and_then(|mut st| {
            st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .ok()
                .map(|rows| rows.filter_map(Result::ok).filter_map(|(k, v)| k.strip_prefix("budget.warned.").map(|d| (d.to_string(), v))).collect())
        })
        .unwrap_or_default();
    for st in states {
        if !st.is_open() {
            continue;
        }
        if let Some(h) = st.hold.as_deref().filter(|h| h.starts_with("budget_exceeded")) {
            out.push((1, json!({ "docket": st.id, "title": st.title, "kind": "budget", "text": format!("{} held ({h})", st.id), "at": st.updated_at })));
        } else if let Some(at) = budget_warned.get(&st.id) {
            out.push((2, json!({ "docket": st.id, "title": st.title, "kind": "budget", "text": format!("{} reached its budget warning threshold", st.id), "at": at })));
        }
    }
    // Publisher alerts, stuck/unknown/waiting
    // effects, and parked or stuck lineages.
    out.extend(effect_attention(core, states));
    out.extend(lineage_attention(core, states));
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
/// answerable prompt (`control::live`):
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
            let mut prompt_json = json!({
                "record": p.record,
                "updated_at": p.updated_at,
                "kind": p.kind,
                "words": p.words,
                "digest": p.digest.as_str(),
            });
            if !p.options.is_empty() {
                prompt_json["options"] = json!(p.options);
            }
            out.push(json!({
                "kind": "prompt",
                "docket": agent.docket,
                "title": st.title,
                "run": agent.run.hex(),
                "alias": alias,
                "binding": binding.hex(),
                "generation": agent.generation,
                "worker": agent.worker_label,
                "prompt": prompt_json,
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

/// A quarantined attempt waits on its owner:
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
        // Stalled while stopping (its run canceled): its pane closed,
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

/// A quarantined worker waits on its owner: two machines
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

/// Milliseconds from `at` to `now` (both RFC 3339).
fn age_ms(at: &str, now: &str) -> Option<i64> {
    Some(((crate::time::parse(now)? - crate::time::parse(at)?).whole_milliseconds()) as i64)
}

/// Short duration in plain English: `45 s`, `12 min`, `3 h`, `2 days`.
fn span_ms(ms: i64) -> String {
    match ms.max(0) / 1000 {
        s if s < 120 => format!("{s} s"),
        s if s < 2 * 3600 => format!("{} min", s / 60),
        s if s < 2 * 86_400 => format!("{} h", s / 3600),
        s => format!("{} days", s / 86_400),
    }
}

fn effect_noun(kind: crate::execution::effect::EffectKind, target: &str) -> String {
    use crate::execution::effect::EffectKind;
    match kind {
        EffectKind::PrCreate => "PR".into(),
        EffectKind::Push => format!("push ({target})"),
        EffectKind::ReviewPost => format!("review ({target})"),
        EffectKind::CommentReply => format!("comment reply ({target})"),
        EffectKind::IssueComment => format!("comment ({target})"),
        EffectKind::ReviewersRequest => format!("reviewer request ({target})"),
    }
}

fn split_op_key_version(op_key: &str) -> Option<(&str, u32)> {
    let (base, tail) = op_key.rsplit_once(":v")?;
    let ver: u32 = tail.parse().ok()?;
    Some((base, ver))
}

type EffectAttentionRow = (String, String, String, String, String, String, u32, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>, String, String);

fn effect_attention_rows(c: &rusqlite::Connection, states: &[std::sync::Arc<DocketState>]) -> rusqlite::Result<Vec<EffectAttentionRow>> {
    let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<EffectAttentionRow> {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?, r.get(12)?, r.get(13)?))
    };
    let mut rows: Vec<EffectAttentionRow> = {
        let mut st = c.prepare(
            "SELECT effect_id, op_key, kind, docket, target, state, sends, reason, detail, parent, sent_at, absence_proved_at, updated_at, created_at
             FROM exec_effects
             WHERE state IN ('proposed', 'sending', 'unknown')",
        )?;
        st.query_map([], map_row)?.filter_map(Result::ok).collect()
    };
    // Bound `failed` and `invalidated` reads to open dockets via `exec_effects_docket`
    // so closed-docket history is never scanned under the hub lock.
    let open_dockets: Vec<&str> = states.iter().filter(|s| s.is_open()).map(|s| s.id.as_str()).collect();
    if !open_dockets.is_empty() {
        let mut st = c.prepare(
            "SELECT effect_id, op_key, kind, docket, target, state, sends, reason, detail, parent, sent_at, absence_proved_at, updated_at, created_at
             FROM exec_effects
             WHERE docket = ?1 AND state IN ('failed', 'invalidated')",
        )?;
        for docket in open_dockets {
            rows.extend(st.query_map([docket], map_row)?.filter_map(Result::ok));
        }
    }
    rows.sort_by(|a, b| a.13.cmp(&b.13).then_with(|| a.0.cmp(&b.0)));
    Ok(rows)
}

const EFFECT_VERSION_SQL: &str = "SELECT op_key FROM exec_effects WHERE op_key >= ?1 AND op_key < ?2";

fn max_versions_for_bases<'a>(c: &rusqlite::Connection, bases: impl IntoIterator<Item = &'a str>) -> std::collections::HashMap<String, u32> {
    let mut max_ver = std::collections::HashMap::new();
    let Ok(mut st) = c.prepare(EFFECT_VERSION_SQL) else {
        return max_ver;
    };
    for base in bases {
        let lo = format!("{base}:v");
        let hi = format!("{base}:w");
        if let Ok(iter) = st.query_map([&lo, &hi], |r| r.get::<_, String>(0)) {
            for key in iter.flatten() {
                if let Some((kbase, v)) = split_op_key_version(&key)
                    && kbase == base
                {
                    let entry = max_ver.entry(base.to_string()).or_insert(0);
                    if v > *entry {
                        *entry = v;
                    }
                }
            }
        }
    }
    max_ver
}

/// Publisher-level alerts (sign-in expired,
/// rate-limited, gh socket refusal, persistent local failure), stuck `sending`
/// rows past the 60 s deadline, `unknown` effects older than 10 min (or at
/// `MAX_SENDS` with absence proved), `proposed` root effects waiting on the
/// owner, and `failed`/`invalidated` effects waiting for retry.
fn effect_attention(core: &Core, states: &[std::sync::Arc<DocketState>]) -> Vec<(u8, Value)> {
    use crate::control::publisher::AlertKind;
    use crate::execution::effect::{EffectKind, EffectState, MAX_SENDS};

    let mut out = Vec::new();
    let c = core.store.conn();
    let now = core.clock.wall();

    if let Ok(cid) = crate::control::store::control_id(c) {
        for alert in crate::control::publisher::attention_for(cid) {
            let (rank, alert_key, actions) = match alert.kind {
                AlertKind::AuthExpired => (0u8, "auth_expired", vec!["gh auth login".to_string()]),
                AlertKind::RateLimit => (1u8, "rate_limit", vec!["wh effect ls".to_string()]),
                AlertKind::GhSocket => {
                    let dir = crate::paths::tilde(&crate::control::publisher::push::gh_config_dir(&crate::paths::state_dir()).to_string_lossy());
                    (0u8, "gh_socket", vec!["wh up".to_string(), format!("inspect {dir}")])
                }
                AlertKind::LocalFailure => (0u8, "local_failure", vec!["wh logs".to_string()]),
                AlertKind::BootFailed => (0u8, "boot_failed", vec!["wh logs".to_string(), "wh up".to_string()]),
            };
            out.push((
                rank,
                json!({
                    "docket": null,
                    "title": "Publisher",
                    "kind": "effect",
                    "alert": alert_key,
                    "text": alert.text,
                    "at": alert.since,
                    "actions": actions,
                }),
            ));
        }
    }

    let rows = match effect_attention_rows(c, states) {
        Ok(r) => r,
        Err(e) => {
            say!("effects: attention items can't be read: {e:#}");
            return out;
        }
    };

    if rows.is_empty() {
        return out;
    }

    // Track highest version only for bases of failed/invalidated rows (bounded
    // index range lookup, no full-table scan under lock).
    let version_bases: std::collections::HashSet<&str> =
        rows.iter().filter(|r| matches!(r.5.as_str(), "failed" | "invalidated")).filter_map(|r| split_op_key_version(&r.1).map(|(base, _)| base)).collect();
    let max_ver = if version_bases.is_empty() { std::collections::HashMap::new() } else { max_versions_for_bases(c, version_bases) };

    let proposed_ids: std::collections::HashSet<&str> = rows.iter().filter(|r| r.5 == "proposed").map(|r| r.0.as_str()).collect();

    for (id, op_key, kind_s, docket, target, state_s, sends, reason, detail, parent, sent_at, absence_proved_at, updated_at, _created_at) in &rows {
        let Ok(kind) = crate::control::store::parse::<EffectKind>(kind_s) else { continue };
        let Ok(state) = crate::control::store::parse::<EffectState>(state_s) else { continue };
        let st_opt = states.iter().find(|s| s.id == *docket);
        let docket_closed = st_opt.is_some_and(|s| !s.is_open());
        let title = st_opt.map(|s| s.title.as_str()).unwrap_or(docket.as_str());
        let short = &id[..id.len().min(8)];
        let permitted = crate::control::views::effect_permitted(state, *sends, absence_proved_at.as_deref());
        let superseded = split_op_key_version(op_key).is_some_and(|(base, ver)| max_ver.get(base).copied().unwrap_or(ver) > ver);

        match state {
            EffectState::Sending => {
                let since = sent_at.as_deref().unwrap_or(updated_at.as_str());
                let Some(age) = age_ms(since, &now).filter(|a| *a >= 2 * 60 * 1000) else { continue };
                let text = format!("{docket}'s {} has been sending for {} (past the 60 s deadline): inspect it or restart the hub.", effect_noun(kind, target), span_ms(age));
                out.push((
                    0,
                    json!({
                        "docket": docket, "title": title, "kind": "effect", "effect": id, "state": state_s,
                        "op_key": op_key, "effect_kind": kind_s, "target": target, "permitted": permitted,
                        "text": text, "at": since, "actions": [format!("wh effect show {short}")],
                    }),
                ));
            }
            EffectState::Unknown => {
                let since = sent_at.as_deref().unwrap_or(updated_at.as_str());
                let at_cap_absent = *sends >= MAX_SENDS && absence_proved_at.is_some();
                let over_10m = age_ms(since, &now).is_some_and(|a| a >= 10 * 60 * 1000);
                if !at_cap_absent && !over_10m {
                    continue;
                }
                let text = if at_cap_absent {
                    format!("{docket}'s {} wasn't found on GitHub after {sends} tries. Retry or resolve it.", effect_noun(kind, target))
                } else {
                    match kind {
                        EffectKind::PrCreate => format!("{docket}'s PR may have opened: GitHub didn't answer. Look, then resolve it."),
                        EffectKind::Push => format!("{docket}'s push ({target}) may have landed: GitHub didn't answer. Look, then resolve it."),
                        EffectKind::ReviewPost => format!("{docket}'s review ({target}) may have posted: GitHub didn't answer. Look, then resolve it."),
                        EffectKind::CommentReply => format!("{docket}'s comment reply ({target}) may have posted: GitHub didn't answer. Look, then resolve it."),
                        EffectKind::IssueComment => format!("{docket}'s comment ({target}) may have posted: GitHub didn't answer. Look, then resolve it."),
                        EffectKind::ReviewersRequest => format!("{docket}'s reviewer request ({target}) may have gone through: GitHub didn't answer. Look, then resolve it."),
                    }
                };
                let mut actions =
                    vec![format!("wh effect show {short}"), format!("wh effect lookup {short}"), format!("wh effect resolve {short} --as confirmed|failed --reason TEXT")];
                if at_cap_absent {
                    actions.push(format!("wh effect retry {short}"));
                }
                out.push((
                    0,
                    json!({
                        "docket": docket, "title": title, "kind": "effect", "effect": id, "state": state_s,
                        "op_key": op_key, "effect_kind": kind_s, "target": target, "permitted": permitted,
                        "text": text, "at": since, "actions": actions,
                    }),
                ));
            }
            EffectState::Proposed => {
                if docket_closed {
                    continue;
                }
                if parent.as_deref().is_some_and(|p| proposed_ids.contains(p)) {
                    continue;
                }
                let text = format!("{docket}'s {} is waiting for approval.", effect_noun(kind, target));
                out.push((
                    1,
                    json!({
                        "docket": docket, "title": title, "kind": "effect", "effect": id, "state": state_s,
                        "op_key": op_key, "effect_kind": kind_s, "target": target, "permitted": permitted,
                        "text": text, "at": updated_at,
                        "actions": [format!("wh effect show {short}"), format!("wh effect authorize {short}"), format!("wh effect deny {short}")],
                    }),
                ));
            }
            EffectState::Failed => {
                if docket_closed || superseded || reason.as_deref() == Some("retried") {
                    continue;
                }
                let suffix = detail
                    .as_deref()
                    .map(str::trim)
                    .filter(|d| !d.is_empty())
                    .map(|d| format!(": {d}"))
                    .or_else(|| reason.as_deref().map(|r| format!(": {}", r.replace('_', " "))))
                    .unwrap_or_default();
                let text = format!("{docket}'s {} failed{suffix}.", effect_noun(kind, target));
                out.push((
                    1,
                    json!({
                        "docket": docket, "title": title, "kind": "effect", "effect": id, "state": state_s,
                        "op_key": op_key, "effect_kind": kind_s, "target": target, "permitted": permitted,
                        "text": text, "at": updated_at,
                        "actions": [format!("wh effect show {short}"), format!("wh effect retry {short}")],
                    }),
                ));
            }
            EffectState::Invalidated => {
                if docket_closed || superseded || matches!(reason.as_deref(), Some("newer_version" | "draft_changed" | "docket_closed" | "head_moved" | "parent_failed")) {
                    continue;
                }
                let text = if reason.as_deref() == Some("branch_moved") {
                    format!("{docket}'s {} was invalidated: branch moved on GitHub. Look, then retry.", effect_noun(kind, target))
                } else {
                    let why = detail
                        .as_deref()
                        .map(str::trim)
                        .filter(|d| !d.is_empty())
                        .map(|d| format!(": {d}"))
                        .or_else(|| reason.as_deref().map(|r| format!(": {}", r.replace('_', " "))))
                        .unwrap_or_default();
                    format!("{docket}'s {} was invalidated{why}.", effect_noun(kind, target))
                };
                out.push((
                    1,
                    json!({
                        "docket": docket, "title": title, "kind": "effect", "effect": id, "state": state_s,
                        "op_key": op_key, "effect_kind": kind_s, "target": target, "permitted": permitted,
                        "text": text, "at": updated_at,
                        "actions": [format!("wh effect show {short}"), format!("wh effect retry {short}")],
                    }),
                ));
            }
            EffectState::Authorized | EffectState::Confirmed | EffectState::Denied => {}
        }
    }

    out
}

/// Parked lineages and moving lineages stuck over 10 min
/// without restoring on a worker.
fn lineage_attention(core: &Core, states: &[std::sync::Arc<DocketState>]) -> Vec<(u8, Value)> {
    let mut out = Vec::new();
    let c = core.store.conn();
    let now = core.clock.wall();
    type Row = (String, String, Option<String>, Option<String>, String, Option<String>, String);
    let rows: Vec<Row> = match c.prepare(
        "SELECT l.lineage, l.docket, l.worker_id, w.label, l.state, l.reason, l.updated_at
         FROM exec_lineages l LEFT JOIN exec_workers w ON w.worker_id = l.worker_id
         WHERE l.state IN ('parked', 'moving')
         ORDER BY l.updated_at, l.lineage",
    ) {
        Ok(mut st) => st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))
            .ok()
            .map(|iter| iter.filter_map(Result::ok).collect())
            .unwrap_or_default(),
        Err(e) => {
            say!("lineages: attention items can't be read: {e:#}");
            return out;
        }
    };
    for (lineage, docket, worker_id, label, state, reason, updated_at) in rows {
        let title = states.iter().find(|s| s.id == docket).map(|s| s.title.as_str()).unwrap_or(docket.as_str());
        if state == "parked" {
            let why = reason.as_deref().map(|r| r.replace('_', " ")).unwrap_or_else(|| "checkpoint incomplete".into());
            let text = if worker_id.is_some() {
                let home = label.as_deref().filter(|l| !l.is_empty()).unwrap_or("its home worker");
                format!("{lineage} is parked ({why}): wait for {home} to return, or move it with --accept-loss.")
            } else {
                format!("{lineage} is parked ({why}): move it from the last verified checkpoint, or restore from its branch.")
            };
            out.push((
                1,
                json!({
                    "docket": docket, "title": title, "kind": "lineage", "lineage": lineage, "state": "parked",
                    "reason": reason, "text": text, "at": updated_at,
                    "actions": [
                        format!("wh lineage show {lineage}"),
                        format!("wh lineage move {lineage} --preview"),
                        format!("wh lineage restore {lineage} --from-branch --reason TEXT"),
                    ],
                }),
            ));
        } else if state == "moving"
            && let Some(age) = age_ms(&updated_at, &now).filter(|a| *a >= 10 * 60 * 1000)
        {
            let text = format!("{lineage} has been moving for {} without restoring on a worker.", span_ms(age));
            out.push((
                1,
                json!({
                    "docket": docket, "title": title, "kind": "lineage", "lineage": lineage, "state": "moving",
                    "reason": reason, "text": text, "at": updated_at,
                    "actions": [format!("wh lineage show {lineage}")],
                }),
            ));
        }
    }
    out
}

/// Whether a stalled attempt stalled in Stopping: its A33 entry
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
/// Starting or Unknown), worked out cheaply. A33 clears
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

    /// stalled.json: a quarantined attempt is an attention item
    /// with its three actions, in `wh attention`'s list and the Inbox's;
    /// it says it stalled while uncertain, or starting; it's gone once the
    /// attempt is marked lost.
    /// A quarantined run's attention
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

    /// The stall's text comes from the attempt's own rows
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

    /// `evidence::of` includes reported check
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

    /// Every effect and lineage attention item —
    /// unknown > 10 min, unknown at MAX_SENDS absent, stuck sending, proposed
    /// chain root (no child duplicate), failed (cleared once v2 exists),
    /// invalidated (branch_moved shown; newer_version/parent_failed skipped),
    /// parked lineages (both step-2 and failed-restore), and moving > 10 min.
    #[test]
    fn effect_and_lineage_attention_items_cover_every_stuck_state() {
        let mut core = crate::hub::test_core();
        let now = "2026-12-13T12:00:00.000Z";
        core.clock = std::sync::Arc::new(crate::clock::FakeClock::at(now));
        let d40 = core.open(&crate::hub::Who::Owner, "Add retries", json!({})).unwrap();
        let d41 = core.open(&crate::hub::Who::Owner, "Fix timeout", json!({})).unwrap();
        let c = core.store.conn();
        let payload = "sha256:fec2b2151c6e1d02eb51d310fcd29a0f6ffa209a7bbb1cf0b454c0c9c0099986";

        // 1. Unknown PR > 10 min (sent_at 15m ago, updated_at 1m ago after failed lookup).
        c.execute(
            "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, sends, revision, created_at, updated_at, sent_at)
             VALUES ('10000000000000000000000000000001', 'build:D-1:open:pr:wh/D-1:v1', 'build', 'pr_create', ?1, 'acme/api', 'acme/api (wh/D-1)', ?2, 'unknown', 1, 3, '2026-12-13T11:44:00.000Z', '2026-12-13T11:59:00.000Z', '2026-12-13T11:45:00.000Z')",
            rusqlite::params![d40, payload],
        )
        .unwrap();
        // 2. Unknown 3 min ago (not MAX_SENDS): must NOT appear yet.
        c.execute(
            "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, sends, revision, created_at, updated_at, sent_at)
             VALUES ('10000000000000000000000000000002', 'build:D-2:open:pr:wh/D-2:v1', 'build', 'pr_create', ?1, 'acme/api', 'acme/api (wh/D-2)', ?2, 'unknown', 1, 2, '2026-12-13T11:57:00.000Z', '2026-12-13T11:57:00.000Z', '2026-12-13T11:57:00.000Z')",
            rusqlite::params![d41, payload],
        )
        .unwrap();
        // 3. Unknown at MAX_SENDS with absence proved: appears immediately with retry.
        c.execute(
            "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, sends, absence_proved_at, revision, created_at, updated_at, sent_at)
             VALUES ('10000000000000000000000000000003', 'review:acme/api#61:r1:post:111:v1', 'review', 'review_post', ?1, 'acme/api', 'acme/api#61', ?2, 'unknown', 3, '2026-12-13T11:59:00.000Z', 4, '2026-12-13T11:55:00.000Z', '2026-12-13T11:59:00.000Z', '2026-12-13T11:58:00.000Z')",
            rusqlite::params![d40, payload],
        )
        .unwrap();
        // 4. Stuck Sending row (3 min ago, past 60 s deadline).
        c.execute(
            "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, sends, revision, created_at, updated_at, sent_at)
             VALUES ('10000000000000000000000000000004', 'build:D-1:open:push:wh/D-1:v1', 'build', 'push', ?1, 'acme/api', 'acme/api refs/heads/wh/D-1', ?2, 'sending', 1, 2, '2026-12-13T11:57:00.000Z', '2026-12-13T11:57:00.000Z', '2026-12-13T11:57:00.000Z')",
            rusqlite::params![d40, payload],
        )
        .unwrap();
        // 5. Proposed parent + Proposed child: only parent appears.
        c.execute(
            "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, revision, created_at, updated_at)
             VALUES ('10000000000000000000000000000005', 'review:acme/api#62:r1:post:222:v1', 'review', 'review_post', ?1, 'acme/api', 'acme/api#62', ?2, 'proposed', 1, ?3, ?3)",
            rusqlite::params![d40, payload, now],
        )
        .unwrap();
        c.execute(
            "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, parent, revision, created_at, updated_at)
             VALUES ('10000000000000000000000000000006', 'review:acme/api#62:r1:reply:1:v1', 'review', 'comment_reply', ?1, 'acme/api', 'acme/api#62', ?2, 'proposed', '10000000000000000000000000000005', 1, ?3, ?3)",
            rusqlite::params![d40, payload, now],
        )
        .unwrap();
        // 6. Failed effect (waiting on retry) + Failed effect already superseded by v2 (skipped).
        c.execute(
            "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, reason, detail, revision, created_at, updated_at)
             VALUES ('10000000000000000000000000000007', 'build:D-1:addr:comment:1:v1', 'build', 'issue_comment', ?1, 'acme/api', 'acme/api#88', ?2, 'failed', 'provider_refused', 'HTTP 422', 2, ?3, ?3)",
            rusqlite::params![d40, payload, now],
        )
        .unwrap();
        c.execute(
            "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, reason, revision, created_at, updated_at)
             VALUES ('10000000000000000000000000000008', 'build:D-1:addr:rev:1:v1', 'build', 'reviewers_request', ?1, 'acme/api', 'acme/api#88', ?2, 'failed', 'provider_refused', 2, ?3, ?3)",
            rusqlite::params![d40, payload, now],
        )
        .unwrap();
        c.execute(
            "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, receipt, revision, created_at, updated_at)
             VALUES ('10000000000000000000000000000009', 'build:D-1:addr:rev:1:v2', 'build', 'reviewers_request', ?1, 'acme/api', 'acme/api#88', ?2, 'confirmed', '{\"kind\":\"requested\",\"reviewers\":[\"dana\"]}', 2, ?3, ?3)",
            rusqlite::params![d40, payload, now],
        )
        .unwrap();
        // 7. Invalidated branch_moved (shown) vs newer_version (skipped).
        c.execute(
            "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, reason, revision, created_at, updated_at)
             VALUES ('1000000000000000000000000000000a', 'build:D-2:open:push:wh/D-2:v1', 'build', 'push', ?1, 'acme/api', 'acme/api refs/heads/wh/D-2', ?2, 'invalidated', 'branch_moved', 2, ?3, ?3)",
            rusqlite::params![d41, payload, now],
        )
        .unwrap();
        c.execute(
            "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, reason, revision, created_at, updated_at)
             VALUES ('1000000000000000000000000000000b', 'build:D-2:other:v1', 'build', 'push', ?1, 'acme/api', 'acme/api refs/heads/wh/D-2', ?2, 'invalidated', 'newer_version', 2, ?3, ?3)",
            rusqlite::params![d41, payload, now],
        )
        .unwrap();

        // 8. Lineages: failed-restore parked, step-2 parked (with home), stuck moving (15m), fresh moving (2m).
        c.execute(
            "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, created_at, updated_at)
             VALUES ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'host', 'mbp', 'ed25519:aa', 1, 'active', '{}', ?1, ?1)",
            [now],
        )
        .unwrap();
        c.execute(
            "INSERT INTO exec_lineages (lineage, repo, docket, worker_id, generation, state, reason, revision, created_at, updated_at)
             VALUES ('build:D-1', 'acme/api', ?1, NULL, 2, 'parked', 'checkpoint_mismatch', 3, '2026-12-13T11:00:00.000Z', '2026-12-13T11:50:00.000Z')",
            [&d40],
        )
        .unwrap();
        c.execute(
            "INSERT INTO exec_lineages (lineage, repo, docket, worker_id, generation, state, reason, revision, created_at, updated_at)
             VALUES ('build:D-1b', 'acme/api', ?1, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 1, 'parked', 'checkpoint_incomplete', 2, '2026-12-13T11:00:00.000Z', '2026-12-13T11:52:00.000Z')",
            [&d40],
        )
        .unwrap();
        c.execute(
            "INSERT INTO exec_lineages (lineage, repo, docket, generation, state, revision, created_at, updated_at)
             VALUES ('build:D-2', 'acme/api', ?1, 2, 'moving', 2, '2026-12-13T11:00:00.000Z', '2026-12-13T11:45:00.000Z')",
            [&d41],
        )
        .unwrap();
        c.execute(
            "INSERT INTO exec_lineages (lineage, repo, docket, generation, state, revision, created_at, updated_at)
             VALUES ('build:D-2b', 'acme/api', ?1, 2, 'moving', 2, '2026-12-13T11:00:00.000Z', '2026-12-13T11:58:00.000Z')",
            [&d41],
        )
        .unwrap();

        let states = core.store.states().unwrap();
        let items = attention(&core, &states);

        let fx: Vec<&Value> = items.iter().filter(|i| i["kind"] == "effect").collect();
        let fx_ids: Vec<&str> = fx.iter().filter_map(|i| i["effect"].as_str()).collect();
        assert_eq!(
            fx_ids,
            [
                "10000000000000000000000000000001",
                "10000000000000000000000000000003",
                "10000000000000000000000000000004",
                "10000000000000000000000000000005",
                "10000000000000000000000000000007",
                "1000000000000000000000000000000a",
            ],
            "got: {fx:?}"
        );
        // The exact wording on an Unknown PR > 10 min.
        assert_eq!(fx[0]["text"], format!("{d40}'s PR may have opened: GitHub didn't answer. Look, then resolve it."));
        assert_eq!(fx[0]["actions"], json!(["wh effect show 10000000", "wh effect lookup 10000000", "wh effect resolve 10000000 --as confirmed|failed --reason TEXT"]));
        // Unknown at MAX_SENDS + absence_proved includes retry action.
        assert!(fx[1]["actions"].as_array().unwrap().iter().any(|a| a == "wh effect retry 10000000"), "{:?}", fx[1]);
        // Stuck sending row.
        assert!(fx[2]["text"].as_str().unwrap().contains("sending for 3 min"));
        // Proposed root has authorize/deny.
        assert!(fx[3]["actions"].as_array().unwrap().iter().any(|a| a == "wh effect authorize 10000000"));
        // Failed has retry.
        assert!(fx[4]["text"].as_str().unwrap().contains("HTTP 422"));
        assert!(fx[4]["actions"].as_array().unwrap().iter().any(|a| a == "wh effect retry 10000000"));
        // Invalidated branch_moved has retry.
        assert!(fx[5]["text"].as_str().unwrap().contains("branch moved on GitHub"));

        let lin: Vec<&Value> = items.iter().filter(|i| i["kind"] == "lineage").collect();
        let lin_names: Vec<&str> = lin.iter().filter_map(|i| i["lineage"].as_str()).collect();
        assert_eq!(lin_names, ["build:D-2", "build:D-1", "build:D-1b"], "moving >10m + two parked lineages only: {lin:?}");
        assert!(lin[0]["text"].as_str().unwrap().contains("moving for 15 min"));
        assert!(lin[1]["text"].as_str().unwrap().contains("restore from its branch"));
        assert!(lin[2]["text"].as_str().unwrap().contains("wait for mbp to return"));
    }

    /// Publisher-level alerts (auth expired, rate-limited, and
    /// `gh` socket refusal) raised by `Publisher::tick` surface in both
    /// `evidence::attention` and `control::health::all`.
    #[tokio::test]
    async fn publisher_alerts_surface_in_attention_and_doctor() {
        use crate::control::effects::{Proposal, authorize, propose};
        use crate::control::hooks::BoxFuture;
        use crate::control::publisher::{Credential, HttpResponse, ProviderError, Publisher, push};
        use crate::execution::effect::{Basis, BasisKind, Payload, effect_marker};
        use crate::execution::ids::GitOid;
        use std::path::Path;
        use std::sync::atomic::{AtomicU8, Ordering};

        struct AlertCred {
            /// 0 = 401 auth expired, 1 = 429 rate limit, 2 = gh socket refusal.
            mode: AtomicU8,
        }

        impl Credential for AlertCred {
            fn api<'a>(&'a self, method: &'a str, path: &'a str, _body: Option<String>) -> BoxFuture<'a, std::result::Result<HttpResponse, ProviderError>> {
                Box::pin(async move {
                    if method == "GET" {
                        let body = if path.contains("/comments") { "[]" } else { r#"{"state":"open"}"# };
                        return Ok(HttpResponse { status: 200, headers: Default::default(), body: body.into() });
                    }
                    match self.mode.load(Ordering::SeqCst) {
                        0 => Err(ProviderError::Http(HttpResponse { status: 401, headers: Default::default(), body: "Bad credentials".into() })),
                        _ => Err(ProviderError::Http(HttpResponse {
                            status: 429,
                            headers: [("retry-after".into(), "60".into())].into_iter().collect(),
                            body: "API rate limit exceeded".into(),
                        })),
                    }
                })
            }
            fn login<'a>(&'a self) -> BoxFuture<'a, std::result::Result<String, ProviderError>> {
                Box::pin(async { Ok("dana".into()) })
            }
            fn ls_remote<'a>(&'a self, _dir: &'a Path, _repo: &'a str, _branch: &'a str) -> BoxFuture<'a, std::result::Result<Option<GitOid>, ProviderError>> {
                Box::pin(async { Ok(None) })
            }
            fn git_push<'a>(
                &'a self,
                _dir: &'a Path,
                _repo: &'a str,
                _branch: &'a str,
                _local: &'a str,
                _lease: Option<GitOid>,
            ) -> BoxFuture<'a, std::result::Result<(), push::PushError>> {
                Box::pin(async { Ok(()) })
            }
            fn check_gh_socket<'a>(&'a self) -> BoxFuture<'a, std::result::Result<(), String>> {
                Box::pin(async move { if self.mode.load(Ordering::SeqCst) == 2 { Err("gh is set to route requests through a socket".into()) } else { Ok(()) } })
            }
        }

        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-m4g-alerts-{}", crate::control::store::new_id().short())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let mut core = crate::hub::test_core();
        let clock = std::sync::Arc::new(crate::clock::FakeClock::at("2026-12-13T12:00:00.000Z"));
        core.clock = clock.clone();
        let cid = crate::control::store::new_id().hex();
        core.store.meta_set(crate::control::store::META_CONTROL, &cid).unwrap();
        core.store.meta_set(crate::control::store::META_AUTHORITY, "1").unwrap();
        let docket = core.open(&crate::hub::Who::Owner, "Publish alerts", json!({})).unwrap();
        let shared = crate::hub::Shared::new(core);
        let cred = std::sync::Arc::new(AlertCred { mode: AtomicU8::new(0) });
        let on = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        // Boot the publisher BEFORE proposing.
        let pub_inst = Publisher::boot_with(shared.clone(), cred.clone(), Some(dir.0.clone()), Some(on), None).await.unwrap();

        let op_key = format!("owner:{docket}:comment:v1");
        let eid = {
            let prop = Proposal {
                op_key: op_key.clone(),
                controller: crate::control::hooks::OWNER_CONTROLLER,
                docket: docket.clone(),
                run: None,
                repo: "acme/api".into(),
                target: "acme/api#10".into(),
                payload: Payload::IssueComment { repo: "acme/api".into(), number: 10, body: format!("hello\n{}", effect_marker(&op_key)) },
                parent: None,
            };
            let (id, _) = shared
                .lock()
                .commit(&[crate::hub::Who::Hub, crate::hub::Who::Owner], |tx, s| {
                    let id = propose(tx, s, &prop)?;
                    authorize(tx, s, id, Basis { kind: BasisKind::Approval, entry: None, detail: "approved".into() })?;
                    Ok(id)
                })
                .unwrap();
            id
        };

        // Mode 0 -> 401 AuthExpired; Mode 1 -> 429 RateLimit; Mode 2 -> gh socket refusal (GhSocket).
        for (mode, want_alert, want_substr) in [(0u8, "auth_expired", "sign-in"), (1, "rate_limit", "rate"), (2, "gh_socket", "socket")] {
            cred.mode.store(mode, Ordering::SeqCst);
            // Reset deferral / send timestamps so each mode runs E5 immediately.
            shared
                .lock()
                .store
                .conn()
                .execute("UPDATE exec_effects SET next_at = NULL, sent_at = NULL, absent_at = NULL, absence_proved_at = NULL WHERE effect_id = ?1", [eid.hex()])
                .unwrap();
            pub_inst.tick().await.unwrap();

            let items = {
                let c = shared.lock();
                let states = c.store.states().unwrap();
                attention(&c, &states)
            };
            let matched = items
                .iter()
                .find(|i| i["kind"] == "effect" && i["alert"] == want_alert && i["text"].as_str().unwrap_or("").to_ascii_lowercase().contains(want_substr))
                .unwrap_or_else(|| panic!("mode {mode} missing {want_alert} in attention: {items:?}"));
            let doctor_checks = crate::control::health::all(&shared).unwrap();
            let doc = doctor_checks
                .iter()
                .find(|ch| ch.check == "effects" && ch.text.to_ascii_lowercase().contains(want_substr))
                .unwrap_or_else(|| panic!("mode {mode} missing {want_substr} in doctor: {doctor_checks:?}"));
            if mode == 2 {
                let acts = matched["actions"].to_string();
                assert!(!acts.contains("gh config set") && acts.contains("publisher/gh") && acts.contains("wh up"), "gh_socket advice: {acts}");
                let fix = doc.fix.as_deref().unwrap_or("");
                assert!(!fix.contains("gh config set") && fix.contains("publisher/gh") && fix.contains("wh up"), "gh_socket doctor fix: {fix}");
            }
        }
    }

    /// `effect_attention` never runs an unbounded scan over
    /// `exec_effects` under the hub lock; its version lookup uses an indexed
    /// range search restricted to the bases of failed and invalidated rows.
    #[test]
    fn r1_n2_effect_attention_version_lookup_uses_bounded_index_search() {
        let core = crate::hub::test_core();
        let c = core.store.conn();
        let plan_sql = format!("EXPLAIN QUERY PLAN {EFFECT_VERSION_SQL}");
        let mut st = c.prepare(&plan_sql).unwrap();
        let details: Vec<String> = if st.parameter_count() == 2 {
            st.query_map(["build:D-1:push:v", "build:D-1:push:w"], |r| r.get::<_, String>(3)).unwrap().map(Result::unwrap).collect()
        } else {
            st.query_map([], |r| r.get::<_, String>(3)).unwrap().map(Result::unwrap).collect()
        };
        let joined = details.join("\n");
        assert!(joined.contains("SEARCH exec_effects") && !joined.contains("SCAN exec_effects"), "effect_attention version lookup must use bounded index SEARCH, got:\n{joined}");

        // Verify scoping and prefix-collision safety (`:v1:sub:v2` must not match base without `:v1:sub`).
        let mut core = crate::hub::test_core();
        let docket = core.open(&crate::hub::Who::Owner, "Scoped versions", json!({})).unwrap();
        let seed = |core: &mut Core, op_key: &str, state: &str, reason: Option<&str>| {
            let id = crate::control::store::new_id().hex();
            let payload_d = crate::execution::ids::Digest::of(op_key.as_bytes());
            let receipt = (state == "confirmed").then_some(r#"{"kind":"comment","id":1,"url":"https://github.com/acme/api/pull/1"}"#);
            core.store
                .conn()
                .execute(
                    "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, sends, receipt, reason, revision, created_at, updated_at)
                     VALUES (?1, ?2, 'build', 'issue_comment', ?3, 'acme/api', 'acme/api#1', ?4, ?5, 1, ?6, ?7, 1, '2026-12-16T10:00:00.000Z', '2026-12-16T10:00:00.000Z')",
                    rusqlite::params![id, op_key, docket, payload_d.as_str(), state, receipt, reason],
                )
                .unwrap();
        };
        seed(&mut core, "build:D-1:push:v1", "failed", Some("provider_refused"));
        seed(&mut core, "build:D-1:push:v2", "confirmed", None);
        seed(&mut core, "build:D-1:pr:v1", "failed", Some("provider_refused"));
        seed(&mut core, "build:D-1:pr:v1:sub:v2", "confirmed", None);
        seed(&mut core, "build:D-99:unrelated:v9", "confirmed", None);

        let mv = max_versions_for_bases(core.store.conn(), ["build:D-1:push", "build:D-1:pr"]);
        assert_eq!(mv.get("build:D-1:push"), Some(&2));
        assert_eq!(mv.get("build:D-1:pr"), Some(&1), "nested :v1:sub:v2 must not supersede build:D-1:pr");
        assert!(!mv.contains_key("build:D-99:unrelated"), "unrelated bases must not be scanned");

        let states = core.store.states().unwrap();
        let items = attention(&core, &states);
        assert!(!items.iter().any(|i| i["op_key"] == "build:D-1:push:v1"), "superseded failed row suppressed");
        assert!(items.iter().any(|i| i["op_key"] == "build:D-1:pr:v1"), "non-superseded failed row surfaces despite nested :v1:sub:v2");
    }

    /// `effect_attention`'s outer query must not read historical
    /// `failed` and `invalidated` rows from closed dockets on every state read,
    /// while still reading active (`proposed`/`sending`/`unknown`) rows and
    /// open-docket `failed`/`invalidated` rows.
    #[test]
    fn r2_n1_effect_attention_skips_failed_and_invalidated_on_closed_dockets() {
        let mut core = crate::hub::test_core();
        let d_open = core.open(&crate::hub::Who::Owner, "Open docket", json!({})).unwrap();
        let d_closed = core.open(&crate::hub::Who::Owner, "Closed docket", json!({})).unwrap();
        core.append(&d_closed, "set", &crate::hub::Who::Owner, None, json!({ "status": "done" })).unwrap();
        assert!(!core.store.state(&d_closed).unwrap().unwrap().is_open());

        let seed = |core: &mut Core, id: &str, op_key: &str, docket: &str, state: &str, reason: Option<&str>| {
            let payload_d = crate::execution::ids::Digest::of(op_key.as_bytes());
            core.store
                .conn()
                .execute(
                    "INSERT INTO exec_effects (effect_id, op_key, controller, kind, docket, repo, target, payload, state, sends, reason, revision, created_at, updated_at)
                     VALUES (?1, ?2, 'build', 'issue_comment', ?3, 'acme/api', 'acme/api#1', ?4, ?5, 1, ?6, 1, '2026-12-16T10:00:00.000Z', '2026-12-16T10:00:00.000Z')",
                    rusqlite::params![id, op_key, docket, payload_d.as_str(), state, reason],
                )
                .unwrap();
        };
        seed(&mut core, "a0000000000000000000000000000001", "build:D-1:open:v1", &d_open, "failed", Some("provider_refused"));
        seed(&mut core, "a0000000000000000000000000000002", "build:D-2:oldfail:v1", &d_closed, "failed", Some("provider_refused"));
        seed(&mut core, "a0000000000000000000000000000003", "build:D-2:oldinv:v1", &d_closed, "invalidated", Some("branch_moved"));
        seed(&mut core, "a0000000000000000000000000000004", "build:D-2:unk:v1", &d_closed, "unknown", None);

        let states = core.store.states().unwrap();
        let rows = effect_attention_rows(core.store.conn(), &states).unwrap();
        let ids: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
        assert_eq!(ids, ["a0000000000000000000000000000001", "a0000000000000000000000000000004"], "outer query must skip closed-docket failed/invalidated rows, got: {ids:?}");
    }

    #[test]
    fn verify_view_includes_remote_check_reports_with_mark_and_ordering() {
        let core = crate::hub::test_core();
        let st = DocketState { id: "S-1".into(), status: "open".into(), ..Default::default() };
        let head1 = "1111111111111111111111111111111111111111";
        let head2 = "2222222222222222222222222222222222222222";
        let out_digest = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

        let report_1 = e(
            "observed",
            json!({
                "what": "check-report",
                "name": "test",
                "head": head1,
                "dirty": false,
                "ok": true,
                "exit": 0,
                "ms": 420,
                "output": out_digest,
                "reported_by": { "worker": "11".repeat(16), "label": "mbp" },
            }),
        );
        let missing_out_report = e(
            "observed",
            json!({
                "what": "check-report",
                "name": "lint",
                "head": head1,
                "dirty": false,
                "ok": false,
                "exit": 1,
                "ms": 150,
                "output": out_digest,
                "output_missing": true,
                "reported_by": { "worker": "11".repeat(16), "label": "mbp" },
            }),
        );
        let witnessed_1 = e(
            "check",
            json!({
                "name": "test",
                "command": "cargo test",
                "required": true,
                "head": head1,
                "dirty": false,
                "ok": true,
                "exit": 0,
                "ms": 500,
                "output": out_digest,
            }),
        );
        let report_1_late = e(
            "observed",
            json!({
                "what": "check-report",
                "name": "test",
                "head": head1,
                "dirty": false,
                "ok": true,
                "exit": 0,
                "ms": 430,
                "output": out_digest,
                "reported_by": { "worker": "11".repeat(16), "label": "mbp" },
            }),
        );
        let report_2 = e(
            "observed",
            json!({
                "what": "check-report",
                "name": "test",
                "head": head2,
                "dirty": false,
                "ok": false,
                "exit": 101,
                "ms": 300,
                "output": out_digest,
                "reported_by": { "worker": "11".repeat(16), "label": "mbp" },
            }),
        );

        // 1. Worker-reported checks appear in `view()["checks"]` with mark="said".
        let v1 = view(&core, &st, &[(1, report_1.clone()), (2, missing_out_report.clone())]);
        let checks1 = v1["checks"].as_array().unwrap();
        assert_eq!(checks1.len(), 2);
        let lint = checks1.iter().find(|c| c["name"] == "lint").unwrap();
        assert_eq!(lint["mark"], "said");
        assert_eq!(lint["ok"], false);
        assert_eq!(lint["seq"], 2);
        assert!(lint["output"].is_null(), "output_missing clears dead output digest");
        let test1 = checks1.iter().find(|c| c["name"] == "test").unwrap();
        assert_eq!(test1["mark"], "said");
        assert_eq!(test1["ok"], true);
        assert_eq!(test1["head"], head1);
        assert_eq!(test1["required"], true);
        assert_eq!(test1["seq"], 1);

        // 2. Witnessed check at the same head upgrades `test` to mark="witnessed",
        //    and a later worker report at the exact same head/cleanliness does NOT downgrade it.
        let v2 = view(&core, &st, &[(1, report_1.clone()), (3, witnessed_1.clone()), (4, report_1_late)]);
        let test2 = v2["checks"].as_array().unwrap().iter().find(|c| c["name"] == "test").unwrap();
        assert_eq!(test2["mark"], "witnessed");
        assert_eq!(test2["seq"], 3);

        // 3. A newer worker report at a newer commit (`head2`) supersedes the older witnessed check.
        let v3 = view(&core, &st, &[(1, report_1), (3, witnessed_1), (5, report_2)]);
        let test3 = v3["checks"].as_array().unwrap().iter().find(|c| c["name"] == "test").unwrap();
        assert_eq!(test3["mark"], "said");
        assert_eq!(test3["head"], head2);
        assert_eq!(test3["ok"], false);
        assert_eq!(test3["seq"], 5);
    }

    #[test]
    fn attention_accounts_for_remote_bindings_for_quiet_and_long() {
        use crate::control::admit::tests::{core, registered};
        use crate::execution::wire::{CapacityNow, Coverage, Inventory, PaneSeen, RuntimeInventory};

        let mut c = core();
        let (acc, me, bind, _act) = registered(&mut c, "f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1", "block:42");
        let binding = bind.binding;
        let docket = acc.docket.clone();

        // Enroll a distinct remote host worker (`laptop`, separate from the embedded worker)
        // and place the active attempt + binding on it.
        let worker = crate::execution::ids::WorkerId(crate::control::store::new_id());
        let now_str = crate::time::now_ms();
        c.store
            .conn()
            .execute(
                "INSERT INTO exec_workers (worker_id, kind, label, key, enrollment, state, grant_json, created_at, updated_at)
                 VALUES (?1, 'host', 'laptop', 'ed25519:remote1', 1, 'active', '{}', ?2, ?2)",
                rusqlite::params![worker.hex(), now_str],
            )
            .unwrap();
        c.store
            .conn()
            .execute(
                "UPDATE exec_attempts SET phase = 'running', kind = 'remote', worker_id = ?3 WHERE run_id = ?1 AND n = ?2",
                rusqlite::params![me.run.hex(), me.n, worker.hex()],
            )
            .unwrap();
        c.store.conn().execute("UPDATE exec_bindings SET worker_id = ?2 WHERE binding_id = ?1", rusqlite::params![binding.hex(), worker.hex()]).unwrap();

        // Age the docket's `updated_at` past 7 days to test `quiet`.
        let now = time::OffsetDateTime::now_utc();
        let ten_days_ago = crate::time::from_unix_ms((now.unix_timestamp_nanos() / 1_000_000) as i64 - 10 * 86_400 * 1000).unwrap();
        let two_hours_ago = crate::time::from_unix_ms((now.unix_timestamp_nanos() / 1_000_000) as i64 - 2 * 3600 * 1000).unwrap();

        let make_old_states = |c: &Core| -> Vec<std::sync::Arc<DocketState>> {
            c.store
                .states()
                .unwrap()
                .into_iter()
                .map(|s| {
                    if s.id == docket {
                        let mut st = (*s).clone();
                        st.updated_at = ten_days_ago.clone();
                        std::sync::Arc::new(st)
                    } else {
                        s
                    }
                })
                .collect()
        };

        // 1. Active remote binding suppresses `quiet` even when docket hasn't had a record write in 10 days.
        let states = make_old_states(&c);
        let items = attention(&c, &states);
        assert!(!items.iter().any(|i| i["docket"] == docket && i["kind"] == "quiet"), "active remote binding must suppress quiet: {items:?}");
        assert!(!items.iter().any(|i| i["docket"] == docket && i["kind"] == "long"), "non-working remote binding must not trigger long");

        // 2. Remote binding enters `working` via inventory; once working >1h, triggers `long`.
        let inv = Inventory {
            revision: 1,
            base: None,
            runtimes: vec![RuntimeInventory {
                instance: "rex".into(),
                boot: "b1".into(),
                coverage: Coverage::Complete,
                panes: vec![PaneSeen {
                    block: "block:42".into(),
                    session: "wheelhouse".into(),
                    label: docket.clone(),
                    binding: Some((binding, 1)),
                    correlation: None,
                    state: Some("working".into()),
                    input: None,
                    prompt: None,
                }],
                unmanaged: 0,
                unmanaged_panes: Vec::new(),
            }],
            reservations: Vec::new(),
            launches: Vec::new(),
            subagents: Vec::new(),
            capacity: CapacityNow { slots_free: 1, slots_total: 2, unmanaged_agents: 0, disk_free_mb: 1000, draining: false },
        };
        c.live.apply_inventory(c.store.conn(), worker, &inv).unwrap();
        // Just started working: not `long` yet.
        let items = attention(&c, &states);
        assert!(!items.iter().any(|i| i["docket"] == docket && i["kind"] == "long"));

        // Rewind `state_since` to 2 hours ago; another steady-state `working` poll must preserve it.
        c.live.set_state_since(binding, Some(two_hours_ago.clone()));
        c.live.apply_inventory(c.store.conn(), worker, &inv).unwrap();
        let items = attention(&c, &states);
        let long_item = items.iter().find(|i| i["docket"] == docket && i["kind"] == "long").expect("stuck remote binding must trigger long");
        assert!(long_item["text"].as_str().unwrap().contains("laptop"), "long item should name worker label: {long_item}");
        assert!(long_item["text"].as_str().unwrap().contains("2h"), "long item should report duration: {long_item}");

        // 3. When the remote binding goes `idle`, `long` clears while `quiet` stays suppressed.
        let mut inv_idle = inv;
        inv_idle.revision = 2;
        inv_idle.runtimes[0].panes[0].state = Some("idle".into());
        c.live.apply_inventory(c.store.conn(), worker, &inv_idle).unwrap();
        let items = attention(&c, &states);
        assert!(!items.iter().any(|i| i["docket"] == docket && i["kind"] == "long"), "idle remote binding must clear long");
        assert!(!items.iter().any(|i| i["docket"] == docket && i["kind"] == "quiet"), "idle active remote binding still suppresses quiet");

        // 4. Once the attempt ends, `quiet` fires as expected for a 10-day-old docket with no agent.
        c.store.conn().execute("UPDATE exec_attempts SET phase = 'ended' WHERE run_id = ?1 AND n = ?2", rusqlite::params![me.run.hex(), me.n]).unwrap();
        let items = attention(&c, &states);
        assert!(items.iter().any(|i| i["docket"] == docket && i["kind"] == "quiet"), "ended remote binding should no longer suppress quiet: {items:?}");
    }
}
