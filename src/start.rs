//! Starting an agent on a docket: Claude Code, Codex, Antigravity or Pi, in a new tab of the
//! `wheelhouse` session on the spawn runtime (Rex, or Herdr), in a folder,
//! with your prompt. The docket comes
//! first, and the pane is named after it (`wheelhouse/D-12`), so others can
//! message it.

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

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

/// Agents starting on each docket: admitted, their panes not on the record
/// yet. A start holds its [`Ticket`] from the checks that admit it until
/// its pane is on the record, or it ended without one. While one is held, a
/// docket's pen moves only when forced (`fleet::pen`), so the checks still
/// hold when the claim is written.
#[derive(Clone, Default)]
pub struct Starting(Arc<Mutex<HashMap<String, usize>>>);

impl Starting {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, usize>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// How many agents are starting on `docket` now.
    pub fn on(&self, docket: &str) -> usize {
        self.map().get(docket).copied().unwrap_or(0)
    }

    /// One more start on `docket`, until its ticket is dropped. Taken under
    /// the hub's lock, with the checks that admitted it.
    pub fn begin(&self, docket: &str) -> Ticket {
        *self.map().entry(docket.to_string()).or_default() += 1;
        Ticket { starting: self.clone(), docket: docket.to_string() }
    }
}

/// One start in flight on a docket ([`Starting`]). Dropped, it's done,
/// whatever became of it: a start cut short (its caller went away) too.
pub struct Ticket {
    starting: Starting,
    docket: String,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut m = self.starting.map();
        if let Some(n) = m.get_mut(&self.docket) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                m.remove(&self.docket);
            }
        }
    }
}

/// Whether an agent may start on `docket`, checked before anything is done
/// for it: this hub writes it (its own, or its pen is here; a shared one
/// through its workspace), and it's open and not on hold.
fn admits(core: &crate::hub::Core, docket: &str) -> Result<()> {
    let st = core.store.state(docket)?.ok_or_else(|| anyhow::anyhow!("no docket {docket}"))?;
    if let Some(why) = core.unwritable(docket) {
        // A copy of another Mac's (never a shared one: its workspace orders it).
        let shared = core.team.as_ref().is_some_and(|t| t.shares(docket) || t.aliases.contains_key(docket));
        match core.pen_away(docket).filter(|_| !shared) {
            Some(holder) => {
                bail!("{docket} is written on {holder} now, and this Mac holds a copy: start its agent on {holder}, or ask {holder} for the pen first (wh pen ask {docket})")
            }
            None => bail!("{why}"),
        }
    }
    if !st.is_open() {
        bail!("{docket} is {}: reopen it first", st.status.replace('_', " "));
    }
    if let Some(h) = &st.hold {
        bail!("{docket} is on hold ({h}): resume it first");
    }
    Ok(())
}

/// `docket`: an existing docket to work on, instead of a new one. It must be
/// open; agents already on it stay, and this one joins them. `host`: where
/// (crate::hosts), this Mac when `None`. On a Herdr machine it opens in
/// Herdr, on a Rex host in Rex, whichever runtime new agents open in.
///
/// Everything that can refuse it is checked before the runtime is asked for
/// anything, and checked again, under the same lock, as its ticket is taken
/// ([`Starting`]). Its pane's opening in Rex then has three outcomes (`runtime::open`):
/// created, and the pane goes on the record; not created, and a docket made
/// for it is dropped; or unknown, and the docket stays open, saying so.
pub async fn start(shared: &Shared, app: &str, cwd: &str, prompt: Option<&str>, title: Option<&str>, docket: Option<&str>, host: Option<&str>) -> Result<Value> {
    let (bin, app) = program(app)?;
    let host = crate::hosts::Host::parse(host.unwrap_or(""))?;
    // An existing docket this Mac can't start an agent on: said before any
    // call to a runtime (even one that only reads a folder elsewhere).
    if let Some(d) = docket {
        admits(&shared.lock(), d)?;
    }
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
    let (docket, made, ticket, kind, session, others, name, sent) = {
        let mut core = shared.lock();
        let (t, src) = match (title.map(str::trim).filter(|t| !t.is_empty()), prompt.and_then(agents::title_from)) {
            (Some(t), _) => (t.to_string(), "person"),
            (None, Some(t)) => (t, "prompt"),
            (None, None) => (format!("{} in {}", crate::mirror::app_name(app), shown), "pane"),
        };
        let made = docket.is_none();
        let id = match docket {
            // Checked again: it may have closed while the folder was found.
            Some(d) => {
                admits(&core, d)?;
                d.to_string()
            }
            None => core.open(&Who::Owner, &t, json!({ "protocol": "agent", "title_source": src, "started": true }))?,
        };
        // From here until its pane is on the record, its pen stays here.
        let ticket = core.starting.begin(&id);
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
        (id, made, ticket, kind, session, others, name, sent)
    };
    // A runtime starts the agent from its own server, with its short login
    // PATH (`rex run` from Rex Server, `hc run` from herdr-core): no nvm,
    // pyenv or the rest `.zshrc` adds, so hooks that run `node` fail. It gets your shell's PATH, as Build's and Review's do.
    // From here it runs as a task of its own: a caller that goes away (a
    // client that gave up waiting) doesn't cut it short, so whatever the
    // runtime did is settled on the record.
    let started = Started { docket, made, app, host: host.id(), runtime: kind, pane: name, shown, prompt: prompt.map(str::to_string), others };
    let shared = shared.clone();
    tokio::spawn(async move {
        let opened = open(&host, bin, app, session.as_deref(), &started.pane, &cwd, sent.as_deref()).await;
        settle(&shared, ticket, started, opened)
    })
    .await
    .map_err(|e| anyhow::anyhow!("the start stopped before it was settled: {e}"))?
}

