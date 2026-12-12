//! Starting an agent on a docket: Claude Code, Codex, Antigravity or Pi, in a new tab of the
//! `wheelhouse` session on the spawn runtime (Rex, or Herdr), in a folder,
//! with your prompt. The docket comes
//! first, and the pane is named after it (`wheelhouse/D-12`), so others can
//! message it.

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::agents;
use crate::hosts::Host;
use crate::hub::{Shared, Who};
use crate::record::fold::AgentRef;

pub const SESSION: &str = "wheelhouse";

pub fn program(app: &str) -> Result<(&'static str, &'static str)> {
    match app {
        "" | "claude" | "claude-code" => Ok(("claude", "claude-code")),
        "codex" => Ok(("codex", "codex")),
        "agy" | "antigravity" => Ok(("agy", "agy")),
        "pi" => Ok(("pi", "pi")),
        other => bail!("Wheelhouse starts Claude Code, Codex, Antigravity or Pi, not {other}"),
    }
}

fn expand(cwd: &str) -> String {
    let home = crate::paths::home().to_string_lossy().into_owned();
    match cwd.trim() {
        "" | "~" => home,
        s if s.starts_with("~/") => format!("{home}{}", &s[1..]),
        s => s.to_string(),
    }
}

/// `docket`: an existing docket to work on, instead of a new one. It must be
/// open; agents already on it stay, and this one joins them. `host`: where
/// (crate::hosts), this Mac when `None`. On a Herdr machine it opens in
/// Herdr, on a Rex host in Rex, whichever runtime new agents open in.
pub async fn start(shared: &Shared, app: &str, cwd: &str, prompt: Option<&str>, title: Option<&str>, docket: Option<&str>, host: Option<&str>) -> Result<Value> {
    let (bin, app) = program(app)?;
    let host = crate::hosts::Host::parse(host.unwrap_or(""))?;
    // A Rex host its follower doesn't reach now: said at once, not after
    // `rex -S` gives up.
    if let Host::Rex(h) = &host {
        let link = shared.lock().mirror.host_links.get(h).cloned();
        match link {
            Some(l) if l.connected => {}
            Some(l) => bail!("{h} isn't reached now{}: start it on another host, or once it's back", l.error.map(|e| format!(" ({e})")).unwrap_or_default()),
            None => bail!("{h} isn't followed yet: if it's in `rex hosts`, Wheelhouse is still connecting to it, so try again in a moment"),
        }
    }
    let (cwd, shown) = match &host {
        Host::Local => {
            let cwd = expand(cwd);
            if !std::path::Path::new(&cwd).is_dir() {
                bail!("{cwd} isn't a folder on this Mac");
            }
            let shown = crate::paths::tilde(&cwd);
            (cwd, shown)
        }
        // The folder as that machine sees it; shown with the host's name.
        remote => {
            let abs = crate::hosts::resolve(remote, cwd).await?;
            let shown = format!("{}:{abs}", crate::hosts::host_name(remote));
            (abs, shown)
        }
    };
    let prompt = prompt.map(str::trim).filter(|p| !p.is_empty());
    let (docket, made, session, others, name, sent) = {
        let mut core = shared.lock();
        let (t, src) = match (title.map(str::trim).filter(|t| !t.is_empty()), prompt.and_then(agents::title_from)) {
            (Some(t), _) => (t.to_string(), "person"),
            (None, Some(t)) => (t, "prompt"),
            (None, None) => (format!("{} in {}", crate::mirror::app_name(app), shown), "pane"),
        };
        let made = docket.is_none();
        let id = match docket {
            Some(d) => {
                let st = core.store.state(d)?.ok_or_else(|| anyhow::anyhow!("no docket {d}"))?;
                if !st.is_open() {
                    bail!("{d} is {}: reopen it first", st.status.replace('_', " "));
                }
                if let Some(h) = &st.hold {
                    bail!("{d} is on hold ({h}): resume it first");
                }
                d.to_string()
            }
            None => core.open(&Who::Owner, &t, json!({ "protocol": "agent", "title_source": src, "started": true }))?,
        };
        let kind = runtime_for(&host);
        let session = core.mirror.sessions.values().find(|s| s.runtime == kind && s.label == SESSION && s.host.as_deref() == host_of_session(&host)).map(|s| s.session_id.clone());
        // Nothing below fails once a docket is made for this start, but the pane's opening.
        let others = core.store.state(&id).ok().flatten().map_or(0, |st| st.agents_on().filter(|a| agents::live(&core, &a.agent.block).is_some()).count());
        let name = pane_name(&core, &id);
        // An agent on another machine has no `wh` there: its brief comes with its prompt.
        // Started with no task, it still gets the brief, and waits.
        let sent = match (&host, prompt) {
            (Host::Local, p) => p.map(str::to_string),
            (remote, p) => {
                let brief = crate::brief::elsewhere(&core, &id, None).unwrap_or_else(|e| {
                    say!("{id}: the brief for an agent on {}: {e:#}", crate::hosts::host_name(remote));
                    format!("# {id}\n\n(Wheelhouse couldn't put its brief together: ask the user for it.)\n")
                });
                Some(prompt_elsewhere(p, &id, &crate::hosts::host_name(remote), &brief))
            }
        };
        (id, made, session, others, name, sent)
    };
    // A runtime starts the agent from its own server, with its short login
    // PATH (`rex run` from Rex Server, `hc run` from herdr-core): no nvm,
    // pyenv or the rest `.zshrc` adds, so hooks that run `node` fail. It gets your shell's PATH, as Build's and Review's do.
    let rt = runtime_for(&host).get();
    let opened = async {
        let mut argv = match host {
            Host::Local => {
                let path = tokio::task::spawn_blocking(|| crate::review::agentcli::agent_path(&[])).await.context("reading your shell's PATH")?;
                let mut v = vec!["env".to_string()];
                // Strip the other runtime's pane variables so a leaked environment
                // from one multiplexer never confuses hooks inside the other.
                let unset: &[&str] = match rt.kind() {
                    crate::runtime::Kind::Herdr => &["REX_BLOCK", "REX_SESSION", "REX_CLIENT", "REX_SERVER"],
                    crate::runtime::Kind::Rex => &["HC_TERMINAL_ID", "HC_SCOPE", "HC_TERMINAL_SOCKET"],
                };
                for k in unset {
                    v.push("-u".into());
                    v.push((*k).into());
                }
                v.push(format!("PATH={path}"));
                v.push(bin.to_string());
                v
            }
            // Another machine: its own login shell's PATH, not this Mac's.
            _ => remote_argv(bin),
        };
        if let Some(p) = &sent {
            argv.extend(prompt_args(app, p));
        }
        rt.open(session.as_deref(), SESSION, &name, &cwd, &argv, crate::runtime::Place::Tab, host.on()).await
    };
    let created = match opened.await {
        Ok(c) => c,
        Err(e) => {
            let e = e.context(format!("starting {bin} in {} on {}", rt.kind().title(), crate::hosts::host_name(&host)));
            // The pane may be open, with its task: the docket stays, saying
            // so, and nothing is opened again.
            if crate::runtime::maybe_created(&e) {
                let place = format!("{SESSION}/{name}{}", if matches!(host, Host::Local) { String::new() } else { format!(" on {}", host.id()) });
                let mut core = shared.lock();
                let note = format!("Its agent may have started: {e:#}. Look for the pane {place} before starting another, and close {docket} if there's none.");
                if let Err(x) = core.append(&docket, "note", &Who::Hub, Some(note), json!({ "start": "unknown", "pane": place })) {
                    say!("{docket}: its agent may have started in {place}, and it couldn't be noted: {x:#}");
                }
                return Err(e.context(format!("{docket} stays open: its agent may have started")));
            }
            // A docket made for this start, with nothing on it: it goes, the reason first.
            if made {
                let mut core = shared.lock();
                let note = core.append(&docket, "note", &Who::Hub, Some(format!("Its agent didn't start: {e:#}")), json!({}));
                if let Err(x) = note.and_then(|_| core.append(&docket, "set", &Who::Hub, None, json!({ "status": "dropped" }))) {
                    say!("{docket}: couldn't drop it after its start failed: {x:#}");
                }
            }
            return Err(e);
        }
    };
    let mut core = shared.lock();
    let agent = AgentRef { app: app.into(), host: host.id(), block: created.block_id.clone(), rex_session: SESSION.into(), pane: name.clone(), cwd: Some(shown) };
    // The runtime may have shown the new pane to the mirror first, and it got a
    // docket of its own: that one goes, and the pane is this docket's.
    if let Some(other) = core.agents.by_block.get(&created.block_id).map(|t| t.docket.clone()).filter(|d| *d != docket) {
        core.append(&other, "set", &Who::Hub, None, json!({ "status": "dropped" }))?;
        core.append(&other, "release", &Who::Hub, None, json!({ "reason": format!("it's {docket}, started from Wheelhouse") }))?;
    }
    agents::adopt(&mut core, &docket, &agent, prompt);
    core.append(&docket, "claim", &Who::Hub, None, json!({ "source": "wheelhouse", "agent": agent }))?;
    if core.store.state(&docket)?.is_some_and(|s| s.status == "todo") {
        core.append(&docket, "set", &Who::Hub, None, json!({ "status": "in_progress" }))?;
    }
    if let Some(p) = prompt {
        core.append(&docket, "note", &Who::Owner, Some(p.to_string()), json!({ "via": "prompt", "from": "wheelhouse", "block": created.block_id }))?;
    }
    Ok(json!({ "docket": docket, "block": created.block_id, "pane": format!("{SESSION}/{name}"), "others": others }))
}

