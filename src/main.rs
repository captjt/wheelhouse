//! Wheelhouse: every piece of agent work as a docket, on a record you can
//! check. `wh serve` runs the hub; everything else talks to it.

// A lock taken in an `if let` or `match` scrutinee is held to the end of
// the block; locking again inside hangs the hub. Bind the result first.
#![warn(clippy::significant_drop_in_scrutinee)]

macro_rules! say {
    ($($t:tt)*) => { eprintln!("{} {}", crate::time::now(), format!($($t)*)) };
}

mod agents;
mod app;
mod approve;
mod artifacts;
mod bench;
mod brief;
mod build;
mod checks;
mod client;
mod complete;
// Fleet v2's control plane: the store's run tables and
// their transactions. The dispatcher and the owner API call it.
#[allow(dead_code)]
mod control;
mod decisions;
mod diffs;
mod doctor;
mod evidence;
mod fault;
// Fleet v2's execution contracts. Not all of them are used yet.
#[allow(dead_code)]
mod execution;

mod calls;
// One injectable clock for every timer Fleet v2 reads. The dispatcher and
// the links read it.
#[allow(dead_code)]
mod clock;
mod comments;
mod compose;
mod crypto;
mod hooks;
mod hosts;
mod hub;
mod identity;
mod images;
mod linear;
mod listing;
mod memory;
mod memory_cli;
mod memory_find;
mod memory_view;
mod messages;
mod mirror;
mod notify;
mod paths;
mod peer;
mod picker;
mod power;
mod preview;
mod pricing;
mod push;
mod recap;
mod record;
mod review;
mod runs_cli;
mod runtime;
// Fleet v2's placement: pure, the dispatcher's.
mod scheduler;
mod server;
mod service;
mod settings;
mod settings_cli;
mod setup;
mod start;
mod store;
mod store_cli;
mod subagents;
mod tailnet;
mod team;
mod time;
mod traffic;
mod usage;
mod views;
mod watch;
// Fleet v2's worker. Most of it waits for the
// embedded control link to drive it.
#[allow(dead_code)]
mod worker;
#[allow(dead_code)]
mod yard;

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, Parser, Subcommand};
use serde_json::{Value, json};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "wh", version, about = "Wheelhouse: every piece of agent work as a docket, on a record you can check")]
struct Cli {
    /// Talk directly to this Mac's local Unix socket instead of routing to a remote control plane.
    #[arg(long, global = true)]
    local: bool,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the hub: follow Rex, keep the record, serve the app.
    /// --workspace runs a workspace hub instead (docs/teams.md).
    Serve {
        #[arg(long)]
        workspace: bool,
    },
    /// Open dockets, newest first (all of them with --all).
    Ls {
        #[arg(long)]
        all: bool,
    },
    /// One docket's record.
    Show {
        #[arg(add = complete::dockets())]
        docket: String,
    },
    /// Open a docket by hand, or from a Linear issue (--linear ENG-142);
    /// --team opens it on your workspace, shared.
    New {
        title: Option<String>,
        #[arg(long)]
        linear: Option<String>,
        #[arg(long, conflicts_with = "linear")]
        team: bool,
    },
    /// What Wheelhouse remembers about this repo that fits WORDS, or one
    /// memory whole (--id). --all: also those waiting for a person (proposed, quarantined).
    Recall {
        words: Vec<String>,
        #[arg(long)]
        id: Option<String>,
        /// owner/name; by default the repo you're in.
        #[arg(long)]
        repo: Option<String>,
        #[arg(long, default_value_t = 5)]
        limit: usize,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Keep a memory for this repo: a convention, gotcha, decision or
    /// preference later work should know. From an agent, it's handed out at
    /// once, labelled as an agent's note; a change to one you accepted, or
    /// one written after untrusted input (--taint), waits for you.
    Remember {
        /// The memory, or - to read it from stdin.
        text: String,
        /// A few words naming it (default: its first line).
        #[arg(long)]
        subject: Option<String>,
        /// One line on it, for lists (default: its first line).
        #[arg(long)]
        summary: Option<String>,
        /// convention, gotcha, decision, preference or reference.
        #[arg(long = "type")]
        typ: Option<String>,
        /// Where it comes from: file@sha, a PR, a Linear issue, D-12#4.
        #[arg(long = "cite")]
        cites: Vec<String>,
        /// Untrusted input you read before writing it (a PR comment, a page).
        #[arg(long)]
        taint: Vec<String>,
        /// The memory this one replaces (its id).
        #[arg(long)]
        replaces: Option<String>,
        /// Other words for it: how someone who hasn't read it would ask
        /// (symptoms, synonyms). Searched, never handed out.
        #[arg(long)]
        aka: Option<String>,
        #[arg(long)]
        repo: Option<String>,
    },
    /// Forget a memory: it's no longer handed out, and stays on the record.
    Forget {
        id: String,
        #[arg(long)]
        why: Option<String>,
    },
    /// Memory: list a repo's, accept an agent's, import a Claude Code memory
    /// folder, or see what the hub has handed agents.
    Memory {
        #[command(subcommand)]
        cmd: MemoryCmd,
    },
    /// Teams: your workspace, its members and shared dockets (docs/teams.md).
    /// Alone, how it is: connected, members, shared dockets, the outbox.
    Team {
        #[command(subcommand)]
        cmd: Option<TeamCmd>,
    },
    /// Link a Linear issue to a docket.
    Link {
        #[arg(add = complete::dockets())]
        docket: String,
        issue: String,
    },
    /// A docket's intent: print it, or set it (TEXT, or - for stdin).
    Intent {
        #[arg(add = complete::dockets())]
        docket: String,
        text: Option<String>,
    },
    /// What an agent reads to work on a docket (its own, from its pane).
    Brief {
        #[arg(add = complete::dockets())]
        docket: Option<String>,
    },
    /// Message an agent's pane, or you (`--to me`), with options as buttons.
    Send {
        #[arg(long, add = complete::addresses())]
        to: String,
        #[arg(long)]
        subject: Option<String>,
        #[arg(long = "option")]
        options: Vec<String>,
        /// The message, or - for stdin.
        text: Option<String>,
    },
    /// Answer message N: words, an option (--choice), or both.
    Reply {
        #[arg(add = complete::messages())]
        n: i64,
        #[arg(long, add = complete::choices())]
        choice: Option<String>,
        text: Option<String>,
    },
    /// Messages to this pane (or to you, from a shell) not read yet.
    Inbox {
        #[arg(long)]
        json: bool,
    },
    /// Read message N.
    Read {
        #[arg(add = complete::messages())]
        n: i64,
        #[arg(long)]
        json: bool,
    },
    /// Wait for a message to this pane (or a reply in --thread N).
    Wait {
        #[arg(long)]
        thread: Option<i64>,
        #[arg(long, default_value_t = 300)]
        timeout: u64,
        #[arg(long)]
        json: bool,
    },
    /// Name this pane, so others can message it by that name.
    Name { name: String },
    /// This pane's address and docket.
    Whoami,
    /// Put the agent in this pane on a docket, beside the agents already on
    /// it. It leaves the docket it was on.
    Join {
        #[arg(add = complete::dockets())]
        docket: String,
        /// What it's there for, shown beside it: reviewer, tests, docs.
        #[arg(long)]
        role: Option<String>,
    },
    /// Take this pane off its docket. The agents still on it keep it; this
    /// pane gets a docket of its own.
    Leave {
        #[arg(long)]
        reason: Option<String>,
    },
    /// Start Claude Code, Codex, Antigravity or Pi on a new docket, in a
    /// folder, with a prompt; --docket D-12 works on that docket instead.
    Start {
        #[arg(long)]
        codex: bool,
        #[arg(long, conflicts_with = "codex")]
        agy: bool,
        #[arg(long, conflicts_with_all = ["codex", "agy"])]
        pi: bool,
        #[arg(long)]
        docket: Option<String>,
        #[arg(short = 'C', long, default_value = ".", value_hint = clap::ValueHint::DirPath)]
        dir: String,
        #[arg(long)]
        title: Option<String>,
        /// Where: `local` (this Mac) or `rex:<host>`, as
        /// GET /api/hosts lists them. On another host, -C is a folder there.
        #[arg(long)]
        host: Option<String>,
        prompt: Option<String>,
    },
    /// Runs: an agent's work on a docket, and each try of it.
    /// start, ls, show, why, follow, cancel, retry, resolve, mark-lost.
    Run {
        #[command(subcommand)]
        cmd: runs_cli::RunCmd,
    },
    /// The workers runs go to: ls, show, invite, grant, config, drain, undrain, revoke.
    Workers {
        #[command(subcommand)]
        cmd: runs_cli::WorkersCmd,
    },
    /// Host pools, the groups of workers a run can name: ls, show, set, rm.
    Pools {
        #[command(subcommand)]
        cmd: runs_cli::PoolsCmd,
    },
    /// Sandbox providers: ls, show, grant, drain, undrain, revoke.
    Providers {
        #[command(subcommand)]
        cmd: runs_cli::ProvidersCmd,
    },
    /// This Mac's worker, as another control plane's: serve, enroll, status, rotate, leave.
    Worker {
        #[command(subcommand)]
        cmd: runs_cli::WorkerCmd,
    },
    /// Kubernetes / Yard sandbox provider connector (`wh yard serve`).
    Yard {
        #[command(subcommand)]
        cmd: yard::YardCmd,
    },
    /// Cryptographic owner client tokens (`wh auth token create|ls|revoke`).
    Auth {
        #[command(subcommand)]
        cmd: runs_cli::AuthCmd,
    },
    /// The hub's store, with the hub stopped: restore a backup, or rotate
    /// after restoring the whole state folder.
    Store {
        #[command(subcommand)]
        cmd: store_cli::StoreCmd,
    },
    /// Outward GitHub effects: ls, show,
    /// authorize, deny, retry, resolve, lookup.
    Effect {
        #[command(subcommand)]
        cmd: runs_cli::EffectCmd,
    },
    /// Writable workspace lineages: show,
    /// preview, move, restore.
    Lineage {
        #[command(subcommand)]
        cmd: runs_cli::LineageCmd,
    },
    /// Show the user an app this pane serves on PORT, on the tailnet, with a
    /// question and answers as buttons. --stop takes it (or all yours) down.
    Share {
        port: Option<u16>,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        ask: Option<String>,
        #[arg(long = "option")]
        options: Vec<String>,
        #[arg(long)]
        stop: bool,
    },
    /// Reviews: status, on, off, pause, resume, check,
    /// post-mode ask|auto|config, pickup, preview, post, dismiss, retry.
    /// A PR is OWNER/NAME N (or OWNER/NAME#N).
    Review {
        #[arg(add = complete::words(complete::REVIEW))]
        action: Option<String>,
        #[arg(add = complete::review_args())]
        args: Vec<String>,
        /// With `on`: even though rex-reviewer still runs.
        #[arg(long)]
        force: bool,
        #[arg(long)]
        json: bool,
    },
    /// Move over from another tool, once: `wh import rex-reviewer` brings its
    /// config, guides and ledger into Wheelhouse.
    Import {
        #[arg(add = complete::words(complete::IMPORT))]
        from: String,
        #[arg(long)]
        force: bool,
    },
    /// Build: `start D-12|owner/name#45|ENG-142 [--repo owner/name]`,
    /// `discard D-12`, `pause`, `resume`, or the list.
    Build {
        #[arg(add = complete::words(complete::BUILD))]
        action: Option<String>,
        #[arg(add = complete::build_args())]
        args: Vec<String>,
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// What happened: today, this week (the default), or 30 days; as Markdown.
    Recap {
        #[arg(add = complete::words(complete::RECAP))]
        period: Option<String>,
    },
    /// Inspect, change, edit, and restore settings through the hub.
    Settings {
        #[command(subcommand)]
        cmd: settings_cli::SettingsCmd,
    },
    /// The agents' skill for Wheelhouse: show, install, or remove.
    Skill {
        #[arg(add = complete::words(complete::SKILL))]
        action: Option<String>,
    },
    /// Store a Linear API key in the Keychain.
    SetupLinear,
    /// Add a note to a docket. From an agent's pane, the note is the agent's.
    Note {
        #[arg(add = complete::dockets())]
        docket: String,
        text: String,
    },
    /// A call's transcript, kept on the docket it was about (--docket D-12),
    /// or on a docket of its own: the Listener proposes what it settled (the
    /// intent revised, decisions, work and questions for its agents), to
    /// apply or ignore in the apps. FILE, or - for standard input; --again
    /// D-12 reads that docket's latest call again
    Call {
        #[arg(value_hint = clap::ValueHint::FilePath)]
        file: Option<String>,
        /// The docket the call was about.
        #[arg(long, add = complete::dockets())]
        docket: Option<String>,
        /// What the call was. Defaults to "Call" and the day.
        #[arg(long)]
        title: Option<String>,
        /// Read this call again.
        #[arg(long, add = complete::dockets(), conflicts_with = "file")]
        again: Option<String>,
    },
    /// Keep a file (a report, a page, an image) or a link (a Claude artifact)
    /// with a docket: the record pins a file by its hash. From an agent's
    /// pane, its own docket.
    Attach {
        /// A file, or an https:// link.
        #[arg(value_hint = clap::ValueHint::FilePath)]
        what: String,
        /// What it is, for people. Defaults to the file's name.
        #[arg(long)]
        title: Option<String>,
        #[arg(long, add = complete::dockets())]
        docket: Option<String>,
        /// A screenshot of what you built, to compare with the image #N
        /// on the docket (`wh images` lists them).
        #[arg(long, value_name = "N")]
        against: Option<String>,
    },
    /// A docket's images: what you were shown it should look like, and
    /// screenshots, each written out as a file you can open.
    Images {
        #[arg(add = complete::dockets())]
        docket: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Rename a docket, or set its status (todo, in_progress, done, dropped).
    /// A docket with acceptance items closes on evidence (a passing check,
    /// a merged PR), or on your word: --anyway --reason "…".
    Set {
        #[arg(add = complete::dockets())]
        docket: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long, add = complete::words(complete::STATUS))]
        status: Option<String>,
        /// Close it without evidence, on your word (the record says so).
        #[arg(long)]
        anyway: bool,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Run a docket's witnessed checks now (its repo's `checks` in
    /// build.lua or Settings), in its worktree; --wait for the results.
    Check {
        #[arg(add = complete::dockets())]
        docket: String,
        #[arg(long)]
        wait: bool,
    },
    /// Hold a docket: its protocol takes no steps until you resume it
    /// (--off). The reason goes on the record.
    Hold {
        #[arg(add = complete::dockets())]
        docket: String,
        reason: Option<String>,
        #[arg(long)]
        off: bool,
    },
    /// What needs you beyond your asks: failing checks, stalled Builds,
    /// held dockets, and dockets closed on your word.
    Attention,
    /// Check a docket's record (or every docket's), or an exported file.
    Verify {
        #[arg(add = complete::dockets())]
        docket: Option<String>,
        #[arg(long, value_hint = clap::ValueHint::FilePath)]
        file: Option<PathBuf>,
    },
    /// A docket's record as JSON lines, checkable without the hub.
    Export {
        #[arg(add = complete::dockets())]
        docket: String,
    },
    /// Inspect local signing keys or rotate them to ML-DSA-65 (`status`, `rotate`).
    Keys {
        #[command(subcommand)]
        cmd: KeysCmd,
    },
    /// Control-plane operations (`rotate-key`).
    Control {
        #[command(subcommand)]
        cmd: ControlCmd,
    },
    /// The agents' hooks: status, install, or remove.
    Hooks {
        #[arg(add = complete::words(complete::HOOKS))]
        action: Option<String>,
    },
    /// Set up this Mac, or bring it up to this wh after an upgrade: the hub or
    /// thin worker at login, the agents' hooks and skill, and the Wheelhouse.app
    /// that shipped with this wh. Preserves thin-worker mode when installed.
    Setup {
        /// Set up (or convert to) a thin worker (`wh up --worker`) instead of a full hub.
        #[arg(long, conflicts_with = "hub")]
        worker: bool,
        /// Set up (or convert to) a control-plane hub (`wh up`) even if a thin worker plist exists.
        #[arg(long)]
        hub: bool,
        /// Leave Wheelhouse.app as it is.
        #[arg(long)]
        no_app: bool,
    },
    /// Run the hub in the background, at login (a LaunchAgent);
    /// --worker runs the thin worker daemon instead (`wh worker serve`), and
    /// --workspace runs a workspace hub beside it (docs/teams.md).
    Up {
        #[arg(long, conflicts_with = "worker")]
        workspace: bool,
        #[arg(long)]
        worker: bool,
    },
    /// Stop the background hub (--worker: the thin worker daemon; --workspace: the workspace hub).
    Down {
        #[arg(long, conflicts_with = "worker")]
        workspace: bool,
        #[arg(long)]
        worker: bool,
    },
    /// The background hub's or thin worker's log.
    Logs {
        #[arg(short = 'n', default_value_t = 60)]
        lines: usize,
        #[arg(long)]
        worker: bool,
    },
    /// Whether the hub runs, and what it sees.
    Status,
    /// What's set up, what isn't, and what to do about each.
    Doctor,
    /// Open a docket (or the Inbox) in Wheelhouse.app, or in the web app
    /// without it
    Open {
        #[arg(add = complete::dockets())]
        docket: Option<String>,
    },
    /// The app's address on your tailnet; --publish serves it there.
    Web {
        #[arg(long)]
        publish: bool,
    },
    /// Tab completion for zsh or bash: `eval "$(wh completions zsh)"` in
    /// ~/.zshrc turns it on (bash: ~/.bashrc). Alone, it says how.
    Completions { shell: Option<complete::Shell> },
    /// Run by an agent's hooks.
    #[command(hide = true)]
    Hook {
        #[arg(long, default_value = "claude-code")]
        agent: String,
        event: String,
    },
}

#[derive(Subcommand)]
enum KeysCmd {
    /// List active local signing keys, their algorithms (ML-DSA-65 vs legacy Ed25519), and key ids.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Rotate local record keys (`owner`, `hub`, `agents`, or `--all`) to ML-DSA-65 while preserving historical verification.
    Rotate {
        /// Rotate owner, hub, and all agent keys (excludes exec-control).
        #[arg(long)]
        all: bool,
        /// Specific key targets: `owner`, `hub`, `agents`.
        targets: Vec<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum ControlCmd {
    /// Rotate this control plane's `exec-control` signing key to ML-DSA-65 with dual-signed rollover to enrolled workers.
    RotateKey {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum MemoryCmd {
    /// A repo's memories, newest first (--all: those waiting for you too).
    List {
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Accept an agent's memory as yours: one waiting (proposed, quarantined) is then handed out.
    Accept { id: String },
    /// Settle a conflict (two live versions of one memory, from two agents or
    /// historical multi-Mac records): keep this version, forget the others, and
    /// overrule a forget of the memory they replace. Or write the version that
    /// stands: `wh remember "…" --replaces ID`.
    Keep { id: String },
    /// Keep a Claude Code memory folder's files (~/.claude/projects/X/memory)
    /// as this repo's memories. Again later: a changed file supersedes what it
    /// gave, an unchanged one is skipped. Index files (mostly links) and
    /// MEMORY.md are left out.
    Import {
        dir: PathBuf,
        #[arg(long)]
        repo: Option<String>,
        /// Say what it would keep, and keep nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// What the hub has handed agents, and what each repo holds.
    Stats {
        #[arg(long)]
        json: bool,
    },
    /// Fetch the embedding model (bge-small-en-v1.5, about 135 MB, each file
    /// checked against its pinned hash), so memory is found by meaning too.
    Model,
    /// Keep an Anthropic API key in the Keychain for the hub's model calls
    /// (picking memories, writing their other words). Or set
    /// WH_MEMORY_LLM=claude to use your own Claude Code instead.
    Key,
}

#[derive(Subcommand)]
enum TeamCmd {
    /// Make a workspace on a workspace hub (wh serve --workspace printed
    /// its setup code), with you as its first admin.
    Create {
        name: String,
        /// What its shared dockets are numbered with: ACME for ACME-12.
        #[arg(long)]
        prefix: String,
        /// The workspace hub's address: https://ws.tail1234.ts.net
        #[arg(long)]
        url: String,
        #[arg(long)]
        setup: String,
        /// Your handle in it (lowercase). Defaults to your user name.
        #[arg(long)]
        handle: Option<String>,
        /// Your Tailscale login, when this Mac's Tailscale isn't up to say.
        #[arg(long)]
        login: Option<String>,
    },
    /// Invite someone: prints a code to hand them for `wh team join`.
    Invite {
        handle: String,
        #[arg(long)]
        admin: bool,
        /// How long the code works (default 24).
        #[arg(long)]
        hours: Option<i64>,
    },
    /// Join a workspace with an invite code.
    Join {
        code: String,
        #[arg(long)]
        login: Option<String>,
        /// Your name, as teammates see it.
        #[arg(long)]
        name: Option<String>,
    },
    /// Who's in the workspace.
    Members,
    /// Share a docket of yours with the workspace: it goes on as ACME-n,
    /// naming its history (which stays on this Mac), and you as its first owner.
    Share {
        #[arg(add = complete::dockets())]
        docket: String,
    },
    /// Add someone to a shared docket (or yourself), make them an owner,
    /// take them off it, or say who answers its agents' questions.
    People {
        docket: String,
        handle: Option<String>,
        #[arg(long)]
        owner: bool,
        #[arg(long)]
        remove: bool,
        /// owners (the agent's own person and the owners) or members.
        #[arg(long)]
        answer: Option<String>,
    },
    /// Let a teammate's agents' messages into your panes on a shared docket
    /// without asking you (--off to ask again); --private-prompts on|off
    /// keeps your prompts on it to yourself.
    Trust {
        docket: String,
        teammate: Option<String>,
        #[arg(long)]
        off: bool,
        #[arg(long)]
        private_prompts: Option<String>,
    },
    /// Make a member an admin, or an admin a member.
    Role { handle: String, role: String },
    /// Take a member out of the workspace (admins), from now on.
    Remove {
        handle: String,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Leave the workspace yourself.
    Leave,
    /// Send an entry the outbox held back (it looked like a secret).
    Send { n: i64 },
    /// Drop an entry from the outbox, held or refused.
    Drop { n: i64 },
    /// Send the outbox and take in what's new, now.
    Sync,
    /// Follow a shared docket again that this hub stopped following (it
    /// refused something the workspace served): from where it stopped.
    Follow { docket: String },
}

fn main() {
    // The Fleet v2 wrapper, before anything else `wh` does at startup.
    if let Some(code) = worker::wrapper::run_if_asked() {
        std::process::exit(code);
    }
    // Pin rustls to aws-lc-rs preferring hybrid PQ X25519MLKEM768 before any TLS call.
    crypto::install_tls_provider();
    complete::answer(Cli::command);
    let cli = Cli::parse();
    if cli.local {
        client::force_local(true);
    }
    let result = match cli.cmd {
        Some(Cmd::Serve { workspace: false }) => serve(),
        Some(Cmd::Serve { workspace: true }) => team::workspace::serve(),
        Some(Cmd::Hook { agent, event }) => hooks::run(&agent, &event),
        Some(Cmd::Hooks { action }) => hooks::cli(action.as_deref()),
        Some(Cmd::Setup { worker, hub, no_app }) => setup_cmd(worker, hub, no_app),
        Some(Cmd::Up { workspace: false, worker: false }) => service::up(),
        Some(Cmd::Up { worker: true, .. }) => service::up_worker(),
        Some(Cmd::Up { workspace: true, .. }) => service::up_workspace(),
        Some(Cmd::Down { workspace: false, worker: false }) => service::down(),
        Some(Cmd::Down { worker: true, .. }) => service::down_worker(),
        Some(Cmd::Down { workspace: true, .. }) => service::down_workspace(),
        Some(Cmd::Logs { lines, worker }) => service::logs(lines, worker),
        Some(Cmd::Status) => status(),
        Some(Cmd::Doctor) => doctor::run(),
        Some(Cmd::Completions { shell }) => complete::cli(shell),
        Some(Cmd::Web { publish }) => tailnet::cli(publish),
        Some(Cmd::Open { docket }) => open(docket.as_deref().map(normalize)),
        Some(Cmd::Ls { all }) => ls(all),
        None => ls(false),
        Some(Cmd::Show { docket }) => show(&normalize(&docket)),
        Some(Cmd::New { title, linear, team: false }) => new_docket(title, linear),
        Some(Cmd::New { title, team: true, .. }) => {
            let t = title.ok_or_else(|| anyhow::anyhow!("a title: wh new --team \"Rate limits\""));
            t.and_then(|t| client::json("POST", "/api/team/new", Some(&json!({ "title": t })))).map(|v| println!("{}", v["docket"].as_str().unwrap_or("?")))
        }
        Some(Cmd::Team { cmd }) => team_cmd(cmd),
        Some(Cmd::Recall { words, id, repo, limit, all, json }) => memory_cli::recall(words, id, repo, limit, all, json),
        Some(Cmd::Remember { text, subject, summary, typ, cites, taint, replaces, aka, repo }) => {
            memory_cli::remember(text, subject, summary, typ, cites, taint, replaces, aka, repo)
        }
        Some(Cmd::Forget { id, why }) => memory_cli::forget(id, why),
        Some(Cmd::Memory { cmd }) => memory_cli::run(cmd),
        Some(Cmd::Link { docket, issue }) => {
            let d = normalize(&docket);
            client::json("POST", &format!("/api/dockets/{d}/linear"), Some(&json!({ "key": issue }))).map(|_| println!("{d} linked to {issue}"))
        }
        Some(Cmd::Intent { docket, text }) => intent(&normalize(&docket), text),
        Some(Cmd::Brief { docket }) => brief(docket.as_deref().map(normalize)),
        Some(Cmd::SetupLinear) => linear::setup(),
        Some(Cmd::Start { codex, agy, pi, docket, dir, title, host, prompt }) => {
            // A folder on another host is that host's: never resolved here.
            let here = host.as_deref().is_none_or(|h| h.trim().is_empty() || h.trim() == "local");
            // No -C for another host: its home, not this shell's folder.
            let cwd = match (here, dir.as_str()) {
                (true, _) => std::fs::canonicalize(&dir).map(|p| p.to_string_lossy().into_owned()).unwrap_or(dir),
                (false, ".") => "~".to_string(),
                (false, _) => dir,
            };
            let prompt = match prompt.as_deref() {
                Some("-") => text_or_stdin(prompt.clone()).ok(),
                _ => prompt,
            };
            let (app, label) = if codex {
                ("codex", "Codex")
            } else if agy {
                ("agy", "Antigravity")
            } else if pi {
                ("pi", "Pi")
            } else {
                ("claude-code", "Claude Code")
            };
            // A request ID for this invocation, in x-wh-request-id.
            runs_cli::start(&json!({ "app": app, "cwd": cwd, "prompt": prompt, "title": title, "docket": docket.as_deref().map(normalize), "host": host }), label)
        }
        Some(Cmd::Run { cmd }) => runs_cli::run(cmd),
        Some(Cmd::Workers { cmd }) => runs_cli::workers(cmd),
        Some(Cmd::Pools { cmd }) => runs_cli::pools(cmd),
        Some(Cmd::Providers { cmd }) => runs_cli::providers(cmd),
        Some(Cmd::Worker { cmd }) => runs_cli::worker(cmd),
        Some(Cmd::Yard { cmd }) => yard::run(cmd),
        Some(Cmd::Auth { cmd }) => runs_cli::auth(cmd),
        Some(Cmd::Store { cmd }) => store_cli::run(cmd),
        Some(Cmd::Effect { cmd }) => runs_cli::effect(cmd),
        Some(Cmd::Lineage { cmd }) => runs_cli::lineage(cmd),
        Some(Cmd::Skill { action }) => skill(action.as_deref()),
        Some(Cmd::Import { from, force }) => match from.as_str() {
            "rex-reviewer" => client::json("POST", "/api/import/rex-reviewer", Some(&json!({ "force": force }))).map(|v| {
                for p in v["config"].as_array().into_iter().flatten() {
                    println!("wrote {}", p.as_str().unwrap_or("?"));
                }
                println!("imported {} PR(s) from its ledger (PRs Wheelhouse already had are left alone)", v["prs"]);
            }),
            other => Err(anyhow::anyhow!("wh import takes rex-reviewer, not {other}")),
        },
        Some(Cmd::Build { action, args, repo, json: as_json }) => build_cmd(action.as_deref().unwrap_or("status"), &args, repo, as_json),
        Some(Cmd::Recap { period }) => {
            let p = period.as_deref().unwrap_or("week");
            client::json("GET", &format!("/api/recap?period={}", enc(p)), None).map(|v| print!("{}", v["markdown"].as_str().unwrap_or("")))
        }
        Some(Cmd::Settings { cmd }) => settings_cli::run(cmd),
        Some(Cmd::Review { action, args, force, json }) => review_cmd(action.as_deref().unwrap_or("status"), &args, force, json),
        Some(Cmd::Share { port, title, ask, options, stop }) if client::run_token().is_some() => {
            // A remote run's pane: the preview opens on its worker.
            if stop {
                client::agent_json("POST", "share/stop", Some(&json!({ "port": port }))).map(|v| println!("stopped {} preview(s)", v["stopped"]))
            } else {
                let port = port.ok_or_else(|| anyhow::anyhow!("which port? wh share 5173"));
                port.and_then(|p| {
                    client::agent_json_within("POST", "share", Some(&json!({ "port": p, "title": title, "ask": ask, "options": options })), std::time::Duration::from_secs(60))
                })
                .map(|v| {
                    println!("#{} in the user's inbox: {}", v["message"], v["url"].as_str().unwrap_or("?"));
                    println!("their answer comes back as a reply: wh wait --thread {}", v["message"]);
                })
            }
        }
        Some(Cmd::Share { port, title, ask, options, stop }) => {
            let block = crate::runtime::pane_from_env();
            if stop {
                client::json("POST", "/api/share/stop", Some(&json!({ "port": port, "block": block }))).map(|v| println!("stopped {} preview(s)", v["stopped"]))
            } else {
                let port = port.ok_or_else(|| anyhow::anyhow!("which port? wh share 5173"));
                port.and_then(|p| client::json("POST", "/api/share", Some(&json!({ "port": p, "title": title, "ask": ask, "options": options, "block": block })))).map(|v| {
                    println!("#{} in the user's inbox: {}", v["message"], v["url"].as_str().unwrap_or("?"));
                    println!("their answer comes back as a reply: wh wait --thread {}", v["message"]);
                })
            }
        }
        Some(Cmd::Send { to, subject, options, text }) => msg_send(&to, subject, options, text),
        Some(Cmd::Reply { n, choice, text }) => msg_reply(n, choice, text),
        Some(Cmd::Inbox { json }) => msg_inbox(json),
        Some(Cmd::Read { n, json }) => msg_read(n, json),
        Some(Cmd::Wait { thread, timeout, json }) => msg_wait(thread, timeout, json),
        Some(Cmd::Name { name }) => {
            let block = crate::runtime::pane_from_env().ok_or_else(|| anyhow::anyhow!("run this in a Rex pane"));
            block.and_then(|b| client::json("POST", "/api/panes/name", Some(&json!({ "block": b, "name": name })))).map(|v| {
                println!("this pane is {}", v["addr"].as_str().unwrap_or("?"));
            })
        }
        Some(Cmd::Join { docket, role }) => {
            let d = normalize(&docket);
            let block = crate::runtime::pane_from_env().ok_or_else(|| anyhow::anyhow!("run this in an agent's Rex pane"));
            block.and_then(|b| {
                if let Some(remote) = client::remote_control_url() {
                    let (st, bytes) = client::call_local("GET", "/api/v1/worker/status", &[], None, std::time::Duration::from_secs(5))?;
                    if !(200..300).contains(&st) {
                        anyhow::bail!("couldn't read this Mac's local worker status (HTTP {st}); start `wh worker serve` or pass `--local`");
                    }
                    let status: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                    let links = status["links"].as_array().cloned().unwrap_or_default();
                    let target = remote.trim_end_matches('/');
                    let chosen = links
                        .iter()
                        .find(|l| l["endpoint"].as_str().map(|e| e.trim_end_matches('/') == target).unwrap_or(false))
                        .or_else(|| if links.len() == 1 { links.first() } else { None })
                        .and_then(|l| l["worker"].as_str())
                        .ok_or_else(|| anyhow::anyhow!("this Mac's worker isn't enrolled with {remote}; run `wh worker enroll` first"))?;
                    let v = client::json("POST", &format!("/api/v1/workers/{chosen}/adopt"), Some(&json!({ "block": b, "docket": d })))?;
                    let wlabel = v["worker_label"].as_str().unwrap_or(chosen);
                    println!("on {d} (adopted remote pane {b} on {wlabel}). `wh brief` says who they are");
                    return Ok(());
                }
                let v = client::json("POST", "/api/join", Some(&json!({ "block": b, "docket": d, "role": role })))?;
                let n = v["others"].as_u64().unwrap_or(0);
                let beside = match n {
                    0 => String::new(),
                    1 => " beside 1 other agent".into(),
                    n => format!(" beside {n} other agents"),
                };
                if v["already"] == true {
                    println!("already on {d}{beside}");
                } else {
                    println!("on {d}{beside}. `wh brief` says who they are");
                }
                Ok(())
            })
        }
        Some(Cmd::Leave { reason }) => {
            let block = crate::runtime::pane_from_env().ok_or_else(|| anyhow::anyhow!("run this in an agent's Rex pane"));
            block.and_then(|b| client::json("POST", "/api/leave", Some(&json!({ "block": b, "reason": reason })))).map(|v| {
                println!("left {}{}", v["left"].as_str().unwrap_or("?"), v["docket"].as_str().map(|d| format!("; this pane is on {d} now")).unwrap_or_default());
            })
        }
        Some(Cmd::Whoami) if client::run_token().is_some() => client::agent_json("GET", "whoami", None).map(|v| {
            println!("{}{}", v["addr"].as_str().unwrap_or("?"), v["docket"].as_str().map(|d| format!(" on {d}")).unwrap_or_default());
        }),
        Some(Cmd::Whoami) => client::json("GET", &format!("/api/whoami{}", block_q("?")), None).map(|v| {
            println!("{}{}", v["addr"].as_str().unwrap_or("?"), v["docket"].as_str().map(|d| format!(" on {d}")).unwrap_or_default());
        }),
        Some(Cmd::Note { text, .. }) if client::run_token().is_some() => {
            // A remote run's pane: its run's docket, whichever was named.
            client::agent_json("POST", "note", Some(&json!({ "body": text }))).map(|v| println!("{}", placed(v["docket"].as_str().unwrap_or("?"), &v)))
        }
        Some(Cmd::Note { docket, text }) => {
            let block = crate::runtime::pane_from_env();
            let d = normalize(&docket);
            client::json("POST", &format!("/api/dockets/{d}/note"), Some(&json!({ "body": text, "block": block }))).map(|v| println!("{}", placed(&d, &v)))
        }
        Some(Cmd::Attach { what, title, docket, against }) => attach(&what, title, docket, against),
        Some(Cmd::Images { docket, json }) => images(docket, json),
        Some(Cmd::Call { file, docket, title, again }) => call(file, docket, title, again),
        Some(Cmd::Set { docket, title, status, anyway, reason }) if client::run_token().is_some() => {
            let d = normalize(&docket);
            client::agent_json("POST", "set", Some(&json!({ "docket": d, "title": title, "status": status, "anyway": anyway, "reason": reason })))
                .map(|v| println!("{}", placed(v["docket"].as_str().unwrap_or(&d), &v)))
        }
        Some(Cmd::Set { docket, title, status, anyway, reason }) => {
            let d = normalize(&docket);
            client::json("POST", &format!("/api/dockets/{d}/set"), Some(&json!({ "title": title, "status": status, "anyway": anyway, "reason": reason })))
                .map(|v| println!("{}", placed(&d, &v)))
        }
        Some(Cmd::Check { docket, wait }) => check(&normalize(&docket), wait),
        Some(Cmd::Hold { docket, reason, off }) => {
            let d = normalize(&docket);
            client::json("POST", &format!("/api/dockets/{d}/hold"), Some(&json!({ "reason": reason, "off": off }))).map(|v| {
                println!("{d} {} #{}", if off { "resumed" } else { "held" }, v["seq"]);
            })
        }
        Some(Cmd::Attention) => client::json("GET", "/api/state", None).map(|v| {
            let items = v["attention"].as_array().cloned().unwrap_or_default();
            if items.is_empty() {
                println!("Nothing needs your attention beyond your asks.");
            }
            for a in items {
                println!("{:<6} {:<9} {}", a["docket"].as_str().unwrap_or("-"), a["kind"].as_str().unwrap_or(""), a["text"].as_str().unwrap_or(""));
                // A quarantined run's Inspect, Retry and Mark lost.
                for c in a["actions"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                    println!("{:<6} {:<9}   {c}", "", "");
                }
            }
        }),
        Some(Cmd::Verify { docket, file }) => verify(docket.as_deref().map(normalize), file),
        Some(Cmd::Export { docket }) => client::text(&format!("/api/dockets/{}/export", normalize(&docket))).map(|t| print!("{t}")),
        Some(Cmd::Keys { cmd }) => keys_cmd(cmd),
        Some(Cmd::Control { cmd }) => control_cmd(cmd),
    };
    if let Err(e) = result {
        if let Some(runs_cli::Exit(code, msg)) = e.downcast_ref::<runs_cli::Exit>() {
            if let Some(m) = msg {
                eprintln!("wh: {m}");
            }
            std::process::exit(*code);
        }
        if let Some(ex) = e.downcast_ref::<settings_cli::CliExit>() {
            eprintln!("wh: {}", ex.1);
            std::process::exit(ex.0);
        }
        eprintln!("wh: {e:#}");
        std::process::exit(1);
    }
}

/// Where an entry went: its place, or the outbox for a shared docket.
fn placed(d: &str, v: &Value) -> String {
    match v["seq"].as_i64() {
        Some(0) => format!("{d}: sent to the workspace"),
        Some(n) => format!("{d} #{n}"),
        None => d.to_string(),
    }
}

fn team_cmd(cmd: Option<TeamCmd>) -> Result<()> {
    let call = |path: &str, body: Value| client::json_within("POST", path, Some(&body), std::time::Duration::from_secs(60));
    match cmd {
        None => {
            let v = client::json("GET", "/api/team", None)?;
            print_team(&v);
        }
        Some(TeamCmd::Create { name, prefix, url, setup, handle, login }) => {
            let handle = handle.unwrap_or_else(|| std::env::var("USER").unwrap_or_default().to_ascii_lowercase());
            let v = call("/api/team/create", json!({ "name": name, "prefix": prefix, "url": url, "setup": setup, "handle": handle, "login": login }))?;
            println!("Made {name} ({}), with you as {handle}, its first admin. Invite someone: wh team invite HANDLE", v["prefix"].as_str().unwrap_or(&prefix));
        }
        Some(TeamCmd::Invite { handle, admin, hours }) => {
            let v = call("/api/team/invite", json!({ "handle": handle, "admin": admin, "hours": hours }))?;
            println!("An invite for {handle}, good for {} hours. Hand them this, and they run wh team join with it:\n", v["hours"]);
            println!("{}", v["code"].as_str().unwrap_or("?"));
            println!("\nIt's a secret: whoever has it can join as {handle} until it's used.");
        }
        Some(TeamCmd::Join { code, login, name }) => {
            let v = call("/api/team/join", json!({ "code": code, "login": login, "name": name }))?;
            println!(
                "You're in {} as {}. Its shared dockets are ACME-style: {}-n. wh team shows them",
                v["workspace"].as_str().unwrap_or("?"),
                v["handle"].as_str().unwrap_or("?"),
                v["prefix"].as_str().unwrap_or("?")
            );
        }
        Some(TeamCmd::Members) => {
            let v = client::json("GET", "/api/team", None)?;
            for m in v["members"].as_array().into_iter().flatten() {
                println!(
                    "  {:<12} {:<7} {}{}{}",
                    m["handle"].as_str().unwrap_or(""),
                    m["role"].as_str().unwrap_or(""),
                    m["login"].as_str().unwrap_or(""),
                    if m["active"] == false { "  (removed)" } else { "" },
                    if m["you"] == true { "  (you)" } else { "" }
                );
            }
        }
        Some(TeamCmd::Share { docket }) => {
            let v = call("/api/team/share", json!({ "docket": normalize(&docket) }))?;
            println!(
                "{} is shared as {}; its history stays on this Mac. You're its owner: wh team people {} HANDLE adds someone",
                v["from"].as_str().unwrap_or("?"),
                v["docket"].as_str().unwrap_or("?"),
                v["docket"].as_str().unwrap_or("?")
            );
        }
        Some(TeamCmd::People { docket, handle, owner, remove, answer }) => {
            let d = enc(docket.trim());
            call(&format!("/api/team/dockets/{d}/people"), json!({ "handle": handle, "role": if owner { "owner" } else { "member" }, "remove": remove, "answer": answer }))?;
            println!("{d}: sent to the workspace");
        }
        Some(TeamCmd::Trust { docket, teammate, off, private_prompts }) => {
            let d = enc(docket.trim());
            let pp = match private_prompts.as_deref() {
                None => None,
                Some("on") => Some(true),
                Some("off") => Some(false),
                Some(o) => bail!("--private-prompts on or off, not {o}"),
            };
            call(&format!("/api/team/dockets/{d}/trust"), json!({ "teammate": teammate, "on": !off, "private_prompts": pp }))?;
            println!("{d}: sent to the workspace");
        }
        Some(TeamCmd::Role { handle, role }) => {
            call("/api/team/role", json!({ "handle": handle, "role": role }))?;
            println!("{handle} is {role} now");
        }
        Some(TeamCmd::Remove { handle, reason }) => {
            call("/api/team/remove", json!({ "handle": handle, "reason": reason }))?;
            println!("{handle} is out of the workspace from now on; what they wrote before still checks");
        }
        Some(TeamCmd::Leave) => {
            let v = client::json("GET", "/api/team", None)?;
            let me = v["workspace"]["you"].as_str().ok_or_else(|| anyhow::anyhow!("this hub isn't in a workspace"))?.to_string();
            call("/api/team/remove", json!({ "handle": me, "reason": "left" }))?;
            println!("You left {}", v["workspace"]["name"].as_str().unwrap_or("the workspace"));
        }
        Some(TeamCmd::Send { n }) => {
            call(&format!("/api/team/outbox/{n}"), json!({ "action": "send" }))?;
            println!("#{n} goes to the workspace");
        }
        Some(TeamCmd::Drop { n }) => {
            call(&format!("/api/team/outbox/{n}"), json!({ "action": "drop" }))?;
            println!("#{n} dropped");
        }
        Some(TeamCmd::Follow { docket }) => {
            let d = enc(docket.trim());
            call(&format!("/api/team/dockets/{d}/follow"), json!({}))?;
            println!("{d}: following again; wh team sync to try now");
        }
        Some(TeamCmd::Sync) => {
            let v = call("/api/team/sync", json!({}))?;
            print_team(&v);
        }
    }
    Ok(())
}

fn print_team(v: &Value) {
    let w = &v["workspace"];
    if w.is_null() {
        println!("This hub isn't in a workspace. Join one with an invite: wh team join CODE (docs/teams.md)");
        return;
    }
    println!(
        "{} ({}) at {} · you're {} · {}",
        w["name"].as_str().unwrap_or("?"),
        w["prefix"].as_str().unwrap_or("?"),
        w["url"].as_str().unwrap_or("?"),
        w["you"].as_str().unwrap_or("?"),
        if v["online"] == true { "connected".to_string() } else { format!("not connected: {}", v["error"].as_str().unwrap_or("not yet")) }
    );
    let members: Vec<&str> = v["members"].as_array().into_iter().flatten().filter(|m| m["active"] != false).filter_map(|m| m["handle"].as_str()).collect();
    println!("members  {}", members.join(", "));
    for d in v["dockets"].as_array().into_iter().flatten() {
        let owners: Vec<&str> = d["owners"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let agents = d["agents"].as_array().map_or(0, Vec::len);
        println!(
            "  {:<9} {:<11} {}  · owners {}{}{}",
            d["id"].as_str().unwrap_or(""),
            d["status"].as_str().unwrap_or("").replace('_', " "),
            truncate(d["title"].as_str().unwrap_or(""), 44),
            owners.join(", "),
            if agents > 0 { format!(" · {agents} agent{}", if agents == 1 { "" } else { "s" }) } else { String::new() },
            d["halted"].as_str().map(|h| format!("  ✗ not followed: {h}")).unwrap_or_default()
        );
    }
    for o in v["outbox"].as_array().into_iter().flatten() {
        println!(
            "  outbox #{} {} {}{}",
            o["n"],
            o["docket"].as_str().unwrap_or(""),
            o["status"].as_str().unwrap_or(""),
            o["why"].as_str().map(|w| format!(": {w}")).unwrap_or_default()
        );
    }
}

/// `wh check D-12`: start its checks; with --wait, print how they went.
fn check(d: &str, wait: bool) -> Result<()> {
    if client::run_token().is_some() {
        return check_here(wait);
    }
    let v = client::json("POST", &format!("/api/dockets/{d}/check"), Some(&json!({})))?;
    let run = v["run"].as_str().unwrap_or("").to_string();
    let names: Vec<String> = v["checks"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(str::to_string)).collect();
    println!("{d}: running {}", names.join(", "));
    if !wait {
        return Ok(());
    }
    let mut failed = false;
    loop {
        std::thread::sleep(std::time::Duration::from_secs(2));
        let doc = client::json("GET", &format!("/api/dockets/{d}"), None)?;
        let ev = &doc["evidence"];
        let mine: Vec<&Value> = ev["checks"].as_array().into_iter().flatten().filter(|c| c["run"] == run.as_str()).collect();
        if ev["running"] == true || mine.len() < names.len() {
            if ev["running"] != true && mine.len() < names.len() {
                anyhow::bail!("the checks stopped before they all ran; see the docket");
            }
            continue;
        }
        for c in mine {
            let ok = c["ok"] == true;
            failed |= !ok && c["required"] != false;
            println!(
                "  {} {:<10} {}  ({} ms){}",
                if ok { "✓" } else { "✗" },
                c["name"].as_str().unwrap_or(""),
                c["command"].as_str().unwrap_or(""),
                c["ms"],
                if c["required"] == false { " · optional" } else { "" }
            );
        }
        break;
    }
    if failed {
        anyhow::bail!("a required check failed");
    }
    Ok(())
}

/// `wh check` from a remote run's pane: the checks run on its worker, which
/// holds the checkout, and are reported to the run's control plane as
/// *reported*, never witnessed.
fn check_here(wait: bool) -> Result<()> {
    let v = client::agent_json("POST", "checks", Some(&json!({})))?;
    let run = v["run"].as_str().unwrap_or("").to_string();
    let names: Vec<String> = v["checks"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(str::to_string)).collect();
    println!("running {} here (reported, not witnessed)", names.join(", "));
    if !wait {
        return Ok(());
    }
    let mut failed = false;
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
        let s = client::agent_json("GET", &format!("checks/{}", enc(&run)), None)?;
        if s["running"] == true {
            continue;
        }
        if let Some(e) = s["error"].as_str() {
            bail!("the checks stopped: {e}");
        }
        for c in s["results"].as_array().into_iter().flatten() {
            let ok = c["ok"] == true;
            failed |= !ok && c["required"] != false;
            println!(
                "  {} {:<10} {}  ({} ms){}{}",
                if ok { "✓" } else { "✗" },
                c["name"].as_str().unwrap_or(""),
                c["command"].as_str().unwrap_or(""),
                c["ms"],
                if c["required"] == false { " · optional" } else { "" },
                if c["reported"] == true { "" } else { " · not reported yet" }
            );
        }
        break;
    }
    if failed {
        bail!("a required check failed");
    }
    Ok(())
}

/// `12` and `d-12` both mean `D-12`.
/// `wh open D-12`: the docket in Wheelhouse.app if it's installed, else the
/// web app on this Mac.
fn open(docket: Option<String>) -> Result<()> {
    let app = app::installed().is_some();
    let url = match (&docket, app) {
        (Some(d), true) => format!("wheelhouse://docket/{d}"),
        (None, true) => "wheelhouse://inbox".to_string(),
        (Some(d), false) => format!("http://{}/#/d/{d}", server::http_addr().map(|a| a.to_string()).unwrap_or_else(|| "127.0.0.1:7500".into())),
        (None, false) => format!("http://{}/#/inbox", server::http_addr().map(|a| a.to_string()).unwrap_or_else(|| "127.0.0.1:7500".into())),
    };
    let ok = std::process::Command::new("/usr/bin/open").arg(&url).status().is_ok_and(|s| s.success());
    if !ok {
        anyhow::bail!("couldn't open {url}");
    }
    Ok(())
}

/// A docket as you typed it (`12`, `d-12`, `D-12`, `s-3`, `acme-4`), as the
/// hub names it. A bare number is the hub's own (`D-12`, or `S-12` on a hub
/// with prefix S: asked of the hub, once). It goes into a URL's path, so
/// anything else is encoded: a name with `/` or `..` in it is one segment
/// the hub doesn't know, never another route.
fn normalize(d: &str) -> String {
    normalize_as(d, own_prefix)
}

fn normalize_as(d: &str, prefix: impl FnOnce() -> String) -> String {
    let t = d.trim();
    let number = |n: &str| (!n.is_empty() && n.len() <= 9 && n.bytes().all(|b| b.is_ascii_digit())).then(|| n.parse::<u64>().ok()).flatten().filter(|n| *n >= 1);
    if let Some(n) = number(t) {
        return format!("{}-{n}", prefix());
    }
    // A prefix and a number, in any case: `d-12`, `D12`, `acme-4`.
    let (p, n) = match t.split_once('-') {
        Some((p, n)) => (p, n),
        None => t.split_at(t.find(|c: char| c.is_ascii_digit()).unwrap_or(t.len())),
    };
    if let Some(n) = number(n) {
        let id = format!("{}-{n}", p.to_ascii_uppercase());
        if identity::DocketId::parse(&id).is_some() && (t.contains('-') || p.bytes().all(|b| b.is_ascii_alphabetic())) {
            return id;
        }
    }
    enc(t)
}

/// The prefix the hub numbers its own dockets under (`D`, `S`). A hub too
/// old to say has none but `D`.
fn own_prefix() -> String {
    static PREFIX: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PREFIX
        .get_or_init(|| {
            if client::run_token().is_some()
                && let Ok(v) = client::agent_json("GET", "whoami", None)
                && let Some(p) = v["docket"].as_str().and_then(|d| d.split_once('-').map(|(p, _)| p))
                && identity::prefix_ok(p)
            {
                return p.to_string();
            }
            client::json("GET", "/api/fleet", None)
                .ok()
                .and_then(|v| v["prefix"].as_str().map(str::to_string))
                .filter(|p| identity::prefix_ok(p))
                .unwrap_or_else(|| identity::DEFAULT_PREFIX.to_string())
        })
        .clone()
}

/// Percent-encode a value for a URL's path segment or query: everything
/// but RFC 3986's unreserved characters, and `:` (pane ids are `block:…`).
fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b':') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Register controller effect hooks and retry handlers at boot.
/// Called before the publisher boots so boot-time hook re-driving (`exec_effects_unhandled`)
/// finds every registered controller (Review and Build).
fn register_effect_hooks() {
    review::register_hooks();
    build::register_hooks();
}

/// Start the supervised publisher without delaying `server::serve` binding the
/// socket. Marks the control plane as requiring a publisher boot before
/// controllers propose effects, including when
/// `execution.control` changes at runtime.
fn boot_and_supervise_publisher(shared: hub::Shared) {
    control::publisher::require_boot(&shared);
    supervise("the publisher", shared, control::publisher::run);
}

/// Run one of the hub's loops, and start it again if it panics: a bug in
/// one loop is logged and survives, instead of silently stopping, say, the
/// Rex mirror while the rest of the hub carries on.
fn supervise<F, Fut>(name: &'static str, shared: hub::Shared, run: F)
where
    F: Fn(hub::Shared) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        loop {
            match tokio::spawn(run(shared.clone())).await {
                Err(e) if e.is_panic() => {
                    say!("{name} stopped on a bug (a panic); it starts again in 5s");
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                }
                _ => return,
            }
        }
    });
}

/// Refuse to start beside a running hub: a second one would take over the
/// first one's socket (and every hook and `wh` command with it), run every
/// loop twice for a moment, and then fail on the port anyway.
fn alone() -> Result<()> {
    let sock = paths::socket();
    if std::os::unix::net::UnixStream::connect(&sock).is_ok() {
        anyhow::bail!("a hub is already running on {} (wh status). Stop it first: wh down, or quit its terminal", paths::tilde(&sock.to_string_lossy()));
    }
    if let Some(addr) = server::http_addr()
        && std::net::TcpListener::bind(addr).is_err()
    {
        anyhow::bail!("{addr} is in use: another hub, or another app. Stop it, or set WH_HTTP to another address");
    }
    Ok(())
}

/// The store's strands migration failed a check (and rolled back): said
/// once, plainly, and kept for `wh doctor`. Under the LaunchAgent the hub
/// then waits rather than exit, so launchd doesn't start it again every
/// 10 s to fail the same way; `wh down` stops it.
async fn strands_failed(note: &std::path::Path, e: &anyhow::Error) -> Result<()> {
    let _ = std::fs::write(note, format!("{} {e:#}\n", crate::time::now_ms()));
    say!("wh: {e:#}. A build from before strands runs on this store as it is: install one (docs/fleet.md, \"If the migration fails\")");
    if std::os::unix::process::parent_id() != 1 {
        bail!("{e:#}");
    }
    say!("wh: started by launchd, so this hub waits here instead of starting again every 10 s: wh down stops it");
    std::future::pending::<()>().await;
    Ok(())
}

fn serve() -> Result<()> {
    alone()?;
    setup::warn_if_test_keychain_dir();
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let dir = paths::state_dir();
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        // The record, messages and kept files are yours alone on this Mac.
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        let failed = store::strands_failed_path(&paths::db());
        let store = match store::Store::open(&paths::db()) {
            Ok(s) => {
                let _ = std::fs::remove_file(&failed);
                s
            }
            Err(e) if e.downcast_ref::<store::StrandsFailed>().is_some() => return strands_failed(&failed, &e).await,
            Err(e) => return Err(e),
        };
        {
            use std::os::unix::fs::PermissionsExt;
            for f in ["wheelhouse.db", "wheelhouse.db-wal", "wheelhouse.db-shm"] {
                let _ = std::fs::set_permissions(dir.join(f), std::fs::Permissions::from_mode(0o600));
            }
        }
        // Who this hub is (docs/fleet.md): refused here, before anything is
        // written, when the settings and the store disagree.
        let identity = {
            let recorded = store.fleet_recorded()?;
            let s = match settings::load_checked() {
                Ok(set) => identity::Settings::from_json(&set)?,
                // A hand edit half done: a hub from before the fleet starts as
                // it always has. One with a node id, or a new one (whose first
                // docket would fix its prefix for life), can't tell which.
                Err(e) if recorded.node.is_none() && !recorded.prefixes.is_empty() => {
                    say!("settings.json doesn't read ({e}): starting with no node id, as before the fleet");
                    identity::Settings::default()
                }
                Err(e) => match &recorded.node {
                    Some(n) => anyhow::bail!("settings.json doesn't read ({e}), and this hub runs as node {n}: fix it and start again"),
                    None => anyhow::bail!("settings.json doesn't read ({e}), and this hub has no dockets yet, so it can't tell its prefix: fix it and start again"),
                },
            };
            identity::resolve(&s, &recorded).context("this hub can't start under its fleet settings")?
        };
        let keys = record::Keyring::open(&paths::keys())?;
        let owner = std::env::var("USER").unwrap_or_else(|_| "you".into());
        let mut core = hub::Core::new_as(store, keys, &owner, identity)?;
        say!(
            "fleet: {}",
            match core.fleet.node() {
                Some(n) => format!("node {n}, dockets {}-", core.fleet.prefix()),
                None => format!("no node id (@local, dockets {}-)", core.fleet.prefix()),
            }
        );
        // Fleet v2's worker, before the agents load: its journal, boot,
        // partition and receipt signer. Without it the hub runs as before.
        if let Err(e) = worker::boot_into(&mut core, &dir) {
            say!("the worker didn't start: {e:#}");
        }
        // Run entries queued while a docket's pen was away, for dockets
        // written here now: before the
        // tracker loads, so it doesn't follow a pane whose release waited,
        // and before anything is written. (After worker::boot.)
        let drained = control::record_outbox::drain_at_boot(&mut core);
        if drained > 0 {
            say!("runs: {drained} entries that waited for their docket's pen are on the record");
        }
        agents::load(&mut core)?;
        let tracked = core.agents.by_block.len();
        let shared = hub::Shared::new(core);
        // The control plane enrolls its embedded worker before its link
        // registers; without one, starts take
        // the legacy path.
        control::embedded::install_booted(&shared);
        // Before any worker registers: input kept from the last boot is
        // expired, never typed late.
        control::bindings::expire_left(&shared);
        say!("state in {} ({tracked} agent dockets open)", paths::tilde(&dir.to_string_lossy()));
        supervise("live events", shared.clone(), hub::run_live);
        supervise("settings watch", shared.clone(), watch::run);
        supervise("the Rex mirror", shared.clone(), runtime::rex::follow);
        supervise("Rex hosts", shared.clone(), runtime::rex::follow_hosts);
        supervise("agents", shared.clone(), agents::tick_loop);
        supervise("the worker", shared.clone(), worker::run_embedded);
        supervise("the dispatcher", shared.clone(), control::dispatch::run);
        supervise("the worker's link", shared.clone(), control::embedded::run);
        supervise("the worker's remote links", shared.clone(), worker::remote::run_installed);
        supervise("worker freshness", shared.clone(), control::worker_api::run);
        supervise("run tokens", shared.clone(), control::agent_api::run);
        // The stall sweep and its quarantine.
        supervise("liveness", shared.clone(), control::liveness::run);
        // Each run's new revision as a `run` event.
        supervise("run events", shared.clone(), control::api::announce);
        // Compacting the change feed and the event store, hourly, plus hourly blob GC keeping pinned checkpoint manifests.
        supervise("compaction", shared.clone(), control::compact::run);
        supervise("blob gc", shared.clone(), control::checkpoints::run_gc);
        // The feed's hint on /api/events, `{"type": "changes", "seq": N}`:
        // the web and Mac apps pull the feed on it.
        supervise("change hints", shared.clone(), control::changes::hints);
        supervise("the tailnet", shared.clone(), tailnet::watch);
        supervise("Linear", shared.clone(), linear::follow);
        supervise("message delivery", shared.clone(), messages::deliver_loop);
        supervise("notifications", shared.clone(), notify::run);
        supervise("keep awake", shared.clone(), power::run);
        supervise("push", shared.clone(), push::run);
        supervise("previews", shared.clone(), preview::sweep);
        // Register controller effect hooks and supervise the publisher without
        // blocking `server::serve` from binding the socket. Review and Build
        // wait until the publisher has booted before starting.
        register_effect_hooks();
        boot_and_supervise_publisher(shared.clone());
        supervise("Review", shared.clone(), |s| async move {
            control::publisher::wait_for_boot_if_control(&s).await;
            review::watch::run(s).await;
        });
        supervise("Build", shared.clone(), |s| async move {
            control::publisher::wait_for_boot_if_control(&s).await;
            build::watch::run(s).await;
        });
        supervise("logs", shared.clone(), service::trim_logs);
        supervise("token snapshots", shared.clone(), recap::snapshot_loop);
        supervise("the workspace", shared.clone(), team::member::follow);
        server::serve(shared).await
    })
}

pub(crate) const SKILL: &str = include_str!("../skills/wheelhouse/SKILL.md");

/// `wh call`: a transcript in, and the Listener reading it; or a call read again.
fn call(file: Option<String>, docket: Option<String>, title: Option<String>, again: Option<String>) -> Result<()> {
    if let Some(d) = again {
        let d = normalize(&d);
        let page = client::json("GET", &format!("/api/dockets/{d}"), None)?;
        let Some(c) = page["calls"][0]["call"].as_i64() else { anyhow::bail!("{d} keeps no call") };
        client::json("POST", &format!("/api/dockets/{d}/calls/{c}/listen"), Some(&json!({})))?;
        println!("{d}: the Listener is reading its call again. Its proposals land on {d}: wh open {d}");
        return Ok(());
    }
    let Some(file) = file else { anyhow::bail!("give the transcript: wh call FILE, or - to read it from standard input") };
    let too_long = || anyhow::anyhow!("a transcript is at most {} KB", calls::MAX_TRANSCRIPT / 1000);
    let bytes = if file == "-" {
        let mut b = Vec::new();
        std::io::Read::read_to_end(&mut std::io::Read::take(std::io::stdin(), calls::MAX_TRANSCRIPT as u64 + 1), &mut b)?;
        b
    } else {
        if std::fs::metadata(&file).with_context(|| format!("reading {file}"))?.len() > calls::MAX_TRANSCRIPT as u64 {
            return Err(too_long());
        }
        std::fs::read(&file).with_context(|| format!("reading {file}"))?
    };
    if bytes.len() > calls::MAX_TRANSCRIPT {
        return Err(too_long());
    }
    let transcript = String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("{file} isn't text: give the transcript as text"))?;
    let v = client::json("POST", "/api/calls", Some(&json!({ "docket": docket.as_deref().map(normalize), "title": title, "transcript": transcript })))?;
    let d = v["docket"].as_str().unwrap_or("");
    println!("{d}: the Listener is reading the call. Its proposals land on {d}, to apply or ignore: wh open {d}");
    Ok(())
}

fn build_cmd(action: &str, args: &[String], repo: Option<String>, as_json: bool) -> Result<()> {
    let v = match action {
        "status" => client::json("GET", "/api/build", None)?,
        "start" => {
            let from = args.first().ok_or_else(|| anyhow::anyhow!("start what? wh build start D-12 (or owner/name#45, or ENG-142)"))?;
            let v = client::json("POST", "/api/build/start", Some(&json!({ "from": from, "repo": repo })))?;
            if !as_json {
                println!(
                    "{}: Build of {} into {} is {}",
                    v["docket"].as_str().unwrap_or("?"),
                    v["key"].as_str().unwrap_or("?"),
                    v["repo"].as_str().unwrap_or("?"),
                    v["state"].as_str().unwrap_or("?")
                );
                return Ok(());
            }
            v
        }
        "discard" => client::json("POST", "/api/build/discard", Some(&json!({ "docket": args.first().ok_or_else(|| anyhow::anyhow!("discard which? wh build discard D-12"))? })))?,
        "pause" => client::json("POST", "/api/build/settings", Some(&json!({ "paused": true })))?,
        "resume" => client::json_within("POST", "/api/build/settings", Some(&json!({ "paused": false })), std::time::Duration::from_secs(90))?,
        other => bail!("wh build takes start, discard, pause or resume, not {other}"),
    };
    if as_json || action != "status" {
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    if let Some(e) = v["config_error"].as_str() {
        println!("config   {e}");
    }
    println!("Build    {}{}", if v["paused"] == true { "paused" } else { "on" }, v["doing"].as_str().map(|d| format!(" · {d}")).unwrap_or_default());
    for t in v["tasks"].as_array().into_iter().flatten() {
        let mut bits: Vec<String> = Vec::new();
        if let Some(p) = t["phase"].as_str() {
            bits.push(p.replace('_', " "));
        }
        if let Some(n) = t["round"]["n"].as_i64() {
            bits.push(format!("round {n}: {}", t["round"]["summary"].as_str().unwrap_or("")));
        } else if t["rounds"].as_i64().unwrap_or(0) > 0 {
            bits.push(format!("{} round{} pushed", t["rounds"], if t["rounds"] == 1 { "" } else { "s" }));
        }
        if let Some(n) = t["prereview"]["n"].as_i64() {
            bits.push(format!("pre-review {n}: {} blocking", t["prereview"]["blocking"].as_i64().unwrap_or(0)));
        }
        if let Some(u) = t["pr_url"].as_str() {
            bits.push(u.to_string());
        }
        let asks: Vec<&str> = t["asks"].as_array().into_iter().flatten().filter_map(|a| a.as_str()).collect();
        println!(
            "  {:<6} {:<22} {:<8} {}{}{}",
            t["docket"].as_str().unwrap_or(""),
            t["key"].as_str().unwrap_or(""),
            t["state"].as_str().unwrap_or(""),
            bits.join(" · "),
            if asks.is_empty() { String::new() } else { format!("  ⚑ waiting on you: {}", asks.join(", ")) },
            t["attention"]["text"].as_str().map(|a| format!("  ⚑ {a}")).unwrap_or_default()
        );
    }
    Ok(())
}

/// `OWNER/NAME N` or `OWNER/NAME#N` → `OWNER/NAME#N`.
fn pr_key(args: &[String]) -> Result<String> {
    let joined = args.join(" ");
    let key = match args {
        [one] => one.clone(),
        [repo, n] => format!("{repo}#{}", n.trim_start_matches('#')),
        _ => joined,
    };
    review::pr::parse_key(&key).map(|(r, n)| format!("{r}#{n}")).ok_or_else(|| anyhow::anyhow!("give the PR as OWNER/NAME N, such as: acme/api 12"))
}

fn review_cmd(action: &str, args: &[String], force: bool, as_json: bool) -> Result<()> {
    let block = crate::runtime::pane_from_env();
    let settings = |body: Value| client::json("POST", "/api/review/settings", Some(&body));
    let out = match action {
        "status" => client::json("GET", "/api/review", None)?,
        "on" => client::json_within("POST", "/api/review/settings", Some(&json!({ "enabled": true, "force": force })), std::time::Duration::from_secs(90))?,
        "off" => settings(json!({ "enabled": false }))?,
        "pause" => settings(json!({ "paused": true }))?,
        "resume" => settings(json!({ "paused": false }))?,
        "post-mode" => settings(json!({ "post": args.first().map(String::as_str).unwrap_or("config") }))?,
        "check" => {
            if args.is_empty() {
                client::json("POST", "/api/review/check", Some(&json!({})))?
            } else {
                let key = pr_key(args)?;
                client::json_within("POST", "/api/review/check", Some(&json!({ "key": key, "block": block })), std::time::Duration::from_secs(300))?
            }
        }
        "retry" => {
            let (key, reviewer) = match args {
                [one] => (pr_key(std::slice::from_ref(one))?, None),
                [one, two] if review::pr::parse_key(one).is_some() => (pr_key(std::slice::from_ref(one))?, Some(two.clone())),
                [repo, n] => (pr_key(&[repo.clone(), n.clone()])?, None),
                [repo, n, rev] => (pr_key(&[repo.clone(), n.clone()])?, Some(rev.clone())),
                _ => bail!("give the PR as OWNER/NAME N [REVIEWER], such as: acme/api 12 codex"),
            };
            client::json_within("POST", "/api/review/retry", Some(&json!({ "key": key, "reviewer": reviewer, "block": block })), std::time::Duration::from_secs(300))?
        }
        "pickup" => {
            let key = pr_key(args)?;
            let (repo, pr) = review::pr::parse_key(&key).expect("checked");
            client::json("POST", "/api/review/pickup", Some(&json!({ "repo": repo, "pr": pr })))?
        }
        "preview" | "post" | "dismiss" => {
            let key = pr_key(args)?;
            let v = client::json_within("POST", &format!("/api/review/{action}"), Some(&json!({ "key": key, "block": block })), std::time::Duration::from_secs(300))?;
            if !as_json {
                match action {
                    "preview" => {
                        if let Some(w) = v["warning"].as_str() {
                            eprintln!("{w}");
                        }
                        println!("{}", v["preview"].as_str().unwrap_or_default());
                    }
                    "post" => println!("posted {} ({} inline, {} replies): {}", v["state"].as_str().unwrap_or("?"), v["inline"], v["replies"], v["url"].as_str().unwrap_or("?")),
                    _ if v["dismissed"] == true => println!("dismissed round {}; nothing was posted", v["round"]),
                    _ => println!("this round was on GitHub already, so it's recorded as posted, not dismissed: {}", v["url"].as_str().unwrap_or("?")),
                }
                return Ok(());
            }
            v
        }
        other => bail!("wh review takes status, on, off, pause, resume, check, post-mode, pickup, preview, post, dismiss or retry, not {other}"),
    };
    if as_json || !matches!(action, "status" | "on" | "off" | "pause" | "resume" | "post-mode") {
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    print_review_status(&out);
    Ok(())
}

fn print_review_status(v: &Value) {
    let on = v["enabled"].as_bool() == Some(true);
    let paused = v["paused"].as_bool() == Some(true);
    println!(
        "Review   {}{}",
        if on { "on" } else { "off (wh review on turns it on; docs/review.md)" },
        if on && paused { " · paused: no new rounds start (wh review resume)" } else { "" }
    );
    if let Some(e) = v["config_error"].as_str() {
        println!("config   {e}");
    } else if let Some(c) = v["config"].as_object() {
        let rs: Vec<String> = c["reviewers"].as_array().into_iter().flatten().map(|r| r["name"].as_str().unwrap_or("?").to_string()).collect();
        println!(
            "config   {} · {} · reviewers {} · checker {} · post {}",
            c["path"].as_str().unwrap_or("?"),
            c["repos"].as_array().map_or(0, Vec::len).to_string() + " repos",
            rs.join(", "),
            c["checker"].as_str().unwrap_or("?"),
            v["post"].as_str().unwrap_or("?")
        );
        let how = v["post_rule"]["text"].as_str().unwrap_or("?");
        match v["post_override"].as_str() {
            Some(o) => println!("posting  a checked review {how} (wh review post-mode {o}; config follows review.lua and Settings)"),
            None => {
                println!("posting  a checked review {how}");
                for (slug, p) in c["repo_posts"].as_object().into_iter().flatten() {
                    println!("         in {slug}, it {}", p["text"].as_str().unwrap_or("?"));
                }
            }
        }
    }
    if v["rex_reviewer_running"].as_bool() == Some(true) {
        println!("         rex-reviewer's watcher is running too (rex-reviewer down stops it)");
    }
    if let Some(e) = v["scan_error"].as_str() {
        println!("GitHub   {e}");
    } else if let Some(at) = v["last_scan_at"].as_str() {
        println!("GitHub   checked {at}");
    }
    if let Some(d) = v["doing"].as_str() {
        println!("now      {d}");
    }
    let prs: Vec<&Value> = v["prs"].as_array().into_iter().flatten().collect();
    let done = prs.iter().filter(|p| matches!(p["state"].as_str(), Some("merged" | "closed" | "cleaned" | "unrequested")) && p["attention"].is_null()).count();
    for p in prs.iter().filter(|p| !matches!(p["state"].as_str(), Some("merged" | "closed" | "cleaned" | "unrequested")) || !p["attention"].is_null()) {
        let phase = p["phase"].as_str().map(|x| format!("/{x}")).unwrap_or_default();
        let att = p["attention"]["text"].as_str().map(|t| format!("  ⚑ {t}")).unwrap_or_default();
        println!(
            "  {:<24} {:<10} r{:<2} {}{}{}",
            p["key"].as_str().unwrap_or("?"),
            format!("{}{phase}", p["state"].as_str().unwrap_or("?")),
            p["round"],
            p["docket"].as_str().unwrap_or(""),
            p["verdict"].as_str().map(|x| format!(" · {x}")).unwrap_or_default(),
            att
        );
    }
    if done > 0 {
        println!("  … and {done} done this week (wh review --json lists them)");
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SetupRole {
    Hub,
    Worker,
}

#[derive(Clone, Debug, Default)]
struct SetupSignals {
    is_daily: bool,
    has_hub_plist: bool,
    has_worker_plist: bool,
    live_mode: Option<String>,
    has_worker_journal: bool,
    has_worker_json: bool,
    has_hub_db: bool,
}

/// Decide whether `wh setup` should configure a control-plane hub (`wh up`)
/// or a thin worker (`wh up --worker`). Explicit `--worker` / `--hub` always
/// win; without flags, existing thin-worker signals preserve thin-worker mode
/// so upgrades never clobber `dev.wheelhouse.worker.plist` with a full hub.
fn resolve_setup_role(worker: bool, hub: bool, s: &SetupSignals) -> Result<SetupRole> {
    if worker {
        return Ok(SetupRole::Worker);
    }
    if hub {
        return Ok(SetupRole::Hub);
    }
    if !s.is_daily {
        return Ok(SetupRole::Hub);
    }
    if s.has_hub_plist && s.has_worker_plist {
        bail!(
            "both LaunchAgents exist on this Mac (dev.wheelhouse.hub.plist and dev.wheelhouse.worker.plist); pass `wh setup --worker` (thin worker) or `wh setup --hub` (control-plane hub)"
        );
    }
    if s.has_worker_plist {
        return Ok(SetupRole::Worker);
    }
    if s.has_hub_plist {
        return Ok(SetupRole::Hub);
    }
    match s.live_mode.as_deref() {
        Some("worker") => return Ok(SetupRole::Worker),
        Some("hub") => return Ok(SetupRole::Hub),
        _ => {}
    }
    if (s.has_worker_journal || s.has_worker_json) && !s.has_hub_db {
        return Ok(SetupRole::Worker);
    }
    Ok(SetupRole::Hub)
}

fn gather_setup_signals() -> SetupSignals {
    let live_mode = client::call_local("GET", "/api/v1/worker/mode", &[], None, std::time::Duration::from_secs(2))
        .ok()
        .filter(|(st, _)| *st == 200)
        .and_then(|(_, bytes)| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|v| v["mode"].as_str().map(str::to_string));
    SetupSignals {
        is_daily: service::is_daily(),
        has_hub_plist: service::hub_plist_path().exists(),
        has_worker_plist: service::worker_plist_path().exists(),
        live_mode,
        has_worker_journal: paths::state_dir().join("worker/journal.db").exists(),
        has_worker_json: worker::config::worker_config_path().exists(),
        has_hub_db: paths::db().exists(),
    }
}

/// `wh setup [--worker | --hub] [--no-app]`: starts or restarts the hub
/// (`wh up`) or thin worker (`wh up --worker`), installs hooks for all four
/// harnesses and the agent skill, and atomically updates `Wheelhouse.app`
/// while leaving `Wheelhouse Dev.app` and `hubAddress` untouched.
fn setup_cmd(worker: bool, hub: bool, no_app: bool) -> Result<()> {
    let signals = if worker || hub { SetupSignals::default() } else { gather_setup_signals() };
    let role = resolve_setup_role(worker, hub, &signals)?;
    match role {
        SetupRole::Worker => {
            if !worker {
                println!("setup: detected thin worker; preserving thin-worker mode (`wh up --worker`)");
            }
            service::up_worker()?;
        }
        SetupRole::Hub => {
            service::up()?;
        }
    }
    hooks::cli(Some("install"))?;
    skill(Some("install"))?;
    if no_app {
        println!("Wheelhouse.app  left as it is (--no-app)");
    } else if role == SetupRole::Hub && !service::is_daily() {
        println!("Wheelhouse.app  left as it is: this is a second hub ({}), and the app is the daily one's", service::label());
    } else {
        match app::bundled() {
            Some(src) => match app::install(&src)? {
                app::Outcome::Current(p, i) => println!("Wheelhouse.app  {} is {} already", paths::tilde(&p.to_string_lossy()), i.version),
                app::Outcome::Installed { path, info, reopened } => {
                    println!("Wheelhouse.app  {} {} installed{}", paths::tilde(&path.to_string_lossy()), info.version, if reopened { ", and opened again" } else { "" })
                }
            },
            None => println!("Wheelhouse.app  none ships with this wh: from a checkout, `just app` builds it"),
        }
    }
    match role {
        SetupRole::Worker => println!("\nNext: `wh doctor` checks the thin worker, hooks, and control-plane link (`wh worker enroll --server URL` to enroll)."),
        SetupRole::Hub => println!("\nNext: `wh doctor` checks the rest (Rex, gh, LuaJIT, the phone)."),
    }
    Ok(())
}

/// `wh skill [show|install|remove]`: the agents' skill. With a shared
/// `~/.agents/skills`, it goes there and is linked into Claude Code's,
/// Codex's and Antigravity's skills; otherwise it goes in `~/.claude/skills`.
fn skill(action: Option<&str>) -> Result<()> {
    let home = paths::home();
    let shared = home.join(".agents/skills");
    let homes: Vec<std::path::PathBuf> = [".claude/skills", ".codex/skills", ".gemini/config/skills"].iter().map(|d| home.join(d)).filter(|d| d.is_dir()).collect();
    let source = if shared.is_dir() { shared.join("wheelhouse") } else { home.join(".claude/skills/wheelhouse") };
    // Pi reads ~/.agents/skills itself: a link in its own folder too would
    // be the skill twice. Without that folder, it gets a link.
    let pi = hooks::pi_agent_dir();
    let pi_link = pi.join("skills/wheelhouse");
    let pi_linked = || {
        pi_link.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink())
            && std::fs::read_link(&pi_link).is_ok_and(|t| t == source || t == home.join(".claude/skills/wheelhouse"))
    };
    match action.unwrap_or("show") {
        "show" => print!("{SKILL}"),
        "install" => {
            std::fs::create_dir_all(&source)?;
            std::fs::write(source.join("SKILL.md"), SKILL)?;
            println!("wrote {}", paths::tilde(&source.join("SKILL.md").to_string_lossy()));
            if shared.is_dir() {
                for h in &homes {
                    let link = h.join("wheelhouse");
                    if link.symlink_metadata().is_err() {
                        std::os::unix::fs::symlink(&source, &link)?;
                        println!("linked {}", paths::tilde(&link.to_string_lossy()));
                    }
                }
                if pi_linked() {
                    std::fs::remove_file(&pi_link)?;
                    println!("unlinked {}: Pi reads {}", paths::tilde(&pi_link.to_string_lossy()), paths::tilde(&shared.to_string_lossy()));
                }
            } else if pi.is_dir() && pi_link.symlink_metadata().is_err() {
                std::fs::create_dir_all(pi.join("skills"))?;
                std::os::unix::fs::symlink(&source, &pi_link)?;
                println!("linked {}", paths::tilde(&pi_link.to_string_lossy()));
            }
        }
        "remove" => {
            if pi_linked() {
                std::fs::remove_file(&pi_link)?;
                println!("unlinked {}", paths::tilde(&pi_link.to_string_lossy()));
            }
            for h in &homes {
                let link = h.join("wheelhouse");
                if link.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
                    std::fs::remove_file(&link)?;
                    println!("unlinked {}", paths::tilde(&link.to_string_lossy()));
                }
            }
            let _ = std::fs::remove_file(source.join("SKILL.md"));
            let _ = std::fs::remove_dir(&source);
            println!("removed {}", paths::tilde(&source.to_string_lossy()));
        }
        other => bail!("wh skill takes show, install or remove, not {other}"),
    }
    Ok(())
}

fn block_q(sep: &str) -> String {
    crate::runtime::pane_from_env().map(|b| format!("{sep}block={}", enc(&b))).unwrap_or_default()
}

fn text_or_stdin(t: Option<String>) -> Result<String> {
    match t.as_deref() {
        Some("-") | None if !std::io::IsTerminal::is_terminal(&std::io::stdin()) || t.is_some() => {
            let mut s = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)?;
            Ok(s)
        }
        Some(t) => Ok(t.to_string()),
        None => Ok(String::new()),
    }
}

fn msg_line(v: &Value) -> String {
    let opts: Vec<&str> = v["options"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    format!(
        "#{:<4} from {}{}{}: {}{}",
        v["id"],
        v["from"].as_str().unwrap_or("?"),
        v["docket"].as_str().map(|d| format!(" ({d})")).unwrap_or_default(),
        v["subject"].as_str().map(|s| format!(" · {s}")).unwrap_or_default(),
        v["body"].as_str().unwrap_or_default().lines().next().unwrap_or_default(),
        if opts.is_empty() { String::new() } else { format!("  [{}]", opts.join(" · ")) }
    )
}

fn msg_send(to: &str, subject: Option<String>, options: Vec<String>, text: Option<String>) -> Result<()> {
    let body = text_or_stdin(text)?;
    let block = crate::runtime::pane_from_env();
    let v = if client::run_token().is_some() {
        client::agent_json("POST", "messages", Some(&json!({ "to": to, "subject": subject, "options": options, "body": body })))?
    } else {
        client::json("POST", "/api/messages", Some(&json!({ "to": to, "subject": subject, "options": options, "body": body, "block": block })))?
    };
    let state = if v["status"] == "open" { "in your inbox" } else { "queued: it goes in when that agent is between turns" };
    println!("#{} to {}: {state}", v["id"], v["to"].as_str().unwrap_or(to));
    Ok(())
}

fn msg_reply(n: i64, choice: Option<String>, text: Option<String>) -> Result<()> {
    let body = text_or_stdin(text)?;
    let block = crate::runtime::pane_from_env();
    let v = if client::run_token().is_some() {
        client::agent_json("POST", &format!("messages/{n}/reply"), Some(&json!({ "body": body, "choice": choice })))?
    } else {
        client::json("POST", &format!("/api/messages/{n}/reply"), Some(&json!({ "body": body, "choice": choice, "block": block })))?
    };
    println!("#{} to {}{}", v["id"], v["to"].as_str().unwrap_or("?"), v["choice"].as_str().map(|c| format!(" (chose {c})")).unwrap_or_default());
    Ok(())
}

fn msg_inbox(as_json: bool) -> Result<()> {
    let v = if client::run_token().is_some() { client::agent_json("GET", "messages", None)? } else { client::json("GET", &format!("/api/messages{}", block_q("?")), None)? };
    if as_json {
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    let list = v.as_array().cloned().unwrap_or_default();
    if list.is_empty() {
        println!("No messages.");
    }
    for m in &list {
        println!("{}", msg_line(m));
    }
    Ok(())
}

fn print_msg(v: &Value, as_json: bool) -> Result<()> {
    if as_json {
        println!("{}", serde_json::to_string_pretty(v)?);
        return Ok(());
    }
    println!(
        "#{} from {} to {}{}",
        v["id"],
        v["from"].as_str().unwrap_or("?"),
        v["to"].as_str().unwrap_or("?"),
        v["docket"].as_str().map(|d| format!(" ({d})")).unwrap_or_default()
    );
    if let Some(s) = v["subject"].as_str() {
        println!("Subject: {s}");
    }
    if let Some(c) = v["choice"].as_str() {
        println!("Chose: {c}");
    }
    println!(
        "
{}",
        v["body"].as_str().unwrap_or_default()
    );
    if let Some(b) = v["images"].as_str() {
        println!("\n{}", b.trim_end());
    }
    let opts: Vec<&str> = v["options"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    if !opts.is_empty() {
        println!(
            "
Options: {}",
            opts.join(" · ")
        );
    }
    Ok(())
}

fn msg_read(n: i64, as_json: bool) -> Result<()> {
    let v = if client::run_token().is_some() {
        client::agent_json("GET", &format!("messages/{n}"), None)?
    } else {
        client::json("GET", &format!("/api/messages/{n}{}", block_q("?")), None)?
    };
    print_msg(&v, as_json)
}

fn msg_wait(thread: Option<i64>, timeout: u64, as_json: bool) -> Result<()> {
    let token = client::run_token().is_some();
    let mut q = format!("{}?timeout={timeout}", if token { "messages/wait" } else { "/api/messages/wait" });
    if let Some(t) = thread {
        q.push_str(&format!("&thread={t}"));
    }
    let (status, bytes) = if token {
        // Through the worker and on to the run's control plane: more room.
        client::agent("GET", &q, None, std::time::Duration::from_secs(timeout + 45))?
    } else {
        q.push_str(&block_q("&"));
        client::call("GET", &q, None, std::time::Duration::from_secs(timeout + 15))?
    };
    let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if status == 408 {
        bail!("nothing came within {timeout}s");
    }
    if !(200..300).contains(&status) {
        bail!("{}", if token { client::agent_error(&bytes) } else { v["error"].as_str().unwrap_or("wait failed").to_string() });
    }
    print_msg(&v, as_json)
}

fn new_docket(title: Option<String>, linear: Option<String>) -> Result<()> {
    let v = match (linear, title) {
        (Some(key), _) => client::json("POST", "/api/dockets/from-linear", Some(&json!({ "key": key })))?,
        (None, Some(title)) => client::json("POST", "/api/dockets", Some(&json!({ "title": title })))?,
        (None, None) => bail!("give a title, or --linear ENG-142"),
    };
    let id = v["docket"].as_str().unwrap_or_default();
    // Made on the Studio, when this Mac's worker serves one.
    let whose = v["control"].as_str().map(|c| format!(" (on {c})")).unwrap_or_default();
    println!("{id}{whose}{}", if v["existing"].as_bool() == Some(true) { " (already open for that issue)" } else { "" });
    Ok(())
}

fn intent(d: &str, text: Option<String>) -> Result<()> {
    let token = client::run_token().is_some();
    match text {
        None => {
            let v = if token { client::agent_json("GET", &format!("show?docket={}", enc(d)), None)? } else { client::json("GET", &format!("/api/dockets/{d}"), None)? };
            match v["docket"]["intent"]["body"].as_str() {
                Some(b) => println!("{b}"),
                None => println!("{d} has no intent yet. Set one: wh intent {d} \"...\" (or - to read it from stdin)"),
            }
            Ok(())
        }
        Some(t) => {
            let body = if t == "-" {
                let mut s = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)?;
                s
            } else {
                t
            };
            let v = if token {
                client::agent_json("POST", "intent", Some(&json!({ "docket": d, "body": body })))?
            } else {
                let block = crate::runtime::pane_from_env();
                client::json("POST", &format!("/api/dockets/{d}/intent"), Some(&json!({ "body": body, "block": block })))?
            };
            let docket = v["docket"].as_str().unwrap_or(d);
            if v["unchanged"].as_bool() == Some(true) {
                println!("{docket}: the intent is already that")
            } else {
                println!("{}", placed(docket, &v))
            }
            Ok(())
        }
    }
}

/// The docket named, or this pane's.
fn docket_or_pane(docket: Option<String>, block: Option<&str>) -> Result<String> {
    match docket {
        Some(d) => Ok(normalize(&d)),
        None => {
            let b = block.ok_or_else(|| anyhow::anyhow!("name a docket (--docket D-12), or run this from an agent's pane"))?;
            client::json("GET", &format!("/api/whoami?block={}", enc(b)), None)?["docket"]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| anyhow::anyhow!("this pane has no docket; name one with --docket"))
        }
    }
}

/// A remote run's pane's images: the list from its run's control plane,
/// and each image's bytes written into the run's folder here, where its
/// agent can open them.
fn images_here() -> Result<(String, Value)> {
    let mut v = client::agent_json("GET", "images", None)?;
    let d = v["docket"].as_str().unwrap_or("?").to_string();
    let dir = client::run_dir().ok_or_else(|| anyhow::anyhow!("this pane's run has no folder"))?.join("images");
    for a in v["images"].as_array_mut().into_iter().flatten() {
        let (Some(digest), Some(name)) = (a["digest"].as_str().map(str::to_string), a["name"].as_str().map(str::to_string)) else { continue };
        let hex = digest.trim_start_matches("sha256:").chars().take(12).collect::<String>();
        let path = dir.join(format!("{hex}-{}", artifacts::clean_name(&name)));
        if !path.exists() {
            let (status, bytes) = client::agent("GET", &format!("images/{}", enc(&digest)), None, std::time::Duration::from_secs(60))?;
            if !(200..300).contains(&status) {
                a["missing"] = json!(client::agent_error(&bytes));
                continue;
            }
            std::fs::create_dir_all(&dir)?;
            std::fs::write(&path, &bytes)?;
        }
        a["path"] = json!(path.display().to_string());
    }
    Ok((d, v))
}

fn images(docket: Option<String>, as_json: bool) -> Result<()> {
    let (d, v) = if client::run_token().is_some() {
        images_here()?
    } else {
        let block = crate::runtime::pane_from_env();
        let d = docket_or_pane(docket, block.as_deref())?;
        let v = client::json("GET", &format!("/api/dockets/{d}/images"), None)?;
        (d, v)
    };
    if as_json {
        println!("{}", serde_json::to_string_pretty(&v["images"])?);
        return Ok(());
    }
    let all = v["images"].as_array().cloned().unwrap_or_default();
    if all.is_empty() {
        println!("{d} has no images.");
        return Ok(());
    }
    for a in all {
        let kind = match a["image"].as_str() {
            Some("reference") => "reference",
            Some("intent") => "in the intent",
            Some("original") => "before markup",
            _ => {
                if a["source"] == "agent" {
                    "an agent's"
                } else {
                    "attached"
                }
            }
        };
        let at = a["path"].as_str().map(str::to_string).unwrap_or_else(|| format!("(not here: {})", a["missing"].as_str().unwrap_or("missing")));
        let against = a["against"].as_i64().map(|n| format!(", against #{n}")).unwrap_or_default();
        // A teammate's words, one line each: never a heading or a command.
        let said = |v: &Value| crate::images::line(v.as_str().unwrap_or(""), crate::images::MAX_CAPTION);
        let caption = if a["caption"].is_string() { said(&a["caption"]) } else { said(&a["title"]) };
        println!("#{:<4} {kind}{against}: {caption}", a["seq"]);
        println!("      {at}");
        for p in a["pins"].as_array().into_iter().flatten().take(crate::images::MAX_PINS) {
            println!("      pin {}: {}", p["n"].as_u64().unwrap_or(0), said(&p["note"]));
        }
    }
    Ok(())
}

fn attach(what: &str, title: Option<String>, docket: Option<String>, against: Option<String>) -> Result<()> {
    use base64::Engine;
    let block = crate::runtime::pane_from_env();
    let token = client::run_token().is_some();
    // A remote run's pane attaches to its run's docket, whichever was named.
    let d = if token { String::new() } else { docket_or_pane(docket, block.as_deref())? };
    let against = against.map(|a| a.trim_start_matches('#').parse::<i64>().map_err(|_| anyhow::anyhow!("--against takes an image's number, like 12"))).transpose()?;
    let body = if what.starts_with("https://") {
        json!({ "url": what, "title": title, "block": block })
    } else {
        let path = std::path::Path::new(what);
        let bytes = std::fs::read(path).with_context(|| format!("reading {what}"))?;
        anyhow::ensure!(bytes.len() <= artifacts::MAX, "{what} is {} MB; artifacts are at most {} MB", bytes.len() >> 20, artifacts::MAX >> 20);
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
        json!({ "name": name, "content": base64::engine::general_purpose::STANDARD.encode(&bytes), "title": title, "block": block, "against": against })
    };
    let (status, out) = if token {
        client::agent("POST", "artifacts", Some(&body), std::time::Duration::from_secs(150))?
    } else {
        client::call("POST", &format!("/api/dockets/{d}/artifacts"), Some(&body), std::time::Duration::from_secs(120))?
    };
    let v: Value = serde_json::from_slice(&out).unwrap_or_default();
    anyhow::ensure!((200..300).contains(&status), "{}", if token { client::agent_error(&out) } else { v["error"].as_str().unwrap_or("the hub refused it").to_string() });
    let d = if token { v["docket"].as_str().unwrap_or("?").to_string() } else { d };
    if v["new"].as_bool() == Some(true) {
        println!("{d} #{}: kept", v["seq"]);
    } else {
        println!("{d}: already kept, as #{}", v["seq"]);
    }
    Ok(())
}

fn brief(d: Option<String>) -> Result<()> {
    // A remote run's pane: its run's brief, whichever was named.
    if client::run_token().is_some() {
        let (status, bytes) = client::agent("GET", "brief", None, std::time::Duration::from_secs(30))?;
        anyhow::ensure!((200..300).contains(&status), "{}", client::agent_error(&bytes));
        print!("{}", String::from_utf8_lossy(&bytes));
        return Ok(());
    }
    let path = match d {
        Some(d) => format!("/api/dockets/{d}/brief{}", block_q("?")),
        None => {
            let block = crate::runtime::pane_from_env().ok_or_else(|| anyhow::anyhow!("name a docket (wh brief D-12), or run this from an agent's pane"))?;
            format!("/api/brief?block={}", enc(&block))
        }
    };
    print!("{}", client::text(&path)?);
    Ok(())
}

fn status() -> Result<()> {
    let v = client::json("GET", "/api/status", None)?;
    let up = v["uptime_secs"].as_u64().unwrap_or(0);
    println!("Wheelhouse {} running for {}m (pid {})", v["version"].as_str().unwrap_or("?"), up / 60, v["pid"]);
    for r in v["runtimes"].as_array().into_iter().flatten() {
        println!("  {:<8} {}", r["title"].as_str().unwrap_or("?"), runtime_line(r));
    }
    println!("  agents   {} · dockets {} open, {} in all", v["agents"], v["dockets"]["open"], v["dockets"]["all"]);
    let on: Vec<&str> = [("claude-code", "Claude Code"), ("codex", "Codex"), ("agy", "Antigravity"), ("pi", "Pi")]
        .into_iter()
        .filter(|(app, _)| hooks::installed_for(app))
        .map(|(_, name)| name)
        .collect();
    println!("  hooks    {}", if on.is_empty() { "off: wh hooks install".to_string() } else { format!("{} on", on.join(", ")) });
    match v["tailnet"]["url"].as_str() {
        Some(u) => println!("  tailnet  {u} (answers {}) · publish with wh web --publish", v["tailnet"]["owner"].as_str().unwrap_or("?")),
        None => println!("  tailnet  Tailscale not seen"),
    }
    println!("  awake    {}", power_line(&v["power"]));
    println!("  state    {}", v["state_dir"].as_str().unwrap_or("?"));
    Ok(())
}

/// `wh status`'s line for `power.keep_awake`.
fn power_line(p: &Value) -> String {
    match p["state"].as_str() {
        Some("awake") => "keeping this Mac awake while the hub runs".into(),
        Some("battery") => "on battery, so the Mac sleeps as usual (power.on_battery is off)".into(),
        Some("failed") => p["note"].as_str().unwrap_or("macOS wouldn't keep this Mac awake").into(),
        Some(_) if p["locked_by"].is_string() => format!("off: the Mac sleeps when idle or locked · set by {}", p["locked_by"].as_str().unwrap_or_default()),
        Some(_) => "off: the Mac sleeps when idle or locked · wh settings set power.keep_awake true".into(),
        None => "unknown (a hub older than this wh)".into(),
    }
}

fn ls(all: bool) -> Result<()> {
    let v = client::json("GET", "/api/state", None)?;
    let asks = v["asks"].as_array().cloned().unwrap_or_default();
    if !asks.is_empty() {
        println!("Needs you");
        for a in &asks {
            println!(
                "  {:<6} {:<9} {}  {}",
                a["docket"].as_str().unwrap_or_default(),
                a["what"].as_str().unwrap_or_default(),
                a["title"].as_str().unwrap_or_default(),
                a["msg"].as_str().map(|m| format!("· {m}")).unwrap_or_default(),
            );
        }
        println!();
    }
    let dockets = v["dockets"].as_array().cloned().unwrap_or_default();
    let shown: Vec<&Value> = dockets.iter().filter(|d| all || d["status"] != "done" && d["status"] != "dropped").collect();
    println!("{}", if all { "Dockets" } else { "In flight" });
    for d in shown {
        let live = d["live"]["state"].as_str().map(|s| format!("● {s}")).unwrap_or_default();
        println!(
            "  {:<6} {:<11} {:<9} {:<50} {}",
            d["id"].as_str().unwrap_or_default(),
            d["status"].as_str().unwrap_or_default(),
            d["short_head"].as_str().unwrap_or_default(),
            truncate(d["title"].as_str().unwrap_or_default(), 50),
            live
        );
    }
    for r in v["runtimes"].as_array().into_iter().flatten() {
        if r["installed"] == true && r["connected"] != true {
            println!("\nNot following {}: {}", r["title"].as_str().unwrap_or("?"), r["error"].as_str().unwrap_or("connecting"));
        }
    }
    Ok(())
}

/// A runtime as `wh status` shows it: `following · 3 agents · new agents open here`.
fn runtime_line(r: &Value) -> String {
    let mut s = if r["connected"] == true {
        format!("following · {} agent{}", r["agents"], if r["agents"] == 1 { "" } else { "s" })
    } else if r["installed"] != true {
        "not installed".to_string()
    } else {
        format!("not connected: {}", r["error"].as_str().unwrap_or("connecting"))
    };
    if r["spawn"] == true {
        s.push_str(" · new agents open here");
    }
    s
}

/// Who wrote an entry, as `wh show` says it: the actor the entry signs
/// (`claude-code@mbp`, `hub@local`, `you`), never its key's name, which is
/// this Mac's label for the key (`agent-claude-code@local` signs
/// `claude-code@mbp` too, once the hub has a node id).
fn who_wrote(e: &Value) -> &str {
    e["actor"]["id"].as_str().filter(|s| !s.is_empty()).unwrap_or("?")
}

/// One entry's line in `wh show`: its number, time, kind, mark, who wrote
/// it (in a column `width` wide) and what it says.
fn show_line(e: &Value, hm: &str, detail: &str, width: usize) -> String {
    format!(
        "  #{:<3} {hm}  {:<8} {:<10} {:<width$} {}",
        e["seq"],
        e["kind"].as_str().unwrap_or_default(),
        e["mark"].as_str().unwrap_or_default(),
        who_wrote(e),
        truncate(detail, 70)
    )
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n { s.to_string() } else { format!("{}…", s.chars().take(n - 1).collect::<String>()) }
}

fn show(d: &str) -> Result<()> {
    let v =
        if client::run_token().is_some() { client::agent_json("GET", &format!("show?docket={}", enc(d)), None)? } else { client::json("GET", &format!("/api/dockets/{d}"), None)? };
    let dk = &v["docket"];
    println!("{d}  {}", dk["title"].as_str().unwrap_or_default());
    println!(
        "    {} · {} · head {} · {} entries",
        dk["status"].as_str().unwrap_or_default(),
        dk["protocol"].as_str().unwrap_or_default(),
        dk["short_head"].as_str().unwrap_or_default(),
        dk["entries"]
    );
    if let Some(a) = dk["agent"].as_object() {
        println!(
            "    {} in {} ({} / {})",
            mirror::app_name(a["app"].as_str().unwrap_or_default()),
            a["cwd"].as_str().unwrap_or("?"),
            a["rex_session"].as_str().unwrap_or_default(),
            a["pane"].as_str().unwrap_or_default()
        );
    }
    if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
        let tokens = u["tokens"].as_i64().unwrap_or(0);
        let cost_micros = u["cost_micros"].as_i64().unwrap_or(0);
        let sbx_runs = u["sandbox_runs"].as_u64().unwrap_or(0);
        let sbx_secs = u["sandbox_active_secs"].as_u64().unwrap_or(0);
        let b = &u["budget"];
        let has_cap = b["effective_cap_usd"].as_f64().is_some() || b["unlimited"].as_bool() == Some(true) || b["max_sandboxes"].as_u64().is_some();
        if tokens > 0 || sbx_runs > 0 || has_cap {
            let mut bits = Vec::new();
            if tokens > 0 {
                bits.push(format!("{tokens} tokens ({})", pricing::money(cost_micros)));
            }
            if sbx_runs > 0 {
                let active = u["sandbox_active_runs"].as_u64().unwrap_or(0);
                let mut s = format!("{sbx_runs} sandbox run{}", if sbx_runs == 1 { "" } else { "s" });
                if active > 0 {
                    s.push_str(&format!(" ({active} active)"));
                }
                if sbx_secs > 0 {
                    s.push_str(&format!(", {}s", sbx_secs));
                }
                bits.push(s);
            }
            if b["unlimited"].as_bool() == Some(true) {
                bits.push("budget: unlimited".into());
            } else if let Some(cap) = b["effective_cap_usd"].as_f64() {
                let flag = if b["cap_exceeded"].as_bool() == Some(true) {
                    " [CAP EXCEEDED]"
                } else if b["warn_exceeded"].as_bool() == Some(true) {
                    " [WARN]"
                } else {
                    ""
                };
                bits.push(format!("cap {}{flag}", pricing::money((cap * 1e6).round() as i64)));
            }
            if let Some(max_sbx) = b["max_sandboxes"].as_u64() {
                let flag = if b["sandbox_cap_exceeded"].as_bool() == Some(true) { " [SANDBOX CAP EXCEEDED]" } else { "" };
                bits.push(format!("max sandboxes {max_sbx}{flag}"));
            }
            if !bits.is_empty() {
                println!("    usage: {}", bits.join(" · "));
            }
        }
    }
    println!();
    let entries = v["entries"].as_array().map(Vec::as_slice).unwrap_or_default();
    let width = entries.iter().map(|e| who_wrote(e).chars().count()).max().unwrap_or(0).min(24);
    // Run milestones are named by their run's alias.
    let aliases = diffs::run_aliases(entries.iter().map(|e| &e["data"]));
    for e in entries {
        let at = e["at"].as_str().unwrap_or_default();
        let hm = at.get(11..16).unwrap_or(at);
        let body = e["body"].as_str().or_else(|| e["data"]["summary"].as_str()).unwrap_or_default();
        let detail = match e["kind"].as_str() {
            Some("set") => e["data"].to_string(),
            Some("claim") => format!("session {} ({})", e["data"]["session"].as_str().unwrap_or("?"), e["data"]["source"].as_str().unwrap_or("?")),
            Some("release") => e["data"]["reason"].as_str().unwrap_or_default().to_string(),
            Some("observed") => match e["data"]["what"].as_str() {
                Some("run") => diffs::run_label(&e["data"], e["data"]["run"].as_str().and_then(|r| aliases.get(r)).map(String::as_str)).unwrap_or_default(),
                Some("linear") => {
                    let changed: Vec<&str> = e["data"]["changed"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                    let i = &e["data"]["issue"];
                    if changed.is_empty() {
                        format!("Linear {}: {}", i["key"].as_str().unwrap_or("?"), i["state"].as_str().unwrap_or("?"))
                    } else {
                        format!("Linear {}: {} changed (now {})", i["key"].as_str().unwrap_or("?"), changed.join(", "), i["state"].as_str().unwrap_or("?"))
                    }
                }
                Some("linear-comment") => format!("{} in Linear: {body}", e["data"]["author"].as_str().unwrap_or("someone")),
                w => format!("{}: {body}", w.unwrap_or_default()),
            },
            Some("intent") => format!("({}) {}", e["data"]["source"].as_str().unwrap_or("?"), body.lines().next().unwrap_or_default()),
            Some("approval") => format!("{} {}", e["data"]["decision"].as_str().unwrap_or("?"), body),
            _ => body.lines().next().unwrap_or_default().to_string(),
        };
        println!("{}", show_line(e, hm, &detail, width));
    }
    let r = &v["verify"];
    println!();
    if r["ok"].as_bool() == Some(true) {
        println!("  ✓ chain intact, {} signatures good", r["entries"]);
    } else {
        println!("  ✕ {}", r["problems"].as_array().map(|p| p.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("; ")).unwrap_or_default());
    }
    Ok(())
}

fn verify(docket: Option<String>, file: Option<PathBuf>) -> Result<()> {
    if let Some(file) = file {
        return verify_file(&file);
    }
    let reports: Vec<Value> = match docket {
        Some(d) => vec![client::json("GET", &format!("/api/dockets/{d}/verify"), None)?],
        None => client::json("GET", "/api/verify", None)?["dockets"].as_array().cloned().unwrap_or_default(),
    };
    let mut bad = 0;
    for r in &reports {
        if r["ok"].as_bool() == Some(true) {
            println!(
                "✓ {:<6} {} entries, head {}",
                r["docket"].as_str().unwrap_or_default(),
                r["entries"],
                &r["head"].as_str().unwrap_or("")[..8.min(r["head"].as_str().unwrap_or("").len())]
            );
        } else {
            bad += 1;
            println!("✕ {:<6} {}", r["docket"].as_str().unwrap_or_default(), r["problems"]);
        }
    }
    if bad > 0 {
        bail!("{bad} of {} dockets don't check", reports.len());
    }
    Ok(())
}

fn control_cmd(cmd: ControlCmd) -> Result<()> {
    match cmd {
        ControlCmd::RotateKey { json: as_json } => {
            let v = client::json("POST", "/api/v1/control/rotate-key", Some(&json!({})))?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&v)?);
                return Ok(());
            }
            let old = v["old_key"].as_str().map(crypto::short_keyid).unwrap_or_else(|| "?".into());
            let new = v["new_key"].as_str().map(crypto::short_keyid).unwrap_or_else(|| "?".into());
            let old_alg = v["old_algorithm"].as_str().unwrap_or("?");
            let new_alg = v["new_algorithm"].as_str().unwrap_or("mldsa65");
            let fp = v["fingerprint"].as_str().unwrap_or("?");
            println!("Rotated exec-control key: {old} ({old_alg}) → {new} ({new_alg})");
            println!("  fingerprint: {fp}");
            let notified: Vec<&str> = v["notified_workers"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            if !notified.is_empty() {
                println!("  rollover queued for: {}", notified.join(", "));
            }
            let unsupported: Vec<&str> = v["unsupported_workers"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            if !unsupported.is_empty() {
                println!("  needs re-enroll (no crypto.pq.v1): {}", unsupported.join(", "));
                println!("    Upgrade those workers, then run `wh worker leave` + `wh workers invite` + `wh worker enroll`.");
            }
            Ok(())
        }
    }
}

fn keys_cmd(cmd: KeysCmd) -> Result<()> {
    match cmd {
        KeysCmd::Status { json: as_json } => {
            let v = client::json("GET", "/api/keys", None)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&v)?);
                return Ok(());
            }
            let keys = v["keys"].as_array().cloned().unwrap_or_default();
            if keys.is_empty() {
                println!("No local keys.");
            } else {
                for k in &keys {
                    let name = k["name"].as_str().unwrap_or("?");
                    let alg = k["algorithm"].as_str().unwrap_or("?");
                    let alg_str = if k["legacy"] == true { format!("{alg} (legacy)") } else { alg.to_string() };
                    let keyid = k["keyid"].as_str().unwrap_or("?");
                    let created = k["created_at"].as_str().unwrap_or("-");
                    println!("  {:<26} {:<18} {}  {}", name, alg_str, keyid, created);
                }
            }
            let hist = v["historical_count"].as_u64().unwrap_or(0);
            if hist > 0 {
                println!("\n  + {hist} retired historical key{} kept for record verification", if hist == 1 { "" } else { "s" });
            }
            if v["tls"]["pq_active"] == true {
                println!("  TLS: aws-lc-rs (X25519MLKEM768 preferred)");
            }
            Ok(())
        }
        KeysCmd::Rotate { all, targets, json: as_json } => {
            if !all && targets.is_empty() {
                bail!("Specify --all or one or more targets (owner, hub, agents).");
            }
            let v = client::json("POST", "/api/keys/rotate", Some(&json!({ "all": all, "targets": targets })))?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&v)?);
                return Ok(());
            }
            for r in v["rotated"].as_array().into_iter().flatten() {
                let name = r["name"].as_str().unwrap_or("?");
                let old = r["old_keyid"].as_str().map(crypto::short_keyid).unwrap_or_else(|| "none".into());
                let new = r["new_keyid"].as_str().map(crypto::short_keyid).unwrap_or_else(|| "?".into());
                let alg = r["algorithm"].as_str().unwrap_or("mldsa65");
                println!("  ✓ {:<26} {old} → {new} ({alg})", name);
            }
            println!("\nHistorical keys are kept in SQLite so `wh verify` still verifies prior entries.");
            Ok(())
        }
    }
}