/// Open `bin` (as `app`) in a new pane named `name` in the `wheelhouse`
/// session on `host`, in `cwd`, with its first prompt `sent`.
async fn open(host: &Host, bin: &str, app: &str, session: Option<&str>, name: &str, cwd: &str, sent: Option<&str>) -> Result<crate::runtime::Created> {
    // A runtime starts the agent from its own server, with its short login
    // PATH (`rex run` from Rex Server, `hc run` from herdr-core): no nvm,
    // pyenv or the rest `.zshrc` adds, so hooks that run `node` fail. It gets your shell's PATH, as Build's and Review's do.
    let rt = runtime_for(host).get();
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
        if let Some(p) = sent {
            argv.extend(prompt_args(app, p));
        }
        rt.open(session, SESSION, name, cwd, &argv, crate::runtime::Place::Tab, host.on()).await
    };
    opened.await.map_err(|e| e.context(format!("starting {bin} in {} on {}", rt.kind().title(), crate::hosts::host_name(host))))
}

/// A start whose pane was asked for: what its settling needs.
pub(crate) struct Started {
    pub docket: String,
    /// The docket was made for this start.
    pub made: bool,
    pub app: &'static str,
    /// `Host::id`: `local`, `rex:studio`, `herdr:dgx`.
    pub host: String,
    /// The runtime it opens in, on that host.
    pub runtime: crate::runtime::Kind,
    /// The pane's name in the `wheelhouse` session.
    pub pane: String,
    /// Its folder, as the record shows it.
    pub shown: String,
    pub prompt: Option<String>,
    pub others: usize,
}

