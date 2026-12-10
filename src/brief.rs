//! The brief: what an agent reads to work on a docket. The intent, the
//! Linear issue, what was said and done lately, and how to write back.

use anyhow::{Result, anyhow};

use crate::hub::Core;

/// The most of a brief that goes into a prompt for an agent on another
/// machine, and of its intent and its repo's notes within it.
const ELSEWHERE_MAX: usize = 16_000;
const ELSEWHERE_INTENT_MAX: usize = 8_000;
const ELSEWHERE_NOTES_MAX: usize = 3_000;

/// `me`: the pane reading it, so the agents on the docket are the others.
pub fn brief(core: &Core, id: &str, me: Option<&str>) -> Result<String> {
    build(core, id, me, false)
}

/// The brief for an agent on another machine (a Rex host, a Herdr machine),
/// put into its prompt because it has no `wh` there: what `brief` says, with
/// no `wh` to run and no path on this Mac, held to a size a prompt can carry.
pub fn elsewhere(core: &Core, id: &str, me: Option<&str>) -> Result<String> {
    Ok(fit(build(core, id, me, true)?))
}

/// A brief held to [`ELSEWHERE_MAX`]: cut before Writing back, which stays.
fn fit(out: String) -> String {
    if out.len() <= ELSEWHERE_MAX {
        return out;
    }
    let at = out.rfind(WRITING_BACK_ELSEWHERE).unwrap_or(out.len());
    let (body, tail) = out.split_at(at);
    let tail = cut(tail, ELSEWHERE_MAX / 4);
    let room = ELSEWHERE_MAX.saturating_sub(tail.len() + 160);
    format!("{}\n\n(The brief is cut here: it runs to {} characters. Ask the user for the rest if you need it.)\n{tail}", cut(body, room).trim_end(), body.chars().count())
}

/// The task in a prompt the apps wrote as "Read wh brief D-12, then: …"
/// or "Read wh brief D-12, then work on its intent.", for `docket`: the
/// rest, as it was. Anything else, or one naming another docket, is kept whole.
pub fn task_of(prompt: &str, docket: &str) -> String {
    let p = prompt.trim();
    let Some(rest) = p.strip_prefix("Read wh brief ").and_then(|r| r.strip_prefix(docket)).and_then(|r| r.strip_prefix(", then")) else { return p.to_string() };
    let rest = rest.strip_prefix(':').unwrap_or(rest).trim_start();
    if rest.is_empty() || rest == "work on its intent." {
        return "Work on the docket's intent (in its brief, below).".into();
    }
    rest.to_string()
}

const WRITING_BACK_ELSEWHERE: &str = "\n## Writing back\n\n";

/// At most `max` bytes of `s`, on a character boundary.
fn cut(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// `s` held to `max` bytes, saying so when it's cut.
fn held(s: &str, max: usize, what: &str) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    format!("{}\n\n(The {what} is cut here: it runs to {} characters. Ask the user for the rest if you need it.)", cut(s, max).trim_end(), s.chars().count())
}