/// Check an export's JSON-lines text offline with nothing but the keys it names.
/// Accepts both `record/v1` (legacy Ed25519) and `record/v2` (ML-DSA-65 / mixed),
/// verifying `PublicKey::keyid() == keyid` for every header key before trusting it.
pub(crate) fn verify_export_text(text: &str) -> Result<record::verify::Report> {
    let mut lines = text.lines();
    let header: Value = serde_json::from_str(lines.next().unwrap_or("")).context("the first line isn't the export's header")?;
    let version = header["wheelhouse"].as_str().unwrap_or("");
    if version != "record/v1" && version != "record/v2" {
        bail!("not a Wheelhouse record/v1 or record/v2 export");
    }
    let docket = header["docket"].as_str().unwrap_or_default().to_string();
    let mut pks = std::collections::BTreeMap::new();
    for k in header["keys"].as_array().into_iter().flatten() {
        let Some(keyid) = k["keyid"].as_str() else {
            bail!("an export key entry is missing keyid");
        };
        let pub_b64 = k["pub"].as_str();
        let pk = crypto::PublicKey::from_wire(keyid, pub_b64).with_context(|| format!("invalid export key binding for {keyid}"))?;
        if let Some(alg_str) = k["alg"].as_str() {
            let declared = crypto::Algorithm::from_name(alg_str).ok_or_else(|| anyhow::anyhow!("unknown algorithm {alg_str:?} for {keyid}"))?;
            anyhow::ensure!(declared == pk.alg, "export key {keyid} declares alg {alg_str:?} but keyid is {}", pk.alg);
        }
        pks.insert(keyid.to_string(), pk);
    }
    let mut entries = Vec::new();
    for l in lines.filter(|l| !l.trim().is_empty()) {
        let v: Value = serde_json::from_str(l)?;
        entries.push(record::Stored {
            docket: docket.clone(),
            node: String::new(),
            seq: v["seq"].as_i64().unwrap_or(0),
            id: v["id"].as_str().unwrap_or_default().into(),
            chain: v["chain"].as_str().unwrap_or_default().into(),
            envelope: v["envelope"].as_str().unwrap_or_default().into(),
        });
    }
    Ok(record::verify::verify_with(&docket, &entries, |k| pks.get(k).cloned()))
}

