//! Starting an agent on a docket: Claude Code, Codex, Antigravity or Pi, in a new tab of the
//! `wheelhouse` session on the spawn runtime (Rex, or Herdr), in a folder,
//! with your prompt. The docket comes
//! first, and the pane is named after it (`wheelhouse/D-12`), so others can
//! message it.
//!
//! Since Fleet v2's M1 (docs/fleet-v2.md §7.2), [`start`] is an adapter: the
//! legacy body becomes a normalized run (vector A), `control::dispatch`
//! accepts and places it, and the answer waits for its pane with
//! `until_bound`. A start on this Mac runs through the embedded worker and
//! its wrapper; one on a Rex host (`rex:<h>`) is a basic placement the hub
//! drives itself ([`basic`]). A Herdr start, a start on a shared docket, and
//! any start on a hub with no worker keep M0's body, [`legacy`] (N9).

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
///
/// M0's start, kept for what stays outside the run model (§7.2, N9): Herdr
/// hosts and Herdr Macs, shared dockets, and a hub with no worker.
pub async fn legacy(shared: &Shared, app: &str, cwd: &str, prompt: Option<&str>, title: Option<&str>, docket: Option<&str>, host: Option<&str>) -> Result<Value> {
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
                    crate::runtime::Kind::Rex => &REX_UNSET,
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

/// Herdr's pane variables, unset in a Rex pane's agent, so a leaked
/// environment from one multiplexer never confuses hooks inside the other
/// (a dispatched run's `Launch.unset`, too).
pub const REX_UNSET: [&str; 3] = ["HC_TERMINAL_ID", "HC_SCOPE", "HC_TERMINAL_SOCKET"];

/// The words after the program that give it its first prompt.
pub(crate) fn prompt_args(app: &str, p: &str) -> Vec<String> {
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
    // V13c: a name a live basic run's binding holds is taken too, pending or
    // Unknown included, though no pane shows it: a canceled Unknown run could
    // still claim a pane by it. So is one an attempt marked lost still holds
    // (A28 kept it charged): its pane, turning up, closes by that name.
    let held: std::collections::BTreeSet<String> = core
        .store
        .conn()
        .prepare(
            "SELECT b.label FROM exec_bindings b JOIN exec_attempts a ON a.run_id = b.run_id AND a.n = b.n
             WHERE a.kind = 'basic' AND (a.phase <> 'ended' OR a.held = 1)",
        )
        .and_then(|mut st| st.query_map([], |r| r.get::<_, String>(0))?.collect())
        .unwrap_or_else(|e| {
            say!("runs: the basic runs' pane names couldn't be read: {e}");
            Default::default()
        });
    let taken = |n: &str| held.contains(n) || core.mirror.panes.values().any(|p| p.label == n && core.mirror.session_label(&p.session_id) == SESSION);
    if !taken(docket) {
        return docket.to_string();
    }
    (2..).map(|i| format!("{docket}-{i}")).find(|n| !taken(n)).unwrap_or_else(|| docket.to_string())
}

// ---- The start route as an adapter (docs/fleet-v2.md §7.2) ------------------------

/// How long the legacy route waits for the agent's pane (§7.2): longer than
/// Rex may take to open one (30 s), under `wh start`'s own 45 s.
pub const START_WAIT: std::time::Duration = std::time::Duration::from_secs(44);

/// The legacy route's answer when it isn't a 200: its status and body.
/// Refusals are 400 `{error, code}`; an outcome that isn't known is 502
/// `{error, code: "outcome_unknown", docket, run, request_id}`, never an
/// invented pane.
#[derive(Clone, Debug)]
pub struct Answer {
    pub status: u16,
    pub body: Value,
}

impl std::fmt::Display for Answer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.body["error"].as_str().unwrap_or("the start failed"))
    }
}

impl std::error::Error for Answer {}

impl Answer {
    /// 400 with today's words and a code. The route's words have no full stop.
    fn coded(code: &str, error: impl std::fmt::Display) -> Answer {
        let error = error.to_string();
        Answer { status: 400, body: json!({ "error": error.trim_end_matches('.'), "code": code }) }
    }

    /// A refusal the control plane gave, as the route says it: 400.
    fn refused(e: crate::execution::codes::ApiError) -> Answer {
        let mut a = Answer::coded(&crate::control::store::word(&e.code), &e.message);
        if let Some(d) = e.docket {
            a.body["docket"] = Value::String(d);
        }
        if let Some(r) = e.run {
            a.body["run"] = Value::String(r.hex());
        }
        a
    }

    /// Admission's 429 (§20.3) in this route's shape: `error` is the
    /// message, beside `code` and `retry_after_ms` (r2-N7).
    pub(crate) fn pressure(e: crate::execution::codes::ApiError) -> Answer {
        let mut a = Answer::coded("admission_pressure", &e.message);
        a.status = 429;
        a.body["retry_after_ms"] = json!(e.retry_after_ms.unwrap_or(crate::control::admission::QUEUE_WAIT_MS));
        a
    }

    /// M0's error, as today: 400 `{error}`.
    fn plain(e: anyhow::Error) -> Answer {
        Answer { status: 400, body: json!({ "error": format!("{e:#}") }) }
    }
}

/// `POST /api/agents/start` with no request ID: the server makes one, so
/// separate requests never replay each other (WH-FLEET §4). For in-process
/// callers; the route itself passes the caller's request ID to [`request`].
#[cfg_attr(not(test), allow(dead_code))]
pub async fn start(shared: &Shared, app: &str, cwd: &str, prompt: Option<&str>, title: Option<&str>, docket: Option<&str>, host: Option<&str>) -> Result<Value> {
    let b = crate::control::normalize::Legacy {
        app: app.into(),
        cwd: cwd.into(),
        prompt: prompt.map(str::to_string),
        title: title.map(str::to_string),
        docket: docket.map(str::to_string),
        host: host.map(str::to_string),
    };
    request(shared, &b, None).await.map_err(anyhow::Error::new)
}

/// The start route (§7.2): the legacy body as a run, through the one
/// dispatcher, and back as today's answer once its pane is bound.
///
/// What can refuse it is checked before any runtime call, as M0 does (T01):
/// the app, the docket (open, not held, written here), the host's link, the
/// folder. Then the run is normalized (vector A, the folder canonicalized
/// outside the hub lock, S6), accepted and placed, and the answer waits up
/// to [`START_WAIT`] for it: 200 with today's `{docket, block, pane,
/// others}` plus `run`, `attempt` and `request_id`; 400 `{error, code}`;
/// 502 `outcome_unknown` when the runtime's answer isn't known or the pane
/// isn't there in time. A replay of `request` answers for the same run.
/// The docket's M0 ticket ([`Starting`]) is held until the answer, so a pen
/// move waits for it as before.
pub async fn request(shared: &Shared, b: &crate::control::normalize::Legacy, request: Option<crate::execution::ids::RequestId>) -> std::result::Result<Value, Answer> {
    request_within(shared, b, request, START_WAIT).await
}

/// `request`, waiting up to `wait` for the pane.
pub(crate) async fn request_within(
    shared: &Shared,
    b: &crate::control::normalize::Legacy,
    request: Option<crate::execution::ids::RequestId>,
    wait: std::time::Duration,
) -> std::result::Result<Value, Answer> {
    use crate::control::dispatch::{self, Origin, PolicyInput, Submitter};
    use crate::execution::codes::ErrorCode;
    // The answer's deadline counts from the request, not from accept, so
    // a 502 always lands inside the client's own 45 s (D1-4).
    let deadline = tokio::time::Instant::now() + wait;
    // A replay by request ID gets its first answer before any check that
    // could refuse it, or route it elsewhere, now (R2-8): after a restart,
    // inside the window before the worker's link registers, it must never
    // start a second agent.
    if let Some(req) = request {
        let replay = crate::control::dispatch::replay_of(&shared.lock(), &Submitter::Owner, req).map_err(|e| Answer::coded("unavailable", format!("{e:#}")))?;
        if let Some(acc) = replay {
            let bound = dispatch::until_bound(shared, acc.run, deadline.saturating_duration_since(tokio::time::Instant::now())).await;
            let host = Host::parse(b.host.as_deref().unwrap_or("")).unwrap_or(Host::Local);
            let bin = program(&b.app).map(|(bin, _)| bin).unwrap_or("agent");
            return answer(&mut shared.lock(), &acc, req, &host, bin, wait, bound);
        }
    }
    let (bin, _) = program(&b.app).map_err(|e| Answer::coded("invalid_spec", format!("{e:#}")))?;
    let host = Host::parse(b.host.as_deref().unwrap_or("")).map_err(|e| Answer::coded("invalid_spec", format!("{e:#}")))?;
    // S9 (§11): on a Mac whose worker serves the Studio too, a start for a
    // docket this hub doesn't write (a new one included) is the Studio's:
    // sent there as a run with this request's ID, and answered as this
    // route answers once its agent runs here, on this Mac's worker. A
    // basic host's start and a Herdr one stay here.
    // A request ID sent there before goes there again, or, the Studio not
    // reached, is never started here (M2-B r1, N6).
    {
        use crate::control::forward::{self, Route};
        let raw = crate::control::normalize::raw_of_legacy(b);
        let there_ok = host == Host::Local && crate::runtime::spawn_kind() != crate::runtime::Kind::Herdr;
        match forward::route(shared, request, there_ok, &raw.target, raw.placement.as_ref()) {
            Route::Here => {}
            Route::There(s) => {
                let request = request.unwrap_or_else(|| crate::execution::ids::RequestId(crate::control::store::new_id()));
                return forward::start(shared, &s, b, request, deadline.saturating_duration_since(tokio::time::Instant::now())).await;
            }
            Route::Refuse(e) => {
                let mut body = json!({ "error": e.message.trim_end_matches('.'), "code": "outcome_unknown" });
                if let Some(r) = request {
                    body["request_id"] = json!(r.hex());
                }
                return Err(Answer { status: 502, body });
            }
        }
    }
    // As M0 took it: an empty docket is refused as one that isn't there.
    let docket = b.docket.as_deref();
    // Outside the run model (§7.2, N9): Herdr, a shared docket; and, as the
    // hub ran before M1, a hub whose worker isn't there or whose link hasn't
    // registered yet (its boot pass, D1-3).
    let herdr_here = host == Host::Local && crate::runtime::spawn_kind() == crate::runtime::Kind::Herdr;
    let outside = {
        let core = shared.lock();
        let unlinked = core.runs.worker.is_some() && !core.runs.linked();
        if unlinked {
            say!("runs: the worker's link hasn't registered yet: this start takes M0's path");
        }
        matches!(host, Host::Herdr(_))
            || herdr_here
            || docket.is_some_and(|d| core.team.as_ref().is_some_and(|t| t.shares(d) || t.aliases.contains_key(d)))
            || core.runs.worker.is_none()
            || unlinked
    };
    if outside {
        return legacy(shared, &b.app, &b.cwd, b.prompt.as_deref(), b.title.as_deref(), docket, b.host.as_deref()).await.map_err(Answer::plain);
    }
    // Before any runtime call (T01): the docket, then the host.
    if let Some(d) = docket {
        precheck(&shared.lock(), d).map_err(Answer::refused)?;
    }
    if let Host::Rex(h) = &host {
        let link = shared.lock().mirror.host_links.get(h).cloned();
        // S10, §11: an enrolled worker's Rex isn't followed here as a basic
        // host; a start on it is refused, saying whose it is.
        if !link.as_ref().is_some_and(|l| l.connected)
            && let Some(id) = host_id(&host).await
            && let Some(w) = crate::runtime::rex::enrolled_worker(shared.lock().store.conn(), &id)
        {
            let msg = format!("rex:{h}'s Rex is enrolled as {w}'s worker: one driver per Rex. Start the agent on that worker instead (wh run start --on {w})");
            return Err(Answer { status: 409, body: json!({ "error": msg, "code": "runtime_enrolled" }) });
        }
        match link {
            Some(l) if l.connected => {}
            Some(l) => {
                return Err(Answer::coded(
                    "unavailable",
                    format!("{h} isn't reached now{}: start it on another host, or once it's back", l.error.map(|e| format!(" ({e})")).unwrap_or_default()),
                ));
            }
            None => {
                return Err(Answer::coded(
                    "unavailable",
                    format!("{h} isn't followed yet: if it's in `rex hosts`, Wheelhouse is still connecting to it, so try again in a moment"),
                ));
            }
        }
    }
    let mut hosts = std::collections::BTreeMap::new();
    let cwd = match &host {
        Host::Local => {
            let cwd = expand(&b.cwd);
            if !std::path::Path::new(&cwd).is_dir() {
                return Err(Answer::coded("invalid_spec", format!("{cwd} isn't a folder on this Mac")));
            }
            cwd
        }
        remote => {
            let abs = crate::hosts::resolve(remote, &b.cwd).await.map_err(|e| Answer::coded("invalid_spec", format!("{e:#}")))?;
            if let Some(id) = host_id(remote).await {
                hosts.insert(remote.id(), id);
            }
            abs
        }
    };
    let body = crate::control::normalize::Legacy { cwd, docket: docket.map(str::to_string), ..b.clone() };
    let (worker, now) = {
        let core = shared.lock();
        (core.runs.embedded(), core.clock.mono_ms())
    };
    // The project key's checkouts, read off the hub lock (M3-B r1 nit).
    crate::control::normalize::refresh_checkouts(now);
    let spec = crate::control::normalize::legacy(&body, &crate::control::normalize::Ctx::here(worker)).map_err(Answer::refused)?;
    let request = request.unwrap_or_else(|| crate::execution::ids::RequestId(crate::control::store::new_id()));
    // §20.1, §20.3: run admission's limits, off the hub lock, after
    // normalization, as `dispatch::submit_spec` checks them; 429 in this
    // route's own shape.
    crate::control::admission::admit(shared, &Submitter::Owner.principal(), request, &spec).map_err(Answer::pressure)?;
    let (acc, ticket) = {
        let mut core = shared.lock();
        let acc = dispatch::submit_in(&mut core, &Submitter::Owner, request, spec, None, Origin::Start, PolicyInput::start(), &hosts).map_err(|e| match e.code {
            ErrorCode::RuntimeEnrolled => Answer { status: 409, body: json!({ "error": e.message, "code": "runtime_enrolled" }) },
            _ => Answer::refused(e),
        })?;
        let ticket = core.starting.begin(&acc.docket);
        (acc, ticket)
    };
    let bound = dispatch::until_bound(shared, acc.run, deadline.saturating_duration_since(tokio::time::Instant::now())).await;
    let mut core = shared.lock();
    drop(ticket);
    answer(&mut core, &acc, request, &host, bin, wait, bound)
}