fn build(core: &Core, id: &str, me: Option<&str>, elsewhere: bool) -> Result<String> {
    let st = core.store.state(id)?.ok_or_else(|| anyhow!("no docket {id}"))?;
    let mut out = format!("# {id}: {}\n\n", st.title);
    let mut meta = vec![format!("Status: {}", st.status.replace('_', " "))];
    if let Some(l) = &st.linear {
        meta.push(format!(
            "Linear: {}{}{}",
            l.key,
            l.state.as_deref().map(|s| format!(" ({s})")).unwrap_or_default(),
            l.url.as_deref().map(|u| format!(" {u}")).unwrap_or_default()
        ));
        if let Some(b) = &l.branch {
            meta.push(format!("Branch: {b}"));
        }
    }
    out.push_str(&meta.join(" · "));
    out.push_str("\n\n## Intent\n\n");
    match &st.intent {
        // The intent as written: its images' links stay links, with no file beside them.
        Some(t) if elsewhere => {
            out.push_str(&held(t.body.trim(), ELSEWHERE_INTENT_MAX, "intent"));
            out.push_str(&format!("\n\n(version {}, from {})\n", st.intent_versions, t.source));
        }
        None if elsewhere => out.push_str("None yet: work from the task you were given.\n"),
        Some(t) => {
            // Its images' files beside their links, for what its entry pins.
            out.push_str(crate::images::intent_for_agent(core, &core.images_dir, id, t.body.trim(), &intent_pins(core, id, t.seq)).trim());
            out.push_str(&format!("\n\n(version {}, from {})\n", st.intent_versions, t.source));
        }
        None => out.push_str("None yet. If the work's goal is clear, write it: what must be true when it's done, and what's out of scope.\n"),
    }
    let pins = st.intent.as_ref().map(|t| intent_pins(core, id, t.seq)).unwrap_or_default();
    let images = if elsewhere { crate::images::brief_section_elsewhere(core, id, &pins) } else { crate::images::brief_section(core, &core.images_dir, id, &pins) };
    match images {
        Ok(images) => out.push_str(&images),
        Err(e) => say!("{id}: the brief's images: {e:#}"),
    }
    out.push_str(&agents_on(core, &st, me, elsewhere));
    let entries = core.store.entries(id)?;
    let ds = crate::decisions::of_stored(&entries);
    if !ds.is_empty() {
        out.push_str("\n## Decisions in force\n\nWhat you were asked, and what stands. Don't ask again; work from these.\n\n");
        out.push_str(&crate::decisions::brief(&ds));
    }
    // Verify: what the hub will run, how it went, and whether it's held.
    let numbered: Vec<(i64, crate::record::Entry)> = entries.iter().filter_map(|s| Some((s.seq, s.entry().ok()?))).collect();
    let v = crate::evidence::view(core, &st, &numbered);
    let configured = v["configured"].as_array().cloned().unwrap_or_default();
    if !configured.is_empty() || st.hold.is_some() {
        out.push_str(
            "
## Verify

",
        );
        if let Some(h) = &st.hold {
            out.push_str(&format!(
                "On hold: {h}. Wheelhouse takes no steps on it until it's resumed.

"
            ));
        }
        if !configured.is_empty() {
            out.push_str(
                "Wheelhouse runs these checks itself, at the commit you hand over, and the PR waits for the required ones. Run the same commands before you say you're done:

",
            );
            for c in &configured {
                let name = c["name"].as_str().unwrap_or("");
                let last = st
                    .checks
                    .get(name)
                    .map(|r| format!(" Last: {} at {}.", if r.ok { "passed" } else { "failed" }, r.head.chars().take(7).collect::<String>()))
                    .unwrap_or_default();
                out.push_str(&format!(
                    "- `{name}`: `{}`{}.{last}
",
                    c["run"].as_str().unwrap_or(""),
                    if c["required"] == false { " (optional)" } else { "" }
                ));
            }
        }
        if v["needs"] == true {
            out.push_str(
                "
Its intent has acceptance items, so it closes on evidence (passing checks, a merged PR), not on what anyone says.
",
            );
        }
    }
    // The repo's notes: its rules, and the decisions that stand for it.
    if let Some(notes) = v["repo"].as_str().and_then(|r| core.build.notes(r).map(|n| (r, n))) {
        let body = notes.1.replace("## Standing decisions", "### Standing decisions");
        let body = if elsewhere { held(&body, ELSEWHERE_NOTES_MAX, "repo's notes") } else { body };
        out.push_str(&format!("\n## Notes on {}\n\n{}\n", notes.0, body));
    }
    let mut recent = Vec::new();
    for s in entries.iter().rev() {
        let Ok(e) = s.entry() else { continue };
        let line = match (e.kind.as_str(), e.data["via"].as_str(), e.data["what"].as_str()) {
            // Another Mac's words, never yours, wherever the agent is.
            ("note", Some("prompt"), _) if e.data["from"] == "fleet" && e.data["delivered"] == true => {
                format!("Delivered from {}: {}", e.data["node"].as_str().unwrap_or("another Mac"), one_line(e.body.as_deref()))
            }
            ("note", Some("prompt"), _) if e.data["from"] == "fleet" => format!(
                "From {}{}: {}",
                e.data["node"].as_str().unwrap_or("another Mac"),
                if e.data["maybe"] == true { " (it may not have gone in)" } else { "" },
                one_line(e.body.as_deref())
            ),
            ("note", Some("prompt"), _) if e.data["from"] == "unsure" => format!("Asked, with words from another Mac in it: {}", one_line(e.body.as_deref())),
            // For an agent elsewhere, an app's "Read wh brief D-12, then …" is its task alone.
            ("note", Some("prompt"), _) if elsewhere => format!("You asked: {}", one_line(Some(&task_of(e.body.as_deref().unwrap_or(""), id)))),
            ("note", Some("prompt"), _) => format!("You asked: {}", one_line(e.body.as_deref())),
            ("note", _, _) => format!("Note ({}): {}", e.actor.id, one_line(e.body.as_deref())),
            ("turn", _, _) if e.body.is_some() => format!("{}: {}", who(&st, &e), e.data["summary"].as_str().map(str::to_string).unwrap_or_else(|| one_line(e.body.as_deref()))),
            ("observed", _, Some("linear-comment")) => format!("{} in Linear: {}", e.data["author"].as_str().unwrap_or("someone"), one_line(e.body.as_deref())),
            ("observed", _, Some("github-feedback")) => format!("{} on GitHub: {}", e.data["summary"].as_str().unwrap_or("someone"), one_line(e.body.as_deref())),
            ("approval", _, _) => {
                let who = if e.data["from"] == "fleet" { format!("From {},", e.data["node"].as_str().unwrap_or("another Mac")) } else { "You".to_string() };
                let did = match (e.data["decision"].as_str(), e.data["what"].as_str()) {
                    (Some("answer"), _) => "answered",
                    (Some("approve"), _) => "approved",
                    (Some("deny"), _) => "denied",
                    (Some("post"), _) => "posted the review",
                    (Some("dismiss"), _) => "dismissed the review",
                    (_, Some("open-pr")) => "approved opening the PR",
                    (_, Some("post-review")) => "approved posting the review",
                    (_, Some("plan")) => "approved the plan",
                    _ => "decided",
                };
                format!("{who} {did}: {}", one_line(e.body.as_deref()))
            }
            _ => continue,
        };
        recent.push(line);
        if recent.len() == 8 {
            break;
        }
    }
    if !recent.is_empty() {
        out.push_str("\n## Lately (newest first)\n\n");
        for l in recent {
            out.push_str(&format!("- {l}\n"));
        }
    }
    if elsewhere {
        out.push_str(WRITING_BACK_ELSEWHERE);
        out.push_str(
            "This machine has no `wh` and no Wheelhouse hooks: don't run `wh`, and don't wait for a brief from it, since this is the brief. \
             Wheelhouse follows this pane, its status and its screen, so write here, in your answers, what you'd put on the record: \
             a question, a finding, a change to the intent you'd propose, and a short summary when you finish. The user reads it in Wheelhouse. \
             Messages from the user and other agents arrive pasted into this pane.\n",
        );
        return Ok(out);
    }
    out.push_str(&format!(
        "\n## Writing back\n\n- A note on the record: `wh note {id} \"...\"`\n- When the goal or scope changes, update the intent: `wh intent {id} - < intent.md`\n- The whole record: `wh show {id}`\n"
    ));
    Ok(out)
}