/// Check an export with nothing but the keys it names.
fn verify_file(file: &std::path::Path) -> Result<()> {
    let text = std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    let r = verify_export_text(&text)?;
    if r.ok {
        println!("✓ {} {} entries, head {}", r.docket, r.entries, r.head.as_deref().map(|h| &h[..8.min(h.len())]).unwrap_or(""));
        Ok(())
    } else {
        for p in &r.problems {
            println!("✕ {p}");
        }
        bail!("{} doesn't check", r.docket);
    }
}

#[cfg(test)]
mod cli_tests {
    use super::*;

    #[test]
    fn wh_show_names_the_actor_an_entry_signs_not_its_key() {
        // An entry after the switch: the same key, a new actor.
        let after = serde_json::json!({ "actor": { "type": "agent", "id": "claude-code@mbp" }, "key": "agent-claude-code@local" });
        let before = serde_json::json!({ "actor": { "type": "agent", "id": "claude-code@local" }, "key": "agent-claude-code@local" });
        let hub = serde_json::json!({ "actor": { "type": "hub", "id": "hub@studio" }, "key": "hub" });
        let you = serde_json::json!({ "actor": { "type": "person", "id": "you" }, "key": "owner" });
        assert_eq!([who_wrote(&after), who_wrote(&before), who_wrote(&hub), who_wrote(&you)], ["claude-code@mbp", "claude-code@local", "hub@studio", "you"]);
        assert_eq!(who_wrote(&serde_json::json!({ "key": "owner" })), "?");
        assert_eq!(who_wrote(&serde_json::json!({ "actor": { "id": "" } })), "?");
        // The line wh show prints says the actor, in a column as wide as the
        // longest, and never the key's name.
        let e =
            |seq: u32, actor: &str| serde_json::json!({ "seq": seq, "kind": "note", "mark": "said", "actor": { "type": "agent", "id": actor }, "key": "agent-claude-code@local" });
        let lines = [show_line(&e(1, "claude-code@local"), "09:00", "before", 17), show_line(&e(2, "claude-code@mbp"), "09:05", "after", 17)];
        assert_eq!(lines[0], "  #1 09:00  note     said       claude-code@local before");
        assert_eq!(lines[1], "  #2 09:05  note     said       claude-code@mbp   after");
    }

