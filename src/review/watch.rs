//! The Review protocol's loop: check GitHub every `poll_seconds` (or when
//! nudged), and move each PR's round along every few seconds. One PR at a
//! time, under its lock, as rex-reviewer's watcher did.

use anyhow::Result;
use serde_json::{Value, json};
use std::path::Path;
use std::time::{Duration, Instant};

use super::config::Config;
use super::pr::Pr;
use super::{Attention, github, rounds, rules};
use crate::hub::{Shared, Who};

const START_BACKOFF: i64 = 120;
/// No round starts this soon after the PR's last post or dismiss: a real
/// round takes longer, so this only brakes a loop nobody foresaw.
const COOLDOWN: i64 = 180;

pub async fn run(shared: Shared) {
    let loaded = super::load(&mut shared.lock());
    if let Err(e) = loaded {
        say!("review: {e:#}");
    }
    // A moment for the hub to settle first: 3 s at the usual 5 s step.
    let step = crate::time::loop_step();
    tokio::time::sleep(step * 3 / 5).await;
    let mut last_scan: Option<Instant> = None;
    loop {
        // Its switch, unless it yielded to the other Mac (fleet::controllers).
        let on = crate::fleet::controllers::on(&shared.lock(), crate::fleet::controllers::Ctl::Review);
        // On at one Mac only: held while a peer runs it, or can't be asked
        // (docs/fleet.md, "Controllers on either Mac").
        if on && crate::fleet::controllers::may_run(&shared, crate::fleet::controllers::Ctl::Review).await {
            match super::config(&shared) {
                Ok(cfg) => {
                    let due = last_scan.is_none_or(|t| t.elapsed() >= Duration::from_secs(cfg.poll_seconds));
                    if due {
                        last_scan = Some(Instant::now());
                        scan(&shared, &cfg).await;
                    }
                    advance(&shared, &cfg).await;
                    integrate_next(&shared).await;
                }
                Err(e) => say!("review: config: {e:#}"),
            }
        }
        let nudge = shared.lock().review.check_now.clone();
        tokio::select! {
            _ = tokio::time::sleep(step) => {}
            _ = nudge.notified() => { last_scan = None; }
        }
    }
}

/// Read what one more PR is for, if any hasn't been: a PR just requested
/// before its round starts, and every PR from before Wheelhouse did this.
/// One per step, so a backlog goes by slowly; one that fails waits half an
/// hour.
async fn integrate_next(shared: &Shared) {
    let next = {
        let core = shared.lock();
        let tried = &core.review.integrate_tried;
        core.store
            .review_prs_to_integrate()
            .unwrap_or_default()
            .into_iter()
            .filter(|(k, _)| tried.get(k).is_none_or(|t| t.elapsed() > Duration::from_secs(1800)))
            .find_map(|(_, body)| serde_json::from_str::<Pr>(&body).ok())
    };
    let Some(p) = next else { return };
    let key = p.key();
    shared.lock().review.integrate_tried.insert(key.clone(), Instant::now());
    let done = match super::links::Facts::fetch(&p.repo, p.pr).await {
        Ok(f) => {
            let lock = super::lock(shared, &key);
            let _g = lock.lock().await;
            super::links::integrate(shared, &key, &f, None).await
        }
        Err(err) => Err(err),
    };
    match done {
        Ok(()) => {
            let lock = super::lock(shared, &key);
            let _g = lock.lock().await;
            let mut core = shared.lock();
            if let Ok(Some(mut e)) = super::get(&core, &key) {
                e.integrated_at = Some(crate::time::now());
                if let Err(err) = super::save(&mut core, &mut e) {
                    say!("review: {key}: {err:#}");
                }
            }
        }
        Err(err) => say!("review: {key}: linking: {err:#}"),
    }
}

/// What the loop is doing, for the status line: the app hears only changes.
fn set_doing(shared: &Shared, what: Option<String>) {
    let mut core = shared.lock();
    if core.review.doing != what {
        core.review.doing = what;
        core.live_changed();
    }
}