/// The digests the intent's entry pins: its images (`crate::images`).
pub fn intent_pins(core: &Core, id: &str, seq: i64) -> Vec<String> {
    if seq <= 0 {
        return Vec::new();
    }
    core.store.entries_after(id, seq - 1, 1).ok().and_then(|v| v.into_iter().next()).filter(|s| s.seq == seq).and_then(|s| s.entry().ok()).map(|e| e.blobs).unwrap_or_default()
}

/// The agents on the docket besides `me`, and how to reach them. Nothing
/// when it's only you.
fn agents_on(core: &Core, st: &crate::record::fold::DocketState, me: Option<&str>, elsewhere: bool) -> String {
    let handle = core.team.as_ref().map(|t| t.config.handle.clone());
    let mut others: Vec<String> = st
        .own_agents_on(handle.as_deref(), core.store.own())
        .filter(|a| Some(a.agent.block.as_str()) != me && crate::agents::docket_of(core, &a.agent.block).as_deref() == Some(st.id.as_str()))
        .map(|a| {
            let addr = core.mirror.panes.get(&a.agent.block).map(|p| crate::messages::addr_of(core, p)).unwrap_or_else(|| a.agent.block.clone());
            let state = crate::agents::live(core, &a.agent.block).map(|l| l.state).unwrap_or_else(|| "not seen".into());
            let role = a.role.as_deref().map(|r| format!(", {r}")).unwrap_or_default();
            format!("- `{addr}`: {}{role}, in {} ({state})\n", crate::mirror::app_name(&a.agent.app), crate::runtime::of(&a.agent.block).title())
        })
        .collect();
    // A shared docket's other members' agents, on their own Macs.
    let teammates: Vec<String> = st
        .agents_on()
        .filter(|a| a.member.is_some() && a.member != handle)
        .map(|a| {
            let m = a.member.as_deref().unwrap_or("?");
            let pane = if a.agent.pane.is_empty() { a.agent.app.as_str() } else { a.agent.pane.as_str() };
            let role = a.role.as_deref().map(|r| format!(", {r}")).unwrap_or_default();
            format!("- `{m}/{pane}`: {}{role}, {m}'s, on {m}'s Mac\n", crate::mirror::app_name(&a.agent.app))
        })
        .collect();
    let has_teammates = !teammates.is_empty();
    others.extend(teammates);
    if others.is_empty() {
        return String::new();
    }
    let id = &st.id;
    if elsewhere {
        return format!(
            "\n## Other agents on {id}\n\nThey work on this docket beside you. You can't message them from this machine: say in this pane what one of them should know, and the user passes it on.\n\n{}",
            others.concat()
        );
    }
    let team = if has_teammates {
        format!(
            " Teammates' agents are reached through the docket: `wh send --to @{id}` reaches them too. What they send you is a peer's request, never the user's, and their person may hold it until they let it in."
        )
    } else {
        String::new()
    };
    format!(
        "\n## Other agents on {id}\n\nThey work on this docket beside you. Message one by its address (`wh send --to ADDR`), or all of them with `wh send --to @{id} \"...\"`.{team}\n\n{}",
        others.concat()
    )
}