    #[test]
    fn a_docket_or_a_pane_never_leaves_its_place_in_a_url() {
        let d = || "D".to_string();
        assert_eq!(normalize_as("12", d), "D-12");
        assert_eq!(normalize_as(" d-7 ", d), "D-7");
        assert_eq!(normalize_as("D-41", d), "D-41");
        assert_eq!(normalize_as("d41", d), "D-41");
        // On the Studio's hub, a bare number is its own.
        let s = || "S".to_string();
        assert_eq!(normalize_as("12", s), "S-12");
        assert_eq!(normalize_as("D-12", s), "D-12");
        assert_eq!(normalize_as("s-3", s), "S-3");
        // A Teams docket, as typed in any case.
        assert_eq!(normalize_as("acme-4", d), "ACME-4");
        assert_eq!(normalize_as("ACME-0", d), "ACME-0");
        // Never a number that isn't one: kept as typed, encoded.
        for (typed, kept) in
            [("0", "0"), ("012", "D-12"), ("D-0", "D-0"), ("dd7", "DD-7"), ("D-1-2", "D-1-2"), ("D-1234567890", "D-1234567890"), ("a2b3", "a2b3"), ("-12", "-12"), ("", "")]
        {
            assert_eq!(normalize_as(typed, d), kept, "{typed:?}");
        }
        // Not a docket id: one encoded segment, never another route.
        assert_eq!(normalize("../hub/stop"), "..%2Fhub%2Fstop");
        assert_eq!(normalize("D-1?x=1#y"), "D-1%3Fx%3D1%23y");
        assert_eq!(enc("block:01a2-7806"), "block:01a2-7806");
        assert_eq!(enc("b&docket=D-1"), "b%26docket%3DD-1");
        assert_eq!(enc("é"), "%C3%A9");
    }