/// The route's answer, built under the lock it reads under: a pane bound
/// a moment ago is read again here, so a cancel that committed in between
/// isn't answered as a running pane (D1-5).
fn answer(
    core: &mut crate::hub::Core,
    acc: &crate::control::accept::Accepted,
    request: crate::execution::ids::RequestId,
    host: &Host,
    bin: &str,
    wait: std::time::Duration,
    bound: crate::control::dispatch::Bound,
) -> std::result::Result<Value, Answer> {
    use crate::control::dispatch::{self, Bound};
    let uncertain = core.runs.take_uncertain(acc.run);
    let bound = match bound {
        Bound::Running { .. } => match dispatch::bound_now(core.store.conn(), acc.run) {
            Ok(Some(now)) => now,
            Ok(None) | Err(_) => match crate::control::store::run(core.store.conn(), acc.run) {
                Ok(Some(r)) => Bound::Waiting { status: r.status, queue: None },
                _ => Bound::Unknown { reason: crate::execution::codes::ReasonCode::Other },
            },
        },
        other => other,
    };
    // A basic create whose outcome was unknown is answered as M0 answered
    // it, even when its pane turned up and joined at once (A31u, then A31a).
    let bound = match bound {
        Bound::Running { .. } if uncertain => Bound::Unknown { reason: crate::execution::codes::ReasonCode::CreateUnknown },
        other => other,
    };
    let ids = |mut v: Value| {
        v["docket"] = Value::String(acc.docket.clone());
        v["run"] = Value::String(acc.run.hex());
        v["request_id"] = Value::String(request.hex());
        v
    };
    let unknown = |error: String| Answer { status: 502, body: ids(json!({ "error": error, "code": "outcome_unknown", "alias": acc.alias })) };
    // What Rex or the worker said, in M0's words for a create on this Mac:
    // `starting claude in Rex on this Mac: …` (D1-8).
    let why = |core: &mut crate::hub::Core| -> Option<String> {
        core.runs.take_why(acc.run).or_else(|| worker_said(core, acc.run).map(|w| format!("starting {bin} in Rex on {}: {w}", crate::hosts::host_name(host))))
    };
    match bound {
        Bound::Running { binding, created } => {
            let others = core
                .store
                .state(&acc.docket)
                .ok()
                .flatten()
                .map_or(0, |st| st.agents_on().filter(|a| a.agent.block != created.block_id && agents::live(core, &a.agent.block).is_some()).count());
            Ok(ids(json!({ "block": created.block_id, "pane": format!("{SESSION}/{}", binding.label), "others": others, "attempt": binding.attempt.n })))
        }
        Bound::Ended(end) => {
            let why = why(core).unwrap_or_else(|| format!("its agent didn't start ({})", crate::control::store::word(&end.reason).replace('_', " ")));
            Err(Answer { status: 400, body: ids(json!({ "error": why, "code": crate::control::store::word(&end.reason) })) })
        }
        Bound::Unknown { .. } => {
            let why = why(core).unwrap_or_else(|| "the runtime didn't say whether it opened the pane".into());
            Err(unknown(format!("{} stays open: its agent may have started: {why}. Look before starting another: wh run show {}", acc.docket, acc.alias)))
        }
        // The reason too, when one is known (a create that didn't go on the record, D1-7).
        Bound::Waiting { status, .. } => {
            let why = why(core).map(|w| format!(" ({w})")).unwrap_or_default();
            Err(unknown(format!(
                "{}'s agent wasn't running in {} s ({}){why}: it may still start. Look before starting another: wh run show {}",
                acc.docket,
                wait.as_secs(),
                crate::control::store::word(&status),
                acc.alias
            )))
        }
    }
}

/// What the worker last said of why the run's current attempt didn't start
/// (Rex's own words for a create, as M0's answer gave them), if it did.
fn worker_said(core: &crate::hub::Core, run: crate::execution::ids::RunId) -> Option<String> {
    use crate::execution::wire::EventBody;
    let c = core.store.conn();
    let n = crate::control::store::run(c, run).ok()??.current_n?;
    let mut st = c.prepare("SELECT bytes FROM exec_events WHERE stream = ?1 AND disposition = 'admitted' ORDER BY seq DESC").ok()?;
    let rows = st.query_map([format!("attempt:{run}.{n}")], |r| r.get::<_, String>(0)).ok()?;
    for bytes in rows.flatten() {
        match serde_json::from_str::<EventBody>(&bytes) {
            Ok(EventBody::NotCreated { why, .. } | EventBody::CreateUncertain { why, .. }) => return Some(why),
            Ok(EventBody::PrepareFailed { detail, .. }) => return Some(detail),
            _ => {}
        }
    }
    None
}

/// `admits`, with the control plane's codes (§7.2's refusals): this hub
/// writes the docket (its own, or its pen is here), and it's open and not
/// on hold. Said in M0's words.
#[allow(clippy::result_large_err)]
fn precheck(core: &crate::hub::Core, docket: &str) -> std::result::Result<(), crate::execution::codes::ApiError> {
    use crate::control::accept::api_error;
    use crate::execution::codes::ErrorCode;
    let on = |code, msg: String| {
        let mut e = api_error(code, msg);
        e.docket = Some(docket.to_string());
        e
    };
    let st = match core.store.state(docket) {
        Ok(Some(st)) => st,
        Ok(None) => return Err(on(ErrorCode::NotFound, format!("no docket {docket}"))),
        Err(e) => return Err(on(ErrorCode::Unavailable, format!("{e:#}"))),
    };
    if let Some(why) = core.unwritable(docket) {
        return Err(match core.pen_away(docket) {
            Some(holder) => on(
                ErrorCode::DocketNotWritable,
                format!("{docket} is written on {holder} now, and this Mac holds a copy: start its agent on {holder}, or ask {holder} for the pen first (wh pen ask {docket})"),
            ),
            None => on(ErrorCode::DocketNotWritable, why),
        });
    }
    if !st.is_open() {
        return Err(on(ErrorCode::DocketClosed, format!("{docket} is {}: reopen it first", st.status.replace('_', " "))));
    }
    if let Some(h) = &st.hold {
        return Err(on(ErrorCode::DocketHeld, format!("{docket} is on hold ({h}): resume it first")));
    }
    Ok(())
}

/// A Rex host's installation id (`host_id`), from `rex hosts list`: what a
/// basic binding names (N7), and what S10 compares with enrolled workers'.
pub async fn host_id(host: &Host) -> Option<String> {
    let Host::Rex(label) = host else { return None };
    let hosts = crate::runtime::rex::Rex::default().hosts().await.ok()?;
    let entry = hosts.iter().find(|h| crate::runtime::rex::host_label(h) == Some(label.as_str()))?;
    let id = entry["host_id"].as_str().or_else(|| entry["host"]["host_id"].as_str())?;
    (!id.is_empty()).then(|| id.to_string())
}

// ---- A basic placement (A30, A31, A31n, A31u; after a cancel, V10) --------------------

/// What a basic attempt's create needs, read under the hub lock.
struct Basic {
    attempt: crate::execution::ids::AttemptRef,
    docket: String,
    host: Host,
    bin: &'static str,
    app: &'static str,
    session: Option<String>,
    pane: String,
    cwd: String,
    shown: String,
    prompt: Option<String>,
    sent: String,
    /// The host's Rex `host_id`, or its `rex:<label>` when Rex didn't say.
    instance: String,
    /// Its cancel committed before its create was asked for (Stopping).
    canceled: bool,
}

fn basic_plan(core: &crate::hub::Core, a: crate::execution::ids::AttemptRef) -> Result<Option<Basic>> {
    use crate::control::store as cs;
    use crate::execution::state::AttemptPhase;
    let c = core.store.conn();
    let (Some(run), Some(at)) = (cs::run(c, a.run)?, cs::attempt(c, a)?) else { return Ok(None) };
    if !matches!(at.phase, AttemptPhase::Starting | AttemptPhase::Stopping) || at.kind != crate::execution::transition::AttemptKind::Basic {
        return Ok(None);
    }
    let spec = run.spec()?;
    let policy = run.policy();
    let crate::execution::spec::Placement::Basic { host } = &spec.placement else { return Ok(None) };
    let host = Host::parse(host)?;
    let (bin, app) = program(&cs::word(&spec.agent.app))?;
    let cwd = match &spec.workspace {
        crate::execution::spec::WorkspaceSpec::Folder { path } => path.clone(),
        crate::execution::spec::WorkspaceSpec::Git { .. } => bail!("a basic host takes a folder"),
    };
    let docket = run.docket.clone();
    let session = core
        .mirror
        .sessions
        .values()
        .find(|s| s.runtime == crate::runtime::Kind::Rex && s.label == SESSION && s.host.as_deref() == host_of_session(&host))
        .map(|s| s.session_id.clone());
    let prompt = spec.prompt.as_ref().map(|p| p.text.clone()).filter(|p| !p.is_empty());
    let brief = crate::brief::elsewhere(core, &docket, None).unwrap_or_else(|e| {
        say!("{docket}: the brief for an agent on {}: {e:#}", crate::hosts::host_name(&host));
        format!("# {docket}\n\n(Wheelhouse couldn't put its brief together: ask the user for it.)\n")
    });
    let sent = prompt_elsewhere(prompt.as_deref(), &docket, &crate::hosts::host_name(&host), &brief);
    let instance = policy.rest.get("instance").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| host.id());
    Ok(Some(Basic {
        attempt: a,
        pane: pane_name(core, &docket),
        docket,
        host,
        bin,
        app,
        session,
        cwd,
        shown: policy.shown.unwrap_or_default(),
        prompt,
        sent,
        instance,
        canceled: at.phase == AttemptPhase::Stopping,
    }))
}

/// A basic attempt's create (A30's follow-up): the hub opens the agent on
/// its Rex host as M0 does, with its brief in the prompt (no `wh` there),
/// and commits M0's outcome as A31 (created: the binding live, the claim),
/// A31n (not created: ended, a docket made for it dropped) or A31u
/// (unknown: the docket stays open, noted, and the tracker adopts the pane
/// by its label if it turns up, A31a). A cancel that committed meanwhile
/// takes V10's rows instead: A31s (created: the claim, then its pane
/// closes, and the tracker ends it canceled), A31ns (not created, or never
/// asked for: ended canceled), A31us (unknown: adopted and closed if it
/// turns up). It runs as a task of its own, so a caller that goes away
/// doesn't cut it short.
pub(crate) async fn basic(shared: Shared, a: crate::execution::ids::AttemptRef) {
    let plan = {
        let core = shared.lock();
        basic_plan(&core, a)
    };
    let plan = match plan {
        Ok(Some(p)) => p,
        Ok(None) => return,
        Err(e) => {
            say!("runs: the basic attempt {a} can't start: {e:#}");
            settle_not_created(&shared, a, &format!("{e:#}"));
            return;
        }
    };
    // Canceled between A30 and now: nothing is asked of Rex (A31ns).
    if plan.canceled {
        settle_not_created(&shared, a, "it was canceled before its pane was asked for");
        return;
    }
    // S10 again, from what Rex says now: one driver per Rex.
    if let Some(id) = host_id(&plan.host).await {
        let enrolled = {
            let core = shared.lock();
            crate::control::dispatch::snapshot(core.store.conn()).ok().is_some_and(|s| s.runtimes.contains_key(&id))
        };
        if enrolled {
            settle_not_created(&shared, a, &format!("{}'s Rex is an enrolled worker's: one driver per Rex", plan.host.id()));
            return;
        }
    }
    // Its pane's name on the record before Rex is asked (V11c): a restart
    // while the create runs then knows what to look for.
    {
        let mut core = shared.lock();
        let named = core.store.write(|tx| {
            let c = tx.conn();
            match crate::control::store::attempt(c, a)? {
                Some(at) => name_pane(c, &plan, &at, None),
                None => Ok(()),
            }
        });
        // Unnamed, it isn't asked for: a boot finding no name knows Rex
        // was never asked (`settle_restarted`).
        if let Err(e) = named {
            say!("runs: {a}'s pane couldn't be named before its create: {e:#}");
            settle_not_created(&shared, a, &format!("its pane couldn't be named before its create: {e:#}"));
            return;
        }
    }
    let opened = open(&plan.host, plan.bin, plan.app, plan.session.as_deref(), &plan.pane, &plan.cwd, Some(&plan.sent)).await;
    settle_basic(&shared, &plan, opened);
}