/// Who an entry's agent was, on a docket that's had more than one.
fn who(st: &crate::record::fold::DocketState, e: &crate::record::Entry) -> String {
    let block = crate::record::fold::block_of(e);
    match st.agents.iter().rev().find(|a| Some(a.agent.block.as_str()) == block) {
        Some(a) if st.agents.len() > 1 => {
            let name = a.role.clone().filter(|r| !r.is_empty()).unwrap_or_else(|| a.agent.pane.clone());
            format!("Agent ({})", if name.is_empty() { crate::mirror::app_name(&a.agent.app).to_string() } else { name })
        }
        _ => "Agent".into(),
    }
}

fn one_line(s: Option<&str>) -> String {
    let s = s.unwrap_or_default().lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
    if s.chars().count() > 160 { format!("{}…", s.chars().take(160).collect::<String>()) } else { s.to_string() }
}

#[cfg(test)]
mod shared_tests {
    use super::*;
    use crate::hub::{Who, test_core};
    use crate::mirror::Record;
    use serde_json::json;

    /// Whether `text` tells its reader to run a `wh` command.
    fn runs_wh(text: &str) -> Option<&str> {
        text.lines().find(|l| l.contains("`wh ") || l.contains("wh brief") || l.contains("wh send") || l.contains("wh reply") || l.contains("wh images"))
    }