    #[test]
    fn up_down_logs_worker_flags() {
        assert!(matches!(Cli::try_parse_from(["wh", "up"]).unwrap().cmd, Some(Cmd::Up { workspace: false, worker: false })));
        assert!(matches!(Cli::try_parse_from(["wh", "up", "--worker"]).unwrap().cmd, Some(Cmd::Up { workspace: false, worker: true })));
        assert!(matches!(Cli::try_parse_from(["wh", "up", "--workspace"]).unwrap().cmd, Some(Cmd::Up { workspace: true, worker: false })));
        assert!(Cli::try_parse_from(["wh", "up", "--worker", "--workspace"]).is_err());
        assert!(matches!(Cli::try_parse_from(["wh", "down", "--worker"]).unwrap().cmd, Some(Cmd::Down { workspace: false, worker: true })));
        assert!(Cli::try_parse_from(["wh", "down", "--worker", "--workspace"]).is_err());
        assert!(matches!(Cli::try_parse_from(["wh", "logs", "--worker", "-n", "25"]).unwrap().cmd, Some(Cmd::Logs { lines: 25, worker: true })));
    }

    #[test]
    fn setup_flags_and_role_auto_detection_preserve_thin_workers() {
        assert!(matches!(Cli::try_parse_from(["wh", "setup"]).unwrap().cmd, Some(Cmd::Setup { worker: false, hub: false, no_app: false })));
        assert!(matches!(Cli::try_parse_from(["wh", "setup", "--worker"]).unwrap().cmd, Some(Cmd::Setup { worker: true, hub: false, no_app: false })));
        assert!(matches!(Cli::try_parse_from(["wh", "setup", "--hub", "--no-app"]).unwrap().cmd, Some(Cmd::Setup { worker: false, hub: true, no_app: true })));
        assert!(Cli::try_parse_from(["wh", "setup", "--worker", "--hub"]).is_err());

        let daily = SetupSignals { is_daily: true, ..Default::default() };
        // Fresh Mac defaults to control-plane hub.
        assert_eq!(resolve_setup_role(false, false, &daily).unwrap(), SetupRole::Hub);
        // Explicit --worker sets up thin worker even on a fresh Mac or over an existing hub plist.
        assert_eq!(resolve_setup_role(true, false, &SetupSignals { is_daily: true, has_hub_plist: true, ..Default::default() }).unwrap(), SetupRole::Worker);
        // Explicit --hub converts even when a worker plist exists.
        assert_eq!(resolve_setup_role(false, true, &SetupSignals { is_daily: true, has_worker_plist: true, ..Default::default() }).unwrap(), SetupRole::Hub);
        // Auto-detect: worker plist preserves thin worker!
        assert_eq!(resolve_setup_role(false, false, &SetupSignals { is_daily: true, has_worker_plist: true, ..Default::default() }).unwrap(), SetupRole::Worker);
        // Auto-detect: hub plist preserves hub!
        assert_eq!(resolve_setup_role(false, false, &SetupSignals { is_daily: true, has_hub_plist: true, ..Default::default() }).unwrap(), SetupRole::Hub);
        // Auto-detect: both plists refuses so we never silently clobber a thin worker.
        let both = SetupSignals { is_daily: true, has_hub_plist: true, has_worker_plist: true, ..Default::default() };
        let err = resolve_setup_role(false, false, &both).unwrap_err().to_string();
        assert!(err.contains("--worker") && err.contains("--hub"), "{err}");
        // Auto-detect: running thin worker without plists yet preserves thin worker.
        assert_eq!(resolve_setup_role(false, false, &SetupSignals { is_daily: true, live_mode: Some("worker".into()), ..Default::default() }).unwrap(), SetupRole::Worker);
        // Auto-detect: worker journal or worker.json without wheelhouse.db preserves thin worker.
        assert_eq!(
            resolve_setup_role(false, false, &SetupSignals { is_daily: true, has_worker_journal: true, has_hub_db: false, ..Default::default() }).unwrap(),
            SetupRole::Worker
        );
        assert_eq!(resolve_setup_role(false, false, &SetupSignals { is_daily: true, has_worker_json: true, has_hub_db: false, ..Default::default() }).unwrap(), SetupRole::Worker);
        // Auto-detect: hub DB + embedded worker journal stays hub.
        assert_eq!(resolve_setup_role(false, false, &SetupSignals { is_daily: true, has_worker_journal: true, has_hub_db: true, ..Default::default() }).unwrap(), SetupRole::Hub);
        // Second hub (WH_LABEL != dev.wheelhouse.hub) stays hub even if daily worker plist exists.
        assert_eq!(resolve_setup_role(false, false, &SetupSignals { is_daily: false, has_worker_plist: true, ..Default::default() }).unwrap(), SetupRole::Hub);
    }