/// A basic attempt's pane, by name, as a pending binding: the tracker fills
/// it in when it adopts it (A31a), and a create's reply fills it in here.
/// Named before the create (V11c), with the pane once Rex answered.
fn name_pane(c: &rusqlite::Connection, p: &Basic, a: &crate::control::store::AttemptRow, created: Option<&crate::runtime::Created>) -> Result<()> {
    use crate::control::store as cs;
    if let Some(b) = cs::binding_of(c, p.attempt)? {
        if let Some(cr) = created
            && b.block.is_none()
        {
            c.execute(
                "UPDATE exec_bindings SET session = ?2, window = ?3, block = ?4, updated_at = ?5 WHERE binding_id = ?1",
                rusqlite::params![b.binding_id.hex(), cr.session_id, cr.window_id, cr.block_id, crate::time::now_ms()],
            )?;
        }
        return Ok(());
    }
    cs::insert_binding(
        c,
        &cs::NewBinding {
            binding_id: crate::execution::ids::BindingId(cs::new_id()),
            attempt: p.attempt,
            generation: 1,
            worker_id: a.worker_id.ok_or_else(|| anyhow::anyhow!("a basic attempt names the embedded worker"))?,
            instance: &p.instance,
            session: created.map(|c| c.session_id.as_str()),
            window: created.and_then(|c| c.window_id.as_deref()),
            block: created.map(|c| c.block_id.as_str()),
            label: &p.pane,
            agent_session: None,
            activation: a.activation,
            correlation: None,
            state: crate::execution::binding::BindingState::Pending,
            at: &crate::time::now_ms(),
        },
    )
}

/// V11c: a basic attempt the last boot left in Starting (its create lived
/// only in that boot's memory, and may have run), or in Stopping with no
/// live binding: its create's outcome is unknown, A31u (with M0's note, so
/// its pane is found by its label) or A31us. It's then V11a's and V10's,
/// bounded by A33.
pub(crate) fn settle_restarted(shared: &Shared, a: crate::execution::ids::AttemptRef) {
    // No name on the record, released or not: Rex was never asked (`basic`
    // names its pane first), so nothing was made. It ends not created
    // (A31n), or canceled after a cancel (A31ns), with no owner needed.
    let asked = {
        let core = shared.lock();
        core.store.conn().query_row("SELECT EXISTS (SELECT 1 FROM exec_bindings WHERE run_id = ?1 AND n = ?2)", rusqlite::params![a.run.hex(), a.n], |r| r.get::<_, bool>(0))
    };
    match asked {
        Ok(false) => {
            say!("runs: {a} was waiting for its create as Wheelhouse stopped: Rex was never asked, so nothing was made");
            settle_not_created(shared, a, "Wheelhouse restarted before its pane was asked for");
            return;
        }
        Ok(true) => {}
        Err(e) => say!("runs: the basic attempt {a}, left from before the restart, can't be read: {e:#}"),
    }
    let plan = {
        let core = shared.lock();
        basic_plan(&core, a).map(|p| {
            p.map(|mut p| {
                // The name it was opened under, when it was named (`basic`).
                if let Ok(Some(b)) = crate::control::store::binding_of(core.store.conn(), a)
                    && !b.label.is_empty()
                {
                    p.pane = b.label;
                }
                p
            })
        })
    };
    match plan {
        Ok(Some(p)) => {
            say!("runs: {a} was starting on {} as Wheelhouse stopped: its outcome is unknown", p.host.id());
            settle_basic(shared, &p, Err(anyhow::Error::new(crate::runtime::MaybeCreated("Wheelhouse restarted while Rex was opening its pane".into()))));
        }
        Ok(None) => {}
        Err(e) => say!("runs: the basic attempt {a}, left from before the restart, can't be read: {e:#}"),
    }
}

/// How `basic_not_created` ends a basic attempt: A31n (`not_started`,
/// `not_created`), or after a cancel A31ns (`canceled`, V10).
fn not_created(edge: crate::execution::transition::Edge) -> crate::control::admit::End {
    use crate::execution::codes::{Outcome, ReasonCode};
    match edge {
        crate::execution::transition::Edge::A31ns => crate::control::admit::End::new(Outcome::Canceled, ReasonCode::CanceledByOwner),
        _ => crate::control::admit::End::new(Outcome::NotStarted, ReasonCode::NotCreated),
    }
}

/// A31n, or A31ns after a cancel, with no pane made: what stopped it before
/// the runtime was asked, or its definite `NotCreated`.
fn settle_not_created(shared: &Shared, a: crate::execution::ids::AttemptRef, why: &str) {
    use crate::control::{admit, store as cs};
    use crate::execution::transition::{self as tr, Actor, Event};
    let mut core = shared.lock();
    let res = core.commit(&[Who::Hub], |tx, s| {
        let (Some(run), Some(at)) = (cs::run(tx.conn(), a.run)?, cs::attempt(tx.conn(), a)?) else { return Ok(()) };
        if let Ok(step) = tr::step(&at.attempt(), &Event::BasicNotCreated, Actor::Control) {
            admit::apply(tx, s, &run, &at, step, admit::Effects { end: Some(not_created(step.edge)), ..Default::default() })?;
        }
        Ok(())
    });
    if let Err(e) = res {
        say!("runs: ending the basic attempt {a}: {e:#}");
    }
    core.runs.why_for_route(a.run, why.to_string());
    core.runs.changed(a.run);
    core.runs.wake();
}

/// What a basic create's commit leaves to do.
enum Settled {
    /// A31: on the record; the tracker follows it now.
    Running,
    /// A31s (V10): on the record, an agent that started though its run was
    /// canceled: the tracker follows it, and its pane closes now.
    Canceled,
    /// Ended or gone while it opened: its pane closes.
    Close,
}

/// Close a pane, off the hub lock.
pub(crate) fn close_later(session: String, block: String) {
    let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
    rt.spawn(async move {
        if let Err(e) = crate::runtime::for_id(&block).close(&session, &block).await {
            say!("runs: closing {block}, whose run was canceled as it opened: {e:#}");
        }
    });
}