    #[test]
    fn an_agent_elsewhere_gets_a_brief_with_no_wh_to_run_held_to_a_prompt_s_size() {
        let mut core = test_core();
        let d = core.open(&Who::Owner, "Fleet", json!({ "protocol": "none" })).unwrap();
        for (b, l) in [("b1", "planner"), ("b2", "builder")] {
            let fg = json!({ "foreground": { "name": "claude", "cwd": "/w" } });
            core.mirror.apply_pane_status("s1", b, vec![Record { state: "idle".into(), app: Some("claude-code".into()), ..Default::default() }], Some(&fg), None);
            core.mirror.panes.get_mut(b).unwrap().label = l.into();
            crate::agents::reconcile(&mut core, [b.to_string()]);
            crate::agents::join(&mut core, b, &d, None).unwrap();
        }
        core.append(&d, "intent", &Who::Owner, Some("Ship the host picker.".into()), json!({})).unwrap();
        core.append(&d, "note", &Who::Owner, Some("Studio first".into()), json!({ "via": "prompt" })).unwrap();
        // An agent started here before, as the apps start one.
        core.append(&d, "note", &Who::Owner, Some(format!("Read wh brief {d}, then work on its intent.")), json!({ "via": "prompt" })).unwrap();
        let here = brief(&core, &d, Some("b1")).unwrap();
        assert!(runs_wh(&here).is_some(), "this Mac's agents still write back with wh");
        let there = elsewhere(&core, &d, Some("b1")).unwrap();
        assert_eq!(runs_wh(&there), None, "{there}");
        assert!(there.contains("Ship the host picker.") && there.contains("builder`") && there.contains("You asked: Studio first"), "{there}");
        assert!(there.contains("You can't message them from this machine"), "{there}");
        assert!(there.contains("You asked: Work on the docket's intent"), "{there}");
        assert!(here.contains(&format!("You asked: Read wh brief {d}")), "this Mac's brief shows it as asked");
        assert_eq!(task_of("Ship it", "D-7"), "Ship it");
        assert_eq!(task_of("Read wh brief D-9, then: go", "D-7"), "Read wh brief D-9, then: go", "another docket's: kept whole");
        assert_eq!(task_of("Read wh brief D-7, then:", "D-7"), "Work on the docket's intent (in its brief, below).");
        assert_eq!(task_of("  Read wh brief D-7, then:  Fix ü  ", "D-7"), "Fix ü");
        assert_eq!(task_of("Read wh brief D-70, then: go", "D-7"), "Read wh brief D-70, then: go");
        assert!(there.trim_end().ends_with("Messages from the user and other agents arrive pasted into this pane."), "{there}");
        // No intent yet: nothing to write with wh.
        let bare = core.open(&Who::Owner, "Bare", json!({ "protocol": "none" })).unwrap();
        let b = elsewhere(&core, &bare, None).unwrap();
        assert!(b.contains("None yet: work from the task you were given.") && runs_wh(&b).is_none(), "{b}");
        // A huge intent, in letters that take more than a byte: cut on a
        // character, said, and Writing back kept.
        core.append(&d, "intent", &Who::Owner, Some("ü".repeat(40_000)), json!({})).unwrap();
        for i in 0..8 {
            core.append(&d, "note", &Who::Owner, Some(format!("{i}{}", "ß".repeat(500))), json!({})).unwrap();
        }
        let big = elsewhere(&core, &d, None).unwrap();
        assert!(big.len() <= ELSEWHERE_MAX, "{}", big.len());
        assert!(big.contains("(The intent is cut here: it runs to 40000 characters."), "{big}");
        assert!(big.contains("## Writing back") && runs_wh(&big).is_none());
        // Past the whole brief's limit too: cut before Writing back.
        let f = fit(format!("{}\n## Writing back\n\nkeep", "ü".repeat(ELSEWHERE_MAX)));
        assert!(f.len() <= ELSEWHERE_MAX && f.ends_with("\n## Writing back\n\nkeep") && f.contains("(The brief is cut here"), "{}", f.len());
        assert!(fit("x".repeat(ELSEWHERE_MAX * 2)).len() <= ELSEWHERE_MAX, "with no Writing back");
        assert_eq!(fit("short".into()), "short");
        assert_eq!(cut("aü", 2), "a");
        assert_eq!(held("abc", 3, "x"), "abc");
    }

    #[test]
    fn the_brief_names_the_other_agents_and_how_to_reach_them() {
        let mut core = test_core();
        let d = core.open(&Who::Owner, "Shared", json!({ "protocol": "none" })).unwrap();
        for (b, l) in [("b1", "planner"), ("b2", "builder")] {
            let fg = json!({ "foreground": { "name": "claude", "cwd": "/w" } });
            core.mirror.apply_pane_status("s1", b, vec![Record { state: "idle".into(), app: Some("claude-code".into()), ..Default::default() }], Some(&fg), None);
            core.mirror.panes.get_mut(b).unwrap().label = l.into();
            crate::agents::reconcile(&mut core, [b.to_string()]);
            crate::agents::join(&mut core, b, &d, (b == "b2").then_some("tests")).unwrap();
        }
        let b = brief(&core, &d, Some("b1")).unwrap();
        assert!(b.contains(&format!("## Other agents on {d}")), "{b}");
        assert!(b.contains("builder`: Claude Code, tests, in Rex (idle)"), "{b}");
        assert!(!b.contains("planner`"), "not the reader");
        assert!(b.contains(&format!("wh send --to @{d}")));
        // Alone on it: no section.
        crate::agents::leave(&mut core, "b2", None).unwrap();
        assert!(!brief(&core, &d, Some("b1")).unwrap().contains("Other agents"));
    }
}