/// Check GitHub, and apply what it says to every PR.
pub async fn scan(shared: &Shared, cfg: &Config) {
    let tracked: Vec<(String, i64)> = {
        let core = shared.lock();
        super::all_shared(&core).unwrap_or_default().into_iter().filter(|p| !p.finished() && cfg.repos.contains_key(&p.repo)).map(|p| (p.repo.clone(), p.pr)).collect()
    };
    set_doing(shared, Some("Checking GitHub".into()));
    let res = github::scan(&cfg.repo_list(), &tracked).await;
    set_doing(shared, None);
    let obs = match res {
        Ok((_, obs)) => {
            let mut core = shared.lock();
            core.review.last_scan_at = Some(crate::time::now());
            core.review.scan_error = None;
            obs
        }
        Err(e) => {
            say!("review: checking GitHub: {e:#}");
            shared.lock().review.scan_error = Some(format!("{e:#}"));
            return;
        }
    };
    for o in obs {
        let key = format!("{}#{}", o.repo, o.pr);
        let lock = super::lock(shared, &key);
        let _g = lock.lock().await;
        if let Err(e) = apply(shared, &o, None) {
            say!("review: {key}: {e:#}");
        }
    }
}

#[cfg(test)]
pub(crate) fn apply_for_test(shared: &Shared, o: &rules::Obs, intake: bool) -> Result<()> {
    apply(shared, o, Some(intake))
}

fn apply(shared: &Shared, o: &rules::Obs, intake_override: Option<bool>) -> Result<()> {
    let key = format!("{}#{}", o.repo, o.pr);
    let mut core = shared.lock();
    // V22 (r3-3): read `role::intake` under the hub lock in the same critical
    // section as saving a new PR or new round so a concurrent `execution.control`
    // change cannot fall between them.
    let intake = intake_override.unwrap_or_else(|| crate::control::role::intake(&core));
    let before = super::get(&core, &key)?;
    let (after, events) = rules::decide(before.clone(), o, &crate::time::now());
    let Some(mut after) = after else { return Ok(()) };
    let starting_new_round = before.as_ref().is_none_or(|b| b.finished() || matches!(b.state.as_str(), "posted" | "unrequested")) && after.state == "queued";
    // §25.1: on a linked hub (`execution.control` set), never take new PRs or
    // start a new round for a finished/posted PR; already-in-flight rounds keep advancing (D3).
    if !intake && (before.is_none() || starting_new_round) {
        return Ok(());
    }
    if before.is_none() || starting_new_round {
        after.engine = Some(crate::control::store::effective_engine(None, crate::runtime::spawn_kind() == crate::runtime::Kind::Herdr).to_string());
    }
    let changed = before.as_ref().is_none_or(|b| serde_json::to_value(b).ok() != serde_json::to_value(&after).ok());
    if changed {
        super::save(&mut core, &mut after)?;
    }
    for ev in events {
        super::event(&mut core, &after, &ev.kind, ev.data, &Who::Hub)?;
    }
    Ok(())
}

/// Every PR one step along.
pub async fn advance(shared: &Shared, cfg: &Config) {
    let (prs, paused) = {
        let core = shared.lock();
        (super::all(&core).unwrap_or_default(), super::paused(&core))
    };
    let mut active = prs.iter().filter(|p| p.state == "reviewing" && p.phase() != "awaiting").count();
    for p in prs.into_iter().filter(|p| p.state != "cleaned" && cfg.repos.contains_key(&p.repo)) {
        let key = p.key();
        // On hold: no rounds, no polls, until you resume it.
        let held = {
            let core = shared.lock();
            super::docket_of(&core, &key).and_then(|d| core.store.state(&d).ok().flatten()).is_some_and(|s| s.hold.is_some())
        };
        if held {
            continue;
        }
        let Ok(Some(e)) = super::get(&shared.lock(), &key) else { continue };
        let att = match step(shared, cfg, e, paused, &mut active).await {
            Ok(a) => a,
            Err(err) => {
                say!("review: {key}: {err:#}");
                let round = super::get(&shared.lock(), &key).ok().flatten().map_or(0, |e| e.round);
                Some(Attention { kind: "error".into(), text: format!("{err:#}").chars().take(400).collect(), round })
            }
        };
        set_doing(shared, None);
        attend(shared, &key, att);
    }
}