/// The first prompt for an agent on another machine, which has no `wh`:
/// the task, without the apps' "Read wh brief D-12, then", and the
/// docket's brief after it. Images the prompt names by their paths on this
/// Mac are named only.
fn prompt_elsewhere(prompt: Option<&str>, docket: &str, host: &str, brief: &str) -> String {
    let task = match prompt {
        Some(p) => strip_image_paths(&crate::brief::task_of(p, docket)),
        None => "There's no task yet: read the brief below, say in a line that you have it, and wait for the user's instructions in this pane.".into(),
    };
    format!(
        "{task}\n\n---\n\nYou're working on Wheelhouse docket {docket}, on {host}. This machine has no `wh`, so the docket's brief comes with this prompt instead:\n\n{}",
        brief.trim_end()
    )
}

/// A prompt's images, as `crate::images::block` lists them with their paths
/// on this Mac: named by their files' names instead, with their captions
/// and pins kept, since an agent elsewhere can't open them.
fn strip_image_paths(task: &str) -> String {
    let mut out = Vec::new();
    let mut in_block = false;
    for line in task.split('\n') {
        if line.starts_with("An image comes with this (") || line.starts_with("Images come with this (") {
            in_block = true;
            out.push("Images come with this, on the user's Mac, not on this machine: ask the user if you need to know more than this says.".to_string());
            continue;
        }
        let numbered = line.split_once(". ").filter(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        match numbered {
            Some((n, rest)) if in_block && (rest.starts_with('/') || rest.starts_with('(')) => {
                // `/…/name.png (640×480): caption`, or `(not on this Mac yet: …)`.
                let end = rest.find([' ', ':']).unwrap_or(rest.len());
                let (path, after) = rest.split_at(end);
                let name = if path.starts_with('/') { path.rsplit('/').next().unwrap_or(path).to_string() } else { "an image".to_string() };
                let after = if path.starts_with('(') { "" } else { after };
                out.push(format!("{n}. {name}{after}"));
            }
            _ => {
                in_block &= line.starts_with("   ") || line.is_empty();
                out.push(line.to_string());
            }
        }
    }
    out.join("\n")
}

/// The runtime an agent on `host` opens in: a Herdr machine's is Herdr, a
/// Rex host's Rex, and this Mac's the one new agents open in.
fn runtime_for(host: &Host) -> crate::runtime::Kind {
    match host {
        Host::Local => crate::runtime::spawn_kind(),
        Host::Herdr(_) => crate::runtime::Kind::Herdr,
        Host::Rex(_) => crate::runtime::Kind::Rex,
    }
}

/// The `host` a session in the mirror carries for this host: a Rex host's
/// label, and none for this Mac or a Herdr machine (herdr-core here holds
/// every machine's terminals).
fn host_of_session(host: &Host) -> Option<&str> {
    match host {
        Host::Rex(h) => Some(h),
        _ => None,
    }
}

/// The program on another machine, through its own shell started as you
/// log in (interactive and login, as this Mac's PATH is read), so it gets
/// that machine's PATH (nvm and the rest). The program and its arguments
/// stay arguments, never shell text.
fn remote_argv(bin: &str) -> Vec<String> {
    vec!["/bin/sh".into(), "-c".into(), REMOTE_SH.into(), "sh".into(), bin.into()]
}

const REMOTE_SH: &str = r#"exec "${SHELL:-/bin/sh}" -i -l -c 'exec "$@"' sh "$@""#;

/// The words after the program that give it its first prompt.
fn prompt_args(app: &str, p: &str) -> Vec<String> {
    match app {
        // agy's `-i` takes the next word: a prompt that starts with `-`
        // gets a space first, so it's never read as a flag.
        "agy" => vec!["-i".into(), if p.starts_with('-') { format!(" {p}") } else { p.to_string() }],
        // Pi reads a word that starts with `@` as a file to attach, even
        // after `--`: a space first keeps it the prompt.
        "pi" => vec!["--".into(), if p.starts_with('@') { format!(" {p}") } else { p.to_string() }],
        // After `--`, a prompt that starts with `-` is a prompt, never a flag.
        _ => vec!["--".into(), p.to_string()],
    }
}

/// The new pane's name: the docket's (`D-12`), or with agents on it already,
/// the first of `D-12-2`, `D-12-3`, … that no pane in the session has.
fn pane_name(core: &crate::hub::Core, docket: &str) -> String {
    let taken = |n: &str| core.mirror.panes.values().any(|p| p.label == n && core.mirror.session_label(&p.session_id) == SESSION);
    if !taken(docket) {
        return docket.to_string();
    }
    (2..).map(|i| format!("{docket}-{i}")).find(|n| !taken(n)).unwrap_or_else(|| docket.to_string())
}

/// Folders an agent could start in: where agents have worked, Build's and
/// Review's checkouts, and each one's git worktrees (not Wheelhouse's own,
/// under `~/.local/share`). With a docket, `suggested` is where it should
/// start: its last agent's folder, its Build's worktree, or a folder its
/// intent or notes name.
pub async fn folders(shared: &Shared, docket: Option<&str>) -> Result<Value> {
    let (mut seen, text, last, worktree) = {
        let core = shared.lock();
        let mut states = core.store.states()?;
        states.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        let mut seen: Vec<String> = states.iter().filter_map(|s| s.agent.as_ref()?.cwd.clone()).collect();
        if let Some((c, _, _, _)) = &core.build.config {
            seen.extend(c.repos.values().map(|r| crate::paths::tilde(&r.checkout.to_string_lossy())));
        }
        let (mut text, mut last, mut worktree) = (String::new(), None, None);
        if let Some(d) = docket
            && let Some(st) = core.store.state(d)?
        {
            last = st.agent.as_ref().and_then(|a| a.cwd.clone());
            worktree = crate::build::get(&core, d).ok().flatten().and_then(|t| t.worktree).map(|w| crate::paths::tilde(&w));
            text = st.intent.as_ref().map(|i| i.body.clone()).unwrap_or_default();
            for s in core.store.entries(d)? {
                if let Ok(e) = s.entry()
                    && e.kind == "note"
                {
                    text.push('\n');
                    text.push_str(e.body.as_deref().unwrap_or(""));
                }
            }
        }
        (seen, text, last, worktree)
    };
    // Each repo's worktrees, once per repo.
    let mut repos: Vec<String> = Vec::new();
    for dir in seen.clone() {
        let full = crate::paths::expand(&dir);
        if !full.is_dir() {
            continue;
        }
        let Ok(Ok(out)) =
            tokio::time::timeout(std::time::Duration::from_secs(2), tokio::process::Command::new("git").arg("-C").arg(&full).args(["worktree", "list", "--porcelain"]).output())
                .await
        else {
            continue;
        };
        let list: Vec<String> = String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.strip_prefix("worktree ")).map(crate::paths::tilde).collect();
        if list.first().is_some_and(|main| repos.contains(main)) {
            continue;
        }
        if let Some(main) = list.first() {
            repos.push(main.clone());
        }
        seen.extend(list);
        if repos.len() >= 24 {
            break;
        }
    }
    // One entry per real folder (git names /private/var, a HOME may say /var),
    // in the form first seen.
    let mut out: Vec<String> = Vec::new();
    let mut real: Vec<std::path::PathBuf> = Vec::new();
    for f in seen {
        let f = f.trim_end_matches('/').to_string();
        if f.is_empty() || f.contains("/.local/share/") {
            continue;
        }
        let Ok(r) = std::fs::canonicalize(crate::paths::expand(&f)) else { continue };
        if r.is_dir() && !real.contains(&r) {
            real.push(r);
            out.push(f);
        }
    }
    // The longest folder the docket's own words name, so a worktree beats its repo.
    let named = out
        .iter()
        .filter(|f| {
            let full = crate::paths::expand(f).to_string_lossy().into_owned();
            text.contains(f.as_str()) || text.contains(&full)
        })
        .max_by_key(|f| f.len())
        .cloned();
    let suggested = last.filter(|l| crate::paths::expand(l).is_dir()).or(worktree).or(named);
    Ok(json!({ "folders": out, "suggested": suggested }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn another_machine_runs_the_agent_through_its_login_shell_with_its_words_as_words() {
        let tmp = std::env::temp_dir().join(format!("wh-start-remote-{}", std::process::id()));
        let _gone = crate::hub::TestDir(tmp.clone());
        std::fs::create_dir_all(&tmp).unwrap();
        // A "program" that prints its arguments one per line.
        let prog = tmp.join("prog");
        std::fs::write(&prog, "#!/bin/sh\nfor a in \"$@\"; do printf '[%s]\\n' \"$a\"; done\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut argv = remote_argv(&prog.to_string_lossy());
        argv.extend(prompt_args("claude-code", "it's $(touch pwned) \"quoted\""));
        let out = std::process::Command::new(&argv[0]).args(&argv[1..]).env("SHELL", "/bin/sh").env("HOME", &tmp).current_dir(&tmp).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "[--]\n[it's $(touch pwned) \"quoted\"]\n");
        assert!(!tmp.join("pwned").exists(), "the prompt is never run");
    }

    #[test]
    fn an_agent_elsewhere_gets_its_task_and_its_brief_and_no_wh() {
        let brief = "# D-7: Fix it\n\n## Intent\n\nMake it fast.\n";
        let p = prompt_elsewhere(Some("Read wh brief D-7, then work on its intent."), "D-7", "studio", brief);
        assert!(p.starts_with("Work on the docket's intent (in its brief, below)."), "{p}");
        assert!(p.contains("docket D-7, on studio") && p.ends_with("Make it fast."), "{p}");
        assert!(!p.contains("Read wh brief"), "{p}");
        let p = prompt_elsewhere(Some("Read wh brief D-7, then: Bump the version"), "D-7", "dgx", brief);
        assert!(p.starts_with("Bump the version\n\n---"), "{p}");
        // Edited, or the user's own words: kept whole.
        // No task: the brief, and it waits.
        let p = prompt_elsewhere(None, "D-7", "studio", brief);
        assert!(p.starts_with("There's no task yet") && p.ends_with("Make it fast."), "{p}");
        // An image's path on this Mac is named only; its caption, its pins and the words after stay.
        let t = "Make it match\n\nAn image comes with this (open it to see it: Read in Claude Code, view_image in Codex):\n1. /Users/me/.local/state/wheelhouse/images/D-7/ab12-x.png (640×480): the header\n   Numbered pins on it: 1. too tall\n2. (not on this Mac yet: `wh images D-7` fetches it)\n\nThen ship it.";
        let p = prompt_elsewhere(Some(&format!("Read wh brief D-7, then: {t}")), "D-7", "studio", brief);
        assert!(!p.contains("/Users/me") && !p.contains("wh images") && p.contains("on the user's Mac"), "{p}");
        assert!(p.contains("1. ab12-x.png (640×480): the header\n   Numbered pins on it: 1. too tall\n2. an image\n\nThen ship it."), "{p}");
        // A numbered list of the user's own stays theirs.
        assert_eq!(strip_image_paths("Steps:\n1. /etc/hosts first"), "Steps:\n1. /etc/hosts first");
    }

    #[test]
    fn an_agent_on_a_host_opens_in_that_host_s_runtime() {
        assert_eq!(runtime_for(&Host::Herdr("dgx".into())), crate::runtime::Kind::Herdr);
        assert_eq!(runtime_for(&Host::Rex("studio".into())), crate::runtime::Kind::Rex);
        assert_eq!(host_of_session(&Host::Rex("studio".into())), Some("studio"));
        assert_eq!(host_of_session(&Host::Herdr("dgx".into())), None, "one Herdr space holds every machine's terminals");
    }

    #[test]
    fn each_agent_gets_its_prompt_as_a_prompt() {
        assert_eq!(program("pi").unwrap(), ("pi", "pi"));
        assert!(program("opencode").is_err());
        assert_eq!(prompt_args("claude-code", "-v please"), ["--", "-v please"]);
        assert_eq!(prompt_args("agy", "-v please"), ["-i", " -v please"]);
        assert_eq!(prompt_args("pi", "Fix the fold"), ["--", "Fix the fold"]);
        // `@src/x.rs …` would be a file to Pi, and a missing one at that.
        assert_eq!(prompt_args("pi", "@src/fold.rs is slow"), ["--", " @src/fold.rs is slow"]);
        assert_eq!(prompt_args("pi", "-v please"), ["--", "-v please"]);
    }
}