/// Commit what the basic create came to (A31, A31n, A31u; A31s, A31ns,
/// A31us after a cancel), as M0's `settle` does for the pane, the record
/// and the tracker.
fn settle_basic(shared: &Shared, p: &Basic, opened: Result<crate::runtime::Created>) {
    use crate::control::{admit, record_outbox, store as cs};
    use crate::execution::codes::ReasonCode;
    use crate::execution::state::AttemptPhase;
    use crate::execution::transition::{self as tr, Actor, Edge, Event};
    let mut core = shared.lock();
    let docket = p.docket.as_str();
    let place = format!("{SESSION}/{} on {}", p.pane, p.host.id());
    // Its pane, by name, for the tracker to fill in when it adopts it (A31a).
    let named = |c: &rusqlite::Connection, a: &cs::AttemptRow, created: Option<&crate::runtime::Created>| name_pane(c, p, a, created);
    match opened {
        Ok(created) => {
            let agent =
                AgentRef { app: p.app.into(), host: p.host.id(), block: created.block_id.clone(), rex_session: SESSION.into(), pane: p.pane.clone(), cwd: Some(p.shown.clone()) };
            // The runtime may have shown the new pane to the mirror first,
            // and it got a docket of its own: it goes, for this one.
            let stray = core.agents.by_block.get(&created.block_id).map(|t| t.docket.clone()).filter(|d| d != docket);
            let res = core.commit(&[Who::Hub, Who::Owner], |tx, s| {
                let c = tx.conn();
                let (Some(run), Some(a)) = (cs::run(c, p.attempt.run)?, cs::attempt(c, p.attempt)?) else { return Ok(Settled::Close) };
                if !matches!(a.phase, AttemptPhase::Starting | AttemptPhase::Stopping) {
                    return Ok(Settled::Close);
                }
                named(c, &a, Some(&created))?;
                // V12: not while a run on it hasn't ended.
                if let Some(other) = &stray
                    && s.writable(tx, other).is_ok()
                    && !cs::live_runs_on(c, other, None)?
                {
                    let set = s.sign(tx, other, "set", &Who::Hub, None, json!({ "status": "dropped" }), Vec::new())?;
                    tx.append_staged(&set)?;
                    let rel = s.sign(
                        tx,
                        other,
                        "release",
                        &Who::Hub,
                        None,
                        json!({ "reason": format!("it's {docket}, started from Wheelhouse"), "block": created.block_id }),
                        Vec::new(),
                    )?;
                    tx.append_staged(&rel)?;
                }
                // A31, or A31s after the cancel (V10): the binding live, the claim.
                let step = tr::step(&a.attempt(), &Event::BasicCreated, Actor::Control).map_err(|e| anyhow::anyhow!("{e:?}"))?;
                admit::apply(tx, s, &run, &a, step, admit::Effects { claim: Some(json!({ "source": "wheelhouse", "agent": agent })), ..Default::default() })?;
                if step.edge == Edge::A31s {
                    return Ok(Settled::Canceled);
                }
                // Closed or put on hold while it opened: it's still started, and the record says so.
                let changed = tx.state(docket)?.and_then(|st| match &st.hold {
                    _ if !st.is_open() => Some(format!("was {} as it started", st.status.replace('_', " "))),
                    Some(h) => Some(format!("was put on hold ({h}) as it started")),
                    None => None,
                });
                if let Some(ch) = &changed {
                    let n = s.sign(
                        tx,
                        docket,
                        "note",
                        &Who::Hub,
                        Some(format!("{docket} {ch}: its agent is in {place}. Stop it if it shouldn't go on.")),
                        json!({ "block": created.block_id }),
                        Vec::new(),
                    )?;
                    tx.append_staged(&n)?;
                } else if tx.state(docket)?.is_some_and(|st| st.status == "todo") {
                    let set = s.sign(tx, docket, "set", &Who::Hub, None, json!({ "status": "in_progress" }), Vec::new())?;
                    tx.append_staged(&set)?;
                }
                if let Some(pr) = &p.prompt {
                    let n = s.sign(tx, docket, "note", &Who::Owner, Some(pr.clone()), json!({ "via": "prompt", "from": "wheelhouse", "block": created.block_id }), Vec::new())?;
                    tx.append_staged(&n)?;
                }
                Ok(Settled::Running)
            });
            match res {
                Ok((Settled::Running, _)) => {
                    agents::adopt(&mut core, docket, &agent, p.prompt.as_deref());
                    core.live_changed();
                }
                // V10: the tracker follows it, so its close ends the attempt (A19t, canceled).
                Ok((Settled::Canceled, _)) => {
                    agents::adopt(&mut core, docket, &agent, None);
                    core.live_changed();
                    close_later(created.session_id.clone(), created.block_id.clone());
                }
                Ok((Settled::Close, _)) => close_later(created.session_id.clone(), created.block_id.clone()),
                Err(e) => {
                    // The docket's pen moved by force as it opened: the pane
                    // keeps a docket this Mac writes, as M0 does.
                    say!("{docket}: its agent started in {place} ({}), and it isn't on {docket}: {e:#}", created.block_id);
                    core.runs.why_for_route(p.attempt.run, format!("{docket}'s agent started in {place}, but it isn't on {docket}: {e:#}"));
                }
            }
        }
        // The pane may be open, with its task: the docket stays, saying so,
        // and nothing is opened again. The note says where it would be, so
        // it joins the docket if it turns up (`agents::take_unknown`, A31a).
        // After a cancel (A31us, V10) there's no note: it's adopted and
        // closed if it turns up.
        Err(e) if crate::runtime::maybe_created(&e) => {
            let note = format!("Its agent may have started: {e:#}. Look for the pane {place} before starting another, and close {docket} if there's none.");
            let data = json!({ "start": "unknown", "pane": place, "name": p.pane, "host": p.host.id(), "runtime": "rex", "app": p.app, "cwd": p.shown, "prompt": p.prompt });
            let res = core.commit(&[Who::Hub], |tx, s| {
                let (Some(run), Some(a)) = (cs::run(tx.conn(), p.attempt.run)?, cs::attempt(tx.conn(), p.attempt)?) else { return Ok(false) };
                let Ok(step) = tr::step(&a.attempt(), &Event::BasicUnknown, Actor::Control) else { return Ok(false) };
                // The pane it may have: its name and its host's Rex, no block
                // yet. The tracker fills it in when it adopts it (A31a, V1).
                named(tx.conn(), &a, None)?;
                admit::apply(tx, s, &run, &a, step, admit::Effects { reason: Some(ReasonCode::CreateUnknown), ..Default::default() })?;
                if step.edge == Edge::A31u {
                    record_outbox::write(
                        tx,
                        s,
                        record_outbox::RunEntry { docket, kind: "note", body: Some(note.clone()), data: data.clone(), blobs: Vec::new(), run: run.run_id, n: Some(a.n) },
                    )?;
                }
                Ok(step.edge == Edge::A31u)
            });
            match res {
                Ok((uncertain, _)) => {
                    // Answered as M0 answered it, whatever its pane does next.
                    if uncertain {
                        core.runs.uncertain_for_route(p.attempt.run);
                    }
                    agents::take_unknown_on(&mut core, docket);
                }
                Err(x) => say!("{docket}: its agent may have started in {place}, and it couldn't be noted: {x:#}"),
            }
            core.runs.why_for_route(p.attempt.run, format!("{e:#}"));
        }
        Err(e) => {
            let res = core.commit(&[Who::Hub], |tx, s| {
                let (Some(run), Some(a)) = (cs::run(tx.conn(), p.attempt.run)?, cs::attempt(tx.conn(), p.attempt)?) else { return Ok(()) };
                if let Ok(step) = tr::step(&a.attempt(), &Event::BasicNotCreated, Actor::Control) {
                    admit::apply(tx, s, &run, &a, step, admit::Effects { end: Some(not_created(step.edge)), ..Default::default() })?;
                }
                Ok(())
            });
            if let Err(x) = res {
                say!("{docket}: its agent didn't start ({e:#}), and that couldn't be noted: {x:#}");
            }
            core.runs.why_for_route(p.attempt.run, format!("{e:#}"));
        }
    }
    core.runs.changed(p.attempt.run);
    core.runs.wake();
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
            // Under fake-rex's lock: the first start's last fake-rex edit
            // may still be under way, and would write the world it read
            // over this one (its `open_reply` lost).
            crate::control::dispatch::tests::World(world.clone()).put(json!({ "sessions": [], "hosts": { host: { "sessions": [], "open_delay": 1, "open_reply": reply } } }));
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
        // What opened on the host is remembered process-wide as its
        // (`runtime::rex::remember`), by ids fake-rex gives every server
        // alike (`session:wheelhouse`): forgotten, so a later test's local
        // pane of that id isn't sent to m0-gone.
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&world).unwrap()).unwrap();
        for s in v["hosts"][host]["sessions"].as_array().into_iter().flatten() {
            crate::runtime::rex::remember(s["session_id"].as_str().unwrap_or_default(), None);
            for b in s["windows"].as_array().into_iter().flatten().flat_map(|w| w["blocks"].as_array().cloned().unwrap_or_default()) {
                crate::runtime::rex::remember(b["block_id"].as_str().unwrap_or_default(), None);
            }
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

    // ==== Review m1-d1 r1, D1-1 and V10: a basic run canceled while its create is in flight

    mod v10 {
        use super::*;
        use crate::control::dispatch::{self, Cancel, Origin, Pane, PolicyInput, Submitter, tests::Scratch};
        use crate::control::store as cs;
        use crate::execution::codes::{Outcome, ReasonCode};
        use crate::execution::ids::{AttemptRef, RequestId, RunId};
        use crate::execution::state::{AttemptPhase, RunStatus};

        fn mini() -> Value {
            json!({ "hosts": { "mac": { "this_machine": true, "sessions": [] }, "mini": { "home": "/srv", "sessions": [], "host_id": "host-mini" } } })
        }

        async fn scratch(tag: &str) -> Scratch {
            let h = Scratch::new(tag, mini()).await;
            h.until("mini is followed", || h.shared.lock().mirror.host_links.get("mini").is_some_and(|l| l.connected)).await;
            h
        }

        /// A basic start on mini, accepted and placed (A30): the loop runs its create.
        fn submit(h: &Scratch, prompt: &str) -> (RunId, String) {
            let b = crate::control::normalize::Legacy {
                app: "claude".into(),
                cwd: "/srv/app".into(),
                prompt: Some(prompt.into()),
                host: Some("rex:mini".into()),
                ..Default::default()
            };
            let worker = h.shared.lock().runs.embedded();
            let spec = crate::control::normalize::legacy(&b, &crate::control::normalize::Ctx::here(worker)).unwrap();
            let acc = dispatch::submit_spec(&h.shared, &Submitter::Owner, RequestId(cs::new_id()), spec, None, Origin::Start, PolicyInput::start(), &Default::default()).unwrap();
            (acc.run, acc.docket)
        }

        fn cancel(h: &Scratch, run: RunId) {
            let st =
                dispatch::cancel(&h.shared, &Submitter::Owner, run, Cancel { expected_revision: None, expected_attempt: None, pane: Pane::Close, reason: None, command: None })
                    .unwrap();
            assert_eq!(st.status, RunStatus::Stopping, "A20: Stopping, its create still in flight");
        }

        fn attempt(h: &Scratch, run: RunId) -> cs::AttemptRow {
            cs::attempt(h.shared.lock().store.conn(), AttemptRef { run, n: 1 }).unwrap().unwrap()
        }

        fn ended_once(h: &Scratch, run: RunId, docket: &str) {
            let core = h.shared.lock();
            let r = cs::run(core.store.conn(), run).unwrap().unwrap();
            assert_eq!((r.status, r.outcome), (RunStatus::Ended, Some(Outcome::Canceled)));
            let a = cs::attempt(core.store.conn(), AttemptRef { run, n: 1 }).unwrap().unwrap();
            assert_eq!((a.phase, a.outcome, a.end_reason), (AttemptPhase::Ended, Some(Outcome::Canceled), Some(ReasonCode::CanceledByOwner)));
            let ends = crate::control::admit::tests::entries(&core, docket).into_iter().filter(|e| e.kind == "observed" && e.data["event"] == "ended").count();
            assert_eq!(ends, 1, "ended exactly once");
        }

        async fn held_pane(h: &Scratch) -> String {
            h.until("mini made the pane, its reply held", || h.world.blocks(Some("mini")).len() == 1).await;
            h.world.blocks(Some("mini"))[0]["block_id"].as_str().unwrap().to_string()
        }

        /// The reviewer's case: the create's reply held, a cancel with
        /// `close_pane`, then the reply lost (A31us). The pane turns up, is
        /// adopted by its label (A31a) and closed, as its run was canceled;
        /// the tracker ends it `canceled`, once. No M0 `start: unknown` note.
        #[tokio::test]
        async fn canceled_then_unknown_is_adopted_closed_and_ended_once() {
            let _lock = crate::settings::ENV_LOCK.lock().await;
            let h = scratch("v10u").await;
            h.world.edit(|v| v["hosts"]["mini"]["hold_reply"] = json!(true));
            let (run, d) = submit(&h, "Reply lost after a cancel");
            let block = held_pane(&h).await;
            cancel(&h, run);
            h.world.edit(|v| {
                v["hosts"]["mini"]["hold_reply"] = json!(false);
                v["hosts"]["mini"]["open_reply"] = json!("lost");
            });
            h.until("its pane is closed after its adoption", || h.world.blocks(Some("mini")).is_empty()).await;
            assert!(crate::control::admit::tests::entries(&h.shared.lock(), &d).iter().all(|e| e.data["start"] != "unknown"), "no M0 note after a cancel");
            assert_eq!(attempt(&h, run).phase, AttemptPhase::Running, "A31a, as it turned up");
            crate::agents::gone_for_good(&mut h.shared.lock(), &block);
            ended_once(&h, run, &d);
        }

        /// The reviewer's case: the cancel, then the create's reply (A31s):
        /// an agent did start, so it's claimed and followed, its pane is
        /// closed, and the tracker ends it `canceled`, once.
        #[tokio::test]
        async fn canceled_then_created_is_claimed_closed_and_ended_once() {
            let _lock = crate::settings::ENV_LOCK.lock().await;
            let h = scratch("v10c").await;
            h.world.edit(|v| v["hosts"]["mini"]["hold_reply"] = json!(true));
            let (run, d) = submit(&h, "Created after a cancel");
            let block = held_pane(&h).await;
            cancel(&h, run);
            h.world.edit(|v| v["hosts"]["mini"]["hold_reply"] = json!(false));
            h.until("its pane is closed", || h.world.blocks(Some("mini")).is_empty()).await;
            {
                let core = h.shared.lock();
                let a = cs::attempt(core.store.conn(), AttemptRef { run, n: 1 }).unwrap().unwrap();
                assert_eq!(a.phase, AttemptPhase::Stopping, "A31s: Same");
                let b = cs::binding_of(core.store.conn(), a.attempt_ref()).unwrap().unwrap();
                assert_eq!((b.state, b.block.as_deref()), (crate::execution::binding::BindingState::Live, Some(block.as_str())));
                assert_eq!(crate::control::admit::tests::entries(&core, &d).iter().filter(|e| e.kind == "claim").count(), 1, "the claim: an agent did start");
                assert!(core.agents.by_block.contains_key(&block), "followed, so its close ends it");
            }
            crate::agents::gone_for_good(&mut h.shared.lock(), &block);
            ended_once(&h, run, &d);
        }

        /// V11c (review m1-d1 r2): a basic attempt whose create lived only in
        /// the last boot's memory. In Starting at boot, it goes Unknown
        /// (A31u) with M0's note naming the pane it was opened under, and the
        /// pane, when it turns up, is adopted by that name (A31a). In Stopping
        /// with no live binding, it goes Unknown too (A31us, no note), and is
        /// adopted, then closed, the same way. Once per process.
        #[test]
        fn r3_v11c_a_basic_attempt_a_restart_left_goes_unknown_and_is_found_by_its_name() {
            for canceled in [false, true] {
                let (shared, acc) = placed();
                let me = AttemptRef { run: acc.run, n: 1 };
                {
                    let mut core = shared.lock();
                    let plan = basic_plan(&core, me).unwrap().unwrap();
                    core.store
                        .write(|tx| {
                            let a = cs::attempt(tx.conn(), me)?.unwrap();
                            name_pane(tx.conn(), &plan, &a, None)
                        })
                        .unwrap();
                }
                if canceled {
                    dispatch::cancel(
                        &shared,
                        &Submitter::Owner,
                        acc.run,
                        Cancel { expected_revision: None, expected_attempt: None, pane: Pane::Close, reason: None, command: None },
                    )
                    .unwrap();
                }
                // The restart: the loop's first step on a new boot.
                dispatch::settle_left(&shared);
                let mut core = shared.lock();
                let a = cs::attempt(core.store.conn(), me).unwrap().unwrap();
                let prior = if canceled { AttemptPhase::Stopping } else { AttemptPhase::Starting };
                assert_eq!((a.phase, a.prior_phase), (AttemptPhase::Unknown, Some(prior)), "canceled: {canceled}");
                let label = cs::binding_of(core.store.conn(), me).unwrap().unwrap().label;
                let notes: Vec<_> = crate::control::admit::tests::entries(&core, &acc.docket).into_iter().filter(|e| e.data["start"] == "unknown").collect();
                if canceled {
                    assert!(notes.is_empty(), "A31us: no M0 note");
                } else {
                    assert_eq!(notes.len(), 1);
                    assert_eq!(notes[0].data["name"], label.as_str(), "the name it was opened under");
                }
                crate::agents::run_tests::on_host(&mut core, "mini", "block:rs1", &label);
                assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Running, "A31a, by its name");
                drop(core);
                dispatch::settle_left(&shared);
                assert_eq!(cs::attempt(shared.lock().store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Running, "once per process");
            }
        }

        /// The cancel family's table (review m1-d1 r3): a basic attempt a
        /// restart left with no name on the record was never handed to Rex
        /// (`basic` names its pane first). At boot it ends not created
        /// (A31n), or canceled after a cancel (A31ns), with nothing for the
        /// owner. Before, it went Unknown with nothing to find, until A33.
        #[test]
        fn r5_a_basic_attempt_never_asked_for_ends_not_created_at_boot() {
            for canceled in [false, true] {
                let (shared, acc) = placed();
                let me = AttemptRef { run: acc.run, n: 1 };
                if canceled {
                    dispatch::cancel(
                        &shared,
                        &Submitter::Owner,
                        acc.run,
                        Cancel { expected_revision: None, expected_attempt: None, pane: Pane::Close, reason: None, command: None },
                    )
                    .unwrap();
                }
                // The restart: the loop's first step on a new boot.
                dispatch::settle_left(&shared);
                let core = shared.lock();
                let a = cs::attempt(core.store.conn(), me).unwrap().unwrap();
                let want = if canceled { (Outcome::Canceled, ReasonCode::CanceledByOwner) } else { (Outcome::NotStarted, ReasonCode::NotCreated) };
                assert_eq!((a.phase, a.outcome, a.end_reason), (AttemptPhase::Ended, Some(want.0), Some(want.1)), "canceled: {canceled}");
                let ends = crate::control::admit::tests::entries(&core, &acc.docket).into_iter().filter(|e| e.data["event"] == "ended").count();
                assert_eq!(ends, 1, "canceled: {canceled}");
            }
        }

        /// R2-8 (review m1-d1 r2): a basic run with no route waiting (started
        /// through the API, or its route answered already) keeps nothing for
        /// one when its create's outcome is unknown: a later replay of a
        /// running pane isn't told 502.
        #[tokio::test]
        async fn r3_r2_8_with_no_route_waiting_nothing_is_kept_for_one() {
            let (shared, acc) = placed();
            let me = AttemptRef { run: acc.run, n: 1 };
            let plan = basic_plan(&shared.lock(), me).unwrap().unwrap();
            settle_basic(&shared, &plan, Err(anyhow::Error::new(crate::runtime::MaybeCreated("the reply was lost".into()))));
            let mut core = shared.lock();
            assert_eq!(cs::attempt(core.store.conn(), me).unwrap().unwrap().phase, AttemptPhase::Unknown, "A31u");
            assert!(!core.runs.take_uncertain(acc.run), "nothing kept for a route");
            assert!(core.runs.take_why(acc.run).is_none());
        }

        /// R2-1 (V11a): a basic start's reply is lost (A31u) while its pane
        /// can't be seen yet; the owner cancels it (A20u: it stays Unknown).
        /// Its pane then turns up: adopted by its label (A31a), closed as its
        /// run was canceled, and the tracker ends it `canceled`, once, with
        /// no pane left on mini.
        #[tokio::test]
        async fn r3_v11a_unknown_then_canceled_then_its_pane_turns_up_ends_once() {
            let _lock = crate::settings::ENV_LOCK.lock().await;
            let h = scratch("v11a").await;
            h.world.edit(|v| {
                v["hosts"]["mini"]["open_reply"] = json!("lost");
                v["hosts"]["mini"]["fail_view"] = json!(true);
            });
            let (run, d) = submit(&h, "Reply lost, then canceled");
            h.until("A31u: its outcome unknown", || attempt(&h, run).phase == AttemptPhase::Unknown).await;
            let block = h.world.blocks(Some("mini"))[0]["block_id"].as_str().unwrap().to_string();
            dispatch::cancel(&h.shared, &Submitter::Owner, run, Cancel { expected_revision: None, expected_attempt: None, pane: Pane::Close, reason: None, command: None })
                .unwrap();
            assert_eq!(attempt(&h, run).phase, AttemptPhase::Unknown, "A20u");
            h.world.edit(|v| v["hosts"]["mini"]["fail_view"] = json!(false));
            h.until("its pane, adopted, is closed", || h.world.blocks(Some("mini")).is_empty()).await;
            crate::agents::gone_for_good(&mut h.shared.lock(), &block);
            ended_once(&h, run, &d);
            let asked = crate::control::admit::tests::entries(&h.shared.lock(), &d).into_iter().filter(|e| e.data["event"] == "cancel-requested").count();
            assert_eq!(asked, 1);
        }

        /// V11b (review m1-d1 r2): the cancel, then the create's reply (A31s),
        /// and the close after the commit fails (as a restart between the two
        /// would leave it): the pane stays, its agent running. The sweep
        /// issues the close again; the tracker then ends it `canceled`, once,
        /// with no pane left on mini.
        #[tokio::test]
        async fn r3_v11b_a_close_that_failed_after_a31s_goes_again_on_the_sweep() {
            let _lock = crate::settings::ENV_LOCK.lock().await;
            let h = scratch("v11b").await;
            h.world.edit(|v| v["hosts"]["mini"]["hold_reply"] = json!(true));
            let (run, d) = submit(&h, "Its close fails after a cancel");
            let block = held_pane(&h).await;
            cancel(&h, run);
            h.world.edit(|v| {
                v["hosts"]["mini"]["hold_reply"] = json!(false);
                v["hosts"]["mini"]["fail_close"] = json!(1);
            });
            h.until("A31s, and its close failed", || h.world.read()["hosts"]["mini"]["fail_close"] == 0).await;
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            assert_eq!(h.world.blocks(Some("mini")).len(), 1, "the pane stays, its close failed");
            assert_eq!(attempt(&h, run).phase, AttemptPhase::Stopping);
            let mut st = crate::control::liveness::Sweep::new(Default::default(), crate::control::liveness::embedded_pass(), std::time::Instant::now());
            let s = crate::control::liveness::sweep(&h.shared, &mut st, std::time::Instant::now()).await;
            assert_eq!(s.closed, [AttemptRef { run, n: 1 }]);
            assert!(h.world.blocks(Some("mini")).is_empty(), "closed again");
            crate::agents::gone_for_good(&mut h.shared.lock(), &block);
            ended_once(&h, run, &d);
        }

        /// V13a (review m1-d1 r3): a cancel is a standing order. For a basic,
        /// an attached and an embedded run, Running, then canceled with
        /// `close_pane` while Rex fails the first close (fake-rex
        /// `fail_close: 1`), left Stopping, or quarantined from there (A33):
        /// the pane is gone after the next sweep (the control plane's, for
        /// basic and attached) or pass (the worker's, for embedded), and a run
        /// left Stopping then ends once, `canceled`.
        #[tokio::test]
        async fn r5_v13a_a_failed_close_goes_again_in_every_kind_and_phase() {
            let _lock = crate::settings::ENV_LOCK.lock().await;
            let h = scratch("v13a").await;
            let mut n = 0;
            for kind in ["basic", "attached", "embedded"] {
                for quarantined in [false, true] {
                    n += 1;
                    // Running, with its pane.
                    let (run, docket, block, host) = match kind {
                        "basic" => {
                            let (run, d) = submit(&h, &format!("Basic {n}"));
                            h.until("A31: Running", || attempt(&h, run).phase == AttemptPhase::Running).await;
                            let b = cs::binding_of(h.shared.lock().store.conn(), AttemptRef { run, n: 1 }).unwrap().unwrap().block.unwrap();
                            (run, d, b, Some("mini"))
                        }
                        "attached" => {
                            let block = format!("block:att-{n}");
                            let at = crate::time::now();
                            h.world.edit(|v| {
                                let pane = json!({ "block_id": block, "label": format!("att-{n}"), "cwd": "/srv", "process": "claude", "records": [{ "state": "idle", "app": "claude-code", "updated_at": at }] });
                                // Its own session id: fake-rex names mini's `session:wheelhouse` too,
                                // and the process-wide `rex::remember` would route a close there.
                                v["sessions"] = json!([{ "session_id": format!("session:here-{n}"), "label": "wheelhouse", "windows": [{ "window_id": format!("window:att-{n}"), "label": "att", "blocks": [pane] }] }]);
                            });
                            h.until("the tracker follows it", || h.shared.lock().agents.by_block.contains_key(&block)).await;
                            let d = h.shared.lock().open(&crate::hub::Who::Owner, &format!("Attached {n}"), json!({ "protocol": "none" })).unwrap();
                            crate::agents::join(&mut h.shared.lock(), &block, &d, None).unwrap();
                            let run = cs::runs_on(h.shared.lock().store.conn(), &d).unwrap()[0].run_id;
                            (run, d, block, None)
                        }
                        _ => {
                            let (status, v) = h.post_start(json!({ "app": "claude", "cwd": h.work, "prompt": format!("Embedded {n}") }), None).await;
                            assert_eq!(status, 200, "{v}");
                            let run = RunId::parse(v["run"].as_str().unwrap()).unwrap();
                            (run, v["docket"].as_str().unwrap().to_string(), v["block"].as_str().unwrap().to_string(), None)
                        }
                    };
                    assert_eq!(attempt(&h, run).phase, AttemptPhase::Running, "{kind}");
                    let fail = |v: &mut Value, x: i64| match host {
                        Some(hh) => v["hosts"][hh]["fail_close"] = json!(x),
                        None => v["fail_close"] = json!(x),
                    };
                    h.world.edit(|v| fail(v, 1));
                    cancel(&h, run);
                    let consumed = |h: &Scratch| match host {
                        Some(hh) => h.world.read()["hosts"][hh]["fail_close"] == 0,
                        None => h.world.read()["fail_close"] == 0,
                    };
                    h.until("its first close failed", || consumed(&h)).await;
                    let here = |h: &Scratch| h.world.blocks(host).iter().any(|b| b["block_id"] == block.as_str());
                    assert!(here(&h), "{kind}: the pane stays, its close failed");
                    if quarantined {
                        let a = attempt(&h, run);
                        let due = crate::control::liveness::Due {
                            attempt: a.attempt_ref(),
                            kind: a.kind,
                            phase: a.phase,
                            revision: a.revision,
                            act: crate::control::liveness::Act::Quarantine,
                        };
                        assert!(crate::control::liveness::quarantine(&mut h.shared.lock(), &due).unwrap(), "{kind}: A33 from Stopping");
                    }
                    if kind != "embedded" {
                        let mut st = crate::control::liveness::Sweep::new(Default::default(), crate::control::liveness::embedded_pass(), std::time::Instant::now());
                        crate::control::liveness::sweep(&h.shared, &mut st, std::time::Instant::now()).await;
                    }
                    h.until(&format!("{kind} (quarantined: {quarantined}): its pane closed again"), || !here(&h)).await;
                    if quarantined {
                        assert_eq!(attempt(&h, run).phase, AttemptPhase::Quarantined, "the owner resolves it, its pane shown gone");
                    } else {
                        crate::agents::gone_for_good(&mut h.shared.lock(), &block);
                        ended_once(&h, run, &docket);
                    }
                }
            }
        }

        // ---- The cancel family's table (review m1-d1 r3) ----

        #[derive(Clone, Copy, Debug, PartialEq)]
        enum When {
            /// In the accept's own hold: before Rex is asked.
            Before,
            /// While Rex makes the pane: its reply held (basic), or its
            /// create slow (embedded).
            During,
            /// Once Registered, before it runs: its docket held, so A10
            /// withholds the Activate. Embedded only: a basic create's
            /// reply binds the pane and goes Running in one commit (A31).
            Bound,
            /// Once it runs.
            Running,
        }

        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Made {
            Yes,
            No,
            Unknown,
        }

        #[derive(Clone, Copy, Debug, PartialEq)]
        enum At {
            Never,
            /// While the create's outcome is still to come.
            BeforeOutcome,
            AfterOutcome,
        }

        #[derive(Clone, Copy, Debug)]
        struct Case {
            basic: bool,
            when: When,
            made: Made,
            fail_close: bool,
            restart: At,
            share: At,
        }

        /// A new boot, in process: its boot step (V11c), then its first sweep
        /// (V13a). The embedded worker's own restart is its journal's
        /// recovery, which `worker::tests` crosses (`probe_r3_…`, `r3_…`).
        async fn restart(h: &Scratch) {
            h.shared.lock().runs.reboot();
            dispatch::settle_left(&h.shared);
            sweep_once(h).await;
        }

        async fn sweep_once(h: &Scratch) {
            let now = std::time::Instant::now();
            let mut st = crate::control::liveness::Sweep::new(Default::default(), crate::control::liveness::embedded_pass(), now);
            crate::control::liveness::sweep(&h.shared, &mut st, now).await;
        }

        /// A share of the docket, as `team::member::share` does it for the
        /// runs: the wait, then the recheck that marks lost or refuses.
        async fn share(shared: Shared, docket: String) {
            if dispatch::clear_for_share(&shared, &docket, std::time::Duration::from_secs(3)).await.is_ok() {
                let _ = dispatch::settle_for_share(&mut shared.lock(), &docket);
            }
        }

        /// One case of the table, driven to its end by the system's own sweeps
        /// and the tracker. Asserts the run ends exactly once, with at most
        /// one claim and one release, one `run ended`, and no pane of it left
        /// in fake-rex's world, with nothing from the owner but the cancel.
        async fn family_case(h: &Scratch, c: Case) {
            let Case { basic, when, made, fail_close, restart: re, share: sh } = c;
            let what = format!("{} cancel {when:?}, made {made:?}, close fails {fail_close}, restart {re:?}, share {sh:?}", if basic { "basic" } else { "embedded" });
            let host = if basic { Some("mini") } else { None };
            let knob = |v: &mut Value, k: &str, x: Value| match host {
                Some(hh) => v["hosts"][hh][k] = x,
                None => v[k] = x,
            };
            let held = when == When::During && made != Made::No;
            h.world.edit(|v| {
                for k in ["hold_reply", "open_reply", "fail_open", "fail_close", "open_delay"] {
                    knob(v, k, Value::Null);
                }
                match made {
                    Made::No => knob(v, "fail_open", json!(true)),
                    Made::Unknown => knob(v, "open_reply", json!("lost")),
                    Made::Yes => {}
                }
                if held {
                    knob(v, if basic { "hold_reply" } else { "open_delay" }, if basic { json!(true) } else { json!(0.6) });
                }
            });
            let legacy = crate::control::normalize::Legacy {
                app: "claude".into(),
                cwd: if basic { "/srv/app".into() } else { h.work.to_string_lossy().into() },
                prompt: Some(what.clone()),
                host: basic.then(|| "rex:mini".into()),
                ..Default::default()
            };
            let worker = h.shared.lock().runs.embedded();
            let spec = crate::control::normalize::legacy(&legacy, &crate::control::normalize::Ctx::here(worker)).unwrap();
            let plain = || Cancel { expected_revision: None, expected_attempt: None, pane: Pane::Close, reason: None, command: None };
            let (run, docket) = {
                // Accepted in one hold with what must come first: the cancel
                // (before the create), or the docket's hold (an embedded run
                // registered and not yet activated, A10).
                let mut core = h.shared.lock();
                let acc = dispatch::submit_in(&mut core, &Submitter::Owner, RequestId(cs::new_id()), spec, None, Origin::Start, PolicyInput::start(), &Default::default()).unwrap();
                match when {
                    When::Before => drop(dispatch::cancel_locked(&mut core, &Submitter::Owner, acc.run, plain()).unwrap()),
                    When::Bound if !basic => drop(core.append(&acc.docket, "set", &crate::hub::Who::Owner, None, json!({ "hold": "the table" })).unwrap()),
                    _ => {}
                }
                (acc.run, acc.docket)
            };
            // The run's panes in Rex's world: by the name it was given, or
            // by a block one of its bindings names, so a pane not renamed
            // yet (a new session's first, named after its program) counts.
            let mine = |h: &Scratch| {
                let blocks: Vec<String> = {
                    let core = h.shared.lock();
                    let mut st = core.store.conn().prepare("SELECT block FROM exec_bindings WHERE run_id = ?1 AND block IS NOT NULL").unwrap();
                    st.query_map([run.hex()], |r| r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
                };
                h.world
                    .blocks(host)
                    .into_iter()
                    .filter(|b| {
                        b["label"].as_str().is_some_and(|l| l == docket || l.starts_with(&format!("{docket}-")))
                            || b["block_id"].as_str().is_some_and(|id| blocks.iter().any(|x| x == id))
                    })
                    .collect::<Vec<_>>()
            };
            let binding = |h: &Scratch| cs::binding_of(h.shared.lock().store.conn(), AttemptRef { run, n: 1 }).unwrap();
            let failing = |h: &Scratch| {
                if fail_close {
                    h.world.edit(|v| knob(v, "fail_close", json!(1)));
                }
            };
            match when {
                When::Before => {}
                When::During if made == Made::No => {
                    // Rex refuses at once: the cancel finds it ending or ended.
                    let _ = dispatch::cancel(&h.shared, &Submitter::Owner, run, plain());
                }
                When::During => {
                    if basic {
                        h.until(&format!("{what}: Rex made its pane, its reply held"), || !mine(h).is_empty()).await;
                    } else {
                        h.until(&format!("{what}: its create under way"), || h.world.read()["opening"].as_u64().unwrap_or(0) > 0 || !mine(h).is_empty()).await;
                    }
                    failing(h);
                    let _ = dispatch::cancel(&h.shared, &Submitter::Owner, run, plain());
                }
                When::Bound => {
                    h.until(&format!("{what}: Registered"), || {
                        binding(h).is_some_and(|b| crate::control::admit::registered(h.shared.lock().store.conn(), AttemptRef { run, n: 1 }, b.binding_id).unwrap())
                    })
                    .await;
                    assert_ne!(attempt(h, run).phase, AttemptPhase::Running, "{what}: not running yet");
                    failing(h);
                    let _ = dispatch::cancel(&h.shared, &Submitter::Owner, run, plain());
                }
                When::Running => {
                    h.until(&format!("{what}: Running"), || attempt(h, run).phase == AttemptPhase::Running).await;
                    failing(h);
                    let _ = dispatch::cancel(&h.shared, &Submitter::Owner, run, plain());
                }
            }
            // Before the outcome: only while a create is in flight.
            let mut sharing = None;
            if held {
                if re == At::BeforeOutcome {
                    // The last boot's create dies with it: its reply is never
                    // heard (in process, it fails).
                    h.world.edit(|v| knob(v, "open_reply", json!("lost")));
                    restart(h).await;
                }
                if sh == At::BeforeOutcome {
                    sharing = Some(tokio::spawn(share(h.shared.clone(), docket.clone())));
                    tokio::task::yield_now().await;
                }
            }
            // The outcome comes: the reply let go, the docket's hold lifted.
            h.world.edit(|v| knob(v, "hold_reply", Value::Null));
            if when == When::Bound && !basic {
                let _ = h.shared.lock().append(&docket, "set", &crate::hub::Who::Owner, None, json!({ "hold": null }));
            }
            if held || when == When::During {
                h.until(&format!("{what}: the create's outcome"), || {
                    let a = attempt(h, run);
                    a.phase != AttemptPhase::Starting && (a.phase != AttemptPhase::Stopping || binding(h).is_none_or(|b| b.block.is_some()) || !basic)
                })
                .await;
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            }
            if re == At::AfterOutcome {
                restart(h).await;
            }
            if sh == At::AfterOutcome {
                sweep_once(h).await;
                share(h.shared.clone(), docket.clone()).await;
            }
            if let Some(t) = sharing {
                t.await.unwrap();
            }
            // Driven to its end: the sweeps close again what a cancel left
            // open (V13a), and the tracker ends a run whose pane is gone, for
            // its whole grace (here at once, `gone_for_good`), only once the
            // hub's mirror no longer shows it: a mirror that keeps showing a
            // pane Rex closed is a product failure, and the case fails.
            let now = std::time::Instant::now();
            let mut st = crate::control::liveness::Sweep::new(Default::default(), crate::control::liveness::embedded_pass(), now);
            for _ in 0..200 {
                let ended = attempt(h, run).phase == AttemptPhase::Ended;
                let panes = mine(h);
                if ended && panes.is_empty() {
                    break;
                }
                if !ended
                    && panes.is_empty()
                    && let Some(b) = binding(h).and_then(|b| b.block)
                    && !h.shared.lock().mirror.panes.contains_key(&b)
                {
                    crate::agents::gone_for_good(&mut h.shared.lock(), &b);
                }
                crate::control::liveness::sweep(&h.shared, &mut st, std::time::Instant::now()).await;
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            let core = h.shared.lock();
            let a = cs::attempt(core.store.conn(), AttemptRef { run, n: cs::run(core.store.conn(), run).unwrap().unwrap().current_n.unwrap() }).unwrap().unwrap();
            assert_eq!(a.phase, AttemptPhase::Ended, "{what}: it ends");
            // Nothing here resolves or marks lost: an attempt that needed the
            // owner (A33's Quarantined) never ends, and fails above.
            let e: Vec<_> = crate::control::admit::tests::entries(&core, &docket).into_iter().filter(|x| x.data["run"] == run.hex() || x.data["block"].is_string()).collect();
            let ended: Vec<_> = e.iter().filter(|x| x.data["event"] == "ended" && x.data["run"] == run.hex()).collect();
            assert_eq!(ended.len(), 1, "{what}: one run ended");
            assert!(e.iter().filter(|x| x.kind == "claim").count() <= 1, "{what}: one claim at most");
            assert!(e.iter().filter(|x| x.kind == "release").count() <= 1, "{what}: one release at most");
            drop(core);
            let left = mine(h);
            let seen: Vec<String> = left
                .iter()
                .map(|b| {
                    let id = b["block_id"].as_str().unwrap_or_default();
                    let core = h.shared.lock();
                    format!("{id}: mirror {:?}, tracked on {:?}", core.mirror.panes.get(id).map(|p| (&p.label, p.is_agent())), core.agents.by_block.get(id).map(|t| &t.docket))
                })
                .collect();
            assert!(left.is_empty(), "{what}: no pane of it left: {seen:?}");
        }

        /// The net for the cancel family (review m1-d1 r3), over the basic and
        /// the embedded paths. It crosses when the cancel comes (before the
        /// create, during it, once Bound or Registered, once Running), the
        /// create's outcome (made, not made, unknown), a close that fails once,
        /// a restart (none, before the outcome, after it), and a share of the
        /// docket (the same). Only crossings that exist are run: a cancel
        /// before the create has no outcome, and one after Registered or
        /// Running only `made`; a basic create has no Bound before Running;
        /// a create Rex refuses at once has no pane to fail closing and no
        /// outcome to come; "before the outcome" needs a create in flight.
        #[tokio::test]
        async fn r5_table_the_cancel_family_ends_once() {
            let _lock = crate::settings::ENV_LOCK.lock().await;
            let h = scratch("family").await;
            // One wheelhouse session on mini, with an id of its own, that a
            // pane of its own keeps from emptying: every basic create opens in
            // it (fake-rex would otherwise give each new one the same id).
            // The same on this Mac, for the embedded worker's panes.
            let keep = |sid: &str, block: &str| {
                json!([{ "session_id": sid, "label": "wheelhouse", "windows": [{ "window_id": format!("window:{block}"), "label": "keep",
                    "blocks": [{ "block_id": block, "label": "keep", "cwd": "/srv", "process": "zsh", "records": [] }] }] }])
            };
            h.world.edit(|v| {
                v["hosts"]["mini"]["sessions"] = keep("session:mini-wh", "block:mini-keep");
                v["sessions"] = keep("session:here-wh", "block:here-keep");
            });
            h.until("the hub knows both wheelhouse sessions", || {
                let core = h.shared.lock();
                ["session:mini-wh", "session:here-wh"].iter().all(|s| core.mirror.sessions.contains_key(*s))
            })
            .await;
            let mut cases = Vec::new();
            for basic in [true, false] {
                for when in [When::Before, When::During, When::Bound, When::Running] {
                    if when == When::Bound && basic {
                        continue;
                    }
                    let outcomes: &[Made] = if when == When::During { &[Made::Yes, Made::No, Made::Unknown] } else { &[Made::Yes] };
                    for &made in outcomes {
                        let closes: &[bool] = if when == When::Before || made == Made::No { &[false] } else { &[false, true] };
                        let ats: &[At] = if when == When::During && made != Made::No { &[At::Never, At::BeforeOutcome, At::AfterOutcome] } else { &[At::Never, At::AfterOutcome] };
                        for &fail_close in closes {
                            for &restart in ats {
                                for &share in ats {
                                    cases.push(Case { basic, when, made, fail_close, restart, share });
                                }
                            }
                        }
                    }
                }
            }
            assert_eq!(cases.len(), 112);
            for c in cases {
                family_case(&h, c).await;
            }
        }

        /// A basic run accepted and placed (A30) on a hub with no loop: its
        /// create is the test's to run.
        fn placed() -> (Shared, crate::control::accept::Accepted) {
            let mut core = crate::control::admit::tests::core();
            let mut spec = crate::control::admit::tests::spec_a();
            spec.placement = crate::execution::spec::Placement::Basic { host: "rex:mini".into() };
            let mut sub = crate::control::admit::tests::submission(spec, "d799ea38df6c4621924c0e6580551bf0");
            sub.policy.launch = None;
            let acc = crate::control::accept::submit_in(&mut core, &sub).unwrap();
            dispatch::place(&mut core, acc.run).unwrap();
            assert_eq!(cs::attempt(core.store.conn(), AttemptRef { run: acc.run, n: 1 }).unwrap().unwrap().phase, AttemptPhase::Starting, "A30");
            (Shared::new(core), acc)
        }

        /// The reviewer's case: the cancel, then Rex's definite NotCreated
        /// (A31ns): ended `canceled`, once, and the docket made for it
        /// dropped, the reason first.
        #[tokio::test]
        async fn canceled_then_not_created_ends_canceled() {
            let (shared, acc) = placed();
            let plan = basic_plan(&shared.lock(), AttemptRef { run: acc.run, n: 1 }).unwrap().unwrap();
            dispatch::cancel(&shared, &Submitter::Owner, acc.run, Cancel { expected_revision: None, expected_attempt: None, pane: Pane::Close, reason: None, command: None })
                .unwrap();
            settle_basic(&shared, &plan, Err(anyhow::anyhow!("Error: no Rex server is running at /tmp/rex.sock, and autostart is disabled")));
            let core = shared.lock();
            let a = cs::attempt(core.store.conn(), AttemptRef { run: acc.run, n: 1 }).unwrap().unwrap();
            assert_eq!((a.phase, a.outcome, a.end_reason), (AttemptPhase::Ended, Some(Outcome::Canceled), Some(ReasonCode::CanceledByOwner)));
            let e = crate::control::admit::tests::entries(&core, &acc.docket);
            assert_eq!(e.iter().filter(|x| x.data["event"] == "ended").count(), 1);
            assert!(e.iter().any(|x| x.kind == "note" && x.body.as_deref().is_some_and(|b| b.starts_with("Its agent didn't start"))));
            assert_eq!(core.store.state(&acc.docket).unwrap().unwrap().status, "dropped");
        }

        /// The reviewer's case: canceled between A30 and its plan: nothing is
        /// asked of Rex, and it ends through A31ns, once.
        #[tokio::test]
        async fn canceled_before_its_create_asks_rex_nothing() {
            let (shared, acc) = placed();
            dispatch::cancel(&shared, &Submitter::Owner, acc.run, Cancel { expected_revision: None, expected_attempt: None, pane: Pane::Close, reason: None, command: None })
                .unwrap();
            // No WH_REX: a runtime call here would fail loudly, and none is made.
            basic(shared.clone(), AttemptRef { run: acc.run, n: 1 }).await;
            let core = shared.lock();
            let a = cs::attempt(core.store.conn(), AttemptRef { run: acc.run, n: 1 }).unwrap().unwrap();
            assert_eq!((a.phase, a.outcome), (AttemptPhase::Ended, Some(Outcome::Canceled)));
            let ends = crate::control::admit::tests::entries(&core, &acc.docket).into_iter().filter(|e| e.data["event"] == "ended").count();
            assert_eq!(ends, 1);
            assert!(cs::binding_of(core.store.conn(), a.attempt_ref()).unwrap().is_none(), "no pane was made");
        }

        /// PROBE r3-C1: A31u, the owner's cancel (A20u: Unknown, desired =
        /// cancel), then the pane turns up and A31a adopts it (Running), and
        /// its one close after that commit fails (as a restart between the
        /// commit and the close would leave it). Does anything close it again?
        #[tokio::test]
        async fn probe_r3_a31a_after_a_cancel_whose_close_fails_is_never_closed_again() {
            let _lock = crate::settings::ENV_LOCK.lock().await;
            let h = scratch("p3c1").await;
            h.world.edit(|v| {
                v["hosts"]["mini"]["open_reply"] = json!("lost");
                v["hosts"]["mini"]["fail_view"] = json!(true);
            });
            let (run, _d) = submit(&h, "Reply lost, canceled, its close fails");
            h.until("A31u", || attempt(&h, run).phase == AttemptPhase::Unknown).await;
            let plain = || Cancel { expected_revision: None, expected_attempt: None, pane: Pane::Close, reason: None, command: None };
            dispatch::cancel(&h.shared, &Submitter::Owner, run, plain()).unwrap();
            assert_eq!(attempt(&h, run).phase, AttemptPhase::Unknown, "A20u");
            h.world.edit(|v| {
                v["hosts"]["mini"]["fail_close"] = json!(1);
                v["hosts"]["mini"]["fail_view"] = json!(false);
            });
            h.until("A31a", || attempt(&h, run).phase == AttemptPhase::Running).await;
            h.until("its one close failed", || h.world.read()["hosts"]["mini"]["fail_close"] == 0).await;
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            assert_eq!(h.world.blocks(Some("mini")).len(), 1, "the pane stays, its close failed");
            let mut st = crate::control::liveness::Sweep::new(Default::default(), crate::control::liveness::embedded_pass(), std::time::Instant::now());
            let s = crate::control::liveness::sweep(&h.shared, &mut st, std::time::Instant::now()).await;
            eprintln!("PROBE r3-C1: sweep closed {:?}", s.closed);
            let again = dispatch::cancel(&h.shared, &Submitter::Owner, run, plain()).map(|x| x.status);
            eprintln!("PROBE r3-C1: a second cancel: {again:?}");
            let keep = dispatch::cancel(&h.shared, &Submitter::Owner, run, Cancel { pane: Pane::Keep, ..plain() }).map(|x| x.status);
            eprintln!("PROBE r3-C1: a cancel with keep_pane: {keep:?}");
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            let a = attempt(&h, run);
            let desired = cs::run(h.shared.lock().store.conn(), run).unwrap().unwrap().desired;
            eprintln!("PROBE r3-C1: attempt {:?}, desired {:?}, panes on mini {}", a.phase, desired, h.world.blocks(Some("mini")).len());
            assert!(h.world.blocks(Some("mini")).is_empty(), "PROBE r3-C1: the canceled run's agent keeps running, and nothing closes it again");
        }

        /// PROBE r3-C2: a basic start's outcome is unknown (A31u) and Rex in
        /// fact made nothing; the owner, after the 502, looks, finds no pane,
        /// and cancels it (A20u: Unknown, desired = cancel). They start again
        /// on the same docket and host. The new pane gets the same name (no
        /// pane shows it), and Rex shows it before its reply. Is the new
        /// run's agent left alone?
        #[tokio::test]
        async fn probe_r3_a_canceled_unknown_run_adopts_and_closes_the_next_runs_pane() {
            let _lock = crate::settings::ENV_LOCK.lock().await;
            let h = scratch("p3c2").await;
            h.world.edit(|v| {
                v["hosts"]["mini"]["open_reply"] = json!("lost");
                v["hosts"]["mini"]["fail_view"] = json!(true);
            });
            let (run1, d) = submit(&h, "First try");
            h.until("A31u", || attempt(&h, run1).phase == AttemptPhase::Unknown).await;
            // Rex made nothing after all (here: its pane taken out of the world unseen).
            h.world.edit(|v| {
                v["hosts"]["mini"]["sessions"] = json!([]);
                v["hosts"]["mini"]["open_reply"] = serde_json::Value::Null;
                v["hosts"]["mini"]["fail_view"] = json!(false);
            });
            dispatch::cancel(&h.shared, &Submitter::Owner, run1, Cancel { expected_revision: None, expected_attempt: None, pane: Pane::Close, reason: None, command: None })
                .unwrap();
            assert_eq!(attempt(&h, run1).phase, AttemptPhase::Unknown, "A20u");
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            // The second start, on the same docket and host; its reply held, so Rex shows its pane first.
            h.world.edit(|v| v["hosts"]["mini"]["hold_reply"] = json!(true));
            let b = crate::control::normalize::Legacy {
                app: "claude".into(),
                cwd: "/srv/app".into(),
                prompt: Some("Second try".into()),
                host: Some("rex:mini".into()),
                docket: Some(d.clone()),
                ..Default::default()
            };
            let worker = h.shared.lock().runs.embedded();
            let spec = crate::control::normalize::legacy(&b, &crate::control::normalize::Ctx::here(worker)).unwrap();
            let acc2 = dispatch::submit_spec(&h.shared, &Submitter::Owner, RequestId(cs::new_id()), spec, None, Origin::Start, PolicyInput::start(), &Default::default()).unwrap();
            let block2 = held_pane(&h).await;
            let label2 = h.world.blocks(Some("mini"))[0]["label"].as_str().unwrap_or_default().to_string();
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
            let first = attempt(&h, run1);
            eprintln!("PROBE r3-C2: run 2's pane {block2} named {label2:?}; run 1 is {:?}; panes on mini {}", first.phase, h.world.blocks(Some("mini")).len());
            h.world.edit(|v| v["hosts"]["mini"]["hold_reply"] = json!(false));
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
            let second = attempt(&h, acc2.run);
            eprintln!("PROBE r3-C2: after run 2's reply: run 1 {:?}, run 2 {:?}, panes on mini {}", attempt(&h, run1).phase, second.phase, h.world.blocks(Some("mini")).len());
            assert_eq!(h.world.blocks(Some("mini")).len(), 1, "PROBE r3-C2: run 2's new agent was closed as run 1's (canceled) pane");
        }

        /// The owner's command, through the hub's router.
        async fn owner_command(h: &Scratch, run: RunId, body: Value) -> (u16, Value) {
            use tower::ServiceExt;
            let req = axum::http::Request::builder()
                .method("POST")
                .uri(format!("/api/v1/runs/{}/commands", run.hex()))
                .header("host", "127.0.0.1:7500")
                .header("x-wheelhouse", "1")
                .header("content-type", "application/json");
            let res = crate::server::router(h.shared.clone()).oneshot(req.body(axum::body::Body::from(body.to_string())).unwrap()).await.unwrap();
            let status = res.status().as_u16();
            let v: Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 1 << 22).await.unwrap()).unwrap_or(Value::Null);
            (status, v)
        }

        /// R5-2 (review m1-f r2): a join run canceled while Rex refuses its
        /// close, quarantined from Stopping (A33). `wh join` from its pane,
        /// still there, was let through as a join run's (B3), but A19t has
        /// no row from Quarantined, so the new run's binding hit the unique
        /// index on the pane (`UNIQUE constraint failed`). It's refused
        /// `binding_managed` now, saying what to do, and nothing changes.
        /// The index stays: it keeps V13a's sweep off a pane that joined
        /// elsewhere.
        #[tokio::test]
        async fn r5_2_a_join_from_a_quarantined_join_runs_pane_is_binding_managed() {
            let _lock = crate::settings::ENV_LOCK.lock().await;
            let h = scratch("p5a1").await;
            let block = "block:att-p5".to_string();
            let at = crate::time::now();
            h.world.edit(|v| {
                let pane =
                    json!({ "block_id": block, "label": "att-p5", "cwd": "/srv", "process": "claude", "records": [{ "state": "idle", "app": "claude-code", "updated_at": at }] });
                v["sessions"] =
                    json!([{ "session_id": "session:here-p5", "label": "wheelhouse", "windows": [{ "window_id": "window:att-p5", "label": "att", "blocks": [pane] }] }]);
            });
            h.until("the tracker follows it", || h.shared.lock().agents.by_block.contains_key(&block)).await;
            let d1 = h.shared.lock().open(&crate::hub::Who::Owner, "Joined first", json!({ "protocol": "none" })).unwrap();
            crate::agents::join(&mut h.shared.lock(), &block, &d1, None).unwrap();
            let run1 = cs::runs_on(h.shared.lock().store.conn(), &d1).unwrap()[0].run_id;
            assert_eq!(attempt(&h, run1).phase, AttemptPhase::Running);
            // Rex refuses closes for a while: the cancel's and the sweeps'.
            h.world.edit(|v| v["fail_close"] = json!(100_000));
            cancel(&h, run1);
            let a = attempt(&h, run1);
            let due =
                crate::control::liveness::Due { attempt: a.attempt_ref(), kind: a.kind, phase: a.phase, revision: a.revision, act: crate::control::liveness::Act::Quarantine };
            assert!(crate::control::liveness::quarantine(&mut h.shared.lock(), &due).unwrap(), "A33 from Stopping");
            assert_eq!(attempt(&h, run1).phase, AttemptPhase::Quarantined);
            assert!(h.world.blocks(None).iter().any(|b| b["block_id"] == block.as_str()), "the pane stays: Rex refused its close");
            let d2 = h.shared.lock().open(&crate::hub::Who::Owner, "Joined second", json!({ "protocol": "none" })).unwrap();
            let j = crate::agents::join(&mut h.shared.lock(), &block, &d2, None);
            let e = j.expect_err("a quarantined join run's pane doesn't join elsewhere");
            let m = e.downcast_ref::<crate::control::agent_tx::Managed>().unwrap_or_else(|| panic!("binding_managed, not: {e:#}"));
            let alias = cs::run(h.shared.lock().store.conn(), run1).unwrap().unwrap().alias();
            assert_eq!(m.0, format!("this pane is {alias}'s, quarantined: resolve it or mark it lost first"));
            let core = h.shared.lock();
            assert_eq!(cs::attempt(core.store.conn(), AttemptRef { run: run1, n: 1 }).unwrap().unwrap().phase, AttemptPhase::Quarantined, "nothing moved");
            assert!(cs::runs_on(core.store.conn(), &d2).unwrap().is_empty(), "no run on {d2}");
            assert!(core.store.state(&d2).unwrap().unwrap().agents_on().next().is_none(), "no agent on {d2}");
            assert_eq!(core.agents.by_block.get(&block).map(|t| t.docket.clone()), Some(d1.clone()), "still followed on {d1}");
        }

        /// R5-3 (review m1-f r2): V13a's sweep read what to close again under
        /// the hub lock, then closed each pane after, without it. A pane
        /// whose binding moved meanwhile was closed all the same: here, two
        /// canceled join runs whose closes Rex refused; while the sweep
        /// closes the first (Rex slow), the second's pane joins another
        /// docket, which ends its run (B3) and binds it to the new one. The
        /// sweep then closed the new run's pane. Each close is checked again
        /// under the lock now, just before it's made.
        #[tokio::test]
        async fn r5_3_the_sweep_closes_no_pane_whose_binding_moved_since_it_read() {
            let _lock = crate::settings::ENV_LOCK.lock().await;
            let h = scratch("p5s3").await;
            let at = crate::time::now();
            let pane = |b: &str| json!({ "block_id": b, "label": b.trim_start_matches("block:"), "cwd": "/srv", "process": "claude", "records": [{ "state": "idle", "app": "claude-code", "updated_at": at }] });
            h.world.edit(|v| {
                v["sessions"] = json!([{ "session_id": "session:here-s3", "label": "wheelhouse", "windows": [{ "window_id": "window:s3", "label": "s3", "blocks": [pane("block:s3-a"), pane("block:s3-b")] }] }]);
            });
            h.until("the tracker follows both", || ["block:s3-a", "block:s3-b"].iter().all(|b| h.shared.lock().agents.by_block.contains_key(*b))).await;
            // Rex refuses the cancels' closes: both runs stay Stopping, on their panes.
            h.world.edit(|v| v["fail_close"] = json!(2));
            let mut runs = Vec::new();
            for b in ["block:s3-a", "block:s3-b"] {
                let d = h.shared.lock().open(&crate::hub::Who::Owner, b, json!({ "protocol": "none" })).unwrap();
                crate::agents::join(&mut h.shared.lock(), b, &d, None).unwrap();
                let run = cs::runs_on(h.shared.lock().store.conn(), &d).unwrap()[0].run_id;
                cancel(&h, run);
                runs.push((run, b));
            }
            h.until("both closes were refused", || h.world.read()["fail_close"] == json!(0)).await;
            for (run, _) in &runs {
                assert_eq!(attempt(&h, *run).phase, AttemptPhase::Stopping);
            }
            // The sweep closes them again in its order (by run): the first slowly.
            runs.sort_by_key(|(r, _)| r.hex());
            let (first, second) = (runs[0].1, runs[1].1);
            h.world.edit(|v| v["close_delay"] = json!(1));
            let shared = h.shared.clone();
            let sweep = tokio::spawn(async move {
                let now = std::time::Instant::now();
                let mut st = crate::control::liveness::Sweep::new(Default::default(), crate::control::liveness::embedded_pass(), now);
                crate::control::liveness::sweep(&shared, &mut st, now).await
            });
            h.until("the sweep's first close is under way", || h.world.read()["closing"].as_u64().unwrap_or(0) >= 1).await;
            // Meanwhile the second pane joins another docket: its run ends (B3).
            let d3 = h.shared.lock().open(&crate::hub::Who::Owner, "Joined meanwhile", json!({ "protocol": "none" })).unwrap();
            crate::agents::join(&mut h.shared.lock(), second, &d3, None).unwrap();
            let run3 = cs::runs_on(h.shared.lock().store.conn(), &d3).unwrap()[0].run_id;
            assert_eq!(attempt(&h, run3).phase, AttemptPhase::Running);
            sweep.await.unwrap();
            let here = |b: &str| h.world.blocks(None).iter().any(|x| x["block_id"] == b);
            assert!(!here(first), "the first canceled pane closed again");
            assert!(here(second), "the sweep closed {second}, which {d3}'s run holds now");
            assert_eq!(attempt(&h, run3).phase, AttemptPhase::Running, "{d3}'s run runs on");
        }

        /// A canceled basic run whose create's reply is held, then lost
        /// (A31us), marked lost by its owner (A28: held, a binding with a
        /// name and no pane). The pane is out of mini's list until the test
        /// puts it back. Returns the run, its docket, the pane and its
        /// session as Rex had them.
        async fn canceled_and_marked_lost(h: &Scratch, prompt: &str) -> (RunId, String, String, Value) {
            h.world.edit(|v| v["hosts"]["mini"]["hold_reply"] = json!(true));
            let (run, d) = submit(h, prompt);
            let block = held_pane(h).await;
            let saved = h.world.read()["hosts"]["mini"]["sessions"].clone();
            cancel(h, run);
            h.world.edit(|v| {
                v["hosts"]["mini"]["sessions"] = json!([]);
                v["hosts"]["mini"]["hold_reply"] = json!(false);
                v["hosts"]["mini"]["open_reply"] = json!("lost");
            });
            h.until("A31us: Unknown", || attempt(h, run).phase == AttemptPhase::Unknown).await;
            let rev = cs::run(h.shared.lock().store.conn(), run).unwrap().unwrap().revision;
            let (st, v) = owner_command(h, run, json!({ "command_id": cs::new_id().hex(), "action": "mark_lost", "expected_revision": rev, "reason": "gone" })).await;
            assert_eq!(st, 200, "{v}");
            h.world.edit(|v| v["hosts"]["mini"]["open_reply"] = Value::Null);
            let a = attempt(h, run);
            assert!(a.phase == AttemptPhase::Ended && a.held, "A28, held: {a:?}");
            (run, d, block, saved)
        }

        /// The marked-lost attempt's pane turns up now, by its own name.
        fn turns_up(h: &Scratch, saved: &Value) {
            h.world.edit(|v| {
                let mut old = saved.as_array().cloned().unwrap_or_default();
                for s in old.iter_mut() {
                    s["session_id"] = json!("session:old-1");
                }
                v["hosts"]["mini"]["sessions"].as_array_mut().unwrap().extend(old);
            });
        }

        /// R5-1 (review m1-f r2): a canceled basic run marked lost (A28),
        /// then retried. Its first attempt's pane turns up after the retry,
        /// by its own name. The close by that name was decided by the run's
        /// current attempt and `desired`, which the retry changed, so the
        /// canceled agent ran on beside the retry's. Decided per attempt
        /// now: the old pane closes, and the retry's is untouched.
        #[tokio::test]
        async fn r5_1_a_retry_after_a_canceled_mark_lost_closes_only_the_old_pane() {
            let _lock = crate::settings::ENV_LOCK.lock().await;
            let h = scratch("p5r1").await;
            let (run, d, block1, saved) = canceled_and_marked_lost(&h, "Lost, then retried").await;
            let rev = cs::run(h.shared.lock().store.conn(), run).unwrap().unwrap().revision;
            let (st, v) = owner_command(&h, run, json!({ "command_id": cs::new_id().hex(), "action": "retry", "expected_revision": rev })).await;
            assert_eq!(st, 200, "{v}");
            let second = AttemptRef { run, n: 2 };
            h.until("the retry's attempt runs", || cs::attempt(h.shared.lock().store.conn(), second).unwrap().is_some_and(|a| a.phase == AttemptPhase::Running)).await;
            let block2 = cs::binding_of(h.shared.lock().store.conn(), second).unwrap().and_then(|b| b.block).expect("the retry's pane");
            turns_up(&h, &saved);
            h.until("the mirror shows attempt 1's pane", || h.shared.lock().mirror.panes.contains_key(&block1)).await;
            sweep_once(&h).await;
            let here = |b: &str| h.world.blocks(Some("mini")).iter().any(|x| x["block_id"] == b);
            h.until("attempt 1's canceled agent is closed", || !here(&block1)).await;
            assert!(here(&block2), "the retry's pane is untouched");
            assert_eq!(cs::attempt(h.shared.lock().store.conn(), second).unwrap().unwrap().phase, AttemptPhase::Running, "the retry runs on");
            let core = h.shared.lock();
            assert!(core.agents.by_block.get(&block1).is_none_or(|t| t.docket != d), "never put on {d}");
            let claims = crate::control::admit::tests::entries(&core, &d).into_iter().filter(|e| e.kind == "claim" && e.data["agent"]["block"] == block1.as_str()).count();
            assert_eq!(claims, 0, "nothing on {d}'s record for the old pane");
        }

        /// M1-D1's open item (review m1-f r2): a canceled run marked lost
        /// (A28) is held, keeping its slot until its pane is shown gone. Its
        /// pane, found by its name and closed, had no block on its binding,
        /// and the tracker didn't follow it, so nothing let go of the slot.
        /// The binding gains the pane as it closes, and the tracker's
        /// absence proof lets go of the slot once it's gone.
        #[tokio::test]
        async fn r5_a_lost_runs_pane_found_by_name_lets_go_of_its_slot_once_gone() {
            let _lock = crate::settings::ENV_LOCK.lock().await;
            let h = scratch("p5h1").await;
            let (run, _d, block1, saved) = canceled_and_marked_lost(&h, "Lost, then found").await;
            let me = AttemptRef { run, n: 1 };
            // A basic attempt's slot on its host is its being held (V8).
            let charged = |h: &Scratch| cs::attempt(h.shared.lock().store.conn(), me).unwrap().unwrap().held;
            turns_up(&h, &saved);
            h.until("its pane closes", || h.world.blocks(Some("mini")).iter().all(|b| b["block_id"] != block1.as_str())).await;
            let block: Option<String> = h.shared.lock().store.conn().query_row("SELECT block FROM exec_bindings WHERE run_id = ?1 AND n = 1", [run.hex()], |r| r.get(0)).unwrap();
            assert_eq!(block, Some(block1.clone()), "its binding (released at A28) has the pane");
            assert!(charged(&h), "held until the absence is proved");
            h.until("the mirror shows it gone", || h.shared.lock().mirror.seen(&block1) == crate::mirror::Seen::Gone).await;
            {
                let mut core = h.shared.lock();
                crate::agents::tick(&mut core);
                crate::agents::pass(crate::agents::GRACE);
                crate::agents::tick(&mut core);
            }
            assert!(!charged(&h), "its slot is let go of");
        }
    }

    // ==== Review m1-d1 r1, D1-5 and D1-7: the route's answer

    mod answers {
        use super::*;
        use crate::control::dispatch::{self, Bound, Cancel, Pane, Submitter};
        use crate::execution::ids::RequestId;

        /// D1-5: a pane bound a moment ago, whose run a cancel ended before
        /// the answer was built, isn't answered as a running pane: the
        /// answer reads the run again under its own lock.
        #[test]
        fn a_cancel_before_the_answer_isnt_a_running_pane() {
            let mut core = crate::control::admit::tests::core();
            let (acc, _, _) = crate::control::admit::tests::running(&mut core, "d799ea38df6c4621924c0e6580551bf0", "block:91");
            let bound = dispatch::bound_now(core.store.conn(), acc.run).unwrap().unwrap();
            assert!(matches!(bound, Bound::Running { .. }));
            let shared = Shared::new(core);
            dispatch::cancel(&shared, &Submitter::Owner, acc.run, Cancel { expected_revision: None, expected_attempt: None, pane: Pane::Keep, reason: None, command: None })
                .unwrap();
            let mut core = shared.lock();
            let e = answer(&mut core, &acc, RequestId(crate::control::store::new_id()), &Host::Local, "claude", START_WAIT, bound).unwrap_err();
            assert_eq!((e.status, e.body["code"].as_str()), (400, Some("canceled_by_owner")), "{}", e.body);
        }

        /// hosts-e2e's late reply: a basic create whose outcome was unknown
        /// (A31u) is answered 502 as M0 answered it, even when its pane was
        /// already followed and joined in the same hold (A31a, M1-D2's).
        #[test]
        fn an_unknown_create_whose_pane_joined_is_still_502() {
            let mut core = crate::control::admit::tests::core();
            let (acc, _, _) = crate::control::admit::tests::running(&mut core, "d799ea38df6c4621924c0e6580551bf0", "block:91");
            let bound = dispatch::bound_now(core.store.conn(), acc.run).unwrap().unwrap();
            core.runs.set_uncertain(acc.run);
            core.runs.set_why(acc.run, "rex new: the reply was lost".into());
            let e = answer(&mut core, &acc, RequestId(crate::control::store::new_id()), &Host::Local, "claude", START_WAIT, bound).unwrap_err();
            assert_eq!((e.status, e.body["code"].as_str()), (502, Some("outcome_unknown")), "{}", e.body);
            assert!(e.body["error"].as_str().unwrap().contains("stays open: its agent may have started"), "{}", e.body);
            assert!(!core.runs.take_uncertain(acc.run), "said once");
        }

        /// D1-7: a start still waiting when the time's up says why, when a
        /// reason is known (a basic create whose pane didn't go on the record).
        #[test]
        fn a_waiting_answer_says_why() {
            let mut core = crate::control::admit::tests::core();
            let acc =
                crate::control::accept::submit_in(&mut core, &crate::control::admit::tests::submission(crate::control::admit::tests::spec_a(), "d799ea38df6c4621924c0e6580551bf0"))
                    .unwrap();
            core.runs.set_why(acc.run, "D-1's agent started in wheelhouse/D-1 on rex:mini, but it isn't on D-1".into());
            let e = answer(
                &mut core,
                &acc,
                RequestId(crate::control::store::new_id()),
                &Host::Local,
                "claude",
                START_WAIT,
                Bound::Waiting { status: crate::execution::state::RunStatus::Starting, queue: None },
            )
            .unwrap_err();
            assert_eq!(e.status, 502);
            assert!(e.body["error"].as_str().unwrap().contains("but it isn't on D-1"), "{}", e.body);
        }
    }
}