/// Keep what needs you current: new ones go on the docket and notify you.
fn attend(shared: &Shared, key: &str, att: Option<Attention>) {
    let mut core = shared.lock();
    let was = core.review.attention.get(key).cloned();
    match att {
        None => {
            if was.is_some() {
                core.review.attention.remove(key);
                core.live_changed();
            }
        }
        Some(a) if Some(&a) != was.as_ref() => {
            core.review.attention.insert(key.to_string(), a.clone());
            if let Some(d) = super::docket_of(&core, key) {
                let _ = core.append(&d, "observed", &Who::Hub, Some(a.text.clone()), json!({ "what": "review-attention", "kind": a.kind, "round": a.round }));
                let _ = core.events.send(json!({ "type": "review", "key": key, "kind": a.kind, "docket": d }));
            }
            core.live_changed();
        }
        Some(_) => {}
    }
}

fn epoch() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn att(kind: &str, text: impl Into<String>, round: i64) -> Option<Attention> {
    Some(Attention { kind: kind.into(), text: text.into(), round })
}

async fn step(shared: &Shared, cfg: &Config, e: Pr, paused: bool, active: &mut usize) -> Result<Option<Attention>> {
    let key = e.key();
    match e.state.as_str() {
        "queued" => {
            if let (Some(t), Some(why)) = (e.start_failed_epoch, &e.start_error)
                && epoch() - t < START_BACKOFF
            {
                return Ok(att("start-failed", why.clone(), e.round + 1));
            }
            if paused || *active >= cfg.max_rounds {
                return Ok(None);
            }
            let cooldown = std::env::var("WH_REVIEW_COOLDOWN").ok().and_then(|v| v.parse().ok()).unwrap_or(COOLDOWN);
            if e.posted_at.as_deref().and_then(crate::time::secs_since).is_some_and(|s| s < cooldown) {
                return Ok(None);
            }
            *active += 1;
            set_doing(shared, Some(format!("Starting round {} of {}", e.round + 1, e.short())));
            let v2 = e.is_v2();
            let started = if v2 {
                // `v2::prep` (git fetch + `fetch_context`) runs outside `review::lock`
                // so effect hooks taking `try_lock` never contend with slow I/O.
                match super::v2::prep(shared, &key).await {
                    Ok(()) => {
                        let lock = super::lock(shared, &key);
                        let _g = lock.lock().await;
                        super::v2::start(shared, &key).await
                    }
                    Err(err) => Err(err),
                }
            } else {
                let lock = super::lock(shared, &key);
                let _g = lock.lock().await;
                match rounds::prep(shared, &key).await {
                    Ok(()) => rounds::start(shared, &key).await,
                    Err(err) => Err(err),
                }
            };
            if let Err(err) = started {
                let lock = super::lock(shared, &key);
                let _g = lock.lock().await;
                let mut core = shared.lock();
                if let Ok(Some(mut e)) = super::get(&core, &key) {
                    e.start_error = Some(format!("{err:#}"));
                    e.start_failed_epoch = Some(epoch());
                    super::save(&mut core, &mut e)?;
                }
                return Ok(att("start-failed", format!("{err:#}"), e.round + 1));
            }
            Ok(None)
        }
        "reviewing" => {
            if e.is_v2() {
                return super::v2::step_reviewing(shared, cfg, e).await;
            }
            let lock = super::lock(shared, &key);
            let _g = lock.lock().await;
            let Some(e) = super::get(&shared.lock(), &key)? else { return Ok(None) };
            if e.state != "reviewing" {
                return Ok(None);
            }
            let round = e.round;
            match e.phase() {
                "reviewer" => {
                    let p = rounds::progress(shared, &e);
                    if let Some((name, why)) = p.blocked {
                        let text = if p.total > 1 { format!("{name}: {why}") } else { why };
                        return Ok(att("blocked", text, round));
                    }
                    // A push: followed once the head holds still, while the
                    // reviewers work (read live when they're done, before
                    // the checker starts on a head that's gone).
                    match rounds::head_now(shared, &e, p.ready).await? {
                        rounds::Head::Moved(_) => {
                            set_doing(shared, Some(format!("Following {}'s new head", e.short())));
                            rounds::follow_head(shared, &key).await?;
                            return Ok(None);
                        }
                        rounds::Head::Settling if p.ready => return Ok(None),
                        _ => {}
                    }
                    // What's new goes to each reviewer that can take it now.
                    rounds::send_deltas(shared, &key).await?;
                    let Some(mut e) = super::get(&shared.lock(), &key)? else { return Ok(None) };
                    let p = rounds::progress(shared, &e);
                    if e.reviewers_done != Some(p.done) || e.reviewers_total != Some(p.total) {
                        e.reviewers_done = Some(p.done);
                        e.reviewers_total = Some(p.total);
                        super::save(&mut shared.lock(), &mut e)?;
                    }
                    if p.ready && rounds::caught_up(&e) {
                        if !p.stale.is_empty() {
                            say!("review: {key}: counting {} as done (still working, but finished a while ago)", p.stale.join(", "));
                        }
                        set_doing(shared, Some(format!("Checking {}", e.short())));
                        rounds::start_checker(shared, &key).await?;
                        return Ok(None);
                    }
                    // Done with the old head, but it couldn't be handed
                    // the new commits (it still reads as at work): say so,
                    // rather than wait without a word.
                    if p.ready {
                        let behind: Vec<String> = e.round_reviewer_list().into_iter().filter(|r| r.head.is_some() && r.head != e.round_head).map(|r| r.name).collect();
                        return Ok(att("behind", format!("{} hasn't taken the new commits yet; look at its pane, or dismiss the round", behind.join(", ")), round));
                    }
                    if let Some(name) = p.closed {
                        let text = if p.total > 1 { format!("the {name} reviewer's pane closed mid-round") } else { "the reviewer's pane closed mid-round".into() };
                        return Ok(att("pane-closed", text, round));
                    }
                    if let Some(name) = p.stalled {
                        return Ok(att("stalled", format!("the {name} reviewer went idle without finishing; look at its pane, or dismiss the round"), round));
                    }
                    Ok(None)
                }
                phase => {
                    let primary = e.worktree.clone().unwrap_or_default();
                    let st = rounds::status(Path::new(&primary));
                    if let Some(why) = st.strip_prefix("BLOCKED") {
                        return Ok(att("blocked", why.trim_start_matches(':').trim().to_string(), round));
                    }
                    if st == "AWAITING_APPROVAL" {
                        // Never ask you about (or post) a review of a head
                        // that's gone: the first time, read the PR's head
                        // live, not from the last scan, which can be minutes
                        // behind a push.
                        let first = phase != "awaiting";
                        match rounds::head_now(shared, &e, first).await? {
                            rounds::Head::Moved(_) => {
                                rounds::follow_head(shared, &key).await?;
                                return Ok(None);
                            }
                            // Neither asks you nor posts while pushes come in.
                            rounds::Head::Settling => return Ok(None),
                            rounds::Head::Same => {}
                        }
                        if first {
                            let mut core = shared.lock();
                            let Some(mut e) = super::get(&core, &key)? else { return Ok(None) };
                            e.phase = Some("awaiting".into());
                            super::save(&mut core, &mut e)?;
                            super::event(&mut core, &e, "awaiting", json!({ "round": round, "head": e.round_head }), &Who::Hub)?;
                        }
                        return match rounds::decide(shared, &key).await? {
                            rounds::Decided::Posted => Ok(None),
                            rounds::Decided::Waits(why) => Ok(att("ready", format!("the checked review is ready to post; it waits for you because {why}"), round)),
                            rounds::Decided::NotRule => Ok(att("ready", "the checked review is ready to post", round)),
                        };
                    }
                    // A push while the checker checks (or a post it made
                    // that was refused for one): what it checks is stale, so
                    // follow once the head holds still, not when it ends.
                    if phase == "checking" {
                        match rounds::head_now(shared, &e, st == "HEAD_MOVED").await? {
                            rounds::Head::Moved(_) => {
                                rounds::follow_head(shared, &key).await?;
                                return Ok(None);
                            }
                            rounds::Head::Settling if st == "HEAD_MOVED" => return Ok(None),
                            // Its post was refused, but the head is back
                            // where the round is: check again.
                            rounds::Head::Same if st == "HEAD_MOVED" => {
                                rounds::recheck(shared, &key).await?;
                                return Ok(None);
                            }
                            _ => {}
                        }
                    }
                    if phase == "checking" && st.starts_with("VERIFYING") {
                        let block = e
                            .checker_block
                            .clone()
                            .filter(|b| super::panes::state(shared, b).is_some())
                            .or_else(|| e.checker_pane.as_deref().and_then(|l| super::panes::find(shared, e.session_id.as_deref(), l)));
                        match block.and_then(|b| super::panes::state(shared, &b)) {
                            None => return Ok(att("pane-closed", "the checker's pane closed before it finished", round)),
                            Some((s, at)) if matches!(s.as_str(), "idle" | "done") => {
                                let since = at
                                    .and_then(|a| time::OffsetDateTime::parse(&a, &time::format_description::well_known::Rfc3339).ok())
                                    .map(|t| (time::OffsetDateTime::now_utc() - t).whole_seconds());
                                if since.is_some_and(|s| s >= rounds::STALLED) {
                                    return Ok(att("stalled", "the checker went idle without finishing; look at its pane, or dismiss the round", round));
                                }
                            }
                            _ => {}
                        }
                    }
                    Ok(None)
                }
            }
        }
        "posted" => {
            let lock = super::lock(shared, &key);
            let _g = lock.lock().await;
            let Some(e) = super::get(&shared.lock(), &key)? else { return Ok(None) };
            if e.state != "posted" {
                return Ok(None);
            }
            if e.is_v2() {
                super::v2::close_runs(shared, &e, "round posted");
                return super::v2::effect_attention(&shared.lock(), &e);
            }
            if e.pane.is_some() || e.checker_pane.is_some() {
                let checker = e.checker_block.clone().and_then(|b| super::panes::state(shared, &b)).map(|s| s.0);
                if checker.as_deref() != Some("working") {
                    rounds::close_panes(shared, &key).await?;
                }
            }
            Ok(None)
        }
        "merged" | "closed" => {
            let lock = super::lock(shared, &key);
            let _g = lock.lock().await;
            let Some(e) = super::get(&shared.lock(), &key)? else { return Ok(None) };
            if !matches!(e.state.as_str(), "merged" | "closed") {
                return Ok(None);
            }
            set_doing(shared, Some(format!("Cleaning up {}", e.short())));
            if e.is_v2() {
                super::v2::cleanup(shared, &key).await?;
            } else {
                rounds::cleanup(shared, &key).await?;
            }
            Ok(None)
        }
        _ => Ok(None),
    }
}