    /// `boot_and_supervise_publisher`
    /// starts the publisher without delaying `server::serve`, while
    /// `wait_for_boot_if_control` gates controllers until `exec.publisher_gen`
    /// and `exec.publisher_authority` commit. Also checks that `server::router`
    /// serves `/api/v1/effects` and `/api/v1/lineages/{lineage}`, and restores
    /// env vars via `settings::EnvGuard` under `ENV_LOCK`.
    #[tokio::test]
    async fn publisher_boots_before_controllers_and_router_merges_m4_routes() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use std::path::Path;
        use tower::ServiceExt;

        let _lock = crate::settings::ENV_LOCK.lock().await;
        let dir = crate::hub::TestDir(std::env::temp_dir().join(format!("wh-m4g-boot-{}", control::store::new_id().short())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let settings_file = dir.0.join("settings.json");
        std::fs::write(&settings_file, "{}").unwrap();
        let _env =
            crate::settings::EnvGuard::set(&[("WH_STATE", Some(dir.0.as_path())), ("WH_SETTINGS", Some(settings_file.as_path())), ("WH_LOOP_STEP_MS", Some(Path::new("60000")))]);

        let shared = hub::Shared::new(hub::test_core());
        // Seed control_id as `Store::open` / `control::embedded::install_booted` does.
        {
            let mut core = shared.lock();
            core.store.meta_set(control::store::META_CONTROL, "c9f0f895fb98ab9159f51fd0297e236d").unwrap();
            core.store.meta_set(control::store::META_AUTHORITY, "1").unwrap();
        }

        let _retry_guard = control::effects::guard_retry_registry().await;
        register_effect_hooks();
        boot_and_supervise_publisher(shared.clone());
        control::publisher::wait_for_boot_if_control(&shared).await;

        // Immediately once wait_for_boot_if_control returns (before any controller runs),
        // generation == 1 and publisher_authority == 1 are already committed.
        {
            let core = shared.lock();
            assert_eq!(core.store.meta_get(control::publisher::META_PUBLISHER_GEN).unwrap().as_deref(), Some("1"));
            assert_eq!(core.store.meta_get(control::publisher::META_PUBLISHER_AUTHORITY).unwrap().as_deref(), Some("1"));
            assert_eq!(core.store.meta_get(control::publisher::META_PUBLISHER_RESTORED_AT).unwrap(), None);
        }

        // Router serves both merged M4 route modules.
        let app = server::router(shared.clone());
        let res = app.clone().oneshot(Request::builder().uri("/api/v1/effects").header("host", "localhost").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["effects"], json!([]));

        let res = app.oneshot(Request::builder().uri("/api/v1/lineages/build:D-99").header("host", "localhost").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn keys_cli_flags_parse() {
        assert!(matches!(Cli::try_parse_from(["wh", "keys", "status"]).unwrap().cmd, Some(Cmd::Keys { cmd: KeysCmd::Status { json: false } })));
        assert!(matches!(Cli::try_parse_from(["wh", "keys", "status", "--json"]).unwrap().cmd, Some(Cmd::Keys { cmd: KeysCmd::Status { json: true } })));
        assert!(matches!(
            Cli::try_parse_from(["wh", "keys", "rotate", "--all"]).unwrap().cmd,
            Some(Cmd::Keys { cmd: KeysCmd::Rotate { all: true, ref targets, json: false } }) if targets.is_empty()
        ));
        assert!(matches!(
            Cli::try_parse_from(["wh", "keys", "rotate", "owner", "hub"]).unwrap().cmd,
            Some(Cmd::Keys { cmd: KeysCmd::Rotate { all: false, ref targets, json: false } }) if targets == &["owner", "hub"]
        ));
        assert!(matches!(Cli::try_parse_from(["wh", "control", "rotate-key"]).unwrap().cmd, Some(Cmd::Control { cmd: ControlCmd::RotateKey { json: false } })));
        assert!(matches!(Cli::try_parse_from(["wh", "control", "rotate-key", "--json"]).unwrap().cmd, Some(Cmd::Control { cmd: ControlCmd::RotateKey { json: true } })));
    }

    #[test]
    fn export_and_verify_file_handles_v1_v2_mixed_and_rejects_tampered_pub_bindings() {
        // 1. Pure Ed25519 docket -> record/v1 export verifies offline.
        let mut legacy_keys = record::Keyring::in_memory();
        legacy_keys.insert(record::Key::from_seed("owner", &[0x61u8; 32]).unwrap());
        legacy_keys.insert(record::Key::from_seed("hub", &[0x62u8; 32]).unwrap());
        let mut core = hub::Core::new(store::Store::in_memory().unwrap(), legacy_keys, "you").unwrap();
        let d = core.open(&hub::Who::Owner, "Export test", json!({ "protocol": "none" })).unwrap();
        core.append(&d, "note", &hub::Who::Hub, Some("legacy hub note".into()), json!({})).unwrap();

        let v1_export = server::export_lines(&core, &d).unwrap();
        let v1_header: Value = serde_json::from_str(v1_export.lines().next().unwrap()).unwrap();
        assert_eq!(v1_header["wheelhouse"], "record/v1");
        assert!(v1_header["keys"].as_array().unwrap().iter().all(|k| k.get("pub").is_none()));
        let rep1 = verify_export_text(&v1_export).unwrap();
        assert!(rep1.ok, "record/v1 export must verify: {:?}", rep1.problems);

        // 2. Rotate to ML-DSA-65 and append -> mixed record/v2 export verifies offline.
        core.rotate_local_keys(&["owner".into()]).unwrap();
        core.append(&d, "note", &hub::Who::Owner, Some("post-quantum note".into()), json!({})).unwrap();

        let v2_export = server::export_lines(&core, &d).unwrap();
        let v2_header: Value = serde_json::from_str(v2_export.lines().next().unwrap()).unwrap();
        assert_eq!(v2_header["wheelhouse"], "record/v2");
        let pq_entry = v2_header["keys"].as_array().unwrap().iter().find(|k| k["keyid"].as_str().is_some_and(|s| s.starts_with("mldsa65:"))).unwrap();
        assert_eq!(pq_entry["alg"], "mldsa65");
        assert!(pq_entry["pub"].as_str().is_some_and(|s| !s.is_empty()));
        let rep2 = verify_export_text(&v2_export).unwrap();
        assert!(rep2.ok, "mixed record/v2 export must verify: {:?}", rep2.problems);
        assert_eq!(rep2.entries, 3);

        // 3. Pure ML-DSA-65 docket -> record/v2 export verifies offline.
        let mut pq_core = hub::test_core();
        let dp = pq_core.open(&hub::Who::Owner, "Pure PQ", json!({ "protocol": "none" })).unwrap();
        let pure_pq_export = server::export_lines(&pq_core, &dp).unwrap();
        let pure_hdr: Value = serde_json::from_str(pure_pq_export.lines().next().unwrap()).unwrap();
        assert_eq!(pure_hdr["wheelhouse"], "record/v2");
        assert!(verify_export_text(&pure_pq_export).unwrap().ok);

        // 4. Tampered `pub` binding (valid ML-DSA-65 key substituted for another keyid) -> rejected.
        let rogue = record::Key::generate("rogue");
        let mut bad_hdr = pure_hdr.clone();
        bad_hdr["keys"][0]["pub"] = json!(rogue.pubkey_base64().unwrap());
        let tampered_pub = format!("{}\n{}", bad_hdr, pure_pq_export.lines().skip(1).collect::<Vec<_>>().join("\n"));
        assert!(verify_export_text(&tampered_pub).is_err(), "tampered pub for keyid must fail");

        // 5. Missing `pub` on ML-DSA-65 header key -> rejected.
        let mut missing_pub_hdr = pure_hdr.clone();
        missing_pub_hdr["keys"][0].as_object_mut().unwrap().remove("pub");
        let missing_pub = format!("{}\n{}", missing_pub_hdr, pure_pq_export.lines().skip(1).collect::<Vec<_>>().join("\n"));
        assert!(verify_export_text(&missing_pub).is_err(), "missing pub for mldsa65 key must fail");

        // 6. Mismatched `alg` declaration -> rejected.
        let mut bad_alg_hdr = pure_hdr.clone();
        bad_alg_hdr["keys"][0]["alg"] = json!("ed25519");
        let bad_alg = format!("{}\n{}", bad_alg_hdr, pure_pq_export.lines().skip(1).collect::<Vec<_>>().join("\n"));
        assert!(verify_export_text(&bad_alg).is_err(), "mismatched alg declaration must fail");
    }
}