/// What a start comes to, once the runtime answered (or didn't): its pane
/// on the record, or the docket made for it dropped, or the docket kept
/// with the outcome unknown. Its ticket ends here, with the hub's lock held.
pub(crate) fn settle(shared: &Shared, ticket: Ticket, s: Started, opened: Result<crate::runtime::Created>) -> Result<Value> {
    let docket = s.docket.as_str();
    let place = format!("{SESSION}/{}{}", s.pane, if s.host == "local" { String::new() } else { format!(" on {}", s.host) });
    let created = match opened {
        Ok(c) => c,
        // The pane may be open, with its task: the docket stays, saying so,
        // and nothing is opened again. The note says where the pane would
        // be, so it joins the docket if it turns up (`agents::take_unknown`):
        // now, when the mirror shows it already, or once it does.
        Err(e) if crate::runtime::maybe_created(&e) => {
            let mut core = shared.lock();
            let note = format!("Its agent may have started: {e:#}. Look for the pane {place} before starting another, and close {docket} if there's none.");
            let data = json!({ "start": "unknown", "pane": place, "name": s.pane, "host": s.host, "runtime": s.runtime.name(), "app": s.app, "cwd": s.shown, "prompt": s.prompt });
            match core.append(docket, "note", &Who::Hub, Some(note), data) {
                Ok(_) => agents::take_unknown_on(&mut core, docket),
                Err(x) => say!("{docket}: its agent may have started in {place}, and it couldn't be noted: {x:#}"),
            }
            drop(ticket);
            return Err(e.context(format!("{docket} stays open: its agent may have started")));
        }
        Err(e) => {
            // A docket made for this start, with nothing on it: it goes, the reason first.
            if s.made {
                let mut core = shared.lock();
                let note = core.append(docket, "note", &Who::Hub, Some(format!("Its agent didn't start: {e:#}")), json!({}));
                if let Err(x) = note.and_then(|_| core.append(docket, "set", &Who::Hub, None, json!({ "status": "dropped" }))) {
                    say!("{docket}: couldn't drop it after its start failed: {x:#}");
                }
            }
            return Err(e);
        }
    };
    let mut core = shared.lock();
    let agent =
        AgentRef { app: s.app.into(), host: s.host.clone(), block: created.block_id.clone(), rex_session: SESSION.into(), pane: s.pane.clone(), cwd: Some(s.shown.clone()) };
    // The runtime may have shown the new pane to the mirror first, and it got a
    // docket of its own.
    let other = core.agents.by_block.get(&created.block_id).map(|t| t.docket.clone()).filter(|d| d != docket);
    // Checked again now it's open. Its pen can't have moved but by force
    // (`fleet::pen` says so on the record first), and a shared docket's
    // workspace may have stopped being followed: either way this Mac
    // doesn't write it. The pane isn't put on it: it keeps a docket this
    // Mac writes, the one the mirror made for it, now or once it's seen.
    if let Some(why) = core.unwritable(docket) {
        drop(ticket);
        let kept = match &other {
            Some(o) => format!("it stays on {o}, which this Mac writes"),
            None => "it gets a docket of its own here once Wheelhouse sees it".to_string(),
        };
        say!("{docket}: its agent started in {place} ({}), but this Mac doesn't write {docket} now ({why}): {kept}", created.block_id);
        bail!("{docket}'s agent started in {place}, but this Mac doesn't write {docket} now, so the agent isn't put on it: {kept}. {why}");
    }
    // The mirror's docket for it goes, and the pane is this docket's.
    if let Some(other) = other {
        let gone = core.append(&other, "set", &Who::Hub, None, json!({ "status": "dropped" }));
        if let Err(e) = gone.and_then(|_| core.append(&other, "release", &Who::Hub, None, json!({ "reason": format!("it's {docket}, started from Wheelhouse") }))) {
            say!("{other}: couldn't drop it for {docket}'s new pane {}: {e:#}", created.block_id);
        }
    }
    // Followed here whatever comes next: it's open, with its task.
    agents::adopt(&mut core, docket, &agent, s.prompt.as_deref());
    // Closed or put on hold while it opened: it's still started, and the
    // record says so.
    let changed = core.store.state(docket).ok().flatten().and_then(|st| match &st.hold {
        _ if !st.is_open() => Some(format!("was {} as it started", st.status.replace('_', " "))),
        Some(h) => Some(format!("was put on hold ({h}) as it started")),
        None => None,
    });
    core.append(docket, "claim", &Who::Hub, None, json!({ "source": "wheelhouse", "agent": agent }))
        .with_context(|| format!("its agent started in {place}, but its claim on {docket} didn't go on the record"))?;
    drop(ticket);
    // On the record: what follows only adds to it.
    let mut after = Vec::new();
    if let Some(c) = &changed {
        after.push(core.append(
            docket,
            "note",
            &Who::Hub,
            Some(format!("{docket} {c}: its agent is in {place}. Stop it if it shouldn't go on.")),
            json!({ "block": created.block_id }),
        ));
    }
    if changed.is_none() && core.store.state(docket).ok().flatten().is_some_and(|st| st.status == "todo") {
        after.push(core.append(docket, "set", &Who::Hub, None, json!({ "status": "in_progress" })));
    }
    if let Some(p) = &s.prompt {
        after.push(core.append(docket, "note", &Who::Owner, Some(p.to_string()), json!({ "via": "prompt", "from": "wheelhouse", "block": created.block_id })));
    }
    for e in after.into_iter().filter_map(Result::err) {
        say!("{docket}: its agent started in {place}, and this didn't go on the record: {e:#}");
    }
    Ok(json!({ "docket": docket, "block": created.block_id, "pane": format!("{SESSION}/{}", s.pane), "others": s.others }))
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
        let Ok(Ok(out)) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            tokio::process::Command::new("git").arg("-C").arg(&full).args(["worktree", "list", "--porcelain"]).envs(crate::paths::test_git_env()).output(),
        )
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

    fn started(docket: &str, made: bool) -> Started {
        Started {
            docket: docket.into(),
            made,
            app: "claude-code",
            host: "local".into(),
            runtime: crate::runtime::Kind::Rex,
            pane: docket.into(),
            shown: "~/code".into(),
            prompt: Some("Fix it".into()),
            others: 0,
        }
    }

    fn created(block: &str) -> crate::runtime::Created {
        crate::runtime::Created { session_id: "session:wheelhouse".into(), window_id: None, block_id: block.into() }
    }

    fn kinds(core: &crate::hub::Core, d: &str) -> Vec<String> {
        core.store.entries(d).unwrap().iter().map(|s| s.entry().unwrap().kind).collect()
    }

    /// What a start comes to once its runtime answered (T03): its pane on
    /// the record, its docket dropped only when nothing was made, kept and
    /// marked unknown when something may have been. Closed or put on hold
    /// while it opened, it's still on the record, saying so. Each start's
    /// ticket ends with it.
    #[test]
    fn a_start_keeps_whatever_its_runtime_may_have_made() {
        let shared = Shared::new(crate::hub::test_core());
        let open = |title: &str| {
            let mut core = shared.lock();
            let d = core.open(&Who::Owner, title, json!({ "protocol": "agent", "started": true })).unwrap();
            let t = core.starting.begin(&d);
            (d, t)
        };

        // Unknown: the docket stays open, saying so, and nothing's tracked.
        let (d, t) = open("Maybe started");
        let e = settle(&shared, t, started(&d, true), Err(crate::runtime::MaybeCreated("rex new: lost the connection".into()).into())).unwrap_err();
        assert!(format!("{e:#}").starts_with(&format!("{d} stays open: its agent may have started")), "{e:#}");
        {
            let core = shared.lock();
            let st = core.store.state(&d).unwrap().unwrap();
            assert!(st.is_open() && st.agents.is_empty(), "{st:?}");
            let note = core.store.entries(&d).unwrap().last().unwrap().entry().unwrap();
            assert!(note.kind == "note" && note.data["start"] == "unknown" && note.body.as_deref().unwrap().contains(&format!("Look for the pane wheelhouse/{d}")), "{note:?}");
            assert_eq!(core.starting.on(&d), 0);
        }

        // Not created: a docket made for it goes, saying why.
        let (d, t) = open("Never started");
        settle(&shared, t, started(&d, true), Err(anyhow::anyhow!("rex new: connection refused"))).unwrap_err();
        {
            let core = shared.lock();
            assert_eq!(core.store.state(&d).unwrap().unwrap().status, "dropped");
            assert_eq!(kinds(&core, &d), ["open", "note", "set"]);
        }

        // Created: claimed, in progress, its prompt kept, its pane followed.
        let (d, t) = open("Started");
        let v = settle(&shared, t, started(&d, true), Ok(created("block:3"))).unwrap();
        assert_eq!(v["block"], "block:3");
        {
            let core = shared.lock();
            let st = core.store.state(&d).unwrap().unwrap();
            assert!(st.status == "in_progress" && st.agents_on().any(|a| a.agent.block == "block:3"), "{st:?}");
            assert_eq!(core.agents.by_block["block:3"].docket, d);
            assert_eq!(core.starting.on(&d), 0);
        }

        // Closed, or put on hold, while it opened: on the record all the same.
        for (title, change, said) in [
            ("Closed meanwhile", json!({ "status": "done" }), "was done as it started"),
            ("Held meanwhile", json!({ "hold": "waiting on review" }), "was put on hold (waiting on review)"),
        ] {
            let (d, t) = open(title);
            shared.lock().append(&d, "set", &Who::Owner, None, change).unwrap();
            let b = format!("block:{title}");
            settle(&shared, t, started(&d, false), Ok(created(&b))).unwrap();
            let core = shared.lock();
            let st = core.store.state(&d).unwrap().unwrap();
            assert!(st.agents_on().any(|a| a.agent.block == b), "{title}: {st:?}");
            assert!(if st.hold.is_some() { st.hold.as_deref() == Some("waiting on review") } else { st.status == "done" }, "{title}: left as it was set, {st:?}");
            let notes: Vec<String> = core.store.entries(&d).unwrap().iter().filter_map(|s| s.entry().ok()).filter(|e| e.kind == "note").filter_map(|e| e.body).collect();
            assert!(notes.iter().any(|n| n.contains(said) && n.contains(&format!("wheelhouse/{d}"))), "{title}: {notes:?}");
        }

        // A pane the mirror gave a docket of its own first: that one goes.
        let (d, t) = open("Seen first");
        let other = {
            let mut core = shared.lock();
            let o = core.open(&Who::Hub, "Claude Code in code", json!({ "protocol": "agent" })).unwrap();
            crate::agents::adopt(
                &mut core,
                &o,
                &AgentRef { app: "claude-code".into(), host: "local".into(), block: "block:6".into(), rex_session: SESSION.into(), pane: d.clone(), cwd: None },
                None,
            );
            o
        };
        settle(&shared, t, started(&d, true), Ok(created("block:6"))).unwrap();
        let core = shared.lock();
        assert_eq!(core.store.state(&other).unwrap().unwrap().status, "dropped");
        assert_eq!(core.agents.by_block["block:6"].docket, d);
    }

    /// A start runs to its end whatever its caller does (T03): a client
    /// that gives up while Rex opens the pane (`wh start` after 15 s, the
    /// Mac app after 20 s, before this round) doesn't cut it short. Its
    /// pane is claimed on the record, its ticket ends, and an unknown
    /// outcome is still noted. Against the stand-in Rex, on a Rex host (no
    /// shell is asked for its PATH).
    #[tokio::test]
    async fn a_start_settles_after_its_caller_goes() {
        let _env = crate::settings::ENV_LOCK.lock().await;
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-start-gone-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        std::fs::create_dir_all(&dir.0).unwrap();
        let world = dir.0.join("world.json");
        let host = "m0-gone";
        let shared = Shared::new(crate::hub::test_core());
        shared.lock().mirror.set_host_link(host, true, None);
        let (prev_rex, prev_world) = (std::env::var_os("WH_REX"), std::env::var_os("WH_WORLD"));
        unsafe {
            std::env::set_var("WH_REX", std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/fake-rex"));
            std::env::set_var("WH_WORLD", &world);
        }
        let mut out = Vec::new();
        for reply in ["", "lost"] {
            std::fs::write(&world, json!({ "sessions": [], "hosts": { host: { "sessions": [], "open_delay": 1, "open_reply": reply } } }).to_string()).unwrap();
            let d = shared.lock().open(&Who::Owner, &format!("Gone early {reply}"), json!({})).unwrap();
            let on = format!("rex:{host}");
            let caller = start(&shared, "claude", "/tmp/m0-gone", Some("Fix it"), None, Some(&d), Some(&on));
            let gave_up = tokio::time::timeout(std::time::Duration::from_millis(300), caller).await.is_err();
            let mut settled = false;
            for _ in 0..100 {
                if shared.lock().starting.on(&d) == 0 {
                    settled = true;
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            out.push((reply, d, gave_up, settled));
        }
        unsafe {
            match prev_rex {
                Some(v) => std::env::set_var("WH_REX", v),
                None => std::env::remove_var("WH_REX"),
            }
            match prev_world {
                Some(v) => std::env::set_var("WH_WORLD", v),
                None => std::env::remove_var("WH_WORLD"),
            }
        }
        for (reply, d, gave_up, settled) in out {
            assert!(gave_up && settled, "{reply}: the caller gave up ({gave_up}) and the start settled anyway ({settled})");
            let core = shared.lock();
            let st = core.store.state(&d).unwrap().unwrap();
            let notes: Vec<String> = core.store.entries(&d).unwrap().iter().filter_map(|s| s.entry().ok()).filter(|e| e.kind == "note").filter_map(|e| e.body).collect();
            if reply.is_empty() {
                let a = st.agents_on().next().expect("its pane is claimed");
                assert!(a.agent.host == format!("rex:{host}") && core.agents.by_block[&a.agent.block].docket == d, "{st:?}");
            } else {
                assert!(st.is_open() && st.agents.is_empty() && notes.iter().any(|n| n.starts_with("Its agent may have started")), "{reply}: {notes:?}");
            }
        }
    }

    /// The `wheelhouse` session in Rex on `host` (`None`: this Mac), with
    /// its tabs, as the mirror read it.
    fn wheelhouse(core: &mut crate::hub::Core, sid: &str, host: Option<&str>, tabs: &[(&str, &str)]) {
        use crate::mirror::{Coverage, Session, Window};
        crate::runtime::rex::remember(sid, host);
        let windows = tabs.iter().map(|(w, l)| Window { window_id: w.to_string(), label: l.to_string() }).collect();
        core.mirror.sessions.insert(
            sid.into(),
            Session { runtime: crate::runtime::Kind::Rex, session_id: sid.into(), label: SESSION.into(), windows, host: host.map(str::to_string), coverage: Coverage::Complete },
        );
    }

    /// An agent's pane in `sid`, named `label` (none yet: known only from
    /// its events), in the tab `window`, as the mirror shows it to the
    /// dockets.
    fn shown(core: &mut crate::hub::Core, sid: &str, block: &str, host: Option<&str>, label: &str, window: Option<&str>) {
        crate::runtime::rex::remember(block, host);
        let mut p = crate::mirror::Pane::new(sid, block);
        p.label = label.into();
        p.window_id = window.map(str::to_string);
        p.process = Some("claude".into());
        core.mirror.panes.insert(block.into(), p);
        agents::reconcile(core, [block.to_string()]);
    }

    /// A start on `s.docket` whose outcome is unknown (Rex's reply lost).
    fn unknown(shared: &Shared, s: Started) {
        let t = shared.lock().starting.begin(&s.docket);
        settle(shared, t, s, Err(crate::runtime::MaybeCreated("rex run: connection lost".into()).into())).unwrap_err();
    }

    fn opened(shared: &Shared, title: &str) -> String {
        shared.lock().open(&Who::Owner, title, json!({ "protocol": "agent", "started": true })).unwrap()
    }

    /// The prompts kept on `d` for the pane `block`, as `settle` keeps them.
    fn prompts(core: &crate::hub::Core, d: &str, block: &str) -> Vec<String> {
        let entries = core.store.entries(d).unwrap();
        let kept =
            entries.iter().filter_map(|s| s.entry().ok()).filter(|e| e.kind == "note" && e.data["via"] == "prompt" && e.data["from"] == "wheelhouse" && e.data["block"] == block);
        kept.filter_map(|e| e.body).collect()
    }

    fn claims(core: &crate::hub::Core, d: &str) -> Vec<Value> {
        core.store.entries(d).unwrap().iter().filter_map(|s| s.entry().ok()).filter(|e| e.kind == "claim").map(|e| e.data).collect()
    }

    /// A start whose outcome was unknown, and whose pane turns up after all
    /// (T03): it joins that start's docket, claimed as the start would have
    /// claimed it, with a note, and no docket of its own. Whether the
    /// mirror shows it before or after the start settles, and with or
    /// without its name at first: a docket the hub opened for it as it
    /// turned up goes, as one does when a start is answered (`settle`).
    /// A pane `rex new` made keeps its program's name, and its tab has the
    /// start's. A second agent's (`D-12-2`) joins the docket beside the first.
    #[test]
    fn an_unknown_start_s_pane_joins_its_own_docket() {
        let shared = Shared::new(crate::hub::test_core());
        let (host, sid) = ("unk-studio", "session:unk-studio-wh");
        let on = format!("rex:{host}");
        wheelhouse(&mut shared.lock(), sid, Some(host), &[]);
        let at_host = |d: &str| Started { host: on.clone(), ..started(d, true) };
        let joined = |d: &str, block: &str, name: &str| {
            let core = shared.lock();
            assert_eq!(core.agents.by_block.get(block).map(|t| t.docket.as_str()), Some(d), "{block} is followed on {d}");
            let c = claims(&core, d);
            assert_eq!(c.len(), 1, "{d}: {c:?}");
            let a = &c[0]["agent"];
            assert!(
                c[0]["source"] == "wheelhouse" && a["block"] == block && a["pane"] == name && a["host"] == on.as_str() && a["app"] == "claude-code" && a["cwd"] == "~/code",
                "{d}: {c:?}"
            );
            let st = core.store.state(d).unwrap().unwrap();
            assert!(st.status == "in_progress" && st.agents_on().count() == 1, "{d}: {st:?}");
            let found: Vec<_> = core.store.entries(d).unwrap().iter().filter_map(|s| s.entry().ok()).filter(|e| e.kind == "note" && e.data["start"] == "found").collect();
            assert!(found.len() == 1 && found[0].data["block"] == block, "{d}: {found:?}");
            assert!(found[0].body.as_deref().unwrap().contains(&format!("wheelhouse/{name} on {on}")), "{d}: {found:?}");
            assert_eq!(prompts(&core, d, block), ["Fix it"], "{d}: its first prompt, as the start would have kept it");
            assert_eq!(core.agents.by_block[block].pending_prompt.as_deref(), Some("Fix it"), "{d}: its hook's report of it is waited for");
        };
        let dockets = || shared.lock().store.states().unwrap().len();
        let dropped_for = |o: &str, d: &str| {
            let core = shared.lock();
            let st = core.store.state(o).unwrap().unwrap();
            assert!(st.status == "dropped" && st.agents_on().next().is_none(), "{o}: {st:?}");
            let why: Vec<String> = core
                .store
                .entries(o)
                .unwrap()
                .iter()
                .filter_map(|s| s.entry().ok())
                .filter(|e| e.kind == "release")
                .filter_map(|e| e.data["reason"].as_str().map(str::to_string))
                .collect();
            assert!(why.iter().any(|w| w.contains(d)), "{o}: {why:?}");
        };

        // Settled first, then seen, by its name: it joins, and no docket opens for it.
        let a = opened(&shared, "Turns up later");
        unknown(&shared, at_host(&a));
        let n = dockets();
        shown(&mut shared.lock(), sid, "block:unk-a", Some(host), &a, None);
        joined(&a, "block:unk-a", &a);
        assert_eq!(dockets(), n, "no docket opened for it");

        // Seen first, from its events alone (no name yet): a docket opens
        // for it. Once it's settled and its name is read, it joins.
        let b = opened(&shared, "Seen before it settled");
        shown(&mut shared.lock(), sid, "block:unk-b", Some(host), "", None);
        let o = shared.lock().agents.by_block["block:unk-b"].docket.clone();
        assert_ne!(o, b);
        unknown(&shared, at_host(&b));
        assert_eq!(shared.lock().agents.by_block["block:unk-b"].docket, o, "nameless, it can't be told");
        shown(&mut shared.lock(), sid, "block:unk-b", Some(host), &b, None);
        joined(&b, "block:unk-b", &b);
        dropped_for(&o, &b);

        // Seen first with its name, before the start settled: it joins as it settles.
        let c = opened(&shared, "Named before it settled");
        shown(&mut shared.lock(), sid, "block:unk-c", Some(host), &c, None);
        let o = shared.lock().agents.by_block["block:unk-c"].docket.clone();
        unknown(&shared, at_host(&c));
        joined(&c, "block:unk-c", &c);
        dropped_for(&o, &c);

        // A session `rex new` made: its pane has its program's name, its tab the start's.
        let d = opened(&shared, "In a new session");
        unknown(&shared, at_host(&d));
        wheelhouse(&mut shared.lock(), sid, Some(host), &[("window:unk-d", &d)]);
        shown(&mut shared.lock(), sid, "block:unk-d", Some(host), "claude", Some("window:unk-d"));
        joined(&d, "block:unk-d", &d);

        // On this Mac, its agent's hook first, before the mirror had the
        // pane (Rex took its 30 s): the docket the hook opened, with the
        // prompt on it, goes once the pane's name is read.
        let here = "session:unk-here-1-wh";
        wheelhouse(&mut shared.lock(), here, None, &[]);
        let f = opened(&shared, "Its hook first");
        let o = {
            let mut core = shared.lock();
            agents::hook(&mut core, "SessionStart", "claude-code", "block:unk-f", &json!({ "session_id": "s-f", "source": "startup" })).unwrap();
            agents::hook(&mut core, "UserPromptSubmit", "claude-code", "block:unk-f", &json!({ "session_id": "s-f", "prompt": "Fix it" })).unwrap();
            core.agents.by_block["block:unk-f"].docket.clone()
        };
        assert_ne!(o, f);
        unknown(&shared, started(&f, true));
        shown(&mut shared.lock(), here, "block:unk-f", None, &f, None);
        {
            let core = shared.lock();
            assert_eq!(core.agents.by_block["block:unk-f"].docket, f);
            let c = claims(&core, &f);
            assert!(c.len() == 1 && c[0]["agent"]["host"] == "local" && c[0]["agent"]["pane"] == f.as_str(), "{c:?}");
            assert_eq!(prompts(&core, &f, "block:unk-f"), ["Fix it"]);
            assert_eq!(core.agents.by_block["block:unk-f"].pending_prompt, None, "its hook said it already");
        }
        dropped_for(&o, &f);

        // A second agent on a docket that has one: `D-12-2` joins D-12.
        let e = opened(&shared, "Two agents");
        let t = shared.lock().starting.begin(&e);
        settle(&shared, t, at_host(&e), Ok(created("block:unk-e1"))).unwrap();
        let second = format!("{e}-2");
        unknown(&shared, Started { pane: second.clone(), made: false, others: 1, ..at_host(&e) });
        shown(&mut shared.lock(), sid, "block:unk-e2", Some(host), &second, None);
        let core = shared.lock();
        assert_eq!(core.agents.by_block["block:unk-e2"].docket, e);
        let c = claims(&core, &e);
        assert!(c.len() == 2 && c[1]["agent"]["block"] == "block:unk-e2" && c[1]["agent"]["pane"] == second.as_str(), "{c:?}");
    }

    /// A pane is put on an unknown start's docket only when it can be no
    /// other's: two panes with its name, a pane on another host, or on a
    /// docket closed since, or one that joined another docket itself, each
    /// stays where it is, and the start's note stays.
    #[test]
    fn an_unknown_start_takes_no_pane_that_may_not_be_its() {
        let shared = Shared::new(crate::hub::test_core());
        let (host, sid, here) = ("unk-studio-2", "session:unk-studio-2-wh", "session:unk-here-wh");
        let on = format!("rex:{host}");
        wheelhouse(&mut shared.lock(), sid, Some(host), &[]);
        wheelhouse(&mut shared.lock(), here, None, &[]);
        let at_host = |d: &str| Started { host: on.clone(), ..started(d, true) };
        let untouched = |d: &str| {
            let core = shared.lock();
            let st = core.store.state(d).unwrap().unwrap();
            assert!(st.agents.is_empty() && claims(&core, d).is_empty(), "{d}: {st:?}");
            assert!(!core.store.entries(d).unwrap().iter().filter_map(|s| s.entry().ok()).any(|e| e.data["start"] == "found"), "{d}");
        };

        // Two panes with its name: neither is put on it.
        let a = opened(&shared, "Twice over");
        unknown(&shared, at_host(&a));
        {
            let mut core = shared.lock();
            for b in ["block:unk-a1", "block:unk-a2"] {
                crate::runtime::rex::remember(b, Some(host));
                let mut p = crate::mirror::Pane::new(sid, b);
                p.label = a.clone();
                p.process = Some("claude".into());
                core.mirror.panes.insert(b.into(), p);
            }
            agents::reconcile(&mut core, ["block:unk-a1".to_string(), "block:unk-a2".to_string()]);
            agents::reconcile(&mut core, ["block:unk-a1".to_string(), "block:unk-a2".to_string()]);
            for b in ["block:unk-a1", "block:unk-a2"] {
                assert_ne!(core.agents.by_block[b].docket, a, "{b}");
            }
        }
        untouched(&a);

        // Its name on this Mac, when it started on the host.
        let b = opened(&shared, "Elsewhere");
        unknown(&shared, at_host(&b));
        shown(&mut shared.lock(), here, "block:unk-b", None, &b, None);
        assert_ne!(shared.lock().agents.by_block["block:unk-b"].docket, b);
        untouched(&b);

        // Its docket closed since.
        let c = opened(&shared, "Closed since");
        unknown(&shared, at_host(&c));
        shared.lock().append(&c, "set", &Who::Owner, None, json!({ "status": "done" })).unwrap();
        shown(&mut shared.lock(), sid, "block:unk-c", Some(host), &c, None);
        assert_ne!(shared.lock().agents.by_block["block:unk-c"].docket, c);
        untouched(&c);

        // A pane that joined another docket itself (`wh join`) stays on it.
        let d = opened(&shared, "Joined elsewhere");
        let j = opened(&shared, "Where it joined");
        shown(&mut shared.lock(), sid, "block:unk-d", Some(host), &d, None);
        agents::join(&mut shared.lock(), "block:unk-d", &j, None).unwrap();
        unknown(&shared, at_host(&d));
        shown(&mut shared.lock(), sid, "block:unk-d", Some(host), &d, None);
        assert_eq!(shared.lock().agents.by_block["block:unk-d"].docket, j);
        untouched(&d);
    }
}