/// The checked review of the round in progress, in brief, once the
/// checker has written it.
pub(crate) fn draft_summary(p: &Pr) -> Value {
    if p.state != "reviewing" || p.phase() == "reviewer" {
        return Value::Null;
    }
    let Some(wt) = &p.worktree else { return Value::Null };
    let path = Path::new(wt).join(format!(".tmp/rounds/{}/review.verified.json", p.round));
    let Ok(text) = std::fs::read_to_string(path) else { return Value::Null };
    let Ok(d) = serde_json::from_str::<Value>(&text) else { return Value::Null };
    let total = d["findings"].as_array().map_or(0, Vec::len);
    let blocking = super::post::blocking_count(&d);
    let risk = if d["merge_risk"].is_object() { super::post::risk_level(&d["merge_risk"]).ok() } else { None };
    json!({ "event": d["event"], "verdict": d["verdict"].as_str().or(d["summary"].as_str()), "blocking": blocking, "non_blocking": total - blocking, "merge_risk": risk, "digest": super::rounds::draft_digest(&text) })
}

/// The protocol at a glance, for the app and `wh review`.
pub fn status(shared: &Shared) -> Value {
    // Under the lock, only what's kept: every PR (parsed once each, when
    // written: `Store::review_parsed`) with its docket, the config, and the
    // protocol's own state. The list is made after, with the files it reads.
    struct StatusRow {
        pr: std::sync::Arc<super::Pr>,
        docket: Option<String>,
        v2_draft: Value,
        review_effect: Option<String>,
    }
    let (prs, cfg, over, attention, top) = {
        let core = shared.lock();
        let rows = core.store.review_parsed().unwrap_or_default();
        // As before: one that doesn't read leaves the list empty.
        let prs: Vec<StatusRow> = rows
            .into_iter()
            .map(|r| {
                r.pr.map(|pr| {
                    let (v2_draft, review_effect) = if pr.is_v2() {
                        let eff = super::v2::current_review_effect(core.store.conn(), &pr).ok().flatten().map(|row| row.effect_id.hex());
                        (super::v2::draft_summary(&core, &pr), eff)
                    } else {
                        (Value::Null, pr.review_effect.clone())
                    };
                    StatusRow { pr, docket: r.docket, v2_draft, review_effect }
                })
            })
            .collect::<Result<_, _>>()
            .unwrap_or_default();
        let cfg = core.review.config.as_ref().map(|(c, _, _)| c.clone());
        let top = json!({
            "held": crate::fleet::controllers::held(&core, crate::fleet::controllers::Ctl::Review),
            "enabled": super::enabled(&core),
            "paused": super::paused(&core),
            "config_error": core.review.config_error,
            "last_scan_at": core.review.last_scan_at,
            "scan_error": core.review.scan_error,
            "doing": core.review.doing,
        });
        (prs, cfg, super::post_override(&core), core.review.attention.clone(), top)
    };
    let mode = cfg.as_ref().map(|c| super::post_with(over.clone(), c, None).kind());
    let rule = cfg.as_ref().map(|c| super::post_with(over.clone(), c, None).json());
    let list: Vec<Value> = prs
        .iter()
        .filter(|row| !row.pr.finished() || row.pr.cleaned_at.as_deref().and_then(crate::time::secs_since).is_some_and(|s| s < 7 * 86400))
        .filter(|row| row.pr.state != "cleaned" || row.pr.history.last().is_some())
        .map(|row| {
            let p = &*row.pr;
            let mut v = super::summary(p);
            let docket = row.docket.clone();
            let v2_draft = &row.v2_draft;
            let review_effect = &row.review_effect;
            v["full_key"] = json!(p.key());
            v["engine"] = json!(p.effective_engine());
            v["head"] = json!(p.head);
            v["round_head"] = json!(p.round_head);
            v["reviewers_done"] = json!(p.reviewers_done);
            v["reviewers_total"] = json!(p.reviewers_total);
            v["reviewers"] = json!(p.round_reviewer_list().iter().map(|r| json!({ "name": r.name, "agent": r.agent, "effort": r.effort, "run": r.run })).collect::<Vec<_>>());
            v["checker_effort"] = json!(p.checker_effort);
            v["checker_run"] = json!(p.checker_run);
            v["review_effect"] = json!(review_effect);
            v["start_error"] = json!(p.start_error);
            v["attention"] = json!(attention.get(&p.key()));
            v["posted_at"] = json!(p.posted_at);
            v["updated_at"] = json!(p.updated_at);
            // History is for a docket's panel; Recap has its own.
            v["history"] = if docket.is_some() { json!(p.history.iter().rev().collect::<Vec<_>>()) } else { json!([]) };
            v["draft"] = if p.is_v2() { v2_draft.clone() } else { draft_summary(p) };
            v["post_decision"] = json!(p.post_decision.as_ref().filter(|d| d["round"] == json!(p.round)));
            v["post"] = json!(cfg.as_ref().map(|c| super::post_with(over.clone(), c, Some(&p.repo)).kind()));
            v["docket"] = json!(docket);
            if p.finished() && docket.is_none() {
                v["implementation"] = Value::Null;
            }
            v
        })
        .collect();
    json!({
        "enabled": top["enabled"],
        "held": top["held"],
        "paused": top["paused"],
        "post": mode,
        "post_rule": rule,
        "post_override": over.as_ref().map(|p| p.kind()),
        "config": cfg.as_ref().map(|c| json!({
            "path": crate::paths::tilde(&c.path.to_string_lossy()),
            "repos": c.repo_list(),
            "reviewers": c.reviewers.iter().map(|r| json!({ "name": r.name, "agent": r.agent })).collect::<Vec<_>>(),
            "checker": c.checker, "post": c.post.kind(), "max_rounds": c.max_rounds, "poll_seconds": c.poll_seconds,
            "repo_posts": c.repos.iter().filter_map(|(slug, r)| r.post.as_ref().map(|p| (slug.clone(), p.json()))).collect::<serde_json::Map<String, Value>>(),
        })),
        "config_error": top["config_error"],
        "last_scan_at": top["last_scan_at"],
        "scan_error": top["scan_error"],
        "doing": top["doing"],
        "rex_reviewer_running": super::rex_reviewer_running(),
        "prs": list,
    })
}
